use gpui::{
    AnyElement, App, ClickEvent, Context, Keystroke, KeystrokeEvent, MouseDownEvent, Role,
    SharedString, Subscription, Window, div, prelude::*, px,
};
use noon::{Badge, Button, ButtonSize, Kbd, NoonAppExt, Radius, TypeScale};

use crate::actions::ToggleOriginalHtml;
use crate::ai;
use crate::preferences::Preferences;
use crate::settings::{SettingsWindow, card, section};
use crate::shortcuts::{
    self, SHORTCUT_GROUPS, ShortcutChange, ShortcutCommand, ShortcutKey, ShortcutRow,
};
use crate::webview::supports_embedded_webview;

const ROW_MIN_HEIGHT: f32 = 40.0;

/// What the Shortcuts tab waits for.
#[derive(Default)]
pub(crate) struct ShortcutEditor {
    recording: Option<Recording>,
    problem: Option<Problem>,
}

/// Every key press goes to the shortcut with this ID until one of them fits.
struct Recording {
    id: &'static str,
    _keys: Subscription,
}

struct Problem {
    /// The row that says so.
    command: &'static str,
    kind: ProblemKind,
}

enum ProblemKind {
    Refused(SharedString),
    /// Other commands have the key, so the change waits for a yes.
    Taken {
        change: ShortcutChange,
        message: SharedString,
    },
}

impl ShortcutEditor {
    /// Returns whether there was something to stop.
    pub(crate) fn stop(&mut self) -> bool {
        let was_recording = self.recording.take().is_some();
        self.problem.take().is_some() || was_recording
    }

    fn is_busy_with(&self, command: &ShortcutCommand) -> bool {
        let is_recording = self
            .recording
            .as_ref()
            .is_some_and(|recording| command.keys.iter().any(|key| key.id == recording.id));
        let has_problem = self
            .problem
            .as_ref()
            .is_some_and(|problem| problem.command == command.label);
        is_recording || has_problem
    }
}

/// The names of the commands that lose their key, each of them once.
fn owner_labels(change: &ShortcutChange) -> String {
    let commands = change
        .owners
        .iter()
        .filter_map(|id| shortcuts::command_of(id));
    let mut labels: Vec<&'static str> = commands.map(|command| command.label).collect();
    labels.dedup();
    labels.join(", ")
}

fn is_offered(command: &ShortcutCommand, cx: &App) -> bool {
    let has_two_views = supports_embedded_webview();
    let needs_two_views = command.runs(&ToggleOriginalHtml);
    (has_two_views || !needs_two_views) && command.needs.is_none_or(|it| ai::offers(it, cx))
}

impl SettingsWindow {
    fn record_shortcut(&mut self, id: &'static str, window: &mut Window, cx: &mut Context<Self>) {
        self.shortcuts.stop();
        let settings = window.window_handle();
        let listener = cx.listener(move |this, event: &KeystrokeEvent, window, cx| {
            if window.window_handle() == settings {
                cx.stop_propagation();
                this.take_shortcut_keys(id, &event.keystroke, cx);
            }
        });
        self.shortcuts.recording = Some(Recording {
            id,
            _keys: cx.intercept_keystrokes(listener),
        });
        cx.notify();
    }

    fn take_shortcut_keys(&mut self, id: &'static str, typed: &Keystroke, cx: &mut Context<Self>) {
        if typed.is_modifier_key() {
            return;
        }
        cx.notify();
        let Some(command) = shortcuts::command_of(id).filter(|_| typed.key != "escape") else {
            self.shortcuts.stop();
            return;
        };
        let kind = match ShortcutChange::record(id, typed, cx) {
            Ok(change) if change.owners.is_empty() => {
                self.shortcuts.stop();
                change.save(cx);
                return;
            }
            Ok(change) => {
                // Tab and Return have to reach the answers.
                self.shortcuts.recording = None;
                let keys = shortcuts::typed_text(typed, cx);
                let owners = owner_labels(&change);
                let message =
                    format!("{keys} is already used for “{owners}”, which would lose it.").into();
                ProblemKind::Taken { change, message }
            }
            Err(refusal) => {
                let keys = shortcuts::typed_text(typed, cx);
                ProblemKind::Refused(refusal.message(&keys, cx))
            }
        };
        self.shortcuts.problem = Some(Problem {
            command: command.label,
            kind,
        });
    }

    fn reset_shortcut(&mut self, command: &'static ShortcutCommand, cx: &mut Context<Self>) {
        self.shortcuts.stop();
        let change = ShortcutChange::reset(command, cx);
        if change.owners.is_empty() {
            change.save(cx);
        } else {
            let owners = owner_labels(&change);
            let message = format!("“{owners}” uses the default now, and would lose it.").into();
            self.shortcuts.problem = Some(Problem {
                command: command.label,
                kind: ProblemKind::Taken { change, message },
            });
        }
        cx.notify();
    }

    fn replace_shortcut(&mut self, cx: &mut Context<Self>) {
        let problem = self.shortcuts.problem.take();
        self.shortcuts.stop();
        if let Some(ProblemKind::Taken { change, .. }) = problem.map(|problem| problem.kind) {
            change.save(cx);
        }
        cx.notify();
    }

    fn reset_every_shortcut(&mut self, cx: &mut Context<Self>) {
        self.shortcuts.stop();
        Preferences::update(cx, |it| it.custom_shortcuts.clear());
        cx.notify();
    }

    pub(crate) fn render_shortcuts(&self, cx: &mut Context<Self>) -> AnyElement {
        let colors = cx.noon().colors;
        let reset_all =
            shortcuts::has_customized(cx).then(|| {
                div()
                    .debug_selector(|| "shortcuts-reset-all".to_string())
                    .child(
                        Button::outline("shortcuts-reset-all", "Reset to Defaults")
                            .size(ButtonSize::Xs)
                            .tab_stop(true)
                            .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                                this.reset_every_shortcut(cx)
                            })),
                    )
            });
        let introduction = div()
            .min_h(px(28.0))
            .flex()
            .items_center()
            .gap(px(16.0))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .text_size(px(TypeScale::SM))
                    .text_color(colors.text_2)
                    .child("Click a shortcut, then press its new keys."),
            )
            .children(reset_all);
        let groups = SHORTCUT_GROUPS.iter().map(|group| {
            let mut rows: Vec<AnyElement> = Vec::new();
            for row in &group.rows {
                let content = match row {
                    ShortcutRow::Fixed(label, keys) => shortcut_row(label, cx)
                        .children(keys.iter().map(|keys| Kbd::new(*keys)))
                        .into_any_element(),
                    ShortcutRow::Command(command) if is_offered(command, cx) => {
                        self.render_shortcut_command(command, cx)
                    }
                    ShortcutRow::Command(_) => continue,
                };
                let hairline = div()
                    .when(!rows.is_empty(), |el| el.border_t_1())
                    .border_color(colors.border)
                    .child(content);
                rows.push(hairline.into_any_element());
            }
            section(group.title, card(rows, cx), cx)
        });
        let groups: Vec<_> = groups.collect();
        div()
            .flex()
            .flex_col()
            .gap(px(24.0))
            .child(introduction)
            .children(groups)
            .into_any_element()
    }

    fn render_shortcut_command(
        &self,
        command: &'static ShortcutCommand,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let id = command.id();
        let is_customized = command
            .keys
            .iter()
            .any(|key| shortcuts::is_customized(key.id, cx));
        let customized = is_customized.then(|| {
            div()
                .debug_selector(move || format!("shortcut-customized-{id}"))
                .child(Badge::new("Customized"))
        });
        let reset = is_customized.then(|| {
            div()
                .debug_selector(move || format!("shortcut-reset-{id}"))
                .child(
                    Button::ghost(SharedString::from(format!("shortcut-reset-{id}")), "Reset")
                        .size(ButtonSize::Xs)
                        .tab_stop(true)
                        .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                            this.reset_shortcut(command, cx)
                        })),
                )
        });
        let keys: Vec<AnyElement> = command
            .keys
            .iter()
            .map(|key| self.render_shortcut_key(command, key, cx))
            .collect();
        let problem = self
            .shortcuts
            .problem
            .as_ref()
            .filter(|problem| problem.command == command.label)
            .map(|problem| self.render_shortcut_problem(problem, cx));
        div()
            .child(
                shortcut_row(command.label, cx)
                    .children(customized)
                    .children(reset)
                    .children(keys),
            )
            .children(problem)
            .when(self.shortcuts.is_busy_with(command), |el| {
                el.on_mouse_down_out(cx.listener(|this, _: &MouseDownEvent, _, cx| {
                    this.shortcuts.stop();
                    cx.notify();
                }))
            })
            .into_any_element()
    }

    fn render_shortcut_key(
        &self,
        command: &'static ShortcutCommand,
        key: &'static ShortcutKey,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let tokens = cx.noon();
        let colors = tokens.colors;
        let focus_ring = tokens.shadows.focus_ring.clone();
        let id = key.id;
        let recording = self.shortcuts.recording.as_ref();
        let is_recording = recording.is_some_and(|recording| recording.id == id);
        let keys = shortcuts::keys_of(id, cx);
        let selector = format!("keys-{id}-{}", keys.as_deref().unwrap_or("none"));
        let words = |text: &'static str, ink| {
            div()
                .h(px(20.0))
                .px(px(6.0))
                .flex()
                .items_center()
                .text_size(px(TypeScale::XS))
                .text_color(ink)
                .child(text)
                .into_any_element()
        };
        let content = match keys {
            _ if is_recording => div()
                .debug_selector(|| "shortcut-recording".to_string())
                .rounded(px(Radius::XS))
                .bg(colors.accent_soft)
                .child(words("Press shortcut…", colors.text_1))
                .into_any_element(),
            Some(keys) => Kbd::new(keys).into_any_element(),
            None => words("Add shortcut", colors.text_3),
        };
        div()
            .id(SharedString::from(format!("keycap-{id}")))
            .debug_selector(move || format!("keycap-{id}"))
            .role(Role::Button)
            .aria_label(SharedString::from(format!(
                "Change the shortcut for {}",
                command.label
            )))
            .flex_shrink_0()
            .p(px(2.0))
            .rounded(px(Radius::SM))
            .cursor_pointer()
            .hover(|style| style.bg(colors.surface_3))
            .tab_index(0)
            // The ring is a shadow, which would show through a control without a background.
            .focus_visible(move |style| style.bg(colors.bg).shadow(focus_ring))
            .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
                this.record_shortcut(id, window, cx)
            }))
            .child(div().debug_selector(move || selector).child(content))
            .into_any_element()
    }

    fn render_shortcut_problem(&self, problem: &Problem, cx: &mut Context<Self>) -> AnyElement {
        let colors = cx.noon().colors;
        let (selector, message, can_replace) = match &problem.kind {
            ProblemKind::Refused(message) => {
                ("shortcut-refused".to_string(), message.clone(), false)
            }
            ProblemKind::Taken { change, message } => {
                let selector = format!("shortcut-conflict-{}", owner_labels(change));
                (selector, message.clone(), true)
            }
        };
        let answers = can_replace.then(|| {
            let button = |id: &'static str, button: Button| {
                div()
                    .debug_selector(move || id.to_string())
                    .child(button.size(ButtonSize::Xs).tab_stop(true))
            };
            let cancel = Button::ghost("shortcut-cancel", "Cancel").on_click(cx.listener(
                |this, _: &ClickEvent, _, cx| {
                    this.shortcuts.stop();
                    cx.notify();
                },
            ));
            let replace = Button::outline("shortcut-replace", "Replace")
                .on_click(cx.listener(|this, _: &ClickEvent, _, cx| this.replace_shortcut(cx)));
            div()
                .flex()
                .flex_shrink_0()
                .gap(px(6.0))
                .child(button("shortcut-cancel", cancel))
                .child(button("shortcut-replace", replace))
        });
        div()
            .debug_selector(move || selector)
            .pb(px(10.0))
            .flex()
            .items_center()
            .gap(px(12.0))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .text_size(px(TypeScale::XS))
                    .text_color(colors.warn.text)
                    .child(message),
            )
            .children(answers)
            .into_any_element()
    }
}

fn shortcut_row(label: &'static str, cx: &App) -> gpui::Div {
    div()
        .min_h(px(ROW_MIN_HEIGHT))
        .flex()
        .items_center()
        .gap(px(6.0))
        .text_size(px(TypeScale::SM))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .text_color(cx.noon().colors.text_1)
                .child(label),
        )
}
