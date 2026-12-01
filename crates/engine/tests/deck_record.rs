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
    // The next run: the registry still lists it, once its log has been still a while (a log
    // written in the last seconds is another running djforge's recording).
    let mut next = engine(&dir);
    assert!(next.live_unfinished().is_empty(), "just written: still being recorded");
    next.set_live_stale_after(0);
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
    assert!(e.session().track_by_name("Deck A").is_some(), "{v}");
    assert!(e.is_dirty() && e.path.is_none(), "built, never saved: closing it asks to save it");
    let _ = std::fs::remove_dir_all(&dir);
}

/// A 32-bit float stereo WAV at 48 kHz whose header says `said` frames, holding `frames`.
fn float_wav(path: &std::path::Path, said: u64, frames: usize) -> Vec<u8> {
    let mut bytes = soundcraft_audio_io::wav_float_header(2, 48_000, said).unwrap();
    bytes.extend((0..frames * 2).flat_map(|i| (i as f32 / 1000.0).to_le_bytes()));
    std::fs::write(path, &bytes).unwrap();
    bytes
}

fn log_for(path: &std::path::Path, wav: &str, end: bool) {
    let head = format!("{{\"type\":\"header\",\"version\":1,\"rate\":48000,\"channels\":2,\"xfade\":96,\"wav\":{},\"started\":\"x\"}}\n", json!(wav));
    let tail = if end { "{\"type\":\"end\",\"t\":300,\"lost_audio\":0,\"lost_blocks\":0}\n" } else { "" };
    std::fs::write(path, format!("{head}{tail}")).unwrap();
}

#[test]
fn recovery_changes_only_a_recordings_own_wav() {
    let dir = folder("foreign");
    let mut e = engine(&dir);
    // Not one of ours (16-bit PCM): refused and left as it is.
    let pcm = dir.join("pcm.wav");
    let buf = soundcraft_audio_io::AudioBuffer { sample_rate: 48_000, channels: vec![vec![0.25; 4800], vec![0.25; 4800]] };
    let opts = soundcraft_audio_io::EncodeOptions { bit_depth: soundcraft_audio_io::BitDepth::Int16, ..Default::default() };
    let bytes = soundcraft_audio_io::encode(&buf, &opts).unwrap();
    std::fs::write(&pcm, &bytes).unwrap();
    log_for(&dir.join("pcm.djlive.jsonl"), "pcm.wav", false);
    let err = e.execute("decks.recover_recording", &json!({"log": dir.join("pcm.djlive.jsonl")})).unwrap_err();
    assert!(err.to_string().contains("not a live-mix recording"), "{err}");
    assert_eq!(std::fs::read(&pcm).unwrap(), bytes);
    // Another rate than the log's: refused too.
    let other = dir.join("other.wav");
    let mut b = soundcraft_audio_io::wav_float_header(2, 44_100, 0).unwrap();
    b.extend([0u8; 800]);
    std::fs::write(&other, &b).unwrap();
    log_for(&dir.join("other.djlive.jsonl"), "other.wav", false);
    assert!(e.execute("decks.recover_recording", &json!({"log": dir.join("other.djlive.jsonl")})).is_err());
    assert_eq!(std::fs::read(&other).unwrap(), b);
    // A header never written (zeros): put right.
    let zeros = dir.join("zeros.wav");
    let mut z = float_wav(&zeros, 0, 300);
    let header_len = soundcraft_audio_io::wav_float_header(2, 48_000, 0).unwrap().len();
    z[..header_len].fill(0);
    std::fs::write(&zeros, &z).unwrap();
    log_for(&dir.join("zeros.djlive.jsonl"), "zeros.wav", false);
    let v = e.execute("decks.recover_recording", &json!({"log": dir.join("zeros.djlive.jsonl")})).unwrap();
    assert_eq!(v["frames"], 300);
    // A log that has its end: finished already, neither file is touched.
    let done = dir.join("done.wav");
    let d = float_wav(&done, 100, 300);
    log_for(&dir.join("done.djlive.jsonl"), "done.wav", true);
    let v = e.execute("decks.recover_recording", &json!({"log": dir.join("done.djlive.jsonl")})).unwrap();
    assert_eq!(v["frames"], 300, "as its end line says");
    assert_eq!(std::fs::read(&done).unwrap(), d, "untouched");
    // A log naming a file elsewhere: refused, nothing touched.
    let outside = dir.join("outside.wav");
    let o = float_wav(&outside, 100, 300);
    std::fs::create_dir_all(dir.join("sub")).unwrap();
    log_for(&dir.join("sub").join("evil.djlive.jsonl"), "../outside.wav", false);
    let err = e.execute("decks.recover_recording", &json!({"log": dir.join("sub").join("evil.djlive.jsonl")})).unwrap_err();
    assert!(err.to_string().contains("not a plain file name"), "{err}");
    assert_eq!(std::fs::read(&outside).unwrap(), o);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_registry_that_does_not_read_is_kept_aside_and_entries_can_be_dismissed() {
    let dir = folder("registry");
    let mut e = engine(&dir);
    e.set_live_stale_after(0);
    let reg = dir.join("settings").join("live-recordings.json");
    std::fs::create_dir_all(reg.parent().unwrap()).unwrap();
    std::fs::write(&reg, b"{not json").unwrap();
    e.execute("decks.record", &json!({})).unwrap();
    let (_, log) = started(&mut e);
    let kept: Vec<_> = std::fs::read_dir(reg.parent().unwrap())
        .unwrap()
        .filter_map(|f| f.ok())
        .filter(|f| f.file_name().to_string_lossy().contains(".corrupt-"))
        .collect();
    assert_eq!(kept.len(), 1, "the unreadable list is kept aside");
    assert_eq!(std::fs::read(kept[0].path()).unwrap(), b"{not json");
    // The next run finds it unfinished (no files: it can't be recovered) and dismisses it.
    let mut next = engine(&dir);
    next.set_live_stale_after(0);
    assert_eq!(next.live_unfinished().len(), 1);
    assert!(next.execute("decks.recover_recording", &json!({"log": log})).is_err());
    next.live_dismiss(&log);
    assert!(next.live_unfinished().is_empty());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn building_a_recording_cut_short_finishes_and_unlists_it() {
    let dir = folder("build-crash");
    let mut e = engine(&dir);
    e.set_live_stale_after(0);
    e.execute("decks.record", &json!({})).unwrap();
    let (wav, log) = started(&mut e);
    std::fs::create_dir_all(std::path::Path::new(&wav).parent().unwrap()).unwrap();
    float_wav(std::path::Path::new(&wav), 0, 4800);
    let name = std::path::Path::new(&wav).file_name().unwrap().to_string_lossy().into_owned();
    log_for(std::path::Path::new(&log), &name, false);
    let mut next = engine(&dir);
    next.set_live_stale_after(0);
    assert_eq!(next.live_unfinished().len(), 1);
    next.execute("decks.build_arrangement", &json!({"log": log})).unwrap();
    assert!(next.live_unfinished().is_empty(), "built: no longer unfinished");
    let reference = next.session().track_by_name("Live mix (recorded)").unwrap();
    assert_eq!(reference.clips().len(), 1, "the recorded master, read from its file");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn the_samplers_hits_become_clips_on_a_sampler_track() {
    let dir = folder("sampler");
    let horn = dir.join("Horn.wav");
    float_wav(&horn, 4800, 4800);
    let log = dir.join("Live mix 2026-11-27 1530.djlive.jsonl");
    let head =
        "{\"type\":\"header\",\"version\":1,\"rate\":48000,\"channels\":2,\"xfade\":96,\"wav\":\"Live mix 2026-11-27 1530.wav\",\"started\":\"x\"}";
    let sample = format!("{{\"type\":\"sample\",\"load\":7,\"slot\":1,\"path\":{},\"title\":\"Horn\",\"frames\":4800}}", json!(horn));
    let lines = [
        head.to_string(),
        sample,
        "{\"type\":\"sampler\",\"t\":0,\"gain\":0.5}".into(),
        // A loop that followed no deck: three passes until its stop.
        "{\"type\":\"hit\",\"t\":0,\"slot\":2,\"load\":7,\"pos\":0,\"mode\":\"loop\",\"beats\":4,\"gain\":-3,\"synced\":false}".into(),
        "{\"type\":\"hit\",\"t\":1000,\"slot\":1,\"load\":7,\"pos\":0,\"mode\":\"oneshot\",\"beats\":4,\"gain\":0,\"synced\":false}".into(),
        "{\"type\":\"hit_stop\",\"t\":12000,\"slot\":2,\"load\":7,\"fade\":96}".into(),
        "{\"type\":\"end\",\"t\":20000,\"lost_audio\":0,\"lost_blocks\":0}".into(),
    ];
    std::fs::write(&log, lines.join("\n") + "\n").unwrap();
    let mut e = engine(&dir);
    let v = e.execute("decks.build_arrangement", &json!({"log": log})).unwrap();
    assert_eq!(v["sampler"]["hits"], 2, "{v}");
    let pad = |n: &str| e.session().track_by_name(n).unwrap();
    let one: Vec<_> = pad("Pad 1 – Horn").clips().iter().map(|c| c.length).collect();
    assert_eq!(one, [4800], "the one-shot: its whole sample");
    let t = pad("Pad 2 – Horn");
    let clips: Vec<_> = t.clips().iter().map(|c| (c.length, c.gain_db, c.fade_out.len)).collect();
    // The loop: two whole passes, then 2400 frames fading out at its stop.
    assert_eq!(clips, [(4800, -3.0, 0), (4800, -3.0, 0), (2400, -3.0, 96)]);
    let vol = t.automation.iter().find(|l| l.param == soundcraft_model::AutoParam::Volume).unwrap();
    assert!((vol.points[0].value + 6.02).abs() < 0.05, "half gain: -6 dB");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_loop_that_followed_a_deck_is_beat_locked_a_clip_a_pass() {
    let dir = folder("sampler-sync");
    let bar = dir.join("Bar loop.wav");
    float_wav(&bar, 96_000, 96_000);
    let log = dir.join("Live mix 2026-11-27 1530.djlive.jsonl");
    let head =
        "{\"type\":\"header\",\"version\":1,\"rate\":48000,\"channels\":2,\"xfade\":96,\"wav\":\"Live mix 2026-11-27 1530.wav\",\"started\":\"x\"}";
    let lines = [
        head.to_string(),
        format!("{{\"type\":\"sample\",\"load\":3,\"slot\":9,\"path\":{},\"title\":\"Bar loop\",\"frames\":96000}}", json!(bar)),
        "{\"type\":\"hit\",\"t\":0,\"slot\":9,\"load\":3,\"pos\":0,\"mode\":\"loop\",\"beats\":4,\"gain\":0,\"synced\":true}".into(),
        "{\"type\":\"end\",\"t\":192000,\"lost_audio\":0,\"lost_blocks\":0}".into(),
    ];
    std::fs::write(&log, lines.join("\n") + "\n").unwrap();
    let mut e = engine(&dir);
    e.execute("decks.build_arrangement", &json!({"log": log})).unwrap();
    let t = e.session().track_by_name("Pad 9 – Bar loop").unwrap();
    let clips: Vec<_> = t.clips().iter().map(|c| (c.length, c.warp.is_some())).collect();
    // 120 bpm (no deck played): a bar is 96 000 frames.
    assert_eq!(clips, [(96_000, true), (96_000, true)]);
    let _ = std::fs::remove_dir_all(&dir);
}
