//! Moving round a track's sections on the decks: `deck.section_jump` (to a section, the next or
//! the previous), `deck.phrase_nudge` (a bar back or on), and the section sequencer
//! (`deck.sequence`): an order of sections the deck plays, each jump made on the exact sample
//! the section playing ends (pre-triggered by the audio engine), once through or round again.
//!
//! The sequencer follows the decks' state as it arrives ([`poll`]): while it plays, whenever the
//! deck is in the step's section with nothing armed, it arms the jump to the next step's start
//! at that section's end; when the armed jump has gone, the step moves on. A pause or a step the
//! track lacks stops it.

use super::decks::{loaded, need_audio, num, send};
use super::*;
use crate::cmd;
use serde_json::json;
use soundcraft_mix::{DeckCmd, DeckId, DeckTrack, PreTrigger};
use std::sync::Arc;

/// Steps a sequence holds at most.
pub const MAX_STEPS: usize = 64;

/// A deck's section sequence.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Sequence {
    /// Section indices (0-based), in play order.
    pub steps: Vec<usize>,
    pub playing: bool,
    pub repeat: bool,
    /// The step playing.
    pub step: usize,
    /// The jump armed for the step after it: (its start, armed).
    armed: Option<f64>,
}

pub fn specs() -> Vec<CommandSpec> {
    vec![
        cmd!(
            noundo "deck.section_jump",
            "Jump to Section",
            [],
            None,
            "{deck: a|b, section?: 1.. (the track's sections in order), direction?: next|previous, when?: bar|phrase|align|now (default bar)} — jumps to a section's start: `bar` at the next bar line (so the bar stays in time; at once while stopped), `phrase` at the next phrase (pre-trigger), `align` now so the section lands on the next phrase (pre-align), `now` at once. previous: the section playing's start, or the one before within its first bar. Returns {deck, section (1..), label, when}",
            always,
            section_jump
        ),
        cmd!(
            noundo "deck.phrase_nudge",
            "Phrase Nudge",
            [],
            None,
            "{deck: a|b, bars: -4..=4 (non-zero)} — moves the deck whole bars back or on (to put its phrases against the other deck's: a bar at a time). Returns {deck, bars}",
            always,
            phrase_nudge
        ),
        cmd!(
            noundo "deck.sequence",
            "Section Sequence",
            [],
            None,
            "{deck: a|b, action: add|undo|clear|play|stop|repeat|state, section?: 1.. (add), on?: bool (repeat)} — the deck's section sequencer: add a section to the order, undo the last, clear it, play (starts at the first step's start on the next phrase while playing, at once while stopped; each jump to the next step fires on the exact sample the step's section ends), stop, repeat (round again from the first step). Returns {deck, steps: [1..], labels, playing, repeat, step}",
            always,
            sequence
        ),
    ]
}

fn track(e: &Engine, d: DeckId) -> Option<Arc<DeckTrack>> {
    e.deck_tracks.get(d.index()).cloned().flatten()
}

fn index_param(cmd: &str, p: &Value, key: &str, t: &DeckTrack) -> Result<Option<usize>> {
    match p.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => v
            .as_u64()
            .and_then(|n| usize::try_from(n).ok())
            .filter(|n| (1..=t.sections.len()).contains(n))
            .map(|n| Some(n - 1))
            .ok_or_else(|| bad(cmd, format!("`{key}` must be 1..={} (the track's sections)", t.sections.len()))),
    }
}

/// The section holding `pos`, by index.
fn holding(t: &DeckTrack, pos: f64) -> Option<usize> {
    t.sections.iter().rposition(|x| x.start <= pos + 1.0 && pos < x.end)
}

fn section_jump(e: &mut Engine, p: &Value) -> Result<Value> {
    const CMD: &str = "deck.section_jump";
    need_audio(e, CMD)?;
    let deck = loaded(e, CMD, p)?;
    let t = track(e, deck).ok_or_else(|| bad(CMD, "the deck is empty"))?;
    let Some(g) = t.grid.as_ref().filter(|_| !t.sections.is_empty()) else {
        // Nothing to jump to: said, and nothing moves.
        e.messages.push(format!("Deck {}'s track has no sections: they need its beat grid analysed", deck.id().to_uppercase()));
        return Ok(json!({"deck": deck.id(), "section": null}));
    };
    let st = e.deck_status.decks.get(deck.index()).copied().unwrap_or_default();
    let pos = st.position;
    let here = holding(&t, pos).unwrap_or(0);
    let k = match (index_param(CMD, p, "section", &t)?, str_param(p, "direction")) {
        (Some(k), _) => k,
        (None, Some("next")) => (here + 1).min(t.sections.len() - 1),
        (None, Some("previous")) => {
            // Within its first bar, the one before; else back to its own start.
            let start = t.sections.get(here).map_or(0.0, |x| x.start);
            if g.beat_at(pos) - g.beat_at(start) < 4.0 { here.saturating_sub(1) } else { here }
        }
        (None, Some(_)) => return Err(bad(CMD, "`direction` must be next or previous")),
        (None, None) => return Err(bad(CMD, "`section` or `direction` required")),
    };
    let x = t.sections.get(k).ok_or_else(|| bad(CMD, "no such section"))?;
    let to = g.pos_at(g.beat_at(x.start).round());
    let when = str_param(p, "when").unwrap_or("bar");
    let label = x.label.clone();
    match when {
        _ if !st.playing => {
            send(e, DeckCmd::Seek { deck, at: to });
        }
        "now" => {
            send(e, DeckCmd::Seek { deck, at: to });
        }
        "bar" => {
            let at = g.pos_at((g.beat_at(pos) / 4.0 + 1e-6).floor() * 4.0 + 4.0);
            send(e, DeckCmd::PreTrigger { deck, what: Some(PreTrigger::Jump { at, to }) });
        }
        "phrase" | "align" => {
            let bars = num(CMD, p, "bars", 1.0..=64.0)?.map_or(super::deck_phrase::DEFAULT_PHRASE_BARS, |b| b.round() as u32);
            let at = t.next_phrase(pos, bars).ok_or_else(|| bad(CMD, "no phrase ahead"))?;
            if when == "align" {
                send(e, DeckCmd::Seek { deck, at: (to - (at - pos)).max(0.0) });
            } else {
                send(e, DeckCmd::PreTrigger { deck, what: Some(PreTrigger::Jump { at, to }) });
            }
        }
        _ => return Err(bad(CMD, "`when` must be bar, phrase, align or now")),
    }
    Ok(json!({"deck": deck.id(), "section": k + 1, "label": label, "when": if st.playing { when } else { "now" }}))
}

fn phrase_nudge(e: &mut Engine, p: &Value) -> Result<Value> {
    const CMD: &str = "deck.phrase_nudge";
    need_audio(e, CMD)?;
    let deck = loaded(e, CMD, p)?;
    let bars = num(CMD, p, "bars", -4.0..=4.0)?.map(f64::round).filter(|b| *b != 0.0).ok_or_else(|| bad(CMD, "`bars` must be -4..=4, not 0"))?;
    send(e, DeckCmd::BeatJump { deck, beats: bars * 4.0 });
    Ok(json!({"deck": deck.id(), "bars": bars}))
}

pub(crate) fn seq_json(e: &Engine, d: DeckId) -> Value {
    let s = e.deck_seq.get(d.index()).cloned().unwrap_or_default();
    let t = track(e, d);
    let labels: Vec<String> =
        s.steps.iter().map(|k| t.as_ref().and_then(|t| t.sections.get(*k)).map_or_else(String::new, |x| x.label.clone())).collect();
    json!({"deck": d.id(), "steps": s.steps.iter().map(|k| k + 1).collect::<Vec<_>>(), "labels": labels, "playing": s.playing, "repeat": s.repeat, "step": s.step + 1})
}

fn sequence(e: &mut Engine, p: &Value) -> Result<Value> {
    const CMD: &str = "deck.sequence";
    let deck = loaded(e, CMD, p)?;
    let t = track(e, deck).ok_or_else(|| bad(CMD, "the deck is empty"))?;
    let action = str_param(p, "action").unwrap_or("state");
    let i = deck.index();
    match action {
        "state" => {}
        "add" => {
            let k = index_param(CMD, p, "section", &t)?.ok_or_else(|| bad(CMD, "`section` required (1..)"))?;
            if let Some(s) = e.deck_seq.get_mut(i) {
                if s.steps.len() >= MAX_STEPS {
                    return Err(bad(CMD, format!("a sequence holds {MAX_STEPS} steps at most")));
                }
                s.steps.push(k);
            }
        }
        "undo" => {
            if let Some(s) = e.deck_seq.get_mut(i) {
                s.steps.pop();
                s.step = s.step.min(s.steps.len().saturating_sub(1));
            }
        }
        "clear" | "stop" => {
            let armed = e.deck_seq.get(i).is_some_and(|s| s.armed.is_some());
            if let Some(s) = e.deck_seq.get_mut(i) {
                s.playing = false;
                s.armed = None;
                s.step = 0;
                if action == "clear" {
                    s.steps.clear();
                }
            }
            if armed {
                send(e, DeckCmd::PreTrigger { deck, what: None });
            }
        }
        "repeat" => {
            let on = super::decks::bool_param(CMD, p, "on", None)?;
            if let Some(s) = e.deck_seq.get_mut(i) {
                s.repeat = on;
            }
        }
        "play" => {
            need_audio(e, CMD)?;
            let first =
                e.deck_seq.get(i).and_then(|s| s.steps.first().copied()).ok_or_else(|| bad(CMD, "the sequence is empty: add sections first"))?;
            let g = t.grid.as_ref().ok_or_else(|| bad(CMD, "the track has no beat grid"))?;
            let x = t.sections.get(first).ok_or_else(|| bad(CMD, "a step's section is gone"))?;
            let to = g.pos_at(g.beat_at(x.start).round());
            let st = e.deck_status.decks.get(i).copied().unwrap_or_default();
            if st.playing {
                // Into the first step on the next phrase (unless it plays already).
                if holding(&t, st.position) != Some(first) {
                    let at = t.next_phrase(st.position, super::deck_phrase::DEFAULT_PHRASE_BARS).ok_or_else(|| bad(CMD, "no phrase ahead"))?;
                    send(e, DeckCmd::PreTrigger { deck, what: Some(PreTrigger::Jump { at, to }) });
                }
            } else {
                send(e, DeckCmd::Seek { deck, at: to });
            }
            if let Some(s) = e.deck_seq.get_mut(i) {
                s.playing = true;
                s.step = 0;
                s.armed = None;
            }
        }
        _ => return Err(bad(CMD, "`action` must be add, undo, clear, play, stop, repeat or state")),
    }
    Ok(seq_json(e, deck))
}

/// Follows the decks' new state: each playing sequence arms its next jump, or moves on.
pub(crate) fn poll(e: &mut Engine) {
    for d in DeckId::ALL {
        let i = d.index();
        let Some(s) = e.deck_seq.get(i).cloned().filter(|s| s.playing) else { continue };
        let st = e.deck_status.decks.get(i).copied().unwrap_or_default();
        let Some(t) = track(e, d) else {
            stop(e, i);
            continue;
        };
        if !st.playing || s.steps.is_empty() {
            stop(e, i);
            continue;
        }
        let Some(g) = t.grid.as_ref() else {
            stop(e, i);
            continue;
        };
        let n = s.steps.len();
        let next_step = if s.step + 1 < n {
            Some(s.step + 1)
        } else if s.repeat {
            Some(0)
        } else {
            None
        };
        match s.armed {
            Some(_) if st.pre.is_some() => {} // waiting for it
            Some(_) => {
                // The jump went: the next step plays (or the sequence ends after the last).
                if let Some(x) = e.deck_seq.get_mut(i) {
                    x.armed = None;
                    match next_step {
                        Some(k) => x.step = k,
                        None => x.playing = false,
                    }
                }
            }
            None => {
                let want = s.steps.get(s.step).copied();
                let Some(next) = next_step.and_then(|k| s.steps.get(k).copied()) else {
                    // The last step: it plays on; the sequence is over once its section ends.
                    if want.is_some_and(|w| holding(&t, st.position).is_some_and(|h| h > w)) {
                        stop(e, i);
                    }
                    continue;
                };
                if st.pre.is_some() || want != holding(&t, st.position) {
                    continue;
                }
                let (Some(cur), Some(to)) = (want.and_then(|w| t.sections.get(w)), t.sections.get(next)) else {
                    stop(e, i);
                    continue;
                };
                let at = g.pos_at(g.beat_at(cur.end).round());
                let to = g.pos_at(g.beat_at(to.start).round());
                e.transport_requests.push(crate::TransportRequest::Deck(crate::DeckRequest(DeckCmd::PreTrigger {
                    deck: d,
                    what: Some(PreTrigger::Jump { at, to }),
                })));
                if let Some(x) = e.deck_seq.get_mut(i) {
                    x.armed = Some(to);
                }
            }
        }
    }
}

fn stop(e: &mut Engine, i: usize) {
    if let Some(x) = e.deck_seq.get_mut(i) {
        x.playing = false;
        x.armed = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_sequencer_needs_a_track_and_steps() {
        let mut e = Engine::default();
        let err = e.execute("deck.sequence", &json!({"deck": "a", "action": "add", "section": 1})).unwrap_err().to_string();
        assert!(err.contains("empty"), "{err}");
    }
}
