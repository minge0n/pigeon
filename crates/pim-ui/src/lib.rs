#![deny(unsafe_code)]

mod account_settings;
pub mod account_setup;
pub mod actions;
pub mod alert_window;
pub mod attachment_files;
pub mod bridge;
pub mod calendar;
mod calendar_change;
mod calendar_drag;
pub mod calendar_editor;
mod calendar_layout;
mod calendar_menu;
pub mod calendar_recurrence;
pub mod calendar_series;
pub mod chrome;
pub mod composer;
mod composer_autosave;
mod composer_draft;
pub mod composer_format;
mod composer_view;
pub mod env_file;
pub mod external_urls;
mod folder_actions;
pub mod folder_picker;
mod folder_tree;
mod google_sign_in;
mod invite_card;
pub mod lifecycle;
pub mod mail_provider;
pub mod multiline_input;
pub mod my_day;
pub mod notifications;
pub mod onboarding;
mod outbox_status;
pub mod palette;
pub mod preferences;
pub mod reader;
mod reader_body;
mod reader_files;
mod reader_images;
mod reader_menus;
mod reader_original;
mod reader_selection;
pub mod recipient_field;
pub mod reminders;
pub mod settings;
mod sidebar;
pub mod snooze;
pub mod snooze_schedule;
pub mod sqlite_backend;
mod sync_problem;
mod text_editing;
pub mod text_input;
pub mod theme;
pub mod thread_list;
pub mod thread_list_selection;
mod thread_list_triage;
mod thread_pages;
pub mod updater_ui;
pub mod webview;
pub mod windows;
pub mod workspace;
pub mod workspace_menu;

use gpui::App;

pub use account_setup::{
    AccountField, AccountSetup, AccountSetupEvent, SetupStep, validate_account_servers,
    validate_imap_caldav_request,
};
pub use actions::{app_menus, bind_keys, register_app_actions, register_app_menus};
pub use bridge::{
    AccountServers, AccountServiceStatus, AccountSyncDetails, AccountVerificationError,
    BackendError, BridgeError, CalendarConflictVm, CalendarEventCardVm, CalendarEventUpsertRequest,
    CalendarRsvpAction, ComposerDraftPayload, ConnectionProbe, ConnectionVerifier,
    CorrelatedInviteVm, DraftSavedReceipt, GoogleCalendarOAuthOutcome, GoogleCalendarOAuthRequest,
    GoogleCalendarOAuthSession, ImapCalDavAccountRequest, ImapCalDavRegistrationHook,
    InMemoryDemoBackend, InviteRsvpAction, MailUiBackend, MailboxScope, MessageDetail,
    QuickLookHost, QuickLookPresenter, SearchChip, SendQueuedReceipt, StagedAttachmentPreview,
    ThreadDetail, ThreadListQuery, TokioBridge, TokioRuntime, UndoAction, UndoReceipt,
    simulate_sign_in, spawn_dirty_event_listener,
};
pub use calendar_series::{CalendarEventRef, CalendarUndoReceipt};
pub use env_file::PigeonEnv;
pub use mail_provider::{AddressDomain, MailProvider};
pub use notifications::{
    DesktopNotification, MailNotificationCandidate, NotificationCoordinator, NotificationHost,
    NotificationManager, NotificationSink,
};
pub use onboarding::OnboardingWindow;
pub use pim_core::model::GoogleSignInServices;
pub use preferences::{PreferenceStore, Preferences};
pub use settings::{SettingsTab, SettingsWindow};
pub use sqlite_backend::SqliteMailUiBackend;
pub use text_input::{TextInput, TextInputEvent};
pub use theme::{ThemeColors, ThemeMode};
pub use thread_list::{
    MailFolder, THREAD_ROW_HEIGHT_COMPACT_PX, THREAD_ROW_HEIGHT_ULTRA_DENSE_PX, ThreadListDensity,
    ThreadRowVm,
};
pub use windows::{
    BackgroundQa, SavedWindowBounds, activate_app, open_launch_window, open_main_window,
    show_account_editor, show_add_account, show_main_window, show_settings,
};
pub use workspace::{PigeonWorkspace, WorkspaceMode};

#[derive(Debug, Clone, Default)]
pub struct LaunchOptions {
    pub initial_mode: WorkspaceMode,
    pub force_onboarding: bool,
    pub open_settings: Option<SettingsTab>,
    pub open_composer: bool,
    pub open_palette: bool,
    pub open_my_day: bool,
    pub select_invite: bool,
    pub open_html_view: bool,
    pub show_toast: bool,
}

pub fn register_ui(cx: &mut App) -> Result<(), BridgeError> {
    noon::NoonTheme::init(cx);
    Preferences::init(cx);
    TokioRuntime::init(cx)?;
    bind_keys(cx);
    register_app_actions(cx);
    register_app_menus(cx);
    Ok(())
}
