//! Bluetooth-resilient Core Audio stacked Multi-Device Output Groups.
//!
//! Replaces SoundSource's fragile Output Groups ("Meow") with safe RAII stacked
//! `AudioAggregateDevice` sessions:
//! - Keyed strictly by stable member `DeviceUID`s (never transient `AudioObjectID`s).
//! - Automatically evicts offline members before calling Core Audio so disconnected
//!   Bluetooth headsets never fault `coreaudiod`.
//! - Ranks clock masters by hardware clock stability (`BuiltIn`/`Usb` > `DisplayPort`/`Hdmi` >
//!   `Virtual` > `AirPlay` > `Bluetooth`) and enables drift compensation on every secondary member.
//! - Sweeps orphaned public `dev.meowsound.group.*` (and legacy `dev.soundmix.group.*`) aggregates left by crashes or SIGKILL on startup.
//! - Detects Bluetooth 16 kHz HFP degradation and reports it cleanly to the UI/CLI.

use std::collections::HashSet;
use std::fs::{File, OpenOptions};
use std::os::fd::AsRawFd;
use std::path::Path;

use cidre::{cf, core_audio as ca};
use tracing::{debug, info};

use crate::device::{
    AudioDeviceInfo, GROUP_UID_PREFIX, LEGACY_GROUP_UID_PREFIX, TransportKind, group_uid_for_id,
    is_meowsound_group_uid, resolve_device_by_uid,
};
use crate::error::{HalError, Result};

#[link(name = "CoreAudio", kind = "framework")]
unsafe extern "C" {
    fn AudioHardwareDestroyAggregateDevice(in_device_id: u32) -> i32;
}

/// Non-blocking exclusive `flock` guard proving this engine process is the sole live owner
/// of MeowSound's persistent public Output Groups. Automatically released by the OS on crash/SIGKILL.
#[derive(Debug)]
pub struct GroupOwnerLock {
    _file: File,
}

impl GroupOwnerLock {
    /// Attempts to acquire an exclusive non-blocking lock at `lock_path`.
    /// Returns `None` if another live MeowSound engine already owns the lock.
    #[must_use]
    pub fn try_acquire(lock_path: &Path) -> Option<Self> {
        if let Some(parent) = lock_path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(lock_path)
            .ok()?;
        // SAFETY: `file.as_raw_fd()` is an open file descriptor owned by `file`.
        let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        if rc == 0 {
            Some(Self { _file: file })
        } else {
            None
        }
    }
}

fn is_live_cli_test_group(uid: &str) -> bool {
    let Some(rest) = uid
        .strip_prefix(GROUP_UID_PREFIX)
        .or_else(|| uid.strip_prefix(LEGACY_GROUP_UID_PREFIX))
        .and_then(|s| s.strip_prefix("cli-test-"))
    else {
        return false;
    };
    let Ok(pid) = rest.parse::<libc::pid_t>() else {
        return false;
    };
    if pid <= 0 {
        return false;
    }
    // SAFETY: `kill(pid, 0)` checks process existence without delivering any signal.
    let rc = unsafe { libc::kill(pid, 0) };
    rc == 0 || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

/// Resolved live-member plan for a configured Multi-Device Output Group.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GroupMemberPlan {
    /// Live eligible member UIDs ordered with the preferred clock master at index 0.
    pub live_ordered_uids: Vec<String>,
    /// Configured member UIDs that are currently offline or ineligible.
    pub offline_uids: Vec<String>,
    /// Names of live Bluetooth members currently degraded to `<= 16 kHz` HFP mono.
    pub bt_hfp_degraded_names: Vec<String>,
}

/// Lower rank = more stable clock master (wired/built-in beats AirPlay/Bluetooth).
fn clock_priority_rank(transport: TransportKind) -> u8 {
    match transport {
        TransportKind::BuiltIn => 0,
        TransportKind::Usb => 1,
        TransportKind::DisplayPort | TransportKind::Hdmi => 2,
        TransportKind::Virtual => 3,
        TransportKind::AirPlay => 4,
        TransportKind::Bluetooth | TransportKind::BluetoothLe => 5,
        TransportKind::Aggregate | TransportKind::Unknown => 6,
    }
}

/// Pure selection & clock-ordering planner for a Multi-Device Output Group.
///
/// Guarantees:
/// - Deduplicates `configured_uids` preserving user order within equal transport priority.
/// - Excludes offline devices and aggregate devices (prevents nested-aggregate faults).
/// - Places the most stable wired/built-in live device at index 0 (clock master).
#[must_use]
pub fn select_group_members(
    all_devices: &[AudioDeviceInfo],
    configured_uids: &[String],
) -> GroupMemberPlan {
    let mut seen = HashSet::new();
    let mut live_ranked: Vec<(u8, usize, &AudioDeviceInfo)> = Vec::new();
    let mut offline_uids = Vec::new();
    let mut bt_hfp_degraded_names = Vec::new();

    for (order_idx, uid) in configured_uids.iter().enumerate() {
        if !seen.insert(uid.as_str()) {
            continue;
        }
        match all_devices
            .iter()
            .find(|d| d.uid == *uid && d.is_eligible_group_member())
        {
            Some(dev) => {
                if dev.is_bluetooth() && dev.sample_rate <= 16_000.0 {
                    bt_hfp_degraded_names.push(dev.name.clone());
                }
                live_ranked.push((clock_priority_rank(dev.transport), order_idx, dev));
            }
            None => offline_uids.push(uid.clone()),
        }
    }

    live_ranked.sort_by_key(|(rank, idx, _)| (*rank, *idx));
    let live_ordered_uids = live_ranked
        .into_iter()
        .map(|(_, _, dev)| dev.uid.clone())
        .collect();

    GroupMemberPlan {
        live_ordered_uids,
        offline_uids,
        bt_hfp_degraded_names,
    }
}

/// Destroys orphaned public `dev.meowsound.group.*` (and legacy `dev.soundmix.group.*`) aggregates left behind in `coreaudiod`
/// by a previous crash, SIGKILL, or interrupted CLI `group-test`.
///
/// Requires a held `GroupOwnerLock` (so a second engine instance can never destroy an active
/// instance's groups) and skips any `cli-test-<pid>` aggregate whose CLI owner PID is still alive.
pub fn destroy_orphan_output_groups(_owner_lock: &GroupOwnerLock) -> Vec<String> {
    let Ok(devices) = ca::System::devices() else {
        return Vec::new();
    };
    let mut destroyed = Vec::new();
    for dev in devices {
        let Ok(uid_cf) = dev.uid() else {
            continue;
        };
        let uid = uid_cf.to_string();
        if !is_meowsound_group_uid(&uid) || is_live_cli_test_group(&uid) {
            continue;
        }
        // SAFETY: `dev.0.0` is an active Core Audio aggregate device owned by MeowSound's
        // UID namespace (`dev.meowsound.group.*` / legacy `dev.soundmix.group.*`) with no live owner process.
        let status = unsafe { AudioHardwareDestroyAggregateDevice(dev.0.0) };
        if status == 0 {
            info!(%uid, object_id = dev.0.0, "Swept orphaned MeowSound Output Group aggregate");
            destroyed.push(uid);
        }
    }
    destroyed
}

/// Active public Core Audio stacked Multi-Output Device managed by MeowSound.
///
/// Dropping this struct destroys the Core Audio `AggregateDevice` cleanly.
pub struct OutputGroupSession {
    group_id: String,
    uid: String,
    name: String,
    active_member_uids: Vec<String>,
    _agg_device: ca::AggregateDevice,
}

// SAFETY: `OutputGroupSession` is owned and mutated exclusively on the engine thread.
unsafe impl Send for OutputGroupSession {}

impl std::fmt::Debug for OutputGroupSession {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OutputGroupSession")
            .field("group_id", &self.group_id)
            .field("uid", &self.uid)
            .field("name", &self.name)
            .field("active_member_uids", &self.active_member_uids)
            .finish_non_exhaustive()
    }
}

impl OutputGroupSession {
    /// Creates a public stacked Multi-Output `AggregateDevice` for the given live member UIDs.
    ///
    /// `live_ordered_uids[0]` is used as the clock master; all subsequent members get
    /// Core Audio drift compensation enabled.
    pub fn create(group_id: String, name: String, live_ordered_uids: Vec<String>) -> Result<Self> {
        if live_ordered_uids.is_empty() {
            return Err(HalError::DeviceNotFound(format!(
                "output group '{name}' has no live members"
            )));
        }

        for member_uid in &live_ordered_uids {
            let _ = resolve_device_by_uid(member_uid)?;
        }

        let uid = group_uid_for_id(&group_id);
        let uid_cf = cf::String::from_str(&uid);
        let name_cf = cf::String::from_str(&name);
        let clock_uid_cf = cf::String::from_str(&live_ordered_uids[0]);

        let sub_dicts: Vec<_> = live_ordered_uids
            .iter()
            .enumerate()
            .map(|(idx, member_uid)| {
                let sub_uid_cf = cf::String::from_str(member_uid);
                if idx == 0 {
                    cf::DictionaryOf::with_keys_values(
                        &[ca::sub_device_keys::uid()],
                        &[sub_uid_cf.as_type_ref()],
                    )
                } else {
                    cf::DictionaryOf::with_keys_values(
                        &[
                            ca::sub_device_keys::uid(),
                            ca::sub_device_keys::drift_compensation(),
                        ],
                        &[
                            sub_uid_cf.as_type_ref(),
                            cf::Boolean::value_true().as_type_ref(),
                        ],
                    )
                }
            })
            .collect();
        let sub_refs: Vec<_> = sub_dicts.iter().map(AsRef::as_ref).collect();
        let sub_array = cf::ArrayOf::from_slice(&sub_refs);

        let agg_dict = cf::DictionaryOf::with_keys_values(
            &[
                ca::aggregate_device_keys::is_private(),
                ca::aggregate_device_keys::is_stacked(),
                ca::aggregate_device_keys::name(),
                ca::aggregate_device_keys::uid(),
                ca::aggregate_device_keys::main_sub_device(),
                ca::aggregate_device_keys::clock_device(),
                ca::aggregate_device_keys::sub_device_list(),
            ],
            &[
                cf::Boolean::value_false().as_type_ref(),
                cf::Boolean::value_true().as_type_ref(),
                name_cf.as_type_ref(),
                uid_cf.as_type_ref(),
                clock_uid_cf.as_type_ref(),
                clock_uid_cf.as_type_ref(),
                sub_array.as_type_ref(),
            ],
        );

        let agg_device = ca::AggregateDevice::with_desc(&agg_dict)
            .map_err(|e| HalError::from_status(e.0.get(), "OutputGroup::AggregateDevice"))?;

        debug!(
            group_id = %group_id,
            uid = %uid,
            name = %name,
            members = ?live_ordered_uids,
            "Created stacked Multi-Device Output Group"
        );

        Ok(Self {
            group_id,
            uid,
            name,
            active_member_uids: live_ordered_uids,
            _agg_device: agg_device,
        })
    }

    #[must_use]
    pub fn uid(&self) -> &str {
        &self.uid
    }

    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    #[must_use]
    pub fn active_member_uids(&self) -> &[String] {
        &self.active_member_uids
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mock_dev(uid: &str, name: &str, transport: TransportKind, sr: f64) -> AudioDeviceInfo {
        AudioDeviceInfo {
            uid: uid.into(),
            object_id: 1,
            name: name.into(),
            manufacturer: String::new(),
            transport,
            sample_rate: sr,
            input_channels: 0,
            output_channels: 2,
            is_alive: true,
            can_be_default_output: true,
            can_be_default_input: false,
            can_be_default_system: true,
            supports_output_volume: true,
            supports_input_volume: false,
        }
    }

    #[test]
    fn ranks_wired_clock_over_airplay_and_bt_evicts_offline_and_flags_bt_hfp() {
        let devices = vec![
            mock_dev(
                "bt-bud",
                "Demo Earbuds Pro",
                TransportKind::Bluetooth,
                16_000.0,
            ),
            mock_dev(
                "airplay-living",
                "Living Room HomePod",
                TransportKind::AirPlay,
                48_000.0,
            ),
            mock_dev("usb-dac", "USB DAC", TransportKind::Usb, 48_000.0),
            mock_dev(
                "BuiltInSpeakerDevice",
                "MacBook Pro Speakers",
                TransportKind::BuiltIn,
                48_000.0,
            ),
            mock_dev(
                "dev.meowsound.group.nested",
                "Other Group",
                TransportKind::Aggregate,
                48_000.0,
            ),
        ];
        let configured = vec![
            "bt-bud".into(),
            "airplay-living".into(),
            "missing-dac".into(),
            "usb-dac".into(),
            "BuiltInSpeakerDevice".into(),
            "dev.meowsound.group.nested".into(),
            "bt-bud".into(),
        ];

        let plan = select_group_members(&devices, &configured);
        assert_eq!(
            plan.live_ordered_uids,
            vec![
                "BuiltInSpeakerDevice".to_owned(),
                "usb-dac".to_owned(),
                "airplay-living".to_owned(),
                "bt-bud".to_owned(),
            ]
        );
        assert_eq!(
            plan.offline_uids,
            vec![
                "missing-dac".to_owned(),
                "dev.meowsound.group.nested".to_owned()
            ]
        );
        assert_eq!(
            plan.bt_hfp_degraded_names,
            vec!["Demo Earbuds Pro".to_owned()]
        );
    }
}
