//! A channel-linked sample-peak limiter with zero lookahead.

use super::{Ramp, finite_sample};

const RELEASE_SECONDS: f64 = 0.080;

pub(super) struct Limiter {
    ceiling: Ramp,
    release_coefficient: f32,
    gain: f32,
}

impl Limiter {
    pub(super) fn new(sample_rate: f64, ramp_frames: usize, ceiling_db: i8) -> Self {
        let release_coefficient = -(-1.0 / (sample_rate * RELEASE_SECONDS)).exp_m1() as f32;
        Self {
            ceiling: Ramp::new(Self::ceiling_gain(ceiling_db), ramp_frames),
            release_coefficient,
            gain: 1.0,
        }
    }

    fn ceiling_gain(ceiling_db: i8) -> f32 {
        10.0_f32.powf(f32::from(ceiling_db) / 20.0)
    }

    pub(super) fn set_ceiling(&mut self, ceiling_db: i8) {
        self.ceiling.set_target(Self::ceiling_gain(ceiling_db));
    }

    pub(super) fn reset(&mut self) {
        self.ceiling.finish();
        self.gain = 1.0;
    }

    pub(super) fn process_frame(&mut self, samples: &mut [f32]) {
        let mut peak = 0.0_f32;
        for sample in samples.iter_mut() {
            *sample = finite_sample(*sample);
            peak = peak.max(sample.abs());
        }
        let ceiling = self.ceiling.next();
        let recovered = self.gain + (1.0 - self.gain) * self.release_coefficient;
        self.gain = recovered.min(ceiling / peak.max(ceiling));
        for sample in samples {
            *sample = (*sample * self.gain).clamp(-ceiling, ceiling);
        }
    }
}
