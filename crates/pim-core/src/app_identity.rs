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

fn data_dir_for(home_dir: &Path, bundle_id: &str) -> PathBuf {
    home_dir
        .join("Library")
        .join("Application Support")
        .join(bundle_id)
}

fn unmigrated_data_dir(home_dir: &Path, bundle_id: &str) -> Option<PathBuf> {
    if data_dir_for(home_dir, bundle_id).exists() {
        return None;
    }
    legacy_bundle_ids_of(bundle_id)
        .map(|legacy| data_dir_for(home_dir, legacy))
        .find(|dir| dir.is_dir())
}

/// The folder that holds the user's data now. It stays the legacy folder until a migration
/// succeeds, so a failed copy never looks like an empty mailbox.
pub fn locate_data_dir(home_dir: &Path, bundle_id: &str) -> PathBuf {
    unmigrated_data_dir(home_dir, bundle_id).unwrap_or_else(|| data_dir_for(home_dir, bundle_id))
}

/// Copies the legacy data folder to the one for [`ACTIVE_BUNDLE_ID`], unless that already exists.
/// The legacy folder stays as a backup. Call this before anything opens the data folder.
pub fn resolve_and_migrate_data_dir(home_dir: &Path) -> io::Result<PathBuf> {
    migrate_data_dir(home_dir, ACTIVE_BUNDLE_ID)
}

pub fn migrate_data_dir(home_dir: &Path, bundle_id: &str) -> io::Result<PathBuf> {
    let active = data_dir_for(home_dir, bundle_id);
    let Some(legacy) = unmigrated_data_dir(home_dir, bundle_id) else {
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
            std::os::unix::fs::symlink(fs::read_link(entry.path())?, target)?;
        } else if kind.is_file() {
            fs::copy(entry.path(), target)?;
        }
    }
    fs::set_permissions(to, fs::metadata(from)?.permissions())
}
