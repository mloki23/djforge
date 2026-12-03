//! Beat grids: a track's tempo, where its beats fall, its first downbeat and how steady it is,
//! from its audio alone. Dance music is taken to hold one tempo; a track that drifts (a live
//! take, a DJ set) is found and flagged rather than gridded wrongly.
//!
//! The steps, each a textbook method:
//!
//! 1. Onset strength: how much each mel band's level rises from one frame to the next, as the
//!    median over the bands (the whole sound) and as the mean over the lowest bands (the kick).
//! 2. A tempo guess from the onset strength's autocorrelation, weighted towards 130 BPM, folded
//!    into [`BPM_RANGE`].
//! 3. The tempo near each guess whose beat comb (the onset strength sampled on a grid of that
//!    tempo, at its best phase) scores highest, to a hundredth then a five-hundredth of a BPM,
//!    snapped to a whole or half BPM when that scores as well (dance music is made at one).
//! 4. The tempo and phase corrected by a straight line fitted through the grid's offset in
//!    windows across the track; windows with no clear beat (breakdowns) are skipped, and those a
//!    quarter or half beat off (16th-note hats, off-beat bass) don't count as drift.
//! 5. The phase moved onto the kick drum's attacks (where its low end rises fastest).
//! 6. The bar's start: the beat of the four on which the sound changes most, and above all on
//!    which big level jumps (drops) land.
//!
//! A [`Guide`] (a neural beat tracker's view of the track) settles what the signal alone can't:
//! which pulse is the beat (an off-beat bassline is as loud in the low end as the kick) and
//! where bars start. Its frames are too coarse to beat-match on, so it only chooses: the grid
//! is still fitted to the kicks, near the beat it chose.

use rustfft::FftPlanner;
use rustfft::num_complex::Complex;

/// Tempos are folded into this range (BPM, the upper end not included).
pub const BPM_RANGE: (f64, f64) = (88.0, 176.0);
/// The features' sizes are those of a 2048-point FFT with hops of 256 at 22 050 Hz, at any rate.
const REF_RATE: f64 = 22_050.0;
const REF_HOP: f64 = 256.0;
const REF_FFT: f64 = 2048.0;
/// The mel bands' top: half of 22 050 Hz, at any rate.
const MEL_TOP_HZ: f64 = 11_025.0;
/// Bands of the whole sound's onset strength; bands (to 8 kHz) of the low end's and the bars'.
const MELS_FULL: usize = 128;
const MELS_BARS: usize = 64;
const MELS_LOW: usize = 8;
/// Windows of the grid fit whose offset is this far from the rest's are left out (ms).
const OUTLIER_MS: f64 = 40.0;
/// Over this drift (ms) the tempo isn't steady.
const STEADY_MS: f64 = 35.0;
/// A recording longer than this (s) is a DJ set or a mixed CD: only its start is looked at, and
/// it isn't steady.
pub const LONG_RECORDING_S: f64 = 15.0 * 60.0;
const LONG_HEAD_S: f64 = 180.0;
/// Under this much audio (s) there is no grid to find.
const MIN_AUDIO_S: f64 = 8.0;
/// Silence: below this level (dBFS) a frame isn't audio.
const SILENT_DB: f64 = -50.0;

/// What [`analyse`] found.
#[derive(Debug, Clone, PartialEq)]
pub struct Grid {
    pub bpm: f64,
    /// The first downbeat at or after the music starts (seconds).
    pub first_downbeat: f64,
    /// How far the beats stray from the grid across the track (ms; `None` when there were too
    /// few clear beats to say).
    pub drift_ms: Option<f64>,
    /// The tempo holds across the track (and it isn't a long recording).
    pub steady: bool,
    /// How sure the bar's start is (0 to 1).
    pub downbeat_confidence: f64,
    /// Where the audio starts and ends (seconds).
    pub audio_start: f64,
    pub audio_end: f64,
    /// The whole track's length (seconds).
    pub duration: f64,
}

/// What a beat tracker (a neural network) heard: how likely a beat, and a bar's start, is at a
/// time, over the spans it listened to.
pub trait Guide {
    /// The spans it listened to (seconds).
    fn spans(&self) -> Vec<(f64, f64)>;
    /// How likely a beat is at `t` seconds (0 to 1).
    fn beat(&self, t: f64) -> f64;
    /// How likely a bar's first beat is at `t` seconds (0 to 1).
    fn downbeat(&self, t: f64) -> f64;
    /// How far (s) its beats sit from the kicks' attacks (negative: before them).
    fn lead(&self) -> f64 {
        0.0
    }
}

/// Folds `bpm` into [`BPM_RANGE`] by doubling or halving.
pub fn fold_bpm(bpm: f64) -> f64 {
    if !bpm.is_finite() || bpm <= 0.0 {
        return bpm;
    }
    let mut b = bpm;
    while b < BPM_RANGE.0 {
        b *= 2.0;
    }
    while b >= BPM_RANGE.1 {
        b /= 2.0;
    }
    b
}

/// The grid of `mono` at `rate` Hz; `None` for too little audio, no beat, or when `cancel` says
/// stop.
pub fn analyse(mono: &[f32], rate: f64, cancel: &dyn Fn() -> bool) -> Option<Grid> {
    analyse_guided(mono, rate, None, cancel)
}

/// [`analyse`], a beat tracker's view (`guide`) choosing the beat and the bar's start.
pub fn analyse_guided(mono: &[f32], rate: f64, guide: Option<&dyn Guide>, cancel: &dyn Fn() -> bool) -> Option<Grid> {
    if !(rate.is_finite() && rate >= 4000.0) {
        return None;
    }
    let duration = mono.len() as f64 / rate;
    let long = duration > LONG_RECORDING_S;
    let y = if long { mono.get(..(LONG_HEAD_S * rate) as usize).unwrap_or(mono) } else { mono };
    if (y.len() as f64) < MIN_AUDIO_S * rate {
        return None;
    }
    let f = features(y, rate);
    if cancel() {
        return None;
    }
    let fps = f.fps;
    let audible: Vec<usize> = f.rms.iter().enumerate().filter(|(_, r)| **r > 10f64.powf(SILENT_DB / 20.0)).map(|(i, _)| i).collect();
    let audio_start = audible.first().map_or(0.0, |i| *i as f64 / fps);
    let audio_end = if long { duration } else { audible.last().map_or(duration, |i| ((i + 1) as f64 / fps).min(duration)) };
    // The tempo near each guess whose grid fits the onsets best; the best of those.
    let mut guesses = tempo_guesses(&f.env_full, fps);
    // With a guide, the tempos a beat or two of a bar off the guesses too (3:2, 4:3): it hears
    // which the beat is.
    if guide.is_some() {
        let related: Vec<f64> = guesses.iter().flat_map(|g| [1.5, 2.0 / 3.0, 4.0 / 3.0, 0.75].map(|r| fold_bpm(g * r))).collect();
        for r in related {
            if guesses.iter().all(|g| (g - r).abs() > 2.0) {
                guesses.push(r);
            }
        }
    }
    let mut cands: Vec<(f64, f64, f64)> = Vec::new();
    for g in guesses {
        if cancel() {
            return None;
        }
        let (bpm, phase) = best_tempo(&f.env_full, &f.env_low, g, fps);
        cands.push((comb(&f.env_full, bpm, 48, fps).0, bpm, phase));
    }
    // The onsets' choice, unless the guide hears another tempo clearly better.
    let onsets = cands.iter().copied().max_by(|a, b| a.0.total_cmp(&b.0))?;
    let (_, bpm, phase) = match guide {
        Some(g) => {
            let mine = guided_phase(g, onsets.1, onsets.2).map_or(f64::NEG_INFINITY, |s| s.0);
            let other = cands.iter().filter_map(|c| guided_phase(g, c.1, c.2).map(|(score, _)| (score, *c))).max_by(|a, b| a.0.total_cmp(&b.0));
            match other {
                Some((score, c)) if score > mine + 0.1 => c,
                _ => onsets,
            }
        }
        None => onsets,
    };
    let (mut bpm, mut phase, mut drift) = refine_grid(&f.env_low, bpm, phase, fps);
    // A tempo a hair off a whole BPM is that BPM when its grid still fits.
    if (bpm - bpm.round()).abs() < 0.03 {
        let (p, d) = refine_grid_fixed(&f.env_low, bpm.round(), phase, fps);
        if d <= (drift * 1.25).max(12.0) || !drift.is_finite() && d.is_finite() {
            (phase, drift, bpm) = (p, d, bpm.round());
        }
    }
    if cancel() {
        return None;
    }
    // The guide says which pulse is the beat: the kicks are then looked for near it only.
    let mut window = 0.2;
    let mut guided = None;
    if let Some(g) = guide
        && let Some((_, ph)) = guided_phase(g, bpm, phase)
    {
        (phase, window, guided) = (ph, 0.1, Some(g));
    }
    // The kick drum's attacks, measured to the sample, set the tempo and phase where there are
    // enough of them on the beat; else the phase is moved onto them as far as they agree.
    let attacks = kick_attacks(y, rate, 60.0 / bpm * 0.6);
    match kick_fit(&attacks, bpm, phase, window) {
        Some(k) => (bpm, phase, drift) = (k.bpm, k.phase, k.drift_ms),
        None => {
            // Too few kicks: the guide's own beats across the track set the tempo.
            if let Some(g) = guided
                && let Some(fit) = guided_fit(g, bpm, phase)
            {
                (bpm, phase) = (fit.bpm, fit.phase);
                if !drift.is_finite() || fit.drift_ms.is_finite() {
                    drift = fit.drift_ms;
                }
            }
            let (shift, used) = grid_deviation(&attacks, 60.0 / bpm, phase, window.max(0.1));
            if used >= 32 {
                phase += shift;
            }
        }
    }
    let beat = 60.0 / bpm;
    let phase = phase.rem_euclid(beat);
    let n_beats = ((y.len() as f64 / rate - phase) / beat).max(0.0) as usize;
    let (offset, downbeat_confidence) =
        guided.and_then(|g| guided_downbeat(g, bpm, phase)).unwrap_or_else(|| downbeat_offset(&f.mel_bars, fps, bpm, phase, n_beats));
    let mut first_downbeat = phase + offset as f64 * beat;
    // Bars before the music starts are skipped.
    while first_downbeat + 4.0 * beat <= audio_start + beat / 2.0 {
        first_downbeat += 4.0 * beat;
    }
    let drift_ms = drift.is_finite().then_some(drift);
    Some(Grid {
        bpm,
        first_downbeat,
        drift_ms,
        steady: drift_ms.is_some_and(|d| d < STEADY_MS) && !long,
        downbeat_confidence,
        audio_start,
        audio_end,
        duration,
    })
}

// ---- features ------------------------------------------------------------------------------

struct Features {
    /// Frames a second.
    fps: f64,
    /// Onset strength: the whole sound's (median over the bands) and the low end's (mean).
    env_full: Vec<f64>,
    env_low: Vec<f64>,
    /// Each frame's mel bands to 8 kHz (dB).
    mel_bars: Vec<Vec<f32>>,
    /// Each frame's RMS level.
    rms: Vec<f64>,
}

/// Hz on the mel scale (Slaney's: linear to 1 kHz, logarithmic above).
fn hz_to_mel(f: f64) -> f64 {
    let (f_sp, min_log_hz) = (200.0 / 3.0, 1000.0);
    let min_log_mel = min_log_hz / f_sp;
    let logstep = 6.4f64.ln() / 27.0;
    if f >= min_log_hz { min_log_mel + (f / min_log_hz).ln() / logstep } else { f / f_sp }
}

fn mel_to_hz(m: f64) -> f64 {
    let (f_sp, min_log_hz) = (200.0 / 3.0, 1000.0);
    let min_log_mel = min_log_hz / f_sp;
    let logstep = 6.4f64.ln() / 27.0;
    if m >= min_log_mel { min_log_hz * (logstep * (m - min_log_mel)).exp() } else { f_sp * m }
}

/// Triangular mel filters, area-normalised: each band's first FFT bin and its weights.
fn mel_filters(n_mels: usize, f_max: f64, n_fft: usize, rate: f64) -> Vec<(usize, Vec<f64>)> {
    let (m_lo, m_hi) = (hz_to_mel(0.0), hz_to_mel(f_max));
    let edges: Vec<f64> = (0..n_mels + 2).map(|i| mel_to_hz(m_lo + (m_hi - m_lo) * i as f64 / (n_mels + 1) as f64)).collect();
    let bins = n_fft / 2 + 1;
    let bin_hz = |k: usize| k as f64 * rate / n_fft as f64;
    (0..n_mels)
        .map(|m| {
            let (lo, mid, hi) =
                (edges.get(m).copied().unwrap_or(0.0), edges.get(m + 1).copied().unwrap_or(0.0), edges.get(m + 2).copied().unwrap_or(0.0));
            let norm = 2.0 / (hi - lo).max(1e-9);
            let weights: Vec<(usize, f64)> = (0..bins)
                .filter_map(|k| {
                    let f = bin_hz(k);
                    let w =
                        if f > lo && f < hi { if f <= mid { (f - lo) / (mid - lo).max(1e-9) } else { (hi - f) / (hi - mid).max(1e-9) } } else { 0.0 };
                    (w > 0.0).then_some((k, w * norm))
                })
                .collect();
            let start = weights.first().map_or(0, |w| w.0);
            (start, weights.into_iter().map(|w| w.1).collect())
        })
        .collect()
}

fn apply(filters: &[(usize, Vec<f64>)], power: &[f64]) -> impl Iterator<Item = f64> {
    filters.iter().map(move |(start, w)| w.iter().enumerate().map(|(i, w)| w * power.get(start + i).copied().unwrap_or(0.0)).sum::<f64>())
}

/// Power to dB, the floor 80 dB under the loudest.
fn to_db(frames: &mut [Vec<f32>]) {
    let mut top = f32::NEG_INFINITY;
    for fr in frames.iter_mut() {
        for v in fr.iter_mut() {
            *v = 10.0 * v.max(1e-10).log10();
            top = top.max(*v);
        }
    }
    let floor = top - 80.0;
    frames.iter_mut().flat_map(|f| f.iter_mut()).for_each(|v| *v = v.max(floor));
}

/// Onset strength: each band's rise from the frame before (none for a fall), over `bands`, by
/// the median or the mean.
fn onset(frames: &[Vec<f32>], bands: std::ops::Range<usize>, median: bool) -> Vec<f64> {
    let mut out = vec![0.0; frames.len()];
    let mut rises = Vec::with_capacity(bands.len());
    for (t, o) in out.iter_mut().enumerate().skip(1) {
        let (Some(a), Some(b)) = (frames.get(t - 1), frames.get(t)) else { continue };
        rises.clear();
        rises.extend(bands.clone().map(|k| f64::from((b.get(k).copied().unwrap_or(0.0) - a.get(k).copied().unwrap_or(0.0)).max(0.0))));
        *o = if median {
            rises.sort_by(f64::total_cmp);
            let n = rises.len();
            if n == 0 {
                0.0
            } else if n % 2 == 1 {
                rises.get(n / 2).copied().unwrap_or(0.0)
            } else {
                (rises.get(n / 2 - 1).copied().unwrap_or(0.0) + rises.get(n / 2).copied().unwrap_or(0.0)) / 2.0
            }
        } else {
            rises.iter().sum::<f64>() / rises.len().max(1) as f64
        };
    }
    out
}

fn features(y: &[f32], rate: f64) -> Features {
    let hop = ((rate * REF_HOP / REF_RATE).round() as usize).max(1);
    let n_fft = (((rate * REF_FFT / REF_RATE).round() as usize).max(64) / 2) * 2;
    let fps = rate / hop as f64;
    let frames = 1 + y.len() / hop;
    let window: Vec<f64> = (0..n_fft).map(|k| 0.5 - 0.5 * (std::f64::consts::TAU * k as f64 / n_fft as f64).cos()).collect();
    let fft = FftPlanner::<f64>::new().plan_fft_forward(n_fft);
    let full = mel_filters(MELS_FULL, MEL_TOP_HZ.min(rate / 2.0), n_fft, rate);
    let bars = mel_filters(MELS_BARS, 8000.0f64.min(rate / 2.0), n_fft, rate);
    let mut buf = vec![Complex::new(0.0, 0.0); n_fft];
    let mut power = vec![0.0; n_fft / 2 + 1];
    let (mut mel_full, mut mel_bars, mut rms) = (Vec::with_capacity(frames), Vec::with_capacity(frames), Vec::with_capacity(frames));
    let half = (n_fft / 2) as isize;
    for t in 0..frames {
        // Frames centred on t × hop, zero beyond the ends.
        let centre = (t * hop) as isize;
        let mut sq = 0.0;
        for (k, z) in buf.iter_mut().enumerate() {
            let i = centre - half + k as isize;
            let x = usize::try_from(i).ok().and_then(|i| y.get(i)).map_or(0.0, |v| f64::from(*v));
            let x = if x.is_finite() { x } else { 0.0 };
            sq += x * x;
            *z = Complex::new(x * window.get(k).copied().unwrap_or(0.0), 0.0);
        }
        rms.push((sq / n_fft as f64).sqrt());
        fft.process(&mut buf);
        for (p, z) in power.iter_mut().zip(&buf) {
            *p = z.norm_sqr();
        }
        mel_full.push(apply(&full, &power).map(|v| v as f32).collect::<Vec<f32>>());
        mel_bars.push(apply(&bars, &power).map(|v| v as f32).collect::<Vec<f32>>());
    }
    to_db(&mut mel_full);
    let env_full = onset(&mel_full, 0..MELS_FULL, true);
    drop(mel_full);
    // The low end's onsets from its own bands in dB (their own loudest the reference).
    let mut low: Vec<Vec<f32>> = mel_bars.iter().map(|f| f.get(..MELS_LOW).unwrap_or(f).to_vec()).collect();
    to_db(&mut low);
    let env_low = onset(&low, 0..MELS_LOW, false);
    drop(low);
    to_db(&mut mel_bars);
    Features { fps, env_full, env_low, mel_bars, rms }
}

// ---- tempo -------------------------------------------------------------------------------------

/// Tempo guesses (folded, at least 2 BPM apart, best first): the onset strength's
/// autocorrelation peaks between 30 and 220 BPM, weighted by a log-normal prior around 130.
fn tempo_guesses(env: &[f64], fps: f64) -> Vec<f64> {
    let n = env.len();
    let mean = env.iter().sum::<f64>() / n.max(1) as f64;
    let x: Vec<f64> = env.iter().map(|v| v - mean).collect();
    let lag_of = |bpm: f64| fps * 60.0 / bpm;
    let (lo, hi) = (lag_of(220.0).floor().max(1.0) as usize, lag_of(30.0).ceil() as usize);
    let ac: Vec<f64> =
        (0..=hi + 1).map(|lag| if lag >= n { 0.0 } else { x.iter().zip(x.get(lag..).unwrap_or(&[])).map(|(a, b)| a * b).sum::<f64>() }).collect();
    let at = |l: usize| ac.get(l).copied().unwrap_or(0.0);
    let prior = |bpm: f64| (-0.5 * (bpm / 130.0).log2().powi(2)).exp();
    let mut peaks: Vec<(f64, f64)> = Vec::new();
    for lag in lo.max(1)..=hi {
        let (a, b, c) = (at(lag - 1), at(lag), at(lag + 1));
        if b > 0.0 && b >= a && b >= c {
            // The peak between bins, by a parabola through it and its neighbours.
            let d = a - 2.0 * b + c;
            let exact = if d.abs() > 1e-12 { lag as f64 + 0.5 * (a - c) / d } else { lag as f64 };
            let bpm = 60.0 * fps / exact.max(1e-9);
            peaks.push((b * prior(bpm), bpm));
        }
    }
    peaks.sort_by(|a, b| b.0.total_cmp(&a.0));
    let mut out: Vec<f64> = Vec::new();
    for (_, bpm) in peaks {
        let f = fold_bpm(bpm);
        if f.is_finite() && out.iter().all(|o| (o - f).abs() > 2.0) {
            out.push(f);
        }
        if out.len() == 3 {
            break;
        }
    }
    if out.is_empty() {
        out.push(128.0);
    }
    out
}

/// `env` at fractional frame `i` (linear between frames).
fn sample(env: &[f64], i: f64) -> f64 {
    let i0 = i.floor().max(0.0) as usize;
    let frac = i - i0 as f64;
    let a = env.get(i0).copied().unwrap_or(0.0);
    let b = env.get(i0 + 1).or_else(|| env.last()).copied().unwrap_or(0.0);
    a * (1.0 - frac) + b * frac
}

/// The mean onset strength on a grid at `bpm` over frames `start..stop`, at the best of
/// `n_phase` phases: (score, that phase in seconds).
fn comb_in(env: &[f64], bpm: f64, n_phase: usize, start: usize, stop: usize, fps: f64) -> (f64, f64) {
    let period = fps * 60.0 / bpm;
    let n = ((stop.saturating_sub(start) as f64 - 1.0 - period) / period).floor();
    if n.is_nan() || n < 4.0 {
        return (0.0, 0.0);
    }
    let n = n as usize;
    let mut best = (f64::NEG_INFINITY, 0.0);
    for j in 0..n_phase {
        let ph = j as f64 / n_phase as f64 * period + start as f64;
        let score = (0..n).map(|k| sample(env, ph + k as f64 * period)).sum::<f64>() / n as f64;
        if score > best.0 {
            best = (score, ph / fps);
        }
    }
    best
}

fn comb(env: &[f64], bpm: f64, n_phase: usize, fps: f64) -> (f64, f64) {
    comb_in(env, bpm, n_phase, 0, env.len(), fps)
}

/// The tempo within 2 BPM of `guess` whose comb scores highest (a whole or half BPM when that
/// scores as well), and its phase from the low end (kicks sit on the beat; hats often between).
fn best_tempo(env_full: &[f64], env_low: &[f64], guess: f64, fps: f64) -> (f64, f64) {
    let mut best = (0.0, guess);
    let steps = |from: f64, to: f64, step: f64| (0..((to - from) / step).round() as usize).map(move |i| from + i as f64 * step);
    for bpm in steps(guess - 2.0, guess + 2.0, 0.01) {
        let s = comb(env_full, bpm, 32, fps).0;
        if s > best.0 {
            best = (s, bpm);
        }
    }
    let coarse = best.1;
    for bpm in steps(coarse - 0.06, coarse + 0.06, 0.002) {
        let s = comb(env_full, bpm, 48, fps).0;
        if s > best.0 {
            best = (s, bpm);
        }
    }
    let mut bpm = best.1;
    for snapped in [bpm.round(), (bpm * 2.0).round() / 2.0] {
        if (snapped - bpm).abs() < 0.04 && comb(env_full, snapped, 48, fps).0 >= 0.985 * best.0 {
            bpm = snapped;
            break;
        }
    }
    let (_, phase) = comb(env_low, bpm, 256, fps);
    (bpm, phase)
}

/// The grid's offset (s) from `phase` (within a quarter beat), in 24-second windows every 12
/// that hold a clear beat: (window's middle in seconds, offset, how clear its beat is).
fn local_offsets(env_low: &[f64], bpm: f64, phase: f64, fps: f64) -> Vec<(f64, f64, f64)> {
    let period_s = 60.0 / bpm;
    let (win, step) = ((24.0 * fps) as usize, (12.0 * fps) as usize);
    let period = fps * period_s;
    let mut out = Vec::new();
    let last = env_low.len().saturating_sub(win).max(1);
    let mut start = 0;
    while start < last {
        let n = ((win as f64 - 1.0 - period) / period).floor().max(0.0) as usize;
        if n > 0 {
            let scores: Vec<(f64, f64)> = (0..128)
                .map(|j| {
                    let ph = j as f64 / 128.0 * period + start as f64;
                    ((0..n).map(|k| sample(env_low, ph + k as f64 * period)).sum::<f64>() / n as f64, ph)
                })
                .collect();
            let mean = scores.iter().map(|s| s.0).sum::<f64>() / scores.len().max(1) as f64;
            // The beat within a quarter beat of the grid: an off-beat bass, louder in the low end
            // than the kick, sits half a beat away and doesn't pull it.
            let off_of = |ph: f64| ((ph / fps - phase) / period_s + 0.5).rem_euclid(1.0) - 0.5;
            let near = scores.iter().filter(|s| off_of(s.1).abs() < 0.25).max_by(|a, b| a.0.total_cmp(&b.0));
            if let Some(&(top, ph)) = near {
                let clear = top / (mean + 1e-9);
                if clear >= 1.6 {
                    out.push(((start as f64 + win as f64 / 2.0) / fps, off_of(ph) * period_s, clear));
                }
            }
        }
        start += step.max(1);
    }
    out
}

fn median(v: &[f64]) -> f64 {
    let mut s = v.to_vec();
    s.sort_by(f64::total_cmp);
    let n = s.len();
    match n {
        0 => 0.0,
        _ if n % 2 == 1 => s.get(n / 2).copied().unwrap_or(0.0),
        _ => (s.get(n / 2 - 1).copied().unwrap_or(0.0) + s.get(n / 2).copied().unwrap_or(0.0)) / 2.0,
    }
}

/// The offsets brought to the half beat nearest their median, and which are within
/// [`OUTLIER_MS`] of it (windows a quarter beat off, 16th-note arps, aren't drift).
fn inliers(off: &[f64], period_s: f64) -> (Vec<f64>, Vec<bool>) {
    let m = median(off);
    let half = period_s / 2.0;
    let off: Vec<f64> = off.iter().map(|o| o - half * ((o - m) / half).round()).collect();
    let m = median(&off);
    let keep = off.iter().map(|o| (o - m).abs() < OUTLIER_MS / 1000.0).collect();
    (off, keep)
}

/// The second-worst inlier's error (ms); infinite when under 40 % of the windows agree (a real
/// drift: a DJ set, a live take).
fn residual_ms(off: &[f64], keep: &[bool], shift: f64) -> f64 {
    let kept: Vec<f64> = off.iter().zip(keep).filter(|(_, k)| **k).map(|(o, _)| (o - shift).abs()).collect();
    if (kept.len() as f64) < 3f64.max(0.4 * keep.len() as f64) {
        return f64::INFINITY;
    }
    let mut r = kept;
    r.sort_by(f64::total_cmp);
    let n = r.len();
    let v = if n > 3 { r.get(n - 2) } else { r.last() };
    v.copied().unwrap_or(f64::INFINITY) * 1000.0
}

/// A line fitted to (x, y), each point weighted (as numpy's polyfit weights: squared).
fn line_fit(pts: &[(f64, f64, f64)]) -> Option<(f64, f64)> {
    let w2: Vec<f64> = pts.iter().map(|p| p.2 * p.2).collect();
    let sw: f64 = w2.iter().sum();
    if sw <= 0.0 {
        return None;
    }
    let mx = pts.iter().zip(&w2).map(|(p, w)| p.0 * w).sum::<f64>() / sw;
    let my = pts.iter().zip(&w2).map(|(p, w)| p.1 * w).sum::<f64>() / sw;
    let sxx: f64 = pts.iter().zip(&w2).map(|(p, w)| w * (p.0 - mx).powi(2)).sum();
    let sxy: f64 = pts.iter().zip(&w2).map(|(p, w)| w * (p.0 - mx) * (p.1 - my)).sum();
    if sxx <= 1e-12 {
        return None;
    }
    let slope = sxy / sxx;
    Some((slope, my - slope * mx))
}

fn weighted_shift(off: &[f64], w: &[f64], keep: &[bool]) -> f64 {
    let (s, sw) = off.iter().zip(w).zip(keep).filter(|(_, k)| **k).fold((0.0, 0.0), |(s, sw), ((o, w), _)| (s + o * w, sw + w));
    if sw > 0.0 { s / sw } else { 0.0 }
}

/// The tempo and phase corrected by a line through the windows' offsets: (bpm, phase, drift ms;
/// NaN when too few windows have a clear beat).
fn refine_grid(env_low: &[f64], mut bpm: f64, mut phase: f64, fps: f64) -> (f64, f64, f64) {
    for _ in 0..2 {
        let loc = local_offsets(env_low, bpm, phase, fps);
        if loc.len() < 3 {
            return (bpm, phase, f64::NAN);
        }
        let (off, keep) = inliers(&loc.iter().map(|l| l.1).collect::<Vec<_>>(), 60.0 / bpm);
        let pts: Vec<(f64, f64, f64)> = loc.iter().zip(&off).zip(&keep).filter(|(_, k)| **k).map(|((l, o), _)| (l.0, *o, l.2)).collect();
        if pts.len() < 3 {
            break;
        }
        let Some((slope, intercept)) = line_fit(&pts) else { break };
        bpm /= 1.0 + slope;
        phase += intercept;
    }
    let loc = local_offsets(env_low, bpm, phase, fps);
    if loc.len() < 3 {
        return (bpm, phase, f64::NAN);
    }
    let (off, keep) = inliers(&loc.iter().map(|l| l.1).collect::<Vec<_>>(), 60.0 / bpm);
    let w: Vec<f64> = loc.iter().map(|l| l.2).collect();
    let shift = weighted_shift(&off, &w, &keep);
    (bpm, phase + shift, residual_ms(&off, &keep, shift))
}

/// The best phase and drift (ms) at a fixed tempo.
fn refine_grid_fixed(env_low: &[f64], bpm: f64, phase: f64, fps: f64) -> (f64, f64) {
    let loc = local_offsets(env_low, bpm, phase, fps);
    if loc.len() < 3 {
        return (phase, f64::INFINITY);
    }
    let (off, keep) = inliers(&loc.iter().map(|l| l.1).collect::<Vec<_>>(), 60.0 / bpm);
    let w: Vec<f64> = loc.iter().map(|l| l.2).collect();
    let shift = weighted_shift(&off, &w, &keep);
    (phase + shift, residual_ms(&off, &keep, shift))
}

// ---- kicks -------------------------------------------------------------------------------------

/// A second-order section (b0, b1, b2, a1, a2), run forward then backward (no phase shift).
struct Section([f64; 5]);

impl Section {
    /// A Butterworth-family low or high pass at `freq` with quality `q` (the RBJ cookbook's).
    fn pass(high: bool, freq: f64, q: f64, rate: f64) -> Section {
        let w = std::f64::consts::TAU * freq / rate;
        let (cw, alpha) = (w.cos(), w.sin() / (2.0 * q));
        let a0 = 1.0 + alpha;
        let (b0, b1) = if high { ((1.0 + cw) / 2.0, -(1.0 + cw)) } else { ((1.0 - cw) / 2.0, 1.0 - cw) };
        Section([b0 / a0, b1 / a0, b0 / a0, -2.0 * cw / a0, (1.0 - alpha) / a0])
    }

    fn run(&self, x: &mut [f32], backward: bool) {
        let [b0, b1, b2, a1, a2] = self.0;
        let (mut x1, mut x2, mut y1, mut y2) = (0.0, 0.0, 0.0, 0.0);
        let mut step = |v: &mut f32| {
            let xi = f64::from(*v);
            let yi = b0 * xi + b1 * x1 + b2 * x2 - a1 * y1 - a2 * y2;
            (x2, x1, y2, y1) = (x1, xi, y1, yi);
            *v = yi as f32;
        };
        if backward {
            x.iter_mut().rev().for_each(&mut step);
        } else {
            x.iter_mut().for_each(&mut step);
        }
    }

    fn zero_phase(&self, x: &mut [f32]) {
        self.run(x, false);
        self.run(x, true);
    }
}

/// The Q of a fourth-order Butterworth's two sections.
const BUTTER4: [f64; 2] = [0.541_196_1, 1.306_563];

/// When each kick starts (seconds): where the 40–120 Hz band's envelope rises fastest, the
/// peaks at least `min_gap_s` apart and over 15 % of the steepest rise.
pub fn kick_attacks(y: &[f32], rate: f64, min_gap_s: f64) -> Vec<f64> {
    let mut band: Vec<f32> = y.iter().map(|v| if v.is_finite() { *v } else { 0.0 }).collect();
    for q in BUTTER4 {
        Section::pass(true, 40.0, q, rate).zero_phase(&mut band);
        Section::pass(false, 120.0, q, rate).zero_phase(&mut band);
    }
    band.iter_mut().for_each(|v| *v = v.abs());
    Section::pass(false, 60.0, std::f64::consts::FRAC_1_SQRT_2, rate).zero_phase(&mut band);
    let n = band.len();
    let at = |i: usize| f64::from(band.get(i).copied().unwrap_or(0.0));
    let rise: Vec<f64> = (0..n)
        .map(|i| {
            let g = match i {
                0 => at(1) - at(0),
                _ if i + 1 == n => at(i) - at(i - 1),
                _ => (at(i + 1) - at(i - 1)) / 2.0,
            };
            g.max(0.0)
        })
        .collect();
    drop(band);
    let top = rise.iter().copied().fold(0.0, f64::max);
    if top <= 0.0 {
        return Vec::new();
    }
    let r = |i: usize| rise.get(i).copied().unwrap_or(0.0);
    // Local peaks over the height; the highest kept first, those too near it dropped.
    let mut peaks: Vec<usize> = (1..n.saturating_sub(1)).filter(|&i| r(i) > r(i - 1) && r(i) >= r(i + 1) && r(i) >= top * 0.15).collect();
    let gap = (min_gap_s * rate) as usize;
    let mut by_height = peaks.clone();
    by_height.sort_by(|a, b| r(*b).total_cmp(&r(*a)));
    let mut gone = std::collections::HashSet::new();
    for p in by_height {
        if gone.contains(&p) {
            continue;
        }
        let lo = peaks.partition_point(|q| *q + gap < p);
        for q in peaks.get(lo..).unwrap_or(&[]).iter().take_while(|q| **q < p + gap) {
            if *q != p {
                gone.insert(*q);
            }
        }
    }
    peaks.retain(|p| !gone.contains(p));
    peaks.into_iter().map(|p| p as f64 / rate).collect()
}

/// A grid fitted to the kick attacks.
#[derive(Debug, Clone, Copy, PartialEq)]
struct KickFit {
    bpm: f64,
    phase: f64,
    drift_ms: f64,
}

/// Kicks on the beat a fit needs.
const FIT_KICKS: usize = 32;

/// The grid through the kicks on the beat (from `bpm` and `phase`, `window` of a beat either
/// way): a line through each kick's time against its beat's number, the kicks over 3 MADs (at
/// least 15 ms) off it dropped and the line fitted again. A whole BPM when the kicks fit it as
/// well. The drift: how far the second-worst 16-beat block's kicks sit off it, on the median
/// (infinite when under 40 % of the kicks near the beat agree: the tempo moves).
fn kick_fit(attacks: &[f64], bpm: f64, phase: f64, window: f64) -> Option<KickFit> {
    let beat = 60.0 / bpm;
    let near: Vec<(f64, f64)> = attacks
        .iter()
        .filter_map(|a| {
            let k = ((a - phase) / beat).round();
            ((a - phase - k * beat).abs() < window * beat).then_some((k, *a))
        })
        .collect();
    if near.len() < FIT_KICKS {
        return None;
    }
    let fit = |pts: &[(f64, f64)]| line_fit(&pts.iter().map(|(k, a)| (*k, *a, 1.0)).collect::<Vec<_>>());
    let (mut period, mut origin) = (beat, phase);
    let mut kept = near.clone();
    for _ in 0..4 {
        let (p, o) = fit(&kept)?;
        (period, origin) = (p, o);
        let res: Vec<f64> = near.iter().map(|(k, a)| a - (origin + k * period)).collect();
        let mad = median(&res.iter().map(|r| r.abs()).collect::<Vec<_>>());
        let limit = (3.0 * mad).max(0.015);
        kept = near.iter().zip(&res).filter(|(_, r)| r.abs() <= limit).map(|(p, _)| *p).collect();
        if kept.len() < FIT_KICKS {
            return None;
        }
    }
    let span = kept.iter().map(|p| p.0).fold(f64::NEG_INFINITY, f64::max) - kept.iter().map(|p| p.0).fold(f64::INFINITY, f64::min);
    if period.is_nan() || period <= 0.0 || span < 64.0 {
        return None;
    }
    let drift_of = |period: f64, origin: f64| -> f64 {
        let agree = near.iter().filter(|(k, a)| (a - (origin + k * period)).abs() <= 0.015).count();
        if (agree as f64) < 0.4 * near.len() as f64 {
            return f64::INFINITY;
        }
        let mut blocks: std::collections::BTreeMap<i64, Vec<f64>> = std::collections::BTreeMap::new();
        for (k, a) in &kept {
            blocks.entry((k / 16.0).floor() as i64).or_default().push(a - (origin + k * period));
        }
        let mut devs: Vec<f64> = blocks.values().filter(|v| v.len() >= 8).map(|v| median(v).abs() * 1000.0).collect();
        devs.sort_by(f64::total_cmp);
        let n = devs.len();
        let v = if n > 3 { devs.get(n - 2) } else { devs.last() };
        v.copied().unwrap_or(f64::INFINITY)
    };
    let mut out = KickFit { bpm: 60.0 / period, phase: origin, drift_ms: drift_of(period, origin) };
    let whole = out.bpm.round();
    if (out.bpm - whole).abs() < 0.03 {
        let p = 60.0 / whole;
        let o = kept.iter().map(|(k, a)| a - k * p).sum::<f64>() / kept.len() as f64;
        let d = drift_of(p, o);
        if d <= (out.drift_ms * 1.25).max(5.0) {
            out = KickFit { bpm: whole, phase: o, drift_ms: d };
        }
    }
    Some(out)
}

/// The median offset (s) of the kicks within `window` of a beat from the grid (beats `beat_s`
/// apart from `origin_s`), and how many there were.
fn grid_deviation(attacks: &[f64], beat_s: f64, origin_s: f64, window: f64) -> (f64, usize) {
    let on: Vec<f64> = attacks.iter().map(|a| ((a - origin_s) / beat_s + 0.5).rem_euclid(1.0) - 0.5).filter(|d| d.abs() < window).collect();
    if on.is_empty() {
        return (0.0, 0);
    }
    (median(&on) * beat_s, on.len())
}

// ---- the guide ---------------------------------------------------------------------------------

/// Beats of the grid (`bpm` from `phase`) in the guide's spans, with their number.
fn guided_beats(g: &dyn Guide, bpm: f64, phase: f64) -> Vec<(i64, f64)> {
    let beat = 60.0 / bpm;
    g.spans()
        .into_iter()
        .flat_map(|(a, b)| {
            let first = ((a - phase) / beat).ceil() as i64;
            let last = ((b - phase) / beat).floor() as i64;
            (first..=last).map(move |k| (k, phase + k as f64 * beat))
        })
        .collect()
}

/// How surely the guide hears the grid at `bpm` (its best phase), and that phase (s), its lead
/// taken off; `None` when it hears no beat. The score is its beats on the grid's beats less half
/// those halfway between: a grid at half the tempo hears beats between its own.
fn guided_phase(g: &dyn Guide, bpm: f64, phase: f64) -> Option<(f64, f64)> {
    let beat = 60.0 / bpm;
    let steps = 64;
    let mut best: Option<(f64, f64, f64)> = None;
    for j in 0..steps {
        let ph = phase + j as f64 / steps as f64 * beat;
        let beats = guided_beats(g, bpm, ph);
        if beats.len() < 16 {
            return None;
        }
        let n = beats.len() as f64;
        let on = beats.iter().map(|(_, t)| g.beat(t + g.lead())).sum::<f64>() / n;
        let between = beats.iter().map(|(_, t)| g.beat(t + beat / 2.0 + g.lead())).sum::<f64>() / n;
        // Off-beats (hats, bass) are heard as beats in part: they count half against.
        let score = on - 0.5 * between;
        if best.is_none_or(|b| score > b.0) {
            best = Some((score, on, ph));
        }
    }
    best.filter(|b| b.1 >= 0.3).map(|b| (b.0, b.2))
}

/// The grid through the guide's own beats (each the peak of its beat probability within a
/// seventh of a beat of the grid's, its lead taken off): a line through their times against
/// their numbers, the drift the second-worst span's median distance off it. `None` with under
/// 32 clear beats or less than 64 beats between the first and last.
fn guided_fit(g: &dyn Guide, bpm: f64, phase: f64) -> Option<KickFit> {
    let beat = 60.0 / bpm;
    let reach = beat / 7.0;
    let step = 0.002;
    let peaks: Vec<(f64, f64)> = guided_beats(g, bpm, phase)
        .into_iter()
        .filter_map(|(k, t)| {
            let n = (2.0 * reach / step) as usize;
            let (p, at) = (0..=n).map(|i| t - reach + i as f64 * step).map(|x| (g.beat(x + g.lead()), x)).max_by(|a, b| a.0.total_cmp(&b.0))?;
            (p >= 0.5).then_some((k as f64, at))
        })
        .collect();
    let first = peaks.iter().map(|p| p.0).fold(f64::INFINITY, f64::min);
    let last = peaks.iter().map(|p| p.0).fold(f64::NEG_INFINITY, f64::max);
    if peaks.len() < FIT_KICKS || last - first < 64.0 {
        return None;
    }
    let (period, origin) = line_fit(&peaks.iter().map(|(k, a)| (*k, *a, 1.0)).collect::<Vec<_>>())?;
    if period.is_nan() || period <= 0.0 {
        return None;
    }
    let mut by_span: Vec<f64> = g
        .spans()
        .into_iter()
        .filter_map(|(a, b)| {
            let res: Vec<f64> = peaks.iter().filter(|(_, t)| *t >= a && *t <= b).map(|(k, t)| t - (origin + k * period)).collect();
            (res.len() >= 8).then(|| median(&res).abs() * 1000.0)
        })
        .collect();
    by_span.sort_by(f64::total_cmp);
    let drift_ms = match by_span.len() {
        0 => f64::INFINITY,
        n if n > 2 => by_span.get(n - 2).copied().unwrap_or(f64::INFINITY),
        _ => by_span.last().copied().unwrap_or(f64::INFINITY),
    };
    let mut fit = KickFit { bpm: 60.0 / period, phase: origin, drift_ms };
    // Made at a whole BPM, most likely.
    let whole = fit.bpm.round();
    if (fit.bpm - whole).abs() < 0.03 {
        let p = 60.0 / whole;
        fit.phase = peaks.iter().map(|(k, a)| a - k * p).sum::<f64>() / peaks.len() as f64;
        fit.bpm = whole;
    }
    Some(fit)
}

/// Which of the four beats from `phase` starts the bar by the guide, and how sure; `None` when it
/// hears no bars.
fn guided_downbeat(g: &dyn Guide, bpm: f64, phase: f64) -> Option<(usize, f64)> {
    let beats = guided_beats(g, bpm, phase);
    let mut sums = [0.0f64; 4];
    let mut counts = [0usize; 4];
    for (k, t) in &beats {
        let m = k.rem_euclid(4) as usize;
        if let (Some(s), Some(c)) = (sums.get_mut(m), counts.get_mut(m)) {
            *s += g.downbeat(t + g.lead());
            *c += 1;
        }
    }
    let means: Vec<f64> = sums.iter().zip(counts).map(|(s, c)| s / c.max(1) as f64).collect();
    let mut order: Vec<usize> = (0..4).collect();
    order.sort_by(|a, b| means.get(*b).copied().unwrap_or(0.0).total_cmp(&means.get(*a).copied().unwrap_or(0.0)));
    let (first, second) = (order.first().copied()?, order.get(1).copied()?);
    let (s1, s2) = (means.get(first).copied()?, means.get(second).copied()?);
    (s1 >= 0.2).then(|| (first, ((s1 - s2) / (s1 + 1e-9)).clamp(0.0, 1.0)))
}

// ---- the bar's start ---------------------------------------------------------------------------

/// Which of the four beats from `phase` starts the bar, and how sure (0 to 1): new sounds and
/// crashes come in on a bar's start, and big level jumps (drops) always land on one.
fn downbeat_offset(mel: &[Vec<f32>], fps: f64, bpm: f64, phase: f64, n_beats: usize) -> (usize, f64) {
    let beat = 60.0 / bpm;
    let frames: Vec<usize> =
        (0..n_beats).map(|k| ((phase + k as f64 * beat) * fps).floor().max(0.0) as usize).filter(|f| *f + 1 < mel.len()).collect();
    // Each beat's mean bands (beat j to beat j+1).
    let sync: Vec<Vec<f64>> = frames
        .windows(2)
        .filter_map(|w| {
            let (a, b) = (*w.first()?, *w.get(1)?);
            let span = mel.get(a..b.max(a + 1))?;
            let bands = span.first()?.len();
            Some((0..bands).map(|k| span.iter().map(|f| f64::from(f.get(k).copied().unwrap_or(0.0))).sum::<f64>() / span.len() as f64).collect())
        })
        .collect();
    let n = sync.len();
    if n < 8 {
        return (0, 0.0);
    }
    let change: Vec<f64> = (0..n)
        .map(|j| match (j.checked_sub(1).and_then(|p| sync.get(p)), sync.get(j)) {
            (Some(a), Some(b)) => a.iter().zip(b).map(|(x, y)| (y - x).max(0.0)).sum(),
            _ => 0.0,
        })
        .collect();
    let level: Vec<f64> = sync.iter().map(|s| s.iter().sum::<f64>() / s.len().max(1) as f64).collect();
    let mean = |r: std::ops::Range<usize>| level.get(r.clone()).map_or(0.0, |s| s.iter().sum::<f64>() / s.len().max(1) as f64);
    let mut jumps = vec![0.0; n];
    for k in 4..n.saturating_sub(4) {
        if let Some(j) = jumps.get_mut(k) {
            *j = (mean(k..k + 4) - mean(k - 4..k)).max(0.0);
        }
    }
    // Each zone of big jumps marks one beat: its biggest single-beat rise.
    let step: Vec<f64> =
        (0..n).map(|k| if k == 0 { 0.0 } else { level.get(k).copied().unwrap_or(0.0) - level.get(k - 1).copied().unwrap_or(0.0) }).collect();
    let jump = |k: usize| jumps.get(k).copied().unwrap_or(0.0);
    let mut marks = vec![0.0; n];
    let mut k = 0;
    while k < n {
        if jump(k) > 3.0 {
            let mut end = k;
            while end + 1 < n && jump(end + 1) > 3.0 {
                end += 1;
            }
            let (lo, hi) = ((k.max(1)) - 1, (end + 2).min(n));
            let lo = lo.max(1);
            let best = (lo..hi).max_by(|a, b| step.get(*a).copied().unwrap_or(0.0).total_cmp(&step.get(*b).copied().unwrap_or(0.0))).unwrap_or(lo);
            if let Some(m) = marks.get_mut(best) {
                *m = (k..=end).map(jump).fold(0.0, f64::max);
            }
            k = end + 1;
        } else {
            k += 1;
        }
    }
    let per_offset = |x: &[f64]| {
        let s: Vec<f64> = (0..4).map(|m| x.iter().skip(m).step_by(4).sum::<f64>()).collect();
        let total = s.iter().sum::<f64>() + 1e-9;
        s.into_iter().map(|v| v / total).collect::<Vec<f64>>()
    };
    let (c, j) = (per_offset(&change), per_offset(&marks));
    let scores: Vec<f64> = (0..4).map(|m| c.get(m).copied().unwrap_or(0.0) + 2.0 * j.get(m).copied().unwrap_or(0.0)).collect();
    let mut order: Vec<usize> = (0..4).collect();
    order.sort_by(|a, b| scores.get(*b).copied().unwrap_or(0.0).total_cmp(&scores.get(*a).copied().unwrap_or(0.0)));
    let (first, second) = (order.first().copied().unwrap_or(0), order.get(1).copied().unwrap_or(0));
    let (s1, s2) = (scores.get(first).copied().unwrap_or(0.0), scores.get(second).copied().unwrap_or(0.0));
    (first, ((s1 - s2) / (s1 + 1e-9)).clamp(0.0, 1.0))
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    const RATE: f64 = 44_100.0;

    /// A kick: a falling sine sweep with a fast decay.
    fn kick(out: &mut [f32], at: usize, gain: f32) {
        let n = (0.25 * RATE) as usize;
        let mut ph = 0.0f64;
        for i in 0..n {
            let t = i as f64 / RATE;
            let f = 50.0 + 100.0 * (-t * 30.0).exp();
            ph += std::f64::consts::TAU * f / RATE;
            let env = (-t * 12.0).exp() * (t * 2000.0).min(1.0);
            if let Some(o) = out.get_mut(at + i) {
                *o += (ph.sin() * env) as f32 * gain;
            }
        }
    }

    /// Noise (a hat) of `len` samples at `at`.
    fn hat(out: &mut [f32], at: usize, gain: f32, seed: &mut u64) {
        for i in 0..(0.04 * RATE) as usize {
            *seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
            let r = ((*seed >> 33) as f64 / (1u64 << 31) as f64 - 0.5) as f32;
            let env = (-(i as f32) / (0.01 * RATE as f32)).exp();
            if let Some(o) = out.get_mut(at + i) {
                *o += r * env * gain;
            }
        }
    }

    /// A four-to-the-floor track: `bars` bars at `bpm` from `start` seconds of silence, kicks on
    /// every beat, hats on the off-beats, a crash (loud noise) on every 8th bar's first beat, and
    /// from `drop_bar` on an off-beat bass (the level jumps there).
    fn track(bpm: f64, start: f64, bars: usize, drop_bar: usize) -> Vec<f32> {
        let beat = 60.0 / bpm;
        let total = start + bars as f64 * 4.0 * beat + 2.0;
        let mut out = vec![0.0f32; (total * RATE) as usize];
        let mut seed = 7u64;
        for b in 0..bars * 4 {
            let at = ((start + b as f64 * beat) * RATE) as usize;
            kick(&mut out, at, 0.6);
            hat(&mut out, at + (beat / 2.0 * RATE) as usize, 0.15, &mut seed);
            if b % 32 == 0 {
                hat(&mut out, at, 0.5, &mut seed);
            }
            if b / 4 >= drop_bar {
                for i in 0..(beat * 0.45 * RATE) as usize {
                    let t = i as f64 / RATE;
                    if let Some(o) = out.get_mut(at + (beat * 0.5 * RATE) as usize + i) {
                        *o += (0.25 * (std::f64::consts::TAU * 55.0 * t).sin() * (-t * 2.0).exp()) as f32;
                    }
                }
            }
        }
        out
    }

    #[test]
    fn a_steady_track_gives_its_tempo_beats_and_first_downbeat() {
        for (bpm, start) in [(128.0, 0.5), (140.0, 1.2), (174.0, 0.0), (122.5, 2.0)] {
            let y = track(bpm, start, 48, 16);
            let g = analyse(&y, RATE, &|| false).unwrap();
            assert!((g.bpm - bpm).abs() < 0.02, "{bpm}: {g:?}");
            let beat = 60.0 / bpm;
            // On a beat (within 10 ms of the kicks' start) and on a bar line.
            let beats = (g.first_downbeat - start) / beat;
            assert!((beats - beats.round()).abs() * beat < 0.010, "{bpm}: {g:?}");
            assert_eq!((beats.round() as i64).rem_euclid(4), 0, "{bpm}: the bar's start {g:?}");
            assert!(g.steady && g.drift_ms.is_some_and(|d| d < 10.0), "{bpm}: {g:?}");
            assert!((g.audio_start - start).abs() < 0.05, "{g:?}");
        }
    }

    /// A guide hearing beats `at` (seconds, every `beat`) and bars on every fourth from `bar0`.
    struct Fake {
        at: f64,
        beat: f64,
        bar0: f64,
        end: f64,
    }

    impl Guide for Fake {
        fn spans(&self) -> Vec<(f64, f64)> {
            vec![(0.0, self.end)]
        }
        fn beat(&self, t: f64) -> f64 {
            let d = ((t - self.at) / self.beat + 0.5).rem_euclid(1.0) - 0.5;
            (-(d * self.beat / 0.02).powi(2)).exp()
        }
        fn downbeat(&self, t: f64) -> f64 {
            let d = ((t - self.bar0) / (4.0 * self.beat) + 0.5).rem_euclid(1.0) - 0.5;
            (-(d * 4.0 * self.beat / 0.02).powi(2)).exp()
        }
    }

    #[test]
    fn a_guide_chooses_the_beat_and_the_bar_and_the_kicks_set_the_grid() {
        let (bpm, start) = (130.0, 1.0);
        let beat = 60.0 / bpm;
        let y = track(bpm, start, 48, 16);
        let end = y.len() as f64 / RATE;
        // The guide's beats a few ms off the kicks; its bars on the second beat of the track's.
        let g = Fake { at: start + 0.004, beat, bar0: start + beat, end };
        let got = analyse_guided(&y, RATE, Some(&g), &|| false).unwrap();
        assert!((got.bpm - bpm).abs() < 0.02, "{got:?}");
        let beats = (got.first_downbeat - start) / beat;
        assert!((beats - beats.round()).abs() * beat < 0.010, "on the kicks {got:?}");
        assert_eq!((beats.round() as i64).rem_euclid(4), 1, "the guide's bars {got:?}");
        // A guide hearing the off-beat as the beat: the grid follows it, onto what is there.
        let off = Fake { at: start + beat / 2.0, beat, bar0: start + beat / 2.0, end };
        let got = analyse_guided(&y, RATE, Some(&off), &|| false).unwrap();
        let beats = (got.first_downbeat - start) / beat;
        assert!(((beats - 0.5) - (beats - 0.5).round()).abs() * beat < 0.03, "half a beat on {got:?}");
    }

    #[test]
    fn the_guide_hears_the_true_tempo_over_half_and_two_thirds_of_it_and_fits_its_beats() {
        let beat = 60.0 / 138.0;
        let g = Fake { at: 0.3, beat, bar0: 0.3, end: 240.0 };
        let true_score = guided_phase(&g, 138.0, 0.0).unwrap().0;
        for other in [69.0, 92.0] {
            let s = guided_phase(&g, other, 0.0).map_or(f64::NEG_INFINITY, |s| s.0);
            assert!(true_score > s + 0.3, "{other}: {s} vs {true_score}");
        }
        // From a tempo a little off, the line through its beats.
        let fit = guided_fit(&g, 137.97, 0.31).unwrap();
        assert_eq!(fit.bpm, 138.0, "{fit:?}");
        let off = (fit.phase - 0.3) / beat;
        assert!((off - off.round()).abs() * beat < 0.003, "{fit:?}");
        assert!(fit.drift_ms < 3.0, "{fit:?}");
        // Too little heard: no fit.
        assert!(guided_fit(&Fake { at: 0.3, beat, bar0: 0.3, end: 20.0 }, 138.0, 0.3).is_none());
    }

    #[test]
    fn tempos_fold_into_the_dance_range() {
        assert_eq!(fold_bpm(70.0), 140.0);
        assert_eq!(fold_bpm(280.0), 140.0);
        assert_eq!(fold_bpm(176.0), 88.0);
        assert_eq!(fold_bpm(128.0), 128.0);
        assert!(fold_bpm(f64::NAN).is_nan());
    }

    #[test]
    fn silence_too_short_or_a_bad_rate_has_no_grid() {
        assert_eq!(analyse(&vec![0.0; (RATE * 4.0) as usize], RATE, &|| false), None);
        assert_eq!(analyse(&[0.1; 100], 0.0, &|| false), None);
        assert_eq!(analyse(&track(128.0, 0.0, 16, 99), RATE, &|| true), None, "cancelled");
        // Silence long enough: a grid of nothing, never steady.
        let g = analyse(&vec![0.0; (RATE * 20.0) as usize], RATE, &|| false);
        assert!(g.as_ref().is_none_or(|g| !g.steady), "{g:?}");
    }

    #[test]
    fn mel_scale_round_trips() {
        for f in [0.0, 200.0, 999.0, 1000.0, 4000.0, 11_025.0] {
            assert!((mel_to_hz(hz_to_mel(f)) - f).abs() < 1e-6);
        }
    }

    #[test]
    fn kicks_are_found_where_they_start() {
        let mut y = vec![0.0f32; (RATE * 3.0) as usize];
        for at in [0.5, 1.0, 1.5, 2.0] {
            kick(&mut y, (at * RATE) as usize, 0.8);
        }
        let k = kick_attacks(&y, RATE, 0.25);
        assert_eq!(k.len(), 4, "{k:?}");
        for (got, want) in k.iter().zip([0.5, 1.0, 1.5, 2.0]) {
            assert!((got - want).abs() < 0.012, "{k:?}");
        }
    }
}
