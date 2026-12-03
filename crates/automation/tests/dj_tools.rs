//! The DJ tools through MCP, as an agent uses them: search the library (a fixture Music folder
//! and analysis cache in a temporary folder, never the real ones), suggest and plan on djforge's
//! analysis, health, jobs that outlast the wait, and the tool list naming them all.
#![allow(clippy::unwrap_used)]

use serde_json::{Value, json};
use soundcraft_automation::{Headless, mcp::Server};
use soundcraft_engine::Engine;
use soundcraft_engine::cmd::grids::keep_made_up;
use std::path::{Path, PathBuf};

struct Scratch(PathBuf);

impl Scratch {
    fn new(name: &str) -> Scratch {
        let dir = std::env::temp_dir().join(format!("djforge-mcp-dj-{name}-{}", std::process::id()));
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

fn rpc(s: &mut Server<Headless>, method: &str, params: Value) -> Value {
    s.handle(&json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params})).unwrap()
}

/// A tool's answer: (is_error, its JSON or text).
fn call(s: &mut Server<Headless>, name: &str, args: Value) -> (bool, Value) {
    let r = rpc(s, "tools/call", json!({"name": name, "arguments": args}));
    let res = &r["result"];
    let text = res["content"][0]["text"].as_str().unwrap_or_default();
    (res["isError"] == true, serde_json::from_str(text).unwrap_or(Value::String(text.to_string())))
}

fn tool(s: &mut Server<Headless>, name: &str, args: Value) -> Value {
    let (err, v) = call(s, name, args.clone());
    assert!(!err, "{name} {args}: {v}");
    v
}

/// A Music folder in `dir` with a file per (title, bpm, camelot), each analysed in the cache
/// `dir/grids` (made up: the files are stand-ins, never decoded): (Music, cache, paths).
fn library(dir: &Path, tracks: &[(&str, f64, &str)]) -> (PathBuf, PathBuf, Vec<String>) {
    let (music, cache) = (dir.join("Music"), dir.join("grids"));
    std::fs::create_dir_all(&music).unwrap();
    let mut paths = Vec::new();
    for (title, bpm, key) in tracks {
        let path = music.join(format!("{title}.wav"));
        std::fs::write(&path, b"stand-in").unwrap();
        let path = path.to_string_lossy().into_owned();
        assert!(keep_made_up(&cache, &path, *bpm, 0.0, 300.0, Some(key), Some(6), &[(0, "intro"), (32, "drop"), (128, "outro")]));
        paths.push(path);
    }
    (music, cache, paths)
}

/// A 16-bit mono WAV of `secs` seconds of a click every half second: long enough that its
/// analysis outlasts a short wait.
fn clicks(path: &Path, secs: u32) {
    let rate = 44_100u32;
    let n = rate * secs;
    let mut b = Vec::with_capacity(44 + 2 * n as usize);
    b.extend(b"RIFF");
    b.extend((36 + 2 * n).to_le_bytes());
    b.extend(b"WAVEfmt ");
    b.extend(16u32.to_le_bytes());
    b.extend(1u16.to_le_bytes());
    b.extend(1u16.to_le_bytes());
    b.extend(rate.to_le_bytes());
    b.extend((2 * rate).to_le_bytes());
    b.extend(2u16.to_le_bytes());
    b.extend(16u16.to_le_bytes());
    b.extend(b"data");
    b.extend((2 * n).to_le_bytes());
    for i in 0..n {
        let x: i16 = if i % (rate / 2) < 200 { 12_000 } else { 0 };
        b.extend(x.to_le_bytes());
    }
    std::fs::write(path, b).unwrap();
}

#[test]
fn an_agent_searches_suggests_plans_and_checks_the_library_through_mcp() {
    let dir = Scratch::new("flow");
    let (music, cache, paths) = library(&dir.0, &[("Rise", 138.0, "8A"), ("Glow", 140.0, "9A"), ("Fall", 128.0, "3B")]);
    let mut e = Engine::default();
    e.set_library_folders(Some(music), None);
    e.set_grid_cache(cache, false);
    let mut s = Server::new(Headless::new(e));
    let tools: Vec<String> =
        rpc(&mut s, "tools/list", json!({}))["result"]["tools"].as_array().unwrap().iter().map(|t| t["name"].as_str().unwrap().to_string()).collect();
    for t in [
        "library_search",
        "suggest_tracks",
        "plan_set",
        "import_set",
        "set_overview",
        "prep_tracks",
        "export_set",
        "library_health",
        "analyze_tracks",
        "job_status",
        "cancel_job",
        "build_crate",
        "save_crate",
        "list_crates",
    ] {
        assert!(tools.iter().any(|n| n == t), "no {t} tool");
    }
    // Search: waits out the library's first read; filters by tempo and key.
    let v = tool(&mut s, "library_search", json!({"bpm_min": 135, "keys": ["8A", "9A"]}));
    let titles: Vec<&str> = v["rows"].as_array().unwrap().iter().map(|r| r["title"].as_str().unwrap()).collect();
    assert_eq!(titles, ["Glow", "Rise"]);
    // Suggest and plan: jobs, waited for.
    // Glow (9A, +1 up) follows Rise; Fall (3B) is a curveball.
    let v = tool(&mut s, "suggest_tracks", json!({"from": paths[0], "direction": "up"}));
    assert_eq!((v[0]["title"].as_str(), v[0]["relation"].as_str()), (Some("Glow"), Some("+1 up")), "{v}");
    assert_eq!(v[1]["title"], "Fall", "{v}");
    let out = dir.0.join("set.plan.json").to_string_lossy().into_owned();
    let v = tool(&mut s, "plan_set", json!({"tracks": [paths[0], paths[1]], "out": out, "order": "harmonic"}));
    assert_eq!((v["plan"].as_str(), v["tracks"].as_array().map(Vec::len)), (Some(out.as_str()), Some(2)), "{v}");
    assert!(Path::new(&out).exists());
    // Health: read only, waited for.
    let v = tool(&mut s, "library_health", json!({}));
    assert_eq!(v["counts"]["tracks"], 3);
    // A job that outlasts the wait comes back running; job_status waits again; cancel_job stops it.
    let long = dir.0.join("long.wav");
    clicks(&long, 240);
    let v = tool(&mut s, "analyze_tracks", json!({"paths": [long], "wait_seconds": 0.2}));
    let job = v["job"].as_u64().unwrap_or_else(|| panic!("{v}"));
    assert_eq!(v["state"], "running");
    assert_eq!(tool(&mut s, "job_status", json!({"job": job, "wait_seconds": 0.1}))["state"], "running");
    tool(&mut s, "cancel_job", json!({"job": job}));
    let (err, v) = call(&mut s, "job_status", json!({"job": job, "wait_seconds": 30}));
    assert!(err && v.as_str().unwrap().contains("cancelled"), "{v}");
    // Crates: one built around Rise (Glow mixes with it; Fall, 128 bpm 3B, doesn't), one the agent
    // picked, then Rise's listed through library_search.
    let v = tool(&mut s, "build_crate", json!({"seed": paths[0], "minutes": 60}));
    let titles: Vec<&str> = v["tracks"].as_array().unwrap().iter().map(|r| r["title"].as_str().unwrap()).collect();
    assert_eq!((v["name"].as_str(), titles), (Some("Around Rise"), vec!["Rise", "Glow"]));
    tool(&mut s, "save_crate", json!({"name": "Peak", "tracks": [{"path": paths[1], "why": "9A, the peak"}], "note": "for 1am"}));
    let (err, v) = call(&mut s, "save_crate", json!({"name": "peak", "tracks": [paths[0]]}));
    assert!(err && v.as_str().unwrap().contains("exists"), "{v}");
    let l = tool(&mut s, "list_crates", json!({}));
    assert_eq!(l["crates"][1]["made"], "agent", "{l}");
    let v = tool(&mut s, "library_search", json!({"crate": "Peak"}));
    assert_eq!((v["rows"][0]["title"].as_str(), v["rows"][0]["why"].as_str()), (Some("Glow"), Some("9A, the peak")));
    // A refused command is an error the agent can read.
    let (err, v) = call(&mut s, "suggest_tracks", json!({"from": paths[0], "direction": "sideways"}));
    assert!(err && v.as_str().unwrap().contains("direction"), "{v}");
}
