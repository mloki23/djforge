//! Window › Decks through the real UI on the silent clock: the tab opens, the library browser
//! lists a fixture mixforge library (built here, in a temporary folder; never the real one), a
//! double-click and Shift+Right load its tracks, and the deck controls drive the decks: Play,
//! the CDJ cue held and released, a hot cue pad set then jumped to, a beat loop, Sync and an EQ
//! knob. Space plays the focused deck and never the arrangement.
#![allow(clippy::unwrap_used)]

use egui::{Key, Modifiers, vec2};
use egui_kittest::Harness;
use egui_kittest::kittest::Queryable as _;
use serde_json::{Value, json};
use soundcraft_audio_io::{AudioBuffer, EncodeOptions};
use soundcraft_engine::Engine;
use soundcraft_ui_egui::{MainWindow, Services, SoundApp};
use std::path::{Path, PathBuf};

struct Scratch(PathBuf);

impl Scratch {
    fn new(name: &str) -> Scratch {
        let dir = std::env::temp_dir().join(format!("djforge-decks-tab-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Scratch(dir)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// A stereo 48 kHz WAV of `secs` seconds: a kick-like pulse on every beat at `bpm` over a tone.
fn wav(dir: &Path, name: &str, secs: f64, bpm: f64) -> String {
    let n = (secs * 48_000.0) as usize;
    let beat = 60.0 / bpm * 48_000.0;
    let c: Vec<f32> = (0..n)
        .map(|i| {
            let t = i as f64;
            let ph = (t % beat) / beat;
            let kick = (-(ph * 30.0)).exp() * (t * 0.012).sin();
            (0.5 * kick + 0.1 * (t * 0.09).sin()) as f32
        })
        .collect();
    let buf = AudioBuffer { sample_rate: 48_000, channels: vec![c.clone(), c] };
    let path = dir.join(name);
    std::fs::write(&path, soundcraft_audio_io::encode(&buf, &EncodeOptions::default()).unwrap()).unwrap();
    path.to_string_lossy().into_owned()
}

/// mixforge's schema with a fresh row for each track (title, bpm, key).
fn library(dir: &Path, tracks: &[(&str, &str, f64, &str, f64)]) -> PathBuf {
    let db = dir.join("library.db");
    let c = rusqlite::Connection::open(&db).unwrap();
    c.execute_batch(
        "CREATE TABLE IF NOT EXISTS tracks (path TEXT PRIMARY KEY, size INTEGER, mtime INTEGER, version INTEGER, data TEXT);
         CREATE TABLE IF NOT EXISTS structure (path TEXT PRIMARY KEY, size INTEGER, mtime INTEGER, data TEXT);",
    )
    .unwrap();
    for (path, title, bpm, camelot, secs) in tracks {
        let m = std::fs::metadata(path).unwrap();
        let mtime = m.modified().unwrap().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs() as i64;
        let data = json!({"path": path, "title": title, "artist": "Test Artist", "bpm": bpm, "first_downbeat": 0.0, "duration": secs,
            "audio_end": secs, "camelot": camelot, "key": "A minor", "bars": (secs / (240.0 / bpm)) as i64, "constant_tempo": true});
        c.execute("INSERT OR REPLACE INTO tracks VALUES (?1, ?2, ?3, 9, ?4)", rusqlite::params![path, m.len() as i64, mtime, data.to_string()])
            .unwrap();
        // all-in-one's sections: an intro, a drop and an outro.
        let st = json!({"segments": [{"start": 0.0, "end": 16.0, "label": "intro"}, {"start": 16.0, "end": 32.0, "label": "drop"},
            {"start": 32.0, "end": secs, "label": "outro"}]});
        c.execute("INSERT OR REPLACE INTO structure VALUES (?1, ?2, ?3, ?4)", rusqlite::params![path, m.len() as i64, mtime, st.to_string()])
            .unwrap();
    }
    db
}

fn step(h: &mut Harness<'_, SoundApp>) {
    let mut raw = std::mem::take(h.input_mut());
    h.state_mut().raw_input_hook(&mut raw);
    *h.input_mut() = raw;
    h.step();
    // The silent clock runs in real time.
    std::thread::sleep(std::time::Duration::from_millis(4));
}

fn steps(h: &mut Harness<'_, SoundApp>, n: usize) {
    for _ in 0..n {
        step(h);
    }
}

fn state(h: &mut Harness<'_, SoundApp>) -> Value {
    h.state_mut().engine.execute("decks.state", &json!({})).unwrap()
}

/// Steps until `done` holds for `decks.state` (or 8 s pass); returns it.
fn until(h: &mut Harness<'_, SoundApp>, what: &str, done: impl Fn(&Value) -> bool) -> Value {
    let start = std::time::Instant::now();
    loop {
        step(h);
        let s = state(h);
        if done(&s) {
            return s;
        }
        assert!(
            start.elapsed() < std::time::Duration::from_secs(8),
            "{what}: {s}; status: {}; selected {:?}",
            h.state().ui.status,
            h.state().decks_view.browser.selected
        );
    }
}

fn harness(dir: &Path, secs: f64) -> Harness<'static, SoundApp> {
    let a = wav(dir, "alpha.wav", secs, 120.0);
    let b = wav(dir, "beta.wav", secs, 126.0);
    let db = library(dir, &[(&a, "Alpha", 120.0, "8A", secs), (&b, "Beta", 126.0, "9A", secs)]);
    let mut e = Engine::default();
    e.set_library(db);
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
    steps(&mut h, 3);
    h.state_mut().run("window.decks", json!({})).unwrap();
    steps(&mut h, 3);
    h
}

/// Steps until the library browser lists `title`.
fn wait_row(h: &mut Harness<'_, SoundApp>, title: &str) {
    let start = std::time::Instant::now();
    while h.query_by_label(&format!("Track {title}")).is_none() {
        assert!(start.elapsed() < std::time::Duration::from_secs(8), "no {title} row");
        step(h);
    }
}

fn press(h: &mut Harness<'_, SoundApp>, label: &str) {
    let c = h.get_by_label(label).rect().center();
    h.drag_at(c);
    steps(h, 2);
}

fn release(h: &mut Harness<'_, SoundApp>, label: &str) {
    let c = h.get_by_label(label).rect().center();
    h.drop_at(c);
    steps(h, 2);
}

fn double_click(h: &mut Harness<'_, SoundApp>, label: &str) {
    let at = h.get_by_label(label).rect().center();
    for pressed in [true, false, true, false] {
        h.event(egui::Event::PointerMoved(at));
        h.event(egui::Event::PointerButton { pos: at, button: egui::PointerButton::Primary, pressed, modifiers: Modifiers::NONE });
        step(h);
    }
    steps(h, 2);
}

/// Drags the control `label` from its centre by `dy` points (up is negative).
fn drag_by(h: &mut Harness<'_, SoundApp>, label: &str, dy: f32) {
    let c = h.get_by_label(label).rect().center();
    h.drag_at(c);
    step(h);
    h.hover_at(c + vec2(0.0, dy * 0.5));
    step(h);
    h.hover_at(c + vec2(0.0, dy));
    step(h);
    h.drop_at(c + vec2(0.0, dy));
    steps(h, 2);
}

fn click(h: &mut Harness<'_, SoundApp>, label: &str) {
    h.get_by_label(label).click();
    steps(h, 2);
}

#[test]
fn the_decks_tab_loads_from_the_library_and_its_controls_drive_the_decks() {
    let dir = Scratch::new("controls");
    let mut h = harness(&dir.0, 40.0);
    assert_eq!(h.state().ui.window, MainWindow::Decks);
    // The library browser lists the fixture's rows; a double-click loads the first free deck.
    wait_row(&mut h, "Alpha");
    wait_row(&mut h, "Beta");
    double_click(&mut h, "Track Alpha");
    let st = until(&mut h, "Alpha on Deck A", |s| s["decks"][0]["track"]["title"] == "alpha" && s["decks"][0]["loading"] == false);
    assert_eq!(st["decks"][0]["track"]["grid"], "library", "{st}");
    // mixforge's sections came with it, on its bars.
    let sections = &st["decks"][0]["track"]["sections"];
    assert_eq!(sections[0]["label"], "intro", "{st}");
    assert_eq!(sections[1]["label"], "drop", "{st}");
    assert!((sections[1]["start"].as_f64().unwrap() - 16.0).abs() < 0.01, "{st}");
    assert!(h.state().ui.status.contains("Deck A: loaded alpha"), "{}", h.state().ui.status);
    // Shift+Right loads the selected row on Deck B.
    h.get_by_label("Track Beta").click();
    steps(&mut h, 2);
    h.key_press_modifiers(Modifiers::SHIFT, Key::ArrowRight);
    until(&mut h, "Beta on Deck B", |s| s["decks"][1]["track"]["title"] == "beta" && s["decks"][1]["loading"] == false);

    // Play, then Space pauses the focused deck; the arrangement never starts.
    click(&mut h, "Deck A Play");
    until(&mut h, "A plays", |s| s["decks"][0]["playing"] == true);
    h.key_press(Key::Space);
    until(&mut h, "Space paused A", |s| s["decks"][0]["playing"] == false);
    assert!(!h.state().is_playing(), "Space didn't start the arrangement");
    h.key_press(Key::Space);
    until(&mut h, "Space played A", |s| s["decks"][0]["playing"] == true);
    assert!(!h.state().is_playing());
    h.key_press(Key::Space);
    until(&mut h, "paused", |s| s["decks"][0]["playing"] == false);

    // The CDJ cue: held while stopped it previews from the cue point; released it goes back.
    h.state_mut().run("deck.seek", json!({"deck": "a", "at": 8.0})).unwrap();
    until(&mut h, "seeked", |s| (s["decks"][0]["position"].as_f64().unwrap() - 8.0).abs() < 0.01);
    press(&mut h, "Deck A Cue");
    let st = until(&mut h, "cue previews", |s| s["decks"][0]["previewing"] == true && s["decks"][0]["position"].as_f64().unwrap() > 8.05);
    let cue = st["decks"][0]["cue"].as_f64().unwrap();
    assert!((cue - 8.0).abs() < 0.01, "the cue was set at the playhead (on the beat): {st}");
    release(&mut h, "Deck A Cue");
    until(&mut h, "back to the cue", |s| {
        s["decks"][0]["previewing"] == false && s["decks"][0]["playing"] == false && (s["decks"][0]["position"].as_f64().unwrap() - cue).abs() < 0.01
    });

    // A hot cue pad: an empty one (H; A–D hold mixforge's mix points) sets it here; once set, a
    // press jumps there.
    assert!(state(&mut h)["decks"][0]["hot_cues"][7].is_null());
    click(&mut h, "Deck A Hot Cue H");
    let st = until(&mut h, "hot cue H set", |s| s["decks"][0]["hot_cues"][7].is_number());
    let hot = st["decks"][0]["hot_cues"][7].as_f64().unwrap();
    h.state_mut().run("deck.seek", json!({"deck": "a", "at": 20.0})).unwrap();
    until(&mut h, "moved on", |s| (s["decks"][0]["position"].as_f64().unwrap() - 20.0).abs() < 0.01);
    click(&mut h, "Deck A Hot Cue H");
    until(&mut h, "jumped to hot cue H", |s| {
        (s["decks"][0]["position"].as_f64().unwrap() - hot).abs() < 0.05 && s["decks"][0]["previewing"] == false
    });

    // A beat loop, then Sync, then an EQ knob.
    click(&mut h, "Deck A Play");
    until(&mut h, "plays again", |s| s["decks"][0]["playing"] == true);
    click(&mut h, "Deck A Loop 4");
    let st = until(&mut h, "a 4-beat loop", |s| s["decks"][0]["loop"]["on"] == true);
    let len = st["decks"][0]["loop"]["out"].as_f64().unwrap() - st["decks"][0]["loop"]["in"].as_f64().unwrap();
    assert!((len - 2.0).abs() < 0.01, "4 beats at 120 bpm: {st}");
    click(&mut h, "Deck B Sync");
    until(&mut h, "B synced", |s| s["decks"][1]["synced"] == true);
    let knob = h.get_by_label("Deck A EQ HI").rect().center();
    h.drag_at(knob);
    step(&mut h);
    h.hover_at(knob + vec2(0.0, 60.0));
    step(&mut h);
    h.drop_at(knob + vec2(0.0, 60.0));
    let st = until(&mut h, "EQ high cut", |s| s["decks"][0]["channel"]["eq_db"][2].as_f64().unwrap() < -3.0);
    assert_eq!(st["decks"][0]["channel"]["eq_db"][0].as_f64(), Some(0.0), "only the high band moved: {st}");
    click(&mut h, "Deck A EQ LOW Kill");
    until(&mut h, "low killed", |s| s["decks"][0]["channel"]["eq_db"][0].as_f64().unwrap() <= -80.0);
    assert!(!h.state().is_playing(), "the arrangement stayed stopped throughout");
}

#[test]
fn stray_chords_never_stop_the_decks_and_a_held_cue_always_lets_go() {
    let dir = Scratch::new("safety");
    let mut h = harness(&dir.0, 40.0);
    wait_row(&mut h, "Alpha");
    for (name, deck) in [("alpha.wav", "a"), ("beta.wav", "b")] {
        let path = dir.0.join(name).to_string_lossy().into_owned();
        h.state_mut().run("deck.load", json!({"path": path, "deck": deck})).unwrap();
    }
    until(&mut h, "both loaded", |s| s["decks"][0]["track"].is_object() && s["decks"][1]["track"].is_object() && s["decks"][1]["loading"] == false);

    // Enter (and a double-click) with both decks loaded is refused: Deck B's track stays.
    h.get_by_label("Track Alpha").click();
    steps(&mut h, 2);
    h.key_press(Key::Enter);
    steps(&mut h, 4);
    assert!(h.state().ui.status.contains("Both decks have a track"), "{}", h.state().ui.status);
    assert_eq!(state(&mut h)["decks"][1]["track"]["title"], "beta");

    // The pitch fader: dragging it up slows the deck down, as on a CDJ.
    let fader = h.get_by_label("Deck A Pitch").rect();
    h.drag_at(fader.center());
    step(&mut h);
    h.hover_at(fader.center() - vec2(0.0, fader.height() * 0.25));
    step(&mut h);
    h.drop_at(fader.center() - vec2(0.0, fader.height() * 0.25));
    // Stopped, the deck's tempo shows what it will play at (Alpha is 120 BPM).
    let st = until(&mut h, "pitched down", |s| s["decks"][0]["pitch"].as_f64().unwrap() < -1.0);
    assert_eq!(st["decks"][0]["playing"], false);
    until(&mut h, "the stopped deck's BPM follows its fader", |s| {
        let (bpm, pitch) = (s["decks"][0]["bpm"].as_f64().unwrap(), s["decks"][0]["pitch"].as_f64().unwrap());
        (bpm - 120.0 * (1.0 + pitch / 100.0)).abs() < 0.05
    });

    // With Deck A playing, chords that would start the arrangement do nothing in the Decks tab.
    click(&mut h, "Deck A Play");
    until(&mut h, "A plays", |s| s["decks"][0]["playing"] == true);
    h.key_press_modifiers(Modifiers::ALT, Key::OpenBracket);
    h.key_press_modifiers(Modifiers::COMMAND, Key::Space);
    h.key_press(Key::F12);
    steps(&mut h, 6);
    assert!(!h.state().is_playing(), "the arrangement stayed stopped");
    assert_eq!(state(&mut h)["decks"][0]["playing"], true, "Deck A still plays");

    // An agent may not change the playing deck (nor the mixer while a deck is heard); the
    // stopped one is free, and the DJ can allow it.
    use soundcraft_ui_egui::control::deck_guard;
    let why = deck_guard(h.state(), "deck.pause", &json!({"deck": "a"})).expect("refused");
    assert!(why.contains("Deck A is playing"), "{why}");
    assert!(deck_guard(h.state(), "deck.xfader", &json!({"value": 0.5})).is_some());
    assert!(deck_guard(h.state(), "deck.seek", &json!({"deck": "b", "at": 1.0})).is_none());
    assert!(deck_guard(h.state(), "library.list", &json!({})).is_none());
    let v = h.state_mut().run("ui.agents_play_decks", json!({"value": true})).unwrap();
    assert_eq!(v["value"], true);
    assert!(deck_guard(h.state(), "deck.pause", &json!({"deck": "a"})).is_none());
    h.state_mut().run("ui.agents_play_decks", json!({"value": false})).unwrap();
    // Allowing agents without a way to open the port (this harness) says when it will.
    let v = h.state_mut().run("ui.agents", json!({"value": true})).unwrap();
    assert_eq!(v["port"], soundcraft_ui_egui::AGENT_PORT);
    assert!(h.state().ui.status.contains("next start"), "{}", h.state().ui.status);

    // W holds Deck B's CUE: a preview while held, back to the cue on release.
    h.key_down(Key::W);
    until(&mut h, "W previews B", |s| s["decks"][1]["previewing"] == true);
    h.key_up(Key::W);
    until(&mut h, "W let go", |s| s["decks"][1]["previewing"] == false && s["decks"][1]["playing"] == false);

    // CUE held with the pointer, then the window changes (a menu, Cmd+=): the hold lets go.
    press(&mut h, "Deck B Cue");
    until(&mut h, "pointer previews B", |s| s["decks"][1]["previewing"] == true);
    h.state_mut().run("window.edit", json!({})).unwrap();
    until(&mut h, "the hold let go off the tab", |s| s["decks"][1]["previewing"] == false);
    assert_eq!(state(&mut h)["decks"][0]["playing"], true, "Deck A played on throughout");
    // Let go of the mouse (still down since the press).
    h.drop_at(egui::pos2(5.0, 5.0));
    h.state_mut().run("window.decks", json!({})).unwrap();
    steps(&mut h, 3);

    // The tempo faders while both play synced: A leads, so A's fader moves both decks' tempo…
    h.state_mut().run("deck.pitch", json!({"deck": "a", "value": 0})).unwrap();
    // B syncs to A first (A keeps its own tempo), then A too: both synced, A playing first leads.
    click(&mut h, "Deck B Sync");
    click(&mut h, "Deck A Sync");
    click(&mut h, "Deck B Play");
    let st = until(&mut h, "both play synced", |s| {
        s["decks"][1]["playing"] == true
            && s["decks"][0]["master"] == true
            && (s["decks"][0]["bpm"].as_f64().unwrap() - s["decks"][1]["bpm"].as_f64().unwrap()).abs() < 0.05
    });
    let (a0, b0) = (st["decks"][0]["bpm"].as_f64().unwrap(), st["decks"][1]["bpm"].as_f64().unwrap());
    drag_by(&mut h, "Deck A Pitch", 40.0);
    let st = until(&mut h, "A faster, B following", |s| {
        s["decks"][0]["bpm"].as_f64().unwrap() > a0 + 1.0 && s["decks"][1]["bpm"].as_f64().unwrap() > b0 + 1.0
    });
    assert_eq!(st["decks"][0]["synced"], true, "{st}");
    // …and B's fader takes B out of sync and moves its tempo.
    let b1 = st["decks"][1]["bpm"].as_f64().unwrap();
    drag_by(&mut h, "Deck B Pitch", -80.0);
    until(&mut h, "B slower, on its own", |s| s["decks"][1]["synced"] == false && s["decks"][1]["bpm"].as_f64().unwrap() < b1 - 1.0);
}

/// The Decks tab's cost per frame with two 10-minute tracks playing (run with
/// `cargo test -p soundcraft-ui-egui --test decks_tab -- --ignored --nocapture`).
#[test]
#[ignore]
fn decks_tab_frame_cost_with_two_ten_minute_tracks_playing() {
    let dir = Scratch::new("cost");
    let mut h = harness(&dir.0, 600.0);
    wait_row(&mut h, "Alpha");
    for (title, deck) in [("Alpha", 0), ("Beta", 1)] {
        let path = dir.0.join(if deck == 0 { "alpha.wav" } else { "beta.wav" }).to_string_lossy().into_owned();
        h.state_mut().run("deck.load", json!({"path": path, "deck": if deck == 0 { "a" } else { "b" }})).unwrap();
        until(&mut h, title, |s| s["decks"][deck]["track"].is_object() && s["decks"][deck]["loading"] == false);
    }
    // Wait for the frequency bands so the coloured path is what is timed.
    let start = std::time::Instant::now();
    while !h.state().engine.deck_tracks.iter().flatten().all(|t| t.source.bands_ready()) && start.elapsed().as_secs() < 120 {
        step(&mut h);
    }
    h.state_mut().run("deck.play", json!({"deck": "a"})).unwrap();
    h.state_mut().run("deck.play", json!({"deck": "b"})).unwrap();
    h.state_mut().run("deck.sync", json!({"deck": "b", "on": true})).unwrap();
    steps(&mut h, 30);
    let frames = 300;
    let mut times = Vec::with_capacity(frames);
    let before = h.state().decks_view.columns_computed();
    for _ in 0..frames {
        let mut raw = std::mem::take(h.input_mut());
        h.state_mut().raw_input_hook(&mut raw);
        *h.input_mut() = raw;
        let t = std::time::Instant::now();
        h.step();
        times.push(t.elapsed().as_secs_f64() * 1000.0);
        std::thread::sleep(std::time::Duration::from_millis(12));
    }
    let cols = h.state().decks_view.columns_computed() - before;
    times.sort_by(f64::total_cmp);
    let mean = times.iter().sum::<f64>() / frames as f64;
    let p95 = times[frames * 95 / 100];
    println!(
        "Decks tab, two 10-min tracks playing: mean {mean:.2} ms/frame, median {:.2}, p95 {p95:.2}, max {:.2}; {:.1} waveform columns computed per frame",
        times[frames / 2],
        times[frames - 1],
        cols as f64 / frames as f64
    );
}

#[test]
fn the_headphone_controls_drive_the_cue_mix_and_say_where_the_headphones_play() {
    let dir = Scratch::new("phones");
    let mut h = harness(&dir.0, 10.0);
    // The silent clock has no headphone output, and says so.
    assert!(h.query_by_label("Headphones: no output (no audio device)").is_some());
    assert_eq!(state(&mut h)["headphones"]["output"], Value::Null);
    // Each channel's CUE button toggles its headphone cue.
    click(&mut h, "Deck A Headphone Cue");
    until(&mut h, "A cued", |s| s["decks"][0]["channel"]["headphone_cue"] == true && s["decks"][1]["channel"]["headphone_cue"] == false);
    click(&mut h, "Deck B Headphone Cue");
    until(&mut h, "B cued", |s| s["decks"][1]["channel"]["headphone_cue"] == true);
    click(&mut h, "Deck A Headphone Cue");
    until(&mut h, "A uncued", |s| s["decks"][0]["channel"]["headphone_cue"] == false);
    // MASTER CUE toggles.
    click(&mut h, "Master Cue");
    until(&mut h, "master cue on", |s| s["headphones"]["master_cue"] == true);
    click(&mut h, "Master Cue");
    until(&mut h, "master cue off", |s| s["headphones"]["master_cue"] == false);
    // MIX turned right goes toward the master; LEVEL turned down lowers the level.
    drag_by(&mut h, "Headphone Mix", -60.0);
    until(&mut h, "mix toward master", |s| s["headphones"]["mix"].as_f64().unwrap() > 0.2);
    assert_eq!(state(&mut h)["headphones"]["level_db"], -12.0, "the level starts safe");
    drag_by(&mut h, "Headphone Level", 60.0);
    until(&mut h, "level down", |s| s["headphones"]["level_db"].as_f64().unwrap() < -15.0);
    drag_by(&mut h, "Headphone Level", -300.0);
    until(&mut h, "level back up to 0 dB", |s| s["headphones"]["level_db"].as_f64().unwrap() == 0.0);
}

#[test]
fn the_headphone_route_is_kept_per_device_with_the_preferences() {
    let mut ui = soundcraft_ui_egui::UiState::default();
    ui.audio.headphones.insert("Speakers (DDJ-FLX4)".into(), soundcraft_playback::HeadphoneRoute::Split);
    ui.audio.headphones.insert("MOTU".into(), soundcraft_playback::HeadphoneRoute::Outputs(5));
    let back: soundcraft_ui_egui::UiState = serde_json::from_value(serde_json::to_value(&ui).unwrap()).unwrap();
    assert_eq!(back.audio, ui.audio);
    assert_eq!(back.audio.headphones_for("Speakers (DDJ-FLX4)", 4), soundcraft_playback::HeadphoneRoute::Split);
    assert_eq!(back.audio.headphones_for("Other DDJ-FLX4", 4), soundcraft_playback::HeadphoneRoute::Outputs(3));
}

#[test]
fn the_beat_fx_panel_drives_the_fx_and_f_toggles_them() {
    let dir = Scratch::new("fx");
    let mut h = harness(&dir.0, 10.0);
    let st = until(&mut h, "the FX reported", |s| s["fx"]["effect"] == "echo");
    assert_eq!((st["fx"]["on"].as_bool(), st["fx"]["channel"].as_str(), st["fx"]["beat_label"].as_str()), (Some(false), Some("a"), Some("1")));
    assert!(h.query_by_label("Beat FX beat 1").is_some(), "the beat display");
    click(&mut h, "Beat FX Select");
    until(&mut h, "Reverb", |s| s["fx"]["effect"] == "reverb");
    click(&mut h, "Beat FX Select Previous");
    until(&mut h, "Echo again", |s| s["fx"]["effect"] == "echo");
    click(&mut h, "Beat FX Beat ▶");
    until(&mut h, "2 beats", |s| s["fx"]["beats"] == 2.0);
    click(&mut h, "Beat FX Beat ◀");
    click(&mut h, "Beat FX Beat ◀");
    until(&mut h, "3/4", |s| s["fx"]["beat_label"] == "3/4");
    click(&mut h, "Beat FX Channel Master");
    until(&mut h, "on the master", |s| s["fx"]["channel"] == "master");
    click(&mut h, "Beat FX Channel B");
    until(&mut h, "on B", |s| s["fx"]["channel"] == "b");
    drag_by(&mut h, "Beat FX Level/Depth", -60.0);
    until(&mut h, "deeper", |s| s["fx"]["depth"].as_f64().unwrap() > 0.6);
    click(&mut h, "Beat FX On/Off");
    until(&mut h, "on", |s| s["fx"]["on"] == true);
    // F toggles it; Shift+F steps the effect.
    h.key_press(Key::F);
    until(&mut h, "F: off", |s| s["fx"]["on"] == false);
    h.key_press_modifiers(Modifiers::SHIFT, Key::F);
    until(&mut h, "Shift+F: the next effect", |s| s["fx"]["effect"] == "reverb");
    assert!(!h.state().is_playing(), "the arrangement never started");
}

fn sampler(h: &mut Harness<'_, SoundApp>) -> Value {
    h.state_mut().engine.execute("sampler.state", &json!({})).unwrap()
}

#[test]
fn the_sampler_pads_load_play_and_stop_from_the_decks_tab() {
    let dir = Scratch::new("sampler");
    let mut h = harness(&dir.0, 10.0);
    let horn = wav(&dir.0, "Horn.wav", 1.0, 120.0);
    assert!(h.query_by_label("Sampler Pad 1").is_none(), "hot cues first");
    click(&mut h, "Deck A pads: SAMPLER");
    click(&mut h, "Deck B pads: SAMPLER");
    assert!(h.query_by_label("Sampler Pad 1").is_some() && h.query_by_label("Sampler Pad 16").is_some(), "A: 1-8, B: 9-16");
    h.state_mut().run("sampler.load", json!({"slot": 1, "path": horn})).unwrap();
    let start = std::time::Instant::now();
    while sampler(&mut h)["slots"][0]["title"] != "Horn" {
        assert!(start.elapsed() < std::time::Duration::from_secs(8), "never loaded: {}", h.state().ui.status);
        step(&mut h);
    }
    // A press plays it (on the press, as a pad).
    press(&mut h, "Sampler Pad 1");
    release(&mut h, "Sampler Pad 1");
    let start = std::time::Instant::now();
    loop {
        step(&mut h);
        let s = h.state().engine.deck_status.sampler.slots[0];
        if s.playing {
            break;
        }
        assert!(start.elapsed() < std::time::Duration::from_secs(8), "never played");
    }
    // Shift + press stops it.
    let c = h.get_by_label("Sampler Pad 1").rect().center();
    h.event(egui::Event::PointerMoved(c));
    h.event(egui::Event::PointerButton { pos: c, button: egui::PointerButton::Primary, pressed: true, modifiers: Modifiers::SHIFT });
    step(&mut h);
    h.event(egui::Event::PointerButton { pos: c, button: egui::PointerButton::Primary, pressed: false, modifiers: Modifiers::NONE });
    let start = std::time::Instant::now();
    while h.state().engine.deck_status.sampler.slots[0].playing {
        assert!(start.elapsed() < std::time::Duration::from_secs(8), "never stopped");
        step(&mut h);
    }
    assert!(!h.state().is_playing(), "the arrangement never started");
}

/// A 4-minute track at `bpm` with sections (label, first bar from 0), a constant grid and a kick.
fn sectioned(bpm: f64, labels: &[(&str, f64)], title: &str) -> std::sync::Arc<soundcraft_mix::DeckTrack> {
    let secs = 240.0;
    let n = (secs * 48_000.0) as usize;
    let spb = 60.0 / bpm * 48_000.0;
    let c: Vec<f32> = (0..n)
        .map(|i| {
            let t = i as f64;
            let ph = (t % spb) / spb;
            let bar = ((t / spb) as usize / 4) % 4;
            ((-(ph * 18.0)).exp() * (t * 0.012).sin() * 0.7 + 0.15 * (t * (0.05 + bar as f64 * 0.01)).sin()) as f32
        })
        .collect();
    let source = std::sync::Arc::new(soundcraft_model::SourceAudio::new(AudioBuffer { sample_rate: 48_000, channels: vec![c.clone(), c] }));
    let mut sections = Vec::new();
    for (k, (l, start_bar)) in labels.iter().enumerate() {
        let end = labels.get(k + 1).map_or(n as f64, |x| x.1 * 4.0 * spb);
        sections.push(soundcraft_mix::Section { start: start_bar * 4.0 * spb, end, label: (*l).into() });
    }
    std::sync::Arc::new(soundcraft_mix::DeckTrack {
        source,
        grid: soundcraft_mix::BeatGrid::constant(0.0, spb, n as f64),
        bpm: Some(bpm),
        key: Some("8A".into()),
        cues: [None; 8],
        cue_loops: [None; soundcraft_mix::HOT_CUES],
        title: title.into(),
        artist: "djforge".into(),
        path: format!("{title}.wav"),
        grid_from: Some("given"),
        stems: None,
        sections,
    })
}

/// Puts `t` on deck `i` (0 A, 1 B) as a finished load would.
fn inject(h: &mut Harness<'_, SoundApp>, i: usize, t: std::sync::Arc<soundcraft_mix::DeckTrack>) {
    let d = if i == 0 { soundcraft_mix::DeckId::A } else { soundcraft_mix::DeckId::B };
    h.state_mut().engine.deck_tracks[i] = Some(std::sync::Arc::clone(&t));
    h.state_mut().engine.deck_loads.push((d, Box::new(soundcraft_mix::PreparedDeck::new(t, 48_000.0))));
}

/// A picture of the Decks tab with two sectioned tracks playing, for looking at by eye: written
/// only when `DJFORGE_DECKS_SHOT` names a folder.
#[test]
fn decks_tab_visuals() {
    let Some(dir) = std::env::var_os("DJFORGE_DECKS_SHOT").map(PathBuf::from) else { return };
    std::fs::create_dir_all(&dir).unwrap();
    let track = sectioned;
    let a = || track(128.0, &[("intro", 0.0), ("groove", 16.0), ("buildup", 32.0), ("drop", 40.0), ("break", 56.0), ("outro", 72.0)], "Can Stop");
    let b = || track(128.0, &[("intro", 0.0), ("groove", 8.0), ("drop", 24.0), ("buildup", 40.0), ("drop", 48.0), ("outro", 64.0)], "Lost Sea");
    // The tests' window, and a wide one as on a laptop's full screen.
    for (size, file) in [(vec2(1600.0, 1000.0), "decks-structure.png"), (vec2(1990.0, 1050.0), "decks-structure-wide.png")] {
        let e = Engine::default();
        let player = soundcraft_playback::Player::silent(e.session_arc());
        let app = SoundApp::new(e, Some(player), Services::default());
        let mut h = Harness::builder().with_size(size).wgpu().build_ui_state(
            |ui, app: &mut SoundApp| {
                let ctx = ui.ctx().clone();
                app.logic(&ctx);
                app.ui(ui);
            },
            app,
        );
        h.input_mut().max_texture_side = Some(8192);
        steps(&mut h, 3);
        h.state_mut().run("window.decks", json!({})).unwrap();
        for (i, t) in [a(), b()].into_iter().enumerate() {
            let d = if i == 0 { soundcraft_mix::DeckId::A } else { soundcraft_mix::DeckId::B };
            h.state_mut().engine.deck_tracks[i] = Some(std::sync::Arc::clone(&t));
            h.state_mut().engine.deck_loads.push((d, Box::new(soundcraft_mix::PreparedDeck::new(t, 48_000.0))));
        }
        steps(&mut h, 5);
        // Into each track, then play.
        h.state_mut().run("deck.seek", json!({"deck": "a", "at": 4.0 * 4.0 * 39.0 * 60.0 / 128.0 / 4.0})).unwrap();
        h.state_mut().run("deck.seek", json!({"deck": "b", "at": 4.0 * 23.0 * 60.0 / 128.0})).unwrap();
        h.state_mut().run("deck.play", json!({"deck": "a"})).unwrap();
        h.state_mut().run("deck.play", json!({"deck": "b"})).unwrap();
        for _ in 0..120 {
            step(&mut h);
        }
        click(&mut h, "Deck A Hot Cues on Sections");
        click(&mut h, "Deck B pads: SECTIONS");
        h.state_mut().run("deck.sequence", json!({"deck": "b", "action": "add", "section": 3})).unwrap();
        h.state_mut().run("deck.sequence", json!({"deck": "b", "action": "add", "section": 5})).unwrap();
        steps(&mut h, 20);
        h.render().unwrap().save(dir.join(file)).unwrap();
    }
}

#[test]
fn section_cues_fill_the_pads_and_the_pad_modes_play() {
    let dir = Scratch::new("pads");
    let mut h = harness(&dir.0, 10.0);
    let labels: Vec<(&str, f64)> = [
        ("intro", 0.0),
        ("groove", 8.0),
        ("buildup", 16.0),
        ("drop", 24.0),
        ("break", 40.0),
        ("buildup", 48.0),
        ("drop", 56.0),
        ("break", 72.0),
        ("drop", 80.0),
        ("outro", 96.0),
    ]
    .to_vec();
    inject(&mut h, 0, sectioned(120.0, &labels, "Ten"));
    until(&mut h, "loaded", |s| s["decks"][0]["track"].is_object());
    // ✦: the first 8 sections onto the pads, on their first beats (a bar is 2 s at 120).
    click(&mut h, "Deck A Hot Cues on Sections");
    let st = until(&mut h, "section cues", |s| s["decks"][0]["hot_cues"][7].is_number());
    let cues: Vec<f64> = st["decks"][0]["hot_cues"].as_array().unwrap().iter().map(|v| v.as_f64().unwrap()).collect();
    assert_eq!(cues, [0.0, 16.0, 32.0, 48.0, 80.0, 96.0, 112.0, 144.0]);
    // BANK: the next 8 (here the last two), the rest of the pads cleared.
    click(&mut h, "Deck A Section Bank");
    let st = until(&mut h, "bank B", |s| s["decks"][0]["hot_cues"][0] == 160.0);
    assert_eq!(st["decks"][0]["hot_cues"][1], 192.0);
    assert!(st["decks"][0]["hot_cues"][2].is_null());
    // LOOP: a pad sets that loop; again exits it.
    click(&mut h, "Deck A pads: LOOP");
    press(&mut h, "Deck A Loop Pad 4");
    release(&mut h, "Deck A Loop Pad 4");
    until(&mut h, "a 4-beat loop", |s| s["decks"][0]["loop"]["on"] == true);
    // JUMP: back and on.
    click(&mut h, "Deck A pads: JUMP");
    assert!(h.query_by_label("Deck A Jump Pad -16").is_some() && h.query_by_label("Deck A Jump Pad 32").is_some());
    // FX: held, the effect plays on the deck; let go, it stops.
    click(&mut h, "Deck A pads: FX");
    press(&mut h, "Deck A FX Pad Roll ¼");
    let st = until(&mut h, "roll on", |s| s["fx"]["on"] == true);
    assert_eq!((st["fx"]["effect"].as_str(), st["fx"]["channel"].as_str(), st["fx"]["beats"].as_f64()), (Some("roll"), Some("a"), Some(0.25)));
    release(&mut h, "Deck A FX Pad Roll ¼");
    until(&mut h, "roll off", |s| s["fx"]["on"] == false);
}

/// A crate built around a track from its right-click menu: the seed and what mixes with it, as
/// a list of its own in the Crates menu; a track added to a new crate, renamed, then deleted.
#[test]
fn a_crate_is_built_around_a_track_and_listed_as_its_own() {
    use soundcraft_ui_egui::library_browser::Source;
    let dir = Scratch::new("crates");
    let mut h = harness(&dir.0, 40.0);
    wait_row(&mut h, "Alpha");
    wait_row(&mut h, "Beta");
    h.get_by_label("Track Alpha").click_secondary();
    steps(&mut h, 2);
    click(&mut h, "Build a 2-Hour Crate Around This");
    assert_eq!(h.state().decks_view.browser.source, Source::Crate("Around Alpha".into()), "{}", h.state().ui.status);
    assert!(h.state().ui.status.contains("2 tracks"), "{}", h.state().ui.status);
    // The crate lists the seed first, then Beta (9A, 126 bpm) with why.
    let start = std::time::Instant::now();
    // (The library's rows show until the crate's are in.)
    while h.state().decks_view.browser.rows.get(1).is_none_or(|r| r.why.is_none()) {
        assert!(start.elapsed() < std::time::Duration::from_secs(8), "no crate rows: {:?}", h.state().decks_view.browser.error);
        step(&mut h);
    }
    let rows = h.state().decks_view.browser.rows.clone();
    assert_eq!(rows.iter().map(|r| r.title.as_str()).collect::<Vec<_>>(), ["Alpha", "Beta"]);
    assert!(rows[1].why.as_deref().is_some_and(|w| w.contains("8A→9A")), "{:?}", rows[1].why);
    // The Crates menu names it and shows it.
    assert!(h.query_by_label("Crate: Around Alpha").is_some());
    // Beta into a new crate of its own, then that crate deleted.
    steps(&mut h, 4);
    h.get_by_label("Track Beta").click_secondary();
    steps(&mut h, 3);
    h.get_by_label_contains("Add to Crate").hover();
    steps(&mut h, 2);
    click(&mut h, "New Crate");
    assert_eq!(h.state().decks_view.browser.source, Source::Crate("Crate 1".into()), "{}", h.state().ui.status);
    let l = h.state_mut().engine.execute("crate.list", &json!({})).unwrap();
    assert_eq!(l["crates"].as_array().map(Vec::len), Some(2), "{l}");
    h.state_mut().run("crate.delete", json!({"name": "Crate 1"})).unwrap();
    assert_eq!(h.state_mut().engine.execute("crate.list", &json!({})).unwrap()["crates"][0]["name"], "Around Alpha");
}

/// Pre-triggering: SHIFT+Play on the stopped deck starts it on the playing deck's next phrase;
/// SHIFT+Play on the playing deck stops it at its next; SHIFT+Play again calls one off; SHIFT on a
/// hot cue pad jumps there on the next phrase; LOOP PHRASE loops the phrase playing; SYNC puts a
/// deck in phrase with the other.
#[test]
fn shift_pre_triggers_on_the_next_phrase_and_phrase_keys_act_on_phrases() {
    let dir = Scratch::new("pretrigger");
    let mut h = harness(&dir.0, 40.0);
    wait_row(&mut h, "Alpha");
    double_click(&mut h, "Track Alpha");
    until(&mut h, "Alpha on A", |s| s["decks"][0]["track"]["title"] == "alpha" && s["decks"][0]["loading"] == false);
    h.get_by_label("Track Beta").click();
    steps(&mut h, 2);
    h.key_press_modifiers(Modifiers::SHIFT, Key::ArrowRight);
    until(&mut h, "Beta on B", |s| s["decks"][1]["track"]["title"] == "beta" && s["decks"][1]["loading"] == false);
    click(&mut h, "Deck A Play");
    until(&mut h, "A plays", |s| s["decks"][0]["playing"] == true);
    // B waits for A's next phrase (8 bars of 120 bpm: 16 s), then plays.
    h.get_by_label("Deck B Play").click_modifiers(Modifiers::SHIFT);
    steps(&mut h, 2);
    let st = until(&mut h, "B armed", |s| s["decks"][1]["pre"]["action"] == "play");
    assert_eq!(st["decks"][1]["pre"]["on"], "a");
    assert!(st["decks"][1]["playing"] == false && h.state().ui.status.contains("plays on Deck A's next phrase"), "{}", h.state().ui.status);
    // Again: called off.
    h.get_by_label("Deck B Play").click_modifiers(Modifiers::SHIFT);
    steps(&mut h, 2);
    until(&mut h, "B called off", |s| s["decks"][1]["pre"].is_null());
    // A stops at its next phrase.
    h.get_by_label("Deck A Play").click_modifiers(Modifiers::SHIFT);
    steps(&mut h, 2);
    let st = until(&mut h, "A armed", |s| s["decks"][0]["pre"]["action"] == "stop");
    assert!((st["decks"][0]["pre"]["at"].as_f64().unwrap() - 16.0).abs() < 0.05, "{st}");
    // Hot cue C (set here) is a jump on the next phrase, replacing the stop.
    h.state_mut().run("deck.hotcue", json!({"deck": "a", "n": 3, "action": "set"})).unwrap();
    steps(&mut h, 4);
    h.get_by_label("Deck A Hot Cue C").click_modifiers(Modifiers::SHIFT);
    steps(&mut h, 2);
    until(&mut h, "A jump armed", |s| s["decks"][0]["pre"]["action"] == "jump");
    // Ctrl+click pre-aligns it: a jump now, so the cue lands on the next phrase (the armed jump
    // goes with the seek).
    h.get_by_label("Deck A Hot Cue C").click_modifiers(Modifiers::CTRL);
    steps(&mut h, 2);
    assert!(h.state().ui.status.contains("pre-aligned"), "{}", h.state().ui.status);
    until(&mut h, "pre-aligned", |s| s["decks"][0]["pre"].is_null());
    // LOOP PHRASE: the phrase playing (bars 1–8: 0–16 s) loops.
    click(&mut h, "Deck A Phrase Loop");
    let st = until(&mut h, "phrase loop", |s| s["decks"][0]["loop"]["on"] == true);
    assert!(
        st["decks"][0]["loop"]["in"].as_f64().unwrap().abs() < 0.05 && (st["decks"][0]["loop"]["out"].as_f64().unwrap() - 16.0).abs() < 0.05,
        "{st}"
    );
    // Phrase SYNC on B: a refusal says B needs A playing; B jumps to A's place in its phrase.
    h.state_mut().run("deck.loop", json!({"deck": "a", "action": "exit"})).unwrap();
    click(&mut h, "Deck B Play");
    until(&mut h, "B plays", |s| s["decks"][1]["playing"] == true);
    click(&mut h, "Deck B Phrase Sync");
    let st = until(&mut h, "in phrase", |s| {
        let (a, b) = (s["decks"][0]["position"].as_f64().unwrap_or(0.0), s["decks"][1]["position"].as_f64().unwrap_or(0.0));
        // Alpha at 120 bpm, Beta at 126: the same beat count into their 8-bar phrases.
        let (ba, bb) = (a * 2.0 % 32.0, b * 2.1 % 32.0);
        (ba - bb).abs() < 1.2 || (ba - bb).abs() > 30.8
    });
    let _ = st;
}

/// Sections edited from the deck: renamed and split, then the section cues follow them.
#[test]
fn sections_are_edited_on_the_deck() {
    let dir = Scratch::new("sections");
    let mut h = harness(&dir.0, 40.0);
    wait_row(&mut h, "Alpha");
    double_click(&mut h, "Track Alpha");
    until(&mut h, "Alpha on A", |s| s["decks"][0]["track"]["title"] == "alpha" && s["decks"][0]["loading"] == false);
    // mixforge's fixture sections: intro 0–16 s, drop 16–32 s, outro after (120 bpm: 8 bars each).
    let v = h.state_mut().run("deck.sections", json!({"deck": "a", "action": "rename", "at": 20.0, "label": "buildup"})).unwrap();
    assert_eq!(v["sections"][1]["label"], "buildup", "{v}");
    let v = h.state_mut().run("deck.sections", json!({"deck": "a", "action": "split", "at": 8.0})).unwrap();
    let labels: Vec<&str> = v["sections"].as_array().unwrap().iter().map(|x| x["label"].as_str().unwrap()).collect();
    assert_eq!(labels, ["intro", "intro", "buildup", "outro"], "{v}");
    let v = h.state_mut().run("deck.sections", json!({"deck": "a", "action": "rename", "at": 9.0, "label": "drop"})).unwrap();
    assert!((v["sections"][1]["start"].as_f64().unwrap() - 8.0).abs() < 0.01, "{v}");
    // decks.state shows them, and the section cues land on them.
    steps(&mut h, 2);
    let st = state(&mut h);
    assert_eq!(st["decks"][0]["track"]["sections"][1]["label"], "drop", "{st}");
    let v = h.state_mut().run("deck.section_cues", json!({"deck": "a", "replace": true})).unwrap();
    assert_eq!(v["set"].as_array().map(Vec::len), Some(4), "{v}");
    let err = h.state_mut().run("deck.sections", json!({"deck": "a", "action": "rename", "label": "chorus"})).unwrap_err();
    assert!(err.contains("label"), "{err}");
}

/// MAGIC CUES puts the electronic preset's cues on the track's sections (mixforge's computed
/// cues give way, a cue of the user's own stays); with Apply on Load each track gets them.
#[test]
fn magic_cues_land_on_the_sections_and_on_load() {
    let dir = Scratch::new("magic");
    let mut h = harness(&dir.0, 40.0);
    wait_row(&mut h, "Alpha");
    double_click(&mut h, "Track Alpha");
    until(&mut h, "Alpha on A", |s| s["decks"][0]["track"]["title"] == "alpha" && s["decks"][0]["loading"] == false);
    // A cue of the user's own on pad H.
    h.state_mut().run("deck.seek", json!({"deck": "a", "at": 5.0})).unwrap();
    steps(&mut h, 4);
    h.state_mut().run("deck.hotcue", json!({"deck": "a", "n": 8, "action": "set"})).unwrap();
    until(&mut h, "H set", |s| s["decks"][0]["hot_cues"][7].is_number());
    click(&mut h, "Deck A Magic Cues");
    // The fixture's sections: intro 0, drop 16, outro 32 (seconds).
    let st = until(&mut h, "magic cues", |s| s["decks"][0]["hot_cues"][2] == json!(32.0));
    assert_eq!(st["decks"][0]["hot_cues"][0], json!(0.0), "{st}");
    assert_eq!(st["decks"][0]["hot_cues"][1], json!(16.0), "{st}");
    assert!(st["decks"][0]["hot_cues"][3].is_null(), "pads left over are cleared: {st}");
    assert!((st["decks"][0]["hot_cues"][7].as_f64().unwrap() - 5.0).abs() < 0.6, "the user's own stays: {st}");
    // A saved loop on pad C: the state reports it (2 bars), and the trance preset puts its
    // hook loop's on a pad (the fixture has no breakdown: no hook loop, and pad C's goes).
    h.state_mut().run("deck.hotcue", json!({"deck": "a", "n": 3, "action": "loop", "beats": 8})).unwrap();
    until(&mut h, "saved loop", |s| s["decks"][0]["hot_loops"][2] == json!(8.0));
    let v = h.state_mut().run("deck.magic_cues", json!({"deck": "a", "preset": "trance"})).unwrap();
    assert!(v["set"].as_array().is_some_and(|a| a.iter().any(|x| x["section"] == "Drop")), "{v}");
    until(&mut h, "the preset's loops", |s| s["decks"][0]["hot_loops"][2].is_null());
    // Apply on load: Beta gets them as it loads.
    h.state_mut().ui.magic_cues_on_load = Some("electronic".into());
    h.get_by_label("Track Beta").click();
    steps(&mut h, 2);
    h.key_press_modifiers(Modifiers::SHIFT, Key::ArrowRight);
    until(&mut h, "Beta on B", |s| s["decks"][1]["track"]["title"] == "beta" && s["decks"][1]["loading"] == false);
    // (mixforge's computed cues fill two pads; the preset's intro, drop and outro three, on
    // Beta's own bars at 126 bpm.)
    let st = until(&mut h, "magic on load", |s| s["decks"][1]["hot_cues"][2].as_f64().is_some_and(|x| (x - 32.4).abs() < 0.1));
    assert!(st["decks"][1]["hot_cues"][1].as_f64().is_some_and(|x| (x - 15.24).abs() < 0.1), "{st}");
}

/// The SECTIONS pads: Alt+click sequences sections; the sequence's jump fires as the section
/// playing ends; `]` jumps to the next section at the next bar.
#[test]
fn sections_pads_sequence_and_jump() {
    let dir = Scratch::new("sequence");
    let mut h = harness(&dir.0, 40.0);
    wait_row(&mut h, "Alpha");
    double_click(&mut h, "Track Alpha");
    until(&mut h, "Alpha on A", |s| s["decks"][0]["track"]["title"] == "alpha" && s["decks"][0]["loading"] == false);
    click(&mut h, "Deck A pads: SECTIONS");
    // The fixture's sections: intro 0–16 s, drop 16–32 s, outro 32–40 s. Drop, then intro.
    h.get_by_label("Deck A Section Pad 2").click_modifiers(Modifiers::ALT);
    steps(&mut h, 2);
    h.get_by_label("Deck A Section Pad 1").click_modifiers(Modifiers::ALT);
    steps(&mut h, 2);
    let st = state(&mut h);
    assert_eq!(st["decks"][0]["sequence"]["steps"], json!([2, 1]), "{st}");
    // Into the drop's last two seconds, playing; the sequence then jumps to the intro as it ends.
    h.state_mut().run("deck.seek", json!({"deck": "a", "at": 30.0})).unwrap();
    click(&mut h, "Deck A Play");
    until(&mut h, "A plays", |s| s["decks"][0]["playing"] == true);
    click(&mut h, "Deck A Sequence Play");
    until(&mut h, "armed", |s| s["decks"][0]["pre"]["action"] == "jump" && (s["decks"][0]["pre"]["at"].as_f64().unwrap_or(0.0) - 32.0).abs() < 0.05);
    let st = until(&mut h, "jumped to the intro", |s| s["decks"][0]["position"].as_f64().is_some_and(|p| p < 3.0));
    assert_eq!(st["decks"][0]["sequence"]["step"], 2, "{st}");
    // `]`: the next section (the drop) at the next bar.
    h.key_press(Key::CloseBracket);
    until(&mut h, "next section", |s| s["decks"][0]["position"].as_f64().is_some_and(|p| (16.0..18.0).contains(&p)));
}

/// A track split ahead (here by a stand-in for Demucs: each stem a quarter of the track) loads
/// with its stems: the STEMS pads mute and solo them, now or on the next phrase.
#[test]
fn a_split_track_plays_its_stems_on_the_deck() {
    use soundcraft_engine::cmd::stems::{self, StemCache, StemRunner};
    let dir = Scratch::new("deckstems");
    let mut h = harness(&dir.0, 40.0);
    let cache = dir.0.join("stem-cache");
    let alpha = dir.0.join("alpha.wav");
    let runner: StemRunner = std::sync::Arc::new(|input: &Path, out: &Path, _: &dyn Fn() -> bool| {
        let (_, src) = soundcraft_audio_io::decode(&std::fs::read(input).unwrap(), Some("wav")).unwrap();
        let folder = out.join("htdemucs").join(input.file_stem().unwrap());
        std::fs::create_dir_all(&folder).unwrap();
        let mut paths: [PathBuf; 4] = Default::default();
        for (name, path) in soundcraft_engine::model::STEMS.iter().zip(paths.iter_mut()) {
            let quarter =
                AudioBuffer { sample_rate: src.sample_rate, channels: src.channels.iter().map(|c| c.iter().map(|x| x * 0.25).collect()).collect() };
            *path = folder.join(format!("{name}.wav"));
            std::fs::write(&*path, soundcraft_audio_io::encode(&quarter, &EncodeOptions::default()).unwrap()).unwrap();
        }
        Ok(paths)
    });
    let split =
        stems::split(&StemCache::new(&cache).with_free_space(0, std::sync::Arc::new(|_: &Path| Some(u64::MAX))), &alpha, &runner, &|| false).unwrap();
    assert!(!split.hit);
    h.state_mut().engine.set_deck_stem_cache(cache);
    wait_row(&mut h, "Alpha");
    double_click(&mut h, "Track Alpha");
    until(&mut h, "Alpha on A with its stems", |s| s["decks"][0]["track"]["title"] == "alpha" && s["decks"][0]["stems"]["loaded"] == true);
    click(&mut h, "Deck A pads: STEMS");
    click(&mut h, "Deck A Stem Pad 2");
    until(&mut h, "drums muted", |s| s["decks"][0]["stems"]["muted"] == json!(["drums"]));
    // Playing, SHIFT+solo bass waits for the next phrase (16 s at 120 bpm).
    click(&mut h, "Deck A Play");
    until(&mut h, "A plays", |s| s["decks"][0]["playing"] == true);
    h.get_by_label("Deck A Stem Pad 7").click_modifiers(Modifiers::SHIFT);
    steps(&mut h, 2);
    let st = until(&mut h, "solo armed", |s| s["decks"][0]["stems"]["pre_at"].as_f64().is_some_and(|x| (x - 16.0).abs() < 0.05));
    assert_eq!(st["decks"][0]["stems"]["muted"], json!(["drums"]), "not yet: {st}");
    click(&mut h, "Deck A Stems All On");
    until(&mut h, "all on", |s| s["decks"][0]["stems"]["muted"] == json!([]) && s["decks"][0]["stems"]["pre_at"].is_null());
}

/// Quantised start: with quantise on, Play on the stopped deck lands on the playing deck's bar
/// (120 bpm: 2 s), waiting when early and catching up when up to a beat late.
#[test]
fn play_starts_on_the_other_decks_bar_early_or_late() {
    let dir = Scratch::new("qstart");
    let mut h = harness(&dir.0, 40.0);
    wait_row(&mut h, "Alpha");
    double_click(&mut h, "Track Alpha");
    until(&mut h, "Alpha on A", |s| s["decks"][0]["track"]["title"] == "alpha" && s["decks"][0]["loading"] == false);
    h.get_by_label("Track Alpha").click();
    steps(&mut h, 2);
    h.key_press_modifiers(Modifiers::SHIFT, Key::ArrowRight);
    until(&mut h, "Alpha on B", |s| s["decks"][1]["track"]["title"] == "alpha" && s["decks"][1]["loading"] == false);
    click(&mut h, "Deck A Play");
    until(&mut h, "A plays", |s| s["decks"][0]["playing"] == true);
    // Bars apart: A's and B's places differ by whole bars.
    let in_bars = |s: &Value| {
        let d = (s["decks"][0]["position"].as_f64().unwrap() - s["decks"][1]["position"].as_f64().unwrap()).rem_euclid(2.0);
        d.min(2.0 - d) < 0.03
    };
    // Early (more than a beat into A's bar): B waits for the next bar.
    until(&mut h, "A well into a bar", |s| (0.8..1.6).contains(&s["decks"][0]["position"].as_f64().unwrap().rem_euclid(2.0)));
    let v = h.state_mut().run("deck.play", json!({"deck": "b"})).unwrap();
    assert_eq!(v["late_beats"], 0, "{v}");
    let st = until(&mut h, "B started", |s| s["decks"][1]["playing"] == true && s["decks"][1]["position"].as_f64().unwrap() > 0.2);
    assert!(in_bars(&st), "{st}");
    // Late (within a beat of A's bar): B starts at once, moved on.
    h.state_mut().run("deck.pause", json!({"deck": "b"})).unwrap();
    h.state_mut().run("deck.seek", json!({"deck": "b", "at": 0.0})).unwrap();
    until(&mut h, "B back", |s| s["decks"][1]["playing"] == false && s["decks"][1]["position"].as_f64() == Some(0.0));
    until(&mut h, "A just past a bar", |s| (0.1..0.35).contains(&s["decks"][0]["position"].as_f64().unwrap().rem_euclid(2.0)));
    let v = h.state_mut().run("deck.play", json!({"deck": "b"})).unwrap();
    assert!(v["late_beats"].as_f64().is_some_and(|l| l > 0.1 && l < 1.0), "{v}");
    let st = until(&mut h, "B caught up", |s| s["decks"][1]["playing"] == true && s["decks"][1]["position"].as_f64().unwrap() > 0.3);
    assert!(in_bars(&st), "{st}");
}

/// A mix style: Drop Swap puts the incoming on its drop, armed for the playing track's drop,
/// which stops there; on that sample B plays from its drop and A stops.
#[test]
fn a_drop_swap_starts_the_incoming_drop_on_the_playing_drop() {
    let dir = Scratch::new("dropswap");
    let mut h = harness(&dir.0, 40.0);
    wait_row(&mut h, "Alpha");
    double_click(&mut h, "Track Alpha");
    until(&mut h, "Alpha on A", |s| s["decks"][0]["track"]["title"] == "alpha" && s["decks"][0]["loading"] == false);
    h.get_by_label("Track Beta").click();
    steps(&mut h, 2);
    h.key_press_modifiers(Modifiers::SHIFT, Key::ArrowRight);
    until(&mut h, "Beta on B", |s| s["decks"][1]["track"]["title"] == "beta" && s["decks"][1]["loading"] == false);
    // A plays, three seconds before its drop (16 s).
    h.state_mut().run("deck.seek", json!({"deck": "a", "at": 13.0})).unwrap();
    click(&mut h, "Deck A Play");
    until(&mut h, "A plays", |s| s["decks"][0]["playing"] == true);
    let v = h.state_mut().run("deck.mix_style", json!({"deck": "b", "style": "drop_swap"})).unwrap();
    assert_eq!(v["point"], "its drop", "{v}");
    let st = until(&mut h, "armed", |s| s["decks"][1]["pre"]["action"] == "play" && s["decks"][0]["pre"]["action"] == "stop");
    assert!((st["decks"][1]["position"].as_f64().unwrap() - 15.24).abs() < 0.05, "B on its drop: {st}");
    assert!((st["decks"][0]["pre"]["at"].as_f64().unwrap() - 16.0).abs() < 0.05, "{st}");
    let st = until(&mut h, "swapped", |s| s["decks"][1]["playing"] == true && s["decks"][0]["playing"] == false);
    assert!((st["decks"][0]["position"].as_f64().unwrap() - 16.0).abs() < 0.1, "A stopped on its drop: {st}");
    // Refused politely on the deck that plays (B now).
    let v = h.state_mut().run("deck.mix_style", json!({"deck": "b", "style": "seamless"})).unwrap();
    assert_eq!(v["armed"], false, "{v}");
}
