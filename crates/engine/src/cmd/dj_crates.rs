//! Crates (`crate.*`): named lists of library tracks the DJ keeps to play from, shown as tabs in
//! the Decks tab's library and listed through `library.list {source: crate}`.
//!
//! A crate is made by hand (`crate.create`, `crate.add`), by an agent that picked the tracks
//! itself (each with a word on why), or by `crate.build`: around a seed track, the tracks that
//! mix with it and with each other (key round the Camelot wheel, tempo, energy), grown out from
//! the seed until they last longer than the set asked for, so there is choice while playing.
//! It is a pool to pick from, not a running order: the DJ plays it.
//!
//! Crates are kept in the app's settings folder ([`Engine::set_crates_file`]), never in
//! mixforge's library or Rekordbox's. A crate is never replaced or lost without being asked
//! (`replace`); a file that can't be read is left as it is and nothing is written over it.

use super::library::LibraryTrack;
use super::*;
use crate::cmd;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::path::PathBuf;

/// Minutes a built crate's set lasts unless asked, and how much more the crate holds.
const DEFAULT_MINUTES: f64 = 120.0;
const DEFAULT_EXTRA: f64 = 1.5;
/// A track's length when the library doesn't know it (seconds).
const GUESS_LENGTH_S: f64 = 300.0;
/// How far a built crate's tempos stray from the seed's (fraction), and from a neighbour's.
const SEED_TEMPO: f64 = 0.05;
const PAIR_TEMPO: f64 = 0.06;
/// Longer than this (seconds) is a DJ mix, not a track: left out.
const MAX_TRACK_S: f64 = 15.0 * 60.0;
/// How much matching the seed counts beside matching a neighbour.
const TOWARD_SEED: f64 = 1.0;
/// A track whose best match costs more than this is left out.
const MAX_COST: f64 = 8.0;
/// Tracks a crate holds at most.
const MAX_TRACKS: usize = 2000;

/// A track in a crate, and why it is there (a built or an agent's crate).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Entry {
    pub path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub why: Option<String>,
}

/// A crate.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Crate {
    pub name: String,
    /// Who made it: `you`, `djforge` (crate.build) or `agent`.
    #[serde(default = "you")]
    pub made: String,
    /// The track it was built around.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seed: Option<String>,
    /// The set it was built for (minutes).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub minutes: Option<f64>,
    /// A word on it (an agent's).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    pub tracks: Vec<Entry>,
}

fn you() -> String {
    "you".into()
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct File {
    crates: Vec<Crate>,
}

/// The crates, read from their file the first time they are asked for.
#[derive(Debug, Default)]
pub(crate) struct CrateStore {
    file: Option<PathBuf>,
    crates: Option<Vec<Crate>>,
    /// The file couldn't be read: nothing is written over it.
    broken: Option<String>,
}

impl CrateStore {
    fn load(&mut self) -> &mut Vec<Crate> {
        if self.crates.is_none() {
            let read = match &self.file {
                None => Ok(File::default()),
                Some(f) => match crate::file_access::unconfined(|| crate::io::read_text(f)) {
                    Err(_) => Ok(File::default()), // none yet
                    Ok(text) => serde_json::from_str::<File>(&text).map_err(|e| format!("{}: {e}", f.display())),
                },
            };
            let crates = match read {
                Ok(f) => f.crates,
                Err(why) => {
                    log::warn!("crates: {why}");
                    self.broken = Some(why);
                    Vec::new()
                }
            };
            self.crates = Some(crates);
        }
        self.crates.get_or_insert_with(Vec::new)
    }

    fn save(&mut self, cmd: &str) -> Result<()> {
        if let Some(why) = &self.broken {
            return Err(bad(cmd, format!("the crates file can't be read, so it is left as it is (fix or move it, then restart): {why}")));
        }
        let Some(path) = self.file.clone() else { return Ok(()) };
        let crates = self.load().clone();
        let bytes = serde_json::to_vec_pretty(&File { crates }).map_err(|e| bad(cmd, e.to_string()))?;
        crate::file_access::unconfined(|| {
            if let Some(dir) = path.parent() {
                crate::io::make_dir(dir)?;
            }
            crate::io::write_file_atomic(&path, &bytes)
        })
    }

    /// The crate named `name` (any case).
    pub(crate) fn get(&mut self, name: &str) -> Option<&Crate> {
        self.load().iter().find(|c| same_name(&c.name, name))
    }
}

fn same_name(a: &str, b: &str) -> bool {
    a.trim().eq_ignore_ascii_case(b.trim())
}

impl Engine {
    /// Where the crates are kept (the app's settings folder); without it they last this run.
    pub fn set_crates_file(&mut self, path: PathBuf) {
        self.library.crates = CrateStore { file: Some(path), ..Default::default() };
    }
}

pub fn specs() -> Vec<CommandSpec> {
    vec![
        cmd!(
            query "crate.list",
            "List Crates",
            [],
            None,
            "{} — the crates (named lists of tracks to play from): [{name, tracks (how many), minutes (their length, where the library knows it), made: you|djforge|agent, seed (the track it was built around), note}]. A crate's tracks: library.list {source: crate, crate: name}",
            always,
            list
        ),
        cmd!(
            noundo "crate.create",
            "New Crate",
            [],
            None,
            "{name, tracks?: [path | {path, why?}], note?, seed?: path, made?: you|agent (default you; an agent that picked the tracks says agent), replace?: bool (default false: a crate of that name is refused rather than replaced)} — a crate of these tracks in this order (duplicates dropped). Returns the crate {name, tracks, made, seed, note}",
            always,
            create
        ),
        cmd!(
            noundo "crate.add",
            "Add to Crate",
            [],
            None,
            "{name, tracks: [path | {path, why?}]} — adds tracks to the end of the crate (made when there is none of that name); tracks it holds already stay where they are. Returns {name, added, tracks}",
            always,
            add
        ),
        cmd!(
            noundo "crate.remove",
            "Remove from Crate",
            [],
            None,
            "{name, tracks: [path]} — takes tracks out of the crate (the files are left alone). Returns {name, removed, tracks}",
            always,
            remove
        ),
        cmd!(
            noundo "crate.rename",
            "Rename Crate",
            [],
            None,
            "{name, to} — renames a crate (refused when another has the name). Returns {name}",
            always,
            rename
        ),
        cmd!(
            noundo "crate.delete",
            "Delete Crate",
            [],
            None,
            "{name} — deletes the crate (its tracks are left alone). Returns {deleted}",
            always,
            delete
        ),
        cmd!(
            noundo "crate.build",
            "Build Crate Around Track",
            [],
            None,
            "{seed: path (a track in the library with its tempo: analysed by djforge or mixforge), minutes?: the set's length (default 120), extra?: how much more the crate holds to choose from (default 1.5: a 2-hour set gets about 3 hours of tracks), name? (default \"Around <title>\"), replace?: bool (default false: a crate of that name gets a new name, \"… 2\")} — a crate to play a set from around the seed: the seed first, then the library's tracks that mix with it and with each other (Camelot key the same, ±1 or relative best, ±2 or a diagonal next; tempo within 5 % of the seed's and 6 % of a neighbour's, half or double time counting; energy close), grown out from the seed best first until they last `minutes` × `extra`. One version of each song (by its title), and no DJ mixes (over 15 minutes). Returns {name, tracks: [{path, title, artist, bpm, key, energy, length_s, why}], minutes (the crate's length), wanted (the set's)}",
            always,
            build
        ),
    ]
}

/// A track parameter: a path, or {path, why}.
fn entries(cmd: &str, p: &Value, key: &str) -> Result<Vec<Entry>> {
    let Some(a) = p.get(key).and_then(Value::as_array) else {
        return Err(bad(cmd, format!("`{key}` must be a list of track paths (or {{path, why}})")));
    };
    a.iter()
        .map(|v| match v {
            Value::String(s) if !s.trim().is_empty() => Ok(Entry { path: s.clone(), why: None }),
            Value::Object(o) => match o.get("path").and_then(Value::as_str).filter(|s| !s.trim().is_empty()) {
                Some(path) => Ok(Entry { path: path.to_string(), why: o.get("why").and_then(Value::as_str).map(str::to_string) }),
                None => Err(bad(cmd, format!("`{key}`: each needs a `path`"))),
            },
            _ => Err(bad(cmd, format!("`{key}` must be a list of track paths (or {{path, why}})"))),
        })
        .collect()
}

fn name_param<'a>(cmd: &str, p: &'a Value, key: &str) -> Result<&'a str> {
    str_param(p, key)
        .map(str::trim)
        .filter(|n| !n.is_empty() && n.chars().count() <= 120)
        .ok_or_else(|| bad(cmd, format!("`{key}` required: a crate's name")))
}

fn flag(cmd: &str, p: &Value, key: &str) -> Result<bool> {
    match p.get(key) {
        None | Some(Value::Null) => Ok(false),
        Some(Value::Bool(b)) => Ok(*b),
        Some(_) => Err(bad(cmd, format!("`{key}` must be true or false"))),
    }
}

/// Entries without repeats (by path, any spelling), the first kept.
fn dedup(tracks: Vec<Entry>) -> Vec<Entry> {
    let mut seen = std::collections::HashSet::new();
    tracks.into_iter().filter(|t| seen.insert(super::library::path_key(&t.path))).take(MAX_TRACKS).collect()
}

fn crate_json(c: &Crate) -> Value {
    json!({"name": c.name, "tracks": c.tracks, "made": c.made, "seed": c.seed, "note": c.note, "minutes": c.minutes})
}

fn list(e: &mut Engine, _: &Value) -> Result<Value> {
    let snap = e.library.snapshot_now();
    let length = |c: &Crate| -> Option<f64> {
        let s = snap.as_ref()?;
        let total: f64 = c.tracks.iter().filter_map(|t| s.find(&t.path).and_then(|x| x.length_s)).sum();
        (total > 0.0).then(|| (total / 60.0 * 10.0).round() / 10.0)
    };
    let crates: Vec<Value> = e
        .library
        .crates
        .load()
        .iter()
        .map(|c| json!({"name": c.name, "tracks": c.tracks.len(), "minutes": length(c), "made": c.made, "seed": c.seed, "note": c.note}))
        .collect();
    Ok(json!({"crates": crates, "error": e.library.crates.broken}))
}

fn create(e: &mut Engine, p: &Value) -> Result<Value> {
    const CMD: &str = "crate.create";
    let name = name_param(CMD, p, "name")?.to_string();
    let tracks = if p.get("tracks").is_some() { dedup(entries(CMD, p, "tracks")?) } else { Vec::new() };
    let replace = flag(CMD, p, "replace")?;
    let made = match str_param(p, "made") {
        None | Some("you") => "you",
        Some("agent") => "agent",
        Some(_) => return Err(bad(CMD, "`made` must be you or agent")),
    };
    let c = Crate {
        name: name.clone(),
        made: made.into(),
        seed: str_param(p, "seed").map(str::to_string),
        minutes: None,
        note: str_param(p, "note").map(str::to_string),
        tracks,
    };
    let store = &mut e.library.crates;
    let crates = store.load();
    match crates.iter().position(|x| same_name(&x.name, &name)) {
        Some(_) if !replace => return Err(bad(CMD, format!("a crate called \"{name}\" exists: give another name, or replace: true to replace it"))),
        Some(i) => {
            if let Some(x) = crates.get_mut(i) {
                *x = c.clone();
            }
        }
        None => crates.push(c.clone()),
    }
    store.save(CMD)?;
    Ok(crate_json(&c))
}

fn add(e: &mut Engine, p: &Value) -> Result<Value> {
    const CMD: &str = "crate.add";
    let name = name_param(CMD, p, "name")?.to_string();
    let new = entries(CMD, p, "tracks")?;
    let store = &mut e.library.crates;
    let crates = store.load();
    let i = match crates.iter().position(|x| same_name(&x.name, &name)) {
        Some(i) => i,
        None => {
            crates.push(Crate { name: name.clone(), made: you(), seed: None, minutes: None, note: None, tracks: Vec::new() });
            crates.len() - 1
        }
    };
    let Some(c) = crates.get_mut(i) else { return Err(bad(CMD, "no such crate")) };
    let before = c.tracks.len();
    c.tracks = dedup(c.tracks.drain(..).chain(new).collect());
    let (added, total, name) = (c.tracks.len() - before, c.tracks.len(), c.name.clone());
    store.save(CMD)?;
    Ok(json!({"name": name, "added": added, "tracks": total}))
}

fn find_index(cmd: &str, crates: &[Crate], name: &str) -> Result<usize> {
    crates.iter().position(|x| same_name(&x.name, name)).ok_or_else(|| bad(cmd, format!("no crate called \"{name}\" (see crate.list)")))
}

fn remove(e: &mut Engine, p: &Value) -> Result<Value> {
    const CMD: &str = "crate.remove";
    let name = name_param(CMD, p, "name")?.to_string();
    let gone: std::collections::HashSet<String> = entries(CMD, p, "tracks")?.iter().map(|t| super::library::path_key(&t.path)).collect();
    let store = &mut e.library.crates;
    let crates = store.load();
    let i = find_index(CMD, crates, &name)?;
    let Some(c) = crates.get_mut(i) else { return Err(bad(CMD, "no such crate")) };
    let before = c.tracks.len();
    c.tracks.retain(|t| !gone.contains(&super::library::path_key(&t.path)));
    let (removed, total, name) = (before - c.tracks.len(), c.tracks.len(), c.name.clone());
    store.save(CMD)?;
    Ok(json!({"name": name, "removed": removed, "tracks": total}))
}

fn rename(e: &mut Engine, p: &Value) -> Result<Value> {
    const CMD: &str = "crate.rename";
    let name = name_param(CMD, p, "name")?.to_string();
    let to = name_param(CMD, p, "to")?.to_string();
    let store = &mut e.library.crates;
    let crates = store.load();
    let i = find_index(CMD, crates, &name)?;
    if crates.iter().enumerate().any(|(k, x)| k != i && same_name(&x.name, &to)) {
        return Err(bad(CMD, format!("a crate called \"{to}\" exists")));
    }
    if let Some(c) = crates.get_mut(i) {
        c.name = to.clone();
    }
    store.save(CMD)?;
    Ok(json!({"name": to}))
}

fn delete(e: &mut Engine, p: &Value) -> Result<Value> {
    const CMD: &str = "crate.delete";
    let name = name_param(CMD, p, "name")?.to_string();
    let store = &mut e.library.crates;
    let crates = store.load();
    let i = find_index(CMD, crates, &name)?;
    let gone = crates.remove(i);
    store.save(CMD)?;
    Ok(json!({"deleted": gone.name}))
}

fn build(e: &mut Engine, p: &Value) -> Result<Value> {
    const CMD: &str = "crate.build";
    let seed_path =
        str_param(p, "seed").filter(|s| !s.trim().is_empty()).ok_or_else(|| bad(CMD, "`seed` required: the path of the track to build around"))?;
    let minutes = super::decks::num(CMD, p, "minutes", 10.0..=1440.0)?.unwrap_or(DEFAULT_MINUTES);
    let extra = super::decks::num(CMD, p, "extra", 1.0..=4.0)?.unwrap_or(DEFAULT_EXTRA);
    let replace = flag(CMD, p, "replace")?;
    let snap = e.library.snapshot_for(CMD)?;
    if snap.tracks().is_empty() && e.library.loading() {
        return Err(bad(CMD, "the library is being read for the first time: ask again in a moment"));
    }
    let Some(seed) = snap.find(seed_path).cloned() else {
        return Err(bad(CMD, format!("{seed_path} isn't in the library: add its folder (library.add_folder), then analyse it (library.analyze)")));
    };
    if seed.bpm.is_none() {
        return Err(bad(CMD, format!("{} has no tempo yet: analyse it first (library.analyze)", seed.title)));
    }
    // Tracks taken out of djforge's library aren't picked.
    let removed = e.library.removed_keys();
    let kept: Vec<LibraryTrack> = snap.tracks().iter().filter(|t| !removed.contains(&super::library::path_key(&t.path))).cloned().collect();
    let picks = pick(&seed, &kept, minutes * 60.0 * extra);
    let base = match str_param(p, "name").map(str::trim).filter(|n| !n.is_empty()) {
        Some(n) => n.to_string(),
        None => format!("Around {}", seed.title),
    };
    let store = &mut e.library.crates;
    let crates = store.load();
    let name = if replace {
        crates.retain(|x| !same_name(&x.name, &base));
        base
    } else {
        (1..)
            .map(|k| if k == 1 { base.clone() } else { format!("{base} {k}") })
            .find(|n| !crates.iter().any(|x| same_name(&x.name, n)))
            .unwrap_or(base)
    };
    let mut tracks = vec![Entry { path: seed.path.clone(), why: Some("the seed".into()) }];
    tracks.extend(picks.iter().map(|(t, why)| Entry { path: t.path.clone(), why: Some(why.clone()) }));
    let total: f64 = std::iter::once(&seed).chain(picks.iter().map(|(t, _)| t)).map(|t| t.length_s.unwrap_or(GUESS_LENGTH_S)).sum();
    crates.push(Crate {
        name: name.clone(),
        made: "djforge".into(),
        seed: Some(seed.path.clone()),
        minutes: Some(minutes),
        note: None,
        tracks: tracks.clone(),
    });
    store.save(CMD)?;
    let row = |t: &LibraryTrack, why: &str| json!({"path": t.path, "title": t.title, "artist": t.artist, "bpm": t.bpm, "key": t.key, "energy": t.energy, "length_s": t.length_s, "why": why});
    let rows: Vec<Value> = std::iter::once(row(&seed, "the seed")).chain(picks.iter().map(|(t, why)| row(t, why))).collect();
    Ok(json!({"name": name, "tracks": rows, "minutes": (total / 60.0).round(), "wanted": minutes}))
}

/// A Camelot key as (number 1–12, minor).
fn wheel(key: &Option<String>) -> Option<(i16, bool)> {
    let k = key.as_deref()?.trim().to_ascii_uppercase();
    let minor = k.ends_with('A');
    if !minor && !k.ends_with('B') {
        return None;
    }
    let n: i16 = k.get(..k.len() - 1)?.parse().ok().filter(|n| (1..=12).contains(n))?;
    Some((n, minor))
}

/// How two keys mix: its cost (0 the same … 5 a clash) and in words.
fn key_cost(a: &Option<String>, b: &Option<String>) -> (f64, &'static str) {
    let (Some((na, ma)), Some((nb, mb))) = (wheel(a), wheel(b)) else { return (3.0, "key unknown") };
    let step = (nb - na).rem_euclid(12);
    let step = if step > 6 { step - 12 } else { step };
    match (ma == mb, step) {
        (true, 0) => (0.0, "same key"),
        (true, 1 | -1) => (1.0, "+1 on the wheel"),
        (false, 0) => (1.0, "relative key"),
        (true, 2 | -2) => (2.2, "+2 energy boost"),
        (false, 1 | -1) => (2.6, "diagonal"),
        (true, 7 | -7) => (3.0, "+7"),
        _ => (5.0, "key clash"),
    }
}

/// How far tempo `b` is from `a` (percent), played at half, normal or double time to meet it.
fn tempo_off(a: f64, b: f64) -> Option<f64> {
    [1.0, 2.0, 0.5].into_iter().map(|r| (b * r - a) / a * 100.0).filter(|d| d.is_finite()).min_by(|x, y| x.abs().total_cmp(&y.abs()))
}

/// What mixing `b` after `a` costs (lower is better; `None`: their tempos are too far apart).
fn cost(a: &LibraryTrack, b: &LibraryTrack) -> Option<f64> {
    let off = tempo_off(a.bpm?, b.bpm?)?;
    if off.abs() > PAIR_TEMPO * 100.0 {
        return None;
    }
    let energy = match (a.energy, b.energy) {
        (Some(x), Some(y)) => (x - y).abs() * 0.6,
        _ => 0.5,
    };
    Some(key_cost(&a.key, &b.key).0 + off.abs() / 2.0 + energy)
}

/// The song a track is a version of: its title without the artist before " - " or the mix in
/// brackets, in plain lower-case letters and digits (uploads name the artist differently).
fn song(t: &LibraryTrack) -> String {
    let title = t.title.split(['(', '[', '|']).next().unwrap_or(&t.title);
    let title = title.split(" - ").last().unwrap_or(title);
    title
        .chars()
        .filter(|c| c.is_alphanumeric() || c.is_whitespace())
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

/// Whether song `a` is `b` (one the start of the other: "love parade" and "love parade 97").
fn same_song(a: &str, b: &str) -> bool {
    let (short, long) = if a.len() <= b.len() { (a, b) } else { (b, a) };
    short.len() >= 4 && long.starts_with(short)
}

fn why(from: &LibraryTrack, t: &LibraryTrack) -> String {
    let (_, key) = key_cost(&from.key, &t.key);
    let bpm = match (from.bpm, t.bpm) {
        (Some(a), Some(b)) => tempo_off(a, b).map_or_else(String::new, |d| format!(", {b:.0} bpm ({d:+.1} %)")),
        _ => String::new(),
    };
    let energy = match (from.energy, t.energy) {
        (Some(a), Some(b)) if (a - b).abs() >= 0.5 => format!(", energy {a:.0}→{b:.0}"),
        (_, Some(b)) => format!(", energy {b:.0}"),
        _ => String::new(),
    };
    let k = match (&from.key, &t.key) {
        (Some(a), Some(b)) => format!("{a}→{b} {key}"),
        _ => key.to_string(),
    };
    format!("{k}{bpm}{energy} · mixes with {}", from.title)
}

/// The tracks of `library` for a crate around `seed`, best first with why, until they last
/// `seconds` with the seed: each step takes the track that mixes best with one already taken
/// (and well with the seed), so the crate stays together as it grows.
fn pick(seed: &LibraryTrack, library: &[LibraryTrack], seconds: f64) -> Vec<(LibraryTrack, String)> {
    let Some(seed_bpm) = seed.bpm else { return Vec::new() };
    let seed_song = song(seed);
    let key_of = super::library::path_key;
    let seed_key = key_of(&seed.path);
    let mut seen_songs: Vec<String> = vec![seed_song];
    // Candidates: a tempo near the seed's, not the seed or a version of it, one row per file.
    let mut paths = std::collections::HashSet::from([seed_key]);
    let cands: Vec<&LibraryTrack> = library
        .iter()
        .filter(|t| t.bpm.is_some_and(|b| tempo_off(seed_bpm, b).is_some_and(|d| d.abs() <= SEED_TEMPO * 100.0)))
        .filter(|t| t.length_s.is_none_or(|l| l <= MAX_TRACK_S))
        .filter(|t| paths.insert(key_of(&t.path)))
        .collect();
    // Each candidate's best cost so far and the track it mixes with best.
    let mut best: Vec<Option<(f64, usize)>> = cands.iter().map(|c| cost(seed, c).map(|x| (x, usize::MAX))).collect();
    let toward_seed: Vec<f64> = cands.iter().map(|c| cost(seed, c).unwrap_or(MAX_COST)).collect();
    let mut taken = vec![false; cands.len()];
    let mut out: Vec<(LibraryTrack, String)> = Vec::new();
    let mut total = seed.length_s.unwrap_or(GUESS_LENGTH_S);
    while total < seconds && out.len() < MAX_TRACKS {
        let next = (0..cands.len())
            .filter(|i| !taken.get(*i).copied().unwrap_or(true))
            .filter_map(|i| {
                best.get(i).copied().flatten().map(|(c, from)| (i, c + TOWARD_SEED * toward_seed.get(i).copied().unwrap_or(MAX_COST), from))
            })
            .filter(|(_, score, _)| *score <= MAX_COST * 1.5)
            .min_by(|a, b| a.1.total_cmp(&b.1));
        let Some((i, _, from)) = next else { break };
        if let Some(t) = taken.get_mut(i) {
            *t = true;
        }
        let Some(&c) = cands.get(i) else { break };
        // Another version of a song already in: left out.
        let sc = song(c);
        if seen_songs.iter().any(|x| same_song(x, &sc)) {
            continue;
        }
        seen_songs.push(sc);
        let from_t = if from == usize::MAX { seed } else { out.get(from).map_or(seed, |x| &x.0) };
        let reason = why(from_t, c);
        let me = out.len();
        out.push((c.clone(), reason));
        total += c.length_s.unwrap_or(GUESS_LENGTH_S);
        // What the rest would cost after this one.
        for (k, other) in cands.iter().enumerate() {
            if taken.get(k).copied().unwrap_or(true) {
                continue;
            }
            if let Some(x) = cost(c, other).filter(|x| *x <= MAX_COST)
                && best.get(k).copied().flatten().is_none_or(|(b, _)| x < b)
                && let Some(slot) = best.get_mut(k)
            {
                *slot = Some((x, me));
            }
        }
    }
    out
}

/// A crate's tracks for a listing: its entries (path, why) in order.
pub(crate) fn crate_entries(e: &mut Engine, cmd: &str, name: &str) -> Result<(String, Vec<Entry>)> {
    match e.library.crates.get(name) {
        Some(c) => Ok((c.name.clone(), c.tracks.clone())),
        None => Err(bad(cmd, format!("no crate called \"{name}\" (see crate.list)"))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cmd::library::test_track;

    fn lib() -> Vec<LibraryTrack> {
        vec![
            test_track("seed.mp3", "Seed (Extended Mix)", "Ann", 128.0, "8A", 6.0, 360.0),
            test_track("same.mp3", "Same Key", "Bo", 127.0, "8A", 6.0, 300.0),
            test_track("up.mp3", "Up One", "Cy", 129.0, "9A", 7.0, 300.0),
            test_track("rel.mp3", "Relative", "Di", 128.0, "8B", 6.0, 300.0),
            test_track("clash.mp3", "Clash", "Ed", 128.0, "3B", 6.0, 300.0),
            test_track("slow.mp3", "Too Slow", "Fi", 100.0, "8A", 6.0, 300.0),
            test_track("half.mp3", "Half Time", "Gu", 64.5, "8A", 6.0, 300.0),
            test_track("radio.mp3", "Seed (Radio Edit)", "Ann", 128.0, "8A", 6.0, 200.0),
            test_track("far.mp3", "Two Steps", "Ha", 130.0, "10A", 7.0, 300.0),
            test_track("mix.mp3", "Live at the Club | Mix 05", "Io", 128.0, "8A", 6.0, 3600.0),
            test_track("other.mp3", "Jo - Same Key (Remix)", "Uploader", 127.0, "8A", 6.0, 300.0),
        ]
    }

    #[test]
    fn a_built_crate_holds_what_mixes_best_first_and_leaves_out_clashes_and_versions() {
        let l = lib();
        let picks = pick(&l[0], &l, 60.0 * 60.0);
        let names: Vec<&str> = picks.iter().map(|(t, _)| t.title.as_str()).collect();
        assert_eq!(names.first(), Some(&"Same Key"), "{names:?}");
        assert!(names.contains(&"Up One") && names.contains(&"Relative") && names.contains(&"Half Time"), "{names:?}");
        assert!(!names.contains(&"Too Slow"), "the tempo is too far: {names:?}");
        assert!(!names.contains(&"Seed (Radio Edit)"), "another version of the seed: {names:?}");
        assert!(!names.iter().any(|n| n.contains("Live at the Club")), "an hour-long mix: {names:?}");
        assert!(!names.contains(&"Jo - Same Key (Remix)"), "another upload of Same Key: {names:?}");
        // 10A is two steps from the seed but one from 9A: it comes in through Up One.
        let far = picks.iter().find(|(t, _)| t.title == "Two Steps").map(|(_, w)| w.clone());
        assert!(far.as_deref().is_some_and(|w| w.contains("9A→10A") && w.contains("Up One")), "{far:?}");
        let clash = names.iter().position(|n| *n == "Clash");
        assert!(clash.is_none() || clash == Some(names.len() - 1), "a clash comes last if at all: {names:?}");
    }

    #[test]
    fn a_crate_stops_once_it_lasts_long_enough() {
        let l = lib();
        // The seed (6 min) and one 5-minute track make 10 minutes.
        assert_eq!(pick(&l[0], &l, 600.0).len(), 1);
    }

    #[test]
    fn crates_are_made_added_to_renamed_and_never_replaced_unasked() {
        let mut e = Engine::default();
        e.execute("crate.create", &json!({"name": "Warm Up", "tracks": ["a.mp3", {"path": "b.mp3", "why": "8A"}, "a.mp3"]})).unwrap();
        let err = e.execute("crate.create", &json!({"name": "warm up", "tracks": []})).unwrap_err().to_string();
        assert!(err.contains("exists"), "{err}");
        let v = e.execute("crate.add", &json!({"name": "Warm Up", "tracks": ["b.mp3", "c.mp3"]})).unwrap();
        assert_eq!((v["added"].as_u64(), v["tracks"].as_u64()), (Some(1), Some(3)));
        e.execute("crate.remove", &json!({"name": "Warm Up", "tracks": ["a.mp3"]})).unwrap();
        e.execute("crate.rename", &json!({"name": "Warm Up", "to": "Opening"})).unwrap();
        let l = e.execute("crate.list", &json!({})).unwrap();
        assert_eq!(l["crates"][0]["name"], "Opening");
        assert_eq!(l["crates"][0]["tracks"], 2);
        e.execute("crate.delete", &json!({"name": "opening"})).unwrap();
        assert_eq!(e.execute("crate.list", &json!({})).unwrap()["crates"].as_array().map(Vec::len), Some(0));
    }

    #[test]
    fn crates_are_kept_in_their_file_and_a_broken_file_is_left_alone() {
        let dir = std::env::temp_dir().join(format!("djforge-crates-{}", std::process::id()));
        let _ = crate::io::make_dir(&dir);
        let file = dir.join("crates.json");
        let mut e = Engine::default();
        e.set_crates_file(file.clone());
        e.execute("crate.create", &json!({"name": "Peak", "tracks": ["x.mp3"], "made": "agent", "note": "for 1am"})).unwrap();
        let mut again = Engine::default();
        again.set_crates_file(file.clone());
        let l = again.execute("crate.list", &json!({})).unwrap();
        assert_eq!((l["crates"][0]["name"].as_str(), l["crates"][0]["made"].as_str()), (Some("Peak"), Some("agent")));
        // A file that isn't crates: nothing is written over it.
        crate::io::write_file_atomic(&file, b"not json").unwrap();
        let mut broken = Engine::default();
        broken.set_crates_file(file.clone());
        let err = broken.execute("crate.create", &json!({"name": "New"})).unwrap_err().to_string();
        assert!(err.contains("left as it is"), "{err}");
        assert_eq!(crate::io::read_text(&file).unwrap(), "not json");
        let _ = crate::io::remove_tree(&dir);
    }
}
