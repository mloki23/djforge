//! The library the decks load from: the audio files in the browser's folders (always built here,
//! in a temporary folder), each with djforge's analysis (a grid cache built here too) and Mixed
//! In Key's key and energy (a fixture database). Listing, sorting, searching, paging, the
//! compatible filter, reading only, and `deck.load` taking its grid and mix points from the
//! analysis.

use serde_json::{Value, json};
use soundcraft_audio_io::{AudioBuffer, wav_float_header};
use soundcraft_engine::Engine;
use soundcraft_engine::cmd::grids::keep_made_up;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

const RATE: u32 = 48_000;

struct Scratch(PathBuf);

impl Scratch {
    fn new(name: &str) -> Scratch {
        let dir = std::env::temp_dir().join(format!("djforge-library-{name}-{}", std::process::id()));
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

/// A quiet sine WAV of `secs` seconds at `rate`.
fn wav_at(dir: &Path, name: &str, secs: f64, rate: u32) -> String {
    let frames = (secs * f64::from(rate)) as usize;
    let channels = (0..2).map(|_| (0..frames).map(|k| (0.2 * (k as f64 * 0.05).sin()) as f32).collect()).collect();
    let buf = AudioBuffer { sample_rate: rate, channels };
    let mut bytes = wav_float_header(2, rate, frames as u64).unwrap();
    bytes.extend(buf.interleaved().iter().flat_map(|x| x.to_le_bytes()));
    std::fs::create_dir_all(dir).unwrap();
    let path = dir.join(name);
    std::fs::write(&path, bytes).unwrap();
    path.to_string_lossy().into_owned()
}

fn wav(dir: &Path, name: &str, secs: f64) -> String {
    wav_at(dir, name, secs, RATE)
}

/// A file's size and modification time.
fn stamp(path: &str) -> (u64, std::time::SystemTime) {
    let m = std::fs::metadata(path).unwrap();
    (m.len(), m.modified().unwrap())
}

/// Keeps djforge's analysis of `path` in the grid cache `cache`: `bpm` from 0.5 s, its key and
/// energy level.
fn analysed(cache: &Path, path: &str, bpm: f64, key: &str, energy: Option<u8>, secs: f64) {
    assert!(keep_made_up(cache, path, bpm, 0.5, secs, Some(key), energy, &[]));
}

fn engine() -> Engine {
    let mut e = Engine::default();
    e.live_audio = true;
    e
}

fn run(e: &mut Engine, cmd: &str, p: Value) -> Value {
    e.execute(cmd, &p).unwrap_or_else(|err| panic!("{cmd} {p}: {err}"))
}

/// Runs a library query, waiting out the library being put together (off the UI thread: a query
/// meanwhile gives the last rows and `loading`).
fn ask(e: &mut Engine, cmd: &str, p: Value) -> Value {
    for _ in 0..4000 {
        let v = run(e, cmd, p.clone());
        if v["loading"] != true {
            return v;
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
        e.poll_library();
    }
    panic!("the library never finished loading");
}

fn err(e: &mut Engine, cmd: &str, p: Value) -> String {
    e.execute(cmd, &p).err().unwrap_or_else(|| panic!("{cmd} {p} should be refused")).to_string()
}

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

fn titles(v: &Value) -> Vec<String> {
    v["rows"].as_array().unwrap().iter().map(|r| r["title"].as_str().unwrap().to_string()).collect()
}

/// A Music folder of five analysed tracks (titled by their file names) in `dir`, with djforge's
/// grid cache beside it: (Music, cache, paths).
fn library(dir: &Path) -> (PathBuf, PathBuf, Vec<String>) {
    let music = dir.join("Music");
    let cache = dir.join("grids");
    let specs = [
        ("Ocean Drive", 138.0, "8A", 7, 2.0),
        ("Silent Hour", 140.0, "9A", 5, 3.0),
        ("Amber Sky", 70.0, "12A", 3, 1.0),
        ("Night Ocean", 132.0, "1A", 6, 4.0),
        ("Zenith", 150.0, "12B", 9, 2.5),
    ];
    let mut paths = Vec::new();
    for (title, bpm, key, energy, secs) in specs {
        let path = wav(&music, &format!("{title}.wav"), secs);
        analysed(&cache, &path, bpm, key, Some(energy), secs);
        paths.push(path);
    }
    (music, cache, paths)
}

/// An engine whose library is the Music folder `music`, with djforge's analyses in `cache`.
fn with_library(music: &Path, cache: &Path) -> Engine {
    let mut e = engine();
    e.set_library_folders(Some(music.to_path_buf()), None);
    e.set_grid_cache(cache.to_path_buf(), false);
    e
}

#[test]
fn the_library_lists_sorts_searches_and_pages() {
    let dir = Scratch::new("list");
    let (music, cache, _) = library(&dir.0);
    let mut e = engine();
    assert!(err(&mut e, "library.list", json!({})).contains("isn't set up"), "no library until the app sets one");
    let mut e = with_library(&music, &cache);
    let v = ask(&mut e, "library.list", json!({}));
    assert_eq!((v["source"].as_str(), v["total"].as_u64()), (Some("library"), Some(5)));
    assert_eq!(titles(&v), ["Amber Sky", "Night Ocean", "Ocean Drive", "Silent Hour", "Zenith"], "by title");
    let amber = &v["rows"][0];
    assert_eq!((amber["key"].as_str(), amber["key_source"].as_str(), amber["analysed"].as_bool()), (Some("12A"), Some("djforge"), Some(true)));
    assert_eq!((amber["missing"].as_bool(), amber["length_s"].as_f64(), amber["energy"].as_f64()), (Some(false), Some(1.0), Some(3.0)));
    let v = ask(&mut e, "library.list", json!({"sort": "bpm", "desc": true}));
    assert_eq!(titles(&v)[..3], ["Zenith", "Silent Hour", "Ocean Drive"]);
    let v = ask(&mut e, "library.list", json!({"sort": "key"}));
    assert_eq!(titles(&v), ["Night Ocean", "Ocean Drive", "Silent Hour", "Amber Sky", "Zenith"], "Camelot order");
    let v = ask(&mut e, "library.list", json!({"sort": "energy"}));
    assert_eq!(titles(&v).first().map(String::as_str), Some("Amber Sky"));
    // Paging: the total is the whole listing's.
    let v = ask(&mut e, "library.list", json!({"offset": 1, "limit": 2}));
    assert_eq!((v["total"].as_u64(), titles(&v)), (Some(5), vec!["Night Ocean".to_string(), "Ocean Drive".to_string()]));
    assert_eq!(ask(&mut e, "library.list", json!({"offset": 10}))["rows"], json!([]));
    // Search: every word, in the title, artist or file name, any case.
    let v = ask(&mut e, "library.search", json!({"query": "OCEAN"}));
    assert_eq!(titles(&v), ["Night Ocean", "Ocean Drive"]);
    assert_eq!(titles(&ask(&mut e, "library.search", json!({"query": "zenith.wav"}))), ["Zenith"], "the file name");
    assert!(err(&mut e, "library.search", json!({"query": " "})).contains("`query` required"));
    for bad in [
        json!({"sort": "colour"}),
        json!({"limit": 0}),
        json!({"limit": 5000}),
        json!({"source": "itunes"}),
        json!({"source": "folder"}),
        json!({"offset": -1}),
    ] {
        err(&mut e, "library.list", bad);
    }
}

#[test]
fn compatible_tracks_match_the_decks_key_and_tempo() {
    let dir = Scratch::new("compatible");
    let music = dir.0.join("Music");
    let cache = dir.0.join("grids");
    // The deck's track: 12A at 140.
    let deck = wav(&music, "Deck Track.wav", 4.0);
    analysed(&cache, &deck, 140.0, "12A", None, 4.0);
    let rows = [
        ("Wrap", 140.0, "1A"),     // one step round the wheel past 12
        ("Relative", 70.0, "12B"), // the relative key, half time
        ("Below", 148.0, "11A"),   // +5.7 %
        ("Too Fast", 150.0, "12A"),
        ("Wrong Key", 140.0, "5A"),
        ("Double", 280.0, "12A"),
        ("Diagonal", 140.0, "1B"),
    ];
    for (title, bpm, key) in rows {
        let p = wav(&music, &format!("{title}.wav"), 1.0);
        analysed(&cache, &p, bpm, key, None, 1.0);
    }
    let mut e = with_library(&music, &cache);
    assert!(err(&mut e, "library.compatible", json!({"deck": "a"})).contains("load a track first"));
    run(&mut e, "deck.load", json!({"path": deck, "deck": "a"}));
    let loaded = wait(&mut e).remove(0);
    assert_eq!((loaded["grid_from"].as_str(), loaded["key"].as_str()), (Some("djforge"), Some("12A")), "{loaded}");
    let v = ask(&mut e, "library.compatible", json!({"deck": "a"}));
    assert_eq!(titles(&v), ["Deck Track", "Double", "Wrap", "Below", "Relative"], "same key, then ±1, then relative; nearer tempo first");
    assert_eq!(v["deck"]["key"], "12A");
    let by = |t: &str| v["rows"].as_array().unwrap().iter().find(|r| r["title"] == t).unwrap().clone();
    assert_eq!((by("Wrap")["key_match"].as_str(), by("Wrap")["bpm_ratio"].as_f64()), (Some("adjacent"), Some(1.0)));
    assert_eq!((by("Relative")["key_match"].as_str(), by("Relative")["bpm_ratio"].as_f64()), (Some("relative"), Some(2.0)));
    assert_eq!(by("Double")["bpm_ratio"], 0.5);
    assert_eq!(by("Below")["bpm_diff_pct"], 5.7);
    assert!(by("Relative")["why"].as_str().unwrap().contains("12B (relative)"), "{}", by("Relative")["why"]);
    // The deck's tempo now counts (its pitch): at 150 only "Too Fast" (same key) and "Below" fit.
    let mut st = e.deck_status;
    st.decks[0].bpm = 150.0;
    e.set_deck_status(st);
    let v = ask(&mut e, "library.compatible", json!({"deck": "a", "sort": "title"}));
    assert_eq!(titles(&v), ["Below", "Too Fast"], "{v}");
}

#[test]
fn deck_load_takes_djforge_s_analysis_and_its_mix_points() {
    let dir = Scratch::new("load");
    let cache = dir.0.join("grids");
    // 150 s at 128 bpm from 0.5 s: 79 bars of 1.875 s, a breakdown at bar 32 and the drop at 48.
    let path = wav_at(&dir.0, "track.wav", 150.0, 8_000);
    assert!(keep_made_up(&cache, &path, 128.0, 0.5, 150.0, Some("5A"), Some(6), &[(0, "intro"), (32, "breakdown"), (48, "drop")]));
    let before = stamp(&path);
    let mut e = engine();
    e.set_grid_cache(cache.clone(), false);
    let calls = Arc::new(AtomicUsize::new(0));
    let counted = Arc::clone(&calls);
    e.set_analyse(Arc::new(move |_: &str, _: &dyn Fn() -> bool| {
        counted.fetch_add(1, Ordering::SeqCst);
        Ok(json!({"bpm": 130.0, "first_downbeat": 0.25, "duration": 150.0, "camelot": "6A"}))
    }));
    run(&mut e, "deck.load", json!({"path": path, "deck": "a"}));
    let v = wait(&mut e).remove(0);
    assert_eq!(
        (v["grid_from"].as_str(), v["key"].as_str(), v["key_source"].as_str(), v["energy"].as_f64(), v["cues_from"].as_str()),
        (Some("djforge"), Some("5A"), Some("djforge"), Some(6.0), Some("analysis")),
        "{v}"
    );
    assert_eq!(calls.load(Ordering::SeqCst), 0, "the kept analysis is used: nothing else runs");
    let t = e.deck_tracks[0].clone().unwrap();
    assert_eq!(t.grid.as_ref().unwrap().first(), 0.5 * 48_000.0);
    let bar = 1.875 * 48_000.0;
    assert_eq!(t.cues[0], Some(24_000.0), "Mix in on the first downbeat");
    assert_eq!(t.cues[2], Some(24_000.0 + 48.0 * bar), "Mix out on the drop, clear of the breakdown");
    assert_eq!(stamp(&path), before, "the music file is only read");
}

#[test]
fn without_a_grid_cache_the_engines_analysis_grids_the_load() {
    let dir = Scratch::new("analyse");
    let path = wav(&dir.0, "track.wav", 6.0);
    let mut e = engine();
    e.set_analyse(Arc::new(|_: &str, _: &dyn Fn() -> bool| Ok(json!({"bpm": 130.0, "first_downbeat": 0.25, "duration": 6.0, "camelot": "6A"}))));
    run(&mut e, "deck.load", json!({"path": path, "deck": "a"}));
    let v = wait(&mut e).remove(0);
    assert_eq!((v["grid_from"].as_str(), v["bpm"].as_f64(), v["key"].as_str()), (Some("djforge"), Some(130.0), Some("6A")), "{v}");
    // Without either, a WAV has no grid, and says why.
    let mut bare = engine();
    run(&mut bare, "deck.load", json!({"path": path, "deck": "a"}));
    let v = wait(&mut bare).remove(0);
    assert_eq!((v["grid_from"].as_str(), v["analysis_error"].as_str()), (None, Some("no analysis is set up")), "{v}");
}

#[test]
fn a_folder_lists_its_audio_files_joined_to_the_analysis() {
    let dir = Scratch::new("folder");
    let music = dir.0.join("Music");
    std::fs::create_dir_all(music.join("Trance")).unwrap();
    std::fs::create_dir_all(music.join("ambient")).unwrap();
    let cache = dir.0.join("grids");
    let done = wav(&music, "analysed.wav", 2.0);
    analysed(&cache, &done, 138.0, "8A", None, 2.0);
    wav(&music, "plain.WAV", 1.0);
    std::fs::write(music.join("notes.txt"), "not audio").unwrap();
    std::fs::write(music.join(".hidden.mp3"), "not listed").unwrap();
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("../audio-io/tests/fixtures/mp3/cbr128_44k_stereo.mp3");
    let fill = soundcraft_audio_io::mp3tags::TagFill { camelot: Some("4B"), bpm: Some(136.0), prep_note: "" };
    let (tagged, _) = soundcraft_audio_io::mp3tags::fill(&std::fs::read(fixture).unwrap(), &fill).unwrap();
    std::fs::write(music.join("tagged.mp3"), tagged).unwrap();
    let mut e = engine();
    let folder = music.to_string_lossy().into_owned();
    // Without folders or a cache set up a folder still lists.
    let v = ask(&mut e, "library.list", json!({"source": "folder", "folder": folder}));
    assert_eq!(v["total"], 3);
    e.set_grid_cache(cache, false);
    let v = ask(&mut e, "library.list", json!({"source": "folder", "folder": folder, "sort": "name"}));
    assert_eq!((v["source"].as_str(), v["total"].as_u64(), v["truncated"].as_bool()), (Some("folder"), Some(3), Some(false)));
    let names: Vec<&str> = v["rows"].as_array().unwrap().iter().map(|r| r["name"].as_str().unwrap()).collect();
    assert_eq!(names, ["analysed.wav", "plain.WAV", "tagged.mp3"]);
    let subs: Vec<&str> = v["folders"].as_array().unwrap().iter().map(|r| r["name"].as_str().unwrap()).collect();
    assert_eq!(subs, ["ambient", "Trance"]);
    let r = &v["rows"];
    assert_eq!((r[0]["title"].as_str(), r[0]["analysed"].as_bool(), r[0]["bpm"].as_f64()), (Some("analysed"), Some(true), Some(138.0)));
    assert_eq!((r[1]["title"].as_str(), r[1]["analysed"].as_bool(), r[1]["bpm"].as_f64()), (Some("plain"), Some(false), None));
    assert_eq!((r[2]["key"].as_str(), r[2]["bpm"].as_f64()), (Some("4B"), Some(136.0)), "the MP3's tags fill in its row");
    assert_eq!(titles(&ask(&mut e, "library.search", json!({"source": "folder", "folder": folder, "query": "plain"}))), ["plain"]);
    assert!(err(&mut e, "library.list", json!({"source": "folder", "folder": dir.0.join("nope")})).contains("nope"));
}

#[test]
fn folders_added_are_kept_in_the_preferences() {
    let dir = Scratch::new("roots");
    let (music, added) = (dir.0.join("Music"), dir.0.join("Sets"));
    std::fs::create_dir_all(&music).unwrap();
    std::fs::create_dir_all(&added).unwrap();
    let prefs = dir.0.join("config").join("library-folders.json");
    let mut e = engine();
    e.set_library_folders(Some(music.clone()), Some(prefs.clone()));
    let v = ask(&mut e, "library.folders", json!({}));
    assert_eq!(v["roots"].as_array().unwrap().len(), 1);
    assert_eq!((v["roots"][0]["kind"].as_str(), v["roots"][0]["found"].as_bool()), (Some("music"), Some(true)));
    assert_eq!(ask(&mut e, "library.add_folder", json!({"path": added}))["added"], true);
    assert_eq!(ask(&mut e, "library.add_folder", json!({"path": added}))["added"], false, "once");
    assert!(err(&mut e, "library.add_folder", json!({"path": dir.0.join("nope")})).contains("no such folder"));
    // Another run reads them back.
    let mut again = engine();
    again.set_library_folders(Some(music), Some(prefs.clone()));
    let v = ask(&mut again, "library.folders", json!({}));
    assert_eq!(v["roots"][1]["kind"], "added");
    assert_eq!(v["roots"][1]["path"], added.display().to_string());
    assert_eq!(ask(&mut again, "library.remove_folder", json!({"path": added}))["removed"], true);
    let kept: Value = serde_json::from_str(&std::fs::read_to_string(&prefs).unwrap()).unwrap();
    assert_eq!(kept["folders"], json!([]));
}

#[test]
fn the_library_is_put_together_off_the_ui_thread_and_again_once_analyses_stop_changing() {
    let dir = Scratch::new("background");
    let (music, cache, _) = library(&dir.0);
    let late = wav(&music, "Late One.wav", 1.0);
    let mut e = with_library(&music, &cache);
    let first = run(&mut e, "library.list", json!({}));
    assert_eq!((first["loading"].as_bool(), first["total"].as_u64()), (Some(true), Some(0)), "nothing read yet: the read runs on");
    let v = ask(&mut e, "library.list", json!({"status": "unanalysed"}));
    assert_eq!(titles(&v), ["Late One"]);
    // An analysis is kept: the rows read before are listed until the cache stands still.
    std::thread::sleep(std::time::Duration::from_millis(20));
    analysed(&cache, &late, 140.0, "8A", None, 1.0);
    let v = run(&mut e, "library.list", json!({"status": "unanalysed"}));
    assert_eq!((v["total"].as_u64(), v["loading"].as_bool()), (Some(1), Some(false)), "not read again while it may still be changing");
    std::thread::sleep(std::time::Duration::from_millis(1100));
    assert_eq!(ask(&mut e, "library.list", json!({"status": "unanalysed"}))["total"], 0);
}

/// Mixed In Key's `Song` table, in a temporary folder.
fn mik_db(dir: &Path, songs: &[(&str, Option<i64>, &str)]) -> PathBuf {
    let db = dir.join("mik-fixture.db");
    let c = rusqlite::Connection::open(&db).unwrap();
    c.execute_batch("CREATE TABLE Song (File TEXT, OverallEnergy INTEGER, MainKey TEXT, MainKeyConfidence REAL, Tempo REAL, IsAnalyzed INTEGER)")
        .unwrap();
    for (file, energy, key) in songs {
        c.execute("INSERT INTO Song VALUES (?1, ?2, ?3, 0.9, 140.0, 1)", rusqlite::params![file, energy, key]).unwrap();
    }
    db
}

#[test]
fn mixed_in_keys_key_and_energy_win_in_listings_and_on_the_deck() {
    let dir = Scratch::new("mik");
    let (music, cache, paths) = library(&dir.0);
    let plain = wav(&dir.0.join("Other"), "unanalysed.wav", 1.0);
    // MIK spells paths its own way: case and separators don't matter.
    let spelled = if cfg!(windows) { paths[0].to_uppercase().replace('\\', "/") } else { paths[0].clone() };
    let mik = mik_db(&dir.0, &[(&spelled, Some(6), "3B"), (&plain, Some(4), "11A"), (&paths[1], None, "")]);
    let before = std::fs::read(&mik).unwrap();
    let mut e = with_library(&music, &cache);
    e.set_mik_library(mik.clone());
    let v = ask(&mut e, "library.list", json!({"sort": "name"}));
    let by = |t: &str| v["rows"].as_array().unwrap().iter().find(|r| r["title"] == t).unwrap().clone();
    let ocean = by("Ocean Drive");
    assert_eq!(
        (ocean["key"].as_str(), ocean["key_source"].as_str(), ocean["energy"].as_f64(), ocean["energy_source"].as_str()),
        (Some("3B"), Some("mik"), Some(6.0), Some("mik")),
        "{ocean}"
    );
    let silent = by("Silent Hour");
    assert_eq!((silent["key"].as_str(), silent["key_source"].as_str(), silent["energy"].as_f64()), (Some("9A"), Some("djforge"), Some(5.0)));
    let folder = ask(&mut e, "library.list", json!({"source": "folder", "folder": dir.0.join("Other"), "query": "unanalysed"}));
    assert_eq!((folder["rows"][0]["key"].as_str(), folder["rows"][0]["energy"].as_f64()), (Some("11A"), Some(4.0)), "a folder's files too");
    run(&mut e, "deck.load", json!({"path": paths[0], "deck": "a"}));
    let loaded = wait(&mut e).remove(0);
    assert_eq!(
        (loaded["key"].as_str(), loaded["key_source"].as_str(), loaded["energy"].as_f64(), loaded["grid_from"].as_str()),
        (Some("3B"), Some("mik"), Some(6.0), Some("djforge")),
        "{loaded}"
    );
    assert_eq!(std::fs::read(&mik).unwrap(), before, "MIK's library is only read");
}

/// Waits for a background job (job.status) to end; returns its status.
fn job(e: &mut Engine, started: &Value) -> Value {
    let id = started["job"].as_u64().unwrap_or_else(|| panic!("no job: {started}"));
    for _ in 0..4000 {
        let s = run(e, "job.status", json!({"job": id}));
        if s["state"] != "running" && s["state"] != "stopping" {
            return s;
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    panic!("job {id} never ended");
}

#[test]
fn the_health_scan_reports_what_needs_looking_after_and_changes_nothing() {
    let dir = Scratch::new("health");
    let (music, cache, paths) = library(&dir.0);
    // The same title twice; a track with no energy; a file in a subfolder djforge never analysed.
    let again = wav(&music.join("Copies"), "Ocean Drive.wav", 2.0);
    analysed(&cache, &again, 138.0, "8A", Some(7), 2.0);
    let flat = wav(&music, "Flat.wav", 1.0);
    analysed(&cache, &flat, 128.0, "4A", None, 1.0);
    let fresh = wav(&music.join("New"), "fresh.wav", 1.0);
    // Mixed In Key hears Ocean Drive in 3B; djforge, 8A.
    let mik = mik_db(&dir.0, &[(&paths[0], Some(6), "3B")]);
    let before: Vec<(String, (u64, std::time::SystemTime))> = paths.iter().chain([&again, &flat, &fresh]).map(|p| (p.clone(), stamp(p))).collect();
    let mut e = with_library(&music, &cache);
    e.set_mik_library(mik);
    ask(&mut e, "library.list", json!({}));
    let started = run(&mut e, "library.health", json!({}));
    let s = job(&mut e, &started);
    assert_eq!(s["state"], "done", "{s}");
    let r = &s["result"];
    assert_eq!(r["counts"]["tracks"], 8, "{r}");
    assert_eq!(r["unanalysed"], json!([fresh]));
    assert_eq!(r["to_analyze"], json!([fresh]));
    assert_eq!(r["duplicates"][0]["title"], "Ocean Drive");
    assert_eq!(r["duplicates"][0]["paths"].as_array().unwrap().len(), 2);
    assert_eq!(r["key_disagreements"], json!([{"path": paths[0], "title": "Ocean Drive", "mik": "3B", "djforge": "8A"}]));
    let lacking: Vec<&str> = r["lacking"].as_array().unwrap().iter().map(|l| l["title"].as_str().unwrap()).collect();
    assert!(lacking.contains(&"Flat") && lacking.contains(&"fresh"), "{r}");
    // Listed per kind up to `limit`; the counts stay whole.
    let started = run(&mut e, "library.health", json!({"limit": 1}));
    let s = job(&mut e, &started);
    assert_eq!((s["result"]["counts"]["lacking"].as_u64(), s["result"]["lacking"].as_array().map(Vec::len)), (Some(2), Some(1)));
    assert!(err(&mut e, "library.health", json!({"limit": 0})).contains("limit"));
    // Nothing was written.
    for (p, at) in before {
        assert_eq!(stamp(&p), at, "{p}");
    }
}

#[test]
fn listings_filter_by_tempo_key_energy_and_status() {
    let dir = Scratch::new("filters");
    let (music, cache, _) = library(&dir.0);
    let plain = wav(&music, "plain.wav", 1.0);
    let mut e = with_library(&music, &cache);
    let v = ask(&mut e, "library.list", json!({"bpm_min": 135, "bpm_max": 141}));
    assert_eq!(titles(&v), ["Ocean Drive", "Silent Hour"]);
    let v = ask(&mut e, "library.list", json!({"keys": ["9A", "12B"]}));
    assert_eq!(titles(&v), ["Silent Hour", "Zenith"]);
    let v = ask(&mut e, "library.list", json!({"energy_min": 6}));
    assert_eq!(titles(&v), ["Night Ocean", "Ocean Drive", "Zenith"]);
    let v = ask(&mut e, "library.search", json!({"query": "ocean", "keys": "1A"}));
    assert_eq!(titles(&v), ["Night Ocean"]);
    assert!(err(&mut e, "library.list", json!({"keys": ["H7"]})).contains("Camelot"));
    let v = ask(&mut e, "library.list", json!({"status": "unanalysed"}));
    assert_eq!(v["rows"].as_array().unwrap().iter().map(|r| r["path"].as_str().unwrap()).collect::<Vec<_>>(), [plain.as_str()]);
    assert_eq!(v["unanalysed"], 1);
}

#[test]
fn tracks_removed_from_djforge_leave_its_listings_and_come_back_with_the_files_untouched() {
    let dir = Scratch::new("removed");
    let (music, cache, paths) = library(&dir.0);
    let loose = wav(&music, "loose.wav", 1.0);
    let prefs = dir.0.join("config").join("library-folders.json");
    let before: Vec<(String, (u64, std::time::SystemTime))> = paths.iter().chain([&loose]).map(|p| (p.clone(), stamp(p))).collect();
    let mut e = engine();
    e.set_library_folders(Some(music.clone()), Some(prefs.clone()));
    e.set_grid_cache(cache.clone(), false);
    // The five analysed and the loose file.
    assert_eq!(ask(&mut e, "library.list", json!({}))["total"], 6);
    // Ocean Drive (any spelling of its path) and the loose file go.
    let v = run(&mut e, "library.remove_tracks", json!({"paths": [paths[0].to_uppercase(), loose]}));
    assert_eq!((v["removed"].as_u64(), v["total"].as_u64()), (Some(2), Some(2)));
    assert_eq!(run(&mut e, "library.remove_tracks", json!({"paths": paths[0]}))["removed"], 0, "once");
    let v = ask(&mut e, "library.list", json!({}));
    assert_eq!((v["total"].as_u64(), v["removed_hidden"].as_u64()), (Some(4), Some(2)));
    assert!(!titles(&v).contains(&"Ocean Drive".to_string()));
    assert_eq!(ask(&mut e, "library.search", json!({"query": "ocean"}))["removed_hidden"], 1, "the search counts it");
    let folder = json!({"source": "folder", "folder": music.to_string_lossy()});
    assert_eq!(ask(&mut e, "library.list", folder.clone())["total"], 4, "gone from its folder too");
    // Shown on asking, and only them.
    let v = ask(&mut e, "library.list", json!({"removed": "only"}));
    assert_eq!(titles(&v), ["loose", "Ocean Drive"]);
    assert!(v["rows"].as_array().unwrap().iter().all(|r| r["removed"] == true));
    assert_eq!(ask(&mut e, "library.list", json!({"removed": "show"}))["total"], 6);
    assert!(err(&mut e, "library.list", json!({"removed": "maybe"})).contains("removed"));
    // A crate the DJ put it in still lists it.
    e.set_crates_file(dir.0.join("config").join("djforge-crates-test.json"));
    run(&mut e, "crate.create", json!({"name": "Keep", "tracks": [paths[0]]}));
    assert_eq!(titles(&ask(&mut e, "library.list", json!({"source": "crate", "crate": "Keep"}))), ["Ocean Drive"]);
    // The health scan leaves them be.
    let started = run(&mut e, "library.health", json!({}));
    let r = job(&mut e, &started)["result"].clone();
    assert_eq!(
        (r["counts"]["tracks"].as_u64(), r["counts"]["unanalysed"].as_u64(), r["counts"]["removed"].as_u64()),
        (Some(4), Some(0), Some(2)),
        "{r}"
    );
    // Kept for the next run; put back one at a time or all at once.
    let mut again = engine();
    again.set_library_folders(Some(music.clone()), Some(prefs.clone()));
    again.set_grid_cache(cache.clone(), false);
    assert_eq!(ask(&mut again, "library.list", json!({}))["total"], 4);
    assert_eq!(run(&mut again, "library.restore_tracks", json!({"paths": [paths[0]]}))["restored"], 1);
    assert_eq!(ask(&mut again, "library.list", json!({}))["total"], 5);
    assert!(err(&mut again, "library.restore_tracks", json!({})).contains("paths"));
    let v = run(&mut again, "library.restore_tracks", json!({"all": true}));
    assert_eq!((v["restored"].as_u64(), v["total"].as_u64()), (Some(1), Some(0)));
    assert_eq!(ask(&mut again, "library.list", folder)["total"], 6);
    assert!(err(&mut again, "library.remove_tracks", json!({"paths": []})).contains("paths"));
    // Nothing of the music was touched.
    for (p, at) in before {
        assert_eq!(stamp(&p), at, "{p}");
    }
}

/// A four-to-the-floor track at `bpm`: kicks on every beat, `bars` bars from half a second in.
fn kicks(dir: &Path, name: &str, bpm: f64, bars: usize) -> String {
    let rate = 44_100.0;
    let beat = 60.0 / bpm;
    let frames = ((0.5 + bars as f64 * 4.0 * beat + 1.0) * rate) as usize;
    let mut y = vec![0.0f32; frames];
    for b in 0..bars * 4 {
        let at = ((0.5 + b as f64 * beat) * rate) as usize;
        let mut ph = 0.0f64;
        for i in 0..(0.25 * rate) as usize {
            let t = i as f64 / rate;
            ph += std::f64::consts::TAU * (50.0 + 100.0 * (-t * 30.0).exp()) / rate;
            if let Some(v) = y.get_mut(at + i) {
                *v += (ph.sin() * (-t * 12.0).exp() * (t * 2000.0).min(1.0) * 0.6) as f32;
            }
        }
    }
    let buf = AudioBuffer { sample_rate: 44_100, channels: vec![y.clone(), y] };
    let mut bytes = wav_float_header(2, 44_100, frames as u64).unwrap();
    bytes.extend(buf.interleaved().iter().flat_map(|x| x.to_le_bytes()));
    let path = dir.join(name);
    std::fs::write(&path, bytes).unwrap();
    path.to_string_lossy().into_owned()
}

#[test]
fn the_library_holds_the_folders_files_and_djforge_analyses_the_unanalysed_ones() {
    let dir = Scratch::new("own-library");
    let music = dir.0.join("Music");
    std::fs::create_dir_all(music.join("New")).unwrap();
    let a = kicks(&music, "a.wav", 128.0, 24);
    let b = kicks(&music.join("New"), "b.wav", 140.0, 24);
    let mut e = engine();
    // The library is the Music folder's files (and below).
    e.set_library_folders(Some(music.clone()), None);
    let v = ask(&mut e, "library.list", json!({"sort": "name"}));
    assert_eq!((v["total"].as_u64(), v["unanalysed"].as_u64()), (Some(2), Some(2)), "{v}");
    assert!(v["rows"].as_array().unwrap().iter().all(|r| r["analysed"] == false));
    // djforge's analysis needs its cache (the app's).
    assert!(err(&mut e, "library.analyze", json!({"unanalysed": true})).contains("cache"));
    e.set_grid_cache(dir.0.join("grids"), false);
    let started = run(&mut e, "library.analyze", json!({"unanalysed": true}));
    let s = job(&mut e, &started);
    assert_eq!(s["state"], "done", "{s}");
    let r = &s["result"];
    assert_eq!((r["analysed"].as_u64(), r["failed"].as_array().map(Vec::len)), (Some(2), Some(0)), "{r}");
    // The library is put together again once the cache stands still.
    std::thread::sleep(std::time::Duration::from_millis(1100));
    let v = ask(&mut e, "library.list", json!({"sort": "bpm"}));
    assert_eq!(v["unanalysed"], 0, "{v}");
    let rows = v["rows"].as_array().unwrap();
    let bpm = |p: &str| rows.iter().find(|r| r["path"] == p).and_then(|r| r["bpm"].as_f64()).unwrap();
    assert!((bpm(&a) - 128.0).abs() < 0.02 && (bpm(&b) - 140.0).abs() < 0.02, "{v}");
    assert!(rows.iter().all(|r| r["analysed"] == true && r["energy_source"] == "djforge"));
    // Nothing left to do; a path given is analysed again only with `force`.
    assert!(err(&mut e, "library.analyze", json!({"unanalysed": true})).contains("every track"));
    let started = run(&mut e, "library.analyze", json!({"paths": [a]}));
    let s = job(&mut e, &started);
    assert_eq!(s["result"]["analysed"], 1, "kept: {s}");
    // The health scan counts them analysed.
    let started = run(&mut e, "library.health", json!({}));
    let r = job(&mut e, &started)["result"].clone();
    assert_eq!(r["counts"]["unanalysed"], 0, "{r}");
}
