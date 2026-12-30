use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Arc, RwLock};

use async_trait::async_trait;
use chrono::{DateTime, Duration, Utc};
use pigeon_core::email_ast::{EmailAst, EmailBodyInput, build_email_ast};
use pigeon_core::mime::parse_mime_message;
use pigeon_core::model::{
    AccountId, AccountIdentity, BackfillOutcome, BackfillRequest, BodyCacheState,
    CalendarCapabilities, CalendarDeltaItem, CalendarMutationReceipt, CalendarSyncCursor,
    Collection, CollectionId, EmailAddress, ItipMethod, Message, MessageId, MutationId,
    MutationReceipt, OutboxMutation, OutboxOp, OutboxStatus, OutboxTargetKind,
    ProviderCapabilities, RemoteCalendar, RemoteCollection, RemoteMessageRef, SyncCursor,
    SyncDeltaItem, SyncProgress, SystemRole, ThreadId, ThreadSummary, normalize_subject,
};
use pigeon_store::{CopyFlags, FolderCopies, MessageIdentity, MutationTargetMessage};
use thiserror::Error;
use tokio_util::sync::CancellationToken;

#[derive(Debug, Error)]
pub enum PortError {
    #[error("not found: {0}")]
    NotFound(String),

    #[error("conflict: {0}")]
    Conflict(String),

    #[error("storage error: {0}")]
    Storage(String),
}

#[derive(Debug, Error)]
pub enum ConnectorError {
    /// The server could not be reached, or is unavailable for now. Trying again later is all it
    /// takes, however long that is.
    #[error("transient network or server failure: {0}")]
    Transient(String),

    /// The server answered no. That can pass, so a change is tried a few more times before it is
    /// undone.
    #[error("refused by the server: {0}")]
    Refused(String),

    #[error("rate limited; retry after {retry_after_ms}ms")]
    RateLimited { retry_after_ms: u64 },

    #[error("authentication failed or token revoked: {0}")]
    AuthRevoked(String),

    #[error("sync cursor expired: {0}")]
    CursorExpired(String),

    #[error("optimistic concurrency conflict (HTTP 412): {0}")]
    Conflict412(String),

    #[error("permanent protocol rejection: {0}")]
    Permanent(String),

    #[error("local store error: {0}")]
    Store(#[from] PortError),
}

impl ConnectorError {
    /// Whether waiting is enough. Such an error never counts against a pending change.
    pub fn is_transient(&self) -> bool {
        matches!(self, Self::Transient(_) | Self::RateLimited { .. })
    }

    pub fn retry_after_ms(&self) -> Option<u64> {
        match self {
            Self::RateLimited { retry_after_ms } => Some(*retry_after_ms),
            _ => None,
        }
    }

    pub fn is_auth_revoked(&self) -> bool {
        matches!(self, Self::AuthRevoked(_))
    }

    /// The cause on its own, without the category that `Display` puts in front for logs.
    pub fn detail(&self) -> String {
        match self {
            Self::Transient(detail)
            | Self::Refused(detail)
            | Self::AuthRevoked(detail)
            | Self::CursorExpired(detail)
            | Self::Conflict412(detail)
            | Self::Permanent(detail) => detail.clone(),
            Self::RateLimited { .. } | Self::Store(_) => self.to_string(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RealtimeWakeReason {
    RemoteChangeDetected,
    HeartbeatElapsed,
    /// The Mac slept, so the connection is gone and changes may have been missed.
    SystemWoke,
    Cancelled,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PullScope {
    AllFolders,
    ChangedFolders,
    Inbox,
    ChangedInbox,
    NonInboxFolders,
    ChangedNonInboxFolders,
}

impl PullScope {
    pub fn is_inbox_only(self) -> bool {
        matches!(self, Self::Inbox | Self::ChangedInbox)
    }

    pub fn is_non_inbox_only(self) -> bool {
        matches!(self, Self::NonInboxFolders | Self::ChangedNonInboxFolders)
    }

    pub fn changed_only(self) -> bool {
        matches!(
            self,
            Self::ChangedFolders | Self::ChangedInbox | Self::ChangedNonInboxFolders
        )
    }
}

pub(crate) fn folder_sync_rank(role: Option<SystemRole>) -> u8 {
    match role {
        Some(SystemRole::Inbox) => 0,
        Some(SystemRole::Sent) => 1,
        Some(SystemRole::Drafts) => 2,
        Some(SystemRole::Starred) => 3,
        Some(SystemRole::Archive) => 4,
        None | Some(SystemRole::Snoozed) => 5,
        Some(SystemRole::AllMail) => 6,
        Some(SystemRole::Spam) => 7,
        Some(SystemRole::Trash) => 8,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PullOutcome {
    pub cursor: SyncCursor,
    /// `false` when the pull stopped early to let something more urgent through.
    pub is_complete: bool,
    /// `true` when the pull held back non-Inbox work that a Phase 2 pull must commit.
    pub deferred_non_inbox: bool,
}

#[async_trait]
pub trait SyncProgressSink: Send {
    async fn report_progress(&mut self, progress: SyncProgress);
}

/// What a driver works with while it reads from the server.
pub struct SyncContext<'a> {
    pub account_id: AccountId,
    pub cursor: &'a SyncCursor,
    pub store: &'a dyn MailStorePort,
    /// Applies every batch at once, so the store already knows it when the next folder is read.
    pub sink: &'a mut dyn SyncBatchSink<SyncDeltaItem>,
    yield_requested: &'a AtomicBool,
    yield_check: Option<&'a (dyn Fn() -> bool + Send + Sync)>,
    progress_sink: Option<&'a mut dyn SyncProgressSink>,
}

impl<'a> SyncContext<'a> {
    pub fn new(
        account_id: AccountId,
        cursor: &'a SyncCursor,
        store: &'a dyn MailStorePort,
        sink: &'a mut dyn SyncBatchSink<SyncDeltaItem>,
        yield_requested: &'a AtomicBool,
    ) -> Self {
        Self {
            account_id,
            cursor,
            store,
            sink,
            yield_requested,
            yield_check: None,
            progress_sink: None,
        }
    }

    pub fn with_progress_sink(mut self, progress_sink: &'a mut dyn SyncProgressSink) -> Self {
        self.progress_sink = Some(progress_sink);
        self
    }

    pub fn with_yield_check(mut self, yield_check: &'a (dyn Fn() -> bool + Send + Sync)) -> Self {
        self.yield_check = Some(yield_check);
        self
    }

    pub async fn report_progress(&mut self, progress: SyncProgress) {
        if let Some(sink) = &mut self.progress_sink {
            sink.report_progress(progress).await;
        }
    }

    /// Whether a request of the user is waiting for the connection.
    pub fn should_yield(&self) -> bool {
        self.yield_requested.load(Ordering::SeqCst) || self.yield_check.is_some_and(|check| check())
    }
}

/// A search for the server to run, on mail that is not stored here.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash)]
pub struct RemoteSearchQuery {
    pub from: Vec<String>,
    pub to: Vec<String>,
    pub text: Vec<String>,
    pub is_unread: Option<bool>,
    pub is_starred: Option<bool>,
}

/// A change to make on the server. `copies` are the IMAP copies it applies to, one entry for each
/// folder; `remote_thread_ids` serve servers that have threads of their own.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RemoteMutation {
    SetThreadsDone {
        remote_thread_ids: Vec<String>,
        copies: Vec<FolderCopies>,
        is_done: bool,
    },
    MoveThreads {
        remote_thread_ids: Vec<String>,
        copies: Vec<FolderCopies>,
        add_collection_remote_ids: Vec<String>,
        remove_collection_remote_ids: Vec<String>,
    },
    SetReadState {
        remote_message_ids: Vec<String>,
        is_unread: bool,
    },
    SetStarredState {
        remote_message_ids: Vec<String>,
        is_starred: bool,
    },
    TrashThreads {
        remote_thread_ids: Vec<String>,
        copies: Vec<FolderCopies>,
    },
    UntrashThreads {
        remote_thread_ids: Vec<String>,
        copies: Vec<FolderCopies>,
        restore_to_inbox: bool,
    },
    SetThreadsSpam {
        remote_thread_ids: Vec<String>,
        copies: Vec<FolderCopies>,
        is_spam: bool,
    },
    DeleteForever {
        remote_thread_ids: Vec<String>,
        remote_message_ids: Vec<String>,
        copies: Vec<FolderCopies>,
    },
    /// Deletes `uids`, and every message below `below_uid`.
    EmptyFolder {
        collection_remote_id: String,
        remote_message_ids: Vec<String>,
        uids: Vec<u32>,
        below_uid: u32,
    },
    UpsertDraft {
        remote_draft_id: Option<String>,
        remote_thread_id: Option<String>,
        raw_rfc5322: Vec<u8>,
    },
    DeleteDraft {
        remote_draft_id: String,
    },
    SendMessage {
        associated_remote_draft_id: Option<String>,
        remote_thread_id: Option<String>,
        rfc_message_id: String,
        raw_rfc5322: Vec<u8>,
        smtp_transmitted: bool,
    },
}

impl RemoteMutation {
    /// Takes in `other` when both do the same thing, so that one command does it for both.
    /// Returns `other` when they differ.
    pub fn merge(&mut self, other: RemoteMutation) -> Result<(), Box<RemoteMutation>> {
        match (&mut *self, other) {
            (
                Self::SetThreadsDone {
                    remote_thread_ids,
                    copies,
                    is_done,
                },
                Self::SetThreadsDone {
                    remote_thread_ids: more_threads,
                    copies: more_copies,
                    is_done: other_done,
                },
            ) if *is_done == other_done => {
                remote_thread_ids.extend(more_threads);
                add_copies(copies, more_copies);
            }
            (
                Self::MoveThreads {
                    remote_thread_ids,
                    copies,
                    add_collection_remote_ids,
                    remove_collection_remote_ids,
                },
                Self::MoveThreads {
                    remote_thread_ids: more_threads,
                    copies: more_copies,
                    add_collection_remote_ids: other_add,
                    remove_collection_remote_ids: other_remove,
                },
            ) if *add_collection_remote_ids == other_add
                && *remove_collection_remote_ids == other_remove =>
            {
                remote_thread_ids.extend(more_threads);
                add_copies(copies, more_copies);
            }
            (
                Self::SetReadState {
                    remote_message_ids,
                    is_unread,
                },
                Self::SetReadState {
                    remote_message_ids: more_messages,
                    is_unread: other_unread,
                },
            ) if *is_unread == other_unread => remote_message_ids.extend(more_messages),
            (
                Self::SetStarredState {
                    remote_message_ids,
                    is_starred,
                },
                Self::SetStarredState {
                    remote_message_ids: more_messages,
                    is_starred: other_starred,
                },
            ) if *is_starred == other_starred => remote_message_ids.extend(more_messages),
            (
                Self::TrashThreads {
                    remote_thread_ids,
                    copies,
                },
                Self::TrashThreads {
                    remote_thread_ids: more_threads,
                    copies: more_copies,
                },
            ) => {
                remote_thread_ids.extend(more_threads);
                add_copies(copies, more_copies);
            }
            (
                Self::UntrashThreads {
                    remote_thread_ids,
                    copies,
                    restore_to_inbox,
                },
                Self::UntrashThreads {
                    remote_thread_ids: more_threads,
                    copies: more_copies,
                    restore_to_inbox: other_restore,
                },
            ) if *restore_to_inbox == other_restore => {
                remote_thread_ids.extend(more_threads);
                add_copies(copies, more_copies);
            }
            (
                Self::SetThreadsSpam {
                    remote_thread_ids,
                    copies,
                    is_spam,
                },
                Self::SetThreadsSpam {
                    remote_thread_ids: more_threads,
                    copies: more_copies,
                    is_spam: other_spam,
                },
            ) if *is_spam == other_spam => {
                remote_thread_ids.extend(more_threads);
                add_copies(copies, more_copies);
            }
            (
                Self::DeleteForever {
                    remote_thread_ids,
                    remote_message_ids,
                    copies,
                },
                Self::DeleteForever {
                    remote_thread_ids: more_threads,
                    remote_message_ids: more_messages,
                    copies: more_copies,
                },
            ) => {
                remote_thread_ids.extend(more_threads);
                remote_message_ids.extend(more_messages);
                add_copies(copies, more_copies);
            }
            (_, other) => return Err(Box::new(other)),
        }
        Ok(())
    }
}

pub(crate) fn can_coalesce_ops(first: &OutboxOp, next: &OutboxOp) -> bool {
    match (first, next) {
        (
            OutboxOp::SetThreadsDone { is_done: a, .. },
            OutboxOp::SetThreadsDone { is_done: b, .. },
        ) => a == b,
        (
            OutboxOp::MoveThreads {
                add_collections: add_a,
                remove_collections: remove_a,
                ..
            },
            OutboxOp::MoveThreads {
                add_collections: add_b,
                remove_collections: remove_b,
                ..
            },
        ) => add_a == add_b && remove_a == remove_b,
        (
            OutboxOp::SetReadState { is_unread: a, .. },
            OutboxOp::SetReadState { is_unread: b, .. },
        ) => a == b,
        (
            OutboxOp::SetStarredState { is_starred: a, .. },
            OutboxOp::SetStarredState { is_starred: b, .. },
        ) => a == b,
        (OutboxOp::TrashThreads { .. }, OutboxOp::TrashThreads { .. })
        | (OutboxOp::DeleteThreadsForever { .. }, OutboxOp::DeleteThreadsForever { .. }) => true,
        (
            OutboxOp::UntrashThreads {
                restore_to_inbox: a,
                ..
            },
            OutboxOp::UntrashThreads {
                restore_to_inbox: b,
                ..
            },
        ) => a == b,
        (
            OutboxOp::SetThreadsSpam { is_spam: a, .. },
            OutboxOp::SetThreadsSpam { is_spam: b, .. },
        ) => a == b,
        _ => false,
    }
}

fn add_copies(folders: &mut Vec<FolderCopies>, more: Vec<FolderCopies>) {
    for folder in more {
        match folders
            .iter_mut()
            .find(|known| known.collection_remote_id == folder.collection_remote_id)
        {
            Some(known) => {
                for copy in folder.copies {
                    if !known.copies.iter().any(|existing| existing.uid == copy.uid) {
                        known.copies.push(copy);
                    }
                }
            }
            None => folders.push(folder),
        }
    }
}

pub(crate) fn sanitize_header_value(raw: &str) -> String {
    raw.chars()
        .map(|ch| match ch {
            '\r' | '\n' => ' ',
            other => other,
        })
        .collect::<String>()
        .trim()
        .to_string()
}

pub(crate) fn build_rfc5322_header_bytes(headers: &[(String, String)]) -> Vec<u8> {
    let mut out = String::new();
    for (name, value) in headers {
        let name = name.trim();
        if name.is_empty() {
            continue;
        }
        let cleaned = sanitize_header_value(value);
        out.push_str(name);
        out.push_str(": ");
        out.push_str(&cleaned);
        out.push_str("\r\n");
    }
    out.push_str("\r\n");
    out.into_bytes()
}

pub(crate) const MAX_CALENDAR_ICS_BYTES: u64 = 256 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SyntheticCalendarPart {
    pub(crate) raw_ics: String,
    pub(crate) method: Option<ItipMethod>,
}

pub(crate) fn extract_content_type_method(content_type: &str) -> Option<ItipMethod> {
    for param in content_type.split(';').skip(1) {
        let Some((key, value)) = param.split_once('=') else {
            continue;
        };
        if key.trim().eq_ignore_ascii_case("method") {
            let unquoted = value
                .trim()
                .trim_matches(|ch| ch == '"' || ch == '\'')
                .trim();
            if let Ok(method) = unquoted.parse::<ItipMethod>() {
                return Some(method);
            }
        }
    }
    None
}

pub(crate) fn push_deduped_calendar_part(
    out: &mut Vec<SyntheticCalendarPart>,
    seen: &mut HashMap<String, usize>,
    raw_ics: String,
    method: Option<ItipMethod>,
) {
    let key = raw_ics.replace("\r\n", "\n").trim().to_string();
    if key.is_empty() {
        return;
    }
    if let Some(&existing_idx) = seen.get(&key) {
        if out[existing_idx].method.is_none() && method.is_some() {
            out[existing_idx].method = method;
        }
        return;
    }
    seen.insert(key, out.len());
    out.push(SyntheticCalendarPart { raw_ics, method });
}

fn extract_ics_method(raw_ics: &str) -> Option<ItipMethod> {
    for line in raw_ics.lines() {
        let trimmed = line.trim();
        if let Some((key, value)) = trimmed.split_once(':')
            && key.trim().eq_ignore_ascii_case("METHOD")
            && let Ok(method) = value.trim().parse::<ItipMethod>()
        {
            return Some(method);
        }
    }
    None
}

/// Builds a lightweight RFC 5322 message containing only headers, text/HTML body, and inline
/// calendar parts (zero file attachment bytes) so AST rendering and Original HTML work offline
/// while multi-MB file attachments stay strictly on-demand.
pub(crate) fn synthesize_body_only_rfc5322(
    headers: &[(String, String)],
    text_plain: Option<&str>,
    text_html: Option<&str>,
    calendar_ics: &[SyntheticCalendarPart],
) -> Vec<u8> {
    use base64::Engine as _;
    use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;

    let mut out = String::new();
    for (name, value) in headers {
        let trimmed_name = name.trim();
        if trimmed_name.is_empty()
            || trimmed_name.eq_ignore_ascii_case("content-type")
            || trimmed_name.eq_ignore_ascii_case("content-transfer-encoding")
            || trimmed_name.eq_ignore_ascii_case("mime-version")
        {
            continue;
        }
        out.push_str(trimmed_name);
        out.push_str(": ");
        out.push_str(&sanitize_header_value(value));
        out.push_str("\r\n");
    }
    out.push_str("MIME-Version: 1.0\r\n");

    let has_plain = text_plain.is_some();
    let has_html = text_html.is_some();
    let has_cal = !calendar_ics.is_empty();

    let encode_b64_lines = |text: &str| -> String {
        let encoded = BASE64_STANDARD.encode(text.as_bytes());
        let mut wrapped = String::with_capacity(encoded.len() + encoded.len() / 76 * 2 + 2);
        for chunk in encoded.as_bytes().chunks(76) {
            if let Ok(line) = std::str::from_utf8(chunk) {
                wrapped.push_str(line);
                wrapped.push_str("\r\n");
            }
        }
        wrapped
    };

    if !has_cal {
        match (text_plain, text_html) {
            (Some(plain), Some(html)) => {
                let alt = "pigeon-alt-boundary-9f3c7e";
                out.push_str(&format!(
                    "Content-Type: multipart/alternative; boundary=\"{alt}\"\r\n\r\n"
                ));
                out.push_str(&format!(
                    "--{alt}\r\nContent-Type: text/plain; charset=UTF-8\r\nContent-Transfer-Encoding: base64\r\n\r\n{}",
                    encode_b64_lines(plain)
                ));
                out.push_str(&format!(
                    "--{alt}\r\nContent-Type: text/html; charset=UTF-8\r\nContent-Transfer-Encoding: base64\r\n\r\n{}",
                    encode_b64_lines(html)
                ));
                out.push_str(&format!("--{alt}--\r\n"));
            }
            (None, Some(html)) => {
                out.push_str("Content-Type: text/html; charset=UTF-8\r\nContent-Transfer-Encoding: base64\r\n\r\n");
                out.push_str(&encode_b64_lines(html));
            }
            (Some(plain), None) => {
                out.push_str("Content-Type: text/plain; charset=UTF-8\r\nContent-Transfer-Encoding: base64\r\n\r\n");
                out.push_str(&encode_b64_lines(plain));
            }
            (None, None) => {
                out.push_str("Content-Type: text/plain; charset=UTF-8\r\n\r\n");
            }
        }
        return out.into_bytes();
    }

    let mixed = "pigeon-mixed-boundary-7a2d5b";
    out.push_str(&format!(
        "Content-Type: multipart/mixed; boundary=\"{mixed}\"\r\n\r\n"
    ));
    if has_plain && has_html {
        let alt = "pigeon-alt-boundary-9f3c7e";
        out.push_str(&format!(
            "--{mixed}\r\nContent-Type: multipart/alternative; boundary=\"{alt}\"\r\n\r\n"
        ));
        if let Some(plain) = text_plain {
            out.push_str(&format!(
                "--{alt}\r\nContent-Type: text/plain; charset=UTF-8\r\nContent-Transfer-Encoding: base64\r\n\r\n{}",
                encode_b64_lines(plain)
            ));
        }
        if let Some(html) = text_html {
            out.push_str(&format!(
                "--{alt}\r\nContent-Type: text/html; charset=UTF-8\r\nContent-Transfer-Encoding: base64\r\n\r\n{}",
                encode_b64_lines(html)
            ));
        }
        out.push_str(&format!("--{alt}--\r\n"));
    } else if let Some(html) = text_html {
        out.push_str(&format!(
            "--{mixed}\r\nContent-Type: text/html; charset=UTF-8\r\nContent-Transfer-Encoding: base64\r\n\r\n{}",
            encode_b64_lines(html)
        ));
    } else if let Some(plain) = text_plain {
        out.push_str(&format!(
            "--{mixed}\r\nContent-Type: text/plain; charset=UTF-8\r\nContent-Transfer-Encoding: base64\r\n\r\n{}",
            encode_b64_lines(plain)
        ));
    }

    for part in calendar_ics {
        let method_param = extract_ics_method(&part.raw_ics)
            .or(part.method)
            .map(|method| format!("; method={}", method.as_str()))
            .unwrap_or_default();
        out.push_str(&format!(
            "--{mixed}\r\nContent-Type: text/calendar; charset=UTF-8{method_param}\r\nContent-Transfer-Encoding: base64\r\n\r\n{}",
            encode_b64_lines(&part.raw_ics)
        ));
    }
    out.push_str(&format!("--{mixed}--\r\n"));
    out.into_bytes()
}

pub(crate) fn decode_transfer_encoding(raw: &[u8], encoding: &str) -> Vec<u8> {
    use base64::Engine as _;
    use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;

    match encoding.trim().to_ascii_lowercase().as_str() {
        "base64" => {
            let compact: Vec<u8> = raw
                .iter()
                .copied()
                .filter(|b| !b.is_ascii_whitespace())
                .collect();
            BASE64_STANDARD
                .decode(&compact)
                .unwrap_or_else(|_| raw.to_vec())
        }
        "quoted-printable" => decode_quoted_printable(raw),
        _ => raw.to_vec(),
    }
}

fn decode_quoted_printable(raw: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(raw.len());
    let mut i = 0;
    while i < raw.len() {
        if raw[i] == b'=' {
            if i + 2 < raw.len() && raw[i + 1] == b'\r' && raw[i + 2] == b'\n' {
                i += 3;
                continue;
            }
            if i + 1 < raw.len() && raw[i + 1] == b'\n' {
                i += 2;
                continue;
            }
            if i + 2 < raw.len()
                && let (Some(hi), Some(lo)) = (hex_nibble(raw[i + 1]), hex_nibble(raw[i + 2]))
            {
                out.push((hi << 4) | lo);
                i += 3;
                continue;
            }
        }
        out.push(raw[i]);
        i += 1;
    }
    out
}

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Which part of a message an attachment is. A server can number parts differently from before,
/// so the name counts too.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteAttachmentRef {
    pub part_id: String,
    pub filename: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteAttachmentPayload {
    pub remote_message_id: String,
    pub remote_attachment_id: String,
    pub bytes: Vec<u8>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DeltaApplyReport {
    pub affected_thread_ids: Vec<ThreadId>,
    pub affected_messages: Vec<(ThreadId, MessageId)>,
}

#[async_trait]
pub trait SyncBatchSink<T: Send + 'static>: Send {
    async fn push_batch(&mut self, items: Vec<T>) -> Result<(), PortError>;
}

#[derive(Debug, Default)]
pub struct VecBatchSink<T> {
    items: Vec<T>,
}

impl<T> VecBatchSink<T> {
    pub fn new() -> Self {
        Self { items: Vec::new() }
    }

    pub fn into_items(self) -> Vec<T> {
        self.items
    }

    pub fn items(&self) -> &[T] {
        &self.items
    }
}

#[async_trait]
impl<T: Send + 'static> SyncBatchSink<T> for VecBatchSink<T> {
    async fn push_batch(&mut self, items: Vec<T>) -> Result<(), PortError> {
        self.items.extend(items);
        Ok(())
    }
}

#[async_trait]
pub trait AccountSyncDriver: Send {
    fn capabilities(&self) -> &ProviderCapabilities;

    async fn verify_identity(&mut self) -> Result<AccountIdentity, ConnectorError>;

    async fn list_collections(&mut self) -> Result<Vec<RemoteCollection>, ConnectorError>;

    async fn pull_delta(
        &mut self,
        context: &mut SyncContext<'_>,
        scope: PullScope,
    ) -> Result<PullOutcome, ConnectorError>;

    async fn backfill_window(
        &mut self,
        context: &mut SyncContext<'_>,
        request: BackfillRequest,
    ) -> Result<BackfillOutcome, ConnectorError>;

    async fn hydrate_message(
        &mut self,
        target: &RemoteMessageRef,
        mode: pigeon_core::model::HydrationMode,
    ) -> Result<pigeon_core::model::HydratedPayload, ConnectorError>;

    async fn fetch_attachment(
        &mut self,
        target: &RemoteMessageRef,
        attachment: &RemoteAttachmentRef,
    ) -> Result<RemoteAttachmentPayload, ConnectorError>;

    /// Finds messages on the server, and adds those the store does not have yet. Returns the ids
    /// of all that match.
    async fn search_remote_messages(
        &mut self,
        context: &mut SyncContext<'_>,
        query: &RemoteSearchQuery,
        max_results: usize,
    ) -> Result<Vec<String>, ConnectorError>;

    async fn apply_mutation(
        &mut self,
        mutation: &RemoteMutation,
    ) -> Result<MutationReceipt, ConnectorError>;

    async fn apply_mutation_for_store(
        &mut self,
        mutation_ids: &[MutationId],
        mutation: &RemoteMutation,
        store: &dyn MailStorePort,
    ) -> Result<MutationReceipt, ConnectorError> {
        let _ = (mutation_ids, store);
        self.apply_mutation(mutation).await
    }

    async fn wait_for_realtime_wake(
        &mut self,
        cancel: CancellationToken,
    ) -> Result<RealtimeWakeReason, ConnectorError>;

    fn is_opportunistic_push(&self) -> bool {
        false
    }

    fn attach_push_mode_sink(&mut self, _sink: Arc<AtomicU8>) {}
}

#[async_trait]
pub trait CalendarSyncDriver: Send {
    fn capabilities(&self) -> &CalendarCapabilities;

    async fn list_calendars(&mut self) -> Result<Vec<RemoteCalendar>, ConnectorError>;

    async fn pull_calendar_delta(
        &mut self,
        remote_calendar_id: &str,
        cursor: Option<&CalendarSyncCursor>,
        sink: &mut dyn SyncBatchSink<CalendarDeltaItem>,
    ) -> Result<CalendarSyncCursor, ConnectorError>;
}

#[async_trait]
pub trait MailStorePort: Send + Sync {
    fn sync_scheduler_group_id(&self) -> Option<u64> {
        None
    }

    async fn get_sync_cursor(&self, account_id: AccountId) -> Result<SyncCursor, PortError>;

    async fn save_sync_cursor(
        &self,
        account_id: AccountId,
        cursor: &SyncCursor,
    ) -> Result<(), PortError>;

    /// Makes the stored folders match the complete list the server gave.
    async fn upsert_collections(
        &self,
        account_id: AccountId,
        collections: Vec<RemoteCollection>,
    ) -> Result<Vec<Collection>, PortError>;

    /// The UIDs known in a folder and the flags the server last gave them. None while the folder
    /// had another `UIDVALIDITY`.
    async fn known_copies(
        &self,
        _account_id: AccountId,
        _collection_remote_id: &str,
        _uid_validity: u32,
    ) -> Result<BTreeMap<u32, CopyFlags>, PortError> {
        Ok(BTreeMap::new())
    }

    /// Finds which messages are already stored, in the order given.
    async fn find_messages_by_identity(
        &self,
        _account_id: AccountId,
        identities: Vec<MessageIdentity>,
    ) -> Result<Vec<Option<MessageId>>, PortError> {
        Ok(vec![None; identities.len()])
    }

    /// Where to download a message whose body is not stored, or `None` when there is nothing to
    /// download.
    async fn undownloaded_message(
        &self,
        _message_id: MessageId,
    ) -> Result<Option<RemoteMessageRef>, PortError> {
        Ok(None)
    }

    async fn remote_message_ref(
        &self,
        _message_id: MessageId,
    ) -> Result<Option<RemoteMessageRef>, PortError> {
        Ok(None)
    }

    async fn messages_missing_calendar_invites(
        &self,
        _account_id: AccountId,
        _limit: usize,
    ) -> Result<Vec<MessageId>, PortError> {
        Ok(Vec::new())
    }

    async fn threads_of_messages(
        &self,
        _account_id: AccountId,
        _remote_message_ids: Vec<String>,
    ) -> Result<Vec<ThreadId>, PortError> {
        Ok(Vec::new())
    }

    async fn known_remote_message_ids(
        &self,
        _account_id: AccountId,
        _remote_ids: Vec<String>,
    ) -> Result<HashSet<String>, PortError> {
        Ok(HashSet::new())
    }

    /// Unlinks the stored mail from a server the account no longer uses.
    async fn forget_server_copies(&self, _account_id: AccountId) -> Result<(), PortError> {
        Ok(())
    }

    async fn purge_expired_orphans(&self, _now: DateTime<Utc>) -> Result<usize, PortError> {
        Ok(0)
    }

    async fn apply_delta_batch(
        &self,
        account_id: AccountId,
        items: Vec<SyncDeltaItem>,
    ) -> Result<DeltaApplyReport, PortError>;

    async fn store_raw_eml(
        &self,
        account_id: AccountId,
        remote_message_id: &str,
        raw_eml: &[u8],
    ) -> Result<String, PortError>;

    async fn read_raw_eml(&self, relpath: &str) -> Result<Vec<u8>, PortError>;

    async fn store_attachment_blob(
        &self,
        account_id: AccountId,
        remote_message_id: &str,
        remote_attachment_id: &str,
        bytes: &[u8],
    ) -> Result<String, PortError>;

    async fn list_due_outbox_mutations(
        &self,
        account_id: AccountId,
        now: DateTime<Utc>,
    ) -> Result<Vec<OutboxMutation>, PortError>;

    async fn resolve_remote_mutation(
        &self,
        mutation: &OutboxMutation,
    ) -> Result<RemoteMutation, PortError>;

    async fn mutation_message_remote_ids(
        &self,
        _mutation_id: MutationId,
    ) -> Result<Vec<String>, PortError> {
        Ok(Vec::new())
    }

    async fn mutation_target_messages(
        &self,
        mutation_id: MutationId,
    ) -> Result<Vec<MutationTargetMessage>, PortError> {
        Ok(self
            .mutation_message_remote_ids(mutation_id)
            .await?
            .into_iter()
            .map(|remote_id| MutationTargetMessage {
                remote_id,
                is_draft: false,
                is_sent: false,
            })
            .collect())
    }

    async fn mutation_account_and_created_at(
        &self,
        _mutation_id: MutationId,
    ) -> Result<Option<(AccountId, DateTime<Utc>)>, PortError> {
        Ok(None)
    }

    async fn mark_mutation_in_flight(&self, mutation_id: MutationId) -> Result<(), PortError>;

    async fn mark_send_smtp_transmitted(&self, _mutation_id: MutationId) -> Result<(), PortError> {
        Ok(())
    }

    async fn complete_mutation(
        &self,
        mutation_id: MutationId,
        receipt: &MutationReceipt,
    ) -> Result<Vec<ThreadId>, PortError>;

    async fn schedule_mutation_retry(
        &self,
        mutation_id: MutationId,
        attempts: u32,
        next_retry_at: DateTime<Utc>,
        error: &str,
    ) -> Result<(), PortError>;

    /// Holds a change until the server can be reached, without using up an attempt.
    async fn pause_mutation(
        &self,
        mutation_id: MutationId,
        retry_at: DateTime<Utc>,
        reason: &str,
    ) -> Result<(), PortError>;

    async fn fail_and_rollback_mutation(
        &self,
        mutation_id: MutationId,
        error: &str,
    ) -> Result<Vec<ThreadId>, PortError>;

    async fn coalesce_pending_mutations(&self, account_id: AccountId) -> Result<usize, PortError>;

    async fn promote_due_holds(
        &self,
        _account_id: AccountId,
        _now: DateTime<Utc>,
    ) -> Result<Vec<MutationId>, PortError> {
        Ok(Vec::new())
    }

    async fn flush_all_holds_now(
        &self,
        _account_id: AccountId,
    ) -> Result<Vec<MutationId>, PortError> {
        Ok(Vec::new())
    }

    async fn wake_due_snoozes(
        &self,
        _account_id: AccountId,
        _now: DateTime<Utc>,
    ) -> Result<Vec<ThreadId>, PortError> {
        Ok(Vec::new())
    }

    async fn next_scheduled_outbox_or_snooze_wake(
        &self,
        _account_id: AccountId,
    ) -> Result<Option<DateTime<Utc>>, PortError> {
        Ok(None)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ThreadTriageFlags {
    pub in_inbox: bool,
    pub is_done_archived: bool,
    pub in_trash_only: bool,
}

pub fn compute_thread_triage_flags<'a>(
    messages: impl IntoIterator<Item = (&'a BTreeSet<String>, bool)>,
) -> ThreadTriageFlags {
    let mut total_messages = 0usize;
    let mut trash_or_spam_messages = 0usize;
    let mut in_inbox = false;
    let mut has_archivable_non_draft = false;

    for (labels, is_draft_flag) in messages {
        total_messages += 1;
        let is_trash_or_spam = labels.iter().any(|l| {
            l.eq_ignore_ascii_case("TRASH")
                || l.eq_ignore_ascii_case("SPAM")
                || l.eq_ignore_ascii_case("JUNK")
        });
        if is_trash_or_spam {
            trash_or_spam_messages += 1;
            continue;
        }

        let has_inbox = labels.iter().any(|l| l.eq_ignore_ascii_case("INBOX"));
        if has_inbox {
            in_inbox = true;
        }

        let is_own_copy = is_draft_flag
            || labels
                .iter()
                .any(|l| l.eq_ignore_ascii_case("DRAFT") || l.eq_ignore_ascii_case("SENT"));
        if !is_own_copy {
            has_archivable_non_draft = true;
        }
    }

    let in_trash_only = total_messages > 0 && trash_or_spam_messages == total_messages;
    let is_done_archived = !in_inbox && !in_trash_only && has_archivable_non_draft;

    ThreadTriageFlags {
        in_inbox,
        is_done_archived,
        in_trash_only,
    }
}

#[derive(Debug, Clone)]
struct StoredMessageRecord {
    message: Message,
    collection_remote_ids: BTreeSet<String>,
    has_attachments: bool,
    has_calendar_invite: bool,
    ast: Option<EmailAst>,
}

#[derive(Debug, Clone)]
struct OutboxUndoSnapshot {
    threads: Vec<ThreadSummary>,
    messages: Vec<(MessageId, BTreeSet<String>, bool, bool)>,
}

#[derive(Debug, Default)]
struct InMemoryStoreState {
    cursors: HashMap<AccountId, SyncCursor>,
    collections: HashMap<(AccountId, String), Collection>,
    threads: HashMap<ThreadId, ThreadSummary>,
    remote_thread_index: HashMap<(AccountId, String), ThreadId>,
    messages: HashMap<MessageId, StoredMessageRecord>,
    remote_message_index: HashMap<(AccountId, String), MessageId>,
    raw_emls: HashMap<String, Vec<u8>>,
    attachment_blobs: HashMap<String, Vec<u8>>,
    outbox: Vec<OutboxMutation>,
    undo_snapshots: HashMap<MutationId, OutboxUndoSnapshot>,
    next_mutation_seq: i64,
}

#[derive(Debug, Default, Clone)]
pub struct InMemoryConnectorStore {
    state: Arc<RwLock<InMemoryStoreState>>,
}

impl InMemoryConnectorStore {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn threads_for_account(&self, account_id: AccountId) -> Vec<ThreadSummary> {
        let Ok(guard) = self.state.read() else {
            return Vec::new();
        };
        let mut threads: Vec<_> = guard
            .threads
            .values()
            .filter(|t| t.account_id == account_id)
            .cloned()
            .collect();
        threads.sort_by_key(|a| std::cmp::Reverse(a.last_message_at));
        threads
    }

    pub fn thread_by_remote_id(
        &self,
        account_id: AccountId,
        remote_thread_id: &str,
    ) -> Option<ThreadSummary> {
        let guard = self.state.read().ok()?;
        let thread_id = guard
            .remote_thread_index
            .get(&(account_id, remote_thread_id.to_string()))?;
        guard.threads.get(thread_id).cloned()
    }

    pub fn message_by_remote_id(
        &self,
        account_id: AccountId,
        remote_message_id: &str,
    ) -> Option<Message> {
        let guard = self.state.read().ok()?;
        let msg_id = guard
            .remote_message_index
            .get(&(account_id, remote_message_id.to_string()))?;
        guard.messages.get(msg_id).map(|r| r.message.clone())
    }

    pub fn message_collections(
        &self,
        account_id: AccountId,
        remote_message_id: &str,
    ) -> Option<BTreeSet<String>> {
        let guard = self.state.read().ok()?;
        let msg_id = guard
            .remote_message_index
            .get(&(account_id, remote_message_id.to_string()))?;
        guard
            .messages
            .get(msg_id)
            .map(|r| r.collection_remote_ids.clone())
    }

    pub fn email_ast_for_remote_message(
        &self,
        account_id: AccountId,
        remote_message_id: &str,
    ) -> Option<EmailAst> {
        let guard = self.state.read().ok()?;
        let msg_id = guard
            .remote_message_index
            .get(&(account_id, remote_message_id.to_string()))?;
        guard.messages.get(msg_id).and_then(|r| r.ast.clone())
    }

    pub fn collections_for_account(&self, account_id: AccountId) -> Vec<Collection> {
        let Ok(guard) = self.state.read() else {
            return Vec::new();
        };
        guard
            .collections
            .iter()
            .filter(|((acc, _), _)| *acc == account_id)
            .map(|(_, c)| c.clone())
            .collect()
    }

    pub fn outbox_for_account(&self, account_id: AccountId) -> Vec<OutboxMutation> {
        let Ok(guard) = self.state.read() else {
            return Vec::new();
        };
        guard
            .outbox
            .iter()
            .filter(|m| m.account_id == account_id)
            .cloned()
            .collect()
    }

    pub fn read_attachment_blob(&self, relpath: &str) -> Option<Vec<u8>> {
        self.state
            .read()
            .ok()
            .and_then(|g| g.attachment_blobs.get(relpath).cloned())
    }

    pub fn enqueue_outbox_mutation(
        &self,
        account_id: AccountId,
        target_entity_kind: OutboxTargetKind,
        target_entity_id: impl Into<String>,
        op: OutboxOp,
        not_before: Option<DateTime<Utc>>,
    ) -> Result<OutboxMutation, PortError> {
        let mut guard = self
            .state
            .write()
            .map_err(|_| PortError::Storage("store lock poisoned".to_string()))?;
        guard.next_mutation_seq += 1;
        let seq = guard.next_mutation_seq;
        let mutation_id = MutationId::new_v7();

        let snapshot = capture_undo_snapshot(&guard, &op);
        apply_optimistic_op(&mut guard, &op);

        let now = Utc::now();
        let status = if not_before.is_some_and(|t| t > now) {
            OutboxStatus::PendingHold
        } else {
            OutboxStatus::Queued
        };

        let mutation = OutboxMutation {
            id: mutation_id,
            account_id,
            idempotency_key: format!("mut-{mutation_id}"),
            target_entity_kind,
            target_entity_id: target_entity_id.into(),
            mutation_seq: seq,
            op,
            status,
            not_before,
            attempts: 0,
            next_retry_at: None,
            last_error: None,
            created_at: now,
        };

        guard.undo_snapshots.insert(mutation_id, snapshot);
        guard.outbox.push(mutation.clone());
        Ok(mutation)
    }
}

fn capture_undo_snapshot(state: &InMemoryStoreState, op: &OutboxOp) -> OutboxUndoSnapshot {
    let mut thread_ids: BTreeSet<ThreadId> = BTreeSet::new();
    let mut message_ids: BTreeSet<MessageId> = BTreeSet::new();

    match op {
        OutboxOp::SetThreadsDone {
            thread_ids: ids, ..
        }
        | OutboxOp::MoveThreads {
            thread_ids: ids, ..
        }
        | OutboxOp::TrashThreads { thread_ids: ids }
        | OutboxOp::UntrashThreads {
            thread_ids: ids, ..
        }
        | OutboxOp::SetThreadsSpam {
            thread_ids: ids, ..
        }
        | OutboxOp::DeleteThreadsForever { thread_ids: ids }
        | OutboxOp::EmptyCollection {
            thread_ids: ids, ..
        } => {
            thread_ids.extend(ids.iter().copied());
            for (mid, rec) in &state.messages {
                if thread_ids.contains(&rec.message.thread_id) {
                    message_ids.insert(*mid);
                }
            }
        }
        OutboxOp::SetReadState {
            message_ids: ids, ..
        }
        | OutboxOp::SetStarredState {
            message_ids: ids, ..
        } => {
            for mid in ids {
                message_ids.insert(*mid);
                if let Some(rec) = state.messages.get(mid) {
                    thread_ids.insert(rec.message.thread_id);
                }
            }
        }
        OutboxOp::UpsertDraft { .. }
        | OutboxOp::DeleteDraft { .. }
        | OutboxOp::SendMessage { .. } => {}
    }

    let threads = thread_ids
        .into_iter()
        .filter_map(|tid| state.threads.get(&tid).cloned())
        .collect();
    let messages = message_ids
        .into_iter()
        .filter_map(|mid| {
            state.messages.get(&mid).map(|r| {
                (
                    mid,
                    r.collection_remote_ids.clone(),
                    r.message.is_unread,
                    r.message.is_starred,
                )
            })
        })
        .collect();

    OutboxUndoSnapshot { threads, messages }
}

fn apply_optimistic_op(state: &mut InMemoryStoreState, op: &OutboxOp) {
    let mut touched_threads = BTreeSet::new();
    match op {
        OutboxOp::SetThreadsDone {
            thread_ids,
            is_done,
        } => {
            let tid_set: BTreeSet<ThreadId> = thread_ids.iter().copied().collect();
            for rec in state.messages.values_mut() {
                if tid_set.contains(&rec.message.thread_id) {
                    if *is_done {
                        rec.collection_remote_ids
                            .retain(|l| !l.eq_ignore_ascii_case("INBOX"));
                    } else {
                        rec.collection_remote_ids.insert("INBOX".to_string());
                    }
                    touched_threads.insert(rec.message.thread_id);
                }
            }
        }
        OutboxOp::SetReadState {
            message_ids,
            is_unread,
        } => {
            for mid in message_ids {
                if let Some(rec) = state.messages.get_mut(mid) {
                    rec.message.is_unread = *is_unread;
                    if *is_unread {
                        rec.collection_remote_ids.insert("UNREAD".to_string());
                    } else {
                        rec.collection_remote_ids
                            .retain(|l| !l.eq_ignore_ascii_case("UNREAD"));
                    }
                    touched_threads.insert(rec.message.thread_id);
                }
            }
        }
        OutboxOp::SetStarredState {
            message_ids,
            is_starred,
        } => {
            for mid in message_ids {
                if let Some(rec) = state.messages.get_mut(mid) {
                    rec.message.is_starred = *is_starred;
                    if *is_starred {
                        rec.collection_remote_ids.insert("STARRED".to_string());
                    } else {
                        rec.collection_remote_ids
                            .retain(|l| !l.eq_ignore_ascii_case("STARRED"));
                    }
                    touched_threads.insert(rec.message.thread_id);
                }
            }
        }
        OutboxOp::TrashThreads { thread_ids } => {
            let tid_set: BTreeSet<ThreadId> = thread_ids.iter().copied().collect();
            for rec in state.messages.values_mut() {
                if tid_set.contains(&rec.message.thread_id) {
                    rec.collection_remote_ids
                        .retain(|l| !l.eq_ignore_ascii_case("INBOX"));
                    rec.collection_remote_ids.insert("TRASH".to_string());
                    touched_threads.insert(rec.message.thread_id);
                }
            }
        }
        OutboxOp::UntrashThreads {
            thread_ids,
            restore_to_inbox,
        } => {
            let tid_set: BTreeSet<ThreadId> = thread_ids.iter().copied().collect();
            for rec in state.messages.values_mut() {
                if tid_set.contains(&rec.message.thread_id) {
                    rec.collection_remote_ids
                        .retain(|l| !l.eq_ignore_ascii_case("TRASH"));
                    if *restore_to_inbox {
                        rec.collection_remote_ids.insert("INBOX".to_string());
                    }
                    touched_threads.insert(rec.message.thread_id);
                }
            }
        }
        OutboxOp::MoveThreads {
            thread_ids,
            add_collections,
            remove_collections,
        } => {
            let add_remotes: Vec<String> = add_collections
                .iter()
                .filter_map(|cid| {
                    state
                        .collections
                        .values()
                        .find(|c| c.id == *cid)
                        .map(|c| c.remote_id.clone())
                })
                .collect();
            let remove_remotes: Vec<String> = remove_collections
                .iter()
                .filter_map(|cid| {
                    state
                        .collections
                        .values()
                        .find(|c| c.id == *cid)
                        .map(|c| c.remote_id.clone())
                })
                .collect();
            let tid_set: BTreeSet<ThreadId> = thread_ids.iter().copied().collect();
            for rec in state.messages.values_mut() {
                if tid_set.contains(&rec.message.thread_id) {
                    for rem in &remove_remotes {
                        rec.collection_remote_ids.remove(rem);
                    }
                    for add in &add_remotes {
                        rec.collection_remote_ids.insert(add.clone());
                    }
                    touched_threads.insert(rec.message.thread_id);
                }
            }
        }
        OutboxOp::SetThreadsSpam { .. }
        | OutboxOp::DeleteThreadsForever { .. }
        | OutboxOp::EmptyCollection { .. }
        | OutboxOp::UpsertDraft { .. }
        | OutboxOp::DeleteDraft { .. }
        | OutboxOp::SendMessage { .. } => {}
    }

    for tid in touched_threads {
        recompute_thread_summary(state, tid);
    }
}

fn recompute_thread_summary(state: &mut InMemoryStoreState, thread_id: ThreadId) {
    let mut thread_msgs: Vec<&StoredMessageRecord> = state
        .messages
        .values()
        .filter(|r| r.message.thread_id == thread_id)
        .collect();

    if thread_msgs.is_empty() {
        if let Some(removed) = state.threads.remove(&thread_id)
            && let Some(remote_tid) = removed.remote_thread_id
        {
            state
                .remote_thread_index
                .remove(&(removed.account_id, remote_tid));
        }
        return;
    }

    thread_msgs.sort_by_key(|r| r.message.sent_at);

    let triage = compute_thread_triage_flags(
        thread_msgs
            .iter()
            .map(|r| (&r.collection_remote_ids, r.message.is_draft)),
    );

    let unread_count = thread_msgs.iter().filter(|r| r.message.is_unread).count() as u32;
    let is_starred = thread_msgs.iter().any(|r| r.message.is_starred);
    let has_attachments = thread_msgs.iter().any(|r| r.has_attachments);
    let has_calendar_invite = thread_msgs.iter().any(|r| r.has_calendar_invite);
    let latest = thread_msgs[thread_msgs.len() - 1];

    let mut participants: Vec<EmailAddress> = Vec::new();
    let mut seen_emails: BTreeSet<String> = BTreeSet::new();
    for rec in &thread_msgs {
        for addr in &rec.message.from {
            let norm = addr.normalized_email();
            if seen_emails.insert(norm) {
                participants.push(addr.clone());
            }
        }
    }

    let account_id = latest.message.account_id;
    let mut badge_ids: Vec<CollectionId> = Vec::new();
    let mut seen_labels: BTreeSet<&str> = BTreeSet::new();
    for rec in &thread_msgs {
        for label in &rec.collection_remote_ids {
            if seen_labels.insert(label.as_str())
                && let Some(col) = state.collections.get(&(account_id, label.clone()))
            {
                badge_ids.push(col.id);
            }
        }
    }

    let subject = latest.message.subject.clone();
    let normalized_subject = normalize_subject(&subject);
    let snippet = latest.message.novel_snippet.clone();
    let last_message_at = latest.message.sent_at;
    let message_count = thread_msgs.len() as u32;

    if let Some(summary) = state.threads.get_mut(&thread_id) {
        summary.subject = subject;
        summary.normalized_subject = normalized_subject;
        summary.snippet = snippet;
        summary.participants_preview = participants;
        summary.message_count = message_count;
        summary.unread_count = unread_count;
        summary.in_inbox = triage.in_inbox;
        summary.is_done_archived = triage.is_done_archived;
        summary.in_trash_only = triage.in_trash_only;
        summary.is_starred = is_starred;
        summary.has_attachments = has_attachments;
        summary.has_calendar_invite = has_calendar_invite;
        summary.last_message_at = last_message_at;
        summary.collection_badges = badge_ids;
    }
}

#[async_trait]
impl MailStorePort for InMemoryConnectorStore {
    async fn get_sync_cursor(&self, account_id: AccountId) -> Result<SyncCursor, PortError> {
        let guard = self
            .state
            .read()
            .map_err(|_| PortError::Storage("store lock poisoned".to_string()))?;
        Ok(guard.cursors.get(&account_id).cloned().unwrap_or_default())
    }

    async fn save_sync_cursor(
        &self,
        account_id: AccountId,
        cursor: &SyncCursor,
    ) -> Result<(), PortError> {
        let mut guard = self
            .state
            .write()
            .map_err(|_| PortError::Storage("store lock poisoned".to_string()))?;
        guard.cursors.insert(account_id, cursor.clone());
        Ok(())
    }

    async fn upsert_collections(
        &self,
        account_id: AccountId,
        collections: Vec<RemoteCollection>,
    ) -> Result<Vec<Collection>, PortError> {
        let mut guard = self
            .state
            .write()
            .map_err(|_| PortError::Storage("store lock poisoned".to_string()))?;
        let mut result = Vec::with_capacity(collections.len());
        for remote in collections {
            let key = (account_id, remote.remote_id.clone());
            let entry = guard.collections.entry(key).or_insert_with(|| Collection {
                id: CollectionId::new_v7(),
                account_id,
                remote_id: remote.remote_id.clone(),
                display_name: remote.display_name.clone(),
                kind: remote.kind,
                system_role: remote.system_role,
                unread_threads: 0,
                total_threads: 0,
                imap_uid_validity: None,
                imap_uid_next: None,
                imap_highest_modseq: None,
                imap_min_synced_uid: None,
                path: remote.path.clone(),
            });
            entry.display_name = remote.display_name;
            entry.kind = remote.kind;
            entry.system_role = remote.system_role;
            result.push(entry.clone());
        }
        Ok(result)
    }

    async fn apply_delta_batch(
        &self,
        account_id: AccountId,
        items: Vec<SyncDeltaItem>,
    ) -> Result<DeltaApplyReport, PortError> {
        let mut guard = self
            .state
            .write()
            .map_err(|_| PortError::Storage("store lock poisoned".to_string()))?;

        let mut affected_threads: BTreeSet<ThreadId> = BTreeSet::new();
        let mut affected_messages: Vec<(ThreadId, MessageId)> = Vec::new();

        for item in items {
            match item {
                SyncDeltaItem::MessageUpserted(payload) => {
                    let remote_tid = payload
                        .remote_thread_id
                        .clone()
                        .unwrap_or_else(|| payload.remote_id.clone());

                    let thread_id = if let Some(&tid) = guard
                        .remote_thread_index
                        .get(&(account_id, remote_tid.clone()))
                    {
                        tid
                    } else {
                        let tid = ThreadId::new_v7();
                        guard
                            .remote_thread_index
                            .insert((account_id, remote_tid.clone()), tid);
                        guard.threads.insert(
                            tid,
                            ThreadSummary {
                                id: tid,
                                account_id,
                                remote_thread_id: Some(remote_tid.clone()),
                                subject: String::new(),
                                normalized_subject: String::new(),
                                snippet: String::new(),
                                participants_preview: Vec::new(),
                                message_count: 0,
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
                                last_message_at: payload.internal_date.unwrap_or_else(Utc::now),
                                collection_badges: Vec::new(),
                            },
                        );
                        tid
                    };

                    let existing_msg_id = guard
                        .remote_message_index
                        .get(&(account_id, payload.remote_id.clone()))
                        .copied();
                    let msg_id = existing_msg_id.unwrap_or_else(MessageId::new_v7);

                    let labels: BTreeSet<String> =
                        payload.collection_remote_ids.iter().cloned().collect();
                    let now = Utc::now();

                    if let Some(raw) = &payload.raw_rfc5322 {
                        let relpath = format!("eml/{account_id}/{}.eml", payload.remote_id);
                        guard.raw_emls.insert(relpath.clone(), raw.clone());

                        let parsed = parse_mime_message(raw).ok();
                        let (
                            rfc_message_id,
                            in_reply_to,
                            references,
                            from,
                            to,
                            cc,
                            bcc,
                            reply_to,
                            subject,
                            sent_at,
                            header_fingerprint,
                            has_attachments,
                            has_calendar_invite,
                            ast,
                        ) = if let Some(p) = parsed {
                            let known_cids: BTreeSet<String> = p.cid_map.keys().cloned().collect();
                            let built_ast = build_email_ast(&EmailBodyInput {
                                html: p.text_html.as_deref(),
                                plain_text: p.text_plain.as_deref(),
                                known_cids: &known_cids,
                                calendar_banner: None,
                            });
                            let has_att = p
                                .attachments
                                .iter()
                                .any(|a| !a.is_inline && !a.is_calendar_invite)
                                || payload
                                    .deferred_attachments
                                    .iter()
                                    .any(|a| !a.is_inline && !a.is_calendar_invite);
                            let has_cal = !p.calendar_parts.is_empty();
                            (
                                p.rfc_message_id,
                                p.in_reply_to,
                                p.references,
                                p.from,
                                p.to,
                                p.cc,
                                p.bcc,
                                p.reply_to,
                                p.subject,
                                p.sent_at.or(payload.internal_date).unwrap_or(now),
                                p.header_fingerprint,
                                has_att,
                                has_cal,
                                Some(built_ast),
                            )
                        } else {
                            (
                                None,
                                None,
                                Vec::new(),
                                Vec::new(),
                                Vec::new(),
                                Vec::new(),
                                Vec::new(),
                                Vec::new(),
                                String::new(),
                                payload.internal_date.unwrap_or(now),
                                payload.remote_id.clone(),
                                false,
                                false,
                                None,
                            )
                        };

                        let novel_snippet = ast
                            .as_ref()
                            .map(|a| a.novel_snippet.clone())
                            .filter(|s| !s.is_empty())
                            .or_else(|| payload.snippet.clone())
                            .unwrap_or_default();
                        let plain_search_text = ast
                            .as_ref()
                            .map(|a| a.plain_search_text.clone())
                            .unwrap_or_default();

                        let message = Message {
                            id: msg_id,
                            thread_id,
                            account_id,
                            remote_id: payload.remote_id.clone(),
                            rfc_message_id,
                            header_fingerprint,
                            orphaned_at: None,
                            in_reply_to,
                            references,
                            from,
                            to,
                            cc,
                            bcc,
                            reply_to,
                            subject,
                            novel_snippet,
                            plain_search_text,
                            sent_at,
                            received_at: payload.internal_date.unwrap_or(sent_at),
                            is_unread: payload.is_unread,
                            is_starred: payload.is_starred,
                            is_draft: payload.is_draft,
                            is_optimistic_send: false,
                            body_cache_state: BodyCacheState::BodyCached,
                            sanitized_html_relpath: None,
                            quoted_html_relpath: None,
                            raw_eml_relpath: Some(relpath),
                        };

                        guard
                            .remote_message_index
                            .insert((account_id, payload.remote_id.clone()), msg_id);
                        guard.messages.insert(
                            msg_id,
                            StoredMessageRecord {
                                message,
                                collection_remote_ids: labels,
                                has_attachments,
                                has_calendar_invite,
                                ast,
                            },
                        );
                    } else if let Some(existing) = guard.messages.get_mut(&msg_id) {
                        existing.collection_remote_ids = labels;
                        existing.message.is_unread = payload.is_unread;
                        existing.message.is_starred = payload.is_starred;
                        existing.message.is_draft = payload.is_draft;
                        if let Some(snippet) = payload.snippet {
                            existing.message.novel_snippet = snippet;
                        }
                    } else {
                        let sent_at = payload.internal_date.unwrap_or(now);
                        let message = Message {
                            id: msg_id,
                            thread_id,
                            account_id,
                            remote_id: payload.remote_id.clone(),
                            rfc_message_id: None,
                            header_fingerprint: payload.remote_id.clone(),
                            orphaned_at: None,
                            in_reply_to: None,
                            references: Vec::new(),
                            from: Vec::new(),
                            to: Vec::new(),
                            cc: Vec::new(),
                            bcc: Vec::new(),
                            reply_to: Vec::new(),
                            subject: String::new(),
                            novel_snippet: payload.snippet.unwrap_or_default(),
                            plain_search_text: String::new(),
                            sent_at,
                            received_at: sent_at,
                            is_unread: payload.is_unread,
                            is_starred: payload.is_starred,
                            is_draft: payload.is_draft,
                            is_optimistic_send: false,
                            body_cache_state: BodyCacheState::MetadataHydrated,
                            sanitized_html_relpath: None,
                            quoted_html_relpath: None,
                            raw_eml_relpath: None,
                        };
                        guard
                            .remote_message_index
                            .insert((account_id, payload.remote_id.clone()), msg_id);
                        guard.messages.insert(
                            msg_id,
                            StoredMessageRecord {
                                message,
                                collection_remote_ids: labels,
                                has_attachments: false,
                                has_calendar_invite: false,
                                ast: None,
                            },
                        );
                    }

                    affected_threads.insert(thread_id);
                    affected_messages.push((thread_id, msg_id));
                }
                SyncDeltaItem::MessageCollectionsUpdated {
                    remote_id,
                    add_collection_remote_ids,
                    remove_collection_remote_ids,
                } => {
                    if let Some(&msg_id) = guard.remote_message_index.get(&(account_id, remote_id))
                        && let Some(rec) = guard.messages.get_mut(&msg_id)
                    {
                        for rem in &remove_collection_remote_ids {
                            rec.collection_remote_ids.remove(rem);
                        }
                        for add in &add_collection_remote_ids {
                            rec.collection_remote_ids.insert(add.clone());
                        }
                        rec.message.is_unread = rec
                            .collection_remote_ids
                            .iter()
                            .any(|l| l.eq_ignore_ascii_case("UNREAD"));
                        rec.message.is_starred = rec
                            .collection_remote_ids
                            .iter()
                            .any(|l| l.eq_ignore_ascii_case("STARRED"));
                        rec.message.is_draft = rec
                            .collection_remote_ids
                            .iter()
                            .any(|l| l.eq_ignore_ascii_case("DRAFT"));

                        let tid = rec.message.thread_id;
                        affected_threads.insert(tid);
                        affected_messages.push((tid, msg_id));
                    }
                }
                SyncDeltaItem::MessageDeleted { remote_id } => {
                    if let Some(msg_id) =
                        guard.remote_message_index.remove(&(account_id, remote_id))
                        && let Some(removed) = guard.messages.remove(&msg_id)
                    {
                        affected_threads.insert(removed.message.thread_id);
                    }
                }
                SyncDeltaItem::MessageFlagsChanged {
                    remote_id,
                    is_unread,
                    is_starred,
                } => {
                    if let Some(&msg_id) = guard.remote_message_index.get(&(account_id, remote_id))
                        && let Some(rec) = guard.messages.get_mut(&msg_id)
                    {
                        rec.message.is_unread = is_unread;
                        rec.message.is_starred = is_starred;
                        affected_threads.insert(rec.message.thread_id);
                        affected_messages.push((rec.message.thread_id, msg_id));
                    }
                }
                SyncDeltaItem::MessageLocated { .. } => {}
                SyncDeltaItem::CollectionUidValidityReset {
                    collection_remote_id,
                    new_uid_validity,
                } => {
                    if let Some(col) = guard
                        .collections
                        .get_mut(&(account_id, collection_remote_id))
                    {
                        col.imap_uid_validity = Some(new_uid_validity);
                        col.imap_uid_next = None;
                        col.imap_highest_modseq = None;
                    }
                }
            }
        }

        for &tid in &affected_threads {
            recompute_thread_summary(&mut guard, tid);
        }

        Ok(DeltaApplyReport {
            affected_thread_ids: affected_threads.into_iter().collect(),
            affected_messages,
        })
    }

    async fn store_raw_eml(
        &self,
        account_id: AccountId,
        remote_message_id: &str,
        raw_eml: &[u8],
    ) -> Result<String, PortError> {
        let mut guard = self
            .state
            .write()
            .map_err(|_| PortError::Storage("store lock poisoned".to_string()))?;
        let relpath = format!("eml/{account_id}/{remote_message_id}.eml");
        guard.raw_emls.insert(relpath.clone(), raw_eml.to_vec());
        Ok(relpath)
    }

    async fn read_raw_eml(&self, relpath: &str) -> Result<Vec<u8>, PortError> {
        let guard = self
            .state
            .read()
            .map_err(|_| PortError::Storage("store lock poisoned".to_string()))?;
        guard
            .raw_emls
            .get(relpath)
            .cloned()
            .ok_or_else(|| PortError::NotFound(format!("raw eml not found: {relpath}")))
    }

    async fn store_attachment_blob(
        &self,
        account_id: AccountId,
        remote_message_id: &str,
        remote_attachment_id: &str,
        bytes: &[u8],
    ) -> Result<String, PortError> {
        let mut guard = self
            .state
            .write()
            .map_err(|_| PortError::Storage("store lock poisoned".to_string()))?;
        let relpath =
            format!("attachments/{account_id}/{remote_message_id}/{remote_attachment_id}");
        guard
            .attachment_blobs
            .insert(relpath.clone(), bytes.to_vec());
        Ok(relpath)
    }

    async fn list_due_outbox_mutations(
        &self,
        account_id: AccountId,
        now: DateTime<Utc>,
    ) -> Result<Vec<OutboxMutation>, PortError> {
        let guard = self
            .state
            .read()
            .map_err(|_| PortError::Storage("store lock poisoned".to_string()))?;
        let mut due: Vec<OutboxMutation> = guard
            .outbox
            .iter()
            .filter(|m| {
                m.account_id == account_id
                    && match m.status {
                        OutboxStatus::Queued => m.not_before.is_none_or(|nb| nb <= now),
                        OutboxStatus::PendingHold => m.not_before.is_none_or(|nb| nb <= now),
                        OutboxStatus::RetryBackoff => m.next_retry_at.is_none_or(|nr| nr <= now),
                        OutboxStatus::Paused => true,
                        OutboxStatus::InFlight | OutboxStatus::FailedPermanent => false,
                    }
            })
            .cloned()
            .collect();
        due.sort_by_key(|m| m.mutation_seq);
        Ok(due)
    }

    async fn resolve_remote_mutation(
        &self,
        mutation: &OutboxMutation,
    ) -> Result<RemoteMutation, PortError> {
        let guard = self
            .state
            .read()
            .map_err(|_| PortError::Storage("store lock poisoned".to_string()))?;

        let resolve_threads = |tids: &[ThreadId]| -> Result<Vec<String>, PortError> {
            tids.iter()
                .map(|tid| {
                    guard
                        .threads
                        .get(tid)
                        .and_then(|t| t.remote_thread_id.clone())
                        .ok_or_else(|| {
                            PortError::NotFound(format!("thread {tid} missing remote id"))
                        })
                })
                .collect()
        };

        let resolve_messages = |mids: &[MessageId]| -> Result<Vec<String>, PortError> {
            mids.iter()
                .map(|mid| {
                    guard
                        .messages
                        .get(mid)
                        .map(|r| r.message.remote_id.clone())
                        .ok_or_else(|| PortError::NotFound(format!("message {mid} missing")))
                })
                .collect()
        };

        let resolve_collections = |cids: &[CollectionId]| -> Result<Vec<String>, PortError> {
            cids.iter()
                .map(|cid| {
                    guard
                        .collections
                        .values()
                        .find(|c| c.id == *cid)
                        .map(|c| c.remote_id.clone())
                        .ok_or_else(|| PortError::NotFound(format!("collection {cid} missing")))
                })
                .collect()
        };

        match &mutation.op {
            OutboxOp::SetThreadsDone {
                thread_ids,
                is_done,
            } => Ok(RemoteMutation::SetThreadsDone {
                remote_thread_ids: resolve_threads(thread_ids)?,
                copies: Vec::new(),
                is_done: *is_done,
            }),
            OutboxOp::MoveThreads {
                thread_ids,
                add_collections,
                remove_collections,
            } => Ok(RemoteMutation::MoveThreads {
                remote_thread_ids: resolve_threads(thread_ids)?,
                copies: Vec::new(),
                add_collection_remote_ids: resolve_collections(add_collections)?,
                remove_collection_remote_ids: resolve_collections(remove_collections)?,
            }),
            OutboxOp::SetReadState {
                message_ids,
                is_unread,
            } => Ok(RemoteMutation::SetReadState {
                remote_message_ids: resolve_messages(message_ids)?,
                is_unread: *is_unread,
            }),
            OutboxOp::SetStarredState {
                message_ids,
                is_starred,
            } => Ok(RemoteMutation::SetStarredState {
                remote_message_ids: resolve_messages(message_ids)?,
                is_starred: *is_starred,
            }),
            OutboxOp::TrashThreads { thread_ids } => Ok(RemoteMutation::TrashThreads {
                remote_thread_ids: resolve_threads(thread_ids)?,
                copies: Vec::new(),
            }),
            OutboxOp::UntrashThreads {
                thread_ids,
                restore_to_inbox,
            } => Ok(RemoteMutation::UntrashThreads {
                remote_thread_ids: resolve_threads(thread_ids)?,
                copies: Vec::new(),
                restore_to_inbox: *restore_to_inbox,
            }),
            OutboxOp::SetThreadsSpam { .. }
            | OutboxOp::DeleteThreadsForever { .. }
            | OutboxOp::EmptyCollection { .. } => Err(PortError::NotFound(
                "the in-memory store has no server copies to move or delete".to_string(),
            )),
            OutboxOp::UpsertDraft {
                remote_draft_id,
                raw_eml_relpath,
                ..
            } => {
                let raw_rfc5322 = guard
                    .raw_emls
                    .get(raw_eml_relpath)
                    .cloned()
                    .ok_or_else(|| PortError::NotFound(format!("draft eml {raw_eml_relpath}")))?;
                Ok(RemoteMutation::UpsertDraft {
                    remote_draft_id: remote_draft_id.clone(),
                    remote_thread_id: None,
                    raw_rfc5322,
                })
            }
            OutboxOp::DeleteDraft {
                remote_draft_id, ..
            } => {
                let id = remote_draft_id
                    .clone()
                    .ok_or_else(|| PortError::NotFound("remote draft id missing".to_string()))?;
                Ok(RemoteMutation::DeleteDraft {
                    remote_draft_id: id,
                })
            }
            OutboxOp::SendMessage {
                associated_remote_draft_id,
                rfc_message_id,
                raw_eml_relpath,
                smtp_transmitted,
                ..
            } => {
                let raw_rfc5322 = guard
                    .raw_emls
                    .get(raw_eml_relpath)
                    .cloned()
                    .ok_or_else(|| PortError::NotFound(format!("send eml {raw_eml_relpath}")))?;
                Ok(RemoteMutation::SendMessage {
                    associated_remote_draft_id: associated_remote_draft_id.clone(),
                    remote_thread_id: None,
                    rfc_message_id: rfc_message_id.clone(),
                    raw_rfc5322,
                    smtp_transmitted: *smtp_transmitted,
                })
            }
        }
    }

    async fn mark_mutation_in_flight(&self, mutation_id: MutationId) -> Result<(), PortError> {
        let mut guard = self
            .state
            .write()
            .map_err(|_| PortError::Storage("store lock poisoned".to_string()))?;
        let item = guard
            .outbox
            .iter_mut()
            .find(|m| m.id == mutation_id)
            .ok_or_else(|| PortError::NotFound(format!("mutation {mutation_id}")))?;
        item.status = OutboxStatus::InFlight;
        Ok(())
    }

    async fn mark_send_smtp_transmitted(&self, mutation_id: MutationId) -> Result<(), PortError> {
        let mut guard = self
            .state
            .write()
            .map_err(|_| PortError::Storage("store lock poisoned".to_string()))?;
        let item = guard
            .outbox
            .iter_mut()
            .find(|m| m.id == mutation_id)
            .ok_or_else(|| PortError::NotFound(format!("mutation {mutation_id}")))?;
        match &mut item.op {
            OutboxOp::SendMessage {
                smtp_transmitted, ..
            } => {
                *smtp_transmitted = true;
                Ok(())
            }
            _ => Err(PortError::Conflict(
                "mark_send_smtp_transmitted requires SendMessage op".to_string(),
            )),
        }
    }

    async fn complete_mutation(
        &self,
        mutation_id: MutationId,
        _receipt: &MutationReceipt,
    ) -> Result<Vec<ThreadId>, PortError> {
        let mut guard = self
            .state
            .write()
            .map_err(|_| PortError::Storage("store lock poisoned".to_string()))?;
        let affected = guard
            .undo_snapshots
            .remove(&mutation_id)
            .map(|snap| snap.threads.into_iter().map(|t| t.id).collect())
            .unwrap_or_default();
        guard.outbox.retain(|m| m.id != mutation_id);
        Ok(affected)
    }

    async fn schedule_mutation_retry(
        &self,
        mutation_id: MutationId,
        attempts: u32,
        next_retry_at: DateTime<Utc>,
        error: &str,
    ) -> Result<(), PortError> {
        let mut guard = self
            .state
            .write()
            .map_err(|_| PortError::Storage("store lock poisoned".to_string()))?;
        let item = guard
            .outbox
            .iter_mut()
            .find(|m| m.id == mutation_id)
            .ok_or_else(|| PortError::NotFound(format!("mutation {mutation_id}")))?;
        item.status = OutboxStatus::RetryBackoff;
        item.attempts = attempts;
        item.next_retry_at = Some(next_retry_at);
        item.last_error = Some(error.to_string());
        Ok(())
    }

    async fn pause_mutation(
        &self,
        mutation_id: MutationId,
        retry_at: DateTime<Utc>,
        reason: &str,
    ) -> Result<(), PortError> {
        let mut guard = self
            .state
            .write()
            .map_err(|_| PortError::Storage("store lock poisoned".to_string()))?;
        let item = guard
            .outbox
            .iter_mut()
            .find(|m| m.id == mutation_id)
            .ok_or_else(|| PortError::NotFound(format!("mutation {mutation_id}")))?;
        item.status = OutboxStatus::Paused;
        item.next_retry_at = Some(retry_at);
        item.last_error = Some(reason.to_string());
        Ok(())
    }

    async fn fail_and_rollback_mutation(
        &self,
        mutation_id: MutationId,
        error: &str,
    ) -> Result<Vec<ThreadId>, PortError> {
        let mut guard = self
            .state
            .write()
            .map_err(|_| PortError::Storage("store lock poisoned".to_string()))?;

        if let Some(item) = guard.outbox.iter_mut().find(|m| m.id == mutation_id) {
            item.status = OutboxStatus::FailedPermanent;
            item.last_error = Some(error.to_string());
        }

        let mut affected = Vec::new();
        if let Some(snapshot) = guard.undo_snapshots.remove(&mutation_id) {
            for (msg_id, labels, is_unread, is_starred) in snapshot.messages {
                if let Some(rec) = guard.messages.get_mut(&msg_id) {
                    rec.collection_remote_ids = labels;
                    rec.message.is_unread = is_unread;
                    rec.message.is_starred = is_starred;
                }
            }
            for thread in snapshot.threads {
                affected.push(thread.id);
                guard.threads.insert(thread.id, thread);
            }
        }

        Ok(affected)
    }

    async fn coalesce_pending_mutations(&self, account_id: AccountId) -> Result<usize, PortError> {
        let mut guard = self
            .state
            .write()
            .map_err(|_| PortError::Storage("store lock poisoned".to_string()))?;

        let mut latest_done_by_target: BTreeMap<String, usize> = BTreeMap::new();
        let mut indices_to_drop: BTreeSet<usize> = BTreeSet::new();

        for (idx, mutation) in guard.outbox.iter().enumerate() {
            if mutation.account_id != account_id || mutation.status != OutboxStatus::Queued {
                continue;
            }
            if matches!(mutation.op, OutboxOp::SetThreadsDone { .. })
                && let Some(prev_idx) =
                    latest_done_by_target.insert(mutation.target_entity_id.clone(), idx)
            {
                indices_to_drop.insert(prev_idx);
            }
        }

        if indices_to_drop.is_empty() {
            return Ok(0);
        }

        let mut earliest_snapshot_by_target: HashMap<String, OutboxUndoSnapshot> = HashMap::new();
        for &idx in &indices_to_drop {
            let mutation_id = guard.outbox[idx].id;
            let target_id = guard.outbox[idx].target_entity_id.clone();
            if let Some(snap) = guard.undo_snapshots.remove(&mutation_id) {
                earliest_snapshot_by_target.entry(target_id).or_insert(snap);
            }
        }

        for (target, keep_idx) in &latest_done_by_target {
            if let Some(earliest_snap) = earliest_snapshot_by_target.remove(target) {
                let keep_id = guard.outbox[*keep_idx].id;
                guard.undo_snapshots.insert(keep_id, earliest_snap);
            }
        }

        let removed = indices_to_drop.len();
        let mut idx = 0usize;
        guard.outbox.retain(|_| {
            let keep = !indices_to_drop.contains(&idx);
            idx += 1;
            keep
        });

        Ok(removed)
    }

    async fn promote_due_holds(
        &self,
        account_id: AccountId,
        now: DateTime<Utc>,
    ) -> Result<Vec<MutationId>, PortError> {
        let mut guard = self
            .state
            .write()
            .map_err(|_| PortError::Storage("store lock poisoned".to_string()))?;
        let mut promoted = Vec::new();
        for item in &mut guard.outbox {
            if item.account_id == account_id
                && item.status == OutboxStatus::PendingHold
                && item.not_before.is_none_or(|nb| nb <= now)
            {
                item.status = OutboxStatus::Queued;
                item.not_before = None;
                promoted.push(item.id);
            }
        }
        Ok(promoted)
    }

    async fn flush_all_holds_now(
        &self,
        account_id: AccountId,
    ) -> Result<Vec<MutationId>, PortError> {
        let mut guard = self
            .state
            .write()
            .map_err(|_| PortError::Storage("store lock poisoned".to_string()))?;
        let mut promoted = Vec::new();
        for item in &mut guard.outbox {
            if item.account_id == account_id && item.status == OutboxStatus::PendingHold {
                item.status = OutboxStatus::Queued;
                item.not_before = None;
                promoted.push(item.id);
            }
        }
        Ok(promoted)
    }
}

pub fn well_known_system_role(label_id: &str) -> Option<SystemRole> {
    match label_id {
        "INBOX" => Some(SystemRole::Inbox),
        "SENT" => Some(SystemRole::Sent),
        "TRASH" => Some(SystemRole::Trash),
        "SPAM" => Some(SystemRole::Spam),
        "DRAFT" => Some(SystemRole::Drafts),
        "STARRED" => Some(SystemRole::Starred),
        _ => None,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CalendarConflictItem {
    pub occurrence: pigeon_core::model::CalendarOccurrence,
    pub summary: String,
    pub location: Option<String>,
    pub conference_url: Option<String>,
    pub calendar_color_hex: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CalendarDeltaApplyReport {
    pub calendar_id: pigeon_core::model::CalendarId,
    pub upserted_events: usize,
    pub deleted_events: usize,
    pub expanded_occurrences: usize,
    pub correlated_threads: Vec<ThreadId>,
}

#[derive(Debug, Clone, Copy)]
pub struct CalendarExpansionWindow {
    pub window_start: DateTime<Utc>,
    pub window_end: DateTime<Utc>,
    pub display_tz: pigeon_core::ical::Tz,
}

impl CalendarExpansionWindow {
    pub fn rolling_around(now: DateTime<Utc>, display_tz: pigeon_core::ical::Tz) -> Self {
        Self {
            window_start: now - Duration::days(90),
            window_end: now + Duration::days(365),
            display_tz,
        }
    }
}

#[async_trait]
pub trait CalendarStorePort: Send + Sync {
    async fn upsert_calendars(
        &self,
        account_id: AccountId,
        calendars: Vec<RemoteCalendar>,
    ) -> Result<Vec<pigeon_core::model::Calendar>, PortError>;

    async fn list_calendars(
        &self,
        account_id: AccountId,
    ) -> Result<Vec<pigeon_core::model::Calendar>, PortError>;

    async fn get_calendar(
        &self,
        calendar_id: pigeon_core::model::CalendarId,
    ) -> Result<Option<pigeon_core::model::Calendar>, PortError>;

    async fn get_calendar_by_remote_id(
        &self,
        account_id: AccountId,
        remote_id_or_href: &str,
    ) -> Result<Option<pigeon_core::model::Calendar>, PortError>;

    async fn get_calendar_event(
        &self,
        event_id: pigeon_core::model::EventId,
    ) -> Result<Option<pigeon_core::model::CalendarEvent>, PortError>;

    async fn get_calendar_event_by_remote(
        &self,
        calendar_id: pigeon_core::model::CalendarId,
        remote_id_or_href: &str,
    ) -> Result<Option<pigeon_core::model::CalendarEvent>, PortError>;

    async fn get_events_by_ical_uid(
        &self,
        account_id: AccountId,
        ical_uid: &str,
    ) -> Result<Vec<pigeon_core::model::CalendarEvent>, PortError>;

    async fn get_event_attendees(
        &self,
        event_id: pigeon_core::model::EventId,
    ) -> Result<Vec<pigeon_core::model::EventAttendee>, PortError>;

    async fn apply_calendar_delta(
        &self,
        account_id: AccountId,
        calendar_id: pigeon_core::model::CalendarId,
        items: Vec<CalendarDeltaItem>,
        next_cursor: Option<CalendarSyncCursor>,
        full_replace: bool,
        window: CalendarExpansionWindow,
    ) -> Result<CalendarDeltaApplyReport, PortError>;

    async fn correlate_inbound_ics_message(
        &self,
        account_id: AccountId,
        message_id: MessageId,
        thread_id: ThreadId,
        raw_ics: &str,
    ) -> Result<Vec<pigeon_core::model::InviteLink>, PortError>;

    async fn list_calendar_occurrences(
        &self,
        window_start: DateTime<Utc>,
        window_end: DateTime<Utc>,
        visible_only: bool,
    ) -> Result<Vec<pigeon_core::model::CalendarOccurrence>, PortError>;

    async fn find_calendar_conflicts(
        &self,
        window_start: DateTime<Utc>,
        window_end: DateTime<Utc>,
        exclude_ical_uid: Option<String>,
        exclude_declined: bool,
        visible_only: bool,
    ) -> Result<Vec<CalendarConflictItem>, PortError>;

    async fn claim_next_calendar_mutation(
        &self,
        account_id: AccountId,
        now: DateTime<Utc>,
    ) -> Result<Option<pigeon_core::model::CalendarOutboxMutation>, PortError>;

    async fn complete_calendar_mutation(
        &self,
        mutation_id: MutationId,
        receipt: &CalendarMutationReceipt,
    ) -> Result<(), PortError>;

    async fn schedule_calendar_mutation_retry(
        &self,
        mutation_id: MutationId,
        error: &str,
        next_retry_at: DateTime<Utc>,
    ) -> Result<(), PortError>;

    /// Holds a change until the server can be reached, without using up an attempt.
    async fn pause_calendar_mutation(
        &self,
        mutation_id: MutationId,
        retry_at: DateTime<Utc>,
        reason: &str,
    ) -> Result<(), PortError>;

    async fn rollback_calendar_mutation(
        &self,
        mutation_id: MutationId,
        reason: &str,
    ) -> Result<(), PortError>;

    async fn read_ics_blob(&self, relpath: &str) -> Result<String, PortError>;
}
