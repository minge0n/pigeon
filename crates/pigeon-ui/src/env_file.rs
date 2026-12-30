use std::collections::{HashMap, HashSet};
use std::fmt;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
#[cfg(unix)]
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use gpui::Global;
use pigeon_connector::google_cal_oauth::{
    GoogleOAuthClientConfig, resolve_google_oauth_client_from_lookup,
};
use pigeon_connector::microsoft_graph::{
    MicrosoftOAuthClientConfig, resolve_microsoft_oauth_client_from_lookup,
};
use pigeon_core::app_identity::{
    ACTIVE_BUNDLE_ID, PlatformEnv, locate_config_dir_from_env, locate_data_dir_from_env,
    resolve_and_migrate_data_dir_from_env,
};
use pigeon_core::dotenv::{
    DATA_DIR_KEYS as CORE_DATA_DIR_KEYS, DOTENV_FILE_NAME as CORE_DOTENV_FILE_NAME,
    extract_dotenv_line_key, read_dotenv_file,
};
use pigeon_core::ical::{Tz, resolve_display_timezone_with_override, resolve_timezone};
use url::Url;

use crate::platform_text::host;

pub use pigeon_core::dotenv::parse_dotenv;

pub const DATA_DIR_KEYS: [&str; 2] = CORE_DATA_DIR_KEYS;
pub const MEMORY_VAULT_KEYS: [&str; 2] = ["PIGEON_MEMORY_VAULT", "GPUI_MAIL_MEMORY_VAULT"];
pub const QA_BACKGROUND_KEY: &str = "PIGEON_QA_BACKGROUND";
pub const QA_SCREENSHOT_KEY: &str = "PIGEON_QA_SCREENSHOT";
pub const DOTENV_FILE_NAME: &str = CORE_DOTENV_FILE_NAME;

static TMP_FILE_COUNTER: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ManagedEnvKey {
    DataDir,
    MemoryVault,
    GoogleClientId,
    GoogleClientSecret,
    MicrosoftClientId,
    MicrosoftClientSecret,
    UpdateFeedUrl,
    AlphaUpdateFeedUrl,
    RustLog,
    TimeZone,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ManagedEnvValueKind {
    Path,
    Bool,
    Text,
    Secret,
    HttpsUrl,
    Timezone,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EnvValueSource {
    ProcessEnv,
    WorkingDirDotEnv,
    ManagedEnvFile,
    CompiledDefault,
    Unset,
}

impl EnvValueSource {
    pub const fn is_externally_overridden(self) -> bool {
        matches!(self, Self::ProcessEnv | Self::WorkingDirDotEnv)
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::ProcessEnv => "Environment variable",
            Self::WorkingDirDotEnv => "Working directory .env",
            Self::ManagedEnvFile => "Managed .env",
            Self::CompiledDefault => "Build default",
            Self::Unset => "Default",
        }
    }
}

impl ManagedEnvKey {
    pub const ALL: [Self; 10] = [
        Self::DataDir,
        Self::MemoryVault,
        Self::GoogleClientId,
        Self::GoogleClientSecret,
        Self::MicrosoftClientId,
        Self::MicrosoftClientSecret,
        Self::UpdateFeedUrl,
        Self::AlphaUpdateFeedUrl,
        Self::RustLog,
        Self::TimeZone,
    ];

    pub const fn env_name(self) -> &'static str {
        match self {
            Self::DataDir => "PIGEON_DATA_DIR",
            Self::MemoryVault => "PIGEON_MEMORY_VAULT",
            Self::GoogleClientId => "PIGEON_GOOGLE_CLIENT_ID",
            Self::GoogleClientSecret => "PIGEON_GOOGLE_CLIENT_SECRET",
            Self::MicrosoftClientId => "PIGEON_MICROSOFT_CLIENT_ID",
            Self::MicrosoftClientSecret => "PIGEON_MICROSOFT_CLIENT_SECRET",
            Self::UpdateFeedUrl => "PIGEON_UPDATE_FEED_URL",
            Self::AlphaUpdateFeedUrl => "PIGEON_ALPHA_UPDATE_FEED_URL",
            Self::RustLog => "RUST_LOG",
            Self::TimeZone => "TZ",
        }
    }

    pub const fn legacy_env_names(self) -> &'static [&'static str] {
        match self {
            Self::DataDir => &["GPUI_MAIL_DATA_DIR"],
            Self::MemoryVault => &["GPUI_MAIL_MEMORY_VAULT"],
            Self::GoogleClientId => &["PIGEON_GOOGLE_CALENDAR_CLIENT_ID"],
            Self::GoogleClientSecret => &["PIGEON_GOOGLE_CALENDAR_CLIENT_SECRET"],
            _ => &[],
        }
    }

    /// The names of this key, from the one that counts most. A legacy Google client ID signs in
    /// with the legacy secret, so that secret comes first until there is a current ID.
    fn names(self, is_set: impl Fn(&str) -> bool) -> Vec<&'static str> {
        let mut names = vec![self.env_name()];
        names.extend(self.legacy_env_names());
        let client = Self::GoogleClientId;
        let has_legacy_client =
            !is_set(client.env_name()) && client.legacy_env_names().iter().any(|name| is_set(name));
        if self == Self::GoogleClientSecret && has_legacy_client {
            names.reverse();
        }
        names
    }

    pub const fn kind(self) -> ManagedEnvValueKind {
        match self {
            Self::DataDir => ManagedEnvValueKind::Path,
            Self::MemoryVault => ManagedEnvValueKind::Bool,
            Self::GoogleClientId | Self::MicrosoftClientId | Self::RustLog => {
                ManagedEnvValueKind::Text
            }
            Self::GoogleClientSecret | Self::MicrosoftClientSecret => ManagedEnvValueKind::Secret,
            Self::UpdateFeedUrl | Self::AlphaUpdateFeedUrl => ManagedEnvValueKind::HttpsUrl,
            Self::TimeZone => ManagedEnvValueKind::Timezone,
        }
    }

    pub const fn is_secret(self) -> bool {
        matches!(self.kind(), ManagedEnvValueKind::Secret)
    }

    pub const fn is_bootstrap_only(self) -> bool {
        matches!(self, Self::DataDir)
    }

    pub const fn requires_restart(self) -> bool {
        matches!(
            self,
            Self::DataDir
                | Self::MemoryVault
                | Self::UpdateFeedUrl
                | Self::AlphaUpdateFeedUrl
                | Self::RustLog
                | Self::TimeZone
        )
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::DataDir => "Custom data folder",
            Self::MemoryVault => "Keep passwords in memory only",
            Self::GoogleClientId => "Google client ID",
            Self::GoogleClientSecret => "Google client secret",
            Self::MicrosoftClientId => "Microsoft client ID",
            Self::MicrosoftClientSecret => "Microsoft client secret",
            Self::UpdateFeedUrl => "Stable update feed URL",
            Self::AlphaUpdateFeedUrl => "Alpha update feed URL",
            Self::RustLog => "Log filter",
            Self::TimeZone => "Display time zone",
        }
    }

    pub const fn description(self) -> &'static str {
        match self {
            Self::DataDir => {
                "Where Pigeon keeps mail and attachments, starting with the next launch"
            }
            Self::MemoryVault => {
                concat!(
                    "Pigeon forgets passwords and sign-ins when it quits. Turn this on only while the ",
                    host!(system_vault),
                    " is locked or unavailable."
                )
            }
            Self::GoogleClientId => "For signing in to Gmail and Google Calendar",
            Self::GoogleClientSecret => "Belongs to the Google client ID",
            Self::MicrosoftClientId => "For signing in to Outlook and Microsoft 365",
            Self::MicrosoftClientSecret => {
                "Optional — not needed for standard PKCE public desktop clients"
            }
            Self::UpdateFeedUrl => "Where Pigeon looks for stable versions",
            Self::AlphaUpdateFeedUrl => "Where Pigeon looks for alpha versions",
            Self::RustLog => "How much Pigeon writes to its log, such as pigeon_connector=debug",
            Self::TimeZone => concat!(
                "Shows dates and times in this zone instead of the one of your ",
                host!(computer)
            ),
        }
    }

    pub const fn placeholder(self) -> &'static str {
        match self {
            Self::DataDir => host!(data_folder_example),
            Self::MemoryVault => "0 or 1",
            Self::GoogleClientId => "1234567890-example",
            Self::GoogleClientSecret => "Paste the client secret",
            Self::MicrosoftClientId => "00000000-0000-0000-0000-000000000000",
            Self::MicrosoftClientSecret => "Optional",
            Self::UpdateFeedUrl => "https://example.com/pigeon/releases.json",
            Self::AlphaUpdateFeedUrl => "https://example.com/pigeon/alpha.json",
            Self::RustLog => "info",
            Self::TimeZone => "Asia/Seoul",
        }
    }

    pub fn from_env_name(name: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|key| key.env_name() == name || key.legacy_env_names().contains(&name))
    }

    pub fn compiled_default(self) -> Option<&'static str> {
        let (current, legacy) = match self {
            Self::GoogleClientId => (
                option_env!("PIGEON_GOOGLE_CLIENT_ID"),
                option_env!("PIGEON_GOOGLE_CALENDAR_CLIENT_ID"),
            ),
            Self::GoogleClientSecret => (
                option_env!("PIGEON_GOOGLE_CLIENT_SECRET"),
                option_env!("PIGEON_GOOGLE_CALENDAR_CLIENT_SECRET"),
            ),
            Self::MicrosoftClientId => (option_env!("PIGEON_MICROSOFT_CLIENT_ID"), None),
            Self::MicrosoftClientSecret => (option_env!("PIGEON_MICROSOFT_CLIENT_SECRET"), None),
            _ => (None, None),
        };
        let values = [current, legacy].into_iter().flatten().map(str::trim);
        values.into_iter().find(|value| !value.is_empty())
    }

    /// Whether a legacy name of this key says nothing in a file where `is_set` tells which keys
    /// have a value under their current name. A legacy Google client ID signs in with the legacy
    /// secret, so that secret counts until there is a current ID.
    fn overrides_legacy_names(self, is_set: impl Fn(Self) -> bool) -> bool {
        is_set(self) && (self != Self::GoogleClientSecret || is_set(Self::GoogleClientId))
    }

    pub fn validate_value(self, raw: &str) -> Result<Option<String>, ManagedEnvError> {
        if raw.contains('\n') || raw.contains('\r') || raw.contains('\0') {
            return Err(ManagedEnvError::InvalidControlChars { key: self });
        }
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Ok(None);
        }
        match self.kind() {
            ManagedEnvValueKind::Bool => {
                if trimmed == "1"
                    || trimmed.eq_ignore_ascii_case("true")
                    || trimmed.eq_ignore_ascii_case("yes")
                    || trimmed.eq_ignore_ascii_case("on")
                {
                    Ok(Some("1".to_string()))
                } else if trimmed == "0"
                    || trimmed.eq_ignore_ascii_case("false")
                    || trimmed.eq_ignore_ascii_case("no")
                    || trimmed.eq_ignore_ascii_case("off")
                {
                    Ok(Some("0".to_string()))
                } else {
                    Err(ManagedEnvError::InvalidValue {
                        key: self,
                        reason: "must be 0 or 1".to_string(),
                    })
                }
            }
            ManagedEnvValueKind::HttpsUrl => {
                let parsed = Url::parse(trimmed).map_err(|err| ManagedEnvError::InvalidValue {
                    key: self,
                    reason: format!("invalid URL: {err}"),
                })?;
                if parsed.scheme() != "https" || parsed.host_str().is_none() {
                    return Err(ManagedEnvError::InvalidValue {
                        key: self,
                        reason: "must be an https:// URL".to_string(),
                    });
                }
                Ok(Some(trimmed.to_string()))
            }
            ManagedEnvValueKind::Timezone => {
                let candidate = trimmed.trim_start_matches(':');
                if resolve_timezone(candidate).is_none() {
                    return Err(ManagedEnvError::InvalidValue {
                        key: self,
                        reason: format!("unknown IANA time zone '{trimmed}'"),
                    });
                }
                Ok(Some(trimmed.to_string()))
            }
            ManagedEnvValueKind::Path => {
                if !Path::new(trimmed).is_absolute() {
                    return Err(ManagedEnvError::InvalidValue {
                        key: self,
                        reason: "must be an absolute path".to_string(),
                    });
                }
                Ok(Some(trimmed.to_string()))
            }
            ManagedEnvValueKind::Text | ManagedEnvValueKind::Secret => {
                Ok(Some(trimmed.to_string()))
            }
        }
    }
}

#[derive(Clone, PartialEq, Eq)]
pub struct ManagedEnvEntry {
    pub key: ManagedEnvKey,
    pub effective_value: Option<String>,
    pub source: EnvValueSource,
    pub managed_file_value: Option<String>,
    pub target_path: PathBuf,
}

impl fmt::Debug for ManagedEnvEntry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fn display_value(is_secret: bool, value: &Option<String>) -> Option<&str> {
            if is_secret {
                value.as_ref().map(|_| "[REDACTED]")
            } else {
                value.as_deref()
            }
        }
        let is_secret = self.key.is_secret();
        f.debug_struct("ManagedEnvEntry")
            .field("key", &self.key)
            .field(
                "effective_value",
                &display_value(is_secret, &self.effective_value),
            )
            .field("source", &self.source)
            .field(
                "managed_file_value",
                &display_value(is_secret, &self.managed_file_value),
            )
            .field("target_path", &self.target_path)
            .finish()
    }
}

#[derive(Debug)]
pub enum ManagedEnvError {
    InvalidControlChars { key: ManagedEnvKey },
    InvalidValue { key: ManagedEnvKey, reason: String },
    Io { path: PathBuf, source: io::Error },
}

impl fmt::Display for ManagedEnvError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidControlChars { key } => write!(
                f,
                "{} cannot contain line breaks or NUL characters",
                key.env_name()
            ),
            Self::InvalidValue { key, reason } => write!(f, "{} {reason}", key.env_name()),
            Self::Io { path, source } => {
                write!(f, "could not update {}: {source}", path.display())
            }
        }
    }
}

impl std::error::Error for ManagedEnvError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io { source, .. } => Some(source),
            _ => None,
        }
    }
}

/// Launch configuration merged from the process environment and `.env` files.
///
/// Every key is optional. Apps opened from Finder do not inherit shell exports, so `.env` files
/// fill in keys the process environment lacks. Earlier sources win; files never override the
/// process.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct PigeonEnv {
    process_values: HashMap<String, String>,
    values: HashMap<String, String>,
    sources: HashMap<String, EnvValueSource>,
    working_dir_env_path: Option<PathBuf>,
}

fn is_secret_env_name(name: &str) -> bool {
    if ManagedEnvKey::ALL.into_iter().any(|key| {
        key.is_secret() && (key.env_name() == name || key.legacy_env_names().contains(&name))
    }) {
        return true;
    }
    let upper = name.to_ascii_uppercase();
    upper.ends_with("_CLIENT_SECRET")
        || upper.ends_with("_SECRET")
        || upper.ends_with("_API_KEY")
        || upper.ends_with("_TOKEN")
        || upper.ends_with("_PASSWORD")
}

struct RedactedEnvMap<'a>(&'a HashMap<String, String>);

impl fmt::Debug for RedactedEnvMap<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut map = f.debug_map();
        for (key, value) in self.0 {
            if is_secret_env_name(key) {
                map.entry(key, &"[REDACTED]");
            } else {
                map.entry(key, value);
            }
        }
        map.finish()
    }
}

impl fmt::Debug for PigeonEnv {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PigeonEnv")
            .field("process_values", &RedactedEnvMap(&self.process_values))
            .field("values", &RedactedEnvMap(&self.values))
            .field("sources", &self.sources)
            .field("working_dir_env_path", &self.working_dir_env_path)
            .finish()
    }
}

impl Global for PigeonEnv {}

impl PigeonEnv {
    pub fn from_process() -> Self {
        Self::from_owned_process_map(std::env::vars().collect())
    }

    pub fn from_pairs<'a>(pairs: impl IntoIterator<Item = (&'a str, &'a str)>) -> Self {
        let map = pairs
            .into_iter()
            .map(|(key, value)| (key.to_string(), value.to_string()))
            .collect();
        Self::from_owned_process_map(map)
    }

    fn from_owned_process_map(process_values: HashMap<String, String>) -> Self {
        let mut sources = HashMap::new();
        for (key, value) in &process_values {
            if !value.trim().is_empty() {
                sources.insert(key.clone(), EnvValueSource::ProcessEnv);
            }
        }
        Self {
            values: process_values.clone(),
            process_values,
            sources,
            working_dir_env_path: None,
        }
    }

    /// Adds keys from the `.env` file at `path` that are unset or blank.
    /// Returns `Ok(false)` when the file does not exist.
    pub fn merge_file(&mut self, path: &Path) -> io::Result<bool> {
        self.merge_file_with_source(path, EnvValueSource::ManagedEnvFile)
    }

    pub fn merge_file_with_source(
        &mut self,
        path: &Path,
        source: EnvValueSource,
    ) -> io::Result<bool> {
        if source == EnvValueSource::WorkingDirDotEnv {
            self.working_dir_env_path = Some(path.to_path_buf());
        }
        let Some(pairs) = read_dotenv_file(path)? else {
            return Ok(false);
        };
        self.merge_pairs(pairs, source);
        Ok(true)
    }

    fn merge_pairs(&mut self, pairs: Vec<(String, String)>, source: EnvValueSource) {
        for (key, value) in pairs {
            if self.get(&key).is_none() && !value.trim().is_empty() {
                self.values.insert(key.clone(), value);
                self.sources.insert(key, source);
            }
        }
    }

    /// Merges the bootstrap `<default_data_dir>/.env` and, when `PIGEON_DATA_DIR` redirects to
    /// another directory, also merges `<custom_data_dir>/.env`.
    pub fn merge_managed_files(&mut self) -> io::Result<()> {
        let bootstrap_env = self.default_data_dir_env_path();
        if self.chosen_data_dir().is_some() {
            let active_env = self.data_dir_env_path();
            self.merge_file_with_source(&active_env, EnvValueSource::ManagedEnvFile)?;
            return Ok(());
        }

        let bootstrap_pairs = read_dotenv_file(&bootstrap_env)?;
        if let Some(pairs) = bootstrap_pairs {
            for data_dir_key in DATA_DIR_KEYS {
                if let Some((_, value)) = pairs
                    .iter()
                    .find(|(k, v)| k == data_dir_key && !v.trim().is_empty())
                {
                    self.values.insert(data_dir_key.to_string(), value.clone());
                    self.sources
                        .insert(data_dir_key.to_string(), EnvValueSource::ManagedEnvFile);
                    break;
                }
            }

            let active_env = self.data_dir_env_path();
            if active_env != bootstrap_env {
                self.merge_file_with_source(&active_env, EnvValueSource::ManagedEnvFile)?;
            }
            self.merge_pairs(pairs, EnvValueSource::ManagedEnvFile);
        }
        Ok(())
    }

    pub fn reloaded(&self) -> io::Result<Self> {
        let mut next = Self::from_owned_process_map(self.process_values.clone());
        if let Some(working_dir_env) = &self.working_dir_env_path {
            next.merge_file_with_source(working_dir_env, EnvValueSource::WorkingDirDotEnv)?;
        }
        next.merge_managed_files()?;
        Ok(next)
    }

    pub fn get(&self, key: &str) -> Option<&str> {
        self.values
            .get(key)
            .map(|value| value.trim())
            .filter(|value| !value.is_empty())
    }

    pub fn source_of(&self, key: ManagedEnvKey) -> EnvValueSource {
        let mut names = self.names_of(key).into_iter();
        if let Some(name) = names.find(|name| self.is_set(name)) {
            let source = self.sources.get(name).copied();
            return source.unwrap_or(EnvValueSource::ProcessEnv);
        }
        if key.compiled_default().is_some() {
            EnvValueSource::CompiledDefault
        } else {
            EnvValueSource::Unset
        }
    }

    pub fn effective_value(&self, key: ManagedEnvKey) -> Option<String> {
        self.first_of(&self.names_of(key))
            .map(str::to_owned)
            .or_else(|| key.compiled_default().map(str::to_owned))
    }

    fn is_set(&self, name: &str) -> bool {
        self.get(name).is_some()
    }

    fn names_of(&self, key: ManagedEnvKey) -> Vec<&'static str> {
        key.names(|name| self.is_set(name))
    }

    /// The value of `key` in one file, under the name that counts for all of them together.
    fn value_in(&self, file: &HashMap<String, String>, key: ManagedEnvKey) -> Option<String> {
        let mut names = self.names_of(key).into_iter();
        names.find_map(|name| file.get(name).cloned())
    }

    fn first_of(&self, keys: &[&str]) -> Option<&str> {
        keys.iter().find_map(|key| self.get(key))
    }

    fn is_on(&self, keys: &[&str]) -> bool {
        self.first_of(keys).is_some_and(is_switched_on)
    }

    pub fn keeps_secrets_in_memory(&self) -> bool {
        self.is_on(&MEMORY_VAULT_KEYS)
    }

    /// See [`crate::windows::BackgroundQa`].
    pub fn runs_background_qa(&self) -> bool {
        self.is_on(&[QA_BACKGROUND_KEY])
    }

    /// See [`crate::windows::ScreenshotQa`].
    pub fn takes_qa_screenshots(&self) -> bool {
        self.is_on(&[QA_SCREENSHOT_KEY])
    }

    pub fn home_dir(&self) -> Option<&Path> {
        #[cfg(windows)]
        let keys: &[&str] = &["USERPROFILE", "HOME"];
        #[cfg(not(windows))]
        let keys: &[&str] = &["HOME"];
        self.first_of(keys).map(Path::new)
    }

    fn platform_env(&self) -> PlatformEnv<'_> {
        PlatformEnv {
            home: self.get("HOME"),
            user_profile: self.get("USERPROFILE"),
            local_app_data: self.get("LOCALAPPDATA"),
            app_data: self.get("APPDATA"),
            xdg_data_home: self.get("XDG_DATA_HOME"),
            xdg_config_home: self.get("XDG_CONFIG_HOME"),
        }
    }

    /// Shortens paths under the home folder to `~`.
    pub fn display_path(&self, path: &Path) -> String {
        match self
            .home_dir()
            .and_then(|home| path.strip_prefix(home).ok())
        {
            Some(rest) => format!("~/{}", rest.display()),
            None => path.display().to_string(),
        }
    }

    /// Undoes [`Self::display_path`], because only a shell knows what `~` means.
    pub fn expand_home(&self, path: &str) -> String {
        let rest = path
            .strip_prefix('~')
            .filter(|rest| rest.is_empty() || rest.starts_with('/'));
        match (self.get("HOME"), rest) {
            (Some(home), Some(rest)) => format!("{}{rest}", home.trim_end_matches('/')),
            _ => path.to_string(),
        }
    }

    pub fn chosen_data_dir(&self) -> Option<PathBuf> {
        self.first_of(&DATA_DIR_KEYS).map(PathBuf::from)
    }

    pub fn default_data_dir(&self) -> PathBuf {
        locate_data_dir_from_env(self.platform_env(), ACTIVE_BUNDLE_ID)
            .unwrap_or_else(|| PathBuf::from(".pigeon-data"))
    }

    pub fn default_data_dir_env_path(&self) -> PathBuf {
        self.default_data_dir().join(DOTENV_FILE_NAME)
    }

    pub fn data_dir(&self) -> PathBuf {
        if let Some(dir) = self.chosen_data_dir() {
            return dir;
        }
        self.default_data_dir()
    }

    pub fn config_dir(&self) -> PathBuf {
        if let Some(dir) = self.chosen_data_dir() {
            return dir;
        }
        locate_config_dir_from_env(self.platform_env(), ACTIVE_BUNDLE_ID)
            .unwrap_or_else(|| self.data_dir())
    }

    /// Brings data saved under an earlier bundle identifier into the current folder. After a
    /// failure, [`Self::data_dir`] keeps returning the old folder. A folder chosen with
    /// `$PIGEON_DATA_DIR` never moves.
    pub fn migrate_data_dir(&self) -> io::Result<()> {
        if self.chosen_data_dir().is_some() {
            return Ok(());
        }
        resolve_and_migrate_data_dir_from_env(self.platform_env()).map(|_| ())
    }

    pub fn data_dir_env_path(&self) -> PathBuf {
        self.data_dir().join(DOTENV_FILE_NAME)
    }

    pub fn config_dir_env_path(&self) -> PathBuf {
        self.config_dir().join(DOTENV_FILE_NAME)
    }

    pub fn target_env_path_for(&self, key: ManagedEnvKey) -> PathBuf {
        if key.is_bootstrap_only() {
            self.default_data_dir_env_path()
        } else {
            self.data_dir_env_path()
        }
    }

    /// A folder that was chosen outside of the managed files has a `.env` of its own, and the
    /// bootstrap one is not read.
    fn reads_bootstrap_env(&self) -> bool {
        !self
            .source_of(ManagedEnvKey::DataDir)
            .is_externally_overridden()
    }

    /// Where the data folder is once `updates` are saved.
    fn data_dir_after(&self, updates: &[(ManagedEnvKey, Option<String>)]) -> PathBuf {
        let mut updates = updates.iter().rev();
        match updates.find(|(key, _)| *key == ManagedEnvKey::DataDir) {
            Some((_, chosen)) if self.reads_bootstrap_env() => chosen
                .as_ref()
                .map_or_else(|| self.default_data_dir(), PathBuf::from),
            _ => self.data_dir(),
        }
    }

    pub fn managed_entries(&self) -> Vec<ManagedEnvEntry> {
        let bootstrap_path = self.default_data_dir_env_path();
        let active_path = self.data_dir_env_path();
        let bootstrap_map = read_dotenv_map(&bootstrap_path);
        let active_map = if active_path == bootstrap_path {
            bootstrap_map.clone()
        } else {
            read_dotenv_map(&active_path)
        };

        ManagedEnvKey::ALL
            .into_iter()
            .map(|key| {
                let target_path = if key.is_bootstrap_only() {
                    bootstrap_path.clone()
                } else {
                    active_path.clone()
                };
                let managed_file_value = if key.is_bootstrap_only() {
                    self.value_in(&bootstrap_map, key)
                } else {
                    self.value_in(&active_map, key).or_else(|| {
                        let inherited = self.value_in(&bootstrap_map, key);
                        inherited.filter(|_| self.reads_bootstrap_env())
                    })
                };
                ManagedEnvEntry {
                    key,
                    effective_value: self.effective_value(key),
                    source: self.source_of(key),
                    managed_file_value,
                    target_path,
                }
            })
            .collect()
    }

    pub fn save_managed_updates(
        &self,
        updates: &[(ManagedEnvKey, Option<String>)],
    ) -> Result<Self, ManagedEnvError> {
        let mut validated = Vec::with_capacity(updates.len());
        for (key, raw_value) in updates {
            let normalized = match raw_value {
                Some(raw) => key.validate_value(raw)?,
                None => None,
            };
            validated.push((*key, normalized));
        }

        let bootstrap_path = self.default_data_dir_env_path();
        let active_path = self.data_dir_after(&validated).join(DOTENV_FILE_NAME);

        if bootstrap_path == active_path {
            update_managed_dotenv_file(&active_path, &validated)?;
        } else {
            let inherited = match self.reads_bootstrap_env() {
                true => read_dotenv_map(&bootstrap_path),
                false => HashMap::new(),
            };
            let (mut bootstrap_updates, active_updates): (Vec<_>, Vec<_>) = validated
                .into_iter()
                .partition(|(key, _)| key.is_bootstrap_only());
            let cleared = active_updates.iter().filter(|(key, value)| {
                value.is_none() && self.value_in(&inherited, *key).is_some()
            });
            bootstrap_updates.extend(cleared.cloned());
            // The bootstrap file goes last: it points to the other one.
            if !active_updates.is_empty() {
                update_managed_dotenv_file(&active_path, &active_updates)?;
            }
            if !bootstrap_updates.is_empty() {
                update_managed_dotenv_file(&bootstrap_path, &bootstrap_updates)?;
            }
        }

        self.reloaded().map_err(|source| ManagedEnvError::Io {
            path: active_path,
            source,
        })
    }

    pub fn google_oauth_client(&self) -> Option<GoogleOAuthClientConfig> {
        resolve_google_oauth_client_from_lookup(None, |key| self.get(key).map(str::to_owned))
    }

    pub fn microsoft_oauth_client(&self) -> Option<MicrosoftOAuthClientConfig> {
        resolve_microsoft_oauth_client_from_lookup(None, |key| self.get(key).map(str::to_owned))
    }

    pub fn display_timezone(&self, primary_calendar_tz: Option<&str>) -> Tz {
        resolve_display_timezone_with_override(self.get("TZ"), primary_calendar_tz)
    }

    pub fn configured_timezone(&self) -> Option<Tz> {
        self.get("TZ")
            .map(|raw| raw.trim().trim_start_matches(':'))
            .and_then(resolve_timezone)
    }
}

/// Atomically updates managed keys in a `.env` file while preserving comments, blank lines, and
/// unknown keys. Lines with a legacy name go once a current name overrides them. Enforces `0600` file permissions on Unix and requires no database or Keychain.
pub fn update_managed_dotenv_file(
    path: &Path,
    updates: &[(ManagedEnvKey, Option<String>)],
) -> Result<(), ManagedEnvError> {
    let mut normalized_order = Vec::with_capacity(updates.len());
    let mut desired: HashMap<&'static str, Option<String>> = HashMap::new();
    for (key, raw_value) in updates {
        let normalized = match raw_value {
            Some(raw) => key.validate_value(raw)?,
            None => None,
        };
        let env_name = key.env_name();
        if !desired.contains_key(env_name) {
            normalized_order.push(env_name);
        }
        desired.insert(env_name, normalized);
    }

    let existing = match fs::read_to_string(path) {
        Ok(contents) => contents,
        Err(err) if err.kind() == io::ErrorKind::NotFound => String::new(),
        Err(source) => {
            return Err(ManagedEnvError::Io {
                path: path.to_path_buf(),
                source,
            });
        }
    };

    let mut emitted = HashSet::new();
    let mut output_lines = Vec::new();
    for line in existing.lines() {
        let key_name = extract_dotenv_line_key(line)
            .and_then(ManagedEnvKey::from_env_name)
            .map(ManagedEnvKey::env_name);
        if let Some(key_name) = key_name
            && let Some(target_value) = desired.get(key_name)
        {
            if let Some(val) = target_value
                && emitted.insert(key_name)
            {
                output_lines.push(format_dotenv_assignment(key_name, val));
            }
            continue;
        }
        output_lines.push(line.to_string());
    }

    for env_name in normalized_order {
        if let Some(Some(val)) = desired.get(env_name)
            && emitted.insert(env_name)
        {
            output_lines.push(format_dotenv_assignment(env_name, val));
        }
    }

    drop_overridden_lines(&mut output_lines);
    let mut rendered = output_lines.join("\n");
    if !rendered.is_empty() {
        rendered.push('\n');
    }

    write_atomic_private_file(path, rendered.as_bytes()).map_err(|source| ManagedEnvError::Io {
        path: path.to_path_buf(),
        source,
    })
}

fn drop_overridden_lines(lines: &mut Vec<String>) {
    let values = parse_dotenv(&lines.join("\n"));
    let is_set = |key: ManagedEnvKey| {
        let mut values = values.iter();
        values.any(|(name, value)| name == key.env_name() && !value.trim().is_empty())
    };
    lines.retain(|line| {
        let Some(name) = extract_dotenv_line_key(line) else {
            return true;
        };
        let key = ManagedEnvKey::from_env_name(name).filter(|key| key.env_name() != name);
        !key.is_some_and(|key| key.overrides_legacy_names(is_set))
    });
}

pub(crate) fn is_switched_on(value: &str) -> bool {
    value == "1" || value.eq_ignore_ascii_case("true")
}

fn format_dotenv_assignment(key: &str, value: &str) -> String {
    let mut escaped = String::with_capacity(value.len() + 2);
    escaped.push('"');
    for ch in value.chars() {
        match ch {
            '\\' => escaped.push_str("\\\\"),
            '"' => escaped.push_str("\\\""),
            other => escaped.push(other),
        }
    }
    escaped.push('"');
    format!("{key}={escaped}")
}

fn write_atomic_private_file(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let parent = match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    };
    if !parent.exists() {
        fs::create_dir_all(parent)?;
        #[cfg(unix)]
        fs::set_permissions(parent, fs::Permissions::from_mode(0o700))?;
    }

    let seq = TMP_FILE_COUNTER.fetch_add(1, Ordering::Relaxed);
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or(DOTENV_FILE_NAME);
    let tmp_path = parent.join(format!(".{file_name}.tmp.{}.{seq}", std::process::id()));

    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    options.mode(0o600);

    let mut file = options.open(&tmp_path)?;
    let write_result = (|| -> io::Result<()> {
        #[cfg(unix)]
        file.set_permissions(fs::Permissions::from_mode(0o600))?;
        file.write_all(bytes)?;
        file.sync_all()?;
        Ok(())
    })();
    drop(file);

    if let Err(err) = write_result {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }

    if let Err(err) = fs::rename(&tmp_path, path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }
    Ok(())
}

fn read_dotenv_map(path: &Path) -> HashMap<String, String> {
    let Ok(Some(pairs)) = read_dotenv_file(path) else {
        return HashMap::new();
    };
    let mut map = HashMap::new();
    for (key, value) in pairs {
        if !value.trim().is_empty() {
            map.insert(key, value);
        }
    }
    map
}
