#![deny(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::unimplemented, clippy::todo, clippy::unreachable)]
//! Beat grids for the decks and the library: [`soundcraft_dsp::beatgrid`]'s analysis, guided by
//! beat_this (Foscarin, Schlüter and Widmer, ISMIR 2024; CPJKU, MIT licence, code and weights), a
//! neural network that hears which pulse is the beat and where bars start.
//!
//! The network runs here in pure Rust ([tract]) from its ONNX export (`beat_this.onnx`, made
//! from the published `final0` checkpoint by `tools/beat_model/export.py`). It hears 30 seconds at
//! a time, so a few spans across the track are heard, side by side on threads: enough to choose
//! the beat and the bars, as the grid itself is fitted to the kicks. Without the model the
//! analysis runs on the signal alone.
//!
//! The network's input is its own log-mel spectrogram, made here as torchaudio makes it: 22 050
//! Hz, a 1024-point FFT every 441 samples (50 frames a second, centred, the ends reflected),
//! magnitudes over √1024, 128 mel bands (Slaney's scale, 30 Hz to 11 kHz, triangles unscaled),
//! then ln(1 + 1000 × band).

use soundcraft_dsp::beatgrid::{self, Grid, Guide};
use std::path::{Path, PathBuf};
use tract_onnx::prelude::*;

/// The network's sample rate, frames a second, and frames heard at once.
const RATE: f64 = 22_050.0;
const HOP: usize = 441;
const FPS: f64 = 50.0;
const N_FFT: usize = 1024;
pub const N_MELS: usize = 128;
const CHUNK: usize = 1500;
/// Frames at each end of a chunk the network wasn't trained to answer for.
const BORDER: usize = 6;
/// Spans heard across a track, at most. Four kept the grids as good as the network on more
/// (two lost 5 of 161 tracks' beats and 10 bars' starts against a reference grid).
const SPANS: usize = 4;
/// beat_this's beats sit this far before the kicks' attacks (s; measured on a DJ's library).
const LEAD_S: f64 = -0.035;
/// The model's file name.
pub const MODEL_FILE: &str = "beat_this.onnx";

/// The loaded network.
pub struct BeatModel {
    plan: std::sync::Arc<TypedSimplePlan>,
}

impl std::fmt::Debug for BeatModel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("BeatModel")
    }
}

impl BeatModel {
    /// Loads and readies the network at `path` (a chunk of [`CHUNK`] frames at a time).
    pub fn load(path: &Path) -> Result<BeatModel, String> {
        let why = |e: TractError| format!("{}: {e}", path.display());
        let plan = tract_onnx::onnx()
            .model_for_path(path)
            .map_err(why)?
            .with_input_fact(0, f32::fact([1, CHUNK, N_MELS]).into())
            .map_err(why)?
            .into_optimized()
            .map_err(why)?
            .into_runnable()
            .map_err(why)?;
        Ok(BeatModel { plan })
    }

    /// The beat and downbeat logits of a chunk of 1500 spectrogram frames ([`log_mel`]'s; fewer are
    /// padded with silence).
    pub fn run(&self, frames: &[[f32; N_MELS]]) -> Result<(Vec<f32>, Vec<f32>), String> {
        let mut flat = Vec::with_capacity(CHUNK * N_MELS);
        for t in 0..CHUNK {
            flat.extend_from_slice(frames.get(t).unwrap_or(&[0.0; N_MELS]));
        }
        let input = tract_ndarray::Array3::from_shape_vec((1, CHUNK, N_MELS), flat).map_err(|e| e.to_string())?;
        let out = self.plan.run(tvec!(input.into_tensor().into())).map_err(|e| e.to_string())?;
        let take = |i: usize| -> Result<Vec<f32>, String> {
            let t = out.get(i).ok_or("the network gave too few outputs")?;
            Ok(t.to_plain_array_view::<f32>().map_err(|e| e.to_string())?.iter().copied().collect())
        };
        Ok((take(0)?, take(1)?))
    }
}

/// Where the model is: `$DJFORGE_BEAT_MODEL`, else `models/beat_this.onnx` beside the program,
/// else in `%LOCALAPPDATA%\djforge\models` (`$XDG_DATA_HOME/djforge/models`, `~/.local/share`, or
/// `~/Library/Application Support` on a Mac). `None` when it is nowhere.
pub fn find_model() -> Option<PathBuf> {
    let var = |n: &str| std::env::var_os(n).filter(|v| !v.is_empty()).map(PathBuf::from);
    let mut places: Vec<PathBuf> = Vec::new();
    places.extend(var("DJFORGE_BEAT_MODEL"));
    if let Some(dir) = std::env::current_exe().ok().as_deref().and_then(Path::parent) {
        places.push(dir.join("models").join(MODEL_FILE));
    }
    let data = if cfg!(windows) {
        var("LOCALAPPDATA")
    } else if cfg!(target_os = "macos") {
        var("HOME").map(|h| h.join("Library").join("Application Support"))
    } else {
        var("XDG_DATA_HOME").or_else(|| var("HOME").map(|h| h.join(".local").join("share")))
    };
    places.extend(data.map(|d| d.join("djforge").join("models").join(MODEL_FILE)));
    places.into_iter().find(|p| p.is_file())
}

/// The grid of `mono` at `rate` Hz: guided by the network when `model` is given and it hears
/// beats, else from the signal alone. `None` for too little audio, no beat, or when `cancel`
/// says stop.
///
/// Both run on one copy of the audio at 22 050 Hz (all either needs: kicks are timed to 45 µs).
pub fn analyse(model: Option<&BeatModel>, mono: &[f32], rate: f64, cancel: &dyn Fn() -> bool) -> Option<Grid> {
    let y = at_network_rate(mono, rate)?;
    let guide = model.and_then(|m| match heard_at_rate(m, &y, cancel) {
        Ok(h) => Some(h),
        Err(e) => {
            log::warn!("beat tracker: {e}");
            None
        }
    });
    beatgrid::analyse_guided(&y, RATE, guide.as_ref().map(|g| g as &dyn Guide), cancel)
}

/// `mono` at `rate` brought to the network's 22 050 Hz: low-passed at 10.5 kHz (an eighth-order
/// Butterworth, the mel bands stop at 11 kHz) and read between samples. Quick (a fraction of a
/// second for a track), where an audio-grade resampler takes seconds; `None` for a bad rate.
pub fn at_network_rate(mono: &[f32], rate: f64) -> Option<Vec<f32>> {
    if !(rate.is_finite() && rate >= 4000.0) {
        return None;
    }
    let clean = |v: &f32| if v.is_finite() { *v } else { 0.0 };
    if (rate - RATE).abs() < 0.5 {
        return Some(mono.iter().map(clean).collect());
    }
    let mut x: Vec<f32> = mono.iter().map(clean).collect();
    if rate > RATE {
        let cut = 10_500.0f64.min(0.45 * rate);
        for q in [0.509_795_6, 0.601_344_9, 0.899_976_1, 2.562_915_4] {
            low_pass(&mut x, cut, q, rate);
        }
    }
    let step = rate / RATE;
    let n = (x.len() as f64 * RATE / rate).round() as usize;
    Some(
        (0..n)
            .map(|i| {
                let t = i as f64 * step;
                let i0 = t.floor() as usize;
                let f = (t - i0 as f64) as f32;
                let a = x.get(i0).copied().unwrap_or(0.0);
                let b = x.get(i0 + 1).copied().unwrap_or(a);
                a + (b - a) * f
            })
            .collect(),
    )
}

/// One RBJ low-pass section at `freq` with quality `q`, in place.
fn low_pass(x: &mut [f32], freq: f64, q: f64, rate: f64) {
    let w = std::f64::consts::TAU * freq / rate;
    let (cw, alpha) = (w.cos(), w.sin() / (2.0 * q));
    let a0 = 1.0 + alpha;
    let (b0, b1, b2, a1, a2) = ((1.0 - cw) / 2.0 / a0, (1.0 - cw) / a0, (1.0 - cw) / 2.0 / a0, -2.0 * cw / a0, (1.0 - alpha) / a0);
    let (mut x1, mut x2, mut y1, mut y2) = (0.0f64, 0.0f64, 0.0f64, 0.0f64);
    for v in x.iter_mut() {
        let xi = f64::from(*v);
        let yi = b0 * xi + b1 * x1 + b2 * x2 - a1 * y1 - a2 * y2;
        (x2, x1, y2, y1) = (x1, xi, y1, yi);
        *v = yi as f32;
    }
}

/// What the network heard: its beat and downbeat probabilities at 50 frames a second, over
/// spans of the track.
#[derive(Debug, Clone, Default)]
pub struct Heard {
    /// Each span: its first frame and the frames' (beat, downbeat) probabilities.
    spans: Vec<(usize, Vec<(f32, f32)>)>,
}

impl Heard {
    fn at(&self, t: f64, downbeat: bool) -> f64 {
        let f = t * FPS;
        for (start, probs) in &self.spans {
            let i = f - *start as f64;
            if i >= 0.0 && i <= (probs.len().saturating_sub(1)) as f64 {
                let i0 = i.floor() as usize;
                let frac = i - i0 as f64;
                let pick = |p: &(f32, f32)| f64::from(if downbeat { p.1 } else { p.0 });
                let a = probs.get(i0).map_or(0.0, pick);
                let b = probs.get(i0 + 1).map_or(a, pick);
                return a * (1.0 - frac) + b * frac;
            }
        }
        0.0
    }
}

impl Guide for Heard {
    fn spans(&self) -> Vec<(f64, f64)> {
        self.spans.iter().map(|(s, p)| (*s as f64 / FPS, (*s + p.len().saturating_sub(1)) as f64 / FPS)).collect()
    }
    fn beat(&self, t: f64) -> f64 {
        self.at(t, false)
    }
    fn downbeat(&self, t: f64) -> f64 {
        self.at(t, true)
    }
    fn lead(&self) -> f64 {
        LEAD_S
    }
}

fn sigmoid(x: f32) -> f32 {
    1.0 / (1.0 + (-x).exp())
}

/// The network's view of up to [`SPANS`] chunks spread over the track's audio, heard side by
/// side.
pub fn heard(model: &BeatModel, mono: &[f32], rate: f64, cancel: &dyn Fn() -> bool) -> Result<Heard, String> {
    let y = at_network_rate(mono, rate).ok_or("no sample rate")?;
    heard_at_rate(model, &y, cancel)
}

/// [`heard`] of audio at the network's rate.
fn heard_at_rate(model: &BeatModel, y: &[f32], cancel: &dyn Fn() -> bool) -> Result<Heard, String> {
    let spect = log_mel(y);
    if cancel() {
        return Err("cancelled".into());
    }
    let n = spect.len();
    // Where the music is: the frames louder than the quietest tenth by a margin.
    let level: Vec<f32> = spect.iter().map(|f| f.iter().sum::<f32>()).collect();
    let mut sorted = level.clone();
    sorted.sort_by(f32::total_cmp);
    let floor = sorted.get(sorted.len() / 10).copied().unwrap_or(0.0);
    let top = sorted.last().copied().unwrap_or(0.0);
    let loud = |i: &usize| level.get(*i).is_some_and(|l| *l > floor + 0.2 * (top - floor));
    let (a, b) = ((0..n).find(loud).unwrap_or(0), (0..n).rev().find(loud).map_or(n, |i| i + 1));
    let starts: Vec<usize> = if b.saturating_sub(a) <= CHUNK {
        vec![a.min(n.saturating_sub(CHUNK))]
    } else {
        let k = SPANS.min((b - a).div_ceil(CHUNK));
        (0..k).map(|i| a + (b - a - CHUNK) * i / (k - 1).max(1)).collect()
    };
    let runs: Vec<Result<(usize, Vec<(f32, f32)>), String>> = std::thread::scope(|s| {
        let jobs: Vec<_> = starts
            .iter()
            .map(|&start| {
                let spect = &spect;
                s.spawn(move || {
                    let frames = spect.get(start..(start + CHUNK).min(spect.len())).unwrap_or(&[]);
                    let (beat, down) = model.run(frames)?;
                    let len = frames.len().min(beat.len());
                    // The borders the network isn't sure of are left out (not at the track's ends).
                    let lo = if start == 0 { 0 } else { BORDER };
                    let hi = if start + len >= spect.len() { len } else { len.saturating_sub(BORDER) };
                    let probs =
                        (lo..hi).map(|i| (sigmoid(beat.get(i).copied().unwrap_or(-50.0)), sigmoid(down.get(i).copied().unwrap_or(-50.0)))).collect();
                    Ok((start + lo, probs))
                })
            })
            .collect();
        jobs.into_iter().map(|j| j.join().unwrap_or_else(|_| Err("a beat tracker thread failed".into()))).collect()
    });
    let spans = runs.into_iter().collect::<Result<Vec<_>, String>>()?;
    Ok(Heard { spans })
}

/// The network's log-mel spectrogram of `y` (22 050 Hz): frame t centred on sample t × 441.
pub fn log_mel(y: &[f32]) -> Vec<[f32; N_MELS]> {
    let frames = 1 + y.len() / HOP;
    let fft = rustfft::FftPlanner::<f32>::new().plan_fft_forward(N_FFT);
    let window: Vec<f32> = (0..N_FFT).map(|k| 0.5 - 0.5 * (std::f32::consts::TAU * k as f32 / N_FFT as f32).cos()).collect();
    let filters = mel_filters();
    let n = y.len() as isize;
    // The ends reflected (without repeating the end sample), as torch.stft pads.
    let at = |i: isize| -> f32 {
        if n == 0 {
            return 0.0;
        }
        let mut i = i;
        if n > 1 {
            let period = 2 * (n - 1);
            i = i.rem_euclid(period);
            if i >= n {
                i = period - i;
            }
        } else {
            i = 0;
        }
        usize::try_from(i).ok().and_then(|i| y.get(i)).copied().filter(|v| v.is_finite()).unwrap_or(0.0)
    };
    let norm = 1.0 / (N_FFT as f32).sqrt();
    let mut buf = vec![rustfft::num_complex::Complex::new(0.0f32, 0.0); N_FFT];
    let mut mag = vec![0.0f32; N_FFT / 2 + 1];
    let half = (N_FFT / 2) as isize;
    (0..frames)
        .map(|t| {
            let c = (t * HOP) as isize;
            for (k, z) in buf.iter_mut().enumerate() {
                *z = rustfft::num_complex::Complex::new(at(c - half + k as isize) * window.get(k).copied().unwrap_or(0.0), 0.0);
            }
            fft.process(&mut buf);
            for (m, z) in mag.iter_mut().zip(&buf) {
                *m = z.norm() * norm;
            }
            let mut out = [0.0f32; N_MELS];
            for (o, (start, w)) in out.iter_mut().zip(&filters) {
                let v: f32 = w.iter().enumerate().map(|(i, w)| w * mag.get(start + i).copied().unwrap_or(0.0)).sum();
                *o = (1000.0 * v).ln_1p();
            }
            out
        })
        .collect()
}

/// Hz on Slaney's mel scale and back.
fn hz_to_mel(f: f64) -> f64 {
    let (f_sp, min_log_hz) = (200.0 / 3.0, 1000.0);
    let logstep = 6.4f64.ln() / 27.0;
    if f >= min_log_hz { min_log_hz / f_sp + (f / min_log_hz).ln() / logstep } else { f / f_sp }
}

fn mel_to_hz(m: f64) -> f64 {
    let (f_sp, min_log_hz) = (200.0 / 3.0, 1000.0);
    let min_log_mel = min_log_hz / f_sp;
    let logstep = 6.4f64.ln() / 27.0;
    if m >= min_log_mel { min_log_hz * (logstep * (m - min_log_mel)).exp() } else { f_sp * m }
}

/// torchaudio's triangles (unscaled), 30 Hz to 11 kHz on the FFT's bins (0 to 11 025 Hz): each
/// band's first bin and its weights.
fn mel_filters() -> Vec<(usize, Vec<f32>)> {
    let bins = N_FFT / 2 + 1;
    let freqs: Vec<f64> = (0..bins).map(|k| (RATE / 2.0).floor() * k as f64 / (bins - 1) as f64).collect();
    let (lo, hi) = (hz_to_mel(30.0), hz_to_mel(11_000.0));
    let pts: Vec<f64> = (0..N_MELS + 2).map(|i| mel_to_hz(lo + (hi - lo) * i as f64 / (N_MELS + 1) as f64)).collect();
    (0..N_MELS)
        .map(|m| {
            let (a, c, b) = (pts.get(m).copied().unwrap_or(0.0), pts.get(m + 1).copied().unwrap_or(0.0), pts.get(m + 2).copied().unwrap_or(0.0));
            let w: Vec<(usize, f32)> = freqs
                .iter()
                .enumerate()
                .filter_map(|(k, f)| {
                    let down = (f - a) / (c - a).max(1e-9);
                    let up = (b - f) / (b - c).max(1e-9);
                    let v = down.min(up).max(0.0);
                    (v > 0.0).then_some((k, v as f32))
                })
                .collect();
            let start = w.first().map_or(0, |p| p.0);
            (start, w.into_iter().map(|p| p.1).collect())
        })
        .collect()
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn the_spectrogram_has_a_frame_every_441_samples_and_a_tone_in_its_band() {
        let y: Vec<f32> = (0..22_050).map(|i| (std::f32::consts::TAU * 440.0 * i as f32 / 22_050.0).sin() * 0.5).collect();
        let s = log_mel(&y);
        assert_eq!(s.len(), 1 + 22_050 / 441);
        let mid = s.get(25).unwrap();
        let (top, _) = mid.iter().enumerate().fold((0, f32::MIN), |b, (i, v)| if *v > b.1 { (i, *v) } else { b });
        // 440 Hz in the band whose centre is nearest it.
        let pts: Vec<f64> =
            (0..N_MELS + 2).map(|i| mel_to_hz(hz_to_mel(30.0) + (hz_to_mel(11_000.0) - hz_to_mel(30.0)) * i as f64 / (N_MELS + 1) as f64)).collect();
        let want = (0..N_MELS).min_by(|a, b| (pts[a + 1] - 440.0).abs().total_cmp(&(pts[b + 1] - 440.0).abs())).unwrap();
        assert!(top.abs_diff(want) <= 1, "{top} {want}");
        assert!(log_mel(&[]).len() == 1);
    }

    #[test]
    fn audio_is_brought_to_the_networks_rate_keeping_what_it_hears_and_dropping_what_it_doesnt() {
        let tone =
            |f: f64, rate: f64| -> Vec<f32> { (0..(rate as usize)).map(|i| (std::f64::consts::TAU * f * i as f64 / rate).sin() as f32).collect() };
        let rms = |y: &[f32]| (y.iter().skip(2000).map(|v| f64::from(*v).powi(2)).sum::<f64>() / (y.len() - 2000) as f64).sqrt();
        for rate in [44_100.0, 48_000.0, 96_000.0] {
            let low = at_network_rate(&tone(1000.0, rate), rate).unwrap();
            assert_eq!(low.len(), 22_050, "{rate}");
            assert!((rms(&low) - std::f64::consts::FRAC_1_SQRT_2).abs() < 0.02, "{rate}: 1 kHz kept");
            let high = at_network_rate(&tone(16_000.0, rate), rate).unwrap();
            assert!(rms(&high) < 0.05, "{rate}: 16 kHz gone, not folded down");
        }
        assert_eq!(at_network_rate(&[0.5, f32::NAN], 22_050.0), Some(vec![0.5, 0.0]));
        assert_eq!(at_network_rate(&[0.5], 0.0), None);
    }

    #[test]
    fn what_was_heard_is_read_between_frames_and_nothing_outside_its_spans() {
        let h = Heard { spans: vec![(100, vec![(0.0, 0.0), (1.0, 0.5), (0.0, 0.0)])] };
        assert_eq!(h.beat(101.0 / FPS), 1.0);
        assert!((h.beat(100.5 / FPS) - 0.5).abs() < 1e-9);
        assert!((h.downbeat(101.0 / FPS) - 0.5).abs() < 1e-9);
        assert_eq!(h.beat(50.0 / FPS), 0.0);
        assert_eq!(h.spans(), vec![(2.0, 102.0 / FPS)]);
    }
}
