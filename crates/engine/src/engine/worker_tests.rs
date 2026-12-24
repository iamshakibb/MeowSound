//! Worker tests that drive the real `EngineRunner` (construction, `run` loop, reconcile,
//! commands and teardown) against [`FakeHal`] instead of Core Audio.

use std::collections::HashMap;
use std::ops::{Deref, DerefMut};
use std::path::PathBuf;
use std::sync::{Arc, RwLock};
use std::time::Duration;

use meow_sound_hal::{AudioAppInfo, AudioDeviceInfo, DeviceKind, TransportKind, group_uid_for_id};

use super::fake_hal::{Call, FakeHal, fake_output};
use super::persistence::ConfigOwnership;
use super::tests::{au_id, au_slot, engine_scratch_dir, fake_app};
use super::{EngineCommand, EngineRunner, MixerSnapshot};
use crate::command_queue::{CommandQueue, QueuedCommand};
use crate::config::{MeowSoundConfig, OutputGroupConfig, PinnedAppConfig, UiTheme};

const PLAYER: &str = "com.example.player";
const OTHER: &str = "com.example.other";

/// Two live hardware outputs with `spk` as the system default.
fn two_output_hal() -> FakeHal {
    let hal = FakeHal::default();
    {
        let mut st = hal.state();
        st.devices = vec![
            fake_output("spk", 10, TransportKind::BuiltIn),
            fake_output("hp", 11, TransportKind::Usb),
        ];
        st.default_output = Some("spk".to_owned());
    }
    hal
}

/// Deletes a scratch directory when dropped, even if the test panics.
struct ScratchDir(PathBuf);

impl Drop for ScratchDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// The production runner plus its scratch config dir, removed after the runner drops.
struct TestRunner {
    runner: EngineRunner<FakeHal>,
    _dir: ScratchDir,
}

impl Deref for TestRunner {
    type Target = EngineRunner<FakeHal>;

    fn deref(&self) -> &Self::Target {
        &self.runner
    }
}

impl DerefMut for TestRunner {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.runner
    }
}

/// Builds the production runner around `hal`, owning a scratch config path.
fn runner(hal: &FakeHal, label: &str, config: MeowSoundConfig) -> TestRunner {
    let dir = ScratchDir(engine_scratch_dir(label));
    let config_path = dir.0.join("config.toml");
    let ownership = ConfigOwnership::acquire(&config_path);
    TestRunner {
        runner: EngineRunner::new(
            hal.clone(),
            config_path,
            config,
            ownership,
            Arc::new(RwLock::new(MixerSnapshot::default())),
            Arc::new(RwLock::new(HashMap::new())),
            None,
        ),
        _dir: dir,
    }
}

/// Config where `keys` are modified (half volume) so a playing app wants a tap.
fn modified(keys: &[&str]) -> MeowSoundConfig {
    let mut cfg = MeowSoundConfig::default();
    for key in keys {
        cfg.rule_mut_or_insert(key).volume = 0.5;
    }
    cfg
}

fn starts_for(hal: &FakeHal, key: &str) -> Vec<String> {
    hal.tap_starts()
        .into_iter()
        .filter(|(k, _)| k == key)
        .map(|(_, out)| out)
        .collect()
}

#[test]
fn tap_start_failure_backs_off_until_the_target_output_changes() {
    let hal = two_output_hal();
    {
        let mut st = hal.state();
        st.apps = vec![fake_app(PLAYER, "Player", true, false)];
        st.failing_tap_apps.insert(PLAYER.to_owned());
    }
    let mut runner = runner(&hal, "worker-backoff", modified(&[PLAYER]));

    runner.reconcile_all(true);
    assert_eq!(
        starts_for(&hal, PLAYER),
        ["spk"],
        "first pass attempts the tap once"
    );

    runner.reconcile_all(false);
    runner.reconcile_all(false);
    assert_eq!(
        starts_for(&hal, PLAYER),
        ["spk"],
        "a failed start for the same target is backed off"
    );

    // Following the system output: a new default is a new target and bypasses the backoff.
    hal.state().default_output = Some("hp".to_owned());
    runner.reconcile_all(false);
    assert_eq!(starts_for(&hal, PLAYER), ["spk", "hp"]);
    runner.reconcile_all(false);
    assert_eq!(
        starts_for(&hal, PLAYER),
        ["spk", "hp"],
        "backed off again on hp"
    );

    // An explicit route chosen by the user retries immediately and can succeed.
    hal.state().failing_tap_apps.clear();
    runner.handle_command(EngineCommand::SetAppOutput {
        app_key: PLAYER.to_owned(),
        output_uid: Some("spk".to_owned()),
    });
    assert_eq!(starts_for(&hal, PLAYER), ["spk", "hp", "spk"]);
    assert_eq!(
        runner
            .taps
            .get(PLAYER)
            .map(|e| super::hal::TapSession::output_uid(&e.session)),
        Some("spk")
    );
}

#[test]
fn shutdown_restores_default_output_and_destroys_groups_before_stopping_taps() {
    let hal = two_output_hal();
    hal.state().apps = vec![fake_app(PLAYER, "Player", true, false)];
    let mut cfg = modified(&[PLAYER]);
    cfg.output_groups.push(OutputGroupConfig {
        id: "g1".to_owned(),
        name: "Both".to_owned(),
        member_uids: vec!["spk".to_owned(), "hp".to_owned()],
    });
    cfg.preferred_default_output_group_id = Some("g1".to_owned());
    let group_uid = group_uid_for_id("g1");
    let mut runner = runner(&hal, "worker-shutdown", cfg);

    let (cmd_tx, cmd_rx) = crossbeam_channel::bounded::<QueuedCommand>(8);
    let queue = CommandQueue::new(cmd_tx);
    let (shutdown_tx, shutdown_rx) = crossbeam_channel::bounded::<()>(1);
    shutdown_tx.send(()).unwrap();
    // The real worker loop: initial reconcile, then the queued shutdown, then teardown.
    runner.run(&cmd_rx, &queue, &shutdown_rx);

    let calls = hal.calls();
    let pos = |pred: &dyn Fn(&Call) -> bool| calls.iter().rposition(pred);
    let group_default = pos(&|c| *c == Call::SetDefault(DeviceKind::Output, group_uid.clone()))
        .expect("group became the default output");
    let tap_started = pos(&|c| matches!(c, Call::StartTap { app_key, output_uid, .. } if app_key == PLAYER && *output_uid == group_uid))
        .unwrap_or_else(|| panic!("app tapped onto the group: {calls:#?}"));
    let restored = pos(&|c| *c == Call::SetDefault(DeviceKind::Output, "spk".to_owned()))
        .expect("default output restored to a group member");
    let destroyed =
        pos(&|c| *c == Call::GroupDestroyed(group_uid.clone())).expect("group destroyed");
    let stopped = pos(&|c| *c == Call::TapStopped(PLAYER.to_owned())).expect("tap stopped");

    assert!(
        group_default < restored && tap_started < restored,
        "{calls:#?}"
    );
    assert!(
        restored < destroyed,
        "default restored before group destroyed: {calls:#?}"
    );
    assert!(
        destroyed < stopped,
        "group destroyed before taps stopped: {calls:#?}"
    );
    assert_eq!(hal.state().default_output.as_deref(), Some("spk"));
    assert!(runner.taps.is_empty() && runner.groups.is_empty());
}

#[test]
fn disappeared_app_loses_its_tap_and_its_start_failure_backoff() {
    let hal = two_output_hal();
    {
        let mut st = hal.state();
        st.apps = vec![
            fake_app(PLAYER, "Player", true, false),
            fake_app(OTHER, "Other", true, false),
        ];
        st.failing_tap_apps.insert(OTHER.to_owned());
    }
    let mut runner = runner(&hal, "worker-disappear", modified(&[PLAYER, OTHER]));

    runner.reconcile_all(true);
    runner.reconcile_all(false);
    assert!(runner.taps.contains_key(PLAYER));
    assert_eq!(
        starts_for(&hal, OTHER).len(),
        1,
        "failed start is backed off"
    );

    hal.state().apps.clear();
    runner.reconcile_all(false);
    assert!(runner.taps.is_empty());
    assert!(hal.calls().contains(&Call::TapStopped(PLAYER.to_owned())));

    // Same app, same target: without forgotten state this would still be inside the backoff.
    hal.state().apps = vec![
        fake_app(PLAYER, "Player", true, false),
        fake_app(OTHER, "Other", true, false),
    ];
    runner.reconcile_all(false);
    assert_eq!(
        starts_for(&hal, OTHER).len(),
        2,
        "backoff forgotten with the app"
    );
    assert_eq!(
        starts_for(&hal, PLAYER).len(),
        2,
        "returning app tapped afresh"
    );
}

#[test]
fn quarantined_au_slots_are_never_inspected_or_instantiated() {
    let (good, bad) = (au_id(*b"good", *b"test"), au_id(*b"badd", *b"test"));
    let slot = |instance_id, id, quarantined| au_slot(instance_id, id, true, quarantined);
    let hal = two_output_hal();
    hal.state().apps = vec![fake_app(PLAYER, "Player", true, false)];
    let mut cfg = MeowSoundConfig::default();
    cfg.rule_mut_or_insert(PLAYER).au_effects = vec![slot(1, good, false), slot(2, bad, true)];
    let mut runner = runner(&hal, "worker-quarantine", cfg);

    runner.reconcile_all(true);
    runner.handle_command(EngineCommand::RefreshNow);

    let calls = hal.calls();
    assert!(calls.contains(&Call::InspectAuParams(good)), "{calls:#?}");
    assert!(!calls.contains(&Call::InspectAuParams(bad)), "{calls:#?}");
    assert!(calls.contains(&Call::PrebuildAu(vec![1])), "{calls:#?}");
    let started: Vec<&Vec<u64>> = calls
        .iter()
        .filter_map(|c| match c {
            Call::StartTap {
                au_instance_ids, ..
            } => Some(au_instance_ids),
            _ => None,
        })
        .collect();
    assert_eq!(started, [&vec![1]], "only the healthy slot reaches the tap");
    assert!(
        !calls
            .iter()
            .any(|c| matches!(c, Call::PrebuildAu(ids) if ids.contains(&2))),
        "{calls:#?}"
    );
}

#[test]
fn set_ui_theme_publishes_and_persists_the_choice() {
    let hal = two_output_hal();
    let mut runner = runner(&hal, "worker-ui-theme", MeowSoundConfig::default());
    let before = runner.snapshot.read().unwrap().revision;

    runner.handle_command(EngineCommand::SetUiTheme(UiTheme::SoftMinimal));

    {
        let snapshot = runner.snapshot.read().unwrap();
        assert_eq!(snapshot.config.ui_theme, UiTheme::SoftMinimal);
        assert!(snapshot.revision > before);
    }
    let saved = MeowSoundConfig::load_from(&runner.config_path);
    assert_eq!(saved.ui_theme, UiTheme::SoftMinimal);
}

/// Built-in speakers plus two Bluetooth headsets grouped as `g1`, with `g1` saved as the
/// preferred default output (the system default starts on the speakers, as after a launch).
fn headset_group_hal_and_config() -> (FakeHal, MeowSoundConfig) {
    let hal = FakeHal::default();
    {
        let mut st = hal.state();
        st.devices = vec![fake_output("spk", 10, TransportKind::BuiltIn)];
        st.default_output = Some("spk".to_owned());
        st.default_system = Some("spk".to_owned());
    }
    set_headsets_connected(&hal, true);
    let mut cfg = MeowSoundConfig::default();
    cfg.output_groups.push(OutputGroupConfig {
        id: "g1".to_owned(),
        name: "Headsets".to_owned(),
        member_uids: vec!["bt1".to_owned(), "bt2".to_owned()],
    });
    cfg.preferred_default_output_group_id = Some("g1".to_owned());
    (hal, cfg)
}

fn set_headsets_connected(hal: &FakeHal, connected: bool) {
    let mut st = hal.state();
    st.devices.retain(|d| d.uid != "bt1" && d.uid != "bt2");
    if connected {
        st.devices.extend([
            fake_output("bt1", 11, TransportKind::Bluetooth),
            fake_output("bt2", 12, TransportKind::Bluetooth),
        ]);
    }
}

#[test]
fn group_default_lost_to_offline_members_is_restored_when_they_reconnect() {
    let (hal, cfg) = headset_group_hal_and_config();
    let group_uid = group_uid_for_id("g1");
    let mut runner = runner(&hal, "worker-group-reconnect", cfg);

    runner.reconcile_all(true);
    assert_eq!(hal.state().default_output, Some(group_uid.clone()));
    // Alerts were also routed to the group (e.g. via macOS Sound Settings).
    hal.state().default_system = Some(group_uid.clone());
    runner.reconcile_all(false);

    set_headsets_connected(&hal, false);
    runner.reconcile_all(false);
    assert!(!hal.state().live_groups.contains(&group_uid));
    assert_eq!(hal.state().default_output.as_deref(), Some("spk"));
    assert_eq!(hal.state().default_system.as_deref(), Some("spk"));
    assert_eq!(
        runner.config.preferred_default_output_group_id.as_deref(),
        Some("g1"),
        "losing the members is not the user switching away"
    );

    set_headsets_connected(&hal, true);
    runner.reconcile_all(false);
    runner.reconcile_all(false);
    assert!(hal.state().live_groups.contains(&group_uid));
    let default_output = hal.state().default_output.clone();
    assert_eq!(
        default_output,
        Some(group_uid.clone()),
        "rebuilt group is the default again: {:#?}",
        hal.calls()
    );
    assert_eq!(hal.state().default_system, Some(group_uid.clone()));
    assert_eq!(
        runner.config.preferred_default_output_group_id.as_deref(),
        Some("g1")
    );
}

#[test]
fn switching_away_from_a_live_group_clears_its_default_preference() {
    let (hal, cfg) = headset_group_hal_and_config();
    let group_uid = group_uid_for_id("g1");
    let mut runner = runner(&hal, "worker-group-switch-away", cfg);

    runner.reconcile_all(true);
    assert_eq!(hal.state().default_output, Some(group_uid.clone()));

    // Another app (or macOS Sound Settings) picks the speakers while the group is alive.
    hal.state().default_output = Some("spk".to_owned());
    runner.reconcile_all(false);
    assert_eq!(hal.state().default_output.as_deref(), Some("spk"));
    assert_eq!(runner.config.preferred_default_output_group_id, None);

    // With the preference gone, a later member drop and reconnect leaves the speakers alone.
    set_headsets_connected(&hal, false);
    runner.reconcile_all(false);
    set_headsets_connected(&hal, true);
    runner.reconcile_all(false);
    assert!(hal.state().live_groups.contains(&group_uid));
    assert_eq!(hal.state().default_output.as_deref(), Some("spk"));
    assert_eq!(runner.config.preferred_default_output_group_id, None);
}

/// The headset group setup plus a USB dock that is never a group member.
fn headset_group_with_dock() -> (FakeHal, MeowSoundConfig) {
    let (hal, cfg) = headset_group_hal_and_config();
    hal.state()
        .devices
        .push(fake_output("dock", 13, TransportKind::Usb));
    (hal, cfg)
}

#[test]
fn default_chosen_while_the_group_is_offline_survives_its_reconnect() {
    let (hal, cfg) = headset_group_with_dock();
    let group_uid = group_uid_for_id("g1");
    let mut runner = runner(&hal, "worker-group-offline-choice", cfg);

    runner.reconcile_all(true);
    hal.state().default_system = Some(group_uid.clone());
    runner.reconcile_all(false);
    set_headsets_connected(&hal, false);
    runner.reconcile_all(false);
    assert_eq!(hal.state().default_output.as_deref(), Some("spk"));
    assert_eq!(hal.state().default_system.as_deref(), Some("spk"));

    // The user picks the dock in System Settings (or `meow-sound -o`) while the group is gone.
    {
        let mut st = hal.state();
        st.default_output = Some("dock".to_owned());
        st.default_system = Some("dock".to_owned());
    }
    runner.reconcile_all(false);
    assert_eq!(runner.config.preferred_default_output_group_id, None);

    set_headsets_connected(&hal, true);
    runner.reconcile_all(false);
    runner.reconcile_all(false);
    assert!(hal.state().live_groups.contains(&group_uid));
    let default_output = hal.state().default_output.clone();
    assert_eq!(
        default_output.as_deref(),
        Some("dock"),
        "{:#?}",
        hal.calls()
    );
    assert_eq!(hal.state().default_system.as_deref(), Some("dock"));
    assert_eq!(runner.config.preferred_default_output_group_id, None);
}

#[test]
fn priority_switch_caused_by_the_group_going_offline_keeps_its_restore() {
    let (hal, mut cfg) = headset_group_with_dock();
    cfg.device_priority.output_auto_switch = true;
    cfg.device_priority.output_priority_uids = vec!["dock".to_owned()];
    let group_uid = group_uid_for_id("g1");
    let mut runner = runner(&hal, "worker-group-offline-priority", cfg);

    runner.reconcile_all(true);
    runner.reconcile_all(false);
    assert_eq!(hal.state().default_output, Some(group_uid.clone()));

    set_headsets_connected(&hal, false);
    runner.reconcile_all(false);
    assert_eq!(hal.state().default_output.as_deref(), Some("dock"));
    assert_eq!(
        runner.config.preferred_default_output_group_id.as_deref(),
        Some("g1"),
        "the priority fallback is not the user switching away"
    );

    set_headsets_connected(&hal, true);
    runner.reconcile_all(false);
    runner.reconcile_all(false);
    let default_output = hal.state().default_output.clone();
    assert_eq!(
        default_output,
        Some(group_uid.clone()),
        "{:#?}",
        hal.calls()
    );
    assert_eq!(
        runner.config.preferred_default_output_group_id.as_deref(),
        Some("g1")
    );

    // The dock the engine fell back to counts as its own choice: a later user pick still wins.
    set_headsets_connected(&hal, false);
    runner.reconcile_all(false);
    assert_eq!(hal.state().default_output.as_deref(), Some("dock"));
    hal.state().default_output = Some("spk".to_owned());
    runner.reconcile_all(false);
    set_headsets_connected(&hal, true);
    runner.reconcile_all(false);
    runner.reconcile_all(false);
    assert_eq!(hal.state().default_output.as_deref(), Some("spk"));
    assert_eq!(runner.config.preferred_default_output_group_id, None);
}

#[test]
fn group_default_moved_by_macos_before_the_engine_sees_the_loss_keeps_its_restore() {
    let (hal, mut cfg) = headset_group_with_dock();
    cfg.device_priority.output_auto_switch = true;
    cfg.device_priority.output_priority_uids = vec!["dock".to_owned()];
    let group_uid = group_uid_for_id("g1");
    let mut runner = runner(&hal, "worker-group-os-fallback", cfg);

    runner.reconcile_all(true);
    runner.reconcile_all(false);
    assert_eq!(hal.state().default_output, Some(group_uid.clone()));

    // Both headsets drop and Core Audio moves the default to the speakers before the engine
    // processes the device change.
    set_headsets_connected(&hal, false);
    hal.state().default_output = Some("spk".to_owned());
    runner.reconcile_all(false);
    assert_eq!(hal.state().default_output.as_deref(), Some("dock"));
    assert_eq!(
        runner.config.preferred_default_output_group_id.as_deref(),
        Some("g1"),
        "macOS replacing the vanished group is not the user switching away"
    );

    set_headsets_connected(&hal, true);
    runner.reconcile_all(false);
    runner.reconcile_all(false);
    let default_output = hal.state().default_output.clone();
    assert_eq!(
        default_output,
        Some(group_uid.clone()),
        "{:#?}",
        hal.calls()
    );
    assert_eq!(
        runner.config.preferred_default_output_group_id.as_deref(),
        Some("g1")
    );
}

#[test]
fn default_chosen_before_a_startup_group_restore_cancels_it() {
    let (hal, cfg) = headset_group_with_dock();
    let group_uid = group_uid_for_id("g1");
    // Launched with the saved group preference while its members are disconnected.
    set_headsets_connected(&hal, false);
    let mut runner = runner(&hal, "worker-group-startup-choice", cfg);

    runner.reconcile_all(true);
    assert!(!hal.state().live_groups.contains(&group_uid));
    assert_eq!(hal.state().default_output.as_deref(), Some("spk"));

    // The user picks the dock in System Settings before the headsets come back.
    hal.state().default_output = Some("dock".to_owned());
    runner.reconcile_all(false);

    set_headsets_connected(&hal, true);
    runner.reconcile_all(false);
    runner.reconcile_all(false);
    assert!(hal.state().live_groups.contains(&group_uid));
    let default_output = hal.state().default_output.clone();
    assert_eq!(
        default_output.as_deref(),
        Some("dock"),
        "{:#?}",
        hal.calls()
    );
    assert_eq!(runner.config.preferred_default_output_group_id, None);
}

#[test]
fn default_chosen_before_a_failed_group_selection_is_retried_wins() {
    let (hal, cfg) = headset_group_with_dock();
    let group_uid = group_uid_for_id("g1");
    hal.state().failing_default_uids.insert(group_uid.clone());
    let mut runner = runner(&hal, "worker-group-retry-choice", cfg);

    // The aggregate comes up but making it the default fails, so the selection stays pending.
    runner.reconcile_all(true);
    runner.reconcile_all(false);
    assert!(hal.state().live_groups.contains(&group_uid));
    assert_eq!(hal.state().default_output.as_deref(), Some("spk"));

    // The user picks the dock before the retry can succeed.
    {
        let mut st = hal.state();
        st.default_output = Some("dock".to_owned());
        st.failing_default_uids.clear();
    }
    runner.reconcile_all(false);
    runner.reconcile_all(false);
    let default_output = hal.state().default_output.clone();
    assert_eq!(
        default_output.as_deref(),
        Some("dock"),
        "{:#?}",
        hal.calls()
    );
    assert_eq!(runner.config.preferred_default_output_group_id, None);
}

const MAC_MIC: &str = "BuiltInMicrophoneDevice";

fn fake_input(uid: &str, object_id: u32, transport: TransportKind) -> AudioDeviceInfo {
    AudioDeviceInfo {
        input_channels: 1,
        output_channels: 0,
        can_be_default_input: true,
        can_be_default_output: false,
        ..fake_output(uid, object_id, transport)
    }
}

/// A MacBook with its own mic and speakers, and no headset yet.
fn macbook_hal() -> FakeHal {
    let hal = FakeHal::default();
    {
        let mut st = hal.state();
        st.devices = vec![
            fake_output("spk", 10, TransportKind::BuiltIn),
            fake_input(MAC_MIC, 20, TransportKind::BuiltIn),
        ];
        st.default_output = Some("spk".to_owned());
        st.default_input = Some(MAC_MIC.to_owned());
    }
    hal
}

/// Adds Bluetooth earbuds, which Core Audio lists as separate output and input devices.
fn connect_earbuds(hal: &FakeHal) {
    let named = |d: AudioDeviceInfo| AudioDeviceInfo {
        name: "Buds".to_owned(),
        ..d
    };
    hal.state().devices.extend([
        named(fake_output("buds:output", 11, TransportKind::Bluetooth)),
        named(fake_input("buds:input", 21, TransportKind::Bluetooth)),
    ]);
}

fn disconnect_earbuds(hal: &FakeHal) {
    hal.state().devices.retain(|d| !d.uid.starts_with("buds:"));
}

/// macOS or System Settings changing the default input behind MeowSound's back.
fn pick_input(hal: &FakeHal, uid: &str) {
    hal.state().default_input = Some(uid.to_owned());
}

fn avoiding_bluetooth_mic() -> MeowSoundConfig {
    MeowSoundConfig {
        avoid_bluetooth_mic: true,
        ..MeowSoundConfig::default()
    }
}

#[test]
fn connecting_earbuds_keeps_the_built_in_mic_even_when_macos_hops_late() {
    let hal = macbook_hal();
    let mut runner = runner(&hal, "worker-bt-mic-connect", avoiding_bluetooth_mic());
    runner.reconcile_all(true);

    connect_earbuds(&hal);
    runner.reconcile_all(false);
    pick_input(&hal, "buds:input");
    runner.reconcile_all(false);
    assert_eq!(hal.state().default_input.as_deref(), Some(MAC_MIC));
    assert_eq!(hal.state().default_output.as_deref(), Some("spk"));
}

#[test]
fn watchdog_alone_moves_the_input_off_connected_earbuds() {
    let hal = macbook_hal();
    let mut runner = runner(&hal, "worker-bt-mic-watchdog", avoiding_bluetooth_mic());
    runner.reconcile_all(true);

    connect_earbuds(&hal);
    pick_input(&hal, "buds:input");
    runner.watchdog_step();
    assert_eq!(hal.state().default_input.as_deref(), Some(MAC_MIC));
}

#[test]
fn earbud_mic_picked_by_the_user_stays_until_the_next_connect() {
    let hal = macbook_hal();
    let mut runner = runner(&hal, "worker-bt-mic-manual", avoiding_bluetooth_mic());
    runner.reconcile_all(true);
    connect_earbuds(&hal);
    runner.reconcile_all(false);

    // Picked in MeowSound right after connecting, while the connect window is still open.
    runner.handle_command(EngineCommand::SetDefaultDevice {
        kind: DeviceKind::Input,
        uid: "buds:input".to_owned(),
    });
    runner.reconcile_all(false);
    assert_eq!(hal.state().default_input.as_deref(), Some("buds:input"));

    // Bluetooth switching to call mode drops the mic from one device scan.
    disconnect_earbuds(&hal);
    pick_input(&hal, MAC_MIC);
    runner.reconcile_all(false);
    connect_earbuds(&hal);
    pick_input(&hal, "buds:input");
    runner.reconcile_all(false);
    assert_eq!(
        hal.state().default_input.as_deref(),
        Some("buds:input"),
        "a blip is not a connect"
    );

    disconnect_earbuds(&hal);
    pick_input(&hal, MAC_MIC);
    runner.reconcile_all(false);
    let (uid, seen) = runner.kept_bluetooth_input.take().unwrap();
    let long_ago = seen.checked_sub(Duration::from_secs(60)).unwrap();
    runner.kept_bluetooth_input = Some((uid, long_ago));
    connect_earbuds(&hal);
    pick_input(&hal, "buds:input");
    runner.reconcile_all(false);
    assert_eq!(hal.state().default_input.as_deref(), Some(MAC_MIC));

    // Going back to the earbud mic in System Settings right after that is a pick too.
    pick_input(&hal, "buds:input");
    runner.reconcile_all(false);
    assert_eq!(hal.state().default_input.as_deref(), Some("buds:input"));
}

#[test]
fn starting_with_earbuds_already_in_use_leaves_their_mic_alone() {
    let hal = macbook_hal();
    connect_earbuds(&hal);
    pick_input(&hal, "buds:input");
    let mut runner = runner(&hal, "worker-bt-mic-start", avoiding_bluetooth_mic());
    runner.reconcile_all(true);
    runner.watchdog_step();
    assert_eq!(hal.state().default_input.as_deref(), Some("buds:input"));
}

#[test]
fn turning_the_bluetooth_mic_setting_on_switches_at_once_and_persists() {
    let hal = macbook_hal();
    connect_earbuds(&hal);
    pick_input(&hal, "buds:input");
    let mut runner = runner(&hal, "worker-bt-mic-toggle", MeowSoundConfig::default());
    runner.reconcile_all(true);
    assert_eq!(
        hal.state().default_input.as_deref(),
        Some("buds:input"),
        "off by default"
    );

    runner.handle_command(EngineCommand::SetAvoidBluetoothMic(true));
    assert_eq!(hal.state().default_input.as_deref(), Some(MAC_MIC));
    assert!(MeowSoundConfig::load_from(&runner.config_path).avoid_bluetooth_mic);
}

#[test]
fn connecting_earbuds_returns_to_the_usb_mic_in_use_before() {
    let hal = macbook_hal();
    hal.state()
        .devices
        .push(fake_input("usb-mic", 22, TransportKind::Usb));
    pick_input(&hal, "usb-mic");
    let mut runner = runner(&hal, "worker-bt-mic-usb", avoiding_bluetooth_mic());
    runner.reconcile_all(true);

    connect_earbuds(&hal);
    pick_input(&hal, "buds:input");
    runner.reconcile_all(false);
    assert_eq!(hal.state().default_input.as_deref(), Some("usb-mic"));
}

#[test]
fn closed_lid_keeps_the_earbud_mic_instead_of_a_silent_built_in_one() {
    let hal = macbook_hal();
    let mut runner = runner(&hal, "worker-bt-mic-lid", avoiding_bluetooth_mic());
    runner.reconcile_all(true);

    hal.state().lid_closed = true;
    connect_earbuds(&hal);
    pick_input(&hal, "buds:input");
    runner.reconcile_all(false);
    assert_eq!(hal.state().default_input.as_deref(), Some("buds:input"));
    assert_eq!(runner.snapshot.read().unwrap().non_bluetooth_mic_uid, None);
}

#[test]
fn input_priority_list_does_not_flap_against_avoiding_the_bluetooth_mic() {
    let hal = macbook_hal();
    let mut config = avoiding_bluetooth_mic();
    config.device_priority.input_auto_switch = true;
    config.device_priority.input_priority_uids = vec!["buds:input".to_owned(), MAC_MIC.to_owned()];
    let mut runner = runner(&hal, "worker-bt-mic-priority", config);
    runner.reconcile_all(true);

    connect_earbuds(&hal);
    for _ in 0..4 {
        runner.reconcile_all(false);
    }
    assert_eq!(hal.state().default_input.as_deref(), Some(MAC_MIC));
    let input_switches = hal
        .calls()
        .into_iter()
        .filter(|c| matches!(c, Call::SetDefault(DeviceKind::Input, _)))
        .count();
    assert_eq!(
        input_switches, 0,
        "the priority list does not pull in the earbud mic"
    );

    pick_input(&hal, "buds:input");
    runner.reconcile_all(false);
    assert_eq!(
        hal.state().default_input.as_deref(),
        Some(MAC_MIC),
        "a late macOS switch is still undone"
    );

    // Asking for the priority order by hand applies it, earbuds first.
    runner.handle_command(EngineCommand::SetDeviceAutoSwitch {
        is_input: true,
        enabled: true,
    });
    assert_eq!(hal.state().default_input.as_deref(), Some("buds:input"));
}

#[test]
fn snapshot_flags_earbuds_only_while_their_mic_holds_them_in_low_quality() {
    let hal = macbook_hal();
    connect_earbuds(&hal);
    {
        let mut st = hal.state();
        st.default_output = Some("buds:output".to_owned());
        st.default_input = Some("buds:input".to_owned());
    }
    let mut runner = runner(&hal, "worker-bt-mic-flag", MeowSoundConfig::default());
    // The headset in call mode at an output rate.
    let mut flagged = |rate: f64| {
        for d in &mut hal.state().devices {
            if d.uid == "buds:output" {
                d.sample_rate = rate;
            }
        }
        runner.reconcile_all(true);
        let snapshot = runner.snapshot.read().unwrap();
        snapshot.headset_in_call_mode().map(|h| h.uid.clone())
    };
    let held_by_its_mic = Some("buds:output".to_owned());

    assert_eq!(flagged(44_100.0), None);
    assert_eq!(flagged(16_000.0), held_by_its_mic);
    assert_eq!(flagged(24_000.0), held_by_its_mic);

    // An app opened the earbud mic itself while the system input is the Mac's.
    pick_input(&hal, MAC_MIC);
    assert_eq!(flagged(16_000.0), held_by_its_mic);
}

#[test]
fn another_bluetooth_device_connecting_leaves_the_picked_earbud_mic_alone() {
    let hal = macbook_hal();
    connect_earbuds(&hal);
    pick_input(&hal, "buds:input");
    let mut runner = runner(&hal, "worker-bt-mic-second", avoiding_bluetooth_mic());
    runner.reconcile_all(true);

    hal.state()
        .devices
        .push(fake_input("speaker:input", 23, TransportKind::Bluetooth));
    runner.reconcile_all(false);
    assert_eq!(hal.state().default_input.as_deref(), Some("buds:input"));
}

#[test]
fn closed_lid_still_returns_to_a_mic_in_the_headphone_jack() {
    let hal = macbook_hal();
    hal.state()
        .devices
        .push(fake_input("jack-mic", 24, TransportKind::BuiltIn));
    hal.state().lid_closed = true;
    pick_input(&hal, "jack-mic");
    let mut runner = runner(&hal, "worker-bt-mic-jack", avoiding_bluetooth_mic());
    runner.reconcile_all(true);

    connect_earbuds(&hal);
    pick_input(&hal, "buds:input");
    runner.reconcile_all(false);
    assert_eq!(hal.state().default_input.as_deref(), Some("jack-mic"));
}

#[test]
fn settings_offer_the_headset_mic_and_the_way_back() {
    let hal = macbook_hal();
    let mut runner = runner(&hal, "worker-bt-mic-choice", avoiding_bluetooth_mic());
    let choice = |runner: &TestRunner| {
        let snapshot = runner.snapshot.read().unwrap();
        snapshot
            .headset_mic_choice()
            .map(|(current, other)| (current.uid.clone(), other.map(|d| d.uid.clone())))
    };
    let using = |current: &str, other: &str| Some((current.to_owned(), Some(other.to_owned())));

    runner.reconcile_all(true);
    assert_eq!(choice(&runner), None, "no headset, nothing to choose");

    hal.state().devices.push(AudioDeviceInfo {
        name: "Speaker".to_owned(),
        ..fake_input("speaker:input", 23, TransportKind::Bluetooth)
    });
    connect_earbuds(&hal);
    hal.state().default_output = Some("buds:output".to_owned());
    runner.reconcile_all(false);
    assert_eq!(choice(&runner), using(MAC_MIC, "buds:input"));

    for (pick, back) in [("buds:input", MAC_MIC), (MAC_MIC, "buds:input")] {
        runner.handle_command(EngineCommand::SetDefaultDevice {
            kind: DeviceKind::Input,
            uid: pick.to_owned(),
        });
        runner.reconcile_all(false);
        assert_eq!(choice(&runner), using(pick, back));
    }

    pick_input(&hal, "buds:input");
    hal.state().lid_closed = true;
    runner.reconcile_all(true);
    assert_eq!(choice(&runner), Some(("buds:input".to_owned(), None)));
}

/// The default output that the first app's saved route keeps it off.
fn missed_default(runner: &TestRunner) -> Option<String> {
    let snapshot = runner.snapshot.read().unwrap();
    snapshot
        .default_output_missed_by(&snapshot.apps[0])
        .map(|d| d.uid.clone())
}

#[test]
fn saved_route_names_the_new_default_until_the_app_follows_the_system_again() {
    let hal = macbook_hal();
    hal.state().apps = vec![fake_app(PLAYER, "Player", true, false)];
    let mut cfg = MeowSoundConfig::default();
    cfg.rule_mut_or_insert(PLAYER).output_uid = Some("spk".to_owned());
    let mut runner = runner(&hal, "worker-missed-default", cfg);

    runner.reconcile_all(true);
    assert_eq!(
        missed_default(&runner),
        None,
        "the route is the default output"
    );

    connect_earbuds(&hal);
    hal.state().default_output = Some("buds:output".to_owned());
    runner.reconcile_all(false);
    assert_eq!(missed_default(&runner).as_deref(), Some("buds:output"));
    assert_eq!(
        starts_for(&hal, PLAYER),
        ["spk"],
        "the saved route is kept, not moved"
    );

    // An ignored app is not routed, so it already plays on the default output.
    for (ignored, expected) in [(true, None), (false, Some("buds:output"))] {
        runner.handle_command(EngineCommand::SetAppIgnored {
            app_key: PLAYER.to_owned(),
            ignored,
        });
        assert_eq!(missed_default(&runner).as_deref(), expected);
    }

    runner.handle_command(EngineCommand::SetAppOutput {
        app_key: PLAYER.to_owned(),
        output_uid: None,
    });
    assert_eq!(missed_default(&runner), None);
    assert!(
        runner.taps.is_empty(),
        "an otherwise unmodified app goes back to direct playback"
    );
    let saved = MeowSoundConfig::load_from(&runner.config_path);
    assert_eq!(saved.rule_for(PLAYER).output_uid, None);
}

#[test]
fn route_to_a_group_that_plays_on_the_default_output_misses_nothing() {
    let (hal, mut cfg) = headset_group_hal_and_config();
    cfg.preferred_default_output_group_id = None;
    cfg.rule_mut_or_insert(PLAYER).output_uid = Some(group_uid_for_id("g1"));
    hal.state().apps = vec![fake_app(PLAYER, "Player", true, false)];
    let member = cfg.output_groups[0].member_uids[0].clone();
    let mut runner = runner(&hal, "worker-missed-default-group", cfg);
    let mut missed_with_default = |uid: &str| {
        hal.state().default_output = Some(uid.to_owned());
        runner.reconcile_all(true);
        missed_default(&runner)
    };

    assert_eq!(missed_with_default(&member), None);
    assert_eq!(missed_with_default("spk").as_deref(), Some("spk"));
}

#[test]
fn route_to_a_member_of_the_default_group_misses_nothing() {
    let (hal, mut cfg) = headset_group_hal_and_config();
    cfg.rule_mut_or_insert(PLAYER).output_uid = Some("bt1".to_owned());
    hal.state().apps = vec![fake_app(PLAYER, "Player", true, false)];
    let mut runner = runner(&hal, "worker-missed-default-member", cfg);
    runner.reconcile_all(true);

    let snapshot = runner.snapshot.read().unwrap();
    assert_eq!(snapshot.default_output_uid, Some(group_uid_for_id("g1")));
    assert!(snapshot.apps[0].is_tapped);
    drop(snapshot);
    assert_eq!(missed_default(&runner), None);
}

#[test]
fn route_that_is_not_applied_misses_nothing() {
    let hal = two_output_hal();
    {
        let mut st = hal.state();
        st.apps = vec![fake_app(PLAYER, "Player", true, false)];
        st.failing_tap_apps.insert(PLAYER.to_owned());
    }
    let mut cfg = MeowSoundConfig::default();
    cfg.rule_mut_or_insert(PLAYER).output_uid = Some("hp".to_owned());
    cfg.pinned_apps.push(PinnedAppConfig {
        app_key: PLAYER.to_owned(),
        display_name: "Player".to_owned(),
        bundle_path: None,
    });
    let mut runner = runner(&hal, "worker-missed-default-inactive", cfg);
    let mut missed = |apps: Vec<AudioAppInfo>, ignored: bool| {
        hal.state().apps = apps;
        runner.config.rule_mut_or_insert(PLAYER).ignored = ignored;
        runner.reconcile_all(true);
        missed_default(&runner)
    };

    let app = |playing| vec![fake_app(PLAYER, "Player", playing, false)];
    assert_eq!(
        missed(app(true), false),
        None,
        "no tap, so it plays on the default"
    );
    assert_eq!(missed(app(false), false).as_deref(), Some("spk"));
    assert_eq!(missed(app(false), true), None, "ignored, so never routed");
    assert_eq!(missed(Vec::new(), false), None, "the pinned app is closed");

    hal.state().devices.retain(|d| d.uid != "hp");
    assert_eq!(missed(app(false), false), None, "the route is offline");
}

#[test]
fn clearing_a_route_moves_a_tapped_app_whatever_its_own_devices_report() {
    // Unreadable devices, then an outdated report that still names the cleared route.
    for (device_ids, complete) in [(vec![], false), (vec![11], true)] {
        let hal = two_output_hal();
        let mut app = fake_app(PLAYER, "Player", true, false);
        app.output_device_ids = device_ids;
        app.output_devices_complete = complete;
        hal.state().apps = vec![app];
        let mut cfg = MeowSoundConfig::default();
        let rule = cfg.rule_mut_or_insert(PLAYER);
        rule.volume = 0.5;
        rule.output_uid = Some("hp".to_owned());
        let mut runner = runner(&hal, "worker-clear-route", cfg);
        runner.reconcile_all(true);
        assert_eq!(starts_for(&hal, PLAYER), ["hp"]);

        runner.handle_command(EngineCommand::SetAppOutput {
            app_key: PLAYER.to_owned(),
            output_uid: None,
        });
        runner.reconcile_all(false);
        assert_eq!(starts_for(&hal, PLAYER), ["hp", "spk"]);
    }
}
