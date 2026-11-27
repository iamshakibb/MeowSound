//! RAII macOS Core Audio Process Tap + Private Aggregate Device + lock-free RT IOProc.
//!
//! Architecture per tapped application:
//! 1. `CATapDescription` targeting the app's `AudioObjectID`s with `MuttedWhenTapped`
//!    so the app's direct hardware output is muted ONLY while our IOProc is actively running.
//!    If SoundMix quits or crashes, macOS instantly unmutes the app (fail-open).
//! 2. Private `AggregateDevice` combining the target hardware output sub-device (resolved
//!    live by UID) and our tap (with drift compensation enabled). `tap_auto_start` is
//!    explicitly `false` so `AudioDeviceStart` never blocks the mixer control thread.
//! 3. `kAudioDevicePropertyIOProcStreamUsage` (`INPUT` scope) disables ALL hardware input
//!    streams on duplex destinations (AirPods, Bluetooth headsets, USB interfaces) BEFORE
//!    `AudioDeviceStart`, so microphones are NEVER activated and the IOProc reads strictly
//!    from the identified tap input stream range (`tap_input_start..tap_input_end`).
//! 4. Lock-free, allocation-free `IOProc` handling all 4 buffer topologies at buffer
//!    granularity (interleaved↔interleaved, planar↔planar, interleaved→planar, planar→interleaved).

use std::ffi::c_void;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};

use cidre::{arc, cat, cf, core_audio as ca, ns, os};
use sound_mix_dsp::{AtomicGainParams, AtomicVuMeter, TapDspProcessor, VuReading};
use tracing::debug;

use crate::device::resolve_device_by_uid;
use crate::error::{HalError, Result};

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

/// Shared atomic state bridging the control/UI thread and the real-time audio `IOProc`.
struct RtShared {
    params: AtomicGainParams,
    meter: AtomicVuMeter,
    heartbeat: AtomicU64,
    consecutive_zeros: AtomicU32,
    unsupported_layout: AtomicBool,
}

/// Owned RT context pinned on the heap for the lifetime of the `IOProc`.
struct IoProcContext {
    shared: Arc<RtShared>,
    dsp: TapDspProcessor,
    /// First input buffer index belonging to our process tap (after any disabled hardware inputs).
    tap_input_start: usize,
    /// Number of input buffers belonging to our process tap.
    tap_input_count: usize,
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
    // which stops & destroys this IOProc before freeing the box. Core Audio serializes
    // invocations of a single IOProcID on one real-time thread.
    let ctx = unsafe { &mut *in_client_data.cast::<IoProcContext>() };
    ctx.shared.heartbeat.fetch_add(1, Ordering::Relaxed);

    // SAFETY: `out_output_data` is a valid Core Audio `AudioBufferList` for this callback.
    let out_count = unsafe { (*out_output_data).number_buffers as usize };
    if out_count == 0 {
        return os::Status::NO_ERR;
    }
    // SAFETY: Core Audio guarantees `number_buffers` contiguous `RawAudioBuffer` entries.
    let out_bufs = unsafe {
        std::slice::from_raw_parts_mut((*out_output_data).buffers.as_mut_ptr(), out_count)
    };

    if in_input_data.is_null() {
        zero_all_outputs(out_bufs);
        return os::Status::NO_ERR;
    }

    // SAFETY: `in_input_data` is a valid Core Audio `AudioBufferList` for this callback.
    let total_in = unsafe { (*in_input_data).number_buffers as usize };
    if total_in == 0 || ctx.tap_input_start >= total_in {
        zero_all_outputs(out_bufs);
        ctx.shared.unsupported_layout.store(true, Ordering::Relaxed);
        return os::Status::NO_ERR;
    }
    // SAFETY: Core Audio guarantees `total_in` contiguous `RawAudioBuffer` entries.
    let all_in_bufs =
        unsafe { std::slice::from_raw_parts((*in_input_data).buffers.as_ptr(), total_in) };

    let tap_end = (ctx.tap_input_start + ctx.tap_input_count).min(total_in);
    let in_bufs = &all_in_bufs[ctx.tap_input_start..tap_end];
    let in_count = in_bufs.len();
    if in_count == 0 {
        zero_all_outputs(out_bufs);
        ctx.shared.unsupported_layout.store(true, Ordering::Relaxed);
        return os::Status::NO_ERR;
    }

    let stats = if in_count == 1 && out_count == 1 {
        process_single_to_single(ctx, &in_bufs[0], &mut out_bufs[0])
    } else if in_count >= 2 && out_count >= 2 {
        if out_bufs.iter().all(|b| b.number_channels <= 1) {
            process_planar_to_planar(ctx, in_bufs, out_bufs)
        } else if out_bufs[0].number_channels >= 2 {
            // Multi-stream interleaved output device: write stereo into stream 0, zero rest.
            let (first, rest) = out_bufs.split_at_mut(1);
            zero_all_outputs(rest);
            process_planar_to_interleaved(ctx, in_bufs, &mut first[0])
        } else {
            zero_all_outputs(out_bufs);
            ctx.shared.unsupported_layout.store(true, Ordering::Relaxed);
            return os::Status::NO_ERR;
        }
    } else if in_count == 1 && out_count >= 2 {
        if out_bufs.iter().all(|b| b.number_channels <= 1) {
            process_interleaved_to_planar(ctx, &in_bufs[0], out_bufs)
        } else if out_bufs[0].number_channels >= 2 {
            // Destination exposes multiple interleaved streams (e.g. 2x stereo streams):
            // write interleaved stereo frames cleanly to stream 0 and zero secondary streams.
            let (first, rest) = out_bufs.split_at_mut(1);
            zero_all_outputs(rest);
            process_single_to_single(ctx, &in_bufs[0], &mut first[0])
        } else {
            zero_all_outputs(out_bufs);
            ctx.shared.unsupported_layout.store(true, Ordering::Relaxed);
            return os::Status::NO_ERR;
        }
    } else if in_count >= 2 && out_count == 1 {
        process_planar_to_interleaved(ctx, in_bufs, &mut out_bufs[0])
    } else {
        zero_all_outputs(out_bufs);
        ctx.shared.unsupported_layout.store(true, Ordering::Relaxed);
        return os::Status::NO_ERR;
    };

    ctx.shared
        .consecutive_zeros
        .store(stats.consecutive_zero_buffers, Ordering::Relaxed);
    os::Status::NO_ERR
}

fn process_single_to_single(
    ctx: &mut IoProcContext,
    in_b: &RawAudioBuffer,
    out_b: &mut RawAudioBuffer,
) -> sound_mix_dsp::processor::BufferStats {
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
            &ctx.shared.meter,
        )
    } else {
        // Buffer-granularity channel remap (e.g., stereo tap -> mono Bluetooth HFP or multi-ch DAC).
        let frames = (in_slice.len() / in_ch).min(out_slice.len() / out_ch);
        let target = ctx.shared.params.effective_target();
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
            let (in_l, out_l) = TapDspProcessor::shape_sample(raw_l, gain);
            let (in_r, out_r) = TapDspProcessor::shape_sample(raw_r, gain);
            in_peak = in_peak.max(in_l).max(in_r);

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
) -> sound_mix_dsp::processor::BufferStats {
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
    // Zero any extra hardware output buffers beyond MAX_CH.
    for b in out_bufs.iter_mut().skip(n_out) {
        zero_single_output(b);
    }

    ctx.dsp.process_planar(
        &in_slices[..n_in],
        &mut out_slices[..n_out],
        &ctx.shared.params,
        &ctx.shared.meter,
    )
}

fn process_interleaved_to_planar(
    ctx: &mut IoProcContext,
    in_b: &RawAudioBuffer,
    out_bufs: &mut [RawAudioBuffer],
) -> sound_mix_dsp::processor::BufferStats {
    if in_b.data.is_null() {
        zero_all_outputs(out_bufs);
        return ctx.dsp.finish_buffer(0.0, 0.0, 0.0, &ctx.shared.meter);
    }
    let in_ch = in_b.number_channels.max(1) as usize;
    let in_len = (in_b.data_byte_size as usize) / std::mem::size_of::<f32>();
    // SAFETY: Valid float32 PCM input slice for callback lifetime.
    let in_slice = unsafe { std::slice::from_raw_parts(in_b.data.cast::<f32>(), in_len) };
    let frames = in_len / in_ch;

    // Zero all output buffers beyond stereo L/R.
    let out_active = out_bufs.len().min(2);
    for b in out_bufs.iter_mut().skip(out_active) {
        zero_single_output(b);
    }

    let target = ctx.shared.params.effective_target();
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
        let (in_l, out_l) = TapDspProcessor::shape_sample(raw_l, gain);
        let (in_r, out_r) = TapDspProcessor::shape_sample(raw_r, gain);
        in_peak = in_peak.max(in_l).max(in_r);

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
) -> sound_mix_dsp::processor::BufferStats {
    if out_b.data.is_null() {
        return ctx.dsp.finish_buffer(0.0, 0.0, 0.0, &ctx.shared.meter);
    }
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
        let (abs_l, out_l) = TapDspProcessor::shape_sample(raw_l, gain);
        let (abs_r, out_r) = TapDspProcessor::shape_sample(raw_r, gain);
        in_peak = in_peak.max(abs_l).max(abs_r);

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

/// Disables all non-tap hardware input streams on the aggregate device via
/// `kAudioDevicePropertyIOProcStreamUsage` so duplex headsets/interfaces never open
/// their microphone or pollute the IOProc input buffer list.
fn configure_tap_only_input_stream_usage(
    agg_device_id: u32,
    io_proc_id: *mut c_void,
    hw_input_streams: usize,
    total_input_streams: usize,
) -> Result<()> {
    if total_input_streams == 0 {
        return Ok(());
    }
    // Layout of C struct `AudioHardwareIOProcStreamUsage`:
    //   mIOProc: *mut c_void (8 bytes on 64-bit)
    //   mNumberStreams: u32  (4 bytes)
    //   mStreamIsOn: [u32; total_input_streams] (4 bytes * N)
    let ptr_size = std::mem::size_of::<*mut c_void>();
    let u32_size = std::mem::size_of::<u32>();
    let header_size = ptr_size + u32_size;
    let total_size = header_size + total_input_streams * u32_size;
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
        for idx in 0..total_input_streams {
            // Hardware input streams (0..hw_input_streams) -> OFF (0).
            // Tap input streams (hw_input_streams..total_input_streams) -> ON (1).
            let enabled: u32 = u32::from(idx >= hw_input_streams);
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
///
/// Dropping this struct guarantees clean tear-down in strict reverse order:
/// 1. `AudioDeviceStop`
/// 2. `AudioDeviceDestroyIOProcID`
/// 3. Free `IoProcContext`
/// 4. Destroy private `AggregateDevice`
/// 5. Destroy `TapGuard` (macOS immediately restores untouched direct audio!)
pub struct ProcessTapSession {
    app_key: String,
    output_uid: String,
    process_obj_ids: Vec<u32>,
    shared: Arc<RtShared>,
    ctx_ptr: *mut IoProcContext,
    io_proc_id: *mut c_void,
    agg_device_id: u32,
    _agg_device: ca::AggregateDevice,
    tap: ca::TapGuard,
    tap_desc: arc::R<ca::TapDesc>,
}

// SAFETY: `ProcessTapSession` is only mutated on the engine control thread;
// `ctx_ptr` is accessed exclusively by Core Audio's RT thread while running and freed in Drop
// only after `AudioDeviceStop` + `AudioDeviceDestroyIOProcID` complete synchronously.
unsafe impl Send for ProcessTapSession {}

impl std::fmt::Debug for ProcessTapSession {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProcessTapSession")
            .field("app_key", &self.app_key)
            .field("output_uid", &self.output_uid)
            .field("process_obj_ids", &self.process_obj_ids)
            .field("agg_device_id", &self.agg_device_id)
            .finish_non_exhaustive()
    }
}

impl ProcessTapSession {
    /// Creates and starts a live process tap for `process_obj_ids` routed to `output_uid`.
    pub fn start(
        app_key: String,
        process_obj_ids: Vec<u32>,
        output_uid: String,
        initial_gain: f32,
        initial_muted: bool,
    ) -> Result<Self> {
        if process_obj_ids.is_empty() {
            return Err(HalError::EmptyProcessList);
        }

        let output_device = resolve_device_by_uid(&output_uid)?;
        let sample_rate = output_device.nominal_sample_rate().unwrap_or(48_000.0) as f32;
        // Count any input streams on the destination sub-device so we can disable them
        // via IOProcStreamUsage and locate the tap input stream cleanly after them.
        let hw_input_streams = output_device
            .input_stream_cfg()
            .map_or(0, |cfg| cfg.number_buffers());

        let ns_procs = build_ns_process_array(&process_obj_ids);
        let mut tap_desc = ca::TapDesc::with_stereo_mixdown_of_processes(&ns_procs);
        tap_desc.set_private(true);
        tap_desc.set_mute_behavior(ca::TapMuteBehavior::MuttedWhenTapped);

        let tap = tap_desc
            .create_process_tap()
            .map_err(|e| HalError::from_status(e.0.get(), "create_process_tap"))?;
        let tap_uid = tap
            .uid()
            .map_err(|e| HalError::from_status(e.0.get(), "tap.uid"))?;

        let out_uid_cf = cf::String::from_str(&output_uid);
        let sub_device = cf::DictionaryOf::with_keys_values(
            &[ca::sub_device_keys::uid()],
            &[out_uid_cf.as_type_ref()],
        );
        let drift_key = cf::String::from_str("drift");
        let sub_tap = cf::DictionaryOf::with_keys_values(
            &[ca::sub_device_keys::uid(), drift_key.as_ref()],
            &[
                tap_uid.as_type_ref(),
                cf::Boolean::value_true().as_type_ref(),
            ],
        );

        let agg_uid_str = format!(
            "dev.soundmix.agg.{}.{}",
            sanitize_uid_fragment(&app_key),
            cf::Uuid::new().to_cf_string()
        );
        let agg_uid_cf = cf::String::from_str(&agg_uid_str);
        let agg_name_cf = cf::String::from_str(&format!("SoundMix Tap ({app_key})"));

        // Note: `tap_auto_start = false` so `AudioDeviceStart` NEVER blocks waiting
        // for an idle/paused app to begin emitting audio.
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
                cf::Boolean::value_false().as_type_ref(),
                cf::Boolean::value_false().as_type_ref(),
                agg_name_cf.as_type_ref(),
                out_uid_cf.as_type_ref(),
                agg_uid_cf.as_type_ref(),
                cf::ArrayOf::from_slice(&[sub_device.as_ref()]).as_type_ref(),
                cf::ArrayOf::from_slice(&[sub_tap.as_ref()]).as_type_ref(),
            ],
        );

        let agg_device = ca::AggregateDevice::with_desc(&agg_dict)
            .map_err(|e| HalError::from_status(e.0.get(), "AggregateDevice::with_desc"))?;
        let agg_device_id = agg_device.0.0;

        let total_input_streams = agg_device
            .input_stream_cfg()
            .map_or(hw_input_streams + 1, |cfg| cfg.number_buffers());
        let tap_input_start = hw_input_streams.min(total_input_streams);
        let tap_input_count = total_input_streams.saturating_sub(tap_input_start).max(1);

        let shared = Arc::new(RtShared {
            params: AtomicGainParams::new(initial_gain, initial_muted),
            meter: AtomicVuMeter::new(),
            heartbeat: AtomicU64::new(0),
            consecutive_zeros: AtomicU32::new(0),
            unsupported_layout: AtomicBool::new(false),
        });
        let effective_init = if initial_muted { 0.0 } else { initial_gain };
        let ctx_box = Box::new(IoProcContext {
            shared: Arc::clone(&shared),
            dsp: TapDspProcessor::new(effective_init, sample_rate),
            tap_input_start,
            tap_input_count,
        });
        let ctx_ptr = Box::into_raw(ctx_box);

        let mut io_proc_id: *mut c_void = std::ptr::null_mut();
        // SAFETY: `agg_device_id` is a live Core Audio aggregate device; `ctx_ptr` stays
        // valid until Drop stops and destroys `io_proc_id`.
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

        // Disable hardware mic streams on duplex outputs BEFORE starting IO.
        if hw_input_streams > 0
            && let Err(err) = configure_tap_only_input_stream_usage(
                agg_device_id,
                io_proc_id,
                hw_input_streams,
                total_input_streams,
            )
        {
            // SAFETY: Clean up the registered IOProc before reclaiming `ctx_ptr`.
            unsafe {
                let _ = AudioDeviceDestroyIOProcID(agg_device_id, io_proc_id);
                drop(Box::from_raw(ctx_ptr));
            }
            return Err(err);
        }

        // SAFETY: `io_proc_id` was just created and configured on `agg_device_id`.
        let start_status = unsafe { AudioDeviceStart(agg_device_id, io_proc_id) };
        if start_status != 0 {
            // SAFETY: Clean up the registered IOProc before reclaiming `ctx_ptr`.
            unsafe {
                let _ = AudioDeviceDestroyIOProcID(agg_device_id, io_proc_id);
                drop(Box::from_raw(ctx_ptr));
            }
            return Err(HalError::from_status(start_status, "AudioDeviceStart"));
        }

        debug!(
            app = %app_key,
            output = %output_uid,
            procs = ?process_obj_ids,
            sample_rate,
            hw_input_streams,
            total_input_streams,
            "Started ProcessTapSession"
        );

        Ok(Self {
            app_key,
            output_uid,
            process_obj_ids,
            shared,
            ctx_ptr,
            io_proc_id,
            agg_device_id,
            _agg_device: agg_device,
            tap,
            tap_desc,
        })
    }

    #[must_use]
    pub fn output_uid(&self) -> &str {
        &self.output_uid
    }

    #[must_use]
    pub fn process_obj_ids(&self) -> &[u32] {
        &self.process_obj_ids
    }

    /// Updates gain & mute lock-free (takes effect smoothly on the very next audio sample).
    pub fn set_gain_and_mute(&self, gain: f32, muted: bool) {
        self.shared.params.set(gain, muted);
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
        self.tap
            .set_desc(self.tap_desc.retained())
            .map_err(|e| HalError::from_status(e.0.get(), "tap.set_desc"))?;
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

    /// Reads watchdog health counters without draining VU peaks.
    #[must_use]
    pub fn watchdog_counters(&self) -> (u64, u32, bool) {
        (
            self.shared.heartbeat.load(Ordering::Relaxed),
            self.shared.consecutive_zeros.load(Ordering::Relaxed),
            self.shared.unsupported_layout.load(Ordering::Relaxed),
        )
    }
}

impl Drop for ProcessTapSession {
    fn drop(&mut self) {
        debug!(app = %self.app_key, output = %self.output_uid, "Stopping ProcessTapSession");
        // SAFETY: Stop and destroy IOProc synchronously before freeing `ctx_ptr`.
        // Core Audio guarantees no callback runs after `AudioDeviceDestroyIOProcID` returns.
        unsafe {
            if !self.io_proc_id.is_null() {
                let _ = AudioDeviceStop(self.agg_device_id, self.io_proc_id);
                let _ = AudioDeviceDestroyIOProcID(self.agg_device_id, self.io_proc_id);
                self.io_proc_id = std::ptr::null_mut();
            }
            if !self.ctx_ptr.is_null() {
                drop(Box::from_raw(self.ctx_ptr));
                self.ctx_ptr = std::ptr::null_mut();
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
