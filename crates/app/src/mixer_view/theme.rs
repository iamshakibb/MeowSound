use gpui_kit::component::ActiveTheme as _;
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::{
    App, Hsla, ParentElement, Role, SharedString, StatefulInteractiveElement, Styled as _, Toggled,
    rgb,
};

const STATUS_TEXT: u32 = 0x0a_0a_0a;
const LIGHT_MUTED_TEXT: u32 = 0x52_52_52;
const LIGHT_WARNING_TEXT: u32 = 0x85_4d_0e;
const LIGHT_DANGER_TEXT: u32 = 0xb9_1c_1c;
const HIGH_CONTRAST_LIGHT_WARNING_TEXT: u32 = 0x71_3f_12;
const HIGH_CONTRAST_LIGHT_DANGER_TEXT: u32 = 0x99_1b_1b;
const HIGH_CONTRAST_DARK_WARNING_TEXT: u32 = 0xfd_e0_47;
const HIGH_CONTRAST_DARK_DANGER_TEXT: u32 = 0xfc_a5_a5;

/// Text colours that keep WCAG AA (≥ 4.5:1) contrast on the popover's background and
/// secondary surfaces in both light and dark themes.
#[derive(Clone, Copy)]
pub(super) struct Palette {
    pub(super) muted: Hsla,
    pub(super) warning_text: Hsla,
    pub(super) danger_text: Hsla,
    pub(super) on_status: Hsla,
    pub(super) ring: Hsla,
}

impl Palette {
    pub(super) fn new(cx: &App) -> Self {
        let theme = cx.theme();
        let on_status: Hsla = rgb(STATUS_TEXT).into();
        if cx
            .try_global::<crate::IncreaseContrast>()
            .is_some_and(|c| c.0)
        {
            let (warning, danger) = if theme.is_dark() {
                (
                    HIGH_CONTRAST_DARK_WARNING_TEXT,
                    HIGH_CONTRAST_DARK_DANGER_TEXT,
                )
            } else {
                (
                    HIGH_CONTRAST_LIGHT_WARNING_TEXT,
                    HIGH_CONTRAST_LIGHT_DANGER_TEXT,
                )
            };
            return Self {
                muted: theme.foreground,
                warning_text: rgb(warning).into(),
                danger_text: rgb(danger).into(),
                on_status,
                ring: theme.foreground,
            };
        }
        if theme.is_dark() {
            Self {
                muted: theme.muted_foreground,
                warning_text: theme.warning,
                danger_text: theme.danger,
                on_status,
                ring: theme.ring,
            }
        } else {
            Self {
                muted: rgb(LIGHT_MUTED_TEXT).into(),
                warning_text: rgb(LIGHT_WARNING_TEXT).into(),
                danger_text: rgb(LIGHT_DANGER_TEXT).into(),
                on_status,
                ring: theme.ring,
            }
        }
    }
}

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
        let theme = cx.theme();
        Self {
            accent: theme.accent,
            accent_fg: theme.accent_foreground,
            border: theme.border,
            fg: theme.foreground,
            ring: theme.ring,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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

    #[test]
    fn light_theme_text_colours_meet_wcag_aa() {
        const WHITE: u32 = 0xff_ff_ff;
        const SECONDARY: u32 = 0xe5_e5_e5;
        const WARNING_BG: u32 = 0xea_b3_08;
        const SUCCESS_BG: u32 = 0x22_c5_5e;
        const DANGER_BG: u32 = 0xef_44_44;
        for text in [LIGHT_MUTED_TEXT, LIGHT_WARNING_TEXT, LIGHT_DANGER_TEXT] {
            assert!(contrast_ratio(text, WHITE) >= 4.5);
            assert!(contrast_ratio(text, SECONDARY) >= 4.5);
        }
        for badge in [WARNING_BG, SUCCESS_BG, DANGER_BG] {
            assert!(contrast_ratio(STATUS_TEXT, badge) >= 4.5);
        }
    }
}
