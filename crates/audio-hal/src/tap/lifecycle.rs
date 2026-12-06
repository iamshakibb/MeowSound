use std::ffi::c_void;
use std::ptr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicPtr, AtomicU32, AtomicU64, Ordering};

use cidre::{arc, cat, cf, core_audio as ca, ns, os};
use meow_sound_dsp::{
    AtomicDenoiseParams, AtomicEqParams, AtomicGainParams, AtomicVuMeter, TapDspProcessor,
    denoise_strength_is_active, denoise_supports_sample_rate, sanitize_denoise_strength,
};
use tracing::{debug, warn};

use crate::au::{AuComponentId, AuEffectChain, AuInstantiation, MAX_AU_FRAMES};
use crate::device::{
    OwnedAggregateDevice, OwnedProcessTap, PRIVATE_AGG_UID_PREFIX, is_meowsound_group_uid,
    is_meowsound_private_agg_uid, resolve_device_by_uid, stream_layout,
};
use crate::error::{HalError, K_AUDIO_HARDWARE_BAD_OBJECT_ERROR, Result};

use super::io_proc::{
    IoProcContext, MAX_STACKED_OUT_BUFS, RawAudioBufferList, RtDenoiser, RtShared, StackedOutRole,
    tap_io_proc,
};
use super::streams::{
    configure_tap_only_input_stream_usage, hardware_input_layout, input_stream_descs,
    locate_tap_input_streams_if_stable, tap_only_stream_usage,
};
use super::{PrebuiltAuChain, ProcessTapSession, TapInitialDsp};

/// `kAudioHardwareBadDeviceError` (`'!dev'`). With `'!obj'` it indicates the target device no
/// longer exists, so the IOProc cannot fire again even if `AudioDeviceDestroyIOProcID` failed.
const K_AUDIO_HARDWARE_BAD_DEVICE_ERR: i32 = u32::from_be_bytes(*b"!dev") as i32;

fn is_ioproc_detached(status: i32) -> bool {
    status == 0
        || status == K_AUDIO_HARDWARE_BAD_OBJECT_ERROR
        || status == K_AUDIO_HARDWARE_BAD_DEVICE_ERR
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
    pub(super) fn AudioObjectSetPropertyData(
        in_object_id: u32,
        in_address: *const ca::PropAddr,
        in_qualifier_data_size: u32,
        in_qualifier_data: *const c_void,
        in_data_size: u32,
        in_data: *const c_void,
    ) -> i32;
}

impl ProcessTapSession {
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

pub(super) fn build_ns_process_array(ids: &[u32]) -> arc::R<ns::Array<ns::Number>> {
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
pub(super) fn append_member_output_roles(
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
