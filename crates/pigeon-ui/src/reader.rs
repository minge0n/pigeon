pub mod envelope;

use std::cell::Cell;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;

use chrono::{DateTime, Datelike, Utc};
use gpui::{
    Action, AnyElement, App, Bounds, ClickEvent, Context, FocusHandle, Hsla, MouseButton,
    MouseDownEvent, Pixels, ScrollHandle, SharedString, Window, canvas, div, point, prelude::*, px,
    relative,
};
use noon::{
    Avatar, AvatarSize, Badge, Button, ButtonSize, DropdownMenu, FontWeight, Icon, IconButton,
    IconName, Kbd, MotionDuration, MotionExt, NoonAppExt, NoonColors, Radius, SETTLE_RISE_PX,
    ToastTone, TypeScale, tabular_nums,
};
use pigeon_core::email_ast::ImageSource;
use pigeon_core::ical::Tz;
use pigeon_core::markdown_mime::ComposeMode;
use pigeon_core::model::{AttachmentMeta, EmailAddress, MessageId, SystemRole};

use crate::account_identity::visible_text;
use crate::actions::{
    ForwardThread, MoveToTrash, NextThread, OpenInNewWindow, OpenThread, PrevThread,
    ReplyAllThread, ReplyThread, SnoozeThread, ToggleDone,
};
use crate::bridge::{MessageDetail, ThreadDetail};
use crate::chrome::{TOOLBAR_BUTTON_SIZE, toolbar, toolbar_button, toolbar_group};
use crate::composer::{ComposeRequest, draft_of_message};
use crate::conversation_summary::{ConversationSummary, EventExtraction};
use crate::invite_card::FailedReply;
use crate::local_time::local_time;
use crate::preferences::Preferences;
use crate::reader_attachments::AttachmentDownloads;
use crate::reader_body::{BodyRenderer, QuoteKey};
use crate::reader_images::{ReaderImages, sender_of};
use crate::reader_original::{OriginalView, view_control_slots};
use crate::reader_selection::{ReaderText, SelectionArea, TextSource, render_selection_layer};
use crate::secondary_windows::is_being_written;
use crate::shortcuts;
use crate::webview::{WebViewClearElement, WindowWebViewRegistry};
use crate::workspace::PigeonWorkspace;
use crate::workspace_menu::MenuPlacement;
use envelope::{MessageEnvelope, distinct_name};

pub(crate) const READING_COLUMN_MAX_WIDTH_PX: f32 = 760.0;
pub(crate) const READER_INSET_PX: f32 = 20.0;
/// The text of a message starts below the name of its sender.
const MESSAGE_TEXT_INSET_PX: f32 = 34.0;
const LABELED_ACTIONS_MIN_WIDTH_PX: f32 = 660.0;
const TOOLBAR_INSET_PX: f32 = 8.0;
const ACTION_GAP_PX: f32 = 2.0;
const CONVERSATION_BAR_HEIGHT_PX: f32 = 40.0;
const PARTICIPANT_PREVIEW_LIMIT: usize = 6;
/// Below this the buttons beside the names go to a line of their own.
const PARTICIPANTS_MIN_WIDTH_PX: f32 = 160.0;

#[derive(Debug, Default)]
pub struct ReaderState {
    pub html_view: bool,
    initially_expanded: HashSet<MessageId>,
    message_overrides: HashMap<MessageId, bool>,
    /// The messages that show every address of their sender and recipients.
    open_envelopes: HashSet<MessageId>,
    /// The message the user last opened, which message shortcuts act on and the page shows.
    pub(crate) focused_message: Option<MessageId>,
    pub(crate) open_quotes: HashSet<QuoteKey>,
    pub(crate) text: ReaderText,
    pub(crate) images: ReaderImages,
    pub(crate) original: OriginalView,
    /// Whether the user wants the colors of the sender in a dark theme.
    pub(crate) shows_light_page: bool,
    /// Whether every message of the conversation is open, one below the other.
    pub(crate) expands_all: bool,
    /// Whether the list above the page has room for all messages and not only for a few.
    pub(crate) lists_all_messages: bool,
    pub(crate) message_list: ScrollHandle,
    /// What lies above the page of a message, such as the summary.
    pub(crate) page_header: ScrollHandle,
    /// The rows of the list, which Tab goes through. They keep the keyboard when one is opened.
    pub(crate) message_rows: Vec<(MessageId, FocusHandle)>,
    /// The message that the list was scrolled to last.
    pub(crate) listed_message: Option<MessageId>,
    pub(crate) failed_reply: Option<FailedReply>,
    pub(crate) downloads: AttachmentDownloads,
    /// The message to scroll to as soon as its place is known.
    pub(crate) scroll_target: Rc<Cell<Option<MessageId>>>,
    /// Where the list of all attachments hangs from.
    pub(crate) attachments_place: Rc<Cell<Bounds<Pixels>>>,
    pub(crate) attachment_list: ScrollHandle,
    pub(crate) summary: Option<ConversationSummary>,
    pub(crate) extraction: Option<EventExtraction>,
}

impl ReaderState {
    pub(crate) fn expand(&mut self, message_id: MessageId, newest: Option<MessageId>) {
        if !self.is_expanded(message_id, newest) {
            self.message_overrides.insert(message_id, true);
        }
    }

    pub fn has_open_quotes(&self) -> bool {
        !self.open_quotes.is_empty()
    }

    pub fn allows_remote_images(&self, message_id: MessageId) -> bool {
        self.images.allows_remote(message_id)
    }

    pub fn loaded_image_count(&self) -> usize {
        self.images.loaded_count()
    }

    fn is_expanded(&self, message_id: MessageId, newest: Option<MessageId>) -> bool {
        self.message_overrides
            .get(&message_id)
            .copied()
            .unwrap_or_else(|| {
                self.expands_all
                    || newest == Some(message_id)
                    || self.initially_expanded.contains(&message_id)
            })
    }
}

/// Whether a message is open, and whether a click on its header changes that.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum HeaderState {
    /// The only message, which is always open.
    Alone,
    Open,
    Closed,
}

type WorkspaceCommand = fn(&mut PigeonWorkspace, &mut Window, &mut Context<PigeonWorkspace>);

#[derive(Clone)]
struct BarAction {
    id: &'static str,
    icon: IconName,
    label: &'static str,
    shortcut: Option<&'static dyn Action>,
    active: bool,
    disabled: bool,
    run: WorkspaceCommand,
}

fn display_name(address: &EmailAddress) -> String {
    distinct_name(address).unwrap_or_else(|| visible_text(&address.email))
}

pub(crate) fn sender_name(detail: &MessageDetail) -> String {
    sender_label(&detail.message.from)
}

/// The name for the `From` line of a message.
pub(crate) fn sender_label(from: &[EmailAddress]) -> String {
    from.first()
        .map(display_name)
        .unwrap_or_else(|| "Unknown sender".to_string())
}

pub(crate) fn format_message_time(at: DateTime<Utc>, now: DateTime<Utc>, tz: Tz) -> String {
    let local = local_time(at, tz);
    let local_now = now.with_timezone(&tz);
    if local.date_naive() == local_now.date_naive() {
        local.format("Today · %H:%M").to_string()
    } else if local.year() == local_now.year() {
        local.format("%a, %b %-d · %H:%M").to_string()
    } else {
        local.format("%b %-d, %Y · %H:%M").to_string()
    }
}

fn participants(detail: &ThreadDetail) -> Vec<&EmailAddress> {
    let mut seen = HashSet::new();
    detail
        .messages
        .iter()
        .flat_map(|message| {
            message
                .message
                .from
                .iter()
                .chain(&message.message.to)
                .chain(&message.message.cc)
        })
        .chain(&detail.summary.participants_preview)
        .filter(|address| seen.insert(address.normalized_email()))
        .collect()
}

pub(crate) fn newest_message_id(detail: &ThreadDetail) -> Option<MessageId> {
    detail
        .messages
        .iter()
        .max_by_key(|message| message.message.sent_at)
        .map(|message| message.message.id)
}

pub(crate) fn has_html(message: &MessageDetail) -> bool {
    let html = message.ast.sanitized_html.as_deref();
    html.is_some_and(|html| !html.trim().is_empty())
}

pub(crate) fn has_html_message(detail: &ThreadDetail) -> bool {
    detail.messages.iter().any(has_html)
}

/// The files of a conversation. A picture in the text is one of them only when it is not drawn.
pub(crate) fn listed_attachments<'a>(
    detail: &'a ThreadDetail,
    images: &ReaderImages,
) -> impl Iterator<Item = &'a AttachmentMeta> {
    detail
        .attachments
        .iter()
        .filter(|attachment| !attachment.is_inline || images.is_left_out(attachment))
}

impl PigeonWorkspace {
    pub(crate) fn render_reader(&mut self, width: f32, cx: &mut Context<Self>) -> AnyElement {
        self.load_original(cx);
        self.follow_open_message(cx);
        let colors = cx.noon().colors;

        let root = div()
            .id("reader")
            .relative()
            .size_full()
            .min_w_0()
            .flex()
            .flex_col()
            .bg(colors.bg);

        let picked = self
            .is_multi_selecting()
            .then(|| self.selected_threads().len());
        let Some(detail) = self.mail.detail.as_ref().filter(|_| picked.is_none()) else {
            let placeholder = match picked {
                Some(count) => self.render_reader_selection(count, colors),
                None => self.render_reader_empty(colors, cx),
            };
            return root
                .when(self.viewed_thread.is_none(), |el| {
                    el.child(
                        toolbar("reader-toolbar", colors)
                            .justify_end()
                            .px(px(8.0))
                            .child(self.render_trailing_toolbar(width, cx)),
                    )
                })
                .child(placeholder)
                .child(WebViewClearElement)
                .into_any_element();
        };

        let action_bar = self.render_reader_toolbar(detail, width, cx);
        let shows_page = self.reader.html_view && has_html_message(detail);
        let page = shows_page
            .then(|| self.sandboxed_page(detail, cx))
            .flatten();
        let shows_document = page.is_some();
        let body = if shows_page {
            self.render_reader_page(detail, page, cx)
        } else {
            self.render_reader_column(detail, cx)
        };

        root.child(action_bar)
            .child(body)
            .children(self.render_conversation_bar(detail, cx))
            .when(!shows_document, |el| el.child(WebViewClearElement))
            .into_any_element()
    }

    /// Below a conversation: how long it is, and the switch between one open message and all.
    fn render_conversation_bar(
        &self,
        detail: &ThreadDetail,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let count = self.shown_messages(detail, cx).len();
        if count < 2 {
            return None;
        }
        let colors = cx.noon().colors;
        let (label, icon) = if self.reader.expands_all {
            ("Collapse All", IconName::ChevronUp)
        } else {
            ("Expand All", IconName::ChevronDown)
        };
        let toggle = Button::ghost("toggle-conversation", label)
            .size(ButtonSize::Xs)
            .leading_icon(icon)
            .on_click(cx.listener(|this, _: &ClickEvent, _, cx| this.toggle_conversation(cx)));
        Some(
            div()
                .debug_selector(|| "conversation-bar".to_string())
                .flex_shrink_0()
                .h(px(CONVERSATION_BAR_HEIGHT_PX))
                .pl(px(READER_INSET_PX))
                .pr(px(READER_INSET_PX - ButtonSize::Xs.padding_x_px()))
                .flex()
                .items_center()
                .justify_between()
                .border_t_1()
                .border_color(colors.border)
                .child(
                    div()
                        .text_size(px(TypeScale::XS))
                        .text_color(colors.text_3)
                        .font_features(tabular_nums())
                        .child(format!("{count} messages")),
                )
                .child(
                    div()
                        .debug_selector(|| "toggle-conversation".to_string())
                        .child(toggle),
                )
                .into_any_element(),
        )
    }

    /// Opens every message, or goes back to the one that was open before.
    pub fn toggle_conversation(&mut self, cx: &mut Context<Self>) {
        self.reader.expands_all = !self.reader.expands_all;
        self.reader.message_overrides.clear();
        self.reader.initially_expanded.clear();
        if !self.reader.expands_all
            && let Some(focused) = self.reader.focused_message
        {
            let newest = self.mail.detail.as_ref().and_then(newest_message_id);
            let overrides = newest.map(|id| (id, false)).into_iter();
            self.reader.message_overrides = overrides.chain([(focused, true)]).collect();
        }
        self.reader.text.clear();
        cx.notify();
    }

    fn render_reader_selection(&self, count: usize, colors: NoonColors) -> AnyElement {
        div()
            .debug_selector(|| "reader-selection".to_string())
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .gap(px(10.0))
            .px(px(16.0))
            .child(
                Icon::new(IconName::ListChecks)
                    .size(20.0)
                    .color(colors.text_4),
            )
            .child(
                div()
                    .text_size(px(TypeScale::SM))
                    .text_color(colors.text_2)
                    .child(format!("{count} conversations selected")),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(6.0))
                    .text_size(px(TypeScale::XS))
                    .text_color(colors.text_3)
                    .child(Kbd::new("esc"))
                    .child("to clear"),
            )
            .into_any_element()
    }

    fn render_reader_empty(&self, colors: NoonColors, cx: &App) -> AnyElement {
        let is_viewer = self.viewed_thread.is_some();
        let next = shortcuts::hint(&NextThread, cx);
        let moves = next
            .zip(shortcuts::hint(&PrevThread, cx))
            .filter(|_| !is_viewer);
        div()
            .debug_selector(|| "reader-empty".to_string())
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .gap(px(10.0))
            .px(px(16.0))
            .child(Icon::new(IconName::Mail).size(20.0).color(colors.text_4))
            .child(
                div()
                    .text_size(px(TypeScale::SM))
                    .text_color(colors.text_2)
                    .text_center()
                    .child(if is_viewer {
                        "This conversation is no longer here"
                    } else {
                        "No conversation selected"
                    }),
            )
            .when_some(moves, |el, (next, previous)| {
                el.child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(6.0))
                        .text_size(px(TypeScale::XS))
                        .text_color(colors.text_3)
                        .child(Kbd::new(next))
                        .child("/")
                        .child(Kbd::new(previous))
                        .child("to move"),
                )
            })
            .into_any_element()
    }

    fn render_reader_toolbar(
        &self,
        detail: &ThreadDetail,
        width: f32,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let colors = cx.noon().colors;
        let summary = &detail.summary;
        let is_draft = self.offers_draft_actions(detail);
        let done = summary.is_done_archived;
        let for_drafts = vec![
            BarAction {
                id: "reader-edit",
                icon: IconName::SquarePen,
                label: "Edit Draft",
                shortcut: Some(&OpenThread),
                active: false,
                disabled: false,
                run: |this, _, cx| this.resume_draft(None, cx),
            },
            BarAction {
                id: "reader-delete-draft",
                icon: IconName::Trash,
                label: "Delete Draft",
                shortcut: Some(&MoveToTrash),
                active: false,
                disabled: false,
                run: Self::trash_selected,
            },
        ];
        let primary = vec![
            BarAction {
                id: "reader-done",
                icon: if done {
                    IconName::Undo
                } else {
                    IconName::Check
                },
                label: if done { "Reopen" } else { "Done" },
                shortcut: Some(&ToggleDone),
                active: false,
                disabled: false,
                run: Self::toggle_done,
            },
            BarAction {
                id: "reader-snooze",
                icon: IconName::Clock,
                label: "Snooze",
                shortcut: Some(&SnoozeThread),
                active: summary.snoozed_until.is_some(),
                disabled: false,
                run: Self::open_snooze_picker,
            },
            BarAction {
                id: "reader-reply",
                icon: IconName::Reply,
                label: "Reply",
                shortcut: Some(&ReplyThread),
                active: false,
                disabled: false,
                run: |this, _, cx| this.open_reply(ComposeMode::Reply, cx),
            },
        ];
        let secondary = vec![
            BarAction {
                id: "reader-reply-all",
                icon: IconName::ReplyAll,
                label: "Reply all",
                shortcut: Some(&ReplyAllThread),
                active: false,
                disabled: false,
                run: |this, _, cx| this.open_reply(ComposeMode::ReplyAll, cx),
            },
            BarAction {
                id: "reader-forward",
                icon: IconName::Forward,
                label: "Forward",
                shortcut: Some(&ForwardThread),
                active: false,
                disabled: false,
                run: |this, _, cx| this.open_reply(ComposeMode::Forward, cx),
            },
        ];
        let toggles = vec![
            BarAction {
                id: "reader-pin",
                icon: IconName::Pin,
                label: if summary.is_pinned { "Unpin" } else { "Pin" },
                shortcut: None,
                active: summary.is_pinned,
                disabled: false,
                run: Self::toggle_pin,
            },
            BarAction {
                id: "reader-star",
                icon: IconName::Star,
                label: if summary.is_starred { "Unstar" } else { "Star" },
                shortcut: None,
                active: summary.is_starred,
                disabled: false,
                run: Self::toggle_star,
            },
            BarAction {
                id: "reader-mute",
                icon: IconName::VolumeOff,
                label: if summary.is_muted { "Unmute" } else { "Mute" },
                shortcut: None,
                active: summary.is_muted,
                disabled: false,
                run: Self::toggle_mute,
            },
            BarAction {
                id: "reader-trash",
                icon: IconName::Trash,
                label: "Move to Trash",
                shortcut: None,
                active: false,
                disabled: false,
                run: Self::trash_selected,
            },
        ];

        let (primary, others) = match is_draft {
            true => (for_drafts, Vec::new()),
            false => (primary, [secondary, toggles].concat()),
        };

        let overflow_entries = self.menu_entries(MenuPlacement::ReaderOverflow, cx);
        let is_overflow_open = overflow_entries.is_some();
        // The controls of the view keep their room, and the rest shares what is left.
        let slot = TOOLBAR_BUTTON_SIZE + ACTION_GAP_PX;
        let width = width - view_control_slots(detail, cx) as f32 * (slot + 4.0);
        let shows_labels = width >= LABELED_ACTIONS_MIN_WIDTH_PX;
        let icon_slots = if shows_labels {
            usize::MAX
        } else {
            // Open in new window, close, the palette, and the buttons of the rail while it is
            // closed.
            let trailing_buttons = match self.viewed_thread {
                Some(_) => 0.0,
                None => 3.0 + self.rail_toggle_count(cx) as f32,
            };
            let room = width - TOOLBAR_INSET_PX * 2.0 - trailing_buttons * (slot + 4.0);
            (room / slot).max(0.0) as usize
        };
        let labeled = |action: BarAction, cx: &mut Context<Self>| {
            let run = action.run;
            let label: SharedString = action.label.into();
            let keys = action.shortcut.and_then(|it| shortcuts::hint(it, cx));
            div()
                .id(SharedString::from(format!("{}-tip", action.id)))
                .debug_selector(move || action.id.to_string())
                .flex_shrink_0()
                .tooltip(move |_, cx| noon::tooltip_view(label.clone(), keys.clone(), cx))
                .child(
                    Button::ghost(action.id, action.label)
                        .size(ButtonSize::Xs)
                        .leading_icon(action.icon)
                        .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
                            run(this, window, cx)
                        })),
                )
                .into_any_element()
        };
        let icon_only = |action: BarAction, cx: &mut Context<Self>| {
            let run = action.run;
            let button = toolbar_button(action.id, action.icon)
                .icon_size(15.0)
                .active(action.active)
                .disabled(action.disabled)
                .tooltip(action.label)
                .when_some(
                    action.shortcut.and_then(|it| shortcuts::hint(it, cx)),
                    IconButton::shortcut,
                )
                .on_click(
                    cx.listener(move |this, _: &ClickEvent, window, cx| run(this, window, cx)),
                );
            div()
                .debug_selector(move || action.id.to_string())
                .child(button)
                .into_any_element()
        };
        let overflow = toolbar_button("reader-more", IconName::More)
            .active(is_overflow_open)
            .tooltip("More")
            .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                this.open_reader_overflow(window, cx)
            }));
        let overflow = DropdownMenu::new(overflow, overflow_entries.unwrap_or_default())
            .open(is_overflow_open)
            .dense(true);
        let mut actions: Vec<AnyElement> = Vec::new();
        for action in primary {
            actions.push(if shows_labels {
                labeled(action, cx)
            } else {
                icon_only(action, cx)
            });
        }
        for action in others {
            actions.push(icon_only(action, cx));
        }
        if !is_draft {
            actions.truncate(icon_slots.saturating_sub(1));
            actions.push(
                div()
                    .debug_selector(|| "reader-more".to_string())
                    .child(overflow)
                    .into_any_element(),
            );
        }

        toolbar("reader-toolbar", colors)
            .justify_between()
            .px(px(TOOLBAR_INSET_PX))
            .child(toolbar_group().gap(px(ACTION_GAP_PX)).children(actions))
            .child(
                div()
                    .flex()
                    .flex_shrink_0()
                    .items_center()
                    .gap(px(4.0))
                    .children(self.render_view_controls(detail, cx))
                    .when(self.viewed_thread.is_none(), |el| {
                        el.child(self.render_open_window_button(cx))
                            .child(self.render_close_button(cx))
                            .child(self.render_trailing_toolbar(width, cx))
                    }),
            )
            .into_any_element()
    }

    fn render_open_window_button(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        toolbar_group().child(
            div()
                .debug_selector(|| "reader-open-window".to_string())
                .child(
                    toolbar_button("reader-open-window", IconName::External)
                        .icon_size(15.0)
                        .tooltip("Open in new window")
                        .when_some(shortcuts::hint(&OpenInNewWindow, cx), IconButton::shortcut)
                        .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                            if let Some(thread_id) = this.mail.selected {
                                this.view_thread(thread_id, cx);
                            }
                        })),
                ),
        )
    }

    fn render_close_button(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        toolbar_group().child(
            div().debug_selector(|| "reader-close".to_string()).child(
                toolbar_button("reader-close", IconName::X)
                    .icon_size(15.0)
                    .tooltip("Close conversation")
                    .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                        this.close_conversation(window, cx)
                    })),
            ),
        )
    }

    /// Whether the user wrote what is open and has not sent it, so there is nothing to file or to
    /// answer.
    pub(crate) fn offers_draft_actions(&self, detail: &ThreadDetail) -> bool {
        let mut messages = detail.messages.iter();
        self.is_showing(SystemRole::Drafts) || messages.all(|message| message.message.is_draft)
    }

    pub(crate) fn has_draft_open(&self) -> bool {
        let detail = self.mail.detail.as_ref();
        detail.is_some_and(|detail| self.offers_draft_actions(detail))
    }

    /// The draft that the user looks at in this conversation, or else its newest one.
    pub(crate) fn draft_in_view<'a>(
        &self,
        detail: &'a ThreadDetail,
        cx: &App,
    ) -> Option<&'a MessageDetail> {
        let is_open = self.mail.selected == Some(detail.summary.id);
        let on_page = self.page_message(detail, cx).filter(|_| is_open);
        let mut messages = detail.messages.iter();
        on_page
            .filter(|message| message.message.is_draft)
            .or_else(|| messages.rfind(|message| message.message.is_draft))
    }

    fn render_reader_column(&self, detail: &ThreadDetail, cx: &mut Context<Self>) -> AnyElement {
        self.reader.text.texts.clear();
        let thread_id = detail.summary.id;
        let mut column = div()
            .max_w(px(READING_COLUMN_MAX_WIDTH_PX))
            .w_full()
            .min_w_0()
            .flex()
            .flex_col();
        if let Some(summary) = self.render_conversation_summary(detail, cx) {
            column = column.child(div().pt(px(16.0)).child(summary));
        }
        if let Some(invite) = &detail.correlated_invite {
            column = column.child(
                div()
                    .pt(px(16.0))
                    .child(self.render_invite_card(invite, cx)),
            );
        }
        column = column.child(self.render_messages(detail, cx));

        let message_area = div()
            .id(SharedString::from(format!("reader-scroll-{thread_id}")))
            .size_full()
            .overflow_y_scroll()
            .track_scroll(&self.reader.text.scroll)
            .child(
                div()
                    .w_full()
                    .px(px(READER_INSET_PX))
                    .pb(px(48.0))
                    .child(column.rise_in(
                        SharedString::from(format!("reader-{thread_id}-{}", self.mode_generation)),
                        SETTLE_RISE_PX,
                        MotionDuration::SETTLE,
                    )),
            );
        let area = SelectionArea {
            scroll: self.reader.text.scroll.clone(),
            holds: |_| true,
        };
        let header = div()
            .flex_shrink_0()
            .pb(px(12.0))
            .border_b_1()
            .border_color(cx.noon().colors.border)
            .child(self.render_conversation_header(detail, cx));
        div()
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .child(header)
            .child(
                div()
                    .relative()
                    .flex_1()
                    .min_h_0()
                    .child(render_selection_layer(area, cx))
                    .child(message_area),
            )
            .into_any_element()
    }

    /// What the conversation is about and who takes part. Both views start with it, so it stays in
    /// its place when the user goes from one to the other.
    pub(crate) fn render_conversation_header(
        &self,
        detail: &ThreadDetail,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let colors = cx.noon().colors;
        let subject = match detail.summary.subject.trim() {
            "" => "(no subject)",
            subject => subject,
        };
        let people = participants(detail);
        let hidden = people.len().saturating_sub(PARTICIPANT_PREVIEW_LIMIT);
        let listed = &people[..people.len() - hidden];
        let mut actions = self.render_ai_reader_actions(cx);
        actions.extend(self.render_attachments_button(detail, cx));
        div()
            .px(px(READER_INSET_PX))
            .pt(px(14.0))
            .flex()
            .flex_col()
            .gap(px(4.0))
            .min_w_0()
            .child(
                div()
                    .debug_selector(|| "reader-subject".to_string())
                    .text_size(px(TypeScale::XL))
                    .line_clamp(2)
                    .text_ellipsis()
                    .font_weight(FontWeight::SEMIBOLD)
                    .line_height(relative(1.3))
                    .text_color(colors.text_1)
                    .child(subject.to_string()),
            )
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_start()
                    .gap_x(px(12.0))
                    .gap_y(px(8.0))
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(PARTICIPANTS_MIN_WIDTH_PX))
                            .flex()
                            .flex_wrap()
                            .gap_x(px(4.0))
                            .text_size(px(TypeScale::SM))
                            .text_color(colors.text_2)
                            .child(self.render_people(
                                format!("participants-{}", detail.summary.id),
                                listed,
                                cx,
                            ))
                            .when(hidden > 0, |el| el.child(format!("+{hidden}"))),
                    )
                    .when(!actions.is_empty(), |el| {
                        el.child(
                            div()
                                .flex()
                                .flex_wrap()
                                .items_center()
                                .gap(px(6.0))
                                .children(actions),
                        )
                    }),
            )
            .children(
                self.render_thread_status(detail)
                    .map(|status| div().pt(px(4.0)).child(status)),
            )
            .into_any_element()
    }

    pub(crate) fn render_thread_status(&self, detail: &ThreadDetail) -> Option<AnyElement> {
        let summary = &detail.summary;
        let tz = self.backend.display_timezone();
        let mut badges: Vec<AnyElement> = Vec::new();
        if summary.is_pinned {
            badges.push(Badge::new("Pinned").icon(IconName::Pin).into_any_element());
        }
        if summary.is_starred {
            badges.push(
                Badge::new("Starred")
                    .icon(IconName::Star)
                    .into_any_element(),
            );
        }
        if summary.is_muted {
            badges.push(
                Badge::new("Muted")
                    .icon(IconName::VolumeOff)
                    .into_any_element(),
            );
        }
        if let Some(until) = summary.snoozed_until {
            let label = local_time(until, tz).format("Snoozed · %a %H:%M");
            badges.push(
                Badge::new(label.to_string())
                    .icon(IconName::Clock)
                    .into_any_element(),
            );
        }
        if summary.is_done_archived {
            badges.push(Badge::new("Done").icon(IconName::Check).into_any_element());
        }
        (!badges.is_empty()).then(|| {
            div()
                .flex()
                .flex_wrap()
                .items_center()
                .gap(px(6.0))
                .children(badges)
                .into_any_element()
        })
    }

    /// The drafts that are open in composers are not also listed as messages.
    pub(crate) fn shown_messages<'a>(
        &self,
        detail: &'a ThreadDetail,
        cx: &App,
    ) -> Vec<&'a MessageDetail> {
        detail
            .messages
            .iter()
            .filter(|message| !is_being_written(message.message.id, cx))
            .collect()
    }

    fn render_messages(&self, detail: &ThreadDetail, cx: &mut Context<Self>) -> AnyElement {
        let colors = cx.noon().colors;
        let shown = self.shown_messages(detail, cx);
        let newest = shown
            .iter()
            .max_by_key(|message| message.message.sent_at)
            .map(|message| message.message.id);
        let toggleable = shown.len() > 1;
        let mut list = div().flex().flex_col().min_w_0();
        for (index, message) in shown.into_iter().enumerate() {
            let expanded = !toggleable || self.reader.is_expanded(message.message.id, newest);
            let state = if expanded { "open" } else { "closed" };
            list = list.child(
                div()
                    .debug_selector(move || format!("message-{index}-{state}"))
                    .relative()
                    .min_w_0()
                    .when(index > 0, |el| el.border_t_1().border_color(colors.border))
                    .children(self.render_scroll_target(message.message.id))
                    .child(self.render_message(detail, message, expanded, toggleable, cx)),
            );
        }
        list.into_any_element()
    }

    /// Scrolls the reader so that this message is at the top, when that was asked for.
    fn render_scroll_target(&self, message_id: MessageId) -> Option<impl IntoElement + use<>> {
        let target = self.reader.scroll_target.clone();
        if target.get() != Some(message_id) {
            return None;
        }
        let scroll = self.reader.text.scroll.clone();
        let probe = canvas(
            move |bounds, window, _| {
                if target.take().is_some() {
                    let offset = scroll.offset().y + scroll.bounds().top() - bounds.top();
                    scroll.set_offset(point(px(0.0), offset));
                    window.request_animation_frame();
                }
            },
            |_, (), _, _| {},
        );
        Some(probe.absolute().top_0().left_0().size_0())
    }

    fn render_message(
        &self,
        detail: &ThreadDetail,
        message: &MessageDetail,
        expanded: bool,
        toggleable: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let message_id = message.message.id;
        let state = match (expanded, toggleable) {
            (true, false) => HeaderState::Alone,
            (true, true) => HeaderState::Open,
            (false, _) => HeaderState::Closed,
        };
        let header = self.render_message_header(message, state, cx);
        if !expanded {
            return header;
        }

        let body = div()
            .flex()
            .flex_col()
            .gap(px(12.0))
            .min_w_0()
            .pb(px(20.0))
            .pl(px(MESSAGE_TEXT_INSET_PX))
            .children(self.render_draft_button(message, cx))
            .children(
                (!message.ast.remote_image_urls.is_empty())
                    .then(|| self.render_image_banner(&[message], cx))
                    .flatten(),
            )
            .child(self.render_message_text(message, cx))
            .children(
                self.render_attachments(detail, message_id, cx)
                    .map(|attachments| div().pt(px(4.0)).child(attachments)),
            );
        let body = if self.reader.message_overrides.contains_key(&message_id) {
            body.rise_in(
                SharedString::from(format!("message-body-{message_id}")),
                SETTLE_RISE_PX,
                MotionDuration::SETTLE,
            )
            .into_any_element()
        } else {
            body.into_any_element()
        };

        div()
            .flex()
            .flex_col()
            .min_w_0()
            .child(header)
            .child(body)
            .into_any_element()
    }

    /// The body of a message in the text styles of Pigeon.
    pub(crate) fn render_message_text(
        &self,
        message: &MessageDetail,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let colors = cx.noon().colors;
        let message_id = message.message.id;
        let source = TextSource::Message(message_id);
        let image_for = |source: &ImageSource| self.reader.images.resolve(message_id, source);
        let mut body_renderer =
            BodyRenderer::new(message_id, colors, &self.reader.open_quotes, &image_for).selectable(
                source,
                self.reader.text.texts.clone(),
                self.reader.text.selected_in(source),
            );
        div()
            .flex()
            .flex_col()
            .gap(px(12.0))
            .min_w_0()
            .text_size(px(TypeScale::MD))
            .line_height(relative(1.6))
            .text_color(colors.text_1)
            .children(body_renderer.blocks(&message.ast.blocks, cx))
            .into_any_element()
    }

    pub(crate) fn render_draft_button(
        &self,
        message: &MessageDetail,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let message_id = message.message.id;
        message.message.is_draft.then(|| {
            div()
                .debug_selector(|| "reader-edit-draft".to_string())
                .flex()
                .child(
                    Button::outline("reader-edit-draft", "Edit Draft")
                        .size(ButtonSize::Sm)
                        .leading_icon(IconName::SquarePen)
                        .kbd("↵")
                        .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                            this.resume_draft(Some(message_id), cx)
                        })),
                )
                .into_any_element()
        })
    }

    pub(crate) fn render_attachments(
        &self,
        detail: &ThreadDetail,
        message_id: MessageId,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let attachments: Vec<AnyElement> = listed_attachments(detail, &self.reader.images)
            .filter(|attachment| attachment.message_id == message_id)
            .map(|attachment| self.render_attachment_chip(attachment, cx))
            .collect();
        (!attachments.is_empty()).then(|| {
            div()
                .flex()
                .flex_wrap()
                .gap(px(8.0))
                .children(attachments)
                .into_any_element()
        })
    }

    pub(crate) fn render_message_header(
        &self,
        message: &MessageDetail,
        state: HeaderState,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let message_id = message.message.id;
        let is_open = state != HeaderState::Closed;
        let is_toggle = state != HeaderState::Alone;
        let content = if is_open {
            self.render_open_header(message, is_toggle, cx)
        } else {
            let chevron = self.render_chevron(format!("message-chevron-{message_id}"), false, cx);
            let note = cx.noon().colors.text_3;
            self.render_closed_header(message, note, Some(chevron), cx)
        };
        div()
            .id(SharedString::from(format!("message-header-{message_id}")))
            .debug_selector(|| "message-header".to_string())
            .py(px(12.0))
            .min_w_0()
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(move |this, event: &MouseDownEvent, window, cx| {
                    this.open_message_menu(message_id, event.position, window, cx)
                }),
            )
            .when(is_toggle, |el| {
                el.cursor_pointer()
                    .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                        this.toggle_message(message_id, cx)
                    }))
            })
            .child(content)
            .into_any_element()
    }

    fn render_chevron(&self, id: String, is_open: bool, cx: &mut Context<Self>) -> AnyElement {
        let colors = cx.noon().colors;
        div()
            .flex_shrink_0()
            .size(px(16.0))
            .flex()
            .items_center()
            .justify_center()
            .spring_to(
                SharedString::from(id),
                if is_open { 90.0 } else { 0.0 },
                move |el, degrees| {
                    el.child(
                        Icon::new(IconName::ChevronRight)
                            .size(14.0)
                            .color(colors.text_3)
                            .rotate(degrees),
                    )
                },
            )
            .into_any_element()
    }

    fn render_message_time(&self, message: &MessageDetail, color: Hsla) -> gpui::Div {
        let tz = self.backend.display_timezone();
        let time = format_message_time(message.message.sent_at, Utc::now(), tz);
        div()
            .flex_shrink_0()
            .text_size(px(TypeScale::XS))
            .text_color(color)
            .font_features(tabular_nums())
            .child(time)
    }

    fn render_open_header(
        &self,
        message: &MessageDetail,
        is_toggle: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let colors = cx.noon().colors;
        let message_id = message.message.id;
        let sender = sender_name(message);
        let time_label = self.render_message_time(message, colors.text_3);
        let chevron = is_toggle
            .then(|| self.render_chevron(format!("message-chevron-{message_id}"), true, cx));
        let from = message.message.from.first();
        let email = from.filter(|address| distinct_name(address).is_some());
        let envelope = MessageEnvelope::of(&message.message, self.backend.display_timezone());
        let shows_envelope = self.reader.open_envelopes.contains(&message_id);
        let sender_line = div()
            .id(SharedString::from(format!("message-sender-{message_id}")))
            .debug_selector(|| "message-sender".to_string())
            .flex_1()
            .min_w_0()
            .flex()
            .flex_wrap()
            .items_baseline()
            .gap_x(px(6.0))
            .when_some(from.cloned(), |el, address| {
                el.on_mouse_down(
                    MouseButton::Right,
                    cx.listener(move |this, event: &MouseDownEvent, window, cx| {
                        cx.stop_propagation();
                        this.open_address_menu(&address, event.position, window, cx);
                    }),
                )
            })
            .child(
                div()
                    .text_size(px(TypeScale::SM))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(colors.text_1)
                    .child(sender.clone()),
            )
            .when_some(email, |el, address| {
                el.child(
                    div()
                        .debug_selector(|| "message-sender-email".to_string())
                        .min_w_0()
                        .truncate()
                        .text_size(px(TypeScale::XS))
                        .text_color(colors.text_3)
                        .child(format!("<{}>", visible_text(&address.email))),
                )
            });
        div()
            .flex()
            .items_start()
            .gap(px(10.0))
            .child(Avatar::new(sender).size(AvatarSize::Sm))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .child(
                        div()
                            .flex()
                            .items_start()
                            .gap(px(10.0))
                            .child(sender_line)
                            .child(time_label)
                            .children(chevron),
                    )
                    .child(self.render_envelope_toggle(message_id, &envelope, shows_envelope, cx))
                    .when(shows_envelope, |el| {
                        el.child(self.render_envelope(message_id, &envelope, cx))
                    }),
            )
            .into_any_element()
    }

    /// One line for a message. `note` is the color of all but the sender.
    pub(crate) fn render_closed_header(
        &self,
        message: &MessageDetail,
        note: Hsla,
        chevron: Option<AnyElement>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let colors = cx.noon().colors;
        let sender = sender_name(message);
        let time_label = self.render_message_time(message, note);
        let snippet = message
            .message
            .novel_snippet
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        div()
            .flex()
            .items_center()
            .gap(px(10.0))
            .child(Avatar::new(sender.clone()).size(AvatarSize::Sm))
            .child(
                div()
                    .flex_shrink_0()
                    .max_w(relative(0.4))
                    .truncate()
                    .text_size(px(TypeScale::SM))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(colors.text_1)
                    .child(sender),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_size(px(TypeScale::SM))
                    .text_color(note)
                    .child(snippet),
            )
            .child(time_label)
            .children(chevron)
            .into_any_element()
    }

    /// Names a right-click can copy or write to.
    fn render_people(
        &self,
        id: String,
        people: &[&EmailAddress],
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let last = people.len().saturating_sub(1);
        let names = people.iter().enumerate().map(|(index, address)| {
            let person = (*address).clone();
            let name = display_name(address);
            let separator = if index < last { "," } else { "" };
            let email: SharedString = visible_text(&address.email).into();
            div()
                .id(SharedString::from(format!("{id}-{index}")))
                .tooltip(move |_, cx| noon::tooltip_view(email.clone(), None, cx))
                .on_mouse_down(
                    MouseButton::Right,
                    cx.listener(move |this, event: &MouseDownEvent, window, cx| {
                        cx.stop_propagation();
                        this.open_address_menu(&person, event.position, window, cx);
                    }),
                )
                .child(format!("{name}{separator}"))
        });
        div()
            .flex()
            .flex_wrap()
            .gap_x(px(4.0))
            .children(names)
            .into_any_element()
    }

    /// Offers the images of `messages`, which all have some that only the network can fill in.
    pub(crate) fn render_image_banner(
        &self,
        messages: &[&MessageDetail],
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let colors = cx.noon().colors;
        let blocked: Vec<&MessageDetail> = messages
            .iter()
            .copied()
            .filter(|message| !self.reader.images.allows_remote(message.message.id))
            .collect();
        let sender = sender_of(blocked.first()?).map(|address| address.email.clone());
        let is_same_sender = blocked
            .iter()
            .all(|message| sender_of(message).map(|address| &address.email) == sender.as_ref());
        let blocked: Vec<MessageId> = blocked.iter().map(|message| message.message.id).collect();
        let always_allow = sender.filter(|_| is_same_sender).map(|sender| {
            let hint = SharedString::from(format!("Always load images from {sender}"));
            div()
                .id("always-allow-images-tip")
                .debug_selector(|| "always-allow-images".to_string())
                .tooltip(move |_, cx| noon::tooltip_view(hint.clone(), None, cx))
                .child(
                    Button::ghost("always-allow-images", "Always Load")
                        .size(ButtonSize::Xs)
                        .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                            this.set_sender_images_allowed(&sender, true, cx)
                        })),
                )
        });
        Some(
            div()
                .debug_selector(|| "remote-images-banner".to_string())
                .flex()
                .items_center()
                .gap(px(8.0))
                .pl(px(12.0))
                .pr(px(6.0))
                .py(px(6.0))
                .rounded(px(Radius::MD))
                .bg(colors.callout)
                .text_size(px(TypeScale::XS))
                .text_color(colors.text_2)
                .child(Icon::new(IconName::EyeOff).size(14.0).color(colors.text_3))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .child("Remote images blocked"),
                )
                .children(always_allow)
                .child(
                    div().debug_selector(|| "load-images".to_string()).child(
                        Button::outline("load-images", "Load Images")
                            .size(ButtonSize::Xs)
                            .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                                this.allow_images_once(&blocked, cx)
                            })),
                    ),
                )
                .into_any_element(),
        )
    }

    /// Opens this draft of the open conversation in a composer, or the one that is in view.
    pub(crate) fn resume_draft(&mut self, message_id: Option<MessageId>, cx: &mut Context<Self>) {
        let Some(detail) = self.mail.detail.as_ref() else {
            return;
        };
        let mut messages = detail.messages.iter();
        let chosen = messages.find(|message| Some(message.message.id) == message_id);
        let Some(saved) = chosen.or_else(|| self.draft_in_view(detail, cx)) else {
            return;
        };
        match draft_of_message(detail, saved, self.backend.as_ref()) {
            Ok(draft) => self.open_composer(ComposeRequest::Restore(Box::new(draft)), cx),
            Err(err) => {
                tracing::warn!(error = %err, "a draft was not opened");
                self.push_toast(
                    "Couldn't open the draft. Try again.",
                    ToastTone::Error,
                    false,
                    cx,
                );
            }
        }
    }

    /// Opens a message of the conversation in either view, and brings it into view.
    pub(crate) fn show_message(
        &mut self,
        message_id: MessageId,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        let Some(detail) = self.mail.detail.as_ref() else {
            return;
        };
        if !self.reader.html_view || !has_html_message(detail) {
            let newest = newest_message_id(detail);
            self.reader.expand(message_id, newest);
            self.reader.scroll_target.set(Some(message_id));
        } else if self.reader.expands_all {
            let messages = self.shown_messages(detail, cx);
            let index = messages.iter().position(|it| it.message.id == message_id);
            let page = WindowWebViewRegistry::slot_for_window(window.window_handle(), cx);
            if let (Some(index), Some(page)) = (index, page) {
                page.read(cx).scroll_to_message(index);
            }
        }
        self.put_on_page(message_id, cx);
    }

    fn toggle_message(&mut self, message_id: MessageId, cx: &mut Context<Self>) {
        let newest = self.mail.detail.as_ref().and_then(newest_message_id);
        let expanded = self.reader.is_expanded(message_id, newest);
        self.reader.message_overrides.insert(message_id, !expanded);
        self.reader.focused_message = (!expanded).then_some(message_id);
        self.reader.text.clear();
        cx.notify();
    }

    pub(crate) fn reader_thread_changed(&mut self, cx: &mut Context<Self>) {
        let detail = self.mail.detail.as_ref();
        self.reader.initially_expanded = detail
            .map(|detail| {
                detail
                    .messages
                    .iter()
                    .filter(|message| message.message.is_unread)
                    .map(|message| message.message.id)
                    .collect()
            })
            .unwrap_or_default();
        self.reader.message_overrides.clear();
        self.reader.open_envelopes.clear();
        self.reader.focused_message = None;
        self.reader.open_quotes.clear();
        self.reader.failed_reply = None;
        self.reader.summary = None;
        self.reader.extraction = None;
        self.reader.text.start_over();
        self.reader.images.clear(cx);
        self.reader.shows_light_page = false;
        self.reader.expands_all = false;
        self.reader.lists_all_messages = false;
        self.reader.original = OriginalView::default();
        self.reader.html_view = Preferences::global(cx).opens_original_html();
        cx.notify();
    }
}
