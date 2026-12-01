//! The decks' sampler (`sampler.*`): sixteen slots of samples the pads play over the master
//! (see `soundcraft_mix::sampler`). Like the decks it is live state, never part of the session
//! and not undoable; what each slot holds (its file, mode, loop length and gain) and the sampler
//! volume are kept in the app's settings folder ([`Engine::set_sampler_bank`]) and come back
//! when the app starts ([`Engine::restore_sampler`]).
//!
//! `sampler.load` reads and decodes its file on a thread of its own; [`Engine::poll_sampler_loads`]
//! (the host calls it each frame) hands the sample on through `sampler.loads`.

use super::decks::num;
use super::*;
use crate::{DeckRequest, TransportRequest, cmd};
use serde_json::json;
use soundcraft_mix::sampler::{GAIN_DB, LOOP_BEATS, SLOTS, VOLUME_DB};
use soundcraft_mix::{DeckCmd, PreparedSample, Sample, SampleMode, SamplerCmd};
use soundcraft_model::SourceAudio;
use std::path::{Path, PathBuf};
use std::sync::Arc;

const LOAD: &str = "sampler.load";
/// The bank file's format version.
const BANK_VERSION: u32 = 1;
/// A sample longer than this (seconds) is refused: the sampler is for hits and loops.
pub const MAX_SAMPLE_S: f64 = 600.0;

pub fn specs() -> Vec<CommandSpec> {
    vec![
        cmd!(
            noundo "sampler.load",
            "Load Sample to Pad",
            [],
            None,
            "{slot: 1..=16 (Deck A's pads play 1-8, Deck B's 9-16), path, mode?: oneshot|loop, beats?: the loop's length in beats, gain_db?: -24..=12} — reads and decodes the audio file (at most 10 minutes) on a thread of its own and puts it on the sampler slot; a slot that plays fades out first. Without a mode: a loop when the file's name says \"loop\" or its BPM tag makes it whole bars, else a one-shot. Without beats: from its BPM tag, else the whole bars that put it nearest 125 bpm. The slot is kept (with its mode, beats and gain) and comes back when djforge starts. Returns {slot, path, loading: true}; the result ({slot, title, mode, beats, bpm, seconds}) goes to the status line",
            always,
            load
        ),
        cmd!(
            noundo "sampler.play",
            "Sampler Pad",
            [],
            None,
            "{slot: 1..=16} — a pad hit: a one-shot plays from its start (again, if it plays); a loop starts on the playing deck's next beat and follows its tempo and beat (with no deck playing it starts at once at its own tempo). The arrangement stops",
            always,
            play
        ),
        cmd!(noundo "sampler.stop", "Stop Sampler Pad", [], None, "{slot?: 1..=16 (default: every slot)} — stops the slot (a short fade), as Shift + pad", always, stop),
        cmd!(
            noundo "sampler.mode",
            "Sampler Pad Mode",
            [],
            None,
            "{slot: 1..=16, mode?: oneshot|loop, beats?: 0.25..=256} — how the slot plays: a one-shot, or a loop `beats` beats long that keeps a playing deck's tempo and beat; kept",
            always,
            mode
        ),
        cmd!(noundo "sampler.gain", "Sampler Pad Gain", [], None, "{slot: 1..=16, db: -24..=12} — the slot's gain; kept", always, gain),
        cmd!(noundo "sampler.volume", "Sampler Volume", [], None, "{db: -60..=0} — the sampler's volume (-60: silent), before the decks' master volume; kept", always, volume),
        cmd!(noundo "sampler.clear", "Clear Sampler Pad", [], None, "{slot: 1..=16} — empties the slot (a sound it plays fades out)", always, clear),
        cmd!(
            query "sampler.state",
            "Sampler State",
            [],
            None,
            "{} — {volume_db, slots: [{slot, title, path, mode, beats, bpm (a loop's own tempo), gain_db, seconds, playing, armed (a loop waiting for the beat), progress (0..1), loading}]} as the audio engine last reported",
            always,
            state
        ),
    ]
}

/// What a slot holds, as the engine knows it.
#[derive(Debug, Clone)]
pub struct SlotInfo {
    pub sample: Arc<Sample>,
    /// Its load ([`PreparedSample::load`]).
    pub load: u64,
    pub mode: SampleMode,
    pub beats: f64,
    pub gain_db: f32,
    /// The rate it was decoded at.
    pub rate: f64,
}

impl SlotInfo {
    /// Its length, seconds.
    pub fn seconds(&self) -> f64 {
        self.sample.frames() as f64 / self.rate.max(1.0)
    }

    /// Its own tempo as a loop of `beats` beats.
    pub fn bpm(&self) -> f64 {
        self.beats * 60.0 / self.seconds().max(1e-6)
    }
}

/// What a load was asked for besides its file.
#[derive(Debug, Clone, Copy, Default)]
struct Asked {
    mode: Option<SampleMode>,
    beats: Option<f64>,
    gain_db: Option<f32>,
}

struct Loaded {
    sample: Arc<Sample>,
    bpm_tag: Option<f64>,
}

/// A `sampler.load` running on a thread of its own.
pub struct SampleLoadJob {
    slot: usize,
    generation: u64,
    rate: u32,
    asked: Asked,
    handle: std::thread::JoinHandle<Result<Loaded>>,
}

/// The engine's side of the sampler.
pub struct SamplerSide {
    /// What each slot holds.
    pub slots: [Option<SlotInfo>; SLOTS],
    /// Samples for the host to hand to its audio engine (slot, sample; `None` clears it),
    /// drained by the host each frame.
    pub loads: Vec<(usize, Option<Box<PreparedSample>>)>,
    jobs: Vec<SampleLoadJob>,
    /// Per slot, the last load issued (the last issued wins).
    generation: [u64; SLOTS],
    /// Where the slots are kept: none until the app sets it ([`Engine::set_sampler_bank`]), so
    /// no test writes the app's.
    bank: Option<PathBuf>,
    /// The sampler volume last asked for (dB).
    pub volume_db: f32,
}

impl Default for SamplerSide {
    fn default() -> SamplerSide {
        SamplerSide {
            slots: std::array::from_fn(|_| None),
            loads: Vec::new(),
            jobs: Vec::new(),
            generation: [0; SLOTS],
            bank: None,
            volume_db: soundcraft_mix::sampler::DEFAULT_VOLUME_DB,
        }
    }
}

impl std::fmt::Debug for SamplerSide {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SamplerSide").field("slots", &self.slots).field("jobs", &self.jobs.len()).finish_non_exhaustive()
    }
}

impl SamplerSide {
    /// True while a `sampler.load` for `slot` (0-based) is still reading its file.
    pub fn loading(&self, slot: usize) -> bool {
        self.jobs.iter().any(|j| j.slot == slot)
    }
}

impl Engine {
    /// Where the sampler's slots and volume are kept (a JSON file in the app's settings folder;
    /// tests give a temporary one). Without one nothing is kept.
    pub fn set_sampler_bank(&mut self, bank: PathBuf) {
        self.sampler.bank = Some(bank);
    }

    /// Loads the slots and volume the bank keeps (once the audio engine is up). Returns the
    /// slots it started loading; a file that can't be found is reported in `messages` and
    /// stays in the bank.
    pub fn restore_sampler(&mut self) -> usize {
        let Some(bank) = self.sampler.bank.clone() else { return 0 };
        let Ok(text) = crate::file_access::unconfined(|| crate::io::read_text(&bank)) else { return 0 };
        let Some(v) = serde_json::from_str::<Value>(&text).ok().filter(Value::is_object) else {
            self.messages.push(format!("The sampler's pads could not be read from {}", bank.display()));
            return 0;
        };
        if let Some(db) = v.get("volume_db").and_then(Value::as_f64).filter(|d| d.is_finite()) {
            let db = (db as f32).clamp(VOLUME_DB.0, VOLUME_DB.1);
            self.sampler.volume_db = db;
            self.transport_requests.push(TransportRequest::Deck(DeckRequest(DeckCmd::Sampler(SamplerCmd::Volume(db)))));
        }
        let mut n = 0;
        let mut missing = Vec::new();
        for (k, s) in v.get("slots").and_then(Value::as_object).into_iter().flatten() {
            let Some(slot) = k.parse::<usize>().ok().filter(|s| (1..=SLOTS).contains(s)).map(|s| s - 1) else { continue };
            let Some(path) = s.get("path").and_then(Value::as_str) else { continue };
            if !crate::file_access::unconfined(|| crate::io::file_found(path)) {
                missing.push(format!("pad {} ({})", slot + 1, file_name(path)));
                continue;
            }
            let asked = Asked {
                mode: s.get("mode").and_then(Value::as_str).and_then(SampleMode::parse),
                beats: s.get("beats").and_then(Value::as_f64).filter(|b| b.is_finite()),
                gain_db: s.get("gain_db").and_then(Value::as_f64).filter(|g| g.is_finite()).map(|g| g as f32),
            };
            if start_load(self, slot, path, asked).is_ok() {
                n += 1;
            }
        }
        if !missing.is_empty() {
            self.messages.push(format!("Sampler: not found: {}", missing.join(", ")));
        }
        n
    }

    /// Finishes the `sampler.load`s whose files are ready: each slot's sample goes to
    /// `sampler.slots` and to `sampler.loads` (for the host). Returns what each reports (or its
    /// error), also posted to `messages`. Call once a frame.
    pub fn poll_sampler_loads(&mut self) -> Vec<Result<Value>> {
        let mut out = Vec::new();
        let mut i = 0;
        while i < self.sampler.jobs.len() {
            if !self.sampler.jobs.get(i).is_some_and(|j| j.handle.is_finished()) {
                i += 1;
                continue;
            }
            let job = self.sampler.jobs.remove(i);
            if self.sampler.generation.get(job.slot).is_some_and(|g| *g != job.generation) {
                continue;
            }
            let r = finish(self, job);
            match &r {
                Ok(v) => self.messages.push(format!("Pad {}: loaded {}", v["slot"], v["title"].as_str().unwrap_or(""))),
                Err(err) => self.messages.push(format!("Sampler load failed: {err}")),
            }
            out.push(r);
        }
        out
    }

    /// True while a `sampler.load` is still reading its file.
    pub fn sampler_loading(&self) -> bool {
        !self.sampler.jobs.is_empty()
    }
}

fn file_name(path: &str) -> String {
    Path::new(path).file_name().and_then(|n| n.to_str()).unwrap_or("Audio").to_string()
}

fn slot_param(cmd: &str, p: &Value) -> Result<usize> {
    p.get("slot")
        .and_then(Value::as_u64)
        .and_then(|s| usize::try_from(s).ok())
        .filter(|s| (1..=SLOTS).contains(s))
        .map(|s| s - 1)
        .ok_or_else(|| bad(cmd, format!("`slot` must be 1..={SLOTS}")))
}

fn mode_param(cmd: &str, p: &Value) -> Result<Option<SampleMode>> {
    match p.get("mode") {
        None | Some(Value::Null) => Ok(None),
        Some(v) => v.as_str().and_then(SampleMode::parse).map(Some).ok_or_else(|| bad(cmd, "`mode` must be oneshot or loop")),
    }
}

fn need_audio(e: &Engine, cmd: &str) -> Result<()> {
    if e.live_audio {
        Ok(())
    } else {
        Err(bad(cmd, "the sampler needs the app's audio engine: run this in djforge (or `djforge --control` and `djforge-cli mcp --connect`)"))
    }
}

fn send(e: &mut Engine, cmd: SamplerCmd) -> Value {
    e.transport_requests.push(TransportRequest::Deck(DeckRequest(DeckCmd::Sampler(cmd))));
    json!({"queued": format!("{cmd:?}")})
}

/// The slot `p` names, which must hold a sample.
fn filled(e: &Engine, cmd: &str, p: &Value) -> Result<usize> {
    let slot = slot_param(cmd, p)?;
    if e.sampler.slots.get(slot).is_some_and(Option::is_some) {
        Ok(slot)
    } else {
        Err(bad(cmd, format!("pad {} is empty: load a sample first (sampler.load)", slot + 1)))
    }
}

/// The loop length a sample of `secs` seconds most likely is: from its BPM tag, else the whole
/// bars (1, 2, 4… 64) that put it nearest 125 bpm.
pub fn guess_beats(secs: f64, bpm_tag: Option<f64>) -> f64 {
    if let Some(b) = bpm_tag.filter(|b| b.is_finite() && (40.0..=300.0).contains(b)) {
        return (secs * b / 60.0).round().clamp(1.0, LOOP_BEATS.1);
    }
    let mut best = (4.0, f64::INFINITY);
    let mut bars = 1.0f64;
    while bars <= 64.0 {
        let bpm = bars * 4.0 * 60.0 / secs.max(1e-3);
        let off = (bpm - 125.0).abs();
        if (60.0..=200.0).contains(&bpm) && off < best.1 {
            best = (bars * 4.0, off);
        }
        bars *= 2.0;
    }
    best.0
}

/// A loop when its name says so, or its BPM tag makes it whole bars; else a one-shot.
pub fn guess_mode(name: &str, secs: f64, bpm_tag: Option<f64>) -> SampleMode {
    if name.to_ascii_lowercase().contains("loop") {
        return SampleMode::Loop;
    }
    match bpm_tag.filter(|b| b.is_finite() && *b > 0.0) {
        Some(b) if secs > 1.0 => {
            let bars = secs * b / 60.0 / 4.0;
            if bars >= 1.0 && (bars - bars.round()).abs() < 0.03 { SampleMode::Loop } else { SampleMode::OneShot }
        }
        _ => SampleMode::OneShot,
    }
}

fn read_sample(path: &str, rate: u32) -> Result<Loaded> {
    let bytes = crate::io::read_file(path)?;
    let name = file_name(path);
    let (buf, _) = crate::io::decode_import_as(&name, &bytes, rate, false)?.into_parts();
    let secs = buf.frames() as f64 / f64::from(rate.max(1));
    if secs > MAX_SAMPLE_S {
        return Err(EngineError::Io(format!("{name}: {:.0} minutes is too long for a sampler pad (10 at most)", secs / 60.0)));
    }
    let is_mp3 = Path::new(path).extension().and_then(|x| x.to_str()).is_some_and(|x| x.eq_ignore_ascii_case("mp3"));
    let bpm_tag = if is_mp3 { soundcraft_audio_io::mp3tags::read_basic(&bytes).bpm } else { None };
    let title = Path::new(path).file_stem().and_then(|n| n.to_str()).unwrap_or("Sample").to_string();
    let source = Arc::new(SourceAudio::new(buf));
    Ok(Loaded { sample: Arc::new(Sample { source, title, path: path.to_string() }), bpm_tag })
}

fn start_load(e: &mut Engine, slot: usize, path: &str, asked: Asked) -> Result<()> {
    let generation = e.sampler.generation.get(slot).copied().unwrap_or(0).wrapping_add(1);
    if let Some(g) = e.sampler.generation.get_mut(slot) {
        *g = generation;
    }
    let rate = e.session().sample_rate.hz();
    let roots = crate::file_access::current();
    let file = path.to_string();
    let work = move || {
        let run = || read_sample(&file, rate);
        match &roots {
            Some(r) => crate::file_access::confine(Some(r), run),
            None => crate::file_access::unconfined(run),
        }
    };
    let handle = std::thread::Builder::new()
        .name("sample-load".into())
        .spawn(work)
        .map_err(|err| EngineError::Io(format!("could not start loading the file: {err}")))?;
    e.sampler.jobs.push(SampleLoadJob { slot, generation, rate, asked, handle });
    Ok(())
}

fn finish(e: &mut Engine, job: SampleLoadJob) -> Result<Value> {
    let SampleLoadJob { slot, rate, asked, handle, .. } = job;
    let l = handle.join().unwrap_or_else(|_| Err(EngineError::Io("loading the sample failed".into())))?;
    if e.session().sample_rate.hz() != rate {
        return Err(bad(LOAD, format!("{}: the session's sample rate changed while it loaded; load it again", l.sample.path)));
    }
    let r = f64::from(rate);
    let secs = l.sample.frames() as f64 / r.max(1.0);
    let mode = asked.mode.unwrap_or_else(|| guess_mode(&l.sample.title, secs, l.bpm_tag));
    let beats = asked.beats.unwrap_or_else(|| guess_beats(secs, l.bpm_tag)).clamp(LOOP_BEATS.0, LOOP_BEATS.1);
    let gain_db = asked.gain_db.unwrap_or(0.0).clamp(GAIN_DB.0, GAIN_DB.1);
    let prepared = Box::new(PreparedSample::new(Arc::clone(&l.sample)));
    let info = SlotInfo { sample: Arc::clone(&l.sample), load: prepared.load(), mode, beats, gain_db, rate: r };
    let out = json!({"slot": slot + 1, "title": l.sample.title, "path": l.sample.path, "mode": mode.id(), "beats": beats, "bpm": info.bpm(), "seconds": secs, "gain_db": gain_db});
    if let Some(s) = e.sampler.slots.get_mut(slot) {
        *s = Some(info);
    }
    send(e, SamplerCmd::Mode { slot, mode, beats });
    send(e, SamplerCmd::Gain { slot, db: gain_db });
    e.sampler.loads.push((slot, Some(prepared)));
    keep(e);
    Ok(out)
}

/// Writes the bank (every slot and the volume), atomically; a failure is reported in `messages`.
fn keep(e: &mut Engine) {
    let Some(bank) = e.sampler.bank.clone() else { return };
    let mut slots = serde_json::Map::new();
    for (k, s) in e.sampler.slots.iter().enumerate() {
        if let Some(s) = s {
            slots.insert((k + 1).to_string(), json!({"path": s.sample.path, "mode": s.mode.id(), "beats": s.beats, "gain_db": s.gain_db}));
        }
    }
    let v = json!({"version": BANK_VERSION, "volume_db": e.sampler.volume_db, "slots": slots});
    let r = crate::file_access::unconfined(|| {
        let bytes = serde_json::to_vec_pretty(&v).map_err(|err| EngineError::Io(err.to_string()))?;
        if let Some(dir) = bank.parent().filter(|d| !d.as_os_str().is_empty()) {
            crate::io::make_dir(dir)?;
        }
        crate::io::write_file_atomic(&bank, &bytes)
    });
    if let Err(err) = r {
        log::warn!("sampler pads not kept: {err}");
        e.messages.push(format!("Sampler pads not kept: {err}"));
    }
}

fn load(e: &mut Engine, p: &Value) -> Result<Value> {
    need_audio(e, LOAD)?;
    let slot = slot_param(LOAD, p)?;
    let path = str_param(p, "path").filter(|s| !s.is_empty()).ok_or_else(|| bad(LOAD, "`path` required"))?.to_string();
    let asked = Asked {
        mode: mode_param(LOAD, p)?,
        beats: num(LOAD, p, "beats", LOOP_BEATS.0..=LOOP_BEATS.1)?,
        gain_db: num(LOAD, p, "gain_db", f64::from(GAIN_DB.0)..=f64::from(GAIN_DB.1))?.map(|g| g as f32),
    };
    start_load(e, slot, &path, asked)?;
    Ok(json!({"slot": slot + 1, "path": path, "loading": true}))
}

fn play(e: &mut Engine, p: &Value) -> Result<Value> {
    need_audio(e, "sampler.play")?;
    let slot = filled(e, "sampler.play", p)?;
    Ok(send(e, SamplerCmd::Play(slot)))
}

fn stop(e: &mut Engine, p: &Value) -> Result<Value> {
    need_audio(e, "sampler.stop")?;
    match p.get("slot") {
        None | Some(Value::Null) => Ok(send(e, SamplerCmd::StopAll)),
        Some(_) => {
            let slot = slot_param("sampler.stop", p)?;
            Ok(send(e, SamplerCmd::Stop(slot)))
        }
    }
}

fn mode(e: &mut Engine, p: &Value) -> Result<Value> {
    const CMD: &str = "sampler.mode";
    let slot = filled(e, CMD, p)?;
    let m = mode_param(CMD, p)?;
    let beats = num(CMD, p, "beats", LOOP_BEATS.0..=LOOP_BEATS.1)?;
    if m.is_none() && beats.is_none() {
        return Err(bad(CMD, "give `mode` or `beats`"));
    }
    let Some(info) = e.sampler.slots.get_mut(slot).and_then(Option::as_mut) else { return Err(bad(CMD, "the pad is empty")) };
    if let Some(m) = m {
        info.mode = m;
    }
    if let Some(b) = beats {
        info.beats = b;
    }
    let (mode, beats, bpm) = (info.mode, info.beats, info.bpm());
    send(e, SamplerCmd::Mode { slot, mode, beats });
    keep(e);
    Ok(json!({"slot": slot + 1, "mode": mode.id(), "beats": beats, "bpm": bpm}))
}

fn gain(e: &mut Engine, p: &Value) -> Result<Value> {
    const CMD: &str = "sampler.gain";
    let slot = filled(e, CMD, p)?;
    let db = num(CMD, p, "db", f64::from(GAIN_DB.0)..=f64::from(GAIN_DB.1))?.ok_or_else(|| bad(CMD, "`db` required (-24..=12)"))? as f32;
    if let Some(info) = e.sampler.slots.get_mut(slot).and_then(Option::as_mut) {
        info.gain_db = db;
    }
    send(e, SamplerCmd::Gain { slot, db });
    keep(e);
    Ok(json!({"slot": slot + 1, "gain_db": db}))
}

fn volume(e: &mut Engine, p: &Value) -> Result<Value> {
    const CMD: &str = "sampler.volume";
    let db = num(CMD, p, "db", f64::from(VOLUME_DB.0)..=f64::from(VOLUME_DB.1))?.ok_or_else(|| bad(CMD, "`db` required (-60..=0)"))? as f32;
    e.sampler.volume_db = db;
    send(e, SamplerCmd::Volume(db));
    keep(e);
    Ok(json!({"volume_db": db}))
}

fn clear(e: &mut Engine, p: &Value) -> Result<Value> {
    const CMD: &str = "sampler.clear";
    let slot = slot_param(CMD, p)?;
    if let Some(g) = e.sampler.generation.get_mut(slot) {
        *g = g.wrapping_add(1);
    }
    e.sampler.jobs.retain(|j| j.slot != slot);
    if let Some(s) = e.sampler.slots.get_mut(slot) {
        *s = None;
    }
    e.sampler.loads.push((slot, None));
    keep(e);
    Ok(json!({"slot": slot + 1, "cleared": true}))
}

fn state(e: &mut Engine, _: &Value) -> Result<Value> {
    let st = e.deck_status.sampler;
    let slots: Vec<Value> = (0..SLOTS)
        .map(|k| {
            let s = st.slots.get(k).copied().unwrap_or_default();
            let info = e.sampler.slots.get(k).and_then(Option::as_ref);
            json!({
                "slot": k + 1,
                "title": info.map(|i| i.sample.title.clone()),
                "path": info.map(|i| i.sample.path.clone()),
                "mode": info.map(|i| i.mode.id()),
                "beats": info.map(|i| i.beats),
                "bpm": info.map(SlotInfo::bpm),
                "gain_db": info.map(|i| i.gain_db),
                "seconds": info.map(SlotInfo::seconds),
                "playing": s.playing,
                "armed": s.armed,
                "progress": s.progress,
                "loading": e.sampler.loading(k),
            })
        })
        .collect();
    Ok(json!({"audio": e.live_audio, "volume_db": e.sampler.volume_db, "slots": slots}))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_loops_length_comes_from_its_tag_else_the_bars_nearest_125_bpm() {
        // 7.68 s: 4 bars at 125.
        assert_eq!(guess_beats(7.68, None), 16.0);
        // 2 s: 1 bar at 120.
        assert_eq!(guess_beats(2.0, None), 4.0);
        // Tagged 174 bpm, 11.03 s: 32 beats.
        assert_eq!(guess_beats(11.03, Some(174.0)), 32.0);
        assert_eq!(guess_mode("Drum Loop 128", 1.0, None), SampleMode::Loop);
        assert_eq!(guess_mode("Air horn", 1.2, None), SampleMode::OneShot);
        assert_eq!(guess_mode("Groove", 7.5, Some(128.0)), SampleMode::Loop, "4 bars at 128");
        assert_eq!(guess_mode("Vocal", 3.3, Some(128.0)), SampleMode::OneShot);
    }
}
