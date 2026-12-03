//! Processing: `LockForProcess`, `UnlockForProcess`, `Reset`, `GetLatency` and `APOProcess`.

use core::{ffi::c_void, ptr};
use std::sync::atomic::Ordering;

use windows::Win32::{
    Foundation::{E_INVALIDARG, E_POINTER, S_OK},
    Media::Audio::Apo::{
        APO_CONNECTION_DESCRIPTOR, APO_CONNECTION_PROPERTY, APOERR_ALREADY_UNLOCKED,
        APOERR_APO_LOCKED, APOERR_INVALID_CONNECTION_FORMAT, APOERR_INVALID_OUTPUT_MAXFRAMECOUNT,
        APOERR_NOT_INITIALIZED, APOERR_NUM_CONNECTIONS_INVALID, BUFFER_INVALID, BUFFER_SILENT,
        BUFFER_VALID,
    },
};
use windows_core::{HRESULT, Interface};

use voice_box_shared::dsp::{AudioProcessor, ProcessingChain, target_latency_hns};

use crate::{
    chain_updates::ChainUpdates,
    com::{
        ApoCom,
        formats::{
            formats_match, is_processable, log_connection_format, read_format, sample_format,
        },
        object_from,
        session::ProcessingSession,
    },
    etw::{self, apo_log},
    memory::Resident,
};

pub unsafe extern "system" fn reset(this: *mut c_void) -> HRESULT {
    let object = unsafe { &*object_from(this) };
    object.reset_requested.store(true, Ordering::Relaxed);
    S_OK
}

pub unsafe extern "system" fn get_latency(this: *mut c_void, latency: *mut i64) -> HRESULT {
    if latency.is_null() {
        return E_POINTER;
    }
    let object = unsafe { &*object_from(this) };
    let control = object.control();
    // The engine expects a fixed graph-latency snapshot after LockForProcess.
    unsafe {
        *latency = if object.processing.is_accepting() {
            control.locked_latency_hns
        } else if control.supports_effects {
            control
                .sample_rate
                .map_or(0, |rate| target_latency_hns(rate, &object.config.load()))
        } else {
            0
        }
    };
    S_OK
}

pub unsafe extern "system" fn lock_for_process(
    this: *mut c_void,
    input_count: u32,
    inputs: *const *const APO_CONNECTION_DESCRIPTOR,
    output_count: u32,
    outputs: *const *const APO_CONNECTION_DESCRIPTOR,
) -> HRESULT {
    let object = unsafe { &*object_from(this) };
    let fail = |reason: &str, result: HRESULT| {
        apo_log!(
            etw::level::ERROR,
            etw::keyword::APO_CONFIG,
            "LockForProcess failed instance={object:p} inputs={input_count} outputs={output_count} reason={reason} result=0x{:08x}",
            result.0 as u32
        );
        result
    };
    if !object.control().initialized {
        return fail("not initialized", APOERR_NOT_INITIALIZED);
    }
    if input_count != 1 || output_count != 1 {
        return fail(
            "connection count must be 1 input and 1 output",
            APOERR_NUM_CONNECTIONS_INVALID,
        );
    }
    if inputs.is_null()
        || outputs.is_null()
        || unsafe { (*inputs).is_null() || (*outputs).is_null() }
    {
        return fail("null connection descriptor", E_POINTER);
    }
    let input_format = unsafe { (**inputs).pFormat.as_ref() };
    let output_format = unsafe { (**outputs).pFormat.as_ref() };
    let Some(input_format) = input_format else {
        return fail("null input media type", E_POINTER);
    };
    let Some(output_format) = output_format else {
        return fail("null output media type", E_POINTER);
    };
    let max_input_frames = unsafe { (**inputs).u32MaxFrameCount };
    let max_output_frames = unsafe { (**outputs).u32MaxFrameCount };
    let input_format = match unsafe { read_format(input_format.as_raw()) } {
        Ok(format) => format,
        Err(result) => {
            return fail("cannot read input format", result);
        }
    };
    let output_format = match unsafe { read_format(output_format.as_raw()) } {
        Ok(format) => format,
        Err(result) => {
            return fail("cannot read output format", result);
        }
    };
    log_connection_format("LockForProcess input", &input_format);
    log_connection_format("LockForProcess output", &output_format);
    if !is_processable(&input_format) || !formats_match(&input_format, &output_format) {
        return fail(
            "unsupported or mismatched input/output format",
            APOERR_INVALID_CONNECTION_FORMAT,
        );
    }
    let mut control = object.control();
    if control.discovery_only {
        return fail("discovery-only instance", APOERR_NOT_INITIALIZED);
    }
    if object.processing.is_accepting() {
        return fail("already locked", APOERR_APO_LOCKED);
    }
    let sample_format = sample_format(&input_format)
        .expect("UNREACHABLE: validated format should have a supported sample format");
    let sample_rate = f64::from(input_format.fFramesPerSecond);
    let frame_bytes = input_format.dwSamplesPerFrame as usize * sample_format.bytes();
    if max_output_frames < max_input_frames {
        return fail(
            "output buffer cannot hold maximum input frames",
            APOERR_INVALID_OUTPUT_MAXFRAMECOUNT,
        );
    }
    if max_input_frames == 0
        || (max_output_frames as usize)
            .checked_mul(frame_bytes)
            .is_none_or(|bytes| bytes > isize::MAX as usize)
    {
        return fail("invalid connection buffer capacity", E_INVALIDARG);
    }
    let Some(access) = object.processing.try_control() else {
        return fail("previous processing pass still active", APOERR_APO_LOCKED);
    };
    let resident_pages = if control.resident_pages.is_none() {
        match crate::memory::image_ranges().and_then(|mut ranges| {
            ranges.push((object as *const ApoCom as usize, size_of::<ApoCom>()));
            crate::memory::LockedPages::new(ranges)
        }) {
            Ok(pages) => Some(pages),
            Err(error) => {
                return fail(
                    "cannot query or lock processing code and control data",
                    error.code(),
                );
            }
        }
    } else {
        None
    };
    let config = object.config.load();
    let channels = input_format.dwSamplesPerFrame as usize;
    let chain = if control.supports_effects {
        match Resident::new(|| {
            Ok(ProcessingChain::new(
                sample_rate,
                channels,
                dfn3_rs::Model::embedded(),
                &config,
            ))
        }) {
            Ok(chain) => Some(chain),
            Err(error) => return fail("cannot allocate or lock DSP chain", error.code()),
        }
    } else {
        None
    };
    let dsp = match Resident::new(|| {
        Ok(AudioProcessor::new(
            sample_format,
            channels,
            sample_rate,
            chain,
        ))
    }) {
        Ok(dsp) => dsp,
        Err(error) => {
            return fail("cannot allocate or lock DSP processor", error.code());
        }
    };
    let (worker_session, updates) = if control.supports_effects && control.config_watcher.is_some()
    {
        match ChainUpdates::new(config.clone(), sample_rate, channels) {
            Ok((writer, reader)) => (Some(writer), Some(reader)),
            Err(error) => return fail("cannot allocate or lock DSP update slot", error.code()),
        }
    } else {
        (None, None)
    };
    let injection = if control.supports_effects
        && let Some(name) = control.soundboard_name.clone()
    {
        match crate::injection::Injection::start(name, sample_rate, max_input_frames as usize) {
            Ok(injection) => Some(injection),
            Err(error) => {
                apo_log!(
                    etw::level::WARNING,
                    etw::keyword::LIFECYCLE,
                    "Soundboard unavailable: {error:#}"
                );
                None
            }
        }
    } else {
        None
    };
    let session = ProcessingSession::new(dsp, updates, injection, max_input_frames);
    if let Some(pages) = resident_pages {
        control.resident_pages = Some(pages);
    }
    control.injection_stop = session.cancellation();
    control.sample_rate = Some(sample_rate);
    control.locked_latency_hns = if control.supports_effects {
        target_latency_hns(sample_rate, &config)
    } else {
        0
    };
    control.input_channels = input_format.dwSamplesPerFrame;
    object.process_calls.store(0, Ordering::Relaxed);
    object.processed_frames.store(0, Ordering::Relaxed);
    object.reset_requested.store(false, Ordering::Relaxed);
    access.install(session);
    if let Some(watcher) = &control.config_watcher {
        watcher.set_session(worker_session);
    }
    apo_log!(
        etw::level::INFO,
        etw::keyword::APO_CONFIG,
        "LockForProcess completed instance={object:p} input_max_frames={} output_max_frames={} channels={} frame_bytes={frame_bytes} denoise={} locked_latency_hns={}",
        max_input_frames,
        max_output_frames,
        input_format.dwSamplesPerFrame,
        control.supports_effects && config.denoising_enabled(),
        control.locked_latency_hns,
    );
    S_OK
}

pub unsafe extern "system" fn unlock_for_process(this: *mut c_void) -> HRESULT {
    let object = unsafe { &*object_from(this) };
    let mut control = object.control();
    if !object.processing.deactivate() {
        return APOERR_ALREADY_UNLOCKED;
    }
    if let Some(stop) = control.injection_stop.take() {
        stop.store(true, Ordering::Relaxed);
    }
    if let Some(watcher) = &control.config_watcher {
        watcher.set_session(None);
    }
    // Never wait for a callback: retain its session until the next lock or drop.
    if let Some(access) = object.processing.try_control() {
        access.clear();
    }
    apo_log!(
        etw::level::INFO,
        etw::keyword::APO_CONFIG,
        "UnlockForProcess completed instance={object:p} process_calls={} processed_frames={}",
        object.process_calls.load(Ordering::Relaxed),
        object.processed_frames.load(Ordering::Relaxed)
    );
    S_OK
}

// Real-time boundary: no logging, allocation, waits, COM calls, or syscalls.
pub unsafe extern "system" fn process(
    this: *mut c_void,
    input_count: u32,
    inputs: *const *const APO_CONNECTION_PROPERTY,
    output_count: u32,
    outputs: *mut *mut APO_CONNECTION_PROPERTY,
) {
    let object = unsafe { &*object_from(this) };
    object.process_calls.fetch_add(1, Ordering::Relaxed);
    if input_count != 1 || output_count != 1 || inputs.is_null() || outputs.is_null() {
        return;
    }
    let input = unsafe { *inputs };
    let output = unsafe { *outputs };
    if input.is_null() || output.is_null() {
        return;
    }
    // The engine may reuse the connection property as well as the audio buffer
    // for an in-place APO. Preserve input metadata before changing the output.
    let input = unsafe { *input };
    let output = unsafe { &mut *output };
    output.u32ValidFrameCount = 0;
    output.u32BufferFlags = BUFFER_INVALID;
    let Some(mut session) = object.processing.try_process() else {
        return;
    };
    let Some(bytes) = session.buffer_bytes(input.u32ValidFrameCount) else {
        return;
    };
    if output.pBuffer == 0 {
        return;
    }
    // LockForProcess validated capacity; the session bounded the frame count.
    let destination = output.pBuffer as *mut u8;
    if input.u32BufferFlags == BUFFER_VALID {
        if input.pBuffer == 0 {
            return;
        }
        let source = input.pBuffer as *const u8;
        if source != destination {
            unsafe { ptr::copy(source, destination, bytes) };
        }
    } else if input.u32BufferFlags == BUFFER_SILENT {
        let silence = session.silence_byte();
        unsafe { ptr::write_bytes(destination, silence, bytes) };
    } else {
        return;
    }
    let reset = object.reset_requested.swap(false, Ordering::Relaxed);
    let buffer = unsafe { core::slice::from_raw_parts_mut(destination, bytes) };
    let effects_processed = session.process(buffer, reset);
    let mut output_flags = input.u32BufferFlags;
    if effects_processed {
        // The DSP materializes every frame, including startup padding and mute.
        // Keep these packets valid even when all samples are zero: legacy capture
        // clients can stop recording when initial packets are BUFFER_SILENT.
        // Silent input can also yield audio while the model's buffers drain.
        output_flags = BUFFER_VALID;
    }
    output.u32ValidFrameCount = input.u32ValidFrameCount;
    output.u32BufferFlags = output_flags;
    object
        .processed_frames
        .fetch_add(input.u32ValidFrameCount as u64, Ordering::Relaxed);
}

/// `CalcInputFrames` and `CalcOutputFrames`: in-place processing keeps the frame count.
pub unsafe extern "system" fn calc_frames(_: *mut c_void, frames: u32) -> u32 {
    frames
}
