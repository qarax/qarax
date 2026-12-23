//! The command palette: finds a VM, host or template pool by name, opens it,
//! or runs what's offered for a VM.

use crate::{
    find::{Found, find},
    shell::window_corners,
    store::{ActionState, Fleet, MAX_FORKS, Store, VmAction},
    theme::{self, Colors, Tone, host_status, vm_status},
    widgets::{self, ButtonKind},
};
use gpui::{
    Animation, AnimationExt as _, AnyElement, App, BoxShadow, Context, Div, Entity, EventEmitter,
    FontWeight, HighlightStyle, IntoElement, KeyBinding, MouseButton, ParentElement, Render, Role,
    ScrollStrategy, SharedString, Stateful, Styled, StyledText, Subscription,
    UniformListScrollHandle, Window, actions, div, ease_out_quint, prelude::*, px, relative, svg,
    uniform_list,
};
use gpui_base::input::{Input, InputAccessibility, InputEditorStyle, InputEvent, InputState};
use qarax_api::vms::Vm;
use std::{ops::Range, time::Duration};
use uuid::Uuid;

actions!(palette, [Next, Previous, ShowActions, Back, Close]);

/// The key that opens the palette, and closes it again.
#[cfg(target_os = "macos")]
pub const KEY: &str = "cmd-k";
#[cfg(not(target_os = "macos"))]
pub const KEY: &str = "ctrl-k";

/// [`KEY`], as the interface writes it.
#[cfg(target_os = "macos")]
pub const KEY_LABEL: &str = "⌘K";
#[cfg(not(target_os = "macos"))]
pub const KEY_LABEL: &str = "Ctrl K";

const FIND: &str = "Find a VM, host or template pool";
const ACT: &str = "Pick an action, or type how many forks to make";

const WIDTH: f32 = 620.;
const ROW: f32 = 52.;
/// The most rows shown at once; the rest scroll.
const SHOWN: usize = 7;

pub fn bind_keys(cx: &mut App) {
    cx.bind_keys([
        KeyBinding::new("down", Next, Some("Palette")),
        KeyBinding::new("up", Previous, Some("Palette")),
        KeyBinding::new("tab", ShowActions, Some("Palette")),
        KeyBinding::new("escape", Back, Some("Palette")),
        KeyBinding::new(KEY, Close, Some("Palette")),
    ]);
}

/// What the palette finds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Thing {
    Vm(Uuid),
    Host(Uuid),
    Pool(Uuid),
}

/// What it does with a VM.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Command {
    Open,
    Act(VmAction),
}

/// How the palette ended.
pub enum PaletteEvent {
    Closed,
    Open(Thing),
    Act(Uuid, VmAction),
}

/// What the input narrows down. Each step's selection is by what is
/// selected, not by its place, since the fleet changes underneath; without
/// one, or once it's gone, the first row is selected.
enum Step {
    Find {
        selected: Option<Thing>,
    },
    Act {
        vm: Uuid,
        selected: Option<Command>,
        /// What was typed to find the VM, for going back.
        typed: SharedString,
    },
}

pub struct Palette {
    store: Entity<Store>,
    input: Entity<InputState>,
    step: Step,
    scroll: UniformListScrollHandle,
    _subscriptions: [Subscription; 2],
}

impl EventEmitter<PaletteEvent> for Palette {}

impl Palette {
    pub fn new(store: Entity<Store>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let input = cx.new(|cx| {
            let mut input = InputState::new(window, cx)
                .placeholder(FIND)
                .context_menu(false);
            input.set_accessibility(
                InputAccessibility::new(Some(Role::SearchInput)).with_label(Some(FIND.into())),
            );
            input
        });
        input.update(cx, |input, cx| input.focus(window, cx));
        Self {
            _subscriptions: [
                cx.observe_in(&store, window, |this, _, window, cx| {
                    this.fleet_changed(window, cx)
                }),
                cx.subscribe_in(&input, window, |this, _, event, _, cx| match event {
                    InputEvent::Change => this.select_first(cx),
                    InputEvent::PressEnter { .. } => this.run(cx),
                    InputEvent::Focus | InputEvent::Blur => {}
                }),
            ],
            store,
            input,
            step: Step::Find { selected: None },
            scroll: UniformListScrollHandle::new(),
        }
    }

    fn typed(&self, cx: &App) -> SharedString {
        self.input.read(cx).value()
    }

    /// The VMs, hosts and pools whose names match what's typed.
    fn things(&self, cx: &App) -> Vec<Found<Thing>> {
        let Some(fleet) = self.store.read(cx).fleet.data() else {
            return Vec::new();
        };
        let vms = fleet.vms.iter().map(|vm| (Thing::Vm(vm.id), &*vm.name));
        let hosts = fleet
            .hosts
            .iter()
            .map(|unit| (Thing::Host(unit.host.id), &*unit.host.name));
        let pools = fleet
            .pools
            .iter()
            .map(|pool| (Thing::Pool(pool.id), &*pool.vm_template_name));
        find(&self.typed(cx), vms.chain(hosts).chain(pools))
    }

    /// The commands offered for a VM that match what's typed.
    fn commands(&self, vm: Uuid, cx: &App) -> Vec<Found<Command>> {
        let store = self.store.read(cx);
        let Some(vm) = store.fleet.data().and_then(|fleet| fleet.vm(vm)) else {
            return Vec::new();
        };
        commands(vm, busy(store, vm.id).is_some(), &self.typed(cx))
    }

    fn select_first(&mut self, cx: &mut Context<Self>) {
        match &mut self.step {
            Step::Find { selected } => *selected = None,
            Step::Act { selected, .. } => *selected = None,
        }
        self.scroll.scroll_to_item(0, ScrollStrategy::Top);
        cx.notify();
    }

    fn step_by(&mut self, delta: isize, cx: &mut Context<Self>) {
        let index = match &self.step {
            Step::Find { selected } => {
                let things = self.things(cx);
                let index = moved(&things, *selected, delta);
                self.step = Step::Find {
                    selected: things.get(index).map(|found| found.item),
                };
                index
            }
            Step::Act {
                vm,
                selected,
                typed,
            } => {
                let commands = self.commands(*vm, cx);
                let index = moved(&commands, *selected, delta);
                self.step = Step::Act {
                    vm: *vm,
                    selected: commands.get(index).map(|found| found.item),
                    typed: typed.clone(),
                };
                index
            }
        };
        self.scroll.scroll_to_item(index, ScrollStrategy::Nearest);
        cx.notify();
    }

    /// Runs the selected row: opens what's found, or does what's picked.
    fn run(&mut self, cx: &mut Context<Self>) {
        match &self.step {
            Step::Find { selected } => {
                let things = self.things(cx);
                if let Some(found) = things.get(moved(&things, *selected, 0)) {
                    cx.emit(PaletteEvent::Open(found.item));
                }
            }
            Step::Act { vm, selected, .. } => {
                let commands = self.commands(*vm, cx);
                if let Some(found) = commands.get(moved(&commands, *selected, 0)) {
                    cx.emit(command_event(*vm, found.item));
                }
            }
        }
    }

    /// Goes on to what the selected VM is offered. Hosts and pools can only
    /// be opened.
    fn show_actions(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Step::Find { selected } = &self.step else {
            return;
        };
        let things = self.things(cx);
        if let Some(Thing::Vm(vm)) = things
            .get(moved(&things, *selected, 0))
            .map(|found| found.item)
        {
            self.act_on(vm, window, cx);
        }
    }

    fn act_on(&mut self, vm: Uuid, window: &mut Window, cx: &mut Context<Self>) {
        self.step = Step::Act {
            vm,
            selected: None,
            typed: self.typed(cx),
        };
        self.ask("".into(), ACT, window, cx);
        self.scroll.scroll_to_item(0, ScrollStrategy::Top);
    }

    /// Goes back from a VM's actions to finding, or closes the palette.
    fn back(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        match &self.step {
            Step::Find { .. } => cx.emit(PaletteEvent::Closed),
            Step::Act { vm, typed, .. } => {
                let (vm, typed) = (Thing::Vm(*vm), typed.clone());
                self.step = Step::Find { selected: Some(vm) };
                self.ask(typed, FIND, window, cx);
                let index = moved(&self.things(cx), Some(vm), 0);
                self.scroll.scroll_to_item(index, ScrollStrategy::Nearest);
            }
        }
    }

    fn ask(
        &mut self,
        typed: SharedString,
        placeholder: &'static str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.input.update(cx, |input, cx| {
            input.set_value(typed, window, cx);
            input.set_placeholder(placeholder, window, cx);
        });
        cx.notify();
    }

    /// Sets how many forks to make, as if typed.
    fn set_forks(&mut self, count: u32, window: &mut Window, cx: &mut Context<Self>) {
        if let Step::Act { selected, .. } = &mut self.step {
            *selected = Some(Command::Act(VmAction::Fork(count)));
        }
        self.ask(format!("Fork {count}").into(), ACT, window, cx);
    }

    /// Goes back to finding if the VM to act on was deleted meanwhile, as
    /// idle sandboxes are.
    fn fleet_changed(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Step::Act { vm, .. } = &self.step
            && let Some(fleet) = self.store.read(cx).fleet.data()
            && fleet.vm(*vm).is_none()
        {
            self.back(window, cx);
        }
        cx.notify();
    }

    fn thing_row(
        &self,
        found: &Found<Thing>,
        selected: bool,
        store: &Store,
        fleet: &Fleet,
        colors: &Colors,
        cx: &Context<Self>,
    ) -> Option<Stateful<Div>> {
        let thing = found.item;
        let (icon, name, about, state) = match thing {
            Thing::Vm(id) => {
                let vm = fleet.vm(id)?;
                let (tone, word) = match busy(store, id) {
                    Some(action) => (Tone::Busy, action.progress()),
                    None => vm_status(&vm.status),
                };
                (
                    "icons/vm.svg",
                    &vm.name,
                    match fleet.host_name(vm.host_id) {
                        Some(host) => format!("VM on {host}"),
                        None => "VM, not placed".into(),
                    },
                    widgets::status(tone, word, colors),
                )
            }
            Thing::Host(id) => {
                let host = &fleet.hosts.iter().find(|unit| unit.host.id == id)?.host;
                let (tone, word) = host_status(&host.status);
                (
                    "icons/host.svg",
                    &host.name,
                    format!("Host at {}", host.address),
                    widgets::status(tone, word, colors),
                )
            }
            Thing::Pool(id) => {
                let pool = fleet.pools.iter().find(|pool| pool.id == id)?;
                (
                    "icons/pool.svg",
                    &pool.vm_template_name,
                    "Template pool".into(),
                    div().child(format!("{} ready", pool.current_ready)),
                )
            }
        };
        Some(
            row(selected, colors)
                .aria_label(name.clone())
                .on_mouse_move(cx.listener(move |this, _, _, cx| {
                    if let Step::Find { selected } = &mut this.step
                        && *selected != Some(thing)
                    {
                        *selected = Some(thing);
                        cx.notify();
                    }
                }))
                .on_click(cx.listener(move |_, _, _, cx| cx.emit(PaletteEvent::Open(thing))))
                .child(
                    div()
                        .size(px(32.))
                        .flex_none()
                        .flex()
                        .items_center()
                        .justify_center()
                        .rounded(px(8.))
                        .border_1()
                        .border_color(colors.line)
                        .bg(colors.base)
                        .child(svg().path(icon).size(px(16.)).text_color(if selected {
                            colors.accent
                        } else {
                            colors.muted
                        })),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .child(label(name.clone().into(), &found.at, colors).truncate())
                        .child(
                            div()
                                .text_size(px(12.))
                                .text_color(colors.faint)
                                .truncate()
                                .child(about),
                        ),
                )
                .child(
                    state
                        .flex_none()
                        .text_size(px(12.5))
                        .text_color(colors.muted),
                )
                .when(selected, |row| match thing {
                    Thing::Vm(id) => row.child(
                        widgets::button("actions", "Actions", ButtonKind::Secondary, colors)
                            .h(px(26.))
                            .px(px(8.))
                            .gap(px(6.))
                            .text_size(px(12.))
                            .child(widgets::key("⇥", colors))
                            .on_click(cx.listener(move |this, _, window, cx| {
                                cx.stop_propagation();
                                this.act_on(id, window, cx);
                            })),
                    ),
                    Thing::Host(_) | Thing::Pool(_) => row,
                }),
        )
    }

    fn command_row(
        &self,
        vm: &Vm,
        found: &Found<Command>,
        selected: bool,
        colors: &Colors,
        cx: &Context<Self>,
    ) -> Stateful<Div> {
        let command = found.item;
        let id = vm.id;
        let name = command.label(vm);
        row(selected, colors)
            .aria_label(name)
            .when(command == Command::Act(VmAction::ForceStop), |row| {
                row.text_color(colors.fault)
            })
            .on_mouse_move(cx.listener(move |this, _, _, cx| {
                if let Step::Act { selected, .. } = &mut this.step
                    && *selected != Some(command)
                {
                    *selected = Some(command);
                    cx.notify();
                }
            }))
            .on_click(cx.listener(move |_, _, _, cx| cx.emit(command_event(id, command))))
            .child(label(name.into(), &found.at, colors).flex_1())
            .when_some(
                match command {
                    Command::Act(VmAction::Fork(count)) => Some(count),
                    _ => None,
                },
                |row, count| {
                    row.child(
                        div()
                            .text_size(px(12.5))
                            .text_color(colors.faint)
                            .child(format!("1 to {MAX_FORKS}")),
                    )
                    .child(
                        div()
                            .id("forks")
                            // A click between its buttons isn't one on the row.
                            .on_click(|_, _, cx| cx.stop_propagation())
                            .child(widgets::fork_stepper(
                                count,
                                colors,
                                cx.listener(|this, count: &u32, window, cx| {
                                    this.set_forks(*count, window, cx)
                                }),
                            )),
                    )
                },
            )
    }

    fn list(&self, colors: &Colors, cx: &Context<Self>) -> AnyElement {
        let colors = *colors;
        let (count, list) = match &self.step {
            Step::Find { selected } => {
                let things = self.things(cx);
                let current = moved(&things, *selected, 0);
                (
                    things.len(),
                    uniform_list(
                        "things",
                        things.len(),
                        cx.processor(move |this: &mut Self, range: Range<usize>, _, cx| {
                            let store = this.store.read(cx);
                            let Some(fleet) = store.fleet.data() else {
                                return Vec::new();
                            };
                            range
                                .filter_map(|index| {
                                    let row = this.thing_row(
                                        &things[index],
                                        index == current,
                                        store,
                                        fleet,
                                        &colors,
                                        cx,
                                    )?;
                                    Some(slot(index, row))
                                })
                                .collect()
                        }),
                    ),
                )
            }
            Step::Act { vm, selected, .. } => {
                let vm = *vm;
                let commands = self.commands(vm, cx);
                let current = moved(&commands, *selected, 0);
                (
                    commands.len(),
                    uniform_list(
                        "commands",
                        commands.len(),
                        cx.processor(move |this: &mut Self, range: Range<usize>, _, cx| {
                            let fleet = this.store.read(cx).fleet.data();
                            let Some(vm) = fleet.and_then(|fleet| fleet.vm(vm)) else {
                                return Vec::new();
                            };
                            range
                                .map(|index| {
                                    let row = this.command_row(
                                        vm,
                                        &commands[index],
                                        index == current,
                                        &colors,
                                        cx,
                                    );
                                    slot(index, row)
                                })
                                .collect()
                        }),
                    ),
                )
            }
        };
        if count == 0 {
            return div()
                .px(px(20.))
                .py(px(24.))
                .text_size(px(13.5))
                .text_color(colors.muted)
                .child(self.nothing(cx))
                .into_any_element();
        }
        div()
            .p(px(8.))
            .child(
                list.track_scroll(&self.scroll)
                    .h(px(ROW * count.min(SHOWN) as f32)),
            )
            .into_any_element()
    }

    /// What to say when nothing matches.
    fn nothing(&self, cx: &App) -> String {
        let typed = self.typed(cx);
        let store = self.store.read(cx);
        let Some(fleet) = store.fleet.data() else {
            return format!("{} hasn't answered yet.", store.server());
        };
        match &self.step {
            Step::Find { .. } if typed.is_empty() => {
                "There are no VMs, hosts or template pools yet.".into()
            }
            Step::Find { .. } => format!("No VM, host or template pool matches “{typed}”."),
            Step::Act { vm, .. } => match fleet.vm(*vm) {
                Some(vm) if VmAction::can_fork(vm) && forks(&typed).1.is_some() => {
                    format!("One fork makes 1 to {MAX_FORKS} VMs.")
                }
                _ => format!("Nothing offered for it now matches “{typed}”."),
            },
        }
    }

    /// The VM whose actions are shown, ahead of the input. A click goes back.
    fn chip(&self, vm: &Vm, colors: &Colors, cx: &Context<Self>) -> Stateful<Div> {
        let colors = *colors;
        div()
            .id("acting-on")
            .h(px(28.))
            .max_w(px(220.))
            .flex_none()
            .flex()
            .items_center()
            .gap(px(8.))
            .px(px(10.))
            .rounded(px(8.))
            .bg(colors.accent_soft)
            .text_size(px(13.5))
            .font_weight(FontWeight::MEDIUM)
            .cursor_pointer()
            .on_click(cx.listener(|this, _, window, cx| this.back(window, cx)))
            .child(widgets::led(vm_status(&vm.status).0, &colors))
            .child(div().min_w_0().truncate().child(vm.name.clone()))
    }

    fn hints(&self, colors: &Colors, cx: &App) -> Div {
        let hint = |keys: &[&'static str], does: &'static str| {
            div()
                .flex()
                .items_center()
                .gap(px(4.))
                .children(keys.iter().map(|key| widgets::key(key, colors)))
                .child(div().ml(px(2.)).child(does))
        };
        let bar = div()
            .h(px(40.))
            .flex()
            .items_center()
            .gap(px(18.))
            .px(px(16.))
            .border_t_1()
            .border_color(colors.line)
            .text_size(px(12.))
            .text_color(colors.muted)
            .child(hint(&["↑", "↓"], "Move"));
        match &self.step {
            Step::Find { selected } => {
                let things = self.things(cx);
                let on_vm = things
                    .get(moved(&things, *selected, 0))
                    .is_some_and(|found| matches!(found.item, Thing::Vm(_)));
                bar.child(hint(&["↵"], "Open"))
                    .when(on_vm, |bar| bar.child(hint(&["⇥"], "Actions")))
                    .child(hint(&["Esc"], "Close"))
            }
            Step::Act { .. } => bar.child(hint(&["↵"], "Run")).child(hint(&["Esc"], "Back")),
        }
    }
}

impl Render for Palette {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let colors = theme::colors(cx);
        self.input.update(cx, |input, _| {
            input.set_editor_style(InputEditorStyle {
                foreground: colors.ink,
                muted_foreground: colors.faint,
                selection: colors.accent.opacity(0.3),
                caret: colors.accent,
                ..Default::default()
            })
        });
        let acting_on = match &self.step {
            Step::Find { .. } => None,
            Step::Act { vm, .. } => self
                .store
                .read(cx)
                .fleet
                .data()
                .and_then(|fleet| fleet.vm(*vm)),
        };
        let panel = div()
            .id("palette")
            .role(Role::Dialog)
            .aria_label("Command palette")
            .occlude()
            .w(px(WIDTH))
            .max_w(relative(0.9))
            .rounded(px(14.))
            .border_1()
            .border_color(colors.line_strong)
            .bg(colors.raised)
            .shadow(vec![
                BoxShadow::new(px(0.), px(2.), colors.shadow).blur_radius(px(6.)),
                BoxShadow::new(px(0.), px(24.), colors.shadow).blur_radius(px(64.)),
            ])
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .child(
                div()
                    .h(px(56.))
                    .flex()
                    .items_center()
                    .gap(px(12.))
                    .px(px(18.))
                    .border_b_1()
                    .border_color(colors.line)
                    .child(match acting_on {
                        Some(vm) => self.chip(vm, &colors, cx).into_any_element(),
                        None => svg()
                            .path("icons/search.svg")
                            .size(px(18.))
                            .flex_none()
                            .text_color(colors.faint)
                            .into_any_element(),
                    })
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .h(px(24.))
                            .text_size(px(16.))
                            .child(Input::new(&self.input)),
                    ),
            )
            .child(self.list(&colors, cx))
            .child(self.hints(&colors, cx));
        window_corners(div(), window.window_decorations())
            .key_context("Palette")
            .on_action(cx.listener(|this, _: &Next, _, cx| this.step_by(1, cx)))
            .on_action(cx.listener(|this, _: &Previous, _, cx| this.step_by(-1, cx)))
            .on_action(
                cx.listener(|this, _: &ShowActions, window, cx| this.show_actions(window, cx)),
            )
            .on_action(cx.listener(|this, _: &Back, window, cx| this.back(window, cx)))
            .on_action(cx.listener(|_, _: &Close, _, cx| cx.emit(PaletteEvent::Closed)))
            .absolute()
            .top(px(0.))
            .left(px(0.))
            .size_full()
            .occlude()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|_, _, _, cx| cx.emit(PaletteEvent::Closed)),
            )
            .bg(colors.shadow)
            .flex()
            .flex_col()
            .items_center()
            .pt(relative(0.1))
            .child(panel.with_animation(
                "palette-in",
                Animation::new(Duration::from_millis(160)).with_easing(ease_out_quint()),
                |panel, delta| panel.opacity(delta).mt(px(-10. * (1. - delta))),
            ))
    }
}

impl Command {
    fn label(self, vm: &Vm) -> &'static str {
        match self {
            Command::Open => "Open",
            Command::Act(action) => action.label_on(vm),
        }
    }
}

fn command_event(vm: Uuid, command: Command) -> PaletteEvent {
    match command {
        Command::Open => PaletteEvent::Open(Thing::Vm(vm)),
        Command::Act(action) => PaletteEvent::Act(vm, action),
    }
}

/// The action the UI is waiting for on a VM, during which it offers none.
fn busy(store: &Store, vm: Uuid) -> Option<VmAction> {
    match store.actions.get(&vm) {
        Some(ActionState::Running(action)) => Some(*action),
        Some(ActionState::Failed { .. } | ActionState::Forked(_)) | None => None,
    }
}

/// The commands for a VM that match what's typed: to open it, and unless
/// it's `busy`, what its page offers but deleting it, which asks first. A
/// number at the end is how many forks to make, and leaves only Fork. Force
/// stop comes last, so that Enter after the "for" of "fork" isn't one.
fn commands(vm: &Vm, busy: bool, typed: &str) -> Vec<Found<Command>> {
    let (words, count) = forks(typed);
    let fork = |count: u32| {
        (!busy && VmAction::can_fork(vm) && (1..=MAX_FORKS).contains(&count))
            .then_some(VmAction::Fork(count))
    };
    let mut offered: Vec<Command> = match count {
        Some(count) => fork(count).map(Command::Act).into_iter().collect(),
        None if busy => vec![Command::Open],
        None => std::iter::once(Command::Open)
            .chain(
                VmAction::offered(&vm.status)
                    .iter()
                    .copied()
                    .chain(fork(1))
                    .chain(VmAction::can_keep_alive(vm).then_some(VmAction::KeepAlive))
                    .map(Command::Act),
            )
            .collect(),
    };
    offered.sort_by_key(|command| *command == Command::Act(VmAction::ForceStop));
    find(
        words,
        offered
            .into_iter()
            .map(|command| (command, command.label(vm))),
    )
}

/// Splits what's typed into its words and the number at its end, if any.
fn forks(typed: &str) -> (&str, Option<u32>) {
    let words = typed
        .trim_end()
        .trim_end_matches(|c: char| c.is_ascii_digit());
    let digits = typed[words.len()..].trim_end();
    // A number too long to read is as far out of range as any.
    let count = (!digits.is_empty()).then(|| digits.parse().unwrap_or(u32::MAX));
    (words, count)
}

/// Where `delta` rows from the selected one is, kept within the list.
fn moved<T: PartialEq + Copy>(found: &[Found<T>], selected: Option<T>, delta: isize) -> usize {
    let from = found
        .iter()
        .position(|found| Some(found.item) == selected)
        .unwrap_or(0);
    from.saturating_add_signed(delta)
        .min(found.len().saturating_sub(1))
}

/// A name with the letters that matched picked out.
fn label(name: SharedString, at: &[Range<usize>], colors: &Colors) -> Div {
    let matched = HighlightStyle {
        color: Some(colors.accent),
        ..Default::default()
    };
    div()
        .text_size(px(14.))
        .font_weight(FontWeight::MEDIUM)
        .child(StyledText::new(name).with_highlights(at.iter().map(|at| (at.clone(), matched))))
}

fn row(selected: bool, colors: &Colors) -> Stateful<Div> {
    div()
        .id("row")
        .role(Role::ListBoxOption)
        .aria_selected(selected)
        .size_full()
        .flex()
        .items_center()
        .gap(px(12.))
        .px(px(10.))
        .rounded(px(9.))
        .cursor_pointer()
        .when(selected, |row| row.bg(colors.accent_soft))
}

/// The `index`th place of the list, which keeps its row's identity.
fn slot(index: usize, row: Stateful<Div>) -> Stateful<Div> {
    div().id(index).w_full().h(px(ROW)).child(row)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Api, Appearance, Connection, Route, Shell, Theme, shell};
    use gpui::{
        TestAppContext, VisualTestContext, WindowAppearance,
        http_client::{AsyncBody, FakeHttpClient, Method, Response, StatusCode},
    };
    use serde_json::{Value, json};
    use std::sync::{Arc, Mutex};

    const VM: Uuid = Uuid::from_u128(1);
    const HOST: Uuid = Uuid::from_u128(2);

    /// A running sandbox on a host, as the API gives it.
    fn vm() -> Value {
        json!({
            "id": VM, "name": "jk-1", "tags": [], "host_id": HOST, "status": "running",
            "hypervisor": "firecracker", "boot_mode": "kernel", "guest_agent": true,
            "ha_enabled": false, "boot_vcpus": 1, "max_vcpus": 1, "kvm_hyperv": false,
            "memory_size": 1 << 29, "memory_mergeable": false, "memory_shared": false,
            "memory_hugepages": false, "memory_prefault": false, "memory_thp": true,
            "idle_timeout_secs": 600, "last_activity_at": "2026-12-23T00:00:00Z",
            "config": {},
        })
    }

    fn offered(change: Value, busy: bool, typed: &str) -> Vec<Command> {
        let mut vm = vm();
        for (field, value) in change.as_object().unwrap() {
            vm[field] = value.clone();
        }
        let vm: Vm = serde_json::from_value(vm).unwrap();
        commands(&vm, busy, typed)
            .into_iter()
            .map(|found| found.item)
            .collect()
    }

    fn fork(count: u32) -> Vec<Command> {
        vec![Command::Act(VmAction::Fork(count))]
    }

    #[test]
    fn a_number_makes_that_many_forks() {
        let unchanged = || json!({});
        assert_eq!(offered(unchanged(), false, "4"), fork(4));
        assert_eq!(offered(unchanged(), false, "fork 16 "), fork(16));
        assert_eq!(offered(unchanged(), false, "fork"), fork(1));
        for out_of_range in ["0", "17", "99999999999", "stop 4"] {
            assert_eq!(
                offered(unchanged(), false, out_of_range),
                [],
                "{out_of_range}"
            );
        }
    }

    #[test]
    fn typing_the_start_of_fork_does_not_pick_force_stop() {
        assert_eq!(
            offered(json!({}), false, "for"),
            [
                Command::Act(VmAction::Fork(1)),
                Command::Act(VmAction::ForceStop)
            ]
        );
    }

    #[test]
    fn only_what_the_vm_allows_is_offered() {
        // Without a guest agent there are no forks, however they're asked for.
        for typed in ["fork", "4"] {
            assert_eq!(offered(json!({ "guest_agent": false }), false, typed), []);
        }
        assert_eq!(
            offered(json!({ "idle_timeout_secs": null }), false, "keep"),
            []
        );
        // Keeping a suspended one alive is called what it does.
        assert_eq!(
            offered(json!({ "status": "suspended" }), false, "wake"),
            [Command::Act(VmAction::KeepAlive)]
        );
        // An action under way comes first.
        assert_eq!(offered(json!({}), true, ""), [Command::Open]);
        assert_eq!(offered(json!({}), true, "4"), []);
    }

    /// The app in a window over a fleet of one VM and one host, and the
    /// calls other than reads that it makes.
    fn open(cx: &mut TestAppContext) -> (Entity<Shell>, Calls, &mut VisualTestContext) {
        let calls = Calls::default();
        let record = calls.clone();
        let client = FakeHttpClient::create(move |request| {
            let record = record.clone();
            async move {
                let (parts, mut body) = request.into_parts();
                let path = parts.uri.path().to_string();
                let answer = match path.as_str() {
                    "/v1/vms" => json!({ "items": [vm()] }),
                    "/v1/hosts" => json!({ "items": [{
                        "id": HOST, "name": "rack-k", "address": "10.0.4.11", "port": 50051,
                        "status": "up", "host_user": "root", "erofs_image_boot": true,
                        "update_available": false, "placement_labels": {},
                    }] }),
                    "/v1/template-pools" => json!({ "items": [] }),
                    path if path.ends_with("/resources") => json!({
                        "host_id": HOST, "allocated_vcpus": 1, "allocated_memory_bytes": 0,
                    }),
                    _ if parts.method == Method::POST => {
                        let mut sent = String::new();
                        futures::AsyncReadExt::read_to_string(&mut body, &mut sent).await?;
                        record.lock().unwrap().push((path, sent));
                        json!([])
                    }
                    _ => {
                        return Ok(Response::builder()
                            .status(StatusCode::NOT_FOUND)
                            .body(AsyncBody::empty())?);
                    }
                };
                Ok(Response::new(AsyncBody::from(answer.to_string())))
            }
        });
        cx.update(|cx| {
            cx.set_http_client(client);
            cx.set_global(Theme::new(Appearance::Light, WindowAppearance::Light));
            shell::init(cx);
        });
        let connection = Connection {
            server: "http://qarax.test".into(),
            token: None,
        };
        let store =
            cx.update(|cx| cx.new(|cx| Store::new(Api::new(connection, cx.http_client()), cx)));
        let (shell, cx) =
            cx.add_window_view(|window, cx| Shell::new(store, Route::Overview, window, cx));
        cx.run_until_parked();
        (shell, calls, cx)
    }

    type Calls = Arc<Mutex<Vec<(String, String)>>>;

    fn route(shell: &Entity<Shell>, cx: &mut VisualTestContext) -> Route {
        shell.read_with(cx, |shell, _| shell.route.clone())
    }

    #[gpui::test]
    fn forks_a_vm_from_the_keyboard(cx: &mut TestAppContext) {
        let (shell, calls, cx) = open(cx);
        cx.simulate_keystrokes(KEY);
        cx.simulate_input("jk");
        cx.simulate_keystrokes("tab");
        cx.simulate_input("4");
        cx.simulate_keystrokes("enter");
        let calls = calls.lock().unwrap();
        let [(path, sent)] = &calls[..] else {
            panic!("expected one call, not {calls:?}");
        };
        assert_eq!(*path, format!("/v1/vms/{VM}/fork"));
        assert_eq!(serde_json::from_str::<Value>(sent).unwrap()["count"], 4);
        assert_eq!(route(&shell, cx), Route::Vms { selected: Some(VM) });
        // The keys are the shell's again.
        cx.simulate_keystrokes("escape");
        assert_eq!(route(&shell, cx), Route::Vms { selected: None });
    }

    #[gpui::test]
    fn opens_a_host_by_name(cx: &mut TestAppContext) {
        let (shell, _, cx) = open(cx);
        cx.simulate_keystrokes(KEY);
        // Letters the shell has as keys of its own.
        cx.simulate_input("kk");
        cx.simulate_keystrokes("enter");
        assert_eq!(
            route(&shell, cx),
            Route::Hosts {
                selected: Some(HOST)
            }
        );
    }

    #[gpui::test]
    fn escape_goes_back_to_what_was_typed_and_then_closes(cx: &mut TestAppContext) {
        let (shell, calls, cx) = open(cx);
        cx.simulate_keystrokes(KEY);
        cx.simulate_input("jk");
        cx.simulate_keystrokes("tab escape enter");
        assert_eq!(route(&shell, cx), Route::Vms { selected: Some(VM) });
        shell.update(cx, |shell, cx| shell.navigate(Route::Overview, cx));
        // So does the key that opened it.
        for close in ["escape", KEY] {
            cx.simulate_keystrokes(KEY);
            cx.simulate_keystrokes(close);
            cx.simulate_keystrokes("enter");
            assert_eq!(route(&shell, cx), Route::Overview);
        }
        assert!(calls.lock().unwrap().is_empty());
    }

    #[gpui::test]
    fn a_vm_deleted_meanwhile_is_not_acted_on(cx: &mut TestAppContext) {
        let (shell, calls, cx) = open(cx);
        cx.simulate_keystrokes(KEY);
        cx.simulate_keystrokes("tab down");
        let store = shell.read_with(cx, |shell, _| shell.store.clone());
        store.update(cx, |store, cx| {
            let crate::store::Remote::Ready(fleet) = &mut store.fleet else {
                panic!("the fleet didn't load");
            };
            fleet.vms.clear();
            cx.notify();
        });
        // Back at finding, where the host is all that's left.
        cx.simulate_keystrokes("enter");
        assert_eq!(
            route(&shell, cx),
            Route::Hosts {
                selected: Some(HOST)
            }
        );
        assert!(calls.lock().unwrap().is_empty());
    }
}
