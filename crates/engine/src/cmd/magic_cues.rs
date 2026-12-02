//! Magic cues (`deck.magic_cues`): hot cues placed by rules on a track's sections, as a preset
//! picks them, onto the pads not holding a cue of the user's own (never replaced unless asked).
//!
//! - **electronic**: the building blocks in order: the intro, the first buildup and drop, the
//!   first breakdown, the second buildup and drop, a groove after it, the outro.
//! - **mix_points**: where to mix: Mix In (the first section), 16 bars before the first drop,
//!   the first drop, 16 bars before the outro (Mix Out), the outro.
//! - **trance**: a trance DJ's eight: bar 1, the breakdown, 32 bars before the drop, bar 33
//!   of the drop, bar 33 of the intro, 16 bars before the drop, the drop's first beat, and an
//!   8-bar loop on the breakdown (a vocal or hook to tease). The drop is the main one: the
//!   first after the first breakdown.
//! - **sections**: every section in order (the first eight).
//!
//! Each cue sits on a bar (an offset in bars from a section's start). A rule whose section the
//! track lacks is skipped and the rest move up.

use super::decks::{loaded, need_audio, place_cues};
use super::*;
use crate::cmd;
use serde_json::json;
use soundcraft_mix::{DeckTrack, HOT_CUES};

/// The presets, by id, with their names.
pub const PRESETS: &[(&str, &str)] =
    &[("electronic", "Electronic"), ("trance", "Trance"), ("mix_points", "Mix Points"), ("sections", "Every Section")];

pub fn specs() -> Vec<CommandSpec> {
    vec![cmd!(
        noundo "deck.magic_cues",
        "Magic Cues",
        [],
        None,
        "{deck: a|b, preset?: electronic|trance|mix_points|sections (default electronic), replace?: bool (default false)} — hot cues placed by the preset's rules on the track's sections (electronic: intro, buildup, drop, breakdown, buildup 2, drop 2, groove, outro; trance: bar 1, breakdown, drop −32, drop bar 33, intro bar 33, drop −16, drop, an 8-bar loop on the breakdown; mix_points: Mix In, 16 bars before the drop, the drop, Mix Out 16 bars before the outro, the outro; sections: every section), onto the pads not holding a cue of the user's own (all with `replace`); pads left over are cleared. A rule whose section the track lacks is skipped. Returns {deck, preset, set: [{slot, section (its name), seconds}], kept: [slots]}",
        always,
        magic
    )]
}

/// The `n`th (0-based) section labelled like `label` starting at or after `after` (samples).
fn nth(t: &DeckTrack, label: &str, n: usize, after: f64) -> Option<f64> {
    t.sections.iter().filter(|x| x.label.eq_ignore_ascii_case(label) && x.start >= after - 1.0).nth(n).map(|x| x.start)
}

/// `at` moved `bars` bars on the grid (whole beats).
fn bars_from(t: &DeckTrack, at: f64, bars: f64) -> f64 {
    t.grid.as_ref().map_or(at, |g| g.pos_at(g.beat_at(at).round() + bars * 4.0)).max(0.0)
}

/// The cues preset `preset` places on track `t`: (source samples, name, a saved loop in
/// beats), in pad order.
pub(crate) fn places(t: &DeckTrack, preset: &str) -> Vec<(f64, String, Option<f64>)> {
    let snap = |at: f64| t.grid.as_ref().map_or(at, |g| g.pos_at(g.beat_at(at).round())).max(0.0);
    // Where the track ends: its audio, or its last section's end.
    let frames = t.sections.last().map_or(0.0, |x| x.end).max(t.frames() as f64);
    let mut out: Vec<(f64, String, Option<f64>)> = Vec::new();
    let mut push_loop = |at: Option<f64>, name: &str, lp: Option<f64>| {
        if let Some(a) = at.map(snap).filter(|a| *a < frames)
            && !out.iter().any(|(x, _, _)| (x - a).abs() < 1.0)
        {
            out.push((a, name.to_string(), lp));
        }
    };
    if preset == "trance" {
        let start = t.grid.as_ref().map(|g| g.first()).filter(|f| *f >= 0.0).or_else(|| t.sections.first().map(|x| x.start));
        let breakdown = nth(t, "breakdown", 0, 0.0);
        // The main drop: the first after the first breakdown, else the first.
        let drop = breakdown.and_then(|b| nth(t, "drop", 0, b)).or_else(|| nth(t, "drop", 0, 0.0));
        push_loop(start, "Bar 1", None);
        push_loop(breakdown, "Breakdown", None);
        push_loop(drop.map(|d| bars_from(t, d, -32.0)), "Drop −32", None);
        push_loop(drop.map(|d| bars_from(t, d, 32.0)), "Drop Bar 33", None);
        push_loop(start.map(|s| bars_from(t, s, 32.0)), "Intro Bar 33", None);
        push_loop(drop.map(|d| bars_from(t, d, -16.0)), "Drop −16", None);
        push_loop(drop, "Drop", None);
        push_loop(breakdown, "Hook Loop", Some(32.0));
        // (The hook loop shares the breakdown's place: kept apart, it gets its own pad.)
        if let (Some(b), false) = (breakdown.map(snap), out.iter().any(|(_, n, _)| n == "Hook Loop"))
            && out.len() < HOT_CUES
        {
            out.push((b, "Hook Loop".into(), Some(32.0)));
        }
        out.truncate(HOT_CUES);
        return out;
    }
    let mut push = |at: Option<f64>, name: &str| push_loop(at, name, None);
    match preset {
        "mix_points" => {
            let first = t.sections.first().map(|x| x.start);
            let drop = nth(t, "drop", 0, 0.0);
            let outro = nth(t, "outro", 0, 0.0).or_else(|| t.sections.last().map(|x| x.start));
            push(first, "Mix In");
            push(drop.map(|d| bars_from(t, d, -16.0)).filter(|x| first.is_none_or(|f| *x > f + 1.0)), "Drop −16");
            push(drop, "Drop");
            push(outro.map(|o| bars_from(t, o, -16.0)), "Mix Out");
            push(outro, "Outro");
        }
        "sections" => {
            for x in t.sections.iter().take(HOT_CUES) {
                push(Some(x.start), &x.label);
            }
        }
        _ => {
            let drop1 = nth(t, "drop", 0, 0.0);
            let drop2 = nth(t, "drop", 1, 0.0);
            let after = drop2.or(drop1).unwrap_or(0.0);
            push(nth(t, "intro", 0, 0.0), "Intro");
            push(drop1.and_then(|d| t.sections.iter().rev().find(|x| x.end <= d + 1.0 && x.label == "buildup").map(|x| x.start)), "Buildup");
            push(drop1, "Drop");
            push(nth(t, "breakdown", 0, 0.0), "Breakdown");
            push(drop2.and_then(|d| t.sections.iter().rev().find(|x| x.end <= d + 1.0 && x.label == "buildup").map(|x| x.start)), "Buildup 2");
            push(drop2, "Drop 2");
            push(nth(t, "groove", 0, after), "Groove");
            push(nth(t, "outro", 0, 0.0), "Outro");
        }
    }
    out.truncate(HOT_CUES);
    out
}

/// Every place a preset or the section cues would put a cue (so such a pad isn't the user's).
pub(crate) fn all_places(t: &DeckTrack) -> Vec<f64> {
    let snap = |at: f64| t.grid.as_ref().map_or(at, |g| g.pos_at(g.beat_at(at).round())).max(0.0);
    let mut v: Vec<f64> = t.sections.iter().map(|x| snap(x.start)).collect();
    for (p, _) in PRESETS {
        v.extend(places(t, p).into_iter().map(|x| x.0));
    }
    v
}

fn magic(e: &mut Engine, p: &Value) -> Result<Value> {
    const CMD: &str = "deck.magic_cues";
    need_audio(e, CMD)?;
    let deck = loaded(e, CMD, p)?;
    let preset = str_param(p, "preset").unwrap_or("electronic");
    if !PRESETS.iter().any(|(id, _)| *id == preset) {
        return Err(bad(CMD, "`preset` must be electronic, trance, mix_points or sections"));
    }
    let replace = super::decks::bool_param(CMD, p, "replace", Some(false))?;
    let Some(track) = e.deck_tracks.get(deck.index()).cloned().flatten() else { return Err(bad(CMD, "the deck is empty")) };
    if track.sections.is_empty() || track.grid.is_none() {
        e.messages.push("This track has no sections: magic cues need its beat grid analysed".into());
        return Ok(json!({"deck": deck.id(), "preset": preset, "set": [], "kept": []}));
    }
    let cues = places(&track, preset);
    let (set, kept) = place_cues(e, deck, &track, &cues, replace);
    Ok(json!({"deck": deck.id(), "preset": preset, "set": set, "kept": kept}))
}

#[cfg(test)]
mod tests {
    use super::*;
    use soundcraft_mix::{BeatGrid, Section};
    use std::sync::Arc;

    const BEAT: f64 = 24_000.0;

    fn track(secs: &[(&str, f64)], end: f64) -> DeckTrack {
        let sections = secs
            .iter()
            .enumerate()
            .map(|(i, (l, b))| Section { start: b * BEAT, end: secs.get(i + 1).map_or(end * BEAT, |n| n.1 * BEAT), label: (*l).into() })
            .collect();
        DeckTrack {
            source: Arc::new(soundcraft_model::SourceAudio::new(soundcraft_audio_io::AudioBuffer {
                sample_rate: 48_000,
                channels: vec![vec![0.0; 16]],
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
            stems: None,
            sections,
        }
    }

    fn named(v: &[(f64, String, Option<f64>)]) -> Vec<(String, f64)> {
        v.iter().map(|(a, n, _)| (n.clone(), a / BEAT)).collect()
    }

    #[test]
    fn the_trance_preset_is_a_trance_djs_eight_with_a_hook_loop() {
        // Intro 48 bars (0–192 beats), breakdown to 320, buildup to 448, the drop to 704, outro.
        let t = track(&[("intro", 0.0), ("breakdown", 192.0), ("buildup", 320.0), ("drop", 448.0), ("outro", 704.0)], 832.0);
        let p = places(&t, "trance");
        let want: Vec<(String, f64)> = [
            ("Bar 1", 0.0),
            ("Breakdown", 192.0),
            ("Drop −32", 320.0),
            ("Drop Bar 33", 576.0),
            ("Intro Bar 33", 128.0),
            ("Drop −16", 384.0),
            ("Drop", 448.0),
            ("Hook Loop", 192.0),
        ]
        .iter()
        .map(|(n, b)| (n.to_string(), *b))
        .collect();
        assert_eq!(named(&p), want);
        assert_eq!(p.last().map(|x| x.2), Some(Some(32.0)), "an 8-bar loop");
    }

    #[test]
    fn the_electronic_preset_finds_the_building_blocks_and_skips_what_is_missing() {
        let t = track(
            &[
                ("intro", 0.0),
                ("buildup", 64.0),
                ("drop", 96.0),
                ("breakdown", 224.0),
                ("buildup", 288.0),
                ("drop", 320.0),
                ("groove", 448.0),
                ("outro", 512.0),
            ],
            640.0,
        );
        let got = named(&places(&t, "electronic"));
        let want: Vec<(String, f64)> = [
            ("Intro", 0.0),
            ("Buildup", 64.0),
            ("Drop", 96.0),
            ("Breakdown", 224.0),
            ("Buildup 2", 288.0),
            ("Drop 2", 320.0),
            ("Groove", 448.0),
            ("Outro", 512.0),
        ]
        .iter()
        .map(|(n, b)| (n.to_string(), *b))
        .collect();
        assert_eq!(got, want);
        // No buildups or second drop: the rest move up.
        let t = track(&[("intro", 0.0), ("drop", 64.0), ("groove", 192.0), ("outro", 256.0)], 320.0);
        assert_eq!(named(&places(&t, "electronic")).iter().map(|x| x.0.as_str()).collect::<Vec<_>>(), ["Intro", "Drop", "Groove", "Outro"]);
    }

    #[test]
    fn mix_points_sit_16_bars_before_the_drop_and_the_outro() {
        let t = track(&[("intro", 0.0), ("buildup", 64.0), ("drop", 128.0), ("outro", 512.0)], 640.0);
        assert_eq!(
            named(&places(&t, "mix_points")),
            [
                ("Mix In".to_string(), 0.0),
                ("Drop −16".to_string(), 64.0),
                ("Drop".to_string(), 128.0),
                ("Mix Out".to_string(), 448.0),
                ("Outro".to_string(), 512.0)
            ]
        );
        assert!(all_places(&t).contains(&(448.0 * BEAT)), "a mix out pad isn't the user's");
    }
}
