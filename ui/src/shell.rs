//! The window: its frame, the sidebar, and the page the route names.

use crate::{
    api::ApiError,
    pages::{self, vms::VmFilter},
    store::{Live, Remote, Store},
    theme::{self, Colors, SANS, Theme, Tone},
    widgets::{self, ButtonKind},
};
use gpui::{
    AnyElement, App, Bounds, Context, CursorStyle, Decorations, Div, Entity, FocusHandle,
    FontWeight, HitboxBehavior, InteractiveElement, IntoElement, KeyBinding, MouseButton,
    ParentElement, Pixels, Point, Render, ResizeEdge, Role, ScrollStrategy, Size, Styled,
    Subscription, Task, UniformListScrollHandle, Window, actions, canvas, div, point, prelude::*,
    px, svg, transparent_black,
};
use std::time::Duration;
use uuid::Uuid;

actions!(
    qarax,
    [
        GoOverview,
        GoVms,
        GoSandboxes,
        GoHosts,
        SelectNext,
        SelectPrevious,
        CloseDetail
    ]
);

/// The keys that go to each page, in the sidebar's order: the platform's
/// primary modifier and 1-4.
#[cfg(target_os = "macos")]
const PAGE_KEYS: [&str; 4] = ["cmd-1", "cmd-2", "cmd-3", "cmd-4"];
#[cfg(not(target_os = "macos"))]
const PAGE_KEYS: [&str; 4] = ["ctrl-1", "ctrl-2", "ctrl-3", "ctrl-4"];

/// How often the sandboxes' idle rings move on.
const TICK: Duration = Duration::from_secs(1);

pub fn bind_keys(cx: &mut App) {
    cx.bind_keys([
        KeyBinding::new(PAGE_KEYS[0], GoOverview, Some("Shell")),
        KeyBinding::new(PAGE_KEYS[1], GoVms, Some("Shell")),
        KeyBinding::new(PAGE_KEYS[2], GoSandboxes, Some("Shell")),
        KeyBinding::new(PAGE_KEYS[3], GoHosts, Some("Shell")),
        KeyBinding::new("down", SelectNext, Some("Shell")),
        KeyBinding::new("j", SelectNext, Some("Shell")),
        KeyBinding::new("up", SelectPrevious, Some("Shell")),
        KeyBinding::new("k", SelectPrevious, Some("Shell")),
        KeyBinding::new("escape", CloseDetail, Some("Shell")),
    ]);
}

#[derive(Clone, Debug, PartialEq)]
pub enum Route {
    Overview,
    Vms { selected: Option<Uuid> },
    Sandboxes,
    Hosts,
}

impl Route {
    /// The VM whose I/O the page shows: the one open on the VMs page.
    fn watched(&self) -> Option<Uuid> {
        match self {
            Route::Vms { selected } => *selected,
            Route::Overview | Route::Sandboxes | Route::Hosts => None,
        }
    }
}

pub struct Shell {
    pub(crate) store: Entity<Store>,
    pub(crate) route: Route,
    pub(crate) vm_filter: VmFilter,
    pub(crate) vm_scroll: UniformListScrollHandle,
    /// The VM whose delete waits for a second click.
    pub(crate) confirming_delete: Option<Uuid>,
    /// How many forks the VM detail's Fork makes.
    pub(crate) fork_count: u32,
    focus: FocusHandle,
    _subscriptions: Vec<Subscription>,
    _tick: Task<()>,
}

/// Room around a window that draws its own frame, for its shadow and for
/// grabbing its edges.
const INSET: Pixels = px(10.);

impl Shell {
    pub fn new(
        store: Entity<Store>,
        route: Route,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let choice = cx.global::<Theme>().choice;
        cx.set_global(Theme::new(choice, window.appearance()));
        let focus = cx.focus_handle();
        window.focus(&focus, cx);
        store.update(cx, |store, cx| store.watch(route.watched(), cx));
        Self {
            _subscriptions: vec![
                cx.observe(&store, |_, _, cx| cx.notify()),
                cx.observe_window_appearance(window, |_, window, cx| {
                    let choice = cx.global::<Theme>().choice;
                    cx.set_global(Theme::new(choice, window.appearance()));
                    cx.notify();
                }),
            ],
            store,
            route,
            vm_filter: VmFilter::All,
            vm_scroll: UniformListScrollHandle::new(),
            confirming_delete: None,
            fork_count: 1,
            focus,
            _tick: cx.spawn(async move |this, cx| {
                loop {
                    cx.background_executor().timer(TICK).await;
                    let ticked = this.update(cx, |shell, cx| {
                        if shell.route == Route::Sandboxes {
                            cx.notify();
                        }
                    });
                    if ticked.is_err() {
                        return;
                    }
                }
            }),
        }
    }

    pub(crate) fn navigate(&mut self, route: Route, cx: &mut Context<Self>) {
        self.store
            .update(cx, |store, cx| store.watch(route.watched(), cx));
        self.route = route;
        self.confirming_delete = None;
        cx.notify();
    }

    /// Shows a VM on the VMs page, scrolled into view.
    pub(crate) fn open_vm(&mut self, id: Uuid, cx: &mut Context<Self>) {
        let store = self.store.read(cx);
        if let Some(fleet) = store.fleet.data() {
            let shown = pages::vms::visible(fleet, self.vm_filter);
            match shown.iter().position(|vm| vm.id == id) {
                Some(index) => self.vm_scroll.scroll_to_item(index, ScrollStrategy::Center),
                None => {
                    self.vm_filter = VmFilter::All;
                    if let Some(index) = fleet.vms.iter().position(|vm| vm.id == id) {
                        self.vm_scroll.scroll_to_item(index, ScrollStrategy::Center);
                    }
                }
            }
        }
        self.navigate(Route::Vms { selected: Some(id) }, cx);
    }

    fn step(&mut self, step: isize, cx: &mut Context<Self>) {
        let Route::Vms { selected } = self.route else {
            return;
        };
        let store = self.store.read(cx);
        let Some(fleet) = store.fleet.data() else {
            return;
        };
        let shown = pages::vms::visible(fleet, self.vm_filter);
        if shown.is_empty() {
            return;
        }
        let index = match selected.and_then(|id| shown.iter().position(|vm| vm.id == id)) {
            Some(index) => (index as isize + step).clamp(0, shown.len() as isize - 1) as usize,
            None => 0,
        };
        let id = shown[index].id;
        self.vm_scroll.scroll_to_item(index, ScrollStrategy::Center);
        self.navigate(Route::Vms { selected: Some(id) }, cx);
    }

    fn cycle_appearance(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let choice = cx.global::<Theme>().choice.next();
        cx.set_global(Theme::new(choice, window.appearance()));
        cx.notify();
    }

    fn sidebar(&self, colors: &Colors, decorations: Decorations, cx: &Context<Self>) -> Div {
        let store = self.store.read(cx);
        let counts = store.fleet.data().map(|fleet| {
            (
                fleet.vms.len(),
                fleet.sandboxes().count(),
                fleet.hosts.len(),
            )
        });
        let (live_tone, live_word) = match store.live {
            Live::Open => (Tone::Run, "Live"),
            Live::Connecting => (Tone::Busy, "Connecting…"),
            Live::Retrying => (Tone::Busy, "Reconnecting…"),
        };
        let server = store
            .server()
            .trim_start_matches("https://")
            .trim_start_matches("http://")
            .to_string();
        let choice = cx.global::<Theme>().choice;
        let nav = [
            ("nav-overview", "Overview", None, Route::Overview),
            (
                "nav-vms",
                "VMs",
                counts.map(|c| c.0),
                Route::Vms { selected: None },
            ),
            (
                "nav-sandboxes",
                "Sandboxes",
                counts.map(|c| c.1),
                Route::Sandboxes,
            ),
            ("nav-hosts", "Hosts", counts.map(|c| c.2), Route::Hosts),
        ];

        div()
            .w(px(228.))
            .flex_none()
            .h_full()
            .flex()
            .flex_col()
            .px(px(12.))
            .pb(px(14.))
            .child(
                div()
                    .h(px(60.))
                    .flex()
                    .items_center()
                    .gap(px(10.))
                    .px(px(6.))
                    .when(cfg!(target_os = "macos"), |brand| brand.pl(px(76.)))
                    .when(matches!(decorations, Decorations::Client { .. }), |brand| {
                        brand.on_mouse_down(MouseButton::Left, |event, window, _| {
                            if event.click_count == 2 {
                                window.zoom_window();
                            } else {
                                window.start_window_move();
                            }
                        })
                    })
                    .child(
                        div()
                            .size(px(24.))
                            .rounded(px(7.))
                            .bg(colors.accent)
                            .flex()
                            .items_center()
                            .justify_center()
                            .text_color(colors.on_accent)
                            .text_size(px(16.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .pb(px(2.))
                            .child("q"),
                    )
                    .child(
                        div()
                            .text_size(px(16.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .child("qarax"),
                    ),
            )
            .child(
                div()
                    .id("nav")
                    .flex()
                    .flex_col()
                    .gap(px(2.))
                    .role(Role::Navigation)
                    .children(nav.into_iter().map(|(id, label, count, route)| {
                        let current =
                            std::mem::discriminant(&route) == std::mem::discriminant(&self.route);
                        let colors = *colors;
                        div()
                            .id(id)
                            .h(px(32.))
                            .px(px(10.))
                            .rounded(px(8.))
                            .flex()
                            .items_center()
                            .justify_between()
                            .text_size(px(13.5))
                            .cursor_pointer()
                            .role(Role::Link)
                            .aria_label(label)
                            .map(|item| {
                                if current {
                                    item.bg(colors.raised)
                                        .text_color(colors.ink)
                                        .font_weight(FontWeight::MEDIUM)
                                        .shadow(
                                            widgets::soft_shadow(&colors)
                                                .into_iter()
                                                .take(1)
                                                .collect(),
                                        )
                                } else {
                                    item.text_color(colors.muted).hover(move |style| {
                                        style.bg(colors.hover).text_color(colors.ink)
                                    })
                                }
                            })
                            .on_click(
                                cx.listener(move |this, _, _, cx| this.navigate(route.clone(), cx)),
                            )
                            .child(label)
                            .children(count.map(|count| {
                                div()
                                    .text_size(px(12.))
                                    .text_color(colors.faint)
                                    .child(count.to_string())
                            }))
                    })),
            )
            .child(div().flex_1())
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(10.))
                    .px(px(6.))
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(4.))
                            .text_size(px(12.5))
                            .child(
                                widgets::status(live_tone, live_word, colors)
                                    .text_color(colors.muted),
                            )
                            .child(widgets::mono(server).text_color(colors.faint).truncate()),
                    )
                    .child(
                        widgets::button(
                            "appearance",
                            format!("Appearance: {}", choice.label()),
                            ButtonKind::Quiet,
                            colors,
                        )
                        .h(px(26.))
                        .px(px(0.))
                        .justify_start()
                        .text_size(px(12.))
                        .on_click(
                            cx.listener(|this, _, window, cx| this.cycle_appearance(window, cx)),
                        ),
                    ),
            )
    }

    fn titlebar(&self, colors: &Colors, decorations: Decorations) -> Option<Div> {
        let Decorations::Client { .. } = decorations else {
            return None;
        };
        let control = |id: &'static str, icon: &'static str, label: &'static str| {
            let colors = *colors;
            div()
                .id(id)
                .size(px(28.))
                .rounded(px(7.))
                .flex()
                .items_center()
                .justify_center()
                .cursor_pointer()
                .role(Role::Button)
                .aria_label(label)
                .hover(move |style| style.bg(colors.hover))
                .child(svg().path(icon).size(px(14.)).text_color(colors.muted))
        };
        Some(
            div()
                .h(px(40.))
                .flex_none()
                .flex()
                .items_center()
                .pr(px(8.))
                .child(div().flex_1().h_full().on_mouse_down(
                    MouseButton::Left,
                    |event, window, _| {
                        if event.click_count == 2 {
                            window.zoom_window();
                        } else {
                            window.start_window_move();
                        }
                    },
                ))
                .child(
                    div()
                        .flex()
                        .gap(px(4.))
                        .child(
                            control("minimize", "icons/minimize.svg", "Minimize")
                                .on_click(|_, window, _| window.minimize_window()),
                        )
                        .child(
                            control("maximize", "icons/maximize.svg", "Maximize")
                                .on_click(|_, window, _| window.zoom_window()),
                        )
                        .child(
                            control("close", "icons/close.svg", "Close")
                                .on_click(|_, window, _| window.remove_window()),
                        ),
                ),
        )
    }

    fn page(&self, colors: &Colors, cx: &Context<Self>) -> AnyElement {
        let store = self.store.read(cx);
        let server = store.server();
        match &store.fleet {
            Remote::Loading => pages::connecting(server, colors),
            Remote::Failed(ApiError::Unauthorized) => pages::signed_out(server, colors),
            Remote::Failed(error) => pages::unreachable(server, error, colors, cx),
            Remote::Ready(fleet) | Remote::Stale(fleet, _) => {
                let stale = match &store.fleet {
                    Remote::Stale(_, error) => Some(error),
                    _ => None,
                };
                let page = match &self.route {
                    Route::Overview => pages::overview::render(store, fleet, colors, cx),
                    Route::Vms { selected } => {
                        pages::vms::render(self, store, fleet, *selected, colors, cx)
                    }
                    Route::Sandboxes => pages::sandboxes::render(store, fleet, colors, cx),
                    Route::Hosts => pages::hosts::render(store, fleet, colors, cx),
                };
                div()
                    .size_full()
                    .flex()
                    .flex_col()
                    .children(stale.map(|error| pages::stale(error, colors, cx)))
                    .child(div().flex_1().min_h_0().child(page))
                    .into_any_element()
            }
        }
    }
}

impl Render for Shell {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let colors = theme::colors(cx);
        let decorations = window.window_decorations();
        let body = div()
            .key_context("Shell")
            .track_focus(&self.focus)
            .on_action(
                cx.listener(|this, _: &GoOverview, _, cx| this.navigate(Route::Overview, cx)),
            )
            .on_action(cx.listener(|this, _: &GoVms, _, cx| {
                this.navigate(Route::Vms { selected: None }, cx)
            }))
            .on_action(
                cx.listener(|this, _: &GoSandboxes, _, cx| this.navigate(Route::Sandboxes, cx)),
            )
            .on_action(cx.listener(|this, _: &GoHosts, _, cx| this.navigate(Route::Hosts, cx)))
            .on_action(cx.listener(|this, _: &SelectNext, _, cx| this.step(1, cx)))
            .on_action(cx.listener(|this, _: &SelectPrevious, _, cx| this.step(-1, cx)))
            .on_action(cx.listener(|this, _: &CloseDetail, _, cx| {
                if let Route::Vms { selected: Some(_) } = this.route {
                    this.navigate(Route::Vms { selected: None }, cx);
                }
            }))
            .size_full()
            .flex()
            .bg(colors.base)
            .font_family(SANS)
            .text_color(colors.ink)
            .text_size(px(14.))
            .child(self.sidebar(&colors, decorations, cx))
            .child(
                div().flex_1().min_w_0().h_full().p(px(8.)).pl_0().child(
                    div()
                        .size_full()
                        .flex()
                        .flex_col()
                        .bg(colors.raised)
                        .rounded(px(12.))
                        .border_1()
                        .border_color(colors.line)
                        .shadow(widgets::soft_shadow(&colors))
                        .overflow_hidden()
                        .children(self.titlebar(&colors, decorations))
                        .child(div().flex_1().min_h_0().child(self.page(&colors, cx))),
                ),
            );
        frame(body, decorations, &colors, window)
    }
}

/// A window that draws its own frame (most Wayland compositors leave that
/// to the app): rounded corners, a shadow, and edges to resize it by.
fn frame(body: Div, decorations: Decorations, colors: &Colors, window: &mut Window) -> AnyElement {
    let Decorations::Client { tiling } = decorations else {
        return body.into_any_element();
    };
    window.set_client_inset(INSET);
    let rounding = px(12.);
    div()
        .id("frame")
        .size_full()
        .bg(transparent_black())
        .child(
            canvas(
                |_, window, _| {
                    window.insert_hitbox(
                        Bounds::new(
                            point(px(0.), px(0.)),
                            window.window_bounds().get_bounds().size,
                        ),
                        HitboxBehavior::Normal,
                    )
                },
                |_, hitbox, window, _| {
                    let size = window.window_bounds().get_bounds().size;
                    let Some(edge) = resize_edge(window.mouse_position(), size) else {
                        return;
                    };
                    let cursor = match edge {
                        ResizeEdge::Top | ResizeEdge::Bottom => CursorStyle::ResizeUpDown,
                        ResizeEdge::Left | ResizeEdge::Right => CursorStyle::ResizeLeftRight,
                        ResizeEdge::TopLeft | ResizeEdge::BottomRight => {
                            CursorStyle::ResizeUpLeftDownRight
                        }
                        ResizeEdge::TopRight | ResizeEdge::BottomLeft => {
                            CursorStyle::ResizeUpRightDownLeft
                        }
                    };
                    window.set_cursor_style(cursor, &hitbox);
                },
            )
            .size_full()
            .absolute(),
        )
        .when(!tiling.top, |frame| frame.pt(INSET))
        .when(!tiling.bottom, |frame| frame.pb(INSET))
        .when(!tiling.left, |frame| frame.pl(INSET))
        .when(!tiling.right, |frame| frame.pr(INSET))
        .on_mouse_move(|_, window, _| window.refresh())
        .on_mouse_down(MouseButton::Left, |event, window, _| {
            let size = window.window_bounds().get_bounds().size;
            if let Some(edge) = resize_edge(event.position, size) {
                window.start_window_resize(edge);
            }
        })
        .child(
            body.cursor(CursorStyle::Arrow)
                .border_color(colors.line_strong)
                .when(!(tiling.top || tiling.left), |body| {
                    body.rounded_tl(rounding)
                })
                .when(!(tiling.top || tiling.right), |body| {
                    body.rounded_tr(rounding)
                })
                .when(!(tiling.bottom || tiling.left), |body| {
                    body.rounded_bl(rounding)
                })
                .when(!(tiling.bottom || tiling.right), |body| {
                    body.rounded_br(rounding)
                })
                .when(!tiling.top, |body| body.border_t_1())
                .when(!tiling.bottom, |body| body.border_b_1())
                .when(!tiling.left, |body| body.border_l_1())
                .when(!tiling.right, |body| body.border_r_1())
                .when(!tiling.is_tiled(), |body| {
                    body.shadow(vec![
                        gpui::BoxShadow::new(px(0.), px(2.), colors.shadow)
                            .blur_radius(INSET / 1.5),
                    ])
                })
                .on_mouse_move(|_, _, cx| cx.stop_propagation()),
        )
        .into_any_element()
}

fn resize_edge(position: Point<Pixels>, size: Size<Pixels>) -> Option<ResizeEdge> {
    let top = position.y < INSET;
    let bottom = position.y > size.height - INSET;
    let left = position.x < INSET;
    let right = position.x > size.width - INSET;
    Some(match (top, bottom, left, right) {
        (true, _, true, _) => ResizeEdge::TopLeft,
        (true, _, _, true) => ResizeEdge::TopRight,
        (_, true, true, _) => ResizeEdge::BottomLeft,
        (_, true, _, true) => ResizeEdge::BottomRight,
        (true, ..) => ResizeEdge::Top,
        (_, true, ..) => ResizeEdge::Bottom,
        (_, _, true, _) => ResizeEdge::Left,
        (_, _, _, true) => ResizeEdge::Right,
        _ => return None,
    })
}
