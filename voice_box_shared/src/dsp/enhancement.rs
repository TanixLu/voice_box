//! A host-rate denoiser with a fixed startup and processing delay.

use super::channel::Channel;
use crate::apo_config::NoiseReductionDb;
use dfn3_rs::Model;

pub(super) struct Enhancement {
    channels: Vec<Channel>,
    strength: NoiseReductionDb,
    warmup_remaining: usize,
    warmup_frames: usize,
}

impl Enhancement {
    pub(super) fn new(
        sample_rate: f64,
        channels: usize,
        model: Model,
        strength: NoiseReductionDb,
    ) -> Self {
        let mut enhancement = Self {
            channels: (0..channels)
                .map(|_| Channel::new(sample_rate, model))
                .collect(),
            strength,
            warmup_remaining: 0,
            warmup_frames: Channel::latency_frames(sample_rate),
        };
        enhancement.reset();
        enhancement
    }

    pub(super) fn reset(&mut self) {
        for channel in &mut self.channels {
            channel.reset(self.strength);
        }
        self.warmup_remaining = self.warmup_frames;
    }

    pub(super) fn set_strength(&mut self, strength: NoiseReductionDb) {
        if self.strength != strength {
            self.strength = strength;
            for channel in &mut self.channels {
                channel.set_strength(strength);
            }
        }
    }

    pub(super) fn process_frame(&mut self, samples: &mut [f32]) {
        for (sample, channel) in samples.iter_mut().zip(&mut self.channels) {
            *sample = channel.process_sample(*sample);
        }
        if self.warmup_remaining != 0 {
            self.warmup_remaining -= 1;
            samples.fill(0.0);
        }
    }
}
