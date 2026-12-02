//! The Decks tab's waveforms: the big scrolling one of each deck, centred on its playhead, and
//! the overview of the whole track.
//!
//! Neither reads the samples per frame. Each column (one physical pixel) sums up a window of
//! source samples anchored to an absolute index, from the audio's min/max mipmap
//! (`SourceAudio::peaks`) and its band mipmap (`SourceAudio::bands`), and the columns are kept in
//! a [`ColumnCache`]: while a deck plays, a frame computes only the few columns that scrolled
//! into view. The cache starts over when the track, the zoom, the tempo (the deck's rate scales
//! the waveform so synced decks' beats line up) or the bands change.

use crate::theme::Tokens;
use crate::waveform::{band_colour, smooth_bands, smoothing_radius};
use egui::{Align2, Color32, Mesh, Painter, Pos2, Rect, Stroke, pos2, vec2};
use soundcraft_mix::{DeckState, DeckTrack, HOT_CUES};
use soundcraft_model::SourceAudio;
use std::collections::VecDeque;

/// The hot cue colours, A to H.
pub const HOT_CUE_COLOURS: [Color32; HOT_CUES] = [
    Color32::from_rgb(0x3c, 0xcf, 0x4e),
    Color32::from_rgb(0xff, 0x4f, 0x5e),
    Color32::from_rgb(0xff, 0x9a, 0x2e),
    Color32::from_rgb(0xff, 0xd5, 0x2e),
    Color32::from_rgb(0x2e, 0xc7, 0xff),
    Color32::from_rgb(0x5a, 0x74, 0xff),
    Color32::from_rgb(0xb0, 0x5c, 0xff),
    Color32::from_rgb(0xff, 0x5c, 0xcf),
];

/// A hot cue's letter (slot 0 is A).
pub fn hot_cue_letter(slot: usize) -> char {
    char::from(b'A'.saturating_add(u8::try_from(slot).unwrap_or(25).min(25)))
}

/// The colour of hot cue `slot`.
pub fn hot_cue_colour(slot: usize) -> Color32 {
    HOT_CUE_COLOURS.get(slot).copied().unwrap_or(Color32::GRAY)
}

/// The most columns a waveform keeps (wider than any screen).
const MAX_COLS: usize = 8192;

/// One column: (low, high) of the samples in −1..1, and its colour. `None` outside the audio.
pub type Column = Option<(f32, f32, Color32)>;

/// Columns of one waveform, kept between frames.
#[derive(Debug, Default, Clone)]
pub struct ColumnCache {
    key: Option<(u64, u64, bool, u32)>,
    /// The absolute index of the first column kept.
    first: i64,
    cols: VecDeque<Column>,
    /// Columns computed since the cache was made (for the timing harness).
    pub computed: usize,
}

impl ColumnCache {
    /// The columns `[first, first + n)` of `audio` at `step` source samples each, computing only
    /// those not kept. `load` names the track (a new load starts over), `wave` colours columns
    /// without bands.
    pub fn columns(&mut self, audio: &SourceAudio, load: u64, step: f64, first: i64, n: usize, wave: Color32, by_freq: bool) -> &VecDeque<Column> {
        let n = n.min(MAX_COLS);
        let bands = by_freq && audio.bands_ready();
        let key = Some((load, step.to_bits(), bands, wave.to_srgba_unmultiplied().iter().fold(0u32, |a, b| a << 8 | u32::from(*b))));
        let end = first.saturating_add(n as i64);
        let kept_end = self.first.saturating_add(self.cols.len() as i64);
        if self.key != key || end <= self.first || first >= kept_end {
            self.key = key;
            self.first = first;
            self.cols = compute(audio, first, n, step, wave, bands).into();
            self.computed = self.computed.saturating_add(n);
            return &self.cols;
        }
        // Drop what scrolled out, then add what scrolled in at either end.
        while self.first < first && self.cols.pop_front().is_some() {
            self.first += 1;
        }
        while self.first.saturating_add(self.cols.len() as i64) > end && self.cols.pop_back().is_some() {}
        if first < self.first {
            let k = usize::try_from(self.first - first).unwrap_or(0);
            for c in compute(audio, first, k, step, wave, bands).into_iter().rev() {
                self.cols.push_front(c);
            }
            self.first = first;
            self.computed = self.computed.saturating_add(k);
        }
        let have = self.first.saturating_add(self.cols.len() as i64);
        if have < end {
            let k = usize::try_from(end - have).unwrap_or(0);
            self.cols.extend(compute(audio, have, k, step, wave, bands));
            self.computed = self.computed.saturating_add(k);
        }
        &self.cols
    }
}

/// Columns `[first, first + n)` at `step` samples each: both channels' (min, max), coloured by
/// the first channel's bands (`bands`) or `wave`.
fn compute(audio: &SourceAudio, first: i64, n: usize, step: f64, wave: Color32, bands: bool) -> Vec<Column> {
    let start = first as f64 * step;
    let mut spans: Vec<Option<(f32, f32)>> = vec![None; n];
    for (ch, peaks) in audio.peaks.iter().enumerate().take(2) {
        let Some(samples) = audio.channel(ch) else { continue };
        for (acc, s) in spans.iter_mut().zip(peaks.spans(samples, start, step, 0.0, n)) {
            *acc = match (*acc, s) {
                (Some((a, b)), Some((c, d))) => Some((a.min(c), b.max(d))),
                (x, None) => x,
                (None, y) => y,
            };
        }
    }
    let colours: Vec<Option<[f32; 3]>> = match audio.bands(0).filter(|b| bands && !b.is_empty()) {
        Some(b) => smooth_bands(&b.spans(start, step, 0.0, n), smoothing_radius(step, f64::from(audio.buffer.sample_rate))),
        None => Vec::new(),
    };
    spans
        .into_iter()
        .enumerate()
        .map(|(i, s)| s.map(|(lo, hi)| (lo, hi, colours.get(i).copied().flatten().and_then(band_colour).unwrap_or(wave))))
        .collect()
}

/// The waveforms' background, in every theme: near black, as on a DJ deck, so the band colours
/// and the grid read.
pub const WAVE_BG: Color32 = Color32::from_rgb(5, 6, 8);

/// A section's colour by mixforge's label: intro and outro blue, grooves (verses) teal, builds
/// orange, drops (choruses) violet, breakdowns silver; anything else a steady colour of its own.
pub fn section_colour(label: &str) -> Color32 {
    let l = label.to_ascii_lowercase();
    let has = |w: &str| l.contains(w);
    if has("intro") || has("outro") {
        Color32::from_rgb(0x3d, 0x7e, 0xf6)
    } else if has("build") || has("rise") || has("up") {
        Color32::from_rgb(0xf2, 0x9a, 0x2e)
    } else if has("break") || has("down") {
        Color32::from_rgb(0xb4, 0xbc, 0xd4)
    } else if has("drop") || has("chorus") || has("peak") {
        Color32::from_rgb(0x7c, 0x5c, 0xff)
    } else if has("verse") || has("groove") || has("main") {
        Color32::from_rgb(0x1f, 0xc4, 0xc0)
    } else {
        let h = l.bytes().fold(7u32, |h, b| h.wrapping_mul(31).wrapping_add(u32::from(b)));
        let palette = [Color32::from_rgb(0x2e, 0xc4, 0xb6), Color32::from_rgb(0xd9, 0x6c, 0xc9), Color32::from_rgb(0xc9, 0xc9, 0x4f)];
        palette.get(h as usize % palette.len()).copied().unwrap_or(Color32::GRAY)
    }
}

/// A section's label as shown: its first letter capitalised.
pub fn section_name(label: &str) -> String {
    let mut c = label.chars();
    c.next().map(|f| f.to_uppercase().chain(c).collect()).unwrap_or_default()
}

/// The section that starts within `slack` samples of `at`, if any.
pub fn section_at(track: &DeckTrack, at: f64, slack: f64) -> Option<&soundcraft_mix::Section> {
    track.sections.iter().find(|x| (x.start - at).abs() <= slack)
}

/// The next hot cue (else the next section start) ahead of `position`, and the whole beats to it
/// on the grid: (label, colour, bars, beats). `None` without a grid or anything ahead.
pub fn next_mark(track: &DeckTrack, s: &DeckState, position: f64) -> Option<(String, Color32, i64, i64)> {
    let g = track.grid.as_ref()?;
    let ahead = |at: f64| at > position + 1.0;
    let cue = s
        .hot
        .iter()
        .enumerate()
        .filter_map(|(slot, h)| h.filter(|h| ahead(*h)).map(|h| (h, hot_cue_letter(slot).to_string(), hot_cue_colour(slot))))
        .min_by(|a, b| a.0.total_cmp(&b.0));
    let section = || track.sections.iter().find(|x| ahead(x.start)).map(|x| (x.start, section_name(&x.label), section_colour(&x.label)));
    let (at, label, colour) = cue.or_else(section)?;
    let beats = (g.beat_at(at) - g.beat_at(position)).ceil().max(0.0) as i64;
    Some((label, colour, beats / 4, beats % 4))
}

/// Phrase lengths offered (bars).
pub const PHRASE_BARS: [u32; 4] = [4, 8, 16, 32];
/// The phrase length to start with (bars).
pub const DEFAULT_PHRASE_BARS: u32 = 8;

/// Where a deck stands in its phrase.
#[derive(Debug, Clone, PartialEq)]
pub struct Phrase {
    /// The bar within the phrase (1..=bars).
    pub bar: u32,
    pub bars: u32,
    /// The section it is in (its name and colour), if mixforge gave sections.
    pub section: Option<(String, Color32)>,
    /// Whole bars to the next section's start (rounded up), if there is one.
    pub to_next: Option<i64>,
    /// The next section's name.
    pub next: Option<String>,
    /// The beat (on the grid) its phrase started on.
    pub start_beat: f64,
}

/// The section holding source sample `pos`.
pub fn section_holding(track: &DeckTrack, pos: f64) -> Option<&soundcraft_mix::Section> {
    track.section_holding(pos)
}

/// Bar `beat` falls in, counted in phrases of `bars` bars from its section's start (rounded to
/// the beat), else from the grid's first downbeat: (bar within the phrase 1..=bars, the phrase's
/// first beat).
pub fn phrase_bar_at(track: &DeckTrack, beat: f64, bars: u32) -> Option<(u32, f64)> {
    track.phrase_at(beat, bars)
}

/// Where the playhead `position` stands in phrases of `bars` bars (see [`phrase_bar_at`]).
pub fn phrase(track: &DeckTrack, position: f64, bars: u32) -> Option<Phrase> {
    let g = track.grid.as_ref()?;
    let beat = g.beat_at(position);
    let (bar, start_beat) = phrase_bar_at(track, beat, bars)?;
    let here = section_holding(track, position);
    let next = track.sections.iter().find(|x| x.start > position + 1.0);
    let to_next = next.map(|x| ((g.beat_at(x.start).round() - beat) / 4.0).ceil() as i64);
    Some(Phrase {
        bar,
        bars,
        section: here.map(|x| (section_name(&x.label), section_colour(&x.label))),
        to_next,
        next: next.map(|x| section_name(&x.label)),
        start_beat,
    })
}

/// What a scrolling waveform shows.
pub struct Scrolling<'a> {
    pub track: &'a DeckTrack,
    pub state: &'a DeckState,
    /// The playhead (source samples), smoothed between published states.
    pub position: f64,
    /// Seconds of playback across the width.
    pub seconds: f64,
    /// The session's sample rate (the track's audio is at it).
    pub rate: f64,
    /// The steady tempo factor it is drawn at ([`steady_tempo`]).
    pub tempo: f64,
    pub by_freq: bool,
    pub tint: Color32,
    /// The phrase length its bars are numbered in.
    pub phrase_bars: u32,
    /// An action pre-triggered for a phrase on this waveform: where it fires (source samples)
    /// and what it is ("STOP", "▶ B", "JUMP").
    pub armed: Option<(f64, String)>,
}

/// A deck's free-running tempo as the waveforms take it: its rate, held through a jog nudge's
/// bend (gone within 60 ms of the last event) and followed once a new rate has lasted
/// [`RateHold::SETTLE`] seconds or is the pitch fader's.
#[derive(Debug, Default, Clone, Copy)]
pub struct RateHold {
    held: f64,
    last: f64,
    since: f64,
}

impl RateHold {
    pub const SETTLE: f64 = 0.25;

    /// The held rate for the deck's state `s` at UI time `now`.
    pub fn update(&mut self, s: &DeckState, now: f64) -> f64 {
        let fader = 1.0 + s.pitch;
        let fader = if fader.is_finite() && fader > 0.1 { fader } else { 1.0 };
        let rate = if s.rate.is_finite() && s.rate > 0.1 { s.rate } else { fader };
        if (rate - self.last).abs() > 1e-6 {
            self.last = rate;
            self.since = now;
        }
        if self.held <= 0.0 || self.held.is_nan() || (rate - fader).abs() < 1e-4 || now - self.since >= Self::SETTLE {
            self.held = rate;
        }
        self.held
    }
}

/// The tempo factor a deck's waveform is drawn at: its steady tempo, without a jog nudge's bend
/// or sync's phase correction, so the waveform holds still while they act. Free, that is its
/// held rate (`free`, from [`RateHold`]); synced, its master's over the two grids' tempos, so
/// synced beats are equally spaced on both. `bpm` are the grids' tempos. Rounded so a steady
/// deck keeps its columns.
pub fn steady_tempo(s: &DeckState, free: f64, bpm: Option<f64>, other: &DeckState, other_free: f64, other_bpm: Option<f64>) -> f64 {
    let ok = |b: Option<f64>| b.filter(|b| b.is_finite() && *b > 0.0);
    let r = match (ok(bpm), ok(other_bpm)) {
        // Following the other deck (when both say they follow, each keeps its own).
        (Some(mine), Some(theirs)) if s.synced && !s.master && other.load != 0 && !(other.synced && !other.master) => other_free * theirs / mine,
        _ => free,
    };
    let r = if r.is_finite() && (0.25..=4.0).contains(&r) { r } else { 1.0 };
    (r * 1000.0).round() / 1000.0
}

/// Draws a deck's scrolling waveform in `rect`, its playhead fixed in the centre.
pub fn scrolling(painter: &Painter, rect: Rect, cache: &mut ColumnCache, w: &Scrolling<'_>) {
    let t = Tokens::current();
    painter.rect_filled(rect, 2.0, WAVE_BG);
    let ppp = painter.pixels_per_point();
    let px = 1.0 / ppp;
    let width = f64::from(rect.width().max(1.0));
    // Source samples per point.
    let spp = (w.seconds * w.rate * w.tempo / width).max(1e-3);
    let step = spp * f64::from(px);
    let cx = rect.center().x;
    let x_at = |pos: f64| cx + ((pos - w.position) / spp) as f32;
    let left = w.position - spp * f64::from(cx - rect.min.x);
    let first = (left / step).floor() as i64;
    let n = ((rect.width() * ppp).ceil() as usize).saturating_add(2);
    let p = painter.with_clip_rect(rect.intersect(painter.clip_rect()));
    // The sections: a strip of their colours along the foot, each named where it starts.
    for x in &w.track.sections {
        let (x0, x1) = (x_at(x.start), x_at(x.end));
        if x1 < rect.min.x || x0 > rect.max.x {
            continue;
        }
        let c = section_colour(&x.label);
        if x0 >= rect.min.x - 80.0 {
            // Where it starts: "1 Break", its first bar and its name in a chip at the top.
            p.vline(x0, rect.y_range(), Stroke::new(1.5, c));
            let num = p.layout_no_wrap("1".into(), crate::theme::mono(11.0), Color32::WHITE);
            let name = p.layout_no_wrap(section_name(&x.label), crate::theme::bold(11.0), Color32::WHITE);
            let chip = Rect::from_min_size(pos2(x0 + num.size().x + 7.0, rect.min.y + 2.0), name.size() + vec2(8.0, 2.0));
            p.galley(pos2(x0 + 3.0, rect.min.y + 3.0), num, Color32::WHITE);
            p.rect_filled(chip, 3.0, c.gamma_multiply(0.8));
            p.galley(chip.min + vec2(4.0, 1.0), name, Color32::WHITE);
        }
    }
    // The loop, under the waveform.
    if let (Some(a), Some(b)) = (w.state.loop_in, w.state.loop_out) {
        let r = Rect::from_x_y_ranges(x_at(a).max(rect.min.x)..=x_at(b).min(rect.max.x), rect.y_range());
        if r.width() > 0.0 {
            // A light band with bars along its top and foot, and its ends marked.
            let (fill, edge) = if w.state.loop_on {
                (Color32::from_rgba_unmultiplied(255, 170, 40, 18), Color32::from_rgb(255, 170, 40))
            } else {
                (Color32::from_white_alpha(8), Color32::from_white_alpha(70))
            };
            p.rect_filled(r, 0.0, fill);
            for y in [r.min.y + 2.0, r.max.y - 2.0] {
                p.hline(r.x_range(), y, Stroke::new(3.0, edge.gamma_multiply(0.8)));
            }
            for x in [x_at(a), x_at(b)] {
                if r.x_range().contains(x) {
                    p.vline(x, rect.y_range(), Stroke::new(1.5, edge));
                }
            }
        }
    }
    let wave = crate::widgets::shade(w.tint, -0.15);
    let cols = cache.columns(&w.track.source, w.state.load, step, first, n, wave, w.by_freq);
    let cy = rect.center().y;
    let half = rect.height() * 0.46;
    let mut mesh = Mesh::default();
    let sections = &w.track.sections;
    let mut si = 0usize;
    for (i, c) in cols.iter().enumerate() {
        let Some((lo, hi, colour)) = *c else { continue };
        let pos = (first + i as i64) as f64 * step;
        // Coloured by the section it is in (the bands, when shown, give its light).
        while sections.get(si).is_some_and(|x| x.end <= pos) {
            si += 1;
        }
        let colour = match sections.get(si).filter(|x| x.start <= pos) {
            Some(x) => section_shade(section_colour(&x.label), colour, hi - lo, w.by_freq),
            None => colour,
        };
        let x0 = x_at(pos);
        let x1 = x0 + px;
        let top = cy - hi.clamp(-1.0, 1.0) * half;
        let bot = (cy - lo.clamp(-1.0, 1.0) * half).max(top + px);
        mesh.add_colored_rect(Rect::from_min_max(pos2(x0, top), pos2(x1, bot)), colour);
    }
    p.add(egui::Shape::mesh(mesh));
    // Beats and bars.
    if let Some(g) = &w.track.grid {
        let right = w.position + spp * f64::from(rect.max.x - cx);
        let (b0, b1) = (g.beat_at(left).ceil(), g.beat_at(right).floor());
        let mut b = b0;
        let mut drawn = 0;
        while b <= b1 && drawn < 1024 {
            let x = x_at(g.pos_at(b));
            let bar = (b.rem_euclid(4.0)).abs() < 1e-6;
            let (stroke, reach) =
                if bar { (Stroke::new(1.5, Color32::from_white_alpha(160)), 1.0) } else { (Stroke::new(1.0, Color32::from_white_alpha(115)), 0.3) };
            p.vline(x, rect.min.y..=rect.min.y + rect.height() * reach, stroke);
            if !bar {
                p.vline(x, rect.max.y - rect.height() * reach..=rect.max.y, stroke);
            } else if let Some((n, _)) =
                phrase_bar_at(w.track, b, w.phrase_bars).filter(|_| section_at(w.track, g.pos_at(b), g.period_at(g.pos_at(b)) / 2.0).is_none())
            {
                // The bar within its phrase; the phrase's first bar bright.
                let c = if n == 1 { Color32::WHITE } else { Color32::from_white_alpha(150) };
                p.text(pos2(x + 3.0, rect.min.y + 3.0), Align2::LEFT_TOP, n.to_string(), crate::theme::mono(11.0), c);
            }
            b += 1.0;
            drawn += 1;
        }
    }
    // The cue point and the hot cues.
    cue_flag(&p, x_at(w.state.cue), rect, t.accent, "CUE");
    for (slot, h) in w.state.hot.iter().enumerate() {
        if let Some(h) = h {
            let x = x_at(*h);
            if x >= rect.min.x - 20.0 && x <= rect.max.x + 20.0 {
                let c = hot_cue_colour(slot);
                p.vline(x, rect.y_range(), Stroke::new(1.0, c.gamma_multiply(0.7)));
                let tag = Rect::from_min_size(pos2(x, rect.min.y), vec2(14.0, 14.0));
                p.rect_filled(tag, 2.0, c);
                p.text(tag.center(), Align2::CENTER_CENTER, hot_cue_letter(slot), crate::theme::bold(10.0), Color32::BLACK);
            }
        }
    }
    // Bars and beats (16.2: 16 bars and 2 beats) to the next hot cue (else section), top right.
    if let Some((label, colour, bars, beats)) = next_mark(w.track, w.state, w.position) {
        // One line on a dark backing, inside the waveform: "C in 16.2 BARS".
        let lead = p.layout_no_wrap(format!("{label} in "), crate::theme::bold(11.0), colour);
        let num = p.layout_no_wrap(format!("{bars}.{beats}"), crate::theme::mono(16.0), colour);
        let unit = p.layout_no_wrap(" BARS".to_string(), crate::theme::bold(9.0), t.text_dim);
        let w = lead.size().x + num.size().x + unit.size().x;
        let h = num.size().y;
        let back = Rect::from_min_size(pos2(rect.max.x - w - 18.0, rect.min.y + 4.0), vec2(w + 12.0, h + 4.0));
        p.rect_filled(back, 4.0, WAVE_BG.gamma_multiply(0.85));
        let y = back.center().y;
        let mut x = back.min.x + 6.0;
        for g in [lead, num, unit] {
            let gw = g.size().x;
            let gy = y - g.size().y / 2.0;
            p.galley(pos2(x, gy), g, colour);
            x += gw;
        }
    }
    // A pre-triggered action: a pulsing line where it fires, named.
    if let Some((at, what)) = &w.armed {
        let x = x_at(*at);
        if x >= rect.min.x && x <= rect.max.x {
            let amber = Color32::from_rgb(255, 176, 32);
            p.vline(x, rect.y_range(), Stroke::new(3.0, amber));
            let g = p.layout_no_wrap(what.clone(), crate::theme::bold(11.0), Color32::BLACK);
            let chip = Rect::from_min_size(pos2(x + 3.0, rect.max.y - g.size().y - 6.0), g.size() + vec2(8.0, 4.0));
            p.rect_filled(chip, 3.0, amber);
            p.galley(chip.min + vec2(4.0, 2.0), g, Color32::BLACK);
        }
    }
    // The playhead, fixed.
    p.vline(cx, rect.y_range(), Stroke::new(2.0, Color32::WHITE));
    p.add(egui::Shape::convex_polygon(
        vec![pos2(cx - 5.0, rect.min.y), pos2(cx + 5.0, rect.min.y), pos2(cx, rect.min.y + 6.0)],
        Color32::WHITE,
        Stroke::NONE,
    ));
}

/// A section's colour for one waveform column: brighter the louder it is (`span`, the column's
/// peak to peak), and with `bands` lifted by its band colour's lightness.
fn section_shade(c: Color32, band: Color32, span: f32, bands: bool) -> Color32 {
    let amp = (span * 0.5).clamp(0.0, 1.0);
    let light = if bands {
        let [r, g, b, _] = band.to_array();
        (0.2126 * f32::from(r) + 0.7152 * f32::from(g) + 0.0722 * f32::from(b)) / 255.0
    } else {
        amp
    };
    let k = 0.55 + 0.45 * light.clamp(0.0, 1.0);
    let [r, g, b, _] = c.to_array();
    let lift = |v: u8| {
        let v = f32::from(v) * k;
        // The loudest parts glow towards white.
        let v = v + (255.0 - v) * (amp * amp * 0.35);
        v.round().clamp(0.0, 255.0) as u8
    };
    Color32::from_rgb(lift(r), lift(g), lift(b))
}

/// A cue mark: a line and a small triangle at the bottom.
fn cue_flag(p: &Painter, x: f32, rect: Rect, c: Color32, _label: &str) {
    if x < rect.min.x - 8.0 || x > rect.max.x + 8.0 {
        return;
    }
    p.vline(x, rect.y_range(), Stroke::new(1.0, c.gamma_multiply(0.8)));
    p.add(egui::Shape::convex_polygon(vec![pos2(x - 6.0, rect.max.y), pos2(x + 6.0, rect.max.y), pos2(x, rect.max.y - 8.0)], c, Stroke::NONE));
}

/// The overview's columns, kept until the track, the width or the bands change.
#[derive(Debug, Default, Clone)]
pub struct OverviewCache {
    key: Option<(u64, usize, bool)>,
    cols: Vec<Column>,
}

/// Draws the whole track across `rect`: the played part dimmed, the loop, the cue, the hot cues
/// and the playhead.
pub fn overview(
    painter: &Painter,
    rect: Rect,
    cache: &mut OverviewCache,
    track: &DeckTrack,
    s: &DeckState,
    position: f64,
    by_freq: bool,
    tint: Color32,
) {
    let t = Tokens::current();
    painter.rect_filled(rect, 2.0, WAVE_BG);
    let frames = track.frames().max(1) as f64;
    let ppp = painter.pixels_per_point();
    let n = ((rect.width() * ppp).ceil() as usize).clamp(1, MAX_COLS);
    let bands = by_freq && track.source.bands_ready();
    let key = Some((s.load, n, bands));
    if cache.key != key {
        cache.key = key;
        cache.cols = compute(&track.source, 0, n, frames / n as f64, crate::widgets::shade(tint, -0.15), bands);
    }
    let x_at = |pos: f64| rect.min.x + (pos / frames) as f32 * rect.width();
    let played = x_at(position);
    let (cy, half) = (rect.center().y, rect.height() * 0.46);
    let px = 1.0 / ppp;
    let mut mesh = Mesh::default();
    let step = frames / cache.cols.len().max(1) as f64;
    let mut si = 0usize;
    for (i, c) in cache.cols.iter().enumerate() {
        let Some((lo, hi, colour)) = *c else { continue };
        // Coloured by its section, as the scrolling waveform.
        let pos = i as f64 * step;
        while track.sections.get(si).is_some_and(|x| x.end <= pos) {
            si += 1;
        }
        let colour = match track.sections.get(si).filter(|x| x.start <= pos) {
            Some(x) => section_shade(section_colour(&x.label), colour, hi - lo, by_freq),
            None => colour,
        };
        let x0 = rect.min.x + i as f32 * px;
        let top = cy - hi.clamp(-1.0, 1.0) * half;
        let bot = (cy - lo.clamp(-1.0, 1.0) * half).max(top + px);
        let colour = if x0 < played { colour.gamma_multiply(0.4) } else { colour };
        mesh.add_colored_rect(Rect::from_min_max(pos2(x0, top), pos2(x0 + px, bot)), colour);
    }
    let p = painter.with_clip_rect(rect.intersect(painter.clip_rect()));
    p.add(egui::Shape::mesh(mesh));
    if let (Some(a), Some(b)) = (s.loop_in, s.loop_out) {
        let r = Rect::from_x_y_ranges(x_at(a)..=x_at(b).max(x_at(a) + 2.0), rect.y_range());
        p.rect_filled(r, 0.0, Color32::from_rgba_unmultiplied(255, 170, 40, if s.loop_on { 80 } else { 30 }));
    }
    let cue = x_at(s.cue);
    p.add(egui::Shape::convex_polygon(
        vec![pos2(cue - 4.0, rect.max.y), pos2(cue + 4.0, rect.max.y), pos2(cue, rect.max.y - 6.0)],
        t.accent,
        Stroke::NONE,
    ));
    for (slot, h) in s.hot.iter().enumerate() {
        if let Some(h) = h {
            let x = x_at(*h);
            let c = hot_cue_colour(slot);
            p.vline(x, rect.y_range(), Stroke::new(1.0, c));
            let tag = Rect::from_min_size(Pos2::new(x, rect.min.y), vec2(10.0, 10.0));
            p.rect_filled(tag, 1.0, c);
            p.text(tag.center(), Align2::CENTER_CENTER, hot_cue_letter(slot), crate::theme::bold(8.0), Color32::BLACK);
        }
    }
    p.vline(played, rect.y_range(), Stroke::new(1.5, Color32::WHITE));
}

/// What a click on the phrase chips asked for.
#[derive(Debug, Default)]
pub struct ChipClick {
    /// The start (source samples) of a chip clicked.
    pub clicked: Option<f64>,
    /// The start of a chip right-clicked (its section's menu opens).
    pub menu: Option<f64>,
    /// The strip's response (for its menu).
    pub response: Option<egui::Response>,
}

/// The track's phrases (of `bars` bars, counted from each section's start) as chips across
/// `rect`, the overview's width, in their section's colour: a section's first chip named, the
/// rest their length in bars; the one playing filled, those played dim. A chip's section shows
/// on hover. Nothing without sections or a grid.
pub fn phrase_chips(ui: &egui::Ui, rect: Rect, id: egui::Id, track: &DeckTrack, position: f64, bars: u32) -> ChipClick {
    let Some(g) = track.grid.as_ref() else { return ChipClick::default() };
    if track.sections.is_empty() {
        return ChipClick::default();
    }
    let t = Tokens::current();
    let frames = track.frames().max(1) as f64;
    let x_at = |pos: f64| rect.min.x + (pos / frames).clamp(0.0, 1.0) as f32 * rect.width();
    let resp = ui.interact(rect, id, egui::Sense::click());
    let pointer = resp.hover_pos();
    let p = ui.painter();
    let step = f64::from(bars.max(1)) * 4.0;
    let mut clicked = None;
    let mut menu = None;
    let mut hovered = None;
    for x in &track.sections {
        let (b0, b1) = (g.beat_at(x.start).round(), g.beat_at(x.end).round());
        let c = section_colour(&x.label);
        let mut b = b0;
        let mut first = true;
        let mut chips = 0;
        while b < b1 - 0.5 && chips < 4096 {
            let e = (b + step).min(b1);
            let (s0, s1) = (g.pos_at(b).max(x.start), g.pos_at(e).min(x.end));
            let r = Rect::from_x_y_ranges(x_at(s0) + 1.0..=(x_at(s1) - 1.0).max(x_at(s0) + 2.0), rect.y_range());
            let now = s0 <= position && position < s1;
            let played = s1 <= position;
            let fill = if now { c } else { c.gamma_multiply(if played { 0.12 } else { 0.22 }) };
            p.rect_filled(r, 3.0, fill);
            let text = if first { section_name(&x.label) } else { format!("{:.0}", ((e - b) / 4.0).round()) };
            let ink = if now { Color32::BLACK } else { c.gamma_multiply(if played { 0.5 } else { 1.0 }) };
            let galley = p.layout_no_wrap(text, if first { crate::theme::bold(10.5) } else { crate::theme::mono(10.0) }, ink);
            if galley.size().x + 6.0 <= r.width() {
                p.galley(pos2(r.min.x + 4.0, r.center().y - galley.size().y / 2.0), galley, ink);
            }
            if pointer.is_some_and(|h| r.contains(h)) {
                hovered = Some(section_name(&x.label));
                if resp.clicked() {
                    clicked = Some(s0);
                }
                if resp.secondary_clicked() {
                    menu = Some(s0);
                }
            }
            first = false;
            b = e;
            chips += 1;
        }
    }
    p.rect_stroke(rect, 3.0, Stroke::new(1.0, t.border.gamma_multiply(0.5)), egui::StrokeKind::Inside);
    let resp = match hovered {
        Some(h) => resp.on_hover_text(format!("{h}: click to go there (SHIFT: on the next phrase, Ctrl: pre-align). Right-click: edit the section")),
        None => resp,
    };
    ChipClick { clicked, menu, response: Some(resp) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use soundcraft_audio_io::AudioBuffer;

    /// A 120 bpm track (24 000 samples a beat) with sections: intro bars 1-16, drop from bar 17
    /// (beat 64) to bar 33, outro after.
    fn sectioned() -> DeckTrack {
        let n = 48_000 * 120;
        let spb = 24_000.0;
        let sec = |a: f64, b: f64, l: &str| soundcraft_mix::Section { start: a * spb, end: b * spb, label: l.into() };
        DeckTrack {
            source: std::sync::Arc::new(audio(1000)),
            grid: soundcraft_mix::BeatGrid::constant(0.0, spb, n as f64),
            bpm: Some(120.0),
            key: None,
            cues: [None; HOT_CUES],
            cue_loops: [None; HOT_CUES],
            title: String::new(),
            artist: String::new(),
            path: String::new(),
            grid_from: Some("given"),
            stems: None,
            sections: vec![sec(0.0, 64.0, "intro"), sec(64.0, 130.0, "drop"), sec(130.0, 240.0, "outro")],
        }
    }

    #[test]
    fn phrases_count_bars_from_each_sections_start() {
        let t = sectioned();
        assert_eq!(phrase_bar_at(&t, 0.0, 16), Some((1, 0.0)));
        assert_eq!(phrase_bar_at(&t, 61.0, 16), Some((16, 0.0)), "bar 16 of the intro's phrase");
        assert_eq!(phrase_bar_at(&t, 64.0, 16), Some((1, 64.0)), "the drop starts a phrase");
        assert_eq!(phrase_bar_at(&t, 64.0 + 4.0 * 9.0, 8), Some((2, 64.0 + 4.0 * 8.0)), "8-bar phrases");
        // The outro starts off the bar line (beat 130): its phrases count from there.
        assert_eq!(phrase_bar_at(&t, 134.0, 16).map(|x| x.0), Some(2));
        let p = phrase(&t, 24_000.0 * 66.0, 16).unwrap();
        assert_eq!((p.bar, p.bars, p.section.as_ref().map(|x| x.0.as_str()), p.to_next), (1, 16, Some("Drop"), Some(16)));
        assert_eq!(phrase(&t, 24_000.0 * 2.0, 16).unwrap().to_next, Some(16), "the intro: 16 bars to the drop");
    }

    fn audio(n: usize) -> SourceAudio {
        let c: Vec<f32> = (0..n).map(|i| (i as f32 * 0.01).sin() * 0.5).collect();
        SourceAudio::new(AudioBuffer { sample_rate: 48_000, channels: vec![c.clone(), c] })
    }

    #[test]
    fn scrolling_computes_only_the_columns_that_come_into_view() {
        let a = audio(48_000 * 20);
        let mut cache = ColumnCache::default();
        let fresh = compute(&a, 1000, 1500, 160.0, Color32::RED, false);
        assert_eq!(cache.columns(&a, 1, 160.0, 1000, 1500, Color32::RED, false).iter().copied().collect::<Vec<_>>(), fresh);
        assert_eq!(cache.computed, 1500);
        // Four columns later: four computed, the rest kept, the same as computed afresh.
        let moved: Vec<Column> = cache.columns(&a, 1, 160.0, 1004, 1500, Color32::RED, false).iter().copied().collect();
        assert_eq!(cache.computed, 1504);
        assert_eq!(moved, compute(&a, 1004, 1500, 160.0, Color32::RED, false));
        // Back again, and a new zoom starts over.
        let back: Vec<Column> = cache.columns(&a, 1, 160.0, 990, 1500, Color32::RED, false).iter().copied().collect();
        assert_eq!(back, compute(&a, 990, 1500, 160.0, Color32::RED, false));
        cache.columns(&a, 1, 320.0, 990, 1500, Color32::RED, false);
        assert_eq!(cache.computed, 1504 + 14 + 1500);
    }

    #[test]
    fn the_waveform_scale_holds_through_a_nudge_and_follows_a_lasting_rate() {
        let mut h = RateHold::default();
        let mut s = DeckState { load: 1, playing: true, rate: 1.02, pitch: 0.02, ..Default::default() };
        assert_eq!(h.update(&s, 0.0), 1.02);
        // A jog nudge bends the rate for a moment: held.
        s.rate = 1.12;
        assert_eq!(h.update(&s, 0.05), 1.02);
        s.rate = 1.02;
        assert_eq!(h.update(&s, 0.1), 1.02);
        // Sync off leaves a rate the fader is not at: followed once it lasts.
        s.rate = 1.035;
        assert_eq!(h.update(&s, 1.0), 1.02);
        assert_eq!(h.update(&s, 1.0 + RateHold::SETTLE), 1.035);
        // Synced, the scale is the master's over the grids' tempos, whatever the correction does.
        let master = DeckState { load: 1, playing: true, master: true, ..Default::default() };
        let follower = DeckState { load: 2, playing: true, synced: true, rate: 1.0461, ..Default::default() };
        let r = steady_tempo(&follower, 1.0461, Some(132.0), &master, 1.01, Some(138.0));
        assert!((r - 1.01 * 138.0 / 132.0).abs() < 1e-3, "{r}");
        assert_eq!(steady_tempo(&master, 1.01, Some(138.0), &follower, 1.0461, Some(132.0)), 1.01);
    }

    #[test]
    fn columns_outside_the_audio_are_empty() {
        let a = audio(4800);
        let c = compute(&a, -10, 20, 100.0, Color32::RED, false);
        assert!(c.first().is_some_and(Option::is_none));
        assert!(c.get(15).is_some_and(Option::is_some));
    }
}
