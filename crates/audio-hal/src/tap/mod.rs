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
use std::sync::atomic::Ordering;

use cidre::{arc, core_audio as ca};
use meow_sound_dsp::{
    EQ_BAND_COUNT, VuReading, denoise_strength_is_active, denoise_supports_sample_rate,
    sanitize_denoise_strength,
};
use tracing::debug;

use crate::au::{
    AuComponentId, AuEffectChain, AuSlotHandle, AuSlotSpec, AuSlotStatus, MAX_AU_FRAMES,
};
use crate::device::{OwnedAggregateDevice, OwnedProcessTap};
use crate::error::{HalError, Result};

mod io_proc;
mod lifecycle;
mod streams;

use self::io_proc::{IoProcContext, RtDenoiser, RtShared};
use self::lifecycle::build_ns_process_array;

/// Telemetry snapshot read by the engine watchdog and UI (only while popover is open).
#[derive(Debug, Clone, Copy, Default)]
pub struct TapTelemetry {
    pub heartbeat: u64,
    pub consecutive_zero_buffers: u32,
    pub unsupported_layout: bool,
    pub vu: VuReading,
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
