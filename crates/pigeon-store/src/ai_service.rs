use std::collections::BTreeSet;
use std::path::PathBuf;
use std::str::FromStr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use chrono::{DateTime, TimeZone, Utc};
use chrono_tz::Tz;
use pigeon_ai::tasks::{
    CalendarExtractionInput, CompiledMailSearch, ComposeDraft, DraftReplyInput,
    DraftReplyThreadMessage, ExtractedCalendarDraft, FreeCalendarSlot, MAX_THREAD_BRIEF_MESSAGES,
    MAX_THREAD_BRIEF_TOTAL_CHARS, NaturalSearchInput, RewriteSelectionInput, RewriteTransform,
    RewrittenText, ThreadBriefInput, ThreadBriefMessage, ThreadCatchUpBrief,
    compile_natural_search, draft_reply, extract_event_from_email, rewrite_selection,
    summarize_thread,
};
use pigeon_ai::{
    AiCapability, AiChatSession, AiError, AiModelInfo, AiProviderConfig, AiProviderKind, AiRuntime,
    AiSettings, ChatImageAttachment, ChatTurnEvent, ChatTurnOutcome, DEFAULT_CHATGPT_API_BASE_URL,
    DEFAULT_CHATGPT_AUTH_BASE_URL, DefaultProviderFactory, PersistedChatSession,
    ProviderAvailability, ProviderFactory, SecretString, SiwcAuthConfig, SiwcAuthFlow,
    resolve_siwc_client_id_from_lookup, validate_chat_images,
};
use pigeon_core::model::{EmailAddress, Message, MessageId, ThreadId};
use tokio::sync::mpsc;
use tokio::task::{AbortHandle, JoinHandle};

use crate::ai_credentials::{
    AI_CHATGPT_OAUTH_SLOT, AI_CREDENTIAL_SLOTS, AI_CUSTOM_SERVER_ORIGIN_META_KEY,
    AI_CUSTOM_SERVER_SLOT, AI_SIWC_CLIENT_ID_META_KEY, AI_SIWC_HOST_ID_META_KEY,
    VaultAiCredentialStore, normalized_url_origin,
};
use crate::ai_sessions::{AiSessionStore, ChatSessionSummary};
use crate::ai_tools::{
    AiWorkspaceContext, AttachmentByteLoader, MAX_MESSAGE_BODY_CHARS, StorePigeonToolExecutor,
    compute_free_slots, extract_message_plain_text,
};
use crate::error::StoreResult;
use crate::keychain::CredentialVault;
use crate::writer::PimStore;

const SENT_VOICE_SAMPLE_LIMIT: usize = 5;
const SENT_VOICE_SAMPLE_MAX_CHARS: usize = 600;
const SUMMARY_HEAD_CONTEXT_MESSAGES: usize = 5;
const DRAFT_REPLY_HISTORY_LIMIT: usize = 12;
const AGY_EPHEMERAL_PRUNE_AGE: Duration = Duration::from_secs(24 * 60 * 60);

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChatGptAccountStatus {
    pub signed_in: bool,
    pub client_id: Option<String>,
    pub account_email: Option<String>,
    pub expires_at: Option<DateTime<Utc>>,
}

pub struct PendingChatGptSignIn {
    flow: SiwcAuthFlow,
    store: PimStore,
    credentials: Arc<VaultAiCredentialStore>,
    credential_slot: String,
    started_epoch: u64,
}

impl PendingChatGptSignIn {
    pub fn authorize_url(&self) -> &str {
        self.flow.authorize_url()
    }

    pub fn redirect_uri(&self) -> &str {
        self.flow.redirect_uri()
    }

    pub fn state(&self) -> &str {
        self.flow.state()
    }

    pub async fn complete_async(self, timeout: Duration) -> Result<ChatGptAccountStatus, AiError> {
        let creds = self.flow.wait_for_callback(timeout).await?;
        if !self.credentials.is_enabled() || self.credentials.current_epoch() != self.started_epoch
        {
            return Err(AiError::Cancelled);
        }
        self.credentials
            .save_chatgpt_credentials(&self.credential_slot, &creds)?;
        let _ = self.store.set_siwc_client_id(&creds.client_id);
        Ok(ChatGptAccountStatus {
            signed_in: true,
            client_id: Some(creds.client_id),
            account_email: creds.account_email,
            expires_at: creds.expires_at,
        })
    }
}

pub struct ChatTurnStream {
    rx: mpsc::Receiver<ChatTurnEvent>,
    join: Option<JoinHandle<Result<(AiChatSession, ChatTurnOutcome), AiError>>>,
}

impl ChatTurnStream {
    pub async fn recv(&mut self) -> Option<ChatTurnEvent> {
        self.rx.recv().await
    }

    pub async fn finish(mut self) -> Result<(AiChatSession, ChatTurnOutcome), AiError> {
        let Some(handle) = self.join.take() else {
            return Err(AiError::Cancelled);
        };
        handle.await.map_err(|_| AiError::Cancelled)?
    }

    pub fn cancel(&mut self) {
        self.rx.close();
        if let Some(handle) = self.join.take() {
            handle.abort();
        }
    }
}

impl Drop for ChatTurnStream {
    fn drop(&mut self) {
        self.cancel();
    }
}

#[derive(Clone)]
pub struct PimAiService {
    store: PimStore,
    credentials: Arc<VaultAiCredentialStore>,
    runtime: Arc<AiRuntime>,
    sessions: AiSessionStore,
    active_tasks: Arc<Mutex<Vec<AbortHandle>>>,
    attachment_loader: Option<Arc<dyn AttachmentByteLoader>>,
}

impl PimAiService {
    pub fn new(store: PimStore) -> StoreResult<Self> {
        let vault = Arc::clone(store.vault());
        Self::with_vault(store, vault)
    }

    pub fn with_vault(store: PimStore, vault: Arc<dyn CredentialVault>) -> StoreResult<Self> {
        let settings = store.get_ai_settings()?;
        let sessions = AiSessionStore::for_store(&store);
        let factory = Arc::new(DefaultProviderFactory::with_harness_root(
            sessions.harnesses_dir(),
        ));
        let service = Self::with_providers(store, vault, settings, factory);
        service.prune_harness_files();
        Ok(service)
    }

    /// Deletes what old runs of a command-line tool left. Touches nothing while AI is off.
    pub fn prune_harness_files(&self) {
        if self.settings().enabled {
            self.sessions.prune_agy_ephemeral(AGY_EPHEMERAL_PRUNE_AGE);
        }
    }

    pub fn with_providers(
        store: PimStore,
        vault: Arc<dyn CredentialVault>,
        settings: AiSettings,
        providers: Arc<dyn ProviderFactory>,
    ) -> Self {
        let sessions = AiSessionStore::for_store(&store);
        let credentials = Arc::new(VaultAiCredentialStore::new(vault));
        credentials.set_enabled(settings.enabled);
        let runtime = AiRuntime::with_factory(settings, credentials.clone(), providers);
        Self {
            store,
            credentials,
            runtime: Arc::new(runtime),
            sessions,
            active_tasks: Arc::new(Mutex::new(Vec::new())),
            attachment_loader: None,
        }
    }

    pub fn with_attachment_loader(mut self, loader: Arc<dyn AttachmentByteLoader>) -> Self {
        self.attachment_loader = Some(loader);
        self
    }

    fn track_active_task(&self, handle: AbortHandle) {
        let mut guard = self
            .active_tasks
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.retain(|existing| !existing.is_finished());
        guard.push(handle);
    }

    fn abort_active_tasks(&self) {
        let mut guard = self
            .active_tasks
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        for handle in guard.drain(..) {
            handle.abort();
        }
    }

    pub fn sessions(&self) -> &AiSessionStore {
        &self.sessions
    }

    pub fn save_chat_session(&self, session: &PersistedChatSession) -> StoreResult<()> {
        self.sessions.save_session(session)
    }

    pub fn load_chat_session(&self, id: &str) -> StoreResult<Option<PersistedChatSession>> {
        self.sessions.load_session(id)
    }

    pub fn load_latest_chat_session(&self) -> StoreResult<Option<PersistedChatSession>> {
        self.sessions.load_latest_session()
    }

    pub fn list_chat_sessions(&self) -> StoreResult<Vec<ChatSessionSummary>> {
        self.sessions.list_sessions()
    }

    pub fn delete_chat_session(&self, id: &str) -> StoreResult<()> {
        self.sessions.delete_session(id)
    }

    pub fn clear_chat_sessions(&self) -> StoreResult<()> {
        self.sessions.clear_sessions()
    }

    pub fn settings(&self) -> AiSettings {
        self.runtime.settings()
    }

    /// Turning AI off takes effect even when the choice cannot be saved.
    pub fn update_settings(&self, next: &AiSettings) -> StoreResult<()> {
        let next = next.clone().normalized();
        let previous_settings = self.settings();
        if !next.enabled {
            self.credentials.set_enabled(false);
            self.credentials.bump_epoch();
            self.runtime.bump_auth_epoch();
            self.abort_active_tasks();
            self.runtime.update_settings(next.clone());
        }

        let cleanup = self.sync_custom_server_origin(&previous_settings.provider, &next.provider);
        if !next.enabled {
            let saved = self.store.set_ai_settings(&next);
            return saved.and(cleanup);
        }

        cleanup?;
        let saved = self.store.set_ai_settings(&next);
        if saved.is_ok() {
            self.credentials.set_enabled(true);
            self.runtime.update_settings(next);
        }
        saved
    }

    fn sync_custom_server_origin(
        &self,
        previous: &AiProviderConfig,
        next: &AiProviderConfig,
    ) -> StoreResult<()> {
        if let AiProviderConfig::OpenAiCompatible {
            base_url,
            credential_key: Some(slot),
            ..
        } = next
            && slot == AI_CUSTOM_SERVER_SLOT
        {
            let next_origin = normalized_url_origin(base_url);
            let prev_origin = self
                .store
                .get_custom_server_origin()?
                .or_else(|| custom_server_origin_of(previous));
            if let Some(prev) = prev_origin {
                if next_origin.as_deref() != Some(prev.as_str()) {
                    self.credentials.delete_secret(AI_CUSTOM_SERVER_SLOT)?;
                    self.store
                        .set_custom_server_origin(next_origin.as_deref().unwrap_or(""))?;
                }
            } else if let Some(origin) = next_origin {
                self.store.set_custom_server_origin(&origin)?;
            }
        }
        Ok(())
    }

    /// Forgets every AI secret and choice, for a factory reset.
    pub fn reset(&self) -> StoreResult<()> {
        let settings = self.settings();
        self.credentials.set_enabled(false);
        self.credentials.bump_epoch();
        self.runtime.bump_auth_epoch();
        self.abort_active_tasks();
        let mut first_err = self.update_settings(&AiSettings::default()).err();
        let slots = AI_CREDENTIAL_SLOTS.into_iter();
        for slot in slots.chain(settings.provider.credential_key()) {
            if let Err(err) = self.credentials.delete_secret(slot)
                && first_err.is_none()
            {
                first_err = Some(err);
            }
        }
        for key in [
            AI_SIWC_CLIENT_ID_META_KEY,
            AI_SIWC_HOST_ID_META_KEY,
            AI_CUSTOM_SERVER_ORIGIN_META_KEY,
        ] {
            if let Err(err) = self.store.set_meta(key, "")
                && first_err.is_none()
            {
                first_err = Some(err);
            }
        }
        if let Err(err) = self.sessions.wipe_all()
            && first_err.is_none()
        {
            first_err = Some(err);
        }
        match first_err {
            Some(err) => Err(err),
            None => Ok(()),
        }
    }

    pub fn save_api_key(&self, slot: &str, secret: SecretString) -> StoreResult<()> {
        if slot == AI_CUSTOM_SERVER_SLOT
            && let Some(origin) = custom_server_origin_of(&self.settings().provider)
        {
            self.store.set_custom_server_origin(&origin)?;
        }
        self.credentials.save_secret(slot, &secret)
    }

    pub fn has_credential(&self, slot: &str) -> StoreResult<bool> {
        self.credentials.has_secret(slot)
    }

    pub fn clear_credential(&self, slot: &str) -> StoreResult<()> {
        self.credentials.delete_secret(slot)
    }

    pub async fn begin_chatgpt_sign_in(&self) -> Result<PendingChatGptSignIn, AiError> {
        let settings = self.settings();
        if !settings.enabled {
            return Err(AiError::Disabled);
        }
        let (auth_base_url, api_base_url, credential_slot) = match settings.provider {
            AiProviderConfig::ChatGptOAuth {
                auth_base_url,
                api_base_url,
                credential_key,
                ..
            } => (auth_base_url, api_base_url, credential_key),
            _ => (
                DEFAULT_CHATGPT_AUTH_BASE_URL.to_owned(),
                DEFAULT_CHATGPT_API_BASE_URL.to_owned(),
                AI_CHATGPT_OAUTH_SLOT.to_owned(),
            ),
        };

        let ext_agent_host_id = self
            .store
            .ensure_siwc_host_id()
            .map_err(|err| AiError::InvalidRequest(format!("host id error: {err}")))?;

        let existing_client_id = resolve_siwc_client_id_override_with_dotenv_paths(
            &pigeon_core::dotenv::default_dotenv_paths(),
        )
        .or_else(|| {
            self.credentials
                .load_chatgpt_credentials(&credential_slot)
                .ok()
                .flatten()
                .map(|c| c.client_id)
        })
        .or_else(|| self.store.get_siwc_client_id().ok().flatten());

        let mut config = SiwcAuthConfig::new(ext_agent_host_id);
        config.auth_base_url = auth_base_url;
        config.api_base_url = api_base_url;
        config.existing_client_id = existing_client_id;

        let started_epoch = self.credentials.current_epoch();
        let flow = SiwcAuthFlow::start(config).await?;
        Ok(PendingChatGptSignIn {
            flow,
            store: self.store.clone(),
            credentials: Arc::clone(&self.credentials),
            credential_slot,
            started_epoch,
        })
    }

    pub fn chatgpt_account_status(&self) -> Result<ChatGptAccountStatus, AiError> {
        let slot = self.active_chatgpt_slot();
        match self.credentials.load_chatgpt_credentials(&slot)? {
            Some(creds) => Ok(ChatGptAccountStatus {
                signed_in: true,
                client_id: Some(creds.client_id),
                account_email: creds.account_email,
                expires_at: creds.expires_at,
            }),
            None => Ok(ChatGptAccountStatus {
                signed_in: false,
                client_id: None,
                account_email: None,
                expires_at: None,
            }),
        }
    }

    pub fn sign_out_chatgpt(&self) -> Result<(), AiError> {
        self.credentials.bump_epoch();
        self.runtime.bump_auth_epoch();
        self.abort_active_tasks();
        let slot = self.active_chatgpt_slot();
        self.credentials
            .delete_secret(&slot)
            .map_err(|err| AiError::AuthRequired {
                provider: AiProviderKind::ChatGptOAuth,
                detail: format!("failed to clear ChatGPT credentials: {err}"),
            })
    }

    pub async fn probe_active_provider(&self) -> Result<ProviderAvailability, AiError> {
        if !self.runtime.is_enabled() {
            return Err(AiError::Disabled);
        }
        self.runtime.probe().await
    }

    pub async fn list_models(&self) -> Result<Vec<AiModelInfo>, AiError> {
        if !self.runtime.is_enabled() {
            return Err(AiError::Disabled);
        }
        self.runtime.list_models().await
    }

    pub fn run_sidebar_chat_turn(
        &self,
        session: AiChatSession,
        user_message: impl Into<String>,
        workspace_context: AiWorkspaceContext,
    ) -> Result<ChatTurnStream, AiError> {
        self.run_sidebar_chat_turn_with_images(session, user_message, Vec::new(), workspace_context)
    }

    pub fn run_sidebar_chat_turn_with_images(
        &self,
        mut session: AiChatSession,
        user_message: impl Into<String>,
        images: Vec<ChatImageAttachment>,
        workspace_context: AiWorkspaceContext,
    ) -> Result<ChatTurnStream, AiError> {
        self.ensure_capability(AiCapability::SidebarChat)?;
        if !images.is_empty() {
            validate_chat_images(&images)?;
        }
        let message = user_message.into();
        if message.trim().is_empty() && images.is_empty() {
            return Err(AiError::InvalidRequest(
                "chat user message must not be empty".to_owned(),
            ));
        }

        let runtime = Arc::clone(&self.runtime);
        let mut executor = StorePigeonToolExecutor::new(self.store.clone(), workspace_context);
        if let Some(loader) = &self.attachment_loader {
            executor = executor.with_attachment_loader(Arc::clone(loader));
        }
        let executor = Arc::new(executor);
        let (tx, rx) = mpsc::channel(64);

        let join = tokio::spawn(async move {
            let outcome = runtime
                .run_chat_turn_with_images(&mut session, message, images, executor, Some(tx))
                .await?;
            Ok((session, outcome))
        });
        self.track_active_task(join.abort_handle());

        Ok(ChatTurnStream {
            rx,
            join: Some(join),
        })
    }

    pub async fn extract_calendar_event_from_message(
        &self,
        message_id: MessageId,
        now: DateTime<Utc>,
        user_tz: &str,
    ) -> Result<ExtractedCalendarDraft, AiError> {
        self.ensure_capability(AiCapability::EventExtraction)?;

        let message = self
            .store
            .get_message(message_id)
            .map_err(|err| AiError::InvalidRequest(format!("store read failed: {err}")))?
            .ok_or_else(|| AiError::InvalidRequest(format!("message not found: {message_id}")))?;

        let (reference_now_rfc3339, message_sent_at_rfc3339) = match Tz::from_str(user_tz.trim()) {
            Ok(tz) => (
                now.with_timezone(&tz).to_rfc3339(),
                Some(message.sent_at.with_timezone(&tz).to_rfc3339()),
            ),
            Err(_) => (now.to_rfc3339(), Some(message.sent_at.to_rfc3339())),
        };

        let input = CalendarExtractionInput {
            reference_now_rfc3339,
            message_sent_at_rfc3339,
            user_timezone: user_tz.to_owned(),
            subject: message.subject.clone(),
            sender: message.from.first().map(format_address),
            body_plain: extract_message_plain_text(&self.store, &message, MAX_MESSAGE_BODY_CHARS),
        };
        extract_event_from_email(&self.runtime, &input).await
    }

    pub async fn summarize_thread(
        &self,
        thread_id: ThreadId,
    ) -> Result<ThreadCatchUpBrief, AiError> {
        self.ensure_capability(AiCapability::ThreadSummary)?;

        let detail = self
            .store
            .get_thread_detail(thread_id)
            .map_err(|err| AiError::InvalidRequest(format!("store read failed: {err}")))?
            .ok_or_else(|| AiError::InvalidRequest(format!("thread not found: {thread_id}")))?;

        let total_messages = detail.messages.len();
        let (selected_indices, omitted_message_count): (Vec<usize>, usize) =
            if total_messages <= MAX_THREAD_BRIEF_MESSAGES {
                ((0..total_messages).collect(), 0)
            } else {
                let head = SUMMARY_HEAD_CONTEXT_MESSAGES.min(MAX_THREAD_BRIEF_MESSAGES);
                let tail = MAX_THREAD_BRIEF_MESSAGES - head;
                let tail_start = total_messages.saturating_sub(tail);
                let mut indices = Vec::with_capacity(MAX_THREAD_BRIEF_MESSAGES);
                indices.extend(0..head);
                indices.extend(tail_start..total_messages);
                (indices, tail_start.saturating_sub(head))
            };

        let mut remaining_chars = MAX_THREAD_BRIEF_TOTAL_CHARS;
        let mut messages = Vec::with_capacity(selected_indices.len());
        for idx in selected_indices {
            let msg = &detail.messages[idx];
            let max_for_msg = remaining_chars.min(MAX_MESSAGE_BODY_CHARS);
            let body_plain = extract_message_plain_text(&self.store, msg, max_for_msg);
            remaining_chars = remaining_chars.saturating_sub(body_plain.chars().count());
            messages.push(ThreadBriefMessage {
                message_id: msg.id.to_string(),
                message_index: idx + 1,
                sender: msg
                    .from
                    .first()
                    .map(format_address)
                    .unwrap_or_else(|| "unknown".to_owned()),
                sent_at: msg.sent_at.to_rfc3339(),
                body_plain,
            });
        }

        let input = ThreadBriefInput {
            thread_subject: detail.thread.subject,
            messages,
            omitted_message_count,
        };
        summarize_thread(&self.runtime, &input).await
    }

    /// `now` is in the time zone of the user, whose "yesterday" this is about.
    pub async fn compile_natural_search<Z: TimeZone>(
        &self,
        query: &str,
        now: DateTime<Z>,
    ) -> Result<CompiledMailSearch, AiError> {
        self.ensure_capability(AiCapability::NaturalLanguageSearch)?;

        let accounts = self
            .store
            .list_accounts()
            .map_err(|err| AiError::InvalidRequest(format!("store read failed: {err}")))?;
        let mut folder_set = BTreeSet::new();
        for account in accounts {
            let collections = self
                .store
                .list_collections(account.id)
                .map_err(|err| AiError::InvalidRequest(format!("store read failed: {err}")))?;
            for collection in collections {
                let name = collection.display_name.trim();
                if !name.is_empty() {
                    folder_set.insert(name.to_owned());
                }
            }
        }

        let input = NaturalSearchInput {
            query: query.to_owned(),
            current_date: now.date_naive().format("%Y-%m-%d").to_string(),
            folder_names: folder_set.into_iter().collect(),
        };
        compile_natural_search(&self.runtime, &input).await
    }

    pub async fn draft_reply(
        &self,
        thread_id: ThreadId,
        instructions: &str,
        include_sent_voice_samples: bool,
        free_slot_window: Option<(DateTime<Utc>, DateTime<Utc>, u32)>,
    ) -> Result<ComposeDraft, AiError> {
        self.ensure_capability(AiCapability::ComposeAssist)?;

        let detail = self
            .store
            .get_thread_detail(thread_id)
            .map_err(|err| AiError::InvalidRequest(format!("store read failed: {err}")))?
            .ok_or_else(|| AiError::InvalidRequest(format!("thread not found: {thread_id}")))?;

        let own_emails: Vec<String> = self
            .store
            .get_account(detail.thread.account_id)
            .map_err(|err| AiError::InvalidRequest(format!("store read failed: {err}")))?
            .map(|acc| acc.primary_email.trim().to_ascii_lowercase())
            .filter(|email| !email.is_empty())
            .into_iter()
            .collect();

        let target_message = detail
            .messages
            .iter()
            .rev()
            .find(|msg| !msg.is_draft && !message_is_from_self(msg, &own_emails))
            .or_else(|| detail.messages.iter().rev().find(|msg| !msg.is_draft))
            .or_else(|| detail.messages.last())
            .ok_or_else(|| {
                AiError::InvalidRequest(format!("thread has no messages: {thread_id}"))
            })?;

        let non_draft_messages: Vec<&Message> =
            detail.messages.iter().filter(|m| !m.is_draft).collect();
        let history_start = non_draft_messages
            .len()
            .saturating_sub(DRAFT_REPLY_HISTORY_LIMIT);
        let thread_messages: Vec<DraftReplyThreadMessage> = non_draft_messages[history_start..]
            .iter()
            .map(|msg| DraftReplyThreadMessage {
                sender: msg
                    .from
                    .first()
                    .map(format_address)
                    .unwrap_or_else(|| "unknown".to_owned()),
                sent_at: msg.sent_at.to_rfc3339(),
                from_self: message_is_from_self(msg, &own_emails),
                body_plain: extract_message_plain_text(&self.store, msg, MAX_MESSAGE_BODY_CHARS),
            })
            .collect();

        let sent_style_samples = if include_sent_voice_samples {
            self.store
                .list_recent_sent_messages(detail.thread.account_id, SENT_VOICE_SAMPLE_LIMIT)
                .map_err(|err| AiError::InvalidRequest(format!("store read failed: {err}")))?
                .into_iter()
                .map(|msg| {
                    extract_message_plain_text(&self.store, &msg, SENT_VOICE_SAMPLE_MAX_CHARS)
                })
                .filter(|body| !body.trim().is_empty())
                .collect()
        } else {
            Vec::new()
        };

        let free_calendar_slots = match free_slot_window {
            Some((start, end, duration_minutes)) => {
                compute_free_slots(&self.store, start, end, duration_minutes, None, None)
                    .map_err(AiError::InvalidRequest)?
                    .into_iter()
                    .map(|slot| FreeCalendarSlot {
                        start_rfc3339: slot.start.to_rfc3339(),
                        end_rfc3339: slot.end.to_rfc3339(),
                        label: None,
                    })
                    .collect()
            }
            None => Vec::new(),
        };

        let input = DraftReplyInput {
            original_subject: target_message.subject.clone(),
            original_sender: target_message
                .from
                .first()
                .map(format_address)
                .unwrap_or_else(|| "unknown".to_owned()),
            original_body: extract_message_plain_text(
                &self.store,
                target_message,
                MAX_MESSAGE_BODY_CHARS,
            ),
            user_intent: instructions.to_owned(),
            thread_messages,
            sent_style_samples,
            free_calendar_slots,
        };
        draft_reply(&self.runtime, &input).await
    }

    pub async fn rewrite_selection(
        &self,
        text: &str,
        surrounding_context: Option<&str>,
        transform: RewriteTransform,
    ) -> Result<RewrittenText, AiError> {
        self.ensure_capability(AiCapability::ComposeAssist)?;

        let input = RewriteSelectionInput {
            selection: text.to_owned(),
            surrounding_context: surrounding_context.map(str::to_owned),
            transform,
        };
        rewrite_selection(&self.runtime, &input).await
    }

    fn ensure_capability(&self, capability: AiCapability) -> Result<(), AiError> {
        if !self.runtime.is_capability_enabled(capability) {
            return Err(AiError::Disabled);
        }
        Ok(())
    }

    fn active_chatgpt_slot(&self) -> String {
        match self.settings().provider {
            AiProviderConfig::ChatGptOAuth { credential_key, .. } => credential_key,
            _ => AI_CHATGPT_OAUTH_SLOT.to_owned(),
        }
    }
}

fn format_address(addr: &EmailAddress) -> String {
    match addr
        .name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(name) => format!("{name} <{}>", addr.email),
        None => addr.email.clone(),
    }
}

fn message_is_from_self(msg: &Message, own_emails: &[String]) -> bool {
    if own_emails.is_empty() || msg.from.is_empty() {
        return false;
    }
    msg.from.iter().all(|addr| {
        let sender = addr.email.trim().to_ascii_lowercase();
        own_emails.iter().any(|own| own == &sender)
    })
}

fn custom_server_origin_of(provider: &AiProviderConfig) -> Option<String> {
    match provider {
        AiProviderConfig::OpenAiCompatible {
            base_url,
            credential_key: Some(slot),
            ..
        } if slot == AI_CUSTOM_SERVER_SLOT => normalized_url_origin(base_url),
        _ => None,
    }
}

pub fn resolve_siwc_client_id_override_with_dotenv_paths(
    dotenv_paths: &[PathBuf],
) -> Option<String> {
    resolve_siwc_client_id_from_lookup(|key| {
        std::env::var(key)
            .ok()
            .filter(|v| !v.trim().is_empty())
            .or_else(|| pigeon_core::dotenv::resolve_env_key_from_dotenv_paths(key, dotenv_paths))
    })
}
