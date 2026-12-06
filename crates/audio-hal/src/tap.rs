//! RAII macOS Core Audio Process Tap + Private Aggregate Device + lock-free RT IOProc.
//!
//! Architecture per tapped application:
//! 1. `CATapDescription` targeting the app's `AudioObjectID`s with `MuttedWhenTapped`
//!    so the app's direct hardware output is muted ONLY while our IOProc is actively running.
//! 2. Private `AggregateDevice` combining the target hardware output sub-device(s) (resolved
//!    live by UID — supports both single devices and stacked Multi-Device Output Group members
//!    without illegal nested aggregates!) and our tap (with drift compensation enabled).
//! 3. `kAudioDevicePropertyIOProcStreamUsage` (`INPUT` scope) disables ALL hardware input
//!    streams summed across destination sub-devices BEFORE `AudioDeviceStart`, so microphones
//!    are NEVER activated and the IOProc reads strictly from the tap input stream range.
//! 4. Lock-free, allocation-free `IOProc` running 10-band EQ + smoothed gain + soft limiter +
//!    VU metering across all 4 Core Audio buffer topologies, mirroring across stacked group
//!    member streams (including stereo->mono BT HFP downmix) while zeroing unused streams on
//!    single multi-stream devices.

use std::ffi::c_void;
use std::ptr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicPtr, AtomicU32, AtomicU64, Ordering};

use cidre::{arc, cat, cf, core_audio as ca, ns, os};
use meow_sound_dsp::{
    AtomicDenoiseParams, AtomicEqParams, AtomicGainParams, AtomicVuMeter, EQ_BAND_COUNT,
    TapDspProcessor, VoiceDenoiser, VuReading, balance_gains, denoise_strength_is_active,
    denoise_supports_sample_rate, sanitize_denoise_strength,
};
use tracing::{debug, warn};

use crate::au::{
    AppleSoundIsolationDenoiser, AuComponentId, AuEffectChain, AuInstantiation, AuSlotHandle,
    AuSlotSpec, AuSlotStatus, MAX_AU_FRAMES,
};
use crate::device::{
    AudioObjectGetPropertyData, OwnedAggregateDevice, OwnedProcessTap, PRIVATE_AGG_UID_PREFIX,
    is_meowsound_group_uid, is_meowsound_private_agg_uid, resolve_device_by_uid, stream_layout,
};
use crate::error::{HalError, K_AUDIO_HARDWARE_BAD_OBJECT_ERROR, Result};

/// `kAudioHardwareBadDeviceError` (`'!dev'`). With `'!obj'` it indicates the target device no
/// longer exists, so the IOProc cannot fire again even if `AudioDeviceDestroyIOProcID` failed.
const K_AUDIO_HARDWARE_BAD_DEVICE_ERR: i32 = u32::from_be_bytes(*b"!dev") as i32;

fn is_ioproc_detached(status: i32) -> bool {
    status == 0
        || status == K_AUDIO_HARDWARE_BAD_OBJECT_ERROR
        || status == K_AUDIO_HARDWARE_BAD_DEVICE_ERR
}

/// Raw Core Audio `AudioBuffer` C layout matching `<CoreAudioTypes/CoreAudioBaseTypes.h>`.
#[repr(C)]
struct RawAudioBuffer {
    number_channels: u32,
    data_byte_size: u32,
    data: *mut c_void,
}

/// Raw Core Audio `AudioBufferList` header (flexible array of `RawAudioBuffer`).
#[repr(C)]
struct RawAudioBufferList {
    number_buffers: u32,
    buffers: [RawAudioBuffer; 1],
}

/// Telemetry snapshot read by the engine watchdog and UI (only while popover is open).
#[derive(Debug, Clone, Copy, Default)]
pub struct TapTelemetry {
    pub heartbeat: u64,
    pub consecutive_zero_buffers: u32,
    pub unsupported_layout: bool,
    pub vu: VuReading,
}

/// Real-time voice denoiser backend owned by `IoProcContext` (allocated & dropped off-RT).
///
/// Prefers Apple's native Neural Engine `AUSoundIsolation` (`aufx/vois/appl`), which cancels
/// mouse clicks, running water, traffic, and non-stationary room noise while preserving speech,
/// and automatically falls back to pure-Rust RNNoise (`VoiceDenoiser`) if unavailable.
#[derive(Debug)]
enum RtDenoiser {
    AppleSoundIsolation(AppleSoundIsolationDenoiser),
    Rnnoise(VoiceDenoiser),
}

impl RtDenoiser {
    fn new(sample_rate_hz: f32, initial_strength: f32, staging_frames: usize) -> Self {
        if let Some(iso) = AppleSoundIsolationDenoiser::try_new(sample_rate_hz, initial_strength) {
            Self::AppleSoundIsolation(iso)
        } else {
            Self::Rnnoise(VoiceDenoiser::new(
                sample_rate_hz,
                true,
                initial_strength,
                staging_frames,
            ))
        }
    }

    #[inline]
    fn staging_buffers_mut(&mut self) -> (&mut [f32], &mut [f32]) {
        match self {
            Self::AppleSoundIsolation(d) => d.staging_buffers_mut(),
            Self::Rnnoise(d) => d.staging_buffers_mut(),
        }
    }

    #[inline]
    fn is_active_or_fading(&self, params: &AtomicDenoiseParams) -> bool {
        match self {
            Self::AppleSoundIsolation(d) => d.is_active_or_fading(params),
            Self::Rnnoise(d) => d.is_active_or_fading(params),
        }
    }

    #[inline]
    fn note_bypassed(&mut self, frames: usize) {
        match self {
            Self::AppleSoundIsolation(d) => d.note_bypassed(frames),
            Self::Rnnoise(d) => d.note_bypassed(),
        }
    }

    #[inline]
    fn process_staged_in_place(
        &mut self,
        frames: usize,
        mono_source: bool,
        params: &AtomicDenoiseParams,
    ) {
        match self {
            Self::AppleSoundIsolation(d) => d.process_staged_in_place(frames, params),
            Self::Rnnoise(d) => d.process_staged_in_place(frames, mono_source, params),
        }
    }
}

/// Shared atomic state bridging the control/UI thread and the real-time audio `IOProc`.
struct RtShared {
    params: AtomicGainParams,
    eq_params: AtomicEqParams,
    denoise_params: AtomicDenoiseParams,
    /// Control->RT lock-free mailbox for hot-installing a pre-allocated `RtDenoiser`
    /// onto an already-running tap without tearing down the Core Audio session.
    pending_denoiser: AtomicPtr<RtDenoiser>,
    /// RT->Control lock-free mailbox for retiring a disabled `RtDenoiser` so its memory/AU is
    /// reclaimed strictly off the real-time thread.
    retired_denoiser: AtomicPtr<RtDenoiser>,
    /// True when Voice Denoise is actively processing audio on the RT topology.
    denoise_live: AtomicBool,
    meter: AtomicVuMeter,
    heartbeat: AtomicU64,
    consecutive_zeros: AtomicU32,
    unsupported_layout: AtomicBool,
    /// Latched true on the RT thread as soon as ANY non-zero raw input sample arrives,
    /// regardless of effective mute/gain, so positive TCC permission evidence is never lost.
    ever_saw_nonzero_input: AtomicBool,
    /// Set true before stopping/destroying the IOProc so a late callback immediately exits.
    disarmed: AtomicBool,
}

const MAX_STACKED_OUT_BUFS: usize = 16;

/// Channel mapping role for each output buffer exposed by a stacked Multi-Device aggregate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StackedOutRole {
    MonoMix,
    StereoInterleaved,
    PlanarLeft,
    PlanarRight,
    Zero,
}

/// Owned RT context pinned on the heap for the lifetime of the `IOProc`.
struct IoProcContext {
    shared: Arc<RtShared>,
    dsp: TapDspProcessor,
    /// Optional real-time neural voice denoiser (allocated off-RT and hot-swapped lock-free).
    denoiser: Option<Box<RtDenoiser>>,
    /// Displaced denoiser waiting for `retired_denoiser` to free up so it is handed back to the
    /// control thread instead of being dropped (or leaked) on the RT thread.
    parked_denoiser: Option<Box<RtDenoiser>>,
    /// Optional real-time Audio Unit effect chain (pre-allocated on control thread).
    au_chain: Option<AuEffectChain>,
    /// First input buffer index belonging to our process tap (after any disabled hardware inputs).
    tap_input_start: usize,
    /// Number of input buffers belonging to our process tap.
    tap_input_count: usize,
    /// True when this aggregate mirrors audio across multiple stacked output sub-devices.
    is_stacked: bool,
    /// Per-output-buffer roles derived from sub-device stream layouts when `is_stacked` is true.
    stacked_buf_roles: [StackedOutRole; MAX_STACKED_OUT_BUFS],
    stacked_buf_role_count: usize,
}

type RawIoProc = unsafe extern "C" fn(
    in_device: u32,
    in_now: *const cat::AudioTimeStamp,
    in_input_data: *const RawAudioBufferList,
    in_input_time: *const cat::AudioTimeStamp,
    out_output_data: *mut RawAudioBufferList,
    in_output_time: *const cat::AudioTimeStamp,
    in_client_data: *mut c_void,
) -> os::Status;

#[link(name = "CoreAudio", kind = "framework")]
unsafe extern "C" {
    fn AudioDeviceCreateIOProcID(
        in_device: u32,
        in_proc: RawIoProc,
        in_client_data: *mut c_void,
        out_io_proc_id: *mut *mut c_void,
    ) -> i32;
    fn AudioDeviceDestroyIOProcID(in_device: u32, in_io_proc_id: *mut c_void) -> i32;
    fn AudioDeviceStart(in_device: u32, in_proc_id: *mut c_void) -> i32;
    fn AudioDeviceStop(in_device: u32, in_proc_id: *mut c_void) -> i32;
    fn AudioObjectSetPropertyData(
        in_object_id: u32,
        in_address: *const ca::PropAddr,
        in_qualifier_data_size: u32,
        in_qualifier_data: *const c_void,
        in_data_size: u32,
        in_data: *const c_void,
    ) -> i32;
}

/// Real-time audio callback: ZERO heap allocations, ZERO locks, ZERO syscalls, ZERO Obj-C.
unsafe extern "C" fn tap_io_proc(
    _in_device: u32,
    _in_now: *const cat::AudioTimeStamp,
    in_input_data: *const RawAudioBufferList,
    _in_input_time: *const cat::AudioTimeStamp,
    out_output_data: *mut RawAudioBufferList,
    _in_output_time: *const cat::AudioTimeStamp,
    in_client_data: *mut c_void,
) -> os::Status {
    if in_client_data.is_null() || out_output_data.is_null() {
        return os::Status::NO_ERR;
    }

    // SAFETY: `in_client_data` points to `IoProcContext` owned by `ProcessTapSession`,
    // which disarms, stops & confirms IOProc destruction before freeing the box. Core Audio
    // serializes invocations of a single IOProcID on one real-time thread.
    let ctx = unsafe { &mut *in_client_data.cast::<IoProcContext>() };
    if ctx.shared.disarmed.load(Ordering::Acquire) {
        return os::Status::NO_ERR;
    }
    ctx.shared.heartbeat.fetch_add(1, Ordering::Relaxed);

    // SAFETY: Read flexible `AudioBufferList` count via raw pointer and derive the buffer array
    // base from the list pointer + `offset_of!` (never borrowing the 1-element placeholder field).
    let out_count =
        unsafe { std::ptr::addr_of!((*out_output_data).number_buffers).read() } as usize;
    if out_count == 0 {
        ctx.shared.denoise_live.store(false, Ordering::Relaxed);
        return os::Status::NO_ERR;
    }
    // SAFETY: Core Audio guarantees `out_count` contiguous `RawAudioBuffer` entries at `buffers`.
    let out_bufs = unsafe {
        let base = out_output_data
            .byte_add(std::mem::offset_of!(RawAudioBufferList, buffers))
            .cast::<RawAudioBuffer>();
        std::slice::from_raw_parts_mut(base, out_count)
    };

    if in_input_data.is_null() {
        zero_all_outputs(out_bufs);
        ctx.shared.denoise_live.store(false, Ordering::Relaxed);
        return os::Status::NO_ERR;
    }

    // SAFETY: Read flexible `AudioBufferList` count via raw pointer + `offset_of!`.
    let total_in = unsafe { std::ptr::addr_of!((*in_input_data).number_buffers).read() } as usize;
    if total_in == 0 || ctx.tap_input_start >= total_in {
        zero_all_outputs(out_bufs);
        ctx.shared.denoise_live.store(false, Ordering::Relaxed);
        ctx.shared.unsupported_layout.store(true, Ordering::Relaxed);
        return os::Status::NO_ERR;
    }
    // SAFETY: Core Audio guarantees `total_in` contiguous `RawAudioBuffer` entries at `buffers`.
    let all_in_bufs = unsafe {
        let base = in_input_data
            .byte_add(std::mem::offset_of!(RawAudioBufferList, buffers))
            .cast::<RawAudioBuffer>();
        std::slice::from_raw_parts(base, total_in)
    };

    let tap_end = (ctx.tap_input_start + ctx.tap_input_count).min(total_in);
    let in_bufs = &all_in_bufs[ctx.tap_input_start..tap_end];
    let in_count = in_bufs.len();
    if in_count == 0 {
        zero_all_outputs(out_bufs);
        ctx.shared.denoise_live.store(false, Ordering::Relaxed);
        ctx.shared.unsupported_layout.store(true, Ordering::Relaxed);
        return os::Status::NO_ERR;
    }

    adopt_pending_denoiser_rt(ctx);

    let est_frames = estimate_input_frames(in_bufs);
    // Only route through the stereo effects path (Voice Denoise / Audio Unit chain) when the
    // buffer topology is explicitly mono, stereo interleaved, or 2-plane mono (preserving
    // discrete channels 3+ on multichannel dry paths and avoiding misinterpreting 2 interleaved
    // streams as planar mono).
    let in_stereo_ok = (in_count == 1 && in_bufs[0].number_channels <= 2)
        || (in_count == 2 && in_bufs.iter().all(|b| b.number_channels <= 1));
    let out_stereo_ok = ctx.is_stacked
        || (out_count == 1 && out_bufs[0].number_channels <= 2)
        || (out_count == 2
            && (out_bufs.iter().all(|b| b.number_channels <= 1)
                || (out_bufs[0].number_channels == 2 && out_bufs[1].number_channels <= 2)));
    let stereo_fx_topology_ok = in_stereo_ok && out_stereo_ok;
    let denoise_active = stereo_fx_topology_ok
        && est_frames > 0
        && ctx
            .denoiser
            .as_ref()
            .is_some_and(|d| d.is_active_or_fading(&ctx.shared.denoise_params));
    let au_active = stereo_fx_topology_ok
        && ctx
            .au_chain
            .as_ref()
            .is_some_and(AuEffectChain::has_any_enabled);

    ctx.shared.denoise_live.store(
        denoise_active && ctx.shared.denoise_params.effective_mix() > 0.0,
        Ordering::Relaxed,
    );

    let stats = if denoise_active || au_active {
        process_with_stereo_effects(ctx, in_bufs, out_bufs, denoise_active, au_active)
    } else {
        // Keep the AU chain's sample clock advancing and mark effects bypassed while using the
        // zero-overhead dry fast path so re-enabling later resets stale state cleanly.
        if let Some(ref mut d) = ctx.denoiser {
            d.note_bypassed(est_frames);
        }
        if let Some(ref mut au) = ctx.au_chain {
            au.note_bypassed_frames(est_frames);
        }
        // Normalize mixed multi-buffer interleaved input (e.g. `[2, 1]`) to its primary stream
        // so planar helpers never misread interleaved L/R samples as a single mono plane.
        let eff_in_bufs = if in_count >= 2 && !in_bufs.iter().all(|b| b.number_channels <= 1) {
            &in_bufs[..1]
        } else {
            in_bufs
        };
        let eff_in_count = eff_in_bufs.len();
        if eff_in_count == 1 && out_count == 1 {
            process_single_to_single(ctx, &eff_in_bufs[0], &mut out_bufs[0])
        } else if ctx.is_stacked && out_count >= 2 {
            // Stacked Multi-Device Output Group exposing per-member streams (including all-mono
            // BT HFP headsets, mixed stereo + mono, or planar stereo + mono): process stereo once
            // per frame and map each output buffer by its resolved member stream role.
            process_stacked_multi_stream(ctx, eff_in_bufs, out_bufs)
        } else if eff_in_count >= 2 && out_count >= 2 {
            if out_bufs.iter().all(|b| b.number_channels <= 1) {
                process_planar_to_planar(ctx, eff_in_bufs, out_bufs)
            } else if out_bufs[0].number_channels >= 2 {
                // Single non-stacked multi-stream output device: write stereo into stream 0, zero rest.
                let (first, rest) = out_bufs.split_at_mut(1);
                zero_all_outputs(rest);
                process_planar_to_interleaved(ctx, eff_in_bufs, &mut first[0])
            } else {
                zero_all_outputs(out_bufs);
                ctx.shared.unsupported_layout.store(true, Ordering::Relaxed);
                return os::Status::NO_ERR;
            }
        } else if eff_in_count == 1 && out_count >= 2 {
            if out_bufs.iter().all(|b| b.number_channels <= 1) {
                process_interleaved_to_planar(ctx, &eff_in_bufs[0], out_bufs)
            } else if out_bufs[0].number_channels >= 2 {
                // Single non-stacked multi-stream device (e.g. USB interface outs 1-2 + 3-4):
                // write strictly to stream 0 and zero secondary streams.
                let (first, rest) = out_bufs.split_at_mut(1);
                zero_all_outputs(rest);
                process_single_to_single(ctx, &eff_in_bufs[0], &mut first[0])
            } else {
                zero_all_outputs(out_bufs);
                ctx.shared.unsupported_layout.store(true, Ordering::Relaxed);
                return os::Status::NO_ERR;
            }
        } else if eff_in_count >= 2 && out_count == 1 {
            process_planar_to_interleaved(ctx, eff_in_bufs, &mut out_bufs[0])
        } else {
            zero_all_outputs(out_bufs);
            ctx.shared.unsupported_layout.store(true, Ordering::Relaxed);
            return os::Status::NO_ERR;
        }
    };

    // Run denoiser retirement after EITHER branch (so disabling Voice Denoise while an AU chain
    // remains active still retires and frees RNNoise memory off-RT). Uses a SeqCst Dekker
    // handshake with `set_denoise` so a concurrent re-enable can never leave denoise stuck off.
    if !denoise_active && !ctx.shared.denoise_params.is_enabled() {
        retire_idle_denoiser_rt(ctx);
    }

    if !stats.input_was_silent {
        ctx.shared
            .ever_saw_nonzero_input
            .store(true, Ordering::Relaxed);
    }
    ctx.shared
        .consecutive_zeros
        .store(stats.consecutive_zero_buffers, Ordering::Relaxed);
    os::Status::NO_ERR
}

/// Adopts any freshly pre-allocated denoiser posted by the control thread, lock-free and without
/// dropping or leaking a `Box` on the RT thread. A displaced denoiser goes to `retired_denoiser`;
/// should that mailbox be occupied it is parked in the context and handed over on a later callback.
fn adopt_pending_denoiser_rt(ctx: &mut IoProcContext) {
    if ctx.parked_denoiser.is_some()
        && ctx
            .shared
            .retired_denoiser
            .load(Ordering::Acquire)
            .is_null()
        && let Some(parked) = ctx.parked_denoiser.take()
    {
        let raw = Box::into_raw(parked);
        if ctx
            .shared
            .retired_denoiser
            .compare_exchange(ptr::null_mut(), raw, Ordering::SeqCst, Ordering::Acquire)
            .is_err()
        {
            // SAFETY: CAS failed so we still uniquely own `raw`.
            ctx.parked_denoiser = Some(unsafe { Box::from_raw(raw) });
        }
    }

    // Only pop `pending_denoiser` when a displaced instance is guaranteed somewhere to go.
    let can_adopt = ctx.parked_denoiser.is_none()
        && (ctx.denoiser.is_none()
            || ctx
                .shared
                .retired_denoiser
                .load(Ordering::Acquire)
                .is_null());
    if !can_adopt {
        return;
    }
    let pending_ptr = ctx
        .shared
        .pending_denoiser
        .swap(ptr::null_mut(), Ordering::AcqRel);
    if pending_ptr.is_null() {
        return;
    }
    // SAFETY: `pending_ptr` was created via `Box::into_raw` on the control thread and
    // transferred uniquely to this RT callback via `swap(null)`.
    let new_dn = unsafe { Box::from_raw(pending_ptr) };
    if let Some(old_dn) = ctx.denoiser.replace(new_dn) {
        let old_raw = Box::into_raw(old_dn);
        if ctx
            .shared
            .retired_denoiser
            .compare_exchange(
                ptr::null_mut(),
                old_raw,
                Ordering::SeqCst,
                Ordering::Acquire,
            )
            .is_err()
        {
            // SAFETY: CAS failed so we still uniquely own `old_raw`; `parked_denoiser` was
            // verified empty above.
            ctx.parked_denoiser = Some(unsafe { Box::from_raw(old_raw) });
        }
    }
}

/// Retires an idle `VoiceDenoiser` from the RT callback back to the control thread for off-RT
/// deallocation using a `SeqCst` Dekker handshake with `ProcessTapSession::set_denoise` so a
/// concurrent re-enable can never leave the callback without a denoiser.
fn retire_idle_denoiser_rt(ctx: &mut IoProcContext) {
    if let Some(done) = ctx.denoiser.take() {
        let raw = Box::into_raw(done);
        if ctx
            .shared
            .retired_denoiser
            .compare_exchange(ptr::null_mut(), raw, Ordering::SeqCst, Ordering::Acquire)
            .is_ok()
        {
            if ctx.shared.denoise_params.is_enabled() {
                let reclaimed = ctx
                    .shared
                    .retired_denoiser
                    .swap(ptr::null_mut(), Ordering::SeqCst);
                if !reclaimed.is_null() {
                    // SAFETY: We uniquely reclaimed the pointer before the control thread took it.
                    ctx.denoiser = Some(unsafe { Box::from_raw(reclaimed) });
                }
            }
        } else {
            // SAFETY: CAS failed so we still uniquely own `raw`; retry on a later callback.
            ctx.denoiser = Some(unsafe { Box::from_raw(raw) });
        }
    }
}

fn estimate_input_frames(in_bufs: &[RawAudioBuffer]) -> usize {
    if in_bufs.is_empty() {
        return 0;
    }
    if in_bufs.len() == 1 {
        let ch = in_bufs[0].number_channels.max(1) as usize;
        ((in_bufs[0].data_byte_size as usize) / std::mem::size_of::<f32>()) / ch
    } else {
        (in_bufs[0].data_byte_size as usize) / std::mem::size_of::<f32>()
    }
}

/// Unified zero-allocation RT path used whenever Voice Denoise and/or at least one hosted
/// Audio Unit slot is active.
///
/// Signal order:
/// 1. Extract stereo planar chunks (`<= MAX_AU_FRAMES`) and measure raw pre-DSP input peak for
///    accurate silence / TCC detection.
/// 2. Optional neural Voice Denoise (`VoiceDenoiser` — runs pre-gain so volume scaling never
///    affects VAD/noise estimation; uses single-channel processing for mono sources).
/// 3. Optional hosted Audio Unit effect chain (`AuEffectChain`, fail-open).
/// 4. 10-band EQ + mono/balance + perceptual gain + soft-limiter (`TapDspProcessor`) + fan-out
///    to any Core Audio output topology (interleaved, planar, or stacked Output Groups).
fn process_with_stereo_effects(
    ctx: &mut IoProcContext,
    in_bufs: &[RawAudioBuffer],
    out_bufs: &mut [RawAudioBuffer],
    denoise_active: bool,
    au_active: bool,
) -> meow_sound_dsp::processor::BufferStats {
    ctx.dsp.sync_eq(&ctx.shared.eq_params);
    zero_all_outputs(out_bufs);

    let out_count = out_bufs.len();
    let stacked = ctx.is_stacked && out_count >= 2;
    let planar_out = !stacked && out_count >= 2 && out_bufs.iter().all(|b| b.number_channels <= 1);
    let multi_stream_interleaved = !stacked && !planar_out && out_count >= 2;
    if multi_stream_interleaved && out_bufs[0].number_channels < 2 {
        ctx.shared.unsupported_layout.store(true, Ordering::Relaxed);
        return ctx.dsp.finish_buffer(0.0, 0.0, 0.0, &ctx.shared.meter);
    }

    let (in_interleaved, in_ch, in_l, in_r, total_frames) = if in_bufs.len() == 1 {
        let b = &in_bufs[0];
        if b.data.is_null() {
            return ctx.dsp.finish_buffer(0.0, 0.0, 0.0, &ctx.shared.meter);
        }
        let ch = b.number_channels.max(1) as usize;
        let len = (b.data_byte_size as usize) / std::mem::size_of::<f32>();
        // SAFETY: Core Audio supplies valid float32 PCM slice for callback lifetime.
        let slice = unsafe { std::slice::from_raw_parts(b.data.cast::<f32>(), len) };
        (Some(slice), ch, &[][..], &[][..], len / ch)
    } else {
        let l = if in_bufs[0].data.is_null() {
            &[]
        } else {
            let len = (in_bufs[0].data_byte_size as usize) / std::mem::size_of::<f32>();
            // SAFETY: Valid float32 PCM slice for channel 0.
            unsafe { std::slice::from_raw_parts(in_bufs[0].data.cast::<f32>(), len) }
        };
        let r = if in_bufs[1].data.is_null() {
            &[]
        } else {
            let len = (in_bufs[1].data_byte_size as usize) / std::mem::size_of::<f32>();
            // SAFETY: Valid float32 PCM slice for channel 1.
            unsafe { std::slice::from_raw_parts(in_bufs[1].data.cast::<f32>(), len) }
        };
        (None, 2, l, r, l.len().max(r.len()))
    };

    if !denoise_active && let Some(ref mut d) = ctx.denoiser {
        d.note_bypassed(total_frames);
    }
    if !au_active && let Some(ref mut au) = ctx.au_chain {
        au.note_bypassed_frames(total_frames);
    }

    let mono_source = in_bufs.len() == 1 && in_ch == 1;
    let target = ctx.shared.params.effective_target();
    let (balance, mono) = ctx.shared.params.load_stereo();
    let (pan_l, pan_r) = balance_gains(balance);
    let mut raw_in_peak = 0.0_f32;
    let mut left_peak = 0.0_f32;
    let mut right_peak = 0.0_f32;

    let mut offset = 0usize;
    while offset < total_frames {
        let chunk = (total_frames - offset).min(MAX_AU_FRAMES);

        // Stage directly into the active processor's owned buffers:
        // - AU-only taps stage straight into `au_chain` (zero duplicate buffers / memcpys).
        // - Denoise-only taps stage straight into `denoiser`.
        // - Combined Denoise + AU stages into `denoiser`, runs RNNoise, then feeds `au_chain`.
        if denoise_active && let Some(ref mut denoiser) = ctx.denoiser {
            {
                let (stage_l, stage_r) = denoiser.staging_buffers_mut();
                for i in 0..chunk {
                    let frame = offset + i;
                    let (rl, rr) = if let Some(inter) = in_interleaved {
                        let base = frame * in_ch;
                        let l = inter[base];
                        let r = if in_ch >= 2 { inter[base + 1] } else { l };
                        (l, r)
                    } else {
                        (
                            in_l.get(frame).copied().unwrap_or(0.0),
                            in_r.get(frame).copied().unwrap_or(0.0),
                        )
                    };
                    let cl = if rl.is_finite() { rl } else { 0.0 };
                    let cr = if rr.is_finite() { rr } else { 0.0 };
                    raw_in_peak = raw_in_peak.max(cl.abs().max(cr.abs()));
                    stage_l[i] = cl;
                    stage_r[i] = cr;
                }
            }
            denoiser.process_staged_in_place(chunk, mono_source, &ctx.shared.denoise_params);
            if au_active && let Some(ref mut au_chain) = ctx.au_chain {
                let (dn_l, dn_r) = denoiser.staging_buffers_mut();
                let (au_l, au_r) = au_chain.staging_buffers_mut();
                au_l[..chunk].copy_from_slice(&dn_l[..chunk]);
                au_r[..chunk].copy_from_slice(&dn_r[..chunk]);
                au_chain.process_staged_in_place(chunk);
            }
        } else if au_active && let Some(ref mut au_chain) = ctx.au_chain {
            {
                let (au_l, au_r) = au_chain.staging_buffers_mut();
                for i in 0..chunk {
                    let frame = offset + i;
                    let (rl, rr) = if let Some(inter) = in_interleaved {
                        let base = frame * in_ch;
                        let l = inter[base];
                        let r = if in_ch >= 2 { inter[base + 1] } else { l };
                        (l, r)
                    } else {
                        (
                            in_l.get(frame).copied().unwrap_or(0.0),
                            in_r.get(frame).copied().unwrap_or(0.0),
                        )
                    };
                    let cl = if rl.is_finite() { rl } else { 0.0 };
                    let cr = if rr.is_finite() { rr } else { 0.0 };
                    raw_in_peak = raw_in_peak.max(cl.abs().max(cr.abs()));
                    au_l[i] = cl;
                    au_r[i] = cr;
                }
            }
            au_chain.process_staged_in_place(chunk);
        } else {
            return ctx
                .dsp
                .finish_buffer(raw_in_peak, left_peak, right_peak, &ctx.shared.meter);
        }

        let (processed_l, processed_r): (&[f32], &[f32]) = if au_active
            && let Some(ref mut au_chain) = ctx.au_chain
        {
            let (l, r) = au_chain.staging_buffers_mut();
            (&l[..chunk], &r[..chunk])
        } else if let Some(ref mut denoiser) = ctx.denoiser {
            let (l, r) = denoiser.staging_buffers_mut();
            (&l[..chunk], &r[..chunk])
        } else {
            return ctx
                .dsp
                .finish_buffer(raw_in_peak, left_peak, right_peak, &ctx.shared.meter);
        };

        let matched_mono = !stacked
            && !planar_out
            && out_count == 1
            && mono_source
            && out_bufs[0].number_channels <= 1;

        for i in 0..chunk {
            let frame = offset + i;
            let gain = ctx.dsp.next_gain(target);
            let (out_l, out_r) = if matched_mono {
                let (_, mono_out) = ctx.dsp.process_sample(0, processed_l[i], gain);
                (mono_out, mono_out)
            } else {
                let (_, l, r) = ctx.dsp.process_stereo_frame(
                    processed_l[i],
                    processed_r[i],
                    gain,
                    pan_l,
                    pan_r,
                    mono,
                );
                (l, r)
            };
            left_peak = left_peak.max(out_l.abs());
            right_peak = right_peak.max(out_r.abs());

            if stacked {
                let mono_mix = f32::midpoint(out_l, out_r);
                for (buf_idx, ob) in out_bufs.iter_mut().enumerate() {
                    if ob.data.is_null() {
                        continue;
                    }
                    let out_ch = ob.number_channels.max(1) as usize;
                    let total_samples = (ob.data_byte_size as usize) / std::mem::size_of::<f32>();
                    let base = frame * out_ch;
                    if base + out_ch > total_samples {
                        continue;
                    }
                    let role = if buf_idx < ctx.stacked_buf_role_count {
                        ctx.stacked_buf_roles[buf_idx]
                    } else if out_ch == 1 {
                        StackedOutRole::MonoMix
                    } else {
                        StackedOutRole::StereoInterleaved
                    };
                    // SAFETY: `base + out_ch <= total_samples` bounds-checked above.
                    unsafe {
                        let ptr = ob.data.cast::<f32>().add(base);
                        match role {
                            StackedOutRole::MonoMix => *ptr = mono_mix,
                            StackedOutRole::PlanarLeft => *ptr = out_l,
                            StackedOutRole::PlanarRight => *ptr = out_r,
                            StackedOutRole::StereoInterleaved => {
                                if out_ch == 1 {
                                    *ptr = mono_mix;
                                } else {
                                    *ptr = out_l;
                                    *ptr.add(1) = out_r;
                                }
                            }
                            StackedOutRole::Zero => {}
                        }
                    }
                }
            } else if planar_out {
                let samples = [out_l, out_r];
                for (c, sample) in samples.iter().copied().enumerate().take(out_count.min(2)) {
                    let b = &mut out_bufs[c];
                    if !b.data.is_null() {
                        let len = (b.data_byte_size as usize) / std::mem::size_of::<f32>();
                        if frame < len {
                            // SAFETY: `frame < len` bounds-checked against `data_byte_size`.
                            unsafe {
                                *b.data.cast::<f32>().add(frame) = sample;
                            }
                        }
                    }
                }
            } else {
                let ob = &mut out_bufs[0];
                if !ob.data.is_null() {
                    let out_ch = ob.number_channels.max(1) as usize;
                    let total_samples = (ob.data_byte_size as usize) / std::mem::size_of::<f32>();
                    let base = frame * out_ch;
                    if base + out_ch <= total_samples {
                        // SAFETY: `base + out_ch <= total_samples` bounds-checked above.
                        unsafe {
                            let ptr = ob.data.cast::<f32>().add(base);
                            if out_ch == 1 {
                                *ptr = f32::midpoint(out_l, out_r);
                            } else {
                                *ptr = out_l;
                                *ptr.add(1) = out_r;
                            }
                        }
                    }
                }
            }
        }
        offset += chunk;
    }

    ctx.dsp
        .finish_buffer(raw_in_peak, left_peak, right_peak, &ctx.shared.meter)
}

/// Processes tap input (interleaved or planar) once through DSP and fans out each frame to
/// every output buffer in a stacked Multi-Device Output Group, automatically downmixing to
/// mono for 1-ch Bluetooth HFP members and writing L/R into `>= 2`-ch members.
fn process_stacked_multi_stream(
    ctx: &mut IoProcContext,
    in_bufs: &[RawAudioBuffer],
    out_bufs: &mut [RawAudioBuffer],
) -> meow_sound_dsp::processor::BufferStats {
    ctx.dsp.sync_eq(&ctx.shared.eq_params);
    zero_all_outputs(out_bufs);

    let (in_interleaved, in_ch, in_l, in_r, in_frames) = if in_bufs.len() == 1 {
        let b = &in_bufs[0];
        if b.data.is_null() {
            return ctx.dsp.finish_buffer(0.0, 0.0, 0.0, &ctx.shared.meter);
        }
        let ch = b.number_channels.max(1) as usize;
        let len = (b.data_byte_size as usize) / std::mem::size_of::<f32>();
        // SAFETY: Valid float32 PCM slice for callback lifetime.
        let slice = unsafe { std::slice::from_raw_parts(b.data.cast::<f32>(), len) };
        (Some(slice), ch, &[][..], &[][..], len / ch)
    } else {
        let l = if in_bufs[0].data.is_null() {
            &[]
        } else {
            let len = (in_bufs[0].data_byte_size as usize) / std::mem::size_of::<f32>();
            // SAFETY: Valid float32 PCM slice for channel 0.
            unsafe { std::slice::from_raw_parts(in_bufs[0].data.cast::<f32>(), len) }
        };
        let r = if in_bufs[1].data.is_null() {
            &[]
        } else {
            let len = (in_bufs[1].data_byte_size as usize) / std::mem::size_of::<f32>();
            // SAFETY: Valid float32 PCM slice for channel 1.
            unsafe { std::slice::from_raw_parts(in_bufs[1].data.cast::<f32>(), len) }
        };
        (None, 2, l, r, l.len().max(r.len()))
    };

    let target = ctx.shared.params.effective_target();
    let (balance, mono) = ctx.shared.params.load_stereo();
    let (pan_l, pan_r) = balance_gains(balance);
    let mut in_peak = 0.0_f32;
    let mut left_peak = 0.0_f32;
    let mut right_peak = 0.0_f32;

    for frame in 0..in_frames {
        let gain = ctx.dsp.next_gain(target);
        let (raw_l, raw_r) = if let Some(inter) = in_interleaved {
            let base = frame * in_ch;
            let l = inter[base];
            let r = if in_ch >= 2 { inter[base + 1] } else { l };
            (l, r)
        } else {
            (
                in_l.get(frame).copied().unwrap_or(0.0),
                in_r.get(frame).copied().unwrap_or(0.0),
            )
        };

        let (frame_in, out_l, out_r) = ctx
            .dsp
            .process_stereo_frame(raw_l, raw_r, gain, pan_l, pan_r, mono);
        in_peak = in_peak.max(frame_in);
        left_peak = left_peak.max(out_l.abs());
        right_peak = right_peak.max(out_r.abs());

        let mono_mix = f32::midpoint(out_l, out_r);
        for (buf_idx, ob) in out_bufs.iter_mut().enumerate() {
            if ob.data.is_null() {
                continue;
            }
            let out_ch = ob.number_channels.max(1) as usize;
            let total_samples = (ob.data_byte_size as usize) / std::mem::size_of::<f32>();
            let base = frame * out_ch;
            if base + out_ch > total_samples {
                continue;
            }
            let role = if buf_idx < ctx.stacked_buf_role_count {
                ctx.stacked_buf_roles[buf_idx]
            } else if out_ch == 1 {
                StackedOutRole::MonoMix
            } else {
                StackedOutRole::StereoInterleaved
            };
            // SAFETY: `base + out_ch <= total_samples` bounds-checked against `data_byte_size`.
            unsafe {
                let ptr = ob.data.cast::<f32>().add(base);
                match role {
                    StackedOutRole::MonoMix => {
                        *ptr = mono_mix;
                    }
                    StackedOutRole::PlanarLeft => {
                        *ptr = out_l;
                    }
                    StackedOutRole::PlanarRight => {
                        *ptr = out_r;
                    }
                    StackedOutRole::StereoInterleaved => {
                        if out_ch == 1 {
                            *ptr = mono_mix;
                        } else {
                            *ptr = out_l;
                            *ptr.add(1) = out_r;
                        }
                    }
                    StackedOutRole::Zero => {}
                }
            }
        }
    }

    ctx.dsp
        .finish_buffer(in_peak, left_peak, right_peak, &ctx.shared.meter)
}

fn process_single_to_single(
    ctx: &mut IoProcContext,
    in_b: &RawAudioBuffer,
    out_b: &mut RawAudioBuffer,
) -> meow_sound_dsp::processor::BufferStats {
    if in_b.data.is_null() || out_b.data.is_null() {
        zero_single_output(out_b);
        return ctx.dsp.finish_buffer(0.0, 0.0, 0.0, &ctx.shared.meter);
    }
    let in_len = (in_b.data_byte_size as usize) / std::mem::size_of::<f32>();
    let out_len = (out_b.data_byte_size as usize) / std::mem::size_of::<f32>();
    // SAFETY: Core Audio supplies properly aligned 32-bit float PCM buffers.
    let in_slice = unsafe { std::slice::from_raw_parts(in_b.data.cast::<f32>(), in_len) };
    // SAFETY: Core Audio supplies properly aligned mutable float32 output buffers.
    let out_slice = unsafe { std::slice::from_raw_parts_mut(out_b.data.cast::<f32>(), out_len) };

    let in_ch = in_b.number_channels.max(1) as usize;
    let out_ch = out_b.number_channels.max(1) as usize;
    if in_ch == out_ch {
        ctx.dsp.process_interleaved(
            in_slice,
            out_slice,
            in_ch,
            &ctx.shared.params,
            &ctx.shared.eq_params,
            &ctx.shared.meter,
        )
    } else {
        ctx.dsp.sync_eq(&ctx.shared.eq_params);
        let frames = (in_slice.len() / in_ch).min(out_slice.len() / out_ch);
        let target = ctx.shared.params.effective_target();
        let (balance, mono) = ctx.shared.params.load_stereo();
        let (pan_l, pan_r) = balance_gains(balance);
        out_slice.fill(0.0);

        let mut in_peak = 0.0_f32;
        let mut left_peak = 0.0_f32;
        let mut right_peak = 0.0_f32;

        for frame in 0..frames {
            let gain = ctx.dsp.next_gain(target);
            let in_base = frame * in_ch;
            let out_base = frame * out_ch;
            let raw_l = in_slice[in_base];
            let raw_r = if in_ch >= 2 {
                in_slice[in_base + 1]
            } else {
                raw_l
            };
            let (frame_in, out_l, out_r) = ctx
                .dsp
                .process_stereo_frame(raw_l, raw_r, gain, pan_l, pan_r, mono);
            in_peak = in_peak.max(frame_in);

            if out_ch == 1 {
                let mono = f32::midpoint(out_l, out_r);
                out_slice[out_base] = mono;
                let a = mono.abs();
                left_peak = left_peak.max(a);
                right_peak = right_peak.max(a);
            } else {
                out_slice[out_base] = out_l;
                out_slice[out_base + 1] = out_r;
                left_peak = left_peak.max(out_l.abs());
                right_peak = right_peak.max(out_r.abs());
            }
        }
        ctx.dsp
            .finish_buffer(in_peak, left_peak, right_peak, &ctx.shared.meter)
    }
}

fn process_planar_to_planar(
    ctx: &mut IoProcContext,
    in_bufs: &[RawAudioBuffer],
    out_bufs: &mut [RawAudioBuffer],
) -> meow_sound_dsp::processor::BufferStats {
    const MAX_CH: usize = 8;
    let mut in_slices: [&[f32]; MAX_CH] = [&[]; MAX_CH];
    let mut out_slices: [&mut [f32]; MAX_CH] = Default::default();
    let n_in = in_bufs.len().min(MAX_CH);
    let n_out = out_bufs.len().min(MAX_CH);

    for (i, b) in in_bufs.iter().take(n_in).enumerate() {
        if !b.data.is_null() {
            let len = (b.data_byte_size as usize) / std::mem::size_of::<f32>();
            // SAFETY: Valid float32 PCM slice for callback lifetime.
            in_slices[i] = unsafe { std::slice::from_raw_parts(b.data.cast::<f32>(), len) };
        }
    }
    for (i, b) in out_bufs.iter_mut().take(n_out).enumerate() {
        if !b.data.is_null() {
            let len = (b.data_byte_size as usize) / std::mem::size_of::<f32>();
            // SAFETY: Valid mutable float32 PCM slice for callback lifetime.
            out_slices[i] = unsafe { std::slice::from_raw_parts_mut(b.data.cast::<f32>(), len) };
        }
    }
    for b in out_bufs.iter_mut().skip(n_out) {
        zero_single_output(b);
    }

    ctx.dsp.process_planar(
        &in_slices[..n_in],
        &mut out_slices[..n_out],
        &ctx.shared.params,
        &ctx.shared.eq_params,
        &ctx.shared.meter,
    )
}

fn process_interleaved_to_planar(
    ctx: &mut IoProcContext,
    in_b: &RawAudioBuffer,
    out_bufs: &mut [RawAudioBuffer],
) -> meow_sound_dsp::processor::BufferStats {
    if in_b.data.is_null() {
        zero_all_outputs(out_bufs);
        return ctx.dsp.finish_buffer(0.0, 0.0, 0.0, &ctx.shared.meter);
    }
    ctx.dsp.sync_eq(&ctx.shared.eq_params);
    let in_ch = in_b.number_channels.max(1) as usize;
    let in_len = (in_b.data_byte_size as usize) / std::mem::size_of::<f32>();
    // SAFETY: Valid float32 PCM input slice for callback lifetime.
    let in_slice = unsafe { std::slice::from_raw_parts(in_b.data.cast::<f32>(), in_len) };
    let frames = in_len / in_ch;

    let out_active = out_bufs.len().min(2);
    for b in out_bufs.iter_mut().skip(out_active) {
        zero_single_output(b);
    }

    let target = ctx.shared.params.effective_target();
    let (balance, mono) = ctx.shared.params.load_stereo();
    let (pan_l, pan_r) = balance_gains(balance);
    let mut in_peak = 0.0_f32;
    let mut left_peak = 0.0_f32;
    let mut right_peak = 0.0_f32;

    for frame in 0..frames {
        let gain = ctx.dsp.next_gain(target);
        let base = frame * in_ch;
        let raw_l = in_slice[base];
        let raw_r = if in_ch >= 2 {
            in_slice[base + 1]
        } else {
            raw_l
        };
        let (frame_in, out_l, out_r) = ctx
            .dsp
            .process_stereo_frame(raw_l, raw_r, gain, pan_l, pan_r, mono);
        in_peak = in_peak.max(frame_in);

        let samples = [out_l, out_r];
        for (c, sample) in samples.iter().copied().enumerate().take(out_active) {
            let b = &mut out_bufs[c];
            if !b.data.is_null() {
                let len = (b.data_byte_size as usize) / std::mem::size_of::<f32>();
                if frame < len {
                    // SAFETY: `frame < len` bounds-checked against `data_byte_size`.
                    unsafe {
                        *b.data.cast::<f32>().add(frame) = sample;
                    }
                }
            }
        }
        left_peak = left_peak.max(out_l.abs());
        right_peak = right_peak.max(if out_active >= 2 {
            out_r.abs()
        } else {
            out_l.abs()
        });
    }

    ctx.dsp
        .finish_buffer(in_peak, left_peak, right_peak, &ctx.shared.meter)
}

fn process_planar_to_interleaved(
    ctx: &mut IoProcContext,
    in_bufs: &[RawAudioBuffer],
    out_b: &mut RawAudioBuffer,
) -> meow_sound_dsp::processor::BufferStats {
    if out_b.data.is_null() {
        return ctx.dsp.finish_buffer(0.0, 0.0, 0.0, &ctx.shared.meter);
    }
    ctx.dsp.sync_eq(&ctx.shared.eq_params);
    let out_ch = out_b.number_channels.max(1) as usize;
    let out_len = (out_b.data_byte_size as usize) / std::mem::size_of::<f32>();
    // SAFETY: Valid mutable float32 PCM output buffer.
    let out_slice = unsafe { std::slice::from_raw_parts_mut(out_b.data.cast::<f32>(), out_len) };
    out_slice.fill(0.0);

    let in_l = if in_bufs[0].data.is_null() {
        &[]
    } else {
        let len = (in_bufs[0].data_byte_size as usize) / std::mem::size_of::<f32>();
        // SAFETY: Valid float32 PCM slice for channel 0.
        unsafe { std::slice::from_raw_parts(in_bufs[0].data.cast::<f32>(), len) }
    };
    let is_explicit_mono = in_bufs.len() == 1;
    let in_r: &[f32] = if is_explicit_mono {
        in_l
    } else if in_bufs[1].data.is_null() {
        &[]
    } else {
        let len = (in_bufs[1].data_byte_size as usize) / std::mem::size_of::<f32>();
        // SAFETY: Valid float32 PCM slice for channel 1.
        unsafe { std::slice::from_raw_parts(in_bufs[1].data.cast::<f32>(), len) }
    };

    let frames = (out_slice.len() / out_ch).min(in_l.len().max(in_r.len()));
    let target = ctx.shared.params.effective_target();
    let (balance, mono) = ctx.shared.params.load_stereo();
    let (pan_l, pan_r) = balance_gains(balance);
    let mut in_peak = 0.0_f32;
    let mut left_peak = 0.0_f32;
    let mut right_peak = 0.0_f32;

    for frame in 0..frames {
        let gain = ctx.dsp.next_gain(target);
        let raw_l = in_l.get(frame).copied().unwrap_or(0.0);
        let raw_r = if is_explicit_mono {
            raw_l
        } else {
            in_r.get(frame).copied().unwrap_or(0.0)
        };
        let (frame_in, out_l, out_r) = ctx
            .dsp
            .process_stereo_frame(raw_l, raw_r, gain, pan_l, pan_r, mono);
        in_peak = in_peak.max(frame_in);

        let base = frame * out_ch;
        if out_ch == 1 {
            let mono = f32::midpoint(out_l, out_r);
            out_slice[base] = mono;
            let a = mono.abs();
            left_peak = left_peak.max(a);
            right_peak = right_peak.max(a);
        } else {
            out_slice[base] = out_l;
            out_slice[base + 1] = out_r;
            left_peak = left_peak.max(out_l.abs());
            right_peak = right_peak.max(out_r.abs());
        }
    }

    ctx.dsp
        .finish_buffer(in_peak, left_peak, right_peak, &ctx.shared.meter)
}

fn zero_single_output(b: &mut RawAudioBuffer) {
    if !b.data.is_null() && b.data_byte_size > 0 {
        // SAFETY: Valid output buffer range for this callback.
        unsafe {
            std::ptr::write_bytes(b.data.cast::<u8>(), 0, b.data_byte_size as usize);
        }
    }
}

fn zero_all_outputs(out_bufs: &mut [RawAudioBuffer]) {
    for b in out_bufs {
        zero_single_output(b);
    }
}

/// `kAudioStreamTerminalTypeUnknown`: what a process tap's stream reports on the aggregate, while
/// the aggregate's hardware streams carry their sub-device stream's terminal type.
const STREAM_TERMINAL_UNKNOWN: u32 = 0;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct InputStreamDesc {
    channels: u32,
    /// `kAudioStreamPropertyTerminalType`, or `None` when it could not be read.
    terminal: Option<u32>,
}

/// Input-scope `kAudioDevicePropertyStreams` object IDs of `dev`, in stream-configuration order.
fn input_stream_ids(dev: ca::Device) -> Option<Vec<u32>> {
    let addr = ca::PropSelector::DEVICE_STREAMS.addr(ca::PropScope::INPUT, ca::PropElement::MAIN);
    let size = dev.prop_size(&addr).ok()?;
    let mut ids = vec![0u32; size as usize / std::mem::size_of::<u32>()];
    if ids.is_empty() {
        return Some(ids);
    }
    let mut io_size = std::mem::size_of_val(ids.as_slice()) as u32;
    // SAFETY: `ids` provides `io_size` writable bytes of `AudioStreamID` (`u32`) storage, and Core
    // Audio reports the bytes actually written back through `io_size`.
    let status = unsafe {
        AudioObjectGetPropertyData(
            dev.0.0,
            std::ptr::addr_of!(addr),
            0,
            std::ptr::null(),
            std::ptr::addr_of_mut!(io_size),
            ids.as_mut_ptr().cast(),
        )
    };
    if status != 0 {
        return None;
    }
    ids.truncate(io_size as usize / std::mem::size_of::<u32>());
    Some(ids)
}

/// Channel count and terminal type of every input stream of `dev`, or `None` if the stream
/// configuration cannot be read. Terminal types are `None` when the stream objects cannot be
/// matched one-to-one with the configuration's buffers.
fn input_stream_descs(dev: ca::Device) -> Option<Vec<InputStreamDesc>> {
    let channels = stream_layout(dev, ca::PropScope::INPUT)?;
    let ids = input_stream_ids(dev).filter(|ids| ids.len() == channels.len());
    Some(
        channels
            .iter()
            .enumerate()
            .map(|(idx, &ch)| InputStreamDesc {
                channels: ch,
                terminal: ids.as_ref().and_then(|ids| {
                    ca::Obj(ids[idx])
                        .prop::<u32>(&ca::PropSelector::STREAM_TERMINAL_TYPE.global_addr())
                        .ok()
                }),
            })
            .collect(),
    )
}

/// Concatenated input stream descriptions of the hardware sub-devices, in aggregate order, or
/// `None` if any member's input layout cannot be read.
fn hardware_input_layout(devs: &[ca::Device]) -> Option<Vec<InputStreamDesc>> {
    let mut all = Vec::new();
    for &dev in devs {
        all.extend(input_stream_descs(dev)?);
    }
    Some(all)
}

/// Locates the tap's input streams only when the hardware input layout read right after aggregate
/// creation matches the snapshot taken before it, so a sub-device that gained or lost input
/// streams in between can never be mistaken for the tap.
fn locate_tap_input_streams_if_stable(
    hw_before: Option<&[InputStreamDesc]>,
    hw_after: Option<&[InputStreamDesc]>,
    agg_inputs: Option<&[InputStreamDesc]>,
) -> Option<(usize, usize)> {
    if hw_before? != hw_after? {
        return None;
    }
    locate_tap_input_streams(hw_before, agg_inputs)
}

/// Locates the tap's input streams `(start, count)` inside the aggregate's input stream list.
///
/// The aggregate must expose exactly the hardware sub-devices' input streams (same order and
/// channel counts) followed by at least one tap stream, no trailing stream may report a known
/// (hardware) terminal type, and the split must be provable:
/// - if no trailing stream has a channel count found among the hardware streams, channel counts
///   alone tell tap and hardware streams apart;
/// - otherwise (e.g. a stereo microphone next to the stereo tap) every hardware stream must report
///   a known terminal type mirrored by its aggregate stream, and every trailing stream the
///   unknown terminal type a tap reports.
///
/// The aggregate republishes sub-device streams as its own stream objects, so object IDs cannot
/// prove provenance. Unknown layouts and anything unproven return `None` so the caller fails
/// closed instead of risking enabling a microphone.
fn locate_tap_input_streams(
    hw_inputs: Option<&[InputStreamDesc]>,
    agg_inputs: Option<&[InputStreamDesc]>,
) -> Option<(usize, usize)> {
    let (hw, agg) = (hw_inputs?, agg_inputs?);
    if agg.len() <= hw.len() {
        return None;
    }
    let (agg_hw, agg_tap) = agg.split_at(hw.len());
    if agg_tap
        .iter()
        .any(|s| s.channels == 0 || s.terminal.is_some_and(|t| t != STREAM_TERMINAL_UNKNOWN))
        || agg_hw.iter().zip(hw).any(|(a, h)| a.channels != h.channels)
    {
        return None;
    }
    let counts_ambiguous = agg_tap
        .iter()
        .any(|t| hw.iter().any(|h| h.channels == t.channels));
    let terminals_prove_split = || {
        agg_tap
            .iter()
            .all(|t| t.terminal == Some(STREAM_TERMINAL_UNKNOWN))
            && agg_hw.iter().zip(hw).all(|(a, h)| {
                h.terminal
                    .is_some_and(|ht| ht != STREAM_TERMINAL_UNKNOWN && a.terminal == Some(ht))
            })
    };
    (!counts_ambiguous || terminals_prove_split()).then_some((hw.len(), agg_tap.len()))
}

/// `kAudioDevicePropertyIOProcStreamUsage` flags enabling only `[tap_start, tap_start + tap_count)`.
fn tap_only_stream_usage(total_streams: usize, tap_start: usize, tap_count: usize) -> Vec<u32> {
    (0..total_streams)
        .map(|idx| u32::from(idx >= tap_start && idx - tap_start < tap_count))
        .collect()
}

/// Disables all non-tap hardware input streams on the aggregate device via
/// `kAudioDevicePropertyIOProcStreamUsage` so duplex headsets/interfaces never open
/// their microphone or pollute the IOProc input buffer list.
fn configure_tap_only_input_stream_usage(
    agg_device_id: u32,
    io_proc_id: *mut c_void,
    stream_enabled: &[u32],
) -> Result<()> {
    let total_input_streams = stream_enabled.len();
    if total_input_streams == 0 {
        return Ok(());
    }
    let ptr_size = std::mem::size_of::<*mut c_void>();
    let u32_size = std::mem::size_of::<u32>();
    let header_size = ptr_size + u32_size;
    let total_size = header_size + std::mem::size_of_val(stream_enabled);
    let mut storage = vec![0u64; total_size.div_ceil(std::mem::size_of::<u64>())];
    let base_ptr = storage.as_mut_ptr().cast::<u8>();

    // SAFETY: `storage` is 8-byte aligned and sized >= `total_size` for the flexible
    // C struct `AudioHardwareIOProcStreamUsage`; all writes stay within `total_size`.
    unsafe {
        std::ptr::copy_nonoverlapping(
            (io_proc_id as usize).to_ne_bytes().as_ptr(),
            base_ptr,
            ptr_size,
        );
        std::ptr::copy_nonoverlapping(
            (total_input_streams as u32).to_ne_bytes().as_ptr(),
            base_ptr.add(ptr_size),
            u32_size,
        );
        for (idx, &enabled) in stream_enabled.iter().enumerate() {
            std::ptr::copy_nonoverlapping(
                enabled.to_ne_bytes().as_ptr(),
                base_ptr.add(header_size + idx * u32_size),
                u32_size,
            );
        }
    }

    let addr = ca::PropAddr {
        selector: ca::PropSelector(u32::from_be_bytes(*b"suse")),
        scope: ca::PropScope::INPUT,
        element: ca::PropElement::MAIN,
    };
    // SAFETY: Passes properly constructed `AudioHardwareIOProcStreamUsage` buffer of `total_size`.
    let status = unsafe {
        AudioObjectSetPropertyData(
            agg_device_id,
            std::ptr::addr_of!(addr),
            0,
            std::ptr::null(),
            total_size as u32,
            base_ptr.cast(),
        )
    };
    if status != 0 {
        return Err(HalError::from_status(
            status,
            "AudioObjectSetPropertyData(IOProcStreamUsage)",
        ));
    }
    Ok(())
}

/// Active Core Audio Process Tap session for one grouped application.
pub struct ProcessTapSession {
    app_key: String,
    /// Logical target UID (hardware device UID or MeowSound output group UID).
    output_uid: String,
    /// Concrete live hardware sub-device UIDs backing this private aggregate.
    hw_output_uids: Vec<String>,
    process_obj_ids: Vec<u32>,
    /// Ordered `(instance_id, component_id)` pairs hosted inside this tap (detects any reorder/edit).
    au_slot_identities: Vec<(u64, AuComponentId)>,
    /// Lock-free atomic handles for live bypass and parameter updates (`None` if slot failed init).
    au_handles: Vec<Option<Arc<AuSlotHandle>>>,
    /// Negotiated nominal sample rate of this tap's aggregate device (used for hot-installing denoise).
    sample_rate_hz: f32,
    /// True when this tap session currently owns (or has queued) an RNNoise `VoiceDenoiser`.
    has_denoiser: bool,
    shared: Arc<RtShared>,
    ctx_ptr: *mut IoProcContext,
    io_proc_id: *mut c_void,
    agg_device_id: u32,
    agg_device: Option<OwnedAggregateDevice>,
    tap: OwnedProcessTap,
    tap_desc: arc::R<ca::TapDesc>,
}

// SAFETY: `ProcessTapSession` is owned, used, and dropped by one thread at a time (the engine
// control thread), and every field is safe to move between threads under that discipline:
// - `ctx_ptr` is accessed exclusively by Core Audio's RT thread while running and freed in Drop
//   only after `AudioDeviceStop` + `AudioDeviceDestroyIOProcID` complete synchronously; `shared`
//   is an `Arc` of atomics.
// - `io_proc_id`, `agg_device` and `tap` are plain Core Audio object IDs/handles; the HAL APIs
//   taking them (`AudioDeviceStop`, `AudioHardwareDestroy*`, tap property get/set) are callable
//   from any thread, and nothing here caches thread-affine state.
// - `tap_desc` is a retained `CATapDescription` (an `NSObject`) touched only through `&mut self`
//   in `update_processes`, so it is never accessed concurrently; Objective-C retain/release is
//   thread-safe.
// - `au_handles` are `Arc`s of atomics; `AuEffectChain` lives inside `ctx_ptr` (see its own impl).
unsafe impl Send for ProcessTapSession {}

impl std::fmt::Debug for ProcessTapSession {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProcessTapSession")
            .field("app_key", &self.app_key)
            .field("output_uid", &self.output_uid)
            .field("hw_output_uids", &self.hw_output_uids)
            .field("process_obj_ids", &self.process_obj_ids)
            .field("agg_device_id", &self.agg_device_id)
            .finish_non_exhaustive()
    }
}

/// Initial lock-free DSP parameters applied from sample frame 0 of a new `ProcessTapSession`.
#[derive(Debug, Clone)]
pub struct TapInitialDsp {
    pub gain: f32,
    pub muted: bool,
    /// When true on a newly attached tap for an already-playing app, initialize the gain smoother
    /// at unity (`1.0`) so software volume / attenuation ramps smoothly without a step discontinuity.
    pub ramp_gain_from_unity: bool,
    pub balance: f32,
    pub mono_downmix: bool,
    /// When true on a newly attached live tap, start the mono smoother at stereo (`0.0`) so
    /// enabling Mono on an already-playing app crossfades smoothly instead of clicking on frame 0.
    pub ramp_mono_from_stereo: bool,
    pub eq_enabled: bool,
    pub eq_bands_db: [f32; EQ_BAND_COUNT],
    /// Neural voice noise cancellation enabled on this app's output.
    pub denoise_enabled: bool,
    /// Noise cancellation wet/dry mix strength in `[0.0, 1.0]`.
    pub denoise_strength: f32,
    /// When true on a newly attached live tap, fade Voice Denoise in from dry (`0.0`) over 5 ms.
    pub ramp_denoise_from_dry: bool,
    /// Ordered Audio Unit effect chain to host inside this tap (pre-initialized off-RT).
    pub au_effects: Vec<AuSlotSpec>,
}

impl Default for TapInitialDsp {
    fn default() -> Self {
        Self {
            gain: 1.0,
            muted: false,
            ramp_gain_from_unity: false,
            balance: 0.0,
            mono_downmix: false,
            ramp_mono_from_stereo: false,
            eq_enabled: false,
            eq_bands_db: [0.0; EQ_BAND_COUNT],
            denoise_enabled: false,
            denoise_strength: 1.0,
            ramp_denoise_from_dry: false,
            au_effects: Vec::new(),
        }
    }
}

/// Pre-initialized Audio Unit effect chain + handles built off-RT before tearing down an old tap.
pub type PrebuiltAuChain = (f64, Option<AuEffectChain>, Vec<Option<Arc<AuSlotHandle>>>);

impl ProcessTapSession {
    /// Creates and starts a live process tap for `process_obj_ids` routed to a single `output_uid`
    /// with flat/disabled EQ and centered stereo balance.
    pub fn start(
        app_key: String,
        process_obj_ids: Vec<u32>,
        output_uid: String,
        initial_gain: f32,
        initial_muted: bool,
    ) -> Result<Self> {
        let hw_uids = vec![output_uid.clone()];
        Self::start_with_dsp(
            app_key,
            process_obj_ids,
            output_uid,
            hw_uids,
            &TapInitialDsp {
                gain: initial_gain,
                muted: initial_muted,
                ..Default::default()
            },
        )
    }

    /// Creates and starts a live process tap with initial gain, balance, mono, and 10-band EQ
    /// parameters across one or more concrete hardware output sub-devices.
    pub fn start_with_dsp(
        app_key: String,
        process_obj_ids: Vec<u32>,
        output_uid: String,
        hw_output_uids: Vec<String>,
        initial: &TapInitialDsp,
    ) -> Result<Self> {
        Self::start_with_dsp_and_au(
            app_key,
            process_obj_ids,
            output_uid,
            hw_output_uids,
            initial,
            None,
        )
    }

    /// Creates and starts a live process tap, adopting an optional pre-built Audio Unit chain
    /// (built while a previous tap remained active to avoid direct-audio gaps) when its sample
    /// rate matches the resolved aggregate device rate.
    pub fn start_with_dsp_and_au(
        app_key: String,
        process_obj_ids: Vec<u32>,
        output_uid: String,
        hw_output_uids: Vec<String>,
        initial: &TapInitialDsp,
        prebuilt_au: Option<PrebuiltAuChain>,
    ) -> Result<Self> {
        Self::start_with_dsp_and_au_observed(
            app_key,
            process_obj_ids,
            output_uid,
            hw_output_uids,
            initial,
            prebuilt_au,
            &mut |_, _| {},
        )
    }

    /// [`Self::start_with_dsp_and_au`], reporting each Audio Unit slot instantiation to
    /// `au_observer` when the chain has to be (re)built at the negotiated sample rate.
    pub fn start_with_dsp_and_au_observed(
        app_key: String,
        process_obj_ids: Vec<u32>,
        output_uid: String,
        hw_output_uids: Vec<String>,
        initial: &TapInitialDsp,
        prebuilt_au: Option<PrebuiltAuChain>,
        au_observer: &mut dyn FnMut(usize, AuInstantiation),
    ) -> Result<Self> {
        if process_obj_ids.is_empty() {
            return Err(HalError::EmptyProcessList);
        }
        if hw_output_uids.is_empty() {
            return Err(HalError::DeviceNotFound(output_uid));
        }

        // Resolve all hardware sub-devices, reject nested aggregates/groups, collect hardware input
        // stream layouts, and derive stacked output buffer roles from each member's layout.
        let mut primary_sample_rate = 48_000.0_f32;
        let mut hw_devs = Vec::with_capacity(hw_output_uids.len());
        let mut stacked_buf_roles = [StackedOutRole::Zero; MAX_STACKED_OUT_BUFS];
        let mut stacked_buf_role_count = 0usize;
        for (idx, uid) in hw_output_uids.iter().enumerate() {
            if is_meowsound_group_uid(uid) || is_meowsound_private_agg_uid(uid) {
                return Err(HalError::DeviceNotFound(format!(
                    "nested aggregate sub-device not allowed: {uid}"
                )));
            }
            let dev = resolve_device_by_uid(uid)?;
            if dev.transport_type().ok() == Some(ca::DeviceTransportType::AGGREGATE) {
                return Err(HalError::DeviceNotFound(format!(
                    "aggregate device '{uid}' must be expanded to hardware members before tapping"
                )));
            }
            if idx == 0 {
                primary_sample_rate = dev.nominal_sample_rate().unwrap_or(48_000.0) as f32;
            }
            hw_devs.push(dev);
            if let Some(ch_counts) = stream_layout(dev, ca::PropScope::OUTPUT) {
                append_member_output_roles(
                    &ch_counts,
                    &mut stacked_buf_roles,
                    &mut stacked_buf_role_count,
                );
            }
        }

        let hw_inputs = hardware_input_layout(&hw_devs);
        let is_stacked = hw_output_uids.len() > 1;

        let ns_procs = build_ns_process_array(&process_obj_ids);
        let mut tap_desc = ca::TapDesc::with_stereo_mixdown_of_processes(&ns_procs);
        tap_desc.set_private(true);
        tap_desc.set_mute_behavior(ca::TapMuteBehavior::MuttedWhenTapped);

        let tap = tap_desc
            .create_process_tap()
            .map(OwnedProcessTap::new)
            .map_err(|e| HalError::from_status(e.0.get(), "create_process_tap"))?;
        let tap_uid = tap
            .uid()
            .map_err(|e| HalError::from_status(e.0.get(), "tap.uid"))?;

        // `kAudioAggregateDriftCompensationHighQuality` (0x60) avoids periodic micro-clicks from
        // Core Audio's default low-quality linear drift resampler on taps and secondary outputs.
        let drift_quality_high = cf::Number::from_i32(0x60);
        let clock_uid_cf = cf::String::from_str(&hw_output_uids[0]);
        let sub_dicts: Vec<_> = hw_output_uids
            .iter()
            .enumerate()
            .map(|(idx, uid)| {
                let uid_cf = cf::String::from_str(uid);
                if idx == 0 {
                    cf::DictionaryOf::with_keys_values(
                        &[ca::sub_device_keys::uid()],
                        &[uid_cf.as_type_ref()],
                    )
                } else {
                    cf::DictionaryOf::with_keys_values(
                        &[
                            ca::sub_device_keys::uid(),
                            ca::sub_device_keys::drift_compensation(),
                            ca::sub_device_keys::drift_quality(),
                        ],
                        &[
                            uid_cf.as_type_ref(),
                            cf::Boolean::value_true().as_type_ref(),
                            drift_quality_high.as_type_ref(),
                        ],
                    )
                }
            })
            .collect();
        let sub_refs: Vec<_> = sub_dicts.iter().map(AsRef::as_ref).collect();
        let sub_array = cf::ArrayOf::from_slice(&sub_refs);

        let sub_tap = cf::DictionaryOf::with_keys_values(
            &[
                ca::sub_device_keys::uid(),
                ca::sub_device_keys::drift_compensation(),
                ca::sub_device_keys::drift_quality(),
            ],
            &[
                tap_uid.as_type_ref(),
                cf::Boolean::value_true().as_type_ref(),
                drift_quality_high.as_type_ref(),
            ],
        );

        let agg_uid_str = format!(
            "{PRIVATE_AGG_UID_PREFIX}{}.{}",
            sanitize_uid_fragment(&app_key),
            cf::Uuid::new().to_cf_string()
        );
        let agg_uid_cf = cf::String::from_str(&agg_uid_str);
        let agg_name_cf = cf::String::from_str(&format!("MeowSound Tap ({app_key})"));

        let agg_dict = cf::DictionaryOf::with_keys_values(
            &[
                ca::aggregate_device_keys::is_private(),
                ca::aggregate_device_keys::is_stacked(),
                ca::aggregate_device_keys::tap_auto_start(),
                ca::aggregate_device_keys::name(),
                ca::aggregate_device_keys::main_sub_device(),
                ca::aggregate_device_keys::uid(),
                ca::aggregate_device_keys::sub_device_list(),
                ca::aggregate_device_keys::tap_list(),
            ],
            &[
                cf::Boolean::value_true().as_type_ref(),
                if is_stacked {
                    cf::Boolean::value_true().as_type_ref()
                } else {
                    cf::Boolean::value_false().as_type_ref()
                },
                cf::Boolean::value_false().as_type_ref(),
                agg_name_cf.as_type_ref(),
                clock_uid_cf.as_type_ref(),
                agg_uid_cf.as_type_ref(),
                sub_array.as_type_ref(),
                cf::ArrayOf::from_slice(&[sub_tap.as_ref()]).as_type_ref(),
            ],
        );

        let agg_device = ca::AggregateDevice::with_desc(&agg_dict)
            .map(|dev| OwnedAggregateDevice::new(dev, "ProcessTapSession"))
            .map_err(|e| HalError::from_status(e.0.get(), "AggregateDevice::with_desc"))?;
        let agg_device_id = agg_device.id();
        // Prefer the aggregate device's actual negotiated nominal sample rate when available.
        if let Ok(agg_sr) = agg_device.nominal_sample_rate()
            && agg_sr.is_finite()
            && agg_sr >= 8_000.0
        {
            primary_sample_rate = agg_sr as f32;
        }

        let agg_as_device: &ca::Device = &agg_device;
        let agg_inputs = input_stream_descs(*agg_as_device);
        let hw_inputs_now = hardware_input_layout(&hw_devs);
        let Some((tap_input_start, tap_input_count)) = locate_tap_input_streams_if_stable(
            hw_inputs.as_deref(),
            hw_inputs_now.as_deref(),
            agg_inputs.as_deref(),
        ) else {
            warn!(
                app = %app_key,
                hw_inputs = ?hw_inputs,
                hw_inputs_now = ?hw_inputs_now,
                agg_inputs = ?agg_inputs,
                "Cannot identify the tap's input streams on the aggregate; not starting so no hardware input is ever enabled"
            );
            return Err(HalError::InvalidBufferLayout);
        };
        let hw_input_streams = tap_input_start;
        let total_input_streams = tap_input_start + tap_input_count;

        let clean_denoise_strength = sanitize_denoise_strength(initial.denoise_strength);
        let denoise_is_active = initial.denoise_enabled
            && denoise_strength_is_active(clean_denoise_strength)
            && denoise_supports_sample_rate(primary_sample_rate);

        let shared = Arc::new(RtShared {
            params: AtomicGainParams::with_stereo(
                initial.gain,
                initial.muted,
                initial.balance,
                initial.mono_downmix,
            ),
            eq_params: AtomicEqParams::new(initial.eq_enabled, &initial.eq_bands_db),
            denoise_params: AtomicDenoiseParams::new(
                initial.denoise_enabled,
                clean_denoise_strength,
            ),
            pending_denoiser: AtomicPtr::new(ptr::null_mut()),
            retired_denoiser: AtomicPtr::new(ptr::null_mut()),
            denoise_live: AtomicBool::new(false),
            meter: AtomicVuMeter::new(),
            heartbeat: AtomicU64::new(0),
            consecutive_zeros: AtomicU32::new(0),
            unsupported_layout: AtomicBool::new(false),
            ever_saw_nonzero_input: AtomicBool::new(false),
            disarmed: AtomicBool::new(false),
        });
        let (au_chain, au_handles) = match prebuilt_au {
            Some((sr, chain, handles)) if (sr - f64::from(primary_sample_rate)).abs() < 1.0 => {
                (chain, handles)
            }
            _ => AuEffectChain::build_observed(
                &initial.au_effects,
                f64::from(primary_sample_rate),
                au_observer,
            ),
        };
        // Lazy RAM: allocate neural Voice Denoise ONLY when actively enabled (>1% strength).
        let denoiser = denoise_is_active.then(|| {
            Box::new(RtDenoiser::new(
                primary_sample_rate,
                clean_denoise_strength,
                MAX_AU_FRAMES,
            ))
        });
        let has_denoiser = denoiser.is_some();
        let au_slot_identities: Vec<(u64, AuComponentId)> = initial
            .au_effects
            .iter()
            .map(|s| (s.instance_id, s.id))
            .collect();
        let effective_init = if initial.ramp_gain_from_unity {
            1.0
        } else if initial.muted {
            0.0
        } else {
            initial.gain
        };
        let ctx_box = Box::new(IoProcContext {
            shared: Arc::clone(&shared),
            dsp: TapDspProcessor::with_stereo(
                effective_init,
                initial.balance,
                initial.mono_downmix && !initial.ramp_mono_from_stereo,
                primary_sample_rate,
            ),
            denoiser,
            parked_denoiser: None,
            au_chain,
            tap_input_start,
            tap_input_count,
            is_stacked,
            stacked_buf_roles,
            stacked_buf_role_count,
        });
        let ctx_ptr = Box::into_raw(ctx_box);

        let mut io_proc_id: *mut c_void = std::ptr::null_mut();
        // SAFETY: `agg_device_id` is a live Core Audio aggregate device; `ctx_ptr` stays
        // valid until Drop disarms, stops, and confirms destruction of `io_proc_id`.
        let create_status = unsafe {
            AudioDeviceCreateIOProcID(
                agg_device_id,
                tap_io_proc,
                ctx_ptr.cast(),
                std::ptr::addr_of_mut!(io_proc_id),
            )
        };
        if create_status != 0 {
            // SAFETY: IOProc was never registered, so reclaiming `ctx_ptr` is exclusive.
            unsafe { drop(Box::from_raw(ctx_ptr)) };
            return Err(HalError::from_status(
                create_status,
                "AudioDeviceCreateIOProcID",
            ));
        }

        if hw_input_streams > 0
            && let Err(err) = configure_tap_only_input_stream_usage(
                agg_device_id,
                io_proc_id,
                &tap_only_stream_usage(total_input_streams, tap_input_start, tap_input_count),
            )
        {
            shared.disarmed.store(true, Ordering::Release);
            // SAFETY: Only reclaim `ctx_ptr` after `AudioDeviceDestroyIOProcID` confirms detachment.
            unsafe {
                let mut st = AudioDeviceDestroyIOProcID(agg_device_id, io_proc_id);
                if !is_ioproc_detached(st) {
                    drop(agg_device);
                    st = AudioDeviceDestroyIOProcID(agg_device_id, io_proc_id);
                }
                if is_ioproc_detached(st) {
                    drop(Box::from_raw(ctx_ptr));
                } else {
                    warn!(
                        status = st,
                        "AudioDeviceDestroyIOProcID failed during stream setup cleanup; keeping disarmed context allocated"
                    );
                }
            }
            return Err(err);
        }

        // SAFETY: `io_proc_id` was just created and configured on `agg_device_id`.
        let start_status = unsafe { AudioDeviceStart(agg_device_id, io_proc_id) };
        if start_status != 0 {
            shared.disarmed.store(true, Ordering::Release);
            // SAFETY: Only reclaim `ctx_ptr` after `AudioDeviceDestroyIOProcID` confirms detachment.
            unsafe {
                let mut st = AudioDeviceDestroyIOProcID(agg_device_id, io_proc_id);
                if !is_ioproc_detached(st) {
                    drop(agg_device);
                    st = AudioDeviceDestroyIOProcID(agg_device_id, io_proc_id);
                }
                if is_ioproc_detached(st) {
                    drop(Box::from_raw(ctx_ptr));
                } else {
                    warn!(
                        status = st,
                        "AudioDeviceDestroyIOProcID failed after start failure; keeping disarmed context allocated"
                    );
                }
            }
            return Err(HalError::from_status(start_status, "AudioDeviceStart"));
        }

        debug!(
            app = %app_key,
            output = %output_uid,
            hw_outputs = ?hw_output_uids,
            procs = ?process_obj_ids,
            sample_rate = primary_sample_rate,
            hw_input_streams,
            total_input_streams,
            is_stacked,
            eq_enabled = initial.eq_enabled,
            balance = initial.balance,
            mono = initial.mono_downmix,
            "Started ProcessTapSession"
        );

        Ok(Self {
            app_key,
            output_uid,
            hw_output_uids,
            process_obj_ids,
            au_slot_identities,
            au_handles,
            sample_rate_hz: primary_sample_rate,
            has_denoiser,
            shared,
            ctx_ptr,
            io_proc_id,
            agg_device_id,
            agg_device: Some(agg_device),
            tap,
            tap_desc,
        })
    }

    #[must_use]
    pub fn output_uid(&self) -> &str {
        &self.output_uid
    }

    #[must_use]
    pub fn hw_output_uids(&self) -> &[String] {
        &self.hw_output_uids
    }

    #[must_use]
    pub fn process_obj_ids(&self) -> &[u32] {
        &self.process_obj_ids
    }

    /// Ordered `(instance_id, component_id)` pairs hosted in this tap session.
    #[must_use]
    pub fn au_slot_identities(&self) -> &[(u64, AuComponentId)] {
        &self.au_slot_identities
    }

    /// Live per-slot Audio Unit status aligned 1:1 with `au_slot_identities()`.
    #[must_use]
    pub fn au_slot_statuses(&self) -> Vec<AuSlotStatus> {
        self.au_handles
            .iter()
            .map(|h| match h {
                Some(handle) => handle.status(),
                None => AuSlotStatus::FailedInit,
            })
            .collect()
    }

    /// Toggles bypass on an active Audio Unit slot by stable `instance_id` lock-free.
    pub fn set_au_slot_enabled_by_id(&self, instance_id: u64, enabled: bool) {
        if let Some(Some(handle)) = self
            .au_handles
            .iter()
            .find(|h| h.as_ref().is_some_and(|x| x.instance_id == instance_id))
        {
            handle.set_enabled(enabled);
        }
    }

    /// Updates a scalar parameter on an active Audio Unit slot by stable `instance_id` lock-free.
    pub fn set_au_slot_param_by_id(&self, instance_id: u64, param_id: u32, value: f32) {
        if let Some(Some(handle)) = self
            .au_handles
            .iter()
            .find(|h| h.as_ref().is_some_and(|x| x.instance_id == instance_id))
        {
            handle.set_param(param_id, value);
        }
    }

    /// Updates gain & mute lock-free (takes effect smoothly on the very next audio sample).
    pub fn set_gain_and_mute(&self, gain: f32, muted: bool) {
        self.shared.params.set(gain, muted);
    }

    /// Updates stereo L/R balance (`[-1.0, 1.0]`) and mono-downmix lock-free.
    pub fn set_balance_and_mono(&self, balance: f32, mono: bool) {
        self.shared.params.set_stereo(balance, mono);
    }

    /// Updates 10-band EQ enable state and all band gains lock-free (no-op if unchanged).
    pub fn set_eq(&self, enabled: bool, bands_db: &[f32; EQ_BAND_COUNT]) {
        self.shared.eq_params.set_all(enabled, bands_db);
    }

    /// Updates a single EQ band gain (dB) lock-free.
    pub fn set_eq_band(&self, band: usize, gain_db: f32) {
        self.shared.eq_params.set_band_db(band, gain_db);
    }

    /// Enables or disables 10-band EQ lock-free.
    pub fn set_eq_enabled(&self, enabled: bool) {
        self.shared.eq_params.set_enabled(enabled);
    }

    /// Returns true if this tap session currently owns (or has queued) an RNNoise `VoiceDenoiser`.
    #[must_use]
    pub fn has_denoiser(&self) -> bool {
        self.has_denoiser
    }

    /// Returns true if Voice Denoise is actively processing audio on the RT callback topology.
    #[must_use]
    pub fn denoise_live(&self) -> bool {
        self.shared.denoise_live.load(Ordering::Relaxed)
    }

    /// Reclaims any retired `VoiceDenoiser` handed back by the RT callback after fade-out,
    /// freeing its memory strictly off the real-time thread.
    pub fn reclaim_retired_denoiser(&mut self) -> bool {
        let retired = self
            .shared
            .retired_denoiser
            .swap(ptr::null_mut(), Ordering::SeqCst);
        if !retired.is_null() {
            // SAFETY: `retired` was uniquely transferred from the RT callback via `retired_denoiser`.
            unsafe { drop(Box::from_raw(retired)) };
            if self
                .shared
                .pending_denoiser
                .load(Ordering::Acquire)
                .is_null()
            {
                self.has_denoiser = false;
            }
            return true;
        }
        false
    }

    /// Updates neural Voice Denoise enable state and wet/dry strength (`[0.0, 1.0]`) lock-free,
    /// hot-installing a pre-allocated `VoiceDenoiser` off-RT when enabling on an already-tapped
    /// app so the live Core Audio tap never tears down, leaks mute, or switches output route.
    pub fn set_denoise(&mut self, enabled: bool, strength: f32) {
        let clean = sanitize_denoise_strength(strength);
        let active = enabled
            && denoise_strength_is_active(clean)
            && denoise_supports_sample_rate(self.sample_rate_hz);
        // Publish `denoise_params` with `SeqCst` BEFORE draining `retired_denoiser` so a concurrent
        // RT retirement either observes `enabled == true` and reclaims itself, or publishes to
        // `retired_denoiser` before our swap below (preventing a lost enable).
        self.shared.denoise_params.set(enabled, clean);
        self.reclaim_retired_denoiser();
        if active && !self.has_denoiser {
            let fresh = Box::into_raw(Box::new(RtDenoiser::new(
                self.sample_rate_hz,
                clean,
                MAX_AU_FRAMES,
            )));
            let prev = self.shared.pending_denoiser.swap(fresh, Ordering::AcqRel);
            if !prev.is_null() {
                // SAFETY: `prev` was never consumed by the RT callback.
                unsafe { drop(Box::from_raw(prev)) };
            }
            self.has_denoiser = true;
        }
    }

    /// Updates the tap's process list in-place when helper PIDs spawn or exit (e.g. Zen/Chrome).
    pub fn update_processes(&mut self, process_obj_ids: Vec<u32>) -> Result<()> {
        if process_obj_ids == self.process_obj_ids {
            return Ok(());
        }
        if process_obj_ids.is_empty() {
            return Err(HalError::EmptyProcessList);
        }
        let ns_procs = build_ns_process_array(&process_obj_ids);
        self.tap_desc.set_processes(&ns_procs);
        if let Err(e) = self.tap.set_desc(self.tap_desc.retained()) {
            self.tap_desc
                .set_processes(&build_ns_process_array(&self.process_obj_ids));
            return Err(HalError::from_status(e.0.get(), "tap.set_desc"));
        }
        self.process_obj_ids = process_obj_ids;
        debug!(app = %self.app_key, procs = ?self.process_obj_ids, "Updated tap process list");
        Ok(())
    }

    /// Reads heartbeat, zero-buffer count, layout status, and drains peak VU levels.
    #[must_use]
    pub fn telemetry(&self) -> TapTelemetry {
        TapTelemetry {
            heartbeat: self.shared.heartbeat.load(Ordering::Relaxed),
            consecutive_zero_buffers: self.shared.consecutive_zeros.load(Ordering::Relaxed),
            unsupported_layout: self.shared.unsupported_layout.load(Ordering::Relaxed),
            vu: self.shared.meter.take(),
        }
    }

    /// Reads watchdog health counters (`heartbeat, consecutive_zeros, unsupported_layout, ever_saw_nonzero_input`)
    /// without draining VU peaks.
    #[must_use]
    pub fn watchdog_counters(&self) -> (u64, u32, bool, bool) {
        (
            self.shared.heartbeat.load(Ordering::Relaxed),
            self.shared.consecutive_zeros.load(Ordering::Relaxed),
            self.shared.unsupported_layout.load(Ordering::Relaxed),
            self.shared.ever_saw_nonzero_input.load(Ordering::Relaxed),
        )
    }
}

impl Drop for ProcessTapSession {
    fn drop(&mut self) {
        debug!(app = %self.app_key, output = %self.output_uid, "Stopping ProcessTapSession");
        self.shared.disarmed.store(true, Ordering::Release);
        // SAFETY: Stop and destroy IOProc synchronously before freeing `ctx_ptr`.
        // Reclaim `ctx_ptr` ONLY when `AudioDeviceDestroyIOProcID` confirms detachment.
        unsafe {
            let mut detached = self.io_proc_id.is_null();
            if !self.io_proc_id.is_null() {
                let proc_id = self.io_proc_id;
                self.io_proc_id = std::ptr::null_mut();
                let _ = AudioDeviceStop(self.agg_device_id, proc_id);
                let mut st = AudioDeviceDestroyIOProcID(self.agg_device_id, proc_id);
                if !is_ioproc_detached(st) {
                    // Destroy the private aggregate device explicitly and re-check detachment so
                    // unexpected transient errors do not permanently leak the hosted AU chain.
                    let _ = self.agg_device.take();
                    st = AudioDeviceDestroyIOProcID(self.agg_device_id, proc_id);
                }
                detached = is_ioproc_detached(st);
                if !detached {
                    warn!(
                        app = %self.app_key,
                        status = st,
                        "AudioDeviceDestroyIOProcID failed on Drop even after aggregate teardown; keeping disarmed context allocated"
                    );
                }
            }
            if detached {
                if !self.ctx_ptr.is_null() {
                    drop(Box::from_raw(self.ctx_ptr));
                    self.ctx_ptr = std::ptr::null_mut();
                }
                // Reclaim any unconsumed or retired denoiser pointers ONLY after confirmed quiescence.
                let pending = self
                    .shared
                    .pending_denoiser
                    .swap(ptr::null_mut(), Ordering::AcqRel);
                if !pending.is_null() {
                    drop(Box::from_raw(pending));
                }
                let retired = self
                    .shared
                    .retired_denoiser
                    .swap(ptr::null_mut(), Ordering::AcqRel);
                if !retired.is_null() {
                    drop(Box::from_raw(retired));
                }
            }
        }
    }
}

fn build_ns_process_array(ids: &[u32]) -> arc::R<ns::Array<ns::Number>> {
    let nums: Vec<arc::R<ns::Number>> = ids.iter().map(|&id| ns::Number::with_u32(id)).collect();
    let refs: Vec<&ns::Number> = nums.iter().map(AsRef::as_ref).collect();
    ns::Array::from_slice(&refs)
}

fn sanitize_uid_fragment(s: &str) -> String {
    s.chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
        .take(32)
        .collect()
}

/// Appends buffer-level channel roles for one sub-device's output stream configuration.
fn append_member_output_roles(
    member_buf_channels: &[u32],
    roles: &mut [StackedOutRole; MAX_STACKED_OUT_BUFS],
    count: &mut usize,
) {
    if member_buf_channels.is_empty() {
        return;
    }
    let push_role = |r: StackedOutRole,
                     roles: &mut [StackedOutRole; MAX_STACKED_OUT_BUFS],
                     count: &mut usize| {
        if *count < MAX_STACKED_OUT_BUFS {
            roles[*count] = r;
            *count += 1;
        }
    };

    if member_buf_channels.len() == 1 {
        let role = if member_buf_channels[0] <= 1 {
            StackedOutRole::MonoMix
        } else {
            StackedOutRole::StereoInterleaved
        };
        push_role(role, roles, count);
    } else if member_buf_channels.iter().all(|&c| c <= 1) {
        // Planar multi-buffer output member (e.g. non-interleaved stereo): map L/R then zero rest.
        for idx in 0..member_buf_channels.len() {
            let role = match idx {
                0 => StackedOutRole::PlanarLeft,
                1 => StackedOutRole::PlanarRight,
                _ => StackedOutRole::Zero,
            };
            push_role(role, roles, count);
        }
    } else {
        // Multi-stream interleaved member: write primary stereo stream and zero aux streams.
        for (idx, &ch) in member_buf_channels.iter().enumerate() {
            let role = if idx == 0 {
                if ch <= 1 {
                    StackedOutRole::MonoMix
                } else {
                    StackedOutRole::StereoInterleaved
                }
            } else {
                StackedOutRole::Zero
            };
            push_role(role, roles, count);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stacked_two_mono_hfp_headsets_both_receive_stereo_downmix() {
        let mut roles = [StackedOutRole::Zero; MAX_STACKED_OUT_BUFS];
        let mut count = 0;
        append_member_output_roles(&[1], &mut roles, &mut count);
        append_member_output_roles(&[1], &mut roles, &mut count);
        assert_eq!(count, 2);
        assert_eq!(roles[0], StackedOutRole::MonoMix);
        assert_eq!(roles[1], StackedOutRole::MonoMix);

        let shared = Arc::new(RtShared {
            params: AtomicGainParams::new(1.0, false),
            eq_params: AtomicEqParams::default(),
            denoise_params: AtomicDenoiseParams::default(),
            pending_denoiser: AtomicPtr::new(ptr::null_mut()),
            retired_denoiser: AtomicPtr::new(ptr::null_mut()),
            denoise_live: AtomicBool::new(false),
            meter: AtomicVuMeter::new(),
            heartbeat: AtomicU64::new(0),
            consecutive_zeros: AtomicU32::new(0),
            unsupported_layout: AtomicBool::new(false),
            ever_saw_nonzero_input: AtomicBool::new(false),
            disarmed: AtomicBool::new(false),
        });
        let mut ctx = IoProcContext {
            shared,
            dsp: TapDspProcessor::new(1.0, 48_000.0),
            denoiser: None,
            parked_denoiser: None,
            au_chain: None,
            tap_input_start: 0,
            tap_input_count: 1,
            is_stacked: true,
            stacked_buf_roles: roles,
            stacked_buf_role_count: count,
        };

        // Stereo left-only signal: L = 0.8, R = 0.0 -> both mono headsets must get 0.4!
        let mut stereo_in = [0.8_f32, 0.0, 0.8, 0.0];
        let mut hfp_a = [0.0_f32; 2];
        let mut hfp_b = [0.0_f32; 2];

        let in_bufs = [RawAudioBuffer {
            number_channels: 2,
            data_byte_size: (stereo_in.len() * std::mem::size_of::<f32>()) as u32,
            data: stereo_in.as_mut_ptr().cast(),
        }];
        let mut out_bufs = [
            RawAudioBuffer {
                number_channels: 1,
                data_byte_size: (hfp_a.len() * std::mem::size_of::<f32>()) as u32,
                data: hfp_a.as_mut_ptr().cast(),
            },
            RawAudioBuffer {
                number_channels: 1,
                data_byte_size: (hfp_b.len() * std::mem::size_of::<f32>()) as u32,
                data: hfp_b.as_mut_ptr().cast(),
            },
        ];

        let _ = process_stacked_multi_stream(&mut ctx, &in_bufs, &mut out_bufs);
        assert!((hfp_a[0] - 0.4).abs() < 1e-5, "hfp_a={hfp_a:?}");
        assert!((hfp_b[0] - 0.4).abs() < 1e-5, "hfp_b={hfp_b:?}");
    }

    #[test]
    fn stacked_planar_stereo_plus_mono_hfp_maps_channels_accurately() {
        let mut roles = [StackedOutRole::Zero; MAX_STACKED_OUT_BUFS];
        let mut count = 0;
        append_member_output_roles(&[1, 1], &mut roles, &mut count);
        append_member_output_roles(&[1], &mut roles, &mut count);
        assert_eq!(
            &roles[..count],
            &[
                StackedOutRole::PlanarLeft,
                StackedOutRole::PlanarRight,
                StackedOutRole::MonoMix
            ]
        );
    }

    #[test]
    fn retire_idle_denoiser_dekker_handshake_reclaims_on_concurrent_reenable() {
        let shared = Arc::new(RtShared {
            params: AtomicGainParams::new(1.0, false),
            eq_params: AtomicEqParams::default(),
            denoise_params: AtomicDenoiseParams::new(false, 1.0),
            pending_denoiser: AtomicPtr::new(ptr::null_mut()),
            retired_denoiser: AtomicPtr::new(ptr::null_mut()),
            denoise_live: AtomicBool::new(false),
            meter: AtomicVuMeter::new(),
            heartbeat: AtomicU64::new(0),
            consecutive_zeros: AtomicU32::new(0),
            unsupported_layout: AtomicBool::new(false),
            ever_saw_nonzero_input: AtomicBool::new(false),
            disarmed: AtomicBool::new(false),
        });
        let mut ctx = IoProcContext {
            shared: Arc::clone(&shared),
            dsp: TapDspProcessor::new(1.0, 48_000.0),
            denoiser: Some(Box::new(RtDenoiser::Rnnoise(VoiceDenoiser::new(
                48_000.0, false, 1.0, 512,
            )))),
            parked_denoiser: None,
            au_chain: None,
            tap_input_start: 0,
            tap_input_count: 1,
            is_stacked: false,
            stacked_buf_roles: [StackedOutRole::Zero; MAX_STACKED_OUT_BUFS],
            stacked_buf_role_count: 0,
        };

        // Case 1: Disabled -> publishes to `retired_denoiser` so control thread can drop off-RT.
        retire_idle_denoiser_rt(&mut ctx);
        assert!(ctx.denoiser.is_none());
        let retired = shared
            .retired_denoiser
            .swap(ptr::null_mut(), Ordering::SeqCst);
        assert!(!retired.is_null());
        // SAFETY: Exclusively reclaimed pointer from `retired_denoiser`.
        ctx.denoiser = Some(unsafe { Box::from_raw(retired) });

        // Case 2: Concurrent re-enable -> Dekker re-check reclaims pointer back onto RT context.
        shared.denoise_params.set(true, 1.0);
        retire_idle_denoiser_rt(&mut ctx);
        assert!(
            ctx.denoiser.is_some(),
            "RT must reclaim denoiser when control thread concurrently re-enabled it"
        );
        assert!(
            shared.retired_denoiser.load(Ordering::SeqCst).is_null(),
            "retired_denoiser mailbox must be empty after Dekker reclaim"
        );
    }

    #[test]
    fn mixed_interleaved_and_mono_input_does_not_corrupt_stereo_output() {
        #[repr(C)]
        struct RawAudioBufferList2 {
            number_buffers: u32,
            buffers: [RawAudioBuffer; 2],
        }

        let shared = Arc::new(RtShared {
            params: AtomicGainParams::new(1.0, false),
            eq_params: AtomicEqParams::default(),
            denoise_params: AtomicDenoiseParams::new(true, 1.0),
            pending_denoiser: AtomicPtr::new(ptr::null_mut()),
            retired_denoiser: AtomicPtr::new(ptr::null_mut()),
            denoise_live: AtomicBool::new(true),
            meter: AtomicVuMeter::new(),
            heartbeat: AtomicU64::new(0),
            consecutive_zeros: AtomicU32::new(0),
            unsupported_layout: AtomicBool::new(false),
            ever_saw_nonzero_input: AtomicBool::new(false),
            disarmed: AtomicBool::new(false),
        });
        let mut ctx = IoProcContext {
            shared: Arc::clone(&shared),
            dsp: TapDspProcessor::new(1.0, 48_000.0),
            denoiser: Some(Box::new(RtDenoiser::Rnnoise(VoiceDenoiser::new(
                48_000.0, true, 1.0, 512,
            )))),
            parked_denoiser: None,
            au_chain: None,
            tap_input_start: 0,
            tap_input_count: 2,
            is_stacked: false,
            stacked_buf_roles: [StackedOutRole::Zero; MAX_STACKED_OUT_BUFS],
            stacked_buf_role_count: 0,
        };

        let mut primary_stereo = [0.25_f32, 0.75, 0.25, 0.75];
        let mut aux_mono = [0.99_f32, 0.99];
        let mut stereo_out = [0.0_f32; 4];

        let in_list = RawAudioBufferList2 {
            number_buffers: 2,
            buffers: [
                RawAudioBuffer {
                    number_channels: 2,
                    data_byte_size: (primary_stereo.len() * std::mem::size_of::<f32>()) as u32,
                    data: primary_stereo.as_mut_ptr().cast(),
                },
                RawAudioBuffer {
                    number_channels: 1,
                    data_byte_size: (aux_mono.len() * std::mem::size_of::<f32>()) as u32,
                    data: aux_mono.as_mut_ptr().cast(),
                },
            ],
        };
        let mut out_list = RawAudioBufferList {
            number_buffers: 1,
            buffers: [RawAudioBuffer {
                number_channels: 2,
                data_byte_size: (stereo_out.len() * std::mem::size_of::<f32>()) as u32,
                data: stereo_out.as_mut_ptr().cast(),
            }],
        };

        // SAFETY: All pointers reference valid stack-allocated buffer lists and `IoProcContext`
        // for the synchronous duration of this direct unit-test invocation.
        let status = unsafe {
            tap_io_proc(
                0,
                ptr::null(),
                std::ptr::addr_of!(in_list).cast::<RawAudioBufferList>(),
                ptr::null(),
                std::ptr::addr_of_mut!(out_list),
                ptr::null(),
                std::ptr::addr_of_mut!(ctx).cast(),
            )
        };
        assert_eq!(status, os::Status::NO_ERR);
        assert!(
            !shared.denoise_live.load(Ordering::Relaxed),
            "mixed [2, 1] input must bypass stereo FX and clear denoise_live"
        );
        for (idx, (&got, &expected)) in stereo_out.iter().zip(primary_stereo.iter()).enumerate() {
            assert!(
                (got - expected).abs() < 1e-5,
                "sample {idx} corrupted: got {got}, expected {expected}, out={stereo_out:?}"
            );
        }
    }

    fn rnnoise_box() -> Box<RtDenoiser> {
        Box::new(RtDenoiser::Rnnoise(VoiceDenoiser::new(
            48_000.0, false, 1.0, 512,
        )))
    }

    fn take_mailbox(slot: &AtomicPtr<RtDenoiser>) -> Option<Box<RtDenoiser>> {
        let raw = slot.swap(ptr::null_mut(), Ordering::SeqCst);
        // SAFETY: Test-only exclusive reclaim of a pointer published via `Box::into_raw`.
        (!raw.is_null()).then(|| unsafe { Box::from_raw(raw) })
    }

    #[test]
    fn pending_denoiser_adoption_never_drops_or_leaks_displaced_instances() {
        let shared = Arc::new(RtShared {
            params: AtomicGainParams::new(1.0, false),
            eq_params: AtomicEqParams::default(),
            denoise_params: AtomicDenoiseParams::new(true, 1.0),
            pending_denoiser: AtomicPtr::new(ptr::null_mut()),
            retired_denoiser: AtomicPtr::new(ptr::null_mut()),
            denoise_live: AtomicBool::new(false),
            meter: AtomicVuMeter::new(),
            heartbeat: AtomicU64::new(0),
            consecutive_zeros: AtomicU32::new(0),
            unsupported_layout: AtomicBool::new(false),
            ever_saw_nonzero_input: AtomicBool::new(false),
            disarmed: AtomicBool::new(false),
        });
        let current = rnnoise_box();
        let current_addr = std::ptr::from_ref::<RtDenoiser>(&current);
        let mut ctx = IoProcContext {
            shared: Arc::clone(&shared),
            dsp: TapDspProcessor::new(1.0, 48_000.0),
            denoiser: Some(current),
            parked_denoiser: None,
            au_chain: None,
            tap_input_start: 0,
            tap_input_count: 1,
            is_stacked: false,
            stacked_buf_roles: [StackedOutRole::Zero; MAX_STACKED_OUT_BUFS],
            stacked_buf_role_count: 0,
        };

        // Retired mailbox occupied: the pending instance must stay queued.
        shared
            .retired_denoiser
            .store(Box::into_raw(rnnoise_box()), Ordering::SeqCst);
        let pending = Box::into_raw(rnnoise_box());
        shared.pending_denoiser.store(pending, Ordering::SeqCst);
        adopt_pending_denoiser_rt(&mut ctx);
        assert_eq!(shared.pending_denoiser.load(Ordering::SeqCst), pending);
        assert!(take_mailbox(&shared.retired_denoiser).is_some());

        // Mailbox free: adopt pending, hand the displaced instance back via `retired_denoiser`.
        adopt_pending_denoiser_rt(&mut ctx);
        assert!(shared.pending_denoiser.load(Ordering::SeqCst).is_null());
        assert!(
            ctx.denoiser
                .as_deref()
                .is_some_and(|d| std::ptr::eq(d, pending))
        );
        let retired = take_mailbox(&shared.retired_denoiser).expect("displaced denoiser retired");
        assert!(std::ptr::eq(&raw const *retired, current_addr));

        // A parked instance is handed over first and blocks adoption until it has a home.
        ctx.parked_denoiser = Some(rnnoise_box());
        shared
            .retired_denoiser
            .store(Box::into_raw(rnnoise_box()), Ordering::SeqCst);
        let pending2 = Box::into_raw(rnnoise_box());
        shared.pending_denoiser.store(pending2, Ordering::SeqCst);
        adopt_pending_denoiser_rt(&mut ctx);
        assert!(ctx.parked_denoiser.is_some());
        assert_eq!(shared.pending_denoiser.load(Ordering::SeqCst), pending2);
        assert!(take_mailbox(&shared.retired_denoiser).is_some());
        adopt_pending_denoiser_rt(&mut ctx);
        assert!(ctx.parked_denoiser.is_none());
        assert!(take_mailbox(&shared.retired_denoiser).is_some());
        adopt_pending_denoiser_rt(&mut ctx);
        assert!(
            ctx.denoiser
                .as_deref()
                .is_some_and(|d| std::ptr::eq(d, pending2))
        );
        assert!(take_mailbox(&shared.retired_denoiser).is_some());
        assert!(shared.pending_denoiser.load(Ordering::SeqCst).is_null());
    }

    const MIC: u32 = 0x0201;

    fn streams(channels: &[u32]) -> Vec<InputStreamDesc> {
        channels
            .iter()
            .map(|&channels| InputStreamDesc {
                channels,
                terminal: None,
            })
            .collect()
    }

    fn typed(streams: &[(u32, u32)]) -> Vec<InputStreamDesc> {
        streams
            .iter()
            .map(|&(channels, terminal)| InputStreamDesc {
                channels,
                terminal: Some(terminal),
            })
            .collect()
    }

    fn locate(hw: Option<&[u32]>, agg: Option<&[u32]>) -> Option<(usize, usize)> {
        let hw = hw.map(streams);
        let agg = agg.map(streams);
        locate_tap_input_streams(hw.as_deref(), agg.as_deref())
    }

    #[test]
    fn tap_streams_located_only_when_channel_counts_prove_the_split() {
        // Duplex headset (1 mono mic stream) + stereo tap.
        assert_eq!(locate(Some(&[1]), Some(&[1, 2])), Some((1, 1)));
        // Output-only hardware reports an empty input layout.
        assert_eq!(locate(Some(&[]), Some(&[2])), Some((0, 1)));
        // MacBook microphone (3 channels) + stereo tap.
        assert_eq!(locate(Some(&[3]), Some(&[3, 2])), Some((1, 1)));
        assert_eq!(locate(Some(&[1]), None), None);
        assert_eq!(locate(Some(&[1]), Some(&[2, 1])), None);
        assert_eq!(locate(Some(&[1, 1]), Some(&[1, 1])), None);
        assert_eq!(locate(Some(&[1]), Some(&[1, 0])), None);
        assert_eq!(locate(Some(&[]), Some(&[])), None);
    }

    #[test]
    fn unknown_hardware_layout_fails_closed() {
        assert_eq!(locate(None, Some(&[2])), None);
        assert_eq!(locate(None, Some(&[1, 2])), None);
    }

    #[test]
    fn equal_channel_counts_fail_closed_without_terminal_proof() {
        // Stereo microphone + stereo tap: `[2, 2]` cannot tell which stream is the tap.
        assert_eq!(locate(Some(&[2]), Some(&[2, 2])), None);
        assert_eq!(locate(Some(&[2, 1]), Some(&[2, 1, 2])), None);
        let hw = typed(&[(2, MIC)]);
        let partially_read = [
            typed(&[(2, MIC)])[0],
            InputStreamDesc {
                channels: 2,
                terminal: None,
            },
        ];
        assert_eq!(
            locate_tap_input_streams(Some(&hw), Some(&partially_read)),
            None
        );
    }

    #[test]
    fn terminal_types_disambiguate_equal_channel_counts() {
        let hw = typed(&[(2, MIC)]);
        assert_eq!(
            locate_tap_input_streams(Some(&hw), Some(&typed(&[(2, MIC), (2, 0)]))),
            Some((1, 1))
        );
        // Tap placed first: the trailing stream carries the microphone terminal type.
        assert_eq!(
            locate_tap_input_streams(Some(&hw), Some(&typed(&[(2, 0), (2, MIC)]))),
            None
        );
        // A hardware stream of unknown terminal type is indistinguishable from the tap.
        let unknown_hw = typed(&[(2, 0)]);
        assert_eq!(
            locate_tap_input_streams(Some(&unknown_hw), Some(&typed(&[(2, 0), (2, 0)]))),
            None
        );
        // The aggregate must mirror the hardware stream's terminal type.
        assert_eq!(
            locate_tap_input_streams(Some(&hw), Some(&typed(&[(2, 0x0202), (2, 0)]))),
            None
        );
        let stacked = typed(&[(2, MIC), (1, 0x0402)]);
        assert_eq!(
            locate_tap_input_streams(
                Some(&stacked),
                Some(&typed(&[(2, MIC), (1, 0x0402), (2, 0)]))
            ),
            Some((2, 1))
        );
    }

    #[test]
    fn trailing_stream_with_a_hardware_terminal_type_is_never_classified_as_tap() {
        // Output device gained a stereo microphone after its input layout was sampled empty.
        let agg = typed(&[(2, MIC), (2, 0)]);
        assert_eq!(locate_tap_input_streams(Some(&[]), Some(&agg)), None);
        assert_eq!(
            locate_tap_input_streams(Some(&[]), Some(&typed(&[(1, MIC), (2, 0)]))),
            None
        );
        assert_eq!(
            locate_tap_input_streams(Some(&[]), Some(&typed(&[(2, 0)]))),
            Some((0, 1))
        );
    }

    #[test]
    fn hardware_input_layout_change_across_aggregate_creation_fails_closed() {
        let empty: [InputStreamDesc; 0] = [];
        let gained = typed(&[(2, MIC)]);
        let untyped_agg = streams(&[2, 2]);
        assert_eq!(locate(Some(&[]), Some(&[2, 2])), Some((0, 2)));
        assert_eq!(
            locate_tap_input_streams_if_stable(Some(&empty), Some(&gained), Some(&untyped_agg)),
            None
        );
        assert_eq!(
            locate_tap_input_streams_if_stable(Some(&empty), None, Some(&untyped_agg)),
            None
        );
        assert_eq!(
            locate_tap_input_streams_if_stable(None, None, Some(&streams(&[2]))),
            None
        );
        let headset = typed(&[(1, MIC)]);
        assert_eq!(
            locate_tap_input_streams_if_stable(
                Some(&headset),
                Some(&headset),
                Some(&typed(&[(1, MIC), (2, 0)]))
            ),
            Some((1, 1))
        );
        assert_eq!(
            locate_tap_input_streams_if_stable(Some(&empty), Some(&empty), Some(&streams(&[2]))),
            Some((0, 1))
        );
    }

    #[test]
    fn stream_usage_enables_only_the_tap_range() {
        assert_eq!(tap_only_stream_usage(3, 2, 1), vec![0, 0, 1]);
        assert_eq!(tap_only_stream_usage(4, 1, 2), vec![0, 1, 1, 0]);
        assert_eq!(tap_only_stream_usage(1, 0, 1), vec![1]);
    }
}
