//! Recording the live mix end to end: the decks played on the audio thread (driven by hand,
//! `harness`), the master into a WAV and the decks' performance into the live-mix log, written
//! by the writer thread. Synthetic tracks only, files in a temporary folder.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use serde_json::Value;
use soundcraft_audio_io::AudioBuffer;
use soundcraft_mix::live_log::LiveTrack;
use soundcraft_mix::{BeatGrid, DeckCmd, DeckId, DeckTrack, HOT_CUES, PreparedDeck};
use soundcraft_model::{ChannelFormat, Session, SourceAudio, TrackKind};
use soundcraft_playback::LivePlan;
use soundcraft_playback::harness::Rig;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

const SR: f64 = 48_000.0;

fn folder(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("djforge-live-mix-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn rig() -> Rig {
    let mut s = Session::new("Live", soundcraft_time::SampleRate::new(48_000).unwrap());
    let t = s.add_track(TrackKind::Instrument, ChannelFormat::Stereo, Some("Keys"));
    Rig::new(s, t).expect("the fake MIDI source")
}

/// A click every beat at `bpm` (a 2 ms burst), `secs` long.
fn clicks(secs: f64, bpm: f64) -> Arc<DeckTrack> {
    let n = (secs * SR) as usize;
    let period = 60.0 * SR / bpm;
    let ch: Vec<f32> = (0..n)
        .map(|i| {
            let into = i as f64 % period;
            if into < 96.0 { (std::f64::consts::TAU * 2_000.0 * into / SR).sin() as f32 * 0.3 } else { 0.0 }
        })
        .collect();
    Arc::new(DeckTrack {
        source: Arc::new(SourceAudio::new(AudioBuffer { sample_rate: 48_000, channels: vec![ch.clone(), ch] })),
        grid: BeatGrid::constant(0.0, period, n as f64),
        bpm: Some(bpm),
        key: None,
        cues: [None; HOT_CUES],
        cue_loops: [None; HOT_CUES],
        title: "Clicks".into(),
        artist: String::new(),
        path: "clicks.wav".into(),
        grid_from: Some("given"),
        stems: None,
        sections: Vec::new(),
    })
}

fn plan(dir: &Path, flush: Duration) -> LivePlan {
    LivePlan {
        wav: dir.join("Live mix 2026-11-27 1530.wav"),
        log: dir.join("Live mix 2026-11-27 1530.djlive.jsonl"),
        started: "2026-11-27 15:30:00".into(),
        tracks: Vec::new(),
        samples: Vec::new(),
        flush,
    }
}

fn wav(path: &Path) -> Vec<Vec<f32>> {
    soundcraft_audio_io::decode(&std::fs::read(path).unwrap(), Some("wav")).unwrap().1.channels
}

fn lines(path: &Path) -> Vec<Value> {
    std::fs::read_to_string(path).unwrap().lines().map(|l| serde_json::from_str(l).unwrap()).collect()
}

fn of_type<'a>(v: &'a [Value], ty: &str) -> Vec<&'a Value> {
    v.iter().filter(|l| l["type"] == ty).collect()
}

#[test]
fn the_wav_is_the_master_output_bit_for_bit_and_the_log_says_what_played() {
    let dir = folder("bits");
    let mut r = rig();
    let t = clicks(10.0, 120.0);
    let prepared = Box::new(PreparedDeck::new(Arc::clone(&t), SR as f32));
    let load = prepared.load();
    r.deck_load(DeckId::A, prepared);
    r.callback();
    let mut p = plan(&dir, Duration::from_millis(200));
    p.tracks.push(LiveTrack {
        load,
        deck: DeckId::A,
        path: t.path.clone(),
        title: t.title.clone(),
        artist: String::new(),
        bpm: t.bpm,
        key: None,
        fp: None,
        frames: t.frames() as u64,
        beats: t.grid.as_ref().unwrap().beats().to_vec(),
    });
    let mut rec = r.start_live(p.clone()).unwrap();
    let mut heard: Vec<f32> = Vec::new();
    for k in 0..400 {
        if k == 20 {
            r.deck(DeckCmd::Play(DeckId::A));
        }
        if k == 200 {
            r.deck(DeckCmd::Fader { deck: DeckId::A, value: 0.5, curve: None });
        }
        heard.extend(r.callback_out());
    }
    rec.request_stop();
    r.callback();
    let done = rec.finish();
    assert_eq!(done.error, None);
    assert_eq!(done.frames, heard.len() as u64 / 2);
    let got = wav(&done.wav);
    let left: Vec<f32> = heard.iter().step_by(2).copied().collect();
    let right: Vec<f32> = heard.iter().skip(1).step_by(2).copied().collect();
    assert!(left.iter().any(|x| *x != 0.0), "the decks played");
    assert_eq!(got, vec![left, right], "the WAV is what was heard, sample for sample");

    let log = lines(&done.log);
    assert_eq!(log[0]["type"], "header");
    assert_eq!((log[0]["rate"].as_u64(), log[0]["xfade"].as_u64()), (Some(48_000), Some(96)));
    assert_eq!(log[1]["type"], "track");
    assert_eq!(log[1]["load"].as_u64(), Some(load));
    let play = of_type(&log, "play");
    assert_eq!(play.len(), 1);
    assert_eq!((play[0]["t"].as_u64(), play[0]["pos"].as_f64()), (Some(20 * 256), Some(0.0)), "on the block it started on");
    assert!(of_type(&log, "mix").iter().any(|m| m["deck"] == "a" && m["fader"].as_f64() == Some(0.5)));
    let end = log.last().unwrap();
    assert_eq!((end["type"].as_str(), end["t"].as_u64()), (Some("end"), Some(done.frames)));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_crash_leaves_a_playable_wav_and_a_log_whole_to_its_last_line() {
    let dir = folder("crash");
    let mut r = rig();
    let t = clicks(10.0, 128.0);
    r.deck_load(DeckId::A, Box::new(PreparedDeck::new(Arc::clone(&t), SR as f32)));
    r.callback();
    let mut rec = r.start_live(plan(&dir, Duration::from_millis(50))).unwrap();
    r.deck(DeckCmd::Play(DeckId::A));
    for _ in 0..200 {
        r.callback();
    }
    // What a crash now leaves on disk: the files as they stand once the writer flushed.
    std::thread::sleep(Duration::from_millis(300));
    let crash = dir.join("crash");
    std::fs::create_dir_all(&crash).unwrap();
    let (cw, cl) = (crash.join("mix.wav"), crash.join("mix.djlive.jsonl"));
    std::fs::copy(&rec.wav, &cw).unwrap();
    std::fs::copy(&rec.log, &cl).unwrap();
    for _ in 0..50 {
        r.callback();
    }
    // Dropped without being stopped: it stops and finishes the files.
    let (wav_path, log_path) = (rec.wav.clone(), rec.log.clone());
    rec.request_stop();
    r.callback();
    drop(rec);
    let full = wav(&wav_path);
    assert_eq!(full[0].len(), 250 * 256, "every block recorded until the stop");
    assert_eq!(lines(&log_path).last().unwrap()["type"], "end");

    // The crash's log reads whole to its last line, without an end.
    let text = std::fs::read_to_string(&cl).unwrap();
    let parsed: Vec<Value> = text.lines().filter_map(|l| serde_json::from_str(l).ok()).collect();
    assert_eq!(parsed.len(), text.lines().count(), "every line written is whole");
    assert!(of_type(&parsed, "play").len() == 1 && of_type(&parsed, "end").is_empty());
    // Its WAV plays as it is: its header covers what was written by the last flush (recovery
    // puts it right from the file's length: decks.recover_recording).
    let recovered = wav(&cw);
    assert!(recovered[0].len() >= 200 * 256, "{}", recovered[0].len());
    assert_eq!(recovered[0], full[0][..recovered[0].len()], "the start of the recording, as it was");
    let _ = std::fs::remove_dir_all(&dir);
}

// ---- the arrangement built from a live mix ---------------------------------------------------

/// A click track at `bpm` (2 ms bursts of `hz`, every beat from 0) written to `dir/name` and read
/// back as a deck plays it (so deck and arrangement play the same samples).
fn click_file(dir: &Path, name: &str, bpm: f64, hz: f64, secs: f64) -> Arc<DeckTrack> {
    let n = (secs * SR) as usize;
    let period = 60.0 * SR / bpm;
    let ch: Vec<f32> = (0..n)
        .map(|i| {
            let into = i as f64 % period;
            if into < 96.0 { (std::f64::consts::TAU * hz * into / SR).sin() as f32 * 0.3 } else { 0.0 }
        })
        .collect();
    let path = dir.join(name);
    let buf = AudioBuffer { sample_rate: 48_000, channels: vec![ch.clone(), ch] };
    std::fs::write(&path, soundcraft_audio_io::encode(&buf, &soundcraft_audio_io::EncodeOptions::default()).unwrap()).unwrap();
    let decoded = soundcraft_audio_io::decode(&std::fs::read(&path).unwrap(), Some("wav")).unwrap().1;
    let frames = decoded.frames();
    Arc::new(DeckTrack {
        source: Arc::new(SourceAudio::new(decoded)),
        grid: BeatGrid::constant(0.0, period, frames as f64),
        bpm: Some(bpm),
        key: None,
        cues: [None; HOT_CUES],
        cue_loops: [None; HOT_CUES],
        title: name.into(),
        artist: String::new(),
        path: path.to_string_lossy().into_owned(),
        grid_from: Some("given"),
        stems: None,
        sections: Vec::new(),
    })
}

fn live_track(t: &DeckTrack, load: u64, deck: DeckId) -> LiveTrack {
    LiveTrack {
        load,
        deck,
        path: t.path.clone(),
        title: t.title.clone(),
        artist: String::new(),
        bpm: t.bpm,
        key: None,
        fp: None,
        frames: t.frames() as u64,
        beats: t.grid.as_ref().unwrap().beats().to_vec(),
    }
}

/// A 1 ms envelope (|x| averaged) of `x`.
fn envelope(x: &[f32]) -> Vec<f32> {
    x.chunks(48).map(|c| c.iter().map(|v| v.abs()).sum::<f32>() / c.len() as f32).collect()
}

/// The lag (ms, `b` against `a`) within ±`max` ms where their envelopes correlate best, and that
/// correlation (normalised).
fn best_lag(a: &[f32], b: &[f32], max: i64) -> (i64, f64) {
    let (ea, eb) = (envelope(a), envelope(b));
    let mut best = (0, f64::MIN);
    for lag in -max..=max {
        let (mut s, mut na, mut nb) = (0.0f64, 0.0f64, 0.0f64);
        for (i, x) in ea.iter().enumerate() {
            let Some(y) = usize::try_from(i as i64 + lag).ok().and_then(|j| eb.get(j)) else { continue };
            s += f64::from(*x) * f64::from(*y);
            na += f64::from(*x) * f64::from(*x);
            nb += f64::from(*y) * f64::from(*y);
        }
        let c = s / (na.sqrt() * nb.sqrt()).max(1e-12);
        if c > best.1 {
            best = (lag, c);
        }
    }
    best
}

#[test]
fn a_scripted_set_builds_into_an_arrangement_that_sounds_like_the_recording() {
    use soundcraft_mix::{EqBand, HotCueAction, LoopAction};
    let dir = folder("set");
    let mut r = rig();
    let (ta, tb) = (click_file(&dir, "a.wav", 128.0, 2_000.0, 40.0), click_file(&dir, "b.wav", 125.0, 3_000.0, 40.0));
    let (pa, pb) = (Box::new(PreparedDeck::new(Arc::clone(&ta), SR as f32)), Box::new(PreparedDeck::new(Arc::clone(&tb), SR as f32)));
    let (la, lb) = (pa.load(), pb.load());
    r.deck_load(DeckId::A, pa);
    r.deck_load(DeckId::B, pb);
    r.callback();
    let mut p = plan(&dir, Duration::from_millis(200));
    p.tracks = vec![live_track(&ta, la, DeckId::A), live_track(&tb, lb, DeckId::B)];
    let mut rec = r.start_live(p).unwrap();
    // The set, a callback (256 frames, 5.33 ms) at a time.
    let cb = |s: f64| (s * SR / 256.0) as usize;
    let script: Vec<(usize, Vec<DeckCmd>)> = vec![
        (cb(0.2), vec![DeckCmd::Play(DeckId::A)]),
        (
            cb(3.0),
            vec![
                DeckCmd::Sync { deck: DeckId::B, on: true },
                DeckCmd::Fader { deck: DeckId::B, value: 0.0, curve: None },
                DeckCmd::Eq { deck: DeckId::B, band: EqBand::Low, db: -80.0 },
            ],
        ),
        (cb(4.0), vec![DeckCmd::Play(DeckId::B)]),
        (cb(8.0), vec![DeckCmd::Eq { deck: DeckId::B, band: EqBand::Low, db: 0.0 }, DeckCmd::Eq { deck: DeckId::A, band: EqBand::Low, db: -80.0 }]),
        (cb(12.0), vec![DeckCmd::HotCue { deck: DeckId::B, n: 0, action: HotCueAction::Set, seq: 1 }]),
        (cb(14.0), vec![DeckCmd::Pause(DeckId::A)]),
        (cb(15.0), vec![DeckCmd::Loop { deck: DeckId::B, action: LoopAction::Beats(4.0) }]),
        (cb(19.0), vec![DeckCmd::Loop { deck: DeckId::B, action: LoopAction::Exit }]),
        (cb(20.0), vec![DeckCmd::HotCue { deck: DeckId::B, n: 0, action: HotCueAction::Jump, seq: 0 }]),
    ];
    let total = cb(24.0);
    for k in 0..total {
        for (at, cmds) in &script {
            if *at == k {
                for c in cmds {
                    r.deck(*c);
                }
            }
        }
        // The crossfade: B's fader up over 4 to 10 s, A's down over 10 to 14 s.
        let s = k as f64 * 256.0 / SR;
        if (4.0..=10.0).contains(&s) {
            r.deck(DeckCmd::Fader { deck: DeckId::B, value: ((s - 4.0) / 6.0) as f32, curve: None });
        }
        if (10.0..=14.0).contains(&s) {
            r.deck(DeckCmd::Fader { deck: DeckId::A, value: (1.0 - (s - 10.0) / 4.0) as f32, curve: None });
        }
        r.callback();
    }
    rec.request_stop();
    r.callback();
    let done = rec.finish();
    assert_eq!(done.error, None);

    let log = lines(&done.log);
    let jumps_b = of_type(&log, "jump").iter().filter(|j| j["deck"] == "b").count();
    assert!(jumps_b >= 3, "two loop seams and the hot cue jump: {jumps_b}");

    let mut e = soundcraft_engine::Engine::default();
    let report = e.execute("decks.build_arrangement", &serde_json::json!({"log": done.log})).unwrap();
    let s = e.session();
    assert_eq!(s.name, "Live mix 2026-11-27 1530");
    let (a, b, refr) = (s.track_by_name("Deck A").unwrap(), s.track_by_name("Deck B").unwrap(), s.track_by_name("Live mix (recorded)").unwrap());
    assert!(refr.mixer.mute, "the reference is muted: the decks play");
    let lead = report["lead"].as_i64().unwrap();
    // Clips: A played once; B once, then a clip after each jump.
    assert_eq!(a.clips().len(), 1, "{report}");
    assert_eq!(b.clips().len(), 1 + jumps_b, "{report}");
    let ca = &a.clips()[0];
    assert_eq!(ca.start, (cb(0.2) * 256) as i64 + lead);
    assert!(ca.warp.is_some() && b.clips().iter().all(|c| c.warp.is_some()), "beat-locked");
    // A ends where it paused (its 2 ms fade); B's loop passes are 4 beats of 128 bpm long.
    assert!((ca.end() - ((cb(14.0) * 256) as i64 + lead + 96)).abs() <= 1, "{} {}", ca.end(), lead);
    let loop_len = (4.0 * 60.0 / 128.0 * SR) as i64;
    let passes: Vec<i64> = b.clips().iter().map(|c| c.length).filter(|l| (l - loop_len).abs() < 48).collect();
    assert!(!passes.is_empty(), "{:?}", b.clips().iter().map(|c| c.length).collect::<Vec<_>>());
    // The tempo map: A at 128 throughout, B synced to it.
    assert!((report["tempo"]["start_bpm"].as_f64().unwrap() - 128.0).abs() < 0.01, "{report}");
    assert_eq!(report["tempo"]["changes"], 1, "{report}");
    // Bars on A's bars: its first downbeat (played from 0) is on a bar line.
    let bb = s.tempo.bar_beat_at(ca.start, s.sample_rate);
    assert_eq!((bb.beat, bb.tick), (1, 0), "{bb:?}");
    // Automation: B's fader rises, A's low is killed at the swap.
    let lane =
        |t: &soundcraft_model::Track, param: &str| t.lane(&soundcraft_model::AutoParam::Plugin { slot: 1, param: param.into() }).cloned().unwrap();
    let fb = lane(b, "fader");
    assert!(fb.points.len() >= 2 && fb.points.len() < 400, "{}", fb.points.len());
    let at = |s: f64| (s * SR) as i64 + lead;
    assert!(fb.value_at(at(4.1), 1.0) < 0.1 && fb.value_at(at(11.0), 0.0) > 0.99);
    assert!((fb.value_at(at(7.0), 0.0) - 0.5).abs() < 0.05, "{}", fb.value_at(at(7.0), 0.0));
    let la = lane(a, "eq_low");
    assert!(la.value_at(at(7.9), 0.0) > -1.0 && la.value_at(at(8.1), 0.0) < -79.0);
    assert_eq!(a.mixer.inserts[1].as_ref().unwrap().plugin, "dj_channel");
    // One transition, A into B, the bass swap at 8 s.
    let tr = &s.dj.transitions;
    assert_eq!(tr.len(), 1, "{report}");
    assert_eq!((tr[0].out_track, tr[0].in_track), (a.id, b.id));
    let bar_of = |x: f64| s.tempo.bar_beat_at(at(x), s.sample_rate).bar;
    assert!((tr[0].entry_bar - bar_of(4.0)).abs() <= 1 && (tr[0].hit_bar() - bar_of(8.0)).abs() <= 1, "{:?} {report}", tr[0]);
    assert!(tr[0].gone_bar() > tr[0].hit_bar());

    // Offline, the arrangement sounds like the recording: the WAV's frame t + latency is the
    // timeline's t + lead.
    let latency = report["latency"].as_i64().unwrap();
    let wavd = wav(&done.wav);
    let render = soundcraft_mix::render_range(s, soundcraft_time::Range::new(0, lead + (total * 256) as i64), 512);
    let mut lags = Vec::new();
    for (from, to) in [(1.0, 3.5), (5.0, 7.0), (16.0, 18.5), (20.5, 23.0)] {
        let (t0, t1) = ((from * SR) as usize, (to * SR) as usize);
        let heard = &wavd[0][t0 + latency as usize..t1 + latency as usize];
        let arr = &render[0][t0 + lead as usize..t1 + lead as usize];
        let (lag, corr) = best_lag(heard, arr, 20);
        lags.push((from, lag, corr));
        assert!(lag.abs() <= 3 && corr > 0.8, "{from} to {to} s: lag {lag} ms, correlation {corr:.3}");
    }
    eprintln!("render vs recording (from s, lag ms, envelope correlation): {lags:?}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_name_taken_meanwhile_records_under_the_next_free_one() {
    let dir = folder("race");
    let mut r = rig();
    let p = plan(&dir, Duration::from_millis(200));
    std::fs::write(&p.wav, b"someone else's").unwrap();
    let mut rec = r.start_live(p.clone()).unwrap();
    assert!(rec.wav.ends_with("Live mix 2026-11-27 1530 (2).wav"), "{}", rec.wav.display());
    assert!(rec.log.ends_with("Live mix 2026-11-27 1530 (2).djlive.jsonl"), "{}", rec.log.display());
    assert!(!p.log.exists(), "no log without its WAV");
    for _ in 0..10 {
        r.callback();
    }
    rec.request_stop();
    r.callback();
    let done = rec.finish();
    assert_eq!((done.error, done.frames), (None, 10 * 256));
    assert_eq!(std::fs::read(&p.wav).unwrap(), b"someone else's", "never written over");
    assert_eq!(lines(&done.log)[0]["wav"], "Live mix 2026-11-27 1530 (2).wav");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_set_with_an_echo_throw_and_a_roll_builds_into_beat_fx_automation_that_sounds_like_the_recording() {
    use soundcraft_mix::{FxChannel, FxCmd, FxKind};
    let dir = folder("fx");
    let mut r = rig();
    let ta = click_file(&dir, "a.wav", 128.0, 2_000.0, 30.0);
    let pa = Box::new(PreparedDeck::new(Arc::clone(&ta), SR as f32));
    let la = pa.load();
    r.deck_load(DeckId::A, pa);
    r.callback();
    let mut p = plan(&dir, Duration::from_millis(200));
    p.tracks = vec![live_track(&ta, la, DeckId::A)];
    let mut rec = r.start_live(p).unwrap();
    let cb = |s: f64| (s * SR / 256.0) as usize;
    let fx = |c: FxCmd| DeckCmd::Fx(c);
    let script: Vec<(usize, Vec<DeckCmd>)> = vec![
        (cb(0.2), vec![DeckCmd::Play(DeckId::A)]),
        // The echo throw: on, the fader pulled, off; the tail rings out.
        (cb(2.0), vec![fx(FxCmd::Select(FxKind::Echo)), fx(FxCmd::Beats(0.5)), fx(FxCmd::Depth(0.8)), fx(FxCmd::On(true))]),
        (cb(2.5), vec![DeckCmd::Fader { deck: DeckId::A, value: 0.0, curve: None }]),
        (cb(3.0), vec![fx(FxCmd::On(false))]),
        (cb(5.0), vec![DeckCmd::Fader { deck: DeckId::A, value: 1.0, curve: None }]),
        // A roll on the master.
        (
            cb(7.0),
            vec![
                fx(FxCmd::Channel(FxChannel::Master)),
                fx(FxCmd::Select(FxKind::Roll)),
                fx(FxCmd::Beats(0.75)),
                fx(FxCmd::Depth(1.0)),
                fx(FxCmd::On(true)),
            ],
        ),
        (cb(9.0), vec![fx(FxCmd::On(false))]),
    ];
    let total = cb(12.0);
    for k in 0..total {
        for (at, cmds) in &script {
            if *at == k {
                for c in cmds {
                    r.deck(*c);
                }
            }
        }
        r.callback();
    }
    rec.request_stop();
    r.callback();
    let done = rec.finish();
    assert_eq!(done.error, None);
    let log = lines(&done.log);
    let fxl = of_type(&log, "fx");
    assert!(fxl.iter().any(|l| l["effect"] == "echo" && l["on"] == true && l["channel"] == "a"), "{fxl:?}");
    assert!(fxl.iter().any(|l| l["effect"] == "roll" && l["on"] == true && l["channel"] == "master" && l["beats"] == 0.75), "{fxl:?}");

    let mut e = soundcraft_engine::Engine::default();
    let report = e.execute("decks.build_arrangement", &serde_json::json!({"log": done.log})).unwrap();
    let s = e.session();
    let a = s.track_by_name("Deck A").unwrap();
    assert_eq!(report["fx"]["tracks"].as_array().map(Vec::len), Some(2), "{report}");
    assert_eq!(a.mixer.inserts[2].as_ref().unwrap().plugin, "beat_fx");
    let m = s.master().unwrap();
    assert_eq!(m.mixer.inserts[0].as_ref().unwrap().plugin, "beat_fx", "the master's before its limiter");
    assert_eq!(m.mixer.inserts[1].as_ref().unwrap().plugin, "maximizer");
    let lead = report["lead"].as_i64().unwrap();
    let at = |x: f64| (x * SR) as i64 + lead;
    let lane =
        |t: &soundcraft_model::Track, slot: u8, param: &str| t.lane(&soundcraft_model::AutoParam::Plugin { slot, param: param.into() }).cloned();
    let on_a = lane(a, 2, "on").unwrap();
    assert!(on_a.value_at(at(1.9), 0.0) < 0.5 && on_a.value_at(at(2.1), 0.0) > 0.5 && on_a.value_at(at(3.1), 1.0) < 0.5);
    assert!(lane(a, 1, "xfade").is_none(), "the crossfader moved after the Beat FX");
    assert!(lane(a, 2, "xfade").is_some());
    let on_m = lane(m, 0, "on").unwrap();
    assert!(on_m.value_at(at(6.9), 0.0) < 0.5 && on_m.value_at(at(8.0), 0.0) > 0.5 && on_m.value_at(at(9.1), 1.0) < 0.5);
    assert_eq!(lane(m, 0, "effect").unwrap().value_at(at(8.0), 0.0), 6.0, "Roll");
    assert_eq!(lane(m, 0, "beats").unwrap().value_at(at(8.0), 0.0), 3.0, "3/4");

    // Offline, the effects sound as they did: the echo's tail with the fader down, the roll.
    let latency = report["latency"].as_i64().unwrap();
    let wavd = wav(&done.wav);
    let render = soundcraft_mix::render_range(s, soundcraft_time::Range::new(0, lead + (total * 256) as i64), 256);
    let mut lags = Vec::new();
    for (from, to) in [(1.0, 2.0), (2.6, 4.5), (7.1, 9.0), (9.6, 11.5)] {
        let (t0, t1) = ((from * SR) as usize, (to * SR) as usize);
        let heard = &wavd[0][t0 + latency as usize..t1 + latency as usize];
        let arr = &render[0][t0 + lead as usize..t1 + lead as usize];
        assert!(heard.iter().any(|v| v.abs() > 0.02), "{from} s: something to hear");
        let (lag, corr) = best_lag(heard, arr, 20);
        lags.push((from, lag, corr));
        assert!(lag.abs() <= 12 && corr > 0.7, "{from} to {to} s: lag {lag} ms, correlation {corr:.3}");
    }
    // The roll was heard (and rendered): a click every 3/4 beat (35 ms × 10), not every beat.
    let (r0, r1) = ((7.3 * SR) as usize, (8.9 * SR) as usize);
    let onsets = |x: &[f32]| {
        let loud: Vec<bool> = x.chunks(480).map(|c| c.iter().any(|v| v.abs() > 0.05)).collect();
        (1..loud.len()).filter(|&i| loud[i] && !loud[i - 1]).collect::<Vec<usize>>()
    };
    for x in [&wavd[0][r0 + latency as usize..r1 + latency as usize], &render[0][r0 + lead as usize..r1 + lead as usize]] {
        let o = onsets(x);
        assert!(o.len() >= 3 && o.windows(2).all(|w| (w[1] as i64 - w[0] as i64 - 35).abs() <= 1), "rolled at 3/4: {o:?}");
    }
    eprintln!("Beat FX: render vs recording (from s, lag ms, envelope correlation): {lags:?}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn fx_on_an_unsynced_deck_keep_its_own_tempo_and_beat_in_the_arrangement() {
    use soundcraft_mix::{FxChannel, FxCmd, FxKind};
    let dir = folder("fx-own-tempo");
    let mut r = rig();
    let (ta, tb) = (click_file(&dir, "a.wav", 128.0, 2_000.0, 30.0), click_file(&dir, "b.wav", 125.0, 3_000.0, 30.0));
    let (pa, pb) = (Box::new(PreparedDeck::new(Arc::clone(&ta), SR as f32)), Box::new(PreparedDeck::new(Arc::clone(&tb), SR as f32)));
    let (la, lb) = (pa.load(), pb.load());
    r.deck_load(DeckId::A, pa);
    r.deck_load(DeckId::B, pb);
    r.callback();
    let mut p = plan(&dir, Duration::from_millis(200));
    p.tracks = vec![live_track(&ta, la, DeckId::A), live_track(&tb, lb, DeckId::B)];
    let mut rec = r.start_live(p).unwrap();
    let cb = |s: f64| (s * SR / 256.0) as usize;
    let fx = |c: FxCmd| DeckCmd::Fx(c);
    // A plays first (the arrangement's tempo, 128) but silent; B plays at its own 125, unsynced.
    let script: Vec<(usize, Vec<DeckCmd>)> = vec![
        (cb(0.2), vec![DeckCmd::Play(DeckId::A), DeckCmd::Fader { deck: DeckId::A, value: 0.0, curve: None }]),
        (cb(0.5), vec![DeckCmd::Play(DeckId::B)]),
        (
            cb(2.0),
            vec![
                fx(FxCmd::Channel(FxChannel::B)),
                fx(FxCmd::Select(FxKind::Echo)),
                fx(FxCmd::Beats(0.5)),
                fx(FxCmd::Depth(0.8)),
                fx(FxCmd::On(true)),
            ],
        ),
        (cb(2.6), vec![fx(FxCmd::On(false))]),
        (cb(6.0), vec![fx(FxCmd::Select(FxKind::Trans)), fx(FxCmd::Beats(0.25)), fx(FxCmd::Depth(1.0)), fx(FxCmd::On(true))]),
        (cb(8.0), vec![fx(FxCmd::On(false))]),
    ];
    let total = cb(10.0);
    for k in 0..total {
        for (at, cmds) in &script {
            if *at == k {
                for c in cmds {
                    r.deck(*c);
                }
            }
        }
        r.callback();
    }
    rec.request_stop();
    r.callback();
    let done = rec.finish();
    assert_eq!(done.error, None);

    let mut e = soundcraft_engine::Engine::default();
    let report = e.execute("decks.build_arrangement", &serde_json::json!({"log": done.log})).unwrap();
    let s = e.session();
    assert!((report["tempo"]["start_bpm"].as_f64().unwrap() - 128.0).abs() < 0.01, "{report}");
    let b = s.track_by_name("Deck B").unwrap();
    assert_eq!(b.mixer.inserts[2].as_ref().unwrap().plugin, "beat_fx");
    let lead = report["lead"].as_i64().unwrap();
    let at = |x: f64| (x * SR) as i64 + lead;
    let bpm = b.lane(&soundcraft_model::AutoParam::Plugin { slot: 2, param: "bpm".into() }).cloned().unwrap();
    assert!((bpm.value_at(at(3.0), 0.0) - 125.0).abs() < 0.05, "B's own tempo: {}", bpm.value_at(at(3.0), 0.0));

    let latency = report["latency"].as_i64().unwrap();
    let wavd = wav(&done.wav);
    let render = soundcraft_mix::render_range(s, soundcraft_time::Range::new(0, lead + (total * 256) as i64), 256);
    let mut lags = Vec::new();
    for (from, to) in [(2.7, 4.5), (6.2, 8.0)] {
        let (t0, t1) = ((from * SR) as usize, (to * SR) as usize);
        let heard = &wavd[0][t0 + latency as usize..t1 + latency as usize];
        let arr = &render[0][t0 + lead as usize..t1 + lead as usize];
        let (lag, corr) = best_lag(heard, arr, 20);
        lags.push((from, lag, corr));
        assert!(lag.abs() <= 3 && corr > 0.9, "{from} to {to} s: lag {lag} ms, correlation {corr:.3}");
    }
    eprintln!("Beat FX on an unsynced deck: render vs recording (from s, lag ms, envelope correlation): {lags:?}");
    let _ = std::fs::remove_dir_all(&dir);
}
