//! The live-mix log: what the decks did while the master was recorded, as JSON lines, so the
//! performance can be built into an arrangement afterwards (or after a crash).
//!
//! The audio thread hands one [`DecksBlock`] per rendered block on, untouched; a writer thread
//! turns the stream into lines with a [`LogEncoder`] (decimating it) and appends them to the
//! log next to the master WAV. Times (`t`) are frames since the recording started: frame `t` of
//! the decks' render, which the WAV holds `latency` frames later (the master path's limiters).
//!
//! Lines (one JSON object each, `type` first):
//! - `header` {version, rate, channels, xfade (a jump's crossfade, frames), wav, started}: the first.
//! - `track` {load, deck, path, title, artist, bpm, key, fp, frames, beats (source samples of
//!   each beat, the first a downbeat)}: a track a deck held, by its load. Written when the host
//!   learns of the load, so it can come after the lines that name its load.
//! - `play` {t, deck, load, pos, rate}: the deck started playing (hard, on the sample) at `pos`.
//! - `pos` {t, deck, pos, rate}: where the playhead was, written when it strays more than
//!   [`POS_TOLERANCE`] samples from where the last line put it (sync trims, nudges, the pitch
//!   fader) and at least every [`POS_EVERY_S`]; positions between lines are linear.
//! - `jump` {t, deck, from, to, rate, inferred?}: a discontinuity while playing, its crossfade
//!   starting at `t` (sample-accurate: the deck reports where in the block it fired). `inferred`:
//!   seen only from where the deck ended up (a key-locked loop's wrap, at the loop's end).
//! - `stop` {t, deck, pos, fade}: the deck stopped at `pos`, fading out over `fade` frames from `t`
//!   (0: the track ended).
//! - `mix` {t, deck, trim, eq: [low, mid, high], filter, fader, xfade}: the channel (dB, the
//!   filter −1..1, the fader's gain with its curve, the crossfader's gain for the deck's side
//!   times the master volume's), written on change at most every [`MIX_EVERY_S`] (a change after
//!   a steady spell also writes the old values where the change began, so a step stays a step).
//! - `deck` {t, deck, bpm, synced, master, key_lock, loop: [in, out] | null}: on change (the bpm
//!   when it moves more than [`BPM_TOLERANCE`]).
//! - `latency` {t, frames}: how far the WAV lags `t` (on change).
//! - `fx` {t, effect, beats, channel: a|b|master, depth, on}: the Beat FX, as from `t` (they
//!   change at a block's start): written when the effect, beats, channel or ON change, and
//!   for a depth move at most every [`MIX_EVERY_S`] (the last move of a turn too). The first is
//!   written once they differ from the decks' defaults (Echo, 1 beat, Deck A, depth ½, off).
//! - `sample` {load, slot, path, title, frames}: a sample a sampler slot (1–16) held, by its
//!   load (written when the host learns of it, as `track`).
//! - `hit` {t, slot, load, pos, mode: oneshot|loop, beats, gain, synced}: a slot started at `t`
//!   from source sample `pos` (gain: the slot's, dB; synced: a loop following a deck's tempo).
//! - `hit_stop` {t, slot, load, fade}: it stopped, fading out over `fade` frames (0: it ended).
//! - `sampler` {t, gain}: the sampler volume's gain times the master volume's, as from `t`
//!   (written at the first block, then on change at most every [`MIX_EVERY_S`]).
//! - `gap` {t, frames}: blocks lost (the writer fell behind); decks playing then restart after it.
//! - `end` {t, lost_audio, lost_blocks}: the recording stopped cleanly (a log without it was cut
//!   short by a crash: everything before its last whole line holds).

use crate::decks::{DECKS, DeckBlock, DeckId, DecksBlock, FxChannel, FxState};
use crate::sampler::SampleMode;
use soundcraft_dsp::beat_fx::FxKind;
use std::fmt::Write as _;

/// The log format's version.
pub const LOG_VERSION: u32 = 1;
/// Samples a playhead may stray from the last `pos` line before another is written.
pub const POS_TOLERANCE: f64 = 0.25;
/// A `pos` line at least this often while playing (seconds).
pub const POS_EVERY_S: f64 = 0.5;
/// `mix` lines at most this often per deck (seconds).
pub const MIX_EVERY_S: f64 = 0.01;
/// The bpm a `deck` line is written for when it moves this much.
pub const BPM_TOLERANCE: f64 = 0.005;
/// A playhead that ends a block further than this (samples, plus 2 % of the block) from where
/// it should be jumped without a reported jump.
const UNSEEN_JUMP: f64 = 64.0;

/// A track a deck held while recording (see the `track` line).
#[derive(Debug, Clone, PartialEq)]
pub struct LiveTrack {
    pub load: u64,
    pub deck: DeckId,
    pub path: String,
    pub title: String,
    pub artist: String,
    pub bpm: Option<f64>,
    pub key: Option<String>,
    /// Its audio fingerprint (as its hot cues are kept under), when known.
    pub fp: Option<u64>,
    pub frames: u64,
    /// Source samples of its beats, the first a downbeat (empty without a grid).
    pub beats: Vec<f64>,
}

/// A sample a sampler slot held while recording (see the `sample` line).
#[derive(Debug, Clone, PartialEq)]
pub struct LiveSample {
    pub load: u64,
    /// The slot, 0-based (written 1-based).
    pub slot: usize,
    pub path: String,
    pub title: String,
    pub frames: u64,
}

/// The `header` line's facts.
#[derive(Debug, Clone, PartialEq)]
pub struct LogHeader {
    pub rate: u32,
    pub channels: u16,
    /// A jump's crossfade, frames.
    pub xfade: u32,
    /// The WAV's file name.
    pub wav: String,
    /// When it started, local time (`YYYY-MM-DD HH:MM:SS`).
    pub started: String,
}

/// A number for JSON: `null` unless finite (shortest form that reads back exactly).
fn num(x: f64) -> String {
    if x.is_finite() { format!("{x}") } else { "null".into() }
}

fn num32(x: f32) -> String {
    if x.is_finite() { format!("{x}") } else { "null".into() }
}

/// `s` as a JSON string.
pub fn quote(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

fn opt(x: Option<f64>) -> String {
    x.map_or_else(|| "null".into(), num)
}

/// The channel's values a `mix` line holds.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
struct Mix {
    trim: f32,
    eq: [f32; 3],
    filter: f32,
    fader: f32,
    xfade: f32,
}

impl Mix {
    fn of(b: &DeckBlock, master: f32) -> Mix {
        Mix { trim: b.trim_db, eq: b.eq_db, filter: b.filter, fader: b.fader_gain, xfade: b.xfade_gain * master }
    }

    fn differs(&self, o: &Mix) -> bool {
        let far = |a: f32, b: f32, tol: f32| (a - b).abs() > tol || (a.is_finite() != b.is_finite());
        far(self.trim, o.trim, 1e-3)
            || self.eq.iter().zip(o.eq.iter()).any(|(a, b)| far(*a, *b, 1e-3))
            || far(self.filter, o.filter, 1e-4)
            || far(self.fader, o.fader, 1e-5)
            || far(self.xfade, o.xfade, 1e-5)
    }
}

/// What the deck line reports, to write it on change.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
struct DeckFlags {
    synced: bool,
    master: bool,
    key_lock: bool,
    lp: Option<(f64, f64)>,
}

/// The Beat FX settings an `fx` line holds.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Fx {
    effect: FxKind,
    beats: f64,
    channel: FxChannel,
    depth: f32,
    on: bool,
}

impl Fx {
    fn of(f: &FxState) -> Fx {
        Fx { effect: f.effect, beats: f.beats, channel: f.channel, depth: f.depth, on: f.on }
    }

    /// Whether the effect, beats, channel or ON differ (not the depth).
    fn switched(&self, o: &Fx) -> bool {
        self.effect != o.effect || (self.beats - o.beats).abs() > 1e-9 || self.channel != o.channel || self.on != o.on
    }

    fn line(&self, t: u64, out: &mut String) {
        let _ = writeln!(
            out,
            "{{\"type\":\"fx\",\"t\":{t},\"effect\":\"{}\",\"beats\":{},\"channel\":\"{}\",\"depth\":{},\"on\":{}}}",
            self.effect.id(),
            num(self.beats),
            self.channel.id(),
            num32(self.depth),
            self.on
        );
    }
}

/// One deck's trace in the encoder.
#[derive(Debug, Clone, Copy, Default)]
struct Trace {
    playing: bool,
    load: u64,
    /// The last knot: (t, pos, rate).
    knot: (u64, f64, f64),
    mix: Option<Mix>,
    /// When the last `mix` line was written, and whether a change waits for its turn.
    mix_t: u64,
    mix_dirty: bool,
    flags: Option<DeckFlags>,
    bpm: Option<f64>,
}

impl Trace {
    fn predicted(&self, t: u64) -> f64 {
        let (t0, p0, r) = self.knot;
        p0 + r * t.saturating_sub(t0) as f64
    }
}

/// Turns the decks' blocks into log lines (see the module docs). Runs on the writer thread.
#[derive(Debug, Clone)]
pub struct LogEncoder {
    rate: f64,
    xfade: u32,
    t: u64,
    decks: [Trace; DECKS],
    latency: Option<u32>,
    lost_jumps: u64,
    /// The Beat FX as the last `fx` line put them (the defaults before one), when it was written,
    /// and whether a depth move waits for its turn.
    fx: Fx,
    fx_t: u64,
    fx_dirty: bool,
    /// The sampler's gain as the last `sampler` line put it, when, and whether a move waits.
    sampler: Option<f32>,
    sampler_t: u64,
    sampler_dirty: bool,
}

impl LogEncoder {
    /// An encoder for a recording at `rate` whose jumps crossfade over `xfade` frames.
    pub fn new(rate: u32, xfade: u32) -> LogEncoder {
        LogEncoder {
            rate: f64::from(rate.max(1)),
            xfade,
            t: 0,
            decks: [Trace::default(); DECKS],
            latency: None,
            lost_jumps: 0,
            fx: Fx::of(&FxState::default()),
            fx_t: 0,
            fx_dirty: false,
            sampler: None,
            sampler_t: 0,
            sampler_dirty: false,
        }
    }

    /// The `sample` line.
    pub fn sample(x: &LiveSample) -> String {
        format!(
            "{{\"type\":\"sample\",\"load\":{},\"slot\":{},\"path\":{},\"title\":{},\"frames\":{}}}\n",
            x.load,
            x.slot + 1,
            quote(&x.path),
            quote(&x.title),
            x.frames
        )
    }

    /// Frames encoded so far.
    pub fn frames(&self) -> u64 {
        self.t
    }

    /// Jumps the decks could not report (more than [`crate::decks::BLOCK_JUMPS`] in a block).
    pub fn lost_jumps(&self) -> u64 {
        self.lost_jumps
    }

    /// The `header` line.
    pub fn header(h: &LogHeader) -> String {
        format!(
            "{{\"type\":\"header\",\"version\":{LOG_VERSION},\"rate\":{},\"channels\":{},\"xfade\":{},\"wav\":{},\"started\":{}}}\n",
            h.rate,
            h.channels,
            h.xfade,
            quote(&h.wav),
            quote(&h.started)
        )
    }

    /// The `track` line.
    pub fn track(t: &LiveTrack) -> String {
        let mut beats = String::with_capacity(t.beats.len() * 10 + 2);
        beats.push('[');
        for (i, b) in t.beats.iter().enumerate() {
            if i > 0 {
                beats.push(',');
            }
            beats.push_str(&num(*b));
        }
        beats.push(']');
        format!(
            "{{\"type\":\"track\",\"load\":{},\"deck\":\"{}\",\"path\":{},\"title\":{},\"artist\":{},\"bpm\":{},\"key\":{},\"fp\":{},\"frames\":{},\"beats\":{beats}}}\n",
            t.load,
            t.deck.id(),
            quote(&t.path),
            quote(&t.title),
            quote(&t.artist),
            opt(t.bpm),
            t.key.as_deref().map_or_else(|| "null".into(), quote),
            t.fp.map_or_else(|| "null".into(), |f| format!("\"{f:016x}\"")),
            t.frames
        )
    }

    /// The `end` line, at the frames encoded.
    pub fn end(&self, lost_audio: u64, lost_blocks: u64) -> String {
        format!("{{\"type\":\"end\",\"t\":{},\"lost_audio\":{lost_audio},\"lost_blocks\":{lost_blocks}}}\n", self.t)
    }

    /// `frames` of blocks lost: the decks playing stop where they should have been and start
    /// again with the next block.
    pub fn gap(&mut self, frames: u64, out: &mut String) {
        let t = self.t;
        let _ = writeln!(out, "{{\"type\":\"gap\",\"t\":{t},\"frames\":{frames}}}");
        for (k, d) in self.decks.iter_mut().enumerate() {
            if d.playing {
                let id = deck_name(k);
                let _ = writeln!(out, "{{\"type\":\"stop\",\"t\":{t},\"deck\":\"{id}\",\"pos\":{},\"fade\":0}}", num(d.predicted(t)));
                d.playing = false;
            }
        }
        self.t = self.t.saturating_add(frames);
    }

    /// `frames` the decks didn't render (no decks, or the arrangement played to its end): time
    /// passes, nothing changes.
    pub fn idle(&mut self, frames: u64) {
        self.t = self.t.saturating_add(frames);
    }

    /// Appends the lines block `b` makes (and moves the clock on by its frames).
    pub fn block(&mut self, b: &DecksBlock, out: &mut String) {
        let (t0, n) = (self.t, u64::from(b.frames));
        let t1 = t0.saturating_add(n);
        if self.latency != Some(b.latency) {
            self.latency = Some(b.latency);
            let _ = writeln!(out, "{{\"type\":\"latency\",\"t\":{t0},\"frames\":{}}}", b.latency);
        }
        let (mix_every, pos_every) = ((MIX_EVERY_S * self.rate) as u64, (POS_EVERY_S * self.rate) as u64);
        for (k, (d, db)) in self.decks.iter_mut().zip(b.decks.iter()).enumerate() {
            let id = deck_name(k);
            self.lost_jumps = self.lost_jumps.saturating_add(u64::from(db.lost_jumps));
            // The playhead.
            if d.playing && (!db.playing || db.load != d.load) {
                let _ = writeln!(out, "{{\"type\":\"stop\",\"t\":{t0},\"deck\":\"{id}\",\"pos\":{},\"fade\":{}}}", num(d.predicted(t0)), self.xfade);
                d.playing = false;
            }
            if db.playing {
                if d.playing {
                    for j in db.jumps() {
                        let at = t0.saturating_add(u64::from(j.at)).min(t1);
                        if (j.to - j.from).abs() < 1.0 {
                            // The other kind of head took over in place (master tempo switched).
                            continue;
                        }
                        let _ = writeln!(
                            out,
                            "{{\"type\":\"jump\",\"t\":{at},\"deck\":\"{id}\",\"from\":{},\"to\":{},\"rate\":{}}}",
                            num(j.from),
                            num(j.to),
                            num(db.rate)
                        );
                        d.knot = (at, j.to, db.rate);
                    }
                } else {
                    let _ = writeln!(
                        out,
                        "{{\"type\":\"play\",\"t\":{t0},\"deck\":\"{id}\",\"load\":{},\"pos\":{},\"rate\":{}}}",
                        db.load,
                        num(db.start),
                        num(db.rate)
                    );
                    d.playing = true;
                    d.load = db.load;
                    d.knot = (t0, db.start, db.rate);
                }
                if db.playing_end {
                    let err = db.end - d.predicted(t1);
                    if err.abs() > UNSEEN_JUMP + 0.02 * n as f64 {
                        // A jump the deck didn't report: a key-locked loop wraps inside its head.
                        let (at, from, to) = match (db.loop_on, db.loop_in, db.loop_out) {
                            (true, Some(a), Some(z)) if z > a && db.rate > 0.0 => {
                                let p = d.predicted(t0).max(db.start);
                                let into = ((z - p) / db.rate).clamp(0.0, n as f64);
                                (t0 + into as u64, z, db.end - db.rate * (n as f64 - into.floor()))
                            }
                            _ => (t1, d.predicted(t1), db.end),
                        };
                        let _ = writeln!(
                            out,
                            "{{\"type\":\"jump\",\"t\":{at},\"deck\":\"{id}\",\"from\":{},\"to\":{},\"rate\":{},\"inferred\":true}}",
                            num(from),
                            num(to),
                            num(db.rate)
                        );
                        d.knot = (at, to, db.rate);
                    }
                    let err = db.end - d.predicted(t1);
                    if err.abs() > POS_TOLERANCE || t1.saturating_sub(d.knot.0) >= pos_every || (db.rate - d.knot.2).abs() > 0.05 {
                        let _ = writeln!(out, "{{\"type\":\"pos\",\"t\":{t1},\"deck\":\"{id}\",\"pos\":{},\"rate\":{}}}", num(db.end), num(db.rate));
                        d.knot = (t1, db.end, db.rate);
                    }
                } else {
                    let _ = writeln!(out, "{{\"type\":\"stop\",\"t\":{t1},\"deck\":\"{id}\",\"pos\":{},\"fade\":0}}", num(db.end));
                    d.playing = false;
                }
            }
            // The deck's state.
            let flags = DeckFlags {
                synced: db.synced,
                master: db.master,
                key_lock: db.key_lock,
                lp: if db.loop_on { db.loop_in.zip(db.loop_out) } else { None },
            };
            let bpm_moved = d.bpm.is_none_or(|x| (x - db.bpm).abs() > BPM_TOLERANCE);
            if d.flags != Some(flags) || bpm_moved {
                let lp = flags.lp.map_or_else(|| "null".into(), |(a, z)| format!("[{},{}]", num(a), num(z)));
                let _ = writeln!(
                    out,
                    "{{\"type\":\"deck\",\"t\":{t0},\"deck\":\"{id}\",\"bpm\":{},\"synced\":{},\"master\":{},\"key_lock\":{},\"loop\":{lp}}}",
                    num(db.bpm),
                    db.synced,
                    db.master,
                    db.key_lock
                );
                d.flags = Some(flags);
                d.bpm = Some(db.bpm);
            }
            // The channel: the strip ramps to the new values over the block, so they hold at its end.
            let m = Mix::of(db, b.master_gain);
            let changed = d.mix.is_none_or(|x| m.differs(&x));
            match d.mix {
                None => {
                    write_mix(out, t0, id, &m);
                    (d.mix, d.mix_t, d.mix_dirty) = (Some(m), t0, false);
                }
                Some(old) if changed || d.mix_dirty => {
                    if t0.saturating_sub(d.mix_t) < mix_every {
                        d.mix_dirty = true;
                    } else {
                        if t0.saturating_sub(d.mix_t) > 2 * n.max(1) && !d.mix_dirty {
                            // A change after a steady spell: it starts here.
                            write_mix(out, t0, id, &old);
                        }
                        write_mix(out, t1, id, &m);
                        (d.mix, d.mix_t, d.mix_dirty) = (Some(m), t1, false);
                    }
                    if changed && d.mix_dirty {
                        d.mix = Some(m);
                    }
                }
                Some(_) => {}
            }
        }
        // The Beat FX: a switch at once, a depth move at most every MIX_EVERY_S.
        let f = Fx::of(&b.fx);
        let switched = f.switched(&self.fx);
        let moved = (f.depth - self.fx.depth).abs() > 1e-4 || !(f.depth.is_finite() == self.fx.depth.is_finite());
        if switched || ((moved || self.fx_dirty) && t0.saturating_sub(self.fx_t) >= mix_every) {
            f.line(t0, out);
            (self.fx, self.fx_t, self.fx_dirty) = (f, t0, false);
        } else if moved {
            self.fx_dirty = true;
        }
        // The sampler: its starts and stops on their samples, its gain as the FX depth.
        for e in b.sampler.events() {
            let t = t0.saturating_add(u64::from(e.at));
            let slot = u32::from(e.slot) + 1;
            if e.start {
                let mode = if e.mode == SampleMode::Loop { "loop" } else { "oneshot" };
                let _ = writeln!(
                    out,
                    "{{\"type\":\"hit\",\"t\":{t},\"slot\":{slot},\"load\":{},\"pos\":{},\"mode\":\"{mode}\",\"beats\":{},\"gain\":{},\"synced\":{}}}",
                    e.load,
                    num(e.pos),
                    num(e.beats),
                    num32(e.gain_db),
                    e.synced
                );
            } else {
                let _ = writeln!(out, "{{\"type\":\"hit_stop\",\"t\":{t},\"slot\":{slot},\"load\":{},\"fade\":{}}}", e.load, e.fade);
            }
        }
        let g = b.sampler.gain * b.master_gain;
        let moved = self.sampler.is_none_or(|o| (o - g).abs() > 1e-4 || o.is_finite() != g.is_finite());
        if self.sampler.is_none() || ((moved || self.sampler_dirty) && t0.saturating_sub(self.sampler_t) >= mix_every) {
            let _ = writeln!(out, "{{\"type\":\"sampler\",\"t\":{t0},\"gain\":{}}}", num32(g));
            (self.sampler, self.sampler_t, self.sampler_dirty) = (Some(g), t0, false);
        } else if moved {
            self.sampler_dirty = true;
        }
        self.t = t1;
    }
}

fn write_mix(out: &mut String, t: u64, id: &str, m: &Mix) {
    let _ = writeln!(
        out,
        "{{\"type\":\"mix\",\"t\":{t},\"deck\":\"{id}\",\"trim\":{},\"eq\":[{},{},{}],\"filter\":{},\"fader\":{},\"xfade\":{}}}",
        num32(m.trim),
        num32(m.eq[0]),
        num32(m.eq[1]),
        num32(m.eq[2]),
        num32(m.filter),
        num32(m.fader),
        num32(m.xfade)
    );
}

fn deck_name(k: usize) -> &'static str {
    if k == 0 { "a" } else { "b" }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use crate::decks::{BeatGrid, DeckCmd, DeckTrack, Decks, HOT_CUES, HotCueAction, LoopAction, PreparedDeck};
    use soundcraft_audio_io::AudioBuffer;
    use soundcraft_model::SourceAudio;
    use std::sync::Arc;

    const SR: f64 = 48_000.0;
    const BLOCK: usize = 512;

    fn track(secs: f64, bpm: f64) -> Arc<DeckTrack> {
        let n = (secs * SR) as usize;
        let ch: Vec<f32> = (0..n).map(|i| ((i as f32) * 0.01).sin() * 0.1).collect();
        Arc::new(DeckTrack {
            source: Arc::new(SourceAudio::new(AudioBuffer { sample_rate: SR as u32, channels: vec![ch.clone(), ch] })),
            grid: BeatGrid::constant(0.0, 60.0 * SR / bpm, n as f64),
            bpm: Some(bpm),
            key: None,
            cues: [None; HOT_CUES],
            cue_loops: [None; HOT_CUES],
            title: "T".into(),
            artist: String::new(),
            path: String::new(),
            grid_from: Some("given"),
            stems: None,
            sections: Vec::new(),
        })
    }

    /// Lines of type `ty` as JSON-ish maps (parsed by hand: `key: value` pairs of numbers).
    fn lines<'a>(log: &'a str, ty: &str) -> Vec<&'a str> {
        log.lines().filter(|l| l.contains(&format!("\"type\":\"{ty}\""))).collect()
    }

    fn field(line: &str, key: &str) -> f64 {
        let k = format!("\"{key}\":");
        let at = line.find(&k).unwrap() + k.len();
        line[at..].split([',', '}']).next().unwrap().parse().unwrap()
    }

    fn run(d: &mut Decks, enc: &mut LogEncoder, blocks: usize, log: &mut String) {
        let mut main = vec![vec![0.0f32; BLOCK]; 2];
        for _ in 0..blocks {
            d.render(&mut main, BLOCK);
            enc.block(d.block(), log);
        }
    }

    #[test]
    fn beat_fx_changes_are_logged_and_a_depth_turn_is_thinned() {
        use crate::decks::{FxChannel, FxCmd};
        let mut d = Decks::new(SR as f32, BLOCK);
        let mut enc = LogEncoder::new(48_000, 96);
        let mut out = String::new();
        let mut main = vec![vec![0.0f32; BLOCK]; 2];
        let mut step = |d: &mut Decks, enc: &mut LogEncoder, out: &mut String| {
            d.render(&mut main, 128);
            enc.block(d.block(), out);
        };
        step(&mut d, &mut enc, &mut out);
        assert!(!out.contains("\"fx\""), "the defaults: no line");
        d.apply(DeckCmd::Fx(FxCmd::Select(crate::FxKind::Roll)));
        d.apply(DeckCmd::Fx(FxCmd::Beats(0.5)));
        d.apply(DeckCmd::Fx(FxCmd::Channel(FxChannel::Master)));
        d.apply(DeckCmd::Fx(FxCmd::On(true)));
        step(&mut d, &mut enc, &mut out);
        // A knob turned over 40 blocks of 128 frames (107 ms): a line at most every 10 ms, and the last.
        for k in 0..40 {
            d.apply(DeckCmd::Fx(FxCmd::Depth(0.5 + k as f32 * 0.01)));
            step(&mut d, &mut enc, &mut out);
        }
        for _ in 0..5 {
            step(&mut d, &mut enc, &mut out);
        }
        let lines: Vec<&str> = out.lines().filter(|l| l.contains("\"fx\"")).collect();
        assert_eq!(lines[0], "{\"type\":\"fx\",\"t\":128,\"effect\":\"roll\",\"beats\":0.5,\"channel\":\"master\",\"depth\":0.5,\"on\":true}");
        assert!(lines.len() > 5 && lines.len() < 20, "{}", lines.len());
        assert!(lines.last().unwrap().contains("\"depth\":0.89"), "the turn's end: {:?}", lines.last());
    }

    #[test]
    fn plays_stops_and_jumps_are_logged_on_their_samples() {
        let t = track(30.0, 120.0);
        let mut d = Decks::new(SR as f32, BLOCK);
        assert!(d.load(DeckId::A, Box::new(PreparedDeck::new(Arc::clone(&t), SR as f32))).is_none());
        let mut enc = LogEncoder::new(48_000, 96);
        let mut log = String::new();
        run(&mut d, &mut enc, 3, &mut log);
        d.apply(DeckCmd::Play(DeckId::A));
        run(&mut d, &mut enc, 10, &mut log);
        let play = lines(&log, "play");
        assert_eq!(play.len(), 1);
        assert_eq!((field(play[0], "t"), field(play[0], "pos")), (3.0 * BLOCK as f64, 0.0));
        // A one-beat loop (24 000 samples at 120 bpm) from the beat nearest: its seam fires
        // XFADE early, mid-block, where the old position reaches the loop end less the crossfade.
        d.apply(DeckCmd::Loop { deck: DeckId::A, action: LoopAction::Beats(1.0) });
        run(&mut d, &mut enc, 120, &mut log);
        let jumps = lines(&log, "jump");
        assert!(jumps.len() >= 2, "{log}");
        let start = 3 * BLOCK;
        // At rate 1 the first seam's crossfade starts 96 frames before the loop end, the playhead
        // having run from the start; then every 24 000 frames.
        assert_eq!(field(jumps[0], "t"), (start + 24_000 - 96) as f64);
        for (i, j) in jumps.iter().enumerate() {
            let (at, from, to) = (field(j, "t"), field(j, "from"), field(j, "to"));
            assert_eq!(at, field(jumps[0], "t") + 24_000.0 * i as f64, "{j}");
            assert_eq!(from + 96.0, 24_000.0, "{j}");
            assert_eq!(to + 96.0, 0.0, "{j}");
            assert!(!j.contains("inferred"));
        }
        // Positions stay on time between jumps: no stray pos lines at rate 1 (only the periodic ones).
        assert!(lines(&log, "pos").len() <= 6, "{log}");
        d.apply(DeckCmd::Pause(DeckId::A));
        run(&mut d, &mut enc, 2, &mut log);
        let stop = lines(&log, "stop");
        assert_eq!(stop.len(), 1);
        assert_eq!(field(stop[0], "fade"), 96.0);
    }

    #[test]
    fn a_hot_cue_jump_lands_on_the_next_beat_sample_accurately() {
        let t = track(30.0, 120.0);
        let mut d = Decks::new(SR as f32, BLOCK);
        assert!(d.load(DeckId::A, Box::new(PreparedDeck::new(Arc::clone(&t), SR as f32))).is_none());
        let mut enc = LogEncoder::new(48_000, 96);
        let mut log = String::new();
        d.apply(DeckCmd::HotCue { deck: DeckId::A, n: 0, action: HotCueAction::Set, seq: 1 });
        d.apply(DeckCmd::Play(DeckId::A));
        run(&mut d, &mut enc, 30, &mut log);
        d.apply(DeckCmd::HotCue { deck: DeckId::A, n: 0, action: HotCueAction::Jump, seq: 0 });
        run(&mut d, &mut enc, 60, &mut log);
        let jumps = lines(&log, "jump");
        assert_eq!(jumps.len(), 1, "{log}");
        // Quantised: the next beat (24 000) is where the old position would be once the crossfade ends.
        assert_eq!((field(jumps[0], "t"), field(jumps[0], "from"), field(jumps[0], "to") + 96.0), (24_000.0 - 96.0, 24_000.0 - 96.0, 0.0));
    }

    #[test]
    fn mixer_moves_are_coalesced_and_steps_stay_steps() {
        let t = track(30.0, 120.0);
        let mut d = Decks::new(SR as f32, BLOCK);
        assert!(d.load(DeckId::A, Box::new(PreparedDeck::new(Arc::clone(&t), SR as f32))).is_none());
        d.apply(DeckCmd::Play(DeckId::A));
        let mut enc = LogEncoder::new(48_000, 96);
        let mut log = String::new();
        run(&mut d, &mut enc, 20, &mut log);
        assert_eq!(lines(&log, "mix").len(), 2, "one per deck to begin with: {log}");
        // A kill after a steady spell: the old value where it starts, the new one at the block end.
        d.apply(DeckCmd::Eq { deck: DeckId::A, band: crate::EqBand::Low, db: -80.0 });
        run(&mut d, &mut enc, 1, &mut log);
        let mix = lines(&log, "mix");
        assert_eq!(mix.len(), 4, "{log}");
        assert_eq!(field(mix[2], "t"), 20.0 * BLOCK as f64);
        assert!(mix[2].contains("\"eq\":[0,0,0]"), "{}", mix[2]);
        assert_eq!(field(mix[3], "t"), 21.0 * BLOCK as f64);
        assert!(mix[3].contains("\"eq\":[-80,0,0]"), "{}", mix[3]);
        // A fader swept every block: at most one line per 10 ms, the last value written.
        for k in 0..100 {
            d.apply(DeckCmd::Fader { deck: DeckId::A, value: 1.0 - k as f32 / 100.0, curve: None });
            run(&mut d, &mut enc, 1, &mut log);
        }
        run(&mut d, &mut enc, 4, &mut log);
        let mix = lines(&log, "mix");
        let swept = mix.len() - 4;
        // 100 blocks of 512 = 1.07 s: about 107 slots of 10 ms, one line per block at most.
        assert!((40..=101).contains(&swept), "{swept}");
        assert!((field(mix.last().unwrap(), "fader") - 0.01).abs() < 1e-6, "{}", mix.last().unwrap());
    }

    #[test]
    fn a_gap_stops_the_playing_decks_and_the_next_block_restarts_them() {
        let mut enc = LogEncoder::new(48_000, 96);
        let mut b = DecksBlock { frames: 512, ..DecksBlock::default() };
        b.decks[0] = DeckBlock { load: 3, playing: true, playing_end: true, start: 0.0, end: 512.0, rate: 1.0, ..DeckBlock::default() };
        let mut log = String::new();
        enc.block(&b, &mut log);
        enc.gap(1024, &mut log);
        b.decks[0].start = 1536.0;
        b.decks[0].end = 2048.0;
        enc.block(&b, &mut log);
        assert_eq!(lines(&log, "play").len(), 2, "{log}");
        let stop = lines(&log, "stop");
        assert_eq!((field(stop[0], "t"), field(stop[0], "pos")), (512.0, 512.0));
        assert_eq!(field(lines(&log, "play")[1], "t"), 1536.0);
        assert_eq!(enc.frames(), 2048);
    }

    #[test]
    fn a_key_locked_wrap_the_deck_did_not_report_is_inferred_at_the_loop_end() {
        let mut enc = LogEncoder::new(48_000, 96);
        let mut b = DecksBlock { frames: 512, ..DecksBlock::default() };
        let lp = |start: f64, end: f64| DeckBlock {
            load: 1,
            playing: true,
            playing_end: true,
            start,
            end,
            rate: 1.0,
            loop_on: true,
            loop_in: Some(1000.0),
            loop_out: Some(2000.0),
            ..DeckBlock::default()
        };
        let mut log = String::new();
        b.decks[0] = lp(1600.0, 2112.0 - 1000.0);
        enc.block(&b, &mut log);
        // Starts at 1600: playing → played; the second block wraps at 2000 (400 frames in).
        b.decks[0] = lp(1112.0, 1624.0);
        enc.block(&b, &mut log);
        let j = lines(&log, "jump");
        assert!(!j.is_empty(), "{log}");
        assert!(j[0].contains("inferred"));
        assert_eq!((field(j[0], "t"), field(j[0], "from"), field(j[0], "to")), (400.0, 2000.0, 1000.0));
    }

    #[test]
    fn sampler_hits_and_stops_are_logged_on_their_samples_with_the_volume() {
        use crate::sampler::{PreparedSample, Sample, SamplerCmd};
        let mut d = Decks::new(SR as f32, BLOCK);
        let ch = vec![0.2f32; 1000];
        let source = Arc::new(SourceAudio::new(AudioBuffer { sample_rate: SR as u32, channels: vec![ch.clone(), ch] }));
        let x = Box::new(PreparedSample::new(Arc::new(Sample { source, title: "Horn".into(), path: "h.wav".into() })));
        let load = x.load();
        d.load_sample(4, Some(x));
        let mut enc = LogEncoder::new(SR as u32, 96);
        let mut out = String::new();
        run(&mut d, &mut enc, 2, &mut out);
        d.apply(DeckCmd::Sampler(SamplerCmd::Play(4)));
        run(&mut d, &mut enc, 3, &mut out);
        let hits = lines(&out, "hit");
        assert_eq!(hits.len(), 1);
        assert_eq!(
            hits[0],
            format!(
                "{{\"type\":\"hit\",\"t\":1024,\"slot\":5,\"load\":{load},\"pos\":0,\"mode\":\"oneshot\",\"beats\":4,\"gain\":0,\"synced\":false}}"
            )
        );
        // 1000 frames: it ends 488 frames into the second block it played.
        let stops = lines(&out, "hit_stop");
        assert_eq!(stops, [format!("{{\"type\":\"hit_stop\",\"t\":2024,\"slot\":5,\"load\":{load},\"fade\":0}}")]);
        let vols = lines(&out, "sampler");
        assert_eq!(vols.len(), 1, "written once, at the start: {vols:?}");
        let line = LogEncoder::sample(&LiveSample { load, slot: 4, path: "h.wav".into(), title: "Horn".into(), frames: 1000 });
        assert!(line.contains("\"slot\":5") && line.ends_with('\n'));
    }

    #[test]
    fn strings_are_quoted_for_json() {
        assert_eq!(quote("a\"b\\c\n\u{1}é"), "\"a\\\"b\\\\c\\n\\u0001é\"");
        let line = LogEncoder::track(&LiveTrack {
            load: 2,
            deck: DeckId::B,
            path: "C:\\Music\\x.wav".into(),
            title: "X".into(),
            artist: String::new(),
            bpm: Some(128.0),
            key: None,
            fp: Some(255),
            frames: 10,
            beats: vec![0.0, 22_500.0],
        });
        assert_eq!(
            line,
            "{\"type\":\"track\",\"load\":2,\"deck\":\"b\",\"path\":\"C:\\\\Music\\\\x.wav\",\"title\":\"X\",\"artist\":\"\",\"bpm\":128,\"key\":null,\"fp\":\"00000000000000ff\",\"frames\":10,\"beats\":[0,22500]}\n"
        );
    }
}
