use std::collections::BTreeMap;
use std::fmt;
use std::str::FromStr;

use chrono::{DateTime, Datelike, Days, NaiveDate, Utc, Weekday};
use serde::{Deserialize, Serialize};
use unicode_normalization::UnicodeNormalization;
use uuid::Uuid;

use crate::error::PimCoreError;

macro_rules! define_uuid_id {
    ($name:ident, $label:literal) => {
        #[derive(
            Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
        )]
        #[serde(transparent)]
        pub struct $name(pub Uuid);

        impl $name {
            pub fn new_v7() -> Self {
                Self(Uuid::now_v7())
            }

            pub fn from_uuid(uuid: Uuid) -> Self {
                Self(uuid)
            }

            pub fn as_uuid(&self) -> Uuid {
                self.0
            }
        }

        impl From<Uuid> for $name {
            fn from(value: Uuid) -> Self {
                Self(value)
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                self.0.fmt(f)
            }
        }

        impl FromStr for $name {
            type Err = PimCoreError;

            fn from_str(s: &str) -> Result<Self, Self::Err> {
                Uuid::parse_str(s)
                    .map(Self)
                    .map_err(|_| PimCoreError::InvalidId {
                        kind: $label,
                        value: s.to_string(),
                    })
            }
        }
    };
}

define_uuid_id!(AccountId, "account");
define_uuid_id!(CollectionId, "collection");
define_uuid_id!(ThreadId, "thread");
define_uuid_id!(MessageId, "message");
define_uuid_id!(AttachmentId, "attachment");
define_uuid_id!(CalendarId, "calendar");
define_uuid_id!(EventId, "event");
define_uuid_id!(MutationId, "mutation");

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderKind {
    ImapSmtpCalDav,
    GoogleApi,
    MicrosoftGraph,
}

impl ProviderKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ImapSmtpCalDav => "imap_smtp_caldav",
            Self::GoogleApi => "google_api",
            Self::MicrosoftGraph => "microsoft_graph",
        }
    }
}

impl FromStr for ProviderKind {
    type Err = PimCoreError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "imap_smtp_caldav" => Ok(Self::ImapSmtpCalDav),
            "google_api" => Ok(Self::GoogleApi),
            "microsoft_graph" => Ok(Self::MicrosoftGraph),
            other => Err(PimCoreError::InvalidEnumValue {
                kind: "provider",
                value: other.to_string(),
            }),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AutoSaveSentBehavior {
    #[default]
    Unknown,
    KnownAutoSaves,
    KnownRequiresAppend,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderCapabilities {
    pub provider_kind: ProviderKind,
    pub supports_multi_membership: bool,
    pub supports_server_thread_id: bool,
    pub supports_native_query_syntax: bool,
    pub supports_push_idle: bool,
    pub supports_qresync: bool,
    pub supports_condstore: bool,
    pub supports_uid_move: bool,
    pub supports_append_uid: bool,
    pub smtp_auto_saves_to_sent: AutoSaveSentBehavior,
    pub max_concurrent_connections: u8,
}

impl ProviderCapabilities {
    pub fn imap_smtp_default() -> Self {
        Self {
            provider_kind: ProviderKind::ImapSmtpCalDav,
            supports_multi_membership: false,
            supports_server_thread_id: false,
            supports_native_query_syntax: false,
            supports_push_idle: false,
            supports_qresync: false,
            supports_condstore: false,
            supports_uid_move: false,
            supports_append_uid: false,
            smtp_auto_saves_to_sent: AutoSaveSentBehavior::Unknown,
            max_concurrent_connections: 2,
        }
    }

    pub fn google_api_default() -> Self {
        Self {
            provider_kind: ProviderKind::GoogleApi,
            supports_multi_membership: true,
            supports_server_thread_id: true,
            supports_native_query_syntax: true,
            supports_push_idle: false,
            supports_qresync: false,
            supports_condstore: false,
            supports_uid_move: false,
            supports_append_uid: false,
            smtp_auto_saves_to_sent: AutoSaveSentBehavior::KnownAutoSaves,
            max_concurrent_connections: 8,
        }
    }

    pub fn microsoft_graph_default() -> Self {
        Self {
            provider_kind: ProviderKind::MicrosoftGraph,
            supports_multi_membership: false,
            supports_server_thread_id: true,
            supports_native_query_syntax: true,
            supports_push_idle: false,
            supports_qresync: false,
            supports_condstore: false,
            supports_uid_move: false,
            supports_append_uid: false,
            smtp_auto_saves_to_sent: AutoSaveSentBehavior::KnownAutoSaves,
            max_concurrent_connections: 4,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CalendarCapabilities {
    pub supports_sync_token: bool,
    pub supports_caldav_auto_schedule: bool,
}

impl CalendarCapabilities {
    pub fn caldav_default() -> Self {
        Self {
            supports_sync_token: false,
            supports_caldav_auto_schedule: false,
        }
    }

    pub fn google_api_default() -> Self {
        Self {
            supports_sync_token: true,
            supports_caldav_auto_schedule: true,
        }
    }

    pub fn microsoft_graph_default() -> Self {
        Self {
            supports_sync_token: true,
            supports_caldav_auto_schedule: true,
        }
    }
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct GoogleSignInServices {
    pub mail: bool,
    pub calendar: bool,
}

impl GoogleSignInServices {
    pub const ALL: Self = Self {
        mail: true,
        calendar: true,
    };
    pub const MAIL_ONLY: Self = Self {
        mail: true,
        calendar: false,
    };
    pub const CALENDAR_ONLY: Self = Self {
        mail: false,
        calendar: true,
    };

    pub fn is_empty(self) -> bool {
        !self.mail && !self.calendar
    }
}

impl Default for GoogleSignInServices {
    fn default() -> Self {
        Self::ALL
    }
}

pub const DEFAULT_RECENT_FULL_BODY_COUNT: u32 = 100;

fn default_recent_full_body_count() -> u32 {
    DEFAULT_RECENT_FULL_BODY_COUNT
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PushTransportMode {
    ImapIdleActive,
    ImapIdleConnecting,
    #[default]
    PollingFallback,
}

impl PushTransportMode {
    pub const fn as_u8(self) -> u8 {
        match self {
            Self::PollingFallback => 0,
            Self::ImapIdleConnecting => 1,
            Self::ImapIdleActive => 2,
        }
    }

    pub const fn from_u8(raw: u8) -> Self {
        match raw {
            1 => Self::ImapIdleConnecting,
            2 => Self::ImapIdleActive,
            _ => Self::PollingFallback,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccountSettings {
    pub sync_window_days: Option<u32>,
    pub undo_send_delay_secs: u16,
    #[serde(default = "default_true")]
    pub mail_enabled: bool,
    /// Outbound recipient-visible sender name for RFC 5322 `From:` and iMIP `CN=` parameters.
    ///
    /// - `None`: unset/legacy; falls back to `Account.display_name` unless it matches `primary_email`.
    /// - `Some("")` (or whitespace): explicitly send with a bare email address and no display name.
    /// - `Some(name)`: send with `name` independently of the in-app `Account.display_name` label.
    #[serde(default)]
    pub send_as_name: Option<String>,
    #[serde(default)]
    pub default_new_signature_id: Option<String>,
    #[serde(default)]
    pub default_reply_signature_id: Option<String>,
    #[serde(default = "default_recent_full_body_count")]
    pub recent_full_body_count: u32,
}

impl Default for AccountSettings {
    fn default() -> Self {
        Self {
            sync_window_days: Some(90),
            undo_send_delay_secs: 10,
            mail_enabled: true,
            send_as_name: None,
            default_new_signature_id: None,
            default_reply_signature_id: None,
            recent_full_body_count: DEFAULT_RECENT_FULL_BODY_COUNT,
        }
    }
}

/// Reusable email signature supporting both plain-text and HTML templates.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SignatureTemplate {
    pub id: String,
    pub name: String,
    pub body: String,
    #[serde(default)]
    pub is_html: bool,
}

impl SignatureTemplate {
    pub fn new(name: impl Into<String>, body: impl Into<String>, is_html: bool) -> Self {
        Self {
            id: Uuid::now_v7().to_string(),
            name: name.into().trim().to_string(),
            body: body.into().trim_end().to_string(),
            is_html,
        }
    }

    pub fn normalized(mut self) -> Self {
        self.id = self.id.trim().to_string();
        if self.id.is_empty() {
            self.id = Uuid::now_v7().to_string();
        }
        self.name = self.name.trim().to_string();
        self.body = self.body.trim_end().to_string();
        self
    }

    pub fn is_empty(&self) -> bool {
        self.body.trim().is_empty()
    }

    pub fn plain_text_body(&self) -> String {
        if self.is_html {
            crate::email_ast::html_to_plain_text(&self.body)
        } else {
            self.body.trim_end().to_string()
        }
    }

    pub fn sanitized_html_body(&self) -> String {
        if self.is_html {
            crate::email_ast::sanitize_html_fragment(&self.body)
        } else {
            plain_text_to_html_fragment(self.body.trim_end())
        }
    }
}

fn plain_text_to_html_fragment(text: &str) -> String {
    if text.trim().is_empty() {
        return String::new();
    }
    let normalized = text.replace("\r\n", "\n");
    let mut out = String::new();
    for para in normalized.split("\n\n") {
        out.push_str("<p style=\"margin:0 0 8px 0;\">");
        for (idx, line) in para.lines().enumerate() {
            if idx > 0 {
                out.push_str("<br>");
            }
            for ch in line.chars() {
                match ch {
                    '&' => out.push_str("&amp;"),
                    '<' => out.push_str("&lt;"),
                    '>' => out.push_str("&gt;"),
                    '"' => out.push_str("&quot;"),
                    _ => out.push(ch),
                }
            }
        }
        out.push_str("</p>");
    }
    out
}

pub const DEFAULT_WORK_DAYS: [bool; 7] = [true, true, true, true, true, false, false];
pub const DEFAULT_WORK_DAY_START_HOUR: u8 = 9;
pub const DEFAULT_WORK_DAY_END_HOUR: u8 = 18;

/// Weekly work days and working hours for Calendar Work Week layout and off-hours shading.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(default)]
pub struct WorkSchedule {
    /// Monday = 0 .. Sunday = 6. At least one day remains enabled after normalization.
    pub work_days: [bool; 7],
    /// Inclusive working-day start hour in `0..=23`.
    pub work_day_start_hour: u8,
    /// Exclusive working-day end hour in `1..=24` (`work_day_start_hour < work_day_end_hour`).
    pub work_day_end_hour: u8,
}

impl Default for WorkSchedule {
    fn default() -> Self {
        Self {
            work_days: DEFAULT_WORK_DAYS,
            work_day_start_hour: DEFAULT_WORK_DAY_START_HOUR,
            work_day_end_hour: DEFAULT_WORK_DAY_END_HOUR,
        }
    }
}

impl WorkSchedule {
    pub fn normalize(&mut self) {
        if !self.work_days.iter().any(|&enabled| enabled) {
            self.work_days[0] = true;
        }
        self.work_day_start_hour = self.work_day_start_hour.min(23);
        self.work_day_end_hour = self.work_day_end_hour.clamp(1, 24);
        if self.work_day_start_hour >= self.work_day_end_hour {
            self.work_day_end_hour = (self.work_day_start_hour + 1).min(24);
        }
    }

    pub fn normalized(mut self) -> Self {
        self.normalize();
        self
    }

    pub fn is_work_day(&self, weekday: Weekday) -> bool {
        self.work_days[weekday.num_days_from_monday() as usize]
    }

    pub fn is_working_hour(&self, hour: u8) -> bool {
        hour >= self.work_day_start_hour && hour < self.work_day_end_hour
    }

    pub fn is_working_datetime(&self, weekday: Weekday, hour: u8) -> bool {
        self.is_work_day(weekday) && self.is_working_hour(hour)
    }

    pub fn count(&self) -> usize {
        self.work_days.iter().filter(|&&enabled| enabled).count()
    }

    pub fn set_work_day(&mut self, weekday: Weekday, enabled: bool) -> bool {
        let index = weekday.num_days_from_monday() as usize;
        if !enabled && self.work_days[index] && self.count() <= 1 {
            return false;
        }
        self.work_days[index] = enabled;
        true
    }

    pub fn toggle_work_day(&mut self, weekday: Weekday) -> bool {
        self.set_work_day(weekday, !self.is_work_day(weekday))
    }

    pub fn set_work_hours(&mut self, start_hour: u8, end_hour: u8) -> bool {
        if start_hour > 23 || !(1..=24).contains(&end_hour) || start_hour >= end_hour {
            return false;
        }
        self.work_day_start_hour = start_hour;
        self.work_day_end_hour = end_hour;
        true
    }

    pub fn set_work_day_start_hour(&mut self, start_hour: u8) -> bool {
        if start_hour > 23 {
            return false;
        }
        self.work_day_start_hour = start_hour;
        if self.work_day_end_hour <= start_hour {
            self.work_day_end_hour = (start_hour + 1).min(24);
        }
        true
    }

    pub fn set_work_day_end_hour(&mut self, end_hour: u8) -> bool {
        if !(1..=24).contains(&end_hour) {
            return false;
        }
        self.work_day_end_hour = end_hour;
        if self.work_day_start_hour >= end_hour {
            self.work_day_start_hour = end_hour - 1;
        }
        true
    }

    pub fn ordered_weekdays(&self, week_starts_on: Weekday) -> Vec<Weekday> {
        let normalized = self.normalized();
        let mut day = week_starts_on;
        let mut result = Vec::with_capacity(7);
        for _ in 0..7 {
            if normalized.is_work_day(day) {
                result.push(day);
            }
            day = day.succ();
        }
        result
    }

    pub fn work_dates_in_week(&self, week_start: NaiveDate) -> Vec<NaiveDate> {
        let normalized = self.normalized();
        (0..7u64)
            .filter_map(|offset| week_start.checked_add_days(Days::new(offset)))
            .filter(|date| normalized.is_work_day(date.weekday()))
            .collect()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccountIdentity {
    pub primary_email: String,
    pub display_name: String,
    pub aliases: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImapFolderCursor {
    pub uid_validity: u32,
    pub uid_next: u32,
    pub highest_modseq: Option<u64>,
    pub min_synced_uid: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SyncCursor {
    #[default]
    None,
    Imap {
        folders: BTreeMap<String, ImapFolderCursor>,
    },
    Gmail {
        #[serde(default)]
        history_id: Option<String>,
        #[serde(default)]
        backfill_page_token: Option<String>,
    },
    MicrosoftGraph {
        folder_delta_links: BTreeMap<String, String>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum CalendarSyncCursor {
    #[default]
    None,
    SyncToken {
        token: String,
    },
    CTag {
        ctag: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Account {
    pub id: AccountId,
    pub provider: ProviderKind,
    pub primary_email: String,
    pub display_name: String,
    pub accent_color_hex: u32,
    pub mail_sync_cursor: SyncCursor,
    pub mail_capabilities: ProviderCapabilities,
    pub cal_capabilities: CalendarCapabilities,
    pub settings: AccountSettings,
    pub created_at: DateTime<Utc>,
}

impl Account {
    /// Explicit outbound sender name, when configured and non-empty.
    pub fn send_as_name(&self) -> Option<&str> {
        self.settings
            .send_as_name
            .as_deref()
            .map(str::trim)
            .filter(|name| !name.is_empty())
    }

    /// Recipient-visible sender name for RFC 5322 `From:` headers and iMIP `CN=` parameters.
    ///
    /// Returns `None` when the sender address should be formatted as a bare email address.
    pub fn outbound_sender_name(&self) -> Option<&str> {
        match self.settings.send_as_name.as_deref() {
            Some(raw) => {
                let trimmed = raw.trim();
                (!trimmed.is_empty()).then_some(trimmed)
            }
            None => {
                let trimmed = self.display_name.trim();
                if trimmed.is_empty() || trimmed.eq_ignore_ascii_case(self.primary_email.trim()) {
                    None
                } else {
                    Some(trimmed)
                }
            }
        }
    }

    /// Outbound sender mailbox combining [`Self::outbound_sender_name`] and [`Self::primary_email`].
    pub fn outbound_email_address(&self) -> EmailAddress {
        EmailAddress::new(self.outbound_sender_name(), &self.primary_email)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CollectionKind {
    ImapFolder,
    GmailLabel,
}

impl CollectionKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ImapFolder => "imap_folder",
            Self::GmailLabel => "gmail_label",
        }
    }
}

impl FromStr for CollectionKind {
    type Err = PimCoreError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "imap_folder" => Ok(Self::ImapFolder),
            "gmail_label" => Ok(Self::GmailLabel),
            other => Err(PimCoreError::InvalidEnumValue {
                kind: "collection_kind",
                value: other.to_string(),
            }),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SystemRole {
    Inbox,
    Archive,
    Sent,
    Drafts,
    Trash,
    Spam,
    Starred,
    AllMail,
    Snoozed,
}

impl SystemRole {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Inbox => "inbox",
            Self::Archive => "archive",
            Self::Sent => "sent",
            Self::Drafts => "drafts",
            Self::Trash => "trash",
            Self::Spam => "spam",
            Self::Starred => "starred",
            Self::AllMail => "all_mail",
            Self::Snoozed => "snoozed",
        }
    }
}

impl FromStr for SystemRole {
    type Err = PimCoreError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "inbox" => Ok(Self::Inbox),
            "archive" => Ok(Self::Archive),
            "sent" => Ok(Self::Sent),
            "drafts" => Ok(Self::Drafts),
            "trash" => Ok(Self::Trash),
            "spam" => Ok(Self::Spam),
            "starred" => Ok(Self::Starred),
            "all_mail" => Ok(Self::AllMail),
            "snoozed" => Ok(Self::Snoozed),
            other => Err(PimCoreError::InvalidEnumValue {
                kind: "system_role",
                value: other.to_string(),
            }),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Collection {
    pub id: CollectionId,
    pub account_id: AccountId,
    pub remote_id: String,
    pub display_name: String,
    pub kind: CollectionKind,
    pub system_role: Option<SystemRole>,
    pub unread_threads: u32,
    pub total_threads: u32,
    pub imap_uid_validity: Option<u32>,
    pub imap_uid_next: Option<u32>,
    pub imap_highest_modseq: Option<u64>,
    pub imap_min_synced_uid: Option<u32>,
    pub path: FolderPath,
}

/// Where a folder sits in the account's folder tree. `remote_id` is the name on the wire; this is
/// the same place in readable text, without the personal namespace prefix.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct FolderPath {
    /// The names of the folders above this one, outermost first. Some may not hold mail.
    pub parents: Vec<String>,
    /// The character the server puts between levels, or `None` when it has no levels.
    pub delimiter: Option<char>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InboxFilterMode {
    #[default]
    ActiveOnly,
    DoneOnly,
    ActiveAndDoneInline,
    All,
}

impl InboxFilterMode {
    pub fn cycle(self) -> Self {
        match self {
            Self::ActiveOnly => Self::DoneOnly,
            Self::DoneOnly => Self::ActiveAndDoneInline,
            Self::ActiveAndDoneInline => Self::All,
            Self::All => Self::ActiveOnly,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct EmailAddress {
    pub name: Option<String>,
    pub email: String,
}

impl EmailAddress {
    pub fn new(name: Option<impl Into<String>>, email: impl Into<String>) -> Self {
        Self {
            name: name.map(Into::into).filter(|s| !s.trim().is_empty()),
            email: email.into().trim().to_string(),
        }
    }

    pub fn normalized_email(&self) -> String {
        self.email.trim().to_ascii_lowercase()
    }

    pub fn display_label(&self) -> &str {
        self.name
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or(&self.email)
    }

    pub fn with_nfc_name(&self) -> Self {
        Self {
            name: self.name.as_deref().map(normalize_text_nfc),
            email: self.email.clone(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RsvpStatus {
    NeedsAction,
    Accepted,
    Tentative,
    Declined,
}

impl RsvpStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::NeedsAction => "needs_action",
            Self::Accepted => "accepted",
            Self::Tentative => "tentative",
            Self::Declined => "declined",
        }
    }

    pub fn as_ical_partstat(self) -> &'static str {
        match self {
            Self::NeedsAction => "NEEDS-ACTION",
            Self::Accepted => "ACCEPTED",
            Self::Tentative => "TENTATIVE",
            Self::Declined => "DECLINED",
        }
    }
}

impl FromStr for RsvpStatus {
    type Err = PimCoreError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "needs_action" | "needs-action" | "needsaction" => Ok(Self::NeedsAction),
            "accepted" => Ok(Self::Accepted),
            "tentative" => Ok(Self::Tentative),
            "declined" => Ok(Self::Declined),
            other => Err(PimCoreError::InvalidEnumValue {
                kind: "rsvp_status",
                value: other.to_string(),
            }),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ThreadSummary {
    pub id: ThreadId,
    pub account_id: AccountId,
    pub remote_thread_id: Option<String>,
    pub subject: String,
    pub normalized_subject: String,
    pub snippet: String,
    pub participants_preview: Vec<EmailAddress>,
    pub message_count: u32,
    pub unread_count: u32,
    pub in_inbox: bool,
    pub is_done_archived: bool,
    pub in_trash_only: bool,
    pub is_pinned: bool,
    pub is_starred: bool,
    pub is_muted: bool,
    pub has_attachments: bool,
    pub has_calendar_invite: bool,
    pub invite_rsvp_status: Option<RsvpStatus>,
    pub snoozed_until: Option<DateTime<Utc>>,
    pub last_message_at: DateTime<Utc>,
    pub collection_badges: Vec<CollectionId>,
}

impl ThreadSummary {
    pub fn is_active(&self) -> bool {
        self.in_inbox && self.snoozed_until.is_none()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[repr(i64)]
pub enum BodyCacheState {
    #[default]
    HeadersOnly = 0,
    MetadataHydrated = 1,
    BodyCached = 2,
}

impl BodyCacheState {
    pub fn as_i64(self) -> i64 {
        self as i64
    }
}

impl TryFrom<i64> for BodyCacheState {
    type Error = PimCoreError;

    fn try_from(value: i64) -> Result<Self, Self::Error> {
        match value {
            0 => Ok(Self::HeadersOnly),
            1 => Ok(Self::MetadataHydrated),
            2 => Ok(Self::BodyCached),
            other => Err(PimCoreError::InvalidEnumValue {
                kind: "body_cache_state",
                value: other.to_string(),
            }),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Message {
    pub id: MessageId,
    pub thread_id: ThreadId,
    pub account_id: AccountId,
    pub remote_id: String,
    pub rfc_message_id: Option<String>,
    pub header_fingerprint: String,
    pub orphaned_at: Option<DateTime<Utc>>,
    pub in_reply_to: Option<String>,
    pub references: Vec<String>,
    pub from: Vec<EmailAddress>,
    pub to: Vec<EmailAddress>,
    pub cc: Vec<EmailAddress>,
    pub bcc: Vec<EmailAddress>,
    pub reply_to: Vec<EmailAddress>,
    pub subject: String,
    pub novel_snippet: String,
    pub plain_search_text: String,
    pub sent_at: DateTime<Utc>,
    pub received_at: DateTime<Utc>,
    pub is_unread: bool,
    pub is_starred: bool,
    pub is_draft: bool,
    pub is_optimistic_send: bool,
    pub body_cache_state: BodyCacheState,
    pub sanitized_html_relpath: Option<String>,
    pub quoted_html_relpath: Option<String>,
    pub raw_eml_relpath: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttachmentMeta {
    pub id: AttachmentId,
    pub message_id: MessageId,
    pub thread_id: ThreadId,
    pub remote_part_id: String,
    pub filename: String,
    pub mime_type: String,
    pub byte_size: u64,
    pub content_id: Option<String>,
    pub is_inline: bool,
    pub is_calendar_invite: bool,
    pub sha256_hex: Option<String>,
    pub local_cache_relpath: Option<String>,
}

impl AttachmentMeta {
    pub fn is_downloaded(&self) -> bool {
        self.local_cache_relpath.is_some()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeferredAttachmentMeta {
    pub remote_part_id: String,
    pub filename: String,
    pub mime_type: String,
    pub byte_size: u64,
    pub content_id: Option<String>,
    pub is_inline: bool,
    pub is_calendar_invite: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OutboxTargetKind {
    Thread,
    Message,
    Draft,
    Collection,
    CalendarEvent,
}

impl OutboxTargetKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Thread => "thread",
            Self::Message => "message",
            Self::Draft => "draft",
            Self::Collection => "collection",
            Self::CalendarEvent => "calendar_event",
        }
    }
}

impl FromStr for OutboxTargetKind {
    type Err = PimCoreError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "thread" => Ok(Self::Thread),
            "message" => Ok(Self::Message),
            "draft" => Ok(Self::Draft),
            "collection" => Ok(Self::Collection),
            "calendar_event" => Ok(Self::CalendarEvent),
            other => Err(PimCoreError::InvalidEnumValue {
                kind: "outbox_target_kind",
                value: other.to_string(),
            }),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OutboxStatus {
    PendingHold,
    Queued,
    InFlight,
    /// The server refused it, which used up one attempt. It is tried again later.
    RetryBackoff,
    /// The server could not be reached. It waits for the network and uses up no attempt.
    Paused,
    FailedPermanent,
}

impl OutboxStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::PendingHold => "pending_hold",
            Self::Queued => "queued",
            Self::InFlight => "in_flight",
            Self::RetryBackoff => "retry_backoff",
            Self::Paused => "paused",
            Self::FailedPermanent => "failed_permanent",
        }
    }
}

impl FromStr for OutboxStatus {
    type Err = PimCoreError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "pending_hold" => Ok(Self::PendingHold),
            "queued" => Ok(Self::Queued),
            "in_flight" => Ok(Self::InFlight),
            "retry_backoff" => Ok(Self::RetryBackoff),
            "paused" => Ok(Self::Paused),
            "failed_permanent" => Ok(Self::FailedPermanent),
            other => Err(PimCoreError::InvalidEnumValue {
                kind: "outbox_status",
                value: other.to_string(),
            }),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum OutboxOp {
    SetThreadsDone {
        thread_ids: Vec<ThreadId>,
        is_done: bool,
    },
    MoveThreads {
        thread_ids: Vec<ThreadId>,
        add_collections: Vec<CollectionId>,
        remove_collections: Vec<CollectionId>,
    },
    SetReadState {
        message_ids: Vec<MessageId>,
        is_unread: bool,
    },
    SetStarredState {
        message_ids: Vec<MessageId>,
        is_starred: bool,
    },
    TrashThreads {
        thread_ids: Vec<ThreadId>,
    },
    UntrashThreads {
        thread_ids: Vec<ThreadId>,
        restore_to_inbox: bool,
    },
    SetThreadsSpam {
        thread_ids: Vec<ThreadId>,
        is_spam: bool,
    },
    DeleteThreadsForever {
        thread_ids: Vec<ThreadId>,
    },
    /// Deletes everything that was in a folder when the user emptied it: the conversations shown
    /// then, and any older mail this Mac had not listed yet, which is all below `below_uid`.
    EmptyCollection {
        collection_id: CollectionId,
        thread_ids: Vec<ThreadId>,
        below_uid: u32,
    },
    UpsertDraft {
        draft_message_id: MessageId,
        remote_draft_id: Option<String>,
        raw_eml_relpath: String,
    },
    DeleteDraft {
        draft_message_id: MessageId,
        remote_draft_id: Option<String>,
    },
    SendMessage {
        optimistic_message_id: MessageId,
        associated_remote_draft_id: Option<String>,
        rfc_message_id: String,
        raw_eml_relpath: String,
        smtp_transmitted: bool,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OutboxMutation {
    pub id: MutationId,
    pub account_id: AccountId,
    pub idempotency_key: String,
    pub target_entity_kind: OutboxTargetKind,
    pub target_entity_id: String,
    pub mutation_seq: i64,
    pub op: OutboxOp,
    pub status: OutboxStatus,
    pub not_before: Option<DateTime<Utc>>,
    pub attempts: u32,
    pub next_retry_at: Option<DateTime<Utc>>,
    pub last_error: Option<String>,
    pub created_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SnoozeState {
    Scheduled,
    Waking,
    Completed,
    Cancelled,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SnoozeEntry {
    pub thread_id: ThreadId,
    pub account_id: AccountId,
    pub snoozed_at: DateTime<Utc>,
    pub wake_at: DateTime<Utc>,
    pub restore_collections: Vec<CollectionId>,
    pub synced_collection_id: Option<CollectionId>,
    pub state: SnoozeState,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EventStatus {
    Confirmed,
    Tentative,
    Cancelled,
}

impl EventStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Confirmed => "confirmed",
            Self::Tentative => "tentative",
            Self::Cancelled => "cancelled",
        }
    }
}

impl FromStr for EventStatus {
    type Err = PimCoreError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "confirmed" => Ok(Self::Confirmed),
            "tentative" => Ok(Self::Tentative),
            "cancelled" | "canceled" => Ok(Self::Cancelled),
            other => Err(PimCoreError::InvalidEnumValue {
                kind: "event_status",
                value: other.to_string(),
            }),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ItipMethod {
    Request,
    Reply,
    Cancel,
    Publish,
    Counter,
}

impl ItipMethod {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Request => "REQUEST",
            Self::Reply => "REPLY",
            Self::Cancel => "CANCEL",
            Self::Publish => "PUBLISH",
            Self::Counter => "COUNTER",
        }
    }
}

impl FromStr for ItipMethod {
    type Err = PimCoreError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_uppercase().as_str() {
            "REQUEST" => Ok(Self::Request),
            "REPLY" => Ok(Self::Reply),
            "CANCEL" => Ok(Self::Cancel),
            "PUBLISH" => Ok(Self::Publish),
            "COUNTER" => Ok(Self::Counter),
            other => Err(PimCoreError::InvalidEnumValue {
                kind: "itip_method",
                value: other.to_string(),
            }),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RecurrenceScope {
    SingleOccurrence { recurrence_id_utc: DateTime<Utc> },
    EntireSeries,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Calendar {
    pub id: CalendarId,
    pub account_id: AccountId,
    pub remote_id_or_href: String,
    pub display_name: String,
    pub color_hex: u32,
    pub timezone_iana: String,
    pub is_primary: bool,
    pub is_writable: bool,
    pub is_visible: bool,
    pub sync_token_or_ctag: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CalendarEvent {
    pub id: EventId,
    pub calendar_id: CalendarId,
    pub account_id: AccountId,
    pub remote_id_or_href: String,
    pub remote_etag: Option<String>,
    pub ical_uid: String,
    pub recurrence_id_utc: Option<DateTime<Utc>>,
    pub sequence: i32,
    pub summary: String,
    pub description: String,
    pub location: Option<String>,
    pub conference_url: Option<String>,
    pub start_utc: DateTime<Utc>,
    pub end_utc: DateTime<Utc>,
    pub timezone_iana: String,
    pub is_all_day: bool,
    pub all_day_start_date: Option<NaiveDate>,
    pub all_day_end_date: Option<NaiveDate>,
    pub rrule: Option<String>,
    pub rdates_utc: Vec<DateTime<Utc>>,
    pub exdates_utc: Vec<DateTime<Utc>>,
    pub status: EventStatus,
    pub organizer: Option<EmailAddress>,
    pub organizer_dtstamp_utc: Option<DateTime<Utc>>,
    pub self_rsvp: Option<RsvpStatus>,
    pub raw_ics_relpath: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CalendarOccurrence {
    pub event_id: EventId,
    pub calendar_id: CalendarId,
    pub account_id: AccountId,
    pub ical_uid: String,
    pub occurrence_start: DateTime<Utc>,
    pub occurrence_end: DateTime<Utc>,
    pub is_all_day: bool,
    pub self_rsvp_status: Option<RsvpStatus>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EventAttendee {
    pub event_id: EventId,
    pub email: String,
    pub display_name: Option<String>,
    pub is_organizer: bool,
    pub is_self: bool,
    pub partstat: RsvpStatus,
    pub rsvp_requested: bool,
    pub attendee_dtstamp_utc: Option<DateTime<Utc>>,
    pub comment: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InviteLink {
    pub message_id: MessageId,
    pub thread_id: ThreadId,
    pub account_id: AccountId,
    pub itip_method: ItipMethod,
    pub ical_uid: String,
    pub recurrence_id_utc: Option<DateTime<Utc>>,
    pub sequence: i32,
    pub snapshot_start: DateTime<Utc>,
    pub snapshot_end: DateTime<Utc>,
    pub snapshot_summary: String,
    pub organizer_email: Option<String>,
    pub raw_invite_ics_relpath: String,
}

/// One `VEVENT` of a calendar resource: the master event, or the override of one occurrence.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CalendarSeriesMember {
    pub event: CalendarEvent,
    pub attendees: Vec<EventAttendee>,
}

/// A local edit of a calendar resource, kept as before and after so it can be merged into
/// whatever the server holds when the edit is sent.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CalendarSeriesChange {
    pub prior: Vec<CalendarSeriesMember>,
    pub pending: Vec<CalendarSeriesMember>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum CalendarOutboxOp {
    UpsertEvent {
        calendar_id: CalendarId,
        event_id: EventId,
        expected_etag: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        change: Option<Box<CalendarSeriesChange>>,
    },
    DeleteEvent {
        calendar_id: CalendarId,
        remote_id_or_href: String,
        expected_etag: Option<String>,
        /// The events whose guests have to hear that they are off. Empty when the series only
        /// moved to another calendar.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        cancelled: Vec<CalendarSeriesMember>,
    },
    RespondToInvite {
        account_id: AccountId,
        calendar_id: CalendarId,
        ical_uid: String,
        sequence: i32,
        scope: RecurrenceScope,
        response: RsvpStatus,
        comment: Option<String>,
        source_message_id: Option<MessageId>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CalendarOutboxMutation {
    pub id: MutationId,
    pub account_id: AccountId,
    pub idempotency_key: String,
    pub target_entity_kind: OutboxTargetKind,
    pub target_entity_id: String,
    pub mutation_seq: i64,
    pub op: CalendarOutboxOp,
    pub status: OutboxStatus,
    pub attempts: u32,
    pub next_retry_at: Option<DateTime<Utc>>,
    pub last_error: Option<String>,
    pub created_at: DateTime<Utc>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SenderPreference {
    pub sender_email_or_domain: String,
    pub prefer_original_html: bool,
    pub allow_remote_images: bool,
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContactFrecency {
    pub email: String,
    pub display_name: String,
    pub sent_count: u32,
    pub received_count: u32,
    pub last_interaction_at: DateTime<Utc>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct SyncProgress {
    pub folder: Option<String>,
    pub synced_messages: u32,
    pub total_messages: Option<u32>,
    pub folders_done: u16,
    pub folders_total: u16,
}

impl SyncProgress {
    pub fn fraction(&self) -> Option<f32> {
        if let Some(total) = self.total_messages
            && total > 0
        {
            let synced = self.synced_messages.min(total);
            return Some((synced as f32 / total as f32).clamp(0.0, 1.0));
        }
        if self.folders_total > 0 {
            let done = self.folders_done.min(self.folders_total);
            return Some((f32::from(done) / f32::from(self.folders_total)).clamp(0.0, 1.0));
        }
        None
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SyncState {
    Idle,
    Syncing {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        progress: Option<SyncProgress>,
    },
    Backoff {
        retry_at: DateTime<Utc>,
        reason: String,
    },
    AuthRequired {
        reason: String,
    },
    Error {
        message: String,
    },
}

impl SyncState {
    pub fn syncing(progress: Option<SyncProgress>) -> Self {
        Self::Syncing { progress }
    }

    pub fn is_syncing(&self) -> bool {
        matches!(self, Self::Syncing { .. })
    }

    pub fn progress(&self) -> Option<&SyncProgress> {
        match self {
            Self::Syncing { progress } => progress.as_ref(),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum DirtyEvent {
    ThreadsChanged {
        account_id: AccountId,
        thread_ids: Vec<ThreadId>,
    },
    MessagesChanged {
        account_id: AccountId,
        thread_id: ThreadId,
        message_ids: Vec<MessageId>,
    },
    /// Snoozed threads that are back in the inbox because their time came. A thread that the user
    /// brings back by hand is only in `ThreadsChanged`.
    SnoozesEnded {
        account_id: AccountId,
        thread_ids: Vec<ThreadId>,
    },
    CollectionsChanged {
        account_id: AccountId,
    },
    CalendarChanged {
        account_id: AccountId,
        calendar_id: CalendarId,
    },
    SyncStatusChanged {
        account_id: AccountId,
        state: SyncState,
    },
    MutationRolledBack {
        account_id: AccountId,
        mutation_id: MutationId,
        reason: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteCollection {
    pub remote_id: String,
    pub display_name: String,
    pub kind: CollectionKind,
    pub system_role: Option<SystemRole>,
    pub path: FolderPath,
}

/// Names one copy of a message on an IMAP server: the folder it is in, and its UID there.
pub fn imap_copy_id(collection_remote_id: &str, uid: u32) -> String {
    format!("{collection_remote_id}:{uid}")
}

pub fn parse_imap_copy_id(remote_id: &str) -> Option<(&str, u32)> {
    let (collection_remote_id, uid) = remote_id.rsplit_once(':')?;
    Some((collection_remote_id, uid.parse().ok()?))
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteMessageRef {
    pub remote_id: String,
    pub remote_thread_id: Option<String>,
    pub collection_remote_id: Option<String>,
    pub imap_uid: Option<u32>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HydrationMode {
    MetadataOnly,
    FullRawMime,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HydratedPayload {
    pub remote_id: String,
    pub remote_thread_id: Option<String>,
    pub collection_remote_ids: Vec<String>,
    pub is_unread: bool,
    pub is_starred: bool,
    pub is_draft: bool,
    pub raw_rfc5322: Option<Vec<u8>>,
    /// The header block alone, for a message whose body is downloaded when it is opened.
    pub raw_headers: Option<Vec<u8>>,
    pub snippet: Option<String>,
    pub internal_date: Option<DateTime<Utc>>,
    #[serde(default)]
    pub deferred_attachments: Vec<DeferredAttachmentMeta>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SyncDeltaItem {
    MessageUpserted(HydratedPayload),
    MessageCollectionsUpdated {
        remote_id: String,
        add_collection_remote_ids: Vec<String>,
        remove_collection_remote_ids: Vec<String>,
    },
    /// The message at `remote_id` is gone. For IMAP that is one copy in one folder: a message with a
    /// copy elsewhere only leaves the folder.
    MessageDeleted {
        remote_id: String,
    },
    /// Another device changed the flags of a known message.
    MessageFlagsChanged {
        remote_id: String,
        is_unread: bool,
        is_starred: bool,
    },
    /// A message that is already stored has a copy at `remote_id`, so it need not be downloaded.
    MessageLocated {
        message_id: MessageId,
        remote_id: String,
        is_unread: bool,
        is_starred: bool,
    },
    CollectionUidValidityReset {
        collection_remote_id: String,
        new_uid_validity: u32,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BackfillRequest {
    pub collection_remote_id: Option<String>,
    pub since: Option<DateTime<Utc>>,
    pub max_messages: u32,
    pub page_token: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BackfillOutcome {
    pub fetched_count: u32,
    pub next_page_token: Option<String>,
    /// The lowest UID the folder is complete from now, for servers with UIDs.
    pub min_synced_uid: Option<u32>,
    pub exhausted: bool,
}

/// What the server did with a mutation, so the store can follow every copy it touched.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct MutationReceipt {
    pub remote_id: Option<String>,
    pub remote_thread_id: Option<String>,
    /// The copy a draft or a sent message got.
    pub appended: Option<AppendedCopy>,
    /// One entry for each source folder.
    pub moves: Vec<FolderMove>,
    /// The copies that were deleted for good.
    pub expunged: Vec<FolderUids>,
    /// Remote message IDs deleted permanently on non-IMAP providers.
    #[serde(default)]
    pub deleted_remote_ids: Vec<String>,
    /// Folders that had to be created first.
    pub created_collections: Vec<RemoteCollection>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppendedCopy {
    pub collection_remote_id: String,
    /// `None` when the server did not report it.
    pub uid_validity: Option<u32>,
    pub uid: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FolderMove {
    pub source_remote_id: String,
    pub target_remote_id: String,
    pub target_uid_validity: Option<u32>,
    pub uids: Vec<MovedUid>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct MovedUid {
    pub source: u32,
    /// `None` when neither `COPYUID` nor a search could tell. The next sync of the folder does.
    pub target: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FolderUids {
    pub collection_remote_id: String,
    pub uids: Vec<u32>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteCalendar {
    pub remote_id_or_href: String,
    pub display_name: String,
    pub color_hex: u32,
    pub timezone_iana: String,
    pub is_primary: bool,
    pub is_writable: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum CalendarDeltaItem {
    EventUpserted {
        event: Box<CalendarEvent>,
        attendees: Vec<EventAttendee>,
        raw_ics: Option<String>,
    },
    EventDeleted {
        remote_id_or_href: String,
        ical_uid: Option<String>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CalendarMutationReceipt {
    pub remote_id_or_href: String,
    pub new_etag: Option<String>,
}

pub fn normalize_text_nfc(raw: &str) -> String {
    raw.nfc().collect()
}

fn is_bidi_control(ch: char) -> bool {
    matches!(
        ch,
        '\u{202A}'..='\u{202E}'
            | '\u{2066}'..='\u{2069}'
            | '\u{200E}'
            | '\u{200F}'
            | '\u{061C}'
    )
}

fn is_windows_forbidden_filename_char(ch: char) -> bool {
    matches!(ch, '/' | '\\' | ':' | '<' | '>' | '"' | '|' | '?' | '*')
}

fn is_windows_reserved_device_stem(stem: &str) -> bool {
    let upper = stem.trim_end().to_ascii_uppercase();
    matches!(
        upper.as_str(),
        "CON"
            | "PRN"
            | "AUX"
            | "NUL"
            | "CONIN$"
            | "CONOUT$"
            | "COM0"
            | "COM1"
            | "COM2"
            | "COM3"
            | "COM4"
            | "COM5"
            | "COM6"
            | "COM7"
            | "COM8"
            | "COM9"
            | "COM\u{00B9}"
            | "COM\u{00B2}"
            | "COM\u{00B3}"
            | "LPT0"
            | "LPT1"
            | "LPT2"
            | "LPT3"
            | "LPT4"
            | "LPT5"
            | "LPT6"
            | "LPT7"
            | "LPT8"
            | "LPT9"
            | "LPT\u{00B9}"
            | "LPT\u{00B2}"
            | "LPT\u{00B3}"
    )
}

pub fn normalize_filename_nfc(raw: &str) -> String {
    let basename = raw.rsplit(['/', '\\']).next().unwrap_or(raw);
    let cleaned: String = basename
        .chars()
        .filter(|ch| !ch.is_control() && *ch != '\0' && !is_bidi_control(*ch))
        .nfc()
        .map(|ch| {
            if is_windows_forbidden_filename_char(ch) {
                '_'
            } else {
                ch
            }
        })
        .collect();
    let trimmed = cleaned
        .trim_start()
        .trim_end_matches(|ch: char| ch == '.' || ch.is_whitespace());
    if trimmed.is_empty() || trimmed == "." || trimmed == ".." {
        return "attachment".to_string();
    }
    let stem = trimmed.split('.').next().unwrap_or("");
    if is_windows_reserved_device_stem(stem) {
        format!("_{trimmed}")
    } else {
        trimmed.to_string()
    }
}

pub fn normalize_subject(subject: &str) -> String {
    let mut s = subject.trim();
    loop {
        let lower = s.to_ascii_lowercase();
        let stripped = [
            "re:", "fwd:", "fw:", "aw:", "sv:", "antw:", "답장:", "전달:",
        ]
        .iter()
        .find_map(|prefix| {
            if lower.starts_with(prefix) {
                Some(s[prefix.len()..].trim_start())
            } else {
                None
            }
        });
        match stripped {
            Some(rest) => s = rest,
            None => break,
        }
    }

    s.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

pub fn normalize_message_id(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    let inner = trimmed
        .strip_prefix('<')
        .and_then(|s| s.strip_suffix('>'))
        .unwrap_or(trimmed)
        .trim();
    if inner.is_empty()
        || inner
            .chars()
            .any(|ch| ch.is_whitespace() || ch.is_control() || matches!(ch, '"' | '<' | '>'))
    {
        return None;
    }
    Some(format!("<{}>", inner.to_ascii_lowercase()))
}
