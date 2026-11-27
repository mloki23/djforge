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
                let plan =
                    soundcraft_playback::LivePlan { wav: wav.into(), log: log.into(), started, tracks, flush: std::time::Duration::from_secs(1) };
                match p.start_live_recording(plan, self.engine.session().sample_rate.hz()) {
                    Ok(rec) => {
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
