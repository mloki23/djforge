//! A dance track's structure for DJs: its 8-bar phrases, labelled intro, groove, break, build,
//! drop and outro, from its audio and its beat grid. Quick (one pass of two filters over the
//! audio), so a deck can show it the moment a track loads.
//!
//! Each bar on the grid is measured (its bass below ~150 Hz, mid, treble and whole energy, its
//! stereo width, the treble's rises and its harmony) and compared with every other, each with the
//! next few bars (so a chord progression compares as one): where the music before a bar line is
//! like itself, the music after like itself, and the two unlike, a section boundary is likely
//! (a Gaussian checkerboard along the similarity's diagonal, at 4, 8 and 16 bars). The sections
//! are the boundaries that fit best at musical lengths (8, 16 and 32 bars most likely; a 1–2 bar
//! fill, such as a pre-drop silence, allowed and joined to the section before, so it doesn't
//! knock the phrases after it off). Each section is compared with the track's loud parts:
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
    /// 150 Hz – 2 kHz.
    mid: f64,
    /// Side over mid energy (0 mono).
    width: f64,
    /// The treble's rises from one sixteenth of the bar to the next (snare rolls, risers).
    flux: f64,
    chroma: [f64; 12],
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
    // Where the music changes: bars compared with each other (each with the next few), the
    // sections chosen to fit those changes at musical lengths.
    let nov = novelty(&similarity(&describe(&bars)), &bars);

    let segments = segment(&nov, &bars);
    let phrases: Vec<(i64, i64)> = segs_abs(&segments, k0);
    // Labelled 8 bars at a time from each section's start (as the DJ counts phrases), fills
    // left out: the labels follow the track's own loud parts bar for bar.
    let is_fill = |&(a, b): &(i64, i64)| b - a <= FILL_BARS;
    let mut units: Vec<(i64, i64)> = Vec::new();
    for seg in phrases.iter().filter(|x| !is_fill(x)) {
        let (a, b) = *seg;
        let mut k = a;
        while k < b {
            let e = (k + PHRASE_BARS).min(b);
            match units.last_mut() {
                // A stub under half a phrase joins the one before it in its section.
                Some(last) if e - k < PHRASE_BARS / 2 && last.1 == k && k > a => last.1 = e,
                _ => units.push((k, e)),
            }
            k = e;
        }
    }
    let unit_labels = label(&units.iter().map(|&(a, b)| features(&bars, k0, a, b)).collect::<Vec<_>>());

    // Each unit is a phrase; a fill takes the label of what comes before it.
    let mut phrases: Vec<(i64, i64)> = Vec::new();
    let mut labels: Vec<&'static str> = Vec::new();
    let mut u = units.iter().zip(unit_labels).peekable();
    for seg in &segs_abs(&segments, k0) {
        if is_fill(seg) {
            let l = labels.last().copied().unwrap_or("intro");
            phrases.push(*seg);
            labels.push(l);
            continue;
        }
        while let Some((&(a, b), l)) = u.peek().copied() {
            if a >= seg.1 {
                break;
            }
            phrases.push((a, b));
            labels.push(l);
            u.next();
        }
    }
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
    let mut sums = vec![(Bar::default(), 0usize, 0.0f64); count];
    // Treble per sixteenth of a bar (for its flux).
    let sixteenth = (bar / 16.0).max(1.0);
    let (mut six_k, mut six_e, mut last_six) = (i64::MIN, 0.0f64, None::<f64>);
    let ch = channels.len().max(1) as f64;
    let (l, r) = (channels.first().copied().unwrap_or(&[]), channels.get(1).copied());
    let mut mono = Vec::with_capacity(n);
    for i in 0..n {
        let x = channels.iter().map(|c| c.get(i).copied().unwrap_or(0.0)).map(f64::from).sum::<f64>() / ch;
        let x = if x.is_finite() { x } else { 0.0 };
        mono.push(x as f32);
        // Two one-pole low-passes for the bass; the treble is what a third leaves above it.
        b1 = x + a_bass * (b1 - x);
        b2 = b1 + a_bass * (b2 - b1);
        t1 = x + a_treble * (t1 - x);
        let hi = x - t1;
        let mid = t1 - b2;
        let side = match r {
            Some(r) => (f64::from(l.get(i).copied().unwrap_or(0.0)) - f64::from(r.get(i).copied().unwrap_or(0.0))) / 2.0,
            None => 0.0,
        };
        let side = if side.is_finite() { side } else { 0.0 };
        let k = ((i as f64 - first) / bar).floor() as i64 - k0;
        // The treble's sixteenths: a new one, its rise over the last added to its bar.
        let sk = ((i as f64 - first) / sixteenth).floor() as i64;
        if sk != six_k {
            if let Some(prev) = last_six.filter(|_| six_k != i64::MIN) {
                let rise = (six_e - prev).max(0.0);
                let bk = ((six_k as f64 * sixteenth) / bar).floor() as i64 - k0;
                if let Some((s, _, _)) = usize::try_from(bk).ok().and_then(|k| sums.get_mut(k)) {
                    s.flux += rise;
                }
            }
            if six_k != i64::MIN {
                last_six = Some(six_e);
            }
            six_k = sk;
            six_e = 0.0;
        }
        six_e += hi * hi;
        if let Some((s, c, side_e)) = usize::try_from(k).ok().and_then(|k| sums.get_mut(k)) {
            s.bass += b2 * b2;
            s.mid += mid * mid;
            s.level += x * x;
            s.treble += hi * hi;
            *side_e += side * side;
            *c += 1;
        }
    }
    sums.into_iter()
        .enumerate()
        .map(|(k, (s, c, side_e))| {
            let c = c.max(1) as f64;
            let level = s.level / c;
            let start = first + (k0 + k as i64) as f64 * bar;
            Bar {
                bass: s.bass / c,
                mid: s.mid / c,
                level,
                treble: s.treble / c,
                width: (side_e / c / level.max(1e-12)).min(4.0),
                flux: s.flux / c * sixteenth,
                chroma: chroma(&mono, rate, start, bar),
            }
        })
        .collect()
}

fn db(x: f64) -> f64 {
    10.0 * x.max(1e-12).log10()
}

/// Bars each shingle stacks (a 4-bar progression compares as one).
const SHINGLE: usize = 4;
/// The novelty kernels' half-widths (bars).
const KERNELS: [usize; 3] = [4, 8, 16];
/// Section lengths (bars) and how likely each is (log-prior): 8, 16, 32 the most; 1–2 bar fills
/// (a pre-drop silence, a snare fill) rare but allowed.
const LENGTHS: [(usize, f64); 18] = [
    (1, -2.5),
    (2, -2.0),
    (4, -1.2),
    (6, -1.8),
    (8, 0.0),
    (10, -1.8),
    (12, -1.4),
    (14, -1.6),
    (16, 0.0),
    (18, -1.6),
    (20, -1.4),
    (24, -0.9),
    (28, -1.4),
    (32, 0.0),
    (40, -1.2),
    (48, -0.7),
    (56, -1.0),
    (64, -0.4),
];
/// The least the novelty's spread (median to 90th percentile) is taken as, in its raw units.
const NOVELTY_SPAN: f64 = 0.25;
/// What a boundary costs: one is kept where the music changes more than this (in the novelty's
/// own scale: 0 its median, 1 its 90th percentile).
const BOUNDARY_COST: f64 = 0.8;
/// A first or last section of any length up to this (an intro's pickup, an ending) costs this.
const LOOSE_END_BARS: usize = 64;
const LOOSE_END_PRIOR: f64 = -0.6;
/// Sections this short or shorter are fills: they join the section before.
const FILL_BARS: i64 = 2;
/// How much quieter (dB) than its neighbours a fill is.
const FILL_DB: f64 = 3.0;
/// The harmony (chroma) beside the energies when bars are compared.
const CHROMA_WEIGHT: f64 = 0.7;

/// Each bar's description for comparing: its energies (dB, z-scored over the track), its
/// stereo width and treble flux, and its harmony (unit chroma).
fn describe(bars: &[Bar]) -> Vec<Vec<f64>> {
    let cols: [fn(&Bar) -> f64; 6] = [|b| db(b.bass), |b| db(b.mid), |b| db(b.treble), |b| db(b.level), |b| b.width, |b| db(b.flux)];
    let n = bars.len().max(1) as f64;
    let stats: Vec<(f64, f64)> = cols
        .iter()
        .map(|f| {
            let m = bars.iter().map(f).sum::<f64>() / n;
            let sd = (bars.iter().map(|b| (f(b) - m).powi(2)).sum::<f64>() / n).sqrt().max(1.0);
            (m, sd)
        })
        .collect();
    bars.iter()
        .map(|b| {
            let mut v: Vec<f64> = cols.iter().zip(&stats).map(|(f, (m, sd))| (f(b) - m) / sd).collect();
            v.extend(b.chroma.iter().map(|c| c * CHROMA_WEIGHT));
            v
        })
        .collect()
}

/// The cosine similarity of every pair of bars' shingles (each bar with the next few).
fn similarity(desc: &[Vec<f64>]) -> Vec<Vec<f64>> {
    let n = desc.len();
    let shingle =
        |i: usize| -> Vec<f64> { (0..SHINGLE).flat_map(|k| desc.get((i + k).min(n.saturating_sub(1))).cloned().unwrap_or_default()).collect() };
    let sh: Vec<Vec<f64>> = (0..n).map(shingle).collect();
    let norms: Vec<f64> = sh.iter().map(|v| v.iter().map(|x| x * x).sum::<f64>().sqrt().max(1e-9)).collect();
    let mut s = vec![vec![0.0; n]; n];
    for i in 0..n {
        for j in i..n {
            let (a, b) = (sh.get(i), sh.get(j));
            let dot = a.zip(b).map_or(0.0, |(a, b)| a.iter().zip(b).map(|(x, y)| x * y).sum::<f64>());
            let v = dot / (norms.get(i).copied().unwrap_or(1.0) * norms.get(j).copied().unwrap_or(1.0));
            if let Some(r) = s.get_mut(i).and_then(|r| r.get_mut(j)) {
                *r = v;
            }
            if let Some(r) = s.get_mut(j).and_then(|r| r.get_mut(i)) {
                *r = v;
            }
        }
    }
    s
}

/// How much the music changes at each bar line (index b: between bars b−1 and b): a Gaussian
/// checkerboard along the similarity's diagonal at several scales, with the bass's and level's
/// jumps, scaled so its median is 0 and its 90th percentile 1.
fn novelty(s: &[Vec<f64>], bars: &[Bar]) -> Vec<f64> {
    let n = s.len();
    let at = |i: isize, j: isize| -> Option<f64> {
        let (i, j) = (usize::try_from(i).ok()?, usize::try_from(j).ok()?);
        s.get(i)?.get(j).copied()
    };
    let mut nov = vec![0.0; n + 1];
    for (b, out) in nov.iter_mut().enumerate().take(n).skip(1) {
        let mut sum = 0.0;
        for &l in &KERNELS {
            let sigma = l as f64 / 2.0;
            let (mut acc, mut weight) = (0.0, 0.0);
            let l = l as isize;
            for u in -l..l {
                for v in -l..l {
                    let (uu, vv) = (u as f64 + 0.5, v as f64 + 0.5);
                    let g = (-(uu * uu + vv * vv) / (2.0 * sigma * sigma)).exp();
                    let sign = if (u < 0) == (v < 0) { 1.0 } else { -1.0 };
                    if let Some(x) = at(b as isize + u, b as isize + v) {
                        acc += sign * g * x;
                        weight += g;
                    }
                }
            }
            if weight > 0.0 {
                sum += acc / weight;
            }
        }
        // The bass and level against the bar before: a drop's arrival is the loudest change, and
        // it is at its own bar line.
        let jump = |f: fn(&Bar) -> f64| match (bars.get(b), bars.get(b.wrapping_sub(1))) {
            (Some(x), Some(y)) => ((db(f(x)) - db(f(y))).abs() / 6.0).min(1.5),
            _ => 0.0,
        };
        *out = sum / KERNELS.len() as f64 + 0.8 * jump(|x| x.bass) + 0.3 * jump(|x| x.level);
    }
    let mut sorted: Vec<f64> = nov.iter().copied().skip(1).take(n.saturating_sub(1)).collect();
    sorted.sort_by(f64::total_cmp);
    let q = |f: f64| sorted.get(((sorted.len().saturating_sub(1)) as f64 * f).round() as usize).copied().unwrap_or(0.0);
    let (med, p90) = (q(0.5), q(0.9));
    // At least NOVELTY_SPAN: a track that barely changes has no strong boundaries.
    let span = (p90 - med).max(NOVELTY_SPAN);
    nov.iter().map(|x| (x - med) / span).collect()
}

/// The sections (bar index ranges, 0-based) best fitting the novelty: dynamic programming over
/// the bar lines, each section's length scored by [`LENGTHS`] and each boundary by its novelty
/// less [`BOUNDARY_COST`]; the first and the last section may be any length.
fn segment(nov: &[f64], bars: &[Bar]) -> Vec<(usize, usize)> {
    let n = bars.len();
    // A fill (a bar or two) is a pre-drop silence or a break in the beat: quieter than the bars
    // either side of it. Anything else that short is unlikely.
    let level = |r: std::ops::Range<usize>| {
        let v: Vec<f64> = r.filter_map(|k| bars.get(k)).map(|b| b.level).collect();
        db(v.iter().sum::<f64>() / v.len().max(1) as f64)
    };
    let fill_prior = |i: usize, j: usize, prior: f64| {
        let quiet = level(i..j);
        let quieter = (i == 0 || quiet < level(i.saturating_sub(1)..i) - FILL_DB) && (j >= n || quiet < level(j..j + 1) - FILL_DB);
        if quieter { prior } else { prior - 2.0 }
    };
    let mut best = vec![f64::NEG_INFINITY; n + 1];
    let mut from = vec![0usize; n + 1];
    if let Some(b) = best.get_mut(0) {
        *b = 0.0;
    }
    for j in 1..=n {
        let gain = if j == n { 0.0 } else { nov.get(j).copied().unwrap_or(0.0) - BOUNDARY_COST };
        let mut consider = |i: usize, prior: f64| {
            let base = best.get(i).copied().unwrap_or(f64::NEG_INFINITY);
            if base.is_finite() {
                let v = base + gain + prior;
                if best.get(j).is_some_and(|b| v > *b) {
                    if let Some(b) = best.get_mut(j) {
                        *b = v;
                    }
                    if let Some(f) = from.get_mut(j) {
                        *f = i;
                    }
                }
            }
        };
        for &(d, prior) in &LENGTHS {
            if d <= j {
                let prior = if d as i64 <= FILL_BARS { fill_prior(j - d, j, prior) } else { prior };
                consider(j - d, prior);
            }
        }
        // A loose first or last section.
        if j <= LOOSE_END_BARS {
            consider(0, LOOSE_END_PRIOR);
        }
        if j == n {
            for i in n.saturating_sub(LOOSE_END_BARS)..n {
                consider(i, LOOSE_END_PRIOR);
            }
        }
    }
    let mut out = Vec::new();
    let mut j = n;
    let mut guard = 0;
    while j > 0 && guard <= n {
        let i = from.get(j).copied().unwrap_or(0);
        out.push((i, j));
        j = i;
        guard += 1;
    }
    out.reverse();
    out
}

/// Each bar's harmony: the energy of the notes (C to B, octaves folded) heard over its beats,
/// 80 Hz to 2 kHz, as a unit vector (zero for silence).
fn chroma(mono: &[f32], rate: f64, start: f64, bar: f64) -> [f64; 12] {
    const N: usize = 4096;
    let mut planner = rustfft::FftPlanner::<f64>::new();
    let fft = planner.plan_fft_forward(N);
    let mut out = [0.0f64; 12];
    let mut buf = vec![rustfft::num_complex::Complex::new(0.0, 0.0); N];
    for beat in 0..4 {
        let c = start + bar * (beat as f64 + 0.5) / 4.0;
        let s0 = (c - N as f64 / 2.0).max(0.0) as usize;
        for (k, z) in buf.iter_mut().enumerate() {
            let w = 0.5 - 0.5 * (std::f64::consts::TAU * k as f64 / N as f64).cos();
            *z = rustfft::num_complex::Complex::new(f64::from(mono.get(s0 + k).copied().unwrap_or(0.0)) * w, 0.0);
        }
        fft.process(&mut buf);
        for (k, z) in buf.iter().enumerate().take(N / 2).skip(1) {
            let f = k as f64 * rate / N as f64;
            if !(80.0..=2000.0).contains(&f) {
                continue;
            }
            let pc = ((12.0 * (f / 440.0).log2()).round() as i64 + 9).rem_euclid(12) as usize;
            if let Some(o) = out.get_mut(pc) {
                *o += z.norm_sqr();
            }
        }
    }
    let norm = out.iter().map(|x| x * x).sum::<f64>().sqrt();
    if norm > 1e-12 {
        out.iter_mut().for_each(|x| *x /= norm);
    }
    out
}

/// The sections as absolute bar indices.
fn segs_abs(segments: &[(usize, usize)], k0: i64) -> Vec<(i64, i64)> {
    segments.iter().map(|&(a, b)| (k0 + a as i64, k0 + b as i64)).collect()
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
                    // A riser: from a hiss to loud (as a real build starts with something).
                    x += (0.1 + 0.5 * (i as f32 / n as f32).powi(2)) * noise();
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
    fn a_one_bar_silence_before_the_drop_joins_the_buildup_and_the_drop_starts_after_it() {
        let audio = track(
            &[
                (16, 0.8, 0.0, 0.2, 0.0, false),   // intro
                (8, 0.0, 0.0, 0.0, 0.05, true),    // buildup: a riser
                (1, 0.0, 0.0, 0.0, 0.0, false),    // the pre-drop silence
                (16, 0.8, 0.45, 0.35, 0.1, false), // drop, on bar 25
                (16, 0.8, 0.0, 0.2, 0.0, false),   // outro
            ],
            0,
        );
        let s = sections(&[&audio], RATE, 0.0, BAR);
        assert_eq!(labels(&s), vec![("intro", 0), ("buildup", 16), ("drop", 25), ("outro", 41)]);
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
