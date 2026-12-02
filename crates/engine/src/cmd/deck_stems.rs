//! Stems on the live decks: tracks split ahead of time (`library.split_stems`, Demucs in the
//! background, into the stem cache) load with their stems, and the deck plays them with a mute
//! each (`deck.stems`): now, or pre-triggered for the next phrase.
//!
//! The stem cache is the app's ([`Engine::set_deck_stem_cache`]); without one (tests) tracks
//! load without stems and splitting is refused.

use super::decks::{loaded, need_audio, num, send};
use super::*;
use crate::cmd;
use serde_json::json;
use soundcraft_mix::{DeckCmd, STEM_NAMES};
use std::path::PathBuf;

impl Engine {
    /// Where the decks find split tracks' stems (the app's stem cache).
    pub fn set_deck_stem_cache(&mut self, root: PathBuf) {
        self.deck_stem_cache = Some(root);
    }
}

pub fn specs() -> Vec<CommandSpec> {
    vec![
        cmd!(
            noundo "deck.stems",
            "Deck Stems",
            [],
            None,
            "{deck: a|b, action: toggle|mute|unmute|solo|all|state, stem?: vocals|drums|bass|other, when?: now|phrase (default now), bars?: phrase length (default 8)} — the deck's stems (a track split ahead with library.split_stems loads with them): mute, unmute or toggle one, solo one (the others muted; soloing the one soloed brings all back), or all on; `phrase` makes the change on the exact sample the next phrase starts (pre-trigger). Returns {deck, stems: bool (the track has them), muted: [names], at? (seconds, a pre-triggered change)}",
            always,
            stems
        ),
        cmd!(
            noundo "library.split_stems",
            "Split Stems for the Decks",
            [],
            None,
            "{paths?: [audio files], crate?: a crate's name} — a background job (returns {job}; see job.status, job.cancel): splits each file into vocals, drums, bass and other with Demucs (in WSL; minutes a track) into the stem cache, skipping those split already, one at a time. A deck loading a split track plays its stems (deck.stems). Progress {done, total, current, split, cached, failed}; result {split, cached, failed: [{path, error}]}",
            always,
            split
        ),
    ]
}

fn stem_bit(cmd: &str, p: &Value) -> Result<u8> {
    let name = str_param(p, "stem").ok_or_else(|| bad(cmd, "`stem` required: vocals, drums, bass or other"))?;
    STEM_NAMES
        .iter()
        .position(|n| n.eq_ignore_ascii_case(name))
        .map(|i| 1u8 << i)
        .ok_or_else(|| bad(cmd, "`stem` must be vocals, drums, bass or other"))
}

fn names(mask: u8) -> Vec<&'static str> {
    STEM_NAMES.iter().enumerate().filter(|(i, _)| mask & (1 << i) != 0).map(|(_, n)| *n).collect()
}

fn stems(e: &mut Engine, p: &Value) -> Result<Value> {
    const CMD: &str = "deck.stems";
    let deck = loaded(e, CMD, p)?;
    let st = e.deck_status.decks.get(deck.index()).copied().unwrap_or_default();
    let action = str_param(p, "action").unwrap_or("state");
    if action == "state" {
        return Ok(json!({"deck": deck.id(), "stems": st.stems, "muted": names(st.stem_mute),
            "pre": st.stem_pre.map(|(at, m)| json!({"at": at / e.session().sample_rate.as_f64().max(1.0), "muted": names(m)}))}));
    }
    need_audio(e, CMD)?;
    if !st.stems {
        e.messages.push(format!("Deck {}'s track has no stems: split it first (library: Split Stems)", deck.id().to_uppercase()));
        return Ok(json!({"deck": deck.id(), "stems": false, "muted": []}));
    }
    // From the change already pre-triggered, when there is one.
    let now = st.stem_pre.map_or(st.stem_mute, |x| x.1);
    let all = (1u8 << STEM_NAMES.len()) - 1;
    let mask = match action {
        "all" => 0,
        "toggle" => now ^ stem_bit(CMD, p)?,
        "mute" => now | stem_bit(CMD, p)?,
        "unmute" => now & !stem_bit(CMD, p)?,
        "solo" => {
            let b = stem_bit(CMD, p)?;
            // Soloing the one soloed brings them all back.
            if now == all & !b { 0 } else { all & !b }
        }
        _ => return Err(bad(CMD, "`action` must be toggle, mute, unmute, solo, all or state")),
    };
    let rate = e.session().sample_rate.as_f64().max(1.0);
    match str_param(p, "when").unwrap_or("now") {
        "now" => {
            send(e, DeckCmd::StemMute { deck, mask });
            Ok(json!({"deck": deck.id(), "stems": true, "muted": names(mask)}))
        }
        "phrase" => {
            let bars = num(CMD, p, "bars", 1.0..=64.0)?.map_or(super::deck_phrase::DEFAULT_PHRASE_BARS, |b| b.round() as u32);
            let t = e.deck_tracks.get(deck.index()).cloned().flatten().ok_or_else(|| bad(CMD, "the deck is empty"))?;
            if !st.playing {
                send(e, DeckCmd::StemMute { deck, mask });
                return Ok(json!({"deck": deck.id(), "stems": true, "muted": names(mask)}));
            }
            let at = t.next_phrase(st.position, bars).ok_or_else(|| bad(CMD, "no phrase ahead: the track has no beat grid"))?;
            send(e, DeckCmd::StemPre { deck, what: Some((at, mask)) });
            Ok(json!({"deck": deck.id(), "stems": true, "muted": names(mask), "at": at / rate}))
        }
        _ => Err(bad(CMD, "`when` must be now or phrase")),
    }
}

fn split(e: &mut Engine, p: &Value) -> Result<Value> {
    const CMD: &str = "library.split_stems";
    let root = e.deck_stem_cache.clone().ok_or_else(|| bad(CMD, "the stem cache isn't set up: djforge splits stems when it runs as the app"))?;
    let mut paths: Vec<String> = match p.get("paths").and_then(Value::as_array) {
        Some(a) => a.iter().filter_map(Value::as_str).map(str::to_string).collect(),
        None => Vec::new(),
    };
    if let Some(name) = str_param(p, "crate") {
        let (_, entries) = super::dj_crates::crate_entries(e, CMD, name)?;
        paths.extend(entries.into_iter().map(|x| x.path));
    }
    if paths.is_empty() {
        return Err(bad(CMD, "`paths` or `crate` required"));
    }
    let runner = super::stems::demucs_runner();
    super::jobs::start(e, CMD, "stems", move |ctx| {
        let cache = super::stems::StemCache::new(root);
        let total = paths.len();
        let (mut split, mut cached, mut failed) = (0usize, 0usize, Vec::new());
        for (k, path) in paths.iter().enumerate() {
            if ctx.cancelled() {
                break;
            }
            ctx.progress(
                json!({"stage": "splitting", "done": k, "total": total, "current": path, "split": split, "cached": cached, "failed": failed.len()}),
            );
            match super::stems::split(&cache, std::path::Path::new(path), &runner, &|| ctx.cancelled()) {
                Ok(f) if f.hit => cached += 1,
                Ok(_) => split += 1,
                Err(why) if why == super::stems::CANCELLED => break,
                Err(why) => failed.push(json!({"path": path, "error": why})),
            }
        }
        Ok(json!({"split": split, "cached": cached, "failed": failed}))
    })
}
