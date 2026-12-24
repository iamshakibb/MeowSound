//! Small theme-aware, VoiceOver-labelled building blocks shared by every popover screen.
//!
//! Each helper takes a [`UiPalette`] so one call site renders correctly in macOS Native and
//! Soft Minimal, light or dark, with or without Increase Contrast. Helpers that render a
//! clickable control return `Stateful<Div>` so callers can keep chaining (`.aria_expanded`,
//! `.when(..)`, extra children).

use std::borrow::Cow;

use gpui_kit::component::h_flex;
use gpui_kit::component::slider::Slider;
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    App, AssetSource, Bounds, ClickEvent, Div, ElementId, FontWeight, Hsla,
    InteractiveElement as _, ParentElement as _, Pixels, Role, SharedString, Stateful,
    StatefulInteractiveElement as _, Styled as _, Svg, Window, canvas, div, fill, px, size, svg,
    white,
};

use super::theme::{AccessibleControl as _, Rigid as _, UiPalette};

/// Lucide icons (ISC licence) embedded as SVG text, so they draw without depending on which
/// icons the app's asset source bundles.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum UiIcon {
    Back,
    ChevronRight,
    ChevronDown,
    Pin,
    Settings,
    Power,
    More,
    Mic,
    MicOff,
    Volume,
    VolumeOff,
    Bell,
    Sliders,
    Waveform,
    Zap,
    Sparkles,
    Plus,
    Refresh,
    Close,
    Check,
}

impl UiIcon {
    fn svg(self) -> &'static str {
        macro_rules! lucide {
            ($($body:literal),+ $(,)?) => {
                concat!(
                    r#"<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round">"#,
                    $($body,)+
                    "</svg>"
                )
            };
        }
        match self {
            Self::Back => lucide!(r#"<path d="m15 18-6-6 6-6"/>"#),
            Self::ChevronRight => lucide!(r#"<path d="m9 18 6-6-6-6"/>"#),
            Self::ChevronDown => lucide!(r#"<path d="m6 9 6 6 6-6"/>"#),
            Self::Pin => lucide!(
                r#"<path d="M12 17v5"/>"#,
                r#"<path d="M9 10.76a2 2 0 0 1-1.11 1.79l-1.78.9A2 2 0 0 0 5 15.24V16a1 1 0 0 0 1 1h12a1 1 0 0 0 1-1v-.76a2 2 0 0 0-1.11-1.79l-1.78-.9A2 2 0 0 1 15 10.76V7a1 1 0 0 1 1-1 2 2 0 0 0 0-4H8a2 2 0 0 0 0 4 1 1 0 0 1 1 1z"/>"#,
            ),
            Self::Settings => lucide!(
                r#"<path d="M9.671 4.136a2.34 2.34 0 0 1 4.659 0 2.34 2.34 0 0 0 3.319 1.915 2.34 2.34 0 0 1 2.33 4.033 2.34 2.34 0 0 0 0 3.831 2.34 2.34 0 0 1-2.33 4.033 2.34 2.34 0 0 0-3.319 1.915 2.34 2.34 0 0 1-4.659 0 2.34 2.34 0 0 0-3.32-1.915 2.34 2.34 0 0 1-2.33-4.033 2.34 2.34 0 0 0 0-3.831A2.34 2.34 0 0 1 6.35 6.051a2.34 2.34 0 0 0 3.319-1.915"/>"#,
                r#"<circle cx="12" cy="12" r="3"/>"#,
            ),
            Self::Power => lucide!(
                r#"<path d="M12 2v10"/>"#,
                r#"<path d="M18.4 6.6a9 9 0 1 1-12.77.04"/>"#,
            ),
            Self::More => lucide!(
                r#"<circle cx="12" cy="12" r="1"/>"#,
                r#"<circle cx="19" cy="12" r="1"/>"#,
                r#"<circle cx="5" cy="12" r="1"/>"#,
            ),
            Self::Mic => lucide!(
                r#"<path d="M12 19v3"/>"#,
                r#"<path d="M19 10v2a7 7 0 0 1-14 0v-2"/>"#,
                r#"<rect x="9" y="2" width="6" height="13" rx="3"/>"#,
            ),
            Self::MicOff => lucide!(
                r#"<path d="M12 19v3"/>"#,
                r#"<path d="M15 9.34V5a3 3 0 0 0-5.68-1.33"/>"#,
                r#"<path d="M16.95 16.95A7 7 0 0 1 5 12v-2"/>"#,
                r#"<path d="M18.89 13.23A7 7 0 0 0 19 12v-2"/>"#,
                r#"<path d="m2 2 20 20"/>"#,
                r#"<path d="M9 9v3a3 3 0 0 0 5.12 2.12"/>"#,
            ),
            Self::Volume => lucide!(
                r#"<path d="M11 4.702a.705.705 0 0 0-1.203-.498L6.413 7.587A1.4 1.4 0 0 1 5.416 8H3a1 1 0 0 0-1 1v6a1 1 0 0 0 1 1h2.416a1.4 1.4 0 0 1 .997.413l3.383 3.384A.705.705 0 0 0 11 19.298z"/>"#,
                r#"<path d="M16 9a5 5 0 0 1 0 6"/>"#,
                r#"<path d="M19.364 18.364a9 9 0 0 0 0-12.728"/>"#,
            ),
            Self::VolumeOff => lucide!(
                r#"<path d="M11 4.702a.7.7 0 0 0-1.203-.498L6.413 7.587A1.4 1.4 0 0 1 5.416 8H3a1 1 0 0 0-1 1v6a1 1 0 0 0 1 1h2.416a1.4 1.4 0 0 1 .997.413l3.383 3.384A.7.7 0 0 0 11 19.298z"/>"#,
                r#"<path d="m16.5 14.5 5-5"/>"#,
                r#"<path d="m16.5 9.5 5 5"/>"#,
            ),
            Self::Bell => lucide!(
                r#"<path d="M10.268 21a2 2 0 0 0 3.464 0"/>"#,
                r#"<path d="M3.262 15.326A1 1 0 0 0 4 17h16a1 1 0 0 0 .74-1.673C19.41 13.956 18 12.499 18 8A6 6 0 0 0 6 8c0 4.499-1.411 5.956-2.738 7.326"/>"#,
            ),
            Self::Sliders => lucide!(
                r#"<path d="M10 5H3"/>"#,
                r#"<path d="M12 19H3"/>"#,
                r#"<path d="M14 3v4"/>"#,
                r#"<path d="M16 17v4"/>"#,
                r#"<path d="M21 12h-9"/>"#,
                r#"<path d="M21 19h-5"/>"#,
                r#"<path d="M21 5h-7"/>"#,
                r#"<path d="M8 10v4"/>"#,
                r#"<path d="M8 12H3"/>"#,
            ),
            Self::Waveform => lucide!(
                r#"<path d="M2 10v3"/>"#,
                r#"<path d="M6 6v11"/>"#,
                r#"<path d="M10 3v18"/>"#,
                r#"<path d="M14 8v7"/>"#,
                r#"<path d="M18 5v13"/>"#,
                r#"<path d="M22 10v3"/>"#,
            ),
            Self::Zap => lucide!(
                r#"<path d="M4 14a1 1 0 0 1-.78-1.63l9.9-10.2a.5.5 0 0 1 .86.46l-1.92 6.02A1 1 0 0 0 13 10h7a1 1 0 0 1 .78 1.63l-9.9 10.2a.5.5 0 0 1-.86-.46l1.92-6.02A1 1 0 0 0 11 14z"/>"#,
            ),
            Self::Sparkles => lucide!(
                r#"<path d="M9.937 15.5A2 2 0 0 0 8.5 14.063l-6.135-1.582a.5.5 0 0 1 0-.962L8.5 9.936A2 2 0 0 0 9.937 8.5l1.582-6.135a.5.5 0 0 1 .963 0L14.063 8.5A2 2 0 0 0 15.5 9.937l6.135 1.581a.5.5 0 0 1 0 .964L15.5 14.063a2 2 0 0 0-1.437 1.437l-1.582 6.135a.5.5 0 0 1-.963 0z"/>"#,
                r#"<path d="M20 3v4"/>"#,
                r#"<path d="M22 5h-4"/>"#,
            ),
            Self::Plus => lucide!(r#"<path d="M5 12h14"/>"#, r#"<path d="M12 5v14"/>"#),
            Self::Refresh => lucide!(
                r#"<path d="M3 12a9 9 0 0 1 9-9 9.75 9.75 0 0 1 6.74 2.74L21 8"/>"#,
                r#"<path d="M21 3v5h-5"/>"#,
                r#"<path d="M21 12a9 9 0 0 1-9 9 9.75 9.75 0 0 1-6.74-2.74L3 16"/>"#,
                r#"<path d="M8 16H3v5"/>"#,
            ),
            Self::Close => lucide!(r#"<path d="M18 6 6 18"/>"#, r#"<path d="m6 6 12 12"/>"#),
            Self::Check => lucide!(r#"<path d="M20 6 9 17l-5-5"/>"#),
        }
    }

    /// The icon at `size` px in `color`.
    pub(super) fn render(self, size: f32, color: Hsla) -> Svg {
        // The SVG text doubles as the asset path [`AppAssets`] resolves, so a frame neither
        // copies nor hashes it into a new key.
        svg()
            .path(SharedString::new_static(self.svg()))
            .rigid()
            .size(px(size))
            .text_color(color)
    }
}

/// Serves [`UiIcon`]s, then the icons gpui-component widgets draw.
pub struct AppAssets;

impl AssetSource for AppAssets {
    fn load(&self, path: &str) -> gpui_kit::Result<Option<Cow<'static, [u8]>>> {
        if path.starts_with("<svg") {
            return Ok(Some(Cow::Owned(path.as_bytes().to_vec())));
        }
        gpui_kit::assets::Assets.load(path)
    }

    fn list(&self, path: &str) -> gpui_kit::Result<Vec<SharedString>> {
        gpui_kit::assets::Assets.list(path)
    }
}

/// Colour family of a [`render_status_pill`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(super) enum PillTone {
    #[default]
    Neutral,
    Accent,
    Warning,
    Success,
    Danger,
}

impl PillTone {
    /// `(background, text, dot)` colours; every text colour keeps AA on its background.
    fn colors(self, pal: &UiPalette) -> (Hsla, Hsla, Hsla) {
        match self {
            Self::Neutral => (pal.surface_alt, pal.muted, pal.muted),
            Self::Accent => (pal.accent_soft, pal.accent_text, pal.accent),
            Self::Warning => (pal.warning_soft, pal.warning_text, pal.warning),
            Self::Success => (pal.success_soft, pal.success_text, pal.success),
            Self::Danger => (pal.danger_soft, pal.danger_text, pal.danger),
        }
    }
}

type ClickHandler = dyn Fn(&ClickEvent, &mut Window, &mut App) + 'static;

/// 26×26 rounded icon button with a VoiceOver label, hover tooltip and keyboard focus ring.
/// `active` draws it pressed (accent tint) and reports it toggled on to VoiceOver.
pub(super) fn render_icon_button(
    id: impl Into<ElementId>,
    icon: UiIcon,
    a11y_label: impl Into<SharedString>,
    tooltip: impl Into<SharedString>,
    active: bool,
    pal: &UiPalette,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> Stateful<Div> {
    let on_click: Box<ClickHandler> = Box::new(on_click);
    let hover_bg = pal.surface_alt;
    let (bg, fg) = if active {
        (pal.accent_soft, pal.accent_text)
    } else {
        (gpui_kit::transparent_black(), pal.muted)
    };
    div()
        .id(id.into())
        .accessible_toggle(Role::Button, a11y_label, active, pal.ring)
        .text_tooltip(tooltip)
        .size(px(26.0))
        .p(px(5.5))
        .rigid()
        .rounded(px(if pal.is_native { 7.0 } else { 6.0 }))
        .bg(bg)
        .cursor_pointer()
        .when(!active, |el| el.hover(move |s| s.bg(hover_bg)))
        .child(icon.render(15.0, fg))
        .on_click(move |ev, window, cx| on_click(ev, window, cx))
}

/// Card container: `surface` fill, 1px `border`, theme corner radius.
///
/// Children stack as plain blocks and bring their own top margin: a flex column with a gap looks
/// the same but measures every child twice per frame.
pub(super) fn render_card(pal: &UiPalette) -> Div {
    div()
        .rigid()
        .bg(pal.surface)
        .border_1()
        .border_color(pal.border)
        .rounded(px(pal.card_radius))
}

fn pill_base(text: &SharedString, bg: Hsla, fg: Hsla) -> Stateful<Div> {
    div()
        .id(ElementId::Name(format!("pill-{text}").into()))
        .accessible_text(text.clone())
        .rigid()
        .px_2()
        .py(px(2.0))
        .rounded_full()
        .bg(bg)
        .text_size(px(11.0))
        .font_weight(FontWeight::MEDIUM)
        .text_color(fg)
}

/// Compact rounded status pill (`Neutral`, `Accent`, `Warning`, `Success`, `Danger`), read by
/// VoiceOver as static text.
pub(super) fn render_status_pill(
    text: impl Into<SharedString>,
    tone: PillTone,
    pal: &UiPalette,
) -> Stateful<Div> {
    let text = text.into();
    let (bg, fg, _) = tone.colors(pal);
    pill_base(&text, bg, fg).child(text)
}

/// Compact 20×20 circular icon badge with a hover tooltip for inline app-row indicators
/// (mixing, boost, voice denoise). VoiceOver reads these via the app name's folded spoken label.
pub(super) fn render_icon_badge(
    id: impl Into<ElementId>,
    icon: UiIcon,
    tone: PillTone,
    tooltip: impl Into<SharedString>,
    pal: &UiPalette,
) -> Stateful<Div> {
    let (bg, fg, _) = tone.colors(pal);
    div()
        .id(id.into())
        .text_tooltip(tooltip)
        .size(px(20.0))
        .p(px(4.5))
        .rigid()
        .rounded_full()
        .bg(bg)
        .child(icon.render(11.0, fg))
}

/// [`render_status_pill`] with a leading live-status dot.
pub(super) fn render_status_pill_with_dot(
    text: impl Into<SharedString>,
    tone: PillTone,
    pal: &UiPalette,
) -> Stateful<Div> {
    let text = text.into();
    let (bg, fg, dot) = tone.colors(pal);
    pill_base(&text, bg, fg)
        .flex()
        .items_center()
        .gap_1()
        .child(div().size(px(6.0)).rounded_full().bg(dot))
        .child(text)
}

/// Uppercase muted section label exposed to VoiceOver as a heading named `spoken_heading`.
pub(super) fn render_section_header(
    id: impl Into<ElementId>,
    spoken_heading: impl Into<SharedString>,
    level: usize,
    label: &str,
    pal: &UiPalette,
) -> Stateful<Div> {
    div()
        .id(id.into())
        .accessible_heading(spoken_heading, level)
        .text_size(px(10.5))
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(pal.muted)
        .child(label.to_uppercase())
}

pub(super) const MUTE_CIRCLE_SIZE: f32 = 24.0;

/// 24×24 circular mute toggle showing a speaker (or mic with `is_mic`) glyph, struck through
/// and danger-tinted while `muted`.
pub(super) fn render_mute_circle(
    id: impl Into<ElementId>,
    muted: bool,
    is_mic: bool,
    a11y_label: impl Into<SharedString>,
    pal: &UiPalette,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> Stateful<Div> {
    let on_click: Box<ClickHandler> = Box::new(on_click);
    let icon = match (is_mic, muted) {
        (true, true) => UiIcon::MicOff,
        (true, false) => UiIcon::Mic,
        (false, true) => UiIcon::VolumeOff,
        (false, false) => UiIcon::Volume,
    };
    let (bg, fg) = if muted {
        (pal.danger_soft, pal.danger_text)
    } else {
        (pal.surface_alt, pal.fg)
    };
    let hover_border = pal.border;
    div()
        .id(id.into())
        .accessible_toggle(Role::Button, a11y_label, muted, pal.ring)
        .size(px(MUTE_CIRCLE_SIZE))
        .p(px(4.5))
        .rigid()
        .rounded_full()
        .border_1()
        .border_color(gpui_kit::transparent_black())
        .bg(bg)
        .cursor_pointer()
        .hover(move |s| s.border_color(hover_border))
        .child(icon.render(13.0, fg))
        .on_click(move |ev, window, cx| on_click(ev, window, cx))
}

/// Gives a `Slider` the active theme's look while keeping its own drag, keyboard and
/// VoiceOver handling.
///
/// `pct_0_to_100` is the thumb's position along the track (for a split-scale boost slider,
/// its position over the whole track, not the gain). `is_boosted` paints the fill in the
/// boost/warning colour.
///
/// macOS Native draws a thick Control Center pill whose fill runs under a white thumb; Soft
/// Minimal keeps the slim tinted track with a circular thumb.
pub(super) fn render_themed_slider_wrap(
    slider: Slider,
    pct_0_to_100: f32,
    is_boosted: bool,
    pal: &UiPalette,
) -> Div {
    // The slider places the thumb's centre at `frac` of its own width; the native fill ends
    // there and its rounded cap extends `PAD` past it so the thumb sits inside the fill.
    const PAD: f32 = 9.0;
    // The slider takes the width it is given, so its smallest content need not be measured.
    let slider = slider.min_w_0();
    let row = h_flex().flex_1().min_w_0();
    let fill = if is_boosted { pal.warning } else { pal.fill };
    if !pal.is_native {
        return row
            .h(px(20.0))
            .items_center()
            .child(slider.bg(fill).text_color(white()));
    }
    let frac = if pct_0_to_100.is_finite() {
        (pct_0_to_100 / 100.0).clamp(0.0, 1.0)
    } else {
        0.0
    };
    row.relative()
        .h(px(22.0))
        .px(px(PAD))
        .rounded_full()
        .bg(pal.track)
        .child(
            canvas(
                |_, _, _| {},
                move |pill, (), window, _| {
                    let width = px(PAD * 2.0) + (pill.size.width - px(PAD * 2.0)) * frac;
                    let bounds = Bounds::new(pill.origin, size(width, pill.size.height));
                    paint_pill(bounds, fill, window);
                },
            )
            .absolute()
            .inset_0(),
        )
        .child(slider.bg(gpui_kit::transparent_black()).text_color(white()))
}

/// Fills `bounds` with fully rounded ends.
pub(super) fn paint_pill(bounds: Bounds<Pixels>, color: Hsla, window: &mut Window) {
    let radius = bounds.size.width.min(bounds.size.height) / 2.0;
    window.paint_quad(fill(bounds, color).corner_radii(radius));
}

/// Compact bottom status bar with muted text on each side.
pub(super) fn render_footer(
    left_text: impl Into<SharedString>,
    right_text: impl Into<SharedString>,
    pal: &UiPalette,
) -> Div {
    h_flex()
        .rigid()
        .items_center()
        .justify_between()
        .gap_2()
        .border_t_1()
        .border_color(pal.border_soft)
        .px_3p5()
        .py_2()
        .text_size(px(11.0))
        .text_color(pal.muted)
        .child(
            div()
                .id("footer-left")
                .min_w_0()
                .truncate()
                .spoken_text(left_text),
        )
        .child(div().id("footer-right").rigid().spoken_text(right_text))
}
