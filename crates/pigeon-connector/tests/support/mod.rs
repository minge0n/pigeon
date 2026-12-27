//! Loopback IMAP, SMTP and CalDAV servers, and an account that syncs with them through the
//! coordinator. Several test binaries share this file, and each uses its own part of it.
#![allow(dead_code)]

pub mod caldav_server;
pub mod imap_server;

use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Utc};
use pigeon_connector::caldav::{CalDavConfig, CalDavConnector};
use pigeon_connector::coordinator::{
    AccountCoordinator, CoordinatorCalendar, CoordinatorConfig, CoordinatorHandle,
};
use pigeon_connector::imap_smtp::{
    ImapAuth, ImapSmtpConfig, ImapSmtpConnector, ImapTlsMode, SmtpTlsMode,
};
use pigeon_connector::{PimStoreCalendarAdapter, PimStoreMailAdapter};
use pigeon_core::mime::{OutgoingMessageDraft, build_rfc5322_message};
use pigeon_core::model::{
    Account, AccountId, AccountSettings, AutoSaveSentBehavior, CalendarCapabilities, Collection,
    DirtyEvent, EmailAddress, InboxFilterMode, ProviderCapabilities, ProviderKind, SyncCursor,
    SyncState, SystemRole, ThreadId, ThreadSummary,
};
use pigeon_store::{
    FolderScope, MemoryCredentialVault, PimStore, SendHoldRequest, StoreConfig, ThreadDetail,
    ThreadListQuery,
};
use tempfile::TempDir;
use zeroize::Zeroizing;

use imap_server::MailServer;

pub const ME: &str = "me@example.com";
const PATIENCE: Duration = Duration::from_secs(60);

pub struct Mail<'a> {
    pub id: &'a str,
    pub subject: &'a str,
    pub body: &'a str,
    pub from: &'a str,
    pub in_reply_to: Option<&'a str>,
    pub sent_at: DateTime<Utc>,
}

impl Default for Mail<'_> {
    fn default() -> Self {
        Self {
            id: "mail",
            subject: "Hello",
            body: "Body",
            from: "alice@example.com",
            in_reply_to: None,
            sent_at: DateTime::from_timestamp(1_790_000_000, 0).expect("valid time"),
        }
    }
}

impl Mail<'_> {
    pub fn build(&self) -> Vec<u8> {
        let to = if self.from == ME {
            "alice@example.com"
        } else {
            ME
        };
        let parent = self.in_reply_to.map(|id| format!("<{id}@example.com>"));
        build_rfc5322_message(&OutgoingMessageDraft {
            message_id: Some(format!("<{}@example.com>", self.id)),
            in_reply_to: parent.clone(),
            references: parent.into_iter().collect(),
            from: EmailAddress::new(None::<String>, self.from),
            to: vec![EmailAddress::new(None::<String>, to)],
            cc: Vec::new(),
            bcc: Vec::new(),
            reply_to: Vec::new(),
            subject: self.subject.to_string(),
            date: Some(self.sent_at),
            text_plain: self.body.to_string(),
            text_html: None,
            inline_resources: Vec::new(),
            attachments: Vec::new(),
            calendar_part: None,
        })
        .expect("build message")
    }
}

pub fn mail(id: &str, subject: &str) -> Vec<u8> {
    Mail {
        id,
        subject,
        ..Mail::default()
    }
    .build()
}

pub fn auth() -> ImapAuth {
    ImapAuth::Login {
        username: ME.to_string(),
        password: Zeroizing::new("secret".to_string()),
    }
}

pub fn imap_config(server: &MailServer) -> ImapSmtpConfig {
    let mut config = ImapSmtpConfig::standard(ME, "127.0.0.1", "127.0.0.1");
    config.imap_port = server.imap_addr().port();
    config.imap_tls = ImapTlsMode::ImplicitTls;
    config.smtp_port = server.smtp_addr().port();
    config.smtp_tls = SmtpTlsMode::ImplicitTls;
    config.server_name_override = Some("localhost".to_string());
    config.custom_ca_der = Some(server.ca_der().to_vec());
    config.sent_probe_delays = [Duration::from_millis(10); 3];
    config.auto_save_sent_override = Some(AutoSaveSentBehavior::KnownRequiresAppend);
    config
}

/// Quick retries, and no poll that could stand in for a push or a sync the test asked for.
pub fn quiet_config() -> CoordinatorConfig {
    let never = Duration::from_secs(3600);
    CoordinatorConfig {
        focused_poll_interval: never,
        background_ac_poll_interval: never,
        battery_poll_interval: never,
        focused_status_interval: never,
        background_ac_status_interval: never,
        battery_status_interval: never,
        base_backoff: Duration::from_millis(20),
        max_backoff: Duration::from_millis(60),
        jitter_ratio: 0.0,
        backfill_pause: Duration::from_millis(1),
        ..CoordinatorConfig::default()
    }
}

/// Waits until `check` returns something.
pub async fn eventually<T>(what: &str, mut check: impl FnMut() -> Option<T>) -> T {
    let deadline = tokio::time::Instant::now() + PATIENCE;
    loop {
        if let Some(value) = check() {
            return value;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for {what}"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

pub fn open_store() -> (TempDir, PimStore, AccountId) {
    let dir = TempDir::new().expect("tempdir");
    let store = open_store_in(&dir);
    let account_id = AccountId::new_v7();
    store
        .upsert_account(&Account {
            id: account_id,
            provider: ProviderKind::ImapSmtpCalDav,
            primary_email: ME.to_string(),
            display_name: "Me".to_string(),
            accent_color_hex: 0x2563eb,
            mail_sync_cursor: SyncCursor::None,
            mail_capabilities: ProviderCapabilities::imap_smtp_default(),
            cal_capabilities: CalendarCapabilities::caldav_default(),
            settings: AccountSettings::default(),
            created_at: Utc::now(),
        })
        .expect("upsert account");
    (dir, store, account_id)
}

pub fn open_store_in(dir: &TempDir) -> PimStore {
    PimStore::open(
        StoreConfig::new(dir.path().join("pim.sqlite3"), dir.path().join("blobs")),
        Arc::new(MemoryCredentialVault::new()),
    )
    .expect("open store")
}

/// An account that syncs through [`AccountCoordinator`], as the app runs it.
pub struct Client {
    pub store: PimStore,
    pub account_id: AccountId,
    pub handle: CoordinatorHandle,
    events: async_channel::Receiver<DirtyEvent>,
    join: tokio::task::JoinHandle<()>,
    _dir: Option<TempDir>,
}

impl Client {
    pub fn connect(server: &MailServer) -> Self {
        Self::connect_with(imap_config(server), quiet_config())
    }

    pub fn connect_with(imap: ImapSmtpConfig, config: CoordinatorConfig) -> Self {
        let (dir, store, account_id) = open_store();
        let mut client = Self::resume(store, account_id, imap, config);
        client._dir = Some(dir);
        client
    }

    pub fn connect_with_calendar(server: &MailServer, caldav: CalDavConfig) -> Self {
        let (dir, store, account_id) = open_store();
        let imap = imap_config(server);
        let mut client =
            Self::resume_with_calendar(store, account_id, imap, Some(caldav), quiet_config());
        client._dir = Some(dir);
        client
    }

    /// Starts syncing an account that is already stored, like the app does after a restart.
    pub fn resume(
        store: PimStore,
        account_id: AccountId,
        imap: ImapSmtpConfig,
        config: CoordinatorConfig,
    ) -> Self {
        Self::resume_with_calendar(store, account_id, imap, None, config)
    }

    pub fn resume_with_calendar(
        store: PimStore,
        account_id: AccountId,
        imap: ImapSmtpConfig,
        caldav: Option<CalDavConfig>,
        config: CoordinatorConfig,
    ) -> Self {
        let calendar = caldav.map(|caldav| {
            let store = Arc::new(PimStoreCalendarAdapter::new(store.clone()));
            let connector = CalDavConnector::new(caldav, account_id, ME)
                .expect("CalDAV connector")
                .with_pim_store_adapter(Arc::clone(&store));
            CoordinatorCalendar {
                connector: Box::new(connector),
                store,
            }
        });
        let (events_tx, events) = async_channel::unbounded();
        let (handle, join) = AccountCoordinator::spawn_with_calendar(
            account_id,
            Box::new(ImapSmtpConnector::new(imap, auth())),
            Arc::new(PimStoreMailAdapter::new(store.clone())),
            calendar,
            events_tx,
            config,
        );
        Self {
            store,
            account_id,
            handle,
            events,
            join,
            _dir: None,
        }
    }

    /// Stops syncing and closes the store, like quitting the app does.
    pub async fn quit(self) {
        self.handle.shutdown().await.expect("send Shutdown");
        self.join.await.expect("the coordinator stops");
    }

    /// Runs one sync of every folder and returns how it ended.
    pub async fn sync(&self) -> SyncState {
        while self.events.try_recv().is_ok() {}
        self.handle.sync_now().await.expect("send SyncNow");
        let mut has_started = false;
        let mut end = None;
        self.wait_for_event("a sync to finish", |event| {
            let DirtyEvent::SyncStatusChanged { state, .. } = event else {
                return false;
            };
            if state.is_syncing() {
                has_started = true;
                return false;
            }
            end = has_started.then(|| state.clone());
            has_started
        })
        .await;
        end.expect("the state the sync ended in")
    }

    pub async fn sync_ok(&self) {
        assert_eq!(self.sync().await, SyncState::Idle);
    }

    pub async fn wait_for_event(
        &self,
        what: &str,
        mut is_wanted: impl FnMut(&DirtyEvent) -> bool,
    ) -> DirtyEvent {
        tokio::time::timeout(PATIENCE, async {
            loop {
                let event = self.events.recv().await.expect("the coordinator runs");
                if is_wanted(&event) {
                    return event;
                }
            }
        })
        .await
        .unwrap_or_else(|_| panic!("timed out waiting for {what}"))
    }

    pub fn threads(&self, filter_mode: InboxFilterMode) -> Vec<ThreadSummary> {
        self.store
            .list_threads(&ThreadListQuery {
                account_id: Some(self.account_id),
                filter_mode,
                limit: 1000,
                cursor: None,
            })
            .expect("list threads")
            .items
    }

    pub fn inbox(&self) -> Vec<ThreadSummary> {
        self.threads(InboxFilterMode::ActiveOnly)
    }

    pub fn done(&self) -> Vec<ThreadSummary> {
        self.threads(InboxFilterMode::DoneOnly)
    }

    pub fn in_folder(&self, scope: FolderScope) -> Vec<ThreadSummary> {
        self.store
            .list_folder_threads(scope, Some(self.account_id), 1000, None)
            .expect("list folder")
            .items
    }

    pub fn thread(&self, subject: &str) -> ThreadSummary {
        let mut all = self.threads(InboxFilterMode::ActiveAndDoneInline);
        for scope in [
            FolderScope::Trash,
            FolderScope::Role(SystemRole::Spam),
            FolderScope::Role(SystemRole::Sent),
        ] {
            all.extend(self.in_folder(scope));
        }
        all.into_iter()
            .find(|thread| thread.subject == subject)
            .unwrap_or_else(|| panic!("no thread '{subject}'"))
    }

    pub fn detail(&self, thread_id: ThreadId) -> ThreadDetail {
        self.store
            .get_thread_detail(thread_id)
            .expect("read thread")
            .expect("the thread exists")
    }

    pub fn message_count(&self) -> i64 {
        self.store
            .read_pool()
            .with_conn(|conn| {
                Ok(conn.query_row(
                    "SELECT COUNT(*) FROM messages WHERE orphaned_at_ms IS NULL",
                    [],
                    |r| r.get(0),
                )?)
            })
            .expect("count messages")
    }

    pub fn folders(&self) -> Vec<Collection> {
        self.store
            .list_collections(self.account_id)
            .expect("list folders")
    }

    pub fn folder(&self, remote_id: &str) -> Collection {
        self.folders()
            .into_iter()
            .find(|folder| folder.remote_id == remote_id)
            .unwrap_or_else(|| panic!("no folder '{remote_id}'"))
    }

    pub fn min_synced_uid(&self, folder: &str) -> Option<u32> {
        let account = self
            .store
            .get_account(self.account_id)
            .expect("read account")
            .expect("the account exists");
        match account.mail_sync_cursor {
            SyncCursor::Imap { folders } => folders.get(folder)?.min_synced_uid,
            SyncCursor::None | SyncCursor::Gmail { .. } | SyncCursor::MicrosoftGraph { .. } => None,
        }
    }

    /// Sends what is in the outbox and waits until it is empty.
    pub async fn flush(&self) {
        self.handle.flush_outbox().await.expect("send FlushOutbox");
        self.outbox_empties().await;
    }

    pub async fn outbox_empties(&self) {
        let pending = || {
            // The calendar outbox first: finishing a calendar change can queue mail.
            let changes = self
                .store
                .list_pending_calendar_outbox(self.account_id)
                .expect("read calendar outbox");
            let mail = self
                .store
                .list_pending_mail_outbox(self.account_id)
                .expect("read outbox");
            (changes, mail)
        };
        let is_empty = |(changes, mail): &(Vec<_>, Vec<_>)| changes.is_empty() && mail.is_empty();
        let deadline = tokio::time::Instant::now() + PATIENCE;
        while !is_empty(&pending()) {
            assert!(
                tokio::time::Instant::now() < deadline,
                "still in the outbox: {:#?}",
                pending()
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    pub fn failed_changes(&self) -> i64 {
        self.store
            .read_pool()
            .with_conn(|conn| {
                Ok(conn.query_row(
                    "SELECT COUNT(*) FROM outbox_mutations WHERE status = 'failed_permanent'",
                    [],
                    |r| r.get(0),
                )?)
            })
            .expect("count failed changes")
    }

    pub fn queue_send(&self, id: &str, subject: &str) {
        let raw = Mail {
            id,
            subject,
            from: ME,
            ..Mail::default()
        }
        .build();
        let blob = self
            .store
            .blobs()
            .write_raw_eml(self.account_id, &raw)
            .expect("store message");
        self.store
            .enqueue_send_with_hold(SendHoldRequest {
                account_id: self.account_id,
                thread_id: None,
                from: EmailAddress::new(None::<String>, ME),
                to: vec![EmailAddress::new(None::<String>, "alice@example.com")],
                subject: subject.to_string(),
                snippet: String::new(),
                rfc_message_id: format!("<{id}@example.com>"),
                raw_eml_relpath: blob.relpath,
                associated_remote_draft_id: None,
                hold_duration_secs: 0,
                now: Utc::now(),
            })
            .expect("queue send");
    }
}
