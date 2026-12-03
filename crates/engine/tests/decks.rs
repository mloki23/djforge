//! The live deck commands: `deck.load` reads files on its own thread and grids them (given,
//! mixforge, BPM tag), and the transport and mixer commands queue the audio engine's
//! commands, refusing what can't be done. Files live in a temporary folder removed on drop;
//! mixforge's analysis is always a fake.

use serde_json::{Value, json};
use soundcraft_audio_io::{AudioBuffer, wav_float_header};
use soundcraft_engine::{DeckRequest, Engine, TransportRequest};
use soundcraft_mix::{DeckCmd, DeckId, EqBand, HotCueAction, LoopAction};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

const RATE: u32 = 48_000;

struct Scratch(PathBuf);

impl Scratch {
    fn new(name: &str) -> Scratch {
        let dir = std::env::temp_dir().join(format!("djforge-decks-{name}-{}", std::process::id()));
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

fn wav(dir: &Path, name: &str, secs: f64) -> String {
    let frames = (secs * f64::from(RATE)) as usize;
    let channels = (0..2).map(|_| (0..frames).map(|k| (0.2 * (k as f64 * 0.05).sin()) as f32).collect()).collect();
    let buf = AudioBuffer { sample_rate: RATE, channels };
    let mut bytes = wav_float_header(2, RATE, frames as u64).unwrap();
    bytes.extend(buf.interleaved().iter().flat_map(|x| x.to_le_bytes()));
    let path = dir.join(name);
    std::fs::write(&path, bytes).unwrap();
    path.to_string_lossy().into_owned()
}

fn engine() -> Engine {
    let mut e = Engine::default();
    e.live_audio = true;
    e
}

fn run(e: &mut Engine, cmd: &str, p: Value) -> Value {
    e.execute(cmd, &p).unwrap_or_else(|err| panic!("{cmd} {p}: {err}"))
}

fn err(e: &mut Engine, cmd: &str, p: Value) -> String {
    e.execute(cmd, &p).err().unwrap_or_else(|| panic!("{cmd} {p} should be refused")).to_string()
}

/// Waits for the loads under way and returns what they reported.
fn wait(e: &mut Engine) -> Vec<Value> {
    let mut out = Vec::new();
    for _ in 0..2000 {
        out.extend(e.poll_deck_loads().into_iter().map(|r| r.unwrap_or_else(|err| json!({"error": err.to_string()}))));
        if !e.deck_loading() {
            return out;
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    panic!("the deck load never finished");
}

fn deck_cmds(e: &mut Engine) -> Vec<DeckCmd> {
    std::mem::take(&mut e.transport_requests)
        .into_iter()
        .filter_map(|r| match r {
            TransportRequest::Deck(DeckRequest(c)) => Some(c),
            _ => None,
        })
        .collect()
}

#[test]
fn deck_load_runs_off_the_ui_thread_and_falls_back_to_the_bpm_tag() {
    let dir = Scratch::new("tag");
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("../audio-io/tests/fixtures/mp3/cbr128_44k_stereo.mp3");
    let fill = soundcraft_audio_io::mp3tags::TagFill { camelot: Some("8A"), bpm: Some(124.0), prep_note: "" };
    let (tagged, _) = soundcraft_audio_io::mp3tags::fill(&std::fs::read(fixture).unwrap(), &fill).unwrap();
    let path = dir.0.join("tagged.mp3");
    std::fs::write(&path, tagged).unwrap();
    let mut e = engine();
    let seen = Arc::new(Mutex::new(None));
    let s = Arc::clone(&seen);
    e.set_analyse(Arc::new(move |_: &str, _: &dyn Fn() -> bool| {
        *s.lock().unwrap() = Some(std::thread::current().id());
        Err("not analysed by mixforge".to_string())
    }));
    let r = run(&mut e, "deck.load", json!({"path": path}));
    assert_eq!((r["deck"].as_str(), r["loading"].as_bool()), (Some("a"), Some(true)), "returns at once");
    let done = wait(&mut e);
    let ran_on = seen.lock().unwrap().expect("the analysis ran");
    assert_ne!(ran_on, std::thread::current().id(), "the load ran on a thread of its own");
    assert_eq!(done.len(), 1);
    let v = &done[0];
    assert_eq!(
        (v["grid"].as_str(), v["analysis_error"].as_str(), v["key"].as_str()),
        (Some("tag"), Some("not analysed by mixforge"), Some("8A")),
        "{v}"
    );
    assert!((v["bpm"].as_f64().unwrap() - 124.0).abs() < 1e-6);
    let t = e.deck_tracks[0].clone().unwrap();
    assert_eq!(t.grid.as_ref().unwrap().first(), 0.0);
    assert_eq!(e.deck_loads.len(), 1, "the prepared deck waits for the host");
    assert_eq!(e.deck_loads[0].0, DeckId::A);
    assert!(e.messages.iter().any(|m| m.starts_with("Deck A: loaded")));
}

/// An analysis as mixforge's library holds it (`analysis.py`, sections from `structure.py`):
/// 128 bpm from 0.5 s, 40 bars.
fn analysis() -> Value {
    json!({
        "bpm": 128.0, "first_downbeat": 0.5, "duration": 75.0, "audio_end": 75.5, "camelot": "5A", "key": "C minor",
        "constant_tempo": true, "downbeat_confidence": 0.9, "lufs": -8.0,
        "grid_ok_4bar": vec![true; 10],
        "bar_change": vec![1.0; 40],
        "sections": [{"bar": 0, "label": "intro"}, {"bar": 16, "label": "build"}, {"bar": 24, "label": "drop"}]
    })
}

#[test]
fn mixforge_gives_the_grid_key_and_its_mix_points_as_hot_cues() {
    let dir = Scratch::new("mixforge");
    let path = wav(&dir.0, "track.wav", 75.0);
    let mut e = engine();
    e.set_analyse(Arc::new(|_: &str, _: &dyn Fn() -> bool| Ok(analysis())));
    run(&mut e, "deck.load", json!({"path": path, "deck": "b"}));
    let v = wait(&mut e).remove(0);
    assert_eq!(
        (v["deck"].as_str(), v["grid"].as_str(), v["key"].as_str(), v["title"].as_str(), v["cues_from"].as_str()),
        (Some("b"), Some("mixforge"), Some("5A"), Some("track"), Some("mixforge")),
        "{v}"
    );
    assert_eq!(v["priming_ms"], 0.0, "not an MP3");
    let t = e.deck_tracks[1].clone().unwrap();
    assert_eq!(t.grid.as_ref().unwrap().first(), 0.5 * 48_000.0);
    // Mix in on the first downbeat, the bass 16 bars on; Mix out on the drop (bar 24), the last
    // boundary leaving room; Bass gone 24 bars after it falls past the end.
    let bar = 1.875 * 48_000.0;
    assert_eq!(t.cues[..5], [Some(24_000.0), Some(24_000.0 + 16.0 * bar), Some(24_000.0 + 24.0 * bar), None, None]);
    // Given bpm wins over the analysis's grid.
    run(&mut e, "deck.load", json!({"path": path, "deck": "a", "bpm": 140, "first_beat": 0.1}));
    let v = wait(&mut e).remove(0);
    assert_eq!(v["grid"], "given");
    // A file that won't load says why, and leaves the deck as it was.
    run(&mut e, "deck.load", json!({"path": dir.0.join("missing.wav"), "deck": "a"}));
    let v = wait(&mut e).remove(0);
    assert!(v["error"].as_str().unwrap().contains("missing.wav"), "{v}");
    assert!((e.deck_tracks[0].as_ref().unwrap().bpm.unwrap() - 140.0).abs() < 1e-6);
}

#[test]
fn a_track_in_the_open_set_takes_the_sets_cues() {
    let dir = Scratch::new("set");
    let (a, b) = (wav(&dir.0, "a.wav", 40.0), wav(&dir.0, "b.wav", 40.0));
    let mut e = engine();
    let ra = run(&mut e, "dj.load_warped", json!({"path": a, "bpm": 120, "first_beat": 0.0, "at_bar": 1}));
    let rb = run(&mut e, "dj.load_warped", json!({"path": b, "bpm": 120, "first_beat": 0.0, "at_bar": 9}));
    run(&mut e, "dj.transition", json!({"out_clip": ra["clip"], "in_clip": rb["clip"], "build_bars": 4, "out_bars": 4}));
    e.set_analyse(Arc::new(|_: &str, _: &dyn Fn() -> bool| Ok(analysis())));
    run(&mut e, "deck.load", json!({"path": b, "deck": "a"}));
    let v = wait(&mut e).remove(0);
    assert_eq!(v["cues_from"], "session", "{v}");
    let t = e.deck_tracks[0].clone().unwrap();
    // B comes in on bar 9 (its first beat) and its bass hits 4 bars (8 s at 120 bpm) later; it
    // goes out nowhere in this set.
    let [mix_in, hit, out, gone] = [0, 1, 2, 3].map(|i| t.cues[i]);
    assert!(mix_in.unwrap().abs() < 1.0 && (hit.unwrap() - 8.0 * 48_000.0).abs() < 1.0, "{mix_in:?} {hit:?}");
    assert_eq!((out, gone), (None, None));
    // A plays out of it: Mix out on the same bar, 8 bars (16 s) into A; Bass gone 8 bars on.
    run(&mut e, "deck.load", json!({"path": a, "deck": "b"}));
    wait(&mut e);
    let t = e.deck_tracks[1].clone().unwrap();
    assert!((t.cues[2].unwrap() - 16.0 * 48_000.0).abs() < 1.0 && (t.cues[3].unwrap() - 32.0 * 48_000.0).abs() < 1.0, "{:?}", t.cues);
}

#[test]
fn a_playing_deck_refuses_a_load_unless_forced_even_if_it_started_while_decoding() {
    let dir = Scratch::new("lock");
    let path = wav(&dir.0, "a.wav", 4.0);
    let mut e = engine();
    e.deck_status.decks[0].playing = true;
    assert!(err(&mut e, "deck.load", json!({"path": path, "deck": "a"})).contains("Deck A is playing: pause it first"));
    run(&mut e, "deck.load", json!({"path": path, "deck": "a", "force": true, "bpm": 120}));
    assert!(wait(&mut e)[0]["error"].is_null());
    assert_eq!(e.deck_loads.len(), 1);
    // Issued while stopped, started before the file was ready: refused at the finish.
    run(&mut e, "deck.load", json!({"path": path, "deck": "b"}));
    e.deck_status.decks[1].playing = true;
    let v = wait(&mut e).remove(0);
    assert!(v["error"].as_str().unwrap().contains("Deck B is playing"), "{v}");
    assert_eq!(e.deck_loads.len(), 1, "nothing handed on");
}

#[test]
fn the_last_load_issued_wins_and_the_one_it_replaces_stops_early() {
    let dir = Scratch::new("gen");
    let (slow, fast) = (wav(&dir.0, "slow.wav", 4.0), wav(&dir.0, "fast.wav", 4.0));
    let mut e = engine();
    let stopped = Arc::new(Mutex::new(false));
    let s = Arc::clone(&stopped);
    e.set_analyse(Arc::new(move |_: &str, stop: &dyn Fn() -> bool| {
        for _ in 0..2000 {
            if stop() {
                *s.lock().unwrap() = true;
                return Err("cancelled".into());
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        Ok(json!({"bpm": 128.0, "first_downbeat": 0.0}))
    }));
    run(&mut e, "deck.load", json!({"path": slow, "deck": "a"}));
    run(&mut e, "deck.load", json!({"path": fast, "deck": "a", "bpm": 124}));
    let done = wait(&mut e);
    assert_eq!(done.len(), 1, "{done:?}");
    assert!(done[0]["path"].as_str().unwrap().ends_with("fast.wav"));
    assert!(*stopped.lock().unwrap(), "the superseded analysis was stopped");
    assert_eq!(e.deck_loads.len(), 1);
    assert!(e.deck_tracks[0].as_ref().unwrap().path.ends_with("fast.wav"));
}

#[test]
fn a_rate_change_while_loading_refuses_and_a_lost_track_is_forgotten() {
    let dir = Scratch::new("rate");
    let path = wav(&dir.0, "a.wav", 4.0);
    let mut e = engine();
    run(&mut e, "deck.load", json!({"path": path, "deck": "a", "bpm": 120}));
    e.session_mut().sample_rate = soundcraft_time::SampleRate::new(96_000).unwrap();
    assert!(wait(&mut e)[0]["error"].as_str().unwrap().contains("sample rate changed"));
    e.session_mut().sample_rate = soundcraft_time::SampleRate::new(48_000).unwrap();
    run(&mut e, "deck.load", json!({"path": path, "deck": "a", "bpm": 120}));
    wait(&mut e);
    let load = e.deck_loads[0].1.load();
    let mut st = e.deck_status;
    st.decks[0].load = load;
    e.set_deck_status(st);
    assert!(e.deck_tracks[0].is_some());
    // The audio thread's engine was replaced: the deck is empty, and so is decks.state.
    st.decks[0].load = 0;
    e.set_deck_status(st);
    assert!(e.deck_tracks[0].is_none());
    assert_eq!(run(&mut e, "decks.state", json!({}))["decks"][0]["track"], Value::Null);
    // Another session (perhaps at another rate) waits for the decks to stop.
    st.decks[1].playing = true;
    e.set_deck_status(st);
    assert!(err(&mut e, "session.new", json!({})).contains("pause the decks first"));
}

#[test]
fn an_mp3s_mixforge_grid_and_cues_move_by_its_priming() {
    let ok = std::process::Command::new("ffmpeg").arg("-version").output().is_ok_and(|o| o.status.success());
    if !ok {
        println!("note: ffmpeg is not on the PATH; this test checks nothing");
        return;
    }
    let dir = Scratch::new("priming");
    let path = dir.0.join("lame.mp3");
    let o = std::process::Command::new("ffmpeg")
        .args(["-v", "error", "-y", "-f", "lavfi", "-i", "sine=f=440:d=80:sample_rate=48000", "-c:a", "libmp3lame", "-b:a", "128k"])
        .arg(&path)
        .output()
        .unwrap();
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    let primed = soundcraft_audio_io::mp3gain::gapless_priming(&std::fs::read(&path).unwrap()).unwrap();
    assert_eq!(primed, (1105, 48_000), "a LAME gapless tag");
    let mut e = engine();
    e.set_analyse(Arc::new(|_: &str, _: &dyn Fn() -> bool| Ok(analysis())));
    run(&mut e, "deck.load", json!({"path": path, "deck": "a"}));
    let v = wait(&mut e).remove(0);
    assert!((v["priming_ms"].as_f64().unwrap() - 1105.0 / 48.0).abs() < 1e-6, "{v}");
    let t = e.deck_tracks[0].clone().unwrap();
    assert!((t.grid.as_ref().unwrap().first() - (24_000.0 - 1105.0)).abs() < 1e-6);
    assert!((t.cues[0].unwrap() - (24_000.0 - 1105.0)).abs() < 1e-6, "{:?}", t.cues);
    // A given grid is djforge's own: it stays.
    run(&mut e, "deck.load", json!({"path": path, "deck": "a", "bpm": 128, "first_beat": 0.5}));
    wait(&mut e);
    assert_eq!(e.deck_tracks[0].as_ref().unwrap().grid.as_ref().unwrap().first(), 24_000.0);
}

#[test]
fn deck_commands_queue_the_audio_engines_and_refuse_what_cant_be_done() {
    let dir = Scratch::new("cmds");
    let path = wav(&dir.0, "a.wav", 6.0);
    let mut headless = Engine::default();
    assert!(err(&mut headless, "deck.load", json!({"path": path})).contains("audio engine"));
    let mut e = engine();
    assert!(err(&mut e, "deck.play", json!({"deck": "a"})).contains("deck A is empty"));
    assert!(err(&mut e, "deck.play", json!({"deck": "c"})).contains("`deck`"));
    run(&mut e, "deck.load", json!({"path": path, "deck": "a", "bpm": 120}));
    run(&mut e, "deck.load", json!({"path": path, "deck": "b"}));
    wait(&mut e);
    e.transport_requests.clear();
    let a = DeckId::A;
    run(&mut e, "deck.play", json!({"deck": "a"}));
    run(&mut e, "deck.cue", json!({"deck": "a", "down": false}));
    run(&mut e, "deck.seek", json!({"deck": "a", "at": 1.5}));
    run(&mut e, "deck.pitch", json!({"deck": "a", "value": 4, "range": 16}));
    run(&mut e, "deck.hotcue", json!({"deck": "a", "n": 2, "action": "set"}));
    run(&mut e, "deck.loop", json!({"deck": "a", "beats": "1/4"}));
    run(&mut e, "deck.loop", json!({"deck": "a", "action": "halve"}));
    run(&mut e, "deck.beatjump", json!({"deck": "a", "beats": -4}));
    run(&mut e, "deck.eq", json!({"deck": "a", "band": "low", "db": "kill"}));
    run(&mut e, "deck.xfader", json!({"curve": "sharp"}));
    let cmds = deck_cmds(&mut e);
    let want = [
        DeckCmd::Play(a),
        DeckCmd::Cue { deck: a, down: false },
        DeckCmd::Seek { deck: a, at: 72_000.0 },
        DeckCmd::Pitch { deck: a, value: 0.04, range: Some(0.16), takeover: true },
        DeckCmd::HotCue { deck: a, n: 1, action: HotCueAction::Set, seq: 1 },
        DeckCmd::Loop { deck: a, action: LoopAction::Beats(0.25) },
        DeckCmd::Loop { deck: a, action: LoopAction::Halve },
        DeckCmd::BeatJump { deck: a, beats: -4.0 },
        DeckCmd::Eq { deck: a, band: EqBand::Low, db: -80.0 },
        DeckCmd::Crossfader { value: f32::NAN, curve: Some(soundcraft_mix::XfadeCurve::Sharp) },
    ];
    assert_eq!(cmds[..9], want[..9]);
    assert!(matches!(cmds.get(9), Some(DeckCmd::Crossfader { value, curve: Some(soundcraft_mix::XfadeCurve::Sharp) }) if value.is_nan()), "{cmds:?}");
    assert_eq!(cmds.len(), 10);
    // Deck B has no grid: no sync, no beat loops.
    assert!(err(&mut e, "deck.sync", json!({"deck": "a", "on": true})).contains("beat grid"));
    assert!(err(&mut e, "deck.loop", json!({"deck": "b", "beats": 4})).contains("beat grid"));
    for (cmd, p, why) in [
        ("deck.hotcue", json!({"deck": "a", "n": 9}), "`n`"),
        ("deck.loop", json!({"deck": "a", "beats": 64}), "`beats`"),
        ("deck.loop", json!({"deck": "a"}), "one of"),
        ("deck.pitch", json!({"deck": "a", "range": 10}), "`range`"),
        ("deck.eq", json!({"deck": "a", "band": "low", "db": 7}), "`db`"),
        ("deck.beatjump", json!({"deck": "a", "beats": 0}), "`beats`"),
        ("deck.jog", json!({"deck": "a", "delta": 0.5, "mode": "scratch"}), "`mode`"),
    ] {
        assert!(err(&mut e, cmd, p.clone()).contains(why), "{cmd} {p}");
    }
    assert!(deck_cmds(&mut e).is_empty(), "refusals queue nothing");
    let st = run(&mut e, "decks.state", json!({}));
    assert_eq!(st["decks"][0]["track"]["title"], "a");
    assert_eq!(st["decks"][1]["track"]["grid"], Value::Null);
    assert!(e.undo_history().is_empty(), "nothing here is undoable");
}

#[test]
fn arrangement_play_and_deck_play_say_that_the_other_stops() {
    let dir = Scratch::new("rule");
    let path = wav(&dir.0, "a.wav", 4.0);
    let mut e = engine();
    run(&mut e, "deck.load", json!({"path": path, "bpm": 120}));
    wait(&mut e);
    e.deck_status.decks[0].playing = true;
    run(&mut e, "transport.play", json!({}));
    assert!(e.messages.iter().any(|m| m == "The decks stopped: the arrangement plays"));
    e.deck_status.decks[0].playing = false;
    e.transport.playing = true;
    run(&mut e, "deck.play", json!({"deck": "a"}));
    assert!(e.messages.iter().any(|m| m == "The arrangement stopped: a deck plays"));
    // The idle deck is the default for a load.
    e.deck_status.decks[0].playing = true;
    assert_eq!(run(&mut e, "deck.load", json!({"path": path}))["deck"], "b");
    wait(&mut e);
}

/// The deck reports its track's own cues, with `edit` applied (slot, source samples or cleared).
fn report(e: &mut Engine, deck: usize, edits: &[(usize, Option<f64>)]) {
    let applied = deck_cmds(e).iter().filter_map(|c| if let DeckCmd::HotCue { seq, .. } = c { Some(*seq) } else { None }).max();
    let mut st = e.deck_status;
    st.decks[deck].load = e.deck_loads.last().unwrap().1.load();
    if st.decks[deck].load != e.deck_status.decks[deck].load {
        st.decks[deck].hot = e.deck_tracks[deck].clone().unwrap().cues;
    }
    st.decks[deck].hot_seq = st.decks[deck].hot_seq.max(applied.unwrap_or(0));
    for (slot, at) in edits {
        st.decks[deck].hot[*slot] = *at;
    }
    e.set_deck_status(st);
}

/// The fake audio thread is late: it publishes its state as before, the edits queued unapplied.
fn report_late(e: &mut Engine, deck: usize) {
    let mut st = e.deck_status;
    st.decks[deck].load = e.deck_loads.last().unwrap().1.load();
    e.set_deck_status(st);
}

fn kept(store: &Path) -> Value {
    serde_json::from_str(&std::fs::read_to_string(store).unwrap()).unwrap()
}

fn only_entry(store: &Path) -> Value {
    let v = kept(store);
    let tracks = v["tracks"].as_object().unwrap();
    assert_eq!(tracks.len(), 1, "{v}");
    tracks.values().next().unwrap().clone()
}

#[test]
fn hot_cues_set_or_cleared_are_kept_per_track_and_win_their_slots() {
    let dir = Scratch::new("hotcues");
    let path = wav(&dir.0, "track.wav", 75.0);
    let store = dir.0.join("settings").join("cue-store.json");
    let setup = |e: &mut Engine| {
        e.set_analyse(Arc::new(|_: &str, _: &dyn Fn() -> bool| Ok(analysis())));
        e.set_hotcue_store(store.clone());
    };
    let sr = f64::from(RATE);
    let mut e = engine();
    setup(&mut e);
    run(&mut e, "deck.load", json!({"path": path, "deck": "a"}));
    assert_eq!(wait(&mut e)[0]["user_cues"], 0);
    let computed = e.deck_tracks[0].clone().unwrap().cues;
    // An edit before the deck first reported its track is kept once it shows.
    run(&mut e, "deck.hotcue", json!({"deck": "a", "n": 1, "action": "set"}));
    report(&mut e, 0, &[(0, Some(10.0 * sr))]);
    assert_eq!(only_entry(&store)["cues"], json!({"1": 10.0}));
    // A change the user didn't make (no deck.hotcue) is not kept.
    report(&mut e, 0, &[(0, Some(10.0 * sr)), (4, Some(3.0 * sr))]);
    assert_eq!(only_entry(&store)["cues"], json!({"1": 10.0}));
    // Clear C and set F: each kept once the deck shows it.
    run(&mut e, "deck.hotcue", json!({"deck": "a", "n": 3, "action": "clear"}));
    run(&mut e, "deck.hotcue", json!({"deck": "a", "n": 6, "action": "set"}));
    report_late(&mut e, 0);
    assert_eq!(only_entry(&store)["cues"], json!({"1": 10.0}), "not applied yet");
    report(&mut e, 0, &[(0, Some(10.0 * sr)), (2, None), (5, Some(5.0 * sr))]);
    assert_eq!(only_entry(&store)["cues"], json!({"1": 10.0, "3": null, "6": 5.0}));
    // A prefilled slot set again while the audio thread is late (its state, the old cue, comes
    // frame after frame): the old position is never kept, the new one is once it is applied.
    run(&mut e, "deck.hotcue", json!({"deck": "a", "n": 1, "action": "set"}));
    let queued = std::mem::take(&mut e.transport_requests);
    for _ in 0..50 {
        report_late(&mut e, 0);
    }
    assert_eq!(only_entry(&store)["cues"]["1"], 10.0);
    e.transport_requests = queued;
    report(&mut e, 0, &[(0, Some(12.0 * sr))]);
    assert_eq!(only_entry(&store)["cues"]["1"], 12.0);
    // Loaded again (another run): the user's cues win their slots, the computed ones fill the rest.
    let mut again = engine();
    setup(&mut again);
    run(&mut again, "deck.load", json!({"path": path, "deck": "b"}));
    let v = wait(&mut again).remove(0);
    assert_eq!((v["user_cues"].as_u64(), v["user_cues_previous"].clone()), (Some(3), json!([])));
    let cues = again.deck_tracks[1].clone().unwrap().cues;
    assert_eq!(cues[..6], [Some(12.0 * sr), computed[1], None, computed[3], computed[4], Some(5.0 * sr)]);
    // A store that isn't JSON is moved aside, not lost, and a new one written.
    std::fs::write(&store, "not json").unwrap();
    run(&mut again, "deck.hotcue", json!({"deck": "b", "n": 8, "action": "set"}));
    report(&mut again, 1, &[(7, Some(sr))]);
    assert_eq!(only_entry(&store)["cues"], json!({"8": 1.0}));
    assert!(std::fs::read_dir(store.parent().unwrap()).unwrap().flatten().any(|f| f.file_name().to_string_lossy().contains("corrupt")));
}

/// A tagged MP3: Mixed In Key retags files, changing their size and time but not their audio.
fn tagged_mp3(path: &Path, camelot: &str) {
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("../audio-io/tests/fixtures/mp3/cbr128_44k_stereo.mp3");
    let fill = soundcraft_audio_io::mp3tags::TagFill { camelot: Some(camelot), bpm: Some(124.0), prep_note: "" };
    let (bytes, _) = soundcraft_audio_io::mp3tags::fill(&std::fs::read(fixture).unwrap(), &fill).unwrap();
    std::fs::write(path, bytes).unwrap();
}

#[test]
fn hot_cues_survive_a_retag_and_a_rename_and_audio_changes_never_lose_them() {
    let dir = Scratch::new("retag");
    let mp3 = dir.0.join("tune.mp3");
    tagged_mp3(&mp3, "8A");
    let store = dir.0.join("cue-store.json");
    let sr = f64::from(RATE);
    let load = |e: &mut Engine, path: &Path| {
        run(e, "deck.load", json!({"path": path, "deck": "a"}));
        wait(e).remove(0)
    };
    let mut e = engine();
    e.set_hotcue_store(store.clone());
    load(&mut e, &mp3);
    run(&mut e, "deck.hotcue", json!({"deck": "a", "n": 1, "action": "set"}));
    report(&mut e, 0, &[(0, Some(0.25 * sr))]);
    let first = only_entry(&store);
    // Retagged: another size and time, the same audio. The cues come back and follow the stamp.
    std::thread::sleep(std::time::Duration::from_millis(1100));
    tagged_mp3(&mp3, "11B");
    let v = load(&mut e, &mp3);
    assert_eq!(v["user_cues"], 1, "{v}");
    assert_eq!(e.deck_tracks[0].clone().unwrap().cues[0], Some(0.25 * sr));
    let after = only_entry(&store);
    assert_ne!(after["size"], first["size"], "the entry was brought up to date");
    assert_eq!(after["fp"], first["fp"]);
    // A later edit keeps the earlier cues.
    run(&mut e, "deck.hotcue", json!({"deck": "a", "n": 2, "action": "set"}));
    report(&mut e, 0, &[(0, Some(0.25 * sr)), (1, Some(0.5 * sr))]);
    assert_eq!(only_entry(&store)["cues"], json!({"1": 0.25, "2": 0.5}));
    // Renamed: the cues follow the audio.
    let renamed = dir.0.join("tune (renamed).mp3");
    std::fs::rename(&mp3, &renamed).unwrap();
    assert_eq!(load(&mut e, &renamed)["user_cues"], 2);
    let moved = only_entry(&store);
    assert_eq!(moved["path"], json!(renamed), "relinked to the new path");
    // Other audio at that path: its cues aren't applied but kept, and offered as previous.
    std::fs::remove_file(&renamed).unwrap();
    let other = wav(&dir.0, "replacement.wav", 2.0);
    std::fs::copy(&other, &renamed).unwrap();
    let v = load(&mut e, &renamed);
    assert_eq!(v["user_cues"], 0, "{v}");
    assert_eq!(v["user_cues_previous"][0]["cues"], json!({"1": 0.25, "2": 0.5}), "{v}");
    run(&mut e, "deck.hotcue", json!({"deck": "a", "n": 1, "action": "set"}));
    report(&mut e, 0, &[(0, Some(1.0 * sr))]);
    let now = only_entry(&store);
    assert_eq!(now["cues"], json!({"1": 1.0}));
    assert_eq!(now["previous"][0]["cues"], json!({"1": 0.25, "2": 0.5}), "never deleted: {now}");
    assert!(now["previous"][0]["until"].is_u64());
}

/// A WAV of `secs` of tone at `RATE`, with `change` applied to each (frame, sample) first.
fn wav_with(dir: &Path, name: &str, secs: f64, change: impl Fn(usize, f32) -> f32) -> PathBuf {
    let frames = (secs * f64::from(RATE)) as usize;
    let channels = (0..2).map(|_| (0..frames).map(|k| change(k, (0.2 * (k as f64 * 0.05).sin()) as f32)).collect()).collect();
    let buf = AudioBuffer { sample_rate: RATE, channels };
    let mut bytes = wav_float_header(2, RATE, frames as u64).unwrap();
    bytes.extend(buf.interleaved().iter().flat_map(|x| x.to_le_bytes()));
    let path = dir.join(name);
    std::fs::write(&path, bytes).unwrap();
    path
}

fn set_cue(e: &mut Engine, path: &Path, deck: &str, secs: f64) -> Value {
    run(e, "deck.load", json!({"path": path, "deck": deck}));
    let v = wait(e).remove(0);
    let i = if deck == "a" { 0 } else { 1 };
    run(e, "deck.hotcue", json!({"deck": deck, "n": 1, "action": "set"}));
    report(e, i, &[(0, Some(secs * f64::from(RATE)))]);
    v
}

#[test]
fn a_clean_and_a_dirty_edit_and_two_copies_each_keep_their_own_cues() {
    let dir = Scratch::new("editions");
    let store = dir.0.join("cue-store.json");
    // The same length and first 30 s; the dirty edit's word at 40 s isn't muted.
    let clean = wav_with(&dir.0, "clean.wav", 45.0, |k, x| if (40 * RATE as usize..41 * RATE as usize).contains(&k) { 0.0 } else { x });
    let dirty = wav_with(&dir.0, "dirty.wav", 45.0, |_, x| x);
    let mut e = engine();
    e.set_hotcue_store(store.clone());
    set_cue(&mut e, &clean, "a", 2.0);
    let v = set_cue(&mut e, &dirty, "b", 3.0);
    assert_eq!(v["user_cues"], 0, "the dirty edit isn't the clean one: {v}");
    assert_eq!(kept(&store)["tracks"].as_object().unwrap().len(), 2);
    // A copy in another folder (the first still there): it starts with the first's cues, as an
    // entry of its own, and each keeps its own from then on.
    std::fs::create_dir_all(dir.0.join("usb")).unwrap();
    let copy = dir.0.join("usb").join("clean.wav");
    std::fs::copy(&clean, &copy).unwrap();
    let v = set_cue(&mut e, &copy, "a", 4.0);
    assert_eq!(v["user_cues"], 1, "{v}");
    let tracks = kept(&store)["tracks"].as_object().unwrap().clone();
    assert_eq!(tracks.len(), 3, "{tracks:?}");
    let cue_of = |p: &Path| tracks.values().find(|t| t["path"] == json!(p)).unwrap()["cues"]["1"].clone();
    assert_eq!((cue_of(&clean), cue_of(&copy), cue_of(&dirty)), (json!(2.0), json!(4.0), json!(3.0)));
}

#[test]
fn another_decoders_last_bits_keep_the_cues() {
    let dir = Scratch::new("decoder");
    let store = dir.0.join("cue-store.json");
    let path = wav_with(&dir.0, "track.wav", 8.0, |_, x| x);
    let mut e = engine();
    e.set_hotcue_store(store.clone());
    set_cue(&mut e, &path, "a", 1.5);
    let before = only_entry(&store);
    // The same audio decoded a hair differently: 1 LSB of 16 bits of noise.
    let lsb = 1.0 / 32768.0;
    wav_with(&dir.0, "track.wav", 8.0, |k, x| x + if k % 3 == 0 { lsb } else { -lsb });
    run(&mut e, "deck.load", json!({"path": path, "deck": "b"}));
    let v = wait(&mut e).remove(0);
    assert_eq!((v["user_cues"].as_u64(), v["user_cues_previous"].clone()), (Some(1), json!([])), "{v}");
    let after = only_entry(&store);
    assert_ne!(after["fp"], before["fp"], "the hash was brought up to date");
    assert_eq!((after["cues"].clone(), after.get("previous")), (json!({"1": 1.5}), None), "nothing demoted");
}

#[test]
fn the_headphone_cue_button_toggles_from_what_the_deck_reports_or_takes_a_state() {
    let mut e = engine();
    // No track needed: it is a mixer button.
    run(&mut e, "deck.headphone_cue", json!({"deck": "b"}));
    assert_eq!(deck_cmds(&mut e), vec![DeckCmd::HeadphoneCue { deck: DeckId::B, on: true }]);
    e.deck_status.decks[1].headphone_cue = true;
    run(&mut e, "deck.headphone_cue", json!({"deck": "b"}));
    run(&mut e, "deck.headphone_cue", json!({"deck": "a", "on": true}));
    assert_eq!(deck_cmds(&mut e), vec![DeckCmd::HeadphoneCue { deck: DeckId::B, on: false }, DeckCmd::HeadphoneCue { deck: DeckId::A, on: true }]);
    assert_eq!(run(&mut e, "decks.state", json!({}))["decks"][1]["channel"]["headphone_cue"], true);
    assert!(err(&mut e, "deck.headphone_cue", json!({"deck": "a", "on": 1})).contains("`on`"));
}

#[test]
fn headphone_commands_queue_the_mix_level_and_master_cue_and_decks_state_reports_them() {
    let mut e = engine();
    run(&mut e, "deck.headphone_mix", json!({"value": 0.25}));
    run(&mut e, "deck.headphone_level", json!({"db": -12}));
    run(&mut e, "deck.master_cue", json!({}));
    run(&mut e, "deck.master_cue", json!({"on": false}));
    run(&mut e, "deck.headphone_cue", json!({"deck": "b"}));
    assert_eq!(
        deck_cmds(&mut e),
        [
            DeckCmd::HeadphoneMix { value: 0.25 },
            DeckCmd::HeadphoneLevel { db: -12.0 },
            DeckCmd::MasterCue { on: true },
            DeckCmd::MasterCue { on: false },
            DeckCmd::HeadphoneCue { deck: DeckId::B, on: true },
        ]
    );
    for (cmd, p, why) in [
        ("deck.headphone_mix", json!({"value": 1.5}), "`value`"),
        ("deck.headphone_mix", json!({}), "`value`"),
        ("deck.headphone_level", json!({"db": 3}), "`db`"),
        ("deck.master_cue", json!({"on": "yes"}), "`on`"),
    ] {
        assert!(err(&mut e, cmd, p.clone()).contains(why), "{cmd} {p}");
    }
    assert!(deck_cmds(&mut e).is_empty(), "refusals queue nothing");
    assert!(err(&mut Engine::default(), "deck.headphone_mix", json!({"value": 0.5})).contains("audio engine"));
    // What the audio engine reported, and where the host plays the headphones.
    let mut st = e.deck_status;
    st.headphone_mix = 0.25;
    st.headphone_db = -12.0;
    st.master_cue = true;
    st.cue_level = [0.5, 0.25];
    e.set_deck_status(st);
    let h = &run(&mut e, "decks.state", json!({}))["headphones"];
    assert_eq!(h, &json!({"mix": 0.25, "level_db": -12.0, "master_cue": true, "level": [0.5, 0.25], "output": null}));
    // Toggling master cue goes from what was reported.
    run(&mut e, "deck.master_cue", json!({}));
    assert_eq!(deck_cmds(&mut e), [DeckCmd::MasterCue { on: false }]);
    e.headphone_output = Some("outputs 3-4".into());
    assert_eq!(run(&mut e, "decks.state", json!({}))["headphones"]["output"], "outputs 3-4");
}

#[test]
fn beat_fx_commands_queue_their_controls_and_refuse_bad_values() {
    use soundcraft_mix::{FxChannel, FxCmd, FxKind};
    let mut e = engine();
    run(&mut e, "deck.fx_select", json!({"effect": "spiral"}));
    run(&mut e, "deck.fx_select", json!({"step": "prev"}));
    run(&mut e, "deck.fx_beat", json!({"beats": "3/4"}));
    run(&mut e, "deck.fx_beat", json!({"beats": 16}));
    run(&mut e, "deck.fx_beat", json!({"step": "next"}));
    run(&mut e, "deck.fx_channel", json!({"channel": "master"}));
    run(&mut e, "deck.fx_channel", json!({"step": "next"}));
    run(&mut e, "deck.fx_depth", json!({"value": 0.8}));
    run(&mut e, "deck.fx_on", json!({}));
    run(&mut e, "deck.fx_on", json!({"on": false}));
    assert_eq!(
        deck_cmds(&mut e),
        vec![
            DeckCmd::Fx(FxCmd::Select(FxKind::Spiral)),
            DeckCmd::Fx(FxCmd::Step(-1)),
            DeckCmd::Fx(FxCmd::Beats(0.75)),
            DeckCmd::Fx(FxCmd::Beats(16.0)),
            DeckCmd::Fx(FxCmd::BeatStep(1)),
            DeckCmd::Fx(FxCmd::Channel(FxChannel::Master)),
            DeckCmd::Fx(FxCmd::ChannelStep),
            DeckCmd::Fx(FxCmd::Depth(0.8)),
            DeckCmd::Fx(FxCmd::Toggle),
            DeckCmd::Fx(FxCmd::On(false)),
        ]
    );
    for (cmd, p, why) in [
        ("deck.fx_select", json!({"effect": "wah"}), "`effect` must be one of echo"),
        ("deck.fx_select", json!({}), "give one of"),
        ("deck.fx_select", json!({"effect": "echo", "step": 1}), "give one of"),
        ("deck.fx_beat", json!({"beats": 3}), "`beats` must be"),
        ("deck.fx_beat", json!({"beats": "1/0"}), "`beats` must be"),
        ("deck.fx_beat", json!({"step": 0}), "`step` must be"),
        ("deck.fx_channel", json!({"channel": "c"}), "`channel` must be"),
        ("deck.fx_depth", json!({"value": 1.5}), "`value` must be"),
        ("deck.fx_on", json!({"on": "yes"}), "`on` must be"),
    ] {
        let m = err(&mut e, cmd, p.clone());
        assert!(m.contains(why), "{cmd} {p}: {m}");
    }
    assert!(deck_cmds(&mut e).is_empty());
    // decks.state reports the unit as the audio engine published it.
    e.deck_status.fx =
        soundcraft_mix::FxState { effect: FxKind::Roll, beats: 0.5, channel: FxChannel::B, depth: 0.7, on: true, bpm: 128.0, ringing: false };
    let st = run(&mut e, "decks.state", json!({}));
    let fx = &st["fx"];
    assert_eq!(
        (fx["effect"].as_str(), fx["beat_label"].as_str(), fx["channel"].as_str(), fx["on"].as_bool()),
        (Some("roll"), Some("1/2"), Some("b"), Some(true))
    );
    assert_eq!((fx["bpm"].as_f64(), fx["tail"].as_bool()), (Some(128.0), Some(false)));
    // Without the app's audio engine they are refused.
    let mut off = Engine::default();
    assert!(off.execute("deck.fx_on", &json!({})).is_err());
}

/// A four-to-the-floor track: kicks (a falling sine sweep) on every beat at `bpm` from `start`
/// seconds, `bars` bars, a hat on each off-beat.
fn kick_track(dir: &Path, name: &str, bpm: f64, start: f64, bars: usize) -> PathBuf {
    let rate = f64::from(RATE);
    let beat = 60.0 / bpm;
    let frames = ((start + bars as f64 * 4.0 * beat + 1.0) * rate) as usize;
    let mut y = vec![0.0f32; frames];
    let mut seed = 3u64;
    for b in 0..bars * 4 {
        let at = ((start + b as f64 * beat) * rate) as usize;
        let mut ph = 0.0f64;
        for i in 0..(0.25 * rate) as usize {
            let t = i as f64 / rate;
            ph += std::f64::consts::TAU * (50.0 + 100.0 * (-t * 30.0).exp()) / rate;
            if let Some(v) = y.get_mut(at + i) {
                *v += (ph.sin() * (-t * 12.0).exp() * (t * 2000.0).min(1.0) * 0.6) as f32;
            }
        }
        let off = at + (beat / 2.0 * rate) as usize;
        for i in 0..(0.04 * rate) as usize {
            seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
            if let Some(v) = y.get_mut(off + i) {
                *v += (((seed >> 33) as f64 / (1u64 << 31) as f64 - 0.5) * (-(i as f64) / (0.01 * rate)).exp() * 0.15) as f32;
            }
        }
    }
    let buf = AudioBuffer { sample_rate: RATE, channels: vec![y.clone(), y] };
    let mut bytes = wav_float_header(2, RATE, frames as u64).unwrap();
    bytes.extend(buf.interleaved().iter().flat_map(|x| x.to_le_bytes()));
    let path = dir.join(name);
    std::fs::write(&path, bytes).unwrap();
    path
}

#[test]
fn a_track_mixforge_has_no_grid_of_gets_djforges_own_kept_for_the_next_load() {
    let dir = Scratch::new("own-grid");
    let path = kick_track(&dir.0, "kicks.wav", 132.0, 0.75, 40);
    let mut e = engine();
    // Without a grid cache (no app): no grid of djforge's own.
    run(&mut e, "deck.load", json!({"path": path}));
    assert_eq!(wait(&mut e)[0]["grid"], Value::Null);
    let cache = dir.0.join("grids");
    e.set_grid_cache(cache.clone(), false);
    run(&mut e, "deck.load", json!({"path": path, "deck": "b"}));
    let v = &wait(&mut e)[0];
    assert_eq!((v["grid"].as_str(), v["analysis_error"].as_str()), (Some("djforge"), None), "mixforge isn't set up: nothing to say {v}");
    assert!((v["bpm"].as_f64().unwrap() - 132.0).abs() < 0.02, "{v}");
    let t = e.deck_tracks[1].clone().unwrap();
    let g = t.grid.as_ref().unwrap();
    let beat = 60.0 / 132.0 * f64::from(RATE);
    let off = (g.first() - 0.75 * f64::from(RATE)) / beat;
    assert!((off - off.round()).abs() * beat < 0.01 * f64::from(RATE), "on the kicks: {} beats from the first", off);
    assert_eq!(v["energy_source"], "djforge", "djforge's energy level: {v}");
    assert!((1.0..=10.0).contains(&v["energy"].as_f64().unwrap()));
    // The library lists it with djforge's tempo and energy: analysed, though not by mixforge.
    let l = run(&mut e, "library.list", json!({"source": "folder", "folder": dir.0.to_string_lossy()}));
    let r = &l["rows"][0];
    assert_eq!((r["analysed"].as_bool(), r["stale"].as_bool(), r["outdated"].as_bool()), (Some(true), Some(false), Some(false)), "{r}");
    assert!((r["bpm"].as_f64().unwrap() - 132.0).abs() < 0.02, "{r}");
    assert_eq!(r["energy_source"], "djforge");
    // Kept: the next load takes it (an analysis that fails would show otherwise).
    assert_eq!(std::fs::read_dir(&cache).unwrap().count(), 1);
    run(&mut e, "deck.load", json!({"path": path, "deck": "a"}));
    assert_eq!(wait(&mut e)[0]["grid"], "djforge");
    // mixforge failing on it is said, though djforge's grid is used.
    e.set_analyse(Arc::new(|_: &str, _: &dyn Fn() -> bool| Err("mixforge fell over".to_string())));
    run(&mut e, "deck.load", json!({"path": path, "deck": "a"}));
    let v = &wait(&mut e)[0];
    assert_eq!((v["grid"].as_str(), v["analysis_error"].as_str()), (Some("djforge"), Some("mixforge fell over")));
}
