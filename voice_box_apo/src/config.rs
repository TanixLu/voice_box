//! Registry notifications, session configuration, and non-RT DSP preparation.

use std::{
    sync::{Arc, Mutex, MutexGuard},
    time::{Duration, Instant},
};

use windows::{
    Win32::{
        Foundation::{
            CloseHandle, DUPLICATE_SAME_ACCESS, DuplicateHandle, HANDLE, WAIT_FAILED, WAIT_OBJECT_0,
        },
        System::{
            Registry::{
                HKEY, HKEY_LOCAL_MACHINE, KEY_NOTIFY, REG_NOTIFY_CHANGE_LAST_SET, RegCloseKey,
                RegNotifyChangeKeyValue, RegOpenKeyExW,
            },
            Threading::{
                CreateEventW, GetCurrentProcess, INFINITE, SetEvent, WaitForMultipleObjects,
            },
        },
    },
    core::HSTRING,
};

use voice_box_shared::apo_config::{APO_CONFIG_KEY, ApoConfig};

use crate::{chain_updates::ChainUpdates, etw, worker};

struct Event(HANDLE);
impl Event {
    fn new(manual_reset: bool) -> windows::core::Result<Self> {
        Ok(Self(unsafe {
            CreateEventW(None, manual_reset, false, None)?
        }))
    }

    fn signal(&self) {
        unsafe {
            let _ = SetEvent(self.0);
        }
    }
}
// Owned kernel event handles may be signalled and waited from different threads.
unsafe impl Send for Event {}
unsafe impl Sync for Event {}
impl Drop for Event {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

#[derive(Default)]
struct ConfigState {
    config: ApoConfig,
    all_effects: Option<Event>,
    controllable_effects: Option<Event>,
}

#[derive(Default)]
pub struct SharedConfig(Mutex<ConfigState>);

impl SharedConfig {
    fn lock(&self) -> MutexGuard<'_, ConfigState> {
        self.0.lock().unwrap_or_else(|error| error.into_inner())
    }

    pub fn load(&self) -> ApoConfig {
        self.lock().config.clone()
    }

    fn newer_than(&self, previous: &ApoConfig) -> Option<ApoConfig> {
        let state = self.lock();
        (state.config != *previous).then(|| state.config.clone())
    }

    fn store(&self, config: ApoConfig) {
        // Subscription and its returned snapshot are serialized with notifications.
        let mut state = self.lock();
        let changed = state.config.denoising_enabled() != config.denoising_enabled();
        state.config = config;
        if changed {
            if let Some(event) = &state.all_effects {
                event.signal();
            }
            if let Some(event) = &state.controllable_effects {
                event.signal();
            }
        }
    }

    fn subscribe(&self, event: HANDLE, controllable: bool) -> windows::core::Result<bool> {
        let event = if event.0.is_null() {
            None
        } else {
            let mut duplicate = HANDLE::default();
            unsafe {
                let process = GetCurrentProcess();
                DuplicateHandle(
                    process,
                    event,
                    process,
                    &mut duplicate,
                    0,
                    false,
                    DUPLICATE_SAME_ACCESS,
                )?;
            }
            Some(Event(duplicate))
        };
        let mut state = self.lock();
        if controllable {
            state.controllable_effects = event;
        } else {
            state.all_effects = event;
        }
        Ok(state.config.denoising_enabled())
    }

    pub fn subscribe_effects_list(&self, event: HANDLE) -> windows::core::Result<bool> {
        self.subscribe(event, false)
    }

    pub fn subscribe_controllable_effects_list(
        &self,
        event: HANDLE,
    ) -> windows::core::Result<bool> {
        self.subscribe(event, true)
    }

    pub fn clear_effects_events(&self) {
        // store() holds this same lock while signalling.
        let mut state = self.lock();
        state.all_effects = None;
        state.controllable_effects = None;
    }
}

struct SessionChange {
    event: Event,
    // The outer Option indicates whether an attach or detach is pending.
    pending: Mutex<Option<Option<ChainUpdates>>>,
}

pub struct ConfigWatcher {
    stop: Arc<Event>,
    session_change: Arc<SessionChange>,
}

impl ConfigWatcher {
    pub fn start(config: Arc<SharedConfig>) -> windows::core::Result<Self> {
        if let Ok(apo_config) = ApoConfig::load() {
            config.store(apo_config);
        }
        let stop = Arc::new(Event::new(true)?);
        let changed = Event::new(false)?;
        let session_change = Arc::new(SessionChange {
            event: Event::new(false)?,
            pending: Mutex::new(None),
        });
        let worker_stop = Arc::clone(&stop);
        let worker_session_change = Arc::clone(&session_change);
        worker::spawn("VoiceBoxConfigWatcher", move || {
            run(&worker_stop, &changed, &worker_session_change, &config);
        })?;
        Ok(Self {
            stop,
            session_change,
        })
    }

    pub fn set_session(&self, session: Option<ChainUpdates>) {
        *self
            .session_change
            .pending
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = Some(session);
        self.session_change.event.signal();
    }
}

impl Drop for ConfigWatcher {
    fn drop(&mut self) {
        self.stop.signal();
        // The worker retains its state and DLL reference until it exits.
    }
}

const REGISTRY_RETRY: Duration = Duration::from_secs(2);
const COMPLETION_POLL: Duration = Duration::from_millis(10);
const PREPARATION_RETRY: Duration = Duration::from_secs(1);

struct Key(HKEY);
impl Drop for Key {
    fn drop(&mut self) {
        unsafe {
            let _ = RegCloseKey(self.0);
        }
    }
}

fn open_key() -> Option<Key> {
    let mut key = HKEY::default();
    let path = HSTRING::from(APO_CONFIG_KEY);
    unsafe { RegOpenKeyExW(HKEY_LOCAL_MACHINE, &path, None, KEY_NOTIFY, &mut key) }
        .ok()
        .ok()?;
    Some(Key(key))
}

fn run(stop: &Event, changed: &Event, session_change: &SessionChange, config: &SharedConfig) {
    let mut key = None;
    let mut registry_faulted = false;
    let mut registry_reload = Some(Instant::now());
    let mut session = None;
    let mut failed_preparation = None::<(ApoConfig, Instant)>;
    let handles = [stop.0, changed.0, session_change.event.0];
    loop {
        if registry_reload.is_some_and(|deadline| Instant::now() >= deadline) {
            // Arm before reading to cover a save racing the reload.
            key = key.or_else(open_key).filter(|key: &Key| {
                unsafe {
                    RegNotifyChangeKeyValue(
                        key.0,
                        false,
                        REG_NOTIFY_CHANGE_LAST_SET,
                        Some(changed.0),
                        true,
                    )
                }
                .is_ok()
            });
            match ApoConfig::load() {
                Ok(target) => {
                    config.store(target);
                    log_status_change(&mut registry_faulted, None);
                }
                Err(error) => log_status_change(&mut registry_faulted, Some(&error)),
            }
            registry_reload = key.is_none().then(|| Instant::now() + REGISTRY_RETRY);
        }
        if let Some(new_session) = session_change
            .pending
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .take()
        {
            session = new_session;
            failed_preparation = None;
        }

        let dsp_poll = session.as_mut().and_then(|session| {
            if !session.collect() {
                return Some(Instant::now() + COMPLETION_POLL);
            }
            let target = config.newer_than(session.last_submitted())?;
            if let Some((failed_target, deadline)) = &failed_preparation
                && *failed_target == target
                && Instant::now() < *deadline
            {
                return Some(*deadline);
            }
            match session.submit(&target) {
                Ok(()) => {
                    failed_preparation = None;
                    Some(Instant::now() + COMPLETION_POLL)
                }
                Err(error) => {
                    if failed_preparation
                        .as_ref()
                        .is_none_or(|(failed_target, _)| *failed_target != target)
                    {
                        etw::apo_log!(
                            etw::level::WARNING,
                            etw::keyword::APO_CONFIG,
                            "Could not prepare DSP chain, keeping the current chain: {error}"
                        );
                    }
                    let deadline = Instant::now() + PREPARATION_RETRY;
                    failed_preparation = Some((target, deadline));
                    Some(deadline)
                }
            }
        });

        let timeout =
            registry_reload
                .into_iter()
                .chain(dsp_poll)
                .min()
                .map_or(INFINITE, |deadline| {
                    let remaining = deadline.saturating_duration_since(Instant::now());
                    if remaining.is_zero() {
                        0
                    } else {
                        remaining.as_millis() as u32 + 1
                    }
                });
        let result = unsafe { WaitForMultipleObjects(&handles, false, timeout) };
        if result == WAIT_OBJECT_0 {
            break;
        }
        if result == WAIT_FAILED {
            let error = windows::core::Error::from_thread();
            etw::apo_log!(
                etw::level::ERROR,
                etw::keyword::APO_CONFIG,
                "APO configuration wait failed; watcher exiting: {error}"
            );
            break;
        }
        if result.0 == WAIT_OBJECT_0.0 + 1 {
            registry_reload = Some(Instant::now());
        }
    }
}

fn log_status_change(faulted: &mut bool, error: Option<&anyhow::Error>) {
    if *faulted == error.is_some() {
        return;
    }
    *faulted = error.is_some();
    if let Some(error) = error {
        etw::apo_log!(
            etw::level::WARNING,
            etw::keyword::APO_CONFIG,
            "APO configuration reload failed; keeping previous configuration: {error:#}"
        );
    } else {
        etw::apo_log!(
            etw::level::INFO,
            etw::keyword::APO_CONFIG,
            "APO configuration reload recovered"
        );
    }
}
