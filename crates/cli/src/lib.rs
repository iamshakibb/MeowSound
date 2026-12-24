#![forbid(unsafe_code)]
//! `meow-sound` CLI — compatible with `nriley/SoundSource` flags plus modern per-app inspection,
//! Multi-Device Output Group diagnostics, EQ presets, and live Process Tap verification (`tap-test`).

use std::env;
use std::path::Path;
use std::process::{Command, ExitCode};
use std::thread;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use meow_sound_dsp::{EQ_BAND_COUNT, EQ_PRESETS, MAX_BOOST_GAIN, slider_to_linear_gain};
use meow_sound_engine::{MeowSoundConfig, app_keys_match, canonical_app_key};
use meow_sound_hal::{
    AudioDeviceInfo, CallDuckingGuard, DeviceKind, GROUP_UID_PREFIX, OutputGroupSession,
    ProcessTapSession, TapInitialDsp, default_device_uid, get_alert_volume, get_device_mute,
    get_device_volume, is_meowsound_group_uid, list_audio_apps, list_audio_unit_effects,
    list_devices, list_running_gui_bundle_ids, select_group_members, set_alert_volume,
    set_default_device_by_uid, set_device_mute, set_device_volume,
};

fn print_usage() {
    eprintln!(
        "\
usage: meow-sound [-ios] [device]
   or: meow-sound [-IOS] volume
   or: meow-sound [-Mm]
   or: meow-sound <devices|apps|groups|presets|effects|doctor|tap-test|group-test> [args]

nriley/SoundSource compatible flags:
  -i [device]   display or set default input device (by name or UID)
  -o [device]   display or set default output device (by name or UID)
  -s [device]   display or set alert/system effects output device
  -I [0..1]     display or set default input volume
  -O [0..1]     display or set default output volume
  -S [0..1]     display or set alert/system effects volume
  -M / -m       mute / unmute default output device

Modern subcommands:
  devices [--json]   list all live Core Audio devices (UID, sample rate, transport)
  apps [--active] [--json]
                     list audio apps grouped by responsible parent app
  groups             list configured Multi-Device Output Groups and live member status
  presets            list built-in and custom 10-band EQ presets
  effects [--json]   list installed macOS Audio Unit effects (aufx / aumf)
  doctor             check HAL plugins (ARK.driver), running arkaudiod, sample rates
  tap-test <app> [--volume 0.5] [--preset <id>] [--denoise] [--output <name|uid>] [--seconds 5] [--unduck]
                     run a live Process Tap smoke test (restores direct audio on exit)
  group-test <dev1> [dev2...] [--seconds 3]
                     create a temporary stacked Multi-Device Output Group and destroy it cleanly
"
    );
}

fn find_device<'a>(
    devices: &'a [AudioDeviceInfo],
    query: &str,
    is_input: bool,
) -> Option<&'a AudioDeviceInfo> {
    let q = query.trim();
    let eligible = |d: &&AudioDeviceInfo| {
        if is_input {
            d.input_channels > 0
        } else {
            d.output_channels > 0
        }
    };
    devices
        .iter()
        .filter(eligible)
        .find(|d| d.uid == q)
        .or_else(|| {
            devices
                .iter()
                .filter(eligible)
                .find(|d| d.name.eq_ignore_ascii_case(q))
        })
        .or_else(|| {
            let ql = q.to_lowercase();
            devices
                .iter()
                .filter(eligible)
                .find(|d| d.name.to_lowercase().contains(&ql))
        })
}

fn print_summary() -> Result<()> {
    let devices = list_devices()?;
    let cfg = MeowSoundConfig::load_from(&MeowSoundConfig::default_path());
    let def_out = default_device_uid(DeviceKind::Output).ok();
    let def_in = default_device_uid(DeviceKind::Input).ok();
    let def_sys = default_device_uid(DeviceKind::SystemAlert).ok();

    let out_is_sw = def_out.as_deref().is_some_and(|u| {
        devices
            .iter()
            .find(|d| d.uid == u)
            .is_some_and(AudioDeviceInfo::supports_software_volume)
    });
    let (out_vol, out_muted) = if out_is_sw && let Some(ref uid) = def_out {
        let sw = cfg.device_software_volume_for(uid);
        (Some(sw.volume), sw.muted)
    } else {
        (
            def_out
                .as_deref()
                .and_then(|u| get_device_volume(u, false).ok()),
            def_out
                .as_deref()
                .and_then(|u| get_device_mute(u, false).ok())
                .unwrap_or(false),
        )
    };
    let in_vol = def_in
        .as_deref()
        .and_then(|u| get_device_volume(u, true).ok());
    let sys_vol = get_alert_volume();

    let out_hdr = match (out_is_sw, out_muted) {
        (true, true) => "Output [SW] muted",
        (true, false) => "Output [SW]",
        (false, true) => "Output muted",
        (false, false) => "Output",
    };
    match out_vol {
        Some(v) => println!("{out_hdr} (volume {v:.3}):"),
        None => println!("{out_hdr}:"),
    }
    for d in devices.iter().filter(|d| d.output_channels > 0) {
        let mark = if def_out.as_deref() == Some(d.uid.as_str()) {
            "* "
        } else {
            "  "
        };
        println!("{mark}{}", d.name);
    }

    match in_vol {
        Some(v) => println!("Input (volume {v:.3}):"),
        None => println!("Input:"),
    }
    for d in devices.iter().filter(|d| d.input_channels > 0) {
        let mark = if def_in.as_deref() == Some(d.uid.as_str()) {
            "* "
        } else {
            "  "
        };
        println!("{mark}{}", d.name);
    }

    println!("System (volume {sys_vol:.3}):");
    for d in devices
        .iter()
        .filter(|d| def_sys.as_deref() == Some(d.uid.as_str()))
    {
        println!("* {}", d.name);
    }
    Ok(())
}

fn cmd_devices(json: bool) -> Result<()> {
    let devices = list_devices()?;
    let cfg = MeowSoundConfig::load_from(&MeowSoundConfig::default_path());
    if json {
        let enriched: Vec<serde_json::Value> = devices
            .iter()
            .map(|d| {
                let mut val = serde_json::to_value(d).unwrap_or(serde_json::Value::Null);
                let eq_active = d.supports_device_eq() && cfg.device_eq_for(&d.uid).has_active_eq();
                let sw_vol = d.supports_software_volume();
                if let Some(obj) = val.as_object_mut() {
                    obj.insert("device_eq_active".to_owned(), eq_active.into());
                    obj.insert("supports_software_volume".to_owned(), sw_vol.into());
                }
                val
            })
            .collect();
        println!("{}", serde_json::to_string_pretty(&enriched)?);
        return Ok(());
    }
    for d in &devices {
        let eq_tag = if d.supports_device_eq() && cfg.device_eq_for(&d.uid).has_active_eq() {
            " | [EQ]"
        } else {
            ""
        };
        let sw_tag = if d.supports_software_volume() {
            " | [SW]"
        } else {
            ""
        };
        println!(
            "{} | uid={} | {:?} | {:.0}Hz | in={} out={} | id={}{eq_tag}{sw_tag}",
            d.name,
            d.uid,
            d.transport,
            d.sample_rate,
            d.input_channels,
            d.output_channels,
            d.object_id
        );
    }
    Ok(())
}

struct CliAppEntry {
    info: meow_sound_hal::AudioAppInfo,
    is_pinned: bool,
    is_running: bool,
    is_live: bool,
}

fn cmd_apps(active_only: bool, json: bool) -> Result<()> {
    let cfg = MeowSoundConfig::load_from(&MeowSoundConfig::default_path());
    let running = list_running_gui_bundle_ids();
    let mut apps = list_audio_apps()?;
    if active_only {
        apps.retain(|a| {
            let rule = cfg.rule_for(&a.app_key);
            let bypassed = cfg.auto_bypass_calls && a.is_active_voice_call();
            let pre_armed = !rule.ignored && !bypassed && (rule.muted || rule.output_uid.is_some());
            a.is_playing_output || cfg.is_app_pinned(&a.app_key) || pre_armed
        });
    }

    let mut entries: Vec<CliAppEntry> = apps
        .into_iter()
        .map(|info| {
            let is_pinned = cfg.is_app_pinned(&info.app_key);
            CliAppEntry {
                info,
                is_pinned,
                is_running: true,
                is_live: true,
            }
        })
        .collect();

    for pinned in &cfg.pinned_apps {
        if entries
            .iter()
            .any(|e| app_keys_match(&e.info.app_key, &pinned.app_key))
        {
            continue;
        }
        let is_running = running.contains(&canonical_app_key(&pinned.app_key));
        entries.push(CliAppEntry {
            info: meow_sound_hal::AudioAppInfo {
                app_key: pinned.app_key.clone(),
                display_name: pinned.display_name.clone(),
                bundle_id: (!pinned.app_key.starts_with("exec:")).then(|| pinned.app_key.clone()),
                bundle_path: pinned.bundle_path.clone(),
                root_pid: 0,
                pids: Vec::new(),
                process_obj_ids: Vec::new(),
                output_device_ids: Vec::new(),
                output_devices_complete: false,
                output_activity_complete: true,
                is_playing_output: false,
                is_capturing_input: false,
                is_user_app: true,
                is_system_call_daemon: false,
            },
            is_pinned: true,
            is_running,
            is_live: false,
        });
    }

    if json {
        let json_entries: Vec<serde_json::Value> = entries
            .iter()
            .filter_map(|e| {
                let mut val = serde_json::to_value(&e.info).ok()?;
                if let Some(obj) = val.as_object_mut() {
                    obj.insert("is_pinned".into(), serde_json::Value::Bool(e.is_pinned));
                    obj.insert("is_running".into(), serde_json::Value::Bool(e.is_running));
                    obj.insert("is_live".into(), serde_json::Value::Bool(e.is_live));
                }
                Some(val)
            })
            .collect();
        println!("{}", serde_json::to_string_pretty(&json_entries)?);
        return Ok(());
    }
    if entries.is_empty() {
        println!("No matching audio or pinned apps currently active.");
        return Ok(());
    }
    for e in &entries {
        let a = &e.info;
        let flags = format!(
            "{}{}{}{}{}",
            if e.is_pinned { "[PINNED] " } else { "" },
            if e.is_running { "" } else { "[OFFLINE] " },
            if a.is_playing_output { "OUT " } else { "" },
            if a.is_capturing_input { "IN " } else { "" },
            if a.is_active_voice_call() {
                "[CALL-VPAU]"
            } else {
                ""
            }
        );
        println!(
            "{} ({}) | root_pid={} | pids={:?} | ca_objs={:?} | {}",
            a.display_name,
            a.app_key,
            a.root_pid,
            a.pids,
            a.process_obj_ids,
            flags.trim()
        );
    }
    Ok(())
}

fn cmd_groups() -> Result<()> {
    let cfg = MeowSoundConfig::load_from(&MeowSoundConfig::default_path());
    let devices = list_devices()?;
    if cfg.output_groups.is_empty() {
        println!("No Multi-Device Output Groups configured yet.");
        return Ok(());
    }
    for g in &cfg.output_groups {
        let plan = select_group_members(&devices, &g.member_uids);
        let hfp = if plan.bt_hfp_degraded_names.is_empty() {
            String::new()
        } else {
            format!(" | [BT_HFP_16KHZ: {:?}]", plan.bt_hfp_degraded_names)
        };
        println!(
            "{} (id={}) | live={:?} | offline={:?}{hfp}",
            g.name, g.id, plan.live_ordered_uids, plan.offline_uids
        );
    }
    Ok(())
}

fn cmd_presets() {
    for p in EQ_PRESETS {
        println!("{:<18} {:<16} {:?}", p.id, p.name, p.gains_db);
    }
    let cfg = MeowSoundConfig::load_from(&MeowSoundConfig::default_path());
    for p in &cfg.custom_eq_presets {
        println!("{:<18} {:<16} {:?} [custom]", p.id, p.name, p.gains_db);
    }
}

fn cmd_effects(args: &[String]) -> Result<()> {
    let mut json = false;
    for arg in args {
        match arg.as_str() {
            "--json" => json = true,
            other => bail!("unknown effects flag: {other} (usage: meow-sound effects [--json])"),
        }
    }
    let effects = list_audio_unit_effects();
    if json {
        let enriched: Vec<serde_json::Value> = effects
            .iter()
            .map(|fx| {
                let mut val = serde_json::to_value(fx).unwrap_or(serde_json::Value::Null);
                if let Some(obj) = val.as_object_mut() {
                    obj.insert("code".to_owned(), fx.id.display_code().into());
                }
                val
            })
            .collect();
        println!("{}", serde_json::to_string_pretty(&enriched)?);
        return Ok(());
    }
    if effects.is_empty() {
        println!("No macOS Audio Unit effects found.");
        return Ok(());
    }
    for fx in &effects {
        println!(
            "{}: {} [{}]",
            fx.manufacturer,
            fx.name,
            fx.id.display_code()
        );
    }
    Ok(())
}

fn cmd_doctor() -> Result<()> {
    println!("=== MeowSound System Doctor ===");
    let ark_driver = Path::new("/Library/Audio/Plug-Ins/HAL/ARK.driver");
    if ark_driver.exists() {
        println!(
            "[WARN] /Library/Audio/Plug-Ins/HAL/ARK.driver is installed (Rogue Amoeba SoundSource driver)."
        );
    } else {
        println!("[OK]   No ARK.driver HAL plugin found.");
    }

    let ps = Command::new("pgrep")
        .args(["-fl", "SoundSource|arkaudiod"])
        .output();
    if let Ok(out) = ps {
        let txt = String::from_utf8_lossy(&out.stdout);
        let running: Vec<&str> = txt.lines().filter(|l| !l.trim().is_empty()).collect();
        if running.is_empty() {
            println!("[OK]   Neither SoundSource nor arkaudiod is currently running.");
        } else {
            println!("[WARN] Conflicting audio capture processes running:");
            for line in running {
                println!("       {line}");
            }
            println!(
                "       Tip: quit SoundSource & run `launchctl bootout gui/$(id -u)/com.rogueamoeba.arkaudiod` before testing."
            );
        }
    }

    let devices = list_devices()?;
    let def_out = default_device_uid(DeviceKind::Output).ok();
    let def_in = default_device_uid(DeviceKind::Input).ok();
    println!("[INFO] Live audio devices: {}", devices.len());
    for d in &devices {
        let mut tags = Vec::new();
        if def_out.as_deref() == Some(d.uid.as_str()) {
            tags.push("DEFAULT_OUT");
        }
        if def_in.as_deref() == Some(d.uid.as_str()) {
            tags.push("DEFAULT_IN");
        }
        if d.is_meowsound_group() {
            tags.push("OUTPUT_GROUP");
        }
        if d.is_bluetooth() && d.sample_rate <= 16_000.0 {
            tags.push("BT_HFP_16KHZ");
        }
        println!(
            "       {} ({:?}, {:.0} Hz, in={}, out={}) {}",
            d.name,
            d.transport,
            d.sample_rate,
            d.input_channels,
            d.output_channels,
            tags.join(" ")
        );
    }

    let apps = list_audio_apps()?;
    let active_calls: Vec<&str> = apps
        .iter()
        .filter(|a| a.is_active_voice_call())
        .map(|a| a.display_name.as_str())
        .collect();
    println!(
        "[INFO] Active audio apps: {} (active voice calls: {:?})",
        apps.len(),
        active_calls
    );
    Ok(())
}

fn cmd_group_test(args: &[String]) -> Result<()> {
    let mut seconds = 2_u64;
    let mut queries: Vec<&str> = Vec::new();
    let mut i = 0;
    while i < args.len() {
        if args[i] == "--seconds" && i + 1 < args.len() {
            seconds = args[i + 1].parse().context("invalid --seconds")?;
            i += 2;
        } else {
            queries.push(&args[i]);
            i += 1;
        }
    }
    if queries.is_empty() {
        bail!("usage: meow-sound group-test <dev1> [dev2...] [--seconds 2]");
    }
    let devices = list_devices()?;
    let mut member_uids = Vec::new();
    for q in queries {
        let dev = find_device(&devices, q, false)
            .with_context(|| format!("no output device matching '{q}'"))?;
        member_uids.push(dev.uid.clone());
    }
    let plan = select_group_members(&devices, &member_uids);
    if plan.live_ordered_uids.is_empty() {
        bail!("no eligible physical/virtual output devices matched");
    }
    println!(
        "Creating temporary stacked Multi-Device Output Group with {:?} for {seconds}s...",
        plan.live_ordered_uids
    );
    let session = OutputGroupSession::create(
        format!("cli-test-{}", std::process::id()),
        "MeowSound CLI Test Group".into(),
        plan.live_ordered_uids,
    )?;
    let uid = session.uid().to_owned();
    let visible = list_devices()?.iter().any(|d| d.uid == uid);
    println!("  Group UID={uid} visible_in_coreaudio={visible}");
    thread::sleep(Duration::from_secs(seconds));
    drop(session);
    thread::sleep(Duration::from_millis(150));
    let still_present = list_devices()?.iter().any(|d| d.uid == uid);
    println!("  Destroyed cleanly (still_present={still_present}).");
    Ok(())
}

fn cmd_tap_test(args: &[String]) -> Result<()> {
    let Some(app_query) = args.first() else {
        bail!(
            "usage: meow-sound tap-test <app-name-or-bundle-id> [--volume 0.5] [--preset <id>] [--denoise] [--output <name|uid>] [--seconds 5] [--unduck]"
        );
    };
    let mut volume = 0.5_f32;
    let mut preset_id: Option<String> = None;
    let mut output_query: Option<String> = None;
    let mut seconds = 5_u64;
    let mut unduck = false;
    let mut denoise = false;

    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--volume" if i + 1 < args.len() => {
                volume = args[i + 1].parse().context("invalid --volume")?;
                if !volume.is_finite() || !(0.0..=MAX_BOOST_GAIN).contains(&volume) {
                    bail!(
                        "--volume must be a finite number in 0.0..={MAX_BOOST_GAIN:.1} (got {volume})"
                    );
                }
                i += 2;
            }
            "--preset" if i + 1 < args.len() => {
                preset_id = Some(args[i + 1].clone());
                i += 2;
            }
            "--output" if i + 1 < args.len() => {
                output_query = Some(args[i + 1].clone());
                i += 2;
            }
            "--seconds" if i + 1 < args.len() => {
                seconds = args[i + 1].parse().context("invalid --seconds")?;
                i += 2;
            }
            "--unduck" => {
                unduck = true;
                i += 1;
            }
            "--denoise" => {
                denoise = true;
                i += 1;
            }
            other => bail!("unknown tap-test flag: {other}"),
        }
    }

    let cfg = MeowSoundConfig::load_from(&MeowSoundConfig::default_path());
    let (eq_enabled, eq_bands) = if let Some(ref pid) = preset_id {
        let (_, is_flat, gains) = cfg
            .resolve_eq_preset(pid)
            .with_context(|| format!("unknown EQ preset '{pid}' (run `meow-sound presets`)"))?;
        (!is_flat, gains)
    } else {
        (false, [0.0; EQ_BAND_COUNT])
    };

    let apps = list_audio_apps()?;
    let ql = app_query.to_lowercase();
    let app = apps
        .iter()
        .find(|a| {
            a.app_key.to_lowercase() == ql
                || a.display_name.to_lowercase() == ql
                || a.display_name.to_lowercase().contains(&ql)
                || a.app_key.to_lowercase().contains(&ql)
        })
        .with_context(|| format!("no active Core Audio app matching '{app_query}'"))?;

    let devices = list_devices()?;
    let target_uid = if let Some(ref oq) = output_query {
        find_device(&devices, oq, false)
            .with_context(|| format!("no output device matching '{oq}'"))?
            .uid
            .clone()
    } else {
        default_device_uid(DeviceKind::Output)?
    };

    // Expand MeowSound Output Group UIDs to their live hardware members so we never build
    // a forbidden nested Core Audio aggregate.
    let hw_output_uids = if is_meowsound_group_uid(&target_uid) {
        let group_id = target_uid.trim_start_matches(GROUP_UID_PREFIX);
        let group = cfg
            .output_groups
            .iter()
            .find(|g| g.id == group_id)
            .with_context(|| {
                format!("output group '{target_uid}' is not present in MeowSound config")
            })?;
        let plan = select_group_members(&devices, &group.member_uids);
        if plan.live_ordered_uids.is_empty() {
            bail!("output group '{}' has no live hardware members", group.name);
        }
        plan.live_ordered_uids
    } else {
        vec![target_uid.clone()]
    };

    let mut duck_guard = CallDuckingGuard::new(unduck);
    if unduck {
        let out_ids: Vec<u32> = devices
            .iter()
            .filter(|d| d.output_channels > 0)
            .map(|d| d.object_id)
            .collect();
        duck_guard.sync_output_devices(&out_ids);
    }

    let linear_gain = slider_to_linear_gain(volume);
    println!(
        "Tapping '{}' ({:?}) -> output '{}' (hw={:?}) at {:.0}% (gain={:.3}) eq={} denoise={} for {}s (unduck={})...",
        app.display_name,
        app.process_obj_ids,
        target_uid,
        hw_output_uids,
        volume * 100.0,
        linear_gain,
        preset_id.as_deref().unwrap_or("off"),
        denoise,
        seconds,
        unduck
    );
    let session = ProcessTapSession::start_with_dsp(
        app.app_key.clone(),
        app.process_obj_ids.clone(),
        target_uid,
        hw_output_uids,
        &TapInitialDsp {
            gain: linear_gain,
            eq_enabled,
            eq_bands_db: eq_bands,
            denoise_enabled: denoise,
            denoise_strength: 1.0,
            ..Default::default()
        },
    )?;

    for sec in 1..=seconds {
        thread::sleep(Duration::from_secs(1));
        let telem = session.telemetry();
        println!(
            "  [{sec}s] heartbeat={} zero_bufs={} vu=({:.3}, {:.3})",
            telem.heartbeat,
            telem.consecutive_zero_buffers,
            telem.vu.left_peak,
            telem.vu.right_peak
        );
    }
    drop(session);
    drop(duck_guard);
    println!("Tap stopped cleanly; direct audio restored.");
    Ok(())
}

fn run() -> Result<()> {
    let args: Vec<String> = env::args().skip(1).collect();
    if args.is_empty() {
        return print_summary();
    }

    match args[0].as_str() {
        "-h" | "--help" | "help" => {
            print_usage();
            return Ok(());
        }
        "devices" => return cmd_devices(args.iter().any(|a| a == "--json")),
        "apps" => {
            return cmd_apps(
                args.iter().any(|a| a == "--active"),
                args.iter().any(|a| a == "--json"),
            );
        }
        "groups" => return cmd_groups(),
        "presets" => {
            cmd_presets();
            return Ok(());
        }
        "effects" => return cmd_effects(&args[1..]),
        "doctor" => return cmd_doctor(),
        "tap-test" => return cmd_tap_test(&args[1..]),
        "group-test" => return cmd_group_test(&args[1..]),
        _ => {}
    }

    // nriley/SoundSource single-letter flag compatibility:
    if args[0].starts_with('-') && args[0].len() == 2 && args.len() <= 2 {
        let opt = args[0].as_bytes()[1] as char;
        let val = args.get(1).map(String::as_str);
        match (opt, val) {
            ('i', None) => {
                let uid = default_device_uid(DeviceKind::Input)?;
                let devs = list_devices()?;
                let name = devs
                    .iter()
                    .find(|d| d.uid == uid)
                    .map_or(uid.as_str(), |d| d.name.as_str());
                println!("{name}");
            }
            ('o', None) => {
                let uid = default_device_uid(DeviceKind::Output)?;
                let devs = list_devices()?;
                let name = devs
                    .iter()
                    .find(|d| d.uid == uid)
                    .map_or(uid.as_str(), |d| d.name.as_str());
                println!("{name}");
            }
            ('s', None) => {
                let uid = default_device_uid(DeviceKind::SystemAlert)?;
                let devs = list_devices()?;
                let name = devs
                    .iter()
                    .find(|d| d.uid == uid)
                    .map_or(uid.as_str(), |d| d.name.as_str());
                println!("{name}");
            }
            ('I', None) => {
                let uid = default_device_uid(DeviceKind::Input)?;
                println!("{:.3}", get_device_volume(&uid, true)?);
            }
            ('O', None) => {
                let uid = default_device_uid(DeviceKind::Output)?;
                let devs = list_devices()?;
                let is_sw = devs
                    .iter()
                    .find(|d| d.uid == uid)
                    .is_some_and(AudioDeviceInfo::supports_software_volume);
                if is_sw {
                    let cfg = MeowSoundConfig::load_from(&MeowSoundConfig::default_path());
                    println!("{:.3}", cfg.device_software_volume_for(&uid).volume);
                } else {
                    println!("{:.3}", get_device_volume(&uid, false)?);
                }
            }
            ('S', None) => {
                println!("{:.3}", get_alert_volume());
            }
            ('M', None) => {
                let uid = default_device_uid(DeviceKind::Output)?;
                let devs = list_devices()?;
                if devs
                    .iter()
                    .find(|d| d.uid == uid)
                    .is_some_and(AudioDeviceInfo::supports_software_volume)
                {
                    bail!(
                        "default output uses MeowSound software volume (no hardware mute); use the MeowSound menu bar app, ⌃⌥⌘M, or Super Volume Keys"
                    );
                }
                set_device_mute(&uid, false, true)?;
            }
            ('m', None) => {
                let uid = default_device_uid(DeviceKind::Output)?;
                let devs = list_devices()?;
                if devs
                    .iter()
                    .find(|d| d.uid == uid)
                    .is_some_and(AudioDeviceInfo::supports_software_volume)
                {
                    bail!(
                        "default output uses MeowSound software volume (no hardware mute); use the MeowSound menu bar app, ⌃⌥⌘M, or Super Volume Keys"
                    );
                }
                set_device_mute(&uid, false, false)?;
            }
            ('i', Some(query)) => {
                let devs = list_devices()?;
                let d = find_device(&devs, query, true)
                    .with_context(|| format!("input device not found: '{query}'"))?;
                set_default_device_by_uid(DeviceKind::Input, &d.uid)?;
            }
            ('o', Some(query)) => {
                let devs = list_devices()?;
                let d = find_device(&devs, query, false)
                    .with_context(|| format!("output device not found: '{query}'"))?;
                set_default_device_by_uid(DeviceKind::Output, &d.uid)?;
            }
            ('s', Some(query)) => {
                let devs = list_devices()?;
                let d = find_device(&devs, query, false)
                    .with_context(|| format!("system output device not found: '{query}'"))?;
                set_default_device_by_uid(DeviceKind::SystemAlert, &d.uid)?;
            }
            ('I', Some(v)) => {
                let vol = parse_unit_volume(v)?;
                let uid = default_device_uid(DeviceKind::Input)?;
                set_device_volume(&uid, true, vol)?;
            }
            ('O', Some(v)) => {
                let vol = parse_unit_volume(v)?;
                let uid = default_device_uid(DeviceKind::Output)?;
                let devs = list_devices()?;
                if devs
                    .iter()
                    .find(|d| d.uid == uid)
                    .is_some_and(AudioDeviceInfo::supports_software_volume)
                {
                    bail!(
                        "default output uses MeowSound software volume (no hardware volume control); adjust it via the MeowSound menu bar app, ⌃⌥⌘↑/↓, or Super Volume Keys"
                    );
                }
                set_device_volume(&uid, false, vol)?;
            }
            ('S', Some(v)) => {
                let vol = parse_unit_volume(v)?;
                set_alert_volume(vol)?;
            }
            _ => {
                print_usage();
                bail!("invalid option: {}", args[0]);
            }
        }
        return Ok(());
    }

    print_usage();
    bail!("unrecognized arguments: {}", args.join(" "));
}

fn parse_unit_volume(raw: &str) -> Result<f32> {
    let vol: f32 = raw
        .parse()
        .context("volume must be a number in 0.0..=1.0")?;
    if !vol.is_finite() || !(0.0..=1.0).contains(&vol) {
        print_usage();
        bail!("volume must be between 0.0 and 1.0 (got '{raw}')");
    }
    Ok(vol)
}

/// Runs the CLI with this process's arguments.
pub fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("meow-sound: {err:#}");
            ExitCode::FAILURE
        }
    }
}
