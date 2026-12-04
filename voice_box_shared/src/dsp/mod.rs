//! Serial DSP processing and zero-point handoff between prepared chains.

mod chain;
mod channel;
#[cfg(target_arch = "x86_64")]
mod denormals;
mod enhancement;
mod eq;
mod limiter;
mod ramp;
mod rate_matcher;
mod resampler;
mod sample;

pub use self::{
    chain::{ParameterTargets, ProcessingChain, target_latency_hns},
    eq::{EqResponse, eq_effective_frequency},
    rate_matcher::RateMatcher,
    resampler::{RandomAccessResampler, StreamingResampler},
    sample::{SampleFormat, finite_sample},
};

#[cfg(target_arch = "x86_64")]
use self::denormals::DenormalGuard;
use self::ramp::Ramp;
use crate::pcm_transport::PcmFrame;
use std::{f64::consts::PI, mem, ops::DerefMut};

pub const MIN_SAMPLE_RATE: f64 = 8_000.0;
pub const MAX_SAMPLE_RATE: f64 = 192_000.0;
pub const MAX_CHANNELS: usize = 32;

const PARAMETER_RAMP_SECONDS: f64 = 0.020;
const SWITCH_FADE_SECONDS: f64 = 0.010;

#[derive(Clone, Copy)]
enum Phase {
    Warmup,
    FadeOut(usize),
    FadeIn(usize),
}

struct Transition<C> {
    phase: Phase,
    // Holds the incoming chain before handoff, then the outgoing chain.
    other: C,
}

/// Owns the active chain and advances the switch on the sample clock. The
/// caller prepares new chains and takes ownership of completed retirements.
pub struct AudioProcessor<C> {
    format: SampleFormat,
    frame_bytes: usize,
    current: Option<C>,
    transition: Option<Transition<C>>,
    retired: Option<C>,
    fade: Vec<f32>,
}

impl<C: DerefMut<Target = ProcessingChain>> AudioProcessor<C> {
    pub fn new(
        format: SampleFormat,
        channels: usize,
        sample_rate: f64,
        current: Option<C>,
    ) -> Self {
        debug_assert!((1..=MAX_CHANNELS).contains(&channels));
        debug_assert!((MIN_SAMPLE_RATE..=MAX_SAMPLE_RATE).contains(&sample_rate));
        let fade = if current.is_some() {
            let frames = (sample_rate * SWITCH_FADE_SECONDS).ceil() as usize;
            (0..=frames)
                .map(|frame| (0.5 - 0.5 * (PI * frame as f64 / frames as f64).cos()) as f32)
                .collect()
        } else {
            Vec::new()
        };
        Self {
            format,
            frame_bytes: channels * format.bytes(),
            current,
            transition: None,
            retired: None,
            fade,
        }
    }

    /// Apply parameter targets at a callback boundary with no switch in progress.
    pub fn set_targets(&mut self, targets: &ParameterTargets) {
        debug_assert!(self.transition.is_none());
        if let Some(current) = &mut self.current {
            current.set_targets(targets);
        }
    }

    /// Install an already prepared chain. The caller waits for the retired chain
    /// before offering another one.
    pub fn begin_switch(&mut self, next: C) {
        assert!(self.current.is_some() && self.transition.is_none() && self.retired.is_none());
        let phase = if next.is_ready() {
            Phase::FadeOut(1)
        } else {
            Phase::Warmup
        };
        self.transition = Some(Transition { phase, other: next });
    }

    pub fn is_switching(&self) -> bool {
        self.transition.is_some()
    }

    pub fn take_retired(&mut self) -> Option<C> {
        self.retired.take()
    }

    /// Reset both running paths at a stream discontinuity, keeping their targets.
    pub fn reset(&mut self) {
        if let Some(current) = &mut self.current {
            current.reset();
        }
        if let Some(transition) = &mut self.transition {
            if matches!(transition.phase, Phase::FadeIn(_)) {
                transition.phase = Phase::FadeIn(1);
            } else {
                transition.other.reset();
                transition.phase = if transition.other.is_ready() {
                    Phase::FadeOut(1)
                } else {
                    Phase::Warmup
                };
            }
        }
    }

    pub fn silence_byte(&self) -> u8 {
        if matches!(self.format, SampleFormat::Pcm { bytes: 1, .. }) {
            128
        } else {
            0
        }
    }

    pub fn frame_bytes(&self) -> usize {
        self.frame_bytes
    }

    pub fn is_bypassed(&self) -> bool {
        self.current.is_none()
    }

    /// Decode once, feed both paths from the same input, and encode the one
    /// audible path. Playback is host-rate and read once by the caller.
    pub fn process(&mut self, buffer: &mut [u8], playback: Option<&[PcmFrame]>) {
        self.process_buffer(buffer, playback, None, |_| {});
    }

    /// Observe a boundary in the active chain after `after_modules` enabled
    /// modules. Observations pause during a chain switch.
    pub fn process_with_tap(
        &mut self,
        buffer: &mut [u8],
        playback: Option<&[PcmFrame]>,
        after_modules: usize,
        tap: impl FnMut(&[f32]),
    ) {
        self.process_buffer(buffer, playback, Some(after_modules), tap);
    }

    fn process_buffer(
        &mut self,
        buffer: &mut [u8],
        playback: Option<&[PcmFrame]>,
        tap_at: Option<usize>,
        mut tap: impl FnMut(&[f32]),
    ) {
        if self.current.is_none() {
            return;
        }
        let tap_at = if self.transition.is_some() {
            None
        } else {
            tap_at
        };
        debug_assert!(buffer.len().is_multiple_of(self.frame_bytes));
        debug_assert!(playback.is_none_or(|sound| sound.len() == buffer.len() / self.frame_bytes));
        #[cfg(target_arch = "x86_64")]
        let _denormals = DenormalGuard::new();
        let sample_bytes = self.format.bytes();
        let channels = self.frame_bytes / sample_bytes;
        let mut samples = [0.0; MAX_CHANNELS];
        let samples = &mut samples[..channels];
        for (index, frame) in buffer.chunks_exact_mut(self.frame_bytes).enumerate() {
            for (sample, value) in frame.chunks_exact(sample_bytes).zip(samples.iter_mut()) {
                *value = self.format.decode(sample);
            }
            let playback = playback.map(|sound| sound[index]);
            self.process_frame(samples, playback, tap_at, &mut tap);
            for (sample, &value) in frame.chunks_exact_mut(sample_bytes).zip(samples.iter()) {
                self.format.encode(sample, value);
            }
        }
    }

    fn process_frame(
        &mut self,
        samples: &mut [f32],
        playback: Option<PcmFrame>,
        tap_at: Option<usize>,
        tap: &mut impl FnMut(&[f32]),
    ) {
        let current = self
            .current
            .as_mut()
            .expect("processing requires an active DSP chain");
        let Some(transition) = &mut self.transition else {
            current.process_frame_with_tap(samples, playback, tap_at, tap);
            return;
        };

        let gain = match transition.phase {
            Phase::Warmup | Phase::FadeOut(_) => {
                let mut input = [0.0; MAX_CHANNELS];
                let input = &mut input[..samples.len()];
                input.copy_from_slice(samples);
                transition.other.process_frame(input, playback);
                current.process_frame(samples, playback);
                match transition.phase {
                    Phase::Warmup => {
                        if transition.other.is_ready() {
                            transition.phase = Phase::FadeOut(1);
                        }
                        1.0
                    }
                    Phase::FadeOut(frame) => {
                        if frame == self.fade.len() - 1 {
                            mem::swap(current, &mut transition.other);
                            transition.phase = Phase::FadeIn(1);
                            // Force exact zero even if a module overflowed this frame.
                            samples.fill(0.0);
                            return;
                        }
                        transition.phase = Phase::FadeOut(frame + 1);
                        1.0 - self.fade[frame]
                    }
                    Phase::FadeIn(_) => unreachable!(),
                }
            }
            Phase::FadeIn(frame) => {
                let ready = current.is_ready();
                current.process_frame(samples, playback);
                if !ready {
                    // A host reset can restart warmup after the handoff.
                    samples.fill(0.0);
                    return;
                }
                if frame == self.fade.len() - 1 {
                    self.retired = self.transition.take().map(|transition| transition.other);
                } else {
                    transition.phase = Phase::FadeIn(frame + 1);
                }
                self.fade[frame]
            }
        };
        for sample in samples {
            *sample *= gain;
        }
    }
}
