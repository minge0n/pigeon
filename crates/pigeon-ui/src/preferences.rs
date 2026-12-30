use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs::OpenOptions;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use chrono::{DateTime, NaiveDate, Utc, Weekday};
use gpui::{App, BorrowAppContext, Global};
use noon::{DarkStyle, ThemePreference};
use pigeon_core::markdown_mime::ComposeMode;
use pigeon_core::model::{
    Account, AccountId, CalendarId, DEFAULT_RECENT_FULL_BODY_COUNT, InboxFilterMode,
    SignatureTemplate, WorkSchedule,
};
use pigeon_updater::UpdateChannel;
use serde::{Deserialize, Deserializer, Serialize};

use crate::actions::rebind_keys;
use crate::event_reminders::EventReminders;
use crate::platform_text::HAS_SYSTEM_NOTIFICATIONS;
use crate::theme::apply_theme_preference;
use crate::thread_list::ThreadListDensity;
use crate::webview::supports_embedded_webview;
use crate::windows::SavedWindowBounds;

pub const PREFERENCES_FILE_NAME: &str = "preferences.json";
/// How long a message can wait after Send, in seconds. Zero sends it at once.
pub const UNDO_SEND_DELAYS_SECS: [u16; 5] = [0, 5, 10, 20, 30];
/// How long before its start an event without alarms of its own can remind, in minutes. `None`
/// gives no reminder.
pub const DEFAULT_REMINDER_CHOICES_MINS: [Option<u16>; 7] = [
    None,
    Some(0),
    Some(5),
    Some(10),
    Some(15),
    Some(30),
    Some(60),
];
/// How many of the newest messages each account can download ahead.
pub const RECENT_BODY_COUNTS: [u32; 5] = [50, 100, 250, 500, 1000];
pub const EVENT_DURATIONS_MINS: [u16; 4] = [15, 30, 45, 60];
/// The one notification switch of versions before the mail and calendar switches.
const LEGACY_NOTIFICATIONS_KEY: &str = "enable_notifications";

/// How a message opens when it brings its own design.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MessageView {
    /// The text and pictures in the styles of Pigeon.
    Clean,
    #[default]
    OriginalHtml,
}

/// When an open conversation counts as read.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MarkAsRead {
    #[default]
    WhenOpened,
    AfterTwoSeconds,
    Manually,
}

/// What opens after the open conversation left the list.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AfterFiling {
    #[default]
    NextConversation,
    PreviousConversation,
    ReturnToList,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NotificationClick {
    #[default]
    ViewerWindow,
    MainWindow,
}

/// Where notifications appear. macOS keeps its own banners in the top right corner, and Windows only
/// has the toasts of Pigeon. Linux starts with those of the system, because no window can pick its
/// place on Wayland, and one that opens can take the keyboard.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NotificationStyle {
    /// A toast of Pigeon in the bottom right corner of the screen.
    #[cfg_attr(not(target_os = "linux"), default)]
    Toast,
    #[cfg_attr(target_os = "linux", default)]
    NotificationCenter,
    Both,
}

impl NotificationStyle {
    pub(crate) fn shows_toast(self) -> bool {
        self != Self::NotificationCenter || !HAS_SYSTEM_NOTIFICATIONS
    }

    pub(crate) fn uses_notification_center(self) -> bool {
        self != Self::Toast
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WeekStart {
    Sunday,
    #[default]
    Monday,
}

impl WeekStart {
    pub fn weekday(self) -> Weekday {
        match self {
            Self::Sunday => Weekday::Sun,
            Self::Monday => Weekday::Mon,
        }
    }

    /// The first day of the week that holds `date`.
    pub fn first_day(self, date: NaiveDate) -> NaiveDate {
        date.week(self.weekday()).first_day()
    }
}

/// What the app remembers between launches when it has a data directory.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Preferences {
    pub appearance: ThemePreference,
    /// The dark theme for a dark macOS, and the one that the appearance switch goes back to.
    pub dark_style: DarkStyle,
    pub density: ThreadListDensity,
    /// In logical pixels. `None` takes the width that fits the density.
    pub thread_list_width: Option<f32>,
    /// In logical pixels, for My Day and AI Chat. `None` takes the default width of each.
    pub right_rail_width: Option<f32>,
    pub inbox_filter: InboxFilterMode,
    pub sidebar_open: bool,
    pub my_day_open: bool,
    pub show_dock_badge: bool,
    /// New mail in the inbox, and snoozed mail that comes back.
    pub enable_mail_notifications: bool,
    /// Every calendar reminder, also the alarms that events bring themselves.
    pub enable_calendar_notifications: bool,
    pub default_reminder_mins: Option<u16>,
    pub event_reminders: EventReminders,
    pub play_notification_sound: bool,
    /// The last calendar reminder that was shown, so that a restart does not repeat it.
    pub last_reminder_at: Option<DateTime<Utc>>,
    pub undo_send_delay_secs: u16,
    /// `None` until the user picks one. The build then follows the channel it came from.
    pub update_channel: Option<UpdateChannel>,
    /// The sidebar folders whose children are hidden.
    pub closed_folders: BTreeSet<String>,
    pub main_window: Option<SavedWindowBounds>,
    pub account_signatures: HashMap<AccountId, String>,
    pub signature_templates: Vec<SignatureTemplate>,
    pub work_schedule: WorkSchedule,
    pub week_start: WeekStart,
    pub always_load_remote_images: bool,
    pub strip_link_tracking: bool,
    /// Earlier versions saved `message_view` with every other change, so a file that has it does
    /// not tell whether anyone chose it. Under its own name only a real choice counts.
    #[serde(rename = "open_messages_as")]
    pub message_view: MessageView,
    pub recent_full_body_count: u32,
    pub mark_as_read: MarkAsRead,
    pub after_filing: AfterFiling,
    /// Whether a reply comes from the account that got the message, whatever the default sender is.
    pub reply_from_receiving_account: bool,
    /// `None` writes from the first account.
    pub default_sender: Option<AccountId>,
    /// `None` takes the primary calendar.
    pub default_calendar: Option<CalendarId>,
    pub default_event_mins: u16,
    pub notification_click: NotificationClick,
    pub notification_style: NotificationStyle,
    /// The keys that the user chose, by the ID of the shortcut. An empty text is a shortcut without
    /// a key.
    #[serde(
        skip_serializing_if = "BTreeMap::is_empty",
        deserialize_with = "readable_shortcuts"
    )]
    pub custom_shortcuts: BTreeMap<String, String>,
}

/// One damaged shortcut must not cost the user every other preference.
fn readable_shortcuts<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<BTreeMap<String, String>, D::Error> {
    let saved = serde_json::Value::deserialize(deserializer)?;
    let entries = saved.as_object().into_iter().flatten();
    Ok(entries
        .filter_map(|(id, keys)| Some((id.clone(), keys.as_str()?.to_string())))
        .collect())
}

impl Default for Preferences {
    fn default() -> Self {
        Self {
            appearance: ThemePreference::default(),
            dark_style: DarkStyle::default(),
            density: ThreadListDensity::default(),
            thread_list_width: None,
            right_rail_width: None,
            inbox_filter: InboxFilterMode::default(),
            sidebar_open: true,
            my_day_open: false,
            show_dock_badge: true,
            enable_mail_notifications: true,
            enable_calendar_notifications: true,
            default_reminder_mins: Some(10),
            event_reminders: EventReminders::default(),
            play_notification_sound: true,
            last_reminder_at: None,
            undo_send_delay_secs: 10,
            update_channel: None,
            closed_folders: BTreeSet::new(),
            main_window: None,
            account_signatures: HashMap::new(),
            signature_templates: Vec::new(),
            work_schedule: WorkSchedule::default(),
            week_start: WeekStart::default(),
            always_load_remote_images: false,
            strip_link_tracking: true,
            message_view: MessageView::default(),
            recent_full_body_count: DEFAULT_RECENT_FULL_BODY_COUNT,
            mark_as_read: MarkAsRead::default(),
            after_filing: AfterFiling::default(),
            reply_from_receiving_account: true,
            default_sender: None,
            default_calendar: None,
            default_event_mins: 60,
            notification_click: NotificationClick::default(),
            notification_style: NotificationStyle::default(),
            custom_shortcuts: BTreeMap::new(),
        }
    }
}

/// `current` differs from `saved` only while a launch flag overrides a choice for this run.
#[derive(Debug, Default)]
pub struct PreferenceStore {
    current: Preferences,
    saved: Preferences,
    file: Option<PathBuf>,
}

impl Global for PreferenceStore {}

fn read_preferences(file: &Path) -> io::Result<Preferences> {
    match std::fs::read(file) {
        Ok(bytes) => parse_preferences(&bytes).map_err(io::Error::other),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(Preferences::default()),
        Err(err) => Err(err),
    }
}

/// A file from before the mail and calendar switches carries its one choice over to both.
fn parse_preferences(json: &[u8]) -> serde_json::Result<Preferences> {
    let saved: serde_json::Value = serde_json::from_slice(json)?;
    let legacy = saved
        .get(LEGACY_NOTIFICATIONS_KEY)
        .and_then(serde_json::Value::as_bool);
    let has_mail_switch = saved.get("enable_mail_notifications").is_some();
    let has_calendar_switch = saved.get("enable_calendar_notifications").is_some();

    let mut preferences: Preferences = serde_json::from_value(saved)?;
    if let Some(enabled) = legacy {
        if !has_mail_switch {
            preferences.enable_mail_notifications = enabled;
        }
        if !has_calendar_switch {
            preferences.enable_calendar_notifications = enabled;
        }
    }
    preferences.work_schedule.normalize();
    Ok(preferences)
}

fn open_private_file(path: &Path) -> io::Result<std::fs::File> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    options.open(path)
}

fn write_preferences(file: &Path, preferences: &Preferences) -> io::Result<()> {
    if let Some(parent) = file.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let draft = file.with_extension("json.tmp");
    match std::fs::remove_file(&draft) {
        Err(err) if err.kind() != io::ErrorKind::NotFound => return Err(err),
        _ => {}
    }
    open_private_file(&draft)?.write_all(&serde_json::to_vec_pretty(preferences)?)?;
    std::fs::rename(&draft, file)
}

impl Preferences {
    /// Whether HTML mail opens in the design of its sender, which needs a web view.
    pub(crate) fn opens_original_html(&self) -> bool {
        supports_embedded_webview() && self.message_view == MessageView::OriginalHtml
    }

    pub fn init(cx: &mut App) {
        cx.set_global(PreferenceStore::default());
    }

    /// Reads saved preferences and keeps later changes in the same file. A file that cannot be
    /// read is moved aside, because the next change would replace it.
    pub fn load_from(data_dir: PathBuf, cx: &mut App) {
        let file = data_dir.join(PREFERENCES_FILE_NAME);
        let saved = read_preferences(&file).unwrap_or_else(|err| {
            let unreadable = file.with_extension("unreadable.json");
            tracing::warn!(error = %err, kept_at = %unreadable.display(), "ignoring unreadable preferences");
            if let Err(err) = std::fs::rename(&file, &unreadable) {
                tracing::warn!(error = %err, "could not keep the unreadable preferences");
            }
            Self::default()
        });
        let (appearance, dark_style) = (saved.appearance, saved.dark_style);
        cx.set_global(PreferenceStore {
            current: saved.clone(),
            saved,
            file: Some(file),
        });
        apply_theme_preference(appearance, dark_style, cx);
        rebind_keys(cx);
    }

    /// Goes back to the defaults and deletes the saved file.
    pub fn reset(cx: &mut App) {
        cx.update_global::<PreferenceStore, _>(|store, _| {
            store.current = Self::default();
            store.saved = Self::default();
            if let Some(file) = &store.file
                && let Err(err) = std::fs::remove_file(file)
                && err.kind() != io::ErrorKind::NotFound
            {
                tracing::error!(error = %err, "could not delete the saved preferences");
            }
        });
        Self::apply_appearance(cx);
        rebind_keys(cx);
    }

    fn apply_appearance(cx: &mut App) {
        let current = Self::global(cx);
        let (appearance, dark_style) = (current.appearance, current.dark_style);
        apply_theme_preference(appearance, dark_style, cx);
    }

    /// A dark theme that is picked by name is also the one to use for a dark macOS.
    pub fn choose_appearance(&mut self, appearance: ThemePreference) {
        self.appearance = appearance;
        if let Some(dark_style) = appearance.dark_style() {
            self.dark_style = dark_style;
        }
    }

    pub fn global(cx: &App) -> &Self {
        &cx.global::<PreferenceStore>().current
    }

    pub fn get(cx: &App) -> Self {
        Self::global(cx).clone()
    }

    /// The text to add below a new message from this account.
    pub fn signature_for(&self, account_id: AccountId) -> Option<&str> {
        self.account_signatures
            .get(&account_id)
            .map(|signature| signature.trim_end())
            .filter(|signature| !signature.is_empty())
    }

    /// Resolves the effective signature template for `account` and `mode`, falling back to any
    /// legacy plain-text signature saved in `account_signatures`.
    pub fn resolve_signature_for(
        &self,
        account: &Account,
        mode: ComposeMode,
    ) -> Option<SignatureTemplate> {
        let preferred_id = match mode {
            ComposeMode::New => account.settings.default_new_signature_id.as_deref(),
            ComposeMode::Reply | ComposeMode::ReplyAll | ComposeMode::Forward => {
                account.settings.default_reply_signature_id.as_deref()
            }
        };
        if let Some(id) = preferred_id.map(str::trim).filter(|id| !id.is_empty())
            && let Some(template) = self
                .signature_templates
                .iter()
                .find(|template| template.id == id && !template.is_empty())
        {
            return Some(template.clone());
        }
        self.signature_for(account.id)
            .map(|legacy| SignatureTemplate {
                id: format!("legacy-{}", account.id),
                name: "Default".to_string(),
                body: legacy.to_string(),
                is_html: false,
            })
    }

    pub fn upsert_signature_template(&mut self, template: SignatureTemplate) -> SignatureTemplate {
        let normalized = template.normalized();
        if let Some(existing) = self
            .signature_templates
            .iter_mut()
            .find(|item| item.id == normalized.id)
        {
            *existing = normalized.clone();
        } else {
            self.signature_templates.push(normalized.clone());
        }
        normalized
    }

    pub fn delete_signature_template(&mut self, template_id: &str) -> bool {
        let before = self.signature_templates.len();
        self.signature_templates
            .retain(|template| template.id != template_id);
        self.signature_templates.len() != before
    }

    /// Changes preferences for this run only, as launch flags do.
    pub fn override_for_session(cx: &mut App, change: impl FnOnce(&mut Self)) {
        cx.update_global::<PreferenceStore, _>(|store, _| {
            change(&mut store.current);
            store.current.work_schedule.normalize();
        });
        Self::apply_appearance(cx);
    }

    /// Runs `change` on the current and the saved preferences, so an override from a launch flag
    /// never reaches the file.
    pub fn update(cx: &mut App, change: impl Fn(&mut Self)) {
        let store = cx.global::<PreferenceStore>();
        let (mut current, mut saved) = (store.current.clone(), store.saved.clone());
        change(&mut current);
        current.work_schedule.normalize();
        change(&mut saved);
        saved.work_schedule.normalize();
        let is_new_appearance = current.appearance != store.current.appearance
            || current.dark_style != store.current.dark_style;
        let has_new_shortcuts = current.custom_shortcuts != store.current.custom_shortcuts;
        let needs_write = saved != store.saved;
        if current == store.current && !needs_write {
            return;
        }

        cx.update_global::<PreferenceStore, _>(|store, _| {
            store.current = current;
            store.saved = saved;
            if needs_write
                && let Some(file) = &store.file
                && let Err(err) = write_preferences(file, &store.saved)
            {
                tracing::error!(error = %err, file = %file.display(), "could not save preferences");
            }
        });
        if is_new_appearance {
            Self::apply_appearance(cx);
        }
        if has_new_shortcuts {
            rebind_keys(cx);
        }
    }
}
