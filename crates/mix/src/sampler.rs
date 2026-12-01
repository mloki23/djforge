//! The decks' sampler: sixteen slots of samples played from the pads over the master, as on a
//! DJ controller's SAMPLER pad mode (Deck A's pads play slots 1–8, Deck B's 9–16).
//!
//! **Slots.** A slot holds a sample ([`Sample`]: decoded audio at the session's rate, built off
//! the audio thread as a [`PreparedSample`]), its mode, loop length and gain:
//! - **One-shot** ([`SampleMode::OneShot`]): a hit plays the sample once from its start, at its
//!   own pitch; a hit while it plays starts it again (the old sound fades out over the decks'
//!   [`crate::decks::XFADE_S`]).
//! - **Loop** ([`SampleMode::Loop`]): the sample is `beats` beats long and loops. While a deck
//!   plays (with a beat grid) a hit starts it on the deck's next beat, and it plays at the
//!   deck's tempo (by varispeed: its pitch follows), its phase held to the deck's beat with the
//!   decks' gentle sync trim. With no deck playing it starts at once and plays at its own
//!   tempo. A hit while it plays starts it again (on the next beat); stop it with
//!   [`SamplerCmd::Stop`] (Shift + pad).
//!
//! The clock a loop follows is the decks' tempo master: the sync master while it plays, else the
//! deck playing (the louder of two). The sampler's mix goes into the decks' master bus after the
//! crossfader, at the master volume, before the master's Beat FX and the limiter
//! ([`crate::decks::Decks`]).
//!
//! Every start and stop is reported, with where in the block it fell, for recording the live mix
//! ([`SamplerBlock`]). Nothing here allocates, locks or frees on the audio thread: a sample
//! taken off a slot goes back to the host to be dropped.

use soundcraft_dsp::db_to_gain;
use soundcraft_model::SourceAudio;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

/// Sampler slots.
pub const SLOTS: usize = 16;
/// Pads a deck's side plays (Deck A: slots 1–8; Deck B: 9–16).
pub const PADS: usize = 8;
/// The sampler volume's range (dB; the bottom is silence).
pub const VOLUME_DB: (f32, f32) = (-60.0, 0.0);
/// The sampler volume to start with (dB).
pub const DEFAULT_VOLUME_DB: f32 = -3.0;
/// A slot's gain range (dB).
pub const GAIN_DB: (f32, f32) = (-24.0, 12.0);
/// A loop's length range (beats).
pub const LOOP_BEATS: (f64, f64) = (0.25, 256.0);
/// Starts and stops a [`SamplerBlock`] holds; more in one block are counted in its `lost`.
pub const BLOCK_EVENTS: usize = 8;
/// The phase trim that holds a loop to the deck's beat (as the decks' sync).
const SYNC_GAIN: f64 = crate::decks::SYNC_GAIN;
const SYNC_MAX: f64 = crate::decks::SYNC_MAX;

/// How a slot plays its sample.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SampleMode {
    #[default]
    OneShot,
    Loop,
}

impl SampleMode {
    pub fn id(self) -> &'static str {
        match self {
            SampleMode::OneShot => "oneshot",
            SampleMode::Loop => "loop",
        }
    }

    pub fn parse(s: &str) -> Option<SampleMode> {
        match s.to_ascii_lowercase().as_str() {
            "oneshot" | "one-shot" | "one_shot" | "shot" => Some(SampleMode::OneShot),
            "loop" => Some(SampleMode::Loop),
            _ => None,
        }
    }
}

/// A sample: its audio (at the session's rate) and what it is.
#[derive(Debug)]
pub struct Sample {
    pub source: Arc<SourceAudio>,
    pub title: String,
    pub path: String,
}

impl Sample {
    /// Frames of audio.
    pub fn frames(&self) -> usize {
        self.source.buffer.channels.iter().map(Vec::len).max().unwrap_or(0)
    }
}

/// The next [`PreparedSample::load`].
static NEXT_LOAD: AtomicU64 = AtomicU64::new(1);

/// A sample ready for a slot. Built off the audio thread; the one it replaces comes back to be
/// dropped there.
#[derive(Debug)]
pub struct PreparedSample {
    sample: Arc<Sample>,
    load: u64,
}

impl PreparedSample {
    pub fn new(sample: Arc<Sample>) -> PreparedSample {
        PreparedSample { sample, load: NEXT_LOAD.fetch_add(1, Ordering::Relaxed) }
    }

    pub fn sample(&self) -> &Arc<Sample> {
        &self.sample
    }

    /// Identifies this load in [`SlotState::load`].
    pub fn load(&self) -> u64 {
        self.load
    }
}

/// A sampler control (slots count from 0).
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum SamplerCmd {
    /// A pad hit: plays the slot (again, from its start, if it plays).
    Play(usize),
    Stop(usize),
    StopAll,
    /// The slot's mode and loop length (beats, [`LOOP_BEATS`]).
    Mode {
        slot: usize,
        mode: SampleMode,
        beats: f64,
    },
    /// The slot's gain (dB, [`GAIN_DB`]).
    Gain {
        slot: usize,
        db: f32,
    },
    /// The sampler volume (dB, [`VOLUME_DB`]).
    Volume(f32),
}

/// A slot as published.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct SlotState {
    /// Its sample's load ([`PreparedSample::load`]), 0 for none.
    pub load: u64,
    pub mode: SampleMode,
    pub beats: f64,
    pub gain_db: f32,
    pub playing: bool,
    /// A loop waiting for the deck's next beat to start.
    pub armed: bool,
    /// How far through the sample it is (0..1).
    pub progress: f32,
}

/// The sampler as published.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SamplerState {
    pub slots: [SlotState; SLOTS],
    pub volume_db: f32,
}

impl Default for SamplerState {
    fn default() -> SamplerState {
        SamplerState { slots: [SlotState::default(); SLOTS], volume_db: DEFAULT_VOLUME_DB }
    }
}

/// A slot starting or stopping, `at` frames into the block.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct SampleEvent {
    pub at: u32,
    pub slot: u8,
    /// A start (else a stop).
    pub start: bool,
    /// The sample's load.
    pub load: u64,
    /// A start: where in the sample (source samples), its mode and loop length, its gain (dB),
    /// and whether it follows a deck's tempo (a synced loop).
    pub pos: f64,
    pub mode: SampleMode,
    pub beats: f64,
    pub gain_db: f32,
    pub synced: bool,
    /// A stop: frames it fades out over (0: the sample ended).
    pub fade: u32,
}

/// What the sampler did over one block, for recording the performance. Fixed-size and `Copy`.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct SamplerBlock {
    pub events: [SampleEvent; BLOCK_EVENTS],
    pub n_events: u8,
    pub lost: u8,
    /// The sampler volume's gain as the block ended.
    pub gain: f32,
}

impl SamplerBlock {
    pub fn events(&self) -> &[SampleEvent] {
        self.events.get(..usize::from(self.n_events).min(BLOCK_EVENTS)).unwrap_or(&[])
    }

    fn push(&mut self, e: SampleEvent) {
        match self.events.get_mut(usize::from(self.n_events)) {
            Some(slot) => {
                *slot = e;
                self.n_events += 1;
            }
            None => self.lost = self.lost.saturating_add(1),
        }
    }
}

/// The deck tempo a loop follows this block: its bpm and its beat at the block's start.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Clock {
    pub bpm: f64,
    pub beat: f64,
}

/// A sound fading out (a slot hit again or stopped).
#[derive(Debug, Clone, Copy)]
struct Tail {
    pos: f64,
    rate: f64,
    left: usize,
    looped: bool,
    /// It reads the slot's retired sample (the one just replaced).
    retired: bool,
}

#[derive(Debug)]
struct Slot {
    sample: Option<Box<PreparedSample>>,
    /// A sample replaced while it sounded: its tail plays out, then the host takes it.
    retired: Option<Box<PreparedSample>>,
    mode: SampleMode,
    beats: f64,
    gain_db: f32,
    /// The gain as the last block ended.
    g: f32,
    playing: bool,
    armed: bool,
    synced: bool,
    pos: f64,
    rate: f64,
    tail: Option<Tail>,
}

impl Slot {
    fn new() -> Slot {
        Slot {
            sample: None,
            retired: None,
            mode: SampleMode::OneShot,
            beats: 4.0,
            gain_db: 0.0,
            g: 0.0,
            playing: false,
            armed: false,
            synced: false,
            pos: 0.0,
            rate: 1.0,
            tail: None,
        }
    }

    fn frames(&self) -> usize {
        self.sample.as_ref().map_or(0, |s| s.sample.frames())
    }

    fn sounding(&self) -> bool {
        self.playing || self.armed || self.tail.is_some()
    }

    /// What it plays fades out (over `xf` frames).
    fn fade_out(&mut self, xf: usize) {
        if self.playing {
            self.tail = Some(Tail { pos: self.pos, rate: self.rate, left: xf, looped: self.mode == SampleMode::Loop, retired: false });
        }
        self.playing = false;
        self.armed = false;
    }

    /// The sample's own tempo as a loop of `beats` beats (bpm at `sr`).
    fn own_bpm(&self, sr: f64) -> f64 {
        let f = self.frames().max(1) as f64;
        self.beats * 60.0 * sr / f
    }
}

/// Adds `src` from `pos` at `rate` into `out` frames `from..n` with gain ramp `g0..g1` (over the
/// block) times `fade` (a fade-out over `fade_len` frames when `Some`), looping when `looped`.
/// Returns the position it reached, or `None` once a one-shot ran off its end (and where).
#[allow(clippy::too_many_arguments)]
fn play(
    src: &[Vec<f32>],
    out: &mut [Vec<f32>],
    from: usize,
    n: usize,
    mut pos: f64,
    rate: f64,
    (g0, g1): (f32, f32),
    looped: bool,
    fade: Option<(usize, usize)>,
) -> (f64, Option<usize>) {
    let frames = src.iter().map(Vec::len).max().unwrap_or(0);
    if frames == 0 {
        return (pos, Some(from));
    }
    let len = frames as f64;
    let read = |ch: &[f32], p: f64| -> f32 {
        let i = p.floor();
        let t = (p - i) as f32;
        let i = i as usize;
        let a = ch.get(i).copied().unwrap_or(0.0);
        let b = match ch.get(i + 1) {
            Some(b) => *b,
            None if looped => ch.first().copied().unwrap_or(0.0),
            None => 0.0,
        };
        let v = a + (b - a) * t;
        if v.is_finite() { v } else { 0.0 }
    };
    let nf = n.max(1) as f32;
    for i in from..n {
        if pos >= len || pos < 0.0 {
            if looped {
                pos = pos.rem_euclid(len);
            } else {
                return (pos, Some(i));
            }
        }
        let t = (i + 1) as f32 / nf;
        let mut g = g0 + (g1 - g0) * t;
        if let Some((left, total)) = fade {
            let k = left.saturating_sub(i - from);
            if k == 0 {
                return (pos, Some(i));
            }
            g *= k as f32 / total.max(1) as f32;
        }
        for (c, o) in out.iter_mut().enumerate() {
            let ch = src.get(c).or_else(|| src.first()).map_or(&[][..], Vec::as_slice);
            if let Some(d) = o.get_mut(i) {
                *d += read(ch, pos) * g;
            }
        }
        pos += rate;
    }
    (pos, None)
}

/// The sixteen slots and their mix.
pub struct Sampler {
    sr: f64,
    max_block: usize,
    xf: usize,
    slots: [Slot; SLOTS],
    volume_db: f32,
    /// The mix of the last block (L, R).
    buf: Vec<Vec<f32>>,
    block: SamplerBlock,
}

impl Sampler {
    /// The sampler for blocks of up to `max_block` frames at `sr` (allocates), with jumps' and
    /// stops' fades `xf` frames long.
    pub fn new(sr: f64, max_block: usize, xf: usize) -> Sampler {
        Sampler {
            sr,
            max_block,
            xf: xf.max(1),
            slots: std::array::from_fn(|_| Slot::new()),
            volume_db: DEFAULT_VOLUME_DB,
            buf: vec![vec![0.0; max_block]; 2],
            block: SamplerBlock::default(),
        }
    }

    /// Something sounds (or waits for a beat to start).
    pub fn sounding(&self) -> bool {
        self.slots.iter().any(Slot::sounding)
    }

    /// Puts `sample` on slot `slot` (`None`: clears it). A slot that sounds fades out first.
    /// Returns what is to be dropped off the audio thread now; a sample whose tail still plays
    /// comes back later from [`Sampler::take_retired`].
    pub fn load(&mut self, slot: usize, sample: Option<Box<PreparedSample>>) -> Option<Box<PreparedSample>> {
        let xf = self.xf;
        let Some(s) = self.slots.get_mut(slot) else { return sample };
        // What it played stops (for the recording too).
        if s.playing {
            let load = s.sample.as_ref().map_or(0, |p| p.load);
            let fade = if s.retired.is_none() { xf as u32 } else { 0 };
            self.block.push(SampleEvent { slot: slot as u8, load, fade, ..SampleEvent::default() });
        }
        if s.playing && s.retired.is_none() {
            s.tail = Some(Tail { pos: s.pos, rate: s.rate, left: xf, looped: s.mode == SampleMode::Loop, retired: true });
            s.playing = false;
            s.armed = false;
            s.retired = std::mem::replace(&mut s.sample, sample);
            return None;
        }
        s.playing = false;
        s.armed = false;
        if s.tail.is_some_and(|t| !t.retired) {
            s.tail = None;
        }
        std::mem::replace(&mut s.sample, sample)
    }

    /// A sample taken off a slot whose tail has played out, for the host to drop.
    pub fn take_retired(&mut self) -> Option<Box<PreparedSample>> {
        self.slots.iter_mut().filter(|s| s.tail.is_none_or(|t| !t.retired)).find_map(|s| s.retired.take())
    }

    /// Every sample it holds, taken out (the engine is going away).
    pub fn drain(&mut self) -> impl Iterator<Item = Box<PreparedSample>> + '_ {
        self.slots.iter_mut().flat_map(|s| [s.sample.take(), s.retired.take()]).flatten()
    }

    /// Applies a command (no allocation).
    pub fn apply(&mut self, cmd: SamplerCmd) {
        let xf = self.xf;
        match cmd {
            SamplerCmd::Play(k) => {
                if let Some(s) = self.slots.get_mut(k).filter(|s| s.sample.is_some()) {
                    s.fade_out(xf);
                    s.armed = true;
                }
            }
            SamplerCmd::Stop(k) => {
                if let Some(s) = self.slots.get_mut(k) {
                    let was = s.playing;
                    s.fade_out(xf);
                    if was {
                        let load = s.sample.as_ref().map_or(0, |p| p.load);
                        self.block.push(SampleEvent { slot: k as u8, load, fade: xf as u32, ..SampleEvent::default() });
                    }
                }
            }
            SamplerCmd::StopAll => {
                for k in 0..SLOTS {
                    self.apply(SamplerCmd::Stop(k));
                }
            }
            SamplerCmd::Mode { slot, mode, beats } => {
                if let Some(s) = self.slots.get_mut(slot) {
                    s.mode = mode;
                    if beats.is_finite() {
                        s.beats = beats.clamp(LOOP_BEATS.0, LOOP_BEATS.1);
                    }
                }
            }
            SamplerCmd::Gain { slot, db } => {
                if let Some(s) = self.slots.get_mut(slot).filter(|_| db.is_finite()) {
                    s.gain_db = db.clamp(GAIN_DB.0, GAIN_DB.1);
                }
            }
            SamplerCmd::Volume(db) => {
                if db.is_finite() {
                    self.volume_db = db.clamp(VOLUME_DB.0, VOLUME_DB.1);
                }
            }
        }
    }

    fn volume_gain(&self) -> f32 {
        if self.volume_db <= VOLUME_DB.0 { 0.0 } else { db_to_gain(self.volume_db) }
    }

    /// Renders the next `frames` frames (into [`Sampler::output`]) following `clock` (a deck
    /// playing, with a grid), and notes its starts and stops. No allocation.
    pub fn render(&mut self, frames: usize, clock: Option<Clock>) {
        let n = frames.min(self.max_block);
        for c in self.buf.iter_mut() {
            c.iter_mut().take(n).for_each(|x| *x = 0.0);
        }
        let vol = self.volume_gain();
        self.block.gain = vol;
        let (sr, xf) = (self.sr, self.xf);
        // Beats a frame at the clock's tempo.
        let bpf = clock.map(|c| c.bpm / 60.0 / sr);
        let mut events: [Option<SampleEvent>; SLOTS] = [None; SLOTS];
        for (k, s) in self.slots.iter_mut().enumerate() {
            let g1 = if s.gain_db.is_finite() { db_to_gain(s.gain_db) } else { 1.0 } * vol;
            // A sound starting now starts at the gain it is to have.
            let g0 = if s.playing || s.tail.is_some() { s.g } else { g1 };
            // The old sound fades out.
            if let Some(mut t) = s.tail.take() {
                let src = if t.retired { s.retired.as_ref() } else { s.sample.as_ref() };
                if let Some(p) = src {
                    let (pos, ended) =
                        play(&p.sample.source.buffer.channels, &mut self.buf, 0, n, t.pos, t.rate, (g0, g1), t.looped, Some((t.left, xf)));
                    t.pos = pos;
                    t.left = t.left.saturating_sub(n);
                    if ended.is_none() && t.left > 0 {
                        s.tail = Some(t);
                    }
                }
            }
            let Some(p) = s.sample.as_ref() else {
                s.g = g1;
                continue;
            };
            let len = p.sample.frames() as f64;
            let looped = s.mode == SampleMode::Loop;
            let mut from = 0usize;
            if s.armed {
                // A loop waits for the deck's next beat; a one-shot starts at once.
                let at = match (looped, clock, bpf) {
                    (true, Some(c), Some(b)) if b > 0.0 => {
                        let to_beat = c.beat.ceil() - c.beat;
                        let to_beat = if to_beat < 1e-9 { 0.0 } else { to_beat };
                        let f = (to_beat / b).ceil();
                        (f < n as f64).then_some(f.max(0.0) as usize)
                    }
                    _ => Some(0),
                };
                let Some(at) = at else {
                    s.g = g1;
                    continue;
                };
                s.armed = false;
                s.playing = true;
                s.pos = 0.0;
                s.synced = looped && clock.is_some();
                s.rate = match clock.filter(|_| looped) {
                    Some(c) => c.bpm / s.own_bpm(sr).max(1e-9),
                    None => 1.0,
                };
                from = at;
                events[k] = Some(SampleEvent {
                    at: at as u32,
                    slot: k as u8,
                    start: true,
                    load: p.load,
                    pos: 0.0,
                    mode: s.mode,
                    beats: s.beats,
                    gain_db: s.gain_db,
                    synced: s.synced,
                    fade: 0,
                });
            }
            if !s.playing {
                s.g = g1;
                continue;
            }
            if looped {
                if let (Some(c), Some(b)) = (clock, bpf) {
                    // The deck's tempo, the phase held to its beat.
                    let base = c.bpm / s.own_bpm(sr).max(1e-9);
                    let spb = len / s.beats.max(LOOP_BEATS.0);
                    let deck_beat = c.beat + from as f64 * b;
                    let e = s.pos / spb.max(1e-9) - deck_beat;
                    let e = e - e.round();
                    s.rate = base * (1.0 + (-SYNC_GAIN * e).clamp(-SYNC_MAX, SYNC_MAX));
                    s.synced = true;
                }
            } else {
                s.rate = 1.0;
            }
            let (pos, ended) = play(&p.sample.source.buffer.channels, &mut self.buf, from, n, s.pos, s.rate, (g0, g1), looped, None);
            s.pos = pos;
            if let Some(at) = ended {
                s.playing = false;
                events[k] = events[k].or(Some(SampleEvent { at: at as u32, slot: k as u8, load: p.load, fade: 0, ..SampleEvent::default() }));
                if events[k].is_some_and(|e| e.start) {
                    // Started and ended in one block: both are noted.
                    self.block.push(events[k].take().unwrap_or_default());
                    events[k] = Some(SampleEvent { at: at as u32, slot: k as u8, load: p.load, fade: 0, ..SampleEvent::default() });
                }
            }
            s.g = g1;
        }
        for e in events.into_iter().flatten() {
            self.block.push(e);
        }
    }

    /// The mix of the last [`Sampler::render`] (L, R; its first `frames`).
    pub fn output(&self) -> &[Vec<f32>] {
        &self.buf
    }

    /// What it did since last asked (the starts and stops of the blocks since), taken.
    pub fn take_block(&mut self) -> SamplerBlock {
        let gain = self.volume_gain();
        let mut b = std::mem::take(&mut self.block);
        b.gain = gain;
        b
    }

    pub fn state(&self) -> SamplerState {
        let mut out = SamplerState { volume_db: self.volume_db, ..SamplerState::default() };
        for (o, s) in out.slots.iter_mut().zip(self.slots.iter()) {
            let f = s.frames().max(1) as f64;
            *o = SlotState {
                load: s.sample.as_ref().map_or(0, |p| p.load),
                mode: s.mode,
                beats: s.beats,
                gain_db: s.gain_db,
                playing: s.playing,
                armed: s.armed,
                progress: if s.playing { (s.pos / f).clamp(0.0, 1.0) as f32 } else { 0.0 },
            };
        }
        out
    }

    /// Lengths and capacities of its buffers (they never change once built).
    #[doc(hidden)]
    pub fn storage(&self) -> Vec<(usize, usize)> {
        let mut v = vec![(self.buf.len(), self.buf.capacity())];
        v.extend(self.buf.iter().map(|c| (c.len(), c.capacity())));
        v
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use soundcraft_audio_io::AudioBuffer;

    const SR: f64 = 48_000.0;

    fn sample(frames: usize, value: f32) -> Box<PreparedSample> {
        let ch = vec![value; frames];
        let source = Arc::new(SourceAudio::new(AudioBuffer { sample_rate: 48_000, channels: vec![ch.clone(), ch] }));
        Box::new(PreparedSample::new(Arc::new(Sample { source, title: "s".into(), path: "s.wav".into() })))
    }

    fn sampler() -> Sampler {
        let mut s = Sampler::new(SR, 512, 96);
        s.apply(SamplerCmd::Volume(0.0));
        s
    }

    fn sum(s: &Sampler, n: usize) -> f32 {
        s.output()[0].iter().take(n).sum()
    }

    #[test]
    fn a_one_shot_plays_once_from_its_start_and_reports_its_start_and_end() {
        let mut s = sampler();
        assert!(s.load(0, Some(sample(1000, 0.5))).is_none());
        s.render(512, None);
        assert_eq!(sum(&s, 512), 0.0, "nothing until hit");
        s.apply(SamplerCmd::Play(0));
        s.render(512, None);
        assert!((sum(&s, 512) - 256.0).abs() < 1.0, "a whole block at 0.5: {}", sum(&s, 512));
        let b = s.take_block();
        assert_eq!(b.events().len(), 1);
        assert!(b.events()[0].start && b.events()[0].at == 0 && b.events()[0].mode == SampleMode::OneShot);
        s.render(512, None);
        // 488 frames left, then silence; the end is reported where it fell.
        assert!((sum(&s, 512) - 244.0).abs() < 1.0);
        let b = s.take_block();
        assert_eq!(b.events().len(), 1);
        assert!(!b.events()[0].start && b.events()[0].at == 488 && b.events()[0].fade == 0);
        assert!(!s.sounding());
    }

    #[test]
    fn a_hit_while_playing_starts_again_and_the_old_sound_fades() {
        let mut s = sampler();
        s.load(0, Some(sample(100_000, 0.5)));
        s.apply(SamplerCmd::Play(0));
        s.render(512, None);
        s.apply(SamplerCmd::Play(0));
        s.render(512, None);
        // The new sound (0.5 a frame) plus the old fading out (96 frames).
        let total = sum(&s, 512);
        assert!(total > 256.0 && total < 256.0 + 48.0 + 1.0, "{total}");
        assert!(s.state().slots[0].progress > 0.0);
    }

    #[test]
    fn a_loop_waits_for_the_decks_next_beat_and_keeps_the_decks_tempo() {
        let mut s = sampler();
        // A 4-beat loop at 120 bpm: 96 000 frames.
        s.load(3, Some(sample(96_000, 0.5)));
        s.apply(SamplerCmd::Mode { slot: 3, mode: SampleMode::Loop, beats: 4.0 });
        s.apply(SamplerCmd::Play(3));
        // The deck at 126 bpm, 0.01 beat before a beat: 0.01 beat = 228.57 frames.
        s.render(512, Some(Clock { bpm: 126.0, beat: 7.99 }));
        let b = s.take_block();
        let e = b.events()[0];
        assert!(e.start && e.synced && e.at == 229, "{e:?}");
        let st = s.state().slots[3];
        assert!(st.playing && !st.armed);
        // It plays at 126/120 of its own speed.
        let r = s.slots[3].rate;
        assert!((r - 1.05).abs() < 0.03, "{r}");
        // Without a deck playing a loop starts at once at its own tempo.
        s.apply(SamplerCmd::Play(3));
        s.render(512, None);
        assert_eq!(s.take_block().events().iter().find(|e| e.start).map(|e| (e.at, e.synced)), Some((0, false)));
        assert_eq!(s.slots[3].rate, 1.0);
    }

    #[test]
    fn stop_fades_and_reports_and_a_replaced_sample_comes_back_after_its_tail() {
        let mut s = sampler();
        s.load(1, Some(sample(100_000, 0.5)));
        s.apply(SamplerCmd::Play(1));
        s.render(512, None);
        s.take_block();
        s.apply(SamplerCmd::Stop(1));
        let b = s.take_block();
        assert!(b.events().len() == 1 && !b.events()[0].start && b.events()[0].fade == 96);
        s.render(512, None);
        assert!(sum(&s, 512) > 0.0 && sum(&s, 512) < 48.0 + 1.0);
        s.render(512, None);
        assert!(!s.sounding());
        // Replaced while playing: kept for its tail.
        s.apply(SamplerCmd::Play(1));
        s.render(512, None);
        assert!(s.load(1, Some(sample(10, 0.1))).is_none());
        assert!(s.take_block().events().iter().any(|e| !e.start && e.fade == 96), "the recording hears it stop");
        assert!(s.take_retired().is_none(), "its tail still plays");
        s.render(512, None);
        assert!(s.take_retired().is_some());
        assert_eq!(s.drain().count(), 1);
    }

    #[test]
    fn volume_and_gain_scale_and_an_empty_slot_ignores_hits() {
        let mut s = sampler();
        s.apply(SamplerCmd::Play(5));
        s.render(512, None);
        assert!(!s.sounding() && s.take_block().events().is_empty());
        s.load(5, Some(sample(10_000, 1.0)));
        s.apply(SamplerCmd::Gain { slot: 5, db: -6.0206 });
        s.apply(SamplerCmd::Volume(VOLUME_DB.0));
        s.apply(SamplerCmd::Play(5));
        s.render(512, None);
        assert_eq!(sum(&s, 512), 0.0, "volume at the bottom: silence");
        s.apply(SamplerCmd::Volume(0.0));
        s.render(512, None);
        s.render(512, None);
        let v = s.output()[0][300];
        assert!((v - 0.5).abs() < 0.01, "{v}");
    }
}
