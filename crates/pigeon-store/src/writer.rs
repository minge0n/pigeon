use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
#[cfg(unix)]
use std::ffi::OsString;
use std::fs;
#[cfg(unix)]
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, mpsc};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use async_channel::{Receiver, Sender};
use chrono::{DateTime, Utc};
use pigeon_core::email_ast::{EmailBodyInput, build_email_ast};
use pigeon_core::mime::{cid_is_referenced, extract_html_referenced_cids, parse_mime_message};
use pigeon_core::model::{
    Account, AccountId, AccountSettings, AttachmentMeta, BodyCacheState, Calendar,
    CalendarCapabilities, CalendarEvent, CalendarId, CalendarOccurrence, CalendarOutboxMutation,
    Collection, CollectionId, DirtyEvent, EmailAddress, EventAttendee, EventId, InviteLink,
    Message, MessageId, MutationId, MutationReceipt, OutboxMutation, OutboxOp, OutboxStatus,
    ProviderCapabilities, ProviderKind, RemoteCollection, SenderPreference, SnoozeEntry,
    SyncCursor, SystemRole, ThreadId, ThreadSummary, normalize_message_id, normalize_subject,
};
use rusqlite::{
    Connection, OpenFlags, OptionalExtension, Transaction, TransactionBehavior, params,
};
use tracing::warn;

use crate::blobs::BlobStore;
use crate::codec::{
    THREAD_SELECT_COLUMNS, dt_to_ms, format_naive_date_opt, parse_id, parse_json, row_to_account,
    row_to_calendar, row_to_calendar_event, row_to_calendar_outbox_mutation, row_to_collection,
    row_to_outbox_mutation, row_to_thread_summary,
};
use crate::error::{StoreError, StoreResult};
use crate::folder_copies::{
    CopyFlags, add_membership_tx, bind_copy_tx, has_copies_tx, imap_message_key,
    is_server_assigned, locate_copy_tx, orphan_message_tx, refresh_thread_tx, remote_draft_id,
    remote_ids_of_messages, thread_of_message_tx, unbind_copy_tx,
};
use crate::imap_reconcile::{
    DeletedMessage, IdentifiedMessage, adopt_uid_validity_tx, collection_is_spam_tx,
    find_message_by_identity, has_spam_collection_tx, isolate_spam_messages_tx, merge_threads_tx,
    message_is_in_spam_tx, purge_expired_soft_orphans_tx, reconcile_split_threads_on_startup,
    reconcile_unspammed_messages_tx, remove_missing_collections_tx, resolve_unified_thread_tx,
};
use crate::invite_states::known_rsvp_of_thread;
use crate::keychain::CredentialVault;
use crate::outbox::{
    CalendarRsvpRequest, CompletedMutation, DraftSaveOutcome, DraftSaveRequest, MutationOutcome,
    SendHoldRequest, StartupOutboxRecovery, apply_pending_calendar_overlays_tx,
    cancel_undo_send_tx, claim_next_calendar_mutation_tx, claim_next_mail_mutation_tx,
    coalesce_pending_mail_outbox_tx, complete_mail_mutation_tx, delete_draft_tx,
    empty_collection_tx, enqueue_calendar_rsvp_tx, enqueue_send_once_tx,
    enqueue_send_with_hold_and_draft_tx, enqueue_send_with_hold_tx, enqueue_thread_op_tx,
    flush_due_holds_tx, is_message_overlaid_by_pending_folder_op_tx, move_messages_tx,
    move_thread_to_trash_tx, purge_calendar_outbox_for_calendars_tx, record_contact_interaction_tx,
    recover_outbox_on_startup_tx, rollback_calendar_mutation_tx, rollback_mail_mutation_tx,
    save_draft_tx, set_thread_done_tx, set_thread_starred_tx, set_thread_unread_tx,
    snooze_thread_tx, unsnooze_thread_tx, untrash_thread_tx, wake_due_snoozes_tx,
};
use crate::schema::{configure_reader_connection, configure_writer_connection, migrate};
use crate::search::{index_message_tx, unindexed_messages};

/// Stored mail indexed between two writer commands. A triage command waits for one batch at most.
const INDEX_BATCH_MESSAGES: usize = 16;

#[derive(Debug, Clone)]
pub struct StoreConfig {
    pub db_path: PathBuf,
    pub blobs_dir: PathBuf,
    pub read_pool_size: usize,
    pub idle_checkpoint_interval: Duration,
    pub dirty_channel_capacity: usize,
}

impl StoreConfig {
    pub fn new(db_path: impl Into<PathBuf>, blobs_dir: impl Into<PathBuf>) -> Self {
        Self {
            db_path: db_path.into(),
            blobs_dir: blobs_dir.into(),
            read_pool_size: 4,
            idle_checkpoint_interval: Duration::from_secs(30),
            dirty_channel_capacity: 1024,
        }
    }
}

#[derive(Debug, Clone)]
pub struct IngestMessage {
    pub message: Message,
    pub remote_thread_id: Option<String>,
    pub collection_ids: Vec<(CollectionId, Option<u32>)>,
    pub attachments: Vec<AttachmentMeta>,
    pub invite_links: Vec<InviteLink>,
}

#[derive(Debug, Clone)]
pub struct MessageCollectionDelta {
    pub remote_id: String,
    pub add_collection_ids: Vec<CollectionId>,
    pub remove_collection_ids: Vec<CollectionId>,
}

/// A copy of a message that is already stored, found in a folder.
#[derive(Debug, Clone)]
pub struct LocatedCopy {
    pub message_id: MessageId,
    pub collection_id: CollectionId,
    pub uid: u32,
    pub flags: CopyFlags,
}

#[derive(Debug, Clone)]
pub struct CopyFlagChange {
    pub collection_id: CollectionId,
    pub uid: u32,
    pub flags: CopyFlags,
}

#[derive(Debug, Clone)]
pub struct RemoteFlagChange {
    pub remote_id: String,
    pub is_unread: Option<bool>,
    pub is_starred: Option<bool>,
}

#[derive(Debug, Clone, Default)]
pub struct MailSyncBatch {
    pub collections: Vec<Collection>,
    pub uid_validities: Vec<(CollectionId, u32)>,
    pub vanished_copies: Vec<(CollectionId, u32)>,
    pub upserted_messages: Vec<IngestMessage>,
    pub located_copies: Vec<LocatedCopy>,
    pub flag_changes: Vec<CopyFlagChange>,
    pub remote_flag_changes: Vec<RemoteFlagChange>,
    pub collection_updates: Vec<MessageCollectionDelta>,
    pub deleted_remote_ids: Vec<String>,
    pub updated_cursor: Option<SyncCursor>,
}

#[derive(Debug, Clone)]
pub struct IngestCalendarEvent {
    pub event: CalendarEvent,
    pub attendees: Vec<EventAttendee>,
    pub occurrences: Vec<CalendarOccurrence>,
}

#[derive(Debug, Clone, Default)]
pub struct CalendarSyncBatch {
    pub calendars: Vec<Calendar>,
    pub upserted_events: Vec<IngestCalendarEvent>,
    pub deleted_remote_ids_or_hrefs: Vec<(CalendarId, String)>,
    pub updated_calendar_cursors: Vec<(CalendarId, Option<String>)>,
}

/// Changes that wait for an unreachable server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutboxPause {
    pub retry_at: Option<DateTime<Utc>>,
    pub reason: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WalCheckpointStats {
    pub busy: i32,
    pub log_frames: i32,
    pub checkpointed_frames: i32,
}

pub struct DirtyHub {
    capacity: usize,
    subscribers: Mutex<Vec<Sender<DirtyEvent>>>,
}

impl DirtyHub {
    pub fn new(capacity: usize) -> Self {
        Self {
            capacity: capacity.max(16),
            subscribers: Mutex::new(Vec::new()),
        }
    }

    pub fn subscribe(&self) -> Receiver<DirtyEvent> {
        let (tx, rx) = async_channel::bounded(self.capacity);
        if let Ok(mut subs) = self.subscribers.lock() {
            subs.push(tx);
        }
        rx
    }

    pub fn publish(&self, events: Vec<DirtyEvent>) {
        if events.is_empty() {
            return;
        }
        let Ok(mut subs) = self.subscribers.lock() else {
            return;
        };
        subs.retain(|tx| !tx.is_closed());
        for event in events {
            subs.retain(|tx| match tx.try_send(event.clone()) {
                Ok(()) => true,
                Err(async_channel::TrySendError::Full(_)) => true,
                Err(async_channel::TrySendError::Closed(_)) => false,
            });
        }
    }
}

pub struct StoreReadPool {
    conns: Mutex<VecDeque<Connection>>,
    available: Condvar,
    size: usize,
}

pub struct PooledReader<'a> {
    pool: &'a StoreReadPool,
    conn: Option<Connection>,
}

impl std::ops::Deref for PooledReader<'_> {
    type Target = Connection;

    fn deref(&self) -> &Self::Target {
        self.conn
            .as_ref()
            .expect("pooled reader connection always present until drop")
    }
}

impl Drop for PooledReader<'_> {
    fn drop(&mut self) {
        if let Some(conn) = self.conn.take()
            && let Ok(mut guard) = self.pool.conns.lock()
        {
            guard.push_back(conn);
            self.pool.available.notify_one();
        }
    }
}

impl StoreReadPool {
    pub fn open(db_path: &std::path::Path, pool_size: usize) -> StoreResult<Self> {
        let size = pool_size.clamp(2, 4);
        let mut conns = VecDeque::with_capacity(size);
        for _ in 0..size {
            let conn = Connection::open_with_flags(
                db_path,
                OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
            )?;
            configure_reader_connection(&conn)?;
            conns.push_back(conn);
        }
        Ok(Self {
            conns: Mutex::new(conns),
            available: Condvar::new(),
            size,
        })
    }

    pub fn size(&self) -> usize {
        self.size
    }

    pub fn checkout(&self) -> StoreResult<PooledReader<'_>> {
        let mut guard = self
            .conns
            .lock()
            .map_err(|_| StoreError::InvalidState("read pool lock poisoned".to_string()))?;
        while guard.is_empty() {
            guard = self
                .available
                .wait(guard)
                .map_err(|_| StoreError::InvalidState("read pool condvar poisoned".to_string()))?;
        }
        let conn = guard.pop_front();
        Ok(PooledReader { pool: self, conn })
    }

    pub fn with_conn<T>(&self, f: impl FnOnce(&Connection) -> StoreResult<T>) -> StoreResult<T> {
        let conn = self.checkout()?;
        f(&conn)
    }
}

type WriteTask = Box<dyn FnOnce(&mut Connection, &DirtyHub) -> bool + Send + 'static>;

enum WriterCommand {
    Execute(WriteTask),
    CheckpointPassive(mpsc::Sender<StoreResult<WalCheckpointStats>>),
    Shutdown(mpsc::Sender<StoreResult<WalCheckpointStats>>),
}

pub struct StoreWriter {
    tx: mpsc::Sender<WriterCommand>,
    join_handle: Mutex<Option<JoinHandle<()>>>,
}

impl StoreWriter {
    pub fn spawn(
        db_path: PathBuf,
        idle_checkpoint_interval: Duration,
        dirty_hub: Arc<DirtyHub>,
    ) -> StoreResult<Self> {
        if let Some(parent) = db_path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent)?;
            tighten_owner_only_dir(parent)?;
        }

        let (cmd_tx, cmd_rx) = mpsc::channel::<WriterCommand>();
        let (init_tx, init_rx) = mpsc::channel::<StoreResult<()>>();

        let handle = thread::Builder::new()
            .name("pigeon-store-writer".to_string())
            .spawn(move || {
                let mut conn = match open_and_migrate_writer(&db_path) {
                    Ok(conn) => {
                        let _ = init_tx.send(Ok(()));
                        conn
                    }
                    Err(err) => {
                        let _ = init_tx.send(Err(err));
                        return;
                    }
                };

                let mut unindexed = unindexed_messages(&conn).unwrap_or_else(|err| {
                    warn!(error = %err, "could not list mail that waits for the search index");
                    Vec::new()
                });
                let mut dirty_since_checkpoint = false;
                loop {
                    let idle_after = if unindexed.is_empty() {
                        idle_checkpoint_interval
                    } else {
                        Duration::ZERO
                    };
                    match cmd_rx.recv_timeout(idle_after) {
                        Ok(WriterCommand::Execute(task)) => {
                            let outcome =
                                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                                    task(&mut conn, &dirty_hub)
                                }));
                            match outcome {
                                Ok(true) => dirty_since_checkpoint = true,
                                Ok(false) => {}
                                Err(payload) => {
                                    if !conn.is_autocommit() {
                                        let _ = conn.execute_batch("ROLLBACK");
                                    }
                                    warn!(
                                        panic = %panic_payload_message(payload.as_ref()),
                                        "recovered from panic in store writer thread"
                                    );
                                }
                            }
                        }
                        Ok(WriterCommand::CheckpointPassive(reply)) => {
                            let res = run_wal_checkpoint(&conn, "PASSIVE");
                            if res.is_ok() {
                                dirty_since_checkpoint = false;
                            }
                            let _ = reply.send(res);
                        }
                        Ok(WriterCommand::Shutdown(reply)) => {
                            let res = run_wal_checkpoint(&conn, "TRUNCATE");
                            let _ = reply.send(res);
                            break;
                        }
                        Err(mpsc::RecvTimeoutError::Timeout) if !unindexed.is_empty() => {
                            let first = unindexed.len().saturating_sub(INDEX_BATCH_MESSAGES);
                            let batch = unindexed.split_off(first);
                            match index_messages(&mut conn, &batch) {
                                Ok(()) => dirty_since_checkpoint = true,
                                Err(err) => {
                                    warn!(error = %err, "could not index stored mail for search")
                                }
                            }
                        }
                        Err(mpsc::RecvTimeoutError::Timeout) => {
                            if dirty_since_checkpoint {
                                match run_wal_checkpoint(&conn, "PASSIVE") {
                                    Ok(_) => dirty_since_checkpoint = false,
                                    Err(err) => {
                                        warn!(error = %err, "idle PASSIVE WAL checkpoint failed")
                                    }
                                }
                            }
                        }
                        Err(mpsc::RecvTimeoutError::Disconnected) => {
                            let _ = run_wal_checkpoint(&conn, "TRUNCATE");
                            break;
                        }
                    }
                }
            })?;

        init_rx
            .recv()
            .map_err(|_| StoreError::WriterDisconnected)??;

        Ok(Self {
            tx: cmd_tx,
            join_handle: Mutex::new(Some(handle)),
        })
    }

    pub fn transact<T, F>(&self, op: F) -> StoreResult<T>
    where
        T: Send + 'static,
        F: FnOnce(&Transaction<'_>) -> StoreResult<(T, Vec<DirtyEvent>)> + Send + 'static,
    {
        let (reply_tx, reply_rx) = mpsc::channel::<StoreResult<T>>();
        let task: WriteTask = Box::new(move |conn: &mut Connection, dirty_hub: &DirtyHub| {
            let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let tx = conn
                    .transaction_with_behavior(TransactionBehavior::Immediate)
                    .map_err(StoreError::Sqlite)?;
                match op(&tx) {
                    Ok((val, events)) => {
                        tx.commit().map_err(StoreError::Sqlite)?;
                        Ok((val, events))
                    }
                    Err(err) => {
                        let _ = tx.rollback();
                        Err(err)
                    }
                }
            }));
            match outcome {
                Ok(Ok((val, events))) => {
                    dirty_hub.publish(events);
                    let _ = reply_tx.send(Ok(val));
                    true
                }
                Ok(Err(err)) => {
                    let _ = reply_tx.send(Err(err));
                    false
                }
                Err(payload) => {
                    if !conn.is_autocommit() {
                        let _ = conn.execute_batch("ROLLBACK");
                    }
                    let msg = panic_payload_message(payload.as_ref());
                    warn!(panic = %msg, "recovered from panic inside store writer transaction");
                    let _ = reply_tx.send(Err(StoreError::InvalidState(format!(
                        "store writer task panicked: {msg}"
                    ))));
                    false
                }
            }
        });

        self.tx
            .send(WriterCommand::Execute(task))
            .map_err(|_| StoreError::WriterDisconnected)?;
        reply_rx
            .recv()
            .map_err(|_| StoreError::WriterDisconnected)?
    }

    pub fn checkpoint_passive(&self) -> StoreResult<WalCheckpointStats> {
        let (reply_tx, reply_rx) = mpsc::channel();
        self.tx
            .send(WriterCommand::CheckpointPassive(reply_tx))
            .map_err(|_| StoreError::WriterDisconnected)?;
        reply_rx
            .recv()
            .map_err(|_| StoreError::WriterDisconnected)?
    }

    pub fn shutdown(&self) -> StoreResult<WalCheckpointStats> {
        let handle = self
            .join_handle
            .lock()
            .map_err(|_| StoreError::InvalidState("writer join lock poisoned".to_string()))?
            .take();
        let Some(handle) = handle else {
            return Ok(WalCheckpointStats {
                busy: 0,
                log_frames: 0,
                checkpointed_frames: 0,
            });
        };

        let (reply_tx, reply_rx) = mpsc::channel();
        let _ = self.tx.send(WriterCommand::Shutdown(reply_tx));
        let stats = reply_rx.recv().unwrap_or(Ok(WalCheckpointStats {
            busy: 0,
            log_frames: 0,
            checkpointed_frames: 0,
        }))?;
        let _ = handle.join();
        Ok(stats)
    }
}

impl Drop for StoreWriter {
    fn drop(&mut self) {
        let _ = self.shutdown();
    }
}

fn panic_payload_message(payload: &(dyn std::any::Any + Send)) -> String {
    if let Some(msg) = payload.downcast_ref::<&str>() {
        (*msg).to_string()
    } else if let Some(msg) = payload.downcast_ref::<String>() {
        msg.clone()
    } else {
        "unknown panic payload".to_string()
    }
}

fn tighten_owner_only_dir(dir: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
    }
    #[cfg(not(unix))]
    let _ = dir;
    Ok(())
}

#[cfg(unix)]
fn append_os_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut name = OsString::from(path.as_os_str());
    name.push(suffix);
    PathBuf::from(name)
}

fn precreate_owner_only_db_file(db_path: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        match fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(db_path)
        {
            Ok(_) => {}
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(err) => return Err(err),
        }
    }
    #[cfg(not(unix))]
    let _ = db_path;
    Ok(())
}

fn tighten_sqlite_files(db_path: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        let candidates = [
            db_path.to_path_buf(),
            append_os_suffix(db_path, "-wal"),
            append_os_suffix(db_path, "-shm"),
        ];
        for path in candidates {
            match fs::set_permissions(&path, fs::Permissions::from_mode(0o600)) {
                Ok(()) => {}
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                Err(err) => return Err(err),
            }
        }
    }
    #[cfg(not(unix))]
    let _ = db_path;
    Ok(())
}

fn open_and_migrate_writer(db_path: &std::path::Path) -> StoreResult<Connection> {
    precreate_owner_only_db_file(db_path)?;
    let mut conn = Connection::open_with_flags(
        db_path,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_CREATE,
    )?;
    configure_writer_connection(&conn)?;
    migrate(&mut conn)?;
    reconcile_split_threads_on_startup(&mut conn)?;
    tighten_sqlite_files(db_path)?;
    Ok(conn)
}

fn index_messages(conn: &mut Connection, rowids: &[i64]) -> StoreResult<()> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    for rowid in rowids {
        index_message_tx(&tx, *rowid)?;
    }
    tx.commit()?;
    Ok(())
}

fn run_wal_checkpoint(conn: &Connection, mode: &str) -> StoreResult<WalCheckpointStats> {
    let sql = format!("PRAGMA wal_checkpoint({mode});");
    let (busy, log_frames, checkpointed_frames) =
        conn.query_row(&sql, [], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
    Ok(WalCheckpointStats {
        busy,
        log_frames,
        checkpointed_frames,
    })
}

#[derive(Clone)]
pub struct PimStore {
    inner: Arc<PimStoreInner>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct StoreDiagnosticsCounts {
    pub total_messages: usize,
    pub hydrated_messages: usize,
    pub header_only_messages: usize,
    pub pending_outbox_mutations: usize,
}

static NEXT_STORE_INSTANCE_ID: AtomicU64 = AtomicU64::new(1);

struct PimStoreInner {
    instance_id: u64,
    db_path: PathBuf,
    writer: StoreWriter,
    read_pool: StoreReadPool,
    blobs: BlobStore,
    vault: Arc<dyn CredentialVault>,
    dirty_hub: Arc<DirtyHub>,
}

impl PimStore {
    pub fn open(config: StoreConfig, vault: Arc<dyn CredentialVault>) -> StoreResult<Self> {
        let blobs = BlobStore::new(&config.blobs_dir)?;
        let dirty_hub = Arc::new(DirtyHub::new(config.dirty_channel_capacity));
        let writer = StoreWriter::spawn(
            config.db_path.clone(),
            config.idle_checkpoint_interval,
            Arc::clone(&dirty_hub),
        )?;
        let read_pool = StoreReadPool::open(&config.db_path, config.read_pool_size)?;
        let store = Self {
            inner: Arc::new(PimStoreInner {
                instance_id: NEXT_STORE_INSTANCE_ID.fetch_add(1, Ordering::Relaxed),
                db_path: config.db_path,
                writer,
                read_pool,
                blobs,
                vault,
                dirty_hub,
            }),
        };
        if let Err(err) = store.run_startup_charset_repair_once() {
            warn!("startup garbled-message repair skipped: {err}");
        }
        if let Err(err) = store.repair_false_inline_attachments() {
            warn!("startup inline-attachment repair skipped: {err}");
        }
        Ok(store)
    }

    pub fn instance_id(&self) -> u64 {
        self.inner.instance_id
    }

    pub fn get_meta(&self, key: &str) -> StoreResult<Option<String>> {
        let key = key.to_string();
        self.inner.read_pool.with_conn(|conn| {
            let table_exists: bool = conn
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'meta')",
                    [],
                    |r| r.get::<_, i64>(0),
                )
                .map(|v| v != 0)?;
            if !table_exists {
                return Ok(None);
            }
            conn.query_row("SELECT value FROM meta WHERE key = ?1", [&key], |r| {
                r.get::<_, String>(0)
            })
            .optional()
            .map_err(StoreError::from)
        })
    }

    pub fn set_meta(&self, key: &str, value: &str) -> StoreResult<()> {
        let key = key.to_string();
        let value = value.to_string();
        self.inner.writer.transact(move |tx| {
            tx.execute(
                "CREATE TABLE IF NOT EXISTS meta (
                    key   TEXT PRIMARY KEY,
                    value TEXT NOT NULL
                ) STRICT",
                [],
            )?;
            tx.execute(
                "INSERT INTO meta (key, value) VALUES (?1, ?2)
                 ON CONFLICT(key) DO UPDATE SET value = excluded.value",
                params![key, value],
            )?;
            Ok(((), Vec::new()))
        })
    }

    fn run_startup_charset_repair_once(&self) -> StoreResult<()> {
        const CHARSET_REPAIR_META_KEY: &str = "charset_repair_v2_done";
        if self.get_meta(CHARSET_REPAIR_META_KEY)?.as_deref() == Some("1") {
            return Ok(());
        }
        let has_messages: bool = self.inner.read_pool.with_conn(|conn| {
            conn.query_row("SELECT EXISTS(SELECT 1 FROM messages)", [], |r| {
                r.get::<_, i64>(0)
            })
            .map(|v| v != 0)
            .map_err(StoreError::from)
        })?;
        if !has_messages {
            return Ok(());
        }
        self.repair_garbled_messages_from_raw_eml()?;
        self.set_meta(CHARSET_REPAIR_META_KEY, "1")?;
        Ok(())
    }

    fn repair_false_inline_attachments(&self) -> StoreResult<usize> {
        const INLINE_IMAGE_REPAIR_META_KEY: &str = "inline_image_repair_v1_max_rowid";

        struct ImageInlineCandidate {
            rowid: i64,
            attachment_id: String,
            thread_id: String,
            message_id: String,
            content_id: String,
            raw_eml_relpath: String,
        }

        let body_cached_state = BodyCacheState::BodyCached.as_i64();
        let (mut flip_ids, mut affected_thread_ids, image_candidates, out_of_sync_threads) =
            self.inner.read_pool.with_conn(|conn| {
                let mut flip_ids = Vec::<String>::new();
                let mut affected_thread_ids = HashSet::<String>::new();

                let mut definite_stmt = conn.prepare(
                    "SELECT id, thread_id
                     FROM attachments
                     WHERE is_inline = 1
                       AND is_calendar_invite = 0
                       AND (
                           LOWER(mime_type) NOT LIKE 'image/%'
                           OR (TRIM(filename) != '' AND (content_id IS NULL OR TRIM(content_id) = ''))
                       )",
                )?;
                for row in definite_stmt.query_map([], |r| {
                    Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
                })? {
                    let (att_id, tid) = row?;
                    flip_ids.push(att_id);
                    affected_thread_ids.insert(tid);
                }

                let meta_exists: bool = conn
                    .query_row(
                        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'meta')",
                        [],
                        |r| r.get::<_, i64>(0),
                    )
                    .map(|v| v != 0)?;
                let mut last_checked_rowid: i64 = if meta_exists {
                    conn.query_row(
                        "SELECT value FROM meta WHERE key = ?1",
                        [INLINE_IMAGE_REPAIR_META_KEY],
                        |r| r.get::<_, String>(0),
                    )
                    .optional()?
                    .and_then(|v| v.parse::<i64>().ok())
                    .unwrap_or(0)
                } else {
                    0
                };
                let max_att_rowid: i64 = conn.query_row(
                    "SELECT COALESCE(MAX(rowid), 0) FROM attachments",
                    [],
                    |r| r.get(0),
                )?;
                if last_checked_rowid > max_att_rowid {
                    last_checked_rowid = 0;
                }

                let mut img_stmt = conn.prepare(
                    "SELECT a.rowid, a.id, a.thread_id, a.message_id, a.content_id, m.raw_eml_relpath
                     FROM attachments a
                     JOIN messages m ON m.id = a.message_id
                     WHERE a.rowid > ?1
                       AND a.is_inline = 1
                       AND a.is_calendar_invite = 0
                       AND LOWER(a.mime_type) LIKE 'image/%'
                       AND TRIM(a.filename) != ''
                       AND a.content_id IS NOT NULL
                       AND TRIM(a.content_id) != ''
                       AND m.body_cache_state = ?2
                       AND m.raw_eml_relpath IS NOT NULL
                     ORDER BY a.message_id, a.rowid",
                )?;
                let image_candidates = img_stmt
                    .query_map(params![last_checked_rowid, body_cached_state], |r| {
                        Ok(ImageInlineCandidate {
                            rowid: r.get(0)?,
                            attachment_id: r.get(1)?,
                            thread_id: r.get(2)?,
                            message_id: r.get(3)?,
                            content_id: r.get(4)?,
                            raw_eml_relpath: r.get(5)?,
                        })
                    })?
                    .collect::<Result<Vec<_>, _>>()?;

                let mut sync_stmt = conn.prepare(
                    "SELECT id
                     FROM threads
                     WHERE has_attachments != EXISTS (
                         SELECT 1
                         FROM attachments
                         WHERE attachments.thread_id = threads.id
                           AND attachments.is_inline = 0
                     )",
                )?;
                let out_of_sync_threads = sync_stmt
                    .query_map([], |r| r.get::<_, String>(0))?
                    .collect::<Result<Vec<_>, _>>()?;

                Ok((
                    flip_ids,
                    affected_thread_ids,
                    image_candidates,
                    out_of_sync_threads,
                ))
            })?;

        if flip_ids.is_empty() && image_candidates.is_empty() && out_of_sync_threads.is_empty() {
            return Ok(0);
        }

        let new_max_checked_rowid = image_candidates.iter().map(|c| c.rowid).max();

        let mut cached_message_id: Option<String> = None;
        let mut cached_referenced_cids: Option<HashSet<String>> = None;
        for candidate in &image_candidates {
            if cached_message_id.as_deref() != Some(candidate.message_id.as_str()) {
                cached_message_id = Some(candidate.message_id.clone());
                cached_referenced_cids = self
                    .inner
                    .blobs
                    .read_raw_eml(&candidate.raw_eml_relpath, None)
                    .ok()
                    .and_then(|raw| parse_mime_message(&raw).ok())
                    .map(|parsed| {
                        parsed
                            .text_html
                            .as_deref()
                            .map(extract_html_referenced_cids)
                            .unwrap_or_default()
                    });
            }
            if let Some(referenced) = &cached_referenced_cids
                && !cid_is_referenced(referenced, &candidate.content_id)
            {
                flip_ids.push(candidate.attachment_id.clone());
                affected_thread_ids.insert(candidate.thread_id.clone());
            }
        }

        for tid in out_of_sync_threads {
            affected_thread_ids.insert(tid);
        }

        let repaired_count = flip_ids.len() + affected_thread_ids.len();
        if repaired_count == 0 && new_max_checked_rowid.is_none() {
            return Ok(0);
        }

        let thread_ids: Vec<String> = affected_thread_ids.into_iter().collect();
        self.inner.writer.transact(move |tx| {
            for att_id in &flip_ids {
                tx.execute(
                    "UPDATE attachments SET is_inline = 0 WHERE id = ?1 AND is_inline = 1",
                    [att_id],
                )?;
            }
            for tid in &thread_ids {
                tx.execute(
                    "UPDATE threads
                     SET has_attachments = EXISTS (
                         SELECT 1
                         FROM attachments
                         WHERE attachments.thread_id = threads.id
                           AND attachments.is_inline = 0
                     )
                     WHERE id = ?1",
                    [tid],
                )?;
            }
            if let Some(max_rowid) = new_max_checked_rowid {
                tx.execute(
                    "CREATE TABLE IF NOT EXISTS meta (
                        key   TEXT PRIMARY KEY,
                        value TEXT NOT NULL
                    ) STRICT",
                    [],
                )?;
                tx.execute(
                    "INSERT INTO meta (key, value) VALUES (?1, ?2)
                     ON CONFLICT(key) DO UPDATE SET value = excluded.value",
                    params![INLINE_IMAGE_REPAIR_META_KEY, max_rowid.to_string()],
                )?;
            }
            Ok(((), Vec::new()))
        })?;

        Ok(repaired_count)
    }

    fn load_message_attachment_cids(&self, message_id: MessageId) -> BTreeSet<String> {
        let msg_id_str = message_id.to_string();
        self.inner
            .read_pool
            .with_conn(|conn| {
                let mut stmt = conn.prepare(
                    "SELECT content_id FROM attachments
                     WHERE message_id = ?1 AND content_id IS NOT NULL",
                )?;
                let rows = stmt
                    .query_map([&msg_id_str], |r| r.get::<_, String>(0))?
                    .collect::<Result<Vec<_>, _>>()?;
                Ok(rows
                    .into_iter()
                    .map(|cid| {
                        cid.trim()
                            .trim_matches(|ch| ch == '<' || ch == '>')
                            .to_ascii_lowercase()
                    })
                    .filter(|cid| !cid.is_empty())
                    .collect::<BTreeSet<String>>())
            })
            .unwrap_or_default()
    }

    pub fn db_path(&self) -> &Path {
        &self.inner.db_path
    }

    pub fn sqlite_bytes(&self) -> u64 {
        let base = self.inner.db_path.as_os_str();
        let mut wal = base.to_os_string();
        wal.push("-wal");
        let mut shm = base.to_os_string();
        shm.push("-shm");
        [
            self.inner.db_path.as_path(),
            Path::new(&wal),
            Path::new(&shm),
        ]
        .into_iter()
        .filter_map(|path| std::fs::metadata(path).ok().map(|m| m.len()))
        .sum()
    }

    pub fn storage_diagnostics(&self) -> StoreResult<StoreDiagnosticsCounts> {
        self.inner.read_pool.with_conn(|conn| {
            let total_messages: i64 =
                conn.query_row("SELECT COUNT(*) FROM messages", [], |r| r.get(0))?;
            let hydrated_messages: i64 = conn.query_row(
                "SELECT COUNT(*) FROM messages WHERE body_cache_state = ?1",
                [BodyCacheState::BodyCached.as_i64()],
                |r| r.get(0),
            )?;
            let header_only_messages = total_messages.saturating_sub(hydrated_messages);
            let pending_outbox_mutations: i64 = conn.query_row(
                "SELECT COUNT(*) FROM outbox_mutations WHERE status != ?1",
                [OutboxStatus::FailedPermanent.as_str()],
                |r| r.get(0),
            )?;
            Ok(StoreDiagnosticsCounts {
                total_messages: usize::try_from(total_messages).unwrap_or(0),
                hydrated_messages: usize::try_from(hydrated_messages).unwrap_or(0),
                header_only_messages: usize::try_from(header_only_messages).unwrap_or(0),
                pending_outbox_mutations: usize::try_from(pending_outbox_mutations).unwrap_or(0),
            })
        })
    }

    pub fn wipe_all_local_data(&self) -> StoreResult<Vec<AccountId>> {
        let removed_accounts = self.inner.writer.transact(move |tx| {
            let account_ids: Vec<AccountId> = tx
                .prepare("SELECT id FROM accounts")?
                .query_map([], |r| r.get::<_, String>(0))?
                .filter_map(|row| row.ok().and_then(|id| parse_id::<AccountId>(id).ok()))
                .collect();

            for sql in [
                "DELETE FROM calendar_outbox",
                "DELETE FROM invite_states",
                "DELETE FROM invite_links",
                "DELETE FROM event_attendees",
                "DELETE FROM calendar_occurrences",
                "DELETE FROM calendar_events",
                "DELETE FROM calendars",
                "DELETE FROM snooze_entries",
                "DELETE FROM outbox_mutations",
                "DELETE FROM attachments",
                "DELETE FROM thread_references",
                "DELETE FROM message_copies",
                "DELETE FROM message_collections",
                "DELETE FROM messages",
                "DELETE FROM messages_fts",
                "DELETE FROM message_words_fts",
                "DELETE FROM threads",
                "DELETE FROM collections",
                "DELETE FROM accounts",
                "DELETE FROM sender_preferences",
                "DELETE FROM contacts_frecency",
            ] {
                tx.execute(sql, [])?;
            }

            let events: Vec<DirtyEvent> = account_ids
                .iter()
                .copied()
                .map(|account_id| DirtyEvent::CollectionsChanged { account_id })
                .collect();
            Ok((account_ids, events))
        })?;
        self.inner.blobs.delete_all_blobs()?;
        Ok(removed_accounts)
    }

    pub fn clear_local_sync_cache(&self) -> StoreResult<Vec<AccountId>> {
        let empty_cursor = serde_json::to_string(&SyncCursor::None)?;
        let account_ids = self.inner.writer.transact(move |tx| {
            let pending_mail: i64 = tx.query_row(
                "SELECT COUNT(*) FROM outbox_mutations WHERE status != ?1",
                [OutboxStatus::FailedPermanent.as_str()],
                |r| r.get(0),
            )?;
            let pending_calendar: i64 = tx.query_row(
                "SELECT COUNT(*) FROM calendar_outbox WHERE status != ?1",
                [OutboxStatus::FailedPermanent.as_str()],
                |r| r.get(0),
            )?;
            if pending_mail > 0 || pending_calendar > 0 {
                return Err(StoreError::InvalidState(
                    "Finish sending or syncing pending changes before clearing the local cache."
                        .to_string(),
                ));
            }

            let account_ids: Vec<AccountId> = tx
                .prepare("SELECT id FROM accounts")?
                .query_map([], |r| r.get::<_, String>(0))?
                .filter_map(|row| row.ok().and_then(|id| parse_id::<AccountId>(id).ok()))
                .collect();

            for sql in [
                "DELETE FROM calendar_outbox",
                "DELETE FROM invite_states",
                "DELETE FROM invite_links",
                "DELETE FROM event_attendees",
                "DELETE FROM calendar_occurrences",
                "DELETE FROM calendar_events",
                "DELETE FROM calendars",
                "DELETE FROM snooze_entries",
                "DELETE FROM outbox_mutations",
                "DELETE FROM attachments",
                "DELETE FROM thread_references",
                "DELETE FROM message_copies",
                "DELETE FROM message_collections",
                "DELETE FROM messages",
                "DELETE FROM messages_fts",
                "DELETE FROM message_words_fts",
                "DELETE FROM threads",
                "DELETE FROM collections",
            ] {
                tx.execute(sql, [])?;
            }
            tx.execute(
                "UPDATE accounts SET mail_sync_cursor_json = ?1",
                [&empty_cursor],
            )?;

            let events: Vec<DirtyEvent> = account_ids
                .iter()
                .copied()
                .map(|account_id| DirtyEvent::CollectionsChanged { account_id })
                .collect();
            Ok((account_ids, events))
        })?;
        self.inner.blobs.delete_all_blobs()?;
        Ok(account_ids)
    }

    pub fn rebuild_email_ast_cache(&self) -> StoreResult<usize> {
        let raw_messages: Vec<(MessageId, AccountId, String, Option<String>)> =
            self.inner.read_pool.with_conn(|conn| {
                let mut stmt = conn.prepare(
                    "SELECT id, account_id, raw_eml_relpath, sanitized_html_relpath
                     FROM messages
                     WHERE raw_eml_relpath IS NOT NULL",
                )?;
                let rows = stmt
                    .query_map([], |r| {
                        Ok((
                            r.get::<_, String>(0)?,
                            r.get::<_, String>(1)?,
                            r.get::<_, String>(2)?,
                            r.get::<_, Option<String>>(3)?,
                        ))
                    })?
                    .collect::<Result<Vec<_>, _>>()?;
                let mut out = Vec::with_capacity(rows.len());
                for (mid, aid, raw_relpath, ast_relpath) in rows {
                    if let (Ok(message_id), Ok(account_id)) =
                        (parse_id::<MessageId>(mid), parse_id::<AccountId>(aid))
                    {
                        out.push((message_id, account_id, raw_relpath, ast_relpath));
                    }
                }
                Ok(out)
            })?;

        let mut existing_banners: HashMap<MessageId, pigeon_core::email_ast::CalendarInviteBanner> =
            HashMap::new();
        for (message_id, _, _, existing_ast_relpath) in &raw_messages {
            if let Some(rel) = existing_ast_relpath.as_deref()
                && let Ok(existing_ast) = self.inner.blobs.read_email_ast(rel)
                && let Some(banner) = existing_ast.calendar_banner
            {
                existing_banners.insert(*message_id, banner);
            }
        }

        let _ = self.inner.blobs.delete_all_rendered_ast_blobs()?;
        let repaired = self.repair_garbled_messages_from_raw_eml_with_banners(&existing_banners)?;

        let mut updates: Vec<(MessageId, String)> = Vec::new();
        let mut refreshed = repaired;
        for (message_id, account_id, raw_relpath, existing_ast_relpath) in raw_messages {
            let already_rebuilt = existing_ast_relpath
                .as_deref()
                .and_then(|rel| self.inner.blobs.resolve_path(rel).ok())
                .is_some_and(|p| p.exists());
            if already_rebuilt {
                continue;
            }
            let Ok(raw_bytes) = self.inner.blobs.read_raw_eml(&raw_relpath, None) else {
                continue;
            };
            let Ok(Ok(parsed)) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                parse_mime_message(&raw_bytes)
            })) else {
                continue;
            };
            let mut known_cids: BTreeSet<String> = parsed.cid_map.keys().cloned().collect();
            known_cids.extend(self.load_message_attachment_cids(message_id));
            let Ok(ast) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                build_email_ast(&EmailBodyInput {
                    html: parsed.text_html.as_deref(),
                    plain_text: parsed.text_plain.as_deref(),
                    known_cids: &known_cids,
                    calendar_banner: existing_banners.get(&message_id).cloned(),
                })
            })) else {
                continue;
            };
            if let Ok(relpath) = self
                .inner
                .blobs
                .write_email_ast(account_id, message_id, &ast)
            {
                updates.push((message_id, relpath));
                refreshed += 1;
            }
        }

        if !updates.is_empty() {
            self.inner.writer.transact(move |tx| {
                for (message_id, relpath) in updates {
                    tx.execute(
                        "UPDATE messages SET sanitized_html_relpath = ?2 WHERE id = ?1",
                        params![message_id.to_string(), relpath],
                    )?;
                }
                Ok(((), Vec::new()))
            })?;
        }
        Ok(refreshed)
    }

    fn repair_garbled_messages_from_raw_eml(&self) -> StoreResult<usize> {
        self.repair_garbled_messages_from_raw_eml_with_banners(&HashMap::new())
    }

    fn repair_garbled_messages_from_raw_eml_with_banners(
        &self,
        preserved_banners: &HashMap<MessageId, pigeon_core::email_ast::CalendarInviteBanner>,
    ) -> StoreResult<usize> {
        struct GarbledCandidate {
            rowid: i64,
            message_id: MessageId,
            thread_id: ThreadId,
            account_id: AccountId,
            raw_eml_relpath: String,
            sanitized_html_relpath: Option<String>,
            subject: String,
            from_addr_json: String,
            to_addrs_json: String,
            cc_addrs_json: String,
            bcc_addrs_json: String,
            reply_to_json: String,
            novel_snippet: String,
            plain_search_text: String,
        }

        struct RepairedMessage {
            rowid: i64,
            message_id: MessageId,
            thread_id: ThreadId,
            subject: String,
            from_addr_json: String,
            to_addrs_json: String,
            cc_addrs_json: String,
            bcc_addrs_json: String,
            reply_to_json: String,
            novel_snippet: String,
            plain_search_text: String,
            sanitized_html_relpath: Option<String>,
            attachment_renames: Vec<(String, String)>,
        }

        let candidates: Vec<GarbledCandidate> = self.inner.read_pool.with_conn(|conn| {
            let mut stmt = conn.prepare(
                "SELECT m.rowid, m.id, m.thread_id, m.account_id, m.raw_eml_relpath,
                        m.sanitized_html_relpath, m.subject, m.from_addr_json, m.to_addrs_json,
                        m.cc_addrs_json, m.bcc_addrs_json, m.reply_to_json, m.novel_snippet,
                        m.plain_search_text
                 FROM messages m
                 WHERE m.raw_eml_relpath IS NOT NULL
                   AND (
                       instr(m.subject, ?1) > 0
                       OR instr(m.from_addr_json, ?1) > 0
                       OR instr(m.to_addrs_json, ?1) > 0
                       OR instr(m.cc_addrs_json, ?1) > 0
                       OR instr(m.bcc_addrs_json, ?1) > 0
                       OR instr(m.reply_to_json, ?1) > 0
                       OR instr(m.novel_snippet, ?1) > 0
                       OR instr(m.plain_search_text, ?1) > 0
                       OR EXISTS (
                           SELECT 1 FROM attachments a
                           WHERE a.message_id = m.id AND instr(a.filename, ?1) > 0
                       )
                   )",
            )?;
            let rows = stmt
                .query_map(["\u{FFFD}"], |r| {
                    Ok((
                        r.get::<_, i64>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, String>(3)?,
                        r.get::<_, String>(4)?,
                        r.get::<_, Option<String>>(5)?,
                        r.get::<_, String>(6)?,
                        r.get::<_, String>(7)?,
                        r.get::<_, String>(8)?,
                        r.get::<_, String>(9)?,
                        r.get::<_, String>(10)?,
                        r.get::<_, String>(11)?,
                        r.get::<_, String>(12)?,
                        r.get::<_, String>(13)?,
                    ))
                })?
                .collect::<Result<Vec<_>, _>>()?;
            let mut out = Vec::with_capacity(rows.len());
            for (
                rowid,
                msg_id,
                tid,
                aid,
                raw_eml_relpath,
                sanitized_html_relpath,
                subject,
                from_addr_json,
                to_addrs_json,
                cc_addrs_json,
                bcc_addrs_json,
                reply_to_json,
                novel_snippet,
                plain_search_text,
            ) in rows
            {
                let (Ok(message_id), Ok(thread_id), Ok(account_id)) = (
                    parse_id::<MessageId>(msg_id),
                    parse_id::<ThreadId>(tid),
                    parse_id::<AccountId>(aid),
                ) else {
                    continue;
                };
                out.push(GarbledCandidate {
                    rowid,
                    message_id,
                    thread_id,
                    account_id,
                    raw_eml_relpath,
                    sanitized_html_relpath,
                    subject,
                    from_addr_json,
                    to_addrs_json,
                    cc_addrs_json,
                    bcc_addrs_json,
                    reply_to_json,
                    novel_snippet,
                    plain_search_text,
                });
            }
            Ok(out)
        })?;

        if candidates.is_empty() {
            return Ok(0);
        }

        let mut repairs = Vec::new();
        for item in candidates {
            let Ok(raw_bytes) = self.inner.blobs.read_raw_eml(&item.raw_eml_relpath, None) else {
                continue;
            };
            let Ok(Ok(parsed)) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                parse_mime_message(&raw_bytes)
            })) else {
                continue;
            };

            let existing_banner = preserved_banners
                .get(&item.message_id)
                .cloned()
                .or_else(|| {
                    item.sanitized_html_relpath
                        .as_deref()
                        .and_then(|rel| self.inner.blobs.read_email_ast(rel).ok())
                        .and_then(|ast| ast.calendar_banner)
                });
            let mut known_cids: BTreeSet<String> = parsed.cid_map.keys().cloned().collect();
            known_cids.extend(self.load_message_attachment_cids(item.message_id));
            let Ok(ast) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                build_email_ast(&EmailBodyInput {
                    html: parsed.text_html.as_deref(),
                    plain_text: parsed.text_plain.as_deref(),
                    known_cids: &known_cids,
                    calendar_banner: existing_banner,
                })
            })) else {
                continue;
            };
            let new_ast_relpath = self
                .inner
                .blobs
                .write_email_ast(item.account_id, item.message_id, &ast)
                .ok()
                .or_else(|| item.sanitized_html_relpath.clone());

            let subject = if !parsed.subject.is_empty() {
                parsed.subject
            } else {
                item.subject.clone()
            };
            let from_addr_json = if !parsed.from.is_empty() {
                serde_json::to_string(&parsed.from)?
            } else {
                item.from_addr_json.clone()
            };
            let to_addrs_json = if !parsed.to.is_empty() {
                serde_json::to_string(&parsed.to)?
            } else {
                item.to_addrs_json.clone()
            };
            let cc_addrs_json = if !parsed.cc.is_empty() {
                serde_json::to_string(&parsed.cc)?
            } else {
                item.cc_addrs_json.clone()
            };
            let bcc_addrs_json = if !parsed.bcc.is_empty() {
                serde_json::to_string(&parsed.bcc)?
            } else {
                item.bcc_addrs_json.clone()
            };
            let reply_to_json = if !parsed.reply_to.is_empty() {
                serde_json::to_string(&parsed.reply_to)?
            } else {
                item.reply_to_json.clone()
            };
            let novel_snippet = if !ast.novel_snippet.is_empty() {
                ast.novel_snippet
            } else {
                item.novel_snippet.clone()
            };
            let plain_search_text = if !ast.plain_search_text.is_empty() {
                ast.plain_search_text
            } else {
                item.plain_search_text.clone()
            };

            let attachment_renames: Vec<(String, String)> = parsed
                .attachments
                .into_iter()
                .map(|att| (att.part_id, att.filename))
                .collect();

            let changed = subject != item.subject
                || from_addr_json != item.from_addr_json
                || to_addrs_json != item.to_addrs_json
                || cc_addrs_json != item.cc_addrs_json
                || bcc_addrs_json != item.bcc_addrs_json
                || reply_to_json != item.reply_to_json
                || novel_snippet != item.novel_snippet
                || plain_search_text != item.plain_search_text
                || new_ast_relpath != item.sanitized_html_relpath
                || !attachment_renames.is_empty();

            if changed {
                repairs.push(RepairedMessage {
                    rowid: item.rowid,
                    message_id: item.message_id,
                    thread_id: item.thread_id,
                    subject,
                    from_addr_json,
                    to_addrs_json,
                    cc_addrs_json,
                    bcc_addrs_json,
                    reply_to_json,
                    novel_snippet,
                    plain_search_text,
                    sanitized_html_relpath: new_ast_relpath,
                    attachment_renames,
                });
            }
        }

        if repairs.is_empty() {
            return Ok(0);
        }

        let repaired_count = repairs.len();
        self.inner.writer.transact(move |tx| {
            let mut touched_threads = HashSet::new();
            for repair in repairs {
                let msg_id_str = repair.message_id.to_string();
                tx.execute(
                    "UPDATE messages
                     SET subject = ?2,
                         from_addr_json = ?3,
                         to_addrs_json = ?4,
                         cc_addrs_json = ?5,
                         bcc_addrs_json = ?6,
                         reply_to_json = ?7,
                         novel_snippet = ?8,
                         plain_search_text = ?9,
                         sanitized_html_relpath = ?10
                     WHERE id = ?1",
                    params![
                        msg_id_str,
                        repair.subject,
                        repair.from_addr_json,
                        repair.to_addrs_json,
                        repair.cc_addrs_json,
                        repair.bcc_addrs_json,
                        repair.reply_to_json,
                        repair.novel_snippet,
                        repair.plain_search_text,
                        repair.sanitized_html_relpath,
                    ],
                )?;
                for (part_id, filename) in repair.attachment_renames {
                    tx.execute(
                        "UPDATE attachments
                         SET filename = ?3
                         WHERE message_id = ?1 AND remote_part_id = ?2 AND instr(filename, ?4) > 0",
                        params![msg_id_str, part_id, filename, "\u{FFFD}"],
                    )?;
                }
                index_message_tx(tx, repair.rowid)?;
                touched_threads.insert(repair.thread_id);
            }
            for thread_id in touched_threads {
                recompute_thread_aggregates_tx(tx, thread_id)?;
            }
            Ok(((), Vec::new()))
        })?;

        Ok(repaired_count)
    }

    pub fn read_pool(&self) -> &StoreReadPool {
        &self.inner.read_pool
    }

    pub fn writer(&self) -> &StoreWriter {
        &self.inner.writer
    }

    pub fn blobs(&self) -> &BlobStore {
        &self.inner.blobs
    }

    pub fn vault(&self) -> &Arc<dyn CredentialVault> {
        &self.inner.vault
    }

    pub fn subscribe_dirty(&self) -> Receiver<DirtyEvent> {
        self.inner.dirty_hub.subscribe()
    }

    pub fn publish_dirty(&self, event: DirtyEvent) {
        self.inner.dirty_hub.publish(vec![event]);
    }

    pub fn checkpoint_passive(&self) -> StoreResult<WalCheckpointStats> {
        self.inner.writer.checkpoint_passive()
    }

    pub fn shutdown(&self) -> StoreResult<WalCheckpointStats> {
        self.inner.writer.shutdown()
    }

    pub fn upsert_account(&self, account: &Account) -> StoreResult<()> {
        let account = account.clone();
        self.inner.writer.transact(move |tx| {
            tx.execute(
                "INSERT INTO accounts (
                    id, provider, primary_email, display_name, accent_color_hex,
                    mail_sync_cursor_json, mail_capabilities_json, cal_capabilities_json,
                    settings_json, created_at_ms
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
                 ON CONFLICT(id) DO UPDATE SET
                    provider = excluded.provider,
                    primary_email = excluded.primary_email,
                    display_name = excluded.display_name,
                    accent_color_hex = excluded.accent_color_hex,
                    mail_sync_cursor_json = excluded.mail_sync_cursor_json,
                    mail_capabilities_json = excluded.mail_capabilities_json,
                    cal_capabilities_json = excluded.cal_capabilities_json,
                    settings_json = excluded.settings_json",
                params![
                    account.id.to_string(),
                    account.provider.as_str(),
                    account.primary_email,
                    account.display_name,
                    i64::from(account.accent_color_hex),
                    serde_json::to_string(&account.mail_sync_cursor)?,
                    serde_json::to_string(&account.mail_capabilities)?,
                    serde_json::to_string(&account.cal_capabilities)?,
                    serde_json::to_string(&account.settings)?,
                    dt_to_ms(account.created_at),
                ],
            )?;
            Ok(((), Vec::new()))
        })
    }

    pub fn list_accounts(&self) -> StoreResult<Vec<Account>> {
        self.inner.read_pool.with_conn(|conn| {
            let mut stmt = conn.prepare(
                "SELECT id, provider, primary_email, display_name, accent_color_hex,
                        mail_sync_cursor_json, mail_capabilities_json, cal_capabilities_json,
                        settings_json, created_at_ms
                 FROM accounts ORDER BY created_at_ms ASC",
            )?;
            let rows = stmt
                .query_map([], |r| Ok(row_to_account(r)))?
                .collect::<Result<Vec<_>, _>>()?;
            rows.into_iter().collect()
        })
    }

    pub fn get_account(&self, account_id: AccountId) -> StoreResult<Option<Account>> {
        self.inner.read_pool.with_conn(|conn| {
            conn.query_row(
                "SELECT id, provider, primary_email, display_name, accent_color_hex,
                        mail_sync_cursor_json, mail_capabilities_json, cal_capabilities_json,
                        settings_json, created_at_ms
                 FROM accounts WHERE id = ?1",
                [account_id.to_string()],
                |r| Ok(row_to_account(r)),
            )
            .optional()?
            .transpose()
        })
    }

    pub fn delete_account(&self, account_id: AccountId) -> StoreResult<()> {
        self.inner.writer.transact(move |tx| {
            tx.execute(
                "DELETE FROM accounts WHERE id = ?1",
                [account_id.to_string()],
            )?;
            Ok(((), vec![DirtyEvent::CollectionsChanged { account_id }]))
        })?;
        self.inner.blobs.delete_account_dir(account_id)
    }

    pub fn set_account_display_name(
        &self,
        account_id: AccountId,
        display_name: &str,
    ) -> StoreResult<()> {
        let display_name = display_name.to_string();
        self.inner.writer.transact(move |tx| {
            tx.execute(
                "UPDATE accounts SET display_name = ?2 WHERE id = ?1",
                params![account_id.to_string(), display_name],
            )?;
            Ok(((), Vec::new()))
        })
    }

    pub fn set_account_settings(
        &self,
        account_id: AccountId,
        settings: &AccountSettings,
    ) -> StoreResult<()> {
        let settings_json = serde_json::to_string(settings)?;
        self.inner.writer.transact(move |tx| {
            tx.execute(
                "UPDATE accounts SET settings_json = ?2 WHERE id = ?1",
                params![account_id.to_string(), settings_json],
            )?;
            Ok(((), Vec::new()))
        })
    }

    /// Removes an account's calendars and the calendar changes that still wait to be sent.
    pub fn delete_account_calendars(&self, account_id: AccountId) -> StoreResult<()> {
        self.inner.writer.transact(move |tx| {
            for sql in [
                "DELETE FROM calendar_outbox WHERE account_id = ?1",
                "DELETE FROM calendars WHERE account_id = ?1",
            ] {
                tx.execute(sql, [account_id.to_string()])?;
            }
            Ok(((), vec![DirtyEvent::CollectionsChanged { account_id }]))
        })
    }

    pub fn migrate_account_to_google_api(&self, account_id: AccountId) -> StoreResult<()> {
        let empty_cursor = serde_json::to_string(&SyncCursor::None)?;
        let mail_caps = serde_json::to_string(&ProviderCapabilities::google_api_default())?;
        let cal_caps = serde_json::to_string(&CalendarCapabilities::google_api_default())?;
        self.inner.writer.transact(move |tx| {
            let aid = account_id.to_string();
            tx.execute(
                "UPDATE accounts
                 SET provider = ?2,
                     mail_sync_cursor_json = ?3,
                     mail_capabilities_json = ?4,
                     cal_capabilities_json = ?5
                 WHERE id = ?1",
                params![
                    aid,
                    ProviderKind::GoogleApi.as_str(),
                    empty_cursor,
                    mail_caps,
                    cal_caps,
                ],
            )?;
            tx.execute(
                "DELETE FROM message_copies
                 WHERE collection_id IN (SELECT id FROM collections WHERE account_id = ?1)",
                [&aid],
            )?;
            let calendars: Vec<(String, String)> = tx
                .prepare("SELECT id, remote_id_or_href FROM calendars WHERE account_id = ?1")?
                .query_map([&aid], |r| Ok((r.get(0)?, r.get(1)?)))?
                .collect::<Result<_, _>>()?;
            let mut deleted_calendar_ids: HashSet<CalendarId> = HashSet::new();
            for (cal_id, remote_href) in calendars {
                if let Some(decoded_cal_id) = extract_google_caldav_calendar_id(&remote_href) {
                    if decoded_cal_id.to_ascii_lowercase().ends_with("@virtual") {
                        deleted_calendar_ids.insert(parse_id(cal_id.clone())?);
                        tx.execute("DELETE FROM calendars WHERE id = ?1", [&cal_id])?;
                        continue;
                    }
                    let collision: bool = tx.query_row(
                        "SELECT EXISTS(
                            SELECT 1 FROM calendars
                            WHERE account_id = ?1 AND remote_id_or_href = ?2 AND id != ?3
                         )",
                        params![&aid, &decoded_cal_id, &cal_id],
                        |r| r.get(0),
                    )?;
                    if collision {
                        deleted_calendar_ids.insert(parse_id(cal_id.clone())?);
                        tx.execute("DELETE FROM calendars WHERE id = ?1", [&cal_id])?;
                    } else {
                        tx.execute(
                            "UPDATE calendars
                             SET remote_id_or_href = ?2, sync_token_or_ctag = NULL
                             WHERE id = ?1",
                            params![&cal_id, &decoded_cal_id],
                        )?;
                    }
                    continue;
                }
                if remote_href.to_ascii_lowercase().contains("/caldav/v2/") {
                    deleted_calendar_ids.insert(parse_id(cal_id.clone())?);
                    tx.execute("DELETE FROM calendars WHERE id = ?1", [&cal_id])?;
                    continue;
                }
                tx.execute(
                    "UPDATE calendars SET sync_token_or_ctag = NULL WHERE id = ?1",
                    [&cal_id],
                )?;
            }
            purge_calendar_outbox_for_calendars_tx(tx, account_id, &deleted_calendar_ids)?;
            let mut dirty = vec![DirtyEvent::CollectionsChanged { account_id }];
            for calendar_id in deleted_calendar_ids {
                dirty.push(DirtyEvent::CalendarChanged {
                    account_id,
                    calendar_id,
                });
            }
            Ok(((), dirty))
        })
    }

    pub fn delete_account_mail(&self, account_id: AccountId) -> StoreResult<()> {
        let empty_cursor = serde_json::to_string(&SyncCursor::None)?;
        self.inner.writer.transact(move |tx| {
            let aid = account_id.to_string();
            for sql in [
                "DELETE FROM outbox_mutations WHERE account_id = ?1",
                "DELETE FROM snooze_entries WHERE account_id = ?1",
                "DELETE FROM thread_references WHERE account_id = ?1",
                "DELETE FROM threads WHERE account_id = ?1",
                "DELETE FROM collections WHERE account_id = ?1",
            ] {
                tx.execute(sql, [&aid])?;
            }
            tx.execute(
                "UPDATE accounts SET mail_sync_cursor_json = ?2 WHERE id = ?1",
                params![aid, empty_cursor],
            )?;
            Ok(((), vec![DirtyEvent::CollectionsChanged { account_id }]))
        })?;
        self.inner.blobs.delete_account_mail_blobs(account_id)
    }

    pub fn upsert_collection(&self, collection: &Collection) -> StoreResult<()> {
        let collection = collection.clone();
        self.inner.writer.transact(move |tx| {
            upsert_collection_tx(tx, &collection)?;
            Ok((
                (),
                vec![DirtyEvent::CollectionsChanged {
                    account_id: collection.account_id,
                }],
            ))
        })
    }

    pub fn list_collections(&self, account_id: AccountId) -> StoreResult<Vec<Collection>> {
        self.inner.read_pool.with_conn(|conn| {
            let mut stmt = conn.prepare(
                "SELECT id, account_id, remote_id, display_name, kind, system_role,
                        unread_threads, total_threads, imap_uid_validity, imap_uid_next,
                        imap_highest_modseq, imap_min_synced_uid, path_json
                 FROM collections WHERE account_id = ?1 ORDER BY display_name ASC",
            )?;
            let rows = stmt
                .query_map([account_id.to_string()], |r| Ok(row_to_collection(r)))?
                .collect::<Result<Vec<_>, _>>()?;
            rows.into_iter().collect()
        })
    }

    pub fn apply_mail_sync_batch(
        &self,
        account_id: AccountId,
        batch: MailSyncBatch,
    ) -> StoreResult<Vec<ThreadId>> {
        self.inner.writer.transact(move |tx| {
            let mut dirty = Vec::new();
            let mut touched_threads: BTreeSet<ThreadId> = BTreeSet::new();

            if !batch.collections.is_empty() {
                for col in &batch.collections {
                    upsert_collection_tx(tx, col)?;
                }
                dirty.push(DirtyEvent::CollectionsChanged { account_id });
            }

            let account_primary_email: String = tx
                .query_row(
                    "SELECT primary_email FROM accounts WHERE id = ?1",
                    [account_id.to_string()],
                    |r| r.get::<_, String>(0),
                )
                .optional()?
                .unwrap_or_default()
                .trim()
                .to_ascii_lowercase();

            let inbox_col_id: Option<CollectionId> = tx
                .query_row(
                    "SELECT id FROM collections WHERE account_id = ?1 AND system_role = 'inbox' LIMIT 1",
                    [account_id.to_string()],
                    |r| r.get::<_, String>(0),
                )
                .optional()?
                .map(parse_id)
                .transpose()?;

            let mut muted_threads_to_suppress: BTreeSet<ThreadId> = BTreeSet::new();

            let now = Utc::now();
            let mut unspammed_candidates: Vec<MessageId> = Vec::new();
            let mut spam_isolation_candidates: BTreeSet<ThreadId> = BTreeSet::new();
            for (collection_id, uid_validity) in batch.uid_validities {
                touched_threads.extend(adopt_uid_validity_tx(
                    tx,
                    &collection_id.to_string(),
                    uid_validity,
                    now,
                )?);
            }
            for (collection_id, uid) in batch.vanished_copies {
                let col_str = collection_id.to_string();
                if collection_is_spam_tx(tx, &col_str)?
                    && let Some(msg_id_str) = tx
                        .query_row(
                            "SELECT message_id FROM message_copies
                             WHERE collection_id = ?1 AND imap_uid = ?2",
                            params![&col_str, i64::from(uid)],
                            |r| r.get::<_, String>(0),
                        )
                        .optional()?
                {
                    unspammed_candidates.push(parse_id(msg_id_str)?);
                }
                touched_threads.extend(unbind_copy_tx(tx, &col_str, uid, now)?);
            }

            for mut item in batch.upserted_messages {
                if let Some(raw_mid) = item.message.rfc_message_id.as_deref() {
                    item.message.rfc_message_id = normalize_message_id(raw_mid);
                }
                let has_uids = item.collection_ids.iter().any(|(_, uid)| uid.is_some());
                let identified = if !has_uids {
                    if let Some(known) =
                        find_message_by_remote_id_tx(tx, account_id, &item.message.remote_id)?
                    {
                        Some(known)
                    } else if item.remote_thread_id.is_some() {
                        match find_message_by_identity(
                            tx,
                            account_id,
                            item.message.rfc_message_id.as_deref(),
                            &item.message.header_fingerprint,
                            Some(&item.message.subject),
                            Some(dt_to_ms(item.message.sent_at)),
                            Some(&item.message.plain_search_text),
                        )? {
                            Some(known)
                                if !stored_remote_is_server_assigned_tx(tx, known.message_id)? =>
                            {
                                Some(known)
                            }
                            _ => None,
                        }
                    } else {
                        find_message_by_identity(
                            tx,
                            account_id,
                            item.message.rfc_message_id.as_deref(),
                            &item.message.header_fingerprint,
                            Some(&item.message.subject),
                            Some(dt_to_ms(item.message.sent_at)),
                            Some(&item.message.plain_search_text),
                        )?
                    }
                } else if item.remote_thread_id.is_some() {
                    None
                } else if let Some(known) = message_at_copies_tx(tx, &item.collection_ids)? {
                    Some(known)
                } else {
                    match find_message_by_identity(
                        tx,
                        account_id,
                        item.message.rfc_message_id.as_deref(),
                        &item.message.header_fingerprint,
                        Some(&item.message.subject),
                        Some(dt_to_ms(item.message.sent_at)),
                        Some(&item.message.plain_search_text),
                    )? {
                        Some(known)
                            if !has_conflicting_uid_in_same_folder_tx(
                                tx,
                                known.message_id,
                                &item.message.header_fingerprint,
                                &item.collection_ids,
                            )? =>
                        {
                            Some(known)
                        }
                        _ => None,
                    }
                };
                let already_exists = identified.is_some();
                if has_uids && identified.is_none() {
                    item.message.remote_id = imap_message_key(item.message.id);
                }

                if let Some(known) = &identified
                    && !takes_new_content_tx(tx, known, &item)?
                {
                    let resolved = resolve_unified_thread_tx(
                        tx,
                        account_id,
                        Some(known.message_id),
                        Some(known.thread_id),
                        &item,
                    )?;
                    for merged_tid in &resolved.merged_thread_ids {
                        touched_threads.remove(merged_tid);
                        muted_threads_to_suppress.remove(merged_tid);
                        spam_isolation_candidates.remove(merged_tid);
                    }
                    let canonical_thread_id = resolved.thread_id;
                    let message_key = known.message_id.to_string();
                    if canonical_thread_id != known.thread_id {
                        let canonical_str = canonical_thread_id.to_string();
                        tx.execute(
                            "UPDATE attachments SET thread_id = ?1 WHERE message_id = ?2",
                            params![&canonical_str, &message_key],
                        )?;
                        tx.execute(
                            "UPDATE invite_links SET thread_id = ?1 WHERE message_id = ?2",
                            params![&canonical_str, &message_key],
                        )?;
                        if !resolved.merged_thread_ids.contains(&known.thread_id) {
                            touched_threads.insert(known.thread_id);
                        }
                    }

                    if !has_uids {
                        let refs_json = serde_json::to_string(&item.message.references)?;
                        tx.execute(
                            "UPDATE messages
                             SET remote_id = ?2,
                                 thread_id = ?3,
                                 rfc_message_id = COALESCE(?4, rfc_message_id),
                                 in_reply_to = COALESCE(?5, in_reply_to),
                                 references_json = CASE
                                     WHEN ?6 != '[]' THEN ?6
                                     ELSE references_json
                                 END,
                                 is_unread = ?7,
                                 is_starred = ?8,
                                 is_draft = ?9,
                                 is_optimistic_send = 0,
                                 orphaned_at_ms = NULL
                             WHERE id = ?1",
                            params![
                                &message_key,
                                &item.message.remote_id,
                                canonical_thread_id.to_string(),
                                item.message.rfc_message_id,
                                item.message.in_reply_to,
                                refs_json,
                                i64::from(item.message.is_unread),
                                i64::from(item.message.is_starred),
                                i64::from(item.message.is_draft),
                            ],
                        )?;
                        tx.execute(
                            "DELETE FROM message_collections WHERE message_id = ?1",
                            [&message_key],
                        )?;
                        for (collection_id, _) in &item.collection_ids {
                            add_membership_tx(tx, &message_key, &collection_id.to_string())?;
                        }
                    } else {
                        if canonical_thread_id != known.thread_id {
                            tx.execute(
                                "UPDATE messages SET thread_id = ?2 WHERE id = ?1",
                                params![&message_key, canonical_thread_id.to_string()],
                            )?;
                        }
                        let flags = CopyFlags {
                            is_unread: item.message.is_unread,
                            is_starred: item.message.is_starred,
                        };
                        for (collection_id, uid) in &item.collection_ids {
                            let collection_id = collection_id.to_string();
                            match uid {
                                Some(uid) => {
                                    locate_copy_tx(tx, &message_key, &collection_id, *uid, flags)?;
                                }
                                None => {
                                    add_membership_tx(tx, &message_key, &collection_id)?;
                                    tx.execute(
                                        "UPDATE messages SET orphaned_at_ms = NULL WHERE id = ?1",
                                        [&message_key],
                                    )?;
                                }
                            }
                        }
                    }
                    if has_spam_collection_tx(tx, &item.collection_ids)? {
                        spam_isolation_candidates.insert(canonical_thread_id);
                    }
                    touched_threads.insert(canonical_thread_id);
                    continue;
                }

                let copy_flags = CopyFlags {
                    is_unread: item.message.is_unread,
                    is_starred: item.message.is_starred,
                };
                if let Some(known) = &identified {
                    if !has_uids {
                        item.message.id = known.message_id;
                        item.message.is_optimistic_send = false;
                        item.message.orphaned_at = None;
                    } else {
                        adopt_stored_identity_tx(tx, known, &mut item.message)?;
                    }
                }
                let resolved = resolve_unified_thread_tx(
                    tx,
                    account_id,
                    identified.as_ref().map(|known| known.message_id),
                    identified.as_ref().map(|known| known.thread_id),
                    &item,
                )?;
                for merged_tid in &resolved.merged_thread_ids {
                    touched_threads.remove(merged_tid);
                    muted_threads_to_suppress.remove(merged_tid);
                    spam_isolation_candidates.remove(merged_tid);
                }
                let thread_id = resolved.thread_id;
                if let Some(known) = &identified
                    && thread_id != known.thread_id
                {
                    let canonical_str = thread_id.to_string();
                    let message_key = known.message_id.to_string();
                    tx.execute(
                        "UPDATE attachments SET thread_id = ?1 WHERE message_id = ?2",
                        params![&canonical_str, &message_key],
                    )?;
                    tx.execute(
                        "UPDATE invite_links SET thread_id = ?1 WHERE message_id = ?2",
                        params![&canonical_str, &message_key],
                    )?;
                    if !resolved.merged_thread_ids.contains(&known.thread_id) {
                        touched_threads.insert(known.thread_id);
                    }
                }
                let thread_is_muted: bool = tx
                    .query_row(
                        "SELECT is_muted FROM threads WHERE id = ?1",
                        [thread_id.to_string()],
                        |r| r.get::<_, i64>(0),
                    )
                    .optional()?
                    .unwrap_or(0)
                    != 0;

                if thread_is_muted && !already_exists && !item.message.is_draft {
                    let from_self = item
                        .message
                        .from
                        .iter()
                        .any(|addr| addr.normalized_email() == account_primary_email);
                    if !from_self {
                        let direct_sole_to = is_direct_sole_to_addressee(
                            &account_primary_email,
                            &item.message.to,
                        );
                        if direct_sole_to {
                            tx.execute(
                                "UPDATE threads SET is_muted = 0 WHERE id = ?1",
                                [thread_id.to_string()],
                            )?;
                        } else if let Some(inbox_cid) = inbox_col_id
                            && item.collection_ids.iter().any(|(cid, _)| *cid == inbox_cid)
                        {
                            muted_threads_to_suppress.insert(thread_id);
                        }
                    }
                }

                let (rowid, persisted_msg_id) = upsert_message_tx(tx, thread_id, &item.message)?;
                let message_key = persisted_msg_id.to_string();
                if !has_uids {
                    tx.execute(
                        "DELETE FROM message_collections WHERE message_id = ?1",
                        [&message_key],
                    )?;
                }
                for (collection_id, uid) in &item.collection_ids {
                    let collection_id = collection_id.to_string();
                    match uid {
                        Some(uid) => {
                            bind_copy_tx(tx, &message_key, &collection_id, *uid, copy_flags)?;
                        }
                        None => add_membership_tx(tx, &message_key, &collection_id)?,
                    }
                }

                if !already_exists && !item.message.is_draft {
                    let at_ms = dt_to_ms(item.message.sent_at);
                    for sender in &item.message.from {
                        if sender.normalized_email() != account_primary_email {
                            record_contact_interaction_tx(
                                tx,
                                &sender.email,
                                sender.name.as_deref().unwrap_or_default(),
                                false,
                                at_ms,
                            )?;
                        }
                    }
                }

                if !item.attachments.is_empty()
                    || item.message.body_cache_state == BodyCacheState::BodyCached
                {
                    tx.execute(
                        "DELETE FROM attachments WHERE message_id = ?1",
                        [persisted_msg_id.to_string()],
                    )?;
                }

                for att in &item.attachments {
                    tx.execute(
                        "INSERT INTO attachments (
                            id, message_id, thread_id, remote_part_id, filename, mime_type,
                            byte_size, content_id, is_inline, is_calendar_invite, sha256_hex,
                            local_cache_relpath
                         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)
                         ON CONFLICT(id) DO UPDATE SET
                            filename = excluded.filename,
                            mime_type = excluded.mime_type,
                            byte_size = excluded.byte_size,
                            sha256_hex = excluded.sha256_hex,
                            local_cache_relpath = excluded.local_cache_relpath",
                        params![
                            att.id.to_string(),
                            persisted_msg_id.to_string(),
                            thread_id.to_string(),
                            att.remote_part_id,
                            att.filename,
                            att.mime_type,
                            i64::try_from(att.byte_size).unwrap_or(i64::MAX),
                            att.content_id,
                            i64::from(att.is_inline),
                            i64::from(att.is_calendar_invite),
                            att.sha256_hex,
                            att.local_cache_relpath,
                        ],
                    )?;
                }

                for link in &item.invite_links {
                    tx.execute(
                        "INSERT INTO invite_links (
                            message_id, thread_id, account_id, itip_method, ical_uid,
                            recurrence_id_ms, sequence, snapshot_start_ms, snapshot_end_ms,
                            snapshot_summary, organizer_email, raw_invite_ics_relpath
                         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)
                         ON CONFLICT(message_id, ical_uid) DO UPDATE SET
                            itip_method = excluded.itip_method,
                            recurrence_id_ms = excluded.recurrence_id_ms,
                            sequence = excluded.sequence,
                            snapshot_start_ms = excluded.snapshot_start_ms,
                            snapshot_end_ms = excluded.snapshot_end_ms,
                            snapshot_summary = excluded.snapshot_summary,
                            organizer_email = excluded.organizer_email,
                            raw_invite_ics_relpath = excluded.raw_invite_ics_relpath",
                        params![
                            persisted_msg_id.to_string(),
                            thread_id.to_string(),
                            account_id.to_string(),
                            link.itip_method.as_str(),
                            link.ical_uid,
                            link.recurrence_id_utc.map(dt_to_ms),
                            i64::from(link.sequence),
                            dt_to_ms(link.snapshot_start),
                            dt_to_ms(link.snapshot_end),
                            link.snapshot_summary,
                            link.organizer_email,
                            link.raw_invite_ics_relpath,
                        ],
                    )?;
                }

                index_message_tx(tx, rowid)?;
                if has_spam_collection_tx(tx, &item.collection_ids)? {
                    spam_isolation_candidates.insert(thread_id);
                }
                touched_threads.insert(thread_id);
            }

            for located in batch.located_copies {
                let message_id = located.message_id.to_string();
                let Some(thread_id) = thread_of_message_tx(tx, &message_id)? else {
                    continue;
                };
                let was_in_spam = message_is_in_spam_tx(tx, &message_id)?;
                let was_orphaned: bool = tx
                    .query_row(
                        "SELECT orphaned_at_ms IS NOT NULL FROM messages WHERE id = ?1",
                        [&message_id],
                        |r| r.get(0),
                    )
                    .optional()?
                    .unwrap_or(false);
                locate_copy_tx(
                    tx,
                    &message_id,
                    &located.collection_id.to_string(),
                    located.uid,
                    located.flags,
                )?;
                let now_in_spam = message_is_in_spam_tx(tx, &message_id)?;
                if (was_in_spam || was_orphaned) && !now_in_spam {
                    unspammed_candidates.push(located.message_id);
                } else if !was_in_spam && now_in_spam {
                    spam_isolation_candidates.insert(thread_id);
                }
                touched_threads.insert(thread_id);
            }

            if !unspammed_candidates.is_empty() {
                let (reconciled, merged) =
                    reconcile_unspammed_messages_tx(tx, account_id, &unspammed_candidates)?;
                for merged_tid in &merged {
                    touched_threads.remove(merged_tid);
                    muted_threads_to_suppress.remove(merged_tid);
                    spam_isolation_candidates.remove(merged_tid);
                }
                touched_threads.extend(reconciled);
            }

            for change in batch.flag_changes {
                touched_threads.extend(change_copy_flags_tx(tx, &change)?);
            }

            for change in batch.remote_flag_changes {
                touched_threads.extend(change_remote_flags_tx(tx, account_id, &change)?);
            }

            for delta in batch.collection_updates {
                let row: Option<(String, String)> = tx
                    .query_row(
                        "SELECT id, thread_id FROM messages WHERE account_id = ?1 AND remote_id = ?2",
                        params![account_id.to_string(), delta.remote_id],
                        |r| Ok((r.get(0)?, r.get(1)?)),
                    )
                    .optional()?;
                let Some((msg_id_str, tid_str)) = row else {
                    continue;
                };
                let was_in_spam = message_is_in_spam_tx(tx, &msg_id_str)?;
                for col_id in &delta.add_collection_ids {
                    add_membership_tx(tx, &msg_id_str, &col_id.to_string())?;
                }
                for col_id in &delta.remove_collection_ids {
                    tx.execute(
                        "DELETE FROM message_collections WHERE message_id = ?1 AND collection_id = ?2",
                        params![msg_id_str, col_id.to_string()],
                    )?;
                }
                let is_filed: bool = tx.query_row(
                    "SELECT EXISTS(SELECT 1 FROM message_collections WHERE message_id = ?1)",
                    [&msg_id_str],
                    |r| r.get(0),
                )?;
                let thread_id: ThreadId = parse_id(tid_str)?;
                if is_filed {
                    tx.execute(
                        "UPDATE messages SET orphaned_at_ms = NULL WHERE id = ?1",
                        [&msg_id_str],
                    )?;
                } else if !is_message_overlaid_by_pending_folder_op_tx(tx, thread_id, &msg_id_str)?
                {
                    orphan_message_tx(tx, &msg_id_str, now)?;
                }
                let now_in_spam = message_is_in_spam_tx(tx, &msg_id_str)?;
                if was_in_spam && !now_in_spam && is_filed {
                    let msg_id: MessageId = parse_id(msg_id_str.clone())?;
                    let (reconciled, merged) =
                        reconcile_unspammed_messages_tx(tx, account_id, &[msg_id])?;
                    for merged_tid in &merged {
                        touched_threads.remove(merged_tid);
                        muted_threads_to_suppress.remove(merged_tid);
                        spam_isolation_candidates.remove(merged_tid);
                    }
                    touched_threads.extend(reconciled);
                } else {
                    if !was_in_spam && now_in_spam {
                        spam_isolation_candidates.insert(thread_id);
                    }
                    touched_threads.insert(thread_id);
                }
            }

            for remote_id in batch.deleted_remote_ids {
                let tid: Option<String> = tx
                    .query_row(
                        "SELECT thread_id FROM messages WHERE account_id = ?1 AND remote_id = ?2",
                        params![account_id.to_string(), remote_id],
                        |r| r.get(0),
                    )
                    .optional()?;
                if let Some(tid_str) = tid {
                    tx.execute(
                        "DELETE FROM messages WHERE account_id = ?1 AND remote_id = ?2",
                        params![account_id.to_string(), remote_id],
                    )?;
                    touched_threads.insert(parse_id(tid_str)?);
                }
            }

            if let Some(cursor) = batch.updated_cursor {
                tx.execute(
                    "UPDATE accounts SET mail_sync_cursor_json = ?2 WHERE id = ?1",
                    params![account_id.to_string(), serde_json::to_string(&cursor)?],
                )?;
            }

            let mut updated_thread_ids = BTreeSet::new();
            for suppressed_tid in &muted_threads_to_suppress {
                recompute_thread_aggregates_tx(tx, *suppressed_tid)?;
                let _ = set_thread_done_tx(tx, account_id, *suppressed_tid, true, now)?;
            }
            for thread_id in &touched_threads {
                if !muted_threads_to_suppress.contains(thread_id) {
                    refresh_thread_tx(tx, *thread_id)?;
                }
                updated_thread_ids.insert(*thread_id);
            }
            for candidate_tid in spam_isolation_candidates {
                if let Some(split_spam_tid) =
                    isolate_spam_messages_tx(tx, account_id, candidate_tid)?
                {
                    updated_thread_ids.insert(candidate_tid);
                    updated_thread_ids.insert(split_spam_tid);
                }
            }

            let updated_thread_ids: Vec<ThreadId> = updated_thread_ids.into_iter().collect();
            if !updated_thread_ids.is_empty() {
                dirty.push(DirtyEvent::ThreadsChanged {
                    account_id,
                    thread_ids: updated_thread_ids.clone(),
                });
            }

            Ok((updated_thread_ids, dirty))
        })
    }

    pub fn sync_account_calendars(
        &self,
        account_id: AccountId,
        calendars: Vec<Calendar>,
    ) -> StoreResult<Vec<Calendar>> {
        self.inner.writer.transact(move |tx| {
            let aid = account_id.to_string();
            let mut dirty_calendars: BTreeSet<CalendarId> = BTreeSet::new();
            let active_remote_ids: HashSet<String> = calendars
                .iter()
                .map(|cal| cal.remote_id_or_href.clone())
                .collect();

            for cal in &calendars {
                upsert_calendar_tx(tx, cal)?;
                dirty_calendars.insert(cal.id);
            }

            let mut deleted_calendar_ids: HashSet<CalendarId> = HashSet::new();
            if !calendars.is_empty() {
                let existing_rows: Vec<(String, String)> = tx
                    .prepare("SELECT id, remote_id_or_href FROM calendars WHERE account_id = ?1")?
                    .query_map([&aid], |r| Ok((r.get(0)?, r.get(1)?)))?
                    .collect::<Result<_, _>>()?;
                let mut to_delete: Vec<(String, CalendarId)> = Vec::new();
                for (cal_id_str, remote_id_or_href) in existing_rows {
                    if !active_remote_ids.contains(&remote_id_or_href) {
                        let cal_id = parse_id(cal_id_str.clone())?;
                        deleted_calendar_ids.insert(cal_id);
                        to_delete.push((cal_id_str, cal_id));
                    }
                }
                purge_calendar_outbox_for_calendars_tx(tx, account_id, &deleted_calendar_ids)?;
                for (cal_id_str, cal_id) in to_delete {
                    tx.execute("DELETE FROM calendars WHERE id = ?1", [&cal_id_str])?;
                    dirty_calendars.insert(cal_id);
                }
            }

            let persisted = {
                let mut stmt = tx.prepare(
                    "SELECT id, account_id, remote_id_or_href, display_name, color_hex,
                            timezone_iana, is_primary, is_writable, is_visible, sync_token_or_ctag
                     FROM calendars WHERE account_id = ?1 ORDER BY is_primary DESC, display_name ASC",
                )?;
                let rows = stmt
                    .query_map([&aid], |r| Ok(row_to_calendar(r)))?
                    .collect::<Result<Vec<_>, _>>()?;
                rows.into_iter().collect::<StoreResult<Vec<_>>>()?
            };

            let mut dirty: Vec<DirtyEvent> = dirty_calendars
                .into_iter()
                .map(|calendar_id| DirtyEvent::CalendarChanged {
                    account_id,
                    calendar_id,
                })
                .collect();
            if !deleted_calendar_ids.is_empty() {
                dirty.push(DirtyEvent::CollectionsChanged { account_id });
            }
            Ok((persisted, dirty))
        })
    }

    pub fn apply_calendar_sync_batch(
        &self,
        account_id: AccountId,
        batch: CalendarSyncBatch,
    ) -> StoreResult<()> {
        self.inner.writer.transact(move |tx| {
            let mut dirty_calendars: BTreeSet<CalendarId> = BTreeSet::new();

            for cal in &batch.calendars {
                upsert_calendar_tx(tx, cal)?;
                dirty_calendars.insert(cal.id);
            }

            for item in batch.upserted_events {
                let ev = &item.event;
                let persisted_event_id = upsert_calendar_event_tx(tx, ev)?;
                let eid_str = persisted_event_id.to_string();

                tx.execute(
                    "DELETE FROM event_attendees WHERE event_id = ?1",
                    [&eid_str],
                )?;
                for att in &item.attendees {
                    tx.execute(
                        "INSERT INTO event_attendees (
                            event_id, email, display_name, is_organizer, is_self,
                            partstat, rsvp_requested, attendee_dtstamp_ms, comment
                         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
                        params![
                            eid_str,
                            att.email,
                            att.display_name,
                            i64::from(att.is_organizer),
                            i64::from(att.is_self),
                            att.partstat.as_str(),
                            i64::from(att.rsvp_requested),
                            att.attendee_dtstamp_utc.map(dt_to_ms),
                            att.comment,
                        ],
                    )?;
                }

                tx.execute(
                    "DELETE FROM calendar_occurrences WHERE event_id = ?1",
                    [&eid_str],
                )?;
                for occ in &item.occurrences {
                    tx.execute(
                        "INSERT INTO calendar_occurrences (
                            event_id, calendar_id, account_id, ical_uid,
                            occurrence_start_ms, occurrence_end_ms, is_all_day, self_rsvp_status
                         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                        params![
                            eid_str,
                            occ.calendar_id.to_string(),
                            occ.account_id.to_string(),
                            occ.ical_uid,
                            dt_to_ms(occ.occurrence_start),
                            dt_to_ms(occ.occurrence_end),
                            i64::from(occ.is_all_day),
                            occ.self_rsvp_status.map(|r| r.as_str()),
                        ],
                    )?;
                }

                apply_pending_calendar_overlays_tx(tx, persisted_event_id, &ev.ical_uid)?;
                dirty_calendars.insert(ev.calendar_id);
            }

            for (cal_id, remote_id_or_href) in batch.deleted_remote_ids_or_hrefs {
                tx.execute(
                    "DELETE FROM calendar_events WHERE calendar_id = ?1 AND remote_id_or_href = ?2",
                    params![cal_id.to_string(), remote_id_or_href],
                )?;
                dirty_calendars.insert(cal_id);
            }

            for (cal_id, token) in batch.updated_calendar_cursors {
                tx.execute(
                    "UPDATE calendars SET sync_token_or_ctag = ?2 WHERE id = ?1",
                    params![cal_id.to_string(), token],
                )?;
            }

            let dirty = dirty_calendars
                .into_iter()
                .map(|calendar_id| DirtyEvent::CalendarChanged {
                    account_id,
                    calendar_id,
                })
                .collect();
            Ok(((), dirty))
        })
    }

    pub fn get_thread_summary(&self, thread_id: ThreadId) -> StoreResult<Option<ThreadSummary>> {
        self.inner.read_pool.with_conn(|conn| {
            let sql = format!("SELECT {THREAD_SELECT_COLUMNS} FROM threads WHERE id = ?1");
            conn.query_row(&sql, [thread_id.to_string()], |r| {
                Ok(row_to_thread_summary(r))
            })
            .optional()?
            .transpose()
        })
    }

    pub fn get_calendar_event(&self, event_id: EventId) -> StoreResult<Option<CalendarEvent>> {
        self.inner.read_pool.with_conn(|conn| {
            conn.query_row(
                "SELECT id, calendar_id, account_id, remote_id_or_href, remote_etag, ical_uid,
                        recurrence_id_ms, sequence, summary, description, location, conference_url,
                        start_ms, end_ms, timezone_iana, is_all_day, all_day_start_date,
                        all_day_end_date, rrule_text, rdates_json, exdates_json, status,
                        organizer_email, organizer_name, organizer_dtstamp_ms, self_rsvp_status,
                        raw_ics_relpath
                 FROM calendar_events WHERE id = ?1",
                [event_id.to_string()],
                |r| Ok(row_to_calendar_event(r)),
            )
            .optional()?
            .transpose()
        })
    }

    pub fn list_calendars(&self, account_id: Option<AccountId>) -> StoreResult<Vec<Calendar>> {
        self.inner.read_pool.with_conn(|conn| {
            if let Some(aid) = account_id {
                let mut stmt = conn.prepare(
                    "SELECT id, account_id, remote_id_or_href, display_name, color_hex,
                            timezone_iana, is_primary, is_writable, is_visible, sync_token_or_ctag
                     FROM calendars WHERE account_id = ?1 ORDER BY is_primary DESC, display_name ASC",
                )?;
                let rows = stmt
                    .query_map([aid.to_string()], |r| Ok(row_to_calendar(r)))?
                    .collect::<Result<Vec<_>, _>>()?;
                rows.into_iter().collect()
            } else {
                let mut stmt = conn.prepare(
                    "SELECT id, account_id, remote_id_or_href, display_name, color_hex,
                            timezone_iana, is_primary, is_writable, is_visible, sync_token_or_ctag
                     FROM calendars ORDER BY is_primary DESC, display_name ASC",
                )?;
                let rows = stmt
                    .query_map([], |r| Ok(row_to_calendar(r)))?
                    .collect::<Result<Vec<_>, _>>()?;
                rows.into_iter().collect()
            }
        })
    }

    pub fn mark_done_archive(
        &self,
        account_id: AccountId,
        thread_id: ThreadId,
    ) -> StoreResult<MutationOutcome> {
        let now = Utc::now();
        self.inner
            .writer
            .transact(move |tx| set_thread_done_tx(tx, account_id, thread_id, true, now))
    }

    pub fn reopen_to_inbox(
        &self,
        account_id: AccountId,
        thread_id: ThreadId,
    ) -> StoreResult<MutationOutcome> {
        let now = Utc::now();
        self.inner
            .writer
            .transact(move |tx| set_thread_done_tx(tx, account_id, thread_id, false, now))
    }

    pub fn set_starred(
        &self,
        account_id: AccountId,
        thread_id: ThreadId,
        is_starred: bool,
    ) -> StoreResult<MutationOutcome> {
        let now = Utc::now();
        self.inner
            .writer
            .transact(move |tx| set_thread_starred_tx(tx, account_id, thread_id, is_starred, now))
    }

    pub fn set_unread(
        &self,
        account_id: AccountId,
        thread_id: ThreadId,
        is_unread: bool,
    ) -> StoreResult<MutationOutcome> {
        let now = Utc::now();
        self.inner
            .writer
            .transact(move |tx| set_thread_unread_tx(tx, account_id, thread_id, is_unread, now))
    }

    pub fn move_to_trash(
        &self,
        account_id: AccountId,
        thread_id: ThreadId,
    ) -> StoreResult<MutationOutcome> {
        let now = Utc::now();
        self.inner
            .writer
            .transact(move |tx| move_thread_to_trash_tx(tx, account_id, thread_id, now))
    }

    pub fn untrash_thread(
        &self,
        account_id: AccountId,
        thread_id: ThreadId,
        restore_to_inbox: bool,
    ) -> StoreResult<MutationOutcome> {
        let now = Utc::now();
        self.inner
            .writer
            .transact(move |tx| untrash_thread_tx(tx, account_id, thread_id, restore_to_inbox, now))
    }

    /// Files a thread in `to`. With `from`, only the messages in that folder move.
    pub fn move_thread(
        &self,
        account_id: AccountId,
        thread_id: ThreadId,
        to: CollectionId,
        from: Option<CollectionId>,
    ) -> StoreResult<MutationOutcome> {
        let op = OutboxOp::MoveThreads {
            thread_ids: vec![thread_id],
            add_collections: vec![to],
            remove_collections: from.into_iter().collect(),
        };
        self.enqueue_thread_op(account_id, thread_id, op)
    }

    /// Files only the listed live `message_ids` in `to`. With `from`, only copies in `from` move.
    /// Moving a subset of a thread's messages into Spam splits them into an isolated spam thread.
    pub fn move_messages(
        &self,
        account_id: AccountId,
        message_ids: Vec<MessageId>,
        to: CollectionId,
        from: Option<CollectionId>,
    ) -> StoreResult<Vec<MutationOutcome>> {
        let now = Utc::now();
        self.inner
            .writer
            .transact(move |tx| move_messages_tx(tx, account_id, message_ids, to, from, now))
    }

    pub fn set_thread_spam(
        &self,
        account_id: AccountId,
        thread_id: ThreadId,
        is_spam: bool,
    ) -> StoreResult<MutationOutcome> {
        let op = OutboxOp::SetThreadsSpam {
            thread_ids: vec![thread_id],
            is_spam,
        };
        self.enqueue_thread_op(account_id, thread_id, op)
    }

    /// Deletes a thread for good, on the server too. In Trash or Spam that is only what is there.
    pub fn delete_thread_forever(
        &self,
        account_id: AccountId,
        thread_id: ThreadId,
    ) -> StoreResult<MutationOutcome> {
        let op = OutboxOp::DeleteThreadsForever {
            thread_ids: vec![thread_id],
        };
        self.enqueue_thread_op(account_id, thread_id, op)
    }

    fn enqueue_thread_op(
        &self,
        account_id: AccountId,
        thread_id: ThreadId,
        op: OutboxOp,
    ) -> StoreResult<MutationOutcome> {
        let now = Utc::now();
        self.inner
            .writer
            .transact(move |tx| enqueue_thread_op_tx(tx, account_id, thread_id, op, now))
    }

    /// Deletes everything in a folder for good. Returns how many conversations it held here.
    pub fn empty_collection(
        &self,
        account_id: AccountId,
        collection_id: CollectionId,
    ) -> StoreResult<usize> {
        let now = Utc::now();
        self.inner
            .writer
            .transact(move |tx| empty_collection_tx(tx, account_id, collection_id, now))
    }

    pub fn pin_thread(
        &self,
        account_id: AccountId,
        thread_id: ThreadId,
        is_pinned: bool,
    ) -> StoreResult<()> {
        self.inner.writer.transact(move |tx| {
            let updated = tx.execute(
                "UPDATE threads SET is_pinned = ?2 WHERE id = ?1",
                params![thread_id.to_string(), i64::from(is_pinned)],
            )?;
            if updated == 0 {
                return Err(StoreError::NotFound {
                    kind: "thread",
                    id: thread_id.to_string(),
                });
            }
            Ok((
                (),
                vec![DirtyEvent::ThreadsChanged {
                    account_id,
                    thread_ids: vec![thread_id],
                }],
            ))
        })
    }

    pub fn mute_thread(
        &self,
        account_id: AccountId,
        thread_id: ThreadId,
        is_muted: bool,
    ) -> StoreResult<()> {
        self.inner.writer.transact(move |tx| {
            let updated = tx.execute(
                "UPDATE threads SET is_muted = ?2 WHERE id = ?1",
                params![thread_id.to_string(), i64::from(is_muted)],
            )?;
            if updated == 0 {
                return Err(StoreError::NotFound {
                    kind: "thread",
                    id: thread_id.to_string(),
                });
            }
            Ok((
                (),
                vec![DirtyEvent::ThreadsChanged {
                    account_id,
                    thread_ids: vec![thread_id],
                }],
            ))
        })
    }

    pub fn snooze_thread(
        &self,
        account_id: AccountId,
        thread_id: ThreadId,
        wake_at: DateTime<Utc>,
        restore_collections: Vec<CollectionId>,
        now: DateTime<Utc>,
    ) -> StoreResult<SnoozeEntry> {
        self.inner.writer.transact(move |tx| {
            snooze_thread_tx(tx, account_id, thread_id, wake_at, restore_collections, now)
        })
    }

    pub fn wake_due_snoozes(&self, now: DateTime<Utc>) -> StoreResult<Vec<ThreadId>> {
        self.inner
            .writer
            .transact(move |tx| wake_due_snoozes_tx(tx, now))
    }

    pub fn unsnooze_thread(&self, account_id: AccountId, thread_id: ThreadId) -> StoreResult<()> {
        let now = Utc::now();
        self.inner.writer.transact(move |tx| {
            let dirty = unsnooze_thread_tx(tx, account_id, thread_id, now)?;
            Ok(((), dirty))
        })
    }

    pub fn save_draft(&self, req: DraftSaveRequest) -> StoreResult<DraftSaveOutcome> {
        self.inner.writer.transact(move |tx| save_draft_tx(tx, req))
    }

    pub fn delete_draft(
        &self,
        account_id: AccountId,
        draft_message_id: MessageId,
        remote_draft_id: Option<String>,
    ) -> StoreResult<Option<MutationId>> {
        let now = Utc::now();
        self.inner.writer.transact(move |tx| {
            delete_draft_tx(tx, account_id, draft_message_id, remote_draft_id, now)
        })
    }

    pub fn has_pending_hold_sends(&self) -> StoreResult<bool> {
        self.inner.read_pool.with_conn(|conn| {
            let exists: i64 = conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM outbox_mutations WHERE status = 'pending_hold')",
                [],
                |r| r.get(0),
            )?;
            Ok(exists != 0)
        })
    }

    pub fn list_all_pending_hold_sends(&self) -> StoreResult<Vec<OutboxMutation>> {
        self.inner.read_pool.with_conn(|conn| {
            let mut stmt = conn.prepare(
                "SELECT id, account_id, idempotency_key, target_entity_kind, target_entity_id,
                        mutation_seq, op_json, status, not_before_ms, attempts, next_retry_at_ms,
                        last_error, created_at_ms
                 FROM outbox_mutations
                 WHERE status = 'pending_hold'
                 ORDER BY mutation_seq ASC",
            )?;
            let rows = stmt
                .query_map([], |r| Ok(row_to_outbox_mutation(r)))?
                .collect::<Result<Vec<_>, _>>()?;
            rows.into_iter().collect()
        })
    }

    pub fn next_scheduled_outbox_or_snooze_wake(
        &self,
        account_id: AccountId,
    ) -> StoreResult<Option<DateTime<Utc>>> {
        let aid = account_id.to_string();
        self.inner.read_pool.with_conn(|conn| {
            let hold_ms: Option<i64> = conn
                .query_row(
                    "SELECT MIN(not_before_ms) FROM outbox_mutations
                     WHERE account_id = ?1 AND status = 'pending_hold' AND not_before_ms IS NOT NULL",
                    [&aid],
                    |r| r.get(0),
                )
                .optional()?
                .flatten();
            let mail_retry_ms: Option<i64> = conn
                .query_row(
                    "SELECT MIN(next_retry_at_ms) FROM outbox_mutations
                     WHERE account_id = ?1 AND status = 'retry_backoff'
                       AND next_retry_at_ms IS NOT NULL",
                    [&aid],
                    |r| r.get(0),
                )
                .optional()?
                .flatten();
            let cal_retry_ms: Option<i64> = conn
                .query_row(
                    "SELECT MIN(next_retry_at_ms) FROM calendar_outbox
                     WHERE account_id = ?1 AND status = 'retry_backoff'
                       AND next_retry_at_ms IS NOT NULL",
                    [&aid],
                    |r| r.get(0),
                )
                .optional()?
                .flatten();
            let snooze_ms: Option<i64> = conn
                .query_row(
                    "SELECT MIN(wake_at_ms) FROM snooze_entries
                     WHERE account_id = ?1 AND state = 'scheduled'",
                    [&aid],
                    |r| r.get(0),
                )
                .optional()?
                .flatten();
            let min_ms = [hold_ms, mail_retry_ms, cal_retry_ms, snooze_ms]
                .into_iter()
                .flatten()
                .min();
            Ok(min_ms.and_then(DateTime::from_timestamp_millis))
        })
    }

    pub fn resolve_message_thread_remote_id(
        &self,
        message_id: MessageId,
    ) -> StoreResult<Option<String>> {
        self.inner.read_pool.with_conn(|conn| {
            let remote: Option<String> = conn
                .query_row(
                    "SELECT t.remote_thread_id
                     FROM messages m
                     JOIN threads t ON t.id = m.thread_id
                     WHERE m.id = ?1",
                    [message_id.to_string()],
                    |r| r.get(0),
                )
                .optional()?
                .flatten();
            Ok(remote)
        })
    }

    pub fn has_pending_or_active_sends(&self) -> StoreResult<bool> {
        self.inner.read_pool.with_conn(|conn| {
            let exists: i64 = conn.query_row(
                "SELECT EXISTS(
                    SELECT 1 FROM outbox_mutations
                    WHERE status IN ('pending_hold', 'queued', 'in_flight')
                      AND target_entity_kind = 'message'
                )",
                [],
                |r| r.get(0),
            )?;
            Ok(exists != 0)
        })
    }

    /// How many messages the user has sent that no server has accepted yet, also while they wait
    /// for the network.
    pub fn count_unsent_messages(&self) -> StoreResult<usize> {
        self.inner.read_pool.with_conn(|conn| {
            let unsent: i64 = conn.query_row(
                "SELECT COUNT(*) FROM outbox_mutations
                 WHERE status IN ('pending_hold', 'queued', 'in_flight', 'retry_backoff', 'paused')
                   AND json_extract(op_json, '$.kind') = 'send_message'
                   AND json_extract(op_json, '$.smtp_transmitted') = 0",
                [],
                |r| r.get(0),
            )?;
            Ok(usize::try_from(unsent).unwrap_or(0))
        })
    }

    pub fn enqueue_send_with_hold(&self, req: SendHoldRequest) -> StoreResult<MutationOutcome> {
        self.inner
            .writer
            .transact(move |tx| enqueue_send_with_hold_tx(tx, req))
    }

    pub fn enqueue_send_with_hold_and_draft(
        &self,
        req: SendHoldRequest,
        associated_draft_message_id: Option<MessageId>,
    ) -> StoreResult<MutationOutcome> {
        self.inner.writer.transact(move |tx| {
            enqueue_send_with_hold_and_draft_tx(tx, req, associated_draft_message_id, None)
        })
    }

    pub fn enqueue_send_once(&self, req: SendHoldRequest) -> StoreResult<()> {
        self.inner
            .writer
            .transact(move |tx| Ok(((), enqueue_send_once_tx(tx, req)?)))
    }

    pub fn cancel_undo_send(&self, mutation_id: MutationId) -> StoreResult<bool> {
        self.inner
            .writer
            .transact(move |tx| cancel_undo_send_tx(tx, mutation_id))
    }

    pub fn flush_due_holds(&self, now: DateTime<Utc>) -> StoreResult<Vec<MutationId>> {
        self.inner.writer.transact(move |tx| {
            let ids = flush_due_holds_tx(tx, now, false)?;
            Ok((ids, Vec::new()))
        })
    }

    pub fn flush_all_holds_now(&self) -> StoreResult<Vec<MutationId>> {
        let now = Utc::now();
        self.inner.writer.transact(move |tx| {
            let ids = flush_due_holds_tx(tx, now, true)?;
            Ok((ids, Vec::new()))
        })
    }

    pub fn recover_outbox_on_startup(
        &self,
        now: DateTime<Utc>,
    ) -> StoreResult<StartupOutboxRecovery> {
        self.inner.writer.transact(move |tx| {
            let recovery = recover_outbox_on_startup_tx(tx, now)?;
            Ok((recovery, Vec::new()))
        })
    }

    pub fn enqueue_calendar_rsvp(&self, req: CalendarRsvpRequest) -> StoreResult<MutationOutcome> {
        let now = Utc::now();
        self.inner
            .writer
            .transact(move |tx| enqueue_calendar_rsvp_tx(tx, req, now))
    }

    pub fn rollback_mutation(
        &self,
        mutation_id: MutationId,
        reason: impl Into<String>,
    ) -> StoreResult<()> {
        let reason = reason.into();
        self.inner.writer.transact(move |tx| {
            let dirty = rollback_mail_mutation_tx(tx, mutation_id, reason)?;
            Ok(((), dirty))
        })
    }

    /// Takes back a change the server has not been asked for yet. Returns `false` once it was.
    pub fn cancel_waiting_mutation(&self, mutation_id: MutationId) -> StoreResult<bool> {
        self.inner.writer.transact(move |tx| {
            let is_waiting: bool = tx.query_row(
                "SELECT EXISTS(
                    SELECT 1 FROM outbox_mutations
                    WHERE id = ?1 AND status IN ('queued', 'paused', 'retry_backoff')
                 )",
                [mutation_id.to_string()],
                |r| r.get(0),
            )?;
            if !is_waiting {
                return Ok((false, Vec::new()));
            }
            let dirty = rollback_mail_mutation_tx(tx, mutation_id, "undone".to_string())?;
            tx.execute(
                "DELETE FROM outbox_mutations WHERE id = ?1",
                [mutation_id.to_string()],
            )?;
            let dirty = dirty
                .into_iter()
                .filter(|event| !matches!(event, DirtyEvent::MutationRolledBack { .. }))
                .collect();
            Ok((true, dirty))
        })
    }

    /// Holds a change while its server cannot be reached. This uses up no attempt.
    pub fn pause_mail_mutation(
        &self,
        mutation_id: MutationId,
        retry_at: DateTime<Utc>,
        reason: impl Into<String>,
    ) -> StoreResult<()> {
        let reason = reason.into();
        self.inner.writer.transact(move |tx| {
            tx.execute(
                "UPDATE outbox_mutations
                 SET status = 'paused', next_retry_at_ms = ?2, last_error = ?3
                 WHERE id = ?1",
                params![mutation_id.to_string(), dt_to_ms(retry_at), reason],
            )?;
            Ok(((), Vec::new()))
        })
    }

    /// Like [`Self::pause_mail_mutation`]. Claiming a calendar change counted as an attempt, so
    /// this gives it back.
    pub fn pause_calendar_mutation(
        &self,
        mutation_id: MutationId,
        retry_at: DateTime<Utc>,
        reason: impl Into<String>,
    ) -> StoreResult<()> {
        let reason = reason.into();
        self.inner.writer.transact(move |tx| {
            tx.execute(
                "UPDATE calendar_outbox
                 SET status = 'paused', attempts = MAX(attempts - 1, 0),
                     next_retry_at_ms = ?2, last_error = ?3
                 WHERE id = ?1",
                params![mutation_id.to_string(), dt_to_ms(retry_at), reason],
            )?;
            Ok(((), Vec::new()))
        })
    }

    /// Whether the mail or calendar outbox of an account waits for its server to be reachable.
    pub fn outbox_pause(&self, account_id: AccountId) -> StoreResult<Option<OutboxPause>> {
        self.inner.read_pool.with_conn(|conn| {
            let row: Option<(Option<i64>, Option<String>)> = conn
                .query_row(
                    "SELECT next_retry_at_ms, last_error FROM (
                         SELECT next_retry_at_ms, last_error FROM outbox_mutations
                         WHERE account_id = ?1 AND status = 'paused'
                         UNION ALL
                         SELECT next_retry_at_ms, last_error FROM calendar_outbox
                         WHERE account_id = ?1 AND status = 'paused'
                     ) ORDER BY next_retry_at_ms LIMIT 1",
                    [account_id.to_string()],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()?;
            Ok(row.map(|(retry_at_ms, reason)| OutboxPause {
                retry_at: retry_at_ms.and_then(DateTime::from_timestamp_millis),
                reason: reason.unwrap_or_default(),
            }))
        })
    }

    pub fn rollback_calendar_mutation(
        &self,
        mutation_id: MutationId,
        reason: impl Into<String>,
    ) -> StoreResult<()> {
        let reason = reason.into();
        self.inner.writer.transact(move |tx| {
            let dirty = rollback_calendar_mutation_tx(tx, mutation_id, reason)?;
            Ok(((), dirty))
        })
    }

    pub fn claim_next_mail_mutation(
        &self,
        account_id: AccountId,
        now: DateTime<Utc>,
    ) -> StoreResult<Option<OutboxMutation>> {
        self.inner.writer.transact(move |tx| {
            let m = claim_next_mail_mutation_tx(tx, account_id, now)?;
            Ok((m, Vec::new()))
        })
    }

    pub fn complete_mail_mutation(&self, mutation_id: MutationId) -> StoreResult<()> {
        self.inner.writer.transact(move |tx| {
            tx.execute(
                "DELETE FROM outbox_mutations WHERE id = ?1",
                [mutation_id.to_string()],
            )?;
            Ok(((), Vec::new()))
        })
    }

    pub fn mark_send_smtp_transmitted(&self, mutation_id: MutationId) -> StoreResult<()> {
        self.inner.writer.transact(move |tx| {
            let mid = mutation_id.to_string();
            let op_json: String = tx
                .query_row(
                    "SELECT op_json FROM outbox_mutations WHERE id = ?1",
                    [&mid],
                    |r| r.get(0),
                )
                .optional()?
                .ok_or_else(|| StoreError::NotFound {
                    kind: "outbox_mutation",
                    id: mid.clone(),
                })?;
            let mut op: OutboxOp = parse_json(&op_json)?;
            match &mut op {
                OutboxOp::SendMessage {
                    smtp_transmitted, ..
                } => {
                    *smtp_transmitted = true;
                }
                _ => {
                    return Err(StoreError::InvalidState(
                        "mark_send_smtp_transmitted requires SendMessage op".to_string(),
                    ));
                }
            }
            tx.execute(
                "UPDATE outbox_mutations SET op_json = ?2 WHERE id = ?1",
                params![mid, serde_json::to_string(&op)?],
            )?;
            Ok(((), Vec::new()))
        })
    }

    pub fn fail_mail_mutation_with_backoff(
        &self,
        mutation_id: MutationId,
        error: impl Into<String>,
        next_retry_at: DateTime<Utc>,
    ) -> StoreResult<()> {
        let error = error.into();
        self.inner.writer.transact(move |tx| {
            tx.execute(
                "UPDATE outbox_mutations
                 SET status = 'retry_backoff', last_error = ?2, next_retry_at_ms = ?3
                 WHERE id = ?1",
                params![mutation_id.to_string(), error, dt_to_ms(next_retry_at)],
            )?;
            Ok(((), Vec::new()))
        })
    }

    pub fn claim_next_calendar_mutation(
        &self,
        account_id: AccountId,
        now: DateTime<Utc>,
    ) -> StoreResult<Option<CalendarOutboxMutation>> {
        self.inner.writer.transact(move |tx| {
            let m = claim_next_calendar_mutation_tx(tx, account_id, now)?;
            Ok((m, Vec::new()))
        })
    }

    pub fn complete_calendar_mutation(&self, mutation_id: MutationId) -> StoreResult<()> {
        self.inner.writer.transact(move |tx| {
            tx.execute(
                "DELETE FROM calendar_outbox WHERE id = ?1",
                [mutation_id.to_string()],
            )?;
            Ok(((), Vec::new()))
        })
    }

    pub fn fail_calendar_mutation_with_backoff(
        &self,
        mutation_id: MutationId,
        error: impl Into<String>,
        next_retry_at: DateTime<Utc>,
    ) -> StoreResult<()> {
        let error = error.into();
        self.inner.writer.transact(move |tx| {
            tx.execute(
                "UPDATE calendar_outbox
                 SET status = 'retry_backoff', last_error = ?2, next_retry_at_ms = ?3
                 WHERE id = ?1",
                params![mutation_id.to_string(), error, dt_to_ms(next_retry_at)],
            )?;
            Ok(((), Vec::new()))
        })
    }

    pub fn list_pending_mail_outbox(
        &self,
        account_id: AccountId,
    ) -> StoreResult<Vec<OutboxMutation>> {
        self.inner.read_pool.with_conn(|conn| {
            let mut stmt = conn.prepare(
                "SELECT id, account_id, idempotency_key, target_entity_kind, target_entity_id,
                        mutation_seq, op_json, status, not_before_ms, attempts, next_retry_at_ms,
                        last_error, created_at_ms
                 FROM outbox_mutations
                 WHERE account_id = ?1
                   AND status IN ('pending_hold', 'queued', 'in_flight', 'retry_backoff', 'paused')
                 ORDER BY mutation_seq ASC",
            )?;
            let rows = stmt
                .query_map([account_id.to_string()], |r| Ok(row_to_outbox_mutation(r)))?
                .collect::<Result<Vec<_>, _>>()?;
            rows.into_iter().collect()
        })
    }

    pub fn list_pending_calendar_outbox(
        &self,
        account_id: AccountId,
    ) -> StoreResult<Vec<CalendarOutboxMutation>> {
        self.inner.read_pool.with_conn(|conn| {
            let mut stmt = conn.prepare(
                "SELECT id, account_id, idempotency_key, target_entity_kind, target_entity_id,
                        mutation_seq, op_json, status, attempts, next_retry_at_ms,
                        last_error, created_at_ms
                 FROM calendar_outbox
                 WHERE account_id = ?1
                   AND status IN ('queued', 'in_flight', 'retry_backoff', 'paused')
                 ORDER BY mutation_seq ASC",
            )?;
            let rows = stmt
                .query_map([account_id.to_string()], |r| {
                    Ok(row_to_calendar_outbox_mutation(r))
                })?
                .collect::<Result<Vec<_>, _>>()?;
            rows.into_iter().collect()
        })
    }

    pub fn upsert_sender_preference(&self, pref: &SenderPreference) -> StoreResult<()> {
        let pref = pref.clone();
        let key = pref.sender_email_or_domain.trim().to_ascii_lowercase();
        self.inner.writer.transact(move |tx| {
            tx.execute(
                "INSERT INTO sender_preferences (
                    sender_email_or_domain, prefer_original_html, allow_remote_images, updated_at_ms
                 ) VALUES (?1, ?2, ?3, ?4)
                 ON CONFLICT(sender_email_or_domain) DO UPDATE SET
                    prefer_original_html = excluded.prefer_original_html,
                    allow_remote_images = excluded.allow_remote_images,
                    updated_at_ms = excluded.updated_at_ms",
                params![
                    key,
                    i64::from(pref.prefer_original_html),
                    i64::from(pref.allow_remote_images),
                    dt_to_ms(pref.updated_at),
                ],
            )?;
            Ok(((), Vec::new()))
        })
    }

    pub fn update_mail_sync_cursor(
        &self,
        account_id: AccountId,
        cursor: &SyncCursor,
    ) -> StoreResult<()> {
        let cursor_json = serde_json::to_string(cursor)?;
        self.inner.writer.transact(move |tx| {
            tx.execute(
                "UPDATE accounts SET mail_sync_cursor_json = ?2 WHERE id = ?1",
                params![account_id.to_string(), cursor_json],
            )?;
            Ok(((), Vec::new()))
        })
    }

    pub fn find_message_id_by_remote(
        &self,
        account_id: AccountId,
        remote_id: &str,
    ) -> StoreResult<Option<MessageId>> {
        self.inner.read_pool.with_conn(|conn| {
            let raw: Option<String> = conn
                .query_row(
                    "SELECT id FROM messages WHERE account_id = ?1 AND remote_id = ?2",
                    params![account_id.to_string(), remote_id],
                    |r| r.get(0),
                )
                .optional()?;
            raw.map(parse_id).transpose()
        })
    }

    pub fn get_message_thread_id(&self, message_id: MessageId) -> StoreResult<Option<ThreadId>> {
        self.inner.read_pool.with_conn(|conn| {
            let raw: Option<String> = conn
                .query_row(
                    "SELECT thread_id FROM messages WHERE id = ?1",
                    [message_id.to_string()],
                    |r| r.get(0),
                )
                .optional()?;
            raw.map(parse_id).transpose()
        })
    }

    pub fn list_message_collection_ids_by_remote(
        &self,
        account_id: AccountId,
        remote_id: &str,
    ) -> StoreResult<Vec<CollectionId>> {
        self.inner.read_pool.with_conn(|conn| {
            let mut stmt = conn.prepare(
                "SELECT mc.collection_id
                 FROM message_collections mc
                 JOIN messages m ON m.id = mc.message_id
                 WHERE m.account_id = ?1 AND m.remote_id = ?2",
            )?;
            let rows = stmt
                .query_map(params![account_id.to_string(), remote_id], |r| {
                    r.get::<_, String>(0)
                })?
                .collect::<Result<Vec<_>, _>>()?;
            rows.into_iter().map(parse_id).collect()
        })
    }

    /// The ids of these threads on a server that has threads of its own. IMAP servers do not.
    pub fn resolve_thread_remote_ids(&self, thread_ids: &[ThreadId]) -> StoreResult<Vec<String>> {
        self.inner.read_pool.with_conn(|conn| {
            let mut stmt = conn.prepare(
                "SELECT remote_thread_id FROM threads
                 WHERE id = ?1 AND remote_thread_id IS NOT NULL",
            )?;
            let mut remote_ids = Vec::with_capacity(thread_ids.len());
            for thread_id in thread_ids {
                let remote_id: Option<String> = stmt
                    .query_row([thread_id.to_string()], |r| r.get(0))
                    .optional()?;
                remote_ids.extend(remote_id);
            }
            Ok(remote_ids)
        })
    }

    pub fn resolve_collection_remote_ids(
        &self,
        collection_ids: &[CollectionId],
    ) -> StoreResult<Vec<String>> {
        self.inner.read_pool.with_conn(|conn| {
            let mut out = Vec::with_capacity(collection_ids.len());
            for cid in collection_ids {
                let remote: Option<String> = conn
                    .query_row(
                        "SELECT remote_id FROM collections WHERE id = ?1",
                        [cid.to_string()],
                        |r| r.get(0),
                    )
                    .optional()?;
                let rid = remote.ok_or_else(|| StoreError::NotFound {
                    kind: "collection",
                    id: cid.to_string(),
                })?;
                out.push(rid);
            }
            Ok(out)
        })
    }

    pub fn mark_mail_mutation_in_flight(&self, mutation_id: MutationId) -> StoreResult<()> {
        self.inner.writer.transact(move |tx| {
            let updated = tx.execute(
                "UPDATE outbox_mutations SET status = 'in_flight' WHERE id = ?1",
                [mutation_id.to_string()],
            )?;
            if updated == 0 {
                return Err(StoreError::NotFound {
                    kind: "outbox_mutation",
                    id: mutation_id.to_string(),
                });
            }
            Ok(((), Vec::new()))
        })
    }

    /// Commits a mutation: the store follows every copy the receipt names, and the change stops
    /// being pending. Returns the threads it touched.
    pub fn complete_mail_mutation_with_receipt(
        &self,
        mutation_id: MutationId,
        receipt: MutationReceipt,
    ) -> StoreResult<Vec<ThreadId>> {
        let CompletedMutation { threads, deleted } = self
            .inner
            .writer
            .transact(move |tx| complete_mail_mutation_tx(tx, mutation_id, &receipt))?;
        self.delete_message_files(&deleted)?;
        Ok(threads)
    }

    pub fn schedule_mail_mutation_retry(
        &self,
        mutation_id: MutationId,
        attempts: u32,
        next_retry_at: DateTime<Utc>,
        error: impl Into<String>,
    ) -> StoreResult<()> {
        let error = error.into();
        self.inner.writer.transact(move |tx| {
            let updated = tx.execute(
                "UPDATE outbox_mutations
                 SET status = 'retry_backoff', attempts = ?2, next_retry_at_ms = ?3, last_error = ?4
                 WHERE id = ?1",
                params![
                    mutation_id.to_string(),
                    i64::from(attempts),
                    dt_to_ms(next_retry_at),
                    error,
                ],
            )?;
            if updated == 0 {
                return Err(StoreError::NotFound {
                    kind: "outbox_mutation",
                    id: mutation_id.to_string(),
                });
            }
            Ok(((), Vec::new()))
        })
    }

    pub fn rollback_mail_mutation_returning_threads(
        &self,
        mutation_id: MutationId,
        reason: impl Into<String>,
    ) -> StoreResult<Vec<ThreadId>> {
        let reason = reason.into();
        self.inner.writer.transact(move |tx| {
            let dirty = rollback_mail_mutation_tx(tx, mutation_id, reason)?;
            let mut affected = Vec::new();
            for event in &dirty {
                if let DirtyEvent::ThreadsChanged { thread_ids, .. } = event {
                    affected.extend(thread_ids.iter().copied());
                }
            }
            Ok((affected, dirty))
        })
    }

    pub fn coalesce_pending_mail_mutations(&self, account_id: AccountId) -> StoreResult<usize> {
        self.inner.writer.transact(move |tx| {
            let removed = coalesce_pending_mail_outbox_tx(tx, account_id)?;
            Ok((removed, Vec::new()))
        })
    }

    pub fn record_contact_interaction(
        &self,
        email: &str,
        display_name: &str,
        is_sent: bool,
        at: DateTime<Utc>,
    ) -> StoreResult<()> {
        let email = email.to_string();
        let display_name = display_name.to_string();
        let at_ms = dt_to_ms(at);
        self.inner.writer.transact(move |tx| {
            record_contact_interaction_tx(tx, &email, &display_name, is_sent, at_ms)?;
            Ok(((), Vec::new()))
        })
    }

    pub fn merge_threads(
        &self,
        account_id: AccountId,
        primary_tid: ThreadId,
        secondary_tids: Vec<ThreadId>,
    ) -> StoreResult<()> {
        self.inner.writer.transact(move |tx| {
            merge_threads_tx(tx, account_id, primary_tid, &secondary_tids)?;
            Ok((
                (),
                vec![DirtyEvent::ThreadsChanged {
                    account_id,
                    thread_ids: vec![primary_tid],
                }],
            ))
        })
    }

    /// Makes the stored folders match what the server lists. Folders that are gone there go here.
    pub fn sync_collections(
        &self,
        account_id: AccountId,
        listed: Vec<RemoteCollection>,
    ) -> StoreResult<Vec<Collection>> {
        self.inner.writer.transact(move |tx| {
            let names: BTreeSet<String> = listed.iter().map(|c| c.remote_id.clone()).collect();
            let mut dirty = vec![DirtyEvent::CollectionsChanged { account_id }];
            for remote in listed {
                upsert_collection_tx(tx, &new_collection(account_id, remote))?;
            }
            let threads = remove_missing_collections_tx(tx, account_id, &names, Utc::now())?;
            for thread_id in &threads {
                refresh_thread_tx(tx, *thread_id)?;
            }
            if !threads.is_empty() {
                dirty.push(DirtyEvent::ThreadsChanged {
                    account_id,
                    thread_ids: threads.into_iter().collect(),
                });
            }
            Ok(((), dirty))
        })?;
        self.list_collections(account_id)
    }

    /// Deletes messages the server has not had for a week, with their files.
    pub fn purge_expired_soft_orphans(&self, now: DateTime<Utc>) -> StoreResult<usize> {
        let deleted = self
            .inner
            .writer
            .transact(move |tx| Ok((purge_expired_soft_orphans_tx(tx, now)?, Vec::new())))?;
        self.delete_message_files(&deleted)?;
        Ok(deleted.len())
    }

    fn delete_message_files(&self, deleted: &[DeletedMessage]) -> StoreResult<()> {
        let mut first_err: Option<StoreError> = None;
        let mut record = |res: StoreResult<()>| {
            if let Err(err) = res {
                first_err.get_or_insert(err);
            }
        };
        for message in deleted {
            if let Some(relpath) = &message.raw_eml_relpath {
                record(self.delete_unreferenced_raw_eml(relpath).map(|_| ()));
            }
            if let Some(relpath) = &message.rendered_relpath {
                record(self.blobs().delete_blob(relpath));
            }
            for relpath in &message.attachment_relpaths {
                record(self.delete_unreferenced_attachment(relpath));
            }
        }
        match first_err {
            Some(err) => Err(err),
            None => Ok(()),
        }
    }

    /// The ids of every server copy of these messages.
    pub fn resolve_message_remote_ids(
        &self,
        message_ids: &[MessageId],
    ) -> StoreResult<Vec<String>> {
        self.inner
            .read_pool
            .with_conn(|conn| remote_ids_of_messages(conn, message_ids))
    }

    pub fn resolve_draft_remote_id(
        &self,
        draft_message_id: MessageId,
    ) -> StoreResult<Option<String>> {
        self.inner
            .read_pool
            .with_conn(|conn| remote_draft_id(conn, draft_message_id))
    }

    pub fn known_remote_message_ids(
        &self,
        account_id: AccountId,
        remote_ids: &[String],
    ) -> StoreResult<HashSet<String>> {
        if remote_ids.is_empty() {
            return Ok(HashSet::new());
        }
        self.inner.read_pool.with_conn(|conn| {
            let aid = account_id.to_string();
            let mut stmt = conn.prepare_cached(
                "SELECT 1 FROM messages WHERE account_id = ?1 AND remote_id = ?2",
            )?;
            let mut known = HashSet::new();
            for remote_id in remote_ids {
                if stmt
                    .query_row(params![&aid, remote_id], |_| Ok(()))
                    .optional()?
                    .is_some()
                {
                    known.insert(remote_id.clone());
                }
            }
            Ok(known)
        })
    }
}

pub(crate) fn new_collection(account_id: AccountId, remote: RemoteCollection) -> Collection {
    Collection {
        id: CollectionId::new_v7(),
        account_id,
        remote_id: remote.remote_id,
        display_name: remote.display_name,
        kind: remote.kind,
        system_role: remote.system_role,
        unread_threads: 0,
        total_threads: 0,
        imap_uid_validity: None,
        imap_uid_next: None,
        imap_highest_modseq: None,
        imap_min_synced_uid: None,
        path: remote.path,
    }
}

fn is_direct_sole_to_addressee(account_email_lower: &str, to: &[EmailAddress]) -> bool {
    if account_email_lower.is_empty() || to.len() != 1 {
        return false;
    }
    to[0].normalized_email() == account_email_lower
}

pub(crate) fn upsert_collection_tx(tx: &Transaction<'_>, col: &Collection) -> StoreResult<()> {
    tx.execute(
        "INSERT INTO collections (
            id, account_id, remote_id, display_name, kind, system_role,
            unread_threads, total_threads, imap_uid_validity, imap_uid_next,
            imap_highest_modseq, imap_min_synced_uid, path_json
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)
         ON CONFLICT(account_id, remote_id) DO UPDATE SET
            display_name = excluded.display_name,
            kind = excluded.kind,
            system_role = excluded.system_role,
            unread_threads = excluded.unread_threads,
            total_threads = excluded.total_threads,
            imap_uid_validity = COALESCE(excluded.imap_uid_validity, collections.imap_uid_validity),
            imap_uid_next = COALESCE(excluded.imap_uid_next, collections.imap_uid_next),
            imap_highest_modseq =
                COALESCE(excluded.imap_highest_modseq, collections.imap_highest_modseq),
            imap_min_synced_uid =
                COALESCE(excluded.imap_min_synced_uid, collections.imap_min_synced_uid),
            path_json = excluded.path_json",
        params![
            col.id.to_string(),
            col.account_id.to_string(),
            col.remote_id,
            col.display_name,
            col.kind.as_str(),
            col.system_role.map(|r| r.as_str()),
            i64::from(col.unread_threads),
            i64::from(col.total_threads),
            col.imap_uid_validity.map(i64::from),
            col.imap_uid_next.map(i64::from),
            col.imap_highest_modseq.and_then(|v| i64::try_from(v).ok()),
            col.imap_min_synced_uid.map(i64::from),
            serde_json::to_string(&col.path)?,
        ],
    )?;
    Ok(())
}

/// Whether an incoming message says more than the stored one: its body, refreshed attachments or
/// invites on a full fetch, or a draft edited on another device. An edit made here that is still
/// in the outbox wins over a remote draft.
fn takes_new_content_tx(
    tx: &Transaction<'_>,
    known: &IdentifiedMessage,
    item: &IngestMessage,
) -> StoreResult<bool> {
    let incoming = &item.message;
    if incoming.body_cache_state.as_i64() > known.body_cache_state.as_i64() {
        return Ok(true);
    }
    if incoming.body_cache_state != BodyCacheState::BodyCached {
        return Ok(false);
    }
    if incoming.is_draft {
        return Ok(tx.query_row(
            "SELECT NOT EXISTS(
                SELECT 1 FROM outbox_mutations
                WHERE target_entity_kind = 'draft' AND target_entity_id = ?1
                  AND status != 'failed_permanent'
             )",
            [known.message_id.to_string()],
            |r| r.get(0),
        )?);
    }
    Ok(!item.attachments.is_empty() || !item.invite_links.is_empty())
}

fn message_at_copies_tx(
    tx: &Transaction<'_>,
    copies: &[(CollectionId, Option<u32>)],
) -> StoreResult<Option<IdentifiedMessage>> {
    for (collection_id, uid) in copies {
        let Some(uid) = uid else {
            continue;
        };
        let row: Option<(String, String, i64)> = tx
            .query_row(
                "SELECT m.id, m.thread_id, m.body_cache_state FROM message_copies copy
                 JOIN messages m ON m.id = copy.message_id
                 WHERE copy.collection_id = ?1 AND copy.imap_uid = ?2",
                params![collection_id.to_string(), i64::from(*uid)],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?;
        if let Some((message_id, thread_id, cache_state)) = row {
            return Ok(Some(IdentifiedMessage {
                message_id: parse_id(message_id)?,
                thread_id: parse_id(thread_id)?,
                body_cache_state: BodyCacheState::try_from(cache_state)?,
            }));
        }
    }
    Ok(None)
}

fn adopt_stored_identity_tx(
    tx: &Transaction<'_>,
    known: &IdentifiedMessage,
    incoming: &mut Message,
) -> StoreResult<()> {
    let key = known.message_id.to_string();
    let (remote_id, is_unread, is_starred) = tx.query_row(
        "SELECT remote_id, is_unread, is_starred FROM messages WHERE id = ?1",
        [&key],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    )?;
    incoming.id = known.message_id;
    incoming.remote_id = remote_id;
    if has_copies_tx(tx, &key)? {
        incoming.is_unread = is_unread;
        incoming.is_starred = is_starred;
    }
    Ok(())
}

fn change_copy_flags_tx(
    tx: &Transaction<'_>,
    change: &CopyFlagChange,
) -> StoreResult<Option<ThreadId>> {
    let copy = params![change.collection_id.to_string(), i64::from(change.uid)];
    let row: Option<(String, bool, bool)> = tx
        .query_row(
            "SELECT message_id, is_unread, is_starred FROM message_copies
             WHERE collection_id = ?1 AND imap_uid = ?2",
            copy,
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;
    let Some((message_id, was_unread, was_starred)) = row else {
        return Ok(None);
    };
    let CopyFlags {
        is_unread,
        is_starred,
    } = change.flags;
    tx.execute(
        "UPDATE message_copies SET is_unread = ?3, is_starred = ?4
         WHERE collection_id = ?1 AND imap_uid = ?2",
        params![
            change.collection_id.to_string(),
            i64::from(change.uid),
            i64::from(is_unread),
            i64::from(is_starred),
        ],
    )?;
    if is_unread != was_unread {
        tx.execute(
            "UPDATE messages SET is_unread = ?2 WHERE id = ?1",
            params![message_id, i64::from(is_unread)],
        )?;
    }
    if is_starred != was_starred {
        tx.execute(
            "UPDATE messages SET is_starred = ?2 WHERE id = ?1",
            params![message_id, i64::from(is_starred)],
        )?;
    }
    thread_of_message_tx(tx, &message_id)
}

fn find_message_by_remote_id_tx(
    tx: &Transaction<'_>,
    account_id: AccountId,
    remote_id: &str,
) -> StoreResult<Option<IdentifiedMessage>> {
    let row: Option<(String, String, i64)> = tx
        .query_row(
            "SELECT id, thread_id, body_cache_state
             FROM messages
             WHERE account_id = ?1 AND remote_id = ?2",
            params![account_id.to_string(), remote_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;
    row.map(|(message_id, thread_id, cache_state)| {
        Ok(IdentifiedMessage {
            message_id: parse_id(message_id)?,
            thread_id: parse_id(thread_id)?,
            body_cache_state: BodyCacheState::try_from(cache_state)?,
        })
    })
    .transpose()
}

fn stored_remote_is_server_assigned_tx(
    tx: &Transaction<'_>,
    message_id: MessageId,
) -> StoreResult<bool> {
    let remote_id: Option<String> = tx
        .query_row(
            "SELECT remote_id FROM messages WHERE id = ?1",
            [message_id.to_string()],
            |r| r.get(0),
        )
        .optional()?;
    Ok(remote_id.is_some_and(|id| is_server_assigned(&id)))
}

fn has_conflicting_uid_in_same_folder_tx(
    tx: &Transaction<'_>,
    known_message_id: MessageId,
    incoming_fingerprint: &str,
    collection_ids: &[(CollectionId, Option<u32>)],
) -> StoreResult<bool> {
    let mid_str = known_message_id.to_string();
    let stored_fp: Option<String> = tx
        .query_row(
            "SELECT header_fingerprint FROM messages WHERE id = ?1",
            [&mid_str],
            |r| r.get(0),
        )
        .optional()?;
    if stored_fp.as_deref() == Some(incoming_fingerprint) {
        return Ok(false);
    }
    for (col_id, uid) in collection_ids {
        let Some(incoming_uid) = uid else {
            continue;
        };
        let has_other_uid: bool = tx.query_row(
            "SELECT EXISTS(
                 SELECT 1 FROM message_copies
                 WHERE message_id = ?1 AND collection_id = ?2 AND imap_uid != ?3
             )",
            params![&mid_str, col_id.to_string(), i64::from(*incoming_uid)],
            |r| r.get(0),
        )?;
        if has_other_uid {
            return Ok(true);
        }
    }
    Ok(false)
}

fn change_remote_flags_tx(
    tx: &Transaction<'_>,
    account_id: AccountId,
    change: &RemoteFlagChange,
) -> StoreResult<Option<ThreadId>> {
    let row: Option<(String, String)> = tx
        .query_row(
            "SELECT id, thread_id FROM messages WHERE account_id = ?1 AND remote_id = ?2",
            params![account_id.to_string(), change.remote_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    let Some((message_id, thread_id)) = row else {
        return Ok(None);
    };
    if let Some(is_unread) = change.is_unread {
        tx.execute(
            "UPDATE messages SET is_unread = ?2 WHERE id = ?1",
            params![&message_id, i64::from(is_unread)],
        )?;
    }
    if let Some(is_starred) = change.is_starred {
        tx.execute(
            "UPDATE messages SET is_starred = ?2 WHERE id = ?1",
            params![&message_id, i64::from(is_starred)],
        )?;
    }
    Ok(Some(parse_id(thread_id)?))
}

fn extract_google_caldav_calendar_id(remote_href: &str) -> Option<String> {
    let lower = remote_href.to_ascii_lowercase();
    let marker = "/caldav/v2/";
    let idx = lower.find(marker)?;
    let rest = &remote_href[idx + marker.len()..];
    let segment = rest.split('/').next()?;
    if segment.is_empty() || segment.eq_ignore_ascii_case("user") {
        return None;
    }
    let decoded = percent_decode_segment(segment)?;
    (!decoded.trim().is_empty()).then_some(decoded)
}

fn percent_decode_segment(input: &str) -> Option<String> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hi = (bytes[i + 1] as char).to_digit(16)?;
            let lo = (bytes[i + 2] as char).to_digit(16)?;
            out.push(((hi << 4) | lo) as u8);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

fn upsert_message_tx(
    tx: &Transaction<'_>,
    thread_id: ThreadId,
    msg: &Message,
) -> StoreResult<(i64, MessageId)> {
    let account_str = msg.account_id.to_string();
    let msg_id_str = msg.id.to_string();
    let thread_str = thread_id.to_string();
    let references_json = serde_json::to_string(&msg.references)?;
    let from_json = serde_json::to_string(&msg.from)?;
    let to_json = serde_json::to_string(&msg.to)?;
    let cc_json = serde_json::to_string(&msg.cc)?;
    let bcc_json = serde_json::to_string(&msg.bcc)?;
    let reply_to_json = serde_json::to_string(&msg.reply_to)?;

    let existing_id: Option<String> = match tx
        .query_row(
            "SELECT id FROM messages WHERE account_id = ?1 AND remote_id = ?2",
            params![&account_str, &msg.remote_id],
            |r| r.get(0),
        )
        .optional()?
    {
        Some(id) => Some(id),
        None => tx
            .query_row(
                "SELECT id FROM messages WHERE id = ?1 AND account_id = ?2",
                params![&msg_id_str, &account_str],
                |r| r.get(0),
            )
            .optional()?,
    };

    if let Some(target_id) = existing_id {
        let (rowid, id_str): (i64, String) = tx.query_row(
            "UPDATE messages SET
                thread_id = ?2,
                remote_id = ?3,
                rfc_message_id = COALESCE(?4, rfc_message_id),
                header_fingerprint = ?5,
                orphaned_at_ms = ?6,
                in_reply_to = COALESCE(?7, in_reply_to),
                references_json = CASE
                    WHEN ?8 != '[]' THEN ?8
                    ELSE references_json
                END,
                from_addr_json = ?9,
                to_addrs_json = ?10,
                cc_addrs_json = ?11,
                bcc_addrs_json = ?12,
                reply_to_json = ?13,
                subject = ?14,
                novel_snippet = CASE
                    WHEN ?23 >= body_cache_state AND ?15 != '' THEN ?15
                    WHEN novel_snippet = '' AND ?15 != '' THEN ?15
                    ELSE novel_snippet
                END,
                plain_search_text = CASE
                    WHEN ?23 >= body_cache_state AND ?16 != '' THEN ?16
                    WHEN plain_search_text = '' AND ?16 != '' THEN ?16
                    ELSE plain_search_text
                END,
                sent_at_ms = ?17,
                received_at_ms = ?18,
                is_unread = ?19,
                is_starred = ?20,
                is_draft = ?21,
                is_optimistic_send = ?22,
                body_cache_state = MAX(body_cache_state, ?23),
                sanitized_html_relpath = COALESCE(?24, sanitized_html_relpath),
                quoted_html_relpath = COALESCE(?25, quoted_html_relpath),
                raw_eml_relpath = COALESCE(?26, raw_eml_relpath)
             WHERE id = ?1
             RETURNING rowid, id",
            params![
                target_id,
                thread_str,
                msg.remote_id,
                msg.rfc_message_id,
                msg.header_fingerprint,
                msg.orphaned_at.map(dt_to_ms),
                msg.in_reply_to,
                references_json,
                from_json,
                to_json,
                cc_json,
                bcc_json,
                reply_to_json,
                msg.subject,
                msg.novel_snippet,
                msg.plain_search_text,
                dt_to_ms(msg.sent_at),
                dt_to_ms(msg.received_at),
                i64::from(msg.is_unread),
                i64::from(msg.is_starred),
                i64::from(msg.is_draft),
                i64::from(msg.is_optimistic_send),
                msg.body_cache_state.as_i64(),
                msg.sanitized_html_relpath,
                msg.quoted_html_relpath,
                msg.raw_eml_relpath,
            ],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        return Ok((rowid, parse_id(id_str)?));
    }

    let (rowid, id_str): (i64, String) = tx.query_row(
        "INSERT INTO messages (
            id, thread_id, account_id, remote_id, rfc_message_id, header_fingerprint,
            orphaned_at_ms, in_reply_to, references_json, from_addr_json, to_addrs_json,
            cc_addrs_json, bcc_addrs_json, reply_to_json, subject, novel_snippet,
            plain_search_text, sent_at_ms, received_at_ms, is_unread, is_starred,
            is_draft, is_optimistic_send, body_cache_state, sanitized_html_relpath,
            quoted_html_relpath, raw_eml_relpath
         ) VALUES (
            ?1, ?2, ?3, ?4, ?5, ?6,
            ?7, ?8, ?9, ?10, ?11,
            ?12, ?13, ?14, ?15, ?16,
            ?17, ?18, ?19, ?20, ?21,
            ?22, ?23, ?24, ?25,
            ?26, ?27
         )
         RETURNING rowid, id",
        params![
            msg_id_str,
            thread_str,
            account_str,
            msg.remote_id,
            msg.rfc_message_id,
            msg.header_fingerprint,
            msg.orphaned_at.map(dt_to_ms),
            msg.in_reply_to,
            references_json,
            from_json,
            to_json,
            cc_json,
            bcc_json,
            reply_to_json,
            msg.subject,
            msg.novel_snippet,
            msg.plain_search_text,
            dt_to_ms(msg.sent_at),
            dt_to_ms(msg.received_at),
            i64::from(msg.is_unread),
            i64::from(msg.is_starred),
            i64::from(msg.is_draft),
            i64::from(msg.is_optimistic_send),
            msg.body_cache_state.as_i64(),
            msg.sanitized_html_relpath,
            msg.quoted_html_relpath,
            msg.raw_eml_relpath,
        ],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    Ok((rowid, parse_id(id_str)?))
}

struct MessageAggregateRow {
    is_unread: bool,
    is_starred: bool,
    is_draft: bool,
    is_optimistic_send: bool,
    sent_at_ms: i64,
    subject: String,
    novel_snippet: String,
    from: Vec<EmailAddress>,
    to: Vec<EmailAddress>,
    roles: HashSet<String>,
    is_in_custom_folder: bool,
}

/// Where a message counts for triage.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Placement {
    Inbox,
    Filed,
    Trash,
    Spam,
    /// The user's own sent copy or draft. It does not make a conversation Done.
    OwnCopy,
}

impl MessageAggregateRow {
    fn placement(&self) -> Placement {
        let has = |role: SystemRole| self.roles.contains(role.as_str());
        if has(SystemRole::Inbox) {
            Placement::Inbox
        } else if has(SystemRole::Archive) || self.is_in_custom_folder {
            Placement::Filed
        } else if has(SystemRole::Trash) {
            Placement::Trash
        } else if has(SystemRole::Spam) {
            Placement::Spam
        } else if has(SystemRole::Sent) || has(SystemRole::Drafts) || self.is_optimistic_send {
            Placement::OwnCopy
        } else {
            Placement::Filed
        }
    }
}

pub(crate) fn recompute_thread_aggregates_tx(
    tx: &Transaction<'_>,
    thread_id: ThreadId,
) -> StoreResult<usize> {
    let tid = thread_id.to_string();
    let mut messages: BTreeMap<String, MessageAggregateRow> = BTreeMap::new();
    let mut ordered_ids: Vec<String> = Vec::new();

    {
        let mut stmt = tx.prepare(
            "SELECT m.id, m.is_unread, m.is_starred, m.is_draft, m.sent_at_ms,
                    m.subject, m.novel_snippet, m.from_addr_json, m.to_addrs_json,
                    c.system_role, c.id IS NOT NULL, m.is_optimistic_send
             FROM messages m
             LEFT JOIN message_collections mc ON mc.message_id = m.id
             LEFT JOIN collections c ON c.id = mc.collection_id
             WHERE m.thread_id = ?1 AND m.orphaned_at_ms IS NULL
             ORDER BY m.sent_at_ms ASC, m.id ASC",
        )?;
        let mut rows = stmt.query([&tid])?;
        while let Some(r) = rows.next()? {
            let mid: String = r.get(0)?;
            if !messages.contains_key(&mid) {
                ordered_ids.push(mid.clone());
                messages.insert(
                    mid.clone(),
                    MessageAggregateRow {
                        is_unread: r.get(1)?,
                        is_starred: r.get(2)?,
                        is_draft: r.get(3)?,
                        is_optimistic_send: r.get(11)?,
                        sent_at_ms: r.get(4)?,
                        subject: r.get(5)?,
                        novel_snippet: r.get(6)?,
                        from: parse_json(&r.get::<_, String>(7)?).unwrap_or_default(),
                        to: parse_json(&r.get::<_, String>(8)?).unwrap_or_default(),
                        roles: HashSet::new(),
                        is_in_custom_folder: false,
                    },
                );
            }
            let role: Option<String> = r.get(9)?;
            let is_in_folder: bool = r.get(10)?;
            if let Some(entry) = messages.get_mut(&mid) {
                match role {
                    Some(role) => {
                        entry.roles.insert(role);
                    }
                    None => entry.is_in_custom_folder |= is_in_folder,
                }
            }
        }
    }

    if ordered_ids.is_empty() {
        let has_soft_orphans: i64 = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM messages WHERE thread_id = ?1 AND orphaned_at_ms IS NOT NULL)",
            [&tid],
            |r| r.get(0),
        )?;
        if has_soft_orphans != 0 {
            tx.execute(
                "UPDATE threads SET
                    message_count = 0,
                    unread_count = 0,
                    in_inbox = 0,
                    is_done_archived = 0,
                    in_trash_only = 0
                 WHERE id = ?1",
                [&tid],
            )?;
        } else {
            tx.execute("DELETE FROM threads WHERE id = ?1", [&tid])?;
        }
        return Ok(0);
    }

    let snoozed_until_ms: Option<i64> = tx
        .query_row(
            "SELECT wake_at_ms FROM snooze_entries WHERE thread_id = ?1 AND state = 'scheduled'",
            [&tid],
            |r| r.get(0),
        )
        .optional()?;

    let mut message_count = 0i64;
    let mut unread_count = 0i64;
    let mut is_starred = false;
    let mut placements: Vec<Placement> = Vec::new();
    let mut last_message_at_ms = i64::MIN;
    let mut latest_snippet = String::new();
    let mut latest_subject = String::new();
    let mut participants: Vec<EmailAddress> = Vec::new();
    let mut seen_emails: HashSet<String> = HashSet::new();

    for mid in &ordered_ids {
        let m = &messages[mid];
        message_count += 1;
        if m.is_unread {
            unread_count += 1;
        }
        if m.is_starred {
            is_starred = true;
        }
        if m.sent_at_ms >= last_message_at_ms {
            last_message_at_ms = m.sent_at_ms;
            latest_snippet = m.novel_snippet.clone();
            if !m.subject.is_empty() {
                latest_subject = m.subject.clone();
            }
        }
        let addrs = if !m.from.is_empty() { &m.from } else { &m.to };
        for addr in addrs {
            let key = addr.normalized_email();
            if seen_emails.insert(key) {
                participants.push(addr.clone());
            }
        }
        let placement = m.placement();
        if !m.is_draft || matches!(placement, Placement::Trash | Placement::Spam) {
            placements.push(placement);
        }
    }

    let is_snoozed = snoozed_until_ms.is_some();
    let has_inbox = placements.contains(&Placement::Inbox);
    let has_filed = placements.contains(&Placement::Filed);
    let in_inbox = i64::from(has_inbox && !is_snoozed);
    let in_trash_only =
        i64::from(placements.contains(&Placement::Trash) && !has_inbox && !has_filed);
    let is_done_archived = i64::from(has_filed && !has_inbox && !is_snoozed);

    let has_attachments: i64 = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM attachments WHERE thread_id = ?1 AND is_inline = 0)",
        [&tid],
        |r| r.get(0),
    )?;
    let has_calendar_invite: i64 = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM invite_links WHERE thread_id = ?1)",
        [&tid],
        |r| r.get(0),
    )?;
    let invite_rsvp_status = known_rsvp_of_thread(tx, &tid)?;

    let participants_json = serde_json::to_string(&participants)?;
    let normalized_subject = normalize_subject(&latest_subject);

    tx.execute(
        "UPDATE threads SET
            subject = ?2,
            normalized_subject = ?3,
            snippet = ?4,
            participants_json = ?5,
            message_count = ?6,
            unread_count = ?7,
            in_inbox = ?8,
            is_done_archived = ?9,
            in_trash_only = ?10,
            is_starred = ?11,
            has_attachments = ?12,
            has_calendar_invite = ?13,
            invite_rsvp_status = COALESCE(?14, invite_rsvp_status),
            snoozed_until_ms = ?15,
            last_message_at_ms = ?16
         WHERE id = ?1",
        params![
            tid,
            latest_subject,
            normalized_subject,
            latest_snippet,
            participants_json,
            message_count,
            unread_count,
            in_inbox,
            is_done_archived,
            in_trash_only,
            i64::from(is_starred),
            has_attachments,
            has_calendar_invite,
            invite_rsvp_status,
            snoozed_until_ms,
            last_message_at_ms,
        ],
    )?;

    Ok(ordered_ids.len())
}

fn upsert_calendar_tx(tx: &Transaction<'_>, cal: &Calendar) -> StoreResult<()> {
    tx.execute(
        "INSERT INTO calendars (
            id, account_id, remote_id_or_href, display_name, color_hex,
            timezone_iana, is_primary, is_writable, is_visible, sync_token_or_ctag
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
         ON CONFLICT(account_id, remote_id_or_href) DO UPDATE SET
            display_name = excluded.display_name,
            color_hex = excluded.color_hex,
            timezone_iana = excluded.timezone_iana,
            is_primary = excluded.is_primary,
            is_writable = excluded.is_writable,
            is_visible = excluded.is_visible,
            sync_token_or_ctag = COALESCE(excluded.sync_token_or_ctag, calendars.sync_token_or_ctag)",
        params![
            cal.id.to_string(),
            cal.account_id.to_string(),
            cal.remote_id_or_href,
            cal.display_name,
            i64::from(cal.color_hex),
            cal.timezone_iana,
            i64::from(cal.is_primary),
            i64::from(cal.is_writable),
            i64::from(cal.is_visible),
            cal.sync_token_or_ctag,
        ],
    )?;
    Ok(())
}

fn upsert_calendar_event_tx(tx: &Transaction<'_>, ev: &CalendarEvent) -> StoreResult<EventId> {
    let cal_id = ev.calendar_id.to_string();
    let rec_ms = ev.recurrence_id_utc.map(dt_to_ms);

    let existing_id: Option<String> = match rec_ms {
        None => tx
            .query_row(
                "SELECT id FROM calendar_events
                 WHERE calendar_id = ?1 AND ical_uid = ?2 AND recurrence_id_ms IS NULL",
                params![cal_id, ev.ical_uid],
                |r| r.get(0),
            )
            .optional()?,
        Some(ms) => tx
            .query_row(
                "SELECT id FROM calendar_events
                 WHERE calendar_id = ?1 AND ical_uid = ?2 AND recurrence_id_ms = ?3",
                params![cal_id, ev.ical_uid, ms],
                |r| r.get(0),
            )
            .optional()?,
    };

    let target_id = match existing_id {
        Some(id_str) => parse_id(id_str)?,
        None => ev.id,
    };

    let rdates_ms: Vec<i64> = ev.rdates_utc.iter().copied().map(dt_to_ms).collect();
    let exdates_ms: Vec<i64> = ev.exdates_utc.iter().copied().map(dt_to_ms).collect();
    let organizer_email = ev.organizer.as_ref().map(|o| o.email.as_str());
    let organizer_name = ev.organizer.as_ref().and_then(|o| o.name.as_deref());

    tx.execute(
        "INSERT INTO calendar_events (
            id, calendar_id, account_id, remote_id_or_href, remote_etag, ical_uid,
            recurrence_id_ms, sequence, summary, description, location, conference_url,
            start_ms, end_ms, timezone_iana, is_all_day, all_day_start_date,
            all_day_end_date, rrule_text, rdates_json, exdates_json, status,
            organizer_email, organizer_name, organizer_dtstamp_ms, self_rsvp_status,
            raw_ics_relpath
         ) VALUES (
            ?1, ?2, ?3, ?4, ?5, ?6,
            ?7, ?8, ?9, ?10, ?11, ?12,
            ?13, ?14, ?15, ?16, ?17,
            ?18, ?19, ?20, ?21, ?22,
            ?23, ?24, ?25, ?26, ?27
         )
         ON CONFLICT(id) DO UPDATE SET
            remote_id_or_href = excluded.remote_id_or_href,
            remote_etag = excluded.remote_etag,
            sequence = excluded.sequence,
            summary = excluded.summary,
            description = excluded.description,
            location = excluded.location,
            conference_url = excluded.conference_url,
            start_ms = excluded.start_ms,
            end_ms = excluded.end_ms,
            timezone_iana = excluded.timezone_iana,
            is_all_day = excluded.is_all_day,
            all_day_start_date = excluded.all_day_start_date,
            all_day_end_date = excluded.all_day_end_date,
            rrule_text = excluded.rrule_text,
            rdates_json = excluded.rdates_json,
            exdates_json = excluded.exdates_json,
            status = excluded.status,
            organizer_email = excluded.organizer_email,
            organizer_name = excluded.organizer_name,
            organizer_dtstamp_ms = excluded.organizer_dtstamp_ms,
            self_rsvp_status = excluded.self_rsvp_status,
            raw_ics_relpath = COALESCE(excluded.raw_ics_relpath, calendar_events.raw_ics_relpath)",
        params![
            target_id.to_string(),
            cal_id,
            ev.account_id.to_string(),
            ev.remote_id_or_href,
            ev.remote_etag,
            ev.ical_uid,
            rec_ms,
            i64::from(ev.sequence),
            ev.summary,
            ev.description,
            ev.location,
            ev.conference_url,
            dt_to_ms(ev.start_utc),
            dt_to_ms(ev.end_utc),
            ev.timezone_iana,
            i64::from(ev.is_all_day),
            format_naive_date_opt(ev.all_day_start_date),
            format_naive_date_opt(ev.all_day_end_date),
            ev.rrule,
            serde_json::to_string(&rdates_ms)?,
            serde_json::to_string(&exdates_ms)?,
            ev.status.as_str(),
            organizer_email,
            organizer_name,
            ev.organizer_dtstamp_utc.map(dt_to_ms),
            ev.self_rsvp.map(|r| r.as_str()),
            ev.raw_ics_relpath,
        ],
    )?;

    Ok(target_id)
}
