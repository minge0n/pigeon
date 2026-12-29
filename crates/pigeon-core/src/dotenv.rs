use std::io;
use std::path::{Path, PathBuf};

use crate::app_identity::{ACTIVE_BUNDLE_ID, locate_data_dir};

pub const DOTENV_FILE_NAME: &str = ".env";
pub const DATA_DIR_KEYS: [&str; 2] = ["PIGEON_DATA_DIR", "GPUI_MAIL_DATA_DIR"];

pub fn parse_dotenv(contents: &str) -> Vec<(String, String)> {
    contents.lines().filter_map(parse_dotenv_line).collect()
}

pub fn read_dotenv_file(path: &Path) -> io::Result<Option<Vec<(String, String)>>> {
    let contents = match std::fs::read_to_string(path) {
        Ok(contents) => contents,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err),
    };
    Ok(Some(parse_dotenv(&contents)))
}

pub fn extract_dotenv_line_key(line: &str) -> Option<&str> {
    let line = line.trim();
    if line.is_empty() || line.starts_with('#') {
        return None;
    }
    let line = line.strip_prefix("export ").unwrap_or(line);
    let (key, _) = line.split_once('=')?;
    let key = key.trim();
    let is_valid_key = !key.is_empty()
        && key
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || ch == '_');
    is_valid_key.then_some(key)
}

/// Returns the `.env` files to search in precedence order: `./.env`, then active `<data_dir>/.env`,
/// plus `<default_data_dir>/.env` when the bootstrap file itself redirected `PIGEON_DATA_DIR`.
pub fn default_dotenv_paths() -> Vec<PathBuf> {
    default_dotenv_paths_for(Path::new(DOTENV_FILE_NAME), |key| std::env::var(key).ok())
}

pub fn default_dotenv_paths_for(
    working_dir_dotenv: &Path,
    env_get: impl Fn(&str) -> Option<String>,
) -> Vec<PathBuf> {
    let mut paths = Vec::with_capacity(3);
    paths.push(working_dir_dotenv.to_path_buf());

    let default_data_dir = match non_empty_trimmed(env_get("HOME")) {
        Some(home) => locate_data_dir(Path::new(&home), ACTIVE_BUNDLE_ID),
        None => PathBuf::from(".pigeon-data"),
    };
    let bootstrap_dotenv = default_data_dir.join(DOTENV_FILE_NAME);

    let process_data_dir = DATA_DIR_KEYS
        .iter()
        .find_map(|key| non_empty_trimmed(env_get(key)));
    let working_dir_pairs = read_dotenv_file(working_dir_dotenv).ok().flatten();
    let working_dir_data_dir = working_dir_pairs.as_deref().and_then(first_data_dir_value);

    if let Some(chosen_dir) = process_data_dir.or(working_dir_data_dir) {
        push_unique(&mut paths, PathBuf::from(chosen_dir).join(DOTENV_FILE_NAME));
        return paths;
    }

    let bootstrap_redirect = read_dotenv_file(&bootstrap_dotenv)
        .ok()
        .flatten()
        .and_then(|pairs| first_data_dir_value(&pairs));
    if let Some(redirected_dir) = bootstrap_redirect {
        push_unique(
            &mut paths,
            PathBuf::from(redirected_dir).join(DOTENV_FILE_NAME),
        );
    }
    push_unique(&mut paths, bootstrap_dotenv);
    paths
}

pub fn resolve_env_key_from_dotenv_paths(key: &str, dotenv_paths: &[PathBuf]) -> Option<String> {
    for path in dotenv_paths {
        let Ok(Some(pairs)) = read_dotenv_file(path) else {
            continue;
        };
        if let Some(value) = pairs
            .into_iter()
            .filter(|(k, _)| k == key)
            .find_map(|(_, v)| non_empty_trimmed(Some(v)))
        {
            return Some(value);
        }
    }
    None
}

fn first_data_dir_value(pairs: &[(String, String)]) -> Option<String> {
    DATA_DIR_KEYS.iter().find_map(|key| {
        pairs
            .iter()
            .filter(|(k, _)| k == key)
            .find_map(|(_, v)| non_empty_trimmed(Some(v.clone())))
    })
}

fn push_unique(paths: &mut Vec<PathBuf>, candidate: PathBuf) {
    if !paths.iter().any(|existing| existing == &candidate) {
        paths.push(candidate);
    }
}

fn non_empty_trimmed(value: Option<String>) -> Option<String> {
    value.and_then(|raw| {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            None
        } else {
            Some(trimmed.to_string())
        }
    })
}

fn parse_dotenv_line(line: &str) -> Option<(String, String)> {
    let key = extract_dotenv_line_key(line)?;
    let trimmed = line.trim();
    let trimmed = trimmed.strip_prefix("export ").unwrap_or(trimmed);
    let (_, raw_value) = trimmed.split_once('=')?;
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
            Some('r') => out.push('\r'),
            Some('t') => out.push('\t'),
            Some('"') => out.push('"'),
            Some('\\') => out.push('\\'),
            Some(other) => {
                out.push('\\');
                out.push(other);
            }
            None => out.push('\\'),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::time::{SystemTime, UNIX_EPOCH};

    use super::{default_dotenv_paths_for, resolve_env_key_from_dotenv_paths};
    use crate::app_identity::{ACTIVE_BUNDLE_ID, locate_data_dir};
    use crate::ical::{Tz, detect_system_timezone_with_dotenv_paths};

    fn unique_temp_dir(label: &str) -> std::path::PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock")
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "pigeon-dotenv-test-{label}-{}-{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&path).expect("create temp dir");
        path
    }

    #[test]
    fn default_dotenv_paths_follows_bootstrap_redirect_and_resolves_tz() {
        let root = unique_temp_dir("redirect");
        let fake_home = root.join("home");
        let custom_dir = root.join("custom");
        let default_dir = locate_data_dir(&fake_home, ACTIVE_BUNDLE_ID);
        fs::create_dir_all(&default_dir).expect("mkdir default_dir");
        fs::create_dir_all(&custom_dir).expect("mkdir custom_dir");

        let escaped_custom_dir = custom_dir.display().to_string().replace('\\', "\\\\");
        fs::write(
            default_dir.join(".env"),
            format!("PIGEON_DATA_DIR=\"{escaped_custom_dir}\"\nTZ=\"UTC\"\n"),
        )
        .expect("write bootstrap .env");
        fs::write(custom_dir.join(".env"), "TZ=\"Asia/Tokyo\"\n").expect("write custom .env");

        let paths = default_dotenv_paths_for(&root.join("missing.env"), |key| {
            (key == "HOME").then(|| fake_home.to_string_lossy().into_owned())
        });
        assert_eq!(paths[1], custom_dir.join(".env"));
        assert_eq!(paths[2], default_dir.join(".env"));
        assert_eq!(
            resolve_env_key_from_dotenv_paths("TZ", &paths).as_deref(),
            Some("Asia/Tokyo")
        );
        if std::env::var_os("TZ").is_none() {
            assert_eq!(
                detect_system_timezone_with_dotenv_paths(&paths),
                Some(Tz::Asia__Tokyo)
            );
        }

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn unescape_double_quoted_preserves_windows_path_backslashes() {
        assert_eq!(
            super::unescape_double_quoted(r"C:\Users\Alice\AppData\Local\Pigeon"),
            r"C:\Users\Alice\AppData\Local\Pigeon"
        );
        assert_eq!(
            super::unescape_double_quoted(r"C:\\Users\\Alice\\temp\\new"),
            r"C:\Users\Alice\temp\new"
        );
    }
}
