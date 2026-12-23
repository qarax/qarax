//! The sign-in form, for where the UI asks for a token itself: the browser.

use crate::{
    store::{Remote, Store},
    theme::{self, Colors},
    widgets::{self, ButtonKind},
};
use gpui::{
    Context, Entity, FontWeight, IntoElement, ParentElement, Render, Role, Styled, Subscription,
    Window, div, prelude::*, px, relative,
};
use gpui_base::input::{Input, InputAccessibility, InputEvent, InputState};

pub struct SignInForm {
    store: Entity<Store>,
    input: Entity<InputState>,
    /// Saves the token for the next time.
    keep: fn(&str),
    _subscriptions: [Subscription; 2],
}

impl SignInForm {
    pub fn new(
        store: Entity<Store>,
        keep: fn(&str),
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let input = cx.new(|cx| {
            let mut input = InputState::new(window, cx).masked(true).context_menu(false);
            input.set_accessibility(
                InputAccessibility::new(Some(Role::PasswordInput))
                    .with_label(Some("API token".into())),
            );
            input
        });
        input.update(cx, |input, cx| input.focus(window, cx));
        Self {
            _subscriptions: [
                cx.observe(&store, |_, _, cx| cx.notify()),
                cx.subscribe_in(&input, window, |this, _, event, window, cx| match event {
                    InputEvent::PressEnter { .. } => this.submit(window, cx),
                    InputEvent::Change | InputEvent::Focus | InputEvent::Blur => {}
                }),
            ],
            store,
            input,
            keep,
        }
    }

    /// Tries the token typed. The store's answer decides what's next: the
    /// pages, or this form again.
    fn submit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let typed = self.input.read(cx).value();
        let token = typed.trim();
        if token.is_empty() {
            return;
        }
        (self.keep)(token);
        self.store.update(cx, |store, cx| store.sign_in(token, cx));
        // Empty for another, should the server refuse this one.
        self.input
            .update(cx, |input, cx| input.set_value("", window, cx));
    }

    fn message(&self, colors: &Colors, cx: &Context<Self>) -> impl IntoElement {
        let store = self.store.read(cx);
        let (color, message) = match &store.fleet {
            Remote::Failed(_) if store.has_token() => {
                (colors.fault, "Not accepted. Check it against AUTH_TOKENS.")
            }
            Remote::Failed(_) | Remote::Loading | Remote::Ready(_) | Remote::Stale(..) => (
                colors.faint,
                "An entry in AUTH_TOKENS, kept in this browser.",
            ),
        };
        div().text_size(px(12.5)).text_color(color).child(message)
    }
}

impl Render for SignInForm {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let colors = theme::colors(cx);
        self.input.update(cx, |input, _| {
            input.set_editor_style(widgets::input_style(&colors))
        });
        let store = self.store.read(cx);
        let submit = match store.fleet {
            Remote::Loading => "Signing in…",
            Remote::Ready(_) | Remote::Stale(..) | Remote::Failed(_) => "Sign in",
        };
        let card = div()
            .id("sign-in")
            .role(Role::Dialog)
            .aria_label("Sign in to qarax")
            .w(px(400.))
            .max_w(relative(0.9))
            .p(px(28.))
            .flex()
            .flex_col()
            .rounded(px(14.))
            .border_1()
            .border_color(colors.line)
            .bg(colors.raised)
            .shadow(widgets::soft_shadow(&colors))
            .child(widgets::mark(36., &colors))
            .child(
                div()
                    .mt(px(18.))
                    .text_size(px(20.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .child("Sign in to qarax"),
            )
            .child(
                widgets::mono(store.server().to_string())
                    .mt(px(4.))
                    .text_color(colors.muted)
                    .truncate(),
            )
            .child(
                div()
                    .mt(px(24.))
                    .text_size(px(13.))
                    .font_weight(FontWeight::MEDIUM)
                    .child("API token"),
            )
            .child(
                div()
                    .mt(px(8.))
                    .h(px(38.))
                    .flex()
                    .items_center()
                    .px(px(12.))
                    .rounded(px(9.))
                    .border_1()
                    .border_color(colors.accent)
                    .bg(colors.base)
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .h(px(22.))
                            .child(Input::new(&self.input)),
                    ),
            )
            .child(div().mt(px(8.)).child(self.message(&colors, cx)))
            .child(
                widgets::button("submit", submit, ButtonKind::Primary, &colors)
                    .mt(px(22.))
                    .h(px(36.))
                    .on_click(cx.listener(|this, _, window, cx| this.submit(window, cx))),
            );
        div()
            .size_full()
            .flex()
            .items_center()
            .justify_center()
            .pb(relative(0.08))
            .child(card)
    }
}

#[cfg(test)]
mod tests {
    use crate::{
        Api, Appearance, Connection, Route, Shell, SignIn, Store, Theme, shell, store::Remote,
    };
    use gpui::{
        AppContext as _, TestAppContext, WindowAppearance,
        http_client::{AsyncBody, FakeHttpClient, Response, StatusCode},
    };
    use serde_json::json;
    use std::cell::RefCell;

    thread_local! {
        static KEPT: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
    }

    /// A server with no hosts that takes one token, and a UI without one.
    #[gpui::test]
    fn asks_until_the_server_accepts_the_token(cx: &mut TestAppContext) {
        let client = FakeHttpClient::create(|request| async move {
            // Refuses to send what a header can't carry, as a browser does.
            let sent = request.headers().get("Authorization");
            let sent = sent.map(|value| value.to_str()).transpose()?;
            Ok(if sent == Some("Bearer right") {
                Response::new(AsyncBody::from(json!({ "items": [] }).to_string()))
            } else {
                Response::builder()
                    .status(StatusCode::UNAUTHORIZED)
                    .body(AsyncBody::empty())?
            })
        });
        cx.update(|cx| {
            cx.set_http_client(client);
            cx.set_global(Theme::new(Appearance::Light, WindowAppearance::Light));
            shell::init(cx);
        });
        let connection = Connection {
            server: "http://qarax.test".into(),
            token: None,
            sign_in: SignIn::Ask {
                keep: |token| KEPT.with_borrow_mut(|kept| kept.push(token.into())),
            },
        };
        let store =
            cx.update(|cx| cx.new(|cx| Store::new(Api::new(connection, cx.http_client()), cx)));
        let fleet = store.clone();
        let (shell, cx) =
            cx.add_window_view(|window, cx| Shell::new(store, Route::Overview, window, cx));
        let signed_in = |cx: &mut gpui::VisualTestContext| {
            fleet.read_with(cx, |store, _| matches!(store.fleet, Remote::Ready(_)))
        };
        cx.run_until_parked();

        // The form has the keyboard: the pages' keys (j and k, ctrl-2) type,
        // or do nothing. What no header can carry is refused like any other.
        for wrong in ["jk", "“right”"] {
            cx.simulate_input(wrong);
            cx.simulate_keystrokes("secondary-2 enter");
            assert!(!signed_in(cx), "{wrong}");
        }
        shell.read_with(cx, |shell, _| assert_eq!(shell.route, Route::Overview));
        // Each refusal leaves the field empty for the next.
        cx.simulate_input(" right ");
        cx.simulate_keystrokes("enter");
        assert!(signed_in(cx));
        KEPT.with_borrow(|kept| assert_eq!(*kept, ["jk", "“right”", "right"]));

        // And then the pages have it.
        cx.simulate_keystrokes("secondary-2");
        shell.read_with(cx, |shell, _| {
            assert_eq!(shell.route, Route::Vms { selected: None })
        });
    }
}
