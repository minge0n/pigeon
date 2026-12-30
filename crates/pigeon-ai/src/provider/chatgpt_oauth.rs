use std::collections::HashMap;
use std::fmt;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock};
use std::time::Duration;

use async_trait::async_trait;
use aws_lc_rs::constant_time::verify_slices_are_equal;
use aws_lc_rs::rand as lc_rand;
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use chrono::{DateTime, Utc};
use futures::StreamExt;
use reqwest::Client;
use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::{Mutex as AsyncMutex, mpsc};
use url::Url;

use crate::error::AiError;
use crate::image_prepare::prepare_request_images_for_provider;
use crate::provider::AiProvider;
use crate::provider::http_common::{
    build_http_client, map_http_error, map_reqwest_error, normalize_base_url, request_timeout,
};
use crate::provider::sse::SseParser;
use crate::runtime::CredentialStore;
use crate::secret::SecretString;
use crate::settings::{
    AiProviderKind, DEFAULT_CHATGPT_API_BASE_URL, DEFAULT_CHATGPT_AUTH_BASE_URL,
};
use crate::types::{
    AiModelInfo, AiRequest, AiResponse, AiRole, AiStream, AiStreamEvent, ChatTranscriptMessage,
    ProviderAvailability, ProviderToolTurnRequest, ProviderToolTurnResponse, TokenUsage,
    ToolCallRequest,
};

pub const SIWC_DYNAMIC_CLIENT_ID: &str = "dynamic_agent_client";
pub const SIWC_CLIENT_ID_ENV: &str = "PIGEON_OPENAI_CLIENT_ID";
pub const SIWC_DEFAULT_AGENT_NAME: &str = "Pigeon";
pub const SIWC_SCOPE: &str =
    "openid profile email offline_access resource.invoke chatgpt.tokens.use.direct";
pub const SIWC_RESOURCE: &str = "https://api.openai.com/v1";

pub fn resolve_siwc_client_id_from_lookup(
    lookup: impl Fn(&str) -> Option<String>,
) -> Option<String> {
    normalize_persisted_client_id(lookup(SIWC_CLIENT_ID_ENV))
        .or_else(resolve_siwc_compiled_client_id)
}

pub fn resolve_siwc_client_id_override() -> Option<String> {
    resolve_siwc_client_id_from_lookup(|key| std::env::var(key).ok())
}

fn resolve_siwc_compiled_client_id() -> Option<String> {
    normalize_persisted_client_id(option_env!("PIGEON_OPENAI_CLIENT_ID").map(str::to_owned))
}

fn normalize_persisted_client_id(raw: Option<String>) -> Option<String> {
    raw.map(|value| value.trim().to_owned())
        .filter(|id| is_valid_persisted_client_id(id))
}

const CALLBACK_SUCCESS_HTML: &str =
    "<!doctype html><html><body><p>Signed in to Pigeon. You can close this tab.</p></body></html>";
const MAX_CALLBACK_HEAD_BYTES: usize = 16 * 1024;
const CALLBACK_CONN_READ_TIMEOUT: Duration = Duration::from_secs(3);
const MAX_CONCURRENT_CALLBACK_CONNS: usize = 32;

#[derive(Clone, PartialEq, Eq)]
pub struct ChatGptOAuthCredentials {
    pub access_token: SecretString,
    pub refresh_token: Option<SecretString>,
    pub client_id: String,
    pub expires_at: Option<DateTime<Utc>>,
    pub account_email: Option<String>,
}

impl fmt::Debug for ChatGptOAuthCredentials {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ChatGptOAuthCredentials")
            .field("access_token", &self.access_token)
            .field("refresh_token", &self.refresh_token)
            .field("client_id", &self.client_id)
            .field("expires_at", &self.expires_at)
            .field("account_email", &self.account_email)
            .finish()
    }
}

#[derive(Serialize, Deserialize)]
struct StoredCredentialsWire {
    access_token: String,
    #[serde(default)]
    refresh_token: Option<String>,
    #[serde(default)]
    client_id: String,
    #[serde(default)]
    expires_at: Option<DateTime<Utc>>,
    #[serde(default)]
    account_email: Option<String>,
}

impl ChatGptOAuthCredentials {
    pub fn to_secret_json(&self) -> Result<SecretString, AiError> {
        if !is_valid_persisted_client_id(&self.client_id) {
            return Err(AiError::AuthRequired {
                provider: AiProviderKind::ChatGptOAuth,
                detail: "ChatGPT OAuth client_id must be a persisted oaiapp_ identifier".to_owned(),
            });
        }
        let wire = StoredCredentialsWire {
            access_token: self.access_token.expose().to_owned(),
            refresh_token: self
                .refresh_token
                .as_ref()
                .map(|tok| tok.expose().to_owned()),
            client_id: self.client_id.clone(),
            expires_at: self.expires_at,
            account_email: self.account_email.clone(),
        };
        let encoded = serde_json::to_string(&wire).map_err(|err| {
            AiError::InvalidRequest(format!("failed to encode ChatGPT OAuth credentials: {err}"))
        })?;
        Ok(SecretString::new(encoded))
    }

    pub fn from_secret_json(raw: &SecretString) -> Result<Self, AiError> {
        let trimmed = raw.expose().trim();
        if trimmed.is_empty() {
            return Err(AiError::AuthRequired {
                provider: AiProviderKind::ChatGptOAuth,
                detail: "missing ChatGPT OAuth credentials".to_owned(),
            });
        }
        let wire: StoredCredentialsWire =
            serde_json::from_str(trimmed).map_err(|err| AiError::AuthRequired {
                provider: AiProviderKind::ChatGptOAuth,
                detail: format!("invalid stored ChatGPT OAuth credentials: {err}"),
            })?;
        if wire.access_token.trim().is_empty() {
            return Err(AiError::AuthRequired {
                provider: AiProviderKind::ChatGptOAuth,
                detail: "stored ChatGPT OAuth access token is empty".to_owned(),
            });
        }
        if !is_valid_persisted_client_id(&wire.client_id) {
            return Err(AiError::AuthRequired {
                provider: AiProviderKind::ChatGptOAuth,
                detail: "stored ChatGPT OAuth client_id must be an oaiapp_ identifier".to_owned(),
            });
        }
        Ok(Self {
            access_token: SecretString::new(wire.access_token),
            refresh_token: wire
                .refresh_token
                .filter(|s| !s.trim().is_empty())
                .map(SecretString::new),
            client_id: wire.client_id,
            expires_at: wire.expires_at,
            account_email: wire.account_email.filter(|s| !s.trim().is_empty()),
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SiwcAuthConfig {
    pub auth_base_url: String,
    pub api_base_url: String,
    pub existing_client_id: Option<String>,
    pub agent_name_hint: String,
    pub ext_agent_host_id: String,
    pub resource: String,
}

impl SiwcAuthConfig {
    pub fn new(ext_agent_host_id: impl Into<String>) -> Self {
        Self {
            auth_base_url: DEFAULT_CHATGPT_AUTH_BASE_URL.to_owned(),
            api_base_url: DEFAULT_CHATGPT_API_BASE_URL.to_owned(),
            existing_client_id: None,
            agent_name_hint: SIWC_DEFAULT_AGENT_NAME.to_owned(),
            ext_agent_host_id: ext_agent_host_id.into(),
            resource: SIWC_RESOURCE.to_owned(),
        }
    }
}

pub struct SiwcAuthFlow {
    listener: TcpListener,
    auth_base_url: String,
    resource: String,
    redirect_uri: String,
    authorize_url: String,
    state: String,
    code_verifier: SecretString,
    existing_client_id: Option<String>,
}

impl SiwcAuthFlow {
    pub async fn start(config: SiwcAuthConfig) -> Result<Self, AiError> {
        let auth_base_url =
            normalize_base_url(&config.auth_base_url, AiProviderKind::ChatGptOAuth)?;
        let _ = normalize_base_url(&config.api_base_url, AiProviderKind::ChatGptOAuth)?;

        let persisted_client_id =
            normalize_persisted_client_id(std::env::var(SIWC_CLIENT_ID_ENV).ok())
                .or_else(|| normalize_persisted_client_id(config.existing_client_id))
                .or_else(resolve_siwc_compiled_client_id);
        let ext_agent_host_id = config.ext_agent_host_id.trim();

        if persisted_client_id.is_none() && ext_agent_host_id.is_empty() {
            return Err(AiError::InvalidRequest(
                "ext_agent_host_id is required for initial Sign in with ChatGPT flow".to_owned(),
            ));
        }

        let listener =
            TcpListener::bind("127.0.0.1:0")
                .await
                .map_err(|err| AiError::Transport {
                    provider: AiProviderKind::ChatGptOAuth,
                    detail: format!("failed to bind OAuth loopback listener: {err}"),
                })?;
        let port = listener
            .local_addr()
            .map_err(|err| AiError::Transport {
                provider: AiProviderKind::ChatGptOAuth,
                detail: format!("failed to inspect OAuth loopback address: {err}"),
            })?
            .port();
        let redirect_uri = format!("http://127.0.0.1:{port}/callback");

        let code_verifier = generate_random_urlsafe(32)?;
        let code_challenge = pkce_s256(&code_verifier);
        let state = generate_random_urlsafe(32)?;

        let mut url = Url::parse(&format!("{auth_base_url}/api/accounts/authorize"))
            .map_err(|err| AiError::InvalidRequest(format!("invalid authorize URL: {err}")))?;
        {
            let mut pairs = url.query_pairs_mut();
            pairs.append_pair("response_type", "code");
            pairs.append_pair("redirect_uri", &redirect_uri);
            pairs.append_pair("scope", SIWC_SCOPE);
            pairs.append_pair("resource", &config.resource);
            pairs.append_pair("state", &state);
            pairs.append_pair("code_challenge", &code_challenge);
            pairs.append_pair("code_challenge_method", "S256");

            if let Some(client_id) = &persisted_client_id {
                pairs.append_pair("client_id", client_id);
                if !ext_agent_host_id.is_empty() {
                    pairs.append_pair("ext_agent_host_id", ext_agent_host_id);
                }
            } else {
                pairs.append_pair("client_id", SIWC_DYNAMIC_CLIENT_ID);
                pairs.append_pair("agent_name_hint", &config.agent_name_hint);
                pairs.append_pair("ext_agent_host_id", ext_agent_host_id);
            }
        }

        Ok(Self {
            listener,
            auth_base_url,
            resource: config.resource,
            redirect_uri,
            authorize_url: url.into(),
            state,
            code_verifier: SecretString::new(code_verifier),
            existing_client_id: persisted_client_id,
        })
    }

    pub fn authorize_url(&self) -> &str {
        &self.authorize_url
    }

    pub fn redirect_uri(&self) -> &str {
        &self.redirect_uri
    }

    pub fn state(&self) -> &str {
        &self.state
    }

    pub async fn wait_for_callback(
        self,
        timeout: Duration,
    ) -> Result<ChatGptOAuthCredentials, AiError> {
        let callback = tokio::time::timeout(timeout, self.receive_callback())
            .await
            .map_err(|_| AiError::Timeout {
                provider: AiProviderKind::ChatGptOAuth,
            })??;

        let client = build_http_client(AiProviderKind::ChatGptOAuth)?;
        exchange_authorization_code(
            &client,
            &self.auth_base_url,
            &callback.client_id,
            &callback.code,
            self.code_verifier.expose(),
            &self.redirect_uri,
            &self.resource,
        )
        .await
    }

    async fn receive_callback(&self) -> Result<CallbackGrant, AiError> {
        let (tx, mut rx) = mpsc::channel::<Result<CallbackGrant, AiError>>(4);
        let semaphore = Arc::new(tokio::sync::Semaphore::new(MAX_CONCURRENT_CALLBACK_CONNS));
        let mut active_tasks: Vec<tokio::task::JoinHandle<()>> = Vec::new();

        let result = loop {
            tokio::select! {
                outcome = rx.recv() => {
                    if let Some(res) = outcome {
                        break res;
                    }
                }
                accepted = self.listener.accept() => {
                    let (stream, _) = accepted.map_err(|err| AiError::Transport {
                        provider: AiProviderKind::ChatGptOAuth,
                        detail: format!("OAuth loopback accept failed: {err}"),
                    })?;

                    let Ok(permit) = Arc::clone(&semaphore).try_acquire_owned() else {
                        drop(stream);
                        continue;
                    };

                    let expected_state = self.state.clone();
                    let existing_client_id = self.existing_client_id.clone();
                    let tx_clone = tx.clone();

                    active_tasks.retain(|h| !h.is_finished());
                    active_tasks.push(tokio::spawn(async move {
                        let _permit = permit;
                        if let Some(outcome) = handle_callback_connection(
                            stream,
                            &expected_state,
                            existing_client_id.as_deref(),
                        )
                        .await
                        {
                            let _ = tx_clone.send(outcome).await;
                        }
                    }));
                }
            }
        };

        for handle in active_tasks {
            handle.abort();
        }
        result
    }
}

async fn handle_callback_connection(
    mut stream: tokio::net::TcpStream,
    expected_state: &str,
    existing_client_id: Option<&str>,
) -> Option<Result<CallbackGrant, AiError>> {
    let target =
        match tokio::time::timeout(CALLBACK_CONN_READ_TIMEOUT, read_request_target(&mut stream))
            .await
        {
            Ok(Some(target)) => target,
            Ok(None) => {
                let _ =
                    write_html_response(&mut stream, 400, "Bad Request", "Invalid request.").await;
                return None;
            }
            Err(_) => {
                return None;
            }
        };

    let Ok(parsed) = Url::parse(&format!("http://127.0.0.1{target}")) else {
        let _ = write_html_response(&mut stream, 400, "Bad Request", "Invalid URL.").await;
        return None;
    };

    if parsed.path() != "/callback" {
        let _ = write_html_response(&mut stream, 404, "Not Found", "Not found.").await;
        return None;
    }

    let params: HashMap<String, String> = parsed
        .query_pairs()
        .map(|(k, v)| (k.into_owned(), v.into_owned()))
        .collect();

    let received_state = params.get("state").map(String::as_str).unwrap_or("");
    let state_matches =
        verify_slices_are_equal(received_state.as_bytes(), expected_state.as_bytes()).is_ok();

    if let Some(err_code) = params.get("error") {
        if !state_matches {
            let _ = write_html_response(
                &mut stream,
                400,
                "Bad Request",
                "Missing or invalid sign-in state.",
            )
            .await;
            return None;
        }
        let detail = params
            .get("error_description")
            .cloned()
            .unwrap_or_else(|| err_code.clone());
        let _ = write_html_response(
            &mut stream,
            400,
            "Bad Request",
            "Sign-in failed. You can close this tab and try again in Pigeon.",
        )
        .await;
        return Some(Err(AiError::AuthRequired {
            provider: AiProviderKind::ChatGptOAuth,
            detail,
        }));
    }

    if !state_matches {
        let _ = write_html_response(
            &mut stream,
            400,
            "Bad Request",
            "Sign-in state mismatch. You can close this tab.",
        )
        .await;
        return Some(Err(AiError::AuthRequired {
            provider: AiProviderKind::ChatGptOAuth,
            detail: "OAuth state mismatch".to_owned(),
        }));
    }

    let Some(code) = params.get("code").filter(|c| !c.trim().is_empty()).cloned() else {
        let _ = write_html_response(
            &mut stream,
            400,
            "Bad Request",
            "Missing authorization code.",
        )
        .await;
        return Some(Err(AiError::AuthRequired {
            provider: AiProviderKind::ChatGptOAuth,
            detail: "missing OAuth authorization code".to_owned(),
        }));
    };

    let resolved_client_id = params
        .get("client_id")
        .cloned()
        .or_else(|| existing_client_id.map(str::to_owned));

    let Some(client_id) = resolved_client_id.filter(|id| is_valid_persisted_client_id(id)) else {
        let _ = write_html_response(
            &mut stream,
            400,
            "Bad Request",
            "Missing valid OAuth client identifier.",
        )
        .await;
        return Some(Err(AiError::AuthRequired {
            provider: AiProviderKind::ChatGptOAuth,
            detail: "callback did not provide a persisted oaiapp_ client_id".to_owned(),
        }));
    };

    let _ = write_raw_html_response(&mut stream, 200, "OK", CALLBACK_SUCCESS_HTML).await;

    Some(Ok(CallbackGrant { code, client_id }))
}

struct CallbackGrant {
    code: String,
    client_id: String,
}

pub struct ChatGptOAuthProvider {
    client: Client,
    auth_base_url: String,
    api_base_url: String,
    model: String,
    resource: String,
    credentials: RwLock<ChatGptOAuthCredentials>,
    refresh_lock: Arc<AsyncMutex<()>>,
    credential_persistence: Option<(Arc<dyn CredentialStore>, String)>,
    auth_epoch_guard: Option<(Arc<AtomicU64>, u64)>,
}

impl fmt::Debug for ChatGptOAuthProvider {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ChatGptOAuthProvider")
            .field("auth_base_url", &self.auth_base_url)
            .field("api_base_url", &self.api_base_url)
            .field("model", &self.model)
            .field("credentials", &self.credentials())
            .finish()
    }
}

impl ChatGptOAuthProvider {
    pub fn new(
        auth_base_url: impl Into<String>,
        api_base_url: impl Into<String>,
        model: impl Into<String>,
        credentials: ChatGptOAuthCredentials,
    ) -> Result<Self, AiError> {
        if credentials.access_token.is_empty() {
            return Err(AiError::AuthRequired {
                provider: AiProviderKind::ChatGptOAuth,
                detail: "missing ChatGPT OAuth access token".to_owned(),
            });
        }
        if !is_valid_persisted_client_id(&credentials.client_id) {
            return Err(AiError::AuthRequired {
                provider: AiProviderKind::ChatGptOAuth,
                detail: "ChatGPT OAuth client_id must be a persisted oaiapp_ identifier".to_owned(),
            });
        }
        let auth_base_url =
            normalize_base_url(&auth_base_url.into(), AiProviderKind::ChatGptOAuth)?;
        let api_base_url = normalize_base_url(&api_base_url.into(), AiProviderKind::ChatGptOAuth)?;
        let client = build_http_client(AiProviderKind::ChatGptOAuth)?;
        Ok(Self {
            client,
            auth_base_url,
            api_base_url,
            model: model.into(),
            resource: SIWC_RESOURCE.to_owned(),
            credentials: RwLock::new(credentials),
            refresh_lock: Arc::new(AsyncMutex::new(())),
            credential_persistence: None,
            auth_epoch_guard: None,
        })
    }

    pub fn with_refresh_lock(mut self, lock: Arc<AsyncMutex<()>>) -> Self {
        self.refresh_lock = lock;
        self
    }

    pub fn with_credential_persistence(
        mut self,
        store: Arc<dyn CredentialStore>,
        credential_key: impl Into<String>,
    ) -> Self {
        self.credential_persistence = Some((store, credential_key.into()));
        self
    }

    pub fn with_auth_epoch(mut self, epoch: Arc<AtomicU64>, captured_epoch: u64) -> Self {
        self.auth_epoch_guard = Some((epoch, captured_epoch));
        self
    }

    fn auth_epoch_is_current(&self) -> bool {
        let provider_epoch_ok = self
            .auth_epoch_guard
            .as_ref()
            .is_none_or(|(epoch, expected)| epoch.load(Ordering::Acquire) == *expected);
        let store_epoch_ok = self
            .credential_persistence
            .as_ref()
            .is_none_or(|(store, _)| store.is_epoch_current());
        provider_epoch_ok && store_epoch_ok
    }

    pub fn credentials(&self) -> ChatGptOAuthCredentials {
        self.credentials
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    pub async fn refresh_tokens(&self) -> Result<ChatGptOAuthCredentials, AiError> {
        if !self.auth_epoch_is_current() {
            return Err(AiError::Cancelled);
        }
        let initial_access = self.credentials().access_token;
        let _guard = self.refresh_lock.lock().await;
        if !self.auth_epoch_is_current() {
            return Err(AiError::Cancelled);
        }

        let current = self.credentials();
        if current.access_token != initial_access {
            return Ok(current);
        }

        if let Some((store, key)) = &self.credential_persistence
            && let Ok(Some(raw)) = store.resolve(key).await
            && let Ok(stored) = ChatGptOAuthCredentials::from_secret_json(&raw)
            && stored.access_token != initial_access
        {
            let mut writer = self
                .credentials
                .write()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            *writer = stored.clone();
            return Ok(stored);
        }

        let refresh_token =
            current
                .refresh_token
                .as_ref()
                .ok_or_else(|| AiError::AuthRequired {
                    provider: AiProviderKind::ChatGptOAuth,
                    detail: "missing refresh token for ChatGPT OAuth".to_owned(),
                })?;

        let form_body = url::form_urlencoded::Serializer::new(String::new())
            .append_pair("grant_type", "refresh_token")
            .append_pair("client_id", &current.client_id)
            .append_pair("refresh_token", refresh_token.expose())
            .append_pair("resource", &self.resource)
            .finish();

        let response = self
            .client
            .post(format!("{}/api/accounts/oauth/token", self.auth_base_url))
            .header("content-type", "application/x-www-form-urlencoded")
            .timeout(request_timeout(Some(20_000)))
            .body(form_body)
            .send()
            .await
            .map_err(|err| map_reqwest_error(AiProviderKind::ChatGptOAuth, err))?;

        if !response.status().is_success() {
            return Err(map_http_error(AiProviderKind::ChatGptOAuth, response).await);
        }

        let token_resp: OAuthTokenResponse = response
            .json()
            .await
            .map_err(|err| map_reqwest_error(AiProviderKind::ChatGptOAuth, err))?;

        let next_client_id = token_resp
            .client_id
            .filter(|id| is_valid_persisted_client_id(id))
            .unwrap_or(current.client_id);
        let next_refresh = token_resp
            .refresh_token
            .filter(|s| !s.trim().is_empty())
            .map(SecretString::new)
            .or(current.refresh_token);
        let next_email = token_resp
            .id_token
            .as_deref()
            .and_then(extract_email_from_id_token)
            .or(current.account_email);
        let next_creds = ChatGptOAuthCredentials {
            access_token: SecretString::new(token_resp.access_token),
            refresh_token: next_refresh,
            client_id: next_client_id,
            expires_at: token_resp
                .expires_in
                .map(|secs| Utc::now() + chrono::Duration::seconds(secs.min(86_400 * 365) as i64)),
            account_email: next_email,
        };

        if !self.auth_epoch_is_current() {
            return Err(AiError::Cancelled);
        }

        if let Some((store, key)) = &self.credential_persistence {
            let encoded = next_creds.to_secret_json()?;
            store.store(key, encoded).await?;
        }

        {
            let mut writer = self
                .credentials
                .write()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            *writer = next_creds.clone();
        }

        Ok(next_creds)
    }

    fn responses_url(&self) -> String {
        format!("{}/responses", self.api_base_url)
    }

    fn models_url(&self) -> String {
        format!("{}/models", self.api_base_url)
    }

    async fn valid_access_token(&self) -> Result<SecretString, AiError> {
        let current = self.credentials();
        let near_expiry = current
            .expires_at
            .is_some_and(|exp| exp <= Utc::now() + chrono::Duration::seconds(60));
        if near_expiry && current.refresh_token.is_some() {
            let refreshed = self.refresh_tokens().await?;
            return Ok(refreshed.access_token);
        }
        Ok(current.access_token)
    }

    fn build_request_payload(&self, request: &AiRequest) -> serde_json::Value {
        let mut system_parts = Vec::new();
        if let Some(sys) = &request.system_prompt
            && !sys.trim().is_empty()
        {
            system_parts.push(sys.as_str());
        }

        let mut input = Vec::with_capacity(request.messages.len());
        for msg in &request.messages {
            match msg.role {
                AiRole::System => {
                    if !msg.content.trim().is_empty() {
                        system_parts.push(msg.content.as_str());
                    }
                }
                AiRole::User => input.push(json!({
                    "role": "user",
                    "content": msg.content,
                })),
                AiRole::Assistant => input.push(json!({
                    "role": "assistant",
                    "content": msg.content,
                })),
            }
        }

        let mut body = json!({
            "model": self.model,
            "input": input,
            "store": false,
            "stream": true,
        });

        if !system_parts.is_empty() {
            body["instructions"] = json!(system_parts.join("\n\n"));
        }
        if let Some(schema) = &request.response_schema {
            body["text"] = json!({
                "format": {
                    "type": "json_schema",
                    "name": schema.name,
                    "strict": schema.strict,
                    "schema": schema.schema,
                }
            });
        }

        body
    }

    fn build_tool_turn_payload(&self, request: &ProviderToolTurnRequest) -> serde_json::Value {
        let mut input = Vec::new();
        for (idx, msg) in request.messages.iter().enumerate() {
            match msg {
                ChatTranscriptMessage::User { content } => {
                    let images = request.images_for_message(idx);
                    if images.is_empty() {
                        input.push(json!({
                            "role": "user",
                            "content": content,
                        }));
                    } else {
                        let mut parts = Vec::with_capacity(images.len() + 1);
                        if !content.is_empty() {
                            parts.push(json!({
                                "type": "input_text",
                                "text": content,
                            }));
                        }
                        for img in images {
                            parts.push(json!({
                                "type": "input_image",
                                "image_url": img.data_url(),
                            }));
                        }
                        input.push(json!({
                            "role": "user",
                            "content": parts,
                        }));
                    }
                }
                ChatTranscriptMessage::Assistant { text, tool_calls } => {
                    if !text.is_empty() {
                        input.push(json!({
                            "role": "assistant",
                            "content": text,
                        }));
                    }
                    for call in tool_calls {
                        let arguments = serde_json::to_string(&call.arguments)
                            .unwrap_or_else(|_| "{}".to_owned());
                        input.push(json!({
                            "type": "function_call",
                            "call_id": call.call_id,
                            "name": call.name,
                            "arguments": arguments,
                        }));
                    }
                }
                ChatTranscriptMessage::ToolResult(result) => {
                    let output =
                        serde_json::to_string(&result.content).unwrap_or_else(|_| "{}".to_owned());
                    input.push(json!({
                        "type": "function_call_output",
                        "call_id": result.call_id,
                        "output": output,
                    }));
                }
            }
        }

        let tools: Vec<serde_json::Value> = request
            .tools
            .iter()
            .map(|tool| {
                json!({
                    "type": "function",
                    "name": tool.name,
                    "description": tool.description,
                    "parameters": tool.parameters,
                })
            })
            .collect();

        let mut body = json!({
            "model": self.model,
            "input": input,
            "tools": tools,
            "store": false,
            "stream": true,
        });

        if let Some(sys) = &request.system_prompt
            && !sys.trim().is_empty()
        {
            body["instructions"] = json!(sys);
        }

        body
    }

    async fn send_responses_request(
        &self,
        payload: &serde_json::Value,
        timeout_ms: Option<u64>,
    ) -> Result<reqwest::Response, AiError> {
        if self.model.trim().is_empty() {
            return Err(AiError::InvalidRequest(
                "ChatGPT OAuth model must not be empty".to_owned(),
            ));
        }
        let token = self.valid_access_token().await?;
        let mut response = self
            .client
            .post(self.responses_url())
            .bearer_auth(token.expose())
            .header("accept", "text/event-stream")
            .timeout(request_timeout(timeout_ms))
            .json(payload)
            .send()
            .await
            .map_err(|err| map_reqwest_error(AiProviderKind::ChatGptOAuth, err))?;

        if response.status().as_u16() == 401 && self.credentials().refresh_token.is_some() {
            let rotated = self.refresh_tokens().await?;
            response = self
                .client
                .post(self.responses_url())
                .bearer_auth(rotated.access_token.expose())
                .header("accept", "text/event-stream")
                .timeout(request_timeout(timeout_ms))
                .json(payload)
                .send()
                .await
                .map_err(|err| map_reqwest_error(AiProviderKind::ChatGptOAuth, err))?;
        }

        if !response.status().is_success() {
            return Err(map_http_error(AiProviderKind::ChatGptOAuth, response).await);
        }

        Ok(response)
    }
}

#[async_trait]
impl AiProvider for ChatGptOAuthProvider {
    fn kind(&self) -> AiProviderKind {
        AiProviderKind::ChatGptOAuth
    }

    async fn complete(&self, request: &AiRequest) -> Result<AiResponse, AiError> {
        let payload = self.build_request_payload(request);
        let response = self
            .send_responses_request(&payload, request.timeout_ms)
            .await?;
        let collected = collect_responses_sse(response, &self.model).await?;
        Ok(AiResponse {
            text: collected.text,
            model: collected.model,
            usage: collected.usage,
            finish_reason: collected.finish_reason,
        })
    }

    async fn stream(&self, request: &AiRequest) -> Result<AiStream, AiError> {
        let payload = self.build_request_payload(request);
        let response = self
            .send_responses_request(&payload, request.timeout_ms)
            .await?;

        let (tx, rx) = mpsc::channel(32);
        let default_model = self.model.clone();
        let producer = tokio::spawn(async move {
            let mut bytes_stream = response.bytes_stream();
            let mut parser = SseParser::default();
            let mut accumulated = String::new();
            let mut model = default_model;
            let mut usage = TokenUsage::default();
            let mut finish_reason = None;
            let mut saw_completed = false;

            while let Some(chunk_res) = bytes_stream.next().await {
                let bytes = match chunk_res {
                    Ok(b) => b,
                    Err(err) => {
                        let _ = tx
                            .send(AiStreamEvent::Error(map_reqwest_error(
                                AiProviderKind::ChatGptOAuth,
                                err,
                            )))
                            .await;
                        return;
                    }
                };
                for ev in parser.push(&bytes) {
                    if ev.data.trim() == "[DONE]" {
                        break;
                    }
                    if handle_responses_sse_event(
                        ev.event.as_deref(),
                        &ev.data,
                        &mut accumulated,
                        &mut model,
                        &mut usage,
                        &mut finish_reason,
                        &mut saw_completed,
                        &tx,
                    )
                    .await
                    {
                        return;
                    }
                }
            }

            if let Some(ev) = parser.finish()
                && ev.data.trim() != "[DONE]"
                && handle_responses_sse_event(
                    ev.event.as_deref(),
                    &ev.data,
                    &mut accumulated,
                    &mut model,
                    &mut usage,
                    &mut finish_reason,
                    &mut saw_completed,
                    &tx,
                )
                .await
            {
                return;
            }

            if !saw_completed {
                let _ = tx
                    .send(AiStreamEvent::Error(AiError::Transport {
                        provider: AiProviderKind::ChatGptOAuth,
                        detail: "ChatGPT Responses SSE stream ended before response.completed"
                            .to_owned(),
                    }))
                    .await;
                return;
            }

            let _ = tx
                .send(AiStreamEvent::Done(AiResponse {
                    text: accumulated,
                    model,
                    usage,
                    finish_reason,
                }))
                .await;
        });

        Ok(AiStream::from_channel(rx, Some(producer)))
    }

    async fn probe(&self) -> Result<ProviderAvailability, AiError> {
        let token = self.valid_access_token().await?;
        let response = self
            .client
            .get(self.models_url())
            .bearer_auth(token.expose())
            .timeout(request_timeout(Some(10_000)))
            .send()
            .await;

        match response {
            Ok(resp) if resp.status().is_success() => Ok(ProviderAvailability {
                available: true,
                authenticated: true,
                detail: None,
            }),
            Ok(resp) if matches!(resp.status().as_u16(), 401 | 403) => Ok(ProviderAvailability {
                available: true,
                authenticated: false,
                detail: Some("ChatGPT OAuth session expired or rejected".to_owned()),
            }),
            Ok(resp) => Ok(ProviderAvailability {
                available: false,
                authenticated: false,
                detail: Some(format!("HTTP {}", resp.status().as_u16())),
            }),
            Err(err) => Ok(ProviderAvailability {
                available: false,
                authenticated: false,
                detail: Some(err.without_url().to_string()),
            }),
        }
    }

    async fn list_models(&self) -> Result<Vec<AiModelInfo>, AiError> {
        let token = self.valid_access_token().await?;
        let mut response = self
            .client
            .get(self.models_url())
            .bearer_auth(token.expose())
            .timeout(request_timeout(Some(15_000)))
            .send()
            .await
            .map_err(|err| map_reqwest_error(AiProviderKind::ChatGptOAuth, err))?;

        if response.status().as_u16() == 401 && self.credentials().refresh_token.is_some() {
            let rotated = self.refresh_tokens().await?;
            response = self
                .client
                .get(self.models_url())
                .bearer_auth(rotated.access_token.expose())
                .timeout(request_timeout(Some(15_000)))
                .send()
                .await
                .map_err(|err| map_reqwest_error(AiProviderKind::ChatGptOAuth, err))?;
        }

        if !response.status().is_success() {
            return Err(map_http_error(AiProviderKind::ChatGptOAuth, response).await);
        }

        let parsed: ModelsListResponse = response
            .json()
            .await
            .map_err(|err| map_reqwest_error(AiProviderKind::ChatGptOAuth, err))?;

        let mut models = Vec::new();
        for entry in parsed.data {
            let id = entry.id.trim();
            if id.is_empty()
                || !is_model_visible(entry.visibility.as_deref())
                || !is_responses_capable_model(id)
                || models
                    .iter()
                    .any(|existing: &AiModelInfo| existing.id == id)
            {
                continue;
            }
            models.push(AiModelInfo {
                id: id.to_owned(),
                display_name: entry.display_name,
                owned_by: entry.owned_by,
            });
        }
        Ok(models)
    }

    async fn complete_tool_turn(
        &self,
        request: &ProviderToolTurnRequest,
    ) -> Result<ProviderToolTurnResponse, AiError> {
        let prepared =
            prepare_request_images_for_provider(AiProviderKind::ChatGptOAuth, request).await?;
        let payload = self.build_tool_turn_payload(prepared.as_ref());
        let response = self
            .send_responses_request(&payload, request.timeout_ms)
            .await?;
        let collected = collect_responses_sse(response, &self.model).await?;
        Ok(ProviderToolTurnResponse {
            text: collected.text,
            tool_calls: collected.tool_calls,
            model: collected.model,
            usage: collected.usage,
            finish_reason: collected.finish_reason,
        })
    }
}

async fn exchange_authorization_code(
    client: &Client,
    auth_base_url: &str,
    client_id: &str,
    code: &str,
    code_verifier: &str,
    redirect_uri: &str,
    resource: &str,
) -> Result<ChatGptOAuthCredentials, AiError> {
    let form_body = url::form_urlencoded::Serializer::new(String::new())
        .append_pair("grant_type", "authorization_code")
        .append_pair("client_id", client_id)
        .append_pair("code", code)
        .append_pair("code_verifier", code_verifier)
        .append_pair("redirect_uri", redirect_uri)
        .append_pair("resource", resource)
        .finish();

    let response = client
        .post(format!("{auth_base_url}/api/accounts/oauth/token"))
        .header("content-type", "application/x-www-form-urlencoded")
        .timeout(request_timeout(Some(20_000)))
        .body(form_body)
        .send()
        .await
        .map_err(|err| map_reqwest_error(AiProviderKind::ChatGptOAuth, err))?;

    if !response.status().is_success() {
        return Err(map_http_error(AiProviderKind::ChatGptOAuth, response).await);
    }

    let token_resp: OAuthTokenResponse = response
        .json()
        .await
        .map_err(|err| map_reqwest_error(AiProviderKind::ChatGptOAuth, err))?;

    let persisted_client_id = token_resp
        .client_id
        .filter(|id| is_valid_persisted_client_id(id))
        .unwrap_or_else(|| client_id.to_owned());

    if !is_valid_persisted_client_id(&persisted_client_id) {
        return Err(AiError::AuthRequired {
            provider: AiProviderKind::ChatGptOAuth,
            detail: "token exchange did not produce a valid oaiapp_ client_id".to_owned(),
        });
    }

    Ok(ChatGptOAuthCredentials {
        access_token: SecretString::new(token_resp.access_token),
        refresh_token: token_resp
            .refresh_token
            .filter(|s| !s.trim().is_empty())
            .map(SecretString::new),
        client_id: persisted_client_id,
        expires_at: token_resp
            .expires_in
            .map(|secs| Utc::now() + chrono::Duration::seconds(secs.min(86_400 * 365) as i64)),
        account_email: token_resp
            .id_token
            .as_deref()
            .and_then(extract_email_from_id_token),
    })
}

fn extract_email_from_id_token(id_token: &str) -> Option<String> {
    let payload_segment = id_token.split('.').nth(1)?;
    let decoded = URL_SAFE_NO_PAD.decode(payload_segment).ok()?;
    let claims: serde_json::Value = serde_json::from_slice(&decoded).ok()?;
    claims
        .get("email")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

#[allow(clippy::too_many_arguments)]
async fn handle_responses_sse_event(
    event_name: Option<&str>,
    data: &str,
    accumulated: &mut String,
    model: &mut String,
    usage: &mut TokenUsage,
    finish_reason: &mut Option<String>,
    saw_completed: &mut bool,
    tx: &mpsc::Sender<AiStreamEvent>,
) -> bool {
    let Ok(val) = serde_json::from_str::<serde_json::Value>(data) else {
        return false;
    };
    let event_type = val.get("type").and_then(|v| v.as_str()).or(event_name);

    match event_type {
        Some("response.output_text.delta") | Some("response.function_call_arguments.delta") => {
            if let Some(delta) = val.get("delta").and_then(|v| v.as_str())
                && !delta.is_empty()
            {
                accumulated.push_str(delta);
                if tx
                    .send(AiStreamEvent::Delta(delta.to_owned()))
                    .await
                    .is_err()
                {
                    return true;
                }
            }
        }
        Some("response.completed") => {
            *saw_completed = true;
            if let Some(resp) = val.get("response") {
                if let Some(m) = resp.get("model").and_then(|v| v.as_str()) {
                    *model = m.to_owned();
                }
                if let Some(status) = resp.get("status").and_then(|v| v.as_str()) {
                    *finish_reason = Some(status.to_owned());
                }
                if let Some(u) = resp.get("usage") {
                    if let Some(inp) = u.get("input_tokens").and_then(|v| v.as_u64()) {
                        usage.input_tokens = Some(inp);
                    }
                    if let Some(out) = u.get("output_tokens").and_then(|v| v.as_u64()) {
                        usage.output_tokens = Some(out);
                    }
                }
            }
        }
        Some("response.incomplete") => {
            let _ = tx
                .send(AiStreamEvent::Error(AiError::Transport {
                    provider: AiProviderKind::ChatGptOAuth,
                    detail: "ChatGPT Responses stream ended with response.incomplete".to_owned(),
                }))
                .await;
            return true;
        }
        Some("response.failed") | Some("error") => {
            let detail = extract_sse_error_detail(&val);
            let _ = tx
                .send(AiStreamEvent::Error(AiError::ProviderHttp {
                    provider: AiProviderKind::ChatGptOAuth,
                    status: 500,
                    detail,
                }))
                .await;
            return true;
        }
        _ => {}
    }
    false
}

struct CollectedResponsesStream {
    text: String,
    tool_calls: Vec<ToolCallRequest>,
    model: String,
    usage: TokenUsage,
    finish_reason: Option<String>,
}

#[derive(Default)]
struct PartialFunctionCall {
    output_index: Option<usize>,
    item_id: Option<String>,
    call_id: Option<String>,
    name: Option<String>,
    arguments: String,
}

#[derive(Default)]
struct ResponsesStreamAccumulator {
    accumulated_text: String,
    partial_calls: Vec<PartialFunctionCall>,
    completed: Option<ResponsesApiResponse>,
    saw_completed: bool,
    model: String,
    usage: TokenUsage,
    finish_reason: Option<String>,
}

impl ResponsesStreamAccumulator {
    fn new(default_model: &str) -> Self {
        Self {
            model: default_model.to_owned(),
            ..Self::default()
        }
    }

    fn apply_event(&mut self, event_name: Option<&str>, data: &str) -> Result<(), AiError> {
        if data.trim() == "[DONE]" {
            return Ok(());
        }
        let Ok(val) = serde_json::from_str::<serde_json::Value>(data) else {
            return Ok(());
        };
        let event_type = val.get("type").and_then(|v| v.as_str()).or(event_name);

        match event_type {
            Some("response.output_text.delta") => {
                if let Some(delta) = val.get("delta").and_then(|v| v.as_str()) {
                    self.accumulated_text.push_str(delta);
                }
            }
            Some("response.output_text.done") => {
                if self.accumulated_text.is_empty()
                    && let Some(text) = val.get("text").and_then(|v| v.as_str())
                {
                    self.accumulated_text.push_str(text);
                }
            }
            Some("response.output_item.added") | Some("response.output_item.done") => {
                if let Some(item) = val.get("item")
                    && item.get("type").and_then(|v| v.as_str()) == Some("function_call")
                {
                    let output_index = val
                        .get("output_index")
                        .and_then(|v| v.as_u64())
                        .and_then(|v| usize::try_from(v).ok());
                    let item_id = item.get("id").and_then(|v| v.as_str());
                    let call_id = item.get("call_id").and_then(|v| v.as_str());
                    let entry = self.entry_for_call(output_index, item_id, call_id);
                    if let Some(name) = item.get("name").and_then(|v| v.as_str()) {
                        entry.name = Some(name.to_owned());
                    }
                    if let Some(args) = item.get("arguments").and_then(|v| v.as_str())
                        && !args.is_empty()
                    {
                        entry.arguments = args.to_owned();
                    }
                }
            }
            Some("response.function_call_arguments.delta") => {
                if let Some(delta) = val.get("delta").and_then(|v| v.as_str()) {
                    let output_index = val
                        .get("output_index")
                        .and_then(|v| v.as_u64())
                        .and_then(|v| usize::try_from(v).ok());
                    let item_id = val.get("item_id").and_then(|v| v.as_str());
                    let call_id = val.get("call_id").and_then(|v| v.as_str());
                    let entry = self.entry_for_call(output_index, item_id, call_id);
                    entry.arguments.push_str(delta);
                }
            }
            Some("response.function_call_arguments.done") => {
                let output_index = val
                    .get("output_index")
                    .and_then(|v| v.as_u64())
                    .and_then(|v| usize::try_from(v).ok());
                let item_id = val.get("item_id").and_then(|v| v.as_str());
                let call_id = val.get("call_id").and_then(|v| v.as_str());
                let entry = self.entry_for_call(output_index, item_id, call_id);
                if let Some(name) = val.get("name").and_then(|v| v.as_str()) {
                    entry.name = Some(name.to_owned());
                }
                if let Some(args) = val.get("arguments").and_then(|v| v.as_str())
                    && !args.is_empty()
                {
                    entry.arguments = args.to_owned();
                }
            }
            Some("response.completed") => {
                self.saw_completed = true;
                if let Some(resp) = val.get("response") {
                    if let Some(m) = resp.get("model").and_then(|v| v.as_str()) {
                        self.model = m.to_owned();
                    }
                    if let Some(status) = resp.get("status").and_then(|v| v.as_str()) {
                        self.finish_reason = Some(status.to_owned());
                    }
                    if let Some(u) = resp.get("usage") {
                        if let Some(inp) = u.get("input_tokens").and_then(|v| v.as_u64()) {
                            self.usage.input_tokens = Some(inp);
                        }
                        if let Some(out) = u.get("output_tokens").and_then(|v| v.as_u64()) {
                            self.usage.output_tokens = Some(out);
                        }
                    }
                    if let Ok(parsed) = serde_json::from_value::<ResponsesApiResponse>(resp.clone())
                    {
                        self.completed = Some(parsed);
                    }
                }
            }
            Some("response.incomplete") => {
                return Err(AiError::Transport {
                    provider: AiProviderKind::ChatGptOAuth,
                    detail: "ChatGPT Responses stream ended with response.incomplete".to_owned(),
                });
            }
            Some("response.failed") | Some("error") => {
                return Err(AiError::ProviderHttp {
                    provider: AiProviderKind::ChatGptOAuth,
                    status: 500,
                    detail: extract_sse_error_detail(&val),
                });
            }
            _ => {}
        }
        Ok(())
    }

    fn entry_for_call(
        &mut self,
        output_index: Option<usize>,
        item_id: Option<&str>,
        call_id: Option<&str>,
    ) -> &mut PartialFunctionCall {
        if let Some(pos) = self.partial_calls.iter().position(|existing| {
            (output_index.is_some() && existing.output_index == output_index)
                || (item_id.is_some() && existing.item_id.as_deref() == item_id)
                || (call_id.is_some() && existing.call_id.as_deref() == call_id)
        }) {
            let entry = &mut self.partial_calls[pos];
            if entry.output_index.is_none() {
                entry.output_index = output_index;
            }
            if entry.item_id.is_none() {
                entry.item_id = item_id.map(str::to_owned);
            }
            if entry.call_id.is_none() {
                entry.call_id = call_id.map(str::to_owned);
            }
            return entry;
        }

        if output_index.is_none()
            && item_id.is_none()
            && call_id.is_none()
            && self.partial_calls.len() == 1
        {
            return &mut self.partial_calls[0];
        }

        self.partial_calls.push(PartialFunctionCall {
            output_index,
            item_id: item_id.map(str::to_owned),
            call_id: call_id.map(str::to_owned),
            name: None,
            arguments: String::new(),
        });
        let last = self.partial_calls.len() - 1;
        &mut self.partial_calls[last]
    }

    fn finish(mut self) -> Result<CollectedResponsesStream, AiError> {
        if !self.saw_completed {
            return Err(AiError::Transport {
                provider: AiProviderKind::ChatGptOAuth,
                detail: "ChatGPT Responses SSE stream ended before response.completed".to_owned(),
            });
        }

        let (completed_text, completed_calls) = match self.completed.as_ref() {
            Some(resp) => extract_responses_output(resp)?,
            None => (String::new(), Vec::new()),
        };

        let text = if !self.accumulated_text.is_empty() {
            self.accumulated_text
        } else {
            completed_text
        };

        let tool_calls = if !completed_calls.is_empty() {
            completed_calls
        } else {
            self.partial_calls
                .sort_by_key(|c| c.output_index.unwrap_or(usize::MAX));
            let mut calls = Vec::new();
            for (idx, call) in self.partial_calls.into_iter().enumerate() {
                let Some(name) = call.name else {
                    continue;
                };
                let call_id = call
                    .call_id
                    .or(call.item_id)
                    .unwrap_or_else(|| format!("call_{idx}"));
                let arguments = serde_json::from_str::<serde_json::Value>(&call.arguments)
                    .map_err(|err| AiError::StructuredOutputInvalid {
                        detail: format!("invalid JSON arguments for tool call '{name}': {err}"),
                        raw_output: call.arguments,
                    })?;
                calls.push(ToolCallRequest {
                    call_id,
                    name,
                    arguments,
                    thought_signature: None,
                });
            }
            calls
        };

        Ok(CollectedResponsesStream {
            text,
            tool_calls,
            model: self.model,
            usage: self.usage,
            finish_reason: self.finish_reason,
        })
    }
}

async fn collect_responses_sse(
    response: reqwest::Response,
    default_model: &str,
) -> Result<CollectedResponsesStream, AiError> {
    let mut bytes_stream = response.bytes_stream();
    let mut parser = SseParser::default();
    let mut accumulator = ResponsesStreamAccumulator::new(default_model);

    while let Some(chunk_res) = bytes_stream.next().await {
        let bytes =
            chunk_res.map_err(|err| map_reqwest_error(AiProviderKind::ChatGptOAuth, err))?;
        for ev in parser.push(&bytes) {
            accumulator.apply_event(ev.event.as_deref(), &ev.data)?;
        }
    }

    if let Some(ev) = parser.finish() {
        accumulator.apply_event(ev.event.as_deref(), &ev.data)?;
    }

    accumulator.finish()
}

fn extract_sse_error_detail(val: &serde_json::Value) -> String {
    val.pointer("/response/error/message")
        .or_else(|| val.pointer("/error/message"))
        .or_else(|| val.get("message"))
        .and_then(|v| v.as_str())
        .unwrap_or("ChatGPT Responses stream error")
        .to_owned()
}

fn extract_responses_output(
    parsed: &ResponsesApiResponse,
) -> Result<(String, Vec<ToolCallRequest>), AiError> {
    let mut text = String::new();
    let mut tool_calls = Vec::new();

    for (idx, item) in parsed.output.iter().enumerate() {
        match item.item_type.as_deref() {
            Some("message") => {
                for content in &item.content {
                    if matches!(
                        content.content_type.as_deref(),
                        Some("output_text") | Some("text")
                    ) && let Some(t) = &content.text
                    {
                        text.push_str(t);
                    }
                }
            }
            Some("function_call") => {
                if let Some(name) = &item.name {
                    let call_id = item
                        .call_id
                        .clone()
                        .or_else(|| item.id.clone())
                        .unwrap_or_else(|| format!("call_{idx}"));
                    let arguments = match item.arguments.as_deref() {
                        None => json!({}),
                        Some(raw) => {
                            serde_json::from_str::<serde_json::Value>(raw).map_err(|err| {
                                AiError::StructuredOutputInvalid {
                                    detail: format!(
                                        "invalid JSON arguments for tool call '{name}': {err}"
                                    ),
                                    raw_output: raw.to_owned(),
                                }
                            })?
                        }
                    };
                    tool_calls.push(ToolCallRequest {
                        call_id,
                        name: name.clone(),
                        arguments,
                        thought_signature: None,
                    });
                }
            }
            _ => {}
        }
    }

    if text.is_empty()
        && let Some(fallback) = &parsed.output_text
    {
        text.push_str(fallback);
    }

    Ok((text, tool_calls))
}

fn is_valid_persisted_client_id(client_id: &str) -> bool {
    let trimmed = client_id.trim();
    trimmed != SIWC_DYNAMIC_CLIENT_ID
        && trimmed.starts_with("oaiapp_")
        && trimmed.len() > "oaiapp_".len()
}

fn is_model_visible(visibility: Option<&str>) -> bool {
    match visibility {
        None => true,
        Some(v) => !matches!(
            v.trim().to_ascii_lowercase().as_str(),
            "hide" | "hidden" | "none" | "private"
        ),
    }
}

fn is_responses_capable_model(id: &str) -> bool {
    let lower = id.to_ascii_lowercase();
    let non_chat_prefixes = [
        "text-embedding-",
        "embedding-",
        "whisper-",
        "tts-",
        "dall-e-",
        "gpt-image-",
        "chatgpt-image-",
        "omni-moderation-",
        "text-moderation-",
        "sora-",
        "babbage-",
        "davinci-",
    ];
    if non_chat_prefixes
        .iter()
        .any(|prefix| lower.starts_with(prefix))
    {
        return false;
    }
    let non_chat_markers = ["-transcribe", "-tts", "-realtime", "-audio", "-diarize"];
    !non_chat_markers.iter().any(|marker| lower.contains(marker))
}

fn generate_random_urlsafe(byte_len: usize) -> Result<String, AiError> {
    let mut bytes = vec![0u8; byte_len];
    lc_rand::fill(&mut bytes).map_err(|_| AiError::Transport {
        provider: AiProviderKind::ChatGptOAuth,
        detail: "failed to generate cryptographic random bytes".to_owned(),
    })?;
    Ok(URL_SAFE_NO_PAD.encode(bytes))
}

fn pkce_s256(verifier: &str) -> String {
    let digest = Sha256::digest(verifier.as_bytes());
    URL_SAFE_NO_PAD.encode(digest)
}

async fn read_request_target(stream: &mut tokio::net::TcpStream) -> Option<String> {
    let mut buf = Vec::with_capacity(1024);
    let mut chunk = [0u8; 512];
    loop {
        let n = stream.read(&mut chunk).await.ok()?;
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&chunk[..n]);
        if buf.windows(4).any(|w| w == b"\r\n\r\n") || buf.len() >= MAX_CALLBACK_HEAD_BYTES {
            break;
        }
    }
    let head = String::from_utf8_lossy(&buf);
    let first_line = head.lines().next()?;
    let mut parts = first_line.split_whitespace();
    let method = parts.next()?;
    if !method.eq_ignore_ascii_case("GET") {
        return None;
    }
    parts.next().map(str::to_owned)
}

async fn write_html_response(
    stream: &mut tokio::net::TcpStream,
    status: u16,
    reason: &str,
    message: &str,
) -> std::io::Result<()> {
    let html = format!("<!doctype html><html><body><p>{message}</p></body></html>");
    write_raw_html_response(stream, status, reason, &html).await
}

async fn write_raw_html_response(
    stream: &mut tokio::net::TcpStream,
    status: u16,
    reason: &str,
    html: &str,
) -> std::io::Result<()> {
    let response = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{html}",
        html.len()
    );
    stream.write_all(response.as_bytes()).await?;
    stream.shutdown().await
}

#[derive(Deserialize)]
struct OAuthTokenResponse {
    access_token: String,
    #[serde(default)]
    refresh_token: Option<String>,
    #[serde(default)]
    expires_in: Option<u64>,
    #[serde(default)]
    client_id: Option<String>,
    #[serde(default)]
    id_token: Option<String>,
}

#[derive(Deserialize)]
struct ModelsListResponse {
    #[serde(default)]
    data: Vec<ModelListEntry>,
}

#[derive(Deserialize)]
struct ModelListEntry {
    id: String,
    #[serde(default)]
    display_name: Option<String>,
    #[serde(default)]
    owned_by: Option<String>,
    #[serde(default)]
    visibility: Option<String>,
}

#[derive(Deserialize)]
struct ResponsesApiResponse {
    output_text: Option<String>,
    #[serde(default)]
    output: Vec<ResponsesOutputItem>,
}

#[derive(Deserialize)]
struct ResponsesOutputItem {
    #[serde(rename = "type")]
    item_type: Option<String>,
    id: Option<String>,
    call_id: Option<String>,
    name: Option<String>,
    arguments: Option<String>,
    #[serde(default)]
    content: Vec<ResponsesContentItem>,
}

#[derive(Deserialize)]
struct ResponsesContentItem {
    #[serde(rename = "type")]
    content_type: Option<String>,
    text: Option<String>,
}
