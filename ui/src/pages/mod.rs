//! The pages, and the screens shown instead of them while there's no fleet
//! to show.

pub mod hosts;
pub mod overview;
pub mod sandboxes;
pub mod vms;

use crate::{
    api::ApiError,
    shell::Shell,
    theme::{Colors, DISPLAY, Tone},
    widgets::{self, ButtonKind},
};
use gpui::{
    AnyElement, Context, Div, FontWeight, IntoElement, ParentElement, Styled, div, prelude::*, px,
};
use qarax_api::vms::Hypervisor;

pub fn header(title: &'static str, summary: String, colors: &Colors) -> Div {
    div()
        .flex()
        .flex_col()
        .gap(px(6.))
        .child(
            div()
                .font_family(DISPLAY)
                .text_size(px(28.))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(colors.ink)
                .child(title),
        )
        .child(
            div()
                .text_size(px(14.))
                .text_color(colors.muted)
                .child(summary),
        )
}

pub fn empty(title: &'static str, body: String, colors: &Colors) -> Div {
    div()
        .flex()
        .flex_col()
        .gap(px(4.))
        .py(px(28.))
        .px(px(20.))
        .rounded(px(10.))
        .border_1()
        .border_dashed()
        .border_color(colors.line_strong)
        .child(div().font_weight(FontWeight::SEMIBOLD).child(title))
        .child(
            div()
                .text_size(px(13.))
                .text_color(colors.muted)
                .child(body),
        )
}

pub fn hypervisor(hypervisor: &Hypervisor) -> &'static str {
    match hypervisor {
        Hypervisor::CloudHv => "Cloud Hypervisor",
        Hypervisor::Firecracker => "Firecracker",
    }
}

pub fn plural(count: usize, one: &str, many: &str) -> String {
    format!("{count} {}", if count == 1 { one } else { many })
}

/// A screen in the middle of the page, for when there's nothing else to show.
fn centered(content: Div) -> AnyElement {
    div()
        .size_full()
        .flex()
        .items_center()
        .justify_center()
        .child(content.max_w(px(440.)))
        .into_any_element()
}

pub fn connecting(server: &str, colors: &Colors) -> AnyElement {
    centered(
        div()
            .text_color(colors.muted)
            .child(widgets::status(Tone::Busy, "Connecting", colors).text_size(px(15.)))
            .child(
                widgets::mono(server.to_string())
                    .mt(px(6.))
                    .text_color(colors.faint),
            ),
    )
}

pub fn signed_out(server: &str, colors: &Colors) -> AnyElement {
    #[cfg(not(target_family = "wasm"))]
    let how = "Set a token with qarax configure, or QARAX_TOKEN, and open the app again: it signs in the way the CLI does.";
    #[cfg(target_family = "wasm")]
    let how = "Sign in again from qarax's web UI; this page uses the same token.";
    centered(
        div()
            .flex()
            .flex_col()
            .gap(px(8.))
            .child(
                div()
                    .text_size(px(20.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .child("Sign in to qarax"),
            )
            .child(
                div()
                    .text_color(colors.muted)
                    .child(format!("{server} didn't accept the token. {how}")),
            ),
    )
}

pub fn unreachable(
    server: &str,
    error: &ApiError,
    colors: &Colors,
    cx: &Context<Shell>,
) -> AnyElement {
    centered(
        div()
            .flex()
            .flex_col()
            .gap(px(10.))
            .child(
                div()
                    .text_size(px(20.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .child("Can't reach qarax"),
            )
            .child(
                div()
                    .text_color(colors.muted)
                    .child(format!("Nothing answered at {server}.")),
            )
            .child(widgets::mono(error.to_string()).text_color(colors.faint))
            .child(div().pt(px(8.)).child(
                widgets::button("retry", "Try again", ButtonKind::Primary, colors).on_click(
                    cx.listener(|this, _, _, cx| {
                        this.store.update(cx, |store, cx| store.reload(cx))
                    }),
                ),
            )),
    )
}

/// Over a page whose last reload failed: what's shown may be out of date.
pub fn stale(error: &ApiError, colors: &Colors, cx: &Context<Shell>) -> Div {
    div()
        .flex()
        .items_center()
        .justify_between()
        .gap(px(12.))
        .px(px(20.))
        .py(px(8.))
        .bg(colors.hold.opacity(0.1))
        .border_b_1()
        .border_color(colors.hold.opacity(0.3))
        .text_size(px(13.))
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(8.))
                .min_w_0()
                .child(widgets::led(Tone::Hold, colors))
                .child(
                    div()
                        .truncate()
                        .child(format!("Showing what qarax last reported. {error}")),
                ),
        )
        .child(
            widgets::button("retry-stale", "Reload", ButtonKind::Secondary, colors)
                .h(px(26.))
                .on_click(cx.listener(|this, _, _, cx| {
                    this.store.update(cx, |store, cx| store.reload(cx))
                })),
        )
}
