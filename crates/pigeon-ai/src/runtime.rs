use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock};

use async_trait::async_trait;
use serde::de::DeserializeOwned;
use tokio::sync::{Mutex as AsyncMutex, mpsc};

use crate::chat::{AiChatSession, ChatTurnEvent, ChatTurnOutcome, run_chat_turn_with_provider};
use crate::error::AiError;
use crate::json_extract::parse_structured_json;
use crate::provider::AiProvider;
use crate::provider::agy_cli::{AgyCliProvider, AgyModelCatalog};
use crate::provider::anthropic::AnthropicProvider;
use crate::provider::chatgpt_oauth::{ChatGptOAuthCredentials, ChatGptOAuthProvider};
use crate::provider::claude_cli::ClaudeAgentCliProvider;
use crate::provider::gemini::GeminiProvider;
use crate::provider::openai::OpenAiCompatibleProvider;
use crate::secret::SecretString;
use crate::settings::{
    AiCapability, AiOutputLanguage, AiProviderConfig, AiProviderKind, AiSettings,
};
use crate::tools::PigeonToolExecutor;
use crate::types::{
    AiModelInfo, AiRequest, AiResponse, AiStream, ChatImageAttachment, ProviderAvailability,
    StructuredAiResponse,
};

#[async_trait]
pub trait CredentialStore: Send + Sync {
    async fn resolve(&self, key: &str) -> Result<Option<SecretString>, AiError>;

    async fn store(&self, _key: &str, _secret: SecretString) -> Result<(), AiError> {
        Ok(())
    }

    async fn delete(&self, _key: &str) -> Result<(), AiError> {
        Ok(())
    }

    fn scoped_for_request(&self) -> Option<Arc<dyn CredentialStore>> {
        None
    }

    fn is_epoch_current(&self) -> bool {
        true
    }
}

#[derive(Default)]
pub struct NoCredentials;

#[async_trait]
impl CredentialStore for NoCredentials {
    async fn resolve(&self, _key: &str) -> Result<Option<SecretString>, AiError> {
        Ok(None)
    }
}

#[derive(Default, Clone)]
pub struct StaticCredentialStore {
    entries: HashMap<String, SecretString>,
}

impl StaticCredentialStore {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_credential(
        mut self,
        key: impl Into<String>,
        secret: impl Into<SecretString>,
    ) -> Self {
        self.entries.insert(key.into(), secret.into());
        self
    }
}

#[async_trait]
impl CredentialStore for StaticCredentialStore {
    async fn resolve(&self, key: &str) -> Result<Option<SecretString>, AiError> {
        Ok(self.entries.get(key).cloned())
    }
}

pub trait ProviderFactory: Send + Sync {
    fn build(
        &self,
        config: &AiProviderConfig,
        api_key: Option<SecretString>,
    ) -> Result<Arc<dyn AiProvider>, AiError>;

    fn build_with_store(
        &self,
        config: &AiProviderConfig,
        api_key: Option<SecretString>,
        _credentials: &Arc<dyn CredentialStore>,
    ) -> Result<Arc<dyn AiProvider>, AiError> {
        self.build(config, api_key)
    }
}

#[derive(Clone, Debug)]
pub struct DefaultProviderFactory {
    harness_root: Option<PathBuf>,
    chatgpt_refresh_lock: Arc<AsyncMutex<()>>,
    agy_catalog: AgyModelCatalog,
}

impl Default for DefaultProviderFactory {
    fn default() -> Self {
        Self {
            harness_root: None,
            chatgpt_refresh_lock: Arc::new(AsyncMutex::new(())),
            agy_catalog: AgyModelCatalog::default(),
        }
    }
}

impl DefaultProviderFactory {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_harness_root(harness_root: impl Into<PathBuf>) -> Self {
        Self {
            harness_root: Some(harness_root.into()),
            chatgpt_refresh_lock: Arc::new(AsyncMutex::new(())),
            agy_catalog: AgyModelCatalog::default(),
        }
    }
}

impl ProviderFactory for DefaultProviderFactory {
    fn build(
        &self,
        config: &AiProviderConfig,
        api_key: Option<SecretString>,
    ) -> Result<Arc<dyn AiProvider>, AiError> {
        match config {
            AiProviderConfig::Anthropic {
                base_url, model, ..
            } => {
                let key = api_key.ok_or_else(|| AiError::AuthRequired {
                    provider: AiProviderKind::Anthropic,
                    detail: "missing Anthropic API key".to_owned(),
                })?;
                Ok(Arc::new(AnthropicProvider::new(base_url, model, key)?))
            }
            AiProviderConfig::OpenAiCompatible {
                base_url,
                model,
                requires_api_key,
                ..
            } => {
                if *requires_api_key && api_key.as_ref().is_none_or(SecretString::is_empty) {
                    return Err(AiError::AuthRequired {
                        provider: AiProviderKind::OpenAiCompatible,
                        detail: "missing API key".to_owned(),
                    });
                }
                Ok(Arc::new(OpenAiCompatibleProvider::new(
                    base_url, model, api_key,
                )?))
            }
            AiProviderConfig::Gemini {
                base_url, model, ..
            } => {
                let key = api_key.ok_or_else(|| AiError::AuthRequired {
                    provider: AiProviderKind::Gemini,
                    detail: "missing Gemini API key".to_owned(),
                })?;
                Ok(Arc::new(GeminiProvider::new(base_url, model, key)?))
            }
            AiProviderConfig::ChatGptOAuth {
                auth_base_url,
                api_base_url,
                model,
                ..
            } => {
                let raw = api_key.ok_or_else(|| AiError::AuthRequired {
                    provider: AiProviderKind::ChatGptOAuth,
                    detail: "missing ChatGPT OAuth credentials".to_owned(),
                })?;
                let credentials = ChatGptOAuthCredentials::from_secret_json(&raw)?;
                Ok(Arc::new(
                    ChatGptOAuthProvider::new(auth_base_url, api_base_url, model, credentials)?
                        .with_refresh_lock(Arc::clone(&self.chatgpt_refresh_lock)),
                ))
            }
            AiProviderConfig::ClaudeAgentCli {
                binary_path,
                model,
                timeout_secs,
            } => Ok(Arc::new(ClaudeAgentCliProvider::new(
                binary_path.clone(),
                model.clone(),
                *timeout_secs,
            ))),
            AiProviderConfig::AgyCli {
                binary_path,
                model,
                effort,
                timeout_secs,
            } => {
                let mut provider =
                    AgyCliProvider::new(binary_path.clone(), model.clone(), *effort, *timeout_secs)
                        .with_model_catalog(self.agy_catalog.clone());
                if let Some(root) = &self.harness_root {
                    provider = provider.with_state_dir(root.join("agy"));
                }
                Ok(Arc::new(provider))
            }
        }
    }

    fn build_with_store(
        &self,
        config: &AiProviderConfig,
        api_key: Option<SecretString>,
        credentials: &Arc<dyn CredentialStore>,
    ) -> Result<Arc<dyn AiProvider>, AiError> {
        if let AiProviderConfig::ChatGptOAuth {
            auth_base_url,
            api_base_url,
            model,
            credential_key,
        } = config
        {
            let raw = api_key.ok_or_else(|| AiError::AuthRequired {
                provider: AiProviderKind::ChatGptOAuth,
                detail: "missing ChatGPT OAuth credentials".to_owned(),
            })?;
            let parsed = ChatGptOAuthCredentials::from_secret_json(&raw)?;
            let provider = ChatGptOAuthProvider::new(auth_base_url, api_base_url, model, parsed)?
                .with_refresh_lock(Arc::clone(&self.chatgpt_refresh_lock))
                .with_credential_persistence(Arc::clone(credentials), credential_key.clone());
            return Ok(Arc::new(provider));
        }
        self.build(config, api_key)
    }
}

pub struct AiRuntime {
    settings: RwLock<AiSettings>,
    credentials: Arc<dyn CredentialStore>,
    factory: Arc<dyn ProviderFactory>,
    auth_epoch: Arc<AtomicU64>,
}

impl AiRuntime {
    pub fn new(settings: AiSettings, credentials: Arc<dyn CredentialStore>) -> Self {
        Self::with_factory(
            settings,
            credentials,
            Arc::new(DefaultProviderFactory::default()),
        )
    }

    pub fn with_factory(
        settings: AiSettings,
        credentials: Arc<dyn CredentialStore>,
        factory: Arc<dyn ProviderFactory>,
    ) -> Self {
        Self {
            settings: RwLock::new(settings.normalized()),
            credentials,
            factory,
            auth_epoch: Arc::new(AtomicU64::new(1)),
        }
    }

    pub fn auth_epoch(&self) -> u64 {
        self.auth_epoch.load(Ordering::Acquire)
    }

    pub fn bump_auth_epoch(&self) -> u64 {
        self.auth_epoch
            .fetch_add(1, Ordering::AcqRel)
            .wrapping_add(1)
    }

    pub fn settings(&self) -> AiSettings {
        self.settings
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    pub fn update_settings(&self, next: AiSettings) {
        let next = next.normalized();
        if !next.enabled {
            self.bump_auth_epoch();
        }
        let mut guard = self
            .settings
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *guard = next;
    }

    pub fn is_enabled(&self) -> bool {
        self.settings().enabled
    }

    pub fn is_capability_enabled(&self, capability: AiCapability) -> bool {
        self.settings().is_capability_enabled(capability)
    }

    pub async fn complete(&self, request: &AiRequest) -> Result<AiResponse, AiError> {
        let (provider, output_language) = self.resolve_provider_for(request.capability).await?;
        let adjusted = with_output_language(request, output_language);
        provider.complete(&adjusted).await
    }

    pub async fn stream(&self, request: &AiRequest) -> Result<AiStream, AiError> {
        let (provider, output_language) = self.resolve_provider_for(request.capability).await?;
        let adjusted = with_output_language(request, output_language);
        provider.stream(&adjusted).await
    }

    pub async fn complete_structured<T: DeserializeOwned>(
        &self,
        request: &AiRequest,
    ) -> Result<StructuredAiResponse<T>, AiError> {
        let raw = self.complete(request).await?;
        let value = parse_structured_json::<T>(&raw.text)?;
        Ok(StructuredAiResponse { value, raw })
    }

    pub async fn probe(&self) -> Result<ProviderAvailability, AiError> {
        let settings = self.settings();
        if !settings.enabled {
            return Err(AiError::Disabled);
        }
        let provider = self.build_provider(&settings.provider).await?;
        provider.probe().await
    }

    pub async fn list_models(&self) -> Result<Vec<AiModelInfo>, AiError> {
        let settings = self.settings();
        if !settings.enabled {
            return Err(AiError::Disabled);
        }
        let provider = self.build_provider(&settings.provider).await?;
        provider.list_models().await
    }

    pub async fn run_chat_turn(
        &self,
        session: &mut AiChatSession,
        user_message: impl Into<String>,
        executor: Arc<dyn PigeonToolExecutor>,
        event_tx: Option<mpsc::Sender<ChatTurnEvent>>,
    ) -> Result<ChatTurnOutcome, AiError> {
        self.run_chat_turn_with_images(session, user_message, Vec::new(), executor, event_tx)
            .await
    }

    pub async fn run_chat_turn_with_images(
        &self,
        session: &mut AiChatSession,
        user_message: impl Into<String>,
        images: Vec<ChatImageAttachment>,
        executor: Arc<dyn PigeonToolExecutor>,
        event_tx: Option<mpsc::Sender<ChatTurnEvent>>,
    ) -> Result<ChatTurnOutcome, AiError> {
        let (provider, output_language) =
            self.resolve_provider_for(AiCapability::SidebarChat).await?;
        run_chat_turn_with_provider(
            provider.as_ref(),
            session,
            user_message.into(),
            images,
            executor,
            event_tx,
            output_language,
        )
        .await
    }

    async fn resolve_provider_for(
        &self,
        capability: AiCapability,
    ) -> Result<(Arc<dyn AiProvider>, AiOutputLanguage), AiError> {
        let settings = self.settings();
        if !settings.is_capability_enabled(capability) {
            return Err(AiError::Disabled);
        }
        let provider = self.build_provider(&settings.provider).await?;
        Ok((provider, settings.output_language))
    }

    async fn build_provider(
        &self,
        config: &AiProviderConfig,
    ) -> Result<Arc<dyn AiProvider>, AiError> {
        let captured_epoch = self.auth_epoch();
        let inner_scoped = self
            .credentials
            .scoped_for_request()
            .unwrap_or_else(|| Arc::clone(&self.credentials));
        let scoped_credentials: Arc<dyn CredentialStore> = Arc::new(RuntimeEpochCredentialStore {
            inner: inner_scoped,
            auth_epoch: Arc::clone(&self.auth_epoch),
            captured_epoch,
        });
        let api_key = match config.credential_key() {
            Some(key) => scoped_credentials.resolve(key).await?,
            None => None,
        };
        self.factory
            .build_with_store(config, api_key, &scoped_credentials)
    }
}

struct RuntimeEpochCredentialStore {
    inner: Arc<dyn CredentialStore>,
    auth_epoch: Arc<AtomicU64>,
    captured_epoch: u64,
}

#[async_trait]
impl CredentialStore for RuntimeEpochCredentialStore {
    async fn resolve(&self, key: &str) -> Result<Option<SecretString>, AiError> {
        if !self.is_epoch_current() {
            return Err(AiError::Cancelled);
        }
        self.inner.resolve(key).await
    }

    async fn store(&self, key: &str, secret: SecretString) -> Result<(), AiError> {
        if !self.is_epoch_current() {
            return Err(AiError::Cancelled);
        }
        self.inner.store(key, secret).await
    }

    async fn delete(&self, key: &str) -> Result<(), AiError> {
        if !self.is_epoch_current() {
            return Err(AiError::Cancelled);
        }
        self.inner.delete(key).await
    }

    fn is_epoch_current(&self) -> bool {
        self.auth_epoch.load(Ordering::Acquire) == self.captured_epoch
            && self.inner.is_epoch_current()
    }
}

pub(crate) fn append_output_language_directive(
    existing: Option<&str>,
    capability: AiCapability,
    output_language: AiOutputLanguage,
) -> Option<String> {
    let Some(directive) = output_language.prompt_directive(capability) else {
        return existing.map(str::to_owned);
    };
    match existing.map(str::trim).filter(|s| !s.is_empty()) {
        Some(base) => Some(format!("{base} {directive}")),
        None => Some(directive),
    }
}

fn with_output_language(request: &AiRequest, output_language: AiOutputLanguage) -> AiRequest {
    let mut adjusted = request.clone();
    if request.skip_output_language {
        return adjusted;
    }
    adjusted.system_prompt = append_output_language_directive(
        request.system_prompt.as_deref(),
        request.capability,
        output_language,
    );
    adjusted
}
