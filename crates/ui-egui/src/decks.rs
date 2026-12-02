//! The host side of the live decks (stage 9): deck commands go to the player, loaded tracks are
//! handed over, and what the decks play comes back to the engine for `decks.state`.
//!
//! The Decks tab ([`crate::decks_view`]) shows and plays them; every deck command is also in
//! Search (the command palette), through [`palette`].

use crate::SoundApp;
use soundcraft_engine::DeckRequest;
use soundcraft_mix::{DeckCmd, HotCueAction, SamplerCmd};

/// A Search entry for the decks: (label, command, parameters; null: the menu's own).
pub type PaletteEntry = (String, &'static str, serde_json::Value);

/// Search entries for the decks: every deck command, for each deck where it is per deck, with
/// the parameters of its everyday uses. The Decks tab (Window › Decks) has every deck control;
/// these let the decks be played from Search too. No nudge (it bends for a moment only) and no
/// hot cue jump (stopped, it plays until a release Search can't send).
pub fn palette() -> Vec<PaletteEntry> {
    use serde_json::json;
    let mut v: Vec<PaletteEntry> = vec![
        ("Load Track to Deck...".into(), "deck.load", serde_json::Value::Null),
        ("Add Library Folder...".into(), "library.add_folder", serde_json::Value::Null),
        ("Remove Library Folder...".into(), "library.remove_folder", serde_json::Value::Null),
        ("Play Starts on the Next Bar".into(), "deck.play_start", json!({"start": "bar"})),
        ("Play Starts on the Next Beat".into(), "deck.play_start", json!({"start": "beat"})),
        ("Play Starts on the Next Phrase".into(), "deck.play_start", json!({"start": "phrase"})),
        ("Play Starts at Once".into(), "deck.play_start", json!({"start": "free"})),
        ("Crossfader: Centre".into(), "deck.xfader", json!({"value": 0.0})),
        ("Crossfader: Full A".into(), "deck.xfader", json!({"value": -1.0})),
        ("Crossfader: Full B".into(), "deck.xfader", json!({"value": 1.0})),
        ("Crossfader Curve: Smooth".into(), "deck.xfader", json!({"curve": "smooth"})),
        ("Crossfader Curve: Cut".into(), "deck.xfader", json!({"curve": "sharp"})),
        ("Deck Master Volume: 0 dB".into(), "deck.master_volume", json!({"db": 0.0})),
        ("Headphone Mix: Cue".into(), "deck.headphone_mix", json!({"value": 0.0})),
        ("Headphone Mix: Half".into(), "deck.headphone_mix", json!({"value": 0.5})),
        ("Headphone Mix: Master".into(), "deck.headphone_mix", json!({"value": 1.0})),
        (
            format!("Headphone Level: {} dB", soundcraft_mix::HEADPHONE_DEFAULT_DB),
            "deck.headphone_level",
            json!({"db": soundcraft_mix::HEADPHONE_DEFAULT_DB}),
        ),
        ("Master Cue (toggle)".into(), "deck.master_cue", json!({})),
        ("Deck Quantise: On".into(), "deck.quantise", json!({"on": true})),
        ("Deck Quantise: Off".into(), "deck.quantise", json!({"on": false})),
        ("Beat FX On/Off (toggle)".into(), "deck.fx_on", json!({})),
        ("Beat FX: Next Effect".into(), "deck.fx_select", json!({"step": "next"})),
        ("Beat FX: Previous Effect".into(), "deck.fx_select", json!({"step": "prev"})),
        ("Beat FX Beat: Longer".into(), "deck.fx_beat", json!({"step": "next"})),
        ("Beat FX Beat: Shorter".into(), "deck.fx_beat", json!({"step": "prev"})),
        ("Beat FX Channel: Deck A".into(), "deck.fx_channel", json!({"channel": "a"})),
        ("Beat FX Channel: Deck B".into(), "deck.fx_channel", json!({"channel": "b"})),
        ("Beat FX Channel: Master".into(), "deck.fx_channel", json!({"channel": "master"})),
        ("Beat FX Level/Depth: 50 %".into(), "deck.fx_depth", json!({"value": 0.5})),
        ("Sampler: Stop All Pads".into(), "sampler.stop", json!({})),
        (
            format!("Sampler Volume: {} dB", soundcraft_mix::sampler::DEFAULT_VOLUME_DB),
            "sampler.volume",
            json!({"db": soundcraft_mix::sampler::DEFAULT_VOLUME_DB}),
        ),
    ];
    for k in 1..=soundcraft_mix::sampler::SLOTS {
        v.push((format!("Sampler Pad {k}"), "sampler.play", json!({"slot": k})));
    }
    for k in soundcraft_mix::FxKind::ALL {
        v.push((format!("Beat FX: {}", k.name()), "deck.fx_select", json!({"effect": k.id()})));
    }
    for d in soundcraft_mix::DeckId::ALL {
        let n = d.id().to_uppercase();
        let mut add = |label: String, id: &'static str, mut p: serde_json::Value| {
            if let Some(o) = p.as_object_mut() {
                o.insert("deck".into(), json!(d.id()));
            }
            v.push((format!("Deck {n}: {label}"), id, p));
        };
        add("Play".into(), "deck.play", json!({}));
        add("Pause".into(), "deck.pause", json!({}));
        add("Cue".into(), "deck.cue", json!({"tap": true}));
        add("Back to Start".into(), "deck.seek", json!({"at": 0.0}));
        add("Search Back 1 Beat".into(), "deck.jog", json!({"delta": -1.0, "mode": "search"}));
        add("Search Forward 1 Beat".into(), "deck.jog", json!({"delta": 1.0, "mode": "search"}));
        add("Sync".into(), "deck.sync", json!({"on": true}));
        add("Hot Cues on Sections".into(), "deck.section_cues", json!({}));
        add("Play on the Other Deck's Next Phrase".into(), "deck.pretrigger", json!({"action": "play"}));
        add("Stop at the Next Phrase".into(), "deck.pretrigger", json!({"action": "stop"}));
        add("Loop From the Next Phrase".into(), "deck.pretrigger", json!({"action": "loop"}));
        add("Call Off the Pre-Trigger".into(), "deck.pretrigger", json!({"action": "cancel"}));
        add("Loop the Phrase".into(), "deck.phrase_loop", json!({}));
        add("Phrase Sync".into(), "deck.phrase_sync", json!({}));
        add("Reset Sections".into(), "deck.sections", json!({"action": "reset"}));
        add("Jump to the Next Section".into(), "deck.section_jump", json!({"direction": "next"}));
        add("Jump to the Previous Section".into(), "deck.section_jump", json!({"direction": "previous"}));
        add("Phrase Nudge a Bar Back".into(), "deck.phrase_nudge", json!({"bars": -1}));
        add("Phrase Nudge a Bar On".into(), "deck.phrase_nudge", json!({"bars": 1}));
        add("Clear the Section Sequence".into(), "deck.sequence", json!({"action": "clear"}));
        add("All Stems On".into(), "deck.stems", json!({"action": "all"}));
        for (id, title, _) in soundcraft_engine::cmd::MIX_STYLES {
            add(format!("Mix Style: {title}"), "deck.mix_style", json!({"style": id}));
        }
        add("Magic Cues (Electronic)".into(), "deck.magic_cues", json!({"preset": "electronic"}));
        add("Magic Cues (Mix Points)".into(), "deck.magic_cues", json!({"preset": "mix_points"}));
        add("Sync Off".into(), "deck.sync", json!({"on": false}));
        add("Master Tempo On".into(), "deck.master_tempo", json!({"on": true}));
        add("Master Tempo Off".into(), "deck.master_tempo", json!({"on": false}));
        add("Pitch 0 %".into(), "deck.pitch", json!({"value": 0.0}));
        for r in [8, 16, 50] {
            add(format!("Pitch Range ±{r} %"), "deck.pitch", json!({"range": r}));
        }
        for k in 1..=8u8 {
            let letter = char::from(b'A'.saturating_add(k - 1));
            add(format!("Set Hot Cue {letter}"), "deck.hotcue", json!({"n": k, "action": "set"}));
            add(format!("Clear Hot Cue {letter}"), "deck.hotcue", json!({"n": k, "action": "clear"}));
        }
        for (label, beats) in [
            ("1/4 Beat", json!("1/4")),
            ("1/2 Beat", json!("1/2")),
            ("1 Beat", json!(1)),
            ("2 Beats", json!(2)),
            ("4 Beats", json!(4)),
            ("8 Beats", json!(8)),
            ("16 Beats", json!(16)),
            ("32 Beats", json!(32)),
        ] {
            add(format!("Loop {label}"), "deck.loop", json!({"beats": beats}));
        }
        for (label, action) in
            [("Loop In", "in"), ("Loop Out", "out"), ("Loop Halve", "halve"), ("Loop Double", "double"), ("Loop Exit", "exit"), ("Reloop", "reloop")]
        {
            add(label.into(), "deck.loop", json!({"action": action}));
        }
        for b in [1, 4, 16, 32] {
            add(format!("Beat Jump Back {b}"), "deck.beatjump", json!({"beats": -b}));
            add(format!("Beat Jump Forward {b}"), "deck.beatjump", json!({"beats": b}));
        }
        for (label, band) in [("HI", "high"), ("MID", "mid"), ("LOW", "low")] {
            add(format!("EQ {label} Kill"), "deck.eq", json!({"band": band, "db": "kill"}));
            add(format!("EQ {label} 0 dB"), "deck.eq", json!({"band": band, "db": 0.0}));
        }
        add("Filter Off".into(), "deck.filter", json!({"value": 0.0}));
        add("Trim 0 dB".into(), "deck.trim", json!({"db": 0.0}));
        add("Channel Fader Up".into(), "deck.fader", json!({"value": 1.0}));
        add("Channel Fader Down".into(), "deck.fader", json!({"value": 0.0}));
        for (label, side) in [("A", "a"), ("Thru", "thru"), ("B", "b")] {
            add(format!("Crossfader Assign {label}"), "deck.assign", json!({"side": side}));
        }
        add("Headphone Cue On".into(), "deck.headphone_cue", json!({"on": true}));
        add("Headphone Cue Off".into(), "deck.headphone_cue", json!({"on": false}));
    }
    v
}

impl SoundApp {
    /// Carries a deck command to the audio engine. A deck that starts while the arrangement plays
    /// or records stops it the app's way first: a recording is finalised, half-speed reset and a
    /// transport loop or slot recording cancelled.
    pub(crate) fn deck_request(&mut self, req: DeckRequest) {
        let starts = matches!(
            req.0,
            DeckCmd::Play(_)
                | DeckCmd::Cue { down: true, .. }
                | DeckCmd::HotCue { action: HotCueAction::Jump, .. }
                | DeckCmd::Sampler(SamplerCmd::Play(_))
        );
        if starts && (self.is_playing() || self.engine.transport.recording) {
            self.stop_play();
        }
        if let Some(p) = &self.player {
            p.deck(req.0);
        }
    }

    /// Once a frame: finishes `deck.load`s, hands their decks to the player, and reads back
    /// what the decks play.
    pub(crate) fn sync_decks(&mut self) {
        self.engine.poll_library();
        for r in self.engine.poll_deck_loads() {
            match r {
                Ok(v) => {
                    self.ui.status = crate::decks_view::load_status(&v);
                    if let Some(d) = v.get("deck").and_then(serde_json::Value::as_str).and_then(soundcraft_mix::DeckId::parse) {
                        if let Some(slot) = self.decks_view.info.get_mut(d.index()) {
                            *slot = Some(v);
                        }
                        if let Some(e) = self.decks_view.load_error.get_mut(d.index()) {
                            *e = None;
                        }
                    }
                }
                Err(err) => self.ui.status = format!("Deck load failed: {err}"),
            }
        }
        for (id, deck) in std::mem::take(&mut self.engine.deck_loads) {
            if let Some(p) = &self.player {
                p.deck_load(id, deck);
            }
        }
        // The sampler: its pads come back once the audio engine is up; loads finished go to it.
        if !self.decks_view.sampler_restored && self.player.is_some() && self.engine.live_audio {
            self.decks_view.sampler_restored = true;
            self.engine.restore_sampler();
        }
        for r in self.engine.poll_sampler_loads() {
            match r {
                Ok(v) => {
                    self.ui.status =
                        format!("Pad {}: loaded {} ({})", v["slot"], v["title"].as_str().unwrap_or(""), crate::decks_view::sample_mode_label(&v))
                }
                Err(err) => self.ui.status = format!("Sampler load failed: {err}"),
            }
        }
        for (slot, sample) in std::mem::take(&mut self.engine.sampler.loads) {
            if let Some(p) = &self.player {
                p.sample_load(slot, sample);
            }
        }
        if let Some(p) = &self.player {
            self.engine.set_deck_status(p.decks_state());
        }
        // Set only when it changes (no allocation per frame).
        let route = self.player.as_ref().map(|p| p.headphones);
        if self.decks_view.phones_route != route {
            self.decks_view.phones_route = route;
            self.engine.headphone_output = self.player.as_ref().and_then(soundcraft_playback::Player::headphone_output);
        }
    }
}
