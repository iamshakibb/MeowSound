//! Persistent configuration and pure tap-eligibility rules.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use directories::ProjectDirs;
use serde::{Deserialize, Serialize};
use sound_mix_dsp::{MAX_BOOST_GAIN, MIN_GAIN};
use tracing::warn;

/// Saved per-application mixing rule.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AppRule {
    /// Linear gain in `[0.0, 2.0]` (1.0 = 100%, 2.0 = 200% soft-limited boost).
    #[serde(default = "default_volume")]
    pub volume: f32,
    #[serde(default)]
    pub muted: bool,
    /// Optional explicit output `DeviceUID`. `None` means follow system default output.
    #[serde(default)]
    pub output_uid: Option<String>,
    /// When true, SoundMix never taps this app (direct macOS hardware path).
    #[serde(default)]
    pub ignored: bool,
}

fn default_volume() -> f32 {
    1.0
}

fn default_true() -> bool {
    true
}

impl Default for AppRule {
    fn default() -> Self {
        Self {
            volume: 1.0,
            muted: false,
            output_uid: None,
            ignored: false,
        }
    }
}

impl AppRule {
    /// Clamps non-finite or out-of-range volume values.
    pub fn sanitize(&mut self) {
        if !self.volume.is_finite() {
            self.volume = 1.0;
        }
        self.volume = self.volume.clamp(MIN_GAIN, MAX_BOOST_GAIN);
    }

    /// True when the rule differs from untouched native macOS playback.
    #[must_use]
    pub fn is_modified(&self) -> bool {
        self.muted || (self.volume - 1.0).abs() > 0.005 || self.output_uid.is_some()
    }
}

/// Top-level persisted SoundMix configuration.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SoundMixConfig {
    /// Keep non-call apps loud during FaceTime/WhatsApp/Zoom calls via `AudioDeviceDuck(0.999)`.
    #[serde(default = "default_true")]
    pub keep_volume_during_calls: bool,
    /// Automatically avoid tapping apps actively capturing microphone + playing output
    /// (preserves echo cancellation and prevents faint call audio).
    #[serde(default = "default_true")]
    pub auto_bypass_calls: bool,
    /// Per-app rules keyed by stable `app_key` (bundle ID or `exec:<name>`).
    #[serde(default)]
    pub apps: BTreeMap<String, AppRule>,
}

impl Default for SoundMixConfig {
    fn default() -> Self {
        Self {
            keep_volume_during_calls: true,
            auto_bypass_calls: true,
            apps: BTreeMap::new(),
        }
    }
}

impl SoundMixConfig {
    /// Returns the default config file path under `~/Library/Application Support/dev.soundmix.app/config.toml`.
    #[must_use]
    pub fn default_path() -> PathBuf {
        if let Some(dirs) = ProjectDirs::from("dev", "soundmix", "app") {
            dirs.config_dir().join("config.toml")
        } else {
            PathBuf::from("soundmix-config.toml")
        }
    }

    /// Loads config from `path`, importing a legacy `dev.soundmix.SoundMix/config.toml`
    /// if `path` is the default path and does not exist yet.
    #[must_use]
    pub fn load_from(path: &Path) -> Self {
        let effective_path = if path.exists() {
            path.to_path_buf()
        } else if path == Self::default_path()
            && let Some(legacy_dirs) = ProjectDirs::from("dev", "soundmix", "SoundMix")
            && legacy_dirs.config_dir().join("config.toml").exists()
        {
            legacy_dirs.config_dir().join("config.toml")
        } else {
            return Self::default();
        };
        let Ok(raw) = fs::read_to_string(&effective_path) else {
            return Self::default();
        };
        match toml::from_str::<Self>(&raw) {
            Ok(mut cfg) => {
                for rule in cfg.apps.values_mut() {
                    rule.sanitize();
                }
                cfg
            }
            Err(err) => {
                warn!(path = %effective_path.display(), error = %err, "Failed to parse config; using defaults");
                Self::default()
            }
        }
    }

    /// Atomically writes config to `path` (temp file + rename).
    pub fn save_to(&self, path: &Path) -> std::io::Result<()> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let body = toml::to_string_pretty(self)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
        let tmp = path.with_extension("toml.tmp");
        fs::write(&tmp, body)?;
        fs::rename(tmp, path)?;
        Ok(())
    }

    #[must_use]
    pub fn rule_for(&self, app_key: &str) -> AppRule {
        self.apps.get(app_key).cloned().unwrap_or_default()
    }
}

/// Context needed to decide whether an application should currently hold an active Process Tap.
#[derive(Debug, Clone, Copy)]
pub struct TapDecisionInput<'a> {
    pub rule: &'a AppRule,
    pub is_user_app: bool,
    pub is_playing_output: bool,
    pub is_active_voice_call: bool,
    pub any_active_call_on_mac: bool,
    pub keep_volume_during_calls: bool,
    pub auto_bypass_calls: bool,
}

/// Pure decision function for per-app Process Tap activation.
///
/// Design invariants:
/// 1. Ignored apps are NEVER tapped.
/// 2. Active duplex call apps (mic + speaker) are bypassed when `auto_bypass_calls` is on.
/// 3. Explicit mute or explicit output-route rules pre-arm their non-blocking tap even while
///    the app's HAL stream is idle so brief sounds (e.g. 80 ms alerts) never leak on frame 0.
/// 4. Gain-only rules and call un-ducking activate lazily only while `is_playing_output` is true.
/// 5. Call un-ducking taps ONLY user apps that are not themselves the active call app.
#[must_use]
pub fn should_tap_app(input: TapDecisionInput<'_>) -> bool {
    if input.rule.ignored {
        return false;
    }
    if input.auto_bypass_calls && input.is_active_voice_call {
        return false;
    }
    if input.rule.muted || input.rule.output_uid.is_some() {
        return true;
    }
    if !input.is_playing_output {
        return false;
    }
    if input.rule.is_modified() {
        return true;
    }
    input.keep_volume_during_calls
        && input.any_active_call_on_mac
        && input.is_user_app
        && !input.is_active_voice_call
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lazy_tap_rules_protect_calls_and_skip_idle_apps() {
        let default_rule = AppRule::default();

        // Normal playback at 100%, no call: do NOT tap.
        assert!(!should_tap_app(TapDecisionInput {
            rule: &default_rule,
            is_user_app: true,
            is_playing_output: true,
            is_active_voice_call: false,
            any_active_call_on_mac: false,
            keep_volume_during_calls: true,
            auto_bypass_calls: true,
        }));

        // Normal playback at 100%, active WhatsApp call elsewhere: DO tap Zen so it stays un-ducked!
        assert!(should_tap_app(TapDecisionInput {
            rule: &default_rule,
            is_user_app: true,
            is_playing_output: true,
            is_active_voice_call: false,
            any_active_call_on_mac: true,
            keep_volume_during_calls: true,
            auto_bypass_calls: true,
        }));

        // Background daemon during a call: do NOT tap via un-duck rule.
        assert!(!should_tap_app(TapDecisionInput {
            rule: &default_rule,
            is_user_app: false,
            is_playing_output: true,
            is_active_voice_call: false,
            any_active_call_on_mac: true,
            keep_volume_during_calls: true,
            auto_bypass_calls: true,
        }));

        // Call app itself with untouched rule and auto_bypass_calls OFF: still do NOT tap via un-duck rule!
        assert!(!should_tap_app(TapDecisionInput {
            rule: &default_rule,
            is_user_app: true,
            is_playing_output: true,
            is_active_voice_call: true,
            any_active_call_on_mac: true,
            keep_volume_during_calls: true,
            auto_bypass_calls: false,
        }));

        // Active WhatsApp call with modified rule and auto_bypass_calls ON: NEVER tap.
        let modified = AppRule {
            volume: 0.5,
            ..Default::default()
        };
        assert!(!should_tap_app(TapDecisionInput {
            rule: &modified,
            is_user_app: true,
            is_playing_output: true,
            is_active_voice_call: true,
            any_active_call_on_mac: true,
            keep_volume_during_calls: true,
            auto_bypass_calls: true,
        }));

        // Modified gain-only app that is NOT currently playing output: stays lazy until playback starts.
        assert!(!should_tap_app(TapDecisionInput {
            rule: &modified,
            is_user_app: true,
            is_playing_output: false,
            is_active_voice_call: false,
            any_active_call_on_mac: false,
            keep_volume_during_calls: true,
            auto_bypass_calls: true,
        }));

        // Explicit mute or explicit output route pre-arms even while idle so short alerts never leak.
        let muted_rule = AppRule {
            muted: true,
            ..Default::default()
        };
        assert!(should_tap_app(TapDecisionInput {
            rule: &muted_rule,
            is_user_app: true,
            is_playing_output: false,
            is_active_voice_call: false,
            any_active_call_on_mac: false,
            keep_volume_during_calls: true,
            auto_bypass_calls: true,
        }));
        let routed_rule = AppRule {
            output_uid: Some("BuiltInSpeakerDevice".into()),
            ..Default::default()
        };
        assert!(should_tap_app(TapDecisionInput {
            rule: &routed_rule,
            is_user_app: true,
            is_playing_output: false,
            is_active_voice_call: false,
            any_active_call_on_mac: false,
            keep_volume_during_calls: true,
            auto_bypass_calls: true,
        }));

        // Ignored app: NEVER tap even with custom output or call active.
        let ignored = AppRule {
            volume: 0.2,
            output_uid: Some("BuiltInSpeakerDevice".into()),
            ignored: true,
            ..Default::default()
        };
        assert!(!should_tap_app(TapDecisionInput {
            rule: &ignored,
            is_user_app: true,
            is_playing_output: true,
            is_active_voice_call: false,
            any_active_call_on_mac: true,
            keep_volume_during_calls: true,
            auto_bypass_calls: true,
        }));

        // Modified playing app without call: DO tap.
        assert!(should_tap_app(TapDecisionInput {
            rule: &modified,
            is_user_app: true,
            is_playing_output: true,
            is_active_voice_call: false,
            any_active_call_on_mac: false,
            keep_volume_during_calls: true,
            auto_bypass_calls: true,
        }));
    }

    #[test]
    fn config_round_trip_and_sanitization() {
        let dir = std::env::temp_dir().join(format!("soundmix-cfg-test-{}", std::process::id()));
        let path = dir.join("config.toml");
        let mut cfg = SoundMixConfig::default();
        cfg.apps.insert(
            "app.zen-browser.zen".into(),
            AppRule {
                volume: 1.5,
                muted: false,
                output_uid: Some("BuiltInSpeakerDevice".into()),
                ignored: false,
            },
        );
        cfg.save_to(&path).unwrap();
        let loaded = SoundMixConfig::load_from(&path);
        assert_eq!(loaded, cfg);
        let _ = fs::remove_dir_all(&dir);
    }
}
