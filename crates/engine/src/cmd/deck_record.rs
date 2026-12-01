//! Recording the live mix (`decks.record`, `decks.recording`, `decks.recover_recording`): the
//! master output into a WAV and what the decks did into the live-mix log beside it
//! (`soundcraft_mix::live_log`), for `decks.build_arrangement` to build into a session.
//!
//! The engine picks the files and queues the start or stop for the host, whose player records
//! (`soundcraft_playback::live_rec`); the host reports back how it goes ([`Engine::live_rec_status`],
//! [`Engine::live_rec_finished`]). Recording is passive: it starts, stops and pauses nothing.
//!
//! Files go to the session's `Audio Files` folder, or, for a session never saved, the folder the
//! app gives ([`Engine::set_live_recordings_dir`]: `Music\djforge recordings`), named
//! `Live mix YYYY-MM-DD HHMM.wav` (with ` (2)`… when that is taken: nothing is written over) and
//! `….djlive.jsonl`. While one records it is listed in the app's registry of recordings under
//! way ([`Engine::set_live_registry`]); one still listed when the app starts was cut short (a
//! crash): `decks.recover_recording` finishes its files.

use super::*;
use crate::{TransportRequest, cmd};
use serde_json::json;
use soundcraft_mix::live_log::{LiveSample, LiveTrack};
use std::path::{Path, PathBuf};

/// The live-mix log's extension.
pub const LOG_EXT: &str = "djlive.jsonl";
const RECORD: &str = "decks.record";
const RECOVER: &str = "decks.recover_recording";

/// What happens once a recording stops.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AfterRecording {
    /// The app asks: build the arrangement now, or keep the files only (headless: keep).
    #[default]
    Ask,
    Build,
    Keep,
}

/// A live-mix recording to start or stop, for the host's player.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub enum LiveRecordRequest {
    Start { wav: String, log: String, started: String },
    Stop { then: AfterRecording },
}

/// A recording as the host reports it.
#[derive(Debug, Clone, Default, PartialEq, serde::Serialize)]
pub struct LiveRecStatus {
    pub recording: bool,
    pub wav: Option<String>,
    pub log: Option<String>,
    pub seconds: f64,
    pub lost_ms: u64,
    pub error: Option<String>,
}

/// A recording that finished.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct Finished {
    pub wav: String,
    pub log: String,
    pub seconds: f64,
    pub error: Option<String>,
}

/// The engine's side of live-mix recording.
#[derive(Debug, Default)]
pub struct LiveRec {
    pub status: LiveRecStatus,
    pub last: Option<Finished>,
    /// What to do when the one recording stops.
    pub then: AfterRecording,
    dir: Option<PathBuf>,
    registry: Option<PathBuf>,
    /// The loads written to the log so far.
    noted: Vec<u64>,
    /// The sampler loads written to the log so far.
    noted_samples: Vec<u64>,
    /// The clock the names come from (tests fix it).
    clock: Option<String>,
    /// [`LIVE_STALE_S`], unless a test sets it.
    stale_after: Option<i64>,
}

/// A listed recording whose log changed within this many seconds is still being written by a
/// running djforge (its writer adds to the log every second): it isn't offered for recovery.
pub const LIVE_STALE_S: i64 = 10;

impl Engine {
    /// Where a session never saved records its live mixes (the app gives `Music\djforge
    /// recordings`; tests a temporary folder). Without one such a session can't record.
    pub fn set_live_recordings_dir(&mut self, dir: PathBuf) {
        self.live_rec.dir = Some(dir);
    }

    /// The file listing the live-mix recordings under way (in the app's settings folder; tests
    /// give a temporary one). Without one nothing is listed, and nothing can be found to recover.
    pub fn set_live_registry(&mut self, file: PathBuf) {
        self.live_rec.registry = Some(file);
    }

    /// The local time the next recording is named after, `YYYY-MM-DD HH:MM:SS` (tests).
    #[doc(hidden)]
    pub fn set_live_clock(&mut self, now: Option<String>) {
        self.live_rec.clock = now;
    }

    /// The host's report of the recording under way, each frame.
    pub fn live_rec_status(&mut self, seconds: f64, lost_ms: u64, error: Option<String>) {
        let st = &mut self.live_rec.status;
        st.seconds = seconds;
        st.lost_ms = lost_ms;
        if error.is_some() {
            st.error = error;
        }
    }

    /// The host could not start the recording it was asked for: it isn't listed any more.
    pub fn live_rec_failed(&mut self, why: String) {
        if let Some(log) = self.live_rec.status.log.take() {
            unlist(self, &log);
        }
        self.live_rec.status = LiveRecStatus { error: Some(why.clone()), ..LiveRecStatus::default() };
        self.messages.push(format!("The live mix could not be recorded: {why}"));
    }

    /// The host finished the recording (its files are complete): it is no longer listed, and
    /// becomes the last one. Returns what to do next.
    pub fn live_rec_finished(&mut self, wav: String, log: String, seconds: f64, error: Option<String>) -> AfterRecording {
        unlist(self, &log);
        self.live_rec.status = LiveRecStatus::default();
        self.live_rec.last = Some(Finished { wav, log, seconds, error });
        std::mem::take(&mut self.live_rec.then)
    }

    /// The tracks on the decks the recording's log doesn't name yet (at the start: all of them),
    /// for the host to note in it.
    pub fn live_rec_tracks(&mut self) -> Vec<LiveTrack> {
        let mut out = Vec::new();
        for d in soundcraft_mix::DeckId::ALL {
            let load = self.deck_loaded.get(d.index()).copied().unwrap_or(0);
            let Some(t) = self.deck_tracks.get(d.index()).cloned().flatten() else { continue };
            if load == 0 || self.live_rec.noted.contains(&load) {
                continue;
            }
            self.live_rec.noted.push(load);
            let fp = self.deck_files.get(d.index()).and_then(Option::as_ref).map(|(id, _)| id.fp);
            out.push(LiveTrack {
                load,
                deck: d,
                path: t.path.clone(),
                title: t.title.clone(),
                artist: t.artist.clone(),
                bpm: t.bpm,
                key: t.key.clone(),
                fp,
                frames: t.frames() as u64,
                beats: t.grid.as_ref().map(|g| g.beats().to_vec()).unwrap_or_default(),
            });
        }
        out
    }

    /// The samples on the sampler's slots the recording's log doesn't name yet (at the start:
    /// all of them), for the host to note in it.
    pub fn live_rec_samples(&mut self) -> Vec<LiveSample> {
        let mut out = Vec::new();
        for (slot, s) in self.sampler.slots.iter().enumerate() {
            let Some(s) = s else { continue };
            if self.live_rec.noted_samples.contains(&s.load) {
                continue;
            }
            self.live_rec.noted_samples.push(s.load);
            out.push(LiveSample { load: s.load, slot, path: s.sample.path.clone(), title: s.sample.title.clone(), frames: s.sample.frames() as u64 });
        }
        out
    }

    /// Recordings listed as under way that aren't this run's: cut short by an earlier run's
    /// crash. One whose log changed in the last [`LIVE_STALE_S`] seconds is left out: another
    /// running djforge is still writing it (a recording's writer adds to its log every second).
    pub fn live_unfinished(&self) -> Vec<(String, String)> {
        let mine = self.live_rec.status.log.as_deref();
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs());
        let now = i64::try_from(now).unwrap_or(i64::MAX);
        let stale = self.live_rec.stale_after.unwrap_or(LIVE_STALE_S);
        listed(self)
            .into_iter()
            .filter(|(_, log)| Some(log.as_str()) != mine)
            .filter(|(_, log)| crate::io::size_and_mtime(log).is_none_or(|(_, m)| now.saturating_sub(m) >= stale))
            .collect()
    }

    /// Forgets a recording listed as unfinished (its files, if any, stay as they are).
    pub fn live_dismiss(&mut self, log: &str) {
        unlist(self, log);
    }

    /// The host had to record into other files than asked (a file of that name appeared
    /// meanwhile): the recording is listed under them.
    pub fn live_rec_moved(&mut self, wav: String, log: String) {
        if let Some(old) = self.live_rec.status.log.clone() {
            unlist(self, &old);
        }
        if let Err(err) = list(self, &wav, &log) {
            log::warn!("live recordings list: {err}");
        }
        self.live_rec.status.wav = Some(wav);
        self.live_rec.status.log = Some(log);
    }

    /// Seconds a listed recording's log must have been still before it counts as unfinished
    /// (tests).
    #[doc(hidden)]
    pub fn set_live_stale_after(&mut self, secs: i64) {
        self.live_rec.stale_after = Some(secs);
    }
}

pub fn specs() -> Vec<CommandSpec> {
    vec![
        cmd!(
            noundo "decks.record",
            "Record Live Mix",
            [],
            None,
            "{on?: bool (default: toggles), then?: ask|build|keep (what happens when it stops: ask, the app's default, offers Build Arrangement or Keep Files Only; build builds it at once, as decks.build_arrangement; keep keeps the files only)} — records the live mix: the master output into a 32-bit float WAV and what the decks do (plays, jumps, loops, pitch and sync, the mixer) into a live-mix log beside it (.djlive.jsonl), both crash safe, from now until it is stopped. Into the session's Audio Files folder, or Music\\djforge recordings for a session never saved, as `Live mix YYYY-MM-DD HHMM.wav` (never over a file: ` (2)`… when the name is taken). Starts, stops and pauses nothing: the decks play on. Returns {recording, wav, log} or {stopping, wav, log}. Agents can't start or stop it while a deck plays unless the DJ allows it (DJ > Let Agents Change Playing Decks)",
            always,
            record
        ),
        cmd!(
            query "decks.recording",
            "Live Mix Recording",
            [],
            None,
            "{} — the live-mix recording: {recording, wav, log, seconds, lost_ms (audio lost to a slow disk), error, folder (where a new one goes), last: {wav, log, seconds, error} (the last one finished), unfinished: [{wav, log}] (cut short by a crash: decks.recover_recording finishes them)}",
            always,
            status
        ),
        cmd!(
            noundo "decks.recover_recording",
            "Recover Live Recording",
            [],
            None,
            "{log: path of the .djlive.jsonl} — finishes the files of a live-mix recording cut short (a crash): the WAV's header is put right from its length and the log gets its end; it is no longer listed as unfinished. Nothing is deleted. Returns {wav, log, frames, seconds}; decks.build_arrangement then builds it",
            always,
            recover
        ),
    ]
}

/// `YYYY-MM-DD HH:MM:SS` now, local time.
fn now(e: &Engine) -> String {
    if let Some(c) = &e.live_rec.clock {
        return c.clone();
    }
    #[cfg(not(target_arch = "wasm32"))]
    if let Some(t) = soundcraft_library::local_now() {
        return t;
    }
    super::prep::utc_now().trim_end_matches(" UTC").to_string() + ":00"
}

/// `Live mix YYYY-MM-DD HHMM` for `YYYY-MM-DD HH:MM:SS`.
fn mix_name(now: &str) -> String {
    let (date, time) = now.split_once(' ').unwrap_or((now, ""));
    let hhmm: String = time.chars().filter(char::is_ascii_digit).take(4).collect();
    format!("Live mix {date} {hhmm}").trim_end().to_string()
}

/// Where a new recording goes: the session's `Audio Files`, else the app's folder for them.
fn folder(e: &Engine) -> Option<PathBuf> {
    match e.path.as_deref().and_then(|p| Path::new(p).parent()) {
        Some(d) => Some(d.join("Audio Files")),
        None => e.live_rec.dir.clone(),
    }
}

fn record(e: &mut Engine, p: &Value) -> Result<Value> {
    let then = match super::str_param(p, "then") {
        None => AfterRecording::Ask,
        Some("ask") => AfterRecording::Ask,
        Some("build") => AfterRecording::Build,
        Some("keep") => AfterRecording::Keep,
        Some(_) => return Err(bad(RECORD, "`then` must be ask, build or keep")),
    };
    let recording = e.live_rec.status.recording;
    let on = super::decks::bool_param(RECORD, p, "on", Some(!recording))?;
    if !on {
        if !recording {
            return Err(bad(RECORD, "not recording the live mix"));
        }
        e.live_rec.then = then;
        e.transport_requests.push(TransportRequest::LiveRecord(LiveRecordRequest::Stop { then }));
        let st = &e.live_rec.status;
        return Ok(json!({"stopping": true, "wav": st.wav, "log": st.log, "then": then}));
    }
    if recording {
        return Err(bad(RECORD, "already recording the live mix"));
    }
    if !e.live_audio {
        return Err(bad(RECORD, "recording the live mix needs the app's audio engine: run this in djforge"));
    }
    let dir = folder(e).ok_or_else(|| bad(RECORD, "no folder to record into: save the session first"))?;
    let started = now(e);
    let (wav, log) = crate::io::live_mix_paths(&dir, &mix_name(&started), LOG_EXT)?;
    let (wav, log) = (wav.to_string_lossy().into_owned(), log.to_string_lossy().into_owned());
    list(e, &wav, &log)?;
    e.live_rec.noted.clear();
    e.live_rec.noted_samples.clear();
    e.live_rec.then = then;
    e.live_rec.status = LiveRecStatus { recording: true, wav: Some(wav.clone()), log: Some(log.clone()), ..LiveRecStatus::default() };
    e.transport_requests.push(TransportRequest::LiveRecord(LiveRecordRequest::Start { wav: wav.clone(), log: log.clone(), started }));
    Ok(json!({"recording": true, "wav": wav, "log": log}))
}

fn status(e: &mut Engine, _: &Value) -> Result<Value> {
    let st = &e.live_rec.status;
    let unfinished: Vec<Value> = e.live_unfinished().into_iter().map(|(wav, log)| json!({"wav": wav, "log": log})).collect();
    Ok(json!({"recording": st.recording, "wav": st.wav, "log": st.log, "seconds": st.seconds, "lost_ms": st.lost_ms, "error": st.error,
        "folder": folder(e), "last": e.live_rec.last, "unfinished": unfinished}))
}

/// The registry's recordings under way: (wav, log); `None` when the file is there but doesn't
/// read as one.
fn read_listed(e: &Engine) -> Option<Vec<(String, String)>> {
    let Some(reg) = e.live_rec.registry.as_deref().filter(|r| crate::io::file_found(r)) else { return Some(Vec::new()) };
    let text = crate::io::read_text(reg).ok()?;
    let v: Value = serde_json::from_str(&text).ok()?;
    let a = v.get("recordings")?.as_array()?;
    Some(a.iter().filter_map(|r| Some((r.get("wav")?.as_str()?.to_string(), r.get("log")?.as_str()?.to_string()))).collect())
}

fn listed(e: &Engine) -> Vec<(String, String)> {
    read_listed(e).unwrap_or_default()
}

fn write_listed(e: &Engine, all: &[(String, String)]) -> Result<()> {
    let Some(reg) = e.live_rec.registry.as_deref() else { return Ok(()) };
    if read_listed(e).is_none() {
        // A registry that doesn't read is kept aside, never written over.
        let aside = crate::io::move_aside(reg)?;
        log::warn!("the live recordings list didn't read; kept as {}", aside.display());
    }
    let v = json!({"recordings": all.iter().map(|(wav, log)| json!({"wav": wav, "log": log})).collect::<Vec<_>>()});
    if let Some(dir) = reg.parent() {
        crate::io::make_dir(dir)?;
    }
    crate::io::write_file_atomic(reg, v.to_string().as_bytes())
}

fn list(e: &Engine, wav: &str, log: &str) -> Result<()> {
    let mut all = listed(e);
    all.retain(|(_, l)| l != log);
    all.push((wav.to_string(), log.to_string()));
    write_listed(e, &all)
}

pub(crate) fn unlist(e: &Engine, log: &str) {
    let mut all = listed(e);
    let before = all.len();
    all.retain(|(_, l)| l != log);
    if all.len() != before
        && let Err(err) = write_listed(e, &all)
    {
        log::warn!("live recordings list: {err}");
    }
}

/// What a live-mix log's header says: (rate, channels, the WAV's file name), and whether it
/// has its end.
pub(crate) fn log_head(text: &str) -> Option<(u32, usize, String, bool)> {
    let first: Value = serde_json::from_str(text.lines().next()?).ok()?;
    if first.get("type")?.as_str()? != "header" {
        return None;
    }
    let rate = u32::try_from(first.get("rate")?.as_u64()?).ok()?;
    let channels = usize::try_from(first.get("channels").and_then(Value::as_u64).unwrap_or(2)).ok()?;
    let wav = first.get("wav")?.as_str()?.to_string();
    let ended =
        text.lines().rev().find_map(|l| serde_json::from_str::<Value>(l).ok()).is_some_and(|l| l.get("type").and_then(Value::as_str) == Some("end"));
    Some((rate, channels, wav, ended))
}

/// The recording's WAV, beside its log: `name` as the log gives it, which must be a plain file
/// name (no folder, no `..`), so a log can never point anywhere else.
pub(crate) fn wav_beside(cmd: &str, log: &Path, name: &str) -> Result<PathBuf> {
    let plain = !name.is_empty()
        && name != "."
        && name != ".."
        && !name.contains(['/', '\\', ':'])
        && Path::new(name).file_name().and_then(|n| n.to_str()) == Some(name);
    if !plain {
        return Err(bad(cmd, format!("{}: its WAV name `{name}` is not a plain file name", log.display())));
    }
    Ok(log.with_file_name(name))
}

/// The frames the `end` line of a log gives.
fn end_frames(text: &str) -> Option<u64> {
    text.lines().rev().find_map(|l| serde_json::from_str::<Value>(l).ok()).and_then(|l| l.get("t").and_then(Value::as_u64))
}

/// Finishes a recording cut short (see `decks.recover_recording`): the WAV's header, the log's
/// end. A log that has its end is finished: neither file is touched. Returns (wav, frames, rate).
pub(crate) fn finish_files(cmd: &str, log: &Path) -> Result<(PathBuf, u64, u32)> {
    let text = crate::io::read_text(log)?;
    let (rate, channels, wav_name, ended) = log_head(&text).ok_or_else(|| bad(cmd, format!("{}: not a live-mix log", log.display())))?;
    let wav = wav_beside(cmd, log, &wav_name)?;
    if ended {
        return Ok((wav, end_frames(&text).unwrap_or(0), rate));
    }
    let frames = crate::io::repair_float_wav(&wav, channels, rate)?;
    {
        // A line cut off by the crash is ended first, so the end line reads whole.
        let lead = if text.ends_with('\n') || text.is_empty() { "" } else { "\n" };
        crate::io::append_text(log, &format!("{lead}{{\"type\":\"end\",\"t\":{frames},\"lost_audio\":0,\"lost_blocks\":0,\"recovered\":true}}\n"))?;
    }
    Ok((wav, frames, rate))
}

fn recover(e: &mut Engine, p: &Value) -> Result<Value> {
    let log = super::str_param(p, "log").ok_or_else(|| bad(RECOVER, "`log` required: the .djlive.jsonl of the recording"))?.to_string();
    if e.live_rec.status.log.as_deref() == Some(log.as_str()) {
        return Err(bad(RECOVER, "that recording is still going: stop it with decks.record"));
    }
    let (wav, frames, rate) = finish_files(RECOVER, Path::new(&log))?;
    unlist(e, &log);
    let seconds = frames as f64 / f64::from(rate.max(1));
    let wav = wav.to_string_lossy().into_owned();
    e.live_rec.last = Some(Finished { wav: wav.clone(), log: log.clone(), seconds, error: None });
    Ok(json!({"wav": wav, "log": log, "frames": frames, "seconds": seconds}))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_follow_the_local_time() {
        assert_eq!(mix_name("2026-11-27 15:30:12"), "Live mix 2026-11-27 1530");
    }
}
