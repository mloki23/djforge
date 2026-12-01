//! The host side of recording the live mix (`decks.record`): the player records the master and
//! the decks' log ([`soundcraft_playback::live_rec`]), this carries the engine's start and stop
//! to it, notes the tracks loaded meanwhile, reports how it goes, and once it stops asks what to
//! do with it (Build Arrangement Now / Keep Recording Files Only), unless the stop said.

use crate::SoundApp;
use soundcraft_engine::cmd::deck_record::{AfterRecording, LiveRecordRequest};

/// The live-mix state the app keeps.
#[derive(Debug, Default)]
pub struct LiveMix {
    pub rec: Option<soundcraft_playback::LiveRecording>,
    /// A recording just stopped, waiting for the DJ's choice: (wav, log).
    pub prompt: Option<(String, String)>,
    /// The recordings an earlier run left unfinished were offered (once a run).
    pub offered: bool,
    /// Why recovering one failed: (its log, the error); it can then be dismissed.
    pub failed: Option<(String, String)>,
}

/// The windows: what to do with a recording just stopped, and the offer to recover one an
/// earlier run left unfinished (a crash).
pub fn show(app: &mut SoundApp, ctx: &egui::Context) {
    if let Some((wav, log)) = app.live_mix.prompt.clone() {
        let mut choice = None;
        let mut open = true;
        crate::windows::floating(ctx, "Live Mix Recorded")
            .open(&mut open)
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, egui::vec2(0.0, -80.0))
            .show(ctx, |ui| {
                ui.label(format!("The live mix is in {wav} (and what the decks did, in its .djlive.jsonl)."));
                ui.label("Build it into an arrangement now? It opens as a new session; the open one is asked to be saved first.");
                ui.separator();
                ui.horizontal(|ui| {
                    if ui.button("Build Arrangement Now").clicked() {
                        choice = Some(true);
                    }
                    if ui.button("Keep Recording Files Only").clicked() {
                        choice = Some(false);
                    }
                });
            });
        if !open || choice.is_some() {
            app.live_mix.prompt = None;
        }
        if choice == Some(true) {
            app.build_live_mix(&log);
        }
        return;
    }
    if app.live_mix.offered {
        return;
    }
    let Some((wav, log)) = app.engine.live_unfinished().into_iter().next() else {
        app.live_mix.offered = true;
        return;
    };
    let mut choice = None;
    let mut dismiss = false;
    let mut open = true;
    let failed = app.live_mix.failed.as_ref().filter(|f| f.0 == log).map(|f| f.1.clone());
    crate::windows::floating(ctx, "Recover Live Recording")
        .open(&mut open)
        .collapsible(false)
        .resizable(false)
        .anchor(egui::Align2::CENTER_CENTER, egui::vec2(0.0, -40.0))
        .show(ctx, |ui| {
            ui.label(format!("A live mix recording from an earlier run was not finished: {wav}."));
            ui.label("Recover it: its files are completed (nothing is deleted), then it can be built into an arrangement.");
            if let Some(why) = &failed {
                ui.label(format!("It could not be recovered: {why}. Dismiss forgets it (its files, if any, stay)."));
            }
            ui.separator();
            ui.horizontal(|ui| {
                if ui.button("Recover and Build Arrangement").clicked() {
                    choice = Some(true);
                }
                if ui.button("Recover Files Only").clicked() {
                    choice = Some(false);
                }
                if ui.button("Dismiss").on_hover_text("Forget it; any files stay as they are").clicked() {
                    dismiss = true;
                }
                if ui.button("Later").clicked() {
                    app.live_mix.offered = true;
                }
            });
        });
    if !open {
        app.live_mix.offered = true;
    }
    if dismiss {
        app.engine.live_dismiss(&log);
        app.live_mix.failed = None;
        return;
    }
    if let Some(build) = choice {
        match app.run("decks.recover_recording", serde_json::json!({"log": log})) {
            Ok(_) => {
                app.ui.status = format!("Live recording recovered: {wav}");
                if build {
                    app.build_live_mix(&log);
                }
            }
            Err(e) => {
                app.ui.status = format!("Could not recover the live recording: {e}");
                app.live_mix.failed = Some((log, e));
            }
        }
    }
}

impl SoundApp {
    /// Carries out a `decks.record` start or stop.
    pub(crate) fn live_record_request(&mut self, req: LiveRecordRequest) {
        match req {
            LiveRecordRequest::Start { wav, log, started } => {
                let Some(p) = &self.player else {
                    self.engine.live_rec_failed("no audio engine".into());
                    return;
                };
                let tracks = self.engine.live_rec_tracks();
                let samples = self.engine.live_rec_samples();
                let plan = soundcraft_playback::LivePlan {
                    wav: (&wav).into(),
                    log: (&log).into(),
                    started,
                    tracks,
                    samples,
                    flush: std::time::Duration::from_secs(1),
                };
                match p.start_live_recording(plan, self.engine.session().sample_rate.hz()) {
                    Ok(rec) => {
                        // A file of that name appeared meanwhile: it records under the next free name.
                        let (w, l) = (rec.wav.to_string_lossy().into_owned(), rec.log.to_string_lossy().into_owned());
                        if w != wav || l != log {
                            self.engine.live_rec_moved(w, l);
                        }
                        self.ui.status = format!("Recording the live mix to {}", rec.wav.display());
                        self.live_mix.rec = Some(rec);
                    }
                    Err(e) => {
                        self.engine.live_rec_failed(e.clone());
                        self.ui.status = format!("The live mix could not be recorded: {e}");
                    }
                }
            }
            LiveRecordRequest::Stop { .. } => self.finish_live_mix(),
        }
    }

    /// Stops a live-mix recording under way and finishes its files (the app is quitting): no
    /// question asked, the files are kept and it is no longer listed as under way.
    pub fn finish_live_recording(&mut self) {
        if let Some(rec) = &mut self.live_mix.rec {
            rec.request_stop();
        }
        self.finish_live_mix();
        self.live_mix.prompt = None;
    }

    /// Stops the recording (its files finished) and does what was asked with it.
    fn finish_live_mix(&mut self) {
        let Some(rec) = self.live_mix.rec.take() else { return };
        let r = rec.finish();
        let (wav, log) = (r.wav.to_string_lossy().into_owned(), r.log.to_string_lossy().into_owned());
        let seconds = r.frames as f64 / f64::from(r.rate.max(1));
        let lost = (r.lost_audio > 0).then(|| format!(" ({} ms lost to a slow disk)", r.lost_audio.saturating_mul(1000) / u64::from(r.rate.max(1))));
        let then = self.engine.live_rec_finished(wav.clone(), log.clone(), seconds, r.error.clone());
        self.ui.status = match &r.error {
            Some(e) => format!("Live mix recorded with a problem: {e}. Files: {wav} and its .djlive.jsonl"),
            None => format!("Live mix recorded ({}): {wav} and its .djlive.jsonl{}", clock(seconds), lost.unwrap_or_default()),
        };
        match then {
            AfterRecording::Ask => self.live_mix.prompt = Some((wav, log)),
            AfterRecording::Build => self.build_live_mix(&log),
            AfterRecording::Keep => {}
        }
    }

    /// Builds the recording `log` into a new session, asking to save the open one first.
    pub(crate) fn build_live_mix(&mut self, log: &str) {
        let params = serde_json::json!({"log": log, "replace": true});
        if let Err(e) = crate::dialogs::run_or_ask(self, "decks.build_arrangement", params) {
            self.ui.status = format!("Build Arrangement failed: {e}");
        }
    }

    /// Once a frame: the tracks loaded since go into the log, and how it goes into the engine.
    pub(crate) fn sync_live_mix(&mut self) {
        let Some(rec) = &self.live_mix.rec else { return };
        for t in self.engine.live_rec_tracks() {
            rec.note_track(t);
        }
        for x in self.engine.live_rec_samples() {
            rec.note_sample(x);
        }
        let trouble = rec.trouble();
        self.engine.live_rec_status(rec.seconds(), rec.lost_ms(), trouble.clone());
        if let Some(t) = trouble {
            self.ui.status = format!("Live mix recording: {t}");
        }
        if rec.ended() {
            // The audio engine was replaced (a device change): the recording ends there.
            self.finish_live_mix();
        }
    }
}

/// `m:ss` (or `h:mm:ss`).
pub fn clock(seconds: f64) -> String {
    let s = seconds.max(0.0) as u64;
    if s >= 3_600 { format!("{}:{:02}:{:02}", s / 3_600, s / 60 % 60, s % 60) } else { format!("{}:{:02}", s / 60, s % 60) }
}
