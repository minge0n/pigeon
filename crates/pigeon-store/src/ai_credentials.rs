use std::sync::Arc;

use async_trait::async_trait;
use pigeon_ai::{
    AiError, AiProviderKind, AiSettings, ChatGptOAuthCredentials, CredentialStore, SecretString,
};
use uuid::Uuid;

use crate::error::{StoreError, StoreResult};
use crate::keychain::CredentialVault;
use crate::writer::PimStore;

pub const AI_SETTINGS_META_KEY: &str = "ai_settings_v1";
pub const AI_SIWC_HOST_ID_META_KEY: &str = "ai_siwc_ext_agent_host_id";
pub const AI_SIWC_CLIENT_ID_META_KEY: &str = "ai_siwc_client_id";
pub const AI_CHATGPT_OAUTH_SLOT: &str = "chatgpt_oauth";
/// For the key of a server that the user named, so that it never gets the key for OpenAI.
pub const AI_CUSTOM_SERVER_SLOT: &str = "openai_compatible";
pub(crate) const AI_CREDENTIAL_SLOTS: [&str; 5] = [
    "anthropic",
    "openai",
    "gemini",
    AI_CUSTOM_SERVER_SLOT,
    AI_CHATGPT_OAUTH_SLOT,
];

pub fn ai_credential_key(slot: &str) -> StoreResult<String> {
    let trimmed = slot.trim();
    let normalized = trimmed.strip_prefix("ai:").unwrap_or(trimmed).trim();
    if normalized.is_empty() {
        return Err(StoreError::InvalidState(
            "AI credential slot must not be empty".to_owned(),
        ));
    }
    Ok(format!("ai:{normalized}"))
}

impl PimStore {
    pub fn get_ai_settings(&self) -> StoreResult<AiSettings> {
        let Some(raw) = self.get_meta(AI_SETTINGS_META_KEY)? else {
            return Ok(AiSettings::default());
        };
        if raw.trim().is_empty() {
            return Ok(AiSettings::default());
        }
        Ok(serde_json::from_str(&raw)?)
    }

    pub fn set_ai_settings(&self, settings: &AiSettings) -> StoreResult<()> {
        let encoded = serde_json::to_string(settings)?;
        self.set_meta(AI_SETTINGS_META_KEY, &encoded)
    }

    pub fn ensure_siwc_host_id(&self) -> StoreResult<String> {
        if let Some(existing) = self.get_meta(AI_SIWC_HOST_ID_META_KEY)? {
            let trimmed = existing.trim();
            if !trimmed.is_empty() {
                return Ok(trimmed.to_owned());
            }
        }
        let generated = format!("urn:uuid:{}", Uuid::now_v7());
        self.set_meta(AI_SIWC_HOST_ID_META_KEY, &generated)?;
        Ok(generated)
    }

    pub fn get_siwc_client_id(&self) -> StoreResult<Option<String>> {
        Ok(self
            .get_meta(AI_SIWC_CLIENT_ID_META_KEY)?
            .map(|id| id.trim().to_owned())
            .filter(|id| !id.is_empty()))
    }

    pub fn set_siwc_client_id(&self, client_id: &str) -> StoreResult<()> {
        let trimmed = client_id.trim();
        if trimmed.is_empty() {
            return Err(StoreError::InvalidState(
                "SIWC client_id must not be empty".to_owned(),
            ));
        }
        self.set_meta(AI_SIWC_CLIENT_ID_META_KEY, trimmed)
    }
}

#[derive(Clone, Debug)]
pub struct VaultAiCredentialStore {
    vault: Arc<dyn CredentialVault>,
}

impl VaultAiCredentialStore {
    pub fn new(vault: Arc<dyn CredentialVault>) -> Self {
        Self { vault }
    }

    pub fn save_secret(&self, slot: &str, secret: &SecretString) -> StoreResult<()> {
        let key = ai_credential_key(slot)?;
        if secret.expose().trim().is_empty() {
            return self.vault.delete_secret(&key);
        }
        self.vault.set_password(&key, secret.expose())
    }

    pub fn load_secret(&self, slot: &str) -> StoreResult<Option<SecretString>> {
        let key = ai_credential_key(slot)?;
        let Some(raw) = self.vault.get_password(&key)? else {
            return Ok(None);
        };
        if raw.trim().is_empty() {
            return Ok(None);
        }
        Ok(Some(SecretString::new(raw.as_str())))
    }

    pub fn has_secret(&self, slot: &str) -> StoreResult<bool> {
        Ok(self.load_secret(slot)?.is_some())
    }

    pub fn delete_secret(&self, slot: &str) -> StoreResult<()> {
        let key = ai_credential_key(slot)?;
        self.vault.delete_secret(&key)
    }

    pub fn save_chatgpt_credentials(
        &self,
        slot: &str,
        credentials: &ChatGptOAuthCredentials,
    ) -> Result<(), AiError> {
        let encoded = credentials.to_secret_json()?;
        self.save_secret(slot, &encoded)
            .map_err(|err| AiError::AuthRequired {
                provider: AiProviderKind::ChatGptOAuth,
                detail: format!("failed to persist ChatGPT credentials: {err}"),
            })
    }

    pub fn load_chatgpt_credentials(
        &self,
        slot: &str,
    ) -> Result<Option<ChatGptOAuthCredentials>, AiError> {
        let raw = self
            .load_secret(slot)
            .map_err(|err| AiError::AuthRequired {
                provider: AiProviderKind::ChatGptOAuth,
                detail: format!("failed to read ChatGPT credentials: {err}"),
            })?;
        raw.map(|secret| ChatGptOAuthCredentials::from_secret_json(&secret))
            .transpose()
    }
}

#[async_trait]
impl CredentialStore for VaultAiCredentialStore {
    async fn resolve(&self, key: &str) -> Result<Option<SecretString>, AiError> {
        self.load_secret(key)
            .map_err(|err| AiError::InvalidRequest(format!("credential lookup failed: {err}")))
    }

    async fn store(&self, key: &str, secret: SecretString) -> Result<(), AiError> {
        self.save_secret(key, &secret)
            .map_err(|err| AiError::InvalidRequest(format!("credential store failed: {err}")))
    }

    async fn delete(&self, key: &str) -> Result<(), AiError> {
        self.delete_secret(key)
            .map_err(|err| AiError::InvalidRequest(format!("credential delete failed: {err}")))
    }
}
