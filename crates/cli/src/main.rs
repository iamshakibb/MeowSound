#![forbid(unsafe_code)]
//! `sound-mix` CLI — compatible with `nriley/SoundSource` flags plus modern per-app inspection,
//! diagnostics (`doctor`), and live Process Tap verification (`tap-test`).

use std::env;
use std::path::Path;
use std::process::{Command, ExitCode};
use std::thread;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use sound_mix_hal::{
    AudioDeviceInfo, CallDuckingGuard, DeviceKind, ProcessTapSession, default_device_uid,
    get_alert_volume, get_device_mute, get_device_volume, list_audio_apps, list_devices,
    set_alert_volume, set_default_device_by_uid, set_device_mute, set_device_volume,
};

fn print_usage() {
    eprintln!(
        "\
usage: sound-mix [-ios] [device]
   or: sound-mix [-IOS] volume
   or: sound-mix [-Mm]
   or: sound-mix <devices|apps|doctor|tap-test> [args]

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
  apps [--json]      list audio apps grouped by responsible parent app
  doctor             check HAL plugins (ARK.driver), running arkaudiod, sample rates
  tap-test <app> [--volume 0.5] [--output <name|uid>] [--seconds 5] [--unduck]
                     run a live Process Tap smoke test (restores direct audio on exit)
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
    // Exact UID match first, then exact case-insensitive name, then substring.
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
    let def_out = default_device_uid(DeviceKind::Output).ok();
    let def_in = default_device_uid(DeviceKind::Input).ok();
    let def_sys = default_device_uid(DeviceKind::SystemAlert).ok();

    let out_vol = def_out
        .as_deref()
        .and_then(|u| get_device_volume(u, false).ok());
    let out_muted = def_out
        .as_deref()
        .and_then(|u| get_device_mute(u, false).ok())
        .unwrap_or(false);
    let in_vol = def_in
        .as_deref()
        .and_then(|u| get_device_volume(u, true).ok());
    let sys_vol = get_alert_volume();

    let out_hdr = if out_muted { "Output muted" } else { "Output" };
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
    if json {
        println!("{}", serde_json::to_string_pretty(&devices)?);
        return Ok(());
    }
    for d in &devices {
        println!(
            "{} | uid={} | {:?} | {:.0}Hz | in={} out={} | id={}",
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

fn cmd_apps(json: bool) -> Result<()> {
    let apps = list_audio_apps()?;
    if json {
        println!("{}", serde_json::to_string_pretty(&apps)?);
        return Ok(());
    }
    if apps.is_empty() {
        println!("No audio processes currently active.");
        return Ok(());
    }
    for a in &apps {
        let flags = format!(
            "{}{}{}",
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

fn cmd_doctor() -> Result<()> {
    println!("=== SoundMix System Doctor ===");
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

fn cmd_tap_test(args: &[String]) -> Result<()> {
    let Some(app_query) = args.first() else {
        bail!(
            "usage: sound-mix tap-test <app-name-or-bundle-id> [--volume 0.5] [--output <name|uid>] [--seconds 5] [--unduck]"
        );
    };
    let mut volume = 0.5_f32;
    let mut output_query: Option<String> = None;
    let mut seconds = 5_u64;
    let mut unduck = false;

    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--volume" if i + 1 < args.len() => {
                volume = args[i + 1].parse().context("invalid --volume")?;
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
            other => bail!("unknown tap-test flag: {other}"),
        }
    }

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

    let mut duck_guard = CallDuckingGuard::new(unduck);
    if unduck {
        let out_ids: Vec<u32> = devices
            .iter()
            .filter(|d| d.output_channels > 0)
            .map(|d| d.object_id)
            .collect();
        duck_guard.sync_output_devices(&out_ids);
    }

    println!(
        "Tapping '{}' ({:?}) -> output '{}' at {:.0}% for {}s (unduck={})...",
        app.display_name,
        app.process_obj_ids,
        target_uid,
        volume * 100.0,
        seconds,
        unduck
    );
    let session = ProcessTapSession::start(
        app.app_key.clone(),
        app.process_obj_ids.clone(),
        target_uid,
        volume,
        false,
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
        "apps" => return cmd_apps(args.iter().any(|a| a == "--json")),
        "doctor" => return cmd_doctor(),
        "tap-test" => return cmd_tap_test(&args[1..]),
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
                println!("{:.3}", get_device_volume(&uid, false)?);
            }
            ('S', None) => {
                println!("{:.3}", get_alert_volume());
            }
            ('M', None) => {
                let uid = default_device_uid(DeviceKind::Output)?;
                set_device_mute(&uid, false, true)?;
            }
            ('m', None) => {
                let uid = default_device_uid(DeviceKind::Output)?;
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

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("sound-mix: {err:#}");
            ExitCode::FAILURE
        }
    }
}
