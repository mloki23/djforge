//! DJ Channel: a live deck's mixer channel as an insert ([`crate::dj_strip::DjStrip`]): trim,
//! the 3-band isolator EQ, the bipolar filter, then the fader's and the crossfader's gains.
//! A live mix built into an arrangement automates it, so its decks sound in the arrangement as
//! they did on the decks.

use crate::dj_strip::{DjStrip, EQ_KILL_DB, EQ_MAX_DB, FaderCurve, TRIM_DB, XfadeSide};
use crate::params::{Params, lin, param_plumbing};
use crate::util::sane_sr;
use crate::{Category, ParamInfo, Plugin, PluginInfo, Unit};

static DJ_PARAMS: [ParamInfo; 7] = [
    lin("trim", "Trim", TRIM_DB.0, TRIM_DB.1, 0.0, Unit::Db),
    lin("eq_high", "EQ HI", EQ_KILL_DB, EQ_MAX_DB, 0.0, Unit::Db),
    lin("eq_mid", "EQ MID", EQ_KILL_DB, EQ_MAX_DB, 0.0, Unit::Db),
    lin("eq_low", "EQ LOW", EQ_KILL_DB, EQ_MAX_DB, 0.0, Unit::Db),
    lin("filter", "Filter", -1.0, 1.0, 0.0, Unit::None),
    lin("fader", "Fader", 0.0, 1.0, 1.0, Unit::None),
    lin("xfade", "Crossfader", 0.0, 1.0, 1.0, Unit::None),
];

pub static DJ_CHANNEL_INFO: PluginInfo = PluginInfo {
    id: "dj_channel",
    name: "DJ Channel",
    short_name: "DJ",
    category: Category::Eq,
    params: &DJ_PARAMS,
    is_instrument: false,
    audiosuite: false,
};

/// The deck mixer's channel (see the module docs). `fader` and `xfade` are gains (0..=1).
pub struct DjChannel {
    p: Params,
    strip: DjStrip,
}

impl Default for DjChannel {
    fn default() -> Self {
        Self::new()
    }
}

impl DjChannel {
    pub fn new() -> Self {
        let mut c = Self { p: Params::new(&DJ_PARAMS), strip: DjStrip::new(48_000.0, XfadeSide::Thru) };
        c.update();
        c
    }

    fn update(&mut self) {
        let s = &mut self.strip;
        s.trim_db = self.p.v(0);
        // DjStrip's bands are low, mid, high.
        s.eq_db = [self.p.v(3), self.p.v(2), self.p.v(1)];
        s.filter = self.p.v(4);
        s.curve = FaderCurve::Linear;
        s.fader = (self.p.v(5) * self.p.v(6)).clamp(0.0, 1.0);
    }
}

impl Plugin for DjChannel {
    param_plumbing!(DJ_CHANNEL_INFO);

    fn prepare(&mut self, sample_rate: f32, _max_block: usize, _channels: usize) {
        self.strip = DjStrip::new(sane_sr(sample_rate), XfadeSide::Thru);
        self.update();
    }

    fn reset(&mut self) {
        self.strip.reset();
    }

    fn process(&mut self, io: &mut [Vec<f32>], frames: usize) {
        self.strip.process(io, frames);
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn its_gains_multiply_and_a_kill_silences_the_band() {
        let mut c = DjChannel::new();
        c.prepare(48_000.0, 512, 2);
        c.set_param("fader", 0.5);
        c.set_param("xfade", 0.5);
        let mut io = vec![vec![1.0f32; 4096]; 2];
        // The gain ramps over the first block, then holds.
        c.process(&mut io, 4096);
        let mut io = vec![vec![1.0f32; 4096]; 2];
        c.process(&mut io, 4096);
        assert!((io[0][4000] - 0.25).abs() < 1e-3, "{}", io[0][4000]);
        c.set_param("eq_low", -80.0);
        for _ in 0..4 {
            io = vec![vec![1.0f32; 4096]; 2];
            c.process(&mut io, 4096);
        }
        assert!(io[0][4000].abs() < 1e-3, "DC is in the low band: {}", io[0][4000]);
        assert_eq!(c.param("eq_low"), Some(-80.0));
    }
}
