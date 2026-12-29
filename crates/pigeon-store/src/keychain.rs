use std::collections::HashMap;
use std::fmt::{self, Write as _};
use std::sync::{Arc, RwLock};

use chrono::{DateTime, Utc};
use keyring_core::{CredentialStore, Entry, Error as KeyringError};
use pigeon_core::app_identity::{ACTIVE_BUNDLE_ID, keychain_service_for, legacy_bundle_ids_of};
use pigeon_core::model::AccountId;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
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

pub const CHUNK_SIZE_BYTES: usize = 2_000;
pub const MAX_CHUNKED_SECRET_BYTES: usize = 64 * 1024;
const MAX_CHUNKS: usize = MAX_CHUNKED_SECRET_BYTES.div_ceil(CHUNK_SIZE_BYTES);
const CHUNK_SENTINEL_V1_PREFIX: &[u8] = b"__pigeon_chunked_v1__:";
const CHUNK_SENTINEL_V2_PREFIX: &[u8] = b"__pigeon_chunked_v2__:";
const CHUNK_SENTINEL_V2_PREFIX_STR: &str = "__pigeon_chunked_v2__:";

pub type MacOsKeychainVault = KeyringCredentialVault;
pub type WindowsCredentialVault = ChunkedCredentialVault<KeyringCredentialVault>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ChunkSlot {
    Legacy,
    Generation(u8),
}

impl ChunkSlot {
    fn chunk_key(self, account_key: &str, index: usize) -> String {
        match self {
            Self::Legacy => format!("{account_key}#chunk:{index}"),
            Self::Generation(generation) => format!("{account_key}#g{generation}#chunk:{index}"),
        }
    }

    fn next_generation(self) -> u8 {
        match self {
            Self::Generation(0) => 1,
            Self::Generation(_) | Self::Legacy => 0,
        }
    }
}

struct ParsedChunkSentinel<'a> {
    slot: ChunkSlot,
    count: usize,
    hash: &'a str,
}

fn is_chunk_sentinel_prefix(bytes: &[u8]) -> bool {
    bytes.starts_with(CHUNK_SENTINEL_V1_PREFIX) || bytes.starts_with(CHUNK_SENTINEL_V2_PREFIX)
}

fn secret_sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut hex = String::with_capacity(64);
    for byte in digest {
        let _ = write!(&mut hex, "{byte:02x}");
    }
    hex
}

fn parse_count_and_hash(text: &str) -> StoreResult<(usize, &str)> {
    let Some((count_text, hash)) = text.split_once(':') else {
        return Err(StoreError::Keychain(
            "malformed chunked credential header".to_string(),
        ));
    };
    let Ok(count) = count_text.parse::<usize>() else {
        return Err(StoreError::Keychain(
            "invalid chunk count in credential header".to_string(),
        ));
    };
    let hash_valid = hash.len() == 64 && hash.bytes().all(|b| b.is_ascii_hexdigit());
    if count == 0 || count > MAX_CHUNKS || !hash_valid {
        return Err(StoreError::Keychain(
            "out-of-range chunked credential header".to_string(),
        ));
    }
    Ok((count, hash))
}

fn parse_chunk_sentinel(raw: &[u8]) -> Option<StoreResult<ParsedChunkSentinel<'_>>> {
    if let Some(rest) = raw.strip_prefix(CHUNK_SENTINEL_V2_PREFIX) {
        let Ok(text) = std::str::from_utf8(rest) else {
            return Some(Err(StoreError::Keychain(
                "corrupt chunked credential header".to_string(),
            )));
        };
        let Some((gen_text, count_and_hash)) = text.split_once(':') else {
            return Some(Err(StoreError::Keychain(
                "malformed chunked credential header".to_string(),
            )));
        };
        let Ok(generation) = gen_text.parse::<u8>() else {
            return Some(Err(StoreError::Keychain(
                "invalid generation in credential header".to_string(),
            )));
        };
        if generation > 1 {
            return Some(Err(StoreError::Keychain(
                "out-of-range generation in credential header".to_string(),
            )));
        }
        return Some(parse_count_and_hash(count_and_hash).map(|(count, hash)| {
            ParsedChunkSentinel {
                slot: ChunkSlot::Generation(generation),
                count,
                hash,
            }
        }));
    }

    let rest = raw.strip_prefix(CHUNK_SENTINEL_V1_PREFIX)?;
    let Ok(text) = std::str::from_utf8(rest) else {
        return Some(Err(StoreError::Keychain(
            "corrupt chunked credential header".to_string(),
        )));
    };
    Some(
        parse_count_and_hash(text).map(|(count, hash)| ParsedChunkSentinel {
            slot: ChunkSlot::Legacy,
            count,
            hash,
        }),
    )
}

pub struct ChunkedCredentialVault<V> {
    inner: V,
    lock: RwLock<()>,
}

impl<V: fmt::Debug> fmt::Debug for ChunkedCredentialVault<V> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ChunkedCredentialVault")
            .field("inner", &self.inner)
            .finish()
    }
}

impl<V> ChunkedCredentialVault<V> {
    pub fn new(inner: V) -> Self {
        Self {
            inner,
            lock: RwLock::new(()),
        }
    }

    pub fn inner(&self) -> &V {
        &self.inner
    }
}

impl<V: CredentialVault> ChunkedCredentialVault<V> {
    fn existing_slot_and_count(
        &self,
        account_key: &str,
    ) -> StoreResult<Option<(ChunkSlot, usize)>> {
        let Some(existing) = self.inner.get_secret(account_key)? else {
            return Ok(None);
        };
        match parse_chunk_sentinel(&existing) {
            Some(Ok(parsed)) => Ok(Some((parsed.slot, parsed.count))),
            _ => Ok(None),
        }
    }

    fn delete_slot_chunks_from(
        &self,
        account_key: &str,
        slot: ChunkSlot,
        start: usize,
        known_end: usize,
    ) -> StoreResult<()> {
        for index in start..known_end {
            self.inner
                .delete_secret(&slot.chunk_key(account_key, index))?;
        }
        let mut index = known_end.max(start);
        while index < MAX_CHUNKS {
            let key = slot.chunk_key(account_key, index);
            if self.inner.get_secret(&key)?.is_none() {
                break;
            }
            self.inner.delete_secret(&key)?;
            index += 1;
        }
        Ok(())
    }

    fn delete_slot_chunks_best_effort(
        &self,
        account_key: &str,
        slot: ChunkSlot,
        start: usize,
        known_end: usize,
    ) {
        let mut index = known_end.max(start);
        while index < MAX_CHUNKS {
            let key = slot.chunk_key(account_key, index);
            match self.inner.get_secret(&key) {
                Ok(Some(_)) => {
                    if let Err(err) = self.inner.delete_secret(&key) {
                        tracing::warn!(error = %err, "failed cleaning up trailing credential chunk");
                        break;
                    }
                }
                Ok(None) | Err(_) => break,
            }
            index += 1;
        }
        for index in (start..known_end).rev() {
            let key = slot.chunk_key(account_key, index);
            if let Err(err) = self.inner.delete_secret(&key) {
                tracing::warn!(error = %err, "failed cleaning up stale credential chunk");
            }
        }
    }

    fn delete_key_and_chunks(&self, account_key: &str) -> StoreResult<()> {
        let existing = self.existing_slot_and_count(account_key)?;
        self.inner.delete_secret(account_key)?;
        let active_count = existing.map_or(0, |(_, count)| count);
        for slot in [
            ChunkSlot::Legacy,
            ChunkSlot::Generation(0),
            ChunkSlot::Generation(1),
        ] {
            match existing {
                Some((active_slot, count)) if active_slot == slot => {
                    self.delete_slot_chunks_from(account_key, slot, 0, count)?;
                }
                _ => {
                    self.delete_slot_chunks_best_effort(account_key, slot, 0, active_count);
                }
            }
        }
        Ok(())
    }
}

impl<V: CredentialVault> CredentialVault for ChunkedCredentialVault<V> {
    fn set_secret(&self, account_key: &str, secret: &[u8]) -> StoreResult<()> {
        if secret.len() > MAX_CHUNKED_SECRET_BYTES {
            return Err(StoreError::Keychain(format!(
                "credential exceeds maximum size of {MAX_CHUNKED_SECRET_BYTES} bytes"
            )));
        }
        let _guard = self
            .lock
            .write()
            .map_err(|_| StoreError::Keychain("chunked vault lock poisoned".to_string()))?;
        let previous = self.existing_slot_and_count(account_key)?;

        if secret.len() <= CHUNK_SIZE_BYTES && !is_chunk_sentinel_prefix(secret) {
            self.inner.set_secret(account_key, secret)?;
            for slot in [
                ChunkSlot::Legacy,
                ChunkSlot::Generation(0),
                ChunkSlot::Generation(1),
            ] {
                let known_end = match previous {
                    Some((prev_slot, count)) if prev_slot == slot => count,
                    _ => 0,
                };
                self.delete_slot_chunks_best_effort(account_key, slot, 0, known_end);
            }
            return Ok(());
        }

        let next_gen = previous.map_or(0, |(slot, _)| slot.next_generation());
        let next_slot = ChunkSlot::Generation(next_gen);
        let chunks: Vec<&[u8]> = secret.chunks(CHUNK_SIZE_BYTES).collect();
        for (index, chunk) in chunks.iter().enumerate() {
            if let Err(err) = self
                .inner
                .set_secret(&next_slot.chunk_key(account_key, index), chunk)
            {
                self.delete_slot_chunks_best_effort(account_key, next_slot, 0, index);
                return Err(err);
            }
        }
        let digest = secret_sha256_hex(secret);
        let sentinel = format!(
            "{CHUNK_SENTINEL_V2_PREFIX_STR}{next_gen}:{}:{digest}",
            chunks.len()
        );
        if let Err(err) = self.inner.set_secret(account_key, sentinel.as_bytes()) {
            self.delete_slot_chunks_best_effort(account_key, next_slot, 0, chunks.len());
            return Err(err);
        }

        self.delete_slot_chunks_best_effort(account_key, next_slot, chunks.len(), chunks.len());
        if let Some((prev_slot, prev_count)) = previous {
            self.delete_slot_chunks_best_effort(account_key, prev_slot, 0, prev_count);
        }
        if !matches!(previous, Some((ChunkSlot::Legacy, _))) {
            self.delete_slot_chunks_best_effort(account_key, ChunkSlot::Legacy, 0, 0);
        }
        Ok(())
    }

    fn get_secret(&self, account_key: &str) -> StoreResult<Option<Zeroizing<Vec<u8>>>> {
        let _guard = self
            .lock
            .read()
            .map_err(|_| StoreError::Keychain("chunked vault lock poisoned".to_string()))?;
        let Some(raw) = self.inner.get_secret(account_key)? else {
            return Ok(None);
        };
        let Some(parsed) = parse_chunk_sentinel(&raw) else {
            return Ok(Some(raw));
        };
        let ParsedChunkSentinel {
            slot,
            count: chunk_count,
            hash: expected_hash,
        } = parsed?;
        let mut assembled = Zeroizing::new(Vec::with_capacity(chunk_count * CHUNK_SIZE_BYTES));
        for index in 0..chunk_count {
            let Some(chunk) = self.inner.get_secret(&slot.chunk_key(account_key, index))? else {
                return Err(StoreError::Keychain(format!(
                    "missing credential chunk {index} of {chunk_count}"
                )));
            };
            if assembled.len().saturating_add(chunk.len()) > MAX_CHUNKED_SECRET_BYTES {
                return Err(StoreError::Keychain(
                    "reassembled credential exceeds maximum size".to_string(),
                ));
            }
            assembled.extend_from_slice(&chunk);
        }
        if !secret_sha256_hex(&assembled).eq_ignore_ascii_case(expected_hash) {
            return Err(StoreError::Keychain(
                "chunked credential checksum mismatch".to_string(),
            ));
        }
        Ok(Some(assembled))
    }

    fn delete_secret(&self, account_key: &str) -> StoreResult<()> {
        let _guard = self
            .lock
            .write()
            .map_err(|_| StoreError::Keychain("chunked vault lock poisoned".to_string()))?;
        self.delete_key_and_chunks(account_key)?;
        if !account_key.contains(':') {
            self.delete_key_and_chunks(&format!("{account_key}:caldav-oauth"))?;
        }
        Ok(())
    }
}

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
        Ok(Arc::new(WindowsCredentialVault::new(
            KeyringCredentialVault::new()?,
        )))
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
