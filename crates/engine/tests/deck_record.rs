//! `decks.record`, `decks.recording` and `decks.recover_recording`: file names that never write
//! over a file, the registry of recordings under way, and finishing one a crash cut short.
//! Temporary folders only.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use serde_json::json;
use soundcraft_engine::cmd::deck_record::{AfterRecording, LiveRecordRequest};
use soundcraft_engine::{Engine, TransportRequest};
use std::path::PathBuf;

fn folder(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("djforge-deck-record-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn engine(dir: &std::path::Path) -> Engine {
    let mut e = Engine::default();
    e.live_audio = true;
    e.set_live_recordings_dir(dir.join("recordings"));
    e.set_live_registry(dir.join("settings").join("live-recordings.json"));
    e.set_live_clock(Some("2026-11-27 15:30:12".into()));
    e
}

fn started(e: &mut Engine) -> (String, String) {
    e.transport_requests
        .drain(..)
        .find_map(|r| match r {
            TransportRequest::LiveRecord(LiveRecordRequest::Start { wav, log, .. }) => Some((wav, log)),
            _ => None,
        })
        .expect("a start for the host")
}

#[test]
fn recording_names_never_write_over_a_file_and_toggle() {
    let dir = folder("names");
    let mut e = engine(&dir);
    let rec = dir.join("recordings");
    std::fs::create_dir_all(&rec).unwrap();
    std::fs::write(rec.join("Live mix 2026-11-27 1530.wav"), b"Marty's").unwrap();
    let v = e.execute("decks.record", &json!({})).unwrap();
    assert_eq!(v["recording"], true);
    let (wav, log) = started(&mut e);
    assert!(wav.ends_with("Live mix 2026-11-27 1530 (2).wav"), "{wav}");
    assert!(log.ends_with("Live mix 2026-11-27 1530 (2).djlive.jsonl"), "{log}");
    assert_eq!(std::fs::read(rec.join("Live mix 2026-11-27 1530.wav")).unwrap(), b"Marty's");
    assert!(e.execute("decks.record", &json!({"on": true})).is_err(), "already recording");
    // While it records it is listed; this run's own is not unfinished.
    assert!(e.live_unfinished().is_empty());
    let st = e.execute("decks.recording", &json!({})).unwrap();
    assert_eq!((st["recording"].as_bool(), st["log"].as_str()), (Some(true), Some(log.as_str())));
    // Toggled off: the host is asked to stop.
    let v = e.execute("decks.record", &json!({"then": "keep"})).unwrap();
    assert_eq!(v["stopping"], true);
    assert!(e.transport_requests.contains(&TransportRequest::LiveRecord(LiveRecordRequest::Stop { then: AfterRecording::Keep })));
    assert_eq!(e.live_rec_finished(wav.clone(), log.clone(), 12.0, None), AfterRecording::Keep);
    let st = e.execute("decks.recording", &json!({})).unwrap();
    assert_eq!((st["recording"].as_bool(), st["last"]["log"].as_str()), (Some(false), Some(log.as_str())));
    assert!(e.execute("decks.record", &json!({"on": false})).is_err(), "not recording");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn recording_needs_the_apps_audio_engine() {
    let dir = folder("headless");
    let mut e = engine(&dir);
    e.live_audio = false;
    assert!(e.execute("decks.record", &json!({"on": true})).is_err());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_recording_a_crash_cut_short_is_listed_and_recovered() {
    let dir = folder("crash");
    let mut e = engine(&dir);
    e.execute("decks.record", &json!({})).unwrap();
    let (wav, log) = started(&mut e);
    // What a crash leaves: a WAV whose header covers 100 frames of 300, a log without its end
    // and a last line cut off.
    let mut bytes = soundcraft_audio_io::wav_float_header(2, 48_000, 100).unwrap();
    let audio: Vec<f32> = (0..600).map(|i| i as f32 / 1000.0).collect();
    bytes.extend(audio.iter().flat_map(|x| x.to_le_bytes()));
    std::fs::create_dir_all(std::path::Path::new(&wav).parent().unwrap()).unwrap();
    std::fs::write(&wav, &bytes).unwrap();
    let name = std::path::Path::new(&wav).file_name().unwrap().to_string_lossy().into_owned();
    let head =
        format!("{{\"type\":\"header\",\"version\":1,\"rate\":48000,\"channels\":2,\"xfade\":96,\"wav\":{},\"started\":\"x\"}}\n", json!(name));
    std::fs::write(&log, format!("{head}{{\"type\":\"play\",\"t\":0,\"deck\":\"a\",\"load\":1,\"pos\":0,\"rate\":1}}\n{{\"type\":\"pos\",\"t\":2"))
        .unwrap();
    // The next run: the registry still lists it.
    let mut next = engine(&dir);
    assert_eq!(next.live_unfinished(), vec![(wav.clone(), log.clone())]);
    let v = next.execute("decks.recover_recording", &json!({"log": log})).unwrap();
    assert_eq!(v["frames"], 300);
    let decoded = soundcraft_audio_io::decode(&std::fs::read(&wav).unwrap(), Some("wav")).unwrap().1.channels;
    assert_eq!(decoded[0].len(), 300, "the header covers every frame written");
    assert_eq!(decoded[1][299], 0.599);
    let text = std::fs::read_to_string(&log).unwrap();
    let last: serde_json::Value = serde_json::from_str(text.lines().last().unwrap()).unwrap();
    assert_eq!((last["type"].as_str(), last["t"].as_u64()), (Some("end"), Some(300)));
    assert!(next.live_unfinished().is_empty(), "no longer listed");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn building_never_replaces_unsaved_work_unasked() {
    let dir = folder("dirty");
    let log = dir.join("Live mix 2026-11-27 1530.djlive.jsonl");
    let head =
        "{\"type\":\"header\",\"version\":1,\"rate\":48000,\"channels\":2,\"xfade\":96,\"wav\":\"Live mix 2026-11-27 1530.wav\",\"started\":\"x\"}";
    std::fs::write(&log, format!("{head}\n{{\"type\":\"end\",\"t\":0,\"lost_audio\":0,\"lost_blocks\":0}}\n")).unwrap();
    let mut e = engine(&dir);
    e.execute("track.new", &json!({"kind": "audio", "name": "Marty's work"})).unwrap();
    assert!(e.is_dirty());
    let err = e.execute("decks.build_arrangement", &json!({"log": log})).unwrap_err();
    assert!(matches!(err, soundcraft_engine::EngineError::WouldReplace { .. }), "{err}");
    assert!(e.session().track_by_name("Marty's work").is_some(), "untouched");
    let v = e.execute("decks.build_arrangement", &json!({"log": log, "replace": true})).unwrap();
    assert_eq!(e.session().name, "Live mix 2026-11-27 1530");
    assert!(e.session().track_by_name("Deck A").is_some() && !e.is_dirty(), "{v}");
    let _ = std::fs::remove_dir_all(&dir);
}
