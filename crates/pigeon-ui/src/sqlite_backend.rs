use std::collections::{BTreeSet, HashMap, HashSet};
use std::future::Future;
use std::sync::{Arc, Mutex, PoisonError, RwLock};

use async_trait::async_trait;
use chrono::{DateTime, Duration, NaiveDate, Utc};
use futures::future::BoxFuture;
use gpui::SharedString;
use pigeon_ai::tasks::{
    CompiledMailSearch, ComposeDraft, ExtractedCalendarDraft, RewriteTransform, RewrittenText,
    ThreadCatchUpBrief,
};
use pigeon_ai::{
    AiCapability, AiChatSession, AiError, AiModelInfo, AiSettings, ChatImageAttachment,
    DefaultProviderFactory, PersistedChatSession, ProviderAvailability, ProviderFactory,
    SecretString,
};
use pigeon_connector::caldav::{CalDavConfig, CalDavConnector};
use pigeon_connector::coordinator::{
    AccountCoordinator, CoordinatorCalendar, CoordinatorConfig, CoordinatorConnection,
    CoordinatorHandle, PowerFocusState,
};
use pigeon_connector::driver::{
    AccountSyncDriver, ConnectorError, RemoteAttachmentRef, RemoteSearchQuery,
};
use pigeon_connector::google_api::{
    DEFAULT_GCAL_API_BASE_URL, DEFAULT_GMAIL_API_BASE_URL, GmailApiClient, GmailApiConfig,
    GmailApiDriver, GoogleCalendarApiConfig, GoogleCalendarConnector, GoogleHttpConfig,
};
use pigeon_connector::google_cal_oauth::{
    BearerTokenProvider, GOOGLE_OAUTH_USERINFO_ENDPOINT, GoogleCalendarOAuthTokens,
    GoogleOAuthClientConfig, GoogleOAuthScopes, GoogleOAuthTokenSource, fetch_google_userinfo_from,
    google_caldav_v2_principal_url, start_loopback_flow_with_scopes,
};
use pigeon_connector::image_proxy::{ImageProxyConfig, RemoteImageProxy};
use pigeon_connector::imap_smtp::{
    ImapAuth, ImapIdleConfig, ImapSmtpConfig, ImapSmtpConnector, ImapTlsMode, SmtpTlsMode,
};
use pigeon_connector::microsoft_graph::{
    MICROSOFT_GRAPH_BASE_URL, MicrosoftGraphCalendarConfig, MicrosoftGraphCalendarConnector,
    MicrosoftGraphMailConfig, MicrosoftGraphMailDriver, MicrosoftOAuthClientConfig,
    MicrosoftOAuthCredentials, MicrosoftOAuthScopes, MicrosoftOAuthTokenSource,
    MicrosoftOAuthTokens, fetch_microsoft_userinfo_from, start_microsoft_loopback_flow,
};
use pigeon_connector::{
    AccountConnection, ConnectionProbeError, ConnectionProbeReport, DEFAULT_AUTODISCOVER_TIMEOUT,
    DetectedProvider, DnsError, InviteAnswer, InviteAnswerError, PimStoreCalendarAdapter,
    PimStoreMailAdapter, ProbeTimeouts, answer_invite, autodiscover_domain, normalize_app_password,
    verify_google_oauth_account_for_services, verify_imap_smtp_caldav_connection,
    verify_microsoft_graph_account_for_services,
};
use pigeon_core::email_ast::{CalendarInviteBanner, EmailAst, EmailBodyInput, build_email_ast};
use pigeon_core::ical::{
    AlarmTrigger, EventAlarms, Tz, expand_events_in_window, read_event_alarms,
    resolve_display_timezone,
};
use pigeon_core::markdown_mime::compile_markdown_to_mime;
use pigeon_core::mime::{OutgoingAttachment, parse_mime_message};
use pigeon_core::model::{
    Account, AccountId, AccountSettings, AttachmentId, AttachmentMeta, BackfillRequest,
    BodyCacheState, Calendar, CalendarCapabilities, CalendarEvent, CalendarId, CalendarOccurrence,
    Collection, CollectionId, ContactFrecency, DirtyEvent, EmailAddress, EventAttendee, EventId,
    EventStatus, GoogleSignInServices, InboxFilterMode, InviteLink, Message, MessageId, MutationId,
    OutboxOp, ProviderCapabilities, ProviderKind, PushTransportMode, RecurrenceScope, RsvpStatus,
    SenderPreference, SignatureTemplate, SyncCursor, SyncState, SystemRole, ThreadId,
    ThreadSummary, normalize_filename_nfc,
};
use pigeon_core::recurrence::{EventSeries, NewEventIds, SeriesError};
use pigeon_store::{
    AiWorkspaceContext, AttachmentByteLoader, CalDavOAuthCredentials, CalendarRangeQuery,
    CalendarRsvpRequest, CalendarSeriesKey, ChatGptAccountStatus, ChatTurnStream, ConflictQuery,
    DraftSaveRequest, FolderScope, InviteKey, MailboxFolderCounts, OutboxPause, ParsedSearchQuery,
    PimAiService, PimStore, SearchFolder, SendHoldRequest, StoreError, ThreadListPage,
    ThreadListQuery as StoreThreadListQuery, ThreadPageCursor, caldav_password_key, get_vault_json,
    imap_password_key, microsoft_oauth_key, parse_search_query, set_vault_json, smtp_password_key,
};
use tokio_util::sync::CancellationToken;
use unicode_normalization::UnicodeNormalization;
use zeroize::Zeroizing;

use crate::bridge::{
    AbortOnDrop, AccountServers, AccountSyncDetails, AccountTransportDiagnostic,
    AccountVerificationError, AiAnswer, BackendError, CACHE_HAS_PENDING_CHANGES,
    CalendarConflictVm, CalendarEventCardVm, CalendarEventUpsertRequest, CalendarRsvpAction,
    ChatGptSignInSession, ChatQuestion, ComposerDraftPayload, ConnectionProbe, ConnectionVerifier,
    CorrelatedInviteVm, DeveloperDiagnostics, DraftSavedReceipt, GoogleCalendarOAuthOutcome,
    GoogleCalendarOAuthRequest, GoogleCalendarOAuthSession, ImapCalDavAccountRequest,
    ImapCalDavRegistrationHook, InviteRsvpAction, MailUiBackend, MailboxScope, MessageDetail,
    MessageSummary, MicrosoftOAuthOutcome, MicrosoftOAuthRequest, MicrosoftOAuthSession,
    SearchChip, SendQueuedReceipt, StagedAttachmentPreview, ThreadDetail, ThreadListQuery,
    UndoAction, UndoReceipt, default_is_alpha_build, reject_duplicate_account, rejected,
    running_app_version,
};
use crate::calendar_recurrence::summarize_rrule;
use crate::calendar_series::{
    CalendarEventRef, CalendarUndoReceipt, delete_in_scope, edit_in_scope, event_draft, is_stored,
    occurrence_card, stored_occurrence_window,
};
use crate::calendar_split::{
    SplitSeries, end_series_before, occurrence_in, recurrence_id_in, split_series, starts_with,
};
use crate::env_file::PigeonEnv;
use crate::folder_tree::folder_name;
use crate::mail_provider::{AddressDomain, MailProvider};
use crate::platform_text::host;
use crate::reminders::OccurrenceAlarms;
use crate::sync_problem::{
    google_connection_problem, google_sign_in_problem, microsoft_connection_problem,
    microsoft_sign_in_problem,
};
use crate::webview::InlineCidResource;

const THREAD_PAGE_SIZE: usize = 500;
const MAX_SEARCH_RESULTS: usize = 500;
/// How many older messages scrolling past the end of a list asks for.
const SCROLL_BACKFILL_MESSAGES: u32 = 200;
/// How long typing has to rest before the servers are searched.
const REMOTE_SEARCH_DELAY: std::time::Duration = std::time::Duration::from_millis(400);
const REMOTE_SEARCH_RESULTS: usize = 100;
const REMEMBERED_SEARCHES: usize = 32;
const DOWNLOAD_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);
const NOT_CONNECTED: &str = "This account isn't connected";
const NO_ANSWER: &str = "The server didn't answer in time";
const ACCOUNT_ACCENT_PALETTE: [u32; 4] = [0x3b82f6, 0x10b981, 0xf59e0b, 0x8b5cf6];
const CHATGPT_SIGN_IN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(300);
const SIGNATURE_TEMPLATES_FILE_NAME: &str = "signature_templates.json";

fn signature_templates_path(store: &PimStore) -> std::path::PathBuf {
    let blobs_root = store.blobs().root();
    blobs_root
        .parent()
        .unwrap_or(blobs_root)
        .join(SIGNATURE_TEMPLATES_FILE_NAME)
}

fn read_signature_templates(path: &std::path::Path) -> Vec<SignatureTemplate> {
    match std::fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes).unwrap_or_default(),
        Err(_) => Vec::new(),
    }
}

fn write_signature_templates(
    path: &std::path::Path,
    templates: &[SignatureTemplate],
) -> Result<(), BackendError> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|err| BackendError::Failed(err.to_string()))?;
    }
    let tmp = path.with_extension("json.tmp");
    match std::fs::remove_file(&tmp) {
        Err(err) if err.kind() != std::io::ErrorKind::NotFound => {
            return Err(BackendError::Failed(err.to_string()));
        }
        _ => {}
    }
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut opts, 0o600);
    let bytes = serde_json::to_vec_pretty(templates)
        .map_err(|err| BackendError::Failed(err.to_string()))?;
    std::io::Write::write_all(
        &mut opts
            .open(&tmp)
            .map_err(|err| BackendError::Failed(err.to_string()))?,
        &bytes,
    )
    .map_err(|err| BackendError::Failed(err.to_string()))?;
    std::fs::rename(&tmp, path).map_err(|err| BackendError::Failed(err.to_string()))
}

fn endpoints_key(account_id: AccountId) -> String {
    format!("imap_caldav_endpoints:{account_id}")
}

/// Everything needed to sign in, for both the first check and every later sync.
fn account_connection(
    email: &str,
    sender_name: Option<&str>,
    servers: AccountServers,
    password: Zeroizing<String>,
) -> AccountConnection {
    let username = servers.username.unwrap_or_else(|| email.to_string());
    let caldav = servers.caldav_url.map(|url| {
        let config = CalDavConfig::basic(url, username.clone(), password.as_str());
        let sender_name = sender_name
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .map(str::to_string);
        config.with_display_name(sender_name)
    });
    let mut imap_smtp = ImapSmtpConfig::standard(email, servers.imap_host, servers.smtp_host);
    imap_smtp.imap_port = servers.imap_port;
    imap_smtp.imap_tls = ImapTlsMode::for_port(servers.imap_port);
    imap_smtp.smtp_port = servers.smtp_port;
    imap_smtp.smtp_tls = SmtpTlsMode::for_port(servers.smtp_port);
    AccountConnection {
        imap_smtp,
        auth: ImapAuth::Login { username, password },
        caldav,
    }
}

fn live_connection_verifier(tokio_handle: tokio::runtime::Handle) -> ConnectionVerifier {
    Arc::new(move |req| {
        let sender_name = req.outbound_sender_name().map(str::to_string);
        let servers = req.servers();
        let connection = account_connection(
            req.email.trim(),
            sender_name.as_deref(),
            servers,
            Zeroizing::new(req.app_password),
        );
        let mut check = AbortOnDrop(tokio_handle.spawn(async move {
            verify_imap_smtp_caldav_connection(&connection, ProbeTimeouts::default()).await
        }));
        Box::pin(async move {
            match (&mut check.0).await {
                Ok(outcome) => outcome.map_err(AccountVerificationError::Connection),
                Err(err) => {
                    tracing::error!(error = %err, "connection check did not finish");
                    Err(AccountVerificationError::Backend(BackendError::Failed(
                        "The connection check stopped. Try again.".to_string(),
                    )))
                }
            }
        })
    })
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct RemoteSearchKey {
    account_id: Option<AccountId>,
    query: RemoteSearchQuery,
}

/// What the servers found for recent searches. Local search cannot match text that was never
/// downloaded, so these threads are remembered by the search that found them.
#[derive(Debug, Default)]
struct RemoteSearches {
    found: HashMap<RemoteSearchKey, Vec<ThreadId>>,
    running: Option<RemoteSearchKey>,
}

/// Asks DNS who hosts the mail of a domain.
pub type DomainLookup = Arc<
    dyn Fn(String) -> BoxFuture<'static, Result<Option<DetectedProvider>, DnsError>> + Send + Sync,
>;

/// An account that just signed in to Google, before anything is saved.
pub struct GoogleAccountCheck {
    pub email: String,
    pub display_name: Option<String>,
    pub scopes: GoogleOAuthScopes,
    pub token_source: Arc<dyn BearerTokenProvider>,
}

pub type GoogleAccountVerifier = Arc<
    dyn Fn(
            GoogleAccountCheck,
        ) -> BoxFuture<'static, Result<ConnectionProbeReport, ConnectionProbeError>>
        + Send
        + Sync,
>;

/// What a Google sign-in talks to, apart from the browser.
#[derive(Clone)]
pub struct GoogleServices {
    /// The OAuth client of this build or its environment, when it has one.
    pub client: Option<GoogleOAuthClientConfig>,
    pub userinfo_endpoint: String,
    pub verifier: GoogleAccountVerifier,
}

impl GoogleServices {
    /// With the OAuth client that was compiled in, whatever is set on this Mac.
    pub fn live() -> Self {
        Self::from_env(&PigeonEnv::default())
    }

    pub fn from_env(env: &PigeonEnv) -> Self {
        Self::with_client(env.google_oauth_client())
    }

    fn with_client(client: Option<GoogleOAuthClientConfig>) -> Self {
        Self {
            client,
            userinfo_endpoint: GOOGLE_OAUTH_USERINFO_ENDPOINT.to_string(),
            verifier: Arc::new(|check| Box::pin(verify_google_account(check))),
        }
    }
}

async fn verify_google_account(
    check: GoogleAccountCheck,
) -> Result<ConnectionProbeReport, ConnectionProbeError> {
    let GoogleAccountCheck {
        email,
        display_name,
        scopes,
        token_source,
    } = check;
    verify_google_oauth_account_for_services(
        &email,
        display_name,
        token_source,
        scopes.services(),
        ProbeTimeouts::default(),
    )
    .await
}

enum SavedMailConnection {
    ImapSmtp(Box<ImapSmtpConfig>, ImapAuth),
    GmailApi(Arc<dyn BearerTokenProvider>),
}

enum SavedCalendarConnection {
    CalDav(CalDavConfig),
    GoogleCalendarApi {
        token_source: Arc<dyn BearerTokenProvider>,
        display_name: Option<String>,
    },
}

pub struct MicrosoftAccountCheck {
    pub email: String,
    pub display_name: Option<String>,
    pub graph_base_url: String,
    pub scopes: MicrosoftOAuthScopes,
    pub token_source: Arc<dyn BearerTokenProvider>,
}

pub type MicrosoftAccountVerifier = Arc<
    dyn Fn(
            MicrosoftAccountCheck,
        ) -> BoxFuture<'static, Result<ConnectionProbeReport, ConnectionProbeError>>
        + Send
        + Sync,
>;

#[derive(Clone)]
pub struct MicrosoftServices {
    pub client: Option<MicrosoftOAuthClientConfig>,
    pub graph_base_url: String,
    pub verifier: MicrosoftAccountVerifier,
}

impl MicrosoftServices {
    /// With the OAuth client that was compiled in, whatever is set on this Mac.
    pub fn live() -> Self {
        Self::from_env(&PigeonEnv::default())
    }

    pub fn from_env(env: &PigeonEnv) -> Self {
        Self::with_client(env.microsoft_oauth_client())
    }

    fn with_client(client: Option<MicrosoftOAuthClientConfig>) -> Self {
        let graph_base_url = client
            .as_ref()
            .map(|cfg| cfg.graph_base_url.clone())
            .unwrap_or_else(|| MICROSOFT_GRAPH_BASE_URL.to_string());
        Self {
            client,
            graph_base_url,
            verifier: Arc::new(|check| Box::pin(verify_microsoft_account(check))),
        }
    }
}

async fn verify_microsoft_account(
    check: MicrosoftAccountCheck,
) -> Result<ConnectionProbeReport, ConnectionProbeError> {
    verify_microsoft_graph_account_for_services(
        &check.email,
        &check.graph_base_url,
        check.token_source,
        check.scopes.services(),
        ProbeTimeouts::default(),
    )
    .await
}

struct SavedAccountConnection {
    email: String,
    recent_full_body_count: usize,
    mail: Option<SavedMailConnection>,
    calendar: Option<SavedCalendarConnection>,
}

type Coordinators = Arc<RwLock<HashMap<AccountId, CoordinatorHandle>>>;

/// Writes out an attachment and remembers its file. Returns where it is.
fn keep_attachment(
    store: &PimStore,
    account_id: AccountId,
    attachment_id: AttachmentId,
    filename: &str,
    bytes: &[u8],
) -> Result<String, StoreError> {
    let file = store
        .blobs()
        .write_attachment(account_id, filename, bytes)?;
    store.record_attachment_file(attachment_id, &file.relpath)?;
    Ok(file.relpath)
}

/// Downloads the attachments that the assistant reads and that are not on this computer.
struct ServerAttachments {
    store: PimStore,
    coordinators: Coordinators,
}

#[async_trait]
impl AttachmentByteLoader for ServerAttachments {
    async fn load_attachment_bytes(
        &self,
        account_id: AccountId,
        attachment: &AttachmentMeta,
    ) -> Result<Vec<u8>, String> {
        let handle = {
            let coordinators = self.coordinators.read();
            let coordinators = coordinators.unwrap_or_else(PoisonError::into_inner);
            coordinators.get(&account_id).cloned()
        };
        let handle = handle.ok_or(NOT_CONNECTED)?;
        let filename = normalize_filename_nfc(&attachment.filename);
        let part = RemoteAttachmentRef {
            part_id: attachment.remote_part_id.clone(),
            filename: filename.clone(),
        };
        let download = handle.fetch_attachment(attachment.message_id, part);
        let bytes = tokio::time::timeout(DOWNLOAD_TIMEOUT, download)
            .await
            .map_err(|_| NO_ANSWER)?
            .map_err(|err| err.detail())?;
        // Long documents are read in pages, and each page would download the file again.
        if let Err(err) = keep_attachment(&self.store, account_id, attachment.id, &filename, &bytes)
        {
            tracing::warn!(error = %err, "could not keep a downloaded attachment");
        }
        Ok(bytes)
    }
}

/// AI stays off when its settings cannot be read, and the next choice replaces them.
fn ai_service(
    store: &PimStore,
    providers: Arc<dyn ProviderFactory>,
    coordinators: &Coordinators,
) -> PimAiService {
    let settings = store.get_ai_settings().unwrap_or_else(|err| {
        tracing::error!(error = %err, "could not read the AI settings");
        AiSettings::default()
    });
    let attachments = ServerAttachments {
        store: store.clone(),
        coordinators: Arc::clone(coordinators),
    };
    PimAiService::with_providers(store.clone(), store.vault().clone(), settings, providers)
        .with_attachment_loader(Arc::new(attachments))
}

/// Runs an AI request until it is done or the answer is dropped.
fn answer_on<T: Send + 'static>(
    runtime: &tokio::runtime::Handle,
    request: impl Future<Output = Result<T, AiError>> + Send + 'static,
) -> AiAnswer<T> {
    let mut request = AbortOnDrop(runtime.spawn(request));
    Box::pin(async move { (&mut request.0).await.unwrap_or(Err(AiError::Cancelled)) })
}

#[derive(Clone)]
pub struct SqliteMailUiBackend {
    store: PimStore,
    ai: PimAiService,
    tokio_handle: tokio::runtime::Handle,
    image_proxy: Option<RemoteImageProxy>,
    coordinators: Coordinators,
    coordinator_joins: Arc<Mutex<HashMap<AccountId, tokio::task::JoinHandle<()>>>>,
    sync_states: Arc<RwLock<HashMap<AccountId, SyncState>>>,
    last_synced_at: Arc<RwLock<HashMap<AccountId, DateTime<Utc>>>>,
    connection_verifier: ConnectionVerifier,
    domain_lookup: DomainLookup,
    /// Shared by every clone, because Settings can change the OAuth client while Pigeon runs.
    google: Arc<RwLock<GoogleServices>>,
    gmail_api_base_url: String,
    gcal_api_base_url: String,
    microsoft: Arc<RwLock<MicrosoftServices>>,
    power_focus: Arc<RwLock<PowerFocusState>>,
    coord_dirty_tx: async_channel::Sender<DirtyEvent>,
    imap_caldav_hook: Arc<RwLock<Option<ImapCalDavRegistrationHook>>>,
    sleep_wake_senders: Arc<RwLock<Vec<async_channel::Sender<()>>>>,
    display_tz_override: Option<Tz>,
    occurrences_extended_on: Arc<Mutex<Option<NaiveDate>>>,
    remote_searches: Arc<Mutex<RemoteSearches>>,
    downloads: Arc<Mutex<HashSet<MessageId>>>,
    /// The alarms in each calendar file. A file never changes, because its name is its hash.
    alarm_files: Arc<Mutex<HashMap<String, Arc<Vec<EventAlarms>>>>>,
}

impl SqliteMailUiBackend {
    pub fn new(store: PimStore, tokio_handle: tokio::runtime::Handle) -> Self {
        let mut initial_states = HashMap::new();
        if let Ok(accounts) = store.list_accounts() {
            for account in accounts {
                if should_upgrade_account_to_google_api(&store, &account)
                    && let Err(err) = store.migrate_account_to_google_api(account.id)
                {
                    tracing::warn!(
                        account_id = %account.id,
                        error = %err,
                        "failed auto-upgrading Google OAuth account to native GoogleApi"
                    );
                }
                initial_states.insert(account.id, SyncState::Idle);
            }
        }

        let sync_states = Arc::new(RwLock::new(initial_states));
        let (coord_dirty_tx, coord_dirty_rx) = async_channel::bounded::<DirtyEvent>(1024);

        let store_for_dirty = store.clone();
        let sync_states_for_dirty = Arc::clone(&sync_states);
        let last_synced_at = Arc::new(RwLock::new(HashMap::new()));
        let last_synced_at_for_dirty = Arc::clone(&last_synced_at);
        tokio_handle.spawn(async move {
            while let Ok(event) = coord_dirty_rx.recv().await {
                match &event {
                    DirtyEvent::SyncStatusChanged { account_id, state } => {
                        // A removed account's coordinator can still report once while it stops.
                        if let Ok(mut guard) = sync_states_for_dirty.write()
                            && let Some(current) = guard.get_mut(account_id)
                        {
                            *current = state.clone();
                            if *state == SyncState::Idle
                                && let Ok(mut guard) = last_synced_at_for_dirty.write()
                            {
                                guard.insert(*account_id, Utc::now());
                            }
                        }
                    }
                    DirtyEvent::SnoozesEnded { .. } => {}
                    // The store tells about what it stored itself.
                    _ => continue,
                }
                store_for_dirty.publish_dirty(event);
            }
        });

        let image_proxy = RemoteImageProxy::new(ImageProxyConfig::default()).ok();

        let harnesses = pigeon_store::AiSessionStore::for_store(&store).harnesses_dir();
        let coordinators = Coordinators::default();
        let ai = ai_service(
            &store,
            Arc::new(DefaultProviderFactory::with_harness_root(harnesses)),
            &coordinators,
        );
        let old_files = ai.clone();
        tokio_handle.spawn_blocking(move || old_files.prune_harness_files());

        Self {
            ai,
            store,
            connection_verifier: live_connection_verifier(tokio_handle.clone()),
            domain_lookup: Arc::new(|domain| {
                Box::pin(
                    async move { autodiscover_domain(&domain, DEFAULT_AUTODISCOVER_TIMEOUT).await },
                )
            }),
            google: Arc::new(RwLock::new(GoogleServices::live())),
            gmail_api_base_url: DEFAULT_GMAIL_API_BASE_URL.to_string(),
            gcal_api_base_url: DEFAULT_GCAL_API_BASE_URL.to_string(),
            microsoft: Arc::new(RwLock::new(MicrosoftServices::live())),
            tokio_handle,
            image_proxy,
            coordinators,
            coordinator_joins: Arc::new(Mutex::new(HashMap::new())),
            sync_states,
            last_synced_at,
            power_focus: Arc::new(RwLock::new(PowerFocusState::Focused)),
            coord_dirty_tx,
            imap_caldav_hook: Arc::new(RwLock::new(None)),
            sleep_wake_senders: Arc::new(RwLock::new(Vec::new())),
            display_tz_override: None,
            occurrences_extended_on: Arc::new(Mutex::new(None)),
            remote_searches: Arc::new(Mutex::new(RemoteSearches::default())),
            downloads: Arc::new(Mutex::new(HashSet::new())),
            alarm_files: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    pub fn with_display_timezone(mut self, tz: Tz) -> Self {
        self.display_tz_override = Some(tz);
        self
    }

    pub fn tokio_handle(&self) -> tokio::runtime::Handle {
        self.tokio_handle.clone()
    }

    pub fn subscribe_sleep_wake(&self) -> async_channel::Receiver<()> {
        let (tx, rx) = async_channel::bounded(4);
        if let Ok(mut guard) = self.sleep_wake_senders.write() {
            guard.push(tx);
        }
        rx
    }

    pub fn with_imap_caldav_hook(self, hook: ImapCalDavRegistrationHook) -> Self {
        if let Ok(mut guard) = self.imap_caldav_hook.write() {
            *guard = Some(hook);
        }
        self
    }

    pub fn with_connection_verifier(mut self, verifier: ConnectionVerifier) -> Self {
        self.connection_verifier = verifier;
        self
    }

    pub fn with_domain_lookup(mut self, lookup: DomainLookup) -> Self {
        self.domain_lookup = lookup;
        self
    }

    pub fn with_google_services(mut self, google: GoogleServices) -> Self {
        self.google = Arc::new(RwLock::new(google));
        self
    }

    fn google(&self) -> GoogleServices {
        let google = self.google.read();
        google.unwrap_or_else(PoisonError::into_inner).clone()
    }

    fn microsoft(&self) -> MicrosoftServices {
        let microsoft = self.microsoft.read();
        microsoft.unwrap_or_else(PoisonError::into_inner).clone()
    }

    pub fn with_google_api_endpoints(
        mut self,
        gmail_base_url: impl Into<String>,
        gcal_base_url: impl Into<String>,
    ) -> Self {
        self.gmail_api_base_url = gmail_base_url.into().trim_end_matches('/').to_string();
        self.gcal_api_base_url = gcal_base_url.into().trim_end_matches('/').to_string();
        self
    }

    pub fn with_microsoft_services(mut self, microsoft: MicrosoftServices) -> Self {
        self.microsoft = Arc::new(RwLock::new(microsoft));
        self
    }

    pub fn with_ai_providers(mut self, providers: Arc<dyn ProviderFactory>) -> Self {
        self.ai = ai_service(&self.store, providers, &self.coordinators);
        self
    }

    pub fn with_image_proxy(mut self, proxy: RemoteImageProxy) -> Self {
        self.image_proxy = Some(proxy);
        self
    }

    pub fn store(&self) -> &PimStore {
        &self.store
    }

    pub fn dirty_sender(&self) -> async_channel::Sender<DirtyEvent> {
        self.coord_dirty_tx.clone()
    }

    pub fn register_coordinator(&self, account_id: AccountId, handle: CoordinatorHandle) {
        let previous = self
            .coordinators
            .write()
            .ok()
            .and_then(|mut guard| guard.insert(account_id, handle));
        if let Some(old_handle) = previous {
            let old_join = self
                .coordinator_joins
                .lock()
                .ok()
                .and_then(|mut guard| guard.remove(&account_id));
            self.tokio_handle.spawn(async move {
                let _ = old_handle.shutdown().await;
                if let Some(join) = old_join {
                    let _ = join.await;
                }
            });
        }
        if let Ok(mut guard) = self.sync_states.write() {
            guard.entry(account_id).or_insert(SyncState::Idle);
        }
    }

    pub fn remove_coordinator(&self, account_id: AccountId) {
        if let Ok(mut guard) = self.coordinators.write() {
            guard.remove(&account_id);
        }
        if let Ok(mut guard) = self.coordinator_joins.lock() {
            guard.remove(&account_id);
        }
    }

    pub fn spawn_imap_caldav_coordinator(
        &self,
        account_id: AccountId,
        imap_config: ImapSmtpConfig,
        imap_auth: ImapAuth,
        caldav_config: Option<CalDavConfig>,
        coordinator_config: CoordinatorConfig,
    ) -> Result<CoordinatorHandle, BackendError> {
        let email = imap_config.account_email.clone();
        let recent_full_body_count = imap_config.eager_body_messages;
        let connection = self.coordinator_connection(
            account_id,
            SavedAccountConnection {
                email,
                recent_full_body_count,
                mail: Some(SavedMailConnection::ImapSmtp(
                    Box::new(imap_config),
                    imap_auth,
                )),
                calendar: caldav_config.map(SavedCalendarConnection::CalDav),
            },
        )?;
        self.spawn_coordinator_connection(account_id, connection, coordinator_config)
    }

    pub fn spawn_saved_imap_caldav_coordinator(
        &self,
        account: &Account,
        coordinator_config: CoordinatorConfig,
    ) -> Result<CoordinatorHandle, BackendError> {
        let connection = self.coordinator_connection_for_account(account)?;
        self.spawn_coordinator_connection(account.id, connection, coordinator_config)
    }

    fn spawn_coordinator_connection(
        &self,
        account_id: AccountId,
        connection: CoordinatorConnection,
        coordinator_config: CoordinatorConfig,
    ) -> Result<CoordinatorHandle, BackendError> {
        let _enter = self.tokio_handle.enter();
        let (handle, join) = AccountCoordinator::spawn_connection(
            account_id,
            connection,
            Arc::new(PimStoreMailAdapter::new(self.store.clone())),
            self.coord_dirty_tx.clone(),
            coordinator_config,
        );
        self.register_coordinator(account_id, handle.clone());
        if let Ok(mut guard) = self.coordinator_joins.lock() {
            guard.insert(account_id, join);
        }
        let power_focus = self.power_focus();
        if power_focus != PowerFocusState::Focused {
            let handle = handle.clone();
            self.tokio_handle.spawn(async move {
                let _ = handle.set_power_focus(power_focus).await;
            });
        }
        Ok(handle)
    }

    /// Shows an account that could not start as needing a sign-in, not as up to date.
    pub fn require_sign_in(&self, account_id: AccountId, reason: impl Into<String>) {
        self.set_sync_state(
            account_id,
            SyncState::AuthRequired {
                reason: reason.into(),
            },
        );
    }

    fn set_sync_state(&self, account_id: AccountId, state: SyncState) {
        if let Ok(mut guard) = self.sync_states.write() {
            guard.insert(account_id, state.clone());
        }
        self.store
            .publish_dirty(DirtyEvent::SyncStatusChanged { account_id, state });
    }

    fn coordinator_connection_for_account(
        &self,
        account: &Account,
    ) -> Result<CoordinatorConnection, BackendError> {
        if account.provider == ProviderKind::MicrosoftGraph {
            return self.microsoft_coordinator_connection(account);
        }
        let saved = self.saved_connection(account)?;
        self.coordinator_connection(account.id, saved)
    }

    fn microsoft_coordinator_connection(
        &self,
        account: &Account,
    ) -> Result<CoordinatorConnection, BackendError> {
        let Some(creds) = self.saved_microsoft_oauth(account.id)? else {
            return Err(BackendError::NotFound(
                concat!(
                    "The ",
                    host!(vault),
                    " has no saved Microsoft sign-in for this account."
                )
                .to_string(),
            ));
        };
        let mail_enabled = account.settings.mail_enabled && creds.mail_enabled;
        let calendar_enabled = creds.calendar_enabled;
        if !mail_enabled && !calendar_enabled {
            return Err(BackendError::Failed(
                "This account has neither Mail nor Calendar enabled.".to_string(),
            ));
        }
        let graph_base_url = creds
            .graph_base_url
            .clone()
            .filter(|url| !url.trim().is_empty())
            .unwrap_or_else(|| self.microsoft().graph_base_url);
        let token_source = self.microsoft_token_source_for_account(account.id, &creds)?;
        let driver = if mail_enabled {
            let mut config = MicrosoftGraphMailConfig::new(
                account.primary_email.clone(),
                Arc::clone(&token_source) as Arc<dyn BearerTokenProvider>,
            )
            .with_base_url(&graph_base_url)
            .with_recent_full_body_count(account.settings.recent_full_body_count as usize);
            if graph_base_url.trim().trim_end_matches('/') == MICROSOFT_GRAPH_BASE_URL {
                let imap_token_source: Arc<dyn BearerTokenProvider> =
                    Arc::new(token_source.imap_idle_token_source());
                config = config.with_imap_idle(
                    ImapIdleConfig::outlook(account.primary_email.clone()),
                    imap_token_source,
                );
            }
            let mail_driver = MicrosoftGraphMailDriver::new(config)
                .map_err(|err| BackendError::Failed(err.detail()))?
                .with_sleep_wake_receiver(self.subscribe_sleep_wake());
            Some(Box::new(mail_driver) as Box<dyn AccountSyncDriver>)
        } else {
            None
        };
        let calendar = if calendar_enabled {
            let store = Arc::new(PimStoreCalendarAdapter::new(self.store.clone()));
            let config = MicrosoftGraphCalendarConfig::new(
                account.primary_email.clone(),
                token_source as Arc<dyn BearerTokenProvider>,
            )
            .with_base_url(&graph_base_url)
            .with_display_name(account.outbound_sender_name().map(str::to_string));
            let cal_connector = MicrosoftGraphCalendarConnector::new(config, account.id)
                .map_err(|err| BackendError::Failed(err.detail()))?;
            Some(CoordinatorCalendar {
                connector: Box::new(cal_connector),
                store,
            })
        } else {
            None
        };
        Ok(CoordinatorConnection {
            driver,
            calendar,
            forgets_sync_cursor: false,
        })
    }

    fn coordinator_connection(
        &self,
        account_id: AccountId,
        connection: SavedAccountConnection,
    ) -> Result<CoordinatorConnection, BackendError> {
        let driver = match connection.mail {
            Some(SavedMailConnection::ImapSmtp(mut imap_smtp, auth)) => {
                imap_smtp.eager_body_messages = connection.recent_full_body_count;
                Some(Box::new(
                    ImapSmtpConnector::new(*imap_smtp, auth)
                        .with_sleep_wake_receiver(self.subscribe_sleep_wake()),
                ) as Box<dyn AccountSyncDriver>)
            }
            Some(SavedMailConnection::GmailApi(token_source)) => {
                let mut config = GmailApiConfig::default()
                    .with_base_url(&self.gmail_api_base_url)
                    .with_recent_full_body_count(connection.recent_full_body_count);
                if self.gmail_api_base_url == DEFAULT_GMAIL_API_BASE_URL {
                    config = config.with_imap_idle(ImapIdleConfig::gmail(connection.email.clone()));
                }
                let driver = GmailApiDriver::new(token_source, config)
                    .map_err(|err| BackendError::Failed(err.detail()))?
                    .with_sleep_wake_receiver(self.subscribe_sleep_wake());
                Some(Box::new(driver) as Box<dyn AccountSyncDriver>)
            }
            None => None,
        };
        let calendar = match connection.calendar {
            Some(SavedCalendarConnection::CalDav(config)) => {
                let store = Arc::new(PimStoreCalendarAdapter::new(self.store.clone()));
                let connector = CalDavConnector::new(config, account_id, connection.email)
                    .map_err(|err| BackendError::Failed(err.detail()))?
                    .with_pim_store_adapter(Arc::clone(&store));
                Some(CoordinatorCalendar {
                    connector: Box::new(connector),
                    store,
                })
            }
            Some(SavedCalendarConnection::GoogleCalendarApi {
                token_source,
                display_name,
            }) => {
                let store = Arc::new(PimStoreCalendarAdapter::new(self.store.clone()));
                let config = GoogleCalendarApiConfig::default()
                    .with_base_url(&self.gcal_api_base_url)
                    .with_display_name(display_name);
                let connector = GoogleCalendarConnector::new(
                    token_source,
                    config,
                    account_id,
                    connection.email,
                )
                .map_err(|err| BackendError::Failed(err.detail()))?;
                Some(CoordinatorCalendar {
                    connector: Box::new(connector),
                    store,
                })
            }
            None => None,
        };
        Ok(CoordinatorConnection {
            driver,
            calendar,
            forgets_sync_cursor: false,
        })
    }

    fn saved_password(
        &self,
        account_id: AccountId,
    ) -> Result<Option<Zeroizing<String>>, BackendError> {
        self.store
            .vault()
            .get_password(&imap_password_key(account_id))
            .map_err(map_store_err)
    }

    fn saved_servers(&self, account_id: AccountId) -> Result<Option<AccountServers>, BackendError> {
        get_vault_json(self.store.vault().as_ref(), &endpoints_key(account_id))
            .map_err(map_store_err)
    }

    fn saved_google_client(&self, account_id: AccountId) -> Option<GoogleOAuthClientConfig> {
        let credentials = self.store.vault().get_caldav_oauth(account_id).ok()??;
        Some(GoogleOAuthClientConfig::new(
            credentials.client_id.clone(),
            credentials.client_secret.clone(),
        ))
    }

    fn saved_microsoft_oauth(
        &self,
        account_id: AccountId,
    ) -> Result<Option<MicrosoftOAuthCredentials>, BackendError> {
        get_vault_json(
            self.store.vault().as_ref(),
            &microsoft_oauth_key(account_id),
        )
        .map_err(map_store_err)
    }

    fn save_microsoft_oauth(
        &self,
        account_id: AccountId,
        credentials: &MicrosoftOAuthCredentials,
    ) -> Result<(), BackendError> {
        set_vault_json(
            self.store.vault().as_ref(),
            &microsoft_oauth_key(account_id),
            credentials,
        )
        .map_err(map_store_err)
    }

    fn saved_microsoft_client(&self, account_id: AccountId) -> Option<MicrosoftOAuthClientConfig> {
        let credentials = self.saved_microsoft_oauth(account_id).ok()??;
        Some(credentials.client_config())
    }

    fn microsoft_token_source_for_account(
        &self,
        account_id: AccountId,
        creds: &MicrosoftOAuthCredentials,
    ) -> Result<Arc<MicrosoftOAuthTokenSource>, BackendError> {
        let client_config = creds.client_config();
        let scopes = MicrosoftOAuthScopes::from_services(creds.services());
        let mut source = MicrosoftOAuthTokenSource::new(
            client_config,
            creds.refresh_token.as_str(),
            creds.access_token.clone(),
            creds.expires_at,
        )
        .map_err(|err| BackendError::Failed(err.detail()))?;
        if let Some(scopes) = scopes {
            source = source.with_scopes(scopes);
        }
        let vault = Arc::clone(self.store.vault());
        let key = microsoft_oauth_key(account_id);
        let fallback_creds = creds.clone();
        source = source.with_refresh_callback(Arc::new(move |updated: &MicrosoftOAuthTokens| {
            let mut next: MicrosoftOAuthCredentials = get_vault_json(vault.as_ref(), &key)
                .ok()
                .flatten()
                .unwrap_or_else(|| fallback_creds.clone());
            next.refresh_token = updated.refresh_token.to_string();
            next.access_token = Some(updated.access_token.to_string());
            next.expires_at = Some(updated.expires_at);
            if let Err(err) = set_vault_json(vault.as_ref(), &key, &next) {
                tracing::warn!(
                    account_id = %account_id,
                    error = %err,
                    "failed persisting rotated Microsoft OAuth refresh token"
                );
            }
        }));
        Ok(Arc::new(source))
    }

    fn saved_connection(&self, account: &Account) -> Result<SavedAccountConnection, BackendError> {
        let Some(servers) = self.saved_servers(account.id)? else {
            return Err(BackendError::NotFound(
                concat!(
                    "The ",
                    host!(vault),
                    " has no saved server settings for this account."
                )
                .to_string(),
            ));
        };
        let oauth_creds = self
            .store
            .vault()
            .get_caldav_oauth(account.id)
            .map_err(map_store_err)?;

        if let Some(oauth_creds) = oauth_creds {
            let client_config = GoogleOAuthClientConfig::new(
                oauth_creds.client_id.clone(),
                oauth_creds.client_secret.clone(),
            );
            let token_source: Arc<dyn BearerTokenProvider> = Arc::new(
                GoogleOAuthTokenSource::new(
                    client_config,
                    oauth_creds.refresh_token.as_str(),
                    oauth_creds.access_token.clone(),
                    oauth_creds.expires_at,
                )
                .map_err(|err| BackendError::Failed(err.detail()))?,
            );
            let sender_name = account.outbound_sender_name().map(str::to_string);
            let calendar =
                servers
                    .caldav_url
                    .as_ref()
                    .map(|_| SavedCalendarConnection::GoogleCalendarApi {
                        token_source: Arc::clone(&token_source),
                        display_name: sender_name.clone(),
                    });

            let mail = if !account.settings.mail_enabled {
                None
            } else if oauth_creds.mail_xoauth2 {
                Some(SavedMailConnection::GmailApi(token_source))
            } else {
                let Some(password) = self.saved_password(account.id)? else {
                    return Err(BackendError::NotFound(
                        concat!(
                            "The ",
                            host!(vault),
                            " has no saved password for this account."
                        )
                        .to_string(),
                    ));
                };
                let conn = account_connection(
                    &account.primary_email,
                    account.outbound_sender_name(),
                    servers,
                    password,
                );
                Some(SavedMailConnection::ImapSmtp(
                    Box::new(conn.imap_smtp),
                    conn.auth,
                ))
            };

            if mail.is_none() && calendar.is_none() {
                return Err(BackendError::Failed(
                    "This account has neither Mail nor Calendar enabled.".to_string(),
                ));
            }
            return Ok(SavedAccountConnection {
                email: account.primary_email.clone(),
                recent_full_body_count: account.settings.recent_full_body_count as usize,
                mail,
                calendar,
            });
        }

        let Some(password) = self.saved_password(account.id)? else {
            return Err(BackendError::NotFound(
                concat!(
                    "The ",
                    host!(vault),
                    " has no saved password for this account."
                )
                .to_string(),
            ));
        };
        let conn = account_connection(
            &account.primary_email,
            account.outbound_sender_name(),
            servers,
            password,
        );
        Ok(SavedAccountConnection {
            email: account.primary_email.clone(),
            recent_full_body_count: account.settings.recent_full_body_count as usize,
            mail: account
                .settings
                .mail_enabled
                .then_some(SavedMailConnection::ImapSmtp(
                    Box::new(conn.imap_smtp),
                    conn.auth,
                )),
            calendar: conn.caldav.map(SavedCalendarConnection::CalDav),
        })
    }

    /// A blank password leaves the saved one in place.
    fn save_sign_in(
        &self,
        account_id: AccountId,
        servers: &AccountServers,
        app_password: &str,
    ) -> Result<(), BackendError> {
        let vault = self.store.vault();
        if !app_password.is_empty() {
            let imap_pw = normalize_app_password(&servers.imap_host, app_password);
            let smtp_pw = normalize_app_password(&servers.smtp_host, app_password);
            vault
                .set_password(&imap_password_key(account_id), &imap_pw)
                .map_err(map_store_err)?;
            vault
                .set_password(&smtp_password_key(account_id), &smtp_pw)
                .map_err(map_store_err)?;
            vault
                .set_password(&caldav_password_key(account_id), app_password)
                .map_err(map_store_err)?;
        }
        set_vault_json(vault.as_ref(), &endpoints_key(account_id), servers).map_err(map_store_err)
    }

    pub fn flush_outbox(&self, account_id: Option<AccountId>) {
        let handles = self.coordinator_handles(account_id);
        for handle in handles {
            self.tokio_handle.spawn(async move {
                let _ = handle.flush_outbox().await;
            });
        }
    }

    pub fn power_focus(&self) -> PowerFocusState {
        self.power_focus
            .read()
            .map(|guard| *guard)
            .unwrap_or(PowerFocusState::Focused)
    }

    pub fn shutdown_coordinators(&self) {
        let handles: Vec<CoordinatorHandle> = self
            .coordinators
            .write()
            .map(|mut guard| guard.drain().map(|(_, handle)| handle).collect())
            .unwrap_or_default();
        for handle in handles {
            self.tokio_handle.spawn(async move {
                let _ = handle.shutdown().await;
            });
        }
    }

    /// Checks the account behind fresh Google tokens. An account that signs in again gets them right
    /// away. A new account is only added by [`MailUiBackend::add_google_oauth_account`].
    async fn finish_google_sign_in(
        &self,
        account_id: Option<AccountId>,
        email_hint: String,
        scopes: GoogleOAuthScopes,
        client: GoogleOAuthClientConfig,
        tokens: GoogleCalendarOAuthTokens,
    ) -> Result<GoogleCalendarOAuthOutcome, BackendError> {
        let userinfo =
            fetch_google_userinfo_from(&self.google().userinfo_endpoint, &tokens.access_token)
                .await;
        let (signed_in_as, display_name) = match userinfo {
            Ok(info) => (Some(info.email), info.display_name),
            // The tokens of someone else must never replace the sign-in of a saved account.
            Err(err) if account_id.is_some() || email_hint.is_empty() => {
                return Err(google_sign_in_error(&err));
            }
            Err(err) => {
                tracing::warn!(error = %err, "Google did not say which account signed in");
                (None, None)
            }
        };
        if let (Some(account_id), Some(signed_in_as)) = (account_id, &signed_in_as)
            && !same_google_account(signed_in_as, &email_hint)
        {
            let account = self.store.get_account(account_id).map_err(map_store_err)?;
            let is_switch = scopes.includes_mail()
                && account.is_some_and(|account| account.provider != ProviderKind::GoogleApi);
            return Err(BackendError::Failed(if is_switch {
                format!(
                    "Signed in as {signed_in_as}. Sign in with {email_hint} to switch this account."
                )
            } else {
                format!(
                    "You signed in to Google as {signed_in_as}. Choose {email_hint} in the browser."
                )
            }));
        }
        let email = match (account_id, &signed_in_as) {
            (None, Some(email)) => email.clone(),
            (Some(_), _) if !email_hint.is_empty() => email_hint.clone(),
            (_, Some(email)) => email.clone(),
            (_, None) => email_hint.clone(),
        };

        let services = scopes.services();
        let token_source: Arc<dyn BearerTokenProvider> = Arc::new(
            GoogleOAuthTokenSource::from_tokens(client.clone(), &tokens)
                .map_err(|err| google_sign_in_error(&err))?,
        );
        let report = (self.google().verifier)(GoogleAccountCheck {
            email: email.clone(),
            display_name: display_name.clone(),
            scopes,
            token_source: Arc::clone(&token_source),
        })
        .await
        .map_err(|err| {
            tracing::warn!(error = %err, "Google accepted the sign-in, but a service did not");
            google_connection_error(&err)
        })?;

        let mut display_name = display_name;
        if services.mail
            && let Ok(gmail_client) = GmailApiClient::new(
                token_source,
                GmailApiConfig::default()
                    .with_base_url(&self.gmail_api_base_url)
                    .with_http_config(GoogleHttpConfig {
                        timeout: std::time::Duration::from_secs(5),
                        max_retries: 0,
                        retry_base_delay: std::time::Duration::from_millis(50),
                    }),
            )
            && let Ok(Some(primary_send_as)) = gmail_client.primary_send_as().await
            && let Some(send_as_display) = primary_send_as
                .display_name
                .as_deref()
                .map(str::trim)
                .filter(|name| !name.is_empty())
        {
            display_name = Some(send_as_display.to_string());
        }

        let credentials = CalDavOAuthCredentials {
            client_id: client.client_id,
            client_secret: client.client_secret,
            refresh_token: tokens.refresh_token.to_string(),
            access_token: Some(tokens.access_token.to_string()),
            expires_at: Some(tokens.expires_at),
            mail_xoauth2: services.mail,
        };
        if let Some(account_id) = account_id {
            self.attach_google_sign_in(
                account_id,
                credentials.clone(),
                services,
                display_name.as_deref(),
            )?;
        }
        Ok(GoogleCalendarOAuthOutcome {
            caldav_url: if services.calendar {
                google_caldav_v2_principal_url(&email)
            } else {
                String::new()
            },
            services,
            email,
            display_name,
            mailbox_count: services.mail.then_some(report.mailbox_count),
            calendar_count: report.calendar_count.unwrap_or(0),
            credentials,
        })
    }

    /// Gives an account its new Google tokens. When they are for the mail of an account that had an
    /// app password, the account moves to the Google APIs with all of its mail, and takes
    /// `google_name` if it had no name of its own.
    fn attach_google_sign_in(
        &self,
        account_id: AccountId,
        mut credentials: CalDavOAuthCredentials,
        services: GoogleSignInServices,
        google_name: Option<&str>,
    ) -> Result<(), BackendError> {
        if services.is_empty() {
            return Err(BackendError::Failed(
                "Choose at least Mail or Calendar to connect.".to_string(),
            ));
        }
        let mut account = self
            .store
            .get_account(account_id)
            .map_err(map_store_err)?
            .ok_or_else(|| BackendError::NotFound("This account was removed.".to_string()))?;
        let vault = self.store.vault();
        let existing_oauth = vault.get_caldav_oauth(account_id).map_err(map_store_err)?;
        let mut servers = self
            .saved_servers(account_id)?
            .unwrap_or_else(gmail_servers);
        let leaves_app_password = services.mail && account.provider != ProviderKind::GoogleApi;
        let has_google_calendar =
            services.calendar || (existing_oauth.is_some() && servers.caldav_url.is_some());
        if leaves_app_password || (services.mail && servers.imap_host.is_empty()) {
            servers = gmail_servers();
        }
        if has_google_calendar {
            servers.caldav_url = Some(google_caldav_v2_principal_url(&account.primary_email));
        }

        let keep_mail_xoauth2 = existing_oauth
            .as_ref()
            .is_some_and(|existing| existing.mail_xoauth2);
        credentials.mail_xoauth2 = services.mail || keep_mail_xoauth2;

        if services.mail && !account.settings.mail_enabled {
            account.settings.mail_enabled = true;
            self.store
                .set_account_settings(account_id, &account.settings)
                .map_err(map_store_err)?;
        }

        // The next launch finishes a move that stops after this, because the tokens are for mail.
        vault
            .set_caldav_oauth(account_id, &credentials)
            .map_err(map_store_err)?;
        set_vault_json(vault.as_ref(), &endpoints_key(account_id), &servers)
            .map_err(map_store_err)?;

        if leaves_app_password {
            self.store
                .migrate_account_to_google_api(account_id)
                .map_err(map_store_err)?;
            account.provider = ProviderKind::GoogleApi;
            account.mail_capabilities = ProviderCapabilities::google_api_default();
            account.cal_capabilities = CalendarCapabilities::google_api_default();
            account.mail_sync_cursor = SyncCursor::None;

            let google_name = google_name.map(composed_name);
            if let Some(name) = google_name.filter(|name| !name.is_empty())
                && is_unnamed(&account)
            {
                self.store
                    .set_account_display_name(account_id, &name)
                    .map_err(map_store_err)?;
                account.display_name = name;
            }
            for key in [
                imap_password_key(account_id),
                smtp_password_key(account_id),
                caldav_password_key(account_id),
            ] {
                if let Err(err) = vault.delete_secret(&key) {
                    tracing::warn!(%account_id, error = %err, "could not delete an app password");
                }
            }
        }
        self.set_sync_state(account_id, SyncState::Idle);
        match self.coordinator_handles(Some(account_id)).pop() {
            Some(handle) => {
                let mut connection =
                    self.coordinator_connection(account_id, self.saved_connection(&account)?)?;
                connection.forgets_sync_cursor = leaves_app_password;
                self.tokio_handle.spawn(async move {
                    if let Err(err) = handle.reconfigure(connection).await {
                        tracing::error!(error = %err, "could not reconfigure account with Google OAuth");
                    }
                });
            }
            // An account whose saved sign-in was unusable at launch never started.
            None => {
                self.run_registration_hook(&account, &password_free_request(&account, servers))?
            }
        }
        self.store
            .publish_dirty(DirtyEvent::CollectionsChanged { account_id });
        Ok(())
    }

    async fn finish_microsoft_sign_in(
        &self,
        account_id: Option<AccountId>,
        email_hint: String,
        scopes: MicrosoftOAuthScopes,
        client: MicrosoftOAuthClientConfig,
        tokens: MicrosoftOAuthTokens,
    ) -> Result<MicrosoftOAuthOutcome, BackendError> {
        let saved_email = match account_id {
            Some(account_id) => {
                let account = self.store.get_account(account_id).map_err(map_store_err)?;
                let account = account
                    .ok_or_else(|| BackendError::NotFound("This account was removed.".into()))?;
                Some(account.primary_email)
            }
            None => None,
        };
        let graph_base_url = client.graph_base_url.clone();
        let userinfo = fetch_microsoft_userinfo_from(&graph_base_url, &tokens.access_token).await;
        let (signed_in_as, display_name) = match userinfo {
            Ok(info) => (Some(info.email), info.display_name),
            // The tokens of someone else must never replace the sign-in of a saved account.
            Err(err) if saved_email.is_some() || email_hint.is_empty() => {
                return Err(microsoft_sign_in_error(&err));
            }
            Err(err) => {
                tracing::warn!(error = %err, "Microsoft Graph /me did not return account identity");
                (None, None)
            }
        };
        if let (Some(saved_email), Some(signed_in_as)) = (&saved_email, &signed_in_as)
            && !signed_in_as.trim().eq_ignore_ascii_case(saved_email.trim())
        {
            return Err(BackendError::Failed(format!(
                "You signed in to Microsoft as {signed_in_as}. Choose {saved_email} in the browser."
            )));
        }
        let email = saved_email.or(signed_in_as).unwrap_or(email_hint);

        let services = scopes.services();
        let token_source = MicrosoftOAuthTokenSource::from_tokens(client.clone(), &tokens)
            .map_err(|err| microsoft_sign_in_error(&err))?
            .with_scopes(scopes);
        let report = (self.microsoft().verifier)(MicrosoftAccountCheck {
            email: email.clone(),
            display_name: display_name.clone(),
            graph_base_url: graph_base_url.clone(),
            scopes,
            token_source: Arc::new(token_source),
        })
        .await
        .map_err(|err| {
            tracing::warn!(error = %err, "Microsoft accepted sign-in, but a service check failed");
            BackendError::Failed(microsoft_connection_problem(&err))
        })?;

        let credentials = MicrosoftOAuthCredentials {
            client_id: client.client_id,
            client_secret: client.client_secret,
            refresh_token: tokens.refresh_token.to_string(),
            access_token: Some(tokens.access_token.to_string()),
            expires_at: Some(tokens.expires_at),
            mail_enabled: services.mail,
            calendar_enabled: services.calendar,
            token_endpoint: Some(client.token_endpoint),
            graph_base_url: Some(graph_base_url),
        };
        if let Some(account_id) = account_id {
            self.attach_microsoft_oauth_services(account_id, credentials.clone(), services)?;
        }
        Ok(MicrosoftOAuthOutcome {
            email,
            display_name,
            services,
            mailbox_count: services.mail.then_some(report.mailbox_count),
            calendar_count: report.calendar_count.unwrap_or(0),
            credentials,
        })
    }

    fn run_registration_hook(
        &self,
        account: &Account,
        req: &ImapCalDavAccountRequest,
    ) -> Result<(), BackendError> {
        match self.imap_caldav_hook.read().ok().as_deref() {
            Some(Some(hook)) => hook(account, req),
            _ => Ok(()),
        }
    }

    fn coordinator_handles(&self, account_id: Option<AccountId>) -> Vec<CoordinatorHandle> {
        let Ok(guard) = self.coordinators.read() else {
            return Vec::new();
        };
        match account_id {
            Some(id) => guard.get(&id).cloned().into_iter().collect(),
            None => guard.values().cloned().collect(),
        }
    }

    fn store_draft(&self, draft: ComposerDraftPayload) -> Result<DraftSavedReceipt, BackendError> {
        let account = self
            .store
            .get_account(draft.account_id)
            .map_err(map_store_err)?
            .ok_or_else(|| BackendError::NotFound(draft.account_id.to_string()))?;
        if !account.settings.mail_enabled {
            return Err(BackendError::Failed(
                "Mail isn't connected for this account.".to_string(),
            ));
        }
        let now = Utc::now();
        let compiled = compile_markdown_to_mime(&draft.compose_request(&account, now))
            .map_err(|e| BackendError::Failed(e.to_string()))?;
        let superseded = match draft.draft_message_id {
            Some(id) => self.store.raw_eml_relpath(id).map_err(map_store_err)?,
            None => None,
        };

        let blob = self
            .store
            .blobs()
            .write_raw_eml(account.id, &compiled.raw_rfc5322)
            .map_err(map_store_err)?;

        let snippet: String = draft.markdown_body.chars().take(160).collect();
        let saved = self
            .store
            .save_draft(DraftSaveRequest {
                account_id: account.id,
                draft_message_id: draft.draft_message_id,
                thread_id: draft.thread_id,
                remote_draft_id: None,
                from: account.outbound_email_address(),
                to: draft.to,
                cc: draft.cc,
                bcc: draft.bcc,
                subject: draft.subject,
                snippet,
                raw_eml_relpath: blob.relpath.clone(),
                now,
            })
            .map_err(map_store_err)?;
        self.list_composed_attachments(saved.draft_message_id, &draft.attachments);

        if let Some(superseded) = superseded.filter(|relpath| *relpath != blob.relpath)
            && let Err(err) = self.store.delete_unreferenced_raw_eml(&superseded)
        {
            tracing::warn!(error = %err, "failed deleting the previous version of a draft");
        }
        Ok(DraftSavedReceipt {
            draft_message_id: saved.draft_message_id,
            thread_id: saved.thread_id,
        })
    }

    /// The message itself is already stored, so a failure here only costs the attachment list.
    fn list_composed_attachments(&self, message_id: MessageId, files: &[OutgoingAttachment]) {
        let attachments = files
            .iter()
            .map(|file| AttachmentMeta {
                id: AttachmentId::new_v7(),
                message_id,
                thread_id: ThreadId::new_v7(),
                remote_part_id: String::new(),
                filename: normalize_filename_nfc(&file.filename),
                mime_type: file.mime_type.clone(),
                byte_size: file.bytes.len() as u64,
                content_id: None,
                is_inline: false,
                is_calendar_invite: false,
                sha256_hex: None,
                local_cache_relpath: None,
            })
            .collect();
        if let Err(err) = self
            .store
            .replace_message_attachments(message_id, attachments)
        {
            tracing::warn!(error = %err, "failed listing the attachments of a composed message");
        }
    }

    fn list_scope(
        &self,
        scope: MailboxScope,
        inbox_filter: InboxFilterMode,
        limit: usize,
        cursor: Option<&ThreadPageCursor>,
    ) -> ThreadListPage {
        let list_inbox = |account_id, filter_mode| {
            self.store.list_threads(&StoreThreadListQuery {
                account_id,
                filter_mode,
                limit,
                cursor: cursor.cloned(),
            })
        };
        let list_folder = |folder| self.store.list_folder_threads(folder, None, limit, cursor);
        match scope {
            MailboxScope::UnifiedInbox => list_inbox(None, inbox_filter),
            MailboxScope::AccountInbox(account_id) => list_inbox(Some(account_id), inbox_filter),
            MailboxScope::UnifiedDone => list_inbox(None, InboxFilterMode::DoneOnly),
            MailboxScope::UnifiedSnoozed => list_folder(FolderScope::Snoozed),
            MailboxScope::UnifiedSent => list_folder(FolderScope::Role(SystemRole::Sent)),
            MailboxScope::UnifiedDrafts => list_folder(FolderScope::Role(SystemRole::Drafts)),
            MailboxScope::UnifiedSpam => list_folder(FolderScope::Role(SystemRole::Spam)),
            MailboxScope::UnifiedTrash => list_folder(FolderScope::Trash),
            MailboxScope::AccountCollection(_, collection_id) => {
                list_folder(FolderScope::Collection(collection_id))
            }
        }
        .unwrap_or_else(|err| {
            tracing::error!(error = %err, "could not list threads");
            ThreadListPage {
                items: Vec::new(),
                next_cursor: None,
            }
        })
    }

    /// Asks the servers for older mail of the folders behind `scope`.
    fn request_older_mail(&self, scope: MailboxScope) {
        let role = match scope {
            MailboxScope::UnifiedInbox | MailboxScope::AccountInbox(_) => Some(SystemRole::Inbox),
            MailboxScope::UnifiedDone => Some(SystemRole::Archive),
            MailboxScope::UnifiedSent => Some(SystemRole::Sent),
            MailboxScope::UnifiedDrafts => Some(SystemRole::Drafts),
            MailboxScope::UnifiedSpam => Some(SystemRole::Spam),
            MailboxScope::UnifiedTrash => Some(SystemRole::Trash),
            MailboxScope::AccountCollection(..) => None,
            MailboxScope::UnifiedSnoozed => return,
        };
        let is_in_scope = |folder: &Collection| match scope {
            MailboxScope::AccountInbox(account_id) if account_id != folder.account_id => false,
            MailboxScope::AccountCollection(_, collection_id) => folder.id == collection_id,
            _ => folder.system_role == role,
        };
        for account in self.accounts() {
            let Some(handle) = self.coordinator_handles(Some(account.id)).pop() else {
                continue;
            };
            match &account.mail_sync_cursor {
                SyncCursor::Imap { folders } => {
                    let folder = self
                        .store
                        .list_collections(account.id)
                        .unwrap_or_default()
                        .into_iter()
                        .find(is_in_scope)
                        .filter(|folder| {
                            folders
                                .get(&folder.remote_id)
                                .and_then(|cursor| cursor.min_synced_uid)
                                .is_some_and(|uid| uid > 1)
                        });
                    let Some(folder) = folder else {
                        continue;
                    };
                    self.tokio_handle.spawn(async move {
                        let request = BackfillRequest {
                            collection_remote_id: Some(folder.remote_id),
                            since: None,
                            max_messages: SCROLL_BACKFILL_MESSAGES,
                            page_token: None,
                        };
                        let _ = handle.request_backfill(request).await;
                    });
                }
                SyncCursor::Gmail {
                    backfill_page_token: Some(page_token),
                    ..
                } => {
                    let page_token = page_token.clone();
                    self.tokio_handle.spawn(async move {
                        let request = BackfillRequest {
                            collection_remote_id: Some("All Mail".to_string()),
                            since: None,
                            max_messages: SCROLL_BACKFILL_MESSAGES,
                            page_token: Some(page_token),
                        };
                        let _ = handle.request_backfill(request).await;
                    });
                }
                SyncCursor::None | SyncCursor::Gmail { .. } | SyncCursor::MicrosoftGraph { .. } => {
                }
            }
        }
    }

    fn search_query(&self, query: &ThreadListQuery) -> ParsedSearchQuery {
        let mut parsed = parse_search_query(query.free_text.trim());
        for chip in &query.search_chips {
            match chip {
                SearchChip::From(sender) => parsed.from.push(sender.to_ascii_lowercase()),
                SearchChip::IsDone => parsed.is_done = Some(true),
                SearchChip::IsUnread => parsed.is_unread = Some(true),
                SearchChip::HasAttachment => parsed.has_attachment = Some(true),
                SearchChip::HasInvite => parsed.has_invite = Some(true),
            }
        }
        match query.scope {
            MailboxScope::AccountInbox(aid) | MailboxScope::AccountCollection(aid, _) => {
                parsed.account_id = Some(aid);
            }
            MailboxScope::UnifiedDone => parsed.is_done = Some(true),
            MailboxScope::UnifiedSnoozed => parsed.is_snoozed = Some(true),
            MailboxScope::UnifiedSent => parsed.folders.push(SearchFolder::Sent),
            MailboxScope::UnifiedDrafts => parsed.folders.push(SearchFolder::Drafts),
            MailboxScope::UnifiedSpam => parsed.folders.push(SearchFolder::Spam),
            MailboxScope::UnifiedTrash => {
                parsed.folders.push(SearchFolder::Trash);
                parsed.includes_trash = true;
            }
            MailboxScope::UnifiedInbox => {}
        }
        parsed
    }

    fn search_threads(&self, query: &ThreadListQuery) -> Vec<ThreadSummary> {
        let parsed = self.search_query(query);
        let mut results = self
            .store
            .search_threads(&parsed, MAX_SEARCH_RESULTS)
            .unwrap_or_default();
        let known: HashSet<ThreadId> = results.iter().map(|thread| thread.id).collect();
        results.extend(
            self.remote_matches(&parsed)
                .into_iter()
                .filter(|thread| !known.contains(&thread.id)),
        );

        results.retain(|thread| parsed.includes_trash || !thread.in_trash_only);
        if let MailboxScope::AccountCollection(_, collection_id) = query.scope {
            let in_folder: HashSet<ThreadId> = self
                .store
                .list_folder_threads(
                    FolderScope::Collection(collection_id),
                    None,
                    usize::MAX,
                    None,
                )
                .map(|page| page.items.into_iter().map(|thread| thread.id).collect())
                .unwrap_or_default();
            results.retain(|thread| in_folder.contains(&thread.id));
        }
        results
    }

    /// What the servers found for a search. The first time, this starts the search, and the
    /// threads show up as changed when it is done.
    fn remote_matches(&self, parsed: &ParsedSearchQuery) -> Vec<ThreadSummary> {
        let query = RemoteSearchQuery {
            from: parsed.from.clone(),
            to: parsed.to.clone(),
            text: parsed.free_text_terms.clone(),
            is_unread: parsed.is_unread,
            is_starred: parsed.is_starred,
        };
        if query.from.is_empty() && query.to.is_empty() && query.text.is_empty() {
            return Vec::new();
        }
        let key = RemoteSearchKey {
            account_id: parsed.account_id,
            query,
        };
        let found = {
            let Ok(mut searches) = self.remote_searches.lock() else {
                return Vec::new();
            };
            match searches.found.get(&key) {
                Some(found) => found.clone(),
                None => {
                    if searches.running.as_ref() != Some(&key) {
                        searches.running = Some(key.clone());
                        self.start_remote_search(key);
                    }
                    return Vec::new();
                }
            }
        };
        self.store
            .matching_all_but_text(parsed, &found)
            .unwrap_or_else(|err| {
                tracing::warn!(error = %err, "could not check what the servers found");
                Vec::new()
            })
    }

    fn start_remote_search(&self, key: RemoteSearchKey) {
        let accounts: Vec<(AccountId, CoordinatorHandle)> = self
            .accounts()
            .into_iter()
            .filter(|account| key.account_id.is_none_or(|id| id == account.id))
            .filter(|account| {
                self.store
                    .has_unsearchable_mail(account.id)
                    .unwrap_or(false)
            })
            .filter_map(|account| {
                let handle = self.coordinator_handles(Some(account.id)).pop()?;
                Some((account.id, handle))
            })
            .collect();
        let searches = Arc::clone(&self.remote_searches);
        let store = self.store.clone();
        self.tokio_handle.spawn(async move {
            tokio::time::sleep(REMOTE_SEARCH_DELAY).await;
            let is_current = searches
                .lock()
                .is_ok_and(|searches| searches.running.as_ref() == Some(&key));
            if !is_current {
                return;
            }
            let answers = futures::future::join_all(accounts.iter().map(|(_, handle)| {
                handle.search_remote_threads(key.query.clone(), REMOTE_SEARCH_RESULTS)
            }))
            .await;

            let mut found = Vec::new();
            let mut is_complete = true;
            let mut changed = Vec::new();
            for ((account_id, _), answer) in accounts.iter().zip(answers) {
                match answer {
                    Ok(thread_ids) if !thread_ids.is_empty() => {
                        found.extend(thread_ids.iter().copied());
                        changed.push(DirtyEvent::ThreadsChanged {
                            account_id: *account_id,
                            thread_ids,
                        });
                    }
                    Ok(_) => {}
                    Err(err) => {
                        tracing::warn!(%account_id, error = %err, "could not search the server");
                        is_complete = false;
                    }
                }
            }
            if let Ok(mut searches) = searches.lock() {
                if searches.running.as_ref() == Some(&key) {
                    searches.running = None;
                }
                if is_complete || !found.is_empty() {
                    if searches.found.len() >= REMEMBERED_SEARCHES {
                        searches.found.clear();
                    }
                    searches.found.insert(key, found);
                }
            }
            for event in changed {
                store.publish_dirty(event);
            }
        });
    }

    /// A thread as it is on this Mac. What is missing of it is downloaded in the background.
    fn stored_thread(&self, thread_id: ThreadId) -> Option<pigeon_store::ThreadDetail> {
        let stored = self.store.get_thread_detail(thread_id).ok().flatten()?;
        let invite_message_ids: HashSet<MessageId> = stored
            .invite_links
            .iter()
            .map(|link| link.message_id)
            .collect();
        let calendar_attachment_messages: HashSet<MessageId> = stored
            .attachments
            .iter()
            .filter(|att| att.is_calendar_invite)
            .map(|att| att.message_id)
            .collect();
        for message in &stored.messages {
            if message.body_cache_state != BodyCacheState::BodyCached {
                self.download_in_background(message.account_id, message.id);
            } else if !message.is_draft
                && !invite_message_ids.contains(&message.id)
                && calendar_attachment_messages.contains(&message.id)
            {
                self.rehydrate_in_background(message.account_id, message.id);
            }
        }
        Some(stored)
    }

    fn download_in_background(&self, account_id: AccountId, message_id: MessageId) {
        self.hydrate_in_background(account_id, message_id, false);
    }

    fn rehydrate_in_background(&self, account_id: AccountId, message_id: MessageId) {
        self.hydrate_in_background(account_id, message_id, true);
    }

    fn hydrate_in_background(&self, account_id: AccountId, message_id: MessageId, force: bool) {
        let Some(handle) = self.coordinator_handles(Some(account_id)).pop() else {
            return;
        };
        let is_new = self
            .downloads
            .lock()
            .is_ok_and(|mut downloads| downloads.insert(message_id));
        if !is_new {
            return;
        }
        let downloads = Arc::clone(&self.downloads);
        self.tokio_handle.spawn(async move {
            let result = if force {
                handle.rehydrate_message(message_id).await
            } else {
                handle.hydrate_message(message_id).await
            };
            if let Err(err) = result {
                tracing::warn!(%message_id, force, error = %err, "could not download a message");
            }
            if let Ok(mut downloads) = downloads.lock() {
                downloads.remove(&message_id);
            }
        });
    }

    /// Runs a request on the account's connection and waits for it. Not for the main thread,
    /// unless what it asks for is usually on this Mac.
    fn ask_server<T, F>(
        &self,
        account_id: AccountId,
        request: impl FnOnce(CoordinatorHandle) -> F,
    ) -> Result<T, BackendError>
    where
        T: Send + 'static,
        F: Future<Output = Result<T, ConnectorError>> + Send + 'static,
    {
        let handle = self
            .coordinator_handles(Some(account_id))
            .pop()
            .ok_or_else(|| BackendError::Failed(NOT_CONNECTED.to_string()))?;
        let request = request(handle);
        let (answer_tx, answer_rx) = std::sync::mpsc::channel();
        self.tokio_handle.spawn(async move {
            let _ = answer_tx.send(request.await);
        });
        answer_rx
            .recv_timeout(DOWNLOAD_TIMEOUT)
            .map_err(|_| BackendError::Failed(NO_ANSWER.to_string()))?
            .map_err(|err| BackendError::Failed(err.detail()))
    }

    fn account_of(&self, message_id: MessageId) -> Result<AccountId, BackendError> {
        let thread_id = self
            .store
            .get_message_thread_id(message_id)
            .map_err(map_store_err)?
            .ok_or_else(|| BackendError::NotFound(message_id.to_string()))?;
        Ok(self.load_thread_or_not_found(thread_id)?.account_id)
    }

    fn collection_with_role(&self, account_id: AccountId, role: SystemRole) -> Option<Collection> {
        self.store
            .list_collections(account_id)
            .unwrap_or_default()
            .into_iter()
            .find(|folder| folder.system_role == Some(role))
    }

    /// The folder an undo puts a thread back in.
    fn home_of(&self, thread: &ThreadSummary) -> Result<CollectionId, BackendError> {
        let home = self
            .store
            .home_collection(thread.id)
            .map_err(map_store_err)?;
        let inbox = || self.collection_with_role(thread.account_id, SystemRole::Inbox);
        home.or_else(|| inbox().map(|inbox| inbox.id))
            .ok_or_else(|| BackendError::NotFound("This account has no inbox".to_string()))
    }

    /// Undoes a change that has not been sent. Returns `false` when it takes another change.
    fn take_back(&self, receipt: &UndoReceipt) -> Result<bool, BackendError> {
        self.store
            .cancel_waiting_mutation(receipt.mutation_id)
            .map_err(map_store_err)
    }

    fn empty_system_folder(
        &self,
        role: SystemRole,
        account_id: Option<AccountId>,
    ) -> Result<usize, BackendError> {
        let mut emptied = 0;
        for account in self.accounts() {
            if account_id.is_some_and(|id| id != account.id) {
                continue;
            }
            let Some(folder) = self.collection_with_role(account.id, role) else {
                continue;
            };
            emptied += self
                .store
                .empty_collection(account.id, folder.id)
                .map_err(map_store_err)?;
            self.flush_outbox(Some(account.id));
        }
        Ok(emptied)
    }

    fn load_thread_or_not_found(&self, thread_id: ThreadId) -> Result<ThreadSummary, BackendError> {
        self.store
            .get_thread_summary(thread_id)
            .map_err(map_store_err)?
            .ok_or_else(|| BackendError::NotFound(thread_id.to_string()))
    }
}

struct StoredAttachment {
    filename: String,
    mime_type: String,
    local_cache_relpath: Option<String>,
    account_id: String,
    raw_eml_relpath: Option<String>,
    part_id: String,
    message_id: String,
}

/// The rows behind one stored occurrence.
struct OccurrenceSource {
    event: CalendarEvent,
    attendees: Vec<EventAttendee>,
    master: Option<CalendarEvent>,
}

impl SqliteMailUiBackend {
    /// The alarms in the calendar file of an event. An occurrence that was changed here and is not
    /// in the file yet has the alarms of its series.
    fn event_alarms(&self, event_id: EventId) -> Vec<AlarmTrigger> {
        let Some(event) = self.store.get_calendar_event(event_id).ok().flatten() else {
            return Vec::new();
        };
        let Some(relpath) = &event.raw_ics_relpath else {
            return Vec::new();
        };
        let known = self
            .alarm_files
            .lock()
            .ok()
            .and_then(|files| files.get(relpath).cloned());
        let read = || {
            let raw_ics = self.store.blobs().read_ics(relpath, None);
            let alarms = raw_ics
                .map_err(|err| err.to_string())
                .and_then(|raw_ics| read_event_alarms(&raw_ics).map_err(|err| err.to_string()));
            let file = match alarms {
                Ok(alarms) => Arc::new(alarms),
                Err(err) => {
                    tracing::warn!(error = %err, "could not read the alarms of an event");
                    return None;
                }
            };
            if let Ok(mut files) = self.alarm_files.lock() {
                files.insert(relpath.clone(), Arc::clone(&file));
            }
            Some(file)
        };
        let Some(file) = known.or_else(read) else {
            return Vec::new();
        };
        let find = |recurrence_id_utc| {
            file.iter().find(|alarms| {
                alarms.uid == event.ical_uid && alarms.recurrence_id_utc == recurrence_id_utc
            })
        };
        find(event.recurrence_id_utc)
            .or_else(|| find(None))
            .map(|alarms| alarms.triggers.clone())
            .unwrap_or_default()
    }

    fn occurrence_source(&self, occurrence: &CalendarOccurrence) -> Option<OccurrenceSource> {
        let event = self
            .store
            .get_calendar_event(occurrence.event_id)
            .ok()
            .flatten()?;
        let attendees = self.store.get_event_attendees(event.id).unwrap_or_default();
        let master = if event.recurrence_id_utc.is_none() {
            Some(event.clone())
        } else {
            self.store
                .list_calendar_events_for_uid_in_calendar(event.calendar_id, &event.ical_uid)
                .unwrap_or_default()
                .into_iter()
                .find(|other| other.recurrence_id_utc.is_none())
        };
        Some(OccurrenceSource {
            event,
            attendees,
            master,
        })
    }

    fn expand_occurrences<'a>(
        &self,
        calendar_ids: impl Iterator<Item = &'a CalendarId>,
        window_start: DateTime<Utc>,
        window_end: DateTime<Utc>,
        tz: Tz,
    ) -> Vec<CalendarOccurrence> {
        let events: Vec<CalendarEvent> = calendar_ids
            .flat_map(|id| self.store.list_calendar_events(*id).unwrap_or_default())
            .collect();
        expand_events_in_window(&events, window_start, window_end, tz).unwrap_or_default()
    }

    /// Stored occurrences reach about a year ahead of the sync that wrote them.
    fn extend_occurrences_daily(&self, tz: Tz) {
        let today = Utc::now().date_naive();
        let is_due = self
            .occurrences_extended_on
            .lock()
            .map(|mut extended_on| extended_on.replace(today) != Some(today))
            .unwrap_or(false);
        if !is_due {
            return;
        }
        let store = self.store.clone();
        self.tokio_handle.spawn_blocking(move || {
            if let Err(err) = store.extend_occurrences(stored_occurrence_window(tz)) {
                tracing::warn!(error = %err, "failed extending calendar occurrences");
            }
        });
    }
}

impl MailUiBackend for SqliteMailUiBackend {
    fn accounts(&self) -> Vec<Account> {
        self.store.list_accounts().unwrap_or_default()
    }

    fn collections(&self, account_id: Option<AccountId>) -> Vec<Collection> {
        match account_id {
            Some(aid) => {
                if !self
                    .store
                    .get_account(aid)
                    .ok()
                    .flatten()
                    .is_some_and(|account| account.settings.mail_enabled)
                {
                    return Vec::new();
                }
                self.store.list_collections(aid).unwrap_or_default()
            }
            None => {
                let mut all = Vec::new();
                for account in self.accounts() {
                    if !account.settings.mail_enabled {
                        continue;
                    }
                    if let Ok(cols) = self.store.list_collections(account.id) {
                        all.extend(cols);
                    }
                }
                all
            }
        }
    }

    fn folder_counts(&self) -> MailboxFolderCounts {
        self.store.count_mailbox_folders().unwrap_or_default()
    }

    fn image_proxy(&self) -> Option<RemoteImageProxy> {
        self.image_proxy.clone()
    }

    fn load_message_cid_resources(
        &self,
        message_id: MessageId,
    ) -> HashMap<String, InlineCidResource> {
        let mut map = HashMap::new();
        let Some(thread_id) = self.store.get_message_thread_id(message_id).ok().flatten() else {
            return map;
        };

        if let Ok(Some(detail)) = self.store.get_thread_detail(thread_id) {
            let mut deferred_inline = Vec::new();
            for att in &detail.attachments {
                if att.message_id != message_id {
                    continue;
                }
                let Some(cid) = att.content_id.as_deref() else {
                    continue;
                };
                let key = cid
                    .trim()
                    .trim_matches(|c| c == '<' || c == '>')
                    .to_ascii_lowercase();
                if key.is_empty() {
                    continue;
                }
                if let Some(relpath) = att.local_cache_relpath.as_deref()
                    && let Ok(bytes) = self.store.blobs().read_attachment(relpath, None)
                {
                    map.insert(
                        key,
                        InlineCidResource {
                            mime_type: att.mime_type.clone(),
                            bytes,
                        },
                    );
                } else if att.is_inline || att.mime_type.to_ascii_lowercase().starts_with("image/")
                {
                    deferred_inline.push((att.id, key, att.mime_type.clone()));
                }
            }

            if let Some(msg) = detail.messages.iter().find(|m| m.id == message_id)
                && let Some(raw_relpath) = &msg.raw_eml_relpath
                && let Ok(raw) = self.store.blobs().read_raw_eml(raw_relpath, None)
                && let Ok(parsed) = parse_mime_message(&raw)
            {
                for (cid, res) in parsed.cid_map {
                    map.entry(cid.to_ascii_lowercase())
                        .or_insert_with(|| InlineCidResource {
                            mime_type: res.mime_type,
                            bytes: res.bytes,
                        });
                }
            }

            for (att_id, key, mime_type) in deferred_inline {
                if map.contains_key(&key) {
                    continue;
                }
                match self.stage_attachment_for_preview(att_id) {
                    Ok(staged) => {
                        if let Ok(bytes) = std::fs::read(&staged.local_path) {
                            map.insert(key, InlineCidResource { mime_type, bytes });
                        }
                    }
                    Err(err) => {
                        tracing::debug!(
                            attachment_id = %att_id,
                            error = %err,
                            "deferred inline cid fetch failed"
                        );
                    }
                }
            }
        }
        map
    }

    fn load_original_html(&self, message_id: MessageId) -> Option<String> {
        let relpath = self.store.raw_eml_relpath(message_id).ok().flatten()?;
        let raw = self.store.blobs().read_raw_eml(&relpath, None).ok()?;
        parse_mime_message(&raw).ok()?.text_html
    }

    fn calendars(&self) -> Vec<Calendar> {
        self.store.list_calendars(None).unwrap_or_default()
    }

    fn set_calendar_visible(
        &self,
        calendar_id: CalendarId,
        visible: bool,
    ) -> Result<(), BackendError> {
        self.store
            .set_calendar_visible(calendar_id, visible)
            .map_err(map_store_err)
    }

    fn list_calendar_occurrences(
        &self,
        window_start: DateTime<Utc>,
        window_end: DateTime<Utc>,
        visible_only: bool,
    ) -> Vec<CalendarEventCardVm> {
        let tz = self.display_timezone();
        self.extend_occurrences_daily(tz);
        let calendars: HashMap<CalendarId, Calendar> = self
            .store
            .list_calendars(None)
            .unwrap_or_default()
            .into_iter()
            .filter(|calendar| calendar.is_visible || !visible_only)
            .map(|calendar| (calendar.id, calendar))
            .collect();
        let occurrences = if is_stored(window_start, window_end, tz) {
            self.store
                .list_calendar_occurrences(&CalendarRangeQuery {
                    window_start,
                    window_end,
                    visible_only,
                })
                .unwrap_or_default()
        } else {
            self.expand_occurrences(calendars.keys(), window_start, window_end, tz)
        };

        let mut events: HashMap<EventId, Option<OccurrenceSource>> = HashMap::new();
        occurrences
            .into_iter()
            .filter_map(|occurrence| {
                let source = events
                    .entry(occurrence.event_id)
                    .or_insert_with(|| self.occurrence_source(&occurrence))
                    .as_ref()?;
                let calendar = calendars.get(&occurrence.calendar_id);
                Some(occurrence_card(
                    occurrence,
                    &source.event,
                    source.attendees.clone(),
                    source.master.as_ref(),
                    calendar,
                    tz,
                ))
            })
            .collect()
    }

    fn list_occurrence_alarms(
        &self,
        window_start: DateTime<Utc>,
        window_end: DateTime<Utc>,
    ) -> Vec<OccurrenceAlarms> {
        let mut alarms_of: HashMap<EventId, Vec<AlarmTrigger>> = HashMap::new();
        self.list_calendar_occurrences(window_start, window_end, true)
            .into_iter()
            .map(|event| {
                let alarms = alarms_of
                    .entry(event.event_id)
                    .or_insert_with(|| self.event_alarms(event.event_id))
                    .clone();
                OccurrenceAlarms { event, alarms }
            })
            .collect()
    }

    fn find_calendar_conflicts(
        &self,
        window_start: DateTime<Utc>,
        window_end: DateTime<Utc>,
        exclude_ical_uid: Option<&str>,
    ) -> Vec<CalendarConflictVm> {
        self.store
            .find_calendar_conflicts(&ConflictQuery {
                window_start,
                window_end,
                exclude_ical_uid: exclude_ical_uid.map(ToString::to_string),
                exclude_declined: true,
                visible_only: true,
            })
            .unwrap_or_default()
            .into_iter()
            .map(|hit| CalendarConflictVm {
                event_id: hit.occurrence.event_id,
                calendar_id: hit.occurrence.calendar_id,
                account_id: hit.occurrence.account_id,
                ical_uid: hit.occurrence.ical_uid,
                summary: hit.summary,
                start_utc: hit.occurrence.occurrence_start,
                end_utc: hit.occurrence.occurrence_end,
                calendar_color_hex: hit.calendar_color_hex,
                location: hit.location,
                conference_url: hit.conference_url,
            })
            .collect()
    }

    fn upsert_calendar_event(
        &self,
        req: CalendarEventUpsertRequest,
    ) -> Result<CalendarUndoReceipt, BackendError> {
        let tz = self.display_timezone();
        let window = stored_occurrence_window(tz);
        let now = Utc::now();
        let account = self
            .store
            .get_account(req.account_id)
            .map_err(map_store_err)?
            .ok_or_else(|| BackendError::NotFound(req.account_id.to_string()))?;
        let self_address = account.outbound_email_address();
        let draft = event_draft(&req, tz, self_address);
        let target = |ical_uid: String| CalendarSeriesKey {
            account_id: req.account_id,
            calendar_id: req.calendar_id,
            ical_uid,
        };

        let changes = match &req.existing {
            None => {
                let ids = NewEventIds {
                    event_id: EventId::new_v7(),
                    calendar_id: req.calendar_id,
                    account_id: req.account_id,
                };
                let created = EventSeries::new_event(ids, &draft, now).map_err(rejected)?;
                let ical_uid = created
                    .members()
                    .next()
                    .map(|member| member.event.ical_uid.clone())
                    .ok_or_else(|| rejected(SeriesError::EventNotFound))?;
                self.store
                    .change_calendar_series(target(ical_uid), window, move |_| Ok(created))
                    .map(|receipt| vec![receipt])
            }
            Some(existing) if existing.calendar_id == req.calendar_id => {
                let (recurrence_id, scope) = (existing.recurrence_id_utc, req.scope);
                self.store
                    .change_calendar_series(existing.series_key(), window, move |series| {
                        edit_in_scope(series, recurrence_id, scope, &draft, now)
                    })
                    .map(|receipt| vec![receipt])
            }
            Some(existing) => {
                let (recurrence_id, scope) = (existing.recurrence_id_utc, req.scope);
                self.store.move_calendar_series(
                    existing.series_key(),
                    target(existing.ical_uid.clone()),
                    window,
                    move |series| edit_in_scope(series, recurrence_id, scope, &draft, now),
                )
            }
        }
        .map_err(map_store_err)?;
        for change in &changes {
            self.flush_outbox(Some(change.key.account_id));
        }
        Ok(CalendarUndoReceipt { changes })
    }

    fn delete_calendar_event(
        &self,
        event: &CalendarEventRef,
        scope: RecurrenceScope,
    ) -> Result<CalendarUndoReceipt, BackendError> {
        let window = stored_occurrence_window(self.display_timezone());
        let recurrence_id = event.recurrence_id_utc;
        let change = self
            .store
            .change_calendar_series(event.series_key(), window, move |series| {
                delete_in_scope(series, recurrence_id, scope, Utc::now())
            })
            .map_err(map_store_err)?;
        self.flush_outbox(Some(event.account_id));
        Ok(CalendarUndoReceipt {
            changes: vec![change],
        })
    }

    fn change_following_events(
        &self,
        req: CalendarEventUpsertRequest,
    ) -> Result<CalendarUndoReceipt, BackendError> {
        let tz = self.display_timezone();
        let window = stored_occurrence_window(tz);
        let (existing, recurrence_id) = occurrence_in(&req)?;
        let old_key = existing.series_key();
        let series = self
            .store
            .calendar_series(old_key.calendar_id, &old_key.ical_uid)
            .map_err(map_store_err)?;
        if starts_with(&series, recurrence_id) {
            return self.upsert_calendar_event(CalendarEventUpsertRequest {
                scope: RecurrenceScope::EntireSeries,
                ..req
            });
        }
        let account = self
            .store
            .get_account(req.account_id)
            .map_err(map_store_err)?
            .ok_or_else(|| BackendError::NotFound(req.account_id.to_string()))?;
        let draft = event_draft(&req, tz, account.outbound_email_address());
        let target = (req.account_id, req.calendar_id);
        let SplitSeries { earlier, later } =
            split_series(series, recurrence_id, target, &draft, Utc::now()).map_err(rejected)?;
        let ical_uid = later
            .members()
            .next()
            .map(|member| member.event.ical_uid.clone())
            .ok_or_else(|| rejected(SeriesError::EventNotFound))?;
        let new_key = CalendarSeriesKey {
            account_id: req.account_id,
            calendar_id: req.calendar_id,
            ical_uid,
        };

        let created = self
            .store
            .change_calendar_series(new_key, window, move |_| Ok(later))
            .map_err(map_store_err)?;
        let ended = self
            .store
            .change_calendar_series(old_key, window, move |_| Ok(earlier));
        let changes = match ended {
            Ok(ended) => vec![created, ended],
            Err(err) => {
                self.undo_calendar_change(&CalendarUndoReceipt {
                    changes: vec![created],
                })?;
                return Err(map_store_err(err));
            }
        };
        for change in &changes {
            self.flush_outbox(Some(change.key.account_id));
        }
        Ok(CalendarUndoReceipt { changes })
    }

    fn delete_following_events(
        &self,
        event: &CalendarEventRef,
    ) -> Result<CalendarUndoReceipt, BackendError> {
        let window = stored_occurrence_window(self.display_timezone());
        let recurrence_id = recurrence_id_in(event)?;
        let change = self
            .store
            .change_calendar_series(event.series_key(), window, move |series| {
                end_series_before(series, recurrence_id)
            })
            .map_err(map_store_err)?;
        self.flush_outbox(Some(event.account_id));
        Ok(CalendarUndoReceipt {
            changes: vec![change],
        })
    }

    fn undo_calendar_change(&self, receipt: &CalendarUndoReceipt) -> Result<(), BackendError> {
        let window = stored_occurrence_window(self.display_timezone());
        for change in receipt.changes.iter().rev() {
            self.store
                .undo_calendar_series_change(change, window)
                .map_err(map_store_err)?;
            self.flush_outbox(Some(change.key.account_id));
        }
        Ok(())
    }

    fn respond_calendar_rsvp(&self, req: CalendarRsvpAction) -> Result<RsvpStatus, BackendError> {
        let series = self
            .store
            .calendar_series(req.calendar_id, &req.ical_uid)
            .map_err(map_store_err)?;
        let master_id = series
            .members()
            .find(|member| member.event.recurrence_id_utc.is_none())
            .map(|member| member.event.id);
        let event_id = match req.scope {
            RecurrenceScope::EntireSeries => master_id.unwrap_or(req.event_id),
            RecurrenceScope::SingleOccurrence { .. } => req.event_id,
        };
        let queued = self.store.enqueue_calendar_rsvp(CalendarRsvpRequest {
            account_id: req.account_id,
            calendar_id: req.calendar_id,
            event_id,
            ical_uid: req.ical_uid.clone(),
            sequence: req.sequence,
            scope: req.scope,
            response: req.response,
            comment: None,
            source_message_id: req.source_message_id,
        });
        if let (Err(StoreError::ReadOnlyCalendar), Some(message_id)) =
            (&queued, req.source_message_id)
        {
            return self.respond_to_invite(InviteRsvpAction {
                account_id: req.account_id,
                message_id,
                ical_uid: req.ical_uid,
                response: req.response,
            });
        }
        queued.map_err(map_store_err)?;
        self.flush_outbox(Some(req.account_id));
        Ok(req.response)
    }

    fn respond_to_invite(&self, req: InviteRsvpAction) -> Result<RsvpStatus, BackendError> {
        let answer = InviteAnswer {
            account_id: req.account_id,
            message_id: req.message_id,
            ical_uid: req.ical_uid,
            response: req.response,
        };
        answer_invite(&self.store, &answer, Utc::now()).map_err(|err| match err {
            InviteAnswerError::Store(err) => map_store_err(err),
            other => BackendError::Failed(other.to_string()),
        })?;
        self.flush_outbox(Some(req.account_id));
        Ok(req.response)
    }

    fn list_threads(&self, query: &ThreadListQuery) -> Vec<ThreadSummary> {
        self.list_threads_page(query, None).items
    }

    fn list_threads_page(
        &self,
        query: &ThreadListQuery,
        cursor: Option<&ThreadPageCursor>,
    ) -> ThreadListPage {
        if !query.search_chips.is_empty() || !query.free_text.trim().is_empty() {
            return ThreadListPage {
                items: match cursor {
                    Some(_) => Vec::new(),
                    None => self.search_threads(query),
                },
                next_cursor: None,
            };
        }
        self.list_scope(query.scope, query.inbox_filter, THREAD_PAGE_SIZE, cursor)
    }

    fn load_older_mail(&self, query: &ThreadListQuery) {
        self.request_older_mail(query.scope);
    }

    fn thread_summary(&self, thread_id: ThreadId) -> Option<ThreadSummary> {
        self.store.get_thread_summary(thread_id).ok().flatten()
    }

    fn home_folder(&self, thread_id: ThreadId) -> Option<CollectionId> {
        self.store.home_collection(thread_id).ok().flatten()
    }

    fn thread_messages(&self, thread_id: ThreadId) -> Vec<MessageSummary> {
        let Some(stored) = self.stored_thread(thread_id) else {
            return Vec::new();
        };
        let messages = stored.messages.iter().map(|message| {
            let mut invites = stored.invite_links.iter();
            let has_invite = invites.any(|invite| invite.message_id == message.id);
            MessageSummary::of(message, &stored.attachments, has_invite)
        });
        messages.collect()
    }

    fn load_thread_detail(&self, thread_id: ThreadId) -> Option<ThreadDetail> {
        let stored = self.stored_thread(thread_id)?;
        let invite_by_msg: HashMap<MessageId, &InviteLink> = stored
            .invite_links
            .iter()
            .map(|link| (link.message_id, link))
            .collect();

        let correlated_invite = stored.invite_links.first().map(|link| {
            let mut cal_events = self
                .store
                .get_events_by_ical_uid(link.account_id, &link.ical_uid)
                .unwrap_or_default();
            let calendars = self
                .store
                .list_calendars(Some(link.account_id))
                .unwrap_or_default();
            cal_events.sort_by_key(|ev| {
                !calendars
                    .iter()
                    .any(|calendar| calendar.id == ev.calendar_id && calendar.is_writable)
            });
            let status = self
                .store
                .invite_status(&InviteKey::of(link))
                .unwrap_or_default();
            let matched = cal_events
                .iter()
                .find(|ev| ev.recurrence_id_utc == link.recurrence_id_utc)
                .or_else(|| cal_events.first());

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
                is_cancelled,
                event_id,
                calendar_id,
                attendees,
            ) = if let Some(ev) = matched {
                let attendees = self.store.get_event_attendees(ev.id).unwrap_or_default();
                let updated = ev.sequence > link.sequence
                    || ev.start_utc != link.snapshot_start
                    || ev.end_utc != link.snapshot_end;
                (
                    ev.start_utc,
                    ev.end_utc,
                    updated,
                    Some(ev.sequence),
                    ev.location.clone(),
                    ev.conference_url.clone(),
                    ev.organizer.clone().or_else(|| {
                        link.organizer_email
                            .as_ref()
                            .map(|email| EmailAddress::new(None::<String>, email.clone()))
                    }),
                    ev.rrule
                        .as_deref()
                        .map(|rule| summarize_rrule(rule, self.display_timezone())),
                    ev.rrule.is_some(),
                    status.is_cancelled || ev.status == EventStatus::Cancelled,
                    Some(ev.id),
                    Some(ev.calendar_id),
                    attendees,
                )
            } else {
                (
                    link.snapshot_start,
                    link.snapshot_end,
                    false,
                    None,
                    None,
                    None,
                    link.organizer_email
                        .as_ref()
                        .map(|email| EmailAddress::new(None::<String>, email.clone())),
                    None,
                    false,
                    status.is_cancelled,
                    None,
                    None,
                    Vec::new(),
                )
            };

            let conflicts = self.find_calendar_conflicts(start_utc, end_utc, Some(&link.ical_uid));
            CorrelatedInviteVm {
                ical_uid: link.ical_uid.clone(),
                summary: link.snapshot_summary.clone(),
                start_utc,
                end_utc,
                invite_snapshot_start: link.snapshot_start,
                invite_snapshot_end: link.snapshot_end,
                updated_on_calendar,
                calendar_sequence,
                invite_sequence: link.sequence,
                location,
                conference_url,
                organizer,
                rrule_summary,
                is_recurring,
                self_rsvp: status.rsvp.or(stored.thread.invite_rsvp_status),
                is_cancelled,
                is_reply_waiting: self
                    .store
                    .is_invite_reply_waiting(&InviteKey::of(link))
                    .unwrap_or(false),
                event_id,
                calendar_id,
                account_id: link.account_id,
                source_message_id: Some(link.message_id),
                attendees,
                conflicts,
            }
        });

        let messages = stored
            .messages
            .into_iter()
            .map(|message| {
                let banner = invite_by_msg
                    .get(&message.id)
                    .map(|link| invite_link_to_banner(link, stored.thread.invite_rsvp_status));
                let ast = load_message_ast(&self.store, &message, &stored.attachments, banner);
                MessageDetail { message, ast }
            })
            .collect();

        Some(ThreadDetail {
            summary: stored.thread,
            messages,
            attachments: stored.attachments,
            correlated_invite,
        })
    }

    fn set_thread_done(
        &self,
        thread_id: ThreadId,
        is_done: bool,
    ) -> Result<UndoReceipt, BackendError> {
        let previous_summary = self.load_thread_or_not_found(thread_id)?;
        let account_id = previous_summary.account_id;
        let outcome = if is_done {
            self.store
                .mark_done_archive(account_id, thread_id)
                .map_err(map_store_err)?
        } else {
            self.store
                .reopen_to_inbox(account_id, thread_id)
                .map_err(map_store_err)?
        };
        self.flush_outbox(Some(account_id));

        Ok(UndoReceipt {
            mutation_id: outcome.mutation_id,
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
        let previous_summary = self.load_thread_or_not_found(thread_id)?;
        self.store
            .pin_thread(previous_summary.account_id, thread_id, is_pinned)
            .map_err(map_store_err)?;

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
        let previous_summary = self.load_thread_or_not_found(thread_id)?;
        let account_id = previous_summary.account_id;
        let outcome = self
            .store
            .set_starred(account_id, thread_id, is_starred)
            .map_err(map_store_err)?;
        self.flush_outbox(Some(account_id));

        Ok(UndoReceipt {
            mutation_id: outcome.mutation_id,
            label: if is_starred {
                SharedString::from("Starred")
            } else {
                SharedString::from("Unstarred")
            },
            action: UndoAction::SetStarred { is_starred },
            op: OutboxOp::SetStarredState {
                message_ids: Vec::new(),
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
        let previous_summary = self.load_thread_or_not_found(thread_id)?;
        let account_id = previous_summary.account_id;
        let outcome = self
            .store
            .set_unread(account_id, thread_id, is_unread)
            .map_err(map_store_err)?;
        self.flush_outbox(Some(account_id));

        Ok(UndoReceipt {
            mutation_id: outcome.mutation_id,
            label: if is_unread {
                SharedString::from("Marked as unread")
            } else {
                SharedString::from("Marked as read")
            },
            action: UndoAction::SetUnread { is_unread },
            op: OutboxOp::SetReadState {
                message_ids: Vec::new(),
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
        let previous_summary = self.load_thread_or_not_found(thread_id)?;
        let account_id = previous_summary.account_id;
        let inbox_collections: Vec<_> = self
            .store
            .list_collections(account_id)
            .unwrap_or_default()
            .into_iter()
            .filter(|c| c.system_role == Some(SystemRole::Inbox))
            .map(|c| c.id)
            .collect();
        self.store
            .snooze_thread(
                account_id,
                thread_id,
                wake_at,
                inbox_collections,
                Utc::now(),
            )
            .map_err(map_store_err)?;
        self.flush_outbox(Some(account_id));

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
        let previous_summary = self.load_thread_or_not_found(thread_id)?;
        let account_id = previous_summary.account_id;
        self.store
            .mute_thread(account_id, thread_id, is_muted)
            .map_err(map_store_err)?;
        if is_muted && previous_summary.in_inbox {
            let _ = self.store.mark_done_archive(account_id, thread_id);
            self.flush_outbox(Some(account_id));
        }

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
        let previous_summary = self.load_thread_or_not_found(thread_id)?;
        let account_id = previous_summary.account_id;
        let outcome = self
            .store
            .move_to_trash(account_id, thread_id)
            .map_err(map_store_err)?;
        self.flush_outbox(Some(account_id));

        Ok(UndoReceipt {
            mutation_id: outcome.mutation_id,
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
        let previous_summary = self.load_thread_or_not_found(thread_id)?;
        let account_id = previous_summary.account_id;
        let folder = self
            .store
            .list_collections(account_id)
            .map_err(map_store_err)?
            .into_iter()
            .find(|folder| folder.id == collection_id)
            .ok_or_else(|| {
                BackendError::NotFound("This folder isn't in the same account".to_string())
            })?;
        let from = self.home_of(&previous_summary)?;
        let outcome = self
            .store
            .move_thread(account_id, thread_id, collection_id, None)
            .map_err(map_store_err)?;
        self.flush_outbox(Some(account_id));

        Ok(UndoReceipt {
            mutation_id: outcome.mutation_id,
            label: SharedString::from(format!("Moved to {}", folder_name(&folder))),
            action: UndoAction::Refile {
                from,
                to: Some(collection_id),
                message_ids: outcome.affected_message_ids,
            },
            op: OutboxOp::MoveThreads {
                thread_ids: vec![thread_id],
                add_collections: vec![collection_id],
                remove_collections: Vec::new(),
            },
            previous_summary,
        })
    }

    fn set_thread_spam(
        &self,
        thread_id: ThreadId,
        is_spam: bool,
    ) -> Result<UndoReceipt, BackendError> {
        let previous_summary = self.load_thread_or_not_found(thread_id)?;
        let account_id = previous_summary.account_id;
        let from = self.home_of(&previous_summary)?;
        let role = if is_spam {
            SystemRole::Spam
        } else {
            SystemRole::Inbox
        };
        let to = self
            .collection_with_role(account_id, role)
            .map(|folder| folder.id);
        let outcome = self
            .store
            .set_thread_spam(account_id, thread_id, is_spam)
            .map_err(map_store_err)?;
        self.flush_outbox(Some(account_id));

        Ok(UndoReceipt {
            mutation_id: outcome.mutation_id,
            label: SharedString::from(if is_spam {
                "Moved to Spam"
            } else {
                "Moved to Inbox"
            }),
            action: UndoAction::Refile {
                from,
                to,
                message_ids: outcome.affected_message_ids,
            },
            op: OutboxOp::SetThreadsSpam {
                thread_ids: vec![thread_id],
                is_spam,
            },
            previous_summary,
        })
    }

    fn delete_thread_forever(&self, thread_id: ThreadId) -> Result<(), BackendError> {
        let account_id = self.load_thread_or_not_found(thread_id)?.account_id;
        self.store
            .delete_thread_forever(account_id, thread_id)
            .map_err(map_store_err)?;
        self.flush_outbox(Some(account_id));
        Ok(())
    }

    fn empty_trash(&self, account_id: Option<AccountId>) -> Result<usize, BackendError> {
        self.empty_system_folder(SystemRole::Trash, account_id)
    }

    fn empty_spam(&self, account_id: Option<AccountId>) -> Result<usize, BackendError> {
        self.empty_system_folder(SystemRole::Spam, account_id)
    }

    fn outbox_pause(&self, account_id: AccountId) -> Option<OutboxPause> {
        self.store.outbox_pause(account_id).unwrap_or_else(|err| {
            tracing::warn!(error = %err, "could not read the state of the outbox");
            None
        })
    }

    fn undo_mutation(&self, receipt: &UndoReceipt) -> Result<(), BackendError> {
        let thread_id = receipt.previous_summary.id;
        let account_id = receipt.previous_summary.account_id;

        match receipt.action {
            UndoAction::SetDone { is_done } => {
                if is_done {
                    self.store
                        .reopen_to_inbox(account_id, thread_id)
                        .map_err(map_store_err)?;
                } else {
                    self.store
                        .mark_done_archive(account_id, thread_id)
                        .map_err(map_store_err)?;
                }
                self.flush_outbox(Some(account_id));
            }
            UndoAction::SetPinned { previous_pinned } => {
                self.store
                    .pin_thread(account_id, thread_id, previous_pinned)
                    .map_err(map_store_err)?;
            }
            UndoAction::SetStarred { is_starred } => {
                self.store
                    .set_starred(account_id, thread_id, !is_starred)
                    .map_err(map_store_err)?;
                self.flush_outbox(Some(account_id));
            }
            UndoAction::SetUnread { is_unread } => {
                self.store
                    .set_unread(account_id, thread_id, !is_unread)
                    .map_err(map_store_err)?;
                self.flush_outbox(Some(account_id));
            }
            UndoAction::Snooze => {
                self.store
                    .unsnooze_thread(account_id, thread_id)
                    .map_err(map_store_err)?;
                self.flush_outbox(Some(account_id));
            }
            UndoAction::SetMuted {
                previous_muted,
                restore_to_inbox,
            } => {
                self.store
                    .mute_thread(account_id, thread_id, previous_muted)
                    .map_err(map_store_err)?;
                if restore_to_inbox {
                    self.store
                        .reopen_to_inbox(account_id, thread_id)
                        .map_err(map_store_err)?;
                    self.flush_outbox(Some(account_id));
                }
            }
            UndoAction::Trash { restore_to_inbox } => {
                if !self.take_back(receipt)? {
                    self.store
                        .untrash_thread(account_id, thread_id, restore_to_inbox)
                        .map_err(map_store_err)?;
                    self.flush_outbox(Some(account_id));
                }
            }
            UndoAction::Refile {
                from,
                to,
                ref message_ids,
            } => {
                if !self.take_back(receipt)? {
                    self.store
                        .move_messages(account_id, message_ids.clone(), from, to)
                        .map_err(map_store_err)?;
                    self.flush_outbox(Some(account_id));
                }
            }
            UndoAction::Untrash => {
                self.store
                    .move_to_trash(account_id, thread_id)
                    .map_err(map_store_err)?;
                self.flush_outbox(Some(account_id));
            }
        }

        Ok(())
    }

    fn search_contacts(&self, prefix: &str, limit: usize) -> Vec<ContactFrecency> {
        self.store
            .search_contacts_frecency(prefix, limit)
            .unwrap_or_default()
    }

    fn save_draft(&self, draft: ComposerDraftPayload) -> Result<DraftSavedReceipt, BackendError> {
        let account_id = draft.account_id;
        let receipt = self.store_draft(draft)?;
        self.flush_outbox(Some(account_id));
        Ok(receipt)
    }

    /// The upload waits for the next sync tick, so a long writing session does not send the whole
    /// message to the server every few seconds.
    fn autosave_draft(
        &self,
        draft: ComposerDraftPayload,
    ) -> Result<DraftSavedReceipt, BackendError> {
        self.store_draft(draft)
    }

    fn mark_scope_all_read(&self, scope: MailboxScope) -> Result<Vec<UndoReceipt>, BackendError> {
        self.list_scope(scope, InboxFilterMode::ActiveOnly, usize::MAX, None)
            .items
            .into_iter()
            .filter(|thread| thread.unread_count > 0)
            .map(|thread| self.set_thread_unread(thread.id, false))
            .collect()
    }

    fn load_raw_message(&self, message_id: MessageId) -> Result<Vec<u8>, BackendError> {
        let mut relpath = self
            .store
            .raw_eml_relpath(message_id)
            .map_err(map_store_err)?;
        if relpath.is_none() {
            self.ask_server(self.account_of(message_id)?, move |handle| async move {
                handle.hydrate_message(message_id).await
            })?;
            relpath = self
                .store
                .raw_eml_relpath(message_id)
                .map_err(map_store_err)?;
        }
        let relpath = relpath.ok_or_else(|| {
            BackendError::NotFound("This message hasn't been downloaded yet".to_string())
        })?;
        self.store
            .blobs()
            .read_raw_eml(&relpath, None)
            .map_err(map_store_err)
    }

    fn delete_draft(
        &self,
        account_id: AccountId,
        draft_message_id: MessageId,
    ) -> Result<(), BackendError> {
        self.store
            .delete_draft(account_id, draft_message_id, None)
            .map_err(map_store_err)?;
        self.flush_outbox(Some(account_id));
        Ok(())
    }

    fn enqueue_send(
        &self,
        draft: ComposerDraftPayload,
        hold_duration_secs: Option<u16>,
    ) -> Result<SendQueuedReceipt, BackendError> {
        let account = self
            .store
            .get_account(draft.account_id)
            .map_err(map_store_err)?
            .ok_or_else(|| BackendError::NotFound(draft.account_id.to_string()))?;
        if !account.settings.mail_enabled {
            return Err(BackendError::Failed(
                "Mail isn't connected for this account.".to_string(),
            ));
        }
        let delay = match hold_duration_secs {
            Some(0) => 0,
            Some(secs) => secs.clamp(5, 30),
            None => account.settings.undo_send_delay_secs.clamp(5, 30),
        };
        let now = Utc::now();

        let compiled = compile_markdown_to_mime(&draft.compose_request(&account, now))
            .map_err(|e| BackendError::Failed(e.to_string()))?;

        let blob = self
            .store
            .blobs()
            .write_raw_eml(account.id, &compiled.raw_rfc5322)
            .map_err(map_store_err)?;

        let associated_remote_draft_id = draft
            .draft_message_id
            .and_then(|mid| self.store.resolve_draft_remote_id(mid).ok().flatten());

        let associated_draft_message_id = draft.draft_message_id;
        let snippet: String = draft.markdown_body.chars().take(160).collect();
        let outcome = self
            .store
            .enqueue_send_with_hold_and_draft(
                SendHoldRequest {
                    account_id: account.id,
                    thread_id: draft.thread_id,
                    from: account.outbound_email_address(),
                    to: draft.to.clone(),
                    subject: draft.subject.clone(),
                    snippet,
                    rfc_message_id: compiled.rfc_message_id.clone(),
                    raw_eml_relpath: blob.relpath,
                    associated_remote_draft_id,
                    hold_duration_secs: delay,
                    now,
                },
                associated_draft_message_id,
            )
            .map_err(map_store_err)?;
        if !draft.attachments.is_empty()
            && let Ok(Some(message_id)) = self.store.message_id_for_rfc_id(&compiled.rfc_message_id)
        {
            self.list_composed_attachments(message_id, &draft.attachments);
        }

        self.flush_outbox(Some(account.id));

        Ok(SendQueuedReceipt {
            mutation_id: outcome.mutation_id,
            account_id: account.id,
            rfc_message_id: compiled.rfc_message_id,
            not_before: now + Duration::seconds(i64::from(delay)),
            hold_duration_secs: delay,
            draft,
        })
    }

    fn cancel_undo_send(&self, mutation_id: MutationId) -> Result<bool, BackendError> {
        self.store
            .cancel_undo_send(mutation_id)
            .map_err(map_store_err)
    }

    fn flush_due_sends(&self) -> Result<usize, BackendError> {
        let promoted = self
            .store
            .flush_due_holds(Utc::now())
            .map_err(map_store_err)?;
        if !promoted.is_empty() {
            self.flush_outbox(None);
        }
        Ok(promoted.len())
    }

    fn has_pending_hold_sends(&self) -> bool {
        self.store.has_pending_hold_sends().unwrap_or(false)
    }

    fn has_pending_or_active_sends(&self) -> bool {
        self.store.has_pending_or_active_sends().unwrap_or(false)
    }

    fn unsent_message_count(&self) -> usize {
        self.store.count_unsent_messages().unwrap_or_else(|err| {
            tracing::warn!(error = %err, "could not count unsent messages");
            0
        })
    }

    fn finish_sending(&self) -> BoxFuture<'static, ()> {
        let store = self.store.clone();
        let handles = self.coordinator_handles(None);
        Box::pin(async move {
            if let Err(err) = store.flush_all_holds_now() {
                tracing::warn!(error = %err, "could not release held mail");
            }
            futures::future::join_all(handles.into_iter().map(|handle| async move {
                let _ = handle.flush_all_holds_and_drain().await;
            }))
            .await;
        })
    }

    fn flush_all_holds_on_quit(&self) -> Result<usize, BackendError> {
        let promoted = self.store.flush_all_holds_now().map_err(map_store_err)?;
        let handles = self.coordinator_handles(None);
        if !handles.is_empty() {
            let tokio_handle = self.tokio_handle.clone();
            tokio_handle.block_on(async move {
                let _ = tokio::time::timeout(
                    std::time::Duration::from_secs(3),
                    futures::future::join_all(handles.into_iter().map(|handle| async move {
                        let _ = handle.flush_all_holds_and_drain().await;
                    })),
                )
                .await;
            });
        }
        Ok(promoted.len())
    }

    fn sender_preference(&self, sender_email_or_domain: &str) -> SenderPreference {
        let normalized = sender_email_or_domain.trim().to_ascii_lowercase();
        self.store
            .resolve_sender_preference(&normalized)
            .ok()
            .flatten()
            .unwrap_or_else(|| SenderPreference {
                sender_email_or_domain: normalized,
                prefer_original_html: false,
                allow_remote_images: false,
                updated_at: Utc::now(),
            })
    }

    fn set_sender_preference(&self, pref: SenderPreference) -> Result<(), BackendError> {
        self.store
            .upsert_sender_preference(&pref)
            .map_err(map_store_err)
    }

    fn trusted_image_senders(&self) -> Vec<String> {
        self.store
            .list_trusted_image_senders()
            .unwrap_or_else(|err| {
                tracing::warn!(error = %err, "could not read the trusted senders");
                Vec::new()
            })
    }

    fn trigger_sync(&self, account_id: Option<AccountId>) -> Result<(), BackendError> {
        let handles = self.coordinator_handles(account_id);
        for handle in handles {
            self.tokio_handle.spawn(async move {
                let _ = handle.sync_now().await;
            });
        }
        Ok(())
    }

    fn remove_account(&self, account_id: AccountId) -> Result<(), BackendError> {
        if self.has_pending_or_active_sends() {
            return Err(BackendError::Failed(
                "A message is still sending. Try again in a moment.".to_string(),
            ));
        }
        let handles = self.coordinator_handles(Some(account_id));
        self.remove_coordinator(account_id);
        for handle in handles {
            self.tokio_handle.spawn(async move {
                if let Err(err) = handle.shutdown().await {
                    tracing::warn!(error = %err, "removed account's coordinator did not stop cleanly");
                }
            });
        }
        if let Ok(mut guard) = self.sync_states.write() {
            guard.remove(&account_id);
        }
        if let Ok(mut guard) = self.last_synced_at.write() {
            guard.remove(&account_id);
        }

        let vault = self.store.vault();
        for key in [
            imap_password_key(account_id),
            smtp_password_key(account_id),
            caldav_password_key(account_id),
            microsoft_oauth_key(account_id),
            endpoints_key(account_id),
        ] {
            vault.delete_secret(&key).map_err(map_store_err)?;
        }
        vault
            .delete_caldav_oauth(account_id)
            .map_err(map_store_err)?;
        self.store.delete_account(account_id).map_err(map_store_err)
    }

    fn add_imap_caldav_account(
        &self,
        req: ImapCalDavAccountRequest,
    ) -> Result<Account, BackendError> {
        crate::account_setup::validate_imap_caldav_request(&req)
            .map_err(|err| BackendError::Failed(err.message.to_string()))?;

        let connected = self.store.list_accounts().map_err(map_store_err)?;
        reject_duplicate_account(&connected, &req.email)?;
        let accent = ACCOUNT_ACCENT_PALETTE[connected.len() % ACCOUNT_ACCENT_PALETTE.len()];
        let account_id = AccountId::new_v7();
        let account = Account {
            id: account_id,
            provider: ProviderKind::ImapSmtpCalDav,
            primary_email: req.email.trim().to_string(),
            display_name: composed_name(&req.display_name),
            accent_color_hex: accent,
            mail_sync_cursor: SyncCursor::None,
            mail_capabilities: ProviderCapabilities::imap_smtp_default(),
            cal_capabilities: CalendarCapabilities::caldav_default(),
            settings: AccountSettings {
                send_as_name: req.send_as_name.as_deref().map(composed_name),
                ..AccountSettings::default()
            },
            created_at: Utc::now(),
        };

        self.save_sign_in(account_id, &req.servers(), &req.app_password)?;
        self.store.upsert_account(&account).map_err(map_store_err)?;
        if let Ok(mut guard) = self.sync_states.write() {
            guard.insert(account_id, SyncState::Idle);
        }

        self.run_registration_hook(&account, &req)?;
        self.store
            .publish_dirty(DirtyEvent::CollectionsChanged { account_id });
        Ok(account)
    }

    fn verify_account_connection(
        &self,
        mut req: ImapCalDavAccountRequest,
        existing: Option<AccountId>,
    ) -> ConnectionProbe {
        if existing.is_some_and(|account_id| self.has_google_calendar_oauth(account_id)) {
            // The password is for mail alone. The calendar signs in with Google.
            req.caldav_url = None;
        }
        if req.app_password.is_empty()
            && let Some(account_id) = existing
        {
            match self.saved_password(account_id) {
                Ok(Some(password)) => req.app_password = password.to_string(),
                Ok(None) => {
                    return Box::pin(std::future::ready(Err(AccountVerificationError::Backend(
                        BackendError::NotFound(
                            concat!(
                                "The ",
                                host!(vault),
                                " has no saved password for this account. Enter an app password."
                            )
                            .to_string(),
                        ),
                    ))));
                }
                Err(err) => {
                    return Box::pin(std::future::ready(Err(AccountVerificationError::Backend(
                        err,
                    ))));
                }
            }
        }
        (self.connection_verifier)(req)
    }

    fn update_imap_caldav_account(
        &self,
        account_id: AccountId,
        req: ImapCalDavAccountRequest,
    ) -> Result<Account, BackendError> {
        crate::account_setup::validate_account_servers(&req)
            .map_err(|err| BackendError::Failed(err.message.to_string()))?;
        let mut account = self
            .store
            .get_account(account_id)
            .map_err(map_store_err)?
            .ok_or_else(|| BackendError::NotFound("This account was removed.".to_string()))?;

        let servers = req.servers();
        let is_new_mail_server = self
            .saved_servers(account_id)?
            .is_none_or(|saved| saved.imap_host != servers.imap_host);
        self.save_sign_in(account_id, &servers, &req.app_password)?;
        let mut switched_from_google_api = false;
        if !req.app_password.is_empty()
            && let Some(mut oauth_creds) = self
                .store
                .vault()
                .get_caldav_oauth(account_id)
                .map_err(map_store_err)?
            && oauth_creds.mail_xoauth2
        {
            oauth_creds.mail_xoauth2 = false;
            self.store
                .vault()
                .set_caldav_oauth(account_id, &oauth_creds)
                .map_err(map_store_err)?;
            if account.provider == ProviderKind::GoogleApi {
                account.provider = ProviderKind::ImapSmtpCalDav;
                account.mail_capabilities = ProviderCapabilities::imap_smtp_default();
                account.mail_sync_cursor = SyncCursor::None;
                self.store.upsert_account(&account).map_err(map_store_err)?;
                switched_from_google_api = true;
            }
        }
        account.display_name = composed_name(&req.display_name);
        if let Some(send_as_name) = req.send_as_name.as_deref() {
            account.settings.send_as_name = Some(composed_name(send_as_name));
            self.store
                .set_account_settings(account_id, &account.settings)
                .map_err(map_store_err)?;
        }
        self.store
            .set_account_display_name(account_id, &account.display_name)
            .map_err(map_store_err)?;

        let mut connection =
            self.coordinator_connection(account_id, self.saved_connection(&account)?)?;
        connection.forgets_sync_cursor = is_new_mail_server || switched_from_google_api;
        self.set_sync_state(account_id, SyncState::Idle);

        let has_calendars = connection.calendar.is_some();
        match self.coordinator_handles(Some(account_id)).pop() {
            Some(handle) => {
                let store = self.store.clone();
                self.tokio_handle.spawn(async move {
                    if let Err(err) = handle.reconfigure(connection).await {
                        tracing::error!(error = %err, "could not switch the account to its new servers");
                    }
                    if !has_calendars
                        && let Err(err) = store.delete_account_calendars(account_id)
                    {
                        tracing::error!(error = %err, "could not remove calendars");
                    }
                });
            }
            None => {
                if !has_calendars {
                    self.store
                        .delete_account_calendars(account_id)
                        .map_err(map_store_err)?;
                }
                self.run_registration_hook(&account, &req)?;
            }
        }
        Ok(account)
    }

    fn update_account_identity(
        &self,
        account_id: AccountId,
        display_name: String,
        send_as_name: Option<String>,
    ) -> Result<Account, BackendError> {
        let mut account = self
            .store
            .get_account(account_id)
            .map_err(map_store_err)?
            .ok_or_else(|| BackendError::NotFound("This account was removed.".to_string()))?;

        let previous_sender = account.outbound_sender_name().map(str::to_string);
        account.display_name = match composed_name(&display_name) {
            name if name.is_empty() => account.primary_email.clone(),
            name => name,
        };
        account.settings.send_as_name = send_as_name.as_deref().map(composed_name);

        // A whole row would put back the sync cursor from before a sync that runs right now.
        self.store
            .set_account_display_name(account_id, &account.display_name)
            .map_err(map_store_err)?;
        self.store
            .set_account_settings(account_id, &account.settings)
            .map_err(map_store_err)?;

        let updated_sender = account.outbound_sender_name().map(str::to_string);
        if previous_sender != updated_sender
            && let Some(handle) = self.coordinator_handles(Some(account_id)).pop()
            && let Ok(connection) = self.coordinator_connection_for_account(&account)
        {
            self.tokio_handle.spawn(async move {
                if let Err(err) = handle.reconfigure(connection).await {
                    tracing::error!(
                        error = %err,
                        "could not refresh coordinator identity after account update"
                    );
                }
            });
        }

        self.store
            .publish_dirty(DirtyEvent::CollectionsChanged { account_id });
        Ok(account)
    }

    fn signature_templates(&self) -> Vec<SignatureTemplate> {
        read_signature_templates(&signature_templates_path(&self.store))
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
        let path = signature_templates_path(&self.store);
        let mut templates = read_signature_templates(&path);
        if let Some(existing) = templates.iter_mut().find(|item| item.id == normalized.id) {
            *existing = normalized.clone();
        } else {
            templates.push(normalized.clone());
        }
        write_signature_templates(&path, &templates)?;
        Ok(normalized)
    }

    fn delete_signature_template(&self, template_id: &str) -> Result<bool, BackendError> {
        let path = signature_templates_path(&self.store);
        let mut templates = read_signature_templates(&path);
        let before = templates.len();
        templates.retain(|item| item.id != template_id);
        let removed = templates.len() != before;
        if !removed {
            return Ok(false);
        }
        write_signature_templates(&path, &templates)?;

        for mut account in self.store.list_accounts().map_err(map_store_err)? {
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
                self.store
                    .set_account_settings(account.id, &account.settings)
                    .map_err(map_store_err)?;
                self.store.publish_dirty(DirtyEvent::CollectionsChanged {
                    account_id: account.id,
                });
            }
        }
        Ok(true)
    }

    fn set_account_default_signatures(
        &self,
        account_id: AccountId,
        default_new_signature_id: Option<String>,
        default_reply_signature_id: Option<String>,
    ) -> Result<Account, BackendError> {
        let mut account = self
            .store
            .get_account(account_id)
            .map_err(map_store_err)?
            .ok_or_else(|| BackendError::NotFound("This account was removed.".to_string()))?;
        let clean = |id: Option<String>| {
            id.map(|value| value.trim().to_string())
                .filter(|value| !value.is_empty())
        };
        account.settings.default_new_signature_id = clean(default_new_signature_id);
        account.settings.default_reply_signature_id = clean(default_reply_signature_id);
        self.store
            .set_account_settings(account_id, &account.settings)
            .map_err(map_store_err)?;
        self.store
            .publish_dirty(DirtyEvent::CollectionsChanged { account_id });
        Ok(account)
    }

    fn save_account_settings(
        &self,
        account_id: AccountId,
        settings: AccountSettings,
    ) -> Result<Account, BackendError> {
        let mut account = self
            .store
            .get_account(account_id)
            .map_err(map_store_err)?
            .ok_or_else(|| BackendError::NotFound("This account was removed.".to_string()))?;
        let changes_sync =
            account.settings.recent_full_body_count != settings.recent_full_body_count;
        self.store
            .set_account_settings(account_id, &settings)
            .map_err(map_store_err)?;
        account.settings = settings;
        if changes_sync && !self.coordinator_handles(Some(account_id)).is_empty() {
            let config = CoordinatorConfig {
                display_tz: self.display_timezone(),
                ..CoordinatorConfig::default()
            };
            self.spawn_saved_imap_caldav_coordinator(&account, config)?;
        }
        self.store
            .publish_dirty(DirtyEvent::CollectionsChanged { account_id });
        Ok(account)
    }

    fn account_servers(&self, account_id: AccountId) -> Option<AccountServers> {
        self.saved_servers(account_id).unwrap_or_else(|err| {
            tracing::warn!(error = %err, "could not read the account's servers");
            None
        })
    }

    fn autodiscover_domain(
        &self,
        domain: String,
    ) -> BoxFuture<'static, Result<Option<DetectedProvider>, BackendError>> {
        let mut lookup = AbortOnDrop(self.tokio_handle.spawn((self.domain_lookup)(domain)));
        Box::pin(async move {
            match (&mut lookup.0).await {
                Ok(Ok(detected)) => Ok(detected),
                Ok(Err(err)) => Err(BackendError::Failed(err.to_string())),
                Err(_) => Err(BackendError::Failed(
                    "Domain lookup was cancelled".to_string(),
                )),
            }
        })
    }

    fn has_default_google_calendar_oauth_client(&self) -> bool {
        self.google().client.is_some()
    }

    fn has_google_calendar_oauth(&self, account_id: AccountId) -> bool {
        self.store
            .vault()
            .get_caldav_oauth(account_id)
            .ok()
            .flatten()
            .is_some()
            && self
                .saved_servers(account_id)
                .ok()
                .flatten()
                .is_some_and(|servers| servers.caldav_url.is_some())
    }

    fn has_google_mail_oauth(&self, account_id: AccountId) -> bool {
        self.store
            .vault()
            .get_caldav_oauth(account_id)
            .ok()
            .flatten()
            .is_some_and(|creds| creds.mail_xoauth2)
            && self
                .store
                .get_account(account_id)
                .ok()
                .flatten()
                .is_some_and(|account| account.settings.mail_enabled)
    }

    fn start_google_calendar_oauth(
        &self,
        request: GoogleCalendarOAuthRequest,
    ) -> BoxFuture<'static, Result<GoogleCalendarOAuthSession, BackendError>> {
        let account_id = request.account_id;
        let email_hint = {
            let trimmed = request.email.trim().to_string();
            if trimmed.is_empty()
                && let Some(id) = account_id
                && let Ok(Some(account)) = self.store.get_account(id)
            {
                account.primary_email
            } else {
                trimmed
            }
        };
        let saved_client =
            || account_id.and_then(|account_id| self.saved_google_client(account_id));
        let Some(client_config) = request
            .custom_client
            .or_else(|| self.google().client)
            .or_else(saved_client)
        else {
            return Box::pin(std::future::ready(Err(BackendError::Failed(
                "This version of Pigeon can't sign in to Google.".to_string(),
            ))));
        };
        let tokio_handle = self.tokio_handle.clone();
        let backend = self.clone();
        let scopes = request.scopes;
        let mut start_task = AbortOnDrop(tokio_handle.spawn(async move {
            let hint_opt = (!email_hint.is_empty()).then_some(email_hint.as_str());
            let (authorize_url, pending_flow) =
                start_loopback_flow_with_scopes(client_config.clone(), hint_opt, scopes)
                    .await
                    .map_err(|err| google_sign_in_error(&err))?;
            let cancel = CancellationToken::new();
            let cancel_for_task = cancel.clone();
            let completion_handle = backend.tokio_handle.clone();
            let mut completion_task = AbortOnDrop(completion_handle.spawn(async move {
                let tokens = pending_flow
                    .wait_and_exchange(cancel_for_task, std::time::Duration::from_secs(300))
                    .await
                    .map_err(|err| google_sign_in_error(&err))?;
                backend
                    .finish_google_sign_in(account_id, email_hint, scopes, client_config, tokens)
                    .await
            }));
            let completion = Box::pin(async move {
                match (&mut completion_task.0).await {
                    Ok(outcome) => outcome,
                    Err(_) => Err(BackendError::Failed(
                        "Google sign-in was cancelled".to_string(),
                    )),
                }
            });
            Ok(GoogleCalendarOAuthSession {
                authorize_url,
                cancel,
                completion,
            })
        }));
        Box::pin(async move {
            match (&mut start_task.0).await {
                Ok(outcome) => outcome,
                Err(_) => Err(BackendError::Failed(
                    "Google sign-in was cancelled".to_string(),
                )),
            }
        })
    }

    fn add_google_oauth_account_with_services(
        &self,
        display_name: String,
        email: String,
        mut credentials: CalDavOAuthCredentials,
        services: GoogleSignInServices,
    ) -> Result<Account, BackendError> {
        if services.is_empty() {
            return Err(BackendError::Failed(
                "Choose at least Mail or Calendar to connect.".to_string(),
            ));
        }
        let email = email.trim().to_string();
        if email.is_empty() {
            return Err(BackendError::Failed(
                "Enter a Google email address.".to_string(),
            ));
        }
        let connected = self.store.list_accounts().map_err(map_store_err)?;
        reject_duplicate_account(&connected, &email)?;
        let accent = ACCOUNT_ACCENT_PALETTE[connected.len() % ACCOUNT_ACCENT_PALETTE.len()];
        let account_id = AccountId::new_v7();
        let trimmed_name = display_name.trim();
        let (display_name, send_as_name) = if trimmed_name.is_empty() {
            (email.clone(), None)
        } else {
            let name = trimmed_name.to_string();
            let send_as = (!trimmed_name.eq_ignore_ascii_case(&email)).then(|| name.clone());
            (name, send_as)
        };
        let account = Account {
            id: account_id,
            provider: ProviderKind::GoogleApi,
            primary_email: email.clone(),
            display_name: display_name.clone(),
            accent_color_hex: accent,
            mail_sync_cursor: SyncCursor::None,
            mail_capabilities: ProviderCapabilities::google_api_default(),
            cal_capabilities: CalendarCapabilities::google_api_default(),
            settings: AccountSettings {
                mail_enabled: services.mail,
                send_as_name,
                ..AccountSettings::default()
            },
            created_at: Utc::now(),
        };
        credentials.mail_xoauth2 = services.mail;
        let servers = AccountServers {
            caldav_url: services
                .calendar
                .then(|| google_caldav_v2_principal_url(&email)),
            ..gmail_servers()
        };
        let vault = self.store.vault();
        vault
            .set_caldav_oauth(account_id, &credentials)
            .map_err(map_store_err)?;
        set_vault_json(vault.as_ref(), &endpoints_key(account_id), &servers)
            .map_err(map_store_err)?;
        self.store.upsert_account(&account).map_err(map_store_err)?;
        if let Ok(mut guard) = self.sync_states.write() {
            guard.insert(account_id, SyncState::Idle);
        }
        self.run_registration_hook(&account, &password_free_request(&account, servers))?;
        self.store
            .publish_dirty(DirtyEvent::CollectionsChanged { account_id });
        Ok(account)
    }

    fn attach_google_oauth_services(
        &self,
        account_id: AccountId,
        credentials: CalDavOAuthCredentials,
        services: GoogleSignInServices,
    ) -> Result<(), BackendError> {
        self.attach_google_sign_in(account_id, credentials, services, None)
    }

    fn disconnect_google_calendar_oauth(&self, account_id: AccountId) -> Result<(), BackendError> {
        let account = self
            .store
            .get_account(account_id)
            .map_err(map_store_err)?
            .ok_or_else(|| BackendError::NotFound("This account was removed.".to_string()))?;
        if !account.settings.mail_enabled {
            return Err(BackendError::Failed(
                "Remove the account instead, or connect Mail first.".to_string(),
            ));
        }
        let vault = self.store.vault();
        let keeps_oauth_for_mail = vault
            .get_caldav_oauth(account_id)
            .map_err(map_store_err)?
            .is_some_and(|creds| creds.mail_xoauth2);
        if !keeps_oauth_for_mail {
            vault
                .delete_caldav_oauth(account_id)
                .map_err(map_store_err)?;
        }
        if let Some(mut servers) = self.saved_servers(account_id)? {
            servers.caldav_url = None;
            set_vault_json(vault.as_ref(), &endpoints_key(account_id), &servers)
                .map_err(map_store_err)?;
        }
        match self.coordinator_handles(Some(account_id)).pop() {
            Some(handle) => {
                let connection =
                    self.coordinator_connection(account_id, self.saved_connection(&account)?)?;
                let store = self.store.clone();
                self.tokio_handle.spawn(async move {
                    if let Err(err) = handle.reconfigure(connection).await {
                        tracing::error!(error = %err, "could not disconnect Google Calendar OAuth");
                    }
                    if let Err(err) = store.delete_account_calendars(account_id) {
                        tracing::error!(error = %err, "could not remove calendars");
                    }
                });
            }
            None => {
                self.store
                    .delete_account_calendars(account_id)
                    .map_err(map_store_err)?;
            }
        }
        self.store
            .publish_dirty(DirtyEvent::CollectionsChanged { account_id });
        Ok(())
    }

    fn disconnect_google_mail_oauth(&self, account_id: AccountId) -> Result<(), BackendError> {
        let mut account = self
            .store
            .get_account(account_id)
            .map_err(map_store_err)?
            .ok_or_else(|| BackendError::NotFound("This account was removed.".to_string()))?;
        let has_calendar = self
            .saved_servers(account_id)?
            .is_some_and(|servers| servers.caldav_url.is_some());
        if !has_calendar {
            return Err(BackendError::Failed(
                "Remove the account instead, or connect Calendar first.".to_string(),
            ));
        }
        let pending_mail = self
            .store
            .list_pending_mail_outbox(account_id)
            .map_err(map_store_err)?;
        if !pending_mail.is_empty() {
            return Err(BackendError::Failed(
                "A message is still sending. Try again in a moment.".to_string(),
            ));
        }

        let vault = self.store.vault();
        if let Some(mut creds) = vault.get_caldav_oauth(account_id).map_err(map_store_err)?
            && creds.mail_xoauth2
        {
            creds.mail_xoauth2 = false;
            vault
                .set_caldav_oauth(account_id, &creds)
                .map_err(map_store_err)?;
        }
        account.settings.mail_enabled = false;
        self.store
            .set_account_settings(account_id, &account.settings)
            .map_err(map_store_err)?;
        self.store
            .delete_account_mail(account_id)
            .map_err(map_store_err)?;

        if let Some(handle) = self.coordinator_handles(Some(account_id)).pop() {
            let connection =
                self.coordinator_connection(account_id, self.saved_connection(&account)?)?;
            let store = self.store.clone();
            self.tokio_handle.spawn(async move {
                if let Err(err) = handle.reconfigure(connection).await {
                    tracing::error!(error = %err, "could not disconnect Google Mail OAuth");
                }
                if store
                    .get_account(account_id)
                    .ok()
                    .flatten()
                    .is_some_and(|acc| !acc.settings.mail_enabled)
                    && let Err(err) = store.delete_account_mail(account_id)
                {
                    tracing::error!(error = %err, "could not purge disconnected account mail");
                }
            });
        }
        Ok(())
    }

    fn use_oauth_clients_of(&self, env: &PigeonEnv) {
        let mut google = self.google.write().unwrap_or_else(PoisonError::into_inner);
        google.client = env.google_oauth_client();
        let microsoft = self.microsoft.write();
        let mut microsoft = microsoft.unwrap_or_else(PoisonError::into_inner);
        microsoft.client = env.microsoft_oauth_client();
    }

    fn microsoft_sign_in_configured(&self) -> bool {
        self.microsoft().client.is_some()
    }

    fn has_microsoft_mail_oauth(&self, account_id: AccountId) -> bool {
        self.saved_microsoft_oauth(account_id)
            .ok()
            .flatten()
            .is_some_and(|creds| creds.mail_enabled)
            && self
                .store
                .get_account(account_id)
                .ok()
                .flatten()
                .is_some_and(|account| {
                    account.provider == ProviderKind::MicrosoftGraph
                        && account.settings.mail_enabled
                })
    }

    fn has_microsoft_calendar_oauth(&self, account_id: AccountId) -> bool {
        self.saved_microsoft_oauth(account_id)
            .ok()
            .flatten()
            .is_some_and(|creds| creds.calendar_enabled)
            && self
                .store
                .get_account(account_id)
                .ok()
                .flatten()
                .is_some_and(|account| account.provider == ProviderKind::MicrosoftGraph)
    }

    fn start_microsoft_oauth(
        &self,
        request: MicrosoftOAuthRequest,
    ) -> BoxFuture<'static, Result<MicrosoftOAuthSession, BackendError>> {
        let account_id = request.account_id;
        let email_hint = {
            let trimmed = request.email.trim().to_string();
            if trimmed.is_empty()
                && let Some(id) = account_id
                && let Ok(Some(account)) = self.store.get_account(id)
            {
                account.primary_email
            } else {
                trimmed
            }
        };
        let saved_client = || account_id.and_then(|id| self.saved_microsoft_client(id));
        let Some(mut client_config) = request
            .custom_client
            .or_else(|| self.microsoft().client)
            .or_else(saved_client)
        else {
            return Box::pin(std::future::ready(Err(BackendError::Failed(
                "This version of Pigeon can't sign in to Microsoft.".to_string(),
            ))));
        };
        if client_config.graph_base_url.trim().is_empty() {
            client_config.graph_base_url = self.microsoft().graph_base_url;
        }
        let tokio_handle = self.tokio_handle.clone();
        let backend = self.clone();
        let scopes = request.scopes;
        let mut start_task = AbortOnDrop(tokio_handle.spawn(async move {
            let hint_opt = (!email_hint.is_empty()).then_some(email_hint.as_str());
            let (authorize_url, pending_flow) =
                start_microsoft_loopback_flow(client_config.clone(), hint_opt, scopes)
                    .await
                    .map_err(|err| microsoft_sign_in_error(&err))?;
            let cancel = CancellationToken::new();
            let cancel_for_task = cancel.clone();
            let completion_handle = backend.tokio_handle.clone();
            let mut completion_task = AbortOnDrop(completion_handle.spawn(async move {
                let tokens = pending_flow
                    .wait_and_exchange(cancel_for_task, std::time::Duration::from_secs(300))
                    .await
                    .map_err(|err| microsoft_sign_in_error(&err))?;
                backend
                    .finish_microsoft_sign_in(account_id, email_hint, scopes, client_config, tokens)
                    .await
            }));
            let completion = Box::pin(async move {
                match (&mut completion_task.0).await {
                    Ok(outcome) => outcome,
                    Err(_) => Err(BackendError::Failed(
                        "Microsoft sign-in was cancelled".to_string(),
                    )),
                }
            });
            Ok(MicrosoftOAuthSession {
                authorize_url,
                cancel,
                completion,
            })
        }));
        Box::pin(async move {
            match (&mut start_task.0).await {
                Ok(outcome) => outcome,
                Err(_) => Err(BackendError::Failed(
                    "Microsoft sign-in was cancelled".to_string(),
                )),
            }
        })
    }

    fn add_microsoft_oauth_account_with_services(
        &self,
        display_name: String,
        email: String,
        mut credentials: MicrosoftOAuthCredentials,
        services: GoogleSignInServices,
    ) -> Result<Account, BackendError> {
        if services.is_empty() {
            return Err(BackendError::Failed(
                "Choose at least Mail or Calendar to connect.".to_string(),
            ));
        }
        let email = email.trim().to_string();
        if email.is_empty() {
            return Err(BackendError::Failed(
                "Enter a Microsoft email address.".to_string(),
            ));
        }
        let connected = self.store.list_accounts().map_err(map_store_err)?;
        reject_duplicate_account(&connected, &email)?;
        let accent = ACCOUNT_ACCENT_PALETTE[connected.len() % ACCOUNT_ACCENT_PALETTE.len()];
        let account_id = AccountId::new_v7();
        let trimmed_name = display_name.trim();
        let (display_name, send_as_name) = if trimmed_name.is_empty() {
            (email.clone(), None)
        } else {
            let name = trimmed_name.to_string();
            let send_as = (!trimmed_name.eq_ignore_ascii_case(&email)).then(|| name.clone());
            (name, send_as)
        };
        let account = Account {
            id: account_id,
            provider: ProviderKind::MicrosoftGraph,
            primary_email: email.clone(),
            display_name,
            accent_color_hex: accent,
            mail_sync_cursor: SyncCursor::None,
            mail_capabilities: ProviderCapabilities::microsoft_graph_default(),
            cal_capabilities: CalendarCapabilities::microsoft_graph_default(),
            settings: AccountSettings {
                mail_enabled: services.mail,
                send_as_name,
                ..AccountSettings::default()
            },
            created_at: Utc::now(),
        };
        credentials.mail_enabled = services.mail;
        credentials.calendar_enabled = services.calendar;
        if credentials
            .graph_base_url
            .as_deref()
            .is_none_or(|url| url.trim().is_empty())
        {
            credentials.graph_base_url = Some(self.microsoft().graph_base_url);
        }

        self.save_microsoft_oauth(account_id, &credentials)?;
        self.store.upsert_account(&account).map_err(map_store_err)?;
        if let Ok(mut guard) = self.sync_states.write() {
            guard.insert(account_id, SyncState::Idle);
        }
        self.run_registration_hook(
            &account,
            &password_free_request(&account, AccountServers::default()),
        )?;
        self.store
            .publish_dirty(DirtyEvent::CollectionsChanged { account_id });
        Ok(account)
    }

    fn attach_microsoft_oauth_services(
        &self,
        account_id: AccountId,
        mut credentials: MicrosoftOAuthCredentials,
        services: GoogleSignInServices,
    ) -> Result<(), BackendError> {
        if services.is_empty() {
            return Err(BackendError::Failed(
                "Choose at least Mail or Calendar to connect.".to_string(),
            ));
        }
        let mut account = self
            .store
            .get_account(account_id)
            .map_err(map_store_err)?
            .ok_or_else(|| BackendError::NotFound("This account was removed.".to_string()))?;
        let existing = self.saved_microsoft_oauth(account_id)?;
        let keep_mail = existing.as_ref().is_some_and(|creds| creds.mail_enabled);
        let keep_calendar = existing
            .as_ref()
            .is_some_and(|creds| creds.calendar_enabled);

        credentials.mail_enabled = services.mail || keep_mail;
        credentials.calendar_enabled = services.calendar || keep_calendar;
        if credentials
            .graph_base_url
            .as_deref()
            .is_none_or(|url| url.trim().is_empty())
        {
            credentials.graph_base_url = existing
                .as_ref()
                .and_then(|creds| creds.graph_base_url.clone())
                .or_else(|| Some(self.microsoft().graph_base_url));
        }

        if services.mail && !account.settings.mail_enabled {
            account.settings.mail_enabled = true;
            self.store
                .set_account_settings(account_id, &account.settings)
                .map_err(map_store_err)?;
        }

        self.save_microsoft_oauth(account_id, &credentials)?;
        self.set_sync_state(account_id, SyncState::Idle);
        match self.coordinator_handles(Some(account_id)).pop() {
            Some(handle) => {
                let connection = self.coordinator_connection_for_account(&account)?;
                self.tokio_handle.spawn(async move {
                    if let Err(err) = handle.reconfigure(connection).await {
                        tracing::error!(
                            error = %err,
                            "could not reconfigure account with Microsoft OAuth"
                        );
                    }
                });
            }
            None => {
                self.run_registration_hook(
                    &account,
                    &password_free_request(&account, AccountServers::default()),
                )?;
            }
        }
        self.store
            .publish_dirty(DirtyEvent::CollectionsChanged { account_id });
        Ok(())
    }

    fn disconnect_microsoft_calendar_oauth(
        &self,
        account_id: AccountId,
    ) -> Result<(), BackendError> {
        let account = self
            .store
            .get_account(account_id)
            .map_err(map_store_err)?
            .ok_or_else(|| BackendError::NotFound("This account was removed.".to_string()))?;
        if !account.settings.mail_enabled {
            return Err(BackendError::Failed(
                "Remove the account instead, or connect Mail first.".to_string(),
            ));
        }
        let Some(mut creds) = self.saved_microsoft_oauth(account_id)? else {
            return Err(BackendError::NotFound(
                "No Microsoft sign-in is saved for this account.".to_string(),
            ));
        };
        creds.calendar_enabled = false;
        self.save_microsoft_oauth(account_id, &creds)?;

        match self.coordinator_handles(Some(account_id)).pop() {
            Some(handle) => {
                let connection = self.coordinator_connection_for_account(&account)?;
                let store = self.store.clone();
                self.tokio_handle.spawn(async move {
                    if let Err(err) = handle.reconfigure(connection).await {
                        tracing::error!(
                            error = %err,
                            "could not disconnect Microsoft Calendar OAuth"
                        );
                    }
                    if let Err(err) = store.delete_account_calendars(account_id) {
                        tracing::error!(error = %err, "could not remove calendars");
                    }
                });
            }
            None => {
                self.store
                    .delete_account_calendars(account_id)
                    .map_err(map_store_err)?;
            }
        }
        self.store
            .publish_dirty(DirtyEvent::CollectionsChanged { account_id });
        Ok(())
    }

    fn disconnect_microsoft_mail_oauth(&self, account_id: AccountId) -> Result<(), BackendError> {
        let mut account = self
            .store
            .get_account(account_id)
            .map_err(map_store_err)?
            .ok_or_else(|| BackendError::NotFound("This account was removed.".to_string()))?;
        let Some(mut creds) = self.saved_microsoft_oauth(account_id)? else {
            return Err(BackendError::NotFound(
                "No Microsoft sign-in is saved for this account.".to_string(),
            ));
        };
        if !creds.calendar_enabled {
            return Err(BackendError::Failed(
                "Remove the account instead, or connect Calendar first.".to_string(),
            ));
        }
        let pending_mail = self
            .store
            .list_pending_mail_outbox(account_id)
            .map_err(map_store_err)?;
        if !pending_mail.is_empty() {
            return Err(BackendError::Failed(
                "A message is still sending. Try again in a moment.".to_string(),
            ));
        }

        creds.mail_enabled = false;
        self.save_microsoft_oauth(account_id, &creds)?;
        account.settings.mail_enabled = false;
        self.store
            .set_account_settings(account_id, &account.settings)
            .map_err(map_store_err)?;
        self.store
            .delete_account_mail(account_id)
            .map_err(map_store_err)?;

        if let Some(handle) = self.coordinator_handles(Some(account_id)).pop() {
            let connection = self.coordinator_connection_for_account(&account)?;
            let store = self.store.clone();
            self.tokio_handle.spawn(async move {
                if let Err(err) = handle.reconfigure(connection).await {
                    tracing::error!(error = %err, "could not disconnect Microsoft Mail OAuth");
                }
                if store
                    .get_account(account_id)
                    .ok()
                    .flatten()
                    .is_some_and(|acc| !acc.settings.mail_enabled)
                    && let Err(err) = store.delete_account_mail(account_id)
                {
                    tracing::error!(error = %err, "could not purge disconnected account mail");
                }
            });
        }
        self.store
            .publish_dirty(DirtyEvent::CollectionsChanged { account_id });
        Ok(())
    }

    fn account_sync_details(&self) -> HashMap<AccountId, AccountSyncDetails> {
        let last_synced_at = self
            .last_synced_at
            .read()
            .map(|guard| guard.clone())
            .unwrap_or_default();
        self.accounts()
            .into_iter()
            .map(|account| {
                let mail = self.store.list_pending_mail_outbox(account.id);
                let calendar = self.store.list_pending_calendar_outbox(account.id);
                let details = AccountSyncDetails {
                    last_synced_at: last_synced_at.get(&account.id).copied(),
                    pending_changes: mail.map_or(0, |changes| changes.len())
                        + calendar.map_or(0, |changes| changes.len()),
                };
                (account.id, details)
            })
            .collect()
    }

    fn unread_inbox_count(&self) -> usize {
        self.store
            .count_unread_inbox_threads()
            .unwrap_or_else(|err| {
                tracing::warn!(error = %err, "could not count unread threads");
                0
            })
    }

    fn stage_attachment_for_preview(
        &self,
        attachment_id: AttachmentId,
    ) -> Result<StagedAttachmentPreview, BackendError> {
        let att_id_str = attachment_id.to_string();
        let row = self
            .store
            .read_pool()
            .with_conn(|conn| {
                let mut stmt = conn.prepare(
                    "SELECT a.filename, a.mime_type, a.local_cache_relpath, m.account_id, m.raw_eml_relpath, a.remote_part_id, m.id
                     FROM attachments a
                     JOIN messages m ON m.id = a.message_id
                     WHERE a.id = ?1",
                )?;
                let mut rows = stmt.query([&att_id_str])?;
                let Some(r) = rows.next()? else {
                    return Ok(None);
                };
                Ok(Some(StoredAttachment {
                    filename: r.get(0)?,
                    mime_type: r.get(1)?,
                    local_cache_relpath: r.get(2)?,
                    account_id: r.get(3)?,
                    raw_eml_relpath: r.get(4)?,
                    part_id: r.get(5)?,
                    message_id: r.get(6)?,
                }))
            })
            .map_err(map_store_err)?
            .ok_or_else(|| BackendError::NotFound(attachment_id.to_string()))?;
        let corrupt = |id: &str| BackendError::Failed(format!("invalid id {id}"));
        let account_id: AccountId = row
            .account_id
            .parse()
            .map_err(|_| corrupt(&row.account_id))?;
        let message_id: MessageId = row
            .message_id
            .parse()
            .map_err(|_| corrupt(&row.message_id))?;
        let nfc_filename = normalize_filename_nfc(&row.filename);
        let preview = |local_path| StagedAttachmentPreview {
            attachment_id,
            nfc_filename: nfc_filename.clone(),
            mime_type: row.mime_type.clone(),
            local_path,
        };

        let stored_file = row
            .local_cache_relpath
            .as_deref()
            .and_then(|relpath| self.store.blobs().resolve_path(relpath).ok())
            .filter(|path| path.exists());
        if let Some(path) = &stored_file {
            let name_is_nfc = path
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n == nfc_filename);
            if name_is_nfc {
                return Ok(preview(path.clone()));
            }
        }

        let from_file = stored_file.and_then(|path| std::fs::read(path).ok());
        let from_source = || {
            let raw = self
                .store
                .blobs()
                .read_raw_eml(row.raw_eml_relpath.as_deref()?, None)
                .ok()?;
            let parsed = parse_mime_message(&raw).ok()?;
            let found = parsed.find_attachment(&row.part_id, &nfc_filename)?;
            Some(found.bytes.clone())
        };
        let bytes = match from_file.or_else(from_source) {
            Some(bytes) => bytes,
            None => {
                let part = RemoteAttachmentRef {
                    part_id: row.part_id.clone(),
                    filename: nfc_filename.clone(),
                };
                self.ask_server(account_id, move |handle| async move {
                    handle.fetch_attachment(message_id, part).await
                })?
            }
        };
        let relpath = keep_attachment(
            &self.store,
            account_id,
            attachment_id,
            &nfc_filename,
            &bytes,
        )
        .map_err(map_store_err)?;
        let path = self
            .store
            .blobs()
            .resolve_path(&relpath)
            .map_err(map_store_err)?;
        Ok(preview(path))
    }

    fn display_timezone(&self) -> Tz {
        if let Some(tz) = self.display_tz_override {
            return tz;
        }
        let primary_tz = self
            .store
            .list_calendars(None)
            .ok()
            .and_then(|cals| cals.into_iter().find(|c| c.is_primary))
            .map(|c| c.timezone_iana);
        resolve_display_timezone(primary_tz.as_deref())
    }

    fn set_power_focus(&self, state: PowerFocusState) {
        if let Ok(mut guard) = self.power_focus.write() {
            *guard = state;
        }
        for handle in self.coordinator_handles(None) {
            self.tokio_handle.spawn(async move {
                let _ = handle.set_power_focus(state).await;
            });
        }
    }

    fn notify_system_wake(&self) {
        if let Ok(mut guard) = self.sleep_wake_senders.write() {
            guard.retain(|tx| match tx.try_send(()) {
                Ok(()) | Err(async_channel::TrySendError::Full(_)) => true,
                Err(async_channel::TrySendError::Closed(_)) => false,
            });
        }
        for handle in self.coordinator_handles(None) {
            self.tokio_handle.spawn(async move {
                let _ = handle.sync_now().await;
            });
        }
    }

    fn sync_states(&self) -> HashMap<AccountId, SyncState> {
        self.sync_states
            .read()
            .map(|guard| guard.clone())
            .unwrap_or_default()
    }

    fn subscribe_dirty(&self) -> async_channel::Receiver<DirtyEvent> {
        self.store.subscribe_dirty()
    }

    fn reset_all_local_data(&self) -> BoxFuture<'static, Result<(), BackendError>> {
        let backend = self.clone();
        Box::pin(async move {
            backend.stop_all_coordinators().await;

            let accounts = backend.store.list_accounts().map_err(map_store_err)?;
            let vault = backend.store.vault();
            for account in &accounts {
                for key in [
                    imap_password_key(account.id),
                    smtp_password_key(account.id),
                    caldav_password_key(account.id),
                    microsoft_oauth_key(account.id),
                    endpoints_key(account.id),
                ] {
                    vault.delete_secret(&key).map_err(map_store_err)?;
                }
                vault
                    .delete_caldav_oauth(account.id)
                    .map_err(map_store_err)?;
            }

            backend.ai.reset().map_err(map_store_err)?;

            let removed_ids = backend.store.wipe_all_local_data().map_err(map_store_err)?;

            let data_dir = backend
                .store
                .blobs()
                .root()
                .parent()
                .map(std::path::Path::to_path_buf);
            if let Some(dir) = data_dir {
                let prefs_path = dir.join(crate::preferences::PREFERENCES_FILE_NAME);
                if prefs_path.exists()
                    && let Ok(bytes) =
                        serde_json::to_vec_pretty(&crate::preferences::Preferences::default())
                {
                    let _ = std::fs::write(&prefs_path, bytes);
                }
                let sig_path = dir.join(SIGNATURE_TEMPLATES_FILE_NAME);
                if sig_path.exists() {
                    let _ = write_signature_templates(&sig_path, &[]);
                }
            }

            if let Ok(mut guard) = backend.sync_states.write() {
                guard.clear();
            }
            if let Ok(mut guard) = backend.last_synced_at.write() {
                guard.clear();
            }
            if let Ok(mut guard) = backend.remote_searches.lock() {
                guard.found.clear();
                guard.running = None;
            }
            if let Ok(mut guard) = backend.downloads.lock() {
                guard.clear();
            }
            if let Ok(mut guard) = backend.alarm_files.lock() {
                guard.clear();
            }
            if let Ok(mut guard) = backend.occurrences_extended_on.lock() {
                *guard = None;
            }
            if removed_ids.is_empty() {
                backend.store.publish_dirty(DirtyEvent::CollectionsChanged {
                    account_id: AccountId::new_v7(),
                });
            }
            Ok(())
        })
    }

    fn clear_local_sync_cache(&self) -> BoxFuture<'static, Result<(), BackendError>> {
        let backend = self.clone();
        Box::pin(async move {
            // Stopping the sync first would interrupt the very upload that the user must wait for.
            let details = backend.account_sync_details();
            if details.values().any(|account| account.pending_changes > 0) {
                return Err(BackendError::Failed(CACHE_HAS_PENDING_CHANGES.to_string()));
            }
            backend.stop_all_coordinators().await;

            let cleared = backend.store.clear_local_sync_cache();
            if let Ok(account_ids) = &cleared {
                if let Ok(mut guard) = backend.last_synced_at.write() {
                    guard.clear();
                }
                if let Ok(mut guard) = backend.remote_searches.lock() {
                    guard.found.clear();
                    guard.running = None;
                }
                if let Ok(mut guard) = backend.downloads.lock() {
                    guard.clear();
                }
                if let Ok(mut guard) = backend.alarm_files.lock() {
                    guard.clear();
                }
                if let Ok(mut guard) = backend.occurrences_extended_on.lock() {
                    *guard = None;
                }
                if let Ok(mut guard) = backend.sync_states.write() {
                    for id in account_ids {
                        guard.insert(*id, SyncState::Idle);
                    }
                }
            }

            let accounts = backend.store.list_accounts().map_err(map_store_err)?;
            for account in accounts {
                match backend
                    .spawn_saved_imap_caldav_coordinator(&account, CoordinatorConfig::default())
                {
                    Ok(handle) => {
                        let _ = handle.sync_now().await;
                    }
                    Err(err) => {
                        tracing::debug!(
                            account_id = %account.id,
                            error = %err,
                            "skipped restarting coordinator after local cache clear"
                        );
                    }
                }
            }
            match cleared {
                Ok(_) => Ok(()),
                // A change was made after the check above.
                Err(StoreError::InvalidState(_)) => {
                    Err(BackendError::Failed(CACHE_HAS_PENDING_CHANGES.to_string()))
                }
                Err(err) => Err(map_store_err(err)),
            }
        })
    }

    fn rebuild_email_ast_cache(&self) -> Result<usize, BackendError> {
        self.store.rebuild_email_ast_cache().map_err(map_store_err)
    }

    fn developer_diagnostics(&self) -> DeveloperDiagnostics {
        let counts = self.store.storage_diagnostics().unwrap_or_default();
        let sync_states = self.sync_states();
        let coordinators = self
            .coordinators
            .read()
            .map(|guard| guard.clone())
            .unwrap_or_default();
        let accounts = self
            .accounts()
            .into_iter()
            .map(|account| {
                let push_mode = coordinators
                    .get(&account.id)
                    .map(CoordinatorHandle::push_transport_mode)
                    .unwrap_or(PushTransportMode::PollingFallback);
                let sync_state = sync_states
                    .get(&account.id)
                    .cloned()
                    .unwrap_or(SyncState::Idle);
                AccountTransportDiagnostic {
                    account_id: account.id,
                    provider: account.provider,
                    push_mode,
                    sync_state,
                }
            })
            .collect();
        let data_dir = self
            .store
            .blobs()
            .root()
            .parent()
            .map(std::path::Path::to_path_buf);

        DeveloperDiagnostics {
            is_alpha_build: default_is_alpha_build(),
            app_version: running_app_version(),
            data_dir,
            sqlite_bytes: self.store.sqlite_bytes(),
            blobs_bytes: self.store.blobs().total_bytes(),
            total_messages: counts.total_messages,
            hydrated_messages: counts.hydrated_messages,
            header_only_messages: counts.header_only_messages,
            pending_outbox_mutations: counts.pending_outbox_mutations,
            accounts,
        }
    }

    fn ai_settings(&self) -> AiSettings {
        self.ai.settings()
    }

    fn save_ai_settings(&self, settings: &AiSettings) -> Result<(), BackendError> {
        self.ai.update_settings(settings).map_err(map_store_err)
    }

    fn save_ai_key(&self, name: &str, key: SecretString) -> Result<(), BackendError> {
        self.ai.save_api_key(name, key).map_err(map_store_err)
    }

    fn has_ai_key(&self, name: &str) -> Result<bool, BackendError> {
        self.ai.has_credential(name).map_err(map_store_err)
    }

    fn clear_ai_key(&self, name: &str) -> Result<(), BackendError> {
        self.ai.clear_credential(name).map_err(map_store_err)
    }

    fn chatgpt_account(&self) -> Result<ChatGptAccountStatus, AiError> {
        self.ai.chatgpt_account_status()
    }

    fn begin_chatgpt_sign_in(&self) -> AiAnswer<ChatGptSignInSession> {
        let ai = self.ai.clone();
        let runtime = self.tokio_handle.clone();
        answer_on(&self.tokio_handle, async move {
            let sign_in = ai.begin_chatgpt_sign_in().await?;
            Ok(ChatGptSignInSession {
                authorize_url: sign_in.authorize_url().to_string(),
                completion: answer_on(&runtime, sign_in.complete_async(CHATGPT_SIGN_IN_TIMEOUT)),
            })
        })
    }

    fn sign_out_of_chatgpt(&self) -> Result<(), AiError> {
        self.ai.sign_out_chatgpt()
    }

    fn check_ai_provider(&self) -> AiAnswer<ProviderAvailability> {
        let ai = self.ai.clone();
        answer_on(&self.tokio_handle, async move {
            ai.probe_active_provider().await
        })
    }

    fn list_ai_models(&self) -> AiAnswer<Vec<AiModelInfo>> {
        let ai = self.ai.clone();
        answer_on(&self.tokio_handle, async move { ai.list_models().await })
    }

    fn ask_ai(
        &self,
        session: AiChatSession,
        question: ChatQuestion,
        context: AiWorkspaceContext,
    ) -> Result<ChatTurnStream, AiError> {
        if !self.offers_ai_chat() {
            return Err(AiError::Disabled);
        }
        let images = question.images.into_iter().map(|image| {
            ChatImageAttachment::from_bytes(image.filename, &image.media_type, &image.bytes)
        });
        let images = images.collect::<Result<Vec<_>, _>>()?;
        let _runtime = self.tokio_handle.enter();
        self.ai
            .run_sidebar_chat_turn_with_images(session, question.text, images, context)
    }

    fn latest_ai_chat(&self) -> Result<Option<PersistedChatSession>, BackendError> {
        if !self.offers_ai_chat() {
            return Ok(None);
        }
        self.ai.load_latest_chat_session().map_err(map_store_err)
    }

    fn save_ai_chat(&self, chat: &PersistedChatSession) -> Result<(), BackendError> {
        if !self.offers_ai_chat() {
            return Err(BackendError::Failed("AI Chat is off".to_string()));
        }
        self.ai.save_chat_session(chat).map_err(map_store_err)
    }

    fn delete_ai_chat(&self, id: &str) -> Result<(), BackendError> {
        self.ai.delete_chat_session(id).map_err(map_store_err)
    }

    fn clear_ai_history(&self) -> Result<(), BackendError> {
        self.ai.sessions().wipe_all().map_err(map_store_err)
    }

    fn summarize_thread(&self, thread_id: ThreadId) -> AiAnswer<ThreadCatchUpBrief> {
        let ai = self.ai.clone();
        answer_on(&self.tokio_handle, async move {
            ai.summarize_thread(thread_id).await
        })
    }

    fn extract_event(&self, message_id: MessageId) -> AiAnswer<ExtractedCalendarDraft> {
        let ai = self.ai.clone();
        let tz = self.display_timezone();
        answer_on(&self.tokio_handle, async move {
            ai.extract_calendar_event_from_message(message_id, Utc::now(), tz.name())
                .await
        })
    }

    fn compile_search(&self, phrase: String) -> AiAnswer<CompiledMailSearch> {
        let ai = self.ai.clone();
        let now = Utc::now().with_timezone(&self.display_timezone());
        answer_on(&self.tokio_handle, async move {
            ai.compile_natural_search(&phrase, now).await
        })
    }

    fn draft_ai_reply(&self, thread_id: ThreadId, intent: String) -> AiAnswer<ComposeDraft> {
        let ai = self.ai.clone();
        answer_on(&self.tokio_handle, async move {
            ai.draft_reply(thread_id, &intent, false, None).await
        })
    }

    fn rewrite_text(
        &self,
        text: String,
        surroundings: Option<String>,
        transform: RewriteTransform,
    ) -> AiAnswer<RewrittenText> {
        let ai = self.ai.clone();
        answer_on(&self.tokio_handle, async move {
            ai.rewrite_selection(&text, surroundings.as_deref(), transform)
                .await
        })
    }
}

impl SqliteMailUiBackend {
    fn offers_ai_chat(&self) -> bool {
        let settings = self.ai.settings();
        settings.is_capability_enabled(AiCapability::SidebarChat)
    }

    async fn stop_all_coordinators(&self) {
        let handles: Vec<CoordinatorHandle> = self
            .coordinators
            .write()
            .map(|mut guard| guard.drain().map(|(_, handle)| handle).collect())
            .unwrap_or_default();
        let joins: Vec<tokio::task::JoinHandle<()>> = self
            .coordinator_joins
            .lock()
            .map(|mut guard| guard.drain().map(|(_, join)| join).collect())
            .unwrap_or_default();

        for handle in handles {
            let _ = handle.shutdown().await;
        }
        for mut join in joins {
            if tokio::time::timeout(std::time::Duration::from_secs(2), &mut join)
                .await
                .is_err()
            {
                join.abort();
            }
        }
    }
}

fn should_upgrade_account_to_google_api(store: &PimStore, account: &Account) -> bool {
    if account.provider != ProviderKind::ImapSmtpCalDav {
        return false;
    }
    let Some(oauth) = store.vault().get_caldav_oauth(account.id).ok().flatten() else {
        return false;
    };
    oauth.mail_xoauth2 || !account.settings.mail_enabled
}

fn gmail_servers() -> AccountServers {
    MailProvider::Gmail.servers("", AddressDomain::ProviderOwned)
}

/// Names are compared and searched composed. macOS hands over decomposed Hangul in places.
fn composed_name(raw: &str) -> String {
    raw.trim().nfc().collect()
}

/// Whether the account is only called by its address. "Min" for min@gmail.com is a name.
fn is_unnamed(account: &Account) -> bool {
    let name = account.display_name.trim();
    let email = account.primary_email.trim();
    let mailbox = email.split('@').next().unwrap_or_default();
    name.is_empty() || name.eq_ignore_ascii_case(email) || name == mailbox
}

fn password_free_request(account: &Account, servers: AccountServers) -> ImapCalDavAccountRequest {
    ImapCalDavAccountRequest {
        display_name: account.display_name.clone(),
        send_as_name: account.settings.send_as_name.clone(),
        email: account.primary_email.clone(),
        username: servers.username,
        imap_host: servers.imap_host,
        imap_port: servers.imap_port,
        smtp_host: servers.smtp_host,
        smtp_port: servers.smtp_port,
        caldav_url: servers.caldav_url,
        app_password: String::new(),
    }
}

fn canonical_google_email(raw: &str) -> String {
    let normalized = raw.trim().to_ascii_lowercase();
    let Some((local, domain)) = normalized.split_once('@') else {
        return normalized;
    };
    if matches!(domain, "gmail.com" | "googlemail.com") {
        let nodots: String = local.chars().filter(|ch| *ch != '.').collect();
        format!("{nodots}@gmail.com")
    } else {
        normalized
    }
}

fn same_google_account(a: &str, b: &str) -> bool {
    canonical_google_email(a) == canonical_google_email(b)
}

fn google_sign_in_error(err: &ConnectorError) -> BackendError {
    tracing::warn!(error = %err, "Google sign-in did not finish");
    BackendError::Failed(google_sign_in_problem(err))
}

fn google_connection_error(err: &ConnectionProbeError) -> BackendError {
    BackendError::Failed(google_connection_problem(err))
}

fn microsoft_sign_in_error(err: &ConnectorError) -> BackendError {
    tracing::warn!(error = %err, "Microsoft sign-in did not finish");
    BackendError::Failed(microsoft_sign_in_problem(err))
}

/// What the store reports is for the log. The user learns what it means for them.
fn map_store_err(err: StoreError) -> BackendError {
    match err {
        StoreError::NotFound { kind, id } => {
            tracing::warn!(kind, %id, "the mailbox does not have this item");
            BackendError::NotFound("That item is no longer here.".to_string())
        }
        StoreError::Series(err) => rejected(err),
        StoreError::ReadOnlyCalendar => BackendError::Failed(err.to_string()),
        other => {
            tracing::error!(error = %other, "the mailbox refused a request");
            BackendError::Failed("Pigeon couldn't save that change. Try again.".to_string())
        }
    }
}

fn invite_link_to_banner(
    link: &InviteLink,
    self_rsvp: Option<pigeon_core::model::RsvpStatus>,
) -> CalendarInviteBanner {
    CalendarInviteBanner {
        ical_uid: link.ical_uid.clone(),
        summary: link.snapshot_summary.clone(),
        start_utc: link.snapshot_start,
        end_utc: link.snapshot_end,
        organizer: link
            .organizer_email
            .as_ref()
            .map(|email| EmailAddress::new(None::<String>, email.clone())),
        location: None,
        conference_url: None,
        method: link.itip_method,
        self_rsvp,
    }
}

fn load_message_ast(
    store: &PimStore,
    message: &Message,
    attachments: &[AttachmentMeta],
    banner: Option<CalendarInviteBanner>,
) -> EmailAst {
    if let Some(relpath) = &message.sanitized_html_relpath
        && relpath.ends_with(".ast.json")
        && let Ok(mut ast) = store.blobs().read_email_ast(relpath)
    {
        if ast.calendar_banner.is_none() {
            ast.calendar_banner = banner;
        }
        return ast;
    }

    if let Some(raw_relpath) = &message.raw_eml_relpath
        && let Ok(raw_bytes) = store.blobs().read_raw_eml(raw_relpath, None)
        && let Ok(parsed) = parse_mime_message(&raw_bytes)
    {
        let mut known_cids: BTreeSet<String> = parsed.cid_map.keys().cloned().collect();
        for att in attachments {
            if att.message_id == message.id
                && let Some(cid) = att.content_id.as_deref()
            {
                let normalized = cid
                    .trim()
                    .trim_matches(|ch| ch == '<' || ch == '>')
                    .to_ascii_lowercase();
                if !normalized.is_empty() {
                    known_cids.insert(normalized);
                }
            }
        }
        return build_email_ast(&EmailBodyInput {
            html: parsed.text_html.as_deref(),
            plain_text: parsed.text_plain.as_deref(),
            known_cids: &known_cids,
            calendar_banner: banner,
        });
    }

    let fallback_text = if !message.plain_search_text.is_empty() {
        message.plain_search_text.as_str()
    } else {
        message.novel_snippet.as_str()
    };
    build_email_ast(&EmailBodyInput {
        html: None,
        plain_text: Some(fallback_text),
        known_cids: &BTreeSet::new(),
        calendar_banner: banner,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use pigeon_store::MemoryCredentialVault;

    fn test_backend() -> (
        SqliteMailUiBackend,
        tokio::runtime::Runtime,
        tempfile::TempDir,
    ) {
        let dir = tempfile::tempdir().expect("tempdir");
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("tokio runtime");
        let vault: Arc<dyn pigeon_store::CredentialVault> = Arc::new(MemoryCredentialVault::new());
        let config = pigeon_store::StoreConfig::new(
            dir.path().join("pim.sqlite3"),
            dir.path().join("blobs"),
        );
        let store = PimStore::open(config, vault).expect("open store");
        let backend = SqliteMailUiBackend::new(store, rt.handle().clone());
        (backend, rt, dir)
    }

    #[test]
    fn google_calendar_oauth_attach_startup_and_disconnect() {
        let (backend, _rt, _dir) = test_backend();
        let account = backend
            .add_imap_caldav_account(ImapCalDavAccountRequest {
                display_name: "Ada".to_string(),
                send_as_name: None,
                email: "ada@gmail.com".to_string(),
                username: None,
                imap_host: "imap.gmail.com".to_string(),
                imap_port: 993,
                smtp_host: "smtp.gmail.com".to_string(),
                smtp_port: 465,
                caldav_url: None,
                app_password: "abcd efgh ijkl mnop".to_string(),
            })
            .expect("add account");

        assert!(!backend.has_google_calendar_oauth(account.id));
        assert!(
            backend
                .saved_connection(&account)
                .expect("saved connection")
                .calendar
                .is_none()
        );

        backend
            .attach_google_calendar_oauth(
                account.id,
                CalDavOAuthCredentials {
                    client_id: "test-google-desktop-client-id".to_string(),
                    client_secret: Some("test-desktop-secret".to_string()),
                    refresh_token: "refresh-token-123".to_string(),
                    access_token: Some("access-token-123".to_string()),
                    expires_at: Some(Utc::now() + Duration::hours(1)),
                    mail_xoauth2: false,
                },
            )
            .expect("attach oauth");

        assert!(backend.has_google_calendar_oauth(account.id));
        assert!(!backend.has_google_mail_oauth(account.id));
        let servers = backend.account_servers(account.id).expect("servers");
        assert_eq!(
            servers.caldav_url.as_deref(),
            Some("https://apidata.googleusercontent.com/caldav/v2/ada%40gmail.com/user")
        );

        let startup_conn = backend
            .saved_connection(&account)
            .expect("startup connection");
        assert!(matches!(
            startup_conn.mail.expect("mail connection"),
            SavedMailConnection::ImapSmtp(_, ImapAuth::Login { .. })
        ));
        assert!(matches!(
            startup_conn
                .calendar
                .expect("google calendar api connection"),
            SavedCalendarConnection::GoogleCalendarApi { .. }
        ));

        backend
            .disconnect_google_calendar_oauth(account.id)
            .expect("disconnect oauth");
        assert!(!backend.has_google_calendar_oauth(account.id));
        assert!(
            backend
                .account_servers(account.id)
                .expect("servers")
                .caldav_url
                .is_none()
        );
        assert!(
            backend
                .saved_connection(&account)
                .expect("saved connection")
                .calendar
                .is_none()
        );
    }

    #[test]
    fn full_google_oauth_startup_reconstructs_shared_xoauth2_and_caldav_with_app_password_fallback()
    {
        let (backend, _rt, _dir) = test_backend();
        let account = backend
            .add_google_oauth_account(
                "Grace Hopper".to_string(),
                "grace@gmail.com".to_string(),
                CalDavOAuthCredentials {
                    client_id: "test-google-desktop-client-id".to_string(),
                    client_secret: Some("test-desktop-secret".to_string()),
                    refresh_token: "refresh-token-full".to_string(),
                    access_token: Some("access-token-full".to_string()),
                    expires_at: Some(Utc::now() + Duration::hours(1)),
                    mail_xoauth2: true,
                },
            )
            .expect("add full google oauth account");

        assert_eq!(account.provider, ProviderKind::GoogleApi);
        assert!(backend.has_google_calendar_oauth(account.id));
        assert!(backend.has_google_mail_oauth(account.id));

        let startup_conn = backend
            .saved_connection(&account)
            .expect("startup connection without app password");
        assert!(matches!(
            startup_conn.mail.expect("gmail api connection"),
            SavedMailConnection::GmailApi(_)
        ));
        assert!(matches!(
            startup_conn
                .calendar
                .expect("google calendar api connection"),
            SavedCalendarConnection::GoogleCalendarApi { .. }
        ));

        let updated = backend
            .update_imap_caldav_account(
                account.id,
                ImapCalDavAccountRequest {
                    display_name: "Grace Hopper".to_string(),
                    send_as_name: None,
                    email: "grace@gmail.com".to_string(),
                    username: None,
                    imap_host: "imap.gmail.com".to_string(),
                    imap_port: 993,
                    smtp_host: "smtp.gmail.com".to_string(),
                    smtp_port: 465,
                    caldav_url: Some(
                        "https://apidata.googleusercontent.com/caldav/v2/grace%40gmail.com/user"
                            .to_string(),
                    ),
                    app_password: "abcd efgh ijkl mnop".to_string(),
                },
            )
            .expect("fallback to app password");

        assert_eq!(updated.provider, ProviderKind::ImapSmtpCalDav);
        assert!(!backend.has_google_mail_oauth(account.id));
        assert!(backend.has_google_calendar_oauth(account.id));
        let fallback_conn = backend
            .saved_connection(&updated)
            .expect("fallback connection");
        assert!(matches!(
            fallback_conn.mail.expect("mail connection"),
            SavedMailConnection::ImapSmtp(_, ImapAuth::Login { .. })
        ));
        assert!(matches!(
            fallback_conn.calendar.expect("calendar still oauth"),
            SavedCalendarConnection::GoogleCalendarApi { .. }
        ));
    }

    #[test]
    fn start_google_calendar_oauth_starts_loopback_and_cancels_cleanly() {
        let (backend, rt, _dir) = test_backend();
        let session = rt
            .block_on(
                backend.start_google_calendar_oauth(GoogleCalendarOAuthRequest {
                    account_id: None,
                    email: "ada@gmail.com".to_string(),
                    custom_client: Some(GoogleOAuthClientConfig::new(
                        "test-google-desktop-client-id",
                        Some("test-desktop-secret".to_string()),
                    )),
                    scopes: GoogleOAuthScopes::MailAndCalendar,
                }),
            )
            .expect("start loopback flow");

        assert!(session.authorize_url.contains("code_challenge_method=S256"));
        assert!(
            session
                .authorize_url
                .contains("https%3A%2F%2Fwww.googleapis.com%2Fauth%2Fgmail.modify")
        );
        assert!(
            session
                .authorize_url
                .contains("https%3A%2F%2Fwww.googleapis.com%2Fauth%2Fgmail.send")
        );
        assert!(
            session
                .authorize_url
                .contains("https%3A%2F%2Fwww.googleapis.com%2Fauth%2Fgmail.settings.basic")
        );
        assert!(
            session
                .authorize_url
                .contains("https%3A%2F%2Fwww.googleapis.com%2Fauth%2Fcalendar")
        );
        assert!(session.authorize_url.contains("login_hint=ada%40gmail.com"));

        session.cancel.cancel();
        let err = rt
            .block_on(session.completion)
            .expect_err("cancelled flow should return error");
        assert!(err.message().contains("cancelled"), "got: {err}");
    }

    #[test]
    fn google_service_modes_upgrades_and_disconnects_preserve_tokens() {
        let (backend, rt, _dir) = test_backend();
        let sample_creds = |mail_xoauth2| CalDavOAuthCredentials {
            client_id: "test-google-desktop-client-id".to_string(),
            client_secret: Some("test-desktop-secret".to_string()),
            refresh_token: "refresh-token-service".to_string(),
            access_token: Some("access-token-service".to_string()),
            expires_at: Some(Utc::now() + Duration::hours(1)),
            mail_xoauth2,
        };

        // Empty selection is rejected for both sign-in start and account creation.
        let empty = GoogleSignInServices {
            mail: false,
            calendar: false,
        };
        assert!(
            rt.block_on(backend.begin_google_sign_in(Some("a@gmail.com".to_string()), empty))
                .is_err()
        );
        assert!(
            backend
                .add_google_oauth_account_with_services(
                    "Empty".to_string(),
                    "empty@gmail.com".to_string(),
                    sample_creds(false),
                    empty,
                )
                .is_err()
        );

        // 1) Mail-only Google account -> upgrade to Mail+Calendar -> disconnect Calendar without breaking Gmail XOAUTH2.
        let mail_only = backend
            .add_google_oauth_account_with_services(
                "Mail Only".to_string(),
                "mailonly@gmail.com".to_string(),
                sample_creds(true),
                GoogleSignInServices::MAIL_ONLY,
            )
            .expect("add mail-only account");
        let status = backend.account_services(mail_only.id);
        assert!(status.mail_enabled);
        assert!(!status.calendar_enabled);
        assert!(status.mail_uses_google_oauth);
        assert!(!status.calendar_uses_google_oauth);
        assert_eq!(
            backend.google_reconnect_scopes(mail_only.id),
            GoogleOAuthScopes::MailOnly
        );
        let conn = backend
            .saved_connection(&mail_only)
            .expect("mail-only conn");
        assert!(matches!(conn.mail, Some(SavedMailConnection::GmailApi(_))));
        assert!(conn.calendar.is_none());
        assert!(backend.disconnect_google_mail_oauth(mail_only.id).is_err());

        // Upgrade Mail-only -> Mail+Calendar
        backend
            .attach_google_calendar_oauth(mail_only.id, sample_creds(false))
            .expect("attach calendar to mail-only oauth account");
        let upgraded = backend.account_services(mail_only.id);
        assert!(upgraded.mail_uses_google_oauth);
        assert!(upgraded.calendar_uses_google_oauth);
        assert_eq!(
            backend.google_reconnect_scopes(mail_only.id),
            GoogleOAuthScopes::MailAndCalendar
        );

        // Disconnect Calendar -> Gmail XOAUTH2 token MUST remain intact in vault!
        backend
            .disconnect_google_calendar_oauth(mail_only.id)
            .expect("disconnect calendar on unified oauth account");
        let after_cal_dc = backend.account_services(mail_only.id);
        assert!(after_cal_dc.mail_enabled);
        assert!(after_cal_dc.mail_uses_google_oauth);
        assert!(!after_cal_dc.calendar_enabled);
        assert!(!after_cal_dc.calendar_uses_google_oauth);
        let mail_still_works = backend
            .saved_connection(&mail_only)
            .expect("gmail xoauth2 must remain usable after disconnecting calendar");
        assert!(matches!(
            mail_still_works.mail,
            Some(SavedMailConnection::GmailApi(_))
        ));
        assert!(mail_still_works.calendar.is_none());

        // 2) Calendar-only Google account -> excluded from mail_accounts, rejects mail sends, upgrades to Mail+Calendar, then disconnects Mail cleanly.
        let cal_only = backend
            .add_google_oauth_account_with_services(
                "Cal Only".to_string(),
                "calonly@gmail.com".to_string(),
                sample_creds(false),
                GoogleSignInServices::CALENDAR_ONLY,
            )
            .expect("add calendar-only account");
        assert!(!cal_only.settings.mail_enabled);
        assert!(
            !backend
                .mail_accounts()
                .iter()
                .any(|acc| acc.id == cal_only.id)
        );
        let cal_status = backend.account_services(cal_only.id);
        assert!(!cal_status.mail_enabled);
        assert!(cal_status.calendar_enabled);
        assert!(!cal_status.mail_uses_google_oauth);
        assert!(cal_status.calendar_uses_google_oauth);
        assert_eq!(
            backend.google_reconnect_scopes(cal_only.id),
            GoogleOAuthScopes::CalendarOnly
        );
        let cal_conn = backend.saved_connection(&cal_only).expect("cal-only conn");
        assert!(cal_conn.mail.is_none());
        assert!(matches!(
            cal_conn.calendar.expect("google calendar api"),
            SavedCalendarConnection::GoogleCalendarApi { .. }
        ));
        assert!(
            backend
                .disconnect_google_calendar_oauth(cal_only.id)
                .is_err()
        );
        let draft = ComposerDraftPayload {
            account_id: cal_only.id,
            draft_message_id: None,
            thread_id: None,
            mode: pigeon_core::markdown_mime::ComposeMode::New,
            to: vec![EmailAddress::new(None::<String>, "bob@example.com")],
            cc: Vec::new(),
            bcc: Vec::new(),
            subject: "Blocked".to_string(),
            in_reply_to: None,
            references: Vec::new(),
            markdown_body: "Hi".to_string(),
            html_body: None,
            signature_html: None,
            quoted_context: None,
            attachments: Vec::new(),
        };
        assert!(backend.save_draft(draft.clone()).is_err());
        assert!(backend.enqueue_send(draft, Some(0)).is_err());

        // Upgrade Calendar-only -> Mail+Calendar
        backend
            .attach_google_mail_oauth(cal_only.id, sample_creds(true))
            .expect("attach mail to calendar-only account");
        assert!(
            backend
                .mail_accounts()
                .iter()
                .any(|acc| acc.id == cal_only.id)
        );
        let both = backend.account_services(cal_only.id);
        assert!(both.mail_enabled && both.calendar_enabled);
        assert!(both.mail_uses_google_oauth && both.calendar_uses_google_oauth);

        // Disconnect Mail -> reverts cleanly to Calendar-only while keeping OAuth refresh token.
        backend
            .disconnect_google_mail_oauth(cal_only.id)
            .expect("disconnect mail keeping calendar");
        let reverted = backend.account_services(cal_only.id);
        assert!(!reverted.mail_enabled);
        assert!(!reverted.mail_uses_google_oauth);
        assert!(reverted.calendar_enabled);
        assert!(reverted.calendar_uses_google_oauth);
        let cal_account = backend
            .store()
            .get_account(cal_only.id)
            .expect("get account")
            .expect("exists");
        let reverted_conn = backend
            .saved_connection(&cal_account)
            .expect("calendar-only connection after mail disconnect");
        assert!(reverted_conn.mail.is_none());
        assert!(reverted_conn.calendar.is_some());
    }

    #[test]
    fn disconnect_google_mail_oauth_clears_badge_counts_and_purges_mail_keeping_calendar() {
        use pigeon_core::model::{
            Calendar, CalendarEvent, CollectionKind, EventId, EventStatus, ImapFolderCursor,
            Message, SyncCursor,
        };
        use pigeon_store::CalDavOAuthCredentials;
        use pigeon_store::writer::{
            CalendarSyncBatch, IngestCalendarEvent, IngestMessage, MailSyncBatch,
        };
        use std::collections::BTreeMap;

        let (backend, _rt, _dir) = test_backend();
        let account = backend
            .add_google_oauth_account_with_services(
                "Mingeon".to_string(),
                "min@gmail.com".to_string(),
                CalDavOAuthCredentials {
                    client_id: "client-id".to_string(),
                    client_secret: Some("client-secret".to_string()),
                    refresh_token: "1//refresh".to_string(),
                    access_token: Some("ya29.test".to_string()),
                    expires_at: Some(Utc::now() + Duration::hours(1)),
                    mail_xoauth2: true,
                },
                GoogleSignInServices::ALL,
            )
            .expect("add mail+calendar google account");

        let mk_col = |remote: &str, role: SystemRole| {
            let col = Collection {
                id: CollectionId::new_v7(),
                account_id: account.id,
                remote_id: remote.to_string(),
                display_name: remote.to_string(),
                kind: CollectionKind::ImapFolder,
                system_role: Some(role),
                unread_threads: 0,
                total_threads: 0,
                imap_uid_validity: Some(1),
                imap_uid_next: Some(10),
                imap_highest_modseq: None,
                imap_min_synced_uid: None,
                path: Default::default(),
            };
            backend.store().upsert_collection(&col).expect("collection");
            col.id
        };
        let inbox = mk_col("INBOX", SystemRole::Inbox);
        let sent = mk_col("[Gmail]/Sent Mail", SystemRole::Sent);
        let mut folders = BTreeMap::new();
        folders.insert(
            "INBOX".to_string(),
            ImapFolderCursor {
                uid_validity: 1,
                uid_next: 5,
                highest_modseq: None,
                min_synced_uid: Some(1),
            },
        );
        let now = Utc::now();
        let mk_msg = |remote_id: &str, unread: bool, col: CollectionId| {
            let thread_id = ThreadId::new_v7();
            IngestMessage {
                message: Message {
                    id: MessageId::new_v7(),
                    thread_id,
                    account_id: account.id,
                    remote_id: remote_id.to_string(),
                    rfc_message_id: Some(format!("<{remote_id}@gmail.com>")),
                    header_fingerprint: format!("fp-{remote_id}"),
                    orphaned_at: None,
                    in_reply_to: None,
                    references: Vec::new(),
                    from: vec![EmailAddress::new(Some("Alice"), "alice@example.com")],
                    to: vec![EmailAddress::new(None::<String>, "min@gmail.com")],
                    cc: Vec::new(),
                    bcc: Vec::new(),
                    reply_to: Vec::new(),
                    subject: format!("Subject {remote_id}"),
                    novel_snippet: "Hello".to_string(),
                    plain_search_text: "Hello".to_string(),
                    sent_at: now,
                    received_at: now,
                    is_unread: unread,
                    is_starred: false,
                    is_draft: false,
                    is_optimistic_send: false,
                    body_cache_state: BodyCacheState::BodyCached,
                    sanitized_html_relpath: None,
                    quoted_html_relpath: None,
                    raw_eml_relpath: None,
                },
                remote_thread_id: Some(format!("rt-{thread_id}")),
                collection_ids: vec![(col, None)],
                attachments: Vec::new(),
                invite_links: Vec::new(),
            }
        };
        backend
            .store()
            .apply_mail_sync_batch(
                account.id,
                MailSyncBatch {
                    upserted_messages: vec![
                        mk_msg("m-inbox", true, inbox),
                        mk_msg("m-sent", false, sent),
                    ],
                    updated_cursor: Some(SyncCursor::Imap { folders }),
                    ..Default::default()
                },
            )
            .expect("seed synced mail");

        let calendar = Calendar {
            id: CalendarId::new_v7(),
            account_id: account.id,
            remote_id_or_href:
                "https://apidata.googleusercontent.com/caldav/v2/min@gmail.com/events/".to_string(),
            display_name: "Personal".to_string(),
            color_hex: 0x0A84FF,
            timezone_iana: "UTC".to_string(),
            is_primary: true,
            is_writable: true,
            is_visible: true,
            sync_token_or_ctag: Some("ctag-personal".to_string()),
        };
        let event = CalendarEvent {
            id: EventId::new_v7(),
            calendar_id: calendar.id,
            account_id: account.id,
            remote_id_or_href:
                "https://apidata.googleusercontent.com/caldav/v2/min@gmail.com/events/e1.ics"
                    .to_string(),
            remote_etag: Some("\"etag-1\"".to_string()),
            ical_uid: "e1@gmail.com".to_string(),
            recurrence_id_utc: None,
            sequence: 0,
            summary: "Standup".to_string(),
            description: String::new(),
            location: None,
            conference_url: None,
            start_utc: now,
            end_utc: now + chrono::Duration::hours(1),
            timezone_iana: "UTC".to_string(),
            is_all_day: false,
            all_day_start_date: None,
            all_day_end_date: None,
            rrule: None,
            rdates_utc: Vec::new(),
            exdates_utc: Vec::new(),
            status: EventStatus::Confirmed,
            organizer: None,
            organizer_dtstamp_utc: None,
            self_rsvp: None,
            raw_ics_relpath: None,
        };
        backend
            .store()
            .apply_calendar_sync_batch(
                account.id,
                CalendarSyncBatch {
                    calendars: vec![calendar.clone()],
                    upserted_events: vec![IngestCalendarEvent {
                        event,
                        attendees: Vec::new(),
                        occurrences: Vec::new(),
                    }],
                    ..Default::default()
                },
            )
            .expect("upsert calendar and event");

        assert_eq!(backend.unread_inbox_count(), 1);
        let counts_before = backend.folder_counts();
        assert_eq!(counts_before.active_inbox, 1);
        assert_eq!(counts_before.sent, 1);
        assert_eq!(backend.collections(None).len(), 2);

        backend
            .disconnect_google_mail_oauth(account.id)
            .expect("disconnect mail");

        assert_eq!(backend.unread_inbox_count(), 0);
        assert_eq!(backend.folder_counts(), MailboxFolderCounts::default());
        assert!(backend.list_threads(&ThreadListQuery::default()).is_empty());
        assert!(backend.collections(None).is_empty());
        assert!(
            backend
                .store()
                .list_collections(account.id)
                .expect("list collections")
                .is_empty()
        );
        let updated_account = backend
            .store()
            .get_account(account.id)
            .expect("get account")
            .expect("account preserved");
        assert!(!updated_account.settings.mail_enabled);
        assert_eq!(updated_account.mail_sync_cursor, SyncCursor::None);
        assert_eq!(backend.calendars().len(), 1);
        assert_eq!(
            backend
                .store()
                .list_calendar_events(calendar.id)
                .expect("events")
                .len(),
            1
        );
    }

    #[test]
    fn google_account_matching_normalizes_gmail_dots_and_googlemail_but_not_workspace() {
        assert!(same_google_account(
            "min.kim@gmail.com",
            "minkim@googlemail.com"
        ));
        assert!(same_google_account("Min.Kim@Gmail.com", "minkim@gmail.com"));
        assert!(same_google_account("Me@Acme.com", "me@acme.com"));
        assert!(!same_google_account("m.e@acme.com", "me@acme.com"));
        assert!(!same_google_account("alice@gmail.com", "bob@gmail.com"));
    }

    #[test]
    fn startup_auto_upgrades_legacy_google_oauth_account_with_zero_duplicates() {
        const MAIL_DATE: &str = "Fri, 25 Dec 2026 09:00:00 +0000";
        use base64::Engine as _;
        use base64::engine::general_purpose::URL_SAFE_NO_PAD;
        use pigeon_core::model::{
            Calendar, CalendarEvent, CollectionKind, EventId, EventStatus, FolderPath,
            ImapFolderCursor, Message, SyncCursor,
        };
        use pigeon_store::StoreConfig;
        use pigeon_store::writer::{
            CalendarSyncBatch, IngestCalendarEvent, IngestMessage, MailSyncBatch,
        };
        use serde_json::json;
        use tempfile::TempDir;
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let dir = TempDir::new().expect("tempdir");
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("tokio runtime");
        let store = PimStore::open(
            StoreConfig::new(dir.path().join("pigeon.db"), dir.path().join("blobs")),
            Arc::new(MemoryCredentialVault::new()),
        )
        .expect("open store");

        let account_id = AccountId::new_v7();
        let legacy_account = Account {
            id: account_id,
            provider: ProviderKind::ImapSmtpCalDav,
            primary_email: "min@gmail.com".to_string(),
            display_name: "Min".to_string(),
            accent_color_hex: 0x3b82f6,
            mail_sync_cursor: SyncCursor::Imap {
                folders: std::collections::BTreeMap::from([(
                    "INBOX".to_string(),
                    ImapFolderCursor {
                        uid_validity: 7,
                        uid_next: 50,
                        highest_modseq: Some(10),
                        min_synced_uid: Some(1),
                    },
                )]),
            },
            mail_capabilities: ProviderCapabilities::imap_smtp_default(),
            cal_capabilities: CalendarCapabilities::caldav_default(),
            settings: AccountSettings::default(),
            created_at: Utc::now(),
        };
        store
            .upsert_account(&legacy_account)
            .expect("upsert legacy account");
        store
            .vault()
            .set_caldav_oauth(
                account_id,
                &CalDavOAuthCredentials {
                    client_id: "test-client".to_string(),
                    client_secret: Some("test-secret".to_string()),
                    refresh_token: "1//legacy-refresh".to_string(),
                    access_token: Some("ya29.legacy-mail-google-com-token".to_string()),
                    expires_at: Some(Utc::now() + Duration::hours(1)),
                    mail_xoauth2: true,
                },
            )
            .expect("save oauth");
        set_vault_json(
            store.vault().as_ref(),
            &endpoints_key(account_id),
            &AccountServers {
                caldav_url: Some(google_caldav_v2_principal_url("min@gmail.com")),
                ..gmail_servers()
            },
        )
        .expect("save endpoints");

        // Seed legacy IMAP message + copy and legacy CalDAV calendar + event
        let inbox_id = CollectionId::new_v7();
        let existing_msg_id = MessageId::new_v7();
        let now = Utc::now();
        let sent_at = chrono::DateTime::parse_from_rfc2822(MAIL_DATE)
            .expect("a mail date")
            .to_utc();
        store
            .apply_mail_sync_batch(
                account_id,
                MailSyncBatch {
                    collections: vec![Collection {
                        id: inbox_id,
                        account_id,
                        remote_id: "INBOX".to_string(),
                        display_name: "Inbox".to_string(),
                        kind: CollectionKind::ImapFolder,
                        system_role: Some(SystemRole::Inbox),
                        unread_threads: 1,
                        total_threads: 1,
                        imap_uid_validity: Some(7),
                        imap_uid_next: Some(50),
                        imap_highest_modseq: Some(10),
                        imap_min_synced_uid: Some(1),
                        path: FolderPath::default(),
                    }],
                    upserted_messages: vec![IngestMessage {
                        message: Message {
                            id: existing_msg_id,
                            thread_id: ThreadId::new_v7(),
                            account_id,
                            remote_id: format!("imap:{existing_msg_id}"),
                            rfc_message_id: Some("<existing@example.test>".to_string()),
                            header_fingerprint: "fp-existing".to_string(),
                            orphaned_at: None,
                            in_reply_to: None,
                            references: Vec::new(),
                            from: vec![EmailAddress::new(Some("Sender"), "sender@example.test")],
                            to: vec![EmailAddress::new(Some("Min"), "min@gmail.com")],
                            cc: Vec::new(),
                            bcc: Vec::new(),
                            reply_to: Vec::new(),
                            subject: "Migrated Subject".to_string(),
                            novel_snippet: "Hello before migration".to_string(),
                            plain_search_text: "Hello before migration".to_string(),
                            sent_at,
                            received_at: sent_at,
                            is_unread: true,
                            is_starred: false,
                            is_draft: false,
                            is_optimistic_send: false,
                            body_cache_state: BodyCacheState::BodyCached,
                            sanitized_html_relpath: None,
                            quoted_html_relpath: None,
                            raw_eml_relpath: None,
                        },
                        remote_thread_id: None,
                        collection_ids: vec![(inbox_id, Some(42))],
                        attachments: Vec::new(),
                        invite_links: Vec::new(),
                    }],
                    ..MailSyncBatch::default()
                },
            )
            .expect("seed imap message");

        let cal_id = CalendarId::new_v7();
        let existing_ev_id = EventId::new_v7();
        store
            .apply_calendar_sync_batch(
                account_id,
                CalendarSyncBatch {
                    calendars: vec![Calendar {
                        id: cal_id,
                        account_id,
                        remote_id_or_href:
                            "https://apidata.googleusercontent.com/caldav/v2/min%40gmail.com/events/"
                                .to_string(),
                        display_name: "Min".to_string(),
                        color_hex: 0x3b82f6,
                        timezone_iana: "UTC".to_string(),
                        is_primary: true,
                        is_writable: true,
                        is_visible: true,
                        sync_token_or_ctag: Some("old-ctag".to_string()),
                    }],
                    upserted_events: vec![IngestCalendarEvent {
                        event: CalendarEvent {
                            id: existing_ev_id,
                            calendar_id: cal_id,
                            account_id,
                            remote_id_or_href:
                                "https://apidata.googleusercontent.com/caldav/v2/min%40gmail.com/events/ev-1.ics"
                                    .to_string(),
                            remote_etag: Some("\"old-etag\"".to_string()),
                            ical_uid: "ev-1@google.com".to_string(),
                            recurrence_id_utc: None,
                            sequence: 0,
                            summary: "Standup".to_string(),
                            description: String::new(),
                            location: None,
                            conference_url: None,
                            start_utc: now,
                            end_utc: now + Duration::hours(1),
                            timezone_iana: "UTC".to_string(),
                            is_all_day: false,
                            all_day_start_date: None,
                            all_day_end_date: None,
                            rrule: None,
                            rdates_utc: Vec::new(),
                            exdates_utc: Vec::new(),
                            status: EventStatus::Confirmed,
                            organizer: None,
                            organizer_dtstamp_utc: None,
                            self_rsvp: None,
                            raw_ics_relpath: None,
                        },
                        attendees: Vec::new(),
                        occurrences: Vec::new(),
                    }],
                    ..CalendarSyncBatch::default()
                },
            )
            .expect("seed caldav event");

        // Startup must auto-upgrade legacy Google OAuth account to ProviderKind::GoogleApi
        let server = rt.block_on(MockServer::start());
        rt.block_on(async {
            Mock::given(method("GET"))
                .and(path("/gmail/v1/users/me/profile"))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                    "emailAddress": "min@gmail.com",
                    "historyId": "300"
                })))
                .mount(&server)
                .await;
            Mock::given(method("GET"))
                .and(path("/gmail/v1/users/me/labels"))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                    "labels": [{ "id": "INBOX", "name": "INBOX", "type": "system" }]
                })))
                .mount(&server)
                .await;
            Mock::given(method("GET"))
                .and(path("/gmail/v1/users/me/messages"))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                    "messages": [{ "id": "gmail-msg-1", "threadId": "gmail-thr-1" }]
                })))
                .mount(&server)
                .await;
            Mock::given(method("GET"))
                .and(path("/gmail/v1/users/me/messages/gmail-msg-1"))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                    "id": "gmail-msg-1",
                    "threadId": "gmail-thr-1",
                    "labelIds": ["INBOX"],
                    "payload": {
                        "mimeType": "text/plain",
                        "headers": [
                            { "name": "From", "value": "Sender <sender@example.test>" },
                            { "name": "To", "value": "min@gmail.com" },
                            { "name": "Subject", "value": "Migrated Subject" },
                            { "name": "Date", "value": MAIL_DATE },
                            { "name": "Message-ID", "value": "<existing@example.test>" }
                        ],
                        "body": {
                            "size": 22,
                            "data": URL_SAFE_NO_PAD.encode(b"Hello before migration")
                        }
                    }
                })))
                .mount(&server)
                .await;
            Mock::given(method("GET"))
                .and(path("/users/me/calendarList"))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                    "items": [{
                        "id": "min@gmail.com",
                        "summary": "Min",
                        "backgroundColor": "#4285f4",
                        "timeZone": "UTC",
                        "accessRole": "owner",
                        "primary": true
                    }]
                })))
                .mount(&server)
                .await;
            Mock::given(method("GET"))
                .and(path("/calendars/min%40gmail.com/events"))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                    "timeZone": "UTC",
                    "nextSyncToken": "gcal-sync-1",
                    "items": [{
                        "id": "gcal-ev-1",
                        "etag": "\"gcal-etag-1\"",
                        "status": "confirmed",
                        "summary": "Standup",
                        "start": { "dateTime": "2026-12-28T09:00:00Z" },
                        "end": { "dateTime": "2026-12-28T10:00:00Z" },
                        "iCalUID": "ev-1@google.com"
                    }]
                })))
                .mount(&server)
                .await;
        });

        let backend = SqliteMailUiBackend::new(store.clone(), rt.handle().clone())
            .with_google_api_endpoints(server.uri(), server.uri());

        let upgraded = store.get_account(account_id).unwrap().unwrap();
        assert_eq!(upgraded.provider, ProviderKind::GoogleApi);
        assert_eq!(upgraded.mail_sync_cursor, SyncCursor::None);
        let migrated_cal = store.get_calendar(cal_id).unwrap().unwrap();
        assert_eq!(migrated_cal.remote_id_or_href, "min@gmail.com");
        assert_eq!(migrated_cal.sync_token_or_ctag, None);

        let handle = backend
            .spawn_saved_imap_caldav_coordinator(&upgraded, CoordinatorConfig::default())
            .expect("spawn upgraded google api coordinator");
        rt.block_on(async {
            handle.sync_now().await.expect("sync upgraded account");
            let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
            loop {
                let acc = store.get_account(account_id).unwrap().unwrap();
                let cal = store.get_calendar(cal_id).unwrap().unwrap();
                if matches!(
                    acc.mail_sync_cursor,
                    SyncCursor::Gmail {
                        history_id: Some(_),
                        ..
                    }
                ) && cal.sync_token_or_ctag.as_deref() == Some("gcal-sync-1")
                {
                    break;
                }
                assert!(
                    tokio::time::Instant::now() < deadline,
                    "timed out waiting for migrated GoogleApi sync"
                );
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
            handle.shutdown().await.expect("shutdown");
        });

        // Verify ZERO duplicate messages, threads, calendars, or events!
        let threads = store
            .list_threads(&StoreThreadListQuery {
                account_id: Some(account_id),
                filter_mode: InboxFilterMode::All,
                limit: 50,
                cursor: None,
            })
            .expect("list threads");
        assert_eq!(
            threads.items.len(),
            1,
            "zero duplicate threads after migration"
        );
        assert_eq!(
            threads.items[0].remote_thread_id.as_deref(),
            Some("gmail-thr-1")
        );
        let msg_count: i64 = store
            .read_pool()
            .with_conn(|conn| {
                Ok(conn.query_row(
                    "SELECT COUNT(*) FROM messages WHERE account_id = ?1",
                    [account_id.to_string()],
                    |r| r.get(0),
                )?)
            })
            .expect("count messages");
        assert_eq!(msg_count, 1, "zero duplicate messages after migration");
        assert_eq!(
            store
                .find_message_id_by_remote(account_id, "gmail-msg-1")
                .unwrap(),
            Some(existing_msg_id)
        );

        let cals = store.list_calendars(Some(account_id)).unwrap();
        assert_eq!(cals.len(), 1, "zero duplicate calendars after migration");
        let events = store.list_calendar_events(cal_id).unwrap();
        assert_eq!(events.len(), 1, "zero duplicate events after migration");
        assert_eq!(events[0].remote_id_or_href, "gcal-ev-1");
    }

    #[test]
    fn two_tier_sync_defers_attachments_then_hydrates_inline_cid_on_open_only() {
        use base64::Engine as _;
        use base64::engine::general_purpose::URL_SAFE_NO_PAD;
        use pigeon_core::email_ast::{EmailBlock, ImageSource};
        use pigeon_core::model::CalendarCapabilities;
        use pigeon_store::{CalDavOAuthCredentials, StoreConfig};
        use std::sync::atomic::{AtomicUsize, Ordering};
        use wiremock::matchers::{method, path, query_param};
        use wiremock::{Mock, MockServer, Request, ResponseTemplate};

        let dir = tempfile::tempdir().expect("tempdir");
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("rt");
        let store = PimStore::open(
            StoreConfig::new(dir.path().join("pim.sqlite3"), dir.path().join("blobs")),
            Arc::new(MemoryCredentialVault::new()),
        )
        .expect("open store");

        let account_id = AccountId::new_v7();
        let account = Account {
            id: account_id,
            provider: ProviderKind::GoogleApi,
            primary_email: "reader@gmail.com".to_string(),
            display_name: "Reader".to_string(),
            accent_color_hex: 0x3b82f6,
            mail_sync_cursor: SyncCursor::None,
            mail_capabilities: ProviderCapabilities::google_api_default(),
            cal_capabilities: CalendarCapabilities::google_api_default(),
            settings: AccountSettings::default(),
            created_at: Utc::now(),
        };
        store.upsert_account(&account).expect("account");
        store
            .vault()
            .set_caldav_oauth(
                account_id,
                &CalDavOAuthCredentials {
                    client_id: "test-client".to_string(),
                    client_secret: Some("test-secret".to_string()),
                    refresh_token: "1//refresh".to_string(),
                    access_token: Some("ya29.inline-cid".to_string()),
                    expires_at: Some(Utc::now() + chrono::Duration::hours(1)),
                    mail_xoauth2: true,
                },
            )
            .expect("oauth");
        set_vault_json(
            store.vault().as_ref(),
            &endpoints_key(account_id),
            &gmail_servers(),
        )
        .expect("save endpoints");

        let logo_bytes = b"\x89PNG\r\n\x1a\nINLINE_LOGO_123".to_vec();
        let pdf_bytes = b"%PDF-1.7\nDO_NOT_DOWNLOAD_ON_OPEN".to_vec();
        let logo_fetches = Arc::new(AtomicUsize::new(0));
        let pdf_fetches = Arc::new(AtomicUsize::new(0));
        let logo_fetches_bg = Arc::clone(&logo_fetches);
        let pdf_fetches_bg = Arc::clone(&pdf_fetches);

        let server = rt.block_on(async {
            let server = MockServer::start().await;
            Mock::given(method("GET"))
                .and(path("/gmail/v1/users/me/profile"))
                .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "emailAddress": "reader@gmail.com",
                    "historyId": "9001"
                })))
                .mount(&server)
                .await;
            Mock::given(method("GET"))
                .and(path("/gmail/v1/users/me/labels"))
                .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "labels": [{ "id": "INBOX", "name": "INBOX", "type": "system" }]
                })))
                .mount(&server)
                .await;
            Mock::given(method("GET"))
                .and(path("/gmail/v1/users/me/messages"))
                .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "messages": [{ "id": "gm-cid-open", "threadId": "thr-cid-open" }]
                })))
                .mount(&server)
                .await;
            let html = r#"<html><body><p>Welcome</p><img src="cid:logo123" alt="Brand"></body></html>"#;
            Mock::given(method("GET"))
                .and(path("/gmail/v1/users/me/messages/gm-cid-open"))
                .and(query_param("format", "full"))
                .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "id": "gm-cid-open",
                    "threadId": "thr-cid-open",
                    "labelIds": ["INBOX", "UNREAD"],
                    "payload": {
                        "mimeType": "multipart/mixed",
                        "headers": [
                            { "name": "From", "value": "brand@example.test" },
                            { "name": "To", "value": "reader@gmail.com" },
                            { "name": "Subject", "value": "Logo And PDF" },
                            { "name": "Message-ID", "value": "<gm-cid-open@example.test>" }
                        ],
                        "parts": [
                            {
                                "partId": "0",
                                "mimeType": "text/html",
                                "headers": [{ "name": "Content-Type", "value": "text/html; charset=UTF-8" }],
                                "body": { "size": html.len(), "data": URL_SAFE_NO_PAD.encode(html.as_bytes()) }
                            },
                            {
                                "partId": "1",
                                "mimeType": "image/png",
                                "filename": "logo.png",
                                "headers": [
                                    { "name": "Content-ID", "value": "<logo123>" },
                                    { "name": "Content-Disposition", "value": "inline; filename=\"logo.png\"" }
                                ],
                                "body": { "size": logo_bytes.len(), "attachmentId": "att-logo" }
                            },
                            {
                                "partId": "2",
                                "mimeType": "application/pdf",
                                "filename": "report.pdf",
                                "headers": [
                                    { "name": "Content-Disposition", "value": "attachment; filename=\"report.pdf\"" }
                                ],
                                "body": { "size": pdf_bytes.len(), "attachmentId": "att-pdf" }
                            }
                        ]
                    }
                })))
                .mount(&server)
                .await;

            let logo_resp_bytes = logo_bytes.clone();
            Mock::given(method("GET"))
                .and(path("/gmail/v1/users/me/messages/gm-cid-open/attachments/att-logo"))
                .respond_with(move |_req: &Request| {
                    logo_fetches_bg.fetch_add(1, Ordering::SeqCst);
                    ResponseTemplate::new(200).set_body_json(serde_json::json!({
                        "size": logo_resp_bytes.len(),
                        "data": URL_SAFE_NO_PAD.encode(&logo_resp_bytes)
                    }))
                })
                .mount(&server)
                .await;

            let pdf_resp_bytes = pdf_bytes.clone();
            Mock::given(method("GET"))
                .and(path("/gmail/v1/users/me/messages/gm-cid-open/attachments/att-pdf"))
                .respond_with(move |_req: &Request| {
                    pdf_fetches_bg.fetch_add(1, Ordering::SeqCst);
                    ResponseTemplate::new(200).set_body_json(serde_json::json!({
                        "size": pdf_resp_bytes.len(),
                        "data": URL_SAFE_NO_PAD.encode(&pdf_resp_bytes)
                    }))
                })
                .mount(&server)
                .await;

            server
        });

        let backend = SqliteMailUiBackend::new(store.clone(), rt.handle().clone())
            .with_google_api_endpoints(server.uri(), server.uri());
        let handle = backend
            .spawn_saved_imap_caldav_coordinator(&account, CoordinatorConfig::default())
            .expect("spawn coordinator");

        rt.block_on(async {
            handle.sync_now().await.expect("sync");
            let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
            loop {
                let threads = store
                    .list_threads(&StoreThreadListQuery {
                        account_id: Some(account_id),
                        filter_mode: InboxFilterMode::ActiveOnly,
                        limit: 10,
                        cursor: None,
                    })
                    .expect("threads");
                if threads.items.len() == 1 {
                    break;
                }
                assert!(tokio::time::Instant::now() < deadline, "sync timed out");
                tokio::time::sleep(std::time::Duration::from_millis(15)).await;
            }
        });

        assert_eq!(
            logo_fetches.load(Ordering::SeqCst),
            0,
            "sync must download zero inline attachment bytes"
        );
        assert_eq!(
            pdf_fetches.load(Ordering::SeqCst),
            0,
            "sync must download zero file attachment bytes"
        );

        let threads = store
            .list_threads(&StoreThreadListQuery {
                account_id: Some(account_id),
                filter_mode: InboxFilterMode::ActiveOnly,
                limit: 10,
                cursor: None,
            })
            .expect("threads");
        let thread_id = threads.items[0].id;
        let detail = backend
            .load_thread_detail(thread_id)
            .expect("load thread detail");
        assert_eq!(detail.messages.len(), 1);
        let msg_detail = &detail.messages[0];
        let has_cid_logo = msg_detail.ast.blocks.iter().any(|b| {
            matches!(
                b,
                EmailBlock::Image {
                    source: ImageSource::Cid {
                        content_id,
                        available: true
                    },
                    ..
                } if content_id == "logo123"
            )
        });
        assert!(
            has_cid_logo,
            "EmailAst must mark deferred inline cid:logo123 as available: {:?}",
            msg_detail.ast.blocks
        );

        let cid_resources = backend.load_message_cid_resources(msg_detail.message.id);
        let inline_logo = cid_resources
            .get("logo123")
            .expect("inline cid:logo123 hydrated on open");
        assert_eq!(inline_logo.bytes, logo_bytes);
        assert_eq!(inline_logo.mime_type, "image/png");
        assert_eq!(logo_fetches.load(Ordering::SeqCst), 1);
        assert_eq!(
            pdf_fetches.load(Ordering::SeqCst),
            0,
            "opening inline cid must never download regular file attachment report.pdf"
        );

        // Second load reads from local blob cache with zero additional network calls.
        let cid_resources_cached = backend.load_message_cid_resources(msg_detail.message.id);
        assert_eq!(
            cid_resources_cached.get("logo123").expect("cached").bytes,
            logo_bytes
        );
        assert_eq!(logo_fetches.load(Ordering::SeqCst), 1);

        let stored_after = store
            .get_thread_detail(thread_id)
            .expect("stored detail")
            .expect("exists");
        let pdf_att = stored_after
            .attachments
            .iter()
            .find(|a| a.filename == "report.pdf")
            .expect("report.pdf row exists");
        assert!(
            !pdf_att.is_downloaded(),
            "report.pdf must remain uncached until explicitly requested"
        );

        rt.block_on(async {
            handle.shutdown().await.expect("shutdown");
        });
    }

    #[test]
    fn save_account_settings_shuts_down_replaced_coordinator() {
        use pigeon_core::model::CalendarCapabilities;
        use pigeon_store::{CalDavOAuthCredentials, StoreConfig};
        use wiremock::MockServer;

        let dir = tempfile::tempdir().expect("tempdir");
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("rt");
        let store = PimStore::open(
            StoreConfig::new(dir.path().join("pim.sqlite3"), dir.path().join("blobs")),
            Arc::new(MemoryCredentialVault::new()),
        )
        .expect("open store");

        let account_id = AccountId::new_v7();
        let account = Account {
            id: account_id,
            provider: ProviderKind::GoogleApi,
            primary_email: "replace@gmail.com".to_string(),
            display_name: "Replace".to_string(),
            accent_color_hex: 0x3b82f6,
            mail_sync_cursor: SyncCursor::None,
            mail_capabilities: ProviderCapabilities::google_api_default(),
            cal_capabilities: CalendarCapabilities::google_api_default(),
            settings: AccountSettings::default(),
            created_at: Utc::now(),
        };
        store.upsert_account(&account).expect("account");
        store
            .vault()
            .set_caldav_oauth(
                account_id,
                &CalDavOAuthCredentials {
                    client_id: "test-client".to_string(),
                    client_secret: Some("test-secret".to_string()),
                    refresh_token: "1//refresh".to_string(),
                    access_token: Some("ya29.replace".to_string()),
                    expires_at: Some(Utc::now() + chrono::Duration::hours(1)),
                    mail_xoauth2: true,
                },
            )
            .expect("oauth");
        set_vault_json(
            store.vault().as_ref(),
            &endpoints_key(account_id),
            &gmail_servers(),
        )
        .expect("save endpoints");

        let server = rt.block_on(MockServer::start());
        let backend = SqliteMailUiBackend::new(store.clone(), rt.handle().clone())
            .with_google_api_endpoints(server.uri(), server.uri());

        let old_handle = backend
            .spawn_saved_imap_caldav_coordinator(&account, CoordinatorConfig::default())
            .expect("spawn initial coordinator");

        let mut updated_settings = account.settings.clone();
        updated_settings.recent_full_body_count = 250;
        let updated = backend
            .save_account_settings(account_id, updated_settings)
            .expect("save updated account settings");
        assert_eq!(updated.settings.recent_full_body_count, 250);

        rt.block_on(async {
            let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(3);
            loop {
                if old_handle.sync_now().await.is_err() {
                    break;
                }
                assert!(
                    tokio::time::Instant::now() < deadline,
                    "replaced coordinator must shut down promptly"
                );
                tokio::time::sleep(std::time::Duration::from_millis(15)).await;
            }
            backend.stop_all_coordinators().await;
        });
    }
}
