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
        title: "Clicks".into(),
        artist: String::new(),
        path: "clicks.wav".into(),
        grid_from: Some("given"),
        sections: Vec::new(),
    })
}

fn plan(dir: &Path, flush: Duration) -> LivePlan {
    LivePlan {
        wav: dir.join("Live mix 2026-11-27 1530.wav"),
        log: dir.join("Live mix 2026-11-27 1530.djlive.jsonl"),
        started: "2026-11-27 15:30:00".into(),
        tracks: Vec::new(),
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
    // Neither file is made over one that exists.
    assert!(r.start_live(p.clone()).is_err());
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
