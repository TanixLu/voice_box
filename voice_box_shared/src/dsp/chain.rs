//! Allocation-free frame processing once a chain has been prepared.

use dfn3_rs::Model;

use super::{
    PARAMETER_RAMP_SECONDS, Ramp, channel::Channel, enhancement::Enhancement, eq::Eq,
    limiter::Limiter,
};
use crate::{
    apo_config::{ApoConfig, Effect, GainDb, MAX_EFFECT_CARDS},
    pcm_transport::PcmFrame,
};

/// A fixed-size snapshot of the enabled modules' parameter targets.
pub struct ParameterTargets {
    effects: [Effect; MAX_EFFECT_CARDS],
}

impl ParameterTargets {
    pub fn new(config: &ApoConfig) -> Self {
        let mut effects = [Effect::Gain { db: GainDb::new(0) }; MAX_EFFECT_CARDS];
        for (slot, effect) in effects.iter_mut().zip(config.enabled_effects()) {
            *slot = effect;
        }
        Self { effects }
    }
}

#[derive(Default)]
struct Timing {
    latency_frames: usize,
    warmup_frames: usize,
}

fn timing(effect: Effect, sample_rate: f64) -> Timing {
    match effect {
        Effect::Denoise { .. } => {
            let frames = Channel::latency_frames(sample_rate);
            Timing {
                latency_frames: frames,
                warmup_frames: frames,
            }
        }
        Effect::Gain { .. }
        | Effect::Eq { .. }
        | Effect::SoundMix { .. }
        | Effect::Limiter { .. } => Timing::default(),
    }
}

pub fn target_latency_hns(sample_rate: f64, config: &ApoConfig) -> i64 {
    let frames: usize = config
        .enabled_effects()
        .map(|effect| timing(effect, sample_rate).latency_frames)
        .sum();
    (frames as f64 / sample_rate * 10_000_000.0).ceil() as i64
}

enum Module {
    Gain(Ramp),
    Denoise(Enhancement),
    Eq(Eq),
    SoundMix(Ramp),
    Limiter(Limiter),
}

impl Module {
    fn new(effect: Effect, sample_rate: f64, channels: usize, model: Model) -> Self {
        let ramp_frames = (sample_rate * PARAMETER_RAMP_SECONDS).ceil() as usize;
        match effect {
            Effect::Gain { db } => Self::Gain(Ramp::new(db.as_f32_gain(), ramp_frames)),
            Effect::Denoise { strength } => {
                Self::Denoise(Enhancement::new(sample_rate, channels, model, strength))
            }
            Effect::Eq {
                mode,
                frequency_hz,
                gain_db,
                q_hundredths,
            } => Self::Eq(Eq::new(
                mode,
                sample_rate,
                channels,
                ramp_frames,
                frequency_hz,
                gain_db,
                q_hundredths,
            )),
            Effect::SoundMix { mute_microphone } => {
                Self::SoundMix(Ramp::new(f32::from(!mute_microphone), ramp_frames))
            }
            Effect::Limiter {
                ceiling_db,
                release_ms,
            } => Self::Limiter(Limiter::new(
                sample_rate,
                ramp_frames,
                ceiling_db,
                release_ms,
            )),
        }
    }

    fn set_target(&mut self, effect: Effect) {
        match (self, effect) {
            (Self::Gain(gain), Effect::Gain { db }) => gain.set_target(db.as_f32_gain()),
            (Self::Denoise(denoiser), Effect::Denoise { strength }) => {
                denoiser.set_strength(strength)
            }
            (
                Self::Eq(eq),
                Effect::Eq {
                    frequency_hz,
                    gain_db,
                    q_hundredths,
                    ..
                },
            ) => {
                eq.set_targets(frequency_hz, gain_db, q_hundredths);
            }
            (Self::SoundMix(gain), Effect::SoundMix { mute_microphone }) => {
                gain.set_target(f32::from(!mute_microphone));
            }
            (
                Self::Limiter(limiter),
                Effect::Limiter {
                    ceiling_db,
                    release_ms,
                },
            ) => {
                limiter.set_targets(ceiling_db, release_ms);
            }
            _ => debug_assert!(false, "parameter targets must match the prepared chain"),
        }
    }

    fn reset(&mut self) {
        match self {
            Self::Gain(gain) | Self::SoundMix(gain) => gain.finish(),
            Self::Denoise(denoiser) => denoiser.reset(),
            Self::Eq(eq) => eq.reset(),
            Self::Limiter(limiter) => limiter.reset(),
        }
    }

    fn process_frame(&mut self, samples: &mut [f32], playback: Option<PcmFrame>) {
        match self {
            Self::Gain(gain) => {
                let gain = gain.next();
                for sample in samples {
                    *sample *= gain;
                }
            }
            Self::Denoise(denoiser) => denoiser.process_frame(samples),
            Self::Eq(eq) => eq.process_frame(samples),
            Self::SoundMix(microphone) => {
                let microphone = microphone.next();
                if let Some(stereo) = playback {
                    for sample in samples.iter_mut() {
                        *sample *= microphone;
                    }
                    if samples.len() == 1 {
                        samples[0] += stereo[0] * 0.5 + stereo[1] * 0.5;
                    } else {
                        for (sample, sound) in samples.iter_mut().zip(stereo) {
                            *sample += sound;
                        }
                    }
                }
            }
            Self::Limiter(limiter) => limiter.process_frame(samples),
        }
    }
}

/// The DSP instances and their private streaming state, in processing order.
pub struct ProcessingChain {
    modules: Vec<Module>,
    warmup_frames: usize,
    warmup_remaining: usize,
}

impl ProcessingChain {
    pub fn new(sample_rate: f64, channels: usize, model: Model, config: &ApoConfig) -> Self {
        let warmup_frames = config
            .enabled_effects()
            .map(|effect| timing(effect, sample_rate).warmup_frames)
            .sum();
        Self {
            modules: config
                .enabled_effects()
                .map(|effect| Module::new(effect, sample_rate, channels, model))
                .collect(),
            warmup_frames,
            warmup_remaining: warmup_frames,
        }
    }

    pub(super) fn set_targets(&mut self, targets: &ParameterTargets) {
        for (module, effect) in self.modules.iter_mut().zip(targets.effects) {
            module.set_target(effect);
        }
    }

    pub(super) fn reset(&mut self) {
        for module in &mut self.modules {
            module.reset();
        }
        self.warmup_remaining = self.warmup_frames;
    }

    pub(super) fn is_ready(&self) -> bool {
        self.warmup_remaining == 0
    }

    pub(super) fn process_frame(&mut self, samples: &mut [f32], playback: Option<PcmFrame>) {
        for module in &mut self.modules {
            module.process_frame(samples, playback);
        }
        self.warmup_remaining = self.warmup_remaining.saturating_sub(1);
    }
}
