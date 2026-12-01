//! The decks' sampler commands: `sampler.load` reads files on its own thread and guesses a
//! sample's mode and loop length; the pads queue the audio engine's commands; the slots are
//! kept in the bank file and restored. Files live in a temporary folder removed on drop.

use serde_json::{Value, json};
use soundcraft_audio_io::{AudioBuffer, wav_float_header};
use soundcraft_engine::{DeckRequest, Engine, TransportRequest};
use soundcraft_mix::{DeckCmd, SampleMode, SamplerCmd};
use std::path::{Path, PathBuf};

const RATE: u32 = 48_000;

struct Scratch(PathBuf);

impl Scratch {
    fn new(name: &str) -> Scratch {
        let dir = std::env::temp_dir().join(format!("djforge-sampler-{name}-{}", std::process::id()));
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

fn engine(bank: &Path) -> Engine {
    let mut e = Engine::default();
    e.live_audio = true;
    e.set_sampler_bank(bank.to_path_buf());
    e
}

fn run(e: &mut Engine, cmd: &str, p: Value) -> Value {
    e.execute(cmd, &p).unwrap_or_else(|err| panic!("{cmd} {p}: {err}"))
}

fn err(e: &mut Engine, cmd: &str, p: Value) -> String {
    e.execute(cmd, &p).err().unwrap_or_else(|| panic!("{cmd} {p} should be refused")).to_string()
}

fn wait(e: &mut Engine) -> Vec<Value> {
    let mut out = Vec::new();
    for _ in 0..2000 {
        out.extend(e.poll_sampler_loads().into_iter().map(|r| r.unwrap_or_else(|err| json!({"error": err.to_string()}))));
        if !e.sampler_loading() {
            return out;
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    panic!("the sample load never finished");
}

fn sampler_cmds(e: &mut Engine) -> Vec<SamplerCmd> {
    std::mem::take(&mut e.transport_requests)
        .into_iter()
        .filter_map(|r| match r {
            TransportRequest::Deck(DeckRequest(DeckCmd::Sampler(c))) => Some(c),
            _ => None,
        })
        .collect()
}

#[test]
fn a_sample_loads_onto_a_pad_guesses_its_mode_and_is_kept_and_restored() {
    let dir = Scratch::new("keep");
    let bank = dir.0.join("settings").join("sampler.json");
    let horn = wav(&dir.0, "Air horn.wav", 1.5);
    let groove = wav(&dir.0, "Drum loop.wav", 7.68);
    let mut e = engine(&bank);
    assert_eq!(run(&mut e, "sampler.load", json!({"slot": 1, "path": horn}))["loading"], true);
    run(&mut e, "sampler.load", json!({"slot": 9, "path": groove, "gain_db": -3}));
    let got = wait(&mut e);
    assert_eq!(got.len(), 2, "{got:?}");
    let by_slot = |n: u64| got.iter().find(|v| v["slot"] == n).cloned().unwrap();
    assert_eq!(by_slot(1)["mode"], "oneshot");
    let g = by_slot(9);
    assert_eq!((g["mode"].as_str(), g["beats"].as_f64()), (Some("loop"), Some(16.0)), "4 bars at 125: {g}");
    assert_eq!(e.sampler.loads.len(), 2, "both handed on for the audio engine");
    let cmds = sampler_cmds(&mut e);
    assert!(cmds.contains(&SamplerCmd::Mode { slot: 8, mode: SampleMode::Loop, beats: 16.0 }));
    assert!(cmds.contains(&SamplerCmd::Gain { slot: 8, db: -3.0 }));
    // Changes are kept.
    run(&mut e, "sampler.mode", json!({"slot": 1, "mode": "loop", "beats": 2}));
    run(&mut e, "sampler.volume", json!({"db": -10}));
    let kept: Value = serde_json::from_str(&std::fs::read_to_string(&bank).unwrap()).unwrap();
    assert_eq!(kept["slots"]["1"]["mode"], "loop");
    assert_eq!(kept["slots"]["9"]["gain_db"], -3.0);
    assert_eq!(kept["volume_db"], -10.0);
    // A new run brings them back.
    let mut e2 = engine(&bank);
    assert_eq!(e2.restore_sampler(), 2);
    wait(&mut e2);
    let st = run(&mut e2, "sampler.state", json!({}));
    assert_eq!(st["slots"][0]["mode"], "loop");
    assert_eq!(st["slots"][0]["beats"], 2.0);
    assert_eq!(st["slots"][8]["title"], "Drum loop");
    assert_eq!(st["volume_db"], -10.0);
    assert!(sampler_cmds(&mut e2).contains(&SamplerCmd::Volume(-10.0)));
}

#[test]
fn pads_queue_the_audio_engines_commands_and_refuse_what_cant_be_done() {
    let dir = Scratch::new("pads");
    let bank = dir.0.join("sampler.json");
    let mut e = engine(&bank);
    assert!(err(&mut e, "sampler.play", json!({"slot": 3})).contains("empty"));
    assert!(err(&mut e, "sampler.play", json!({"slot": 17})).contains("1..=16"));
    assert!(err(&mut e, "sampler.load", json!({"slot": 2})).contains("path"));
    assert!(err(&mut e, "sampler.volume", json!({"db": 3})).contains("db"));
    let p = wav(&dir.0, "Vocal.wav", 0.5);
    run(&mut e, "sampler.load", json!({"slot": 3, "path": p, "mode": "oneshot"}));
    wait(&mut e);
    sampler_cmds(&mut e);
    run(&mut e, "sampler.play", json!({"slot": 3}));
    run(&mut e, "sampler.stop", json!({"slot": 3}));
    run(&mut e, "sampler.stop", json!({}));
    assert_eq!(sampler_cmds(&mut e), [SamplerCmd::Play(2), SamplerCmd::Stop(2), SamplerCmd::StopAll]);
    run(&mut e, "sampler.clear", json!({"slot": 3}));
    assert!(matches!(e.sampler.loads.last(), Some((2, None))), "cleared on the audio engine too");
    assert!(err(&mut e, "sampler.play", json!({"slot": 3})).contains("empty"));
    // A missing file is reported.
    run(&mut e, "sampler.load", json!({"slot": 4, "path": dir.0.join("nope.wav").to_string_lossy()}));
    let got = wait(&mut e);
    assert!(got[0].get("error").is_some(), "{got:?}");
    // Without the app's audio engine nothing plays.
    let mut headless = Engine::default();
    assert!(err(&mut headless, "sampler.play", json!({"slot": 1})).contains("audio engine"));
}
