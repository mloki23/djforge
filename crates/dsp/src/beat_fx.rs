//! Beat FX: a DJ mixer's beat-synced effects unit (the live decks' FX section; in an arrangement,
//! the Beat FX insert). Ten effects, each timed in beats of the tempo it is given:
//!
//! | Effect | Beats | Depth | After OFF |
//! |---|---|---|---|
//! | Echo | 1/8–4: the delay | wet level | the repeats ring out |
//! | Reverb | 1/4–16: the decay (RT60 = the beat length) | wet level | the tail rings out |
//! | Delay | 1/8–4: the delay | wet level | ping-pong repeats ring out |
//! | Flanger | 1/4–16: the LFO period | wet/dry | dry |
//! | Phaser | 1/4–16: the LFO period | wet/dry | dry |
//! | Filter | 1/4–16: the sweep period | sweep range and resonance | dry |
//! | Roll | 1/8–4: the slice repeated | wet/dry | dry |
//! | Trans | 1/8–1: the chop | how deep the chop cuts | dry |
//! | Spiral | 1/8–1: the delay | wet level | rising repeats ring out |
//! | Noise | 1–16: the riser's rise time | high-pass cutoff and level | silence |
//!
//! - **Echo**: a stereo feedback delay (feedback [`ECHO_FEEDBACK`], a gentle low-pass in the
//!   loop, so each repeat is a little darker); the first repeat lands exactly one beat length
//!   after the sound.
//! - **Reverb**: the Plate Reverb's feedback delay network at 100 % wet, its decay the beat
//!   length (so 1 beat is a tight room and 16 a wash).
//! - **Delay**: a ping-pong delay, distinct from Echo: the first repeat on the left, the next on
//!   the right a beat length later, and so on (feedback [`DELAY_FEEDBACK`]).
//! - **Flanger** and **Phaser**: a swept short delay with feedback (0.3–4 ms), and four swept
//!   all-pass stages with feedback (200 Hz–4 kHz); the right channel a quarter cycle on.
//! - **Filter**: a resonant 24 dB/oct low-pass swept down from 18 kHz and back once a period;
//!   depth sets how far down (to 250 Hz at full) and the resonance.
//! - **Roll**: ON starts recording the incoming audio; its first pass is heard as it is, then the
//!   slice of one beat length repeats (seams crossfaded over [`SEAM_S`]) until OFF. A new beat
//!   length rolls a new slice from the audio then, crossfaded.
//! - **Trans**: a gate chopping on the beat: open for the first half of each beat length, closed
//!   (cut by the depth) for the second, its edges slewed over 2 ms. It follows the host's beat
//!   position (the deck's grid, the arrangement's bars), so its chops sit on the beat.
//! - **Spiral**: an echo whose feedback path is pitch-shifted up [`SPIRAL_SEMITONES`] per repeat
//!   (a two-tap granular shifter, its latency taken out of the loop so the repeats stay on the
//!   beat) and high-passed, so each repeat climbs and thins out: a musical approximation of a
//!   spiralling echo.
//! - **Noise**: white noise through a resonant high-pass, mixed in; turning the depth up raises
//!   both the cutoff (150 Hz–14 kHz) and the level, and from ON the sweep rises to the depth over
//!   the beat length (a riser).
//!
//! **Switching without clicks.** Each effect has its own gate (a [`RAMP_S`] linear ramp), depth
//! (smoothed) and beat length, so ON and OFF ramp, a new effect crossfades with the old one,
//! and an effect with a tail left behind (switched away or OFF) keeps ringing until it dies
//! (its output, before the depth, silent below −100 dB for longer than its delay); then its
//! delay lines are cleared, so nothing left in them can come back at the next ON, and it rests
//! and costs nothing. [`BeatFx::stop`] (the decks stopping for the arrangement) puts everything
//! off and fades the tails out over [`STOP_S`]. A delay
//! time follows a small tempo change by gliding (its read point moves at most [`TAP_SLEW`] of a
//! frame a frame: a pitch bend of at most 5 %) and crossfades to a new beat length over
//! [`TAP_XFADE_S`] (equal power), so the repeats never jump or warble. With nothing on and
//! nothing ringing [`BeatFx::process`] leaves the audio untouched.
//!
//! **Beat phase.** Trans follows the host's beat position all the time; the Flanger, Phaser and
//! Filter sweeps start at ON in phase with it (beat / beat length), so a sweep sits on the grid
//! and plays the same live and in an arrangement.
//!
//! **Memory.** Everything is allocated by [`BeatFx::new`]: the delay lines hold 4 beats at
//! [`MIN_BPM`] (4 s; Spiral 1 s) at the sample rate given, about 9 MB a unit at 48 kHz (36 MB at
//! 192 kHz). They are sized for at most [`MAX_BUFFER_SR`]: above it the longest beat lengths at
//! the slowest tempos are held to what the lines hold (shorter, never out of bounds). Tempos
//! below [`MIN_BPM`] play as [`MIN_BPM`]; an unknown tempo as [`DEFAULT_BPM`]. Clearing a dead
//! tail's lines writes them once (about 2 MB at 48 kHz, well under a millisecond). Nothing
//! allocates, locks or blocks once built.
//!
//! Spiral's pitch shifter reads through a [`SPIRAL_WINDOW_S`] window, so each climbing repeat
//! wanders up to ±5 ms around the beat.

use crate::Plugin;
use crate::biquad::FilterType;
use crate::dj_strip::Svf;
use crate::plugins::reverb::Reverb;
use crate::util::{DelayLine, Rng, Smoother, flush, sane_sr};

/// The beat lengths a DJ mixer offers (each effect a subset: [`FxKind::beats`]).
pub const BEATS: [f64; 9] = [0.125, 0.25, 0.5, 0.75, 1.0, 2.0, 4.0, 8.0, 16.0];
/// The slowest tempo the delay lines hold their longest beat length at.
pub const MIN_BPM: f64 = 60.0;
/// The fastest tempo followed.
pub const MAX_BPM: f64 = 300.0;
/// The tempo used when none is known (a track without a grid).
pub const DEFAULT_BPM: f64 = 120.0;
/// ON, OFF and an effect change ramp over this (seconds).
pub const RAMP_S: f64 = 0.01;
/// Roll's seam crossfade (seconds).
pub const SEAM_S: f64 = 0.004;
/// A delay time glides to a slightly different length at most this fast (frames a frame).
pub const TAP_SLEW: f32 = 0.05;
/// A delay time crossfades to a new length (more than 5 % away) over this (seconds).
pub const TAP_XFADE_S: f32 = 0.05;
/// Echo's feedback.
pub const ECHO_FEEDBACK: f32 = 0.55;
/// Delay's feedback (each repeat, alternating sides).
pub const DELAY_FEEDBACK: f32 = 0.45;
/// Spiral's feedback.
pub const SPIRAL_FEEDBACK: f32 = 0.7;
/// How far each Spiral repeat climbs (semitones).
pub const SPIRAL_SEMITONES: f32 = 2.0;
/// Noise at full depth (peak gain of the white noise before its filter).
pub const NOISE_GAIN: f32 = 0.3;
/// [`BeatFx::stop`] fades everything out over this (seconds).
pub const STOP_S: f64 = 0.06;
/// The highest sample rate the delay lines are sized for.
pub const MAX_BUFFER_SR: f32 = 192_000.0;
/// Spiral's pitch shifter's window (seconds).
pub const SPIRAL_WINDOW_S: f32 = 0.02;

/// The most beats Echo, Delay and Roll hold (at [`MIN_BPM`]).
const LONG_BEATS: f64 = 4.0;
/// The most beats Spiral holds.
const SHORT_BEATS: f64 = 1.0;
const DEPTH_MS: f32 = 20.0;
/// Below this a tail counts as silent (−100 dB).
const SILENT: f32 = 1e-5;
const ECHO_DAMP_HZ: f32 = 6_000.0;
const SPIRAL_HP_HZ: f32 = 250.0;
const FLANGER_FEEDBACK: f32 = 0.6;
const PHASER_FEEDBACK: f32 = 0.5;
const TRANS_SLEW_S: f32 = 0.002;
/// Frames between swept filters' re-designs.
const UPDATE: usize = 16;

static TAIL_BEATS: [f64; 7] = [0.125, 0.25, 0.5, 0.75, 1.0, 2.0, 4.0];
static SHORT: [f64; 5] = [0.125, 0.25, 0.5, 0.75, 1.0];
static LFO_BEATS: [f64; 7] = [0.25, 0.5, 1.0, 2.0, 4.0, 8.0, 16.0];
static NOISE_BEATS: [f64; 5] = [1.0, 2.0, 4.0, 8.0, 16.0];

/// An effect.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum FxKind {
    #[default]
    Echo,
    Reverb,
    Delay,
    Flanger,
    Phaser,
    Filter,
    Roll,
    Trans,
    Spiral,
    Noise,
}

impl FxKind {
    /// Every effect, in FX SELECT's order.
    pub const ALL: [FxKind; 10] = [
        FxKind::Echo,
        FxKind::Reverb,
        FxKind::Delay,
        FxKind::Flanger,
        FxKind::Phaser,
        FxKind::Filter,
        FxKind::Roll,
        FxKind::Trans,
        FxKind::Spiral,
        FxKind::Noise,
    ];

    pub fn index(self) -> usize {
        Self::ALL.iter().position(|k| *k == self).unwrap_or(0)
    }

    pub fn from_index(i: usize) -> Option<FxKind> {
        Self::ALL.get(i).copied()
    }

    pub fn id(self) -> &'static str {
        match self {
            FxKind::Echo => "echo",
            FxKind::Reverb => "reverb",
            FxKind::Delay => "delay",
            FxKind::Flanger => "flanger",
            FxKind::Phaser => "phaser",
            FxKind::Filter => "filter",
            FxKind::Roll => "roll",
            FxKind::Trans => "trans",
            FxKind::Spiral => "spiral",
            FxKind::Noise => "noise",
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            FxKind::Echo => "Echo",
            FxKind::Reverb => "Reverb",
            FxKind::Delay => "Delay",
            FxKind::Flanger => "Flanger",
            FxKind::Phaser => "Phaser",
            FxKind::Filter => "Filter",
            FxKind::Roll => "Roll",
            FxKind::Trans => "Trans",
            FxKind::Spiral => "Spiral",
            FxKind::Noise => "Noise",
        }
    }

    /// The effect an id (or name, any case) names.
    pub fn parse(s: &str) -> Option<FxKind> {
        Self::ALL.into_iter().find(|k| k.id().eq_ignore_ascii_case(s.trim()))
    }

    /// The beat lengths it offers, shortest first.
    pub fn beats(self) -> &'static [f64] {
        match self {
            FxKind::Echo | FxKind::Delay | FxKind::Roll => &TAIL_BEATS,
            FxKind::Spiral | FxKind::Trans => &SHORT,
            FxKind::Reverb | FxKind::Flanger | FxKind::Phaser | FxKind::Filter => &LFO_BEATS,
            FxKind::Noise => &NOISE_BEATS,
        }
    }

    /// Whether it rings on after OFF.
    pub fn tail(self) -> bool {
        matches!(self, FxKind::Echo | FxKind::Reverb | FxKind::Delay | FxKind::Spiral)
    }

    /// The effect `n` places on in FX SELECT's order (wrapping both ways).
    pub fn step(self, n: i64) -> FxKind {
        let len = Self::ALL.len() as i64;
        let i = (self.index() as i64 + n).rem_euclid(len);
        Self::from_index(usize::try_from(i).unwrap_or(0)).unwrap_or_default()
    }

    /// Its beat length nearest to `beats` (on a log scale; 1 beat for anything unusable).
    pub fn snap(self, beats: f64) -> f64 {
        let want = if beats.is_finite() && beats > 0.0 { beats } else { 1.0 };
        let list = self.beats();
        list.iter().copied().min_by(|a, b| (a / want).ln().abs().total_cmp(&(b / want).ln().abs())).unwrap_or(1.0)
    }

    /// Its beat length `n` steps from `beats` (snapped first), held at the ends.
    pub fn step_beats(self, beats: f64, n: i64) -> f64 {
        let list = self.beats();
        let now = self.snap(beats);
        let i = list.iter().position(|b| *b == now).unwrap_or(0) as i64;
        let j = (i + n).clamp(0, list.len() as i64 - 1);
        list.get(usize::try_from(j).unwrap_or(0)).copied().unwrap_or(now)
    }
}

/// A beat length as a DJ mixer shows it: "1/8", "3/4", "1", "16".
pub fn beat_label(beats: f64) -> String {
    for (v, s) in [(0.125, "1/8"), (0.25, "1/4"), (0.5, "1/2"), (0.75, "3/4")] {
        if (beats - v).abs() < 1e-9 {
            return s.to_string();
        }
    }
    if beats.is_finite() && beats.fract() == 0.0 { format!("{}", beats as i64) } else { format!("{beats:.3}") }
}

/// The beat length (frames) of `beats` at `bpm`.
fn frames_of(beats: f64, bpm: f64, sr: f32) -> f64 {
    beats * 60.0 / bpm * f64::from(sr)
}

fn at(v: &[f32], i: usize) -> f32 {
    v.get(i).copied().filter(|x| x.is_finite()).unwrap_or(0.0)
}

fn put(v: &mut [f32], i: usize, x: f32) {
    if let Some(s) = v.get_mut(i) {
        *s = x;
    }
}

/// What an effect renders a block with.
#[derive(Debug, Clone, Copy)]
struct Ctx {
    sr: f32,
    /// The effect's beat length, in beats and in frames now.
    beats: f64,
    len: f64,
    /// The host's beat position at the block's first frame, and beats a frame.
    beat0: f64,
    per_frame: f64,
    /// Noise's level over the block (from, to): the channel fader on a deck.
    noise: (f32, f32),
}

impl Ctx {
    /// The sweep's phase (cycles) at the block's first frame, on the beat grid.
    fn grid_phase(&self) -> f64 {
        let p = (self.beat0 / self.beats.max(1e-6)).rem_euclid(1.0);
        if p.is_finite() { p } else { 0.0 }
    }
}

type Stereo = [Vec<f32>; 2];

/// A delay line's read time: it glides to a slightly different length and crossfades to a new
/// one (see the module docs).
#[derive(Debug, Clone, Copy, Default)]
struct Tap {
    /// The time read, and the one crossfaded to (frames).
    a: f32,
    b: f32,
    /// The crossfade's progress (1: none), its step a frame, and the time wanted.
    f: f32,
    step: f32,
    want: f32,
}

impl Tap {
    fn new(sr: f32) -> Tap {
        Tap { f: 1.0, step: 1.0 / (TAP_XFADE_S * sr).max(1.0), ..Tap::default() }
    }

    fn start(&mut self, len: f64) {
        let len = len as f32;
        (self.a, self.b, self.want, self.f) = (len, len, len, 1.0);
    }

    fn set(&mut self, len: f64) {
        self.want = len as f32;
        if self.f >= 1.0 && (self.want - self.a).abs() > 0.05 * self.a.max(1.0) {
            (self.b, self.f) = (self.want, 0.0);
        }
    }

    /// The next frame's times and their gains: (a, gain a, b, gain b).
    #[inline]
    fn next(&mut self) -> (f32, f32, f32, f32) {
        let glide = |x: &mut f32, to: f32| *x += (to - *x).clamp(-TAP_SLEW, TAP_SLEW);
        if self.f < 1.0 {
            self.f = (self.f + self.step).min(1.0);
            glide(&mut self.b, self.want);
            if self.f >= 1.0 {
                self.a = self.b;
                return (self.a, 1.0, self.a, 0.0);
            }
            let th = self.f * std::f32::consts::FRAC_PI_2;
            return (self.a, th.cos(), self.b, th.sin());
        }
        glide(&mut self.a, self.want);
        (self.a, 1.0, self.a, 0.0)
    }
}

/// `line` read at the tap's times.
#[inline]
fn tapped(line: &DelayLine, (a, ga, b, gb): (f32, f32, f32, f32), off: f32) -> f32 {
    let y = line.read(a - off) * ga;
    if gb > 0.0 { y + line.read(b - off) * gb } else { y }
}

/// Echo (see the module docs).
#[derive(Default)]
struct Echo {
    lines: [DelayLine; 2],
    lp: [f32; 2],
    time: Tap,
    damp: f32,
}

impl Echo {
    fn start(&mut self, len: f64) {
        self.time.start(len);
        self.lp = [0.0; 2];
    }

    fn clear(&mut self) {
        self.lines.iter_mut().for_each(DelayLine::clear);
        self.lp = [0.0; 2];
    }

    /// Renders the block; returns its peak before the depth (what the tail still holds).
    fn render(&mut self, dry: &Stereo, wet: &mut Stereo, g: &[f32], d: &[f32], n: usize, c: &Ctx) -> f32 {
        self.time.set(c.len);
        let mut peak = 0.0f32;
        for i in 0..n {
            let t = self.time.next();
            let (gi, di) = (at(g, i), at(d, i));
            for ((line, lp), (x, w)) in self.lines.iter_mut().zip(self.lp.iter_mut()).zip(dry.iter().zip(wet.iter_mut())) {
                let y = tapped(line, t, 0.0);
                *lp = flush(y + (*lp - y) * self.damp);
                line.push(flush(at(x, i) * gi + ECHO_FEEDBACK * *lp));
                peak = peak.max(y.abs());
                put(w, i, di * y);
            }
        }
        peak
    }
}

/// Delay: ping-pong (see the module docs).
#[derive(Default)]
struct PingPong {
    lines: [DelayLine; 2],
    time: Tap,
}

impl PingPong {
    fn start(&mut self, len: f64) {
        self.time.start(len);
    }

    fn clear(&mut self) {
        self.lines.iter_mut().for_each(DelayLine::clear);
    }

    /// Renders the block; returns its peak before the depth.
    fn render(&mut self, dry: &Stereo, wet: &mut Stereo, g: &[f32], d: &[f32], n: usize, c: &Ctx) -> f32 {
        self.time.set(c.len);
        let mut peak = 0.0f32;
        let [l, r] = &mut self.lines;
        let [dl, dr] = dry;
        let [wl, wr] = wet;
        for i in 0..n {
            let t = self.time.next();
            let m = 0.5 * (at(dl, i) + at(dr, i)) * at(g, i);
            let (yl, yr) = (tapped(l, t, 0.0), tapped(r, t, 0.0));
            l.push(flush(m + DELAY_FEEDBACK * yr));
            r.push(flush(yl));
            peak = peak.max(yl.abs()).max(yr.abs());
            let di = at(d, i);
            put(wl, i, di * yl);
            put(wr, i, di * yr);
        }
        peak
    }
}

/// A granular pitch shifter (two crossfaded taps sweeping through a short delay), for Spiral's
/// feedback path. Its latency is half its window.
#[derive(Default)]
struct Shifter {
    line: DelayLine,
    phase: f32,
    window: f32,
}

impl Shifter {
    fn latency(&self) -> f32 {
        self.window * 0.5 + 2.0
    }

    #[inline]
    fn process(&mut self, x: f32, ratio: f32) -> f32 {
        self.line.push(x);
        let w = self.window.max(16.0);
        self.phase += (1.0 - ratio) / w;
        self.phase -= self.phase.floor();
        if !self.phase.is_finite() {
            self.phase = 0.0;
        }
        let p2 = if self.phase >= 0.5 { self.phase - 0.5 } else { self.phase + 0.5 };
        let g1 = (std::f32::consts::PI * self.phase).sin().powi(2);
        g1 * self.line.read(self.phase * w + 2.0) + (1.0 - g1) * self.line.read(p2 * w + 2.0)
    }
}

/// Spiral (see the module docs).
#[derive(Default)]
struct Spiral {
    /// The input (gated), and the shifted repeats.
    input: [DelayLine; 2],
    repeats: [DelayLine; 2],
    shift: [Shifter; 2],
    hp: [(f32, f32); 2],
    hp_coef: f32,
    time: Tap,
}

impl Spiral {
    fn start(&mut self, len: f64) {
        self.time.start(len);
    }

    fn clear(&mut self) {
        for l in self.input.iter_mut().chain(self.repeats.iter_mut()).chain(self.shift.iter_mut().map(|s| &mut s.line)) {
            l.clear();
        }
        self.hp = [(0.0, 0.0); 2];
    }

    /// Renders the block; returns its peak before the depth.
    fn render(&mut self, dry: &Stereo, wet: &mut Stereo, g: &[f32], d: &[f32], n: usize, c: &Ctx) -> f32 {
        self.time.set(c.len);
        let mut peak = 0.0f32;
        let ratio = 2f32.powf(SPIRAL_SEMITONES / 12.0);
        let a = self.hp_coef;
        for i in 0..n {
            let t = self.time.next();
            let (gi, di) = (at(g, i), at(d, i));
            for ((((inp, rep), sh), hp), (x, w)) in self
                .input
                .iter_mut()
                .zip(self.repeats.iter_mut())
                .zip(self.shift.iter_mut())
                .zip(self.hp.iter_mut())
                .zip(dry.iter().zip(wet.iter_mut()))
            {
                let y = tapped(inp, t, 0.0) + SPIRAL_FEEDBACK * tapped(rep, t, sh.latency());
                inp.push(flush(at(x, i) * gi));
                let s = sh.process(y, ratio);
                // A one-pole high-pass: each pass thinner.
                let (x1, y1) = *hp;
                let h = flush(a * (y1 + s - x1));
                *hp = (s, h);
                rep.push(h);
                peak = peak.max(y.abs());
                put(w, i, di * y);
            }
        }
        peak
    }
}

/// Reverb: the Plate Reverb at 100 % wet (see the module docs).
struct Verb {
    plate: Reverb,
    buf: Vec<Vec<f32>>,
    decay: f32,
}

impl Verb {
    fn new() -> Verb {
        Verb { plate: Reverb::plate(), buf: Vec::new(), decay: 0.0 }
    }

    fn prepare(&mut self, sr: f32, max_block: usize) {
        self.plate.prepare(sr, max_block, 2);
        for (id, v) in [("mix", 100.0), ("pre_delay", 5.0), ("size", 70.0), ("damping", 9_000.0), ("low_cut", 150.0), ("width", 100.0)] {
            self.plate.set_param(id, v);
        }
        self.plate.reset();
        self.buf = vec![vec![0.0; max_block]; 2];
    }

    /// Renders the block; returns its peak before the depth.
    fn render(&mut self, dry: &Stereo, wet: &mut Stereo, g: &[f32], d: &[f32], n: usize, c: &Ctx) -> f32 {
        // The decay glides (at most 3 % a block): a step in the network's feedback gains would
        // click when it comes round the delay lines.
        let target = (c.len / f64::from(c.sr)).clamp(0.1, 20.0) as f32;
        let decay = if self.decay <= 0.0 { target } else { target.clamp(self.decay / 1.03, self.decay * 1.03) };
        if (decay / self.decay.max(1e-3) - 1.0).abs() > 1e-3 {
            self.plate.set_param("decay", decay);
            self.decay = decay;
        }
        for (b, x) in self.buf.iter_mut().zip(dry.iter()) {
            for (i, s) in b.iter_mut().take(n).enumerate() {
                *s = at(x, i) * at(g, i);
            }
        }
        self.plate.process(&mut self.buf, n);
        let mut peak = 0.0f32;
        for (w, b) in wet.iter_mut().zip(self.buf.iter()) {
            for (i, s) in w.iter_mut().take(n).enumerate() {
                let y = at(b, i);
                peak = peak.max(y.abs());
                *s = y * at(d, i);
            }
        }
        peak
    }
}

/// The LFO's next phase (cycles, 0..1).
fn advance(phase: &mut f64, inc: f64) -> f64 {
    *phase += inc;
    if *phase >= 1.0 || !phase.is_finite() {
        *phase = if phase.is_finite() { phase.fract() } else { 0.0 };
    }
    *phase
}

/// A raised-cosine sweep 0 → 1 → 0 over a cycle.
fn sweep(phase: f64) -> f32 {
    (0.5 - 0.5 * (std::f64::consts::TAU * phase).cos()) as f32
}

/// Flanger (see the module docs).
#[derive(Default)]
struct Flanger {
    lines: [DelayLine; 2],
    fb: [f32; 2],
    phase: f64,
}

impl Flanger {
    fn start(&mut self, c: &Ctx) {
        self.phase = c.grid_phase();
        self.fb = [0.0; 2];
        self.lines.iter_mut().for_each(DelayLine::clear);
    }

    fn render(&mut self, dry: &Stereo, wet: &mut Stereo, g: &[f32], d: &[f32], n: usize, c: &Ctx) {
        let inc = 1.0 / c.len.max(1.0);
        let ms = c.sr * 0.001;
        for i in 0..n {
            let ph = advance(&mut self.phase, inc);
            let gi = at(g, i);
            let k = gi * at(d, i);
            for (ch, ((line, fb), (x, w))) in self.lines.iter_mut().zip(self.fb.iter_mut()).zip(dry.iter().zip(wet.iter_mut())).enumerate() {
                let p = ph + if ch == 1 { 0.25 } else { 0.0 };
                let delay = (0.3 + 3.7 * sweep(p.fract())) * ms;
                let x = at(x, i);
                let y = line.read_cubic(delay.max(2.0));
                // Fed through the gate: the delayed copy fades in from the empty line, no step.
                line.push(flush(x * gi + FLANGER_FEEDBACK * *fb));
                *fb = flush(y);
                put(w, i, k * (0.5 * (x + y) - x));
            }
        }
    }
}

/// Phaser (see the module docs).
#[derive(Default)]
struct Phaser {
    z: [[f32; 4]; 2],
    fb: [f32; 2],
    a: [f32; 2],
    phase: f64,
}

impl Phaser {
    fn start(&mut self, c: &Ctx) {
        *self = Phaser { phase: c.grid_phase(), ..Phaser::default() };
    }

    fn render(&mut self, dry: &Stereo, wet: &mut Stereo, g: &[f32], d: &[f32], n: usize, c: &Ctx) {
        let inc = 1.0 / c.len.max(1.0);
        let nyq = c.sr * 0.45;
        for i in 0..n {
            let ph = advance(&mut self.phase, inc);
            if i % UPDATE == 0 {
                for (ch, a) in self.a.iter_mut().enumerate() {
                    let p = ph + if ch == 1 { 0.25 } else { 0.0 };
                    let f = (200.0 * 20f32.powf(sweep(p.fract()))).min(nyq);
                    let t = (std::f32::consts::PI * f / c.sr).tan();
                    *a = (t - 1.0) / (t + 1.0);
                }
            }
            let k = at(g, i) * at(d, i);
            for (((z, fb), a), (x, w)) in self.z.iter_mut().zip(self.fb.iter_mut()).zip(self.a.iter()).zip(dry.iter().zip(wet.iter_mut())) {
                let x = at(x, i);
                let mut y = x + PHASER_FEEDBACK * *fb;
                for zi in z.iter_mut() {
                    let out = a * y + *zi;
                    *zi = flush(y - a * out);
                    y = out;
                }
                *fb = flush(y);
                put(w, i, k * (0.5 * (x + y) - x));
            }
        }
    }
}

/// Filter: a swept resonant low-pass (see the module docs).
#[derive(Default)]
struct Sweep {
    svf: [[Svf; 2]; 2],
    phase: f64,
}

impl Sweep {
    fn start(&mut self, c: &Ctx) {
        self.phase = c.grid_phase();
        self.svf.iter_mut().flatten().for_each(Svf::reset);
    }

    fn render(&mut self, dry: &Stereo, wet: &mut Stereo, g: &[f32], d: &[f32], n: usize, c: &Ctx) {
        let inc = 1.0 / c.len.max(1.0);
        for i in 0..n {
            let ph = advance(&mut self.phase, inc);
            let di = at(d, i);
            if i % UPDATE == 0 {
                let f = 18_000.0 * (250.0f32 / 18_000.0).powf(di * sweep(ph));
                for [a, b] in self.svf.iter_mut() {
                    a.set(FilterType::LowPass, f, std::f32::consts::FRAC_1_SQRT_2, 0.0, c.sr);
                    b.set(FilterType::LowPass, f, 0.7 + 2.3 * di, 0.0, c.sr);
                }
            }
            let gi = at(g, i);
            for ([a, b], (x, w)) in self.svf.iter_mut().zip(dry.iter().zip(wet.iter_mut())) {
                let x = at(x, i);
                let y = b.process_sample(a.process_sample(x));
                put(w, i, gi * (y - x));
            }
        }
    }
}

/// A slice being repeated: where it starts in the ring, its length, and how far it has played.
#[derive(Debug, Clone, Copy, Default)]
struct Voice {
    start: usize,
    len: usize,
    t: usize,
}

/// Roll (see the module docs).
#[derive(Default)]
struct Roll {
    ring: [Vec<f32>; 2],
    mask: usize,
    /// The write head (frames into the ring) and whether the slice is still being recorded.
    head: usize,
    capturing: bool,
    voice: Voice,
    /// The slice before a new beat length, fading out.
    old: Option<Voice>,
    fade: usize,
    seam: usize,
    beats: f64,
}

impl Roll {
    fn allocate(&mut self, max_len: usize, sr: f32) {
        self.seam = ((SEAM_S * f64::from(sr)) as usize).max(4);
        let len = max_len.saturating_add(self.seam).saturating_mul(2).saturating_add(8).clamp(64, 1 << 26).next_power_of_two();
        self.ring = [vec![0.0; len], vec![0.0; len]];
        self.mask = len - 1;
    }

    fn max_len(&self) -> usize {
        (self.mask / 2 + 1).saturating_sub(self.seam + 4).max(1)
    }

    /// A new slice of `len` frames from now.
    fn capture(&mut self, len: f64, beats: f64) {
        let len = (len.round().max(1.0) as usize).min(self.max_len());
        self.voice = Voice { start: self.head, len, t: 0 };
        self.capturing = true;
        self.beats = beats;
    }

    fn start(&mut self, len: f64, beats: f64) {
        self.old = None;
        self.fade = 0;
        self.capture(len, beats);
    }

    fn read(&self, ch: usize, v: &Voice, live: f32) -> f32 {
        let Some(ring) = self.ring.get(ch) else { return live };
        let get = |k: usize| ring.get((v.start + k) & self.mask).copied().unwrap_or(0.0);
        if v.t < v.len {
            return get(v.t);
        }
        let k = (v.t - v.len) % v.len.max(1);
        if k < self.seam {
            // The seam: from the audio that followed the slice into its start.
            let f = k as f32 / self.seam as f32;
            get(k) * f + get(v.len + k) * (1.0 - f)
        } else {
            get(k)
        }
    }

    fn render(&mut self, dry: &Stereo, wet: &mut Stereo, g: &[f32], d: &[f32], n: usize, c: &Ctx) {
        if (c.beats - self.beats).abs() > 1e-9 {
            // A new beat length: a new slice from here, the old one crossfaded out.
            let was = self.voice;
            self.old = Some(was);
            self.fade = self.seam;
            self.capture(c.len, c.beats);
        }
        for i in 0..n {
            let live = [at(&dry[0], i), at(&dry[1], i)];
            if self.capturing {
                for (ring, x) in self.ring.iter_mut().zip(live) {
                    if let Some(s) = ring.get_mut(self.head & self.mask) {
                        *s = x;
                    }
                }
                self.head = (self.head + 1) & self.mask;
                if self.voice.t + 1 >= self.voice.len + self.seam {
                    self.capturing = false;
                }
            }
            let k = at(g, i) * at(d, i);
            for (ch, w) in wet.iter_mut().enumerate() {
                let x = live.get(ch).copied().unwrap_or(0.0);
                let mut y = self.read(ch, &self.voice, x);
                if let Some(o) = self.old.as_ref() {
                    let f = self.fade as f32 / self.seam.max(1) as f32;
                    y = y * (1.0 - f) + self.read(ch, o, x) * f;
                }
                put(w, i, k * (y - x));
            }
            self.voice.t += 1;
            if let Some(o) = self.old.as_mut() {
                o.t += 1;
                self.fade = self.fade.saturating_sub(1);
                if self.fade == 0 {
                    self.old = None;
                }
            }
        }
    }
}

/// Trans: a gate on the beat (see the module docs).
#[derive(Default)]
struct Trans {
    gain: f32,
}

impl Trans {
    fn start(&mut self) {
        self.gain = 1.0;
    }

    fn render(&mut self, dry: &Stereo, wet: &mut Stereo, g: &[f32], d: &[f32], n: usize, c: &Ctx) {
        let slew = 1.0 / (TRANS_SLEW_S * c.sr).max(1.0);
        for i in 0..n {
            let beat = c.beat0 + i as f64 * c.per_frame;
            let open = (beat / c.beats.max(1e-6)).rem_euclid(1.0) < 0.5;
            let target = if open { 1.0 } else { 1.0 - at(d, i).clamp(0.0, 1.0) };
            self.gain += (target - self.gain).clamp(-slew, slew);
            let gi = at(g, i);
            for (x, w) in dry.iter().zip(wet.iter_mut()) {
                let x = at(x, i);
                put(w, i, gi * (x * self.gain - x));
            }
        }
    }
}

/// Noise: a high-passed white noise riser (see the module docs).
struct Noise {
    rng: [Rng; 2],
    svf: [[Svf; 2]; 2],
    rise: f64,
}

impl Default for Noise {
    fn default() -> Noise {
        Noise { rng: [Rng::new(0x5EED_0001), Rng::new(0x5EED_0002)], svf: Default::default(), rise: 0.0 }
    }
}

impl Noise {
    fn start(&mut self) {
        *self = Noise::default();
    }

    fn render(&mut self, wet: &mut Stereo, g: &[f32], d: &[f32], n: usize, c: &Ctx) {
        let inc = 1.0 / c.len.max(1.0);
        for i in 0..n {
            self.rise = (self.rise + inc).min(1.0);
            let amount = at(d, i).clamp(0.0, 1.0) * self.rise as f32;
            if i % UPDATE == 0 {
                let f = 150.0 * (14_000.0f32 / 150.0).powf(amount);
                for [a, b] in self.svf.iter_mut() {
                    a.set(FilterType::HighPass, f, std::f32::consts::FRAC_1_SQRT_2, 0.0, c.sr);
                    b.set(FilterType::HighPass, f, 1.2, 0.0, c.sr);
                }
            }
            let fader = c.noise.0 + (c.noise.1 - c.noise.0) * (i + 1) as f32 / n.max(1) as f32;
            let level = NOISE_GAIN * amount * at(g, i) * fader;
            for ((rng, [a, b]), w) in self.rng.iter_mut().zip(self.svf.iter_mut()).zip(wet.iter_mut()) {
                let y = b.process_sample(a.process_sample(rng.bipolar()));
                put(w, i, level * y);
            }
        }
    }
}

/// One effect's place in the unit: its gate, depth and beat length, and whether it sounds.
#[derive(Debug, Clone, Copy)]
struct Slot {
    gate: f32,
    target: f32,
    depth: Smoother,
    beats: f64,
    alive: bool,
    /// Frames its tail has been silent.
    quiet: usize,
}

impl Default for Slot {
    fn default() -> Slot {
        Slot { gate: 0.0, target: 0.0, depth: Smoother::new(0.5), beats: 1.0, alive: false, quiet: 0 }
    }
}

/// The effects' states.
struct Effects {
    echo: Echo,
    reverb: Verb,
    delay: PingPong,
    flanger: Flanger,
    phaser: Phaser,
    filter: Sweep,
    roll: Roll,
    trans: Trans,
    spiral: Spiral,
    noise: Noise,
}

/// The Beat FX unit (see the module docs).
pub struct BeatFx {
    sr: f32,
    max_block: usize,
    kind: FxKind,
    beats: f64,
    depth: f32,
    on: bool,
    bpm: f64,
    /// The beat position at the next block's first frame.
    beat: f64,
    slots: [Slot; 10],
    fx: Effects,
    dry: Stereo,
    wet: Stereo,
    gate: Vec<f32>,
    dep: Vec<f32>,
    /// A stop's fade: frames left and its length ([`BeatFx::stop`]).
    stopping: Option<(usize, usize)>,
    /// Noise's level (a deck's channel fader), and the last block's.
    noise_level: f32,
    noise_was: f32,
}

/// Depth at first: half.
pub const DEFAULT_DEPTH: f32 = 0.5;

impl BeatFx {
    /// A unit for blocks of up to `max_block` frames at `sample_rate`, off, Echo at 1 beat
    /// (allocates everything it will use).
    pub fn new(sample_rate: f32, max_block: usize) -> BeatFx {
        let sr = sane_sr(sample_rate);
        let max_block = max_block.clamp(16, 16_384);
        let lines_sr = sr.min(MAX_BUFFER_SR);
        let long = frames_of(LONG_BEATS, MIN_BPM, lines_sr).ceil() as usize + 8;
        let short = frames_of(SHORT_BEATS, MIN_BPM, lines_sr).ceil() as usize + 8;
        let mut echo = Echo { damp: (-std::f32::consts::TAU * ECHO_DAMP_HZ / sr).exp(), ..Echo::default() };
        let mut delay = PingPong::default();
        let mut spiral = Spiral { hp_coef: (-std::f32::consts::TAU * SPIRAL_HP_HZ / sr).exp(), ..Spiral::default() };
        let mut flanger = Flanger::default();
        let mut roll = Roll::default();
        for l in echo.lines.iter_mut().chain(delay.lines.iter_mut()) {
            l.allocate(long);
        }
        let window = SPIRAL_WINDOW_S * sr;
        for ((i, r), s) in spiral.input.iter_mut().zip(spiral.repeats.iter_mut()).zip(spiral.shift.iter_mut()) {
            i.allocate(short);
            r.allocate(short);
            s.window = window;
            s.line.allocate(window as usize + 8);
        }
        for l in flanger.lines.iter_mut() {
            l.allocate((0.006 * sr) as usize + 8);
        }
        roll.allocate(long, sr);
        for t in [&mut echo.time, &mut delay.time, &mut spiral.time] {
            *t = Tap::new(sr);
        }
        let mut reverb = Verb::new();
        reverb.prepare(sr, max_block);
        let mut slots = [Slot::default(); 10];
        for (s, k) in slots.iter_mut().zip(FxKind::ALL) {
            s.depth.set_time(DEPTH_MS, sr);
            s.beats = k.snap(1.0);
        }
        let buf = || [vec![0.0; max_block], vec![0.0; max_block]];
        BeatFx {
            sr,
            max_block,
            kind: FxKind::Echo,
            beats: 1.0,
            depth: DEFAULT_DEPTH,
            on: false,
            bpm: DEFAULT_BPM,
            beat: 0.0,
            slots,
            fx: Effects {
                echo,
                reverb,
                delay,
                flanger,
                phaser: Phaser::default(),
                filter: Sweep::default(),
                roll,
                trans: Trans::default(),
                spiral,
                noise: Noise::default(),
            },
            dry: buf(),
            wet: buf(),
            gate: vec![0.0; max_block],
            dep: vec![0.0; max_block],
            stopping: None,
            noise_level: 1.0,
            noise_was: 1.0,
        }
    }

    pub fn kind(&self) -> FxKind {
        self.kind
    }

    /// The beat length (one the effect offers).
    pub fn beats(&self) -> f64 {
        self.beats
    }

    pub fn depth(&self) -> f32 {
        self.depth
    }

    pub fn on(&self) -> bool {
        self.on
    }

    /// The tempo it follows (clamped; [`DEFAULT_BPM`] when none was given).
    pub fn bpm(&self) -> f64 {
        self.bpm
    }

    /// Whether anything sounds: an effect on, ramping or ringing.
    pub fn active(&self) -> bool {
        self.slots.iter().any(|s| s.alive || s.target > 0.0)
    }

    /// Whether a tail rings with nothing on (the FX ON button may show it).
    pub fn ringing(&self) -> bool {
        self.slots.iter().any(|s| s.alive && s.target == 0.0)
    }

    fn slot(&mut self, k: FxKind) -> Option<&mut Slot> {
        self.slots.get_mut(k.index())
    }

    /// Selects the effect. While on, the old one ramps out (a tail rings on) and the new one in.
    /// Its beat length snaps to one the effect offers.
    pub fn set_kind(&mut self, k: FxKind) {
        if k == self.kind {
            return;
        }
        let (old, on, beats, depth) = (self.kind, self.on, k.snap(self.beats), self.depth);
        if let Some(s) = self.slot(old) {
            s.target = 0.0;
        }
        self.kind = k;
        self.beats = beats;
        if let Some(s) = self.slot(k) {
            s.target = if on { 1.0 } else { 0.0 };
            s.beats = beats;
            s.depth.set(depth);
            if !s.alive {
                s.depth.snap();
            }
        }
    }

    /// The beat length: the nearest the effect offers.
    pub fn set_beats(&mut self, beats: f64) {
        let b = self.kind.snap(beats);
        self.beats = b;
        let k = self.kind;
        if let Some(s) = self.slot(k) {
            s.beats = b;
        }
    }

    /// LEVEL/DEPTH, 0..=1 (smoothed).
    pub fn set_depth(&mut self, depth: f32) {
        if !depth.is_finite() {
            return;
        }
        self.depth = depth.clamp(0.0, 1.0);
        let (k, d) = (self.kind, self.depth);
        if let Some(s) = self.slot(k) {
            s.depth.set(d);
            if !s.alive {
                s.depth.snap();
            }
        }
    }

    /// FX ON/OFF (ramped; tails ring on after OFF).
    pub fn set_on(&mut self, on: bool) {
        self.on = on;
        let k = self.kind;
        if let Some(s) = self.slot(k) {
            s.target = if on { 1.0 } else { 0.0 };
        }
    }

    /// Noise's level from the next block (0..=1): a deck's channel fader, since the unit is
    /// after it. Ramped over the block.
    pub fn set_noise_level(&mut self, level: f32) {
        if level.is_finite() {
            self.noise_level = level.clamp(0.0, 1.0);
        }
    }

    /// Everything off now, tails too: they fade out over [`STOP_S`], then the unit is reset and
    /// rests (the decks stopping because the arrangement plays). No allocation.
    pub fn stop(&mut self) {
        self.set_on(false);
        for s in self.slots.iter_mut() {
            s.target = 0.0;
        }
        if self.active() && self.stopping.is_none() {
            let n = ((STOP_S * f64::from(self.sr)) as usize).max(1);
            self.stopping = Some((n, n));
        }
    }

    /// The tempo for the next block (bpm; clamped to [`MIN_BPM`]..[`MAX_BPM`], [`DEFAULT_BPM`]
    /// when not finite or not positive) and the beat position at its first frame, when known
    /// (else it runs on from the last).
    pub fn set_tempo(&mut self, bpm: f64, beat: Option<f64>) {
        self.bpm = if bpm.is_finite() && bpm > 0.0 { bpm.clamp(MIN_BPM, MAX_BPM) } else { DEFAULT_BPM };
        if let Some(b) = beat.filter(|b| b.is_finite()) {
            self.beat = b;
        }
    }

    /// Silences everything at once (tails too) and rests: a host's reset, never mid-performance.
    pub fn reset(&mut self) {
        for s in self.slots.iter_mut() {
            *s = Slot { depth: s.depth, beats: s.beats, ..Slot::default() };
            s.depth.snap();
        }
        let fx = &mut self.fx;
        fx.echo.clear();
        fx.delay.clear();
        fx.spiral.clear();
        fx.reverb.plate.reset();
        fx.flanger.lines.iter_mut().for_each(DelayLine::clear);
        fx.roll.ring.iter_mut().for_each(|r| r.iter_mut().for_each(|x| *x = 0.0));
        fx.roll.old = None;
        self.stopping = None;
        let on = self.on;
        self.set_on(on);
    }

    /// Runs the first two channels of `io` (L, R; a mono buffer is left alone) through the unit,
    /// in place, `frames` frames. Untouched while nothing is on or ringing. No allocation.
    pub fn process(&mut self, io: &mut [Vec<f32>], frames: usize) {
        let Some([l, r]) = io.get_mut(..2) else { return };
        let frames = frames.min(l.len()).min(r.len());
        let per_frame = self.bpm / 60.0 / f64::from(self.sr);
        if !self.active() {
            self.beat += frames as f64 * per_frame;
            return;
        }
        let mut done = 0;
        while done < frames {
            let n = (frames - done).min(self.max_block);
            self.chunk(l, r, done, n, per_frame);
            done += n;
            self.beat += n as f64 * per_frame;
            if let Some((left, _)) = self.stopping.as_mut() {
                *left = left.saturating_sub(n);
                if *left == 0 {
                    // Faded out: silent, cleared and at rest.
                    self.reset();
                    break;
                }
            }
        }
        self.noise_was = self.noise_level;
    }

    fn chunk(&mut self, l: &mut [f32], r: &mut [f32], off: usize, n: usize, per_frame: f64) {
        for (d, src) in self.dry.iter_mut().zip([&*l, &*r]) {
            for (i, x) in d.iter_mut().take(n).enumerate() {
                *x = src.get(off + i).copied().filter(|v| v.is_finite()).unwrap_or(0.0);
            }
        }
        let step = 1.0 / (RAMP_S * f64::from(self.sr)).max(1.0) as f32;
        for (k, kind) in FxKind::ALL.into_iter().enumerate() {
            let Some(slot) = self.slots.get_mut(k) else { continue };
            if !slot.alive && slot.target <= 0.0 {
                continue;
            }
            let len = frames_of(slot.beats, self.bpm, self.sr);
            let ctx = Ctx { sr: self.sr, beats: slot.beats, len, beat0: self.beat, per_frame, noise: (self.noise_was, self.noise_level) };
            if !slot.alive {
                slot.alive = true;
                slot.quiet = 0;
                let fx = &mut self.fx;
                match kind {
                    FxKind::Echo => fx.echo.start(len),
                    FxKind::Delay => fx.delay.start(len),
                    FxKind::Spiral => fx.spiral.start(len),
                    FxKind::Reverb => {}
                    FxKind::Flanger => fx.flanger.start(&ctx),
                    FxKind::Phaser => fx.phaser.start(&ctx),
                    FxKind::Filter => fx.filter.start(&ctx),
                    FxKind::Roll => fx.roll.start(len, slot.beats),
                    FxKind::Trans => fx.trans.start(),
                    FxKind::Noise => fx.noise.start(),
                }
            }
            let mut fed = false;
            for (g, d) in self.gate.iter_mut().zip(self.dep.iter_mut()).take(n) {
                slot.gate = if slot.gate < slot.target { (slot.gate + step).min(slot.target) } else { (slot.gate - step).max(slot.target) };
                *g = slot.gate;
                *d = slot.depth.next();
                fed |= slot.gate > 0.0;
            }
            for w in self.wet.iter_mut() {
                w.iter_mut().take(n).for_each(|x| *x = 0.0);
            }
            let (dry, wet, g, d, fx) = (&self.dry, &mut self.wet, &self.gate[..], &self.dep[..], &mut self.fx);
            // A tail's peak is taken before its depth: at LEVEL 0 it still rings in its lines.
            let held = match kind {
                FxKind::Echo => fx.echo.render(dry, wet, g, d, n, &ctx),
                FxKind::Reverb => fx.reverb.render(dry, wet, g, d, n, &ctx),
                FxKind::Delay => fx.delay.render(dry, wet, g, d, n, &ctx),
                FxKind::Spiral => fx.spiral.render(dry, wet, g, d, n, &ctx),
                FxKind::Flanger => {
                    fx.flanger.render(dry, wet, g, d, n, &ctx);
                    0.0
                }
                FxKind::Phaser => {
                    fx.phaser.render(dry, wet, g, d, n, &ctx);
                    0.0
                }
                FxKind::Filter => {
                    fx.filter.render(dry, wet, g, d, n, &ctx);
                    0.0
                }
                FxKind::Roll => {
                    fx.roll.render(dry, wet, g, d, n, &ctx);
                    0.0
                }
                FxKind::Trans => {
                    fx.trans.render(dry, wet, g, d, n, &ctx);
                    0.0
                }
                FxKind::Noise => {
                    fx.noise.render(wet, g, d, n, &ctx);
                    0.0
                }
            };
            // A stop fades everything out.
            let fade = self.stopping.map(|(left, len)| (left as f32, len.max(1) as f32));
            for (dst, w) in [&mut *l, &mut *r].into_iter().zip(self.wet.iter()) {
                for (i, v) in w.iter().take(n).enumerate() {
                    let v = if v.is_finite() { *v } else { 0.0 };
                    let k = fade.map_or(1.0, |(left, len)| ((left - i as f32 - 1.0) / len).clamp(0.0, 1.0));
                    if let Some(s) = dst.get_mut(off + i) {
                        *s += v * k;
                    }
                }
            }
            if slot.target <= 0.0 && slot.gate <= 0.0 {
                if kind.tail() {
                    slot.quiet = if fed || held > SILENT { 0 } else { slot.quiet.saturating_add(n) };
                    let hold = if kind == FxKind::Reverb { 0.3 * f64::from(self.sr) } else { len + 0.05 * f64::from(self.sr) };
                    if slot.quiet as f64 > hold {
                        slot.alive = false;
                        // What is left in its lines (below −100 dB) never comes back at the next ON.
                        match kind {
                            FxKind::Echo => self.fx.echo.clear(),
                            FxKind::Delay => self.fx.delay.clear(),
                            FxKind::Spiral => self.fx.spiral.clear(),
                            _ => self.fx.reverb.plate.reset(),
                        }
                    }
                } else {
                    slot.alive = false;
                }
            } else {
                slot.quiet = 0;
            }
        }
    }

    /// How long the unit rings after OFF (frames): the longest tail of the effect selected and
    /// those still sounding, for a host's tail length.
    pub fn tail_frames(&self) -> usize {
        let repeats = |fb: f32| 60.0 / (-20.0 * f64::from(fb).log10()) + 1.0;
        let tail = |kind: FxKind, beats: f64| {
            let len = frames_of(beats, self.bpm, self.sr);
            match kind {
                FxKind::Echo => len * repeats(ECHO_FEEDBACK),
                FxKind::Delay => 2.0 * len * repeats(DELAY_FEEDBACK),
                FxKind::Spiral => len * repeats(SPIRAL_FEEDBACK),
                FxKind::Reverb => (len * 1.3).max(0.1 * f64::from(self.sr)),
                _ => RAMP_S * f64::from(self.sr),
            }
        };
        let selected = tail(self.kind, self.beats);
        let frames = FxKind::ALL.into_iter().zip(self.slots.iter()).filter(|(_, s)| s.alive).map(|(k, s)| tail(k, s.beats)).fold(selected, f64::max);
        frames.clamp(0.0, 120.0 * f64::from(self.sr)) as usize
    }

    /// Lengths and capacities of its buffers (tests: they never change once built).
    #[doc(hidden)]
    pub fn storage(&self) -> Vec<(usize, usize)> {
        let fx = &self.fx;
        let mut v: Vec<(usize, usize)> = fx
            .echo
            .lines
            .iter()
            .chain(fx.delay.lines.iter())
            .chain(fx.spiral.input.iter())
            .chain(fx.spiral.repeats.iter())
            .chain(fx.spiral.shift.iter().map(|s| &s.line))
            .chain(fx.flanger.lines.iter())
            .map(DelayLine::storage)
            .collect();
        for b in self.dry.iter().chain(self.wet.iter()).chain(fx.roll.ring.iter()).chain([&self.gate, &self.dep]).chain(fx.reverb.buf.iter()) {
            v.push((b.len(), b.capacity()));
        }
        v
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use super::*;

    const SR: f32 = 48_000.0;
    const BLOCK: usize = 256;

    /// Runs `x` (mono, both channels) through `fx` a block at a time, `each` called before each
    /// block with its first frame.
    fn run(fx: &mut BeatFx, x: &[f32], mut each: impl FnMut(&mut BeatFx, usize)) -> [Vec<f32>; 2] {
        let mut out = [Vec::with_capacity(x.len()), Vec::with_capacity(x.len())];
        for (k, c) in x.chunks(BLOCK).enumerate() {
            each(fx, k * BLOCK);
            let mut io = vec![c.to_vec(), c.to_vec()];
            fx.process(&mut io, c.len());
            out[0].extend_from_slice(&io[0]);
            out[1].extend_from_slice(&io[1]);
        }
        out
    }

    fn unit(k: FxKind, beats: f64, depth: f32) -> BeatFx {
        let mut fx = BeatFx::new(SR, 512);
        fx.set_kind(k);
        fx.set_beats(beats);
        fx.set_depth(depth);
        fx.set_tempo(120.0, Some(0.0));
        fx
    }

    fn sine(n: usize, hz: f32, amp: f32) -> Vec<f32> {
        (0..n).map(|i| amp * (std::f32::consts::TAU * hz * i as f32 / SR).sin()).collect()
    }

    fn max_jump(x: &[f32]) -> f32 {
        x.windows(2).map(|w| (w[1] - w[0]).abs()).fold(0.0, f32::max)
    }

    fn rms(x: &[f32]) -> f32 {
        (x.iter().map(|v| v * v).sum::<f32>() / x.len().max(1) as f32).sqrt()
    }

    #[test]
    fn effects_parse_step_and_snap_their_beats() {
        assert_eq!(FxKind::parse("Spiral"), Some(FxKind::Spiral));
        assert_eq!(FxKind::Echo.step(-1), FxKind::Noise);
        assert_eq!(FxKind::Noise.step(1), FxKind::Echo);
        assert_eq!(FxKind::Trans.snap(16.0), 1.0, "Trans goes to 1 beat at most");
        assert_eq!(FxKind::Noise.snap(0.125), 1.0);
        assert_eq!(FxKind::Echo.step_beats(1.0, 1), 2.0);
        assert_eq!(FxKind::Echo.step_beats(0.125, -1), 0.125, "held at the end");
        assert_eq!(FxKind::Echo.step_beats(0.5, 1), 0.75);
        assert_eq!((beat_label(0.75), beat_label(16.0)), ("3/4".to_string(), "16".to_string()));
        for k in FxKind::ALL {
            assert!(k.beats().iter().all(|b| BEATS.contains(b)), "{k:?}");
            assert_eq!(FxKind::parse(k.id()), Some(k));
        }
    }

    #[test]
    fn an_echo_repeat_lands_exactly_a_beat_length_later_and_rings_after_off() {
        // 1 beat at 120 bpm is 24 000 frames.
        let mut fx = unit(FxKind::Echo, 1.0, 1.0);
        fx.set_on(true);
        let mut x = vec![0.0f32; 48_000 * 4];
        let at = 2_000;
        x[at] = 1.0;
        let out = run(&mut fx, &x, |fx, t| {
            if t >= 24_000 + 2_000 {
                fx.set_on(false);
            }
        });
        let peak = |from: usize, to: usize| (from..to).max_by(|a, b| out[0][*a].abs().total_cmp(&out[0][*b].abs())).unwrap();
        assert_eq!(peak(at + 100, at + 30_000), at + 24_000, "the first repeat");
        assert!((out[0][at + 24_000] - 1.0).abs() < 0.02, "at full depth the repeat is as loud: {}", out[0][at + 24_000]);
        // After OFF the input no longer feeds (an impulse then is not echoed) but the repeats
        // ring on, the second a beat after the first.
        let second = peak(at + 30_000, at + 60_000);
        assert!((second as i64 - (at + 48_000) as i64).abs() <= 2, "{second}");
        assert!(out[0][second].abs() > 0.2, "{}", out[0][second]);
        assert!(fx.ringing(), "the tail rings with FX off");
    }

    #[test]
    fn after_off_new_input_is_not_echoed() {
        let mut fx = unit(FxKind::Echo, 0.5, 1.0);
        fx.set_on(true);
        let mut x = vec![0.0f32; 48_000 * 2];
        x[1_000] = 1.0;
        // OFF at 0.5 s; a second impulse at 0.6 s must not repeat at 0.85 s.
        x[28_800] = 1.0;
        let out = run(&mut fx, &x, |fx, t| {
            if t >= 24_000 {
                fx.set_on(false);
            }
        });
        let echo_of_second = out[0][28_800 + 12_000];
        // The first impulse's repeats land at 13 000, 25 000, 37 000, 49 000: not at 40 800.
        assert!(echo_of_second.abs() < 1e-3, "{echo_of_second}");
        assert!(out[0][37_000].abs() > 0.03, "the first one's tail rings on: {}", out[0][37_000]);
    }

    #[test]
    fn delay_ping_pongs_and_spiral_rises_on_the_beat() {
        let mut fx = unit(FxKind::Delay, 0.25, 1.0);
        fx.set_on(true);
        let mut x = vec![0.0f32; 48_000 * 2];
        x[500] = 1.0;
        let out = run(&mut fx, &x, |_, _| {});
        // A quarter beat at 120 bpm: 6 000 frames. Left first, then right.
        assert!(out[0][6_500] > 0.4 && out[1][6_500].abs() < 1e-3, "{} {}", out[0][6_500], out[1][6_500]);
        assert!(out[1][12_500] > 0.4 && out[0][12_500].abs() < 1e-3);

        // Spiral: a tone's repeats a beat apart, each higher (more zero crossings per repeat).
        let mut fx = unit(FxKind::Spiral, 0.5, 1.0);
        fx.set_on(true);
        let mut x = vec![0.0f32; 48_000 * 3];
        x[..2_400].copy_from_slice(&sine(2_400, 440.0, 0.5));
        let out = run(&mut fx, &x, |fx, t| {
            if t > 2_400 {
                fx.set_on(false);
            }
        });
        let crossings = |s: &[f32]| s.windows(2).filter(|w| w[0] <= 0.0 && w[1] > 0.0).count();
        let rep = |k: usize| &out[0][k * 12_000 + 600..k * 12_000 + 1_800];
        let (c1, c2, c3) = (crossings(rep(1)), crossings(rep(2)), crossings(rep(3)));
        assert!(rms(rep(1)) > 0.1 && rms(rep(2)) > 0.02, "repeats on the beat: {} {}", rms(rep(1)), rms(rep(2)));
        assert!(c2 > c1 && c3 > c2, "each repeat climbs: {c1} {c2} {c3}");
    }

    #[test]
    fn lfo_effects_cycle_once_a_beat_length() {
        // The filter's sweep closes once a period: the output's level dips each 2 beats (1 s).
        let mut fx = unit(FxKind::Filter, 2.0, 1.0);
        fx.set_on(true);
        let x = sine(48_000 * 4, 3_000.0, 0.5);
        let out = run(&mut fx, &x, |_, _| {});
        let env: Vec<f32> = out[0].chunks(480).map(rms).collect();
        // Where it falls through a level on its way down: once a period.
        let falls: Vec<usize> = (1..env.len()).filter(|&i| env[i - 1] >= 0.15 && env[i] < 0.15).collect();
        assert!(falls.len() >= 3, "{falls:?}");
        for w in falls.windows(2) {
            assert!((w[1] as i64 - w[0] as i64 - 100).abs() <= 1, "a period of 100 × 10 ms: {falls:?}");
        }
        // The flanger and phaser move with the same period: their level modulates over a cycle.
        for k in [FxKind::Flanger, FxKind::Phaser] {
            let mut fx = unit(k, 1.0, 1.0);
            fx.set_on(true);
            let x = sine(48_000 * 2, 1_000.0, 0.5);
            let out = run(&mut fx, &x, |_, _| {});
            let env: Vec<f32> = out[0][2_400..].chunks(1_200).map(rms).collect();
            let (lo, hi) = env.iter().fold((f32::MAX, 0.0f32), |(a, b), v| (a.min(*v), b.max(*v)));
            assert!(hi - lo > 0.05, "{k:?}: {lo} {hi}");
        }
    }

    #[test]
    fn roll_repeats_its_slice_and_trans_gates_on_the_beat() {
        // A ramp, so where the output reads from is plain. Roll ON at 0.25 s, half a beat
        // (12 000 frames): the first pass is live, then the slice repeats.
        let mut fx = unit(FxKind::Roll, 0.5, 1.0);
        let x: Vec<f32> = (0..96_000).map(|i| (i as f32 / 96_000.0) - 0.5).collect();
        let on_at = 12_032;
        let out = run(&mut fx, &x, |fx, t| {
            if t >= on_at {
                fx.set_on(true);
            }
            if t >= 72_000 {
                fx.set_on(false);
            }
        });
        let start = on_at;
        // Past the ON ramp, a slice length on (past the seam), it plays the slice again.
        for k in [1usize, 2, 3] {
            let i = start + k * 12_000 + 1_000;
            assert!((out[0][i] - x[start + 1_000]).abs() < 1e-3, "pass {k}: {} vs {}", out[0][i], x[start + 1_000]);
        }
        // OFF: the dry is back.
        assert!((out[0][80_000] - x[80_000]).abs() < 1e-6);
        assert!(max_jump(&out[0]) < 0.02, "no clicks at its seams: {}", max_jump(&out[0]));

        // Trans at 1/4 beat (6 000 frames): open the first half, cut the second, on the beat.
        let mut fx = unit(FxKind::Trans, 0.25, 1.0);
        fx.set_on(true);
        let x = vec![0.5f32; 48_000];
        let out = run(&mut fx, &x, |fx, t| fx.set_tempo(120.0, Some(t as f64 / 24_000.0)));
        for b in 2..7 {
            let edge = b * 6_000;
            assert!(out[0][edge + 1_500] > 0.49, "open in the first half of {b}");
            assert!(out[0][edge + 4_500] < 0.01, "cut in the second half of {b}");
            assert!(out[0][edge + 3_000 + 200] < 0.01 && out[0][edge + 2_990] > 0.49, "the cut starts on the half beat");
        }
    }

    #[test]
    fn noise_rises_with_depth() {
        let level = |depth: f32| {
            let mut fx = unit(FxKind::Noise, 1.0, depth);
            fx.set_on(true);
            let out = run(&mut fx, &vec![0.0; 48_000], |_, _| {});
            // It fades in from silence (the gate's ramp and the riser): no click at ON.
            assert!(out[0][..96].iter().all(|v| v.abs() < 0.01), "{:?}", &out[0][..96]);
            let tail = &out[0][36_000..];
            // Its brightness: the share of its energy in sample-to-sample differences.
            let diff: Vec<f32> = tail.windows(2).map(|w| w[1] - w[0]).collect();
            (rms(tail), rms(&diff) / rms(tail).max(1e-9))
        };
        let (l1, b1) = level(0.2);
        let (l2, b2) = level(0.6);
        let (l3, b3) = level(1.0);
        assert!(l1 < l2 && l2 < l3, "louder: {l1} {l2} {l3}");
        assert!(b1 < b2 && b2 < b3, "higher: {b1} {b2} {b3}");
    }

    #[test]
    fn switching_on_off_effect_and_beat_never_clicks() {
        // A low sine (its own sample-to-sample step is small): any click stands out.
        let x = sine(48_000 * 3, 80.0, 0.5);
        let natural = max_jump(&x);
        for k in FxKind::ALL {
            // Switched to the next effect (past Noise: broadband, its fade-in is checked in
            // noise_rises_with_depth).
            let next = if k.step(1) == FxKind::Noise { k.step(2) } else { k.step(1) };
            let mut fx = unit(k, 1.0, 0.8);
            let out = run(&mut fx, &x, |fx, t| match t {
                12_032 => fx.set_on(true),
                36_096 => fx.set_beats(fx.kind().step_beats(fx.beats(), -1)),
                60_160 => fx.set_kind(next),
                84_224 => fx.set_depth(0.2),
                108_288 => fx.set_on(false),
                _ => {}
            });
            // Noise adds a broadband signal: its own jumps are the noise, not a click.
            let limit = if k == FxKind::Noise { f32::MAX } else { natural * 4.0 + 0.01 };
            let j = max_jump(&out[0]).max(max_jump(&out[1]));
            assert!(j < limit, "{k:?}: max jump {j} (the dry's {natural})");
        }
    }

    #[test]
    fn nothing_on_and_nothing_ringing_leaves_the_audio_untouched() {
        let x = sine(48_000, 220.0, 0.5);
        let mut fx = unit(FxKind::Echo, 0.25, 1.0);
        let out = run(&mut fx, &x, |_, _| {});
        assert_eq!(out[0], x, "off from the start: bit for bit");
        // On for a moment: then the tail dies and the unit rests, bit for bit again.
        let mut silent = vec![0.0f32; 48_000 * 8];
        silent[..x.len()].copy_from_slice(&x);
        let out = run(&mut fx, &silent, |fx, t| fx.set_on(t < 4_096));
        assert!(!fx.active(), "rests once the tail died");
        assert!(out[0][48_000 * 7..].iter().all(|v| *v == 0.0));
        let again = run(&mut fx, &x, |_, _| {});
        assert_eq!(again[0], x);
    }

    #[test]
    fn processing_keeps_every_buffer_it_was_built_with() {
        let mut fx = BeatFx::new(SR, 512);
        let before = fx.storage();
        let x = sine(48_000 * 2, 330.0, 0.5);
        for k in FxKind::ALL {
            fx.set_kind(k);
            for b in k.beats() {
                fx.set_beats(*b);
                fx.set_on(true);
                // Blocks of every size up to past the unit's own (it chunks them).
                for n in [1usize, 37, 512, 1_000] {
                    let mut io = vec![x[..n].to_vec(), x[..n].to_vec()];
                    fx.process(&mut io, n);
                }
                fx.set_tempo(10.0, None);
                let mut io = vec![x[..256].to_vec(), x[..256].to_vec()];
                fx.process(&mut io, 256);
                fx.set_tempo(400.0, None);
                fx.process(&mut io, 256);
                fx.set_on(false);
            }
        }
        assert_eq!(fx.storage(), before);
    }

    #[test]
    fn a_tail_silenced_by_its_depth_never_comes_back_at_the_next_on() {
        for k in [FxKind::Echo, FxKind::Delay, FxKind::Spiral, FxKind::Reverb] {
            let mut fx = unit(k, 1.0, 1.0);
            fx.set_on(true);
            let x = sine(4_800, 440.0, 0.5);
            run(&mut fx, &x, |_, _| {});
            fx.set_on(false);
            fx.set_depth(0.0);
            // Two seconds at LEVEL 0: the tail rings on in its lines, unheard, then dies.
            run(&mut fx, &vec![0.0; 48_000 * 20], |_, _| {});
            assert!(!fx.active(), "{k:?}: the tail died");
            fx.set_depth(1.0);
            fx.set_on(true);
            let out = run(&mut fx, &vec![0.0; 48_000 * 3], |_, _| {});
            let peak = out[0].iter().chain(out[1].iter()).fold(0.0f32, |m, v| m.max(v.abs()));
            assert!(peak < 1e-6, "{k:?}: a ghost of the old tail: {peak}");
        }
    }

    #[test]
    fn stop_fades_everything_out_fast_and_rests() {
        for k in [FxKind::Noise, FxKind::Echo, FxKind::Reverb] {
            let mut fx = unit(k, 4.0f64.min(k.beats().last().copied().unwrap_or(1.0)), 1.0);
            fx.set_on(true);
            let x = sine(48_000, 220.0, 0.5);
            run(&mut fx, &x, |_, _| {});
            fx.stop();
            assert!(!fx.on());
            let out = run(&mut fx, &vec![0.0; 9_600], |_, _| {});
            assert!(!fx.active(), "{k:?}: at rest after the fade");
            let after = (STOP_S * 48_000.0) as usize + BLOCK;
            assert!(out[0][after..].iter().all(|v| *v == 0.0), "{k:?}: silent after {STOP_S} s");
            assert!(max_jump(&out[0][..after]) < 0.5, "{k:?}: faded, not cut");
        }
    }

    #[test]
    fn noise_follows_its_level_and_sweeps_start_on_the_grid() {
        let mut fx = unit(FxKind::Noise, 1.0, 1.0);
        fx.set_on(true);
        fx.set_noise_level(0.0);
        let out = run(&mut fx, &vec![0.0; 24_000], |_, _| {});
        assert!(out[0][BLOCK..].iter().all(|v| v.abs() < 1e-6), "a downed fader silences the noise (after its ramp)");
        // The filter sweep at ON a quarter of the way through its period: on the grid, it is
        // already a quarter down (the same wherever ON lands in the block).
        let mut a = unit(FxKind::Filter, 4.0, 1.0);
        a.set_tempo(120.0, Some(1.0));
        a.set_on(true);
        let x = sine(4_800, 3_000.0, 0.5);
        let out = run(&mut a, &x, |_, _| {});
        let mut b = unit(FxKind::Filter, 4.0, 1.0);
        b.set_tempo(120.0, Some(0.0));
        b.set_on(true);
        let ref_out = run(&mut b, &x, |_, _| {});
        assert!(
            rms(&out[0][2_400..]) < 0.8 * rms(&ref_out[0][2_400..]),
            "already swept down: {} {}",
            rms(&out[0][2_400..]),
            rms(&ref_out[0][2_400..])
        );
    }

    #[test]
    fn hostile_input_and_tempo_stay_finite() {
        let mut fx = BeatFx::new(f32::NAN, 0);
        for k in FxKind::ALL {
            fx.set_kind(k);
            fx.set_on(true);
            fx.set_depth(f32::INFINITY);
            fx.set_tempo(f64::NAN, Some(f64::INFINITY));
            let mut io = vec![vec![f32::NAN, f32::INFINITY, 1e30, -1e30, 0.5], vec![0.5; 5]];
            fx.process(&mut io, 5);
            fx.process(&mut io, 100);
            assert!(io[1].iter().all(|v| v.is_finite()), "{k:?}: {:?}", io[1]);
            let mut mono = vec![vec![0.5f32; 64]];
            fx.process(&mut mono, 64);
            assert_eq!(mono[0], vec![0.5; 64], "a mono buffer is left alone");
        }
    }
}
