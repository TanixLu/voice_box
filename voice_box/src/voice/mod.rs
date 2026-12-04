//! The voice tab: a cancellable test recording, played back once as recorded or
//! looped through the APO's processing chain, which follows config edits live.

mod spectrum;

use std::{
    slice,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
};

use voice_box_shared::{
    apo_config::{ApoConfig, Effect, ProcessingChange},
    dsp::{
        AudioProcessor, MAX_CHANNELS, MAX_SAMPLE_RATE, MIN_SAMPLE_RATE, ParameterTargets,
        ProcessingChain, SampleFormat,
    },
};

pub use spectrum::REFRESH as SPECTRUM_REFRESH;
use spectrum::{Analyzer, Capture, Exchange};

use crate::{
    audio::{Recording, microphone, playback},
    embedded,
    i18n::Text,
    task::{Task, Wake},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Activity {
    Recording,
    PlayingOriginal,
    PlayingProcessed,
}

pub struct VoicePreview {
    wake: Wake,
    /// The running activity; it yields the new recording, if it made one.
    task: Option<(Activity, Task<Option<Recording>>)>,
    recording: Option<Arc<Recording>>,
    settings: Arc<Mutex<PreviewSettings>>,
    spectrum: Option<PreviewSpectrum>,
}

#[derive(Default)]
struct PreviewSettings {
    config: ApoConfig,
    tap: Option<SpectrumTap>,
    revision: usize,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct SpectrumTap {
    card: usize,
    after_modules: usize,
}

struct PreviewSpectrum {
    exchange: Arc<Exchange>,
    analyzer: Option<Analyzer>,
}

impl VoicePreview {
    pub fn new(wake: Wake) -> Self {
        Self {
            wake,
            task: None,
            recording: None,
            settings: Arc::default(),
            spectrum: None,
        }
    }
    pub fn busy(&self) -> bool {
        self.task.is_some()
    }
    pub fn activity(&self) -> Option<Activity> {
        self.task.as_ref().map(|(activity, _)| *activity)
    }
    /// The device is still being opened or the audio prepared.
    pub fn starting(&self) -> bool {
        self.task
            .as_ref()
            .is_some_and(|(_, task)| task.started_at().is_none())
    }
    pub fn has_recording(&self) -> bool {
        self.recording.is_some()
    }
    pub fn recording_sample_rate(&self) -> Option<u32> {
        self.recording
            .as_ref()
            .map(|recording| recording.sample_rate)
    }
    pub fn recording_duration_secs(&self) -> Option<f64> {
        self.recording
            .as_ref()
            .map(|recording| recording.duration_secs())
    }
    pub fn stopping(&self) -> bool {
        self.task
            .as_ref()
            .is_some_and(|(_, task)| task.cancelling())
    }
    pub fn recording_elapsed_secs(&self) -> Option<f64> {
        match &self.task {
            Some((Activity::Recording, task)) => {
                task.started_at().map(|at| at.elapsed().as_secs_f64())
            }
            _ => None,
        }
    }
    pub fn playback_progress_secs(&self) -> Option<(f64, f64)> {
        let (activity, task) = self.task.as_ref()?;
        let elapsed_secs = task.started_at()?.elapsed().as_secs_f64();
        let duration_secs = self.recording_duration_secs()?;
        match activity {
            Activity::Recording => None,
            Activity::PlayingOriginal => Some((elapsed_secs.min(duration_secs), duration_secs)),
            Activity::PlayingProcessed => Some((elapsed_secs % duration_secs, duration_secs)),
        }
    }
    pub fn stop(&self) {
        if let Some((_, task)) = &self.task {
            task.cancel();
        }
    }
    /// Applies `config` to processed playback from its next buffer on.
    pub fn set_config(&self, config: &ApoConfig, spectrum_card: Option<usize>) {
        let mut live = lock(&self.settings);
        let tap = spectrum_card.and_then(|card| {
            let effects = config.effects.get(..=card)?;
            matches!(effects[card].effect, Effect::Eq { .. }).then(|| SpectrumTap {
                card,
                after_modules: effects.iter().filter(|effect| effect.enabled).count(),
            })
        });
        let changed = live.config != *config;
        if live.tap != tap
            || (tap.is_some()
                && changed
                && live.config.processing_change(config) == ProcessingChange::Rebuild)
        {
            live.tap = tap;
            live.revision = live.revision.wrapping_add(1).max(1);
        }
        if changed {
            live.config.clone_from(config);
        }
    }

    pub fn spectrum(&mut self) -> Option<&[f32]> {
        let revision = {
            let live = lock(&self.settings);
            live.tap?;
            live.revision
        };
        let spectrum = self.spectrum.as_mut()?;
        let analyzer = spectrum
            .analyzer
            .get_or_insert_with(|| Analyzer::new(&spectrum.exchange));
        analyzer.levels(&spectrum.exchange, revision)
    }

    pub fn record(&mut self, device_id: String) {
        if self.busy() {
            return;
        }
        let task =
            Task::spawn_cancellable("VoiceBoxRecording", &self.wake, move |stop, started| {
                microphone::capture(&device_id, stop, started).map(Some)
            });
        self.task = Some((Activity::Recording, task));
    }

    /// Plays the recording once, or loops it processed with the live config.
    pub fn play(&mut self, processed: bool) {
        let Some(recording) = self.recording.clone() else {
            return;
        };
        if self.busy() {
            return;
        }
        let settings = Arc::clone(&self.settings);
        let exchange = processed.then(|| {
            Arc::new(Exchange::new(
                usize::from(recording.channels),
                recording.sample_rate,
            ))
        });
        self.spectrum = exchange.clone().map(|exchange| PreviewSpectrum {
            exchange,
            analyzer: None,
        });
        let task = Task::spawn_cancellable("VoiceBoxPreview", &self.wake, move |stop, started| {
            if let Some(exchange) = exchange {
                playback::play(
                    &recording,
                    process_loop(&recording, &settings, &exchange)?,
                    stop,
                    started,
                )?;
            } else {
                playback::play(
                    &recording,
                    playback::once(&recording.samples),
                    stop,
                    started,
                )?;
            }
            Ok(None)
        });
        let activity = if processed {
            Activity::PlayingProcessed
        } else {
            Activity::PlayingOriginal
        };
        self.task = Some((activity, task));
    }

    /// Returns the result of an activity once it finishes.
    pub fn poll(&mut self) -> Option<anyhow::Result<()>> {
        let result = self.task.as_mut()?.1.poll()?;
        self.task = None;
        self.spectrum = None;
        Some(result.map(|recording| {
            if let Some(recording) = recording {
                tracing::info!(
                    duration_secs = recording.duration_secs(),
                    sample_rate = recording.sample_rate,
                    channels = recording.channels,
                    "Microphone recording completed"
                );
                self.recording = Some(Arc::new(recording));
            }
        }))
    }
}

/// Endlessly fills buffers with the recording run through the APO's processing
/// chain. This app worker may prepare and reclaim chains directly.
fn process_loop<'a>(
    recording: &'a Recording,
    settings: &'a Mutex<PreviewSettings>,
    exchange: &'a Exchange,
) -> anyhow::Result<impl FnMut(&mut [f32]) -> usize + 'a> {
    let channels = usize::from(recording.channels);
    let sample_rate = f64::from(recording.sample_rate);
    anyhow::ensure!(
        (1..=MAX_CHANNELS).contains(&channels)
            && (MIN_SAMPLE_RATE..=MAX_SAMPLE_RATE).contains(&sample_rate),
        Text::ProcessPreviewFailed
    );
    let prepare = move |target: &ApoConfig| {
        Box::new(ProcessingChain::new(
            sample_rate,
            channels,
            embedded::denoiser_model(),
            target,
        ))
    };
    let mut submitted = lock(settings).config.clone();
    let mut processor = AudioProcessor::new(
        SampleFormat::Float32,
        channels,
        sample_rate,
        Some(prepare(&submitted)),
    );
    let mut source = recording.samples.iter().copied().cycle();
    let mut capture = Capture::new(exchange);
    Ok(move |buffer: &mut [f32]| {
        buffer.fill_with(|| source.next().unwrap_or_default());
        let mut tap = None;
        if !processor.is_switching() {
            let target = {
                let live = lock(settings);
                tap = live.tap.map(|tap| (tap.after_modules, live.revision));
                (live.config != submitted).then(|| live.config.clone())
            };
            if let Some(target) = target {
                match submitted.processing_change(&target) {
                    ProcessingChange::Unchanged => {}
                    ProcessingChange::UpdateParameters => {
                        processor.set_targets(&ParameterTargets::new(&target));
                    }
                    ProcessingChange::Rebuild => processor.begin_switch(prepare(&target)),
                }
                submitted = target;
            }
        }
        // The float buffer is initialized and exclusively borrowed for this call.
        let bytes = unsafe {
            slice::from_raw_parts_mut(buffer.as_mut_ptr().cast::<u8>(), size_of_val(buffer))
        };
        let tap = tap.filter(|_| !processor.is_switching());
        capture.set_revision(tap.map_or(0, |(_, revision)| revision));
        if let Some((boundary, _)) = tap
            && capture.requested()
        {
            processor.process_with_tap(bytes, None, boundary, |frame| capture.push(frame));
            capture.publish();
        } else {
            processor.process(bytes, None);
        }
        drop(processor.take_retired());
        buffer.len()
    })
}

fn lock(config: &Mutex<PreviewSettings>) -> MutexGuard<'_, PreviewSettings> {
    config.lock().unwrap_or_else(PoisonError::into_inner)
}
