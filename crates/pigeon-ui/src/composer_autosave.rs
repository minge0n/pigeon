use std::sync::{Arc, Mutex, PoisonError};

use pigeon_core::model::{AccountId, MessageId, ThreadId};

use crate::bridge::{
    BackendError, ComposerDraftPayload, DraftSavedReceipt, MailUiBackend, SendQueuedReceipt,
};

/// The stored copy of the message being written. Saves run in the background, so every change to
/// that copy goes through one lock: a save that is still running can never bring back a draft
/// that was sent or discarded in the meantime.
pub(crate) struct DraftSlot {
    backend: Arc<dyn MailUiBackend>,
    state: Mutex<SlotState>,
}

struct SlotState {
    message_id: MessageId,
    saved_in: Option<AccountId>,
    /// The conversation that the stored copy is in.
    thread_id: Option<ThreadId>,
    is_retired: bool,
}

impl DraftSlot {
    pub(crate) fn new(backend: Arc<dyn MailUiBackend>, draft: &ComposerDraftPayload) -> Self {
        Self {
            backend,
            state: Mutex::new(SlotState {
                message_id: draft.draft_message_id.unwrap_or_else(MessageId::new_v7),
                saved_in: draft.draft_message_id.map(|_| draft.account_id),
                thread_id: draft.thread_id,
                is_retired: false,
            }),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, SlotState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The stored draft, once there is one.
    pub(crate) fn saved_message_id(&self) -> Option<MessageId> {
        let state = self.lock();
        state.saved_in.map(|_| state.message_id)
    }

    pub(crate) fn saved_thread_id(&self) -> Option<ThreadId> {
        let state = self.lock();
        state.saved_in.and(state.thread_id)
    }

    fn write(
        &self,
        state: &mut SlotState,
        draft: ComposerDraftPayload,
        save: impl FnOnce(ComposerDraftPayload) -> Result<DraftSavedReceipt, BackendError>,
    ) -> Result<(), BackendError> {
        if let Some(previous) = state.saved_in
            && previous != draft.account_id
        {
            self.backend.delete_draft(previous, state.message_id)?;
            state.message_id = MessageId::new_v7();
            state.saved_in = None;
        }
        let account_id = draft.account_id;
        let saved = save(ComposerDraftPayload {
            draft_message_id: Some(state.message_id),
            ..draft
        })?;
        state.saved_in = Some(account_id);
        state.thread_id = Some(saved.thread_id);
        Ok(())
    }

    pub(crate) fn autosave(&self, draft: ComposerDraftPayload) -> Result<(), BackendError> {
        let mut state = self.lock();
        if state.is_retired {
            return Ok(());
        }
        self.write(&mut state, draft, |draft| {
            self.backend.autosave_draft(draft)
        })
    }

    pub(crate) fn save(&self, draft: ComposerDraftPayload) -> Result<(), BackendError> {
        let mut state = self.lock();
        self.write(&mut state, draft, |draft| self.backend.save_draft(draft))
    }

    /// Ends autosaving, for a message whose last save already happened.
    pub(crate) fn retire(&self) {
        self.lock().is_retired = true;
    }

    /// Takes back [`Self::retire`].
    pub(crate) fn resume(&self) {
        self.lock().is_retired = false;
    }

    /// Deletes the stored copy, if any, and ends autosaving.
    pub(crate) fn discard(&self) -> Result<(), BackendError> {
        let mut state = self.lock();
        if let Some(account_id) = state.saved_in {
            self.backend.delete_draft(account_id, state.message_id)?;
            state.saved_in = None;
        }
        state.is_retired = true;
        Ok(())
    }

    /// Queues the message, to be sent after `undo_delay_secs`. The backend removes the stored copy
    /// as part of that.
    pub(crate) fn send(
        &self,
        draft: ComposerDraftPayload,
        undo_delay_secs: u16,
    ) -> Result<SendQueuedReceipt, BackendError> {
        let mut state = self.lock();
        let receipt = self.backend.enqueue_send(
            ComposerDraftPayload {
                draft_message_id: state.saved_in.map(|_| state.message_id),
                ..draft
            },
            Some(undo_delay_secs),
        )?;
        state.is_retired = true;
        Ok(receipt)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bridge::{InMemoryDemoBackend, MailboxScope, ThreadListQuery};
    use crate::composer_draft::blank_draft;
    use crate::preferences::Preferences;
    use gpui::TestAppContext;
    use pigeon_core::markdown_mime::ComposeMode;

    #[gpui::test]
    fn a_save_that_finishes_late_cannot_bring_back_a_finished_draft(cx: &mut TestAppContext) {
        let backend = Arc::new(InMemoryDemoBackend::seeded());
        let count = || {
            let query = ThreadListQuery {
                scope: MailboxScope::UnifiedDrafts,
                ..ThreadListQuery::default()
            };
            backend.list_threads(&query).len()
        };
        let before = count();
        let mut draft = cx.update(|cx| {
            Preferences::init(cx);
            blank_draft(&backend.accounts()[0], ComposeMode::New, cx)
        });
        draft.markdown_body = "hello".to_string();

        let discarded = DraftSlot::new(backend.clone(), &draft);
        discarded.autosave(draft.clone()).expect("autosave");
        assert_eq!(count(), before + 1);
        discarded.discard().expect("discard");
        discarded.autosave(draft.clone()).expect("late autosave");
        assert_eq!(count(), before);

        let sent = DraftSlot::new(backend.clone(), &draft);
        sent.send(draft.clone(), 10).expect("send");
        sent.autosave(draft).expect("late autosave");
        assert_eq!(count(), before);
    }
}
