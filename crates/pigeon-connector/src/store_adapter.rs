use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use pigeon_core::email_ast::{CalendarInviteBanner, EmailBodyInput, build_email_ast};
use pigeon_core::ical::{Tz, parse_icalendar, strip_valarms_from_ics};
use pigeon_core::itip::{
    AttendeeIdentitySet, ExistingEventState, ItipIngestAction, apply_itip_action_to_event,
    process_inbound_itip,
};
use pigeon_core::mime::{
    ParsedMimeMessage, PartDisposition, classify_attachment_is_inline,
    extract_html_referenced_cids, parse_mime_message,
};
use pigeon_core::model::{
    AccountId, AttachmentId, AttachmentMeta, BodyCacheState, CalendarDeltaItem, CalendarEvent,
    CalendarId, Collection, CollectionId, CollectionKind, EmailAddress, EventAttendee, FolderPath,
    HydratedPayload, InviteLink, ItipMethod, Message, MessageId, MutationId, MutationReceipt,
    OutboxMutation, OutboxOp, OutboxStatus, RemoteCollection, RemoteMessageRef, SyncCursor,
    SyncDeltaItem, SystemRole, ThreadId, parse_imap_copy_id,
};
use pigeon_core::recurrence::{EventSeries, OccurrenceWindow};
use pigeon_store::{
    CalendarSeriesKey, CopyFlagChange, CopyFlags, IngestMessage, InviteKey, InviteRevision,
    LocatedCopy, MailSyncBatch, MessageCollectionDelta, MessageIdentity, MutationTargetMessage,
    PimStore, RemoteFlagChange, StoreError,
};

use crate::cal_store_adapter::apply_calendar_delta_blocking;
use crate::caldav::sync::parsed_event_to_model;
use crate::driver::{
    CalendarExpansionWindow, DeltaApplyReport, MailStorePort, PortError, RemoteMutation,
    can_coalesce_ops, well_known_system_role,
};

fn map_store_err(err: StoreError) -> PortError {
    match err {
        StoreError::NotFound { kind, id } => PortError::NotFound(format!("{kind} {id}")),
        other => PortError::Storage(other.to_string()),
    }
}

fn map_join_err(err: tokio::task::JoinError) -> PortError {
    PortError::Storage(format!("blocking store task failed: {err}"))
}

#[derive(Clone)]
pub struct PimStoreMailAdapter {
    store: PimStore,
}

impl PimStoreMailAdapter {
    pub fn new(store: PimStore) -> Self {
        Self { store }
    }

    pub fn store(&self) -> &PimStore {
        &self.store
    }

    async fn blocking<T: Send + 'static>(
        &self,
        work: impl FnOnce(PimStore) -> Result<T, StoreError> + Send + 'static,
    ) -> Result<T, PortError> {
        let store = self.store.clone();
        tokio::task::spawn_blocking(move || work(store).map_err(map_store_err))
            .await
            .map_err(map_join_err)?
    }
}

/// The stored message a server id names. An IMAP id names a copy, others name the message.
fn stored_message_id(
    store: &PimStore,
    account_id: AccountId,
    remote_id: &str,
) -> Result<Option<MessageId>, StoreError> {
    if let Some((folder, uid)) = parse_imap_copy_id(remote_id)
        && let Some(message_id) = store.message_at_copy(account_id, folder, uid)?
    {
        return Ok(Some(message_id));
    }
    store.find_message_id_by_remote(account_id, remote_id)
}

#[async_trait]
impl MailStorePort for PimStoreMailAdapter {
    fn sync_scheduler_group_id(&self) -> Option<u64> {
        Some(self.store.instance_id())
    }

    async fn get_sync_cursor(&self, account_id: AccountId) -> Result<SyncCursor, PortError> {
        let store = self.store.clone();
        tokio::task::spawn_blocking(move || {
            let account = store.get_account(account_id).map_err(map_store_err)?;
            Ok(account.map(|a| a.mail_sync_cursor).unwrap_or_default())
        })
        .await
        .map_err(map_join_err)?
    }

    async fn save_sync_cursor(
        &self,
        account_id: AccountId,
        cursor: &SyncCursor,
    ) -> Result<(), PortError> {
        let store = self.store.clone();
        let cursor = cursor.clone();
        tokio::task::spawn_blocking(move || {
            store
                .update_mail_sync_cursor(account_id, &cursor)
                .map_err(map_store_err)
        })
        .await
        .map_err(map_join_err)?
    }

    async fn upsert_collections(
        &self,
        account_id: AccountId,
        collections: Vec<RemoteCollection>,
    ) -> Result<Vec<Collection>, PortError> {
        self.blocking(move |store| store.sync_collections(account_id, collections))
            .await
    }

    async fn known_copies(
        &self,
        account_id: AccountId,
        collection_remote_id: &str,
        uid_validity: u32,
    ) -> Result<BTreeMap<u32, CopyFlags>, PortError> {
        let folder = collection_remote_id.to_string();
        self.blocking(move |store| store.known_copies(account_id, &folder, uid_validity))
            .await
    }

    async fn find_messages_by_identity(
        &self,
        account_id: AccountId,
        identities: Vec<MessageIdentity>,
    ) -> Result<Vec<Option<MessageId>>, PortError> {
        self.blocking(move |store| store.find_messages_by_identity(account_id, &identities))
            .await
    }

    async fn undownloaded_message(
        &self,
        message_id: MessageId,
    ) -> Result<Option<RemoteMessageRef>, PortError> {
        self.blocking(move |store| store.undownloaded_message(message_id))
            .await
    }

    async fn remote_message_ref(
        &self,
        message_id: MessageId,
    ) -> Result<Option<RemoteMessageRef>, PortError> {
        self.blocking(move |store| store.remote_message_ref(message_id))
            .await
    }

    async fn messages_missing_calendar_invites(
        &self,
        account_id: AccountId,
        limit: usize,
    ) -> Result<Vec<MessageId>, PortError> {
        self.blocking(move |store| store.messages_missing_calendar_invites(account_id, limit))
            .await
    }

    async fn threads_of_messages(
        &self,
        account_id: AccountId,
        remote_message_ids: Vec<String>,
    ) -> Result<Vec<ThreadId>, PortError> {
        self.blocking(move |store| {
            let mut threads = Vec::new();
            for remote_id in remote_message_ids {
                let Some(message_id) = stored_message_id(&store, account_id, &remote_id)? else {
                    continue;
                };
                if let Some(thread_id) = store.get_message_thread_id(message_id)?
                    && !threads.contains(&thread_id)
                {
                    threads.push(thread_id);
                }
            }
            Ok(threads)
        })
        .await
    }

    async fn known_remote_message_ids(
        &self,
        account_id: AccountId,
        remote_ids: Vec<String>,
    ) -> Result<HashSet<String>, PortError> {
        self.blocking(move |store| store.known_remote_message_ids(account_id, &remote_ids))
            .await
    }

    async fn forget_server_copies(&self, account_id: AccountId) -> Result<(), PortError> {
        self.blocking(move |store| store.forget_server_copies(account_id))
            .await
    }

    async fn purge_expired_orphans(&self, now: DateTime<Utc>) -> Result<usize, PortError> {
        self.blocking(move |store| store.purge_expired_soft_orphans(now))
            .await
    }

    async fn apply_delta_batch(
        &self,
        account_id: AccountId,
        items: Vec<SyncDeltaItem>,
    ) -> Result<DeltaApplyReport, PortError> {
        let store = self.store.clone();
        tokio::task::spawn_blocking(move || apply_delta_batch_blocking(&store, account_id, items))
            .await
            .map_err(map_join_err)?
    }

    async fn store_raw_eml(
        &self,
        account_id: AccountId,
        _remote_message_id: &str,
        raw_eml: &[u8],
    ) -> Result<String, PortError> {
        let store = self.store.clone();
        let bytes = raw_eml.to_vec();
        tokio::task::spawn_blocking(move || {
            let stored = store
                .blobs()
                .write_raw_eml(account_id, &bytes)
                .map_err(map_store_err)?;
            Ok(stored.relpath)
        })
        .await
        .map_err(map_join_err)?
    }

    async fn read_raw_eml(&self, relpath: &str) -> Result<Vec<u8>, PortError> {
        let store = self.store.clone();
        let relpath = relpath.to_string();
        tokio::task::spawn_blocking(move || {
            store
                .blobs()
                .read_raw_eml(&relpath, None)
                .map_err(map_store_err)
        })
        .await
        .map_err(map_join_err)?
    }

    async fn store_attachment_blob(
        &self,
        account_id: AccountId,
        remote_message_id: &str,
        remote_attachment_id: &str,
        bytes: &[u8],
    ) -> Result<String, PortError> {
        let store = self.store.clone();
        let filename = format!("{remote_message_id}_{remote_attachment_id}");
        let bytes = bytes.to_vec();
        tokio::task::spawn_blocking(move || {
            let stored = store
                .blobs()
                .write_attachment(account_id, &filename, &bytes)
                .map_err(map_store_err)?;
            Ok(stored.relpath)
        })
        .await
        .map_err(map_join_err)?
    }

    async fn list_due_outbox_mutations(
        &self,
        account_id: AccountId,
        now: DateTime<Utc>,
    ) -> Result<Vec<OutboxMutation>, PortError> {
        let store = self.store.clone();
        tokio::task::spawn_blocking(move || {
            let pending = store
                .list_pending_mail_outbox(account_id)
                .map_err(map_store_err)?;
            let thread_ids = store
                .outbox_mutation_thread_ids(&pending)
                .map_err(map_store_err)?;
            let due = due_mutations(pending, &thread_ids, now);
            Ok(due)
        })
        .await
        .map_err(map_join_err)?
    }

    async fn resolve_remote_mutation(
        &self,
        mutation: &OutboxMutation,
    ) -> Result<RemoteMutation, PortError> {
        let store = self.store.clone();
        let mutation_id = mutation.id;
        let op = mutation.op.clone();
        tokio::task::spawn_blocking(move || {
            resolve_remote_mutation_blocking(&store, mutation_id, &op)
        })
        .await
        .map_err(map_join_err)?
    }

    async fn mutation_message_remote_ids(
        &self,
        mutation_id: MutationId,
    ) -> Result<Vec<String>, PortError> {
        self.blocking(move |store| store.message_remote_ids_for_mutation(mutation_id))
            .await
    }

    async fn mutation_target_messages(
        &self,
        mutation_id: MutationId,
    ) -> Result<Vec<MutationTargetMessage>, PortError> {
        self.blocking(move |store| store.mutation_target_messages(mutation_id))
            .await
    }

    async fn mutation_account_and_created_at(
        &self,
        mutation_id: MutationId,
    ) -> Result<Option<(AccountId, DateTime<Utc>)>, PortError> {
        self.blocking(move |store| store.mutation_account_and_created_at(mutation_id))
            .await
    }

    async fn mark_mutation_in_flight(&self, mutation_id: MutationId) -> Result<(), PortError> {
        let store = self.store.clone();
        tokio::task::spawn_blocking(move || {
            store
                .mark_mail_mutation_in_flight(mutation_id)
                .map_err(map_store_err)
        })
        .await
        .map_err(map_join_err)?
    }

    async fn mark_send_smtp_transmitted(&self, mutation_id: MutationId) -> Result<(), PortError> {
        let store = self.store.clone();
        tokio::task::spawn_blocking(move || {
            store
                .mark_send_smtp_transmitted(mutation_id)
                .map_err(map_store_err)
        })
        .await
        .map_err(map_join_err)?
    }

    async fn complete_mutation(
        &self,
        mutation_id: MutationId,
        receipt: &MutationReceipt,
    ) -> Result<Vec<ThreadId>, PortError> {
        let store = self.store.clone();
        let receipt = receipt.clone();
        tokio::task::spawn_blocking(move || {
            store
                .complete_mail_mutation_with_receipt(mutation_id, receipt)
                .map_err(map_store_err)
        })
        .await
        .map_err(map_join_err)?
    }

    async fn schedule_mutation_retry(
        &self,
        mutation_id: MutationId,
        attempts: u32,
        next_retry_at: DateTime<Utc>,
        error: &str,
    ) -> Result<(), PortError> {
        let store = self.store.clone();
        let error = error.to_string();
        tokio::task::spawn_blocking(move || {
            store
                .schedule_mail_mutation_retry(mutation_id, attempts, next_retry_at, error)
                .map_err(map_store_err)
        })
        .await
        .map_err(map_join_err)?
    }

    async fn pause_mutation(
        &self,
        mutation_id: MutationId,
        retry_at: DateTime<Utc>,
        reason: &str,
    ) -> Result<(), PortError> {
        let reason = reason.to_string();
        self.blocking(move |store| store.pause_mail_mutation(mutation_id, retry_at, reason))
            .await
    }

    async fn fail_and_rollback_mutation(
        &self,
        mutation_id: MutationId,
        error: &str,
    ) -> Result<Vec<ThreadId>, PortError> {
        let store = self.store.clone();
        let error = error.to_string();
        tokio::task::spawn_blocking(move || {
            store
                .rollback_mail_mutation_returning_threads(mutation_id, error)
                .map_err(map_store_err)
        })
        .await
        .map_err(map_join_err)?
    }

    async fn coalesce_pending_mutations(&self, account_id: AccountId) -> Result<usize, PortError> {
        let store = self.store.clone();
        tokio::task::spawn_blocking(move || {
            store
                .coalesce_pending_mail_mutations(account_id)
                .map_err(map_store_err)
        })
        .await
        .map_err(map_join_err)?
    }

    async fn promote_due_holds(
        &self,
        _account_id: AccountId,
        now: DateTime<Utc>,
    ) -> Result<Vec<MutationId>, PortError> {
        let store = self.store.clone();
        tokio::task::spawn_blocking(move || store.flush_due_holds(now).map_err(map_store_err))
            .await
            .map_err(map_join_err)?
    }

    async fn flush_all_holds_now(
        &self,
        _account_id: AccountId,
    ) -> Result<Vec<MutationId>, PortError> {
        let store = self.store.clone();
        tokio::task::spawn_blocking(move || store.flush_all_holds_now().map_err(map_store_err))
            .await
            .map_err(map_join_err)?
    }

    async fn wake_due_snoozes(
        &self,
        _account_id: AccountId,
        now: DateTime<Utc>,
    ) -> Result<Vec<ThreadId>, PortError> {
        let store = self.store.clone();
        tokio::task::spawn_blocking(move || store.wake_due_snoozes(now).map_err(map_store_err))
            .await
            .map_err(map_join_err)?
    }

    async fn next_scheduled_outbox_or_snooze_wake(
        &self,
        account_id: AccountId,
    ) -> Result<Option<DateTime<Utc>>, PortError> {
        let store = self.store.clone();
        tokio::task::spawn_blocking(move || {
            store
                .next_scheduled_outbox_or_snooze_wake(account_id)
                .map_err(map_store_err)
        })
        .await
        .map_err(map_join_err)?
    }
}

/// The changes to send now, in the order they were made. A change waits behind an earlier one on
/// the same target or conversation unless it can coalesce with that earlier due change. Paused ones
/// are due whenever the outbox runs: the coordinator decides when to try an unreachable server again.
fn due_mutations(
    pending: Vec<OutboxMutation>,
    thread_ids_by_mutation: &HashMap<MutationId, Vec<ThreadId>>,
    now: DateTime<Utc>,
) -> Vec<OutboxMutation> {
    let mut blocked_targets: BTreeSet<String> = BTreeSet::new();
    let mut blocked_threads: BTreeSet<ThreadId> = BTreeSet::new();
    let mut accepted_target_op: HashMap<String, OutboxOp> = HashMap::new();
    let mut accepted_thread_op: HashMap<ThreadId, OutboxOp> = HashMap::new();
    pending
        .into_iter()
        .filter(|mutation| {
            let is_due = match mutation.status {
                OutboxStatus::Queued | OutboxStatus::PendingHold => {
                    mutation.not_before.is_none_or(|due_at| due_at <= now)
                }
                OutboxStatus::RetryBackoff => {
                    mutation.next_retry_at.is_none_or(|due_at| due_at <= now)
                }
                OutboxStatus::Paused => true,
                OutboxStatus::InFlight | OutboxStatus::FailedPermanent => false,
            };
            let mutation_threads = thread_ids_by_mutation
                .get(&mutation.id)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            let conflicts_with_accepted = accepted_target_op
                .get(&mutation.target_entity_id)
                .is_some_and(|prev| !can_coalesce_ops(prev, &mutation.op))
                || mutation_threads.iter().any(|thread_id| {
                    accepted_thread_op
                        .get(thread_id)
                        .is_some_and(|prev| !can_coalesce_ops(prev, &mutation.op))
                });
            let is_blocked = blocked_targets.contains(&mutation.target_entity_id)
                || mutation_threads
                    .iter()
                    .any(|thread_id| blocked_threads.contains(thread_id))
                || conflicts_with_accepted;
            if !is_due || is_blocked {
                blocked_targets.insert(mutation.target_entity_id.clone());
                blocked_threads.extend(mutation_threads.iter().copied());
                return false;
            }
            accepted_target_op
                .entry(mutation.target_entity_id.clone())
                .or_insert_with(|| mutation.op.clone());
            for &thread_id in mutation_threads {
                accepted_thread_op
                    .entry(thread_id)
                    .or_insert_with(|| mutation.op.clone());
            }
            true
        })
        .collect()
}

fn ensure_collection_id(
    col_map: &mut HashMap<String, CollectionId>,
    new_collections: &mut Vec<Collection>,
    account_id: AccountId,
    remote_id: &str,
) -> CollectionId {
    if let Some(&existing_id) = col_map.get(remote_id) {
        return existing_id;
    }
    let id = CollectionId::new_v7();
    col_map.insert(remote_id.to_string(), id);
    new_collections.push(Collection {
        id,
        account_id,
        remote_id: remote_id.to_string(),
        display_name: remote_id.to_string(),
        kind: CollectionKind::ImapFolder,
        system_role: well_known_system_role(remote_id),
        unread_threads: 0,
        total_threads: 0,
        imap_uid_validity: None,
        imap_uid_next: None,
        imap_highest_modseq: None,
        imap_min_synced_uid: None,
        path: FolderPath::default(),
    });
    id
}

fn apply_delta_batch_blocking(
    store: &PimStore,
    account_id: AccountId,
    items: Vec<SyncDeltaItem>,
) -> Result<DeltaApplyReport, PortError> {
    let existing_collections = store.list_collections(account_id).map_err(map_store_err)?;
    let col_roles: HashMap<CollectionId, Option<SystemRole>> = existing_collections
        .iter()
        .map(|col| (col.id, col.system_role))
        .collect();
    let mut col_map: HashMap<String, CollectionId> = existing_collections
        .into_iter()
        .map(|col| (col.remote_id, col.id))
        .collect();

    let mut batch = MailSyncBatch::default();
    let mut inbound_itip: Vec<InboundItip> = Vec::new();
    let now = Utc::now();

    for item in items {
        match item {
            SyncDeltaItem::MessageUpserted(payload) => {
                let stored_id = stored_message_id(store, account_id, &payload.remote_id)
                    .map_err(map_store_err)?;
                let uid = parse_imap_copy_id(&payload.remote_id)
                    .map(|(folder, uid)| (folder.to_string(), uid));
                let collection_ids: Vec<(CollectionId, Option<u32>)> = payload
                    .collection_remote_ids
                    .iter()
                    .map(|remote_id| {
                        let collection_id = ensure_collection_id(
                            &mut col_map,
                            &mut batch.collections,
                            account_id,
                            remote_id,
                        );
                        let uid = uid
                            .as_ref()
                            .and_then(|(folder, uid)| (folder == remote_id).then_some(*uid));
                        (collection_id, uid)
                    })
                    .collect();

                let has_content = payload.raw_rfc5322.is_some() || payload.raw_headers.is_some();
                if stored_id.is_some() && !has_content {
                    batch.collection_updates.push(label_changes(
                        store,
                        account_id,
                        payload.remote_id,
                        &collection_ids,
                    )?);
                    continue;
                }
                let is_spam_or_trash_only = !payload.collection_remote_ids.is_empty()
                    && payload
                        .collection_remote_ids
                        .iter()
                        .zip(collection_ids.iter())
                        .all(|(remote_id, (col_id, _))| {
                            is_spam_or_trash_collection(
                                remote_id,
                                col_roles.get(col_id).copied().flatten(),
                            )
                        });
                let message_id = stored_id.unwrap_or_else(MessageId::new_v7);
                batch.upserted_messages.push(match &payload.raw_rfc5322 {
                    Some(raw) => read_full_message(
                        store,
                        account_id,
                        message_id,
                        raw,
                        &payload,
                        collection_ids,
                        (!is_spam_or_trash_only).then_some(&mut inbound_itip),
                    )?,
                    None => {
                        read_header_only_message(account_id, message_id, &payload, collection_ids)
                    }
                });
            }
            SyncDeltaItem::MessageCollectionsUpdated {
                remote_id,
                add_collection_remote_ids,
                remove_collection_remote_ids,
            } => {
                let add_collection_ids = add_collection_remote_ids
                    .iter()
                    .map(|remote_id| {
                        ensure_collection_id(
                            &mut col_map,
                            &mut batch.collections,
                            account_id,
                            remote_id,
                        )
                    })
                    .collect();
                let remove_collection_ids = remove_collection_remote_ids
                    .iter()
                    .filter_map(|rid| col_map.get(rid).copied())
                    .collect();
                batch.collection_updates.push(MessageCollectionDelta {
                    remote_id,
                    add_collection_ids,
                    remove_collection_ids,
                });
            }
            SyncDeltaItem::MessageDeleted { remote_id } => match copy_in(&col_map, &remote_id) {
                Some(copy) => batch.vanished_copies.push(copy),
                None => batch.deleted_remote_ids.push(remote_id),
            },
            SyncDeltaItem::MessageFlagsChanged {
                remote_id,
                is_unread,
                is_starred,
            } => {
                if let Some((collection_id, uid)) = copy_in(&col_map, &remote_id) {
                    batch.flag_changes.push(CopyFlagChange {
                        collection_id,
                        uid,
                        flags: CopyFlags {
                            is_unread,
                            is_starred,
                        },
                    });
                } else {
                    batch.remote_flag_changes.push(RemoteFlagChange {
                        remote_id,
                        is_unread: Some(is_unread),
                        is_starred: Some(is_starred),
                    });
                }
            }
            SyncDeltaItem::MessageLocated {
                message_id,
                remote_id,
                is_unread,
                is_starred,
            } => {
                if let Some((collection_id, uid)) = copy_in(&col_map, &remote_id) {
                    batch.located_copies.push(LocatedCopy {
                        message_id,
                        collection_id,
                        uid,
                        flags: CopyFlags {
                            is_unread,
                            is_starred,
                        },
                    });
                }
            }
            SyncDeltaItem::CollectionUidValidityReset {
                collection_remote_id,
                new_uid_validity,
            } => {
                if let Some(&collection_id) = col_map.get(&collection_remote_id) {
                    batch.uid_validities.push((collection_id, new_uid_validity));
                }
            }
        }
    }

    let affected_thread_ids = store
        .apply_mail_sync_batch(account_id, batch)
        .map_err(map_store_err)?;

    for inbound in inbound_itip {
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            follow_inbound_itip(store, account_id, &inbound, now)
        }));
        match outcome {
            Ok(Ok(())) => {}
            Ok(Err(err)) => {
                tracing::warn!(
                    account_id = %account_id,
                    error = %err,
                    "failed applying inbound iTIP update from email"
                );
            }
            Err(_) => {
                tracing::warn!(
                    account_id = %account_id,
                    "recovered from panic while applying inbound iTIP update from email"
                );
            }
        }
    }

    Ok(DeltaApplyReport {
        affected_thread_ids,
        affected_messages: Vec::new(),
    })
}

fn copy_in(
    collections: &HashMap<String, CollectionId>,
    remote_id: &str,
) -> Option<(CollectionId, u32)> {
    let (folder, uid) = parse_imap_copy_id(remote_id)?;
    Some((*collections.get(folder)?, uid))
}

/// The label changes of a message on a server that reports its labels without its content.
fn label_changes(
    store: &PimStore,
    account_id: AccountId,
    remote_id: String,
    labels: &[(CollectionId, Option<u32>)],
) -> Result<MessageCollectionDelta, PortError> {
    let add_collection_ids: Vec<CollectionId> = labels.iter().map(|(id, _)| *id).collect();
    let remove_collection_ids = store
        .list_message_collection_ids_by_remote(account_id, &remote_id)
        .map_err(map_store_err)?
        .into_iter()
        .filter(|id| !add_collection_ids.contains(id))
        .collect();
    Ok(MessageCollectionDelta {
        remote_id,
        add_collection_ids,
        remove_collection_ids,
    })
}

/// The parts of a message that every kind of payload has.
fn message_shell(
    account_id: AccountId,
    message_id: MessageId,
    payload: &HydratedPayload,
) -> Message {
    let received_at = payload.internal_date.unwrap_or_else(Utc::now);
    let snippet = payload.snippet.clone().unwrap_or_default();
    Message {
        id: message_id,
        thread_id: ThreadId::new_v7(),
        account_id,
        remote_id: payload.remote_id.clone(),
        rfc_message_id: None,
        header_fingerprint: payload.remote_id.clone(),
        orphaned_at: None,
        in_reply_to: None,
        references: Vec::new(),
        from: Vec::new(),
        to: Vec::new(),
        cc: Vec::new(),
        bcc: Vec::new(),
        reply_to: Vec::new(),
        subject: String::new(),
        novel_snippet: snippet.clone(),
        plain_search_text: snippet,
        sent_at: received_at,
        received_at,
        is_unread: payload.is_unread,
        is_starred: payload.is_starred,
        is_draft: payload.is_draft,
        is_optimistic_send: false,
        body_cache_state: BodyCacheState::MetadataHydrated,
        sanitized_html_relpath: None,
        quoted_html_relpath: None,
        raw_eml_relpath: None,
    }
}

fn adopt_headers(message: &mut Message, parsed: &ParsedMimeMessage, payload: &HydratedPayload) {
    message.rfc_message_id = parsed.rfc_message_id.clone();
    message.header_fingerprint = parsed.header_fingerprint.clone();
    message.in_reply_to = parsed.in_reply_to.clone();
    message.references = parsed.references.clone();
    message.from = parsed.from.clone();
    message.to = parsed.to.clone();
    message.cc = parsed.cc.clone();
    message.bcc = parsed.bcc.clone();
    message.reply_to = parsed.reply_to.clone();
    message.subject = parsed.subject.clone();
    if let Some(sent_at) = parsed.sent_at {
        message.sent_at = sent_at;
        message.received_at = payload.internal_date.unwrap_or(sent_at);
    }
}

fn read_header_only_message(
    account_id: AccountId,
    message_id: MessageId,
    payload: &HydratedPayload,
    collection_ids: Vec<(CollectionId, Option<u32>)>,
) -> IngestMessage {
    let mut message = message_shell(account_id, message_id, payload);
    let parsed =
        payload.raw_headers.as_deref().and_then(|headers| {
            match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                parse_mime_message(headers)
            })) {
                Ok(Ok(parsed)) => Some(parsed),
                Ok(Err(_)) => None,
                Err(_) => {
                    tracing::warn!(
                        account_id = %account_id,
                        remote_id = %payload.remote_id,
                        "recovered from panic while parsing inbound message headers"
                    );
                    None
                }
            }
        });
    if let Some(parsed) = &parsed {
        adopt_headers(&mut message, parsed, payload);
        message.body_cache_state = BodyCacheState::HeadersOnly;
    }
    IngestMessage {
        message,
        remote_thread_id: payload.remote_thread_id.clone(),
        collection_ids,
        attachments: Vec::new(),
        invite_links: Vec::new(),
    }
}

struct ParsedMessageContent {
    parsed: ParsedMimeMessage,
    referenced_html_cids: HashSet<String>,
    parsed_calendars: Vec<(String, pigeon_core::ical::ParsedIcalDocument, ItipMethod)>,
    ast: pigeon_core::email_ast::EmailAst,
}

fn parse_untrusted_message_content(
    raw: &[u8],
    payload: &HydratedPayload,
) -> Option<ParsedMessageContent> {
    let parsed = parse_mime_message(raw).ok()?;
    let referenced_html_cids = parsed
        .text_html
        .as_deref()
        .map(extract_html_referenced_cids)
        .unwrap_or_default();

    let mut first_banner: Option<CalendarInviteBanner> = None;
    let mut parsed_calendars = Vec::new();
    for cal_part in &parsed.calendar_parts {
        let Ok(ical_doc) = parse_icalendar(&cal_part.raw_ics) else {
            continue;
        };
        let method = ical_doc
            .method
            .or(cal_part.method)
            .unwrap_or(ItipMethod::Request);
        if let Some(ev) = ical_doc.events.first() {
            first_banner.get_or_insert_with(|| CalendarInviteBanner {
                ical_uid: ev.uid.clone(),
                summary: ev.summary.clone(),
                start_utc: ev.start_utc,
                end_utc: ev.end_utc,
                organizer: ev.organizer.clone(),
                location: ev.location.clone(),
                conference_url: ev.conference_url.clone(),
                method,
                self_rsvp: None,
            });
        }
        parsed_calendars.push((cal_part.raw_ics.clone(), ical_doc, method));
    }

    let mut known_cids: BTreeSet<String> = parsed.cid_map.keys().cloned().collect();
    for deferred in &payload.deferred_attachments {
        if let Some(cid) = deferred.content_id.as_deref() {
            let normalized = cid
                .trim()
                .trim_matches(|ch| ch == '<' || ch == '>')
                .to_ascii_lowercase();
            if !normalized.is_empty() {
                known_cids.insert(normalized);
            }
        }
    }
    let ast = build_email_ast(&EmailBodyInput {
        html: parsed.text_html.as_deref(),
        plain_text: parsed.text_plain.as_deref(),
        known_cids: &known_cids,
        calendar_banner: first_banner,
    });

    Some(ParsedMessageContent {
        parsed,
        referenced_html_cids,
        parsed_calendars,
        ast,
    })
}

/// Stores the source and the rendered body of a message. Its attachments are only listed: they
/// are in the source, and are written out when one is opened.
fn read_full_message(
    store: &PimStore,
    account_id: AccountId,
    message_id: MessageId,
    raw: &[u8],
    payload: &HydratedPayload,
    collection_ids: Vec<(CollectionId, Option<u32>)>,
    mut inbound_itip: Option<&mut Vec<InboundItip>>,
) -> Result<IngestMessage, PortError> {
    let mut message = message_shell(account_id, message_id, payload);
    let raw_blob = store
        .blobs()
        .write_raw_eml(account_id, raw)
        .map_err(map_store_err)?;
    message.raw_eml_relpath = Some(raw_blob.relpath);
    message.body_cache_state = BodyCacheState::BodyCached;

    let mut attachments = Vec::new();
    let mut invite_links: Vec<InviteLink> = Vec::new();
    let mut referenced_html_cids: Option<HashSet<String>> = None;

    let parsed_outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        parse_untrusted_message_content(raw, payload)
    }));

    match parsed_outcome {
        Ok(Some(content)) => {
            referenced_html_cids = Some(content.referenced_html_cids);
            adopt_headers(&mut message, &content.parsed, payload);
            for (raw_ics, ical_doc, method) in content.parsed_calendars {
                let safe_ics = strip_valarms_from_ics(&raw_ics);
                if let Some(queue) = inbound_itip.as_deref_mut() {
                    queue.push(InboundItip {
                        raw_ics: safe_ics.clone(),
                        senders: content.parsed.from.clone(),
                        reply_to: content.parsed.reply_to.clone(),
                    });
                }
                let ics_relpath = store
                    .blobs()
                    .write_ics(account_id, &safe_ics)
                    .map(|b| b.relpath)
                    .unwrap_or_default();
                for ev in &ical_doc.events {
                    let is_part_of_series = ev.recurrence_id_utc.is_some()
                        && ical_doc
                            .events
                            .iter()
                            .any(|other| other.uid == ev.uid && other.recurrence_id_utc.is_none());
                    if is_part_of_series {
                        continue;
                    }
                    invite_links.push(ev.to_invite_link(
                        method,
                        message_id,
                        message.thread_id,
                        account_id,
                        ics_relpath.clone(),
                    ));
                }
            }

            message.sanitized_html_relpath = Some(
                store
                    .blobs()
                    .write_email_ast(account_id, message_id, &content.ast)
                    .map_err(map_store_err)?,
            );
            if !content.ast.novel_snippet.is_empty() {
                message.novel_snippet = content.ast.novel_snippet;
            }
            message.plain_search_text = content.ast.plain_search_text;

            attachments = content
                .parsed
                .attachments
                .into_iter()
                .map(|attachment| AttachmentMeta {
                    id: AttachmentId::new_v7(),
                    message_id,
                    thread_id: message.thread_id,
                    remote_part_id: attachment.part_id,
                    filename: attachment.filename,
                    mime_type: attachment.mime_type,
                    byte_size: attachment.byte_size,
                    content_id: attachment.content_id,
                    is_inline: attachment.is_inline,
                    is_calendar_invite: attachment.is_calendar_invite,
                    sha256_hex: Some(attachment.sha256_hex),
                    local_cache_relpath: None,
                })
                .collect();
        }
        Ok(None) => {}
        Err(_) => {
            tracing::warn!(
                account_id = %account_id,
                remote_id = %payload.remote_id,
                "recovered from panic while parsing inbound message; storing safe fallback stub"
            );
            let fallback_text = if message.novel_snippet.is_empty() {
                "This message could not be parsed safely."
            } else {
                message.novel_snippet.as_str()
            };
            let empty_cids = BTreeSet::new();
            let fallback_ast = build_email_ast(&EmailBodyInput {
                html: None,
                plain_text: Some(fallback_text),
                known_cids: &empty_cids,
                calendar_banner: None,
            });
            message.sanitized_html_relpath = store
                .blobs()
                .write_email_ast(account_id, message_id, &fallback_ast)
                .ok();
            if message.novel_snippet.is_empty() {
                message.novel_snippet = fallback_ast.novel_snippet;
            }
            if message.plain_search_text.is_empty() {
                message.plain_search_text = fallback_ast.plain_search_text;
            }
        }
    }

    for deferred in &payload.deferred_attachments {
        if attachments
            .iter()
            .any(|existing| existing.remote_part_id == deferred.remote_part_id)
        {
            continue;
        }
        let disposition = if deferred.is_inline {
            PartDisposition::Inline
        } else {
            PartDisposition::Attachment
        };
        let is_inline = classify_attachment_is_inline(
            &deferred.mime_type,
            disposition,
            !deferred.filename.trim().is_empty(),
            deferred.content_id.as_deref(),
            deferred.is_calendar_invite,
            referenced_html_cids.as_ref(),
        );
        attachments.push(AttachmentMeta {
            id: AttachmentId::new_v7(),
            message_id,
            thread_id: message.thread_id,
            remote_part_id: deferred.remote_part_id.clone(),
            filename: deferred.filename.clone(),
            mime_type: deferred.mime_type.clone(),
            byte_size: deferred.byte_size,
            content_id: deferred.content_id.clone(),
            is_inline,
            is_calendar_invite: deferred.is_calendar_invite,
            sha256_hex: None,
            local_cache_relpath: None,
        });
    }

    Ok(IngestMessage {
        message,
        remote_thread_id: payload.remote_thread_id.clone(),
        collection_ids,
        attachments,
        invite_links,
    })
}

const GOOGLE_CALENDAR_NOTIFIER: &str = "calendar-notification@google.com";

fn is_spam_or_trash_collection(remote_id: &str, role: Option<SystemRole>) -> bool {
    if matches!(role, Some(SystemRole::Spam | SystemRole::Trash)) {
        return true;
    }
    if matches!(
        well_known_system_role(remote_id),
        Some(SystemRole::Spam | SystemRole::Trash)
    ) {
        return true;
    }
    let leaf = remote_id
        .rsplit(['/', '.'])
        .next()
        .unwrap_or(remote_id)
        .trim()
        .to_ascii_lowercase();
    matches!(
        leaf.as_str(),
        "spam"
            | "junk"
            | "junk e-mail"
            | "junk email"
            | "bulk mail"
            | "trash"
            | "deleted"
            | "deleted items"
            | "deleted messages"
            | "bin"
    )
}

struct InboundItip {
    raw_ics: String,
    senders: Vec<EmailAddress>,
    reply_to: Vec<EmailAddress>,
}

impl InboundItip {
    fn single_sender(&self) -> Option<&EmailAddress> {
        (self.senders.len() == 1).then(|| &self.senders[0])
    }

    fn sender_matches_organizer(&self, organizer_email: &str) -> bool {
        let Some(sender) = self.single_sender() else {
            return false;
        };
        if sender.email.eq_ignore_ascii_case(organizer_email) {
            return true;
        }
        sender.email.eq_ignore_ascii_case(GOOGLE_CALENDAR_NOTIFIER)
            && self.reply_to.len() == 1
            && self.reply_to[0].email.eq_ignore_ascii_case(organizer_email)
    }

    fn sender_matches_attendee(&self, attendee_email: &str) -> bool {
        self.single_sender()
            .is_some_and(|sender| sender.email.eq_ignore_ascii_case(attendee_email))
    }
}

pub(crate) fn account_identity(
    store: &PimStore,
    account_id: AccountId,
) -> Result<AttendeeIdentitySet, PortError> {
    let account = store
        .get_account(account_id)
        .map_err(map_store_err)?
        .ok_or_else(|| PortError::NotFound(format!("account {account_id}")))?;
    let sender_name = account.outbound_sender_name().map(str::to_string);
    Ok(AttendeeIdentitySet::new(account.primary_email).with_display_name(sender_name))
}

/// Applies an emailed invitation, reply or cancellation after verifying sender authorization.
fn follow_inbound_itip(
    store: &PimStore,
    account_id: AccountId,
    inbound: &InboundItip,
    now: DateTime<Utc>,
) -> Result<(), PortError> {
    let safe_ics = strip_valarms_from_ics(&inbound.raw_ics);
    let Ok(parsed) = parse_icalendar(&safe_ics) else {
        return Ok(());
    };
    let identity = account_identity(store, account_id)?;
    if inbound.single_sender().is_none() {
        tracing::warn!(
            account_id = %account_id,
            sender_count = inbound.senders.len(),
            "rejecting inbound emailed iTIP message without a single From mailbox"
        );
        return Ok(());
    }
    let method = parsed.method.unwrap_or(ItipMethod::Request);
    if method != ItipMethod::Reply {
        // What the user sent to guests comes back from the Sent folder. A guest who was taken
        // off the list got a CANCEL, but the event itself goes on.
        let is_own_message = inbound
            .senders
            .iter()
            .chain(
                parsed
                    .events
                    .iter()
                    .filter_map(|event| event.organizer.as_ref()),
            )
            .any(|address| identity.matches_address(&address.email));
        if is_own_message {
            return Ok(());
        }
    }
    if matches!(method, ItipMethod::Request | ItipMethod::Cancel) {
        let mut authorized_revisions = Vec::new();
        for event in &parsed.events {
            let Some(org) = event.organizer.as_ref() else {
                tracing::warn!(
                    account_id = %account_id,
                    uid = %event.uid,
                    "ignoring inbound emailed iTIP REQUEST/CANCEL missing ORGANIZER"
                );
                return Ok(());
            };
            if !inbound.sender_matches_organizer(&org.email) {
                tracing::warn!(
                    account_id = %account_id,
                    uid = %event.uid,
                    organizer = %org.email,
                    "rejecting spoofed inbound iTIP REQUEST/CANCEL whose From header does not match ORGANIZER"
                );
                return Ok(());
            }
            let existing = store
                .get_events_by_ical_uid(account_id, &event.uid)
                .map_err(map_store_err)?;
            for stored in &existing {
                let Some(stored_org) = stored
                    .organizer
                    .as_ref()
                    .filter(|org| !org.email.trim().is_empty())
                else {
                    tracing::warn!(
                        account_id = %account_id,
                        uid = %event.uid,
                        "rejecting inbound emailed iTIP REQUEST/CANCEL targeting personal event without organizer"
                    );
                    return Ok(());
                };
                if identity.matches_address(&stored_org.email) {
                    tracing::warn!(
                        account_id = %account_id,
                        uid = %event.uid,
                        "rejecting inbound emailed iTIP REQUEST/CANCEL targeting locally organized event"
                    );
                    return Ok(());
                }
                if !stored_org.email.eq_ignore_ascii_case(&org.email)
                    || !inbound.sender_matches_organizer(&stored_org.email)
                {
                    tracing::warn!(
                        account_id = %account_id,
                        uid = %event.uid,
                        stored_organizer = %stored_org.email,
                        incoming_organizer = %org.email,
                        "rejecting inbound iTIP REQUEST/CANCEL whose ORGANIZER does not match stored event"
                    );
                    return Ok(());
                }
            }
            authorized_revisions.push(InviteRevision {
                key: InviteKey {
                    account_id,
                    ical_uid: event.uid.clone(),
                    recurrence_id_utc: event.recurrence_id_utc,
                },
                sequence: event.sequence,
                dtstamp_utc: event.dtstamp_utc,
                is_cancelled: method == ItipMethod::Cancel,
            });
        }
        store
            .record_invite_revisions(authorized_revisions)
            .map_err(map_store_err)?;
    }
    apply_itip_to_calendars_with_auth(store, account_id, &safe_ics, &identity, Some(inbound), now)
}

/// Mail never changes a read-only calendar. Without one the user can edit, nothing happens.
pub(crate) fn apply_itip_to_calendars(
    store: &PimStore,
    account_id: AccountId,
    raw_ics: &str,
    identity: &AttendeeIdentitySet,
    now: DateTime<Utc>,
) -> Result<(), PortError> {
    apply_itip_to_calendars_with_auth(store, account_id, raw_ics, identity, None, now)
}

fn apply_itip_to_calendars_with_auth(
    store: &PimStore,
    account_id: AccountId,
    raw_ics: &str,
    identity: &AttendeeIdentitySet,
    inbound_auth: Option<&InboundItip>,
    now: DateTime<Utc>,
) -> Result<(), PortError> {
    let Ok(parsed_doc) = parse_icalendar(raw_ics) else {
        return Ok(());
    };
    let mut calendars = store
        .list_calendars(Some(account_id))
        .map_err(map_store_err)?;
    calendars.retain(|calendar| calendar.is_writable);
    let Some(default_calendar) = calendars
        .iter()
        .find(|calendar| calendar.is_primary)
        .or_else(|| calendars.first())
    else {
        return Ok(());
    };

    let mut existing_states = Vec::new();
    let mut existing_models = Vec::new();
    let mut seen_uids = BTreeSet::new();
    for parsed_ev in &parsed_doc.events {
        if !seen_uids.insert(parsed_ev.uid.clone()) {
            continue;
        }
        let mut local_events = store
            .get_events_by_ical_uid(account_id, &parsed_ev.uid)
            .map_err(map_store_err)?;
        local_events.retain(|event| calendars.iter().any(|cal| cal.id == event.calendar_id));
        for ev in local_events {
            let attendees = store.get_event_attendees(ev.id).map_err(map_store_err)?;
            existing_states.push(ExistingEventState::new(&ev, attendees.clone()));
            existing_models.push((ev, attendees));
        }
    }

    let Ok(actions) = process_inbound_itip(raw_ics, &existing_states) else {
        return Ok(());
    };

    let server_collects_answers = store
        .get_account(account_id)
        .map_err(map_store_err)?
        .is_some_and(|account| account.cal_capabilities.supports_caldav_auto_schedule);
    let window_of = |calendar_id: CalendarId| {
        let tz = calendars
            .iter()
            .find(|c| c.id == calendar_id)
            .and_then(|c| c.timezone_iana.parse::<Tz>().ok())
            .unwrap_or(Tz::UTC);
        CalendarExpansionWindow::rolling_around(now, tz)
    };

    let mut by_calendar: HashMap<CalendarId, Vec<CalendarDeltaItem>> = HashMap::new();
    for action in &actions {
        if let Some(inbound) = inbound_auth {
            match action {
                ItipIngestAction::UpdateAttendeePartstat {
                    uid,
                    recurrence_id_utc,
                    attendee_email,
                    ..
                } => {
                    if !inbound.sender_matches_attendee(attendee_email) {
                        tracing::warn!(
                            account_id = %account_id,
                            uid = %uid,
                            attendee = %attendee_email,
                            "ignoring inbound iTIP REPLY attendee update not matching email From sender"
                        );
                        continue;
                    }
                    let organized_by_local_user = existing_models
                        .iter()
                        .find(|(e, _)| {
                            e.ical_uid == *uid && e.recurrence_id_utc == *recurrence_id_utc
                        })
                        .or_else(|| existing_models.iter().find(|(e, _)| e.ical_uid == *uid))
                        .and_then(|(e, _)| e.organizer.as_ref())
                        .is_some_and(|org| identity.matches_address(&org.email));
                    if !organized_by_local_user {
                        tracing::warn!(
                            account_id = %account_id,
                            uid = %uid,
                            "ignoring inbound iTIP REPLY for event not organized by local account"
                        );
                        continue;
                    }
                }
                ItipIngestAction::UpsertRequest { parsed: ev, .. }
                | ItipIngestAction::CancelOccurrence { parsed: ev, .. } => {
                    let Some(org) = ev.organizer.as_ref() else {
                        continue;
                    };
                    if !inbound.sender_matches_organizer(&org.email) {
                        continue;
                    }
                    let conflicts_with_existing = existing_models
                        .iter()
                        .filter(|(e, _)| e.ical_uid == ev.uid)
                        .any(|(e, _)| match e.organizer.as_ref() {
                            None => true,
                            Some(stored_org) if stored_org.email.trim().is_empty() => true,
                            Some(stored_org) => {
                                identity.matches_address(&stored_org.email)
                                    || !stored_org.email.eq_ignore_ascii_case(&org.email)
                            }
                        });
                    if conflicts_with_existing {
                        continue;
                    }
                }
                ItipIngestAction::CancelSeries { uid, .. } => {
                    let conflicts_with_existing = existing_models
                        .iter()
                        .filter(|(e, _)| e.ical_uid == *uid)
                        .any(|(e, _)| match e.organizer.as_ref() {
                            None => true,
                            Some(stored_org) if stored_org.email.trim().is_empty() => true,
                            Some(stored_org) => {
                                identity.matches_address(&stored_org.email)
                                    || !inbound.sender_matches_organizer(&stored_org.email)
                            }
                        });
                    if conflicts_with_existing {
                        continue;
                    }
                }
                ItipIngestAction::IgnoredStale { .. } => {}
            }
        }
        if !server_collects_answers
            && let Some(event) = event_with_new_answer(action, &existing_models, identity)
        {
            upload_answer(store, event, action, window_of(event.calendar_id))?;
            continue;
        }
        match action {
            ItipIngestAction::UpsertRequest { parsed: ev, .. }
            | ItipIngestAction::CancelOccurrence { parsed: ev, .. } => {
                let matched_existing = existing_models.iter().find(|(e, _)| {
                    e.ical_uid == ev.uid && e.recurrence_id_utc == ev.recurrence_id_utc
                });
                let master_calendar_id = existing_models
                    .iter()
                    .find(|(e, _)| e.ical_uid == ev.uid)
                    .map(|(e, _)| e.calendar_id);
                let target_cal_id = matched_existing
                    .map(|(e, _)| e.calendar_id)
                    .or(master_calendar_id)
                    .unwrap_or(default_calendar.id);

                let (mut model_ev, mut attendees) =
                    parsed_event_to_model(ev, account_id, target_cal_id, "", None, identity);
                if let Some((prev_ev, _)) = matched_existing {
                    model_ev.id = prev_ev.id;
                    model_ev.remote_id_or_href = prev_ev.remote_id_or_href.clone();
                    model_ev.remote_etag = prev_ev.remote_etag.clone();
                    for att in &mut attendees {
                        att.event_id = model_ev.id;
                    }
                }
                by_calendar.entry(target_cal_id).or_default().push(
                    CalendarDeltaItem::EventUpserted {
                        event: Box::new(model_ev),
                        attendees,
                        raw_ics: Some(raw_ics.to_string()),
                    },
                );
            }
            ItipIngestAction::UpdateAttendeePartstat { uid, .. }
            | ItipIngestAction::CancelSeries { uid, .. } => {
                let target_rec = match action {
                    ItipIngestAction::UpdateAttendeePartstat {
                        recurrence_id_utc, ..
                    } => *recurrence_id_utc,
                    _ => None,
                };
                if let Some((prev_ev, prev_atts)) = existing_models
                    .iter()
                    .find(|(e, _)| e.ical_uid == *uid && e.recurrence_id_utc == target_rec)
                {
                    let mut updated_ev = prev_ev.clone();
                    let mut updated_atts = prev_atts.clone();
                    if apply_itip_action_to_event(&mut updated_ev, &mut updated_atts, action) {
                        by_calendar.entry(prev_ev.calendar_id).or_default().push(
                            CalendarDeltaItem::EventUpserted {
                                event: Box::new(updated_ev),
                                attendees: updated_atts,
                                raw_ics: None,
                            },
                        );
                    }
                }
            }
            ItipIngestAction::IgnoredStale { .. } => {}
        }
    }

    for (calendar_id, delta_items) in by_calendar {
        if delta_items.is_empty() {
            continue;
        }
        let window = window_of(calendar_id);
        apply_calendar_delta_blocking(
            store,
            account_id,
            calendar_id,
            delta_items,
            None,
            false,
            window,
        )?;
    }

    Ok(())
}

/// The user's own event that a reply tells something new about.
fn event_with_new_answer<'a>(
    action: &ItipIngestAction,
    events: &'a [(CalendarEvent, Vec<EventAttendee>)],
    identity: &AttendeeIdentitySet,
) -> Option<&'a CalendarEvent> {
    let ItipIngestAction::UpdateAttendeePartstat {
        uid,
        recurrence_id_utc,
        attendee_email,
        partstat,
        ..
    } = action
    else {
        return None;
    };
    let (event, attendees) = events.iter().find(|(event, _)| {
        event.ical_uid == *uid && event.recurrence_id_utc == *recurrence_id_utc
    })?;
    let organizer = event.organizer.as_ref()?;
    let is_new = attendees.iter().any(|attendee| {
        attendee.email.eq_ignore_ascii_case(attendee_email) && attendee.partstat != *partstat
    });
    (is_new && identity.matches_address(&organizer.email)).then_some(event)
}

/// Puts a guest's answer in the event on the server. A server that does not read the replies
/// itself would otherwise bring the old answer back with its next version of the event.
fn upload_answer(
    store: &PimStore,
    event: &CalendarEvent,
    answer: &ItipIngestAction,
    window: CalendarExpansionWindow,
) -> Result<(), PortError> {
    let key = CalendarSeriesKey {
        account_id: event.account_id,
        calendar_id: event.calendar_id,
        ical_uid: event.ical_uid.clone(),
    };
    let window = OccurrenceWindow {
        start: window.window_start,
        end: window.window_end,
        display_tz: window.display_tz,
    };
    let answer = answer.clone();
    store
        .change_calendar_series(key, window, move |series| {
            let mut members = series.into_members();
            for member in &mut members {
                apply_itip_action_to_event(&mut member.event, &mut member.attendees, &answer);
            }
            Ok(EventSeries::from_members(members))
        })
        .map_err(map_store_err)?;
    Ok(())
}

fn resolve_remote_mutation_blocking(
    store: &PimStore,
    mutation_id: MutationId,
    op: &OutboxOp,
) -> Result<RemoteMutation, PortError> {
    let remote_threads = |thread_ids: &[ThreadId]| {
        store
            .resolve_thread_remote_ids(thread_ids)
            .map_err(map_store_err)
    };
    let copies = || {
        store
            .copies_for_mutation(mutation_id)
            .map_err(map_store_err)
    };
    match op {
        OutboxOp::SetThreadsDone {
            thread_ids,
            is_done,
        } => Ok(RemoteMutation::SetThreadsDone {
            remote_thread_ids: remote_threads(thread_ids)?,
            copies: copies()?,
            is_done: *is_done,
        }),
        OutboxOp::MoveThreads {
            thread_ids,
            add_collections,
            remove_collections,
        } => Ok(RemoteMutation::MoveThreads {
            remote_thread_ids: remote_threads(thread_ids)?,
            copies: copies()?,
            add_collection_remote_ids: store
                .resolve_collection_remote_ids(add_collections)
                .map_err(map_store_err)?,
            remove_collection_remote_ids: store
                .resolve_collection_remote_ids(remove_collections)
                .map_err(map_store_err)?,
        }),
        OutboxOp::TrashThreads { thread_ids } => Ok(RemoteMutation::TrashThreads {
            remote_thread_ids: remote_threads(thread_ids)?,
            copies: copies()?,
        }),
        OutboxOp::UntrashThreads {
            thread_ids,
            restore_to_inbox,
        } => Ok(RemoteMutation::UntrashThreads {
            remote_thread_ids: remote_threads(thread_ids)?,
            copies: copies()?,
            restore_to_inbox: *restore_to_inbox,
        }),
        OutboxOp::SetThreadsSpam {
            thread_ids,
            is_spam,
        } => Ok(RemoteMutation::SetThreadsSpam {
            remote_thread_ids: remote_threads(thread_ids)?,
            copies: copies()?,
            is_spam: *is_spam,
        }),
        OutboxOp::DeleteThreadsForever { thread_ids } => Ok(RemoteMutation::DeleteForever {
            remote_thread_ids: remote_threads(thread_ids)?,
            remote_message_ids: store
                .message_remote_ids_for_mutation(mutation_id)
                .map_err(map_store_err)?,
            copies: copies()?,
        }),
        OutboxOp::EmptyCollection {
            collection_id,
            thread_ids,
            below_uid,
        } => {
            let folder = store
                .resolve_collection_remote_ids(&[*collection_id])
                .map_err(map_store_err)?;
            Ok(RemoteMutation::EmptyFolder {
                collection_remote_id: folder.into_iter().next().unwrap_or_default(),
                remote_message_ids: store
                    .resolve_collection_message_remote_ids(*collection_id, thread_ids)
                    .map_err(map_store_err)?,
                uids: store
                    .copies_in_collection(*collection_id, thread_ids)
                    .map_err(map_store_err)?,
                below_uid: *below_uid,
            })
        }
        OutboxOp::SetReadState {
            message_ids,
            is_unread,
        } => Ok(RemoteMutation::SetReadState {
            remote_message_ids: store
                .resolve_message_remote_ids(message_ids)
                .map_err(map_store_err)?,
            is_unread: *is_unread,
        }),
        OutboxOp::SetStarredState {
            message_ids,
            is_starred,
        } => Ok(RemoteMutation::SetStarredState {
            remote_message_ids: store
                .resolve_message_remote_ids(message_ids)
                .map_err(map_store_err)?,
            is_starred: *is_starred,
        }),
        OutboxOp::UpsertDraft {
            draft_message_id,
            remote_draft_id,
            raw_eml_relpath,
        } => {
            let raw_rfc5322 = store
                .blobs()
                .read_raw_eml(raw_eml_relpath, None)
                .map_err(map_store_err)?;
            let resolved_draft_id = store
                .resolve_draft_remote_id(*draft_message_id)
                .map_err(map_store_err)?
                .or_else(|| remote_draft_id.clone());
            let remote_thread_id = store
                .resolve_message_thread_remote_id(*draft_message_id)
                .map_err(map_store_err)?;
            Ok(RemoteMutation::UpsertDraft {
                remote_draft_id: resolved_draft_id,
                remote_thread_id,
                raw_rfc5322,
            })
        }
        OutboxOp::DeleteDraft {
            draft_message_id,
            remote_draft_id,
        } => {
            let resolved = match remote_draft_id.clone() {
                Some(id) => Some(id),
                None => store
                    .resolve_draft_remote_id(*draft_message_id)
                    .map_err(map_store_err)?,
            };
            let id = resolved
                .ok_or_else(|| PortError::NotFound("remote draft id missing".to_string()))?;
            Ok(RemoteMutation::DeleteDraft {
                remote_draft_id: id,
            })
        }
        OutboxOp::SendMessage {
            optimistic_message_id,
            associated_remote_draft_id,
            rfc_message_id,
            raw_eml_relpath,
            smtp_transmitted,
        } => {
            let raw_rfc5322 = store
                .blobs()
                .read_raw_eml(raw_eml_relpath, None)
                .map_err(map_store_err)?;
            let remote_thread_id = store
                .resolve_message_thread_remote_id(*optimistic_message_id)
                .map_err(map_store_err)?;
            Ok(RemoteMutation::SendMessage {
                associated_remote_draft_id: associated_remote_draft_id.clone(),
                remote_thread_id,
                rfc_message_id: rfc_message_id.clone(),
                raw_rfc5322,
                smtp_transmitted: *smtp_transmitted,
            })
        }
    }
}

#[cfg(test)]
mod security_tests {
    use std::sync::Arc;

    use chrono::{TimeZone, Utc};
    use pigeon_core::ical::read_event_alarms;
    use pigeon_core::model::{
        Account, AccountSettings, Calendar, CalendarCapabilities, CalendarEvent, EventAttendee,
        EventId, EventStatus, ProviderCapabilities, ProviderKind, RsvpStatus,
    };
    use pigeon_store::{MemoryCredentialVault, StoreConfig};
    use tempfile::TempDir;

    use super::*;

    fn test_store_with_calendar(primary_email: &str) -> (TempDir, PimStore, AccountId, CalendarId) {
        let dir = TempDir::new().expect("tempdir");
        let cfg = StoreConfig::new(dir.path().join("pim.sqlite3"), dir.path().join("blobs"));
        let store =
            PimStore::open(cfg, Arc::new(MemoryCredentialVault::new())).expect("open store");
        let account_id = AccountId::new_v7();
        store
            .upsert_account(&Account {
                id: account_id,
                provider: ProviderKind::ImapSmtpCalDav,
                primary_email: primary_email.to_string(),
                display_name: "Me".to_string(),
                accent_color_hex: 0x3b82f6,
                mail_sync_cursor: SyncCursor::None,
                mail_capabilities: ProviderCapabilities::imap_smtp_default(),
                cal_capabilities: CalendarCapabilities::caldav_default(),
                settings: AccountSettings::default(),
                created_at: Utc::now(),
            })
            .expect("upsert account");
        let cal_id = CalendarId::new_v7();
        store
            .sync_account_calendars(
                account_id,
                vec![Calendar {
                    id: cal_id,
                    account_id,
                    remote_id_or_href: "primary".to_string(),
                    display_name: "Primary".to_string(),
                    color_hex: 0x3b82f6,
                    timezone_iana: "UTC".to_string(),
                    is_primary: true,
                    is_writable: true,
                    is_visible: true,
                    sync_token_or_ctag: None,
                }],
            )
            .expect("sync calendar");
        (dir, store, account_id, cal_id)
    }

    fn build_itip_eml(from: &str, reply_to: Option<&str>, ics: &str) -> Vec<u8> {
        let mut headers = format!(
            "From: {from}\r\nTo: me@example.com\r\nSubject: Invite\r\nMIME-Version: 1.0\r\n"
        );
        if let Some(rt) = reply_to {
            headers.push_str(&format!("Reply-To: {rt}\r\n"));
        }
        headers.push_str("Content-Type: text/calendar; method=REQUEST; charset=utf-8\r\n\r\n");
        headers.push_str(ics);
        headers.into_bytes()
    }

    #[test]
    fn inbound_itip_rejects_spam_spoofed_organizer_and_strips_valarms() {
        let (_dir, store, account_id, cal_id) = test_store_with_calendar("me@example.com");

        let invite_with_alarm = "\
BEGIN:VCALENDAR\r
VERSION:2.0\r
METHOD:REQUEST\r
BEGIN:VEVENT\r
UID:auth-test-1@example.com\r
SEQUENCE:1\r
DTSTAMP:20261201T090000Z\r
DTSTART:20261215T100000Z\r
DTEND:20261215T110000Z\r
SUMMARY:Legit Meeting\r
ORGANIZER:mailto:alice@example.com\r
ATTENDEE;PARTSTAT=NEEDS-ACTION:mailto:me@example.com\r
BEGIN:VALARM\r
ACTION:DISPLAY\r
TRIGGER:-PT15M\r
DESCRIPTION:Sneaky Alarm\r
END:VALARM\r
END:VEVENT\r
END:VCALENDAR\r
";

        // 1. Spam-only invite must be completely ignored for calendar ingestion.
        let spam_payload = HydratedPayload {
            remote_id: "imap:Spam:1".to_string(),
            remote_thread_id: None,
            collection_remote_ids: vec!["[Gmail]/Spam".to_string()],
            internal_date: Some(Utc::now()),
            is_unread: true,
            is_starred: false,
            is_draft: false,
            raw_rfc5322: Some(build_itip_eml("alice@example.com", None, invite_with_alarm)),
            raw_headers: None,
            snippet: None,
            deferred_attachments: Vec::new(),
        };
        apply_delta_batch_blocking(
            &store,
            account_id,
            vec![SyncDeltaItem::MessageUpserted(spam_payload)],
        )
        .expect("apply spam batch");
        assert!(
            store
                .get_events_by_ical_uid(account_id, "auth-test-1@example.com")
                .expect("query")
                .is_empty(),
            "spam iTIP must not create calendar events"
        );

        // 2. Spoofed From (mallory@evil.com forging ORGANIZER:alice@example.com) must be rejected.
        let spoof_payload = HydratedPayload {
            remote_id: "imap:INBOX:2".to_string(),
            remote_thread_id: None,
            collection_remote_ids: vec!["INBOX".to_string()],
            internal_date: Some(Utc::now()),
            is_unread: true,
            is_starred: false,
            is_draft: false,
            raw_rfc5322: Some(build_itip_eml(
                "mallory@evil.com",
                Some("alice@example.com"),
                invite_with_alarm,
            )),
            raw_headers: None,
            snippet: None,
            deferred_attachments: Vec::new(),
        };
        apply_delta_batch_blocking(
            &store,
            account_id,
            vec![SyncDeltaItem::MessageUpserted(spoof_payload)],
        )
        .expect("apply spoof batch");
        assert!(
            store
                .get_events_by_ical_uid(account_id, "auth-test-1@example.com")
                .expect("query")
                .is_empty(),
            "spoofed From header must not create calendar events"
        );

        // 3. Legitimate Google Calendar delegated invite (From calendar-notification@google.com + Reply-To alice) succeeds, with VALARM stripped.
        let gcal_payload = HydratedPayload {
            remote_id: "imap:INBOX:3".to_string(),
            remote_thread_id: None,
            collection_remote_ids: vec!["INBOX".to_string()],
            internal_date: Some(Utc::now()),
            is_unread: true,
            is_starred: false,
            is_draft: false,
            raw_rfc5322: Some(build_itip_eml(
                "calendar-notification@google.com",
                Some("alice@example.com"),
                invite_with_alarm,
            )),
            raw_headers: None,
            snippet: None,
            deferred_attachments: Vec::new(),
        };
        apply_delta_batch_blocking(
            &store,
            account_id,
            vec![SyncDeltaItem::MessageUpserted(gcal_payload)],
        )
        .expect("apply legit gcal batch");
        let events = store
            .get_events_by_ical_uid(account_id, "auth-test-1@example.com")
            .expect("query");
        assert_eq!(events.len(), 1);
        let stored_ics_rel = events[0]
            .raw_ics_relpath
            .as_deref()
            .expect("raw_ics_relpath");
        let stored_ics = store
            .blobs()
            .read_ics(stored_ics_rel, None)
            .expect("read ics");
        let alarms = read_event_alarms(&stored_ics).expect("read alarms");
        assert!(
            alarms.iter().all(|a| a.triggers.is_empty()),
            "emailed iTIP VALARM must be stripped"
        );

        // 4. Forged REPLY from mallory@evil.com trying to mark bob@example.com as DECLINED on user's own event must be rejected.
        let own_event_id = EventId::new_v7();
        let own_event = CalendarEvent {
            id: own_event_id,
            calendar_id: cal_id,
            account_id,
            remote_id_or_href: "own-1".to_string(),
            remote_etag: None,
            ical_uid: "own-event@example.com".to_string(),
            recurrence_id_utc: None,
            sequence: 1,
            summary: "My Board Meeting".to_string(),
            description: String::new(),
            location: None,
            conference_url: None,
            start_utc: Utc.with_ymd_and_hms(2026, 12, 20, 10, 0, 0).unwrap(),
            end_utc: Utc.with_ymd_and_hms(2026, 12, 20, 11, 0, 0).unwrap(),
            timezone_iana: "UTC".to_string(),
            is_all_day: false,
            all_day_start_date: None,
            all_day_end_date: None,
            rrule: None,
            rdates_utc: Vec::new(),
            exdates_utc: Vec::new(),
            status: EventStatus::Confirmed,
            organizer: Some(EmailAddress::new(Some("Me"), "me@example.com")),
            organizer_dtstamp_utc: Some(Utc.with_ymd_and_hms(2026, 12, 1, 9, 0, 0).unwrap()),
            self_rsvp: Some(RsvpStatus::Accepted),
            raw_ics_relpath: None,
        };
        let bob = EventAttendee {
            event_id: own_event_id,
            email: "bob@example.com".to_string(),
            display_name: Some("Bob".to_string()),
            partstat: RsvpStatus::Accepted,
            rsvp_requested: true,
            is_organizer: false,
            is_self: false,
            attendee_dtstamp_utc: None,
            comment: None,
        };
        apply_calendar_delta_blocking(
            &store,
            account_id,
            cal_id,
            vec![CalendarDeltaItem::EventUpserted {
                event: Box::new(own_event),
                attendees: vec![bob],
                raw_ics: None,
            }],
            None,
            false,
            CalendarExpansionWindow::rolling_around(Utc::now(), Tz::UTC),
        )
        .expect("seed own event");

        let forged_reply = "\
BEGIN:VCALENDAR\r
VERSION:2.0\r
METHOD:REPLY\r
BEGIN:VEVENT\r
UID:own-event@example.com\r
SEQUENCE:1\r
DTSTAMP:20261202T100000Z\r
DTSTART:20261220T100000Z\r
DTEND:20261220T110000Z\r
ORGANIZER:mailto:me@example.com\r
ATTENDEE;PARTSTAT=DECLINED:mailto:bob@example.com\r
END:VEVENT\r
END:VCALENDAR\r
";
        let forged_reply_payload = HydratedPayload {
            remote_id: "imap:INBOX:4".to_string(),
            remote_thread_id: None,
            collection_remote_ids: vec!["INBOX".to_string()],
            internal_date: Some(Utc::now()),
            is_unread: true,
            is_starred: false,
            is_draft: false,
            raw_rfc5322: Some(build_itip_eml("mallory@evil.com", None, forged_reply)),
            raw_headers: None,
            snippet: None,
            deferred_attachments: Vec::new(),
        };
        apply_delta_batch_blocking(
            &store,
            account_id,
            vec![SyncDeltaItem::MessageUpserted(forged_reply_payload)],
        )
        .expect("apply forged reply");
        let attendees_after = store
            .get_event_attendees(own_event_id)
            .expect("get attendees");
        assert_eq!(attendees_after[0].partstat, RsvpStatus::Accepted);

        // 5. Forged CANCEL from mallory@evil.com trying to cancel user's own event must be rejected.
        let forged_cancel = "\
BEGIN:VCALENDAR\r
VERSION:2.0\r
METHOD:CANCEL\r
BEGIN:VEVENT\r
UID:own-event@example.com\r
SEQUENCE:9\r
DTSTAMP:20261205T100000Z\r
DTSTART:20261220T100000Z\r
DTEND:20261220T110000Z\r
ORGANIZER:mailto:mallory@evil.com\r
STATUS:CANCELLED\r
END:VEVENT\r
END:VCALENDAR\r
";
        let forged_cancel_payload = HydratedPayload {
            remote_id: "imap:INBOX:5".to_string(),
            remote_thread_id: None,
            collection_remote_ids: vec!["INBOX".to_string()],
            internal_date: Some(Utc::now()),
            is_unread: true,
            is_starred: false,
            is_draft: false,
            raw_rfc5322: Some(build_itip_eml("mallory@evil.com", None, forged_cancel)),
            raw_headers: None,
            snippet: None,
            deferred_attachments: Vec::new(),
        };
        apply_delta_batch_blocking(
            &store,
            account_id,
            vec![SyncDeltaItem::MessageUpserted(forged_cancel_payload)],
        )
        .expect("apply forged cancel");
        let own_after = store
            .get_events_by_ical_uid(account_id, "own-event@example.com")
            .expect("query own event");
        assert_eq!(own_after[0].status, EventStatus::Confirmed);

        // 6. Comment-spoofed From header and multi-mailbox From header must both be rejected for iTIP.
        let comment_spoof_invite = "\
BEGIN:VCALENDAR\r
VERSION:2.0\r
METHOD:REQUEST\r
BEGIN:VEVENT\r
UID:comment-spoof-uid@example.com\r
SEQUENCE:1\r
DTSTAMP:20261206T100000Z\r
DTSTART:20261221T100000Z\r
DTEND:20261221T110000Z\r
SUMMARY:Fake Boss Meeting\r
ORGANIZER:mailto:boss@corp.com\r
ATTENDEE;RSVP=TRUE:mailto:me@example.com\r
END:VEVENT\r
END:VCALENDAR\r
";
        let comment_spoof_payload = HydratedPayload {
            remote_id: "imap:INBOX:6".to_string(),
            remote_thread_id: None,
            collection_remote_ids: vec!["INBOX".to_string()],
            internal_date: Some(Utc::now()),
            is_unread: true,
            is_starred: false,
            is_draft: false,
            raw_rfc5322: Some(build_itip_eml(
                "attacker@evil.com (=?utf-8?q?x?= <boss@corp.com>)",
                None,
                comment_spoof_invite,
            )),
            raw_headers: None,
            snippet: None,
            deferred_attachments: Vec::new(),
        };
        apply_delta_batch_blocking(
            &store,
            account_id,
            vec![SyncDeltaItem::MessageUpserted(comment_spoof_payload)],
        )
        .expect("apply comment spoof batch");
        assert!(
            store
                .get_events_by_ical_uid(account_id, "comment-spoof-uid@example.com")
                .expect("query")
                .is_empty(),
            "comment-spoofed From must not authenticate as boss@corp.com"
        );

        let multi_from_payload = HydratedPayload {
            remote_id: "imap:INBOX:7".to_string(),
            remote_thread_id: None,
            collection_remote_ids: vec!["INBOX".to_string()],
            internal_date: Some(Utc::now()),
            is_unread: true,
            is_starred: false,
            is_draft: false,
            raw_rfc5322: Some(build_itip_eml(
                "attacker@evil.com, boss@corp.com",
                None,
                comment_spoof_invite,
            )),
            raw_headers: None,
            snippet: None,
            deferred_attachments: Vec::new(),
        };
        apply_delta_batch_blocking(
            &store,
            account_id,
            vec![SyncDeltaItem::MessageUpserted(multi_from_payload)],
        )
        .expect("apply multi-from batch");
        assert!(
            store
                .get_events_by_ical_uid(account_id, "comment-spoof-uid@example.com")
                .expect("query")
                .is_empty(),
            "multi-mailbox From header must be rejected for iTIP authentication"
        );

        // 7. Personal local event with organizer == None must not be overwritten or cancelled by emailed iTIP.
        let personal_event_id = EventId::new_v7();
        let personal_event = CalendarEvent {
            id: personal_event_id,
            calendar_id: cal_id,
            account_id,
            remote_id_or_href: "personal-1".to_string(),
            remote_etag: None,
            ical_uid: "personal-local-uid@pigeon.local".to_string(),
            recurrence_id_utc: None,
            sequence: 0,
            summary: "Doctor Appointment".to_string(),
            description: String::new(),
            location: None,
            conference_url: None,
            start_utc: Utc.with_ymd_and_hms(2026, 12, 22, 14, 0, 0).unwrap(),
            end_utc: Utc.with_ymd_and_hms(2026, 12, 22, 15, 0, 0).unwrap(),
            timezone_iana: "UTC".to_string(),
            is_all_day: false,
            all_day_start_date: None,
            all_day_end_date: None,
            rrule: None,
            rdates_utc: Vec::new(),
            exdates_utc: Vec::new(),
            status: EventStatus::Confirmed,
            organizer: None,
            organizer_dtstamp_utc: None,
            self_rsvp: Some(RsvpStatus::Accepted),
            raw_ics_relpath: None,
        };
        apply_calendar_delta_blocking(
            &store,
            account_id,
            cal_id,
            vec![CalendarDeltaItem::EventUpserted {
                event: Box::new(personal_event),
                attendees: Vec::new(),
                raw_ics: None,
            }],
            None,
            false,
            CalendarExpansionWindow::rolling_around(Utc::now(), Tz::UTC),
        )
        .expect("seed personal event");

        let hijack_personal_request = "\
BEGIN:VCALENDAR\r
VERSION:2.0\r
METHOD:REQUEST\r
BEGIN:VEVENT\r
UID:personal-local-uid@pigeon.local\r
SEQUENCE:5\r
DTSTAMP:20261207T100000Z\r
DTSTART:20261222T140000Z\r
DTEND:20261222T150000Z\r
SUMMARY:Hijacked Personal Event\r
ORGANIZER:mailto:mallory@evil.com\r
ATTENDEE;RSVP=TRUE:mailto:me@example.com\r
END:VEVENT\r
END:VCALENDAR\r
";
        let hijack_payload = HydratedPayload {
            remote_id: "imap:INBOX:8".to_string(),
            remote_thread_id: None,
            collection_remote_ids: vec!["INBOX".to_string()],
            internal_date: Some(Utc::now()),
            is_unread: true,
            is_starred: false,
            is_draft: false,
            raw_rfc5322: Some(build_itip_eml(
                "mallory@evil.com",
                None,
                hijack_personal_request,
            )),
            raw_headers: None,
            snippet: None,
            deferred_attachments: Vec::new(),
        };
        apply_delta_batch_blocking(
            &store,
            account_id,
            vec![SyncDeltaItem::MessageUpserted(hijack_payload)],
        )
        .expect("apply personal hijack request");

        let cancel_personal = "\
BEGIN:VCALENDAR\r
VERSION:2.0\r
METHOD:CANCEL\r
BEGIN:VEVENT\r
UID:personal-local-uid@pigeon.local\r
SEQUENCE:6\r
DTSTAMP:20261208T100000Z\r
DTSTART:20261222T140000Z\r
DTEND:20261222T150000Z\r
ORGANIZER:mailto:mallory@evil.com\r
STATUS:CANCELLED\r
END:VEVENT\r
END:VCALENDAR\r
";
        let cancel_personal_payload = HydratedPayload {
            remote_id: "imap:INBOX:9".to_string(),
            remote_thread_id: None,
            collection_remote_ids: vec!["INBOX".to_string()],
            internal_date: Some(Utc::now()),
            is_unread: true,
            is_starred: false,
            is_draft: false,
            raw_rfc5322: Some(build_itip_eml("mallory@evil.com", None, cancel_personal)),
            raw_headers: None,
            snippet: None,
            deferred_attachments: Vec::new(),
        };
        apply_delta_batch_blocking(
            &store,
            account_id,
            vec![SyncDeltaItem::MessageUpserted(cancel_personal_payload)],
        )
        .expect("apply personal hijack cancel");

        let personal_after = store
            .get_events_by_ical_uid(account_id, "personal-local-uid@pigeon.local")
            .expect("query personal event");
        assert_eq!(personal_after.len(), 1);
        assert_eq!(personal_after[0].summary, "Doctor Appointment");
        assert_eq!(personal_after[0].status, EventStatus::Confirmed);
        assert!(personal_after[0].organizer.is_none());
    }
}
