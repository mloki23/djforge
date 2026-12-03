//! The Decks tab's library browser: mixforge's library, the folders (the Music folder and those
//! added) and the tracks that mix with a deck, searched, sorted and paged through `library.list`,
//! `library.search` and `library.compatible`. A track loads by dragging it onto a deck, by the
//! Load buttons, by double-click (the first free deck) or by Shift+Left/Right.
//!
//! Queries run only when what is asked changes (the search text once typing pauses for
//! [`DEBOUNCE_S`]), or when a read of the libraries ends, and off the UI thread
//! ([`soundcraft_engine::Engine::start_library_query`]): a slow disk never stalls the decks. One
//! runs at a time and the latest asked wins; the last rows stay meanwhile, with "library
//! loading…".

use crate::SoundApp;
use crate::theme::{Tokens, bold, regular};
use crate::widgets::elided_text;
use egui::{Align2, Color32, Rect, Sense, Stroke, Ui, pos2, vec2};
use serde_json::{Value, json};
use soundcraft_mix::DeckId;

/// Rows a page holds.
pub const PAGE: usize = 100;
/// A row's height.
const ROW_H: f32 = 34.0;
/// Seconds the search text must stand still before it is asked.
const DEBOUNCE_S: f64 = 0.15;

/// Where the rows come from.
#[derive(Debug, Clone, PartialEq, Default)]
pub enum Source {
    /// mixforge's library.
    #[default]
    Library,
    /// A folder (a root or one below it).
    Folder { root: String, path: String },
    /// The tracks that mix with a deck's.
    Compatible(DeckId),
    /// A crate (`crate.*`), by name.
    Crate(String),
}

/// A library row, as `library.list` gives it.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Row {
    pub path: String,
    pub title: String,
    pub artist: String,
    pub bpm: Option<f64>,
    pub key: Option<String>,
    pub key_source: Option<String>,
    pub energy: Option<f64>,
    pub length_s: Option<f64>,
    pub analysed: bool,
    pub stale: bool,
    pub outdated: bool,
    pub missing: bool,
    /// Taken out of djforge's library (its file is still there).
    pub removed: bool,
    /// Why it mixes (compatible rows).
    pub why: Option<String>,
}

impl Row {
    fn of(v: &Value) -> Row {
        let s = |k: &str| v.get(k).and_then(Value::as_str).map(str::to_string);
        let b = |k: &str| v.get(k).and_then(Value::as_bool).unwrap_or(false);
        let f = |k: &str| v.get(k).and_then(Value::as_f64).filter(|x| x.is_finite());
        let path = s("path").unwrap_or_default();
        Row {
            title: s("title").filter(|t| !t.trim().is_empty()).or_else(|| s("name")).unwrap_or_else(|| path.clone()),
            artist: s("artist").unwrap_or_default(),
            path,
            bpm: f("bpm"),
            key: s("key"),
            key_source: s("key_source"),
            energy: f("energy"),
            length_s: f("length_s"),
            analysed: b("analysed"),
            stale: b("stale"),
            outdated: b("outdated"),
            missing: b("missing"),
            removed: b("removed"),
            why: s("why"),
        }
    }

    /// The row's state icon (colour, tooltip), if it isn't simply analysed.
    fn status(&self) -> Option<(Color32, &'static str)> {
        if self.missing {
            Some((Color32::from_rgb(0xe0, 0x34, 0x2c), "Missing: no file there"))
        } else if self.outdated {
            Some((Color32::from_rgb(0x5a, 0x9b, 0xff), "Outdated: analysed by another mixforge version (analysed again on load)"))
        } else if self.stale {
            Some((Color32::from_rgb(0xff, 0xa8, 0x2e), "Stale: the file changed since mixforge analysed it"))
        } else if !self.analysed {
            Some((Color32::from_gray(120), "Not analysed (analysed on load)"))
        } else {
            None
        }
    }
}

/// A root of the folder browser (`library.folders`).
#[derive(Debug, Clone, PartialEq)]
pub struct Root {
    pub path: String,
    pub name: String,
    pub added: bool,
    pub found: bool,
}

/// A track dragged from the browser.
#[derive(Debug, Clone)]
pub struct Dragged(pub String);

/// The browser's state between frames.
#[derive(Debug, Default)]
pub struct Browser {
    pub source: Source,
    pub query: String,
    pub sort: Option<&'static str>,
    pub desc: bool,
    pub offset: usize,
    pub rows: Vec<Row>,
    pub total: usize,
    /// A folder's subfolders (path, name).
    pub subfolders: Vec<(String, String)>,
    pub roots: Vec<Root>,
    roots_read: bool,
    pub selected: Option<usize>,
    /// The last query asked, and whether its rows were the last read's while another ran.
    asked: Option<String>,
    stale_rows: bool,
    /// The query running, under its key, and when the search text last changed (UI time).
    running: Option<(String, soundcraft_engine::LibraryQuery)>,
    typed: Option<f64>,
    /// The selection moved by key: scroll to it.
    reveal: bool,
    pub error: Option<String>,
    /// The crates (name, tracks, minutes), read again after any change to them.
    pub crates: Vec<(String, usize, Option<f64>)>,
    crates_read: bool,
    /// DJ mixes (over 15 minutes) listed too; how many the last listing hid.
    pub show_long: bool,
    pub long_hidden: usize,
    /// Only the tracks taken out of djforge's library listed (to put back); how many the last
    /// listing hid.
    pub show_removed: bool,
    pub removed_hidden: usize,
    /// Tracks the listing covers that nothing has analysed.
    pub unanalysed: usize,
    /// The rows' cover art and waveform previews.
    pub previews: crate::library_preview::Previews,
}

impl Browser {
    /// The selected row's path.
    pub fn selected_path(&self) -> Option<String> {
        self.selected.and_then(|i| self.rows.get(i)).map(|r| r.path.clone())
    }

    /// Moves the selection `by` rows (Up/Down), on to the next or previous page past either end,
    /// and scrolls to it.
    pub fn step_selection(&mut self, by: isize) {
        let n = self.rows.len();
        if n == 0 {
            return;
        }
        let i = self.selected.unwrap_or(0) as isize + if self.selected.is_some() { by } else { 0 };
        if i < 0 && self.offset > 0 {
            self.offset = self.offset.saturating_sub(PAGE);
            self.selected = Some(PAGE - 1);
        } else if i >= n as isize && self.offset + n < self.total {
            self.offset += PAGE;
            self.selected = Some(0);
        } else {
            self.selected = Some(i.clamp(0, n as isize - 1) as usize);
        }
        self.reveal = true;
    }

    /// Whether the rows shown are awaiting a query's answer.
    pub fn querying(&self) -> bool {
        self.running.is_some()
    }
}

/// The query for what the browser shows: (command, parameters), plus what else makes its
/// answer change (a compatible list follows the deck's track and tempo).
fn query(app: &SoundApp) -> (&'static str, Value, String) {
    let b = &app.decks_view.browser;
    let mut p = json!({"offset": b.offset, "limit": PAGE});
    if let Some(s) = b.sort {
        p["sort"] = json!(s);
        p["desc"] = json!(b.desc);
    }
    let q = b.query.trim();
    if !q.is_empty() {
        p["query"] = json!(q);
    }
    if b.show_long && !matches!(b.source, Source::Crate(_)) {
        p["long"] = json!(true);
    }
    if b.show_removed && !matches!(b.source, Source::Crate(_)) {
        p["removed"] = json!("only");
    }
    let mut extra = String::new();
    let id = match &b.source {
        Source::Library => {
            if q.is_empty() {
                "library.list"
            } else {
                "library.search"
            }
        }
        Source::Folder { path, .. } => {
            p["source"] = json!("folder");
            p["folder"] = json!(path);
            "library.list"
        }
        Source::Crate(name) => {
            p["source"] = json!("crate");
            p["crate"] = json!(name);
            "library.list"
        }
        Source::Compatible(d) => {
            p["deck"] = json!(d.id());
            let s = app.engine.deck_status.decks.get(d.index()).copied().unwrap_or_default();
            let track = app.engine.deck_tracks.get(d.index()).and_then(Option::as_ref);
            // Its steady tempo to the half BPM: not a nudge or sync's correction, nor every beat
            // of a grid whose tempo moves.
            let bpm = track.and_then(|t| t.bpm).map_or(s.bpm, |b| b * (1.0 + s.pitch));
            extra = format!("{} {:.0}", track.map(|t| t.path.as_str()).unwrap_or_default(), (bpm * 2.0).round());
            "library.compatible"
        }
    };
    (id, p, extra)
}

/// Takes a query's answer when it is in, and starts the browser's query when what it asks
/// changed or a read of the libraries ended (none while the search text is being typed).
pub fn refresh(app: &mut SoundApp, now: f64) {
    if !app.decks_view.browser.roots_read {
        read_roots(app);
    }
    if !app.decks_view.browser.crates_read {
        read_crates(app);
    }
    if app.decks_view.browser.running.as_ref().is_some_and(|(_, q)| q.finished())
        && let Some((key, q)) = app.decks_view.browser.running.take()
    {
        // An answer to an older question is dropped: the latest asked is asked next.
        if app.decks_view.browser.asked.as_deref() == Some(key.as_str()) {
            take(app, q.take());
        }
    }
    if app.decks_view.browser.running.is_some() || app.decks_view.browser.typed.is_some_and(|t| now - t < DEBOUNCE_S) {
        return;
    }
    let (id, p, extra) = query(app);
    let key = format!("{id} {p} {extra}");
    let reread = app.decks_view.browser.stale_rows && !app.engine.library_loading();
    if app.decks_view.browser.asked.as_deref() == Some(key.as_str()) && !reread {
        return;
    }
    let empty_deck =
        matches!(app.decks_view.browser.source, Source::Compatible(d) if app.engine.deck_tracks.get(d.index()).is_none_or(Option::is_none));
    let b = &mut app.decks_view.browser;
    b.asked = Some(key.clone());
    if empty_deck {
        b.rows.clear();
        b.total = 0;
        b.subfolders.clear();
        b.error = Some("Load a track on the deck to see what mixes with it".into());
        b.stale_rows = false;
        return;
    }
    match app.engine.start_library_query(id, &p) {
        Ok(q) => app.decks_view.browser.running = Some((key, q)),
        Err(e) => take(app, Err(e)),
    }
}

/// Shows a query's answer.
fn take(app: &mut SoundApp, r: soundcraft_engine::Result<Value>) {
    let b = &mut app.decks_view.browser;
    match r {
        Ok(v) => {
            let before = b.selected_path();
            b.rows = v.get("rows").and_then(Value::as_array).map(|a| a.iter().map(Row::of).collect()).unwrap_or_default();
            b.total = v.get("total").and_then(Value::as_u64).and_then(|n| usize::try_from(n).ok()).unwrap_or(b.rows.len());
            b.subfolders = v
                .get("folders")
                .and_then(Value::as_array)
                .map(|a| a.iter().filter_map(|f| Some((f.get("path")?.as_str()?.to_string(), f.get("name")?.as_str()?.to_string()))).collect())
                .unwrap_or_default();
            b.stale_rows = v.get("loading").and_then(Value::as_bool).unwrap_or(false);
            b.long_hidden = v.get("long_hidden").and_then(Value::as_u64).and_then(|n| usize::try_from(n).ok()).unwrap_or(0);
            b.unanalysed = v.get("unanalysed").and_then(Value::as_u64).and_then(|n| usize::try_from(n).ok()).unwrap_or(0);
            b.removed_hidden = v.get("removed_hidden").and_then(Value::as_u64).and_then(|n| usize::try_from(n).ok()).unwrap_or(0);
            b.error = v.get("library_error").and_then(Value::as_str).map(|e| format!("mixforge's library: {e}"));
            // The selection stays on its track, or on the row asked for (a page turned by key).
            let kept = before.and_then(|p| b.rows.iter().position(|r| r.path == p));
            b.selected = kept.or(b.selected.filter(|i| *i < b.rows.len())).or(if b.rows.is_empty() { None } else { Some(0) });
        }
        Err(e) => {
            b.rows.clear();
            b.total = 0;
            b.subfolders.clear();
            b.stale_rows = false;
            // The engine's wording names the command; the browser says what it means here.
            let e = e.to_string();
            b.error = Some(e.split_once("`: ").map_or(e.clone(), |(_, why)| why.to_string()));
        }
    }
}

/// The crates, for the Crates menu and a row's Add to Crate.
fn read_crates(app: &mut SoundApp) {
    app.decks_view.browser.crates_read = true;
    let Ok(v) = app.engine.execute("crate.list", &json!({})) else { return };
    app.decks_view.browser.crates = v
        .get("crates")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(|c| {
                    let name = c.get("name")?.as_str()?.to_string();
                    let n = c.get("tracks").and_then(Value::as_u64).and_then(|n| usize::try_from(n).ok()).unwrap_or(0);
                    Some((name, n, c.get("minutes").and_then(Value::as_f64)))
                })
                .collect()
        })
        .unwrap_or_default();
}

/// Minutes as "3 h 05" or "47 min".
fn hours(m: f64) -> String {
    let m = m.round().max(0.0) as u64;
    if m >= 60 { format!("{} h {:02}", m / 60, m % 60) } else { format!("{m} min") }
}

fn read_roots(app: &mut SoundApp) {
    let b = &mut app.decks_view.browser;
    b.roots_read = true;
    let Ok(v) = app.engine.execute("library.folders", &json!({})) else { return };
    app.decks_view.browser.roots = roots_of(&v);
}

/// The browser's roots in `library.folders`' answer.
fn roots_of(v: &Value) -> Vec<Root> {
    v.get("roots")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(|f| {
                    Some(Root {
                        path: f.get("path")?.as_str()?.to_string(),
                        name: f.get("name").and_then(Value::as_str).unwrap_or("Folder").to_string(),
                        added: f.get("kind").and_then(Value::as_str) == Some("added"),
                        found: f.get("found").and_then(Value::as_bool).unwrap_or(true),
                    })
                })
                .collect()
        })
        .unwrap_or_default()
}

/// Forgets the folders read and the rows asked for, so both are read again.
pub fn reread(app: &mut SoundApp) {
    let b = &mut app.decks_view.browser;
    b.roots_read = false;
    b.asked = None;
}

fn tab(ui: &mut Ui, label: &str, on: bool, tip: &str) -> bool {
    let t = Tokens::current();
    let g = ui.painter().layout_no_wrap(label.to_string(), bold(11.0), if on { t.accent_text } else { t.text });
    let (r, resp) = ui.allocate_exact_size(vec2(g.size().x + 18.0, 22.0), Sense::click());
    ui.painter().rect_filled(
        r,
        3.0,
        if on {
            t.tab_on
        } else if resp.hovered() {
            t.button_hi
        } else {
            t.button
        },
    );
    ui.painter().galley(pos2(r.min.x + 9.0, r.center().y - g.size().y * 0.5), g, Color32::WHITE);
    let label = label.to_string();
    resp.widget_info(|| egui::WidgetInfo::selected(egui::WidgetType::Button, true, on, &label));
    resp.on_hover_text(tip).clicked()
}

/// What a click in the browser asked for.
enum Act {
    Source(Source),
    Load(String, Option<DeckId>),
    Sort(&'static str),
    Enter(String),
    Up,
    Page(isize),
    AddFolder,
    RemoveFolder(String),
    Analyse(String),
    /// Build a crate around a track (its path).
    BuildCrate(String),
    /// A track added to a crate, or to a new one.
    AddToCrate(String, String),
    NewCrate(String),
    RemoveFromCrate(String, String),
    RenameCrate(String, String),
    DeleteCrate(String),
    /// Split stems for tracks (paths) or a crate (its name), in the background.
    SplitStems(Vec<String>),
    SplitCrate(String),
    /// Long mixes listed, or left out again.
    ToggleLong,
    /// The removed tracks listed (to put back), or the library again.
    ToggleRemoved,
    /// Every track nothing has analysed, analysed by djforge in the background.
    AnalyseAll,
    /// Tracks taken out of djforge's library (their files stay), or put back.
    RemoveTracks(Vec<String>),
    RestoreTracks(Vec<String>),
}

/// Draws the browser in `ui`'s rect.
pub fn show(app: &mut SoundApp, ui: &mut Ui) {
    let now = ui.input(|i| i.time);
    refresh(app, now);
    if app.decks_view.browser.typed.is_some() || app.decks_view.browser.querying() {
        // Frames until the debounce is over and the answer is in.
        ui.ctx().request_repaint_after(std::time::Duration::from_millis(30));
    }
    if app.decks_view.browser.typed.is_some_and(|t| now - t >= DEBOUNCE_S) {
        app.decks_view.browser.typed = None;
    }
    let t = Tokens::current();
    let mut act: Option<Act> = None;
    let full = ui.max_rect();
    ui.painter().rect_filled(full, 0.0, t.panel_bg);
    ui.spacing_mut().item_spacing = vec2(4.0, 4.0);
    let b = &app.decks_view.browser;
    // Sources, search and paging.
    ui.horizontal(|ui| {
        ui.add_space(6.0);
        if tab(ui, "Library", b.source == Source::Library, "Every track: mixforge's and the audio files in your folders") {
            act = Some(Act::Source(Source::Library));
        }
        for r in &b.roots {
            let on = matches!(&b.source, Source::Folder { root, .. } if *root == r.path);
            let tip = if r.found { r.path.clone() } else { format!("{} (not found)", r.path) };
            if tab(ui, &r.name, on, &tip) {
                act = Some(Act::Source(Source::Folder { root: r.path.clone(), path: r.path.clone() }));
            }
        }
        for d in DeckId::ALL {
            let label = format!("Compatible with {}", d.id().to_uppercase());
            if tab(ui, &label, b.source == Source::Compatible(d), "Key ±1 or relative, tempo within 6 %") {
                act = Some(Act::Source(Source::Compatible(d)));
            }
        }
        // The crates: a menu of them (the one shown named on it), to show, rename or delete.
        let shown = match &b.source {
            Source::Crate(n) => Some(n.clone()),
            _ => None,
        };
        let crates = b.crates.clone();
        let label = shown.as_ref().map_or_else(|| "Crates".to_string(), |n| format!("Crate: {n}"));
        let menu = ui.menu_button(egui::RichText::new(label).strong().color(if shown.is_some() { t.accent } else { t.text }), |ui| {
            if crates.is_empty() {
                ui.label("No crates yet. Right-click a track: Build a 2-Hour Crate Around This");
            }
            for (name, n, minutes) in &crates {
                let text = format!("{name}   ({n} tracks{})", minutes.map_or_else(String::new, |m| format!(", {}", hours(m))));
                if ui.selectable_label(shown.as_deref() == Some(name.as_str()), text).clicked() {
                    act = Some(Act::Source(Source::Crate(name.clone())));
                    ui.close();
                }
            }
            if let Some(name) = &shown {
                ui.separator();
                let id = ui.id().with(("crate_rename", name.as_str()));
                let mut text = ui.data_mut(|d| d.get_temp::<String>(id)).unwrap_or_else(|| name.clone());
                ui.horizontal(|ui| {
                    ui.label("Name");
                    ui.add(egui::TextEdit::singleline(&mut text).desired_width(180.0));
                    if ui.button("Rename").clicked() && !text.trim().is_empty() && text.trim() != name {
                        act = Some(Act::RenameCrate(name.clone(), text.trim().to_string()));
                        ui.close();
                    }
                });
                ui.data_mut(|d| d.insert_temp(id, text));
                if ui
                    .button("Split Stems for This Crate")
                    .on_hover_text("Every track of the crate split in the background, one at a time (minutes each; tracks split already are skipped)")
                    .clicked()
                {
                    act = Some(Act::SplitCrate(name.clone()));
                    ui.close();
                }
                ui.menu_button("Delete This Crate", |ui| {
                    if ui.button(format!("Yes, Delete \"{name}\" (its tracks are left alone)")).clicked() {
                        act = Some(Act::DeleteCrate(name.clone()));
                        ui.close();
                    }
                });
            }
        });
        menu.response.on_hover_text("Crates: lists of tracks to play from (right-click a track to build one around it)");
        if ui.small_button("+ Folder").on_hover_text("Add a folder to the browser").clicked() {
            act = Some(Act::AddFolder);
        }
        if let Source::Folder { root, .. } = &b.source
            && b.roots.iter().any(|r| r.path == *root && r.added)
            && ui.small_button("− Folder").on_hover_text("Take this folder off the browser (the folder itself is left alone)").clicked()
        {
            act = Some(Act::RemoveFolder(root.clone()));
        }
    });
    ui.horizontal(|ui| {
        ui.add_space(6.0);
        let search =
            ui.add(egui::TextEdit::singleline(&mut app.decks_view.browser.query).hint_text("Search title, artist, file…").desired_width(260.0));
        if search.changed() {
            app.decks_view.browser.offset = 0;
            app.decks_view.browser.typed = Some(now);
        }
        let b = &app.decks_view.browser;
        let (from, to) = (b.offset.min(b.total), (b.offset + b.rows.len()).min(b.total));
        ui.label(egui::RichText::new(format!("{}–{} of {}", if b.total == 0 { 0 } else { from + 1 }, to, b.total)).color(t.text_dim));
        if ui.add_enabled(b.offset > 0, egui::Button::new("◀").small()).on_hover_text("Previous page").clicked() {
            act = Some(Act::Page(-1));
        }
        if ui.add_enabled(to < b.total, egui::Button::new("▶").small()).on_hover_text("Next page").clicked() {
            act = Some(Act::Page(1));
        }
        if !matches!(b.source, Source::Crate(_)) && (b.long_hidden > 0 || b.show_long) {
            let (label, tip) = if b.show_long {
                ("Hide long mixes".to_string(), "Leave out DJ mixes over 15 minutes".to_string())
            } else {
                let n = b.long_hidden;
                (
                    format!("{n} long mix{} hidden", if n == 1 { "" } else { "es" }),
                    "DJ mixes over 15 minutes are left out: click to list them".to_string(),
                )
            };
            if ui.small_button(label).on_hover_text(tip).clicked() {
                act = Some(Act::ToggleLong);
            }
        }
        if !matches!(b.source, Source::Crate(_)) && !b.show_removed && b.unanalysed > 0 {
            let n = b.unanalysed;
            let busy = app.jobs.iter().any(|j| j.1 == "analyse");
            if ui
                .add_enabled(!busy, egui::Button::new(format!("Analyse {n} unanalysed")).small())
                .on_hover_text("djforge's analysis of every track in the library not analysed yet: beat grid, key and energy, two at a time in the background (about 10 seconds each)")
                .clicked()
            {
                act = Some(Act::AnalyseAll);
            }
        }
        if !matches!(b.source, Source::Crate(_)) && (b.removed_hidden > 0 || b.show_removed) {
            let (label, tip) = if b.show_removed {
                ("Done".to_string(), "Back to the library (right-click a track here to put it back)".to_string())
            } else {
                let n = b.removed_hidden;
                (
                    format!("{n} removed"),
                    "Tracks you took out of djforge (their files are still on disk): click to see them and put any back".to_string(),
                )
            };
            if ui.small_button(label).on_hover_text(tip).clicked() {
                act = Some(Act::ToggleRemoved);
            }
        }
        if app.engine.library_loading() || b.stale_rows || b.running.is_some() {
            ui.spinner();
            ui.label(egui::RichText::new("library loading…").color(t.text_dim));
        }
        if let Some(e) = &b.error {
            ui.label(egui::RichText::new(e).color(t.text_dim));
        }
        if let Source::Folder { root, path } = &b.source
            && root != path
            && ui.small_button("⬆ Up").clicked()
        {
            act = Some(Act::Up);
        }
    });
    // The table.
    let loading = app.engine.library_loading();
    app.decks_view.browser.previews.poll(ui.ctx(), loading);
    let area = ui.available_rect_before_wrap();
    let cols = columns(area.width() - 12.0);
    let head = Rect::from_min_size(pos2(area.min.x + 6.0, area.min.y), vec2(area.width() - 12.0, ROW_H));
    ui.painter().rect_filled(head, 0.0, t.panel_bg2);
    let b = &app.decks_view.browser;
    for (i, (name, sort, x, w)) in cols.iter().enumerate() {
        let r = Rect::from_min_size(pos2(head.min.x + x, head.min.y), vec2(*w, ROW_H));
        let resp = ui.interact(r, ui.id().with(("lib_head", i)), if sort.is_some() { Sense::click() } else { Sense::hover() });
        let arrow = if sort.is_some() && b.sort == *sort { if b.desc { " ▼" } else { " ▲" } } else { "" };
        ui.painter().text(pos2(r.min.x + 4.0, r.center().y), Align2::LEFT_CENTER, format!("{name}{arrow}"), bold(10.5), t.text_dim);
        if let Some(s) = sort {
            let label = format!("Sort by {name}");
            resp.widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Button, true, &label));
            if resp.clicked() {
                act = Some(Act::Sort(s));
            }
        }
    }
    let body = Rect::from_min_max(pos2(area.min.x, head.max.y), area.max);
    let mut child = ui.new_child(egui::UiBuilder::new().max_rect(body));
    let subs = b.subfolders.clone();
    let n = subs.len() + b.rows.len();
    let mut scroll = egui::ScrollArea::vertical().auto_shrink([false, false]).id_salt("lib_rows");
    if std::mem::take(&mut app.decks_view.browser.reveal)
        && let Some(k) = app.decks_view.browser.selected
    {
        // Keep the selected row in view: scrolled only when it is off the list's visible part.
        let row_top = (subs.len() + k) as f32 * (ROW_H + child.spacing().item_spacing.y);
        let id = child.make_persistent_id("lib_rows");
        let shown = egui::scroll_area::State::load(child.ctx(), id).map_or(0.0, |st| st.offset.y);
        let h = body.height();
        if row_top < shown {
            scroll = scroll.vertical_scroll_offset(row_top);
        } else if row_top + ROW_H > shown + h {
            scroll = scroll.vertical_scroll_offset((row_top + ROW_H - h).max(0.0));
        }
    }
    scroll.show_rows(&mut child, ROW_H, n, |ui, range| {
        for i in range {
            let (r, resp) = ui.allocate_exact_size(vec2(ui.available_width(), ROW_H), Sense::click_and_drag());
            let r = Rect::from_min_max(pos2(r.min.x + 6.0, r.min.y), pos2(r.max.x - 6.0, r.max.y));
            if let Some((path, name)) = subs.get(i) {
                if resp.hovered() {
                    ui.painter().rect_filled(r, 0.0, t.button_hi);
                }
                ui.painter().text(pos2(r.min.x + 26.0, r.center().y), Align2::LEFT_CENTER, format!("▸ {name}"), regular(12.0), t.text);
                let label = format!("Folder {name}");
                resp.widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Button, true, &label));
                if resp.double_clicked() || resp.clicked() {
                    act = Some(Act::Enter(path.clone()));
                }
                continue;
            }
            let k = i - subs.len();
            let b = &app.decks_view.browser;
            let Some(row) = b.rows.get(k).cloned() else { continue };
            let row = &row;
            let sel = b.selected == Some(k);
            if sel {
                ui.painter().rect_filled(r, 0.0, t.row_selected);
            } else if resp.hovered() {
                ui.painter().rect_filled(r, 0.0, t.button_hi);
            } else if k % 2 == 1 {
                ui.painter().rect_filled(r, 0.0, t.panel_bg2.gamma_multiply(0.5));
            }
            let ctx = ui.ctx().clone();
            let engine = &app.engine;
            let previews = &mut app.decks_view.browser.previews;
            let preview = if row.missing { None } else { previews.get(&ctx, &row.path, || engine.preview_job(&row.path)) };
            draw_row(ui, r, row, &cols, preview);
            let label = format!("Track {}", row.title);
            resp.widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Button, true, &label));
            let resp = match &row.why {
                Some(why) => resp.on_hover_text(why.clone()),
                None => resp,
            };
            resp.dnd_set_drag_payload(Dragged(row.path.clone()));
            if resp.double_clicked() {
                act = Some(Act::Load(row.path.clone(), None));
            } else if resp.clicked() || resp.drag_started() {
                app.decks_view.browser.selected = Some(k);
            }
            let path = row.path.clone();
            let removed = row.removed;
            let crate_names: Vec<String> = app.decks_view.browser.crates.iter().map(|c| c.0.clone()).collect();
            let in_crate = match &app.decks_view.browser.source {
                Source::Crate(n) => Some(n.clone()),
                _ => None,
            };
            resp.context_menu(|ui| {
                for d in DeckId::ALL {
                    if ui.button(format!("Load to Deck {}", d.id().to_uppercase())).clicked() {
                        act = Some(Act::Load(path.clone(), Some(d)));
                        ui.close();
                    }
                }
                ui.separator();
                if ui
                    .button("Build a 2-Hour Crate Around This")
                    .on_hover_text("A crate of the tracks that mix with this one and each other (key, tempo, energy): about 3 hours to choose from")
                    .clicked()
                {
                    act = Some(Act::BuildCrate(path.clone()));
                    ui.close();
                }
                ui.menu_button("Add to Crate", |ui| {
                    for name in &crate_names {
                        if ui.button(name).clicked() {
                            act = Some(Act::AddToCrate(name.clone(), path.clone()));
                            ui.close();
                        }
                    }
                    if !crate_names.is_empty() {
                        ui.separator();
                    }
                    if ui.button("New Crate").clicked() {
                        act = Some(Act::NewCrate(path.clone()));
                        ui.close();
                    }
                });
                if ui
                    .button("Split Stems")
                    .on_hover_text(
                        "Demucs splits it into vocals, drums, bass and other, in the background (minutes): it then loads on a deck with its stems",
                    )
                    .clicked()
                {
                    act = Some(Act::SplitStems(vec![path.clone()]));
                    ui.close();
                }
                if let Some(name) = &in_crate
                    && ui.button("Remove from This Crate").clicked()
                {
                    act = Some(Act::RemoveFromCrate(name.clone(), path.clone()));
                    ui.close();
                }
                ui.separator();
                if removed {
                    if ui.button("Put Back in djforge's Library").clicked() {
                        act = Some(Act::RestoreTracks(vec![path.clone()]));
                        ui.close();
                    }
                } else if in_crate.is_none()
                    && ui
                        .button("Remove from djforge")
                        .on_hover_text("Take it out of djforge's library (Delete key): the file stays on disk, and \"N removed\" puts it back")
                        .clicked()
                {
                    act = Some(Act::RemoveTracks(vec![path.clone()]));
                    ui.close();
                }
                if ui
                    .button("Analyse")
                    .on_hover_text("djforge's analysis: beat grid, key, loudness and energy (in the background; again if it was done)")
                    .clicked()
                {
                    act = Some(Act::Analyse(path.clone()));
                    ui.close();
                }
                // MIDI Learn of the browser's own controls (as a controller's browse knob).
                ui.separator();
                use crate::deck_controls::LibraryControl;
                for c in [LibraryControl::Browse, LibraryControl::Previous, LibraryControl::Next, LibraryControl::Load] {
                    crate::midi_learn::menu_items_for(app, ui, crate::midi_learn::Target::Library { control: c }, c.label());
                }
            });
        }
    });
    if let Some(a) = act {
        apply(app, a);
    }
}

/// The columns: (name, sort key, x, width).
/// Title, then the tempo and key a trance DJ reads first, then the rest. Kept in
/// `draw_row`'s order.
fn columns(w: f32) -> Vec<(&'static str, Option<&'static str>, f32, f32)> {
    let preview = (w * 0.16).clamp(110.0, 220.0);
    let fixed = 22.0 + ROW_H + preview + 60.0 + 76.0 + 54.0 + 60.0;
    let flex = (w - fixed).max(120.0);
    let (tw, aw) = ((flex * 0.55).min(520.0), flex - (flex * 0.55).min(520.0));
    let mut x = 0.0;
    let mut out = Vec::new();
    for (name, sort, width) in [
        ("", None, 22.0),
        ("", None, ROW_H),
        ("Preview", None, preview),
        ("Title", Some("title"), tw),
        ("BPM", Some("bpm"), 60.0),
        ("Key", Some("key"), 76.0),
        ("Artist", Some("artist"), aw),
        ("Energy", Some("energy"), 54.0),
        ("Length", Some("length"), 60.0),
    ] {
        out.push((name, sort, x, width));
        x += width;
    }
    out
}

fn draw_row(ui: &Ui, r: Rect, row: &Row, cols: &[(&'static str, Option<&'static str>, f32, f32)], preview: Option<&crate::library_preview::Ready>) {
    let t = Tokens::current();
    let p = ui.painter();
    let cell = |i: usize| cols.get(i).map(|c| (r.min.x + c.2, c.3)).unwrap_or((r.min.x, 0.0));
    let y = r.center().y;
    let font = regular(13.5);
    if let Some((c, tip)) = row.status() {
        let (x, _) = cell(0);
        let dot = pos2(x + 11.0, y);
        p.circle_filled(dot, 4.0, c);
        let hit = Rect::from_center_size(dot, vec2(14.0, 14.0));
        if ui.rect_contains_pointer(hit) {
            egui::Tooltip::always_open(ui.ctx().clone(), ui.layer_id(), ui.id().with(("status", &row.path)), egui::PopupAnchor::Pointer)
                .show(|ui| ui.label(tip));
        }
    }
    let text = |i: usize, s: &str, c: Color32| {
        let (x, w) = cell(i);
        elided_text(p, pos2(x + 4.0, y), Align2::LEFT_CENTER, s, font.clone(), c, (w - 8.0).max(1.0));
    };
    let dim = if row.missing { t.text_dim } else { t.text };
    // Cover art, then the waveform coloured by its sections.
    let (cx, cw) = cell(1);
    let cover = Rect::from_min_size(pos2(cx + 2.0, r.min.y + 3.0), vec2(cw - 4.0, r.height() - 6.0));
    match preview.and_then(|pv| pv.cover.as_ref()) {
        Some(tex) => {
            p.image(tex.id(), cover, Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0)), Color32::WHITE);
        }
        None => {
            p.rect_filled(cover, 3.0, t.panel_bg2);
        }
    }
    let (wx, ww) = cell(2);
    let wave = Rect::from_min_max(pos2(wx + 4.0, r.min.y + 4.0), pos2(wx + ww - 6.0, r.max.y - 4.0));
    match preview {
        Some(pv) => crate::library_preview::draw(p, wave, pv, t.text_dim.gamma_multiply(0.6)),
        None => {
            p.rect_filled(Rect::from_min_max(pos2(wave.min.x, wave.max.y - 3.0), wave.max), 1.0, t.panel_bg2);
        }
    }
    text(3, &row.title, dim);
    text(4, &row.bpm.map_or_else(|| "–".into(), |b| format!("{b:.1}")), dim);
    let key = match (&row.key, &row.key_source) {
        (Some(k), Some(s)) => format!("{k} · {}", source_short(s)),
        (Some(k), None) => k.clone(),
        _ => "–".into(),
    };
    // The key in its colour (round the Camelot wheel), as on the decks.
    match row.key.as_deref().and_then(crate::decks_view::key_colour) {
        Some(kc) if !row.missing => {
            let (x, w) = cell(5);
            let g = p.layout_no_wrap(key.clone(), bold(12.5), kc);
            let chip = Rect::from_min_size(pos2(x + 2.0, y - g.size().y / 2.0 - 2.0), vec2((g.size().x + 10.0).min(w - 4.0), g.size().y + 4.0));
            p.rect_filled(chip, 4.0, kc.gamma_multiply(0.16));
            p.galley(pos2(chip.min.x + 5.0, chip.min.y + 2.0), g, kc);
        }
        _ => text(5, &key, dim),
    }
    text(6, &row.artist, t.text_dim);
    text(7, &row.energy.map_or_else(|| "–".into(), |e| format!("{e:.0}")), dim);
    text(8, &row.length_s.map_or_else(|| "–".into(), clock), dim);
    p.hline(r.x_range(), r.max.y, Stroke::new(1.0, Color32::from_black_alpha(40)));
}

/// A key source in a word: MIK, mf (mixforge), tag.
pub fn source_short(s: &str) -> &str {
    match s {
        "mik" => "MIK",
        "mixforge" => "mf",
        other => other,
    }
}

/// `m:ss`.
pub fn clock(secs: f64) -> String {
    if !secs.is_finite() || secs < 0.0 {
        return "–".into();
    }
    let s = secs.floor() as u64;
    format!("{}:{:02}", s / 60, s % 60)
}

fn apply(app: &mut SoundApp, a: Act) {
    let b = &mut app.decks_view.browser;
    match a {
        Act::Source(s) => {
            if b.source != s {
                b.source = s;
                b.offset = 0;
                b.selected = None;
                b.show_removed = false;
            }
        }
        Act::Load(path, deck) => crate::decks_view::load(app, &path, deck, false),
        Act::Sort(s) => {
            if b.sort == Some(s) {
                b.desc = !b.desc;
            } else {
                b.sort = Some(s);
                b.desc = false;
            }
            b.offset = 0;
        }
        Act::Enter(path) => {
            if let Source::Folder { root, .. } = &b.source {
                b.source = Source::Folder { root: root.clone(), path };
                b.offset = 0;
                b.selected = None;
            }
        }
        Act::Up => {
            if let Source::Folder { root, path } = &b.source {
                let up = std::path::Path::new(path).parent().map(|p| p.to_string_lossy().into_owned()).filter(|p| p.len() >= root.len());
                b.source = Source::Folder { root: root.clone(), path: up.unwrap_or_else(|| root.clone()) };
                b.offset = 0;
            }
        }
        Act::ToggleLong => {
            b.show_long = !b.show_long;
            b.offset = 0;
            b.selected = None;
        }
        Act::ToggleRemoved => {
            b.show_removed = !b.show_removed;
            b.offset = 0;
            b.selected = None;
        }
        Act::RemoveTracks(paths) => remove_tracks(app, paths),
        Act::AnalyseAll => {
            if let Err(e) = app.run("library.analyze", json!({"unanalysed": true})) {
                app.ui.status = e;
            }
        }
        Act::RestoreTracks(paths) => {
            let n = paths.len();
            match app.run("library.restore_tracks", json!({"paths": paths})) {
                Ok(v) => {
                    let left = v.get("total").and_then(Value::as_u64).unwrap_or(0);
                    app.ui.status = format!("Put {n} track{} back in djforge's library", if n == 1 { "" } else { "s" });
                    if left == 0 {
                        app.decks_view.browser.show_removed = false;
                    }
                }
                Err(e) => app.ui.status = e,
            }
            reread(app);
        }
        Act::Page(d) => {
            b.offset = if d < 0 { b.offset.saturating_sub(PAGE) } else { b.offset.saturating_add(PAGE) };
            b.selected = None;
        }
        Act::AddFolder => add_folder(app),
        Act::Analyse(path) => {
            if let Err(e) = app.run("library.analyze", json!({"paths": [path], "force": true})) {
                app.ui.status = e;
            }
        }
        Act::RemoveFolder(path) => {
            if app.run("library.remove_folder", json!({"path": path})).is_ok() {
                app.decks_view.browser.source = Source::Library;
            }
            reread(app);
        }
        Act::BuildCrate(seed) => match app.run("crate.build", json!({"seed": seed, "minutes": 120})) {
            Ok(v) => {
                let name = v.get("name").and_then(Value::as_str).unwrap_or("").to_string();
                let n = v.get("tracks").and_then(Value::as_array).map_or(0, Vec::len);
                let got = v.get("minutes").and_then(Value::as_f64).unwrap_or(0.0);
                let wanted = v.get("wanted").and_then(Value::as_f64).unwrap_or(120.0);
                let short = if got < wanted * 1.5 - 1.0 { " (all that mixes well with it in the library)" } else { "" };
                app.ui.status = format!("Crate \"{name}\": {n} tracks, {} to choose from for a {} set{short}", hours(got), hours(wanted));
                show_crate(app, name);
            }
            Err(e) => app.ui.status = e,
        },
        Act::AddToCrate(name, path) => {
            match app.run("crate.add", json!({"name": name, "tracks": [path]})) {
                Ok(v) if v.get("added").and_then(Value::as_u64) == Some(0) => app.ui.status = format!("Already in the crate \"{name}\""),
                Ok(_) => app.ui.status = format!("Added to the crate \"{name}\""),
                Err(e) => app.ui.status = e,
            }
            crates_changed(app);
        }
        Act::NewCrate(path) => {
            let taken: Vec<String> = app.decks_view.browser.crates.iter().map(|c| c.0.to_lowercase()).collect();
            let name = (1..).map(|k| format!("Crate {k}")).find(|n| !taken.contains(&n.to_lowercase())).unwrap_or_else(|| "Crate".into());
            match app.run("crate.create", json!({"name": name, "tracks": [path]})) {
                Ok(_) => {
                    app.ui.status = format!("New crate \"{name}\" (rename it in the Crates menu)");
                    show_crate(app, name);
                }
                Err(e) => app.ui.status = e,
            }
        }
        Act::RemoveFromCrate(name, path) => {
            if let Err(e) = app.run("crate.remove", json!({"name": name, "tracks": [path]})) {
                app.ui.status = e;
            }
            crates_changed(app);
        }
        Act::RenameCrate(name, to) => match app.run("crate.rename", json!({"name": name, "to": to})) {
            Ok(_) => show_crate(app, to),
            Err(e) => app.ui.status = e,
        },
        Act::SplitStems(paths) => {
            if let Err(e) = app.run("library.split_stems", json!({"paths": paths})) {
                app.ui.status = e;
            }
        }
        Act::SplitCrate(name) => {
            if let Err(e) = app.run("library.split_stems", json!({"crate": name})) {
                app.ui.status = e;
            }
        }
        Act::DeleteCrate(name) => {
            match app.run("crate.delete", json!({"name": name})) {
                Ok(_) => {
                    app.ui.status = format!("Deleted the crate \"{name}\"");
                    app.decks_view.browser.source = Source::Library;
                }
                Err(e) => app.ui.status = e,
            }
            crates_changed(app);
        }
    }
}

/// The crates changed: read them again, and the rows shown.
fn crates_changed(app: &mut SoundApp) {
    app.decks_view.browser.crates_read = false;
    reread(app);
}

/// Shows crate `name` in its own order.
/// Adds a folder of music to the browser, picked in the system's folder dialog (else typed),
/// and shows it.
fn add_folder(app: &mut SoundApp) {
    let Some(pick) = &app.services.pick_folder else {
        let _ = app.dialogs.open_for_command(&app.engine, "library.add_folder");
        reread(app);
        return;
    };
    let start = app.decks_view.browser.roots.first().map(|r| r.path.clone()).unwrap_or_default();
    let Some(path) = pick(&start) else { return };
    match app.run("library.add_folder", json!({"path": path})) {
        Ok(_) => {
            let name = std::path::Path::new(&path).file_name().map_or_else(|| path.clone(), |n| n.to_string_lossy().into_owned());
            app.ui.status = format!("Added \"{name}\" to the library's folders");
            app.decks_view.browser.source = Source::Folder { root: path.clone(), path };
            app.decks_view.browser.offset = 0;
            app.decks_view.browser.selected = None;
            app.decks_view.browser.show_removed = false;
        }
        Err(e) => app.ui.status = e,
    }
    reread(app);
}

/// Takes tracks out of djforge's library (their files stay on disk).
pub fn remove_tracks(app: &mut SoundApp, paths: Vec<String>) {
    let n = paths.len();
    let title = match paths.as_slice() {
        [one] => app.decks_view.browser.rows.iter().find(|r| r.path == *one).map_or_else(|| one.clone(), |r| r.title.clone()),
        _ => format!("{n} tracks"),
    };
    match app.run("library.remove_tracks", json!({"paths": paths})) {
        Ok(_) => app.ui.status = format!("Removed \"{title}\" from djforge (the file is still on disk; \"removed\" puts it back)"),
        Err(e) => app.ui.status = e,
    }
    reread(app);
}

fn show_crate(app: &mut SoundApp, name: String) {
    let b = &mut app.decks_view.browser;
    b.source = Source::Crate(name);
    b.sort = None;
    b.offset = 0;
    b.selected = None;
    crates_changed(app);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rows_read_what_the_library_gives_and_name_their_state() {
        let r = Row::of(&json!({"path": "/m/a.mp3", "name": "a.mp3", "title": "", "bpm": 138.0, "key": "8A", "key_source": "mik",
            "analysed": false, "stale": false, "outdated": false, "missing": false}));
        assert_eq!(r.title, "a.mp3");
        assert_eq!(r.bpm, Some(138.0));
        assert!(r.status().is_some_and(|s| s.1.starts_with("Not analysed")));
        let m = Row::of(&json!({"path": "/m/b.mp3", "analysed": true, "missing": true}));
        assert!(m.status().is_some_and(|s| s.1.starts_with("Missing")));
        assert_eq!(clock(125.9), "2:05");
        assert_eq!(clock(f64::NAN), "–");
        assert!(Row::of(&json!({"path": "/m/c.mp3", "removed": true})).removed);
    }

    #[test]
    fn the_folder_tabs_are_the_roots_library_folders_gives() {
        let dir = std::env::temp_dir().join(format!("djforge-roots-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut e = soundcraft_engine::Engine::default();
        e.set_library_folders(Some(dir.clone()), None);
        let roots = roots_of(&e.execute("library.folders", &json!({})).unwrap());
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(roots.len(), 1, "the Music folder");
        assert_eq!((roots[0].path.as_str(), roots[0].added, roots[0].found), (dir.to_str().unwrap(), false, true));
    }
}
