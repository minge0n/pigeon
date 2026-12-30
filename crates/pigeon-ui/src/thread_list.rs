use std::collections::HashMap;
use std::ops::Range;
use std::time::Duration;

use chrono::{DateTime, Datelike, Utc};
use gpui::{
    AnyElement, App, ClickEvent, Context, Entity, Focusable, Hsla, MouseButton, MouseDownEvent,
    ScrollStrategy, SharedString, Task, UniformListScrollHandle, Window, div, prelude::*, px,
    uniform_list,
};
use noon::{
    Badge, BadgeTone, Button, ButtonSize, EmptyBlock, Icon, IconButton, IconName, MotionDuration,
    MotionExt, NoonAppExt, SETTLE_RISE_PX, SearchField, Segment, SegmentedControl, SegmentedSize,
    TypeScale, tabular_nums,
};
use pigeon_ai::AiCapability;
use pigeon_core::ical::Tz;
use pigeon_core::model::{
    AccountId, CollectionId, InboxFilterMode, RsvpStatus, ThreadId, ThreadSummary,
};
use serde::{Deserialize, Serialize};

use crate::account_identity::person_label;
use crate::actions::{FocusSearch, ToggleThreadListDensity};
use crate::bridge::{MailboxScope, MessageSummary, ThreadDetail, ThreadListQuery};
use crate::chrome::{TOOLBAR_HEIGHT, toolbar, toolbar_button, toolbar_group};
use crate::folder_actions::drag_label;
use crate::folder_tree::folder_name;
use crate::local_time::local_time;
use crate::notifications::NotificationManager;
use crate::pane_divider::PaneResize;
use crate::preferences::{MarkAsRead, Preferences};
use crate::rsvp::answer_badge;
use crate::text_input::{TextInput, TextInputEvent};
use crate::thread_list_exit::{RowExits, RowOffsets};
use crate::thread_list_messages::{ListRow, ListRows};
use crate::thread_list_selection::MultiSelection;
use crate::thread_list_width::ListWidthChange;
use crate::thread_pages::{Listing, ThreadPages};
use crate::webview::WebViewClearElement;
use crate::windows::show_add_account;
use crate::workspace::{PigeonWorkspace, WorkspaceMode};
use crate::{ai, shortcuts};

pub const THREAD_ROW_HEIGHT_COMPACT_PX: f32 = 74.0;
pub const THREAD_ROW_HEIGHT_ULTRA_DENSE_PX: f32 = 34.0;
pub const THREAD_LIST_WIDTH_COMPACT_PX: f32 = 380.0;
pub const THREAD_LIST_WIDTH_ULTRA_DENSE_PX: f32 = 560.0;
pub(crate) const STATUS_SLOT_PX: f32 = 14.0;
/// How long a conversation has to stay open to count as read, when the user wants a moment.
const READING_TIME: Duration = Duration::from_secs(2);
/// A narrower list has no room for the word "Inbox" next to its filter.
const INBOX_TITLE_MIN_WIDTH_PX: f32 = 370.0;
/// A narrower list leaves the density to its shortcut, the View menu and Settings.
const DENSITY_BUTTON_MIN_WIDTH_PX: f32 = 420.0;
/// A narrower list leaves the number of active conversations to the sidebar.
const FILTER_COUNT_MIN_WIDTH_PX: f32 = 340.0;
/// The part of a one-line row that the names of the people get.
pub(crate) const SENDER_COLUMN_SHARE: f32 = 0.29;
/// A narrower list shortens the longest names of its filters.
const FULL_FILTER_LABELS_MIN_WIDTH_PX: f32 = 500.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ThreadListDensity {
    #[default]
    Compact,
    UltraDense,
}

impl ThreadListDensity {
    pub fn row_height(self) -> f32 {
        match self {
            Self::Compact => THREAD_ROW_HEIGHT_COMPACT_PX,
            Self::UltraDense => THREAD_ROW_HEIGHT_ULTRA_DENSE_PX,
        }
    }

    pub fn list_width(self) -> f32 {
        match self {
            Self::Compact => THREAD_LIST_WIDTH_COMPACT_PX,
            Self::UltraDense => THREAD_LIST_WIDTH_ULTRA_DENSE_PX,
        }
    }

    pub fn toggled(self) -> Self {
        match self {
            Self::Compact => Self::UltraDense,
            Self::UltraDense => Self::Compact,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum MailFolder {
    #[default]
    Inbox,
    Starred,
    Pinned,
    Snoozed,
    Sent,
    Drafts,
    Archive,
    Spam,
    Trash,
    Collection(AccountId, CollectionId),
}

impl MailFolder {
    pub const UNIFIED: [Self; 9] = [
        Self::Inbox,
        Self::Starred,
        Self::Pinned,
        Self::Snoozed,
        Self::Sent,
        Self::Drafts,
        Self::Archive,
        Self::Spam,
        Self::Trash,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::Inbox => "Inbox",
            Self::Starred => "Starred",
            Self::Pinned => "Pinned",
            Self::Snoozed => "Snoozed",
            Self::Sent => "Sent",
            Self::Drafts => "Drafts",
            Self::Archive => "Archive",
            Self::Spam => "Spam",
            Self::Trash => "Trash",
            Self::Collection(..) => "Folder",
        }
    }

    pub fn icon(self) -> IconName {
        match self {
            Self::Inbox => IconName::Inbox,
            Self::Starred => IconName::Star,
            Self::Pinned => IconName::Pin,
            Self::Snoozed => IconName::Clock,
            Self::Sent => IconName::ArrowUpRight,
            Self::Drafts => IconName::FileText,
            Self::Archive => IconName::Archive,
            Self::Spam => IconName::AlertCircle,
            Self::Trash => IconName::Trash,
            Self::Collection(..) => IconName::Folder,
        }
    }

    pub fn supports_inbox_filter(self) -> bool {
        matches!(self, Self::Inbox)
    }

    pub(crate) fn scope(self, account: Option<AccountId>) -> MailboxScope {
        match (self, account) {
            (Self::Inbox, Some(account)) => MailboxScope::AccountInbox(account),
            (Self::Inbox | Self::Starred | Self::Pinned, _) => MailboxScope::UnifiedInbox,
            (Self::Snoozed, _) => MailboxScope::UnifiedSnoozed,
            (Self::Sent, _) => MailboxScope::UnifiedSent,
            (Self::Drafts, _) => MailboxScope::UnifiedDrafts,
            (Self::Archive, _) => MailboxScope::UnifiedDone,
            (Self::Spam, _) => MailboxScope::UnifiedSpam,
            (Self::Trash, _) => MailboxScope::UnifiedTrash,
            (Self::Collection(account, collection), _) => {
                MailboxScope::AccountCollection(account, collection)
            }
        }
    }

    pub(crate) fn keeps(self, summary: &ThreadSummary) -> bool {
        match self {
            Self::Starred => summary.is_starred,
            Self::Pinned => summary.is_pinned,
            _ => true,
        }
    }
}

pub fn inbox_filter_label(filter: InboxFilterMode) -> &'static str {
    match filter {
        InboxFilterMode::ActiveOnly => "Active",
        InboxFilterMode::DoneOnly => "Done",
        InboxFilterMode::ActiveAndDoneInline => "Active & Done",
        InboxFilterMode::All => "All Mail",
    }
}

/// The names next to each other, where "Active" and "Done" explain the other two.
fn short_filter_label(filter: InboxFilterMode) -> &'static str {
    match filter {
        InboxFilterMode::ActiveAndDoneInline => "Both",
        InboxFilterMode::All => "All",
        InboxFilterMode::ActiveOnly | InboxFilterMode::DoneOnly => inbox_filter_label(filter),
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct ThreadRowVm {
    pub id: ThreadId,
    pub sender: SharedString,
    pub subject: SharedString,
    pub snippet: SharedString,
    pub timestamp: SharedString,
    pub message_count: u32,
    pub unread: bool,
    pub pinned: bool,
    pub starred: bool,
    pub muted: bool,
    pub snoozed: bool,
    pub archived: bool,
    pub has_attachments: bool,
    pub invite: Option<RsvpStatus>,
    pub has_invite: bool,
}

impl ThreadRowVm {
    pub fn from_summary(summary: &ThreadSummary, now: DateTime<Utc>, tz: Tz) -> Self {
        let sender = summary
            .participants_preview
            .iter()
            .map(person_label)
            .collect::<Vec<_>>()
            .join(", ");
        let subject = if summary.subject.trim().is_empty() {
            "(no subject)".to_string()
        } else {
            summary.subject.clone()
        };
        Self {
            id: summary.id,
            sender: if sender.is_empty() {
                "Unknown sender".into()
            } else {
                sender.into()
            },
            subject: subject.into(),
            snippet: summary
                .snippet
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ")
                .into(),
            timestamp: format_thread_timestamp(summary.last_message_at, now, tz).into(),
            message_count: summary.message_count,
            unread: summary.unread_count > 0,
            pinned: summary.is_pinned,
            starred: summary.is_starred,
            muted: summary.is_muted,
            snoozed: summary.snoozed_until.is_some(),
            archived: summary.is_done_archived,
            has_attachments: summary.has_attachments,
            invite: summary.invite_rsvp_status,
            has_invite: summary.has_calendar_invite,
        }
    }
}

pub fn format_thread_timestamp(at: DateTime<Utc>, now: DateTime<Utc>, tz: Tz) -> String {
    let local = local_time(at, tz);
    let local_now = now.with_timezone(&tz);
    if local.date_naive() == local_now.date_naive() {
        local.format("%H:%M").to_string()
    } else if local.year() == local_now.year() {
        local.format("%b %-d").to_string()
    } else {
        local.format("%Y-%m-%d").to_string()
    }
}

pub struct MailState {
    pub folder: MailFolder,
    pub account_filter: Option<AccountId>,
    pub inbox_filter: InboxFilterMode,
    pub filter_generation: u64,
    pub(crate) width_change: ListWidthChange,
    pub(crate) resize: Option<PaneResize>,
    pub threads: Vec<ThreadSummary>,
    /// The messages of the conversation that is open in the list.
    pub(crate) expanded: HashMap<ThreadId, Vec<MessageSummary>>,
    pub selected: Option<ThreadId>,
    /// The row of the click that may turn out to be the first of a double click.
    pub(crate) clicked_row: Option<ThreadId>,
    pub selection: MultiSelection,
    pub detail: Option<ThreadDetail>,
    pub search_open: bool,
    pub search_input: Entity<TextInput>,
    pub search_query: String,
    pub scroll: UniformListScrollHandle,
    pub(crate) exits: RowExits,
    pub(crate) pages: ThreadPages,
    /// The open conversation, while the list would no longer have it.
    pub(crate) kept_row: Option<ThreadId>,
    /// Where the list goes on when no conversation is open, after the open one was filed or closed.
    pub(crate) resting_at: Option<usize>,
    /// Marks the open conversation read once the user has looked at it for a while.
    pub(crate) reading: Option<Task<()>>,
    /// Turns the typed phrase into a filter. Dropping it stops the request.
    pub(crate) ai_search: Option<Task<()>>,
}

impl MailState {
    pub fn new(
        inbox_filter: InboxFilterMode,
        window: &mut Window,
        cx: &mut Context<PigeonWorkspace>,
    ) -> Self {
        let search_input =
            cx.new(|cx| TextInput::new("Search mail", window, cx).with_borderless(true));
        Self {
            folder: MailFolder::Inbox,
            account_filter: None,
            inbox_filter,
            filter_generation: 0,
            width_change: ListWidthChange::default(),
            resize: None,
            threads: Vec::new(),
            expanded: HashMap::new(),
            selected: None,
            clicked_row: None,
            selection: MultiSelection::default(),
            detail: None,
            search_open: false,
            search_input,
            search_query: String::new(),
            scroll: UniformListScrollHandle::new(),
            exits: RowExits::default(),
            pages: ThreadPages::default(),
            kept_row: None,
            resting_at: None,
            reading: None,
            ai_search: None,
        }
    }

    /// The only account whose mail is listed. `None` when the list holds all of them.
    pub(crate) fn listed_account(&self) -> Option<AccountId> {
        match self.folder {
            MailFolder::Collection(account_id, _) => Some(account_id),
            _ => self.account_filter,
        }
    }

    pub(crate) fn listing(&self) -> Listing {
        let text = self.search_query.trim();
        let (free_text, initials) = if is_initials_only(text) {
            (String::new(), text.to_string())
        } else {
            (text.to_string(), String::new())
        };
        Listing {
            query: ThreadListQuery {
                scope: self.folder.scope(self.account_filter),
                inbox_filter: if self.folder.supports_inbox_filter() {
                    self.inbox_filter
                } else {
                    InboxFilterMode::ActiveAndDoneInline
                },
                search_chips: Vec::new(),
                free_text,
            },
            folder: self.folder,
            initials,
        }
    }

    pub fn selected_index(&self) -> Option<usize> {
        let selected = self.selected?;
        self.threads.iter().position(|thread| thread.id == selected)
    }

    pub fn selected_summary(&self) -> Option<&ThreadSummary> {
        let selected = self.selected?;
        self.threads.iter().find(|thread| thread.id == selected)
    }
}

/// Whether a search is made of initial consonants, such as `ㄱㅁ` for `김민`.
fn is_initials_only(text: &str) -> bool {
    !text.is_empty()
        && text
            .chars()
            .all(|letter| matches!(letter, 'ㄱ'..='ㅎ') || letter.is_whitespace())
}

impl PigeonWorkspace {
    pub fn threads(&self) -> &[ThreadSummary] {
        &self.mail.threads
    }

    pub fn selected_thread_id(&self) -> Option<ThreadId> {
        self.mail.selected
    }

    pub fn selected_detail(&self) -> Option<&ThreadDetail> {
        self.mail.detail.as_ref()
    }

    pub fn inbox_filter(&self) -> InboxFilterMode {
        self.mail.inbox_filter
    }

    pub fn mail_folder(&self) -> MailFolder {
        self.mail.folder
    }

    pub fn is_search_open(&self) -> bool {
        self.mail.search_open
    }

    pub fn search_input(&self) -> &Entity<TextInput> {
        &self.mail.search_input
    }

    /// Reads the open conversation again after something of it arrived.
    pub(crate) fn refresh_detail(&mut self, cx: &mut Context<Self>) {
        self.reload_detail(cx);
        cx.notify();
    }

    pub(crate) fn reload_detail(&mut self, cx: &mut Context<Self>) {
        let previous = self.mail.detail.as_ref().map(|detail| detail.summary.id);
        self.mail.detail = self
            .mail
            .selected
            .and_then(|id| self.backend.load_thread_detail(id));
        if previous != self.mail.selected {
            self.reader_thread_changed(cx);
            self.close_left_thread(cx);
        }
        self.drop_stale_attachment_panel(previous != self.mail.selected, cx);
        self.load_reader_images(cx);
    }

    pub(crate) fn folder_title(&self) -> SharedString {
        match self.mail.folder {
            MailFolder::Collection(_, collection_id) => self
                .collections
                .iter()
                .find(|collection| collection.id == collection_id)
                .map(|collection| folder_name(collection).to_string())
                .unwrap_or_else(|| "Folder".to_string())
                .into(),
            folder => folder.label().into(),
        }
    }

    pub(crate) fn select_thread(
        &mut self,
        thread_id: ThreadId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.mail.selected == Some(thread_id) {
            return;
        }
        self.mail.selected = Some(thread_id);
        self.drop_kept_row();
        self.reload_detail(cx);
        self.note_reading(cx);
        self.scroll_to_selected(cx);
        self.ensure_valid_focus(window, cx);
        cx.notify();
    }

    /// Empties the reader. The list stays where it is, and the keyboard goes on from there.
    pub(crate) fn close_conversation(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.viewed_thread.is_some() {
            return;
        }
        let Some(index) = self.mail.selected_index() else {
            return;
        };
        self.clear_multi_selection(cx);
        self.mail.selected = None;
        self.mail.reading = None;
        self.mail.resting_at = Some(index + 1);
        self.drop_kept_row();
        self.reload_detail(cx);
        self.focus_primary(window, cx);
        cx.notify();
    }

    /// Marks the open conversation read, now or in a moment, unless the user does that by hand.
    pub(crate) fn note_reading(&mut self, cx: &mut Context<Self>) {
        self.mail.reading = None;
        let Some(thread_id) = self.mail.selected else {
            return;
        };
        NotificationManager::conversation_opened(thread_id, cx);
        match Preferences::global(cx).mark_as_read {
            MarkAsRead::Manually => {}
            MarkAsRead::WhenOpened => self.mark_open_thread_read(cx),
            MarkAsRead::AfterTwoSeconds => {
                self.mail.reading = Some(cx.spawn(async move |this, cx| {
                    cx.background_executor().timer(READING_TIME).await;
                    this.update(cx, |this, cx| {
                        if this.mail.selected == Some(thread_id) {
                            this.mark_open_thread_read(cx);
                            cx.notify();
                        }
                    })
                    .ok();
                }));
            }
        }
    }

    fn mark_open_thread_read(&mut self, cx: &mut Context<Self>) {
        let unread = self
            .mail
            .detail
            .as_ref()
            .filter(|detail| detail.summary.unread_count > 0);
        if let Some(detail) = unread
            && self
                .backend
                .set_thread_unread(detail.summary.id, false)
                .is_ok()
        {
            self.reload_threads(cx);
        }
    }

    pub(crate) fn scroll_to_selected(&self, cx: &App) {
        if let Some(row) = self.current_row(&self.list_rows(cx)) {
            self.mail.scroll.scroll_to_item(row, ScrollStrategy::Center);
        }
    }

    pub(crate) fn select_next(
        &mut self,
        delta: isize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.mode != WorkspaceMode::Mail || self.mail.threads.is_empty() {
            return;
        }
        let rows = self.list_rows(cx);
        let resting_row = self
            .mail
            .resting_at
            .map(|index| rows.row_of_thread(index.min(self.mail.threads.len())));
        let next = match (self.current_row(&rows), resting_row) {
            (Some(row), _) => row.saturating_add_signed(delta),
            (None, Some(row)) if delta < 0 => row.saturating_sub(1),
            (None, Some(row)) => row,
            (None, None) => 0,
        };
        if let Some(row) = rows.at(next.min(rows.len() - 1)) {
            self.select_row(row, window, cx);
        }
    }

    pub(crate) fn open_selected(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.mode == WorkspaceMode::Calendar {
            self.open_selected_event(window, cx);
            return;
        }
        if self.mail.selected.is_none() {
            self.select_next(0, window, cx);
        }
        if self.mail.folder == MailFolder::Drafts {
            self.resume_draft(cx);
            return;
        }
        self.focus_primary(window, cx);
    }

    pub(crate) fn select_first_invite(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let invite = self
            .mail
            .threads
            .iter()
            .find(|thread| thread.has_calendar_invite)
            .map(|thread| thread.id);
        if let Some(thread_id) = invite {
            self.select_thread(thread_id, window, cx);
        }
    }

    pub(crate) fn set_folder(
        &mut self,
        folder: MailFolder,
        account: Option<AccountId>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.mail.folder = folder;
        self.mail.account_filter = account;
        self.mail.filter_generation += 1;
        self.mail.selected = None;
        self.mail.expanded.clear();
        self.mail.selection.clear();
        self.reload_threads(cx);
        self.mail.scroll.scroll_to_item(0, ScrollStrategy::Top);
        if self.mode != WorkspaceMode::Mail {
            self.set_mode(WorkspaceMode::Mail, window, cx);
        } else {
            self.focus_primary(window, cx);
        }
        cx.notify();
    }

    pub(crate) fn set_inbox_filter(
        &mut self,
        filter: InboxFilterMode,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.mail.inbox_filter == filter {
            return;
        }
        self.mail.inbox_filter = filter;
        self.mail.filter_generation += 1;
        self.reload_threads(cx);
        self.focus_primary(window, cx);
        cx.notify();
    }

    pub(crate) fn cycle_inbox_filter(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.mode != WorkspaceMode::Mail || !self.mail.folder.supports_inbox_filter() {
            return;
        }
        self.set_inbox_filter(self.mail.inbox_filter.cycle(), window, cx);
    }

    pub(crate) fn toggle_density(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let density = self.density.toggled();
        self.set_density(density, window, cx);
        Preferences::update(cx, |preferences| preferences.density = density);
    }

    pub(crate) fn set_density(
        &mut self,
        density: ThreadListDensity,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.mail.width_change.start(self.list_width(window, cx));
        self.density = density;
        self.scroll_to_selected(cx);
        self.ensure_valid_focus(window, cx);
        cx.notify();
    }

    pub(crate) fn open_search(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.has_accounts() {
            return;
        }
        if self.mode != WorkspaceMode::Mail {
            self.set_mode(WorkspaceMode::Mail, window, cx);
        }
        if self.mail_accounts.is_empty() {
            return;
        }
        self.mail.search_open = true;
        self.mail.search_input.focus_handle(cx).focus(window, cx);
        cx.notify();
    }

    pub(crate) fn close_search(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.mail.search_open = false;
        self.mail.ai_search = None;
        if !self.mail.search_query.is_empty() {
            self.mail.search_query.clear();
            self.mail
                .search_input
                .update(cx, |input, cx| input.clear(window, cx));
            self.reload_threads(cx);
        }
        self.focus_primary(window, cx);
        cx.notify();
    }

    pub(crate) fn on_search_input_event(
        &mut self,
        _input: &Entity<TextInput>,
        event: &TextInputEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            TextInputEvent::Changed(text) => {
                if *text != self.mail.search_query {
                    self.mail.ai_search = None;
                    self.mail.search_query = text.clone();
                    self.reload_threads(cx);
                    cx.notify();
                }
            }
            TextInputEvent::Submitted(_) => {
                self.focus_primary(window, cx);
                cx.notify();
            }
            TextInputEvent::Cancelled => self.close_search(window, cx),
            TextInputEvent::TabPressed if ai::offers(AiCapability::NaturalLanguageSearch, cx) => {
                window.focus_next(cx)
            }
            TextInputEvent::TabPressed
            | TextInputEvent::BackTabPressed
            | TextInputEvent::BackspaceOnEmpty => {}
        }
    }

    pub(crate) fn render_mail(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        if self.mail_accounts.is_empty() {
            return self.render_no_mail_account(window, cx);
        }
        let colors = cx.noon().colors;
        let content_width = self.content_width(window, cx);
        let list_width = self.list_width(window, cx);
        let list_pane = div()
            .debug_selector(|| "thread-list-pane".to_string())
            .h_full()
            .flex()
            .flex_col()
            .border_r_1()
            .border_color(colors.border)
            .children(self.render_list_toolbars(window, cx))
            .children(self.render_search_row(window, cx))
            .child(self.render_thread_list(cx))
            .width_transition(
                SharedString::from(format!(
                    "thread-list-width-{}",
                    self.mail.width_change.generation
                )),
                self.mail.width_change.starting_width(list_width),
                list_width,
                MotionDuration::PANEL,
            );
        let reader = self.render_reader(content_width - list_width, cx);
        let selection_bar = self.render_selection_bar(content_width, cx);

        div()
            .id("mail-view")
            .key_context("MailView")
            .track_focus(&self.mail_focus)
            .relative()
            .size_full()
            .flex()
            .capture_any_mouse_down(cx.listener(|this, event: &MouseDownEvent, window, cx| {
                if event.click_count == 1 {
                    this.mail.clicked_row = None;
                }
                this.mail_focus.focus(window, cx);
                cx.notify();
            }))
            .child(list_pane)
            .child(div().flex_1().min_w_0().h_full().child(reader))
            .child(self.render_list_divider(list_width, cx))
            .children(selection_bar)
            .into_any_element()
    }

    fn render_no_mail_account(&self, window: &Window, cx: &mut Context<Self>) -> AnyElement {
        let colors = cx.noon().colors;
        let add_account = Button::primary("add-mail-account", "Add Account…")
            .size(ButtonSize::Sm)
            .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                show_add_account(this.backend.clone(), cx)
            }));
        div()
            .id("mail-view")
            .debug_selector(|| "no-mail-account".to_string())
            .key_context("MailView")
            .track_focus(&self.mail_focus)
            .size_full()
            .flex()
            .flex_col()
            .child(
                toolbar("mail-toolbar", colors)
                    .gap(px(0.0))
                    .pr(px(8.0))
                    .children(self.render_leading_toolbar(window, cx))
                    .child(div().flex_1())
                    .child(self.render_trailing_toolbar(self.content_width(window, cx), cx)),
            )
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(
                        EmptyBlock::new("No mail account")
                            .icon(IconName::Mail)
                            .action(
                                div()
                                    .debug_selector(|| "add-mail-account".to_string())
                                    .child(add_account),
                            ),
                    ),
            )
            .child(WebViewClearElement)
            .into_any_element()
    }

    /// With the sidebar open the list needs one toolbar. Collapsed, the sidebar's controls take
    /// that toolbar and the list's own controls move to a second row.
    fn render_list_toolbars(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        let colors = cx.noon().colors;
        let leading = self.render_leading_toolbar(window, cx);
        let generation = self.sidebar.generation;
        let controls = self.render_list_controls(window, cx);
        let primary = toolbar("list-toolbar", colors)
            .gap(px(0.0))
            .children(leading);

        if self.sidebar.open {
            return vec![primary.child(controls).into_any_element()];
        }
        vec![
            primary.into_any_element(),
            div()
                .debug_selector(|| "list-controls-row".to_string())
                .border_b_1()
                .border_color(colors.border)
                .flex()
                .items_center()
                .child(controls)
                .height_transition(
                    SharedString::from(format!("list-controls-{generation}")),
                    0.0,
                    TOOLBAR_HEIGHT,
                    MotionDuration::PANEL,
                )
                .into_any_element(),
        ]
    }

    fn render_list_controls(
        &self,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let list_width = self.list_width(window, cx);
        let filter = self.mail.inbox_filter;
        let active_count = self.folder_counts.active_inbox;
        let label = if list_width >= FULL_FILTER_LABELS_MIN_WIDTH_PX {
            inbox_filter_label
        } else {
            short_filter_label
        };
        let segment = |id: &'static str, mode: InboxFilterMode| {
            Segment::new(id, label(mode))
                .active(filter == mode)
                .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
                    this.set_inbox_filter(mode, window, cx)
                }))
        };
        let mut active = segment("filter-active", InboxFilterMode::ActiveOnly);
        if list_width >= FILTER_COUNT_MIN_WIDTH_PX {
            active = active.count(active_count);
        }
        let filter_control = self.mail.folder.supports_inbox_filter().then(|| {
            SegmentedControl::new("inbox-filter")
                .size(SegmentedSize::Sm)
                .dense(true)
                .segment(active)
                .segment(segment("filter-done", InboxFilterMode::DoneOnly))
                .segment(segment(
                    "filter-inline",
                    InboxFilterMode::ActiveAndDoneInline,
                ))
                .segment(segment("filter-all", InboxFilterMode::All))
        });
        let shows_title = filter_control.is_none() || list_width >= INBOX_TITLE_MIN_WIDTH_PX;

        div()
            .flex_1()
            .min_w_0()
            .flex()
            .items_center()
            .gap(px(10.0))
            .pl(px(14.0))
            .pr(px(8.0))
            .when(shows_title, |el| {
                el.child(
                    div()
                        .debug_selector(|| "list-title".to_string())
                        .min_w_0()
                        .truncate()
                        .text_size(px(TypeScale::MD))
                        .font_weight(noon::FontWeight::SEMIBOLD)
                        .child(self.folder_title()),
                )
            })
            .children(filter_control.map(|control| toolbar_group().child(control)))
            .child(
                toolbar_group()
                    .ml_auto()
                    .child(
                        div().debug_selector(|| "list-search".to_string()).child(
                            toolbar_button("list-search", IconName::Search)
                                .active(self.mail.search_open)
                                .tooltip("Search")
                                .when_some(shortcuts::hint(&FocusSearch, cx), IconButton::shortcut)
                                .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                                    if this.mail.search_open {
                                        this.close_search(window, cx);
                                    } else {
                                        this.open_search(window, cx);
                                    }
                                })),
                        ),
                    )
                    .when(list_width >= DENSITY_BUTTON_MIN_WIDTH_PX, |el| {
                        el.child(
                            div().debug_selector(|| "list-density".to_string()).child(
                                toolbar_button("list-density", IconName::List)
                                    .active(self.density == ThreadListDensity::UltraDense)
                                    .tooltip("Compact list")
                                    .when_some(
                                        shortcuts::hint(&ToggleThreadListDensity, cx),
                                        IconButton::shortcut,
                                    )
                                    .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                                        this.toggle_density(window, cx)
                                    })),
                            ),
                        )
                    }),
            )
    }

    fn render_search_row(
        &self,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Option<impl IntoElement + use<>> {
        if !self.mail.search_open {
            return None;
        }
        let colors = cx.noon().colors;
        let is_focused = self.mail.search_input.focus_handle(cx).is_focused(window);
        Some(
            div()
                .flex_shrink_0()
                .px(px(10.0))
                .py(px(8.0))
                .border_b_1()
                .border_color(colors.border)
                .child(
                    div()
                        .debug_selector(|| "search-field".to_string())
                        .flex()
                        .items_center()
                        .gap(px(8.0))
                        .child(
                            div().flex_1().min_w_0().child(
                                SearchField::new()
                                    .sm()
                                    .focused(is_focused)
                                    .child(self.mail.search_input.clone()),
                            ),
                        )
                        .children(self.render_ai_search_button(cx))
                        .rise_in("search-field", SETTLE_RISE_PX, MotionDuration::SETTLE),
                ),
        )
    }

    fn render_thread_list(&mut self, cx: &mut Context<Self>) -> AnyElement {
        if self.mail.threads.is_empty() {
            return self.render_empty_list(cx);
        }
        let row_count = self.list_rows(cx).len();

        div()
            .id("thread-list-rows")
            .flex_1()
            .min_h_0()
            .on_click(cx.listener(|this, event: &ClickEvent, window, cx| {
                this.double_click_row(event, window, cx)
            }))
            .child(
                uniform_list(
                    "thread-list",
                    row_count,
                    cx.processor(|this, range: Range<usize>, window, cx| {
                        let rows = this.list_rows(cx);
                        this.load_more_near(rows.threads_above(range.end), cx);
                        let offsets = this.advance_row_exits(&rows, &range, cx);
                        if offsets.is_some() {
                            window.request_animation_frame();
                        }
                        range
                            .map(|row| this.render_list_row(row, &rows, offsets.as_ref(), cx))
                            .collect::<Vec<_>>()
                    }),
                )
                .track_scroll(&self.mail.scroll)
                .size_full(),
            )
            .fade_in(
                SharedString::from(format!(
                    "list-{}-{}",
                    self.mode_generation, self.mail.filter_generation
                )),
                MotionDuration::SETTLE,
            )
            .into_any_element()
    }

    fn render_empty_list(&self, cx: &mut Context<Self>) -> AnyElement {
        let query = self.mail.search_query.trim();
        let is_active_inbox = self.mail.folder == MailFolder::Inbox
            && self.mail.inbox_filter == InboxFilterMode::ActiveOnly;
        let block = if !query.is_empty() {
            let clear = Button::outline("clear-search", "Clear Search")
                .size(ButtonSize::Sm)
                .on_click(
                    cx.listener(|this, _: &ClickEvent, window, cx| this.close_search(window, cx)),
                );
            EmptyBlock::new(format!("No results for “{query}”"))
                .icon(IconName::Search)
                .action(
                    div()
                        .debug_selector(|| "clear-search".to_string())
                        .child(clear),
                )
        } else if is_active_inbox {
            EmptyBlock::new("Inbox zero").icon(IconName::Inbox)
        } else {
            EmptyBlock::new("No conversations").icon(self.mail.folder.icon())
        };
        div()
            .flex_1()
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .child(block)
            .fade_in(
                SharedString::from(format!("list-empty-{}", self.mail.filter_generation)),
                MotionDuration::SETTLE,
            )
            .into_any_element()
    }

    /// What a row says. On the row that is `is_open` even the faint text stays readable.
    pub(crate) fn render_row_content(
        &self,
        summary: &ThreadSummary,
        is_marked: bool,
        is_open: bool,
        cx: &Context<Self>,
    ) -> gpui::Div {
        let colors = cx.noon().colors;
        let tz = self.backend.display_timezone();
        let row = ThreadRowVm::from_summary(summary, Utc::now(), tz);
        let thread_id = row.id;
        let note = if is_open {
            colors.text_2
        } else {
            colors.text_3
        };
        let show_done_badge = row.archived
            && self.mail.folder == MailFolder::Inbox
            && matches!(
                self.mail.inbox_filter,
                InboxFilterMode::ActiveAndDoneInline | InboxFilterMode::All
            );
        let done_badge = SharedString::from(format!("done-badge-{thread_id}"));

        let badges = div()
            .flex()
            .flex_shrink_0()
            .items_center()
            .gap(px(6.0))
            .when(row.pinned, |el| {
                el.child(Icon::new(IconName::Pin).size(12.0).color(colors.text_2))
            })
            .when(row.starred, |el| {
                el.child(Icon::new(IconName::Star).size(12.0).color(colors.warn.base))
            })
            .when(row.muted, |el| {
                el.child(
                    Icon::new(IconName::VolumeOff)
                        .size(12.0)
                        .color(colors.text_3),
                )
            })
            .when(row.snoozed, |el| {
                el.child(Icon::new(IconName::Clock).size(12.0).color(colors.text_3))
            })
            .when(row.has_attachments, |el| {
                el.child(
                    Icon::new(IconName::Paperclip)
                        .size(12.0)
                        .color(colors.text_3),
                )
            })
            .when(row.has_invite, |el| el.child(invite_badge(row.invite)))
            .when(show_done_badge, |el| {
                el.child(
                    div()
                        .debug_selector(move || done_badge.to_string())
                        .child(Badge::new("Done").tone(BadgeTone::Secondary)),
                )
            });
        let status = div()
            .size(px(STATUS_SLOT_PX))
            .flex_shrink_0()
            .flex()
            .items_center()
            .justify_center()
            .when(row.unread && !is_marked, |el| {
                el.child(div().size(px(6.0)).rounded_full().bg(colors.accent))
            })
            .when(is_marked, |el| {
                el.child(
                    Icon::new(IconName::Check)
                        .size(STATUS_SLOT_PX)
                        .color(colors.info.base),
                )
            });
        let sender = |weight| {
            div()
                .flex()
                .items_center()
                .gap(px(6.0))
                .min_w_0()
                .child(
                    div()
                        .min_w_0()
                        .truncate()
                        .font_weight(weight)
                        .child(row.sender.clone()),
                )
                .when(row.message_count > 1, |el| {
                    el.child(self.render_message_count(thread_id, row.message_count, cx))
                })
        };
        let timestamp = self.render_row_time(row.timestamp.clone(), row.unread, note, cx);
        let sender_weight = if row.unread {
            noon::FontWeight::SEMIBOLD
        } else {
            noon::FontWeight::MEDIUM
        };
        let subject_color = if row.unread {
            colors.text_1
        } else {
            colors.text_2
        };

        let subject = div()
            .debug_selector(move || format!("thread-subject-{thread_id}"))
            .flex_shrink(1.0)
            .min_w_0()
            .truncate()
            .font_weight(noon::FontWeight::MEDIUM)
            .text_color(subject_color)
            .child(row.subject.clone());

        match self.density {
            ThreadListDensity::Compact => div()
                .size_full()
                .flex()
                .items_start()
                .gap(px(6.0))
                .pl(px(10.0))
                .pr(px(14.0))
                .py(px(14.0))
                .child(div().pt(px(3.0)).child(status))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .gap(px(4.0))
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(8.0))
                                .child(sender(sender_weight).flex_1().text_size(px(TypeScale::SM)))
                                .child(badges)
                                .child(timestamp),
                        )
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(6.0))
                                .min_w_0()
                                .text_size(px(TypeScale::SM))
                                .child(subject)
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .truncate()
                                        .text_color(note)
                                        .child(row.snippet.clone()),
                                ),
                        ),
                ),
            ThreadListDensity::UltraDense => div()
                .size_full()
                .flex()
                .items_center()
                .gap(px(6.0))
                .pl(px(8.0))
                .pr(px(12.0))
                .text_size(px(TypeScale::SM))
                .child(status)
                .child(
                    sender(sender_weight)
                        .w(gpui::relative(SENDER_COLUMN_SHARE))
                        .flex_shrink_0()
                        .pr(px(6.0)),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .items_center()
                        .gap(px(8.0))
                        .child(subject)
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .truncate()
                                .text_color(note)
                                .child(row.snippet.clone()),
                        ),
                )
                .child(badges)
                .child(timestamp),
        }
    }

    /// When something was sent. The one-line rows keep their times in a column.
    pub(crate) fn render_row_time(
        &self,
        time: impl Into<SharedString>,
        is_unread: bool,
        note: Hsla,
        cx: &Context<Self>,
    ) -> gpui::Div {
        div()
            .flex_shrink_0()
            .when(self.density == ThreadListDensity::UltraDense, |el| {
                el.w(px(52.0)).flex().justify_end()
            })
            .text_size(px(TypeScale::XS))
            .text_color(if is_unread {
                cx.noon().colors.text_2
            } else {
                note
            })
            .font_features(tabular_nums())
            .child(time.into())
    }

    fn render_list_row(
        &self,
        row: usize,
        rows: &ListRows,
        offsets: Option<&RowOffsets>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let place = rows.at(row);
        let element = match place {
            Some(ListRow::Thread(index)) => self.render_thread_row(index, rows, cx),
            Some(ListRow::Message {
                thread,
                message_id,
                is_last,
            }) => self.render_message_row(thread, message_id, is_last, cx),
            None => return div().into_any_element(),
        };
        match offsets {
            Some(offsets) => self.place_moving_row(row, rows, element, offsets, cx),
            None => element,
        }
    }

    fn render_thread_row(
        &self,
        index: usize,
        rows: &ListRows,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let colors = cx.noon().colors;
        let summary = &self.mail.threads[index];
        let thread_id = summary.id;
        let dragged = self.dragged_threads(summary);
        let is_marked = self.mail.selection.contains(thread_id);
        let is_selected = !is_marked && self.mail.selected == Some(thread_id);
        // On one of its messages, that row is the open one.
        let is_open = is_selected && self.current_row(rows) == Some(rows.row_of_thread(index));
        let is_menu_target = self.menu_thread() == Some(thread_id);
        let content = self.render_row_content(summary, is_marked, is_open, cx);
        let fill = if is_marked {
            Some(colors.info.soft)
        } else if is_open {
            Some(colors.row_open)
        } else {
            is_menu_target.then_some(colors.surface_2)
        };

        div()
            .id(SharedString::from(format!("thread-row-{thread_id}")))
            .debug_selector(move || format!("thread-row-{thread_id}"))
            .relative()
            .h(px(self.density.row_height()))
            .w_full()
            .overflow_hidden()
            .border_b_1()
            .border_color(colors.border)
            .aria_selected(is_marked || is_open)
            .map(|el| match fill {
                Some(fill) => el.bg(fill),
                None => el.hover(|style| style.bg(colors.tint)),
            })
            .cursor_pointer()
            .on_drag(dragged, |dragged, _, _, cx| drag_label(dragged, cx))
            .on_click(cx.listener(move |this, event: &ClickEvent, window, cx| {
                this.click_thread(thread_id, event, window, cx)
            }))
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(move |this, event: &MouseDownEvent, window, cx| {
                    this.open_thread_menu(thread_id, event, window, cx)
                }),
            )
            .child(content)
            .when(is_open, |el| {
                el.child(
                    div()
                        .debug_selector(move || format!("open-thread-row-{thread_id}"))
                        .size_0(),
                )
            })
            .into_any_element()
    }
}

fn invite_badge(status: Option<RsvpStatus>) -> Badge {
    match status {
        Some(RsvpStatus::NeedsAction) | None => Badge::new("RSVP")
            .tone(BadgeTone::Info)
            .icon(IconName::Calendar),
        Some(answer) => answer_badge(answer),
    }
}
