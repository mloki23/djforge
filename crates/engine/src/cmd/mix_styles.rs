//! Mix styles (`deck.mix_style`): a phrase-mixing move set up on the incoming deck. The DJ
//! picks the style; djforge puts the incoming track where the style starts it (its drop, bar
//! 33 of its intro, its breakdown…), and arms its start for the exact sample the playing track
//! reaches the style's point (its drop, bar 33 or 49 of its drop, 32 bars before its breakdown,
//! its outro). A Drop Swap also arms the playing track to stop there. The faders, EQ and FX stay
//! the DJ's. A point the playing track has passed is taken at its next drop (or breakdown), else
//! on its next phrase.

use super::decks::{loaded, need_audio, send};
use super::*;
use crate::cmd;
use serde_json::json;
use soundcraft_mix::{DeckCmd, DeckId, DeckTrack, PreTrigger};

/// The styles: id, name, what the incoming plays from, and when.
pub const STYLES: &[(&str, &str, &str)] = &[
    ("drop_swap", "Drop Swap", "the incoming's drop on the playing track's drop; the playing track stops there"),
    ("tunnel", "Tunnel (Skip the Intro)", "the incoming from bar 33 of its intro, 32 bars before the playing track's breakdown"),
    ("seamless", "64-Bar Seamless Blend", "the incoming from bar 1 on the playing track's drop"),
    ("hook_tease", "Hook Tease", "an 8-bar loop of the incoming's breakdown on bar 33 of the playing track's drop"),
    ("tech_vocal", "Tech Drop → Vocal Breakdown", "the incoming's breakdown on bar 33 of the playing track's drop"),
    ("festival_cut", "16-Bar Festival Cut", "the incoming from 16 bars before its drop, on bar 49 of the playing track's drop"),
    ("beatless", "Beatless Bridge", "the incoming's breakdown on the playing track's outro (else its breakdown)"),
];

pub fn specs() -> Vec<CommandSpec> {
    vec![cmd!(
        noundo "deck.mix_style",
        "Mix Style",
        [],
        None,
        "{deck: a|b (the incoming, stopped), style: drop_swap|tunnel|seamless|hook_tease|tech_vocal|festival_cut|beatless} — sets up a phrase mix with the other, playing deck: the incoming deck is put where the style starts it and armed to start on the exact sample the playing track reaches the style's point (drop_swap: the incoming's drop on the playing's drop, which stops there; tunnel: bar 33 of the incoming's intro, 32 bars before the playing's breakdown; seamless: bar 1 on the playing's drop; hook_tease: an 8-bar loop of the incoming's breakdown on bar 33 of the playing's drop; tech_vocal: the incoming's breakdown on bar 33 of the playing's drop; festival_cut: 16 bars before the incoming's drop on bar 49 of the playing's drop; beatless: the incoming's breakdown on the playing's outro, else its breakdown). A point passed is taken at the next drop or breakdown, else the next phrase. SHIFT+Play (deck.pretrigger cancel) calls it off. Both tracks need sections. Returns {deck, style, from (seconds, the incoming), at (seconds, the playing track), point, bars_to_go}",
        always,
        mix_style
    )]
}

/// Sections labelled `label` (start, end), in order.
fn all(t: &DeckTrack, label: &str) -> Vec<(f64, f64)> {
    t.sections.iter().filter(|x| x.label.eq_ignore_ascii_case(label)).map(|x| (x.start, x.end)).collect()
}

/// The main drop's start: the first after the first breakdown, else the first.
fn main_drop(t: &DeckTrack) -> Option<f64> {
    let drops = all(t, "drop");
    let bd = all(t, "breakdown").first().map(|x| x.0);
    bd.and_then(|b| drops.iter().map(|x| x.0).find(|d| *d > b)).or_else(|| drops.first().map(|x| x.0))
}

/// `at` moved `bars` bars on the grid (whole beats), within the track.
fn bars_from(t: &DeckTrack, at: f64, bars: f64) -> f64 {
    let end = t.frames() as f64;
    t.grid.as_ref().map_or(at, |g| g.pos_at(g.beat_at(at).round() + bars * 4.0)).clamp(0.0, end)
}

fn snap(t: &DeckTrack, at: f64) -> f64 {
    t.grid.as_ref().map_or(at, |g| g.pos_at(g.beat_at(at).round())).max(0.0)
}

/// The playing track's point for a style, ahead of `pos`: `offset` bars from the start of the
/// first section labelled `label` ahead (the main drop first, when it is a drop), with the
/// point's name.
fn ahead(t: &DeckTrack, pos: f64, label: &str, offset: f64) -> Option<f64> {
    let ahead_of = |at: f64| (at > pos + 1.0).then_some(at);
    let mut starts: Vec<f64> = all(t, label).into_iter().map(|x| x.0).collect();
    if label == "drop"
        && let Some(m) = main_drop(t)
    {
        starts.retain(|s| *s != m);
        starts.insert(0, m);
    }
    starts.into_iter().map(|s| bars_from(t, s, offset)).find_map(ahead_of)
}

fn mix_style(e: &mut Engine, p: &Value) -> Result<Value> {
    const CMD: &str = "deck.mix_style";
    need_audio(e, CMD)?;
    let deck = loaded(e, CMD, p)?;
    let style = str_param(p, "style")
        .filter(|s| STYLES.iter().any(|x| x.0 == *s))
        .ok_or_else(|| bad(CMD, format!("`style` must be one of {}", STYLES.iter().map(|x| x.0).collect::<Vec<_>>().join(", "))))?;
    let other = if deck == DeckId::A { DeckId::B } else { DeckId::A };
    let st = e.deck_status;
    let (me, them) = (st.decks.get(deck.index()).copied().unwrap_or_default(), st.decks.get(other.index()).copied().unwrap_or_default());
    // Not ready for it: said, and nothing changes.
    let not_now = |e: &mut Engine, why: String| -> Result<Value> {
        e.messages.push(why.clone());
        Ok(json!({"deck": deck.id(), "style": style, "armed": false, "why": why}))
    };
    if me.playing {
        return not_now(e, format!("Deck {} is playing: a mix style sets up the incoming (stopped) deck", deck.id().to_uppercase()));
    }
    if !them.playing {
        return not_now(e, format!("Deck {} isn't playing: a mix style starts the incoming on the playing track", other.id().to_uppercase()));
    }
    let (Some(inc), Some(out)) = (e.deck_tracks.get(deck.index()).cloned().flatten(), e.deck_tracks.get(other.index()).cloned().flatten()) else {
        return not_now(e, "Both decks need a track for a mix style".into());
    };
    if inc.sections.is_empty() || out.sections.is_empty() || inc.grid.is_none() || out.grid.is_none() {
        return not_now(e, "Both tracks need sections and a beat grid for a mix style".into());
    }
    let bars = super::deck_phrase::DEFAULT_PHRASE_BARS;
    let next_phrase = || out.next_phrase(them.position, bars);
    let start = inc.grid.as_ref().map(|g| g.first()).filter(|f| *f >= 0.0).unwrap_or(0.0);
    let inc_breakdown = all(&inc, "breakdown").first().map(|x| x.0);
    let inc_drop = main_drop(&inc);
    // (Where the incoming plays from, the playing track's point and its name.)
    let (from, at, point) = match style {
        "drop_swap" => (inc_drop, ahead(&out, them.position, "drop", 0.0), "its drop"),
        "tunnel" => (Some(bars_from(&inc, start, 32.0)), ahead(&out, them.position, "breakdown", -32.0), "32 bars before its breakdown"),
        "seamless" => (Some(start), ahead(&out, them.position, "drop", 0.0), "its drop"),
        "hook_tease" | "tech_vocal" => (inc_breakdown, ahead(&out, them.position, "drop", 32.0), "bar 33 of its drop"),
        "festival_cut" => (inc_drop.map(|d| bars_from(&inc, d, -16.0)), ahead(&out, them.position, "drop", 48.0), "bar 49 of its drop"),
        _ => (inc_breakdown, ahead(&out, them.position, "outro", 0.0).or_else(|| ahead(&out, them.position, "breakdown", 0.0)), "its outro"),
    };
    let from = from.ok_or_else(|| bad(CMD, "the incoming track has no section this style starts from"))?;
    let (at, point) = match at {
        Some(a) => (a, point),
        None => (next_phrase().ok_or_else(|| bad(CMD, "no phrase ahead on the playing track"))?, "its next phrase"),
    };
    let from = snap(&inc, from);
    let rate = e.session().sample_rate.as_f64().max(1.0);
    send(e, DeckCmd::Seek { deck, at: from });
    if style == "hook_tease"
        && let Some(g) = inc.grid.as_ref()
    {
        send(e, DeckCmd::LoopAt { deck, a: from, b: g.pos_at(g.beat_at(from).round() + 32.0) });
    }
    send(e, DeckCmd::PreTrigger { deck, what: Some(PreTrigger::Play { other, at }) });
    if style == "drop_swap" {
        send(e, DeckCmd::PreTrigger { deck: other, what: Some(PreTrigger::Stop { at }) });
    }
    let bars_to_go = out.grid.as_ref().map_or(0.0, |g| (g.beat_at(at) - g.beat_at(them.position)) / 4.0);
    Ok(
        json!({"deck": deck.id(), "style": style, "from": from / rate, "at": at / rate, "point": point, "bars_to_go": (bars_to_go * 10.0).round() / 10.0}),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use soundcraft_mix::{BeatGrid, HOT_CUES, Section};
    use std::sync::Arc;

    const BEAT: f64 = 24_000.0;

    fn track(secs: &[(&str, f64)], end: f64) -> DeckTrack {
        let sections = secs
            .iter()
            .enumerate()
            .map(|(i, (l, b))| Section { start: b * BEAT, end: secs.get(i + 1).map_or(end * BEAT, |n| n.1 * BEAT), label: (*l).into() })
            .collect();
        DeckTrack {
            stems: None,
            source: Arc::new(soundcraft_model::SourceAudio::new(soundcraft_audio_io::AudioBuffer {
                sample_rate: 48_000,
                channels: vec![vec![0.0; (end * BEAT) as usize]],
            })),
            grid: BeatGrid::constant(0.0, BEAT, end * BEAT),
            bpm: Some(120.0),
            key: None,
            cues: [None; HOT_CUES],
            cue_loops: [None; HOT_CUES],
            title: String::new(),
            artist: String::new(),
            path: String::new(),
            grid_from: Some("given"),
            sections,
        }
    }

    #[test]
    fn a_styles_point_is_the_main_drop_ahead_or_the_next_one() {
        // Drops at 64 and (the main one, after the breakdown) 384 beats.
        let t = track(&[("intro", 0.0), ("drop", 64.0), ("breakdown", 192.0), ("drop", 384.0), ("outro", 640.0)], 768.0);
        assert_eq!(main_drop(&t), Some(384.0 * BEAT));
        assert_eq!(ahead(&t, 0.0, "drop", 0.0), Some(384.0 * BEAT), "the main drop first");
        assert_eq!(ahead(&t, 0.0, "drop", 32.0), Some(512.0 * BEAT), "bar 33 of it");
        // Past the main drop's bar 33: the next drop ahead (none here at +32 past 400).
        assert_eq!(ahead(&t, 520.0 * BEAT, "drop", 32.0), None);
        assert_eq!(ahead(&t, 0.0, "breakdown", -32.0), Some(64.0 * BEAT));
    }
}
