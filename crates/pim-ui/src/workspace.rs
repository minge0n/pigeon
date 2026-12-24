use std::collections::{HashMap, VecDeque};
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
use pim_core::markdown_mime::ComposeMode;
use pim_core::model::{
    Account, AccountId, Collection, DirtyEvent, InboxFilterMode, MessageId, SyncProgress,
    SyncState, SystemRole, ThreadSummary,
};
use pim_store::MailboxFolderCounts;

use crate::LaunchOptions;
use crate::account_settings::needs_google;
use crate::actions::*;
use crate::bridge::{ComposerDraftPayload, MailUiBackend, SendQueuedReceipt, UndoReceipt};
use crate::calendar::CalendarState;
use crate::calendar_change::ScopePrompt;
use crate::calendar_editor::EventEditor;
use crate::calendar_menu::EventMenu;
use crate::calendar_series::{CalendarUndoReceipt, calendar_error_message};
use crate::composer::{ComposeRequest, Composer, ComposerEvent};
use crate::folder_actions::ConfirmPrompt;
use crate::folder_picker::FolderPicker;
use crate::lifecycle::follow_activation;
use crate::notifications::NotificationTarget;
use crate::outbox_status::{OUTBOX_STRIP_HEIGHT, OutboxWatch};
use crate::palette::{CommandPalette, PaletteEvent};
use crate::preferences::{PreferenceStore, Preferences};
use crate::reader::ReaderState;
use crate::settings::SettingsTab;
use crate::snooze_schedule::SnoozeSchedule;
use crate::sync_problem::plain_problem;
use crate::theme::toggle_appearance;
use crate::thread_list::{MailFolder, MailState, ThreadListDensity};
use crate::updater_ui::UpdaterController;
use crate::webview::{MailtoTarget, WebViewBridgeEvent, WindowWebViewRegistry};
use crate::windows::{
    AccountChange, SavedWindowBounds, is_background_qa, open_onboarding_replacing,
    show_account_editor, show_add_account, show_google_reconnect, show_settings,
    take_waiting_commands,
};
use crate::workspace_menu::WorkspaceMenu;

pub const SIDEBAR_WIDTH: f32 = 240.0;
pub const MY_DAY_WIDTH: f32 = 300.0;
pub const TOAST_BOTTOM_OFFSET: f32 = 24.0;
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
    EventEditor(Entity<EventEditor>),
    Menu(WorkspaceMenu),
    RecurrenceScope(Box<ScopePrompt>),
    EventMenu(EventMenu),
}

pub enum UndoEntry {
    Mutation(UndoReceipt),
    /// One command that changed several conversations.
    Bulk {
        label: SharedString,
        receipts: Vec<UndoReceipt>,
    },
    Send(SendQueuedReceipt),
    DiscardedDraft(Box<ComposerDraftPayload>),
    Calendar {
        label: SharedString,
        receipt: CalendarUndoReceipt,
    },
}

/// An account that a server no longer lets in.
#[derive(Debug, Clone, PartialEq, Eq)]
struct RefusedSignIn {
    account_id: AccountId,
    email: String,
    reason: String,
    needs_google: bool,
}

pub struct ToastEntry {
    pub id: u64,
    pub message: SharedString,
    pub tone: ToastTone,
    pub undoable: bool,
}

pub struct PigeonWorkspace {
    pub(crate) backend: Arc<dyn MailUiBackend>,
    pub(crate) root_focus: FocusHandle,
    pub(crate) mail_focus: FocusHandle,
    pub(crate) calendar_focus: FocusHandle,
    pub(crate) popover_focus: FocusHandle,
    pub(crate) overlay_focus: FocusHandle,
    pub(crate) mode: WorkspaceMode,
    pub(crate) mode_generation: u64,
    pub(crate) sidebar: PanelState,
    pub(crate) my_day: PanelState,
    pub(crate) density: ThreadListDensity,
    preferred_inbox_filter: InboxFilterMode,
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
    pub(crate) composer: Option<Entity<Composer>>,
    pub(crate) toasts: Vec<ToastEntry>,
    pub(crate) undo_stack: Vec<UndoEntry>,
    next_toast_id: u64,
    is_leaving: bool,
    /// Messages from `mailto:` links that wait for the composer.
    pub(crate) pending_messages: VecDeque<MailtoTarget>,
    pub(crate) outbox: OutboxWatch,
    unsaved_bounds: Option<SavedWindowBounds>,
    bounds_save: Task<()>,
    pub(crate) subscriptions: Vec<Subscription>,
    _background_tasks: Vec<Task<()>>,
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
        let preferences = Preferences::get(cx);
        let mail = MailState::new(preferences.inbox_filter, window, cx);
        let mode = if backend.mail_accounts().is_empty() {
            WorkspaceMode::Calendar
        } else {
            options.initial_mode
        };
        let calendar = CalendarState::new(backend.as_ref());
        let subscriptions = vec![
            cx.observe_window_bounds(window, Self::on_window_bounds_change),
            cx.subscribe_in(&mail.search_input, window, Self::on_search_input_event),
            cx.observe_global_in::<PreferenceStore>(window, Self::on_preferences_change),
            cx.on_app_quit(|this, cx| {
                this.save_window_bounds(cx);
                if let Some(composer) = &this.composer
                    && let Err(err) = composer.read(cx).save_draft(cx)
                {
                    tracing::warn!(error = %err, "failed saving the open draft on quit");
                }
                std::future::ready(())
            }),
        ];
        window.on_window_should_close(cx, |_, cx| {
            cx.hide();
            false
        });
        follow_activation(window, cx);

        let mut workspace = Self {
            backend,
            root_focus: cx.focus_handle(),
            mail_focus: cx.focus_handle(),
            calendar_focus: cx.focus_handle(),
            popover_focus: cx.focus_handle(),
            overlay_focus: cx.focus_handle(),
            mode,
            mode_generation: 0,
            sidebar: PanelState::new(preferences.sidebar_open),
            my_day: PanelState::new(preferences.my_day_open || options.open_my_day),
            density: preferences.density,
            preferred_inbox_filter: preferences.inbox_filter,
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
            composer: None,
            toasts: Vec::new(),
            undo_stack: Vec::new(),
            next_toast_id: 0,
            is_leaving: false,
            pending_messages: VecDeque::new(),
            outbox: OutboxWatch::default(),
            unsaved_bounds: None,
            bounds_save: Task::ready(()),
            subscriptions,
            _background_tasks: Vec::new(),
        };
        workspace.reload_snapshot(cx);
        workspace.spawn_background_tasks(window, cx);
        cx.defer_in(window, move |this, window, cx| {
            this.apply_launch_options(&options, window, cx)
        });
        workspace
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
        if options.open_html_view {
            self.reader.html_view = true;
            self.load_original(cx);
        }
        if options.show_toast {
            self.push_toast("Marked done", ToastTone::Default, true, cx);
        }
        if options.open_composer {
            self.open_composer(ComposeRequest::New, window, cx);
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
                            "The server refused the last change, so it was undone",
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
            let web_view_task = cx.spawn_in(window, async move |this, cx| {
                while let Ok(event) = events.recv().await {
                    let WebViewBridgeEvent::OpenMailto(target) = event else {
                        continue;
                    };
                    let opened = this.update_in(cx, |this, window, cx| {
                        this.open_composer(ComposeRequest::Mailto(target), window, cx)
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

    fn return_to_onboarding(&mut self, window: &mut Window, cx: &mut Context<Self>) {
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
        let is_open = self.sidebar.open;
        Preferences::update(cx, |preferences| preferences.sidebar_open = is_open);
        cx.notify();
    }

    pub(crate) fn toggle_my_day(&mut self, cx: &mut Context<Self>) {
        self.my_day.toggle();
        let is_open = self.my_day.open;
        Preferences::update(cx, |preferences| preferences.my_day_open = is_open);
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
        self.folder_counts = self.backend.folder_counts();
        self.refresh_sync_state();
        self.reload_threads(cx);
        self.refresh_calendar(cx);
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
        Some(RefusedSignIn {
            account_id: account.id,
            email: account.primary_email.clone(),
            reason: reason.clone(),
            needs_google: needs_google(self.backend.account_services(account.id), reason),
        })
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
        self.my_day.open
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

    pub fn composer(&self) -> Option<&Entity<Composer>> {
        self.composer.as_ref()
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
            Some(Overlay::EventEditor(editor)) => return editor.focus_handle(cx),
            Some(Overlay::SnoozeSchedule(schedule)) => return schedule.focus_handle(cx),
            Some(
                Overlay::Snooze(_)
                | Overlay::Menu(_)
                | Overlay::RecurrenceScope(_)
                | Overlay::Confirm(_)
                | Overlay::EventMenu(_),
            ) => return self.popover_focus.clone(),
            None => {}
        }
        if let Some(composer) = &self.composer
            && (self.mode == WorkspaceMode::Mail || composer.read(cx).is_modal())
        {
            return composer.focus_handle(cx);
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
        match self.overlay {
            Some(_) => !self.overlay_focus.contains_focused(window, cx),
            None => {
                let shows_modal_composer = self
                    .composer
                    .as_ref()
                    .is_some_and(|composer| composer.read(cx).is_modal());
                shows_modal_composer && !self.overlay_focus.contains_focused(window, cx)
            }
        }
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
        self.close_overlay_silently();
        self.focus_primary(window, cx);
        cx.notify();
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

    fn open_where_filed(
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

    fn close_overlay_silently(&mut self) {
        self.overlay = None;
        self.calendar.pending_preview = None;
    }

    pub(crate) fn close_overlay(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.close_overlay_silently();
        self.focus_primary(window, cx);
        cx.notify();
    }

    pub(crate) fn open_palette(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let palette = cx.new(|cx| CommandPalette::new(window, cx));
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

    pub(crate) fn open_composer(
        &mut self,
        request: ComposeRequest,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.mail_accounts.is_empty() {
            self.push_toast(
                "Connect a mail account in Settings to send email",
                ToastTone::Default,
                false,
                cx,
            );
            return;
        }
        if !self.close_open_composer(window, cx) {
            return;
        }
        let backend = self.backend.clone();
        let accounts = self.mail_accounts.clone();
        let Some(composer) = Composer::open(backend, accounts, request, window, cx) else {
            return;
        };
        let subscription = cx.subscribe_in(&composer, window, Self::on_composer_event);
        self.subscriptions.push(subscription);
        self.overlay = None;
        self.composer = Some(composer);
        self.focus_primary(window, cx);
        cx.notify();
    }

    fn close_open_composer(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let Some(composer) = self.composer.clone() else {
            return true;
        };
        let closed = composer.update(cx, |composer, cx| composer.close(window, cx));
        if closed {
            self.composer = None;
        }
        closed
    }

    fn on_composer_event(
        &mut self,
        composer: &Entity<Composer>,
        event: &ComposerEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.composer.as_ref() == Some(composer) {
            self.composer = None;
        }
        match event {
            ComposerEvent::Closed { draft_saved } => {
                self.focus_primary(window, cx);
                if *draft_saved {
                    self.push_toast("Draft saved", ToastTone::Default, false, cx);
                    self.reload_snapshot(cx);
                }
            }
            ComposerEvent::Discarded(draft) => {
                self.focus_primary(window, cx);
                if let Some(draft) = draft {
                    self.undo_stack
                        .push(UndoEntry::DiscardedDraft(draft.clone()));
                    self.push_toast("Draft discarded", ToastTone::Default, true, cx);
                }
                self.reload_snapshot(cx);
            }
            ComposerEvent::Sent(receipt) => {
                self.focus_primary(window, cx);
                match receipt.hold_duration_secs {
                    0 => self.push_toast("Sending message", ToastTone::Default, false, cx),
                    seconds => {
                        self.undo_stack
                            .push(UndoEntry::Send(receipt.as_ref().clone()));
                        let message = format!("Sending in {seconds}s");
                        self.push_toast_for(
                            Duration::from_secs(u64::from(seconds)),
                            message,
                            ToastTone::Default,
                            true,
                            cx,
                        );
                    }
                }
                self.reload_snapshot(cx);
            }
        }
        if self.composer.is_none() {
            self.compose_next_external(window, cx);
        }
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

    fn undo_last(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(entry) = self.undo_stack.pop() else {
            self.push_toast("Nothing to undo", ToastTone::Default, false, cx);
            return;
        };
        self.mail.completing.clear();
        let outcome = match entry {
            UndoEntry::Mutation(receipt) => self
                .backend
                .undo_mutation(&receipt)
                .map(|()| format!("Undid: {}", receipt.label))
                .map_err(|err| err.to_string()),
            UndoEntry::Bulk { label, receipts } => {
                let undone: Vec<_> = receipts
                    .iter()
                    .rev()
                    .map(|receipt| self.backend.undo_mutation(receipt))
                    .collect();
                undone
                    .into_iter()
                    .collect::<Result<(), _>>()
                    .map(|()| format!("Undid: {label}"))
                    .map_err(|err| err.to_string())
            }
            UndoEntry::DiscardedDraft(draft) => {
                self.restore_draft(draft, window, cx);
                Ok("Draft restored".to_string())
            }
            UndoEntry::Send(receipt) => match self.backend.cancel_undo_send(receipt.mutation_id) {
                Ok(true) => {
                    self.restore_draft(Box::new(receipt.draft), window, cx);
                    Ok("Send cancelled".to_string())
                }
                Ok(false) => Ok("Too late to cancel, message already sent".to_string()),
                Err(err) => Err(err),
            }
            .map_err(|err| err.to_string()),
            UndoEntry::Calendar { label, receipt } => self
                .backend
                .undo_calendar_change(&receipt)
                .map(|()| format!("Undid: {label}"))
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

    /// Replies are written below their conversation, which only the Mail view shows.
    fn restore_draft(
        &mut self,
        draft: Box<ComposerDraftPayload>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if draft.mode != ComposeMode::New {
            self.set_mode(WorkspaceMode::Mail, window, cx);
        }
        self.open_composer(ComposeRequest::Restore(draft), window, cx);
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
            self.push_toast("Demo mode does not update", ToastTone::Default, false, cx);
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
        match &self.overlay {
            Some(Overlay::EventEditor(editor)) => {
                let editor = editor.clone();
                if !editor.update(cx, |editor, cx| editor.close_popover(cx)) {
                    self.close_overlay(window, cx);
                }
                return;
            }
            Some(Overlay::RecurrenceScope(_)) => {
                self.cancel_scope_prompt(window, cx);
                return;
            }
            Some(_) => {
                self.close_overlay(window, cx);
                return;
            }
            None => {}
        }
        if self.composer.is_some() {
            self.close_open_composer(window, cx);
            self.focus_primary(window, cx);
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
        root.on_action(cx.listener(|this, _: &ComposeNew, window, cx| {
            this.open_composer(ComposeRequest::New, window, cx)
        }))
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
        .on_action(cx.listener(|this, _: &ToggleMyDayDrawer, _, cx| this.toggle_my_day(cx)))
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
        .on_action(cx.listener(|_, _: &CloseWindow, _, cx| cx.hide()))
        .on_action(cx.listener(|_, _: &ZoomWindow, window, _| window.zoom_window()))
        .on_action(cx.listener(|this, _: &NextThread, window, cx| this.select_next(1, window, cx)))
        .on_action(cx.listener(|this, _: &PrevThread, window, cx| this.select_next(-1, window, cx)))
        .on_action(cx.listener(|this, _: &OpenThread, window, cx| this.open_selected(window, cx)))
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
    /// menu, and its key equivalents cannot reach a thread behind a composer or a modal.
    fn register_message_actions(
        &self,
        root: gpui::Stateful<gpui::Div>,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> gpui::Stateful<gpui::Div> {
        let is_writing = self
            .composer
            .as_ref()
            .is_some_and(|composer| composer.read(cx).contains_focus(window, cx))
            || self.mail.search_input.focus_handle(cx).is_focused(window);
        let is_covered = !matches!(self.overlay, None | Some(Overlay::Palette(_)));
        if self.mode != WorkspaceMode::Mail || is_writing || is_covered {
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
        let root = message_action!(root, ToggleOriginalHtml, Self::toggle_html_view);
        let root = message_action!(root, ReplyThread, |this, window, cx| this.open_reply(
            ComposeMode::Reply,
            window,
            cx
        ));
        let root = message_action!(root, ReplyAllThread, |this, window, cx| this.open_reply(
            ComposeMode::ReplyAll,
            window,
            cx
        ));
        message_action!(root, ForwardThread, |this, window, cx| this.open_reply(
            ComposeMode::Forward,
            window,
            cx
        ))
    }

    pub(crate) fn open_reply(
        &mut self,
        mode: ComposeMode,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.open_reply_to(None, mode, window, cx);
    }

    pub(crate) fn open_reply_to(
        &mut self,
        message_id: Option<MessageId>,
        mode: ComposeMode,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.mode != WorkspaceMode::Mail {
            return;
        }
        let Some(detail) = self.mail.detail.clone() else {
            return;
        };
        self.open_composer(
            ComposeRequest::Respond {
                mode,
                thread: Box::new(detail),
                message_id,
            },
            window,
            cx,
        );
    }

    fn render_sign_in_alert(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let refused = self.refused_sign_in.as_ref()?;
        let account_id = refused.account_id;
        let button = if refused.needs_google {
            Button::primary("reconnect-google", "Reconnect Google…").on_click(cx.listener(
                move |this, _: &ClickEvent, _, cx| {
                    show_google_reconnect(this.backend.clone(), account_id, cx)
                },
            ))
        } else {
            Button::primary("update-password", "Update Password…").on_click(cx.listener(
                move |this, _: &ClickEvent, _, cx| {
                    show_account_editor(this.backend.clone(), account_id, cx)
                },
            ))
        };
        let alert = Alert::new(AlertTone::Warn)
            .title(format!("Sign in to {} again", refused.email))
            .description(format!(
                "Syncing stopped: {}.",
                plain_problem(&refused.reason)
            ))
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

    fn render_toasts(&self, cx: &mut Context<Self>) -> AnyElement {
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
        let my_day_content = self.render_my_day(window, cx);
        let sign_in_alert = self.render_sign_in_alert(cx);
        let outbox_strip = self.render_outbox_strip(cx);
        let colors = cx.noon().colors;

        div()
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
            .child(
                div()
                    .h_full()
                    .flex_shrink_0()
                    .when(self.my_day.open, |el| {
                        el.border_l_1().border_color(colors.border)
                    })
                    .child(self.render_panel(
                        "my-day",
                        self.my_day,
                        MY_DAY_WIDTH,
                        my_day_content,
                        cx,
                    )),
            )
            .into_any_element()
    }

    fn render_modal(
        &self,
        id: &'static str,
        dismissible: bool,
        content: impl IntoElement,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        noon::ModalOverlay::new(id)
            .when(dismissible, |overlay| {
                overlay.on_dismiss(cx.listener(|this, click, window, cx| {
                    this.dismiss_from_outside(click, window, cx)
                }))
            })
            .child(
                div()
                    .track_focus(&self.overlay_focus)
                    .w_full()
                    .child(content),
            )
            .into_deferred()
            .into_any_element()
    }

    fn dismiss_from_outside(
        &mut self,
        click: &ClickEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(Overlay::EventEditor(editor)) = &self.overlay
            && editor.read(cx).click_closed_popover(click)
        {
            return;
        }
        self.dismiss(window, cx);
    }

    fn render_overlay(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        match &self.overlay {
            Some(Overlay::Palette(palette)) => {
                Some(self.render_modal("palette-overlay", true, palette.clone(), cx))
            }
            Some(Overlay::FolderPicker(picker)) => {
                Some(self.render_modal("folder-picker-overlay", true, picker.clone(), cx))
            }
            Some(Overlay::Confirm(prompt)) => {
                let prompt = self.render_confirmation(prompt, cx);
                Some(self.render_modal("confirm-overlay", true, prompt, cx))
            }
            Some(Overlay::EventEditor(editor)) => {
                Some(self.render_modal("event-editor-overlay", true, editor.clone(), cx))
            }
            Some(Overlay::RecurrenceScope(prompt)) => {
                let prompt = self.render_scope_prompt(prompt, cx);
                Some(self.render_modal("recurrence-scope-overlay", true, prompt, cx))
            }
            Some(Overlay::EventMenu(menu)) => Some(self.render_event_menu(menu, cx)),
            Some(Overlay::Snooze(_)) => Some(self.render_snooze_picker(window, cx)),
            Some(Overlay::SnoozeSchedule(schedule)) => {
                Some(self.render_modal("snooze-schedule-overlay", true, schedule.clone(), cx))
            }
            Some(Overlay::Menu(_)) => self.render_menu_overlay(cx),
            None => {
                let composer = self
                    .composer
                    .clone()
                    .filter(|composer| composer.read(cx).is_modal())?;
                Some(self.render_modal("composer-overlay", false, composer, cx))
            }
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
        self.register_message_actions(root, window, cx)
    }
}
