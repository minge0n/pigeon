use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use chrono::Utc;
use pigeon_ai::{AiChatSession, ChatTranscriptMessage, PendingChatAction, PersistedChatSession};
use uuid::Uuid;

use crate::bridge::{BackendError, MailUiBackend};

const TITLE_MAX_CHARS: usize = 80;

/// The stored copy of a chat. Saves run in the background, so every change to that copy goes
/// through one lock: a save that is still running can never bring back a chat that was deleted,
/// or put an older state over a newer one.
pub(crate) struct StoredChat {
    backend: Arc<dyn MailUiBackend>,
    id: String,
    created_at_ms: i64,
    state: Mutex<StoredState>,
}

#[derive(Default)]
struct StoredState {
    newest_revision: u64,
    is_deleted: bool,
}

/// What a chat holds at one moment, on its way to the disk.
pub(crate) struct ChatRevision {
    number: u64,
    chat: PersistedChatSession,
}

fn title_of(session: &AiChatSession) -> String {
    let mut messages = session.messages().iter();
    let first = messages.find_map(|message| match message {
        ChatTranscriptMessage::User { content } => content.lines().next(),
        ChatTranscriptMessage::Assistant { .. } | ChatTranscriptMessage::ToolResult(_) => None,
    });
    let first = first.unwrap_or_default().trim();
    first.chars().take(TITLE_MAX_CHARS).collect()
}

impl StoredChat {
    pub(crate) fn new(backend: Arc<dyn MailUiBackend>) -> Self {
        Self {
            backend,
            id: Uuid::now_v7().to_string(),
            created_at_ms: Utc::now().timestamp_millis(),
            state: Mutex::default(),
        }
    }

    pub(crate) fn restored(backend: Arc<dyn MailUiBackend>, chat: &PersistedChatSession) -> Self {
        Self {
            backend,
            id: chat.id.clone(),
            created_at_ms: chat.created_at_ms,
            state: Mutex::default(),
        }
    }

    fn lock(&self) -> MutexGuard<'_, StoredState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// `waiting` are the suggestions that the user has not taken up. The others must not be
    /// offered again.
    pub(crate) fn revision(
        &self,
        number: u64,
        session: &AiChatSession,
        waiting: Vec<PendingChatAction>,
    ) -> ChatRevision {
        let now = Utc::now().timestamp_millis();
        let chat = session.to_persisted(&self.id, title_of(session), self.created_at_ms, now);
        ChatRevision {
            number,
            chat: PersistedChatSession {
                pending_actions: waiting,
                ..chat
            },
        }
    }

    pub(crate) fn save(&self, revision: &ChatRevision) -> Result<(), BackendError> {
        let mut state = self.lock();
        if state.is_deleted || revision.number < state.newest_revision {
            return Ok(());
        }
        self.backend.save_ai_chat(&revision.chat)?;
        state.newest_revision = revision.number;
        Ok(())
    }

    pub(crate) fn delete(&self) -> Result<(), BackendError> {
        let mut state = self.lock();
        state.is_deleted = true;
        self.backend.delete_ai_chat(&self.id)
    }
}

#[cfg(test)]
mod tests {
    use pigeon_ai::AiSettings;
    use pigeon_store::{MemoryCredentialVault, PimStore, StoreConfig};

    use super::*;
    use crate::SqliteMailUiBackend;

    #[test]
    fn a_late_save_changes_nothing() {
        let dir = tempfile::tempdir().expect("tempdir");
        let config = StoreConfig::new(dir.path().join("pim.sqlite3"), dir.path().join("blobs"));
        let vault = Arc::new(MemoryCredentialVault::new());
        let store = PimStore::open(config, vault).expect("open store");
        let settings = AiSettings {
            enabled: true,
            ..AiSettings::default()
        };
        store.set_ai_settings(&settings).expect("turn AI on");
        let runtime = tokio::runtime::Runtime::new().expect("a runtime");
        let backend = Arc::new(SqliteMailUiBackend::new(store, runtime.handle().clone()));
        let saved = || backend.latest_ai_chat().expect("read");

        let chat = StoredChat::new(backend.clone());
        let session = AiChatSession::new();
        let waiting = PendingChatAction::OpenComposeDraft {
            account_id: None,
            to: Vec::new(),
            cc: Vec::new(),
            subject: "Lunch".to_string(),
            body_text: String::new(),
        };
        let older = chat.revision(1, &session, vec![waiting]);
        let newer = chat.revision(2, &session, Vec::new());
        chat.save(&newer).expect("save");
        chat.save(&older).expect("skip");
        assert_eq!(saved().expect("a chat").pending_actions, []);

        chat.delete().expect("delete");
        chat.save(&chat.revision(3, &session, Vec::new()))
            .expect("skip");
        assert_eq!(saved(), None);
    }
}
