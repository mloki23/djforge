//! `decks.build_arrangement`: builds a live-mix recording (`decks.record`) into a new session,
//! "Live mix YYYY-MM-DD HHMM", in place of the open one (which is never touched: a session with
//! unsaved changes is replaced only with `replace`, which the app asks for first).
//!
//! - **Tracks:** Deck A and Deck B, which play the set, and "Live mix (recorded)", the master WAV,
//!   muted: a reference that lines up with the decks (unmute it to hear the night itself).
//! - **Clips:** each stretch a deck played without a jump (between a play, a jump and a stop)
//!   is a clip of its track's file. A track with a beat grid is beat-locked: its warp map is the
//!   playhead's path as played, one entry a session beat, so the clip plays exactly what the deck
//!   did (sync trims and nudges included) and follows the tempo map if it is edited later. A loop
//!   is one clip per pass. Without a grid a clip plays its file as it is, from where it played.
//! - **Tempo map:** the master deck's tempo (the deck sync follows; else the one playing), one
//!   change at most a beat where it moved more than 0.02 bpm (a ramp becomes steps a beat
//!   apart). Everything starts a bar plus the master's beat phase in, so the bars fall on the
//!   master track's bars.
//! - **Automation:** each deck track's DJ Channel insert (slot b: trim, the isolator EQ, the
//!   filter, the fader's gain and the crossfader's times the master volume), from the log's mixer
//!   moves, thinned.
//! - **Beat FX:** each channel the Beat FX were on gets a Beat FX insert (`beat_fx`, the decks'
//!   own effects): a deck track in slot c, after its DJ Channel, with the crossfader's gain
//!   moved from the DJ Channel to the Beat FX's `xfade` so the effect sits between the fader and
//!   the crossfader as on the mixer; the master track in slot a, before its Maximizer. Its lanes:
//!   `on` (on while the FX were on that channel), `effect`, `beats` (steps) and `depth`; on a
//!   deck, `bpm` (the deck's own tempo while it was neither synced nor the master, else 0: the
//!   arrangement's), `phase` (its beat, a ramp at that tempo) and `fader` (Noise's level). It times
//!   itself by the arrangement's tempo map and bars (the master deck's), and its tails ring on
//!   after `on` goes off as they did live.
//! - **Sampler:** a track for each pad played ("Pad 3 – Air horn"), a clip for each hit: a
//!   one-shot its sample as it is; a loop one clip a pass, beat-locked when it followed a deck
//!   (so it keeps the tempo map), else its file as it is. Each clip has its slot's gain; the
//!   sampler's volume times the master's is the track's volume automation.
//! - **Transitions:** each stretch both decks were heard is a transition (`Session.dj.transitions`)
//!   from the deck that played first: its entry bar, the hit bar where the incoming deck's low EQ
//!   came up past the outgoing one's (else halfway), and its end; marked edited, so a recipe
//!   never writes over what was played.
//!
//! The recorded master lines up with the decks by the master path's latency the log gives first
//! (its limiters' lookahead, plus the master track's inserts'); a latency that changes during the
//! set (an insert added on the master) is not followed.
//!
//! The decks played by varispeed (or key lock); beat-locked clips play through the stretcher at
//! their pitch, so a deck far off its own tempo sounds a little different (its pitch held).

use super::deck_record::{finish_files, log_head};
use super::*;
use crate::cmd;
use serde_json::json;
use soundcraft_model::{AutoParam, ChannelFormat, Insert, NudgeSource, TrackId, TrackKind, Transition, TransitionStyle, WarpMap};
use soundcraft_time::{SampleRate, TICKS_PER_QUARTER, TempoMap};
use std::collections::HashMap;
use std::path::{Path, PathBuf};

const CMD: &str = "decks.build_arrangement";
/// The insert slot (b) of the DJ Channel on each deck track: slot a stays free for a recipe's EQ.
pub const DJ_SLOT: u8 = 1;
/// The insert slot (c) of a deck track's Beat FX, after its DJ Channel.
pub const FX_SLOT: u8 = 2;
/// The insert slot (a) of the master's Beat FX, before its Maximizer.
pub const MASTER_FX_SLOT: u8 = 0;
const FX_PLUGIN: &str = "beat_fx";
const DJ_PLUGIN: &str = "dj_channel";
const MAXIMIZER: &str = "maximizer";
/// A tempo change smaller than this (bpm) is not one.
const TEMPO_STEP: f64 = 0.02;
/// Heard: a channel's gain above this (−30 dB).
const HEARD: f64 = 0.032;

pub fn specs() -> Vec<CommandSpec> {
    vec![cmd!(
        noundo "decks.build_arrangement",
        "Build Arrangement from Live Mix",
        [],
        None,
        "{log?: path of a .djlive.jsonl (default: the last recording), replace?: bool (the open session has unsaved changes: replace it anyway; the app asks to save first)} — builds the live mix into a new session, \"Live mix YYYY-MM-DD HHMM\", in place of the open one: Deck A and Deck B tracks whose clips are what each deck played (beat-locked to the played path where the track has a grid; one clip per loop pass), a tempo map from the master deck, DJ Channel automation (trim, EQ, filter, fader, crossfader) on each deck, a Beat FX insert with its on/effect/beats/depth automation on each channel the Beat FX were on (a deck after its DJ Channel, the crossfader after it; the master before its limiter), a track for each sampler pad played with a clip for each hit (a loop one a pass, beat-locked when it followed a deck) and the sampler and master volumes as its volume automation, a transition for each handover, and the recorded master as a muted reference track that lines up with them. A recording cut short by a crash is finished first (as decks.recover_recording). Refuses a session with unsaved changes unless `replace`. Returns {name, tracks, clips, tempo, lanes, fx: {tracks}, sampler: {tracks: [{pad, track}], clips, hits} | null, transitions, lead_seconds, warnings}",
        always,
        build
    )]
}

/// The mixer moves of a deck at a time.
#[derive(Debug, Clone, Copy, Default)]
struct Mix {
    t: i64,
    trim: f64,
    eq: [f64; 3],
    filter: f64,
    fader: f64,
    xfade: f64,
}

/// An `fx` line: the Beat FX as from `t`.
#[derive(Debug, Clone, Copy)]
struct FxLine {
    t: i64,
    effect: usize,
    beats: f64,
    /// 0 Deck A, 1 Deck B, 2 the master.
    channel: usize,
    depth: f64,
    on: bool,
}

/// A deck line: (t, bpm, master, synced).
type DeckLine = (i64, f64, bool, bool);

/// A stretch a deck played without a jump: its load and its path (t, source position).
#[derive(Debug, Clone)]
struct Segment {
    load: u64,
    knots: Vec<(i64, f64)>,
    rate: f64,
    /// Frames it fades out over at its end (a pause), 0 for a cut.
    fade: i64,
}

impl Segment {
    fn t0(&self) -> i64 {
        self.knots.first().map_or(0, |k| k.0)
    }

    fn t1(&self) -> i64 {
        self.knots.last().map_or(0, |k| k.0)
    }

    /// The source position at `t` (linear between knots, at its rate past them).
    fn pos(&self, t: f64) -> f64 {
        let (Some(first), Some(last)) = (self.knots.first(), self.knots.last()) else { return 0.0 };
        if t <= first.0 as f64 {
            return first.1 + (t - first.0 as f64) * self.rate;
        }
        if t >= last.0 as f64 {
            return last.1 + (t - last.0 as f64) * self.rate;
        }
        let i = self.knots.partition_point(|k| (k.0 as f64) <= t).max(1);
        let (Some(a), Some(b)) = (self.knots.get(i - 1), self.knots.get(i)) else { return last.1 };
        if b.0 == a.0 {
            return b.1;
        }
        a.1 + (b.1 - a.1) * (t - a.0 as f64) / (b.0 - a.0) as f64
    }
}

/// A track a deck held.
#[derive(Debug, Clone, Default)]
struct TrackLine {
    path: String,
    title: String,
    beats: Vec<f64>,
}

/// A sample a sampler slot held.
#[derive(Debug, Clone, Default)]
struct SampleLine {
    path: String,
    title: String,
    frames: i64,
}

/// A sampler slot's sound: from its `hit` to its stop (or the next hit, or the end).
#[derive(Debug, Clone)]
struct Hit {
    t: i64,
    end: i64,
    slot: u64,
    load: u64,
    pos: f64,
    looped: bool,
    beats: f64,
    gain_db: f64,
    synced: bool,
    /// Frames it fades out over at its end (0: a cut, or it ended).
    fade: i64,
}

/// A live-mix log read.
#[derive(Debug, Default)]
struct Log {
    rate: u32,
    channels: usize,
    xfade: i64,
    latency: i64,
    end: i64,
    wav: PathBuf,
    started: String,
    tracks: HashMap<u64, TrackLine>,
    segments: [Vec<Segment>; 2],
    mix: [Vec<Mix>; 2],
    decks: [Vec<DeckLine>; 2],
    fx: Vec<FxLine>,
    samples: HashMap<u64, SampleLine>,
    hits: Vec<Hit>,
    /// The sampler's gain (its volume times the master's) as from each time.
    sampler_gain: Vec<(i64, f64)>,
}

fn deck_of(v: &Value) -> Option<usize> {
    match v.get("deck")?.as_str()? {
        "a" => Some(0),
        "b" => Some(1),
        _ => None,
    }
}

fn f(v: &Value, k: &str) -> Option<f64> {
    v.get(k).and_then(Value::as_f64).filter(|x| x.is_finite())
}

fn t_of(v: &Value) -> Option<i64> {
    v.get("t").and_then(Value::as_u64).and_then(|t| i64::try_from(t).ok())
}

/// Reads a live-mix log (lines that don't read, a crash's last one, are skipped).
fn parse(text: &str, log_path: &Path) -> std::result::Result<Log, String> {
    let (rate, channels, wav, _) = log_head(text).ok_or("not a live-mix log (no header)")?;
    let wav = super::deck_record::wav_beside(CMD, log_path, &wav).map_err(|e| e.to_string())?;
    let mut log = Log { rate, channels, wav, ..Log::default() };
    let mut open: [Option<Segment>; 2] = [None, None];
    let mut sounding: HashMap<u64, Hit> = HashMap::new();
    let mut last_t = 0i64;
    for line in text.lines() {
        let Ok(v) = serde_json::from_str::<Value>(line) else { continue };
        let ty = v.get("type").and_then(Value::as_str).unwrap_or("");
        if let Some(t) = t_of(&v) {
            last_t = last_t.max(t);
        }
        match ty {
            "header" => {
                log.xfade = v.get("xfade").and_then(Value::as_i64).unwrap_or(0).max(0);
                log.started = v.get("started").and_then(Value::as_str).unwrap_or("").to_string();
            }
            "track" => {
                let Some(load) = v.get("load").and_then(Value::as_u64) else { continue };
                let beats = v.get("beats").and_then(Value::as_array).map(|b| b.iter().filter_map(Value::as_f64).collect()).unwrap_or_default();
                let s = |k: &str| v.get(k).and_then(Value::as_str).unwrap_or("").to_string();
                log.tracks.insert(load, TrackLine { path: s("path"), title: s("title"), beats });
            }
            "latency" => {
                if log.latency == 0 {
                    log.latency = v.get("frames").and_then(Value::as_i64).unwrap_or(0).max(0);
                }
            }
            "end" => log.end = t_of(&v).unwrap_or(last_t),
            "sample" => {
                let Some(load) = v.get("load").and_then(Value::as_u64) else { continue };
                let s = |k: &str| v.get(k).and_then(Value::as_str).unwrap_or("").to_string();
                let frames = v.get("frames").and_then(Value::as_i64).unwrap_or(0).max(0);
                log.samples.insert(load, SampleLine { path: s("path"), title: s("title"), frames });
            }
            "hit" | "hit_stop" => {
                let (Some(t), Some(slot)) = (t_of(&v), v.get("slot").and_then(Value::as_u64)) else { continue };
                // A hit while the slot sounds cuts what it played (faded, as the sampler does).
                if let Some(mut h) = sounding.remove(&slot) {
                    h.end = t;
                    h.fade = if ty == "hit" { log.xfade } else { v.get("fade").and_then(Value::as_i64).unwrap_or(0).max(0) };
                    log.hits.push(h);
                }
                if ty == "hit" {
                    let hit = Hit {
                        t,
                        end: t,
                        slot,
                        load: v.get("load").and_then(Value::as_u64).unwrap_or(0),
                        pos: f(&v, "pos").unwrap_or(0.0).max(0.0),
                        looped: v.get("mode").and_then(Value::as_str) == Some("loop"),
                        beats: f(&v, "beats").unwrap_or(4.0).max(0.25),
                        gain_db: f(&v, "gain").unwrap_or(0.0),
                        synced: v.get("synced").and_then(Value::as_bool).unwrap_or(false),
                        fade: 0,
                    };
                    sounding.insert(slot, hit);
                }
            }
            "sampler" => {
                if let Some(t) = t_of(&v) {
                    log.sampler_gain.push((t, f(&v, "gain").unwrap_or(1.0).max(0.0)));
                }
            }
            "fx" => {
                if let Some(t) = t_of(&v) {
                    let effect = v.get("effect").and_then(Value::as_str).and_then(soundcraft_mix::FxKind::parse).unwrap_or_default();
                    let channel = v.get("channel").and_then(Value::as_str).and_then(soundcraft_mix::FxChannel::parse).unwrap_or_default();
                    log.fx.push(FxLine {
                        t,
                        effect: effect.index(),
                        beats: f(&v, "beats").unwrap_or(1.0),
                        channel: channel.index(),
                        depth: f(&v, "depth").unwrap_or(0.5).clamp(0.0, 1.0),
                        on: v.get("on").and_then(Value::as_bool).unwrap_or(false),
                    });
                }
            }
            _ => {}
        }
        let (Some(d), Some(t)) = (deck_of(&v), t_of(&v)) else { continue };
        let (Some(seg), Some(done)) = (open.get_mut(d), log.segments.get_mut(d)) else { continue };
        let half = log.xfade / 2;
        match ty {
            "play" => {
                if let Some(s) = seg.take() {
                    done.push(s);
                }
                let (load, pos, rate) =
                    (v.get("load").and_then(Value::as_u64).unwrap_or(0), f(&v, "pos").unwrap_or(0.0), f(&v, "rate").unwrap_or(1.0));
                *seg = Some(Segment { load, knots: vec![(t, pos)], rate, fade: 0 });
            }
            "pos" => {
                if let Some(s) = seg.as_mut() {
                    s.knots.push((t, f(&v, "pos").unwrap_or(0.0)));
                    s.rate = f(&v, "rate").unwrap_or(s.rate);
                }
            }
            "jump" => {
                if let Some(mut s) = seg.take() {
                    // Cut halfway through the crossfade.
                    let rate = f(&v, "rate").unwrap_or(s.rate);
                    let (from, to) = (f(&v, "from").unwrap_or(0.0), f(&v, "to").unwrap_or(0.0));
                    let cut = t + half;
                    s.knots.push((cut, from + rate * half as f64));
                    let load = s.load;
                    done.push(s);
                    *seg = Some(Segment { load, knots: vec![(cut, to + rate * half as f64)], rate, fade: 0 });
                }
            }
            "stop" => {
                if let Some(mut s) = seg.take() {
                    let fade = v.get("fade").and_then(Value::as_i64).unwrap_or(0).max(0);
                    let pos = f(&v, "pos").unwrap_or_else(|| s.pos(t as f64));
                    s.knots.push((t, pos));
                    if fade > 0 {
                        s.knots.push((t + fade, pos + s.rate * fade as f64));
                    }
                    s.fade = fade;
                    done.push(s);
                }
            }
            "mix" => {
                let eq = v
                    .get("eq")
                    .and_then(Value::as_array)
                    .map(|a| a.iter().map(|x| x.as_f64().unwrap_or(0.0)).collect::<Vec<_>>())
                    .unwrap_or_default();
                if let Some(m) = log.mix.get_mut(d) {
                    m.push(Mix {
                        t,
                        trim: f(&v, "trim").unwrap_or(0.0),
                        eq: [0, 1, 2].map(|i| eq.get(i).copied().unwrap_or(0.0)),
                        filter: f(&v, "filter").unwrap_or(0.0),
                        fader: f(&v, "fader").unwrap_or(1.0),
                        xfade: f(&v, "xfade").unwrap_or(1.0),
                    });
                }
            }
            "deck" => {
                if let Some(l) = log.decks.get_mut(d) {
                    let flag = |k: &str| v.get(k).and_then(Value::as_bool).unwrap_or(false);
                    l.push((t, f(&v, "bpm").unwrap_or(0.0), flag("master"), flag("synced")));
                }
            }
            _ => {}
        }
    }
    if log.end == 0 {
        log.end = last_t;
    }
    let end = log.end;
    let mut left: Vec<Hit> = sounding.into_values().collect();
    left.sort_by_key(|h| h.t);
    for mut h in left {
        h.end = end;
        log.hits.push(h);
    }
    // A one-shot ends with its sample.
    for h in log.hits.iter_mut().filter(|h| !h.looped) {
        if let Some(x) = log.samples.get(&h.load) {
            let rest = (x.frames as f64 - h.pos).max(0.0) as i64;
            if h.t + rest < h.end {
                (h.end, h.fade) = (h.t + rest, 0);
            }
        }
    }
    log.hits.retain(|h| h.end > h.t);
    log.hits.sort_by_key(|h| (h.t, h.slot));
    for (seg, done) in open.iter_mut().zip(log.segments.iter_mut()) {
        if let Some(mut s) = seg.take() {
            if s.t1() < end {
                let p = s.pos(end as f64);
                s.knots.push((end, p));
            }
            done.push(s);
        }
    }
    for done in log.segments.iter_mut() {
        done.retain(|s| s.t1() > s.t0());
    }
    Ok(log)
}

/// The deck line in force at `t`.
fn at_line(lines: &[DeckLine], t: i64) -> Option<DeckLine> {
    at(lines, t, |l| l.0)
}

/// The last of `lines` at or before `t`.
fn at<T: Copy>(lines: &[T], t: i64, time: impl Fn(&T) -> i64) -> Option<T> {
    let i = lines.partition_point(|l| time(l) <= t);
    i.checked_sub(1).and_then(|i| lines.get(i)).copied()
}

/// Whether deck `d` plays at `t`, and since when.
fn playing_since(log: &Log, d: usize, t: i64) -> Option<i64> {
    log.segments.get(d)?.iter().find(|s| s.t0() <= t && t < s.t1()).map(Segment::t0)
}

/// The tempo the arrangement follows at `t`: the master deck's (sync's), else the one playing
/// longest.
fn master_bpm(log: &Log, t: i64) -> Option<f64> {
    let line = |d: usize| log.decks.get(d).and_then(|l| at(l, t, |x| x.0));
    let playing: Vec<usize> = (0..2).filter(|d| playing_since(log, *d, t).is_some()).collect();
    let master = playing.iter().copied().find(|d| line(*d).is_some_and(|l| l.2));
    let d = master.or_else(|| playing.iter().copied().min_by_key(|d| playing_since(log, *d, t).unwrap_or(i64::MAX)))?;
    line(d).map(|l| l.1).filter(|b| (20.0..=400.0).contains(b))
}

/// Fractional beat of `pos` (source samples) on `beats` (the first a downbeat).
fn beat_of(beats: &[f64], pos: f64) -> Option<f64> {
    WarpMap::new(beats.to_vec(), 0.0).map(|w| w.beat_at_source(pos))
}

/// Stretches both decks were heard, with dips shorter than a beat inside a crossfade joined and
/// those shorter than two beats dropped (a blip is no transition). `beat` gives the frames of a
/// beat at a time.
fn join_spans(spans: Vec<(i64, i64)>, beat: impl Fn(i64) -> f64) -> Vec<(i64, i64)> {
    let mut joined: Vec<(i64, i64)> = Vec::new();
    for (a, z) in spans {
        match joined.last_mut() {
            Some(last) if ((a - last.1) as f64) < beat(last.1) => last.1 = z,
            _ => joined.push((a, z)),
        }
    }
    joined.retain(|(a, z)| (z - a) as f64 >= 2.0 * beat(*a));
    joined
}

/// The bass swap of a transition from deck `out` into deck `inc` over `[a, z)`: the first of
/// either deck's mixer moves, in time order, where the incoming low EQ has come up past the
/// outgoing one (when it started below); else halfway.
fn swap_time(log: &Log, out: usize, inc: usize, a: i64, z: i64) -> i64 {
    let low = |d: usize, t: i64| log.mix.get(d).and_then(|m| at(m, t, |x| x.t)).map_or(0.0, |m| m.eq[0]);
    if low(inc, a) > low(out, a) {
        return (a + z) / 2;
    }
    let mut times: Vec<i64> = log.mix.iter().flatten().map(|m| m.t).filter(|t| (a..z).contains(t)).collect();
    times.sort_unstable();
    times.into_iter().find(|t| low(inc, *t) > low(out, *t)).unwrap_or((a + z) / 2)
}

/// The channel's gain at `t` (fader × crossfader), from its last move.
fn gain(log: &Log, d: usize, t: i64) -> f64 {
    log.mix.get(d).and_then(|m| at(m, t, |x| x.t)).map_or(1.0, |m| m.fader * m.xfade)
}

fn build(e: &mut Engine, p: &Value) -> Result<Value> {
    let log_path = match str_param(p, "log") {
        Some(l) => l.to_string(),
        None => e.live_rec.last.as_ref().map(|l| l.log.clone()).ok_or_else(|| bad(CMD, "no live-mix recording yet: give its `log`"))?,
    };
    if e.live_rec.status.log.as_deref() == Some(log_path.as_str()) {
        return Err(bad(CMD, "that recording is still going: stop it first (decks.record)"));
    }
    let replace = super::decks::bool_param(CMD, p, "replace", Some(false))?;
    let path = Path::new(&log_path);
    let text = crate::io::read_text(path)?;
    if log_head(&text).is_some_and(|h| !h.3) {
        // Cut short by a crash: its files are finished first, and it is no longer unfinished.
        finish_files(CMD, path)?;
        super::deck_record::unlist(e, &log_path);
    }
    let text = crate::io::read_text(path)?;
    let log = parse(&text, path).map_err(|m| bad(CMD, format!("{log_path}: {m}")))?;
    let mut missing: Vec<String> = Vec::new();
    for seg in log.segments.iter().flatten() {
        let Some(t) = log.tracks.get(&seg.load) else {
            return Err(bad(CMD, format!("{log_path}: a deck played load {} the log doesn't name", seg.load)));
        };
        if !crate::io::file_found(&t.path) && !missing.contains(&t.path) {
            missing.push(t.path.clone());
        }
    }
    if !missing.is_empty() {
        return Err(bad(CMD, format!("the tracks played aren't where they were: {}", missing.join(", "))));
    }
    if e.is_dirty() && !replace {
        return Err(EngineError::WouldReplace {
            cmd: CMD.into(),
            msg: "the open session has unsaved changes: save it first, or build with replace: true to replace it".into(),
        });
    }
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .map_or("Live mix", |n| n.trim_end_matches(&format!(".{}", super::deck_record::LOG_EXT)))
        .to_string();
    let sr = SampleRate::new(log.rate).map_err(|err| bad(CMD, err.to_string()))?;
    let mut ne = Engine::new(soundcraft_model::Session::new(name.clone(), sr));
    let report = arrange(&mut ne, &log, &name)?;
    let mut s = ne.session().clone();
    s.name = name;
    e.replace_session(s);
    e.path = None;
    // Never saved: closing it asks to save it.
    e.mark_unsaved();
    Ok(report)
}

/// Builds `log` into `e`'s (new, empty) session.
fn arrange(e: &mut Engine, log: &Log, name: &str) -> Result<Value> {
    let sr = e.session().sample_rate;
    let rate = sr.as_f64();
    let tpq = TICKS_PER_QUARTER as f64;
    let mut warnings: Vec<String> = Vec::new();
    // The tempo at the first play, and the lead: a bar, plus the master's beat phase, so the
    // master's bars fall on the session's.
    let first = (0..2).filter_map(|d| log.segments.get(d)?.first().map(|s| (s.t0(), d, s.clone()))).min_by_key(|x| x.0);
    let b0 = first.as_ref().and_then(|(t, _, _)| master_bpm(log, *t)).unwrap_or(120.0);
    let spb0 = 60.0 * rate / b0;
    let mut lead = 4.0 * spb0;
    if let Some((t0, _, seg)) = &first
        && let Some(beat) = log.tracks.get(&seg.load).and_then(|t| beat_of(&t.beats, seg.pos(*t0 as f64)))
    {
        lead += (beat.rem_euclid(4.0) * spb0 - *t0 as f64).rem_euclid(4.0 * spb0);
    }
    let lead = lead.round() as i64;
    // The tempo map, a beat at a time.
    let mut tempo = TempoMap::default();
    let reset: Vec<i64> = tempo.tempos().iter().map(|t| t.tick).filter(|&t| t != 0).collect();
    for t in reset {
        tempo.remove_tempo(t);
    }
    tempo.set_tempo(0, b0).map_err(|err| bad(CMD, err.to_string()))?;
    let (mut cur, mut at_sample, mut k) = (b0, 0.0f64, 0i64);
    let end = (log.end + lead) as f64;
    while at_sample < end && k < 2_000_000 {
        at_sample += 60.0 * rate / cur;
        k += 1;
        if let Some(b) = master_bpm(log, at_sample.round() as i64 - lead)
            && (b - cur).abs() > TEMPO_STEP
        {
            tempo.set_tempo(k * TICKS_PER_QUARTER, b).map_err(|err| bad(CMD, err.to_string()))?;
            cur = b;
        }
    }
    let changes = tempo.tempos().len();
    e.session_mut().tempo = tempo;

    // Tracks.
    let s = e.session_mut();
    let decks =
        [s.add_track(TrackKind::Audio, ChannelFormat::Stereo, Some("Deck A")), s.add_track(TrackKind::Audio, ChannelFormat::Stereo, Some("Deck B"))];
    let reference = s.add_track(TrackKind::Audio, ChannelFormat::Stereo, Some("Live mix (recorded)"));
    if let Some(t) = s.track_mut(reference) {
        t.mixer.mute = true;
    }
    let master = match s.master().map(|m| m.id) {
        Some(m) => m,
        None => s.add_track(TrackKind::Master, ChannelFormat::Stereo, None),
    };
    // The Beat FX: an insert on each channel they were on (the master's before its Maximizer).
    let fx_used: [bool; 3] = [0, 1, 2].map(|c| log.fx.iter().any(|l| l.on && l.channel == c));
    let fx_info = super::clap::plugin_info(FX_PLUGIN).ok_or_else(|| bad(CMD, "the Beat FX plugin is missing"))?;
    let fx_insert = || {
        let mut ins = Insert::new(fx_info.id);
        for pi in fx_info.params {
            ins.params.insert(pi.id.to_string(), pi.default);
        }
        ins
    };
    let fx_slots: [(TrackId, u8); 3] = [(decks[0], FX_SLOT), (decks[1], FX_SLOT), (master, MASTER_FX_SLOT)];
    for ((track, slot), used) in fx_slots.iter().zip(fx_used) {
        if let (true, Some(t)) = (used, s.track_mut(*track))
            && let Some(x) = t.mixer.inserts.get_mut(usize::from(*slot))
        {
            *x = Some(fx_insert());
        }
    }
    if let Some(max) = super::clap::plugin_info(MAXIMIZER) {
        let mut ins = Insert::new(max.id);
        for pi in max.params {
            ins.params.insert(pi.id.to_string(), pi.default);
        }
        ins.params.insert("ceiling".to_string(), -1.0);
        ins.params.insert("threshold".to_string(), 0.0);
        ins.params.insert("true_peak".to_string(), 1.0);
        if let Some(slot) = s.track_mut(master).and_then(|m| m.mixer.inserts.iter_mut().find(|i| i.is_none())) {
            *slot = Some(ins);
        }
    }
    let dj = super::clap::plugin_info(DJ_PLUGIN).ok_or_else(|| bad(CMD, "the DJ Channel plugin is missing"))?;
    for d in decks {
        let mut ins = Insert::new(dj.id);
        for pi in dj.params {
            ins.params.insert(pi.id.to_string(), pi.default);
        }
        if let Some(slot) = s.track_mut(d).and_then(|t| t.mixer.inserts.get_mut(usize::from(DJ_SLOT))) {
            *slot = Some(ins);
        }
    }

    // Sources, one per file.
    let mut sources: HashMap<String, soundcraft_model::SourceId> = HashMap::new();
    for seg in log.segments.iter().flatten() {
        let Some(t) = log.tracks.get(&seg.load) else { continue };
        if sources.contains_key(&t.path) {
            continue;
        }
        let bytes = crate::io::read_file(&t.path)?;
        let file = Path::new(&t.path).file_name().and_then(|n| n.to_str()).unwrap_or("Audio").to_string();
        let (src, _, _) = crate::io::import_source_bytes(e, &file, &bytes, Some(&t.path))?;
        sources.insert(t.path.clone(), src);
    }

    // Clips.
    let mut clips: [Vec<(i64, i64, soundcraft_model::ClipId)>; 2] = [Vec::new(), Vec::new()];
    let mut plain = 0usize;
    for (d, segs) in log.segments.iter().enumerate() {
        let Some(&track) = decks.get(d) else { continue };
        for seg in segs {
            let (Some(t), Some(out)) = (log.tracks.get(&seg.load), clips.get_mut(d)) else { continue };
            let Some(&src) = sources.get(&t.path) else { continue };
            let (t0, t1) = (seg.t0(), seg.t1());
            let (start, len) = (t0 + lead, t1 - t0);
            let s = e.session_mut();
            let id = s.new_clip_id();
            let title = if t.title.is_empty() {
                Path::new(&t.path).file_stem().and_then(|n| n.to_str()).unwrap_or("Audio").to_string()
            } else {
                t.title.clone()
            };
            let warp = if t.beats.len() >= 2 {
                let (tm, sr) = (&s.tempo, s.sample_rate);
                let beat = |x: i64| tm.samples_to_ticks_f(x, sr) / tpq;
                let (b0, b1) = (beat(start), beat(start + len));
                let i0 = b0.floor() as i64 - 1;
                let i1 = b1.ceil() as i64 + 1;
                let beats: Vec<f64> = (i0..=i1).map(|i| seg.pos((tm.tick_to_samples(i * TICKS_PER_QUARTER, sr) - lead) as f64)).collect();
                WarpMap::new(beats, b0 - i0 as f64)
            } else {
                None
            };
            let offset = if warp.is_some() { 0 } else { seg.pos(t0 as f64).round().max(0.0) as i64 };
            if warp.is_none() {
                plain += 1;
            }
            let mut c = soundcraft_model::Clip::audio(id, title, src, offset, start, len);
            c.warp = warp;
            if seg.fade > 0 {
                c.fade_out = soundcraft_model::Fade { len: seg.fade.min(len), shape: soundcraft_model::FadeShape::EqualPower, curvature: 0.0 };
            }
            crate::edit::place_clip(s, track, c);
            out.push((t0, t1, id));
        }
    }
    if plain > 0 {
        warnings.push(format!("{plain} clip(s) of tracks without a beat grid play their files as they are (not beat-locked)"));
    }

    // The recorded master, muted: it lines up with the decks (its first `latency` frames are
    // the limiters' lookahead).
    let mut reference_clip = None;
    // Read in pieces straight into its channels (never the file whole as well), within the
    // import limit and only with the memory to hold it; else it is left out with a warning.
    match crate::io::read_live_wav(&log.wav, log.channels, log.rate, crate::io::MAX_IMPORT_SAMPLES) {
        Ok(Some(buf)) => {
            let frames = i64::try_from(buf.frames()).unwrap_or(i64::MAX);
            let s = e.session_mut();
            let src = crate::io::add_live_source(s, &log.wav, buf);
            let skip = (log.latency - lead).max(0);
            let at = (lead - log.latency).max(0);
            if frames > skip {
                let id = s.new_clip_id();
                crate::edit::place_clip(s, reference, soundcraft_model::Clip::audio(id, "Live mix (recorded)", src, skip, at, frames - skip));
                reference_clip = Some(id);
            }
        }
        Ok(None) => warnings.push(
            "the recorded master is too long to load into the session (or there is not the memory for it): its track is left empty; the WAV is kept"
                .to_string(),
        ),
        Err(err) => warnings.push(format!("the recorded master was not added: {err}")),
    }

    // Automation of each deck's DJ Channel.
    let params: [(&str, f32, fn(&Mix) -> f64); 7] = [
        ("trim", 0.05, |m| m.trim),
        ("eq_low", 0.1, |m| m.eq[0]),
        ("eq_mid", 0.1, |m| m.eq[1]),
        ("eq_high", 0.1, |m| m.eq[2]),
        ("filter", 0.005, |m| m.filter),
        ("fader", 0.002, |m| m.fader),
        ("xfade", 0.002, |m| m.xfade),
    ];
    let mut lanes = Vec::new();
    for (d, moves) in log.mix.iter().enumerate() {
        let Some(&track) = decks.get(d) else { continue };
        let s = e.session_mut();
        let Some(t) = s.track_mut(track) else { continue };
        for (param, tol, value) in params {
            // With a Beat FX on the deck, the crossfader comes after it (its `xfade`).
            let slot = if param == "xfade" && fx_used.get(d).copied().unwrap_or(false) { FX_SLOT } else { DJ_SLOT };
            let lane = t.lane_mut(&AutoParam::Plugin { slot, param: param.to_string() });
            for m in moves {
                let v = value(m);
                let v = match param {
                    "trim" => v.clamp(-24.0, 12.0),
                    "eq_low" | "eq_mid" | "eq_high" => v.clamp(-80.0, 6.0),
                    "filter" => v.clamp(-1.0, 1.0),
                    _ => v.clamp(0.0, 1.0),
                };
                lane.set_point(m.t + lead, v as f32);
            }
            lane.thin(tol);
            // A lane that never moves needs one point at most.
            if lane.points.windows(2).all(|w| w.first().map(|a| a.value) == w.get(1).map(|b| b.value)) {
                lane.points.truncate(1);
            }
            lanes.push(json!({"deck": if d == 0 { "a" } else { "b" }, "param": param, "points": lane.points.len()}));
        }
    }
    let mut fx_tracks = Vec::new();
    for (c, ((track, slot), used)) in fx_slots.iter().zip(fx_used).enumerate() {
        if !used {
            continue;
        }
        let Some(t) = e.session_mut().track_mut(*track) else { continue };
        let name = t.name.clone();
        fx_tracks.push(name.clone());
        type Of = fn(&FxLine, usize) -> f32;
        let discrete: [(&str, f32, Of); 3] = [
            ("on", 0.0, |l, c| if l.on && l.channel == c { 1.0 } else { 0.0 }),
            ("effect", 0.0, |l, _| l.effect as f32),
            ("beats", 4.0, |l, _| soundcraft_dsp::plugins::beat_fx::beats_choice(l.beats) as f32),
        ];
        for (param, default, of) in discrete {
            // Steps: the old value up to the frame before each change.
            let lane = t.lane_mut(&AutoParam::Plugin { slot: *slot, param: param.to_string() });
            lane.set_point(0, default);
            let mut prev = default;
            for l in &log.fx {
                let v = of(l, c);
                if v != prev {
                    lane.set_point(l.t + lead - 1, prev);
                    lane.set_point(l.t + lead, v);
                    prev = v;
                }
            }
            lanes.push(json!({"fx": name, "param": param, "points": lane.points.len()}));
        }
        let lane = t.lane_mut(&AutoParam::Plugin { slot: *slot, param: "depth".to_string() });
        lane.set_point(0, soundcraft_dsp::beat_fx::DEFAULT_DEPTH);
        let mut prev: (i64, f64) = (0, f64::from(soundcraft_dsp::beat_fx::DEFAULT_DEPTH));
        for l in &log.fx {
            // A move after a steady spell starts where it began.
            if l.t + lead - prev.0 > 1_024 {
                lane.set_point(l.t + lead - 1, prev.1 as f32);
            }
            lane.set_point(l.t + lead, l.depth as f32);
            prev = (l.t + lead, l.depth);
        }
        lane.thin(0.002);
        lanes.push(json!({"fx": name, "param": "depth", "points": lane.points.len()}));
        // A deck's FX: the deck's own tempo while it was neither synced nor the master (0: the
        // arrangement's, which follows the master), its beat re-anchored as the FX change and
        // its tempo moves, and its fader for Noise.
        let (Some(dl), Some(moves)) = (log.decks.get(c), log.mix.get(c)) else { continue };
        let own = |l: &DeckLine| {
            if l.2 || l.3 || !(soundcraft_dsp::beat_fx::MIN_BPM..=soundcraft_dsp::beat_fx::MAX_BPM).contains(&l.1) { 0.0 } else { l.1 as f32 }
        };
        let lane = t.lane_mut(&AutoParam::Plugin { slot: *slot, param: "bpm".to_string() });
        lane.set_point(0, 0.0);
        let mut prev = 0.0f32;
        for l in dl {
            let v = own(l);
            if (v - prev).abs() > 0.01 {
                lane.set_point(l.0 + lead - 1, prev);
                lane.set_point(l.0 + lead, v);
                prev = v;
            }
        }
        lanes.push(json!({"fx": name, "param": "bpm", "points": lane.points.len()}));
        let beat_at = |at: i64| {
            let seg = log.segments.get(c)?.iter().find(|s| s.t0() <= at && at < s.t1())?;
            let beats = &log.tracks.get(&seg.load)?.beats;
            beat_of(beats, seg.pos(at as f64))
        };
        let own_at = |at: i64| at_line(dl, at).is_some_and(|l| own(&l) > 0.0);
        let mut anchors: Vec<i64> = log.fx.iter().map(|l| l.t).chain(dl.iter().map(|l| l.0)).filter(|x| own_at(*x)).collect();
        anchors.sort_unstable();
        anchors.dedup();
        // The deck's beat as a ramp at its own tempo from each anchor (wrapping at the span), so
        // whichever block reads it gets the beat there.
        let lane = t.lane_mut(&AutoParam::Plugin { slot: *slot, param: "phase".to_string() });
        lane.set_point(0, 0.0);
        let span = f64::from(soundcraft_dsp::plugins::beat_fx::PHASE_SPAN);
        for (i, &a) in anchors.iter().enumerate() {
            let z = anchors.get(i + 1).copied().unwrap_or(log.end).max(a + 1);
            let (Some(b0), Some(bpm)) = (beat_at(a), at_line(dl, a).map(|l| own(&l))) else { continue };
            if bpm <= 0.0 {
                continue;
            }
            let fpb = 60.0 * rate / f64::from(bpm);
            let beat = |x: i64| b0 + (x - a) as f64 / fpb;
            lane.set_point(a + lead, b0.rem_euclid(span) as f32);
            let mut k = (b0 / span).floor() + 1.0;
            let mut n = 0;
            loop {
                let tw = a + ((k * span - b0) * fpb).ceil() as i64;
                if tw >= z || n > 100_000 {
                    break;
                }
                lane.set_point(tw + lead - 1, beat(tw - 1).rem_euclid(span) as f32);
                lane.set_point(tw + lead, beat(tw).rem_euclid(span) as f32);
                k += 1.0;
                n += 1;
            }
            lane.set_point(z + lead - 1, beat(z - 1).rem_euclid(span) as f32);
        }
        lanes.push(json!({"fx": name, "param": "phase", "points": lane.points.len()}));
        let lane = t.lane_mut(&AutoParam::Plugin { slot: *slot, param: "fader".to_string() });
        for m in moves {
            lane.set_point(m.t + lead, m.fader.clamp(0.0, 1.0) as f32);
        }
        lane.thin(0.002);
    }

    // Transitions: each stretch both decks were heard.
    let heard = |d: usize, t: i64| playing_since(log, d, t).is_some() && gain(log, d, t) > HEARD;
    let step = (rate * 0.05) as i64;
    let mut spans: Vec<(i64, i64)> = Vec::new();
    let mut open: Option<i64> = None;
    let mut t = 0;
    while t <= log.end {
        let both = heard(0, t) && heard(1, t);
        match (both, open) {
            (true, None) => open = Some(t),
            (false, Some(a)) => {
                spans.push((a, t));
                open = None;
            }
            _ => {}
        }
        t += step.max(1);
    }
    if let Some(a) = open {
        spans.push((a, log.end));
    }
    let beat_at = |t: i64| 60.0 * rate / master_bpm(log, t).unwrap_or(120.0);
    let spans = join_spans(spans, beat_at);
    let mut transitions = Vec::new();
    for (a, z) in spans {
        let (Some(sa), Some(sb)) = (playing_since(log, 0, a), playing_since(log, 1, a)) else { continue };
        let (out, inc) = if sa <= sb { (0usize, 1usize) } else { (1, 0) };
        let swap = swap_time(log, out, inc, a, z);
        let s = e.session();
        let bar = |t: i64| s.tempo.bar_beat_at(t + lead, s.sample_rate).bar;
        let (entry, hit0, gone0) = (bar(a), bar(swap), bar(z));
        let hit = hit0.max(entry + 1);
        let gone = gone0.max(hit + 1);
        let clip_at = |d: usize, t: i64| clips.get(d).and_then(|c| c.iter().find(|x| x.0 <= t && t < x.1)).map(|x| x.2);
        let (Some(out_clip), Some(in_clip)) = (clip_at(out, a), clip_at(inc, swap.max(a))) else { continue };
        let (Some(&out_track), Some(&in_track)) = (decks.get(out), decks.get(inc)) else { continue };
        let tr = Transition {
            id: s.dj.next_id(),
            out_clip,
            in_clip,
            out_track,
            in_track,
            entry_bar: entry.clamp(1, soundcraft_model::MAX_TRANSITION_BAR),
            style: TransitionStyle::Blend,
            build_bars: (hit - entry).clamp(soundcraft_model::MIN_TRANSITION_BARS, soundcraft_model::MAX_TRANSITION_BARS),
            out_bars: (gone - hit).clamp(soundcraft_model::MIN_TRANSITION_BARS, soundcraft_model::MAX_TRANSITION_BARS),
            nudge_beats: 0.0,
            nudge_source: NudgeSource::None,
            suggestion: None,
            edited: true,
            stale: false,
            applied: None,
        };
        transitions.push(json!({"id": tr.id, "from": if out == 0 { "a" } else { "b" }, "entry_bar": tr.entry_bar, "hit_bar": tr.hit_bar(), "gone_bar": tr.gone_bar(),
            "entry_seconds": (a + lead) as f64 / rate, "swap_seconds": (swap + lead) as f64 / rate}));
        e.session_mut().dj.transitions.push(tr);
    }
    let sampler = sampler_track(e, log, lead, &mut warnings)?;
    let clip_counts: Vec<usize> = clips.iter().map(Vec::len).collect();
    Ok(json!({
        "name": name,
        "tracks": {"deck_a": decks.first(), "deck_b": decks.get(1), "reference": reference, "master": master},
        "clips": {"a": clip_counts.first(), "b": clip_counts.get(1), "reference": reference_clip},
        "tempo": {"start_bpm": b0, "changes": changes},
        "lanes": lanes,
        "fx": {"tracks": fx_tracks},
        "sampler": sampler,
        "transitions": transitions,
        "lead_seconds": lead as f64 / rate,
        "lead": lead,
        "latency": log.latency,
        "seconds": log.end as f64 / rate,
        "started": log.started,
        "warnings": warnings,
    }))
}

/// The sampler's hits as clips on a "Sampler" track: a one-shot (or a loop that followed no
/// deck) plays its file as it is, one clip a pass; a loop that followed a deck is beat-locked,
/// one clip a pass, so it keeps the tempo map. Each clip has its slot's gain; the sampler and
/// master volumes are the track's volume automation. No hits: no track (`null`).
fn sampler_track(e: &mut Engine, log: &Log, lead: i64, warnings: &mut Vec<String>) -> Result<Value> {
    if log.hits.is_empty() {
        return Ok(Value::Null);
    }
    let tpq = TICKS_PER_QUARTER as f64;
    let mut sources: HashMap<String, soundcraft_model::SourceId> = HashMap::new();
    let mut missing = 0usize;
    for h in &log.hits {
        let Some(x) = log.samples.get(&h.load) else { continue };
        if sources.contains_key(&x.path) {
            continue;
        }
        match crate::io::read_file(&x.path) {
            Ok(bytes) => {
                let file = Path::new(&x.path).file_name().and_then(|n| n.to_str()).unwrap_or("Sample").to_string();
                let (src, _, _) = crate::io::import_source_bytes(e, &file, &bytes, Some(&x.path))?;
                sources.insert(x.path.clone(), src);
            }
            Err(_) => missing += 1,
        }
    }
    if missing > 0 {
        warnings.push(format!("{missing} sample file(s) the sampler played could not be read: their hits are left out"));
    }
    // A track a pad (hits on one track would cut each other), in pad order.
    let mut pads: Vec<u64> = log.hits.iter().map(|h| h.slot).collect();
    pads.sort_unstable();
    pads.dedup();
    let mut tracks: HashMap<u64, TrackId> = HashMap::new();
    for pad in &pads {
        let title = log.hits.iter().find(|h| h.slot == *pad).and_then(|h| log.samples.get(&h.load)).map_or("Sample", |x| x.title.as_str());
        let name = format!("Pad {pad} – {title}");
        tracks.insert(*pad, e.session_mut().add_track(TrackKind::Audio, ChannelFormat::Stereo, Some(&name)));
    }
    let mut n = 0usize;
    for h in &log.hits {
        let Some(&track) = tracks.get(&h.slot) else { continue };
        let Some(x) = log.samples.get(&h.load) else { continue };
        let Some(&src) = sources.get(&x.path) else { continue };
        let frames = x.frames.max(1);
        let title = if x.title.is_empty() { "Sample".to_string() } else { x.title.clone() };
        let (start, end) = (h.t + lead, h.end + lead);
        // Each pass: (clip start, length, source offset, warp).
        let mut passes: Vec<(i64, i64, i64, Option<WarpMap>)> = Vec::new();
        if h.looped && h.synced {
            let s = e.session();
            let (tm, sr) = (&s.tempo, s.sample_rate);
            let beat = |x: i64| tm.samples_to_ticks_f(x, sr) / tpq;
            let at = |b: f64| tm.tick_to_samples((b * tpq).round() as i64, sr);
            let spb = frames as f64 / h.beats;
            // The session beat the loop's start falls on.
            let b0 = beat(start) - h.pos / spb;
            let mut k = 0.0f64;
            while passes.len() < 100_000 {
                let (pa, pb) = (b0 + k * h.beats, b0 + (k + 1.0) * h.beats);
                let (ca, cb) = (at(pa).max(start), at(pb).min(end));
                if ca >= end {
                    break;
                }
                if cb > ca {
                    let (ba, bb) = (beat(ca), beat(cb));
                    let (i0, i1) = (ba.floor() as i64 - 1, bb.ceil() as i64 + 1);
                    let beats: Vec<f64> = (i0..=i1).map(|i| (i as f64 - pa) * spb).collect();
                    passes.push((ca, cb - ca, 0, WarpMap::new(beats, ba - i0 as f64)));
                }
                k += 1.0;
            }
        } else if h.looped {
            let (mut a, mut off) = (start, (h.pos.round() as i64).rem_euclid(frames));
            while a < end && passes.len() < 100_000 {
                let len = (frames - off).min(end - a);
                passes.push((a, len, off, None));
                a += len;
                off = 0;
            }
        } else {
            passes.push((start, end - start, h.pos.round() as i64, None));
        }
        let last = passes.len().saturating_sub(1);
        for (i, (at, len, off, warp)) in passes.into_iter().enumerate() {
            if len <= 0 {
                continue;
            }
            let s = e.session_mut();
            let id = s.new_clip_id();
            let mut c = soundcraft_model::Clip::audio(id, title.clone(), src, off, at, len);
            c.warp = warp;
            c.gain_db = h.gain_db as f32;
            if i == last && h.fade > 0 {
                c.fade_out = soundcraft_model::Fade { len: h.fade.min(len), shape: soundcraft_model::FadeShape::EqualPower, curvature: 0.0 };
            }
            crate::edit::place_clip(s, track, c);
            n += 1;
        }
    }
    // Each pad's volume: the sampler's times the master's, in dB.
    for track in tracks.values() {
        if let Some(t) = e.session_mut().track_mut(*track) {
            let lane = t.lane_mut(&AutoParam::Volume);
            for (at, g) in &log.sampler_gain {
                let db = if *g > 1e-4 { 20.0 * g.log10() } else { -80.0 };
                lane.set_point(at + lead, db.clamp(-80.0, 6.0) as f32);
            }
            lane.thin(0.05);
            if lane.points.windows(2).all(|w| w.first().map(|a| a.value) == w.get(1).map(|b| b.value)) {
                lane.points.truncate(1);
            }
        }
    }
    let tracks: Vec<Value> = pads.iter().filter_map(|p| tracks.get(p).map(|t| json!({"pad": p, "track": t}))).collect();
    Ok(json!({"tracks": tracks, "clips": n, "hits": log.hits.len()}))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_segment_reads_between_its_knots_and_runs_on_at_its_rate() {
        let s = Segment { load: 1, knots: vec![(0, 100.0), (100, 200.0), (200, 400.0)], rate: 2.0, fade: 0 };
        assert_eq!((s.pos(50.0), s.pos(150.0), s.pos(300.0), s.pos(-10.0)), (150.0, 300.0, 600.0, 80.0));
    }

    #[test]
    fn jumps_cut_halfway_through_their_crossfade_and_a_crash_cut_log_still_reads() {
        let text = "{\"type\":\"header\",\"version\":1,\"rate\":48000,\"channels\":2,\"xfade\":96,\"wav\":\"m.wav\",\"started\":\"x\"}\n\
{\"type\":\"play\",\"t\":0,\"deck\":\"a\",\"load\":1,\"pos\":0,\"rate\":1}\n\
{\"type\":\"jump\",\"t\":1000,\"deck\":\"a\",\"from\":1000,\"to\":5000,\"rate\":1}\n\
{\"type\":\"stop\",\"t\":3000,\"deck\":\"a\",\"pos\":7000,\"fade\":96}\n\
{\"type\":\"play\",\"t\":4000,\"deck\":\"b\",\"load\":2,\"pos\":10,\"rate\":1}\n\
{\"type\":\"pos\",\"t\":5000,\"deck\":\"b\",\"po";
        let log = parse(text, Path::new("x/m.djlive.jsonl")).unwrap();
        let a = &log.segments[0];
        assert_eq!(a.len(), 2);
        assert_eq!(a[0].knots, vec![(0, 0.0), (1048, 1048.0)]);
        assert_eq!(a[1].knots, vec![(1048, 5048.0), (3000, 7000.0), (3096, 7096.0)]);
        assert_eq!(a[1].fade, 96);
        // B's cut line is skipped: it was still open at the last time seen, so it played nothing.
        assert!(log.segments[1].is_empty());
        assert_eq!(log.wav, Path::new("x").join("m.wav"));
    }

    const HEAD: &str = "{\"type\":\"header\",\"version\":1,\"rate\":48000,\"channels\":2,\"xfade\":96,\"wav\":\"m.wav\",\"started\":\"x\"}\n";

    fn mix(t: i64, deck: &str, low: f64, fader: f64) -> String {
        format!("{{\"type\":\"mix\",\"t\":{t},\"deck\":\"{deck}\",\"trim\":0,\"eq\":[{low},0,0],\"filter\":0,\"fader\":{fader},\"xfade\":1}}\n")
    }

    #[test]
    fn the_bass_swap_is_the_first_crossing_in_time_whichever_deck_moved() {
        // A (out) has its low at -20 from the start; B comes in killed and its low comes up to 0
        // at 3 s, in another block than A's fader pull at 5 s: the swap is at 3 s, not at A's
        // later line (which comes first when the decks' lines are read deck by deck).
        let text = [
            HEAD.to_string(),
            mix(0, "a", -20.0, 1.0),
            mix(0, "b", -80.0, 0.0),
            mix(96_000, "a", -20.0, 1.0),
            mix(144_000, "b", 0.0, 1.0),
            mix(240_000, "a", -20.0, 0.2),
        ]
        .concat();
        let log = parse(&text, Path::new("m.djlive.jsonl")).unwrap();
        assert_eq!(swap_time(&log, 0, 1, 48_000, 300_000), 144_000);
        // Already over at the start: no swap seen, halfway.
        assert_eq!(swap_time(&log, 1, 0, 200_000, 300_000), 250_000);
    }

    #[test]
    fn brief_dips_in_a_crossfade_are_joined_and_blips_dropped() {
        let beat = |_: i64| 24_000.0;
        let spans = vec![(0, 100_000), (110_000, 200_000), (400_000, 420_000), (500_000, 600_000)];
        assert_eq!(join_spans(spans, beat), vec![(0, 200_000), (500_000, 600_000)]);
    }

    #[test]
    fn a_log_naming_a_wav_anywhere_but_beside_it_is_refused() {
        for name in ["../m.wav", "..\\m.wav", "C:\\m.wav", "/m.wav", "..", "", "x/m.wav"] {
            let text = HEAD.replace("\"m.wav\"", &serde_json::to_string(name).unwrap());
            assert!(parse(&text, Path::new("d/m.djlive.jsonl")).is_err(), "{name}");
        }
        assert!(parse(HEAD, Path::new("d/m.djlive.jsonl")).is_ok());
    }
}
