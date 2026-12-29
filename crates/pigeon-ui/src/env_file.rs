use std::collections::HashMap;
use std::io;
use std::path::{Path, PathBuf};

use gpui::Global;
use pigeon_core::app_identity::{
    ACTIVE_BUNDLE_ID, PlatformEnv, locate_config_dir_from_env, locate_data_dir_from_env,
    resolve_and_migrate_data_dir_from_env,
};

pub const DATA_DIR_KEYS: [&str; 2] = ["PIGEON_DATA_DIR", "GPUI_MAIL_DATA_DIR"];
pub const MEMORY_VAULT_KEYS: [&str; 2] = ["PIGEON_MEMORY_VAULT", "GPUI_MAIL_MEMORY_VAULT"];
pub const QA_BACKGROUND_KEY: &str = "PIGEON_QA_BACKGROUND";
pub const QA_SCREENSHOT_KEY: &str = "PIGEON_QA_SCREENSHOT";
pub const DOTENV_FILE_NAME: &str = ".env";

/// Launch configuration merged from the process environment and `.env` files.
///
/// Every key is optional. Apps opened from Finder do not inherit shell exports, so `.env` files
/// fill in keys the process environment lacks. Earlier sources win; files never override the
/// process.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PigeonEnv {
    values: HashMap<String, String>,
}

impl Global for PigeonEnv {}

impl PigeonEnv {
    pub fn from_process() -> Self {
        Self {
            values: std::env::vars().collect(),
        }
    }

    pub fn from_pairs<'a>(pairs: impl IntoIterator<Item = (&'a str, &'a str)>) -> Self {
        Self {
            values: pairs
                .into_iter()
                .map(|(key, value)| (key.to_string(), value.to_string()))
                .collect(),
        }
    }

    /// Adds keys from the `.env` file at `path` that are unset or blank.
    /// Returns `Ok(false)` when the file does not exist.
    pub fn merge_file(&mut self, path: &Path) -> io::Result<bool> {
        let contents = match std::fs::read_to_string(path) {
            Ok(contents) => contents,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(false),
            Err(err) => return Err(err),
        };
        for (key, value) in parse_dotenv(&contents) {
            if self.get(&key).is_none() {
                self.values.insert(key, value);
            }
        }
        Ok(true)
    }

    pub fn get(&self, key: &str) -> Option<&str> {
        self.values
            .get(key)
            .map(|value| value.trim())
            .filter(|value| !value.is_empty())
    }

    fn first_of(&self, keys: &[&str]) -> Option<&str> {
        keys.iter().find_map(|key| self.get(key))
    }

    fn is_on(&self, keys: &[&str]) -> bool {
        self.first_of(keys)
            .is_some_and(|value| value == "1" || value.eq_ignore_ascii_case("true"))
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

    pub fn chosen_data_dir(&self) -> Option<PathBuf> {
        self.first_of(&DATA_DIR_KEYS).map(PathBuf::from)
    }

    pub fn data_dir(&self) -> PathBuf {
        if let Some(dir) = self.chosen_data_dir() {
            return dir;
        }
        locate_data_dir_from_env(self.platform_env(), ACTIVE_BUNDLE_ID)
            .unwrap_or_else(|| PathBuf::from(".pigeon-data"))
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
}

pub fn parse_dotenv(contents: &str) -> Vec<(String, String)> {
    contents.lines().filter_map(parse_dotenv_line).collect()
}

fn parse_dotenv_line(line: &str) -> Option<(String, String)> {
    let line = line.trim();
    if line.is_empty() || line.starts_with('#') {
        return None;
    }
    let line = line.strip_prefix("export ").unwrap_or(line);
    let (key, raw_value) = line.split_once('=')?;
    let key = key.trim();
    let is_valid_key = !key.is_empty()
        && key
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || ch == '_');
    if !is_valid_key {
        return None;
    }
    Some((key.to_string(), parse_dotenv_value(raw_value.trim())))
}

fn parse_dotenv_value(raw: &str) -> String {
    if let Some(inner) = raw.strip_prefix('"')
        && let Some(end) = find_closing_double_quote(inner)
    {
        return unescape_double_quoted(&inner[..end]);
    }
    if let Some(inner) = raw.strip_prefix('\'')
        && let Some(end) = inner.find('\'')
    {
        return inner[..end].to_string();
    }
    let without_comment = match raw.find(" #") {
        Some(pos) => &raw[..pos],
        None => raw,
    };
    without_comment.trim().to_string()
}

fn find_closing_double_quote(inner: &str) -> Option<usize> {
    let mut escaped = false;
    for (idx, ch) in inner.char_indices() {
        match ch {
            '\\' if !escaped => escaped = true,
            '"' if !escaped => return Some(idx),
            _ => escaped = false,
        }
    }
    None
}

fn unescape_double_quoted(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    let mut chars = value.chars();
    while let Some(ch) = chars.next() {
        if ch != '\\' {
            out.push(ch);
            continue;
        }
        match chars.next() {
            Some('n') => out.push('\n'),
            Some('t') => out.push('\t'),
            Some(other) => out.push(other),
            None => out.push('\\'),
        }
    }
    out
}
