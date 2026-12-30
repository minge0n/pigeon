use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::AtomicU8;

use async_trait::async_trait;
use base64::Engine as _;
use base64::engine::general_purpose::{URL_SAFE, URL_SAFE_NO_PAD};
use chrono::DateTime;
use pigeon_core::mime::{
    PartDisposition, classify_attachment_is_inline, decode_text_bytes,
    extract_charset_from_content_type, extract_html_referenced_cids, fallback_attachment_filename,
    normalize_content_id, parse_mime_message,
};
use pigeon_core::model::{
    AccountId, AccountIdentity, BackfillOutcome, BackfillRequest, CollectionKind,
    DEFAULT_RECENT_FULL_BODY_COUNT, DeferredAttachmentMeta, FolderPath, HydratedPayload,
    HydrationMode, ItipMethod, MutationId, MutationReceipt, ProviderCapabilities, RemoteCollection,
    RemoteMessageRef, SyncCursor, SyncDeltaItem, SyncProgress, SystemRole, normalize_filename_nfc,
};
use pigeon_store::MutationTargetMessage;
use serde::Deserialize;
use serde_json::json;
use tokio::sync::Semaphore;
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;

use crate::driver::{
    AccountSyncDriver, ConnectorError, MAX_CALENDAR_ICS_BYTES, MailStorePort, PullOutcome,
    PullScope, RealtimeWakeReason, RemoteAttachmentPayload, RemoteAttachmentRef, RemoteMutation,
    RemoteSearchQuery, SyncContext, SyntheticCalendarPart, build_rfc5322_header_bytes,
    extract_content_type_method, push_deduped_calendar_part, synthesize_body_only_rfc5322,
};
use crate::google_api::DEFAULT_GMAIL_API_BASE_URL;
use crate::google_api::http::{
    GoogleApiError, GoogleHttpClient, GoogleHttpConfig, percent_encode_segment,
};
use crate::google_cal_oauth::BearerTokenProvider;
use crate::imap_smtp::{ImapAuth, ImapIdleConfig, ImapIdleWatcher};

pub const GMAIL_ALL_MAIL_REMOTE_ID: &str = "ALL_MAIL";
const DEFAULT_INITIAL_SYNC_PAGE_SIZE: u32 = 100;
const DEFAULT_MAX_CONCURRENT_FETCHES: usize = 10;
const DELTA_FLUSH_BATCH_SIZE: usize = 20;
const PHASE1_THREAD_EXPAND_BATCH_SIZE: usize = 20;
const GMAIL_BATCH_MODIFY_MAX_IDS: usize = 1000;
const GMAIL_INLINE_PART_ATTACHMENT_ID: &str = "__inline_part__";
const GMAIL_METADATA_HEADERS: [&str; 9] = [
    "Subject",
    "From",
    "To",
    "Cc",
    "Reply-To",
    "Date",
    "Message-ID",
    "In-Reply-To",
    "References",
];

#[derive(Debug, Clone)]
pub struct GmailApiConfig {
    pub base_url: String,
    pub http: GoogleHttpConfig,
    pub initial_sync_page_size: u32,
    pub max_concurrent_fetches: usize,
    pub recent_full_body_count: usize,
    pub imap_idle: Option<ImapIdleConfig>,
}

impl Default for GmailApiConfig {
    fn default() -> Self {
        Self {
            base_url: DEFAULT_GMAIL_API_BASE_URL.to_string(),
            http: GoogleHttpConfig::default(),
            initial_sync_page_size: DEFAULT_INITIAL_SYNC_PAGE_SIZE,
            max_concurrent_fetches: DEFAULT_MAX_CONCURRENT_FETCHES,
            recent_full_body_count: DEFAULT_RECENT_FULL_BODY_COUNT as usize,
            imap_idle: None,
        }
    }
}

impl GmailApiConfig {
    pub fn with_base_url(mut self, base_url: impl Into<String>) -> Self {
        self.base_url = base_url.into().trim_end_matches('/').to_string();
        self
    }

    pub fn with_http_config(mut self, http: GoogleHttpConfig) -> Self {
        self.http = http;
        self
    }

    pub fn with_recent_full_body_count(mut self, count: usize) -> Self {
        self.recent_full_body_count = count;
        self
    }

    pub fn with_imap_idle(mut self, config: ImapIdleConfig) -> Self {
        self.imap_idle = Some(config);
        self
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GmailProfile {
    pub email_address: String,
    #[serde(default)]
    pub messages_total: u64,
    #[serde(default)]
    pub threads_total: u64,
    #[serde(default)]
    pub history_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GmailSendAs {
    pub send_as_email: String,
    #[serde(default)]
    pub display_name: Option<String>,
    #[serde(default)]
    pub signature: Option<String>,
    #[serde(default)]
    pub is_primary: bool,
    #[serde(default)]
    pub is_default: bool,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct GmailSendAsList {
    #[serde(default)]
    send_as: Vec<GmailSendAs>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GmailLabel {
    pub id: String,
    pub name: String,
    #[serde(default, rename = "type")]
    pub label_type: Option<String>,
}

#[derive(Debug, Deserialize)]
struct GmailLabelList {
    #[serde(default)]
    labels: Vec<GmailLabel>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GmailMessageStub {
    pub id: String,
    #[serde(default)]
    pub thread_id: Option<String>,
    #[serde(default)]
    pub label_ids: Option<Vec<String>>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GmailMessageList {
    #[serde(default)]
    pub messages: Vec<GmailMessageStub>,
    #[serde(default)]
    pub next_page_token: Option<String>,
    #[serde(default)]
    pub result_size_estimate: Option<u32>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GmailRawMessage {
    pub id: String,
    #[serde(default)]
    pub thread_id: Option<String>,
    #[serde(default)]
    pub label_ids: Vec<String>,
    #[serde(default)]
    pub snippet: Option<String>,
    #[serde(default)]
    pub history_id: Option<String>,
    #[serde(default)]
    pub internal_date: Option<String>,
    #[serde(default)]
    pub raw: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GmailHeader {
    pub name: String,
    #[serde(default)]
    pub value: String,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GmailPartBody {
    #[serde(default)]
    pub attachment_id: Option<String>,
    #[serde(default)]
    pub size: u64,
    #[serde(default)]
    pub data: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GmailMessagePart {
    #[serde(default)]
    pub part_id: String,
    #[serde(default)]
    pub mime_type: String,
    #[serde(default)]
    pub filename: String,
    #[serde(default)]
    pub headers: Vec<GmailHeader>,
    #[serde(default)]
    pub body: Option<GmailPartBody>,
    #[serde(default)]
    pub parts: Vec<GmailMessagePart>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GmailStructuredMessage {
    pub id: String,
    #[serde(default)]
    pub thread_id: Option<String>,
    #[serde(default)]
    pub label_ids: Vec<String>,
    #[serde(default)]
    pub snippet: Option<String>,
    #[serde(default)]
    pub history_id: Option<String>,
    #[serde(default)]
    pub internal_date: Option<String>,
    #[serde(default)]
    pub payload: Option<GmailMessagePart>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GmailThread {
    pub id: String,
    #[serde(default)]
    pub history_id: Option<String>,
    #[serde(default)]
    pub messages: Vec<GmailStructuredMessage>,
}

#[derive(Debug, Deserialize)]
struct GmailAttachmentResponse {
    #[serde(default)]
    data: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct GmailHistoryList {
    #[serde(default)]
    history: Vec<GmailHistoryRecord>,
    #[serde(default)]
    next_page_token: Option<String>,
    #[serde(default)]
    history_id: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct GmailHistoryRecord {
    #[serde(default)]
    messages_added: Vec<GmailHistoryMessage>,
    #[serde(default)]
    messages_deleted: Vec<GmailHistoryMessage>,
    #[serde(default)]
    labels_added: Vec<GmailHistoryLabelChange>,
    #[serde(default)]
    labels_removed: Vec<GmailHistoryLabelChange>,
}

#[derive(Debug, Deserialize)]
struct GmailHistoryMessage {
    message: GmailMessageStub,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct GmailHistoryLabelChange {
    message: GmailMessageStub,
    #[serde(default)]
    label_ids: Vec<String>,
}

#[derive(Debug, Deserialize)]
struct GmailDraftResponse {
    id: String,
    #[serde(default)]
    message: Option<GmailMessageStub>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct GmailSendResponse {
    id: String,
    #[serde(default)]
    thread_id: Option<String>,
}

#[derive(Clone)]
pub struct GmailApiClient {
    http: GoogleHttpClient,
    base_url: String,
}

impl GmailApiClient {
    pub fn new(
        token_source: Arc<dyn BearerTokenProvider>,
        config: GmailApiConfig,
    ) -> Result<Self, ConnectorError> {
        let http = GoogleHttpClient::new(token_source, config.http)?;
        Ok(Self {
            http,
            base_url: config.base_url.trim_end_matches('/').to_string(),
        })
    }

    fn url(&self, path: &str) -> String {
        format!("{}/gmail/v1/users/me{path}", self.base_url)
    }

    pub async fn get_profile(&self) -> Result<GmailProfile, GoogleApiError> {
        let resp = self.http.get(&self.url("/profile"), &[]).await?;
        resp.json().map_err(GoogleApiError::Connector)
    }

    pub async fn list_send_as(&self) -> Result<Vec<GmailSendAs>, GoogleApiError> {
        let resp = self.http.get(&self.url("/settings/sendAs"), &[]).await?;
        let list: GmailSendAsList = resp.json().map_err(GoogleApiError::Connector)?;
        Ok(list.send_as)
    }

    pub async fn primary_send_as(&self) -> Result<Option<GmailSendAs>, GoogleApiError> {
        let aliases = self.list_send_as().await?;
        Ok(aliases
            .iter()
            .find(|a| a.is_primary)
            .or_else(|| aliases.iter().find(|a| a.is_default))
            .or_else(|| aliases.first())
            .cloned())
    }

    pub async fn list_labels(&self) -> Result<Vec<GmailLabel>, GoogleApiError> {
        let resp = self.http.get(&self.url("/labels"), &[]).await?;
        let list: GmailLabelList = resp.json().map_err(GoogleApiError::Connector)?;
        Ok(list.labels)
    }

    pub async fn list_messages(
        &self,
        query: Option<&str>,
        label_ids: &[&str],
        max_results: u32,
        page_token: Option<&str>,
        include_spam_trash: bool,
    ) -> Result<GmailMessageList, GoogleApiError> {
        let mut params = vec![("maxResults", max_results.clamp(1, 500).to_string())];
        if let Some(q) = query.filter(|s| !s.trim().is_empty()) {
            params.push(("q", q.to_string()));
        }
        for label in label_ids {
            params.push(("labelIds", (*label).to_string()));
        }
        if let Some(token) = page_token.filter(|s| !s.is_empty()) {
            params.push(("pageToken", token.to_string()));
        }
        if include_spam_trash {
            params.push(("includeSpamTrash", "true".to_string()));
        }
        let resp = self.http.get(&self.url("/messages"), &params).await?;
        resp.json().map_err(GoogleApiError::Connector)
    }

    pub async fn get_message_minimal(&self, id: &str) -> Result<GmailMessageStub, GoogleApiError> {
        let encoded = percent_encode_segment(id);
        let resp = self
            .http
            .get(
                &self.url(&format!("/messages/{encoded}")),
                &[("format", "minimal".to_string())],
            )
            .await?;
        resp.json().map_err(GoogleApiError::Connector)
    }

    pub async fn get_message_raw(&self, id: &str) -> Result<GmailRawMessage, GoogleApiError> {
        let encoded = percent_encode_segment(id);
        let resp = self
            .http
            .get(
                &self.url(&format!("/messages/{encoded}")),
                &[("format", "raw".to_string())],
            )
            .await?;
        resp.json().map_err(GoogleApiError::Connector)
    }

    pub async fn get_message_full(
        &self,
        id: &str,
    ) -> Result<GmailStructuredMessage, GoogleApiError> {
        let encoded = percent_encode_segment(id);
        let resp = self
            .http
            .get(
                &self.url(&format!("/messages/{encoded}")),
                &[("format", "full".to_string())],
            )
            .await?;
        resp.json().map_err(GoogleApiError::Connector)
    }

    pub async fn get_message_metadata(
        &self,
        id: &str,
    ) -> Result<GmailStructuredMessage, GoogleApiError> {
        let encoded = percent_encode_segment(id);
        let mut params = Vec::with_capacity(1 + GMAIL_METADATA_HEADERS.len());
        params.push(("format", "metadata".to_string()));
        for header in GMAIL_METADATA_HEADERS {
            params.push(("metadataHeaders", header.to_string()));
        }
        let resp = self
            .http
            .get(&self.url(&format!("/messages/{encoded}")), &params)
            .await?;
        resp.json().map_err(GoogleApiError::Connector)
    }

    pub async fn get_thread_metadata(
        &self,
        thread_id: &str,
    ) -> Result<GmailThread, GoogleApiError> {
        let encoded = percent_encode_segment(thread_id);
        let mut params = Vec::with_capacity(1 + GMAIL_METADATA_HEADERS.len());
        params.push(("format", "metadata".to_string()));
        for header in GMAIL_METADATA_HEADERS {
            params.push(("metadataHeaders", header.to_string()));
        }
        let resp = self
            .http
            .get(&self.url(&format!("/threads/{encoded}")), &params)
            .await?;
        resp.json().map_err(GoogleApiError::Connector)
    }

    pub async fn get_thread_minimal(&self, thread_id: &str) -> Result<GmailThread, GoogleApiError> {
        let encoded = percent_encode_segment(thread_id);
        let resp = self
            .http
            .get(
                &self.url(&format!("/threads/{encoded}")),
                &[("format", "minimal".to_string())],
            )
            .await?;
        resp.json().map_err(GoogleApiError::Connector)
    }

    pub async fn get_attachment(
        &self,
        message_id: &str,
        attachment_id: &str,
    ) -> Result<Vec<u8>, GoogleApiError> {
        let encoded_msg = percent_encode_segment(message_id);
        let encoded_att = percent_encode_segment(attachment_id);
        let resp = self
            .http
            .get(
                &self.url(&format!(
                    "/messages/{encoded_msg}/attachments/{encoded_att}"
                )),
                &[],
            )
            .await?;
        let payload: GmailAttachmentResponse = resp.json().map_err(GoogleApiError::Connector)?;
        let encoded = payload.data.ok_or_else(|| {
            GoogleApiError::Connector(ConnectorError::Permanent(
                "Gmail attachment response did not contain data".to_string(),
            ))
        })?;
        decode_gmail_base64url(&encoded).map_err(GoogleApiError::Connector)
    }

    async fn list_history(
        &self,
        start_history_id: &str,
        page_token: Option<&str>,
    ) -> Result<GmailHistoryList, GoogleApiError> {
        let mut params = vec![("startHistoryId", start_history_id.to_string())];
        if let Some(token) = page_token.filter(|s| !s.is_empty()) {
            params.push(("pageToken", token.to_string()));
        }
        let resp = self.http.get(&self.url("/history"), &params).await?;
        resp.json().map_err(GoogleApiError::Connector)
    }

    pub async fn modify_message(
        &self,
        id: &str,
        add_labels: &[String],
        remove_labels: &[String],
    ) -> Result<(), GoogleApiError> {
        let encoded = percent_encode_segment(id);
        let body = json!({
            "addLabelIds": add_labels,
            "removeLabelIds": remove_labels,
        });
        self.http
            .post_json(
                &self.url(&format!("/messages/{encoded}/modify")),
                &[],
                Some(&body),
                &[],
            )
            .await?;
        Ok(())
    }

    pub async fn batch_modify_messages(
        &self,
        ids: &[String],
        add_labels: &[String],
        remove_labels: &[String],
    ) -> Result<(), GoogleApiError> {
        if ids.is_empty() {
            return Ok(());
        }
        for chunk in ids.chunks(GMAIL_BATCH_MODIFY_MAX_IDS) {
            let body = json!({
                "ids": chunk,
                "addLabelIds": add_labels,
                "removeLabelIds": remove_labels,
            });
            self.http
                .post_json(&self.url("/messages/batchModify"), &[], Some(&body), &[])
                .await?;
        }
        Ok(())
    }

    pub async fn modify_thread(
        &self,
        thread_id: &str,
        add_labels: &[String],
        remove_labels: &[String],
    ) -> Result<(), GoogleApiError> {
        let encoded = percent_encode_segment(thread_id);
        let body = json!({
            "addLabelIds": add_labels,
            "removeLabelIds": remove_labels,
        });
        self.http
            .post_json(
                &self.url(&format!("/threads/{encoded}/modify")),
                &[],
                Some(&body),
                &[],
            )
            .await?;
        Ok(())
    }

    pub async fn trash_thread(&self, thread_id: &str) -> Result<(), GoogleApiError> {
        let encoded = percent_encode_segment(thread_id);
        self.http
            .post_json(
                &self.url(&format!("/threads/{encoded}/trash")),
                &[],
                None,
                &[],
            )
            .await?;
        Ok(())
    }

    pub async fn untrash_thread(&self, thread_id: &str) -> Result<(), GoogleApiError> {
        let encoded = percent_encode_segment(thread_id);
        self.http
            .post_json(
                &self.url(&format!("/threads/{encoded}/untrash")),
                &[],
                None,
                &[],
            )
            .await?;
        Ok(())
    }

    pub async fn trash_message(&self, message_id: &str) -> Result<(), GoogleApiError> {
        let encoded = percent_encode_segment(message_id);
        self.http
            .post_json(
                &self.url(&format!("/messages/{encoded}/trash")),
                &[],
                None,
                &[],
            )
            .await?;
        Ok(())
    }

    pub async fn untrash_message(&self, message_id: &str) -> Result<(), GoogleApiError> {
        let encoded = percent_encode_segment(message_id);
        self.http
            .post_json(
                &self.url(&format!("/messages/{encoded}/untrash")),
                &[],
                None,
                &[],
            )
            .await?;
        Ok(())
    }

    pub async fn get_draft_message_id(
        &self,
        draft_id: &str,
    ) -> Result<Option<String>, GoogleApiError> {
        let encoded = percent_encode_segment(draft_id);
        let resp = self
            .http
            .get(
                &self.url(&format!("/drafts/{encoded}")),
                &[("format", "minimal".to_string())],
            )
            .await?;
        let draft: GmailDraftResponse = resp.json().map_err(GoogleApiError::Connector)?;
        Ok(draft.message.map(|m| m.id))
    }

    pub async fn delete_message(&self, message_id: &str) -> Result<(), GoogleApiError> {
        let encoded = percent_encode_segment(message_id);
        self.http
            .delete(&self.url(&format!("/messages/{encoded}")), &[], &[])
            .await?;
        Ok(())
    }

    pub async fn delete_thread(&self, thread_id: &str) -> Result<(), GoogleApiError> {
        let encoded = percent_encode_segment(thread_id);
        self.http
            .delete(&self.url(&format!("/threads/{encoded}")), &[], &[])
            .await?;
        Ok(())
    }

    pub async fn create_draft(
        &self,
        raw_rfc5322: &[u8],
        remote_thread_id: Option<&str>,
    ) -> Result<(String, Option<String>, Option<String>), GoogleApiError> {
        let encoded_raw = URL_SAFE_NO_PAD.encode(raw_rfc5322);
        let mut message = json!({ "raw": encoded_raw });
        if let Some(tid) = remote_thread_id.filter(|s| !s.is_empty()) {
            message["threadId"] = json!(tid);
        }
        let body = json!({ "message": message });
        let resp = self
            .http
            .post_json(&self.url("/drafts"), &[], Some(&body), &[])
            .await?;
        let draft: GmailDraftResponse = resp.json().map_err(GoogleApiError::Connector)?;
        let message_id = draft.message.as_ref().map(|m| m.id.clone());
        let thread_id = draft.message.and_then(|m| m.thread_id);
        Ok((draft.id, message_id, thread_id))
    }

    pub async fn update_draft(
        &self,
        draft_id: &str,
        raw_rfc5322: &[u8],
        remote_thread_id: Option<&str>,
    ) -> Result<(String, Option<String>, Option<String>), GoogleApiError> {
        let encoded = percent_encode_segment(draft_id);
        let encoded_raw = URL_SAFE_NO_PAD.encode(raw_rfc5322);
        let mut message = json!({ "raw": encoded_raw });
        if let Some(tid) = remote_thread_id.filter(|s| !s.is_empty()) {
            message["threadId"] = json!(tid);
        }
        let body = json!({ "message": message });
        let resp = self
            .http
            .put_json(
                &self.url(&format!("/drafts/{encoded}")),
                &[],
                Some(&body),
                &[],
            )
            .await?;
        let draft: GmailDraftResponse = resp.json().map_err(GoogleApiError::Connector)?;
        let message_id = draft.message.as_ref().map(|m| m.id.clone());
        let thread_id = draft.message.and_then(|m| m.thread_id);
        Ok((draft.id, message_id, thread_id))
    }

    pub async fn delete_draft(&self, draft_id: &str) -> Result<(), GoogleApiError> {
        let encoded = percent_encode_segment(draft_id);
        match self
            .http
            .delete(&self.url(&format!("/drafts/{encoded}")), &[], &[])
            .await
        {
            Ok(_) => Ok(()),
            Err(err) if err.is_not_found() => Ok(()),
            Err(err) => Err(err),
        }
    }

    pub async fn send_message(
        &self,
        raw_rfc5322: &[u8],
        remote_thread_id: Option<&str>,
    ) -> Result<(String, Option<String>), GoogleApiError> {
        let encoded_raw = URL_SAFE_NO_PAD.encode(raw_rfc5322);
        let mut body = json!({ "raw": encoded_raw });
        if let Some(tid) = remote_thread_id.filter(|s| !s.is_empty()) {
            body["threadId"] = json!(tid);
        }
        let resp = self
            .http
            .post_json(&self.url("/messages/send"), &[], Some(&body), &[])
            .await?;
        let sent: GmailSendResponse = resp.json().map_err(GoogleApiError::Connector)?;
        Ok((sent.id, sent.thread_id))
    }
}

pub struct GmailApiDriver {
    client: GmailApiClient,
    capabilities: ProviderCapabilities,
    initial_sync_page_size: u32,
    max_concurrent_fetches: usize,
    recent_full_body_count: usize,
    known_collection_ids: HashSet<String>,
    idle_watcher: Option<ImapIdleWatcher>,
    attempted_send_message_ids: HashSet<String>,
    draft_message_ids: HashMap<String, String>,
    expanded_thread_ids: HashSet<String>,
    pending_initial_history_id: Option<String>,
    phase1_fetched_ids: HashSet<String>,
    phase1_full_body_count: usize,
    phase1_active_threads: Vec<String>,
    pending_history_remainder: Option<PendingGmailHistory>,
    history_completed_at_id: Option<String>,
}

impl GmailApiDriver {
    pub fn new(
        token_source: Arc<dyn BearerTokenProvider>,
        config: GmailApiConfig,
    ) -> Result<Self, ConnectorError> {
        let initial_sync_page_size = config.initial_sync_page_size.clamp(1, 500);
        let max_concurrent_fetches = config.max_concurrent_fetches.clamp(1, 16);
        let recent_full_body_count = config.recent_full_body_count;
        let idle_watcher = config.imap_idle.clone().map(|idle_cfg| {
            let auth = ImapAuth::dynamic_xoauth2(
                idle_cfg.account_email.clone(),
                Arc::clone(&token_source),
            );
            ImapIdleWatcher::new("Gmail", idle_cfg, auth)
        });
        let mut capabilities = ProviderCapabilities::google_api_default();
        capabilities.supports_push_idle = idle_watcher.is_some();
        let client = GmailApiClient::new(token_source, config)?;
        Ok(Self {
            client,
            capabilities,
            initial_sync_page_size,
            max_concurrent_fetches,
            recent_full_body_count,
            known_collection_ids: default_system_collection_ids(),
            idle_watcher,
            attempted_send_message_ids: HashSet::new(),
            draft_message_ids: HashMap::new(),
            expanded_thread_ids: HashSet::new(),
            pending_initial_history_id: None,
            phase1_fetched_ids: HashSet::new(),
            phase1_full_body_count: 0,
            phase1_active_threads: Vec::new(),
            pending_history_remainder: None,
            history_completed_at_id: None,
        })
    }

    pub fn with_sleep_wake_receiver(mut self, rx: async_channel::Receiver<()>) -> Self {
        if let Some(watcher) = &mut self.idle_watcher {
            watcher.set_sleep_wake_receiver(rx);
        }
        self
    }

    async fn fetch_full_messages_bounded(
        &self,
        ids: &[String],
    ) -> Result<Vec<HydratedPayload>, ConnectorError> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let semaphore = Arc::new(Semaphore::new(self.max_concurrent_fetches));
        let mut join_set = JoinSet::new();
        for (idx, id) in ids.iter().enumerate() {
            let permit = semaphore
                .clone()
                .acquire_owned()
                .await
                .map_err(|_| ConnectorError::Transient("fetch semaphore closed".to_string()))?;
            let client = self.client.clone();
            let id = id.clone();
            join_set.spawn(async move {
                let _permit = permit;
                let res = fetch_gmail_message_and_parts(&client, &id).await;
                (idx, id, res)
            });
        }

        let mut ordered: BTreeMap<usize, HydratedPayload> = BTreeMap::new();
        while let Some(joined) = join_set.join_next().await {
            let (idx, _id, res) = joined
                .map_err(|err| ConnectorError::Transient(format!("fetch task failed: {err}")))?;
            match res {
                Ok((full_msg, extracted)) => {
                    ordered.insert(idx, self.build_full_message_payload(full_msg, extracted)?);
                }
                Err(err) if err.is_not_found() => {}
                Err(err) => return Err(err.into_connector_error()),
            }
        }
        Ok(ordered.into_values().collect())
    }

    async fn fetch_metadata_messages_bounded(
        &self,
        ids: &[String],
    ) -> Result<Vec<HydratedPayload>, ConnectorError> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let semaphore = Arc::new(Semaphore::new(self.max_concurrent_fetches));
        let mut join_set = JoinSet::new();
        for (idx, id) in ids.iter().enumerate() {
            let permit = semaphore
                .clone()
                .acquire_owned()
                .await
                .map_err(|_| ConnectorError::Transient("fetch semaphore closed".to_string()))?;
            let client = self.client.clone();
            let id = id.clone();
            join_set.spawn(async move {
                let _permit = permit;
                let res = client.get_message_metadata(&id).await;
                (idx, id, res)
            });
        }

        let mut ordered: BTreeMap<usize, HydratedPayload> = BTreeMap::new();
        while let Some(joined) = join_set.join_next().await {
            let (idx, _id, res) = joined
                .map_err(|err| ConnectorError::Transient(format!("fetch task failed: {err}")))?;
            match res {
                Ok(meta_msg) => {
                    ordered.insert(idx, self.metadata_message_to_payload(meta_msg));
                }
                Err(err) if err.is_not_found() => {}
                Err(err) => return Err(err.into_connector_error()),
            }
        }
        Ok(ordered.into_values().collect())
    }

    async fn fetch_threads_metadata_bounded(
        &self,
        thread_ids: &[String],
    ) -> Result<Vec<GmailThread>, ConnectorError> {
        let mut unique_ids = Vec::new();
        let mut seen = HashSet::new();
        for tid in thread_ids {
            let trimmed = tid.trim();
            if !trimmed.is_empty() && seen.insert(trimmed.to_string()) {
                unique_ids.push(trimmed.to_string());
            }
        }
        if unique_ids.is_empty() {
            return Ok(Vec::new());
        }
        let semaphore = Arc::new(Semaphore::new(self.max_concurrent_fetches));
        let mut join_set = JoinSet::new();
        for (idx, tid) in unique_ids.into_iter().enumerate() {
            let permit = semaphore
                .clone()
                .acquire_owned()
                .await
                .map_err(|_| ConnectorError::Transient("fetch semaphore closed".to_string()))?;
            let client = self.client.clone();
            join_set.spawn(async move {
                let _permit = permit;
                let res = client.get_thread_metadata(&tid).await;
                (idx, res)
            });
        }

        let mut ordered: BTreeMap<usize, GmailThread> = BTreeMap::new();
        while let Some(joined) = join_set.join_next().await {
            let (idx, res) = joined
                .map_err(|err| ConnectorError::Transient(format!("fetch task failed: {err}")))?;
            match res {
                Ok(thread) => {
                    ordered.insert(idx, thread);
                }
                Err(err) if err.is_not_found() => {}
                Err(err) => return Err(err.into_connector_error()),
            }
        }
        Ok(ordered.into_values().collect())
    }

    async fn fetch_threads_minimal_bounded(
        &self,
        thread_ids: &[String],
    ) -> Result<Vec<GmailThread>, ConnectorError> {
        let mut unique_ids = Vec::new();
        let mut seen = HashSet::new();
        for tid in thread_ids {
            let trimmed = tid.trim();
            if !trimmed.is_empty() && seen.insert(trimmed.to_string()) {
                unique_ids.push(trimmed.to_string());
            }
        }
        if unique_ids.is_empty() {
            return Ok(Vec::new());
        }
        let semaphore = Arc::new(Semaphore::new(self.max_concurrent_fetches));
        let mut join_set = JoinSet::new();
        for (idx, tid) in unique_ids.into_iter().enumerate() {
            let permit = semaphore
                .clone()
                .acquire_owned()
                .await
                .map_err(|_| ConnectorError::Transient("fetch semaphore closed".to_string()))?;
            let client = self.client.clone();
            join_set.spawn(async move {
                let _permit = permit;
                let res = client.get_thread_minimal(&tid).await;
                (idx, res)
            });
        }

        let mut ordered: BTreeMap<usize, GmailThread> = BTreeMap::new();
        while let Some(joined) = join_set.join_next().await {
            let (idx, res) = joined
                .map_err(|err| ConnectorError::Transient(format!("fetch task failed: {err}")))?;
            match res {
                Ok(thread) => {
                    ordered.insert(idx, thread);
                }
                Err(err) if err.is_not_found() => {}
                Err(err) => return Err(err.into_connector_error()),
            }
        }
        Ok(ordered.into_values().collect())
    }

    fn build_full_message_payload(
        &self,
        msg: GmailStructuredMessage,
        extracted: ExtractedGmailParts,
    ) -> Result<HydratedPayload, ConnectorError> {
        let is_unread = msg.label_ids.iter().any(|l| l == "UNREAD");
        let is_starred = msg.label_ids.iter().any(|l| l == "STARRED");
        let is_draft = msg.label_ids.iter().any(|l| l == "DRAFT");
        let collection_remote_ids =
            map_message_labels_to_collections(&msg.label_ids, &self.known_collection_ids);
        let internal_date = msg
            .internal_date
            .as_deref()
            .and_then(|ms| ms.parse::<i64>().ok())
            .and_then(DateTime::from_timestamp_millis);

        let top_headers: Vec<(String, String)> = msg
            .payload
            .as_ref()
            .map(|p| {
                p.headers
                    .iter()
                    .map(|h| (h.name.clone(), h.value.clone()))
                    .collect()
            })
            .unwrap_or_default();
        let body_only_eml = synthesize_body_only_rfc5322(
            &top_headers,
            extracted.text_plain.as_deref(),
            extracted.text_html.as_deref(),
            &extracted.calendar_ics,
        );
        let referenced_cids = extracted
            .text_html
            .as_deref()
            .map(extract_html_referenced_cids)
            .unwrap_or_default();
        let deferred_attachments: Vec<DeferredAttachmentMeta> = extracted
            .pending_attachments
            .into_iter()
            .enumerate()
            .map(|(ordinal, att)| {
                let has_explicit_filename = att.explicit_filename.is_some();
                let is_inline = classify_attachment_is_inline(
                    &att.mime_type,
                    att.disposition,
                    has_explicit_filename,
                    att.content_id.as_deref(),
                    att.is_calendar,
                    Some(&referenced_cids),
                );
                let filename = att.explicit_filename.unwrap_or_else(|| {
                    let label = if att.mime_part_id.trim().is_empty() {
                        (ordinal + 1).to_string()
                    } else {
                        att.mime_part_id.clone()
                    };
                    fallback_attachment_filename(&label, &att.mime_type, is_inline, att.is_calendar)
                });
                DeferredAttachmentMeta {
                    remote_part_id: format_gmail_attachment_locator(
                        &msg.id,
                        &att.att_id,
                        &att.mime_part_id,
                        ordinal,
                        att.byte_size,
                        &att.mime_type,
                        att.content_id.as_deref(),
                    ),
                    filename,
                    mime_type: att.mime_type,
                    byte_size: att.byte_size,
                    content_id: att.content_id,
                    is_inline,
                    is_calendar_invite: att.is_calendar,
                }
            })
            .collect();

        Ok(HydratedPayload {
            remote_id: msg.id,
            remote_thread_id: msg.thread_id,
            collection_remote_ids,
            is_unread,
            is_starred,
            is_draft,
            raw_rfc5322: Some(body_only_eml),
            raw_headers: None,
            snippet: msg.snippet,
            internal_date,
            deferred_attachments,
        })
    }

    fn metadata_message_to_payload(&self, msg: GmailStructuredMessage) -> HydratedPayload {
        let is_unread = msg.label_ids.iter().any(|l| l == "UNREAD");
        let is_starred = msg.label_ids.iter().any(|l| l == "STARRED");
        let is_draft = msg.label_ids.iter().any(|l| l == "DRAFT");
        let collection_remote_ids =
            map_message_labels_to_collections(&msg.label_ids, &self.known_collection_ids);
        let internal_date = msg
            .internal_date
            .as_deref()
            .and_then(|ms| ms.parse::<i64>().ok())
            .and_then(DateTime::from_timestamp_millis);
        let headers: Vec<(String, String)> = msg
            .payload
            .as_ref()
            .map(|p| {
                p.headers
                    .iter()
                    .map(|h| (h.name.clone(), h.value.clone()))
                    .collect()
            })
            .unwrap_or_default();
        let raw_headers = Some(build_rfc5322_header_bytes(&headers));

        HydratedPayload {
            remote_id: msg.id,
            remote_thread_id: msg.thread_id,
            collection_remote_ids,
            is_unread,
            is_starred,
            is_draft,
            raw_rfc5322: None,
            raw_headers,
            snippet: msg.snippet,
            internal_date,
            deferred_attachments: Vec::new(),
        }
    }

    fn raw_message_to_payload(
        &self,
        msg: GmailRawMessage,
    ) -> Result<HydratedPayload, ConnectorError> {
        let raw_bytes = match msg.raw.as_deref() {
            Some(encoded) if !encoded.is_empty() => Some(decode_gmail_base64url(encoded)?),
            _ => None,
        };
        let is_unread = msg.label_ids.iter().any(|l| l == "UNREAD");
        let is_starred = msg.label_ids.iter().any(|l| l == "STARRED");
        let is_draft = msg.label_ids.iter().any(|l| l == "DRAFT");
        let collection_remote_ids =
            map_message_labels_to_collections(&msg.label_ids, &self.known_collection_ids);
        let internal_date = msg
            .internal_date
            .as_deref()
            .and_then(|ms| ms.parse::<i64>().ok())
            .and_then(DateTime::from_timestamp_millis);
        Ok(HydratedPayload {
            remote_id: msg.id,
            remote_thread_id: msg.thread_id,
            collection_remote_ids,
            is_unread,
            is_starred,
            is_draft,
            raw_rfc5322: raw_bytes,
            raw_headers: None,
            snippet: msg.snippet,
            internal_date,
            deferred_attachments: Vec::new(),
        })
    }

    async fn list_initial_message_ids(
        &self,
        label_ids: &[&str],
    ) -> Result<(Vec<String>, Option<String>), ConnectorError> {
        let page_size = self.initial_sync_page_size.clamp(1, 500);
        let mut ids: Vec<String> = Vec::new();
        let mut seen_ids: HashSet<String> = HashSet::new();
        let mut page_token: Option<String> = None;
        let next_backfill_token: Option<String>;

        if self.recent_full_body_count <= page_size as usize {
            let list = self
                .client
                .list_messages(None, label_ids, page_size, None, false)
                .await
                .map_err(GoogleApiError::into_connector_error)?;
            for stub in list.messages {
                if seen_ids.insert(stub.id.clone()) {
                    ids.push(stub.id);
                }
            }
            next_backfill_token = list.next_page_token.filter(|t| !t.is_empty());
        } else {
            let target_count = self.recent_full_body_count;
            loop {
                let remaining = target_count.saturating_sub(ids.len());
                if remaining == 0 {
                    next_backfill_token = page_token;
                    break;
                }
                let req_limit = u32::try_from(remaining).unwrap_or(500).clamp(1, 500);
                let list = self
                    .client
                    .list_messages(None, label_ids, req_limit, page_token.as_deref(), false)
                    .await
                    .map_err(GoogleApiError::into_connector_error)?;
                let returned = list.messages.len();
                for stub in list.messages {
                    if seen_ids.insert(stub.id.clone()) {
                        ids.push(stub.id);
                    }
                }
                page_token = list.next_page_token.filter(|t| !t.is_empty());
                if page_token.is_none() || returned == 0 || ids.len() >= target_count {
                    next_backfill_token = page_token;
                    break;
                }
            }
        }
        Ok((ids, next_backfill_token))
    }

    async fn ingest_initial_ids(
        &mut self,
        context: &mut SyncContext<'_>,
        folder_label: &str,
        ids: Vec<String>,
        full_body_budget: usize,
    ) -> Result<bool, ConnectorError> {
        let total = u32::try_from(ids.len()).unwrap_or(u32::MAX);
        if total > 0 {
            context
                .report_progress(SyncProgress {
                    folder: Some(folder_label.to_string()),
                    synced_messages: 0,
                    total_messages: Some(total),
                    folders_done: 0,
                    folders_total: 1,
                })
                .await;
        }

        let split_at = full_body_budget.min(ids.len());
        let (full_ids, header_only_ids) = ids.split_at(split_at);
        let mut synced = 0u32;

        for (is_full_tier, tier_ids) in [(true, full_ids), (false, header_only_ids)] {
            for chunk in tier_ids.chunks(DELTA_FLUSH_BATCH_SIZE) {
                if synced > 0 && context.should_yield() {
                    return Ok(false);
                }
                let payloads = if is_full_tier {
                    self.fetch_full_messages_bounded(chunk).await?
                } else {
                    self.fetch_metadata_messages_bounded(chunk).await?
                };
                let batch_ids: Vec<String> = payloads.iter().map(|p| p.remote_id.clone()).collect();
                let batch_active_threads: Vec<String> = payloads
                    .iter()
                    .filter(|payload| {
                        payload
                            .collection_remote_ids
                            .iter()
                            .any(|col| col == "INBOX" || col == "DRAFT")
                    })
                    .filter_map(|payload| payload.remote_thread_id.as_deref())
                    .filter(|tid| !tid.is_empty())
                    .map(str::to_string)
                    .collect();
                let batch_full_body_count = if is_full_tier { payloads.len() } else { 0 };
                let items: Vec<SyncDeltaItem> = payloads
                    .into_iter()
                    .map(SyncDeltaItem::MessageUpserted)
                    .collect();
                if !items.is_empty() {
                    context.sink.push_batch(items).await?;
                }
                if batch_full_body_count > 0 {
                    self.phase1_full_body_count = self
                        .phase1_full_body_count
                        .saturating_add(batch_full_body_count);
                }
                self.phase1_fetched_ids.extend(batch_ids);
                for tid in batch_active_threads {
                    if !self.phase1_active_threads.contains(&tid) {
                        self.phase1_active_threads.push(tid);
                    }
                }
                synced = synced.saturating_add(u32::try_from(chunk.len()).unwrap_or(0));
                context
                    .report_progress(SyncProgress {
                        folder: Some(folder_label.to_string()),
                        synced_messages: synced,
                        total_messages: Some(total),
                        folders_done: u16::from(synced >= total),
                        folders_total: 1,
                    })
                    .await;
            }
        }

        if !self.phase1_active_threads.is_empty() {
            let mut processed = 0usize;
            while processed < self.phase1_active_threads.len() {
                if context.should_yield() {
                    self.phase1_active_threads.drain(..processed);
                    return Ok(false);
                }
                let end = (processed + PHASE1_THREAD_EXPAND_BATCH_SIZE)
                    .min(self.phase1_active_threads.len());
                let thread_chunk: Vec<String> = self.phase1_active_threads[processed..end].to_vec();
                let expanded_threads = self.fetch_threads_metadata_bounded(&thread_chunk).await?;
                let mut sibling_items: Vec<(String, SyncDeltaItem)> = Vec::new();
                let mut staged_ids: HashSet<String> = HashSet::new();
                for thread in expanded_threads {
                    self.expanded_thread_ids.insert(thread.id.clone());
                    for mut msg in thread.messages {
                        let msg_id = msg.id.clone();
                        if self.phase1_fetched_ids.contains(&msg_id)
                            || !staged_ids.insert(msg_id.clone())
                        {
                            continue;
                        }
                        if msg
                            .thread_id
                            .as_deref()
                            .map(str::trim)
                            .is_none_or(str::is_empty)
                        {
                            msg.thread_id = Some(thread.id.clone());
                        }
                        sibling_items.push((
                            msg_id,
                            SyncDeltaItem::MessageUpserted(self.metadata_message_to_payload(msg)),
                        ));
                    }
                }
                for chunk in sibling_items.chunks(DELTA_FLUSH_BATCH_SIZE) {
                    let chunk_ids: Vec<String> = chunk.iter().map(|(id, _)| id.clone()).collect();
                    let chunk_items: Vec<SyncDeltaItem> =
                        chunk.iter().map(|(_, item)| item.clone()).collect();
                    context.sink.push_batch(chunk_items).await?;
                    self.phase1_fetched_ids.extend(chunk_ids);
                }
                processed = end;
            }
            self.phase1_active_threads.clear();
        }

        Ok(true)
    }

    async fn pull_initial_inbox(
        &mut self,
        context: &mut SyncContext<'_>,
    ) -> Result<PullOutcome, ConnectorError> {
        self.pending_history_remainder = None;
        self.history_completed_at_id = None;
        if self.pending_initial_history_id.is_none() {
            self.phase1_fetched_ids.clear();
            self.phase1_full_body_count = 0;
            self.phase1_active_threads.clear();
            let profile = self
                .client
                .get_profile()
                .await
                .map_err(GoogleApiError::into_connector_error)?;
            self.pending_initial_history_id =
                (!profile.history_id.is_empty()).then_some(profile.history_id);
        }

        let (ids, _) = self.list_initial_message_ids(&["INBOX"]).await?;
        let remaining_inbox: Vec<String> = ids
            .into_iter()
            .filter(|id| !self.phase1_fetched_ids.contains(id))
            .collect();
        let full_budget = self
            .recent_full_body_count
            .saturating_sub(self.phase1_full_body_count);
        let is_complete = self
            .ingest_initial_ids(context, "INBOX", remaining_inbox, full_budget)
            .await?;

        // Hold SyncCursor::None until Phase 2 completes so interruption never skips non-Inbox mail.
        Ok(PullOutcome {
            cursor: SyncCursor::None,
            is_complete,
            deferred_non_inbox: is_complete,
        })
    }

    async fn pull_initial_non_inbox(
        &mut self,
        context: &mut SyncContext<'_>,
    ) -> Result<PullOutcome, ConnectorError> {
        if self.pending_initial_history_id.is_none() {
            let profile = self
                .client
                .get_profile()
                .await
                .map_err(GoogleApiError::into_connector_error)?;
            self.pending_initial_history_id =
                (!profile.history_id.is_empty()).then_some(profile.history_id);
        }

        let (ids, next_backfill_token) = self.list_initial_message_ids(&[]).await?;
        let remaining_ids: Vec<String> = ids
            .into_iter()
            .filter(|id| !self.phase1_fetched_ids.contains(id))
            .collect();
        let full_budget = self
            .recent_full_body_count
            .saturating_sub(self.phase1_full_body_count);
        let is_complete = self
            .ingest_initial_ids(context, "All Mail", remaining_ids, full_budget)
            .await?;
        if !is_complete {
            return Ok(PullOutcome {
                cursor: SyncCursor::None,
                is_complete: false,
                deferred_non_inbox: false,
            });
        }

        let history_id = self.pending_initial_history_id.take();
        self.phase1_fetched_ids.clear();
        self.phase1_full_body_count = 0;
        self.phase1_active_threads.clear();
        Ok(PullOutcome {
            cursor: SyncCursor::Gmail {
                history_id,
                backfill_page_token: next_backfill_token,
            },
            is_complete: true,
            deferred_non_inbox: false,
        })
    }

    async fn pull_initial_sync(
        &mut self,
        context: &mut SyncContext<'_>,
        scope: PullScope,
    ) -> Result<PullOutcome, ConnectorError> {
        if scope.is_inbox_only() {
            return self.pull_initial_inbox(context).await;
        }
        if scope.is_non_inbox_only() {
            return self.pull_initial_non_inbox(context).await;
        }
        let inbox = self.pull_initial_inbox(context).await?;
        if !inbox.is_complete {
            return Ok(inbox);
        }
        self.pull_initial_non_inbox(context).await
    }

    async fn apply_history_partition(
        &mut self,
        context: &mut SyncContext<'_>,
        added_ids: &BTreeSet<String>,
        deleted_ids: &BTreeSet<String>,
        label_changes: &BTreeMap<String, HistoryLabelDelta>,
    ) -> Result<(), ConnectorError> {
        let mut delta_items: Vec<SyncDeltaItem> = Vec::new();
        for remote_id in deleted_ids {
            delta_items.push(SyncDeltaItem::MessageDeleted {
                remote_id: remote_id.clone(),
            });
        }

        let mut fetch_ids: Vec<String> = added_ids.iter().cloned().collect();
        let mut known_label_deltas: Vec<(String, HistoryLabelDelta)> = Vec::new();
        for (remote_id, delta) in label_changes {
            if added_ids.contains(remote_id) {
                continue;
            }
            let known_threads = context
                .store
                .threads_of_messages(context.account_id, vec![remote_id.clone()])
                .await?;
            if known_threads.is_empty() {
                fetch_ids.push(remote_id.clone());
            } else {
                known_label_deltas.push((remote_id.clone(), delta.clone()));
            }
        }

        let mut fetched_ids_set: HashSet<String> = HashSet::with_capacity(fetch_ids.len());
        let mut active_thread_ids: Vec<String> = Vec::new();
        let mut seen_active_threads: HashSet<String> = HashSet::new();

        for chunk in fetch_ids.chunks(DELTA_FLUSH_BATCH_SIZE) {
            let payloads = self.fetch_full_messages_bounded(chunk).await?;
            for payload in &payloads {
                fetched_ids_set.insert(payload.remote_id.clone());
                let is_active = payload
                    .collection_remote_ids
                    .iter()
                    .any(|col| col == "INBOX" || col == "DRAFT");
                if is_active
                    && let Some(tid) = payload.remote_thread_id.as_deref()
                    && !tid.is_empty()
                    && seen_active_threads.insert(tid.to_string())
                {
                    active_thread_ids.push(tid.to_string());
                }
            }
            delta_items.extend(payloads.into_iter().map(SyncDeltaItem::MessageUpserted));
        }

        for (_, delta) in &known_label_deltas {
            let moved_to_active = delta.added.contains("INBOX") || delta.added.contains("DRAFT");
            if moved_to_active
                && let Some(tid) = delta.thread_id.as_deref()
                && !tid.is_empty()
                && seen_active_threads.insert(tid.to_string())
            {
                active_thread_ids.push(tid.to_string());
            }
        }

        if !active_thread_ids.is_empty() {
            let expanded_threads = self
                .fetch_threads_metadata_bounded(&active_thread_ids)
                .await?;
            let mut candidate_siblings: Vec<GmailStructuredMessage> = Vec::new();
            let mut seen_candidates: HashSet<String> = HashSet::new();
            for thread in expanded_threads {
                self.expanded_thread_ids.insert(thread.id.clone());
                for mut msg in thread.messages {
                    if fetched_ids_set.contains(&msg.id)
                        || deleted_ids.contains(&msg.id)
                        || !seen_candidates.insert(msg.id.clone())
                    {
                        continue;
                    }
                    if msg
                        .thread_id
                        .as_deref()
                        .map(str::trim)
                        .is_none_or(str::is_empty)
                    {
                        msg.thread_id = Some(thread.id.clone());
                    }
                    candidate_siblings.push(msg);
                }
            }
            if !candidate_siblings.is_empty() {
                let candidate_ids: Vec<String> =
                    candidate_siblings.iter().map(|m| m.id.clone()).collect();
                let already_stored = context
                    .store
                    .known_remote_message_ids(context.account_id, candidate_ids)
                    .await?;
                for msg in candidate_siblings {
                    if !already_stored.contains(&msg.id) {
                        delta_items.push(SyncDeltaItem::MessageUpserted(
                            self.metadata_message_to_payload(msg),
                        ));
                    }
                }
            }
        }

        for (remote_id, delta) in known_label_deltas {
            if let Some(full_labels) = &delta.latest_label_ids {
                let is_unread = full_labels.iter().any(|l| l == "UNREAD");
                let is_starred = full_labels.iter().any(|l| l == "STARRED");
                let is_draft = full_labels.iter().any(|l| l == "DRAFT");
                let collection_remote_ids =
                    map_message_labels_to_collections(full_labels, &self.known_collection_ids);
                delta_items.push(SyncDeltaItem::MessageUpserted(HydratedPayload {
                    remote_id: remote_id.clone(),
                    remote_thread_id: delta.thread_id.clone(),
                    collection_remote_ids,
                    is_unread,
                    is_starred,
                    is_draft,
                    raw_rfc5322: None,
                    raw_headers: None,
                    snippet: None,
                    internal_date: None,
                    deferred_attachments: Vec::new(),
                }));
                delta_items.push(SyncDeltaItem::MessageFlagsChanged {
                    remote_id,
                    is_unread,
                    is_starred,
                });
            } else {
                let mut add_cols: Vec<String> = delta
                    .added
                    .iter()
                    .filter(|l| self.known_collection_ids.contains(l.as_str()))
                    .cloned()
                    .collect();
                let mut remove_cols: Vec<String> = delta
                    .removed
                    .iter()
                    .filter(|l| self.known_collection_ids.contains(l.as_str()))
                    .cloned()
                    .collect();
                if delta.added.contains("TRASH") || delta.added.contains("SPAM") {
                    add_cols.retain(|c| c != "DRAFT");
                    remove_cols.push(GMAIL_ALL_MAIL_REMOTE_ID.to_string());
                    if !remove_cols.iter().any(|c| c == "DRAFT") {
                        remove_cols.push("DRAFT".to_string());
                    }
                } else if delta.removed.contains("TRASH") || delta.removed.contains("SPAM") {
                    add_cols.push(GMAIL_ALL_MAIL_REMOTE_ID.to_string());
                }
                if !add_cols.is_empty() || !remove_cols.is_empty() {
                    delta_items.push(SyncDeltaItem::MessageCollectionsUpdated {
                        remote_id: remote_id.clone(),
                        add_collection_remote_ids: add_cols,
                        remove_collection_remote_ids: remove_cols,
                    });
                }
                let unread_changed =
                    delta.added.contains("UNREAD") || delta.removed.contains("UNREAD");
                let starred_changed =
                    delta.added.contains("STARRED") || delta.removed.contains("STARRED");
                if (unread_changed || starred_changed)
                    && let Ok(minimal) = self.client.get_message_minimal(&remote_id).await
                {
                    let labels = minimal.label_ids.unwrap_or_default();
                    let is_unread = labels.iter().any(|l| l == "UNREAD");
                    let is_starred = labels.iter().any(|l| l == "STARRED");
                    delta_items.push(SyncDeltaItem::MessageFlagsChanged {
                        remote_id,
                        is_unread,
                        is_starred,
                    });
                }
            }
        }

        if !delta_items.is_empty() {
            context.sink.push_batch(delta_items).await?;
        }
        Ok(())
    }

    async fn pull_history_delta(
        &mut self,
        context: &mut SyncContext<'_>,
        start_history_id: &str,
        backfill_page_token: Option<String>,
        scope: PullScope,
    ) -> Result<PullOutcome, ConnectorError> {
        if scope.is_non_inbox_only() {
            if let Some(pending) = self.pending_history_remainder.take() {
                if pending.start_history_id == start_history_id {
                    let applied = self
                        .apply_history_partition(
                            context,
                            &pending.added_ids,
                            &pending.deleted_ids,
                            &pending.label_changes,
                        )
                        .await;
                    if let Err(err) = applied {
                        self.pending_history_remainder = Some(pending);
                        return Err(err);
                    }
                    return Ok(PullOutcome {
                        cursor: SyncCursor::Gmail {
                            history_id: Some(pending.latest_history_id),
                            backfill_page_token,
                        },
                        is_complete: true,
                        deferred_non_inbox: false,
                    });
                }
            } else if self.history_completed_at_id.as_deref() == Some(start_history_id) {
                self.history_completed_at_id = None;
                return Ok(PullOutcome {
                    cursor: SyncCursor::Gmail {
                        history_id: Some(start_history_id.to_string()),
                        backfill_page_token,
                    },
                    is_complete: true,
                    deferred_non_inbox: false,
                });
            }
        }

        self.pending_history_remainder = None;
        self.history_completed_at_id = None;

        let mut page_token: Option<String> = None;
        let mut latest_history_id = start_history_id.to_string();
        let mut added_ids: BTreeMap<String, Option<Vec<String>>> = BTreeMap::new();
        let mut deleted_ids: BTreeMap<String, Option<Vec<String>>> = BTreeMap::new();
        let mut label_changes: BTreeMap<String, HistoryLabelDelta> = BTreeMap::new();

        loop {
            let page = match self
                .client
                .list_history(start_history_id, page_token.as_deref())
                .await
            {
                Ok(page) => page,
                Err(err) if err.is_not_found() => {
                    return self.pull_initial_sync(context, scope).await;
                }
                Err(err) => return Err(err.into_connector_error()),
            };

            if let Some(hid) = page.history_id.filter(|h| !h.is_empty()) {
                latest_history_id = hid;
            }

            for record in page.history {
                for added in record.messages_added {
                    deleted_ids.remove(&added.message.id);
                    added_ids.insert(added.message.id, added.message.label_ids);
                }
                for deleted in record.messages_deleted {
                    added_ids.remove(&deleted.message.id);
                    let prev_touched_inbox = label_changes
                        .remove(&deleted.message.id)
                        .is_some_and(|delta| delta.touches_inbox());
                    let labels = if prev_touched_inbox {
                        None
                    } else {
                        deleted.message.label_ids
                    };
                    deleted_ids.insert(deleted.message.id, labels);
                }
                for added_labels in record.labels_added {
                    let id = added_labels.message.id;
                    if deleted_ids.contains_key(&id) {
                        continue;
                    }
                    let entry = label_changes.entry(id).or_default();
                    if let Some(tid) = added_labels.message.thread_id.filter(|t| !t.is_empty()) {
                        entry.thread_id = Some(tid);
                    }
                    if let Some(full) = added_labels.message.label_ids {
                        entry.latest_label_ids = Some(full);
                    }
                    for label in added_labels.label_ids {
                        entry.removed.remove(&label);
                        entry.added.insert(label);
                    }
                }
                for removed_labels in record.labels_removed {
                    let id = removed_labels.message.id;
                    if deleted_ids.contains_key(&id) {
                        continue;
                    }
                    let entry = label_changes.entry(id).or_default();
                    if let Some(tid) = removed_labels.message.thread_id.filter(|t| !t.is_empty()) {
                        entry.thread_id = Some(tid);
                    }
                    if let Some(full) = removed_labels.message.label_ids {
                        entry.latest_label_ids = Some(full);
                    }
                    for label in removed_labels.label_ids {
                        entry.added.remove(&label);
                        entry.removed.insert(label);
                    }
                }
            }

            match page.next_page_token.filter(|t| !t.is_empty()) {
                Some(next) => page_token = Some(next),
                None => break,
            }
        }

        let mut inbox_added = BTreeSet::new();
        let mut non_inbox_added = BTreeSet::new();
        for (id, labels) in added_ids {
            let touches_inbox = labels
                .as_ref()
                .is_none_or(|ls| ls.iter().any(|l| l == "INBOX"))
                || label_changes
                    .get(&id)
                    .is_some_and(HistoryLabelDelta::touches_inbox);
            if touches_inbox {
                inbox_added.insert(id);
            } else {
                non_inbox_added.insert(id);
            }
        }

        let mut inbox_deleted = BTreeSet::new();
        let mut non_inbox_deleted = BTreeSet::new();
        for (id, labels) in deleted_ids {
            let touches_inbox = labels
                .as_ref()
                .is_none_or(|ls| ls.iter().any(|l| l == "INBOX"));
            if touches_inbox {
                inbox_deleted.insert(id);
            } else {
                non_inbox_deleted.insert(id);
            }
        }

        let mut inbox_labels = BTreeMap::new();
        let mut non_inbox_labels = BTreeMap::new();
        for (id, delta) in label_changes {
            if inbox_added.contains(&id) || non_inbox_added.contains(&id) {
                continue;
            }
            if delta.touches_inbox() {
                inbox_labels.insert(id, delta);
            } else {
                non_inbox_labels.insert(id, delta);
            }
        }

        if !inbox_added.is_empty() || !inbox_deleted.is_empty() || !inbox_labels.is_empty() {
            self.apply_history_partition(context, &inbox_added, &inbox_deleted, &inbox_labels)
                .await?;
        }

        let has_non_inbox = !non_inbox_added.is_empty()
            || !non_inbox_deleted.is_empty()
            || !non_inbox_labels.is_empty();

        if scope.is_inbox_only() {
            if has_non_inbox {
                // Keep start_history_id persisted until Phase 2 commits the deferred non-Inbox
                // records so an interruption never loses account-wide Gmail history events.
                self.pending_history_remainder = Some(PendingGmailHistory {
                    start_history_id: start_history_id.to_string(),
                    latest_history_id,
                    added_ids: non_inbox_added,
                    deleted_ids: non_inbox_deleted,
                    label_changes: non_inbox_labels,
                });
                return Ok(PullOutcome {
                    cursor: SyncCursor::Gmail {
                        history_id: Some(start_history_id.to_string()),
                        backfill_page_token,
                    },
                    is_complete: true,
                    deferred_non_inbox: true,
                });
            }
            self.history_completed_at_id = Some(latest_history_id.clone());
            return Ok(PullOutcome {
                cursor: SyncCursor::Gmail {
                    history_id: Some(latest_history_id),
                    backfill_page_token,
                },
                is_complete: true,
                deferred_non_inbox: false,
            });
        }

        if has_non_inbox {
            self.apply_history_partition(
                context,
                &non_inbox_added,
                &non_inbox_deleted,
                &non_inbox_labels,
            )
            .await?;
        }

        Ok(PullOutcome {
            cursor: SyncCursor::Gmail {
                history_id: Some(latest_history_id),
                backfill_page_token,
            },
            is_complete: true,
            deferred_non_inbox: false,
        })
    }

    async fn delete_or_trash_resolved_message(
        &self,
        message_id: &str,
        draft_id_fallback: Option<&str>,
    ) -> Result<bool, ConnectorError> {
        match self.client.delete_message(message_id).await {
            Ok(()) => Ok(true),
            Err(err) if err.is_not_found() => Ok(true),
            Err(err) if err.is_forbidden() => {
                if let Some(draft_id) = draft_id_fallback
                    && self.client.delete_draft(draft_id).await.is_ok()
                {
                    return Ok(true);
                }
                self.client
                    .trash_message(message_id)
                    .await
                    .map_err(GoogleApiError::into_connector_error)?;
                Ok(false)
            }
            Err(err) => Err(err.into_connector_error()),
        }
    }

    async fn delete_target_message(
        &mut self,
        remote_id: &str,
        is_draft: bool,
    ) -> Result<bool, ConnectorError> {
        if let Some(cached_msg_id) = self.draft_message_ids.get(remote_id).cloned() {
            return self
                .delete_or_trash_resolved_message(&cached_msg_id, Some(remote_id))
                .await;
        }
        if remote_id.starts_with("r-") {
            return match self.client.get_draft_message_id(remote_id).await {
                Ok(Some(resolved)) => {
                    self.draft_message_ids
                        .insert(remote_id.to_string(), resolved.clone());
                    self.delete_or_trash_resolved_message(&resolved, Some(remote_id))
                        .await
                }
                Ok(None) => Ok(true),
                Err(draft_err) if draft_err.is_not_found() => Ok(true),
                Err(draft_err) => Err(draft_err.into_connector_error()),
            };
        }
        match self.client.delete_message(remote_id).await {
            Ok(()) => Ok(true),
            Err(err) if is_draft && (err.is_not_found() || err.status() == Some(400)) => {
                match self.client.get_draft_message_id(remote_id).await {
                    Ok(Some(resolved)) => {
                        self.draft_message_ids
                            .insert(remote_id.to_string(), resolved.clone());
                        self.delete_or_trash_resolved_message(&resolved, Some(remote_id))
                            .await
                    }
                    Ok(None) => Ok(true),
                    Err(draft_err) if draft_err.is_not_found() => Ok(true),
                    Err(draft_err) => Err(draft_err.into_connector_error()),
                }
            }
            Err(err) if err.is_not_found() => Ok(true),
            Err(err) if err.is_forbidden() => {
                self.client
                    .trash_message(remote_id)
                    .await
                    .map_err(GoogleApiError::into_connector_error)?;
                Ok(false)
            }
            Err(err) => Err(err.into_connector_error()),
        }
    }

    async fn delete_or_trash_thread(&self, thread_id: &str) -> Result<bool, ConnectorError> {
        match self.client.delete_thread(thread_id).await {
            Ok(()) => Ok(true),
            Err(err) if err.is_not_found() => Ok(true),
            Err(err) if err.is_forbidden() => {
                self.client
                    .trash_thread(thread_id)
                    .await
                    .map_err(GoogleApiError::into_connector_error)?;
                Ok(false)
            }
            Err(err) => Err(err.into_connector_error()),
        }
    }
}

#[derive(Clone, Default)]
struct HistoryLabelDelta {
    thread_id: Option<String>,
    latest_label_ids: Option<Vec<String>>,
    added: BTreeSet<String>,
    removed: BTreeSet<String>,
}

impl HistoryLabelDelta {
    fn touches_inbox(&self) -> bool {
        self.added.contains("INBOX")
            || self.removed.contains("INBOX")
            || self
                .latest_label_ids
                .as_ref()
                .is_some_and(|ls| ls.iter().any(|l| l == "INBOX"))
            || (self.latest_label_ids.is_none()
                && (self.added.contains("UNREAD")
                    || self.removed.contains("UNREAD")
                    || self.added.contains("STARRED")
                    || self.removed.contains("STARRED")))
    }
}

struct PendingGmailHistory {
    start_history_id: String,
    latest_history_id: String,
    added_ids: BTreeSet<String>,
    deleted_ids: BTreeSet<String>,
    label_changes: BTreeMap<String, HistoryLabelDelta>,
}

#[async_trait]
impl AccountSyncDriver for GmailApiDriver {
    fn capabilities(&self) -> &ProviderCapabilities {
        &self.capabilities
    }

    async fn verify_identity(&mut self) -> Result<AccountIdentity, ConnectorError> {
        let profile = self
            .client
            .get_profile()
            .await
            .map_err(GoogleApiError::into_connector_error)?;
        let send_as = match self.client.list_send_as().await {
            Ok(list) => list,
            Err(err) if err.is_forbidden() => Vec::new(),
            Err(err) => return Err(err.into_connector_error()),
        };
        let primary = send_as
            .iter()
            .find(|a| a.is_primary)
            .or_else(|| send_as.iter().find(|a| a.is_default))
            .or_else(|| send_as.first());
        let display_name = primary
            .and_then(|a| a.display_name.as_deref())
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .unwrap_or(&profile.email_address)
            .to_string();
        let aliases = send_as
            .into_iter()
            .map(|a| a.send_as_email)
            .filter(|addr| !addr.eq_ignore_ascii_case(&profile.email_address))
            .collect();
        Ok(AccountIdentity {
            primary_email: profile.email_address,
            display_name,
            aliases,
        })
    }

    async fn list_collections(&mut self) -> Result<Vec<RemoteCollection>, ConnectorError> {
        let labels = self
            .client
            .list_labels()
            .await
            .map_err(GoogleApiError::into_connector_error)?;
        let mut collections = Vec::with_capacity(labels.len() + 1);
        let mut known_ids = HashSet::new();

        for label in labels {
            let Some(mapped) = map_gmail_label_to_collection(&label) else {
                continue;
            };
            known_ids.insert(mapped.remote_id.clone());
            collections.push(mapped);
        }

        if !known_ids.contains(GMAIL_ALL_MAIL_REMOTE_ID) {
            known_ids.insert(GMAIL_ALL_MAIL_REMOTE_ID.to_string());
            collections.push(RemoteCollection {
                remote_id: GMAIL_ALL_MAIL_REMOTE_ID.to_string(),
                display_name: "All Mail".to_string(),
                kind: CollectionKind::GmailLabel,
                system_role: Some(SystemRole::AllMail),
                path: FolderPath::default(),
            });
        }

        self.known_collection_ids = known_ids;
        Ok(collections)
    }

    async fn pull_delta(
        &mut self,
        context: &mut SyncContext<'_>,
        scope: PullScope,
    ) -> Result<PullOutcome, ConnectorError> {
        match context.cursor {
            SyncCursor::Gmail {
                history_id: Some(hid),
                backfill_page_token,
            } if !hid.is_empty() => {
                self.pull_history_delta(context, hid, backfill_page_token.clone(), scope)
                    .await
            }
            _ => self.pull_initial_sync(context, scope).await,
        }
    }

    async fn backfill_window(
        &mut self,
        context: &mut SyncContext<'_>,
        request: BackfillRequest,
    ) -> Result<BackfillOutcome, ConnectorError> {
        let page_token = request.page_token.or_else(|| match context.cursor {
            SyncCursor::Gmail {
                backfill_page_token,
                ..
            } => backfill_page_token.clone(),
            _ => None,
        });
        let Some(token) = page_token.filter(|t| !t.is_empty()) else {
            return Ok(BackfillOutcome {
                fetched_count: 0,
                next_page_token: None,
                min_synced_uid: None,
                exhausted: true,
            });
        };

        let list = self
            .client
            .list_messages(
                None,
                &[],
                request.max_messages.clamp(1, 500),
                Some(&token),
                false,
            )
            .await
            .map_err(GoogleApiError::into_connector_error)?;

        let ids: Vec<String> = list.messages.into_iter().map(|m| m.id).collect();
        let total = u32::try_from(ids.len()).unwrap_or(u32::MAX);
        let mut fetched_count = 0u32;

        for chunk in ids.chunks(DELTA_FLUSH_BATCH_SIZE) {
            let payloads = self.fetch_metadata_messages_bounded(chunk).await?;
            let count = u32::try_from(payloads.len()).unwrap_or(0);
            let items: Vec<SyncDeltaItem> = payloads
                .into_iter()
                .map(SyncDeltaItem::MessageUpserted)
                .collect();
            if !items.is_empty() {
                context.sink.push_batch(items).await?;
            }
            fetched_count = fetched_count.saturating_add(count);
            context
                .report_progress(SyncProgress {
                    folder: Some("All Mail".to_string()),
                    synced_messages: fetched_count,
                    total_messages: Some(total),
                    folders_done: 0,
                    folders_total: 1,
                })
                .await;
        }

        let next_page_token = list.next_page_token.filter(|t| !t.is_empty());
        Ok(BackfillOutcome {
            fetched_count,
            exhausted: next_page_token.is_none(),
            next_page_token,
            min_synced_uid: None,
        })
    }

    async fn hydrate_message(
        &mut self,
        target: &RemoteMessageRef,
        mode: HydrationMode,
    ) -> Result<HydratedPayload, ConnectorError> {
        match mode {
            HydrationMode::FullRawMime => {
                let (full, extracted) =
                    fetch_gmail_message_and_parts(&self.client, &target.remote_id)
                        .await
                        .map_err(GoogleApiError::into_connector_error)?;
                self.build_full_message_payload(full, extracted)
            }
            HydrationMode::MetadataOnly => {
                let meta = self
                    .client
                    .get_message_metadata(&target.remote_id)
                    .await
                    .map_err(GoogleApiError::into_connector_error)?;
                Ok(self.metadata_message_to_payload(meta))
            }
        }
    }

    async fn fetch_attachment(
        &mut self,
        target: &RemoteMessageRef,
        attachment: &RemoteAttachmentRef,
    ) -> Result<RemoteAttachmentPayload, ConnectorError> {
        if let Some(locator) = parse_gmail_attachment_locator(&attachment.part_id) {
            let direct_err = if locator.att_id == GMAIL_INLINE_PART_ATTACHMENT_ID {
                None
            } else {
                match self
                    .client
                    .get_attachment(locator.msg_id, locator.att_id)
                    .await
                {
                    Ok(bytes) => {
                        return Ok(RemoteAttachmentPayload {
                            remote_message_id: locator.msg_id.to_string(),
                            remote_attachment_id: attachment.part_id.clone(),
                            bytes,
                        });
                    }
                    Err(err) if matches!(err.status(), Some(400 | 404)) => Some(err),
                    Err(err) => return Err(err.into_connector_error()),
                }
            };

            let full = self
                .client
                .get_message_full(locator.msg_id)
                .await
                .map_err(GoogleApiError::into_connector_error)?;
            let mut parts = Vec::new();
            if let Some(root) = &full.payload {
                collect_gmail_attachment_parts(root, &mut parts);
            }
            let matched = match_refreshed_gmail_attachment(&parts, &locator, &attachment.filename)
                .ok_or_else(|| {
                    direct_err
                        .map(GoogleApiError::into_connector_error)
                        .unwrap_or_else(|| {
                            ConnectorError::Refused(format!(
                                "attachment {} not found in message {}",
                                attachment.filename, locator.msg_id
                            ))
                        })
                })?;
            if let Some(fresh_att_id) = matched.attachment_id {
                let bytes = self
                    .client
                    .get_attachment(locator.msg_id, fresh_att_id)
                    .await
                    .map_err(GoogleApiError::into_connector_error)?;
                return Ok(RemoteAttachmentPayload {
                    remote_message_id: locator.msg_id.to_string(),
                    remote_attachment_id: format_gmail_attachment_locator(
                        locator.msg_id,
                        fresh_att_id,
                        matched.mime_part_id,
                        matched.ordinal,
                        matched.byte_size,
                        &matched.mime_type,
                        matched.content_id.as_deref(),
                    ),
                    bytes,
                });
            }
            if let Some(inline_data) = matched.inline_data {
                let bytes = decode_gmail_base64url(inline_data)?;
                return Ok(RemoteAttachmentPayload {
                    remote_message_id: locator.msg_id.to_string(),
                    remote_attachment_id: attachment.part_id.clone(),
                    bytes,
                });
            }
            return Err(ConnectorError::Refused(format!(
                "attachment {} no longer has downloadable payload in message {}",
                attachment.filename, locator.msg_id
            )));
        }

        let raw = self
            .client
            .get_message_raw(&target.remote_id)
            .await
            .map_err(GoogleApiError::into_connector_error)?;
        let payload = self.raw_message_to_payload(raw)?;
        let bytes = payload.raw_rfc5322.ok_or_else(|| {
            ConnectorError::Permanent("Gmail raw message did not contain MIME bytes".to_string())
        })?;
        let parsed = parse_mime_message(&bytes)
            .map_err(|err| ConnectorError::Permanent(format!("MIME parse failed: {err}")))?;
        let found = parsed
            .find_attachment(&attachment.part_id, &attachment.filename)
            .ok_or_else(|| {
                ConnectorError::Refused(format!(
                    "attachment {} not found in message {}",
                    attachment.filename, target.remote_id
                ))
            })?;
        Ok(RemoteAttachmentPayload {
            remote_message_id: target.remote_id.clone(),
            remote_attachment_id: found.part_id.clone(),
            bytes: found.bytes.clone(),
        })
    }

    async fn search_remote_messages(
        &mut self,
        context: &mut SyncContext<'_>,
        query: &RemoteSearchQuery,
        max_results: usize,
    ) -> Result<Vec<String>, ConnectorError> {
        let q = build_gmail_search_query(query);
        if q.is_empty() {
            return Ok(Vec::new());
        }
        let limit = u32::try_from(max_results.clamp(1, 500)).unwrap_or(100);
        let list = self
            .client
            .list_messages(Some(&q), &[], limit, None, false)
            .await
            .map_err(GoogleApiError::into_connector_error)?;
        let matched_ids: Vec<String> = list.messages.into_iter().map(|m| m.id).collect();
        let mut missing_ids = Vec::new();
        for id in &matched_ids {
            let known = context
                .store
                .threads_of_messages(context.account_id, vec![id.clone()])
                .await?;
            if known.is_empty() {
                missing_ids.push(id.clone());
            }
        }
        let mut fetched_ids = HashSet::new();
        let mut matched_thread_ids = Vec::new();
        let mut seen_threads = HashSet::new();
        for chunk in missing_ids.chunks(DELTA_FLUSH_BATCH_SIZE) {
            let payloads = self.fetch_full_messages_bounded(chunk).await?;
            for payload in &payloads {
                fetched_ids.insert(payload.remote_id.clone());
                if let Some(tid) = payload.remote_thread_id.as_deref()
                    && !tid.is_empty()
                    && seen_threads.insert(tid.to_string())
                {
                    matched_thread_ids.push(tid.to_string());
                }
            }
            let items: Vec<SyncDeltaItem> = payloads
                .into_iter()
                .map(SyncDeltaItem::MessageUpserted)
                .collect();
            if !items.is_empty() {
                context.sink.push_batch(items).await?;
            }
        }
        if !matched_thread_ids.is_empty() {
            let expanded_threads = self
                .fetch_threads_metadata_bounded(&matched_thread_ids)
                .await?;
            let mut candidate_siblings = Vec::new();
            let mut seen_candidates = HashSet::new();
            for thread in expanded_threads {
                self.expanded_thread_ids.insert(thread.id.clone());
                for mut msg in thread.messages {
                    if fetched_ids.contains(&msg.id) || !seen_candidates.insert(msg.id.clone()) {
                        continue;
                    }
                    if msg
                        .thread_id
                        .as_deref()
                        .map(str::trim)
                        .is_none_or(str::is_empty)
                    {
                        msg.thread_id = Some(thread.id.clone());
                    }
                    candidate_siblings.push(msg);
                }
            }
            if !candidate_siblings.is_empty() {
                let candidate_ids: Vec<String> =
                    candidate_siblings.iter().map(|m| m.id.clone()).collect();
                let already_stored = context
                    .store
                    .known_remote_message_ids(context.account_id, candidate_ids)
                    .await?;
                let sibling_items: Vec<SyncDeltaItem> = candidate_siblings
                    .into_iter()
                    .filter(|msg| !already_stored.contains(&msg.id))
                    .map(|msg| {
                        SyncDeltaItem::MessageUpserted(self.metadata_message_to_payload(msg))
                    })
                    .collect();
                for chunk in sibling_items.chunks(DELTA_FLUSH_BATCH_SIZE) {
                    context.sink.push_batch(chunk.to_vec()).await?;
                }
            }
        }
        Ok(matched_ids)
    }

    async fn apply_mutation(
        &mut self,
        mutation: &RemoteMutation,
    ) -> Result<MutationReceipt, ConnectorError> {
        self.apply_mutation_inner(&[], mutation, None).await
    }

    async fn apply_mutation_for_store(
        &mut self,
        mutation_ids: &[MutationId],
        mutation: &RemoteMutation,
        store: &dyn MailStorePort,
    ) -> Result<MutationReceipt, ConnectorError> {
        self.apply_mutation_inner(mutation_ids, mutation, Some(store))
            .await
    }

    async fn wait_for_realtime_wake(
        &mut self,
        cancel: CancellationToken,
    ) -> Result<RealtimeWakeReason, ConnectorError> {
        match &mut self.idle_watcher {
            Some(watcher) => watcher.wait_for_wake(cancel).await,
            None => {
                cancel.cancelled().await;
                Ok(RealtimeWakeReason::Cancelled)
            }
        }
    }

    fn is_opportunistic_push(&self) -> bool {
        self.idle_watcher.is_some()
    }

    fn attach_push_mode_sink(&mut self, sink: Arc<AtomicU8>) {
        if let Some(watcher) = &mut self.idle_watcher {
            watcher.attach_push_mode_sink(sink);
        }
    }
}

impl GmailApiDriver {
    async fn resolve_store_targets(
        &self,
        mutation_ids: &[MutationId],
        store: &dyn MailStorePort,
    ) -> Result<Vec<MutationTargetMessage>, ConnectorError> {
        let mut targets = Vec::new();
        let mut seen = BTreeSet::new();
        for &mutation_id in mutation_ids {
            for target in store.mutation_target_messages(mutation_id).await? {
                if seen.insert(target.remote_id.clone()) {
                    targets.push(target);
                }
            }
        }
        Ok(targets)
    }

    async fn expand_unstored_thread_targets(
        &mut self,
        mutation_ids: &[MutationId],
        remote_thread_ids: &[String],
        targets: &mut Vec<MutationTargetMessage>,
        store: &dyn MailStorePort,
        inbox_only: bool,
    ) -> Result<(), ConnectorError> {
        let unexpanded: Vec<String> = remote_thread_ids
            .iter()
            .map(|s| s.trim())
            .filter(|s| !s.is_empty() && !self.expanded_thread_ids.contains(*s))
            .map(str::to_string)
            .collect();
        if unexpanded.is_empty() {
            return Ok(());
        }

        let mut account_id: Option<AccountId> = None;
        let mut max_created_at_ms = i64::MIN;
        for &mutation_id in mutation_ids {
            if let Some((aid, created_at)) =
                store.mutation_account_and_created_at(mutation_id).await?
            {
                account_id = Some(aid);
                max_created_at_ms = max_created_at_ms.max(created_at.timestamp_millis());
            }
        }
        let Some(account_id) = account_id else {
            return Ok(());
        };

        let threads = self.fetch_threads_minimal_bounded(&unexpanded).await?;
        if threads.is_empty() {
            return Ok(());
        }

        let mut scoped_ids: HashSet<String> = targets.iter().map(|t| t.remote_id.clone()).collect();
        let scoped_sent_ids: HashSet<String> = targets
            .iter()
            .filter(|t| t.is_sent)
            .map(|t| t.remote_id.clone())
            .collect();
        let mut candidates: Vec<GmailStructuredMessage> = Vec::new();
        let mut seen_candidates = HashSet::new();
        for thread in threads {
            self.expanded_thread_ids.insert(thread.id);
            let thread_has_non_sent_kept = thread.messages.iter().any(|m| {
                let in_trash = m.label_ids.iter().any(|l| l == "TRASH");
                let in_spam = m.label_ids.iter().any(|l| l == "SPAM");
                let is_draft = m.label_ids.iter().any(|l| l == "DRAFT");
                let is_sent = m.label_ids.iter().any(|l| l == "SENT");
                let in_inbox = m.label_ids.iter().any(|l| l == "INBOX");
                !in_trash && !in_spam && !is_draft && (!is_sent || in_inbox)
            });
            let thread_targets_sent = thread
                .messages
                .iter()
                .any(|m| scoped_sent_ids.contains(&m.id));
            let allow_sent_only = thread_targets_sent && !thread_has_non_sent_kept;
            for msg in thread.messages {
                if scoped_ids.contains(&msg.id) || !seen_candidates.insert(msg.id.clone()) {
                    continue;
                }
                if let Some(msg_ms) = msg
                    .internal_date
                    .as_deref()
                    .and_then(|raw| raw.parse::<i64>().ok())
                    && msg_ms > max_created_at_ms
                {
                    continue;
                }
                let in_trash = msg.label_ids.iter().any(|l| l == "TRASH");
                let in_spam = msg.label_ids.iter().any(|l| l == "SPAM");
                if in_trash || in_spam {
                    continue;
                }
                let is_draft = msg.label_ids.iter().any(|l| l == "DRAFT");
                let in_inbox = msg.label_ids.iter().any(|l| l == "INBOX");
                if inbox_only {
                    if !in_inbox || is_draft {
                        continue;
                    }
                } else {
                    let is_sent = msg.label_ids.iter().any(|l| l == "SENT");
                    if is_sent && !in_inbox && !allow_sent_only {
                        continue;
                    }
                }
                candidates.push(msg);
            }
        }
        if candidates.is_empty() {
            return Ok(());
        }

        let candidate_ids: Vec<String> = candidates.iter().map(|m| m.id.clone()).collect();
        let known_stored = store
            .known_remote_message_ids(account_id, candidate_ids)
            .await?;
        for msg in candidates {
            if !known_stored.contains(&msg.id) && scoped_ids.insert(msg.id.clone()) {
                let is_draft = msg.label_ids.iter().any(|l| l == "DRAFT");
                let is_sent = msg.label_ids.iter().any(|l| l == "SENT");
                targets.push(MutationTargetMessage {
                    remote_id: msg.id,
                    is_draft,
                    is_sent,
                });
            }
        }
        Ok(())
    }

    fn resolved_gmail_message_id(&self, target: &MutationTargetMessage) -> String {
        if target.is_draft
            && let Some(msg_id) = self.draft_message_ids.get(&target.remote_id)
        {
            return msg_id.clone();
        }
        target.remote_id.clone()
    }

    async fn batch_modify_messages_allowing_not_found(
        &mut self,
        targets: &[MutationTargetMessage],
        add_labels: &[String],
        remove_labels: &[String],
    ) -> Result<Vec<String>, ConnectorError> {
        if targets.is_empty() || (add_labels.is_empty() && remove_labels.is_empty()) {
            return Ok(Vec::new());
        }
        let ids: Vec<String> = targets
            .iter()
            .map(|t| self.resolved_gmail_message_id(t))
            .collect();
        match self
            .client
            .batch_modify_messages(&ids, add_labels, remove_labels)
            .await
        {
            Ok(()) => Ok(Vec::new()),
            Err(err) if err.is_not_found() || err.status() == Some(400) => {
                let mut deleted_remote_ids = Vec::new();
                for (target, msg_id) in targets.iter().zip(ids.iter()) {
                    match self
                        .client
                        .modify_message(msg_id, add_labels, remove_labels)
                        .await
                    {
                        Ok(()) => {}
                        Err(item_err)
                            if target.is_draft
                                && msg_id == &target.remote_id
                                && (item_err.is_not_found() || item_err.status() == Some(400)) =>
                        {
                            match self.client.get_draft_message_id(&target.remote_id).await {
                                Ok(Some(resolved)) => {
                                    self.draft_message_ids
                                        .insert(target.remote_id.clone(), resolved.clone());
                                    match self
                                        .client
                                        .modify_message(&resolved, add_labels, remove_labels)
                                        .await
                                    {
                                        Ok(()) => {}
                                        Err(retry_err) if retry_err.is_not_found() => {
                                            deleted_remote_ids.push(target.remote_id.clone());
                                        }
                                        Err(retry_err) => {
                                            return Err(retry_err.into_connector_error());
                                        }
                                    }
                                }
                                Ok(None) => deleted_remote_ids.push(target.remote_id.clone()),
                                Err(draft_err) if draft_err.is_not_found() => {
                                    deleted_remote_ids.push(target.remote_id.clone());
                                }
                                Err(draft_err) => return Err(draft_err.into_connector_error()),
                            }
                        }
                        Err(item_err) if item_err.is_not_found() => {
                            deleted_remote_ids.push(target.remote_id.clone());
                        }
                        Err(item_err) => return Err(item_err.into_connector_error()),
                    }
                }
                Ok(deleted_remote_ids)
            }
            Err(err) => Err(err.into_connector_error()),
        }
    }

    async fn trash_target_message(
        &mut self,
        target: &MutationTargetMessage,
    ) -> Result<bool, ConnectorError> {
        let msg_id = self.resolved_gmail_message_id(target);
        match self.client.trash_message(&msg_id).await {
            Ok(()) => Ok(true),
            Err(err)
                if target.is_draft
                    && msg_id == target.remote_id
                    && (err.is_not_found() || err.status() == Some(400)) =>
            {
                match self.client.get_draft_message_id(&target.remote_id).await {
                    Ok(Some(resolved)) => {
                        self.draft_message_ids
                            .insert(target.remote_id.clone(), resolved.clone());
                        match self.client.trash_message(&resolved).await {
                            Ok(()) => Ok(true),
                            Err(retry_err) if retry_err.is_not_found() => Ok(false),
                            Err(retry_err) => Err(retry_err.into_connector_error()),
                        }
                    }
                    Ok(None) => Ok(false),
                    Err(draft_err) if draft_err.is_not_found() => Ok(false),
                    Err(draft_err) => Err(draft_err.into_connector_error()),
                }
            }
            Err(err) if err.is_not_found() => Ok(false),
            Err(err) => Err(err.into_connector_error()),
        }
    }

    async fn untrash_target_message(
        &mut self,
        target: &MutationTargetMessage,
    ) -> Result<Option<String>, ConnectorError> {
        let msg_id = self.resolved_gmail_message_id(target);
        match self.client.untrash_message(&msg_id).await {
            Ok(()) => Ok(Some(msg_id)),
            Err(err)
                if target.is_draft
                    && msg_id == target.remote_id
                    && (err.is_not_found() || err.status() == Some(400)) =>
            {
                match self.client.get_draft_message_id(&target.remote_id).await {
                    Ok(Some(resolved)) => {
                        self.draft_message_ids
                            .insert(target.remote_id.clone(), resolved.clone());
                        match self.client.untrash_message(&resolved).await {
                            Ok(()) => Ok(Some(resolved)),
                            Err(retry_err) if retry_err.is_not_found() => Ok(None),
                            Err(retry_err) => Err(retry_err.into_connector_error()),
                        }
                    }
                    Ok(None) => Ok(None),
                    Err(draft_err) if draft_err.is_not_found() => Ok(None),
                    Err(draft_err) => Err(draft_err.into_connector_error()),
                }
            }
            Err(err) if err.is_not_found() => Ok(None),
            Err(err) => Err(err.into_connector_error()),
        }
    }

    async fn apply_mutation_inner(
        &mut self,
        mutation_ids: &[MutationId],
        mutation: &RemoteMutation,
        store: Option<&dyn MailStorePort>,
    ) -> Result<MutationReceipt, ConnectorError> {
        match mutation {
            RemoteMutation::SetThreadsDone {
                remote_thread_ids,
                is_done,
                ..
            } => {
                let (add, remove) = if *is_done {
                    (Vec::new(), vec!["INBOX".to_string()])
                } else {
                    (vec!["INBOX".to_string()], Vec::new())
                };
                if let Some(store) = store
                    && !mutation_ids.is_empty()
                {
                    let mut targets: Vec<MutationTargetMessage> = self
                        .resolve_store_targets(mutation_ids, store)
                        .await?
                        .into_iter()
                        .filter(|t| !t.is_draft)
                        .collect();
                    if *is_done {
                        self.expand_unstored_thread_targets(
                            mutation_ids,
                            remote_thread_ids,
                            &mut targets,
                            store,
                            true,
                        )
                        .await?;
                    }
                    let deleted_remote_ids = self
                        .batch_modify_messages_allowing_not_found(&targets, &add, &remove)
                        .await?;
                    return Ok(MutationReceipt {
                        deleted_remote_ids,
                        ..MutationReceipt::default()
                    });
                }
                for thread_id in remote_thread_ids {
                    self.client
                        .modify_thread(thread_id, &add, &remove)
                        .await
                        .map_err(GoogleApiError::into_connector_error)?;
                }
                Ok(MutationReceipt::default())
            }
            RemoteMutation::MoveThreads {
                remote_thread_ids,
                add_collection_remote_ids,
                remove_collection_remote_ids,
                ..
            } => {
                let is_all_mail = |id: &str| {
                    id == GMAIL_ALL_MAIL_REMOTE_ID || id.eq_ignore_ascii_case("[Gmail]/All Mail")
                };
                let add: Vec<String> = add_collection_remote_ids
                    .iter()
                    .filter(|id| !is_all_mail(id))
                    .cloned()
                    .collect();
                let remove: Vec<String> = remove_collection_remote_ids
                    .iter()
                    .filter(|id| !is_all_mail(id))
                    .cloned()
                    .collect();
                if add.is_empty() && remove.is_empty() {
                    return Ok(MutationReceipt::default());
                }
                if let Some(store) = store
                    && !mutation_ids.is_empty()
                {
                    let mut targets: Vec<MutationTargetMessage> = self
                        .resolve_store_targets(mutation_ids, store)
                        .await?
                        .into_iter()
                        .filter(|t| !t.is_draft)
                        .collect();
                    if remove.iter().any(|label| label == "INBOX")
                        && !add.iter().any(|label| label == "SPAM")
                    {
                        self.expand_unstored_thread_targets(
                            mutation_ids,
                            remote_thread_ids,
                            &mut targets,
                            store,
                            true,
                        )
                        .await?;
                    }
                    let deleted_remote_ids = self
                        .batch_modify_messages_allowing_not_found(&targets, &add, &remove)
                        .await?;
                    return Ok(MutationReceipt {
                        deleted_remote_ids,
                        ..MutationReceipt::default()
                    });
                }
                for thread_id in remote_thread_ids {
                    self.client
                        .modify_thread(thread_id, &add, &remove)
                        .await
                        .map_err(GoogleApiError::into_connector_error)?;
                }
                Ok(MutationReceipt::default())
            }
            RemoteMutation::SetReadState {
                remote_message_ids,
                is_unread,
            } => {
                let (add, remove) = if *is_unread {
                    (vec!["UNREAD".to_string()], Vec::new())
                } else {
                    (Vec::new(), vec!["UNREAD".to_string()])
                };
                if remote_message_ids.len() == 1 {
                    self.client
                        .modify_message(&remote_message_ids[0], &add, &remove)
                        .await
                        .map_err(GoogleApiError::into_connector_error)?;
                } else {
                    self.client
                        .batch_modify_messages(remote_message_ids, &add, &remove)
                        .await
                        .map_err(GoogleApiError::into_connector_error)?;
                }
                Ok(MutationReceipt::default())
            }
            RemoteMutation::SetStarredState {
                remote_message_ids,
                is_starred,
            } => {
                let (add, remove) = if *is_starred {
                    (vec!["STARRED".to_string()], Vec::new())
                } else {
                    (Vec::new(), vec!["STARRED".to_string()])
                };
                if remote_message_ids.len() == 1 {
                    self.client
                        .modify_message(&remote_message_ids[0], &add, &remove)
                        .await
                        .map_err(GoogleApiError::into_connector_error)?;
                } else {
                    self.client
                        .batch_modify_messages(remote_message_ids, &add, &remove)
                        .await
                        .map_err(GoogleApiError::into_connector_error)?;
                }
                Ok(MutationReceipt::default())
            }
            RemoteMutation::TrashThreads {
                remote_thread_ids, ..
            } => {
                if let Some(store) = store
                    && !mutation_ids.is_empty()
                {
                    let mut targets = self.resolve_store_targets(mutation_ids, store).await?;
                    self.expand_unstored_thread_targets(
                        mutation_ids,
                        remote_thread_ids,
                        &mut targets,
                        store,
                        false,
                    )
                    .await?;
                    let mut deleted_remote_ids = Vec::new();
                    for target in &targets {
                        if !self.trash_target_message(target).await? {
                            deleted_remote_ids.push(target.remote_id.clone());
                        }
                    }
                    return Ok(MutationReceipt {
                        deleted_remote_ids,
                        ..MutationReceipt::default()
                    });
                }
                for thread_id in remote_thread_ids {
                    self.client
                        .trash_thread(thread_id)
                        .await
                        .map_err(GoogleApiError::into_connector_error)?;
                }
                Ok(MutationReceipt::default())
            }
            RemoteMutation::UntrashThreads {
                remote_thread_ids,
                restore_to_inbox,
                ..
            } => {
                if let Some(store) = store
                    && !mutation_ids.is_empty()
                {
                    let targets = self.resolve_store_targets(mutation_ids, store).await?;
                    let mut deleted_remote_ids = Vec::new();
                    let mut inbox_add_targets = Vec::new();
                    let mut inbox_remove_targets = Vec::new();
                    for target in targets {
                        match self.untrash_target_message(&target).await? {
                            Some(msg_id) => {
                                if !target.is_draft {
                                    let resolved_target = MutationTargetMessage {
                                        remote_id: msg_id,
                                        is_draft: false,
                                        is_sent: target.is_sent,
                                    };
                                    if *restore_to_inbox {
                                        if !target.is_sent {
                                            inbox_add_targets.push(resolved_target);
                                        }
                                    } else {
                                        inbox_remove_targets.push(resolved_target);
                                    }
                                }
                            }
                            None => deleted_remote_ids.push(target.remote_id),
                        }
                    }
                    if !inbox_add_targets.is_empty() {
                        deleted_remote_ids.extend(
                            self.batch_modify_messages_allowing_not_found(
                                &inbox_add_targets,
                                &["INBOX".to_string()],
                                &[],
                            )
                            .await?,
                        );
                    }
                    if !inbox_remove_targets.is_empty() {
                        deleted_remote_ids.extend(
                            self.batch_modify_messages_allowing_not_found(
                                &inbox_remove_targets,
                                &[],
                                &["INBOX".to_string()],
                            )
                            .await?,
                        );
                    }
                    return Ok(MutationReceipt {
                        deleted_remote_ids,
                        ..MutationReceipt::default()
                    });
                }
                for thread_id in remote_thread_ids {
                    self.client
                        .untrash_thread(thread_id)
                        .await
                        .map_err(GoogleApiError::into_connector_error)?;
                    if *restore_to_inbox {
                        self.client
                            .modify_thread(thread_id, &["INBOX".to_string()], &[])
                            .await
                            .map_err(GoogleApiError::into_connector_error)?;
                    }
                }
                Ok(MutationReceipt::default())
            }
            RemoteMutation::SetThreadsSpam {
                remote_thread_ids,
                is_spam,
                ..
            } => {
                if let Some(store) = store
                    && !mutation_ids.is_empty()
                {
                    let targets = self.resolve_store_targets(mutation_ids, store).await?;
                    let mut deleted_remote_ids = Vec::new();
                    if *is_spam {
                        deleted_remote_ids.extend(
                            self.batch_modify_messages_allowing_not_found(
                                &targets,
                                &["SPAM".to_string()],
                                &["INBOX".to_string()],
                            )
                            .await?,
                        );
                    } else {
                        let (remove_spam_only, restore_inbox): (Vec<_>, Vec<_>) =
                            targets.into_iter().partition(|t| t.is_draft || t.is_sent);
                        deleted_remote_ids.extend(
                            self.batch_modify_messages_allowing_not_found(
                                &restore_inbox,
                                &["INBOX".to_string()],
                                &["SPAM".to_string()],
                            )
                            .await?,
                        );
                        deleted_remote_ids.extend(
                            self.batch_modify_messages_allowing_not_found(
                                &remove_spam_only,
                                &[],
                                &["SPAM".to_string()],
                            )
                            .await?,
                        );
                    }
                    return Ok(MutationReceipt {
                        deleted_remote_ids,
                        ..MutationReceipt::default()
                    });
                }
                let (add, remove) = if *is_spam {
                    (vec!["SPAM".to_string()], vec!["INBOX".to_string()])
                } else {
                    (vec!["INBOX".to_string()], vec!["SPAM".to_string()])
                };
                for thread_id in remote_thread_ids {
                    self.client
                        .modify_thread(thread_id, &add, &remove)
                        .await
                        .map_err(GoogleApiError::into_connector_error)?;
                }
                Ok(MutationReceipt::default())
            }
            RemoteMutation::DeleteForever {
                remote_thread_ids,
                remote_message_ids,
                ..
            } => {
                let mut deleted_remote_ids = Vec::new();
                if let Some(store) = store
                    && !mutation_ids.is_empty()
                {
                    let targets = self.resolve_store_targets(mutation_ids, store).await?;
                    for target in targets {
                        if self
                            .delete_target_message(&target.remote_id, target.is_draft)
                            .await?
                        {
                            deleted_remote_ids.push(target.remote_id);
                        }
                    }
                } else if !remote_message_ids.is_empty() {
                    for message_id in remote_message_ids {
                        if self
                            .delete_target_message(message_id, message_id.starts_with("r-"))
                            .await?
                        {
                            deleted_remote_ids.push(message_id.clone());
                        }
                    }
                } else if store.is_none() {
                    for thread_id in remote_thread_ids {
                        let _ = self.delete_or_trash_thread(thread_id).await?;
                    }
                }
                Ok(MutationReceipt {
                    deleted_remote_ids,
                    ..MutationReceipt::default()
                })
            }
            RemoteMutation::EmptyFolder {
                collection_remote_id,
                remote_message_ids,
                ..
            } => {
                let mut target_ids: BTreeSet<String> = remote_message_ids.iter().cloned().collect();
                if !collection_remote_id.is_empty()
                    && collection_remote_id != GMAIL_ALL_MAIL_REMOTE_ID
                {
                    let mut page_token = None;
                    loop {
                        let page = self
                            .client
                            .list_messages(
                                None,
                                &[collection_remote_id.as_str()],
                                500,
                                page_token.as_deref(),
                                true,
                            )
                            .await
                            .map_err(GoogleApiError::into_connector_error)?;
                        for stub in page.messages {
                            target_ids.insert(stub.id);
                        }
                        match page.next_page_token.filter(|t| !t.is_empty()) {
                            Some(next) => page_token = Some(next),
                            None => break,
                        }
                    }
                }
                let mut deleted_remote_ids = Vec::new();
                for message_id in target_ids {
                    if self
                        .delete_target_message(&message_id, message_id.starts_with("r-"))
                        .await?
                    {
                        deleted_remote_ids.push(message_id);
                    }
                }
                Ok(MutationReceipt {
                    deleted_remote_ids,
                    ..MutationReceipt::default()
                })
            }
            RemoteMutation::UpsertDraft {
                remote_draft_id,
                remote_thread_id,
                raw_rfc5322,
            } => {
                let (draft_id, message_id, thread_id) = match remote_draft_id.as_deref() {
                    Some(existing_id) if !existing_id.is_empty() => match self
                        .client
                        .update_draft(existing_id, raw_rfc5322, remote_thread_id.as_deref())
                        .await
                    {
                        Ok(updated) => updated,
                        Err(err) if err.is_not_found() => self
                            .client
                            .create_draft(raw_rfc5322, remote_thread_id.as_deref())
                            .await
                            .map_err(GoogleApiError::into_connector_error)?,
                        Err(err) => return Err(err.into_connector_error()),
                    },
                    _ => self
                        .client
                        .create_draft(raw_rfc5322, remote_thread_id.as_deref())
                        .await
                        .map_err(GoogleApiError::into_connector_error)?,
                };
                if let Some(msg_id) = message_id.filter(|id| !id.is_empty()) {
                    self.draft_message_ids.insert(draft_id.clone(), msg_id);
                }
                Ok(MutationReceipt {
                    remote_id: Some(draft_id),
                    remote_thread_id: thread_id,
                    ..MutationReceipt::default()
                })
            }
            RemoteMutation::DeleteDraft { remote_draft_id } => {
                self.client
                    .delete_draft(remote_draft_id)
                    .await
                    .map_err(GoogleApiError::into_connector_error)?;
                self.draft_message_ids.remove(remote_draft_id);
                Ok(MutationReceipt::default())
            }
            RemoteMutation::SendMessage {
                associated_remote_draft_id,
                remote_thread_id,
                rfc_message_id,
                raw_rfc5322,
                smtp_transmitted,
            } => {
                let bare_msg_id = resolve_outbound_rfc_message_id(rfc_message_id, raw_rfc5322);
                let previously_attempted = *smtp_transmitted
                    || bare_msg_id
                        .as_deref()
                        .is_some_and(|id| self.attempted_send_message_ids.contains(id));

                if previously_attempted && let Some(msg_id) = bare_msg_id.as_deref() {
                    let list = self
                        .client
                        .list_messages(
                            Some(&format!("rfc822msgid:{msg_id}")),
                            &["SENT"],
                            5,
                            None,
                            false,
                        )
                        .await
                        .map_err(GoogleApiError::into_connector_error)?;
                    if let Some(existing) = list.messages.into_iter().next() {
                        self.attempted_send_message_ids.remove(msg_id);
                        if let Some(draft_id) = associated_remote_draft_id
                            .as_deref()
                            .filter(|s| !s.is_empty())
                        {
                            let _ = self.client.delete_draft(draft_id).await;
                        }
                        return Ok(MutationReceipt {
                            remote_id: Some(existing.id),
                            remote_thread_id: existing.thread_id,
                            ..MutationReceipt::default()
                        });
                    }
                }

                if let Some(msg_id) = &bare_msg_id {
                    self.attempted_send_message_ids.insert(msg_id.clone());
                }

                let send_result = self
                    .client
                    .send_message(raw_rfc5322, remote_thread_id.as_deref())
                    .await;
                let (sent_id, sent_thread_id) = match send_result {
                    Ok(sent) => sent,
                    Err(err) => {
                        let connector_err = err.into_connector_error();
                        if matches!(connector_err, ConnectorError::Transient(_))
                            && let (Some(mid), Some(store)) = (mutation_ids.first().copied(), store)
                        {
                            let _ = store.mark_send_smtp_transmitted(mid).await;
                        }
                        return Err(connector_err);
                    }
                };

                if let Some(msg_id) = bare_msg_id.as_deref() {
                    self.attempted_send_message_ids.remove(msg_id);
                }
                if let Some(draft_id) = associated_remote_draft_id
                    .as_deref()
                    .filter(|s| !s.is_empty())
                {
                    let _ = self.client.delete_draft(draft_id).await;
                }
                Ok(MutationReceipt {
                    remote_id: Some(sent_id),
                    remote_thread_id: sent_thread_id,
                    ..MutationReceipt::default()
                })
            }
        }
    }
}

#[derive(Default)]
struct ExtractedGmailParts {
    text_plain: Option<String>,
    text_html: Option<String>,
    calendar_ics: Vec<SyntheticCalendarPart>,
    seen_calendar_ics: HashMap<String, usize>,
    pending_calendar_fetches: Vec<PendingGmailCalendarFetch>,
    pending_attachments: Vec<PendingGmailAttachment>,
}

struct PendingGmailCalendarFetch {
    att_id: String,
    declared_charset: Option<String>,
    method: Option<ItipMethod>,
}

async fn fetch_gmail_message_and_parts(
    client: &GmailApiClient,
    msg_id: &str,
) -> Result<(GmailStructuredMessage, ExtractedGmailParts), GoogleApiError> {
    let msg = client.get_message_full(msg_id).await?;
    let mut extracted = ExtractedGmailParts::default();
    let body_charset_hint = msg.payload.as_ref().and_then(find_gmail_body_charset_hint);
    if let Some(root) = &msg.payload {
        walk_gmail_parts(root, body_charset_hint.as_deref(), &mut extracted);
    }
    let pending_fetches = std::mem::take(&mut extracted.pending_calendar_fetches);
    let mut fetched_att_ids = HashSet::new();
    for fetch in pending_fetches {
        if !fetched_att_ids.insert(fetch.att_id.clone()) {
            continue;
        }
        match client.get_attachment(&msg.id, &fetch.att_id).await {
            Ok(bytes) => {
                if (bytes.len() as u64) <= MAX_CALENDAR_ICS_BYTES {
                    let text = decode_text_bytes(
                        &bytes,
                        fetch.declared_charset.as_deref(),
                        false,
                        body_charset_hint.as_deref(),
                    );
                    push_deduped_calendar_part(
                        &mut extracted.calendar_ics,
                        &mut extracted.seen_calendar_ics,
                        text,
                        fetch.method,
                    );
                }
            }
            Err(err) if matches!(err.status(), Some(400 | 404)) => {
                tracing::warn!(
                    msg_id = %msg.id,
                    att_id = %fetch.att_id,
                    error = ?err,
                    "skipping unavailable Gmail calendar attachment part"
                );
            }
            Err(err) => return Err(err),
        }
    }
    Ok((msg, extracted))
}

struct PendingGmailAttachment {
    mime_part_id: String,
    att_id: String,
    explicit_filename: Option<String>,
    mime_type: String,
    byte_size: u64,
    content_id: Option<String>,
    disposition: PartDisposition,
    is_calendar: bool,
}

struct GmailAttachmentLocator<'a> {
    msg_id: &'a str,
    att_id: &'a str,
    mime_part_id: Option<&'a str>,
    ordinal: Option<usize>,
    byte_size: Option<u64>,
    mime_type: Option<&'a str>,
    content_id: Option<&'a str>,
}

struct GmailAttachmentPart<'a> {
    mime_part_id: &'a str,
    ordinal: usize,
    attachment_id: Option<&'a str>,
    inline_data: Option<&'a str>,
    filename: String,
    mime_type: String,
    byte_size: u64,
    content_id: Option<String>,
}

fn format_gmail_attachment_locator(
    msg_id: &str,
    att_id: &str,
    mime_part_id: &str,
    ordinal: usize,
    byte_size: u64,
    mime_type: &str,
    content_id: Option<&str>,
) -> String {
    let cid = content_id.unwrap_or("");
    format!("gmail:{msg_id}:{att_id}#{mime_part_id}|{ordinal}|{byte_size}|{mime_type}|{cid}")
}

fn parse_gmail_attachment_locator(part_id: &str) -> Option<GmailAttachmentLocator<'_>> {
    let rest = part_id.strip_prefix("gmail:")?;
    let (core, meta) = match rest.split_once('#') {
        Some((core, meta)) => (core, Some(meta)),
        None => (rest, None),
    };
    let (msg_id, att_id) = core.split_once(':')?;
    if msg_id.is_empty() || att_id.is_empty() {
        return None;
    }
    let (mime_part_id, ordinal, byte_size, mime_type, content_id) = if let Some(meta) = meta {
        let mut fields = meta.splitn(5, '|');
        let mp = fields.next().filter(|s| !s.is_empty());
        let ord = fields.next().and_then(|s| s.parse::<usize>().ok());
        let size = fields.next().and_then(|s| s.parse::<u64>().ok());
        let mt = fields.next().filter(|s| !s.is_empty());
        let cid = fields.next().filter(|s| !s.is_empty());
        (mp, ord, size, mt, cid)
    } else {
        (None, None, None, None, None)
    };
    Some(GmailAttachmentLocator {
        msg_id,
        att_id,
        mime_part_id,
        ordinal,
        byte_size,
        mime_type,
        content_id,
    })
}

struct GmailAttachmentCandidate<'a> {
    attachment_id: Option<&'a str>,
    inline_data: Option<&'a str>,
    explicit_filename: Option<String>,
    mime_type: String,
    disposition: PartDisposition,
    content_id: Option<String>,
    is_calendar: bool,
}

fn normalize_gmail_mime_type(mime_type: &str) -> String {
    mime_type
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase()
}

fn is_ignored_gmail_attachment_mime(mime_lower: &str) -> bool {
    mime_lower.starts_with("multipart/")
        || matches!(
            mime_lower,
            "message/delivery-status"
                | "message/disposition-notification"
                | "application/pgp-signature"
                | "application/pkcs7-signature"
                | "application/x-pkcs7-signature"
        )
}

fn is_calendar_gmail_part(mime_lower: &str, explicit_filename: Option<&str>) -> bool {
    mime_lower == "text/calendar"
        || mime_lower == "application/ics"
        || explicit_filename.is_some_and(|name| name.to_ascii_lowercase().ends_with(".ics"))
}

fn classify_gmail_attachment_part<'a>(
    part: &'a GmailMessagePart,
) -> Option<GmailAttachmentCandidate<'a>> {
    let mime_lower = normalize_gmail_mime_type(&part.mime_type);
    if is_ignored_gmail_attachment_mime(&mime_lower) {
        return None;
    }

    let disposition = PartDisposition::from_header(gmail_part_header(part, "Content-Disposition"));
    let content_id = gmail_part_header(part, "Content-ID").and_then(normalize_content_id);
    let explicit_filename =
        (!part.filename.trim().is_empty()).then(|| normalize_filename_nfc(part.filename.trim()));
    let is_attachment_disp = disposition == PartDisposition::Attachment;
    if matches!(mime_lower.as_str(), "text/plain" | "text/html")
        && !is_attachment_disp
        && explicit_filename.is_none()
    {
        return None;
    }

    let is_calendar = is_calendar_gmail_part(&mime_lower, explicit_filename.as_deref());
    let attachment_id = part
        .body
        .as_ref()
        .and_then(|b| b.attachment_id.as_deref())
        .filter(|id| !id.is_empty());
    let inline_data = part
        .body
        .as_ref()
        .and_then(|b| b.data.as_deref())
        .filter(|d| !d.is_empty());

    let is_eligible = if is_calendar {
        (attachment_id.is_some() || inline_data.is_some())
            && (is_attachment_disp || explicit_filename.is_some())
    } else if attachment_id.is_some() {
        true
    } else {
        inline_data.is_some()
            && (is_attachment_disp || explicit_filename.is_some() || content_id.is_some())
    };
    if !is_eligible {
        return None;
    }

    let mime_type = if part.mime_type.trim().is_empty() {
        "application/octet-stream".to_string()
    } else {
        part.mime_type.trim().to_string()
    };

    Some(GmailAttachmentCandidate {
        attachment_id,
        inline_data,
        explicit_filename,
        mime_type,
        disposition,
        content_id,
        is_calendar,
    })
}

fn collect_gmail_attachment_parts<'a>(
    part: &'a GmailMessagePart,
    out: &mut Vec<GmailAttachmentPart<'a>>,
) {
    if !part.parts.is_empty() {
        for child in &part.parts {
            collect_gmail_attachment_parts(child, out);
        }
        return;
    }

    let Some(candidate) = classify_gmail_attachment_part(part) else {
        return;
    };

    let ordinal = out.len();
    let filename = candidate.explicit_filename.unwrap_or_else(|| {
        let label = if part.part_id.trim().is_empty() {
            (ordinal + 1).to_string()
        } else {
            part.part_id.clone()
        };
        fallback_attachment_filename(
            &label,
            &candidate.mime_type,
            candidate.disposition == PartDisposition::Inline,
            candidate.is_calendar,
        )
    });
    let byte_size = part.body.as_ref().map_or(0, |b| b.size);
    out.push(GmailAttachmentPart {
        mime_part_id: part.part_id.as_str(),
        ordinal,
        attachment_id: candidate.attachment_id,
        inline_data: candidate.inline_data,
        filename,
        mime_type: candidate.mime_type,
        byte_size,
        content_id: candidate.content_id,
    });
}

fn match_refreshed_gmail_attachment<'a>(
    parts: &'a [GmailAttachmentPart<'a>],
    locator: &GmailAttachmentLocator<'_>,
    requested_filename: &str,
) -> Option<&'a GmailAttachmentPart<'a>> {
    if locator.att_id == GMAIL_INLINE_PART_ATTACHMENT_ID {
        let mp = locator.mime_part_id?;
        return parts.iter().find(|p| {
            p.mime_part_id == mp && p.attachment_id.is_none() && p.inline_data.is_some()
        });
    }

    if let Some(cid) = locator.content_id
        && let Some(found) = parts.iter().find(|p| {
            p.content_id
                .as_deref()
                .is_some_and(|c| c.eq_ignore_ascii_case(cid))
        })
    {
        return Some(found);
    }

    if let Some(mp) = locator.mime_part_id
        && let Some(found) = parts.iter().find(|p| p.mime_part_id == mp)
    {
        return Some(found);
    }

    let wanted_name = normalize_filename_nfc(requested_filename.trim());
    if !wanted_name.is_empty() {
        if let (Some(size), Some(mt)) = (locator.byte_size, locator.mime_type)
            && let Some(found) = parts.iter().find(|p| {
                p.filename == wanted_name
                    && p.byte_size == size
                    && p.mime_type.eq_ignore_ascii_case(mt)
            })
        {
            return Some(found);
        }
        if let Some(found) = parts.iter().find(|p| p.filename == wanted_name) {
            return Some(found);
        }
        if let Some(found) = parts
            .iter()
            .find(|p| p.filename.eq_ignore_ascii_case(&wanted_name))
        {
            return Some(found);
        }
    }

    if let Some(ord) = locator.ordinal
        && let Some(found) = parts.get(ord)
    {
        return Some(found);
    }

    if parts.len() == 1 {
        return parts.first();
    }

    None
}

fn resolve_outbound_rfc_message_id(rfc_message_id: &str, raw_rfc5322: &[u8]) -> Option<String> {
    let direct = rfc_message_id
        .trim()
        .trim_matches(|c| c == '<' || c == '>')
        .trim();
    if !direct.is_empty() {
        return Some(direct.to_string());
    }
    parse_mime_message(raw_rfc5322)
        .ok()
        .and_then(|parsed| parsed.rfc_message_id)
        .map(|id| {
            id.trim()
                .trim_matches(|c| c == '<' || c == '>')
                .trim()
                .to_string()
        })
        .filter(|id| !id.is_empty())
}

fn is_ascii_or_utf8_charset(label: &str) -> bool {
    let trimmed = label.trim().trim_matches(|c| c == '"' || c == '\'').trim();
    matches!(
        trimmed.to_ascii_lowercase().as_str(),
        "utf-8" | "utf8" | "us-ascii" | "ascii" | "ansi_x3.4-1968"
    )
}

fn find_gmail_body_charset_hint(part: &GmailMessagePart) -> Option<String> {
    if !part.parts.is_empty() {
        return part.parts.iter().find_map(find_gmail_body_charset_hint);
    }
    let mime_lower = part.mime_type.trim().to_ascii_lowercase();
    if mime_lower.starts_with("text/") {
        return gmail_part_header(part, "Content-Type")
            .and_then(extract_charset_from_content_type)
            .filter(|cs| !is_ascii_or_utf8_charset(cs));
    }
    None
}

fn gmail_part_header<'a>(part: &'a GmailMessagePart, name: &str) -> Option<&'a str> {
    part.headers
        .iter()
        .find(|h| h.name.eq_ignore_ascii_case(name))
        .map(|h| h.value.as_str())
}

fn walk_gmail_parts(
    part: &GmailMessagePart,
    body_charset_hint: Option<&str>,
    out: &mut ExtractedGmailParts,
) {
    if !part.parts.is_empty() {
        for child in &part.parts {
            walk_gmail_parts(child, body_charset_hint, out);
        }
        return;
    }

    let content_type_header = gmail_part_header(part, "Content-Type");
    let declared_charset = content_type_header.and_then(extract_charset_from_content_type);
    let declared_method = content_type_header.and_then(extract_content_type_method);

    if let Some(candidate) = classify_gmail_attachment_part(part) {
        let (att_id, byte_size) = match candidate.attachment_id {
            Some(id) => (id.to_string(), part.body.as_ref().map_or(0, |b| b.size)),
            None => {
                let size = part
                    .body
                    .as_ref()
                    .map(|b| b.size)
                    .filter(|&size| size > 0)
                    .unwrap_or_else(|| {
                        candidate
                            .inline_data
                            .and_then(|d| decode_gmail_base64url(d).ok())
                            .map_or(0, |bytes| bytes.len() as u64)
                    });
                (GMAIL_INLINE_PART_ATTACHMENT_ID.to_string(), size)
            }
        };
        if candidate.is_calendar {
            if let Some(inline_data) = candidate.inline_data {
                if let Ok(bytes) = decode_gmail_base64url(inline_data)
                    && (bytes.len() as u64) <= MAX_CALENDAR_ICS_BYTES
                {
                    let text = decode_text_bytes(
                        &bytes,
                        declared_charset.as_deref(),
                        false,
                        body_charset_hint,
                    );
                    push_deduped_calendar_part(
                        &mut out.calendar_ics,
                        &mut out.seen_calendar_ics,
                        text,
                        declared_method,
                    );
                }
            } else if let Some(remote_att_id) = candidate.attachment_id
                && byte_size <= MAX_CALENDAR_ICS_BYTES
            {
                out.pending_calendar_fetches
                    .push(PendingGmailCalendarFetch {
                        att_id: remote_att_id.to_string(),
                        declared_charset,
                        method: declared_method,
                    });
            }
        }
        out.pending_attachments.push(PendingGmailAttachment {
            mime_part_id: part.part_id.clone(),
            att_id,
            explicit_filename: candidate.explicit_filename,
            mime_type: candidate.mime_type,
            byte_size,
            content_id: candidate.content_id,
            disposition: candidate.disposition,
            is_calendar: candidate.is_calendar,
        });
        return;
    }

    let mime_lower = normalize_gmail_mime_type(&part.mime_type);
    if is_ignored_gmail_attachment_mime(&mime_lower) {
        return;
    }

    let inline_bytes = part
        .body
        .as_ref()
        .and_then(|b| b.data.as_deref())
        .filter(|d| !d.is_empty())
        .and_then(|d| decode_gmail_base64url(d).ok());

    let explicit_filename =
        (!part.filename.trim().is_empty()).then(|| normalize_filename_nfc(part.filename.trim()));
    if is_calendar_gmail_part(&mime_lower, explicit_filename.as_deref()) {
        if let Some(bytes) = inline_bytes {
            if (bytes.len() as u64) <= MAX_CALENDAR_ICS_BYTES {
                let text = decode_text_bytes(
                    &bytes,
                    declared_charset.as_deref(),
                    false,
                    body_charset_hint,
                );
                push_deduped_calendar_part(
                    &mut out.calendar_ics,
                    &mut out.seen_calendar_ics,
                    text,
                    declared_method,
                );
            }
        } else if let Some(body) = &part.body
            && let Some(att_id) = body.attachment_id.as_deref().filter(|id| !id.is_empty())
            && body.size <= MAX_CALENDAR_ICS_BYTES
        {
            out.pending_calendar_fetches
                .push(PendingGmailCalendarFetch {
                    att_id: att_id.to_string(),
                    declared_charset,
                    method: declared_method,
                });
        }
        return;
    }

    if mime_lower == "text/plain" && out.text_plain.is_none() {
        if let Some(bytes) = inline_bytes {
            out.text_plain = Some(decode_text_bytes(
                &bytes,
                declared_charset.as_deref(),
                false,
                body_charset_hint,
            ));
        }
    } else if mime_lower == "text/html"
        && out.text_html.is_none()
        && let Some(bytes) = inline_bytes
    {
        out.text_html = Some(decode_text_bytes(
            &bytes,
            declared_charset.as_deref(),
            true,
            body_charset_hint,
        ));
    }
}

fn default_system_collection_ids() -> HashSet<String> {
    [
        "INBOX",
        "SENT",
        "DRAFT",
        "TRASH",
        "SPAM",
        "STARRED",
        GMAIL_ALL_MAIL_REMOTE_ID,
    ]
    .into_iter()
    .map(str::to_string)
    .collect()
}

fn map_gmail_label_to_collection(label: &GmailLabel) -> Option<RemoteCollection> {
    match label.id.as_str() {
        "INBOX" => Some(RemoteCollection {
            remote_id: "INBOX".to_string(),
            display_name: "Inbox".to_string(),
            kind: CollectionKind::GmailLabel,
            system_role: Some(SystemRole::Inbox),
            path: FolderPath::default(),
        }),
        "SENT" => Some(RemoteCollection {
            remote_id: "SENT".to_string(),
            display_name: "Sent".to_string(),
            kind: CollectionKind::GmailLabel,
            system_role: Some(SystemRole::Sent),
            path: FolderPath::default(),
        }),
        "DRAFT" => Some(RemoteCollection {
            remote_id: "DRAFT".to_string(),
            display_name: "Drafts".to_string(),
            kind: CollectionKind::GmailLabel,
            system_role: Some(SystemRole::Drafts),
            path: FolderPath::default(),
        }),
        "TRASH" => Some(RemoteCollection {
            remote_id: "TRASH".to_string(),
            display_name: "Trash".to_string(),
            kind: CollectionKind::GmailLabel,
            system_role: Some(SystemRole::Trash),
            path: FolderPath::default(),
        }),
        "SPAM" => Some(RemoteCollection {
            remote_id: "SPAM".to_string(),
            display_name: "Spam".to_string(),
            kind: CollectionKind::GmailLabel,
            system_role: Some(SystemRole::Spam),
            path: FolderPath::default(),
        }),
        "STARRED" => Some(RemoteCollection {
            remote_id: "STARRED".to_string(),
            display_name: "Starred".to_string(),
            kind: CollectionKind::GmailLabel,
            system_role: Some(SystemRole::Starred),
            path: FolderPath::default(),
        }),
        _ if label.label_type.as_deref() == Some("user") => {
            let parts: Vec<&str> = label
                .name
                .split('/')
                .filter(|seg| !seg.is_empty())
                .collect();
            let (parents, display_name) = match parts.split_last() {
                Some((leaf, parents)) => (
                    parents.iter().map(|s| (*s).to_string()).collect(),
                    (*leaf).to_string(),
                ),
                None => (Vec::new(), label.name.clone()),
            };
            let path = if parents.is_empty() {
                FolderPath::default()
            } else {
                FolderPath {
                    parents,
                    delimiter: Some('/'),
                }
            };
            Some(RemoteCollection {
                remote_id: label.id.clone(),
                display_name,
                kind: CollectionKind::GmailLabel,
                system_role: None,
                path,
            })
        }
        _ => None,
    }
}

fn map_message_labels_to_collections(
    label_ids: &[String],
    known_collection_ids: &HashSet<String>,
) -> Vec<String> {
    let is_trash_or_spam = label_ids.iter().any(|l| l == "TRASH" || l == "SPAM");
    let mut collections = Vec::with_capacity(label_ids.len() + 1);
    for label in label_ids {
        if is_trash_or_spam && label == "DRAFT" {
            continue;
        }
        if (known_collection_ids.contains(label.as_str()) || is_user_label_id(label))
            && !collections.contains(label)
        {
            collections.push(label.clone());
        }
    }
    if !is_trash_or_spam && !collections.iter().any(|c| c == GMAIL_ALL_MAIL_REMOTE_ID) {
        collections.push(GMAIL_ALL_MAIL_REMOTE_ID.to_string());
    }
    collections
}

fn is_user_label_id(label: &str) -> bool {
    !matches!(
        label,
        "UNREAD" | "IMPORTANT" | "CHAT" | "INBOX" | "SENT" | "DRAFT" | "TRASH" | "SPAM" | "STARRED"
    ) && !label.starts_with("CATEGORY_")
}

fn decode_gmail_base64url(encoded: &str) -> Result<Vec<u8>, ConnectorError> {
    let stripped = encoded.trim_end_matches('=');
    URL_SAFE_NO_PAD
        .decode(stripped)
        .or_else(|_| URL_SAFE.decode(encoded))
        .map_err(|err| {
            ConnectorError::Permanent(format!("invalid base64url in Gmail message raw: {err}"))
        })
}

pub(crate) fn build_gmail_search_query(query: &RemoteSearchQuery) -> String {
    let mut parts: Vec<String> = Vec::new();
    for sender in &query.from {
        let trimmed = sender.trim();
        if !trimmed.is_empty() {
            parts.push(format!("from:{}", quote_if_needed(trimmed)));
        }
    }
    for recipient in &query.to {
        let trimmed = recipient.trim();
        if !trimmed.is_empty() {
            parts.push(format!("to:{}", quote_if_needed(trimmed)));
        }
    }
    if let Some(is_unread) = query.is_unread {
        parts.push(if is_unread {
            "is:unread".to_string()
        } else {
            "-is:unread".to_string()
        });
    }
    if let Some(is_starred) = query.is_starred {
        parts.push(if is_starred {
            "is:starred".to_string()
        } else {
            "-is:starred".to_string()
        });
    }
    for term in &query.text {
        let trimmed = term.trim();
        if !trimmed.is_empty() {
            parts.push(quote_if_needed(trimmed));
        }
    }
    parts.join(" ")
}

fn quote_if_needed(term: &str) -> String {
    if term.contains(char::is_whitespace) {
        format!("\"{}\"", term.replace('"', "\\\""))
    } else {
        term.to_string()
    }
}
