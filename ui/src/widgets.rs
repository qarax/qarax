//! The UI's building blocks.

use crate::{
    store::MAX_FORKS,
    theme::{self, Colors, MONO, Tone},
};
use gpui::{
    Animation, AnimationExt as _, AnyElement, AnyView, App, AppContext as _, BoxShadow, Context,
    Div, ElementId, FontWeight, Hsla, IntoElement, LineCap, ParentElement, PathBuilder, PathStyle,
    Pixels, Point, Render, Role, SharedString, Stateful, StrokeOptions, Styled, Window, canvas,
    div, point, prelude::*, pulsating_between, px, relative,
};
use gpui_base::input::InputEditorStyle;
use std::{rc::Rc, time::Duration};

/// qarax's mark, `size` pixels wide.
pub fn mark(size: f32, colors: &Colors) -> Div {
    div()
        .size(px(size))
        .flex_none()
        .rounded(px(size * 0.29))
        .bg(colors.accent)
        .flex()
        .items_center()
        .justify_center()
        .text_color(colors.on_accent)
        .text_size(px(size * 2. / 3.))
        .font_weight(FontWeight::SEMIBOLD)
        .pb(px(size / 12.))
        .child("q")
}

/// The colours of a text input.
pub fn input_style(colors: &Colors) -> InputEditorStyle {
    InputEditorStyle {
        foreground: colors.ink,
        muted_foreground: colors.faint,
        selection: colors.accent.opacity(0.3),
        caret: colors.accent,
        ..Default::default()
    }
}

/// A status light. Its shape tells the tone as much as its colour does:
/// lit, pause bars, blinking, a square, unlit, dashed.
pub fn led(tone: Tone, colors: &Colors) -> AnyElement {
    let size = px(8.);
    let color = colors.tone(tone);
    match tone {
        Tone::Run => div()
            .size(size)
            .flex_none()
            .rounded_full()
            .bg(color)
            .shadow(vec![
                BoxShadow::new(px(0.), px(0.), color.opacity(0.55)).blur_radius(px(6.)),
            ])
            .into_any_element(),
        Tone::Hold => div()
            .flex()
            .flex_none()
            .gap(px(2.))
            .h(size)
            .child(div().w(px(3.)).h_full().rounded(px(1.)).bg(color))
            .child(div().w(px(3.)).h_full().rounded(px(1.)).bg(color))
            .into_any_element(),
        Tone::Busy => div()
            .size(size)
            .flex_none()
            .rounded_full()
            .bg(color)
            .with_animation(
                "busy-led",
                Animation::new(Duration::from_millis(1400))
                    .repeat()
                    .with_easing(pulsating_between(0.25, 1.0)),
                |led, delta| led.opacity(delta),
            )
            .into_any_element(),
        Tone::Fault => div()
            .size(size)
            .flex_none()
            .rounded(px(1.5))
            .bg(color)
            .into_any_element(),
        Tone::Off => div()
            .size(size)
            .flex_none()
            .rounded_full()
            .border_1()
            .border_color(color)
            .into_any_element(),
        Tone::Unknown => div()
            .size(size)
            .flex_none()
            .rounded_full()
            .border_1()
            .border_dashed()
            .border_color(color)
            .into_any_element(),
    }
}

/// A light and the word that says it.
pub fn status(tone: Tone, label: &'static str, colors: &Colors) -> Div {
    div()
        .flex()
        .items_center()
        .gap(px(8.))
        .whitespace_nowrap()
        .child(led(tone, colors))
        .child(label)
}

/// Text people paste into the CLI.
pub fn mono(text: impl Into<SharedString>) -> Div {
    div()
        .font_family(MONO)
        .font_weight(FontWeight::MEDIUM)
        .text_size(px(12.5))
        .child(text.into())
}

pub fn section(title: &'static str, colors: &Colors) -> Div {
    div().flex().flex_col().gap(px(12.)).child(
        div()
            .text_size(px(15.))
            .font_weight(FontWeight::SEMIBOLD)
            .text_color(colors.ink)
            .id(title)
            .role(Role::Heading)
            .child(title),
    )
}

/// How full something is: neutral until it's nearly full.
pub fn meter(used: f64, total: f64, colors: &Colors) -> Div {
    let fraction = if total > 0. {
        (used / total).clamp(0., 1.) as f32
    } else {
        0.
    };
    let fill = if fraction >= 0.95 {
        colors.fault
    } else if fraction >= 0.8 {
        colors.hold
    } else {
        colors.meter
    };
    div()
        .h(px(5.))
        .w_full()
        .rounded_full()
        .bg(colors.sunken)
        .child(div().h_full().w(relative(fraction)).rounded_full().bg(fill))
}

/// A labelled meter: "vCPUs  6 of 16".
pub fn capacity(label: &'static str, text: String, used: f64, total: f64, colors: &Colors) -> Div {
    div()
        .flex()
        .flex_col()
        .gap(px(6.))
        .child(
            div()
                .flex()
                .justify_between()
                .text_size(px(12.))
                .child(div().text_color(colors.muted).child(label))
                .child(div().text_color(colors.ink).child(text)),
        )
        .child(meter(used, total, colors))
}

/// A labelled value on a detail page.
pub fn fact(label: &'static str, value: impl IntoElement, colors: &Colors) -> Div {
    div()
        .flex()
        .flex_col()
        .gap(px(3.))
        .min_w_0()
        .child(
            div()
                .text_size(px(12.))
                .text_color(colors.faint)
                .child(label),
        )
        .child(
            div()
                .text_size(px(13.5))
                .text_color(colors.ink)
                .child(value),
        )
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum ButtonKind {
    Primary,
    Secondary,
    Danger,
    Quiet,
}

pub fn button(
    id: impl Into<ElementId>,
    label: impl Into<SharedString>,
    kind: ButtonKind,
    colors: &Colors,
) -> Stateful<Div> {
    let label = label.into();
    let colors = *colors;
    let button = div()
        .id(id)
        .flex()
        .flex_none()
        .items_center()
        .justify_center()
        .h(px(30.))
        .px(px(12.))
        .rounded(px(8.))
        .text_size(px(13.))
        .font_weight(FontWeight::MEDIUM)
        .cursor_pointer()
        .role(Role::Button)
        .aria_label(label.clone())
        .child(label);
    match kind {
        ButtonKind::Primary => button
            .bg(colors.accent)
            .text_color(colors.on_accent)
            .hover(|style| style.opacity(0.88)),
        ButtonKind::Secondary => button
            .bg(colors.raised)
            .border_1()
            .border_color(colors.line_strong)
            .text_color(colors.ink)
            .hover(move |style| style.bg(colors.hover)),
        ButtonKind::Danger => button
            .border_1()
            .border_color(colors.fault.opacity(0.45))
            .text_color(colors.fault)
            .hover(move |style| style.bg(colors.fault_soft)),
        ButtonKind::Quiet => button
            .text_color(colors.muted)
            .hover(move |style| style.bg(colors.hover).text_color(colors.ink)),
    }
}

/// A key to press, as a small cap.
pub fn key(label: &'static str, colors: &Colors) -> Div {
    div()
        .h(px(18.))
        .min_w(px(18.))
        .flex_none()
        .flex()
        .items_center()
        .justify_center()
        .px(px(5.))
        .rounded(px(5.))
        .border_1()
        .border_color(colors.line_strong)
        .bg(colors.base)
        .text_size(px(11.))
        .font_weight(FontWeight::MEDIUM)
        .text_color(colors.muted)
        .child(label)
}

/// How many forks to make, one more or fewer at a click. `on_step` gets the
/// new count.
pub fn fork_stepper(
    count: u32,
    colors: &Colors,
    on_step: impl Fn(&u32, &mut Window, &mut App) + 'static,
) -> Div {
    let colors = *colors;
    let on_step = Rc::new(on_step);
    let step = |id: &'static str, label: &'static str, help: &'static str, to: u32| {
        let enabled = (1..=MAX_FORKS).contains(&to);
        let on_step = on_step.clone();
        div()
            .id(id)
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
                    .on_click(move |_, window, cx| on_step(&to, window, cx))
            })
            .child(label)
    };
    div()
        .flex()
        .items_center()
        .h(px(30.))
        .rounded(px(8.))
        .border_1()
        .border_color(colors.line_strong)
        .overflow_hidden()
        .text_size(px(15.))
        .child(step("fork-fewer", "−", "One fork fewer", count - 1))
        .child(
            div()
                .w(px(26.))
                .flex()
                .justify_center()
                .text_size(px(13.))
                .font_weight(FontWeight::MEDIUM)
                .child(count.to_string()),
        )
        .child(step("fork-more", "+", "One fork more", count + 1))
}

/// Something to read before going on: a failure, or what's stale.
pub fn notice(
    tone: Tone,
    title: impl Into<SharedString>,
    body: impl Into<SharedString>,
    colors: &Colors,
) -> Div {
    let color = colors.tone(tone);
    div()
        .flex()
        .gap(px(10.))
        .p(px(12.))
        .rounded(px(10.))
        .border_1()
        .border_color(color.opacity(0.35))
        .bg(color.opacity(0.08))
        .child(div().pt(px(5.)).child(led(tone, colors)))
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(2.))
                .min_w_0()
                .child(
                    div()
                        .text_size(px(13.5))
                        .font_weight(FontWeight::SEMIBOLD)
                        .child(title.into()),
                )
                .child(
                    div()
                        .text_size(px(13.))
                        .text_color(colors.muted)
                        .child(body.into()),
                ),
        )
}

/// A hover tooltip: a line in bold, and an optional second line.
pub fn tooltip(
    title: impl Into<SharedString>,
    detail: Option<SharedString>,
) -> impl Fn(&mut Window, &mut App) -> AnyView + 'static {
    let title = title.into();
    move |_, cx| {
        let tip = Tip {
            title: title.clone(),
            detail: detail.clone(),
        };
        cx.new(|_| tip).into()
    }
}

struct Tip {
    title: SharedString,
    detail: Option<SharedString>,
}

impl Render for Tip {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let colors = theme::colors(cx);
        div()
            .font_family(theme::SANS)
            .px(px(10.))
            .py(px(6.))
            .rounded(px(8.))
            .bg(colors.raised)
            .border_1()
            .border_color(colors.line_strong)
            .shadow(vec![
                BoxShadow::new(px(0.), px(4.), colors.shadow).blur_radius(px(14.)),
            ])
            .text_size(px(12.5))
            .text_color(colors.ink)
            .child(
                div()
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(self.title.clone()),
            )
            .children(
                self.detail
                    .clone()
                    .map(|detail| div().text_color(colors.muted).child(detail)),
            )
    }
}

/// Lifts a panel off what's behind it.
pub fn soft_shadow(colors: &Colors) -> Vec<BoxShadow> {
    vec![
        BoxShadow::new(px(0.), px(1.), colors.shadow).blur_radius(px(2.)),
        BoxShadow::new(px(0.), px(8.), colors.shadow.opacity(0.5)).blur_radius(px(24.)),
    ]
}

/// A card's border and shadow: lit when the palette opened it.
pub fn marked<E: Styled>(card: E, selected: bool, colors: &Colors) -> E {
    if selected {
        card.border_color(colors.accent).shadow(vec![
            BoxShadow::new(px(0.), px(0.), colors.accent_soft).spread_radius(px(3.)),
            BoxShadow::new(px(0.), px(2.), colors.shadow).blur_radius(px(12.)),
        ])
    } else {
        card.border_color(colors.line).shadow(vec![
            BoxShadow::new(px(0.), px(1.), colors.shadow.opacity(0.6)).blur_radius(px(2.)),
        ])
    }
}

/// The colour a bay flashes from when its VM changes, fading into `rest`.
pub fn flash(rest: Hsla, color: Hsla, delta: f32) -> Hsla {
    rest.blend(color.opacity(1. - delta))
}

/// A countdown ring: what's left of a span, from 0 to 1, drawn clockwise
/// from the top over the ring's whole track.
pub fn ring(left: f32, color: Hsla, track: Hsla, size: Pixels, width: Pixels) -> impl IntoElement {
    let radius = (size - width) / 2.;
    canvas(
        |_, _, _| {},
        move |bounds, _, window, _| {
            let center = bounds.center();
            arc(window, center, radius, width, 1., track);
            if left > 0. {
                arc(window, center, radius, width, left.min(1.), color);
            }
        },
    )
    .size(size)
    .flex_none()
}

/// Strokes `turns` of a circle, clockwise from its top.
fn arc(
    window: &mut Window,
    center: Point<Pixels>,
    radius: Pixels,
    width: Pixels,
    turns: f32,
    color: Hsla,
) {
    let at = |turn: f32| {
        let angle = turn * std::f32::consts::TAU;
        point(
            center.x + radius * angle.sin(),
            center.y - radius * angle.cos(),
        )
    };
    let mut path = PathBuilder::stroke(width).with_style(PathStyle::Stroke(StrokeOptions {
        line_width: f32::from(width),
        line_cap: LineCap::Round,
        ..Default::default()
    }));
    path.move_to(at(0.));
    // An arc can't end where it starts, and one of half a turn could go
    // either way: draw by halves, `sweep` set for clockwise.
    let mut from = 0.;
    while from < turns {
        let to = (from + 0.5).min(turns);
        path.arc_to(point(radius, radius), px(0.), false, true, at(to));
        from = to;
    }
    match path.build() {
        Ok(path) => window.paint_path(path, color),
        Err(error) => log::error!("a ring's arc didn't build: {error:?}"),
    }
}

/// A place in a template pool: a member ready to hand out, one starting,
/// one that failed, or an empty socket the pool fills to keep its minimum.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Pod {
    Ready,
    Starting,
    Failed,
    Socket,
}

pub fn pod(pod: Pod, index: usize, colors: &Colors) -> AnyElement {
    let size = px(14.);
    match pod {
        Pod::Ready => div()
            .size(size)
            .flex_none()
            .rounded_full()
            .bg(colors.accent)
            .shadow(vec![
                BoxShadow::new(px(0.), px(0.), colors.accent.opacity(0.45)).blur_radius(px(6.)),
            ])
            .into_any_element(),
        Pod::Starting => div()
            .size(size)
            .flex_none()
            .flex()
            .items_center()
            .justify_center()
            .rounded_full()
            .border_1()
            .border_color(colors.accent)
            .child(
                div()
                    .size(px(6.))
                    .rounded_full()
                    .bg(colors.accent)
                    .with_animation(
                        ("pod-starting", index),
                        Animation::new(Duration::from_millis(1400))
                            .repeat()
                            .with_easing(pulsating_between(0.2, 1.0)),
                        |dot, delta| dot.opacity(delta),
                    ),
            )
            .into_any_element(),
        Pod::Failed => div()
            .size(size)
            .flex_none()
            .flex()
            .items_center()
            .justify_center()
            .child(div().size(px(10.)).rounded(px(2.)).bg(colors.fault))
            .into_any_element(),
        Pod::Socket => div()
            .size(size)
            .flex_none()
            .rounded_full()
            .border_1()
            .border_dashed()
            .border_color(colors.line_strong)
            .into_any_element(),
    }
}

/// Readings over time as a line over a soft fill, newest at the right edge,
/// scaled to the largest; `capacity` readings span the whole width.
pub fn sparkline(values: Vec<f32>, capacity: usize, color: Hsla) -> impl IntoElement {
    canvas(
        |_, _, _| {},
        move |bounds, _, window, _| {
            // A line needs two readings.
            if values.len() < 2 {
                return;
            }
            let top = values
                .iter()
                .copied()
                .fold(0., f32::max)
                .max(f32::MIN_POSITIVE);
            let step = bounds.size.width / (capacity - 1) as f32;
            let left = bounds.origin.x + bounds.size.width - step * (values.len() - 1) as f32;
            let bottom = bounds.origin.y + bounds.size.height;
            let at = |index: usize, value: f32| {
                point(
                    left + step * index as f32,
                    bottom - px(1.) - (bounds.size.height - px(3.)) * (value / top),
                )
            };
            let mut fill = PathBuilder::fill();
            fill.move_to(point(left, bottom));
            let mut line = PathBuilder::stroke(px(1.5));
            for (index, &value) in values.iter().enumerate() {
                fill.line_to(at(index, value));
                match index {
                    0 => line.move_to(at(index, value)),
                    _ => line.line_to(at(index, value)),
                }
            }
            fill.line_to(point(bounds.origin.x + bounds.size.width, bottom));
            fill.close();
            for (path, color) in [(fill, color.opacity(0.14)), (line, color)] {
                match path.build() {
                    Ok(path) => window.paint_path(path, color),
                    Err(error) => log::error!("a sparkline didn't build: {error:?}"),
                }
            }
        },
    )
    .w_full()
    .h(px(36.))
}
