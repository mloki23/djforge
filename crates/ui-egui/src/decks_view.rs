//! Window › Decks (Cmd+6): the live decks, as in a Rekordbox-style Performance view.
//!
//! - **Top:** each deck's big scrolling waveform ([`crate::deck_wave`]), Deck A above Deck B,
//!   centred on a fixed playhead, at one time scale for both (zoom +/−), so synced beats line up.
//! - **Middle:** the deck panels either side of the mixer (trim, EQ with kills, filter, channel
//!   faders, crossfader, master, meters), laid out as djay Pro's: a header (the deck's letter,
//!   title, artist and tempo, the time left large with the time played and the bar counter, the
//!   key large in its Camelot colour), the overview with the track's phrases as chips under it
//!   (click one to go there), then the outer column (SYNC, the tempo, pitch, MT, the pitch
//!   fader), eight square pads in two rows of four, and the platter by the mixer (the track's
//!   sections round its rim, the tempo, the section playing and the bars to the next); along the
//!   foot Play, CUE, the loop ‹ size ›, the phrase jump ◀◀ ▶▶ and LOAD, then loop IN, OUT,
//!   RELOOP and the beat jump. The phrase panel and the Beat FX section sit atop the mixer.
//!   Sections come from djforge's own phrase analysis when a track loads
//!   ([`soundcraft_dsp::structure`]), else from mixforge's.
//! - **Bottom:** the library browser ([`crate::library_browser`]).
//!
//! Everything acts through the `deck.*` commands, so a click does what an agent or a MIDI
//! mapping does. The playhead between the states the audio engine publishes (once a block) is
//! extrapolated from the deck's rate and the wall clock, and eased back to each published state,
//! so the waveforms scroll smoothly at the display's rate rather than in block steps.
//!
//! Keys while the tab is shown (not while typing in the library's search): Space plays or pauses
//! the focused deck (never the arrangement), Left/Right focus Deck A/B, Q and W are Deck A's and
//! B's CUE (held), 1–8 the focused deck's hot cues (held; Shift clears), S its sync, L a 4-beat
//! loop (again: exit), comma and full stop a beat jump back and on, F the Beat FX on and off
//! (Shift+F: the next effect). Up/Down pick a library row,
//! Enter loads it on an empty deck, Shift+Left/Right on Deck A/B. Other plain keys do nothing
//! here, and of the Cmd shortcuts only windows, Search, Save and Quit work
//! ([`crate::shortcuts`]): none can start the arrangement, which would stop the decks.
//!
//! A held CUE or pad (pointer or key) is let go by [`release_holds`] every frame (in the app's
//! logic, so also while the tab isn't drawn), whatever the window: when the button or key comes
//! up, the tab is left or the app loses focus.
//!
//! Right-click a deck, mixer or library control for MIDI Learn ([`crate::midi_learn`]): Learn
//! MIDI, then move a hardware control; the control is outlined while it waits. A hot cue pad's
//! menu also clears it (as Shift+click does).

use crate::deck_controls::{DeckControl, MixerControl};
use crate::deck_wave::{self, ColumnCache, OverviewCache, RateHold, Scrolling, hot_cue_colour, hot_cue_letter, steady_tempo};
use crate::knob::{self, Knob};
use crate::library_browser::{self, Browser, Dragged};
use crate::midi_learn::Target;
use crate::theme::{Tokens, bold, mono, regular};
use crate::widgets::{elided_text, key as key_face, key_fill, meter, shade};
use crate::{MainWindow, SoundApp};
use egui::{Align2, Color32, Id, Key, Modifiers, Rect, Response, Sense, Stroke, Ui, pos2, vec2};
use serde_json::{Value, json};
use soundcraft_mix::{
    DeckId, DeckState, DeckTrack, EqBand, FaderCurve, FxChannel, HOT_CUES, PITCH_RANGES, PreTrigger, SampleMode, XfadeCurve, XfadeSide, beat_fx,
    sampler,
};
use std::collections::HashMap;
use std::sync::Arc;

/// Seconds of playback across a scrolling waveform, by zoom step.
const ZOOMS: [f64; 7] = [2.0, 4.0, 6.0, 8.0, 12.0, 16.0, 32.0];
const DEFAULT_ZOOM: usize = 3;
/// The height of a deck's loop and jump rows (the pitch range key lines up with the last).
const KEY_ROW: f32 = 30.0;
/// The height of the pads' mode switch (HOT CUE / SAMPLER).
const PAD_TABS: f32 = 24.0;
/// Loop lengths a sampler pad's menu offers (beats).
const SAMPLE_BEATS: [f64; 7] = [1.0, 2.0, 4.0, 8.0, 16.0, 32.0, 64.0];
/// Beat jump sizes.
const JUMPS: [f64; 6] = [1.0, 2.0, 4.0, 8.0, 16.0, 32.0];
const DEFAULT_JUMP: usize = 2;
/// A jog disc drag: this many points are a beat of search, and this many points a second a full
/// nudge.
const JOG_PX: f32 = 40.0;
const NUDGE_PX_S: f32 = 1200.0;
/// The beat loop the L key sets.
const KEY_LOOP: f64 = 4.0;
/// A playhead this far (seconds) from where the extrapolation has it jumps there (a seek, a
/// loop, a hot cue) instead of easing.
const SNAP_S: f64 = 0.06;
/// The share of the gap to the published playhead closed each frame.
const EASE: f64 = 0.18;

/// A deck's playhead as shown: extrapolated between the published states.
#[derive(Debug, Default, Clone, Copy)]
struct Clock {
    load: u64,
    /// The last published position and when (UI time) it was first seen.
    published: f64,
    seen: f64,
    /// The position shown and when.
    shown: f64,
    at: f64,
}

impl Clock {
    /// The playhead to show at `now` for the deck's state `s` (`sr` the sample rate).
    fn advance(&mut self, s: &DeckState, now: f64, sr: f64) -> f64 {
        if s.load != self.load || !s.position.is_finite() {
            *self = Clock { load: s.load, published: s.position, seen: now, shown: s.position, at: now };
            return self.shown;
        }
        if s.position != self.published {
            self.published = s.position;
            self.seen = now;
        }
        let rate = if s.rate.is_finite() { s.rate.clamp(0.0, 4.0) } else { 1.0 };
        // In a loop the playhead goes round it, not on past its end until the next state.
        let wrap = |x: f64| match (s.loop_on, s.loop_in, s.loop_out) {
            (true, Some(a), Some(b)) if b > a && x >= b && (a..b).contains(&s.position) => a + (x - b) % (b - a),
            _ => x,
        };
        if !(s.playing || s.previewing) {
            self.shown = s.position;
        } else {
            let target = wrap(self.published + (now - self.seen).clamp(0.0, 0.1) * rate * sr);
            let predicted = wrap(self.shown + (now - self.at).clamp(0.0, 0.1) * rate * sr);
            let gap = target - predicted;
            self.shown = if gap.abs() > SNAP_S * sr { target } else { predicted + gap * EASE };
        }
        self.at = now;
        self.shown
    }
}

/// What a held CUE or pad does on release.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Held {
    Cue,
    /// A hot cue pad: its slot, and whether its release is sent (a jump; a set or a clear has none).
    Pad {
        slot: usize,
        release: bool,
    },
}

/// What holds it down: the pointer, or a key (its logical key, as `key_down` knows it).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum By {
    Pointer,
    Key(Key),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Hold {
    what: Held,
    by: By,
}

/// What a deck's pads show and play: its hot cues, or its half of the sampler (Deck A's pads
/// slots 1–8, Deck B's 9–16).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum PadView {
    #[default]
    HotCue,
    Sections,
    Loop,
    Jump,
    Fx,
    Stems,
    Sampler,
}

/// What the Decks tab keeps between frames.
#[derive(Debug, Default)]
pub struct DecksView {
    /// What each deck's pads show.
    pub pad_view: [PadView; 2],
    /// Each deck's bank of sections the ✦ button puts on the pads (0: the first 8).
    section_bank: [usize; 2],
    /// A FX pad held down.
    pub fx_hold: Option<FxHold>,
    /// Each deck's loop size (an index into `LOOP_SIZES`; `None`: 4 beats).
    loop_size: [Option<usize>; 2],
    /// Where each deck's section menu was opened (source samples).
    section_menu: [Option<f64>; 2],
    /// The load each deck's magic cues were last put on (on load).
    magic_done: [u64; 2],
    /// Each deck's phrase length (bars; 0: the default).
    phrase: [u32; 2],
    /// The sampler's pads were asked back from the bank (once the audio engine is up).
    pub sampler_restored: bool,
    /// The deck Space plays (0 A, 1 B): the last one used.
    pub focus: usize,
    zoom: Option<usize>,
    clocks: [Clock; 2],
    waves: [ColumnCache; 2],
    overviews: [OverviewCache; 2],
    /// Each deck's held CUE or pad (one at a time), let go by [`release_holds`].
    holds: [Option<Hold>; 2],
    /// A pointer hold let go this frame: its click is not also a tap.
    released: [bool; 2],
    /// The waveforms' scale: each deck's held rate, and the steady tempo drawn at.
    rates: [RateHold; 2],
    tempo: [f64; 2],
    /// A paused waveform drag: where the playhead was when it began, and the points dragged.
    search: [Option<(f64, f32)>; 2],
    jump: [Option<usize>; 2],
    /// Each deck's last `deck.load` report, and its last refusal or failure.
    pub info: [Option<Value>; 2],
    pub load_error: [Option<String>; 2],
    pub browser: Browser,
    /// Meter levels shown: A, B, master, headphones (L, R), falling smoothly.
    meters: [[f32; 2]; 4],
    /// The headphone route `Engine::headphone_output` was last set for (`None`: no player yet).
    pub(crate) phones_route: Option<soundcraft_playback::HeadphoneRoute>,
    /// Values of the controls being dragged, until the decks report them.
    held: HashMap<Id, f32>,
    /// Columns the waveforms computed (for the timing harness).
    pub last_columns: usize,
}

impl DecksView {
    /// Deck `d`'s phrase length (bars).
    pub fn phrase_bars(&self, d: DeckId) -> u32 {
        self.phrase.get(d.index()).copied().filter(|b| *b > 0).unwrap_or(deck_wave::DEFAULT_PHRASE_BARS)
    }

    /// Deck `d`'s phrase length `step` lengths longer (−1: shorter), held at the ends.
    pub fn step_phrase(&mut self, d: DeckId, step: i32) {
        let now = self.phrase_bars(d);
        let i = deck_wave::PHRASE_BARS.iter().position(|b| *b == now).unwrap_or(2) as i32;
        let to = (i + step).clamp(0, deck_wave::PHRASE_BARS.len() as i32 - 1);
        if let (Some(b), Some(x)) = (deck_wave::PHRASE_BARS.get(to as usize), self.phrase.get_mut(d.index())) {
            *x = *b;
        }
    }

    /// Seconds of playback across a scrolling waveform.
    pub fn seconds(&self) -> f64 {
        ZOOMS.get(self.zoom.unwrap_or(DEFAULT_ZOOM)).copied().unwrap_or(8.0)
    }

    /// Columns both scrolling waveforms have computed so far.
    pub fn columns_computed(&self) -> usize {
        self.waves.iter().map(|w| w.computed).sum()
    }
}

/// Whether a deck is heard (its waveform scrolls), so the tab needs frames at the display's rate.
/// A load in progress animates nothing: the app's slower poll for it is enough.
pub fn moving(app: &SoundApp) -> bool {
    app.engine.deck_status.decks.iter().any(|d| d.playing || d.previewing)
}

fn deck_of(i: usize) -> DeckId {
    if i == 0 { DeckId::A } else { DeckId::B }
}

/// A deck's colour.
fn tint(d: DeckId) -> Color32 {
    if d == DeckId::A { crate::theme::studio::DECK_A } else { crate::theme::studio::DECK_B }
}

fn name(d: DeckId) -> String {
    d.id().to_uppercase()
}

fn run(app: &mut SoundApp, id: &str, p: Value) {
    let _ = app.run(id, p);
}

/// Deck `d`'s control as a MIDI Learn target.
fn deck_target(d: DeckId, control: DeckControl) -> Target {
    Target::Deck { deck: d, control }
}

/// A control's MIDI Learn: its right-click menu (Learn MIDI, Remove MIDI Mapping; with more than
/// one target, one pair per target, named) and, while one of its targets is being learned, the
/// learn highlight round it.
fn learnable(app: &mut SoundApp, ui: &Ui, resp: &Response, targets: &[(Target, &str)]) {
    if let Some(l) = &app.midi_learn.learning
        && targets.iter().any(|(t, _)| t == l)
    {
        let t = Tokens::current();
        ui.painter().rect_stroke(resp.rect.expand(2.0), 4.0, Stroke::new(2.0, t.accent), egui::StrokeKind::Outside);
    }
    resp.context_menu(|ui| learn_menu(app, ui, targets));
}

fn learn_menu(app: &mut SoundApp, ui: &mut Ui, targets: &[(Target, &str)]) {
    for (i, (target, what)) in targets.iter().enumerate() {
        if i > 0 {
            ui.separator();
        }
        crate::midi_learn::menu_items_for(app, ui, target.clone(), what);
    }
}

/// The deck's state and track.
fn deck(app: &SoundApp, d: DeckId) -> (DeckState, Option<Arc<DeckTrack>>) {
    (app.engine.deck_status.decks.get(d.index()).copied().unwrap_or_default(), app.engine.deck_tracks.get(d.index()).cloned().flatten())
}

/// Loads `path` on `deck`, or on an empty deck (refused when neither is, so a track cued up on
/// the other deck is never replaced unasked); `force` loads onto a playing deck. A refusal shows
/// on the deck and in the status line.
pub fn load(app: &mut SoundApp, path: &str, deck: Option<DeckId>, force: bool) {
    let deck = deck.or_else(|| {
        DeckId::ALL.into_iter().find(|d| app.engine.deck_tracks.get(d.index()).is_none_or(Option::is_none) && !app.engine.deck_loading_on(*d))
    });
    let Some(deck) = deck else {
        app.ui.status = "Both decks have a track: load with Shift+Left or Shift+Right, a deck's LOAD, or by dragging onto a deck".into();
        return;
    };
    let mut p = json!({"path": path, "deck": deck.id()});
    if force {
        p["force"] = json!(true);
    }
    match app.run("deck.load", p) {
        Ok(v) => {
            if let Some(d) = v.get("deck").and_then(Value::as_str).and_then(DeckId::parse) {
                if let Some(e) = app.decks_view.load_error.get_mut(d.index()) {
                    *e = None;
                }
                app.decks_view.focus = d.index();
                let file = std::path::Path::new(path).file_name().map_or_else(|| path.to_string(), |n| n.to_string_lossy().into_owned());
                app.ui.status = format!("Deck {}: analysing {file}…", name(d));
            }
        }
        Err(e) => {
            app.ui.status = format!("Deck {}: {e}", name(deck));
            if let Some(slot) = app.decks_view.load_error.get_mut(deck.index()) {
                *slot = Some(e);
            }
        }
    }
}

/// The status line for a finished `deck.load`: what loaded, where its grid and key came from,
/// and any analysis that fell back.
pub fn load_status(v: &Value) -> String {
    let deck = v.get("deck").and_then(Value::as_str).unwrap_or("?").to_uppercase();
    let title = v.get("title").and_then(Value::as_str).unwrap_or("");
    let mut s = format!("Deck {deck}: loaded {title}");
    match (v.get("bpm").and_then(Value::as_f64), v.get("grid_from").and_then(Value::as_str)) {
        (Some(b), Some(from)) => s.push_str(&format!(" — {b:.1} BPM ({})", grid_source(from))),
        _ => s.push_str(" — no beat grid: sync, beat loops and quantise are off for it"),
    }
    if let (Some(k), src) = (v.get("key").and_then(Value::as_str), v.get("key_source").and_then(Value::as_str)) {
        s.push_str(&format!(", key {k}"));
        if let Some(src) = src {
            s.push_str(&format!(" ({})", library_browser::source_short(src)));
        }
    }
    if let Some(err) = v.get("analysis_error").and_then(Value::as_str).filter(|_| v.get("grid_from").and_then(Value::as_str) != Some("given")) {
        s.push_str(&format!("; mixforge's analysis: {err}"));
    }
    s
}

/// The Decks tab's keys (`k` the logical key, `physical` the key pressed). True when the key is
/// the tab's or does nothing here; false for a Cmd, Ctrl or Alt chord, which
/// [`crate::shortcuts`] lets through only when it is safe while the decks play.
pub fn key(app: &mut SoundApp, k: Key, physical: Key, m: Modifiers) -> bool {
    if m.command || m.ctrl || m.alt {
        return false;
    }
    let focus = deck_of(app.decks_view.focus);
    let (s, track) = deck(app, focus);
    let loaded = track.is_some();
    match k {
        Key::Space => {
            if loaded {
                run(app, if s.playing { "deck.pause" } else { "deck.play" }, json!({"deck": focus.id()}));
            }
        }
        Key::ArrowLeft | Key::ArrowRight if m.shift => {
            let d = if k == Key::ArrowLeft { DeckId::A } else { DeckId::B };
            if let Some(p) = app.decks_view.browser.selected_path() {
                load(app, &p, Some(d), false);
            }
        }
        Key::ArrowLeft => app.decks_view.focus = 0,
        Key::ArrowRight => app.decks_view.focus = 1,
        Key::ArrowUp | Key::ArrowDown => app.decks_view.browser.step_selection(if k == Key::ArrowUp { -1 } else { 1 }),
        // The selected track out of djforge's library (its file stays): not in a crate's list, or
        // the removed tracks' own.
        Key::Delete => {
            let b = &app.decks_view.browser;
            let listed = !matches!(b.source, crate::library_browser::Source::Crate(_)) && !b.show_removed;
            if listed && let Some(p) = b.selected_path() {
                crate::library_browser::remove_tracks(app, vec![p]);
            }
        }
        Key::Enter => {
            if let Some(p) = app.decks_view.browser.selected_path() {
                load(app, &p, None, false);
            }
        }
        Key::Q | Key::W => {
            let d = if k == Key::Q { DeckId::A } else { DeckId::B };
            if deck(app, d).1.is_some() {
                app.decks_view.focus = d.index();
                press(app, d, Held::Cue, By::Key(k), false);
            }
        }
        Key::S if loaded => run(app, "deck.sync", json!({"deck": focus.id(), "on": !s.synced})),
        Key::F if m.shift => run(app, "deck.fx_select", json!({"step": "next"})),
        Key::F => run(app, "deck.fx_on", json!({})),
        Key::L if loaded => {
            let p = if s.loop_on { json!({"deck": focus.id(), "action": "exit"}) } else { json!({"deck": focus.id(), "beats": KEY_LOOP}) };
            run(app, "deck.loop", p);
        }
        Key::OpenBracket | Key::CloseBracket if loaded => {
            let direction = if k == Key::OpenBracket { "previous" } else { "next" };
            run(app, "deck.section_jump", json!({"deck": focus.id(), "direction": direction}));
        }
        Key::Comma | Key::Period if loaded => {
            let jump = jump_beats(app, focus);
            run(app, "deck.beatjump", json!({"deck": focus.id(), "beats": if k == Key::Comma { -jump } else { jump }}));
        }
        _ => {
            let digits = [Key::Num1, Key::Num2, Key::Num3, Key::Num4, Key::Num5, Key::Num6, Key::Num7, Key::Num8];
            if let Some(slot) = digits.iter().position(|d| *d == physical)
                && loaded
            {
                let set = s.hot.get(slot).copied().flatten().is_some();
                press(app, focus, Held::Pad { slot, release: set }, By::Key(k), m.shift);
            }
        }
    }
    true
}

/// The beats a beat jump on deck `d` moves.
pub(crate) fn jump_beats(app: &SoundApp, d: DeckId) -> f64 {
    JUMPS.get(app.decks_view.jump.get(d.index()).copied().flatten().unwrap_or(DEFAULT_JUMP)).copied().unwrap_or(4.0)
}

/// Presses deck `d`'s CUE or a pad, held by `by` until [`release_holds`] lets it go; nothing
/// while the deck holds something else. A pad (`release`: it is set): `clear` clears it, else it
/// jumps to a set cue or sets an empty one.
fn press(app: &mut SoundApp, d: DeckId, what: Held, by: By, clear: bool) {
    let i = d.index();
    if app.decks_view.holds.get(i).copied().flatten().is_some() {
        return;
    }
    app.decks_view.focus = i;
    let what = match what {
        Held::Cue => {
            run(app, "deck.cue", json!({"deck": d.id(), "down": true}));
            Held::Cue
        }
        Held::Pad { slot, release } => {
            let action = if clear {
                "clear"
            } else if release {
                "jump"
            } else {
                "set"
            };
            run(app, "deck.hotcue", json!({"deck": d.id(), "n": slot + 1, "action": action}));
            Held::Pad { slot, release: release && !clear }
        }
    };
    if let Some(h) = app.decks_view.holds.get_mut(i) {
        *h = Some(Hold { what, by });
    }
}

/// Sends the release of deck `d`'s hold `h`.
fn release(app: &mut SoundApp, d: DeckId, h: Hold) {
    match h.what {
        Held::Cue => run(app, "deck.cue", json!({"deck": d.id(), "down": false})),
        Held::Pad { slot, release: true } => run(app, "deck.hotcue", json!({"deck": d.id(), "n": slot + 1, "action": "release"})),
        Held::Pad { .. } => {}
    }
}

/// Once a frame, whatever the window: lets go of a held CUE or pad once its pointer button or
/// key is up, the Decks tab is not shown or the app has lost focus, so a preview never keeps
/// playing on its own.
pub fn release_holds(app: &mut SoundApp, ctx: &egui::Context) {
    release_fx_pad(app, ctx);
    let shown = app.ui.window == MainWindow::Decks;
    for d in DeckId::ALL {
        let i = d.index();
        let Some(h) = app.decks_view.holds.get(i).copied().flatten() else { continue };
        let down = ctx.input(|inp| {
            inp.focused
                && match h.by {
                    By::Pointer => inp.pointer.primary_down(),
                    By::Key(k) => inp.key_down(k),
                }
        });
        if down && shown {
            continue;
        }
        if let Some(slot) = app.decks_view.holds.get_mut(i) {
            *slot = None;
        }
        if h.by == By::Pointer
            && let Some(r) = app.decks_view.released.get_mut(i)
        {
            *r = true;
        }
        release(app, d, h);
    }
}

/// A pointer press on deck `d`'s CUE or pad `resp` this frame: held until the button comes up.
/// A press and release inside one frame (a slow frame, a tap) is a tap: pressed and let go.
fn pointer_hold(app: &mut SoundApp, ui: &Ui, resp: &Response, d: DeckId, what: Held, clear: bool) {
    let i = d.index();
    let free = app.decks_view.holds.get(i).copied().flatten().is_none();
    let released = app.decks_view.released.get(i).copied().unwrap_or(false);
    if !free {
        return;
    }
    if resp.is_pointer_button_down_on() && ui.input(|inp| inp.pointer.primary_down()) {
        press(app, d, what, By::Pointer, clear);
    } else if resp.clicked() && !released {
        press(app, d, what, By::Pointer, clear);
        if let Some(h) = app.decks_view.holds.get_mut(i).and_then(Option::take) {
            release(app, d, h);
        }
    }
}

/// Draws the Decks tab.
pub fn show(app: &mut SoundApp, ui: &mut Ui) {
    let t = Tokens::current();
    egui::Panel::bottom("decks_status")
        .exact_size(22.0)
        .frame(egui::Frame::NONE.fill(t.toolbar_bg))
        .show(ui, |ui| crate::edit_window::status_bar(app, ui));
    let full = ui.available_rect_before_wrap();
    ui.painter().rect_filled(full, 0.0, t.window_bg);
    let now = ui.input(|i| i.time);
    let sr = app.engine.session().sample_rate.as_f64().max(1.0);
    let mut shown = [0.0; 2];
    for (i, d) in DeckId::ALL.into_iter().enumerate() {
        let (s, _) = deck(app, d);
        if let (Some(c), Some(x)) = (app.decks_view.clocks.get_mut(i), shown.get_mut(i)) {
            *x = c.advance(&s, now, sr);
        }
    }
    // The waveforms' scale: each deck's steady tempo (not a nudge's bend or sync's correction).
    let states = [deck(app, DeckId::A), deck(app, DeckId::B)];
    let free = [0, 1].map(|i| app.decks_view.rates.get_mut(i).map_or(1.0, |r| r.update(&states[i].0, now)));
    let bpm = |i: usize| states[i].1.as_ref().and_then(|t| t.bpm);
    app.decks_view.tempo = [
        steady_tempo(&states[0].0, free[0], bpm(0), &states[1].0, free[1], bpm(1)),
        steady_tempo(&states[1].0, free[1], bpm(1), &states[0].0, free[0], bpm(0)),
    ];
    feed_meters(app, ui.input(|i| i.stable_dt).clamp(0.0, 0.25));
    magic_on_load(app);
    let start = app.ui.play_start.clone().unwrap_or_else(|| "bar".into());
    if app.engine.play_start != start {
        app.engine.play_start = start;
    }
    let wave_h = (full.height() * 0.25).clamp(150.0, 260.0);
    // The phrase meter's height comes out of the mixer's, not the decks'.
    let mid_h = (full.height() * 0.41).clamp(360.0, 430.0) - (PHRASE_H - 94.0) + FX_H + PHRASE_H + 8.0;
    let waves = Rect::from_min_size(full.min, vec2(full.width(), wave_h));
    let mid = Rect::from_min_size(pos2(full.min.x, waves.max.y + 4.0), vec2(full.width(), mid_h));
    let lib = Rect::from_min_max(pos2(full.min.x, mid.max.y + 4.0), full.max);
    let before = app.decks_view.columns_computed();
    let gap = 12.0;
    let h = (waves.height() - 4.0 - gap) / 2.0;
    for (i, d) in DeckId::ALL.into_iter().enumerate() {
        let r = Rect::from_min_size(pos2(waves.min.x + 4.0, waves.min.y + 2.0 + i as f32 * (h + gap)), vec2(waves.width() - 8.0, h));
        scrolling_wave(app, ui, r, d, shown.get(i).copied().unwrap_or(0.0));
    }
    let meter_r = Rect::from_min_size(pos2(waves.min.x + 38.0, waves.min.y + 2.0 + h + 2.0), vec2(waves.width() - 42.0, gap - 4.0));
    phase_meter(app, ui, meter_r);
    app.decks_view.last_columns = app.decks_view.columns_computed().saturating_sub(before);
    let mixer_w = 380.0_f32.min(mid.width() * 0.32);
    let side = (mid.width() - mixer_w - 16.0) / 2.0;
    let a = Rect::from_min_size(pos2(mid.min.x + 4.0, mid.min.y), vec2(side, mid.height()));
    let m = Rect::from_min_size(pos2(a.max.x + 4.0, mid.min.y), vec2(mixer_w, mid.height()));
    let b = Rect::from_min_size(pos2(m.max.x + 4.0, mid.min.y), vec2(side, mid.height()));
    deck_panel(app, ui, a, DeckId::A, shown[0]);
    phrase_panel(app, ui, Rect::from_min_size(m.min, vec2(m.width(), PHRASE_H)), shown);
    fx_panel(app, ui, Rect::from_min_size(pos2(m.min.x, m.min.y + PHRASE_H + 4.0), vec2(m.width(), FX_H)));
    mixer(app, ui, Rect::from_min_max(pos2(m.min.x, m.min.y + PHRASE_H + FX_H + 8.0), m.max));
    deck_panel(app, ui, b, DeckId::B, shown[1]);
    let mut child = ui.new_child(egui::UiBuilder::new().max_rect(lib.shrink2(vec2(4.0, 0.0))));
    child.set_clip_rect(lib);
    library_browser::show(app, &mut child);
    app.decks_view.released = [false; 2];
}

/// The phrase panel atop the mixer, between the decks: a strip of both decks' bars around now
/// (Deck A above, B below; each phrase's start a tall mark in its section's colour, so phrases
/// that line up show it), and under it each deck's ‹ PHRASE n › (the phrase length), the bars to
/// its next section large with the section it is in ("-6  Break"), and its bar in the phrase.
fn phrase_panel(app: &mut SoundApp, ui: &mut Ui, r: Rect, shown: [f64; 2]) {
    let t = Tokens::current();
    ui.painter().rect_filled(r, 8.0, deck_wave::WAVE_BG);
    ui.painter().rect_stroke(r, 8.0, Stroke::new(1.0, t.border), egui::StrokeKind::Inside);
    let inner = r.shrink2(vec2(8.0, 6.0));
    let strip = Rect::from_min_size(inner.min, vec2(inner.width(), 34.0));
    let sr = app.engine.session().sample_rate.as_f64().max(1.0);
    let states = [deck(app, DeckId::A), deck(app, DeckId::B)];
    // The window: 8 bars either side at the tempo heard (the master deck's, else A's).
    let bpm = states.iter().find(|(s, _)| s.master && s.bpm > 0.0).or_else(|| states.iter().find(|(s, _)| s.bpm > 0.0)).map_or(120.0, |(s, _)| s.bpm);
    let half_s = 8.0 * 4.0 * 60.0 / bpm.max(20.0);
    let p = ui.painter().with_clip_rect(strip.intersect(ui.clip_rect()));
    let cx = strip.center().x;
    let mid_y = strip.center().y;
    // Each deck's beats as ticks: Deck A's hang from the top, B's stand on the foot, in their
    // section's colour; a bar's tick is longer, a phrase's start the tallest (to the middle), and
    // a line along each edge in the colour playing there.
    for (k, (s, track)) in states.iter().enumerate() {
        let Some(tr) = track.as_deref() else { continue };
        let Some(g) = tr.grid.as_ref() else { continue };
        let bars = app.decks_view.phrase_bars(deck_of(k));
        let pos = shown.get(k).copied().unwrap_or(s.position);
        let rate = if s.rate.is_finite() && s.rate > 0.05 { s.rate } else { 1.0 };
        let x_at = |at: f64| cx + ((at - pos) / (sr * rate) / half_s) as f32 * strip.width() * 0.5;
        let edge = if k == 0 { strip.min.y + 1.0 } else { strip.max.y - 1.0 };
        let dir = if k == 0 { 1.0 } else { -1.0 };
        let beat = g.beat_at(pos);
        let first = beat.floor() as i64 - 40;
        let colour_at = |b: f64| deck_wave::section_holding(tr, g.pos_at(b + 0.25)).map_or(tint(deck_of(k)), |x| deck_wave::section_colour(&x.label));
        for b in first..first + 81 {
            let bf = b as f64;
            let x = x_at(g.pos_at(bf));
            if x < strip.min.x - 2.0 || x > strip.max.x + 2.0 {
                continue;
            }
            let c = colour_at(bf);
            let phrase_start = deck_wave::phrase_bar_at(tr, bf + 0.01, bars).is_some_and(|(n, st)| n == 1 && (st - bf).abs() < 0.01);
            let bar = b.rem_euclid(4) == 0;
            let len = if phrase_start {
                strip.height() * 0.42
            } else if bar {
                10.0
            } else {
                6.0
            };
            let w = if phrase_start { 3.0 } else { 1.2 };
            let played = x < cx;
            let c = if played { c.gamma_multiply(0.55) } else { c };
            p.vline(x, edge..=edge + dir * len, Stroke::new(w, c));
            // The edge line, beat to beat.
            let x1 = x_at(g.pos_at(bf + 1.0));
            p.hline(x..=x1, edge, Stroke::new(2.0, c));
        }
    }
    p.vline(cx, strip.y_range(), Stroke::new(2.0, Color32::WHITE));
    p.hline(strip.x_range(), mid_y, Stroke::new(1.0, t.border.gamma_multiply(0.5)));
    // Each deck: the bars to its next section large, its section under it in its colour,
    // ‹ PHRASE n/m › under that, and SYNC (phrase sync) at the outer corner. A left, B right.
    let below = Rect::from_min_max(pos2(inner.min.x, strip.max.y + 4.0), inner.max);
    ui.painter().vline(below.center().x, below.min.y + 6.0..=below.max.y - 26.0, Stroke::new(1.0, t.border));
    for (k, (s, track)) in states.iter().enumerate() {
        let d = deck_of(k);
        let half = if k == 0 {
            Rect::from_min_max(below.min, pos2(below.center().x - 4.0, below.max.y))
        } else {
            Rect::from_min_max(pos2(below.center().x + 4.0, below.min.y), below.max)
        };
        let bars = app.decks_view.phrase_bars(d);
        let pos = shown.get(k).copied().unwrap_or(s.position);
        let here = track.as_deref().and_then(|tr| deck_wave::phrase(tr, pos, bars));
        let (count, section, colour, of) = match &here {
            Some(ph) => (
                ph.to_next.map_or_else(|| format!("-{}", ph.bars + 1 - ph.bar), |n| format!("-{n}")),
                ph.section.as_ref().map_or_else(|| "Phrase".to_string(), |x| x.0.clone()),
                ph.section.as_ref().map_or(tint(d), |x| x.1),
                format!("{}/{}", ph.bar, ph.bars),
            ),
            None => ("–".into(), String::new(), t.text_dim, String::new()),
        };
        let p = ui.painter();
        p.text(pos2(half.center().x, half.min.y - 2.0), Align2::CENTER_TOP, &count, mono(26.0), t.text);
        p.text(pos2(half.center().x, half.min.y + 28.0), Align2::CENTER_TOP, &section, bold(17.0), colour);
        // ‹ PHRASE n/m ›.
        let row = Rect::from_center_size(pos2(half.center().x, half.max.y - 11.0), vec2(half.width().min(170.0), 22.0));
        let label = if of.is_empty() { format!("PHRASE {bars}") } else { format!("PHRASE {of}") };
        let pill = Rect::from_center_size(row.center(), vec2(row.width() - 52.0, 20.0));
        ui.painter().rect_stroke(pill, 5.0, Stroke::new(1.0, t.border), egui::StrokeKind::Inside);
        ui.painter().text(pill.center(), Align2::CENTER_CENTER, label, bold(11.0), t.text);
        let lb = Rect::from_min_size(pos2(row.min.x, row.min.y), vec2(22.0, 22.0));
        let rb = Rect::from_min_size(pos2(row.max.x - 22.0, row.min.y), vec2(22.0, 22.0));
        for (b, step, arrow) in [(lb, -1i32, "‹"), (rb, 1, "›")] {
            let resp =
                button(ui, b, arrow, false, t.accent, &format!("Deck {} Phrase {}", name(d), if step < 0 { "Shorter" } else { "Longer" }), 15.0);
            if resp.on_hover_text("Phrase length: 4, 8, 16 or 32 bars").clicked() {
                app.decks_view.step_phrase(d, step);
            }
        }
        // MIX: a phrase-mixing move set up on this deck (as the incoming).
        let mix_r = if k == 0 {
            Rect::from_min_size(pos2(half.max.x - 42.0, half.min.y + 8.0), vec2(42.0, 20.0))
        } else {
            Rect::from_min_size(pos2(half.min.x, half.min.y + 8.0), vec2(42.0, 20.0))
        };
        let mixing = matches!(s.pre, Some(PreTrigger::Play { .. }));
        let mresp = button(ui, mix_r, "MIX", mixing, t.accent, &format!("Deck {} Mix Style", name(d)), 9.5)
            .on_hover_text(format!("Set up a phrase mix with Deck {} as the incoming (right-click or click: the styles)", name(d)));
        let open_menu = mresp.clicked();
        egui::Popup::menu(&mresp).open_memory(if open_menu { Some(egui::SetOpenCommand::Toggle) } else { None }).show(|ui| {
            ui.label(egui::RichText::new(format!("Deck {} comes in:", name(d))).strong());
            for (id, title, what) in soundcraft_engine::cmd::MIX_STYLES {
                if ui.button(*title).on_hover_text(*what).clicked() {
                    match app.run("deck.mix_style", json!({"deck": d.id(), "style": id})) {
                        Ok(v) if v.get("armed") == Some(&json!(false)) => app.ui.status = v["why"].as_str().unwrap_or("").to_string(),
                        Ok(v) => {
                            app.ui.status = format!(
                                "{title}: Deck {} starts as Deck {} reaches {} (in {:.1} bars). SHIFT+Play calls it off",
                                name(d),
                                name(deck_of(1 - k)),
                                v["point"].as_str().unwrap_or("its point"),
                                v["bars_to_go"].as_f64().unwrap_or(0.0)
                            );
                        }
                        Err(e) => app.ui.status = e,
                    }
                    ui.close();
                }
            }
            ui.separator();
            if ui.button("Call Off").clicked() {
                for dd in DeckId::ALL {
                    run(app, "deck.pretrigger", json!({"deck": dd.id(), "action": "cancel"}));
                }
                ui.close();
            }
        });
        // SYNC: this deck in phrase with the other (lit while they are).
        let sync_r = if k == 0 {
            Rect::from_min_size(pos2(half.min.x, half.min.y + 8.0), vec2(42.0, 20.0))
        } else {
            Rect::from_min_size(pos2(half.max.x - 42.0, half.min.y + 8.0), vec2(42.0, 20.0))
        };
        let o = deck_of(1 - k);
        let opos = shown.get(1 - k).copied().unwrap_or(0.0);
        let aligned = match (track.as_deref(), states.get(1 - k).and_then(|x| x.1.as_deref())) {
            (Some(mt), Some(ot)) if states.get(1 - k).is_some_and(|x| x.0.playing) => {
                let into = |t: &DeckTrack, p: f64| t.grid.as_ref().and_then(|g| t.phrase_at(g.beat_at(p), bars).map(|(_, st)| g.beat_at(p) - st));
                match (into(mt, pos), into(ot, opos)) {
                    (Some(a), Some(b)) => (a - b).abs() < 0.1,
                    _ => false,
                }
            }
            _ => false,
        };
        let resp = button(ui, sync_r, "SYNC", aligned, t.meter_green, &format!("Deck {} Phrase Sync", name(d)), 9.5);
        let resp = resp.on_hover_text(format!(
            "Phrase sync: jump Deck {} to the same place in its phrase as Deck {} (lit while they are). Right-click: nudge a bar",
            name(d),
            name(o)
        ));
        if resp.clicked() {
            run(app, "deck.phrase_sync", json!({"deck": d.id(), "bars": bars}));
        }
        resp.context_menu(|ui| {
            for (text, b) in [("Nudge a Bar Back", -1), ("Nudge a Bar On", 1)] {
                if ui.button(text).clicked() {
                    run(app, "deck.phrase_nudge", json!({"deck": d.id(), "bars": b}));
                    ui.close();
                }
            }
        });
    }
}

/// Between the waveforms: how far the following deck's beat is from its master's (±½ beat),
/// while both play. Centred and green is in phase.
fn phase_meter(app: &SoundApp, ui: &Ui, r: Rect) {
    let t = Tokens::current();
    let p = ui.painter();
    p.rect_filled(r, 2.0, t.window_bg);
    p.vline(r.center().x, r.y_range(), Stroke::new(1.0, t.text_dim));
    for q in [0.25_f32, 0.75] {
        p.vline(r.min.x + r.width() * q, r.y_range(), Stroke::new(1.0, t.text_dim.gamma_multiply(0.4)));
    }
    let st = &app.engine.deck_status;
    let Some((d, e)) =
        DeckId::ALL.into_iter().find_map(|d| st.decks.get(d.index()).and_then(|s| s.phase_error).filter(|e| e.is_finite()).map(|e| (d, e)))
    else {
        return;
    };
    let x = r.center().x + (e.clamp(-0.5, 0.5) as f32) * r.width();
    let c = if e.abs() < 0.02 { t.meter_green } else { tint(d) };
    p.rect_filled(Rect::from_center_size(pos2(x, r.center().y), vec2(10.0, r.height())), 2.0, c);
    let ms = st.decks.get(d.index()).map(|s| s.bpm).filter(|b| *b > 0.0).map(|b| e * 60_000.0 / b);
    if let Some(ms) = ms {
        p.text(pos2(r.max.x - 4.0, r.center().y), Align2::RIGHT_CENTER, format!("{} {ms:+.0} ms", name(d)), regular(9.0), t.text_dim);
    }
}

fn feed_meters(app: &mut SoundApp, dt: f32) {
    let st = app.engine.deck_status;
    let fall = 10f32.powf(-26.0 * dt / 20.0);
    let levels = [st.decks[0].level, st.decks[1].level, st.master_level, st.cue_level];
    for (shown, new) in app.decks_view.meters.iter_mut().zip(levels) {
        for (s, n) in shown.iter_mut().zip(new) {
            let n = if n.is_finite() { n.max(0.0) } else { 0.0 };
            *s = if n >= *s { n } else { (*s * fall).max(n) };
            if *s < 1e-5 {
                *s = 0.0;
            }
        }
    }
}

/// A key with text: lit in `on_colour` while `on`. Its accessible name is `label`.
fn button(ui: &mut Ui, r: Rect, text: &str, on: bool, on_colour: Color32, label: &str, size: f32) -> Response {
    let t = Tokens::current();
    let resp = ui.interact(r, Id::new(("decks_btn", label)), Sense::click());
    key_face(ui.painter(), r, &resp, if on { on_colour } else { key_fill(&resp) });
    ui.painter().text(r.center(), Align2::CENTER_CENTER, text, bold(size), if on { t.text_dark } else { t.text });
    let label = label.to_string();
    resp.widget_info(|| egui::WidgetInfo::selected(egui::WidgetType::Button, true, on, &label));
    resp
}

/// A drop of a library track inside `r` this frame.
fn dropped(ui: &Ui, r: Rect) -> Option<String> {
    let ctx = ui.ctx();
    if !egui::DragAndDrop::has_payload_of_type::<Dragged>(ctx) {
        return None;
    }
    let (released, at) = ctx.input(|i| (i.pointer.any_released(), i.pointer.interact_pos()));
    if released && at.is_some_and(|p| r.contains(p)) {
        return egui::DragAndDrop::take_payload::<Dragged>(ctx).map(|d| d.0.clone());
    }
    if at.is_some_and(|p| r.contains(p)) {
        ui.painter().rect_stroke(r, 3.0, Stroke::new(2.0, Tokens::current().accent), egui::StrokeKind::Inside);
    }
    None
}

/// The jog disc dragged: a nudge as strong as the drag is fast while the deck is heard, else a
/// search of a beat per [`JOG_PX`] points (none lost to a fast flick).
fn jog_drag(app: &mut SoundApp, ui: &Ui, resp: &Response, d: DeckId, s: &DeckState) {
    // Held down on the disc: from the first movement, not after a click's drag threshold (its
    // sense takes clicks too, for the right-click menu).
    if !(resp.is_pointer_button_down_on() && ui.input(|i| i.pointer.primary_down())) {
        return;
    }
    let dx = ui.input(|i| i.pointer.delta().x);
    if dx.abs() < 0.5 {
        return;
    }
    app.decks_view.focus = d.index();
    if s.playing || s.previewing {
        let dt = ui.input(|i| i.stable_dt).clamp(1.0 / 240.0, 0.1);
        let delta = f64::from((dx / dt / NUDGE_PX_S).clamp(-1.0, 1.0));
        run(app, "deck.jog", json!({"deck": d.id(), "delta": delta, "mode": "nudge"}));
        return;
    }
    let mut beats = f64::from(dx / JOG_PX);
    for _ in 0..64 {
        if beats.abs() < 1e-4 {
            break;
        }
        let step = beats.clamp(-1.0, 1.0);
        run(app, "deck.jog", json!({"deck": d.id(), "delta": step, "mode": "search"}));
        beats -= step;
    }
}

fn scrolling_wave(app: &mut SoundApp, ui: &mut Ui, r: Rect, d: DeckId, position: f64) {
    let t = Tokens::current();
    let tint = tint(d);
    let strip = Rect::from_min_size(r.min, vec2(30.0, r.height()));
    let wave = Rect::from_min_max(pos2(strip.max.x + 4.0, r.min.y), r.max);
    ui.painter().rect_filled(strip, 3.0, t.panel_bg);
    ui.painter().text(pos2(strip.center().x, strip.min.y + 14.0), Align2::CENTER_CENTER, name(d), bold(15.0), tint);
    let bh = 20.0;
    let zin = Rect::from_center_size(pos2(strip.center().x, strip.max.y - bh * 1.6 - 4.0), vec2(24.0, bh));
    let zout = Rect::from_center_size(pos2(strip.center().x, strip.max.y - bh * 0.5 - 2.0), vec2(24.0, bh));
    let zoom = app.decks_view.zoom.unwrap_or(DEFAULT_ZOOM);
    if button(ui, zin, "+", false, t.accent, &format!("Deck {} Zoom In", name(d)), 13.0).on_hover_text("Zoom in (both decks)").clicked() {
        app.decks_view.zoom = Some(zoom.saturating_sub(1));
    }
    if button(ui, zout, "−", false, t.accent, &format!("Deck {} Zoom Out", name(d)), 13.0).on_hover_text("Zoom out (both decks)").clicked() {
        app.decks_view.zoom = Some((zoom + 1).min(ZOOMS.len() - 1));
    }
    let (s, track) = deck(app, d);
    let resp = ui.interact(wave, Id::new(("decks_wave", d.id())), Sense::drag());
    let Some(track) = track else {
        ui.painter().rect_filled(wave, 2.0, t.panel_bg);
        let msg = if app.engine.deck_loading_on(d) { "Analysing…" } else { "Drop a track here, or double-click one in the library" };
        ui.painter().text(wave.center(), Align2::CENTER_CENTER, msg, regular(13.0), t.text_dim);
        if let Some(p) = dropped(ui, wave) {
            load(app, &p, Some(d), false);
        }
        return;
    };
    let by_freq = app.waveform_bands();
    let seconds = app.decks_view.seconds();
    let sr = app.engine.session().sample_rate.as_f64().max(1.0);
    let tempo = app.decks_view.tempo.get(d.index()).copied().filter(|t| *t > 0.0).unwrap_or(1.0);
    let phrase_bars = app.decks_view.phrase_bars(d);
    let armed = armed_on(app, d);
    let w = Scrolling { track: &track, state: &s, position, seconds, rate: sr, tempo, by_freq, tint, phrase_bars, armed };
    if let Some(cache) = app.decks_view.waves.get_mut(d.index()) {
        deck_wave::scrolling(ui.painter(), wave, cache, &w);
    }
    if app.engine.deck_loading_on(d) {
        ui.painter().text(pos2(wave.max.x - 8.0, wave.min.y + 10.0), Align2::RIGHT_CENTER, "Analysing…", bold(11.0), t.accent);
    }
    // Dragging the waveform: a nudge while heard (left moves the music on), else the music
    // follows the pointer.
    let i = d.index();
    if resp.drag_started()
        && let Some(x) = app.decks_view.search.get_mut(i)
    {
        *x = Some((s.position, 0.0));
    }
    if !resp.dragged() {
        if let Some(x) = app.decks_view.search.get_mut(i) {
            *x = None;
        }
    } else if s.playing || s.previewing {
        let dx = -resp.drag_delta().x;
        let dt = ui.input(|inp| inp.stable_dt).clamp(1.0 / 240.0, 0.1);
        if dx.abs() >= 0.5 {
            app.decks_view.focus = i;
            run(app, "deck.jog", json!({"deck": d.id(), "delta": f64::from((dx / dt / NUDGE_PX_S).clamp(-1.0, 1.0)), "mode": "nudge"}));
        }
    } else if let Some((from, moved)) = app.decks_view.search.get(i).copied().flatten() {
        let moved = moved + resp.drag_delta().x;
        if let Some(x) = app.decks_view.search.get_mut(i) {
            *x = Some((from, moved));
        }
        if resp.drag_delta().x.abs() > 0.0 {
            let spp = seconds * sr * tempo / f64::from(wave.width().max(1.0));
            let at = (from - f64::from(moved) * spp).clamp(0.0, track.frames() as f64);
            app.decks_view.focus = i;
            run(app, "deck.seek", json!({"deck": d.id(), "at": at / sr}));
        }
    }
    if let Some(p) = dropped(ui, wave) {
        load(app, &p, Some(d), false);
    }
}

/// The action pre-triggered on deck `d`'s waveform: its own stop or jump, or the other deck's
/// start waiting for `d`'s phrase.
fn armed_on(app: &SoundApp, d: DeckId) -> Option<(f64, String)> {
    let st = &app.engine.deck_status;
    let own = st.decks.get(d.index()).and_then(|s| s.pre).and_then(|p| match p {
        PreTrigger::Stop { at } => Some((at, "STOP".to_string())),
        PreTrigger::Jump { at, .. } => Some((at, "JUMP".to_string())),
        PreTrigger::Play { .. } => None,
    });
    own.or_else(|| {
        DeckId::ALL.into_iter().filter(|o| *o != d).find_map(|o| match st.decks.get(o.index()).and_then(|s| s.pre) {
            Some(PreTrigger::Play { other, at }) if other == d => Some((at, format!("▶ {}", name(o)))),
            _ => None,
        })
    })
}

/// Pre-triggers `action` on deck `d` for its next phrase (or calls off the one armed when it is
/// the same kind), telling the status line.
fn pre_trigger(app: &mut SoundApp, d: DeckId, action: &str, extra: Value) {
    let bars = app.decks_view.phrase_bars(d);
    let mut p = json!({"deck": d.id(), "action": action, "bars": bars});
    if let (Some(o), Some(x)) = (p.as_object_mut(), extra.as_object()) {
        for (k, v) in x {
            o.insert(k.clone(), v.clone());
        }
    }
    match app.run("deck.pretrigger", p) {
        Ok(v) if action == "cancel" => {
            let _ = v;
            app.ui.status = format!("Deck {}: pre-trigger called off", name(d));
        }
        Ok(v) if v.get("now").and_then(Value::as_bool) == Some(true) => {
            app.ui.status = format!("Deck {}: playing now (nothing else plays: no phrase to wait for)", name(d));
        }
        Ok(v) if v.get("armed").and_then(Value::as_bool) == Some(false) => {
            app.ui.status = format!("Deck {} isn't playing: nothing to stop", name(d));
        }
        Ok(v) => {
            let on = v.get("on").and_then(Value::as_str).unwrap_or("").to_uppercase();
            let bars = v.get("bars_to_go").and_then(Value::as_f64).unwrap_or(0.0);
            let what = match action {
                "play" => format!("plays on Deck {on}'s next phrase"),
                "stop" => "stops at the next phrase".into(),
                "loop" => "loops from the next phrase".into(),
                "align" => "pre-aligned: it lands on the next phrase".into(),
                _ => "jumps at the next phrase".into(),
            };
            app.ui.status = format!("Deck {}: {what} (in {bars:.1} bars). SHIFT+click again calls it off", name(d));
        }
        Err(e) => app.ui.status = e,
    }
}

/// A key's armed pulse: an amber outline that breathes.
fn armed_outline(ui: &Ui, r: Rect) {
    let pulse = (ui.input(|i| i.time) * 6.0).sin() as f32 * 0.5 + 0.5;
    ui.painter().rect_stroke(
        r.expand(2.0),
        5.0,
        Stroke::new(2.5, Color32::from_rgb(255, 176, 32).gamma_multiply(0.35 + 0.65 * pulse)),
        egui::StrokeKind::Outside,
    );
    ui.ctx().request_repaint();
}

/// Where a deck's beat grid came from, in words.
fn grid_source(from: &str) -> &'static str {
    match from {
        "given" => "grid set by hand",
        "library" => "grid from mixforge's library",
        "mixforge" => "grid analysed by mixforge",
        "djforge" => "grid analysed by djforge",
        "tag" => "grid from the BPM tag",
        _ => "beat grid",
    }
}

/// The time `secs` as `m:ss.t`.
fn clock_tenths(secs: f64) -> String {
    if !secs.is_finite() {
        return "–".into();
    }
    let neg = secs < 0.0;
    let tenths = (secs.abs() * 10.0).floor() as u64;
    format!("{}{}:{:02}.{}", if neg { "-" } else { "" }, tenths / 600, (tenths / 10) % 60, tenths % 10)
}

/// The bar (1 from the grid's first downbeat; 0 and below before it) and the beat in it (1–4)
/// at grid beat `beat` (fractional, 0 at the first downbeat). `None` when not finite.
fn bar_beat(beat: f64) -> Option<(i64, u8)> {
    if !beat.is_finite() {
        return None;
    }
    let b = beat.floor().clamp(-1e12, 1e12) as i64;
    Some((b.div_euclid(4) + 1, (b.rem_euclid(4) + 1) as u8))
}

/// A deck panel's rows: its header (title, artist, times, key), the overview and its phrase
/// chips, and the two rows of keys along its foot (the first with captions under its groups).
const HEAD_H: f32 = 54.0;
const OVERVIEW_H: f32 = 40.0;
const CHIPS_H: f32 = 18.0;
const FOOT_ROW: f32 = 44.0;
const CAPTION_H: f32 = 13.0;
const FOOT2_ROW: f32 = 34.0;
/// The outer column: SYNC, the tempo, the pitch fader.
const OUTER_W: f32 = 92.0;
/// Loop sizes ‹ › steps through (beats).
const LOOP_SIZES: [f64; 8] = [0.25, 0.5, 1.0, 2.0, 4.0, 8.0, 16.0, 32.0];
const DEFAULT_LOOP_SIZE: usize = 4;

fn deck_panel(app: &mut SoundApp, ui: &mut Ui, r: Rect, d: DeckId, position: f64) {
    let t = Tokens::current();
    let i = d.index();
    let (s, track) = deck(app, d);
    let sr = app.engine.session().sample_rate.as_f64().max(1.0);
    let focus = app.decks_view.focus == i;
    let tint = tint(d);
    ui.painter().rect_filled(r, 6.0, t.panel_bg);
    if focus {
        ui.painter().rect_stroke(r, 6.0, Stroke::new(1.0, tint.gamma_multiply(0.6)), egui::StrokeKind::Inside);
    }
    // A click anywhere on the panel focuses it (for Space).
    if ui.input(|inp| inp.pointer.any_pressed() && inp.pointer.interact_pos().is_some_and(|p| r.contains(p))) {
        app.decks_view.focus = i;
    }
    let inner = r.shrink(10.0);
    deck_header(app, ui, Rect::from_min_size(inner.min, vec2(inner.width(), HEAD_H)), d, &s, track.as_deref(), position);
    // The overview (click or drag to seek) and the phrase chips under it (click: to that phrase).
    let ov = Rect::from_min_size(pos2(inner.min.x, inner.min.y + HEAD_H + 6.0), vec2(inner.width(), OVERVIEW_H));
    let chips = Rect::from_min_size(pos2(ov.min.x, ov.max.y + 3.0), vec2(ov.width(), CHIPS_H));
    let ov_resp = ui.interact(ov, Id::new(("decks_overview", d.id())), Sense::click_and_drag());
    let ov_label = format!("Deck {} Overview", name(d));
    ov_resp.widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Slider, true, &ov_label));
    if let Some(tr) = &track {
        let by_freq = app.waveform_bands();
        if let Some(cache) = app.decks_view.overviews.get_mut(i) {
            deck_wave::overview(ui.painter(), ov, cache, tr, &s, position, by_freq, tint);
        }
        let bars = app.decks_view.phrase_bars(d);
        let hit = deck_wave::phrase_chips(ui, chips, Id::new(("decks_chips", d.id())), tr, position, bars);
        if let (Some(at), Some(x)) = (hit.menu, app.decks_view.section_menu.get_mut(i)) {
            *x = Some(at);
        }
        if let Some(resp) = &hit.response {
            section_menu(app, resp, d, tr, sr, bars);
        }
        if let Some(at) = hit.clicked {
            if ui.input(|inp| inp.modifiers.ctrl) && s.playing {
                pre_trigger(app, d, "align", json!({"to": at / sr}));
            } else if ui.input(|inp| inp.modifiers.shift) && s.playing {
                pre_trigger(app, d, "jump", json!({"to": at / sr}));
            } else {
                run(app, "deck.seek", json!({"deck": d.id(), "at": at / sr}));
            }
        }
        if (ov_resp.clicked() || ov_resp.dragged())
            && let Some(p) = ov_resp.interact_pointer_pos()
        {
            let frames = tr.frames() as f64;
            let mut at = (f64::from((p.x - ov.min.x) / ov.width().max(1.0))).clamp(0.0, 1.0) * frames;
            if app.engine.deck_status.quantise
                && let Some(g) = &tr.grid
            {
                at = g.pos_at(g.beat_at(at).round()).clamp(0.0, frames);
            }
            run(app, "deck.seek", json!({"deck": d.id(), "at": at / sr}));
        }
    } else {
        ui.painter().rect_filled(ov, 3.0, t.window_bg);
    }
    // The keys along the foot, then the body between: the outer column, the pads, the platter.
    let foot2 = Rect::from_min_max(pos2(inner.min.x, inner.max.y - FOOT2_ROW), inner.max);
    let foot1 = Rect::from_min_size(pos2(inner.min.x, foot2.min.y - 8.0 - FOOT_ROW - CAPTION_H), vec2(inner.width(), FOOT_ROW + CAPTION_H));
    let body = Rect::from_min_max(pos2(inner.min.x, chips.max.y + 10.0), pos2(inner.max.x, foot1.min.y - 8.0));
    let jog_w = body.height().min(body.width() * 0.36).max(60.0);
    let (outer_r, pads_r, jog_r) = if d == DeckId::A {
        let o = Rect::from_min_size(body.min, vec2(OUTER_W, body.height()));
        let j = Rect::from_min_size(pos2(body.max.x - jog_w, body.min.y), vec2(jog_w, body.height()));
        (o, Rect::from_min_max(pos2(o.max.x + 10.0, body.min.y), pos2(j.min.x - 10.0, body.max.y)), j)
    } else {
        let j = Rect::from_min_size(body.min, vec2(jog_w, body.height()));
        let o = Rect::from_min_size(pos2(body.max.x - OUTER_W, body.min.y), vec2(OUTER_W, body.height()));
        (o, Rect::from_min_max(pos2(j.max.x + 10.0, body.min.y), pos2(o.min.x - 10.0, body.max.y)), j)
    };
    outer_column(app, ui, outer_r, d, &s, track.as_deref());
    pads_block(app, ui, pads_r, d, &s, track.as_deref());
    jog(app, ui, jog_r, d, &s, position, track.as_deref());
    foot_keys(app, ui, foot1, foot2, d, &s, track.as_deref());
    if let Some(p) = dropped(ui, r) {
        load(app, &p, Some(d), false);
    }
}

/// The magic cues preset the MAGIC key places (an id of `cmd::MAGIC_PRESETS`).
fn magic_preset(app: &SoundApp) -> String {
    app.ui.magic_cues_preset.clone().unwrap_or_else(|| "electronic".into())
}

/// MAGIC: puts the preset's cues on the pads (pads with the user's own cues are kept). Its
/// right-click menu picks the preset, replaces every pad, and puts the cues on each track as it
/// loads.
fn magic_button(app: &mut SoundApp, ui: &mut Ui, r: Rect, d: DeckId) {
    let t = Tokens::current();
    let preset = magic_preset(app);
    let pname = soundcraft_engine::cmd::MAGIC_PRESETS.iter().find(|(id, _)| *id == preset).map_or("Electronic", |x| x.1);
    let on_load = app.ui.magic_cues_on_load.is_some();
    let resp = button(ui, r, "MAGIC CUES", on_load, t.accent, &format!("Deck {} Magic Cues", name(d)), 10.0);
    if resp.clicked() {
        run(app, "deck.magic_cues", json!({"deck": d.id(), "preset": preset}));
    }
    let resp = resp.on_hover_text(format!(
        "Magic cues ({pname}): hot cues on the track's intro, buildups, drops, breakdown and outro. Pads with your own cues are kept. Right-click: the preset, apply on load{}",
        if on_load { " (on: each track gets them as it loads)" } else { "" }
    ));
    resp.context_menu(|ui| {
        for (id, label) in soundcraft_engine::cmd::MAGIC_PRESETS {
            if ui.radio(preset == *id, *label).clicked() {
                app.ui.magic_cues_preset = Some((*id).to_string());
                if app.ui.magic_cues_on_load.is_some() {
                    app.ui.magic_cues_on_load = Some((*id).to_string());
                }
                ui.close();
            }
        }
        ui.separator();
        let mut auto = on_load;
        if ui.checkbox(&mut auto, "Apply on Load").on_hover_text("Each track gets the preset's cues as it loads (your own cues are kept)").changed() {
            app.ui.magic_cues_on_load = auto.then(|| magic_preset(app));
            ui.close();
        }
        if ui.button("Replace All Pads").clicked() {
            run(app, "deck.magic_cues", json!({"deck": d.id(), "preset": preset, "replace": true}));
            ui.close();
        }
    });
}

/// With magic cues on load, a deck's track gets them once, when its load shows (its state then
/// holds the track's own cues, which are kept).
fn magic_on_load(app: &mut SoundApp) {
    let Some(preset) = app.ui.magic_cues_on_load.clone() else { return };
    for d in DeckId::ALL {
        let i = d.index();
        let (s, track) = deck(app, d);
        let done = app.decks_view.magic_done.get(i).copied().unwrap_or(0);
        if s.load == 0 || s.load == done || track.is_none() || app.engine.deck_loading_on(d) {
            continue;
        }
        if let Some(x) = app.decks_view.magic_done.get_mut(i) {
            *x = s.load;
        }
        if track.is_some_and(|t| !t.sections.is_empty()) {
            let _ = app.run("deck.magic_cues", json!({"deck": d.id(), "preset": preset}));
        }
    }
}

/// The phrase chips' right-click menu: the section there renamed, split at the chip, made longer
/// or shorter by a phrase, deleted, or all reset to the analysis's (`deck.sections`).
fn section_menu(app: &mut SoundApp, resp: &Response, d: DeckId, tr: &DeckTrack, sr: f64, bars: u32) {
    let at = app.decks_view.section_menu.get(d.index()).copied().flatten();
    resp.context_menu(|ui| {
        let Some(at) = at else {
            ui.label("Right-click a section");
            return;
        };
        let title = deck_wave::section_holding(tr, at).map_or_else(|| "Section".to_string(), |x| deck_wave::section_name(&x.label));
        ui.label(egui::RichText::new(title).strong());
        let mut act: Option<Value> = None;
        ui.menu_button("Rename", |ui| {
            for l in soundcraft_engine::cmd::SECTION_LABELS {
                if ui.button(deck_wave::section_name(l)).clicked() {
                    act = Some(json!({"action": "rename", "label": l}));
                    ui.close();
                }
            }
        });
        if ui.button("Split Here").on_hover_text("Two sections from this phrase on, both named alike (rename one)").clicked() {
            act = Some(json!({"action": "split"}));
        }
        if ui.button(format!("Extend by {bars} Bars")).clicked() {
            act = Some(json!({"action": "extend", "bars": bars}));
        }
        if ui.button(format!("Shorten by {bars} Bars")).clicked() {
            act = Some(json!({"action": "shorten", "bars": bars}));
        }
        if ui.button("Delete Section").on_hover_text("The section before takes it over").clicked() {
            act = Some(json!({"action": "delete"}));
        }
        ui.separator();
        if ui.button("Reset All Sections").on_hover_text("Back to the analysis's sections (when the track loads again)").clicked() {
            act = Some(json!({"action": "reset"}));
        }
        if let Some(mut p) = act {
            p["deck"] = json!(d.id());
            p["at"] = json!(at / sr);
            match app.run("deck.sections", p) {
                Ok(v) if v.get("reload").is_some() => {
                    app.ui.status = format!("Deck {}: the analysis's sections come back when the track loads again", name(d))
                }
                Ok(_) => app.ui.status = format!("Deck {}: sections edited (kept for the track)", name(d)),
                Err(e) => app.ui.status = e,
            }
            ui.close();
        }
    });
}

/// A Camelot key's colour, round the wheel by its number: minor (A) deeper, major (B) lighter.
pub fn key_colour(key: &str) -> Option<Color32> {
    let k = key.trim();
    let split = k.len().checked_sub(1)?;
    let (num, letter) = (k.get(..split)?, k.get(split..)?);
    let n: u32 = num.parse().ok().filter(|n| (1..=12).contains(n))?;
    let major = match letter {
        "A" | "a" => false,
        "B" | "b" => true,
        _ => return None,
    };
    let h = ((n - 1) as f32 / 12.0 + 0.45).fract();
    Some(egui::ecolor::Hsva::new(h, if major { 0.45 } else { 0.72 }, 1.0, 1.0).into())
}

/// A deck's header: its letter, the track's title and artist (with its tempo), the time left
/// (large) with the time played and the bar counter under it, and the key, large in its colour.
fn deck_header(app: &mut SoundApp, ui: &mut Ui, r: Rect, d: DeckId, s: &DeckState, track: Option<&DeckTrack>, position: f64) {
    let t = Tokens::current();
    let i = d.index();
    let tint = tint(d);
    let sr = app.engine.session().sample_rate.as_f64().max(1.0);
    let p = ui.painter();
    let badge = Rect::from_min_size(r.min + vec2(0.0, 2.0), vec2(46.0, 46.0));
    p.rect_filled(badge, 6.0, tint);
    p.text(badge.center(), Align2::CENTER_CENTER, name(d), bold(25.0), Color32::BLACK);
    // The key, large in its colour, at the far right; its source under it.
    let info = app.decks_view.info.get(i).cloned().flatten();
    let key_src = info.as_ref().and_then(|v| v.get("key_source")).and_then(Value::as_str).map(library_browser::source_short).unwrap_or("");
    let key = track.and_then(|t| t.key.clone());
    let key_r = Rect::from_min_size(pos2(r.max.x - 64.0, r.min.y), vec2(64.0, r.height()));
    let kc = key.as_deref().and_then(key_colour).unwrap_or(t.text_dim);
    p.text(pos2(key_r.center().x, key_r.min.y + 1.0), Align2::CENTER_TOP, key.as_deref().unwrap_or("–"), bold(26.0), kc);
    p.text(pos2(key_r.center().x, key_r.max.y - 2.0), Align2::CENTER_BOTTOM, if key.is_some() { key_src } else { "no key" }, bold(9.0), t.text_dim);
    let key_label = key.as_ref().map_or_else(|| format!("Deck {} has no key", name(d)), |k| format!("Deck {} Key {k}", name(d)));
    ui.interact(key_r, Id::new(("decks_key", d.id())), Sense::hover())
        .widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Label, true, &key_label));
    // The time left, large; under it the time played and the bar counter (bar.beat, four lights).
    let mut left_edge = key_r.min.x - 16.0;
    if let Some(tr) = track {
        let total = tr.frames() as f64 / sr;
        let now = position / sr;
        let rate = if s.rate.is_finite() && s.rate > 0.05 { s.rate } else { 1.0 };
        let p = ui.painter();
        let remain = p.text(
            pos2(left_edge, r.min.y - 2.0),
            Align2::RIGHT_TOP,
            format!("-{}", clock_tenths(((total - now) / rate).max(0.0))),
            mono(26.0),
            t.text,
        );
        let line = r.min.y + 34.0;
        let mut x = remain.min.x;
        let el = p.text(pos2(x, line), Align2::LEFT_TOP, clock_tenths(now), mono(14.0), t.text_dim);
        x = el.max.x + 12.0;
        if let Some((bar, beat)) = tr.grid.as_ref().and_then(|g| bar_beat(g.beat_at(position))) {
            let txt = p.text(pos2(x, line), Align2::LEFT_TOP, format!("{bar}.{beat}"), mono(14.0), tint);
            let x0 = txt.max.x + 6.0;
            for k in 0..4u8 {
                let cell = Rect::from_min_size(pos2(x0 + f32::from(k) * 11.0, txt.center().y - 4.0), vec2(8.0, 8.0));
                let fill = match (k + 1 == beat, k) {
                    (true, 0) => Color32::WHITE,
                    (true, _) => tint,
                    _ => t.window_bg,
                };
                p.rect_filled(cell, 2.0, fill);
                p.rect_stroke(cell, 2.0, Stroke::new(1.0, t.border), egui::StrokeKind::Inside);
            }
        }
        left_edge = remain.min.x.min(x - 4.0) - 18.0;
    }
    // Title, and under it the artist and the track's tempo, or what the deck is doing.
    let tx = badge.max.x + 12.0;
    let w = (left_edge - tx).max(40.0);
    let (title, artist) = track.map_or(("No track".to_string(), String::new()), |t| (t.title.clone(), t.artist.clone()));
    let p = ui.painter();
    elided_text(p, pos2(tx, r.min.y), Align2::LEFT_TOP, &title, bold(20.0), if track.is_some() { t.text } else { t.text_dim }, w);
    let (line2, colour) = if app.engine.deck_loading_on(d) {
        ("Analysing…".to_string(), t.accent)
    } else if let Some(e) = app.decks_view.load_error.get(i).cloned().flatten() {
        (e, t.rec)
    } else if let Some(tr) = track {
        let bpm = tr.bpm.map(|b| format!("{}  BPM", trim_bpm(b)));
        let grid = tr.grid_from.map_or_else(|| "no beat grid: sync and loops off".to_string(), |g| grid_source(g).to_string());
        let parts: Vec<String> = [Some(tr.artist.clone()).filter(|a| !a.trim().is_empty()), bpm, Some(grid)].into_iter().flatten().collect();
        (parts.join("   |   "), if tr.grid_from.is_some() { t.text_dim } else { t.rec })
    } else {
        (artist, t.text_dim)
    };
    elided_text(p, pos2(tx, r.min.y + 28.0), Align2::LEFT_TOP, &line2, regular(14.5), colour, w);
}

/// A tempo for reading: whole when it is, else to one place (two when it needs them).
fn trim_bpm(b: f64) -> String {
    if (b - b.round()).abs() < 0.005 {
        format!("{:.0}", b.round())
    } else if (b * 10.0 - (b * 10.0).round()).abs() < 0.05 {
        format!("{b:.1}")
    } else {
        format!("{b:.2}")
    }
}

/// The outer column: SYNC, the tempo now and the pitch, Master Tempo, and the pitch fader.
fn outer_column(app: &mut SoundApp, ui: &mut Ui, r: Rect, d: DeckId, s: &DeckState, track: Option<&DeckTrack>) {
    let t = Tokens::current();
    let n = name(d);
    let tint = tint(d);
    let sync_r = Rect::from_min_size(r.min, vec2(r.width(), 38.0));
    let sync = button(ui, sync_r, "SYNC", s.synced, tint, &format!("Deck {n} Sync"), 15.0);
    learnable(app, ui, &sync, &[(deck_target(d, DeckControl::Sync), "")]);
    if sync.on_hover_text("Beat sync to the other deck (tempo, then phase). Key: S on the focused deck").clicked() {
        run(app, "deck.sync", json!({"deck": d.id(), "on": !s.synced}));
    }
    let bpm = if s.bpm > 0.0 { format!("{:.1}", s.bpm) } else { track.and_then(|t| t.bpm).map_or_else(|| "–".into(), |b| format!("{b:.1}")) };
    let p = ui.painter();
    let b = p.text(pos2(r.center().x, sync_r.max.y + 8.0), Align2::CENTER_TOP, bpm, mono(22.0), if s.synced { tint } else { t.text });
    p.text(pos2(r.center().x, b.max.y + 1.0), Align2::CENTER_TOP, format!("{:+.1} %", s.pitch * 100.0), mono(12.0), t.text_dim);
    let mt_r = Rect::from_min_size(pos2(r.min.x + 10.0, b.max.y + 20.0), vec2(r.width() - 20.0, 22.0));
    let mt = button(ui, mt_r, "MT", s.key_lock, t.accent, &format!("Deck {n} Master Tempo"), 11.0);
    learnable(app, ui, &mt, &[(deck_target(d, DeckControl::MasterTempo), "")]);
    if mt.on_hover_text("Master Tempo (key lock)").clicked() {
        run(app, "deck.master_tempo", json!({"deck": d.id(), "on": !s.key_lock}));
    }
    let fw = 50.0;
    let fr = Rect::from_min_max(pos2(r.center().x - fw / 2.0, mt_r.max.y + 6.0), pos2(r.center().x + fw / 2.0, r.max.y));
    pitch_fader(app, ui, fr, d, s, track);
}

/// The pads: their mode tabs over them, eight square pads in two rows of four, and the row
/// under them (section cues and their bank, or the sampler's volume).
fn pads_block(app: &mut SoundApp, ui: &mut Ui, r: Rect, d: DeckId, s: &DeckState, track: Option<&DeckTrack>) {
    let view = pad_mode_row(app, ui, Rect::from_min_size(r.min, vec2(r.width(), PAD_TABS)), d);
    let foot = Rect::from_min_max(pos2(r.min.x, r.max.y - PAD_TABS), r.max);
    pad_footer(app, ui, foot, d, view);
    let pads = Rect::from_min_max(pos2(r.min.x, r.min.y + PAD_TABS + 6.0), pos2(r.max.x, foot.min.y - 6.0));
    let gap = 6.0;
    let cols = HOT_CUES.div_ceil(2);
    let (cw, rh) = ((pads.width() - gap * (cols as f32 - 1.0)) / cols as f32, (pads.height() - gap) / 2.0);
    for k in 0..HOT_CUES {
        let (col, row) = (k % cols, k / cols);
        let pr = Rect::from_min_size(pos2(pads.min.x + col as f32 * (cw + gap), pads.min.y + row as f32 * (rh + gap)), vec2(cw, rh));
        match view {
            PadView::HotCue => pad(app, ui, pr, d, s, k, track),
            PadView::Sampler => sampler_pad(app, ui, pr, d.index() * sampler::PADS + k),
            PadView::Loop | PadView::Jump | PadView::Fx => perf_pad(app, ui, pr, d, s, k, view, track),
            PadView::Sections => section_pad(app, ui, pr, d, s, k, track),
            PadView::Stems => stem_pad(app, ui, pr, d, s, k),
        }
    }
}

/// Pad `k` of the SECTIONS view: the bank's `k`th section, in its colour, with where it is in
/// the sequence. Click jumps there at the next bar (stopped: at once), SHIFT on the next phrase,
/// Ctrl pre-aligns it, Alt adds it to the sequence.
fn section_pad(app: &mut SoundApp, ui: &mut Ui, r: Rect, d: DeckId, s: &DeckState, k: usize, track: Option<&DeckTrack>) {
    let t = Tokens::current();
    let i = d.index();
    let bank = app.decks_view.section_bank.get(i).copied().unwrap_or(0);
    let idx = bank * HOT_CUES + k;
    let x = track.and_then(|t| t.sections.get(idx));
    let id = Id::new(("decks_section_pad", d.id(), k));
    let resp = ui.interact(r, id, Sense::click());
    let label = format!("Deck {} Section Pad {}", name(d), k + 1);
    let Some(x) = x else {
        pad_tile(ui, r, &resp, Tokens::current().text_dim, false, false, "", "", "—", false);
        resp.widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Button, false, &label));
        return;
    };
    let colour = deck_wave::section_colour(&x.label);
    let here = s.position >= x.start - 1.0 && s.position < x.end;
    let seq = app.engine.deck_seq.get(i).cloned().unwrap_or_default();
    let order: Vec<String> = seq.steps.iter().enumerate().filter(|(_, st)| **st == idx).map(|(n, _)| (n + 1).to_string()).collect();
    let sub = if order.is_empty() { String::new() } else { format!("#{}", order.join(",")) };
    let lit = here && (s.playing || s.previewing);
    pad_tile(ui, r, &resp, colour, true, lit, &(idx + 1).to_string(), &sub, &deck_wave::section_name(&x.label), true);
    if !order.is_empty() && r.width() < 104.0 {
        // Narrow: the steps it is, on a badge at its top right.
        let g = ui.painter().layout_no_wrap(sub.clone(), mono(10.0), Color32::BLACK);
        let b = Rect::from_min_size(pos2(r.max.x - g.size().x - 10.0, r.min.y + 10.0), g.size() + vec2(6.0, 2.0));
        ui.painter().rect_filled(b, 3.0, t.meter_green);
        ui.painter().galley(b.min + vec2(3.0, 1.0), g, Color32::BLACK);
    }
    if here {
        ui.painter().rect_stroke(r.shrink(1.0), 5.0, Stroke::new(2.0, Color32::WHITE.gamma_multiply(0.8)), egui::StrokeKind::Inside);
    }
    resp.widget_info(|| egui::WidgetInfo::selected(egui::WidgetType::Button, true, here, &label));
    let resp = resp.on_hover_text("Jump here at the next bar. SHIFT: on the next phrase. Ctrl: pre-align. Alt: add to the sequence");
    if resp.clicked() {
        let m = ui.input(|inp| inp.modifiers);
        if m.alt {
            run(app, "deck.sequence", json!({"deck": d.id(), "action": "add", "section": idx + 1}));
        } else {
            let when = if m.ctrl {
                "align"
            } else if m.shift {
                "phrase"
            } else {
                "bar"
            };
            let bars = app.decks_view.phrase_bars(d);
            run(app, "deck.section_jump", json!({"deck": d.id(), "section": idx + 1, "when": when, "bars": bars}));
        }
    }
}

/// The stems' colours: vocals, drums, bass, other.
const STEM_COLOURS: [Color32; 4] = [
    Color32::from_rgb(0xf2, 0x5f, 0x8c),
    Color32::from_rgb(0xf2, 0x9a, 0x2e),
    Color32::from_rgb(0x3d, 0x7e, 0xf6),
    Color32::from_rgb(0x2e, 0xc4, 0x6a),
];

/// Pad `k` of the STEMS view: pads 1–4 a stem each (lit while heard; click mutes or brings it
/// back), pads 5–8 solo one (again: all back). SHIFT makes the change on the next phrase; a
/// change waiting for its phrase pulses.
fn stem_pad(app: &mut SoundApp, ui: &mut Ui, r: Rect, d: DeckId, s: &DeckState, k: usize) {
    let stem = k % soundcraft_mix::STEM_COUNT;
    let solo = k >= soundcraft_mix::STEM_COUNT;
    let name_ = soundcraft_mix::STEM_NAMES.get(stem).copied().unwrap_or("");
    let colour = STEM_COLOURS.get(stem).copied().unwrap_or(Color32::GRAY);
    let resp = ui.interact(r, Id::new(("decks_stem_pad", d.id(), k)), Sense::click());
    let bit = 1u8 << stem;
    let heard = s.stem_mute & bit == 0;
    let all = (1u8 << soundcraft_mix::STEM_COUNT) - 1;
    let soloed = s.stem_mute == all & !bit;
    let title = if solo { format!("Solo {}", deck_wave::section_name(name_)) } else { deck_wave::section_name(name_) };
    let lit = if solo { soloed } else { heard };
    pad_tile(ui, r, &resp, colour, s.stems, lit && s.stems, "", if solo { "SOLO" } else { "" }, &title, s.stems);
    // A change waiting for its phrase that changes this pad.
    if let Some((_, m)) = s.stem_pre {
        let changes = if solo { (m == all & !bit) != soloed } else { (m & bit == 0) != heard };
        if changes {
            armed_outline(ui, r);
        }
    }
    let label = format!("Deck {} Stem Pad {}", name(d), k + 1);
    resp.widget_info(|| egui::WidgetInfo::selected(egui::WidgetType::Button, true, lit, &label));
    let resp = resp.on_hover_text(if s.stems {
        "Click: mute or bring back (5–8: solo). SHIFT: on the next phrase"
    } else {
        "This track has no stems: split it first (library: right-click, Split Stems)"
    });
    if resp.clicked() {
        let when = if ui.input(|i| i.modifiers.shift) { "phrase" } else { "now" };
        let bars = app.decks_view.phrase_bars(d);
        let action = if solo { "solo" } else { "toggle" };
        run(app, "deck.stems", json!({"deck": d.id(), "action": action, "stem": name_, "when": when, "bars": bars}));
    }
}

/// The SECTIONS view's footer: the sequence (its steps), ▶ / ■, REPEAT, UNDO and CLEAR.
fn sequence_row(app: &mut SoundApp, ui: &mut Ui, r: Rect, d: DeckId) {
    let t = Tokens::current();
    let i = d.index();
    let seq = app.engine.deck_seq.get(i).cloned().unwrap_or_default();
    let n = name(d);
    let mut at = Along { x: r.min.x, a: true, y: r.min.y, h: r.height() };
    let play_r = at.next(52.0);
    at.gap(4.0);
    let rep_r = at.next(58.0);
    at.gap(4.0);
    let undo_r = at.next(44.0);
    at.gap(4.0);
    let clear_r = at.next(48.0);
    let resp = button(ui, play_r, if seq.playing { "■ SEQ" } else { "▶ SEQ" }, seq.playing, t.meter_green, &format!("Deck {n} Sequence Play"), 10.0);
    if resp.on_hover_text("Play the sequence: each section jumps to the next on the exact sample it ends (Alt+click sections to add them)").clicked()
    {
        run(app, "deck.sequence", json!({"deck": d.id(), "action": if seq.playing { "stop" } else { "play" }}));
    }
    if button(ui, rep_r, "REPEAT", seq.repeat, t.accent, &format!("Deck {n} Sequence Repeat"), 10.0)
        .on_hover_text("Round again from the first step")
        .clicked()
    {
        run(app, "deck.sequence", json!({"deck": d.id(), "action": "repeat", "on": !seq.repeat}));
    }
    if button(ui, undo_r, "UNDO", false, t.accent, &format!("Deck {n} Sequence Undo"), 10.0).on_hover_text("Take the last step off").clicked() {
        run(app, "deck.sequence", json!({"deck": d.id(), "action": "undo"}));
    }
    if button(ui, clear_r, "CLEAR", false, t.accent, &format!("Deck {n} Sequence Clear"), 10.0).clicked() {
        run(app, "deck.sequence", json!({"deck": d.id(), "action": "clear"}));
    }
    // The steps, the one playing bright.
    let x0 = clear_r.max.x + 8.0;
    if x0 < r.max.x - 20.0 {
        let text = if seq.steps.is_empty() {
            "Alt+click sections to sequence them".to_string()
        } else {
            seq.steps
                .iter()
                .enumerate()
                .map(|(k, s)| if seq.playing && k == seq.step { format!("[{}]", s + 1) } else { (s + 1).to_string() })
                .collect::<Vec<_>>()
                .join(" → ")
        };
        elided_text(
            ui.painter(),
            pos2(x0, r.center().y),
            Align2::LEFT_CENTER,
            &text,
            mono(10.5),
            if seq.playing { t.meter_green } else { t.text_dim },
            r.max.x - x0,
        );
    }
}

/// Places keys along a row from the deck's outer edge (Deck A's left, B's right) inwards.
struct Along {
    x: f32,
    a: bool,
    y: f32,
    h: f32,
}

impl Along {
    fn new(row: Rect, d: DeckId) -> Self {
        let a = d == DeckId::A;
        Along { x: if a { row.min.x } else { row.max.x }, a, y: row.min.y, h: row.height() }
    }

    fn next(&mut self, w: f32) -> Rect {
        let r = if self.a {
            Rect::from_min_size(pos2(self.x, self.y), vec2(w, self.h))
        } else {
            Rect::from_min_size(pos2(self.x - w, self.y), vec2(w, self.h))
        };
        self.gap(w);
        r
    }

    fn gap(&mut self, w: f32) {
        self.x += if self.a { w } else { -w };
    }
}

/// A group's caption under it.
fn caption(ui: &Ui, under: Rect, text: &str) {
    let t = Tokens::current();
    ui.painter().text(pos2(under.center().x, under.max.y + 2.0), Align2::CENTER_TOP, text, bold(9.0), t.text_dim);
}

/// The keys along a deck's foot. First row: Play, Cue, the loop (‹ size ›), the phrase jump
/// (◀◀ ▶▶) and Load; second: loop in, out, exit (or reloop), and the beat jump (◀ size ▶).
fn foot_keys(app: &mut SoundApp, ui: &mut Ui, row1: Rect, row2: Rect, d: DeckId, s: &DeckState, track: Option<&DeckTrack>) {
    let t = Tokens::current();
    let loaded = track.is_some();
    let i = d.index();
    let n = name(d);
    let keys = Rect::from_min_size(row1.min, vec2(row1.width(), FOOT_ROW));
    let mut at = Along::new(keys, d);
    let play_r = at.next(86.0);
    at.gap(6.0);
    let cue_r = at.next(86.0);
    let play = button(ui, play_r, "", s.playing, t.transport_play, &format!("Deck {n} Play"), 16.0);
    // The icon, drawn: a triangle, or two bars while playing.
    let (c, ink) = (play_r.center(), if s.playing { t.text_dark } else { t.text });
    if s.playing {
        for dx in [-7.0, 3.0] {
            ui.painter().rect_filled(Rect::from_min_size(pos2(c.x + dx, c.y - 10.0), vec2(5.0, 20.0)), 1.0, ink);
        }
    } else {
        ui.painter().add(egui::Shape::convex_polygon(
            vec![pos2(c.x - 8.0, c.y - 12.0), pos2(c.x + 12.0, c.y), pos2(c.x - 8.0, c.y + 12.0)],
            ink,
            Stroke::NONE,
        ));
    }
    learnable(app, ui, &play, &[(deck_target(d, DeckControl::Play), "")]);
    let armed_play = matches!(s.pre, Some(PreTrigger::Play { .. } | PreTrigger::Stop { .. }));
    if armed_play {
        armed_outline(ui, play_r);
    }
    let tip = if s.playing {
        "Pause (Space when this deck is focused). SHIFT+click: stop at the next phrase"
    } else {
        "Play (Space when this deck is focused). SHIFT+click: play on the other deck's next phrase"
    };
    if play.on_hover_text(tip).clicked() && loaded {
        app.decks_view.focus = i;
        if ui.input(|inp| inp.modifiers.shift) {
            match (armed_play, s.playing) {
                (true, _) => pre_trigger(app, d, "cancel", json!({})),
                (false, true) => pre_trigger(app, d, "stop", json!({})),
                (false, false) => pre_trigger(app, d, "play", json!({})),
            }
        } else if s.playing {
            run(app, "deck.pause", json!({"deck": d.id()}));
        } else {
            match app.run("deck.play", json!({"deck": d.id()})) {
                Ok(v) if v.get("late_beats").and_then(Value::as_f64).is_some_and(|l| l > 0.0) => {
                    app.ui.status = format!(
                        "Deck {n}: started {:.2} beats late, caught up on the {}",
                        v["late_beats"].as_f64().unwrap_or(0.0),
                        v["start"].as_str().unwrap_or("bar")
                    );
                }
                Ok(v) if v.get("start").is_some() => {
                    app.ui.status = format!("Deck {n}: starts on the other deck's next {}", v["start"].as_str().unwrap_or("bar"));
                }
                Ok(_) => {}
                Err(e) => app.ui.status = e,
            }
        }
    }
    let cue = button(ui, cue_r, "CUE", s.previewing, t.accent, &format!("Deck {n} Cue"), 16.0).on_hover_text(format!(
        "Stopped: sets the cue here and plays while held. Playing: back to the cue, paused. Key: {}",
        if d == DeckId::A { "Q" } else { "W" }
    ));
    learnable(app, ui, &cue, &[(deck_target(d, DeckControl::Cue), "")]);
    if loaded {
        pointer_hold(app, ui, &cue, d, Held::Cue, false);
    }
    // The loop: ‹ halves (the loop playing, else the size), › doubles; the size starts or ends one.
    at.gap(18.0);
    let size_k = app.decks_view.loop_size.get(i).copied().flatten().unwrap_or(DEFAULT_LOOP_SIZE).min(LOOP_SIZES.len() - 1);
    let size = LOOP_SIZES.get(size_k).copied().unwrap_or(4.0);
    let loop_beats = loop_length(app, d, s);
    let (l_r, c_r, r_r) = if d == DeckId::A {
        let a = at.next(36.0);
        let b = at.next(58.0);
        (a, b, at.next(36.0))
    } else {
        let c = at.next(36.0);
        let b = at.next(58.0);
        (at.next(36.0), b, c)
    };
    caption(ui, Rect::from_min_max(l_r.min, r_r.max), "LOOP");
    let step_size = |app: &mut SoundApp, by: i32| {
        let k = (size_k as i32 + by).clamp(0, LOOP_SIZES.len() as i32 - 1) as usize;
        if let Some(x) = app.decks_view.loop_size.get_mut(i) {
            *x = Some(k);
        }
    };
    let halve = button(ui, l_r, "‹", false, t.accent, &format!("Deck {n} Loop Halve"), 18.0);
    learnable(app, ui, &halve, &[(deck_target(d, DeckControl::LoopHalve), "")]);
    if halve.on_hover_text("Halve the loop (or the size of the next one)").clicked() {
        step_size(app, -1);
        if s.loop_on {
            run(app, "deck.loop", json!({"deck": d.id(), "action": "halve"}));
        }
    }
    let on = loop_beats.is_some_and(|b| (b - size).abs() < 0.01);
    let lb =
        button(ui, c_r, &fraction(size), on || s.loop_on, Color32::from_rgb(0x2e, 0xc4, 0x6a), &format!("Deck {n} Loop {}", beats_label(size)), 17.0);
    learnable(app, ui, &lb, &[(deck_target(d, DeckControl::Loop4), "")]);
    if lb.on_hover_text(format!("A {}-beat loop (again: exit). SHIFT+click: from the next phrase", beats_label(size))).clicked() {
        if ui.input(|inp| inp.modifiers.shift) && s.playing && !s.loop_on {
            pre_trigger(app, d, "loop", json!({"beats": size}));
        } else if s.loop_on {
            run(app, "deck.loop", json!({"deck": d.id(), "action": "exit"}));
        } else {
            run(app, "deck.loop", json!({"deck": d.id(), "beats": size}));
        }
    }
    let double = button(ui, r_r, "›", false, t.accent, &format!("Deck {n} Loop Double"), 18.0);
    learnable(app, ui, &double, &[(deck_target(d, DeckControl::LoopDouble), "")]);
    if double.on_hover_text("Double the loop (or the size of the next one)").clicked() {
        step_size(app, 1);
        if s.loop_on {
            run(app, "deck.loop", json!({"deck": d.id(), "action": "double"}));
        }
    }
    // The phrase jump: a phrase (of the deck's phrase length) back or on.
    at.gap(18.0);
    let bars = app.decks_view.phrase_bars(d);
    let (back_r, fwd_r) = if d == DeckId::A {
        let a = at.next(52.0);
        (a, at.next(52.0))
    } else {
        let b = at.next(52.0);
        (at.next(52.0), b)
    };
    caption(ui, Rect::from_min_max(back_r.min, fwd_r.max), &format!("PHRASE {bars}"));
    let beats = f64::from(bars) * 4.0;
    if button(ui, back_r, "◀◀", false, t.accent, &format!("Deck {n} Phrase Jump Back"), 13.0)
        .on_hover_text(format!("Back a phrase ({bars} bars)"))
        .clicked()
        && loaded
    {
        run(app, "deck.beatjump", json!({"deck": d.id(), "beats": -beats}));
    }
    if button(ui, fwd_r, "▶▶", false, t.accent, &format!("Deck {n} Phrase Jump Forward"), 13.0)
        .on_hover_text(format!("On a phrase ({bars} bars)"))
        .clicked()
        && loaded
    {
        run(app, "deck.beatjump", json!({"deck": d.id(), "beats": beats}));
    }
    // Load, at the inner end.
    let load_r = if d == DeckId::A {
        Rect::from_min_max(pos2((keys.max.x - 84.0).max(at.x + 8.0), keys.min.y + 6.0), pos2(keys.max.x, keys.max.y - 6.0))
    } else {
        Rect::from_min_max(pos2(keys.min.x, keys.min.y + 6.0), pos2((keys.min.x + 84.0).min(at.x - 8.0), keys.max.y - 6.0))
    };
    // Load Lock: the deck is heard (playing, or a cue preview).
    let locked = s.playing || s.previewing;
    let load_resp =
        button(ui, load_r, if locked { "LOCKED" } else { "LOAD" }, false, t.accent, &format!("Deck {n} Load"), if locked { 10.0 } else { 12.0 });
    learnable(app, ui, &load_resp, &[(deck_target(d, DeckControl::Load), "")]);
    if locked {
        ui.painter().rect_stroke(load_r, 3.0, Stroke::new(2.0, t.rec), egui::StrokeKind::Inside);
    }
    // The deck-has-track light.
    ui.painter().circle_filled(pos2(load_r.min.x + 8.0, load_r.min.y + 8.0), 3.0, if loaded { t.meter_green } else { t.meter_bg });
    let tip = if locked {
        format!("Deck {n} is playing: Load Lock. Shift+click loads anyway (it fades out first)")
    } else {
        format!("Load the selected library track on Deck {n}")
    };
    if load_resp.on_hover_text(tip).clicked() {
        let force = ui.input(|i| i.modifiers.shift);
        if let Some(p) = app.decks_view.browser.selected_path() {
            load(app, &p, Some(d), force);
        } else {
            app.ui.status = "Pick a track in the library first".into();
        }
    }
    // Row 2: loop in, out, exit or reloop; the beat jump at the inner end.
    let mut at = Along::new(row2, d);
    for (text, action, tip, control) in
        [("IN", "in", "Loop in here", DeckControl::LoopIn), ("OUT", "out", "Loop out here: the loop starts", DeckControl::LoopOut)]
    {
        let r = at.next(72.0);
        at.gap(6.0);
        let lb = button(ui, r, text, false, t.accent, &format!("Deck {n} Loop {text}"), 13.0);
        learnable(app, ui, &lb, &[(deck_target(d, control), "")]);
        if lb.on_hover_text(tip).clicked() {
            run(app, "deck.loop", json!({"deck": d.id(), "action": action}));
        }
    }
    let ex = at.next(100.0);
    let (text, action) = if s.loop_on { ("EXIT", "exit") } else { ("RELOOP", "reloop") };
    let exit = button(ui, ex, text, s.loop_on, Color32::from_rgb(255, 170, 40), &format!("Deck {n} Loop Exit"), 12.0);
    learnable(app, ui, &exit, &[(deck_target(d, DeckControl::Reloop), "")]);
    if exit.on_hover_text("Leave the loop, or go back into the last one").clicked() {
        run(app, "deck.loop", json!({"deck": d.id(), "action": action}));
    }
    at.gap(6.0);
    let pl = at.next(110.0);
    let bars = app.decks_view.phrase_bars(d);
    if button(ui, pl, "LOOP PHRASE", false, Color32::from_rgb(0x2e, 0xc4, 0x6a), &format!("Deck {n} Phrase Loop"), 11.0)
        .on_hover_text(format!("Loop the phrase playing ({bars} bars, from its first bar)"))
        .clicked()
        && loaded
    {
        run(app, "deck.phrase_loop", json!({"deck": d.id(), "bars": bars}));
    }
    let jump = jump_beats(app, d);
    let inner_end = if d == DeckId::A { row2.max.x } else { row2.min.x };
    let mut jr = Along { x: inner_end, a: d != DeckId::A, y: row2.min.y, h: row2.height() };
    let (fwd, size_r, back) = (jr.next(44.0), jr.next(50.0), jr.next(44.0));
    // Deck A's run from the right, B's from the left: ◀ is on the left on both.
    let (back, fwd) = if d == DeckId::A { (back, fwd) } else { (fwd, back) };
    let label_x = if d == DeckId::A { back.min.x - 8.0 } else { fwd.max.x + 8.0 };
    ui.painter().text(
        pos2(label_x, row2.center().y),
        if d == DeckId::A { Align2::RIGHT_CENTER } else { Align2::LEFT_CENTER },
        "JUMP",
        bold(10.0),
        t.text_dim,
    );
    let jb = button(ui, back, "◀", false, t.accent, &format!("Deck {n} Beat Jump Back"), 12.0);
    learnable(app, ui, &jb, &[(deck_target(d, DeckControl::JumpBack), "")]);
    if jb.on_hover_text(format!("Jump {jump:.0} beats back (key: comma)")).clicked() {
        run(app, "deck.beatjump", json!({"deck": d.id(), "beats": -jump}));
    }
    if button(ui, size_r, &format!("{jump:.0}"), false, t.accent, &format!("Deck {n} Beat Jump Size"), 13.0)
        .on_hover_text("Beats a jump moves (click for the next size)")
        .clicked()
    {
        let k = app.decks_view.jump.get(i).copied().flatten().unwrap_or(DEFAULT_JUMP);
        if let Some(j) = app.decks_view.jump.get_mut(i) {
            *j = Some((k + 1) % JUMPS.len());
        }
    }
    let jf = button(ui, fwd, "▶", false, t.accent, &format!("Deck {n} Beat Jump Forward"), 12.0);
    learnable(app, ui, &jf, &[(deck_target(d, DeckControl::JumpForward), "")]);
    if jf.on_hover_text(format!("Jump {jump:.0} beats on (key: full stop)")).clicked() {
        run(app, "deck.beatjump", json!({"deck": d.id(), "beats": jump}));
    }
}

/// A pad: its background (in `colour` while `lit`, faintly while `set`), a stripe of `colour`
/// along its top when set, `tag` in a chip at its top left, `sub` at its top right and `title`
/// along its foot. Dim while not `enabled`.
#[allow(clippy::too_many_arguments)]
fn pad_tile(ui: &Ui, r: Rect, resp: &Response, colour: Color32, set: bool, lit: bool, tag: &str, sub: &str, title: &str, enabled: bool) {
    let t = Tokens::current();
    let p = ui.painter();
    let bg = if lit {
        colour.gamma_multiply(0.5)
    } else if resp.hovered() && enabled {
        shade(t.button_hi, 0.05)
    } else if set {
        colour.gamma_multiply(0.14)
    } else {
        t.window_bg
    };
    p.rect_filled(r, 5.0, bg);
    p.rect_stroke(r, 5.0, Stroke::new(1.0, if set { colour.gamma_multiply(0.55) } else { t.border }), egui::StrokeKind::Inside);
    if set {
        p.rect_filled(Rect::from_min_size(r.min + vec2(1.0, 1.0), vec2(r.width() - 2.0, 4.0)), 2.0, colour);
    }
    let small = r.height() < 56.0;
    let chip_s = if small { (r.height() - 12.0).clamp(14.0, 22.0) } else { 24.0 };
    let mut title_x = r.min.x + 10.0;
    if !tag.is_empty() {
        let chip = Rect::from_min_size(r.min + vec2(8.0, if small { (r.height() - chip_s) / 2.0 } else { 12.0 }), vec2(chip_s, chip_s));
        if set {
            p.rect_filled(chip, 4.0, colour);
        } else {
            p.rect_stroke(chip, 4.0, Stroke::new(1.0, colour.gamma_multiply(if enabled { 0.7 } else { 0.3 })), egui::StrokeKind::Inside);
        }
        p.text(
            chip.center(),
            Align2::CENTER_CENTER,
            tag,
            bold(13.0),
            if set { Color32::BLACK } else { colour.gamma_multiply(if enabled { 1.0 } else { 0.4 }) },
        );
        if small {
            title_x = chip.max.x + 8.0;
        }
    }
    if !sub.is_empty() && !small && r.width() >= 104.0 {
        p.text(pos2(r.max.x - 8.0, r.min.y + 13.0), Align2::RIGHT_TOP, sub, mono(10.0), t.text_dim);
    }
    let ink = if !enabled {
        t.text_dim.gamma_multiply(0.5)
    } else if lit {
        Color32::WHITE
    } else if set {
        t.text
    } else {
        t.text_dim.gamma_multiply(0.7)
    };
    let (pos, align) = if small { (pos2(title_x, r.center().y), Align2::LEFT_CENTER) } else { (pos2(title_x, r.max.y - 10.0), Align2::LEFT_BOTTOM) };
    elided_text(p, pos, align, title, if set || lit { bold(14.0) } else { regular(13.0) }, ink, (r.max.x - title_x - 8.0).max(8.0));
}

/// The loop's length in beats, while one is set.
fn loop_length(app: &SoundApp, d: DeckId, s: &DeckState) -> Option<f64> {
    let (a, b) = (s.loop_in?, s.loop_out?);
    if !s.loop_on {
        return None;
    }
    let g = app.engine.deck_tracks.get(d.index())?.as_ref()?.grid.as_ref()?;
    Some(g.beat_at(b) - g.beat_at(a))
}

/// The names of hot cues A–D when they come from a DJ set or mixforge.
const CUE_NAMES: [&str; 4] = ["Mix in", "Bass hit", "Mix out", "Bass gone"];

/// What hot cue `slot` is called: the set's or mixforge's name while it is still at the cue they
/// gave it, else the section starting there, else its time.
fn cue_name(slot: usize, s: &DeckState, track: Option<&DeckTrack>, sr: f64) -> Option<String> {
    let at = s.hot.get(slot).copied().flatten()?;
    let given = track.and_then(|t| t.cues.get(slot).copied().flatten());
    if let Some(n) = CUE_NAMES.get(slot).filter(|_| given.is_some_and(|g| (at - g).abs() < 1.0)) {
        return Some((*n).to_string());
    }
    let beat = track.and_then(|t| t.grid.as_ref()).map_or(0.25 * sr, |g| g.period_at(at) / 2.0);
    if let Some(x) = track.and_then(|t| deck_wave::section_at(t, at, beat)) {
        return Some(deck_wave::section_name(&x.label));
    }
    Some(library_browser::clock(at / sr))
}

/// A hot cue row: its letter in its colour, then its name (or a dash while empty). Click: jump
/// (held while stopped: plays from it) or set; Shift+click or right-click clears.
fn pad(app: &mut SoundApp, ui: &mut Ui, r: Rect, d: DeckId, s: &DeckState, slot: usize, track: Option<&DeckTrack>) {
    let t = Tokens::current();
    let at = s.hot.get(slot).copied().flatten();
    let set = at.is_some();
    // A cue on a section's start takes the section's colour (as ✦ SECTIONS puts them).
    let half_beat = track.and_then(|t| t.grid.as_ref()).zip(at).map_or(1.0, |(g, a)| g.period_at(a) / 2.0);
    let colour = at
        .and_then(|a| track.and_then(|t| deck_wave::section_at(t, a, half_beat)))
        .map_or_else(|| hot_cue_colour(slot), |x| deck_wave::section_colour(&x.label));
    let letter = hot_cue_letter(slot);
    let label = format!("Deck {} Hot Cue {letter}", name(d));
    let resp = ui.interact(r, Id::new(("decks_pad", d.id(), slot)), Sense::click());
    let down = resp.is_pointer_button_down_on();
    let sr = app.engine.session().sample_rate.as_f64().max(1.0);
    let cue = cue_name(slot, s, track, sr);
    let saved = s.hot_loop.get(slot).copied().flatten();
    let time = match saved {
        Some(b) if b >= 4.0 => format!("LOOP {}", beats_label(b / 4.0)),
        Some(b) => format!("LOOP {}b", beats_label(b)),
        None => at.map(|a| library_browser::clock(a / sr)).unwrap_or_default(),
    };
    pad_tile(ui, r, &resp, colour, set, down && set, &letter.to_string(), &time, cue.as_deref().unwrap_or("—"), true);
    let on = set;
    resp.widget_info(|| egui::WidgetInfo::selected(egui::WidgetType::Button, true, on, &label));
    let tip = match cue {
        Some(n) => format!("{n}: jump (held while stopped: plays from it). Shift+click clears (or right-click, Clear Hot Cue). Key: {}", slot + 1),
        None => format!("Set a hot cue here. Key: {}", slot + 1),
    };
    let resp = resp.on_hover_text(tip);
    // The right-click menu: Clear, and MIDI Learn of the pad and of its clear.
    let n = u8::try_from(slot + 1).unwrap_or(1);
    let clear = format!("Clear Hot Cue {letter}");
    let targets = [(deck_target(d, DeckControl::HotCue { n }), ""), (deck_target(d, DeckControl::HotCueClear { n }), clear.as_str())];
    if let Some(l) = &app.midi_learn.learning
        && targets.iter().any(|(t, _)| t == l)
    {
        ui.painter().rect_stroke(r.expand(2.0), 4.0, Stroke::new(2.0, t.accent), egui::StrokeKind::Outside);
    }
    resp.context_menu(|ui| {
        learn_menu(app, ui, &targets);
        if set && track.is_some() {
            ui.separator();
            ui.menu_button("Saved Loop", |ui| {
                for (text, beats) in [
                    ("Off", None),
                    ("1 Bar", Some(4.0)),
                    ("2 Bars", Some(8.0)),
                    ("4 Bars", Some(16.0)),
                    ("8 Bars", Some(32.0)),
                    ("16 Bars", Some(64.0)),
                ] {
                    if ui
                        .radio(saved == beats, text)
                        .on_hover_text("The pad loops from its cue this long when pressed (kept for the track)")
                        .clicked()
                    {
                        run(app, "deck.hotcue", json!({"deck": d.id(), "n": slot + 1, "action": "loop", "beats": beats}));
                        ui.close();
                    }
                }
            });
            if ui.button(&clear).clicked() {
                run(app, "deck.hotcue", json!({"deck": d.id(), "n": slot + 1, "action": "clear"}));
                ui.close();
            }
        }
    });
    if track.is_none() {
        return;
    }
    let armed = matches!(s.pre, Some(PreTrigger::Jump { to, .. }) if at.is_some_and(|a| (a - to).abs() < 1.0));
    if armed {
        armed_outline(ui, r);
    }
    let shift = ui.input(|inp| inp.modifiers.shift);
    // Playing, Ctrl pre-aligns it (it lands on the next phrase's start), SHIFT pre-triggers a
    // jump to it on the next phrase (again: off); stopped, SHIFT clears the pad.
    if ui.input(|inp| inp.modifiers.ctrl) && s.playing && set {
        if resp.clicked() {
            pre_trigger(app, d, "align", json!({"hotcue": slot + 1}));
        }
        return;
    }
    if shift && s.playing && set {
        if resp.clicked() {
            if armed {
                pre_trigger(app, d, "cancel", json!({}));
            } else {
                pre_trigger(app, d, "jump", json!({"hotcue": slot + 1}));
            }
        }
        return;
    }
    pointer_hold(app, ui, &resp, d, Held::Pad { slot, release: set }, shift);
}

/// The pads' mode switch over a deck's pads: HOT CUE | SAMPLER, and in sampler mode the
/// sampler's volume (drag sideways; double-click: its default). Returns the mode to draw.
fn pad_mode_row(app: &mut SoundApp, ui: &mut Ui, r: Rect, d: DeckId) -> PadView {
    let t = Tokens::current();
    let i = d.index();
    let view = app.decks_view.pad_view.get(i).copied().unwrap_or_default();
    let tabs = [
        ("HOT CUE", "CUE", PadView::HotCue),
        ("SECTIONS", "SECT", PadView::Sections),
        ("LOOP", "LOOP", PadView::Loop),
        ("JUMP", "JUMP", PadView::Jump),
        ("FX", "FX", PadView::Fx),
        ("STEMS", "STEM", PadView::Stems),
        ("SAMPLER", "SMPL", PadView::Sampler),
    ];
    let w = (r.width() - 4.0 * (tabs.len() as f32 - 1.0)) / tabs.len() as f32;
    for (k, (label, short, v)) in tabs.into_iter().enumerate() {
        let b = Rect::from_min_size(pos2(r.min.x + k as f32 * (w + 4.0), r.min.y), vec2(w, r.height()));
        let text = if w < 60.0 { short } else { label };
        let resp = button(ui, b, text, view == v, t.accent, &format!("Deck {} pads: {label}", name(d)), 10.0);
        if resp.clicked()
            && let Some(x) = app.decks_view.pad_view.get_mut(i)
        {
            *x = v;
        }
    }
    app.decks_view.pad_view.get(i).copied().unwrap_or_default()
}

/// The row under the pads: in hot cue view the section cues and their bank, in sampler view the
/// sampler's volume.
fn pad_footer(app: &mut SoundApp, ui: &mut Ui, r: Rect, d: DeckId, view: PadView) {
    let t = Tokens::current();
    if view == PadView::Sections {
        sequence_row(app, ui, r, d);
    }
    if view == PadView::Stems {
        let (s, _) = deck(app, d);
        let all_r = Rect::from_min_size(r.min, vec2(70.0_f32.min(r.width()), r.height()));
        if button(ui, all_r, "ALL ON", false, t.accent, &format!("Deck {} Stems All On", name(d)), 10.0).on_hover_text("Every stem back").clicked() {
            run(app, "deck.stems", json!({"deck": d.id(), "action": "all"}));
        }
        let note = if s.stems { "SHIFT: on the next phrase" } else { "No stems: split the track first (library right-click)" };
        elided_text(
            ui.painter(),
            pos2(all_r.max.x + 8.0, r.center().y),
            Align2::LEFT_CENTER,
            note,
            regular(10.5),
            t.text_dim,
            (r.max.x - all_r.max.x - 10.0).max(10.0),
        );
    }
    if view == PadView::HotCue {
        section_buttons(app, ui, Rect::from_min_size(r.min, vec2(148.0_f32.min(r.width()), r.height())), d);
        if r.width() > 230.0 {
            magic_button(app, ui, Rect::from_min_max(pos2(r.min.x + 154.0, r.min.y), pos2((r.min.x + 154.0 + 120.0).min(r.max.x), r.max.y)), d);
        }
    }
    if view == PadView::Sampler {
        let vr = Rect::from_min_max(pos2(r.max.x - 120.0, r.min.y), r.max);
        let id = Id::new(("sampler_volume", d.id()));
        let resp = ui.interact(vr, id, Sense::click_and_drag());
        let db = shown_value(app, id, app.engine.sampler.volume_db);
        let p = ui.painter();
        p.rect_filled(vr, 3.0, if resp.hovered() || resp.dragged() { t.button_hi } else { t.window_bg });
        let (lo, hi) = sampler::VOLUME_DB;
        let fill = ((db - lo) / (hi - lo)).clamp(0.0, 1.0);
        p.rect_filled(Rect::from_min_size(vr.min, vec2(vr.width() * fill, vr.height())), 3.0, t.accent.gamma_multiply(0.35));
        let txt = if db <= lo { "VOL  off".to_string() } else { format!("VOL  {db:.0} dB") };
        p.text(vr.center(), Align2::CENTER_CENTER, txt, mono(10.5), t.text);
        resp.widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Slider, true, "Sampler Volume"));
        let mut to = None;
        if resp.dragged() {
            to = Some((db + resp.drag_delta().x * 0.25).clamp(lo, hi));
        }
        if resp.double_clicked() {
            to = Some(sampler::DEFAULT_VOLUME_DB);
        }
        hold_value(app, id, &resp, to);
        if let Some(v) = to {
            run(app, "sampler.volume", json!({"db": f64::from(v).round()}));
        }
        resp.on_hover_text("The sampler's volume: drag sideways (double-click: −3 dB)");
    }
}

/// Beat loop pads (beats): ¼ ½ 1 2 down the left, 4 8 16 32 down the right.
const LOOP_PADS: [f64; 8] = [0.25, 0.5, 1.0, 2.0, 4.0, 8.0, 16.0, 32.0];
/// Beat jump pad sizes (beats): back down the left, on down the right.
const JUMP_PADS: [f64; 4] = [1.0, 4.0, 16.0, 32.0];
/// FX pads: (effect, beats, name). Held, the Beat FX play on the deck; let go, they stop (a
/// tail rings on).
const FX_PADS: [(&str, f64, &str); 8] = [
    ("echo", 0.5, "Echo ½"),
    ("echo", 1.0, "Echo 1"),
    ("roll", 0.25, "Roll ¼"),
    ("roll", 0.125, "Roll ⅛"),
    ("trans", 0.25, "Trans ¼"),
    ("spiral", 0.5, "Spiral ½"),
    ("filter", 4.0, "Sweep 4"),
    ("reverb", 1.0, "Reverb 1"),
];

/// A FX pad held: its deck and pad.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FxHold {
    deck: DeckId,
    pad: usize,
}

/// A performance pad (loop, jump or FX): its name, lit or not. Returns whether it was pressed
/// this frame (pads play on the press).
fn perf_cell(ui: &mut Ui, r: Rect, id: Id, name: &str, colour: Color32, lit: bool, enabled: bool, label: &str) -> bool {
    let resp = ui.interact(r, id, Sense::click());
    pad_tile(ui, r, &resp, colour, true, lit, "", "", name, enabled);
    resp.widget_info(|| egui::WidgetInfo::selected(egui::WidgetType::Button, enabled, lit, label));
    enabled && resp.hovered() && ui.input(|i| i.pointer.primary_pressed())
}

/// Pad `k` (0–7) of deck `d` in the loop, jump or FX view.
fn perf_pad(app: &mut SoundApp, ui: &mut Ui, r: Rect, d: DeckId, s: &DeckState, k: usize, view: PadView, track: Option<&DeckTrack>) {
    let gridded = track.is_some_and(|t| t.grid.is_some());
    let id = Id::new(("decks_perf_pad", d.id(), k));
    let deck = name(d);
    match view {
        PadView::Loop => {
            let Some(&b) = LOOP_PADS.get(k) else { return };
            let playing = loop_length(app, d, s).is_some_and(|x| (x - b).abs() < 1e-6) && s.loop_on;
            let label = format!("Deck {deck} Loop Pad {}", beats_label(b));
            if perf_cell(
                ui,
                r,
                id,
                &format!("{} beat{}", fraction(b), if b > 1.0 { "s" } else { "" }),
                Color32::from_rgb(0x2e, 0xc4, 0x6a),
                playing,
                gridded,
                &label,
            ) {
                if playing {
                    run(app, "deck.loop", json!({"deck": d.id(), "action": "exit"}));
                } else if ui.input(|inp| inp.modifiers.shift) && s.playing {
                    pre_trigger(app, d, "loop", json!({"beats": b}));
                } else {
                    run(app, "deck.loop", json!({"deck": d.id(), "beats": b}));
                }
            }
        }
        PadView::Jump => {
            let cols = HOT_CUES.div_ceil(2);
            let (col, row) = (k % cols, k / cols);
            let Some(&b) = JUMP_PADS.get(col) else { return };
            let beats = if row == 0 { -b } else { b };
            let name_ = if beats < 0.0 { format!("◀ {}", beats_label(b)) } else { format!("{} ▶", beats_label(b)) };
            let label = format!("Deck {deck} Jump Pad {}", beats_label(beats));
            if perf_cell(ui, r, id, &name_, Color32::from_rgb(0x3d, 0x7e, 0xf6), false, track.is_some(), &label) {
                run(app, "deck.beatjump", json!({"deck": d.id(), "beats": beats}));
            }
        }
        PadView::Fx => {
            let Some(&(effect, beats, title)) = FX_PADS.get(k) else { return };
            let held = app.decks_view.fx_hold == Some(FxHold { deck: d, pad: k });
            let label = format!("Deck {deck} FX Pad {title}");
            if perf_cell(ui, r, id, title, Color32::from_rgb(0x7c, 0x5c, 0xff), held, track.is_some(), &label) {
                // Held: the Beat FX on this deck, this effect and length, until let go.
                run(app, "deck.fx_select", json!({"effect": effect}));
                run(app, "deck.fx_beat", json!({"beats": beats}));
                run(app, "deck.fx_channel", json!({"channel": d.id()}));
                run(app, "deck.fx_on", json!({"on": true}));
                app.decks_view.fx_hold = Some(FxHold { deck: d, pad: k });
            }
        }
        PadView::HotCue | PadView::Sections | PadView::Stems | PadView::Sampler => {}
    }
}

/// Beats as a fraction where they are one (¼, ½, ⅛).
fn fraction(b: f64) -> String {
    match b {
        x if (x - 0.125).abs() < 1e-9 => "⅛".into(),
        x if (x - 0.25).abs() < 1e-9 => "¼".into(),
        x if (x - 0.5).abs() < 1e-9 => "½".into(),
        x => beats_label(x),
    }
}

/// A FX pad let go (the pointer came up anywhere): the Beat FX go off.
fn release_fx_pad(app: &mut SoundApp, ctx: &egui::Context) {
    if app.decks_view.fx_hold.is_some() && !ctx.input(|i| i.pointer.primary_down()) {
        app.decks_view.fx_hold = None;
        run(app, "deck.fx_on", json!({"on": false}));
    }
}

/// The ✦ SECTIONS button (hot cues on the track's sections, the bank shown) and the bank it puts
/// on the pads (click: the next bank). Right-click ✦: replace every pad, the user's own too.
fn section_buttons(app: &mut SoundApp, ui: &mut Ui, r: Rect, d: DeckId) {
    let t = Tokens::current();
    let i = d.index();
    let track = app.engine.deck_tracks.get(i).cloned().flatten();
    let n = track.as_ref().map_or(0, |t| t.sections.len());
    let banks = n.div_ceil(HOT_CUES).max(1);
    let bank = app.decks_view.section_bank.get(i).copied().unwrap_or(0).min(banks - 1);
    let star = Rect::from_min_size(r.min, vec2(84.0, r.height()));
    let resp = button(ui, star, "SECTIONS", false, t.accent, &format!("Deck {} Hot Cues on Sections", name(d)), 10.0);
    let apply = |app: &mut SoundApp, bank: usize, replace: bool| {
        run(app, "deck.section_cues", json!({"deck": d.id(), "bank": bank + 1, "replace": replace}));
    };
    if resp.clicked() && n > 0 {
        apply(app, bank, false);
    }
    let resp = resp.on_hover_text(if n == 0 {
        "The track's sections onto the pads (this track has none: they need its beat grid analysed)".to_string()
    } else {
        format!("Put the track's sections onto the pads ({n} sections; pads with your own cues are kept: right-click to replace them too)")
    });
    resp.context_menu(|ui| {
        if ui.button("Replace All Pads with Sections").clicked() {
            apply(app, bank, true);
            ui.close();
        }
    });
    let b = Rect::from_min_max(pos2(star.max.x + 4.0, r.min.y), r.max);
    let letter = char::from(b'A'.saturating_add(u8::try_from(bank).unwrap_or(0)));
    let resp = button(ui, b, &format!("BANK {letter}"), false, t.accent, &format!("Deck {} Section Bank", name(d)), 10.0);
    if resp.clicked() && banks > 1 {
        let next = (bank + 1) % banks;
        if let Some(x) = app.decks_view.section_bank.get_mut(i) {
            *x = next;
        }
        apply(app, next, false);
    }
    resp.on_hover_text(format!("Sections {}–{} of {n} (click: the next 8)", bank * HOT_CUES + 1, ((bank + 1) * HOT_CUES).min(n)));
}

/// How a loaded sample plays, for the status line ("loop, 16 beats" or "one-shot").
pub fn sample_mode_label(v: &Value) -> String {
    match v.get("mode").and_then(Value::as_str) {
        Some("loop") => format!("loop, {} beats", beats_label(v.get("beats").and_then(Value::as_f64).unwrap_or(4.0))),
        _ => "one-shot".into(),
    }
}

/// A sampler pad (slot 0–15): its number, sample, mode and progress. Click plays it (again);
/// Shift+click stops it; a library track dropped on it loads it; right-click: load the library's
/// selected track, one-shot or loop, the loop's length, stop, clear.
fn sampler_pad(app: &mut SoundApp, ui: &mut Ui, r: Rect, slot: usize) {
    let info = app.engine.sampler.slots.get(slot).cloned().flatten();
    let st = app.engine.deck_status.sampler.slots.get(slot).copied().unwrap_or_default();
    let loading = app.engine.sampler.loading(slot);
    let looped = info.as_ref().is_some_and(|x| x.mode == SampleMode::Loop);
    let colour = if looped { Color32::from_rgb(70, 200, 190) } else { Color32::from_rgb(240, 150, 60) };
    let label = format!("Sampler Pad {}", slot + 1);
    let resp = ui.interact(r, Id::new(("sampler_pad", slot)), Sense::click());
    let live = st.playing || st.armed;
    let badge = match &info {
        Some(x) if x.mode == SampleMode::Loop => format!("LOOP {}", beats_label(x.beats)),
        Some(_) => "1-SHOT".to_string(),
        None => String::new(),
    };
    let title = match (&info, loading) {
        (_, true) => "Loading…".to_string(),
        (Some(x), _) => x.sample.title.clone(),
        (None, _) => "— drop a sample —".to_string(),
    };
    pad_tile(ui, r, &resp, colour, info.is_some(), live, &(slot + 1).to_string(), &badge, &title, true);
    let p = ui.painter();
    if st.playing {
        let bar = Rect::from_min_size(pos2(r.min.x + 6.0, r.max.y - 5.0), vec2((r.width() - 12.0) * st.progress.clamp(0.0, 1.0), 3.0));
        p.rect_filled(bar, 1.0, colour);
    }
    if st.armed {
        // Waiting for the deck's next beat.
        let pulse = (ui.input(|i| i.time) * 8.0).sin() as f32 * 0.5 + 0.5;
        p.rect_stroke(r, 3.0, Stroke::new(1.5, colour.gamma_multiply(0.4 + 0.6 * pulse)), egui::StrokeKind::Inside);
        ui.ctx().request_repaint();
    }
    let on = st.playing;
    resp.widget_info(|| egui::WidgetInfo::selected(egui::WidgetType::Button, true, on, &label));
    let tip = match &info {
        Some(x) => format!(
            "{}: {}. Click plays it (again); Shift+click stops it. Drop a track here to replace it. Right-click: mode, loop length, clear",
            x.sample.title,
            if looped {
                format!("a {}-beat loop ({:.1} bpm), kept on the playing deck's beat", beats_label(x.beats), x.bpm())
            } else {
                "a one-shot".into()
            }
        ),
        None => "Drop a track from the library here (or right-click: Load the Library's Selected Track)".into(),
    };
    let resp = resp.on_hover_text(tip);
    resp.context_menu(|ui| {
        if ui.button("Load the Library's Selected Track").clicked() {
            match app.decks_view.browser.selected_path() {
                Some(path) => run(app, "sampler.load", json!({"slot": slot + 1, "path": path})),
                None => app.ui.status = "Pick a track in the library first".into(),
            }
            ui.close();
        }
        if let Some(x) = &info {
            ui.separator();
            if ui.radio(x.mode == SampleMode::OneShot, "One-Shot").clicked() {
                run(app, "sampler.mode", json!({"slot": slot + 1, "mode": "oneshot"}));
                ui.close();
            }
            if ui.radio(x.mode == SampleMode::Loop, "Loop (on the deck's beat)").clicked() {
                run(app, "sampler.mode", json!({"slot": slot + 1, "mode": "loop"}));
                ui.close();
            }
            ui.menu_button("Loop Length", |ui| {
                for b in SAMPLE_BEATS {
                    let bpm = b * 60.0 / x.seconds().max(1e-6);
                    if ui.radio((x.beats - b).abs() < 1e-6, format!("{} beats  ({bpm:.1} bpm)", beats_label(b))).clicked() {
                        run(app, "sampler.mode", json!({"slot": slot + 1, "mode": "loop", "beats": b}));
                        ui.close();
                    }
                }
            });
            ui.menu_button("Gain", |ui| {
                for db in [-12.0f32, -6.0, -3.0, 0.0, 3.0, 6.0] {
                    if ui.radio((x.gain_db - db).abs() < 0.05, format!("{db:+} dB")).clicked() {
                        run(app, "sampler.gain", json!({"slot": slot + 1, "db": db}));
                        ui.close();
                    }
                }
            });
            ui.separator();
            if ui.button("Stop").clicked() {
                run(app, "sampler.stop", json!({"slot": slot + 1}));
                ui.close();
            }
            if ui.button("Clear Pad").clicked() {
                run(app, "sampler.clear", json!({"slot": slot + 1}));
                ui.close();
            }
        }
    });
    if let Some(path) = dropped(ui, r) {
        run(app, "sampler.load", json!({"slot": slot + 1, "path": path}));
        return;
    }
    // A hit on the press, not the release: pads are played.
    let pressed = resp.hovered() && ui.input(|i| i.pointer.primary_pressed());
    if pressed && info.is_some() {
        if ui.input(|i| i.modifiers.shift) {
            run(app, "sampler.stop", json!({"slot": slot + 1}));
        } else {
            run(app, "sampler.play", json!({"slot": slot + 1}));
        }
    }
}

/// A loop length for a label: whole beats as they are, else to two places.
fn beats_label(b: f64) -> String {
    if (b - b.round()).abs() < 1e-6 { format!("{}", b.round()) } else { format!("{b:.2}") }
}

/// A vertical fader's travel (0 bottom, 1 top) from a drag in `r`, else `None`. Double-click
/// gives `reset`.
fn vfader(ui: &mut Ui, r: Rect, travel: f32, id: Id, label: &str, reset: f32) -> (Option<f32>, Response) {
    let t = Tokens::current();
    let resp = ui.interact(r, id, Sense::click_and_drag());
    let slot = Rect::from_center_size(r.center(), vec2(6.0, r.height() - 16.0));
    ui.painter().rect_filled(slot, 3.0, t.fader_track);
    for k in 0..=10 {
        let y = slot.max.y - slot.height() * k as f32 / 10.0;
        let w = if k % 5 == 0 { 9.0 } else { 5.0 };
        ui.painter().hline(slot.min.x - w - 2.0..=slot.min.x - 3.0, y, Stroke::new(1.0, t.text_dim.gamma_multiply(0.6)));
    }
    let y = slot.max.y - slot.height() * travel.clamp(0.0, 1.0);
    let cap = Rect::from_center_size(pos2(r.center().x, y), vec2(r.width().min(34.0), 14.0));
    ui.painter().rect_filled(cap, 2.0, shade(t.button_hi, 0.15));
    ui.painter().hline(cap.x_range(), y, Stroke::new(2.0, Color32::WHITE));
    let label = label.to_string();
    let value = f64::from(travel);
    resp.widget_info(|| {
        let mut info = egui::WidgetInfo::labeled(egui::WidgetType::Slider, true, &label);
        info.value = Some(value);
        info
    });
    let mut out = None;
    if resp.dragged()
        && let Some(p) = resp.interact_pointer_pos()
    {
        out = Some(((slot.max.y - p.y) / slot.height().max(1.0)).clamp(0.0, 1.0));
    }
    if resp.double_clicked() {
        out = Some(reset);
    }
    (out, resp)
}

/// The travel to show for control `id`: the one being dragged, else what the decks report.
fn shown_value(app: &SoundApp, id: Id, reported: f32) -> f32 {
    app.decks_view.held.get(&id).copied().unwrap_or(reported)
}

fn hold_value(app: &mut SoundApp, id: Id, resp: &Response, value: Option<f32>) {
    match value {
        Some(v) if resp.dragged() => {
            app.decks_view.held.insert(id, v);
        }
        _ if !resp.dragged() => {
            app.decks_view.held.remove(&id);
        }
        _ => {}
    }
}

/// The pitch fader's travel (0 bottom, 1 top) for `pitch` (a fraction) in ±`range`: up is
/// slower, as on a CDJ.
fn pitch_travel(pitch: f64, range: f64) -> f32 {
    (0.5 - pitch / (2.0 * range)).clamp(0.0, 1.0) as f32
}

/// The pitch (a fraction) at the fader's `travel`.
fn travel_pitch(travel: f32, range: f64) -> f64 {
    (0.5 - f64::from(travel)) * 2.0 * range
}

fn pitch_fader(app: &mut SoundApp, ui: &mut Ui, r: Rect, d: DeckId, s: &DeckState, track: Option<&DeckTrack>) {
    let t = Tokens::current();
    let range = if s.range > 0.0 { s.range } else { PITCH_RANGES[0] };
    let fr = Rect::from_min_max(pos2(r.min.x, r.min.y + 12.0), pos2(r.max.x, r.max.y - 44.0));
    let id = Id::new(("decks_pitch", d.id()));
    // Up is slower, as on a CDJ: the top (travel 1) is −range, the bottom +range.
    let reported = pitch_travel(s.pitch, range);
    let travel = shown_value(app, id, reported);
    ui.painter().text(pos2(fr.center().x, fr.min.y - 2.0), Align2::CENTER_BOTTOM, "−", bold(10.0), t.text_dim);
    ui.painter().text(pos2(fr.center().x, fr.max.y + 1.0), Align2::CENTER_TOP, "+", bold(10.0), t.text_dim);
    let (v, resp) = vfader(ui, fr, travel, id, &format!("Deck {} Pitch", name(d)), 0.5);
    // 0 %: a bright mark either side of the slot.
    let mid = fr.center().y;
    ui.painter().hline(fr.min.x + 1.0..=fr.min.x + 9.0, mid, Stroke::new(2.0, t.meter_green));
    ui.painter().hline(fr.max.x - 9.0..=fr.max.x - 1.0, mid, Stroke::new(2.0, t.meter_green));
    // Soft takeover: where the deck's tempo really is (sync, a nudge), when not where the fader is.
    if let Some(bpm) = track.and_then(|tr| tr.bpm).filter(|b| *b > 0.0 && s.bpm > 0.0) {
        let actual = s.bpm / bpm - 1.0;
        if (actual - s.pitch).abs() > 0.0005 {
            let at = pitch_travel(actual, range);
            let slot_h = fr.height() - 16.0;
            let y = fr.max.y - 8.0 - slot_h * at;
            ui.painter().hline(fr.min.x + 2.0..=fr.max.x - 2.0, y, Stroke::new(2.0, t.accent.gamma_multiply(0.8)));
        }
    }
    learnable(
        app,
        ui,
        &resp,
        &[
            (deck_target(d, DeckControl::Pitch), ""),
            (deck_target(d, DeckControl::PitchBendUp), "Pitch Bend +"),
            (deck_target(d, DeckControl::PitchBendDown), "Pitch Bend −"),
        ],
    );
    let resp = resp.on_hover_text(
        "Pitch (up is slower, as on a CDJ). The yellow line is the tempo now (sync): move the fader to it to take over. Double-click: 0 %",
    );
    hold_value(app, id, &resp, v);
    if let Some(v) = v
        && track.is_some()
    {
        let value = travel_pitch(v, range) * 100.0;
        // Drawn at the deck's tempo, so it applies at once (no soft takeover).
        run(app, "deck.pitch", json!({"deck": d.id(), "value": (value * 100.0).round() / 100.0, "takeover": false}));
    }
    let rr = Rect::from_min_max(pos2(r.min.x, r.max.y - KEY_ROW), r.max);
    let label = format!("±{:.0}", range * 100.0);
    let range_resp = button(ui, rr, &label, false, t.accent, &format!("Deck {} Pitch Range", name(d)), 10.5);
    learnable(app, ui, &range_resp, &[(deck_target(d, DeckControl::PitchRange), "")]);
    if range_resp.on_hover_text("Pitch range: ±8, ±16 or ±50 %").clicked() && track.is_some() {
        let k = PITCH_RANGES.iter().position(|x| (x - range).abs() < 1e-6).unwrap_or(0);
        let next = PITCH_RANGES.get((k + 1) % PITCH_RANGES.len()).copied().unwrap_or(0.08);
        run(app, "deck.pitch", json!({"deck": d.id(), "range": (next * 100.0).round()}));
    }
}

fn jog(app: &mut SoundApp, ui: &mut Ui, r: Rect, d: DeckId, s: &DeckState, position: f64, track: Option<&DeckTrack>) {
    let t = Tokens::current();
    let size = r.width().min(r.height());
    let c = r.center();
    let jr = Rect::from_center_size(c, vec2(size, size));
    // Clicks too: its right-click menu learns MIDI.
    let resp = ui.interact(jr, Id::new(("decks_jog", d.id())), Sense::click_and_drag());
    let label = format!("Deck {} Jog", name(d));
    resp.widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Other, true, &label));
    let p = ui.painter();
    let rad = size / 2.0 - 2.0;
    let tint = tint(d);
    let ring = rad - 6.0;
    // The platter: the track round its rim, each section in its colour (the part played bright),
    // or the deck's colour without sections.
    p.circle_filled(c, rad, shade(t.window_bg, -0.02));
    p.circle_stroke(c, rad, Stroke::new(1.0, t.border));
    let arc = |from: f32, to: f32, stroke: Stroke| {
        let n = ((to - from) * 160.0).ceil().max(1.0) as usize;
        let pts: Vec<egui::Pos2> = (0..=n)
            .map(|k| {
                let a = (from + (to - from) * k as f32 / n as f32) * std::f32::consts::TAU;
                c + vec2(a.sin(), -a.cos()) * ring
            })
            .collect();
        if pts.len() > 1 {
            p.add(egui::Shape::line(pts, stroke));
        }
    };
    let mut here = None;
    if let Some(tr) = track {
        let frames = tr.frames().max(1) as f64;
        let frac = (position / frames).clamp(0.0, 1.0) as f32;
        let spans: Vec<(f32, f32, Color32)> = if tr.sections.is_empty() {
            vec![(0.0, 1.0, tint)]
        } else {
            tr.sections.iter().map(|x| ((x.start / frames) as f32, (x.end / frames) as f32, deck_wave::section_colour(&x.label))).collect()
        };
        for (a, b, col) in spans {
            let gap = 0.003;
            let (a, b) = (a + gap, (b - gap).max(a + gap));
            arc(a, b, Stroke::new(5.0, col.gamma_multiply(0.28)));
            if frac > a {
                arc(a, b.min(frac), Stroke::new(5.0, col));
            }
        }
        here = deck_wave::phrase(tr, position, app.decks_view.phrase_bars(d));
    }
    // Inside: a dark disc; a dot runs round its edge once a bar (every two seconds without a
    // grid).
    let disc = ring - 9.0;
    p.circle_filled(c, disc, shade(t.window_bg, if resp.dragged() { 0.08 } else { -0.04 }));
    let turn = match track.and_then(|tr| tr.grid.as_ref()) {
        Some(g) => g.beat_at(position) / 4.0,
        None => position / app.engine.session().sample_rate.as_f64().max(1.0) / 2.0,
    };
    let a = (turn.fract() * std::f64::consts::TAU) as f32;
    let live = s.playing || s.previewing;
    p.circle_filled(c + vec2(a.sin(), -a.cos()) * (disc - 7.0), 4.5, if live { Color32::WHITE } else { t.text_dim });
    if track.is_some() {
        // The pitch, the tempo large, a rule, and the section with the bars to the next.
        let big = (disc * 0.34).clamp(14.0, 34.0);
        let bpm = if s.bpm > 0.0 { format!("{:.1}", s.bpm) } else { track.and_then(|tr| tr.bpm).map_or_else(|| "–".into(), |b| format!("{b:.1}")) };
        p.text(c - vec2(0.0, big * 1.05), Align2::CENTER_CENTER, format!("{:+.1} %", s.pitch * 100.0), mono((big * 0.4).max(9.0)), t.text_dim);
        p.text(c - vec2(0.0, big * 0.32), Align2::CENTER_CENTER, bpm, mono(big), if s.synced { tint } else { t.text });
        let rule = disc * 0.55;
        p.hline(c.x - rule..=c.x + rule, c.y + big * 0.28, Stroke::new(1.0, t.border));
        if let Some(ph) = &here {
            let (section, colour) = ph.section.clone().unwrap_or_else(|| (format!("Bar {}/{}", ph.bar, ph.bars), t.text_dim));
            p.text(c + vec2(0.0, big * 0.72), Align2::CENTER_CENTER, section, regular((big * 0.6).max(10.0)), colour);
            let count = ph.to_next.map_or_else(|| format!("-{}", ph.bars + 1 - ph.bar), |n| format!("-{n}"));
            p.text(c + vec2(0.0, big * 1.32), Align2::CENTER_CENTER, count, mono((big * 0.55).max(10.0)), colour);
        }
    } else {
        p.text(c, Align2::CENTER_CENTER, if live { "NUDGE" } else { "SEARCH" }, bold(9.0), t.text_dim.gamma_multiply(0.7));
    }
    learnable(app, ui, &resp, &[(deck_target(d, DeckControl::Jog), "")]);
    let resp = resp.on_hover_text("Drag sideways: nudge while playing, search while stopped. Round the rim: the track's sections");
    if track.is_some() {
        jog_drag(app, ui, &resp, d, s);
    }
}

fn mixer(app: &mut SoundApp, ui: &mut Ui, r: Rect) {
    let t = Tokens::current();
    ui.painter().rect_filled(r, 4.0, t.panel_bg2);
    let st = app.engine.deck_status;
    let centre_w = 76.0;
    let ch_w = (r.width() - centre_w) / 2.0;
    let xf_h = 54.0;
    let body = Rect::from_min_max(r.min + vec2(0.0, 6.0), pos2(r.max.x, r.max.y - xf_h));
    for d in DeckId::ALL {
        let x = if d == DeckId::A { r.min.x } else { r.max.x - ch_w };
        channel(app, ui, Rect::from_min_size(pos2(x, body.min.y), vec2(ch_w, body.height())), d);
    }
    // Centre: master volume and meter, the fader curve.
    let c = Rect::from_min_size(pos2(r.min.x + ch_w, body.min.y), vec2(centre_w, body.height()));
    rec_button(app, ui, Rect::from_min_size(pos2(c.min.x + 4.0, c.min.y), vec2(centre_w - 8.0, 18.0)));
    let c = Rect::from_min_max(pos2(c.min.x, c.min.y + REC_H), c.max);
    ui.painter().text(pos2(c.center().x, c.min.y + 2.0), Align2::CENTER_TOP, "MASTER", bold(10.0), t.text_dim);
    let id = Id::new("decks_master");
    let reported = if st.master_db.is_finite() { (st.master_db / 40.0 + 1.0).clamp(0.0, 1.0) } else { 1.0 };
    let mut travel = shown_value(app, id, reported);
    let mut kui = ui.new_child(egui::UiBuilder::new().max_rect(Rect::from_center_size(pos2(c.center().x, c.min.y + 36.0), vec2(40.0, 40.0))));
    let resp = knob::knob(&mut kui, 40.0, &mut travel, Knob { label: "Master Volume", default: 1.0, detent: None, origin: 0.0, colour: t.accent });
    let db = if travel <= 0.0 { -60.0 } else { ((travel - 1.0) * 40.0).max(-60.0) };
    learnable(app, ui, &resp, &[(Target::Mixer { control: MixerControl::MasterVolume }, "")]);
    let resp = resp.on_hover_text(format!("Master volume {db:.1} dB, into the limiter at −1 dBTP. Double-click: 0 dB"));
    hold_value(app, id, &resp, Some(travel));
    if resp.changed() {
        run(app, "deck.master_volume", json!({"db": (db * 10.0).round() / 10.0}));
    }
    let mr = Rect::from_min_size(pos2(c.center().x - 9.0, c.min.y + 66.0), vec2(18.0, (body.height() - REC_H - 156.0 - PHONES_H).max(30.0)));
    let [l, rgt] = app.decks_view.meters[2];
    meter(ui, Rect::from_min_size(mr.min, vec2(8.0, mr.height())), l, l, l >= 1.0);
    meter(ui, Rect::from_min_size(pos2(mr.min.x + 10.0, mr.min.y), vec2(8.0, mr.height())), rgt, rgt, rgt >= 1.0);
    headphones(app, ui, Rect::from_min_size(pos2(c.min.x, mr.max.y + 4.0), vec2(centre_w, PHONES_H)));
    let curve = st.decks[0].fader_curve;
    let (next, text) = match curve {
        FaderCurve::Linear => (FaderCurve::Smooth, "CH: LIN"),
        FaderCurve::Smooth => (FaderCurve::Sharp, "CH: SMOOTH"),
        FaderCurve::Sharp => (FaderCurve::Linear, "CH: SHARP"),
    };
    let qr = Rect::from_center_size(pos2(c.center().x, body.max.y - 62.0), vec2(centre_w - 10.0, 20.0));
    let q = st.quantise;
    let start = app.ui.play_start.clone().unwrap_or_else(|| "bar".into());
    let qresp = button(ui, qr, "QUANTISE", q, t.accent, "Quantise", 9.0).on_hover_text(format!(
        "Quantise cues, hot cues and loops to the beat (both decks); Play starts on the other deck's next {start} (right-click: beat, bar, phrase or free)"
    ));
    qresp.context_menu(|ui| {
        ui.label("Play starts on the other deck's");
        for (id, text) in [("beat", "Next Beat"), ("bar", "Next Bar"), ("phrase", "Next Phrase"), ("free", "Free (at once)")] {
            if ui.radio(start == id, text).clicked() {
                app.ui.play_start = Some(id.to_string());
                run(app, "deck.play_start", json!({"start": id}));
                ui.close();
            }
        }
    });
    if qresp.clicked() {
        run(app, "deck.quantise", json!({"on": !q}));
    }
    let cr = Rect::from_center_size(pos2(c.center().x, body.max.y - 38.0), vec2(centre_w - 10.0, 20.0));
    if button(ui, cr, text, false, t.accent, "Channel Fader Curve", 8.5).on_hover_text("Channel fader curve (both channels)").clicked() {
        for d in DeckId::ALL {
            run(app, "deck.fader", json!({"deck": d.id(), "curve": next.id()}));
        }
    }
    // The crossfader and its curve.
    let xr = Rect::from_min_max(pos2(r.min.x + 40.0, r.max.y - xf_h + 10.0), pos2(r.max.x - 40.0, r.max.y - 14.0));
    let id = Id::new("decks_xfader");
    let reported = if st.xfader.is_finite() { st.xfader * 0.5 + 0.5 } else { 0.5 };
    let travel = shown_value(app, id, reported);
    let resp = ui.interact(xr, id, Sense::click_and_drag());
    let slot = Rect::from_center_size(xr.center(), vec2(xr.width() - 20.0, 6.0));
    ui.painter().rect_filled(slot, 3.0, t.fader_track);
    ui.painter().vline(slot.center().x, xr.y_range(), Stroke::new(1.0, t.text_dim));
    let x = slot.min.x + slot.width() * travel;
    let cap = Rect::from_center_size(pos2(x, xr.center().y), vec2(14.0, xr.height().min(28.0)));
    ui.painter().rect_filled(cap, 2.0, shade(t.button_hi, 0.15));
    ui.painter().vline(x, cap.y_range(), Stroke::new(2.0, Color32::WHITE));
    ui.painter().text(pos2(xr.min.x - 8.0, xr.center().y), Align2::RIGHT_CENTER, "A", bold(11.0), crate::theme::studio::DECK_A);
    ui.painter().text(pos2(xr.max.x + 8.0, xr.center().y), Align2::LEFT_CENTER, "B", bold(11.0), crate::theme::studio::DECK_B);
    let value = f64::from(travel);
    resp.widget_info(|| {
        let mut info = egui::WidgetInfo::labeled(egui::WidgetType::Slider, true, "Crossfader");
        info.value = Some(value);
        info
    });
    let mut new = None;
    if resp.dragged()
        && let Some(p) = resp.interact_pointer_pos()
    {
        new = Some(((p.x - slot.min.x) / slot.width().max(1.0)).clamp(0.0, 1.0));
    }
    if resp.double_clicked() {
        new = Some(0.5);
    }
    learnable(app, ui, &resp, &[(Target::Mixer { control: MixerControl::Crossfader }, "")]);
    let resp = resp.on_hover_text("Crossfader. Double-click: centre");
    hold_value(app, id, &resp, new);
    if let Some(v) = new {
        run(app, "deck.xfader", json!({"value": ((v * 2.0 - 1.0) * 1000.0).round() / 1000.0}));
    }
    let xc = st.xfader_curve;
    let (next, text) = match xc {
        XfadeCurve::Smooth => (XfadeCurve::Sharp, "XF: SMOOTH"),
        XfadeCurve::Sharp => (XfadeCurve::Smooth, "XF: CUT"),
    };
    let cr = Rect::from_center_size(pos2(c.center().x, body.max.y - 14.0), vec2(centre_w - 10.0, 20.0));
    if button(ui, cr, text, false, t.accent, "Crossfader Curve", 8.5).on_hover_text("Crossfader curve: smooth (constant power) or cut").clicked() {
        run(app, "deck.xfader", json!({"curve": next.id()}));
    }
    // Where the headphones play.
    let status = headphone_status(app);
    let sr = Rect::from_min_max(pos2(r.min.x, r.max.y - 13.0), r.max);
    let g = ui.painter().layout_no_wrap(status.clone(), regular(9.0), t.text_dim);
    ui.painter().galley(pos2(sr.center().x - g.size().x / 2.0, sr.min.y), g, t.text_dim);
    ui.interact(sr, Id::new("decks_phones_status"), Sense::hover()).widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Label, true, &status));
}

/// The Beat FX section's height, atop the mixer.
const FX_H: f32 = 48.0;
/// The height of the phrase panel atop the mixer.
const PHRASE_H: f32 = 124.0;

/// The Beat FX section: FX SELECT (◀ the effect ▶), BEAT ◀ ▶, CH SELECT (A / B / M),
/// LEVEL/DEPTH and FX ON (lit while on; pulsing while a tail rings with FX off). Every control
/// is MIDI learnable (right-click).
fn fx_panel(app: &mut SoundApp, ui: &mut Ui, r: Rect) {
    let t = Tokens::current();
    ui.painter().rect_filled(r, 4.0, t.panel_bg2);
    let fx = app.engine.deck_status.fx;
    let mixer = |c: MixerControl| [(Target::Mixer { control: c }, "")];
    // The heading: what the beat length is now, in time.
    let ms = fx.beats * 60_000.0 / fx.bpm.max(1.0);
    let tail = if fx.effect.tail() { "tail after OFF" } else { "dry after OFF" };
    let head = format!("BEAT FX   {}  ·  {} beat = {ms:.0} ms at {:.1} BPM  ·  {tail}", fx.effect.name(), beat_fx::beat_label(fx.beats), fx.bpm);
    elided_text(ui.painter(), pos2(r.min.x + 8.0, r.min.y + 3.0), Align2::LEFT_TOP, &head, bold(9.0), t.text_dim, r.width() - 16.0);
    let y = r.min.y + 17.0;
    let h = 26.0;
    let mut x = r.min.x + 6.0;
    let mut place = |w: f32| {
        let at = Rect::from_min_size(pos2(x, y), vec2(w, h));
        x += w + 4.0;
        at
    };
    // FX SELECT: ◀ the effect ▶ (a click on the name steps on too).
    let prev = button(ui, place(16.0), "◀", false, t.accent, "Beat FX Select Previous", 9.0);
    learnable(app, ui, &prev, &mixer(MixerControl::FxSelectPrev));
    if prev.on_hover_text("The previous effect").clicked() {
        run(app, "deck.fx_select", json!({"step": "prev"}));
    }
    let name = button(ui, place(70.0), &fx.effect.name().to_uppercase(), false, t.accent, "Beat FX Effect", 10.0);
    learnable(app, ui, &name, &mixer(MixerControl::FxSelect));
    let what = match fx.effect {
        soundcraft_mix::FxKind::Echo => "Echo: repeats a beat length apart, fading; rings on after OFF",
        soundcraft_mix::FxKind::Reverb => "Reverb: its decay is the beat length; rings on after OFF",
        soundcraft_mix::FxKind::Delay => "Delay: ping-pong repeats, left then right; rings on after OFF",
        soundcraft_mix::FxKind::Flanger => "Flanger: one sweep a beat length",
        soundcraft_mix::FxKind::Phaser => "Phaser: one sweep a beat length",
        soundcraft_mix::FxKind::Filter => "Filter: a resonant low-pass swept down and back once a beat length",
        soundcraft_mix::FxKind::Roll => "Roll: repeats a beat-length slice from ON",
        soundcraft_mix::FxKind::Trans => "Trans: chops on the beat",
        soundcraft_mix::FxKind::Spiral => "Spiral: an echo whose repeats climb; rings on after OFF",
        soundcraft_mix::FxKind::Noise => "Noise: a white-noise riser, up to the depth over the beat length",
    };
    if name.on_hover_text(format!("{what}. Click: the next effect (F turns the FX on and off, Shift+F the next effect)")).clicked() {
        run(app, "deck.fx_select", json!({"step": "next"}));
    }
    let next = button(ui, place(16.0), "▶", false, t.accent, "Beat FX Select", 9.0);
    learnable(app, ui, &next, &mixer(MixerControl::FxSelect));
    if next.on_hover_text("The next effect").clicked() {
        run(app, "deck.fx_select", json!({"step": "next"}));
    }
    // BEAT ◀ ▶ and the beat length between.
    let down = button(ui, place(16.0), "◀", false, t.accent, "Beat FX Beat ◀", 9.0);
    learnable(app, ui, &down, &mixer(MixerControl::FxBeatDown));
    let offered = fx.effect.beats().iter().map(|b| beat_fx::beat_label(*b)).collect::<Vec<_>>().join(" ");
    if down.on_hover_text(format!("A shorter beat length ({offered})")).clicked() {
        run(app, "deck.fx_beat", json!({"step": "prev"}));
    }
    let br = place(34.0);
    ui.painter().rect_filled(br, 3.0, t.window_bg);
    ui.painter().text(br.center(), Align2::CENTER_CENTER, beat_fx::beat_label(fx.beats), mono(13.0), t.text);
    let label = format!("Beat FX beat {}", beat_fx::beat_label(fx.beats));
    ui.interact(br, Id::new("decks_fx_beat"), Sense::hover()).widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Label, true, &label));
    let up = button(ui, place(16.0), "▶", false, t.accent, "Beat FX Beat ▶", 9.0);
    learnable(app, ui, &up, &mixer(MixerControl::FxBeatUp));
    if up.on_hover_text(format!("A longer beat length ({offered})")).clicked() {
        run(app, "deck.fx_beat", json!({"step": "next"}));
    }
    // CH SELECT.
    for (ch, text, tip) in
        [(FxChannel::A, "A", "Deck A (post-fader)"), (FxChannel::B, "B", "Deck B (post-fader)"), (FxChannel::Master, "M", "the master")]
    {
        let colour = match ch {
            FxChannel::A => crate::theme::studio::DECK_A,
            FxChannel::B => crate::theme::studio::DECK_B,
            FxChannel::Master => t.accent,
        };
        let label = format!("Beat FX Channel {}", if ch == FxChannel::Master { "Master" } else { text });
        let resp = button(ui, place(18.0), text, fx.channel == ch, colour, &label, 10.0);
        let this = match ch {
            FxChannel::A => MixerControl::FxChannelA,
            FxChannel::B => MixerControl::FxChannelB,
            FxChannel::Master => MixerControl::FxChannelMaster,
        };
        learnable(app, ui, &resp, &[(Target::Mixer { control: this }, ""), (Target::Mixer { control: MixerControl::FxChannel }, "Next Channel")]);
        if resp.on_hover_text(format!("The Beat FX on {tip}")).clicked() {
            run(app, "deck.fx_channel", json!({"channel": ch.id()}));
        }
    }
    // LEVEL/DEPTH.
    let depth = if fx.depth.is_finite() { fx.depth.clamp(0.0, 1.0) } else { beat_fx::DEFAULT_DEPTH };
    let k = place(h);
    let resp = deck_knob(
        app,
        ui,
        k,
        "Beat FX Level/Depth",
        depth,
        Knob { label: "", default: beat_fx::DEFAULT_DEPTH, detent: None, origin: 0.0, colour: t.accent },
        &format!("Level/depth {:.0} %. Double-click: half", depth * 100.0),
        |app, v| run(app, "deck.fx_depth", json!({"value": (f64::from(v) * 1000.0).round() / 1000.0})),
    );
    learnable(app, ui, &resp, &mixer(MixerControl::FxDepth));
    // FX ON: lit while on; pulsing while a tail rings with FX off.
    let on_r = Rect::from_min_max(pos2(x, y), pos2(r.max.x - 6.0, y + h));
    let ringing = !fx.on && fx.ringing;
    let resp = button(ui, on_r, if fx.on { "FX ON" } else { "FX OFF" }, fx.on, Color32::from_rgb(230, 120, 30), "Beat FX On/Off", 10.0);
    if ringing {
        let pulse = ((ui.input(|i| i.time) * 4.0).sin() * 0.5 + 0.5) as f32;
        ui.painter().rect_stroke(
            on_r,
            3.0,
            Stroke::new(2.0, Color32::from_rgb(230, 120, 30).gamma_multiply(0.3 + 0.7 * pulse)),
            egui::StrokeKind::Inside,
        );
        ui.ctx().request_repaint_after(std::time::Duration::from_millis(50));
    }
    learnable(app, ui, &resp, &mixer(MixerControl::FxOn));
    let tip = if ringing { "The Beat FX are off; the tail rings out. Click: on (F)" } else { "The Beat FX on and off (F)" };
    if resp.on_hover_text(tip).clicked() {
        run(app, "deck.fx_on", json!({}));
    }
}

/// The headphones section's height, in the mixer's centre.
const PHONES_H: f32 = 84.0;
/// The REC row's height, atop the mixer's centre.
const REC_H: f32 = 20.0;

/// "REC 12:34" (`decks.record`): a blinking dot and the time recorded while it records. MIDI
/// learnable (right-click), as the mixer's Record.
fn rec_button(app: &mut SoundApp, ui: &mut Ui, r: Rect) {
    let st = &app.engine.live_rec.status;
    let on = st.recording;
    let text = if on { format!("   {}", crate::live_mix::clock(st.seconds)) } else { "REC".to_string() };
    let resp = button(ui, r, &text, on, Color32::from_rgb(200, 40, 40), "Record Live Mix", 9.0);
    if on {
        // The dot blinks once a second.
        let lit = (ui.input(|i| i.time) * 2.0) as i64 % 2 == 0;
        let dot = pos2(r.min.x + 10.0, r.center().y);
        ui.painter().circle_filled(dot, 4.0, if lit { Color32::WHITE } else { Color32::from_rgb(120, 20, 20) });
        ui.ctx().request_repaint_after(std::time::Duration::from_millis(250));
    } else {
        ui.painter().circle_filled(pos2(r.min.x + 10.0, r.center().y), 3.5, Color32::from_rgb(200, 40, 40));
    }
    learnable(app, ui, &resp, &[(Target::Mixer { control: MixerControl::Record }, "")]);
    let tip = match (&app.engine.live_rec.status.wav, on) {
        (Some(w), true) => format!("Recording the live mix to {w}. Click to stop"),
        _ => "Record the live mix (the master and what the decks do), to build it into an arrangement afterwards".to_string(),
    };
    if resp.on_hover_text(tip).clicked() {
        run(app, "decks.record", json!({}));
    }
}

/// "Headphones: outputs 3-4", or why there are none.
pub fn headphone_status(app: &SoundApp) -> String {
    match app.player.as_ref() {
        None => "Headphones: no audio device".into(),
        Some(p) if p.silent => "Headphones: no output (no audio device)".into(),
        Some(p) => match p.headphones {
            soundcraft_playback::HeadphoneRoute::None if p.headphone_note.is_some() => p.headphone_note.clone().unwrap_or_default(),
            soundcraft_playback::HeadphoneRoute::None if p.device_channels <= 2 => {
                format!("Headphones: no output ({}-channel device; choose Split in Setup to cue in one ear)", p.device_channels)
            }
            soundcraft_playback::HeadphoneRoute::None => "Headphones: no output (Setup › Playback Engine)".into(),
            soundcraft_playback::HeadphoneRoute::Split => "Headphones: split (left phones, right master)".into(),
            r => format!("Headphones: {}", r.label()),
        },
    }
}

/// The headphone controls: MIX and LEVEL, MASTER CUE and the headphone meter.
fn headphones(app: &mut SoundApp, ui: &mut Ui, r: Rect) {
    let t = Tokens::current();
    let st = app.engine.deck_status;
    ui.painter().text(pos2(r.center().x, r.min.y), Align2::CENTER_TOP, "PHONES", bold(9.0), t.text_dim);
    let ks = 26.0;
    let ky = r.min.y + 12.0;
    let mix = if st.headphone_mix.is_finite() { st.headphone_mix.clamp(0.0, 1.0) } else { 0.0 };
    let mix_resp = deck_knob(
        app,
        ui,
        Rect::from_min_size(pos2(r.center().x - ks - 3.0, ky), vec2(ks, ks)),
        "Headphone Mix",
        mix,
        Knob { label: "", default: 0.0, detent: Some(0.5), origin: 0.0, colour: t.accent },
        &format!("Headphone mix: {:.0} % master (left: cue only, right: master only). Double-click: cue only", mix * 100.0),
        |app, v| run(app, "deck.headphone_mix", json!({"value": (f64::from(v) * 1000.0).round() / 1000.0})),
    );
    learnable(app, ui, &mix_resp, &[(Target::Mixer { control: MixerControl::HeadphoneMix }, "")]);
    // The level's knob spans −60..0 dB evenly; all the way down is off.
    let (lo, hi) = soundcraft_mix::HEADPHONE_DB;
    let to_travel = |db: f32| ((db - lo) / (hi - lo)).clamp(0.0, 1.0);
    let db = st.headphone_db;
    let travel = if db.is_finite() { to_travel(db) } else { to_travel(soundcraft_mix::HEADPHONE_DEFAULT_DB) };
    let shown = if db <= lo { "off".to_string() } else { format!("{db:.1} dB") };
    let level_resp = deck_knob(
        app,
        ui,
        Rect::from_min_size(pos2(r.center().x + 3.0, ky), vec2(ks, ks)),
        "Headphone Level",
        travel,
        Knob { label: "", default: to_travel(soundcraft_mix::HEADPHONE_DEFAULT_DB), detent: None, origin: 0.0, colour: t.text },
        &format!("Headphone level {shown}, into its own limiter at −1 dBTP. Double-click: {} dB", soundcraft_mix::HEADPHONE_DEFAULT_DB),
        |app, v| {
            let db = lo + v * (hi - lo);
            run(app, "deck.headphone_level", json!({"db": (f64::from(db) * 10.0).round() / 10.0}));
        },
    );
    learnable(app, ui, &level_resp, &[(Target::Mixer { control: MixerControl::HeadphoneLevel }, "")]);
    let br = Rect::from_center_size(pos2(r.center().x, ky + ks + 14.0), vec2(r.width() - 10.0, 20.0));
    let on = st.master_cue;
    let mc = button(ui, br, "MASTER CUE", on, t.accent, "Master Cue", 8.0);
    learnable(app, ui, &mc, &[(Target::Mixer { control: MixerControl::MasterCue }, "")]);
    if mc.on_hover_text("Master cue: the master joins the headphones' cue bus").clicked() {
        run(app, "deck.master_cue", json!({"on": !on}));
    }
    let [l, rr] = app.decks_view.meters.get(3).copied().unwrap_or_default();
    let my = br.max.y + 4.0;
    let w = r.width() - 14.0;
    for (k, v) in [l, rr].into_iter().enumerate() {
        let bar = Rect::from_min_size(pos2(r.min.x + 7.0, my + k as f32 * 5.0), vec2(w, 4.0));
        ui.painter().rect_filled(bar, 1.0, t.fader_track);
        let lit = Rect::from_min_size(bar.min, vec2(w * v.clamp(0.0, 1.0), 4.0));
        ui.painter().rect_filled(lit, 1.0, if v >= 0.89 { t.rec } else { t.meter_green });
    }
    ui.interact(Rect::from_min_size(pos2(r.min.x + 7.0, my), vec2(w, 9.0)), Id::new("decks_phones_meter"), Sense::hover())
        .on_hover_text("Headphone output level (after its limiter)");
}

/// A knob for deck `d`'s control, sending `cmd` with what `to_params` makes of its travel.
#[allow(clippy::too_many_arguments)]
fn deck_knob(
    app: &mut SoundApp,
    ui: &mut Ui,
    at: Rect,
    label: &str,
    reported: f32,
    k: Knob<'_>,
    tip: &str,
    send: impl FnOnce(&mut SoundApp, f32),
) -> Response {
    let id = Id::new(("decks_knob", label));
    let mut travel = shown_value(app, id, reported);
    let mut kui = ui.new_child(egui::UiBuilder::new().max_rect(at));
    let resp = knob::knob(&mut kui, at.width().min(at.height()), &mut travel, Knob { label, ..k });
    let resp = resp.on_hover_text(tip);
    hold_value(app, id, &resp, Some(travel));
    if resp.changed() {
        send(app, travel);
    }
    resp
}

fn channel(app: &mut SoundApp, ui: &mut Ui, r: Rect, d: DeckId) {
    let t = Tokens::current();
    let s = app.engine.deck_status.decks.get(d.index()).copied().unwrap_or_default();
    let n = name(d);
    let tint = tint(d);
    let ks = 32.0;
    // Five rows of knobs over the fader (80 px at least) and its keys: closer when short.
    let row_h = ((r.height() - 16.0 - 2.0 - 50.0 - 80.0) / 5.0).clamp(ks + 2.0, 38.0);
    // The knobs sit on the outer side, their kills inside.
    let kx = if d == DeckId::A { r.min.x + 14.0 } else { r.max.x - 14.0 - ks };
    let killx = if d == DeckId::A { kx + ks + 6.0 } else { kx - 6.0 - 30.0 };
    let mut y = r.min.y + 2.0;
    ui.painter().text(pos2(kx + ks / 2.0, y), Align2::CENTER_TOP, format!("CH {n}"), bold(10.0), tint);
    y += 14.0;
    let trim = s.trim_db;
    let tr = Rect::from_min_size(pos2(kx, y), vec2(ks, ks));
    ui.painter().text(pos2(killx + 15.0, y + ks / 2.0), Align2::CENTER_CENTER, "TRIM", bold(9.0), t.text_dim);
    let trim_resp = deck_knob(
        app,
        ui,
        tr,
        &format!("Deck {n} Trim"),
        knob::trim_travel(trim),
        Knob { label: "", default: 0.5, detent: Some(0.5), origin: 0.5, colour: t.text },
        &format!("Trim {trim:+.1} dB"),
        |app, v| run(app, "deck.trim", json!({"deck": d.id(), "db": (knob::trim_db(v) * 10.0).round() / 10.0})),
    );
    learnable(app, ui, &trim_resp, &[(deck_target(d, DeckControl::Trim), "")]);
    y += row_h;
    for (band, text, colour, control) in [
        (EqBand::High, "HI", crate::theme::studio::HIGH, DeckControl::EqHigh),
        (EqBand::Mid, "MID", crate::theme::studio::MID, DeckControl::EqMid),
        (EqBand::Low, "LOW", crate::theme::studio::LOW, DeckControl::EqLow),
    ] {
        let db = s.eq_db.get(band.index()).copied().unwrap_or(0.0);
        let killed = db <= soundcraft_mix::dj_strip::EQ_KILL_DB;
        let kr = Rect::from_min_size(pos2(kx, y), vec2(ks, ks));
        let band_id = match band {
            EqBand::Low => "low",
            EqBand::Mid => "mid",
            EqBand::High => "high",
        };
        let eq_resp = deck_knob(
            app,
            ui,
            kr,
            &format!("Deck {n} EQ {text}"),
            knob::eq_travel(db),
            Knob { label: "", default: 0.5, detent: Some(0.5), origin: 0.5, colour },
            &format!("{text} {} (−26..+6 dB). Double-click: 0 dB", if killed { "killed".to_string() } else { format!("{db:+.1} dB") }),
            |app, v| run(app, "deck.eq", json!({"deck": d.id(), "band": band_id, "db": (knob::eq_db(v) * 10.0).round() / 10.0})),
        );
        learnable(app, ui, &eq_resp, &[(deck_target(d, control), "")]);
        let kb = Rect::from_min_size(pos2(killx, y + 6.0), vec2(30.0, 20.0));
        if button(ui, kb, text, killed, t.rec, &format!("Deck {n} EQ {text} Kill"), 9.0).on_hover_text(format!("Kill the {text} band")).clicked() {
            let p = if killed { json!({"deck": d.id(), "band": band_id, "db": 0}) } else { json!({"deck": d.id(), "band": band_id, "db": "kill"}) };
            run(app, "deck.eq", p);
        }
        y += row_h;
    }
    let fr = Rect::from_min_size(pos2(kx, y), vec2(ks, ks));
    ui.painter().text(pos2(killx + 15.0, y + ks / 2.0), Align2::CENTER_CENTER, "FILTER", bold(8.5), t.text_dim);
    let filter = s.filter;
    let filter_resp = deck_knob(
        app,
        ui,
        fr,
        &format!("Deck {n} Filter"),
        if filter.is_finite() { filter * 0.5 + 0.5 } else { 0.5 },
        Knob { label: "", default: 0.5, detent: Some(0.5), origin: 0.5, colour: t.accent },
        "Filter: left low-pass, right high-pass, off in the centre",
        |app, v| run(app, "deck.filter", json!({"deck": d.id(), "value": ((v * 2.0 - 1.0) * 1000.0).round() / 1000.0})),
    );
    learnable(app, ui, &filter_resp, &[(deck_target(d, DeckControl::Filter), "")]);
    y += row_h + 2.0;
    // The channel fader and meter.
    let fh = (r.max.y - y - 50.0).max(40.0);
    let fx = if d == DeckId::A { r.min.x + 12.0 } else { r.max.x - 12.0 - 36.0 };
    let id = Id::new(("decks_fader", d.id()));
    let travel = shown_value(app, id, if s.fader.is_finite() { s.fader } else { 1.0 });
    let (v, resp) = vfader(ui, Rect::from_min_size(pos2(fx, y), vec2(36.0, fh)), travel, id, &format!("Deck {n} Fader"), 1.0);
    learnable(app, ui, &resp, &[(deck_target(d, DeckControl::Fader), "")]);
    hold_value(app, id, &resp, v);
    if let Some(v) = v {
        run(app, "deck.fader", json!({"deck": d.id(), "value": (f64::from(v) * 1000.0).round() / 1000.0}));
    }
    let mx = if d == DeckId::A { fx + 44.0 } else { fx - 26.0 };
    let [l, rr] = app.decks_view.meters.get(d.index()).copied().unwrap_or_default();
    meter(ui, Rect::from_min_size(pos2(mx, y), vec2(8.0, fh)), l, l, l >= 1.0);
    meter(ui, Rect::from_min_size(pos2(mx + 10.0, y), vec2(8.0, fh)), rr, rr, rr >= 1.0);
    // The headphone CUE button, under the fader.
    let cr = Rect::from_min_size(pos2(fx - 2.0, y + fh + 3.0), vec2(40.0, 20.0));
    let hc = button(ui, cr, "CUE", s.headphone_cue, t.accent, &format!("Deck {n} Headphone Cue"), 9.0);
    learnable(app, ui, &hc, &[(deck_target(d, DeckControl::HeadphoneCue), "")]);
    if hc.on_hover_text("Headphone cue: this channel in the headphones, pre-fader").clicked() {
        run(app, "deck.headphone_cue", json!({"deck": d.id(), "on": !s.headphone_cue}));
    }
    // Crossfader assign.
    let ay = r.max.y - 20.0;
    let aw = 26.0;
    let ax = if d == DeckId::A { r.min.x + 8.0 } else { r.max.x - 8.0 - 3.0 * aw - 4.0 };
    for (k, (side, text)) in [(XfadeSide::A, "A"), (XfadeSide::Thru, "THRU"), (XfadeSide::B, "B")].into_iter().enumerate() {
        let br = Rect::from_min_size(pos2(ax + k as f32 * (aw + 2.0), ay), vec2(aw, 18.0));
        if button(ui, br, text, s.side == side, tint, &format!("Deck {n} Assign {text}"), if text.len() > 1 { 7.5 } else { 9.5 })
            .on_hover_text("Which side of the crossfader this channel plays through (THRU: always heard)")
            .clicked()
        {
            run(app, "deck.assign", json!({"deck": d.id(), "side": side.id()}));
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_bar_counter_counts_bars_and_beats_from_the_first_downbeat() {
        use super::bar_beat;
        let seen: Vec<(i64, u8)> = [0.0, 1.5, 2.0, 3.99, 4.0, 5.0, 7.0, 8.0].iter().filter_map(|b| bar_beat(*b)).collect();
        assert_eq!(seen, [(1, 1), (1, 2), (1, 3), (1, 4), (2, 1), (2, 2), (2, 4), (3, 1)]);
        // Before the first downbeat: the bar before it, its last beat.
        assert_eq!(bar_beat(-0.5), Some((0, 4)));
        assert_eq!(bar_beat(-4.0), Some((0, 1)));
        assert_eq!(bar_beat(f64::NAN), None);
    }

    use super::*;

    #[test]
    fn the_playhead_eases_between_published_states_and_snaps_on_a_jump() {
        let sr = 48_000.0;
        let mut c = Clock::default();
        let mut s = DeckState { load: 1, playing: true, rate: 1.0, position: 0.0, ..Default::default() };
        c.advance(&s, 0.0, sr);
        // Published every 10 ms, shown every 16.7 ms: the shown playhead moves steadily.
        let mut last = 0.0;
        let mut steps = Vec::new();
        for f in 1..120 {
            let now = f64::from(f) / 60.0;
            s.position = (now / 0.01).floor() * 0.01 * sr;
            let x = c.advance(&s, now, sr);
            steps.push(x - last);
            last = x;
        }
        let ideal = sr / 60.0;
        assert!(steps.iter().skip(20).all(|d| (d - ideal).abs() < ideal * 0.35), "{steps:?}");
        // A jump (a loop, a hot cue) is shown at once.
        s.position = 0.0;
        assert!(c.advance(&s, 2.01, sr) < 0.02 * sr, "snapped back");
        // Paused, it is where the deck is.
        s.playing = false;
        s.position = 1234.0;
        assert_eq!(c.advance(&s, 2.1, sr), 1234.0);
    }

    #[test]
    fn the_pitch_fader_is_slower_at_the_top() {
        // Up is slower, as on a CDJ.
        assert_eq!(pitch_travel(-0.08, 0.08), 1.0);
        assert_eq!(pitch_travel(0.08, 0.08), 0.0);
        assert_eq!(pitch_travel(0.0, 0.08), 0.5);
        assert!((travel_pitch(1.0, 0.08) + 0.08).abs() < 1e-9);
        assert!((travel_pitch(pitch_travel(0.031, 0.16), 0.16) - 0.031).abs() < 1e-6);
    }

    #[test]
    fn load_status_says_where_the_grid_came_from_and_any_fallback() {
        let v = json!({"deck": "a", "title": "Tidal", "bpm": 138.0, "grid_from": "tag", "key": "9A", "key_source": "mik", "analysis_error": "no mixforge"});
        let s = load_status(&v);
        assert!(
            s.contains("Deck A: loaded Tidal") && s.contains("grid from the BPM tag") && s.contains("key 9A (MIK)") && s.contains("no mixforge"),
            "{s}"
        );
        let none = load_status(&json!({"deck": "b", "title": "X", "bpm": null, "grid_from": null}));
        assert!(none.contains("no beat grid"), "{none}");
        assert_eq!(clock_tenths(83.45), "1:23.4");
    }
}
