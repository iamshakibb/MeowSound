use std::ffi::c_void;
use std::ptr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicPtr, AtomicU32, AtomicU64, Ordering};

use cidre::{cat, os};
use meow_sound_dsp::{
    AtomicDenoiseParams, AtomicEqParams, AtomicGainParams, AtomicVuMeter, TapDspProcessor,
    VoiceDenoiser, balance_gains,
};

use crate::au::{AppleSoundIsolationDenoiser, AuEffectChain, MAX_AU_FRAMES};

/// Raw Core Audio `AudioBuffer` C layout matching `<CoreAudioTypes/CoreAudioBaseTypes.h>`.
#[repr(C)]
struct RawAudioBuffer {
    number_channels: u32,
    data_byte_size: u32,
    data: *mut c_void,
}

/// Raw Core Audio `AudioBufferList` header (flexible array of `RawAudioBuffer`).
#[repr(C)]
pub(super) struct RawAudioBufferList {
    number_buffers: u32,
    buffers: [RawAudioBuffer; 1],
}

/// Real-time voice denoiser backend owned by `IoProcContext` (allocated & dropped off-RT).
///
/// Prefers Apple's native `AUSoundIsolation` (`aufx/vois/appl`), which cancels
/// mouse clicks, running water, traffic, and non-stationary room noise while preserving speech,
/// and automatically falls back to pure-Rust RNNoise (`VoiceDenoiser`) if unavailable.
#[derive(Debug)]
pub(super) enum RtDenoiser {
    AppleSoundIsolation(AppleSoundIsolationDenoiser),
    Rnnoise(VoiceDenoiser),
}

impl RtDenoiser {
    pub(super) fn new(sample_rate_hz: f32, initial_strength: f32, staging_frames: usize) -> Self {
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

    /// Wet mix of Apple's voice isolation, `0.0` when this denoiser does not run it.
    #[inline]
    fn voice_isolation_mix(&self, params: &AtomicDenoiseParams) -> f32 {
        match self {
            Self::AppleSoundIsolation(d) => d.mix(params),
            Self::Rnnoise(_) => 0.0,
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
        isolation_mix: f32,
    ) {
        match self {
            Self::AppleSoundIsolation(d) => d.process_staged_in_place(frames, isolation_mix),
            Self::Rnnoise(d) => d.process_staged_in_place(frames, mono_source, params),
        }
    }
}

/// Shared atomic state bridging the control/UI thread and the real-time audio `IOProc`.
pub(super) struct RtShared {
    pub(super) params: AtomicGainParams,
    pub(super) eq_params: AtomicEqParams,
    pub(super) denoise_params: AtomicDenoiseParams,
    /// Control->RT lock-free mailbox for hot-installing a pre-allocated `RtDenoiser`
    /// onto an already-running tap without tearing down the Core Audio session.
    pub(super) pending_denoiser: AtomicPtr<RtDenoiser>,
    /// RT->Control lock-free mailbox for retiring a disabled `RtDenoiser` so its memory/AU is
    /// reclaimed strictly off the real-time thread.
    pub(super) retired_denoiser: AtomicPtr<RtDenoiser>,
    /// True when Voice Denoise is actively processing audio on the RT topology.
    pub(super) denoise_live: AtomicBool,
    pub(super) meter: AtomicVuMeter,
    pub(super) heartbeat: AtomicU64,
    pub(super) consecutive_zeros: AtomicU32,
    pub(super) unsupported_layout: AtomicBool,
    /// Latched true on the RT thread as soon as ANY non-zero raw input sample arrives,
    /// regardless of effective mute/gain, so positive TCC permission evidence is never lost.
    pub(super) ever_saw_nonzero_input: AtomicBool,
    /// Set true before stopping/destroying the IOProc so a late callback immediately exits.
    pub(super) disarmed: AtomicBool,
}

pub(super) const MAX_STACKED_OUT_BUFS: usize = 16;

/// Channel mapping role for each output buffer exposed by a stacked Multi-Device aggregate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum StackedOutRole {
    MonoMix,
    StereoInterleaved,
    PlanarLeft,
    PlanarRight,
    Zero,
}

/// Owned RT context pinned on the heap for the lifetime of the `IOProc`.
pub(super) struct IoProcContext {
    pub(super) shared: Arc<RtShared>,
    pub(super) dsp: TapDspProcessor,
    /// Optional real-time neural voice denoiser (allocated off-RT and hot-swapped lock-free).
    pub(super) denoiser: Option<Box<RtDenoiser>>,
    /// Displaced denoiser waiting for `retired_denoiser` to free up so it is handed back to the
    /// control thread instead of being dropped (or leaked) on the RT thread.
    pub(super) parked_denoiser: Option<Box<RtDenoiser>>,
    /// Optional real-time Audio Unit effect chain (pre-allocated on control thread).
    pub(super) au_chain: Option<AuEffectChain>,
    /// First input buffer index belonging to our process tap (after any disabled hardware inputs).
    pub(super) tap_input_start: usize,
    /// Number of input buffers belonging to our process tap.
    pub(super) tap_input_count: usize,
    /// True when this aggregate mirrors audio across multiple stacked output sub-devices.
    pub(super) is_stacked: bool,
    /// Per-output-buffer roles derived from sub-device stream layouts when `is_stacked` is true.
    pub(super) stacked_buf_roles: [StackedOutRole; MAX_STACKED_OUT_BUFS],
    pub(super) stacked_buf_role_count: usize,
}

/// Enables flush-to-zero (plus denormals-are-zero on x86_64) for the current thread and restores
/// the previous floating-point control state on drop.
#[derive(Debug)]
struct FlushDenormalsGuard {
    saved: usize,
}

impl FlushDenormalsGuard {
    #[cfg(target_arch = "aarch64")]
    const FLAGS: usize = 1 << 24;
    #[cfg(target_arch = "x86_64")]
    const FLAGS: usize = 0x8040;

    #[inline]
    fn enable() -> Self {
        let saved = read_fp_control();
        write_fp_control(saved | Self::FLAGS);
        Self { saved }
    }
}

impl Drop for FlushDenormalsGuard {
    #[inline]
    fn drop(&mut self) {
        write_fp_control(self.saved);
    }
}

#[cfg(target_arch = "aarch64")]
#[inline]
fn read_fp_control() -> usize {
    let fpcr: usize;
    // SAFETY: reading FPCR has no side effects.
    unsafe { std::arch::asm!("mrs {}, fpcr", out(reg) fpcr, options(nomem, nostack)) };
    fpcr
}

#[cfg(target_arch = "aarch64")]
#[inline]
fn write_fp_control(fpcr: usize) {
    // SAFETY: only changes this thread's FP control bits; callers restore the saved value.
    unsafe { std::arch::asm!("msr fpcr, {}", in(reg) fpcr, options(nostack)) };
}

#[cfg(target_arch = "x86_64")]
#[inline]
fn read_fp_control() -> usize {
    let mut mxcsr: u32 = 0;
    // SAFETY: `stmxcsr` stores the 32-bit MXCSR into the local.
    unsafe {
        std::arch::asm!("stmxcsr [{}]", in(reg) &raw mut mxcsr, options(nostack, preserves_flags));
    }
    mxcsr as usize
}

#[cfg(target_arch = "x86_64")]
#[inline]
fn write_fp_control(mxcsr: usize) {
    let mxcsr = mxcsr as u32;
    // SAFETY: only changes this thread's SSE control bits; callers restore the saved value.
    unsafe {
        std::arch::asm!("ldmxcsr [{}]", in(reg) &raw const mxcsr, options(nostack, preserves_flags));
    }
}

/// Real-time audio callback: ZERO heap allocations, ZERO locks, ZERO syscalls, ZERO Obj-C.
pub(super) unsafe extern "C" fn tap_io_proc(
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
    let _flush_denormals = FlushDenormalsGuard::enable();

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
    let mut isolation_mix = ctx
        .denoiser
        .as_ref()
        .map_or(0.0, |d| d.voice_isolation_mix(&ctx.shared.denoise_params));
    let mut au_active = false;
    if stereo_fx_topology_ok && let Some(ref mut au) = ctx.au_chain {
        isolation_mix = au.merge_voice_isolation(isolation_mix);
        au_active = au.is_active_or_fading();
    }

    ctx.shared.denoise_live.store(
        denoise_active && ctx.shared.denoise_params.effective_mix() > 0.0,
        Ordering::Relaxed,
    );

    let stats = if denoise_active || au_active {
        process_with_stereo_effects(
            ctx,
            in_bufs,
            out_bufs,
            denoise_active,
            au_active,
            isolation_mix,
        )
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
/// 3. Optional hosted Audio Unit effect chain (`AuEffectChain`, fail-open), minus voice isolation
///    slots that Voice Denoise covers at `isolation_mix`.
/// 4. 10-band EQ + mono/balance + perceptual gain + soft-limiter (`TapDspProcessor`) + fan-out
///    to any Core Audio output topology (interleaved, planar, or stacked Output Groups).
fn process_with_stereo_effects(
    ctx: &mut IoProcContext,
    in_bufs: &[RawAudioBuffer],
    out_bufs: &mut [RawAudioBuffer],
    denoise_active: bool,
    au_active: bool,
    isolation_mix: f32,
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
        // - Combined Denoise + AU stages into `denoiser`, denoises, then feeds `au_chain`.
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
            denoiser.process_staged_in_place(
                chunk,
                mono_source,
                &ctx.shared.denoise_params,
                isolation_mix,
            );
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::au::{SOUND_ISOLATION_MODE_VOICE, isolation_slot};
    use crate::tap::lifecycle::append_member_output_roles;

    #[test]
    fn flush_denormals_guard_flushes_subnormals_and_restores_on_drop() {
        let halve = || std::hint::black_box(f32::MIN_POSITIVE) / std::hint::black_box(2.0);
        assert!(halve() > 0.0);
        let before = read_fp_control();
        {
            let _guard = FlushDenormalsGuard::enable();
            assert_eq!(halve(), 0.0);
        }
        assert_eq!(read_fp_control(), before);
        assert!(halve() > 0.0);
    }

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

    fn stereo_fx_context(
        denoise: f32,
        denoiser: Box<RtDenoiser>,
        au: Option<AuEffectChain>,
    ) -> IoProcContext {
        IoProcContext {
            shared: Arc::new(RtShared {
                params: AtomicGainParams::new(1.0, false),
                eq_params: AtomicEqParams::default(),
                denoise_params: AtomicDenoiseParams::new(true, denoise),
                pending_denoiser: AtomicPtr::new(ptr::null_mut()),
                retired_denoiser: AtomicPtr::new(ptr::null_mut()),
                denoise_live: AtomicBool::new(false),
                meter: AtomicVuMeter::new(),
                heartbeat: AtomicU64::new(0),
                consecutive_zeros: AtomicU32::new(0),
                unsupported_layout: AtomicBool::new(false),
                ever_saw_nonzero_input: AtomicBool::new(false),
                disarmed: AtomicBool::new(false),
            }),
            dsp: TapDspProcessor::new(1.0, 48_000.0),
            denoiser: Some(denoiser),
            parked_denoiser: None,
            au_chain: au,
            tap_input_start: 0,
            tap_input_count: 1,
            is_stacked: false,
            stacked_buf_roles: [StackedOutRole::Zero; MAX_STACKED_OUT_BUFS],
            stacked_buf_role_count: 0,
        }
    }

    /// Runs one 512-frame interleaved stereo callback and returns its output.
    fn run_stereo_callback(ctx: &mut IoProcContext, input: &mut [f32; 1024]) -> [f32; 1024] {
        let mut output = [0.0_f32; 1024];
        let list = |data: &mut [f32; 1024]| RawAudioBufferList {
            number_buffers: 1,
            buffers: [RawAudioBuffer {
                number_channels: 2,
                data_byte_size: std::mem::size_of::<[f32; 1024]>() as u32,
                data: data.as_mut_ptr().cast(),
            }],
        };
        let in_list = list(input);
        let mut out_list = list(&mut output);
        // SAFETY: every pointer references a live local buffer or the context for this call.
        let status = unsafe {
            tap_io_proc(
                0,
                ptr::null(),
                std::ptr::addr_of!(in_list),
                ptr::null(),
                std::ptr::addr_of_mut!(out_list),
                ptr::null(),
                std::ptr::from_mut(ctx).cast(),
            )
        };
        assert_eq!(status, os::Status::NO_ERR);
        output
    }

    #[test]
    fn voice_denoise_with_an_isolation_slot_runs_the_model_once() {
        let isolation = |mix: f32| {
            AppleSoundIsolationDenoiser::try_new(48_000.0, mix)
                .map(|d| Box::new(RtDenoiser::AppleSoundIsolation(d)))
        };
        let (Some(both), Some(single)) = (isolation(0.5), isolation(0.75)) else {
            return;
        };
        let (chain, _) = AuEffectChain::build(
            &[isolation_slot(50.0, SOUND_ISOLATION_MODE_VOICE)],
            48_000.0,
        );
        let mut both = stereo_fx_context(0.5, both, chain);
        let mut single = stereo_fx_context(0.75, single, None);

        let mut seed = 7_u32;
        for callback in 0..100 {
            let mut input = [0.0_f32; 1024];
            for frame in input.as_chunks_mut::<2>().0 {
                seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                frame.fill(((seed >> 8) as f32 / 16_777_216.0 - 0.5) * 0.2);
            }
            let got = run_stereo_callback(&mut both, &mut input);
            let want = run_stereo_callback(&mut single, &mut input);
            // The slot fades out within the first callback.
            if callback > 0 {
                let slot_runs = both
                    .au_chain
                    .as_ref()
                    .is_some_and(AuEffectChain::is_active_or_fading);
                assert!(
                    !slot_runs,
                    "the slot repeats the model in callback {callback}"
                );
                for (g, w) in got.iter().zip(&want) {
                    assert!((g - w).abs() < 1e-4, "callback {callback}: {g} vs {w}");
                }
            }
        }

        // Turning Voice Denoise off hands the work back to the slot.
        both.shared.denoise_params.set(false, 0.5);
        for callback in 0..20 {
            let output = run_stereo_callback(&mut both, &mut [0.1_f32; 1024]);
            // Until the slot has output of its own, the app's sound must keep playing.
            if (1..6).contains(&callback) {
                assert!(output.iter().all(|s| *s > 0.09), "gap in {callback}");
            }
        }
        assert!(both.denoiser.is_none(), "idle denoiser must be retired");
        assert!(
            both.au_chain
                .as_ref()
                .is_some_and(AuEffectChain::is_active_or_fading)
        );
        drop(take_mailbox(&both.shared.retired_denoiser));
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
        let current = rnnoise_box();
        let current_addr = std::ptr::from_ref::<RtDenoiser>(&current);
        let mut ctx = stereo_fx_context(1.0, current, None);
        let shared = Arc::clone(&ctx.shared);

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
}
