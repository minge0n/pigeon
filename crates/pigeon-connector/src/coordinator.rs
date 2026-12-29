use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fmt;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use chrono::{DateTime, Duration as ChronoDuration, Utc};
use pigeon_core::ical::Tz;
use pigeon_core::model::{
    AccountId, BackfillRequest, DirtyEvent, HydrationMode, MessageId, MutationId, OutboxMutation,
    PushTransportMode, SyncCursor, SyncDeltaItem, SyncProgress, SyncState, ThreadId,
};
use tokio::sync::{Notify, mpsc, oneshot};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use tracing::{debug, warn};

use crate::caldav::{CalDavConnector, CalDavStoreExt, CalendarDrain, ImipMailOutboxPort};
use crate::driver::{
    AccountSyncDriver, CalendarDeltaApplyReport, CalendarExpansionWindow, ConnectorError,
    DeltaApplyReport, MailStorePort, PortError, PullScope, RealtimeWakeReason, RemoteAttachmentRef,
    RemoteMutation, RemoteSearchQuery, SyncBatchSink, SyncContext, SyncProgressSink,
    can_coalesce_ops,
};
use crate::google_api::GoogleCalendarConnector;
use crate::microsoft_graph::MicrosoftGraphCalendarConnector;

#[async_trait]
pub trait CalendarConnectorPort: Send {
    async fn sync_all_calendars(
        &mut self,
        store: &dyn CalDavStoreExt,
        window: CalendarExpansionWindow,
    ) -> Result<Vec<CalendarDeltaApplyReport>, ConnectorError>;

    async fn drain_calendar_outbox(
        &mut self,
        store: &dyn CalDavStoreExt,
        imip_outbox: Option<&dyn ImipMailOutboxPort>,
        now: DateTime<Utc>,
        max_attempts: u32,
    ) -> Result<CalendarDrain, ConnectorError>;
}

#[async_trait]
impl CalendarConnectorPort for CalDavConnector {
    async fn sync_all_calendars(
        &mut self,
        store: &dyn CalDavStoreExt,
        window: CalendarExpansionWindow,
    ) -> Result<Vec<CalendarDeltaApplyReport>, ConnectorError> {
        CalDavConnector::sync_all_calendars(self, store, window).await
    }

    async fn drain_calendar_outbox(
        &mut self,
        store: &dyn CalDavStoreExt,
        imip_outbox: Option<&dyn ImipMailOutboxPort>,
        now: DateTime<Utc>,
        max_attempts: u32,
    ) -> Result<CalendarDrain, ConnectorError> {
        CalDavConnector::drain_calendar_outbox(self, store, imip_outbox, now, max_attempts).await
    }
}

#[async_trait]
impl CalendarConnectorPort for GoogleCalendarConnector {
    async fn sync_all_calendars(
        &mut self,
        store: &dyn CalDavStoreExt,
        window: CalendarExpansionWindow,
    ) -> Result<Vec<CalendarDeltaApplyReport>, ConnectorError> {
        GoogleCalendarConnector::sync_all_calendars(self, store, window).await
    }

    async fn drain_calendar_outbox(
        &mut self,
        store: &dyn CalDavStoreExt,
        imip_outbox: Option<&dyn ImipMailOutboxPort>,
        now: DateTime<Utc>,
        max_attempts: u32,
    ) -> Result<CalendarDrain, ConnectorError> {
        GoogleCalendarConnector::drain_calendar_outbox(self, store, imip_outbox, now, max_attempts)
            .await
    }
}

#[async_trait]
impl CalendarConnectorPort for MicrosoftGraphCalendarConnector {
    async fn sync_all_calendars(
        &mut self,
        store: &dyn CalDavStoreExt,
        window: CalendarExpansionWindow,
    ) -> Result<Vec<CalendarDeltaApplyReport>, ConnectorError> {
        MicrosoftGraphCalendarConnector::sync_all_calendars(self, store, window).await
    }

    async fn drain_calendar_outbox(
        &mut self,
        store: &dyn CalDavStoreExt,
        imip_outbox: Option<&dyn ImipMailOutboxPort>,
        now: DateTime<Utc>,
        max_attempts: u32,
    ) -> Result<CalendarDrain, ConnectorError> {
        MicrosoftGraphCalendarConnector::drain_calendar_outbox(
            self,
            store,
            imip_outbox,
            now,
            max_attempts,
        )
        .await
    }
}

pub struct CoordinatorCalendar {
    pub connector: Box<dyn CalendarConnectorPort>,
    pub store: Arc<dyn CalDavStoreExt>,
}

/// The servers and credentials an [`AccountCoordinator`] works with.
pub struct CoordinatorConnection {
    pub driver: Option<Box<dyn AccountSyncDriver>>,
    pub calendar: Option<CoordinatorCalendar>,
    /// Set when the mail server changed. Folders are only listed again without a cursor.
    pub forgets_sync_cursor: bool,
}

impl fmt::Debug for CoordinatorConnection {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CoordinatorConnection")
            .field("has_mail", &self.driver.is_some())
            .field("has_calendar", &self.calendar.is_some())
            .finish_non_exhaustive()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PowerFocusState {
    Focused,
    BackgroundAc,
    BatteryLowPower,
}

#[derive(Debug, Clone)]
pub struct CoordinatorConfig {
    /// How often to look for mail while the server cannot push it.
    pub focused_poll_interval: Duration,
    pub background_ac_poll_interval: Duration,
    pub battery_poll_interval: Duration,
    /// How often to ask for the status of the other folders while the server pushes inbox changes.
    pub focused_status_interval: Duration,
    pub background_ac_status_interval: Duration,
    pub battery_status_interval: Duration,
    pub opportunistic_push_reconcile_interval: Duration,
    pub opportunistic_push_retry_cooldown: Duration,
    /// How long a change waits for others made at the same time, so that they go out together.
    pub outbox_batch_delay: Duration,
    /// How many older messages one backfill step adds, and the pause before the next one.
    pub backfill_window_messages: u32,
    pub backfill_pause: Duration,
    pub base_backoff: Duration,
    pub max_backoff: Duration,
    pub max_mutation_attempts: u32,
    pub jitter_ratio: f64,
    pub display_tz: Tz,
}

impl Default for CoordinatorConfig {
    fn default() -> Self {
        Self {
            focused_poll_interval: Duration::from_secs(15),
            background_ac_poll_interval: Duration::from_secs(60),
            battery_poll_interval: Duration::from_secs(180),
            focused_status_interval: Duration::from_secs(30),
            background_ac_status_interval: Duration::from_secs(120),
            battery_status_interval: Duration::from_secs(600),
            opportunistic_push_reconcile_interval: Duration::from_secs(12 * 60),
            opportunistic_push_retry_cooldown: Duration::from_secs(15 * 60),
            outbox_batch_delay: Duration::from_millis(20),
            backfill_window_messages: 100,
            backfill_pause: Duration::from_millis(100),
            base_backoff: Duration::from_secs(1),
            max_backoff: Duration::from_secs(300),
            max_mutation_attempts: 5,
            jitter_ratio: 0.2,
            display_tz: Tz::UTC,
        }
    }
}

impl CoordinatorConfig {
    pub fn poll_interval_for(&self, state: PowerFocusState) -> Duration {
        match state {
            PowerFocusState::Focused => self.focused_poll_interval,
            PowerFocusState::BackgroundAc => self.background_ac_poll_interval,
            PowerFocusState::BatteryLowPower => self.battery_poll_interval,
        }
    }

    pub fn status_interval_for(&self, state: PowerFocusState) -> Duration {
        match state {
            PowerFocusState::Focused => self.focused_status_interval,
            PowerFocusState::BackgroundAc => self.background_ac_status_interval,
            PowerFocusState::BatteryLowPower => self.battery_status_interval,
        }
    }

    pub fn compute_backoff(
        &self,
        attempt: u32,
        retry_after_ms: Option<u64>,
        seed: u64,
    ) -> Duration {
        let exponent = attempt.saturating_sub(1).min(16);
        let factor = 1u64.checked_shl(exponent).unwrap_or(u64::MAX);
        let base_ms = (self.base_backoff.as_millis() as u64)
            .saturating_mul(factor)
            .min(self.max_backoff.as_millis() as u64);

        let jitter_clamped = self.jitter_ratio.clamp(0.0, 0.5);
        let jittered_ms = if jitter_clamped > 0.0 && base_ms > 0 {
            let hash = seed
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            let unit = ((hash >> 32) as f64) / (u32::MAX as f64);
            let delta = (base_ms as f64) * jitter_clamped * unit;
            (base_ms + delta.round() as u64).min(self.max_backoff.as_millis() as u64)
        } else {
            base_ms
        };

        let final_ms = match retry_after_ms {
            Some(server_ms) => server_ms.max(jittered_ms),
            None => jittered_ms,
        };
        Duration::from_millis(final_ms)
    }
}

type Reply<T> = oneshot::Sender<Result<T, ConnectorError>>;

#[derive(Debug)]
pub enum CoordinatorCommand {
    SyncNow,
    FlushOutbox,
    FlushAllHoldsAndDrain(oneshot::Sender<()>),
    SetPowerFocus(PowerFocusState),
    Backfill(BackfillRequest),
    Hydrate(MessageId, Reply<()>),
    Rehydrate(MessageId, Reply<()>),
    FetchAttachment(MessageId, RemoteAttachmentRef, Reply<Vec<u8>>),
    Search(RemoteSearchQuery, usize, Reply<Vec<ThreadId>>),
    Reconfigure(CoordinatorConnection, oneshot::Sender<()>),
    Shutdown,
}

#[derive(Clone)]
pub struct CoordinatorHandle {
    cmd_tx: mpsc::Sender<CoordinatorCommand>,
    pull_interrupt: Arc<Notify>,
    yield_requested: Arc<AtomicBool>,
    push_mode: Arc<AtomicU8>,
}

impl CoordinatorHandle {
    pub fn push_transport_mode(&self) -> PushTransportMode {
        PushTransportMode::from_u8(self.push_mode.load(Ordering::Relaxed))
    }

    pub async fn sync_now(&self) -> Result<(), ConnectorError> {
        self.send(CoordinatorCommand::SyncNow).await
    }

    pub async fn flush_outbox(&self) -> Result<(), ConnectorError> {
        self.send_urgent(CoordinatorCommand::FlushOutbox).await
    }

    /// Downloads the body of a message that so far only has its headers here. Does nothing when
    /// the body is stored already.
    pub async fn hydrate_message(&self, message_id: MessageId) -> Result<(), ConnectorError> {
        self.request(|reply| CoordinatorCommand::Hydrate(message_id, reply))
            .await
    }

    /// Re-fetches the full body of an already-cached message once per coordinator session to
    /// self-heal missing calendar invitation links.
    pub async fn rehydrate_message(&self, message_id: MessageId) -> Result<(), ConnectorError> {
        self.request(|reply| CoordinatorCommand::Rehydrate(message_id, reply))
            .await
    }

    /// Downloads one attachment of a message.
    pub async fn fetch_attachment(
        &self,
        message_id: MessageId,
        attachment: RemoteAttachmentRef,
    ) -> Result<Vec<u8>, ConnectorError> {
        self.request(|reply| CoordinatorCommand::FetchAttachment(message_id, attachment, reply))
            .await
    }

    /// Searches the mail on the server, and adds what it finds to the store. Returns the threads
    /// that match. Dropping the call before the search starts cancels it.
    pub async fn search_remote_threads(
        &self,
        query: RemoteSearchQuery,
        max_results: usize,
    ) -> Result<Vec<ThreadId>, ConnectorError> {
        self.request(|reply| CoordinatorCommand::Search(query, max_results, reply))
            .await
    }

    async fn request<T>(
        &self,
        command: impl FnOnce(Reply<T>) -> CoordinatorCommand,
    ) -> Result<T, ConnectorError> {
        let (reply, answer) = oneshot::channel();
        self.send_urgent(command(reply)).await?;
        answer.await.unwrap_or_else(|_| {
            Err(ConnectorError::Transient(
                "the account stopped syncing".to_string(),
            ))
        })
    }

    /// Sends a command that a long pull has to let through.
    async fn send_urgent(&self, cmd: CoordinatorCommand) -> Result<(), ConnectorError> {
        self.yield_requested.store(true, Ordering::SeqCst);
        self.send(cmd).await
    }

    pub async fn flush_all_holds_and_drain(&self) -> Result<(), ConnectorError> {
        let (tx, rx) = oneshot::channel();
        self.send_urgent(CoordinatorCommand::FlushAllHoldsAndDrain(tx))
            .await?;
        let _ = rx.await;
        Ok(())
    }

    pub async fn set_power_focus(&self, state: PowerFocusState) -> Result<(), ConnectorError> {
        self.send(CoordinatorCommand::SetPowerFocus(state)).await
    }

    pub async fn request_backfill(&self, request: BackfillRequest) -> Result<(), ConnectorError> {
        self.send(CoordinatorCommand::Backfill(request)).await
    }

    /// Switches to new servers or credentials, then syncs. A pull that still uses the old ones is
    /// dropped, so a dead server cannot delay the change. Returns once the old ones are out of use.
    pub async fn reconfigure(
        &self,
        connection: CoordinatorConnection,
    ) -> Result<(), ConnectorError> {
        let (switched_tx, switched_rx) = oneshot::channel();
        self.send(CoordinatorCommand::Reconfigure(connection, switched_tx))
            .await?;
        self.pull_interrupt.notify_waiters();
        switched_rx
            .await
            .map_err(|_| ConnectorError::Transient("account coordinator actor stopped".to_string()))
    }

    pub async fn shutdown(&self) -> Result<(), ConnectorError> {
        self.send_urgent(CoordinatorCommand::Shutdown).await
    }

    async fn send(&self, cmd: CoordinatorCommand) -> Result<(), ConnectorError> {
        self.cmd_tx
            .send(cmd)
            .await
            .map_err(|_| ConnectorError::Transient("account coordinator actor stopped".to_string()))
    }
}

/// How long ending `IDLE` may hold up a command before the connection is given up.
const LISTEN_END_GRACE: Duration = Duration::from_secs(6);
/// The shortest wait for something that is overdue but could not be done just now.
const OVERDUE_RETRY: Duration = Duration::from_secs(1);
const PROGRESS_EMIT_INTERVAL: Duration = Duration::from_millis(75);
const INVITE_REPAIR_BATCH_LIMIT: usize = 50;

enum Wake {
    Command(Option<CoordinatorCommand>),
    OutboxDue,
    ResumePull(PullScope),
    Backfill,
    PollDue,
    Push(Result<RealtimeWakeReason, ConnectorError>),
}

impl Wake {
    /// Whether the open connection is of no more use, so nothing has to wait for it.
    fn ends_connection(&self) -> bool {
        matches!(
            self,
            Self::Command(
                None | Some(CoordinatorCommand::Shutdown | CoordinatorCommand::Reconfigure(..))
            )
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SyncEnd {
    Complete,
    /// Stopped early for a request of the user. The rest follows after it.
    Yielded,
    Failed,
}

enum Sent {
    Done,
    /// The changes were refused together. One of them may be at fault, so each goes on its own.
    NotTogether,
    /// Nothing more can be sent for now.
    Stop,
}

/// An outbox that waits for its server to be reachable.
#[derive(Debug, Clone, Copy)]
struct OutboxHold {
    failures: u32,
    failed_at: Instant,
    until: Instant,
}

impl OutboxHold {
    fn retry_at(&self) -> chrono::DateTime<Utc> {
        let wait = self.until.saturating_duration_since(Instant::now());
        Utc::now() + ChronoDuration::milliseconds(wait.as_millis() as i64)
    }
}

/// Hands every batch to the store right away, and tells the app what it changed.
struct StoreSink<'a> {
    account_id: AccountId,
    store: &'a dyn MailStorePort,
    dirty_tx: &'a async_channel::Sender<DirtyEvent>,
}

#[async_trait]
impl SyncBatchSink<SyncDeltaItem> for StoreSink<'_> {
    async fn push_batch(&mut self, items: Vec<SyncDeltaItem>) -> Result<(), PortError> {
        let report = self.store.apply_delta_batch(self.account_id, items).await?;
        announce_delta(self.dirty_tx, self.account_id, report).await;
        Ok(())
    }
}

struct CoordinatorProgressSink<'a> {
    account_id: AccountId,
    dirty_tx: &'a async_channel::Sender<DirtyEvent>,
    folder_override: Option<(u16, u16)>,
    last_sent: Option<Instant>,
    last_progress: Option<SyncProgress>,
}

impl<'a> CoordinatorProgressSink<'a> {
    fn new(
        account_id: AccountId,
        dirty_tx: &'a async_channel::Sender<DirtyEvent>,
        folder_override: Option<(u16, u16)>,
    ) -> Self {
        Self {
            account_id,
            dirty_tx,
            folder_override,
            last_sent: None,
            last_progress: None,
        }
    }
}

#[async_trait]
impl SyncProgressSink for CoordinatorProgressSink<'_> {
    async fn report_progress(&mut self, mut progress: SyncProgress) {
        if let Some((done, total)) = self.folder_override
            && progress.folders_total <= 1
        {
            progress.folders_done = done;
            progress.folders_total = total;
        }
        let now = Instant::now();
        let should_emit = match (&self.last_progress, self.last_sent) {
            (None, _) | (_, None) => true,
            (Some(prev), Some(sent_at)) => {
                prev.folder != progress.folder
                    || prev.folders_done != progress.folders_done
                    || (progress
                        .total_messages
                        .is_some_and(|total| progress.synced_messages >= total)
                        && prev != &progress)
                    || (now.duration_since(sent_at) >= PROGRESS_EMIT_INTERVAL && prev != &progress)
            }
        };
        if !should_emit {
            return;
        }
        self.last_sent = Some(now);
        self.last_progress = Some(progress.clone());
        let _ = self
            .dirty_tx
            .send(DirtyEvent::SyncStatusChanged {
                account_id: self.account_id,
                state: SyncState::Syncing {
                    progress: Some(progress),
                },
            })
            .await;
    }
}

async fn announce_delta(
    dirty_tx: &async_channel::Sender<DirtyEvent>,
    account_id: AccountId,
    report: DeltaApplyReport,
) {
    if !report.affected_thread_ids.is_empty() {
        let _ = dirty_tx
            .send(DirtyEvent::ThreadsChanged {
                account_id,
                thread_ids: report.affected_thread_ids,
            })
            .await;
    }
    let mut by_thread: BTreeMap<ThreadId, Vec<MessageId>> = BTreeMap::new();
    for (thread_id, message_id) in report.affected_messages {
        by_thread.entry(thread_id).or_default().push(message_id);
    }
    for (thread_id, message_ids) in by_thread {
        let _ = dirty_tx
            .send(DirtyEvent::MessagesChanged {
                account_id,
                thread_id,
                message_ids,
            })
            .await;
    }
}

async fn sleep_until_or_never(deadline: Option<Instant>) {
    match deadline {
        Some(deadline) => tokio::time::sleep_until(deadline).await,
        None => std::future::pending().await,
    }
}

pub struct AccountCoordinator {
    account_id: AccountId,
    driver: Option<Box<dyn AccountSyncDriver>>,
    store: Arc<dyn MailStorePort>,
    calendar: Option<CoordinatorCalendar>,
    dirty_tx: async_channel::Sender<DirtyEvent>,
    config: CoordinatorConfig,
    cmd_rx: mpsc::Receiver<CoordinatorCommand>,
    pull_interrupt: Arc<Notify>,
    yield_requested: Arc<AtomicBool>,
    power_focus: PowerFocusState,
    sync_failures: u32,
    auth_paused: bool,
    backoff_seed: u64,
    last_poll_at: Instant,
    next_poll_deadline: Instant,
    next_outbox_run: Option<Instant>,
    mail_hold: Option<OutboxHold>,
    calendar_hold: Option<OutboxHold>,
    resume_pull: Option<PullScope>,
    has_synced: bool,
    needs_folder_list: bool,
    /// The folders with mail that is older than what was synced so far.
    backfill_queue: Vec<String>,
    backfill_total_folders: u16,
    backfill_done_folders: u16,
    is_backfilling: bool,
    push_failures: u32,
    push_resumes_at: Option<Instant>,
    is_push_refused: bool,
    push_mode: Arc<AtomicU8>,
    rehydrated_invite_messages: HashSet<MessageId>,
    invite_repair_ran: bool,
}

impl AccountCoordinator {
    pub fn spawn(
        account_id: AccountId,
        driver: Box<dyn AccountSyncDriver>,
        store: Arc<dyn MailStorePort>,
        dirty_tx: async_channel::Sender<DirtyEvent>,
        config: CoordinatorConfig,
    ) -> (CoordinatorHandle, tokio::task::JoinHandle<()>) {
        Self::spawn_with_calendar(account_id, driver, store, None, dirty_tx, config)
    }

    pub fn spawn_with_calendar(
        account_id: AccountId,
        driver: Box<dyn AccountSyncDriver>,
        store: Arc<dyn MailStorePort>,
        calendar: Option<CoordinatorCalendar>,
        dirty_tx: async_channel::Sender<DirtyEvent>,
        config: CoordinatorConfig,
    ) -> (CoordinatorHandle, tokio::task::JoinHandle<()>) {
        Self::spawn_connection(
            account_id,
            CoordinatorConnection {
                driver: Some(driver),
                calendar,
                forgets_sync_cursor: false,
            },
            store,
            dirty_tx,
            config,
        )
    }

    pub fn spawn_connection(
        account_id: AccountId,
        mut connection: CoordinatorConnection,
        store: Arc<dyn MailStorePort>,
        dirty_tx: async_channel::Sender<DirtyEvent>,
        config: CoordinatorConfig,
    ) -> (CoordinatorHandle, tokio::task::JoinHandle<()>) {
        let (cmd_tx, cmd_rx) = mpsc::channel(64);
        let pull_interrupt = Arc::new(Notify::new());
        let yield_requested = Arc::new(AtomicBool::new(false));
        let push_mode = Arc::new(AtomicU8::new(PushTransportMode::PollingFallback.as_u8()));
        if let Some(driver) = connection.driver.as_mut() {
            driver.attach_push_mode_sink(Arc::clone(&push_mode));
        }
        let initial_interval = config.poll_interval_for(PowerFocusState::Focused);
        let now = Instant::now();
        let actor = Self {
            account_id,
            driver: connection.driver,
            store,
            calendar: connection.calendar,
            dirty_tx,
            config,
            cmd_rx,
            pull_interrupt: Arc::clone(&pull_interrupt),
            yield_requested: Arc::clone(&yield_requested),
            power_focus: PowerFocusState::Focused,
            sync_failures: 0,
            auth_paused: false,
            backoff_seed: 1,
            last_poll_at: now,
            next_poll_deadline: now + initial_interval,
            next_outbox_run: None,
            mail_hold: None,
            calendar_hold: None,
            resume_pull: None,
            has_synced: false,
            needs_folder_list: true,
            backfill_queue: Vec::new(),
            backfill_total_folders: 0,
            backfill_done_folders: 0,
            is_backfilling: false,
            push_failures: 0,
            push_resumes_at: None,
            is_push_refused: false,
            push_mode: Arc::clone(&push_mode),
            rehydrated_invite_messages: HashSet::new(),
            invite_repair_ran: false,
        };
        let join = tokio::spawn(actor.run());
        (
            CoordinatorHandle {
                cmd_tx,
                pull_interrupt,
                yield_requested,
                push_mode,
            },
            join,
        )
    }

    async fn run(mut self) {
        // A snooze that ended while the app was closed must not wait for the server to answer.
        self.wake_due_snoozes().await;
        loop {
            match self.next_wake().await {
                Wake::Command(None | Some(CoordinatorCommand::Shutdown)) => {
                    debug!(account_id = %self.account_id, "shutting down account coordinator");
                    break;
                }
                Wake::Command(Some(command)) => {
                    self.yield_requested.store(false, Ordering::SeqCst);
                    self.handle_command(command).await;
                }
                Wake::OutboxDue => self.run_outbox(false).await,
                Wake::ResumePull(scope) => self.sync(scope).await,
                Wake::Backfill => self.continue_backfill().await,
                Wake::PollDue => {
                    let scope = if self.has_synced {
                        PullScope::ChangedFolders
                    } else {
                        PullScope::AllFolders
                    };
                    self.sync(scope).await;
                }
                Wake::Push(outcome) => self.handle_push(outcome).await,
            }
        }
    }

    /// Waits for the next thing to do. Meanwhile the server can push changes of the inbox.
    async fn next_wake(&mut self) -> Wake {
        let is_listening = self.can_listen();
        let can_backfill = self.can_backfill();
        let resume_pull = self.resume_pull;
        let backfill_pause = self.config.backfill_pause;
        let outbox_deadline = self.next_outbox_run;
        let poll_deadline = (!self.auth_paused).then_some(self.next_poll_deadline);

        let cancel = CancellationToken::new();
        let driver = &mut self.driver;
        let cmd_rx = &mut self.cmd_rx;
        let listen = async {
            if is_listening && let Some(driver) = driver.as_mut() {
                driver.wait_for_realtime_wake(cancel.clone()).await
            } else {
                std::future::pending().await
            }
        };
        tokio::pin!(listen);

        let wake = tokio::select! {
            // An interrupted pull must see `Reconfigure` before the poll timer runs it again.
            biased;
            command = cmd_rx.recv() => Wake::Command(command),
            _ = sleep_until_or_never(outbox_deadline) => Wake::OutboxDue,
            scope = async { resume_pull.unwrap_or(PullScope::Inbox) }, if resume_pull.is_some() => {
                Wake::ResumePull(scope)
            }
            _ = sleep_until_or_never(poll_deadline) => Wake::PollDue,
            _ = tokio::time::sleep(backfill_pause), if can_backfill => Wake::Backfill,
            outcome = &mut listen => Wake::Push(outcome),
        };

        let mut has_missed_push = false;
        if is_listening && !matches!(wake, Wake::Push(_)) && !wake.ends_connection() {
            cancel.cancel();
            let ended = tokio::time::timeout(LISTEN_END_GRACE, &mut listen).await;
            has_missed_push = matches!(ended, Ok(Ok(RealtimeWakeReason::RemoteChangeDetected)));
        }

        if matches!(wake, Wake::ResumePull(_)) {
            self.resume_pull = None;
        }
        if matches!(wake, Wake::OutboxDue) {
            self.next_outbox_run = None;
        }
        if has_missed_push && self.resume_pull.is_none() {
            self.resume_pull = Some(PullScope::Inbox);
        }
        wake
    }

    fn can_backfill(&self) -> bool {
        !self.backfill_queue.is_empty()
            && self.sync_failures == 0
            && !self.auth_paused
            && self.power_focus != PowerFocusState::BatteryLowPower
    }

    fn can_listen(&self) -> bool {
        self.has_push()
            && self.has_synced
            && self.sync_failures == 0
            && !self.auth_paused
            && self.resume_pull.is_none()
            && !self.can_backfill()
            && self
                .push_resumes_at
                .is_none_or(|resumes_at| resumes_at <= Instant::now())
    }

    fn has_push(&self) -> bool {
        self.driver
            .as_ref()
            .is_some_and(|driver| driver.capabilities().supports_push_idle)
            && !self.is_push_refused
    }

    fn is_opportunistic_push(&self) -> bool {
        self.driver
            .as_ref()
            .is_some_and(|driver| driver.is_opportunistic_push())
    }

    fn is_push_paused(&self) -> bool {
        self.push_resumes_at
            .is_some_and(|resumes_at| resumes_at > Instant::now())
    }

    fn poll_interval(&self) -> Duration {
        if self.has_push() && !self.is_push_paused() && !self.can_backfill() {
            if self.is_opportunistic_push() {
                self.config.opportunistic_push_reconcile_interval
            } else {
                self.config.status_interval_for(self.power_focus)
            }
        } else {
            self.config.poll_interval_for(self.power_focus)
        }
    }

    async fn handle_command(&mut self, command: CoordinatorCommand) {
        match command {
            CoordinatorCommand::SyncNow => {
                self.auth_paused = false;
                self.needs_folder_list = true;
                self.resume_pull = None;
                self.sync(PullScope::AllFolders).await;
            }
            CoordinatorCommand::Reconfigure(mut connection, switched) => {
                if let Some(driver) = connection.driver.as_mut() {
                    driver.attach_push_mode_sink(Arc::clone(&self.push_mode));
                }
                self.driver = connection.driver;
                self.calendar = connection.calendar;
                let _ = switched.send(());
                self.start_over();
                if connection.forgets_sync_cursor
                    && let Err(err) = self.forget_server().await
                {
                    self.handle_sync_error(ConnectorError::Store(err)).await;
                    return;
                }
                self.sync(PullScope::AllFolders).await;
            }
            CoordinatorCommand::FlushOutbox => {
                if self.resume_pull.is_some() || self.mail_hold.is_some() {
                    self.run_outbox(true).await;
                } else {
                    self.schedule_outbox_run(Instant::now() + self.config.outbox_batch_delay);
                }
            }
            CoordinatorCommand::FlushAllHoldsAndDrain(done) => {
                let _ = self.store.flush_all_holds_now(self.account_id).await;
                self.run_outbox(true).await;
                let _ = done.send(());
            }
            CoordinatorCommand::SetPowerFocus(state) => {
                let returns_to_app = state == PowerFocusState::Focused && self.power_focus != state;
                self.needs_folder_list |= returns_to_app;
                self.power_focus = state;
                if state == PowerFocusState::BatteryLowPower
                    && self.is_backfilling
                    && self.sync_failures == 0
                {
                    self.is_backfilling = false;
                    self.emit_sync_state(SyncState::Idle).await;
                }
                if self.sync_failures == 0 && !self.auth_paused {
                    self.next_poll_deadline =
                        (self.last_poll_at + self.poll_interval()).max(Instant::now());
                }
            }
            CoordinatorCommand::Backfill(request) => {
                if let Err(err) = self.run_backfill(request).await {
                    self.handle_sync_error(err).await;
                }
            }
            CoordinatorCommand::Hydrate(message_id, reply) => {
                let outcome = self.hydrate(message_id).await;
                self.look_again_after(&outcome);
                let _ = reply.send(outcome);
            }
            CoordinatorCommand::Rehydrate(message_id, reply) => {
                let outcome = self.rehydrate(message_id).await;
                self.look_again_after(&outcome);
                let _ = reply.send(outcome);
            }
            CoordinatorCommand::FetchAttachment(message_id, attachment, reply) => {
                let outcome = self.fetch_attachment(message_id, &attachment).await;
                self.look_again_after(&outcome);
                let _ = reply.send(outcome);
            }
            CoordinatorCommand::Search(query, max_results, reply) => {
                if !reply.is_closed() {
                    let _ = reply.send(self.search(&query, max_results).await);
                }
            }
            CoordinatorCommand::Shutdown => {}
        }
    }

    fn start_over(&mut self) {
        self.auth_paused = false;
        self.sync_failures = 0;
        self.next_outbox_run = None;
        self.mail_hold = None;
        self.calendar_hold = None;
        self.resume_pull = None;
        self.has_synced = false;
        self.needs_folder_list = true;
        self.backfill_queue.clear();
        self.backfill_total_folders = 0;
        self.backfill_done_folders = 0;
        self.is_backfilling = false;
        self.push_failures = 0;
        self.push_resumes_at = None;
        self.is_push_refused = false;
        self.push_mode.store(
            PushTransportMode::PollingFallback.as_u8(),
            Ordering::Relaxed,
        );
        self.rehydrated_invite_messages.clear();
        self.invite_repair_ran = false;
    }

    async fn forget_server(&mut self) -> Result<(), PortError> {
        self.store.forget_server_copies(self.account_id).await?;
        self.store
            .save_sync_cursor(self.account_id, &SyncCursor::None)
            .await
    }

    async fn hydrate(&mut self, message_id: MessageId) -> Result<(), ConnectorError> {
        let Some(driver) = self.driver.as_mut() else {
            return Err(ConnectorError::Refused(
                "Mail is not connected for this account".to_string(),
            ));
        };
        let Some(target) = self.store.undownloaded_message(message_id).await? else {
            return Ok(());
        };
        let payload = driver
            .hydrate_message(&target, HydrationMode::FullRawMime)
            .await?;
        let report = self
            .store
            .apply_delta_batch(
                self.account_id,
                vec![SyncDeltaItem::MessageUpserted(payload)],
            )
            .await?;
        announce_delta(&self.dirty_tx, self.account_id, report).await;
        Ok(())
    }

    async fn rehydrate(&mut self, message_id: MessageId) -> Result<(), ConnectorError> {
        let Some(driver) = self.driver.as_mut() else {
            return Err(ConnectorError::Refused(
                "Mail is not connected for this account".to_string(),
            ));
        };
        if !self.rehydrated_invite_messages.insert(message_id) {
            return Ok(());
        }
        let target = match self.store.remote_message_ref(message_id).await {
            Ok(Some(target)) => target,
            Ok(None) => return Ok(()),
            Err(err) => {
                self.rehydrated_invite_messages.remove(&message_id);
                return Err(err.into());
            }
        };
        let payload = match driver
            .hydrate_message(&target, HydrationMode::FullRawMime)
            .await
        {
            Ok(payload) => payload,
            Err(err) => {
                if err.is_transient() || err.is_auth_revoked() {
                    self.rehydrated_invite_messages.remove(&message_id);
                }
                return Err(err);
            }
        };
        let report = match self
            .store
            .apply_delta_batch(
                self.account_id,
                vec![SyncDeltaItem::MessageUpserted(payload)],
            )
            .await
        {
            Ok(report) => report,
            Err(err) => {
                self.rehydrated_invite_messages.remove(&message_id);
                return Err(err.into());
            }
        };
        announce_delta(&self.dirty_tx, self.account_id, report).await;
        Ok(())
    }

    async fn repair_missing_calendar_invites(&mut self) {
        if self.invite_repair_ran || self.driver.is_none() {
            return;
        }
        let candidates = match self
            .store
            .messages_missing_calendar_invites(self.account_id, INVITE_REPAIR_BATCH_LIMIT)
            .await
        {
            Ok(ids) => ids,
            Err(err) => {
                warn!(
                    account_id = %self.account_id,
                    error = %err,
                    "failed querying stored messages missing calendar invites"
                );
                return;
            }
        };
        let mut interrupted = false;
        for message_id in candidates {
            if self.yield_requested.load(Ordering::SeqCst) {
                interrupted = true;
                break;
            }
            if let Err(err) = self.rehydrate(message_id).await {
                warn!(
                    account_id = %self.account_id,
                    %message_id,
                    error = %err,
                    "failed self-healing stored calendar invite"
                );
                if err.is_transient() || err.is_auth_revoked() {
                    interrupted = true;
                    break;
                }
            }
        }
        if !interrupted {
            self.invite_repair_ran = true;
        }
    }

    async fn fetch_attachment(
        &mut self,
        message_id: MessageId,
        attachment: &RemoteAttachmentRef,
    ) -> Result<Vec<u8>, ConnectorError> {
        let Some(driver) = self.driver.as_mut() else {
            return Err(ConnectorError::Refused(
                "Mail is not connected for this account".to_string(),
            ));
        };
        let target = self
            .store
            .remote_message_ref(message_id)
            .await?
            .ok_or_else(|| {
                ConnectorError::Refused("this message is not on a server".to_string())
            })?;
        let payload = driver.fetch_attachment(&target, attachment).await?;
        Ok(payload.bytes)
    }

    async fn search(
        &mut self,
        query: &RemoteSearchQuery,
        max_results: usize,
    ) -> Result<Vec<ThreadId>, ConnectorError> {
        let Some(driver) = self.driver.as_mut() else {
            return Ok(Vec::new());
        };
        let cursor = self.store.get_sync_cursor(self.account_id).await?;
        let store = Arc::clone(&self.store);
        let mut sink = StoreSink {
            account_id: self.account_id,
            store: store.as_ref(),
            dirty_tx: &self.dirty_tx,
        };
        let mut context = SyncContext::new(
            self.account_id,
            &cursor,
            store.as_ref(),
            &mut sink,
            &self.yield_requested,
        );
        let found = driver
            .search_remote_messages(&mut context, query, max_results)
            .await?;
        Ok(store.threads_of_messages(self.account_id, found).await?)
    }

    /// A message that is not where it was known to be means that a folder changed.
    fn look_again_after<T>(&mut self, outcome: &Result<T, ConnectorError>) {
        if matches!(outcome, Err(ConnectorError::Refused(_))) {
            self.next_poll_deadline = Instant::now();
        }
    }

    async fn handle_push(&mut self, outcome: Result<RealtimeWakeReason, ConnectorError>) {
        if self.is_opportunistic_push() {
            match outcome {
                Ok(RealtimeWakeReason::RemoteChangeDetected) => {
                    self.push_failures = 0;
                    self.push_resumes_at = None;
                    self.sync(PullScope::Inbox).await;
                }
                Ok(RealtimeWakeReason::HeartbeatElapsed | RealtimeWakeReason::Cancelled) => {
                    self.push_failures = 0;
                }
                Ok(RealtimeWakeReason::SystemWoke) => {
                    self.push_mode.store(
                        PushTransportMode::PollingFallback.as_u8(),
                        Ordering::Relaxed,
                    );
                    self.sync(PullScope::ChangedFolders).await;
                }
                Err(err) if err.is_transient() => {
                    self.push_mode.store(
                        PushTransportMode::PollingFallback.as_u8(),
                        Ordering::Relaxed,
                    );
                    self.push_failures = self.push_failures.saturating_add(1);
                    self.push_resumes_at =
                        Some(Instant::now() + self.config.opportunistic_push_retry_cooldown);
                    self.next_poll_deadline = Instant::now() + self.poll_interval();
                }
                Err(_) => {
                    self.push_mode.store(
                        PushTransportMode::PollingFallback.as_u8(),
                        Ordering::Relaxed,
                    );
                    self.is_push_refused = true;
                    self.next_poll_deadline = Instant::now() + self.poll_interval();
                }
            }
            return;
        }
        match outcome {
            Ok(RealtimeWakeReason::RemoteChangeDetected) => {
                self.push_failures = 0;
                self.sync(PullScope::Inbox).await;
            }
            Ok(RealtimeWakeReason::HeartbeatElapsed | RealtimeWakeReason::Cancelled) => {
                self.push_failures = 0;
            }
            Ok(RealtimeWakeReason::SystemWoke) => {
                self.push_mode.store(
                    PushTransportMode::PollingFallback.as_u8(),
                    Ordering::Relaxed,
                );
                self.sync(PullScope::ChangedFolders).await;
            }
            Err(err) if err.is_transient() => {
                self.push_mode.store(
                    PushTransportMode::PollingFallback.as_u8(),
                    Ordering::Relaxed,
                );
                self.push_failures = self.push_failures.saturating_add(1);
                if self.push_failures == 1 {
                    self.sync(PullScope::ChangedFolders).await;
                    return;
                }
                let resumes_at = Instant::now() + self.retry_delay(self.push_failures, &err);
                self.push_resumes_at = Some(resumes_at);
                self.next_poll_deadline = self.next_poll_deadline.min(resumes_at);
            }
            Err(err) if err.is_auth_revoked() => {
                self.push_mode.store(
                    PushTransportMode::PollingFallback.as_u8(),
                    Ordering::Relaxed,
                );
                self.handle_sync_error(err).await;
            }
            Err(err) => {
                self.push_mode.store(
                    PushTransportMode::PollingFallback.as_u8(),
                    Ordering::Relaxed,
                );
                warn!(account_id = %self.account_id, error = %err, "the server does not push changes");
                self.is_push_refused = true;
                self.next_poll_deadline = Instant::now() + self.poll_interval();
            }
        }
    }

    /// Only the pull can be dropped: it repeats safely, while an outbox mutation may already have
    /// reached the server.
    async fn sync(&mut self, scope: PullScope) {
        let pull_interrupt = Arc::clone(&self.pull_interrupt);
        let end = tokio::select! {
            _ = pull_interrupt.notified() => return,
            end = self.sync_once(scope) => end,
        };
        match end {
            SyncEnd::Complete => {
                self.mail_hold = None;
                self.run_outbox(true).await;
            }
            SyncEnd::Yielded => self.run_outbox(false).await,
            SyncEnd::Failed => {
                self.release_due_changes().await;
                self.schedule_next_outbox_run().await;
            }
        }
    }

    async fn sync_once(&mut self, scope: PullScope) -> SyncEnd {
        if scope != PullScope::ChangedFolders {
            self.emit_sync_state(SyncState::Syncing { progress: None })
                .await;
        }
        match self.pull(scope).await {
            Ok(SyncEnd::Complete) => {}
            Ok(end) => return end,
            Err(err) => {
                self.handle_sync_error(err).await;
                return SyncEnd::Failed;
            }
        }

        let mut finished_state = SyncState::Idle;
        if scope != PullScope::Inbox {
            self.has_synced = true;
            if let Some(problem) = self.sync_calendars().await {
                finished_state = problem;
            }
            self.repair_missing_calendar_invites().await;
            if let Err(err) = self.store.purge_expired_orphans(Utc::now()).await {
                warn!(account_id = %self.account_id, error = %err, "failed deleting old mail");
            }
            self.last_poll_at = Instant::now();
        }
        self.sync_failures = 0;
        if !self.is_opportunistic_push() {
            self.push_resumes_at = None;
        }
        if scope != PullScope::Inbox {
            self.next_poll_deadline = self.last_poll_at + self.poll_interval();
        }
        self.emit_sync_state(finished_state).await;
        SyncEnd::Complete
    }

    async fn pull(&mut self, scope: PullScope) -> Result<SyncEnd, ConnectorError> {
        if self.driver.is_none() {
            return Ok(SyncEnd::Complete);
        }
        let cursor = self.store.get_sync_cursor(self.account_id).await?;
        if self.needs_folder_list || matches!(cursor, SyncCursor::None) {
            let Some(driver) = self.driver.as_mut() else {
                return Ok(SyncEnd::Complete);
            };
            let folders = driver.list_collections().await?;
            self.store
                .upsert_collections(self.account_id, folders)
                .await?;
            self.needs_folder_list = false;
            self.emit_dirty(DirtyEvent::CollectionsChanged {
                account_id: self.account_id,
            })
            .await;
        }

        let store = Arc::clone(&self.store);
        let mut sink = StoreSink {
            account_id: self.account_id,
            store: store.as_ref(),
            dirty_tx: &self.dirty_tx,
        };
        let mut progress_sink = CoordinatorProgressSink::new(self.account_id, &self.dirty_tx, None);
        let mut context = SyncContext::new(
            self.account_id,
            &cursor,
            store.as_ref(),
            &mut sink,
            &self.yield_requested,
        )
        .with_progress_sink(&mut progress_sink);
        let Some(driver) = self.driver.as_mut() else {
            return Ok(SyncEnd::Complete);
        };
        let outcome = driver.pull_delta(&mut context, scope).await?;
        self.store
            .save_sync_cursor(self.account_id, &outcome.cursor)
            .await?;
        if !outcome.is_complete {
            // The folders that were done are not asked for again, only checked.
            self.resume_pull = Some(match scope {
                PullScope::Inbox => PullScope::Inbox,
                PullScope::AllFolders | PullScope::ChangedFolders => PullScope::ChangedFolders,
            });
            return Ok(SyncEnd::Yielded);
        }
        self.backfill_queue = incomplete_folders(&outcome.cursor);
        self.backfill_total_folders = u16::try_from(self.backfill_queue.len()).unwrap_or(u16::MAX);
        self.backfill_done_folders = 0;
        self.is_backfilling = false;
        Ok(SyncEnd::Complete)
    }

    /// Returns the state to show when the calendars could not be synced.
    async fn sync_calendars(&mut self) -> Option<SyncState> {
        let calendar = self.calendar.as_mut()?;
        let window = CalendarExpansionWindow::rolling_around(Utc::now(), self.config.display_tz);
        let reports = calendar
            .connector
            .sync_all_calendars(calendar.store.as_ref(), window)
            .await;
        match reports {
            Ok(reports) => {
                self.calendar_hold = None;
                for report in reports {
                    self.emit_dirty(DirtyEvent::CalendarChanged {
                        account_id: self.account_id,
                        calendar_id: report.calendar_id,
                    })
                    .await;
                    if !report.correlated_threads.is_empty() {
                        self.emit_dirty(DirtyEvent::ThreadsChanged {
                            account_id: self.account_id,
                            thread_ids: report.correlated_threads,
                        })
                        .await;
                    }
                }
                None
            }
            Err(err) => {
                warn!(
                    account_id = %self.account_id,
                    error = %err,
                    "calendar sync failed during account sync tick"
                );
                if err.is_auth_revoked() && self.driver.is_none() {
                    self.auth_paused = true;
                    return Some(SyncState::AuthRequired {
                        reason: err.detail(),
                    });
                }
                Some(SyncState::Error {
                    message: format!("Calendar sync failed. {}", err.detail()),
                })
            }
        }
    }

    async fn continue_backfill(&mut self) {
        let Some(folder) = self.backfill_queue.first().cloned() else {
            return;
        };
        if !self.is_backfilling {
            self.is_backfilling = true;
            let folders_total = self
                .backfill_total_folders
                .max(u16::try_from(self.backfill_queue.len()).unwrap_or(u16::MAX));
            self.backfill_total_folders = folders_total;
            self.emit_sync_state(SyncState::Syncing {
                progress: Some(SyncProgress {
                    folder: Some(folder.clone()),
                    synced_messages: 0,
                    total_messages: None,
                    folders_done: self.backfill_done_folders,
                    folders_total,
                }),
            })
            .await;
        }
        let request = BackfillRequest {
            collection_remote_id: Some(folder.clone()),
            since: None,
            max_messages: self.config.backfill_window_messages,
            page_token: None,
        };
        match self.run_backfill(request).await {
            Ok(false) => {}
            Ok(true) => {
                self.backfill_queue.retain(|queued| *queued != folder);
                self.backfill_done_folders = self
                    .backfill_done_folders
                    .saturating_add(1)
                    .min(self.backfill_total_folders);
            }
            Err(err) if err.is_transient() || err.is_auth_revoked() => {
                self.is_backfilling = false;
                self.handle_sync_error(err).await;
            }
            Err(err) => {
                warn!(%folder, error = %err, "stopped loading older mail of a folder");
                self.backfill_queue.retain(|queued| *queued != folder);
                self.backfill_done_folders = self
                    .backfill_done_folders
                    .saturating_add(1)
                    .min(self.backfill_total_folders);
                self.next_poll_deadline = Instant::now() + self.poll_interval();
            }
        }
        if self.backfill_queue.is_empty() && self.sync_failures == 0 {
            self.next_poll_deadline = self
                .next_poll_deadline
                .max(self.last_poll_at + self.poll_interval());
            if self.is_backfilling {
                self.is_backfilling = false;
                self.emit_sync_state(SyncState::Idle).await;
            }
        }
    }

    /// Adds one window of older mail. Returns whether the folder is complete now.
    async fn run_backfill(&mut self, request: BackfillRequest) -> Result<bool, ConnectorError> {
        let Some(driver) = self.driver.as_mut() else {
            return Ok(true);
        };
        let mut cursor = self.store.get_sync_cursor(self.account_id).await?;
        let folder = request
            .collection_remote_id
            .clone()
            .unwrap_or_else(|| "INBOX".to_string());
        let store = Arc::clone(&self.store);
        let mut sink = StoreSink {
            account_id: self.account_id,
            store: store.as_ref(),
            dirty_tx: &self.dirty_tx,
        };
        let folder_override = (self.backfill_total_folders > 0)
            .then_some((self.backfill_done_folders, self.backfill_total_folders));
        let mut progress_sink =
            CoordinatorProgressSink::new(self.account_id, &self.dirty_tx, folder_override);
        let mut context = SyncContext::new(
            self.account_id,
            &cursor,
            store.as_ref(),
            &mut sink,
            &self.yield_requested,
        )
        .with_progress_sink(&mut progress_sink);
        let outcome = driver.backfill_window(&mut context, request).await?;
        match &mut cursor {
            SyncCursor::Imap { folders } => {
                if let Some(folder) = folders.get_mut(&folder)
                    && outcome.min_synced_uid.is_some()
                {
                    folder.min_synced_uid = outcome.min_synced_uid;
                    self.store
                        .save_sync_cursor(self.account_id, &cursor)
                        .await?;
                }
            }
            SyncCursor::Gmail {
                backfill_page_token,
                ..
            } => {
                *backfill_page_token = outcome.next_page_token.clone();
                self.store
                    .save_sync_cursor(self.account_id, &cursor)
                    .await?;
            }
            SyncCursor::None | SyncCursor::MicrosoftGraph { .. } => {}
        }
        Ok(outcome.exhausted)
    }

    fn schedule_outbox_run(&mut self, at: Instant) {
        self.next_outbox_run = Some(match self.next_outbox_run {
            Some(scheduled) => scheduled.min(at),
            None => at,
        });
    }

    /// Whether an outbox may try its server. One that waits for the network tries early when the
    /// user does something, but not again at once.
    fn may_send(&self, hold: Option<OutboxHold>, is_requested: bool) -> bool {
        let Some(hold) = hold else {
            return true;
        };
        let now = Instant::now();
        now >= hold.until || (is_requested && now >= hold.failed_at + self.config.base_backoff)
    }

    fn hold_after(&mut self, hold: Option<OutboxHold>, err: &ConnectorError) -> OutboxHold {
        let failures = hold.map_or(0, |hold| hold.failures).saturating_add(1);
        let failed_at = Instant::now();
        OutboxHold {
            failures,
            failed_at,
            until: failed_at + self.retry_delay(failures, err),
        }
    }

    async fn run_outbox(&mut self, is_requested: bool) {
        self.release_due_changes().await;
        if !self.auth_paused {
            if self.may_send(self.mail_hold, is_requested) {
                self.drain_mail_outbox().await;
            }
            if self.may_send(self.calendar_hold, is_requested) {
                let has_queued_mail = self.drain_calendar_outbox().await;
                if has_queued_mail && !self.auth_paused && self.mail_hold.is_none() {
                    self.drain_mail_outbox().await;
                }
            }
        }
        self.schedule_next_outbox_run().await;
    }

    /// Wakes snoozed threads and releases held sends whose time has come. Needs no server.
    async fn release_due_changes(&mut self) {
        self.wake_due_snoozes().await;
        if let Err(err) = self
            .store
            .promote_due_holds(self.account_id, Utc::now())
            .await
        {
            warn!(account_id = %self.account_id, error = %err, "failed promoting due send holds");
        }
    }

    async fn wake_due_snoozes(&mut self) {
        let woken = self
            .store
            .wake_due_snoozes(self.account_id, Utc::now())
            .await;
        match woken {
            Ok(woken) if !woken.is_empty() => {
                self.emit_dirty(DirtyEvent::SnoozesEnded {
                    account_id: self.account_id,
                    thread_ids: woken.clone(),
                })
                .await;
                self.emit_dirty(DirtyEvent::ThreadsChanged {
                    account_id: self.account_id,
                    thread_ids: woken,
                })
                .await;
            }
            Ok(_) => {}
            Err(err) => {
                warn!(account_id = %self.account_id, error = %err, "failed waking due snoozes");
            }
        }
    }

    async fn schedule_next_outbox_run(&mut self) {
        if let Ok(Some(next_wake)) = self
            .store
            .next_scheduled_outbox_or_snooze_wake(self.account_id)
            .await
        {
            let wait = (next_wake - Utc::now()).to_std().unwrap_or(OVERDUE_RETRY);
            self.schedule_outbox_run(Instant::now() + wait.max(Duration::from_millis(10)));
        }
        for hold in [self.mail_hold, self.calendar_hold].into_iter().flatten() {
            self.schedule_outbox_run(hold.until.max(Instant::now() + Duration::from_millis(10)));
        }
    }

    /// Returns whether it finished a change, which can have queued an email to the guests.
    async fn drain_calendar_outbox(&mut self) -> bool {
        let Some(calendar) = &mut self.calendar else {
            return false;
        };
        let drained = calendar
            .connector
            .drain_calendar_outbox(
                calendar.store.as_ref(),
                None,
                Utc::now(),
                self.config.max_mutation_attempts,
            )
            .await;
        let drained = match drained {
            Ok(drained) => drained,
            Err(err) => {
                warn!(
                    account_id = %self.account_id,
                    error = %err,
                    "failed draining calendar outbox"
                );
                return false;
            }
        };
        match drained.interrupted_by {
            Some((mutation_id, err)) => self.pause_calendar(mutation_id, &err).await,
            None => self.calendar_hold = None,
        }
        drained.processed > 0
    }

    async fn pause_calendar(&mut self, mutation_id: MutationId, err: &ConnectorError) {
        let hold = self.hold_after(self.calendar_hold, err);
        self.calendar_hold = Some(hold);
        let Some(calendar) = &self.calendar else {
            return;
        };
        if let Err(err) = calendar
            .store
            .pause_calendar_mutation(mutation_id, hold.retry_at(), &err.detail())
            .await
        {
            warn!(mutation_id = %mutation_id, error = %err, "failed pausing calendar change");
        }
    }

    async fn drain_mail_outbox(&mut self) {
        if self.driver.is_none() {
            return;
        }
        let mut attempted: BTreeSet<MutationId> = BTreeSet::new();
        loop {
            if let Err(err) = self.store.coalesce_pending_mutations(self.account_id).await {
                warn!(account_id = %self.account_id, error = %err, "failed coalescing outbox");
                return;
            }
            let due = match self
                .store
                .list_due_outbox_mutations(self.account_id, Utc::now())
                .await
            {
                Ok(list) => list,
                Err(err) => {
                    warn!(account_id = %self.account_id, error = %err, "failed listing outbox");
                    return;
                }
            };
            if due.is_empty() {
                break;
            }
            let mut has_new = false;
            for mutation in &due {
                has_new |= attempted.insert(mutation.id);
            }
            if !has_new {
                break;
            }

            let mut due = due.into_iter().peekable();
            while let Some(first) = due.next() {
                let Some(mut remote) = self.resolve_or_rollback(&first).await else {
                    continue;
                };
                let mut together = vec![first];
                while let Some(next) =
                    due.next_if(|next| can_coalesce_ops(&together[0].op, &next.op))
                {
                    let Some(more) = self.resolve_or_rollback(&next).await else {
                        continue;
                    };
                    if let Err(other) = remote.merge(more) {
                        if let Sent::Stop = self.send_all(&together, &remote).await {
                            return;
                        }
                        remote = *other;
                        together.clear();
                    }
                    together.push(next);
                }
                if let Sent::Stop = self.send_all(&together, &remote).await {
                    return;
                }
            }
        }
        let was_waiting = self.mail_hold.take().is_some();
        if was_waiting && self.sync_failures == 0 {
            self.emit_sync_state(SyncState::Idle).await;
        }
    }

    async fn resolve_or_rollback(&mut self, mutation: &OutboxMutation) -> Option<RemoteMutation> {
        match self.store.resolve_remote_mutation(mutation).await {
            Ok(remote) => Some(remote),
            Err(err) => {
                self.rollback_mutation(mutation.id, &err.to_string()).await;
                None
            }
        }
    }

    /// Sends changes of one kind with one request, or one by one when they are refused together.
    async fn send_all(&mut self, mutations: &[OutboxMutation], remote: &RemoteMutation) -> Sent {
        match self.send(mutations, remote).await {
            Sent::NotTogether => {}
            end => return end,
        }
        for mutation in mutations {
            let Some(remote) = self.resolve_or_rollback(mutation).await else {
                continue;
            };
            if let Sent::Stop = self.send(std::slice::from_ref(mutation), &remote).await {
                return Sent::Stop;
            }
        }
        Sent::Done
    }

    async fn send(&mut self, mutations: &[OutboxMutation], remote: &RemoteMutation) -> Sent {
        let Some(first) = mutations.first() else {
            return Sent::Done;
        };
        for mutation in mutations {
            if let Err(err) = self.store.mark_mutation_in_flight(mutation.id).await {
                warn!(mutation_id = %mutation.id, error = %err, "failed marking mutation in-flight");
                return Sent::Stop;
            }
        }

        let mutation_ids: Vec<MutationId> = mutations.iter().map(|m| m.id).collect();
        let Some(driver) = self.driver.as_mut() else {
            return Sent::Stop;
        };
        let sent = driver
            .apply_mutation_for_store(&mutation_ids, remote, self.store.as_ref())
            .await;
        match sent {
            Ok(receipt) => {
                for mutation in mutations {
                    match self.store.complete_mutation(mutation.id, &receipt).await {
                        Ok(thread_ids) if !thread_ids.is_empty() => {
                            self.emit_dirty(DirtyEvent::ThreadsChanged {
                                account_id: self.account_id,
                                thread_ids,
                            })
                            .await;
                        }
                        Ok(_) => {}
                        Err(err) => {
                            warn!(mutation_id = %mutation.id, error = %err, "failed completing mutation");
                        }
                    }
                }
                Sent::Done
            }
            Err(err) if err.is_transient() => {
                self.pause_mail(mutations, &err).await;
                Sent::Stop
            }
            Err(ConnectorError::AuthRevoked(reason)) => {
                self.auth_paused = true;
                for mutation in mutations {
                    self.retry_or_rollback(mutation, &reason).await;
                }
                self.emit_sync_state(SyncState::AuthRequired { reason })
                    .await;
                Sent::Stop
            }
            Err(_) if mutations.len() > 1 => Sent::NotTogether,
            Err(ConnectorError::Refused(reason)) => {
                match self.retry_or_rollback(first, &reason).await {
                    Some(retry_at) => {
                        self.emit_sync_state(SyncState::Backoff { retry_at, reason })
                            .await;
                        Sent::Stop
                    }
                    None => Sent::Done,
                }
            }
            Err(err) => {
                self.rollback_mutation(first.id, &err.to_string()).await;
                Sent::Done
            }
        }
    }

    /// Keeps changes for when the server can be reached again, however long that takes.
    async fn pause_mail(&mut self, mutations: &[OutboxMutation], err: &ConnectorError) {
        let hold = self.hold_after(self.mail_hold, err);
        self.mail_hold = Some(hold);
        let retry_at = hold.retry_at();
        let reason = err.detail();
        for mutation in mutations {
            if let Err(err) = self
                .store
                .pause_mutation(mutation.id, retry_at, &reason)
                .await
            {
                warn!(mutation_id = %mutation.id, error = %err, "failed pausing mutation");
            }
        }
        self.emit_sync_state(SyncState::Backoff { retry_at, reason })
            .await;
    }

    /// Counts a refusal. Returns when the change is tried again, or `None` when it was undone.
    async fn retry_or_rollback(
        &mut self,
        mutation: &OutboxMutation,
        reason: &str,
    ) -> Option<chrono::DateTime<Utc>> {
        let attempts = mutation.attempts.saturating_add(1);
        if attempts >= self.config.max_mutation_attempts {
            self.rollback_mutation(mutation.id, reason).await;
            return None;
        }
        self.backoff_seed = self.backoff_seed.wrapping_add(1);
        let delay = self
            .config
            .compute_backoff(attempts, None, self.backoff_seed);
        let retry_at = Utc::now() + ChronoDuration::milliseconds(delay.as_millis() as i64);
        if let Err(err) = self
            .store
            .schedule_mutation_retry(mutation.id, attempts, retry_at, reason)
            .await
        {
            warn!(mutation_id = %mutation.id, error = %err, "failed scheduling retry");
        }
        Some(retry_at)
    }

    async fn rollback_mutation(&mut self, mutation_id: MutationId, reason: &str) {
        match self
            .store
            .fail_and_rollback_mutation(mutation_id, reason)
            .await
        {
            Ok(affected_threads) => {
                self.emit_dirty(DirtyEvent::MutationRolledBack {
                    account_id: self.account_id,
                    mutation_id,
                    reason: reason.to_string(),
                })
                .await;
                if !affected_threads.is_empty() {
                    self.emit_dirty(DirtyEvent::ThreadsChanged {
                        account_id: self.account_id,
                        thread_ids: affected_threads,
                    })
                    .await;
                }
            }
            Err(err) => {
                warn!(mutation_id = %mutation_id, error = %err, "rollback failed");
            }
        }
    }

    async fn handle_sync_error(&mut self, err: ConnectorError) {
        self.needs_folder_list = true;
        if err.is_auth_revoked() {
            self.auth_paused = true;
            self.emit_sync_state(SyncState::AuthRequired {
                reason: err.detail(),
            })
            .await;
            return;
        }

        if err.is_transient() {
            self.sync_failures = self.sync_failures.saturating_add(1);
            let delay = self.retry_delay(self.sync_failures, &err);
            let retry_at = Utc::now() + ChronoDuration::milliseconds(delay.as_millis() as i64);
            self.next_poll_deadline = Instant::now() + delay;
            self.emit_sync_state(SyncState::Backoff {
                retry_at,
                reason: err.detail(),
            })
            .await;
            return;
        }

        self.next_poll_deadline = Instant::now() + self.poll_interval();
        self.emit_sync_state(SyncState::Error {
            message: err.detail(),
        })
        .await;
    }

    /// How long to wait for an unreachable server. The wait grows, but not past the usual time
    /// between two checks, so mail is back soon after the network is.
    fn retry_delay(&mut self, failures: u32, err: &ConnectorError) -> Duration {
        self.backoff_seed = self.backoff_seed.wrapping_add(1);
        let backoff = self
            .config
            .compute_backoff(failures, None, self.backoff_seed)
            .min(self.config.poll_interval_for(self.power_focus));
        let requested = err.retry_after_ms().map(Duration::from_millis);
        backoff.max(requested.unwrap_or_default())
    }

    async fn emit_sync_state(&mut self, state: SyncState) {
        self.emit_dirty(DirtyEvent::SyncStatusChanged {
            account_id: self.account_id,
            state,
        })
        .await;
    }

    async fn emit_dirty(&mut self, event: DirtyEvent) {
        let _ = self.dirty_tx.send(event).await;
    }
}

fn incomplete_folders(cursor: &SyncCursor) -> Vec<String> {
    match cursor {
        SyncCursor::Imap { folders } => {
            let incomplete: BTreeSet<&String> = folders
                .iter()
                .filter(|(_, folder)| folder.min_synced_uid.is_some_and(|uid| uid > 1))
                .map(|(name, _)| name)
                .collect();
            let (inbox, others): (Vec<&String>, Vec<&String>) =
                incomplete.into_iter().partition(|name| *name == "INBOX");
            inbox.into_iter().chain(others).cloned().collect()
        }
        SyncCursor::Gmail {
            backfill_page_token: Some(_),
            ..
        } => vec!["All Mail".to_string()],
        SyncCursor::Gmail { .. } | SyncCursor::MicrosoftGraph { .. } | SyncCursor::None => {
            Vec::new()
        }
    }
}
