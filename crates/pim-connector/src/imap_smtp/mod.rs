pub mod client;
pub mod config;
pub mod connector;
pub mod folders;
pub mod idle_watcher;
pub mod protocol;
pub mod sent_dedup;
pub mod smtp;
pub mod smtp_transport;

pub use client::{FolderChanges, ImapOpenError, ImapSession, SelectedFolder};
pub use config::{
    ImapAuth, ImapSmtpConfig, ImapTlsMode, SmtpTlsMode, build_rustls_client_config,
    normalize_app_password,
};
pub use connector::ImapSmtpConnector;
pub use folders::{
    ListedMailbox, PersonalNamespace, decode_mailbox_name, describe_folders, encode_mailbox_name,
};
pub use idle_watcher::{
    DEFAULT_IMAP_TLS_PORT, GMAIL_IMAP_HOST, ImapIdleConfig, ImapIdleWatcher, OUTLOOK_IMAP_HOST,
};
pub use protocol::{
    AppendUidResponse, CopyUidResponse, FetchedMessageItem, FolderStatus, ImapServerCapabilities,
    SansIoClientDriver, SelectMetadata, SyncTier, build_condstore_fetch_command,
    build_examine_command, build_idle_command, build_select_command, expand_uid_set,
    extract_select_data, extract_status_copyuid,
};
pub use sent_dedup::{PRE_SEEDED_AUTO_SAVE_HOSTS, SentDedupTracker, pre_seeded_auto_save_behavior};
pub use smtp::send_raw_smtp;
pub use smtp_transport::{
    SmtpAuthOpenError, build_smtp_transport, build_smtp_transport_async, is_smtp_sign_in_rejection,
    open_authenticated_smtp_connection,
};
