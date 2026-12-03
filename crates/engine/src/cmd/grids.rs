//! djforge's analysis of a track: its beat grid ([`soundcraft_beats`]: the signal's analysis, guided by the beat_this beat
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
    /// Analyse even a file with an analysis kept.
    pub(crate) again: bool,
}

impl crate::Engine {
    /// Where djforge's grids are kept: decks then analyse a file with no grid kept, the beat
    /// tracker guiding the analysis when `beat_tracker` and its model is found.
    pub fn set_grid_cache(&mut self, dir: PathBuf, beat_tracker: bool) {
        self.library.set_own(dir.clone());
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
    /// The sections (intro, buildup, drop, groove, breakdown, outro), each its first bar counted
    /// from the first downbeat; `None` in an analysis kept before sections were.
    pub(crate) sections: Option<Vec<(i64, String)>>,
}

/// The sections of `channels` (at `rate` Hz) on `grid`, each its first bar counted from the
/// first downbeat ([`soundcraft_dsp::structure`]).
pub(crate) fn bar_sections(channels: &[&[f32]], rate: f64, grid: &Grid) -> Vec<(i64, String)> {
    let bar = 240.0 / grid.bpm * rate;
    let first = grid.first_downbeat * rate;
    soundcraft_dsp::structure::sections(channels, rate, first, bar)
        .into_iter()
        .map(|x| (((x.start - first) / bar).round() as i64, x.label.to_string()))
        .collect()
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
    let sections = v
        .get("sections")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(|x| Some((x.get(0)?.as_i64()?, x.get(1)?.as_str()?.to_string()))).collect::<Vec<_>>());
    Some(Analysis { grid, key, energy, sections })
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
        "grid": grid, "key": a.key.as_ref().map(|k| &k.0), "key_confidence": a.key.as_ref().map(|k| k.1), "energy": energy,
        "sections": a.sections.as_ref().map(|x| x.iter().map(|(b, l)| json!([b, l])).collect::<Vec<_>>())});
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

/// Keeps a made-up analysis of the file at `path` in the grid cache `cache`, as if djforge had
/// made it: a steady grid of `bpm` from `first_downbeat` over `duration` seconds, Camelot `key`,
/// energy `level` and `sections` (first bar from the first downbeat, label). For tests that need
/// an analysed library without analysing; only the cache is written. False when the file isn't
/// there.
#[doc(hidden)]
#[allow(clippy::too_many_arguments)]
pub fn keep_made_up(
    cache: &Path,
    path: &str,
    bpm: f64,
    first_downbeat: f64,
    duration: f64,
    key: Option<&str>,
    level: Option<u8>,
    sections: &[(i64, &str)],
) -> bool {
    let Some(stamp) = crate::io::size_and_mtime(path) else { return false };
    let grid = Grid {
        bpm,
        first_downbeat,
        drift_ms: Some(0.0),
        steady: true,
        downbeat_confidence: 1.0,
        audio_start: first_downbeat,
        audio_end: duration,
        duration,
    };
    let energy = level.map(|level| Energy { level, lufs: -9.0, loud_lufs: -7.0, brightness: 0.2 });
    let a = Analysis {
        grid: Some(grid),
        key: key.map(|k| (k.to_string(), 0.9)),
        energy,
        sections: Some(sections.iter().map(|(b, l)| (*b, (*l).to_string())).collect()),
    };
    keep(cache, path, stamp, &a, false);
    true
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
    if !plan.again
        && let Some(a) = stamp.and_then(|s| kept(&plan.cache, path, s))
    {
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
    let sections = grid.as_ref().map(|g| bar_sections(&chans, rate, g));
    let a = Analysis { grid, key, energy, sections };
    if let Some(s) = stamp {
        keep(&plan.cache, path, s, &a, guided);
    }
    Some(a)
}

/// The analysis kept for the file at `path` as it is now, without analysing it.
pub(crate) fn kept_for(cache: &Path, path: &str) -> Option<Analysis> {
    kept(cache, path, crate::io::size_and_mtime(path)?)
}

/// Files longer than this (s) are DJ mixes or recordings: the analysis leaves them out (an hour
/// decoded is over a gigabyte).
const LONG_S: f64 = soundcraft_dsp::beatgrid::LONG_RECORDING_S;
/// Files analysed side by side (each runs the beat tracker on threads of its own).
const WORKERS: usize = 2;

/// Adds `sections` to the analysis kept for `path` (a failure only means they are found again).
fn add_sections(cache: &Path, path: &str, sections: &[(i64, String)]) {
    let file = file_of(cache, path);
    let written = crate::file_access::unconfined(|| {
        let mut v: Value = serde_json::from_str(&crate::io::read_text(&file)?).map_err(|e| crate::EngineError::Io(e.to_string()))?;
        if let Some(o) = v.as_object_mut() {
            o.insert("sections".into(), json!(sections.iter().map(|(b, l)| json!([b, l])).collect::<Vec<_>>()));
        }
        crate::io::write_path(&file, v.to_string())
    });
    if let Err(why) = written {
        log::warn!("{path}: its sections couldn't be kept: {why}");
    }
}

/// The file's analysis: the kept one (unless the plan says again), else made and kept.
/// `Ok(None)`: left out (a long recording); `Err` why it couldn't be analysed.
pub(crate) fn analysis_of_file(plan: &GridPlan, path: &str, cancel: &AtomicBool) -> Result<Option<Analysis>, String> {
    let stamp = crate::io::size_and_mtime(path).ok_or("no such file")?;
    let mut earlier = None;
    if !plan.again
        && let Some(a) = kept(&plan.cache, path, stamp)
    {
        if a.sections.is_some() || a.grid.is_none() {
            return Ok(Some(a));
        }
        earlier = Some(a);
    }
    let bytes = crate::io::read_file(path).map_err(|e| e.to_string())?;
    let name = Path::new(path).file_name().and_then(|n| n.to_str()).unwrap_or("audio");
    let ext = Path::new(path).extension().and_then(|x| x.to_str()).map(str::to_ascii_lowercase);
    if soundcraft_audio_io::probe(&bytes, ext.as_deref()).is_ok_and(|i| i.duration_secs() > LONG_S) {
        return Ok(None);
    }
    const RATE: u32 = 44_100;
    let decoded = crate::io::decode_import_as(name, &bytes, RATE, false).map_err(|e| e.to_string())?;
    drop(bytes);
    let (buf, _) = decoded.into_parts();
    // Kept before sections were: only its sections are added (to the kept file, as it was).
    if let Some(mut a) = earlier {
        let chans: Vec<&[f32]> = buf.channels.iter().map(Vec::as_slice).collect();
        let found = a.grid.as_ref().map(|g| bar_sections(&chans, f64::from(RATE), g)).unwrap_or_default();
        add_sections(&plan.cache, path, &found);
        a.sections = Some(found);
        return Ok(Some(a));
    }
    analysis_for(plan, path, Some(stamp), &buf.channels, f64::from(RATE), cancel).map(Some).ok_or_else(|| "nothing to analyse in it".to_string())
}

/// djforge's analysis as prep, the decks, Session view slots and `dj.analyze` take it, kept in
/// the grid cache at `cache`: `{path, bpm, first_downbeat, steady, camelot, key, key_confidence,
/// energy, lufs, duration}`. Its times count an MP3's priming (the encoder's delay a gapless
/// decoder drops), as Rekordbox and the session's warp maps read the file; the decks take it off
/// again. Only the app's entry points make one (tests give a fake), so no test writes the app's
/// cache.
pub fn own_analysis(cache: PathBuf, beat_tracker: bool) -> super::prep::Analyse {
    std::sync::Arc::new(move |path: &str, stop: &dyn Fn() -> bool| {
        if stop() {
            return Err(super::dj::STOPPED.to_string());
        }
        let plan = GridPlan { cache: cache.clone(), analyse: true, beat_tracker, again: false };
        let a = analysis_of_file(&plan, path, &AtomicBool::new(false))?.ok_or("over 15 minutes long (a DJ mix): left out of the analysis")?;
        if stop() {
            return Err(super::dj::STOPPED.to_string());
        }
        let is_mp3 = Path::new(path).extension().and_then(|x| x.to_str()).is_some_and(|x| x.eq_ignore_ascii_case("mp3"));
        let priming = if is_mp3 {
            crate::io::read_head(Path::new(path), 1 << 20)
                .ok()
                .and_then(|h| soundcraft_audio_io::mp3gain::gapless_priming(&h))
                .filter(|(_, r)| *r > 0)
                .map_or(0.0, |(n, r)| f64::from(n) / f64::from(r))
        } else {
            0.0
        };
        let mut v = analysis_value(&a, priming).ok_or("no beat grid found")?;
        if let Some(o) = v.as_object_mut() {
            o.insert("path".into(), json!(path));
        }
        Ok(v)
    })
}

/// Analysis `a` as JSON, its times `shift` seconds later: `{bpm, first_downbeat, audio_end,
/// steady, camelot, key, key_confidence, energy, lufs, duration, sections: [{bar, label}]}`;
/// `None` without a grid.
pub(crate) fn analysis_value(a: &Analysis, shift: f64) -> Option<Value> {
    let g = a.grid.as_ref()?;
    let key = a.key.as_ref().map(|k| &k.0);
    let sections: Vec<Value> = a.sections.iter().flatten().map(|(bar, label)| json!({"bar": bar, "label": label})).collect();
    Some(json!({"bpm": g.bpm, "first_downbeat": g.first_downbeat + shift, "audio_end": g.audio_end + shift, "steady": g.steady,
        "camelot": key, "key": key, "key_confidence": a.key.as_ref().map(|k| k.1), "energy": a.energy.map(|e| e.level),
        "lufs": a.energy.map(|e| e.lufs), "duration": g.duration, "sections": sections}))
}

/// One file's analysis for the job: `Ok(Some(row))` analysed (or kept already), `Ok(None)` left
/// out (a long recording), `Err` why it couldn't be.
fn analyse_file(plan: &GridPlan, path: &str, cancel: &AtomicBool) -> Result<Option<Value>, String> {
    Ok(analysis_of_file(plan, path, cancel)?.map(|a| {
        json!({"path": path, "bpm": a.grid.as_ref().map(|g| g.bpm), "first_downbeat": a.grid.as_ref().map(|g| g.first_downbeat),
            "steady": a.grid.as_ref().map(|g| g.steady), "key": a.key.as_ref().map(|k| &k.0), "energy": a.energy.map(|e| e.level),
            "lufs": a.energy.map(|e| e.lufs)})
    }))
}

/// Analyses `paths` with djforge's own analysis, [`WORKERS`] at a time: the job's progress
/// {stage, done, total, current, failed}, its result {analysed, left_out (long recordings),
/// failed: [{path, error}], tracks: [{path, bpm, first_downbeat, steady, key, energy, lufs}]}.
pub(crate) fn analyse_job(ctx: &super::jobs::JobCtx, plan: &GridPlan, paths: &[String]) -> crate::Result<Value> {
    let total = paths.len();
    let next = std::sync::atomic::AtomicUsize::new(0);
    let done = std::sync::atomic::AtomicUsize::new(0);
    let out: std::sync::Mutex<(Vec<Value>, Vec<Value>, Vec<String>)> = std::sync::Mutex::new((Vec::new(), Vec::new(), Vec::new()));
    let say = |current: &str| {
        let failed = out.lock().map_or(0, |o| o.1.len());
        ctx.progress(json!({"stage": "analysing", "done": done.load(Ordering::Relaxed), "total": total, "current": current, "failed": failed}));
    };
    say("");
    std::thread::scope(|s| {
        for _ in 0..WORKERS.min(total) {
            s.spawn(|| {
                loop {
                    if ctx.cancelled() {
                        return;
                    }
                    let i = next.fetch_add(1, Ordering::Relaxed);
                    let Some(path) = paths.get(i) else { return };
                    let name = Path::new(path).file_name().map_or_else(|| path.clone(), |n| n.to_string_lossy().into_owned());
                    say(&name);
                    let r = analyse_file(plan, path, ctx.cancel_flag());
                    if ctx.cancelled() {
                        return;
                    }
                    if let Ok(mut o) = out.lock() {
                        match r {
                            Ok(Some(row)) => o.0.push(row),
                            Ok(None) => o.2.push(path.clone()),
                            Err(error) => o.1.push(json!({"path": path, "error": error})),
                        }
                    }
                    done.fetch_add(1, Ordering::Relaxed);
                    say(&name);
                }
            });
        }
    });
    if ctx.cancelled() {
        return Err(crate::EngineError::Io("cancelled".into()));
    }
    let (tracks, failed, left_out) = out.into_inner().unwrap_or_default();
    Ok(json!({"analysed": tracks.len(), "left_out": left_out, "failed": failed, "tracks": tracks}))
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
            sections: Some(vec![(0, "intro".into()), (16, "drop".into())]),
        };
        keep(&dir, "C:\\Music\\a.mp3", (10, 20), &a, true);
        assert_eq!(kept(&dir, "c:/music/A.mp3", (10, 20)), Some(a.clone()), "any spelling of the path");
        assert_eq!(kept(&dir, "C:\\Music\\a.mp3", (11, 20)), None, "the file changed");
        let plan = GridPlan { cache: dir.clone(), analyse: false, beat_tracker: false, again: false };
        assert_eq!(analysis_for(&plan, "C:\\Music\\a.mp3", Some((10, 20)), &[], 44_100.0, &AtomicBool::new(false)), Some(a));
        assert_eq!(analysis_for(&plan, "C:\\Music\\b.mp3", Some((10, 20)), &[], 44_100.0, &AtomicBool::new(false)), None, "none kept, none made");
        // A beatless file: its key and energy are kept without a grid.
        let quiet = Analysis { grid: None, key: Some(("5A".into(), 0.2)), energy: None, sections: None };
        keep(&dir, "C:\\Music\\pad.wav", (1, 2), &quiet, false);
        assert_eq!(kept(&dir, "C:\\Music\\pad.wav", (1, 2)), Some(quiet));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
