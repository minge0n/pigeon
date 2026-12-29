use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Duration;

use pigeon_ai::{PersistedChatSession, prune_agy_ephemeral_artifacts};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::error::{StoreError, StoreResult};
use crate::writer::PimStore;

pub const AI_SESSIONS_DIR_NAME: &str = "ai-sessions";
const CHATS_SUBDIR: &str = "chats";
const HARNESSES_SUBDIR: &str = "harnesses";
const AGY_HARNESS_SUBDIR: &str = "agy";
const INDEX_FILENAME: &str = "index.json";
const MAX_SESSION_ID_LEN: usize = 128;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatSessionSummary {
    pub id: String,
    pub title: String,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
    pub message_count: usize,
}

#[derive(Clone, Debug)]
pub struct AiSessionStore {
    root: PathBuf,
}

impl AiSessionStore {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    pub fn for_store(store: &PimStore) -> Self {
        let data_dir = store
            .db_path()
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .map(Path::to_path_buf)
            .or_else(|| store.blobs().root().parent().map(Path::to_path_buf))
            .unwrap_or_else(|| PathBuf::from("."));
        Self::new(data_dir.join(AI_SESSIONS_DIR_NAME))
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn chats_dir(&self) -> PathBuf {
        self.root.join(CHATS_SUBDIR)
    }

    pub fn harnesses_dir(&self) -> PathBuf {
        self.root.join(HARNESSES_SUBDIR)
    }

    pub fn agy_harness_dir(&self) -> PathBuf {
        self.harnesses_dir().join(AGY_HARNESS_SUBDIR)
    }

    pub fn save_session(&self, session: &PersistedChatSession) -> StoreResult<()> {
        validate_session_id(&session.id)?;
        ensure_private_dir(&self.root)?;
        let chats_dir = self.chats_dir();
        ensure_private_dir(&chats_dir)?;

        let encoded = serde_json::to_vec_pretty(session)?;
        let dest = chats_dir.join(format!("{}.json", session.id));
        atomic_write_private(&dest, &encoded)?;

        let mut index = self.list_sessions()?;
        index.retain(|entry| entry.id != session.id);
        index.push(ChatSessionSummary {
            id: session.id.clone(),
            title: session.title.clone(),
            created_at_ms: session.created_at_ms,
            updated_at_ms: session.updated_at_ms,
            message_count: session.messages.len(),
        });
        sort_summaries_newest_first(&mut index);
        let index_bytes = serde_json::to_vec_pretty(&index)?;
        atomic_write_private(&chats_dir.join(INDEX_FILENAME), &index_bytes)?;
        Ok(())
    }

    pub fn load_session(&self, id: &str) -> StoreResult<Option<PersistedChatSession>> {
        validate_session_id(id)?;
        let path = self.chats_dir().join(format!("{id}.json"));
        match fs::read(&path) {
            Ok(bytes) => Ok(Some(serde_json::from_slice(&bytes)?)),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(err) => Err(err.into()),
        }
    }

    pub fn load_latest_session(&self) -> StoreResult<Option<PersistedChatSession>> {
        let summaries = self.list_sessions()?;
        for summary in summaries {
            if let Some(session) = self.load_session(&summary.id)? {
                return Ok(Some(session));
            }
        }
        Ok(None)
    }

    pub fn list_sessions(&self) -> StoreResult<Vec<ChatSessionSummary>> {
        let index_path = self.chats_dir().join(INDEX_FILENAME);
        match fs::read(&index_path) {
            Ok(bytes) => {
                let mut items: Vec<ChatSessionSummary> = serde_json::from_slice(&bytes)?;
                sort_summaries_newest_first(&mut items);
                Ok(items)
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
            Err(err) => Err(err.into()),
        }
    }

    pub fn delete_session(&self, id: &str) -> StoreResult<()> {
        validate_session_id(id)?;
        let chats_dir = self.chats_dir();
        let path = chats_dir.join(format!("{id}.json"));
        match fs::remove_file(&path) {
            Ok(()) => {}
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => return Err(err.into()),
        }

        if chats_dir.join(INDEX_FILENAME).exists() {
            let mut index = self.list_sessions()?;
            index.retain(|entry| entry.id != id);
            sort_summaries_newest_first(&mut index);
            let index_bytes = serde_json::to_vec_pretty(&index)?;
            atomic_write_private(&chats_dir.join(INDEX_FILENAME), &index_bytes)?;
        }
        Ok(())
    }

    pub fn clear_sessions(&self) -> StoreResult<()> {
        let chats_dir = self.chats_dir();
        match fs::remove_dir_all(&chats_dir) {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(err) => Err(err.into()),
        }
    }

    pub fn wipe_all(&self) -> StoreResult<()> {
        match fs::remove_dir_all(&self.root) {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(err) => Err(err.into()),
        }
    }

    pub fn prune_agy_ephemeral(&self, max_age: Duration) -> usize {
        prune_agy_ephemeral_artifacts(&self.agy_harness_dir(), max_age).unwrap_or(0)
    }
}

fn validate_session_id(id: &str) -> StoreResult<()> {
    if id.is_empty()
        || id.len() > MAX_SESSION_ID_LEN
        || !id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return Err(StoreError::InvalidState(format!(
            "invalid AI chat session id: '{id}'"
        )));
    }
    Ok(())
}

fn sort_summaries_newest_first(items: &mut [ChatSessionSummary]) {
    items.sort_by(|a, b| {
        b.updated_at_ms
            .cmp(&a.updated_at_ms)
            .then_with(|| b.created_at_ms.cmp(&a.created_at_ms))
            .then_with(|| a.id.cmp(&b.id))
    });
}

fn ensure_private_dir(path: &Path) -> StoreResult<()> {
    fs::create_dir_all(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let perms = fs::Permissions::from_mode(0o700);
        let _ = fs::set_permissions(path, perms);
    }
    Ok(())
}

fn atomic_write_private(dest: &Path, bytes: &[u8]) -> StoreResult<()> {
    let parent = dest
        .parent()
        .ok_or_else(|| StoreError::InvalidState("missing parent directory".to_owned()))?;
    ensure_private_dir(parent)?;

    let tmp_name = format!(
        ".{}.{}.tmp",
        dest.file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("session"),
        Uuid::now_v7()
    );
    let tmp_path = parent.join(tmp_name);

    let write_res = (|| -> StoreResult<()> {
        let mut file = File::create(&tmp_path)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            file.set_permissions(fs::Permissions::from_mode(0o600))?;
        }
        file.write_all(bytes)?;
        file.sync_all()?;
        Ok(())
    })();

    if let Err(err) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }

    fs::rename(&tmp_path, dest)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use pigeon_ai::{ChatTranscriptMessage, PersistedChatSession};
    use tempfile::tempdir;

    use super::AiSessionStore;

    #[test]
    fn persists_sessions_atomically_with_0600_mode_orders_newest_first_and_rejects_traversal() {
        let dir = tempdir().expect("tempdir");
        let store = AiSessionStore::new(dir.path().join("ai-sessions"));

        let bad = PersistedChatSession {
            id: "../escape".to_owned(),
            title: "bad".to_owned(),
            created_at_ms: 1,
            updated_at_ms: 1,
            messages: vec![],
            pending_actions: vec![],
        };
        assert!(store.save_session(&bad).is_err());

        let s1 = PersistedChatSession {
            id: "chat-1".to_owned(),
            title: "Older".to_owned(),
            created_at_ms: 100,
            updated_at_ms: 150,
            messages: vec![ChatTranscriptMessage::User {
                content: "First".to_owned(),
            }],
            pending_actions: vec![],
        };
        let s2 = PersistedChatSession {
            id: "chat-2".to_owned(),
            title: "Newer".to_owned(),
            created_at_ms: 200,
            updated_at_ms: 300,
            messages: vec![ChatTranscriptMessage::User {
                content: "Second".to_owned(),
            }],
            pending_actions: vec![],
        };

        store.save_session(&s1).expect("save s1");
        store.save_session(&s2).expect("save s2");

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let file_mode = std::fs::metadata(store.chats_dir().join("chat-2.json"))
                .expect("meta")
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(file_mode, 0o600);
            let index_mode = std::fs::metadata(store.chats_dir().join("index.json"))
                .expect("meta")
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(index_mode, 0o600);
        }

        let listed = store.list_sessions().expect("list");
        assert_eq!(listed.len(), 2);
        assert_eq!(listed[0].id, "chat-2");
        assert_eq!(listed[1].id, "chat-1");

        let latest = store
            .load_latest_session()
            .expect("load latest")
            .expect("present");
        assert_eq!(latest, s2);

        store.delete_session("chat-2").expect("delete");
        assert_eq!(store.list_sessions().expect("list").len(), 1);
        assert_eq!(
            store.load_latest_session().expect("latest").map(|s| s.id),
            Some("chat-1".to_owned())
        );

        std::fs::create_dir_all(store.agy_harness_dir().join("pigeon-agy")).expect("harness");
        store.wipe_all().expect("wipe");
        assert!(!store.root().exists());
    }
}
