//! A track's loudness and energy level (1 to 10, as DJs rate it), from its audio and tempo.
//!
//! Loudness is ITU-R BS.1770 / EBU R128: the integrated loudness, and the loud parts' (the 90th
//! percentile of its 3-second short-term loudness: the drops). The energy level rises with the
//! tempo, the loud parts' loudness and the brightness (the share of the sound above 4 kHz: hats,
//! leads, risers). Its weights were fitted to Mixed In Key's energy levels on a DJ's library of
//! electronic music (164 tracks, levels 4 to 8: 60 % exact and 99 % within one level, each track
//! left out of the fit that rated it), and its terms are all ones a DJ hears as energy, so it
//! carries over to slower, quieter or darker music.

use crate::meter::LoudnessMeter;
use rustfft::FftPlanner;
use rustfft::num_complex::Complex;

/// The energy level's weights: constant, per BPM, per LUFS of the loud parts, per share of the
/// sound above 4 kHz.
const W_CONST: f64 = 6.683;
const W_BPM: f64 = 0.0136;
const W_LOUD: f64 = 0.1823;
const W_BRIGHT: f64 = 6.977;
/// Above this the sound is "bright" (Hz).
const BRIGHT_HZ: f64 = 4000.0;

/// What [`measure`] found.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Energy {
    /// 1 to 10.
    pub level: u8,
    /// Integrated loudness (LUFS).
    pub lufs: f64,
    /// The loud parts' loudness (LUFS).
    pub loud_lufs: f64,
    /// The share of the sound above 4 kHz (0 to 1).
    pub brightness: f64,
}

/// The energy level of a track at `bpm` whose loud parts measure `loud_lufs` and whose
/// brightness is `brightness`.
pub fn level(bpm: f64, loud_lufs: f64, brightness: f64) -> u8 {
    let bpm = if bpm.is_finite() && bpm > 0.0 { bpm } else { 125.0 };
    let v = W_CONST + W_BPM * bpm + W_LOUD * loud_lufs.max(-60.0) + W_BRIGHT * brightness.clamp(0.0, 1.0);
    if v.is_finite() { v.round().clamp(1.0, 10.0) as u8 } else { 1 }
}

/// The loudness and energy of `channels` at `rate` Hz, played at `bpm` (its own tempo; `None`
/// leaves the tempo out, as at 125). `None` for silence, a bad rate, or when `cancel` says stop.
pub fn measure(channels: &[&[f32]], rate: f64, bpm: Option<f64>, cancel: &dyn Fn() -> bool) -> Option<Energy> {
    if !(rate.is_finite() && rate >= 4000.0) || channels.is_empty() {
        return None;
    }
    let frames = channels.iter().map(|c| c.len()).max().unwrap_or(0);
    let mut meter = LoudnessMeter::new(rate as f32, channels.len());
    let block = (rate * 3.0) as usize;
    let mut short: Vec<f64> = Vec::new();
    let mut at = 0;
    while at < frames {
        if cancel() {
            return None;
        }
        let n = block.min(frames - at);
        let io: Vec<Vec<f32>> = channels.iter().map(|c| c.get(at..at + n).map_or_else(|| vec![0.0; n], <[f32]>::to_vec)).collect();
        meter.process(&io, n);
        let s = f64::from(meter.short_term_lufs());
        if s.is_finite() && s > -70.0 {
            short.push(s);
        }
        at += n;
    }
    let lufs = f64::from(meter.integrated_lufs());
    if short.is_empty() || !lufs.is_finite() {
        return None;
    }
    short.sort_by(f64::total_cmp);
    let loud_lufs = short.get(((short.len() - 1) as f64 * 0.9).round() as usize).copied().unwrap_or(lufs);
    let brightness = brightness(channels, rate, cancel)?;
    let level = level(bpm.unwrap_or(125.0), loud_lufs, brightness);
    Some(Energy { level, lufs, loud_lufs, brightness })
}

/// The share of the sound's energy above [`BRIGHT_HZ`] (4096-point frames, back to back).
fn brightness(channels: &[&[f32]], rate: f64, cancel: &dyn Fn() -> bool) -> Option<f64> {
    let n_fft = 4096;
    let frames = channels.iter().map(|c| c.len()).max().unwrap_or(0);
    let fft = FftPlanner::<f32>::new().plan_fft_forward(n_fft);
    let window: Vec<f32> = (0..n_fft).map(|k| 0.5 - 0.5 * (std::f32::consts::TAU * k as f32 / n_fft as f32).cos()).collect();
    let split = (BRIGHT_HZ * n_fft as f64 / rate).round() as usize;
    let (mut bright, mut all) = (0.0f64, 0.0f64);
    let mut buf = vec![Complex::new(0.0f32, 0.0); n_fft];
    let mut start = 0;
    while start + n_fft <= frames {
        if (start / n_fft).is_multiple_of(256) && cancel() {
            return None;
        }
        for (k, z) in buf.iter_mut().enumerate() {
            let x: f32 = channels.iter().map(|c| c.get(start + k).copied().filter(|v| v.is_finite()).unwrap_or(0.0)).sum();
            *z = Complex::new(x * window.get(k).copied().unwrap_or(0.0), 0.0);
        }
        fft.process(&mut buf);
        for (k, z) in buf.iter().take(n_fft / 2).enumerate() {
            let e = f64::from(z.norm_sqr());
            all += e;
            if k >= split {
                bright += e;
            }
        }
        start += n_fft;
    }
    (all > 0.0).then(|| bright / all)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn energy_rises_with_tempo_loudness_and_brightness_within_one_to_ten() {
        let mid = level(140.0, -12.0, 0.04);
        assert_eq!(mid, 7, "a typical trance track");
        assert!(level(90.0, -20.0, 0.01) < mid, "slow, quiet and dark");
        assert!(level(150.0, -8.0, 0.08) >= mid);
        assert_eq!(level(400.0, 0.0, 1.0), 10);
        assert_eq!(level(20.0, -60.0, 0.0), 1);
        assert_eq!(level(f64::NAN, f64::NAN, f64::NAN), 1);
    }

    #[test]
    fn a_tone_is_measured_and_noise_is_brighter_than_bass() {
        let rate = 44_100.0;
        let bass: Vec<f32> = (0..(rate as usize * 10)).map(|i| (std::f32::consts::TAU * 60.0 * i as f32 / rate as f32).sin() * 0.5).collect();
        let mut seed = 1u64;
        let noise: Vec<f32> = (0..(rate as usize * 10))
            .map(|_| {
                seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
                ((seed >> 33) as f32 / (1u64 << 31) as f32 - 0.5) * 0.5
            })
            .collect();
        let b = measure(&[&bass, &bass], rate, Some(128.0), &|| false).unwrap();
        let n = measure(&[&noise, &noise], rate, Some(128.0), &|| false).unwrap();
        assert!(b.brightness < 0.01 && n.brightness > 0.4, "{b:?} {n:?}");
        assert!(b.lufs < 0.0 && b.lufs > -20.0, "{b:?}");
        assert!(n.level > b.level);
        assert!(measure(&[&vec![0.0; 441_000]], rate, None, &|| false).is_none(), "silence");
        assert!(measure(&[], rate, None, &|| false).is_none());
    }
}
