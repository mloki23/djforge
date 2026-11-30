//! Recording the live mix from the Decks tab, through the real UI on the silent clock: REC starts
//! it (a timer counts), REC again stops it and asks what to do (keep the files, or build the
//! arrangement as a new session), and an agent can't start or stop it during a set. Files in a
//! temporary folder only.
#![allow(clippy::unwrap_used)]

use egui::vec2;
use egui_kittest::Harness;
use egui_kittest::kittest::Queryable as _;
use serde_json::{Value, json};
use soundcraft_audio_io::{AudioBuffer, EncodeOptions};
use soundcraft_engine::Engine;
use soundcraft_ui_egui::{Services, SoundApp};
use std::path::{Path, PathBuf};

struct Scratch(PathBuf);

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn scratch(name: &str) -> Scratch {
    let dir = std::env::temp_dir().join(format!("djforge-live-mix-tab-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    Scratch(dir)
}

fn wav(dir: &Path) -> String {
    let n = 20 * 48_000;
    let c: Vec<f32> = (0..n).map(|i| if i % 24_000 < 96 { 0.3 } else { 0.0 }).collect();
    let path = dir.join("pulse.wav");
    let buf = AudioBuffer { sample_rate: 48_000, channels: vec![c.clone(), c] };
    std::fs::write(&path, soundcraft_audio_io::encode(&buf, &EncodeOptions::default()).unwrap()).unwrap();
    path.to_string_lossy().into_owned()
}

fn step(h: &mut Harness<'_, SoundApp>) {
    let mut raw = std::mem::take(h.input_mut());
    h.state_mut().raw_input_hook(&mut raw);
    *h.input_mut() = raw;
    h.step();
    std::thread::sleep(std::time::Duration::from_millis(4));
}

fn until(h: &mut Harness<'_, SoundApp>, what: &str, done: impl Fn(&mut Harness<'_, SoundApp>) -> bool) {
    let start = std::time::Instant::now();
    while !done(h) {
        assert!(start.elapsed() < std::time::Duration::from_secs(10), "{what}; status: {}", h.state().ui.status);
        step(h);
    }
}

fn recording(h: &mut Harness<'_, SoundApp>) -> Value {
    h.state_mut().engine.execute("decks.recording", &json!({})).unwrap()
}

fn click(h: &mut Harness<'_, SoundApp>, label: &str) {
    h.get_by_label(label).click();
    for _ in 0..2 {
        step(h);
    }
}

/// A pointer click on a floating window's button, once the window has settled where it opens
/// (its first frames lay it out).
fn window_click(h: &mut Harness<'_, SoundApp>, label: &str) {
    for _ in 0..4 {
        step(h);
    }
    h.get_by_label(label).click();
    for _ in 0..3 {
        step(h);
    }
}

fn harness(dir: &Path) -> Harness<'static, SoundApp> {
    let mut e = Engine::default();
    e.set_live_recordings_dir(dir.join("recordings"));
    e.set_live_registry(dir.join("live-recordings.json"));
    e.set_live_clock(Some("2026-11-27 15:30:00".into()));
    let player = soundcraft_playback::Player::silent(e.session_arc());
    let app = SoundApp::new(e, Some(player), Services::default());
    let mut h = Harness::builder().with_size(vec2(1600.0, 1000.0)).with_step_dt(1.0 / 60.0).with_max_steps(1_000_000).build_ui_state(
        |ui, app: &mut SoundApp| {
            let ctx = ui.ctx().clone();
            app.logic(&ctx);
            app.ui(ui);
        },
        app,
    );
    for _ in 0..3 {
        step(&mut h);
    }
    h.state_mut().run("window.decks", json!({})).unwrap();
    for _ in 0..3 {
        step(&mut h);
    }
    h
}

#[test]
fn rec_records_the_live_mix_and_stopping_asks_what_to_do_with_it() {
    let dir = scratch("rec");
    let mut h = harness(&dir.0);
    let path = wav(&dir.0);
    h.state_mut().run("deck.load", json!({"path": path, "deck": "a", "bpm": 120.0})).unwrap();
    until(&mut h, "the track loads", |h| h.state().engine.deck_tracks[0].is_some() && !h.state().engine.deck_loading());

    // REC: it records, and its timer counts.
    click(&mut h, "Record Live Mix");
    let st = recording(&mut h);
    assert_eq!(st["recording"], true, "{st}");
    let wav_path = st["wav"].as_str().unwrap().to_string();
    assert!(wav_path.ends_with("Live mix 2026-11-27 1530.wav"), "{wav_path}");
    click(&mut h, "Deck A Play");
    until(&mut h, "the timer counts", |h| recording(h)["seconds"].as_f64().unwrap() > 0.3);
    // During the set an agent can neither stop nor start it (the DJ can allow it).
    until(&mut h, "A plays", |h| h.state().engine.deck_status.decks[0].playing);
    let why = soundcraft_ui_egui::control::deck_guard(h.state(), "decks.record", &json!({"on": false})).expect("refused");
    assert!(why.contains("Deck A is playing"), "{why}");
    assert!(soundcraft_ui_egui::control::deck_guard(h.state(), "decks.recording", &json!({})).is_none(), "a query is fine");
    let why = soundcraft_ui_egui::control::deck_guard(h.state(), "decks.build_arrangement", &json!({})).expect("refused");
    assert!(why.contains("in place of the session"), "{why}");

    // REC again: it stops (the deck plays on) and asks.
    click(&mut h, "Record Live Mix");
    until(&mut h, "it stops", |h| recording(h)["recording"] == false);
    assert!(h.state().engine.deck_status.decks[0].playing, "stopping the recording stops no deck");
    assert!(h.state().ui.status.contains(&wav_path), "where the files went: {}", h.state().ui.status);
    until(&mut h, "it asks", |h| h.query_by_label("Keep Recording Files Only").is_some());
    window_click(&mut h, "Keep Recording Files Only");
    until(&mut h, "the question closes", |h| h.query_by_label("Keep Recording Files Only").is_none());
    assert!(Path::new(&wav_path).exists() && Path::new(&wav_path.replace(".wav", ".djlive.jsonl")).exists());
    assert_eq!(h.state().engine.session().name, "Untitled", "kept: the session is the same");

    // Once more, built this time: a new session, named after the recording (never over the first).
    click(&mut h, "Record Live Mix");
    for _ in 0..40 {
        step(&mut h);
    }
    click(&mut h, "Record Live Mix");
    until(&mut h, "it asks again", |h| h.query_by_label("Build Arrangement Now").is_some());
    window_click(&mut h, "Build Arrangement Now");
    until(&mut h, "the arrangement opens", |h| h.state().engine.session().name == "Live mix 2026-11-27 1530 (2)");
    let s = h.state().engine.session();
    assert!(s.track_by_name("Deck A").is_some_and(|t| !t.clips().is_empty()), "Deck A played");
    assert!(s.track_by_name("Live mix (recorded)").is_some_and(|t| t.mixer.mute));
    assert!(h.state().engine.is_dirty(), "built, never saved: closing it asks to save it");
}

/// The registry's entries.
fn listed(dir: &Path) -> usize {
    let text = std::fs::read_to_string(dir.join("live-recordings.json")).unwrap_or_default();
    serde_json::from_str::<Value>(&text).ok().and_then(|v| v["recordings"].as_array().map(Vec::len)).unwrap_or(0)
}

fn ended(log: &str) -> bool {
    let text = std::fs::read_to_string(log).unwrap();
    text.lines().last().is_some_and(|l| l.contains("\"type\":\"end\""))
}

#[test]
fn quitting_while_recording_finishes_the_files_and_unlists_it() {
    let dir = scratch("quit");
    // The app's quit (on_exit) finishes it while the player runs.
    let mut h = harness(&dir.0);
    click(&mut h, "Record Live Mix");
    until(&mut h, "it records", |h| recording(h)["seconds"].as_f64().unwrap() > 0.2);
    let log = recording(&mut h)["log"].as_str().unwrap().to_string();
    assert_eq!(listed(&dir.0), 1);
    h.state_mut().finish_live_recording();
    assert!(ended(&log), "its end line written");
    assert_eq!(listed(&dir.0), 0, "no longer under way");
    assert!(h.query_by_label("Keep Recording Files Only").is_none() && h.state().live_mix.prompt.is_none(), "no question at quit");
    // Dropped while recording (a quit without on_exit): finished all the same.
    click(&mut h, "Record Live Mix");
    until(&mut h, "it records again", |h| recording(h)["seconds"].as_f64().unwrap() > 0.2);
    let log = recording(&mut h)["log"].as_str().unwrap().to_string();
    assert_eq!(listed(&dir.0), 1);
    drop(h);
    assert!(ended(&log), "its end line written");
    assert_eq!(listed(&dir.0), 0, "no longer under way");
}
