//! A channel-linked sample-peak limiter with zero lookahead.

use super::{Ramp, finite_sample};

pub(super) struct Limiter {
    ceiling: Ramp,
    release: Ramp,
    gain: f32,
    sample_rate: f64,
}

impl Limiter {
    pub(super) fn new(
        sample_rate: f64,
        ramp_frames: usize,
        ceiling_db: i8,
        release_ms: u16,
    ) -> Self {
        let (ceiling, release) = Self::targets(sample_rate, ceiling_db, release_ms);
        Self {
            ceiling: Ramp::new(ceiling, ramp_frames),
            release: Ramp::new(release, ramp_frames),
            gain: 1.0,
            sample_rate,
        }
    }

    fn targets(sample_rate: f64, ceiling_db: i8, release_ms: u16) -> (f32, f32) {
        let ceiling = 10.0_f32.powf(f32::from(ceiling_db) / 20.0);
        let time = f64::from(release_ms) / 1_000.0;
        let release = -(-1.0 / (sample_rate * time)).exp_m1() as f32;
        (ceiling, release)
    }

    pub(super) fn set_targets(&mut self, ceiling_db: i8, release_ms: u16) {
        let (ceiling, release) = Self::targets(self.sample_rate, ceiling_db, release_ms);
        self.ceiling.set_target(ceiling);
        self.release.set_target(release);
    }

    pub(super) fn reset(&mut self) {
        self.ceiling.finish();
        self.release.finish();
        self.gain = 1.0;
    }

    pub(super) fn process_frame(&mut self, samples: &mut [f32]) {
        let mut peak = 0.0_f32;
        for sample in samples.iter_mut() {
            *sample = finite_sample(*sample);
            peak = peak.max(sample.abs());
        }
        let ceiling = self.ceiling.next();
        let release = self.release.next();
        let recovered = self.gain + (1.0 - self.gain) * release;
        self.gain = recovered.min(ceiling / peak.max(ceiling));
        for sample in samples {
            *sample = (*sample * self.gain).clamp(-ceiling, ceiling);
        }
    }
}
