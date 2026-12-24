use std::collections::HashSet;

use gpui_kit::component::button::{Button, ButtonCustomVariant, ButtonVariants};
use gpui_kit::component::input::Input;
use gpui_kit::component::{Disableable as _, Sizable as _, h_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    Context, Div, InteractiveElement, ParentElement as _, Role, SharedString, Stateful,
    StatefulInteractiveElement, Styled as _, div, px,
};
use meow_sound_engine::config::MAX_OUTPUT_GROUPS;
use meow_sound_engine::{EngineCommand, OutputGroupConfig, OutputGroupStatus};
use meow_sound_hal::AudioDeviceInfo;

use super::theme::{AccessibleControl, Rigid as _, UiPalette};
use super::widgets::{PillTone, UiIcon, render_card, render_status_pill};
use super::{ENGINE_BUSY_MSG, MeowSoundView, PendingConfirm};

pub(super) struct GroupEditorState {
    /// Existing group ID when editing, or `None` when creating a new group.
    pub(super) editing_id: Option<String>,
    pub(super) selected_uids: Vec<String>,
    pub(super) save_error: Option<String>,
}

impl MeowSoundView {
    pub(super) fn output_group_limit_reached(&self, editing_id: Option<&str>) -> bool {
        let groups = &self.snapshot.config.output_groups;
        groups.len() >= MAX_OUTPUT_GROUPS
            && editing_id.is_none_or(|id| !groups.iter().any(|g| g.id == id))
    }

    pub(super) fn eligible_group_members(&self) -> Vec<AudioDeviceInfo> {
        self.snapshot
            .devices
            .iter()
            .filter(|d| d.is_eligible_group_member())
            .cloned()
            .collect()
    }

    pub(super) fn render_output_group_row(
        &self,
        group: &OutputGroupStatus,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let pal = UiPalette::current(cx);
        let confirm_variant = ButtonCustomVariant::new(cx)
            .color(pal.danger_soft)
            .foreground(pal.danger_text)
            .hover(pal.danger_soft)
            .active(pal.danger_soft);
        let delete_pending = matches!(
            &self.pending_confirm,
            Some(PendingConfirm::DeleteGroup(id)) if *id == group.id
        );
        let group_name = group.name.clone();

        let live_n = group.active_member_uids.len();
        let total_n = group.configured_member_uids.len();
        let has_hfp = !group.bt_hfp_degraded_names.is_empty();
        let status_txt = if group.is_active {
            format!("{live_n}/{total_n} live")
        } else {
            "OFFLINE".to_owned()
        };

        let edit_group = group.clone();
        let del_id = group.id.clone();

        render_card(&pal)
            .id(SharedString::from(format!("og-row-{}", group.id)))
            .px_3()
            .py_2()
            .when(delete_pending, |el| el.border_color(pal.danger))
            .child(
                h_flex()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_sm()
                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                            .text_color(pal.fg)
                            .child(group.name.clone()),
                    )
                    .child(
                        h_flex()
                            .gap_0p5()
                            .child(
                                Button::new(SharedString::from(format!("og-edit-{}", group.id)))
                                    .xsmall()
                                    .ghost()
                                    .label("Edit")
                                    .accessibility_label(format!("Edit group {group_name}"))
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        let name = edit_group.name.clone();
                                        this.group_name_input.update(cx, |inp, cx| {
                                            inp.set_value(name, window, cx);
                                        });
                                        this.group_editor = Some(GroupEditorState {
                                            editing_id: Some(edit_group.id.clone()),
                                            selected_uids: edit_group
                                                .configured_member_uids
                                                .clone(),
                                            save_error: None,
                                        });
                                        cx.notify();
                                    })),
                            )
                            .child(
                                Button::new(SharedString::from(format!("og-del-{}", group.id)))
                                    .xsmall()
                                    .when(delete_pending, |b| b.custom(confirm_variant))
                                    .when(!delete_pending, ButtonVariants::ghost)
                                    .label(if delete_pending { "Confirm" } else { "Delete" })
                                    .accessibility_label(if delete_pending {
                                        format!("Confirm delete group {group_name}")
                                    } else {
                                        format!("Delete group {group_name}")
                                    })
                                    .when(delete_pending, |b| b.tooltip("Click again to delete"))
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        if this.arm_or_confirm(
                                            PendingConfirm::DeleteGroup(del_id.clone()),
                                            cx,
                                        ) {
                                            this.engine.send(EngineCommand::DeleteOutputGroup {
                                                group_id: del_id.clone(),
                                            });
                                        }
                                    })),
                            ),
                    ),
            )
            .child(
                h_flex()
                    .mt_1p5()
                    .items_center()
                    .gap_1p5()
                    .child(render_status_pill(
                        status_txt,
                        if group.is_active {
                            PillTone::Success
                        } else {
                            PillTone::Warning
                        },
                        &pal,
                    ))
                    .when(has_hfp, |el| {
                        el.child(render_status_pill("BT 16kHz", PillTone::Warning, &pal))
                    }),
            )
            .when(has_hfp, |el| {
                el.child(
                    div()
                        .mt_1p5()
                        .text_xs()
                        .text_color(pal.warning_text)
                        .child(format!(
                            "Bluetooth HFP 16 kHz mono active on: {}",
                            group.bt_hfp_degraded_names.join(", ")
                        )),
                )
            })
    }

    pub(super) fn render_group_editor(
        &self,
        editor: &GroupEditorState,
        cx: &mut Context<Self>,
    ) -> Div {
        let pal = UiPalette::current(cx);

        let eligible = self.eligible_group_members();
        let live_uid_set: HashSet<&str> = eligible.iter().map(|d| d.uid.as_str()).collect();
        let selected_set: HashSet<&str> = editor.selected_uids.iter().map(String::as_str).collect();
        let offline_selected: Vec<String> = editor
            .selected_uids
            .iter()
            .filter(|u| !live_uid_set.contains(u.as_str()))
            .cloned()
            .collect();
        let group_limit_reached = self.output_group_limit_reached(editor.editing_id.as_deref());
        let can_save = !editor.selected_uids.is_empty() && !group_limit_reached;

        render_card(&pal)
            .p_3()
            .border_color(pal.accent)
            .child(
                div()
                    .text_sm()
                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                    .text_color(pal.fg)
                    .child(if editor.editing_id.is_some() {
                        "Edit Output Group"
                    } else {
                        "New Multi-Device Output Group"
                    }),
            )
            .child(
                div()
                    .mt_2()
                    .child(Input::new(&self.group_name_input).xsmall()),
            )
            .child(
                div()
                    .mt_2()
                    .text_xs()
                    .text_color(pal.muted)
                    .child("Select output devices (offline Bluetooth members auto-evict safely):"),
            )
            .children(eligible.iter().map(|dev| {
                let is_checked = selected_set.contains(dev.uid.as_str());
                let uid = dev.uid.clone();
                let rate = format!("{:.0} kHz", dev.sample_rate / 1000.0);
                h_flex()
                    .id(SharedString::from(format!("og-member-{}", dev.uid)))
                    .accessible_toggle(
                        Role::CheckBox,
                        format!("{} ({rate})", dev.name),
                        is_checked,
                        pal.ring,
                    )
                    .mt_2()
                    .items_center()
                    .gap_2()
                    .px_2()
                    .py_1p5()
                    .rounded_md()
                    .border_1()
                    .cursor_pointer()
                    .text_xs()
                    .when(is_checked, |d| {
                        d.bg(pal.accent_soft)
                            .border_color(pal.accent)
                            .text_color(pal.accent_text)
                    })
                    .when(!is_checked, |d| {
                        d.bg(pal.surface_alt)
                            .border_color(pal.border)
                            .text_color(pal.fg)
                    })
                    .child(
                        div()
                            .size(px(14.0))
                            .flex()
                            .rigid()
                            .items_center()
                            .justify_center()
                            .rounded(px(4.0))
                            .border_1()
                            .when(is_checked, |d| {
                                d.bg(pal.accent)
                                    .border_color(pal.accent)
                                    .child(UiIcon::Check.render(10.0, pal.accent_fg))
                            })
                            .when(!is_checked, |d| d.bg(pal.surface).border_color(pal.muted)),
                    )
                    .child(div().flex_1().min_w_0().truncate().child(dev.name.clone()))
                    .child(
                        div()
                            .rigid()
                            .when(!is_checked, |d| d.text_color(pal.muted))
                            .child(rate),
                    )
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if let Some(ref mut ed) = this.group_editor {
                            if let Some(pos) = ed.selected_uids.iter().position(|u| u == &uid) {
                                ed.selected_uids.remove(pos);
                            } else {
                                ed.selected_uids.push(uid.clone());
                            }
                            cx.notify();
                        }
                    }))
            }))
            .children(offline_selected.into_iter().map(|uid| {
                let uid_click = uid.clone();
                div()
                    .id(SharedString::from(format!("og-offline-member-{uid}")))
                    .accessible_control(
                        Role::Button,
                        format!("Remove offline member {uid}"),
                        pal.ring,
                    )
                    .mt_2()
                    .px_2()
                    .py_1p5()
                    .rounded_md()
                    .bg(pal.warning_soft)
                    .cursor_pointer()
                    .text_xs()
                    .text_color(pal.warning_text)
                    .child(format!("Offline ({uid}) — click to remove"))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if let Some(ref mut ed) = this.group_editor {
                            ed.selected_uids.retain(|u| u != &uid_click);
                            cx.notify();
                        }
                    }))
            }))
            .when(group_limit_reached, |el| {
                el.child(div().mt_2().text_xs().text_color(pal.muted).child(format!(
                    "Limit of {MAX_OUTPUT_GROUPS} groups reached. Delete one to add another."
                )))
            })
            .when_some(editor.save_error.clone(), |el, msg| {
                el.child(
                    div()
                        .mt_2()
                        .text_xs()
                        .text_color(pal.warning_text)
                        .child(msg),
                )
            })
            .child(
                h_flex()
                    .mt_2()
                    .justify_end()
                    .gap_1()
                    .pt_1()
                    .child(
                        Button::new("og-cancel")
                            .xsmall()
                            .ghost()
                            .label("Cancel")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.group_editor = None;
                                cx.notify();
                            })),
                    )
                    .child(
                        Button::new("og-save")
                            .xsmall()
                            .primary()
                            .disabled(!can_save)
                            .label("Save Group")
                            .on_click(cx.listener(|this, _, _, cx| {
                                let Some(ed) = this.group_editor.as_ref() else {
                                    return;
                                };
                                if ed.selected_uids.is_empty()
                                    || this.output_group_limit_reached(ed.editing_id.as_deref())
                                {
                                    return;
                                }
                                let typed =
                                    this.group_name_input.read(cx).value().trim().to_owned();
                                let name = if typed.is_empty() {
                                    let first_names: Vec<String> = ed
                                        .selected_uids
                                        .iter()
                                        .filter_map(|u| {
                                            this.snapshot
                                                .devices
                                                .iter()
                                                .find(|d| &d.uid == u)
                                                .map(|d| d.name.clone())
                                        })
                                        .take(2)
                                        .collect();
                                    if first_names.is_empty() {
                                        "Multi-Output Group".to_owned()
                                    } else {
                                        first_names.join(" + ")
                                    }
                                } else {
                                    typed
                                };
                                let editing_id = ed.editing_id.clone();
                                let id = editing_id.clone().unwrap_or_default();
                                let accepted = this.engine.send(EngineCommand::SaveOutputGroup {
                                    editing_id,
                                    group: OutputGroupConfig {
                                        id,
                                        name,
                                        member_uids: ed.selected_uids.clone(),
                                    },
                                });
                                if accepted {
                                    this.group_editor = None;
                                } else if let Some(ref mut ed) = this.group_editor {
                                    ed.save_error = Some(ENGINE_BUSY_MSG.to_owned());
                                }
                                cx.notify();
                            })),
                    ),
            )
    }
}
