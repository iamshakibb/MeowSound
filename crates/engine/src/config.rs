//! Persistent configuration, Multi-Device Output Group definitions, and pure tap-eligibility rules.

use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

use directories::ProjectDirs;
use serde::{Deserialize, Serialize};
use sound_mix_dsp::{
    EQ_BAND_COUNT, MAX_BOOST_GAIN, MIN_GAIN, eq_bands_are_active, sanitize_eq_bands,
};
use tracing::warn;

/// Saved per-application mixing and 10-band EQ rule.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AppRule {
    #[serde(default = "default_volume")]
    pub volume: f32,
    #[serde(default)]
    pub muted: bool,
    #[serde(default)]
    pub output_uid: Option<String>,
    #[serde(default)]
    pub ignored: bool,
    #[serde(default)]
    pub eq_enabled: bool,
    #[serde(default)]
    pub eq_preset: Option<String>,
    #[serde(default = "default_eq_bands")]
    pub eq_bands_db: [f32; EQ_BAND_COUNT],
}

/// Persisted user-defined Multi-Device Output Group.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OutputGroupConfig {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub member_uids: Vec<String>,
}

impl OutputGroupConfig {
    pub fn sanitize(&mut self) {
        self.id = sanitize_group_id(&self.id);
        let trimmed = self.name.trim();
        self.name = if trimmed.is_empty() {
            format!("Group {}", self.id)
        } else {
            trimmed.to_owned()
        };
        let mut seen = HashSet::new();
        self.member_uids
            .retain(|u| !u.trim().is_empty() && seen.insert(u.clone()));
    }
}

const MAX_GROUP_ID_LEN: usize = 36;

/// Sanitizes an arbitrary string into a safe Core Audio UID slug fragment (`<= 36` ASCII chars).
#[must_use]
pub fn sanitize_group_id(raw: &str) -> String {
    let slug: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .take(MAX_GROUP_ID_LEN)
        .collect();
    let trimmed = slug.trim_matches('-');
    if trimmed.is_empty() {
        "group".to_owned()
    } else {
        trimmed.to_owned()
    }
}

/// Allocates a unique group ID within `MAX_GROUP_ID_LEN` that never collides or truncates on reload.
#[must_use]
pub fn allocate_unique_group_id(
    existing: &[OutputGroupConfig],
    preferred_name_or_id: &str,
) -> String {
    let base = sanitize_group_id(preferred_name_or_id);
    if !existing.iter().any(|g| g.id == base) {
        return base;
    }
    let mut suffix = 2usize;
    loop {
        let suffix_str = format!("-{suffix}");
        let max_prefix = MAX_GROUP_ID_LEN.saturating_sub(suffix_str.len());
        let prefix = base[..base.len().min(max_prefix)].trim_end_matches('-');
        let candidate = if prefix.is_empty() {
            format!("g{suffix_str}")
        } else {
            format!("{prefix}{suffix_str}")
        };
        if !existing.iter().any(|g| g.id == candidate) {
            return candidate;
        }
        suffix += 1;
    }
}

fn default_volume() -> f32 {
    1.0
}

fn default_true() -> bool {
    true
}

fn default_eq_bands() -> [f32; EQ_BAND_COUNT] {
    [0.0; EQ_BAND_COUNT]
}

impl Default for AppRule {
    fn default() -> Self {
        Self {
            volume: 1.0,
            muted: false,
            output_uid: None,
            ignored: false,
            eq_enabled: false,
            eq_preset: None,
            eq_bands_db: [0.0; EQ_BAND_COUNT],
        }
    }
}

impl AppRule {
    pub fn sanitize(&mut self) {
        if !self.volume.is_finite() {
            self.volume = 1.0;
        }
        self.volume = self.volume.clamp(MIN_GAIN, MAX_BOOST_GAIN);
        sanitize_eq_bands(&mut self.eq_bands_db);
    }

    #[must_use]
    pub fn has_active_eq(&self) -> bool {
        self.eq_enabled && eq_bands_are_active(&self.eq_bands_db)
    }

    #[must_use]
    pub fn is_modified(&self) -> bool {
        self.muted
            || (self.volume - 1.0).abs() > 0.005
            || self.output_uid.is_some()
            || self.has_active_eq()
    }
}

/// Top-level persisted SoundMix configuration.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SoundMixConfig {
    #[serde(default = "default_true")]
    pub keep_volume_during_calls: bool,
    #[serde(default = "default_true")]
    pub auto_bypass_calls: bool,
    #[serde(default)]
    pub apps: BTreeMap<String, AppRule>,
    #[serde(default)]
    pub output_groups: Vec<OutputGroupConfig>,
    /// Remembers if a SoundMix Output Group was the user's chosen default macOS output
    /// so it seamlessly re-selects after quit/relaunch or Login Item startup.
    #[serde(default)]
    pub preferred_default_output_group_id: Option<String>,
}

impl Default for SoundMixConfig {
    fn default() -> Self {
        Self {
            keep_volume_during_calls: true,
            auto_bypass_calls: true,
            apps: BTreeMap::new(),
            output_groups: Vec::new(),
            preferred_default_output_group_id: None,
        }
    }
}

impl SoundMixConfig {
    #[must_use]
    pub fn default_path() -> PathBuf {
        if let Some(dirs) = ProjectDirs::from("dev", "soundmix", "app") {
            dirs.config_dir().join("config.toml")
        } else {
            PathBuf::from("soundmix-config.toml")
        }
    }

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
                let mut seen_group_ids = HashSet::new();
                for group in &mut cfg.output_groups {
                    group.sanitize();
                }
                cfg.output_groups
                    .retain(|g| seen_group_ids.insert(g.id.clone()));
                if let Some(ref pref_id) = cfg.preferred_default_output_group_id
                    && !cfg.output_groups.iter().any(|g| &g.id == pref_id)
                {
                    cfg.preferred_default_output_group_id = None;
                }
                cfg
            }
            Err(err) => {
                warn!(path = %effective_path.display(), error = %err, "Failed to parse config; using defaults");
                Self::default()
            }
        }
    }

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
    fn lazy_tap_rules_protect_calls_and_activate_for_non_flat_eq() {
        let default_rule = AppRule::default();

        // Normal playback at 100%, no call, no EQ: do NOT tap.
        assert!(!should_tap_app(TapDecisionInput {
            rule: &default_rule,
            is_user_app: true,
            is_playing_output: true,
            is_active_voice_call: false,
            any_active_call_on_mac: false,
            keep_volume_during_calls: true,
            auto_bypass_calls: true,
        }));

        // Normal playback at 100%, active call elsewhere: DO tap user app so it stays un-ducked.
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

        // Call app itself with untouched rule and auto_bypass_calls OFF: still do NOT tap via un-duck rule.
        assert!(!should_tap_app(TapDecisionInput {
            rule: &default_rule,
            is_user_app: true,
            is_playing_output: true,
            is_active_voice_call: true,
            any_active_call_on_mac: true,
            keep_volume_during_calls: true,
            auto_bypass_calls: false,
        }));

        // Modified gain-only rule: bypassed on active call, lazy when idle, active when playing.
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
        assert!(!should_tap_app(TapDecisionInput {
            rule: &modified,
            is_user_app: true,
            is_playing_output: false,
            is_active_voice_call: false,
            any_active_call_on_mac: false,
            keep_volume_during_calls: true,
            auto_bypass_calls: true,
        }));
        assert!(should_tap_app(TapDecisionInput {
            rule: &modified,
            is_user_app: true,
            is_playing_output: true,
            is_active_voice_call: false,
            any_active_call_on_mac: false,
            keep_volume_during_calls: true,
            auto_bypass_calls: true,
        }));

        // Explicit mute or explicit output route pre-arms even while idle.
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

        // Ignored app: NEVER tap even with custom output, EQ, or active call.
        let ignored = AppRule {
            volume: 0.2,
            output_uid: Some("BuiltInSpeakerDevice".into()),
            ignored: true,
            eq_enabled: true,
            eq_bands_db: [5.0; EQ_BAND_COUNT],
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

        // EQ enabled but flat (0 dB): untouched, do NOT tap.
        let flat_eq = AppRule {
            eq_enabled: true,
            eq_bands_db: [0.0; EQ_BAND_COUNT],
            ..Default::default()
        };
        assert!(!flat_eq.is_modified());
        assert!(!should_tap_app(TapDecisionInput {
            rule: &flat_eq,
            is_user_app: true,
            is_playing_output: true,
            is_active_voice_call: false,
            any_active_call_on_mac: false,
            keep_volume_during_calls: true,
            auto_bypass_calls: true,
        }));

        // Non-flat EQ activates lazily when playing and respects call bypass.
        let bass_eq = AppRule {
            eq_enabled: true,
            eq_preset: Some("bass_boost".into()),
            eq_bands_db: [5.5, 4.5, 3.0, 1.5, 0.0, 0.0, 0.0, 0.5, 1.0, 1.0],
            ..Default::default()
        };
        assert!(bass_eq.is_modified());
        assert!(should_tap_app(TapDecisionInput {
            rule: &bass_eq,
            is_user_app: true,
            is_playing_output: true,
            is_active_voice_call: false,
            any_active_call_on_mac: false,
            keep_volume_during_calls: true,
            auto_bypass_calls: true,
        }));
        assert!(!should_tap_app(TapDecisionInput {
            rule: &bass_eq,
            is_user_app: true,
            is_playing_output: false,
            is_active_voice_call: false,
            any_active_call_on_mac: false,
            keep_volume_during_calls: true,
            auto_bypass_calls: true,
        }));
        assert!(!should_tap_app(TapDecisionInput {
            rule: &bass_eq,
            is_user_app: true,
            is_playing_output: true,
            is_active_voice_call: true,
            any_active_call_on_mac: true,
            keep_volume_during_calls: true,
            auto_bypass_calls: true,
        }));
    }

    #[test]
    fn unique_group_id_allocation_prevents_slug_collisions() {
        let existing = vec![
            OutputGroupConfig {
                id: "desk".into(),
                name: "Desk".into(),
                member_uids: vec!["a".into()],
            },
            OutputGroupConfig {
                id: "desk-2".into(),
                name: "Desk!".into(),
                member_uids: vec!["b".into()],
            },
            OutputGroupConfig {
                id: "group".into(),
                name: "Наушники".into(),
                member_uids: vec!["c".into()],
            },
        ];
        assert_eq!(allocate_unique_group_id(&existing, "Desk"), "desk-3");
        assert_eq!(allocate_unique_group_id(&existing, "desk!"), "desk-3");
        assert_eq!(allocate_unique_group_id(&existing, "Колонки"), "group-2");

        // Maximum-length (36-char) colliding names must fit inside 36 chars and survive reload intact.
        let max_name = "abcdefghijklmnopqrstuvwxyz0123456789";
        let mut cfg = SoundMixConfig::default();
        let id1 = allocate_unique_group_id(&cfg.output_groups, max_name);
        cfg.output_groups.push(OutputGroupConfig {
            id: id1.clone(),
            name: max_name.into(),
            member_uids: vec!["dev-a".into()],
        });
        let id2 = allocate_unique_group_id(&cfg.output_groups, max_name);
        assert_ne!(id1, id2);
        assert!(id2.len() <= MAX_GROUP_ID_LEN);
        cfg.output_groups.push(OutputGroupConfig {
            id: id2.clone(),
            name: max_name.into(),
            member_uids: vec!["dev-b".into()],
        });

        let dir = std::env::temp_dir().join(format!("soundmix-maxlen-{}", std::process::id()));
        let path = dir.join("config.toml");
        cfg.save_to(&path).unwrap();
        let reloaded = SoundMixConfig::load_from(&path);
        assert_eq!(reloaded.output_groups.len(), 2);
        assert_eq!(reloaded.output_groups[0].id, id1);
        assert_eq!(reloaded.output_groups[1].id, id2);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn config_round_trip_and_v1_backward_compatibility() {
        let v1_toml = r#"
keep_volume_during_calls = true
auto_bypass_calls = true

[apps."app.zen-browser.zen"]
volume = 1.25
muted = false
ignored = false
"#;
        let dir = std::env::temp_dir().join(format!("soundmix-cfg-v2-{}", std::process::id()));
        let path = dir.join("config.toml");
        fs::create_dir_all(&dir).unwrap();
        fs::write(&path, v1_toml).unwrap();

        let v1_loaded = SoundMixConfig::load_from(&path);
        let zen = v1_loaded.rule_for("app.zen-browser.zen");
        assert!((zen.volume - 1.25).abs() < 1e-6);
        assert!(!zen.eq_enabled);
        assert_eq!(zen.eq_bands_db, [0.0; EQ_BAND_COUNT]);
        assert_eq!(v1_loaded.output_groups, Vec::new());
        assert_eq!(v1_loaded.preferred_default_output_group_id, None);

        let mut cfg = SoundMixConfig {
            preferred_default_output_group_id: Some("desk".into()),
            ..Default::default()
        };
        cfg.apps.insert(
            "app.zen-browser.zen".into(),
            AppRule {
                volume: 1.5,
                muted: false,
                output_uid: Some("dev.soundmix.group.desk".into()),
                ignored: false,
                eq_enabled: true,
                eq_preset: Some("bass_boost".into()),
                eq_bands_db: [5.5, 4.5, 3.0, 1.5, 0.0, 0.0, 0.0, 0.5, 1.0, 1.0],
            },
        );
        cfg.output_groups.push(OutputGroupConfig {
            id: "desk".into(),
            name: "Desk + Headphones".into(),
            member_uids: vec!["BuiltInSpeakerDevice".into(), "bt-bud".into()],
        });
        cfg.save_to(&path).unwrap();
        let loaded = SoundMixConfig::load_from(&path);
        assert_eq!(loaded, cfg);
        let _ = fs::remove_dir_all(&dir);
    }
}
