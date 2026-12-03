//! Compares djforge's keys ([`soundcraft_dsp::tonal::key`]) and energy levels
//! ([`soundcraft_dsp::energy`]) with Mixed In Key's, beside mixforge's keys. Read only: the
//! libraries and the music files are only read. With a CSV path it also writes each track's
//! energy measures beside Mixed In Key's level, for calibrating the energy model again.
//!
//! `cargo run --release -p soundcraft-engine --example key_compare -- [max tracks] [features.csv]`

use soundcraft_dsp::{energy, tonal};
use std::collections::HashMap;
use std::io::Write;
use std::path::Path;

fn camelot(code: &str) -> Option<(u8, bool)> {
    let c = code.trim().to_ascii_uppercase();
    let minor = c.ends_with('A');
    let n: u8 = c.strip_suffix(['A', 'B'])?.parse().ok()?;
    (1..=12).contains(&n).then_some((n, minor))
}

/// Same key, a step round the wheel, the relative, or another: 0..=3.
fn relation(a: &str, b: &str) -> usize {
    match (camelot(a), camelot(b)) {
        (Some(x), Some(y)) if x == y => 0,
        (Some((n, m)), Some((o, p))) if m == p && ((n % 12) + 1 == o || (o % 12) + 1 == n) => 1,
        (Some((n, _)), Some((o, _))) if n == o => 2,
        _ => 3,
    }
}

fn main() {
    let mut args = std::env::args().skip(1);
    let max: usize = args.next().and_then(|n| n.parse().ok()).unwrap_or(usize::MAX);
    let mut csv = args.next().and_then(|p| std::fs::File::create(p).ok());
    if let Some(f) = csv.as_mut() {
        let _ = writeln!(f, "mik_energy,bpm,lufs,loud_lufs,brightness");
    }
    let mik_db = soundcraft_library::default_mik_db().unwrap_or_default();
    let mik: HashMap<String, (Option<String>, Option<i64>)> = soundcraft_library::mik_songs(&mik_db)
        .map(|r| r.value)
        .unwrap_or_default()
        .into_iter()
        .map(|s| (soundcraft_library::path_key(&s.file), (s.camelot, s.energy)))
        .collect();
    let lib = soundcraft_library::Library::new(soundcraft_library::default_db().unwrap_or_default());
    let rows = lib.summaries().map(|r| r.value).unwrap_or_default();
    let (mut ours, mut theirs, mut energies) = ([0usize; 4], [0usize; 4], [0usize; 3]);
    let mut n = 0;
    for row in &rows {
        if n >= max {
            break;
        }
        let Some((Some(mik_key), mik_energy)) = mik.get(&soundcraft_library::path_key(&row.path)).cloned() else { continue };
        if row.duration.is_some_and(|d| d > 900.0) {
            continue;
        }
        let Ok(bytes) = std::fs::read(&row.path) else { continue };
        let ext = Path::new(&row.path).extension().and_then(|x| x.to_str()).map(str::to_ascii_lowercase);
        let Ok((_, buf)) = soundcraft_audio_io::decode(&bytes, ext.as_deref()) else { continue };
        let rate = f64::from(buf.sample_rate);
        let frames = buf.channels.first().map_or(0, Vec::len);
        let chans = buf.channels.len().max(1) as f32;
        let mono: Vec<f32> = (0..frames).map(|i| buf.channels.iter().map(|c| c.get(i).copied().unwrap_or(0.0)).sum::<f32>() / chans).collect();
        n += 1;
        let mut line = format!("{n:4}  MIK {mik_key:>3} {:>2}", mik_energy.map_or("-".into(), |e| e.to_string()));
        if let Some(k) = tonal::key(&mono, rate, &|| false) {
            let code = k.key.camelot();
            let rel = relation(&mik_key, &code);
            if let Some(x) = ours.get_mut(rel) {
                *x += 1;
            }
            line.push_str(&format!("  djforge {code:>3} ({:.2})", k.confidence));
        }
        if let Some(mf) = row.camelot.as_deref() {
            if let Some(x) = theirs.get_mut(relation(&mik_key, mf)) {
                *x += 1;
            }
            line.push_str(&format!("  mixforge {mf:>3}"));
        }
        let ch: Vec<&[f32]> = buf.channels.iter().map(Vec::as_slice).collect();
        if let Some(e) = energy::measure(&ch, rate, row.bpm, &|| false) {
            line.push_str(&format!("  energy {:>2} ({:.1} LUFS, loud {:.1}, bright {:.3})", e.level, e.lufs, e.loud_lufs, e.brightness));
            if let Some(m) = mik_energy {
                let d = (i64::from(e.level) - m).unsigned_abs() as usize;
                if let Some(x) = energies.get_mut(d.min(2)) {
                    *x += 1;
                }
                if let Some(f) = csv.as_mut() {
                    let _ = writeln!(f, "{m},{},{:.2},{:.2},{:.4}", row.bpm.unwrap_or(0.0), e.lufs, e.loud_lufs, e.brightness);
                }
            }
        }
        println!("{line}");
    }
    let pct = |t: &[usize], k: usize| t.iter().take(k).sum::<usize>() as f64 * 100.0 / t.iter().sum::<usize>().max(1) as f64;
    println!("\n{n} tracks with Mixed In Key's key");
    println!("  key, djforge:  same {:.0}%, mixes (adjacent or relative too) {:.0}%  {ours:?}", pct(&ours, 1), pct(&ours, 3));
    println!("  key, mixforge: same {:.0}%, mixes {:.0}%  {theirs:?}", pct(&theirs, 1), pct(&theirs, 3));
    println!("  energy, djforge: same {:.0}%, within one {:.0}%  {energies:?}", pct(&energies, 1), pct(&energies, 2));
}
