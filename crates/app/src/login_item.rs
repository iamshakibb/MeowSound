#![forbid(unsafe_code)]
//! Opt-in macOS Launch at Login via a clean user LaunchAgent (`KeepAlive = false`).
//!
//! Unlike `com.rogueamoeba.arkaudiod` (which sets `KeepAlive = true` and respawns
//! relentlessly after crashes or quit), MeowSound's LaunchAgent ONLY starts at login
//! (`RunAtLoad = true`, `KeepAlive = false`) so quitting MeowSound always stays quit.

use std::fs;
use std::path::{Path, PathBuf};

const LAUNCH_AGENT_LABEL: &str = "dev.meowsound.app";
const LEGACY_LAUNCH_AGENT_LABEL: &str = "dev.soundmix.app";

/// Returns `~/Library/LaunchAgents/dev.meowsound.app.plist`.
#[must_use]
pub fn launch_agent_plist_path() -> Option<PathBuf> {
    launch_agent_plist_path_for(LAUNCH_AGENT_LABEL)
}

fn legacy_launch_agent_plist_path() -> Option<PathBuf> {
    launch_agent_plist_path_for(LEGACY_LAUNCH_AGENT_LABEL)
}

fn launch_agent_plist_path_for(label: &str) -> Option<PathBuf> {
    let home = std::env::var_os("HOME")?;
    Some(
        PathBuf::from(home)
            .join("Library")
            .join("LaunchAgents")
            .join(format!("{label}.plist")),
    )
}

/// Returns `true` when `path` is inside macOS Gatekeeper's read-only App Translocation directory.
#[must_use]
pub fn is_app_translocated(path: &Path) -> bool {
    path.to_string_lossy().contains("/AppTranslocation/")
}

/// Returns `true` when `path` points to a binary inside a real macOS `.app/Contents/MacOS/` bundle.
#[must_use]
pub fn is_bundled_app_executable(path: &Path) -> bool {
    let s = path.to_string_lossy();
    s.contains(".app/Contents/MacOS/") && !is_app_translocated(path)
}

/// Extracts the first `<string>...</string>` entry inside `<key>ProgramArguments</key>` from a plist.
#[must_use]
pub fn parse_plist_program_path(xml: &str) -> Option<PathBuf> {
    let (_, after_key) = xml.split_once("<key>ProgramArguments</key>")?;
    let (_, after_open) = after_key.split_once("<string>")?;
    let (raw, _) = after_open.split_once("</string>")?;
    let unescaped = xml_unescape(raw.trim());
    (!unescaped.is_empty()).then(|| PathBuf::from(unescaped))
}

/// Returns `true` when the user LaunchAgent plist exists AND points to an existing executable.
#[must_use]
pub fn is_launch_at_login_enabled() -> bool {
    let Some(plist_path) = launch_agent_plist_path() else {
        return false;
    };
    let Ok(xml) = fs::read_to_string(&plist_path) else {
        return false;
    };
    parse_plist_program_path(&xml).is_some_and(|exe| exe.exists() && !is_app_translocated(&exe))
}

/// Repairs a **stale/missing** LaunchAgent target on startup ONLY when launched from a valid
/// `.app` bundle. Never overwrites an already-valid installed registration (so launching a dev
/// binary from a checkout never hijacks an installed `/Applications/MeowSound.app` login item).
pub fn sync_launch_at_login_path() {
    let Some(plist_path) = launch_agent_plist_path() else {
        return;
    };
    let Ok(current) = std::env::current_exe() else {
        return;
    };
    // Migrate legacy `dev.soundmix.app.plist` when launching from a valid MeowSound.app bundle.
    if !plist_path.exists()
        && is_bundled_app_executable(&current)
        && let Some(legacy_plist) = legacy_launch_agent_plist_path()
        && legacy_plist.exists()
        && write_plist(&plist_path, &current).is_ok()
    {
        let _ = fs::remove_file(&legacy_plist);
        return;
    }
    sync_launch_at_login_path_at(&plist_path, &current);
}

fn sync_launch_at_login_path_at(plist_path: &Path, current_exe: &Path) {
    let Ok(xml) = fs::read_to_string(plist_path) else {
        return;
    };
    if let Some(installed) = parse_plist_program_path(&xml)
        && installed.exists()
        && !is_app_translocated(&installed)
    {
        // Existing registration is valid and present on disk — preserve it untouched.
        return;
    }
    if is_bundled_app_executable(current_exe) {
        let _ = write_plist(plist_path, current_exe);
    }
}

/// Enables or disables Launch at Login by atomically writing or removing the LaunchAgent plist.
pub fn set_launch_at_login(enabled: bool) -> Result<(), String> {
    let plist_path =
        launch_agent_plist_path().ok_or_else(|| "Unable to resolve HOME directory".to_owned())?;

    if !enabled {
        if let Some(legacy_plist) = legacy_launch_agent_plist_path() {
            let _ = fs::remove_file(&legacy_plist);
        }
        match fs::remove_file(&plist_path) {
            Ok(()) => return Ok(()),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(err) => return Err(format!("Failed to remove LaunchAgent: {err}")),
        }
    }

    let exe = std::env::current_exe()
        .map_err(|err| format!("Failed to determine MeowSound executable path: {err}"))?;
    if is_app_translocated(&exe) {
        return Err(
            "Move MeowSound.app to /Applications before enabling Launch at Login (App Translocation path is temporary)."
                .to_owned(),
        );
    }
    if exe.to_str().is_none() {
        return Err("Executable path contains non-UTF-8 characters".to_owned());
    }

    write_plist(&plist_path, &exe)?;
    if let Some(legacy_plist) = legacy_launch_agent_plist_path() {
        let _ = fs::remove_file(&legacy_plist);
    }
    Ok(())
}

fn write_plist(plist_path: &Path, exe: &Path) -> Result<(), String> {
    if let Some(parent) = plist_path.parent() {
        fs::create_dir_all(parent)
            .map_err(|err| format!("Failed to create ~/Library/LaunchAgents: {err}"))?;
    }
    let body = render_launch_agent_plist(exe);
    let tmp = plist_path.with_extension("plist.tmp");
    fs::write(&tmp, body).map_err(|err| format!("Failed to write LaunchAgent plist: {err}"))?;
    fs::rename(&tmp, plist_path)
        .map_err(|err| format!("Failed to install LaunchAgent plist: {err}"))?;
    Ok(())
}

/// Renders the user LaunchAgent plist XML (`RunAtLoad = true`, `KeepAlive = false`).
#[must_use]
pub fn render_launch_agent_plist(exe_path: &Path) -> String {
    let escaped = xml_escape(&exe_path.to_string_lossy());
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key>
  <string>{LAUNCH_AGENT_LABEL}</string>
  <key>ProgramArguments</key>
  <array>
    <string>{escaped}</string>
  </array>
  <key>RunAtLoad</key>
  <true/>
  <key>KeepAlive</key>
  <false/>
  <key>ProcessType</key>
  <string>Interactive</string>
</dict>
</plist>
"#
    )
}

fn xml_escape(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            other => out.push(other),
        }
    }
    out
}

fn xml_unescape(raw: &str) -> String {
    raw.replace("&apos;", "'")
        .replace("&quot;", "\"")
        .replace("&gt;", ">")
        .replace("&lt;", "<")
        .replace("&amp;", "&")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plist_round_trip_disables_keep_alive_and_detects_translocation() {
        let exe = Path::new("/Applications/MeowSound & Co.app/Contents/MacOS/MeowSound");
        let xml = render_launch_agent_plist(exe);
        assert!(xml.contains("<key>RunAtLoad</key>\n  <true/>"));
        assert!(xml.contains("<key>KeepAlive</key>\n  <false/>"));
        assert!(xml.contains("/Applications/MeowSound &amp; Co.app/Contents/MacOS/MeowSound"));
        assert!(!xml.contains("KeepAlive</key>\n  <true/>"));
        assert_eq!(parse_plist_program_path(&xml).as_deref(), Some(exe));

        assert!(is_app_translocated(Path::new(
            "/private/var/folders/xx/yy/T/AppTranslocation/1234/d/MeowSound.app/Contents/MacOS/MeowSound"
        )));
        assert!(!is_app_translocated(exe));
        assert!(is_bundled_app_executable(exe));
        assert!(!is_bundled_app_executable(Path::new(
            "/tmp/target/debug/meow-sound-app"
        )));
    }

    #[test]
    fn startup_sync_preserves_valid_install_and_only_repairs_stale_from_bundle() {
        let dir = std::env::temp_dir().join(format!("meowsound-login-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let installed_bin = dir.join("MeowSound.app/Contents/MacOS/MeowSound");
        let dev_bin = dir.join("target/debug/meow-sound-app");
        let moved_bin = dir.join("Apps/MeowSound.app/Contents/MacOS/MeowSound");
        let plist = dir.join("dev.meowsound.app.plist");

        fs::create_dir_all(installed_bin.parent().unwrap()).unwrap();
        fs::write(&installed_bin, b"ok").unwrap();
        write_plist(&plist, &installed_bin).unwrap();

        // Running a dev binary while installed app still exists must NOT hijack the plist.
        sync_launch_at_login_path_at(&plist, &dev_bin);
        let xml = fs::read_to_string(&plist).unwrap();
        assert_eq!(
            parse_plist_program_path(&xml).as_deref(),
            Some(installed_bin.as_path())
        );

        // Even after installed app is deleted, a non-bundle dev binary must NOT overwrite it.
        fs::remove_file(&installed_bin).unwrap();
        sync_launch_at_login_path_at(&plist, &dev_bin);
        let xml = fs::read_to_string(&plist).unwrap();
        assert_eq!(
            parse_plist_program_path(&xml).as_deref(),
            Some(installed_bin.as_path())
        );

        // Launching a real moved `.app` bundle repairs the stale path cleanly.
        sync_launch_at_login_path_at(&plist, &moved_bin);
        let xml = fs::read_to_string(&plist).unwrap();
        assert_eq!(
            parse_plist_program_path(&xml).as_deref(),
            Some(moved_bin.as_path())
        );

        let _ = fs::remove_dir_all(&dir);
    }
}
