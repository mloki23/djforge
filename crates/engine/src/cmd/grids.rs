//! djforge's own beat grids ([`soundcraft_beats`]: the signal's analysis, guided by the beat_this
//! beat tracker when its model is found), for files mixforge hasn't analysed or can't (it isn't
//! set up). A grid is kept in the grid cache (`%LOCALAPPDATA%\djforge\grids` in the app) under
//! the file's size and time, so each file is analysed once. Music files are only read.

use serde_json::{Value, json};
use soundcraft_dsp::beatgrid::Grid;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};

/// The cache's format and the analysis's version: a grid kept by another is made again.
const CACHE_VERSION: u64 = 1;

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

/// The grid kept for `path` when it is of the file as it is now (`stamp`).
fn kept(cache: &Path, path: &str, stamp: (u64, i64)) -> Option<Grid> {
    let text = crate::file_access::unconfined(|| crate::io::read_text(file_of(cache, path))).ok()?;
    let v: Value = serde_json::from_str(&text).ok()?;
    let same = v.get("v").and_then(Value::as_u64) == Some(CACHE_VERSION)
        && v.get("path").and_then(Value::as_str) == Some(super::library::path_key(path).as_str())
        && v.get("size").and_then(Value::as_u64) == Some(stamp.0)
        && v.get("mtime").and_then(Value::as_i64) == Some(stamp.1);
    if !same {
        return None;
    }
    let f = |k: &str| v.get(k).and_then(Value::as_f64).filter(|x| x.is_finite());
    Some(Grid {
        bpm: f("bpm").filter(|b| *b > 0.0)?,
        first_downbeat: f("first_downbeat")?,
        drift_ms: f("drift_ms"),
        steady: v.get("steady").and_then(Value::as_bool).unwrap_or(false),
        downbeat_confidence: f("downbeat_confidence").unwrap_or(0.0),
        audio_start: f("audio_start").unwrap_or(0.0),
        audio_end: f("audio_end").unwrap_or(0.0),
        duration: f("duration").unwrap_or(0.0),
    })
}

/// Keeps a grid (a failure only means it is made again next time).
fn keep(cache: &Path, path: &str, stamp: (u64, i64), g: &Grid, guided: bool) {
    let file = file_of(cache, path);
    let v = json!({"v": CACHE_VERSION, "path": super::library::path_key(path), "size": stamp.0, "mtime": stamp.1, "guided": guided,
        "bpm": g.bpm, "first_downbeat": g.first_downbeat, "drift_ms": g.drift_ms, "steady": g.steady,
        "downbeat_confidence": g.downbeat_confidence, "audio_start": g.audio_start, "audio_end": g.audio_end, "duration": g.duration});
    let written = crate::file_access::unconfined(|| {
        if let Some(dir) = file.parent() {
            crate::io::make_dir(dir)?;
        }
        crate::io::write_path(&file, v.to_string())
    });
    if let Err(why) = written {
        log::warn!("{path}: its grid couldn't be kept: {why}");
    }
}

/// The grid of the file at `path` (its audio `channels` at `rate`, on the gapless timeline): the
/// kept one, else (when the plan allows) analysed and kept. `None`: no grid to find, or none kept
/// and none to be made.
pub(crate) fn grid_for(
    plan: &GridPlan,
    path: &str,
    stamp: Option<(u64, i64)>,
    channels: &[Vec<f32>],
    rate: f64,
    cancel: &AtomicBool,
) -> Option<Grid> {
    if let Some(g) = stamp.and_then(|s| kept(&plan.cache, path, s)) {
        return Some(g);
    }
    if !plan.analyse {
        return None;
    }
    let n = channels.iter().map(Vec::len).max().unwrap_or(0);
    let ch = channels.len().max(1) as f32;
    let mono: Vec<f32> = (0..n).map(|i| channels.iter().map(|c| c.get(i).copied().unwrap_or(0.0)).sum::<f32>() / ch).collect();
    let stop = || cancel.load(Ordering::Relaxed);
    #[cfg(not(target_arch = "wasm32"))]
    let (g, guided) = {
        let model = if plan.beat_tracker { model() } else { None };
        (soundcraft_beats::analyse(model, &mono, rate, &stop)?, model.is_some())
    };
    #[cfg(target_arch = "wasm32")]
    let (g, guided) = (soundcraft_dsp::beatgrid::analyse(&mono, rate, &stop)?, false);
    if let Some(s) = stamp {
        keep(&plan.cache, path, s, &g, guided);
    }
    Some(g)
}

/// The grid kept for the file at `path` as it is now, without analysing it.
pub(crate) fn kept_for(cache: &Path, path: &str) -> Option<Grid> {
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
        keep(&dir, "C:\\Music\\a.mp3", (10, 20), &g, true);
        assert_eq!(kept(&dir, "c:/music/A.mp3", (10, 20)), Some(g.clone()), "any spelling of the path");
        assert_eq!(kept(&dir, "C:\\Music\\a.mp3", (11, 20)), None, "the file changed");
        let plan = GridPlan { cache: dir.clone(), analyse: false, beat_tracker: false };
        assert_eq!(grid_for(&plan, "C:\\Music\\a.mp3", Some((10, 20)), &[], 44_100.0, &AtomicBool::new(false)), Some(g));
        assert_eq!(grid_for(&plan, "C:\\Music\\b.mp3", Some((10, 20)), &[], 44_100.0, &AtomicBool::new(false)), None, "none kept, none made");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
