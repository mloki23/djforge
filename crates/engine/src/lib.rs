//! The SoundCraft command engine.
//!
//! Every user-visible action is a registered command ([`cmd::CommandSpec`]): menus, shortcuts, the
//! CLI, the JSON control channel and MCP all dispatch the same commands by id with JSON params.
//! The engine owns the [`Session`] behind an `Arc` (copy-on-write), so undo snapshots are cheap.
#![deny(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::unimplemented, clippy::todo, clippy::unreachable)]

pub mod autosave;
pub mod catalog;
pub mod catalog_more;
pub mod clip_group_file;
pub mod cmd;
pub mod demo;
pub mod edit;
pub mod file_access;
pub mod inspect;
pub mod io;
pub mod score;
pub mod settings;

use serde_json::{Value, json};
use soundcraft_model::{Clip, Session, TrackId, ZoomState};
use soundcraft_time::Samples;
use std::cell::Cell;
use std::sync::Arc;

pub use cmd::{CommandInfo, CommandSpec, LibraryQuery, command_specs, find_command};
pub use soundcraft_model as model;
pub use soundcraft_model::APP_NAME;

/// Shuts the third-party plugin hosts down, running the module exit of every plugin binary they
/// loaded. Call it at the end of `main`, once every plugin instance (mixer, player) is gone: a
/// plugin that has been used can crash when its module exit only runs from an exit handler.
pub fn shutdown_plugin_hosts() {
    soundcraft_vst3_host::shutdown();
}

#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum EngineError {
    #[error("unknown command `{0}`")]
    UnknownCommand(String),
    #[error("`{0}` is not available: {1}")]
    Disabled(String, String),
    #[error("bad parameters for `{0}`: {1}")]
    BadParams(String, String),
    #[error("{0}")]
    NotFound(String),
    #[error("{0}")]
    Io(String),
    #[error("unsupported: {0}")]
    Unsupported(String),
    #[error("internal error in `{0}`: {1}")]
    Internal(String, String),
    /// Refused because it would replace something (a clip, a slot or a file); the same command
    /// with `replace: true` goes ahead. Reads as `BadParams` does, so callers that only show the
    /// text see no difference.
    #[error("bad parameters for `{cmd}`: {msg}")]
    WouldReplace { cmd: String, msg: String },
}

pub type Result<T> = std::result::Result<T, EngineError>;

/// Requests for the transport/audio engine, drained by the host app each frame.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub enum TransportRequest {
    /// Stop the old session's transport without applying stop-time edits to the new document.
    ResetSession,
    Play,
    Stop,
    TogglePlay,
    Record,
    Locate(Samples),
    PlaySelection,
    Pause,
    HalfSpeed,
    Scrub(Samples),
    AllNotesOff,
    /// A Session view launch or stop, for the host to place on the next quantise boundary.
    Live(LiveRequest),
    /// A live deck or DJ mixer command (see `deck.*`), for the host's audio engine as it is.
    Deck(DeckRequest),
    /// Start or stop recording the live mix (see `decks.record`).
    LiveRecord(cmd::deck_record::LiveRecordRequest),
}

/// A live deck command for the host's audio engine ([`soundcraft_mix::DeckCmd`]). Serialised as
/// its debug text (the mixer type has no serde).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DeckRequest(pub soundcraft_mix::DeckCmd);

impl serde::Serialize for DeckRequest {
    fn serialize<S: serde::Serializer>(&self, s: S) -> std::result::Result<S::Ok, S::Error> {
        s.serialize_str(&format!("{:?}", self.0))
    }
}

/// A Session view launch or stop (see `live.launch`). The host turns it into the audio engine's
/// commands at the boundary [`cmd::live_next_boundary`] gives, with [`cmd::live_cmds`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
pub enum LiveRequest {
    Launch {
        column: usize,
        slot: usize,
    },
    Stop {
        column: usize,
    },
    StopAll,
    Scene {
        row: usize,
    },
    /// Record the live MIDI played through column `column`'s instrument into slot `slot` for
    /// `bars` bars from the next boundary (see `live.record_slot`); the host writes it with
    /// `live.slot_from_take` and launches it where the recording ends.
    RecordSlot {
        column: usize,
        slot: usize,
        bars: u32,
        replace: bool,
    },
}

/// What a Live column plays and has queued, as the host's audio engine last reported it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize)]
pub struct LiveStatus {
    /// The row playing and the sample it started at.
    pub playing: Option<(usize, Samples)>,
    /// A launch (`Some(row)`) or stop (`None`) waiting for its sample.
    pub queued: Option<(Option<usize>, Samples)>,
    /// The sample the playing loop's phase counts from (its launch beat). Transport wraps and
    /// locates move `playing`'s start with the audio but not this.
    pub origin: Samples,
}

/// Snapshot of the transport reported back by the host (playback position etc.).
#[derive(Debug, Clone, Copy, PartialEq, Default, serde::Serialize)]
pub struct TransportStatus {
    pub playing: bool,
    pub recording: bool,
    pub position: Samples,
}

/// Clipboard contents: per-track clip copies relative to the copied range start.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Clipboard {
    pub length: Samples,
    pub tracks: Vec<Vec<Clip>>,
    pub automation: Vec<Vec<soundcraft_model::AutomationLane>>,
    /// Copy Special › Clip Gain: per track, (offset from the copied range start, dB) breakpoints.
    pub clip_gain: Vec<Vec<(Samples, f32)>>,
    /// Copy Special › Clip Effects: clip-effect settings (`param` → value) of the first copied clip.
    pub clip_effects: Vec<(String, f64)>,
    /// Markers inside the copied range (starts relative to it), for Paste Special › Merge Markers.
    pub markers: Vec<soundcraft_model::MemoryLocation>,
    /// How far the copied range started after a grid line; Relative Grid pastes keep it.
    pub grid_offset: Samples,
    /// Copy Special › Automation: pasting it leaves the clips alone, in Shuffle mode too.
    pub automation_only: bool,
}

impl Clipboard {
    /// An empty clipboard for material copied from `range`.
    pub fn of_range(s: &Session, range: soundcraft_time::Range) -> Clipboard {
        let line = s.edit.grid.line_at_or_before(range.start, s.sample_rate, &s.tempo, s.frame_rate);
        Clipboard { length: range.len(), grid_offset: range.start.saturating_sub(line), ..Clipboard::default() }
    }
}

#[derive(Debug, Clone)]
struct HistoryEntry {
    label: String,
    doc: Arc<Session>,
}

/// Engine state: the document, history, clipboard and transport plumbing.
pub struct Engine {
    doc: Arc<Session>,
    undo: Vec<HistoryEntry>,
    redo: Vec<HistoryEntry>,
    pub history_limit: usize,
    pub clipboard: Clipboard,
    pub transport_requests: Vec<TransportRequest>,
    pub transport: TransportStatus,
    /// True while the host has an audio engine that carries out Session view launches (the app
    /// sets it; headless sessions have none, and launches are refused).
    pub live_audio: bool,
    /// What each Live column plays, as the host's audio engine last reported it.
    pub live_status: [LiveStatus; soundcraft_model::MAX_LIVE_COLUMNS],
    /// Command journal (id, params) for macro recording / agents.
    pub journal: Vec<(String, Value)>,
    /// Path of the session file, if saved.
    pub path: Option<String>,
    /// Revision counter; bumps on every document change but zoom/scroll (UI caches key on it).
    pub revision: u64,
    dirty: bool,
    /// The document as last opened or saved, for `is_dirty`.
    saved: Arc<Session>,
    /// `is_dirty` as of a revision.
    dirty_at: Cell<(u64, bool)>,
    /// Gesture key for undo coalescing (see `execute_merged`).
    merge_key: Option<String>,
    /// The key every merged gesture takes while held (see `hold_merge`).
    merge_hold: Option<String>,
    /// An open undo group: its label and the document before it (see `begin_undo_group`).
    undo_group: Option<(String, Arc<Session>)>,
    /// How many `begin_undo_group`s the open group has had (nested ones join it).
    undo_depth: u32,
    /// Messages for the UI status line / agents.
    pub messages: Vec<String>,
    /// The edit selection (range, tracks) before the last change, for Restore Last Selection.
    /// Kept out of the document so selecting never marks the session modified.
    pub last_selection: Option<(soundcraft_time::Range, Vec<TrackId>)>,
    /// The stem cache and Demucs runner splits use: none until the app sets them up
    /// ([`Engine::set_stems`]), so nothing (no test, no hostile command) reaches a real cache.
    stems: Option<cmd::stems::StemSetup>,
    /// What exports a set to Mixxx: none until the app sets it up ([`Engine::set_mixxx_runner`]),
    /// so no test reaches Mixxx's library.
    mixxx: Option<cmd::MixxxRunner>,
    /// The ffmpeg `dj.export_set` makes stem files with: `None` for `DJFORGE_FFMPEG` or the PATH's.
    ffmpeg: Option<std::path::PathBuf>,
    /// What analyses a file loaded into a Session view slot: none until the app sets it up
    /// ([`Engine::set_analyse`]), so no test runs mixforge's sidecar.
    analyse: Option<cmd::PrepAnalyse>,
    /// What the live decks play, as the host's audio engine last reported it.
    pub deck_status: soundcraft_mix::DecksState,
    /// Where the host's audio device plays the decks' headphone output ("outputs 3-4", "split"),
    /// or `None` without one; the host sets it, `decks.state` reports it.
    pub headphone_output: Option<String>,
    /// The track each deck was last given (`deck.load`), for `decks.state`.
    pub deck_tracks: [Option<Arc<soundcraft_mix::DeckTrack>>; 2],
    /// Tracks loaded for the decks, prepared off the UI thread, for the host to hand to its
    /// audio engine (drained by the host each frame).
    pub deck_loads: Vec<(soundcraft_mix::DeckId, Box<soundcraft_mix::PreparedDeck>)>,
    /// `deck.load`s still decoding and analysing on their own threads.
    deck_jobs: Vec<cmd::decks::DeckLoadJob>,
    /// Per deck, the last `deck.load` issued (the last issued wins).
    deck_generation: [u64; 2],
    /// Per deck, the load handed to the host for `deck_tracks`, and whether its audio engine
    /// has reported it (after which a report without it means the deck lost it).
    deck_loaded: [u64; 2],
    deck_seen: [bool; 2],
    /// mixforge's library and the browser's folders: none until the app sets them up
    /// ([`Engine::set_library`]), so no test reads the real library.
    pub(crate) library: cmd::library::LibraryState,
    /// Background jobs (`job.*`): work that takes a while, off the UI thread.
    pub(crate) jobs: cmd::jobs::Jobs,
    /// What runs mixforge's suggestions, planner and analysis for agents: none until the app
    /// sets it up ([`Engine::set_agent`]), so no test runs mixforge.
    pub(crate) agent: Option<cmd::AgentRunner>,
    /// Where the hot cues the user sets are kept per track: none until the app sets it up
    /// ([`Engine::set_hotcue_store`]), so no test writes the app's.
    hotcues: Option<std::path::PathBuf>,
    /// Per deck, what its track's hot cues are kept under, and the rate it was decoded at.
    deck_files: [Option<(cmd::hotcues::TrackId, f64)>; 2],
    /// Hot cues set or cleared on the decks, waiting to be reported where they landed.
    pub(crate) hotcue_edits: Vec<cmd::hotcues::PendingCue>,
    /// Each deck's section sequence ([`cmd::deck_seq`]).
    pub deck_seq: [cmd::deck_seq::Sequence; 2],
    /// Where the decks find split tracks' stems (`None`: they load without).
    pub(crate) deck_stem_cache: Option<std::path::PathBuf>,
    /// Where the library browser's track previews are kept (`library_preview`).
    pub(crate) preview_cache: Option<std::path::PathBuf>,
    /// djforge's own beat grids ([`cmd::grids`]); none: the decks don't make grids of their own.
    pub(crate) grid_cache: Option<(std::path::PathBuf, bool)>,
    /// What a stopped deck's Play starts on while the other plays (quantise on): free, beat,
    /// bar or phrase.
    pub play_start: String,
    /// The last hot cue edit's number.
    pub(crate) hotcue_seq: u64,
    /// Recording the live mix (`decks.record`).
    pub live_rec: cmd::deck_record::LiveRec,
    /// The decks' sampler (`sampler.*`): what its slots hold and loads under way.
    pub sampler: cmd::deck_sampler::SamplerSide,
}

impl Default for Engine {
    fn default() -> Self {
        Engine::new(Session::default())
    }
}

impl Engine {
    pub fn new(mut session: Session) -> Self {
        install_panic_hook();
        // Recorded as part of what was loaded, so the engine starts clean.
        cmd::dj::record_locks(&mut session);
        let doc = Arc::new(session);
        Engine {
            saved: Arc::clone(&doc),
            doc,
            undo: Vec::new(),
            redo: Vec::new(),
            history_limit: 200,
            clipboard: Clipboard::default(),
            transport_requests: Vec::new(),
            transport: TransportStatus::default(),
            live_audio: false,
            live_status: Default::default(),
            journal: Vec::new(),
            path: None,
            revision: 1,
            dirty: false,
            dirty_at: Cell::new((0, false)),
            merge_key: None,
            merge_hold: None,
            undo_group: None,
            undo_depth: 0,
            messages: Vec::new(),
            last_selection: None,
            stems: None,
            mixxx: None,
            ffmpeg: None,
            analyse: None,
            deck_status: Default::default(),
            headphone_output: None,
            deck_tracks: [None, None],
            deck_loads: Vec::new(),
            deck_jobs: Vec::new(),
            deck_generation: [0; 2],
            deck_loaded: [0; 2],
            deck_seen: [false; 2],
            library: Default::default(),
            jobs: Default::default(),
            agent: None,
            hotcues: None,
            deck_files: [None, None],
            hotcue_edits: Vec::new(),
            deck_seq: Default::default(),
            deck_stem_cache: None,
            preview_cache: None,
            grid_cache: None,
            play_start: "bar".into(),
            hotcue_seq: 0,
            live_rec: Default::default(),
            sampler: Default::default(),
        }
    }

    /// Finishes the `deck.load`s whose files are ready: each deck's track goes to `deck_tracks`
    /// and its prepared deck to `deck_loads` (for the host). Returns what each finished load
    /// reports (or its error), and also posts it to `messages`. Call once a frame.
    pub fn poll_deck_loads(&mut self) -> Vec<Result<Value>> {
        let mut out = Vec::new();
        let mut i = 0;
        while i < self.deck_jobs.len() {
            if !self.deck_jobs.get(i).is_some_and(cmd::decks::DeckLoadJob::finished) {
                i += 1;
                continue;
            }
            let job = self.deck_jobs.remove(i);
            if job.superseded(self) {
                // A later load for its deck was issued: this one is dropped unheard.
                continue;
            }
            let r = job.finish(self);
            match &r {
                Ok(v) => self.messages.push(format!(
                    "Deck {}: loaded {}",
                    v["deck"].as_str().unwrap_or("?").to_uppercase(),
                    v["title"].as_str().unwrap_or("")
                )),
                Err(err) => self.messages.push(format!("Deck load failed: {err}")),
            }
            out.push(r);
        }
        out
    }

    /// The host's audio engine reports what the decks play. A deck that no longer holds the
    /// track `deck_tracks` names (its engine was replaced) is forgotten, so `decks.state` never
    /// describes a track the audio thread lacks.
    ///
    /// A hot cue set or cleared with `deck.hotcue` is kept for the track (see
    /// [`Engine::set_hotcue_store`]) once a report says the deck applied it (its `hot_seq`), as
    /// the slot shows then (a set cue snaps to the beat on the audio thread). Edits wait as long
    /// as the deck holds the load they were made on. Nothing else a report shows is kept.
    pub fn set_deck_status(&mut self, status: soundcraft_mix::DecksState) {
        for (i, d) in status.decks.iter().enumerate() {
            let (Some(loaded), Some(seen)) = (self.deck_loaded.get(i).copied(), self.deck_seen.get_mut(i)) else { continue };
            if loaded == 0 {
                continue;
            }
            if d.load == loaded {
                *seen = true;
            } else if *seen {
                *seen = false;
                if let Some(t) = self.deck_tracks.get_mut(i) {
                    *t = None;
                }
                if let Some(l) = self.deck_loaded.get_mut(i) {
                    *l = 0;
                }
            }
        }
        self.deck_status = status;
        // Edits of loads the decks no longer hold go; those that landed are kept.
        let loaded = self.deck_loaded;
        let mut landed = Vec::new();
        self.hotcue_edits.retain_mut(|edit| {
            if loaded.get(edit.deck).copied() != Some(edit.load) {
                return false;
            }
            let Some(d) = status.decks.get(edit.deck).filter(|d| d.load == edit.load) else { return true };
            match edit.landed(&d.hot, d.hot_seq) {
                Some(cue) => {
                    landed.push((edit.deck, edit.slot, cue));
                    false
                }
                None => true,
            }
        });
        for (deck, slot, cue) in landed {
            self.keep_hot_cue(deck, slot, cue);
        }
        cmd::deck_seq::poll(self);
    }

    /// Keeps hot cue `slot` of deck `deck`'s track (source samples, `None`: cleared).
    fn keep_hot_cue(&mut self, deck: usize, slot: usize, cue: Option<f64>) {
        let (Some(store), Some(Some((id, rate)))) = (self.hotcues.clone(), self.deck_files.get(deck).cloned()) else { return };
        if let Err(err) = cmd::hotcues::save(&store, &id, &[(slot, cue.map(|s| s / rate.max(1.0)))]) {
            log::warn!("hot cue not kept: {err}");
            self.messages.push(format!("Hot cue not kept: {err}"));
        }
    }

    /// The hot cues the user sets or clears on the decks are kept per track in `store` (a JSON
    /// file) and come back when the track is loaded again. Only the app's entry points call this,
    /// with a file in its settings folder; tests give a temporary one.
    pub fn set_hotcue_store(&mut self, store: std::path::PathBuf) {
        self.hotcues = Some(store);
    }

    /// A load was handed on for deck `deck` (see [`Engine::set_deck_status`]).
    pub(crate) fn note_deck_load(&mut self, deck: soundcraft_mix::DeckId, load: u64) {
        if let (Some(l), Some(s)) = (self.deck_loaded.get_mut(deck.index()), self.deck_seen.get_mut(deck.index())) {
            (*l, *s) = (load, false);
        }
    }

    /// True while a `deck.load` is still reading its file.
    pub fn deck_loading(&self) -> bool {
        !self.deck_jobs.is_empty()
    }

    /// True while a `deck.load` for `deck` is still reading its file.
    pub fn deck_loading_on(&self, deck: soundcraft_mix::DeckId) -> bool {
        self.deck_jobs.iter().any(|j| j.on(deck))
    }

    /// Splits into stems go into `cache` through `runner`, and sessions may read stems from
    /// `cache` (a known stem cache). Only the app's entry points call this, with
    /// `StemCache::at_default()`; tests give a temporary cache.
    pub fn set_stems(&mut self, cache: cmd::stems::StemCache, runner: cmd::stems::StemRunner) {
        cmd::stems::use_root(cache.root());
        self.stems = Some(cmd::stems::StemSetup { cache, runner });
    }

    /// `dj.export_set` writes the set into Mixxx's library through `runner`. Only the app's entry
    /// points call this, with [`cmd::mixforge_mixxx_runner`]; tests give a fake.
    pub fn set_mixxx_runner(&mut self, runner: cmd::MixxxRunner) {
        self.mixxx = Some(runner);
    }

    /// `library.*` lists, and `deck.load` grids files from, mixforge's library at `db` (only ever
    /// read). Only the app's entry points call this, with [`cmd::mixforge_library_db`]; tests give
    /// a library they built in a temporary folder.
    pub fn set_library(&mut self, db: std::path::PathBuf) {
        self.library.set_db(db);
    }

    /// The library browser's roots: the Music folder `music`, and the folders added, kept in
    /// `prefs` (read now; `None` keeps them for this run only).
    pub fn set_library_folders(&mut self, music: Option<std::path::PathBuf>, prefs: Option<std::path::PathBuf>) {
        self.library.set_folders(music, prefs);
    }

    /// mixforge's library database, when set up.
    pub fn library_db(&self) -> Option<&std::path::Path> {
        self.library.db()
    }

    /// `library.*` and `deck.load` take each track's key and energy from Mixed In Key's library
    /// at `db` (`MIKStore.db`, only ever read, from a copy). Only the app's entry points call
    /// this, with [`cmd::mik_library_db`]; tests give one they built in a temporary folder.
    pub fn set_mik_library(&mut self, db: std::path::PathBuf) {
        self.library.set_mik(db);
    }

    /// Takes a finished read of the libraries and starts another when their files changed (and
    /// then stood still a moment: mixforge may be writing). Reads run off the UI thread; listings
    /// meanwhile give the last read's rows. Call once a frame.
    pub fn poll_library(&mut self) {
        self.library.refresh(false);
    }

    /// True while the libraries are being read.
    pub fn library_loading(&self) -> bool {
        self.library.loading()
    }

    /// `library.suggest`, `dj.plan_set` and `library.analyze` run mixforge through `agent`. Only
    /// the app's entry points call this, with [`cmd::mixforge_agent`]; tests give a fake.
    pub fn set_agent(&mut self, agent: cmd::AgentRunner) {
        self.agent = Some(agent);
    }

    /// `live.slot_from_file` grids files through `analyse`. Only the app's entry points call this,
    /// with [`cmd::prep_mixforge_analysis`]; tests give a fake.
    pub fn set_analyse(&mut self, analyse: cmd::PrepAnalyse) {
        self.analyse = Some(analyse);
    }

    /// What analyses files for this engine, if set up.
    pub fn analyse(&self) -> Option<&cmd::PrepAnalyse> {
        self.analyse.as_ref()
    }

    /// `dj.export_set` makes stem files with the ffmpeg at `path` instead of `DJFORGE_FFMPEG` or
    /// the PATH's (tests point it at one that is missing).
    pub fn set_ffmpeg(&mut self, path: std::path::PathBuf) {
        self.ffmpeg = Some(path);
    }

    /// The ffmpeg set with [`Engine::set_ffmpeg`], if any.
    pub fn ffmpeg(&self) -> Option<&std::path::Path> {
        self.ffmpeg.as_deref()
    }

    /// What exports a set to Mixxx for this engine, if set up.
    pub fn mixxx_runner(&self) -> Option<&cmd::MixxxRunner> {
        self.mixxx.as_ref()
    }

    /// The stem cache and runner set up for this engine, if any.
    pub fn stems(&self) -> Option<&cmd::stems::StemSetup> {
        self.stems.as_ref()
    }

    pub fn session(&self) -> &Session {
        &self.doc
    }

    pub fn session_arc(&self) -> Arc<Session> {
        Arc::clone(&self.doc)
    }

    /// Mutable access (copy-on-write). Callers outside commands should prefer `execute`.
    pub fn session_mut(&mut self) -> &mut Session {
        self.revision = self.revision.wrapping_add(1);
        self.dirty = true;
        Arc::make_mut(&mut self.doc)
    }

    /// Like `session_mut`, for `edit.zoom` only and without bumping `revision`.
    pub fn zoom_mut(&mut self) -> &mut ZoomState {
        self.dirty = true;
        &mut Arc::make_mut(&mut self.doc).edit.zoom
    }

    /// Replace the whole document (open / new); clears history.
    pub fn replace_session(&mut self, mut s: Session) {
        // Recorded as part of what was loaded, so the document starts clean.
        cmd::dj::record_locks(&mut s);
        self.transport = TransportStatus { position: s.edit.selection.start.max(0), ..TransportStatus::default() };
        self.live_status = Default::default();
        self.transport_requests.clear();
        self.transport_requests.push(TransportRequest::ResetSession);
        self.doc = Arc::new(s);
        self.saved = Arc::clone(&self.doc);
        self.undo.clear();
        self.redo.clear();
        self.undo_group = None;
        self.undo_depth = 0;
        self.last_selection = None;
        // Copied clips name the old session's sources and clips.
        self.clipboard = Clipboard::default();
        self.revision = self.revision.wrapping_add(1);
        self.dirty = false;
    }

    /// Marks the document as never saved: unsaved changes, so closing it asks to save it (a
    /// session built rather than opened).
    pub(crate) fn mark_unsaved(&mut self) {
        self.saved = Arc::new(Session::default());
        self.dirty = true;
        self.revision = self.revision.wrapping_add(1);
    }

    /// Whether the document changed since it was opened or saved. Selecting, locating and zooming
    /// don't count, and undoing back to the saved state makes it clean again.
    pub fn is_dirty(&self) -> bool {
        if !self.dirty {
            return false;
        }
        let (rev, dirty) = self.dirty_at.get();
        if rev == self.revision {
            return dirty;
        }
        let dirty = !same_document(&self.saved, &self.doc);
        self.dirty_at.set((self.revision, dirty));
        dirty
    }
    pub fn mark_clean(&mut self) {
        self.dirty = false;
        self.saved = Arc::clone(&self.doc);
    }

    pub fn can_undo(&self) -> bool {
        !self.undo.is_empty()
    }
    pub fn can_redo(&self) -> bool {
        !self.redo.is_empty()
    }
    pub fn undo_label(&self) -> Option<&str> {
        self.undo.last().map(|h| h.label.as_str())
    }
    pub fn redo_label(&self) -> Option<&str> {
        self.redo.last().map(|h| h.label.as_str())
    }
    pub fn undo_history(&self) -> Vec<String> {
        self.undo.iter().map(|h| h.label.clone()).collect()
    }

    /// Opens an undo group labelled `label`: until [`Engine::commit_undo_group`], the commands
    /// run push no undo steps of their own (merged gestures and held merges included), and the
    /// commit pushes one step for everything they changed. It ends any merged gesture, so
    /// nothing before it merges in. A group opened inside an open one joins it (its label is
    /// the outer one's); the outermost commit closes it.
    pub fn begin_undo_group(&mut self, label: &str) {
        self.merge_key = None;
        if self.undo_group.is_none() {
            self.undo_group = Some((label.to_string(), Arc::clone(&self.doc)));
            self.undo_depth = 0;
        }
        self.undo_depth = self.undo_depth.saturating_add(1);
    }

    /// Closes the open undo group (the outermost of nested ones): one step for what changed
    /// since it opened (none if nothing did). It ends any merged gesture, so what comes after
    /// never merges into the group's step. Undo and redo close it first. Returns whether this
    /// commit pushed a step (false for an inner commit, or when nothing changed): a caller
    /// rolling the group back undoes exactly that step, however full the history is.
    pub fn commit_undo_group(&mut self) -> bool {
        self.undo_depth = self.undo_depth.saturating_sub(1);
        self.undo_depth == 0 && self.close_undo_group()
    }

    /// Closes the open undo group whatever its nesting; whether it pushed a step.
    fn close_undo_group(&mut self) -> bool {
        self.undo_depth = 0;
        self.merge_key = None;
        match self.undo_group.take() {
            Some((label, before)) if !Arc::ptr_eq(&before, &self.doc) => {
                self.push_undo(&label, before);
                true
            }
            _ => false,
        }
    }

    /// Whether an undo group is open.
    pub fn in_undo_group(&self) -> bool {
        self.undo_group.is_some()
    }

    pub fn undo(&mut self) -> bool {
        self.close_undo_group();
        let Some(h) = self.undo.pop() else { return false };
        let cur = std::mem::replace(&mut self.doc, h.doc);
        self.keep_edit_mode(&cur);
        self.redo.push(HistoryEntry { label: h.label, doc: cur });
        self.revision = self.revision.wrapping_add(1);
        self.dirty = true;
        true
    }

    pub fn redo(&mut self) -> bool {
        self.close_undo_group();
        let Some(h) = self.redo.pop() else { return false };
        let cur = std::mem::replace(&mut self.doc, h.doc);
        self.keep_edit_mode(&cur);
        self.undo.push(HistoryEntry { label: h.label, doc: cur });
        self.revision = self.revision.wrapping_add(1);
        self.dirty = true;
        true
    }

    /// Undo and Redo never change the Edit mode or its settings (Shuffle Lock above all).
    fn keep_edit_mode(&mut self, from: &Session) {
        use edit::{RELATIVE_GRID, SHUFFLE_LOCK, SNAP_TO_GRID};
        let flags = [SNAP_TO_GRID, SHUFFLE_LOCK, RELATIVE_GRID];
        let ed = &self.doc.edit;
        if ed.edit_mode != from.edit.edit_mode || flags.iter().any(|f| ed.flag(f) != from.edit.flag(f)) {
            let ed = &mut Arc::make_mut(&mut self.doc).edit;
            ed.edit_mode = from.edit.edit_mode;
            for f in flags {
                ed.set_flag(f, from.edit.flag(f));
            }
        }
    }

    /// Record an undo point manually (for interactive gestures committed by the UI). While an
    /// undo group is open the change joins it instead: the group's commit is its step.
    pub fn push_undo(&mut self, label: &str, before: Arc<Session>) {
        if Arc::ptr_eq(&before, &self.doc) || self.undo_group.is_some() {
            return;
        }
        self.undo.push(HistoryEntry { label: label.to_string(), doc: before });
        self.redo.clear();
        if self.undo.len() > self.history_limit {
            let excess = self.undo.len() - self.history_limit;
            self.undo.drain(..excess);
        }
    }

    /// Whether command `id` must wait for the take being recorded: nothing may replace the
    /// session or quit under it.
    pub fn blocked_while_recording(&self, id: &str) -> bool {
        self.transport.recording && matches!(id, "session.new" | "session.open" | "session.close" | "session.revert" | "app.quit")
    }

    /// Run a command by id. Never panics: escaped panics become `EngineError::Internal` and the
    /// document is restored.
    pub fn execute(&mut self, id: &str, params: &Value) -> Result<Value> {
        let spec = find_command(id).ok_or_else(|| EngineError::UnknownCommand(id.to_string()))?;
        if self.blocked_while_recording(id) {
            return Err(EngineError::Disabled(id.to_string(), "stop recording first".into()));
        }
        // Another session may have another sample rate, which takes the decks' tracks away.
        if matches!(id, "session.new" | "session.open" | "session.close" | "session.revert") && self.deck_status.decks.iter().any(|d| d.playing) {
            return Err(EngineError::Disabled(id.to_string(), "pause the decks first: another session may change the sample rate".into()));
        }
        if let Err(reason) = (spec.enabled)(self) {
            // A call that names its targets (tracks, clips, a range) does not need a selection;
            // the command itself validates them.
            let names_targets = ["track", "tracks", "clip", "clips", "sources", "start", "end", "at"].iter().any(|k| params.get(k).is_some());
            if !names_targets {
                return Err(EngineError::Disabled(id.to_string(), reason));
            }
        }
        if spec.view {
            return self.execute_view(spec, params);
        }
        let before = Arc::clone(&self.doc);
        let rev = self.revision;
        let dirty = self.dirty;
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| (spec.run)(self, params)));
        let result = match result {
            Ok(r) => r,
            Err(p) => {
                self.doc = before;
                self.revision = rev.wrapping_add(1);
                self.dirty = dirty;
                return Err(EngineError::Internal(id.to_string(), panic_message(&*p)));
            }
        };
        if !Arc::ptr_eq(&before, &self.doc) {
            // Only a change to the document ends a gesture, so Stop doesn't split the pass it ends.
            self.merge_key = None;
        }
        match result {
            Ok(v) => {
                if !Arc::ptr_eq(&before, &self.doc) {
                    // Beat-locked clips follow the edit; the document is touched only if one moves.
                    let relocks = cmd::dj::relocks(&self.doc, &before.tempo, before.sample_rate);
                    if !relocks.is_empty() {
                        cmd::dj::apply_relocks(self.session_mut(), &relocks);
                    }
                    // Transitions note a tempo change, and hand edits of what their recipes wrote.
                    if !cmd::dj::recipe::WRITERS.contains(&id) {
                        let marks = cmd::dj::recipe::marks(&self.doc);
                        if !marks.is_empty() {
                            cmd::dj::recipe::apply_marks(self.session_mut(), &marks);
                        }
                    }
                }
                // Copied parts of beat-locked clips remember which part they are before any later
                // tempo change.
                cmd::dj::settle_clipboard(&mut self.clipboard, &self.doc);
                cmd::remember_selection(self, &before);
                if spec.undoable && !Arc::ptr_eq(&before, &self.doc) && self.undo_group.is_none() {
                    self.push_undo(spec.label, before);
                }
                if spec.journal {
                    self.journal.push((id.to_string(), params.clone()));
                }
                Ok(v)
            }
            Err(e) => {
                // Commands must not leave half-applied edits behind.
                if !Arc::ptr_eq(&before, &self.doc) {
                    self.doc = before;
                    self.revision = self.revision.wrapping_add(1);
                    self.dirty = dirty;
                }
                Err(e)
            }
        }
    }

    fn execute_view(&mut self, spec: &CommandSpec, params: &Value) -> Result<Value> {
        let zoom = self.doc.edit.zoom;
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| (spec.run)(self, params)))
            .unwrap_or_else(|p| Err(EngineError::Internal(spec.id.to_string(), panic_message(&*p))));
        if result.is_err() && self.doc.edit.zoom != zoom {
            Arc::make_mut(&mut self.doc).edit.zoom = zoom;
        }
        result
    }

    /// Execute as part of a continuous gesture (fader drag, knob turn, slider): consecutive calls
    /// with the same `key` collapse into a single undo step.
    pub fn execute_merged(&mut self, id: &str, params: &Value, key: &str) -> Result<Value> {
        let key = self.merge_hold.clone().unwrap_or_else(|| key.to_string());
        let continuing = self.merge_key.as_ref() == Some(&key);
        let before_len = self.undo.len();
        let r = self.execute(id, params)?;
        if continuing && self.undo.len() == before_len + 1 && before_len > 0 {
            // Drop the step just pushed; the earlier one still holds the pre-gesture document.
            self.undo.pop();
        }
        self.merge_key = Some(key);
        Ok(r)
    }

    /// While `key` is held, every `execute_merged` gesture takes it instead of its own, so they
    /// all join one undo step (an automation pass and whatever is dragged during it).
    pub fn hold_merge(&mut self, key: Option<&str>) {
        if self.merge_hold.as_deref() != key {
            self.merge_hold = key.map(str::to_string);
        }
    }

    /// The key of the gesture `execute_merged` is merging into now (`None`: none).
    pub fn merge_key(&self) -> Option<&str> {
        self.merge_key.as_deref()
    }

    /// End a gesture started with `execute_merged`.
    pub fn end_merge(&mut self) {
        self.merge_key = None;
    }

    /// Convenience: execute with `{}` params.
    pub fn run(&mut self, id: &str) -> Result<Value> {
        self.execute(id, &json!({}))
    }

    pub fn message(&mut self, m: impl Into<String>) {
        let m = m.into();
        log::info!("{m}");
        self.messages.push(m);
        if self.messages.len() > 100 {
            self.messages.remove(0);
        }
    }

    /// Tracks targeted by an edit: the selected tracks, or all tracks with playlists if none.
    pub fn target_tracks(&self) -> Vec<TrackId> {
        let s = self.session();
        if s.edit.selected_tracks.is_empty() {
            Vec::new()
        } else {
            s.tracks.iter().filter(|t| s.edit.selected_tracks.contains(&t.id)).map(|t| t.id).collect()
        }
    }
}

/// Equal apart from what changes without editing: the selection, the playhead and the zoom.
fn same_document(saved: &Session, doc: &Session) -> bool {
    let mut doc = doc.clone();
    let (from, to) = (&saved.edit, &mut doc.edit);
    to.selection = from.selection;
    to.timeline_selection = from.timeline_selection;
    to.selected_tracks.clone_from(&from.selected_tracks);
    to.selected_clips.clone_from(&from.selected_clips);
    to.playhead = from.playhead;
    to.zoom = from.zoom;
    *saved == doc
}

fn install_panic_hook() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        let prev = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            log::error!("panic: {info}\n{}", std::backtrace::Backtrace::force_capture());
            prev(info);
        }));
    });
}

pub(crate) fn panic_message(p: &(dyn std::any::Any + Send)) -> String {
    p.downcast_ref::<&str>().map(|s| s.to_string()).or_else(|| p.downcast_ref::<String>().cloned()).unwrap_or_else(|| "panic".into())
}

#[cfg(test)]
mod merge_tests {
    use super::*;

    #[test]
    fn merged_gesture_is_one_undo_step() {
        let mut e = Engine::default();
        let t = e.session_mut().add_track(soundcraft_model::TrackKind::Audio, soundcraft_model::ChannelFormat::Mono, None);
        for db in [-1.0, -2.0, -3.0, -4.0] {
            e.execute_merged("mix.volume", &json!({"track": t.0, "db": db}), "fader").unwrap();
        }
        e.end_merge();
        assert_eq!(e.undo_history().len(), 1);
        e.undo();
        assert_eq!(e.session().track(t).unwrap().mixer.volume_db, 0.0);
    }

    #[test]
    fn a_held_merge_joins_other_gestures_into_its_step() {
        let mut e = Engine::default();
        let t = e.session_mut().add_track(soundcraft_model::TrackKind::Audio, soundcraft_model::ChannelFormat::Mono, None);
        e.hold_merge(Some("pass"));
        for db in [-1.0, -2.0, -3.0] {
            e.execute_merged("mix.volume", &json!({"track": t.0, "db": db}), "fader").unwrap();
            e.execute_merged("mix.pan", &json!({"track": t.0, "pan": db / 4.0}), "pan").unwrap();
        }
        assert_eq!(e.undo_history().len(), 1);
        e.hold_merge(None);
        e.execute_merged("mix.volume", &json!({"track": t.0, "db": -6.0}), "fader").unwrap();
        assert_eq!(e.undo_history().len(), 2);
    }

    #[test]
    fn only_a_change_to_the_document_ends_a_gesture() {
        let mut e = Engine::default();
        let t = e.session_mut().add_track(soundcraft_model::TrackKind::Audio, soundcraft_model::ChannelFormat::Mono, None);
        e.execute_merged("mix.volume", &json!({"track": t.0, "db": -1.0}), "fader").unwrap();
        e.execute("transport.stop", &json!({})).unwrap();
        e.execute_merged("mix.volume", &json!({"track": t.0, "db": -2.0}), "fader").unwrap();
        assert_eq!(e.undo_history().len(), 1);
        e.execute("mix.mute", &json!({"track": t.0})).unwrap();
        e.execute_merged("mix.volume", &json!({"track": t.0, "db": -3.0}), "fader").unwrap();
        assert_eq!(e.undo_history().len(), 3);
    }
}

#[cfg(test)]
mod dirty_tests {
    use super::*;

    #[test]
    fn selecting_locating_and_zooming_leave_the_session_clean() {
        let mut e = crate::demo::demo_engine();
        for (id, p) in [
            ("edit.select", json!({"tracks": ["Kick"], "start": 0, "end": 48_000})),
            ("edit.select_none", json!({})),
            ("transport.locate", json!({"at": 96_000})),
            ("view.zoom_in", json!({})),
            ("view.scroll", json!({"to": 48_000})),
        ] {
            e.execute(id, &p).unwrap();
            assert!(!e.is_dirty(), "{id}");
        }
        e.execute("mix.mute", &json!({"track": "Kick"})).unwrap();
        assert!(e.is_dirty());
        e.undo();
        assert!(!e.is_dirty());
    }
}
