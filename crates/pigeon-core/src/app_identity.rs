use std::fs::{self, Metadata};
use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

/// The bundle identifier of builds that do not set `PIGEON_BUNDLE_ID`. The packaging script reads
/// its own default from this line.
pub const DEFAULT_BUNDLE_ID: &str = "me.mingeon.pigeon";

/// The identifier this build was compiled for. It names the data folder and the Keychain service.
pub const ACTIVE_BUNDLE_ID: &str = match option_env!("PIGEON_BUNDLE_ID") {
    Some(bundle_id) if !bundle_id.is_empty() => bundle_id,
    _ => DEFAULT_BUNDLE_ID,
};

/// Identifiers of earlier releases, whose data and passwords this build takes over.
pub const LEGACY_BUNDLE_IDS: &[&str] = &["com.fastractive.pigeon"];

/// Identifiers that an update may carry, so the updater can cross the rename.
pub const TRUSTED_BUNDLE_IDS: &[&str] = &[DEFAULT_BUNDLE_ID, LEGACY_BUNDLE_IDS[0]];

const DATABASE_FILES: [&str; 2] = ["pim.sqlite3", "pim.sqlite3-wal"];
const MAX_COPY_ATTEMPTS: usize = 3;

pub fn keychain_service_for(bundle_id: &str) -> String {
    format!("{bundle_id}.credentials")
}

pub fn legacy_bundle_ids_of(bundle_id: &str) -> impl Iterator<Item = &'static str> {
    LEGACY_BUNDLE_IDS
        .iter()
        .copied()
        .filter(move |legacy| *legacy != bundle_id)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DataDirPlatform {
    MacOs,
    Windows,
    Linux,
}

impl DataDirPlatform {
    pub const fn current() -> Self {
        #[cfg(target_os = "macos")]
        {
            Self::MacOs
        }
        #[cfg(target_os = "windows")]
        {
            Self::Windows
        }
        #[cfg(not(any(target_os = "macos", target_os = "windows")))]
        {
            Self::Linux
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PlatformEnv<'a> {
    pub home: Option<&'a str>,
    pub user_profile: Option<&'a str>,
    pub local_app_data: Option<&'a str>,
    pub app_data: Option<&'a str>,
    pub xdg_data_home: Option<&'a str>,
    pub xdg_config_home: Option<&'a str>,
}

fn non_empty(value: Option<&str>) -> Option<&str> {
    value.map(str::trim).filter(|value| !value.is_empty())
}

// Per XDG Base Directory Specification, relative paths must be ignored.
fn absolute_xdg_dir(value: Option<&str>) -> Option<PathBuf> {
    non_empty(value)
        .filter(|path| path.starts_with('/'))
        .map(PathBuf::from)
}

fn data_root_for_home(platform: DataDirPlatform, home_dir: &Path) -> PathBuf {
    match platform {
        DataDirPlatform::MacOs => home_dir.join("Library").join("Application Support"),
        DataDirPlatform::Windows => home_dir.join("AppData").join("Local"),
        DataDirPlatform::Linux => home_dir.join(".local").join("share"),
    }
}

pub fn app_data_root_for_platform(
    platform: DataDirPlatform,
    env: PlatformEnv<'_>,
) -> Option<PathBuf> {
    match platform {
        DataDirPlatform::MacOs => {
            non_empty(env.home).map(|home| data_root_for_home(platform, Path::new(home)))
        }
        DataDirPlatform::Windows => {
            non_empty(env.local_app_data)
                .map(PathBuf::from)
                .or_else(|| {
                    non_empty(env.user_profile)
                        .or_else(|| non_empty(env.home))
                        .map(|home| data_root_for_home(platform, Path::new(home)))
                })
        }
        DataDirPlatform::Linux => absolute_xdg_dir(env.xdg_data_home).or_else(|| {
            non_empty(env.home).map(|home| data_root_for_home(platform, Path::new(home)))
        }),
    }
}

pub fn app_config_dir_for_platform(
    platform: DataDirPlatform,
    env: PlatformEnv<'_>,
    bundle_id: &str,
) -> Option<PathBuf> {
    let root = match platform {
        DataDirPlatform::MacOs => app_data_root_for_platform(platform, env)?,
        DataDirPlatform::Windows => non_empty(env.app_data)
            .or_else(|| non_empty(env.local_app_data))
            .map(PathBuf::from)
            .or_else(|| {
                non_empty(env.user_profile)
                    .or_else(|| non_empty(env.home))
                    .map(|home| Path::new(home).join("AppData").join("Roaming"))
            })?,
        DataDirPlatform::Linux => absolute_xdg_dir(env.xdg_config_home)
            .or_else(|| non_empty(env.home).map(|home| Path::new(home).join(".config")))?,
    };
    Some(root.join(bundle_id))
}

fn unmigrated_data_dir_in_root(data_root: &Path, bundle_id: &str) -> Option<PathBuf> {
    if data_root.join(bundle_id).exists() {
        return None;
    }
    legacy_bundle_ids_of(bundle_id)
        .map(|legacy| data_root.join(legacy))
        .find(|dir| dir.is_dir())
}

pub fn locate_data_dir_in_root(data_root: &Path, bundle_id: &str) -> PathBuf {
    unmigrated_data_dir_in_root(data_root, bundle_id).unwrap_or_else(|| data_root.join(bundle_id))
}

pub fn locate_data_dir_from_env(env: PlatformEnv<'_>, bundle_id: &str) -> Option<PathBuf> {
    let root = app_data_root_for_platform(DataDirPlatform::current(), env)?;
    Some(locate_data_dir_in_root(&root, bundle_id))
}

pub fn locate_config_dir_from_env(env: PlatformEnv<'_>, bundle_id: &str) -> Option<PathBuf> {
    app_config_dir_for_platform(DataDirPlatform::current(), env, bundle_id)
}

pub fn migrate_data_dir_in_root(data_root: &Path, bundle_id: &str) -> io::Result<PathBuf> {
    let active = data_root.join(bundle_id);
    let Some(legacy) = unmigrated_data_dir_in_root(data_root, bundle_id) else {
        return Ok(active);
    };

    let draft = active.with_file_name(format!("{bundle_id}.migrating-{}", std::process::id()));
    let migrated =
        copy_settled_data(&legacy, &draft).and_then(|()| match fs::rename(&draft, &active) {
            Err(_) if active.is_dir() => fs::remove_dir_all(&draft),
            renamed => renamed,
        });
    if let Err(err) = migrated {
        let _ = fs::remove_dir_all(&draft);
        return Err(err);
    }
    Ok(active)
}

pub fn resolve_and_migrate_data_dir_from_env(env: PlatformEnv<'_>) -> io::Result<Option<PathBuf>> {
    let Some(root) = app_data_root_for_platform(DataDirPlatform::current(), env) else {
        return Ok(None);
    };
    migrate_data_dir_in_root(&root, ACTIVE_BUNDLE_ID).map(Some)
}

/// The folder that holds the user's data now. It stays the legacy folder until a migration
/// succeeds, so a failed copy never looks like an empty mailbox.
pub fn locate_data_dir(home_dir: &Path, bundle_id: &str) -> PathBuf {
    let root = data_root_for_home(DataDirPlatform::current(), home_dir);
    locate_data_dir_in_root(&root, bundle_id)
}

/// Copies the legacy data folder to the one for [`ACTIVE_BUNDLE_ID`], unless that already exists.
/// The legacy folder stays as a backup. Call this before anything opens the data folder.
pub fn resolve_and_migrate_data_dir(home_dir: &Path) -> io::Result<PathBuf> {
    migrate_data_dir(home_dir, ACTIVE_BUNDLE_ID)
}

pub fn migrate_data_dir(home_dir: &Path, bundle_id: &str) -> io::Result<PathBuf> {
    let root = data_root_for_home(DataDirPlatform::current(), home_dir);
    migrate_data_dir_in_root(&root, bundle_id)
}

/// Copies again when another running copy of Pigeon wrote to the database in the meantime, because
/// a database and a write-ahead log from different moments do not fit together.
fn copy_settled_data(from: &Path, to: &Path) -> io::Result<()> {
    for _ in 0..MAX_COPY_ATTEMPTS {
        let before = database_state(from)?;
        copy_dir(from, to)?;
        if database_state(from)? == before {
            return Ok(());
        }
        fs::remove_dir_all(to)?;
    }
    Err(io::Error::new(
        ErrorKind::ResourceBusy,
        "another copy of Pigeon keeps writing to the mail database",
    ))
}

type FileState = Option<(u64, SystemTime)>;

fn database_state(data_dir: &Path) -> io::Result<[FileState; 2]> {
    let state = |name: &str| -> io::Result<FileState> {
        let read = |meta: Metadata| Ok((meta.len(), meta.modified()?));
        match fs::metadata(data_dir.join(name)) {
            Ok(meta) => read(meta).map(Some),
            Err(err) if err.kind() == ErrorKind::NotFound => Ok(None),
            Err(err) => Err(err),
        }
    };
    let [database, log] = DATABASE_FILES;
    Ok([state(database)?, state(log)?])
}

fn copy_dir(from: &Path, to: &Path) -> io::Result<()> {
    fs::create_dir(to)?;
    for entry in fs::read_dir(from)? {
        let entry = entry?;
        let target = to.join(entry.file_name());
        let kind = entry.file_type()?;
        if kind.is_dir() {
            copy_dir(&entry.path(), &target)?;
        } else if kind.is_symlink() {
            copy_symlink(&entry.path(), &target)?;
        } else if kind.is_file() {
            fs::copy(entry.path(), target)?;
        }
    }
    fs::set_permissions(to, fs::metadata(from)?.permissions())
}

fn copy_symlink(source: &Path, target: &Path) -> io::Result<()> {
    let link_target = fs::read_link(source)?;
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(link_target, target)
    }
    #[cfg(windows)]
    {
        let points_to_dir = fs::metadata(source).is_ok_and(|meta| meta.is_dir());
        let created = if points_to_dir {
            std::os::windows::fs::symlink_dir(&link_target, target)
        } else {
            std::os::windows::fs::symlink_file(&link_target, target)
        };
        match created {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == ErrorKind::PermissionDenied && !points_to_dir => {
                fs::copy(source, target).map(|_| ())
            }
            Err(err) => Err(err),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn macos_data_and_config_dirs_use_library_application_support() {
        let env = PlatformEnv {
            home: Some("/home/alice"),
            ..PlatformEnv::default()
        };
        assert_eq!(
            app_data_root_for_platform(DataDirPlatform::MacOs, env),
            Some(PathBuf::from("/home/alice/Library/Application Support"))
        );
        assert_eq!(
            app_config_dir_for_platform(DataDirPlatform::MacOs, env, DEFAULT_BUNDLE_ID),
            Some(PathBuf::from(
                "/home/alice/Library/Application Support/me.mingeon.pigeon"
            ))
        );
    }

    #[test]
    fn windows_data_dir_prefers_local_app_data_then_userprofile_fallback() {
        let with_local = PlatformEnv {
            local_app_data: Some(r"C:\Data\Local"),
            user_profile: Some(r"C:\Profiles\alice"),
            ..PlatformEnv::default()
        };
        assert_eq!(
            app_data_root_for_platform(DataDirPlatform::Windows, with_local),
            Some(PathBuf::from(r"C:\Data\Local"))
        );

        let fallback = PlatformEnv {
            local_app_data: Some("   "),
            user_profile: Some(r"C:\Profiles\alice"),
            ..PlatformEnv::default()
        };
        assert_eq!(
            app_data_root_for_platform(DataDirPlatform::Windows, fallback),
            Some(
                PathBuf::from(r"C:\Profiles\alice")
                    .join("AppData")
                    .join("Local")
            )
        );
    }

    #[test]
    fn windows_config_dir_prefers_appdata_then_local_app_data_then_userprofile() {
        let with_roaming = PlatformEnv {
            app_data: Some(r"C:\Data\Roaming"),
            local_app_data: Some(r"C:\Data\Local"),
            user_profile: Some(r"C:\Profiles\alice"),
            ..PlatformEnv::default()
        };
        assert_eq!(
            app_config_dir_for_platform(DataDirPlatform::Windows, with_roaming, DEFAULT_BUNDLE_ID),
            Some(PathBuf::from(r"C:\Data\Roaming").join(DEFAULT_BUNDLE_ID))
        );

        let only_local = PlatformEnv {
            local_app_data: Some(r"C:\Data\Local"),
            user_profile: Some(r"C:\Profiles\alice"),
            ..PlatformEnv::default()
        };
        assert_eq!(
            app_config_dir_for_platform(DataDirPlatform::Windows, only_local, DEFAULT_BUNDLE_ID),
            Some(PathBuf::from(r"C:\Data\Local").join(DEFAULT_BUNDLE_ID))
        );

        let only_profile = PlatformEnv {
            user_profile: Some(r"C:\Profiles\alice"),
            ..PlatformEnv::default()
        };
        assert_eq!(
            app_config_dir_for_platform(DataDirPlatform::Windows, only_profile, DEFAULT_BUNDLE_ID),
            Some(
                PathBuf::from(r"C:\Profiles\alice")
                    .join("AppData")
                    .join("Roaming")
                    .join(DEFAULT_BUNDLE_ID)
            )
        );
    }

    #[test]
    fn linux_data_and_config_dirs_prefer_xdg_then_home_defaults() {
        let xdg = PlatformEnv {
            home: Some("/home/alice"),
            xdg_data_home: Some("/srv/xdg/data"),
            xdg_config_home: Some("/srv/xdg/config"),
            ..PlatformEnv::default()
        };
        assert_eq!(
            app_data_root_for_platform(DataDirPlatform::Linux, xdg),
            Some(PathBuf::from("/srv/xdg/data"))
        );
        assert_eq!(
            app_config_dir_for_platform(DataDirPlatform::Linux, xdg, DEFAULT_BUNDLE_ID),
            Some(PathBuf::from("/srv/xdg/config").join(DEFAULT_BUNDLE_ID))
        );

        let fallback = PlatformEnv {
            home: Some("/home/alice"),
            xdg_data_home: Some(""),
            xdg_config_home: Some("  "),
            ..PlatformEnv::default()
        };
        assert_eq!(
            app_data_root_for_platform(DataDirPlatform::Linux, fallback),
            Some(PathBuf::from("/home/alice/.local/share"))
        );
        let relative_xdg = PlatformEnv {
            home: Some("/home/alice"),
            xdg_data_home: Some("relative/share"),
            xdg_config_home: Some("./config"),
            ..PlatformEnv::default()
        };
        assert_eq!(
            app_data_root_for_platform(DataDirPlatform::Linux, relative_xdg),
            Some(PathBuf::from("/home/alice/.local/share"))
        );
        assert_eq!(
            app_config_dir_for_platform(DataDirPlatform::Linux, relative_xdg, DEFAULT_BUNDLE_ID),
            Some(PathBuf::from("/home/alice/.config").join(DEFAULT_BUNDLE_ID))
        );
    }

    #[test]
    fn migrate_data_dir_in_root_copies_files_and_symlinks() {
        let root =
            std::env::temp_dir().join(format!("pigeon-app-identity-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let legacy = root.join(LEGACY_BUNDLE_IDS[0]);
        fs::create_dir_all(&legacy).expect("legacy dir");
        fs::write(legacy.join("prefs.json"), "{}").expect("prefs");
        #[cfg(unix)]
        std::os::unix::fs::symlink("prefs.json", legacy.join("prefs-link.json")).expect("symlink");

        let migrated = migrate_data_dir_in_root(&root, DEFAULT_BUNDLE_ID).expect("migrate");
        assert_eq!(migrated, root.join(DEFAULT_BUNDLE_ID));
        assert_eq!(
            fs::read_to_string(migrated.join("prefs.json")).expect("copied prefs"),
            "{}"
        );
        #[cfg(unix)]
        assert_eq!(
            fs::read_link(migrated.join("prefs-link.json")).expect("copied symlink"),
            PathBuf::from("prefs.json")
        );

        let _ = fs::remove_dir_all(&root);
    }
}
