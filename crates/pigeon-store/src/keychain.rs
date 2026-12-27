use std::collections::HashMap;
use std::fmt;
use std::sync::{Arc, RwLock};

use chrono::{DateTime, Utc};
use keyring_core::{CredentialStore, Entry, Error as KeyringError};
use pigeon_core::app_identity::{ACTIVE_BUNDLE_ID, keychain_service_for, legacy_bundle_ids_of};
use pigeon_core::model::AccountId;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use zeroize::{Zeroize, ZeroizeOnDrop, Zeroizing};

use crate::error::{StoreError, StoreResult};

pub fn imap_password_key(account_id: AccountId) -> String {
    format!("imap:{account_id}")
}

pub fn smtp_password_key(account_id: AccountId) -> String {
    format!("smtp:{account_id}")
}

pub fn caldav_password_key(account_id: AccountId) -> String {
    format!("caldav:{account_id}")
}

pub fn caldav_oauth_key(account_id: AccountId) -> String {
    format!("{account_id}:caldav-oauth")
}

pub fn microsoft_oauth_key(account_id: AccountId) -> String {
    format!("{account_id}:microsoft-oauth")
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize, Zeroize, ZeroizeOnDrop)]
pub struct CalDavOAuthCredentials {
    pub client_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_secret: Option<String>,
    pub refresh_token: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub access_token: Option<String>,
    #[zeroize(skip)]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<DateTime<Utc>>,
    #[serde(default)]
    pub mail_xoauth2: bool,
}

impl fmt::Debug for CalDavOAuthCredentials {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CalDavOAuthCredentials")
            .field("client_id", &self.client_id)
            .field(
                "client_secret",
                &self.client_secret.as_ref().map(|_| "[REDACTED]"),
            )
            .field("refresh_token", &"[REDACTED]")
            .field(
                "access_token",
                &self.access_token.as_ref().map(|_| "[REDACTED]"),
            )
            .field("expires_at", &self.expires_at)
            .field("mail_xoauth2", &self.mail_xoauth2)
            .finish()
    }
}

pub fn set_vault_json<T: Serialize>(
    vault: &dyn CredentialVault,
    account_key: &str,
    value: &T,
) -> StoreResult<()> {
    let payload = Zeroizing::new(serde_json::to_vec(value)?);
    vault.set_secret(account_key, &payload)
}

pub fn get_vault_json<T: DeserializeOwned>(
    vault: &dyn CredentialVault,
    account_key: &str,
) -> StoreResult<Option<T>> {
    let Some(bytes) = vault.get_secret(account_key)? else {
        return Ok(None);
    };
    Ok(Some(serde_json::from_slice(&bytes)?))
}

pub trait CredentialVault: Send + Sync + fmt::Debug {
    fn set_secret(&self, account_key: &str, secret: &[u8]) -> StoreResult<()>;

    fn get_secret(&self, account_key: &str) -> StoreResult<Option<Zeroizing<Vec<u8>>>>;

    fn delete_secret(&self, account_key: &str) -> StoreResult<()>;

    fn set_password(&self, account_key: &str, password: &str) -> StoreResult<()> {
        self.set_secret(account_key, password.as_bytes())
    }

    fn get_password(&self, account_key: &str) -> StoreResult<Option<Zeroizing<String>>> {
        let Some(bytes) = self.get_secret(account_key)? else {
            return Ok(None);
        };
        let text = String::from_utf8(bytes.to_vec())
            .map_err(|err| StoreError::Keychain(format!("non-UTF8 credential: {err}")))?;
        Ok(Some(Zeroizing::new(text)))
    }

    fn set_json<T: Serialize>(&self, account_key: &str, value: &T) -> StoreResult<()>
    where
        Self: Sized,
    {
        let payload = Zeroizing::new(serde_json::to_vec(value)?);
        self.set_secret(account_key, &payload)
    }

    fn get_json<T: DeserializeOwned>(&self, account_key: &str) -> StoreResult<Option<T>>
    where
        Self: Sized,
    {
        let Some(bytes) = self.get_secret(account_key)? else {
            return Ok(None);
        };
        Ok(Some(serde_json::from_slice(&bytes)?))
    }

    fn set_caldav_oauth(
        &self,
        account_id: AccountId,
        credentials: &CalDavOAuthCredentials,
    ) -> StoreResult<()> {
        let payload = Zeroizing::new(serde_json::to_vec(credentials)?);
        self.set_secret(&caldav_oauth_key(account_id), &payload)
    }

    fn get_caldav_oauth(
        &self,
        account_id: AccountId,
    ) -> StoreResult<Option<CalDavOAuthCredentials>> {
        let Some(bytes) = self.get_secret(&caldav_oauth_key(account_id))? else {
            return Ok(None);
        };
        Ok(Some(serde_json::from_slice(&bytes)?))
    }

    fn delete_caldav_oauth(&self, account_id: AccountId) -> StoreResult<()> {
        self.delete_secret(&caldav_oauth_key(account_id))
    }

    fn delete_account_credentials(&self, account_id: AccountId) -> StoreResult<()> {
        self.delete_secret(&imap_password_key(account_id))?;
        self.delete_secret(&smtp_password_key(account_id))?;
        self.delete_secret(&caldav_password_key(account_id))?;
        self.delete_secret(&microsoft_oauth_key(account_id))?;
        self.delete_caldav_oauth(account_id)
    }
}

pub struct MacOsKeychainVault {
    store: Arc<CredentialStore>,
    service: String,
    legacy_services: Vec<String>,
}

impl MacOsKeychainVault {
    #[cfg(target_os = "macos")]
    pub fn new() -> StoreResult<Self> {
        let store = apple_native_keyring_store::keychain::Store::new()
            .map_err(|err| StoreError::Keychain(err.to_string()))?;
        Ok(Self::for_bundle_id(store, ACTIVE_BUNDLE_ID))
    }

    /// Keeps secrets under the service of `bundle_id`, and takes over secrets that a release with
    /// an earlier bundle identifier saved.
    pub fn for_bundle_id(store: Arc<CredentialStore>, bundle_id: &str) -> Self {
        Self {
            store,
            service: keychain_service_for(bundle_id),
            legacy_services: legacy_bundle_ids_of(bundle_id)
                .map(keychain_service_for)
                .collect(),
        }
    }

    pub fn service(&self) -> &str {
        &self.service
    }

    fn entry(&self, service: &str, account_key: &str) -> StoreResult<Entry> {
        Entry::new_in_store(&self.store, service, account_key).map_err(keychain_error)
    }

    fn read(&self, service: &str, account_key: &str) -> StoreResult<Option<Zeroizing<Vec<u8>>>> {
        match self.entry(service, account_key)?.get_secret() {
            Ok(bytes) => Ok(Some(Zeroizing::new(bytes))),
            Err(KeyringError::NoEntry) => Ok(None),
            Err(err) => Err(keychain_error(err)),
        }
    }
}

fn keychain_error(err: KeyringError) -> StoreError {
    StoreError::Keychain(err.to_string())
}

impl fmt::Debug for MacOsKeychainVault {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MacOsKeychainVault")
            .field("service", &self.service)
            .field("legacy_services", &self.legacy_services)
            .finish()
    }
}

impl CredentialVault for MacOsKeychainVault {
    fn set_secret(&self, account_key: &str, secret: &[u8]) -> StoreResult<()> {
        self.entry(&self.service, account_key)?
            .set_secret(secret)
            .map_err(keychain_error)
    }

    fn get_secret(&self, account_key: &str) -> StoreResult<Option<Zeroizing<Vec<u8>>>> {
        if let Some(secret) = self.read(&self.service, account_key)? {
            return Ok(Some(secret));
        }
        for legacy_service in &self.legacy_services {
            let Some(secret) = self.read(legacy_service, account_key)? else {
                continue;
            };
            if let Err(err) = self.set_secret(account_key, &secret) {
                tracing::warn!(error = %err, "could not copy a saved password to the new Keychain service");
            }
            return Ok(Some(secret));
        }
        Ok(None)
    }

    /// Also deletes the legacy copy, or the next read would bring the secret back.
    fn delete_secret(&self, account_key: &str) -> StoreResult<()> {
        for service in std::iter::once(&self.service).chain(&self.legacy_services) {
            match self.entry(service, account_key)?.delete_credential() {
                Ok(()) | Err(KeyringError::NoEntry) => {}
                Err(err) => return Err(keychain_error(err)),
            }
            if !account_key.contains(':') {
                let oauth_key = format!("{account_key}:caldav-oauth");
                match self.entry(service, &oauth_key)?.delete_credential() {
                    Ok(()) | Err(KeyringError::NoEntry) => {}
                    Err(err) => return Err(keychain_error(err)),
                }
            }
        }
        Ok(())
    }
}

#[derive(Default)]
pub struct MemoryCredentialVault {
    entries: RwLock<HashMap<String, Zeroizing<Vec<u8>>>>,
}

impl MemoryCredentialVault {
    pub fn new() -> Self {
        Self::default()
    }
}

impl fmt::Debug for MemoryCredentialVault {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let count = self.entries.read().map(|guard| guard.len()).unwrap_or(0);
        f.debug_struct("MemoryCredentialVault")
            .field("entry_count", &count)
            .finish()
    }
}

impl CredentialVault for MemoryCredentialVault {
    fn set_secret(&self, account_key: &str, secret: &[u8]) -> StoreResult<()> {
        let mut guard = self
            .entries
            .write()
            .map_err(|_| StoreError::Keychain("memory vault lock poisoned".to_string()))?;
        guard.insert(account_key.to_string(), Zeroizing::new(secret.to_vec()));
        Ok(())
    }

    fn get_secret(&self, account_key: &str) -> StoreResult<Option<Zeroizing<Vec<u8>>>> {
        let guard = self
            .entries
            .read()
            .map_err(|_| StoreError::Keychain("memory vault lock poisoned".to_string()))?;
        Ok(guard.get(account_key).cloned())
    }

    fn delete_secret(&self, account_key: &str) -> StoreResult<()> {
        let mut guard = self
            .entries
            .write()
            .map_err(|_| StoreError::Keychain("memory vault lock poisoned".to_string()))?;
        guard.remove(account_key);
        if !account_key.contains(':') {
            guard.remove(&format!("{account_key}:caldav-oauth"));
        }
        Ok(())
    }
}
