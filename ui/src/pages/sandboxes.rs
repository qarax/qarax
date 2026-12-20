//! What agents use: template pools, the seeds they fork from and the
//! members they keep ready, and sandboxes, VMs deleted once nothing calls
//! them for their idle timeout.

use super::{header, plural};
use crate::{
    format,
    shell::Shell,
    store::{ActionState, Fleet, Source, Store, VmAction},
    theme::{Colors, Tone, vm_status, vm_status_help},
    widgets::{self, ButtonKind, Pod},
};
use chrono::{DateTime, Utc};
use gpui::{
    Animation, AnimationExt as _, AnyElement, BoxShadow, Context, Div, ElementId, FontWeight,
    IntoElement, ParentElement, PathBuilder, Styled, canvas, div, ease_out_quint, point,
    prelude::*, px,
};
use qarax_api::{
    template_pools::{TemplatePool, TemplatePoolMemberStatus},
    vms::{Vm, VmStatus},
};
use std::time::Duration;

/// The most pods a pool's orbit holds; the rest show as a count.
const MAX_PODS: usize = 24;
const RING: f32 = 48.;

pub fn render(store: &Store, fleet: &Fleet, colors: &Colors, cx: &Context<Shell>) -> AnyElement {
    let now = Utc::now();
    let sandboxes: Vec<(&Vm, i64)> = fleet.sandboxes().collect();
    let ready: i64 = fleet.pools.iter().map(|pool| pool.current_ready).sum();
    let mut summary = format!(
        "{}, each deleted once nothing calls it for a while.",
        plural(sandboxes.len(), "sandbox", "sandboxes")
    );
    if !fleet.pools.is_empty() {
        summary += &format!(
            " {} {} {} ready to hand out.",
            plural(fleet.pools.len(), "pool", "pools"),
            if fleet.pools.len() == 1 {
                "has"
            } else {
                "have"
            },
            plural(ready.max(0) as usize, "VM", "VMs"),
        );
    }
    div()
        .id("sandboxes")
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
                .child(header("Sandboxes", summary, colors))
                .when(!fleet.pools.is_empty(), |page| {
                    page.child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(14.))
                            .child(widgets::section("Pools", colors))
                            .child(
                                div()
                                    .flex()
                                    .flex_wrap()
                                    .gap(px(16.))
                                    .children(fleet.pools.iter().map(|pool| pool_card(pool, fleet, colors, cx))),
                            ),
                    )
                })
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(14.))
                        .child(widgets::section("In use", colors))
                        .child(if sandboxes.is_empty() {
                            super::empty(
                                "No sandboxes",
                                "Run one with qarax vm run --template <name> --idle-timeout 600: it's deleted once nothing calls it for 10 minutes.".into(),
                                colors,
                            )
                        } else {
                            div().flex().flex_wrap().gap(px(16.)).children(
                                sandboxes
                                    .iter()
                                    .map(|&(vm, timeout)| card(vm, timeout, fleet, store, now, colors, cx)),
                            )
                        }),
                ),
        )
        .into_any_element()
}

/// A pool as a brood: a pod for each member on an orbit, clockwise from the
/// top (ready, starting, failed, then a socket for each the pool has yet to
/// make to keep its minimum ready), so the ring reads as a gauge too. A pool
/// that forks has its seeds at the centre, a spoke to each member; one that
/// boots its members has neither.
fn pool_card(
    pool: &TemplatePool,
    fleet: &Fleet,
    colors: &Colors,
    cx: &Context<Shell>,
) -> impl IntoElement {
    let sockets =
        (i64::from(pool.min_ready) - pool.current_ready - pool.current_provisioning).max(0);
    let kinds = [
        (Pod::Ready, pool.current_ready),
        (Pod::Starting, pool.current_provisioning),
        (Pod::Failed, pool.current_error),
        (Pod::Socket, sockets),
    ];
    let pods: Vec<Pod> = kinds
        .iter()
        .flat_map(|&(pod, count)| {
            std::iter::repeat_n(pod, count.clamp(0, MAX_PODS as i64) as usize)
        })
        .take(MAX_PODS)
        .collect();
    let more = kinds.iter().map(|(_, count)| count).sum::<i64>() - pods.len() as i64;

    let mut line = match pool.current_provisioning {
        0 => format!("{} ready", pool.current_ready),
        starting => format!("{} ready and {starting} starting", pool.current_ready),
    };
    line += &match (pool.min_ready, pool.fork) {
        (0, true) => ". Keeps none ready: it forks one when asked.".to_string(),
        (0, false) => ". Keeps none ready.".to_string(),
        (min, _) => format!(", of {min} it keeps ready."),
    };
    if pool.current_error > 0 {
        line += &format!(" {} failed.", pool.current_error);
    }
    if more > 0 {
        line += &format!(" {more} more than the ring shows.");
    }

    let seed_tones: Vec<Tone> = pool
        .seeds
        .iter()
        .map(|seed| match seed.status {
            TemplatePoolMemberStatus::Ready => fleet
                .vm(seed.vm_id)
                .map_or(Tone::Unknown, |vm| vm_status(&vm.status).0),
            TemplatePoolMemberStatus::Provisioning | TemplatePoolMemberStatus::Destroying => {
                Tone::Busy
            }
            TemplatePoolMemberStatus::Error => Tone::Fault,
        })
        .collect();
    let origin = match (pool.fork, seed_tones.as_slice()) {
        (false, _) => Origin::Boots,
        (true, []) => Origin::Seeds(Tone::Busy),
        // The centre shows the worst of the seeds.
        (true, tones) => Origin::Seeds(
            [
                Tone::Fault,
                Tone::Unknown,
                Tone::Busy,
                Tone::Off,
                Tone::Hold,
                Tone::Run,
            ]
            .into_iter()
            .find(|tone| tones.contains(tone))
            .unwrap_or(Tone::Run),
        ),
    };

    let colors_ = *colors;
    let source = if pool.fork {
        div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap(px(6.))
            .text_size(px(13.))
            .child(
                div()
                    .text_color(colors.faint)
                    .child(match pool.seeds.len() {
                        0 => "Making its seed",
                        1 => "Forks its seed on",
                        _ => "Forks its seeds on",
                    }),
            )
            .children(pool.seeds.iter().zip(&seed_tones).map(|(seed, &tone)| {
                let id = seed.vm_id;
                let forks = fleet.forks_of(id).count();
                div()
                    .id(ElementId::Name(format!("seed-{id}").into()))
                    .h(px(24.))
                    .px(px(8.))
                    .flex()
                    .items_center()
                    .gap(px(6.))
                    .rounded(px(6.))
                    .border_1()
                    .border_color(colors_.line)
                    .bg(colors_.base)
                    .cursor_pointer()
                    .hover(move |style| style.border_color(colors_.accent))
                    .on_click(cx.listener(move |this, _, _, cx| this.open_vm(id, cx)))
                    .tooltip(widgets::tooltip(
                        fleet
                            .vm(id)
                            .map_or_else(|| id.to_string(), |vm| vm.name.clone()),
                        Some(format!("{} forked from it", plural(forks, "VM", "VMs")).into()),
                    ))
                    .child(widgets::led(tone, &colors_))
                    .child(
                        fleet
                            .host_name(seed.host_id)
                            .unwrap_or("no host")
                            .to_string(),
                    )
                    .when(forks > 0, |chip| {
                        chip.child(div().text_color(colors_.faint).child(forks.to_string()))
                    })
            }))
    } else {
        div()
            .text_size(px(13.))
            .text_color(colors.faint)
            .child("Boots each one")
    };

    div()
        .id(ElementId::Name(format!("pool-{}", pool.id).into()))
        .w(px(CARD_WIDTH))
        .flex()
        .flex_col()
        .gap(px(14.))
        .p(px(16.))
        .rounded(px(12.))
        .border_1()
        .border_color(colors.line)
        .bg(colors.raised)
        .shadow(vec![
            BoxShadow::new(px(0.), px(1.), colors.shadow.opacity(0.6)).blur_radius(px(2.)),
        ])
        .child(
            div()
                .text_size(px(16.))
                .font_weight(FontWeight::SEMIBOLD)
                .truncate()
                .child(pool.vm_template_name.clone()),
        )
        .child(brood(&pods, origin, colors))
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(10.))
                .child(
                    div()
                        .text_size(px(13.))
                        .text_color(colors.muted)
                        .child(line),
                )
                .child(source),
        )
}

/// Where a pool's members come from, as the centre of its brood shows it.
#[derive(Clone, Copy)]
enum Origin {
    /// Forked from its seeds, the worst of whose states this is.
    Seeds(Tone),
    Boots,
}

const CARD_WIDTH: f32 = 320.;
const BROOD_WIDTH: f32 = CARD_WIDTH - 32.;
const BROOD_HEIGHT: f32 = 196.;
const ORBIT: f32 = 76.;
const CORE: f32 = 38.;
const POD: f32 = 14.;

/// Where the `index`th of `count` pods sits on the orbit, from the brood's
/// top left: the first at the top, the rest clockwise.
fn on_orbit(index: usize, count: usize) -> (f32, f32) {
    let angle = std::f32::consts::TAU * index as f32 / count as f32 - std::f32::consts::FRAC_PI_2;
    (
        BROOD_WIDTH / 2. + ORBIT * angle.cos(),
        BROOD_HEIGHT / 2. + ORBIT * angle.sin(),
    )
}

fn brood(pods: &[Pod], origin: Origin, colors: &Colors) -> Div {
    let colors = *colors;
    let count = pods.len();
    let spokes: Vec<Pod> = match origin {
        Origin::Seeds(_) => pods.to_vec(),
        Origin::Boots => Vec::new(),
    };
    div()
        .relative()
        .w(px(BROOD_WIDTH))
        .h(px(BROOD_HEIGHT))
        .flex_none()
        .child(
            canvas(
                |_, _, _| {},
                move |bounds, _, window, _| {
                    let centre = bounds.origin + point(px(BROOD_WIDTH / 2.), px(BROOD_HEIGHT / 2.));
                    let mut orbit = PathBuilder::stroke(px(1.)).dash_array(&[px(2.), px(5.)]);
                    orbit.move_to(centre - point(px(0.), px(ORBIT)));
                    orbit.arc_to(
                        point(px(ORBIT), px(ORBIT)),
                        px(0.),
                        false,
                        true,
                        centre + point(px(0.), px(ORBIT)),
                    );
                    orbit.arc_to(
                        point(px(ORBIT), px(ORBIT)),
                        px(0.),
                        false,
                        true,
                        centre - point(px(0.), px(ORBIT)),
                    );
                    paint(window, orbit, colors.line_strong.opacity(0.7));
                    for (index, pod) in spokes.iter().enumerate() {
                        let angle = std::f32::consts::TAU * index as f32 / spokes.len() as f32
                            - std::f32::consts::FRAC_PI_2;
                        let (dx, dy) = (angle.cos(), angle.sin());
                        let at = |radius: f32| centre + point(px(dx * radius), px(dy * radius));
                        let (color, dashed) = match pod {
                            Pod::Ready => (colors.accent.opacity(0.5), false),
                            Pod::Starting => (colors.accent.opacity(0.3), false),
                            Pod::Failed => (colors.fault.opacity(0.4), false),
                            Pod::Socket => (colors.line_strong, true),
                        };
                        let mut spoke = PathBuilder::stroke(px(1.25));
                        if dashed {
                            spoke = spoke.dash_array(&[px(2.), px(3.)]);
                        }
                        spoke.move_to(at(CORE / 2. + 4.));
                        spoke.line_to(at(ORBIT - POD / 2. - 4.));
                        paint(window, spoke, color);
                    }
                },
            )
            .absolute()
            .top(px(0.))
            .left(px(0.))
            .size_full(),
        )
        .children(match origin {
            Origin::Seeds(tone) => Some(
                div()
                    .absolute()
                    .left(px(BROOD_WIDTH / 2. - CORE / 2.))
                    .top(px(BROOD_HEIGHT / 2. - CORE / 2.))
                    .size(px(CORE))
                    .rounded_full()
                    .flex()
                    .items_center()
                    .justify_center()
                    .bg(colors.accent_soft)
                    .border_1()
                    .border_color(colors.accent.opacity(0.55))
                    .shadow(vec![
                        BoxShadow::new(px(0.), px(0.), colors.accent.opacity(0.25))
                            .blur_radius(px(14.)),
                    ])
                    .child(widgets::led(tone, &colors)),
            ),
            Origin::Boots => None,
        })
        .children(pods.iter().enumerate().map(|(index, &pod)| {
            let (x, y) = on_orbit(index, count);
            div()
                .absolute()
                .left(px(x - POD / 2.))
                .top(px(y - POD / 2.))
                .child(widgets::pod(pod, index, &colors))
        }))
}

fn paint(window: &mut gpui::Window, path: PathBuilder, color: gpui::Hsla) {
    match path.build() {
        Ok(path) => window.paint_path(path, color),
        Err(error) => log::error!("a brood's path didn't build: {error:?}"),
    }
}

/// "Forked from" a sandbox's source, which opens it, or the word that it's
/// gone, on a branch like the lineage's on the VMs page.
fn forked_from(source: Source, colors: &Colors, cx: &Context<Shell>) -> Div {
    let colors = *colors;
    let line = div()
        .flex()
        .items_center()
        .gap(px(6.))
        .min_w_0()
        .text_size(px(13.))
        .child(
            div()
                .flex_none()
                .ml(px(3.5))
                .mb(px(5.))
                .w(px(8.))
                .h(px(8.))
                .border_l_1()
                .border_b_1()
                .rounded_bl(px(4.))
                .border_color(colors.line_strong),
        )
        .child(
            div()
                .flex_none()
                .text_color(colors.faint)
                .child("Forked from"),
        );
    match source {
        Source::Vm(source) => {
            let id = source.id;
            line.child(widgets::led(vm_status(&source.status).0, &colors))
                .child(
                    div()
                        .id("source")
                        .min_w_0()
                        .truncate()
                        .text_color(colors.muted)
                        .cursor_pointer()
                        .hover(move |style| style.text_color(colors.accent))
                        .on_click(cx.listener(move |this, _, _, cx| this.open_vm(id, cx)))
                        .child(source.name.clone()),
                )
        }
        Source::Deleted(_) => line
            .child(widgets::led(Tone::Unknown, &colors))
            .child(div().text_color(colors.muted).child("a deleted VM")),
    }
}

/// A sandbox: a ring counting down its idle timeout, what it runs, and what
/// to do with it.
fn card(
    vm: &Vm,
    timeout: i64,
    fleet: &Fleet,
    store: &Store,
    now: DateTime<Utc>,
    colors: &Colors,
    cx: &Context<Shell>,
) -> AnyElement {
    let colors = *colors;
    let id = vm.id;
    let (tone, word) = vm_status(&vm.status);
    let left = (timeout - (now - vm.last_activity_at).num_seconds()).max(0);
    let (fraction, color, middle, line) = match vm.status {
        VmStatus::Running => {
            // The API holds a timeout to at least a second.
            let fraction = left as f32 / timeout as f32;
            let color = match fraction {
                0.25.. => colors.accent,
                0.1.. => colors.hold,
                _ => colors.fault,
            };
            let line = match left {
                0 => format!("Idle for {}: due for deletion.", format::duration(timeout)),
                _ => format!(
                    "Deleted in {} unless something calls it.",
                    format::duration(left)
                ),
            };
            (
                fraction,
                color,
                div().child(format::countdown(left)).into_any_element(),
                line,
            )
        }
        VmStatus::Suspended => (
            1.,
            colors.hold.opacity(0.5),
            widgets::led(tone, &colors),
            "Suspended while idle. A call wakes it.".to_string(),
        ),
        _ => (
            0.,
            colors.line,
            widgets::led(tone, &colors),
            vm_status_help(&vm.status).to_string(),
        ),
    };

    let controls = match store.actions.get(&id) {
        Some(ActionState::Running(action)) => div()
            .text_size(px(13.))
            .text_color(colors.muted)
            .child(widgets::status(Tone::Busy, action.progress(), &colors)),
        state => div()
            .flex()
            .flex_col()
            .gap(px(10.))
            .when(
                matches!(vm.status, VmStatus::Running | VmStatus::Suspended),
                |controls| {
                    controls.child(
                        div()
                            .flex()
                            .gap(px(8.))
                            .child(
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
                                .on_click(cx.listener(
                                    move |this, _, _, cx| {
                                        this.store.update(cx, |store, cx| {
                                            store.act(id, VmAction::KeepAlive, cx)
                                        })
                                    },
                                )),
                            )
                            .when(vm.status == VmStatus::Running && vm.guest_agent, |row| {
                                row.child(
                                    widgets::button("fork", "Fork", ButtonKind::Secondary, &colors)
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.store.update(cx, |store, cx| {
                                                store.act(id, VmAction::Fork(1), cx)
                                            })
                                        })),
                                )
                            }),
                    )
                },
            )
            .children(match state {
                Some(ActionState::Failed { action, message }) => Some(
                    div()
                        .id("failure")
                        .text_size(px(13.))
                        .text_color(colors.fault)
                        .cursor_pointer()
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.store.update(cx, |store, cx| store.dismiss(id, cx))
                        }))
                        .child(format!("{} didn't work: {message}", action.label())),
                ),
                _ => None,
            }),
    };

    let card = div()
        .id(ElementId::Name(format!("sandbox-{id}").into()))
        .w(px(300.))
        .p(px(16.))
        .flex()
        .flex_col()
        .gap(px(12.))
        .rounded(px(12.))
        .border_1()
        .border_color(colors.line)
        .bg(colors.raised)
        .shadow(vec![
            BoxShadow::new(px(0.), px(1.), colors.shadow.opacity(0.6)).blur_radius(px(2.)),
        ])
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(14.))
                .child(
                    div()
                        .relative()
                        .size(px(RING))
                        .flex_none()
                        .child(widgets::ring(
                            fraction,
                            color,
                            colors.line,
                            px(RING),
                            px(4.),
                        ))
                        .child(
                            div()
                                .absolute()
                                .top(px(0.))
                                .left(px(0.))
                                .size_full()
                                .flex()
                                .items_center()
                                .justify_center()
                                .text_size(px(12.))
                                .font_weight(FontWeight::MEDIUM)
                                .child(middle),
                        ),
                )
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(3.))
                        .min_w_0()
                        .child(
                            div()
                                .id("name")
                                .text_size(px(15.))
                                .font_weight(FontWeight::SEMIBOLD)
                                .truncate()
                                .cursor_pointer()
                                .hover(move |style| style.text_color(colors.accent))
                                .on_click(cx.listener(move |this, _, _, cx| this.open_vm(id, cx)))
                                .child(vm.name.clone()),
                        )
                        .child(
                            div()
                                .text_size(px(13.))
                                .text_color(colors.muted)
                                .truncate()
                                .child(format!(
                                    "{word} on {}",
                                    fleet.host_name(vm.host_id).unwrap_or("no host")
                                )),
                        ),
                ),
        )
        .children(
            fleet
                .source(vm)
                .map(|source| forked_from(source, &colors, cx)),
        )
        .children(vm.image_ref.as_ref().map(|image| {
            widgets::mono(image.clone())
                .text_size(px(12.))
                .text_color(colors.faint)
                .truncate()
        }))
        .child(
            div()
                .text_size(px(13.))
                .text_color(colors.muted)
                .child(line),
        )
        .child(controls);

    match store.changed.get(&id) {
        Some(seq) => card
            .with_animation(
                ElementId::Name(format!("sandbox-flash-{id}-{seq}").into()),
                Animation::new(Duration::from_millis(1400)).with_easing(ease_out_quint()),
                move |card, delta| {
                    card.border_color(widgets::flash(colors.line, colors.accent, delta))
                },
            )
            .into_any_element(),
        None => card.into_any_element(),
    }
}
