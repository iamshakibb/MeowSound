//! Persistent configuration, Multi-Device Output Group definitions, and pure tap-eligibility rules.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::io::{Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

/// Maximum Audio Unit slot `instance_id` representable in TOML's signed 64-bit integers.
const MAX_TOML_SAFE_AU_ID: u64 = i64::MAX as u64;
/// Process-wide monotonic AU slot ID counter so deleting and re-adding a slot never reuses IDs.
static NEXT_AU_INSTANCE_ID: AtomicU64 = AtomicU64::new(1);

fn advance_au_id_floor(seen_id: u64) {
    if seen_id > 0 && seen_id < MAX_TOML_SAFE_AU_ID {
        let next_floor = seen_id + 1;
        let _ = NEXT_AU_INSTANCE_ID.fetch_max(next_floor, Ordering::Relaxed);
    }
}

fn allocate_monotonic_au_id(used: &HashSet<u64>) -> u64 {
    loop {
        let candidate = NEXT_AU_INSTANCE_ID
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |cur| {
                let next = if cur == 0 || cur >= MAX_TOML_SAFE_AU_ID {
                    1
                } else {
                    cur + 1
                };
                Some(next)
            })
            .unwrap_or(1);
        let id = if candidate == 0 || candidate > MAX_TOML_SAFE_AU_ID {
            1
        } else {
            candidate
        };
        if !used.contains(&id) {
            return id;
        }
    }
}

use directories::ProjectDirs;
use meow_sound_dsp::{
    EQ_BAND_COUNT, MAX_BOOST_GAIN, MIN_GAIN, denoise_strength_is_active, eq_bands_are_active,
    find_eq_preset, sanitize_balance, sanitize_denoise_strength, sanitize_eq_bands,
    slider_to_linear_gain,
};
use meow_sound_hal::{
    AuComponentId, LEGACY_GROUP_UID_PREFIX, MAX_AU_SLOTS, fsync, group_uid_for_id,
};
use serde::{Deserialize, Serialize};
use tracing::{error, warn};

/// Persisted Audio Unit effect slot inside an application's effects chain.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AuEffectSlot {
    /// Stable per-slot instance ID used to address UI commands and detect same-component swaps.
    #[serde(default)]
    pub instance_id: u64,
    pub id: AuComponentId,
    #[serde(default)]
    pub name: String,
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// Saved scalar Audio Unit parameter values keyed by canonical decimal `AudioUnitParameterID`
    /// string (TOML requires string table keys).
    #[serde(default)]
    pub params: BTreeMap<String, f32>,
    /// Set after this slot was in flight during crashes on two consecutive launches; a quarantined
    /// slot is never instantiated until the user re-enables it.
    #[serde(default)]
    pub quarantined: bool,
}

const MAX_AU_SAVED_PARAMS: usize = 64;

impl AuEffectSlot {
    pub fn sanitize(&mut self) {
        let cleaned = clean_display_label(&self.name);
        let chosen = if cleaned.is_empty() {
            self.id.display_code()
        } else {
            cleaned
        };
        let capped: String = chosen.chars().take(48).collect();
        capped.trim().clone_into(&mut self.name);
        let mut canonical = BTreeMap::new();
        for (k, &v) in &self.params {
            if canonical.len() >= MAX_AU_SAVED_PARAMS {
                break;
            }
            if v.is_finite()
                && let Ok(pid) = k.trim().parse::<u32>()
            {
                canonical.insert(pid.to_string(), v);
            }
        }
        self.params = canonical;
    }

    #[must_use]
    pub fn param_value(&self, param_id: u32) -> Option<f32> {
        self.params.get(&param_id.to_string()).copied()
    }

    pub fn set_param(&mut self, param_id: u32, value: f32) {
        if !value.is_finite() {
            return;
        }
        let key = param_id.to_string();
        if self.params.contains_key(&key) || self.params.len() < MAX_AU_SAVED_PARAMS {
            self.params.insert(key, value);
        }
    }

    #[must_use]
    pub fn param_pairs(&self) -> Vec<(u32, f32)> {
        self.params
            .iter()
            .filter_map(|(k, &v)| {
                k.parse::<u32>()
                    .ok()
                    .filter(|_| v.is_finite())
                    .map(|id| (id, v))
            })
            .collect()
    }
}

/// Saved per-application mixing, stereo balance, mono downmix, 10-band EQ, and Audio Unit FX rule.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AppRule {
    #[serde(default = "default_volume")]
    pub volume: f32,
    #[serde(default)]
    pub muted: bool,
    /// Stereo pan/balance in `[-1.0, +1.0]` (`-1.0` = full Left, `0.0` = Center, `+1.0` = full Right).
    #[serde(default)]
    pub balance: f32,
    /// Collapses stereo L/R to dual-mono before balance (useful for podcasts or single-earbud listening).
    #[serde(default)]
    pub mono_downmix: bool,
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
    /// Per-app neural output noise cancellation (RNNoise — removes fan, wind, and room hiss).
    #[serde(default)]
    pub denoise_enabled: bool,
    /// Noise cancellation wet/dry strength in `[0.0, 1.0]` (`1.0` = 100% full suppression).
    #[serde(default = "default_denoise_strength")]
    pub denoise_strength: f32,
    /// Ordered Audio Unit (`aufx` / `aumf`) effects hosted for this app.
    #[serde(default)]
    pub au_effects: Vec<AuEffectSlot>,
}

const MAX_PRESET_NAME_CHARS: usize = 32;
const MAX_PINNED_NAME_CHARS: usize = 64;
const MAX_PINNED_KEY_CHARS: usize = 255;
/// Maximum number of user-pinned favorite applications persisted in `config.toml`.
pub const MAX_PINNED_APPS: usize = 64;

/// Compares two application keys using macOS bundle-ID case-insensitivity while keeping
/// executable-name (`exec:...`) keys exact.
#[must_use]
pub fn app_keys_match(a: &str, b: &str) -> bool {
    if a.starts_with("exec:") || b.starts_with("exec:") {
        a == b
    } else {
        a.eq_ignore_ascii_case(b)
    }
}

/// Canonical lookup key for deduplicating bundle IDs case-insensitively while keeping `exec:` exact.
#[must_use]
pub fn canonical_app_key(key: &str) -> String {
    if key.starts_with("exec:") {
        key.to_owned()
    } else {
        key.to_ascii_lowercase()
    }
}

/// Strips whitespace, Unicode bidi/BOM marks, and ASCII control characters from display labels.
#[must_use]
pub fn clean_display_label(raw: &str) -> String {
    let cleaned: String = raw
        .chars()
        .filter(|c| {
            !c.is_control()
                && !matches!(
                    c,
                    '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{feff}'
                )
        })
        .collect();
    cleaned.trim().to_owned()
}

/// Returns true if `app_key` is MeowSound itself or an internal audio daemon that must never be pinned.
#[must_use]
pub fn is_unpinnable_app_key(app_key: &str) -> bool {
    let k = app_key.trim();
    k.is_empty()
        || k.eq_ignore_ascii_case("dev.meowsound.app")
        || k.eq_ignore_ascii_case("exec:meow-sound-app")
        || k.eq_ignore_ascii_case("exec:MeowSound")
        || k.eq_ignore_ascii_case("dev.soundmix.app")
        || k.eq_ignore_ascii_case("exec:sound-mix-app")
        || k.eq_ignore_ascii_case("exec:SoundMix")
        || k.eq_ignore_ascii_case("com.apple.audio.coreaudiod")
        || k.eq_ignore_ascii_case("com.apple.systemsoundserverd")
        || k.eq_ignore_ascii_case("com.rogueamoeba.arkaudiod")
}

/// Validates that a stored `.app` bundle path is absolute, has no `..` traversal, and ends in `.app`.
#[must_use]
pub fn is_valid_app_bundle_path(path: &Path) -> bool {
    use std::path::Component;
    path.is_absolute()
        && path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("app"))
        && !path.components().any(|c| matches!(c, Component::ParentDir))
}

/// User-pinned ("starred") application kept visible in the Applications list even when silent
/// or closed, preserving user order and native icon path.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PinnedAppConfig {
    pub app_key: String,
    pub display_name: String,
    #[serde(default)]
    pub bundle_path: Option<PathBuf>,
}

impl PinnedAppConfig {
    pub fn sanitize(&mut self) {
        let key_clean: String = clean_display_label(&self.app_key)
            .chars()
            .take(MAX_PINNED_KEY_CHARS)
            .collect();
        self.app_key = key_clean;
        let raw_name = clean_display_label(&self.display_name);
        let chosen = if raw_name.is_empty() {
            self.app_key.clone()
        } else {
            raw_name
        };
        let capped: String = chosen.chars().take(MAX_PINNED_NAME_CHARS).collect();
        capped.trim().clone_into(&mut self.display_name);
        if self
            .bundle_path
            .as_ref()
            .is_some_and(|p| !is_valid_app_bundle_path(p))
        {
            self.bundle_path = None;
        }
    }
}

/// User-defined custom 10-band EQ preset persisted in `config.toml`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CustomEqPreset {
    pub id: String,
    pub name: String,
    #[serde(default = "default_eq_bands")]
    pub gains_db: [f32; EQ_BAND_COUNT],
}

impl CustomEqPreset {
    pub fn sanitize(&mut self) {
        self.id = sanitize_slug(&self.id, "preset");
        let raw_trimmed = self.name.trim();
        let chosen = if raw_trimmed.is_empty() {
            format!("Preset {}", self.id)
        } else {
            raw_trimmed.to_owned()
        };
        let capped: String = chosen.chars().take(MAX_PRESET_NAME_CHARS).collect();
        capped.trim().clone_into(&mut self.name);
        sanitize_eq_bands(&mut self.gains_db);
    }
}

/// Allocates a unique custom EQ preset ID within `MAX_GROUP_ID_LEN` that collides with neither
/// built-in `EQ_PRESETS` nor existing `custom_eq_presets`.
#[must_use]
pub fn allocate_unique_preset_id(existing: &[CustomEqPreset], preferred_name: &str) -> String {
    let base = sanitize_slug(preferred_name, "preset");
    let is_taken =
        |cand: &str| find_eq_preset(cand).is_some() || existing.iter().any(|p| p.id == cand);
    if !is_taken(&base) {
        return base;
    }
    let mut suffix = 2usize;
    loop {
        let suffix_str = format!("-{suffix}");
        let max_prefix = MAX_GROUP_ID_LEN.saturating_sub(suffix_str.len());
        let prefix = base[..base.len().min(max_prefix)].trim_end_matches('-');
        let candidate = if prefix.is_empty() {
            format!("p{suffix_str}")
        } else {
            format!("{prefix}{suffix_str}")
        };
        if !is_taken(&candidate) {
            return candidate;
        }
        suffix += 1;
    }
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
        let cleaned = clean_display_label(&self.name);
        let chosen = if cleaned.is_empty() {
            format!("Group {}", self.id)
        } else {
            cleaned
        };
        let capped: String = chosen.chars().take(MAX_GROUP_NAME_CHARS).collect();
        capped.trim().clone_into(&mut self.name);
        let mut seen = HashSet::new();
        self.member_uids
            .retain(|u| !u.trim().is_empty() && seen.insert(u.clone()));
        self.member_uids.truncate(MAX_GROUP_MEMBERS);
    }
}

const MAX_GROUP_ID_LEN: usize = 36;
const MAX_GROUP_NAME_CHARS: usize = 64;
const MAX_GROUP_MEMBERS: usize = 32;
/// Maximum number of user-defined Multi-Device Output Groups persisted in `config.toml`.
pub const MAX_OUTPUT_GROUPS: usize = 32;
/// Maximum number of user-saved custom EQ presets persisted in `config.toml`.
pub const MAX_CUSTOM_EQ_PRESETS: usize = 256;
/// Maximum number of hidden device UIDs persisted in `config.toml`.
pub const MAX_HIDDEN_DEVICE_UIDS: usize = 256;
const MAX_KNOWN_DEVICE_NAMES: usize = 256;
/// Larger files are treated as corrupt instead of being read into memory.
const MAX_CONFIG_BYTES: u64 = 4 * 1024 * 1024;
/// Schema version written by this build; files with a newer version are backed up before overwrite.
const CURRENT_CONFIG_VERSION: u32 = 1;

/// Sanitizes an arbitrary string into a safe ASCII slug fragment (`<= 36` chars),
/// falling back to `fallback` if empty.
#[must_use]
fn sanitize_slug(raw: &str, fallback: &str) -> String {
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
        fallback.to_owned()
    } else {
        trimmed.to_owned()
    }
}

/// Sanitizes an arbitrary string into a safe Core Audio UID slug fragment (`<= 36` ASCII chars).
#[must_use]
pub fn sanitize_group_id(raw: &str) -> String {
    sanitize_slug(raw, "group")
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

fn default_denoise_strength() -> f32 {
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
            balance: 0.0,
            mono_downmix: false,
            output_uid: None,
            ignored: false,
            eq_enabled: false,
            eq_preset: None,
            eq_bands_db: [0.0; EQ_BAND_COUNT],
            denoise_enabled: false,
            denoise_strength: 1.0,
            au_effects: Vec::new(),
        }
    }
}

impl AppRule {
    pub fn sanitize(&mut self) {
        if !self.volume.is_finite() {
            self.volume = 1.0;
        }
        self.volume = self.volume.clamp(MIN_GAIN, MAX_BOOST_GAIN);
        self.balance = sanitize_balance(self.balance);
        sanitize_eq_bands(&mut self.eq_bands_db);
        self.denoise_strength = sanitize_denoise_strength(self.denoise_strength);
        self.au_effects.retain(|slot| slot.id.is_valid_effect());
        for slot in &mut self.au_effects {
            slot.sanitize();
        }
        self.au_effects.truncate(MAX_AU_SLOTS);
        // Ensure every persisted AU slot has a unique TOML-safe `instance_id` in `1..=i64::MAX`,
        // advancing the process-wide monotonic counter so deleted slot IDs are never reused.
        let mut used_ids: HashSet<u64> = HashSet::new();
        for slot in &mut self.au_effects {
            if slot.instance_id == 0
                || slot.instance_id > MAX_TOML_SAFE_AU_ID
                || !used_ids.insert(slot.instance_id)
            {
                let fresh = allocate_monotonic_au_id(&used_ids);
                slot.instance_id = fresh;
                used_ids.insert(fresh);
            } else {
                advance_au_id_floor(slot.instance_id);
            }
        }
    }

    /// Allocates the next monotonically increasing, TOML-safe `instance_id` for a new AU slot,
    /// guaranteeing that deleting and re-adding a slot never reuses a prior instance identity.
    #[must_use]
    pub fn next_au_instance_id(&self) -> u64 {
        let used: HashSet<u64> = self.au_effects.iter().map(|s| s.instance_id).collect();
        allocate_monotonic_au_id(&used)
    }

    #[must_use]
    pub fn has_active_eq(&self) -> bool {
        self.eq_enabled && eq_bands_are_active(&self.eq_bands_db)
    }

    #[must_use]
    pub fn has_active_au_effects(&self) -> bool {
        self.au_effects
            .iter()
            .any(|slot| slot.enabled && !slot.quarantined)
    }

    #[must_use]
    pub fn has_active_denoise(&self) -> bool {
        self.denoise_enabled && denoise_strength_is_active(self.denoise_strength)
    }

    /// True when any saved setting differs from default (used for UI Reset button visibility,
    /// including disabled AU slots or Voice Denoise toggled on at 0% strength).
    #[must_use]
    pub fn has_any_customization(&self) -> bool {
        self.is_modified()
            || self.denoise_enabled
            || (self.denoise_strength - 1.0).abs() > 0.005
            || self.eq_enabled
            || !self.au_effects.is_empty()
    }

    #[must_use]
    pub fn is_modified(&self) -> bool {
        self.muted
            || (self.volume - 1.0).abs() > 0.005
            || self.balance.abs() > 0.01
            || self.mono_downmix
            || self.output_uid.is_some()
            || self.has_active_eq()
            || self.has_active_denoise()
            || self.has_active_au_effects()
    }
}

/// Which global shortcut slot is being configured.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum HotkeySlot {
    Popover,
    Mute,
    MicMute,
    VolumeUp,
    VolumeDown,
}

/// Persistent macOS global keyboard shortcut binding (Carbon ANSI virtual keycode + modifiers).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct HotkeyBinding {
    /// macOS HIToolbox ANSI virtual keycode (`Events.h`, e.g. `0x01` = S, `0x2E` = M).
    pub key_code: u32,
    #[serde(default)]
    pub command: bool,
    #[serde(default)]
    pub option: bool,
    #[serde(default)]
    pub control: bool,
    #[serde(default)]
    pub shift: bool,
}

impl HotkeyBinding {
    /// Default global shortcut to toggle the MeowSound popover: `⌃⌥⌘S`.
    #[must_use]
    pub const fn default_popover() -> Self {
        Self {
            key_code: 0x01, // kVK_ANSI_S
            command: true,
            option: true,
            control: true,
            shift: false,
        }
    }

    /// Default global shortcut to toggle default output mute: `⌃⌥⌘M`.
    #[must_use]
    pub const fn default_mute() -> Self {
        Self {
            key_code: 0x2E, // kVK_ANSI_M
            command: true,
            option: true,
            control: true,
            shift: false,
        }
    }

    /// Default global shortcut to toggle default microphone mute: `⌃⌥⌘I`.
    #[must_use]
    pub const fn default_mic_mute() -> Self {
        Self {
            key_code: 0x22, // kVK_ANSI_I
            command: true,
            option: true,
            control: true,
            shift: false,
        }
    }

    /// Default global shortcut to step default output volume up (`+1/16`): `⌃⌥⌘↑`.
    #[must_use]
    pub const fn default_volume_up() -> Self {
        Self {
            key_code: 0x7E, // kVK_UpArrow
            command: true,
            option: true,
            control: true,
            shift: false,
        }
    }

    /// Default global shortcut to step default output volume down (`-1/16`): `⌃⌥⌘↓`.
    #[must_use]
    pub const fn default_volume_down() -> Self {
        Self {
            key_code: 0x7D, // kVK_DownArrow
            command: true,
            option: true,
            control: true,
            shift: false,
        }
    }

    /// Returns the Carbon `RegisterEventHotKey` modifier bitmask (`cmdKey | shiftKey | optionKey | controlKey`).
    #[must_use]
    pub const fn carbon_modifiers(self) -> u32 {
        let mut mods = 0u32;
        if self.command {
            mods |= 1 << 8; // cmdKey
        }
        if self.shift {
            mods |= 1 << 9; // shiftKey
        }
        if self.option {
            mods |= 1 << 11; // optionKey
        }
        if self.control {
            mods |= 1 << 12; // controlKey
        }
        mods
    }

    /// Returns true if the keycode is recognized and paired with safe global shortcut modifiers
    /// (`⌘`, `⌥`, or `⌃`; or `⇧` with a function key `F1`–`F12`) so typing is never hijacked.
    #[must_use]
    pub const fn is_valid(self) -> bool {
        if hotkey_label_for_code(self.key_code).is_none() {
            return false;
        }
        self.command
            || self.option
            || self.control
            || (is_function_key_code(self.key_code) && self.shift)
    }

    /// Formats the shortcut in standard macOS menu-bar symbol order (`⌃⌥⇧⌘S`).
    #[must_use]
    pub fn format_display(self) -> String {
        let mut out = String::with_capacity(8);
        if self.control {
            out.push('⌃');
        }
        if self.option {
            out.push('⌥');
        }
        if self.shift {
            out.push('⇧');
        }
        if self.command {
            out.push('⌘');
        }
        out.push_str(hotkey_label_for_code(self.key_code).unwrap_or("?"));
        out
    }
}

/// Returns true if `key_code` is a macOS `F1`–`F12` virtual keycode.
#[must_use]
pub const fn is_function_key_code(key_code: u32) -> bool {
    matches!(
        key_code,
        0x7A | 0x78 | 0x63 | 0x76 | 0x60 | 0x61 | 0x62 | 0x64 | 0x65 | 0x6D | 0x67 | 0x6F
    )
}

/// Maps a GPUI key name (e.g. `"s"`, `"m"`, `"1"`, `"f5"`, `"space"`, `"up"`) to its
/// macOS HIToolbox ANSI virtual keycode (`Carbon/HIToolbox/Events.h`).
#[must_use]
pub fn hotkey_code_from_key_name(key: &str) -> Option<u32> {
    match key.to_ascii_lowercase().as_str() {
        "a" => Some(0x00),
        "s" => Some(0x01),
        "d" => Some(0x02),
        "f" => Some(0x03),
        "h" => Some(0x04),
        "g" => Some(0x05),
        "z" => Some(0x06),
        "x" => Some(0x07),
        "c" => Some(0x08),
        "v" => Some(0x09),
        "b" => Some(0x0B),
        "q" => Some(0x0C),
        "w" => Some(0x0D),
        "e" => Some(0x0E),
        "r" => Some(0x0F),
        "y" => Some(0x10),
        "t" => Some(0x11),
        "1" | "!" => Some(0x12),
        "2" | "@" => Some(0x13),
        "3" | "#" => Some(0x14),
        "4" | "$" => Some(0x15),
        "6" | "^" => Some(0x16),
        "5" | "%" => Some(0x17),
        "=" | "+" => Some(0x18),
        "9" | "(" => Some(0x19),
        "7" | "&" => Some(0x1A),
        "-" | "_" => Some(0x1B),
        "8" | "*" => Some(0x1C),
        "0" | ")" => Some(0x1D),
        "]" | "}" => Some(0x1E),
        "o" => Some(0x1F),
        "u" => Some(0x20),
        "[" | "{" => Some(0x21),
        "i" => Some(0x22),
        "p" => Some(0x23),
        "l" => Some(0x25),
        "j" => Some(0x26),
        "'" | "\"" => Some(0x27),
        "k" => Some(0x28),
        ";" | ":" => Some(0x29),
        "\\" | "|" => Some(0x2A),
        "," | "<" => Some(0x2B),
        "/" | "?" => Some(0x2C),
        "n" => Some(0x2D),
        "m" => Some(0x2E),
        "." | ">" => Some(0x2F),
        "space" | " " => Some(0x31),
        "`" | "~" => Some(0x32),
        "f1" => Some(0x7A),
        "f2" => Some(0x78),
        "f3" => Some(0x63),
        "f4" => Some(0x76),
        "f5" => Some(0x60),
        "f6" => Some(0x61),
        "f7" => Some(0x62),
        "f8" => Some(0x64),
        "f9" => Some(0x65),
        "f10" => Some(0x6D),
        "f11" => Some(0x67),
        "f12" => Some(0x6F),
        "left" => Some(0x7B),
        "right" => Some(0x7C),
        "down" => Some(0x7D),
        "up" => Some(0x7E),
        _ => None,
    }
}

/// Returns the human-readable macOS key cap label for a supported virtual keycode.
#[must_use]
pub const fn hotkey_label_for_code(key_code: u32) -> Option<&'static str> {
    match key_code {
        0x00 => Some("A"),
        0x01 => Some("S"),
        0x02 => Some("D"),
        0x03 => Some("F"),
        0x04 => Some("H"),
        0x05 => Some("G"),
        0x06 => Some("Z"),
        0x07 => Some("X"),
        0x08 => Some("C"),
        0x09 => Some("V"),
        0x0B => Some("B"),
        0x0C => Some("Q"),
        0x0D => Some("W"),
        0x0E => Some("E"),
        0x0F => Some("R"),
        0x10 => Some("Y"),
        0x11 => Some("T"),
        0x12 => Some("1"),
        0x13 => Some("2"),
        0x14 => Some("3"),
        0x15 => Some("4"),
        0x16 => Some("6"),
        0x17 => Some("5"),
        0x18 => Some("="),
        0x19 => Some("9"),
        0x1A => Some("7"),
        0x1B => Some("-"),
        0x1C => Some("8"),
        0x1D => Some("0"),
        0x1E => Some("]"),
        0x1F => Some("O"),
        0x20 => Some("U"),
        0x21 => Some("["),
        0x22 => Some("I"),
        0x23 => Some("P"),
        0x25 => Some("L"),
        0x26 => Some("J"),
        0x27 => Some("'"),
        0x28 => Some("K"),
        0x29 => Some(";"),
        0x2A => Some("\\"),
        0x2B => Some(","),
        0x2C => Some("/"),
        0x2D => Some("N"),
        0x2E => Some("M"),
        0x2F => Some("."),
        0x31 => Some("Space"),
        0x32 => Some("`"),
        0x7A => Some("F1"),
        0x78 => Some("F2"),
        0x63 => Some("F3"),
        0x76 => Some("F4"),
        0x60 => Some("F5"),
        0x61 => Some("F6"),
        0x62 => Some("F7"),
        0x64 => Some("F8"),
        0x65 => Some("F9"),
        0x6D => Some("F10"),
        0x67 => Some("F11"),
        0x6F => Some("F12"),
        0x7B => Some("←"),
        0x7C => Some("→"),
        0x7D => Some("↓"),
        0x7E => Some("↑"),
        _ => None,
    }
}

/// Per-output-device 10-band EQ profile (headphone/speaker EQ) persisted by stable `DeviceUID`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DeviceEqConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub preset: Option<String>,
    #[serde(default = "default_eq_bands")]
    pub bands_db: [f32; EQ_BAND_COUNT],
}

impl Default for DeviceEqConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            preset: None,
            bands_db: [0.0; EQ_BAND_COUNT],
        }
    }
}

impl DeviceEqConfig {
    pub fn sanitize(&mut self) {
        sanitize_eq_bands(&mut self.bands_db);
    }

    #[must_use]
    pub fn has_active_eq(&self) -> bool {
        self.enabled && eq_bands_are_active(&self.bands_db)
    }
}

/// Opt-in ordered priority lists for automatic Output and Input device switching on plug/unplug.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DevicePriorityConfig {
    #[serde(default)]
    pub output_auto_switch: bool,
    #[serde(default)]
    pub output_priority_uids: Vec<String>,
    #[serde(default)]
    pub input_auto_switch: bool,
    #[serde(default)]
    pub input_priority_uids: Vec<String>,
}

impl DevicePriorityConfig {
    pub fn sanitize(&mut self) {
        let mut seen_out = HashSet::new();
        self.output_priority_uids
            .retain(|u| !u.trim().is_empty() && seen_out.insert(u.clone()));
        let mut seen_in = HashSet::new();
        self.input_priority_uids
            .retain(|u| !u.trim().is_empty() && seen_in.insert(u.clone()));
    }
}

/// Per-device software volume and mute for output devices lacking native hardware volume
/// (e.g., HDMI/DisplayPort monitors, fixed-level USB DACs, and MeowSound Output Groups).
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct DeviceSoftwareVolume {
    #[serde(default = "default_volume")]
    pub volume: f32,
    #[serde(default)]
    pub muted: bool,
}

impl Default for DeviceSoftwareVolume {
    fn default() -> Self {
        Self {
            volume: 1.0,
            muted: false,
        }
    }
}

impl DeviceSoftwareVolume {
    pub fn sanitize(&mut self) {
        if !self.volume.is_finite() {
            self.volume = 1.0;
        }
        self.volume = self.volume.clamp(0.0, 1.0);
    }

    /// True when software volume attenuation or mute is actively modifying audio.
    #[must_use]
    pub fn is_active(&self) -> bool {
        self.muted || (self.volume - 1.0).abs() > 0.005
    }
}

/// Result of [`MeowSoundConfig::load_owned`].
#[derive(Debug, Clone, PartialEq)]
#[must_use]
pub struct OwnedConfigLoad {
    pub config: MeowSoundConfig,
    /// False when the on-disk file needed a backup that could not be published.
    pub preserved: bool,
}

/// Visual style of the popover UI.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum UiTheme {
    #[default]
    MacOsNative,
    SoftMinimal,
}

impl<'de> Deserialize<'de> for UiTheme {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let raw = String::deserialize(deserializer)?;
        Ok(match raw.as_str() {
            "soft-minimal" => Self::SoftMinimal,
            _ => Self::MacOsNative,
        })
    }
}

/// Top-level persisted MeowSound configuration.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MeowSoundConfig {
    /// Schema version of the file this config was written as (`0` = written before versioning).
    #[serde(default)]
    pub config_version: u32,
    #[serde(default = "default_true")]
    pub keep_volume_during_calls: bool,
    /// When false (default), users can directly adjust output volume/EQ/route on voice/video
    /// call apps (WhatsApp, Teams, Zoom, FaceTime) while untouched call apps at 100% still stay
    /// on direct hardware audio via lazy tapping.
    #[serde(default)]
    pub auto_bypass_calls: bool,
    /// Opt-in: when a Bluetooth headset connects, keep the mic used before instead of the headset's
    /// own, so calls do not drop the headset's output to low-rate mono.
    #[serde(default)]
    pub avoid_bluetooth_mic: bool,
    #[serde(default = "default_true")]
    pub global_hotkeys_enabled: bool,
    /// Opt-in hardware media key interception (`F10`/`F11`/`F12`) for HDMI / USB DAC devices
    /// lacking native macOS hardware volume (requires Accessibility permission when enabled).
    #[serde(default)]
    pub super_volume_keys_enabled: bool,
    /// Global shortcut to toggle the MeowSound popover (default: `⌃⌥⌘S`).
    #[serde(default = "HotkeyBinding::default_popover")]
    pub popover_hotkey: HotkeyBinding,
    /// Global shortcut to toggle default output mute (default: `⌃⌥⌘M`).
    #[serde(default = "HotkeyBinding::default_mute")]
    pub mute_hotkey: HotkeyBinding,
    /// Global shortcut to toggle default microphone mute (default: `⌃⌥⌘I`).
    #[serde(default = "HotkeyBinding::default_mic_mute")]
    pub mic_mute_hotkey: HotkeyBinding,
    /// Global shortcut to raise default output volume (default: `⌃⌥⌘↑`).
    #[serde(default = "HotkeyBinding::default_volume_up")]
    pub volume_up_hotkey: HotkeyBinding,
    /// Global shortcut to lower default output volume (default: `⌃⌥⌘↓`).
    #[serde(default = "HotkeyBinding::default_volume_down")]
    pub volume_down_hotkey: HotkeyBinding,
    #[serde(default)]
    pub apps: BTreeMap<String, AppRule>,
    /// Per-output-device 10-band EQ profiles keyed by stable `DeviceUID`.
    #[serde(default)]
    pub device_eq: BTreeMap<String, DeviceEqConfig>,
    /// Per-output-device software volume/mute for fixed-volume outputs (HDMI, USB DAC, Groups).
    #[serde(default)]
    pub device_software_volume: BTreeMap<String, DeviceSoftwareVolume>,
    /// Opt-in priority lists for automatic output/input device switching on connect/disconnect.
    #[serde(default)]
    pub device_priority: DevicePriorityConfig,
    /// Cached friendly names for previously seen devices so offline prioritized devices stay readable.
    #[serde(default)]
    pub known_device_names: BTreeMap<String, String>,
    #[serde(default)]
    pub output_groups: Vec<OutputGroupConfig>,
    /// User-saved custom 10-band EQ presets shared across all apps.
    #[serde(default)]
    pub custom_eq_presets: Vec<CustomEqPreset>,
    /// Device UIDs hidden from quick-switcher pickers (never hides an actively selected device).
    #[serde(default)]
    pub hidden_device_uids: Vec<String>,
    /// User-pinned ("starred") apps that stay visible in the Applications list even when silent
    /// or closed, in user-pinned order.
    #[serde(default)]
    pub pinned_apps: Vec<PinnedAppConfig>,
    /// When false (default), the Applications list only shows actively outputting/voice apps
    /// and pinned apps. When true, also lists idle Core Audio clients.
    #[serde(default)]
    pub show_inactive_apps: bool,
    /// Visual style of the popover UI (default: macOS native).
    #[serde(default)]
    pub ui_theme: UiTheme,
    /// Remembers if a MeowSound Output Group was the user's chosen default macOS output
    /// so it seamlessly re-selects after quit/relaunch or Login Item startup.
    #[serde(default)]
    pub preferred_default_output_group_id: Option<String>,
}

impl Default for MeowSoundConfig {
    fn default() -> Self {
        Self {
            config_version: CURRENT_CONFIG_VERSION,
            keep_volume_during_calls: true,
            auto_bypass_calls: false,
            avoid_bluetooth_mic: false,
            global_hotkeys_enabled: true,
            super_volume_keys_enabled: false,
            popover_hotkey: HotkeyBinding::default_popover(),
            mute_hotkey: HotkeyBinding::default_mute(),
            mic_mute_hotkey: HotkeyBinding::default_mic_mute(),
            volume_up_hotkey: HotkeyBinding::default_volume_up(),
            volume_down_hotkey: HotkeyBinding::default_volume_down(),
            apps: BTreeMap::new(),
            device_eq: BTreeMap::new(),
            device_software_volume: BTreeMap::new(),
            device_priority: DevicePriorityConfig::default(),
            known_device_names: BTreeMap::new(),
            output_groups: Vec::new(),
            custom_eq_presets: Vec::new(),
            hidden_device_uids: Vec::new(),
            pinned_apps: Vec::new(),
            show_inactive_apps: false,
            ui_theme: UiTheme::default(),
            preferred_default_output_group_id: None,
        }
    }
}

impl MeowSoundConfig {
    #[must_use]
    pub fn default_path() -> PathBuf {
        if let Some(dirs) = ProjectDirs::from("dev", "meowsound", "app") {
            dirs.config_dir().join("config.toml")
        } else {
            PathBuf::from("meowsound-config.toml")
        }
    }

    /// Loads the config without touching the filesystem beyond reading it, falling back to
    /// defaults when the file is missing or unusable. Safe for read-only callers such as the CLI.
    #[must_use]
    pub fn load_from(path: &Path) -> Self {
        Self::load(path, false).0
    }

    /// Engine-only load performed while holding config ownership: before falling back to defaults
    /// it copies unusable bytes to a unique `.corrupt-<ts>` file, and keeps a content-addressed
    /// backup of configs written by a newer version. The live file is never moved.
    ///
    /// [`OwnedConfigLoad::preserved`] is false when a needed backup could not be published; the
    /// caller must then never overwrite the live file.
    pub fn load_owned(path: &Path) -> OwnedConfigLoad {
        let (config, preserved) = Self::load(path, true);
        OwnedConfigLoad { config, preserved }
    }

    fn load(path: &Path, owned: bool) -> (Self, bool) {
        let (effective_path, bytes) = match read_effective_config(path) {
            RawConfig::Missing => return (Self::default(), true),
            RawConfig::Unusable {
                path: effective_path,
                bytes,
                reason,
            } => {
                if owned {
                    let preserved =
                        backup_unusable_config(&effective_path, bytes.as_deref(), &reason);
                    return (Self::default(), preserved);
                }
                warn!(path = %effective_path.display(), error = %reason, "Config unreadable; using defaults");
                return (Self::default(), true);
            }
            RawConfig::Text { path, raw } => (path, raw),
        };
        match toml::from_str::<Self>(&bytes) {
            Ok(cfg) => {
                let preserved = !owned
                    || cfg.config_version <= CURRENT_CONFIG_VERSION
                    || backup_newer_config(&effective_path, cfg.config_version, bytes.as_bytes());
                (Self::finish_load(cfg), preserved)
            }
            Err(err) => {
                if owned {
                    let preserved = backup_unusable_config(
                        &effective_path,
                        Some(bytes.as_bytes()),
                        &err.to_string(),
                    );
                    return (Self::default(), preserved);
                }
                warn!(path = %effective_path.display(), error = %err, "Config unparsable; using defaults");
                (Self::default(), true)
            }
        }
    }

    fn finish_load(mut cfg: Self) -> Self {
        cfg.config_version = CURRENT_CONFIG_VERSION;
        for rule in cfg.apps.values_mut() {
            if let Some(uid) = rule.output_uid.as_mut() {
                migrate_legacy_group_uid(uid);
            }
            rule.sanitize();
        }
        migrate_legacy_group_keys(&mut cfg.device_eq);
        migrate_legacy_group_keys(&mut cfg.device_software_volume);
        migrate_legacy_group_keys(&mut cfg.known_device_names);
        for uid in cfg
            .device_priority
            .output_priority_uids
            .iter_mut()
            .chain(cfg.device_priority.input_priority_uids.iter_mut())
            .chain(cfg.hidden_device_uids.iter_mut())
        {
            migrate_legacy_group_uid(uid);
        }
        let mut seen_group_ids = HashSet::new();
        for group in &mut cfg.output_groups {
            group.sanitize();
        }
        cfg.output_groups
            .retain(|g| seen_group_ids.insert(g.id.clone()));
        cfg.output_groups.truncate(MAX_OUTPUT_GROUPS);
        let mut raw_presets = std::mem::take(&mut cfg.custom_eq_presets);
        raw_presets.truncate(MAX_CUSTOM_EQ_PRESETS);
        let mut entries: Vec<(String, bool, CustomEqPreset)> =
            Vec::with_capacity(raw_presets.len());
        let mut reserved_ids: HashSet<String> = HashSet::new();
        // Pass 1: sanitize and reserve already-valid, unique custom IDs so existing
        // non-colliding IDs (e.g. `podcast-2`) are never needlessly renamed.
        for mut preset in raw_presets {
            let original_id = preset.id.clone();
            let name_was_blank = preset.name.trim().is_empty();
            preset.sanitize();
            let valid_as_is =
                find_eq_preset(&preset.id).is_none() && reserved_ids.insert(preset.id.clone());
            if name_was_blank {
                preset.name.clear();
            }
            entries.push((original_id, !valid_as_is, preset));
        }
        // Pass 2: allocate unique replacement IDs for any colliding/duplicate entries.
        let mut all_used: Vec<CustomEqPreset> = entries
            .iter()
            .filter(|(_, needs_realloc, _)| !*needs_realloc)
            .map(|(_, _, p)| p.clone())
            .collect();
        let mut loaded_origins: Vec<(String, String, [f32; EQ_BAND_COUNT])> =
            Vec::with_capacity(entries.len());
        for (original_id, needs_realloc, mut preset) in entries {
            if needs_realloc {
                let new_id = allocate_unique_preset_id(&all_used, &preset.id);
                warn!(
                    old_id = %original_id,
                    new_id = %new_id,
                    "Re-allocated colliding custom EQ preset ID on load"
                );
                preset.id = new_id;
                all_used.push(preset.clone());
            }
            // Ensure fallback name is capped to MAX_PRESET_NAME_CHARS after final ID.
            preset.sanitize();
            loaded_origins.push((original_id, preset.id.clone(), preset.gains_db));
            cfg.custom_eq_presets.push(preset);
        }
        // Reconcile app `eq_preset` markers against both built-ins and custom presets
        // using stored bands so built-in curves and remapped custom curves never collide.
        for rule in cfg.apps.values_mut() {
            reconcile_preset_marker(&mut rule.eq_preset, &rule.eq_bands_db, &loaded_origins);
        }
        let mut seen_hidden = HashSet::new();
        cfg.hidden_device_uids
            .retain(|u| !u.trim().is_empty() && seen_hidden.insert(u.clone()));
        cfg.hidden_device_uids.truncate(MAX_HIDDEN_DEVICE_UIDS);
        let mut seen_pinned = HashSet::new();
        for pinned in &mut cfg.pinned_apps {
            pinned.sanitize();
        }
        cfg.pinned_apps.retain(|p| {
            !is_unpinnable_app_key(&p.app_key) && seen_pinned.insert(canonical_app_key(&p.app_key))
        });
        cfg.pinned_apps.truncate(MAX_PINNED_APPS);
        for dev_eq in cfg.device_eq.values_mut() {
            dev_eq.sanitize();
            reconcile_preset_marker(&mut dev_eq.preset, &dev_eq.bands_db, &loaded_origins);
        }
        cfg.device_eq.retain(|uid, _| !uid.trim().is_empty());
        for sw in cfg.device_software_volume.values_mut() {
            sw.sanitize();
        }
        cfg.device_software_volume
            .retain(|uid, _| !uid.trim().is_empty());
        cfg.device_priority.sanitize();
        cfg.known_device_names.retain(|uid, name| {
            *name = clean_display_label(name);
            !uid.trim().is_empty() && !name.is_empty()
        });
        cap_known_device_names(&mut cfg.known_device_names, &cfg.device_priority);
        if let Some(ref pref_id) = cfg.preferred_default_output_group_id
            && !cfg.output_groups.iter().any(|g| &g.id == pref_id)
        {
            cfg.preferred_default_output_group_id = None;
        }
        sanitize_hotkeys(
            &mut cfg.popover_hotkey,
            &mut cfg.mute_hotkey,
            &mut cfg.mic_mute_hotkey,
            &mut cfg.volume_up_hotkey,
            &mut cfg.volume_down_hotkey,
        );
        cfg
    }

    /// Atomically writes the config with owner-only (`0600`) permissions.
    pub fn save_to(&self, path: &Path) -> std::io::Result<()> {
        let parent = parent_dir(path);
        fs::create_dir_all(parent)?;
        let mut persisted = self.clone();
        persisted.prepare_for_save();
        let body = toml::to_string_pretty(&persisted)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
        if body.len() as u64 > MAX_CONFIG_BYTES {
            error!(
                path = %path.display(),
                bytes = body.len(),
                limit = MAX_CONFIG_BYTES,
                "Refusing to save config larger than the load limit; keeping the previous file"
            );
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("config exceeds {MAX_CONFIG_BYTES} bytes"),
            ));
        }
        let tmp = unique_tmp_sibling(path, "tmp");
        let written = write_new_file(&tmp, |file| file.write_all(body.as_bytes()))
            .and_then(|()| fs::rename(&tmp, path));
        if let Err(err) = written {
            let _ = fs::remove_file(&tmp);
            return Err(err);
        }
        let _ = fsync_dir(parent);
        Ok(())
    }

    /// Bounds persisted collections and drops app rules that are indistinguishable from defaults.
    fn prepare_for_save(&mut self) {
        self.config_version = CURRENT_CONFIG_VERSION;
        let default_rule = AppRule::default();
        let match_class = |key: &str| (key.starts_with("exec:"), canonical_app_key(key));
        let mut class_sizes: HashMap<(bool, String), usize> = HashMap::new();
        for key in self.apps.keys() {
            *class_sizes.entry(match_class(key)).or_default() += 1;
        }
        self.apps
            .retain(|key, rule| *rule != default_rule || class_sizes[&match_class(key)] > 1);
        self.custom_eq_presets.truncate(MAX_CUSTOM_EQ_PRESETS);
        self.output_groups.truncate(MAX_OUTPUT_GROUPS);
        for group in &mut self.output_groups {
            group.member_uids.truncate(MAX_GROUP_MEMBERS);
        }
        self.hidden_device_uids.truncate(MAX_HIDDEN_DEVICE_UIDS);
        cap_known_device_names(&mut self.known_device_names, &self.device_priority);
    }

    /// Resolves the canonical stored key in `self.apps` matching `app_key` (preferring exact match,
    /// falling back to case-insensitive bundle ID match) so reads, edits, and resets agree.
    #[must_use]
    pub fn resolve_rule_key(&self, app_key: &str) -> Option<String> {
        if self.apps.contains_key(app_key) {
            return Some(app_key.to_owned());
        }
        self.apps
            .keys()
            .find(|k| app_keys_match(k, app_key))
            .cloned()
    }

    #[must_use]
    pub fn rule_for(&self, app_key: &str) -> AppRule {
        self.resolve_rule_key(app_key)
            .and_then(|k| self.apps.get(&k))
            .cloned()
            .unwrap_or_default()
    }

    /// Returns a mutable reference to an existing matching rule (preferring exact key match),
    /// or inserts a fresh default rule under `app_key`.
    pub fn rule_mut_or_insert(&mut self, app_key: &str) -> &mut AppRule {
        let key = self
            .resolve_rule_key(app_key)
            .unwrap_or_else(|| app_key.to_owned());
        self.apps.entry(key).or_default()
    }

    /// Returns a mutable reference to an existing matching rule without inserting one.
    pub fn rule_mut_existing(&mut self, app_key: &str) -> Option<&mut AppRule> {
        let key = self.resolve_rule_key(app_key)?;
        self.apps.get_mut(&key)
    }

    /// Removes the exact key and any case-variant legacy keys matching `app_key`.
    pub fn remove_rules_matching(&mut self, app_key: &str) {
        self.apps.retain(|k, _| !app_keys_match(k, app_key));
    }

    /// Resolves either a built-in EQ preset or a user-saved custom preset by ID.
    /// Returns `(id, is_flat_disable, gains_db)`.
    #[must_use]
    pub fn resolve_eq_preset(
        &self,
        preset_id: &str,
    ) -> Option<(String, bool, [f32; EQ_BAND_COUNT])> {
        if let Some(builtin) = find_eq_preset(preset_id) {
            return Some((
                builtin.id.to_owned(),
                builtin.id == "flat",
                builtin.gains_db,
            ));
        }
        self.custom_eq_presets
            .iter()
            .find(|p| p.id == preset_id)
            .map(|p| (p.id.clone(), !eq_bands_are_active(&p.gains_db), p.gains_db))
    }

    #[must_use]
    pub fn is_device_hidden(&self, uid: &str) -> bool {
        self.hidden_device_uids.iter().any(|h| h == uid)
    }

    #[must_use]
    pub fn is_app_pinned(&self, app_key: &str) -> bool {
        self.pinned_apps
            .iter()
            .any(|p| app_keys_match(&p.app_key, app_key))
    }

    #[must_use]
    pub fn pinned_index(&self, app_key: &str) -> Option<usize> {
        self.pinned_apps
            .iter()
            .position(|p| app_keys_match(&p.app_key, app_key))
    }

    #[must_use]
    pub fn device_eq_for(&self, uid: &str) -> DeviceEqConfig {
        self.device_eq.get(uid).cloned().unwrap_or_default()
    }

    #[must_use]
    pub fn device_software_volume_for(&self, uid: &str) -> DeviceSoftwareVolume {
        self.device_software_volume
            .get(uid)
            .copied()
            .unwrap_or_default()
    }
}

/// Ensures all five global shortcut slots are valid and pairwise distinct.
fn migrate_legacy_group_uid(uid: &mut String) {
    if let Some(suffix) = uid.strip_prefix(LEGACY_GROUP_UID_PREFIX) {
        *uid = group_uid_for_id(suffix);
    }
}

/// Renames legacy group keys; an entry already stored under the current key always wins.
fn migrate_legacy_group_keys<V>(map: &mut BTreeMap<String, V>) {
    let (legacy, mut current): (BTreeMap<String, V>, BTreeMap<String, V>) = std::mem::take(map)
        .into_iter()
        .partition(|(key, _)| key.starts_with(LEGACY_GROUP_UID_PREFIX));
    for (mut key, value) in legacy {
        migrate_legacy_group_uid(&mut key);
        current.entry(key).or_insert(value);
    }
    *map = current;
}

/// Keeps an EQ preset marker only when exactly one built-in or loaded custom preset with that ID
/// still matches the stored bands, so built-in curves and remapped custom curves never collide.
fn reconcile_preset_marker(
    marker: &mut Option<String>,
    bands: &[f32; EQ_BAND_COUNT],
    loaded_origins: &[(String, String, [f32; EQ_BAND_COUNT])],
) {
    let Some(pid) = marker.as_deref() else {
        return;
    };
    let bands_match = |gains: &[f32; EQ_BAND_COUNT]| {
        gains
            .iter()
            .zip(bands.iter())
            .all(|(a, b)| (a - b).abs() <= 0.05)
    };
    let mut candidates: Vec<String> = Vec::new();
    if let Some(builtin) = find_eq_preset(pid)
        && bands_match(&builtin.gains_db)
    {
        candidates.push(builtin.id.to_owned());
    }
    for (orig_id, final_id, gains) in loaded_origins {
        if (orig_id == pid || final_id == pid)
            && bands_match(gains)
            && !candidates.contains(final_id)
        {
            candidates.push(final_id.clone());
        }
    }
    *marker = if candidates.len() == 1 {
        candidates.pop()
    } else {
        None
    };
}

/// Caps cached device names, always keeping names for devices still in a priority list.
fn cap_known_device_names(names: &mut BTreeMap<String, String>, priority: &DevicePriorityConfig) {
    if names.len() <= MAX_KNOWN_DEVICE_NAMES {
        return;
    }
    let tracked: HashSet<&str> = priority
        .output_priority_uids
        .iter()
        .chain(priority.input_priority_uids.iter())
        .map(String::as_str)
        .collect();
    let mut untracked_budget = MAX_KNOWN_DEVICE_NAMES.saturating_sub(
        names
            .keys()
            .filter(|k| tracked.contains(k.as_str()))
            .count(),
    );
    names.retain(|uid, _| {
        if tracked.contains(uid.as_str()) {
            return true;
        }
        if untracked_budget == 0 {
            return false;
        }
        untracked_budget -= 1;
        true
    });
}

enum RawConfig {
    Missing,
    /// `bytes` holds exactly what was read when the failure happened after reading.
    Unusable {
        path: PathBuf,
        bytes: Option<Vec<u8>>,
        reason: String,
    },
    Text {
        path: PathBuf,
        raw: String,
    },
}

/// Resolves the config file to read (falling back to legacy locations for the default path) and
/// reads it without modifying anything on disk.
fn read_effective_config(path: &Path) -> RawConfig {
    let effective_path = if path.exists() {
        path.to_path_buf()
    } else if path == MeowSoundConfig::default_path() {
        let legacy_candidates = [
            ProjectDirs::from("dev", "soundmix", "app").map(|d| d.config_dir().join("config.toml")),
            ProjectDirs::from("dev", "soundmix", "SoundMix")
                .map(|d| d.config_dir().join("config.toml")),
        ];
        match legacy_candidates
            .into_iter()
            .flatten()
            .find(|candidate| candidate.exists())
        {
            Some(found) => found,
            None => return RawConfig::Missing,
        }
    } else {
        return RawConfig::Missing;
    };
    match read_config_capped(&effective_path) {
        Ok(bytes) => match String::from_utf8(bytes) {
            Ok(raw) => RawConfig::Text {
                path: effective_path,
                raw,
            },
            Err(err) => RawConfig::Unusable {
                path: effective_path,
                reason: err.utf8_error().to_string(),
                bytes: Some(err.into_bytes()),
            },
        },
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => RawConfig::Missing,
        Err(err) => RawConfig::Unusable {
            path: effective_path,
            bytes: None,
            reason: err.to_string(),
        },
    }
}

/// Reads the config file, rejecting files larger than [`MAX_CONFIG_BYTES`].
fn read_config_capped(path: &Path) -> std::io::Result<Vec<u8>> {
    let too_large = || {
        std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("config exceeds {MAX_CONFIG_BYTES} bytes"),
        )
    };
    let file = fs::File::open(path)?;
    if file.metadata()?.len() > MAX_CONFIG_BYTES {
        return Err(too_large());
    }
    let mut raw = Vec::new();
    file.take(MAX_CONFIG_BYTES + 1).read_to_end(&mut raw)?;
    if raw.len() as u64 > MAX_CONFIG_BYTES {
        return Err(too_large());
    }
    Ok(raw)
}

fn sibling_with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path
        .file_name()
        .map_or_else(|| "config.toml".into(), std::ffi::OsStr::to_os_string);
    name.push(suffix);
    path.with_file_name(name)
}

fn parent_dir(path: &Path) -> &Path {
    path.parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
}

/// Unique hidden sibling `.<name>.<tag>-<pid>-<n>` for staging a file before publishing it.
fn unique_tmp_sibling(target: &Path, tag: &str) -> PathBuf {
    static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);
    let file_name = target
        .file_name()
        .map_or_else(|| "config.toml".into(), |n| n.to_string_lossy());
    parent_dir(target).join(format!(
        ".{file_name}.{tag}-{}-{}",
        std::process::id(),
        TMP_COUNTER.fetch_add(1, Ordering::Relaxed)
    ))
}

fn fsync_dir(dir: &Path) -> std::io::Result<()> {
    fsync(&fs::File::open(dir)?)
}

/// Creates `path` exclusively with owner-only permissions and fills it via `write_body`, removing the
/// partial file on failure.
fn write_new_file(
    path: &Path,
    write_body: impl FnOnce(&mut fs::File) -> std::io::Result<()>,
) -> std::io::Result<()> {
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)?;
    let filled = write_body(&mut file).and_then(|()| fsync(&file));
    if filled.is_err() {
        let _ = fs::remove_file(path);
    }
    filled
}

enum BackupSource<'a> {
    Bytes(&'a [u8]),
    CopyOf(&'a Path),
}

/// Publishes a complete, synced backup at `target` in one step: stages it in a unique temporary
/// sibling, hard-links that into place (never replacing an existing file, which fails with
/// `AlreadyExists`), and syncs the directory. A crash can leave only a stray temporary file.
fn publish_backup(target: &Path, source: &BackupSource<'_>) -> std::io::Result<()> {
    let tmp = unique_tmp_sibling(target, "backup-tmp");
    write_new_file(&tmp, |file| match source {
        BackupSource::Bytes(bytes) => file.write_all(bytes),
        BackupSource::CopyOf(path) => std::io::copy(&mut fs::File::open(path)?, file).map(|_| ()),
    })?;
    let linked = fs::hard_link(&tmp, target);
    let _ = fs::remove_file(&tmp);
    linked?;
    fsync_dir(parent_dir(target))
}

/// Publishes `source` at the first unused sibling name `suffix(0)`, `suffix(1)`, ... (1000 tries).
/// With `reuse_if_matches`, an existing candidate holding exactly those bytes counts as the backup
/// and yields `Ok(None)`.
fn publish_unique_backup(
    path: &Path,
    source: &BackupSource<'_>,
    reuse_if_matches: Option<&[u8]>,
    suffix: impl Fn(u32) -> String,
) -> std::io::Result<Option<PathBuf>> {
    for n in 0..1000u32 {
        let backup = sibling_with_suffix(path, &suffix(n));
        if reuse_if_matches.is_some_and(|bytes| file_has_content(&backup, bytes)) {
            return Ok(None);
        }
        match publish_backup(&backup, source) {
            Ok(()) => return Ok(Some(backup)),
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(err) => return Err(err),
        }
    }
    Err(std::io::Error::new(
        std::io::ErrorKind::AlreadyExists,
        "no unused backup name",
    ))
}

/// True when `path` holds exactly `bytes`.
fn file_has_content(path: &Path, bytes: &[u8]) -> bool {
    let Ok(file) = fs::File::open(path) else {
        return false;
    };
    let mut existing = Vec::with_capacity(bytes.len());
    file.take(bytes.len() as u64 + 1)
        .read_to_end(&mut existing)
        .is_ok_and(|_| existing == bytes)
}

/// Copies an unreadable or unparsable config to a unique `<name>.corrupt-<unix-ts>` file so the
/// next save of defaults can never destroy the user's original rules. Writes exactly `bytes` when
/// the failure happened after reading; otherwise copies the file. The live file is never moved.
/// Returns false when no complete backup could be published.
fn backup_unusable_config(path: &Path, bytes: Option<&[u8]>, reason: &str) -> bool {
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let source = bytes.map_or(BackupSource::CopyOf(path), BackupSource::Bytes);
    let published = publish_unique_backup(path, &source, None, |n| {
        if n == 0 {
            format!(".corrupt-{ts}")
        } else {
            format!(".corrupt-{ts}-{n}")
        }
    });
    match published {
        Ok(None) => true,
        Ok(Some(backup)) => {
            error!(
                path = %path.display(),
                backup = %backup.display(),
                error = %reason,
                "Config unreadable; copied it aside and using defaults"
            );
            true
        }
        Err(err) => {
            error!(
                path = %path.display(),
                error = %reason,
                backup_error = %err,
                "Config unreadable and could not be backed up; using defaults without saving"
            );
            false
        }
    }
}

/// Stable 64-bit FNV-1a digest naming content-addressed backups.
fn fnv1a64(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf2_9ce4_8422_2325, |hash, &b| {
        (hash ^ u64::from(b)).wrapping_mul(0x0000_0100_0000_01b3)
    })
}

/// Keeps a copy of each distinct config written by a newer build before this build rewrites it.
/// An existing backup counts only when its content matches exactly; otherwise (e.g. a partial
/// file from an older build) the copy goes to a fresh name. Returns false when no verified backup
/// exists.
fn backup_newer_config(path: &Path, version: u32, bytes: &[u8]) -> bool {
    let stem = format!(".v{version}-{:016x}", fnv1a64(bytes));
    let published = publish_unique_backup(path, &BackupSource::Bytes(bytes), Some(bytes), |n| {
        if n == 0 {
            format!("{stem}.bak")
        } else {
            format!("{stem}-{n}.bak")
        }
    });
    match published {
        Ok(None) => true,
        Ok(Some(backup)) => {
            warn!(
                version,
                backup = %backup.display(),
                "Config was written by a newer MeowSound; kept a backup before rewriting"
            );
            true
        }
        Err(err) => {
            error!(
                version,
                error = %err,
                "Config was written by a newer MeowSound and could not be backed up; not saving changes"
            );
            false
        }
    }
}

fn sanitize_hotkeys(
    popover: &mut HotkeyBinding,
    mute: &mut HotkeyBinding,
    mic_mute: &mut HotkeyBinding,
    vol_up: &mut HotkeyBinding,
    vol_down: &mut HotkeyBinding,
) {
    let defaults = [
        HotkeyBinding::default_popover(),
        HotkeyBinding::default_mute(),
        HotkeyBinding::default_mic_mute(),
        HotkeyBinding::default_volume_up(),
        HotkeyBinding::default_volume_down(),
    ];
    let pick_unused = |used: &[HotkeyBinding], preferred: HotkeyBinding| {
        if !used.contains(&preferred) {
            return preferred;
        }
        defaults
            .into_iter()
            .find(|cand| !used.contains(cand))
            .unwrap_or(preferred)
    };
    let mut slots = [popover, mute, mic_mute, vol_up, vol_down];
    let mut used: Vec<HotkeyBinding> = Vec::with_capacity(5);
    for (idx, slot) in slots.iter_mut().enumerate() {
        if !slot.is_valid() || used.contains(*slot) {
            **slot = pick_unused(&used, defaults[idx]);
        }
        used.push(**slot);
    }
}

/// Pure decision function for opt-in Output/Input Device Priority Auto-Switching.
///
/// Evaluates hardware connect/disconnect transitions against the pre-transition default
/// (`prev_default`) while using `current_default` to avoid redundant writes, so manual user
/// overrides are never fought on idle ticks or unrelated unplugs:
/// - **Force apply (`force_apply == true`):** switches to the highest-priority live device.
/// - **Disconnect:** triggers only when `prev_default` or `current_default` disappeared from
///   `curr_live` (or no default exists), falling back to the highest-priority remaining live device.
/// - **Connect:** when a prioritized device connects, switches to the highest-priority newly
///   connected device that outranks the reference default; if macOS unilaterally jumped from a
///   still-live `prev_default` onto a newly connected lower-priority device, restores `prev_default`.
#[must_use]
pub fn pick_auto_switch_target<S: std::hash::BuildHasher>(
    priority_uids: &[String],
    prev_live: &HashSet<String, S>,
    curr_live: &HashSet<String, S>,
    prev_default: Option<&str>,
    current_default: Option<&str>,
    force_apply: bool,
) -> Option<String> {
    if priority_uids.is_empty() {
        return None;
    }
    let best_uid = priority_uids
        .iter()
        .find(|u| curr_live.contains(u.as_str()))?;
    if force_apply {
        return (current_default != Some(best_uid.as_str())).then(|| best_uid.clone());
    }

    let active_default_disconnected = current_default.is_none_or(|cur| !curr_live.contains(cur))
        || prev_default.is_some_and(|prev| !curr_live.contains(prev));
    if active_default_disconnected {
        return (current_default != Some(best_uid.as_str())).then(|| best_uid.clone());
    }

    let macos_hopped_to_new = prev_default.is_some_and(|prev| {
        curr_live.contains(prev)
            && current_default.is_some_and(|cur| {
                cur != prev && curr_live.contains(cur) && !prev_live.contains(cur)
            })
    });
    let ref_default = if macos_hopped_to_new {
        prev_default
    } else {
        current_default
    };
    let ref_rank = ref_default
        .and_then(|cur| priority_uids.iter().position(|u| u == cur))
        .unwrap_or(usize::MAX);

    if let Some((new_rank, new_uid)) = priority_uids
        .iter()
        .enumerate()
        .find(|(_, uid)| curr_live.contains(uid.as_str()) && !prev_live.contains(uid.as_str()))
        && new_rank < ref_rank
    {
        return (current_default != Some(new_uid.as_str())).then(|| new_uid.clone());
    }

    if macos_hopped_to_new && let Some(prev) = prev_default {
        return Some(prev.to_owned());
    }

    None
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
    /// True when the app's resolved destination output device has an active non-flat Device EQ.
    pub target_device_has_active_eq: bool,
    /// True when the app's resolved destination output device lacks hardware volume and has
    /// active software volume attenuation or mute.
    pub target_device_has_active_sw_volume: bool,
}

/// Pure composition of per-app slider volume/mute with optional device-level software volume/mute
/// (for HDMI monitors, fixed-output USB DACs, and MeowSound Output Groups), converting slider
/// positions (`0.0..=2.0` / `0.0..=1.0`) through the perceptual loudness taper (`slider_to_linear_gain`)
/// into linear PCM amplitude gain.
#[must_use]
pub fn compose_effective_gain_and_mute(
    app_volume: f32,
    app_muted: bool,
    sw: Option<DeviceSoftwareVolume>,
) -> (f32, bool) {
    let base_gain = slider_to_linear_gain(app_volume);
    match sw {
        Some(mut dev_sw) => {
            dev_sw.sanitize();
            let dev_gain = slider_to_linear_gain(dev_sw.volume);
            (
                (base_gain * dev_gain).clamp(MIN_GAIN, MAX_BOOST_GAIN),
                app_muted || dev_sw.muted,
            )
        }
        None => (base_gain, app_muted),
    }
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
    if input.rule.muted
        || input.rule.output_uid.is_some()
        || (input.target_device_has_active_sw_volume && input.is_user_app)
    {
        return true;
    }
    if !input.is_playing_output {
        return false;
    }
    if input.rule.is_modified() || (input.target_device_has_active_eq && input.is_user_app) {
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
    use meow_sound_hal::GROUP_UID_PREFIX;

    #[test]
    fn au_slot_ids_never_reuse_deleted_id_and_stay_toml_serializable() {
        let lowpass = meow_sound_hal::AuComponentId {
            component_type: u32::from_be_bytes(*b"aufx"),
            component_subtype: u32::from_be_bytes(*b"lpas"),
            component_manufacturer: u32::from_be_bytes(*b"appl"),
        };
        let mut rule = AppRule::default();
        let id1 = rule.next_au_instance_id();
        rule.au_effects.push(AuEffectSlot {
            instance_id: id1,
            id: lowpass,
            name: "AULowpass".into(),
            enabled: true,
            params: BTreeMap::new(),
            quarantined: false,
        });
        rule.au_effects.clear();
        let id2 = rule.next_au_instance_id();
        assert_ne!(
            id1, id2,
            "deleting and re-adding a slot must never reuse its instance_id"
        );

        // Loading a slot at i64::MAX and adding another must stay within TOML's signed i64 range.
        let mut cfg = MeowSoundConfig::default();
        let mut edge_rule = AppRule::default();
        edge_rule.au_effects.push(AuEffectSlot {
            instance_id: i64::MAX as u64,
            id: lowpass,
            name: "AULowpass".into(),
            enabled: true,
            params: BTreeMap::new(),
            quarantined: false,
        });
        edge_rule.sanitize();
        let extra_id = edge_rule.next_au_instance_id();
        assert!(extra_id > 0 && i64::try_from(extra_id).is_ok());
        assert_ne!(extra_id, edge_rule.au_effects[0].instance_id);
        edge_rule.au_effects.push(AuEffectSlot {
            instance_id: extra_id,
            id: lowpass,
            name: "AULowpass 2".into(),
            enabled: true,
            params: BTreeMap::new(),
            quarantined: false,
        });
        cfg.apps.insert("com.example.edge".into(), edge_rule);
        let serialized = toml::to_string_pretty(&cfg).expect("TOML serialization must succeed");
        let parsed: MeowSoundConfig = toml::from_str(&serialized).expect("TOML round-trip");
        assert_eq!(parsed.apps["com.example.edge"].au_effects.len(), 2);
    }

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
            target_device_has_active_eq: false,
            target_device_has_active_sw_volume: false,
        }));

        // User app on a software-volume HDMI/DAC device with active attenuation/mute:
        // pre-arms even while idle (like `rule.muted`) to prevent full-level onset bursts;
        // background daemons and ignored apps never tap.
        assert!(should_tap_app(TapDecisionInput {
            rule: &default_rule,
            is_user_app: true,
            is_playing_output: true,
            is_active_voice_call: false,
            any_active_call_on_mac: false,
            keep_volume_during_calls: false,
            auto_bypass_calls: true,
            target_device_has_active_eq: false,
            target_device_has_active_sw_volume: true,
        }));
        assert!(should_tap_app(TapDecisionInput {
            rule: &default_rule,
            is_user_app: true,
            is_playing_output: false,
            is_active_voice_call: false,
            any_active_call_on_mac: false,
            keep_volume_during_calls: false,
            auto_bypass_calls: true,
            target_device_has_active_eq: false,
            target_device_has_active_sw_volume: true,
        }));
        assert!(!should_tap_app(TapDecisionInput {
            rule: &default_rule,
            is_user_app: false,
            is_playing_output: true,
            is_active_voice_call: false,
            any_active_call_on_mac: false,
            keep_volume_during_calls: false,
            auto_bypass_calls: false,
            target_device_has_active_eq: false,
            target_device_has_active_sw_volume: true,
        }));

        // Pure software-volume perceptual gain & mute composition (power-2.5 taper + 400% boost + mute OR).
        // 150% boost (1.5x) * 50% sw (0.5^2.5 = 0.1767767x) = 0.265165x linear.
        let (g1, m1) = compose_effective_gain_and_mute(
            1.5,
            false,
            Some(DeviceSoftwareVolume {
                volume: 0.5,
                muted: false,
            }),
        );
        assert!((g1 - 1.5 * 0.5_f32.powf(2.5)).abs() < 1e-6 && !m1);
        // 80% app (0.8^2.5) * 50% sw (0.5^2.5), muted by device.
        let (g2, m2) = compose_effective_gain_and_mute(
            0.8,
            false,
            Some(DeviceSoftwareVolume {
                volume: 0.5,
                muted: true,
            }),
        );
        assert!((g2 - 0.8_f32.powf(2.5) * 0.5_f32.powf(2.5)).abs() < 1e-6 && m2);
        let (g3, m3) = compose_effective_gain_and_mute(4.0, true, None);
        assert!((g3 - 4.0).abs() < 1e-6 && m3);

        // Voice Denoise activates lazily when playing (and stays off when strength == 0%).
        let denoise_active = AppRule {
            denoise_enabled: true,
            denoise_strength: 0.85,
            ..Default::default()
        };
        assert!(denoise_active.has_active_denoise());
        assert!(denoise_active.is_modified());
        assert!(should_tap_app(TapDecisionInput {
            rule: &denoise_active,
            is_user_app: true,
            is_playing_output: true,
            is_active_voice_call: false,
            any_active_call_on_mac: false,
            keep_volume_during_calls: false,
            auto_bypass_calls: false,
            target_device_has_active_eq: false,
            target_device_has_active_sw_volume: false,
        }));
        assert!(!should_tap_app(TapDecisionInput {
            rule: &denoise_active,
            is_user_app: true,
            is_playing_output: false,
            is_active_voice_call: false,
            any_active_call_on_mac: false,
            keep_volume_during_calls: false,
            auto_bypass_calls: false,
            target_device_has_active_eq: false,
            target_device_has_active_sw_volume: false,
        }));
        let denoise_zero = AppRule {
            denoise_enabled: true,
            denoise_strength: 0.0,
            ..Default::default()
        };
        assert!(!denoise_zero.has_active_denoise());
        assert!(!denoise_zero.is_modified());

        // Enabled AU effect on app activates lazily when playing; bypassed AU does NOT tap.
        let au_active = AppRule {
            au_effects: vec![AuEffectSlot {
                instance_id: 1,
                id: AuComponentId {
                    component_type: u32::from_be_bytes(*b"aufx"),
                    component_subtype: u32::from_be_bytes(*b"lpas"),
                    component_manufacturer: u32::from_be_bytes(*b"appl"),
                },
                name: "AULowpass".into(),
                enabled: true,
                params: BTreeMap::new(),
                quarantined: false,
            }],
            ..Default::default()
        };
        assert!(au_active.is_modified());
        assert!(should_tap_app(TapDecisionInput {
            rule: &au_active,
            is_user_app: true,
            is_playing_output: true,
            is_active_voice_call: false,
            any_active_call_on_mac: false,
            keep_volume_during_calls: false,
            auto_bypass_calls: true,
            target_device_has_active_eq: false,
            target_device_has_active_sw_volume: false,
        }));
        assert!(!should_tap_app(TapDecisionInput {
            rule: &au_active,
            is_user_app: true,
            is_playing_output: false,
            is_active_voice_call: false,
            any_active_call_on_mac: false,
            keep_volume_during_calls: false,
            auto_bypass_calls: true,
            target_device_has_active_eq: false,
            target_device_has_active_sw_volume: false,
        }));

        // Playing user app on a device with active Per-Device EQ: DO tap; silent app or background daemon: do NOT tap.
        assert!(should_tap_app(TapDecisionInput {
            rule: &default_rule,
            is_user_app: true,
            is_playing_output: true,
            is_active_voice_call: false,
            any_active_call_on_mac: false,
            keep_volume_during_calls: false,
            auto_bypass_calls: true,
            target_device_has_active_eq: true,
            target_device_has_active_sw_volume: false,
        }));
        assert!(!should_tap_app(TapDecisionInput {
            rule: &default_rule,
            is_user_app: false,
            is_playing_output: true,
            is_active_voice_call: false,
            any_active_call_on_mac: false,
            keep_volume_during_calls: false,
            auto_bypass_calls: false,
            target_device_has_active_eq: true,
            target_device_has_active_sw_volume: false,
        }));
        assert!(!should_tap_app(TapDecisionInput {
            rule: &default_rule,
            is_user_app: true,
            is_playing_output: false,
            is_active_voice_call: false,
            any_active_call_on_mac: false,
            keep_volume_during_calls: false,
            auto_bypass_calls: true,
            target_device_has_active_eq: true,
            target_device_has_active_sw_volume: false,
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
            target_device_has_active_eq: false,
            target_device_has_active_sw_volume: false,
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
            target_device_has_active_eq: false,
            target_device_has_active_sw_volume: false,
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
            target_device_has_active_eq: false,
            target_device_has_active_sw_volume: false,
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
            target_device_has_active_eq: false,
            target_device_has_active_sw_volume: false,
        }));
        assert!(!should_tap_app(TapDecisionInput {
            rule: &modified,
            is_user_app: true,
            is_playing_output: false,
            is_active_voice_call: false,
            any_active_call_on_mac: false,
            keep_volume_during_calls: true,
            auto_bypass_calls: true,
            target_device_has_active_eq: false,
            target_device_has_active_sw_volume: false,
        }));
        assert!(should_tap_app(TapDecisionInput {
            rule: &modified,
            is_user_app: true,
            is_playing_output: true,
            is_active_voice_call: false,
            any_active_call_on_mac: false,
            keep_volume_during_calls: true,
            auto_bypass_calls: true,
            target_device_has_active_eq: false,
            target_device_has_active_sw_volume: false,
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
            target_device_has_active_eq: false,
            target_device_has_active_sw_volume: false,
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
            target_device_has_active_eq: false,
            target_device_has_active_sw_volume: false,
        }));

        // Ignored app: NEVER tap even with custom output, EQ, device EQ, or active call.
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
            target_device_has_active_eq: true,
            target_device_has_active_sw_volume: true,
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
            target_device_has_active_eq: false,
            target_device_has_active_sw_volume: false,
        }));

        // Balance or mono downmix activates lazily when playing and respects call bypass.
        let panned = AppRule {
            balance: -0.5,
            ..Default::default()
        };
        assert!(panned.is_modified());
        assert!(should_tap_app(TapDecisionInput {
            rule: &panned,
            is_user_app: true,
            is_playing_output: true,
            is_active_voice_call: false,
            any_active_call_on_mac: false,
            keep_volume_during_calls: true,
            auto_bypass_calls: true,
            target_device_has_active_eq: false,
            target_device_has_active_sw_volume: false,
        }));
        assert!(!should_tap_app(TapDecisionInput {
            rule: &panned,
            is_user_app: true,
            is_playing_output: false,
            is_active_voice_call: false,
            any_active_call_on_mac: false,
            keep_volume_during_calls: true,
            auto_bypass_calls: true,
            target_device_has_active_eq: false,
            target_device_has_active_sw_volume: false,
        }));
        let mono_only = AppRule {
            mono_downmix: true,
            ..Default::default()
        };
        assert!(mono_only.is_modified());
        assert!(should_tap_app(TapDecisionInput {
            rule: &mono_only,
            is_user_app: true,
            is_playing_output: true,
            is_active_voice_call: false,
            any_active_call_on_mac: false,
            keep_volume_during_calls: true,
            auto_bypass_calls: true,
            target_device_has_active_eq: false,
            target_device_has_active_sw_volume: false,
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
            target_device_has_active_eq: false,
            target_device_has_active_sw_volume: false,
        }));
        assert!(!should_tap_app(TapDecisionInput {
            rule: &bass_eq,
            is_user_app: true,
            is_playing_output: false,
            is_active_voice_call: false,
            any_active_call_on_mac: false,
            keep_volume_during_calls: true,
            auto_bypass_calls: true,
            target_device_has_active_eq: false,
            target_device_has_active_sw_volume: false,
        }));
        assert!(!should_tap_app(TapDecisionInput {
            rule: &bass_eq,
            is_user_app: true,
            is_playing_output: true,
            is_active_voice_call: true,
            any_active_call_on_mac: true,
            keep_volume_during_calls: true,
            auto_bypass_calls: true,
            target_device_has_active_eq: false,
            target_device_has_active_sw_volume: false,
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
        let mut cfg = MeowSoundConfig::default();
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
        let reloaded = MeowSoundConfig::load_from(&path);
        assert_eq!(reloaded.output_groups.len(), 2);
        assert_eq!(reloaded.output_groups[0].id, id1);
        assert_eq!(reloaded.output_groups[1].id, id2);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn custom_preset_id_avoids_builtin_and_max_length_collisions() {
        let mut presets = Vec::new();
        // Colliding with built-in "bass_boost" must automatically suffix.
        let p1 = allocate_unique_preset_id(&presets, "bass_boost");
        assert_eq!(p1, "bass_boost-2");
        presets.push(CustomEqPreset {
            id: p1,
            name: "Bass Boost".into(),
            gains_db: [1.0; EQ_BAND_COUNT],
        });
        let p2 = allocate_unique_preset_id(&presets, "bass_boost");
        assert_eq!(p2, "bass_boost-3");

        let max_name = "abcdefghijklmnopqrstuvwxyz0123456789";
        let m1 = allocate_unique_preset_id(&presets, max_name);
        presets.push(CustomEqPreset {
            id: m1.clone(),
            name: max_name.into(),
            gains_db: [2.0; EQ_BAND_COUNT],
        });
        let m2 = allocate_unique_preset_id(&presets, max_name);
        assert_ne!(m1, m2);
        assert!(m2.len() <= MAX_GROUP_ID_LEN);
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

        let v1_loaded = MeowSoundConfig::load_from(&path);
        let zen = v1_loaded.rule_for("app.zen-browser.zen");
        assert!((zen.volume - 1.25).abs() < 1e-6);
        assert!(!zen.eq_enabled);
        assert_eq!(zen.eq_bands_db, [0.0; EQ_BAND_COUNT]);
        assert!((zen.balance - 0.0).abs() < 1e-6);
        assert!(!zen.mono_downmix);
        assert_eq!(v1_loaded.output_groups, Vec::new());
        assert_eq!(v1_loaded.custom_eq_presets, Vec::<CustomEqPreset>::new());
        assert_eq!(v1_loaded.hidden_device_uids, Vec::<String>::new());
        assert_eq!(v1_loaded.pinned_apps, Vec::<PinnedAppConfig>::new());
        assert!(!v1_loaded.show_inactive_apps);
        assert!(v1_loaded.global_hotkeys_enabled);
        assert_eq!(v1_loaded.preferred_default_output_group_id, None);

        let mut cfg = MeowSoundConfig {
            preferred_default_output_group_id: Some("desk".into()),
            ..Default::default()
        };
        cfg.apps.insert(
            "app.zen-browser.zen".into(),
            AppRule {
                volume: 1.5,
                muted: false,
                balance: -0.25,
                mono_downmix: true,
                output_uid: Some("dev.meowsound.group.desk".into()),
                ignored: false,
                eq_enabled: true,
                eq_preset: Some("bass_boost".into()),
                eq_bands_db: [5.5, 4.5, 3.0, 1.5, 0.0, 0.0, 0.0, 0.5, 1.0, 1.0],
                denoise_enabled: true,
                denoise_strength: 0.85,
                au_effects: vec![AuEffectSlot {
                    instance_id: 1,
                    id: AuComponentId {
                        component_type: u32::from_be_bytes(*b"aufx"),
                        component_subtype: u32::from_be_bytes(*b"lpas"),
                        component_manufacturer: u32::from_be_bytes(*b"appl"),
                    },
                    name: "AULowpass".into(),
                    enabled: true,
                    params: BTreeMap::from([("0".into(), 1200.0)]),
                    quarantined: false,
                }],
            },
        );
        cfg.device_software_volume.insert(
            "hdmi-monitor".into(),
            DeviceSoftwareVolume {
                volume: 0.65,
                muted: false,
            },
        );
        cfg.super_volume_keys_enabled = true;
        cfg.custom_eq_presets.push(CustomEqPreset {
            id: "my-warm".into(),
            name: "My Warm".into(),
            gains_db: [3.0, 2.0, 1.0, 0.0, 0.0, 0.0, 0.0, -1.0, -1.5, -2.0],
        });
        cfg.hidden_device_uids
            .push("MSLoopbackDriverDevice_UID".into());
        cfg.pinned_apps.push(PinnedAppConfig {
            app_key: "com.spotify.client".into(),
            display_name: "Spotify".into(),
            bundle_path: Some(PathBuf::from("/Applications/Spotify.app")),
        });
        cfg.show_inactive_apps = true;
        cfg.global_hotkeys_enabled = false;
        cfg.output_groups.push(OutputGroupConfig {
            id: "desk".into(),
            name: "Desk + Headphones".into(),
            member_uids: vec!["BuiltInSpeakerDevice".into(), "bt-bud".into()],
        });
        cfg.save_to(&path).unwrap();
        let loaded = MeowSoundConfig::load_from(&path);
        assert_eq!(loaded, cfg);

        // Built-in and custom preset resolution works and preserves existing unique IDs & built-in markers.
        assert_eq!(loaded.resolve_eq_preset("my-warm").unwrap().0, "my-warm");
        assert!(loaded.resolve_eq_preset("flat").unwrap().1);
        let colliding_toml = r#"
[[custom_eq_presets]]
id = "podcast"
name = "My Podcast Curve"
gains_db = [1.0, 2.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0]

[[custom_eq_presets]]
id = "podcast-2"
name = ""
gains_db = [3.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0]

[[custom_eq_presets]]
id = "abcdefghijklmnopqrstuvwxyz0123456789"
name = ""
gains_db = [0.5, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0]

[apps."com.test.builtin"]
eq_enabled = true
eq_preset = "podcast"
eq_bands_db = [-4.0, -2.5, -1.0, 1.5, 3.0, 3.5, 2.5, 1.5, -1.0, -2.5]

[apps."com.test.custom"]
eq_enabled = true
eq_preset = "podcast"
eq_bands_db = [1.0, 2.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0]

[apps."com.test.mismatch"]
eq_enabled = true
eq_preset = "bass_boost"
eq_bands_db = [9.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0]
"#;
        fs::write(&path, colliding_toml).unwrap();
        let reconciled = MeowSoundConfig::load_from(&path);
        assert_eq!(reconciled.custom_eq_presets.len(), 3);
        // Existing unique `podcast-2` kept its ID; colliding `podcast` moved to `podcast-3`.
        assert_eq!(reconciled.custom_eq_presets[0].id, "podcast-3");
        assert_eq!(reconciled.custom_eq_presets[1].id, "podcast-2");
        assert!(
            reconciled.custom_eq_presets[2].name.chars().count() <= MAX_PRESET_NAME_CHARS,
            "blank-name fallback exceeded limit: {}",
            reconciled.custom_eq_presets[2].name
        );
        // Built-in podcast app kept built-in "podcast"; custom app remapped to "podcast-3".
        assert_eq!(
            reconciled.rule_for("com.test.builtin").eq_preset.as_deref(),
            Some("podcast")
        );
        assert_eq!(
            reconciled.rule_for("com.test.custom").eq_preset.as_deref(),
            Some("podcast-3")
        );
        // Mismatched bands clear stale preset marker while preserving the app's actual curve.
        let test_app = reconciled.rule_for("com.test.mismatch");
        assert_eq!(test_app.eq_preset, None);
        assert!((test_app.eq_bands_db[0] - 9.0).abs() < 1e-5);

        // PinnedAppConfig sanitization strips bidi marks, rejects relative/traversal paths,
        // deduplicates, and rejects MeowSound/daemons case-insensitively.
        let pinned_toml = r#"
[[pinned_apps]]
app_key = "  com.spotify.client "
display_name = "\u200eSpotify\u200f"
bundle_path = "../evil.app"

[[pinned_apps]]
app_key = "com.spotify.client"
display_name = "Duplicate"

[[pinned_apps]]
app_key = "DEV.SOUNDMIX.APP"
display_name = "Self"

[[pinned_apps]]
app_key = "com.apple.audio.coreaudiod"
display_name = "Daemon"

[[pinned_apps]]
app_key = "com.apple.Music"
display_name = ""
bundle_path = "/System/Applications/Music.app"
"#;
        fs::write(&path, pinned_toml).unwrap();
        let pin_loaded = MeowSoundConfig::load_from(&path);
        assert!(!pin_loaded.auto_bypass_calls);
        assert_eq!(pin_loaded.pinned_apps.len(), 2);
        assert_eq!(pin_loaded.pinned_apps[0].app_key, "com.spotify.client");
        assert_eq!(pin_loaded.pinned_apps[0].display_name, "Spotify");
        assert_eq!(pin_loaded.pinned_apps[0].bundle_path, None);
        assert_eq!(pin_loaded.pinned_apps[1].app_key, "com.apple.Music");
        assert_eq!(pin_loaded.pinned_apps[1].display_name, "com.apple.Music");
        assert_eq!(
            pin_loaded.pinned_apps[1].bundle_path,
            Some(PathBuf::from("/System/Applications/Music.app"))
        );

        // HotkeyBinding defaults (⌃⌥⌘S / ⌃⌥⌘M), Carbon bitmask, validation, and sanitization.
        assert_eq!(HotkeyBinding::default_popover().format_display(), "⌃⌥⌘S");
        assert_eq!(HotkeyBinding::default_mute().format_display(), "⌃⌥⌘M");
        assert_eq!(
            HotkeyBinding::default_popover().carbon_modifiers(),
            4096 | 2048 | 256
        );
        assert!(HotkeyBinding::default_popover().is_valid());
        assert!(HotkeyBinding::default_mute().is_valid());
        // Bare key or Shift-only letter must be rejected so typing is never hijacked.
        assert!(
            !HotkeyBinding {
                key_code: 0x01,
                command: false,
                option: false,
                control: false,
                shift: true,
            }
            .is_valid()
        );
        // Shift + F5 is allowed.
        assert!(
            HotkeyBinding {
                key_code: hotkey_code_from_key_name("f5").unwrap(),
                command: false,
                option: false,
                control: false,
                shift: true,
            }
            .is_valid()
        );
        // Invalid/duplicate bindings in TOML sanitize cleanly back to non-colliding defaults.
        let bad_hk_toml = r"
[popover_hotkey]
key_code = 1
command = true
option = false
control = false
shift = false

[mute_hotkey]
key_code = 1
command = true
option = false
control = false
shift = false
";
        fs::write(&path, bad_hk_toml).unwrap();
        let hk_loaded = MeowSoundConfig::load_from(&path);
        assert_eq!(hk_loaded.popover_hotkey.format_display(), "⌘S");
        assert_eq!(hk_loaded.mute_hotkey, HotkeyBinding::default_mute());
        assert_eq!(hk_loaded.mic_mute_hotkey, HotkeyBinding::default_mic_mute());
        assert_eq!(
            hk_loaded.volume_up_hotkey,
            HotkeyBinding::default_volume_up()
        );
        assert_eq!(
            hk_loaded.volume_down_hotkey,
            HotkeyBinding::default_volume_down()
        );
        assert_eq!(HotkeyBinding::default_mic_mute().format_display(), "⌃⌥⌘I");
        assert_eq!(HotkeyBinding::default_volume_up().format_display(), "⌃⌥⌘↑");
        assert_eq!(
            HotkeyBinding::default_volume_down().format_display(),
            "⌃⌥⌘↓"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn device_priority_auto_switch_respects_manual_overrides_and_transitions() {
        let prio = vec![
            "usb-dac".to_owned(),
            "airpods".to_owned(),
            "speakers".to_owned(),
            "hdmi".to_owned(),
        ];
        let set = |xs: &[&str]| -> HashSet<String> { xs.iter().map(|s| (*s).to_owned()).collect() };

        // 1. User manually chose speakers while airpods were already connected -> NO fight on steady tick.
        assert_eq!(
            pick_auto_switch_target(
                &prio,
                &set(&["airpods", "speakers"]),
                &set(&["airpods", "speakers"]),
                Some("speakers"),
                Some("speakers"),
                false,
            ),
            None
        );

        // 2. Unused lower-priority hdmi unplugs while user is manually on speakers -> MUST NOT yank to airpods!
        assert_eq!(
            pick_auto_switch_target(
                &prio,
                &set(&["airpods", "speakers", "hdmi"]),
                &set(&["airpods", "speakers"]),
                Some("speakers"),
                Some("speakers"),
                false,
            ),
            None
        );

        // 3. User manually chose speakers while usb-dac was already live, then plugs in airpods -> switches to airpods (not usb-dac).
        assert_eq!(
            pick_auto_switch_target(
                &prio,
                &set(&["usb-dac", "speakers"]),
                &set(&["usb-dac", "airpods", "speakers"]),
                Some("speakers"),
                Some("speakers"),
                false,
            ),
            Some("airpods".to_owned())
        );

        // 4. Higher-priority usb-dac plugs in -> switches to usb-dac.
        assert_eq!(
            pick_auto_switch_target(
                &prio,
                &set(&["airpods", "speakers"]),
                &set(&["usb-dac", "airpods", "speakers"]),
                Some("airpods"),
                Some("airpods"),
                false,
            ),
            Some("usb-dac".to_owned())
        );

        // 5. Lower-priority speakers appear and macOS unilaterally hops off airpods onto speakers -> restores airpods!
        assert_eq!(
            pick_auto_switch_target(
                &prio,
                &set(&["airpods"]),
                &set(&["airpods", "speakers"]),
                Some("airpods"),
                Some("speakers"),
                false,
            ),
            Some("airpods".to_owned())
        );

        // 6. Active unlisted USB output unplugs and macOS falls back to speakers while airpods are live -> picks airpods.
        assert_eq!(
            pick_auto_switch_target(
                &prio,
                &set(&["unlisted-usb", "airpods", "speakers"]),
                &set(&["airpods", "speakers"]),
                Some("unlisted-usb"),
                Some("speakers"),
                false,
            ),
            Some("airpods".to_owned())
        );

        // 7. usb-dac unplugs and macOS jumps to unprioritized virtual device -> picks airpods.
        assert_eq!(
            pick_auto_switch_target(
                &prio,
                &set(&["usb-dac", "airpods", "speakers", "teams-virtual"]),
                &set(&["airpods", "speakers", "teams-virtual"]),
                Some("usb-dac"),
                Some("teams-virtual"),
                false,
            ),
            Some("airpods".to_owned())
        );

        // 8. force_apply (user enabled auto-switch or changed top live device) -> picks best live immediately.
        assert_eq!(
            pick_auto_switch_target(
                &prio,
                &set(&["airpods", "speakers"]),
                &set(&["airpods", "speakers"]),
                Some("speakers"),
                Some("speakers"),
                true,
            ),
            Some("airpods".to_owned())
        );
    }

    fn scratch_dir(label: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let dir =
            std::env::temp_dir().join(format!("meowsound-{label}-{}-{nanos}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn corrupt_backups(dir: &Path) -> Vec<PathBuf> {
        let mut found: Vec<PathBuf> = fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().path())
            .filter(|p| {
                p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.starts_with("config.toml.corrupt-"))
            })
            .collect();
        found.sort();
        found
    }

    #[test]
    fn malformed_or_truncated_config_is_backed_up_before_defaults_can_overwrite_it() {
        for (label, body) in [
            (
                "malformed",
                "keep_volume_during_calls = = true\n".to_owned(),
            ),
            (
                "truncated",
                "[apps.\"com.spotify.client\"]\nvolume = 0.4\n[apps.\"com.apple.Music\"]\nvolu"
                    .to_owned(),
            ),
        ] {
            let dir = scratch_dir(label);
            let path = dir.join("config.toml");
            fs::write(&path, &body).unwrap();

            assert_eq!(
                MeowSoundConfig::load_from(&path),
                MeowSoundConfig::default()
            );
            assert!(corrupt_backups(&dir).is_empty(), "{label}: load_from wrote");
            assert_eq!(fs::read_to_string(&path).unwrap(), body);

            assert_eq!(
                MeowSoundConfig::load_owned(&path).config,
                MeowSoundConfig::default()
            );
            let backups = corrupt_backups(&dir);
            assert_eq!(backups.len(), 1, "{label}: expected one backup");
            assert_eq!(fs::read_to_string(&backups[0]).unwrap(), body);
            assert_eq!(fs::read_to_string(&path).unwrap(), body, "live file kept");

            MeowSoundConfig::default().save_to(&path).unwrap();
            assert_eq!(fs::read_to_string(&backups[0]).unwrap(), body);
            assert_eq!(
                MeowSoundConfig::load_from(&path),
                MeowSoundConfig::default()
            );
            assert_eq!(corrupt_backups(&dir).len(), 1);
            let _ = fs::remove_dir_all(&dir);
        }
    }

    #[test]
    fn oversized_config_is_treated_as_corrupt() {
        let dir = scratch_dir("oversized");
        let path = dir.join("config.toml");
        let mut body = String::from("show_inactive_apps = true\n");
        let filler = format!("# {}\n", "x".repeat(1022));
        while body.len() as u64 <= MAX_CONFIG_BYTES {
            body.push_str(&filler);
        }
        fs::write(&path, &body).unwrap();

        assert!(!MeowSoundConfig::load_from(&path).show_inactive_apps);
        assert_eq!(corrupt_backups(&dir), Vec::<PathBuf>::new());
        let loaded = MeowSoundConfig::load_owned(&path).config;
        assert!(!loaded.show_inactive_apps);
        let backups = corrupt_backups(&dir);
        assert_eq!(backups.len(), 1);
        assert_eq!(fs::read_to_string(&backups[0]).unwrap(), body);
        assert_eq!(fs::read_to_string(&path).unwrap(), body);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn invalid_utf8_backup_is_an_exact_copy_of_the_bytes_read() {
        let dir = scratch_dir("utf8");
        let path = dir.join("config.toml");
        let body = b"show_inactive_apps = true\n# \xff\xfe\n".to_vec();
        fs::write(&path, &body).unwrap();
        assert_eq!(
            MeowSoundConfig::load_owned(&path).config,
            MeowSoundConfig::default()
        );
        let backups = corrupt_backups(&dir);
        assert_eq!(backups.len(), 1);
        assert_eq!(fs::read(&backups[0]).unwrap(), body);
        assert_eq!(fs::read(&path).unwrap(), body);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn save_refuses_configs_larger_than_the_load_limit_and_keeps_the_old_file() {
        let dir = scratch_dir("oversave");
        let path = dir.join("config.toml");
        let small = MeowSoundConfig {
            show_inactive_apps: true,
            ..MeowSoundConfig::default()
        };
        small.save_to(&path).unwrap();
        let before = fs::read_to_string(&path).unwrap();

        let mut huge = small.clone();
        let long_name = "n".repeat(300);
        for i in 0..20_000 {
            huge.known_device_names
                .insert(format!("uid-{i}-{}", "u".repeat(200)), long_name.clone());
        }
        huge.device_priority.output_priority_uids =
            huge.known_device_names.keys().cloned().collect();
        let err = huge.save_to(&path).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
        assert_eq!(fs::read_to_string(&path).unwrap(), before);
        let entries = fs::read_dir(&dir).unwrap().count();
        assert_eq!(entries, 1);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn save_is_owner_only_atomic_and_leaves_no_temp_files() {
        use std::os::unix::fs::PermissionsExt;

        let dir = scratch_dir("perms");
        let path = dir.join("config.toml");
        fs::write(&path, "show_inactive_apps = false\n").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();

        let cfg = MeowSoundConfig {
            show_inactive_apps: true,
            ..MeowSoundConfig::default()
        };
        cfg.save_to(&path).unwrap();
        let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        assert_eq!(MeowSoundConfig::load_from(&path), cfg);

        let workers: Vec<_> = (0..8)
            .map(|_| {
                let path = path.clone();
                let cfg = cfg.clone();
                std::thread::spawn(move || {
                    for _ in 0..25 {
                        cfg.save_to(&path).unwrap();
                    }
                })
            })
            .collect();
        for worker in workers {
            worker.join().unwrap();
        }
        assert_eq!(MeowSoundConfig::load_from(&path), cfg);
        let entries: Vec<String> = fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(entries, vec!["config.toml".to_owned()]);
        let _ = fs::remove_dir_all(&dir);
    }

    fn version_backups(dir: &Path) -> Vec<String> {
        let mut found: Vec<String> = fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().path())
            .filter(|p| {
                p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.starts_with("config.toml.v999-"))
                    && p.extension().is_some_and(|e| e == "bak")
            })
            .map(|p| fs::read_to_string(p).unwrap())
            .collect();
        found.sort();
        found
    }

    #[test]
    fn config_version_is_written_and_each_distinct_newer_config_is_backed_up() {
        let dir = scratch_dir("version");
        let path = dir.join("config.toml");
        fs::write(&path, "show_inactive_apps = true\n").unwrap();
        let unversioned = MeowSoundConfig::load_from(&path);
        assert_eq!(unversioned.config_version, CURRENT_CONFIG_VERSION);
        unversioned.save_to(&path).unwrap();
        assert!(
            fs::read_to_string(&path)
                .unwrap()
                .contains(&format!("config_version = {CURRENT_CONFIG_VERSION}"))
        );

        let newer = "config_version = 999\nshow_inactive_apps = true\n";
        fs::write(&path, newer).unwrap();
        assert!(MeowSoundConfig::load_from(&path).show_inactive_apps);
        assert_eq!(version_backups(&dir), Vec::<String>::new());
        let loaded = MeowSoundConfig::load_owned(&path).config;
        assert!(loaded.show_inactive_apps);
        assert_eq!(version_backups(&dir), vec![newer.to_owned()]);
        loaded.save_to(&path).unwrap();

        let newer_again = "config_version = 999\nshow_inactive_apps = false\n";
        fs::write(&path, newer_again).unwrap();
        let _ = MeowSoundConfig::load_owned(&path).config;
        let _ = MeowSoundConfig::load_owned(&path).config;
        let mut expected = vec![newer.to_owned(), newer_again.to_owned()];
        expected.sort();
        assert_eq!(version_backups(&dir), expected);
        let _ = fs::remove_dir_all(&dir);
    }

    fn dir_entries(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    #[test]
    fn partial_newer_config_backup_is_not_trusted_and_a_complete_copy_is_published() {
        let dir = scratch_dir("partial-backup");
        let path = dir.join("config.toml");
        let newer = "config_version = 999\nshow_inactive_apps = true\n";
        fs::write(&path, newer).unwrap();
        let content_addressed = sibling_with_suffix(
            &path,
            &format!(".v999-{:016x}.bak", fnv1a64(newer.as_bytes())),
        );
        fs::write(&content_addressed, &newer[..10]).unwrap();

        let loaded = MeowSoundConfig::load_owned(&path);
        assert!(loaded.preserved);
        assert!(loaded.config.show_inactive_apps);
        assert_eq!(
            version_backups(&dir),
            vec![newer[..10].to_owned(), newer.to_owned()]
        );
        assert_eq!(
            fs::read_to_string(&content_addressed).unwrap(),
            &newer[..10]
        );

        assert!(MeowSoundConfig::load_owned(&path).preserved);
        assert_eq!(version_backups(&dir).len(), 2, "verified backup is reused");
        assert!(
            dir_entries(&dir).iter().all(|n| !n.contains("backup-tmp")),
            "{:?}",
            dir_entries(&dir)
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn failed_preservation_is_reported_so_the_live_file_is_never_overwritten() {
        use std::os::unix::fs::PermissionsExt;

        for (label, body) in [
            (
                "unpreserved-newer",
                "config_version = 999\nshow_inactive_apps = true\n",
            ),
            ("unpreserved-corrupt", "show_inactive_apps = = true\n"),
        ] {
            let dir = scratch_dir(label);
            let path = dir.join("config.toml");
            fs::write(&path, body).unwrap();
            fs::set_permissions(&dir, fs::Permissions::from_mode(0o500)).unwrap();
            let loaded = MeowSoundConfig::load_owned(&path);
            fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
            assert!(!loaded.preserved, "{label}");
            assert_eq!(dir_entries(&dir), vec!["config.toml".to_owned()], "{label}");
            assert_eq!(fs::read_to_string(&path).unwrap(), body, "{label}");

            let loaded = MeowSoundConfig::load_owned(&path);
            assert!(loaded.preserved, "{label}");
            let _ = fs::remove_dir_all(&dir);
        }
    }

    #[test]
    fn backup_publish_never_replaces_an_existing_file() {
        let dir = scratch_dir("publish-excl");
        let target = dir.join("config.toml.corrupt-1");
        fs::write(&target, "original").unwrap();
        let err = publish_backup(&target, &BackupSource::Bytes(b"new")).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::AlreadyExists);
        assert_eq!(fs::read_to_string(&target).unwrap(), "original");
        assert_eq!(dir_entries(&dir), vec!["config.toml.corrupt-1".to_owned()]);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn legacy_group_uids_migrate_in_hidden_known_names_and_input_priority() {
        let dir = scratch_dir("legacy");
        let path = dir.join("config.toml");
        let legacy = format!("{LEGACY_GROUP_UID_PREFIX}desk");
        let current = format!("{GROUP_UID_PREFIX}desk");
        fs::write(
            &path,
            format!(
                "hidden_device_uids = [\"{legacy}\"]\n\
                 [device_priority]\ninput_priority_uids = [\"{legacy}\"]\n\
                 [known_device_names]\n\"{legacy}\" = \"Desk\"\n"
            ),
        )
        .unwrap();

        let cfg = MeowSoundConfig::load_from(&path);
        assert_eq!(cfg.hidden_device_uids, vec![current.clone()]);
        assert_eq!(
            cfg.device_priority.input_priority_uids,
            vec![current.clone()]
        );
        assert_eq!(
            cfg.known_device_names.get(&current).map(String::as_str),
            Some("Desk")
        );
        assert!(!cfg.known_device_names.contains_key(&legacy));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn current_group_keys_win_over_remapped_legacy_keys() {
        let dir = scratch_dir("legacy-precedence");
        let path = dir.join("config.toml");
        let legacy = format!("{LEGACY_GROUP_UID_PREFIX}desk");
        let current = format!("{GROUP_UID_PREFIX}desk");
        fs::write(
            &path,
            format!(
                "[known_device_names]\n\"{current}\" = \"Current\"\n\"{legacy}\" = \"Stale\"\n\
                 [device_software_volume.\"{legacy}\"]\nvolume = 0.1\n\
                 [device_software_volume.\"{current}\"]\nvolume = 0.9\n\
                 [device_eq.\"{current}\"]\nenabled = true\n\
                 [device_eq.\"{legacy}\"]\nenabled = false\n"
            ),
        )
        .unwrap();

        let cfg = MeowSoundConfig::load_from(&path);
        assert_eq!(
            cfg.known_device_names.get(&current).map(String::as_str),
            Some("Current")
        );
        assert!((cfg.device_software_volume[&current].volume - 0.9).abs() < 1e-6);
        assert!(cfg.device_eq[&current].enabled);
        assert!(!cfg.known_device_names.contains_key(&legacy));
        assert!(!cfg.device_software_volume.contains_key(&legacy));
        assert!(!cfg.device_eq.contains_key(&legacy));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn loaded_collections_are_capped_and_default_rules_are_pruned_on_save() {
        let dir = scratch_dir("caps");
        let path = dir.join("config.toml");
        let mut cfg = MeowSoundConfig {
            hidden_device_uids: (0..400).map(|i| format!("hidden-{i}")).collect(),
            custom_eq_presets: (0..400)
                .map(|i| CustomEqPreset {
                    id: format!("p{i}"),
                    name: format!("P{i}"),
                    gains_db: [0.0; EQ_BAND_COUNT],
                })
                .collect(),
            output_groups: (0..50)
                .map(|i| OutputGroupConfig {
                    id: format!("g{i}"),
                    name: format!("G{i}"),
                    member_uids: (0..50).map(|m| format!("dev-{m}")).collect(),
                })
                .collect(),
            device_priority: DevicePriorityConfig {
                output_priority_uids: vec!["tracked".into()],
                ..DevicePriorityConfig::default()
            },
            known_device_names: (0..400)
                .map(|i| (format!("dev-{i:03}"), format!("Dev {i}")))
                .chain(std::iter::once(("tracked".into(), "Tracked".into())))
                .collect(),
            ..MeowSoundConfig::default()
        };
        cfg.apps
            .insert("com.default.app".into(), AppRule::default());
        cfg.apps.insert("Com.Case.App".into(), AppRule::default());
        cfg.apps.insert(
            "com.case.app".into(),
            AppRule {
                volume: 0.5,
                ..AppRule::default()
            },
        );
        cfg.apps.insert(
            "com.custom.app".into(),
            AppRule {
                muted: true,
                ..AppRule::default()
            },
        );
        let raw = toml::to_string_pretty(&cfg).unwrap();
        fs::write(&path, raw).unwrap();

        let loaded = MeowSoundConfig::load_from(&path);
        assert_eq!(loaded.hidden_device_uids.len(), MAX_HIDDEN_DEVICE_UIDS);
        assert_eq!(loaded.custom_eq_presets.len(), MAX_CUSTOM_EQ_PRESETS);
        assert_eq!(loaded.output_groups.len(), MAX_OUTPUT_GROUPS);
        assert!(
            loaded
                .output_groups
                .iter()
                .all(|g| g.member_uids.len() == MAX_GROUP_MEMBERS)
        );
        assert_eq!(loaded.known_device_names.len(), MAX_KNOWN_DEVICE_NAMES);
        assert!(loaded.known_device_names.contains_key("tracked"));

        loaded.save_to(&path).unwrap();
        let reloaded = MeowSoundConfig::load_from(&path);
        assert!(!reloaded.apps.contains_key("com.default.app"));
        assert!(reloaded.apps.contains_key("Com.Case.App"));
        assert!((reloaded.rule_for("com.case.app").volume - 0.5).abs() < 1e-6);
        assert!(reloaded.rule_for("com.custom.app").muted);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn legacy_config_without_ui_theme_defaults_to_mac_os_native() {
        let legacy: MeowSoundConfig = toml::from_str("show_inactive_apps = true\n").unwrap();
        assert_eq!(legacy.ui_theme, UiTheme::MacOsNative);
    }

    #[test]
    fn ui_theme_round_trips_through_toml() {
        for (ui_theme, name) in [
            (UiTheme::MacOsNative, "mac-os-native"),
            (UiTheme::SoftMinimal, "soft-minimal"),
        ] {
            let cfg = MeowSoundConfig {
                ui_theme,
                ..Default::default()
            };
            let body = toml::to_string(&cfg).unwrap();
            assert!(body.contains(&format!("ui_theme = \"{name}\"")), "{body}");
            let loaded: MeowSoundConfig = toml::from_str(&body).unwrap();
            assert_eq!(loaded.ui_theme, ui_theme);
        }
    }

    #[test]
    fn unknown_ui_theme_falls_back_to_mac_os_native() {
        let cfg: MeowSoundConfig =
            toml::from_str("ui_theme = \"future-theme\"\nshow_inactive_apps = true\n").unwrap();
        assert_eq!(cfg.ui_theme, UiTheme::MacOsNative);
        assert!(cfg.show_inactive_apps);
    }

    #[test]
    fn output_group_names_are_cleaned_and_capped() {
        let mut group = OutputGroupConfig {
            id: "desk".into(),
            name: format!("\u{202e}Desk\u{0007} {}", "x".repeat(200)),
            member_uids: Vec::new(),
        };
        group.sanitize();
        assert!(group.name.starts_with("Desk "));
        assert_eq!(group.name.chars().count(), MAX_GROUP_NAME_CHARS);
        assert!(!group.name.chars().any(char::is_control));

        let mut blank = OutputGroupConfig {
            id: "desk".into(),
            name: "\u{feff} \u{200e}".into(),
            member_uids: Vec::new(),
        };
        blank.sanitize();
        assert_eq!(blank.name, "Group desk");
    }
}
