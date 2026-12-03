//! A track's key and what its energy is made of, from its audio alone.
//!
//! Key: the track's harmony as a chroma vector (how much of each of the twelve notes is heard,
//! octaves folded) over five octaves from C2, each moment weighted alike, with the track's tuning
//! (its offset from A = 440 Hz) found first. The vector is correlated with a major and a minor key
//! profile in each of the twelve keys; the best is the key, the gap to the second its
//! confidence.

use rustfft::FftPlanner;
use rustfft::num_complex::Complex;

/// Notes, from C.
pub const PITCHES: [&str; 12] = ["C", "C#", "D", "D#", "E", "F", "F#", "G", "G#", "A", "A#", "B"];

/// A key profile: how strongly each degree of a major and of a minor scale is heard (from its
/// tonic).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Profile {
    pub name: &'static str,
    pub major: [f64; 12],
    pub minor: [f64; 12],
}

/// Krumhansl and Kessler's probe-tone ratings (1982).
pub const KRUMHANSL: Profile = Profile {
    name: "krumhansl",
    major: [6.35, 2.23, 3.48, 2.33, 4.38, 4.09, 2.52, 5.19, 2.39, 3.66, 2.29, 2.88],
    minor: [6.33, 2.68, 3.52, 5.38, 2.60, 3.53, 2.54, 4.75, 3.98, 2.69, 3.34, 3.17],
};

/// Temperley's (1999) revision of them.
pub const TEMPERLEY: Profile = Profile {
    name: "temperley",
    major: [5.0, 2.0, 3.5, 2.0, 4.5, 4.0, 2.0, 4.5, 2.0, 3.5, 1.5, 4.0],
    minor: [5.0, 2.0, 3.5, 4.5, 2.0, 4.0, 2.0, 4.5, 3.5, 2.0, 1.5, 4.0],
};

/// Scale degrees only (the tonic triad doubled): what dance music's sparse harmony mostly holds.
pub const TRIADS: Profile = Profile {
    name: "triads",
    major: [2.0, 0.0, 1.0, 0.0, 2.0, 1.0, 0.0, 2.0, 0.0, 1.0, 0.0, 1.0],
    minor: [2.0, 0.0, 1.0, 2.0, 0.0, 1.0, 0.0, 2.0, 1.0, 0.0, 1.0, 0.0],
};

/// A key: the tonic (0 = C) and mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Key {
    pub tonic: u8,
    pub minor: bool,
}

impl Key {
    /// The Camelot wheel's code: A minor is 8A, C major 8B.
    pub fn camelot(self) -> String {
        let major_pc = if self.minor { (u32::from(self.tonic) + 3) % 12 } else { u32::from(self.tonic) % 12 };
        let n = (major_pc * 7 + 8) % 12;
        format!("{}{}", if n == 0 { 12 } else { n }, if self.minor { 'A' } else { 'B' })
    }

    /// Its name: "A" for A major, "Am" for A minor.
    pub fn name(self) -> String {
        format!("{}{}", PITCHES.get(usize::from(self.tonic % 12)).copied().unwrap_or("?"), if self.minor { "m" } else { "" })
    }
}

/// A key found, and how sure (the best key's correlation less the second's).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct KeyEstimate {
    pub key: Key,
    pub confidence: f64,
}

/// The track's chroma (C to B, summing to 1; all zero for no harmony) and tuning (cents from
/// A = 440 Hz).
#[derive(Debug, Clone, PartialEq)]
pub struct Chroma {
    pub notes: [f64; 12],
    pub tuning_cents: f64,
}

/// The notes the harmony is read over: C2 (MIDI 36) to B6 (95), five octaves.
const LOW_NOTE: i32 = 36;
const NOTES: usize = 60;
/// Frames under this share of the loudest's level hold no harmony worth reading.
const QUIET: f64 = 0.01;

/// The chroma of `mono` at `rate` Hz; `None` when it is too short or silent, or `cancel` says stop.
///
/// Each frame's spectrum is gathered into semitone bands (each FFT bin shared between the two
/// nearest notes, the track's tuning taken off), the bands folded into the twelve notes, the
/// frame scaled so its strongest note is 1 (every moment counts alike, a drop no more than a
/// breakdown), and the frames averaged.
pub fn chroma(mono: &[f32], rate: f64, cancel: &dyn Fn() -> bool) -> Option<Chroma> {
    if !(rate.is_finite() && rate >= 4000.0) {
        return None;
    }
    // About 2.7 Hz a bin at any rate (a semitone at C2 is 3.9 Hz).
    let n_fft = ((rate / 2.7).log2().ceil().exp2() as usize).max(1024);
    let hop = n_fft / 4;
    if mono.len() < n_fft {
        return None;
    }
    let fft = FftPlanner::<f64>::new().plan_fft_forward(n_fft);
    let window: Vec<f64> = (0..n_fft).map(|k| 0.5 - 0.5 * (std::f64::consts::TAU * k as f64 / n_fft as f64).cos()).collect();
    let bin_hz = rate / n_fft as f64;
    let note_hz = |m: f64| 440.0 * ((m - 69.0) / 12.0).exp2();
    let (lo, hi) = (
        ((note_hz(f64::from(LOW_NOTE) - 0.5) / bin_hz).floor() as usize).max(1),
        ((note_hz(f64::from(LOW_NOTE) + NOTES as f64 - 0.5) / bin_hz).ceil() as usize).min(n_fft / 2 - 1),
    );
    let mut buf = vec![Complex::new(0.0, 0.0); n_fft];
    let mut spectra: Vec<Vec<f64>> = Vec::new();
    let mut start = 0;
    while start + n_fft <= mono.len() {
        if spectra.len().is_multiple_of(64) && cancel() {
            return None;
        }
        for (k, z) in buf.iter_mut().enumerate() {
            let x = mono.get(start + k).map_or(0.0, |v| f64::from(*v));
            *z = Complex::new(if x.is_finite() { x } else { 0.0 } * window.get(k).copied().unwrap_or(0.0), 0.0);
        }
        fft.process(&mut buf);
        spectra.push(buf.get(lo..=hi).unwrap_or(&[]).iter().map(|z| z.norm()).collect());
        start += hop;
    }
    let level = |s: &Vec<f64>| s.iter().map(|m| m * m).sum::<f64>();
    let top = spectra.iter().map(level).fold(0.0, f64::max);
    if top <= 0.0 {
        return None;
    }
    let loud: Vec<&Vec<f64>> = spectra.iter().filter(|s| level(s) >= QUIET * top).collect();
    // The tuning: the spectral peaks' offsets from the equal-tempered notes, averaged on the
    // circle, each weighted by its level.
    let (mut sx, mut sy) = (0.0, 0.0);
    for s in &loud {
        for k in 1..s.len().saturating_sub(1) {
            let (a, b, c) = (s[k - 1], s[k], s[k + 1]);
            if b > a && b >= c {
                let (la, lb, lc) = (a.max(1e-12).ln(), b.max(1e-12).ln(), c.max(1e-12).ln());
                let d = la - 2.0 * lb + lc;
                let off = if d.abs() > 1e-12 { (0.5 * (la - lc) / d).clamp(-0.5, 0.5) } else { 0.0 };
                let f = (lo + k) as f64 * bin_hz + off * bin_hz;
                let semis = 12.0 * (f / 440.0).log2();
                let ang = std::f64::consts::TAU * (semis - semis.round());
                sx += b * ang.cos();
                sy += b * ang.sin();
            }
        }
    }
    let tuning = sy.atan2(sx) / std::f64::consts::TAU;
    // Each bin's share of its two nearest semitone bands.
    let shares: Vec<(usize, f64, usize, f64)> = (lo..=hi)
        .map(|k| {
            let m = 69.0 + 12.0 * ((k as f64 * bin_hz) / 440.0).log2() - tuning - f64::from(LOW_NOTE);
            let below = m.floor();
            let frac = m - below;
            let i = below.max(0.0) as usize;
            (i, 1.0 - frac, i + 1, frac)
        })
        .collect();
    let mut notes = [0.0f64; 12];
    let mut counted = 0usize;
    for s in &loud {
        let mut bands = [0.0f64; NOTES];
        for (m, (i, wi, j, wj)) in s.iter().zip(&shares) {
            if let Some(b) = bands.get_mut(*i) {
                *b += m * wi;
            }
            if let Some(b) = bands.get_mut(*j) {
                *b += m * wj;
            }
        }
        let mut frame = [0.0f64; 12];
        for (n, b) in bands.iter().enumerate() {
            if let Some(f) = frame.get_mut((n + LOW_NOTE as usize) % 12) {
                *f += b;
            }
        }
        let peak = frame.iter().copied().fold(0.0, f64::max);
        if peak > 0.0 {
            notes.iter_mut().zip(frame).for_each(|(n, f)| *n += f / peak);
            counted += 1;
        }
    }
    if counted == 0 {
        return None;
    }
    let total: f64 = notes.iter().sum();
    notes.iter_mut().for_each(|n| *n /= total.max(1e-12));
    Some(Chroma { notes, tuning_cents: tuning * 100.0 })
}

fn correlation(a: &[f64; 12], b: &[f64; 12]) -> f64 {
    let (ma, mb) = (a.iter().sum::<f64>() / 12.0, b.iter().sum::<f64>() / 12.0);
    let (mut num, mut da, mut db) = (0.0, 0.0, 0.0);
    for (x, y) in a.iter().zip(b) {
        num += (x - ma) * (y - mb);
        da += (x - ma).powi(2);
        db += (y - mb).powi(2);
    }
    if da <= 0.0 || db <= 0.0 { 0.0 } else { num / (da * db).sqrt() }
}

/// How much minor keys are favoured: dance music is mostly minor, and leaves out the third that
/// tells minor from major. Mixed In Key put 162 of a DJ's 164 electronic tracks in minor keys; with
/// this, djforge's key matched its on 68 % (83 % a key that mixes with it), mixforge's on 52 %.
pub const MINOR_BIAS: f64 = 0.15;

/// The key of `mono` at `rate` Hz: Krumhansl's profiles, minor keys favoured by [`MINOR_BIAS`].
pub fn key(mono: &[f32], rate: f64, cancel: &dyn Fn() -> bool) -> Option<KeyEstimate> {
    key_biased(&chroma(mono, rate, cancel)?, &KRUMHANSL, MINOR_BIAS)
}

/// The key whose `profile` best fits `chroma`; `None` for no harmony.
pub fn key_of(chroma: &Chroma, profile: &Profile) -> Option<KeyEstimate> {
    key_biased(chroma, profile, 0.0)
}

/// [`key_of`], minor keys' correlations raised by `minor_bias`.
pub fn key_biased(chroma: &Chroma, profile: &Profile, minor_bias: f64) -> Option<KeyEstimate> {
    if chroma.notes.iter().all(|n| *n <= 0.0) {
        return None;
    }
    let mut scores: Vec<(f64, Key)> = Vec::with_capacity(24);
    for tonic in 0..12u8 {
        for minor in [false, true] {
            let base = if minor { &profile.minor } else { &profile.major };
            let mut rolled = [0.0; 12];
            for (i, r) in rolled.iter_mut().enumerate() {
                *r = base.get((i + 12 - usize::from(tonic)) % 12).copied().unwrap_or(0.0);
            }
            scores.push((correlation(&chroma.notes, &rolled) + if minor { minor_bias } else { 0.0 }, Key { tonic, minor }));
        }
    }
    scores.sort_by(|a, b| b.0.total_cmp(&a.0));
    let (best, second) = (scores.first()?, scores.get(1)?);
    Some(KeyEstimate { key: best.1, confidence: (best.0 - second.0).max(0.0) })
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    const RATE: f64 = 44_100.0;

    /// Chords (MIDI note numbers), each `secs` long, as sawtooth-ish tones, looped `times`.
    fn chords(prog: &[&[u8]], secs: f64, times: usize, detune_cents: f64) -> Vec<f32> {
        let mut out = Vec::new();
        for _ in 0..times {
            for chord in prog {
                let n = (secs * RATE) as usize;
                for i in 0..n {
                    let t = i as f64 / RATE;
                    let v: f64 = chord
                        .iter()
                        .map(|m| {
                            let f = 440.0 * ((f64::from(*m) - 69.0 + detune_cents / 100.0) / 12.0).exp2();
                            (1..=4).map(|h| (std::f64::consts::TAU * f * h as f64 * t).sin() / h as f64).sum::<f64>()
                        })
                        .sum();
                    out.push((v * 0.1) as f32);
                }
            }
        }
        out
    }

    #[test]
    fn camelot_codes_follow_the_wheel() {
        assert_eq!(Key { tonic: 9, minor: true }.camelot(), "8A");
        assert_eq!(Key { tonic: 0, minor: false }.camelot(), "8B");
        assert_eq!(Key { tonic: 7, minor: false }.camelot(), "9B");
        assert_eq!(Key { tonic: 4, minor: true }.camelot(), "9A");
        assert_eq!(Key { tonic: 5, minor: false }.camelot(), "7B");
        assert_eq!(Key { tonic: 6, minor: false }.camelot(), "2B");
        assert_eq!(Key { tonic: 9, minor: true }.name(), "Am");
    }

    #[test]
    fn a_minor_and_a_major_progression_give_their_keys_even_detuned() {
        // Am F C G (vi IV I V in C reads as A minor when it starts and rests on Am).
        let am: &[&[u8]] = &[&[45, 57, 60, 64], &[41, 57, 60, 65], &[45, 57, 60, 64], &[40, 55, 59, 64]];
        for detune in [0.0, 30.0] {
            let c = chroma(&chords(am, 1.0, 6, detune), RATE, &|| false).unwrap();
            assert!((c.tuning_cents - detune).abs() < 8.0, "{detune}: {c:?}");
            let k = key_of(&c, &KRUMHANSL).unwrap();
            assert_eq!(k.key.camelot(), "8A", "{detune}: {k:?} {c:?}");
        }
        // D major: D G A D.
        let d: &[&[u8]] = &[&[50, 62, 66, 69], &[43, 59, 62, 67], &[45, 61, 64, 69], &[50, 62, 66, 69]];
        let k = key_of(&chroma(&chords(d, 1.0, 6, 0.0), RATE, &|| false).unwrap(), &KRUMHANSL).unwrap();
        assert_eq!(k.key.name(), "D", "{k:?}");
    }

    #[test]
    fn silence_or_noise_free_audio_has_no_key() {
        assert!(chroma(&vec![0.0; 100_000], RATE, &|| false).is_none());
        assert!(chroma(&[0.1; 100], RATE, &|| false).is_none());
        let c = Chroma { notes: [0.0; 12], tuning_cents: 0.0 };
        assert!(key_of(&c, &KRUMHANSL).is_none());
    }
}
