//! Cascaded trapezoidal state-variable filters with per-frame control ramps.

use std::f64::consts::{PI, SQRT_2};

use super::{Ramp, finite_sample};
use crate::apo_config::{EqBand, EqBandKind, EqSettings};

pub(super) struct Eq {
    sample_rate: f64,
    bands: [BandFilter; EqBandKind::ALL.len()],
}

impl Eq {
    pub(super) fn new(
        settings: EqSettings,
        sample_rate: f64,
        channels: usize,
        ramp_frames: usize,
    ) -> Self {
        Self {
            sample_rate,
            bands: std::array::from_fn(|index| {
                let band = settings.bands[index];
                let coefficients = Coefficients::new(EqBandKind::ALL[index], band, sample_rate);
                BandFilter {
                    coefficients: coefficients.0.map(|value| Ramp::new(value, ramp_frames)),
                    wet: Ramp::new(f32::from(band.enabled), ramp_frames),
                    asleep: !band.enabled,
                    state: vec![[0.0; 2]; channels],
                }
            }),
        }
    }

    pub(super) fn set_targets(&mut self, settings: EqSettings) {
        for ((filter, band), kind) in self
            .bands
            .iter_mut()
            .zip(settings.bands)
            .zip(EqBandKind::ALL)
        {
            let coefficients = Coefficients::new(kind, band, self.sample_rate);
            filter.set_target(coefficients, band.enabled);
        }
    }

    pub(super) fn reset(&mut self) {
        for band in &mut self.bands {
            for coefficient in &mut band.coefficients {
                coefficient.finish();
            }
            band.wet.finish();
            band.state.fill([0.0; 2]);
        }
    }

    pub(super) fn process_frame(&mut self, samples: &mut [f32]) {
        for band in &mut self.bands {
            band.process_frame(samples);
        }
    }
}

struct BandFilter {
    coefficients: [Ramp; 5],
    wet: Ramp,
    asleep: bool,
    state: Vec<[f64; 2]>,
}

impl BandFilter {
    fn set_target(&mut self, coefficients: Coefficients, enabled: bool) {
        for (ramp, value) in self.coefficients.iter_mut().zip(coefficients.0) {
            if self.asleep {
                ramp.reset(value);
            } else {
                ramp.set_target(value);
            }
        }
        if self.asleep && enabled {
            self.state.fill([0.0; 2]);
        }
        self.wet.set_target(f32::from(enabled));
    }

    fn process_frame(&mut self, samples: &mut [f32]) {
        let wet = f64::from(self.wet.next());
        self.asleep = wet == 0.0;
        if self.asleep {
            return;
        }

        let [g, damping, dry_mix, band_mix, low_mix] = self
            .coefficients
            .each_mut()
            .map(|ramp| f64::from(ramp.next()));
        let feedback = g + damping;
        let denominator = 1.0 / (1.0 + g * feedback);
        for (sample, [band_history, low_history]) in samples.iter_mut().zip(&mut self.state) {
            let input = f64::from(finite_sample(*sample));
            let high = (input - feedback * *band_history - *low_history) * denominator;
            let band = g * high + *band_history;
            let low = g * band + *low_history;
            *band_history = g * high + band;
            *low_history = g * band + low;

            let filtered = dry_mix * input + band_mix * band + low_mix * low;
            *sample = (input + wet * (filtered - input)) as f32;
        }
    }
}

/// Warped conductance, damping, and the input/band-pass/low-pass output mix.
#[derive(Clone, Copy)]
struct Coefficients([f32; 5]);

impl Coefficients {
    fn new(kind: EqBandKind, band: EqBand, sample_rate: f64) -> Self {
        let frequency = eq_effective_frequency(band.frequency_hz, sample_rate);
        let g = (PI * frequency / sample_rate).tan();
        let damping = 100.0 / f64::from(band.q_hundredths);
        let amplitude = 10.0_f64.powf(f64::from(band.gain_tenths_db) / 400.0);
        let power = amplitude * amplitude;
        let values = match kind {
            EqBandKind::LowCut => [g, SQRT_2, 1.0, -SQRT_2, -1.0],
            EqBandKind::LowShelf => [
                g / amplitude.sqrt(),
                damping,
                1.0,
                damping * (amplitude - 1.0),
                power - 1.0,
            ],
            EqBandKind::Bell => [
                g,
                damping / amplitude,
                1.0,
                damping * (amplitude - 1.0 / amplitude),
                0.0,
            ],
            EqBandKind::HighShelf => [
                g * amplitude.sqrt(),
                damping,
                power,
                damping * (1.0 - amplitude) * amplitude,
                1.0 - power,
            ],
            EqBandKind::HighCut => [g, SQRT_2, 0.0, 0.0, 1.0],
        };
        Self(values.map(|value| value as f32))
    }

    fn magnitude_db(self, warped_frequency: f64) -> f64 {
        let [g, damping, dry_mix, band_mix, low_mix] = self.0.map(f64::from);
        let ratio = warped_frequency / g;
        let real = 1.0 - ratio * ratio;
        let imaginary = damping * ratio;
        // Evaluate the same SVF output mix at the bilinear-mapped frequency.
        let numerator = (dry_mix * real + low_mix).hypot(dry_mix * imaginary + band_mix * ratio);
        let magnitude = numerator / real.hypot(imaginary);
        20.0 * magnitude.max(1e-15).log10()
    }
}

pub fn eq_effective_frequency(frequency_hz: u16, sample_rate: f64) -> f64 {
    f64::from(frequency_hz).min(0.475 * sample_rate)
}

/// The requested steady-state response of the same cascaded filters used by DSP.
pub struct EqResponse {
    sample_rate: f64,
    bands: [Option<Coefficients>; EqBandKind::ALL.len()],
}

impl EqResponse {
    pub fn new(settings: EqSettings, sample_rate: f64) -> Self {
        Self {
            sample_rate,
            bands: std::array::from_fn(|index| {
                let band = settings.bands[index];
                band.enabled
                    .then(|| Coefficients::new(EqBandKind::ALL[index], band, sample_rate))
            }),
        }
    }

    pub fn magnitude_db(&self, frequency: f64) -> f64 {
        let warped = self.warped_frequency(frequency);
        self.bands
            .iter()
            .flatten()
            .map(|band| band.magnitude_db(warped))
            .sum()
    }

    pub fn band_magnitude_db(&self, index: usize, frequency: f64) -> f64 {
        self.bands[index].map_or(0.0, |band| {
            band.magnitude_db(self.warped_frequency(frequency))
        })
    }

    fn warped_frequency(&self, frequency: f64) -> f64 {
        (PI * frequency.clamp(0.0, self.sample_rate * 0.5) / self.sample_rate).tan()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn displayed_response_matches_filter_at_different_sample_rates() {
        let mut settings = EqSettings::FLAT;
        for (band, gain) in settings.bands.iter_mut().zip([0, 60, -30, 80, -40, -70, 0]) {
            band.enabled = true;
            band.gain_tenths_db = gain;
        }
        for rate in [16_000, 44_100, 48_000] {
            let sample_rate = f64::from(rate);
            let response = EqResponse::new(settings, sample_rate);
            for frequency in [50.0, 80.0, 320.0, 1_200.0, 3_200.0, sample_rate * 0.45] {
                let mut eq = Eq::new(settings, sample_rate, 1, rate as usize / 50);
                let mut power = 0.0;
                for frame in 0..rate {
                    let input = (2.0 * PI * frequency * f64::from(frame) / sample_rate).sin();
                    let mut samples = [input as f32];
                    eq.process_frame(&mut samples);
                    if frame >= rate / 2 {
                        power += f64::from(samples[0]).powi(2);
                    }
                }
                let measured = 10.0 * (power * 4.0 / sample_rate).log10();
                let expected = response.magnitude_db(frequency);
                assert!(
                    (measured - expected).abs() < 0.02,
                    "{sample_rate} Hz / {frequency} Hz: measured {measured}, expected {expected}"
                );
            }
        }
    }

    #[test]
    fn completed_bypass_is_exact_and_reenable_starts_with_clean_state() {
        let mut enabled = EqSettings::FLAT;
        enabled.bands[0].enabled = true;
        let ramp = 960;
        let mut eq = Eq::new(enabled, 48_000.0, 2, ramp);
        for _ in 0..ramp {
            eq.process_frame(&mut [0.7, -0.6]);
        }
        eq.set_targets(EqSettings::FLAT);
        for _ in 0..ramp - 1 {
            eq.process_frame(&mut [0.7, -0.6]);
        }
        let input = [0.4, 0.3];
        let mut frame = input;
        eq.process_frame(&mut frame);
        assert_eq!(frame, input);

        let mut fresh = Eq::new(EqSettings::FLAT, 48_000.0, 2, ramp);
        eq.set_targets(enabled);
        fresh.set_targets(enabled);
        for _ in 0..ramp {
            let mut actual = input;
            let mut expected = input;
            eq.process_frame(&mut actual);
            fresh.process_frame(&mut expected);
            assert_eq!(actual, expected);
        }
    }
}
