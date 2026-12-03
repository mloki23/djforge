//! djforge's own analysis of a track, for files mixforge hasn't analysed or can't (it isn't set
//! up): its beat grid ([`soundcraft_beats`]: the signal's analysis, guided by the beat_this beat
//! tracker when its model is found), key ([`soundcraft_dsp::tonal`]), loudness and energy level
//! ([`soundcraft_dsp::energy`]). It is kept in the grid cache (`%LOCALAPPDATA%\djforge\grids` in
//! the app) under the file's size and time, so each file is analysed once. Music files are only
//! read.

use serde_json::{Value, json};
use soundcraft_dsp::beatgrid::Grid;
use soundcraft_dsp::energy::Energy;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};

/// The cache's format and the analysis's version: a grid kept by another is made again.
const CACHE_VERSION: u64 = 2;

/// What a load or a preview may do for a grid of djforge's own.
#[derive(Debug, Clone)]
pub(crate) struct GridPlan {
    /// The grid cache.
    pub(crate) cache: PathBuf,
    /// Analyse a file with no grid kept (seconds of work), or only take a kept one.
    pub(crate) analyse: bool,
    /// The beat tracker may guide the analysis (when its model is found).
    pub(crate) beat_tracker: bool,
}

impl crate::Engine {
    /// Where djforge's own grids are kept: decks then analyse a file mixforge has no grid of,
    /// the beat tracker guiding the analysis when `beat_tracker` and its model is found.
    pub fn set_grid_cache(&mut self, dir: PathBuf, beat_tracker: bool) {
        self.grid_cache = Some((dir, beat_tracker));
    }
}

/// Where the grid cache lives by default: beside the stem cache (`%LOCALAPPDATA%\djforge\grids`).
pub fn default_cache() -> std::result::Result<PathBuf, String> {
    super::stems::default_root().map(|stems| stems.with_file_name("grids"))
}

/// The beat tracker, loaded the first time a grid is made (`None` when its model isn't found:
/// the analysis then runs on the signal alone).
#[cfg(not(target_arch = "wasm32"))]
fn model() -> Option<&'static soundcraft_beats::BeatModel> {
    static MODEL: OnceLock<Option<soundcraft_beats::BeatModel>> = OnceLock::new();
    MODEL
        .get_or_init(|| {
            let path = soundcraft_beats::find_model()?;
            match crate::file_access::unconfined(|| soundcraft_beats::BeatModel::load(&path).map_err(crate::EngineError::Io)) {
                Ok(m) => Some(m),
                Err(e) => {
                    log::warn!("the beat tracker couldn't be loaded: {e}");
                    None
                }
            }
        })
        .as_ref()
}

/// The cache file of the file at `path`.
fn file_of(cache: &Path, path: &str) -> PathBuf {
    cache.join(format!("{:016x}.json", super::library_preview::fnv(&super::library::path_key(path))))
}

/// djforge's analysis of a file: its grid, key, loudness and energy (each `None` when there
/// was none to find).
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Analysis {
    pub(crate) grid: Option<Grid>,
    /// Camelot, and how sure.
    pub(crate) key: Option<(String, f64)>,
    pub(crate) energy: Option<Energy>,
}

/// The analysis kept for `path` when it is of the file as it is now (`stamp`).
fn kept(cache: &Path, path: &str, stamp: (u64, i64)) -> Option<Analysis> {
    let text = crate::file_access::unconfined(|| crate::io::read_text(file_of(cache, path))).ok()?;
    let v: Value = serde_json::from_str(&text).ok()?;
    let same = v.get("v").and_then(Value::as_u64) == Some(CACHE_VERSION)
        && v.get("path").and_then(Value::as_str) == Some(super::library::path_key(path).as_str())
        && v.get("size").and_then(Value::as_u64) == Some(stamp.0)
        && v.get("mtime").and_then(Value::as_i64) == Some(stamp.1);
    if !same {
        return None;
    }
    let num = |o: &Value, k: &str| o.get(k).and_then(Value::as_f64).filter(|x| x.is_finite());
    let grid = v.get("grid").filter(|g| g.is_object()).and_then(|g| {
        Some(Grid {
            bpm: num(g, "bpm").filter(|b| *b > 0.0)?,
            first_downbeat: num(g, "first_downbeat")?,
            drift_ms: num(g, "drift_ms"),
            steady: g.get("steady").and_then(Value::as_bool).unwrap_or(false),
            downbeat_confidence: num(g, "downbeat_confidence").unwrap_or(0.0),
            audio_start: num(g, "audio_start").unwrap_or(0.0),
            audio_end: num(g, "audio_end").unwrap_or(0.0),
            duration: num(g, "duration").unwrap_or(0.0),
        })
    });
    let key = v.get("key").and_then(Value::as_str).and_then(soundcraft_model::camelot_of).map(|k| (k, num(&v, "key_confidence").unwrap_or(0.0)));
    let energy = v.get("energy").filter(|e| e.is_object()).and_then(|e| {
        Some(Energy {
            level: e.get("level").and_then(Value::as_u64).and_then(|l| u8::try_from(l).ok()).filter(|l| (1..=10).contains(l))?,
            lufs: num(e, "lufs")?,
            loud_lufs: num(e, "loud_lufs")?,
            brightness: num(e, "brightness").unwrap_or(0.0),
        })
    });
    Some(Analysis { grid, key, energy })
}

/// Keeps an analysis (a failure only means it is made again next time).
fn keep(cache: &Path, path: &str, stamp: (u64, i64), a: &Analysis, guided: bool) {
    let file = file_of(cache, path);
    let grid = a.grid.as_ref().map(|g| {
        json!({"bpm": g.bpm, "first_downbeat": g.first_downbeat, "drift_ms": g.drift_ms, "steady": g.steady,
            "downbeat_confidence": g.downbeat_confidence, "audio_start": g.audio_start, "audio_end": g.audio_end, "duration": g.duration})
    });
    let energy = a.energy.map(|e| json!({"level": e.level, "lufs": e.lufs, "loud_lufs": e.loud_lufs, "brightness": e.brightness}));
    let v = json!({"v": CACHE_VERSION, "path": super::library::path_key(path), "size": stamp.0, "mtime": stamp.1, "guided": guided,
        "grid": grid, "key": a.key.as_ref().map(|k| &k.0), "key_confidence": a.key.as_ref().map(|k| k.1), "energy": energy});
    let written = crate::file_access::unconfined(|| {
        if let Some(dir) = file.parent() {
            crate::io::make_dir(dir)?;
        }
        crate::io::write_path(&file, v.to_string())
    });
    if let Err(why) = written {
        log::warn!("{path}: its analysis couldn't be kept: {why}");
    }
}

/// djforge's analysis of the file at `path` (its audio `channels` at `rate`, on the gapless
/// timeline): the kept one, else (when the plan allows) made and kept. `None`: none kept and
/// none to be made, or nothing found (too little audio), or cancelled.
pub(crate) fn analysis_for(
    plan: &GridPlan,
    path: &str,
    stamp: Option<(u64, i64)>,
    channels: &[Vec<f32>],
    rate: f64,
    cancel: &AtomicBool,
) -> Option<Analysis> {
    if let Some(a) = stamp.and_then(|s| kept(&plan.cache, path, s)) {
        return Some(a);
    }
    if !plan.analyse {
        return None;
    }
    let n = channels.iter().map(Vec::len).max().unwrap_or(0);
    let ch = channels.len().max(1) as f32;
    let mono: Vec<f32> = (0..n).map(|i| channels.iter().map(|c| c.get(i).copied().unwrap_or(0.0)).sum::<f32>() / ch).collect();
    let stop = || cancel.load(Ordering::Relaxed);
    #[cfg(not(target_arch = "wasm32"))]
    let (grid, guided) = {
        let model = if plan.beat_tracker { model() } else { None };
        (soundcraft_beats::analyse(model, &mono, rate, &stop), model.is_some())
    };
    #[cfg(target_arch = "wasm32")]
    let (grid, guided) = (soundcraft_dsp::beatgrid::analyse(&mono, rate, &stop), false);
    if stop() {
        return None;
    }
    let key = soundcraft_dsp::tonal::key(&mono, rate, &stop).map(|k| (k.key.camelot(), k.confidence));
    drop(mono);
    let chans: Vec<&[f32]> = channels.iter().map(Vec::as_slice).collect();
    let energy = soundcraft_dsp::energy::measure(&chans, rate, grid.as_ref().map(|g| g.bpm), &stop);
    if stop() || (grid.is_none() && key.is_none() && energy.is_none()) {
        return None;
    }
    let a = Analysis { grid, key, energy };
    if let Some(s) = stamp {
        keep(&plan.cache, path, s, &a, guided);
    }
    Some(a)
}

/// The analysis kept for the file at `path` as it is now, without analysing it.
pub(crate) fn kept_for(cache: &Path, path: &str) -> Option<Analysis> {
    kept(cache, path, crate::io::size_and_mtime(path)?)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn a_kept_grid_is_taken_only_for_the_file_as_it_was() {
        let dir = std::env::temp_dir().join(format!("djforge-grids-{}", std::process::id()));
        let g = Grid {
            bpm: 140.0,
            first_downbeat: 0.25,
            drift_ms: Some(3.0),
            steady: true,
            downbeat_confidence: 0.8,
            audio_start: 0.1,
            audio_end: 300.0,
            duration: 301.0,
        };
        let a = Analysis {
            grid: Some(g),
            key: Some(("8A".into(), 0.12)),
            energy: Some(Energy { level: 7, lufs: -12.5, loud_lufs: -10.0, brightness: 0.04 }),
        };
        keep(&dir, "C:\\Music\\a.mp3", (10, 20), &a, true);
        assert_eq!(kept(&dir, "c:/music/A.mp3", (10, 20)), Some(a.clone()), "any spelling of the path");
        assert_eq!(kept(&dir, "C:\\Music\\a.mp3", (11, 20)), None, "the file changed");
        let plan = GridPlan { cache: dir.clone(), analyse: false, beat_tracker: false };
        assert_eq!(analysis_for(&plan, "C:\\Music\\a.mp3", Some((10, 20)), &[], 44_100.0, &AtomicBool::new(false)), Some(a));
        assert_eq!(analysis_for(&plan, "C:\\Music\\b.mp3", Some((10, 20)), &[], 44_100.0, &AtomicBool::new(false)), None, "none kept, none made");
        // A beatless file: its key and energy are kept without a grid.
        let quiet = Analysis { grid: None, key: Some(("5A".into(), 0.2)), energy: None };
        keep(&dir, "C:\\Music\\pad.wav", (1, 2), &quiet, false);
        assert_eq!(kept(&dir, "C:\\Music\\pad.wav", (1, 2)), Some(quiet));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
