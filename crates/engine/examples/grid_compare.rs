//! Compares djforge's built-in beat grids ([`soundcraft_beats`]: the signal's analysis, guided by
//! the beat tracker when its model is found) with those mixforge saved in its library, track by
//! track. Read only: the library and the music files are only read. `GRID_SIGNAL_ONLY=1` leaves
//! the beat tracker out.
//!
//! `cargo run --release -p soundcraft-engine --example grid_compare -- <mixforge library.db> [max tracks]`

use soundcraft_dsp::beatgrid;
use std::path::Path;

fn main() {
    let mut args = std::env::args().skip(1);
    let Some(db) = args.next() else {
        eprintln!("usage: grid_compare <mixforge library.db> [max tracks]");
        std::process::exit(2);
    };
    let max: usize = args.next().and_then(|n| n.parse().ok()).unwrap_or(usize::MAX);
    let model = if std::env::var_os("GRID_SIGNAL_ONLY").is_some() {
        None
    } else {
        soundcraft_beats::find_model().and_then(|p| match soundcraft_beats::BeatModel::load(&p) {
            Ok(m) => Some(m),
            Err(e) => {
                eprintln!("no beat tracker: {e}");
                None
            }
        })
    };
    println!("beat tracker: {}", if model.is_some() { "on" } else { "off" });
    // GRID_ONLY=3,14,59: only those tracks (numbered as a full run numbers them).
    let only: Option<Vec<usize>> = std::env::var("GRID_ONLY").ok().map(|v| v.split(',').filter_map(|x| x.trim().parse().ok()).collect());
    let mut seen = 0usize;
    let lib = soundcraft_library::Library::new(Path::new(&db));
    let rows = match lib.summaries() {
        Ok(r) => r.value,
        Err(e) => {
            eprintln!("can't read {db}: {e}");
            std::process::exit(1);
        }
    };
    let (mut n, mut tempo_ok, mut octave, mut beat_ok, mut bar_ok, mut none, mut slow) = (0, 0, 0, 0, 0, 0, 0.0f64);
    let mut beat_errs: Vec<f64> = Vec::new();
    for row in rows.iter() {
        if n >= max {
            break;
        }
        let Ok(r) = lib.track(&row.path) else { continue };
        let Some((tr, _)) = r.value else { continue };
        let Ok(a) = serde_json::from_str::<serde_json::Value>(&tr.data) else { continue };
        let (Some(bpm), Some(first)) = (a["bpm"].as_f64(), a["first_downbeat"].as_f64()) else { continue };
        if a["constant_tempo"] != true || a["duration"].as_f64().is_some_and(|d| d > beatgrid::LONG_RECORDING_S) {
            continue;
        }
        seen += 1;
        if only.as_ref().is_some_and(|o| !o.contains(&seen)) {
            continue;
        }
        let Ok(bytes) = std::fs::read(&row.path) else { continue };
        let ext = Path::new(&row.path).extension().and_then(|x| x.to_str()).map(str::to_ascii_lowercase);
        let Ok((_, buf)) = soundcraft_audio_io::decode(&bytes, ext.as_deref()) else { continue };
        // mixforge's times are on its decoder's timeline, which plays an MP3's priming first.
        let priming = if ext.as_deref() == Some("mp3") {
            soundcraft_audio_io::mp3gain::gapless_priming(&bytes).map_or(0.0, |(s, r)| f64::from(s) / f64::from(r.max(1)))
        } else {
            0.0
        };
        let rate = f64::from(buf.sample_rate);
        let chans = buf.channels.len().max(1) as f32;
        let frames = buf.channels.first().map_or(0, Vec::len);
        let mono: Vec<f32> = (0..frames).map(|i| buf.channels.iter().map(|c| c.get(i).copied().unwrap_or(0.0)).sum::<f32>() / chans).collect();
        drop(buf);
        n += 1;
        let n = if only.is_some() { seen } else { n };
        let t0 = std::time::Instant::now();
        let g = if std::env::var_os("GRID_TIMING").is_some() {
            // Where the time goes: the beat tracker, then the signal's analysis.
            let y = soundcraft_beats::at_network_rate(&mono, rate).unwrap_or_default();
            let heard = model.as_ref().and_then(|m| soundcraft_beats::heard(m, &y, 22_050.0, &|| false).ok());
            let t1 = t0.elapsed().as_secs_f64();
            let g = beatgrid::analyse_guided(&y, 22_050.0, heard.as_ref().map(|h| h as &dyn beatgrid::Guide), &|| false);
            println!("      timing: beat tracker {t1:.2}s, signal {:.2}s", t0.elapsed().as_secs_f64() - t1);
            g
        } else {
            soundcraft_beats::analyse(model.as_ref(), &mono, rate, &|| false)
        };
        let took = t0.elapsed().as_secs_f64();
        slow = slow.max(took);
        let Some(g) = g else {
            none += 1;
            println!("{n:4}  mixforge {bpm:7.3}  built-in: no grid");
            continue;
        };
        let want_first = first - priming;
        if std::env::var_os("GRID_DEBUG").is_some() {
            // Where the kicks fall on mixforge's grid and on the built-in one (16ths of a beat).
            let beat_m = 60.0 / bpm;
            let hist = |origin: f64, beat: f64| {
                let mut h = [0usize; 16];
                for a in beatgrid::kick_attacks(&mono, rate, beat * 0.6) {
                    let f = ((a - origin) / beat).rem_euclid(1.0);
                    if let Some(x) = h.get_mut((f * 16.0) as usize % 16) {
                        *x += 1;
                    }
                }
                h
            };
            println!("      kicks on mixforge's grid {:?}", hist(want_first, beat_m));
            println!("      kicks on built-in grid   {:?}", hist(g.first_downbeat, 60.0 / g.bpm));
        }
        let same_tempo = (g.bpm - bpm).abs() < 0.05;
        let ratio = g.bpm / bpm;
        let is_octave = [0.5, 2.0, 2.0 / 3.0, 1.5, 0.75, 4.0 / 3.0].iter().any(|r| (ratio - r).abs() < 0.002);
        let beat = 60.0 / bpm;
        let d = g.first_downbeat - want_first;
        let beat_err = ((d / beat + 0.5).rem_euclid(1.0) - 0.5) * beat * 1000.0;
        let bars = d / (4.0 * beat);
        let same_bar = (bars - bars.round()).abs() * 4.0 < 0.25;
        if same_tempo {
            tempo_ok += 1;
            if beat_err.abs() < 20.0 {
                beat_ok += 1;
                beat_errs.push(beat_err.abs());
                if same_bar {
                    bar_ok += 1;
                }
            }
        } else if is_octave {
            octave += 1;
        }
        println!(
            "{n:4}  mixforge {bpm:7.3}  built-in {:7.3}  beat {beat_err:+6.1} ms  bar {}  drift {:>5}  {took:.1}s{}",
            g.bpm,
            if same_bar { "same" } else { "OFF " },
            g.drift_ms.map_or("-".into(), |d| format!("{d:.1}")),
            if same_tempo {
                ""
            } else if is_octave {
                "  (related tempo)"
            } else {
                "  TEMPO OFF"
            }
        );
    }
    beat_errs.sort_by(f64::total_cmp);
    let med = beat_errs.get(beat_errs.len() / 2).copied().unwrap_or(f64::NAN);
    println!(
        "\n{n} tracks: tempo {tempo_ok} same ({octave} related, {none} no grid), beats {beat_ok} within 20 ms (median {med:.1} ms), bar start {bar_ok} same; slowest {slow:.1}s"
    );
}
