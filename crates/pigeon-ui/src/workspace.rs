use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use gpui::{
    AnyElement, App, ClickEvent, Context, Entity, FocusHandle, Focusable, IntoElement, Render,
    SharedString, Subscription, Task, Window, div, prelude::*, px,
};
use noon::{
    Alert, AlertTone, Button, ButtonSize, MotionDuration, MotionExt, NoonAppExt, SETTLE_RISE_PX,
    Toast, ToastAction, ToastStack, ToastTone, TypeScale,
};
use pigeon_ai::AiCapability;
use pigeon_core::markdown_mime::ComposeMode;
use pigeon_core::model::{
    Account, AccountId, Collection, DirtyEvent, InboxFilterMode, MessageId, ProviderKind,
    SyncProgress, SyncState, SystemRole, ThreadId, ThreadSummary,
};
use pigeon_store::MailboxFolderCounts;

use crate::LaunchOptions;
use crate::account_card::needs_google;
use crate::actions::*;
use crate::ai::{self, AiFeatures};
use crate::ai_chat::AiChat;
use crate::bridge::{
    ComposerDraftPayload, MailUiBackend, OAuthProviderKind, SendQueuedReceipt, UndoReceipt,
};
use crate::calendar::CalendarState;
use crate::calendar_change::ScopeQuestion;
use crate::calendar_day_list::DayEvents;
use crate::calendar_drag::PressSeries;
use crate::calendar_menu::EventMenu;
use crate::calendar_series::{CalendarUndoReceipt, calendar_error_message};
use crate::composer::{ComposeRequest, ComposerEvent};
use crate::composer_window::open_composer_window;
use crate::conversation_attachments::AttachmentPanel;
use crate::event_popover::EventPopover;
use crate::folder_actions::ConfirmPrompt;
use crate::folder_picker::FolderPicker;
use crate::lifecycle::{close_main_window, follow_activation, hide_instead_of_closing};
use crate::mail_settings::apply_recent_body_count;
use crate::notifications::NotificationTarget;
use crate::outbox_status::{OUTBOX_STRIP_HEIGHT, OutboxWatch};
use crate::palette::{CommandPalette, PaletteEvent};
use crate::preferences::{PreferenceStore, Preferences};
use crate::reader::ReaderState;
use crate::right_rail::{RailContent, RightRail};
use crate::secondary_windows::follow_mailbox;
use crate::settings::SettingsTab;
use crate::signatures;
use crate::snooze_schedule::SnoozeSchedule;
use crate::sync_problem::known_problem;
use crate::theme::{ThemeMode, toggle_appearance};
use crate::thread_list::{MailFolder, MailState, ThreadListDensity};
use crate::updater_ui::UpdaterController;
use crate::webview::{WebViewBridgeEvent, WindowWebViewRegistry, supports_embedded_webview};
use crate::window_frame::window_frame;
use crate::windows::{
    AccountChange, SavedWindowBounds, is_background_qa, open_onboarding_replacing,
    show_account_editor, show_add_account, show_google_reconnect, show_microsoft_reconnect,
    show_settings, take_waiting_commands,
};
use crate::workspace_menu::WorkspaceMenu;

pub const SIDEBAR_WIDTH: f32 = 240.0;
pub const MY_DAY_WIDTH: f32 = 300.0;
pub const TOAST_BOTTOM_OFFSET: f32 = 16.0;
/// Lifts the toasts above the bulk action bar, which docks at the same edge.
const SELECTION_BAR_CLEARANCE: f32 = 52.0;
const TOAST_TTL: Duration = Duration::from_secs(6);
const CLOCK_REFRESH_INTERVAL: Duration = Duration::from_secs(30);
const SEND_FLUSH_INTERVAL: Duration = Duration::from_secs(1);
const BOUNDS_SETTLE_TIME: Duration = Duration::from_millis(400);
const SIGN_IN_ALERT_HEIGHT: f32 = 84.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum WorkspaceMode {
    #[default]
    Mail,
    Calendar,
}

/// A collapsible side panel. `generation` counts user toggles so the width transition replays
/// on each toggle but never on first mount.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PanelState {
    pub open: bool,
    pub generation: u64,
}

impl PanelState {
    pub fn new(open: bool) -> Self {
        Self {
            open,
            generation: 0,
        }
    }

    pub fn toggle(&mut self) {
        self.open = !self.open;
        self.generation += 1;
    }

    pub fn set_open(&mut self, open: bool) {
        if self.open != open {
            self.toggle();
        }
    }

    /// Width transition endpoints for a panel whose open width is `width`.
    pub fn width_span(&self, width: f32) -> (f32, f32) {
        let target = if self.open { width } else { 0.0 };
        if self.generation == 0 {
            (target, target)
        } else {
            (width - target, target)
        }
    }
}

pub(crate) enum Overlay {
    Palette(Entity<CommandPalette>),
    FolderPicker(Entity<FolderPicker>),
    Confirm(ConfirmPrompt),
    Snooze(crate::snooze::SnoozePickerState),
    SnoozeSchedule(Entity<SnoozeSchedule>),
    Menu(WorkspaceMenu),
    Attachments(AttachmentPanel),
    RecurrenceScope(ScopeQuestion),
    Event(EventPopover),
    EventMenu(EventMenu),
    DayEvents(DayEvents),
}

pub enum UndoEntry {
    Mutation(UndoReceipt),
    /// One command that changed several conversations.
    Bulk(Vec<UndoReceipt>),
    Send(SendQueuedReceipt),
    DiscardedDraft(Box<ComposerDraftPayload>),
    /// Several that were thrown away together.
    DiscardedDrafts(Vec<ComposerDraftPayload>),
    Calendar(CalendarUndoReceipt),
}

/// How the user signs in again to an account that a server no longer lets in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SignInRenewal {
    Password,
    Google,
    Microsoft,
}

/// An account that a server no longer lets in.
#[derive(Debug, Clone, PartialEq, Eq)]
struct RefusedSignIn {
    account_id: AccountId,
    email: String,
    reason: String,
    renewal: SignInRenewal,
}

pub struct ToastEntry {
    pub id: u64,
    pub message: SharedString,
    pub tone: ToastTone,
    pub undoable: bool,
}

/// The main window. With `viewed_thread` it is only the reader of that conversation, which
/// [`crate::thread_viewer::ThreadViewerWindow`] puts in a window of its own.
pub struct PigeonWorkspace {
    pub(crate) backend: Arc<dyn MailUiBackend>,
    pub(crate) viewed_thread: Option<ThreadId>,
    pub(crate) root_focus: FocusHandle,
    pub(crate) mail_focus: FocusHandle,
    pub(crate) calendar_focus: FocusHandle,
    pub(crate) popover_focus: FocusHandle,
    pub(crate) overlay_focus: FocusHandle,
    pub(crate) mode: WorkspaceMode,
    pub(crate) mode_generation: u64,
    pub(crate) sidebar: PanelState,
    pub(crate) rail: RightRail,
    /// Lives on while the rail shows something else, and goes when the user turns AI off.
    pub(crate) ai_chat: Option<Entity<AiChat>>,
    pub(crate) density: ThreadListDensity,
    preferred_inbox_filter: InboxFilterMode,
    reading_choices: ReadingChoices,
    pub(crate) accounts: Vec<Account>,
    pub(crate) mail_accounts: Vec<Account>,
    pub(crate) collections: Vec<Collection>,
    pub(crate) folder_counts: MailboxFolderCounts,
    pub(crate) sync_states: HashMap<AccountId, SyncState>,
    pub(crate) sync_progress: Option<SyncProgress>,
    refused_sign_in: Option<RefusedSignIn>,
    pub(crate) mail: MailState,
    pub(crate) reader: ReaderState,
    pub(crate) calendar: CalendarState,
    pub(crate) overlay: Option<Overlay>,
    pub(crate) toasts: Vec<ToastEntry>,
    pub(crate) undo_stack: Vec<UndoEntry>,
    next_toast_id: u64,
    is_leaving: bool,
    pub(crate) outbox: OutboxWatch,
    unsaved_bounds: Option<SavedWindowBounds>,
    bounds_save: Task<()>,
    pub(crate) subscriptions: Vec<Subscription>,
    _background_tasks: Vec<Task<()>>,
}

/// The choices in Settings that change how the open conversation looks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ReadingChoices {
    opens_original_html: bool,
    always_loads_images: bool,
    strips_link_tracking: bool,
}

impl ReadingChoices {
    fn of(preferences: &Preferences) -> Self {
        Self {
            opens_original_html: preferences.opens_original_html(),
            always_loads_images: preferences.always_load_remote_images,
            strips_link_tracking: preferences.strip_link_tracking,
        }
    }
}

fn is_refusal(event: &DirtyEvent) -> bool {
    matches!(event, DirtyEvent::MutationRolledBack { .. })
}

/// Progress comes many times a second and changes nothing but itself.
fn is_progress(event: &DirtyEvent) -> bool {
    matches!(
        event,
        DirtyEvent::SyncStatusChanged {
            state: SyncState::Syncing { progress: Some(_) },
            ..
        }
    )
}

impl PigeonWorkspace {
    pub fn new(
        backend: Arc<dyn MailUiBackend>,
        options: LaunchOptions,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        signatures::prepare(backend.as_ref(), cx);
        ai::prepare(backend.as_ref(), cx);
        apply_recent_body_count(backend.as_ref(), cx);
        let mode = if backend.mail_accounts().is_empty() {
            WorkspaceMode::Calendar
        } else {
            options.initial_mode
        };
        window.on_window_should_close(cx, |_, cx| !hide_instead_of_closing(cx));
        let mut workspace = Self::with_state(backend, mode, None, window, cx);
        if options.open_my_day {
            workspace.rail = RightRail::new(Some(RailContent::MyDay));
        }
        workspace.subscriptions.extend([
            cx.observe_window_bounds(window, Self::on_window_bounds_change),
            cx.on_app_quit(|this, cx| {
                this.save_window_bounds(cx);
                std::future::ready(())
            }),
        ]);
        workspace.reload_snapshot(cx);
        workspace.spawn_background_tasks(window, cx);
        cx.defer_in(window, move |this, window, cx| {
            this.apply_launch_options(&options, window, cx)
        });
        workspace
    }

    /// The reader of one conversation, for a window of its own.
    pub(crate) fn new_viewer(
        backend: Arc<dyn MailUiBackend>,
        thread_id: ThreadId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let mode = WorkspaceMode::Mail;
        let mut viewer = Self::with_state(backend, mode, Some(thread_id), window, cx);
        viewer.reload_snapshot(cx);
        viewer.note_reading(cx);
        let mailbox = follow_mailbox(
            viewer.backend.subscribe_dirty(),
            window,
            cx,
            |this, _, cx| {
                this.reload_snapshot(cx);
                cx.notify();
            },
        );
        viewer._background_tasks.push(mailbox);
        viewer
    }

    fn with_state(
        backend: Arc<dyn MailUiBackend>,
        mode: WorkspaceMode,
        viewed_thread: Option<ThreadId>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let preferences = Preferences::get(cx);
        let mail = MailState::new(preferences.inbox_filter, window, cx);
        let calendar = CalendarState::new(backend.as_ref(), &preferences);
        let subscriptions = vec![
            cx.subscribe_in(&mail.search_input, window, Self::on_search_input_event),
            cx.observe_global_in::<PreferenceStore>(window, Self::on_preferences_change),
            cx.observe_global_in::<AiFeatures>(window, Self::on_ai_change),
        ];
        follow_activation(window, cx);
        Self {
            backend,
            viewed_thread,
            root_focus: cx.focus_handle(),
            mail_focus: cx.focus_handle(),
            calendar_focus: cx.focus_handle(),
            popover_focus: cx.focus_handle(),
            overlay_focus: cx.focus_handle(),
            mode,
            mode_generation: 0,
            sidebar: PanelState::new(preferences.sidebar_open),
            rail: RightRail::new(preferences.my_day_open.then_some(RailContent::MyDay)),
            ai_chat: None,
            density: preferences.density,
            preferred_inbox_filter: preferences.inbox_filter,
            reading_choices: ReadingChoices::of(&preferences),
            accounts: Vec::new(),
            mail_accounts: Vec::new(),
            collections: Vec::new(),
            folder_counts: MailboxFolderCounts::default(),
            sync_states: HashMap::new(),
            sync_progress: None,
            refused_sign_in: None,
            mail,
            reader: ReaderState::default(),
            calendar,
            overlay: None,
            toasts: Vec::new(),
            undo_stack: Vec::new(),
            next_toast_id: 0,
            is_leaving: false,
            outbox: OutboxWatch::default(),
            unsaved_bounds: None,
            bounds_save: Task::ready(()),
            subscriptions,
            _background_tasks: Vec::new(),
        }
    }

    fn apply_launch_options(
        &mut self,
        options: &LaunchOptions,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if options.select_invite {
            self.select_first_invite(window, cx);
        }
        if options.open_html_view && supports_embedded_webview() {
            self.reader.html_view = true;
        }
        if options.show_toast {
            self.push_toast("Marked as done", ToastTone::Default, true, cx);
        }
        if options.open_composer {
            self.open_composer(ComposeRequest::New, cx);
        }
        if options.open_palette {
            self.open_palette(window, cx);
        }
        for command in take_waiting_commands(cx) {
            command(self, window, cx);
        }
        self.focus_primary(window, cx);
        cx.notify();
    }

    fn spawn_background_tasks(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let dirty = self.backend.subscribe_dirty();
        let snapshot_task = cx.spawn_in(window, async move |this, cx| {
            while let Ok(first) = dirty.recv().await {
                let mut was_refused = is_refusal(&first);
                let mut is_only_progress = is_progress(&first);
                while let Ok(event) = dirty.try_recv() {
                    was_refused |= is_refusal(&event);
                    is_only_progress &= is_progress(&event);
                }
                let updated = this.update_in(cx, |this, window, cx| {
                    if is_only_progress {
                        this.refresh_sync_state();
                        cx.notify();
                        return;
                    }
                    if was_refused {
                        this.push_toast(
                            "The server refused your last change. Pigeon undid it.",
                            ToastTone::Error,
                            false,
                            cx,
                        );
                    }
                    this.reload_snapshot(cx);
                    if !this.has_accounts() {
                        this.return_to_onboarding(window, cx);
                        return;
                    }
                    this.ensure_valid_focus(window, cx);
                    cx.notify();
                });
                if updated.is_err() {
                    break;
                }
            }
        });

        let backend = self.backend.clone();
        let flush_task = cx.spawn(async move |_, cx| {
            loop {
                cx.background_executor().timer(SEND_FLUSH_INTERVAL).await;
                if backend.has_pending_hold_sends()
                    && let Err(err) = backend.flush_due_sends()
                {
                    tracing::warn!(error = %err, "failed flushing due Undo-Send holds");
                }
            }
        });

        let clock_task = cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(CLOCK_REFRESH_INTERVAL).await;
                let refreshed = this.update(cx, |this, cx| {
                    this.refresh_calendar(cx);
                    cx.notify();
                });
                if refreshed.is_err() {
                    break;
                }
            }
        });

        if let Some(events) = WindowWebViewRegistry::bridge_receiver(cx) {
            let web_view_task = cx.spawn(async move |this, cx| {
                while let Ok(event) = events.recv().await {
                    let WebViewBridgeEvent::OpenMailto(target) = event else {
                        continue;
                    };
                    let opened = this.update(cx, |this, cx| {
                        this.open_composer(ComposeRequest::Mailto(target), cx)
                    });
                    if opened.is_err() {
                        break;
                    }
                }
            });
            self._background_tasks.push(web_view_task);
        }

        self._background_tasks.push(clock_task);
        self._background_tasks.push(self.watch_outbox(cx));
        self._background_tasks.push(snapshot_task);
        self._background_tasks.push(flush_task);
    }

    pub(crate) fn return_to_onboarding(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.is_leaving {
            return;
        }
        self.is_leaving = true;
        open_onboarding_replacing(self.backend.clone(), window, cx);
    }

    /// Moving or resizing reports every frame, so the bounds are saved once they settle.
    fn on_window_bounds_change(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if is_background_qa(cx) {
            return;
        }
        self.unsaved_bounds = Some(SavedWindowBounds::of(window, cx));
        self.bounds_save = cx.spawn(async move |this, cx| {
            cx.background_executor().timer(BOUNDS_SETTLE_TIME).await;
            this.update(cx, |this, cx| this.save_window_bounds(cx)).ok();
        });
    }

    fn save_window_bounds(&mut self, cx: &mut Context<Self>) {
        if let Some(bounds) = self.unsaved_bounds.take() {
            Preferences::update(cx, |preferences| preferences.main_window = Some(bounds));
        }
    }

    pub(crate) fn toggle_sidebar(&mut self, cx: &mut Context<Self>) {
        self.sidebar.toggle();
        self.rail.forget_sidebar();
        let is_open = self.sidebar.open;
        Preferences::update(cx, |preferences| preferences.sidebar_open = is_open);
        cx.notify();
    }

    fn on_preferences_change(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let preferences = Preferences::get(cx);
        if preferences.density != self.density {
            self.set_density(preferences.density, window, cx);
        }
        if preferences.inbox_filter != self.preferred_inbox_filter {
            self.preferred_inbox_filter = preferences.inbox_filter;
            self.set_inbox_filter(preferences.inbox_filter, window, cx);
        }
        let calendar = &self.calendar;
        if preferences.work_schedule != calendar.work_schedule
            || preferences.week_start != calendar.week_start
        {
            self.refresh_calendar(cx);
            cx.notify();
        }
        self.follow_reading_choices(&preferences, cx);
    }

    /// Takes away what the user turned off, and stops what of it still runs.
    fn on_ai_change(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if matches!(self.overlay, Some(Overlay::Palette(_) | Overlay::Menu(_))) {
            self.close_overlay(window, cx);
        }
        if !ai::offers(AiCapability::SidebarChat, cx) {
            self.drop_ai_chat(window, cx);
        }
        self.drop_outdated_summary(cx);
        if !ai::offers(AiCapability::EventExtraction, cx) {
            self.reader.extraction = None;
        }
        if !ai::offers(AiCapability::NaturalLanguageSearch, cx) {
            self.mail.ai_search = None;
        }
        cx.notify();
    }

    /// Shows the open conversation the way it was just chosen in Settings.
    fn follow_reading_choices(&mut self, preferences: &Preferences, cx: &mut Context<Self>) {
        let choices = ReadingChoices::of(preferences);
        let previous = std::mem::replace(&mut self.reading_choices, choices);
        if choices == previous {
            return;
        }
        if choices.opens_original_html != previous.opens_original_html {
            self.reader.html_view = choices.opens_original_html;
        }
        self.load_reader_images(cx);
        cx.notify();
    }

    pub(crate) fn on_account_change(
        &mut self,
        change: AccountChange,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let message = match change {
            AccountChange::Added(account) => format!("Connected {}", account.primary_email),
            AccountChange::Updated(account) => format!("Updated {}", account.primary_email),
            AccountChange::Removed(account) => format!("Removed {}", account.primary_email),
        };
        apply_recent_body_count(self.backend.as_ref(), cx);
        self.reload_snapshot(cx);
        if self.has_accounts() {
            self.push_toast(message, ToastTone::Success, false, cx);
            self.ensure_valid_focus(window, cx);
        } else {
            self.return_to_onboarding(window, cx);
        }
        cx.notify();
    }

    pub fn reload_snapshot(&mut self, cx: &mut Context<Self>) {
        self.accounts = self.backend.accounts();
        self.mail_accounts = self.backend.mail_accounts();
        let is_connected = |id| self.mail_accounts.iter().any(|account| account.id == id);
        if self
            .mail
            .listed_account()
            .is_some_and(|id| !is_connected(id))
        {
            self.mail.folder = MailFolder::Inbox;
            self.mail.account_filter = None;
        }
        self.collections = self.backend.collections(None);
        if self.viewed_thread.is_some() {
            self.reload_threads(cx);
            return;
        }
        self.folder_counts = self.backend.folder_counts();
        self.refresh_sync_state();
        self.reload_threads(cx);
        self.refresh_calendar(cx);
        if let Some(Overlay::Event(popover)) = &self.overlay {
            popover.refresh(cx);
        }
    }

    fn refresh_sync_state(&mut self) {
        self.sync_states = self.backend.sync_states();
        self.sync_progress = self.backend.active_sync_progress();
        self.refused_sign_in = self.find_refused_sign_in();
    }

    /// How an account signs in comes from the Keychain, so it is read once for each refusal.
    fn find_refused_sign_in(&mut self) -> Option<RefusedSignIn> {
        let (account, reason) = self.accounts.iter().find_map(|account| {
            match self.sync_states.get(&account.id)? {
                SyncState::AuthRequired { reason } => Some((account, reason)),
                _ => None,
            }
        })?;
        let known = self.refused_sign_in.take();
        if let Some(known) = known
            && known.account_id == account.id
            && known.reason == *reason
        {
            return Some(known);
        }
        let is_microsoft = account.provider == ProviderKind::MicrosoftGraph
            || self.backend.account_oauth_provider(account.id)
                == Some(OAuthProviderKind::Microsoft);
        let renewal = if is_microsoft {
            SignInRenewal::Microsoft
        } else if needs_google(
            account.provider,
            self.backend.account_services(account.id),
            reason,
        ) {
            SignInRenewal::Google
        } else {
            SignInRenewal::Password
        };
        Some(RefusedSignIn {
            account_id: account.id,
            email: account.primary_email.clone(),
            reason: reason.clone(),
            renewal,
        })
    }

    /// Keeps the names of the commands in the menu bar true to the window in front.
    pub(crate) fn name_menu_commands(&self, window: &Window, cx: &mut Context<Self>) {
        if !window.is_window_active() {
            return;
        }
        let thread = self.mail.selected_summary();
        let is = |check: fn(&ThreadSummary) -> bool| thread.is_some_and(check);
        let state = MenuState {
            is_sidebar_open: self.sidebar.open,
            is_my_day_open: self.rail.shows(RailContent::MyDay),
            is_ai_chat_open: ai::offers(AiCapability::SidebarChat, cx)
                .then(|| self.rail.shows(RailContent::AiChat)),
            is_list_dense: self.density == ThreadListDensity::UltraDense,
            is_simplified: !self.reader.html_view,
            is_dark: ThemeMode::current(cx).is_dark(),
            is_done: is(|thread| thread.is_done_archived),
            is_unread: is(|thread| thread.unread_count > 0),
            is_pinned: is(|thread| thread.is_pinned),
            is_starred: is(|thread| thread.is_starred),
            is_muted: is(|thread| thread.is_muted),
            is_spam: self.is_showing(SystemRole::Spam),
            shows_quotes: !self.reader.html_view && self.reader.has_open_quotes(),
        };
        cx.defer(move |cx| show_app_menus(state, cx));
    }

    pub fn mode(&self) -> WorkspaceMode {
        self.mode
    }

    pub fn has_accounts(&self) -> bool {
        !self.accounts.is_empty()
    }

    pub fn is_sidebar_open(&self) -> bool {
        self.sidebar.open
    }

    pub fn is_my_day_open(&self) -> bool {
        self.rail.shows(RailContent::MyDay)
    }

    pub fn is_ai_chat_open(&self) -> bool {
        self.rail.shows(RailContent::AiChat)
    }

    pub fn ai_chat(&self) -> Option<&Entity<AiChat>> {
        self.ai_chat.as_ref()
    }

    pub fn density(&self) -> ThreadListDensity {
        self.density
    }

    pub fn is_palette_open(&self) -> bool {
        matches!(self.overlay, Some(Overlay::Palette(_)))
    }

    pub fn is_snooze_picker_open(&self) -> bool {
        matches!(self.overlay, Some(Overlay::Snooze(_)))
    }

    pub fn reader(&self) -> &ReaderState {
        &self.reader
    }

    pub fn palette(&self) -> Option<&Entity<CommandPalette>> {
        match &self.overlay {
            Some(Overlay::Palette(palette)) => Some(palette),
            _ => None,
        }
    }

    pub fn toast_messages(&self) -> Vec<SharedString> {
        self.toasts
            .iter()
            .map(|toast| toast.message.clone())
            .collect()
    }

    /// The handle that should own keyboard focus for the current UI state. Every handle returned
    /// here is mounted inside the root `PigeonRoot` element whenever that state renders.
    pub fn primary_focus_target(&self, cx: &App) -> FocusHandle {
        match &self.overlay {
            Some(Overlay::Palette(palette)) => return palette.focus_handle(cx),
            Some(Overlay::FolderPicker(picker)) => return picker.focus_handle(cx),
            Some(Overlay::RecurrenceScope(question)) => return question.picker.focus_handle(cx),
            Some(Overlay::SnoozeSchedule(schedule)) => return schedule.focus_handle(cx),
            Some(
                Overlay::Snooze(_)
                | Overlay::Menu(_)
                | Overlay::Attachments(_)
                | Overlay::Event(_)
                | Overlay::Confirm(_)
                | Overlay::EventMenu(_)
                | Overlay::DayEvents(_),
            ) => return self.popover_focus.clone(),
            None => {}
        }
        if !self.has_accounts() {
            return self.root_focus.clone();
        }
        match self.mode {
            WorkspaceMode::Mail => self.mail_focus.clone(),
            WorkspaceMode::Calendar => self.calendar_focus.clone(),
        }
    }

    pub fn focus_primary(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let target = self.primary_focus_target(cx);
        target.focus(window, cx);
    }

    /// Repairs focus that points at nothing or at a handle no longer mounted under the root.
    /// GPUI drops the entire key-context stack, and with it every root action listener, when
    /// the focused handle is not in the rendered frame.
    pub fn ensure_valid_focus(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.root_focus.contains_focused(window, cx) && !self.focus_is_behind_overlay(window, cx)
        {
            return;
        }
        self.focus_primary(window, cx);
    }

    fn focus_is_behind_overlay(&self, window: &Window, cx: &App) -> bool {
        self.overlay.is_some() && !self.overlay_focus.contains_focused(window, cx)
    }

    pub(crate) fn set_mode(
        &mut self,
        mode: WorkspaceMode,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.mode != mode {
            self.mode = mode;
            self.mode_generation += 1;
            if mode == WorkspaceMode::Calendar {
                self.refresh_calendar(cx);
            }
        }
        self.close_overlay(window, cx);
    }

    /// Opens what a notification was about. When that is gone, the app only comes forward.
    pub(crate) fn show_notification_target(
        &mut self,
        target: NotificationTarget,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match target {
            NotificationTarget::Thread(thread_id) => {
                self.set_mode(WorkspaceMode::Mail, window, cx);
                if let Some(thread) = self.backend.thread_summary(thread_id) {
                    self.open_where_filed(&thread, window, cx);
                }
            }
            NotificationTarget::Event {
                event_id,
                start_utc,
            } => {
                self.set_mode(WorkspaceMode::Calendar, window, cx);
                self.show_occurrence(event_id, start_utc, window, cx);
            }
        }
    }

    pub(crate) fn open_where_filed(
        &mut self,
        thread: &ThreadSummary,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.mail.search_open || !self.mail.search_query.is_empty() {
            self.close_search(window, cx);
        }
        let folder = self.folder_holding(thread);
        if folder == MailFolder::Inbox && self.mail.inbox_filter == InboxFilterMode::DoneOnly {
            self.mail.inbox_filter = InboxFilterMode::ActiveOnly;
        }
        self.set_folder(folder, None, window, cx);
        self.reveal_thread(thread.id, cx);
    }

    pub(crate) fn close_overlay(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.calendar.pending_preview = None;
        self.calendar.press_series = PressSeries::ClosedSomething;
        self.overlay = None;
        self.focus_primary(window, cx);
        cx.notify();
    }

    pub(crate) fn open_palette(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let is_draft = self.mode == WorkspaceMode::Mail && self.has_draft_open();
        let palette = cx.new(|cx| {
            let palette = CommandPalette::new(window, cx);
            match is_draft {
                true => palette.for_draft(),
                false => palette,
            }
        });
        let subscription = cx.subscribe_in(&palette, window, Self::on_palette_event);
        self.subscriptions.push(subscription);
        self.overlay = Some(Overlay::Palette(palette));
        self.focus_primary(window, cx);
        cx.notify();
    }

    fn on_palette_event(
        &mut self,
        _palette: &Entity<CommandPalette>,
        event: &PaletteEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            PaletteEvent::Dismissed => self.close_overlay(window, cx),
            PaletteEvent::Run(action) => {
                let action = action.boxed_clone();
                self.close_overlay(window, cx);
                window.dispatch_action(action, cx);
            }
        }
    }

    pub(crate) fn open_composer(&mut self, request: ComposeRequest, cx: &mut Context<Self>) {
        if self.mail_accounts.is_empty() {
            self.push_toast(
                "Connect a mail account in Settings to send email",
                ToastTone::Default,
                false,
                cx,
            );
            return;
        }
        open_composer_window(self.backend.clone(), request, cx);
    }

    /// Reports what became of a message, once its composer has closed.
    pub(crate) fn on_message_finished(&mut self, outcome: ComposerEvent, cx: &mut Context<Self>) {
        match outcome {
            ComposerEvent::Closed { draft_saved } => {
                if draft_saved {
                    self.push_toast("Draft saved", ToastTone::Default, false, cx);
                }
            }
            ComposerEvent::Discarded(draft) => {
                if let Some(draft) = draft {
                    self.undo_stack.push(UndoEntry::DiscardedDraft(draft));
                    self.push_toast("Draft discarded", ToastTone::Default, true, cx);
                }
            }
            ComposerEvent::Sent(receipt) => match receipt.hold_duration_secs {
                0 => self.push_toast("Sending message", ToastTone::Default, false, cx),
                seconds => {
                    self.undo_stack.push(UndoEntry::Send(*receipt));
                    self.push_toast_for(
                        Duration::from_secs(u64::from(seconds)),
                        format!("Sending in {seconds}s"),
                        ToastTone::Default,
                        true,
                        cx,
                    );
                }
            },
        }
        self.reload_snapshot(cx);
        cx.notify();
    }

    pub(crate) fn push_toast(
        &mut self,
        message: impl Into<SharedString>,
        tone: ToastTone,
        undoable: bool,
        cx: &mut Context<Self>,
    ) {
        self.push_toast_for(TOAST_TTL, message, tone, undoable, cx);
    }

    fn push_toast_for(
        &mut self,
        lifetime: Duration,
        message: impl Into<SharedString>,
        tone: ToastTone,
        undoable: bool,
        cx: &mut Context<Self>,
    ) {
        let id = self.next_toast_id;
        self.next_toast_id += 1;
        self.toasts.push(ToastEntry {
            id,
            message: message.into(),
            tone,
            undoable,
        });
        let expiry = cx.spawn(async move |this, cx| {
            cx.background_executor().timer(lifetime).await;
            this.update(cx, |this, cx| this.dismiss_toast(id, cx)).ok();
        });
        self._background_tasks.push(expiry);
        cx.notify();
    }

    pub(crate) fn dismiss_toast(&mut self, id: u64, cx: &mut Context<Self>) {
        self.toasts.retain(|toast| toast.id != id);
        cx.notify();
    }

    pub(crate) fn record_undo(&mut self, receipt: UndoReceipt, cx: &mut Context<Self>) {
        let label = receipt.label.clone();
        self.undo_stack.push(UndoEntry::Mutation(receipt));
        self.push_toast(label, ToastTone::Default, true, cx);
    }

    pub(crate) fn undo_last(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(entry) = self.undo_stack.pop() else {
            self.push_toast("Nothing to undo", ToastTone::Default, false, cx);
            return;
        };
        self.mail.exits.clear();
        let outcome = match entry {
            UndoEntry::Mutation(receipt) => self
                .backend
                .undo_mutation(&receipt)
                .map(|()| "Undone".to_string())
                .map_err(|err| err.to_string()),
            UndoEntry::Bulk(receipts) => {
                let undone: Vec<_> = receipts
                    .iter()
                    .rev()
                    .map(|receipt| self.backend.undo_mutation(receipt))
                    .collect();
                undone
                    .into_iter()
                    .collect::<Result<(), _>>()
                    .map(|()| "Undone".to_string())
                    .map_err(|err| err.to_string())
            }
            UndoEntry::DiscardedDraft(draft) => {
                self.open_composer(ComposeRequest::Restore(draft), cx);
                Ok("Draft restored".to_string())
            }
            UndoEntry::DiscardedDrafts(drafts) => {
                let saved = drafts.into_iter().map(|it| self.backend.save_draft(it));
                let saved = saved.collect::<Result<Vec<_>, _>>();
                saved
                    .map(|saved| format!("{} drafts restored", saved.len()))
                    .map_err(|err| err.to_string())
            }
            UndoEntry::Send(receipt) => match self.backend.cancel_undo_send(receipt.mutation_id) {
                Ok(true) => {
                    let draft = Box::new(receipt.draft);
                    self.open_composer(ComposeRequest::Restore(draft), cx);
                    Ok("Send cancelled".to_string())
                }
                Ok(false) => Ok("The message was already sent".to_string()),
                Err(err) => Err(err),
            }
            .map_err(|err| err.to_string()),
            UndoEntry::Calendar(receipt) => self
                .backend
                .undo_calendar_change(&receipt)
                .map(|()| "Undone".to_string())
                .map_err(calendar_error_message),
        };
        self.toasts.retain(|toast| !toast.undoable);
        match outcome {
            Ok(message) => self.push_toast(message, ToastTone::Default, false, cx),
            Err(message) => self.push_toast(message, ToastTone::Error, false, cx),
        }
        self.reload_snapshot(cx);
        self.ensure_valid_focus(window, cx);
    }

    fn on_check_for_updates(
        &mut self,
        _: &CheckForUpdates,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if UpdaterController::global(cx).is_some() {
            cx.propagate();
        } else {
            self.push_toast(
                "Updates are off in demo mode",
                ToastTone::Default,
                false,
                cx,
            );
        }
    }

    pub(crate) fn sync_now(&mut self, cx: &mut Context<Self>) {
        match self.backend.trigger_sync(None) {
            Ok(()) => {
                self.refresh_sync_state();
                self.push_toast("Syncing all accounts", ToastTone::Default, false, cx);
            }
            Err(err) => self.push_toast(err.to_string(), ToastTone::Error, false, cx),
        }
        cx.notify();
    }

    pub(crate) fn is_syncing(&self) -> bool {
        self.sync_states.values().any(SyncState::is_syncing)
    }

    fn dismiss(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.overlay.is_some() {
            self.close_overlay(window, cx);
            return;
        }
        if self.calendar.cancel_drag() || self.calendar.clear_selected() {
            cx.notify();
            return;
        }
        if self.reader.text.clear() {
            cx.notify();
            return;
        }
        if self.is_multi_selecting() {
            self.clear_multi_selection(cx);
            return;
        }
        if self.mail.search_open {
            self.close_search(window, cx);
            return;
        }
        self.focus_primary(window, cx);
    }

    fn register_actions(
        &self,
        root: gpui::Stateful<gpui::Div>,
        cx: &mut Context<Self>,
    ) -> gpui::Stateful<gpui::Div> {
        root.when(ai::offers(AiCapability::SidebarChat, cx), |root| {
            root.on_action(
                cx.listener(|this, _: &ToggleAiChat, window, cx| this.toggle_ai_chat(window, cx)),
            )
        })
        .when(
            ai::offers(AiCapability::NaturalLanguageSearch, cx),
            |root| {
                root.on_action(
                    cx.listener(|this, _: &SearchWithAi, window, cx| {
                        this.search_with_ai(window, cx)
                    }),
                )
            },
        )
        .on_action(
            cx.listener(|this, _: &ComposeNew, _, cx| this.open_composer(ComposeRequest::New, cx)),
        )
        .on_action(
            cx.listener(|this, _: &OpenInNewWindow, window, cx| {
                this.open_in_new_window(window, cx)
            }),
        )
        .on_action(cx.listener(|this, _: &ToggleCommandPalette, window, cx| {
            if this.is_palette_open() {
                this.close_overlay(window, cx);
            } else {
                this.open_palette(window, cx);
            }
        }))
        .on_action(cx.listener(|this, _: &OpenSettings, _, cx| {
            show_settings(this.backend.clone(), SettingsTab::General, cx)
        }))
        .on_action(
            cx.listener(|this, _: &AddAccount, _, cx| show_add_account(this.backend.clone(), cx)),
        )
        .on_action(cx.listener(Self::on_check_for_updates))
        .on_action(cx.listener(|this, _: &SwitchToMail, window, cx| {
            this.set_mode(WorkspaceMode::Mail, window, cx)
        }))
        .on_action(cx.listener(|this, _: &SwitchToCalendar, window, cx| {
            this.set_mode(WorkspaceMode::Calendar, window, cx)
        }))
        .on_action(cx.listener(|this, _: &ToggleSidebar, _, cx| this.toggle_sidebar(cx)))
        .on_action(
            cx.listener(|this, _: &ToggleMyDayDrawer, window, cx| this.toggle_my_day(window, cx)),
        )
        .on_action(
            cx.listener(|this, _: &ToggleThreadListDensity, window, cx| {
                this.toggle_density(window, cx)
            }),
        )
        .on_action(cx.listener(|this, _: &FocusSearch, window, cx| this.open_search(window, cx)))
        .on_action(cx.listener(|this, _: &SyncNow, _, cx| this.sync_now(cx)))
        .on_action(cx.listener(|this, _: &UndoLastAction, window, cx| this.undo_last(window, cx)))
        .on_action(cx.listener(|this, _: &EmptyTrash, window, cx| {
            this.ask_to_empty(SystemRole::Trash, None, window, cx)
        }))
        .on_action(cx.listener(|this, _: &EmptySpam, window, cx| {
            this.ask_to_empty(SystemRole::Spam, None, window, cx)
        }))
        .on_action(|_: &ToggleTheme, _, cx| toggle_appearance(cx))
        .on_action(cx.listener(|this, _: &Dismiss, window, cx| this.dismiss(window, cx)))
        .on_action(cx.listener(|_, _: &MinimizeWindow, window, _| window.minimize_window()))
        .on_action(cx.listener(|_, _: &CloseWindow, window, cx| close_main_window(window, cx)))
        .on_action(cx.listener(|_, _: &ZoomWindow, window, _| window.zoom_window()))
        .on_action(cx.listener(|this, _: &NextThread, window, cx| this.select_next(1, window, cx)))
        .on_action(cx.listener(|this, _: &PrevThread, window, cx| this.select_next(-1, window, cx)))
        .on_action(cx.listener(|this, _: &OpenThread, window, cx| this.open_selected(window, cx)))
        .on_action(
            cx.listener(|this, _: &ExpandThread, window, cx| {
                this.expand_selected_thread(window, cx)
            }),
        )
        .on_action(cx.listener(|this, _: &CollapseThread, window, cx| {
            this.collapse_selected_thread(window, cx)
        }))
        .on_action(
            cx.listener(|this, _: &ToggleThreadMessages, _, cx| this.toggle_selected_thread(cx)),
        )
        .on_action(cx.listener(|this, _: &FocusMailList, window, cx| {
            this.set_mode(WorkspaceMode::Mail, window, cx)
        }))
        .on_action(cx.listener(Self::on_create_event))
        .on_action(cx.listener(Self::on_calendar_today))
        .on_action(cx.listener(Self::on_calendar_prev))
        .on_action(cx.listener(Self::on_calendar_next))
        .on_action(cx.listener(Self::on_calendar_day_view))
        .on_action(cx.listener(Self::on_calendar_work_week_view))
        .on_action(cx.listener(Self::on_calendar_week_view))
        .on_action(cx.listener(Self::on_calendar_month_view))
    }

    /// Message commands only exist while a thread can receive them. macOS then dims the Message
    /// menu, and its key equivalents cannot reach a thread behind a modal.
    pub(crate) fn register_message_actions(
        &self,
        root: gpui::Stateful<gpui::Div>,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> gpui::Stateful<gpui::Div> {
        let is_searching = self.mail.search_input.focus_handle(cx).is_focused(window);
        let is_covered = !matches!(self.overlay, None | Some(Overlay::Palette(_)));
        if self.mode != WorkspaceMode::Mail || is_searching || is_covered {
            return root;
        }

        macro_rules! message_action {
            ($root:expr, $action:ty, $run:expr) => {{
                let run: fn(&mut Self, &mut Window, &mut Context<Self>) = $run;
                $root.on_action(cx.listener(move |this, _: &$action, window, cx| {
                    if this.overlay.is_none() {
                        run(this, window, cx);
                    }
                }))
            }};
        }
        let root = message_action!(root, NextControl, |this, window, cx| {
            window.focus_next(cx);
            this.show_focused_message_row(window);
        });
        let root = message_action!(root, PrevControl, |this, window, cx| {
            window.focus_prev(cx);
            this.show_focused_message_row(window);
        });
        let root = message_action!(root, ToggleDone, Self::toggle_done);
        let root = message_action!(root, CycleInboxFilter, Self::cycle_inbox_filter);
        let root = message_action!(root, SnoozeThread, Self::open_snooze_picker);
        let root = message_action!(root, TogglePin, Self::toggle_pin);
        let root = message_action!(root, ToggleStar, Self::toggle_star);
        let root = message_action!(root, ToggleMute, Self::toggle_mute);
        let root = message_action!(root, ToggleRead, Self::toggle_read);
        let root = message_action!(root, MoveToTrash, Self::trash_selected);
        let root = message_action!(root, MoveToFolder, Self::open_folder_picker);
        let root = message_action!(root, MarkAsSpam, Self::toggle_spam);
        let root = message_action!(root, DeleteForever, Self::delete_selected_forever);
        let root = message_action!(root, SelectNextThread, |this, window, cx| {
            this.extend_selection(1, window, cx)
        });
        let root = message_action!(root, SelectPrevThread, |this, window, cx| {
            this.extend_selection(-1, window, cx)
        });
        let root = message_action!(root, InputSelectAll, Self::select_all);
        let root = message_action!(root, InputCopy, Self::copy_selected_text);
        let root = message_action!(root, ToggleQuotes, Self::toggle_latest_quotes);
        let root = message_action!(root, ExportMessage, Self::export_focused_message);
        let root = message_action!(root, QuickLookAttachment, Self::quick_look);
        let root = message_action!(root, ShowAttachments, Self::show_attachments);
        let root = if supports_embedded_webview() {
            message_action!(root, ToggleOriginalHtml, Self::toggle_html_view)
        } else {
            root
        };
        let root = message_action!(root, CloseConversation, Self::close_conversation);
        let root = message_action!(root, ReplyThread, |this, _, cx| {
            this.open_reply(ComposeMode::Reply, cx)
        });
        let root = message_action!(root, ReplyAllThread, |this, _, cx| {
            this.open_reply(ComposeMode::ReplyAll, cx)
        });
        let root = message_action!(root, ForwardThread, |this, _, cx| {
            this.open_reply(ComposeMode::Forward, cx)
        });
        let root = if ai::offers(AiCapability::ThreadSummary, cx) {
            message_action!(root, SummarizeConversation, Self::summarize_conversation)
        } else {
            root
        };
        if ai::offers(AiCapability::EventExtraction, cx) {
            message_action!(root, ExtractEvent, Self::extract_event)
        } else {
            root
        }
    }

    pub(crate) fn open_reply(&mut self, mode: ComposeMode, cx: &mut Context<Self>) {
        self.open_reply_to(None, mode, cx);
    }

    pub(crate) fn open_reply_to(
        &mut self,
        message_id: Option<MessageId>,
        mode: ComposeMode,
        cx: &mut Context<Self>,
    ) {
        if self.mode != WorkspaceMode::Mail {
            return;
        }
        let Some(detail) = self.mail.detail.clone() else {
            return;
        };
        if message_id.is_none() && self.offers_draft_actions(&detail) {
            self.refuse_for_drafts(cx);
            return;
        }
        self.open_composer(
            ComposeRequest::Respond {
                mode,
                thread: Box::new(detail),
                message_id,
            },
            cx,
        );
    }

    /// Opens what the user is looking at in a window of its own: the event whose details are
    /// open, the selected event, or the open conversation.
    fn open_in_new_window(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if matches!(self.overlay, Some(Overlay::Event(_))) {
            self.view_popover_event(window, cx);
            return;
        }
        match self.mode {
            WorkspaceMode::Mail => {
                if let Some(thread_id) = self.mail.selected {
                    self.view_thread(thread_id, cx);
                }
            }
            WorkspaceMode::Calendar => {
                if let Some(event) = self.calendar.selected_event().cloned() {
                    self.view_event(event, cx);
                }
            }
        }
    }

    fn render_sign_in_alert(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let refused = self.refused_sign_in.as_ref()?;
        let account_id = refused.account_id;
        let (id, label) = match refused.renewal {
            SignInRenewal::Password => ("update-password", "Update Password…"),
            SignInRenewal::Google => ("reconnect-google", "Reconnect"),
            SignInRenewal::Microsoft => ("reconnect-microsoft", "Reconnect"),
        };
        let renewal = refused.renewal;
        let button =
            Button::primary(id, label).on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                let backend = this.backend.clone();
                match renewal {
                    SignInRenewal::Password => show_account_editor(backend, account_id, cx),
                    SignInRenewal::Google => show_google_reconnect(backend, account_id, cx),
                    SignInRenewal::Microsoft => show_microsoft_reconnect(backend, account_id, cx),
                }
            }));
        let alert = Alert::new(AlertTone::Warn)
            .title(format!("Sign in to {} again", refused.email))
            .description(match known_problem(&refused.reason) {
                Some(problem) => format!("{problem}."),
                None => "Pigeon can't sync until you sign in.".to_string(),
            })
            .action(
                div()
                    .debug_selector(|| "sign-in-again".to_string())
                    .child(button.size(ButtonSize::Sm)),
            );
        Some(
            div()
                .debug_selector(|| "sign-in-alert".to_string())
                .flex_shrink_0()
                .px(px(12.0))
                .pb(px(12.0))
                .child(alert)
                .rise_in("sign-in-alert", SETTLE_RISE_PX, MotionDuration::SETTLE)
                .into_any_element(),
        )
    }

    pub(crate) fn render_toasts(&self, cx: &mut Context<Self>) -> AnyElement {
        let mut alert_height = 0.0;
        if self.refused_sign_in.is_some() {
            alert_height += SIGN_IN_ALERT_HEIGHT;
        }
        if !self.outbox.shown().is_empty() {
            alert_height += OUTBOX_STRIP_HEIGHT;
        }
        let toasts = self
            .toasts
            .iter()
            .map(|entry| {
                let id = entry.id;
                let mut toast = Toast::new(entry.message.clone())
                    .tone(entry.tone)
                    .entrance_key(SharedString::from(format!("toast-{id}")))
                    .on_dismiss(
                        SharedString::from(format!("toast-dismiss-{id}")),
                        cx.listener(move |this, _: &ClickEvent, _, cx| this.dismiss_toast(id, cx)),
                    );
                if entry.undoable {
                    toast = toast.action(
                        ToastAction::new(SharedString::from(format!("toast-undo-{id}")), "Undo")
                            .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                                this.undo_last(window, cx)
                            })),
                    );
                }
                toast
            })
            .collect();
        let selection_bar_clearance = if self.is_multi_selecting() {
            SELECTION_BAR_CLEARANCE
        } else {
            0.0
        };
        ToastStack::new(toasts)
            .width(380.0)
            .bottom_offset(px(TOAST_BOTTOM_OFFSET
                + selection_bar_clearance
                + alert_height))
            .into_deferred()
            .into_any_element()
    }

    fn render_panel(
        &self,
        id: &'static str,
        panel: PanelState,
        width: f32,
        content: AnyElement,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let colors = cx.noon().colors;
        let (from, to) = panel.width_span(width);
        div()
            .h_full()
            .bg(colors.bg_sidebar)
            .debug_selector(move || format!("{id}-panel"))
            .child(div().w(px(width)).h_full().child(content))
            .width_transition(
                SharedString::from(format!("{id}-{}", panel.generation)),
                from,
                to,
                MotionDuration::PANEL,
            )
            .into_any_element()
    }

    fn render_main(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let content = match self.mode {
            WorkspaceMode::Mail => self.render_mail(window, cx),
            WorkspaceMode::Calendar => self.render_calendar(window, cx),
        };
        let sidebar_content = self.render_sidebar(window, cx);
        let right_rail = self.render_right_rail(window, cx);
        let rail_divider = self.render_rail_divider(window, cx);
        let sign_in_alert = self.render_sign_in_alert(cx);
        let outbox_strip = self.render_outbox_strip(cx);
        let colors = cx.noon().colors;

        div()
            .relative()
            .size_full()
            .flex()
            .child(
                div()
                    .h_full()
                    .flex_shrink_0()
                    .when(self.sidebar.open, |el| {
                        el.border_r_1().border_color(colors.border)
                    })
                    .child(self.render_panel(
                        "sidebar",
                        self.sidebar,
                        SIDEBAR_WIDTH,
                        sidebar_content,
                        cx,
                    )),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .h_full()
                    .flex()
                    .flex_col()
                    .child(div().flex_1().min_h_0().child(content))
                    .children(outbox_strip)
                    .children(sign_in_alert),
            )
            .child(right_rail)
            .children(rail_divider)
            .into_any_element()
    }

    fn render_modal(
        &self,
        id: &'static str,
        content: impl IntoElement,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        noon::ModalOverlay::new(id)
            .on_dismiss(cx.listener(|this, _: &ClickEvent, window, cx| this.dismiss(window, cx)))
            .child(
                div()
                    .track_focus(&self.overlay_focus)
                    .w_full()
                    .child(content),
            )
            .into_deferred()
            .into_any_element()
    }

    pub(crate) fn render_overlay(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        match &self.overlay {
            Some(Overlay::Palette(palette)) => {
                Some(self.render_modal("palette-overlay", palette.clone(), cx))
            }
            Some(Overlay::FolderPicker(picker)) => {
                Some(self.render_modal("folder-picker-overlay", picker.clone(), cx))
            }
            Some(Overlay::Confirm(prompt)) => {
                let prompt = self.render_confirmation(prompt, cx);
                Some(self.render_modal("confirm-overlay", prompt, cx))
            }
            Some(Overlay::RecurrenceScope(question)) => {
                Some(self.render_modal("recurrence-scope-overlay", question.picker.clone(), cx))
            }
            Some(Overlay::Event(popover)) => Some(self.render_event_popover(popover, window, cx)),
            Some(Overlay::EventMenu(menu)) => Some(self.render_event_menu(menu, window, cx)),
            Some(Overlay::DayEvents(list)) => Some(self.render_day_events(list, window, cx)),
            Some(Overlay::Snooze(_)) => Some(self.render_snooze_picker(window, cx)),
            Some(Overlay::SnoozeSchedule(schedule)) => {
                Some(self.render_modal("snooze-schedule-overlay", schedule.clone(), cx))
            }
            Some(Overlay::Menu(_)) => self.render_menu_overlay(cx),
            Some(Overlay::Attachments(panel)) => self.render_attachment_panel(panel, window, cx),
            None => None,
        }
    }
}

impl Focusable for PigeonWorkspace {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.root_focus.clone()
    }
}

impl Render for PigeonWorkspace {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.name_menu_commands(window, cx);
        if self.viewed_thread.is_some() {
            let viewer = self.render_viewer(window, cx);
            return window_frame(viewer, window, cx);
        }
        let colors = cx.noon().colors;
        let body = self.has_accounts().then(|| self.render_main(window, cx));
        let overlay = self.render_overlay(window, cx);
        let toasts = self.render_toasts(cx);
        if !self.root_focus.contains_focused(window, cx) {
            cx.defer_in(window, |this, window, cx| {
                this.ensure_valid_focus(window, cx)
            });
        }

        let root = div()
            .id("pigeon-root")
            .key_context(CTX_ROOT)
            .track_focus(&self.root_focus)
            .size_full()
            .bg(colors.bg)
            .text_color(colors.text_1)
            .text_size(px(TypeScale::SM))
            .children(body)
            .children(overlay)
            .child(toasts);
        let root = self.register_actions(root, cx);
        let root = self.register_message_actions(root, window, cx);
        window_frame(root, window, cx)
    }
}
