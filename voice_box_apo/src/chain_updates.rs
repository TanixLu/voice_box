//! Single-slot ownership transfer between the config worker and APOProcess.

use std::{
    cell::UnsafeCell,
    mem::MaybeUninit,
    sync::{
        Arc,
        atomic::{
            AtomicU8,
            Ordering::{Acquire, Relaxed, Release},
        },
    },
};

use voice_box_shared::{
    apo_config::{ApoConfig, ProcessingChange},
    dsp::{AudioProcessor, ParameterTargets, ProcessingChain},
};

use crate::memory::{LockedAllocation, Resident};

type Chain = Resident<ProcessingChain>;
pub type SessionProcessor = AudioProcessor<Chain>;
type UpdateSlot = Arc<LockedAllocation<ChainUpdateSlot>>;

const IDLE: u8 = 0;
const READY: u8 = 1;
const RUNNING: u8 = 2;
const FINISHED: u8 = 3;

struct Update {
    targets: ParameterTargets,
    replacement: Option<Chain>,
}

struct ChainUpdateSlot {
    state: AtomicU8,
    command: UnsafeCell<MaybeUninit<Update>>,
    retired: UnsafeCell<MaybeUninit<Option<Chain>>>,
}

// One configuration worker writes commands and reads retirements. One
// exclusive ProcessGuard at a time reads commands and writes retirements.
// READY and FINISHED publish the respective payloads; no payload is used
// after its state has been handed back to the other side.
unsafe impl Sync for ChainUpdateSlot {}

impl ChainUpdateSlot {
    fn collect(&self) -> bool {
        match self.state.load(Acquire) {
            FINISHED => {
                let retired = unsafe { (*self.retired.get()).assume_init_read() };
                drop(retired);
                self.state.store(IDLE, Relaxed);
                true
            }
            IDLE => true,
            _ => false,
        }
    }

    fn publish(&self, update: Update) {
        assert_eq!(self.state.load(Relaxed), IDLE);
        unsafe { (*self.command.get()).write(update) };
        self.state.store(READY, Release);
    }
}

/// The session's only reader. An exclusive processing guard owns it in APOProcess.
pub struct ChainUpdateReader(UpdateSlot);

impl ChainUpdateReader {
    pub fn apply(&mut self, dsp: &mut SessionProcessor) {
        let slot = &self.0;
        if slot.state.load(Acquire) != READY {
            return;
        }
        let Update {
            targets,
            replacement,
        } = unsafe { (*slot.command.get()).assume_init_read() };
        slot.state.store(RUNNING, Relaxed);
        if let Some(replacement) = replacement {
            dsp.begin_switch(replacement);
        } else {
            dsp.set_targets(&targets);
            self.finish(None);
        }
    }

    pub fn finish(&mut self, retired: Option<Chain>) {
        let slot = &self.0;
        assert_eq!(slot.state.load(Relaxed), RUNNING);
        unsafe { (*slot.retired.get()).write(retired) };
        slot.state.store(FINISHED, Release);
    }
}

impl Drop for ChainUpdateSlot {
    fn drop(&mut self) {
        match *self.state.get_mut() {
            READY => unsafe { self.command.get_mut().assume_init_drop() },
            FINISHED => unsafe { self.retired.get_mut().assume_init_drop() },
            // While RUNNING, the processor owns both chains.
            _ => {}
        }
    }
}

/// The worker's view of a session. Only the worker uses the config or builds
/// replacement chains; callback code sees only the resident exchange slot.
pub struct ChainUpdates {
    slot: UpdateSlot,
    last_submitted: ApoConfig,
    sample_rate: f64,
    channels: usize,
}

impl ChainUpdates {
    pub fn new(
        initial: ApoConfig,
        sample_rate: f64,
        channels: usize,
    ) -> windows::core::Result<(Self, ChainUpdateReader)> {
        // Zero starts in IDLE. Neither MaybeUninit payload is read in IDLE.
        let slot = unsafe { LockedAllocation::new_zeroed()? };
        let reader = ChainUpdateReader(Arc::clone(&slot));
        let writer = Self {
            slot,
            last_submitted: initial,
            sample_rate,
            channels,
        };
        Ok((writer, reader))
    }

    pub fn collect(&mut self) -> bool {
        self.slot.collect()
    }

    pub fn last_submitted(&self) -> &ApoConfig {
        &self.last_submitted
    }

    pub fn submit(&mut self, target: &ApoConfig) -> windows::core::Result<()> {
        let replacement = match self.last_submitted.processing_change(target) {
            ProcessingChange::Unchanged => {
                self.last_submitted.clone_from(target);
                return Ok(());
            }
            ProcessingChange::UpdateParameters => None,
            ProcessingChange::Rebuild => Some(Resident::new(|| {
                Ok(ProcessingChain::new(
                    self.sample_rate,
                    self.channels,
                    dfn3_rs::Model::embedded(),
                    target,
                ))
            })?),
        };
        self.slot.publish(Update {
            targets: ParameterTargets::new(target),
            replacement,
        });
        self.last_submitted.clone_from(target);
        Ok(())
    }
}
