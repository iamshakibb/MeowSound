use gpui_kit::component::ActiveTheme as _;
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::{
    App, Global, Hsla, ParentElement, Role, SharedString, StatefulInteractiveElement, Styled,
    Toggled, rgb,
};
use meow_sound_engine::UiTheme;

/// The popover's active [`UiTheme`], mirrored from the engine config so render helpers that
/// only hold `cx` (and `Self::`-style associated renderers) resolve the same palette.
#[derive(Debug, Clone, Copy, Default)]
pub(super) struct ActiveUiTheme(pub(super) UiTheme);

impl Global for ActiveUiTheme {}

/// Raw `0xRRGGBB` colours for one `(UiTheme, is_dark)` combination. Kept as integers so the
/// unit tests can check WCAG contrast without a running app.
#[derive(Clone, Copy)]
struct Spec {
    bg: u32,
    surface: u32,
    surface_alt: u32,
    border: u32,
    border_soft: u32,
    fg: u32,
    muted: u32,
    accent: u32,
    accent_soft: u32,
    accent_fg: u32,
    accent_text: u32,
    warning: u32,
    warning_soft: u32,
    warning_text: u32,
    success: u32,
    success_soft: u32,
    success_text: u32,
    danger: u32,
    danger_soft: u32,
    danger_text: u32,
    track: u32,
}

/// Colours System Settings › Accessibility › Display › "Increase contrast" swaps in.
#[derive(Clone, Copy)]
struct ContrastBoost {
    border: u32,
    accent: u32,
    accent_fg: u32,
    accent_text: u32,
    warning_text: u32,
    success_text: u32,
    danger_text: u32,
}

const STATUS_TEXT: u32 = 0x0a_0a_0a;

/// macOS Native, dark: Control Center vibrancy.
const NATIVE_DARK: Spec = Spec {
    bg: 0x1c_1c_1f,
    surface: 0x2c_2c_30,
    surface_alt: 0x3a_3a_3f,
    border: 0x3f_3f_45,
    border_soft: 0x31_31_36,
    fg: 0xf5_f5_f7,
    muted: 0xae_ae_b4,
    accent: 0x0a_84_ff,
    accent_soft: 0x1a_30_50,
    accent_fg: 0xff_ff_ff,
    accent_text: 0x70_b7_ff,
    warning: 0xff_9f_0a,
    warning_soft: 0x3d_2e_14,
    warning_text: 0xff_b8_4d,
    success: 0x30_d1_58,
    success_soft: 0x17_3a_22,
    success_text: 0x5e_e2_83,
    danger: 0xff_45_3a,
    danger_soft: 0x43_20_1e,
    danger_text: 0xff_8a_80,
    track: 0x48_48_4e,
};

/// macOS Native, light.
const NATIVE_LIGHT: Spec = Spec {
    bg: 0xf2_f2_f5,
    surface: 0xff_ff_ff,
    surface_alt: 0xe8_e8_ed,
    border: 0xd2_d2_d8,
    border_soft: 0xe3_e3_e8,
    fg: 0x1d_1d_1f,
    muted: 0x55_55_5c,
    accent: 0x00_7a_ff,
    accent_soft: 0xe0_ed_ff,
    accent_fg: 0xff_ff_ff,
    accent_text: 0x00_55_c4,
    warning: 0xff_9f_0a,
    warning_soft: 0xff_f1_db,
    warning_text: 0x8a_46_00,
    success: 0x34_c7_59,
    success_soft: 0xe2_f6_e7,
    success_text: 0x1a_66_30,
    danger: 0xff_3b_30,
    danger_soft: 0xff_e5_e3,
    danger_text: 0xbf_1a_10,
    track: 0xd1_d1_d6,
};

/// Soft Minimal, dark: Linear/Raycast calm utility.
const SOFT_DARK: Spec = Spec {
    bg: 0x14_14_17,
    surface: 0x1b_1b_20,
    surface_alt: 0x26_26_2c,
    border: 0x2a_2a_31,
    border_soft: 0x21_21_27,
    fg: 0xed_ed_ef,
    muted: 0x9d_9d_a8,
    accent: 0x81_8c_f8,
    accent_soft: 0x25_26_4a,
    accent_fg: 0x0b_0b_1a,
    accent_text: 0xa5_b4_fc,
    warning: 0xfb_bf_24,
    warning_soft: 0x33_29_0f,
    warning_text: 0xfc_d3_4d,
    success: 0x34_d3_99,
    success_soft: 0x0f_30_26,
    success_text: 0x6e_e7_b7,
    danger: 0xf8_71_71,
    danger_soft: 0x3a_1a_1d,
    danger_text: 0xfc_a5_a5,
    track: 0x2e_2e_36,
};

/// Soft Minimal, light.
const SOFT_LIGHT: Spec = Spec {
    bg: 0xfa_fa_fa,
    surface: 0xff_ff_ff,
    surface_alt: 0xf1_f1_f4,
    border: 0xe4_e4_e7,
    border_soft: 0xed_ed_f0,
    fg: 0x18_18_1b,
    muted: 0x5a_5a_66,
    accent: 0x63_66_f1,
    accent_soft: 0xee_f0_ff,
    accent_fg: 0xff_ff_ff,
    accent_text: 0x43_38_ca,
    warning: 0xf5_9e_0b,
    warning_soft: 0xfe_f3_c7,
    warning_text: 0x85_4d_0e,
    success: 0x10_b9_81,
    success_soft: 0xdc_fc_e7,
    success_text: 0x16_65_34,
    danger: 0xef_44_44,
    danger_soft: 0xfe_e2_e2,
    danger_text: 0xb9_1c_1c,
    track: 0xe4_e4_e7,
};

const NATIVE_DARK_BOOST: ContrastBoost = ContrastBoost {
    border: 0x8e_8e_93,
    accent: 0x40_9c_ff,
    accent_fg: STATUS_TEXT,
    accent_text: 0x9f_cf_ff,
    warning_text: 0xfd_e0_47,
    success_text: 0x86_ef_ac,
    danger_text: 0xfc_a5_a5,
};

const NATIVE_LIGHT_BOOST: ContrastBoost = ContrastBoost {
    border: 0x6e_6e_73,
    accent: 0x00_58_d0,
    accent_fg: 0xff_ff_ff,
    accent_text: 0x00_3f_99,
    warning_text: 0x71_3f_12,
    success_text: 0x14_53_2d,
    danger_text: 0x99_1b_1b,
};

const SOFT_DARK_BOOST: ContrastBoost = ContrastBoost {
    border: 0x6b_6b_76,
    accent: 0x81_8c_f8,
    accent_fg: 0x0b_0b_1a,
    accent_text: 0xc7_d2_fe,
    warning_text: 0xfd_e0_47,
    success_text: 0x86_ef_ac,
    danger_text: 0xfc_a5_a5,
};

const SOFT_LIGHT_BOOST: ContrastBoost = ContrastBoost {
    border: 0x71_71_7a,
    accent: 0x4f_46_e5,
    accent_fg: 0xff_ff_ff,
    accent_text: 0x37_30_a3,
    warning_text: 0x71_3f_12,
    success_text: 0x14_53_2d,
    danger_text: 0x99_1b_1b,
};

fn spec_for(ui_theme: UiTheme, is_dark: bool, high_contrast: bool) -> Spec {
    let (base, boost) = match (ui_theme, is_dark) {
        (UiTheme::MacOsNative, true) => (NATIVE_DARK, NATIVE_DARK_BOOST),
        (UiTheme::MacOsNative, false) => (NATIVE_LIGHT, NATIVE_LIGHT_BOOST),
        (UiTheme::SoftMinimal, true) => (SOFT_DARK, SOFT_DARK_BOOST),
        (UiTheme::SoftMinimal, false) => (SOFT_LIGHT, SOFT_LIGHT_BOOST),
    };
    if !high_contrast {
        return base;
    }
    Spec {
        border: boost.border,
        border_soft: boost.border,
        muted: base.fg,
        accent: boost.accent,
        accent_fg: boost.accent_fg,
        accent_text: boost.accent_text,
        warning_text: boost.warning_text,
        success_text: boost.success_text,
        danger_text: boost.danger_text,
        track: boost.border,
        ..base
    }
}

/// Semantic colours and metrics for the active `(UiTheme, light/dark, Increase Contrast)`.
///
/// Text pairs keep WCAG AA (≥ 4.5:1): `fg`, `muted` and every `*_text` on `bg`, `surface`
/// and `surface_alt`; each `*_text` on its own `*_soft` (status pills). `accent_fg` on `accent` is for glyphs and
/// bold labels (≥ 3:1, ≥ 4.5:1 with Increase Contrast); put body text on `accent_soft` in
/// `accent_text` instead.
#[derive(Clone, Copy)]
pub(super) struct UiPalette {
    /// macOS Native: thick Control Center pills. `false` means Soft Minimal's slim controls.
    pub(super) is_native: bool,
    pub(super) card_radius: f32,

    pub(super) bg: Hsla,
    /// Card background.
    pub(super) surface: Hsla,
    /// Nested rows, hover states and pill backgrounds.
    pub(super) surface_alt: Hsla,
    pub(super) border: Hsla,
    pub(super) border_soft: Hsla,

    pub(super) fg: Hsla,
    pub(super) muted: Hsla,

    pub(super) accent: Hsla,
    pub(super) accent_soft: Hsla,
    pub(super) accent_fg: Hsla,
    pub(super) accent_text: Hsla,

    pub(super) warning: Hsla,
    pub(super) warning_soft: Hsla,
    pub(super) warning_text: Hsla,
    pub(super) success: Hsla,
    pub(super) success_soft: Hsla,
    pub(super) success_text: Hsla,
    pub(super) danger: Hsla,
    pub(super) danger_soft: Hsla,
    pub(super) danger_text: Hsla,
    /// Focus ring.
    pub(super) ring: Hsla,

    /// Slider track (the unfilled part).
    pub(super) track: Hsla,
    /// Slider active fill.
    pub(super) fill: Hsla,
}

impl UiPalette {
    pub(super) fn new(ui_theme: UiTheme, cx: &App) -> Self {
        let is_dark = cx.theme().is_dark();
        let high_contrast = cx
            .try_global::<crate::IncreaseContrast>()
            .is_some_and(|c| c.0);
        let s = spec_for(ui_theme, is_dark, high_contrast);
        let c = |v: u32| -> Hsla { rgb(v).into() };
        let is_native = ui_theme == UiTheme::MacOsNative;
        Self {
            is_native,
            card_radius: if is_native { 12.0 } else { 10.0 },
            bg: c(s.bg),
            surface: c(s.surface),
            surface_alt: c(s.surface_alt),
            border: c(s.border),
            border_soft: c(s.border_soft),
            fg: c(s.fg),
            muted: c(s.muted),
            accent: c(s.accent),
            accent_soft: c(s.accent_soft),
            accent_fg: c(s.accent_fg),
            accent_text: c(s.accent_text),
            warning: c(s.warning),
            warning_soft: c(s.warning_soft),
            warning_text: c(s.warning_text),
            success: c(s.success),
            success_soft: c(s.success_soft),
            success_text: c(s.success_text),
            danger: c(s.danger),
            danger_soft: c(s.danger_soft),
            danger_text: c(s.danger_text),
            ring: if high_contrast { c(s.fg) } else { c(s.accent) },
            track: c(s.track),
            fill: c(s.accent),
        }
    }

    /// The palette for the theme last mirrored into [`ActiveUiTheme`].
    pub(super) fn current(cx: &App) -> Self {
        let ui_theme = cx
            .try_global::<ActiveUiTheme>()
            .map_or(UiTheme::default(), |t| t.0);
        Self::new(ui_theme, cx)
    }
}

pub(super) trait Rigid: Styled + Sized {
    /// Keeps a flex item at its natural size.
    ///
    /// The zero minimum cannot take effect on an item that never shrinks; it only spares the
    /// layout from measuring the item's smallest content on every pass.
    fn rigid(self) -> Self {
        self.flex_shrink_0().min_w_0().min_h_0()
    }
}

impl<E: Styled> Rigid for E {}

pub(super) trait AccessibleControl: StatefulInteractiveElement + Sized {
    /// Exposes a clickable element to VoiceOver and keyboard navigation (Tab + Space/Enter)
    /// without letting a mouse press steal focus from the popover root.
    fn accessible_control(self, role: Role, label: impl Into<SharedString>, ring: Hsla) -> Self {
        self.role(role)
            .aria_label(label)
            .focusable()
            .tab_stop(true)
            .focus_visible(move |s| s.bg(ring.opacity(0.35)))
            .on_any_mouse_down(|_, window, _| window.prevent_default())
    }

    fn accessible_toggle(
        self,
        role: Role,
        label: impl Into<SharedString>,
        on: bool,
        ring: Hsla,
    ) -> Self {
        self.accessible_control(role, label, ring)
            .aria_toggled(if on { Toggled::True } else { Toggled::False })
    }

    /// Exposes visible text to VoiceOver, which skips plain text, as static text reading
    /// `spoken`.
    fn accessible_text(self, spoken: impl Into<SharedString>) -> Self {
        self.role(Role::Label).aria_value(spoken)
    }

    /// Shows `text` and exposes it to VoiceOver as static text reading the same words.
    fn spoken_text(self, text: impl Into<SharedString>) -> Self
    where
        Self: ParentElement,
    {
        let text = text.into();
        self.accessible_text(text.clone()).child(text)
    }

    /// Exposes a section title to VoiceOver as a heading named `spoken`.
    fn accessible_heading(self, spoken: impl Into<SharedString>, level: usize) -> Self {
        self.role(Role::Heading)
            .aria_level(level)
            .aria_label(spoken)
    }

    fn text_tooltip(self, text: impl Into<SharedString>) -> Self {
        let text: SharedString = text.into();
        self.tooltip(move |window, cx| Tooltip::new(text.clone()).build(window, cx))
    }
}

impl<E: StatefulInteractiveElement> AccessibleControl for E {}

/// Colours for selectable chips (EQ presets, segmented choices). A selected chip draws
/// `accent_fg` text on an `accent` fill, which here is the theme's soft accent so body-size
/// labels keep AA contrast.
#[derive(Clone, Copy)]
pub(super) struct ChipColors {
    pub(super) accent: Hsla,
    pub(super) accent_fg: Hsla,
    pub(super) border: Hsla,
    pub(super) fg: Hsla,
    pub(super) ring: Hsla,
}

impl ChipColors {
    pub(super) fn new(cx: &App) -> Self {
        Self::from_palette(&UiPalette::current(cx))
    }

    pub(super) fn from_palette(pal: &UiPalette) -> Self {
        Self {
            accent: pal.accent_soft,
            accent_fg: pal.accent_text,
            border: pal.border,
            fg: pal.fg,
            ring: pal.ring,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const AA: f64 = 4.5;
    const NON_TEXT: f64 = 3.0;

    fn contrast_ratio(a: u32, b: u32) -> f64 {
        let luminance = |c: u32| {
            let lin = |v: u32| {
                let v = f64::from(v) / 255.0;
                if v <= 0.039_28 {
                    v / 12.92
                } else {
                    ((v + 0.055) / 1.055).powf(2.4)
                }
            };
            0.2126 * lin((c >> 16) & 0xff) + 0.7152 * lin((c >> 8) & 0xff) + 0.0722 * lin(c & 0xff)
        };
        let (la, lb) = (luminance(a), luminance(b));
        (la.max(lb) + 0.05) / (la.min(lb) + 0.05)
    }

    fn every_spec() -> Vec<(String, Spec, bool)> {
        let mut out = Vec::new();
        for ui_theme in [UiTheme::MacOsNative, UiTheme::SoftMinimal] {
            for is_dark in [false, true] {
                for high_contrast in [false, true] {
                    out.push((
                        format!("{ui_theme:?} dark={is_dark} hc={high_contrast}"),
                        spec_for(ui_theme, is_dark, high_contrast),
                        high_contrast,
                    ));
                }
            }
        }
        out
    }

    #[track_caller]
    fn assert_contrast(name: &str, pair: &str, fg: u32, bg: u32, min: f64) {
        let ratio = contrast_ratio(fg, bg);
        assert!(
            ratio >= min,
            "{name}: {pair} is {ratio:.2}:1 ({fg:06x} on {bg:06x}), needs {min}:1"
        );
    }

    #[test]
    fn text_colours_meet_wcag_aa_on_every_surface() {
        for (name, s, _) in every_spec() {
            for (text_name, text) in [
                ("fg", s.fg),
                ("muted", s.muted),
                ("accent_text", s.accent_text),
                ("warning_text", s.warning_text),
                ("success_text", s.success_text),
                ("danger_text", s.danger_text),
            ] {
                for (bg_name, bg) in [
                    ("bg", s.bg),
                    ("surface", s.surface),
                    ("surface_alt", s.surface_alt),
                ] {
                    assert_contrast(&name, &format!("{text_name}/{bg_name}"), text, bg, AA);
                }
            }
        }
    }

    #[test]
    fn status_pills_meet_wcag_aa() {
        for (name, s, _) in every_spec() {
            for (tone, text, soft) in [
                ("accent", s.accent_text, s.accent_soft),
                ("warning", s.warning_text, s.warning_soft),
                ("success", s.success_text, s.success_soft),
                ("danger", s.danger_text, s.danger_soft),
            ] {
                assert_contrast(&name, &format!("{tone}_text/{tone}_soft"), text, soft, AA);
            }
        }
    }

    #[test]
    fn accent_fills_stay_visible() {
        for (name, s, high_contrast) in every_spec() {
            let glyph_min = if high_contrast { AA } else { NON_TEXT };
            assert_contrast(&name, "accent_fg/accent", s.accent_fg, s.accent, glyph_min);
            for (bg_name, bg) in [("bg", s.bg), ("surface", s.surface)] {
                assert_contrast(&name, &format!("accent/{bg_name}"), s.accent, bg, NON_TEXT);
            }
        }
    }

    #[test]
    fn increase_contrast_uses_full_strength_secondary_text() {
        for ui_theme in [UiTheme::MacOsNative, UiTheme::SoftMinimal] {
            for is_dark in [false, true] {
                let s = spec_for(ui_theme, is_dark, true);
                assert_eq!(s.muted, s.fg);
            }
        }
    }
}
