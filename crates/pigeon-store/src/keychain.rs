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

pub struct KeyringCredentialVault {
    store: Arc<CredentialStore>,
    service: String,
    legacy_services: Vec<String>,
}

pub type MacOsKeychainVault = KeyringCredentialVault;
pub type WindowsCredentialVault = KeyringCredentialVault;

impl KeyringCredentialVault {
    #[cfg(target_os = "macos")]
    pub fn new() -> StoreResult<Self> {
        let store = apple_native_keyring_store::keychain::Store::new()
            .map_err(|err| StoreError::Keychain(err.to_string()))?;
        Ok(Self::for_bundle_id(store, ACTIVE_BUNDLE_ID))
    }

    #[cfg(target_os = "windows")]
    pub fn new() -> StoreResult<Self> {
        let store = windows_native_keyring_store::Store::new()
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

impl fmt::Debug for KeyringCredentialVault {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("KeyringCredentialVault")
            .field("service", &self.service)
            .field("legacy_services", &self.legacy_services)
            .finish()
    }
}

impl CredentialVault for KeyringCredentialVault {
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
                tracing::warn!(
                    error = %err,
                    "could not copy a saved credential to the active credential service"
                );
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

#[cfg(any(target_os = "linux", test))]
fn secret_service_attributes<'a>(
    service: &'a str,
    account_key: &'a str,
) -> [(&'static str, &'a str); 2] {
    [("service", service), ("account", account_key)]
}

#[cfg(any(target_os = "linux", test))]
fn linux_secret_service_error(action: &str, err: impl fmt::Display) -> StoreError {
    StoreError::Keychain(format!(
        "Linux Secret Service {action} failed ({err}); ensure a Secret Service daemon is running or set PIGEON_MEMORY_VAULT=1"
    ))
}

#[cfg(target_os = "linux")]
pub struct LinuxSecretServiceVault {
    keyring: oo7::Keyring,
    service: String,
    legacy_services: Vec<String>,
}

#[cfg(target_os = "linux")]
impl LinuxSecretServiceVault {
    pub fn new() -> StoreResult<Self> {
        let keyring = futures::executor::block_on(async {
            let keyring = oo7::Keyring::new().await?;
            keyring.unlock().await?;
            Ok::<_, oo7::Error>(keyring)
        })
        .map_err(|err| linux_secret_service_error("initialization", err))?;
        Ok(Self::for_bundle_id(keyring, ACTIVE_BUNDLE_ID))
    }

    pub fn for_bundle_id(keyring: oo7::Keyring, bundle_id: &str) -> Self {
        Self {
            keyring,
            service: keychain_service_for(bundle_id),
            legacy_services: legacy_bundle_ids_of(bundle_id)
                .map(keychain_service_for)
                .collect(),
        }
    }

    pub fn service(&self) -> &str {
        &self.service
    }

    fn read(&self, service: &str, account_key: &str) -> StoreResult<Option<Zeroizing<Vec<u8>>>> {
        let attrs = secret_service_attributes(service, account_key);
        futures::executor::block_on(async {
            let items = self.keyring.search_items(&attrs).await?;
            let Some(item) = items.into_iter().next() else {
                return Ok::<_, oo7::Error>(None);
            };
            if item.is_locked().await? {
                item.unlock().await?;
            }
            let secret = item.secret().await?;
            Ok(Some(Zeroizing::new(secret.as_bytes().to_vec())))
        })
        .map_err(|err| linux_secret_service_error("read", err))
    }
}

#[cfg(target_os = "linux")]
impl fmt::Debug for LinuxSecretServiceVault {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LinuxSecretServiceVault")
            .field("service", &self.service)
            .field("legacy_services", &self.legacy_services)
            .finish()
    }
}

#[cfg(target_os = "linux")]
impl CredentialVault for LinuxSecretServiceVault {
    fn set_secret(&self, account_key: &str, secret: &[u8]) -> StoreResult<()> {
        let attrs = secret_service_attributes(&self.service, account_key);
        let label = format!("Pigeon ({account_key})");
        futures::executor::block_on(self.keyring.create_item(
            &label,
            &attrs,
            oo7::Secret::blob(secret),
            true,
        ))
        .map_err(|err| linux_secret_service_error("write", err))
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
                tracing::warn!(
                    error = %err,
                    "could not copy a saved credential to the active Secret Service entry"
                );
            }
            return Ok(Some(secret));
        }
        Ok(None)
    }

    fn delete_secret(&self, account_key: &str) -> StoreResult<()> {
        futures::executor::block_on(async {
            for service in std::iter::once(&self.service).chain(&self.legacy_services) {
                let attrs = secret_service_attributes(service, account_key);
                self.keyring.delete(&attrs).await?;
                if !account_key.contains(':') {
                    let oauth_key = format!("{account_key}:caldav-oauth");
                    let oauth_attrs = secret_service_attributes(service, &oauth_key);
                    self.keyring.delete(&oauth_attrs).await?;
                }
            }
            Ok::<_, oo7::Error>(())
        })
        .map_err(|err| linux_secret_service_error("delete", err))
    }
}

pub fn open_native_credential_vault() -> StoreResult<Arc<dyn CredentialVault>> {
    #[cfg(target_os = "macos")]
    {
        Ok(Arc::new(KeyringCredentialVault::new()?))
    }
    #[cfg(target_os = "windows")]
    {
        Ok(Arc::new(KeyringCredentialVault::new()?))
    }
    #[cfg(target_os = "linux")]
    {
        Ok(Arc::new(LinuxSecretServiceVault::new()?))
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows", target_os = "linux")))]
    {
        Err(StoreError::Keychain(
            "no native credential vault is available on this platform; set PIGEON_MEMORY_VAULT=1"
                .to_string(),
        ))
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn linux_secret_service_helpers_build_attributes_and_actionable_errors() {
        assert_eq!(
            secret_service_attributes("me.mingeon.pigeon.credentials", "imap:acc-1"),
            [
                ("service", "me.mingeon.pigeon.credentials"),
                ("account", "imap:acc-1"),
            ]
        );

        let err = linux_secret_service_error("initialization", "DBUS_SESSION_BUS_ADDRESS not set");
        let message = err.to_string();
        assert!(message.contains("Linux Secret Service initialization failed"));
        assert!(message.contains("DBUS_SESSION_BUS_ADDRESS not set"));
        assert!(message.contains("PIGEON_MEMORY_VAULT=1"));
    }
}
