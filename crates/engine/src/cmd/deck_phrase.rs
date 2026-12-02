//! Phrases on the live decks (`deck.pretrigger`, `deck.phrase_loop`, `deck.phrase_sync`).
//!
//! A track's phrases are `bars` bars long (8 unless asked), counted from each section's start
//! ([`DeckTrack::phrase_at`]). A pre-trigger arms an action for the start of the next phrase,
//! where the audio engine fires it on its exact sample: a jump (to a hot cue or any place), a
//! stop, a loop from there, or a stopped deck's start on the other deck's next phrase. A deck
//! holds one at a time; asking again replaces it, `cancel` (or a seek, load or pause) calls it
//! off.

use super::decks::{loaded, need_audio, num, send};
use super::*;
use crate::cmd;
use serde_json::json;
use soundcraft_mix::{DeckCmd, DeckId, DeckTrack, HOT_CUES, PreTrigger};
use std::sync::Arc;

/// Bars in a phrase unless asked.
pub const DEFAULT_PHRASE_BARS: u32 = 8;

pub fn specs() -> Vec<CommandSpec> {
    vec![
        cmd!(
            noundo "deck.pretrigger",
            "Pre-Trigger on the Next Phrase",
            [],
            None,
            "{deck: a|b, action: play|stop|jump|align|loop|cancel, hotcue?: 1..8 (jump, align: this hot cue), to?: seconds (jump, align: here), beats?: loop length (default the phrase), bars?: phrase length 1..64 (default 8)} — arms an action for the start of the next phrase (phrases counted from each section's start), fired on its exact sample: play (a stopped deck starts on the other deck's next phrase; at once when the other isn't playing), stop (a playing deck), jump (a playing deck), align (pre-align, a playing deck: jumps now so the hot cue or place lands exactly on the next phrase's start, the bars before it playing on the way), loop (a loop from the next phrase; on a stopped deck it waits there). One at a time per deck: a new one replaces it; cancel (or a seek, load or pause) calls it off. Returns {deck, action, at (seconds, on the deck whose phrase it waits for), on: a|b, bars_to_go}",
            always,
            pretrigger
        ),
        cmd!(
            noundo "deck.phrase_loop",
            "Loop the Phrase",
            [],
            None,
            "{deck: a|b, bars?: phrase length 1..64 (default 8)} — loops the phrase playing (from its first bar, `bars` long). Returns {deck, from, to} (seconds)",
            always,
            phrase_loop
        ),
        cmd!(
            noundo "deck.phrase_sync",
            "Phrase Sync",
            [],
            None,
            "{deck: a|b, bars?: phrase length 1..64 (default 8)} — jumps the deck by whole beats so it stands at the same place in its phrase as the other deck (the nearer way: at most half a phrase). Use with beat sync. Returns {deck, beats (moved)}",
            always,
            phrase_sync
        ),
    ]
}

fn bars_param(cmd: &str, p: &Value) -> Result<u32> {
    Ok(num(cmd, p, "bars", 1.0..=64.0)?.map_or(DEFAULT_PHRASE_BARS, |b| b.round() as u32))
}

fn track(e: &Engine, d: DeckId) -> Option<Arc<DeckTrack>> {
    e.deck_tracks.get(d.index()).cloned().flatten()
}

fn other(d: DeckId) -> DeckId {
    if d == DeckId::A { DeckId::B } else { DeckId::A }
}

/// Deck `d`'s track and where it stands (source samples), refused without a beat grid.
fn gridded(e: &Engine, cmd: &str, d: DeckId) -> Result<(Arc<DeckTrack>, f64)> {
    let t = track(e, d).ok_or_else(|| bad(cmd, format!("deck {} is empty", d.id().to_uppercase())))?;
    if t.grid.is_none() {
        return Err(bad(cmd, format!("deck {}'s track has no beat grid: phrases need one", d.id().to_uppercase())));
    }
    let pos = e.deck_status.decks.get(d.index()).map_or(0.0, |s| s.position);
    Ok((t, pos))
}

fn pretrigger(e: &mut Engine, p: &Value) -> Result<Value> {
    const CMD: &str = "deck.pretrigger";
    need_audio(e, CMD)?;
    let deck = loaded(e, CMD, p)?;
    let bars = bars_param(CMD, p)?;
    let rate = e.session().sample_rate.as_f64().max(1.0);
    let action = str_param(p, "action").ok_or_else(|| bad(CMD, "`action` must be play, stop, jump, loop or cancel"))?;
    let playing = |e: &Engine, d: DeckId| e.deck_status.decks.get(d.index()).is_some_and(|s| s.playing);
    if action == "cancel" {
        send(e, DeckCmd::PreTrigger { deck, what: None });
        return Ok(json!({"deck": deck.id(), "action": "cancel"}));
    }
    // The deck whose next phrase it waits for: the other one for a stopped deck's start.
    let on = if action == "play" { other(deck) } else { deck };
    match action {
        "play" if playing(e, deck) => {
            return Err(bad(CMD, format!("deck {} is playing already (stop pre-triggers its stop)", deck.id().to_uppercase())));
        }
        "play" if !playing(e, on) => {
            // Nothing else plays: no phrase to wait for, so it starts now.
            send(e, DeckCmd::Play(deck));
            return Ok(json!({"deck": deck.id(), "action": "play", "now": true, "on": on.id(), "bars_to_go": 0}));
        }
        "stop" if !playing(e, deck) => {
            e.messages.push(format!("Deck {} isn't playing: nothing to stop", deck.id().to_uppercase()));
            return Ok(json!({"deck": deck.id(), "action": "stop", "armed": false}));
        }
        "jump" | "align" if !playing(e, deck) => {
            return Err(bad(CMD, format!("deck {} isn't playing: seek instead", deck.id().to_uppercase())));
        }
        "play" | "stop" | "jump" | "align" | "loop" => {}
        _ => return Err(bad(CMD, "`action` must be play, stop, jump, align, loop or cancel")),
    }
    let (t, pos) = gridded(e, CMD, on)?;
    let at = t.next_phrase(pos, bars).ok_or_else(|| bad(CMD, "no phrase ahead"))?;
    let g = t.grid.as_ref().ok_or_else(|| bad(CMD, "no beat grid"))?;
    let bars_to_go = (g.beat_at(at) - g.beat_at(pos)) / 4.0;
    match action {
        "play" => {
            send(e, DeckCmd::PreTrigger { deck, what: Some(PreTrigger::Play { other: on, at }) });
        }
        "stop" => {
            send(e, DeckCmd::PreTrigger { deck, what: Some(PreTrigger::Stop { at }) });
        }
        "jump" | "align" => {
            let to = match (p.get("hotcue").and_then(Value::as_u64), num(CMD, p, "to", 0.0..=86_400.0)?) {
                (Some(n), _) => {
                    let n = usize::try_from(n)
                        .ok()
                        .filter(|n| (1..=HOT_CUES).contains(n))
                        .ok_or_else(|| bad(CMD, format!("`hotcue` must be 1..={HOT_CUES}")))?;
                    e.deck_status
                        .decks
                        .get(deck.index())
                        .and_then(|s| s.hot.get(n - 1).copied().flatten())
                        .ok_or_else(|| bad(CMD, format!("hot cue {n} isn't set")))?
                }
                (None, Some(secs)) => secs * rate,
                (None, None) => return Err(bad(CMD, "a jump needs `hotcue` or `to`")),
            };
            if action == "align" {
                // Pre-align: jump now, as far before the target as the next phrase is ahead, so
                // the target lands on that phrase's start (the bars before it play on the way).
                let from = (to - (at - pos)).max(0.0);
                send(e, DeckCmd::Seek { deck, at: from });
            } else {
                send(e, DeckCmd::PreTrigger { deck, what: Some(PreTrigger::Jump { at, to }) });
            }
        }
        _ => {
            // A loop from the next phrase: the phrase long, or `beats`.
            let beats = num(CMD, p, "beats", 0.25..=256.0)?.unwrap_or(f64::from(bars) * 4.0);
            let b = g.pos_at(g.beat_at(at).round() + beats);
            send(e, DeckCmd::LoopAt { deck, a: at, b });
        }
    }
    Ok(json!({"deck": deck.id(), "action": action, "at": at / rate, "on": on.id(), "bars_to_go": (bars_to_go * 100.0).round() / 100.0}))
}

fn phrase_loop(e: &mut Engine, p: &Value) -> Result<Value> {
    const CMD: &str = "deck.phrase_loop";
    need_audio(e, CMD)?;
    let deck = loaded(e, CMD, p)?;
    let bars = bars_param(CMD, p)?;
    let rate = e.session().sample_rate.as_f64().max(1.0);
    let (t, pos) = gridded(e, CMD, deck)?;
    let g = t.grid.as_ref().ok_or_else(|| bad(CMD, "no beat grid"))?;
    let (_, start) = t.phrase_at(g.beat_at(pos), bars).ok_or_else(|| bad(CMD, "no phrase here"))?;
    let (a, b) = (g.pos_at(start), g.pos_at(start + f64::from(bars) * 4.0));
    send(e, DeckCmd::LoopAt { deck, a, b });
    Ok(json!({"deck": deck.id(), "from": a / rate, "to": b / rate}))
}

/// Beats from the phrase's start to `pos`.
fn into_phrase(t: &DeckTrack, pos: f64, bars: u32) -> Option<f64> {
    let g = t.grid.as_ref()?;
    let beat = g.beat_at(pos);
    let (_, start) = t.phrase_at(beat, bars)?;
    Some(beat - start)
}

/// How far (whole beats, the nearer way round a phrase of `len` beats) a deck `mine` beats into
/// its phrase moves to stand `theirs` beats into its own.
fn phrase_offset(mine: f64, theirs: f64, len: f64) -> f64 {
    let d = (theirs - mine).round().rem_euclid(len);
    if d > len / 2.0 { d - len } else { d }
}

fn phrase_sync(e: &mut Engine, p: &Value) -> Result<Value> {
    const CMD: &str = "deck.phrase_sync";
    need_audio(e, CMD)?;
    let deck = loaded(e, CMD, p)?;
    let bars = bars_param(CMD, p)?;
    let o = other(deck);
    let (mt, mpos) = gridded(e, CMD, deck)?;
    let (ot, opos) = gridded(e, CMD, o)?;
    let (Some(mine), Some(theirs)) = (into_phrase(&mt, mpos, bars), into_phrase(&ot, opos, bars)) else {
        return Err(bad(CMD, "no phrase here"));
    };
    let beats = phrase_offset(mine, theirs, f64::from(bars) * 4.0);
    if beats != 0.0 {
        send(e, DeckCmd::BeatJump { deck, beats });
    }
    Ok(json!({"deck": deck.id(), "beats": beats}))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn phrase_sync_moves_the_nearer_way() {
        assert_eq!(phrase_offset(2.0, 6.0, 32.0), 4.0);
        assert_eq!(phrase_offset(30.0, 2.0, 32.0), 4.0, "over the phrase's end");
        assert_eq!(phrase_offset(4.0, 30.0, 32.0), -6.0, "back is nearer");
        assert_eq!(phrase_offset(3.02, 3.0, 32.0), 0.0);
    }

    #[test]
    fn pre_triggers_need_the_audio_engine_and_say_what_they_need() {
        let mut e = Engine::default();
        let err = e.execute("deck.pretrigger", &json!({"deck": "a", "action": "stop"})).unwrap_err().to_string();
        assert!(err.contains("audio engine"), "{err}");
    }
}
