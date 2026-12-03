//! SoundCraft's egui user interface.
//!
//! The UI is a thin shell over [`soundcraft_engine::Engine`]: it draws engine state and acts by
//! executing commands. It can be replaced without touching anything below it.
#![deny(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::unimplemented, clippy::todo, clippy::unreachable)]

pub mod band_jobs;
pub mod bounce;
pub mod control;
pub mod controller_layouts;
pub mod credits;
pub mod deck_controls;
pub mod deck_wave;
pub mod decks;
pub mod decks_view;
pub mod dialogs;
pub mod dj_marks;
pub mod docking;
pub mod edit_window;
pub mod export;
pub mod extra_windows;
pub mod fonts;
pub mod icons;
pub mod knob;
pub mod layouts;
pub mod library_browser;
pub mod library_preview;
pub mod live_mix;
mod live_transport;
pub mod menus;
pub mod midi_devices;
pub mod midi_editor;
pub mod midi_input;
pub mod midi_learn;
pub mod midi_record;
pub mod mix_window;
pub mod ops_windows;
pub mod palette;
pub mod panels;
pub mod prep;
pub mod produce;
mod recent;
pub mod recovery;
pub mod sampler_window;
pub mod score_editor;
pub mod session_view;
pub mod shortcuts;
pub mod spot;
pub mod stems;
pub mod theme;
pub mod toolbar;
pub mod video_track;
pub mod video_window;
pub mod waveform;
pub mod widgets;
pub mod windows;

use serde_json::{Value, json};
use soundcraft_engine::{APP_NAME, Engine, TransportRequest};
use soundcraft_model::TrackId;
use soundcraft_playback::record::Trouble;
use soundcraft_playback::{OutputTrouble, Player};
use soundcraft_time::{Range, Samples};
use std::collections::HashMap;
use std::sync::mpsc::Receiver;

pub use control::ControlRequest;

/// The control port DJ › Allow AI Agents opens (and `djforge-cli mcp --auto` looks for).
pub use soundcraft_engine::settings::AGENT_PORT;

/// Which main window is in front (Window › Mix / Edit / Decks).
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum MainWindow {
    Edit,
    Mix,
    /// The live decks: two decks, the DJ mixer and the library browser ([`decks_view`]).
    Decks,
}

/// One line on what opening media found: missing files, files changed on disk since they were
/// imported (other length), and files modified since the save (same length). `None` when all
/// is well.
pub fn media_problems(missing: &[String], changed: &[String], modified: &[String]) -> Option<String> {
    let part = |list: &[String], what: &str| {
        list.first().map(|first| match list.len() {
            1 => format!("{what}: {first}"),
            n => format!("{n} {what}, first: {first}"),
        })
    };
    let parts: Vec<String> = [
        part(missing, "audio file(s) missing"),
        part(changed, "changed on disk since import"),
        part(modified, "modified since the save (same length)"),
    ]
    .into_iter()
    .flatten()
    .collect();
    (!parts.is_empty()).then(|| parts.join(" · "))
}

/// The status line after `id` succeeded with `v`, for commands that open or relink media.
fn media_status(id: &str, v: &Value) -> Option<String> {
    let strings = |k: &str| -> Vec<String> {
        v.get(k)
            .and_then(Value::as_array)
            .map(|a| a.iter().map(|x| x.as_str().map_or_else(|| x.to_string(), str::to_string)).collect())
            .unwrap_or_default()
    };
    match id {
        "session.open" | "session.revert" => media_problems(&strings("missing"), &strings("changed"), &strings("modified")),
        "file.relink_audio" => {
            let n = |k: &str| v.get(k).and_then(Value::as_array).map_or(0, Vec::len);
            let mut line = format!("Relinked {} audio file(s); {} still missing", n("relinked"), n("missing"));
            if n("ambiguous") > 0 {
                line.push_str(&format!("; {} with several matching files — relink each with a chosen file", n("ambiguous")));
            }
            Some(line)
        }
        _ => None,
    }
}

/// Why [`SoundApp::run_typed`] didn't run a command: the engine refused it, or the app did (a
/// background job, a UI command). Reads as the refusal's own text.
#[derive(Debug, Clone, PartialEq)]
pub enum RunError {
    Engine(soundcraft_engine::EngineError),
    App(String),
}

impl RunError {
    /// The engine refused because the command would replace something: `replace: true` would
    /// let it.
    pub fn would_replace(&self) -> bool {
        matches!(self, RunError::Engine(soundcraft_engine::EngineError::WouldReplace { .. }))
    }
}

impl std::fmt::Display for RunError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RunError::Engine(e) => e.fmt(f),
            RunError::App(why) => f.write_str(why),
        }
    }
}

/// UI state (serde, so agents can read and set it).
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct UiState {
    /// File › Open Recent, newest first (see `recent`).
    pub recent_sessions: Vec<String>,
    pub docking: docking::Workspace,
    #[serde(default = "docking::mix_default")]
    pub mix_docking: docking::Workspace,
    pub window: MainWindow,
    pub show_tracks_list: bool,
    pub show_clip_list: bool,
    pub show_transport: bool,
    pub show_memory_locations: bool,
    pub show_big_counter: bool,
    pub show_undo_history: bool,
    pub show_session_info: bool,
    pub show_audio_health: bool,
    pub show_about: bool,
    pub show_midi_editor: bool,
    pub show_universe: bool,
    pub narrow_mix: bool,
    /// Mix window sections: inserts_ae, inserts_fj, sends_ae, sends_fj, io, comments, eq_curve, color.
    pub mix_views: Vec<String>,
    /// Edit window track-header columns: io, inserts_ae, sends_ae, comments, color.
    pub edit_views: Vec<String>,
    /// How strongly Edit window tracks take on their colour, 0..1 (0: only the colour strip).
    pub track_tint: f32,
    /// Open plugin windows (track, slot).
    pub plugin_windows: Vec<(TrackId, usize)>,
    /// The send in the Send window (track, slot).
    #[serde(skip)]
    pub send_window: Option<(TrackId, usize)>,
    pub audiosuite: Option<String>,
    pub status: String,
    /// Save Session Copy In also copies every source's audio into the copy.
    pub save_copy_audio: bool,
    pub show_automation: bool,
    pub show_color_palette: bool,
    pub show_disk_usage: bool,
    pub show_system_usage: bool,
    pub show_task_manager: bool,
    pub show_metadata: bool,
    pub show_event_list: bool,
    pub show_midi_keyboard: bool,
    pub show_workspace: bool,
    pub show_configurations: bool,
    pub show_playback_engine: bool,
    /// The audio device choice (Setup › Playback Engine), kept with the preferences: per machine.
    pub audio: soundcraft_playback::AudioConfig,
    /// The Mix window lives in its own native window (Window › Mix in Separate Window); the main
    /// window then always shows Edit.
    pub mix_separate: bool,
    pub show_io_setup: bool,
    pub show_shortcuts: bool,
    pub show_clip_effects: bool,
    pub show_beat_detective: bool,
    pub show_tempo_ops: bool,
    pub show_time_ops: bool,
    pub show_midi_ops: bool,
    pub show_rtp: bool,
    pub show_score: bool,
    pub show_search: bool,
    /// Window › Video, Window › Video Universe, timecode burn-in in the Video window.
    pub show_video: bool,
    pub show_video_universe: bool,
    pub video_burn_in: bool,
    pub workspace_dir: String,
    pub configurations: Vec<(String, Value)>,
    /// Appearance (`ui.theme`): djforge Dark by default; Light, System or SoundCraft Classic on request.
    pub theme: theme::ThemeMode,
    /// DJ › Allow AI Agents (`ui.agents`): the control port at [`AGENT_PORT`], which
    /// `djforge-cli mcp --connect` (or `--auto`) talks to. Off by default.
    pub agents: bool,
    /// DJ › Let Agents Change Playing Decks (`ui.agents_play_decks`): off, an agent's `deck.*`
    /// commands are refused while the deck they act on is heard ([`control`]).
    pub agents_play_decks: bool,
    /// Colour waveforms by frequency (`ui.waveform_bands`); `None` follows the palette: on in
    /// djforge Dark, off in Light and SoundCraft Classic ([`theme::Palette::colours_waveforms`]).
    pub waveform_bands: Option<bool>,
    /// The magic cues preset put on each track as it loads on a deck (`None`: off).
    pub magic_cues_on_load: Option<String>,
    /// The magic cues preset the decks' MAGIC key places.
    pub magic_cues_preset: Option<String>,
    /// What a stopped deck's Play starts on while the other plays (quantise on): free, beat,
    /// bar or phrase (`None`: bar).
    pub play_start: Option<String>,
    /// Tint the DJ decks' clips with their deck's colour (`ui.deck_colours`); `None` follows the
    /// palette: on in djforge Dark only ([`theme::Palette::tints_decks`]).
    pub deck_colours: Option<bool>,
    /// The main window's size (logical points) and maximized state, and the interface scale, as
    /// the desktop app last saw them; it restores them at launch.
    pub window_size: [f32; 2],
    pub window_maximized: bool,
    pub ui_scale: f32,
    /// The MIDI inputs enabled for live play (`midi.input_enable`), kept with the preferences:
    /// per machine.
    pub midi_inputs: Vec<midi_input::MidiInputPref>,
    /// The on-screen keyboard plays the live target instead of step-entering notes.
    pub midi_keyboard_play: bool,
    /// Setup › MIDI › MIDI Input Devices: the MIDI Devices window.
    #[serde(alias = "show_midi_inputs")]
    pub show_midi_devices: bool,
    /// MIDI learn's mappings (`midi.map`, Learn MIDI), kept with the preferences: per machine.
    /// One that can't be read is skipped rather than failing the preferences.
    #[serde(deserialize_with = "midi_learn::lenient")]
    pub midi_mappings: Vec<midi_learn::Mapping>,
    /// The mappings removed last (Delete, Remove All, `midi.unmap`), for Undo Remove: one level.
    #[serde(deserialize_with = "midi_learn::lenient")]
    pub midi_mappings_backup: Vec<midi_learn::Mapping>,
    /// Setup › MIDI › MIDI Mappings.
    pub show_midi_mappings: bool,
    /// Devices whose built-in controller layout is turned off (`midi.layout`); a recognised
    /// device uses its layout unless listed here.
    pub midi_layouts_off: Vec<midi_input::MidiInputPref>,
    /// Devices whose layout's headphone level knob drives djforge's headphone level (off by
    /// default: the knob is the controller's own headphone amp).
    pub layout_headphone_level: Vec<midi_input::MidiInputPref>,
}

impl Default for UiState {
    fn default() -> Self {
        UiState {
            recent_sessions: Vec::new(),
            docking: docking::Workspace::default(),
            mix_docking: docking::mix_default(),
            window: MainWindow::Edit,
            show_tracks_list: true,
            show_clip_list: true,
            show_transport: false,
            show_memory_locations: false,
            show_big_counter: false,
            show_undo_history: false,
            show_session_info: false,
            show_audio_health: false,
            show_about: false,
            show_midi_editor: false,
            show_universe: false,
            narrow_mix: false,
            mix_views: vec!["inserts_ae".into(), "sends_ae".into(), "io".into(), "color".into()],
            edit_views: vec!["color".into()],
            track_tint: 0.5,
            plugin_windows: Vec::new(),
            send_window: None,
            audiosuite: None,
            status: String::new(),
            save_copy_audio: false,
            show_automation: false,
            show_color_palette: false,
            show_disk_usage: false,
            show_system_usage: false,
            show_task_manager: false,
            show_metadata: false,
            show_event_list: false,
            show_midi_keyboard: false,
            show_workspace: false,
            show_configurations: false,
            show_playback_engine: false,
            audio: soundcraft_playback::AudioConfig::default(),
            mix_separate: false,
            show_io_setup: false,
            show_shortcuts: false,
            show_clip_effects: false,
            show_beat_detective: false,
            show_tempo_ops: false,
            show_time_ops: false,
            show_midi_ops: false,
            show_rtp: false,
            show_score: false,
            show_search: false,
            show_video: false,
            show_video_universe: false,
            video_burn_in: false,
            workspace_dir: String::new(),
            configurations: Vec::new(),
            theme: theme::ThemeMode::Dark,
            window_size: [1600.0, 1000.0],
            window_maximized: false,
            ui_scale: 1.0,
            midi_inputs: Vec::new(),
            midi_keyboard_play: false,
            show_midi_devices: false,
            midi_mappings: Vec::new(),
            midi_mappings_backup: Vec::new(),
            show_midi_mappings: false,
            midi_layouts_off: Vec::new(),
            layout_headphone_level: Vec::new(),
            waveform_bands: None,
            magic_cues_on_load: None,
            magic_cues_preset: None,
            play_start: None,
            deck_colours: None,
            agents: false,
            agents_play_decks: false,
        }
    }
}

/// The sources of the audio clips the Edit window's timeline (`[x0, y0, x1, y1]`) shows at the
/// session's zoom and scroll.
fn visible_sources(s: &soundcraft_model::Session, timeline: [f32; 4]) -> Vec<soundcraft_model::SourceId> {
    let z = &s.edit.zoom;
    let width = f64::from((timeline[2] - timeline[0]).max(0.0));
    let (from, to) = (z.scroll, z.scroll.saturating_add((width * z.samples_per_px.max(0.0)) as Samples));
    let mut ids: Vec<_> = s.tracks.iter().flat_map(|t| t.clips()).filter(|c| c.start < to && c.end() > from).filter_map(|c| c.source()).collect();
    ids.sort_unstable();
    ids.dedup();
    ids
}

/// Host services (file dialogs) injected by the app; absent in tests and on the web.
#[derive(Default)]
pub struct Services {
    pub pick_open: Option<Box<dyn Fn(&str, &[&str]) -> Option<String>>>,
    pub pick_save: Option<Box<dyn Fn(&str, &str) -> Option<String>>>,
    pub pick_folder: Option<Box<dyn Fn(&str) -> Option<String>>>,
}

/// File-system-safe folder name for a plugin id (`clap:com.x.y` → `clap_com.x.y`).
pub fn preset_folder_name(plugin: &str) -> String {
    plugin.chars().map(|c| if c.is_ascii_alphanumeric() || c == '.' || c == '-' || c == '_' { c } else { '_' }).collect()
}

/// On the first frame, maximizes a window too big for the screen it opened on (sized on a larger
/// monitor) instead of letting it run off the edge; its saved size is kept for that monitor.
pub fn fit_window_to_screen(ctx: &egui::Context) {
    let (inner, monitor) = ctx.input(|i| (i.viewport().inner_rect, i.viewport().monitor_size));
    if ctx.cumulative_pass_nr() == 0 && inner.zip(monitor).is_some_and(|(r, m)| (r.size() - m).max_elem() > 0.0) {
        ctx.send_viewport_cmd(egui::ViewportCommand::Maximized(true));
    }
}

/// Drag-and-drop payload: an audio file (source id) dragged from the Clip List.
#[derive(Debug, Clone, Copy)]
pub struct DragSource(pub u64);

/// Ballistic meter display state per strip.
#[derive(Debug, Clone, Copy, Default)]
pub struct MeterDisplay {
    pub level: [f32; 2],
    pub hold: [f32; 2],
    pub hold_age: f32,
    pub clip: bool,
    pub gr: f32,
    /// [`soundcraft_mix::PluginFailures::count`] as last seen.
    pub plugin_failures: u32,
}

/// An in-progress mouse gesture in the Edit window.
#[derive(Debug, Clone)]
pub enum Gesture {
    Select { track: TrackId, anchor: Samples, tracks: Vec<TrackId> },
    MoveClips { clips: Vec<soundcraft_model::ClipId>, grab_at: Samples, delta: Samples, from_track: TrackId, to_track: TrackId },
    TrimStart { clip: soundcraft_model::ClipId, track: TrackId, to: Samples },
    TrimEnd { clip: soundcraft_model::ClipId, track: TrackId, to: Samples },
    Fade { clip: soundcraft_model::ClipId, track: TrackId, fade_in: bool, to: Samples },
    FadeCurve { clip: soundcraft_model::ClipId, fade_in: bool, curvature: f32, anchor: (f32, f32), height: f32 },
    Scrub { last: Samples },
    Fader { track: TrackId, start_db: f32, stem: Option<u8> }, // a mixer fader drag; `stem`: that stem's fader
    ClipGain { clip: soundcraft_model::ClipId, track: TrackId, pos: f32, anchor: (f32, f32), fine: bool, fader_bottom: egui::Pos2 },
    Pencil { track: TrackId, points: Vec<(Samples, f32)> },
    MidiClip { track: TrackId, from: Samples, to: Samples },
    ZoomBox { start: f32 },
}

pub struct SoundApp {
    pub engine: Engine,
    /// Builds the sources' frequency bands in the background, for waveforms coloured by frequency.
    band_jobs: band_jobs::BandJobs,
    /// The session path as of the last frame, and whether the recent list changed since the host
    /// last saved it (see `recent`).
    recent_seen: Option<String>,
    recent_changed: bool,
    /// When the recent sessions were last checked for existence, which list, and the result.
    recent_checked: Option<(f64, Vec<String>, Vec<bool>)>,
    pub player: Option<Player>,
    /// Recording the live mix (`decks.record`).
    pub live_mix: live_mix::LiveMix,
    /// Input capture, opened on first record.
    pub recorder: Option<soundcraft_playback::record::Recorder>,
    record_start: Samples,
    /// Punch range to trim the take to (pre/post-roll recordings).
    punch: Option<Range>,
    recorder_failed: bool,
    /// Input this take lost to a slow disk, as last reported (ms).
    lost_shown: u64,
    /// Where the takes being recorded go, autosaved with the session so a crash can't lose them.
    take_plan: Option<soundcraft_engine::io::Recording>,
    pub ui: UiState,
    pub audio_health_report: Option<Result<Value, String>>,
    pub services: Services,
    /// Set only by a desktop host after installing an OS menu bar.
    pub native_menu_bar: bool,
    /// Folder for crash-recovery autosaves (native apps set it).
    pub autosave_dir: Option<std::path::PathBuf>,
    /// Writes the open session's autosaves in the background, once there is something to write.
    autosaver: Option<soundcraft_engine::autosave::Autosaver>,
    /// The document revision last handed to the autosaver (0 once that autosave is stale).
    autosaved_rev: u64,
    /// Unsaved work that earlier runs left in the autosave folder, offered for recovery.
    pub leftovers: Vec<soundcraft_engine::autosave::Leftover>,
    /// The document revision last autosaved after a caught panic.
    panic_rev: u64,
    /// Folder for user plugin presets (native apps set it).
    pub preset_dir: Option<std::path::PathBuf>,
    last_autosave: Option<std::time::Instant>,
    pub dialogs: dialogs::Dialogs,
    pub meters: HashMap<TrackId, MeterDisplay>,
    pub main_meter: MeterDisplay,
    /// Reused multichannel snapshot; populated at an adaptive rate by `logic`.
    meter_snapshot: soundcraft_playback::MeterSnapshot,
    pub gesture: Option<Gesture>,
    pub edit_layout: edit_window::EditLayout,
    pub midi: midi_editor::MidiEditorState,
    /// The MIDI input devices (`None`: none on this system, or not set up: tests, the web).
    pub midi_host: Option<midi_input::MidiHost>,
    /// The live MIDI target chosen with `midi.target` (see [`midi_input::resolve_target`]).
    pub midi_target: Option<TrackId>,
    /// MIDI learn and the mapped controls' state (see [`midi_learn`]).
    pub midi_learn: midi_learn::LearnState,
    /// The MIDI devices using a built-in controller layout (see [`controller_layouts`]).
    pub controllers: controller_layouts::Controllers,
    /// The live MIDI the target plays, captured for recording (see [`midi_record`]).
    pub midi_capture: Option<soundcraft_playback::MidiCapture>,
    /// The arrangement MIDI take being recorded.
    pub midi_take: Option<midi_record::MidiTake>,
    /// The Session view slot recording armed or running.
    pub slot_recording: Option<midi_record::SlotRecording>,
    /// The MIDI takes kept for recovery, newest first (see [`midi_record`]).
    pub midi_takes: Vec<midi_record::KeptTake>,
    /// Whether the kept takes' copy in the autosave folder was read in.
    pub midi_takes_loaded: bool,
    /// Writes that copy in order.
    pub(crate) take_writer: midi_record::TakeWriter,
    pub ops: ops_windows::OpsState,
    pub extra: extra_windows::ExtraState,
    pub palette: palette::PaletteState,
    /// Bring the separate Mix window to the front on the next frame.
    pub(crate) focus_mix: bool,
    pub synthetic: Vec<egui::Event>,
    /// Where a dropped audio file loads into a track's sampler (last frame's rects).
    pub sample_drop_targets: Vec<(egui::Rect, TrackId)>,
    /// View › Session: the Live columns' clip slots.
    pub session_view: session_view::SessionView,
    /// Window › Decks: what the Decks tab shows and holds between frames.
    pub decks_view: decks_view::DecksView,
    /// The Produce menu's Starter Pattern dialog and Replace question.
    pub produce: produce::ProduceState,
    sample_reads: Vec<sampler_window::SampleRead>,
    synthetic_grace: u32,
    control_rx: Option<Receiver<ControlRequest>>,
    /// Opens the control port when DJ › Allow AI Agents is switched on (the app's entry point
    /// gives it; without it the setting takes effect at the next start).
    control_starter: Option<Box<dyn Fn(u16) -> Receiver<ControlRequest>>>,
    /// Background jobs started in the app (from a menu, or by an agent through it), followed so
    /// their end shows in the status line: (job, kind, when last looked at).
    jobs: Vec<(u64, String, f64)>,
    pending_shots: Vec<control::PendingShot>,
    last_rev: u64,
    fonts_ready: bool,
    fonts_installed: bool,
    /// The palette last applied to the context, so visuals are set only on a change.
    theme_applied: Option<theme::Palette>,
    /// Last panel host context, used to cancel renderer-owned gestures on explicit replacement.
    pub(crate) docking_context: Option<egui::Context>,
    /// Transport simulation when there is no player (tests, offscreen renders).
    sim: Option<(Samples, Option<Samples>, Option<Range>)>,
    /// The range the transport loops over while it plays looped (Session view launches fold into it).
    play_loop: Option<Range>,
    /// Late Live launches the player had reported by the last frame.
    live_late_seen: u64,
    /// When Record last found nothing to record on, and why: the Record buttons show it for a moment.
    record_hint: Option<(f64, &'static str)>,
    pub quit_requested: bool,
    /// Reset floating-window positions next frame (Window › Arrange).
    pub arrange_request: bool,
    /// The tracks' faders (volume, stems) touched during this pass (Touch/Latch writing).
    touched: std::collections::HashSet<(TrackId, soundcraft_model::AutoParam)>,
    /// The pass's last point; `i64::MIN` after a stop or a jump, so the next point erases nothing it skipped.
    last_write_at: Samples,
    pub frame_ms: f32,
    last_frame: Option<f64>,
    last_meter_poll: f64,
    /// Movies for the Video window and Video track (decoded in the background).
    pub video: video_track::VideoPool,
    /// The Bounce Mix in progress, rendered a slice per frame.
    pub bounce: Option<soundcraft_engine::io::Bounce>,
    /// The Prep Tracks run in progress, on its own thread.
    pub prep: Option<soundcraft_engine::cmd::PrepJob>,
    /// Where Prep Tracks puts each run's folder when no `out` is given (`None`: the engine's
    /// default, which needs the home folder). Tests point it at a scratch folder.
    pub prep_root: Option<std::path::PathBuf>,
    /// mixforge's analysis for Prep Tracks; tests swap in a fake so no sidecar runs.
    pub prep_analyse: soundcraft_engine::cmd::PrepAnalyse,
    /// A quit waits for the running prep, stem split or export to stop ([`prep::holds_quit`]).
    pub prep_quit: bool,
    /// The Export Set run in progress, on its own thread. It preps into `prep_root` with
    /// `prep_analyse`, and writes Mixxx through the engine's Mixxx runner.
    pub export: Option<soundcraft_engine::cmd::ExportJob>,
    /// What the last export did, shown until its window is closed.
    pub export_result: Option<export::ExportResult>,
    /// The Split into Stems run in progress, on its own thread.
    pub split: Option<soundcraft_engine::cmd::stems::SplitJob>,
    /// The level each muted stem fader had, restored when it is un-muted.
    pub(crate) stem_unmute: HashMap<(TrackId, usize), f32>,
    /// Counts replaced sessions, so a split started in one is never applied to another.
    pub(crate) session_generation: u64,
    /// The session generation the running split started in.
    pub(crate) split_generation: u64,
    /// Test-only: owns the process-wide palette lock while this app exists, so frames painted
    /// and colour assertions in one test can never straddle another test's palette change.
    #[cfg(test)]
    _palette_lock: theme::TestPaletteGuard,
}

/// Whether another automation-write pass is due: the transport moved at least
/// `step` since `last` in either direction. `last == i64::MIN` marks "never
/// written", so the first pass after (re)start is always due. Saturating
/// arithmetic keeps restarts and loop wraps overflow-free: the previous
/// `(pos - last).abs()` panicked in debug builds on the first playing frame,
/// when `last` is still `i64::MIN`.
fn automation_step_due(pos: Samples, last: Samples, step: Samples) -> bool {
    last == i64::MIN || pos.saturating_sub(last) >= step || last.saturating_sub(pos) >= step
}

impl Drop for SoundApp {
    /// A live-mix recording under way when the app goes is finished (its files complete, no
    /// longer listed as under way), while the player still runs.
    fn drop(&mut self) {
        self.finish_live_recording();
    }
}

impl SoundApp {
    pub fn new(mut engine: Engine, player: Option<Player>, services: Services) -> Self {
        // Session view launches run through the player's audio engine.
        engine.live_audio = player.is_some();
        SoundApp {
            recent_seen: engine.path.clone(),
            recent_changed: false,
            recent_checked: None,
            engine,
            player,
            live_mix: live_mix::LiveMix::default(),
            recorder: None,
            record_start: 0,
            punch: None,
            recorder_failed: false,
            lost_shown: 0,
            take_plan: None,
            ui: UiState::default(),
            audio_health_report: None,
            services,
            native_menu_bar: false,
            autosave_dir: None,
            autosaver: None,
            autosaved_rev: 0,
            leftovers: Vec::new(),
            panic_rev: 0,
            preset_dir: None,
            last_autosave: None,
            dialogs: dialogs::Dialogs::default(),
            meters: HashMap::new(),
            main_meter: MeterDisplay::default(),
            meter_snapshot: soundcraft_playback::MeterSnapshot::default(),
            gesture: None,
            edit_layout: edit_window::EditLayout::default(),
            midi: midi_editor::MidiEditorState::default(),
            midi_host: None,
            midi_target: None,
            midi_learn: midi_learn::LearnState::default(),
            controllers: controller_layouts::Controllers::default(),
            midi_capture: None,
            midi_take: None,
            slot_recording: None,
            midi_takes: Vec::new(),
            midi_takes_loaded: false,
            take_writer: midi_record::TakeWriter::default(),
            ops: ops_windows::OpsState::default(),
            extra: extra_windows::ExtraState::default(),
            palette: palette::PaletteState::default(),
            focus_mix: false,
            synthetic: Vec::new(),
            sample_drop_targets: Vec::new(),
            session_view: session_view::SessionView::default(),
            decks_view: decks_view::DecksView::default(),
            produce: produce::ProduceState::default(),
            sample_reads: Vec::new(),
            synthetic_grace: 0,
            control_rx: None,
            control_starter: None,
            jobs: Vec::new(),
            pending_shots: Vec::new(),
            last_rev: 0,
            fonts_ready: false,
            fonts_installed: false,
            theme_applied: None,
            docking_context: None,
            sim: None,
            play_loop: None,
            live_late_seen: 0,
            record_hint: None,
            quit_requested: false,
            arrange_request: false,
            touched: std::collections::HashSet::new(),
            last_write_at: i64::MIN,
            frame_ms: 0.0,
            last_frame: None,
            last_meter_poll: f64::NEG_INFINITY,
            video: video_track::VideoPool::default(),
            bounce: None,
            prep: None,
            prep_root: soundcraft_engine::cmd::prep_default_root().ok(),
            prep_analyse: soundcraft_engine::cmd::prep_mixforge_analysis(),
            prep_quit: false,
            export: None,
            export_result: None,
            split: None,
            stem_unmute: HashMap::new(),
            session_generation: 0,
            split_generation: 0,
            band_jobs: band_jobs::BandJobs::default(),
            #[cfg(test)]
            _palette_lock: theme::lock_test_palette(),
        }
    }

    pub fn with_control(mut self, rx: Receiver<ControlRequest>) -> Self {
        self.control_rx = Some(rx);
        self
    }

    /// What opens the control port when the user allows agents while the app runs.
    pub fn with_control_starter(mut self, start: Box<dyn Fn(u16) -> Receiver<ControlRequest>>) -> Self {
        self.control_starter = Some(start);
        self
    }

    /// DJ › Allow AI Agents switched on or off: on opens the control port at [`AGENT_PORT`] now
    /// (when it isn't open), off stops answering it. Returns the status to show.
    pub(crate) fn set_agents(&mut self, on: bool) -> String {
        self.ui.agents = on;
        if !on {
            self.control_rx = None;
            return "AI agents are off: djforge no longer answers them".into();
        }
        if self.control_rx.is_none()
            && let Some(start) = &self.control_starter
        {
            self.control_rx = Some(start(AGENT_PORT));
        }
        if self.control_rx.is_some() {
            format!("AI agents can connect: djforge-cli mcp --connect {AGENT_PORT} (or djforge-cli mcp-setup)")
        } else {
            "AI agents can connect from the next start".into()
        }
    }

    /// Whether clip waveforms are coloured by frequency: the UI prefs' choice, or the active
    /// palette's default ([`theme::Palette::colours_waveforms`]).
    pub fn waveform_bands(&self) -> bool {
        self.ui.waveform_bands.unwrap_or_else(|| theme::palette().colours_waveforms())
    }

    /// Whether the DJ decks' clips are tinted: the UI prefs' choice, or the active palette's
    /// default ([`theme::Palette::tints_decks`]).
    pub fn deck_colours(&self) -> bool {
        self.ui.deck_colours.unwrap_or_else(|| theme::palette().tints_decks())
    }

    /// Run a command; errors go to the status line. Returns the result.
    pub fn run(&mut self, id: &str, params: Value) -> Result<Value, String> {
        self.run_typed(id, params).map_err(|e| e.to_string())
    }

    /// [`run`](Self::run), keeping the engine's own error, so a caller can tell a refusal to
    /// replace (`EngineError::WouldReplace`) from any other.
    /// Follows a job a command started, when its result says it did.
    fn follow_job(&mut self, v: &Value) {
        if let (Some(id), Some(kind)) = (v.get("job").and_then(Value::as_u64), v.get("kind").and_then(Value::as_str)) {
            self.jobs.push((id, kind.to_string(), f64::NEG_INFINITY));
            self.ui.status = format!("{} running in the background (DJ > Cancel Running Jobs stops it)", job_name(kind));
        }
    }

    /// Looks at the jobs followed (twice a second) and says in the status line how each ended.
    fn step_jobs(&mut self, now: f64) {
        let mut ended = Vec::new();
        for (id, kind, seen) in &mut self.jobs {
            if now - *seen < 0.5 {
                continue;
            }
            *seen = now;
            let Ok(s) = self.engine.execute("job.status", &serde_json::json!({"job": *id})) else {
                ended.push((*id, format!("{} ended", job_name(kind))));
                continue;
            };
            let state = s.get("state").and_then(Value::as_str).unwrap_or("");
            if state == "running"
                && let Some(p) = s.get("progress").and_then(|p| job_progress(kind, p))
            {
                self.ui.status = p;
            }
            let name = job_name(kind);
            let note = match state {
                "done" => Some(job_done(kind, s.get("result").unwrap_or(&Value::Null))),
                "failed" => Some(format!("{name} failed: {}", s.get("error").and_then(Value::as_str).unwrap_or(""))),
                "cancelled" => Some(format!("{name} cancelled")),
                _ => None,
            };
            if let Some(n) = note {
                ended.push((*id, n));
            }
        }
        let analysed = !ended.is_empty();
        for (id, note) in ended {
            self.jobs.retain(|j| j.0 != id);
            self.ui.status = note;
        }
        // An analysis or a health check ended: the library's rows are read again.
        if analysed {
            library_browser::reread(self);
        }
    }

    /// DJ › Cancel Running Jobs: asks every job the app follows to stop.
    pub(crate) fn cancel_jobs(&mut self) -> usize {
        let ids: Vec<u64> = self.jobs.iter().map(|j| j.0).collect();
        for id in &ids {
            let _ = self.engine.execute("job.cancel", &serde_json::json!({"job": id}));
        }
        ids.len()
    }

    pub fn run_typed(&mut self, id: &str, params: Value) -> Result<Value, RunError> {
        let r = self.run_command(id, params);
        if let Ok(v) = &r {
            self.follow_job(v);
        }
        r
    }

    fn run_command(&mut self, id: &str, params: Value) -> Result<Value, RunError> {
        if matches!(id, "session.new" | "session.open" | "session.close" | "session.revert" | "decks.build_arrangement")
            && bounce::refuses_session_switch(self)
        {
            return Err(RunError::App(self.ui.status.clone()));
        }
        if prep::refuses_command(self, id) {
            return Err(RunError::App(self.ui.status.clone()));
        }
        if let Some(r) = menus::run_ui_command(self, id, &params) {
            return r.map_err(RunError::App);
        }
        // Splits run in the background, and both use the app's stem cache (and Demucs runner),
        // also when an agent or a script asks.
        if id == "dj.split_stems" {
            return stems::start(self, &params).map_err(RunError::App);
        }
        if id == "dj.clear_stem_cache" {
            return stems::clear(self).map_err(RunError::App);
        }
        // An export runs in the background too, into the app's prep root (an agent asking for a
        // job with `background` gets the engine's, whose result it can read back).
        if id == "dj.export_set" && params.get("background").and_then(serde_json::Value::as_bool) != Some(true) {
            return export::start(self, &params).map_err(RunError::App);
        }
        if id.starts_with("session.save") || id.starts_with("file.bounce") {
            // Third-party plugins keep state the session can't see: store it first.
            self.capture_plugin_states();
        }
        let replacing = matches!(id, "session.new" | "session.open" | "session.close" | "session.revert" | "decks.build_arrangement");
        let before = self.engine.path.clone();
        match self.engine.execute(id, &params) {
            Ok(v) => {
                if matches!(id, "session.save" | "session.save_as") {
                    self.note_saved_beside_scraft(before.as_deref());
                }
                if replacing || (id.starts_with("session.save") && !self.engine.is_dirty()) {
                    self.release_autosave(false);
                }
                if id == "app.quit" {
                    self.quit_requested = true;
                }
                if id == "options.scrolling" {
                    // Re-selecting a scrolling mode resumes the playhead follow.
                    self.edit_layout.follow_hold = false;
                }
                if id == "track.clear_clip_indicators" {
                    self.meters.values_mut().chain([&mut self.main_meter]).for_each(|m| m.clip = false);
                }
                if let Some(status) = media_status(id, &v) {
                    self.ui.status = status;
                }
                Ok(v)
            }
            Err(e) => {
                self.ui.status = e.to_string();
                log::warn!("{id}: {e}");
                Err(RunError::Engine(e))
            }
        }
    }

    /// A session opened from a SoundCraft `.scraft` was just saved as the `.djforge` beside it
    /// (saving never writes a `.scraft`): say so, and let Open Recent offer the `.djforge` in
    /// the `.scraft`'s place.
    fn note_saved_beside_scraft(&mut self, before: Option<&str>) {
        let (Some(old), Some(new)) = (before, self.engine.path.clone()) else { return };
        let old_path = std::path::Path::new(old);
        let legacy =
            old_path.extension().and_then(|x| x.to_str()).is_some_and(|x| x.eq_ignore_ascii_case(soundcraft_model::LEGACY_SESSION_EXTENSION));
        if !legacy || std::path::Path::new(&new) != old_path.with_extension(soundcraft_model::SESSION_EXTENSION) {
            return;
        }
        let name = |p: &str| std::path::Path::new(p).file_name().map_or_else(|| p.to_string(), |n| n.to_string_lossy().into_owned());
        self.ui.status = format!("Saved as {}; {} is unchanged.", name(&new), name(old));
        if recent::replace(&mut self.ui.recent_sessions, old, &new) {
            self.recent_changed = true;
        }
    }

    pub fn is_playing(&self) -> bool {
        self.engine.transport.playing
    }

    /// Why the last Record press did nothing, for a few seconds and while it still holds.
    pub(crate) fn record_hint(&self) -> Option<&'static str> {
        let (at, why) = self.record_hint?;
        let fresh = self.last_frame.unwrap_or_default() - at < 4.0;
        (fresh && !self.engine.session().tracks.iter().any(|t| t.mixer.record_arm)).then_some(why)
    }

    /// Current transport position (playhead while playing, else the edit insertion).
    pub fn position(&self) -> Samples {
        if self.engine.transport.playing { self.engine.transport.position } else { self.engine.session().edit.selection.start }
    }

    fn start_play(&mut self, from: Samples, end: Option<Samples>, looped: Option<Range>) {
        self.play_loop = looped;
        if let Some(p) = &self.player {
            p.update_session(self.engine.session_arc());
            p.play(from, end, looped);
        } else {
            self.sim = Some((from, end, looped));
        }
        self.engine.transport.playing = true;
        self.engine.transport.position = from;
        self.last_write_at = i64::MIN;
        // A fresh start resumes the playhead follow: clear a manual hold and
        // re-sync the follow tracker so the current view is not mistaken for
        // an outside move on the first frame.
        self.edit_layout.follow_hold = false;
        self.edit_layout.last_scroll = self.engine.session().edit.zoom.scroll;
        self.edit_layout.last_follow_to = None;
    }

    fn stop_play(&mut self) {
        midi_record::cancel_slot(self, "Slot recording cancelled");
        if let Some(p) = &self.player {
            // Half-speed is a separate command. Stop must not leave that rate for the next Play.
            p.set_speed(1.0);
            p.stop();
        }
        if self.engine.transport.recording {
            self.finish_recording();
        }
        self.sim = None;
        self.play_loop = None;
        self.engine.transport.playing = false;
        self.engine.transport.recording = false;
        let stop_at = self.engine.transport.position;
        // Snapshot the session flags first: `session_mut` below needs a
        // mutable borrow, so no session borrow may span it.
        let (follow_insertion, after_playback) = {
            let s = self.engine.session();
            (s.edit.insertion_follows_playback, s.edit.scrolling == "after_playback")
        };
        if follow_insertion {
            let pos = self.engine.transport.position;
            self.engine.session_mut().edit.selection = Range::point(pos);
        }
        if after_playback {
            // After Playback never scrolls while playing, so bring the stopped
            // position into view now (only if it is off-screen); every other
            // mode keeps its view.
            let at = stop_at.max(0);
            let (scroll, spp) = {
                let z = &self.engine.session().edit.zoom;
                (z.scroll, z.samples_per_px.max(0.01))
            };
            let width = f64::from(self.edit_layout.timeline[2] - self.edit_layout.timeline[0]).max(0.0);
            let end = scroll.saturating_add((width * spp) as Samples);
            if at < scroll || at >= end {
                let _ = self.engine.execute("view.scroll", &json!({ "to": at }));
            }
        }
        self.edit_layout.follow_hold = false;
    }

    fn start_recording(&mut self) {
        let armed = self.engine.session().tracks.iter().any(|t| t.mixer.record_arm);
        // Only an instrument track armed: a MIDI take, which needs no audio input.
        let audio = self.engine.session().tracks.iter().any(|t| t.mixer.record_arm && !t.kind.is_midi());
        let midi = midi_record::armed_target(self).is_some();
        let unheard = midi_record::armed_not_target(self);
        if armed && !audio && !midi {
            let why = "The record-armed instrument track is not playing live MIDI: it must be active, or chosen with midi.target";
            self.ui.status = why.into();
            self.record_hint = Some((self.last_frame.unwrap_or_default(), why));
            return;
        }
        if !armed {
            let why = if self.engine.session().tracks.is_empty() {
                "Nothing to record on yet: add a track with Track › New…, then click its R button."
            } else {
                "No track is record-enabled: click the R button on the track to record."
            };
            self.ui.status = why.into();
            self.record_hint = Some((self.last_frame.unwrap_or_default(), why));
            return;
        }
        let takes = if audio {
            self.ensure_input();
            match self.arm_recorder() {
                Ok(takes) => takes,
                Err(err) => {
                    self.ui.status = format!("Cannot record: {err}");
                    return;
                }
            }
        } else {
            Vec::new()
        };
        self.lost_shown = 0;
        if let Some(p) = &self.player {
            p.set_recording(true);
        }
        let already_playing = self.is_playing();
        self.engine.transport.recording = true;
        if already_playing {
            // Punch in on the fly at the current playhead.
            self.record_start = self.position();
            self.punch = None;
            self.plan_recording(takes, None);
            midi_record::start_take(self, self.record_start);
            self.warn_unheard(&unheard);
            return;
        }
        let e = self.engine.session().edit.clone();
        let sel = e.selection;
        if e.loop_record && !sel.is_empty() {
            self.record_start = sel.start;
            self.punch = None;
            self.start_play(sel.start, None, Some(sel));
            self.plan_recording(takes, Some(sel.len()));
        } else {
            // Record into the selection when there is one (punch), with pre/post-roll if enabled;
            // the take is trimmed back to the punch range afterwards.
            let (pre, post) = if e.pre_post_roll { (e.pre_roll, e.post_roll) } else { (0, 0) };
            let from = (sel.start - pre).max(0);
            self.record_start = from;
            self.punch = (!sel.is_empty()).then_some(sel);
            let end = (!sel.is_empty()).then_some(sel.end + post);
            self.start_play(from, end, None);
            self.plan_recording(takes, None);
        }
        midi_record::start_take(self, self.record_start);
        self.warn_unheard(&unheard);
    }

    /// Says which record-armed instrument tracks live MIDI doesn't reach (it plays only the
    /// target): nothing is recorded on them.
    fn warn_unheard(&mut self, unheard: &[String]) {
        if !unheard.is_empty() {
            self.ui.status = format!(
                "Recording; live MIDI plays only {}, not the armed {}: choose the target with midi.target",
                midi_input::target_name(self).unwrap_or_else(|| "no track".into()),
                unheard.join(", ")
            );
        }
    }

    /// Remember where the armed `takes` go (split into passes of `pass` when loop recording) and
    /// autosave that plan with the session.
    fn plan_recording(&mut self, takes: Vec<soundcraft_engine::io::Take>, pass: Option<Samples>) {
        let rate = self.recorder.as_ref().map_or(0, |r| r.sample_rate);
        self.take_plan = Some(soundcraft_engine::io::Recording { start: self.record_start, pass, punch: self.punch, rate, takes });
        if let Some(root) = self.autosave_dir.clone() {
            self.queue_autosave(root);
        }
    }

    /// Arm the input for the record-enabled tracks; a session never saved records into its
    /// autosave folder. Returns the takes it records.
    fn arm_recorder(&mut self) -> Result<Vec<soundcraft_engine::io::Take>, String> {
        let name = soundcraft_engine::io::sanitize_name(&self.engine.session().name);
        let unsaved_dir = self.autosave_dir.as_ref().map_or_else(std::env::temp_dir, |d| d.join(name));
        let Some(r) = &mut self.recorder else { return Err("no audio input device".into()) };
        let plan = soundcraft_engine::io::plan_takes(&self.engine, &unsaved_dir, r.channels);
        if plan.is_empty() {
            return Err("no audio track is record-enabled".into());
        }
        let takes = plan
            .iter()
            .map(|(track, inputs, path)| soundcraft_engine::io::Take { track: *track, path: path.clone(), channels: inputs.len() })
            .collect();
        r.arm(plan)?;
        Ok(takes)
    }

    /// Reads every live third-party plugin's state and stores it on its insert
    /// (`mix.insert_state`), so saves and bounces include it.
    pub fn capture_plugin_states(&mut self) {
        let Some(p) = &self.player else { return };
        for (t, slot, data) in p.capture_states() {
            let slot = if slot == soundcraft_mix::INSTRUMENT_INSTANCE { json!("instrument") } else { json!(slot) };
            let state = soundcraft_model::b64::encode(&data);
            if let Err(e) = self.engine.execute("mix.insert_state", &json!({"track": t.0, "slot": slot, "state": state})) {
                log::warn!("storing plugin state: {e}");
            }
        }
    }

    /// Parameter edits made in plugin editors go into the session (one undo step per gesture).
    fn apply_editor_edits(&mut self) {
        let Some(p) = &self.player else { return };
        for (t, slot, param, value) in p.idle() {
            if slot == soundcraft_mix::INSTRUMENT_INSTANCE {
                continue;
            }
            let key = format!("param:{}:{slot}:{param}", t.0);
            let _ = self.engine.execute_merged("mix.insert_param", &json!({"track": t.0, "slot": slot, "param": param, "value": value}), &key);
        }
    }

    /// Every two minutes, copy a modified session to the autosave folder (not while recording).
    /// Timed by the wall clock: egui's stands still while the window is hidden.
    fn autosave(&mut self) {
        let Some(dir) = self.autosave_dir.clone() else { return };
        let last = *self.last_autosave.get_or_insert_with(std::time::Instant::now);
        if last.elapsed().as_secs() < 120 || !self.engine.is_dirty() || self.engine.transport.recording {
            return;
        }
        self.last_autosave = Some(std::time::Instant::now());
        self.capture_plugin_states();
        self.autosave_to(&dir);
    }

    /// Autosave a modified session within a second of every change, also while recording. The
    /// plugins' own state reaches the session every two minutes (`autosave`).
    fn autosave_changes(&mut self) {
        if let Some(e) = self.autosaver.as_ref().and_then(soundcraft_engine::autosave::Autosaver::failure) {
            self.ui.status = format!("Autosave failed: {e}");
        }
        if self.autosave_dir.is_none() || self.engine.revision == self.autosaved_rev {
            return;
        }
        self.autosaved_rev = self.engine.revision;
        if !self.engine.is_dirty() {
            self.release_autosave(false);
        } else if let Some(root) = self.autosave_dir.clone() {
            self.queue_autosave(root);
        }
    }

    /// Hand the session to the autosaver for its folder under `root`.
    fn queue_autosave(&mut self, root: std::path::PathBuf) {
        self.autosaved_rev = self.engine.revision;
        let w = self.autosaver.get_or_insert_with(|| soundcraft_engine::autosave::Autosaver::new(root));
        w.write(self.engine.session_arc(), self.engine.path.clone(), self.take_plan.clone());
    }

    /// Write the session to its own folder under `root` and wait for it; false when that failed.
    fn autosave_to(&mut self, root: &std::path::Path) -> bool {
        self.queue_autosave(root.to_path_buf());
        let Some(w) = &self.autosaver else { return false };
        let written = w.flush();
        if let Err(e) = &written {
            self.ui.status = format!("Autosave failed: {e}");
        }
        written.is_ok()
    }

    /// Autosave now, if the app has an autosave folder.
    fn write_autosave(&mut self) -> bool {
        self.autosave_dir.clone().is_some_and(|root| self.autosave_to(&root))
    }

    /// Done with this session's autosave folder: keep it for the next launch, or delete it.
    fn release_autosave(&mut self, keep: bool) {
        if let Some(w) = &self.autosaver {
            w.close(keep);
        }
    }

    /// Done with the open session. Unsaved changes stay in its autosave folder for the next
    /// launch, unless the user quit with SoundCraft's Quit; a take still recording is finished
    /// and always stays.
    pub fn close_autosave(&mut self) {
        let recording = self.engine.transport.recording;
        if recording {
            self.stop_play();
        }
        let keep = self.engine.is_dirty() && (recording || !self.quit_requested);
        if keep {
            self.capture_plugin_states();
            self.write_autosave();
        }
        self.release_autosave(keep);
        if let Some(w) = &self.autosaver {
            let _ = w.flush();
        }
        // A large copy of the kept MIDI takes may still be on its way to disk.
        self.take_writer.flush();
    }

    /// Run part of a frame. If it panics, the session is autosaved (once per change) and the app
    /// carries on instead of quitting.
    pub fn guarded(&mut self, f: impl FnOnce(&mut SoundApp)) {
        if std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| f(self))).is_ok() || self.panic_rev == self.engine.revision {
            return;
        }
        self.panic_rev = self.engine.revision;
        let saved = self.engine.is_dirty() && self.write_autosave();
        self.ui.status = if saved {
            format!("{APP_NAME} hit an internal error (see the log). Your changes were autosaved: save them, then restart {APP_NAME}.")
        } else {
            format!("{APP_NAME} hit an internal error (see the log). Restart {APP_NAME} to be safe.")
        };
    }

    /// Replace the open session with unsaved work an earlier run left behind.
    pub fn recover(&mut self, left: &soundcraft_engine::autosave::Leftover) {
        if self.engine.transport.recording {
            self.ui.status = "Stop recording before recovering other work.".into();
            return;
        }
        self.close_autosave();
        match soundcraft_engine::autosave::recover_checked(&mut self.engine, left) {
            Ok(report) => {
                if self.write_autosave() {
                    soundcraft_engine::autosave::discard(left);
                }
                let media = media_problems(&report.missing, &report.changed, &report.modified);
                self.ui.status = match media {
                    None => format!("Recovered “{}”. Save it to keep the changes.", left.name),
                    Some(m) => format!("Recovered “{}”. Save it to keep the changes. {m}", left.name),
                };
            }
            Err(e) => self.ui.status = format!("Couldn't recover “{}”: {e}", left.name),
        }
    }

    /// The most recent autosave, if any.
    pub fn latest_autosave(&self) -> Option<std::path::PathBuf> {
        let dir = self.autosave_dir.as_ref()?;
        let mut best: Option<(std::time::SystemTime, std::path::PathBuf)> = None;
        for d in std::fs::read_dir(dir).ok()?.flatten() {
            for f in std::fs::read_dir(d.path()).into_iter().flatten().flatten() {
                let p = f.path();
                if soundcraft_model::is_session_path(&p.to_string_lossy())
                    && let Ok(m) = f.metadata().and_then(|m| m.modified())
                    && best.as_ref().is_none_or(|(t, _)| m > *t)
                {
                    best = Some((m, p));
                }
            }
        }
        best.map(|(_, p)| p)
    }

    /// Whether the meters are live: while playing, and while armed or input-monitored tracks are heard.
    fn meters_live(&self) -> bool {
        self.engine.transport.playing
            || (self.recorder.is_some() && self.engine.session().tracks.iter().any(|t| t.mixer.input_monitor || t.mixer.record_arm))
    }

    /// Reopens the audio devices with `cfg` (Setup › Playback Engine › Apply), keeping the
    /// transport position, and keeps it as `ui.audio`. Plugin instances and their editors are
    /// recreated with the new player. Refused while recording, which would lose the take; `ui.audio`
    /// then stays the configuration of the open device.
    pub fn apply_audio_config(&mut self, cfg: soundcraft_playback::AudioConfig) -> Result<(), String> {
        if self.engine.transport.recording {
            return Err("stop recording before changing the audio device".into());
        }
        self.ui.audio = cfg;
        let at = self.position();
        if let Some(p) = &self.player {
            p.stop();
            // The old player's plugin instances go away with it; their editor windows must be
            // closed here, on the main thread, or they would stay on screen orphaned.
            p.close_editors();
        }
        // The input reopens on the next record or monitor with the new choice.
        self.recorder = None;
        self.recorder_failed = false;
        let player = soundcraft_playback::Player::with_config(self.engine.session_arc(), &self.ui.audio);
        player.locate(at);
        // The headphone settings carry over to the new device (the hardware's knobs stay put).
        let was = self.engine.deck_status;
        for c in [
            soundcraft_mix::DeckCmd::HeadphoneMix { value: was.headphone_mix },
            soundcraft_mix::DeckCmd::HeadphoneLevel { db: was.headphone_db },
            soundcraft_mix::DeckCmd::MasterCue { on: was.master_cue },
        ] {
            player.deck(c);
        }
        self.player = Some(player);
        Ok(())
    }

    /// Open the input device once (for recording and input monitoring) and feed the player.
    fn ensure_input(&mut self) {
        if self.recorder.is_some() || self.recorder_failed || self.player.is_none() {
            return;
        }
        match soundcraft_playback::record::Recorder::open_with(&self.ui.audio) {
            Ok(r) => {
                if let Some(p) = &self.player {
                    p.set_input(std::sync::Arc::clone(&r.monitor));
                }
                self.recorder = Some(r);
            }
            Err(e) => {
                self.recorder_failed = true;
                self.ui.status = format!("No audio input: {e}");
            }
        }
    }

    /// Stop the transport, keeping a take in progress, when the audio output fails.
    fn watch_output(&mut self) {
        let Some(p) = &self.player else { return };
        let Some(trouble) = p.trouble() else { return };
        let name = p.device_name.clone();
        let (cause, then) = match trouble {
            OutputTrouble::Bug => (
                "the audio engine hit an internal error (see the log)".to_string(),
                format!("Use Reconnect audio device in Setup ▸ Playback Engine, or restart {APP_NAME}."),
            ),
            OutputTrouble::Gone => {
                (format!("“{name}” was disconnected"), "Plug it back in, then use Reconnect audio device in Setup ▸ Playback Engine.".to_string())
            }
            OutputTrouble::Stalled => {
                (format!("“{name}” stopped asking for audio"), "Use Reconnect audio device in Setup ▸ Playback Engine.".to_string())
            }
        };
        let (recording, playing) = (self.engine.transport.recording, self.engine.transport.playing);
        if recording || playing {
            self.stop_play();
        }
        self.ui.status = if recording {
            format!("Recording stopped: {cause}. The take is kept up to there. {then}")
        } else if playing {
            format!("Playback stopped: {cause}. {then}")
        } else {
            format!("Audio output: {cause}. {then}")
        };
    }

    /// Stop recording, keeping the take, when the input device or the disk fails, and say as soon
    /// as a slow disk loses input.
    fn watch_input(&mut self) {
        let recording = self.engine.transport.recording;
        let Some(r) = &mut self.recorder else { return };
        let Some(trouble) = r.trouble() else {
            let lost = r.lost_ms();
            if recording && lost > self.lost_shown {
                self.lost_shown = lost;
                self.ui.status = format!("The disk is too slow: this take has lost {lost} ms of input so far.");
            }
            return;
        };
        if recording {
            self.stop_play();
        }
        let (what, then) = match trouble {
            Trouble::Device(what) => {
                self.recorder = None;
                self.recorder_failed = true;
                (what, "Reconnect it, then use Reconnect audio device in Setup ▸ Playback Engine.")
            }
            Trouble::Disk(what) => (what, "Check the disk, then record again."),
        };
        self.ui.status = if recording {
            format!("Recording stopped: {what}. The take is kept up to there. {then}")
        } else {
            format!("Audio input: {what}. {then}")
        };
    }

    /// Reopen the audio devices, keeping a take in progress.
    pub fn reconnect_audio(&mut self) {
        if self.is_playing() || self.engine.transport.recording {
            self.stop_play();
        }
        if let Some(p) = &self.player {
            // Its plugin editors go with it; closed here, on the main thread (see `apply_audio_config`).
            p.close_editors();
        }
        self.recorder = None;
        self.recorder_failed = false;
        self.player = Some(Player::with_config(self.engine.session_arc(), &self.ui.audio));
    }

    fn finish_recording(&mut self) {
        self.engine.transport.recording = false;
        if let Some(p) = &self.player {
            p.set_recording(false);
        }
        // Where the player rendered to: everything played up to there is captured.
        let end = self.player.as_ref().map_or(self.engine.transport.position, |p| p.position().max(self.engine.transport.position));
        let midi = midi_record::finish_take(self, end, self.punch);
        if let Some(m) = &midi {
            self.ui.status = m.clone();
        }
        let plan = self.take_plan.take();
        if plan.as_ref().is_some_and(|p| p.takes.is_empty()) && midi.is_some() {
            self.punch = None;
            return;
        }
        let Some(r) = &mut self.recorder else { return };
        let (takes, problem) = r.finish();
        let tracks = takes.len().max(1);
        let plan = plan.unwrap_or_else(|| soundcraft_engine::io::Recording {
            start: self.record_start,
            pass: None,
            punch: self.punch,
            rate: 0,
            takes: Vec::new(),
        });
        self.punch = None;
        self.autosaved_rev = 0;
        let ids = soundcraft_engine::io::place_recording(&mut self.engine, &plan, takes);
        self.ui.status =
            if plan.pass.is_some() { format!("Loop-recorded {} take(s)", ids.len() / tracks) } else { format!("Recorded {} clip(s)", ids.len()) };
        if let Some(p) = problem {
            log::warn!("recording: {p}");
            self.ui.status = format!("{} ({p})", self.ui.status);
        }
        if let Some(m) = midi {
            self.ui.status = format!("{}; {m}", self.ui.status);
        }
    }

    /// While playing, record automation from fader positions: the volume fader, and on tracks
    /// with split clips the four stem faders (`stem:*` lanes); the pan too while a MIDI control
    /// moves it. Tracks in Write mode write the volume throughout and a stem fader or the pan
    /// while it is moved; in Touch/Latch, the fader being (or, for Latch, once) moved, with the
    /// mouse or by a mapped MIDI control (touched for [`midi_learn::GESTURE_S`] after its last
    /// move). Each point replaces the
    /// automation since the previous one, and Stop writes a last point. A pass and whatever is
    /// dragged during it, its fader included, are one undo step.
    fn write_automation(&mut self, ctx: &egui::Context) {
        use soundcraft_model::{AutoParam, AutomationMode as M};
        const PASS: &str = "automation_pass";
        let playing = self.is_playing();
        let may_write =
            playing && self.engine.session().tracks.iter().any(|t| matches!(t.mixer.automation_mode, M::Write | M::Touch | M::Latch | M::TouchLatch));
        self.engine.hold_merge(may_write.then_some(PASS));
        if !playing && self.touched.is_empty() {
            self.last_write_at = i64::MIN;
            return;
        }
        let pos = self.engine.transport.position;
        let step = self.engine.session().sample_rate.samples(0.02);
        if playing && !automation_step_due(pos, self.last_write_at, step) {
            return;
        }
        let from = std::mem::replace(&mut self.last_write_at, if playing { pos } else { i64::MIN });
        let dragging = ctx.input(|i| i.pointer.any_down());
        let fader = match &self.gesture {
            Some(Gesture::Fader { track, stem, .. }) => Some((*track, stem.map_or(AutoParam::Volume, AutoParam::Stem))),
            _ => None,
        };
        let mut writes: Vec<(TrackId, AutoParam, f32)> = Vec::new();
        for t in &self.engine.session().tracks {
            let mode = t.mixer.automation_mode;
            if !matches!(mode, M::Write | M::Touch | M::Latch | M::TouchLatch) {
                continue;
            }
            let mut faders = vec![(AutoParam::Volume, t.mixer.volume_db)];
            if stems::has_split(t) {
                faders.extend(t.mixer.stem_gain_db.iter().zip(0u8..).map(|(db, i)| (AutoParam::Stem(i), *db)));
            }
            if let Some(pan) = t.mixer.pan.first() {
                faders.push((AutoParam::Pan(0), *pan));
            }
            for (param, value) in faders {
                let key = (t.id, param);
                let midi = midi_learn::touched(self, key.0, &key.1);
                let touched_now = (dragging && fader.as_ref() == Some(&key)) || midi;
                if matches!(key.1, AutoParam::Pan(_)) && !midi && !self.touched.contains(&key) {
                    // The pan is written only once a MIDI control has moved it.
                    continue;
                }
                let write = match mode {
                    // Write rides the volume throughout; a stem lane or the pan only while it is
                    // moved, so hand-drawn lanes survive a Write pass.
                    M::Write => !matches!(key.1, AutoParam::Stem(_) | AutoParam::Pan(_)) || touched_now,
                    M::Touch => touched_now,
                    _ => touched_now || self.touched.contains(&key),
                };
                if write {
                    writes.push((key.0, key.1, value));
                }
            }
        }
        for (t, param, v) in writes {
            let id = edit_window::automation_id(&param);
            let mut point = serde_json::json!({"track": t.0, "param": id, "at": pos, "value": v});
            if from != i64::MIN {
                point["from"] = from.into();
            }
            self.touched.insert((t, param));
            let _ = self.engine.execute_merged("automation.set_point", &point, PASS);
        }
        if !playing {
            self.touched.clear();
            self.engine.end_merge();
        }
    }

    /// Play from the selection, honouring loop playback and selection end.
    pub fn play_from_selection(&mut self) {
        let s = self.engine.session();
        let sel = s.edit.selection;
        let preroll = if s.edit.pre_post_roll { s.edit.pre_roll } else { 0 };
        let postroll = if s.edit.pre_post_roll { s.edit.post_roll } else { 0 };
        if s.edit.loop_playback && !sel.is_empty() {
            self.start_play(sel.start, None, Some(sel));
        } else if !sel.is_empty() {
            self.start_play((sel.start - preroll).max(0), Some(sel.end + postroll), None);
        } else {
            self.start_play((sel.start - preroll).max(0), None, None);
        }
    }

    /// Carries out the engine's transport requests and reads the player's state back (once a
    /// frame; `dt` is the frame time).
    pub fn handle_transport(&mut self, dt: f32) {
        // Whether Session view launches can run, before any command of this frame needs it.
        self.engine.live_audio = self.player.is_some();
        let reqs: Vec<TransportRequest> = std::mem::take(&mut self.engine.transport_requests);
        // Session view requests of one frame land on one boundary.
        let mut live_frame = None;
        for r in reqs {
            match r {
                TransportRequest::ResetSession => {
                    // The Session window's slots, jobs and dialog belonged to the old session.
                    self.session_view = session_view::SessionView { open: self.session_view.open, ..Default::default() };
                    midi_record::cancel_slot(self, "Slot recording cancelled: another session");
                    self.midi_take = None;
                    // The live target override named a track of the old session.
                    self.midi_target = None;
                    if let Some(p) = &self.player {
                        p.stop();
                        p.set_recording(false);
                        p.set_speed(1.0);
                        p.locate(self.engine.transport.position);
                    }
                    self.sim = None;
                    self.play_loop = None;
                    // The old capture belongs to the replaced document, never to the new one.
                    self.recorder = None;
                    self.recorder_failed = false;
                    self.punch = None;
                    self.gesture = None;
                    self.touched.clear();
                    self.last_write_at = i64::MIN;
                    // A split started in the old session is never applied to this one, and the
                    // muted stem faders' levels belong to the old one's tracks.
                    self.session_generation = self.session_generation.wrapping_add(1);
                    self.stem_unmute.clear();
                    self.edit_layout.follow_hold = false;
                    self.meters.clear();
                    self.main_meter = MeterDisplay::default();
                }
                TransportRequest::Play => {
                    if !self.is_playing() {
                        self.play_from_selection();
                    }
                }
                TransportRequest::Stop | TransportRequest::Pause => self.stop_play(),
                TransportRequest::TogglePlay => {
                    if self.is_playing() {
                        self.stop_play();
                    } else {
                        self.play_from_selection();
                    }
                }
                TransportRequest::Record => {
                    if self.engine.transport.recording {
                        self.stop_play();
                    } else {
                        self.start_recording();
                    }
                }
                TransportRequest::Locate(at) => {
                    if self.is_playing() {
                        if let Some(p) = &self.player {
                            p.locate(at);
                        }
                        if let Some(sim) = &mut self.sim {
                            sim.0 = at;
                        }
                        self.last_write_at = i64::MIN;
                    }
                    self.engine.transport.position = at;
                }
                TransportRequest::PlaySelection => {
                    let sel = self.engine.session().edit.selection;
                    self.start_play(sel.start, Some(sel.end.max(sel.start + 1)), None);
                }
                TransportRequest::HalfSpeed => {
                    if let Some(p) = &self.player {
                        p.set_speed(0.5);
                    }
                    self.play_from_selection();
                }
                TransportRequest::Scrub(at) => self.engine.transport.position = at,
                TransportRequest::AllNotesOff => {
                    if let Some(p) = &self.player {
                        p.midi_panic();
                    }
                }
                TransportRequest::Live(req) => self.live_request(req, &mut live_frame),
                TransportRequest::Deck(req) => self.deck_request(req),
                TransportRequest::LiveRecord(req) => self.live_record_request(req),
            }
        }
        self.sync_decks();
        self.sync_live_mix();
        self.sync_live_status();
        // Read back the position.
        if let Some(p) = &self.player {
            let playing = p.is_playing();
            let ended = self.engine.transport.playing && !playing;
            if ended {
                p.set_speed(1.0);
            }
            if self.engine.transport.playing {
                self.engine.transport.position = p.position();
            }
            let now = self.last_frame.unwrap_or_default();
            let meter_interval = if self.ui.window == MainWindow::Mix { 1.0 / 60.0 } else { 1.0 / 20.0 };
            if now - self.last_meter_poll >= meter_interval {
                p.copy_meters(&mut self.meter_snapshot);
                self.last_meter_poll = now;
            }
            let snap = &self.meter_snapshot;
            for (id, m) in &snap.tracks {
                let d = self.meters.entry(*id).or_default();
                feed_meter(d, m.peak, m.gain_reduction_db, dt);
                if m.plugin_failures.count != d.plugin_failures {
                    d.plugin_failures = m.plugin_failures.count;
                    if let Some(msg) = failed_plugin_status(self.engine.session(), *id, m.plugin_failures.last) {
                        self.ui.status = msg;
                    }
                }
            }
            let main = snap.main.peak;
            feed_meter(&mut self.main_meter, main, 0.0, dt);
            if ended {
                self.stop_play();
            }
        } else if let Some((pos, end, looped)) = &mut self.sim {
            let sr = self.engine.session().sample_rate.as_f64();
            *pos += (f64::from(dt) * sr) as i64;
            if let Some(l) = looped
                && *pos >= l.end
            {
                *pos = l.start;
            }
            let stop = end.is_some_and(|e| *pos >= e);
            self.engine.transport.position = *pos;
            if stop {
                self.stop_play();
            }
        }
        if !self.meters_live() {
            for d in self.meters.values_mut() {
                feed_meter(d, [0.0, 0.0], 0.0, dt);
            }
            feed_meter(&mut self.main_meter, [0.0, 0.0], 0.0, dt);
        }
    }

    /// Per-frame logic: control channel, transport, document sync.
    pub fn logic(&mut self, ctx: &egui::Context) {
        if ctx.current_pass_index() > 0 {
            return;
        }
        // Fonts set now take effect next frame, so draw only from the frame after.
        if !self.fonts_ready {
            if self.fonts_installed {
                self.fonts_ready = true;
            } else {
                fonts::install(ctx);
                self.fonts_installed = true;
                ctx.request_repaint();
            }
        }
        let palette = theme::resolve(ctx, self.ui.theme);
        if self.theme_applied != Some(palette) || theme::palette() != palette {
            theme::apply_palette(ctx, palette);
            self.theme_applied = Some(palette);
        }
        let on = self.waveform_bands();
        let s = self.engine.session();
        // The sources of the clips in view go first; only looked for while some wait.
        let first = if on && s.pool.audio().any(|a| a.bands_pending()) { visible_sources(s, self.edit_layout.timeline) } else { Vec::new() };
        self.band_jobs.queue(ctx, &s.pool, on, &first);
        self.band_jobs.queue_sources(ctx, self.engine.deck_tracks.iter().flatten().map(|t| &t.source));
        let now = ctx.input(|i| i.time);
        let dt = self.last_frame.replace(now).map_or(1.0 / 60.0, |t| (now - t) as f32).clamp(0.0, 0.25);
        self.frame_ms = self.frame_ms * 0.9 + dt * 1000.0 * 0.1;
        if !self.jobs.is_empty() {
            self.step_jobs(now);
            ctx.request_repaint_after(std::time::Duration::from_millis(500));
        }
        control::drain(self, ctx);
        midi_input::frame(self, now);
        controller_layouts::sync(self, now);
        midi_learn::frame(self, now);
        controller_layouts::frame(self, now);
        midi_learn::wake_on_midi(self, ctx);
        // A held CUE or pad (pointer or key) is let go here, whatever the window shows: also
        // while ui() doesn't run (a covered or minimised window).
        decks_view::release_holds(self, ctx);
        self.note_recent_session();
        self.apply_editor_edits();
        bounce::step(self, ctx);
        prep::step(self, ctx);
        export::step(self, ctx);
        if !ctx.input(|i| i.pointer.any_down()) {
            if matches!(self.gesture, Some(Gesture::Fader { .. })) {
                self.gesture = None;
            }
            // Keep a running automation pass merged until playback stops, and a MIDI control's
            // gesture until it pauses.
            if !ctx.egui_wants_keyboard_input() && self.touched.is_empty() && !midi_learn::holds_merge(self) {
                self.engine.end_merge();
            }
        }
        self.watch_output();
        self.watch_input();
        // Stop the old playback before sending a replacement session to the audio thread.
        self.handle_transport(dt);
        // After the transport: a slot recording armed this frame starts collecting.
        midi_record::frame(self, ctx);
        // After the transport, which notes a replaced session.
        stems::step(self, ctx);
        session_view::step(self, ctx);
        if self.engine.revision != self.last_rev {
            self.last_rev = self.engine.revision;
            if let Some(p) = &self.player {
                p.update_session(self.engine.session_arc());
            }
        }
        self.autosave_changes();
        self.write_automation(ctx);
        self.autosave();
        if self.recorder.is_none()
            && !self.recorder_failed
            && self.engine.session().tracks.iter().any(|t| t.mixer.input_monitor || t.mixer.record_arm)
        {
            self.ensure_input();
        }
        // Autosave and the macOS menu bar only run on frames, and plugin editors are native windows egui never hears from.
        // egui takes its predicted frame time off every delay, so add it back.
        let editors = self.player.as_ref().is_some_and(Player::any_editor_open);
        ctx.request_repaint_after_secs(if editors { 0.03 } else { 1.0 } + ctx.input(|i| i.predicted_dt));
        control::collect_screenshots(self, ctx);
    }

    /// Feed queued synthetic input (from the control channel) into egui: one pointer event per
    /// frame (so drags span frames like real ones), keys as press+release pairs, text at once.
    pub fn raw_input_hook(&mut self, raw: &mut egui::RawInput) {
        // While a synthetic gesture plays (and briefly after), the real pointer is ignored so it
        // cannot interleave with the scripted one.
        if !self.synthetic.is_empty() {
            self.synthetic_grace = 6;
        }
        if self.synthetic_grace > 0 {
            self.synthetic_grace -= 1;
            raw.events.retain(|e| {
                !matches!(e, egui::Event::PointerMoved(_) | egui::Event::PointerButton { .. } | egui::Event::PointerGone | egui::Event::MouseMoved(_))
            });
        }
        let Some(first) = self.synthetic.first().cloned() else { return };
        let take = match first {
            egui::Event::Key { pressed: true, .. } => {
                // Press and the matching release together.
                if matches!(self.synthetic.get(1), Some(egui::Event::Key { pressed: false, .. })) { 2 } else { 1 }
            }
            _ => 1,
        };
        let n = take.min(self.synthetic.len());
        let evs: Vec<egui::Event> = self.synthetic.drain(..n).collect();
        for e in &evs {
            if let egui::Event::PointerButton { pos, .. } | egui::Event::PointerMoved(pos) = e {
                // Keep the hover position current for widgets that check it.
                raw.events.push(egui::Event::PointerMoved(*pos));
            }
        }
        raw.events.extend(evs);
    }

    /// Lay out the whole window.
    pub fn ui(&mut self, ui: &mut egui::Ui) {
        let ctx = ui.ctx().clone();
        // The integration creates this Ui before logic resolves the current frame's palette.
        ui.set_style(ctx.global_style());
        if !self.fonts_ready {
            ctx.request_repaint();
            return;
        }
        if self.arrange_request {
            self.arrange_request = false;
            ctx.memory_mut(|m| m.reset_areas());
        }
        midi_learn::keys(self, &ctx);
        shortcuts::handle(self, &ctx);
        self.sample_drop_targets.clear();
        self.session_view.drop_targets.clear();
        if !self.native_menu_bar {
            menus::menu_bar(self, ui);
        }
        // Floating windows stay below the menu bar and first open below the toolbar.
        let top = ui.available_rect_before_wrap().top();
        // With the Mix window in its own native window, the main window keeps Edit.
        let main = if self.ui.mix_separate && self.ui.window == MainWindow::Mix { MainWindow::Edit } else { self.ui.window };
        windows::set_work_area(&ctx, top, if main == MainWindow::Edit { top + toolbar::HEIGHT } else { top });
        match main {
            MainWindow::Edit => edit_window::show(self, ui),
            MainWindow::Mix => mix_window::show(self, ui),
            MainWindow::Decks => decks_view::show(self, ui),
        }
        if self.ui.mix_separate {
            mix_window::show_separate(self, &ctx);
        }
        panels::floating(self, &ctx);
        windows::show(self, &ctx);
        video_window::show(self, &ctx);
        ops_windows::show(self, &ctx);
        extra_windows::show(self, &ctx);
        session_view::show(self, &ctx);
        produce::show(self, &ctx);
        recovery::show(self, &ctx);
        live_mix::show(self, &ctx);
        score_editor::show(self, &ctx);
        palette::show(self, &ctx);
        midi_learn::show(self, &ctx);
        dialogs::show(self, &ctx);
        // What a click in this frame asked of the transport (a Session view launch) acts now.
        if !self.engine.transport_requests.is_empty() {
            self.handle_transport(0.0);
        }
        // A deck load finishing, or the decks playing, needs frames to be seen.
        if self.engine.deck_loading() || self.engine.library_loading() || self.engine.deck_status.decks.iter().any(|d| d.playing) {
            ctx.request_repaint_after(std::time::Duration::from_millis(50));
        }
        // The Decks tab scrolls its waveforms smoothly while a deck plays: every display frame.
        if main == MainWindow::Decks && decks_view::moving(self) {
            ctx.request_repaint_after(std::time::Duration::from_millis(1000 / 60));
        }
        // Here, not in logic(): a covered or minimized window runs only logic(), with no vsync to pace it.
        if self.meters_live() {
            let hz = if self.ui.window == MainWindow::Mix { 60 } else { 30 };
            ctx.request_repaint_after(std::time::Duration::from_millis(1000 / hz));
        } else if self.meters.values().any(|m| m.level[0] > 0.0001) {
            ctx.request_repaint_after(std::time::Duration::from_millis(80));
        } else if !self.pending_shots.is_empty() || !self.synthetic.is_empty() {
            ctx.request_repaint();
        }
    }

    /// UI state as JSON (control channel `ui.inspect`).
    pub fn inspect(&self, ctx: &egui::Context) -> Value {
        let size = ctx.content_rect().size();
        json!({
            "ui": self.ui,
            "window_size": [size.x, size.y],
            "playing": self.is_playing(),
            "position": self.position(),
            "dialog": self.dialogs.open_name(),
            "frame_ms": self.frame_ms,
            "audio_device": self.player.as_ref().map(|p| p.device_name.clone()),
            "status": self.ui.status,
        })
    }
}

fn feed_meter(d: &mut MeterDisplay, peak: [f32; 2], gr: f32, dt: f32) {
    // Instant attack, ~26 dB/s release, 2 s peak hold.
    let fall = 10f32.powf(-26.0 * dt / 20.0);
    for c in 0..2 {
        let v = peak.get(c).copied().unwrap_or(0.0);
        let lvl = d.level.get(c).copied().unwrap_or(0.0);
        let nv = if v >= lvl { v } else { (lvl * fall).max(v) };
        if let Some(x) = d.level.get_mut(c) {
            *x = if nv < 1e-5 { 0.0 } else { nv };
        }
        if v >= d.hold.get(c).copied().unwrap_or(0.0) {
            if let Some(h) = d.hold.get_mut(c) {
                *h = v;
            }
            d.hold_age = 0.0;
        }
        if v >= 1.0 {
            d.clip = true;
        }
    }
    d.hold_age += dt;
    if d.hold_age > 2.0 {
        d.hold = d.level;
    }
    d.gr = if gr > d.gr { gr } else { d.gr * fall };
}

/// The status line naming the plugin in `slot` (an insert index or
/// [`soundcraft_mix::INSTRUMENT_INSTANCE`]), which the engine took out of the signal path.
fn failed_plugin_status(s: &soundcraft_model::Session, track: TrackId, slot: usize) -> Option<String> {
    let t = s.track(track)?;
    let ins = if slot == soundcraft_mix::INSTRUMENT_INSTANCE { t.instrument.as_ref() } else { t.mixer.inserts.get(slot)?.as_ref() }?;
    let name = crate::mix_window::plugin_info(&ins.plugin).map_or(ins.plugin.as_str(), |p| p.name);
    Some(format!("{name} on {} put out invalid audio, so it is bypassed until playback stops or starts again.", t.name))
}

/// A job's kind, for the status line.
fn job_name(kind: &str) -> &'static str {
    match kind {
        "plan" => "Set planning",
        "suggest" => "Track suggestions",
        "analyze" => "mixforge analysis",
        "analyse" => "Track analysis",
        "health" => "Library health check",
        "prep" => "Track prep",
        "export" => "Set export",
        _ => "A job",
    }
}

/// The status line when a job is done.
fn job_done(kind: &str, r: &Value) -> String {
    match kind {
        "plan" => format!(
            "Planned {} tracks into {} (DJ > Import mixforge Set... builds it)",
            r.get("tracks").and_then(Value::as_array).map_or(0, Vec::len),
            r.get("plan").and_then(Value::as_str).unwrap_or("")
        ),
        "analyze" => {
            let failed = r.get("failed").and_then(Value::as_array).map_or(0, Vec::len);
            format!(
                "mixforge analysed {} track(s){}",
                r.get("analysed").and_then(Value::as_u64).unwrap_or(0),
                if failed > 0 { format!(", {failed} failed") } else { String::new() }
            )
        }
        "analyse" => {
            let count = |k: &str| r.get(k).and_then(Value::as_array).map_or(0, Vec::len);
            let (failed, left_out) = (count("failed"), count("left_out"));
            format!(
                "Analysed {} track(s){}{}",
                r.get("analysed").and_then(Value::as_u64).unwrap_or(0),
                if left_out > 0 { format!(", {left_out} long recording(s) left out") } else { String::new() },
                if failed > 0 { format!(", {failed} couldn't be read") } else { String::new() }
            )
        }
        other => format!("{} finished", job_name(other)),
    }
}

/// The status line while a job runs: how far it has got, when it says.
fn job_progress(kind: &str, p: &Value) -> Option<String> {
    let (done, total) = (p.get("done").and_then(Value::as_u64)?, p.get("total").and_then(Value::as_u64)?);
    let current = p.get("current").and_then(Value::as_str).filter(|c| !c.is_empty());
    Some(format!("{}: {done} of {total}{} (DJ > Cancel Running Jobs stops it)", job_name(kind), current.map_or(String::new(), |c| format!(", {c}"))))
}

#[cfg(test)]
mod tests {
    use super::{Services, SoundApp, automation_step_due};
    use serde_json::json;

    #[test]
    fn new_session_stops_playback_and_the_old_clock() {
        for (command, params) in [
            ("session.new", json!({"name": "New project", "sample_rate": 96_000})),
            ("session.new", json!({"template": "demo"})),
            ("session.close", json!({})),
        ] {
            let mut app = SoundApp::new(soundcraft_engine::demo::demo_engine(), None, Services::default());
            app.run("transport.play", json!({"from": 48_000})).unwrap();
            app.handle_transport(0.25);
            assert!(app.is_playing());
            assert!(app.position() > 48_000);
            app.run(command, params).unwrap();
            let insertion = app.engine.session().edit.selection.start;
            app.handle_transport(0.25);
            assert!(!app.is_playing(), "{command}");
            assert_eq!(app.position(), insertion, "{command}");
            assert_eq!(app.engine.transport.position, insertion, "{command}");
            app.handle_transport(0.25);
            assert_eq!(app.engine.transport.position, insertion, "the old clock must stay stopped");
            app.run("transport.play", json!({})).unwrap();
            app.handle_transport(0.25);
            assert!(app.is_playing());
            assert_eq!(app.position(), insertion + i64::from(app.engine.session().sample_rate.hz()) / 4);
        }
    }

    #[test]
    fn the_status_names_a_plugin_the_engine_took_out() {
        use soundcraft_model::{ChannelFormat, Insert, TrackKind};
        let mut s = soundcraft_model::Session::default();
        let t = s.add_track(TrackKind::Audio, ChannelFormat::Mono, Some("Vox"));
        s.track_mut(t).unwrap().mixer.inserts[3] = Some(Insert::new("gain"));
        let msg = super::failed_plugin_status(&s, t, 3).unwrap();
        assert!(msg.starts_with("Gain on Vox put out invalid audio"), "{msg}");
        assert_eq!(super::failed_plugin_status(&s, t, 0), None);
        assert_eq!(super::failed_plugin_status(&s, t, soundcraft_mix::INSTRUMENT_INSTANCE), None);
    }

    #[test]
    fn new_session_cancels_play_queued_before_the_next_frame() {
        let mut app = SoundApp::new(soundcraft_engine::demo::demo_engine(), None, Services::default());
        app.run("transport.play", json!({})).unwrap();
        app.run("session.new", json!({})).unwrap();
        app.handle_transport(0.25);
        assert!(!app.is_playing());
        assert_eq!(app.engine.transport.position, 0);
    }

    #[test]
    fn record_with_nothing_armed_says_what_to_do() {
        let mut app = SoundApp::new(soundcraft_engine::Engine::default(), None, Services::default());
        app.run("transport.record", json!({})).unwrap();
        app.handle_transport(0.25);
        assert!(!app.is_playing() && !app.engine.transport.recording);
        assert!(app.record_hint().is_some_and(|why| why.contains("Track › New")), "{:?}", app.record_hint());

        app.run("track.new", json!({"count": 1, "format": "mono"})).unwrap();
        app.run("transport.record", json!({})).unwrap();
        app.handle_transport(0.25);
        assert!(app.record_hint().is_some_and(|why| why.contains("R button")), "{:?}", app.record_hint());
        assert_eq!(Some(app.ui.status.as_str()), app.record_hint());
        app.last_frame = Some(5.0);
        assert_eq!(app.record_hint(), None, "the hint shows for a few seconds");

        app.last_frame = None;
        app.run("transport.record", json!({})).unwrap();
        app.handle_transport(0.25);
        app.run("mix.record_arm", json!({})).unwrap();
        assert_eq!(app.record_hint(), None, "arming a track answers the hint");
    }

    #[test]
    fn a_hidden_window_still_autosaves() {
        let dir = std::env::temp_dir().join(format!("soundcraft-hidden-autosave-{}", std::process::id()));
        let mut app = SoundApp::new(soundcraft_engine::demo::demo_engine(), None, Services::default());
        app.autosave_dir = Some(dir.clone());
        app.run("track.new", json!({"count": 1, "format": "mono"})).unwrap();
        app.last_autosave = std::time::Instant::now().checked_sub(std::time::Duration::from_secs(121));
        let hidden = egui::ViewportInfo { minimized: Some(true), ..Default::default() };
        let raw = egui::RawInput { viewports: [(egui::ViewportId::ROOT, hidden)].into_iter().collect(), ..Default::default() };
        let _ = egui::Context::default().run_logic(&raw, |ctx| app.logic(ctx));
        assert!(app.latest_autosave().is_some());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn session_reset_does_not_apply_old_stop_edits_to_the_new_session() {
        let mut app = SoundApp::new(soundcraft_engine::demo::demo_engine(), None, Services::default());
        app.run("transport.play", json!({"from": 48_000})).unwrap();
        app.handle_transport(0.25);
        let mut session = soundcraft_model::Session::default();
        session.edit.selection = soundcraft_time::Range::new(12_000, 24_000);
        session.edit.insertion_follows_playback = true;
        session.edit.scrolling = "after_playback".into();
        let selection = session.edit.selection;
        app.engine.replace_session(session);
        app.handle_transport(0.25);
        assert!(!app.is_playing());
        assert_eq!(app.engine.session().edit.selection, selection);
        assert_eq!(app.position(), selection.start);
        assert_eq!(app.engine.session().edit.zoom.scroll, 0);
        assert!(!app.engine.is_dirty());
    }

    #[test]
    fn clear_all_clip_indicators_clears_every_meter() {
        let mut app = SoundApp::new(soundcraft_engine::demo::demo_engine(), None, Services::default());
        let kick = app.engine.session().track_by_name("Kick").unwrap().id;
        app.meters.entry(kick).or_default().clip = true;
        app.main_meter.clip = true;
        app.run("track.clear_clip_indicators", json!({})).unwrap();
        assert!(!app.meters[&kick].clip && !app.main_meter.clip);
    }

    #[test]
    fn automation_first_pass_after_start_is_due_without_overflow() {
        // `last_write_at` starts (and resets) at `i64::MIN`: the previous
        // `(pos - last).abs()` panicked here in debug builds.
        assert!(automation_step_due(0, i64::MIN, 960));
        assert!(automation_step_due(48_000, i64::MIN, 960));
    }

    #[test]
    fn automation_write_throttles_to_step() {
        assert!(!automation_step_due(1_000, 900, 960));
        assert!(automation_step_due(2_000, 900, 960));
    }

    #[test]
    fn automation_write_fires_after_loop_wrap() {
        assert!(automation_step_due(0, 1_000_000, 960));
    }

    #[test]
    fn a_write_pass_replaces_the_automation_it_plays_over() {
        let mut app = SoundApp::new(soundcraft_engine::demo::demo_engine(), None, Services::default());
        let fader = app.engine.session().track_by_name("Kick").unwrap().mixer.volume_db;
        let q = i64::from(app.engine.session().sample_rate.hz()) / 4;
        // The old ride: a point every 10 ms for 3 s.
        for at in (0..12 * q).step_by(usize::try_from(q / 25).unwrap()) {
            app.run("automation.set_point", json!({"track": "Kick", "at": at, "value": -30.0})).unwrap();
        }
        app.run("mix.automation_mode", json!({"tracks": ["Kick"], "mode": "write"})).unwrap();
        app.run("transport.locate", json!({"at": 0})).unwrap();
        app.run("transport.play", json!({})).unwrap();
        // Passes a quarter second apart, sparse like a covered window's.
        let ctx = egui::Context::default();
        let pass = |app: &mut SoundApp| {
            app.handle_transport(0.25);
            app.write_automation(&ctx);
        };
        pass(&mut app);
        pass(&mut app);
        // Two jumps: the stretches they skip keep the old ride.
        app.run("transport.locate", json!({"at": 4 * q})).unwrap();
        pass(&mut app);
        app.run("edit.select", json!({"tracks": ["Kick"], "start": 7 * q, "end": 11 * q})).unwrap();
        app.run("transport.play_selection", json!({})).unwrap();
        pass(&mut app);
        app.handle_transport(0.25);
        app.run("transport.stop", json!({})).unwrap();
        app.handle_transport(0.0);
        app.write_automation(&ctx);
        let lane = app.engine.session().track_by_name("Kick").unwrap().lane(&soundcraft_model::AutoParam::Volume).unwrap();
        let values = |from, to| lane.points.iter().filter(|p| (from..=to).contains(&p.at)).map(|p| p.value).collect::<Vec<_>>();
        assert_eq!(values(q, 2 * q), [fader; 2]);
        assert_eq!(lane.value_at(3 * q, 0.0), -30.0);
        assert_eq!(lane.value_at(6 * q, 0.0), -30.0);
        // Stop writes the last point, at 9q.
        assert_eq!(values(8 * q, 9 * q), [fader; 2]);
        assert_eq!(lane.value_at(10 * q, 0.0), -30.0);
    }

    #[test]
    fn a_pass_and_the_fader_ride_driving_it_are_one_undo_step() {
        let mut app = SoundApp::new(soundcraft_engine::demo::demo_engine(), None, Services::default());
        let kick = app.engine.session().track_by_name("Kick").unwrap().id;
        app.run("mix.automation_mode", json!({"tracks": ["Kick"], "mode": "write"})).unwrap();
        app.run("transport.play", json!({})).unwrap();
        let steps = app.engine.undo_history().len();
        let ctx = egui::Context::default();
        for frame in 0..60 {
            app.handle_transport(1.0 / 60.0);
            app.write_automation(&ctx);
            // What the Mix window's fader sends while it is dragged.
            let db = -10.0 + frame as f32 / 10.0;
            app.engine.execute_merged("mix.volume", &json!({"track": kick.0, "db": db}), &format!("fader:{}", kick.0)).unwrap();
        }
        app.run("transport.stop", json!({})).unwrap();
        app.handle_transport(0.0);
        app.write_automation(&ctx);
        assert_eq!(app.engine.undo_history().len(), steps + 1);
    }

    #[test]
    fn preferences_saved_before_the_window_was_remembered_keep_full_scale() {
        let ui: super::UiState = serde_json::from_value(json!({"show_transport": true})).unwrap();
        assert_eq!((ui.window_size, ui.window_maximized, ui.ui_scale), ([1600.0, 1000.0], false, 1.0));
    }

    #[test]
    fn a_window_bigger_than_its_screen_opens_maximized() {
        let maximizes = |w: f32, frames: usize| {
            let ctx = egui::Context::default();
            let info = egui::ViewportInfo {
                inner_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(w, 1000.0))),
                monitor_size: Some(egui::vec2(1728.0, 1117.0)),
                ..Default::default()
            };
            let mut maximized = false;
            for _ in 0..frames {
                let raw = egui::RawInput { viewports: [(egui::ViewportId::ROOT, info.clone())].into_iter().collect(), ..Default::default() };
                let mut out = ctx.run_ui(raw, |ui| super::fit_window_to_screen(ui.ctx()));
                out.textures_delta.clear();
                maximized = out.viewport_output[&egui::ViewportId::ROOT].commands.contains(&egui::ViewportCommand::Maximized(true));
            }
            maximized
        };
        assert!(maximizes(2400.0, 1));
        assert!(!maximizes(1600.0, 1));
        assert!(!maximizes(2400.0, 2));
    }

    #[test]
    fn ordinary_play_after_stop_is_full_speed() {
        use serde_json::json;
        let engine = soundcraft_engine::Engine::default();
        let player = soundcraft_playback::Player::new(engine.session_arc());
        let mut app = super::SoundApp::new(engine, Some(player), super::Services::default());
        app.engine.execute("edit.select", &json!({"start": 0, "end": 48000})).unwrap();
        app.engine.execute("options.loop_playback", &json!({"value": true})).unwrap();
        app.engine.execute("options.pre_post_roll", &json!({"value": false})).unwrap();
        let speed = |app: &super::SoundApp| app.player.as_ref().map(|p| p.speed()).unwrap_or(0.0);
        assert!((speed(&app) - 1.0).abs() < 1e-3);

        app.engine.execute("transport.half_speed", &json!({})).unwrap();
        app.handle_transport(1.0 / 60.0);
        assert!(app.is_playing());
        assert!((speed(&app) - 0.5).abs() < 1e-3, "half-speed playback");

        app.engine.execute("transport.stop", &json!({})).unwrap();
        app.handle_transport(1.0 / 60.0);
        assert!(!app.is_playing());
        assert!((speed(&app) - 1.0).abs() < 1e-3, "stop restores full speed");

        app.engine.execute("transport.play", &json!({})).unwrap();
        app.handle_transport(1.0 / 60.0);
        assert!(app.is_playing());
        assert!((speed(&app) - 1.0).abs() < 1e-3, "ordinary play stays at full speed");

        app.engine.execute("transport.stop", &json!({})).unwrap();
        app.handle_transport(1.0 / 60.0);
        app.engine.execute("options.loop_playback", &json!({"value": false})).unwrap();
        app.engine.execute("transport.half_speed", &json!({})).unwrap();
        app.handle_transport(1.0 / 60.0);
        assert!((speed(&app) - 0.5).abs() < 1e-3);
        app.player.as_ref().unwrap().stop();
        app.handle_transport(1.0 / 60.0);
        assert!(!app.is_playing());
        assert!((speed(&app) - 1.0).abs() < 1e-3, "a half-speed pass that ends on its own restores full speed");
    }

    #[test]
    fn opening_and_relinking_say_what_happened_to_the_media() {
        let v = serde_json::json!({"missing": ["a.wav"], "changed": [], "modified": ["b.mp3: modified", "c.mp3: modified"]});
        let line = crate::media_status("session.open", &v).unwrap();
        assert!(line.contains("missing: a.wav") && line.contains("2 modified since the save"), "{line}");
        assert_eq!(crate::media_status("session.open", &serde_json::json!({"missing": [], "changed": [], "modified": []})), None);
        let v = serde_json::json!({"relinked": [1], "missing": [], "ambiguous": [2]});
        let line = crate::media_status("file.relink_audio", &v).unwrap();
        assert!(line.starts_with("Relinked 1") && line.contains("several matching files"), "{line}");
    }
}
