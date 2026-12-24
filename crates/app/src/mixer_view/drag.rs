use gpui_kit::component::slider::{SliderEvent, SliderState, SliderValue};
use gpui_kit::{Context, Entity, Subscription, Window};
use meow_sound_engine::EngineCommand;

use super::MeowSoundView;

/// A slider gesture that completed after the last frame was drawn.
pub(super) struct HeldStep {
    slider: Entity<SliderState>,
    hold: Hold,
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct Hold {
    value: SliderValue,
    /// The slider moved past `value` before the next frame and must go back to it.
    revert: bool,
}

/// Whether to drop `ev`, updating `held` (or returning a new hold to record), and the value to
/// put the slider back to now. `from_input` marks an event caused by a key or mouse button:
/// those always apply, since only an assistive technology's Increment and Decrement repeat
/// until the next frame.
fn hold_step(
    held: Option<&mut Hold>,
    ev: &SliderEvent,
    from_input: bool,
) -> (bool, Option<Hold>, Option<SliderValue>) {
    match (ev, held) {
        (SliderEvent::Change(_), Some(held)) if !from_input => {
            held.revert = true;
            (true, None, Some(held.value))
        }
        (SliderEvent::Release(_), Some(held)) if !from_input => (held.revert, None, None),
        (SliderEvent::Change(value) | SliderEvent::Release(value), Some(held)) => {
            *held = Hold {
                value: *value,
                revert: false,
            };
            (false, None, None)
        }
        (SliderEvent::Release(value), None) => (
            false,
            Some(Hold {
                value: *value,
                revert: false,
            }),
            None,
        ),
        (SliderEvent::Change(_), None) => (false, None, None),
    }
}

/// Identifies the slider that owns the in-progress drag gesture.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum DragKey {
    SysOut,
    SysIn,
    SysAlert,
    AppVolume(String),
    AppEqBand(usize),
    DeviceEqBand(usize),
    Balance(String),
    Denoise(String),
    AuParam { slot: u64, param: u32 },
}

impl DragKey {
    pub(super) fn is_app_drawer(&self) -> bool {
        matches!(
            self,
            Self::AppEqBand(_) | Self::Balance(_) | Self::AuParam { .. } | Self::Denoise(_)
        )
    }
}

impl MeowSoundView {
    /// Ends any in-progress slider drag cleanly using the gesture's recorded owner key so
    /// switching screens, replacing a drawer, or hiding never leaves a stale engine hold.
    pub(super) fn cancel_active_drag(&mut self) -> bool {
        let Some(drag_key) = self.dragging_slider.take() else {
            return false;
        };
        self.cancelled_drag_key = Some(drag_key.clone());
        let cmd = match drag_key {
            DragKey::Balance(app_key) => EngineCommand::EndAppBalanceDrag { app_key },
            DragKey::Denoise(app_key) => EngineCommand::EndAppDenoiseDrag { app_key },
            DragKey::AppVolume(app_key) => EngineCommand::EndAppVolumeDrag { app_key },
            DragKey::SysOut
            | DragKey::SysIn
            | DragKey::SysAlert
            | DragKey::AppEqBand(_)
            | DragKey::DeviceEqBand(_)
            | DragKey::AuParam { .. } => EngineCommand::FlushConfig,
        };
        self.engine.send(cmd);
        true
    }

    pub(super) fn cancel_drag_if(&mut self, pred: impl FnOnce(&DragKey) -> bool) {
        if self.dragging_slider.as_ref().is_some_and(pred) {
            self.cancel_active_drag();
        }
    }

    /// Claims the drag for `key` on a `Change` event of a gesture that holds an engine-side
    /// drag. Returns `false` when the event belongs to a gesture that was already cancelled.
    pub(super) fn begin_owned_drag(&mut self, key: &DragKey) -> bool {
        if self.cancelled_drag_key.as_ref() == Some(key) {
            return false;
        }
        if self.dragging_slider.as_ref().is_some_and(|cur| cur != key) {
            self.cancel_active_drag();
        }
        self.cancelled_drag_key = None;
        self.dragging_slider = Some(key.clone());
        true
    }

    /// Releases the drag for `key` on a `Release` event. Returns `false` when the release
    /// belongs to a cancelled gesture or a gesture this slider does not own.
    pub(super) fn end_owned_drag(&mut self, key: &DragKey) -> bool {
        if self.cancelled_drag_key.as_ref() == Some(key) {
            self.cancelled_drag_key = None;
            return false;
        }
        if self.dragging_slider.as_ref() != Some(key) {
            return false;
        }
        self.dragging_slider = None;
        true
    }

    pub(super) fn end_simple_drag(&mut self, key: &DragKey) {
        if self.dragging_slider.as_ref() == Some(key) {
            self.dragging_slider = None;
        }
    }

    /// Subscribes `on_event` to `slider`, dropping the changes an assistive technology makes
    /// after a completed step until the next frame is drawn.
    ///
    /// GPUI runs an accessibility Increment or Decrement after the platform call returns and
    /// publishes the new value only when it draws the next frame. VoiceOver repeats the action
    /// until it reads a new value, so one VO-Right would otherwise run the slider to its end.
    /// GPUI moves the thumb before emitting, so a dropped change is also put straight back.
    /// Keyboard and pointer input is never dropped; see [`Self::note_input`].
    pub(super) fn subscribe_slider(
        slider: &Entity<SliderState>,
        cx: &mut Context<Self>,
        mut on_event: impl FnMut(&mut Self, &SliderEvent) + 'static,
    ) -> Subscription {
        Self::subscribe_slider_cx(slider, cx, move |this, ev, _| on_event(this, ev))
    }

    /// [`Self::subscribe_slider`] for a handler that needs the view's context.
    pub(super) fn subscribe_slider_cx(
        slider: &Entity<SliderState>,
        cx: &mut Context<Self>,
        mut on_event: impl FnMut(&mut Self, &SliderEvent, &mut Context<Self>) + 'static,
    ) -> Subscription {
        let events = cx.subscribe(slider, move |this, slider, ev: &SliderEvent, cx| {
            if !this.hold_slider_step(&slider, ev, cx) {
                on_event(this, ev, cx);
            }
        });
        // A slider is drawn by this view and is no view itself, so a cached mixer would not
        // show its new value.
        let changes = cx.observe(slider, |_, _, cx| cx.notify());
        Subscription::join(events, changes)
    }

    /// Records a key or mouse button event reaching the popover. Its slider events are
    /// delivered after the dispatch returns, while accessibility actions never pass here.
    pub(super) fn note_input(&mut self) {
        self.input_in_flight = true;
    }

    /// Returns `true` for an event to drop: an accessibility change to a slider whose last step
    /// the next frame has yet to draw, or the release that ends such a change.
    fn hold_slider_step(
        &mut self,
        slider: &Entity<SliderState>,
        ev: &SliderEvent,
        cx: &mut Context<Self>,
    ) -> bool {
        let from_input = self.input_in_flight;
        if matches!(ev, SliderEvent::Release(_)) {
            self.input_in_flight = false;
        }
        let held = self
            .held_steps
            .iter_mut()
            .find(|held| held.slider.entity_id() == slider.entity_id());
        let (drop, new_hold, put_back) = hold_step(held.map(|held| &mut held.hold), ev, from_input);
        if let Some(hold) = new_hold {
            self.held_steps.push(HeldStep {
                slider: slider.clone(),
                hold,
            });
        }
        if let Some(value) = put_back {
            // Without a window the next render puts it back instead.
            let _ = self.window.update(cx, |_, window, cx| {
                slider.update(cx, |s, cx| s.set_value(value, window, cx));
            });
        }
        drop
    }

    /// Accepts slider steps again once the frame being rendered shows the held ones, first
    /// putting back any slider a dropped change could not put back when it arrived.
    pub(super) fn release_held_steps(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.input_in_flight = false;
        for held in std::mem::take(&mut self.held_steps) {
            if held.hold.revert {
                held.slider
                    .update(cx, |s, cx| s.set_value(held.hold.value, window, cx));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Feeds `events` (`(event, from_input)`) through one slider's hold, as within one frame,
    /// returning which were applied and the value the next frame reverts to, if any.
    fn run(events: &[(SliderEvent, bool)]) -> (Vec<bool>, Option<SliderValue>) {
        let mut held: Option<Hold> = None;
        let applied = events
            .iter()
            .map(|(ev, from_input)| {
                let (drop, new_hold, _) = hold_step(held.as_mut(), ev, *from_input);
                if new_hold.is_some() {
                    held = new_hold;
                }
                !drop
            })
            .collect();
        (applied, held.filter(|h| h.revert).map(|h| h.value))
    }

    /// Completed steps (`(value, from_input)`), each a `Change` then a `Release`.
    fn steps(steps: &[(f32, bool)]) -> Vec<(SliderEvent, bool)> {
        steps
            .iter()
            .flat_map(|&(value, from_input)| {
                [
                    (SliderEvent::Change(SliderValue::Single(value)), from_input),
                    (SliderEvent::Release(SliderValue::Single(value)), from_input),
                ]
            })
            .collect()
    }

    fn pointer(value: f32) -> (SliderEvent, bool) {
        (SliderEvent::Change(SliderValue::Single(value)), true)
    }

    #[test]
    fn voiceover_repeats_apply_once_per_frame() {
        let events = steps(&[(51.0, false), (52.0, false), (53.0, false)]);
        let (applied, revert) = run(&events);
        assert_eq!(applied, [true, true, false, false, false, false]);
        assert_eq!(revert, Some(SliderValue::Single(51.0)));
    }

    /// The live WhatsApp volume slider (`0..=200`, step 1) at 39: one VO-Right whose Increment
    /// VoiceOver repeats 159 more times before the next frame, then a Right Arrow. GPUI moves
    /// the thumb on every repeat before the hold sees it, so each repeat starts from wherever
    /// the last one left the thumb.
    #[test]
    fn voiceover_repeats_never_carry_the_slider_past_its_step() {
        let mut thumb = 39.0_f32;
        let mut held: Option<Hold> = None;
        let mut applied = Vec::new();
        let mut step = |delta: f32, from_input: bool, thumb: &mut f32| {
            *thumb = (*thumb + delta).clamp(0.0, 200.0);
            for ev in [
                SliderEvent::Change(SliderValue::Single(*thumb)),
                SliderEvent::Release(SliderValue::Single(*thumb)),
            ] {
                let (drop, new_hold, put_back) = hold_step(held.as_mut(), &ev, from_input);
                if new_hold.is_some() {
                    held = new_hold;
                }
                if let Some(value) = put_back {
                    *thumb = value.end();
                }
                if !drop {
                    applied.push(*thumb);
                }
            }
        };
        for _ in 0..160 {
            step(1.0, false, &mut thumb);
        }
        // What a draw publishes and VoiceOver reads before the frame's render runs.
        assert_eq!(thumb, 40.0);
        step(1.0, true, &mut thumb);
        assert_eq!(thumb, 41.0);
        assert_eq!(applied, [40.0, 40.0, 41.0, 41.0]);
    }

    #[test]
    fn keys_before_a_frame_all_apply() {
        // Right Arrow then End.
        let events = steps(&[(51.0, true), (100.0, true)]);
        assert_eq!(run(&events), (vec![true; 4], None));
    }

    #[test]
    fn a_pointer_drag_after_a_step_is_never_dropped_or_reverted() {
        for from_input in [true, false] {
            let mut events = steps(&[(51.0, from_input)]);
            events.extend([pointer(80.0), pointer(85.0)]);
            assert_eq!(run(&events), (vec![true; 4], None), "{from_input}");
        }
        // A VoiceOver repeat dropped before the pointer moved does not pull the thumb back.
        let mut events = steps(&[(51.0, false), (52.0, false)]);
        events.push(pointer(80.0));
        let (applied, revert) = run(&events);
        assert_eq!(applied, [true, true, false, false, true]);
        assert_eq!(revert, None);
    }
}
