//! What runs where, and whether anything needs you.

use super::{header, plural};
use crate::{
    format,
    shell::{Route, Shell},
    store::{Fleet, HostUnit, Store},
    theme::{Colors, Tone, host_status, vm_status},
    widgets::{self, flash},
};
use gpui::{
    Animation, AnimationExt as _, AnyElement, BoxShadow, Context, Div, ElementId, FontWeight,
    IntoElement, ParentElement, Role, Styled, div, ease_out_quint, prelude::*, px,
};
use qarax_api::{
    hosts::HostStatus,
    vms::{Vm, VmStatus},
};
use std::time::Duration;

/// Something that needs a person: what's wrong, and what to do about it.
struct Attention {
    tone: Tone,
    title: String,
    detail: String,
    target: Target,
}

#[derive(Clone, Copy)]
enum Target {
    Hosts,
    Vm(uuid::Uuid),
}

fn needs_attention(fleet: &Fleet) -> Vec<Attention> {
    let mut items = Vec::new();
    for HostUnit { host, .. } in &fleet.hosts {
        let on: Vec<&Vm> = fleet.vms_on(Some(host.id)).collect();
        let affected = if on.is_empty() {
            "No VMs run on it.".to_string()
        } else {
            format!(
                "{}, {}, can't be managed until it's back.",
                if on.len() == 1 { "Its VM" } else { "Its VMs" },
                format::names(on.iter().map(|vm| vm.name.as_str()))
            )
        };
        let item = match host.status {
            HostStatus::Down => Some((
                Tone::Fault,
                format!("{} is down", host.name),
                format!(
                    "It isn't answering at {}:{}. {affected} Check that qarax-node runs on it.",
                    host.address, host.port
                ),
            )),
            HostStatus::InstallationFailed => Some((
                Tone::Fault,
                format!("{} failed to install", host.name),
                format!(
                    "{} Fix the cause, then deploy it again with qarax host deploy.",
                    host.installation_error
                        .as_deref()
                        .unwrap_or("Its last deploy or upgrade failed.")
                ),
            )),
            HostStatus::Unknown => Some((
                Tone::Unknown,
                format!("{} reports no state", host.name),
                format!("qarax hasn't heard from it yet. {affected}"),
            )),
            HostStatus::Up
            | HostStatus::Fenced
            | HostStatus::Installing
            | HostStatus::Initializing
            | HostStatus::Maintenance => None,
        };
        if let Some((tone, title, detail)) = item {
            items.push(Attention {
                tone,
                title,
                detail,
                target: Target::Hosts,
            });
        }
    }
    for vm in fleet.vms.iter().filter(|vm| vm.status == VmStatus::Unknown) {
        items.push(Attention {
            tone: Tone::Unknown,
            title: format!("{}'s state is unknown", vm.name),
            detail: "Its host isn't reporting it, so it may or may not be running.".into(),
            target: Target::Vm(vm.id),
        });
    }
    items
}

pub fn render(store: &Store, fleet: &Fleet, colors: &Colors, cx: &Context<Shell>) -> AnyElement {
    let attention = needs_attention(fleet);
    let summary = format!(
        "{} and {}. {}",
        plural(fleet.hosts.len(), "host", "hosts"),
        plural(fleet.vms.len(), "VM", "VMs"),
        match attention.len() {
            0 => "Nothing needs you.".to_string(),
            1 => "One thing needs you.".to_string(),
            n => format!("{n} things need you."),
        }
    );
    div()
        .id("overview")
        .size_full()
        .overflow_y_scroll()
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(32.))
                .px(px(36.))
                .pt(px(28.))
                .pb(px(40.))
                .child(header("Overview", summary, colors))
                .when(!attention.is_empty(), |page| {
                    page.child(
                        widgets::section("Needs you", colors)
                            .child(attention_list(&attention, colors, cx)),
                    )
                })
                .child(widgets::section("Rack", colors).child(rack(store, fleet, colors, cx)))
                .child(widgets::section("Recent changes", colors).child(feed(store, colors, cx))),
        )
        .into_any_element()
}

fn attention_list(items: &[Attention], colors: &Colors, cx: &Context<Shell>) -> Div {
    div()
        .flex()
        .flex_col()
        .gap(px(8.))
        .children(items.iter().enumerate().map(|(index, item)| {
            let target = item.target;
            let colors = *colors;
            widgets::notice(item.tone, item.title.clone(), item.detail.clone(), &colors)
                .id(("attention", index))
                .cursor_pointer()
                .hover(move |style| style.border_color(colors.line_strong))
                .on_click(cx.listener(move |this, _, _, cx| match target {
                    Target::Hosts => this.navigate(Route::Hosts, cx),
                    Target::Vm(id) => this.open_vm(id, cx),
                }))
        }))
}

/// Every host as a rack unit, its VMs lit in its bays.
fn rack(store: &Store, fleet: &Fleet, colors: &Colors, cx: &Context<Shell>) -> AnyElement {
    if fleet.hosts.is_empty() {
        return super::empty(
            "No hosts yet",
            "Add one with qarax host add, then deploy it with qarax host deploy.".into(),
            colors,
        )
        .into_any_element();
    }
    let unplaced: Vec<&Vm> = fleet.vms_on(None).collect();
    div()
        .flex()
        .flex_col()
        .gap(px(8.))
        .children(fleet.hosts.iter().map(|unit| {
            let vms: Vec<&Vm> = fleet.vms_on(Some(unit.host.id)).collect();
            let (tone, word) = host_status(&unit.host.status);
            let capacity = &unit.capacity;
            let vcpus = match capacity.total_cpus {
                Some(total) => format!("{} of {total}", capacity.allocated_vcpus),
                None => format!("{} allocated", capacity.allocated_vcpus),
            };
            let memory = match capacity.total_memory_bytes {
                Some(total) => format::bytes_of(capacity.allocated_memory_bytes, total),
                None => format!(
                    "{} allocated",
                    format::bytes(capacity.allocated_memory_bytes)
                ),
            };
            rack_unit(colors)
                .child(
                    div()
                        .w(px(200.))
                        .flex_none()
                        .flex()
                        .flex_col()
                        .gap(px(4.))
                        .child(
                            div()
                                .text_size(px(14.5))
                                .font_weight(FontWeight::SEMIBOLD)
                                .truncate()
                                .child(unit.host.name.clone()),
                        )
                        .child(
                            widgets::status(tone, word, colors)
                                .text_size(px(12.5))
                                .text_color(colors.muted),
                        )
                        .child(
                            widgets::mono(format!("{}:{}", unit.host.address, unit.host.port))
                                .text_size(px(11.5))
                                .text_color(colors.faint),
                        ),
                )
                .child(bays(&vms, store, colors, cx).flex_1())
                .child(
                    div()
                        .w(px(190.))
                        .flex_none()
                        .flex()
                        .flex_col()
                        .gap(px(10.))
                        .child(widgets::capacity(
                            "vCPUs",
                            vcpus,
                            capacity.allocated_vcpus as f64,
                            capacity.total_cpus.unwrap_or(0) as f64,
                            colors,
                        ))
                        .child(widgets::capacity(
                            "Memory",
                            memory,
                            capacity.allocated_memory_bytes as f64,
                            capacity.total_memory_bytes.unwrap_or(0) as f64,
                            colors,
                        )),
                )
                .child(ears(colors))
        }))
        .when(!unplaced.is_empty(), |rack| {
            rack.child(
                rack_unit(colors)
                    .child(
                        div()
                            .w(px(200.))
                            .flex_none()
                            .flex()
                            .flex_col()
                            .gap(px(4.))
                            .child(
                                div()
                                    .text_size(px(14.5))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .child("Not on a host"),
                            )
                            .child(
                                div()
                                    .text_size(px(12.5))
                                    .text_color(colors.muted)
                                    .child("Placed when they start"),
                            ),
                    )
                    .child(bays(&unplaced, store, colors, cx).flex_1())
                    .child(ears(colors)),
            )
        })
        .into_any_element()
}

/// A rack unit: a slab with its mounting ears.
fn rack_unit(colors: &Colors) -> Div {
    div()
        .flex()
        .items_center()
        .gap(px(20.))
        .px(px(12.))
        .py(px(14.))
        .rounded(px(10.))
        .border_1()
        .border_color(colors.line)
        .bg(colors.raised)
        .shadow(vec![
            BoxShadow::new(px(0.), px(1.), colors.shadow.opacity(0.6)).blur_radius(px(2.)),
        ])
        .child(ears(colors))
}

fn ears(colors: &Colors) -> Div {
    let hole = || {
        div()
            .size(px(6.))
            .rounded_full()
            .bg(colors.sunken)
            .border_1()
            .border_color(colors.line_strong)
    };
    div()
        .flex_none()
        .flex()
        .flex_col()
        .gap(px(20.))
        .child(hole())
        .child(hole())
}

pub fn bays(vms: &[&Vm], store: &Store, colors: &Colors, cx: &Context<Shell>) -> Div {
    div()
        .flex()
        .flex_wrap()
        .gap(px(6.))
        .min_w_0()
        .children(vms.iter().map(|vm| bay(vm, store, colors, cx)))
        .when(vms.is_empty(), |bays| {
            bays.child(
                div()
                    .text_size(px(12.5))
                    .text_color(colors.faint)
                    .child("No VMs"),
            )
        })
}

/// A VM in its host's bay: its light, its name on hover. A VM that just
/// changed flashes its new colour once.
fn bay(vm: &Vm, store: &Store, colors: &Colors, cx: &Context<Shell>) -> AnyElement {
    let (tone, word) = vm_status(&vm.status);
    let id = vm.id;
    let colors = *colors;
    let bay = div()
        .id(ElementId::Name(format!("bay-{id}").into()))
        .size(px(26.))
        .flex()
        .items_center()
        .justify_center()
        .rounded(px(6.))
        .bg(colors.sunken)
        .border_1()
        .border_color(colors.line)
        .cursor_pointer()
        .hover(move |style| style.border_color(colors.line_strong).bg(colors.hover))
        .role(Role::Button)
        .aria_label(format!("{}, {word}", vm.name))
        .tooltip(widgets::tooltip(vm.name.clone(), Some(word.into())))
        .on_click(cx.listener(move |this, _, _, cx| this.open_vm(id, cx)))
        .child(widgets::led(tone, &colors));
    match store.changed.get(&id) {
        Some(change) => {
            let color = colors.tone(tone);
            bay.with_animation(
                ElementId::Name(format!("flash-{id}-{change}").into()),
                Animation::new(Duration::from_millis(1400)).with_easing(ease_out_quint()),
                move |bay, delta| {
                    bay.bg(flash(colors.sunken, color.opacity(0.4), delta))
                        .border_color(flash(colors.line, color, delta))
                },
            )
            .into_any_element()
        }
        None => bay.into_any_element(),
    }
}

fn feed(store: &Store, colors: &Colors, cx: &Context<Shell>) -> AnyElement {
    if store.changes.is_empty() {
        return div()
            .text_size(px(13.))
            .text_color(colors.faint)
            .child("Status changes show up here as they happen.")
            .into_any_element();
    }
    let colors = *colors;
    div()
        .flex()
        .flex_col()
        .rounded(px(10.))
        .border_1()
        .border_color(colors.line)
        .overflow_hidden()
        .children(
            store
                .changes
                .iter()
                .take(12)
                .enumerate()
                .map(|(index, change)| {
                    let (tone, word) = vm_status(&change.to);
                    let (_, was) = vm_status(&change.from);
                    let id = change.vm_id;
                    div()
                        .id(("change", index))
                        .h(px(38.))
                        .px(px(14.))
                        .flex()
                        .items_center()
                        .gap(px(16.))
                        .text_size(px(13.))
                        .when(index > 0, |row| row.border_t_1().border_color(colors.line))
                        .cursor_pointer()
                        .hover(move |style| style.bg(colors.hover))
                        .on_click(cx.listener(move |this, _, _, cx| this.open_vm(id, cx)))
                        .child(
                            widgets::mono(format::clock(change.at))
                                .w(px(70.))
                                .text_color(colors.faint),
                        )
                        .child(
                            div()
                                .w(px(110.))
                                .child(widgets::status(tone, word, &colors)),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .truncate()
                                .font_weight(FontWeight::MEDIUM)
                                .child(change.vm_name.clone()),
                        )
                        .child(
                            div()
                                .text_color(colors.faint)
                                .child(format!("was {}", was.to_lowercase())),
                        )
                }),
        )
        .into_any_element()
}
