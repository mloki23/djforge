//! A dance track's structure for DJs: its 8-bar phrases, labelled intro, groove, break, build,
//! drop and outro, from its audio and its beat grid. Quick (one pass of two filters over the
//! audio), so a deck can show it the moment a track loads.
//!
//! Each bar's bass (below ~150 Hz), whole and treble energy are measured, the bars grouped into
//! phrases of [`PHRASE_BARS`] on the grid (starting on its first downbeat, or four bars on when
//! the music changes there), and each phrase compared with the track's loud parts:
//! - full (its bass and level near the loudest): a groove, or a drop when it follows a
//!   breakdown or buildup;
//! - before the first full phrase with its treble in (hats and leads): the intro; after the
//!   last: the outro;
//! - in between, without the bass: a breakdown, its last phrase a buildup when its level
//!   climbs; an intro's last phrase too, when it climbs into the first full one.
//!
//! The labels follow electronic music's building blocks: Intro, Buildup, Drop, Groove,
//! Breakdown, Buildup, Drop, Outro.
//!
//! Phrases with the same label in a row make one section.

/// Bars in a phrase.
pub const PHRASE_BARS: i64 = 8;

/// A section: where it starts and ends (samples) and its label (`intro`, `buildup`, `drop`,
/// `groove`, `breakdown` or `outro`).
#[derive(Debug, Clone, PartialEq)]
pub struct Section {
    pub start: f64,
    pub end: f64,
    pub label: &'static str,
}

/// Bass below this (Hz) is the bass.
const BASS_HZ: f64 = 150.0;
/// Treble above this (Hz).
const TREBLE_HZ: f64 = 2000.0;
/// A phrase is full when its bass and level are within these (dB) of the track's loud parts.
const FULL_BASS_DB: f64 = -2.5;
const FULL_LEVEL_DB: f64 = -3.0;
/// Bass this far (dB) under the loud parts is none (a break).
const NO_BASS_DB: f64 = -9.0;
/// A phrase whose last bars are this much (dB) louder than its first climbs (a build).
const CLIMB_DB: f64 = 3.0;
/// A drop goes on while its phrases stay within this (dB) of its first, for at most
/// [`DROP_PHRASES`]; a full phrase after that is a groove.
const DROP_HOLD_DB: f64 = 2.5;
const DROP_PHRASES: usize = 4;
/// An intro or outro's treble sits this far (dB) under the track's bright parts.
const DIM_TREBLE_DB: f64 = -3.0;
/// Fewer bars than this and there is no structure to tell.
const MIN_BARS: i64 = 16;

/// One bar's mean energies.
#[derive(Debug, Clone, Copy, Default)]
struct Bar {
    bass: f64,
    level: f64,
    treble: f64,
}

/// The sections of the audio `channels` (planar, at `rate` Hz) on a grid with its first downbeat
/// at sample `first` and bars `bar` samples long. Empty when the grid or the audio does not
/// serve (under [`MIN_BARS`] bars).
pub fn sections(channels: &[&[f32]], rate: f64, first: f64, bar: f64) -> Vec<Section> {
    let n = channels.iter().map(|c| c.len()).max().unwrap_or(0);
    if !(rate.is_finite() && rate > 0.0 && first.is_finite() && bar.is_finite() && bar >= 1.0) || n == 0 {
        return Vec::new();
    }
    let total = n as f64;
    // Bars k cover [first + k*bar, first + (k+1)*bar); the first is the partial bar before the
    // first downbeat (when there is audio before it).
    let k0 = -((first / bar).ceil() as i64);
    let k1 = ((total - first) / bar).ceil() as i64;
    if k1 - k0 < MIN_BARS || k1 - k0 > 1_000_000 {
        return Vec::new();
    }
    let bars = measure(channels, n, rate, first, bar, k0, k1);
    let at = |k: i64| (first + k as f64 * bar).clamp(0.0, total);
    // Phrases from the first downbeat, else four bars on when the music changes more there.
    let offset = if boundary_change(&bars, k0, 4) > 1.3 * boundary_change(&bars, k0, 0) { 4 } else { 0 };
    let mut phrases: Vec<(i64, i64)> = Vec::new();
    let mut k = k0;
    while k < k1 {
        let next = (k - offset).div_euclid(PHRASE_BARS) * PHRASE_BARS + offset + PHRASE_BARS;
        let next = if next - k < 1 { k + 1 } else { next };
        phrases.push((k, next.min(k1)));
        k = next.min(k1);
    }
    // A stub (under half a phrase) at either end joins its neighbour.
    if phrases.len() > 1
        && let (Some(&(a, b)), Some(&(_, d))) = (phrases.first(), phrases.get(1))
        && b - a < PHRASE_BARS / 2
    {
        phrases.drain(..2);
        phrases.insert(0, (a, d));
    }
    if phrases.len() > 1
        && let Some(&(c, d)) = phrases.last()
        && d - c < PHRASE_BARS / 2
    {
        phrases.pop();
        if let Some(l) = phrases.last_mut() {
            l.1 = d;
        }
    }
    let labels = label(&phrases.iter().map(|&(a, b)| features(&bars, k0, a, b)).collect::<Vec<_>>());
    let mut out: Vec<Section> = Vec::new();
    for (&(a, b), l) in phrases.iter().zip(labels) {
        match out.last_mut() {
            Some(s) if s.label == l => s.end = at(b),
            _ => out.push(Section { start: at(a), end: at(b), label: l }),
        }
    }
    if let Some(s) = out.first_mut() {
        s.start = 0.0;
    }
    if let Some(s) = out.last_mut() {
        s.end = total;
    }
    out.retain(|s| s.end > s.start);
    out
}

/// Each bar's energies (bars `k0..k1`), the channels mixed to mono.
fn measure(channels: &[&[f32]], n: usize, rate: f64, first: f64, bar: f64, k0: i64, k1: i64) -> Vec<Bar> {
    let pole = |hz: f64| (-2.0 * std::f64::consts::PI * hz / rate).exp();
    let (a_bass, a_treble) = (pole(BASS_HZ), pole(TREBLE_HZ));
    let (mut b1, mut b2, mut t1) = (0.0f64, 0.0f64, 0.0f64);
    let count = usize::try_from(k1 - k0).unwrap_or(0);
    let mut sums = vec![(Bar::default(), 0usize); count];
    let ch = channels.len().max(1) as f64;
    for i in 0..n {
        let x = channels.iter().map(|c| c.get(i).copied().unwrap_or(0.0)).map(f64::from).sum::<f64>() / ch;
        let x = if x.is_finite() { x } else { 0.0 };
        // Two one-pole low-passes for the bass; the treble is what a third leaves above it.
        b1 = x + a_bass * (b1 - x);
        b2 = b1 + a_bass * (b2 - b1);
        t1 = x + a_treble * (t1 - x);
        let hi = x - t1;
        let k = ((i as f64 - first) / bar).floor() as i64 - k0;
        if let Some((s, c)) = usize::try_from(k).ok().and_then(|k| sums.get_mut(k)) {
            s.bass += b2 * b2;
            s.level += x * x;
            s.treble += hi * hi;
            *c += 1;
        }
    }
    sums.into_iter()
        .map(|(s, c)| {
            let c = c.max(1) as f64;
            Bar { bass: s.bass / c, level: s.level / c, treble: s.treble / c }
        })
        .collect()
}

fn db(x: f64) -> f64 {
    10.0 * x.max(1e-12).log10()
}

/// How much the music changes across the phrase starts (phrases from bar `offset`): the bass
/// and level of the two bars either side, in dB.
fn boundary_change(bars: &[Bar], k0: i64, offset: i64) -> f64 {
    let get = |k: i64| usize::try_from(k - k0).ok().and_then(|i| bars.get(i));
    let mean = |a: i64, b: i64| {
        let v: Vec<&Bar> = (a..b).filter_map(get).collect();
        let n = v.len().max(1) as f64;
        (db(v.iter().map(|x| x.bass).sum::<f64>() / n), db(v.iter().map(|x| x.level).sum::<f64>() / n))
    };
    let last = k0 + bars.len() as i64;
    let mut k = offset + PHRASE_BARS;
    let mut sum = 0.0;
    while k + 2 <= last {
        if k - 2 >= k0 {
            let (b0, l0) = mean(k - 2, k);
            let (b1, l1) = mean(k, k + 2);
            sum += (b1 - b0).abs() + (l1 - l0).abs();
        }
        k += PHRASE_BARS;
    }
    sum
}

/// A phrase's energies (bars `a..b`) and whether it climbs.
#[derive(Debug, Clone, Copy)]
struct Phrase {
    treble: f64,
    bass: f64,
    level: f64,
    climbs: bool,
}

fn features(bars: &[Bar], k0: i64, a: i64, b: i64) -> Phrase {
    let v: Vec<Bar> = (a..b).filter_map(|k| usize::try_from(k - k0).ok().and_then(|i| bars.get(i)).copied()).collect();
    let n = v.len().max(1) as f64;
    let level = |s: &[Bar]| db(s.iter().map(|x| x.level + x.treble).sum::<f64>() / s.len().max(1) as f64);
    let edge = (v.len() / 4).max(1);
    let climbs = v.len() >= 4 && level(v.get(v.len() - edge..).unwrap_or(&[])) - level(v.get(..edge).unwrap_or(&[])) > CLIMB_DB;
    Phrase {
        treble: v.iter().map(|x| x.treble).sum::<f64>() / n,
        bass: v.iter().map(|x| x.bass).sum::<f64>() / n,
        level: v.iter().map(|x| x.level).sum::<f64>() / n,
        climbs,
    }
}

/// The value 85% of the way up `xs`.
fn loud(xs: impl Iterator<Item = f64>) -> f64 {
    let mut v: Vec<f64> = xs.filter(|x| x.is_finite()).collect();
    v.sort_by(f64::total_cmp);
    let i = ((v.len().saturating_sub(1)) as f64 * 0.85).round() as usize;
    v.get(i).copied().unwrap_or(0.0)
}

/// Each phrase's label.
fn label(p: &[Phrase]) -> Vec<&'static str> {
    let (bass_ref, level_ref) = (loud(p.iter().map(|x| x.bass)), loud(p.iter().map(|x| x.level)));
    let bass = |x: &Phrase| db(x.bass) - db(bass_ref);
    let full: Vec<bool> = p.iter().map(|x| bass(x) > FULL_BASS_DB && db(x.level) - db(level_ref) > FULL_LEVEL_DB).collect();
    let (Some(first_full), Some(last_full)) = (full.iter().position(|f| *f), full.iter().rposition(|f| *f)) else {
        return vec!["groove"; p.len()];
    };
    // The intro runs until the music is full and bright (its hats and leads in: an intro's
    // beat often has the bass already), within the first third; the outro likewise from the end.
    let treble_ref = loud(p.iter().map(|x| x.treble));
    let bright = |i: usize| full.get(i).copied().unwrap_or(false) && p.get(i).is_some_and(|x| db(x.treble) - db(treble_ref) > DIM_TREBLE_DB);
    let n = p.len();
    let first = (0..n).find(|i| bright(*i)).filter(|i| *i <= n / 3).unwrap_or(first_full).max(first_full);
    let last = (0..n).rev().find(|i| bright(*i)).filter(|i| *i >= n - n / 3).unwrap_or(last_full).min(last_full);
    let (first, last) = if first <= last { (first, last) } else { (first_full, last_full) };
    let mut out = vec!["groove"; p.len()];
    for (i, o) in out.iter_mut().enumerate() {
        if i < first {
            *o = "intro";
        } else if i > last {
            *o = "outro";
        }
    }
    // The middle: breaks where the bass goes (a build where the last of them climbs), and a
    // drop on the full phrases after a break.
    let mut i = first;
    let mut drop_from: Option<(usize, f64)> = None;
    // An intro that climbs into the first full phrase: its last phrase builds up, and the music
    // drops there (Intro → Buildup → Drop).
    if first >= 2 && p.get(first - 1).is_some_and(|x| x.climbs) {
        if let Some(o) = out.get_mut(first - 1) {
            *o = "buildup";
        }
        drop_from = Some((first, p.get(first).map_or(0.0, |x| db(x.level))));
    }
    while i <= last {
        let x = p.get(i).copied();
        if full.get(i).copied().unwrap_or(false) {
            let lvl = x.map_or(0.0, |x| db(x.level));
            match drop_from {
                Some((from, l0)) if i - from < DROP_PHRASES && lvl >= l0 - DROP_HOLD_DB => {
                    if let Some(o) = out.get_mut(i) {
                        *o = "drop";
                    }
                }
                _ => drop_from = None,
            }
            i += 1;
            continue;
        }
        // A run of phrases that are not full: a drop before it has ended.
        drop_from = None;
        let start = i;
        while i <= last && !full.get(i).copied().unwrap_or(true) {
            i += 1;
        }
        let run = start..i;
        let bassless = run.clone().any(|k| p.get(k).is_some_and(|x| bass(x) < NO_BASS_DB));
        if !bassless {
            continue; // lighter, but the bass plays on: still the groove.
        }
        for k in run.clone() {
            if let Some(o) = out.get_mut(k) {
                *o = "breakdown";
            }
        }
        if let Some(o) = out.get_mut(i - 1).filter(|_| p.get(i - 1).is_some_and(|x| x.climbs)) {
            *o = "buildup";
        }
        // The full phrase after it drops.
        if i <= last {
            drop_from = Some((i, p.get(i).map_or(0.0, |x| db(x.level))));
            if let Some(o) = out.get_mut(i) {
                *o = "drop";
            }
            i += 1;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const RATE: f64 = 4000.0;
    /// 120 bpm: a beat is half a second, a bar two.
    const BEAT: f64 = RATE / 2.0;
    const BAR: f64 = BEAT * 4.0;

    /// The parts of a track, in order: (bars, kick, bass, hats, pad, riser).
    fn track(parts: &[(i64, f32, f32, f32, f32, bool)], lead_in: usize) -> Vec<f32> {
        let mut out = vec![0.0f32; lead_in];
        let mut seed = 1u32;
        let mut noise = move || {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            (seed >> 8) as f32 / (1u32 << 24) as f32 * 2.0 - 1.0
        };
        for &(bars, kick, bass, hats, pad, riser) in parts {
            let n = (bars as f64 * BAR) as usize;
            for i in 0..n {
                let t = i as f32 / RATE as f32;
                let in_beat = (i as f64 % BEAT) as f32 / RATE as f32;
                let mut x = kick * (-in_beat / 0.08).exp() * (2.0 * std::f32::consts::PI * 55.0 * in_beat).sin();
                x += bass * (2.0 * std::f32::consts::PI * 80.0 * t).sin();
                x += hats * noise() * (-((in_beat + 0.25) % 0.5) / 0.03).exp();
                x += pad * (2.0 * std::f32::consts::PI * 440.0 * t).sin();
                if riser {
                    x += 0.6 * (i as f32 / n as f32).powi(2) * noise();
                }
                out.push(x);
            }
        }
        out
    }

    fn labels(s: &[Section]) -> Vec<(&'static str, i64)> {
        s.iter().map(|x| (x.label, (x.start / BAR).round() as i64)).collect()
    }

    #[test]
    fn a_dance_track_has_its_intro_groove_break_build_drop_and_outro() {
        let audio = track(
            &[
                (16, 0.8, 0.0, 0.2, 0.0, false),   // intro: kick and hats
                (16, 0.8, 0.4, 0.3, 0.0, false),   // groove: the bass comes in
                (8, 0.0, 0.0, 0.0, 0.2, false),    // break: a pad
                (8, 0.0, 0.0, 0.0, 0.1, true),     // build: a riser
                (16, 0.8, 0.45, 0.35, 0.1, false), // drop
                (16, 0.8, 0.0, 0.2, 0.0, false),   // outro
            ],
            0,
        );
        let s = sections(&[&audio], RATE, 0.0, BAR);
        assert_eq!(labels(&s), vec![("intro", 0), ("groove", 16), ("breakdown", 32), ("buildup", 40), ("drop", 48), ("outro", 64)]);
        assert_eq!(s.last().map(|x| x.end), Some(audio.len() as f64));
    }

    #[test]
    fn an_intro_that_climbs_builds_up_and_the_first_full_phrase_drops() {
        let audio = track(
            &[
                (16, 0.8, 0.0, 0.2, 0.0, false),   // intro
                (8, 0.0, 0.0, 0.0, 0.05, true),    // the intro's riser
                (16, 0.8, 0.45, 0.35, 0.1, false), // drop
                (16, 0.8, 0.0, 0.2, 0.0, false),   // outro
            ],
            0,
        );
        let s = sections(&[&audio], RATE, 0.0, BAR);
        assert_eq!(labels(&s), vec![("intro", 0), ("buildup", 16), ("drop", 24), ("outro", 40)]);
    }

    #[test]
    fn phrases_count_from_the_first_downbeat_and_the_lead_in_joins_the_intro() {
        // Half a bar of silence before the first downbeat.
        let lead = (BAR / 2.0) as usize;
        let audio = track(&[(16, 0.8, 0.0, 0.2, 0.0, false), (32, 0.8, 0.4, 0.3, 0.0, false), (16, 0.8, 0.0, 0.2, 0.0, false)], lead);
        let s = sections(&[&audio, &audio], RATE, lead as f64, BAR);
        let starts: Vec<(&str, f64)> = s.iter().map(|x| (x.label, ((x.start - lead as f64) / BAR).max(0.0))).collect();
        assert_eq!(starts, vec![("intro", 0.0), ("groove", 16.0), ("outro", 48.0)]);
        assert_eq!(s.first().map(|x| x.start), Some(0.0));
    }

    #[test]
    fn too_short_or_no_grid_gives_nothing() {
        let audio = track(&[(8, 0.8, 0.4, 0.3, 0.0, false)], 0);
        assert!(sections(&[&audio], RATE, 0.0, BAR).is_empty());
        assert!(sections(&[&audio], RATE, 0.0, f64::NAN).is_empty());
        assert!(sections(&[], RATE, 0.0, BAR).is_empty());
    }

    #[test]
    fn a_track_at_one_level_is_all_groove() {
        let audio = track(&[(32, 0.8, 0.4, 0.3, 0.0, false)], 0);
        assert_eq!(labels(&sections(&[&audio], RATE, 0.0, BAR)), vec![("groove", 0)]);
    }
}
