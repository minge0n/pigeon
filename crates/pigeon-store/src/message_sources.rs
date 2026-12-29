use pigeon_core::model::{
    AttachmentId, AttachmentMeta, DirtyEvent, MessageId, normalize_filename_nfc,
};
use rusqlite::{OptionalExtension, params};

use crate::error::{StoreError, StoreResult};
use crate::writer::PimStore;

impl PimStore {
    pub fn raw_eml_relpath(&self, message_id: MessageId) -> StoreResult<Option<String>> {
        self.read_pool().with_conn(|conn| {
            let relpath = conn
                .query_row(
                    "SELECT raw_eml_relpath FROM messages WHERE id = ?1",
                    [message_id.to_string()],
                    |row| row.get::<_, Option<String>>(0),
                )
                .optional()?;
            Ok(relpath.flatten())
        })
    }

    pub fn message_id_for_rfc_id(&self, rfc_message_id: &str) -> StoreResult<Option<MessageId>> {
        self.read_pool()
            .with_conn(|conn| {
                let id = conn
                    .query_row(
                        "SELECT id FROM messages WHERE rfc_message_id = ?1 LIMIT 1",
                        [rfc_message_id],
                        |row| row.get::<_, String>(0),
                    )
                    .optional()?;
                Ok(id)
            })?
            .map(|id| {
                id.parse()
                    .map_err(|_| StoreError::CorruptData(format!("invalid message id {id}")))
            })
            .transpose()
    }

    /// Remembers where the file of an attachment is, once it was written out.
    pub fn record_attachment_file(
        &self,
        attachment_id: AttachmentId,
        relpath: &str,
    ) -> StoreResult<()> {
        let new_relpath = relpath.to_string();
        let previous_relpath = self.writer().transact(move |tx| {
            let id = attachment_id.to_string();
            let previous: Option<String> = tx
                .query_row(
                    "SELECT local_cache_relpath FROM attachments WHERE id = ?1",
                    [&id],
                    |row| row.get::<_, Option<String>>(0),
                )
                .optional()?
                .flatten();
            tx.execute(
                "UPDATE attachments SET local_cache_relpath = ?2 WHERE id = ?1",
                params![id, new_relpath],
            )?;
            Ok((previous, Vec::new()))
        })?;
        if let Some(previous) = previous_relpath
            && previous != relpath
            && let Err(err) = self.delete_unreferenced_attachment(&previous)
        {
            tracing::warn!(
                previous_relpath = %previous,
                error = %err,
                "failed removing previous cached attachment blob"
            );
        }
        Ok(())
    }

    /// Deletes a raw message that nothing refers to any more: no message, no queued upload, and
    /// no pending undo. Returns whether it deleted the blob.
    pub fn delete_unreferenced_raw_eml(&self, relpath: &str) -> StoreResult<bool> {
        let is_referenced = self.read_pool().with_conn(|conn| {
            let found: bool = conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM messages WHERE raw_eml_relpath = ?1)
                     OR EXISTS(
                        SELECT 1 FROM outbox_mutations
                        WHERE instr(op_json, ?1) > 0 OR instr(undo_snapshot_json, ?1) > 0
                     )",
                [relpath],
                |row| row.get(0),
            )?;
            Ok(found)
        })?;
        if !is_referenced {
            self.blobs().delete_blob(relpath)?;
        }
        Ok(!is_referenced)
    }

    /// Equal attachments of different messages share one file.
    pub(crate) fn delete_unreferenced_attachment(&self, relpath: &str) -> StoreResult<()> {
        let is_referenced = self.read_pool().with_conn(|conn| {
            let found: bool = conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM attachments WHERE local_cache_relpath = ?1)",
                [relpath],
                |row| row.get(0),
            )?;
            Ok(found)
        })?;
        if is_referenced {
            return Ok(());
        }
        self.blobs().delete_blob(relpath)
    }

    /// Lists the attachments of a message composed on this Mac, which no server has described yet.
    /// They are filed under the thread the message is in, whatever `thread_id` they carry.
    pub fn replace_message_attachments(
        &self,
        message_id: MessageId,
        attachments: Vec<AttachmentMeta>,
    ) -> StoreResult<()> {
        self.writer().transact(move |tx| {
            let message = message_id.to_string();
            let Some((thread, account)) = tx
                .query_row(
                    "SELECT thread_id, account_id FROM messages WHERE id = ?1",
                    [&message],
                    |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
                )
                .optional()?
            else {
                return Err(StoreError::NotFound {
                    kind: "message",
                    id: message,
                });
            };
            tx.execute("DELETE FROM attachments WHERE message_id = ?1", [&message])?;
            for attachment in &attachments {
                let filename = normalize_filename_nfc(&attachment.filename);
                tx.execute(
                    "INSERT INTO attachments (
                        id, message_id, thread_id, remote_part_id, filename, mime_type,
                        byte_size, content_id, is_inline, is_calendar_invite, sha256_hex,
                        local_cache_relpath
                     ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
                    params![
                        attachment.id.to_string(),
                        message,
                        thread,
                        attachment.remote_part_id,
                        filename,
                        attachment.mime_type,
                        i64::try_from(attachment.byte_size).unwrap_or(i64::MAX),
                        attachment.content_id,
                        i64::from(attachment.is_inline),
                        i64::from(attachment.is_calendar_invite),
                        attachment.sha256_hex,
                        attachment.local_cache_relpath,
                    ],
                )?;
            }
            tx.execute(
                "UPDATE threads
                 SET has_attachments =
                     EXISTS(SELECT 1 FROM attachments WHERE thread_id = ?1 AND is_inline = 0)
                 WHERE id = ?1",
                [&thread],
            )?;
            let corrupt = |id: &str| StoreError::CorruptData(format!("invalid id {id}"));
            let changed = DirtyEvent::ThreadsChanged {
                account_id: account.parse().map_err(|_| corrupt(&account))?,
                thread_ids: vec![thread.parse().map_err(|_| corrupt(&thread))?],
            };
            Ok(((), vec![changed]))
        })
    }
}
