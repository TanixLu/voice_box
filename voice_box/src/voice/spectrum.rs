//! Post-EQ window exchange between the playback worker and the spectrum display.

use std::{
    sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering},
    time::{Duration, Instant},
};

use realfft::{RealFftPlanner, RealToComplex, num_complex::Complex32};

pub const REFRESH: Duration = Duration::from_millis(33);
const FLOOR_DB: f32 = -120.0;

pub(super) struct Exchange {
    channels: usize,
    requested: AtomicBool,
    ready_revision: AtomicUsize,
    samples: Box<[AtomicU32]>,
}

impl Exchange {
    pub(super) fn new(channels: usize, sample_rate: u32) -> Self {
        // At 48 kHz use 4096 frames; keep comparable windows at other rates.
        let target_frames = f64::from(sample_rate) * 4096.0 / 48_000.0;
        let frames = 1 << target_frames.log2().round() as usize;
        Self {
            channels,
            requested: AtomicBool::new(false),
            ready_revision: AtomicUsize::new(0),
            samples: (0..frames * channels).map(|_| AtomicU32::new(0)).collect(),
        }
    }
}

pub(super) struct Capture<'a> {
    exchange: &'a Exchange,
    history: Vec<f32>,
    cursor: usize,
    written: usize,
    revision: usize,
    last_request: Option<Instant>,
}

impl<'a> Capture<'a> {
    pub(super) fn new(exchange: &'a Exchange) -> Self {
        Self {
            exchange,
            history: vec![0.0; exchange.samples.len()],
            cursor: 0,
            written: 0,
            revision: 0,
            last_request: None,
        }
    }

    pub(super) fn set_revision(&mut self, revision: usize) {
        if self.revision != revision {
            self.revision = revision;
            self.cursor = 0;
            self.written = 0;
            self.last_request = None;
        }
    }

    pub(super) fn requested(&mut self) -> bool {
        let now = Instant::now();
        if self.exchange.requested.load(Ordering::Relaxed) {
            self.last_request = Some(now);
        }
        // Keep an overlapping window while the editor is polling. A hidden
        // or minimized window eventually stops collecting even without a UI pass.
        if self
            .last_request
            .is_some_and(|request| now.duration_since(request) <= REFRESH * 3)
        {
            true
        } else {
            self.cursor = 0;
            self.written = 0;
            false
        }
    }

    pub(super) fn push(&mut self, frame: &[f32]) {
        debug_assert_eq!(frame.len(), self.exchange.channels);
        let end = self.cursor + frame.len();
        self.history[self.cursor..end].copy_from_slice(frame);
        self.cursor = if end == self.history.len() { 0 } else { end };
        self.written = (self.written + frame.len()).min(self.history.len());
    }

    pub(super) fn publish(&self) {
        if self.written < self.history.len()
            || self.exchange.ready_revision.load(Ordering::Acquire) != 0
            || !self.exchange.requested.swap(false, Ordering::Relaxed)
        {
            return;
        }
        let ordered = self.history[self.cursor..]
            .iter()
            .chain(&self.history[..self.cursor]);
        for (slot, &sample) in self.exchange.samples.iter().zip(ordered) {
            slot.store(sample.to_bits(), Ordering::Relaxed);
        }
        // The UI holds ownership of the completed snapshot until it clears this.
        self.exchange
            .ready_revision
            .store(self.revision, Ordering::Release);
    }
}

pub(super) struct Analyzer {
    fft: std::sync::Arc<dyn RealToComplex<f32>>,
    input: Vec<f32>,
    output: Vec<Complex32>,
    scratch: Vec<Complex32>,
    window: Vec<f32>,
    samples: Vec<f32>,
    peak_power: Vec<f32>,
    levels: Vec<f32>,
    revision: usize,
    last_poll: Option<Instant>,
    last_frame: Option<Instant>,
}

impl Analyzer {
    pub(super) fn new(exchange: &Exchange) -> Self {
        let frames = exchange.samples.len() / exchange.channels;
        let fft = RealFftPlanner::new().plan_fft_forward(frames);
        let mut window: Vec<_> = (0..frames)
            .map(|index| 0.5 - 0.5 * (std::f32::consts::TAU * index as f32 / frames as f32).cos())
            .collect();
        // A full-scale bin-centered sine reads 0 dBFS before display tilt.
        let scale = 2.0 / window.iter().sum::<f32>();
        for value in &mut window {
            *value *= scale;
        }
        let bins = frames / 2 + 1;
        Self {
            input: fft.make_input_vec(),
            output: fft.make_output_vec(),
            scratch: fft.make_scratch_vec(),
            fft,
            window,
            samples: vec![0.0; exchange.samples.len()],
            peak_power: vec![0.0; bins],
            levels: vec![FLOOR_DB; bins],
            revision: 0,
            last_poll: None,
            last_frame: None,
        }
    }

    pub(super) fn levels(&mut self, exchange: &Exchange, revision: usize) -> Option<&[f32]> {
        if revision != self.revision {
            self.revision = revision;
            self.levels.fill(FLOOR_DB);
            self.last_poll = None;
            self.last_frame = None;
        }
        let now = Instant::now();
        if self
            .last_poll
            .is_none_or(|last| now.duration_since(last) >= REFRESH)
        {
            self.last_poll = Some(now);
            let ready = exchange.ready_revision.load(Ordering::Acquire);
            if ready != 0 {
                if ready == revision {
                    for (sample, slot) in self.samples.iter_mut().zip(&exchange.samples) {
                        *sample = f32::from_bits(slot.load(Ordering::Relaxed));
                    }
                }
                exchange.ready_revision.store(0, Ordering::Release);
            }
            exchange.requested.store(true, Ordering::Relaxed);
            if ready == revision {
                self.analyze(exchange.channels, now);
            }
        }
        self.last_frame.map(|_| self.levels.as_slice())
    }

    fn analyze(&mut self, channels: usize, now: Instant) {
        self.peak_power.fill(0.0);
        let nyquist = self.output.len() - 1;
        for channel in 0..channels {
            for ((input, frame), window) in self
                .input
                .iter_mut()
                .zip(self.samples.chunks_exact(channels))
                .zip(&self.window)
            {
                *input = voice_box_shared::dsp::finite_sample(frame[channel]) * window;
            }
            self.fft
                .process_with_scratch(&mut self.input, &mut self.output, &mut self.scratch)
                .expect("fixed FFT buffers match the plan");
            for (index, (peak, sample)) in self.peak_power.iter_mut().zip(&self.output).enumerate()
            {
                let power = sample.norm_sqr();
                let power = if index == 0 || index == nyquist {
                    power * 0.25
                } else {
                    power
                };
                *peak = peak.max(power);
            }
        }
        let previous = self.last_frame.replace(now);
        let elapsed = previous.map_or(0.0, |previous| now.duration_since(previous).as_secs_f32());
        for (level, power) in self.levels.iter_mut().zip(&self.peak_power) {
            let target = 10.0 * power.clamp(1e-12, 1e12).log10();
            if previous.is_none() {
                *level = target;
            } else {
                let time = if target > *level { 0.035 } else { 0.24 };
                let weight = -(-elapsed / time).exp_m1();
                *level += (target - *level) * weight;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn right_only_and_opposite_phase_match_the_same_dbfs_level() {
        let exchange = Exchange::new(2, 48_000);
        let mut analyzer = Analyzer::new(&exchange);
        let mut capture = Capture::new(&exchange);
        let frames = exchange.samples.len() / 2;
        let bin = 80;
        for (revision, left_gain) in [(1, 0.0), (2, -1.0)] {
            capture.set_revision(revision);
            assert!(analyzer.levels(&exchange, revision).is_none());
            assert!(capture.requested());
            // Wrap the history to verify that the snapshot is chronological.
            for frame in 0..frames + 217 {
                let phase = std::f32::consts::TAU * bin as f32 * frame as f32 / frames as f32;
                let right = 0.5 * phase.sin();
                capture.push(&[left_gain * right, right]);
            }
            capture.publish();
            analyzer.last_poll = None;
            let levels = analyzer.levels(&exchange, revision).unwrap();
            assert!((levels[bin] - 20.0 * 0.5_f32.log10()).abs() < 0.02);
            assert!(levels[bin + 3] < -80.0);
        }
    }
}
