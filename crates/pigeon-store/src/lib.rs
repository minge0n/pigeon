#![forbid(unsafe_code)]

pub mod ai_credentials;
pub mod ai_service;
pub mod ai_sessions;
pub mod ai_tools;
pub mod blobs;
pub mod cal_queries;
pub mod calendar_series;
mod codec;
pub mod error;
mod folder_copies;
pub mod imap_reconcile;
pub mod invite_states;
pub mod keychain;
pub mod mail_queries;
mod message_sources;
pub mod outbox;
pub mod schema;
pub mod search;
pub mod writer;

pub use ai_credentials::{
    AI_CHATGPT_OAUTH_SLOT, AI_CUSTOM_SERVER_ORIGIN_META_KEY, AI_CUSTOM_SERVER_SLOT,
    AI_SETTINGS_META_KEY, AI_SIWC_CLIENT_ID_META_KEY, AI_SIWC_HOST_ID_META_KEY,
    VaultAiCredentialStore, ai_credential_key, custom_server_credential_slot,
    normalized_url_origin,
};
pub use ai_service::{ChatGptAccountStatus, ChatTurnStream, PendingChatGptSignIn, PimAiService};
pub use ai_sessions::{AI_SESSIONS_DIR_NAME, AiSessionStore, ChatSessionSummary};
pub use ai_tools::{
    AiWorkspaceContext, AttachmentByteLoader, ComputedFreeSlot, MAX_CALENDAR_EVENTS_RETURNED,
    MAX_CALENDAR_QUERY_DAYS, StorePigeonToolExecutor,
};
pub use blobs::{BlobStore, RenderedHtmlKind, StoredBlob, mark_downloaded_file_untrusted};
pub use cal_queries::{
    CalendarOccurrenceWithEvent, CalendarRangeQuery, ConflictQuery, SHORT_SPAN_BOUND_MS,
};
pub use calendar_series::{CalendarSeriesKey, CalendarSeriesReceipt, CalendarSeriesUndoSnapshot};
pub use error::{StoreError, StoreResult};
pub use folder_copies::{CopyFlags, CopyRef, FolderCopies, MessageIdentity, MutationTargetMessage};
pub use imap_reconcile::SOFT_ORPHAN_RETENTION_DAYS;
pub use invite_states::{InviteKey, InviteRevision, InviteStatus, MailedAnswer, MailedAnswerUndo};
#[cfg(target_os = "linux")]
pub use keychain::LinuxSecretServiceVault;
pub use keychain::{
    CHUNK_SIZE_BYTES, CalDavOAuthCredentials, ChunkedCredentialVault, CredentialVault,
    KeyringCredentialVault, MAX_CHUNKED_SECRET_BYTES, MacOsKeychainVault, MemoryCredentialVault,
    WindowsCredentialVault, caldav_oauth_key, caldav_password_key, get_vault_json,
    imap_password_key, microsoft_oauth_key, open_native_credential_vault, set_vault_json,
    smtp_password_key,
};
pub use mail_queries::{
    FolderScope, MailboxFolderCounts, ThreadDetail, ThreadListPage, ThreadListQuery,
    ThreadPageCursor,
};
pub use outbox::{
    CalendarRsvpRequest, CalendarRsvpUndoSnapshot, DraftSaveOutcome, DraftSaveRequest,
    MessageFlagSnapshot, MutationOutcome, SendHoldRequest, SendHoldUndoSnapshot,
    StartupOutboxRecovery, ThreadUndoSnapshot, UndoSnapshot,
};
pub use search::{ParsedSearchQuery, SearchFolder, SearchOrder, parse_search_query};
pub use writer::{
    CalendarSyncBatch, CopyFlagChange, DirtyHub, IngestCalendarEvent, IngestMessage, LocatedCopy,
    MailSyncBatch, MessageCollectionDelta, OutboxPause, PimStore, PooledReader, RemoteFlagChange,
    StoreConfig, StoreDiagnosticsCounts, StoreReadPool, StoreWriter, WalCheckpointStats,
};
