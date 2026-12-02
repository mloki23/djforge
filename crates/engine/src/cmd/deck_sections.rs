//! Editing a deck's track sections (`deck.sections`): the analysis is a guess, so the DJ puts it
//! right. A section is renamed, split at a bar, made longer or shorter (its neighbour gives or
//! takes the bars), deleted (its neighbour takes it over), or all are reset to the analysis's.
//! Edits are kept for the track in the hot cue store ([`super::hotcues::save_sections`]) and
//! come back when it loads again; they replace the analysis's sections until reset.

use super::decks::{loaded, num};
use super::*;
use crate::cmd;
use serde_json::json;
use soundcraft_mix::{DeckTrack, Section};
use std::sync::Arc;

/// The section names offered (electronic music's building blocks).
pub const LABELS: &[&str] = &["intro", "buildup", "drop", "groove", "breakdown", "outro"];

pub fn specs() -> Vec<CommandSpec> {
    vec![cmd!(
        noundo "deck.sections",
        "Edit Sections",
        [],
        None,
        "{deck: a|b, action: list|rename|split|extend|shorten|delete|reset, at?: seconds (the section holding it, or where to split; default the playhead), label?: intro|buildup|drop|groove|breakdown|outro (rename), bars?: 1..64 (extend, shorten: default 8)} — edits the track's sections (split: at the bar `at` falls in, both halves keep the name; extend/shorten: its end moves, the next section giving or taking the bars; delete: the section before takes it over, or the next for the first). Kept for the track and back when it loads again, until reset (the analysis's sections). Returns {deck, sections: [{start, end, label}] (seconds), edited}",
        always,
        sections
    )]
}

fn listed(t: &DeckTrack, rate: f64) -> Value {
    json!(t.sections.iter().map(|x| json!({"start": x.start / rate, "end": x.end / rate, "label": x.label})).collect::<Vec<_>>())
}

/// `sections` edited by `action` at source sample `at` (bars `bars` long on grid beats `beat`),
/// or why not.
fn edit(
    sections: &[Section],
    action: &str,
    at: f64,
    label: Option<&str>,
    bars: f64,
    grid: &soundcraft_mix::BeatGrid,
) -> std::result::Result<Vec<Section>, String> {
    let mut s = sections.to_vec();
    let i = s.iter().rposition(|x| x.start <= at + 1.0).ok_or("no section there")?;
    let snap = |p: f64| grid.pos_at((grid.beat_at(p) / 4.0).round() * 4.0);
    let span = |p: f64, by: f64| grid.pos_at(grid.beat_at(p) + by * 4.0);
    match action {
        "rename" => {
            let l = label.ok_or("rename needs `label`")?;
            if let Some(x) = s.get_mut(i) {
                x.label = l.to_string();
            }
        }
        "split" => {
            let x = s.get(i).cloned().ok_or("no section there")?;
            let b = snap(at);
            if b <= x.start + 1.0 || b >= x.end - 1.0 {
                return Err("split at a bar inside the section, not on its edge".into());
            }
            if let Some(first) = s.get_mut(i) {
                first.end = b;
            }
            s.insert(i + 1, Section { start: b, end: x.end, label: x.label });
        }
        "extend" | "shorten" => {
            let x = s.get(i).cloned().ok_or("no section there")?;
            let Some(next) = s.get(i + 1).cloned() else { return Err("the last section ends with the track".into()) };
            let end = span(x.end, if action == "extend" { bars } else { -bars });
            if end <= x.start + 1.0 {
                return Err("that would leave the section empty: delete it instead".into());
            }
            if end >= next.end - 1.0 {
                // The next section is swallowed whole.
                s.remove(i + 1);
                if let Some(x) = s.get_mut(i) {
                    x.end = next.end;
                }
            } else {
                if let Some(x) = s.get_mut(i) {
                    x.end = end;
                }
                if let Some(n) = s.get_mut(i + 1) {
                    n.start = end;
                }
            }
        }
        "delete" => {
            if s.len() < 2 {
                return Err("the track's only section can't go".into());
            }
            let gone = s.remove(i);
            if i > 0 {
                if let Some(p) = s.get_mut(i - 1) {
                    p.end = gone.end;
                }
            } else if let Some(n) = s.get_mut(0) {
                n.start = gone.start;
            }
        }
        _ => return Err("`action` must be list, rename, split, extend, shorten, delete or reset".into()),
    }
    // Renamed or deleted next to one of the same name, they are one (a split keeps its halves).
    if action == "split" {
        return Ok(s);
    }
    let mut merged: Vec<Section> = Vec::with_capacity(s.len());
    for x in s {
        match merged.last_mut() {
            Some(p) if p.label == x.label && (p.end - x.start).abs() < 1.0 => p.end = x.end,
            _ => merged.push(x),
        }
    }
    Ok(merged)
}

fn sections(e: &mut Engine, p: &Value) -> Result<Value> {
    const CMD: &str = "deck.sections";
    let deck = loaded(e, CMD, p)?;
    let rate = e.session().sample_rate.as_f64().max(1.0);
    let action = str_param(p, "action").unwrap_or("list");
    let Some(track) = e.deck_tracks.get(deck.index()).cloned().flatten() else { return Err(bad(CMD, "the deck is empty")) };
    if action == "list" {
        return Ok(json!({"deck": deck.id(), "sections": listed(&track, rate)}));
    }
    let id = e.deck_files.get(deck.index()).cloned().flatten();
    if action == "reset" {
        if let (Some(store), Some((id, _))) = (e.hotcues.clone(), id.as_ref()) {
            super::hotcues::save_sections(&store, id, None)?;
        }
        e.messages.push(format!("Deck {}: the analysis's sections come back when the track loads again", deck.id().to_uppercase()));
        return Ok(json!({"deck": deck.id(), "sections": listed(&track, rate), "edited": false, "reload": true}));
    }
    let Some(grid) = track.grid.as_ref() else { return Err(bad(CMD, "the track has no beat grid: sections need one")) };
    let at = match num(CMD, p, "at", 0.0..=86_400.0)? {
        Some(s) => s * rate,
        None => e.deck_status.decks.get(deck.index()).map_or(0.0, |s| s.position),
    };
    let label = match str_param(p, "label") {
        None => None,
        Some(l) => Some(
            LABELS
                .iter()
                .copied()
                .find(|x| x.eq_ignore_ascii_case(l))
                .ok_or_else(|| bad(CMD, format!("`label` must be one of {}", LABELS.join(", "))))?,
        ),
    };
    let bars = num(CMD, p, "bars", 1.0..=64.0)?.unwrap_or(8.0).round();
    let new = edit(&track.sections, action, at, label, bars, grid).map_err(|why| bad(CMD, why))?;
    let mut t = (*track).clone();
    t.sections = new;
    let t = Arc::new(t);
    if let Some(slot) = e.deck_tracks.get_mut(deck.index()) {
        *slot = Some(Arc::clone(&t));
    }
    // Kept for the track (when the app keeps a store; a file nothing knows still edits here).
    if let (Some(store), Some((id, _))) = (e.hotcues.clone(), id.as_ref()) {
        let kept: Vec<(f64, f64, String)> = t.sections.iter().map(|x| (x.start / rate, x.end / rate, x.label.clone())).collect();
        super::hotcues::save_sections(&store, id, Some(&kept))?;
    }
    Ok(json!({"deck": deck.id(), "sections": listed(&t, rate), "edited": true}))
}

#[cfg(test)]
mod tests {
    use super::*;

    const BEAT: f64 = 24_000.0;

    fn sec(a: f64, b: f64, l: &str) -> Section {
        Section { start: a * BEAT, end: b * BEAT, label: l.into() }
    }

    fn grid() -> soundcraft_mix::BeatGrid {
        soundcraft_mix::BeatGrid::constant(0.0, BEAT, 400.0 * BEAT).unwrap()
    }

    fn names(s: &[Section]) -> Vec<(String, f64, f64)> {
        s.iter().map(|x| (x.label.clone(), x.start / BEAT, x.end / BEAT)).collect()
    }

    #[test]
    fn sections_split_on_a_bar_move_their_ends_and_merge_with_their_like() {
        let g = grid();
        let s = vec![sec(0.0, 64.0, "intro"), sec(64.0, 128.0, "drop"), sec(128.0, 192.0, "outro")];
        // Split the drop at beat 97 (bar 25, beat 96).
        let a = edit(&s, "split", 97.0 * BEAT, None, 8.0, &g).unwrap();
        assert_eq!(names(&a)[1..3], [("drop".into(), 64.0, 96.0), ("drop".into(), 96.0, 128.0)]);
        // Renaming the second half: a groove after the drop.
        let b = edit(&a, "rename", 100.0 * BEAT, Some("groove"), 8.0, &g).unwrap();
        assert_eq!(names(&b)[2], ("groove".into(), 96.0, 128.0));
        // The intro 8 bars shorter: the drop starts earlier.
        let c = edit(&s, "shorten", 10.0 * BEAT, None, 8.0, &g).unwrap();
        assert_eq!(names(&c)[..2], [("intro".into(), 0.0, 32.0), ("drop".into(), 32.0, 128.0)]);
        // Extended over the whole drop: the drop goes.
        let d = edit(&s, "extend", 10.0 * BEAT, None, 32.0, &g).unwrap();
        assert_eq!(names(&d), [("intro".into(), 0.0, 128.0), ("outro".into(), 128.0, 192.0)]);
        // Deleting the drop: the intro takes it over; deleting the first, the next does.
        assert_eq!(names(&edit(&s, "delete", 70.0 * BEAT, None, 8.0, &g).unwrap())[0], ("intro".into(), 0.0, 128.0));
        assert_eq!(names(&edit(&s, "delete", 1.0 * BEAT, None, 8.0, &g).unwrap())[0], ("drop".into(), 0.0, 128.0));
        // A rename to the neighbour's name merges them.
        assert_eq!(edit(&s, "rename", 70.0 * BEAT, Some("intro"), 8.0, &g).unwrap().len(), 2);
        assert!(edit(&s, "extend", 130.0 * BEAT, None, 8.0, &g).is_err(), "the last ends with the track");
        assert!(edit(&s, "split", 64.0 * BEAT, None, 8.0, &g).is_err(), "not on an edge");
    }
}
