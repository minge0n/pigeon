use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fmt;
use std::future::Future;
use std::path::PathBuf;
use std::sync::{Arc, RwLock};

use chrono::{DateTime, Datelike, Duration, NaiveDate, NaiveTime, Utc};
use futures::future::BoxFuture;
use gpui::{App, Global, SharedString, Task};
use pigeon_ai::tasks::{
    CompiledMailSearch, ComposeDraft, ExtractedCalendarDraft, RewriteTransform, RewrittenText,
    ThreadCatchUpBrief,
};
use pigeon_ai::{
    AiChatSession, AiError, AiModelInfo, AiSettings, PersistedChatSession, ProviderAvailability,
    SecretString,
};
use pigeon_connector::coordinator::PowerFocusState;
use pigeon_connector::google_cal_oauth::{GoogleOAuthClientConfig, GoogleOAuthScopes};
use pigeon_connector::image_proxy::RemoteImageProxy;
use pigeon_connector::microsoft_graph::{
    MicrosoftOAuthClientConfig, MicrosoftOAuthCredentials, MicrosoftOAuthScopes,
};
use pigeon_connector::{
    ConnectionProbeError, ConnectionProbeReport, DetectedProvider, ProbeFailure, ProbeService,
};
use pigeon_core::email_ast::{CalendarInviteBanner, EmailAst, EmailBodyInput, build_email_ast};
use pigeon_core::ical::{Tz, expand_events_in_window, local_day_bounds, resolve_display_timezone};
use pigeon_core::markdown_mime::{
    CompiledMimeEmail, ComposeMode, MarkdownComposeRequest, QuotedReplyContext,
    compile_markdown_to_mime,
};
use pigeon_core::mime::{OutgoingAttachment, OutgoingMessageDraft, build_rfc5322_message};
use pigeon_core::model::{
    Account, AccountId, AccountSettings, AttachmentId, AttachmentMeta, BodyCacheState, Calendar,
    CalendarCapabilities, CalendarEvent, CalendarId, CalendarOutboxOp, CalendarSeriesChange,
    CalendarSeriesMember, Collection, CollectionId, CollectionKind, ContactFrecency, DirtyEvent,
    EmailAddress, EventAttendee, EventId, EventStatus, FolderPath, GoogleSignInServices,
    InboxFilterMode, ItipMethod, Message, MessageId, MutationId, OutboxOp, ProviderCapabilities,
    ProviderKind, RecurrenceScope, RsvpStatus, SenderPreference, SignatureTemplate, SyncCursor,
    SyncState, SystemRole, ThreadId, ThreadSummary, normalize_filename_nfc, normalize_subject,
};
use pigeon_core::recurrence::{EventSeries, NewEventIds, SeriesError};
use pigeon_store::{
    AiWorkspaceContext, CalDavOAuthCredentials, CalendarSeriesKey, CalendarSeriesReceipt,
    ChatGptAccountStatus, ChatTurnStream, MailboxFolderCounts, OutboxPause, ThreadListPage,
    ThreadPageCursor,
};
use serde::{Deserialize, Serialize};
use tokio::runtime::{Builder as TokioRuntimeBuilder, Handle as TokioHandle, Runtime};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::ai_chat_images::PendingChatImage;
use crate::calendar_layout::event_dates;
use crate::calendar_recurrence::summarize_rrule;
use crate::calendar_series::{
    CalendarEventRef, CalendarUndoReceipt, delete_in_scope, edit_in_scope, event_draft,
    occurrence_card,
};
use crate::calendar_split::{
    SplitSeries, end_series_before, occurrence_in, recurrence_id_in, split_series, starts_with,
};
use crate::env_file::PigeonEnv;
use crate::folder_tree::folder_name;
use crate::reminders::OccurrenceAlarms;
use crate::webview::InlineCidResource;

pub struct TokioRuntime {
    runtime: Runtime,
}

impl Global for TokioRuntime {}

impl TokioRuntime {
    pub fn new() -> Result<Self, BridgeError> {
        let runtime = TokioRuntimeBuilder::new_multi_thread()
            .worker_threads(2)
            .thread_name("gpui-mail-tokio")
            .enable_all()
            .build()
            .map_err(|err| BridgeError::RuntimeInit(err.to_string()))?;
        Ok(Self { runtime })
    }

    pub fn init(cx: &mut App) -> Result<(), BridgeError> {
        if !cx.has_global::<Self>() {
            cx.set_global(Self::new()?);
        }
        Ok(())
    }

    pub fn handle(&self) -> TokioHandle {
        self.runtime.handle().clone()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BridgeError {
    RuntimeInit(String),
    RuntimeMissing,
    Cancelled,
}

impl fmt::Display for BridgeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::RuntimeInit(err) => write!(f, "failed to initialize Tokio runtime: {err}"),
            Self::RuntimeMissing => write!(f, "TokioRuntime global is not initialized"),
            Self::Cancelled => write!(f, "bridged Tokio task was cancelled"),
        }
    }
}

impl std::error::Error for BridgeError {}

pub(crate) struct AbortOnDrop<T>(pub(crate) JoinHandle<T>);

impl<T> Drop for AbortOnDrop<T> {
    fn drop(&mut self) {
        self.0.abort();
    }
}

pub struct TokioBridge;

impl TokioBridge {
    pub fn spawn<T, F>(cx: &App, future: F) -> Task<Result<T, BridgeError>>
    where
        T: Send + 'static,
        F: Future<Output = T> + Send + 'static,
    {
        let Some(handle) = cx.try_global::<TokioRuntime>().map(TokioRuntime::handle) else {
            return Task::ready(Err(BridgeError::RuntimeMissing));
        };

        let (tx, rx) = futures::channel::oneshot::channel::<T>();
        let join = handle.spawn(async move {
            let value = future.await;
            let _ = tx.send(value);
        });
        let guard = AbortOnDrop(join);

        cx.background_executor().spawn(async move {
            let _abort_guard = guard;
            rx.await.map_err(|_| BridgeError::Cancelled)
        })
    }
}

pub fn spawn_dirty_event_listener<F>(
    receiver: async_channel::Receiver<DirtyEvent>,
    cx: &App,
    mut on_batch: F,
) -> Task<()>
where
    F: FnMut(Vec<DirtyEvent>, &mut App) + 'static,
{
    cx.spawn(async move |cx| {
        while let Ok(first) = receiver.recv().await {
            let mut batch = vec![first];
            while let Ok(extra) = receiver.try_recv() {
                batch.push(extra);
            }
            cx.update(|cx| on_batch(batch, cx));
        }
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BackendError {
    NotFound(String),
    Failed(String),
}

impl BackendError {
    /// The text to show in the app.
    pub fn message(&self) -> &str {
        match self {
            Self::NotFound(message) | Self::Failed(message) => message,
        }
    }
}

impl fmt::Display for BackendError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.message())
    }
}

impl std::error::Error for BackendError {}

/// Why the local cache stays: nothing but this Mac knows about these changes yet.
pub(crate) const CACHE_HAS_PENDING_CHANGES: &str =
    "Finish sending or syncing pending changes before clearing the local cache.";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum MailboxScope {
    #[default]
    UnifiedInbox,
    UnifiedDone,
    UnifiedSnoozed,
    UnifiedSent,
    UnifiedDrafts,
    UnifiedSpam,
    UnifiedTrash,
    AccountInbox(AccountId),
    AccountCollection(AccountId, CollectionId),
}

impl MailboxScope {
    pub fn supports_inbox_filter(self) -> bool {
        matches!(self, Self::UnifiedInbox | Self::AccountInbox(_))
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::UnifiedInbox => "Inbox",
            Self::UnifiedDone => "Done (Archived)",
            Self::UnifiedSnoozed => "Snoozed",
            Self::UnifiedSent => "Sent",
            Self::UnifiedDrafts => "Drafts",
            Self::UnifiedSpam => "Spam",
            Self::UnifiedTrash => "Trash",
            Self::AccountInbox(_) => "Account Inbox",
            Self::AccountCollection(_, _) => "Folder",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum SearchChip {
    From(String),
    IsDone,
    IsUnread,
    HasAttachment,
    HasInvite,
}

impl SearchChip {
    pub fn display_label(&self) -> String {
        match self {
            Self::From(sender) => format!("from:{sender}"),
            Self::IsDone => "is:done".to_string(),
            Self::IsUnread => "is:unread".to_string(),
            Self::HasAttachment => "has:attachment".to_string(),
            Self::HasInvite => "has:invite".to_string(),
        }
    }

    pub fn parse_token(token: &str) -> Option<Self> {
        let trimmed = token.trim();
        let lower = trimmed.to_ascii_lowercase();
        if let Some(rest) = lower.strip_prefix("from:") {
            let value = trimmed[5..].trim();
            if !value.is_empty() && !rest.is_empty() {
                return Some(Self::From(value.to_string()));
            }
            return None;
        }
        match lower.as_str() {
            "is:done" | "is:archived" => Some(Self::IsDone),
            "is:unread" => Some(Self::IsUnread),
            "has:attachment" | "has:attachments" => Some(Self::HasAttachment),
            "has:invite" | "has:calendar" => Some(Self::HasInvite),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ThreadListQuery {
    pub scope: MailboxScope,
    pub inbox_filter: InboxFilterMode,
    pub search_chips: Vec<SearchChip>,
    pub free_text: String,
}

/// What the user asks AI Chat.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChatQuestion {
    pub text: String,
    pub images: Vec<PendingChatImage>,
}

#[derive(Debug, Clone)]
pub struct MessageDetail {
    pub message: Message,
    pub ast: EmailAst,
}

/// What the conversation list says about one message.
#[derive(Debug, Clone, PartialEq)]
pub struct MessageSummary {
    pub id: MessageId,
    pub from: Vec<EmailAddress>,
    pub snippet: String,
    pub sent_at: DateTime<Utc>,
    pub is_unread: bool,
    pub is_draft: bool,
    pub has_attachments: bool,
    pub has_invite: bool,
}

impl MessageSummary {
    /// `attachments` are those of the whole thread.
    pub(crate) fn of(message: &Message, attachments: &[AttachmentMeta], has_invite: bool) -> Self {
        let mut files = attachments.iter().filter(|file| !file.is_inline);
        Self {
            id: message.id,
            from: message.from.clone(),
            snippet: message.novel_snippet.clone(),
            sent_at: message.sent_at,
            is_unread: message.is_unread,
            is_draft: message.is_draft,
            has_attachments: files.any(|file| file.message_id == message.id),
            has_invite,
        }
    }
}

#[derive(Debug, Clone)]
pub struct ThreadDetail {
    pub summary: ThreadSummary,
    pub messages: Vec<MessageDetail>,
    pub attachments: Vec<AttachmentMeta>,
    pub correlated_invite: Option<CorrelatedInviteVm>,
}

#[derive(Debug, Clone)]
pub struct CalendarEventCardVm {
    pub event_id: EventId,
    pub calendar_id: CalendarId,
    pub account_id: AccountId,
    pub ical_uid: String,
    /// Which occurrence of a repeating event this is. `None` when the event does not repeat.
    pub recurrence_id_utc: Option<DateTime<Utc>>,
    pub remote_id_or_href: String,
    pub remote_etag: Option<String>,
    pub summary: String,
    pub description: String,
    pub location: Option<String>,
    pub conference_url: Option<String>,
    pub start_utc: DateTime<Utc>,
    pub end_utc: DateTime<Utc>,
    pub is_all_day: bool,
    pub calendar_color_hex: u32,
    pub calendar_name: String,
    pub is_writable: bool,
    pub is_recurring: bool,
    pub rrule_text: Option<String>,
    pub sequence: i32,
    pub organizer: Option<EmailAddress>,
    pub self_rsvp: Option<RsvpStatus>,
    pub attendees: Vec<EventAttendee>,
}

#[derive(Debug, Clone)]
pub struct CalendarConflictVm {
    pub event_id: EventId,
    pub calendar_id: CalendarId,
    pub account_id: AccountId,
    pub ical_uid: String,
    pub summary: String,
    pub start_utc: DateTime<Utc>,
    pub end_utc: DateTime<Utc>,
    pub calendar_color_hex: u32,
    pub location: Option<String>,
    pub conference_url: Option<String>,
}

#[derive(Debug, Clone)]
pub struct CorrelatedInviteVm {
    pub ical_uid: String,
    pub summary: String,
    pub start_utc: DateTime<Utc>,
    pub end_utc: DateTime<Utc>,
    pub invite_snapshot_start: DateTime<Utc>,
    pub invite_snapshot_end: DateTime<Utc>,
    pub updated_on_calendar: bool,
    pub calendar_sequence: Option<i32>,
    pub invite_sequence: i32,
    pub location: Option<String>,
    pub conference_url: Option<String>,
    pub organizer: Option<EmailAddress>,
    pub rrule_summary: Option<String>,
    pub is_recurring: bool,
    pub self_rsvp: Option<RsvpStatus>,
    /// The organizer called the event off, or took the user off the guest list.
    pub is_cancelled: bool,
    /// The answer has not reached the organizer yet.
    pub is_reply_waiting: bool,
    pub event_id: Option<EventId>,
    pub calendar_id: Option<CalendarId>,
    pub account_id: AccountId,
    pub source_message_id: Option<MessageId>,
    pub attendees: Vec<EventAttendee>,
    pub conflicts: Vec<CalendarConflictVm>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CalendarEventUpsertRequest {
    /// The calendar the event ends up in.
    pub account_id: AccountId,
    pub calendar_id: CalendarId,
    /// The occurrence being edited, or `None` for a new event.
    pub existing: Option<CalendarEventRef>,
    pub scope: RecurrenceScope,
    pub summary: String,
    pub description: String,
    pub location: Option<String>,
    pub conference_url: Option<String>,
    /// UTC midnights for an all-day event, with an exclusive end.
    pub start_utc: DateTime<Utc>,
    pub end_utc: DateTime<Utc>,
    pub is_all_day: bool,
    pub rrule: Option<String>,
    pub guests: Vec<EmailAddress>,
}

#[derive(Debug, Clone)]
pub struct CalendarRsvpAction {
    pub account_id: AccountId,
    pub calendar_id: CalendarId,
    pub event_id: EventId,
    pub ical_uid: String,
    pub sequence: i32,
    pub scope: RecurrenceScope,
    pub response: RsvpStatus,
    pub source_message_id: Option<MessageId>,
}

/// An answer to the invitation in a mail, which needs no calendar.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InviteRsvpAction {
    pub account_id: AccountId,
    pub message_id: MessageId,
    pub ical_uid: String,
    pub response: RsvpStatus,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UndoAction {
    SetDone {
        is_done: bool,
    },
    SetPinned {
        previous_pinned: bool,
    },
    SetStarred {
        is_starred: bool,
    },
    SetUnread {
        is_unread: bool,
    },
    Snooze,
    SetMuted {
        previous_muted: bool,
        restore_to_inbox: bool,
    },
    Trash {
        restore_to_inbox: bool,
    },
    Untrash,
    /// A move to another folder, Spam included. `to` is unknown when the folder was just made.
    /// `message_ids` are those that moved, because the move can merge their thread into another.
    Refile {
        from: CollectionId,
        to: Option<CollectionId>,
        message_ids: Vec<MessageId>,
    },
}

#[derive(Debug, Clone)]
pub struct UndoReceipt {
    pub mutation_id: MutationId,
    pub label: SharedString,
    pub action: UndoAction,
    pub op: OutboxOp,
    pub previous_summary: ThreadSummary,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ComposerDraftPayload {
    pub account_id: AccountId,
    pub draft_message_id: Option<MessageId>,
    pub thread_id: Option<ThreadId>,
    pub mode: ComposeMode,
    pub to: Vec<EmailAddress>,
    pub cc: Vec<EmailAddress>,
    pub bcc: Vec<EmailAddress>,
    pub subject: String,
    pub in_reply_to: Option<String>,
    pub references: Vec<String>,
    pub markdown_body: String,
    pub html_body: Option<String>,
    pub signature_html: Option<String>,
    pub quoted_context: Option<QuotedReplyContext>,
    pub attachments: Vec<OutgoingAttachment>,
}

impl ComposerDraftPayload {
    /// The message this draft becomes when `account` sends it.
    pub fn compose_request(
        &self,
        account: &Account,
        date: DateTime<Utc>,
    ) -> MarkdownComposeRequest {
        MarkdownComposeRequest {
            mode: self.mode,
            message_id: None,
            from: account.outbound_email_address(),
            to: self.to.clone(),
            cc: self.cc.clone(),
            bcc: self.bcc.clone(),
            reply_to: Vec::new(),
            subject: self.subject.clone(),
            date: Some(date),
            in_reply_to: self.in_reply_to.clone(),
            references: self.references.clone(),
            markdown_body: self.markdown_body.clone(),
            html_body: self.html_body.clone(),
            signature_html: self.signature_html.clone(),
            quoted_context: self.quoted_context.clone(),
            inline_resources: Vec::new(),
            attachments: self.attachments.clone(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DraftSavedReceipt {
    pub draft_message_id: MessageId,
    pub thread_id: ThreadId,
}

#[derive(Debug, Clone)]
pub struct SendQueuedReceipt {
    pub mutation_id: MutationId,
    pub account_id: AccountId,
    pub rfc_message_id: String,
    pub not_before: DateTime<Utc>,
    pub hold_duration_secs: u16,
    pub draft: ComposerDraftPayload,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StagedAttachmentPreview {
    pub attachment_id: AttachmentId,
    pub nfc_filename: String,
    pub mime_type: String,
    pub local_path: PathBuf,
}

pub trait QuickLookPresenter: Send + Sync + 'static {
    /// The error tells the user why the files did not open.
    fn present_files(
        &self,
        items: &[StagedAttachmentPreview],
        selected_index: usize,
    ) -> Result<(), String>;
}

pub struct QuickLookHost {
    presenter: Arc<dyn QuickLookPresenter>,
}

impl Global for QuickLookHost {}

impl QuickLookHost {
    pub fn configure(presenter: Arc<dyn QuickLookPresenter>, cx: &mut App) {
        cx.set_global(Self { presenter });
    }

    pub fn present_files(
        items: &[StagedAttachmentPreview],
        selected_index: usize,
        cx: &App,
    ) -> Result<(), String> {
        let Some(host) = cx.try_global::<Self>() else {
            return Ok(());
        };
        host.presenter.present_files(items, selected_index)
    }
}

/// Where an account's mail and calendars live. Saved next to its password.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct AccountServers {
    pub imap_host: String,
    pub imap_port: u16,
    pub smtp_host: String,
    pub smtp_port: u16,
    pub caldav_url: Option<String>,
    /// The sign-in name, when it is not the email address.
    #[serde(default)]
    pub username: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AccountSyncDetails {
    pub last_synced_at: Option<DateTime<Utc>>,
    pub pending_changes: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AccountVerificationError {
    Connection(ConnectionProbeError),
    Backend(BackendError),
}

impl fmt::Display for AccountVerificationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Connection(err) => err.fmt(f),
            Self::Backend(err) => f.write_str(err.message()),
        }
    }
}

impl std::error::Error for AccountVerificationError {}

/// A running connection check. Dropping it cancels the check.
pub type ConnectionProbe =
    BoxFuture<'static, Result<ConnectionProbeReport, AccountVerificationError>>;

pub type ConnectionVerifier =
    Arc<dyn Fn(ImapCalDavAccountRequest) -> ConnectionProbe + Send + Sync>;

#[derive(Clone, PartialEq, Eq)]
pub struct ImapCalDavAccountRequest {
    pub display_name: String,
    pub send_as_name: Option<String>,
    pub email: String,
    /// The sign-in name, when it is not the email address.
    pub username: Option<String>,
    pub imap_host: String,
    pub imap_port: u16,
    pub smtp_host: String,
    pub smtp_port: u16,
    pub caldav_url: Option<String>,
    pub app_password: String,
}

impl ImapCalDavAccountRequest {
    pub fn outbound_sender_name(&self) -> Option<&str> {
        match self.send_as_name.as_deref() {
            Some(raw) => {
                let trimmed = raw.trim();
                (!trimmed.is_empty()).then_some(trimmed)
            }
            None => {
                let trimmed = self.display_name.trim();
                if trimmed.is_empty() || trimmed.eq_ignore_ascii_case(self.email.trim()) {
                    None
                } else {
                    Some(trimmed)
                }
            }
        }
    }

    pub fn servers(&self) -> AccountServers {
        let filled = |value: &Option<String>| {
            value
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_string)
        };
        AccountServers {
            imap_host: self.imap_host.trim().to_string(),
            imap_port: self.imap_port,
            smtp_host: self.smtp_host.trim().to_string(),
            smtp_port: self.smtp_port,
            caldav_url: filled(&self.caldav_url),
            username: filled(&self.username),
        }
    }
}

impl fmt::Debug for ImapCalDavAccountRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ImapCalDavAccountRequest")
            .field("display_name", &self.display_name)
            .field("send_as_name", &self.send_as_name)
            .field("email", &self.email)
            .field("username", &self.username)
            .field("imap_host", &self.imap_host)
            .field("imap_port", &self.imap_port)
            .field("smtp_host", &self.smtp_host)
            .field("smtp_port", &self.smtp_port)
            .field("caldav_url", &self.caldav_url)
            .field("app_password", &"[REDACTED]")
            .finish()
    }
}

pub type ImapCalDavRegistrationHook =
    Arc<dyn Fn(&Account, &ImapCalDavAccountRequest) -> Result<(), BackendError> + Send + Sync>;

#[derive(Clone, Default)]
pub struct GoogleCalendarOAuthRequest {
    pub account_id: Option<AccountId>,
    pub email: String,
    pub custom_client: Option<GoogleOAuthClientConfig>,
    pub scopes: GoogleOAuthScopes,
}

impl fmt::Debug for GoogleCalendarOAuthRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GoogleCalendarOAuthRequest")
            .field("account_id", &self.account_id)
            .field("email", &self.email)
            .field("custom_client", &self.custom_client)
            .field("scopes", &self.scopes)
            .finish()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OAuthProviderKind {
    Google,
    Microsoft,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct AccountServiceStatus {
    pub mail_enabled: bool,
    pub calendar_enabled: bool,
    pub mail_uses_google_oauth: bool,
    pub calendar_uses_google_oauth: bool,
}

impl AccountServiceStatus {
    pub fn uses_google_oauth(self) -> bool {
        self.mail_uses_google_oauth || self.calendar_uses_google_oauth
    }

    pub fn google_services(self) -> GoogleSignInServices {
        GoogleSignInServices {
            mail: self.mail_uses_google_oauth,
            calendar: self.calendar_uses_google_oauth,
        }
    }
}

#[derive(Clone, Default)]
pub struct MicrosoftOAuthRequest {
    pub account_id: Option<AccountId>,
    pub email: String,
    pub custom_client: Option<MicrosoftOAuthClientConfig>,
    pub scopes: MicrosoftOAuthScopes,
}

impl fmt::Debug for MicrosoftOAuthRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MicrosoftOAuthRequest")
            .field("account_id", &self.account_id)
            .field("email", &self.email)
            .field("custom_client", &self.custom_client)
            .field("scopes", &self.scopes)
            .finish()
    }
}

#[derive(Clone)]
pub struct MicrosoftOAuthOutcome {
    pub email: String,
    pub display_name: Option<String>,
    pub services: GoogleSignInServices,
    pub mailbox_count: Option<usize>,
    pub calendar_count: usize,
    pub credentials: MicrosoftOAuthCredentials,
}

impl fmt::Debug for MicrosoftOAuthOutcome {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MicrosoftOAuthOutcome")
            .field("email", &self.email)
            .field("display_name", &self.display_name)
            .field("services", &self.services)
            .field("mailbox_count", &self.mailbox_count)
            .field("calendar_count", &self.calendar_count)
            .field("credentials", &self.credentials)
            .finish()
    }
}

pub struct MicrosoftOAuthSession {
    pub authorize_url: String,
    pub cancel: CancellationToken,
    pub completion: BoxFuture<'static, Result<MicrosoftOAuthOutcome, BackendError>>,
}

#[derive(Clone)]
pub struct GoogleCalendarOAuthOutcome {
    pub email: String,
    pub display_name: Option<String>,
    pub caldav_url: String,
    pub services: GoogleSignInServices,
    pub mailbox_count: Option<usize>,
    pub calendar_count: usize,
    pub credentials: CalDavOAuthCredentials,
}

impl fmt::Debug for GoogleCalendarOAuthOutcome {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GoogleCalendarOAuthOutcome")
            .field("email", &self.email)
            .field("display_name", &self.display_name)
            .field("caldav_url", &self.caldav_url)
            .field("services", &self.services)
            .field("mailbox_count", &self.mailbox_count)
            .field("calendar_count", &self.calendar_count)
            .field("credentials", &self.credentials)
            .finish()
    }
}

pub struct GoogleCalendarOAuthSession {
    pub authorize_url: String,
    pub cancel: CancellationToken,
    pub completion: BoxFuture<'static, Result<GoogleCalendarOAuthOutcome, BackendError>>,
}

/// What an AI feature works out. Dropping it stops the request, also at the provider.
pub type AiAnswer<T> = BoxFuture<'static, Result<T, AiError>>;

/// A sign-in to ChatGPT that goes on in the browser. Dropping `completion` gives it up.
pub struct ChatGptSignInSession {
    pub authorize_url: String,
    pub completion: AiAnswer<ChatGptAccountStatus>,
}

fn ai_is_off<T>() -> AiAnswer<T>
where
    T: Send + 'static,
{
    Box::pin(std::future::ready(Err(AiError::Disabled)))
}

fn no_ai_here() -> BackendError {
    BackendError::Failed("AI is not available here".to_string())
}

pub use pigeon_core::model::PushTransportMode;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccountTransportDiagnostic {
    pub account_id: AccountId,
    pub provider: ProviderKind,
    pub push_mode: PushTransportMode,
    pub sync_state: SyncState,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeveloperDiagnostics {
    pub is_alpha_build: bool,
    pub app_version: String,
    pub data_dir: Option<PathBuf>,
    pub sqlite_bytes: u64,
    pub blobs_bytes: u64,
    pub total_messages: usize,
    pub hydrated_messages: usize,
    pub header_only_messages: usize,
    pub pending_outbox_mutations: usize,
    pub accounts: Vec<AccountTransportDiagnostic>,
}

pub fn parse_info_plist_short_version(plist_bytes: &[u8]) -> Option<String> {
    let text = std::str::from_utf8(plist_bytes).ok()?;
    let key_tag = "<key>CFBundleShortVersionString</key>";
    let key_idx = text.find(key_tag)?;
    let after_key = text[key_idx + key_tag.len()..].trim_start();
    let after_open = after_key.strip_prefix("<string>")?;
    let end_idx = after_open.find("</string>")?;
    let version = after_open[..end_idx].trim();
    (!version.is_empty()).then(|| version.to_string())
}

pub fn running_app_version() -> String {
    if let Ok(exe) = std::env::current_exe()
        && let Some(contents_dir) = exe.parent().and_then(std::path::Path::parent)
        && let Ok(bytes) = std::fs::read(contents_dir.join("Info.plist"))
        && let Some(version) = parse_info_plist_short_version(&bytes)
    {
        return version;
    }
    if let Some(version) = option_env!("PIGEON_APP_VERSION")
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return version.to_string();
    }
    env!("CARGO_PKG_VERSION").to_string()
}

pub fn is_alpha_version(version: &str) -> bool {
    version.to_ascii_lowercase().contains("-alpha")
}

pub fn default_is_alpha_build() -> bool {
    is_alpha_version(&running_app_version()) || cfg!(debug_assertions)
}

pub trait MailUiBackend: Send + Sync + 'static {
    fn accounts(&self) -> Vec<Account>;
    fn mail_accounts(&self) -> Vec<Account> {
        self.accounts()
            .into_iter()
            .filter(|account| account.settings.mail_enabled)
            .collect()
    }
    fn account_services(&self, account_id: AccountId) -> AccountServiceStatus {
        let mail_enabled = self
            .accounts()
            .into_iter()
            .find(|account| account.id == account_id)
            .is_some_and(|account| account.settings.mail_enabled);
        let calendar_enabled = self
            .account_servers(account_id)
            .is_some_and(|servers| servers.caldav_url.is_some())
            || self.has_microsoft_calendar_oauth(account_id);
        AccountServiceStatus {
            mail_enabled,
            calendar_enabled,
            mail_uses_google_oauth: self.has_google_mail_oauth(account_id),
            calendar_uses_google_oauth: self.has_google_calendar_oauth(account_id),
        }
    }
    fn account_oauth_provider(&self, account_id: AccountId) -> Option<OAuthProviderKind> {
        if self.has_microsoft_mail_oauth(account_id)
            || self.has_microsoft_calendar_oauth(account_id)
        {
            Some(OAuthProviderKind::Microsoft)
        } else if self.has_google_mail_oauth(account_id)
            || self.has_google_calendar_oauth(account_id)
        {
            Some(OAuthProviderKind::Google)
        } else {
            None
        }
    }
    fn microsoft_account_services(&self, account_id: AccountId) -> GoogleSignInServices {
        GoogleSignInServices {
            mail: self.has_microsoft_mail_oauth(account_id),
            calendar: self.has_microsoft_calendar_oauth(account_id),
        }
    }
    fn microsoft_reconnect_scopes(&self, account_id: AccountId) -> MicrosoftOAuthScopes {
        MicrosoftOAuthScopes::from_services(self.microsoft_account_services(account_id))
            .unwrap_or(MicrosoftOAuthScopes::MailAndCalendar)
    }
    fn google_reconnect_scopes(&self, account_id: AccountId) -> GoogleOAuthScopes {
        let status = self.account_services(account_id);
        GoogleOAuthScopes::from_services(status.google_services())
            .unwrap_or(GoogleOAuthScopes::MailAndCalendar)
    }
    fn collections(&self, account_id: Option<AccountId>) -> Vec<Collection>;
    fn folder_counts(&self) -> MailboxFolderCounts;
    /// The first page of a thread list.
    fn list_threads(&self, query: &ThreadListQuery) -> Vec<ThreadSummary>;
    /// One page of a thread list. Pass the cursor a page came with to get the next one.
    fn list_threads_page(
        &self,
        query: &ThreadListQuery,
        cursor: Option<&ThreadPageCursor>,
    ) -> ThreadListPage {
        ThreadListPage {
            items: match cursor {
                Some(_) => Vec::new(),
                None => self.list_threads(query),
            },
            next_cursor: None,
        }
    }
    /// Asks the servers for mail that is older than what a thread list holds. It arrives like new
    /// mail does.
    fn load_older_mail(&self, _query: &ThreadListQuery) {}
    fn thread_summary(&self, thread_id: ThreadId) -> Option<ThreadSummary> {
        self.load_thread_detail(thread_id)
            .map(|detail| detail.summary)
    }
    /// The folder a thread is filed in.
    fn home_folder(&self, _thread_id: ThreadId) -> Option<CollectionId> {
        None
    }
    /// A message that only has its headers here is downloaded in the background. The thread then
    /// changes, as [`Self::subscribe_dirty`] tells.
    fn load_thread_detail(&self, thread_id: ThreadId) -> Option<ThreadDetail>;
    /// The messages of a thread, the oldest first. It downloads what is missing like
    /// [`Self::load_thread_detail`], but does not read the bodies, so it is quick enough to follow
    /// every change.
    fn thread_messages(&self, thread_id: ThreadId) -> Vec<MessageSummary> {
        let Some(detail) = self.load_thread_detail(thread_id) else {
            return Vec::new();
        };
        let messages = detail.messages.iter().map(|it| {
            let has_invite = it.ast.calendar_banner.is_some();
            MessageSummary::of(&it.message, &detail.attachments, has_invite)
        });
        messages.collect()
    }
    fn image_proxy(&self) -> Option<RemoteImageProxy> {
        None
    }
    fn load_message_cid_resources(
        &self,
        _message_id: MessageId,
    ) -> HashMap<String, InlineCidResource> {
        HashMap::new()
    }
    /// The HTML of a message as its sender wrote it, for the sandboxed Original HTML view. `None`
    /// when this Mac only has a cleaned copy.
    fn load_original_html(&self, _message_id: MessageId) -> Option<String> {
        None
    }
    fn calendars(&self) -> Vec<Calendar> {
        Vec::new()
    }
    fn set_calendar_visible(
        &self,
        _calendar_id: CalendarId,
        _visible: bool,
    ) -> Result<(), BackendError> {
        Ok(())
    }
    fn list_calendar_occurrences(
        &self,
        _window_start: DateTime<Utc>,
        _window_end: DateTime<Utc>,
        _visible_only: bool,
    ) -> Vec<CalendarEventCardVm> {
        Vec::new()
    }
    /// Up to 3 distinct visible calendar accent colors (`0xRRGGBB`) for each local date in
    /// `start_date..=end_date` that has at least one occurrence (including recurring and multi-day
    /// events).
    fn calendar_day_indicators(
        &self,
        start_date: NaiveDate,
        end_date: NaiveDate,
    ) -> BTreeMap<NaiveDate, Vec<u32>> {
        if end_date < start_date {
            return BTreeMap::new();
        }
        let tz = self.display_timezone();
        let (window_start, _) = local_day_bounds(start_date, tz);
        let (_, window_end) = local_day_bounds(end_date, tz);
        let events = self.list_calendar_occurrences(window_start, window_end, true);
        let mut indicators: BTreeMap<NaiveDate, Vec<u32>> = BTreeMap::new();
        for event in events {
            let (first, last) = event_dates(&event, tz);
            let (first, last) = (first.max(start_date), last.min(end_date));
            if last < first {
                continue;
            }
            let mut day = first;
            while day <= last {
                let colors = indicators.entry(day).or_default();
                if colors.len() < 3 && !colors.contains(&event.calendar_color_hex) {
                    colors.push(event.calendar_color_hex);
                }
                match day.succ_opt() {
                    Some(next) => day = next,
                    None => break,
                }
            }
        }
        indicators
    }
    /// The occurrences on visible calendars between two times, with the alarms their events bring.
    fn list_occurrence_alarms(
        &self,
        window_start: DateTime<Utc>,
        window_end: DateTime<Utc>,
    ) -> Vec<OccurrenceAlarms> {
        self.list_calendar_occurrences(window_start, window_end, true)
            .into_iter()
            .map(|event| OccurrenceAlarms {
                event,
                alarms: Vec::new(),
            })
            .collect()
    }
    fn find_calendar_conflicts(
        &self,
        _window_start: DateTime<Utc>,
        _window_end: DateTime<Utc>,
        _exclude_ical_uid: Option<&str>,
    ) -> Vec<CalendarConflictVm> {
        Vec::new()
    }
    fn upsert_calendar_event(
        &self,
        _req: CalendarEventUpsertRequest,
    ) -> Result<CalendarUndoReceipt, BackendError> {
        Err(BackendError::Failed(
            "calendar event editing not configured".to_string(),
        ))
    }
    fn delete_calendar_event(
        &self,
        _event: &CalendarEventRef,
        _scope: RecurrenceScope,
    ) -> Result<CalendarUndoReceipt, BackendError> {
        Err(BackendError::Failed(
            "calendar event deletion not configured".to_string(),
        ))
    }
    /// Applies an edit to an occurrence of a series and to all that follow. The occurrences before
    /// it stay as they are, in a series that now ends there.
    fn change_following_events(
        &self,
        _req: CalendarEventUpsertRequest,
    ) -> Result<CalendarUndoReceipt, BackendError> {
        Err(BackendError::Failed(
            "calendar event editing not configured".to_string(),
        ))
    }
    /// Removes an occurrence of a series and all that follow.
    fn delete_following_events(
        &self,
        _event: &CalendarEventRef,
    ) -> Result<CalendarUndoReceipt, BackendError> {
        Err(BackendError::Failed(
            "calendar event deletion not configured".to_string(),
        ))
    }
    fn undo_calendar_change(&self, _receipt: &CalendarUndoReceipt) -> Result<(), BackendError> {
        Err(BackendError::Failed(
            "calendar undo not configured".to_string(),
        ))
    }
    fn respond_calendar_rsvp(&self, _req: CalendarRsvpAction) -> Result<RsvpStatus, BackendError> {
        Err(BackendError::Failed(
            "calendar RSVP not configured".to_string(),
        ))
    }
    /// Answers an emailed invitation. The event is added to a calendar the user can edit when the
    /// account has one. Without one the organizer still gets the reply, and the answer is kept.
    fn respond_to_invite(&self, _req: InviteRsvpAction) -> Result<RsvpStatus, BackendError> {
        Err(BackendError::Failed(
            "invitation replies not configured".to_string(),
        ))
    }
    fn set_thread_done(
        &self,
        thread_id: ThreadId,
        is_done: bool,
    ) -> Result<UndoReceipt, BackendError>;
    fn set_thread_pinned(
        &self,
        thread_id: ThreadId,
        is_pinned: bool,
    ) -> Result<UndoReceipt, BackendError>;
    fn set_thread_starred(
        &self,
        thread_id: ThreadId,
        is_starred: bool,
    ) -> Result<UndoReceipt, BackendError>;
    fn set_thread_unread(
        &self,
        thread_id: ThreadId,
        is_unread: bool,
    ) -> Result<UndoReceipt, BackendError>;
    fn snooze_thread(
        &self,
        thread_id: ThreadId,
        wake_at: DateTime<Utc>,
    ) -> Result<UndoReceipt, BackendError>;
    fn set_thread_muted(
        &self,
        thread_id: ThreadId,
        is_muted: bool,
    ) -> Result<UndoReceipt, BackendError>;
    fn trash_thread(&self, thread_id: ThreadId) -> Result<UndoReceipt, BackendError>;
    /// Files a thread in another folder of its account. Sent mail and drafts stay where they are.
    fn move_thread(
        &self,
        _thread_id: ThreadId,
        _collection_id: CollectionId,
    ) -> Result<UndoReceipt, BackendError> {
        Err(BackendError::Failed(
            "Moving to a folder is not supported here".to_string(),
        ))
    }
    /// Moves a thread to Spam, or from Spam back to the inbox.
    fn set_thread_spam(
        &self,
        _thread_id: ThreadId,
        _is_spam: bool,
    ) -> Result<UndoReceipt, BackendError> {
        Err(BackendError::Failed(
            "Marking spam is not supported here".to_string(),
        ))
    }
    /// Deletes a thread on the server too. This cannot be undone.
    fn delete_thread_forever(&self, _thread_id: ThreadId) -> Result<(), BackendError> {
        Err(BackendError::Failed(
            "Deleting forever is not supported here".to_string(),
        ))
    }
    /// Deletes everything in Trash for good, in one account or in all. Returns how many
    /// conversations were in it.
    fn empty_trash(&self, _account_id: Option<AccountId>) -> Result<usize, BackendError> {
        Err(BackendError::Failed(
            "Emptying Trash is not supported here".to_string(),
        ))
    }
    /// Like [`Self::empty_trash`], for Spam.
    fn empty_spam(&self, _account_id: Option<AccountId>) -> Result<usize, BackendError> {
        Err(BackendError::Failed(
            "Emptying Spam is not supported here".to_string(),
        ))
    }
    fn undo_mutation(&self, receipt: &UndoReceipt) -> Result<(), BackendError>;
    /// Marks every conversation in `scope` read, and returns one receipt for each it changed.
    fn mark_scope_all_read(&self, scope: MailboxScope) -> Result<Vec<UndoReceipt>, BackendError> {
        let query = ThreadListQuery {
            scope,
            ..ThreadListQuery::default()
        };
        self.list_threads(&query)
            .into_iter()
            .filter(|thread| thread.unread_count > 0)
            .map(|thread| self.set_thread_unread(thread.id, false))
            .collect()
    }
    /// The complete RFC 5322 source of a message, as the server or the composer produced it.
    fn load_raw_message(&self, message_id: MessageId) -> Result<Vec<u8>, BackendError> {
        Err(BackendError::NotFound(message_id.to_string()))
    }
    fn search_contacts(&self, prefix: &str, limit: usize) -> Vec<ContactFrecency>;
    fn save_draft(&self, draft: ComposerDraftPayload) -> Result<DraftSavedReceipt, BackendError>;
    /// Saves a draft while the user is still writing it. A backend can put off the upload.
    fn autosave_draft(
        &self,
        draft: ComposerDraftPayload,
    ) -> Result<DraftSavedReceipt, BackendError> {
        self.save_draft(draft)
    }
    fn delete_draft(
        &self,
        account_id: AccountId,
        draft_message_id: MessageId,
    ) -> Result<(), BackendError>;
    fn enqueue_send(
        &self,
        draft: ComposerDraftPayload,
        hold_duration_secs: Option<u16>,
    ) -> Result<SendQueuedReceipt, BackendError>;
    fn cancel_undo_send(&self, mutation_id: MutationId) -> Result<bool, BackendError>;
    fn flush_due_sends(&self) -> Result<usize, BackendError>;
    fn has_pending_hold_sends(&self) -> bool;
    fn has_pending_or_active_sends(&self) -> bool {
        self.has_pending_hold_sends()
    }
    /// How many sent messages no server has accepted yet, also while they wait for the network.
    fn unsent_message_count(&self) -> usize {
        usize::from(self.has_pending_hold_sends())
    }
    /// Sends held mail now and waits until every account has gone through its changes. Mail that a
    /// server could not be reached for stays unsent.
    fn finish_sending(&self) -> BoxFuture<'static, ()> {
        if let Err(err) = self.flush_all_holds_on_quit() {
            tracing::warn!(error = %err, "could not send held mail");
        }
        Box::pin(std::future::ready(()))
    }
    fn flush_all_holds_on_quit(&self) -> Result<usize, BackendError>;
    fn sender_preference(&self, sender_email_or_domain: &str) -> SenderPreference;
    fn set_sender_preference(&self, pref: SenderPreference) -> Result<(), BackendError>;
    /// The senders and domains whose remote images always load, in alphabetical order.
    fn trusted_image_senders(&self) -> Vec<String> {
        Vec::new()
    }
    fn trigger_sync(&self, account_id: Option<AccountId>) -> Result<(), BackendError>;
    /// Forgets the account on this Mac: its local mail, calendars, and saved passwords.
    fn remove_account(&self, _account_id: AccountId) -> Result<(), BackendError> {
        Err(BackendError::Failed(
            "Removing accounts is not supported here".to_string(),
        ))
    }
    fn add_imap_caldav_account(
        &self,
        _req: ImapCalDavAccountRequest,
    ) -> Result<Account, BackendError> {
        Err(BackendError::Failed(
            "IMAP/SMTP + CalDAV account registration is not configured".to_string(),
        ))
    }
    /// Signs in to the servers in `req` without saving anything. With `existing`, a blank app
    /// password means the one already saved for that account.
    fn verify_account_connection(
        &self,
        _req: ImapCalDavAccountRequest,
        _existing: Option<AccountId>,
    ) -> ConnectionProbe {
        Box::pin(std::future::ready(Err(AccountVerificationError::Backend(
            BackendError::Failed("Checking accounts is not supported here".to_string()),
        ))))
    }
    /// Changes the name, servers, and password of a connected account and syncs it again. Local
    /// mail stays. A blank app password keeps the saved one, and the email address cannot change.
    fn update_imap_caldav_account(
        &self,
        _account_id: AccountId,
        _req: ImapCalDavAccountRequest,
    ) -> Result<Account, BackendError> {
        Err(BackendError::Failed(
            "Editing accounts is not supported here".to_string(),
        ))
    }
    /// Updates an account's in-app label (`display_name`) and outbound `send_as_name` independently.
    fn update_account_identity(
        &self,
        _account_id: AccountId,
        _display_name: String,
        _send_as_name: Option<String>,
    ) -> Result<Account, BackendError> {
        Err(BackendError::Failed(
            "Updating account identity is not supported here".to_string(),
        ))
    }
    fn signature_templates(&self) -> Vec<SignatureTemplate> {
        Vec::new()
    }
    fn upsert_signature_template(
        &self,
        _template: SignatureTemplate,
    ) -> Result<SignatureTemplate, BackendError> {
        Err(BackendError::Failed(
            "Signature templates are not supported here".to_string(),
        ))
    }
    fn delete_signature_template(&self, _template_id: &str) -> Result<bool, BackendError> {
        Err(BackendError::Failed(
            "Signature templates are not supported here".to_string(),
        ))
    }
    fn set_account_default_signatures(
        &self,
        _account_id: AccountId,
        _default_new_signature_id: Option<String>,
        _default_reply_signature_id: Option<String>,
    ) -> Result<Account, BackendError> {
        Err(BackendError::Failed(
            "Account signature defaults are not supported here".to_string(),
        ))
    }
    /// Replaces the settings of a connected account. Its sync picks up a new number of messages to
    /// download ahead.
    fn save_account_settings(
        &self,
        _account_id: AccountId,
        _settings: AccountSettings,
    ) -> Result<Account, BackendError> {
        Err(BackendError::Failed(
            "Account settings are not supported here".to_string(),
        ))
    }
    fn account_servers(&self, _account_id: AccountId) -> Option<AccountServers> {
        None
    }
    fn autodiscover_domain(
        &self,
        _domain: String,
    ) -> BoxFuture<'static, Result<Option<DetectedProvider>, BackendError>> {
        Box::pin(std::future::ready(Ok(None)))
    }
    fn has_default_google_calendar_oauth_client(&self) -> bool {
        false
    }
    fn has_google_calendar_oauth(&self, _account_id: AccountId) -> bool {
        false
    }
    fn has_google_mail_oauth(&self, _account_id: AccountId) -> bool {
        false
    }
    fn start_google_calendar_oauth(
        &self,
        _request: GoogleCalendarOAuthRequest,
    ) -> BoxFuture<'static, Result<GoogleCalendarOAuthSession, BackendError>> {
        Box::pin(std::future::ready(Err(BackendError::Failed(
            "Google Calendar sign-in is not supported here".to_string(),
        ))))
    }
    fn begin_google_sign_in(
        &self,
        login_hint: Option<String>,
        services: GoogleSignInServices,
    ) -> BoxFuture<'static, Result<GoogleCalendarOAuthSession, BackendError>> {
        let Some(scopes) = GoogleOAuthScopes::from_services(services) else {
            return Box::pin(std::future::ready(Err(BackendError::Failed(
                "Choose at least Mail or Calendar to connect.".to_string(),
            ))));
        };
        self.start_google_calendar_oauth(GoogleCalendarOAuthRequest {
            account_id: None,
            email: login_hint.unwrap_or_default(),
            custom_client: None,
            scopes,
        })
    }
    fn add_google_oauth_account(
        &self,
        display_name: String,
        email: String,
        credentials: CalDavOAuthCredentials,
    ) -> Result<Account, BackendError> {
        self.add_google_oauth_account_with_services(
            display_name,
            email,
            credentials,
            GoogleSignInServices::ALL,
        )
    }
    fn add_google_oauth_account_with_services(
        &self,
        _display_name: String,
        _email: String,
        _credentials: CalDavOAuthCredentials,
        _services: GoogleSignInServices,
    ) -> Result<Account, BackendError> {
        Err(BackendError::Failed(
            "Google sign-in is not supported here".to_string(),
        ))
    }
    fn attach_google_oauth_services(
        &self,
        _account_id: AccountId,
        _credentials: CalDavOAuthCredentials,
        _services: GoogleSignInServices,
    ) -> Result<(), BackendError> {
        Err(BackendError::Failed(
            "Google sign-in is not supported here".to_string(),
        ))
    }
    fn attach_google_calendar_oauth(
        &self,
        account_id: AccountId,
        credentials: CalDavOAuthCredentials,
    ) -> Result<(), BackendError> {
        self.attach_google_oauth_services(
            account_id,
            credentials,
            GoogleSignInServices::CALENDAR_ONLY,
        )
    }
    fn attach_google_mail_oauth(
        &self,
        account_id: AccountId,
        credentials: CalDavOAuthCredentials,
    ) -> Result<(), BackendError> {
        self.attach_google_oauth_services(account_id, credentials, GoogleSignInServices::MAIL_ONLY)
    }
    fn disconnect_google_calendar_oauth(&self, _account_id: AccountId) -> Result<(), BackendError> {
        Err(BackendError::Failed(
            "Google Calendar sign-in is not supported here".to_string(),
        ))
    }
    fn disconnect_google_mail_oauth(&self, _account_id: AccountId) -> Result<(), BackendError> {
        Err(BackendError::Failed(
            "Google sign-in is not supported here".to_string(),
        ))
    }
    /// The next sign-in uses the OAuth clients that `env` has.
    fn use_oauth_clients_of(&self, _env: &PigeonEnv) {}
    fn microsoft_sign_in_configured(&self) -> bool {
        false
    }
    fn has_microsoft_mail_oauth(&self, _account_id: AccountId) -> bool {
        false
    }
    fn has_microsoft_calendar_oauth(&self, _account_id: AccountId) -> bool {
        false
    }
    fn start_microsoft_oauth(
        &self,
        _request: MicrosoftOAuthRequest,
    ) -> BoxFuture<'static, Result<MicrosoftOAuthSession, BackendError>> {
        Box::pin(std::future::ready(Err(BackendError::Failed(
            "Microsoft sign-in is not supported here".to_string(),
        ))))
    }
    fn begin_microsoft_sign_in(
        &self,
        login_hint: Option<String>,
        services: GoogleSignInServices,
    ) -> BoxFuture<'static, Result<MicrosoftOAuthSession, BackendError>> {
        let Some(scopes) = MicrosoftOAuthScopes::from_services(services) else {
            return Box::pin(std::future::ready(Err(BackendError::Failed(
                "Choose at least Mail or Calendar to connect.".to_string(),
            ))));
        };
        self.start_microsoft_oauth(MicrosoftOAuthRequest {
            account_id: None,
            email: login_hint.unwrap_or_default(),
            custom_client: None,
            scopes,
        })
    }
    fn add_microsoft_oauth_account(
        &self,
        display_name: String,
        email: String,
        credentials: MicrosoftOAuthCredentials,
    ) -> Result<Account, BackendError> {
        self.add_microsoft_oauth_account_with_services(
            display_name,
            email,
            credentials,
            GoogleSignInServices::ALL,
        )
    }
    fn add_microsoft_oauth_account_with_services(
        &self,
        _display_name: String,
        _email: String,
        _credentials: MicrosoftOAuthCredentials,
        _services: GoogleSignInServices,
    ) -> Result<Account, BackendError> {
        Err(BackendError::Failed(
            "Microsoft sign-in is not supported here".to_string(),
        ))
    }
    fn attach_microsoft_oauth_services(
        &self,
        _account_id: AccountId,
        _credentials: MicrosoftOAuthCredentials,
        _services: GoogleSignInServices,
    ) -> Result<(), BackendError> {
        Err(BackendError::Failed(
            "Microsoft sign-in is not supported here".to_string(),
        ))
    }
    fn disconnect_microsoft_calendar_oauth(
        &self,
        _account_id: AccountId,
    ) -> Result<(), BackendError> {
        Err(BackendError::Failed(
            "Microsoft Calendar sign-in is not supported here".to_string(),
        ))
    }
    fn disconnect_microsoft_mail_oauth(&self, _account_id: AccountId) -> Result<(), BackendError> {
        Err(BackendError::Failed(
            "Microsoft sign-in is not supported here".to_string(),
        ))
    }
    fn account_sync_details(&self) -> HashMap<AccountId, AccountSyncDetails> {
        HashMap::new()
    }
    /// Set while the changes of an account wait for its server to be reachable.
    fn outbox_pause(&self, _account_id: AccountId) -> Option<OutboxPause> {
        None
    }
    fn unread_inbox_count(&self) -> usize {
        self.list_threads(&ThreadListQuery::default())
            .iter()
            .filter(|thread| thread.unread_count > 0)
            .count()
    }
    fn stage_attachment_for_preview(
        &self,
        attachment_id: AttachmentId,
    ) -> Result<StagedAttachmentPreview, BackendError> {
        Err(BackendError::NotFound(attachment_id.to_string()))
    }
    fn display_timezone(&self) -> Tz {
        let primary_tz = self
            .calendars()
            .into_iter()
            .find(|c| c.is_primary)
            .map(|c| c.timezone_iana);
        resolve_display_timezone(primary_tz.as_deref())
    }
    fn notify_system_wake(&self) {}
    /// How much the user and the Mac can spare for syncing right now.
    fn set_power_focus(&self, _state: PowerFocusState) {}
    fn sync_states(&self) -> HashMap<AccountId, SyncState>;
    fn active_sync_progress(&self) -> Option<pigeon_core::model::SyncProgress> {
        let mut active: Vec<pigeon_core::model::SyncProgress> = self
            .sync_states()
            .into_values()
            .filter_map(|state| match state {
                SyncState::Syncing {
                    progress: Some(progress),
                } => Some(progress),
                _ => None,
            })
            .collect();
        if active.is_empty() {
            return None;
        }
        if active.len() == 1 {
            return active.pop();
        }
        let mut combined = pigeon_core::model::SyncProgress::default();
        let mut all_have_total = true;
        let mut total_sum = 0u32;
        for item in active {
            if combined.folder.is_none() {
                combined.folder = item.folder;
            }
            combined.synced_messages = combined
                .synced_messages
                .saturating_add(item.synced_messages);
            match item.total_messages {
                Some(total) => total_sum = total_sum.saturating_add(total),
                None => all_have_total = false,
            }
            combined.folders_done = combined.folders_done.saturating_add(item.folders_done);
            combined.folders_total = combined.folders_total.saturating_add(item.folders_total);
        }
        if all_have_total {
            combined.total_messages = Some(total_sum);
        }
        Some(combined)
    }
    fn subscribe_dirty(&self) -> async_channel::Receiver<DirtyEvent>;
    /// Strictly local factory reset: stops sync, wipes local DB, blobs, Keychain entries, and
    /// preferences without ever sending remote deletions to any server.
    fn reset_all_local_data(&self) -> BoxFuture<'static, Result<(), BackendError>> {
        Box::pin(std::future::ready(Err(BackendError::Failed(
            "Local factory reset is not supported here".to_string(),
        ))))
    }
    /// Clears synced local mail and calendar cache while preserving accounts, credentials, and
    /// preferences, then restarts initial sync.
    fn clear_local_sync_cache(&self) -> BoxFuture<'static, Result<(), BackendError>> {
        Box::pin(std::future::ready(Err(BackendError::Failed(
            "Clearing local sync cache is not supported here".to_string(),
        ))))
    }
    /// Deletes cached rendered `.ast.json` files and rebuilds/repairs them from archived raw EML.
    fn rebuild_email_ast_cache(&self) -> Result<usize, BackendError> {
        Ok(0)
    }
    fn developer_diagnostics(&self) -> DeveloperDiagnostics {
        let sync_states = self.sync_states();
        let accounts = self
            .accounts()
            .into_iter()
            .map(|account| AccountTransportDiagnostic {
                sync_state: sync_states
                    .get(&account.id)
                    .cloned()
                    .unwrap_or(SyncState::Idle),
                account_id: account.id,
                provider: account.provider,
                push_mode: PushTransportMode::PollingFallback,
            })
            .collect();
        DeveloperDiagnostics {
            is_alpha_build: default_is_alpha_build(),
            app_version: running_app_version(),
            data_dir: None,
            sqlite_bytes: 0,
            blobs_bytes: 0,
            total_messages: 0,
            hydrated_messages: 0,
            header_only_messages: 0,
            pending_outbox_mutations: 0,
            accounts,
        }
    }
    fn ai_settings(&self) -> AiSettings {
        AiSettings::default()
    }
    /// Turning AI off takes effect even when this fails.
    fn save_ai_settings(&self, _settings: &AiSettings) -> Result<(), BackendError> {
        Err(no_ai_here())
    }
    /// Keeps an API key in the Keychain, under the name that a provider looks for.
    fn save_ai_key(&self, _name: &str, _key: SecretString) -> Result<(), BackendError> {
        Err(no_ai_here())
    }
    fn has_ai_key(&self, _name: &str) -> Result<bool, BackendError> {
        Ok(false)
    }
    fn clear_ai_key(&self, _name: &str) -> Result<(), BackendError> {
        Err(no_ai_here())
    }
    fn chatgpt_account(&self) -> Result<ChatGptAccountStatus, AiError> {
        Err(AiError::Disabled)
    }
    fn begin_chatgpt_sign_in(&self) -> AiAnswer<ChatGptSignInSession> {
        ai_is_off()
    }
    fn sign_out_of_chatgpt(&self) -> Result<(), AiError> {
        Err(AiError::Disabled)
    }
    /// Asks the chosen provider whether it is there and lets the user in.
    fn check_ai_provider(&self) -> AiAnswer<ProviderAvailability> {
        ai_is_off()
    }
    fn list_ai_models(&self) -> AiAnswer<Vec<AiModelInfo>> {
        ai_is_off()
    }
    /// Runs one question of a chat. Dropping the stream stops it.
    fn ask_ai(
        &self,
        _session: AiChatSession,
        _question: ChatQuestion,
        _context: AiWorkspaceContext,
    ) -> Result<ChatTurnStream, AiError> {
        Err(AiError::Disabled)
    }
    /// The chat that was saved last. While AI Chat is off nobody looks for one.
    fn latest_ai_chat(&self) -> Result<Option<PersistedChatSession>, BackendError> {
        Ok(None)
    }
    fn save_ai_chat(&self, _chat: &PersistedChatSession) -> Result<(), BackendError> {
        Err(no_ai_here())
    }
    fn delete_ai_chat(&self, _id: &str) -> Result<(), BackendError> {
        Err(no_ai_here())
    }
    /// Deletes every saved chat and what the command-line tools left, but no setting and no key.
    fn clear_ai_history(&self) -> Result<(), BackendError> {
        Err(no_ai_here())
    }
    fn summarize_thread(&self, _thread_id: ThreadId) -> AiAnswer<ThreadCatchUpBrief> {
        ai_is_off()
    }
    fn extract_event(&self, _message_id: MessageId) -> AiAnswer<ExtractedCalendarDraft> {
        ai_is_off()
    }
    /// Turns a phrase such as "invoices from Anna last month" into a Pigeon search.
    fn compile_search(&self, _phrase: String) -> AiAnswer<CompiledMailSearch> {
        ai_is_off()
    }
    fn draft_ai_reply(&self, _thread_id: ThreadId, _intent: String) -> AiAnswer<ComposeDraft> {
        ai_is_off()
    }
    /// `surroundings` is the message that `text` is a part of.
    fn rewrite_text(
        &self,
        _text: String,
        _surroundings: Option<String>,
        _transform: RewriteTransform,
    ) -> AiAnswer<RewrittenText> {
        ai_is_off()
    }
}

pub(crate) fn reject_duplicate_account(
    accounts: &[Account],
    email: &str,
) -> Result<(), BackendError> {
    let email = email.trim();
    let is_connected = accounts
        .iter()
        .any(|account| account.primary_email.eq_ignore_ascii_case(email));
    if is_connected {
        return Err(BackendError::Failed(format!(
            "{email} is already connected. Edit it in Settings, under Accounts."
        )));
    }
    Ok(())
}

struct DemoThreadRecord {
    summary: ThreadSummary,
    messages: Vec<MessageDetail>,
    attachments: Vec<AttachmentMeta>,
    in_sent: bool,
    in_drafts: bool,
    in_spam: bool,
}

struct DemoPendingSend {
    receipt: SendQueuedReceipt,
    compiled: CompiledMimeEmail,
}

struct DemoState {
    accounts: Vec<Account>,
    collections: Vec<Collection>,
    threads: Vec<DemoThreadRecord>,
    calendars: Vec<Calendar>,
    calendar_events: Vec<CalendarSeriesMember>,
    calendar_outbox: Vec<CalendarOutboxOp>,
    contacts: Vec<ContactFrecency>,
    raw_drafts: HashMap<MessageId, Vec<u8>>,
    pending_sends: HashMap<MutationId, DemoPendingSend>,
    sent_messages: Vec<CompiledMimeEmail>,
    sender_preferences: HashMap<String, SenderPreference>,
    signature_templates: Vec<SignatureTemplate>,
    attachment_payloads: HashMap<AttachmentId, Vec<u8>>,
    sync_states: HashMap<AccountId, SyncState>,
    last_synced_at: HashMap<AccountId, DateTime<Utc>>,
    servers: HashMap<AccountId, AccountServers>,
    subscribers: Vec<async_channel::Sender<DirtyEvent>>,
}

fn is_member_of(member: &CalendarSeriesMember, key: &CalendarSeriesKey) -> bool {
    member.event.calendar_id == key.calendar_id && member.event.ical_uid == key.ical_uid
}

fn series_key(series: &EventSeries) -> Option<CalendarSeriesKey> {
    let event = &series.members().next()?.event;
    Some(CalendarSeriesKey {
        account_id: event.account_id,
        calendar_id: event.calendar_id,
        ical_uid: event.ical_uid.clone(),
    })
}

pub(crate) fn rejected(err: SeriesError) -> BackendError {
    BackendError::Failed(err.to_string())
}

impl DemoState {
    fn broadcast(&mut self, event: DirtyEvent) {
        self.subscribers
            .retain(|sender| sender.try_send(event.clone()).is_ok());
    }

    fn series(&self, key: &CalendarSeriesKey) -> EventSeries {
        let members = self
            .calendar_events
            .iter()
            .filter(|member| is_member_of(member, key))
            .cloned()
            .collect();
        EventSeries::from_members(members)
    }

    fn change_series(
        &mut self,
        key: CalendarSeriesKey,
        edit: impl FnOnce(EventSeries) -> Result<EventSeries, SeriesError>,
    ) -> Result<CalendarSeriesReceipt, BackendError> {
        let series = self.series(&key);
        let prior = series.clone().into_members();
        let pending = edit(series).map_err(rejected)?.into_members();
        let Some(resource) = pending.first().or(prior.first()) else {
            return Err(rejected(SeriesError::EventNotFound));
        };
        let expected_etag = resource.event.remote_etag.clone();
        let op = if pending.is_empty() {
            CalendarOutboxOp::DeleteEvent {
                calendar_id: key.calendar_id,
                remote_id_or_href: resource.event.remote_id_or_href.clone(),
                expected_etag,
                cancelled: prior.clone(),
            }
        } else {
            CalendarOutboxOp::UpsertEvent {
                calendar_id: key.calendar_id,
                event_id: resource.event.id,
                expected_etag,
                change: None,
            }
        };
        self.calendar_outbox.push(op);
        self.calendar_events
            .retain(|member| !is_member_of(member, &key));
        self.calendar_events.extend(pending.iter().cloned());
        self.broadcast(DirtyEvent::CalendarChanged {
            account_id: key.account_id,
            calendar_id: key.calendar_id,
        });
        Ok(CalendarSeriesReceipt {
            key,
            change: CalendarSeriesChange { prior, pending },
            mutation_id: None,
            is_move: false,
        })
    }

    /// Returns the conversations that invite to the event.
    fn show_rsvp(&mut self, ical_uid: &str, response: RsvpStatus) -> Vec<ThreadId> {
        for member in &mut self.calendar_events {
            if member.event.ical_uid != ical_uid {
                continue;
            }
            member.event.self_rsvp = Some(response);
            for attendee in &mut member.attendees {
                if attendee.is_self {
                    attendee.partstat = response;
                }
            }
        }
        let mut touched_threads = Vec::new();
        for thread in &mut self.threads {
            let mut invites_to_event = false;
            for message in &mut thread.messages {
                if let Some(banner) = &mut message.ast.calendar_banner
                    && banner.ical_uid == ical_uid
                {
                    banner.self_rsvp = Some(response);
                    invites_to_event = true;
                }
            }
            if invites_to_event {
                thread.summary.invite_rsvp_status = Some(response);
                touched_threads.push(thread.summary.id);
            }
        }
        touched_threads
    }

    fn thread_mut(&mut self, thread_id: ThreadId) -> Result<&mut DemoThreadRecord, BackendError> {
        self.threads
            .iter_mut()
            .find(|record| record.summary.id == thread_id)
            .ok_or_else(|| BackendError::NotFound(thread_id.to_string()))
    }

    fn role_of(&self, collection_id: CollectionId) -> Option<SystemRole> {
        let mut folders = self.collections.iter();
        folders
            .find(|folder| folder.id == collection_id)?
            .system_role
    }

    fn folder_with_role(&self, account_id: AccountId, role: SystemRole) -> Option<CollectionId> {
        self.collections
            .iter()
            .find(|folder| folder.account_id == account_id && folder.system_role == Some(role))
            .map(|folder| folder.id)
    }

    /// The folder an undo puts a thread back in.
    fn home_of(&self, record: &DemoThreadRecord) -> Option<CollectionId> {
        let thread = &record.summary;
        let role = if thread.in_inbox {
            SystemRole::Inbox
        } else if record.in_spam {
            SystemRole::Spam
        } else if thread.in_trash_only {
            SystemRole::Trash
        } else if let Some(folder) = thread.collection_badges.first() {
            return Some(*folder);
        } else {
            SystemRole::Archive
        };
        self.folder_with_role(thread.account_id, role)
    }

    fn file_thread(
        &mut self,
        thread_id: ThreadId,
        folder: &Collection,
    ) -> Result<UndoReceipt, BackendError> {
        let record = self.thread_mut(thread_id)?;
        let previous_summary = record.summary.clone();
        let (account_id, role) = (previous_summary.account_id, folder.system_role);
        if folder.account_id != account_id {
            return Err(BackendError::NotFound(
                "This folder isn't in the same account".to_string(),
            ));
        }
        let from = {
            let records = self.threads.iter();
            let mut found = records.filter(|record| record.summary.id == thread_id);
            found.next().and_then(|record| self.home_of(record))
        };
        let record = self.thread_mut(thread_id)?;
        let message_ids = record.messages.iter().map(|m| m.message.id).collect();
        record.in_spam = role == Some(SystemRole::Spam);
        record.summary.in_inbox = role == Some(SystemRole::Inbox);
        record.summary.is_done_archived = role == Some(SystemRole::Archive);
        record.summary.in_trash_only = role == Some(SystemRole::Trash);
        record.summary.snoozed_until = None;
        if role.is_none() {
            record.summary.collection_badges = vec![folder.id];
        }
        self.broadcast(DirtyEvent::ThreadsChanged {
            account_id,
            thread_ids: vec![thread_id],
        });
        Ok(UndoReceipt {
            mutation_id: MutationId::new_v7(),
            label: format!("Moved to {}", folder_name(folder)).into(),
            action: UndoAction::Refile {
                from: from.unwrap_or(folder.id),
                to: Some(folder.id),
                message_ids,
            },
            op: OutboxOp::MoveThreads {
                thread_ids: vec![thread_id],
                add_collections: vec![folder.id],
                remove_collections: Vec::new(),
            },
            previous_summary,
        })
    }

    /// Deletes the threads that `is_doomed` picks. Returns how many.
    fn delete_threads(&mut self, is_doomed: impl Fn(&DemoThreadRecord) -> bool) -> usize {
        let (doomed, kept) = std::mem::take(&mut self.threads)
            .into_iter()
            .partition::<Vec<_>, _>(|record| is_doomed(record));
        self.threads = kept;
        for record in &doomed {
            self.broadcast(DirtyEvent::ThreadsChanged {
                account_id: record.summary.account_id,
                thread_ids: vec![record.summary.id],
            });
        }
        doomed.len()
    }

    /// Keeps a draft where the Drafts folder can list it, like a mail server would.
    fn store_draft(
        &mut self,
        draft: ComposerDraftPayload,
    ) -> Result<DraftSavedReceipt, BackendError> {
        let account = self
            .accounts
            .iter()
            .find(|account| account.id == draft.account_id)
            .cloned()
            .ok_or_else(|| BackendError::NotFound(draft.account_id.to_string()))?;
        let now = Utc::now();
        let compiled = compile_markdown_to_mime(&draft.compose_request(&account, now))
            .map_err(|err| BackendError::Failed(err.to_string()))?;

        let message_id = draft.draft_message_id.unwrap_or_else(MessageId::new_v7);
        let previous_thread = self
            .threads
            .iter()
            .find(|record| record.messages.iter().any(|m| m.message.id == message_id))
            .map(|record| record.summary.id);
        let thread_id = previous_thread
            .or(draft.thread_id)
            .unwrap_or_else(ThreadId::new_v7);
        self.remove_draft(message_id);

        let ast = build_email_ast(&EmailBodyInput {
            html: Some(&compiled.text_html),
            plain_text: None,
            known_cids: &BTreeSet::new(),
            calendar_banner: None,
        });
        let mut message = make_message(
            message_id,
            thread_id,
            account.id,
            &format!("draft-{message_id}"),
            account.outbound_email_address(),
            draft.to.clone(),
            &draft.subject,
            &ast,
            now,
            false,
            false,
        );
        message.is_draft = true;
        message.cc = draft.cc;
        message.bcc = draft.bcc;
        let attachments: Vec<AttachmentMeta> = draft
            .attachments
            .into_iter()
            .map(|file| {
                let id = AttachmentId::new_v7();
                let byte_size = file.bytes.len() as u64;
                self.attachment_payloads.insert(id, file.bytes);
                AttachmentMeta {
                    id,
                    message_id,
                    thread_id,
                    remote_part_id: String::new(),
                    filename: file.filename,
                    mime_type: file.mime_type,
                    byte_size,
                    content_id: None,
                    is_inline: false,
                    is_calendar_invite: false,
                    sha256_hex: None,
                    local_cache_relpath: None,
                }
            })
            .collect();

        self.raw_drafts.insert(message_id, compiled.raw_rfc5322);
        let detail = MessageDetail { message, ast };
        if let Ok(record) = self.thread_mut(thread_id) {
            record.summary.message_count += 1;
            record.summary.has_attachments |= !attachments.is_empty();
            record.messages.push(detail);
            record.attachments.extend(attachments);
            record.in_drafts = true;
        } else {
            self.threads.push(DemoThreadRecord {
                summary: ThreadSummary {
                    id: thread_id,
                    account_id: account.id,
                    remote_thread_id: None,
                    normalized_subject: normalize_subject(&draft.subject),
                    subject: draft.subject,
                    snippet: detail.ast.novel_snippet.clone(),
                    participants_preview: draft.to,
                    message_count: 1,
                    unread_count: 0,
                    in_inbox: false,
                    is_done_archived: false,
                    in_trash_only: false,
                    is_pinned: false,
                    is_starred: false,
                    is_muted: false,
                    has_attachments: !attachments.is_empty(),
                    has_calendar_invite: false,
                    invite_rsvp_status: None,
                    snoozed_until: None,
                    last_message_at: now,
                    collection_badges: Vec::new(),
                },
                messages: vec![detail],
                attachments,
                in_sent: false,
                in_drafts: true,
                in_spam: false,
            });
        }
        self.broadcast(DirtyEvent::ThreadsChanged {
            account_id: account.id,
            thread_ids: vec![thread_id],
        });
        Ok(DraftSavedReceipt {
            draft_message_id: message_id,
            thread_id,
        })
    }

    fn remove_draft(&mut self, message_id: MessageId) {
        if self.raw_drafts.remove(&message_id).is_none() {
            return;
        }
        let Some(index) = self
            .threads
            .iter()
            .position(|record| record.messages.iter().any(|m| m.message.id == message_id))
        else {
            return;
        };
        let record = &mut self.threads[index];
        let (account_id, thread_id) = (record.summary.account_id, record.summary.id);
        record.messages.retain(|m| m.message.id != message_id);
        record.attachments.retain(|a| a.message_id != message_id);
        record.in_drafts = record.messages.iter().any(|m| m.message.is_draft);
        record.summary.message_count = record.messages.len() as u32;
        if record.messages.is_empty() {
            self.threads.remove(index);
        }
        self.broadcast(DirtyEvent::ThreadsChanged {
            account_id,
            thread_ids: vec![thread_id],
        });
    }
}

#[derive(Clone)]
pub struct InMemoryDemoBackend {
    state: Arc<RwLock<DemoState>>,
    connection_verifier: ConnectionVerifier,
    diagnostics: Option<Arc<DeveloperDiagnostics>>,
}

/// Demo mode never opens a connection. It accepts any sign-in except a Gmail app password of the
/// wrong length, which Google would refuse too.
pub fn simulate_sign_in(
    req: &ImapCalDavAccountRequest,
) -> Result<ConnectionProbeReport, AccountVerificationError> {
    const GMAIL_HOST: &str = "imap.gmail.com";
    const GMAIL_APP_PASSWORD_LENGTH: usize = 16;
    let password_length = req.app_password.chars().count();
    if req.imap_host == GMAIL_HOST
        && !req.app_password.is_empty()
        && password_length != GMAIL_APP_PASSWORD_LENGTH
    {
        return Err(AccountVerificationError::Connection(ConnectionProbeError {
            service: ProbeService::Imap,
            endpoint: format!("{GMAIL_HOST}:{}", req.imap_port),
            failure: ProbeFailure::SignInRejected {
                server_reply: Some("Invalid credentials (Failure)".to_string()),
            },
        }));
    }
    Ok(ConnectionProbeReport {
        mailbox_count: 5,
        calendar_count: req.caldav_url.as_ref().map(|_| 2),
    })
}

impl Default for InMemoryDemoBackend {
    fn default() -> Self {
        Self::seeded()
    }
}

impl InMemoryDemoBackend {
    pub fn seeded() -> Self {
        let base_time = Utc::now();
        let demo_tz = resolve_display_timezone(None);
        let today = base_time.with_timezone(&demo_tz).date_naive();
        let (day_start, _) = local_day_bounds(today, demo_tz);
        let (week_start, _) = local_day_bounds(
            today - Duration::days(i64::from(today.weekday().num_days_from_monday())),
            demo_tz,
        );
        let invite_start = day_start + Duration::hours(14);

        let work_account_id =
            AccountId::from_uuid(Uuid::from_u128(0x0194_0000_0000_7000_8000_0000_0000_0001));
        let personal_account_id =
            AccountId::from_uuid(Uuid::from_u128(0x0194_0000_0000_7000_8000_0000_0000_0002));

        let accounts = vec![
            Account {
                id: work_account_id,
                provider: ProviderKind::ImapSmtpCalDav,
                primary_email: "min@acme.dev".to_string(),
                display_name: "Work".to_string(),
                accent_color_hex: 0x3b82f6,
                mail_sync_cursor: SyncCursor::None,
                mail_capabilities: ProviderCapabilities::imap_smtp_default(),
                cal_capabilities: CalendarCapabilities::caldav_default(),
                settings: AccountSettings::default(),
                created_at: base_time - Duration::days(30),
            },
            Account {
                id: personal_account_id,
                provider: ProviderKind::ImapSmtpCalDav,
                primary_email: "min@personal.kr".to_string(),
                display_name: "Personal".to_string(),
                accent_color_hex: 0x10b981,
                mail_sync_cursor: SyncCursor::None,
                mail_capabilities: ProviderCapabilities::imap_smtp_default(),
                cal_capabilities: CalendarCapabilities::caldav_default(),
                settings: AccountSettings::default(),
                created_at: base_time - Duration::days(18),
            },
        ];

        let work_eng_col_id =
            CollectionId::from_uuid(Uuid::from_u128(0x0194_0000_0000_7000_8000_0000_0000_0101));
        let work_design_col_id =
            CollectionId::from_uuid(Uuid::from_u128(0x0194_0000_0000_7000_8000_0000_0000_0102));
        let personal_receipts_col_id =
            CollectionId::from_uuid(Uuid::from_u128(0x0194_0000_0000_7000_8000_0000_0000_0201));

        let demo_folder = |id: u128,
                           account_id: AccountId,
                           name: &str,
                           parents: &[&str],
                           system_role: Option<SystemRole>| Collection {
            id: CollectionId::from_uuid(Uuid::from_u128(id)),
            account_id,
            remote_id: name.to_string(),
            display_name: name.to_string(),
            kind: CollectionKind::ImapFolder,
            system_role,
            unread_threads: 0,
            total_threads: 0,
            imap_uid_validity: None,
            imap_uid_next: None,
            imap_highest_modseq: None,
            imap_min_synced_uid: None,
            path: FolderPath {
                parents: parents.iter().map(ToString::to_string).collect(),
                delimiter: Some('/'),
            },
        };
        const DEMO_FOLDER_IDS: u128 = 0x0194_0000_0000_7000_8000_0000_0000_0000;
        let system_folders = [
            ("INBOX", SystemRole::Inbox),
            ("Drafts", SystemRole::Drafts),
            ("Sent", SystemRole::Sent),
            ("Archive", SystemRole::Archive),
            ("Junk", SystemRole::Spam),
            ("Trash", SystemRole::Trash),
        ];
        let mut collections = Vec::new();
        for (block, account_id) in [(0x0110, work_account_id), (0x0210, personal_account_id)] {
            for (offset, (name, role)) in (0..).zip(system_folders) {
                let id = DEMO_FOLDER_IDS + block + offset;
                collections.push(demo_folder(id, account_id, name, &[], Some(role)));
            }
        }
        collections.extend([
            demo_folder(
                work_eng_col_id.as_uuid().as_u128(),
                work_account_id,
                "Engineering",
                &[],
                None,
            ),
            demo_folder(
                DEMO_FOLDER_IDS + 0x0103,
                work_account_id,
                "Releases",
                &["Engineering"],
                None,
            ),
            demo_folder(
                work_design_col_id.as_uuid().as_u128(),
                work_account_id,
                "Design",
                &[],
                None,
            ),
            demo_folder(
                personal_receipts_col_id.as_uuid().as_u128(),
                personal_account_id,
                "Receipts & Travel",
                &[],
                None,
            ),
            demo_folder(
                DEMO_FOLDER_IDS + 0x0202,
                personal_account_id,
                "2026 영수증",
                &["Receipts & Travel"],
                None,
            ),
        ]);

        let mut threads = Vec::new();

        {
            let thread_id =
                ThreadId::from_uuid(Uuid::from_u128(0x0194_0000_0000_7000_8000_0000_0000_1001));
            let msg1_id =
                MessageId::from_uuid(Uuid::from_u128(0x0194_0000_0000_7000_8000_0000_0000_2001));
            let msg2_id =
                MessageId::from_uuid(Uuid::from_u128(0x0194_0000_0000_7000_8000_0000_0000_2002));
            let alice = EmailAddress::new(Some("Alice Chen"), "alice@acme.dev");
            let jisu = EmailAddress::new(Some("김지수"), "jisu@acme.dev");
            let me = EmailAddress::new(Some("Min"), "min@acme.dev");

            let ast1 = build_email_ast(&EmailBodyInput {
                html: Some(
                    "<h3>Q4 Architecture Review</h3>\
                     <p>Attached the final latency benchmarks for the <strong>120 Hz GPUI</strong> mail shell.</p>\
                     <ul><li>SQLite WAL partial index scan: <code>0.02ms</code></li>\
                     <li>Uniform list frame budget: <code>&lt; 0.5ms</code></li></ul>",
                ),
                plain_text: None,
                known_cids: &BTreeSet::new(),
                calendar_banner: None,
            });
            let ast2 = build_email_ast(&EmailBodyInput {
                html: Some(
                    "<p>확인했습니다! 한글 IME preedit 처리와 <code>uniform_list</code> 낙관적 Done 토글 모두 깔끔합니다.</p>\
                     <p>내일 오전 리뷰 전에 최종 문서 링크도 확인 부탁드립니다: <a href=\"https://docs.acme.dev/gpui-mail\">GPUI Mail Spec</a></p>\
                     <div class=\"gmail_quote\">\
                     <div>Alice Chen &lt;alice@acme.dev&gt; wrote:</div>\
                     <blockquote><p>Attached the final latency benchmarks for the 120 Hz GPUI mail shell.</p></blockquote>\
                     </div>\
                     <div class=\"gmail_signature\"><p>--<br>김지수 · Principal Systems Engineer</p></div>",
                ),
                plain_text: None,
                known_cids: &BTreeSet::new(),
                calendar_banner: None,
            });

            let attachments = vec![
                AttachmentMeta {
                    id: AttachmentId::new_v7(),
                    message_id: msg1_id,
                    thread_id,
                    remote_part_id: "1.2".to_string(),
                    filename: "Q4-Architecture-Review.pdf".to_string(),
                    mime_type: "application/pdf".to_string(),
                    byte_size: 482_310,
                    content_id: None,
                    is_inline: false,
                    is_calendar_invite: false,
                    sha256_hex: None,
                    local_cache_relpath: None,
                },
                AttachmentMeta {
                    id: AttachmentId::new_v7(),
                    message_id: msg2_id,
                    thread_id,
                    remote_part_id: "1.3".to_string(),
                    filename: "회의록-2026-12.pdf".to_string(),
                    mime_type: "application/pdf".to_string(),
                    byte_size: 194_560,
                    content_id: None,
                    is_inline: false,
                    is_calendar_invite: false,
                    sha256_hex: None,
                    local_cache_relpath: None,
                },
            ];

            let subject = "Re: Q4 Architecture Review — 120 Hz GPUI Shell".to_string();
            threads.push(DemoThreadRecord {
                summary: ThreadSummary {
                    id: thread_id,
                    account_id: work_account_id,
                    remote_thread_id: Some("thr-1001".to_string()),
                    normalized_subject: normalize_subject(&subject),
                    subject: subject.clone(),
                    snippet: ast2.novel_snippet.clone(),
                    participants_preview: vec![jisu.clone(), alice.clone()],
                    message_count: 2,
                    unread_count: 1,
                    in_inbox: true,
                    is_done_archived: false,
                    in_trash_only: false,
                    is_pinned: true,
                    is_starred: true,
                    is_muted: false,
                    has_attachments: true,
                    has_calendar_invite: false,
                    invite_rsvp_status: None,
                    snoozed_until: None,
                    last_message_at: base_time - Duration::minutes(12),
                    collection_badges: vec![work_eng_col_id],
                },
                messages: vec![
                    MessageDetail {
                        message: make_message(
                            msg1_id,
                            thread_id,
                            work_account_id,
                            "msg-1001-a",
                            alice.clone(),
                            vec![me.clone(), jisu.clone()],
                            &subject,
                            &ast1,
                            base_time - Duration::hours(2),
                            false,
                            false,
                        ),
                        ast: ast1,
                    },
                    MessageDetail {
                        message: make_message(
                            msg2_id,
                            thread_id,
                            work_account_id,
                            "msg-1001-b",
                            jisu,
                            vec![me, alice],
                            &subject,
                            &ast2,
                            base_time - Duration::minutes(12),
                            true,
                            true,
                        ),
                        ast: ast2,
                    },
                ],
                attachments,
                in_sent: false,
                in_drafts: false,
                in_spam: false,
            });
        }

        {
            let thread_id =
                ThreadId::from_uuid(Uuid::from_u128(0x0194_0000_0000_7000_8000_0000_0000_1002));
            let msg_id =
                MessageId::from_uuid(Uuid::from_u128(0x0194_0000_0000_7000_8000_0000_0000_2003));
            let bob = EmailAddress::new(Some("Bob Park"), "bob@acme.dev");
            let me = EmailAddress::new(Some("Min"), "min@acme.dev");

            let banner = CalendarInviteBanner {
                ical_uid: "q4-sync-20261221@acme.dev".to_string(),
                summary: "Q4 Architecture Sync & Calendar RSVP Review".to_string(),
                start_utc: invite_start - Duration::minutes(30),
                end_utc: invite_start + Duration::minutes(15),
                location: Some("Seoul Room 4F / Zoom".to_string()),
                conference_url: Some("https://zoom.us/j/98412026".to_string()),
                organizer: Some(bob.clone()),
                method: ItipMethod::Request,
                self_rsvp: Some(RsvpStatus::NeedsAction),
            };
            let ast = build_email_ast(&EmailBodyInput {
                html: Some(
                    "<p>Inviting everyone to walk through the CalDAV RSVP flow.</p>\
                     <table>\
                     <tr><th>Track</th><th>Owner</th><th>Status</th></tr>\
                     <tr><td>Native AST Reader</td><td>Min</td><td>Ready</td></tr>\
                     <tr><td>SQLite WAL Store</td><td>Alice</td><td>In Review</td></tr>\
                     </table>",
                ),
                plain_text: None,
                known_cids: &BTreeSet::new(),
                calendar_banner: Some(banner),
            });

            let subject = "Invitation: Q4 Architecture Sync & Calendar RSVP Review".to_string();
            threads.push(DemoThreadRecord {
                summary: ThreadSummary {
                    id: thread_id,
                    account_id: work_account_id,
                    remote_thread_id: Some("thr-1002".to_string()),
                    normalized_subject: normalize_subject(&subject),
                    subject: subject.clone(),
                    snippet: ast.novel_snippet.clone(),
                    participants_preview: vec![bob.clone()],
                    message_count: 1,
                    unread_count: 1,
                    in_inbox: true,
                    is_done_archived: false,
                    in_trash_only: false,
                    is_pinned: false,
                    is_starred: false,
                    is_muted: false,
                    has_attachments: false,
                    has_calendar_invite: true,
                    invite_rsvp_status: Some(RsvpStatus::NeedsAction),
                    snoozed_until: None,
                    last_message_at: base_time - Duration::minutes(35),
                    collection_badges: vec![work_eng_col_id],
                },
                messages: vec![MessageDetail {
                    message: make_message(
                        msg_id,
                        thread_id,
                        work_account_id,
                        "msg-1002",
                        bob,
                        vec![me],
                        &subject,
                        &ast,
                        base_time - Duration::minutes(35),
                        true,
                        false,
                    ),
                    ast,
                }],
                attachments: Vec::new(),
                in_sent: false,
                in_drafts: false,
                in_spam: false,
            });
        }

        {
            let thread_id =
                ThreadId::from_uuid(Uuid::from_u128(0x0194_0000_0000_7000_8000_0000_0000_1003));
            let msg_id =
                MessageId::from_uuid(Uuid::from_u128(0x0194_0000_0000_7000_8000_0000_0000_2004));
            let newsletter = EmailAddress::new(Some("Linear Monthly"), "digest@linear.app");
            let me = EmailAddress::new(Some("Min"), "min@personal.kr");

            let ast = build_email_ast(&EmailBodyInput {
                html: Some(
                    "<table width=\"600\"><tr>\
                       <td><h2>December Release Highlights</h2>\
                       <p>Faster keyboard triage, sub-millisecond search, and cleaner dark-mode typography.</p>\
                       <img src=\"https://cdn.linear.app/releases/dec-2026-hero.png\" alt=\"December Release Hero\" width=\"560\" height=\"240\" /></td>\
                       <td><h3>Performance Snapshot</h3>\
                       <img src=\"https://cdn.linear.app/releases/dec-2026-chart.png\" alt=\"Latency Chart\" width=\"240\" height=\"120\" />\
                       <p>Sidebar summary: 14 performance upgrades shipped this month.</p></td>\
                     </tr></table>\
                     <table><tr><td style=\"background:#2f7bf6;padding:12px\"><a href=\"https://linear.app/changelog\">Read Full Changelog</a></td></tr></table>",
                ),
                plain_text: None,
                known_cids: &BTreeSet::new(),
                calendar_banner: None,
            });

            let subject = "Linear Monthly — December Release Highlights".to_string();
            threads.push(DemoThreadRecord {
                summary: ThreadSummary {
                    id: thread_id,
                    account_id: personal_account_id,
                    remote_thread_id: Some("imap-thr-1003".to_string()),
                    normalized_subject: normalize_subject(&subject),
                    subject: subject.clone(),
                    snippet: ast.novel_snippet.clone(),
                    participants_preview: vec![newsletter.clone()],
                    message_count: 1,
                    unread_count: 1,
                    in_inbox: true,
                    is_done_archived: false,
                    in_trash_only: false,
                    is_pinned: false,
                    is_starred: false,
                    is_muted: false,
                    has_attachments: false,
                    has_calendar_invite: false,
                    invite_rsvp_status: None,
                    snoozed_until: None,
                    last_message_at: base_time - Duration::hours(1) - Duration::minutes(10),
                    collection_badges: vec![personal_receipts_col_id],
                },
                messages: vec![MessageDetail {
                    message: make_message(
                        msg_id,
                        thread_id,
                        personal_account_id,
                        "msg-1003",
                        newsletter,
                        vec![me],
                        &subject,
                        &ast,
                        base_time - Duration::hours(1) - Duration::minutes(10),
                        true,
                        false,
                    ),
                    ast,
                }],
                attachments: Vec::new(),
                in_sent: false,
                in_drafts: false,
                in_spam: false,
            });
        }

        {
            let thread_id =
                ThreadId::from_uuid(Uuid::from_u128(0x0194_0000_0000_7000_8000_0000_0000_1004));
            let msg_id =
                MessageId::from_uuid(Uuid::from_u128(0x0194_0000_0000_7000_8000_0000_0000_2005));
            let github = EmailAddress::new(Some("GitHub"), "notifications@github.com");
            let me = EmailAddress::new(Some("Min"), "min@acme.dev");

            let ast = build_email_ast(&EmailBodyInput {
                html: Some(
                    "<p><strong>gpui-mail</strong> PR #42 passed all workspace checks.</p>\
                     <pre><code class=\"language-rust\">cargo test --workspace\ncargo clippy --workspace --all-targets -- -D warnings</code></pre>\
                     <blockquote><p>Zero warnings across pigeon-core and pigeon-ui.</p></blockquote>",
                ),
                plain_text: None,
                known_cids: &BTreeSet::new(),
                calendar_banner: None,
            });

            let subject = "[gpui-mail] PR #42: Tokio-GPUI bridge & Active/Done inbox".to_string();
            threads.push(DemoThreadRecord {
                summary: ThreadSummary {
                    id: thread_id,
                    account_id: work_account_id,
                    remote_thread_id: Some("thr-1004".to_string()),
                    normalized_subject: normalize_subject(&subject),
                    subject: subject.clone(),
                    snippet: ast.novel_snippet.clone(),
                    participants_preview: vec![github.clone()],
                    message_count: 1,
                    unread_count: 0,
                    in_inbox: true,
                    is_done_archived: false,
                    in_trash_only: false,
                    is_pinned: false,
                    is_starred: false,
                    is_muted: false,
                    has_attachments: false,
                    has_calendar_invite: false,
                    invite_rsvp_status: None,
                    snoozed_until: None,
                    last_message_at: base_time - Duration::hours(3),
                    collection_badges: vec![work_eng_col_id],
                },
                messages: vec![MessageDetail {
                    message: make_message(
                        msg_id,
                        thread_id,
                        work_account_id,
                        "msg-1004",
                        github,
                        vec![me],
                        &subject,
                        &ast,
                        base_time - Duration::hours(3),
                        false,
                        false,
                    ),
                    ast,
                }],
                attachments: Vec::new(),
                in_sent: false,
                in_drafts: false,
                in_spam: false,
            });
        }

        {
            let thread_id =
                ThreadId::from_uuid(Uuid::from_u128(0x0194_0000_0000_7000_8000_0000_0000_1005));
            let msg_id =
                MessageId::from_uuid(Uuid::from_u128(0x0194_0000_0000_7000_8000_0000_0000_2006));
            let clara = EmailAddress::new(Some("Clara Seo"), "clara@acme.dev");
            let me = EmailAddress::new(Some("Min"), "min@acme.dev");

            let ast = build_email_ast(&EmailBodyInput {
                html: Some(
                    "<p>Design tokens for the Outlook desktop chrome are signed off and archived.</p>",
                ),
                plain_text: None,
                known_cids: &BTreeSet::new(),
                calendar_banner: None,
            });

            let subject = "Design System Tokens Finalized".to_string();
            threads.push(DemoThreadRecord {
                summary: ThreadSummary {
                    id: thread_id,
                    account_id: work_account_id,
                    remote_thread_id: Some("thr-1005".to_string()),
                    normalized_subject: normalize_subject(&subject),
                    subject: subject.clone(),
                    snippet: ast.novel_snippet.clone(),
                    participants_preview: vec![clara.clone()],
                    message_count: 1,
                    unread_count: 0,
                    in_inbox: false,
                    is_done_archived: true,
                    in_trash_only: false,
                    is_pinned: false,
                    is_starred: false,
                    is_muted: false,
                    has_attachments: false,
                    has_calendar_invite: false,
                    invite_rsvp_status: None,
                    snoozed_until: None,
                    last_message_at: base_time - Duration::hours(5),
                    collection_badges: vec![work_design_col_id],
                },
                messages: vec![MessageDetail {
                    message: make_message(
                        msg_id,
                        thread_id,
                        work_account_id,
                        "msg-1005",
                        clara,
                        vec![me],
                        &subject,
                        &ast,
                        base_time - Duration::hours(5),
                        false,
                        false,
                    ),
                    ast,
                }],
                attachments: Vec::new(),
                in_sent: false,
                in_drafts: false,
                in_spam: false,
            });
        }

        {
            let thread_id =
                ThreadId::from_uuid(Uuid::from_u128(0x0194_0000_0000_7000_8000_0000_0000_1006));
            let msg_id =
                MessageId::from_uuid(Uuid::from_u128(0x0194_0000_0000_7000_8000_0000_0000_2007));
            let hr = EmailAddress::new(Some("인사팀"), "hr@personal.kr");
            let me = EmailAddress::new(Some("Min"), "min@personal.kr");

            let ast = build_email_ast(&EmailBodyInput {
                html: None,
                plain_text: Some(
                    "안녕하세요,\n\n2026년 연말 정산 서류가 정상 접수되었습니다.\n감사합니다.\n\n--\n인사팀 드림",
                ),
                known_cids: &BTreeSet::new(),
                calendar_banner: None,
            });

            let subject = "연말 정산 서류 제출 완료 안내".to_string();
            threads.push(DemoThreadRecord {
                summary: ThreadSummary {
                    id: thread_id,
                    account_id: personal_account_id,
                    remote_thread_id: Some("imap-thr-1006".to_string()),
                    normalized_subject: normalize_subject(&subject),
                    subject: subject.clone(),
                    snippet: ast.novel_snippet.clone(),
                    participants_preview: vec![hr.clone()],
                    message_count: 1,
                    unread_count: 0,
                    in_inbox: false,
                    is_done_archived: true,
                    in_trash_only: false,
                    is_pinned: false,
                    is_starred: false,
                    is_muted: false,
                    has_attachments: false,
                    has_calendar_invite: false,
                    invite_rsvp_status: None,
                    snoozed_until: None,
                    last_message_at: base_time - Duration::days(1),
                    collection_badges: vec![personal_receipts_col_id],
                },
                messages: vec![MessageDetail {
                    message: make_message(
                        msg_id,
                        thread_id,
                        personal_account_id,
                        "msg-1006",
                        hr,
                        vec![me],
                        &subject,
                        &ast,
                        base_time - Duration::days(1),
                        false,
                        false,
                    ),
                    ast,
                }],
                attachments: Vec::new(),
                in_sent: false,
                in_drafts: false,
                in_spam: false,
            });
        }

        {
            let thread_id =
                ThreadId::from_uuid(Uuid::from_u128(0x0194_0000_0000_7000_8000_0000_0000_1007));
            let msg_id =
                MessageId::from_uuid(Uuid::from_u128(0x0194_0000_0000_7000_8000_0000_0000_2008));
            let airline = EmailAddress::new(Some("Korean Air"), "booking@koreanair.com");
            let me = EmailAddress::new(Some("Min"), "min@personal.kr");
            let ast = build_email_ast(&EmailBodyInput {
                html: None,
                plain_text: Some("Flight KE017 check-in opens tomorrow at 09:00 KST."),
                known_cids: &BTreeSet::new(),
                calendar_banner: None,
            });
            let subject = "Check-in Reminder: KE017 ICN -> LAX".to_string();
            threads.push(DemoThreadRecord {
                summary: ThreadSummary {
                    id: thread_id,
                    account_id: personal_account_id,
                    remote_thread_id: Some("imap-thr-1007".to_string()),
                    normalized_subject: normalize_subject(&subject),
                    subject: subject.clone(),
                    snippet: ast.novel_snippet.clone(),
                    participants_preview: vec![airline.clone()],
                    message_count: 1,
                    unread_count: 0,
                    in_inbox: true,
                    is_done_archived: false,
                    in_trash_only: false,
                    is_pinned: false,
                    is_starred: false,
                    is_muted: false,
                    has_attachments: false,
                    has_calendar_invite: false,
                    invite_rsvp_status: None,
                    snoozed_until: Some(base_time + Duration::days(1)),
                    last_message_at: base_time - Duration::hours(8),
                    collection_badges: vec![personal_receipts_col_id],
                },
                messages: vec![MessageDetail {
                    message: make_message(
                        msg_id,
                        thread_id,
                        personal_account_id,
                        "msg-1007",
                        airline,
                        vec![me],
                        &subject,
                        &ast,
                        base_time - Duration::hours(8),
                        false,
                        false,
                    ),
                    ast,
                }],
                attachments: Vec::new(),
                in_sent: false,
                in_drafts: false,
                in_spam: false,
            });
        }

        {
            let thread_id =
                ThreadId::from_uuid(Uuid::from_u128(0x0194_0000_0000_7000_8000_0000_0000_1008));
            let msg_id =
                MessageId::from_uuid(Uuid::from_u128(0x0194_0000_0000_7000_8000_0000_0000_2009));
            let me = EmailAddress::new(Some("Min"), "min@acme.dev");
            let alice = EmailAddress::new(Some("Alice Chen"), "alice@acme.dev");
            let ast = build_email_ast(&EmailBodyInput {
                html: None,
                plain_text: Some(
                    "Sent the Phase 1 integration checklist for pigeon-store and pigeon-ui.",
                ),
                known_cids: &BTreeSet::new(),
                calendar_banner: None,
            });
            let subject = "Phase 1 Integration Checklist".to_string();
            threads.push(DemoThreadRecord {
                summary: ThreadSummary {
                    id: thread_id,
                    account_id: work_account_id,
                    remote_thread_id: Some("thr-1008".to_string()),
                    normalized_subject: normalize_subject(&subject),
                    subject: subject.clone(),
                    snippet: ast.novel_snippet.clone(),
                    participants_preview: vec![alice.clone()],
                    message_count: 1,
                    unread_count: 0,
                    in_inbox: false,
                    is_done_archived: false,
                    in_trash_only: false,
                    is_pinned: false,
                    is_starred: false,
                    is_muted: false,
                    has_attachments: false,
                    has_calendar_invite: false,
                    invite_rsvp_status: None,
                    snoozed_until: None,
                    last_message_at: base_time - Duration::hours(12),
                    collection_badges: Vec::new(),
                },
                messages: vec![MessageDetail {
                    message: make_message(
                        msg_id,
                        thread_id,
                        work_account_id,
                        "msg-1008",
                        me,
                        vec![alice],
                        &subject,
                        &ast,
                        base_time - Duration::hours(12),
                        false,
                        false,
                    ),
                    ast,
                }],
                attachments: Vec::new(),
                in_sent: true,
                in_drafts: false,
                in_spam: false,
            });
        }

        threads.push(demo_spam_thread(
            personal_account_id,
            base_time - Duration::hours(9),
        ));

        let mut sync_states = HashMap::new();
        sync_states.insert(work_account_id, SyncState::Idle);
        sync_states.insert(personal_account_id, SyncState::Idle);
        let last_synced_at = [work_account_id, personal_account_id]
            .map(|account_id| (account_id, base_time))
            .into();
        let demo_servers = |domain: &str, caldav_url: Option<&str>| AccountServers {
            imap_host: format!("imap.{domain}"),
            imap_port: 993,
            smtp_host: format!("smtp.{domain}"),
            smtp_port: 465,
            caldav_url: caldav_url.map(str::to_string),
            username: None,
        };
        let servers = [
            (
                work_account_id,
                demo_servers("acme.dev", Some("https://caldav.acme.dev/")),
            ),
            (
                personal_account_id,
                demo_servers("personal.kr", Some("https://caldav.personal.kr/")),
            ),
        ]
        .into();

        let contacts = vec![
            ContactFrecency {
                email: "jisu@acme.dev".to_string(),
                display_name: "김지수".to_string(),
                sent_count: 14,
                received_count: 19,
                last_interaction_at: base_time - Duration::minutes(12),
            },
            ContactFrecency {
                email: "alice@acme.dev".to_string(),
                display_name: "Alice Chen".to_string(),
                sent_count: 11,
                received_count: 15,
                last_interaction_at: base_time - Duration::hours(2),
            },
            ContactFrecency {
                email: "bob@acme.dev".to_string(),
                display_name: "Bob Park".to_string(),
                sent_count: 7,
                received_count: 9,
                last_interaction_at: base_time - Duration::minutes(35),
            },
            ContactFrecency {
                email: "clara@acme.dev".to_string(),
                display_name: "Clara Seo".to_string(),
                sent_count: 5,
                received_count: 6,
                last_interaction_at: base_time - Duration::days(1),
            },
        ];

        let work_cal_id =
            CalendarId::from_uuid(Uuid::from_u128(0x0194_0000_0000_7000_8000_0000_0000_3001));
        let personal_cal_id =
            CalendarId::from_uuid(Uuid::from_u128(0x0194_0000_0000_7000_8000_0000_0000_3002));
        let calendars = vec![
            Calendar {
                id: work_cal_id,
                account_id: work_account_id,
                remote_id_or_href: "primary".to_string(),
                display_name: "Work".to_string(),
                color_hex: 0x3b82f6,
                timezone_iana: "UTC".to_string(),
                is_primary: true,
                is_writable: true,
                is_visible: true,
                sync_token_or_ctag: Some("demo-sync-token-work".to_string()),
            },
            Calendar {
                id: personal_cal_id,
                account_id: personal_account_id,
                remote_id_or_href: "personal-cal".to_string(),
                display_name: "Personal".to_string(),
                color_hex: 0x10b981,
                timezone_iana: "UTC".to_string(),
                is_primary: true,
                is_writable: true,
                is_visible: true,
                sync_token_or_ctag: Some("demo-ctag-personal".to_string()),
            },
        ];

        let all_day_start = today.and_time(NaiveTime::MIN).and_utc();
        let standup_id =
            EventId::from_uuid(Uuid::from_u128(0x0194_0000_0000_7000_8000_0000_0000_4001));
        let invite_event_id =
            EventId::from_uuid(Uuid::from_u128(0x0194_0000_0000_7000_8000_0000_0000_4002));
        let conflict_event_id =
            EventId::from_uuid(Uuid::from_u128(0x0194_0000_0000_7000_8000_0000_0000_4003));
        let allday_event_id =
            EventId::from_uuid(Uuid::from_u128(0x0194_0000_0000_7000_8000_0000_0000_4004));
        let dentist_event_id =
            EventId::from_uuid(Uuid::from_u128(0x0194_0000_0000_7000_8000_0000_0000_4005));

        let bob_addr = EmailAddress::new(Some("Bob Park"), "bob@acme.dev");
        let calendar_events = vec![
            CalendarSeriesMember {
                event: CalendarEvent {
                    id: allday_event_id,
                    calendar_id: work_cal_id,
                    account_id: work_account_id,
                    remote_id_or_href: "demo-ev-allday".to_string(),
                    remote_etag: Some("\"etag-allday\"".to_string()),
                    ical_uid: "q4-release-freeze@acme.dev".to_string(),
                    recurrence_id_utc: None,
                    sequence: 0,
                    summary: "Q4 Release Freeze Window".to_string(),
                    description: "Production deploy freeze ahead of Phase-2 milestone.".to_string(),
                    location: None,
                    conference_url: None,
                    start_utc: all_day_start,
                    end_utc: all_day_start + Duration::days(1),
                    timezone_iana: "UTC".to_string(),
                    is_all_day: true,
                    all_day_start_date: Some(today),
                    all_day_end_date: Some((all_day_start + Duration::days(1)).date_naive()),
                    rrule: None,
                    rdates_utc: Vec::new(),
                    exdates_utc: Vec::new(),
                    status: EventStatus::Confirmed,
                    organizer: None,
                    organizer_dtstamp_utc: Some(base_time),
                    self_rsvp: Some(RsvpStatus::Accepted),
                    raw_ics_relpath: None,
                },
                attendees: Vec::new(),
            },
            CalendarSeriesMember {
                event: CalendarEvent {
                    id: standup_id,
                    calendar_id: work_cal_id,
                    account_id: work_account_id,
                    remote_id_or_href: "demo-ev-standup".to_string(),
                    remote_etag: Some("\"etag-standup\"".to_string()),
                    ical_uid: "daily-standup@acme.dev".to_string(),
                    recurrence_id_utc: None,
                    sequence: 0,
                    summary: "Daily Engineering Standup".to_string(),
                    description: "15m sync across Mail, Calendar, and Store tracks.".to_string(),
                    location: Some("Zoom".to_string()),
                    conference_url: Some("https://zoom.us/j/555100100".to_string()),
                    start_utc: week_start + Duration::hours(10),
                    end_utc: week_start + Duration::hours(10) + Duration::minutes(30),
                    timezone_iana: demo_tz.name().to_string(),
                    is_all_day: false,
                    all_day_start_date: None,
                    all_day_end_date: None,
                    rrule: Some("FREQ=WEEKLY;BYDAY=MO,TU,WE,TH,FR".to_string()),
                    rdates_utc: Vec::new(),
                    exdates_utc: Vec::new(),
                    status: EventStatus::Confirmed,
                    organizer: Some(EmailAddress::new(Some("Alice Chen"), "alice@acme.dev")),
                    organizer_dtstamp_utc: Some(base_time),
                    self_rsvp: Some(RsvpStatus::Accepted),
                    raw_ics_relpath: None,
                },
                attendees: vec![
                    EventAttendee {
                        event_id: standup_id,
                        email: "alice@acme.dev".to_string(),
                        display_name: Some("Alice Chen".to_string()),
                        is_organizer: true,
                        is_self: false,
                        partstat: RsvpStatus::Accepted,
                        rsvp_requested: false,
                        attendee_dtstamp_utc: None,
                        comment: None,
                    },
                    EventAttendee {
                        event_id: standup_id,
                        email: "min@acme.dev".to_string(),
                        display_name: Some("Min".to_string()),
                        is_organizer: false,
                        is_self: true,
                        partstat: RsvpStatus::Accepted,
                        rsvp_requested: true,
                        attendee_dtstamp_utc: None,
                        comment: None,
                    },
                ],
            },
            CalendarSeriesMember {
                event: CalendarEvent {
                    id: invite_event_id,
                    calendar_id: work_cal_id,
                    account_id: work_account_id,
                    remote_id_or_href: "demo-ev-q4-sync".to_string(),
                    remote_etag: Some("\"etag-q4-sync\"".to_string()),
                    ical_uid: "q4-sync-20261221@acme.dev".to_string(),
                    recurrence_id_utc: None,
                    sequence: 2,
                    summary: "Q4 Architecture Sync & Calendar RSVP Review".to_string(),
                    description: "Walk through the CalDAV RSVP flow.".to_string(),
                    location: Some("Seoul Room 4F / Zoom".to_string()),
                    conference_url: Some("https://zoom.us/j/98412026".to_string()),
                    start_utc: invite_start,
                    end_utc: invite_start + Duration::minutes(45),
                    timezone_iana: "UTC".to_string(),
                    is_all_day: false,
                    all_day_start_date: None,
                    all_day_end_date: None,
                    rrule: None,
                    rdates_utc: Vec::new(),
                    exdates_utc: Vec::new(),
                    status: EventStatus::Confirmed,
                    organizer: Some(bob_addr),
                    organizer_dtstamp_utc: Some(base_time),
                    self_rsvp: Some(RsvpStatus::NeedsAction),
                    raw_ics_relpath: None,
                },
                attendees: vec![
                    EventAttendee {
                        event_id: invite_event_id,
                        email: "bob@acme.dev".to_string(),
                        display_name: Some("Bob Park".to_string()),
                        is_organizer: true,
                        is_self: false,
                        partstat: RsvpStatus::Accepted,
                        rsvp_requested: false,
                        attendee_dtstamp_utc: None,
                        comment: None,
                    },
                    EventAttendee {
                        event_id: invite_event_id,
                        email: "alice@acme.dev".to_string(),
                        display_name: Some("Alice Chen".to_string()),
                        is_organizer: false,
                        is_self: false,
                        partstat: RsvpStatus::Accepted,
                        rsvp_requested: true,
                        attendee_dtstamp_utc: None,
                        comment: None,
                    },
                    EventAttendee {
                        event_id: invite_event_id,
                        email: "jisu@acme.dev".to_string(),
                        display_name: Some("김지수".to_string()),
                        is_organizer: false,
                        is_self: false,
                        partstat: RsvpStatus::Tentative,
                        rsvp_requested: true,
                        attendee_dtstamp_utc: None,
                        comment: None,
                    },
                    EventAttendee {
                        event_id: invite_event_id,
                        email: "min@acme.dev".to_string(),
                        display_name: Some("Min".to_string()),
                        is_organizer: false,
                        is_self: true,
                        partstat: RsvpStatus::NeedsAction,
                        rsvp_requested: true,
                        attendee_dtstamp_utc: None,
                        comment: None,
                    },
                ],
            },
            CalendarSeriesMember {
                event: CalendarEvent {
                    id: conflict_event_id,
                    calendar_id: personal_cal_id,
                    account_id: personal_account_id,
                    remote_id_or_href: "demo-ev-conflict".to_string(),
                    remote_etag: Some("\"etag-conflict\"".to_string()),
                    ical_uid: "personal-clinic-20261221@personal.kr".to_string(),
                    recurrence_id_utc: None,
                    sequence: 0,
                    summary: "Clinic Follow-Up (Personal)".to_string(),
                    description: "Cross-account overlapping appointment.".to_string(),
                    location: Some("Gangnam Clinic".to_string()),
                    conference_url: None,
                    start_utc: invite_start + Duration::minutes(15),
                    end_utc: invite_start + Duration::hours(1),
                    timezone_iana: "UTC".to_string(),
                    is_all_day: false,
                    all_day_start_date: None,
                    all_day_end_date: None,
                    rrule: None,
                    rdates_utc: Vec::new(),
                    exdates_utc: Vec::new(),
                    status: EventStatus::Confirmed,
                    organizer: None,
                    organizer_dtstamp_utc: Some(base_time),
                    self_rsvp: Some(RsvpStatus::Accepted),
                    raw_ics_relpath: None,
                },
                attendees: Vec::new(),
            },
            CalendarSeriesMember {
                event: CalendarEvent {
                    id: dentist_event_id,
                    calendar_id: personal_cal_id,
                    account_id: personal_account_id,
                    remote_id_or_href: "demo-ev-dentist".to_string(),
                    remote_etag: Some("\"etag-dentist\"".to_string()),
                    ical_uid: "dentist-20261221@personal.kr".to_string(),
                    recurrence_id_utc: None,
                    sequence: 0,
                    summary: "Dentist Appointment".to_string(),
                    description: "Routine checkup.".to_string(),
                    location: Some("Seoul Dental".to_string()),
                    conference_url: None,
                    start_utc: day_start + Duration::hours(16) + Duration::minutes(30),
                    end_utc: day_start + Duration::hours(17) + Duration::minutes(30),
                    timezone_iana: "UTC".to_string(),
                    is_all_day: false,
                    all_day_start_date: None,
                    all_day_end_date: None,
                    rrule: None,
                    rdates_utc: Vec::new(),
                    exdates_utc: Vec::new(),
                    status: EventStatus::Confirmed,
                    organizer: None,
                    organizer_dtstamp_utc: Some(base_time),
                    self_rsvp: Some(RsvpStatus::Accepted),
                    raw_ics_relpath: None,
                },
                attendees: Vec::new(),
            },
        ];

        Self {
            state: Arc::new(RwLock::new(DemoState {
                accounts,
                collections,
                threads,
                calendars,
                calendar_events,
                calendar_outbox: Vec::new(),
                contacts,
                raw_drafts: HashMap::new(),
                pending_sends: HashMap::new(),
                sent_messages: Vec::new(),
                sender_preferences: HashMap::new(),
                signature_templates: Vec::new(),
                attachment_payloads: HashMap::new(),
                sync_states,
                last_synced_at,
                servers,
                subscribers: Vec::new(),
            })),
            diagnostics: None,
            connection_verifier: Arc::new(|req| {
                Box::pin(std::future::ready(simulate_sign_in(&req)))
            }),
        }
    }

    /// Shows these numbers in the Developer tab, because a demo has no servers and no files.
    pub fn with_diagnostics(mut self, diagnostics: DeveloperDiagnostics) -> Self {
        self.diagnostics = Some(Arc::new(diagnostics));
        self
    }

    pub fn with_connection_verifier(mut self, verifier: ConnectionVerifier) -> Self {
        self.connection_verifier = verifier;
        self
    }

    pub fn set_sync_state(&self, account_id: AccountId, sync_state: SyncState) {
        if let Ok(mut state) = self.state.write() {
            state.sync_states.insert(account_id, sync_state.clone());
            state.broadcast(DirtyEvent::SyncStatusChanged {
                account_id,
                state: sync_state,
            });
        }
    }

    pub fn calendar_outbox_ops(&self) -> Vec<CalendarOutboxOp> {
        self.state
            .read()
            .map(|s| s.calendar_outbox.clone())
            .unwrap_or_default()
    }

    pub fn sent_messages(&self) -> Vec<CompiledMimeEmail> {
        self.state
            .read()
            .map(|s| s.sent_messages.clone())
            .unwrap_or_default()
    }

    pub fn emit_dirty_event(&self, event: DirtyEvent) {
        if let Ok(mut state) = self.state.write() {
            state.broadcast(event);
        }
    }

    pub fn add_demo_attachment(
        &self,
        thread_id: ThreadId,
        attachment: AttachmentMeta,
        bytes: Vec<u8>,
    ) {
        if let Ok(mut state) = self.state.write() {
            let att_id = attachment.id;
            state.attachment_payloads.insert(att_id, bytes);
            if let Ok(record) = state.thread_mut(thread_id) {
                record.summary.has_attachments = true;
                record.attachments.push(attachment);
            }
        }
    }

    pub fn simulate_mutation_rollback(
        &self,
        thread_id: ThreadId,
        restored: ThreadSummary,
        reason: impl Into<String>,
    ) {
        if let Ok(mut state) = self.state.write() {
            let account_id = restored.account_id;
            if let Ok(record) = state.thread_mut(thread_id) {
                record.summary = restored;
            }
            state.broadcast(DirtyEvent::MutationRolledBack {
                account_id,
                mutation_id: MutationId::new_v7(),
                reason: reason.into(),
            });
            state.broadcast(DirtyEvent::ThreadsChanged {
                account_id,
                thread_ids: vec![thread_id],
            });
        }
    }
}

fn demo_spam_thread(account_id: AccountId, sent_at: DateTime<Utc>) -> DemoThreadRecord {
    let thread_id = ThreadId::from_uuid(Uuid::from_u128(0x0194_0000_0000_7000_8000_0000_0000_1009));
    let message_id =
        MessageId::from_uuid(Uuid::from_u128(0x0194_0000_0000_7000_8000_0000_0000_2010));
    let sender = EmailAddress::new(Some("Prize Center"), "winner@prizes.example");
    let subject = "Your parcel is waiting for a small fee".to_string();
    let ast = build_email_ast(&EmailBodyInput {
        html: None,
        plain_text: Some("Confirm your address and pay the release fee within 24 hours."),
        known_cids: &BTreeSet::new(),
        calendar_banner: None,
    });
    DemoThreadRecord {
        summary: ThreadSummary {
            id: thread_id,
            account_id,
            remote_thread_id: Some("imap-thr-1009".to_string()),
            normalized_subject: normalize_subject(&subject),
            subject: subject.clone(),
            snippet: ast.novel_snippet.clone(),
            participants_preview: vec![sender.clone()],
            message_count: 1,
            unread_count: 0,
            in_inbox: false,
            is_done_archived: false,
            in_trash_only: false,
            is_pinned: false,
            is_starred: false,
            is_muted: false,
            has_attachments: false,
            has_calendar_invite: false,
            invite_rsvp_status: None,
            snoozed_until: None,
            last_message_at: sent_at,
            collection_badges: Vec::new(),
        },
        messages: vec![MessageDetail {
            message: make_message(
                message_id,
                thread_id,
                account_id,
                "msg-1009",
                sender,
                vec![EmailAddress::new(Some("Min"), "min@personal.kr")],
                &subject,
                &ast,
                sent_at,
                false,
                false,
            ),
            ast,
        }],
        attachments: Vec::new(),
        in_sent: false,
        in_drafts: false,
        in_spam: true,
    }
}

#[allow(clippy::too_many_arguments)]
fn make_message(
    id: MessageId,
    thread_id: ThreadId,
    account_id: AccountId,
    remote_id: &str,
    from: EmailAddress,
    to: Vec<EmailAddress>,
    subject: &str,
    ast: &EmailAst,
    sent_at: DateTime<Utc>,
    is_unread: bool,
    is_starred: bool,
) -> Message {
    Message {
        id,
        thread_id,
        account_id,
        remote_id: remote_id.to_string(),
        rfc_message_id: Some(format!("<{remote_id}@pigeon.local>")),
        header_fingerprint: format!("fp-{remote_id}"),
        orphaned_at: None,
        in_reply_to: None,
        references: Vec::new(),
        from: vec![from],
        to,
        cc: Vec::new(),
        bcc: Vec::new(),
        reply_to: Vec::new(),
        subject: subject.to_string(),
        novel_snippet: ast.novel_snippet.clone(),
        plain_search_text: ast.plain_search_text.clone(),
        sent_at,
        received_at: sent_at,
        is_unread,
        is_starred,
        is_draft: false,
        is_optimistic_send: false,
        body_cache_state: BodyCacheState::BodyCached,
        sanitized_html_relpath: None,
        quoted_html_relpath: None,
        raw_eml_relpath: None,
    }
}

impl MailUiBackend for InMemoryDemoBackend {
    fn accounts(&self) -> Vec<Account> {
        self.state
            .read()
            .map(|s| s.accounts.clone())
            .unwrap_or_default()
    }

    fn collections(&self, account_id: Option<AccountId>) -> Vec<Collection> {
        self.state
            .read()
            .map(|s| {
                s.collections
                    .iter()
                    .filter(|c| account_id.is_none_or(|id| c.account_id == id))
                    .map(|folder| {
                        let scope = MailboxScope::AccountCollection(folder.account_id, folder.id);
                        let is_listed = |record: &&DemoThreadRecord| {
                            let mode = InboxFilterMode::ActiveOnly;
                            matches_scope(record, scope, mode, folder.system_role)
                        };
                        let listed: Vec<_> = s.threads.iter().filter(is_listed).collect();
                        let unread = listed.iter().filter(|it| it.summary.unread_count > 0);
                        Collection {
                            unread_threads: unread.count() as u32,
                            total_threads: listed.len() as u32,
                            ..folder.clone()
                        }
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    fn folder_counts(&self) -> MailboxFolderCounts {
        let Ok(state) = self.state.read() else {
            return MailboxFolderCounts::default();
        };
        let mut counts = MailboxFolderCounts::default();
        for rec in &state.threads {
            let s = &rec.summary;
            if s.in_trash_only {
                counts.trash += 1;
                continue;
            }
            if rec.in_spam {
                counts.spam += 1;
                continue;
            }
            if s.is_active() {
                counts.active_inbox += 1;
            }
            if s.is_done_archived {
                counts.done_archived += 1;
            }
            if s.snoozed_until.is_some() {
                counts.snoozed += 1;
            }
            if rec.in_sent {
                counts.sent += 1;
            }
            if rec.in_drafts {
                counts.drafts += 1;
            }
        }
        counts
    }

    fn list_threads(&self, query: &ThreadListQuery) -> Vec<ThreadSummary> {
        let Ok(state) = self.state.read() else {
            return Vec::new();
        };

        let mut chips = query.search_chips.clone();
        let mut free_text = Vec::new();
        for token in query.free_text.split_whitespace() {
            match SearchChip::parse_token(token) {
                Some(chip) => chips.push(chip),
                None => free_text.push(token),
            }
        }
        let free_lower = free_text.join(" ").to_lowercase();
        let role = match query.scope {
            MailboxScope::AccountCollection(_, collection_id) => state.role_of(collection_id),
            _ => None,
        };
        let mut matched: Vec<ThreadSummary> = state
            .threads
            .iter()
            .filter(|rec| matches_scope(rec, query.scope, query.inbox_filter, role))
            .filter(|rec| matches_search(rec, &chips, &free_lower))
            .map(|rec| rec.summary.clone())
            .collect();

        matched.sort_by(|a, b| {
            b.is_pinned
                .cmp(&a.is_pinned)
                .then_with(|| b.last_message_at.cmp(&a.last_message_at))
                .then_with(|| b.id.cmp(&a.id))
        });
        matched
    }

    fn load_thread_detail(&self, thread_id: ThreadId) -> Option<ThreadDetail> {
        let state = self.state.read().ok()?;
        let rec = state.threads.iter().find(|r| r.summary.id == thread_id)?;
        let correlated_invite = rec
            .messages
            .iter()
            .find_map(|m| {
                m.ast
                    .calendar_banner
                    .as_ref()
                    .map(|banner| (m.message.id, banner))
            })
            .map(|(source_msg_id, banner)| {
                build_demo_correlated_invite(&state, rec.summary.account_id, source_msg_id, banner)
            });
        Some(ThreadDetail {
            summary: rec.summary.clone(),
            messages: rec.messages.clone(),
            attachments: rec.attachments.clone(),
            correlated_invite,
        })
    }

    fn home_folder(&self, thread_id: ThreadId) -> Option<CollectionId> {
        let state = self.state.read().ok()?;
        let mut records = state.threads.iter();
        let record = records.find(|record| record.summary.id == thread_id)?;
        state.home_of(record)
    }

    fn calendars(&self) -> Vec<Calendar> {
        self.state
            .read()
            .map(|s| s.calendars.clone())
            .unwrap_or_default()
    }

    fn set_calendar_visible(
        &self,
        calendar_id: CalendarId,
        visible: bool,
    ) -> Result<(), BackendError> {
        let mut state = self
            .state
            .write()
            .map_err(|_| BackendError::Failed("state lock poisoned".to_string()))?;
        let cal = state
            .calendars
            .iter_mut()
            .find(|c| c.id == calendar_id)
            .ok_or_else(|| BackendError::NotFound(calendar_id.to_string()))?;
        cal.is_visible = visible;
        let account_id = cal.account_id;
        state.broadcast(DirtyEvent::CalendarChanged {
            account_id,
            calendar_id,
        });
        Ok(())
    }

    fn list_calendar_occurrences(
        &self,
        window_start: DateTime<Utc>,
        window_end: DateTime<Utc>,
        visible_only: bool,
    ) -> Vec<CalendarEventCardVm> {
        let Ok(state) = self.state.read() else {
            return Vec::new();
        };
        let calendars: HashMap<CalendarId, &Calendar> = state
            .calendars
            .iter()
            .filter(|calendar| calendar.is_visible || !visible_only)
            .map(|calendar| (calendar.id, calendar))
            .collect();
        let members: Vec<&CalendarSeriesMember> = state
            .calendar_events
            .iter()
            .filter(|member| calendars.contains_key(&member.event.calendar_id))
            .collect();
        let events: Vec<CalendarEvent> =
            members.iter().map(|member| member.event.clone()).collect();
        let tz = self.display_timezone();
        expand_events_in_window(&events, window_start, window_end, tz)
            .unwrap_or_default()
            .into_iter()
            .filter_map(|occurrence| {
                let member = members
                    .iter()
                    .find(|member| member.event.id == occurrence.event_id)?;
                let master = members.iter().find(|other| {
                    other.event.recurrence_id_utc.is_none()
                        && other.event.calendar_id == member.event.calendar_id
                        && other.event.ical_uid == member.event.ical_uid
                });
                Some(occurrence_card(
                    occurrence,
                    &member.event,
                    member.attendees.clone(),
                    master.map(|master| &master.event),
                    calendars.get(&member.event.calendar_id).copied(),
                    tz,
                ))
            })
            .collect()
    }

    fn find_calendar_conflicts(
        &self,
        window_start: DateTime<Utc>,
        window_end: DateTime<Utc>,
        exclude_ical_uid: Option<&str>,
    ) -> Vec<CalendarConflictVm> {
        let Ok(state) = self.state.read() else {
            return Vec::new();
        };
        find_demo_conflicts(&state, window_start, window_end, exclude_ical_uid)
    }

    fn upsert_calendar_event(
        &self,
        req: CalendarEventUpsertRequest,
    ) -> Result<CalendarUndoReceipt, BackendError> {
        let tz = self.display_timezone();
        let now = Utc::now();
        let mut state = self
            .state
            .write()
            .map_err(|_| BackendError::Failed("state lock poisoned".to_string()))?;
        let account = state
            .accounts
            .iter()
            .find(|account| account.id == req.account_id)
            .ok_or_else(|| BackendError::NotFound(req.account_id.to_string()))?;
        let self_address = account.outbound_email_address();
        let draft = event_draft(&req, tz, self_address);

        let Some(existing) = &req.existing else {
            let ids = NewEventIds {
                event_id: EventId::new_v7(),
                calendar_id: req.calendar_id,
                account_id: req.account_id,
            };
            let created = EventSeries::new_event(ids, &draft, now).map_err(rejected)?;
            let key = series_key(&created).ok_or_else(|| rejected(SeriesError::EventNotFound))?;
            return Ok(CalendarUndoReceipt {
                changes: vec![state.change_series(key, |_| Ok(created))?],
            });
        };
        let key = existing.series_key();
        let edit =
            |series| edit_in_scope(series, existing.recurrence_id_utc, req.scope, &draft, now);
        if existing.calendar_id == req.calendar_id {
            return Ok(CalendarUndoReceipt {
                changes: vec![state.change_series(key, edit)?],
            });
        }
        let moved = edit(state.series(&key))
            .map_err(rejected)?
            .moved_to(req.account_id, req.calendar_id);
        let target = CalendarSeriesKey {
            account_id: req.account_id,
            calendar_id: req.calendar_id,
            ical_uid: key.ical_uid.clone(),
        };
        Ok(CalendarUndoReceipt {
            changes: vec![
                state.change_series(target, |_| Ok(moved))?,
                state.change_series(key, |_| Ok(EventSeries::default()))?,
            ],
        })
    }

    fn delete_calendar_event(
        &self,
        event: &CalendarEventRef,
        scope: RecurrenceScope,
    ) -> Result<CalendarUndoReceipt, BackendError> {
        let mut state = self
            .state
            .write()
            .map_err(|_| BackendError::Failed("state lock poisoned".to_string()))?;
        let change = state.change_series(event.series_key(), |series| {
            delete_in_scope(series, event.recurrence_id_utc, scope, Utc::now())
        })?;
        Ok(CalendarUndoReceipt {
            changes: vec![change],
        })
    }

    fn change_following_events(
        &self,
        req: CalendarEventUpsertRequest,
    ) -> Result<CalendarUndoReceipt, BackendError> {
        let tz = self.display_timezone();
        let now = Utc::now();
        let mut state = self
            .state
            .write()
            .map_err(|_| BackendError::Failed("state lock poisoned".to_string()))?;
        let (existing, recurrence_id) = occurrence_in(&req)?;
        let old_key = existing.series_key();
        let series = state.series(&old_key);
        if starts_with(&series, recurrence_id) {
            drop(state);
            return self.upsert_calendar_event(CalendarEventUpsertRequest {
                scope: RecurrenceScope::EntireSeries,
                ..req
            });
        }
        let account = state
            .accounts
            .iter()
            .find(|account| account.id == req.account_id)
            .ok_or_else(|| BackendError::NotFound(req.account_id.to_string()))?;
        let draft = event_draft(&req, tz, account.outbound_email_address());
        let target = (req.account_id, req.calendar_id);
        let SplitSeries { earlier, later } =
            split_series(series, recurrence_id, target, &draft, now).map_err(rejected)?;
        let new_key = series_key(&later).ok_or_else(|| rejected(SeriesError::EventNotFound))?;
        Ok(CalendarUndoReceipt {
            changes: vec![
                state.change_series(new_key, |_| Ok(later))?,
                state.change_series(old_key, |_| Ok(earlier))?,
            ],
        })
    }

    fn delete_following_events(
        &self,
        event: &CalendarEventRef,
    ) -> Result<CalendarUndoReceipt, BackendError> {
        let recurrence_id = recurrence_id_in(event)?;
        let mut state = self
            .state
            .write()
            .map_err(|_| BackendError::Failed("state lock poisoned".to_string()))?;
        let change = state.change_series(event.series_key(), |series| {
            end_series_before(series, recurrence_id)
        })?;
        Ok(CalendarUndoReceipt {
            changes: vec![change],
        })
    }

    fn undo_calendar_change(&self, receipt: &CalendarUndoReceipt) -> Result<(), BackendError> {
        let mut state = self
            .state
            .write()
            .map_err(|_| BackendError::Failed("state lock poisoned".to_string()))?;
        for change in receipt.changes.iter().rev() {
            let inverse = change.change.inverse();
            state.change_series(change.key.clone(), |series| {
                Ok(EventSeries::from_members(
                    inverse.rebase(series.into_members()),
                ))
            })?;
        }
        Ok(())
    }

    fn respond_calendar_rsvp(&self, req: CalendarRsvpAction) -> Result<RsvpStatus, BackendError> {
        let mut state = self
            .state
            .write()
            .map_err(|_| BackendError::Failed("state lock poisoned".to_string()))?;
        let touched_threads = state.show_rsvp(&req.ical_uid, req.response);

        state
            .calendar_outbox
            .push(CalendarOutboxOp::RespondToInvite {
                account_id: req.account_id,
                calendar_id: req.calendar_id,
                ical_uid: req.ical_uid,
                sequence: req.sequence,
                scope: req.scope,
                response: req.response,
                comment: None,
                source_message_id: req.source_message_id,
            });
        state.broadcast(DirtyEvent::CalendarChanged {
            account_id: req.account_id,
            calendar_id: req.calendar_id,
        });
        if !touched_threads.is_empty() {
            state.broadcast(DirtyEvent::ThreadsChanged {
                account_id: req.account_id,
                thread_ids: touched_threads,
            });
        }
        Ok(req.response)
    }

    fn respond_to_invite(&self, req: InviteRsvpAction) -> Result<RsvpStatus, BackendError> {
        let mut state = self
            .state
            .write()
            .map_err(|_| BackendError::Failed("state lock poisoned".to_string()))?;
        let thread_ids = state.show_rsvp(&req.ical_uid, req.response);
        if thread_ids.is_empty() {
            return Err(BackendError::NotFound(req.message_id.to_string()));
        }
        state.broadcast(DirtyEvent::ThreadsChanged {
            account_id: req.account_id,
            thread_ids,
        });
        Ok(req.response)
    }

    fn set_thread_done(
        &self,
        thread_id: ThreadId,
        is_done: bool,
    ) -> Result<UndoReceipt, BackendError> {
        let mut state = self
            .state
            .write()
            .map_err(|_| BackendError::Failed("state lock poisoned".to_string()))?;
        let record = state.thread_mut(thread_id)?;
        let previous_summary = record.summary.clone();
        let account_id = record.summary.account_id;

        record.in_spam = false;
        if is_done {
            record.summary.in_inbox = false;
            record.summary.is_done_archived = true;
            record.summary.in_trash_only = false;
            record.summary.snoozed_until = None;
        } else {
            record.summary.in_inbox = true;
            record.summary.is_done_archived = false;
            record.summary.in_trash_only = false;
            record.summary.snoozed_until = None;
        }

        state.broadcast(DirtyEvent::ThreadsChanged {
            account_id,
            thread_ids: vec![thread_id],
        });

        Ok(UndoReceipt {
            mutation_id: MutationId::new_v7(),
            label: if is_done {
                SharedString::from("Marked as done")
            } else {
                SharedString::from("Reopened")
            },
            action: UndoAction::SetDone { is_done },
            op: OutboxOp::SetThreadsDone {
                thread_ids: vec![thread_id],
                is_done,
            },
            previous_summary,
        })
    }

    fn set_thread_pinned(
        &self,
        thread_id: ThreadId,
        is_pinned: bool,
    ) -> Result<UndoReceipt, BackendError> {
        let mut state = self
            .state
            .write()
            .map_err(|_| BackendError::Failed("state lock poisoned".to_string()))?;
        let record = state.thread_mut(thread_id)?;
        let previous_summary = record.summary.clone();
        let account_id = record.summary.account_id;
        record.summary.is_pinned = is_pinned;

        state.broadcast(DirtyEvent::ThreadsChanged {
            account_id,
            thread_ids: vec![thread_id],
        });

        Ok(UndoReceipt {
            mutation_id: MutationId::new_v7(),
            label: if is_pinned {
                SharedString::from("Pinned")
            } else {
                SharedString::from("Unpinned")
            },
            action: UndoAction::SetPinned {
                previous_pinned: previous_summary.is_pinned,
            },
            op: OutboxOp::MoveThreads {
                thread_ids: vec![thread_id],
                add_collections: Vec::new(),
                remove_collections: Vec::new(),
            },
            previous_summary,
        })
    }

    fn set_thread_starred(
        &self,
        thread_id: ThreadId,
        is_starred: bool,
    ) -> Result<UndoReceipt, BackendError> {
        let mut state = self
            .state
            .write()
            .map_err(|_| BackendError::Failed("state lock poisoned".to_string()))?;
        let record = state.thread_mut(thread_id)?;
        let previous_summary = record.summary.clone();
        let account_id = record.summary.account_id;
        record.summary.is_starred = is_starred;
        let message_ids: Vec<MessageId> = record.messages.iter().map(|m| m.message.id).collect();
        for detail in &mut record.messages {
            detail.message.is_starred = is_starred;
        }

        state.broadcast(DirtyEvent::ThreadsChanged {
            account_id,
            thread_ids: vec![thread_id],
        });

        Ok(UndoReceipt {
            mutation_id: MutationId::new_v7(),
            label: if is_starred {
                SharedString::from("Starred")
            } else {
                SharedString::from("Unstarred")
            },
            action: UndoAction::SetStarred { is_starred },
            op: OutboxOp::SetStarredState {
                message_ids,
                is_starred,
            },
            previous_summary,
        })
    }

    fn set_thread_unread(
        &self,
        thread_id: ThreadId,
        is_unread: bool,
    ) -> Result<UndoReceipt, BackendError> {
        let mut state = self
            .state
            .write()
            .map_err(|_| BackendError::Failed("state lock poisoned".to_string()))?;
        let record = state.thread_mut(thread_id)?;
        let previous_summary = record.summary.clone();
        let account_id = record.summary.account_id;
        record.summary.unread_count = if is_unread { 1 } else { 0 };
        let message_ids: Vec<MessageId> = record.messages.iter().map(|m| m.message.id).collect();
        if let Some(last) = record.messages.last_mut() {
            last.message.is_unread = is_unread;
        }

        state.broadcast(DirtyEvent::ThreadsChanged {
            account_id,
            thread_ids: vec![thread_id],
        });

        Ok(UndoReceipt {
            mutation_id: MutationId::new_v7(),
            label: if is_unread {
                SharedString::from("Marked as unread")
            } else {
                SharedString::from("Marked as read")
            },
            action: UndoAction::SetUnread { is_unread },
            op: OutboxOp::SetReadState {
                message_ids,
                is_unread,
            },
            previous_summary,
        })
    }

    fn snooze_thread(
        &self,
        thread_id: ThreadId,
        wake_at: DateTime<Utc>,
    ) -> Result<UndoReceipt, BackendError> {
        let mut state = self
            .state
            .write()
            .map_err(|_| BackendError::Failed("state lock poisoned".to_string()))?;
        let record = state.thread_mut(thread_id)?;
        let previous_summary = record.summary.clone();
        let account_id = record.summary.account_id;
        record.summary.in_inbox = false;
        record.summary.is_done_archived = false;
        record.summary.snoozed_until = Some(wake_at);

        state.broadcast(DirtyEvent::ThreadsChanged {
            account_id,
            thread_ids: vec![thread_id],
        });

        Ok(UndoReceipt {
            mutation_id: MutationId::new_v7(),
            label: SharedString::from("Snoozed"),
            action: UndoAction::Snooze,
            op: OutboxOp::MoveThreads {
                thread_ids: vec![thread_id],
                add_collections: Vec::new(),
                remove_collections: Vec::new(),
            },
            previous_summary,
        })
    }

    fn set_thread_muted(
        &self,
        thread_id: ThreadId,
        is_muted: bool,
    ) -> Result<UndoReceipt, BackendError> {
        let mut state = self
            .state
            .write()
            .map_err(|_| BackendError::Failed("state lock poisoned".to_string()))?;
        let record = state.thread_mut(thread_id)?;
        let previous_summary = record.summary.clone();
        let account_id = record.summary.account_id;
        record.summary.is_muted = is_muted;
        if is_muted && record.summary.in_inbox {
            record.summary.in_inbox = false;
            record.summary.is_done_archived = true;
        }

        state.broadcast(DirtyEvent::ThreadsChanged {
            account_id,
            thread_ids: vec![thread_id],
        });

        Ok(UndoReceipt {
            mutation_id: MutationId::new_v7(),
            label: if is_muted {
                SharedString::from("Muted")
            } else {
                SharedString::from("Unmuted")
            },
            action: UndoAction::SetMuted {
                previous_muted: previous_summary.is_muted,
                restore_to_inbox: previous_summary.in_inbox,
            },
            op: OutboxOp::MoveThreads {
                thread_ids: vec![thread_id],
                add_collections: Vec::new(),
                remove_collections: Vec::new(),
            },
            previous_summary,
        })
    }

    fn trash_thread(&self, thread_id: ThreadId) -> Result<UndoReceipt, BackendError> {
        let mut state = self
            .state
            .write()
            .map_err(|_| BackendError::Failed("state lock poisoned".to_string()))?;
        let record = state.thread_mut(thread_id)?;
        let previous_summary = record.summary.clone();
        let account_id = record.summary.account_id;
        record.in_spam = false;
        record.summary.in_inbox = false;
        record.summary.is_done_archived = false;
        record.summary.in_trash_only = true;
        record.summary.snoozed_until = None;

        state.broadcast(DirtyEvent::ThreadsChanged {
            account_id,
            thread_ids: vec![thread_id],
        });

        Ok(UndoReceipt {
            mutation_id: MutationId::new_v7(),
            label: SharedString::from("Moved to Trash"),
            action: UndoAction::Trash {
                restore_to_inbox: previous_summary.in_inbox,
            },
            op: OutboxOp::TrashThreads {
                thread_ids: vec![thread_id],
            },
            previous_summary,
        })
    }

    fn move_thread(
        &self,
        thread_id: ThreadId,
        collection_id: CollectionId,
    ) -> Result<UndoReceipt, BackendError> {
        let mut state = self
            .state
            .write()
            .map_err(|_| BackendError::Failed("state lock poisoned".to_string()))?;
        let mut folders = state.collections.iter();
        let folder = folders
            .find(|folder| folder.id == collection_id)
            .cloned()
            .ok_or_else(|| BackendError::NotFound(collection_id.to_string()))?;
        state.file_thread(thread_id, &folder)
    }

    fn set_thread_spam(
        &self,
        thread_id: ThreadId,
        is_spam: bool,
    ) -> Result<UndoReceipt, BackendError> {
        let role = if is_spam {
            SystemRole::Spam
        } else {
            SystemRole::Inbox
        };
        let folder = {
            let mut state = self
                .state
                .write()
                .map_err(|_| BackendError::Failed("state lock poisoned".to_string()))?;
            let account_id = state.thread_mut(thread_id)?.summary.account_id;
            state.folder_with_role(account_id, role)
        };
        let folder = folder.ok_or_else(|| BackendError::NotFound("folder".to_string()))?;
        self.move_thread(thread_id, folder)
    }

    fn delete_thread_forever(&self, thread_id: ThreadId) -> Result<(), BackendError> {
        let mut state = self
            .state
            .write()
            .map_err(|_| BackendError::Failed("state lock poisoned".to_string()))?;
        match state.delete_threads(|record| record.summary.id == thread_id) {
            0 => Err(BackendError::NotFound(thread_id.to_string())),
            _ => Ok(()),
        }
    }

    fn empty_trash(&self, account_id: Option<AccountId>) -> Result<usize, BackendError> {
        let mut state = self
            .state
            .write()
            .map_err(|_| BackendError::Failed("state lock poisoned".to_string()))?;
        Ok(state.delete_threads(|record| {
            record.summary.in_trash_only
                && account_id.is_none_or(|id| record.summary.account_id == id)
        }))
    }

    fn empty_spam(&self, account_id: Option<AccountId>) -> Result<usize, BackendError> {
        let mut state = self
            .state
            .write()
            .map_err(|_| BackendError::Failed("state lock poisoned".to_string()))?;
        Ok(state.delete_threads(|record| {
            record.in_spam && account_id.is_none_or(|id| record.summary.account_id == id)
        }))
    }

    fn undo_mutation(&self, receipt: &UndoReceipt) -> Result<(), BackendError> {
        let mut state = self
            .state
            .write()
            .map_err(|_| BackendError::Failed("state lock poisoned".to_string()))?;
        let thread_id = receipt.previous_summary.id;
        let account_id = receipt.previous_summary.account_id;
        let was_spam = match receipt.action {
            UndoAction::Refile { from, .. } => state.role_of(from) == Some(SystemRole::Spam),
            _ => false,
        };
        let record = state.thread_mut(thread_id)?;
        record.summary = receipt.previous_summary.clone();
        record.in_spam = was_spam;

        state.broadcast(DirtyEvent::ThreadsChanged {
            account_id,
            thread_ids: vec![thread_id],
        });
        Ok(())
    }

    fn load_raw_message(&self, message_id: MessageId) -> Result<Vec<u8>, BackendError> {
        let state = self
            .state
            .read()
            .map_err(|_| BackendError::Failed("state lock poisoned".to_string()))?;
        if let Some(raw) = state.raw_drafts.get(&message_id) {
            return Ok(raw.clone());
        }
        let detail = state
            .threads
            .iter()
            .flat_map(|record| &record.messages)
            .find(|detail| detail.message.id == message_id)
            .ok_or_else(|| BackendError::NotFound(message_id.to_string()))?;
        let message = &detail.message;
        let from = message
            .from
            .first()
            .cloned()
            .ok_or_else(|| BackendError::NotFound("sender".to_string()))?;
        build_rfc5322_message(&OutgoingMessageDraft {
            message_id: message.rfc_message_id.clone(),
            in_reply_to: message.in_reply_to.clone(),
            references: message.references.clone(),
            from,
            to: message.to.clone(),
            cc: message.cc.clone(),
            bcc: Vec::new(),
            reply_to: message.reply_to.clone(),
            subject: message.subject.clone(),
            date: Some(message.sent_at),
            text_plain: message.plain_search_text.clone(),
            text_html: detail.ast.sanitized_html.clone(),
            inline_resources: Vec::new(),
            attachments: Vec::new(),
            calendar_part: None,
        })
        .map_err(|err| BackendError::Failed(err.to_string()))
    }

    fn search_contacts(&self, prefix: &str, limit: usize) -> Vec<ContactFrecency> {
        let needle = prefix.trim().to_lowercase();
        let Ok(state) = self.state.read() else {
            return Vec::new();
        };
        let mut matched: Vec<ContactFrecency> = state
            .contacts
            .iter()
            .filter(|c| {
                needle.is_empty()
                    || c.email.to_lowercase().contains(&needle)
                    || c.display_name.to_lowercase().contains(&needle)
            })
            .cloned()
            .collect();
        matched.sort_by(|a, b| {
            b.sent_count
                .cmp(&a.sent_count)
                .then_with(|| b.last_interaction_at.cmp(&a.last_interaction_at))
        });
        matched.truncate(limit);
        matched
    }

    fn save_draft(&self, draft: ComposerDraftPayload) -> Result<DraftSavedReceipt, BackendError> {
        let mut state = self
            .state
            .write()
            .map_err(|_| BackendError::Failed("state lock poisoned".to_string()))?;
        state.store_draft(draft)
    }

    fn delete_draft(
        &self,
        _account_id: AccountId,
        draft_message_id: MessageId,
    ) -> Result<(), BackendError> {
        let mut state = self
            .state
            .write()
            .map_err(|_| BackendError::Failed("state lock poisoned".to_string()))?;
        state.remove_draft(draft_message_id);
        Ok(())
    }

    fn enqueue_send(
        &self,
        draft: ComposerDraftPayload,
        hold_duration_secs: Option<u16>,
    ) -> Result<SendQueuedReceipt, BackendError> {
        let mut state = self
            .state
            .write()
            .map_err(|_| BackendError::Failed("state lock poisoned".to_string()))?;
        let account = state
            .accounts
            .iter()
            .find(|a| a.id == draft.account_id)
            .or_else(|| state.accounts.first())
            .cloned()
            .ok_or_else(|| BackendError::NotFound("account".to_string()))?;

        let delay = match hold_duration_secs {
            Some(0) => 0,
            Some(secs) => secs.clamp(5, 30),
            None => account.settings.undo_send_delay_secs.clamp(5, 30),
        };
        let now = Utc::now();
        let compiled = compile_markdown_to_mime(&draft.compose_request(&account, now))
            .map_err(|e| BackendError::Failed(e.to_string()))?;

        if let Some(draft_id) = draft.draft_message_id {
            state.remove_draft(draft_id);
        }

        let mutation_id = MutationId::new_v7();
        let receipt = SendQueuedReceipt {
            mutation_id,
            account_id: account.id,
            rfc_message_id: compiled.rfc_message_id.clone(),
            not_before: now + Duration::seconds(i64::from(delay)),
            hold_duration_secs: delay,
            draft,
        };
        state.pending_sends.insert(
            mutation_id,
            DemoPendingSend {
                receipt: receipt.clone(),
                compiled,
            },
        );
        Ok(receipt)
    }

    fn cancel_undo_send(&self, mutation_id: MutationId) -> Result<bool, BackendError> {
        let mut state = self
            .state
            .write()
            .map_err(|_| BackendError::Failed("state lock poisoned".to_string()))?;
        let Some(pending) = state.pending_sends.remove(&mutation_id) else {
            return Ok(false);
        };
        let draft = pending.receipt.draft;
        if draft.draft_message_id.is_some() {
            state.store_draft(draft)?;
        }
        Ok(true)
    }

    fn flush_due_sends(&self) -> Result<usize, BackendError> {
        let now = Utc::now();
        let mut state = self
            .state
            .write()
            .map_err(|_| BackendError::Failed("state lock poisoned".to_string()))?;
        let due_ids: Vec<MutationId> = state
            .pending_sends
            .iter()
            .filter(|(_, item)| item.receipt.not_before <= now)
            .map(|(id, _)| *id)
            .collect();
        let mut flushed = 0usize;
        for id in due_ids {
            if let Some(item) = state.pending_sends.remove(&id) {
                record_demo_sent_frecency(&mut state.contacts, &item.receipt.draft, now);
                state.sent_messages.push(item.compiled);
                flushed += 1;
            }
        }
        Ok(flushed)
    }

    fn has_pending_hold_sends(&self) -> bool {
        self.state
            .read()
            .map(|s| !s.pending_sends.is_empty())
            .unwrap_or(false)
    }

    fn flush_all_holds_on_quit(&self) -> Result<usize, BackendError> {
        let now = Utc::now();
        let mut state = self
            .state
            .write()
            .map_err(|_| BackendError::Failed("state lock poisoned".to_string()))?;
        let drained: Vec<DemoPendingSend> = state.pending_sends.drain().map(|(_, v)| v).collect();
        let count = drained.len();
        for item in drained {
            record_demo_sent_frecency(&mut state.contacts, &item.receipt.draft, now);
            state.sent_messages.push(item.compiled);
        }
        Ok(count)
    }

    fn sender_preference(&self, sender_email_or_domain: &str) -> SenderPreference {
        let key = sender_email_or_domain.trim().to_ascii_lowercase();
        if let Ok(state) = self.state.read()
            && let Some(pref) = state.sender_preferences.get(&key)
        {
            return pref.clone();
        }
        SenderPreference {
            sender_email_or_domain: key,
            prefer_original_html: false,
            allow_remote_images: false,
            updated_at: Utc::now(),
        }
    }

    fn trusted_image_senders(&self) -> Vec<String> {
        let Ok(state) = self.state.read() else {
            return Vec::new();
        };
        let mut senders: Vec<String> = state
            .sender_preferences
            .values()
            .filter(|preference| preference.allow_remote_images)
            .map(|preference| preference.sender_email_or_domain.clone())
            .collect();
        senders.sort();
        senders
    }

    fn set_sender_preference(&self, mut pref: SenderPreference) -> Result<(), BackendError> {
        pref.sender_email_or_domain = pref.sender_email_or_domain.trim().to_ascii_lowercase();
        let mut state = self
            .state
            .write()
            .map_err(|_| BackendError::Failed("state lock poisoned".to_string()))?;
        state
            .sender_preferences
            .insert(pref.sender_email_or_domain.clone(), pref);
        Ok(())
    }

    fn trigger_sync(&self, account_id: Option<AccountId>) -> Result<(), BackendError> {
        let mut state = self
            .state
            .write()
            .map_err(|_| BackendError::Failed("state lock poisoned".to_string()))?;
        let targets: Vec<AccountId> = state
            .accounts
            .iter()
            .map(|a| a.id)
            .filter(|id| account_id.is_none_or(|target| target == *id))
            .collect();
        for id in targets {
            state.sync_states.insert(id, SyncState::Idle);
            state.last_synced_at.insert(id, Utc::now());
            state.broadcast(DirtyEvent::SyncStatusChanged {
                account_id: id,
                state: SyncState::Idle,
            });
        }
        Ok(())
    }

    fn add_imap_caldav_account(
        &self,
        req: ImapCalDavAccountRequest,
    ) -> Result<Account, BackendError> {
        crate::account_setup::validate_imap_caldav_request(&req)
            .map_err(|err| BackendError::Failed(err.message.to_string()))?;
        let mut state = self
            .state
            .write()
            .map_err(|_| BackendError::Failed("state lock poisoned".to_string()))?;
        reject_duplicate_account(&state.accounts, &req.email)?;
        let accent_palette = [0x3b82f6, 0x10b981, 0xf59e0b, 0x8b5cf6];
        let accent = accent_palette[state.accounts.len() % accent_palette.len()];
        let account = Account {
            id: AccountId::new_v7(),
            provider: ProviderKind::ImapSmtpCalDav,
            primary_email: req.email.trim().to_string(),
            display_name: req.display_name.trim().to_string(),
            accent_color_hex: accent,
            mail_sync_cursor: SyncCursor::None,
            mail_capabilities: ProviderCapabilities::imap_smtp_default(),
            cal_capabilities: CalendarCapabilities::caldav_default(),
            settings: AccountSettings {
                send_as_name: req.send_as_name.as_deref().map(|s| s.trim().to_string()),
                ..AccountSettings::default()
            },
            created_at: Utc::now(),
        };
        state.sync_states.insert(account.id, SyncState::Idle);
        state.last_synced_at.insert(account.id, Utc::now());
        state.servers.insert(account.id, req.servers());
        state.accounts.push(account.clone());
        state.broadcast(DirtyEvent::CollectionsChanged {
            account_id: account.id,
        });
        Ok(account)
    }

    fn remove_account(&self, account_id: AccountId) -> Result<(), BackendError> {
        let mut state = self
            .state
            .write()
            .map_err(|_| BackendError::Failed("state lock poisoned".to_string()))?;
        state.accounts.retain(|account| account.id != account_id);
        state
            .collections
            .retain(|item| item.account_id != account_id);
        state
            .threads
            .retain(|record| record.summary.account_id != account_id);
        state.calendars.retain(|item| item.account_id != account_id);
        state
            .calendar_events
            .retain(|record| record.event.account_id != account_id);
        state.sync_states.remove(&account_id);
        state.last_synced_at.remove(&account_id);
        state.servers.remove(&account_id);
        state.broadcast(DirtyEvent::CollectionsChanged { account_id });
        Ok(())
    }

    fn verify_account_connection(
        &self,
        req: ImapCalDavAccountRequest,
        _existing: Option<AccountId>,
    ) -> ConnectionProbe {
        (self.connection_verifier)(req)
    }

    fn update_imap_caldav_account(
        &self,
        account_id: AccountId,
        req: ImapCalDavAccountRequest,
    ) -> Result<Account, BackendError> {
        crate::account_setup::validate_account_servers(&req)
            .map_err(|err| BackendError::Failed(err.message.to_string()))?;
        let mut state = self
            .state
            .write()
            .map_err(|_| BackendError::Failed("state lock poisoned".to_string()))?;
        let account = state
            .accounts
            .iter_mut()
            .find(|account| account.id == account_id)
            .ok_or_else(|| BackendError::NotFound(account_id.to_string()))?;
        account.display_name = req.display_name.trim().to_string();
        if let Some(send_as_name) = req.send_as_name.as_deref() {
            account.settings.send_as_name = Some(send_as_name.trim().to_string());
        }
        let account = account.clone();
        state.servers.insert(account_id, req.servers());
        state.sync_states.insert(account_id, SyncState::Idle);
        state.last_synced_at.insert(account_id, Utc::now());
        state.broadcast(DirtyEvent::SyncStatusChanged {
            account_id,
            state: SyncState::Idle,
        });
        Ok(account)
    }

    fn update_account_identity(
        &self,
        account_id: AccountId,
        display_name: String,
        send_as_name: Option<String>,
    ) -> Result<Account, BackendError> {
        let mut state = self
            .state
            .write()
            .map_err(|_| BackendError::Failed("state lock poisoned".to_string()))?;
        let account = state
            .accounts
            .iter_mut()
            .find(|account| account.id == account_id)
            .ok_or_else(|| BackendError::NotFound(account_id.to_string()))?;
        let trimmed_display = display_name.trim();
        account.display_name = if trimmed_display.is_empty() {
            account.primary_email.clone()
        } else {
            trimmed_display.to_string()
        };
        account.settings.send_as_name = send_as_name.map(|name| name.trim().to_string());
        let account = account.clone();
        state.broadcast(DirtyEvent::CollectionsChanged { account_id });
        Ok(account)
    }

    fn signature_templates(&self) -> Vec<SignatureTemplate> {
        self.state
            .read()
            .map(|state| state.signature_templates.clone())
            .unwrap_or_default()
    }

    fn upsert_signature_template(
        &self,
        template: SignatureTemplate,
    ) -> Result<SignatureTemplate, BackendError> {
        let normalized = template.normalized();
        if normalized.name.is_empty() {
            return Err(BackendError::Failed(
                "Enter a name for this signature template.".to_string(),
            ));
        }
        let mut state = self
            .state
            .write()
            .map_err(|_| BackendError::Failed("state lock poisoned".to_string()))?;
        if let Some(existing) = state
            .signature_templates
            .iter_mut()
            .find(|item| item.id == normalized.id)
        {
            *existing = normalized.clone();
        } else {
            state.signature_templates.push(normalized.clone());
        }
        Ok(normalized)
    }

    fn delete_signature_template(&self, template_id: &str) -> Result<bool, BackendError> {
        let mut state = self
            .state
            .write()
            .map_err(|_| BackendError::Failed("state lock poisoned".to_string()))?;
        let before = state.signature_templates.len();
        state
            .signature_templates
            .retain(|item| item.id != template_id);
        let removed = state.signature_templates.len() != before;
        if removed {
            let mut affected = Vec::new();
            for account in &mut state.accounts {
                let mut changed = false;
                if account.settings.default_new_signature_id.as_deref() == Some(template_id) {
                    account.settings.default_new_signature_id = None;
                    changed = true;
                }
                if account.settings.default_reply_signature_id.as_deref() == Some(template_id) {
                    account.settings.default_reply_signature_id = None;
                    changed = true;
                }
                if changed {
                    affected.push(account.id);
                }
            }
            for account_id in affected {
                state.broadcast(DirtyEvent::CollectionsChanged { account_id });
            }
        }
        Ok(removed)
    }

    fn set_account_default_signatures(
        &self,
        account_id: AccountId,
        default_new_signature_id: Option<String>,
        default_reply_signature_id: Option<String>,
    ) -> Result<Account, BackendError> {
        let mut state = self
            .state
            .write()
            .map_err(|_| BackendError::Failed("state lock poisoned".to_string()))?;
        let clean = |id: Option<String>| {
            id.map(|value| value.trim().to_string())
                .filter(|value| !value.is_empty())
        };
        let account = state
            .accounts
            .iter_mut()
            .find(|account| account.id == account_id)
            .ok_or_else(|| BackendError::NotFound(account_id.to_string()))?;
        account.settings.default_new_signature_id = clean(default_new_signature_id);
        account.settings.default_reply_signature_id = clean(default_reply_signature_id);
        let account = account.clone();
        state.broadcast(DirtyEvent::CollectionsChanged { account_id });
        Ok(account)
    }

    fn save_account_settings(
        &self,
        account_id: AccountId,
        settings: AccountSettings,
    ) -> Result<Account, BackendError> {
        let mut state = self
            .state
            .write()
            .map_err(|_| BackendError::Failed("state lock poisoned".to_string()))?;
        let account = state
            .accounts
            .iter_mut()
            .find(|account| account.id == account_id)
            .ok_or_else(|| BackendError::NotFound(account_id.to_string()))?;
        account.settings = settings;
        let account = account.clone();
        state.broadcast(DirtyEvent::CollectionsChanged { account_id });
        Ok(account)
    }

    fn account_servers(&self, account_id: AccountId) -> Option<AccountServers> {
        self.state.read().ok()?.servers.get(&account_id).cloned()
    }

    fn account_sync_details(&self) -> HashMap<AccountId, AccountSyncDetails> {
        let Ok(state) = self.state.read() else {
            return HashMap::new();
        };
        state
            .last_synced_at
            .iter()
            .map(|(account_id, at)| {
                (
                    *account_id,
                    AccountSyncDetails {
                        last_synced_at: Some(*at),
                        pending_changes: 0,
                    },
                )
            })
            .collect()
    }

    fn stage_attachment_for_preview(
        &self,
        attachment_id: AttachmentId,
    ) -> Result<StagedAttachmentPreview, BackendError> {
        let (meta, payload) = {
            let state = self
                .state
                .read()
                .map_err(|_| BackendError::Failed("state lock poisoned".to_string()))?;
            let meta = state
                .threads
                .iter()
                .flat_map(|t| t.attachments.iter())
                .find(|a| a.id == attachment_id)
                .cloned()
                .ok_or_else(|| BackendError::NotFound(attachment_id.to_string()))?;
            let payload = state
                .attachment_payloads
                .get(&attachment_id)
                .cloned()
                .unwrap_or_else(|| {
                    format!(
                        "gpui-mail attachment preview\nfilename: {}\nmime: {}\nsize: {} bytes\n",
                        meta.filename, meta.mime_type, meta.byte_size
                    )
                    .into_bytes()
                });
            (meta, payload)
        };

        let nfc_filename = normalize_filename_nfc(&meta.filename);
        let stage_dir = std::env::temp_dir()
            .join("gpui-mail-preview-cache")
            .join(attachment_id.to_string());
        std::fs::create_dir_all(&stage_dir)
            .map_err(|err| BackendError::Failed(format!("create preview cache dir: {err}")))?;
        let local_path = stage_dir.join(&nfc_filename);
        std::fs::write(&local_path, payload)
            .map_err(|err| BackendError::Failed(format!("write preview attachment: {err}")))?;
        if let Ok(mut state) = self.state.write() {
            let mut attachments = state
                .threads
                .iter_mut()
                .flat_map(|thread| thread.attachments.iter_mut());
            if let Some(attachment) = attachments.find(|it| it.id == attachment_id) {
                attachment.local_cache_relpath = Some(format!("{attachment_id}/{nfc_filename}"));
            }
        }

        Ok(StagedAttachmentPreview {
            attachment_id,
            nfc_filename,
            mime_type: meta.mime_type,
            local_path,
        })
    }

    fn sync_states(&self) -> HashMap<AccountId, SyncState> {
        self.state
            .read()
            .map(|s| s.sync_states.clone())
            .unwrap_or_default()
    }

    fn subscribe_dirty(&self) -> async_channel::Receiver<DirtyEvent> {
        let (tx, rx) = async_channel::unbounded();
        if let Ok(mut state) = self.state.write() {
            state.subscribers.push(tx);
        }
        rx
    }

    fn reset_all_local_data(&self) -> BoxFuture<'static, Result<(), BackendError>> {
        let state = Arc::clone(&self.state);
        Box::pin(async move {
            let mut guard = state
                .write()
                .map_err(|_| BackendError::Failed("state lock poisoned".to_string()))?;
            let account_ids: Vec<AccountId> = guard.accounts.iter().map(|a| a.id).collect();
            guard.accounts.clear();
            guard.collections.clear();
            guard.threads.clear();
            guard.calendars.clear();
            guard.calendar_events.clear();
            guard.calendar_outbox.clear();
            guard.raw_drafts.clear();
            guard.sent_messages.clear();
            guard.sync_states.clear();
            guard.last_synced_at.clear();
            guard.pending_sends.clear();
            guard.sender_preferences.clear();
            guard.contacts.clear();
            guard.attachment_payloads.clear();
            guard.signature_templates.clear();
            guard.servers.clear();
            for account_id in account_ids {
                guard.broadcast(DirtyEvent::CollectionsChanged { account_id });
            }
            Ok(())
        })
    }

    fn clear_local_sync_cache(&self) -> BoxFuture<'static, Result<(), BackendError>> {
        let state = Arc::clone(&self.state);
        Box::pin(async move {
            let mut guard = state
                .write()
                .map_err(|_| BackendError::Failed("state lock poisoned".to_string()))?;
            if !guard.pending_sends.is_empty() {
                return Err(BackendError::Failed(CACHE_HAS_PENDING_CHANGES.to_string()));
            }
            let account_ids: Vec<AccountId> = guard.accounts.iter().map(|a| a.id).collect();
            guard.collections.clear();
            guard.threads.clear();
            guard.calendars.clear();
            guard.calendar_events.clear();
            guard.calendar_outbox.clear();
            guard.attachment_payloads.clear();
            guard.last_synced_at.clear();
            for account_id in account_ids {
                guard.sync_states.insert(account_id, SyncState::Idle);
                guard.broadcast(DirtyEvent::CollectionsChanged { account_id });
            }
            Ok(())
        })
    }

    fn rebuild_email_ast_cache(&self) -> Result<usize, BackendError> {
        let guard = self
            .state
            .read()
            .map_err(|_| BackendError::Failed("state lock poisoned".to_string()))?;
        let count = guard.threads.iter().map(|t| t.messages.len()).sum();
        Ok(count)
    }

    fn developer_diagnostics(&self) -> DeveloperDiagnostics {
        if let Some(diagnostics) = &self.diagnostics {
            return diagnostics.as_ref().clone();
        }
        let Ok(guard) = self.state.read() else {
            return DeveloperDiagnostics {
                is_alpha_build: default_is_alpha_build(),
                app_version: running_app_version(),
                data_dir: None,
                sqlite_bytes: 0,
                blobs_bytes: 0,
                total_messages: 0,
                hydrated_messages: 0,
                header_only_messages: 0,
                pending_outbox_mutations: 0,
                accounts: Vec::new(),
            };
        };
        let mut total_messages = 0usize;
        let mut hydrated_messages = 0usize;
        for thread in &guard.threads {
            for detail in &thread.messages {
                total_messages += 1;
                if detail.message.body_cache_state == BodyCacheState::BodyCached {
                    hydrated_messages += 1;
                }
            }
        }
        let header_only_messages = total_messages.saturating_sub(hydrated_messages);
        let accounts = guard
            .accounts
            .iter()
            .map(|account| AccountTransportDiagnostic {
                account_id: account.id,
                provider: account.provider,
                push_mode: PushTransportMode::PollingFallback,
                sync_state: guard
                    .sync_states
                    .get(&account.id)
                    .cloned()
                    .unwrap_or(SyncState::Idle),
            })
            .collect();
        DeveloperDiagnostics {
            is_alpha_build: default_is_alpha_build(),
            app_version: running_app_version(),
            data_dir: None,
            sqlite_bytes: 0,
            blobs_bytes: 0,
            total_messages,
            hydrated_messages,
            header_only_messages,
            pending_outbox_mutations: guard.pending_sends.len(),
            accounts,
        }
    }
}

fn find_demo_conflicts(
    state: &DemoState,
    window_start: DateTime<Utc>,
    window_end: DateTime<Utc>,
    exclude_ical_uid: Option<&str>,
) -> Vec<CalendarConflictVm> {
    let cal_by_id: HashMap<CalendarId, &Calendar> =
        state.calendars.iter().map(|c| (c.id, c)).collect();
    let mut hits = Vec::new();
    for rec in &state.calendar_events {
        let ev = &rec.event;
        if ev.is_all_day {
            continue;
        }
        if ev.self_rsvp == Some(RsvpStatus::Declined) {
            continue;
        }
        if exclude_ical_uid.is_some_and(|uid| uid == ev.ical_uid) {
            continue;
        }
        if ev.end_utc <= window_start || ev.start_utc >= window_end {
            continue;
        }
        let color_hex = cal_by_id
            .get(&ev.calendar_id)
            .map(|c| c.color_hex)
            .unwrap_or(0x3b82f6);
        hits.push(CalendarConflictVm {
            event_id: ev.id,
            calendar_id: ev.calendar_id,
            account_id: ev.account_id,
            ical_uid: ev.ical_uid.clone(),
            summary: ev.summary.clone(),
            start_utc: ev.start_utc,
            end_utc: ev.end_utc,
            calendar_color_hex: color_hex,
            location: ev.location.clone(),
            conference_url: ev.conference_url.clone(),
        });
    }
    hits.sort_by_key(|c| (c.start_utc, c.end_utc));
    hits
}

fn build_demo_correlated_invite(
    state: &DemoState,
    account_id: AccountId,
    source_message_id: MessageId,
    banner: &CalendarInviteBanner,
) -> CorrelatedInviteVm {
    let matched = state
        .calendar_events
        .iter()
        .find(|r| r.event.ical_uid == banner.ical_uid);
    let (
        start_utc,
        end_utc,
        updated_on_calendar,
        calendar_sequence,
        location,
        conference_url,
        organizer,
        rrule_summary,
        is_recurring,
        self_rsvp,
        event_id,
        calendar_id,
        attendees,
    ) = if let Some(rec) = matched {
        let ev = &rec.event;
        let updated =
            ev.sequence > 0 || ev.start_utc != banner.start_utc || ev.end_utc != banner.end_utc;
        (
            ev.start_utc,
            ev.end_utc,
            updated,
            Some(ev.sequence),
            ev.location.clone().or_else(|| banner.location.clone()),
            ev.conference_url
                .clone()
                .or_else(|| banner.conference_url.clone()),
            ev.organizer.clone().or_else(|| banner.organizer.clone()),
            ev.rrule
                .as_deref()
                .map(|rule| summarize_rrule(rule, resolve_display_timezone(None))),
            ev.rrule.is_some(),
            ev.self_rsvp.or(banner.self_rsvp),
            Some(ev.id),
            Some(ev.calendar_id),
            rec.attendees.clone(),
        )
    } else {
        (
            banner.start_utc,
            banner.end_utc,
            false,
            None,
            banner.location.clone(),
            banner.conference_url.clone(),
            banner.organizer.clone(),
            None,
            false,
            banner.self_rsvp,
            None,
            None,
            Vec::new(),
        )
    };

    let conflicts = find_demo_conflicts(state, start_utc, end_utc, Some(&banner.ical_uid));
    CorrelatedInviteVm {
        ical_uid: banner.ical_uid.clone(),
        summary: banner.summary.clone(),
        start_utc,
        end_utc,
        invite_snapshot_start: banner.start_utc,
        invite_snapshot_end: banner.end_utc,
        updated_on_calendar,
        calendar_sequence,
        invite_sequence: 0,
        location,
        conference_url,
        organizer,
        rrule_summary,
        is_recurring,
        self_rsvp,
        is_cancelled: banner.method == ItipMethod::Cancel,
        is_reply_waiting: false,
        event_id,
        calendar_id,
        account_id,
        source_message_id: Some(source_message_id),
        attendees,
        conflicts,
    }
}

fn record_demo_sent_frecency(
    contacts: &mut Vec<ContactFrecency>,
    draft: &ComposerDraftPayload,
    now: DateTime<Utc>,
) {
    for addr in draft.to.iter().chain(draft.cc.iter()) {
        let norm = addr.normalized_email();
        if let Some(existing) = contacts
            .iter_mut()
            .find(|c| c.email.eq_ignore_ascii_case(&norm))
        {
            existing.sent_count = existing.sent_count.saturating_add(1);
            existing.last_interaction_at = now;
        } else {
            contacts.push(ContactFrecency {
                email: norm,
                display_name: addr.name.clone().unwrap_or_default(),
                sent_count: 1,
                received_count: 0,
                last_interaction_at: now,
            });
        }
    }
}

/// `role` is the one of the folder that an `AccountCollection` scope names.
fn matches_scope(
    rec: &DemoThreadRecord,
    scope: MailboxScope,
    inbox_filter: InboxFilterMode,
    role: Option<SystemRole>,
) -> bool {
    let s = &rec.summary;
    match scope {
        MailboxScope::UnifiedInbox => matches_inbox_filter(rec, inbox_filter),
        MailboxScope::UnifiedDone => s.is_done_archived && !s.in_trash_only,
        MailboxScope::UnifiedSnoozed => s.snoozed_until.is_some() && !s.in_trash_only,
        MailboxScope::UnifiedSent => rec.in_sent && !s.in_trash_only,
        MailboxScope::UnifiedDrafts => rec.in_drafts && !s.in_trash_only,
        MailboxScope::UnifiedSpam => rec.in_spam && !s.in_trash_only,
        MailboxScope::UnifiedTrash => s.in_trash_only,
        MailboxScope::AccountInbox(account_id) => {
            s.account_id == account_id && matches_inbox_filter(rec, inbox_filter)
        }
        MailboxScope::AccountCollection(account_id, collection_id) => {
            let is_in_folder = match role {
                Some(SystemRole::Inbox) => s.in_inbox,
                Some(SystemRole::Archive) => s.is_done_archived,
                Some(SystemRole::Sent) => rec.in_sent,
                Some(SystemRole::Drafts) => rec.in_drafts,
                Some(SystemRole::Spam) => rec.in_spam,
                Some(SystemRole::Trash) => s.in_trash_only,
                _ => s.collection_badges.contains(&collection_id),
            };
            let is_hidden = s.in_trash_only && role != Some(SystemRole::Trash);
            s.account_id == account_id && !is_hidden && is_in_folder
        }
    }
}

fn matches_inbox_filter(rec: &DemoThreadRecord, mode: InboxFilterMode) -> bool {
    let summary = &rec.summary;
    if summary.in_trash_only {
        return false;
    }
    match mode {
        InboxFilterMode::ActiveOnly => summary.is_active(),
        InboxFilterMode::DoneOnly => summary.is_done_archived,
        InboxFilterMode::ActiveAndDoneInline => summary.is_active() || summary.is_done_archived,
        InboxFilterMode::All => {
            !rec.in_spam
                && (!rec.in_drafts
                    || summary.in_inbox
                    || summary.is_done_archived
                    || rec.in_sent
                    || summary.snoozed_until.is_some()
                    || !summary.collection_badges.is_empty())
        }
    }
}

fn matches_search(rec: &DemoThreadRecord, chips: &[SearchChip], free_lower: &str) -> bool {
    let s = &rec.summary;
    for chip in chips {
        let ok = match chip {
            SearchChip::From(needle) => {
                let needle_lower = needle.to_lowercase();
                s.participants_preview.iter().any(|p| {
                    p.email.to_lowercase().contains(&needle_lower)
                        || p.name
                            .as_deref()
                            .is_some_and(|n| n.to_lowercase().contains(&needle_lower))
                })
            }
            SearchChip::IsDone => s.is_done_archived,
            SearchChip::IsUnread => s.unread_count > 0,
            SearchChip::HasAttachment => s.has_attachments,
            SearchChip::HasInvite => s.has_calendar_invite,
        };
        if !ok {
            return false;
        }
    }

    if free_lower.is_empty() {
        return true;
    }

    s.subject.to_lowercase().contains(free_lower)
        || s.snippet.to_lowercase().contains(free_lower)
        || s.participants_preview.iter().any(|p| {
            p.email.to_lowercase().contains(free_lower)
                || p.name
                    .as_deref()
                    .is_some_and(|n| n.to_lowercase().contains(free_lower))
        })
        || rec.messages.iter().any(|m| {
            m.message
                .plain_search_text
                .to_lowercase()
                .contains(free_lower)
        })
        || rec
            .attachments
            .iter()
            .any(|a| a.filename.to_lowercase().contains(free_lower))
}

#[cfg(test)]
mod version_tests {
    use super::*;

    #[test]
    fn parse_info_plist_short_version_detects_alpha_and_stable_versions() {
        let alpha_plist = br#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>CFBundleIdentifier</key>
    <string>com.pigeon.mail</string>
    <key>CFBundleShortVersionString</key>
    <string>0.0.2-alpha.2</string>
</dict>
</plist>"#;
        let alpha = parse_info_plist_short_version(alpha_plist).expect("alpha version");
        assert_eq!(alpha, "0.0.2-alpha.2");
        assert!(is_alpha_version(&alpha));

        let stable_plist = br#"<plist version="1.0"><dict>
            <key>CFBundleShortVersionString</key><string>0.0.1</string>
        </dict></plist>"#;
        let stable = parse_info_plist_short_version(stable_plist).expect("stable version");
        assert_eq!(stable, "0.0.1");
        assert!(!is_alpha_version(&stable));

        assert_eq!(
            parse_info_plist_short_version(b"<plist><dict></dict></plist>"),
            None
        );
    }
}
