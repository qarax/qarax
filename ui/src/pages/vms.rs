//! Every VM, and the one selected: its state, what it's made of, and what
//! you can do to it.

use super::{header, hypervisor, plural};

/// The most forks one Fork makes: the API's limit.
const MAX_FORKS: u32 = 16;
use crate::{
    format,
    shell::{Route, Shell},
    store::{ActionState, Fleet, SAMPLES, Source, Store, VmAction, Watch},
    theme::{Colors, Tone, vm_status, vm_status_help},
    widgets::{self, ButtonKind},
};
use gpui::{
    Animation, AnimationExt as _, AnyElement, ClipboardItem, Context, Div, ElementId, FontWeight,
    IntoElement, ParentElement, Role, Styled, div, ease_out_quint, prelude::*, px, relative,
    uniform_list,
};
use qarax_api::vms::{BootMode, Hypervisor, Vm, VmStatus};
use std::time::Duration;
use uuid::Uuid;

/// Which VMs the list shows: all, or those of one tone.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VmFilter {
    All,
    Tone(Tone),
}

const FILTERS: [(VmFilter, &str); 6] = [
    (VmFilter::All, "All"),
    (VmFilter::Tone(Tone::Run), "Running"),
    (VmFilter::Tone(Tone::Hold), "Paused"),
    (VmFilter::Tone(Tone::Busy), "Changing"),
    (VmFilter::Tone(Tone::Off), "Stopped"),
    (VmFilter::Tone(Tone::Unknown), "Unknown"),
];

pub fn visible(fleet: &Fleet, filter: VmFilter) -> Vec<&Vm> {
    fleet
        .vms
        .iter()
        .filter(|vm| match filter {
            VmFilter::All => true,
            VmFilter::Tone(tone) => vm_status(&vm.status).0 == tone,
        })
        .collect()
}

const ROW_HEIGHT: f32 = 44.;
const STATUS_WIDTH: f32 = 116.;
const HOST_WIDTH: f32 = 110.;
const SIZE_WIDTH: f32 = 132.;
const HYPERVISOR_WIDTH: f32 = 140.;

pub fn render(
    shell: &Shell,
    store: &Store,
    fleet: &Fleet,
    selected: Option<Uuid>,
    colors: &Colors,
    cx: &Context<Shell>,
) -> AnyElement {
    let shown = visible(fleet, shell.vm_filter).len();
    let open = selected.and_then(|id| fleet.vm(id));
    // Beside the detail pane the list drops its Hypervisor column: the pane shows it.
    let compact = open.is_some();
    let running = fleet
        .vms
        .iter()
        .filter(|vm| vm_status(&vm.status).0 == Tone::Run)
        .count();
    let colors = *colors;
    let list = div()
        .flex_1()
        .min_w_0()
        .h_full()
        .flex()
        .flex_col()
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(18.))
                .px(px(28.))
                .pt(px(28.))
                .pb(px(16.))
                .child(header(
                    "VMs",
                    format!(
                        "{}, {running} running.",
                        plural(fleet.vms.len(), "VM", "VMs")
                    ),
                    &colors,
                ))
                .child(filters(shell, fleet, &colors, cx)),
        )
        .child(
            div()
                .flex()
                .flex_none()
                .gap(px(16.))
                .px(px(28.))
                .py(px(8.))
                .border_y_1()
                .border_color(colors.line)
                .bg(colors.base.opacity(0.5))
                .text_size(px(12.))
                .font_weight(FontWeight::MEDIUM)
                .text_color(colors.faint)
                .child(div().w(px(STATUS_WIDTH)).child("Status"))
                .child(div().flex_1().child("Name"))
                .child(div().w(px(HOST_WIDTH)).child("Host"))
                .child(div().w(px(SIZE_WIDTH)).child("Size"))
                .when(!compact, |header| {
                    header.child(div().w(px(HYPERVISOR_WIDTH)).child("Hypervisor"))
                }),
        )
        .child(if shown == 0 {
            div()
                .p(px(28.))
                .child(super::empty(
                    "No VMs here",
                    if fleet.vms.is_empty() {
                        "Make one with qarax vm create, or run a template with qarax vm run.".into()
                    } else {
                        "None of the VMs is in this state. Pick All to see every VM.".into()
                    },
                    &colors,
                ))
                .into_any_element()
        } else {
            uniform_list(
                "vms",
                shown,
                cx.processor(
                    move |this: &mut Shell, range: std::ops::Range<usize>, _, cx| {
                        let store = this.store.read(cx);
                        let Some(fleet) = store.fleet.data() else {
                            return Vec::new();
                        };
                        let shown = visible(fleet, this.vm_filter);
                        let selected = match this.route {
                            Route::Vms { selected } => selected,
                            _ => None,
                        };
                        let compact = selected.and_then(|id| fleet.vm(id)).is_some();
                        range
                            .filter_map(|index| shown.get(index))
                            .map(|vm| row(vm, fleet, store, selected, compact, &colors, cx))
                            .collect()
                    },
                ),
            )
            .track_scroll(&shell.vm_scroll)
            .flex_1()
            .into_any_element()
        });

    div()
        .size_full()
        .flex()
        .child(list)
        .children(open.map(|vm| detail(shell, store, fleet, vm, &colors, cx)))
        .into_any_element()
}

fn filters(shell: &Shell, fleet: &Fleet, colors: &Colors, cx: &Context<Shell>) -> Div {
    let colors = *colors;
    div()
        .flex()
        .flex_wrap()
        .gap(px(8.))
        .children(FILTERS.iter().filter_map(|&(filter, label)| {
            let count = visible(fleet, filter).len();
            let current = shell.vm_filter == filter;
            if count == 0 && filter != VmFilter::All && !current {
                return None;
            }
            Some(
                div()
                    .id(label)
                    .h(px(28.))
                    .px(px(12.))
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .rounded_full()
                    .border_1()
                    .text_size(px(13.))
                    .cursor_pointer()
                    .map(|chip| {
                        if current {
                            chip.border_color(colors.accent)
                                .bg(colors.accent_soft)
                                .text_color(colors.ink)
                        } else {
                            chip.border_color(colors.line)
                                .text_color(colors.muted)
                                .hover(move |style| {
                                    style
                                        .border_color(colors.line_strong)
                                        .text_color(colors.ink)
                                })
                        }
                    })
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.vm_filter = filter;
                        cx.notify();
                    }))
                    .children(match filter {
                        VmFilter::Tone(tone) => Some(widgets::led(tone, &colors)),
                        VmFilter::All => None,
                    })
                    .child(label)
                    .child(div().text_color(colors.faint).child(count.to_string())),
            )
        }))
}

fn row(
    vm: &Vm,
    fleet: &Fleet,
    store: &Store,
    selected: Option<Uuid>,
    compact: bool,
    colors: &Colors,
    cx: &Context<Shell>,
) -> AnyElement {
    let id = vm.id;
    let is_selected = selected == Some(id);
    let colors = *colors;
    let state = match store.actions.get(&id) {
        Some(ActionState::Running(action)) => {
            widgets::status(Tone::Busy, action.progress(), &colors)
        }
        _ => {
            let (tone, word) = vm_status(&vm.status);
            widgets::status(tone, word, &colors)
        }
    };
    div()
        .id(ElementId::Name(format!("vm-{id}").into()))
        .relative()
        .w_full()
        .h(px(ROW_HEIGHT))
        .px(px(28.))
        .flex()
        .items_center()
        .gap(px(16.))
        .border_b_1()
        .border_color(colors.line)
        .text_size(px(13.5))
        .cursor_pointer()
        .map(|row| {
            if is_selected {
                row.bg(colors.accent_soft).child(
                    div()
                        .absolute()
                        .left(px(0.))
                        .top(px(10.))
                        .bottom(px(10.))
                        .w(px(3.))
                        .rounded_r(px(3.))
                        .bg(colors.accent),
                )
            } else {
                row.hover(move |style| style.bg(colors.hover))
            }
        })
        .on_click(
            cx.listener(move |this, _, _, cx| this.navigate(Route::Vms { selected: Some(id) }, cx)),
        )
        .child(div().w(px(STATUS_WIDTH)).flex_none().child(state))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .truncate()
                .font_weight(FontWeight::MEDIUM)
                .child(vm.name.clone()),
        )
        .child(
            div()
                .w(px(HOST_WIDTH))
                .flex_none()
                .truncate()
                .text_color(colors.muted)
                .child(
                    fleet
                        .host_name(vm.host_id)
                        .unwrap_or("Not placed")
                        .to_string(),
                ),
        )
        .child(
            div()
                .w(px(SIZE_WIDTH))
                .flex_none()
                .text_color(colors.muted)
                .child(format!(
                    "{}, {}",
                    format::vcpus(vm.boot_vcpus.into()),
                    format::bytes(vm.memory_size)
                )),
        )
        .when(!compact, |row| {
            row.child(
                div()
                    .w(px(HYPERVISOR_WIDTH))
                    .flex_none()
                    .text_color(colors.muted)
                    .child(hypervisor(&vm.hypervisor)),
            )
        })
        .into_any_element()
}

fn detail(
    shell: &Shell,
    store: &Store,
    fleet: &Fleet,
    vm: &Vm,
    colors: &Colors,
    cx: &Context<Shell>,
) -> AnyElement {
    let (tone, word) = vm_status(&vm.status);
    let id = vm.id;
    let colors = *colors;

    let actions = match store.actions.get(&id) {
        Some(ActionState::Running(action)) => div()
            .text_color(colors.muted)
            .child(widgets::status(Tone::Busy, action.progress(), &colors)),
        _ => div().flex().flex_wrap().gap(px(8.)).children(
            VmAction::offered(&vm.status)
                .iter()
                .enumerate()
                .map(|(index, &action)| {
                    let kind = match (index, action) {
                        (_, VmAction::ForceStop) => ButtonKind::Danger,
                        (0, _) => ButtonKind::Primary,
                        _ => ButtonKind::Secondary,
                    };
                    widgets::button(("action", index), action.label(), kind, &colors).on_click(
                        cx.listener(move |this, _, _, cx| {
                            this.store.update(cx, |store, cx| store.act(id, action, cx))
                        }),
                    )
                }),
        ),
    };

    let busy = matches!(store.actions.get(&id), Some(ActionState::Running(_)));
    let forkable = vm.status == VmStatus::Running && vm.guest_agent;
    let wakeable = vm.idle_timeout_secs.is_some()
        && matches!(vm.status, VmStatus::Running | VmStatus::Suspended);
    let more = div()
        .flex()
        .flex_wrap()
        .items_center()
        .gap(px(8.))
        .when(forkable, |row| {
            row.child(fork_control(shell.fork_count, id, &colors, cx))
        })
        .when(wakeable, |row| {
            row.child(
                widgets::button(
                    "keepalive",
                    if vm.status == VmStatus::Suspended {
                        "Wake"
                    } else {
                        "Keep alive"
                    },
                    ButtonKind::Secondary,
                    &colors,
                )
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.store
                        .update(cx, |store, cx| store.act(id, VmAction::KeepAlive, cx))
                })),
            )
        });

    let outcome = match store.actions.get(&id) {
        Some(ActionState::Failed { action, message }) => Some(widgets::notice(
            Tone::Fault,
            format!("{} didn't work", action.label()),
            message.clone(),
            &colors,
        )),
        Some(ActionState::Forked(forks)) => Some(widgets::notice(
            Tone::Run,
            format!("Made {}", plural(forks.len(), "fork", "forks")),
            format::names(
                forks
                    .iter()
                    .filter_map(|fork| fleet.vm(*fork))
                    .map(|fork| fork.name.as_str()),
            ),
            &colors,
        )),
        Some(ActionState::Running(_)) | None => None,
    }
    .map(|notice| {
        notice
            .id("outcome")
            .cursor_pointer()
            .on_click(cx.listener(move |this, _, _, cx| {
                this.store.update(cx, |store, cx| store.dismiss(id, cx))
            }))
    });

    let delete = if shell.confirming_delete == Some(id) {
        div()
            .flex()
            .flex_col()
            .gap(px(10.))
            .child(
                div()
                    .text_size(px(13.))
                    .text_color(colors.muted)
                    .child(format!(
                        "Delete {}? Its disks go with it, and it can't be undone.",
                        vm.name
                    )),
            )
            .child(
                div()
                    .flex()
                    .gap(px(8.))
                    .child(
                        widgets::button(
                            "delete-confirm",
                            format!("Delete {}", vm.name),
                            ButtonKind::Danger,
                            &colors,
                        )
                        .bg(colors.fault)
                        .text_color(colors.on_accent)
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.confirming_delete = None;
                            this.store
                                .update(cx, |store, cx| store.act(id, VmAction::Delete, cx));
                        })),
                    )
                    .child(
                        widgets::button("delete-keep", "Keep it", ButtonKind::Secondary, &colors)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.confirming_delete = None;
                                cx.notify();
                            })),
                    ),
            )
    } else {
        div().flex().child(
            widgets::button("delete", "Delete…", ButtonKind::Quiet, &colors)
                .px(px(0.))
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.confirming_delete = Some(id);
                    cx.notify();
                })),
        )
    };

    let vcpus = if vm.max_vcpus > vm.boot_vcpus {
        format!("{}, up to {}", vm.boot_vcpus, vm.max_vcpus)
    } else {
        vm.boot_vcpus.to_string()
    };
    let mut facts: Vec<(Div, bool)> = vec![
        (
            widgets::fact(
                "ID",
                div()
                    .id("copy-id")
                    .cursor_pointer()
                    .tooltip(widgets::tooltip("Copy the ID", None))
                    .on_click(move |_, _, cx| {
                        cx.write_to_clipboard(ClipboardItem::new_string(id.to_string()))
                    })
                    .child(widgets::mono(id.to_string()).truncate()),
                &colors,
            ),
            true,
        ),
        (
            widgets::fact(
                "Host",
                fleet
                    .host_name(vm.host_id)
                    .unwrap_or("Not placed")
                    .to_string(),
                &colors,
            ),
            false,
        ),
        (
            widgets::fact("Hypervisor", hypervisor(&vm.hypervisor), &colors),
            false,
        ),
        (widgets::fact("vCPUs", vcpus, &colors), false),
        (
            widgets::fact("Memory", format::bytes(vm.memory_size), &colors),
            false,
        ),
        (
            widgets::fact(
                "Boots",
                match vm.boot_mode {
                    BootMode::Kernel => "A kernel",
                    BootMode::Firmware => "Firmware",
                },
                &colors,
            ),
            false,
        ),
        (
            widgets::fact(
                "High availability",
                if vm.ha_enabled { "On" } else { "Off" },
                &colors,
            ),
            false,
        ),
        (
            widgets::fact(
                "Last active",
                format::ago(vm.last_activity_at, chrono::Utc::now()),
                &colors,
            ),
            false,
        ),
    ];
    if let Some(seconds) = vm.idle_timeout_secs {
        facts.push((
            widgets::fact(
                "When idle",
                format!(
                    "Deleted after {} without a call",
                    format::duration(seconds.into())
                ),
                &colors,
            ),
            false,
        ));
    }
    if let Some(image) = vm.image_resolved_ref.as_ref().or(vm.image_ref.as_ref()) {
        facts.push((
            widgets::fact("Image", widgets::mono(image.clone()).truncate(), &colors),
            true,
        ));
    }
    if !vm.tags.is_empty() {
        facts.push((widgets::fact("Tags", vm.tags.join(", "), &colors), true));
    }

    div()
        .id(ElementId::Name(format!("detail-{id}").into()))
        .w(px(400.))
        .flex_none()
        .h_full()
        .border_l_1()
        .border_color(colors.line)
        .bg(colors.raised)
        .overflow_y_scroll()
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(20.))
                .p(px(24.))
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(8.))
                        .child(
                            div()
                                .text_size(px(20.))
                                .font_weight(FontWeight::SEMIBOLD)
                                .child(vm.name.clone()),
                        )
                        .child(widgets::status(tone, word, &colors).text_size(px(13.5)))
                        .child(
                            div()
                                .text_size(px(13.))
                                .text_color(colors.muted)
                                .child(vm_status_help(&vm.status)),
                        ),
                )
                .child(actions)
                .when(!busy && (forkable || wakeable), |pane| pane.child(more))
                .children(outcome)
                .children(
                    // Only Cloud Hypervisor counts a VM's I/O.
                    store
                        .watched
                        .as_ref()
                        .filter(|watch| {
                            watch.vm == id
                                && vm.hypervisor == Hypervisor::CloudHv
                                && vm.status == VmStatus::Running
                        })
                        .map(|watch| io(watch, &colors)),
                )
                .children(lineage(vm, fleet, &colors, cx))
                .child(div().flex().flex_wrap().gap_y(px(16.)).pt(px(4.)).children(
                    facts.into_iter().map(|(fact, wide)| {
                        div()
                            .w(relative(if wide { 1. } else { 0.5 }))
                            .pr(px(12.))
                            .child(fact)
                    }),
                ))
                .child(
                    div()
                        .pt(px(16.))
                        .border_t_1()
                        .border_color(colors.line)
                        .child(delete),
                ),
        )
        .with_animation(
            ElementId::Name(format!("detail-in-{id}").into()),
            Animation::new(Duration::from_millis(220)).with_easing(ease_out_quint()),
            |pane, delta| pane.opacity(0.4 + 0.6 * delta).ml(px(14. * (1. - delta))),
        )
        .into_any_element()
}

/// The most forks a VM's lineage lists; the rest show as a count.
const MAX_LINEAGE_FORKS: usize = 6;
const LINEAGE_ROW: f32 = 28.;
const LINEAGE_INDENT: f32 = 18.;
const LINEAGE_PAD: f32 = 8.;

/// Where a VM came from and what came of it, as a small tree: the VM it was
/// forked from, the VM itself, and its forks. None for a VM neither forked
/// nor forked from.
fn lineage(vm: &Vm, fleet: &Fleet, colors: &Colors, cx: &Context<Shell>) -> Option<Div> {
    let source = fleet.source(vm);
    let forks: Vec<&Vm> = fleet.forks_of(vm.id).collect();
    if source.is_none() && forks.is_empty() {
        return None;
    }
    let colors = *colors;
    let trailing = |text: String| {
        div()
            .flex_none()
            .text_size(px(12.))
            .text_color(colors.faint)
            .child(text)
    };
    let depth = usize::from(source.is_some());
    let mut rows: Vec<AnyElement> = Vec::new();
    match source {
        Some(Source::Vm(source)) => rows.push(
            lineage_vm(source, 0, true, &colors, cx)
                .child(trailing(plural(
                    fleet.forks_of(source.id).count(),
                    "fork",
                    "forks",
                )))
                .into_any_element(),
        ),
        Some(Source::Deleted(id)) => rows.push(
            lineage_row(0, true, &colors)
                .id("lineage-deleted")
                .tooltip(widgets::tooltip(
                    "Deleted since it was forked",
                    Some(id.to_string().into()),
                ))
                .child(widgets::led(Tone::Unknown, &colors))
                .child(
                    div()
                        .flex_1()
                        .text_color(colors.muted)
                        .child("A deleted VM"),
                )
                .child(
                    widgets::mono(id.simple().to_string()[..8].to_string())
                        .text_size(px(12.))
                        .text_color(colors.faint),
                )
                .into_any_element(),
        ),
        None => {}
    }
    rows.push(
        lineage_row(depth, true, &colors)
            .bg(colors.accent_soft)
            .child(widgets::led(vm_status(&vm.status).0, &colors))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(vm.name.clone()),
            )
            .child(trailing("This VM".into()))
            .into_any_element(),
    );
    for (index, fork) in forks.iter().take(MAX_LINEAGE_FORKS).enumerate() {
        rows.push(
            lineage_vm(fork, depth + 1, index == 0, &colors, cx)
                .child(trailing(vm_status(&fork.status).1.into()))
                .into_any_element(),
        );
    }
    if forks.len() > MAX_LINEAGE_FORKS {
        rows.push(
            lineage_row(depth + 1, false, &colors)
                .text_color(colors.faint)
                .child(format!("and {} more", forks.len() - MAX_LINEAGE_FORKS))
                .into_any_element(),
        );
    }
    Some(
        div()
            .flex()
            .flex_col()
            .gap(px(6.))
            .child(
                div()
                    .text_size(px(12.))
                    .text_color(colors.faint)
                    .child("Lineage"),
            )
            .child(div().flex().flex_col().children(rows)),
    )
}

/// A row of a lineage at `depth`, with the branch that joins it to its
/// parent's light: from just under it for its first child, else from the
/// branch of the sibling above.
fn lineage_row(depth: usize, first_child: bool, colors: &Colors) -> Div {
    let row = div()
        .relative()
        .h(px(LINEAGE_ROW))
        .flex()
        .items_center()
        .gap(px(8.))
        .pl(px(LINEAGE_PAD + depth as f32 * LINEAGE_INDENT))
        .pr(px(LINEAGE_PAD))
        .rounded(px(6.))
        .text_size(px(13.));
    let Some(parent) = depth.checked_sub(1) else {
        return row;
    };
    let top = if first_child {
        -(LINEAGE_ROW / 2. - 6.)
    } else {
        -(LINEAGE_ROW / 2. + 6.)
    };
    row.child(
        div()
            .absolute()
            // Under the middle of the parent's 8 px light, up to this row's.
            .left(px(LINEAGE_PAD + parent as f32 * LINEAGE_INDENT + 3.5))
            .top(px(top))
            .w(px(LINEAGE_INDENT - 6.5))
            .h(px(LINEAGE_ROW / 2. - top + 0.5))
            .border_l_1()
            .border_b_1()
            .rounded_bl(px(5.))
            .border_color(colors.line_strong),
    )
}

/// A VM in a lineage, which opens it.
fn lineage_vm(
    vm: &Vm,
    depth: usize,
    first_child: bool,
    colors: &Colors,
    cx: &Context<Shell>,
) -> gpui::Stateful<Div> {
    let id = vm.id;
    let colors = *colors;
    lineage_row(depth, first_child, &colors)
        .id(ElementId::Name(format!("lineage-{id}").into()))
        .cursor_pointer()
        .hover(move |style| style.bg(colors.hover))
        .on_click(cx.listener(move |this, _, _, cx| this.open_vm(id, cx)))
        .child(widgets::led(vm_status(&vm.status).0, &colors))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .truncate()
                .child(vm.name.clone()),
        )
}

/// How many forks to make, and the button that makes them.
fn fork_control(count: u32, id: Uuid, colors: &Colors, cx: &Context<Shell>) -> Div {
    let colors = *colors;
    let step =
        |name: &'static str, label: &'static str, help: &'static str, delta: i32, enabled: bool| {
            div()
                .id(name)
                .w(px(28.))
                .h_full()
                .flex()
                .items_center()
                .justify_center()
                .role(Role::Button)
                .aria_label(help)
                .text_color(if enabled { colors.ink } else { colors.faint })
                .when(enabled, |step| {
                    step.cursor_pointer()
                        .hover(move |style| style.bg(colors.hover))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.fork_count = this
                                .fork_count
                                .saturating_add_signed(delta)
                                .clamp(1, MAX_FORKS);
                            cx.notify();
                        }))
                })
                .child(label)
        };
    div()
        .flex()
        .items_center()
        .gap(px(8.))
        .child(
            div()
                .flex()
                .items_center()
                .h(px(30.))
                .rounded(px(8.))
                .border_1()
                .border_color(colors.line_strong)
                .overflow_hidden()
                .text_size(px(15.))
                .child(step("fork-fewer", "−", "One fork fewer", -1, count > 1))
                .child(
                    div()
                        .w(px(26.))
                        .flex()
                        .justify_center()
                        .text_size(px(13.))
                        .font_weight(FontWeight::MEDIUM)
                        .child(count.to_string()),
                )
                .child(step(
                    "fork-more",
                    "+",
                    "One fork more",
                    1,
                    count < MAX_FORKS,
                )),
        )
        .child(
            widgets::button(
                "fork",
                match count {
                    1 => "Fork".to_string(),
                    count => format!("Make {count} forks"),
                },
                ButtonKind::Secondary,
                &colors,
            )
            .on_click(cx.listener(move |this, _, _, cx| {
                this.store
                    .update(cx, |store, cx| store.act(id, VmAction::Fork(count), cx))
            })),
        )
}

/// The watched VM's network and disk traffic over the last two minutes.
fn io(watch: &Watch, colors: &Colors) -> Div {
    let panel = div()
        .flex()
        .flex_col()
        .gap(px(14.))
        .p(px(14.))
        .rounded(px(10.))
        .border_1()
        .border_color(colors.line)
        .bg(colors.base);
    let Some(latest) = watch.rates.back() else {
        return panel
            .text_size(px(13.))
            .text_color(colors.faint)
            .child("Measuring its network and disk traffic…");
    };
    let series = |pick: fn(&crate::store::Rates) -> f64| -> Vec<f32> {
        watch.rates.iter().map(|rates| pick(rates) as f32).collect()
    };
    let row = |label: &'static str, first: String, second: String, values: Vec<f32>| {
        div()
            .flex()
            .flex_col()
            .gap(px(6.))
            .child(
                div()
                    .flex()
                    .justify_between()
                    .text_size(px(12.5))
                    .child(div().text_color(colors.faint).child(label))
                    .child(
                        div()
                            .flex()
                            .gap(px(12.))
                            .text_color(colors.muted)
                            .child(first)
                            .child(second),
                    ),
            )
            .child(widgets::sparkline(values, SAMPLES, colors.accent))
    };
    panel
        .child(row(
            "Network",
            format!("in {}", format::rate(latest.net_in)),
            format!("out {}", format::rate(latest.net_out)),
            series(|rates| rates.net_in + rates.net_out),
        ))
        .child(row(
            "Disk",
            format!("read {}", format::rate(latest.disk_read)),
            format!("write {}", format::rate(latest.disk_write)),
            series(|rates| rates.disk_read + rates.disk_write),
        ))
}
