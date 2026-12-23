//! Each host: its state, how full it is, what it runs.

use super::{header, overview::bays, plural};
use crate::{
    format,
    shell::Shell,
    store::{Fleet, HostUnit, Store},
    theme::{Colors, Tone, host_status},
    widgets,
};
use gpui::{
    AnyElement, Context, Div, FontWeight, IntoElement, ParentElement, Styled, div, prelude::*, px,
    relative,
};
use qarax_api::{hosts::HostStatus, vms::Vm};
use uuid::Uuid;

/// Where the first host is among the page's sections, for scrolling to one.
pub const FIRST: usize = 1;

pub fn render(
    shell: &Shell,
    store: &Store,
    fleet: &Fleet,
    selected: Option<Uuid>,
    colors: &Colors,
    cx: &Context<Shell>,
) -> AnyElement {
    let up = fleet
        .hosts
        .iter()
        .filter(|unit| unit.host.status == HostStatus::Up)
        .count();
    div()
        .id("hosts")
        .size_full()
        .overflow_y_scroll()
        .track_scroll(&shell.hosts_scroll)
        .flex()
        .flex_col()
        .px(px(36.))
        .pt(px(28.))
        .pb(px(32.))
        .child(
            header(
                "Hosts",
                format!("{}, {up} up.", plural(fleet.hosts.len(), "host", "hosts")),
                colors,
            )
            .flex_none()
            .mb(px(8.)),
        )
        .when(fleet.hosts.is_empty(), |page| {
            page.child(super::empty(
                "No hosts yet",
                "Add one with qarax host add, then deploy it with qarax host deploy.".into(),
                colors,
            ))
        })
        .children(fleet.hosts.iter().map(|unit| {
            // The space between cards belongs to them, so that one scrolled
            // to clears the page's edge.
            div().flex_none().py(px(8.)).child(card(
                unit,
                selected == Some(unit.host.id),
                fleet,
                store,
                colors,
                cx,
            ))
        }))
        .into_any_element()
}

fn card(
    unit: &HostUnit,
    selected: bool,
    fleet: &Fleet,
    store: &Store,
    colors: &Colors,
    cx: &Context<Shell>,
) -> Div {
    let host = &unit.host;
    let capacity = &unit.capacity;
    let (tone, word) = host_status(&host.status);
    let vms: Vec<&Vm> = fleet.vms_on(Some(host.id)).collect();
    let version = |value: &Option<String>| value.clone().unwrap_or_else(|| "Not reported".into());

    let mut meters = div()
        .w(px(300.))
        .flex_none()
        .flex()
        .flex_col()
        .gap(px(14.))
        .child(widgets::capacity(
            "vCPUs allocated",
            match capacity.total_cpus {
                Some(total) => format!("{} of {total}", capacity.allocated_vcpus),
                None => capacity.allocated_vcpus.to_string(),
            },
            capacity.allocated_vcpus as f64,
            capacity.total_cpus.unwrap_or(0) as f64,
            colors,
        ));
    if let Some(total) = capacity.total_memory_bytes {
        meters = meters.child(widgets::capacity(
            "Memory allocated",
            format::bytes_of(capacity.allocated_memory_bytes, total),
            capacity.allocated_memory_bytes as f64,
            total as f64,
            colors,
        ));
    }
    if let (Some(total), Some(available)) =
        (capacity.disk_total_bytes, capacity.disk_available_bytes)
    {
        meters = meters.child(widgets::capacity(
            "Disk used",
            format::bytes_of(total - available, total),
            (total - available) as f64,
            total as f64,
            colors,
        ));
    }

    let mut facts = vec![
        widgets::fact(
            "Load",
            host.load_average
                .map_or("Not reported".into(), |load| format!("{load:.2}")),
            colors,
        ),
        widgets::fact("Node", version(&host.node_version), colors),
        widgets::fact(
            "Cloud Hypervisor",
            version(&host.cloud_hypervisor_version),
            colors,
        ),
        widgets::fact("Firecracker", version(&host.firecracker_version), colors),
        widgets::fact("Kernel", version(&host.kernel_version), colors),
        widgets::fact("Architecture", version(&host.architecture), colors),
        widgets::fact(
            "Boots OCI images",
            if host.erofs_image_boot { "Yes" } else { "No" },
            colors,
        ),
    ];
    if let Some(class) = &host.reservation_class {
        facts.push(widgets::fact("Reservation class", class.clone(), colors));
    }
    if !host.placement_labels.is_empty() {
        let labels: Vec<String> = host
            .placement_labels
            .iter()
            .map(|(key, value)| format!("{key}={value}"))
            .collect();
        facts.push(widgets::fact(
            "Labels",
            widgets::mono(labels.join(", ")),
            colors,
        ));
    }

    div()
        .flex()
        .flex_col()
        .gap(px(20.))
        .p(px(20.))
        .rounded(px(12.))
        .border_1()
        .bg(colors.raised)
        .map(|card| widgets::marked(card, selected, colors))
        .child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .gap(px(12.))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(14.))
                        .min_w_0()
                        .child(
                            div()
                                .text_size(px(17.))
                                .font_weight(FontWeight::SEMIBOLD)
                                .child(host.name.clone()),
                        )
                        .child(
                            widgets::status(tone, word, colors)
                                .text_size(px(13.))
                                .text_color(colors.muted),
                        )
                        .child(
                            widgets::mono(format!("{}:{}", host.address, host.port))
                                .text_color(colors.faint)
                                .truncate(),
                        ),
                )
                .when(host.update_available, |header| {
                    header.child(
                        div()
                            .flex_none()
                            .px(px(10.))
                            .py(px(3.))
                            .rounded_full()
                            .bg(colors.accent_soft)
                            .text_size(px(12.))
                            .text_color(colors.accent)
                            .child("Update available"),
                    )
                }),
        )
        .children(host.installation_error.as_ref().map(|error| {
            widgets::notice(Tone::Fault, "The last deploy failed", error.clone(), colors)
        }))
        .child(
            div().flex().gap(px(40.)).child(meters).child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_wrap()
                    .gap_y(px(14.))
                    .children(
                        facts
                            .into_iter()
                            .map(|fact| div().w(relative(1. / 3.)).pr(px(12.)).child(fact)),
                    ),
            ),
        )
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(8.))
                .child(
                    div()
                        .text_size(px(12.))
                        .text_color(colors.faint)
                        .child(plural(vms.len(), "VM", "VMs")),
                )
                .child(bays(&vms, store, colors, cx)),
        )
}
