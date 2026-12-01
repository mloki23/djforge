//! Beat FX: the live decks' Beat FX unit as an insert ([`crate::beat_fx::BeatFx`]), timed by the
//! host's tempo and bar position. A live mix built into an arrangement automates it (on, effect,
//! beats, depth), so the effects sound in the arrangement as they did on the decks: on a deck
//! track after its DJ Channel, with the crossfader's gain (`xfade`) after the effect as on the
//! mixer; on the master track before its limiter.

use crate::beat_fx::{BEATS, BeatFx, DEFAULT_DEPTH, FxKind};
use crate::params::{Params, choice, lin, param_plumbing, toggle};
use crate::util::{frames_in, sane_sr};
use crate::{Category, ParamInfo, Plugin, PluginInfo, Transport, Unit};

const EFFECTS: &[&str] = &["Echo", "Reverb", "Delay", "Flanger", "Phaser", "Filter", "Roll", "Trans", "Spiral", "Noise"];
const BEAT_NAMES: &[&str] = &["1/8", "1/4", "1/2", "3/4", "1", "2", "4", "8", "16"];

static BEAT_FX_PARAMS: [ParamInfo; 5] = [
    toggle("on", "On", false),
    choice("effect", "Effect", EFFECTS, 0),
    choice("beats", "Beats", BEAT_NAMES, 4),
    lin("depth", "Level/Depth", 0.0, 1.0, DEFAULT_DEPTH, Unit::None),
    lin("xfade", "Crossfader", 0.0, 1.0, 1.0, Unit::None),
];

pub static BEAT_FX_INFO: PluginInfo = PluginInfo {
    id: "beat_fx",
    name: "Beat FX",
    short_name: "BeatFX",
    category: Category::Delay,
    params: &BEAT_FX_PARAMS,
    is_instrument: false,
    audiosuite: false,
};

/// The index of `beats` among the `beats` parameter's choices (the nearest).
pub fn beats_choice(beats: f64) -> usize {
    BEATS.iter().enumerate().min_by(|a, b| (a.1 / beats).ln().abs().total_cmp(&(b.1 / beats).ln().abs())).map_or(4, |(i, _)| i)
}

/// The Beat FX insert (see the module docs). `xfade` is a gain (0..=1), ramped over each block.
/// Its unit is built by `prepare` (unprepared, it passes the audio through).
pub struct BeatFxPlugin {
    p: Params,
    fx: Option<BeatFx>,
    gain: f32,
}

impl Default for BeatFxPlugin {
    fn default() -> Self {
        Self::new()
    }
}

impl BeatFxPlugin {
    pub fn new() -> Self {
        let p = Params::new(&BEAT_FX_PARAMS);
        let gain = p.v(4);
        Self { p, fx: None, gain }
    }

    fn update(&mut self) {
        let Some(fx) = self.fx.as_mut() else { return };
        fx.set_kind(FxKind::from_index(self.p.choice(1)).unwrap_or_default());
        fx.set_beats(BEATS.get(self.p.choice(2)).copied().unwrap_or(1.0));
        fx.set_depth(self.p.v(3));
        fx.set_on(self.p.on(0));
    }
}

impl Plugin for BeatFxPlugin {
    param_plumbing!(BEAT_FX_INFO);

    fn prepare(&mut self, sample_rate: f32, max_block: usize, _channels: usize) {
        self.fx = Some(BeatFx::new(sane_sr(sample_rate), max_block));
        self.update();
        self.gain = self.p.v(4);
    }

    fn reset(&mut self) {
        if let Some(fx) = self.fx.as_mut() {
            fx.reset();
        }
        self.gain = self.p.v(4);
    }

    fn set_transport(&mut self, t: &Transport) {
        if let Some(fx) = self.fx.as_mut() {
            fx.set_tempo(t.tempo, Some(t.quarters));
        }
    }

    fn process(&mut self, io: &mut [Vec<f32>], frames: usize) {
        let n = frames_in(io, frames, 2);
        if let Some(fx) = self.fx.as_mut() {
            fx.process(io, n);
        }
        let (g0, g1) = (self.gain, self.p.v(4).clamp(0.0, 1.0));
        if g0 != 1.0 || g1 != 1.0 {
            for c in io.iter_mut().take(2) {
                for (i, x) in c.iter_mut().take(n).enumerate() {
                    *x *= g0 + (g1 - g0) * (i + 1) as f32 / n.max(1) as f32;
                }
            }
        }
        self.gain = g1;
    }

    fn tail_samples(&self) -> usize {
        self.fx.as_ref().map_or(0, BeatFx::tail_frames)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use super::*;

    #[test]
    fn it_echoes_at_the_hosts_tempo_and_its_crossfader_follows() {
        let mut p = BeatFxPlugin::new();
        p.prepare(48_000.0, 512, 2);
        for (id, v) in [("effect", 0.0), ("beats", 4.0), ("depth", 1.0), ("on", 1.0)] {
            assert!(p.set_param(id, v));
        }
        assert_eq!(p.param("beats"), Some(4.0));
        // 100 bpm: a beat is 28 800 frames.
        let t = Transport { playing: true, tempo: 100.0, quarters: 0.0, ..Transport::default() };
        let mut out = Vec::new();
        for k in 0..120 {
            p.set_transport(&t);
            let mut io = vec![vec![0.0f32; 512]; 2];
            if k == 0 {
                io[0][10] = 1.0;
                io[1][10] = 1.0;
            }
            p.process(&mut io, 512);
            out.extend_from_slice(&io[0]);
        }
        let peak = (1_000..40_000).max_by(|a, b| out[*a].abs().total_cmp(&out[*b].abs())).unwrap();
        assert_eq!(peak, 10 + 28_800);
        p.set_param("xfade", 0.0);
        let mut io = vec![vec![0.5f32; 512]; 2];
        p.process(&mut io, 512);
        let mut io = vec![vec![0.5f32; 512]; 2];
        p.process(&mut io, 512);
        assert!(io[0].iter().all(|v| v.abs() < 1e-6), "the crossfader closed");
        assert_eq!((beats_choice(0.75), beats_choice(16.0), beats_choice(3.0)), (3, 8, 6));
    }

    #[test]
    fn a_tail_silenced_by_its_depth_never_comes_back_in_an_arrangement() {
        let mut p = BeatFxPlugin::new();
        p.prepare(48_000.0, 512, 2);
        let t = Transport { playing: true, tempo: 120.0, ..Transport::default() };
        let block = |p: &mut BeatFxPlugin, x: f32| {
            p.set_transport(&t);
            let mut io = vec![vec![x; 512]; 2];
            p.process(&mut io, 512);
            io[0].iter().fold(0.0f32, |m, v| m.max(v.abs()))
        };
        p.set_param("depth", 1.0);
        p.set_param("on", 1.0);
        block(&mut p, 0.5);
        p.set_param("on", 0.0);
        p.set_param("depth", 0.0);
        for _ in 0..2_000 {
            block(&mut p, 0.0);
        }
        p.set_param("depth", 1.0);
        p.set_param("on", 1.0);
        let ghost = (0..400).map(|_| block(&mut p, 0.0)).fold(0.0f32, f32::max);
        assert!(ghost < 1e-6, "{ghost}");
    }
}
