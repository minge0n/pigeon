use std::collections::{BTreeSet, HashMap};
use std::fs::OpenOptions;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};
use gpui::{App, BorrowAppContext, Global};
use noon::ThemePreference;
use pim_core::model::{AccountId, InboxFilterMode};
use pim_updater::UpdateChannel;
use serde::{Deserialize, Serialize};

use crate::theme::apply_theme_preference;
use crate::thread_list::ThreadListDensity;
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
/// The one notification switch of versions before the mail and calendar switches.
const LEGACY_NOTIFICATIONS_KEY: &str = "enable_notifications";

/// What the app remembers between launches when it has a data directory.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Preferences {
    pub appearance: ThemePreference,
    pub density: ThreadListDensity,
    pub inbox_filter: InboxFilterMode,
    pub sidebar_open: bool,
    pub my_day_open: bool,
    pub show_dock_badge: bool,
    /// New mail in the inbox, and snoozed mail that comes back.
    pub enable_mail_notifications: bool,
    /// Every calendar reminder, also the alarms that events bring themselves.
    pub enable_calendar_notifications: bool,
    pub default_reminder_mins: Option<u16>,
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
}

impl Default for Preferences {
    fn default() -> Self {
        Self {
            appearance: ThemePreference::default(),
            density: ThreadListDensity::default(),
            inbox_filter: InboxFilterMode::default(),
            sidebar_open: true,
            my_day_open: false,
            show_dock_badge: true,
            enable_mail_notifications: true,
            enable_calendar_notifications: true,
            default_reminder_mins: Some(10),
            play_notification_sound: true,
            last_reminder_at: None,
            undo_send_delay_secs: 10,
            update_channel: None,
            closed_folders: BTreeSet::new(),
            main_window: None,
            account_signatures: HashMap::new(),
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
        let appearance = saved.appearance;
        cx.set_global(PreferenceStore {
            current: saved.clone(),
            saved,
            file: Some(file),
        });
        apply_theme_preference(appearance, cx);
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

    /// Changes preferences for this run only, as launch flags do.
    pub fn override_for_session(cx: &mut App, change: impl FnOnce(&mut Self)) {
        cx.update_global::<PreferenceStore, _>(|store, _| change(&mut store.current));
        apply_theme_preference(Self::global(cx).appearance, cx);
    }

    /// Runs `change` on the current and the saved preferences, so an override from a launch flag
    /// never reaches the file.
    pub fn update(cx: &mut App, change: impl Fn(&mut Self)) {
        let store = cx.global::<PreferenceStore>();
        let (mut current, mut saved) = (store.current.clone(), store.saved.clone());
        change(&mut current);
        change(&mut saved);
        let is_new_appearance = current.appearance != store.current.appearance;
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
            apply_theme_preference(Self::global(cx).appearance, cx);
        }
    }
}
