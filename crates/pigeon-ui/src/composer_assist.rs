use std::ops::Range;

use gpui::{
    AnyElement, App, ClickEvent, Context, FocusHandle, Focusable, MouseButton, Role, SharedString,
    Task, Window, anchored, deferred, div, point, prelude::*, px,
};
use noon::{
    Button, ButtonSize, DropdownMenu, IconName, MenuAlign, MenuEntry, MenuEntryItem, NoonAppExt,
    Spinner, TypeScale, step_menu_index, tooltip_view,
};
use pigeon_ai::tasks::RewriteTransform;
use pigeon_ai::{AiCapability, AiError};
use pigeon_core::markdown_mime::ComposeMode;
use pigeon_core::text_buffer::TextEdit;

use crate::actions::{
    CTX_POPOVER, ConfirmItem, Dismiss, SelectNextItem, SelectPrevItem, ShowWritingHelp,
};
use crate::composer::{Composer, ComposerPane};
use crate::{ai, shortcuts};

const MENU_WIDTH: f32 = 208.0;
const MENU_SCRIM_LAYER: usize = 65;
const REPLY_WITHOUT_NOTES: &str = "Write a suitable reply to this message.";
const TEXT_CHANGED: &str = "The text changed while AI was writing, so it was left as it is. \
                            Try again.";
const LANGUAGES: [&str; 7] = [
    "English", "Korean", "Japanese", "Chinese", "Spanish", "French", "German",
];

#[derive(Debug, Clone, PartialEq, Eq)]
enum Assist {
    DraftReply,
    Rewrite(RewriteTransform),
}

impl Assist {
    /// Shown while it runs.
    fn progress(&self) -> SharedString {
        match self {
            Self::DraftReply => "Drafting a reply…".into(),
            Self::Rewrite(RewriteTransform::Translate { target_language }) => {
                format!("Translating to {target_language}…").into()
            }
            Self::Rewrite(_) => "Rewriting…".into(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MenuPage {
    Commands,
    Languages,
}

#[derive(Debug, Clone)]
enum MenuChoice {
    Run(Assist),
    Show(MenuPage),
}

struct AssistMenu {
    page: MenuPage,
    highlighted: Option<usize>,
}

/// Text on its way back from AI. Dropping it stops the request.
struct AssistWork {
    progress: SharedString,
    _request: Task<()>,
}

/// The writing help of a composer.
pub(crate) struct ComposerAssist {
    menu: Option<AssistMenu>,
    focus: FocusHandle,
    work: Option<AssistWork>,
}

impl ComposerAssist {
    pub(crate) fn new(cx: &mut Context<Composer>) -> Self {
        Self {
            menu: None,
            focus: cx.focus_handle(),
            work: None,
        }
    }

    pub(crate) fn open_menu_focus(&self) -> Option<&FocusHandle> {
        self.menu.is_some().then_some(&self.focus)
    }
}

impl Composer {
    /// Takes the writing help away once the user turned it off.
    pub(crate) fn follow_ai(&mut self, cx: &mut Context<Self>) {
        if !ai::offers(AiCapability::ComposeAssist, cx) {
            self.assist.menu = None;
            self.assist.work = None;
        }
        cx.notify();
    }

    /// The message without its signature and without the blank lines around it.
    fn written_range(&self, cx: &App) -> Range<usize> {
        let text = self.body.read(cx).text();
        let signature = self.placed_signature().unwrap_or_default();
        let message = text.strip_suffix(signature).unwrap_or(text);
        let start = message.len() - message.trim_start().len();
        start..message.trim_end().len().max(start)
    }

    fn assist_choices(&self, page: MenuPage, cx: &App) -> Vec<(MenuChoice, SharedString, bool)> {
        let rewrite = |transform| MenuChoice::Run(Assist::Rewrite(transform));
        if page == MenuPage::Languages {
            return LANGUAGES
                .map(|language| {
                    let transform = RewriteTransform::Translate {
                        target_language: language.to_string(),
                    };
                    (rewrite(transform), language.into(), true)
                })
                .into();
        }
        let has_text = !self.written_range(cx).is_empty();
        let is_reply = matches!(self.draft.mode, ComposeMode::Reply | ComposeMode::ReplyAll);
        let mut choices = Vec::new();
        if is_reply && self.draft.thread_id.is_some() {
            let draft = MenuChoice::Run(Assist::DraftReply);
            choices.push((draft, "Draft Reply".into(), true));
        }
        choices.extend(
            [
                (rewrite(RewriteTransform::Shorten), "Shorten"),
                (rewrite(RewriteTransform::FixGrammar), "Fix Grammar"),
                (rewrite(RewriteTransform::Formalize), "Formal"),
                (rewrite(RewriteTransform::Casualize), "Casual"),
                (MenuChoice::Show(MenuPage::Languages), "Translate"),
            ]
            .map(|(choice, label)| (choice, label.into(), has_text)),
        );
        choices
    }

    /// Opens the menu from the keyboard, unless something is on its way already.
    pub(crate) fn show_writing_help(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.assist.work.is_none() && self.pane() == ComposerPane::Write {
            self.open_assist_menu(MenuPage::Commands, window, cx);
        }
    }

    fn open_assist_menu(&mut self, page: MenuPage, window: &mut Window, cx: &mut Context<Self>) {
        self.assist.menu = Some(AssistMenu {
            page,
            highlighted: None,
        });
        self.assist.focus.focus(window, cx);
        cx.notify();
    }

    fn close_assist_menu(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.assist.menu = None;
        self.body.focus_handle(cx).focus(window, cx);
        cx.notify();
    }

    fn move_assist_highlight(&mut self, direction: i8, cx: &mut Context<Self>) {
        let Some(page) = self.assist.menu.as_ref().map(|menu| menu.page) else {
            return;
        };
        let entries: Vec<MenuEntry> = self
            .assist_choices(page, cx)
            .into_iter()
            .map(|(_, label, is_enabled)| {
                MenuEntry::item(MenuEntryItem::new("step", label).disabled(!is_enabled))
            })
            .collect();
        if let Some(menu) = &mut self.assist.menu {
            menu.highlighted = step_menu_index(&entries, menu.highlighted, direction);
            cx.notify();
        }
    }

    fn choose_assist(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(page) = self.assist.menu.as_ref().map(|menu| menu.page) else {
            return;
        };
        match self.assist_choices(page, cx).into_iter().nth(index) {
            Some((MenuChoice::Show(page), _, true)) => self.open_assist_menu(page, window, cx),
            Some((MenuChoice::Run(assist), _, true)) => {
                self.close_assist_menu(window, cx);
                self.run_assist(assist, window, cx);
            }
            Some((_, _, false)) | None => {}
        }
    }

    /// Rewrites the selected text, or the whole message when nothing is selected. For a reply, the
    /// text so far is what the reply should say.
    fn run_assist(&mut self, assist: Assist, window: &mut Window, cx: &mut Context<Self>) {
        self.body.update(cx, |body, cx| {
            body.commit_preedit(window, cx);
        });
        let written = self.written_range(cx);
        let body = self.body.read(cx);
        let selected = body.selected_range_utf8();
        let is_part = assist != Assist::DraftReply && !selected.is_empty();
        let range = if is_part { selected } else { written.clone() };
        let original = body.text()[range.clone()].to_string();
        let request = match &assist {
            Assist::DraftReply => {
                let Some(thread_id) = self.draft.thread_id else {
                    return;
                };
                let intent = match original.as_str() {
                    "" => REPLY_WITHOUT_NOTES.to_string(),
                    notes => notes.to_string(),
                };
                let draft = self.backend().draft_ai_reply(thread_id, intent);
                cx.background_executor()
                    .spawn(async move { draft.await.map(|draft| draft.body) })
            }
            Assist::Rewrite(transform) => {
                let surroundings = is_part.then(|| body.text()[written].to_string());
                let rewritten =
                    self.backend()
                        .rewrite_text(original.clone(), surroundings, transform.clone());
                cx.background_executor()
                    .spawn(async move { rewritten.await.map(|rewritten| rewritten.text) })
            }
        };
        self.clear_error();
        let task = cx.spawn_in(window, async move |this, cx| {
            let text = request.await;
            this.update_in(cx, |this, window, cx| {
                this.place_assisted_text(text, range, &original, window, cx)
            })
            .ok();
        });
        self.assist.work = Some(AssistWork {
            progress: assist.progress(),
            _request: task,
        });
        cx.notify();
    }

    fn end_assist(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.assist.work = None;
        if self.assist.focus.contains_focused(window, cx) {
            self.body.focus_handle(cx).focus(window, cx);
        }
        cx.notify();
    }

    /// Puts the text in as one step that Undo takes back, and selects it. What the user wrote in
    /// the meantime is never replaced.
    fn place_assisted_text(
        &mut self,
        text: Result<String, AiError>,
        range: Range<usize>,
        original: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.end_assist(window, cx);
        let text = match text {
            Ok(text) if text.trim().is_empty() => {
                self.show_error("AI returned no text. Try again.", cx);
                return;
            }
            Ok(text) => text,
            Err(err) => {
                self.show_error(ai::problem(&err, cx).message, cx);
                return;
            }
        };
        self.body.update(cx, |body, cx| {
            body.commit_preedit(window, cx);
        });
        let is_unchanged = self.body.read(cx).text().get(range.clone()) == Some(original)
            && (!original.is_empty() || self.written_range(cx).is_empty());
        if !is_unchanged {
            self.show_error(TEXT_CHANGED, cx);
            return;
        }
        let selection = range.start..range.start + text.len();
        self.body.update(cx, |body, cx| {
            body.apply_edit(
                TextEdit {
                    range,
                    replacement: text,
                    selection,
                },
                window,
                cx,
            );
        });
    }

    pub(crate) fn render_assist(
        &self,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        if !ai::offers(AiCapability::ComposeAssist, cx) {
            return None;
        }
        let content = match &self.assist.work {
            Some(work) => self.render_assist_progress(work, cx),
            None => self.render_assist_menu(window, cx),
        };
        Some(
            div()
                .id("composer-assist-place")
                .debug_selector(|| "composer-assist".to_string())
                .when(self.assist.menu.is_none(), |el| {
                    el.tooltip(|_, cx| {
                        tooltip_view("Write with AI", shortcuts::hint(&ShowWritingHelp, cx), cx)
                    })
                })
                .key_context(CTX_POPOVER)
                .on_action(
                    cx.listener(|this, _: &SelectPrevItem, _, cx| {
                        this.move_assist_highlight(-1, cx)
                    }),
                )
                .on_action(
                    cx.listener(|this, _: &SelectNextItem, _, cx| {
                        this.move_assist_highlight(1, cx)
                    }),
                )
                .on_action(cx.listener(|this, _: &ConfirmItem, window, cx| {
                    let menu = this.assist.menu.as_ref();
                    match menu.and_then(|menu| menu.highlighted) {
                        Some(index) => this.choose_assist(index, window, cx),
                        None => cx.propagate(),
                    }
                }))
                .on_action(cx.listener(|this, _: &Dismiss, window, cx| {
                    if this.assist.menu.is_some() {
                        this.close_assist_menu(window, cx);
                    } else {
                        cx.propagate();
                    }
                }))
                .track_focus(&self.assist.focus)
                .flex_shrink_0()
                .child(content)
                .into_any_element(),
        )
    }

    fn render_assist_progress(&self, work: &AssistWork, cx: &mut Context<Self>) -> AnyElement {
        let colors = cx.noon().colors;
        let cancel = Button::ghost("composer-assist-cancel", "Cancel")
            .size(ButtonSize::Xs)
            .tab_stop(true)
            .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                this.end_assist(window, cx);
            }));
        div()
            .id("composer-assist-progress")
            .role(Role::Status)
            .flex()
            .items_center()
            .gap(px(6.0))
            .text_size(px(TypeScale::XS))
            .text_color(colors.text_3)
            .child(Spinner::new().size(12.0))
            .child(work.progress.clone())
            .child(
                div()
                    .debug_selector(|| "composer-assist-cancel".to_string())
                    .child(cancel),
            )
            .into_any_element()
    }

    fn render_assist_menu(&self, window: &Window, cx: &mut Context<Self>) -> AnyElement {
        let has_text = !self.written_range(cx).is_empty();
        let menu = self.assist.menu.as_ref();
        let entries: Vec<MenuEntry> = menu
            .map(|menu| self.assist_choices(menu.page, cx))
            .unwrap_or_default()
            .into_iter()
            .enumerate()
            .map(|(index, (choice, label, is_enabled))| {
                MenuEntry::item(
                    MenuEntryItem::new(("composer-assist-choice", index), label)
                        .disabled(!is_enabled)
                        .active(menu.and_then(|menu| menu.highlighted) == Some(index))
                        .has_submenu(matches!(choice, MenuChoice::Show(_)))
                        .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
                            this.choose_assist(index, window, cx)
                        })),
                )
            })
            .collect();
        let trigger = Button::ghost(
            "composer-assist",
            if has_text { "Rewrite" } else { "Write" },
        )
        .size(ButtonSize::Xs)
        .leading_icon(IconName::SquarePen)
        .trailing_icon(IconName::ChevronDown)
        .disabled(self.pane() == ComposerPane::Preview)
        .tab_stop(true)
        .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
            this.open_assist_menu(MenuPage::Commands, window, cx)
        }));
        let is_open = menu.is_some();
        div()
            .child(
                DropdownMenu::new(trigger, entries)
                    .open(is_open)
                    .align(MenuAlign::End)
                    .dense(true)
                    .width(MENU_WIDTH),
            )
            .when(is_open, |el| {
                let viewport = window.viewport_size();
                el.child(
                    deferred(
                        anchored().position(point(px(0.0), px(0.0))).child(
                            div()
                                .w(viewport.width)
                                .h(viewport.height)
                                .occlude()
                                .on_mouse_down(
                                    MouseButton::Left,
                                    cx.listener(|this, _, window, cx| {
                                        cx.stop_propagation();
                                        window.prevent_default();
                                        this.close_assist_menu(window, cx);
                                    }),
                                ),
                        ),
                    )
                    .with_priority(MENU_SCRIM_LAYER),
                )
            })
            .into_any_element()
    }
}
