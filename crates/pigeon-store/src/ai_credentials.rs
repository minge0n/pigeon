use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use async_trait::async_trait;
use pigeon_ai::{
    AiError, AiProviderKind, AiSettings, ChatGptOAuthCredentials, CredentialStore, SecretString,
};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::error::{StoreError, StoreResult};
use crate::keychain::CredentialVault;
use crate::writer::PimStore;

pub const AI_SETTINGS_META_KEY: &str = "ai_settings_v1";
pub const AI_SIWC_HOST_ID_META_KEY: &str = "ai_siwc_ext_agent_host_id";
pub const AI_SIWC_CLIENT_ID_META_KEY: &str = "ai_siwc_client_id";
pub const AI_CUSTOM_SERVER_ORIGIN_META_KEY: &str = "ai_custom_server_origin";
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

pub fn normalized_url_origin(base_url: &str) -> Option<String> {
    let trimmed = base_url.trim();
    let (scheme_raw, after_scheme) = trimmed.split_once("://")?;
    let scheme = scheme_raw.to_ascii_lowercase();
    let default_port = match scheme.as_str() {
        "http" => 80u16,
        "https" => 443u16,
        _ => return None,
    };

    let authority_end = after_scheme
        .find(['/', '?', '#'])
        .unwrap_or(after_scheme.len());
    let authority = &after_scheme[..authority_end];
    if authority.is_empty() {
        return None;
    }
    let host_port = authority.rsplit_once('@').map_or(authority, |(_, hp)| hp);
    if host_port.is_empty() {
        return None;
    }

    let (host, port) = if let Some(rest) = host_port.strip_prefix('[') {
        let close = rest.find(']')?;
        let ipv6 = rest[..close].to_ascii_lowercase();
        if ipv6.is_empty() {
            return None;
        }
        let after_bracket = &rest[close + 1..];
        let port = if let Some(port_str) = after_bracket.strip_prefix(':') {
            port_str.parse::<u16>().ok()?
        } else if after_bracket.is_empty() {
            default_port
        } else {
            return None;
        };
        (format!("[{ipv6}]"), port)
    } else if let Some((h, p)) = host_port.rsplit_once(':') {
        let host = h.to_ascii_lowercase();
        if host.is_empty() {
            return None;
        }
        let port = p.parse::<u16>().ok()?;
        (host, port)
    } else {
        (host_port.to_ascii_lowercase(), default_port)
    };

    Some(format!("{scheme}://{host}:{port}"))
}

pub fn custom_server_credential_slot(base_url: &str) -> Option<String> {
    let origin = normalized_url_origin(base_url)?;
    let digest = Sha256::digest(origin.as_bytes());
    let mut hex = String::with_capacity(16);
    for byte in &digest[..8] {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{byte:02x}");
    }
    Some(format!("{AI_CUSTOM_SERVER_SLOT}:{hex}"))
}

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
        let settings: AiSettings = serde_json::from_str(&raw)?;
        Ok(settings.normalized())
    }

    pub fn set_ai_settings(&self, settings: &AiSettings) -> StoreResult<()> {
        let normalized = settings.clone().normalized();
        let encoded = serde_json::to_string(&normalized)?;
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

    pub fn get_custom_server_origin(&self) -> StoreResult<Option<String>> {
        Ok(self
            .get_meta(AI_CUSTOM_SERVER_ORIGIN_META_KEY)?
            .map(|origin| origin.trim().to_owned())
            .filter(|origin| !origin.is_empty()))
    }

    pub fn set_custom_server_origin(&self, origin: &str) -> StoreResult<()> {
        self.set_meta(AI_CUSTOM_SERVER_ORIGIN_META_KEY, origin.trim())
    }
}

#[derive(Clone, Debug)]
pub struct VaultAiCredentialStore {
    vault: Arc<dyn CredentialVault>,
    epoch: Arc<AtomicU64>,
    enabled: Arc<AtomicBool>,
}

impl VaultAiCredentialStore {
    pub fn new(vault: Arc<dyn CredentialVault>) -> Self {
        Self {
            vault,
            epoch: Arc::new(AtomicU64::new(1)),
            enabled: Arc::new(AtomicBool::new(true)),
        }
    }

    pub fn current_epoch(&self) -> u64 {
        self.epoch.load(Ordering::Acquire)
    }

    pub fn bump_epoch(&self) -> u64 {
        self.epoch.fetch_add(1, Ordering::AcqRel).wrapping_add(1)
    }

    pub fn is_enabled(&self) -> bool {
        self.enabled.load(Ordering::Acquire)
    }

    pub fn set_enabled(&self, enabled: bool) {
        self.enabled.store(enabled, Ordering::Release);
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
        if !self.is_enabled() {
            return Err(AiError::Disabled);
        }
        self.save_secret(key, &secret)
            .map_err(|err| AiError::InvalidRequest(format!("credential store failed: {err}")))
    }

    async fn delete(&self, key: &str) -> Result<(), AiError> {
        self.delete_secret(key)
            .map_err(|err| AiError::InvalidRequest(format!("credential delete failed: {err}")))
    }

    fn scoped_for_request(&self) -> Option<Arc<dyn CredentialStore>> {
        let captured_epoch = self.current_epoch();
        Some(Arc::new(EpochGuardedCredentialStore {
            inner: self.clone(),
            captured_epoch,
        }))
    }
}

struct EpochGuardedCredentialStore {
    inner: VaultAiCredentialStore,
    captured_epoch: u64,
}

#[async_trait]
impl CredentialStore for EpochGuardedCredentialStore {
    async fn resolve(&self, key: &str) -> Result<Option<SecretString>, AiError> {
        if !self.inner.is_enabled() || self.inner.current_epoch() != self.captured_epoch {
            return Err(AiError::Cancelled);
        }
        self.inner.resolve(key).await
    }

    async fn store(&self, key: &str, secret: SecretString) -> Result<(), AiError> {
        if !self.inner.is_enabled() || self.inner.current_epoch() != self.captured_epoch {
            return Err(AiError::Cancelled);
        }
        self.inner.store(key, secret).await
    }

    async fn delete(&self, key: &str) -> Result<(), AiError> {
        if !self.inner.is_enabled() || self.inner.current_epoch() != self.captured_epoch {
            return Err(AiError::Cancelled);
        }
        self.inner.delete(key).await
    }

    fn is_epoch_current(&self) -> bool {
        self.inner.is_enabled() && self.inner.current_epoch() == self.captured_epoch
    }
}

#[cfg(test)]
mod tests {
    use super::{custom_server_credential_slot, normalized_url_origin};

    #[test]
    fn normalizes_http_https_and_ipv6_origins_consistently() {
        assert_eq!(
            normalized_url_origin("HTTPS://Host-A.Example:443/v1/chat"),
            Some("https://host-a.example:443".to_owned())
        );
        assert_eq!(
            normalized_url_origin("https://host-a.example/v2"),
            Some("https://host-a.example:443".to_owned())
        );
        assert_eq!(
            normalized_url_origin("http://[::1]:8080/v1"),
            Some("http://[::1]:8080".to_owned())
        );
        assert_eq!(normalized_url_origin("ftp://example.com/v1"), None);

        assert_eq!(
            custom_server_credential_slot("https://host-a.example/v1"),
            custom_server_credential_slot("https://HOST-A.EXAMPLE:443/v2")
        );
        assert_ne!(
            custom_server_credential_slot("https://host-a.example/v1"),
            custom_server_credential_slot("https://host-b.example/v1")
        );
    }

    #[tokio::test]
    async fn epoch_guarded_store_rejects_stale_refresh_writeback_after_reset_or_sign_out() {
        use std::sync::Arc;

        use pigeon_ai::{AiError, CredentialStore, SecretString};

        use super::{AI_CHATGPT_OAUTH_SLOT, VaultAiCredentialStore};
        use crate::MemoryCredentialVault;

        let vault = Arc::new(MemoryCredentialVault::new());
        let creds = Arc::new(VaultAiCredentialStore::new(vault));
        creds
            .save_secret(AI_CHATGPT_OAUTH_SLOT, &SecretString::new("initial-token"))
            .expect("seed token");

        // Capture scoped store as an in-flight request starting before sign-out / reset.
        let in_flight = creds.scoped_for_request().expect("scoped store");

        // Simulate sign_out_chatgpt(): bump epoch and wipe secret.
        creds.bump_epoch();
        creds.delete_secret(AI_CHATGPT_OAUTH_SLOT).expect("wipe");

        // Stale refresh writeback from the in-flight request must be rejected.
        let err = in_flight
            .store(
                AI_CHATGPT_OAUTH_SLOT,
                SecretString::new("refreshed-stale-token"),
            )
            .await
            .expect_err("stale writeback after epoch bump must fail");
        assert!(matches!(err, AiError::Cancelled), "got {err:?}");
        assert!(
            creds
                .load_secret(AI_CHATGPT_OAUTH_SLOT)
                .expect("load")
                .is_none(),
            "vault must remain wiped after stale refresh writeback attempt"
        );

        // Disabling AI also blocks direct store writebacks.
        creds.set_enabled(false);
        let disabled_err = creds
            .store(AI_CHATGPT_OAUTH_SLOT, SecretString::new("after-disable"))
            .await
            .expect_err("writeback while disabled must fail");
        assert!(matches!(disabled_err, AiError::Disabled));
    }
}
