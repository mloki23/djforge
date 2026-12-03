//! The library browser's track previews: each track's waveform overview coloured by its sections
//! (as the decks find them: djforge's phrase analysis on mixforge's grid, the DJ's own edits
//! winning) and its cover art. The app asks for the rows it shows ([`Engine::preview_job`]) and
//! runs the jobs on threads of its own; a preview is kept in the preview cache
//! ([`Engine::set_preview_cache`], `%LOCALAPPDATA%\djforge\previews` in the app), so a track is
//! decoded once. Music files are only read.

use super::*;
use serde_json::json;
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;

/// Waveform points a preview has.
pub const PREVIEW_BINS: usize = 240;
/// The preview cache's format: a cached preview of another is made again.
const CACHE_VERSION: u64 = 1;
/// The rate a preview decodes at.
const RATE: u32 = 44_100;

/// A track's preview.
#[derive(Debug, Clone, PartialEq)]
pub struct Preview {
    pub duration_s: f64,
    /// The waveform's peaks, [`PREVIEW_BINS`] of them, 0–255.
    pub peaks: Vec<u8>,
    /// Its sections: (start, end) as fractions of the track, and the label.
    pub sections: Vec<(f32, f32, String)>,
    /// The cover art's image (JPEG or PNG, as the file holds it).
    pub cover: Option<Vec<u8>>,
}

/// What making a track's preview needs, taken from the engine: run it on any thread.
#[derive(Debug, Clone)]
pub struct PreviewJob {
    path: String,
    library: Option<PathBuf>,
    hotcues: Option<PathBuf>,
    cache: Option<PathBuf>,
    /// djforge's own grids (only kept ones are taken: a preview never analyses).
    grids: Option<PathBuf>,
}

impl Engine {
    /// Where track previews are kept (the app's preview cache). Without one, each is made anew.
    pub fn set_preview_cache(&mut self, dir: PathBuf) {
        self.preview_cache = Some(dir);
    }

    /// The job making the preview of the track at `path`.
    pub fn preview_job(&self, path: &str) -> PreviewJob {
        PreviewJob {
            path: path.to_string(),
            library: self.library.db().map(std::path::Path::to_path_buf),
            hotcues: self.hotcues.clone(),
            cache: self.preview_cache.clone(),
            grids: self.grid_cache.as_ref().map(|g| g.0.clone()),
        }
    }
}

/// Where the preview cache lives by default: `%LOCALAPPDATA%\djforge\previews` on Windows, else
/// `$XDG_CACHE_HOME/djforge/previews` (or `~/.cache/djforge/previews`).
pub fn default_cache() -> std::result::Result<PathBuf, String> {
    super::stems::default_root().map(|stems| stems.with_file_name("previews"))
}

impl PreviewJob {
    pub fn path(&self) -> &str {
        &self.path
    }

    /// The preview: from the cache when it is of the file as it is now, else made (decoded and
    /// analysed, which takes a second or two) and cached. `cancel` gives up early.
    pub fn run(&self, cancel: &AtomicBool) -> std::result::Result<Preview, String> {
        let stamp = crate::io::size_and_mtime(&self.path).ok_or_else(|| format!("{}: no such file", self.path))?;
        let is_mp3 = std::path::Path::new(&self.path).extension().and_then(|x| x.to_str()).is_some_and(|x| x.eq_ignore_ascii_case("mp3"));
        let cover = if is_mp3 {
            super::prep::tag_head(std::path::Path::new(&self.path)).ok().and_then(|h| soundcraft_audio_io::mp3tags::cover(&h))
        } else {
            None
        };
        let file = self.cache.as_ref().map(|dir| dir.join(format!("{:016x}.json", fnv(&super::library::path_key(&self.path)))));
        // mixforge's grid, which the sections are found on: a new analysis's makes a new preview.
        let grid = match self.library.as_deref().map(|db| super::library::analysis_for(db, &self.path, Some(stamp))) {
            Some(super::library::FromLibrary::Fresh(a)) => {
                super::dj::grid_of(&a).map_or_else(|| "none".to_string(), |(b, f)| format!("{b:.4} {f:.4}"))
            }
            _ => match self.grids.as_deref().and_then(|c| super::grids::kept_for(c, &self.path)).and_then(|a| a.grid) {
                Some(g) => format!("{:.4} {:.4} own", g.bpm, g.first_downbeat),
                None => "none".to_string(),
            },
        };
        let cached = file.as_ref().and_then(|f| self.cached(f, stamp, &grid));
        let (duration_s, peaks, mut sections) = match cached {
            Some(c) => c,
            None => {
                let made = self.make(cancel)?;
                if let Some(f) = &file {
                    self.keep(f, stamp, &grid, &made);
                }
                made
            }
        };
        // The DJ's own sections win, as on the decks.
        if let Some(own) = self.hotcues.as_deref().and_then(|s| super::hotcues::sections_at(s, &self.path, stamp)) {
            sections = fractions(&own, duration_s);
        }
        Ok(Preview { duration_s, peaks, sections, cover })
    }

    /// Decodes and analyses the file as a deck load does (without mixforge's sidecar: its library
    /// row or nothing), for its waveform and sections.
    fn make(&self, cancel: &AtomicBool) -> std::result::Result<(f64, Vec<u8>, Vec<(f32, f32, String)>), String> {
        let grids = self.grids.clone().map(|cache| super::grids::GridPlan { cache, analyse: false, beat_tracker: false, again: false });
        let plan =
            super::decks::LoadPlan { given: None, session_cues: None, library: self.library.clone(), hotcues: None, mik: None, stems: None, grids };
        let loaded = super::decks::read_track(&self.path, RATE, None, plan, cancel).map_err(|e| e.to_string())?;
        let t = &loaded.track;
        let frames = t.frames().max(1) as f64;
        let duration_s = frames / f64::from(RATE);
        let sections = t.sections.iter().map(|x| ((x.start / frames) as f32, (x.end / frames) as f32, x.label.clone())).collect();
        let chans: Vec<&[f32]> = (0..).map_while(|c| t.source.channel(c)).collect();
        Ok((duration_s, peaks(&chans), sections))
    }

    fn cached(&self, file: &std::path::Path, stamp: (u64, i64), grid: &str) -> Option<(f64, Vec<u8>, Vec<(f32, f32, String)>)> {
        let text = crate::file_access::unconfined(|| crate::io::read_text(file)).ok()?;
        let v: Value = serde_json::from_str(&text).ok()?;
        let same = v.get("v").and_then(Value::as_u64) == Some(CACHE_VERSION)
            && v.get("path").and_then(Value::as_str) == Some(super::library::path_key(&self.path).as_str())
            && v.get("size").and_then(Value::as_u64) == Some(stamp.0)
            && v.get("mtime").and_then(Value::as_i64) == Some(stamp.1)
            && v.get("grid").and_then(Value::as_str) == Some(grid);
        if !same {
            return None;
        }
        let duration = v.get("duration").and_then(Value::as_f64).filter(|d| d.is_finite() && *d > 0.0)?;
        let peaks: Vec<u8> = v.get("peaks")?.as_array()?.iter().map(|x| x.as_u64().and_then(|n| u8::try_from(n).ok())).collect::<Option<_>>()?;
        let sections = v
            .get("sections")?
            .as_array()?
            .iter()
            .map(|x| Some((x.get(0)?.as_f64()? as f32, x.get(1)?.as_f64()? as f32, x.get(2)?.as_str()?.to_string())))
            .collect::<Option<_>>()?;
        Some((duration, peaks, sections))
    }

    /// Keeps a preview in the cache (a failure only means it is made again next time).
    fn keep(&self, file: &std::path::Path, stamp: (u64, i64), grid: &str, made: &(f64, Vec<u8>, Vec<(f32, f32, String)>)) {
        let (duration, peaks, sections) = made;
        let v = json!({"v": CACHE_VERSION, "path": super::library::path_key(&self.path), "size": stamp.0, "mtime": stamp.1, "grid": grid,
            "duration": duration, "peaks": peaks, "sections": sections.iter().map(|(a, b, l)| json!([a, b, l])).collect::<Vec<_>>()});
        let written = crate::file_access::unconfined(|| {
            if let Some(dir) = file.parent() {
                crate::io::make_dir(dir)?;
            }
            crate::io::write_path(file, v.to_string())
        });
        if let Err(why) = written {
            log::warn!("{}: its preview couldn't be kept: {why}", self.path);
        }
    }
}

/// Sections in seconds as fractions of a track `duration` seconds long.
fn fractions(secs: &[(f64, f64, String)], duration: f64) -> Vec<(f32, f32, String)> {
    let d = duration.max(1e-9);
    secs.iter().map(|(a, b, l)| ((a / d).clamp(0.0, 1.0) as f32, (b / d).clamp(0.0, 1.0) as f32, l.clone())).filter(|(a, b, _)| b > a).collect()
}

/// The waveform's peaks: the loudest sample of each of [`PREVIEW_BINS`] stretches, the loudest
/// of the track 255.
fn peaks(channels: &[&[f32]]) -> Vec<u8> {
    let n = channels.iter().map(|c| c.len()).max().unwrap_or(0);
    let mut out = vec![0.0f32; PREVIEW_BINS];
    if n == 0 {
        return vec![0; PREVIEW_BINS];
    }
    for c in channels {
        for (i, x) in c.iter().enumerate() {
            let bin = (i * PREVIEW_BINS / n).min(PREVIEW_BINS - 1);
            if let Some(o) = out.get_mut(bin)
                && x.is_finite()
            {
                *o = o.max(x.abs());
            }
        }
    }
    let top = out.iter().copied().fold(0.0f32, f32::max).max(1e-6);
    out.iter().map(|x| (x / top * 255.0).round().clamp(0.0, 255.0) as u8).collect()
}

/// FNV-1a: the cache's file name for a path (the same on every run).
pub(crate) fn fnv(s: &str) -> u64 {
    s.bytes().fold(0xcbf2_9ce4_8422_2325u64, |h, b| (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3))
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn peaks_are_each_stretchs_loudest_scaled_to_the_tracks() {
        let mut c = vec![0.0f32; PREVIEW_BINS * 10];
        c[5] = -0.5;
        c[PREVIEW_BINS * 10 - 1] = 0.25;
        let p = peaks(&[&c]);
        assert_eq!(p.len(), PREVIEW_BINS);
        assert_eq!(p[0], 255);
        assert_eq!(p[PREVIEW_BINS - 1], 128);
        assert_eq!(p[1], 0);
        assert_eq!(peaks(&[]), vec![0; PREVIEW_BINS]);
    }

    #[test]
    fn a_preview_is_made_once_then_read_from_the_cache_until_the_file_changes() {
        let dir = std::env::temp_dir().join(format!("djforge-preview-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let wav = dir.join("t.wav");
        let tone: Vec<f32> = (0..44_100).map(|i| (i as f32 * 0.05).sin() * if i < 22_050 { 0.2 } else { 0.8 }).collect();
        let buf = soundcraft_audio_io::AudioBuffer { sample_rate: 44_100, channels: vec![tone] };
        let opts = soundcraft_audio_io::EncodeOptions {
            format: soundcraft_audio_io::FileFormat::Wav,
            bit_depth: soundcraft_audio_io::BitDepth::Float32,
            dither: false,
            bwf: None,
        };
        std::fs::write(&wav, soundcraft_audio_io::encode(&buf, &opts).unwrap()).unwrap();
        let mut e = Engine::default();
        e.set_preview_cache(dir.join("cache"));
        let job = e.preview_job(&wav.to_string_lossy());
        let p = job.run(&AtomicBool::new(false)).unwrap();
        assert!((p.duration_s - 1.0).abs() < 0.01, "{}", p.duration_s);
        assert_eq!(p.peaks.len(), PREVIEW_BINS);
        assert!(p.peaks[10] < p.peaks[PREVIEW_BINS - 10], "the louder half is taller");
        assert_eq!(p.cover, None);
        let cached: Vec<_> = std::fs::read_dir(dir.join("cache")).unwrap().collect();
        assert_eq!(cached.len(), 1);
        // From the cache: the same.
        assert_eq!(job.run(&AtomicBool::new(false)).unwrap(), p);
        // A cache of other audio (the file changed): made again.
        let file = cached.into_iter().next().unwrap().unwrap().path();
        let mut v: Value = serde_json::from_str(&std::fs::read_to_string(&file).unwrap()).unwrap();
        v["peaks"] = json!(vec![7; PREVIEW_BINS]);
        std::fs::write(&file, v.to_string()).unwrap();
        assert_eq!(job.run(&AtomicBool::new(false)).unwrap().peaks, vec![7; PREVIEW_BINS], "the cache is read");
        v["size"] = json!(1);
        std::fs::write(&file, v.to_string()).unwrap();
        assert_eq!(job.run(&AtomicBool::new(false)).unwrap(), p, "a stale cache is made again");
        assert!(job.clone().run(&AtomicBool::new(false)).is_ok());
        let gone = e.preview_job(&dir.join("gone.wav").to_string_lossy()).run(&AtomicBool::new(false));
        assert!(gone.unwrap_err().contains("no such file"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn sections_in_seconds_become_fractions_of_the_track() {
        let f = fractions(&[(0.0, 30.0, "intro".into()), (30.0, 60.0, "drop".into()), (60.0, 60.0, "empty".into())], 60.0);
        assert_eq!(f, vec![(0.0, 0.5, "intro".to_string()), (0.5, 1.0, "drop".to_string())]);
    }
}
