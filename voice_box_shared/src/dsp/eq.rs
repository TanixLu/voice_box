//! A state-variable EQ with trapezoidal integration and per-frame control ramps.

use std::f64::consts::PI;

use super::{Ramp, finite_sample};
use crate::apo_config::EqMode;

pub(super) struct Eq {
    mode: EqMode,
    sample_rate: f64,
    frequency: Ramp,
    damping: Ramp,
    boost: Ramp,
    state: Vec<[f64; 2]>,
}

impl Eq {
    pub(super) fn new(
        mode: EqMode,
        sample_rate: f64,
        channels: usize,
        ramp_frames: usize,
        frequency_hz: u16,
        gain_db: i8,
        q_hundredths: u16,
    ) -> Self {
        let [frequency, damping, boost] =
            Self::coefficients(mode, sample_rate, frequency_hz, gain_db, q_hundredths);
        Self {
            mode,
            sample_rate,
            frequency: Ramp::new(frequency, ramp_frames),
            damping: Ramp::new(damping, ramp_frames),
            boost: Ramp::new(boost, ramp_frames),
            state: vec![[0.0; 2]; channels],
        }
    }

    fn coefficients(
        mode: EqMode,
        sample_rate: f64,
        frequency_hz: u16,
        gain_db: i8,
        q_hundredths: u16,
    ) -> [f32; 3] {
        let frequency = f64::from(frequency_hz).min(0.475 * sample_rate);
        let conductance = (PI * frequency / sample_rate).tan();
        let q = f64::from(q_hundredths) / 100.0;
        let (damping, boost) = match mode {
            EqMode::Bell => {
                // RBJ peaking response: unity plus a scaled band-pass.
                let amplitude = 10.0_f64.powf(f64::from(gain_db) / 40.0);
                (1.0 / (amplitude * q), (amplitude - 1.0 / amplitude) / q)
            }
            EqMode::HighPass => (1.0 / q, 0.0),
        };
        [conductance as f32, damping as f32, boost as f32]
    }

    pub(super) fn set_targets(&mut self, frequency_hz: u16, gain_db: i8, q_hundredths: u16) {
        let [frequency, damping, boost] = Self::coefficients(
            self.mode,
            self.sample_rate,
            frequency_hz,
            gain_db,
            q_hundredths,
        );
        self.frequency.set_target(frequency);
        self.damping.set_target(damping);
        self.boost.set_target(boost);
    }

    pub(super) fn reset(&mut self) {
        self.frequency.finish();
        self.damping.finish();
        self.boost.finish();
        self.state.fill([0.0; 2]);
    }

    pub(super) fn process_frame(&mut self, samples: &mut [f32]) {
        let g = f64::from(self.frequency.next());
        let damping = f64::from(self.damping.next());
        let boost = f64::from(self.boost.next());
        let feedback = g + damping;
        let denominator = 1.0 / (1.0 + g * feedback);
        for (sample, [band_history, low_history]) in samples.iter_mut().zip(&mut self.state) {
            let input = f64::from(finite_sample(*sample));
            let high = (input - feedback * *band_history - *low_history) * denominator;
            let band = g * high + *band_history;
            let low = g * band + *low_history;
            *band_history = g * high + band;
            *low_history = g * band + low;
            *sample = match self.mode {
                EqMode::Bell => (input + boost * band) as f32,
                EqMode::HighPass => high as f32,
            };
        }
    }
}
