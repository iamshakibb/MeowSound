//! App level meters, painted over the mixer by their own view.
//!
//! Levels move up to 15 times a second while the rest of the popover stands still, so
//! [`PopoverView`] replays the mixer's last frame and only the bars are painted again.

use gpui_kit::{
    App, Bounds, ContentMask, Context, Div, Entity, FontWeight, Hsla, IntoElement,
    ParentElement as _, Pixels, Render, SharedString, StyleRefinement, Styled as _, TextAlign,
    TextRun, Window, canvas, div, point, px, size,
};
use meow_sound_engine::AppMixerRow;

use super::MeowSoundView;
use super::theme::UiPalette;
use super::widgets::paint_pill;

const CLIP_LABEL: &str = "CLIP";
const CLIP_FONT_SIZE: Pixels = px(9.0);
const CLIP_LINE_HEIGHT: Pixels = px(10.0);
/// Space the row keeps free to the right of the bar for [`CLIP_LABEL`].
const CLIP_WIDTH: Pixels = px(24.0);
const CLIP_GAP: Pixels = px(6.0);
const BAR_HEIGHT: Pixels = px(3.0);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LevelTone {
    Normal,
    Hot,
    Clipping,
}

impl LevelTone {
    fn of(peak: f32) -> Self {
        if is_clipping(peak) {
            Self::Clipping
        } else if peak > 0.65 {
            Self::Hot
        } else {
            Self::Normal
        }
    }

    fn color(self, pal: &UiPalette) -> Hsla {
        match self {
            Self::Normal => pal.success,
            Self::Hot => pal.warning,
            Self::Clipping => pal.danger,
        }
    }
}

pub(super) fn is_clipping(peak: f32) -> bool {
    peak > 0.85
}

/// The level a row's meter shows, `0.0..=1.0`.
pub(super) fn row_peak(row: &AppMixerRow) -> f32 {
    row.vu.mono_peak().clamp(0.0, 1.0)
}

/// Filled length of a bar `track` wide, in steps of one Retina pixel so a level change too small
/// to see is not painted.
fn fill_width(track: Pixels, peak: f32) -> Pixels {
    (track * peak * 2.0).round() / 2.0
}

/// Where the mixer laid out one row's bar, and the level painted there.
struct MeterSlot {
    app_key: String,
    track: Bounds<Pixels>,
    /// Visible part of the scrolled app list.
    mask: ContentMask<Pixels>,
    peak: f32,
}

/// The filled part of every app's level bar.
#[derive(Default)]
pub struct LevelMeters {
    slots: Vec<MeterSlot>,
}

impl LevelMeters {
    /// Forgets every bar; the mixer lays them out again in the frame it is about to draw.
    pub(super) fn begin_layout(&mut self) {
        self.slots.clear();
    }

    /// Takes over the levels in `rows` and repaints when a bar would look different.
    pub(super) fn set_levels(&mut self, rows: &[AppMixerRow], cx: &mut Context<Self>) {
        let mut changed = false;
        for row in rows {
            changed |= self.update_peak(&row.info.app_key, row_peak(row));
        }
        if changed {
            cx.notify();
        }
    }

    fn update_peak(&mut self, app_key: &str, peak: f32) -> bool {
        let Some(slot) = self.slots.iter_mut().find(|s| s.app_key == app_key) else {
            return false;
        };
        let width = slot.track.size.width;
        let changed = fill_width(width, peak) != fill_width(width, slot.peak)
            || LevelTone::of(peak) != LevelTone::of(slot.peak);
        if changed {
            slot.peak = peak;
        }
        // A bar scrolled out of the list shows nothing.
        changed && slot.track.intersects(&slot.mask.bounds)
    }

    fn paint(&self, window: &mut Window, cx: &mut App) {
        let pal = UiPalette::current(cx);
        for slot in &self.slots {
            window.with_content_mask(Some(slot.mask), |window| {
                let tone = LevelTone::of(slot.peak);
                let bar = size(
                    fill_width(slot.track.size.width, slot.peak),
                    slot.track.size.height,
                );
                let filled = Bounds::new(slot.track.origin, bar);
                paint_pill(filled, tone.color(&pal), window);
                if tone == LevelTone::Clipping {
                    paint_clip_label(slot.track, pal.danger_text, window, cx);
                }
            });
        }
    }
}

fn paint_clip_label(track: Bounds<Pixels>, color: Hsla, window: &mut Window, cx: &mut App) {
    let mut font = window.text_style().font();
    font.weight = FontWeight::BOLD;
    let run = TextRun {
        len: CLIP_LABEL.len(),
        font,
        color,
        background_color: None,
        underline: None,
        strikethrough: None,
    };
    let label = window.text_system().shape_line(
        SharedString::new_static(CLIP_LABEL),
        CLIP_FONT_SIZE,
        &[run],
        None,
    );
    let origin = point(
        track.right() + CLIP_GAP + CLIP_WIDTH - label.width,
        track.center().y - CLIP_LINE_HEIGHT / 2.0,
    );
    if let Err(err) = label.paint(origin, CLIP_LINE_HEIGHT, TextAlign::Left, None, window, cx) {
        tracing::debug!(error = %err, "Could not paint the clip label");
    }
}

impl Render for LevelMeters {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let meters = cx.entity();
        canvas(
            |_, _, _| {},
            move |_, (), window, cx| {
                // Taken out so painting can borrow `cx`; nothing else reads it meanwhile.
                let taken = meters.update(cx, |m, _| std::mem::take(m));
                taken.paint(window, cx);
                meters.update(cx, |m, _| *m = taken);
            },
        )
        .absolute()
        .inset_0()
    }
}

/// An empty bar for `row` that tells `meters` where to paint its level.
pub(super) fn level_bar(meters: &Entity<LevelMeters>, row: &AppMixerRow, pal: &UiPalette) -> Div {
    let meters = meters.clone();
    let app_key = row.info.app_key.clone();
    let peak = row_peak(row);
    let track_color = pal.track;
    div().h(BAR_HEIGHT).pr(CLIP_GAP + CLIP_WIDTH).child(
        canvas(
            move |track, window, cx| {
                let mask = window.content_mask();
                meters.update(cx, |m, _| {
                    m.slots.push(MeterSlot {
                        app_key,
                        track,
                        mask,
                        peak,
                    });
                });
            },
            move |track, (), window, _| {
                paint_pill(track, track_color, window);
            },
        )
        .size_full(),
    )
}

/// Window root: the mixer, with the level meters on top.
pub struct PopoverView {
    pub mixer: Entity<MeowSoundView>,
}

impl Render for PopoverView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let meters = self.mixer.read(cx).meters.clone();
        // A replayed view adds nothing to the accessibility tree, so while an app
        // such as VoiceOver reads it, the mixer draws in full and its meters report their level.
        let mixer = if window.is_a11y_active() {
            self.mixer.clone().into_any_element()
        } else {
            self.mixer
                .clone()
                .cached(StyleRefinement::default().size_full())
                .into_any_element()
        };
        div().relative().size_full().child(mixer).child(meters)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn slot(track_width: f32, peak: f32) -> MeterSlot {
        let track = Bounds::new(point(px(0.0), px(0.0)), size(px(track_width), BAR_HEIGHT));
        MeterSlot {
            app_key: "app".into(),
            track,
            mask: ContentMask { bounds: track },
            peak,
        }
    }

    #[test]
    fn tone_follows_the_level_thresholds() {
        assert_eq!(LevelTone::of(0.0), LevelTone::Normal);
        assert!(!is_clipping(0.85));
        assert!(is_clipping(0.86));
        assert_eq!(LevelTone::of(0.86), LevelTone::Clipping);
    }

    #[test]
    fn only_a_visible_level_change_repaints() {
        let mut meters = LevelMeters {
            slots: vec![slot(200.0, 0.5)],
        };
        assert!(!meters.update_peak("app", 0.5009), "less than a pixel");
        assert!(!meters.update_peak("other", 0.9), "no bar for this app");
        assert!(meters.update_peak("app", 0.6));
        assert!(!meters.update_peak("app", 0.6), "already shown");
        assert_eq!(fill_width(px(200.0), 0.6), px(120.0));

        meters.slots[0].mask.bounds.origin.y = px(50.0);
        assert!(!meters.update_peak("app", 0.9), "scrolled out of the list");
    }
}
