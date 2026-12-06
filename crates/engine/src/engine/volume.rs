use std::collections::HashSet;
use std::time::{Duration, Instant};

use meow_sound_dsp::{EQ_BAND_COUNT, combine_eq_bands};
use meow_sound_hal::{AudioDeviceInfo, DeviceKind};
use tracing::warn;

use crate::config::{AppRule, compose_effective_gain_and_mute};

use super::hal::{AudioHal, TapSession};
use super::taps::TAP_FADE_KEEPALIVE;
use super::{EngineRunner, HardwareControlState};

impl<H: AudioHal> EngineRunner<H> {
    pub(super) fn device_supports_eq(&self, uid: &str) -> bool {
        self.devices
            .iter()
            .find(|d| d.uid == uid)
            .is_some_and(AudioDeviceInfo::supports_device_eq)
    }

    pub(super) fn device_uses_software_volume(&self, uid: &str) -> bool {
        self.devices
            .iter()
            .find(|d| d.uid == uid)
            .is_some_and(AudioDeviceInfo::supports_software_volume)
    }

    pub(super) fn effective_gain_and_mute(
        &self,
        rule: &AppRule,
        target_output_uid: &str,
    ) -> (f32, bool) {
        let sw = self
            .device_uses_software_volume(target_output_uid)
            .then(|| self.config.device_software_volume_for(target_output_uid));
        compose_effective_gain_and_mute(rule.volume, rule.muted, sw)
    }

    /// Effective gain/mute for `app_key`'s live tap, composing device software volume only when
    /// the tap's route was verified.
    pub(super) fn tap_effective_gain(&self, app_key: &str, rule: &AppRule) -> Option<(f32, bool)> {
        let entry = self.taps.get(app_key)?;
        Some(if entry.verified_sw_route {
            self.effective_gain_and_mute(rule, entry.session.output_uid())
        } else {
            compose_effective_gain_and_mute(rule.volume, rule.muted, None)
        })
    }

    pub(super) fn push_tap_effective_gain(
        &self,
        app_key: &str,
        rule: &AppRule,
    ) -> Option<(f32, bool)> {
        let (gain, muted) = self.tap_effective_gain(app_key, rule)?;
        self.taps
            .get(app_key)?
            .session
            .set_gain_and_mute(gain, muted);
        Some((gain, muted))
    }

    /// Pushes updated software volume/mute lock-free ONLY to active taps whose route was verified
    /// against `uid`, never mutating ambiguous-route taps.
    fn push_software_volume_to_live_taps(&self, uid: &str) {
        for (app_key, entry) in &self.taps {
            if entry.verified_sw_route && entry.session.output_uid() == uid {
                let rule = self.config.rule_for(app_key);
                let (eff_vol, eff_muted) = self.effective_gain_and_mute(&rule, uid);
                entry.session.set_gain_and_mute(eff_vol, eff_muted);
            }
        }
    }

    /// Extends a tap's fade-out keep-alive deadline monotonically so concurrent transitions
    /// (e.g. mono + denoise + unity release) can never shorten each other's fade window.
    pub(super) fn extend_tap_keepalive(&mut self, app_key: &str, duration: Duration) {
        let deadline = Instant::now() + duration;
        self.tap_keepalive_until
            .entry(app_key.to_owned())
            .and_modify(|existing| {
                if deadline > *existing {
                    *existing = deadline;
                }
            })
            .or_insert(deadline);
    }

    /// Handles software volume/mute transitions smoothly: when returning to unity (`was_active && !now_active`),
    /// pushes unity gain and retains currently-tapped streams across the fade window so `GainSmoother` ramps
    /// back to `1.0` click-free before releasing software-only taps.
    pub(super) fn apply_software_volume_transition(
        &mut self,
        uid: &str,
        was_active: bool,
        now_active: bool,
    ) {
        if was_active && !now_active {
            self.push_software_volume_to_live_taps(uid);
            let matching: Vec<String> = self
                .taps
                .iter()
                .filter(|(_, entry)| entry.verified_sw_route && entry.session.output_uid() == uid)
                .map(|(k, _)| k.clone())
                .collect();
            for app_key in matching {
                self.extend_tap_keepalive(&app_key, TAP_FADE_KEEPALIVE);
            }
        } else if was_active == now_active {
            self.push_software_volume_to_live_taps(uid);
        } else {
            self.reconcile_taps(&HashSet::new());
        }
    }

    pub(super) fn toggle_software_output_mute_for(&mut self, uid: &str) {
        let was_active = self.config.device_software_volume_for(uid).is_active();
        let now_active = {
            let entry = self
                .config
                .device_software_volume
                .entry(uid.to_owned())
                .or_default();
            entry.muted = !entry.muted;
            entry.is_active()
        };
        self.save_config_now();
        self.apply_software_volume_transition(uid, was_active, now_active);
        self.publish_snapshot();
    }

    pub(super) fn step_software_output_volume_for(&mut self, uid: &str, delta: f32) {
        let was_active = self.config.device_software_volume_for(uid).is_active();
        let now_active = {
            let entry = self
                .config
                .device_software_volume
                .entry(uid.to_owned())
                .or_default();
            let next = (entry.volume + delta).clamp(0.0, 1.0);
            entry.volume = if next <= 0.005 { 0.0 } else { next };
            if delta > 0.0 && entry.volume > 0.005 {
                entry.muted = false;
            }
            entry.is_active()
        };
        self.mark_config_dirty();
        self.apply_software_volume_transition(uid, was_active, now_active);
        self.publish_snapshot();
    }

    pub(super) fn toggle_default_output_mute(&mut self) {
        let Ok(uid) = self.hal.default_device_uid(DeviceKind::Output) else {
            return;
        };
        if self.device_uses_software_volume(&uid) {
            self.toggle_software_output_mute_for(&uid);
        } else {
            let cur = self.hal.get_device_mute(&uid, false).unwrap_or(false);
            if let Err(err) = self.hal.set_device_mute(&uid, false, !cur) {
                warn!(%uid, error = %err, "Failed to toggle default output mute");
            }
            self.publish_snapshot();
        }
    }

    pub(super) fn step_default_output_volume(&mut self, delta: f32) {
        if !delta.is_finite() {
            return;
        }
        let Ok(uid) = self.hal.default_device_uid(DeviceKind::Output) else {
            return;
        };
        if self.device_uses_software_volume(&uid) {
            self.step_software_output_volume_for(&uid, delta);
        } else {
            let Ok(cur) = self.hal.get_device_volume(&uid, false) else {
                return;
            };
            let next = (cur + delta).clamp(0.0, 1.0);
            if let Err(err) = self.hal.set_device_volume(&uid, false, next) {
                warn!(%uid, error = %err, "Failed to step default output hardware volume");
                return;
            }
            if delta > 0.0 && next > 0.005 {
                let _ = self.hal.set_device_mute(&uid, false, false);
            }
            self.publish_snapshot();
        }
    }

    pub(super) fn effective_eq_for_output(
        &self,
        rule: &AppRule,
        target_output_uid: &str,
    ) -> (bool, [f32; EQ_BAND_COUNT]) {
        if !self.device_supports_eq(target_output_uid) {
            return combine_eq_bands(
                rule.eq_enabled,
                &rule.eq_bands_db,
                false,
                &[0.0; EQ_BAND_COUNT],
            );
        }
        let dev_eq = self.config.device_eq_for(target_output_uid);
        combine_eq_bands(
            rule.eq_enabled,
            &rule.eq_bands_db,
            dev_eq.enabled,
            &dev_eq.bands_db,
        )
    }

    /// Toggles hardware microphone mute (`kAudioDevicePropertyMute`) on the active default input.
    ///
    /// Never fakes a muted icon using volume scalar `0.0` (which on macOS microphones can be
    /// finite attenuation such as `-12 dB` or cover only a stereo pair on multichannel interfaces).
    pub(super) fn toggle_default_input_mute(&mut self) {
        if let Ok(uid) = self.hal.default_device_uid(DeviceKind::Input) {
            let Ok(cur) = self.hal.get_device_mute(&uid, true) else {
                warn!(%uid, "Default input device does not expose full-channel hardware mute");
                return;
            };
            if let Err(err) = self.hal.set_device_mute(&uid, true, !cur) {
                warn!(%uid, error = %err, "Failed to toggle default input hardware mute");
            }
            self.publish_snapshot();
        }
    }

    pub(super) fn current_hw_controls(hal: &H) -> HardwareControlState {
        let default_output_uid = hal.default_device_uid(DeviceKind::Output).ok();
        let default_input_uid = hal.default_device_uid(DeviceKind::Input).ok();
        let default_system_uid = hal.default_device_uid(DeviceKind::SystemAlert).ok();
        let output_volume_pct = default_output_uid
            .as_deref()
            .and_then(|u| hal.get_device_volume(u, false).ok())
            .map(|v| (v * 1000.0).round() as i32);
        let output_muted = default_output_uid
            .as_deref()
            .and_then(|u| hal.get_device_mute(u, false).ok());
        let input_volume = default_input_uid
            .as_deref()
            .and_then(|u| hal.get_device_volume(u, true).ok());
        let input_volume_pct = input_volume.map(|v| (v * 1000.0).round() as i32);
        let input_muted = default_input_uid
            .as_deref()
            .and_then(|u| hal.get_device_mute(u, true).ok());
        let alert_volume_pct = (hal.get_alert_volume() * 1000.0).round() as i32;
        HardwareControlState {
            default_output_uid,
            default_input_uid,
            default_system_uid,
            output_volume_pct,
            output_muted,
            input_volume_pct,
            input_muted,
            alert_volume_pct,
        }
    }
}
