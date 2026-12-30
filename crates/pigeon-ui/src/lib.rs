#![deny(unsafe_code)]

mod account_card;
mod account_identity;
mod account_settings;
pub mod account_setup;
pub mod actions;
pub mod advanced_settings;
pub mod ai;
pub mod ai_chat;
mod ai_chat_history;
mod ai_chat_images;
mod ai_chat_link;
mod ai_chat_mentions;
mod ai_chat_view;
mod ai_proposals;
mod ai_provider_settings;
mod ai_search;
mod ai_settings;
pub mod alert_window;
pub mod attachment_files;
pub mod bridge;
pub mod calendar;
mod calendar_change;
mod calendar_day_list;
mod calendar_drag;
pub mod calendar_editor;
mod calendar_event_row;
mod calendar_lanes;
mod calendar_layout;
mod calendar_menu;
mod calendar_month;
pub mod calendar_recurrence;
pub mod calendar_series;
mod calendar_settings;
mod calendar_split;
mod calendar_week;
pub mod chrome;
pub mod composer;
mod composer_assist;
mod composer_autosave;
mod composer_draft;
pub mod composer_format;
mod composer_view;
pub mod composer_window;
mod conversation_attachments;
pub mod conversation_page;
mod conversation_summary;
mod dark_rules;
mod developer_settings;
pub mod env_file;
mod event_details;
pub mod event_editor_window;
mod event_popover;
pub mod event_prefill;
pub mod event_reminders;
mod event_scope;
pub mod event_viewer;
pub mod external_urls;
mod folder_actions;
pub mod folder_picker;
mod folder_tree;
mod google_sign_in;
mod invite_card;
pub mod lifecycle;
pub mod link_tracking;
mod local_time;
pub mod mail_provider;
mod mail_settings;
mod microsoft_sign_in;
mod mini_calendar;
pub mod multiline_input;
pub mod my_day;
pub mod notification_toast;
pub mod notifications;
pub mod onboarding;
mod outbox_status;
pub mod palette;
mod pane_divider;
mod platform_text;
pub mod preferences;
mod privacy_settings;
pub mod reader;
mod reader_attachments;
mod reader_body;
mod reader_files;
mod reader_image_decode;
mod reader_images;
mod reader_menus;
mod reader_original;
mod reader_selection;
mod reader_table;
pub mod recipient_field;
pub mod recovery_window;
mod release_notes;
pub mod reminders;
mod remote_sources;
mod right_rail;
mod rsvp;
mod secondary_windows;
pub mod select;
pub mod settings;
mod settings_sidebar;
mod shortcut_settings;
mod shortcuts;
mod sidebar;
mod signature_settings;
mod signatures;
pub mod snooze;
pub mod snooze_schedule;
pub mod sqlite_backend;
mod sync_problem;
mod text_editing;
pub mod text_input;
pub mod theme;
mod thread_link;
pub mod thread_list;
mod thread_list_exit;
mod thread_list_messages;
pub mod thread_list_selection;
mod thread_list_triage;
mod thread_list_width;
mod thread_pages;
pub mod thread_viewer;
pub mod update_window;
pub mod updater_ui;
mod visit;
pub mod webview;
mod window_frame;
pub mod windows;
mod work_schedule_settings;
pub mod workspace;
pub mod workspace_menu;

use gpui::App;

pub use account_setup::{
    AccountField, AccountSetup, AccountSetupEvent, SetupStep, validate_account_servers,
    validate_imap_caldav_request,
};
pub use actions::{MenuState, app_menus, bind_keys, register_app_actions, register_app_menus};
pub use advanced_settings::AdvancedSettings;
pub use ai_chat_images::PendingChatImage;
pub use bridge::{
    AccountServers, AccountServiceStatus, AccountSyncDetails, AccountTransportDiagnostic,
    AccountVerificationError, BackendError, BridgeError, CalendarConflictVm, CalendarEventCardVm,
    CalendarEventUpsertRequest, CalendarRsvpAction, ComposerDraftPayload, ConnectionProbe,
    ConnectionVerifier, CorrelatedInviteVm, DeveloperDiagnostics, DraftSavedReceipt,
    GoogleCalendarOAuthOutcome, GoogleCalendarOAuthRequest, GoogleCalendarOAuthSession,
    ImapCalDavAccountRequest, ImapCalDavRegistrationHook, InMemoryDemoBackend, InviteRsvpAction,
    MailUiBackend, MailboxScope, MessageDetail, MessageSummary, MicrosoftOAuthOutcome,
    MicrosoftOAuthRequest, MicrosoftOAuthSession, OAuthProviderKind, QuickLookHost,
    QuickLookPresenter, SearchChip, SendQueuedReceipt, StagedAttachmentPreview, ThreadDetail,
    ThreadListQuery, TokioBridge, TokioRuntime, UndoAction, UndoReceipt, default_is_alpha_build,
    simulate_sign_in, spawn_dirty_event_listener,
};
pub use calendar_series::{CalendarEventRef, CalendarUndoReceipt};
pub use composer_window::ComposerWindow;
pub use env_file::{
    EnvValueSource, ManagedEnvEntry, ManagedEnvError, ManagedEnvKey, ManagedEnvValueKind,
    PigeonEnv, update_managed_dotenv_file,
};
pub use event_details::EventDetails;
pub use event_editor_window::EventEditorWindow;
pub use event_reminders::{EventReminders, ReminderChoice};
pub use event_viewer::EventViewerWindow;
pub use mail_provider::{AddressDomain, MailProvider};
pub use notification_toast::NotificationToast;
pub use notifications::{
    DesktopNotification, MailNotificationCandidate, NotificationCoordinator, NotificationHost,
    NotificationManager, NotificationSink,
};
pub use onboarding::OnboardingWindow;
pub use pigeon_core::model::{
    DEFAULT_RECENT_FULL_BODY_COUNT, GoogleSignInServices, PushTransportMode, SignatureTemplate,
    WorkSchedule,
};
pub use preferences::{
    AfterFiling, MarkAsRead, MessageView, NotificationClick, NotificationStyle, PreferenceStore,
    Preferences, WeekStart,
};
pub use recovery_window::{RecoveryWindow, StartupFailure};
pub use settings::{SettingsTab, SettingsWindow};
pub use sqlite_backend::SqliteMailUiBackend;
pub use text_input::{TextInput, TextInputEvent};
pub use theme::{ThemeColors, ThemeMode};
pub use thread_list::{
    MailFolder, THREAD_ROW_HEIGHT_COMPACT_PX, THREAD_ROW_HEIGHT_ULTRA_DENSE_PX, ThreadListDensity,
    ThreadRowVm,
};
pub use thread_viewer::ThreadViewerWindow;
pub use update_window::UpdateWindow;
pub use visit::{CameFrom, Desktop, DesktopHost, reopen_main_window};
pub use windows::{
    BackgroundQa, SavedWindowBounds, ScreenshotQa, activate_app, open_launch_window,
    open_main_window, show_account_editor, show_add_account, show_main_window, show_settings,
};
pub use workspace::{PigeonWorkspace, WorkspaceMode};

#[derive(Debug, Clone, Default)]
pub struct LaunchOptions {
    pub initial_mode: WorkspaceMode,
    pub force_onboarding: bool,
    pub open_settings: Option<SettingsTab>,
    pub force_settings_on_startup_failure: bool,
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
    lifecycle::quit_after_last_window(cx);
    Ok(())
}
