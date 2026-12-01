//! Recording the live mix: the master output into a WAV and what the decks did into the
//! live-mix log beside it ([`soundcraft_mix::live_log`]), both crash safe.
//!
//! The audio thread's end ([`LiveTap`]) copies each rendered block of the master output (its
//! first two channels, after the master faders and the decks' output stage: what is heard)
//! into a preallocated lock-free ring, and the decks' [`DecksBlock`] into another. It never
//! locks or allocates; audio that finds its ring full is owed and queued as silence later, so
//! the WAV keeps its timing, and a block that finds its ring full becomes a `gap` in the log.
//! While it records, the engine renders every block, so silence between plays is recorded too.
//!
//! A writer thread empties both rings: the audio into the WAV (32-bit float), its header
//! rewritten every [`LivePlan::flush`], and the blocks through a
//! [`soundcraft_mix::live_log::LogEncoder`] into the log, flushed as often. A crash leaves a
//! playable WAV (its header at most a flush behind; the engine's recovery puts it right from the
//! file's length) and a log whole up to its last line. Neither file is ever overwritten: both are made
//! new.

use soundcraft_mix::DecksBlock;
use soundcraft_mix::live_log::{LiveSample, LiveTrack, LogEncoder, LogHeader};
use std::fs::File;
use std::io::{BufWriter, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, Sender};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

/// Channels recorded (the master's left and right).
pub const LIVE_CHANNELS: usize = 2;
/// Seconds of audio the ring holds for a slow disk.
const RING_SECONDS: usize = 8;
/// Blocks the block ring holds (about a minute and a half of 512-frame blocks at 48 kHz).
const BLOCK_RING: usize = 8_192;
/// How long the writer waits, once stopped, for the audio thread to let go of its end.
const LET_GO: Duration = Duration::from_secs(2);

/// What a live recording writes and how.
#[derive(Debug, Clone)]
pub struct LivePlan {
    pub wav: PathBuf,
    pub log: PathBuf,
    /// When it starts, local time (`YYYY-MM-DD HH:MM:SS`), for the log's header.
    pub started: String,
    /// The tracks on the decks as it starts (more come with [`LiveRecording::note_track`]).
    pub tracks: Vec<LiveTrack>,
    /// The samples on the sampler's slots as it starts (more come with
    /// [`LiveRecording::note_sample`]).
    pub samples: Vec<LiveSample>,
    /// How often the WAV's header and the log are brought up to date on disk.
    pub flush: Duration,
}

/// What the log is told of while recording: a track or a sample loaded.
#[derive(Debug)]
enum Note {
    Track(LiveTrack),
    Sample(LiveSample),
}

/// A block of the decks for the writer, with the frames of blocks lost just before it.
#[derive(Debug, Clone, Copy)]
pub(crate) struct LiveBlock {
    block: DecksBlock,
    gap: u64,
    /// The decks rendered it; otherwise (no decks, or the arrangement's end) only time passed.
    rendered: bool,
}

/// What the audio thread and the writer share.
#[derive(Debug, Default)]
struct Shared {
    /// Frames the audio thread recorded (silence owed included).
    frames: AtomicU64,
    /// Samples (not frames) the audio ring had no room for, recorded as silence.
    lost_audio: AtomicU64,
    /// Frames of blocks the block ring had no room for.
    lost_blocks: AtomicU64,
    stop: AtomicBool,
    /// The writer is done (stopped, or the audio thread let go).
    done: AtomicBool,
    /// Frames written into the WAV.
    written: AtomicU64,
    /// The first failure writing, until it is taken.
    failed: Mutex<Option<String>>,
}

/// The audio thread's end of a live recording (see the module docs).
pub(crate) struct LiveTap {
    audio: rtrb::Producer<f32>,
    blocks: rtrb::Producer<LiveBlock>,
    /// Samples owed as silence (the ring was full).
    owed: usize,
    /// Frames of blocks lost since the last one queued.
    gap: u64,
    shared: Arc<Shared>,
}

impl LiveTap {
    /// Records `n` frames of the master `main` and the decks' block (`None` without decks: a
    /// silent block). Never allocates, locks or blocks.
    pub(crate) fn push(&mut self, main: &[Vec<f32>], n: usize, block: Option<&DecksBlock>) {
        let want = n * LIVE_CHANNELS;
        // Silence owed first, so what follows lands on its frame.
        if self.owed > 0 {
            let k = self.owed.min(self.audio.slots());
            if let Ok(chunk) = self.audio.write_chunk_uninit(k) {
                let wrote = chunk.fill_from_iter(std::iter::repeat(0.0f32));
                self.owed -= wrote;
            }
        }
        let fits = self.owed == 0 && self.audio.slots() >= want;
        if fits && let Ok(chunk) = self.audio.write_chunk_uninit(want) {
            let left = main.first();
            let right = main.get(1).or(left);
            let sample = |c: Option<&Vec<f32>>, i: usize| c.and_then(|v| v.get(i)).copied().filter(|x| x.is_finite()).unwrap_or(0.0);
            let it = (0..want).map(|k| if k % 2 == 0 { sample(left, k / 2) } else { sample(right, k / 2) });
            chunk.fill_from_iter(it);
        } else {
            self.owed = self.owed.saturating_add(want);
            self.shared.lost_audio.fetch_add(want as u64, Ordering::Relaxed);
        }
        let frames = u32::try_from(n).unwrap_or(u32::MAX);
        let mut b = block.copied().unwrap_or_default();
        b.frames = frames;
        match self.blocks.push(LiveBlock { block: b, gap: self.gap, rendered: block.is_some() }) {
            Ok(()) => self.gap = 0,
            Err(_) => {
                self.gap = self.gap.saturating_add(n as u64);
                self.shared.lost_blocks.fetch_add(n as u64, Ordering::Relaxed);
            }
        }
        self.shared.frames.fetch_add(n as u64, Ordering::Relaxed);
    }
}

/// How a live recording ended.
#[derive(Debug, Clone, PartialEq)]
pub struct LiveResult {
    pub wav: PathBuf,
    pub log: PathBuf,
    /// Frames in the WAV.
    pub frames: u64,
    pub rate: u32,
    /// Frames of audio recorded as silence because the disk was too slow.
    pub lost_audio: u64,
    /// Frames of the decks' blocks lost (gaps in the log).
    pub lost_blocks: u64,
    /// The first problem writing the files.
    pub error: Option<String>,
}

/// The UI side of a live recording: [`crate::Player::start_live_recording`] makes it, and
/// [`LiveRecording::finish`] (or dropping it) stops it.
pub struct LiveRecording {
    shared: Arc<Shared>,
    notes: Sender<Note>,
    /// Tells the audio thread to let go of its end.
    stop_tx: Option<Box<dyn Fn() + Send>>,
    writer: Option<std::thread::JoinHandle<LiveResult>>,
    pub wav: PathBuf,
    pub log: PathBuf,
    pub rate: u32,
    started: Instant,
}

impl std::fmt::Debug for LiveRecording {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LiveRecording").field("wav", &self.wav).field("log", &self.log).field("rate", &self.rate).finish_non_exhaustive()
    }
}

impl LiveRecording {
    /// Creates both files (never over existing ones), writes the log's header and its tracks,
    /// and starts the writer. Returns the handle and the audio thread's end.
    pub(crate) fn start(plan: LivePlan, rate: u32, xfade: u32) -> Result<(LiveRecording, LiveTap), String> {
        let (plan, (mut wav, log)) = create_pair(plan)?;
        let header = soundcraft_audio_io::wav_float_header(LIVE_CHANNELS, rate, 0).map_err(|e| e.to_string())?;
        wav.write_all(&header).map_err(|e| format!("{}: {e}", plan.wav.display()))?;
        let mut log = BufWriter::new(log);
        let name = plan.wav.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        let head = LogHeader { rate, channels: LIVE_CHANNELS as u16, xfade, wav: name, started: plan.started.clone() };
        let mut text = LogEncoder::header(&head);
        for t in &plan.tracks {
            text.push_str(&LogEncoder::track(t));
        }
        for x in &plan.samples {
            text.push_str(&LogEncoder::sample(x));
        }
        log.write_all(text.as_bytes()).and_then(|()| log.flush()).map_err(|e| format!("{}: {e}", plan.log.display()))?;
        let (audio_tx, audio_rx) = rtrb::RingBuffer::new((rate as usize).max(8_000) * LIVE_CHANNELS * RING_SECONDS);
        let (block_tx, block_rx) = rtrb::RingBuffer::new(BLOCK_RING);
        let shared = Arc::new(Shared::default());
        let (notes, notes_rx) = std::sync::mpsc::channel();
        let w = Writer {
            shared: Arc::clone(&shared),
            audio: audio_rx,
            blocks: block_rx,
            notes: notes_rx,
            wav,
            log,
            enc: LogEncoder::new(rate, xfade),
            rate,
            frames: 0,
            wav_error: None,
            log_error: None,
            gaps: 0,
            flush: plan.flush.max(Duration::from_millis(50)),
        };
        let paths = (plan.wav.clone(), plan.log.clone());
        let writer = std::thread::Builder::new().name("live-mix writer".into()).spawn(move || w.run(paths)).map_err(|e| e.to_string())?;
        let tap = LiveTap { audio: audio_tx, blocks: block_tx, owed: 0, gap: 0, shared: Arc::clone(&shared) };
        Ok((LiveRecording { shared, notes, stop_tx: None, writer: Some(writer), wav: plan.wav, log: plan.log, rate, started: Instant::now() }, tap))
    }

    /// How to tell the audio thread to let go (set by the player that took the tap).
    pub(crate) fn on_stop(&mut self, f: Box<dyn Fn() + Send>) {
        self.stop_tx = Some(f);
    }

    /// A track loaded on a deck while recording, for the log.
    pub fn note_track(&self, t: LiveTrack) {
        let _ = self.notes.send(Note::Track(t));
    }

    /// A sample loaded on a sampler slot while recording, for the log.
    pub fn note_sample(&self, x: LiveSample) {
        let _ = self.notes.send(Note::Sample(x));
    }

    /// Frames recorded so far.
    pub fn frames(&self) -> u64 {
        self.shared.frames.load(Ordering::Relaxed)
    }

    /// Seconds recorded so far (by the audio clock).
    pub fn seconds(&self) -> f64 {
        self.frames() as f64 / f64::from(self.rate.max(1))
    }

    /// Wall-clock time since it started.
    pub fn elapsed(&self) -> Duration {
        self.started.elapsed()
    }

    /// Audio lost to a slow disk so far, in milliseconds.
    pub fn lost_ms(&self) -> u64 {
        let frames = self.shared.lost_audio.load(Ordering::Relaxed) / LIVE_CHANNELS as u64;
        frames.saturating_mul(1000) / u64::from(self.rate.max(1))
    }

    /// The first problem writing the files, once.
    pub fn trouble(&self) -> Option<String> {
        self.shared.failed.lock().unwrap_or_else(PoisonError::into_inner).take()
    }

    /// The writer stopped by itself (the audio engine let go: it was replaced).
    pub fn ended(&self) -> bool {
        self.shared.done.load(Ordering::Relaxed)
    }

    /// Tells the audio thread to stop recording (from its next block); [`LiveRecording::finish`]
    /// then waits for what it recorded to be written.
    pub fn request_stop(&mut self) {
        if let Some(f) = self.stop_tx.take() {
            f();
        }
    }

    /// Stops recording and finishes both files: the WAV's header, the log's `end` line.
    pub fn finish(mut self) -> LiveResult {
        self.stop()
    }

    fn stop(&mut self) -> LiveResult {
        self.request_stop();
        self.shared.stop.store(true, Ordering::Release);
        let fallback = LiveResult {
            wav: self.wav.clone(),
            log: self.log.clone(),
            frames: self.shared.written.load(Ordering::Relaxed),
            rate: self.rate,
            lost_audio: 0,
            lost_blocks: 0,
            error: Some("the live-mix writer stopped unexpectedly".into()),
        };
        self.writer.take().and_then(|w| w.join().ok()).unwrap_or(fallback)
    }
}

impl Drop for LiveRecording {
    fn drop(&mut self) {
        if self.writer.is_some() {
            self.stop();
        }
    }
}

/// Makes both files new: the plan's names, else (one appeared meanwhile) `<name> (2)`… for both.
/// The plan comes back with the names used.
fn create_pair(mut plan: LivePlan) -> Result<(LivePlan, (File, File)), String> {
    let fail = |p: &Path, e: std::io::Error| format!("{}: {e}", p.display());
    let (wav0, log0) = (plan.wav.clone(), plan.log.clone());
    let stem = wav0.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
    let log_name = log0.file_name().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
    let tail = log_name.strip_prefix(&stem).unwrap_or(".djlive.jsonl").to_string();
    let ext = wav0.extension().map(|x| x.to_string_lossy().into_owned()).unwrap_or_else(|| "wav".into());
    if let Some(dir) = wav0.parent() {
        std::fs::create_dir_all(dir).map_err(|e| fail(dir, e))?;
    }
    for k in 1..100u32 {
        let (wav, log) = if k == 1 {
            (wav0.clone(), log0.clone())
        } else {
            (wav0.with_file_name(format!("{stem} ({k}).{ext}")), log0.with_file_name(format!("{stem} ({k}){tail}")))
        };
        let w = match File::create_new(&wav) {
            Ok(f) => f,
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(fail(&wav, e)),
        };
        match File::create_new(&log) {
            Ok(l) => {
                plan.wav = wav;
                plan.log = log;
                return Ok((plan, (w, l)));
            }
            Err(e) => {
                drop(w);
                let _ = std::fs::remove_file(&wav);
                if e.kind() != std::io::ErrorKind::AlreadyExists {
                    return Err(fail(&log, e));
                }
            }
        }
    }
    Err(format!("{}: no free name", wav0.display()))
}

/// The writer thread's state.
struct Writer {
    shared: Arc<Shared>,
    audio: rtrb::Consumer<f32>,
    blocks: rtrb::Consumer<LiveBlock>,
    notes: Receiver<Note>,
    wav: File,
    log: BufWriter<File>,
    enc: LogEncoder,
    rate: u32,
    frames: u64,
    /// The first failure writing the WAV, and the log: one failing never stops the other.
    wav_error: Option<String>,
    log_error: Option<String>,
    /// Frames of lost blocks the log has as gaps.
    gaps: u64,
    flush: Duration,
}

impl Writer {
    fn fail(&mut self, what: &Path, e: impl std::fmt::Display, log: bool) {
        let slot = if log { &mut self.log_error } else { &mut self.wav_error };
        if slot.is_none() {
            let msg = format!("{}: {e}", what.display());
            *self.shared.failed.lock().unwrap_or_else(PoisonError::into_inner) = Some(msg.clone());
            *slot = Some(msg);
        }
    }

    fn header(&mut self, wav: &Path) {
        let h = match soundcraft_audio_io::wav_float_header(LIVE_CHANNELS, self.rate, self.frames) {
            Ok(h) => h,
            Err(e) => return self.fail(wav, e, false),
        };
        if self.wav_error.is_some() {
            return;
        }
        let f = &mut self.wav;
        if let Err(e) = f.seek(SeekFrom::Start(0)).and_then(|_| f.write_all(&h)).and_then(|()| f.seek(SeekFrom::End(0))) {
            self.fail(wav, e, false);
        }
    }

    /// Moves what waits in the rings to the files.
    fn drain(&mut self, text: &mut String, bytes: &mut Vec<u8>, (wav, log): (&Path, &Path)) {
        while let Ok(n) = self.notes.try_recv() {
            match n {
                Note::Track(t) => text.push_str(&LogEncoder::track(&t)),
                Note::Sample(x) => text.push_str(&LogEncoder::sample(&x)),
            }
        }
        while let Ok(b) = self.blocks.pop() {
            if b.gap > 0 {
                self.enc.gap(b.gap, text);
                self.gaps += b.gap;
            }
            if b.rendered {
                self.enc.block(&b.block, text);
            } else {
                self.enc.idle(u64::from(b.block.frames));
            }
        }
        if !text.is_empty() {
            if self.log_error.is_none()
                && let Err(e) = self.log.write_all(text.as_bytes())
            {
                self.fail(log, e, true);
            }
            text.clear();
        }
        let n = self.audio.slots() - self.audio.slots() % LIVE_CHANNELS;
        if n > 0
            && let Ok(chunk) = self.audio.read_chunk(n)
        {
            bytes.clear();
            let (a, b) = chunk.as_slices();
            bytes.extend(a.iter().chain(b.iter()).flat_map(|x| x.to_le_bytes()));
            chunk.commit_all();
            if self.wav_error.is_none() {
                match self.wav.write_all(bytes) {
                    Ok(()) => {
                        self.frames += (n / LIVE_CHANNELS) as u64;
                        self.shared.written.store(self.frames, Ordering::Relaxed);
                    }
                    Err(e) => self.fail(wav, e, false),
                }
            }
        }
    }

    fn run(mut self, (wav, log): (PathBuf, PathBuf)) -> LiveResult {
        let (mut text, mut bytes) = (String::new(), Vec::new());
        let mut flushed = Instant::now();
        let mut stopped_at: Option<Instant> = None;
        loop {
            let stop = self.shared.stop.load(Ordering::Acquire);
            let let_go = self.blocks.is_abandoned() && self.audio.is_abandoned();
            self.drain(&mut text, &mut bytes, (&wav, &log));
            if stop && stopped_at.is_none() {
                stopped_at = Some(Instant::now());
            }
            // Done once the audio thread let go and everything it queued is written (or it never
            // lets go: its engine stalled).
            if (let_go && self.audio.is_empty() && self.blocks.is_empty()) || stopped_at.is_some_and(|t| t.elapsed() >= LET_GO) {
                self.drain(&mut text, &mut bytes, (&wav, &log));
                break;
            }
            if flushed.elapsed() >= self.flush {
                flushed = Instant::now();
                self.header(&wav);
                if self.log_error.is_none()
                    && let Err(e) = self.log.flush()
                {
                    self.fail(&log, e, true);
                }
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let lost_audio = self.shared.lost_audio.load(Ordering::Relaxed) / LIVE_CHANNELS as u64;
        let lost_blocks = self.shared.lost_blocks.load(Ordering::Relaxed);
        // Blocks lost after the last one queued: a gap to the end, so the log ends where the WAV does.
        let mut end = String::new();
        if lost_blocks > self.gaps {
            self.enc.gap(lost_blocks - self.gaps, &mut end);
        }
        end.push_str(&self.enc.end(lost_audio, lost_blocks));
        self.header(&wav);
        if self.log_error.is_none()
            && let Err(e) = self.log.write_all(end.as_bytes()).and_then(|()| self.log.flush())
        {
            self.fail(&log, e, true);
        }
        let _ = self.wav.sync_all();
        let _ = self.log.get_ref().sync_all();
        self.shared.done.store(true, Ordering::Release);
        LiveResult { wav, log, frames: self.frames, rate: self.rate, lost_audio, lost_blocks, error: self.wav_error.or(self.log_error) }
    }
}
