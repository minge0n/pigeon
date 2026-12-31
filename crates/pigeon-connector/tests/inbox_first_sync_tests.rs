mod support;

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use chrono::Utc;
use pigeon_connector::PimStoreMailAdapter;
use pigeon_connector::coordinator::{
    AccountCoordinator, CoordinatorConfig, CoordinatorConnection, PowerFocusState,
    sync_all_accounts,
};
use pigeon_connector::driver::{
    AccountSyncDriver, ConnectorError, DeltaApplyReport, MailStorePort, PortError, PullOutcome,
    PullScope, RealtimeWakeReason, RemoteAttachmentPayload, RemoteAttachmentRef, RemoteMutation,
    RemoteSearchQuery, SyncContext,
};
use pigeon_connector::google_api::{GmailApiConfig, GmailApiDriver, GoogleHttpConfig};
use pigeon_connector::google_cal_oauth::BearerTokenProvider;
use pigeon_connector::imap_smtp::ImapSmtpConnector;
use pigeon_connector::microsoft_graph::{MicrosoftGraphMailConfig, MicrosoftGraphMailDriver};
use pigeon_core::model::{
    Account, AccountId, AccountIdentity, AccountSettings, BackfillOutcome, BackfillRequest,
    BodyCacheState, CalendarCapabilities, Collection, DirtyEvent, HydratedPayload, HydrationMode,
    InboxFilterMode, MessageId, MutationId, MutationReceipt, OutboxMutation, ProviderCapabilities,
    ProviderKind, RemoteCollection, RemoteMessageRef, SyncCursor, SyncDeltaItem, SyncState,
    SystemRole, ThreadId,
};
use pigeon_store::{
    CopyFlags, FolderScope, MessageIdentity, MutationTargetMessage, PimStore, ThreadListQuery,
};
use serde_json::json;
use support::imap_server::{MailServer, ServerOptions, SyncSupport};
use support::{Client, auth, eventually, imap_config, mail, open_store_in, quiet_config};
use tempfile::TempDir;
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;
use wiremock::matchers::{method, path, path_regex};
use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};
use zeroize::Zeroizing;

struct StaticToken(String);

#[async_trait]
impl BearerTokenProvider for StaticToken {
    async fn bearer_token(&self) -> Result<Zeroizing<String>, ConnectorError> {
        Ok(Zeroizing::new(self.0.clone()))
    }

    async fn invalidate_and_refresh(&self) -> Result<Zeroizing<String>, ConnectorError> {
        Ok(Zeroizing::new(self.0.clone()))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum TracePhase {
    Phase1Start(&'static str),
    Phase1End(&'static str),
    Phase2Start(&'static str),
    Phase2End(&'static str),
    RemoteCall(&'static str, String),
}

struct SyncTracker {
    events: Mutex<Vec<TracePhase>>,
    backfill_calls: Mutex<BTreeMap<&'static str, usize>>,
    active_phase2: AtomicUsize,
    max_concurrent_phase2: AtomicUsize,
    phase2_gate_armed: AtomicBool,
    phase2_entered: Notify,
    phase2_release: Notify,
}

impl SyncTracker {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            events: Mutex::new(Vec::new()),
            backfill_calls: Mutex::new(BTreeMap::new()),
            active_phase2: AtomicUsize::new(0),
            max_concurrent_phase2: AtomicUsize::new(0),
            phase2_gate_armed: AtomicBool::new(false),
            phase2_entered: Notify::new(),
            phase2_release: Notify::new(),
        })
    }

    fn record(&self, event: TracePhase) {
        self.events.lock().expect("trace lock").push(event);
    }

    fn record_backfill(&self, label: &'static str) {
        let mut calls = self.backfill_calls.lock().expect("backfill lock");
        *calls.entry(label).or_insert(0) += 1;
    }

    fn backfill_calls(&self, label: &str) -> usize {
        self.backfill_calls
            .lock()
            .expect("backfill lock")
            .get(label)
            .copied()
            .unwrap_or(0)
    }

    fn snapshot(&self) -> Vec<TracePhase> {
        self.events.lock().expect("trace lock").clone()
    }

    fn clear(&self) {
        self.events.lock().expect("trace lock").clear();
        self.backfill_calls.lock().expect("backfill lock").clear();
        self.active_phase2.store(0, Ordering::SeqCst);
        self.max_concurrent_phase2.store(0, Ordering::SeqCst);
    }
}

struct ManualPush {
    notify: Notify,
    listening: AtomicBool,
}

impl ManualPush {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            notify: Notify::new(),
            listening: AtomicBool::new(false),
        })
    }

    fn trigger(&self) {
        self.notify.notify_one();
    }

    async fn wait_until_listening(&self) {
        tokio::time::timeout(Duration::from_secs(10), async {
            while !self.listening.load(Ordering::SeqCst) {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("driver should start listening for pushed changes");
    }
}

struct ObservingDriver<D> {
    label: &'static str,
    inner: D,
    tracker: Arc<SyncTracker>,
    phase1_delay: Duration,
    phase2_delay: Duration,
    backfill_delay: Duration,
    phase1_fault: Option<ConnectorError>,
    mutation_faults: VecDeque<ConnectorError>,
    push_faults: VecDeque<ConnectorError>,
    push_faults_seen: Option<Arc<AtomicUsize>>,
    manual_push: Option<Arc<ManualPush>>,
    capabilities: ProviderCapabilities,
}

impl<D> ObservingDriver<D> {
    fn new(label: &'static str, inner: D, tracker: Arc<SyncTracker>) -> Self
    where
        D: AccountSyncDriver,
    {
        let capabilities = inner.capabilities().clone();
        Self {
            label,
            inner,
            tracker,
            phase1_delay: Duration::ZERO,
            phase2_delay: Duration::ZERO,
            backfill_delay: Duration::ZERO,
            phase1_fault: None,
            mutation_faults: VecDeque::new(),
            push_faults: VecDeque::new(),
            push_faults_seen: None,
            manual_push: None,
            capabilities,
        }
    }

    fn with_delays(mut self, phase1_delay: Duration, phase2_delay: Duration) -> Self {
        self.phase1_delay = phase1_delay;
        self.phase2_delay = phase2_delay;
        self
    }

    fn with_backfill_delay(mut self, delay: Duration) -> Self {
        self.backfill_delay = delay;
        self
    }

    fn with_persistent_phase1_fault(mut self, err: ConnectorError) -> Self {
        self.phase1_fault = Some(err);
        self
    }

    fn with_mutation_fault(mut self, err: ConnectorError) -> Self {
        self.mutation_faults.push_back(err);
        self
    }

    fn with_push_faults(
        mut self,
        faults: impl IntoIterator<Item = ConnectorError>,
        seen: Arc<AtomicUsize>,
    ) -> Self {
        self.capabilities.supports_push_idle = true;
        self.push_faults.extend(faults);
        self.push_faults_seen = Some(seen);
        self
    }

    fn with_manual_push(mut self, push: Arc<ManualPush>) -> Self {
        self.capabilities.supports_push_idle = true;
        self.manual_push = Some(push);
        self
    }

    fn cloned_fault(&self) -> Option<ConnectorError> {
        match &self.phase1_fault {
            Some(ConnectorError::Transient(msg)) => Some(ConnectorError::Transient(msg.clone())),
            Some(ConnectorError::AuthRevoked(msg)) => {
                Some(ConnectorError::AuthRevoked(msg.clone()))
            }
            Some(ConnectorError::Permanent(msg)) => Some(ConnectorError::Permanent(msg.clone())),
            _ => None,
        }
    }
}

#[async_trait]
impl<D: AccountSyncDriver> AccountSyncDriver for ObservingDriver<D> {
    fn capabilities(&self) -> &ProviderCapabilities {
        &self.capabilities
    }

    async fn verify_identity(&mut self) -> Result<AccountIdentity, ConnectorError> {
        self.inner.verify_identity().await
    }

    async fn list_collections(&mut self) -> Result<Vec<RemoteCollection>, ConnectorError> {
        if let Some(err) = self.cloned_fault() {
            self.tracker.record(TracePhase::Phase1Start(self.label));
            self.tracker.record(TracePhase::Phase1End(self.label));
            return Err(err);
        }
        self.inner.list_collections().await
    }

    async fn pull_delta(
        &mut self,
        context: &mut SyncContext<'_>,
        scope: PullScope,
    ) -> Result<PullOutcome, ConnectorError> {
        if scope.is_inbox_only() {
            self.tracker.record(TracePhase::Phase1Start(self.label));
            if let Some(err) = self.cloned_fault() {
                self.tracker.record(TracePhase::Phase1End(self.label));
                return Err(err);
            }
            if !self.phase1_delay.is_zero() {
                tokio::time::sleep(self.phase1_delay).await;
            }
            let res = self.inner.pull_delta(context, scope).await;
            self.tracker.record(TracePhase::Phase1End(self.label));
            return res;
        }

        if self.tracker.phase2_gate_armed.load(Ordering::SeqCst) {
            let released = self.tracker.phase2_release.notified();
            tokio::pin!(released);
            released.as_mut().enable();
            if self.tracker.phase2_gate_armed.load(Ordering::SeqCst) {
                self.tracker.phase2_entered.notify_waiters();
                released.await;
            }
        }

        let active = self.tracker.active_phase2.fetch_add(1, Ordering::SeqCst) + 1;
        self.tracker
            .max_concurrent_phase2
            .fetch_max(active, Ordering::SeqCst);
        self.tracker.record(TracePhase::Phase2Start(self.label));
        if !self.phase2_delay.is_zero() {
            tokio::time::sleep(self.phase2_delay).await;
        }
        let res = self.inner.pull_delta(context, scope).await;
        self.tracker.record(TracePhase::Phase2End(self.label));
        self.tracker.active_phase2.fetch_sub(1, Ordering::SeqCst);
        res
    }

    async fn backfill_window(
        &mut self,
        context: &mut SyncContext<'_>,
        request: BackfillRequest,
    ) -> Result<BackfillOutcome, ConnectorError> {
        self.tracker.record_backfill(self.label);
        let active = self.tracker.active_phase2.fetch_add(1, Ordering::SeqCst) + 1;
        self.tracker
            .max_concurrent_phase2
            .fetch_max(active, Ordering::SeqCst);
        if !self.backfill_delay.is_zero() {
            tokio::time::sleep(self.backfill_delay).await;
        }
        let res = self.inner.backfill_window(context, request).await;
        self.tracker.active_phase2.fetch_sub(1, Ordering::SeqCst);
        res
    }

    async fn hydrate_message(
        &mut self,
        target: &RemoteMessageRef,
        mode: HydrationMode,
    ) -> Result<HydratedPayload, ConnectorError> {
        self.inner.hydrate_message(target, mode).await
    }

    async fn fetch_attachment(
        &mut self,
        target: &RemoteMessageRef,
        attachment: &RemoteAttachmentRef,
    ) -> Result<RemoteAttachmentPayload, ConnectorError> {
        self.inner.fetch_attachment(target, attachment).await
    }

    async fn search_remote_messages(
        &mut self,
        context: &mut SyncContext<'_>,
        query: &RemoteSearchQuery,
        max_results: usize,
    ) -> Result<Vec<String>, ConnectorError> {
        self.inner
            .search_remote_messages(context, query, max_results)
            .await
    }

    async fn apply_mutation(
        &mut self,
        mutation: &RemoteMutation,
    ) -> Result<MutationReceipt, ConnectorError> {
        if let Some(err) = self.mutation_faults.pop_front() {
            return Err(err);
        }
        self.inner.apply_mutation(mutation).await
    }

    async fn apply_mutation_for_store(
        &mut self,
        mutation_ids: &[MutationId],
        mutation: &RemoteMutation,
        store: &dyn MailStorePort,
    ) -> Result<MutationReceipt, ConnectorError> {
        if let Some(err) = self.mutation_faults.pop_front() {
            return Err(err);
        }
        self.inner
            .apply_mutation_for_store(mutation_ids, mutation, store)
            .await
    }

    async fn wait_for_realtime_wake(
        &mut self,
        cancel: CancellationToken,
    ) -> Result<RealtimeWakeReason, ConnectorError> {
        if let Some(err) = self.push_faults.pop_front() {
            if let Some(seen) = &self.push_faults_seen {
                seen.fetch_add(1, Ordering::SeqCst);
            }
            return Err(err);
        }
        if let Some(push) = &self.manual_push {
            push.listening.store(true, Ordering::SeqCst);
            let outcome = tokio::select! {
                _ = cancel.cancelled() => Ok(RealtimeWakeReason::Cancelled),
                _ = push.notify.notified() => Ok(RealtimeWakeReason::RemoteChangeDetected),
            };
            push.listening.store(false, Ordering::SeqCst);
            return outcome;
        }
        self.inner.wait_for_realtime_wake(cancel).await
    }

    fn attach_push_mode_sink(&mut self, sink: Arc<AtomicU8>) {
        self.inner.attach_push_mode_sink(sink);
    }

    fn is_opportunistic_push(&self) -> bool {
        if self.manual_push.is_some() {
            false
        } else {
            self.inner.is_opportunistic_push()
        }
    }
}

struct FaultyStore {
    inner: Arc<dyn MailStorePort>,
    fail_next_batch: AtomicBool,
    failed_batches: AtomicUsize,
}

impl FaultyStore {
    fn new(inner: Arc<dyn MailStorePort>) -> Self {
        Self {
            inner,
            fail_next_batch: AtomicBool::new(true),
            failed_batches: AtomicUsize::new(0),
        }
    }

    fn failed_batches(&self) -> usize {
        self.failed_batches.load(Ordering::SeqCst)
    }
}

#[async_trait]
impl MailStorePort for FaultyStore {
    fn sync_scheduler_group_id(&self) -> Option<u64> {
        self.inner.sync_scheduler_group_id()
    }

    async fn get_sync_cursor(&self, account_id: AccountId) -> Result<SyncCursor, PortError> {
        self.inner.get_sync_cursor(account_id).await
    }

    async fn save_sync_cursor(
        &self,
        account_id: AccountId,
        cursor: &SyncCursor,
    ) -> Result<(), PortError> {
        self.inner.save_sync_cursor(account_id, cursor).await
    }

    async fn upsert_collections(
        &self,
        account_id: AccountId,
        collections: Vec<RemoteCollection>,
    ) -> Result<Vec<Collection>, PortError> {
        self.inner.upsert_collections(account_id, collections).await
    }

    async fn known_copies(
        &self,
        account_id: AccountId,
        collection_remote_id: &str,
        uid_validity: u32,
    ) -> Result<BTreeMap<u32, CopyFlags>, PortError> {
        self.inner
            .known_copies(account_id, collection_remote_id, uid_validity)
            .await
    }

    async fn find_messages_by_identity(
        &self,
        account_id: AccountId,
        identities: Vec<MessageIdentity>,
    ) -> Result<Vec<Option<MessageId>>, PortError> {
        self.inner
            .find_messages_by_identity(account_id, identities)
            .await
    }

    async fn undownloaded_message(
        &self,
        message_id: MessageId,
    ) -> Result<Option<RemoteMessageRef>, PortError> {
        self.inner.undownloaded_message(message_id).await
    }

    async fn remote_message_ref(
        &self,
        message_id: MessageId,
    ) -> Result<Option<RemoteMessageRef>, PortError> {
        self.inner.remote_message_ref(message_id).await
    }

    async fn messages_missing_calendar_invites(
        &self,
        account_id: AccountId,
        limit: usize,
    ) -> Result<Vec<MessageId>, PortError> {
        self.inner
            .messages_missing_calendar_invites(account_id, limit)
            .await
    }

    async fn threads_of_messages(
        &self,
        account_id: AccountId,
        remote_message_ids: Vec<String>,
    ) -> Result<Vec<ThreadId>, PortError> {
        self.inner
            .threads_of_messages(account_id, remote_message_ids)
            .await
    }

    async fn known_remote_message_ids(
        &self,
        account_id: AccountId,
        remote_ids: Vec<String>,
    ) -> Result<HashSet<String>, PortError> {
        self.inner
            .known_remote_message_ids(account_id, remote_ids)
            .await
    }

    async fn forget_server_copies(&self, account_id: AccountId) -> Result<(), PortError> {
        self.inner.forget_server_copies(account_id).await
    }

    async fn purge_expired_orphans(&self, now: chrono::DateTime<Utc>) -> Result<usize, PortError> {
        self.inner.purge_expired_orphans(now).await
    }

    async fn apply_delta_batch(
        &self,
        account_id: AccountId,
        items: Vec<SyncDeltaItem>,
    ) -> Result<DeltaApplyReport, PortError> {
        if self.fail_next_batch.swap(false, Ordering::SeqCst) {
            self.failed_batches.fetch_add(1, Ordering::SeqCst);
            return Err(PortError::Storage(
                "simulated transient sqlite store write failure".to_string(),
            ));
        }
        self.inner.apply_delta_batch(account_id, items).await
    }

    async fn store_raw_eml(
        &self,
        account_id: AccountId,
        remote_message_id: &str,
        raw_eml: &[u8],
    ) -> Result<String, PortError> {
        self.inner
            .store_raw_eml(account_id, remote_message_id, raw_eml)
            .await
    }

    async fn read_raw_eml(&self, relpath: &str) -> Result<Vec<u8>, PortError> {
        self.inner.read_raw_eml(relpath).await
    }

    async fn store_attachment_blob(
        &self,
        account_id: AccountId,
        remote_message_id: &str,
        remote_attachment_id: &str,
        bytes: &[u8],
    ) -> Result<String, PortError> {
        self.inner
            .store_attachment_blob(account_id, remote_message_id, remote_attachment_id, bytes)
            .await
    }

    async fn list_due_outbox_mutations(
        &self,
        account_id: AccountId,
        now: chrono::DateTime<Utc>,
    ) -> Result<Vec<OutboxMutation>, PortError> {
        self.inner.list_due_outbox_mutations(account_id, now).await
    }

    async fn resolve_remote_mutation(
        &self,
        mutation: &OutboxMutation,
    ) -> Result<RemoteMutation, PortError> {
        self.inner.resolve_remote_mutation(mutation).await
    }

    async fn mutation_message_remote_ids(
        &self,
        mutation_id: MutationId,
    ) -> Result<Vec<String>, PortError> {
        self.inner.mutation_message_remote_ids(mutation_id).await
    }

    async fn mutation_target_messages(
        &self,
        mutation_id: MutationId,
    ) -> Result<Vec<MutationTargetMessage>, PortError> {
        self.inner.mutation_target_messages(mutation_id).await
    }

    async fn mutation_account_and_created_at(
        &self,
        mutation_id: MutationId,
    ) -> Result<Option<(AccountId, chrono::DateTime<Utc>)>, PortError> {
        self.inner
            .mutation_account_and_created_at(mutation_id)
            .await
    }

    async fn mark_mutation_in_flight(&self, mutation_id: MutationId) -> Result<(), PortError> {
        self.inner.mark_mutation_in_flight(mutation_id).await
    }

    async fn mark_send_smtp_transmitted(&self, mutation_id: MutationId) -> Result<(), PortError> {
        self.inner.mark_send_smtp_transmitted(mutation_id).await
    }

    async fn complete_mutation(
        &self,
        mutation_id: MutationId,
        receipt: &MutationReceipt,
    ) -> Result<Vec<ThreadId>, PortError> {
        self.inner.complete_mutation(mutation_id, receipt).await
    }

    async fn schedule_mutation_retry(
        &self,
        mutation_id: MutationId,
        attempts: u32,
        next_retry_at: chrono::DateTime<Utc>,
        error: &str,
    ) -> Result<(), PortError> {
        self.inner
            .schedule_mutation_retry(mutation_id, attempts, next_retry_at, error)
            .await
    }

    async fn pause_mutation(
        &self,
        mutation_id: MutationId,
        retry_at: chrono::DateTime<Utc>,
        reason: &str,
    ) -> Result<(), PortError> {
        self.inner
            .pause_mutation(mutation_id, retry_at, reason)
            .await
    }

    async fn fail_and_rollback_mutation(
        &self,
        mutation_id: MutationId,
        error: &str,
    ) -> Result<Vec<ThreadId>, PortError> {
        self.inner
            .fail_and_rollback_mutation(mutation_id, error)
            .await
    }

    async fn coalesce_pending_mutations(&self, account_id: AccountId) -> Result<usize, PortError> {
        self.inner.coalesce_pending_mutations(account_id).await
    }

    async fn promote_due_holds(
        &self,
        account_id: AccountId,
        now: chrono::DateTime<Utc>,
    ) -> Result<Vec<MutationId>, PortError> {
        self.inner.promote_due_holds(account_id, now).await
    }

    async fn flush_all_holds_now(
        &self,
        account_id: AccountId,
    ) -> Result<Vec<MutationId>, PortError> {
        self.inner.flush_all_holds_now(account_id).await
    }

    async fn wake_due_snoozes(
        &self,
        account_id: AccountId,
        now: chrono::DateTime<Utc>,
    ) -> Result<Vec<ThreadId>, PortError> {
        self.inner.wake_due_snoozes(account_id, now).await
    }

    async fn next_scheduled_outbox_or_snooze_wake(
        &self,
        account_id: AccountId,
    ) -> Result<Option<chrono::DateTime<Utc>>, PortError> {
        self.inner
            .next_scheduled_outbox_or_snooze_wake(account_id)
            .await
    }
}

fn upsert_account(store: &PimStore, provider: ProviderKind, email: &str) -> Account {
    let (mail_capabilities, cal_capabilities) = match provider {
        ProviderKind::ImapSmtpCalDav => (
            ProviderCapabilities::imap_smtp_default(),
            CalendarCapabilities::caldav_default(),
        ),
        ProviderKind::MicrosoftGraph => (
            ProviderCapabilities::microsoft_graph_default(),
            CalendarCapabilities::microsoft_graph_default(),
        ),
        ProviderKind::GoogleApi => (
            ProviderCapabilities::google_api_default(),
            CalendarCapabilities::google_api_default(),
        ),
    };
    let account = Account {
        id: AccountId::new_v7(),
        provider,
        primary_email: email.to_string(),
        display_name: email.to_string(),
        accent_color_hex: 0x2563eb,
        mail_sync_cursor: SyncCursor::None,
        mail_capabilities,
        cal_capabilities,
        settings: AccountSettings::default(),
        created_at: Utc::now(),
    };
    store.upsert_account(&account).expect("upsert account");
    account
}

async fn wait_for_all_idle(rx: &async_channel::Receiver<DirtyEvent>, accounts: &[AccountId]) {
    let mut idle = BTreeMap::new();
    for &acc in accounts {
        idle.insert(acc, false);
    }
    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    while idle.values().any(|done| !*done) {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        assert!(
            !remaining.is_zero(),
            "timed out waiting for all accounts Idle: {idle:?}"
        );
        let ev = tokio::time::timeout(remaining, rx.recv())
            .await
            .expect("dirty timeout")
            .expect("dirty channel open");
        if let DirtyEvent::SyncStatusChanged {
            account_id,
            state: SyncState::Idle,
        } = ev
            && let Some(slot) = idle.get_mut(&account_id)
        {
            *slot = true;
        }
    }
}

async fn wait_until<T>(what: &str, timeout: Duration, mut check: impl FnMut() -> Option<T>) -> T {
    let deadline = tokio::time::Instant::now() + timeout;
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

#[derive(Clone)]
struct GraphMockMessage {
    id: &'static str,
    conv_id: &'static str,
    folder: String,
    is_draft: bool,
    subject: &'static str,
    received: &'static str,
}

struct GraphMockState {
    messages: Vec<GraphMockMessage>,
    snapshots: HashMap<String, Vec<String>>,
}

struct GraphFolderDeltaResponder {
    folder: String,
    base: String,
    state: Arc<Mutex<GraphMockState>>,
    tracker: Arc<SyncTracker>,
}

impl Respond for GraphFolderDeltaResponder {
    fn respond(&self, _req: &Request) -> ResponseTemplate {
        self.tracker.record(TracePhase::RemoteCall(
            "graph",
            format!("delta:{}", self.folder),
        ));
        let mut guard = self.state.lock().expect("graph state");
        let current: Vec<GraphMockMessage> = guard
            .messages
            .iter()
            .filter(|m| m.folder == self.folder)
            .cloned()
            .collect();
        let current_ids: Vec<String> = current.iter().map(|m| m.id.to_string()).collect();
        let previous = guard
            .snapshots
            .insert(self.folder.clone(), current_ids.clone())
            .unwrap_or_default();

        let mut value = Vec::new();
        for msg in &current {
            value.push(json!({
                "id": msg.id,
                "conversationId": msg.conv_id,
                "parentFolderId": msg.folder,
                "isRead": !msg.is_draft,
                "isDraft": msg.is_draft,
                "flag": {"flagStatus": "notFlagged"},
                "receivedDateTime": msg.received
            }));
        }
        for old_id in previous {
            if !current_ids.contains(&old_id) {
                value.push(json!({
                    "id": old_id,
                    "@removed": {"reason": "deleted"}
                }));
            }
        }
        ResponseTemplate::new(200).set_body_json(json!({
            "value": value,
            "@odata.deltaLink": format!(
                "{}/me/mailFolders/{}/messages/delta?deltatoken=next",
                self.base, self.folder
            )
        }))
    }
}

struct GraphFullMessageResponder {
    state: Arc<Mutex<GraphMockState>>,
}

impl Respond for GraphFullMessageResponder {
    fn respond(&self, req: &Request) -> ResponseTemplate {
        let msg_id = req
            .url
            .path()
            .strip_prefix("/v1.0/me/messages/")
            .unwrap_or_default();
        let guard = self.state.lock().expect("graph state");
        let msg = guard
            .messages
            .iter()
            .find(|m| m.id == msg_id)
            .expect("known graph message");
        ResponseTemplate::new(200).set_body_json(json!({
            "id": msg.id,
            "conversationId": msg.conv_id,
            "parentFolderId": msg.folder,
            "internetMessageId": format!("<{}@contoso.example>", msg.id),
            "subject": msg.subject,
            "from": {"emailAddress": {"name": "Sender", "address": "sender@contoso.example"}},
            "toRecipients": [{"emailAddress": {"name": "Graph User", "address": "graph@contoso.example"}}],
            "isRead": !msg.is_draft,
            "isDraft": msg.is_draft,
            "flag": {"flagStatus": "notFlagged"},
            "receivedDateTime": msg.received,
            "bodyPreview": msg.subject,
            "body": {"contentType": "text", "content": msg.subject},
            "attachments": []
        }))
    }
}

#[derive(Clone)]
struct GmailMockMessage {
    id: &'static str,
    thread_id: &'static str,
    labels: Vec<&'static str>,
    subject: &'static str,
}

struct GmailMockState {
    history_id: String,
    messages: Vec<GmailMockMessage>,
    history_response: serde_json::Value,
}

fn gmail_message_json(msg: &GmailMockMessage) -> serde_json::Value {
    let raw = format!(
        "From: sender@gmail.test\r\nTo: gmail@gmail.test\r\nSubject: {}\r\nDate: Fri, 25 Dec 2026 09:00:00 +0000\r\nMessage-ID: <{}@gmail.test>\r\nContent-Type: text/plain; charset=utf-8\r\n\r\n{}\r\n",
        msg.subject, msg.id, msg.subject
    );
    json!({
        "id": msg.id,
        "threadId": msg.thread_id,
        "labelIds": msg.labels,
        "snippet": msg.subject,
        "internalDate": "1798189200000",
        "raw": URL_SAFE_NO_PAD.encode(raw.as_bytes()),
        "payload": {
            "mimeType": "text/plain",
            "headers": [
                { "name": "From", "value": "sender@gmail.test" },
                { "name": "To", "value": "gmail@gmail.test" },
                { "name": "Subject", "value": msg.subject },
                { "name": "Message-ID", "value": format!("<{}@gmail.test>", msg.id) },
                { "name": "Date", "value": "Fri, 25 Dec 2026 09:00:00 +0000" }
            ],
            "body": {
                "size": msg.subject.len(),
                "data": URL_SAFE_NO_PAD.encode(msg.subject.as_bytes())
            }
        }
    })
}

async fn mount_gmail_server(
    server: &MockServer,
    state: Arc<Mutex<GmailMockState>>,
    tracker: Arc<SyncTracker>,
) {
    struct ProfileResponder(Arc<Mutex<GmailMockState>>);
    impl Respond for ProfileResponder {
        fn respond(&self, _req: &Request) -> ResponseTemplate {
            let hid = self.0.lock().expect("gmail state").history_id.clone();
            ResponseTemplate::new(200).set_body_json(json!({
                "emailAddress": "gmail@gmail.test",
                "messagesTotal": 10,
                "threadsTotal": 10,
                "historyId": hid
            }))
        }
    }

    struct ListMessagesResponder {
        state: Arc<Mutex<GmailMockState>>,
        tracker: Arc<SyncTracker>,
    }
    impl Respond for ListMessagesResponder {
        fn respond(&self, req: &Request) -> ResponseTemplate {
            let inbox_filter = req
                .url
                .query_pairs()
                .any(|(k, v)| k == "labelIds" && v == "INBOX");
            self.tracker.record(TracePhase::RemoteCall(
                "gmail",
                if inbox_filter {
                    "list:INBOX".to_string()
                } else {
                    "list:ALL".to_string()
                },
            ));
            let guard = self.state.lock().expect("gmail state");
            let stubs: Vec<serde_json::Value> = guard
                .messages
                .iter()
                .filter(|m| !inbox_filter || m.labels.contains(&"INBOX"))
                .map(|m| json!({ "id": m.id, "threadId": m.thread_id }))
                .collect();
            ResponseTemplate::new(200).set_body_json(json!({
                "messages": stubs,
                "resultSizeEstimate": stubs.len()
            }))
        }
    }

    struct GetMessageResponder {
        state: Arc<Mutex<GmailMockState>>,
        tracker: Arc<SyncTracker>,
    }
    impl Respond for GetMessageResponder {
        fn respond(&self, req: &Request) -> ResponseTemplate {
            let id = req
                .url
                .path()
                .strip_prefix("/gmail/v1/users/me/messages/")
                .unwrap_or_default();
            self.tracker
                .record(TracePhase::RemoteCall("gmail", format!("get:{id}")));
            let guard = self.state.lock().expect("gmail state");
            let Some(msg) = guard.messages.iter().find(|m| m.id == id) else {
                return ResponseTemplate::new(404);
            };
            ResponseTemplate::new(200).set_body_json(gmail_message_json(msg))
        }
    }

    struct GetThreadResponder(Arc<Mutex<GmailMockState>>);
    impl Respond for GetThreadResponder {
        fn respond(&self, req: &Request) -> ResponseTemplate {
            let tid = req
                .url
                .path()
                .strip_prefix("/gmail/v1/users/me/threads/")
                .unwrap_or_default();
            let guard = self.0.lock().expect("gmail state");
            let messages: Vec<serde_json::Value> = guard
                .messages
                .iter()
                .filter(|m| m.thread_id == tid)
                .map(gmail_message_json)
                .collect();
            ResponseTemplate::new(200).set_body_json(json!({
                "id": tid,
                "messages": messages
            }))
        }
    }

    struct HistoryResponder {
        state: Arc<Mutex<GmailMockState>>,
        tracker: Arc<SyncTracker>,
    }
    impl Respond for HistoryResponder {
        fn respond(&self, req: &Request) -> ResponseTemplate {
            let start = req
                .url
                .query_pairs()
                .find_map(|(k, v)| (k == "startHistoryId").then(|| v.into_owned()))
                .unwrap_or_default();
            self.tracker
                .record(TracePhase::RemoteCall("gmail", format!("history:{start}")));
            let body = self
                .state
                .lock()
                .expect("gmail state")
                .history_response
                .clone();
            ResponseTemplate::new(200).set_body_json(body)
        }
    }

    Mock::given(method("GET"))
        .and(path("/gmail/v1/users/me/profile"))
        .respond_with(ProfileResponder(Arc::clone(&state)))
        .mount(server)
        .await;
    Mock::given(method("GET"))
        .and(path("/gmail/v1/users/me/labels"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "labels": [
                { "id": "INBOX", "name": "INBOX", "type": "system" },
                { "id": "SENT", "name": "SENT", "type": "system" },
                { "id": "DRAFT", "name": "DRAFT", "type": "system" },
                { "id": "TRASH", "name": "TRASH", "type": "system" },
                { "id": "SPAM", "name": "SPAM", "type": "system" },
                { "id": "STARRED", "name": "STARRED", "type": "system" },
                { "id": "UNREAD", "name": "UNREAD", "type": "system" },
                { "id": "Label_Projects", "name": "Projects", "type": "user" }
            ]
        })))
        .mount(server)
        .await;
    Mock::given(method("GET"))
        .and(path("/gmail/v1/users/me/messages"))
        .respond_with(ListMessagesResponder {
            state: Arc::clone(&state),
            tracker: Arc::clone(&tracker),
        })
        .mount(server)
        .await;
    Mock::given(method("GET"))
        .and(path_regex(r"^/gmail/v1/users/me/messages/[A-Za-z0-9_-]+$"))
        .respond_with(GetMessageResponder {
            state: Arc::clone(&state),
            tracker: Arc::clone(&tracker),
        })
        .mount(server)
        .await;
    Mock::given(method("GET"))
        .and(path_regex(r"^/gmail/v1/users/me/threads/[A-Za-z0-9_-]+$"))
        .respond_with(GetThreadResponder(Arc::clone(&state)))
        .mount(server)
        .await;
    Mock::given(method("GET"))
        .and(path("/gmail/v1/users/me/history"))
        .respond_with(HistoryResponder { state, tracker })
        .mount(server)
        .await;
}

fn fast_google_http_config() -> GoogleHttpConfig {
    GoogleHttpConfig {
        timeout: Duration::from_secs(5),
        max_retries: 2,
        retry_base_delay: Duration::from_millis(5),
    }
}

#[tokio::test]
async fn multi_provider_three_accounts_sync_all_inboxes_first_then_non_inbox_mailboxes_sequentially()
 {
    let dir = TempDir::new().expect("tempdir");
    let store = open_store_in(&dir);
    let tracker = SyncTracker::new();

    // Account 1: IMAP with INBOX, Sent, Drafts, Archive, Projects, Junk, Trash
    let imap_server = MailServer::start_with(ServerOptions {
        has_idle: false,
        ..ServerOptions::default()
    })
    .await;
    imap_server.add_folder("Projects", None);
    let imap_inbox_uid = imap_server.deliver("INBOX", mail("imap-in-1", "IMAP Inbox 1"));
    imap_server.deliver("Sent", mail("imap-sent-1", "IMAP Sent 1"));
    imap_server.deliver("Drafts", mail("imap-draft-1", "IMAP Draft 1"));
    imap_server.deliver("Archive", mail("imap-arch-1", "IMAP Archive 1"));
    imap_server.deliver("Projects", mail("imap-proj-1", "IMAP Project 1"));
    imap_server.deliver("Junk", mail("imap-junk-1", "IMAP Junk 1"));
    imap_server.deliver("Trash", mail("imap-trash-1", "IMAP Trash 1"));
    let imap_acc = upsert_account(&store, ProviderKind::ImapSmtpCalDav, "me@example.com");

    // Account 2: Microsoft Graph with Inbox, Sent, Drafts, Archive, Projects, Junk, Trash
    let graph_server = MockServer::start().await;
    let graph_base = format!("{}/v1.0", graph_server.uri());
    Mock::given(method("GET"))
        .and(path("/v1.0/me/mailFolders"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "value": [
                {"id": "fld-trash", "displayName": "Deleted Items", "wellKnownName": "deleteditems", "childFolderCount": 0},
                {"id": "fld-junk", "displayName": "Junk Email", "wellKnownName": "junkemail", "childFolderCount": 0},
                {"id": "fld-projects", "displayName": "Projects", "childFolderCount": 0},
                {"id": "fld-archive", "displayName": "Archive", "wellKnownName": "archive", "childFolderCount": 0},
                {"id": "fld-drafts", "displayName": "Drafts", "wellKnownName": "drafts", "childFolderCount": 0},
                {"id": "fld-sent", "displayName": "Sent Items", "wellKnownName": "sentitems", "childFolderCount": 0},
                {"id": "fld-inbox", "displayName": "Inbox", "wellKnownName": "inbox", "childFolderCount": 0}
            ]
        })))
        .mount(&graph_server)
        .await;
    let graph_state = Arc::new(Mutex::new(GraphMockState {
        messages: vec![
            GraphMockMessage {
                id: "gr-inbox-1",
                conv_id: "gr-c-in",
                folder: "fld-inbox".to_string(),
                is_draft: false,
                subject: "Graph Inbox 1",
                received: "2026-12-25T10:00:00Z",
            },
            GraphMockMessage {
                id: "gr-sent-1",
                conv_id: "gr-c-sent",
                folder: "fld-sent".to_string(),
                is_draft: false,
                subject: "Graph Sent 1",
                received: "2026-12-25T10:01:00Z",
            },
            GraphMockMessage {
                id: "gr-draft-1",
                conv_id: "gr-c-draft",
                folder: "fld-drafts".to_string(),
                is_draft: true,
                subject: "Graph Draft 1",
                received: "2026-12-25T10:02:00Z",
            },
            GraphMockMessage {
                id: "gr-arch-1",
                conv_id: "gr-c-arch",
                folder: "fld-archive".to_string(),
                is_draft: false,
                subject: "Graph Archive 1",
                received: "2026-12-25T10:03:00Z",
            },
            GraphMockMessage {
                id: "gr-proj-1",
                conv_id: "gr-c-proj",
                folder: "fld-projects".to_string(),
                is_draft: false,
                subject: "Graph Project 1",
                received: "2026-12-25T10:04:00Z",
            },
        ],
        snapshots: HashMap::new(),
    }));
    for folder in [
        "fld-inbox",
        "fld-sent",
        "fld-drafts",
        "fld-archive",
        "fld-projects",
        "fld-junk",
        "fld-trash",
    ] {
        Mock::given(method("GET"))
            .and(path(format!(
                "/v1.0/me/mailFolders/{folder}/messages/delta"
            )))
            .respond_with(GraphFolderDeltaResponder {
                folder: folder.to_string(),
                base: graph_base.clone(),
                state: Arc::clone(&graph_state),
                tracker: Arc::clone(&tracker),
            })
            .mount(&graph_server)
            .await;
    }
    Mock::given(method("GET"))
        .and(path_regex(r"^/v1\.0/me/messages/gr-[a-z0-9-]+$"))
        .respond_with(GraphFullMessageResponder {
            state: Arc::clone(&graph_state),
        })
        .mount(&graph_server)
        .await;
    let graph_acc = upsert_account(
        &store,
        ProviderKind::MicrosoftGraph,
        "graph@contoso.example",
    );

    // Account 3: Gmail with INBOX, SENT, and archived custom-label messages
    let gmail_server = MockServer::start().await;
    let gmail_state = Arc::new(Mutex::new(GmailMockState {
        history_id: "1001".to_string(),
        messages: vec![
            GmailMockMessage {
                id: "gm-in-1",
                thread_id: "gm-t-in",
                labels: vec!["INBOX", "UNREAD"],
                subject: "Gmail Inbox 1",
            },
            GmailMockMessage {
                id: "gm-sent-1",
                thread_id: "gm-t-sent",
                labels: vec!["SENT"],
                subject: "Gmail Sent 1",
            },
            GmailMockMessage {
                id: "gm-proj-1",
                thread_id: "gm-t-proj",
                labels: vec!["Label_Projects"],
                subject: "Gmail Project 1",
            },
        ],
        history_response: json!({ "history": [], "historyId": "1001" }),
    }));
    mount_gmail_server(
        &gmail_server,
        Arc::clone(&gmail_state),
        Arc::clone(&tracker),
    )
    .await;
    let gmail_acc = upsert_account(&store, ProviderKind::GoogleApi, "gmail@gmail.test");

    // Deliberately make IMAP Phase 1 fastest (0ms) and Gmail Phase 1 slowest (25ms) so an
    // uncoordinated coordinator would start IMAP Phase 2 before Graph/Gmail finish Phase 1.
    let imap_driver = ObservingDriver::new(
        "imap",
        ImapSmtpConnector::new(imap_config(&imap_server), auth()),
        Arc::clone(&tracker),
    )
    .with_delays(Duration::ZERO, Duration::from_millis(15));
    let graph_driver = ObservingDriver::new(
        "graph",
        MicrosoftGraphMailDriver::new(
            MicrosoftGraphMailConfig::new(
                &graph_acc.primary_email,
                Arc::new(StaticToken("ms-tok".to_string())),
            )
            .with_base_url(&graph_base),
        )
        .expect("graph driver"),
        Arc::clone(&tracker),
    )
    .with_delays(Duration::from_millis(12), Duration::from_millis(15));
    let gmail_driver = ObservingDriver::new(
        "gmail",
        GmailApiDriver::new(
            Arc::new(StaticToken("gm-tok".to_string())),
            GmailApiConfig::default()
                .with_base_url(gmail_server.uri())
                .with_http_config(fast_google_http_config()),
        )
        .expect("gmail driver"),
        Arc::clone(&tracker),
    )
    .with_delays(Duration::from_millis(25), Duration::from_millis(15));

    let (dirty_tx, dirty_rx) = async_channel::unbounded();
    let (h_imap, j_imap) = AccountCoordinator::spawn(
        imap_acc.id,
        Box::new(imap_driver),
        Arc::new(PimStoreMailAdapter::new(store.clone())),
        dirty_tx.clone(),
        quiet_config(),
    );
    let (h_graph, j_graph) = AccountCoordinator::spawn(
        graph_acc.id,
        Box::new(graph_driver),
        Arc::new(PimStoreMailAdapter::new(store.clone())),
        dirty_tx.clone(),
        quiet_config(),
    );
    let (h_gmail, j_gmail) = AccountCoordinator::spawn(
        gmail_acc.id,
        Box::new(gmail_driver),
        Arc::new(PimStoreMailAdapter::new(store.clone())),
        dirty_tx,
        quiet_config(),
    );

    let handles = [h_imap.clone(), h_graph.clone(), h_gmail.clone()];
    sync_all_accounts(&handles).await;
    wait_for_all_idle(&dirty_rx, &[imap_acc.id, graph_acc.id, gmail_acc.id]).await;

    // 1. Verify global Phase 1 -> Phase 2 barrier and zero concurrent Phase 2 execution.
    assert_eq!(
        tracker.max_concurrent_phase2.load(Ordering::SeqCst),
        1,
        "at most one account may execute Phase 2 non-Inbox sync at a time"
    );
    let trace = tracker.snapshot();
    let last_phase1_end = trace
        .iter()
        .rposition(|ev| matches!(ev, TracePhase::Phase1End(_)))
        .expect("Phase 1 end recorded");
    let first_phase2_start = trace
        .iter()
        .position(|ev| matches!(ev, TracePhase::Phase2Start(_)))
        .expect("Phase 2 start recorded");
    assert!(
        last_phase1_end < first_phase2_start,
        "every account's Phase 1 Inbox sync must finish before any account starts Phase 2: {trace:?}"
    );
    for label in ["imap", "graph", "gmail"] {
        assert!(
            trace[..=last_phase1_end].contains(&TracePhase::Phase1End(label)),
            "account {label} must complete Phase 1 before Phase 2 starts: {trace:?}"
        );
    }

    // Phase 2 across accounts must execute strictly sequentially in registration order.
    let phase2_boundaries: Vec<&TracePhase> = trace
        .iter()
        .filter(|ev| matches!(ev, TracePhase::Phase2Start(_) | TracePhase::Phase2End(_)))
        .collect();
    assert_eq!(
        phase2_boundaries,
        vec![
            &TracePhase::Phase2Start("imap"),
            &TracePhase::Phase2End("imap"),
            &TracePhase::Phase2Start("graph"),
            &TracePhase::Phase2End("graph"),
            &TracePhase::Phase2Start("gmail"),
            &TracePhase::Phase2End("gmail"),
        ]
    );

    // 2. Verify each provider's exact mailbox order and that Inbox is never synced twice.
    let imap_selects: Vec<String> = imap_server
        .log()
        .into_iter()
        .filter(|cmd| cmd.starts_with("SELECT "))
        .map(|cmd| cmd.split_whitespace().take(2).collect::<Vec<_>>().join(" "))
        .collect();
    assert_eq!(
        imap_selects,
        vec![
            "SELECT INBOX",
            "SELECT Sent",
            "SELECT Drafts",
            "SELECT Archive",
            "SELECT Projects",
            "SELECT Junk",
            "SELECT Trash",
        ],
        "IMAP must sync INBOX once in Phase 1 and remaining folders sequentially in role priority order"
    );

    let graph_deltas: Vec<String> = trace
        .iter()
        .filter_map(|ev| match ev {
            TracePhase::RemoteCall("graph", op) if op.starts_with("delta:") => Some(op.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(
        graph_deltas,
        vec![
            "delta:fld-inbox",
            "delta:fld-sent",
            "delta:fld-drafts",
            "delta:fld-archive",
            "delta:fld-projects",
            "delta:fld-junk",
            "delta:fld-trash",
        ],
        "Graph must sync Inbox once in Phase 1 and remaining folders sequentially in role priority order"
    );

    let gmail_gets: Vec<String> = trace
        .iter()
        .filter_map(|ev| match ev {
            TracePhase::RemoteCall("gmail", op) if op.starts_with("get:") => Some(op.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(
        gmail_gets.iter().filter(|op| *op == "get:gm-in-1").count(),
        1,
        "Gmail Phase 2 must not re-fetch INBOX messages already synced in Phase 1: {gmail_gets:?}"
    );
    assert!(gmail_gets.contains(&"get:gm-sent-1".to_string()));
    assert!(gmail_gets.contains(&"get:gm-proj-1".to_string()));

    // Verify Unified Inbox and non-Inbox folders in PimStore across all 3 accounts.
    let unified_inbox = store
        .list_threads(&ThreadListQuery {
            account_id: None,
            filter_mode: InboxFilterMode::ActiveOnly,
            limit: 100,
            cursor: None,
        })
        .expect("list unified inbox")
        .items;
    assert_eq!(
        unified_inbox.len(),
        3,
        "all 3 accounts' Inbox threads visible"
    );

    // 3. Incremental sync with remote INBOX -> Archive move + new Sent mail across all 3 providers.
    tracker.clear();
    imap_server.clear_log();

    imap_server.expunge("INBOX", imap_inbox_uid);
    imap_server.deliver("Archive", mail("imap-in-1", "IMAP Inbox 1"));
    imap_server.deliver("Sent", mail("imap-sent-2", "IMAP Sent 2"));

    {
        let mut g = graph_state.lock().expect("graph state");
        g.messages[0].folder = "fld-archive".to_string();
        g.messages.push(GraphMockMessage {
            id: "gr-sent-2",
            conv_id: "gr-c-sent-2",
            folder: "fld-sent".to_string(),
            is_draft: false,
            subject: "Graph Sent 2",
            received: "2026-12-25T11:00:00Z",
        });
    }
    {
        let mut gm = gmail_state.lock().expect("gmail state");
        gm.history_id = "1010".to_string();
        gm.messages[0].labels = vec!["Label_Projects"];
        gm.messages.push(GmailMockMessage {
            id: "gm-sent-2",
            thread_id: "gm-t-sent-2",
            labels: vec!["SENT"],
            subject: "Gmail Sent 2",
        });
        gm.history_response = json!({
            "history": [
                {
                    "id": "1005",
                    "labelsRemoved": [{
                        "message": {
                            "id": "gm-in-1",
                            "threadId": "gm-t-in",
                            "labelIds": ["Label_Projects"]
                        },
                        "labelIds": ["INBOX", "UNREAD"]
                    }]
                },
                {
                    "id": "1010",
                    "messagesAdded": [{
                        "message": {
                            "id": "gm-sent-2",
                            "threadId": "gm-t-sent-2",
                            "labelIds": ["SENT"]
                        }
                    }]
                }
            ],
            "historyId": "1010"
        });
    }

    sync_all_accounts(&handles).await;
    wait_for_all_idle(&dirty_rx, &[imap_acc.id, graph_acc.id, gmail_acc.id]).await;

    let unified_after_move = store
        .list_threads(&ThreadListQuery {
            account_id: None,
            filter_mode: InboxFilterMode::ActiveOnly,
            limit: 100,
            cursor: None,
        })
        .expect("list unified inbox after archive move")
        .items;
    assert!(
        unified_after_move.is_empty(),
        "all 3 remote INBOX -> Archive moves must update Unified Inbox: {unified_after_move:?}"
    );

    for (acc_id, expected_sent_subject) in [
        (imap_acc.id, "IMAP Sent 2"),
        (graph_acc.id, "Graph Sent 2"),
        (gmail_acc.id, "Gmail Sent 2"),
    ] {
        let sent_threads = store
            .list_folder_threads(FolderScope::Role(SystemRole::Sent), Some(acc_id), 100, None)
            .expect("list sent")
            .items;
        assert!(
            sent_threads
                .iter()
                .any(|t| t.subject == expected_sent_subject),
            "incremental Phase 2 must deliver {expected_sent_subject} for {acc_id}: {sent_threads:?}"
        );
    }

    for h in handles {
        h.shutdown().await.expect("shutdown");
    }
    j_imap.await.expect("join imap");
    j_graph.await.expect("join graph");
    j_gmail.await.expect("join gmail");
}

#[tokio::test]
async fn phase1_commits_inbox_to_pim_store_and_holds_gmail_cursor_while_phase2_is_paused() {
    let dir = TempDir::new().expect("tempdir");
    let store = open_store_in(&dir);
    let tracker = SyncTracker::new();

    let imap_server = MailServer::start_with(ServerOptions {
        has_idle: false,
        ..ServerOptions::default()
    })
    .await;
    imap_server.deliver("INBOX", mail("barrier-imap-in", "Barrier IMAP Inbox"));
    imap_server.deliver("Sent", mail("barrier-imap-sent", "Barrier IMAP Sent"));
    let imap_acc = upsert_account(&store, ProviderKind::ImapSmtpCalDav, "me@example.com");

    let gmail_server = MockServer::start().await;
    let gmail_state = Arc::new(Mutex::new(GmailMockState {
        history_id: "2001".to_string(),
        messages: vec![
            GmailMockMessage {
                id: "gm-b-in",
                thread_id: "gm-bt-in",
                labels: vec!["INBOX", "UNREAD"],
                subject: "Barrier Gmail Inbox",
            },
            GmailMockMessage {
                id: "gm-b-sent",
                thread_id: "gm-bt-sent",
                labels: vec!["SENT"],
                subject: "Barrier Gmail Sent",
            },
        ],
        history_response: json!({ "history": [], "historyId": "2001" }),
    }));
    mount_gmail_server(
        &gmail_server,
        Arc::clone(&gmail_state),
        Arc::clone(&tracker),
    )
    .await;
    let gmail_acc = upsert_account(&store, ProviderKind::GoogleApi, "gmail@gmail.test");

    tracker.phase2_gate_armed.store(true, Ordering::SeqCst);
    let phase2_entered = tracker.phase2_entered.notified();
    tokio::pin!(phase2_entered);
    phase2_entered.as_mut().enable();

    let (dirty_tx, dirty_rx) = async_channel::unbounded();
    let imap_adapter = Arc::new(PimStoreMailAdapter::new(store.clone()));
    let gmail_adapter = Arc::new(PimStoreMailAdapter::new(store.clone()));

    let (h_imap, j_imap) = AccountCoordinator::spawn(
        imap_acc.id,
        Box::new(ObservingDriver::new(
            "imap",
            ImapSmtpConnector::new(imap_config(&imap_server), auth()),
            Arc::clone(&tracker),
        )),
        imap_adapter,
        dirty_tx.clone(),
        quiet_config(),
    );
    let (h_gmail, j_gmail) = AccountCoordinator::spawn(
        gmail_acc.id,
        Box::new(ObservingDriver::new(
            "gmail",
            GmailApiDriver::new(
                Arc::new(StaticToken("gm-tok".to_string())),
                GmailApiConfig::default()
                    .with_base_url(gmail_server.uri())
                    .with_http_config(fast_google_http_config()),
            )
            .expect("gmail driver"),
            Arc::clone(&tracker),
        )),
        Arc::clone(&gmail_adapter) as Arc<dyn MailStorePort>,
        dirty_tx.clone(),
        quiet_config(),
    );

    sync_all_accounts(&[h_imap.clone(), h_gmail.clone()]).await;
    tokio::time::timeout(Duration::from_secs(10), &mut phase2_entered)
        .await
        .expect("Phase 2 barrier reached after all Phase 1 Inboxes complete");

    // Drain currently queued DirtyEvents while Phase 2 is paused on the barrier.
    let mut saw_threads_changed = BTreeMap::from([(imap_acc.id, false), (gmail_acc.id, false)]);
    let mut saw_premature_idle = false;
    while let Ok(ev) = dirty_rx.try_recv() {
        match ev {
            DirtyEvent::ThreadsChanged {
                account_id,
                thread_ids,
            } if !thread_ids.is_empty() => {
                saw_threads_changed.insert(account_id, true);
            }
            DirtyEvent::SyncStatusChanged {
                state: SyncState::Idle,
                ..
            } => {
                saw_premature_idle = true;
            }
            _ => {}
        }
    }
    assert!(
        saw_threads_changed.values().all(|seen| *seen),
        "ThreadsChanged must fire for every account as soon as Phase 1 finishes: {saw_threads_changed:?}"
    );
    assert!(
        !saw_premature_idle,
        "SyncStatusChanged must remain Syncing while Phase 2 is still pending"
    );

    let unified_inbox = store
        .list_threads(&ThreadListQuery {
            account_id: None,
            filter_mode: InboxFilterMode::ActiveOnly,
            limit: 100,
            cursor: None,
        })
        .expect("unified inbox during Phase 2 pause")
        .items;
    assert_eq!(
        unified_inbox.len(),
        2,
        "both accounts' Phase 1 Inbox threads must already be committed in PimStore"
    );
    assert!(
        store
            .list_folder_threads(
                FolderScope::Role(SystemRole::Sent),
                Some(imap_acc.id),
                100,
                None
            )
            .expect("imap sent")
            .items
            .is_empty(),
        "Phase 2 Sent folder must not have synced while paused on barrier"
    );
    assert_eq!(
        gmail_adapter
            .get_sync_cursor(gmail_acc.id)
            .await
            .expect("gmail cursor during initial Phase 2 pause"),
        SyncCursor::None,
        "Gmail initial cursor must remain None until Phase 2 ingests non-Inbox messages"
    );

    // Release Phase 2 and verify full completion.
    tracker.phase2_gate_armed.store(false, Ordering::SeqCst);
    tracker.phase2_release.notify_waiters();
    wait_for_all_idle(&dirty_rx, &[imap_acc.id, gmail_acc.id]).await;

    assert_eq!(
        gmail_adapter
            .get_sync_cursor(gmail_acc.id)
            .await
            .expect("gmail cursor after Phase 2"),
        SyncCursor::Gmail {
            history_id: Some("2001".to_string()),
            backfill_page_token: None,
        }
    );

    // Now test incremental Gmail history batch (2001 -> 2010) with BOTH Inbox and Sent additions,
    // interrupted between Phase 1 and Phase 2 so a fresh coordinator must recover Sent without loss.
    {
        let mut gm = gmail_state.lock().expect("gmail state");
        gm.history_id = "2010".to_string();
        gm.messages.push(GmailMockMessage {
            id: "gm-inc-in",
            thread_id: "gm-inc-t-in",
            labels: vec!["INBOX", "UNREAD"],
            subject: "Incremental Gmail Inbox",
        });
        gm.messages.push(GmailMockMessage {
            id: "gm-inc-sent",
            thread_id: "gm-inc-t-sent",
            labels: vec!["SENT"],
            subject: "Incremental Gmail Sent",
        });
        gm.history_response = json!({
            "history": [{
                "id": "2010",
                "messagesAdded": [
                    {
                        "message": {
                            "id": "gm-inc-in",
                            "threadId": "gm-inc-t-in",
                            "labelIds": ["INBOX", "UNREAD"]
                        }
                    },
                    {
                        "message": {
                            "id": "gm-inc-sent",
                            "threadId": "gm-inc-t-sent",
                            "labelIds": ["SENT"]
                        }
                    }
                ]
            }],
            "historyId": "2010"
        });
    }

    tracker.phase2_gate_armed.store(true, Ordering::SeqCst);
    let inc_phase2_entered = tracker.phase2_entered.notified();
    tokio::pin!(inc_phase2_entered);
    inc_phase2_entered.as_mut().enable();

    h_gmail.sync_now().await.expect("gmail incremental sync");
    tokio::time::timeout(Duration::from_secs(10), &mut inc_phase2_entered)
        .await
        .expect("incremental Phase 2 barrier reached");

    let gmail_inbox_now = store
        .list_threads(&ThreadListQuery {
            account_id: Some(gmail_acc.id),
            filter_mode: InboxFilterMode::ActiveOnly,
            limit: 100,
            cursor: None,
        })
        .expect("gmail inbox")
        .items;
    assert!(
        gmail_inbox_now
            .iter()
            .any(|t| t.subject == "Incremental Gmail Inbox"),
        "incremental Inbox message committed immediately in Phase 1"
    );
    assert_eq!(
        gmail_adapter
            .get_sync_cursor(gmail_acc.id)
            .await
            .expect("gmail cursor held at 2001"),
        SyncCursor::Gmail {
            history_id: Some("2001".to_string()),
            backfill_page_token: None,
        },
        "Gmail historyId must NOT advance to 2010 while gm-inc-sent is still deferred"
    );

    // Interrupt/shut down coordinator before Phase 2 applies gm-inc-sent, then restart fresh.
    h_imap.shutdown().await.expect("shutdown imap");
    j_imap.await.expect("join imap");

    // Verify gm-inc-sent was not yet applied before we restart, then shut down gmail while releasing gate.
    assert!(
        !store
            .list_folder_threads(
                FolderScope::Role(SystemRole::Sent),
                Some(gmail_acc.id),
                100,
                None
            )
            .expect("gmail sent before restart")
            .items
            .iter()
            .any(|t| t.subject == "Incremental Gmail Sent")
    );
    h_gmail.shutdown().await.expect("shutdown gmail");
    // Drop the coordinator's in-memory pending_history_remainder by replacing it via Reconfigure or restart:
    // here releasing the gate after Shutdown lets the actor exit or we verify cursor recovery on a fresh driver
    // if interrupted before Phase 2 ran. To force exit BEFORE Phase 2 runs, test with a second account holding Phase 1!
    tracker.phase2_gate_armed.store(false, Ordering::SeqCst);
    tracker.phase2_release.notify_waiters();
    j_gmail.await.expect("join gmail");

    // Reset cursor to 2001 (simulating process kill while Phase 2 was paused at the barrier above,
    // where SQLite held history_id = "2001" and gm-inc-in was already committed) and spawn a fresh driver.
    gmail_adapter
        .save_sync_cursor(
            gmail_acc.id,
            &SyncCursor::Gmail {
                history_id: Some("2001".to_string()),
                backfill_page_token: None,
            },
        )
        .await
        .expect("restore persisted Phase 1 cursor snapshot");
    let (h_gmail_restarted, j_gmail_restarted) = AccountCoordinator::spawn(
        gmail_acc.id,
        Box::new(
            GmailApiDriver::new(
                Arc::new(StaticToken("gm-tok".to_string())),
                GmailApiConfig::default()
                    .with_base_url(gmail_server.uri())
                    .with_http_config(fast_google_http_config()),
            )
            .expect("restarted gmail driver"),
        ),
        Arc::clone(&gmail_adapter) as Arc<dyn MailStorePort>,
        dirty_tx,
        quiet_config(),
    );
    while dirty_rx.try_recv().is_ok() {}
    h_gmail_restarted
        .sync_now()
        .await
        .expect("sync restarted gmail");
    wait_for_all_idle(&dirty_rx, &[gmail_acc.id]).await;

    let gmail_sent_after = store
        .list_folder_threads(
            FolderScope::Role(SystemRole::Sent),
            Some(gmail_acc.id),
            100,
            None,
        )
        .expect("gmail sent after restart")
        .items;
    assert!(
        gmail_sent_after
            .iter()
            .any(|t| t.subject == "Incremental Gmail Sent"),
        "restarted Gmail coordinator recovers deferred non-Inbox message from held historyId"
    );
    assert_eq!(
        gmail_adapter
            .get_sync_cursor(gmail_acc.id)
            .await
            .expect("gmail cursor advanced to 2010"),
        SyncCursor::Gmail {
            history_id: Some("2010".to_string()),
            backfill_page_token: None,
        }
    );

    h_gmail_restarted.shutdown().await.expect("shutdown");
    j_gmail_restarted.await.expect("join");
}

#[tokio::test]
async fn phase1_failure_or_auth_revoked_on_one_account_never_blocks_healthy_accounts() {
    let dir = TempDir::new().expect("tempdir");
    let store = open_store_in(&dir);
    let tracker = SyncTracker::new();

    let server_c = MailServer::start_with(ServerOptions {
        has_idle: false,
        ..ServerOptions::default()
    })
    .await;
    server_c.deliver("INBOX", mail("c-in", "Healthy C Inbox"));
    server_c.deliver("Sent", mail("c-sent", "Healthy C Sent"));

    let server_d = MailServer::start_with(ServerOptions {
        has_idle: false,
        ..ServerOptions::default()
    })
    .await;
    server_d.deliver("INBOX", mail("d-in", "Healthy D Inbox"));
    server_d.deliver("Archive", mail("d-arch", "Healthy D Archive"));

    let acc_offline = upsert_account(&store, ProviderKind::ImapSmtpCalDav, "offline@example.com");
    let acc_reauth = upsert_account(&store, ProviderKind::ImapSmtpCalDav, "reauth@example.com");
    let acc_c = upsert_account(&store, ProviderKind::ImapSmtpCalDav, "c@example.com");
    let acc_d = upsert_account(&store, ProviderKind::ImapSmtpCalDav, "d@example.com");

    let driver_offline = ObservingDriver::new(
        "offline",
        ImapSmtpConnector::new(imap_config(&server_c), auth()),
        Arc::clone(&tracker),
    )
    .with_persistent_phase1_fault(ConnectorError::Transient(
        "connection timed out".to_string(),
    ));
    let driver_reauth = ObservingDriver::new(
        "reauth",
        ImapSmtpConnector::new(imap_config(&server_c), auth()),
        Arc::clone(&tracker),
    )
    .with_persistent_phase1_fault(ConnectorError::AuthRevoked(
        "oauth token revoked".to_string(),
    ));
    let driver_c = ObservingDriver::new(
        "healthy_c",
        ImapSmtpConnector::new(imap_config(&server_c), auth()),
        Arc::clone(&tracker),
    )
    .with_delays(Duration::from_millis(10), Duration::from_millis(10));
    let driver_d = ObservingDriver::new(
        "healthy_d",
        ImapSmtpConnector::new(imap_config(&server_d), auth()),
        Arc::clone(&tracker),
    )
    .with_delays(Duration::from_millis(20), Duration::from_millis(10));

    let (dirty_tx, dirty_rx) = async_channel::unbounded();
    let (h_off, j_off) = AccountCoordinator::spawn(
        acc_offline.id,
        Box::new(driver_offline),
        Arc::new(PimStoreMailAdapter::new(store.clone())),
        dirty_tx.clone(),
        quiet_config(),
    );
    let (h_auth, j_auth) = AccountCoordinator::spawn(
        acc_reauth.id,
        Box::new(driver_reauth),
        Arc::new(PimStoreMailAdapter::new(store.clone())),
        dirty_tx.clone(),
        quiet_config(),
    );
    let (h_c, j_c) = AccountCoordinator::spawn(
        acc_c.id,
        Box::new(driver_c),
        Arc::new(PimStoreMailAdapter::new(store.clone())),
        dirty_tx.clone(),
        quiet_config(),
    );
    let (h_d, j_d) = AccountCoordinator::spawn(
        acc_d.id,
        Box::new(driver_d),
        Arc::new(PimStoreMailAdapter::new(store.clone())),
        dirty_tx,
        quiet_config(),
    );

    let handles = [h_off.clone(), h_auth.clone(), h_c.clone(), h_d.clone()];
    sync_all_accounts(&handles).await;

    let mut got_backoff = false;
    let mut got_auth_required = false;
    let mut c_idle = false;
    let mut d_idle = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while !(got_backoff && got_auth_required && c_idle && d_idle) {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        assert!(
            !remaining.is_zero(),
            "timed out waiting for fault-isolated sync states"
        );
        let ev = tokio::time::timeout(remaining, dirty_rx.recv())
            .await
            .expect("timeout")
            .expect("channel open");
        if let DirtyEvent::SyncStatusChanged { account_id, state } = ev {
            if account_id == acc_offline.id && matches!(state, SyncState::Backoff { .. }) {
                got_backoff = true;
            } else if account_id == acc_reauth.id && matches!(state, SyncState::AuthRequired { .. })
            {
                got_auth_required = true;
            } else if account_id == acc_c.id && state == SyncState::Idle {
                c_idle = true;
            } else if account_id == acc_d.id && state == SyncState::Idle {
                d_idle = true;
            }
        }
    }

    let trace = tracker.snapshot();
    let last_healthy_p1 = trace
        .iter()
        .rposition(|ev| matches!(ev, TracePhase::Phase1End("healthy_c" | "healthy_d")))
        .expect("healthy Phase 1 end");
    let first_healthy_p2 = trace
        .iter()
        .position(|ev| matches!(ev, TracePhase::Phase2Start(_)))
        .expect("healthy Phase 2 start");
    assert!(
        last_healthy_p1 < first_healthy_p2,
        "healthy sibling accounts still keep Phase 1 Inbox-first ordering when peers fail: {trace:?}"
    );
    assert_eq!(
        store
            .list_threads(&ThreadListQuery {
                account_id: None,
                filter_mode: InboxFilterMode::ActiveOnly,
                limit: 100,
                cursor: None,
            })
            .expect("unified inbox")
            .items
            .len(),
        2
    );
    assert_eq!(
        store
            .list_folder_threads(
                FolderScope::Role(SystemRole::Sent),
                Some(acc_c.id),
                100,
                None
            )
            .expect("c sent")
            .items
            .len(),
        1
    );
    assert_eq!(
        store
            .list_threads(&ThreadListQuery {
                account_id: Some(acc_d.id),
                filter_mode: InboxFilterMode::DoneOnly,
                limit: 100,
                cursor: None,
            })
            .expect("d archive")
            .items
            .len(),
        1
    );

    for h in handles {
        h.shutdown().await.expect("shutdown");
    }
    j_off.await.expect("join");
    j_auth.await.expect("join");
    j_c.await.expect("join");
    j_d.await.expect("join");
}

#[tokio::test]
async fn periodic_poll_wave_and_single_account_sync_preserve_inbox_first_and_outbox_overlay() {
    // Part A: Multi-account periodic poll wave (without manual sync_now / sync_all_accounts)
    let dir = TempDir::new().expect("tempdir");
    let store = open_store_in(&dir);
    let tracker = SyncTracker::new();

    let poll_opts = ServerOptions {
        has_idle: false,
        sync: SyncSupport::PlainUids,
        ..ServerOptions::default()
    };
    let s1 = MailServer::start_with(poll_opts.clone()).await;
    let s2 = MailServer::start_with(poll_opts).await;
    s1.deliver("INBOX", mail("p1-in-1", "Poll 1 Inbox A"));
    s1.deliver("Archive", mail("p1-arch-1", "Poll 1 Archive A"));
    s2.deliver("INBOX", mail("p2-in-1", "Poll 1 Inbox B"));
    s2.deliver("Sent", mail("p2-sent-1", "Poll 1 Sent B"));

    let acc1 = upsert_account(&store, ProviderKind::ImapSmtpCalDav, "poll1@example.com");
    let acc2 = upsert_account(&store, ProviderKind::ImapSmtpCalDav, "poll2@example.com");

    let poll_cfg = CoordinatorConfig {
        focused_poll_interval: Duration::from_millis(200),
        ..quiet_config()
    };
    let (dirty_tx, dirty_rx) = async_channel::unbounded();
    let (h1, j1) = AccountCoordinator::spawn(
        acc1.id,
        Box::new(
            ObservingDriver::new(
                "poll_a",
                ImapSmtpConnector::new(imap_config(&s1), auth()),
                Arc::clone(&tracker),
            )
            .with_delays(Duration::ZERO, Duration::from_millis(25)),
        ),
        Arc::new(PimStoreMailAdapter::new(store.clone())),
        dirty_tx.clone(),
        poll_cfg.clone(),
    );
    let (h2, j2) = AccountCoordinator::spawn(
        acc2.id,
        Box::new(
            ObservingDriver::new(
                "poll_b",
                ImapSmtpConnector::new(imap_config(&s2), auth()),
                Arc::clone(&tracker),
            )
            .with_delays(Duration::from_millis(15), Duration::from_millis(25)),
        ),
        Arc::new(PimStoreMailAdapter::new(store.clone())),
        dirty_tx,
        poll_cfg,
    );

    // Cycle 1 triggered purely by automatic Wake::PollDue.
    wait_for_all_idle(&dirty_rx, &[acc1.id, acc2.id]).await;
    let cycle1 = tracker.snapshot();
    let c1_first_p2 = cycle1
        .iter()
        .position(|ev| matches!(ev, TracePhase::Phase2Start(_)))
        .expect("cycle 1 Phase 2 start");
    assert!(
        cycle1[..c1_first_p2].contains(&TracePhase::Phase1End("poll_a"))
            && cycle1[..c1_first_p2].contains(&TracePhase::Phase1End("poll_b")),
        "initial periodic poll wave must complete all Inboxes before any Phase 2 starts: {cycle1:?}"
    );

    // Deliver Cycle 2 messages and verify the NEXT automatic periodic poll wave ALSO coordinates
    // Phase 1 across both accounts despite Cycle 1's sequential Phase 2 duration!
    tracker.clear();
    while dirty_rx.try_recv().is_ok() {}
    s1.deliver("INBOX", mail("p1-in-2", "Poll 2 Inbox A"));
    s2.deliver("INBOX", mail("p2-in-2", "Poll 2 Inbox B"));
    s2.deliver("Archive", mail("p2-arch-2", "Poll 2 Archive B"));

    eventually("cycle 2 periodic poll wave delivers new mail", || {
        let count = store
            .list_threads(&ThreadListQuery {
                account_id: None,
                filter_mode: InboxFilterMode::ActiveOnly,
                limit: 100,
                cursor: None,
            })
            .expect("unified inbox")
            .items
            .len();
        let done_b = store
            .list_threads(&ThreadListQuery {
                account_id: Some(acc2.id),
                filter_mode: InboxFilterMode::DoneOnly,
                limit: 100,
                cursor: None,
            })
            .expect("b done")
            .items
            .len();
        (count == 4 && done_b == 1).then_some(())
    })
    .await;

    let cycle2 = tracker.snapshot();
    let c2_first_p2 = cycle2
        .iter()
        .position(|ev| matches!(ev, TracePhase::Phase2Start(_)))
        .expect("cycle 2 Phase 2 start");
    assert!(
        cycle2[..c2_first_p2].contains(&TracePhase::Phase1End("poll_a"))
            && cycle2[..c2_first_p2].contains(&TracePhase::Phase1End("poll_b")),
        "subsequent periodic poll wave must also finish both accounts' Phase 1 before Phase 2: {cycle2:?}"
    );

    h1.shutdown().await.expect("shutdown h1");
    h2.shutdown().await.expect("shutdown h2");
    j1.await.expect("join j1");
    j2.await.expect("join j2");

    // Part B: Single-account Inbox-first ordering + paused outbox overlay coherence across Phase 1 -> Phase 2
    let single_server = MailServer::start().await;
    single_server.deliver("INBOX", mail("s-keep-done", "Archive Offline"));
    single_server.deliver("Sent", mail("s-sent-1", "Single Sent 1"));
    let client = Client::connect(&single_server);
    client.sync_ok().await;

    let single_selects: Vec<String> = single_server
        .log()
        .into_iter()
        .filter(|cmd| cmd.starts_with("SELECT "))
        .map(|cmd| cmd.split_whitespace().take(2).collect::<Vec<_>>().join(" "))
        .collect();
    assert_eq!(
        single_selects,
        vec![
            "SELECT INBOX",
            "SELECT Sent",
            "SELECT Drafts",
            "SELECT Archive",
            "SELECT Junk",
            "SELECT Trash",
        ],
        "single-account sync runs INBOX first, then remaining mailboxes sequentially without re-syncing INBOX"
    );

    let tid = client.thread("Archive Offline").id;
    single_server.stop();
    client
        .store
        .mark_done_archive(client.account_id, tid)
        .expect("mark done offline");
    client
        .handle
        .flush_outbox()
        .await
        .expect("flush while offline");
    eventually("outbox paused while offline", || {
        client
            .store
            .outbox_pause(client.account_id)
            .expect("pause")
            .map(|_| ())
    })
    .await;

    single_server.restart().await;
    single_server.deliver("INBOX", mail("s-fresh-in", "Fresh While Reconnecting"));
    single_server.deliver("Drafts", mail("s-fresh-draft", "Draft While Reconnecting"));

    // Full two-phase sync must complete Phase 1 + Phase 2 before emitting Idle, preserve the
    // optimistic Done overlay on "Archive Offline", and then drain the paused outbox move!
    client.sync_ok().await;
    eventually("paused outbox drains after Phase 2", || {
        client
            .store
            .list_pending_mail_outbox(client.account_id)
            .expect("pending outbox")
            .is_empty()
            .then_some(())
    })
    .await;
    let active_subjects: Vec<String> = client.inbox().into_iter().map(|t| t.subject).collect();
    assert_eq!(active_subjects, vec!["Fresh While Reconnecting"]);
    assert_eq!(single_server.count("Archive"), 1);
    assert_eq!(
        client
            .in_folder(FolderScope::Role(SystemRole::Drafts))
            .len(),
        1,
        "Phase 2 synced Drafts before sync_ok returned Idle"
    );

    client.quit().await;
}

#[tokio::test]
async fn replacing_coordinator_mid_sync_clears_stale_holds_and_keeps_all_accounts_polling() {
    let dir = TempDir::new().expect("tempdir");
    let store = open_store_in(&dir);
    let tracker = SyncTracker::new();
    let poll_cfg = CoordinatorConfig {
        focused_poll_interval: Duration::from_millis(60),
        ..quiet_config()
    };

    let server_b = MailServer::start_with(ServerOptions {
        has_idle: false,
        ..ServerOptions::default()
    })
    .await;
    server_b.deliver("INBOX", mail("b-seed", "B Seed Inbox"));
    let acc_a = upsert_account(&store, ProviderKind::GoogleApi, "a@gmail.test");
    let acc_b = upsert_account(&store, ProviderKind::ImapSmtpCalDav, "b@example.com");

    let (dirty_tx, dirty_rx) = async_channel::unbounded();
    let (h_b, j_b) = AccountCoordinator::spawn(
        acc_b.id,
        Box::new(ObservingDriver::new(
            "b",
            ImapSmtpConnector::new(imap_config(&server_b), auth()),
            Arc::clone(&tracker),
        )),
        Arc::new(PimStoreMailAdapter::new(store.clone())),
        dirty_tx.clone(),
        poll_cfg.clone(),
    );
    h_b.sync_now().await.expect("sync B");
    wait_for_all_idle(&dirty_rx, &[acc_b.id]).await;

    let gmail_server = MockServer::start().await;
    let mut old_messages = Vec::new();
    for i in 0..25 {
        old_messages.push(GmailMockMessage {
            id: Box::leak(format!("gm-old-{i}").into_boxed_str()),
            thread_id: Box::leak(format!("gm-old-t-{i}").into_boxed_str()),
            labels: vec!["INBOX", "UNREAD"],
            subject: "Old Gmail Inbox",
        });
    }
    let gmail_state = Arc::new(Mutex::new(GmailMockState {
        history_id: "100".to_string(),
        messages: old_messages,
        history_response: json!({ "history": [], "historyId": "100" }),
    }));
    mount_gmail_server(
        &gmail_server,
        Arc::clone(&gmail_state),
        Arc::clone(&tracker),
    )
    .await;

    let (h_a_old, j_a_old) = AccountCoordinator::spawn(
        acc_a.id,
        Box::new(
            ObservingDriver::new(
                "old_a",
                GmailApiDriver::new(
                    Arc::new(StaticToken("gm-tok".to_string())),
                    GmailApiConfig::default()
                        .with_base_url(gmail_server.uri())
                        .with_http_config(fast_google_http_config()),
                )
                .expect("old Gmail driver"),
                Arc::clone(&tracker),
            )
            .with_delays(Duration::from_millis(250), Duration::ZERO),
        ),
        Arc::new(PimStoreMailAdapter::new(store.clone())),
        dirty_tx.clone(),
        quiet_config(),
    );
    h_a_old.sync_now().await.expect("start old A sync");
    eventually("old A enters Phase 1", || {
        tracker
            .snapshot()
            .iter()
            .any(|event| matches!(event, TracePhase::Phase1Start("old_a")))
            .then_some(())
    })
    .await;

    let server_a = MailServer::start_with(ServerOptions {
        has_idle: false,
        ..ServerOptions::default()
    })
    .await;
    server_a.deliver("INBOX", mail("a-seed", "A Seed Inbox"));
    let (h_a_new, j_a_new) = AccountCoordinator::spawn(
        acc_a.id,
        Box::new(ObservingDriver::new(
            "new_a",
            ImapSmtpConnector::new(imap_config(&server_a), auth()),
            Arc::clone(&tracker),
        )),
        Arc::new(PimStoreMailAdapter::new(store.clone())),
        dirty_tx.clone(),
        poll_cfg.clone(),
    );
    h_a_old.shutdown().await.expect("shutdown old A");
    j_a_old.await.expect("join old A");

    h_a_new.sync_now().await.expect("sync replacement A");
    wait_for_all_idle(&dirty_rx, &[acc_a.id]).await;

    server_b.deliver("INBOX", mail("b-fresh-in", "B Fresh Inbox"));
    server_b.deliver("Archive", mail("b-fresh-arch", "B Fresh Archive"));
    server_a.deliver("INBOX", mail("a-fresh-in", "A Fresh Inbox"));
    server_a.deliver("Archive", mail("a-fresh-arch", "A Fresh Archive"));

    let started = tokio::time::Instant::now();
    wait_until(
        "both accounts keep polling and sync fresh Inbox and Archive mail",
        Duration::from_secs(1),
        || {
            let inbox_b = store
                .list_threads(&ThreadListQuery {
                    account_id: Some(acc_b.id),
                    filter_mode: InboxFilterMode::ActiveOnly,
                    limit: 100,
                    cursor: None,
                })
                .expect("B inbox")
                .items;
            let inbox_a = store
                .list_threads(&ThreadListQuery {
                    account_id: Some(acc_a.id),
                    filter_mode: InboxFilterMode::ActiveOnly,
                    limit: 100,
                    cursor: None,
                })
                .expect("A inbox")
                .items;
            let done_b = store
                .list_threads(&ThreadListQuery {
                    account_id: Some(acc_b.id),
                    filter_mode: InboxFilterMode::DoneOnly,
                    limit: 100,
                    cursor: None,
                })
                .expect("B done")
                .items;
            let done_a = store
                .list_threads(&ThreadListQuery {
                    account_id: Some(acc_a.id),
                    filter_mode: InboxFilterMode::DoneOnly,
                    limit: 100,
                    cursor: None,
                })
                .expect("A done")
                .items;
            let ready = inbox_b.iter().any(|t| t.subject == "B Fresh Inbox")
                && inbox_a.iter().any(|t| t.subject == "A Fresh Inbox")
                && done_b.iter().any(|t| t.subject == "B Fresh Archive")
                && done_a.iter().any(|t| t.subject == "A Fresh Archive");
            ready.then_some(())
        },
    )
    .await;
    assert!(
        started.elapsed() < Duration::from_secs(1),
        "replacement sync took {:?}",
        started.elapsed()
    );

    h_a_new.shutdown().await.expect("shutdown new A");
    h_b.shutdown().await.expect("shutdown B");
    j_a_new.await.expect("join new A");
    j_b.await.expect("join B");
}

#[tokio::test]
async fn blocked_phase2_keeps_other_accounts_outbox_and_inbox_push_active() {
    let dir = TempDir::new().expect("tempdir");
    let store = open_store_in(&dir);
    let tracker = SyncTracker::new();

    let server_a = MailServer::start_with(ServerOptions {
        has_idle: false,
        ..ServerOptions::default()
    })
    .await;
    server_a.deliver("INBOX", mail("a-in", "Account A Inbox"));
    let server_b = MailServer::start_with(ServerOptions {
        has_idle: false,
        ..ServerOptions::default()
    })
    .await;
    server_b.deliver("INBOX", mail("b-seed", "Account B Seed"));

    let acc_a = upsert_account(&store, ProviderKind::ImapSmtpCalDav, "a@example.com");
    let acc_b = upsert_account(&store, ProviderKind::ImapSmtpCalDav, "b@example.com");

    let push = ManualPush::new();
    let (dirty_tx, dirty_rx) = async_channel::unbounded();
    let (h_a, j_a) = AccountCoordinator::spawn(
        acc_a.id,
        Box::new(ObservingDriver::new(
            "a",
            ImapSmtpConnector::new(imap_config(&server_a), auth()),
            Arc::clone(&tracker),
        )),
        Arc::new(PimStoreMailAdapter::new(store.clone())),
        dirty_tx.clone(),
        quiet_config(),
    );
    let (h_b, j_b) = AccountCoordinator::spawn(
        acc_b.id,
        Box::new(
            ObservingDriver::new(
                "b",
                ImapSmtpConnector::new(imap_config(&server_b), auth()),
                Arc::clone(&tracker),
            )
            .with_manual_push(Arc::clone(&push)),
        ),
        Arc::new(PimStoreMailAdapter::new(store.clone())),
        dirty_tx.clone(),
        quiet_config(),
    );

    tracker.phase2_gate_armed.store(true, Ordering::SeqCst);
    let phase2_entered = tracker.phase2_entered.notified();
    tokio::pin!(phase2_entered);
    phase2_entered.as_mut().enable();

    sync_all_accounts(&[h_a.clone(), h_b.clone()]).await;
    tokio::time::timeout(Duration::from_secs(10), &mut phase2_entered)
        .await
        .expect("Account A enters Phase 2");
    push.wait_until_listening().await;

    let seed_thread = store
        .list_threads(&ThreadListQuery {
            account_id: Some(acc_b.id),
            filter_mode: InboxFilterMode::ActiveOnly,
            limit: 100,
            cursor: None,
        })
        .expect("B seed inbox")
        .items
        .into_iter()
        .find(|thread| thread.subject == "Account B Seed")
        .expect("B seed thread");
    store
        .mark_done_archive(acc_b.id, seed_thread.id)
        .expect("archive B seed locally");
    h_b.flush_outbox().await.expect("flush B outbox");
    wait_until(
        "outgoing archive reaches Account B's server while A holds Phase 2",
        Duration::from_secs(1),
        || (server_b.live_count("Archive") == 1).then_some(()),
    )
    .await;

    push.wait_until_listening().await;
    let pushed_at = tokio::time::Instant::now();
    server_b.deliver(
        "INBOX",
        mail("b-pushed", "Pushed While Waiting For Phase 2"),
    );
    push.trigger();
    wait_until(
        "pushed Inbox mail commits while A still holds Phase 2",
        Duration::from_secs(1),
        || {
            let threads = store
                .list_threads(&ThreadListQuery {
                    account_id: Some(acc_b.id),
                    filter_mode: InboxFilterMode::ActiveOnly,
                    limit: 100,
                    cursor: None,
                })
                .expect("B inbox")
                .items;
            threads
                .iter()
                .any(|thread| thread.subject == "Pushed While Waiting For Phase 2")
                .then_some(())
        },
    )
    .await;
    assert!(
        pushed_at.elapsed() < Duration::from_secs(1),
        "push took {:?}",
        pushed_at.elapsed()
    );
    assert!(
        tracker.phase2_gate_armed.load(Ordering::SeqCst),
        "Account A must still be blocked inside Phase 2"
    );

    tracker.phase2_gate_armed.store(false, Ordering::SeqCst);
    tracker.phase2_release.notify_waiters();
    wait_for_all_idle(&dirty_rx, &[acc_a.id, acc_b.id]).await;

    h_a.shutdown().await.expect("shutdown A");
    h_b.shutdown().await.expect("shutdown B");
    j_a.await.expect("join A");
    j_b.await.expect("join B");
}

#[tokio::test]
async fn inbox_pushes_never_starve_non_inbox_phase2_poll_or_gmail_deferred_history() {
    let dir = TempDir::new().expect("tempdir");
    let store = open_store_in(&dir);
    let tracker = SyncTracker::new();

    let server = MailServer::start_with(ServerOptions {
        has_idle: false,
        ..ServerOptions::default()
    })
    .await;
    server.deliver("INBOX", mail("seed-in", "Seed Inbox"));
    let acc = upsert_account(&store, ProviderKind::ImapSmtpCalDav, "storm@example.com");
    let push = ManualPush::new();
    let (dirty_tx, dirty_rx) = async_channel::unbounded();
    let storm_cfg = CoordinatorConfig {
        focused_poll_interval: Duration::from_millis(400),
        focused_status_interval: Duration::from_millis(400),
        ..quiet_config()
    };
    let (h, j) = AccountCoordinator::spawn(
        acc.id,
        Box::new(
            ObservingDriver::new(
                "storm",
                ImapSmtpConnector::new(imap_config(&server), auth()),
                Arc::clone(&tracker),
            )
            .with_manual_push(Arc::clone(&push)),
        ),
        Arc::new(PimStoreMailAdapter::new(store.clone())),
        dirty_tx,
        storm_cfg,
    );
    h.sync_now().await.expect("initial storm sync");
    wait_for_all_idle(&dirty_rx, &[acc.id]).await;
    push.wait_until_listening().await;

    server.deliver("Archive", mail("arch-storm", "Archive Storm Mail"));
    let pushes = async {
        for i in 0..10 {
            tokio::time::sleep(Duration::from_millis(150)).await;
            server.deliver(
                "INBOX",
                mail(&format!("storm-{i}"), &format!("Storm Inbox {i}")),
            );
            push.trigger();
        }
    };
    let archive_ready = async {
        wait_until(
            "Archive syncs on schedule during continuous Inbox pushes",
            Duration::from_secs(1),
            || {
                let threads = store
                    .list_threads(&ThreadListQuery {
                        account_id: Some(acc.id),
                        filter_mode: InboxFilterMode::DoneOnly,
                        limit: 100,
                        cursor: None,
                    })
                    .expect("archive threads")
                    .items;
                threads
                    .iter()
                    .any(|thread| thread.subject == "Archive Storm Mail")
                    .then_some(())
            },
        )
        .await;
    };
    let ((), ()) = tokio::join!(pushes, archive_ready);
    h.shutdown().await.expect("shutdown storm account");
    j.await.expect("join storm account");

    let dir_g = TempDir::new().expect("tempdir");
    let store_g = open_store_in(&dir_g);
    let gmail_server = MockServer::start().await;
    let gmail_state = Arc::new(Mutex::new(GmailMockState {
        history_id: "100".to_string(),
        messages: vec![
            GmailMockMessage {
                id: "gm-seed-in",
                thread_id: "gm-t-seed-in",
                labels: vec!["INBOX", "UNREAD"],
                subject: "Gmail Seed Inbox",
            },
            GmailMockMessage {
                id: "gm-seed-sent",
                thread_id: "gm-t-seed-sent",
                labels: vec!["SENT"],
                subject: "Gmail Seed Sent",
            },
        ],
        history_response: json!({ "history": [], "historyId": "100" }),
    }));
    mount_gmail_server(
        &gmail_server,
        Arc::clone(&gmail_state),
        Arc::clone(&tracker),
    )
    .await;
    let acc_g = upsert_account(&store_g, ProviderKind::GoogleApi, "deferred@gmail.test");
    let push_g = ManualPush::new();
    let (dirty_tx_g, dirty_rx_g) = async_channel::unbounded();
    let (h_g, j_g) = AccountCoordinator::spawn(
        acc_g.id,
        Box::new(
            ObservingDriver::new(
                "gmail_deferred",
                GmailApiDriver::new(
                    Arc::new(StaticToken("gm-tok".to_string())),
                    GmailApiConfig::default()
                        .with_base_url(gmail_server.uri())
                        .with_http_config(fast_google_http_config()),
                )
                .expect("Gmail deferred driver"),
                Arc::clone(&tracker),
            )
            .with_manual_push(Arc::clone(&push_g)),
        ),
        Arc::new(PimStoreMailAdapter::new(store_g.clone())),
        dirty_tx_g,
        quiet_config(),
    );
    h_g.sync_now().await.expect("initial Gmail sync");
    wait_for_all_idle(&dirty_rx_g, &[acc_g.id]).await;
    push_g.wait_until_listening().await;

    {
        let mut gm = gmail_state.lock().expect("gmail state");
        gm.history_id = "110".to_string();
        gm.messages.push(GmailMockMessage {
            id: "gm-push-in",
            thread_id: "gm-t-push-in",
            labels: vec!["INBOX", "UNREAD"],
            subject: "Gmail Push Inbox",
        });
        gm.messages.push(GmailMockMessage {
            id: "gm-push-sent",
            thread_id: "gm-t-push-sent",
            labels: vec!["SENT"],
            subject: "Gmail Push Sent",
        });
        gm.history_response = json!({
            "history": [{
                "id": "110",
                "messagesAdded": [
                    {
                        "message": {
                            "id": "gm-push-in",
                            "threadId": "gm-t-push-in",
                            "labelIds": ["INBOX", "UNREAD"]
                        }
                    },
                    {
                        "message": {
                            "id": "gm-push-sent",
                            "threadId": "gm-t-push-sent",
                            "labelIds": ["SENT"]
                        }
                    }
                ]
            }],
            "historyId": "110"
        });
    }

    let pushed_at = tokio::time::Instant::now();
    push_g.trigger();
    let expected_cursor = SyncCursor::Gmail {
        history_id: Some("110".to_string()),
        backfill_page_token: None,
    };
    wait_until(
        "Gmail deferred non-Inbox history drains right after an Inbox push",
        Duration::from_secs(1),
        || {
            let sent = store_g
                .list_folder_threads(
                    FolderScope::Role(SystemRole::Sent),
                    Some(acc_g.id),
                    100,
                    None,
                )
                .expect("Gmail sent")
                .items;
            let inbox = store_g
                .list_threads(&ThreadListQuery {
                    account_id: Some(acc_g.id),
                    filter_mode: InboxFilterMode::ActiveOnly,
                    limit: 100,
                    cursor: None,
                })
                .expect("Gmail inbox")
                .items;
            let cursor_saved = store_g
                .get_account(acc_g.id)
                .expect("read gmail account")
                .is_some_and(|account| account.mail_sync_cursor == expected_cursor);
            (sent.iter().any(|t| t.subject == "Gmail Push Sent")
                && inbox.iter().any(|t| t.subject == "Gmail Push Inbox")
                && cursor_saved)
                .then_some(())
        },
    )
    .await;
    assert!(
        pushed_at.elapsed() < Duration::from_secs(1),
        "Gmail deferred history took {:?}",
        pushed_at.elapsed()
    );

    h_g.shutdown().await.expect("shutdown Gmail account");
    j_g.await.expect("join Gmail account");
}

#[tokio::test]
async fn gmail_initial_sync_retries_after_transient_batch_store_error_without_losing_inbox() {
    let dir = TempDir::new().expect("tempdir");
    let store = open_store_in(&dir);
    let tracker = SyncTracker::new();

    let gmail_server = MockServer::start().await;
    let gmail_state = Arc::new(Mutex::new(GmailMockState {
        history_id: "500".to_string(),
        messages: vec![
            GmailMockMessage {
                id: "in1",
                thread_id: "t-in1",
                labels: vec!["INBOX", "UNREAD"],
                subject: "Retry Inbox 1",
            },
            GmailMockMessage {
                id: "in2",
                thread_id: "t-in2",
                labels: vec!["INBOX", "UNREAD"],
                subject: "Retry Inbox 2",
            },
            GmailMockMessage {
                id: "sent1",
                thread_id: "t-sent1",
                labels: vec!["SENT"],
                subject: "Retry Sent 1",
            },
        ],
        history_response: json!({ "history": [], "historyId": "500" }),
    }));
    mount_gmail_server(
        &gmail_server,
        Arc::clone(&gmail_state),
        Arc::clone(&tracker),
    )
    .await;
    let acc = upsert_account(&store, ProviderKind::GoogleApi, "retry@gmail.test");

    let inner: Arc<dyn MailStorePort> = Arc::new(PimStoreMailAdapter::new(store.clone()));
    let faulty = Arc::new(FaultyStore::new(inner));
    let store_port: Arc<dyn MailStorePort> = faulty.clone();
    let (dirty_tx, dirty_rx) = async_channel::unbounded();
    let (h, j) = AccountCoordinator::spawn(
        acc.id,
        Box::new(
            GmailApiDriver::new(
                Arc::new(StaticToken("gm-tok".to_string())),
                GmailApiConfig::default()
                    .with_base_url(gmail_server.uri())
                    .with_http_config(fast_google_http_config()),
            )
            .expect("Gmail retry driver"),
        ),
        store_port,
        dirty_tx,
        quiet_config(),
    );

    h.sync_now().await.expect("first Gmail sync");
    let first_outcome = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let event = dirty_rx.recv().await.expect("dirty channel open");
            if let DirtyEvent::SyncStatusChanged { account_id, state } = event
                && account_id == acc.id
                && !state.is_syncing()
            {
                return state;
            }
        }
    })
    .await
    .expect("first sync reports an outcome");
    assert!(
        matches!(first_outcome, SyncState::Error { .. }),
        "first sync should fail at the store: {first_outcome:?}"
    );
    assert_eq!(faulty.failed_batches(), 1);

    h.sync_now().await.expect("retry Gmail sync");
    wait_for_all_idle(&dirty_rx, &[acc.id]).await;

    let inbox = store
        .list_threads(&ThreadListQuery {
            account_id: Some(acc.id),
            filter_mode: InboxFilterMode::ActiveOnly,
            limit: 100,
            cursor: None,
        })
        .expect("Retry inbox")
        .items;
    let sent = store
        .list_folder_threads(FolderScope::Role(SystemRole::Sent), Some(acc.id), 100, None)
        .expect("Retry sent")
        .items;
    assert!(inbox.iter().any(|t| t.subject == "Retry Inbox 1"));
    assert!(inbox.iter().any(|t| t.subject == "Retry Inbox 2"));
    assert!(sent.iter().any(|t| t.subject == "Retry Sent 1"));
    assert_eq!(
        store
            .get_account(acc.id)
            .expect("read account")
            .expect("account exists")
            .mail_sync_cursor,
        SyncCursor::Gmail {
            history_id: Some("500".to_string()),
            backfill_page_token: None,
        }
    );

    h.shutdown().await.expect("shutdown retry coordinator");
    j.await.expect("join retry coordinator");
}

#[tokio::test]
async fn idle_polling_account_syncs_inbox_while_another_holds_phase2_permit() {
    let dir = TempDir::new().expect("tempdir");
    let store = open_store_in(&dir);
    let tracker = SyncTracker::new();

    let server_a = MailServer::start_with(ServerOptions {
        has_idle: false,
        ..ServerOptions::default()
    })
    .await;
    server_a.deliver("INBOX", mail("a-seed", "A Seed Inbox"));
    let server_b = MailServer::start_with(ServerOptions {
        has_idle: false,
        ..ServerOptions::default()
    })
    .await;
    server_b.deliver("INBOX", mail("b-seed", "B Seed Inbox"));

    let acc_a = upsert_account(&store, ProviderKind::ImapSmtpCalDav, "a@example.com");
    let acc_b = upsert_account(&store, ProviderKind::ImapSmtpCalDav, "b@example.com");
    let (dirty_tx, dirty_rx) = async_channel::unbounded();
    let b_cfg = CoordinatorConfig {
        focused_poll_interval: Duration::from_millis(100),
        ..quiet_config()
    };

    let (h_b, j_b) = AccountCoordinator::spawn(
        acc_b.id,
        Box::new(ObservingDriver::new(
            "b",
            ImapSmtpConnector::new(imap_config(&server_b), auth()),
            Arc::clone(&tracker),
        )),
        Arc::new(PimStoreMailAdapter::new(store.clone())),
        dirty_tx.clone(),
        b_cfg,
    );
    h_b.sync_now().await.expect("sync B");
    wait_for_all_idle(&dirty_rx, &[acc_b.id]).await;

    let (h_a, j_a) = AccountCoordinator::spawn(
        acc_a.id,
        Box::new(
            ObservingDriver::new(
                "a",
                ImapSmtpConnector::new(imap_config(&server_a), auth()),
                Arc::clone(&tracker),
            )
            .with_delays(Duration::ZERO, Duration::from_secs(2)),
        ),
        Arc::new(PimStoreMailAdapter::new(store.clone())),
        dirty_tx.clone(),
        quiet_config(),
    );
    h_a.sync_now().await.expect("sync A");
    wait_until(
        "Account A enters its slow Phase 2",
        Duration::from_secs(10),
        || {
            tracker
                .snapshot()
                .contains(&TracePhase::Phase2Start("a"))
                .then_some(())
        },
    )
    .await;

    let delivered_at = tokio::time::Instant::now();
    server_b.deliver("INBOX", mail("b-during", "B Arrived During A Phase 2"));
    wait_until(
        "polling account B commits Inbox mail while A holds Phase 2",
        Duration::from_secs(1),
        || {
            let threads = store
                .list_threads(&ThreadListQuery {
                    account_id: Some(acc_b.id),
                    filter_mode: InboxFilterMode::ActiveOnly,
                    limit: 100,
                    cursor: None,
                })
                .expect("B inbox")
                .items;
            threads
                .iter()
                .any(|thread| thread.subject == "B Arrived During A Phase 2")
                .then_some(())
        },
    )
    .await;
    assert!(
        delivered_at.elapsed() < Duration::from_secs(1),
        "B inbox poll took {:?}",
        delivered_at.elapsed()
    );
    assert!(
        !tracker.snapshot().contains(&TracePhase::Phase2End("a")),
        "Account A should still be inside its slow Phase 2"
    );

    h_a.shutdown().await.expect("shutdown A");
    h_b.shutdown().await.expect("shutdown B");
    j_a.await.expect("join A");
    j_b.await.expect("join B");
}

#[tokio::test]
async fn backfill_windows_wait_for_phase2_permit_and_run_sequentially() {
    let dir = TempDir::new().expect("tempdir");
    let store = open_store_in(&dir);
    let tracker = SyncTracker::new();

    let server_a = MailServer::start_with(ServerOptions {
        has_idle: false,
        ..ServerOptions::default()
    })
    .await;
    server_a.deliver("INBOX", mail("a-in", "A Inbox"));
    server_a.deliver("Archive", mail("arch-old-1", "Older Archive 1"));
    server_a.deliver("Archive", mail("arch-old-2", "Older Archive 2"));
    let server_b = MailServer::start_with(ServerOptions {
        has_idle: false,
        ..ServerOptions::default()
    })
    .await;
    server_b.deliver("INBOX", mail("b-in", "B Inbox"));

    let acc_a = upsert_account(&store, ProviderKind::ImapSmtpCalDav, "a@example.com");
    let acc_b = upsert_account(&store, ProviderKind::ImapSmtpCalDav, "b@example.com");
    let mut config_a = imap_config(&server_a);
    config_a.eager_body_messages = 1;
    let (dirty_tx, dirty_rx) = async_channel::unbounded();

    let (h_a, j_a) = AccountCoordinator::spawn(
        acc_a.id,
        Box::new(ObservingDriver::new(
            "a",
            ImapSmtpConnector::new(config_a, auth()),
            Arc::clone(&tracker),
        )),
        Arc::new(PimStoreMailAdapter::new(store.clone())),
        dirty_tx.clone(),
        quiet_config(),
    );
    h_a.set_power_focus(PowerFocusState::BatteryLowPower)
        .await
        .expect("pause A backfill");
    h_a.sync_now().await.expect("initial A sync");
    wait_for_all_idle(&dirty_rx, &[acc_a.id]).await;
    let initial_archive = store
        .list_threads(&ThreadListQuery {
            account_id: Some(acc_a.id),
            filter_mode: InboxFilterMode::DoneOnly,
            limit: 100,
            cursor: None,
        })
        .expect("initial A archive")
        .items;
    assert_eq!(
        initial_archive.len(),
        1,
        "A initial window should leave Archive backfill pending: {initial_archive:?}"
    );

    let (h_b, j_b) = AccountCoordinator::spawn(
        acc_b.id,
        Box::new(
            ObservingDriver::new(
                "b",
                ImapSmtpConnector::new(imap_config(&server_b), auth()),
                Arc::clone(&tracker),
            )
            .with_delays(Duration::ZERO, Duration::from_secs(1)),
        ),
        Arc::new(PimStoreMailAdapter::new(store.clone())),
        dirty_tx.clone(),
        quiet_config(),
    );
    tracker.clear();
    h_b.sync_now().await.expect("sync B");
    wait_until(
        "Account B holds the Phase 2 permit",
        Duration::from_secs(10),
        || {
            tracker
                .snapshot()
                .contains(&TracePhase::Phase2Start("b"))
                .then_some(())
        },
    )
    .await;

    h_a.set_power_focus(PowerFocusState::Focused)
        .await
        .expect("resume A backfill");
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(
        tracker.backfill_calls("a"),
        0,
        "A backfill must not run while B holds the Phase 2 permit"
    );

    wait_until(
        "A Archive backfill runs after B releases the Phase 2 permit",
        Duration::from_secs(4),
        || {
            let archive = store
                .list_threads(&ThreadListQuery {
                    account_id: Some(acc_a.id),
                    filter_mode: InboxFilterMode::DoneOnly,
                    limit: 100,
                    cursor: None,
                })
                .expect("A archive after backfill")
                .items;
            (tracker.backfill_calls("a") > 0
                && archive
                    .iter()
                    .any(|thread| thread.subject == "Older Archive 1"))
            .then_some(())
        },
    )
    .await;

    h_a.shutdown().await.expect("shutdown A");
    h_b.shutdown().await.expect("shutdown B");
    j_a.await.expect("join A");
    j_b.await.expect("join B");
}

#[tokio::test]
async fn waiting_polling_account_finishing_phase1_last_polls_inbox_during_peer_phase2() {
    let dir = TempDir::new().expect("tempdir");
    let store = open_store_in(&dir);
    let tracker = SyncTracker::new();

    let server_a = MailServer::start_with(ServerOptions {
        has_idle: false,
        ..ServerOptions::default()
    })
    .await;
    server_a.deliver("INBOX", mail("a-seed", "A Seed Inbox"));
    let server_b = MailServer::start_with(ServerOptions {
        has_idle: false,
        ..ServerOptions::default()
    })
    .await;
    server_b.deliver("INBOX", mail("b-seed", "B Seed Inbox"));

    let acc_a = upsert_account(&store, ProviderKind::ImapSmtpCalDav, "a@example.com");
    let acc_b = upsert_account(&store, ProviderKind::ImapSmtpCalDav, "b@example.com");
    let (dirty_tx, _dirty_rx) = async_channel::unbounded();
    let b_cfg = CoordinatorConfig {
        focused_poll_interval: Duration::from_millis(100),
        ..quiet_config()
    };

    let (h_a, j_a) = AccountCoordinator::spawn(
        acc_a.id,
        Box::new(
            ObservingDriver::new(
                "a",
                ImapSmtpConnector::new(imap_config(&server_a), auth()),
                Arc::clone(&tracker),
            )
            .with_delays(Duration::ZERO, Duration::from_secs(2)),
        ),
        Arc::new(PimStoreMailAdapter::new(store.clone())),
        dirty_tx.clone(),
        quiet_config(),
    );
    let (h_b, j_b) = AccountCoordinator::spawn(
        acc_b.id,
        Box::new(
            ObservingDriver::new(
                "b",
                ImapSmtpConnector::new(imap_config(&server_b), auth()),
                Arc::clone(&tracker),
            )
            .with_delays(Duration::from_millis(400), Duration::ZERO),
        ),
        Arc::new(PimStoreMailAdapter::new(store.clone())),
        dirty_tx.clone(),
        b_cfg,
    );

    sync_all_accounts(&[h_a.clone(), h_b.clone()]).await;
    wait_until(
        "A enters its slow Phase 2 after B finishes Phase 1 last",
        Duration::from_secs(10),
        || {
            let snapshot = tracker.snapshot();
            (snapshot.contains(&TracePhase::Phase1End("b"))
                && snapshot.contains(&TracePhase::Phase2Start("a")))
            .then_some(())
        },
    )
    .await;

    let delivered_at = tokio::time::Instant::now();
    server_b.deliver(
        "INBOX",
        mail("b-during-last", "B Arrived After Phase 1 Last"),
    );
    wait_until(
        "waiting account B polls Inbox while A holds Phase 2",
        Duration::from_secs(1),
        || {
            let threads = store
                .list_threads(&ThreadListQuery {
                    account_id: Some(acc_b.id),
                    filter_mode: InboxFilterMode::ActiveOnly,
                    limit: 100,
                    cursor: None,
                })
                .expect("B inbox")
                .items;
            threads
                .iter()
                .any(|thread| thread.subject == "B Arrived After Phase 1 Last")
                .then_some(())
        },
    )
    .await;
    assert!(
        delivered_at.elapsed() < Duration::from_secs(1),
        "B polling during A Phase 2 took {:?}",
        delivered_at.elapsed()
    );
    assert!(
        !tracker.snapshot().contains(&TracePhase::Phase2End("a")),
        "Account A should still be inside its slow Phase 2"
    );

    h_a.shutdown().await.expect("shutdown A");
    h_b.shutdown().await.expect("shutdown B");
    j_a.await.expect("join A");
    j_b.await.expect("join B");
}

#[tokio::test]
async fn urgent_outbox_flush_runs_before_queued_phase2() {
    let dir = TempDir::new().expect("tempdir");
    let store = open_store_in(&dir);
    let tracker = SyncTracker::new();

    let server = MailServer::start_with(ServerOptions {
        has_idle: false,
        ..ServerOptions::default()
    })
    .await;
    server.deliver("INBOX", mail("flush-seed", "Flush Seed"));

    let acc = upsert_account(&store, ProviderKind::ImapSmtpCalDav, "flush@example.com");
    let (dirty_tx, dirty_rx) = async_channel::unbounded();
    let (handle, join) = AccountCoordinator::spawn(
        acc.id,
        Box::new(
            ObservingDriver::new(
                "flush",
                ImapSmtpConnector::new(imap_config(&server), auth()),
                Arc::clone(&tracker),
            )
            .with_delays(Duration::from_millis(300), Duration::from_millis(1500)),
        ),
        Arc::new(PimStoreMailAdapter::new(store.clone())),
        dirty_tx,
        quiet_config(),
    );
    handle.sync_now().await.expect("initial sync");
    wait_for_all_idle(&dirty_rx, &[acc.id]).await;

    let thread_id = store
        .list_threads(&ThreadListQuery {
            account_id: Some(acc.id),
            filter_mode: InboxFilterMode::ActiveOnly,
            limit: 100,
            cursor: None,
        })
        .expect("initial inbox")
        .items
        .into_iter()
        .find(|thread| thread.subject == "Flush Seed")
        .expect("seed thread")
        .id;

    tracker.clear();
    server.deliver("INBOX", mail("flush-next", "Flush Next Inbox"));
    handle.sync_now().await.expect("second sync");
    wait_until("second sync enters Phase 1", Duration::from_secs(5), || {
        tracker
            .snapshot()
            .contains(&TracePhase::Phase1Start("flush"))
            .then_some(())
    })
    .await;

    store
        .mark_done_archive(acc.id, thread_id)
        .expect("archive locally");
    let flushed_at = tokio::time::Instant::now();
    handle.flush_outbox().await.expect("flush outbox");
    wait_until(
        "archive reaches server before slow Phase 2 completes",
        Duration::from_secs(1),
        || (server.live_count("Archive") == 1).then_some(()),
    )
    .await;
    assert!(
        flushed_at.elapsed() < Duration::from_secs(1),
        "urgent outbox flush took {:?}",
        flushed_at.elapsed()
    );
    assert!(
        !tracker.snapshot().contains(&TracePhase::Phase2End("flush")),
        "outbox must drain before Phase 2 finishes"
    );

    handle.shutdown().await.expect("shutdown");
    join.await.expect("join");
}

#[tokio::test]
async fn finished_account_polls_inbox_on_schedule_while_peer_runs_slow_phase2() {
    let dir = TempDir::new().expect("tempdir");
    let store = open_store_in(&dir);
    let tracker = SyncTracker::new();

    let server_a = MailServer::start_with(ServerOptions {
        has_idle: false,
        ..ServerOptions::default()
    })
    .await;
    server_a.deliver("INBOX", mail("a-seed", "A Seed Inbox"));
    let server_b = MailServer::start_with(ServerOptions {
        has_idle: false,
        ..ServerOptions::default()
    })
    .await;
    server_b.deliver("INBOX", mail("b-seed", "B Seed Inbox"));

    let acc_a = upsert_account(&store, ProviderKind::ImapSmtpCalDav, "a@example.com");
    let acc_b = upsert_account(&store, ProviderKind::ImapSmtpCalDav, "b@example.com");
    let (dirty_tx, _dirty_rx) = async_channel::unbounded();
    let poll_cfg = CoordinatorConfig {
        focused_poll_interval: Duration::from_millis(300),
        ..quiet_config()
    };

    let (h_a, j_a) = AccountCoordinator::spawn(
        acc_a.id,
        Box::new(ObservingDriver::new(
            "a",
            ImapSmtpConnector::new(imap_config(&server_a), auth()),
            Arc::clone(&tracker),
        )),
        Arc::new(PimStoreMailAdapter::new(store.clone())),
        dirty_tx.clone(),
        poll_cfg.clone(),
    );
    let (h_b, j_b) = AccountCoordinator::spawn(
        acc_b.id,
        Box::new(
            ObservingDriver::new(
                "b",
                ImapSmtpConnector::new(imap_config(&server_b), auth()),
                Arc::clone(&tracker),
            )
            .with_delays(Duration::ZERO, Duration::from_secs(2)),
        ),
        Arc::new(PimStoreMailAdapter::new(store.clone())),
        dirty_tx,
        poll_cfg,
    );

    wait_until(
        "B is in its slow Phase 2 after A finished Phase 2",
        Duration::from_secs(10),
        || {
            let snapshot = tracker.snapshot();
            (snapshot.contains(&TracePhase::Phase2Start("b"))
                && snapshot.contains(&TracePhase::Phase2End("a")))
            .then_some(())
        },
    )
    .await;

    let delivered_at = tokio::time::Instant::now();
    server_a.deliver("INBOX", mail("a-during-b", "A Arrived During B Phase 2"));
    wait_until(
        "finished account A polls Inbox while B holds Phase 2",
        Duration::from_secs(1),
        || {
            let threads = store
                .list_threads(&ThreadListQuery {
                    account_id: Some(acc_a.id),
                    filter_mode: InboxFilterMode::ActiveOnly,
                    limit: 100,
                    cursor: None,
                })
                .expect("A inbox")
                .items;
            threads
                .iter()
                .any(|thread| thread.subject == "A Arrived During B Phase 2")
                .then_some(())
        },
    )
    .await;
    assert!(
        delivered_at.elapsed() < Duration::from_secs(1),
        "A polling during B Phase 2 took {:?}",
        delivered_at.elapsed()
    );
    assert!(
        !tracker.snapshot().contains(&TracePhase::Phase2End("b")),
        "Account B should still be inside its slow Phase 2"
    );

    h_a.shutdown().await.expect("shutdown A");
    h_b.shutdown().await.expect("shutdown B");
    j_a.await.expect("join A");
    j_b.await.expect("join B");
}

#[tokio::test]
async fn outbox_auth_revoked_while_phase2_queued_keeps_auth_required_until_reconnect() {
    let dir = TempDir::new().expect("tempdir");
    let store = open_store_in(&dir);
    let tracker = SyncTracker::new();

    let server = MailServer::start_with(ServerOptions {
        has_idle: false,
        ..ServerOptions::default()
    })
    .await;
    server.deliver("INBOX", mail("auth-seed", "Auth Pause Seed"));

    let acc = upsert_account(&store, ProviderKind::ImapSmtpCalDav, "authp@example.com");
    let (dirty_tx, dirty_rx) = async_channel::unbounded();
    let (handle, join) = AccountCoordinator::spawn(
        acc.id,
        Box::new(
            ObservingDriver::new(
                "auth_pause",
                ImapSmtpConnector::new(imap_config(&server), auth()),
                Arc::clone(&tracker),
            )
            .with_delays(Duration::from_millis(200), Duration::from_millis(300))
            .with_mutation_fault(ConnectorError::AuthRevoked(
                "smtp credential revoked".to_string(),
            )),
        ),
        Arc::new(PimStoreMailAdapter::new(store.clone())),
        dirty_tx.clone(),
        quiet_config(),
    );
    handle.sync_now().await.expect("initial sync");
    wait_for_all_idle(&dirty_rx, &[acc.id]).await;

    let thread_id = store
        .list_threads(&ThreadListQuery {
            account_id: Some(acc.id),
            filter_mode: InboxFilterMode::ActiveOnly,
            limit: 100,
            cursor: None,
        })
        .expect("initial inbox")
        .items
        .into_iter()
        .find(|thread| thread.subject == "Auth Pause Seed")
        .expect("seed thread")
        .id;

    tracker.clear();
    server.deliver("INBOX", mail("auth-next", "Auth Pause Next Inbox"));
    handle.sync_now().await.expect("second sync");
    wait_until("second sync enters Phase 1", Duration::from_secs(5), || {
        tracker
            .snapshot()
            .contains(&TracePhase::Phase1Start("auth_pause"))
            .then_some(())
    })
    .await;

    store
        .mark_done_archive(acc.id, thread_id)
        .expect("archive locally");
    handle.flush_outbox().await.expect("flush outbox");

    let mut saw_auth_required = false;
    let mut saw_idle_before_auth = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while !saw_auth_required {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        assert!(!remaining.is_zero(), "timed out waiting for AuthRequired");
        let event = tokio::time::timeout(remaining, dirty_rx.recv())
            .await
            .expect("dirty timeout")
            .expect("dirty channel open");
        if let DirtyEvent::SyncStatusChanged { account_id, state } = event
            && account_id == acc.id
        {
            if matches!(state, SyncState::AuthRequired { .. }) {
                saw_auth_required = true;
            } else if state == SyncState::Idle {
                saw_idle_before_auth = true;
            }
        }
    }
    assert!(
        !saw_idle_before_auth,
        "Idle must not be emitted before AuthRequired"
    );

    let idle_after = tokio::time::timeout(Duration::from_millis(700), async {
        loop {
            match dirty_rx.recv().await {
                Ok(DirtyEvent::SyncStatusChanged {
                    account_id,
                    state: SyncState::Idle,
                }) if account_id == acc.id => return true,
                Ok(_) => {}
                Err(_) => return false,
            }
        }
    })
    .await;
    assert!(
        idle_after.is_err(),
        "AuthRequired must never be overwritten by Idle while auth is paused"
    );

    handle
        .reconfigure(CoordinatorConnection {
            driver: Some(Box::new(ObservingDriver::new(
                "auth_recovered",
                ImapSmtpConnector::new(imap_config(&server), auth()),
                Arc::clone(&tracker),
            ))),
            calendar: None,
            forgets_sync_cursor: false,
        })
        .await
        .expect("re-auth reconfigure");
    wait_for_all_idle(&dirty_rx, &[acc.id]).await;
    wait_until(
        "outbox drains cleanly after re-auth",
        Duration::from_secs(5),
        || {
            (server.live_count("Archive") == 1
                && store
                    .list_pending_mail_outbox(acc.id)
                    .expect("outbox")
                    .is_empty())
            .then_some(())
        },
    )
    .await;

    handle.shutdown().await.expect("shutdown");
    join.await.expect("join");
}

#[tokio::test]
async fn look_again_and_push_retry_bypass_long_poll_interval() {
    let server = MailServer::start().await;
    for number in 1..=3 {
        server.deliver(
            "INBOX",
            mail(&format!("look-{number}"), &format!("Message {number:04}")),
        );
    }
    let mut imap = imap_config(&server);
    imap.eager_body_messages = 1;
    let long_poll = CoordinatorConfig {
        focused_poll_interval: Duration::from_secs(5),
        focused_status_interval: Duration::from_secs(5),
        ..quiet_config()
    };
    let client = Client::connect_with(imap, long_poll);
    client.sync_ok().await;
    eventually("backfill stores older header-only mail", || {
        (client.message_count() == 3).then_some(())
    })
    .await;

    let old_thread = client.thread("Message 0001");
    let old_message = client.detail(old_thread.id).messages[0].clone();
    assert_eq!(old_message.body_cache_state, BodyCacheState::HeadersOnly);
    server.expunge("INBOX", 1);
    let hydrated_at = tokio::time::Instant::now();
    let missing = client.handle.hydrate_message(old_message.id).await;
    assert!(matches!(missing, Err(ConnectorError::Refused(_))));
    wait_until(
        "look_again_after poll deletes the vanished message promptly",
        Duration::from_millis(500),
        || (client.message_count() == 2).then_some(()),
    )
    .await;
    assert!(
        hydrated_at.elapsed() < Duration::from_millis(500),
        "look_again_after poll took {:?}",
        hydrated_at.elapsed()
    );
    client.quit().await;

    let dir = TempDir::new().expect("tempdir");
    let store = open_store_in(&dir);
    let tracker = SyncTracker::new();
    let push_server = MailServer::start_with(ServerOptions {
        has_idle: false,
        ..ServerOptions::default()
    })
    .await;
    push_server.deliver("INBOX", mail("push-seed", "Push Retry Seed"));
    let acc = upsert_account(
        &store,
        ProviderKind::ImapSmtpCalDav,
        "pushretry@example.com",
    );
    let push = ManualPush::new();
    let push_faults_seen = Arc::new(AtomicUsize::new(0));
    let push_cfg = CoordinatorConfig {
        focused_poll_interval: Duration::from_secs(5),
        focused_status_interval: Duration::from_secs(5),
        ..quiet_config()
    };
    let (dirty_tx, dirty_rx) = async_channel::unbounded();
    let (handle, join) = AccountCoordinator::spawn(
        acc.id,
        Box::new(
            ObservingDriver::new(
                "push_retry",
                ImapSmtpConnector::new(imap_config(&push_server), auth()),
                Arc::clone(&tracker),
            )
            .with_manual_push(push)
            .with_push_faults(
                [
                    ConnectorError::Transient("push reconnect failed".to_string()),
                    ConnectorError::Transient("push reconnect failed".to_string()),
                ],
                Arc::clone(&push_faults_seen),
            ),
        ),
        Arc::new(PimStoreMailAdapter::new(store.clone())),
        dirty_tx,
        push_cfg,
    );
    handle.sync_now().await.expect("initial push sync");
    wait_for_all_idle(&dirty_rx, &[acc.id]).await;
    wait_for_all_idle(&dirty_rx, &[acc.id]).await;

    let delivered_at = tokio::time::Instant::now();
    push_server.deliver("INBOX", mail("push-retried", "Push Retry Arrived"));
    wait_until(
        "two transient push failures recorded",
        Duration::from_secs(1),
        || (push_faults_seen.load(Ordering::SeqCst) >= 2).then_some(()),
    )
    .await;
    wait_until(
        "push reconnect retry poll runs promptly",
        Duration::from_millis(500),
        || {
            let threads = store
                .list_threads(&ThreadListQuery {
                    account_id: Some(acc.id),
                    filter_mode: InboxFilterMode::ActiveOnly,
                    limit: 100,
                    cursor: None,
                })
                .expect("push inbox")
                .items;
            threads
                .iter()
                .any(|thread| thread.subject == "Push Retry Arrived")
                .then_some(())
        },
    )
    .await;
    assert!(
        delivered_at.elapsed() < Duration::from_millis(500),
        "push reconnect retry poll took {:?}",
        delivered_at.elapsed()
    );

    handle.shutdown().await.expect("shutdown push retry");
    join.await.expect("join push retry");
}

#[tokio::test]
async fn frequent_power_focus_changes_do_not_postpone_periodic_polling() {
    let dir = TempDir::new().expect("tempdir");
    let store = open_store_in(&dir);
    let tracker = SyncTracker::new();

    let server = MailServer::start_with(ServerOptions {
        has_idle: false,
        ..ServerOptions::default()
    })
    .await;
    server.deliver("INBOX", mail("focus-seed", "Focus Seed Inbox"));
    let acc = upsert_account(&store, ProviderKind::ImapSmtpCalDav, "focus@example.com");
    let (dirty_tx, dirty_rx) = async_channel::unbounded();
    let cfg = CoordinatorConfig {
        focused_poll_interval: Duration::from_millis(400),
        background_ac_poll_interval: Duration::from_millis(400),
        battery_poll_interval: Duration::from_millis(400),
        focused_status_interval: Duration::from_millis(400),
        background_ac_status_interval: Duration::from_millis(400),
        battery_status_interval: Duration::from_millis(400),
        ..quiet_config()
    };
    let (handle, join) = AccountCoordinator::spawn(
        acc.id,
        Box::new(ObservingDriver::new(
            "focus",
            ImapSmtpConnector::new(imap_config(&server), auth()),
            Arc::clone(&tracker),
        )),
        Arc::new(PimStoreMailAdapter::new(store.clone())),
        dirty_tx,
        cfg,
    );
    handle.sync_now().await.expect("initial sync");
    wait_for_all_idle(&dirty_rx, &[acc.id]).await;

    let delivered_at = tokio::time::Instant::now();
    server.deliver(
        "INBOX",
        mail("focus-during", "Focused Delivery During Toggles"),
    );
    let stop = Arc::new(AtomicBool::new(false));
    let toggles = {
        let stop = Arc::clone(&stop);
        let handle = handle.clone();
        tokio::spawn(async move {
            let mut focused = true;
            while !stop.load(Ordering::SeqCst) {
                tokio::time::sleep(Duration::from_millis(160)).await;
                focused = !focused;
                let state = if focused {
                    PowerFocusState::Focused
                } else {
                    PowerFocusState::BackgroundAc
                };
                handle.set_power_focus(state).await.expect("toggle focus");
            }
        })
    };
    wait_until(
        "periodic poll fires while focus toggles faster than the interval",
        Duration::from_secs(1),
        || {
            let inbox = store
                .list_threads(&ThreadListQuery {
                    account_id: Some(acc.id),
                    filter_mode: InboxFilterMode::ActiveOnly,
                    limit: 100,
                    cursor: None,
                })
                .expect("focus inbox")
                .items;
            inbox
                .iter()
                .any(|thread| thread.subject == "Focused Delivery During Toggles")
                .then_some(())
        },
    )
    .await;
    assert!(
        delivered_at.elapsed() < Duration::from_secs(1),
        "periodic poll under focus toggles took {:?}",
        delivered_at.elapsed()
    );
    stop.store(true, Ordering::SeqCst);
    toggles.await.expect("join focus toggles");

    handle.shutdown().await.expect("shutdown focus account");
    join.await.expect("join focus account");
}

#[tokio::test]
async fn first_sync_keeps_phase2_queued_while_peer_holds_phase2_permit() {
    let dir = TempDir::new().expect("tempdir");
    let store = open_store_in(&dir);
    let tracker = SyncTracker::new();

    let server_a = MailServer::start_with(ServerOptions {
        has_idle: false,
        ..ServerOptions::default()
    })
    .await;
    server_a.deliver("INBOX", mail("a-seed", "A Seed Inbox"));
    let server_b = MailServer::start_with(ServerOptions {
        has_idle: false,
        ..ServerOptions::default()
    })
    .await;
    server_b.deliver("INBOX", mail("b-seed", "B Seed Inbox"));
    server_b.deliver("Archive", mail("b-arch", "B First Archive"));
    server_b.deliver("Sent", mail("b-sent", "B First Sent"));

    let acc_a = upsert_account(&store, ProviderKind::ImapSmtpCalDav, "a@example.com");
    let acc_b = upsert_account(&store, ProviderKind::ImapSmtpCalDav, "b@example.com");
    let (dirty_tx, _dirty_rx) = async_channel::unbounded();

    let (h_a, j_a) = AccountCoordinator::spawn(
        acc_a.id,
        Box::new(
            ObservingDriver::new(
                "a",
                ImapSmtpConnector::new(imap_config(&server_a), auth()),
                Arc::clone(&tracker),
            )
            .with_delays(Duration::ZERO, Duration::from_secs(2)),
        ),
        Arc::new(PimStoreMailAdapter::new(store.clone())),
        dirty_tx.clone(),
        quiet_config(),
    );
    h_a.sync_now().await.expect("sync A");
    wait_until(
        "Account A holds its slow Phase 2 permit",
        Duration::from_secs(10),
        || {
            tracker
                .snapshot()
                .contains(&TracePhase::Phase2Start("a"))
                .then_some(())
        },
    )
    .await;

    let (h_b, j_b) = AccountCoordinator::spawn_connection(
        acc_b.id,
        CoordinatorConnection {
            driver: None,
            calendar: None,
            forgets_sync_cursor: false,
        },
        Arc::new(PimStoreMailAdapter::new(store.clone())),
        dirty_tx,
        quiet_config(),
    );
    h_b.reconfigure(CoordinatorConnection {
        driver: Some(Box::new(ObservingDriver::new(
            "b",
            ImapSmtpConnector::new(imap_config(&server_b), auth()),
            Arc::clone(&tracker),
        ))),
        calendar: None,
        forgets_sync_cursor: false,
    })
    .await
    .expect("reconnect B");

    wait_until(
        "Account B loads its Inbox during A's Phase 2",
        Duration::from_secs(1),
        || {
            let inbox = store
                .list_threads(&ThreadListQuery {
                    account_id: Some(acc_b.id),
                    filter_mode: InboxFilterMode::ActiveOnly,
                    limit: 100,
                    cursor: None,
                })
                .expect("B inbox")
                .items;
            inbox
                .iter()
                .any(|thread| thread.subject == "B Seed Inbox")
                .then_some(())
        },
    )
    .await;
    assert!(
        !tracker.snapshot().contains(&TracePhase::Phase2End("a")),
        "Account A should still hold its slow Phase 2 while B loads Inbox"
    );

    wait_until(
        "Account B completes its initial Phase 2 after A releases the permit",
        Duration::from_secs(5),
        || {
            let archive = store
                .list_threads(&ThreadListQuery {
                    account_id: Some(acc_b.id),
                    filter_mode: InboxFilterMode::DoneOnly,
                    limit: 100,
                    cursor: None,
                })
                .expect("B archive")
                .items;
            let sent = store
                .list_folder_threads(
                    FolderScope::Role(SystemRole::Sent),
                    Some(acc_b.id),
                    100,
                    None,
                )
                .expect("B sent")
                .items;
            (archive
                .iter()
                .any(|thread| thread.subject == "B First Archive")
                && sent.iter().any(|thread| thread.subject == "B First Sent"))
            .then_some(())
        },
    )
    .await;

    h_a.shutdown().await.expect("shutdown A");
    h_b.shutdown().await.expect("shutdown B");
    j_a.await.expect("join A");
    j_b.await.expect("join B");
}

#[tokio::test]
async fn backfill_permit_does_not_drop_peer_phase2_and_stays_serialized() {
    let dir = TempDir::new().expect("tempdir");
    let store = open_store_in(&dir);
    let tracker = SyncTracker::new();

    let server_a = MailServer::start_with(ServerOptions {
        has_idle: false,
        ..ServerOptions::default()
    })
    .await;
    server_a.deliver("INBOX", mail("a-in", "A Inbox"));
    for index in 1..=6 {
        server_a.deliver(
            "Archive",
            mail(&format!("a-arch-{index}"), &format!("A Archive {index:02}")),
        );
    }
    let server_b = MailServer::start_with(ServerOptions {
        has_idle: false,
        ..ServerOptions::default()
    })
    .await;
    server_b.deliver("INBOX", mail("b-in", "B Inbox"));

    let acc_a = upsert_account(&store, ProviderKind::ImapSmtpCalDav, "a@example.com");
    let acc_b = upsert_account(&store, ProviderKind::ImapSmtpCalDav, "b@example.com");
    let mut config_a = imap_config(&server_a);
    config_a.eager_body_messages = 1;
    let (dirty_tx, dirty_rx) = async_channel::unbounded();

    let cfg_a = CoordinatorConfig {
        backfill_window_messages: 1,
        backfill_pause: Duration::from_millis(1),
        ..quiet_config()
    };
    let (h_a, j_a) = AccountCoordinator::spawn(
        acc_a.id,
        Box::new(
            ObservingDriver::new(
                "a",
                ImapSmtpConnector::new(config_a, auth()),
                Arc::clone(&tracker),
            )
            .with_backfill_delay(Duration::from_millis(400)),
        ),
        Arc::new(PimStoreMailAdapter::new(store.clone())),
        dirty_tx.clone(),
        cfg_a,
    );
    h_a.set_power_focus(PowerFocusState::BatteryLowPower)
        .await
        .expect("pause A backfill");
    h_a.sync_now().await.expect("initial A sync");
    wait_for_all_idle(&dirty_rx, &[acc_a.id]).await;
    let paused_archive = store
        .list_threads(&ThreadListQuery {
            account_id: Some(acc_a.id),
            filter_mode: InboxFilterMode::DoneOnly,
            limit: 100,
            cursor: None,
        })
        .expect("initial A archive")
        .items;
    assert!(
        paused_archive.len() < 6,
        "A initial sync should leave Archive backfill pending: {paused_archive:?}"
    );

    let cfg_b = CoordinatorConfig {
        focused_poll_interval: Duration::from_millis(150),
        ..quiet_config()
    };
    let (h_b, j_b) = AccountCoordinator::spawn(
        acc_b.id,
        Box::new(ObservingDriver::new(
            "b",
            ImapSmtpConnector::new(imap_config(&server_b), auth()),
            Arc::clone(&tracker),
        )),
        Arc::new(PimStoreMailAdapter::new(store.clone())),
        dirty_tx,
        cfg_b,
    );
    h_b.sync_now().await.expect("initial B sync");
    wait_for_all_idle(&dirty_rx, &[acc_b.id]).await;

    server_b.deliver("Archive", mail("b-arch-new", "B Archive During A Backfill"));
    server_b.deliver("Sent", mail("b-sent-new", "B Sent During A Backfill"));

    tracker.clear();
    let delivered_at = tokio::time::Instant::now();
    h_a.set_power_focus(PowerFocusState::Focused)
        .await
        .expect("resume A backfill");

    wait_until(
        "Account B syncs new non-Inbox mail promptly during A backfill",
        Duration::from_millis(1500),
        || {
            let archive = store
                .list_threads(&ThreadListQuery {
                    account_id: Some(acc_b.id),
                    filter_mode: InboxFilterMode::DoneOnly,
                    limit: 100,
                    cursor: None,
                })
                .expect("B archive")
                .items;
            let sent = store
                .list_folder_threads(
                    FolderScope::Role(SystemRole::Sent),
                    Some(acc_b.id),
                    100,
                    None,
                )
                .expect("B sent")
                .items;
            (archive
                .iter()
                .any(|thread| thread.subject == "B Archive During A Backfill")
                && sent
                    .iter()
                    .any(|thread| thread.subject == "B Sent During A Backfill"))
            .then_some(())
        },
    )
    .await;
    assert!(
        delivered_at.elapsed() < Duration::from_millis(1500),
        "B non-Inbox sync during A backfill took {:?}",
        delivered_at.elapsed()
    );
    let a_archive_mid = store
        .list_threads(&ThreadListQuery {
            account_id: Some(acc_a.id),
            filter_mode: InboxFilterMode::DoneOnly,
            limit: 100,
            cursor: None,
        })
        .expect("A archive mid backfill")
        .items;
    assert!(
        a_archive_mid.len() < 6,
        "A should still be running multi-window backfill while B syncs: {}",
        a_archive_mid.len()
    );
    assert_eq!(
        tracker.max_concurrent_phase2.load(Ordering::SeqCst),
        1,
        "non-Inbox Phase 2 and backfill windows must never overlap"
    );

    wait_until(
        "Account A finishes Archive backfill after B's Phase 2",
        Duration::from_secs(10),
        || {
            let archive = store
                .list_threads(&ThreadListQuery {
                    account_id: Some(acc_a.id),
                    filter_mode: InboxFilterMode::DoneOnly,
                    limit: 100,
                    cursor: None,
                })
                .expect("A archive")
                .items;
            (archive.len() == 6).then_some(())
        },
    )
    .await;
    assert!(
        tracker.backfill_calls("a") >= 2,
        "A should run multiple backfill windows"
    );
    assert_eq!(
        tracker.max_concurrent_phase2.load(Ordering::SeqCst),
        1,
        "backfill and peer non-Inbox sync remained serialized"
    );

    h_a.shutdown().await.expect("shutdown A");
    h_b.shutdown().await.expect("shutdown B");
    j_a.await.expect("join A");
    j_b.await.expect("join B");
}

#[tokio::test]
async fn push_account_switches_to_short_poll_interval_during_backfill() {
    let dir = TempDir::new().expect("tempdir");
    let store = open_store_in(&dir);
    let tracker = SyncTracker::new();

    let server = MailServer::start_with(ServerOptions {
        has_idle: false,
        ..ServerOptions::default()
    })
    .await;
    server.deliver("INBOX", mail("push-short-seed", "Push Short Seed"));
    for index in 1..=4 {
        server.deliver(
            "Archive",
            mail(
                &format!("push-short-arch-{index}"),
                &format!("Push Short Archive {index:02}"),
            ),
        );
    }
    let acc = upsert_account(
        &store,
        ProviderKind::ImapSmtpCalDav,
        "pushshort@example.com",
    );
    let mut imap = imap_config(&server);
    imap.eager_body_messages = 1;
    let push = ManualPush::new();
    let cfg = CoordinatorConfig {
        focused_poll_interval: Duration::from_millis(250),
        focused_status_interval: Duration::from_secs(5),
        backfill_window_messages: 1,
        backfill_pause: Duration::from_millis(1),
        ..quiet_config()
    };
    let (dirty_tx, dirty_rx) = async_channel::unbounded();
    let (handle, join) = AccountCoordinator::spawn(
        acc.id,
        Box::new(
            ObservingDriver::new(
                "push_short",
                ImapSmtpConnector::new(imap, auth()),
                Arc::clone(&tracker),
            )
            .with_manual_push(push)
            .with_backfill_delay(Duration::from_millis(250)),
        ),
        Arc::new(PimStoreMailAdapter::new(store.clone())),
        dirty_tx,
        cfg,
    );
    handle.sync_now().await.expect("initial push sync");
    wait_for_all_idle(&dirty_rx, &[acc.id]).await;

    let initial_archive = store
        .list_threads(&ThreadListQuery {
            account_id: Some(acc.id),
            filter_mode: InboxFilterMode::DoneOnly,
            limit: 100,
            cursor: None,
        })
        .expect("initial archive")
        .items;
    assert!(
        initial_archive.len() < 4,
        "initial sync should leave Archive backfill pending: {initial_archive:?}"
    );
    wait_until(
        "Archive backfill window starts",
        Duration::from_secs(5),
        || (tracker.backfill_calls("push_short") >= 1).then_some(()),
    )
    .await;

    let delivered_at = tokio::time::Instant::now();
    server.deliver("INBOX", mail("push-short-new", "Push Short Arrived"));
    wait_until(
        "new INBOX message arrives on the short focused poll interval",
        Duration::from_millis(1200),
        || {
            let inbox = store
                .list_threads(&ThreadListQuery {
                    account_id: Some(acc.id),
                    filter_mode: InboxFilterMode::ActiveOnly,
                    limit: 100,
                    cursor: None,
                })
                .expect("push short inbox")
                .items;
            inbox
                .iter()
                .any(|thread| thread.subject == "Push Short Arrived")
                .then_some(())
        },
    )
    .await;
    let elapsed = delivered_at.elapsed();
    assert!(
        elapsed < Duration::from_millis(1200),
        "new INBOX message waited for the long status interval: {elapsed:?}"
    );

    handle.shutdown().await.expect("shutdown push short");
    join.await.expect("join push short");
}
