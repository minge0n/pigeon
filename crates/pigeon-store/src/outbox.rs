use std::collections::{BTreeMap, BTreeSet, HashSet};

use chrono::{DateTime, Utc};
use pigeon_core::model::{
    AccountId, AppendedCopy, CalendarEvent, CalendarId, CalendarOccurrence, CalendarOutboxMutation,
    CalendarOutboxOp, CollectionId, DirtyEvent, EmailAddress, EventAttendee, EventId, MessageId,
    MutationId, MutationReceipt, OutboxMutation, OutboxOp, OutboxStatus, OutboxTargetKind,
    RecurrenceScope, RsvpStatus, SnoozeEntry, SnoozeState, SyncCursor, SystemRole, ThreadId,
    normalize_subject, normalize_text_nfc,
};
use rusqlite::{OptionalExtension, Transaction, params};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::cal_queries::upsert_event_and_children_tx;
use crate::calendar_series::{
    CalendarSeriesUndoSnapshot, ensure_writable_tx, overlay_series_op_tx, rollback_series_op_tx,
};
use crate::codec::{
    dt_to_ms, parse_id, parse_json, row_to_calendar_outbox_mutation, row_to_outbox_mutation,
    snooze_state_as_str,
};
use crate::error::{StoreError, StoreResult};
use crate::folder_copies::{
    CopyFlags, MemberScope, add_membership_tx, bind_copy_tx, collection_with_role_tx,
    has_copies_tx, members_in_scope_for_overlay, orphan_message_tx, refresh_thread_tx,
    remote_draft_id, remove_copy_tx, remove_memberships_tx, scope_of, show_members_moved_tx,
    thread_of_message_tx,
};
use crate::imap_reconcile::{
    DeletedMessage, adopt_uid_validity_tx, collection_is_spam_tx, delete_message_tx,
    delete_thread_references_for_thread_tx, follow_folder_move_tx, is_spam_isolated_thread_tx,
    isolate_spam_messages_tx, message_is_in_spam_tx, reconcile_unspammed_messages_tx,
    split_messages_to_new_thread_tx,
};
use crate::invite_states::{MailedAnswerUndo, undo_mailed_answer_tx};
use crate::search::index_message_tx;
use crate::writer::{new_collection, recompute_thread_aggregates_tx, upsert_collection_tx};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MutationOutcome {
    pub mutation_id: MutationId,
    pub mutation_seq: i64,
    pub coalesced: bool,
    pub cancelled_opposite: bool,
    #[serde(default)]
    pub affected_message_ids: Vec<MessageId>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ThreadUndoSnapshot {
    pub thread_id: ThreadId,
    pub in_inbox: bool,
    pub is_done_archived: bool,
    pub in_trash_only: bool,
    pub is_pinned: bool,
    pub is_starred: bool,
    pub is_muted: bool,
    pub unread_count: u32,
    pub snoozed_until_ms: Option<i64>,
    pub message_flags: Vec<MessageFlagSnapshot>,
    /// The folders each message showed in. Only messages without server copies need this.
    #[serde(default)]
    pub folders: Vec<(MessageId, CollectionId)>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MessageFlagSnapshot {
    pub message_id: MessageId,
    pub is_unread: bool,
    pub is_starred: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemovedDraftOutboxRow {
    pub id: MutationId,
    pub account_id: AccountId,
    pub idempotency_key: String,
    pub target_entity_kind: String,
    pub target_entity_id: String,
    pub mutation_seq: i64,
    pub op_json: String,
    pub undo_snapshot_json: String,
    pub status: String,
    pub created_at_ms: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemovedDraftSnapshot {
    pub id: String,
    pub thread_id: String,
    pub account_id: String,
    pub remote_id: String,
    pub rfc_message_id: Option<String>,
    pub header_fingerprint: String,
    pub in_reply_to: Option<String>,
    pub references_json: String,
    pub from_addr_json: String,
    pub to_addrs_json: String,
    pub cc_addrs_json: String,
    pub bcc_addrs_json: String,
    pub reply_to_json: String,
    pub subject: String,
    pub novel_snippet: String,
    pub plain_search_text: String,
    pub sent_at_ms: i64,
    pub received_at_ms: i64,
    pub is_unread: i64,
    pub is_starred: i64,
    pub body_cache_state: i64,
    pub sanitized_html_relpath: Option<String>,
    pub quoted_html_relpath: Option<String>,
    pub raw_eml_relpath: Option<String>,
    pub collection_ids: Vec<(String, Option<i64>)>,
    pub outbox_rows: Vec<RemovedDraftOutboxRow>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SendHoldUndoSnapshot {
    pub optimistic_message_id: MessageId,
    pub thread_id: ThreadId,
    pub created_thread: bool,
    #[serde(default)]
    pub removed_draft: Option<Box<RemovedDraftSnapshot>>,
    /// Set when the mail carries an answer to an invitation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub invite_answer: Option<MailedAnswerUndo>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CalendarRsvpUndoSnapshot {
    pub event_id: EventId,
    pub ical_uid: String,
    pub prev_self_rsvp: Option<RsvpStatus>,
    pub prev_attendee_partstat: Option<RsvpStatus>,
    #[serde(default)]
    pub occurrence_start_ms: Option<i64>,
    #[serde(default)]
    pub prev_occurrence_rsvp: Option<RsvpStatus>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CalendarEventUndoSnapshot {
    pub event_id: EventId,
    pub calendar_id: CalendarId,
    pub created_new: bool,
    pub prior_event: Option<CalendarEvent>,
    pub prior_attendees: Vec<EventAttendee>,
    pub prior_occurrences: Vec<CalendarOccurrence>,
    #[serde(default)]
    pub pending_event: Option<CalendarEvent>,
    #[serde(default)]
    pub pending_attendees: Vec<EventAttendee>,
    #[serde(default)]
    pub pending_occurrences: Vec<CalendarOccurrence>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum UndoSnapshot {
    Thread(ThreadUndoSnapshot),
    SendHold(SendHoldUndoSnapshot),
    CalendarRsvp(CalendarRsvpUndoSnapshot),
    /// Written before edits covered whole series. Rows queued by those builds still hold it.
    CalendarEvent(Box<CalendarEventUndoSnapshot>),
    CalendarSeries(CalendarSeriesUndoSnapshot),
    DraftThread {
        thread_id: ThreadId,
    },
    None,
}

#[derive(Debug, Clone)]
pub struct SendHoldRequest {
    pub account_id: AccountId,
    pub thread_id: Option<ThreadId>,
    pub from: EmailAddress,
    pub to: Vec<EmailAddress>,
    pub subject: String,
    pub snippet: String,
    pub rfc_message_id: String,
    pub raw_eml_relpath: String,
    pub associated_remote_draft_id: Option<String>,
    pub hold_duration_secs: u16,
    pub now: DateTime<Utc>,
}

#[derive(Debug, Clone)]
pub struct DraftSaveRequest {
    pub account_id: AccountId,
    pub draft_message_id: Option<MessageId>,
    pub thread_id: Option<ThreadId>,
    pub remote_draft_id: Option<String>,
    pub from: EmailAddress,
    pub to: Vec<EmailAddress>,
    pub cc: Vec<EmailAddress>,
    pub bcc: Vec<EmailAddress>,
    pub subject: String,
    pub snippet: String,
    pub raw_eml_relpath: String,
    pub now: DateTime<Utc>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DraftSaveOutcome {
    pub draft_message_id: MessageId,
    pub thread_id: ThreadId,
    pub mutation_id: MutationId,
}

#[derive(Debug, Clone)]
pub struct CalendarRsvpRequest {
    pub account_id: AccountId,
    pub calendar_id: CalendarId,
    pub event_id: EventId,
    pub ical_uid: String,
    pub sequence: i32,
    pub scope: RecurrenceScope,
    pub response: RsvpStatus,
    pub comment: Option<String>,
    pub source_message_id: Option<MessageId>,
}

#[derive(Debug, Clone, Default)]
pub struct StartupOutboxRecovery {
    pub promoted_due_holds: Vec<MutationId>,
    pub remaining_pending_holds: Vec<OutboxMutation>,
    pub requeued_non_send_in_flight: Vec<MutationId>,
    pub interrupted_in_flight_sends: Vec<OutboxMutation>,
}

pub(crate) fn next_mail_mutation_seq(tx: &Transaction<'_>) -> StoreResult<i64> {
    let seq: i64 = tx.query_row(
        "SELECT COALESCE(MAX(mutation_seq), 0) + 1 FROM outbox_mutations",
        [],
        |row| row.get(0),
    )?;
    Ok(seq)
}

pub(crate) fn next_calendar_mutation_seq(tx: &Transaction<'_>) -> StoreResult<i64> {
    let seq: i64 = tx.query_row(
        "SELECT COALESCE(MAX(mutation_seq), 0) + 1 FROM calendar_outbox",
        [],
        |row| row.get(0),
    )?;
    Ok(seq)
}

pub(crate) fn capture_thread_snapshot(
    tx: &Transaction<'_>,
    thread_id: ThreadId,
) -> StoreResult<ThreadUndoSnapshot> {
    capture_thread_snapshot_for_messages(tx, thread_id, None)
}

fn capture_thread_snapshot_for_messages(
    tx: &Transaction<'_>,
    thread_id: ThreadId,
    only_message_ids: Option<&HashSet<MessageId>>,
) -> StoreResult<ThreadUndoSnapshot> {
    let tid = thread_id.to_string();
    let row = tx
        .query_row(
            "SELECT in_inbox, is_done_archived, in_trash_only, is_pinned, is_starred, is_muted, unread_count, snoozed_until_ms
             FROM threads WHERE id = ?1",
            [&tid],
            |r| {
                Ok((
                    r.get::<_, i64>(0)? != 0,
                    r.get::<_, i64>(1)? != 0,
                    r.get::<_, i64>(2)? != 0,
                    r.get::<_, i64>(3)? != 0,
                    r.get::<_, i64>(4)? != 0,
                    r.get::<_, i64>(5)? != 0,
                    u32::try_from(r.get::<_, i64>(6)?).unwrap_or(0),
                    r.get::<_, Option<i64>>(7)?,
                ))
            },
        )
        .optional()?
        .ok_or_else(|| StoreError::NotFound {
            kind: "thread",
            id: tid.clone(),
        })?;

    let mut stmt = tx.prepare(
        "SELECT id, is_unread, is_starred FROM messages
         WHERE thread_id = ?1 AND orphaned_at_ms IS NULL
         ORDER BY sent_at_ms ASC",
    )?;
    let mut message_flags = stmt
        .query_map([&tid], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, i64>(1)? != 0,
                r.get::<_, i64>(2)? != 0,
            ))
        })?
        .collect::<Result<Vec<_>, _>>()?
        .into_iter()
        .map(|(id, is_unread, is_starred)| {
            Ok(MessageFlagSnapshot {
                message_id: parse_id(id)?,
                is_unread,
                is_starred,
            })
        })
        .collect::<StoreResult<Vec<_>>>()?;

    let mut folders: Vec<(MessageId, CollectionId)> = tx
        .prepare(
            "SELECT member.message_id, member.collection_id FROM message_collections member
             JOIN messages m ON m.id = member.message_id
             WHERE m.thread_id = ?1 AND m.orphaned_at_ms IS NULL",
        )?
        .query_map([&tid], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        })?
        .collect::<Result<Vec<_>, _>>()?
        .into_iter()
        .map(|(message_id, collection_id)| Ok((parse_id(message_id)?, parse_id(collection_id)?)))
        .collect::<StoreResult<_>>()?;

    if let Some(allowed) = only_message_ids {
        message_flags.retain(|flag| allowed.contains(&flag.message_id));
        folders.retain(|(mid, _)| allowed.contains(mid));
    }

    Ok(ThreadUndoSnapshot {
        thread_id,
        in_inbox: row.0,
        is_done_archived: row.1,
        in_trash_only: row.2,
        is_pinned: row.3,
        is_starred: row.4,
        is_muted: row.5,
        unread_count: row.6,
        snoozed_until_ms: row.7,
        message_flags,
        folders,
    })
}

fn merge_thread_undo_snapshot(
    tx: &Transaction<'_>,
    base: &mut ThreadUndoSnapshot,
    newer: ThreadUndoSnapshot,
    same_done_scope: Option<MemberScope<'_>>,
) -> StoreResult<bool> {
    let known_messages: HashSet<MessageId> = base
        .message_flags
        .iter()
        .map(|flag| flag.message_id)
        .chain(base.folders.iter().map(|(mid, _)| *mid))
        .collect();
    let mut merged = false;

    if let Some(scope) = same_done_scope {
        let base_in_scope: HashSet<String> =
            members_in_scope_for_overlay(tx, base.thread_id, Some(base), scope)?
                .into_iter()
                .map(|member| member.message_id)
                .collect();
        let newer_in_scope: HashSet<String> =
            members_in_scope_for_overlay(tx, newer.thread_id, Some(&newer), scope)?
                .into_iter()
                .map(|member| member.message_id)
                .collect();
        let promoted: HashSet<MessageId> = known_messages
            .iter()
            .copied()
            .filter(|mid| {
                let key = mid.to_string();
                !base_in_scope.contains(&key) && newer_in_scope.contains(&key)
            })
            .collect();
        if !promoted.is_empty() {
            base.folders.retain(|(mid, _)| !promoted.contains(mid));
            for &(mid, cid) in &newer.folders {
                if promoted.contains(&mid) && !base.folders.contains(&(mid, cid)) {
                    base.folders.push((mid, cid));
                }
            }
            merged = true;
        }
    }

    for flag in newer.message_flags {
        if !known_messages.contains(&flag.message_id) {
            base.message_flags.push(flag);
            merged = true;
        }
    }
    for (mid, cid) in newer.folders {
        if !known_messages.contains(&mid) {
            base.folders.push((mid, cid));
            merged = true;
        }
    }
    Ok(merged)
}

fn has_unfiled_non_draft_in_snapshot_tx(
    tx: &Transaction<'_>,
    snapshot: &ThreadUndoSnapshot,
) -> StoreResult<bool> {
    let filed_in_snap: HashSet<MessageId> = snapshot.folders.iter().map(|(mid, _)| *mid).collect();
    let mut stmt = tx.prepare(
        "SELECT 1 FROM messages m
         WHERE m.id = ?1
           AND m.is_draft = 0
           AND m.orphaned_at_ms IS NULL
           AND NOT EXISTS (
               SELECT 1 FROM message_collections mc WHERE mc.message_id = m.id
           )",
    )?;
    for flag in &snapshot.message_flags {
        if !filed_in_snap.contains(&flag.message_id)
            && stmt
                .query_row([flag.message_id.to_string()], |_| Ok(()))
                .optional()?
                .is_some()
        {
            return Ok(true);
        }
    }
    Ok(false)
}

fn set_thread_done_has_targets_tx(
    tx: &Transaction<'_>,
    account_id: AccountId,
    thread_id: ThreadId,
    snapshot: &ThreadUndoSnapshot,
    is_done: bool,
) -> StoreResult<bool> {
    if collection_with_role_tx(tx, account_id, SystemRole::Inbox)?.is_none() {
        return Ok(true);
    }
    let scope = if is_done {
        MemberScope::Done
    } else {
        MemberScope::Reopen
    };
    if !members_in_scope_for_overlay(tx, thread_id, Some(snapshot), scope)?.is_empty() {
        return Ok(true);
    }
    if !is_done
        && collection_with_role_tx(tx, account_id, SystemRole::Archive)?.is_none()
        && collection_with_role_tx(tx, account_id, SystemRole::AllMail)?.is_none()
    {
        return has_unfiled_non_draft_in_snapshot_tx(tx, snapshot);
    }
    Ok(false)
}

pub(crate) fn set_thread_done_tx(
    tx: &Transaction<'_>,
    account_id: AccountId,
    thread_id: ThreadId,
    is_done: bool,
    now: DateTime<Utc>,
) -> StoreResult<(MutationOutcome, Vec<DirtyEvent>)> {
    let tid = thread_id.to_string();

    if let Some((existing_id, existing_seq, existing_op, existing_snap_json)) =
        find_latest_queued_thread_op(tx, &tid)?
        && let OutboxOp::SetThreadsDone {
            is_done: prev_done, ..
        } = existing_op
    {
        if prev_done != is_done {
            tx.execute(
                "DELETE FROM outbox_mutations WHERE id = ?1",
                [existing_id.to_string()],
            )?;
            if let Ok(UndoSnapshot::Thread(prev_snap)) = parse_json(&existing_snap_json) {
                restore_unlinked_folders_tx(tx, &prev_snap, false)?;
            }
            cancel_snooze_tx(tx, &tid)?;
            refresh_thread_tx(tx, thread_id)?;
            if thread_server_done_matches_tx(tx, &tid, is_done)? {
                return Ok((
                    MutationOutcome {
                        mutation_id: existing_id,
                        mutation_seq: existing_seq,
                        coalesced: true,
                        cancelled_opposite: true,
                        affected_message_ids: Vec::new(),
                    },
                    vec![DirtyEvent::ThreadsChanged {
                        account_id,
                        thread_ids: vec![thread_id],
                    }],
                ));
            }
        } else {
            let current_snap = capture_thread_snapshot(tx, thread_id)?;
            let same_scope = if is_done {
                MemberScope::Done
            } else {
                MemberScope::Reopen
            };
            if let Ok(UndoSnapshot::Thread(mut prev_snap)) = parse_json(&existing_snap_json)
                && merge_thread_undo_snapshot(tx, &mut prev_snap, current_snap, Some(same_scope))?
            {
                tx.execute(
                    "UPDATE outbox_mutations SET undo_snapshot_json = ?2 WHERE id = ?1",
                    params![
                        existing_id.to_string(),
                        serde_json::to_string(&UndoSnapshot::Thread(prev_snap))?,
                    ],
                )?;
            }
            cancel_snooze_tx(tx, &tid)?;
            refresh_thread_tx(tx, thread_id)?;
            return Ok((
                MutationOutcome {
                    mutation_id: existing_id,
                    mutation_seq: existing_seq,
                    coalesced: true,
                    cancelled_opposite: false,
                    affected_message_ids: Vec::new(),
                },
                vec![DirtyEvent::ThreadsChanged {
                    account_id,
                    thread_ids: vec![thread_id],
                }],
            ));
        }
    }

    let snapshot = capture_thread_snapshot(tx, thread_id)?;
    cancel_snooze_tx(tx, &tid)?;

    if !set_thread_done_has_targets_tx(tx, account_id, thread_id, &snapshot, is_done)? {
        refresh_thread_tx(tx, thread_id)?;
        return Ok((
            MutationOutcome {
                mutation_id: MutationId::new_v7(),
                mutation_seq: 0,
                coalesced: true,
                cancelled_opposite: false,
                affected_message_ids: Vec::new(),
            },
            vec![DirtyEvent::ThreadsChanged {
                account_id,
                thread_ids: vec![thread_id],
            }],
        ));
    }

    let mutation_id = MutationId::new_v7();
    let mutation_seq = next_mail_mutation_seq(tx)?;
    let op = OutboxOp::SetThreadsDone {
        thread_ids: vec![thread_id],
        is_done,
    };
    insert_mail_outbox_row(
        tx,
        mutation_id,
        account_id,
        OutboxTargetKind::Thread,
        &tid,
        mutation_seq,
        &op,
        &UndoSnapshot::Thread(snapshot),
        OutboxStatus::Queued,
        None,
        now,
    )?;
    refresh_thread_tx(tx, thread_id)?;

    Ok((
        MutationOutcome {
            mutation_id,
            mutation_seq,
            coalesced: false,
            cancelled_opposite: false,
            affected_message_ids: Vec::new(),
        },
        vec![DirtyEvent::ThreadsChanged {
            account_id,
            thread_ids: vec![thread_id],
        }],
    ))
}

pub(crate) fn set_thread_starred_tx(
    tx: &Transaction<'_>,
    account_id: AccountId,
    thread_id: ThreadId,
    is_starred: bool,
    now: DateTime<Utc>,
) -> StoreResult<(MutationOutcome, Vec<DirtyEvent>)> {
    let tid = thread_id.to_string();
    let snapshot = capture_thread_snapshot(tx, thread_id)?;
    let message_ids: Vec<MessageId> = snapshot
        .message_flags
        .iter()
        .map(|m| m.message_id)
        .collect();

    let flag = i64::from(is_starred);
    tx.execute(
        "UPDATE messages SET is_starred = ?2 WHERE thread_id = ?1",
        params![tid, flag],
    )?;
    tx.execute(
        "UPDATE threads SET is_starred = ?2 WHERE id = ?1",
        params![tid, flag],
    )?;

    if let Some((existing_id, existing_seq, existing_op, _)) =
        find_latest_queued_thread_op(tx, &tid)?
        && let OutboxOp::SetStarredState {
            is_starred: prev_starred,
            ..
        } = existing_op
    {
        if prev_starred != is_starred {
            tx.execute(
                "DELETE FROM outbox_mutations WHERE id = ?1",
                [existing_id.to_string()],
            )?;
            if thread_server_label_flag_matches_tx(tx, account_id, &tid, "STARRED", is_starred)? {
                return Ok((
                    MutationOutcome {
                        mutation_id: existing_id,
                        mutation_seq: existing_seq,
                        coalesced: true,
                        cancelled_opposite: true,
                        affected_message_ids: Vec::new(),
                    },
                    vec![DirtyEvent::ThreadsChanged {
                        account_id,
                        thread_ids: vec![thread_id],
                    }],
                ));
            }
        } else {
            return Ok((
                MutationOutcome {
                    mutation_id: existing_id,
                    mutation_seq: existing_seq,
                    coalesced: true,
                    cancelled_opposite: false,
                    affected_message_ids: Vec::new(),
                },
                vec![DirtyEvent::ThreadsChanged {
                    account_id,
                    thread_ids: vec![thread_id],
                }],
            ));
        }
    }

    let mutation_id = MutationId::new_v7();
    let mutation_seq = next_mail_mutation_seq(tx)?;
    let op = OutboxOp::SetStarredState {
        message_ids: message_ids.clone(),
        is_starred,
    };
    insert_mail_outbox_row(
        tx,
        mutation_id,
        account_id,
        OutboxTargetKind::Thread,
        &tid,
        mutation_seq,
        &op,
        &UndoSnapshot::Thread(snapshot),
        OutboxStatus::Queued,
        None,
        now,
    )?;

    Ok((
        MutationOutcome {
            mutation_id,
            mutation_seq,
            coalesced: false,
            cancelled_opposite: false,
            affected_message_ids: message_ids,
        },
        vec![DirtyEvent::ThreadsChanged {
            account_id,
            thread_ids: vec![thread_id],
        }],
    ))
}

pub(crate) fn set_thread_unread_tx(
    tx: &Transaction<'_>,
    account_id: AccountId,
    thread_id: ThreadId,
    is_unread: bool,
    now: DateTime<Utc>,
) -> StoreResult<(MutationOutcome, Vec<DirtyEvent>)> {
    let tid = thread_id.to_string();
    let snapshot = capture_thread_snapshot(tx, thread_id)?;
    let message_ids: Vec<MessageId> = snapshot
        .message_flags
        .iter()
        .map(|m| m.message_id)
        .collect();

    let flag = i64::from(is_unread);
    tx.execute(
        "UPDATE messages SET is_unread = ?2 WHERE thread_id = ?1",
        params![tid, flag],
    )?;
    let unread_count: i64 = tx.query_row(
        "SELECT COUNT(*) FROM messages WHERE thread_id = ?1 AND is_unread = 1 AND orphaned_at_ms IS NULL",
        [&tid],
        |r| r.get(0),
    )?;
    tx.execute(
        "UPDATE threads SET unread_count = ?2 WHERE id = ?1",
        params![tid, unread_count],
    )?;

    if let Some((existing_id, existing_seq, existing_op, _)) =
        find_latest_queued_thread_op(tx, &tid)?
        && let OutboxOp::SetReadState {
            is_unread: prev_unread,
            ..
        } = existing_op
    {
        if prev_unread != is_unread {
            tx.execute(
                "DELETE FROM outbox_mutations WHERE id = ?1",
                [existing_id.to_string()],
            )?;
            if thread_server_label_flag_matches_tx(tx, account_id, &tid, "UNREAD", is_unread)? {
                return Ok((
                    MutationOutcome {
                        mutation_id: existing_id,
                        mutation_seq: existing_seq,
                        coalesced: true,
                        cancelled_opposite: true,
                        affected_message_ids: Vec::new(),
                    },
                    vec![DirtyEvent::ThreadsChanged {
                        account_id,
                        thread_ids: vec![thread_id],
                    }],
                ));
            }
        } else {
            return Ok((
                MutationOutcome {
                    mutation_id: existing_id,
                    mutation_seq: existing_seq,
                    coalesced: true,
                    cancelled_opposite: false,
                    affected_message_ids: Vec::new(),
                },
                vec![DirtyEvent::ThreadsChanged {
                    account_id,
                    thread_ids: vec![thread_id],
                }],
            ));
        }
    }

    let mutation_id = MutationId::new_v7();
    let mutation_seq = next_mail_mutation_seq(tx)?;
    let op = OutboxOp::SetReadState {
        message_ids: message_ids.clone(),
        is_unread,
    };
    insert_mail_outbox_row(
        tx,
        mutation_id,
        account_id,
        OutboxTargetKind::Thread,
        &tid,
        mutation_seq,
        &op,
        &UndoSnapshot::Thread(snapshot),
        OutboxStatus::Queued,
        None,
        now,
    )?;

    Ok((
        MutationOutcome {
            mutation_id,
            mutation_seq,
            coalesced: false,
            cancelled_opposite: false,
            affected_message_ids: message_ids,
        },
        vec![DirtyEvent::ThreadsChanged {
            account_id,
            thread_ids: vec![thread_id],
        }],
    ))
}

pub(crate) fn move_thread_to_trash_tx(
    tx: &Transaction<'_>,
    account_id: AccountId,
    thread_id: ThreadId,
    now: DateTime<Utc>,
) -> StoreResult<(MutationOutcome, Vec<DirtyEvent>)> {
    let op = OutboxOp::TrashThreads {
        thread_ids: vec![thread_id],
    };
    enqueue_thread_op_tx(tx, account_id, thread_id, op, now)
}

pub(crate) fn untrash_thread_tx(
    tx: &Transaction<'_>,
    account_id: AccountId,
    thread_id: ThreadId,
    restore_to_inbox: bool,
    now: DateTime<Utc>,
) -> StoreResult<(MutationOutcome, Vec<DirtyEvent>)> {
    let op = OutboxOp::UntrashThreads {
        thread_ids: vec![thread_id],
        restore_to_inbox,
    };
    enqueue_thread_op_tx(tx, account_id, thread_id, op, now)
}

fn cancel_snooze_tx(tx: &Transaction<'_>, thread_id: &str) -> StoreResult<()> {
    tx.execute(
        "UPDATE snooze_entries SET state = ?2 WHERE thread_id = ?1 AND state = ?3",
        params![
            thread_id,
            snooze_state_as_str(SnoozeState::Cancelled),
            snooze_state_as_str(SnoozeState::Scheduled),
        ],
    )?;
    Ok(())
}

/// Queues a change that moves or deletes a thread's messages, and shows its result right away.
/// Filing a conversation ends its snooze.
pub(crate) fn enqueue_thread_op_tx(
    tx: &Transaction<'_>,
    account_id: AccountId,
    thread_id: ThreadId,
    op: OutboxOp,
    now: DateTime<Utc>,
) -> StoreResult<(MutationOutcome, Vec<DirtyEvent>)> {
    enqueue_scoped_thread_op_tx(tx, account_id, thread_id, op, None, now)
}

fn op_adds_spam_tx(tx: &Transaction<'_>, op: &OutboxOp) -> StoreResult<bool> {
    match op {
        OutboxOp::SetThreadsSpam { is_spam: true, .. } => Ok(true),
        OutboxOp::MoveThreads {
            add_collections, ..
        } => {
            for cid in add_collections {
                if collection_is_spam_tx(tx, &cid.to_string())? {
                    return Ok(true);
                }
            }
            Ok(false)
        }
        _ => Ok(false),
    }
}

fn enqueue_scoped_thread_op_tx(
    tx: &Transaction<'_>,
    account_id: AccountId,
    thread_id: ThreadId,
    op: OutboxOp,
    only_message_ids: Option<&HashSet<MessageId>>,
    now: DateTime<Utc>,
) -> StoreResult<(MutationOutcome, Vec<DirtyEvent>)> {
    let tid = thread_id.to_string();
    let mut was_in_spam_ids: Vec<MessageId> = tx
        .prepare(
            "SELECT DISTINCT m.id
             FROM messages m
             JOIN message_collections mc ON mc.message_id = m.id
             JOIN collections c ON c.id = mc.collection_id
             WHERE m.thread_id = ?1
               AND m.orphaned_at_ms IS NULL
               AND c.system_role = 'spam'",
        )?
        .query_map([&tid], |r| r.get::<_, String>(0))?
        .collect::<Result<Vec<_>, _>>()?
        .into_iter()
        .map(parse_id)
        .collect::<StoreResult<_>>()?;
    if let Some(allowed) = only_message_ids {
        was_in_spam_ids.retain(|id| allowed.contains(id));
    }

    let snapshot = capture_thread_snapshot_for_messages(tx, thread_id, only_message_ids)?;
    let affected_message_ids = if let Some((_, scope)) = scope_of(&op) {
        let mut seen = HashSet::new();
        let mut ids = Vec::new();
        for member in members_in_scope_for_overlay(tx, thread_id, Some(&snapshot), scope)? {
            let mid: MessageId = parse_id(member.message_id)?;
            if seen.insert(mid) {
                ids.push(mid);
            }
        }
        ids
    } else {
        Vec::new()
    };

    if only_message_ids.is_none() {
        cancel_snooze_tx(tx, &tid)?;
    }

    let mutation_id = MutationId::new_v7();
    let mutation_seq = next_mail_mutation_seq(tx)?;
    insert_mail_outbox_row(
        tx,
        mutation_id,
        account_id,
        OutboxTargetKind::Thread,
        &tid,
        mutation_seq,
        &op,
        &UndoSnapshot::Thread(snapshot),
        OutboxStatus::Queued,
        None,
        now,
    )?;
    refresh_thread_tx(tx, thread_id)?;

    let mut dirty_threads = BTreeSet::from([thread_id]);
    if !was_in_spam_ids.is_empty()
        && !matches!(
            op,
            OutboxOp::TrashThreads { .. }
                | OutboxOp::DeleteThreadsForever { .. }
                | OutboxOp::EmptyCollection { .. }
        )
    {
        let (touched, merged) = reconcile_unspammed_messages_tx(tx, account_id, &was_in_spam_ids)?;
        for tid in &touched {
            refresh_thread_tx(tx, *tid)?;
        }
        dirty_threads.extend(touched);
        dirty_threads.extend(merged);
    } else if op_adds_spam_tx(tx, &op)? && is_spam_isolated_thread_tx(tx, thread_id)? {
        delete_thread_references_for_thread_tx(tx, account_id, thread_id)?;
    }

    Ok((
        MutationOutcome {
            mutation_id,
            mutation_seq,
            coalesced: false,
            cancelled_opposite: false,
            affected_message_ids,
        },
        vec![DirtyEvent::ThreadsChanged {
            account_id,
            thread_ids: dirty_threads.into_iter().collect(),
        }],
    ))
}

pub(crate) fn move_messages_tx(
    tx: &Transaction<'_>,
    account_id: AccountId,
    message_ids: Vec<MessageId>,
    to: CollectionId,
    from: Option<CollectionId>,
    now: DateTime<Utc>,
) -> StoreResult<(Vec<MutationOutcome>, Vec<DirtyEvent>)> {
    let mut unique_ids = Vec::with_capacity(message_ids.len());
    let mut seen_ids = HashSet::with_capacity(message_ids.len());
    for mid in message_ids {
        if seen_ids.insert(mid) {
            unique_ids.push(mid);
        }
    }
    if unique_ids.is_empty() {
        return Ok((Vec::new(), Vec::new()));
    }

    let aid_str = account_id.to_string();
    let to_str = to.to_string();
    let to_exists: bool = tx
        .query_row(
            "SELECT 1 FROM collections WHERE id = ?1 AND account_id = ?2",
            params![&to_str, &aid_str],
            |_| Ok(()),
        )
        .optional()?
        .is_some();
    if !to_exists {
        return Err(StoreError::NotFound {
            kind: "collection",
            id: to_str,
        });
    }
    let to_is_spam = collection_is_spam_tx(tx, &to_str)?;

    let mut groups: Vec<(ThreadId, Vec<MessageId>)> = Vec::new();
    let mut group_index: BTreeMap<ThreadId, usize> = BTreeMap::new();
    {
        let mut stmt = tx.prepare(
            "SELECT thread_id FROM messages
             WHERE id = ?1 AND account_id = ?2 AND orphaned_at_ms IS NULL",
        )?;
        for &mid in &unique_ids {
            let Some(tid_str) = stmt
                .query_row(params![mid.to_string(), &aid_str], |r| {
                    r.get::<_, String>(0)
                })
                .optional()?
            else {
                continue;
            };
            let tid: ThreadId = parse_id(tid_str)?;
            if let Some(&idx) = group_index.get(&tid) {
                groups[idx].1.push(mid);
            } else {
                group_index.insert(tid, groups.len());
                groups.push((tid, vec![mid]));
            }
        }
    }
    if groups.is_empty() {
        return Err(StoreError::NotFound {
            kind: "message",
            id: unique_ids[0].to_string(),
        });
    }

    let remove_collections: Vec<CollectionId> = from.into_iter().collect();
    let add_collections = vec![to];
    let mut outcomes = Vec::with_capacity(groups.len());
    let mut dirty_threads = BTreeSet::new();

    for (current_tid, group_msg_ids) in groups {
        let group_set: HashSet<MessageId> = group_msg_ids.iter().copied().collect();
        let target_tid = if to_is_spam {
            let live_ids: Vec<MessageId> = tx
                .prepare("SELECT id FROM messages WHERE thread_id = ?1 AND orphaned_at_ms IS NULL")?
                .query_map([current_tid.to_string()], |r| r.get::<_, String>(0))?
                .collect::<Result<Vec<_>, _>>()?
                .into_iter()
                .map(parse_id)
                .collect::<StoreResult<_>>()?;
            let has_other_live = live_ids.iter().any(|id| !group_set.contains(id));
            if has_other_live {
                let pre_snap =
                    capture_thread_snapshot_for_messages(tx, current_tid, Some(&group_set))?;
                let scope = MemberScope::Move {
                    from: &remove_collections,
                    to: &add_collections,
                };
                let movable =
                    !members_in_scope_for_overlay(tx, current_tid, Some(&pre_snap), scope)?
                        .is_empty();
                if movable {
                    let split_tid = split_messages_to_new_thread_tx(
                        tx,
                        account_id,
                        current_tid,
                        &group_msg_ids,
                    )?;
                    refresh_thread_tx(tx, current_tid)?;
                    recompute_thread_aggregates_tx(tx, split_tid)?;
                    dirty_threads.insert(current_tid);
                    split_tid
                } else {
                    current_tid
                }
            } else {
                current_tid
            }
        } else {
            current_tid
        };

        let op = OutboxOp::MoveThreads {
            thread_ids: vec![target_tid],
            add_collections: add_collections.clone(),
            remove_collections: remove_collections.clone(),
        };
        let (outcome, group_dirty) =
            enqueue_scoped_thread_op_tx(tx, account_id, target_tid, op, Some(&group_set), now)?;
        outcomes.push(outcome);
        for event in group_dirty {
            if let DirtyEvent::ThreadsChanged { thread_ids, .. } = event {
                dirty_threads.extend(thread_ids);
            }
        }
    }

    let dirty = if dirty_threads.is_empty() {
        Vec::new()
    } else {
        vec![DirtyEvent::ThreadsChanged {
            account_id,
            thread_ids: dirty_threads.into_iter().collect(),
        }]
    };
    Ok((outcomes, dirty))
}

pub(crate) fn empty_collection_tx(
    tx: &Transaction<'_>,
    account_id: AccountId,
    collection_id: CollectionId,
    now: DateTime<Utc>,
) -> StoreResult<(usize, Vec<DirtyEvent>)> {
    let collection_key = collection_id.to_string();
    let remote_id: String = tx
        .query_row(
            "SELECT remote_id FROM collections WHERE id = ?1",
            [&collection_key],
            |r| r.get(0),
        )
        .optional()?
        .ok_or_else(|| StoreError::NotFound {
            kind: "collection",
            id: collection_key.clone(),
        })?;
    let thread_ids: Vec<ThreadId> = tx
        .prepare(
            "SELECT DISTINCT m.thread_id FROM message_collections mc
             JOIN messages m ON m.id = mc.message_id
             WHERE mc.collection_id = ?1",
        )?
        .query_map([&collection_key], |r| r.get::<_, String>(0))?
        .collect::<Result<Vec<_>, _>>()?
        .into_iter()
        .map(parse_id)
        .collect::<StoreResult<_>>()?;
    let cursor_json: String = tx.query_row(
        "SELECT mail_sync_cursor_json FROM accounts WHERE id = ?1",
        [account_id.to_string()],
        |r| r.get(0),
    )?;
    let below_uid = match parse_json(&cursor_json) {
        Ok(SyncCursor::Imap { folders }) => folders.get(&remote_id).map_or(0, |f| f.uid_next),
        _ => 0,
    };

    let op = OutboxOp::EmptyCollection {
        collection_id,
        thread_ids: thread_ids.clone(),
        below_uid,
    };
    let mutation_seq = next_mail_mutation_seq(tx)?;
    insert_mail_outbox_row(
        tx,
        MutationId::new_v7(),
        account_id,
        OutboxTargetKind::Collection,
        &collection_key,
        mutation_seq,
        &op,
        &UndoSnapshot::None,
        OutboxStatus::Queued,
        None,
        now,
    )?;
    for thread_id in &thread_ids {
        refresh_thread_tx(tx, *thread_id)?;
    }
    Ok((
        thread_ids.len(),
        vec![DirtyEvent::ThreadsChanged {
            account_id,
            thread_ids,
        }],
    ))
}

pub(crate) fn snooze_thread_tx(
    tx: &Transaction<'_>,
    account_id: AccountId,
    thread_id: ThreadId,
    wake_at: DateTime<Utc>,
    restore_collections: Vec<CollectionId>,
    now: DateTime<Utc>,
) -> StoreResult<(SnoozeEntry, Vec<DirtyEvent>)> {
    let tid = thread_id.to_string();
    let aid = account_id.to_string();
    let wake_ms = dt_to_ms(wake_at);
    let now_ms = dt_to_ms(now);

    let updated = tx.execute(
        "UPDATE threads
         SET in_inbox = 0, is_done_archived = 0, snoozed_until_ms = ?2
         WHERE id = ?1",
        params![tid, wake_ms],
    )?;
    if updated == 0 {
        return Err(StoreError::NotFound {
            kind: "thread",
            id: tid,
        });
    }

    let restore_json = serde_json::to_string(&restore_collections)?;
    tx.execute(
        "INSERT INTO snooze_entries (thread_id, account_id, snoozed_at_ms, wake_at_ms, restore_collections_json, synced_collection_id, state)
         VALUES (?1, ?2, ?3, ?4, ?5, NULL, ?6)
         ON CONFLICT(thread_id) DO UPDATE SET
            snoozed_at_ms = excluded.snoozed_at_ms,
            wake_at_ms = excluded.wake_at_ms,
            restore_collections_json = excluded.restore_collections_json,
            state = excluded.state",
        params![
            tid,
            aid,
            now_ms,
            wake_ms,
            restore_json,
            snooze_state_as_str(SnoozeState::Scheduled)
        ],
    )?;

    let entry = SnoozeEntry {
        thread_id,
        account_id,
        snoozed_at: now,
        wake_at,
        restore_collections,
        synced_collection_id: None,
        state: SnoozeState::Scheduled,
    };

    Ok((
        entry,
        vec![DirtyEvent::ThreadsChanged {
            account_id,
            thread_ids: vec![thread_id],
        }],
    ))
}

pub(crate) fn wake_due_snoozes_tx(
    tx: &Transaction<'_>,
    now: DateTime<Utc>,
) -> StoreResult<(Vec<ThreadId>, Vec<DirtyEvent>)> {
    let now_ms = dt_to_ms(now);
    let due: Vec<(String, String, String)> = {
        let mut stmt = tx.prepare(
            "SELECT thread_id, account_id, restore_collections_json FROM snooze_entries
             WHERE state = 'scheduled' AND wake_at_ms <= ?1
             ORDER BY wake_at_ms ASC",
        )?;
        stmt.query_map([now_ms], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
            .collect::<Result<Vec<_>, _>>()?
    };

    let mut woken = Vec::with_capacity(due.len());
    let mut dirty = Vec::with_capacity(due.len());

    for (tid_str, aid_str, restore_json) in due {
        let thread_id: ThreadId = parse_id(tid_str.clone())?;
        let account_id: AccountId = parse_id(aid_str)?;
        let restore_collections: Vec<CollectionId> = parse_json(&restore_json).unwrap_or_default();
        let snapshot = capture_thread_snapshot(tx, thread_id)?;

        tx.execute(
            "UPDATE snooze_entries SET state = ?2 WHERE thread_id = ?1",
            params![tid_str, snooze_state_as_str(SnoozeState::Completed)],
        )?;

        let inbox_id = collection_with_role_tx(tx, account_id, SystemRole::Inbox)?;
        let restore_includes_inbox = inbox_id.is_some_and(|id| restore_collections.contains(&id));
        let has_reopen_targets =
            set_thread_done_has_targets_tx(tx, account_id, thread_id, &snapshot, false)?;
        let has_inbox =
            !members_in_scope_for_overlay(tx, thread_id, Some(&snapshot), MemberScope::Done)?
                .is_empty();
        let should_queue_reopen = (restore_includes_inbox && (has_inbox || has_reopen_targets))
            || (restore_collections.is_empty() && has_reopen_targets);

        if should_queue_reopen {
            let mutation_id = MutationId::new_v7();
            let mutation_seq = next_mail_mutation_seq(tx)?;
            let op = OutboxOp::SetThreadsDone {
                thread_ids: vec![thread_id],
                is_done: false,
            };
            insert_mail_outbox_row(
                tx,
                mutation_id,
                account_id,
                OutboxTargetKind::Thread,
                &tid_str,
                mutation_seq,
                &op,
                &UndoSnapshot::Thread(snapshot),
                OutboxStatus::Queued,
                None,
                now,
            )?;
        }
        refresh_thread_tx(tx, thread_id)?;

        woken.push(thread_id);
        dirty.push(DirtyEvent::ThreadsChanged {
            account_id,
            thread_ids: vec![thread_id],
        });
    }

    Ok((woken, dirty))
}

pub(crate) fn unsnooze_thread_tx(
    tx: &Transaction<'_>,
    account_id: AccountId,
    thread_id: ThreadId,
    now: DateTime<Utc>,
) -> StoreResult<Vec<DirtyEvent>> {
    let tid = thread_id.to_string();
    let restore_collections: Vec<CollectionId> = tx
        .query_row(
            "SELECT restore_collections_json FROM snooze_entries WHERE thread_id = ?1",
            [&tid],
            |r| r.get::<_, String>(0),
        )
        .optional()?
        .as_deref()
        .map(parse_json)
        .transpose()?
        .unwrap_or_default();

    tx.execute(
        "UPDATE snooze_entries SET state = ?2 WHERE thread_id = ?1",
        params![tid, snooze_state_as_str(SnoozeState::Cancelled)],
    )?;

    if let Some((
        existing_id,
        _,
        OutboxOp::SetThreadsDone { is_done: true, .. },
        existing_snap_json,
    )) = find_latest_queued_thread_op(tx, &tid)?
    {
        tx.execute(
            "DELETE FROM outbox_mutations WHERE id = ?1",
            [existing_id.to_string()],
        )?;
        if let Ok(UndoSnapshot::Thread(prev_snap)) = parse_json(&existing_snap_json) {
            restore_unlinked_folders_tx(tx, &prev_snap, false)?;
        }
    }

    refresh_thread_tx(tx, thread_id)?;

    let inbox_id = collection_with_role_tx(tx, account_id, SystemRole::Inbox)?;
    let restore_includes_inbox = inbox_id.is_some_and(|id| restore_collections.contains(&id));
    if restore_includes_inbox || restore_collections.is_empty() {
        let snapshot = capture_thread_snapshot(tx, thread_id)?;
        if set_thread_done_has_targets_tx(tx, account_id, thread_id, &snapshot, false)? {
            let mutation_id = MutationId::new_v7();
            let mutation_seq = next_mail_mutation_seq(tx)?;
            let op = OutboxOp::SetThreadsDone {
                thread_ids: vec![thread_id],
                is_done: false,
            };
            insert_mail_outbox_row(
                tx,
                mutation_id,
                account_id,
                OutboxTargetKind::Thread,
                &tid,
                mutation_seq,
                &op,
                &UndoSnapshot::Thread(snapshot),
                OutboxStatus::Queued,
                None,
                now,
            )?;
            refresh_thread_tx(tx, thread_id)?;
        }
    }

    Ok(vec![DirtyEvent::ThreadsChanged {
        account_id,
        thread_ids: vec![thread_id],
    }])
}

pub(crate) fn save_draft_tx(
    tx: &Transaction<'_>,
    mut req: DraftSaveRequest,
) -> StoreResult<(DraftSaveOutcome, Vec<DirtyEvent>)> {
    req.subject = normalize_text_nfc(&req.subject);
    req.snippet = normalize_text_nfc(&req.snippet);
    req.from = req.from.with_nfc_name();
    for addr in req
        .to
        .iter_mut()
        .chain(req.cc.iter_mut())
        .chain(req.bcc.iter_mut())
    {
        *addr = addr.with_nfc_name();
    }

    let now_ms = dt_to_ms(req.now);
    let aid_str = req.account_id.to_string();

    let stored: Option<(String, String)> = match req.draft_message_id {
        Some(mid) => tx
            .query_row(
                "SELECT thread_id, remote_id FROM messages WHERE id = ?1",
                [mid.to_string()],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?,
        None => None,
    };
    let (thread_id, stored_remote_id) = match stored {
        Some((thread_id, remote_id)) => (parse_id(thread_id)?, Some(remote_id)),
        None => (
            resolve_or_create_draft_thread(tx, &req, req.thread_id, now_ms)?,
            None,
        ),
    };

    let draft_message_id = req.draft_message_id.unwrap_or_else(MessageId::new_v7);
    let mid_str = draft_message_id.to_string();
    let tid_str = thread_id.to_string();
    let resolved_remote_draft_id = match req.remote_draft_id.clone() {
        Some(remote_id) => Some(remote_id),
        None => remote_draft_id(tx, draft_message_id)?,
    };
    let stored_remote_id = stored_remote_id
        .or_else(|| req.remote_draft_id.clone())
        .unwrap_or_else(|| format!("local-draft-{mid_str}"));

    let from_json = serde_json::to_string(&vec![req.from.clone()])?;
    let to_json = serde_json::to_string(&req.to)?;
    let cc_json = serde_json::to_string(&req.cc)?;
    let bcc_json = serde_json::to_string(&req.bcc)?;

    let rowid: i64 = tx.query_row(
        "INSERT INTO messages (
            id, thread_id, account_id, remote_id, rfc_message_id, header_fingerprint,
            orphaned_at_ms, in_reply_to, references_json, from_addr_json, to_addrs_json,
            cc_addrs_json, bcc_addrs_json, reply_to_json, subject, novel_snippet,
            plain_search_text, sent_at_ms, received_at_ms, is_unread, is_starred,
            is_draft, is_optimistic_send, body_cache_state, raw_eml_relpath
         ) VALUES (
            ?1, ?2, ?3, ?4, NULL, ?5,
            NULL, NULL, '[]', ?6, ?7,
            ?8, ?9, '[]', ?10, ?11,
            ?11, ?12, ?12, 0, 0,
            1, 0, 2, ?13
         )
         ON CONFLICT(id) DO UPDATE SET
            remote_id = excluded.remote_id,
            from_addr_json = excluded.from_addr_json,
            to_addrs_json = excluded.to_addrs_json,
            cc_addrs_json = excluded.cc_addrs_json,
            bcc_addrs_json = excluded.bcc_addrs_json,
            subject = excluded.subject,
            novel_snippet = excluded.novel_snippet,
            plain_search_text = excluded.plain_search_text,
            sent_at_ms = excluded.sent_at_ms,
            received_at_ms = excluded.received_at_ms,
            raw_eml_relpath = excluded.raw_eml_relpath
         RETURNING rowid",
        params![
            mid_str,
            tid_str,
            aid_str,
            stored_remote_id,
            format!("draft-{mid_str}"),
            from_json,
            to_json,
            cc_json,
            bcc_json,
            req.subject,
            req.snippet,
            now_ms,
            req.raw_eml_relpath,
        ],
        |r| r.get(0),
    )?;

    if let Some(drafts_col_id) = tx
        .query_row(
            "SELECT id FROM collections WHERE account_id = ?1 AND system_role = 'drafts' LIMIT 1",
            [&aid_str],
            |r| r.get::<_, String>(0),
        )
        .optional()?
    {
        add_membership_tx(tx, &mid_str, &drafts_col_id)?;
    }

    index_message_tx(tx, rowid)?;

    let msg_count: i64 = tx.query_row(
        "SELECT COUNT(*) FROM messages WHERE thread_id = ?1 AND orphaned_at_ms IS NULL",
        [&tid_str],
        |r| r.get(0),
    )?;
    tx.execute(
        "UPDATE threads SET message_count = ?2 WHERE id = ?1",
        params![tid_str, msg_count],
    )?;
    let is_only_a_draft = msg_count == 1;
    if is_only_a_draft {
        tx.execute(
            "UPDATE threads
             SET subject = ?2,
                 normalized_subject = ?3,
                 participants_json = ?4,
                 snippet = ?5,
                 last_message_at_ms = MAX(last_message_at_ms, ?6)
             WHERE id = ?1",
            params![
                tid_str,
                req.subject,
                normalize_subject(&req.subject),
                draft_participants_json(&req)?,
                req.snippet,
                now_ms,
            ],
        )?;
    }

    let op = OutboxOp::UpsertDraft {
        draft_message_id,
        remote_draft_id: resolved_remote_draft_id,
        raw_eml_relpath: req.raw_eml_relpath,
    };

    let existing_queued: Option<String> = tx
        .query_row(
            "SELECT id FROM outbox_mutations
             WHERE target_entity_kind = 'draft'
               AND target_entity_id = ?1
               AND status IN ('queued', 'paused', 'retry_backoff')
             ORDER BY mutation_seq DESC
             LIMIT 1",
            [&mid_str],
            |r| r.get(0),
        )
        .optional()?;

    let mutation_id = if let Some(existing_id_str) = existing_queued {
        tx.execute(
            "UPDATE outbox_mutations SET op_json = ?2 WHERE id = ?1",
            params![existing_id_str, serde_json::to_string(&op)?],
        )?;
        parse_id(existing_id_str)?
    } else {
        let mid = MutationId::new_v7();
        let seq = next_mail_mutation_seq(tx)?;
        insert_mail_outbox_row(
            tx,
            mid,
            req.account_id,
            OutboxTargetKind::Draft,
            &mid_str,
            seq,
            &op,
            &UndoSnapshot::None,
            OutboxStatus::Queued,
            None,
            req.now,
        )?;
        mid
    };

    Ok((
        DraftSaveOutcome {
            draft_message_id,
            thread_id,
            mutation_id,
        },
        vec![DirtyEvent::ThreadsChanged {
            account_id: req.account_id,
            thread_ids: vec![thread_id],
        }],
    ))
}

fn draft_participants_json(req: &DraftSaveRequest) -> StoreResult<String> {
    let participants: Vec<&EmailAddress> = std::iter::once(&req.from).chain(&req.to).collect();
    Ok(serde_json::to_string(&participants)?)
}

fn resolve_or_create_draft_thread(
    tx: &Transaction<'_>,
    req: &DraftSaveRequest,
    maybe_tid: Option<ThreadId>,
    now_ms: i64,
) -> StoreResult<ThreadId> {
    if let Some(tid) = maybe_tid {
        let exists = tx
            .query_row(
                "SELECT 1 FROM threads WHERE id = ?1",
                [tid.to_string()],
                |_| Ok(()),
            )
            .optional()?
            .is_some();
        if exists {
            return Ok(tid);
        }
    }

    let tid = maybe_tid.unwrap_or_else(ThreadId::new_v7);
    tx.execute(
        "INSERT INTO threads (
            id, account_id, remote_thread_id, subject, normalized_subject, snippet,
            participants_json, message_count, unread_count, in_inbox, is_done_archived,
            in_trash_only, is_pinned, is_starred, is_muted, has_attachments,
            has_calendar_invite, invite_rsvp_status, snoozed_until_ms, last_message_at_ms
         ) VALUES (
            ?1, ?2, NULL, ?3, ?4, ?5,
            ?6, 0, 0, 0, 0,
            0, 0, 0, 0, 0,
            0, NULL, NULL, ?7
         )",
        params![
            tid.to_string(),
            req.account_id.to_string(),
            req.subject,
            normalize_subject(&req.subject),
            req.snippet,
            draft_participants_json(req)?,
            now_ms,
        ],
    )?;
    Ok(tid)
}

pub(crate) fn delete_draft_tx(
    tx: &Transaction<'_>,
    account_id: AccountId,
    draft_message_id: MessageId,
    explicit_remote_draft_id: Option<String>,
    now: DateTime<Utc>,
) -> StoreResult<(Option<MutationId>, Vec<DirtyEvent>)> {
    let mid_str = draft_message_id.to_string();
    let row: Option<String> = tx
        .query_row(
            "SELECT thread_id FROM messages WHERE id = ?1 AND is_draft = 1",
            [&mid_str],
            |r| r.get(0),
        )
        .optional()?;
    let stored_remote = remote_draft_id(tx, draft_message_id)?;

    tx.execute(
        "DELETE FROM outbox_mutations
         WHERE target_entity_kind = 'draft'
           AND target_entity_id = ?1
           AND status IN ('queued', 'paused', 'retry_backoff')",
        [&mid_str],
    )?;

    let mut dirty = Vec::new();
    let mut deleted_thread_id = None;
    if let Some(tid_str) = row {
        let thread_id: ThreadId = parse_id(tid_str.clone())?;
        deleted_thread_id = Some(thread_id);
        tx.execute("DELETE FROM messages WHERE id = ?1", [&mid_str])?;
        let remaining: i64 = tx.query_row(
            "SELECT COUNT(*) FROM messages WHERE thread_id = ?1",
            [&tid_str],
            |r| r.get(0),
        )?;
        if remaining == 0 {
            tx.execute("DELETE FROM threads WHERE id = ?1", [&tid_str])?;
        } else {
            tx.execute(
                "UPDATE threads
                 SET message_count = ?2,
                     has_attachments =
                         EXISTS(SELECT 1 FROM attachments WHERE thread_id = ?1 AND is_inline = 0 AND is_calendar_invite = 0)
                 WHERE id = ?1",
                params![tid_str, remaining],
            )?;
        }
        dirty.push(DirtyEvent::ThreadsChanged {
            account_id,
            thread_ids: vec![thread_id],
        });
    }

    let remote_draft_id = explicit_remote_draft_id.or(stored_remote);
    let mutation_id = if let Some(remote_id) = remote_draft_id {
        let mutation_id = MutationId::new_v7();
        let seq = next_mail_mutation_seq(tx)?;
        let op = OutboxOp::DeleteDraft {
            draft_message_id,
            remote_draft_id: Some(remote_id),
        };
        let undo_snapshot = deleted_thread_id.map_or(UndoSnapshot::None, |thread_id| {
            UndoSnapshot::DraftThread { thread_id }
        });
        insert_mail_outbox_row(
            tx,
            mutation_id,
            account_id,
            OutboxTargetKind::Draft,
            &mid_str,
            seq,
            &op,
            &undo_snapshot,
            OutboxStatus::Queued,
            None,
            now,
        )?;
        Some(mutation_id)
    } else {
        None
    };

    Ok((mutation_id, dirty))
}

pub(crate) fn record_contact_interaction_tx(
    tx: &Transaction<'_>,
    email: &str,
    display_name: &str,
    is_sent: bool,
    at_ms: i64,
) -> StoreResult<()> {
    let email = email.trim().to_ascii_lowercase();
    if email.is_empty() {
        return Ok(());
    }
    let display_name = display_name.trim();
    let sent_inc = i64::from(is_sent);
    let recv_inc = i64::from(!is_sent);
    tx.execute(
        "INSERT INTO contacts_frecency (email, display_name, sent_count, received_count, last_interaction_ms)
         VALUES (?1, ?2, ?3, ?4, ?5)
         ON CONFLICT(email) DO UPDATE SET
            display_name = CASE
                WHEN excluded.display_name != '' THEN excluded.display_name
                ELSE contacts_frecency.display_name
            END,
            sent_count = contacts_frecency.sent_count + excluded.sent_count,
            received_count = contacts_frecency.received_count + excluded.received_count,
            last_interaction_ms = MAX(contacts_frecency.last_interaction_ms, excluded.last_interaction_ms)",
        params![email, display_name, sent_inc, recv_inc, at_ms],
    )?;
    Ok(())
}

pub(crate) fn enqueue_send_with_hold_tx(
    tx: &Transaction<'_>,
    req: SendHoldRequest,
) -> StoreResult<(MutationOutcome, Vec<DirtyEvent>)> {
    enqueue_send_with_hold_and_draft_tx(tx, req, None, None)
}

/// Queues a mail the app writes itself, unless one with this `Message-ID` was queued before. A
/// calendar change that runs again after a crash then tells its guests only once.
pub(crate) fn enqueue_send_once_tx(
    tx: &Transaction<'_>,
    req: SendHoldRequest,
) -> StoreResult<Vec<DirtyEvent>> {
    let is_known: bool = tx.query_row(
        "SELECT EXISTS(
            SELECT 1 FROM messages WHERE account_id = ?1 AND rfc_message_id = ?2
         )",
        params![req.account_id.to_string(), req.rfc_message_id],
        |r| r.get(0),
    )?;
    if is_known {
        return Ok(Vec::new());
    }
    let (_, dirty) = enqueue_send_with_hold_tx(tx, req)?;
    Ok(dirty)
}

pub(crate) fn enqueue_send_with_hold_and_draft_tx(
    tx: &Transaction<'_>,
    mut req: SendHoldRequest,
    associated_draft_message_id: Option<MessageId>,
    invite_answer: Option<MailedAnswerUndo>,
) -> StoreResult<(MutationOutcome, Vec<DirtyEvent>)> {
    req.subject = normalize_text_nfc(&req.subject);
    req.snippet = normalize_text_nfc(&req.snippet);
    req.from = req.from.with_nfc_name();
    for addr in &mut req.to {
        *addr = addr.with_nfc_name();
    }

    let now_ms = dt_to_ms(req.now);
    let hold_ms = i64::from(req.hold_duration_secs) * 1000;
    let not_before_ms = now_ms + hold_ms;

    let removed_draft = match associated_draft_message_id {
        Some(draft_id) => capture_and_delete_local_draft_tx(tx, draft_id)?,
        None => None,
    };

    let (thread_id, created_thread) = match req.thread_id {
        Some(tid) => {
            let exists: bool = tx
                .query_row(
                    "SELECT 1 FROM threads WHERE id = ?1",
                    [tid.to_string()],
                    |_| Ok(()),
                )
                .optional()?
                .is_some();
            if exists {
                (tid, false)
            } else {
                create_optimistic_send_thread(tx, &req, tid, now_ms)?;
                (tid, true)
            }
        }
        None => {
            let tid = ThreadId::new_v7();
            create_optimistic_send_thread(tx, &req, tid, now_ms)?;
            (tid, true)
        }
    };

    let msg_id = MessageId::new_v7();
    let msg_id_str = msg_id.to_string();
    let tid_str = thread_id.to_string();
    let aid_str = req.account_id.to_string();
    let from_json = serde_json::to_string(&vec![req.from.clone()])?;
    let to_json = serde_json::to_string(&req.to)?;
    let remote_id = format!("optimistic-send-{msg_id_str}");

    let rowid: i64 = tx.query_row(
        "INSERT INTO messages (
            id, thread_id, account_id, remote_id, rfc_message_id, header_fingerprint,
            orphaned_at_ms, in_reply_to, references_json, from_addr_json, to_addrs_json,
            cc_addrs_json, bcc_addrs_json, reply_to_json, subject, novel_snippet,
            plain_search_text, sent_at_ms, received_at_ms, is_unread, is_starred,
            is_draft, is_optimistic_send, body_cache_state, raw_eml_relpath
         ) VALUES (
            ?1, ?2, ?3, ?4, ?5, ?6,
            NULL, NULL, '[]', ?7, ?8,
            '[]', '[]', '[]', ?9, ?10,
            ?10, ?11, ?11, 0, 0,
            0, 1, 2, ?12
         )
         RETURNING rowid",
        params![
            msg_id_str,
            tid_str,
            aid_str,
            remote_id,
            req.rfc_message_id,
            format!("opt-{msg_id_str}"),
            from_json,
            to_json,
            req.subject,
            req.snippet,
            now_ms,
            req.raw_eml_relpath,
        ],
        |r| r.get(0),
    )?;

    if let Some(sent) = collection_with_role_tx(tx, req.account_id, SystemRole::Sent)? {
        add_membership_tx(tx, &msg_id_str, &sent.to_string())?;
    }

    index_message_tx(tx, rowid)?;

    tx.execute(
        "UPDATE threads
         SET message_count = message_count + 1,
             snippet = ?2,
             last_message_at_ms = MAX(last_message_at_ms, ?3)
         WHERE id = ?1",
        params![tid_str, req.snippet, now_ms],
    )?;

    let mutation_id = MutationId::new_v7();
    let mutation_seq = next_mail_mutation_seq(tx)?;
    let op = OutboxOp::SendMessage {
        optimistic_message_id: msg_id,
        associated_remote_draft_id: req.associated_remote_draft_id,
        rfc_message_id: req.rfc_message_id,
        raw_eml_relpath: req.raw_eml_relpath,
        smtp_transmitted: false,
    };
    let status = if req.hold_duration_secs == 0 {
        OutboxStatus::Queued
    } else {
        OutboxStatus::PendingHold
    };
    let not_before = (req.hold_duration_secs > 0).then_some(not_before_ms);

    let removed_draft_tid = removed_draft
        .as_ref()
        .and_then(|d| parse_id::<ThreadId>(d.thread_id.clone()).ok());

    insert_mail_outbox_row(
        tx,
        mutation_id,
        req.account_id,
        OutboxTargetKind::Message,
        &msg_id_str,
        mutation_seq,
        &op,
        &UndoSnapshot::SendHold(SendHoldUndoSnapshot {
            optimistic_message_id: msg_id,
            thread_id,
            created_thread,
            removed_draft: removed_draft.map(Box::new),
            invite_answer,
        }),
        status,
        not_before,
        req.now,
    )?;

    let mut affected_tids = vec![thread_id];
    if let Some(draft_tid) = removed_draft_tid
        && draft_tid != thread_id
    {
        let remaining = recompute_thread_aggregates_tx(tx, draft_tid)?;
        if remaining == 0 {
            tx.execute("DELETE FROM threads WHERE id = ?1", [draft_tid.to_string()])?;
        }
        affected_tids.push(draft_tid);
    }

    Ok((
        MutationOutcome {
            mutation_id,
            mutation_seq,
            coalesced: false,
            cancelled_opposite: false,
            affected_message_ids: vec![msg_id],
        },
        vec![
            DirtyEvent::MessagesChanged {
                account_id: req.account_id,
                thread_id,
                message_ids: vec![msg_id],
            },
            DirtyEvent::ThreadsChanged {
                account_id: req.account_id,
                thread_ids: affected_tids,
            },
        ],
    ))
}

fn capture_and_delete_local_draft_tx(
    tx: &Transaction<'_>,
    draft_id: MessageId,
) -> StoreResult<Option<RemovedDraftSnapshot>> {
    let draft_str = draft_id.to_string();
    let row = tx
        .query_row(
            "SELECT id, thread_id, account_id, remote_id, rfc_message_id, header_fingerprint,
                    in_reply_to, references_json, from_addr_json, to_addrs_json, cc_addrs_json,
                    bcc_addrs_json, reply_to_json, subject, novel_snippet, plain_search_text,
                    sent_at_ms, received_at_ms, is_unread, is_starred, body_cache_state,
                    sanitized_html_relpath, quoted_html_relpath, raw_eml_relpath
             FROM messages
             WHERE id = ?1 AND is_draft = 1",
            [&draft_str],
            |r| {
                Ok(RemovedDraftSnapshot {
                    id: r.get(0)?,
                    thread_id: r.get(1)?,
                    account_id: r.get(2)?,
                    remote_id: r.get(3)?,
                    rfc_message_id: r.get(4)?,
                    header_fingerprint: r.get(5)?,
                    in_reply_to: r.get(6)?,
                    references_json: r.get(7)?,
                    from_addr_json: r.get(8)?,
                    to_addrs_json: r.get(9)?,
                    cc_addrs_json: r.get(10)?,
                    bcc_addrs_json: r.get(11)?,
                    reply_to_json: r.get(12)?,
                    subject: r.get(13)?,
                    novel_snippet: r.get(14)?,
                    plain_search_text: r.get(15)?,
                    sent_at_ms: r.get(16)?,
                    received_at_ms: r.get(17)?,
                    is_unread: r.get(18)?,
                    is_starred: r.get(19)?,
                    body_cache_state: r.get(20)?,
                    sanitized_html_relpath: r.get(21)?,
                    quoted_html_relpath: r.get(22)?,
                    raw_eml_relpath: r.get(23)?,
                    collection_ids: Vec::new(),
                    outbox_rows: Vec::new(),
                })
            },
        )
        .optional()?;

    let Some(mut snap) = row else {
        return Ok(None);
    };

    snap.collection_ids = {
        let mut stmt = tx.prepare(
            "SELECT member.collection_id, copy.imap_uid
             FROM message_collections member
             LEFT JOIN message_copies copy
               ON copy.message_id = member.message_id
              AND copy.collection_id = member.collection_id
             WHERE member.message_id = ?1",
        )?;
        stmt.query_map([&draft_str], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<Result<Vec<_>, _>>()?
    };

    snap.outbox_rows = {
        let mut stmt = tx.prepare(
            "SELECT id, account_id, idempotency_key, target_entity_kind, target_entity_id,
                    mutation_seq, op_json, undo_snapshot_json, status, created_at_ms
             FROM outbox_mutations
             WHERE target_entity_kind = 'draft'
               AND target_entity_id = ?1
               AND status IN ('queued', 'paused', 'retry_backoff')",
        )?;
        let rows = stmt
            .query_map([&draft_str], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, String>(4)?,
                    r.get::<_, i64>(5)?,
                    r.get::<_, String>(6)?,
                    r.get::<_, String>(7)?,
                    r.get::<_, String>(8)?,
                    r.get::<_, i64>(9)?,
                ))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        let mut parsed = Vec::new();
        for (id, aid, ikey, kind, tid, seq, op_json, undo_json, status, created) in rows {
            if matches!(
                parse_json::<OutboxOp>(&op_json),
                Ok(OutboxOp::UpsertDraft { .. })
            ) {
                parsed.push(RemovedDraftOutboxRow {
                    id: parse_id(id)?,
                    account_id: parse_id(aid)?,
                    idempotency_key: ikey,
                    target_entity_kind: kind,
                    target_entity_id: tid,
                    mutation_seq: seq,
                    op_json,
                    undo_snapshot_json: undo_json,
                    status,
                    created_at_ms: created,
                });
            }
        }
        parsed
    };

    for row in &snap.outbox_rows {
        tx.execute(
            "DELETE FROM outbox_mutations WHERE id = ?1",
            [row.id.to_string()],
        )?;
    }

    if let Some(rowid) = tx
        .query_row(
            "SELECT rowid FROM messages WHERE id = ?1",
            [&draft_str],
            |r| r.get::<_, i64>(0),
        )
        .optional()?
    {
        tx.execute("DELETE FROM messages_fts WHERE rowid = ?1", [rowid])?;
    }
    tx.execute("DELETE FROM messages WHERE id = ?1", [&draft_str])?;

    Ok(Some(snap))
}

fn restore_removed_draft_tx(
    tx: &Transaction<'_>,
    draft: &RemovedDraftSnapshot,
) -> StoreResult<ThreadId> {
    let tid: ThreadId = parse_id(draft.thread_id.clone())?;
    let thread_exists = tx
        .query_row(
            "SELECT 1 FROM threads WHERE id = ?1",
            [&draft.thread_id],
            |_| Ok(()),
        )
        .optional()?
        .is_some();
    if !thread_exists {
        tx.execute(
            "INSERT INTO threads (
                id, account_id, remote_thread_id, subject, normalized_subject, snippet,
                participants_json, message_count, unread_count, in_inbox, is_done_archived,
                in_trash_only, is_pinned, is_starred, is_muted, has_attachments,
                has_calendar_invite, invite_rsvp_status, snoozed_until_ms, last_message_at_ms
             ) VALUES (
                ?1, ?2, NULL, ?3, ?4, ?5,
                ?6, 0, 0, 0, 0,
                0, 0, 0, 0, 0,
                0, NULL, NULL, ?7
             )",
            params![
                draft.thread_id,
                draft.account_id,
                draft.subject,
                normalize_subject(&draft.subject),
                draft.novel_snippet,
                draft.from_addr_json,
                draft.sent_at_ms,
            ],
        )?;
    }

    let rowid: i64 = tx.query_row(
        "INSERT OR REPLACE INTO messages (
            id, thread_id, account_id, remote_id, rfc_message_id, header_fingerprint,
            orphaned_at_ms, in_reply_to, references_json, from_addr_json, to_addrs_json,
            cc_addrs_json, bcc_addrs_json, reply_to_json, subject, novel_snippet,
            plain_search_text, sent_at_ms, received_at_ms, is_unread, is_starred,
            is_draft, is_optimistic_send, body_cache_state, sanitized_html_relpath,
            quoted_html_relpath, raw_eml_relpath
         ) VALUES (
            ?1, ?2, ?3, ?4, ?5, ?6,
            NULL, ?7, ?8, ?9, ?10,
            ?11, ?12, ?13, ?14, ?15,
            ?16, ?17, ?18, ?19, ?20,
            1, 0, ?21, ?22, ?23, ?24
         )
         RETURNING rowid",
        params![
            draft.id,
            draft.thread_id,
            draft.account_id,
            draft.remote_id,
            draft.rfc_message_id,
            draft.header_fingerprint,
            draft.in_reply_to,
            draft.references_json,
            draft.from_addr_json,
            draft.to_addrs_json,
            draft.cc_addrs_json,
            draft.bcc_addrs_json,
            draft.reply_to_json,
            draft.subject,
            draft.novel_snippet,
            draft.plain_search_text,
            draft.sent_at_ms,
            draft.received_at_ms,
            draft.is_unread,
            draft.is_starred,
            draft.body_cache_state,
            draft.sanitized_html_relpath,
            draft.quoted_html_relpath,
            draft.raw_eml_relpath,
        ],
        |r| r.get(0),
    )?;
    index_message_tx(tx, rowid)?;

    let flags = CopyFlags {
        is_unread: draft.is_unread != 0,
        is_starred: draft.is_starred != 0,
    };
    for (collection_id, uid) in &draft.collection_ids {
        match uid.and_then(|uid| u32::try_from(uid).ok()) {
            Some(uid) => bind_copy_tx(tx, &draft.id, collection_id, uid, flags)?,
            None => add_membership_tx(tx, &draft.id, collection_id)?,
        }
    }

    for row in &draft.outbox_rows {
        tx.execute(
            "INSERT OR IGNORE INTO outbox_mutations (
                id, account_id, idempotency_key, target_entity_kind, target_entity_id,
                mutation_seq, op_json, undo_snapshot_json, status, not_before_ms,
                attempts, next_retry_at_ms, last_error, created_at_ms
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, NULL, 0, NULL, NULL, ?10)",
            params![
                row.id.to_string(),
                row.account_id.to_string(),
                row.idempotency_key,
                row.target_entity_kind,
                row.target_entity_id,
                row.mutation_seq,
                row.op_json,
                row.undo_snapshot_json,
                row.status,
                row.created_at_ms,
            ],
        )?;
    }

    let _ = recompute_thread_aggregates_tx(tx, tid)?;
    Ok(tid)
}

fn create_optimistic_send_thread(
    tx: &Transaction<'_>,
    req: &SendHoldRequest,
    thread_id: ThreadId,
    now_ms: i64,
) -> StoreResult<()> {
    let mut participants = vec![req.from.clone()];
    participants.extend(req.to.iter().cloned());
    let participants_json = serde_json::to_string(&participants)?;
    tx.execute(
        "INSERT INTO threads (
            id, account_id, remote_thread_id, subject, normalized_subject, snippet,
            participants_json, message_count, unread_count, in_inbox, is_done_archived,
            in_trash_only, is_pinned, is_starred, is_muted, has_attachments,
            has_calendar_invite, invite_rsvp_status, snoozed_until_ms, last_message_at_ms
         ) VALUES (
            ?1, ?2, NULL, ?3, ?4, ?5,
            ?6, 0, 0, 0, 0,
            0, 0, 0, 0, 0,
            0, NULL, NULL, ?7
         )",
        params![
            thread_id.to_string(),
            req.account_id.to_string(),
            req.subject,
            normalize_subject(&req.subject),
            req.snippet,
            participants_json,
            now_ms,
        ],
    )?;
    Ok(())
}

pub(crate) fn cancel_undo_send_tx(
    tx: &Transaction<'_>,
    mutation_id: MutationId,
) -> StoreResult<(bool, Vec<DirtyEvent>)> {
    let mid = mutation_id.to_string();
    let row: Option<(String, String, String)> = tx
        .query_row(
            "SELECT account_id, status, undo_snapshot_json FROM outbox_mutations WHERE id = ?1",
            [&mid],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;

    let Some((aid_str, status_str, snapshot_json)) = row else {
        return Ok((false, Vec::new()));
    };
    if status_str != OutboxStatus::PendingHold.as_str() {
        return Ok((false, Vec::new()));
    }

    let account_id: AccountId = parse_id(aid_str)?;
    let snapshot: UndoSnapshot = parse_json(&snapshot_json)?;
    tx.execute("DELETE FROM outbox_mutations WHERE id = ?1", [&mid])?;

    let mut dirty = Vec::new();
    if let UndoSnapshot::SendHold(send) = snapshot {
        tx.execute(
            "DELETE FROM messages WHERE id = ?1",
            [send.optimistic_message_id.to_string()],
        )?;
        let mut changed_threads = vec![send.thread_id];
        if let Some(draft) = &send.removed_draft {
            let restored_tid = restore_removed_draft_tx(tx, draft)?;
            if !changed_threads.contains(&restored_tid) {
                changed_threads.push(restored_tid);
            }
        }
        let remaining: i64 = tx.query_row(
            "SELECT COUNT(*) FROM messages WHERE thread_id = ?1",
            [send.thread_id.to_string()],
            |r| r.get(0),
        )?;
        if remaining == 0 && send.created_thread {
            tx.execute(
                "DELETE FROM threads WHERE id = ?1",
                [send.thread_id.to_string()],
            )?;
        } else if remaining > 0 {
            tx.execute(
                "UPDATE threads SET message_count = ?2 WHERE id = ?1",
                params![send.thread_id.to_string(), remaining],
            )?;
        }
        dirty.push(DirtyEvent::ThreadsChanged {
            account_id,
            thread_ids: changed_threads,
        });
    }

    Ok((true, dirty))
}

pub(crate) fn flush_due_holds_tx(
    tx: &Transaction<'_>,
    now: DateTime<Utc>,
    force_all: bool,
) -> StoreResult<Vec<MutationId>> {
    let ids: Vec<String> = if force_all {
        let mut stmt = tx.prepare(
            "SELECT id FROM outbox_mutations WHERE status = 'pending_hold' ORDER BY mutation_seq ASC",
        )?;
        stmt.query_map([], |r| r.get(0))?
            .collect::<Result<Vec<_>, _>>()?
    } else {
        let now_ms = dt_to_ms(now);
        let mut stmt = tx.prepare(
            "SELECT id FROM outbox_mutations
             WHERE status = 'pending_hold' AND (not_before_ms IS NULL OR not_before_ms <= ?1)
             ORDER BY mutation_seq ASC",
        )?;
        stmt.query_map([now_ms], |r| r.get(0))?
            .collect::<Result<Vec<_>, _>>()?
    };

    let mut promoted = Vec::with_capacity(ids.len());
    for id_str in ids {
        tx.execute(
            "UPDATE outbox_mutations SET status = 'queued', not_before_ms = NULL WHERE id = ?1",
            [&id_str],
        )?;
        promoted.push(parse_id(id_str)?);
    }
    Ok(promoted)
}

pub(crate) fn recover_outbox_on_startup_tx(
    tx: &Transaction<'_>,
    now: DateTime<Utc>,
) -> StoreResult<StartupOutboxRecovery> {
    let promoted_due_holds = flush_due_holds_tx(tx, now, false)?;

    let remaining_pending_holds = {
        let mut stmt = tx.prepare(
            "SELECT id, account_id, idempotency_key, target_entity_kind, target_entity_id,
                    mutation_seq, op_json, status, not_before_ms, attempts, next_retry_at_ms,
                    last_error, created_at_ms
             FROM outbox_mutations
             WHERE status = 'pending_hold'
             ORDER BY mutation_seq ASC",
        )?;
        stmt.query_map([], |r| Ok(row_to_outbox_mutation(r)))?
            .collect::<Result<Vec<_>, _>>()?
            .into_iter()
            .collect::<StoreResult<Vec<_>>>()?
    };

    let in_flight = {
        let mut stmt = tx.prepare(
            "SELECT id, account_id, idempotency_key, target_entity_kind, target_entity_id,
                    mutation_seq, op_json, status, not_before_ms, attempts, next_retry_at_ms,
                    last_error, created_at_ms
             FROM outbox_mutations
             WHERE status = 'in_flight'
             ORDER BY mutation_seq ASC",
        )?;
        stmt.query_map([], |r| Ok(row_to_outbox_mutation(r)))?
            .collect::<Result<Vec<_>, _>>()?
            .into_iter()
            .collect::<StoreResult<Vec<_>>>()?
    };

    let mut requeued_non_send_in_flight = Vec::new();
    let mut interrupted_in_flight_sends = Vec::new();
    for item in in_flight {
        match item.op {
            OutboxOp::SendMessage { .. } => {
                tx.execute(
                    "UPDATE outbox_mutations SET status = 'queued' WHERE id = ?1",
                    [item.id.to_string()],
                )?;
                interrupted_in_flight_sends.push(item);
            }
            _ => {
                tx.execute(
                    "UPDATE outbox_mutations SET status = 'queued' WHERE id = ?1",
                    [item.id.to_string()],
                )?;
                requeued_non_send_in_flight.push(item.id);
            }
        }
    }

    let cal_in_flight: Vec<String> = {
        let mut stmt = tx.prepare(
            "SELECT id FROM calendar_outbox WHERE status = 'in_flight' ORDER BY mutation_seq ASC",
        )?;
        stmt.query_map([], |r| r.get(0))?
            .collect::<Result<Vec<_>, _>>()?
    };
    for cal_id_str in cal_in_flight {
        tx.execute(
            "UPDATE calendar_outbox SET status = 'queued' WHERE id = ?1",
            [&cal_id_str],
        )?;
        requeued_non_send_in_flight.push(parse_id(cal_id_str)?);
    }

    Ok(StartupOutboxRecovery {
        promoted_due_holds,
        remaining_pending_holds,
        requeued_non_send_in_flight,
        interrupted_in_flight_sends,
    })
}

pub(crate) fn rollback_mail_mutation_tx(
    tx: &Transaction<'_>,
    mutation_id: MutationId,
    reason: String,
) -> StoreResult<Vec<DirtyEvent>> {
    let mid = mutation_id.to_string();
    let row: Option<(String, String, String)> = tx
        .query_row(
            "SELECT account_id, undo_snapshot_json, op_json FROM outbox_mutations WHERE id = ?1",
            [&mid],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;

    let Some((aid_str, snapshot_json, op_json)) = row else {
        return Err(StoreError::NotFound {
            kind: "outbox_mutation",
            id: mid,
        });
    };

    let account_id: AccountId = parse_id(aid_str)?;
    let snapshot: UndoSnapshot = parse_json(&snapshot_json)?;

    tx.execute(
        "UPDATE outbox_mutations SET status = 'failed_permanent', last_error = ?2 WHERE id = ?1",
        params![mid, reason],
    )?;

    let mut dirty = vec![DirtyEvent::MutationRolledBack {
        account_id,
        mutation_id,
        reason,
    }];

    match snapshot {
        UndoSnapshot::Thread(snap) => {
            let tid = snap.thread_id.to_string();
            let has_unread_col: bool = tx
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM collections WHERE account_id = ?1 AND UPPER(remote_id) = 'UNREAD')",
                    [account_id.to_string()],
                    |r| r.get::<_, i64>(0),
                )?
                != 0;
            let has_starred_col: bool = tx
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM collections WHERE account_id = ?1 AND UPPER(remote_id) = 'STARRED')",
                    [account_id.to_string()],
                    |r| r.get::<_, i64>(0),
                )?
                != 0;

            if has_unread_col {
                tx.execute(
                    "UPDATE messages
                     SET is_unread = EXISTS(
                         SELECT 1 FROM message_collections mc
                         JOIN collections c ON c.id = mc.collection_id
                         WHERE mc.message_id = messages.id AND UPPER(c.remote_id) = 'UNREAD'
                     )
                     WHERE thread_id = ?1",
                    [&tid],
                )?;
            } else {
                for msg in &snap.message_flags {
                    tx.execute(
                        "UPDATE messages SET is_unread = ?2 WHERE id = ?1",
                        params![msg.message_id.to_string(), i64::from(msg.is_unread)],
                    )?;
                }
            }

            if has_starred_col {
                tx.execute(
                    "UPDATE messages
                     SET is_starred = EXISTS(
                         SELECT 1 FROM message_collections mc
                         JOIN collections c ON c.id = mc.collection_id
                         WHERE mc.message_id = messages.id AND UPPER(c.remote_id) = 'STARRED'
                     )
                     WHERE thread_id = ?1",
                    [&tid],
                )?;
            } else {
                for msg in &snap.message_flags {
                    tx.execute(
                        "UPDATE messages SET is_starred = ?2 WHERE id = ?1",
                        params![msg.message_id.to_string(), i64::from(msg.is_starred)],
                    )?;
                }
            }

            let mut was_in_spam_before = Vec::new();
            for flag in &snap.message_flags {
                if message_is_in_spam_tx(tx, &flag.message_id.to_string())? {
                    was_in_spam_before.push(flag.message_id);
                }
            }

            let op: OutboxOp = parse_json(&op_json)?;
            let restore_orphans = !matches!(
                op,
                OutboxOp::SetThreadsDone { .. }
                    | OutboxOp::SetReadState { .. }
                    | OutboxOp::SetStarredState { .. }
            );
            restore_unlinked_folders_tx(tx, &snap, restore_orphans)?;
            if snap.snoozed_until_ms.is_some() {
                tx.execute(
                    "UPDATE snooze_entries SET state = ?2 WHERE thread_id = ?1 AND state = ?3",
                    params![
                        tid,
                        snooze_state_as_str(SnoozeState::Scheduled),
                        snooze_state_as_str(SnoozeState::Cancelled),
                    ],
                )?;
            }
            refresh_thread_tx(tx, snap.thread_id)?;

            let mut dirty_threads = BTreeSet::from([snap.thread_id]);
            let mut snapshot_restores_spam = false;
            for (_, collection_id) in &snap.folders {
                if collection_is_spam_tx(tx, &collection_id.to_string())? {
                    snapshot_restores_spam = true;
                    break;
                }
            }
            if snapshot_restores_spam
                && let Some(split_spam_tid) =
                    isolate_spam_messages_tx(tx, account_id, snap.thread_id)?
            {
                let split_ids: HashSet<String> = tx
                    .prepare("SELECT id FROM messages WHERE thread_id = ?1")?
                    .query_map([split_spam_tid.to_string()], |r| r.get(0))?
                    .collect::<Result<_, _>>()?;
                let mut split_snap = snap.clone();
                split_snap
                    .message_flags
                    .retain(|f| split_ids.contains(&f.message_id.to_string()));
                split_snap
                    .folders
                    .retain(|(m, _)| split_ids.contains(&m.to_string()));
                restore_unlinked_folders_tx(tx, &split_snap, restore_orphans)?;
                refresh_thread_tx(tx, split_spam_tid)?;
                dirty_threads.insert(split_spam_tid);
            }
            if !was_in_spam_before.is_empty() {
                let (touched, merged) =
                    reconcile_unspammed_messages_tx(tx, account_id, &was_in_spam_before)?;
                for touched_tid in &touched {
                    refresh_thread_tx(tx, *touched_tid)?;
                }
                dirty_threads.extend(touched);
                dirty_threads.extend(merged);
            }
            dirty.push(DirtyEvent::ThreadsChanged {
                account_id,
                thread_ids: dirty_threads.into_iter().collect(),
            });
        }
        UndoSnapshot::SendHold(send) => {
            tx.execute(
                "DELETE FROM messages WHERE id = ?1",
                [send.optimistic_message_id.to_string()],
            )?;
            let mut changed_threads = vec![send.thread_id];
            if let Some(draft) = &send.removed_draft {
                let restored_tid = restore_removed_draft_tx(tx, draft)?;
                if !changed_threads.contains(&restored_tid) {
                    changed_threads.push(restored_tid);
                }
            }
            let remaining: i64 = tx.query_row(
                "SELECT COUNT(*) FROM messages WHERE thread_id = ?1",
                [send.thread_id.to_string()],
                |r| r.get(0),
            )?;
            if remaining == 0 && send.created_thread {
                tx.execute(
                    "DELETE FROM threads WHERE id = ?1",
                    [send.thread_id.to_string()],
                )?;
            } else if remaining > 0 {
                tx.execute(
                    "UPDATE threads SET message_count = ?2 WHERE id = ?1",
                    params![send.thread_id.to_string(), remaining],
                )?;
            }
            if let Some(answer) = &send.invite_answer {
                changed_threads.extend(undo_mailed_answer_tx(tx, answer)?);
            }
            dirty.push(DirtyEvent::ThreadsChanged {
                account_id,
                thread_ids: changed_threads,
            });
        }
        UndoSnapshot::CalendarRsvp(_)
        | UndoSnapshot::CalendarEvent(_)
        | UndoSnapshot::CalendarSeries(_)
        | UndoSnapshot::DraftThread { .. }
        | UndoSnapshot::None => {
            if let OutboxOp::EmptyCollection { thread_ids, .. } = parse_json(&op_json)? {
                for thread_id in &thread_ids {
                    refresh_thread_tx(tx, *thread_id)?;
                }
                dirty.push(DirtyEvent::ThreadsChanged {
                    account_id,
                    thread_ids,
                });
            }
        }
    }

    Ok(dirty)
}

fn restore_unlinked_folders_tx(
    tx: &Transaction<'_>,
    snapshot: &ThreadUndoSnapshot,
    restore_orphans: bool,
) -> StoreResult<()> {
    let mut folders: BTreeMap<MessageId, Vec<CollectionId>> = BTreeMap::new();
    for msg in &snapshot.message_flags {
        folders.entry(msg.message_id).or_default();
    }
    for (message_id, collection_id) in &snapshot.folders {
        folders.entry(*message_id).or_default().push(*collection_id);
    }
    for (message_id, collection_ids) in folders {
        let message_id = message_id.to_string();
        if has_copies_tx(tx, &message_id)? {
            continue;
        }
        if !restore_orphans {
            let is_orphaned: bool = tx
                .query_row(
                    "SELECT orphaned_at_ms IS NOT NULL FROM messages WHERE id = ?1",
                    [&message_id],
                    |r| r.get(0),
                )
                .optional()?
                .unwrap_or(true);
            if is_orphaned {
                continue;
            }
        }
        tx.execute(
            "DELETE FROM message_collections WHERE message_id = ?1",
            [&message_id],
        )?;
        for collection_id in collection_ids {
            add_membership_tx(tx, &message_id, &collection_id.to_string())?;
        }
        if restore_orphans {
            tx.execute(
                "UPDATE messages SET orphaned_at_ms = NULL WHERE id = ?1",
                [&message_id],
            )?;
        }
    }
    Ok(())
}

pub(crate) fn strip_message_from_pending_snapshots_tx(
    tx: &Transaction<'_>,
    thread_id: ThreadId,
    message_id: MessageId,
) -> StoreResult<()> {
    let tid = thread_id.to_string();
    let pending: Vec<(String, String)> = tx
        .prepare(
            "SELECT id, undo_snapshot_json FROM outbox_mutations
             WHERE target_entity_kind = 'thread'
               AND target_entity_id = ?1
               AND status IN ('pending_hold', 'queued', 'in_flight', 'retry_backoff', 'paused')
             ORDER BY mutation_seq ASC",
        )?
        .query_map([&tid], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<Result<Vec<_>, _>>()?;

    for (id, snap_json) in pending {
        let Ok(UndoSnapshot::Thread(mut snap)) = parse_json::<UndoSnapshot>(&snap_json) else {
            continue;
        };
        if snap.thread_id != thread_id {
            continue;
        }
        let before_folders = snap.folders.len();
        let before_flags = snap.message_flags.len();
        snap.folders.retain(|(mid, _)| *mid != message_id);
        snap.message_flags
            .retain(|flag| flag.message_id != message_id);
        if snap.folders.len() != before_folders || snap.message_flags.len() != before_flags {
            tx.execute(
                "UPDATE outbox_mutations SET undo_snapshot_json = ?2 WHERE id = ?1",
                params![id, serde_json::to_string(&UndoSnapshot::Thread(snap))?],
            )?;
        }
    }
    Ok(())
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PendingOverlayFilter {
    AnyFolderOp,
    AddsSpamOnly,
}

pub(crate) fn is_message_overlaid_by_pending_folder_op_tx(
    tx: &Transaction<'_>,
    thread_id: ThreadId,
    message_id: &str,
) -> StoreResult<bool> {
    is_message_overlaid_by_pending_op_tx(
        tx,
        thread_id,
        message_id,
        PendingOverlayFilter::AnyFolderOp,
    )
}

pub(crate) fn is_message_overlaid_by_pending_spam_op_tx(
    tx: &Transaction<'_>,
    thread_id: ThreadId,
    message_id: &str,
) -> StoreResult<bool> {
    is_message_overlaid_by_pending_op_tx(
        tx,
        thread_id,
        message_id,
        PendingOverlayFilter::AddsSpamOnly,
    )
}

fn is_message_overlaid_by_pending_op_tx(
    tx: &Transaction<'_>,
    thread_id: ThreadId,
    message_id: &str,
    filter: PendingOverlayFilter,
) -> StoreResult<bool> {
    let tid = thread_id.to_string();
    let ops: Vec<(String, String, String)> = tx
        .prepare(
            "SELECT account_id, op_json, undo_snapshot_json FROM outbox_mutations
             WHERE target_entity_kind = 'thread'
               AND target_entity_id = ?1
               AND status IN ('pending_hold', 'queued', 'in_flight', 'retry_backoff', 'paused')
             ORDER BY mutation_seq ASC",
        )?
        .query_map([&tid], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
        .collect::<Result<_, _>>()?;

    for (account_id, op_json, snap_json) in ops {
        let op: OutboxOp = parse_json(&op_json)?;
        match filter {
            PendingOverlayFilter::AddsSpamOnly => {
                if !op_adds_spam_tx(tx, &op)? {
                    continue;
                }
            }
            PendingOverlayFilter::AnyFolderOp => {
                if !matches!(
                    op,
                    OutboxOp::SetThreadsDone { .. }
                        | OutboxOp::TrashThreads { .. }
                        | OutboxOp::UntrashThreads { .. }
                        | OutboxOp::SetThreadsSpam { .. }
                        | OutboxOp::MoveThreads { .. }
                ) {
                    continue;
                }
            }
        }
        let Some((_, scope)) = scope_of(&op) else {
            continue;
        };
        let thread_snapshot = match parse_json::<UndoSnapshot>(&snap_json) {
            Ok(UndoSnapshot::Thread(snap)) if snap.thread_id == thread_id => Some(snap),
            _ => None,
        };
        let Some(snap) = thread_snapshot else {
            return Ok(true);
        };
        let members = members_in_scope_for_overlay(tx, thread_id, Some(&snap), scope)?;
        if members.iter().any(|member| member.message_id == message_id) {
            return Ok(true);
        }
        let filed_in_snap: HashSet<MessageId> = snap.folders.iter().map(|(mid, _)| *mid).collect();
        let is_unfiled_in_snap = snap.message_flags.iter().any(|flag| {
            !filed_in_snap.contains(&flag.message_id) && flag.message_id.to_string() == message_id
        });
        if !is_unfiled_in_snap {
            continue;
        }
        match op {
            OutboxOp::SetThreadsDone { is_done: false, .. } if members.is_empty() => {
                let account_id: AccountId = parse_id(account_id)?;
                if collection_with_role_tx(tx, account_id, SystemRole::Archive)?.is_none()
                    && collection_with_role_tx(tx, account_id, SystemRole::AllMail)?.is_none()
                {
                    return Ok(true);
                }
            }
            OutboxOp::TrashThreads { .. } | OutboxOp::SetThreadsSpam { is_spam: true, .. } => {
                let is_draft: bool = tx
                    .query_row(
                        "SELECT is_draft FROM messages WHERE id = ?1",
                        [message_id],
                        |r| r.get(0),
                    )
                    .optional()?
                    .unwrap_or(false);
                if is_draft {
                    return Ok(true);
                }
            }
            _ => {}
        }
    }
    Ok(false)
}

pub(crate) fn apply_pending_thread_overlays_tx(
    tx: &Transaction<'_>,
    thread_id: ThreadId,
) -> StoreResult<()> {
    let tid = thread_id.to_string();
    let ops: Vec<(String, String, String)> = tx
        .prepare(
            "SELECT account_id, op_json, undo_snapshot_json FROM outbox_mutations
             WHERE ((target_entity_kind = 'thread' AND target_entity_id = ?1)
                    OR (target_entity_kind = 'collection' AND instr(op_json, ?1) > 0))
               AND status IN ('pending_hold', 'queued', 'in_flight', 'retry_backoff', 'paused')
             ORDER BY mutation_seq ASC",
        )?
        .query_map([&tid], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
        .collect::<Result<_, _>>()?;

    for (account_id, op_json, snap_json) in ops {
        let account_id: AccountId = parse_id(account_id)?;
        let op: OutboxOp = parse_json(&op_json)?;
        let thread_snapshot = match parse_json::<UndoSnapshot>(&snap_json) {
            Ok(UndoSnapshot::Thread(snap)) if snap.thread_id == thread_id => Some(snap),
            _ => None,
        };
        match op {
            OutboxOp::SetThreadsDone { is_done, .. } => {
                show_thread_done_tx(tx, account_id, thread_id, is_done, thread_snapshot.as_ref())?;
            }
            OutboxOp::TrashThreads { .. }
            | OutboxOp::UntrashThreads { .. }
            | OutboxOp::SetThreadsSpam { .. }
            | OutboxOp::MoveThreads { .. }
            | OutboxOp::DeleteThreadsForever { .. }
            | OutboxOp::EmptyCollection { .. } => {
                show_thread_refiled_tx(tx, account_id, thread_id, &op, thread_snapshot.as_ref())?;
            }
            OutboxOp::SetReadState {
                message_ids,
                is_unread,
            } => {
                let flag = i64::from(is_unread);
                for mid in message_ids {
                    tx.execute(
                        "UPDATE messages SET is_unread = ?2 WHERE id = ?1",
                        params![mid.to_string(), flag],
                    )?;
                }
                let unread_count: i64 = tx.query_row(
                    "SELECT COUNT(*) FROM messages WHERE thread_id = ?1 AND is_unread = 1 AND orphaned_at_ms IS NULL",
                    [&tid],
                    |r| r.get(0),
                )?;
                tx.execute(
                    "UPDATE threads SET unread_count = ?2 WHERE id = ?1",
                    params![tid, unread_count],
                )?;
            }
            OutboxOp::SetStarredState {
                message_ids,
                is_starred,
            } => {
                let flag = i64::from(is_starred);
                for mid in message_ids {
                    tx.execute(
                        "UPDATE messages SET is_starred = ?2 WHERE id = ?1",
                        params![mid.to_string(), flag],
                    )?;
                }
                let starred_any: i64 = tx.query_row(
                    "SELECT EXISTS(SELECT 1 FROM messages WHERE thread_id = ?1 AND is_starred = 1 AND orphaned_at_ms IS NULL)",
                    [&tid],
                    |r| r.get(0),
                )?;
                tx.execute(
                    "UPDATE threads SET is_starred = ?2 WHERE id = ?1",
                    params![tid, starred_any],
                )?;
            }
            OutboxOp::UpsertDraft { .. }
            | OutboxOp::DeleteDraft { .. }
            | OutboxOp::SendMessage { .. } => {}
        }
    }

    Ok(())
}

fn show_thread_done_tx(
    tx: &Transaction<'_>,
    account_id: AccountId,
    thread_id: ThreadId,
    is_done: bool,
    snapshot: Option<&ThreadUndoSnapshot>,
) -> StoreResult<()> {
    let scope = if is_done {
        MemberScope::Done
    } else {
        MemberScope::Reopen
    };
    let members = members_in_scope_for_overlay(tx, thread_id, snapshot, scope)?;
    if is_done {
        if !members.is_empty() {
            remove_memberships_tx(tx, &members)?;
            let archive_target = match collection_with_role_tx(tx, account_id, SystemRole::Archive)?
            {
                Some(id) => Some(id),
                None => collection_with_role_tx(tx, account_id, SystemRole::AllMail)?,
            };
            if let Some(archive_id) = archive_target {
                let archive_key = archive_id.to_string();
                for member in &members {
                    add_membership_tx(tx, &member.message_id, &archive_key)?;
                }
            }
        }
        recompute_thread_aggregates_tx(tx, thread_id)?;
    } else {
        let inbox = collection_with_role_tx(tx, account_id, SystemRole::Inbox)?;
        if let Some(inbox_id) = inbox {
            let inbox_key = inbox_id.to_string();
            if !members.is_empty() {
                for member in &members {
                    if member.role == Some(SystemRole::Archive) {
                        tx.execute(
                            "DELETE FROM message_collections WHERE message_id = ?1 AND collection_id = ?2",
                            [&member.message_id, &member.collection_id.to_string()],
                        )?;
                    }
                    add_membership_tx(tx, &member.message_id, &inbox_key)?;
                }
            } else if collection_with_role_tx(tx, account_id, SystemRole::Archive)?.is_none()
                && collection_with_role_tx(tx, account_id, SystemRole::AllMail)?.is_none()
            {
                let unfiled: Vec<String> = if let Some(snap) = snapshot {
                    let filed_in_snap: HashSet<MessageId> =
                        snap.folders.iter().map(|(mid, _)| *mid).collect();
                    let mut stmt = tx.prepare(
                        "SELECT 1 FROM messages m
                         WHERE m.id = ?1
                           AND m.is_draft = 0
                           AND m.orphaned_at_ms IS NULL
                           AND NOT EXISTS (
                               SELECT 1 FROM message_collections mc WHERE mc.message_id = m.id
                           )",
                    )?;
                    let mut ids = Vec::new();
                    for flag in &snap.message_flags {
                        if !filed_in_snap.contains(&flag.message_id) {
                            let id = flag.message_id.to_string();
                            if stmt.query_row([&id], |_| Ok(())).optional()?.is_some() {
                                ids.push(id);
                            }
                        }
                    }
                    ids
                } else {
                    tx.prepare(
                        "SELECT m.id FROM messages m
                         WHERE m.thread_id = ?1
                           AND m.is_draft = 0
                           AND m.orphaned_at_ms IS NULL
                           AND NOT EXISTS (
                               SELECT 1 FROM message_collections mc WHERE mc.message_id = m.id
                           )",
                    )?
                    .query_map([thread_id.to_string()], |r| r.get(0))?
                    .collect::<Result<Vec<_>, _>>()?
                };
                for message_id in unfiled {
                    add_membership_tx(tx, &message_id, &inbox_key)?;
                }
            }
        }
        recompute_thread_aggregates_tx(tx, thread_id)?;
        if inbox.is_none() {
            tx.execute(
                "UPDATE threads
                 SET in_inbox = 1, is_done_archived = 0, in_trash_only = 0, snoozed_until_ms = NULL
                 WHERE id = ?1",
                [thread_id.to_string()],
            )?;
        }
    }
    Ok(())
}

fn show_thread_refiled_tx(
    tx: &Transaction<'_>,
    account_id: AccountId,
    thread_id: ThreadId,
    op: &OutboxOp,
    snapshot: Option<&ThreadUndoSnapshot>,
) -> StoreResult<()> {
    let now = Utc::now();
    let target_role = match op {
        OutboxOp::TrashThreads { .. } => Some(SystemRole::Trash),
        OutboxOp::UntrashThreads {
            restore_to_inbox: false,
            ..
        } => Some(SystemRole::Archive),
        OutboxOp::UntrashThreads { .. } | OutboxOp::SetThreadsSpam { is_spam: false, .. } => {
            Some(SystemRole::Inbox)
        }
        OutboxOp::SetThreadsSpam { .. } => Some(SystemRole::Spam),
        _ => None,
    };
    let target = match (op, target_role) {
        (
            OutboxOp::MoveThreads {
                add_collections, ..
            },
            _,
        ) => add_collections.first().copied(),
        (_, Some(SystemRole::Archive)) => {
            match collection_with_role_tx(tx, account_id, SystemRole::Archive)? {
                Some(id) => Some(id),
                None => collection_with_role_tx(tx, account_id, SystemRole::AllMail)?,
            }
        }
        (_, Some(role)) => collection_with_role_tx(tx, account_id, role)?,
        _ => None,
    };
    let emptied;
    let scope = match op {
        OutboxOp::EmptyCollection { collection_id, .. } => {
            emptied = [*collection_id];
            MemberScope::Move {
                from: &emptied,
                to: &[],
            }
        }
        _ => match scope_of(op) {
            Some((_, scope)) => scope,
            None => return Ok(()),
        },
    };

    let members = members_in_scope_for_overlay(tx, thread_id, snapshot, scope)?;
    let is_restore_from_discard = matches!(
        op,
        OutboxOp::UntrashThreads { .. } | OutboxOp::SetThreadsSpam { is_spam: false, .. }
    );
    let mut moved_regular = false;
    if is_restore_from_discard {
        let mut draft_members = Vec::new();
        let mut sent_members = Vec::new();
        let mut regular_members = Vec::new();
        let restore_sent_to_sent = target_role == Some(SystemRole::Archive);
        for member in members {
            if member.is_draft {
                draft_members.push(member);
            } else if restore_sent_to_sent && member.is_sent {
                sent_members.push(member);
            } else {
                regular_members.push(member);
            }
        }
        if !regular_members.is_empty() {
            show_members_moved_tx(tx, &regular_members, target, now)?;
            moved_regular = true;
        }
        if !sent_members.is_empty() {
            let sent_target = collection_with_role_tx(tx, account_id, SystemRole::Sent)?;
            let effective_sent_target = sent_target.or(target);
            show_members_moved_tx(tx, &sent_members, effective_sent_target, now)?;
            if sent_target.is_none() {
                moved_regular = true;
            }
        }
        if !draft_members.is_empty() {
            match collection_with_role_tx(tx, account_id, SystemRole::Drafts)? {
                Some(drafts_target) => {
                    show_members_moved_tx(tx, &draft_members, Some(drafts_target), now)?;
                }
                None => remove_memberships_tx(tx, &draft_members)?,
            }
        }
    } else {
        show_members_moved_tx(tx, &members, target, now)?;
        moved_regular = !members.is_empty();
    }
    if matches!(
        op,
        OutboxOp::TrashThreads { .. } | OutboxOp::SetThreadsSpam { is_spam: true, .. }
    ) && let Some(target_id) = target
    {
        let target_key = target_id.to_string();
        if let Some(snap) = snapshot {
            let filed_in_snap: HashSet<MessageId> =
                snap.folders.iter().map(|(mid, _)| *mid).collect();
            let mut is_live_draft_stmt = tx.prepare(
                "SELECT 1 FROM messages WHERE id = ?1 AND is_draft = 1 AND orphaned_at_ms IS NULL",
            )?;
            let account_key = account_id.to_string();
            for flag in &snap.message_flags {
                if filed_in_snap.contains(&flag.message_id) {
                    continue;
                }
                let message_id = flag.message_id.to_string();
                if is_live_draft_stmt
                    .query_row([&message_id], |_| Ok(()))
                    .optional()?
                    .is_some()
                {
                    tx.execute(
                        "DELETE FROM message_collections
                         WHERE message_id = ?1
                           AND collection_id IN (
                               SELECT id FROM collections
                               WHERE account_id = ?2 AND system_role = 'drafts'
                           )",
                        params![&message_id, &account_key],
                    )?;
                    add_membership_tx(tx, &message_id, &target_key)?;
                    moved_regular = true;
                }
            }
        } else {
            let unfiled_drafts: Vec<String> = tx
                .prepare(
                    "SELECT m.id FROM messages m
                     WHERE m.thread_id = ?1
                       AND m.is_draft = 1
                       AND m.orphaned_at_ms IS NULL
                       AND NOT EXISTS (
                           SELECT 1 FROM message_collections mc WHERE mc.message_id = m.id
                       )",
                )?
                .query_map([thread_id.to_string()], |r| r.get(0))?
                .collect::<Result<Vec<_>, _>>()?;
            for message_id in unfiled_drafts {
                add_membership_tx(tx, &message_id, &target_key)?;
                moved_regular = true;
            }
        }
    } else if matches!(op, OutboxOp::DeleteThreadsForever { .. })
        && !moved_regular
        && let Some(snap) = snapshot
    {
        let filed_in_snap: HashSet<MessageId> = snap.folders.iter().map(|(mid, _)| *mid).collect();
        let mut is_draft_stmt =
            tx.prepare("SELECT 1 FROM messages WHERE id = ?1 AND is_draft = 1")?;
        let account_key = account_id.to_string();
        for flag in &snap.message_flags {
            if filed_in_snap.contains(&flag.message_id) {
                continue;
            }
            let message_id = flag.message_id.to_string();
            if is_draft_stmt
                .query_row([&message_id], |_| Ok(()))
                .optional()?
                .is_some()
            {
                tx.execute(
                    "DELETE FROM message_collections
                     WHERE message_id = ?1
                       AND collection_id IN (
                           SELECT id FROM collections
                           WHERE account_id = ?2 AND system_role = 'drafts'
                       )",
                    params![&message_id, &account_key],
                )?;
                let is_shown: bool = tx.query_row(
                    "SELECT EXISTS(SELECT 1 FROM message_collections WHERE message_id = ?1)",
                    [&message_id],
                    |r| r.get(0),
                )?;
                if !is_shown {
                    orphan_message_tx(tx, &message_id, now)?;
                }
            }
        }
    }
    recompute_thread_aggregates_tx(tx, thread_id)?;

    let is_folder_missing = target.is_none() && target_role.is_some();
    if is_folder_missing && moved_regular {
        let is_trash = target_role == Some(SystemRole::Trash);
        let is_archive = target_role == Some(SystemRole::Archive);
        tx.execute(
            "UPDATE threads
             SET in_inbox = 0, is_done_archived = ?3, in_trash_only = ?2
             WHERE id = ?1",
            params![
                thread_id.to_string(),
                i64::from(is_trash),
                i64::from(is_archive)
            ],
        )?;
    }
    Ok(())
}

/// The occurrence an answer goes on, or `None` for the whole event row. An occurrence with an
/// override has a row of its own.
fn answered_occurrence_ms(
    tx: &Transaction<'_>,
    event_id: &str,
    scope: RecurrenceScope,
) -> StoreResult<Option<i64>> {
    let RecurrenceScope::SingleOccurrence { recurrence_id_utc } = scope else {
        return Ok(None);
    };
    let occurrence_ms = dt_to_ms(recurrence_id_utc);
    let is_override: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM calendar_events WHERE id = ?1 AND recurrence_id_ms = ?2)",
        params![event_id, occurrence_ms],
        |r| r.get(0),
    )?;
    Ok((!is_override).then_some(occurrence_ms))
}

/// Shows an answer on an event row and the conversations that invite to it, or on one occurrence.
fn show_calendar_rsvp_tx(
    tx: &Transaction<'_>,
    (account_id, ical_uid): (AccountId, &str),
    event_id: &str,
    occurrence_ms: Option<i64>,
    rsvp: Option<RsvpStatus>,
) -> StoreResult<()> {
    let rsvp = rsvp.map(RsvpStatus::as_str);
    if let Some(occurrence_ms) = occurrence_ms {
        tx.execute(
            "UPDATE calendar_occurrences SET self_rsvp_status = ?2
             WHERE event_id = ?1 AND occurrence_start_ms = ?3",
            params![event_id, rsvp, occurrence_ms],
        )?;
        return Ok(());
    }
    tx.execute(
        "UPDATE calendar_events SET self_rsvp_status = ?2 WHERE id = ?1",
        params![event_id, rsvp],
    )?;
    tx.execute(
        "UPDATE calendar_occurrences SET self_rsvp_status = ?2 WHERE event_id = ?1",
        params![event_id, rsvp],
    )?;
    tx.execute(
        "UPDATE event_attendees SET partstat = COALESCE(?2, partstat)
         WHERE event_id = ?1 AND is_self = 1",
        params![event_id, rsvp],
    )?;
    tx.execute(
        "UPDATE threads SET invite_rsvp_status = ?2
         WHERE id IN (
             SELECT thread_id FROM invite_links
             WHERE account_id = ?3 AND ical_uid = ?4
               AND recurrence_id_ms IS IFNULL(
                   (SELECT recurrence_id_ms FROM calendar_events WHERE id = ?1),
                   recurrence_id_ms
               )
         )",
        params![event_id, rsvp, account_id.to_string(), ical_uid],
    )?;
    Ok(())
}

pub(crate) fn enqueue_calendar_rsvp_tx(
    tx: &Transaction<'_>,
    req: CalendarRsvpRequest,
    now: DateTime<Utc>,
) -> StoreResult<(MutationOutcome, Vec<DirtyEvent>)> {
    ensure_writable_tx(tx, req.calendar_id)?;
    let eid = req.event_id.to_string();
    let prev_self_rsvp: Option<String> = tx
        .query_row(
            "SELECT self_rsvp_status FROM calendar_events WHERE id = ?1",
            [&eid],
            |r| r.get(0),
        )
        .optional()?
        .ok_or_else(|| StoreError::NotFound {
            kind: "calendar_event",
            id: eid.clone(),
        })?;

    let prev_attendee_partstat: Option<String> = tx
        .query_row(
            "SELECT partstat FROM event_attendees WHERE event_id = ?1 AND is_self = 1 LIMIT 1",
            [&eid],
            |r| r.get(0),
        )
        .optional()?;

    let occurrence_start_ms = answered_occurrence_ms(tx, &eid, req.scope)?;
    let prev_occurrence_rsvp: Option<String> = match occurrence_start_ms {
        Some(occurrence_ms) => tx
            .query_row(
                "SELECT self_rsvp_status FROM calendar_occurrences
                 WHERE event_id = ?1 AND occurrence_start_ms = ?2 LIMIT 1",
                params![eid, occurrence_ms],
                |r| r.get(0),
            )
            .optional()?
            .flatten(),
        None => None,
    };
    show_calendar_rsvp_tx(
        tx,
        (req.account_id, &req.ical_uid),
        &eid,
        occurrence_start_ms,
        Some(req.response),
    )?;

    let snapshot = UndoSnapshot::CalendarRsvp(CalendarRsvpUndoSnapshot {
        event_id: req.event_id,
        ical_uid: req.ical_uid.clone(),
        prev_self_rsvp: prev_self_rsvp.map(parse_id).transpose()?,
        prev_attendee_partstat: prev_attendee_partstat.map(parse_id).transpose()?,
        occurrence_start_ms,
        prev_occurrence_rsvp: prev_occurrence_rsvp.map(parse_id).transpose()?,
    });

    let mutation_id = MutationId::new_v7();
    let mutation_seq = next_calendar_mutation_seq(tx)?;
    let op = CalendarOutboxOp::RespondToInvite {
        account_id: req.account_id,
        calendar_id: req.calendar_id,
        ical_uid: req.ical_uid,
        sequence: req.sequence,
        scope: req.scope,
        response: req.response,
        comment: req.comment,
        source_message_id: req.source_message_id,
    };

    tx.execute(
        "INSERT INTO calendar_outbox (
            id, account_id, idempotency_key, target_entity_kind, target_entity_id,
            mutation_seq, op_json, undo_snapshot_json, status, attempts,
            next_retry_at_ms, last_error, created_at_ms
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, 0, NULL, NULL, ?10)",
        params![
            mutation_id.to_string(),
            req.account_id.to_string(),
            Uuid::now_v7().to_string(),
            OutboxTargetKind::CalendarEvent.as_str(),
            eid,
            mutation_seq,
            serde_json::to_string(&op)?,
            serde_json::to_string(&snapshot)?,
            OutboxStatus::Queued.as_str(),
            dt_to_ms(now),
        ],
    )?;

    Ok((
        MutationOutcome {
            mutation_id,
            mutation_seq,
            coalesced: false,
            cancelled_opposite: false,
            affected_message_ids: Vec::new(),
        },
        vec![DirtyEvent::CalendarChanged {
            account_id: req.account_id,
            calendar_id: req.calendar_id,
        }],
    ))
}

pub(crate) fn apply_pending_calendar_overlays_tx(
    tx: &Transaction<'_>,
    event_id: EventId,
    ical_uid: &str,
) -> StoreResult<()> {
    let eid = event_id.to_string();
    let rows: Vec<(CalendarOutboxOp, UndoSnapshot)> = {
        let mut stmt = tx.prepare(
            "SELECT op_json, undo_snapshot_json FROM calendar_outbox
             WHERE target_entity_kind = 'calendar_event'
               AND (target_entity_id = ?1 OR target_entity_id = ?2)
               AND status IN ('queued', 'in_flight', 'retry_backoff', 'paused')
             ORDER BY mutation_seq ASC",
        )?;
        stmt.query_map(params![eid, ical_uid], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        })?
        .collect::<Result<Vec<_>, _>>()?
        .into_iter()
        .map(|(op_raw, snap_raw)| Ok((parse_json(&op_raw)?, parse_json(&snap_raw)?)))
        .collect::<StoreResult<Vec<_>>>()?
    };

    for (op, snap) in rows {
        if let UndoSnapshot::CalendarSeries(snapshot) = &snap {
            overlay_series_op_tx(tx, event_id, op, snapshot)?;
            continue;
        }
        match op {
            CalendarOutboxOp::RespondToInvite {
                account_id,
                ical_uid,
                scope,
                response,
                ..
            } => {
                let occurrence_ms = answered_occurrence_ms(tx, &eid, scope)?;
                let invitation = (account_id, ical_uid.as_str());
                show_calendar_rsvp_tx(tx, invitation, &eid, occurrence_ms, Some(response))?;
            }
            CalendarOutboxOp::DeleteEvent { .. } => {
                tx.execute(
                    "DELETE FROM calendar_occurrences WHERE event_id = ?1",
                    [&eid],
                )?;
            }
            CalendarOutboxOp::UpsertEvent { .. } => {
                if let UndoSnapshot::CalendarEvent(ev_snap) = snap
                    && let Some(pending_event) = ev_snap.pending_event
                    && calendar_exists_tx(tx, pending_event.calendar_id)?
                {
                    let item = crate::writer::IngestCalendarEvent {
                        event: pending_event,
                        attendees: ev_snap.pending_attendees,
                        occurrences: ev_snap.pending_occurrences,
                    };
                    let _ = upsert_event_and_children_tx(tx, &item)?;
                }
            }
        }
    }

    Ok(())
}

fn calendar_exists_tx(tx: &Transaction<'_>, calendar_id: CalendarId) -> StoreResult<bool> {
    let exists: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM calendars WHERE id = ?1)",
        [calendar_id.to_string()],
        |r| r.get(0),
    )?;
    Ok(exists)
}

pub(crate) fn purge_calendar_outbox_for_calendars_tx(
    tx: &Transaction<'_>,
    account_id: AccountId,
    deleted_calendar_ids: &HashSet<CalendarId>,
) -> StoreResult<usize> {
    if deleted_calendar_ids.is_empty() {
        return Ok(0);
    }

    let rows: Vec<(String, String)> = tx
        .prepare("SELECT id, op_json FROM calendar_outbox WHERE account_id = ?1")?
        .query_map([account_id.to_string()], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<Result<_, _>>()?;

    let mut removed = 0;
    for (row_id, op_json) in rows {
        let op: CalendarOutboxOp = parse_json(&op_json)?;
        let target_calendar_id = match op {
            CalendarOutboxOp::UpsertEvent { calendar_id, .. }
            | CalendarOutboxOp::DeleteEvent { calendar_id, .. }
            | CalendarOutboxOp::RespondToInvite { calendar_id, .. } => calendar_id,
        };
        if deleted_calendar_ids.contains(&target_calendar_id) {
            tx.execute("DELETE FROM calendar_outbox WHERE id = ?1", [&row_id])?;
            removed += 1;
        }
    }

    Ok(removed)
}

pub(crate) fn rollback_calendar_mutation_tx(
    tx: &Transaction<'_>,
    mutation_id: MutationId,
    reason: String,
) -> StoreResult<Vec<DirtyEvent>> {
    let mid = mutation_id.to_string();
    let row: Option<(String, String, String)> = tx
        .query_row(
            "SELECT account_id, op_json, undo_snapshot_json FROM calendar_outbox WHERE id = ?1",
            [&mid],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;

    let Some((aid_str, op_json, snapshot_json)) = row else {
        return Err(StoreError::NotFound {
            kind: "calendar_outbox",
            id: mid,
        });
    };

    let account_id: AccountId = parse_id(aid_str)?;
    let snapshot: UndoSnapshot = parse_json(&snapshot_json)?;

    tx.execute(
        "UPDATE calendar_outbox SET status = 'failed_permanent', last_error = ?2 WHERE id = ?1",
        params![mid, reason],
    )?;

    let mut dirty = vec![DirtyEvent::MutationRolledBack {
        account_id,
        mutation_id,
        reason,
    }];

    match snapshot {
        UndoSnapshot::CalendarRsvp(snap) => {
            let eid = snap.event_id.to_string();
            let previous = match snap.occurrence_start_ms {
                Some(_) => snap.prev_occurrence_rsvp,
                None => snap.prev_self_rsvp,
            };
            show_calendar_rsvp_tx(
                tx,
                (account_id, &snap.ical_uid),
                &eid,
                snap.occurrence_start_ms,
                previous,
            )?;
            if let (None, Some(partstat)) = (snap.occurrence_start_ms, snap.prev_attendee_partstat)
            {
                tx.execute(
                    "UPDATE event_attendees SET partstat = ?2 WHERE event_id = ?1 AND is_self = 1",
                    params![eid, partstat.as_str()],
                )?;
            }

            if let Some(cal_id_str) = tx
                .query_row(
                    "SELECT calendar_id FROM calendar_events WHERE id = ?1",
                    [&eid],
                    |r| r.get::<_, String>(0),
                )
                .optional()?
            {
                dirty.push(DirtyEvent::CalendarChanged {
                    account_id,
                    calendar_id: parse_id(cal_id_str)?,
                });
                apply_pending_calendar_overlays_tx(tx, snap.event_id, &snap.ical_uid)?;
            }
        }
        UndoSnapshot::CalendarEvent(snap) => {
            let eid = snap.event_id.to_string();
            if snap.created_new {
                tx.execute("DELETE FROM calendar_events WHERE id = ?1", [&eid])?;
            } else if let Some(prior_event) = snap.prior_event
                && calendar_exists_tx(tx, prior_event.calendar_id)?
            {
                let uid = prior_event.ical_uid.clone();
                let item = crate::writer::IngestCalendarEvent {
                    event: prior_event,
                    attendees: snap.prior_attendees,
                    occurrences: snap.prior_occurrences,
                };
                let restored_id = upsert_event_and_children_tx(tx, &item)?;
                apply_pending_calendar_overlays_tx(tx, restored_id, &uid)?;
            }
            dirty.push(DirtyEvent::CalendarChanged {
                account_id,
                calendar_id: snap.calendar_id,
            });
        }
        UndoSnapshot::CalendarSeries(snapshot) => {
            if calendar_exists_tx(tx, snapshot.calendar_id)? {
                rollback_series_op_tx(tx, account_id, parse_json(&op_json)?, &snapshot)?;
            }
            dirty.push(DirtyEvent::CalendarChanged {
                account_id,
                calendar_id: snapshot.calendar_id,
            });
        }
        UndoSnapshot::Thread(_)
        | UndoSnapshot::SendHold(_)
        | UndoSnapshot::DraftThread { .. }
        | UndoSnapshot::None => {}
    }

    Ok(dirty)
}

pub(crate) fn claim_next_mail_mutation_tx(
    tx: &Transaction<'_>,
    account_id: AccountId,
    now: DateTime<Utc>,
) -> StoreResult<Option<OutboxMutation>> {
    let aid = account_id.to_string();
    let now_ms = dt_to_ms(now);

    let next_id: Option<String> = tx
        .query_row(
            "SELECT id FROM outbox_mutations
             WHERE account_id = ?1
               AND (
                   status IN ('queued', 'paused')
                   OR (status = 'retry_backoff'
                       AND (next_retry_at_ms IS NULL OR next_retry_at_ms <= ?2))
               )
             ORDER BY mutation_seq ASC
             LIMIT 1",
            params![aid, now_ms],
            |r| r.get(0),
        )
        .optional()?;

    let Some(id_str) = next_id else {
        return Ok(None);
    };

    tx.execute(
        "UPDATE outbox_mutations SET status = 'in_flight', attempts = attempts + 1 WHERE id = ?1",
        [&id_str],
    )?;

    let mutation = tx.query_row(
        "SELECT id, account_id, idempotency_key, target_entity_kind, target_entity_id,
                mutation_seq, op_json, status, not_before_ms, attempts, next_retry_at_ms,
                last_error, created_at_ms
         FROM outbox_mutations WHERE id = ?1",
        [&id_str],
        |r| Ok(row_to_outbox_mutation(r)),
    )??;

    Ok(Some(mutation))
}

pub(crate) fn claim_next_calendar_mutation_tx(
    tx: &Transaction<'_>,
    account_id: AccountId,
    now: DateTime<Utc>,
) -> StoreResult<Option<CalendarOutboxMutation>> {
    let aid = account_id.to_string();
    let now_ms = dt_to_ms(now);

    let next_id: Option<String> = tx
        .query_row(
            "SELECT id FROM calendar_outbox
             WHERE account_id = ?1
               AND (
                   status IN ('queued', 'paused')
                   OR (status = 'retry_backoff'
                       AND (next_retry_at_ms IS NULL OR next_retry_at_ms <= ?2))
               )
             ORDER BY mutation_seq ASC
             LIMIT 1",
            params![aid, now_ms],
            |r| r.get(0),
        )
        .optional()?;

    let Some(id_str) = next_id else {
        return Ok(None);
    };

    tx.execute(
        "UPDATE calendar_outbox SET status = 'in_flight', attempts = attempts + 1 WHERE id = ?1",
        [&id_str],
    )?;

    let mutation = tx.query_row(
        "SELECT id, account_id, idempotency_key, target_entity_kind, target_entity_id,
                mutation_seq, op_json, status, attempts, next_retry_at_ms,
                last_error, created_at_ms
         FROM calendar_outbox WHERE id = ?1",
        [&id_str],
        |r| Ok(row_to_calendar_outbox_mutation(r)),
    )??;

    Ok(Some(mutation))
}

pub(crate) struct CompletedMutation {
    pub threads: Vec<ThreadId>,
    pub deleted: Vec<DeletedMessage>,
}

pub(crate) fn complete_mail_mutation_tx(
    tx: &Transaction<'_>,
    mutation_id: MutationId,
    receipt: &MutationReceipt,
) -> StoreResult<(CompletedMutation, Vec<DirtyEvent>)> {
    let mid = mutation_id.to_string();
    let row: Option<(String, String)> = tx
        .query_row(
            "SELECT account_id, op_json FROM outbox_mutations WHERE id = ?1",
            [&mid],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    let Some((account_key, op_json)) = row else {
        let nothing = CompletedMutation {
            threads: Vec::new(),
            deleted: Vec::new(),
        };
        return Ok((nothing, Vec::new()));
    };
    let account_id: AccountId = parse_id(account_key)?;
    let op: OutboxOp = parse_json(&op_json)?;
    let now = Utc::now();
    let mut dirty = Vec::new();

    let mut threads: BTreeSet<ThreadId> = scope_of(&op)
        .map_or(Vec::new(), |(ids, _)| ids.to_vec())
        .into_iter()
        .collect();

    for remote in &receipt.created_collections {
        upsert_collection_tx(tx, &new_collection(account_id, remote.clone()))?;
        dirty.push(DirtyEvent::CollectionsChanged { account_id });
    }
    for folder_move in &receipt.moves {
        threads.extend(follow_folder_move_tx(tx, account_id, folder_move, now)?);
    }
    let hard_delete_receipt_ids = matches!(
        op,
        OutboxOp::DeleteThreadsForever { .. }
            | OutboxOp::EmptyCollection { .. }
            | OutboxOp::DeleteDraft { .. }
    );
    let deleted = delete_expunged_tx(
        tx,
        account_id,
        receipt,
        hard_delete_receipt_ids,
        now,
        &mut threads,
    )?;

    match &op {
        OutboxOp::EmptyCollection { thread_ids, .. } => threads.extend(thread_ids),
        OutboxOp::SetReadState {
            message_ids,
            is_unread,
        } => {
            for message_id in message_ids {
                commit_flag_tx(tx, account_id, *message_id, "UNREAD", *is_unread)?;
                threads.extend(thread_of_message_tx(tx, &message_id.to_string())?);
            }
        }
        OutboxOp::SetStarredState {
            message_ids,
            is_starred,
        } => {
            for message_id in message_ids {
                commit_flag_tx(tx, account_id, *message_id, "STARRED", *is_starred)?;
                threads.extend(thread_of_message_tx(tx, &message_id.to_string())?);
            }
        }
        OutboxOp::UpsertDraft {
            draft_message_id, ..
        } => {
            threads.extend(commit_draft_upload_tx(
                tx,
                account_id,
                mutation_id,
                *draft_message_id,
                receipt,
                now,
            )?);
        }
        OutboxOp::SendMessage {
            optimistic_message_id,
            ..
        } => threads.extend(commit_send_tx(
            tx,
            account_id,
            *optimistic_message_id,
            receipt,
        )?),
        OutboxOp::SetThreadsDone { .. }
        | OutboxOp::TrashThreads { .. }
        | OutboxOp::UntrashThreads { .. }
        | OutboxOp::SetThreadsSpam { .. }
        | OutboxOp::MoveThreads { .. }
        | OutboxOp::DeleteThreadsForever { .. }
        | OutboxOp::DeleteDraft { .. } => {}
    }

    tx.execute("DELETE FROM outbox_mutations WHERE id = ?1", [&mid])?;
    for thread_id in &threads {
        refresh_thread_tx(tx, *thread_id)?;
    }

    let threads: Vec<ThreadId> = threads.into_iter().collect();
    if !threads.is_empty() {
        dirty.push(DirtyEvent::ThreadsChanged {
            account_id,
            thread_ids: threads.clone(),
        });
    }
    Ok((CompletedMutation { threads, deleted }, dirty))
}

/// Drops the copies the server deleted for good, and the messages that had no other copy.
fn delete_expunged_tx(
    tx: &Transaction<'_>,
    account_id: AccountId,
    receipt: &MutationReceipt,
    hard_delete_receipt_ids: bool,
    now: DateTime<Utc>,
    threads: &mut BTreeSet<ThreadId>,
) -> StoreResult<Vec<DeletedMessage>> {
    let mut deleted = Vec::new();
    for folder in &receipt.expunged {
        let collection_id: Option<String> = tx
            .query_row(
                "SELECT id FROM collections WHERE account_id = ?1 AND remote_id = ?2",
                [&account_id.to_string(), &folder.collection_remote_id],
                |r| r.get(0),
            )
            .optional()?;
        let Some(collection_id) = collection_id else {
            continue;
        };
        for uid in &folder.uids {
            let Some(message_id) = remove_copy_tx(tx, &collection_id, *uid)? else {
                continue;
            };
            threads.extend(thread_of_message_tx(tx, &message_id)?);
            if !has_copies_tx(tx, &message_id)? {
                deleted.extend(delete_message_tx(tx, &message_id)?);
            }
        }
    }
    for remote_id in &receipt.deleted_remote_ids {
        let row: Option<(String, String)> = tx
            .query_row(
                "SELECT id, thread_id FROM messages WHERE account_id = ?1 AND remote_id = ?2",
                [&account_id.to_string(), remote_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        let Some((message_id, thread_id_str)) = row else {
            continue;
        };
        let thread_id: ThreadId = parse_id(thread_id_str)?;
        let parsed_message_id: MessageId = parse_id(message_id.clone())?;
        threads.insert(thread_id);
        strip_message_from_pending_snapshots_tx(tx, thread_id, parsed_message_id)?;
        if hard_delete_receipt_ids {
            deleted.extend(delete_message_tx(tx, &message_id)?);
        } else {
            orphan_message_tx(tx, &message_id, now)?;
        }
    }
    Ok(deleted)
}

/// Records a read or star change the server confirmed, on every copy, or as a label where the
/// server has a folder named `label`.
fn commit_flag_tx(
    tx: &Transaction<'_>,
    account_id: AccountId,
    message_id: MessageId,
    label: &str,
    is_set: bool,
) -> StoreResult<()> {
    let message_id = message_id.to_string();
    let column = if label == "UNREAD" {
        "is_unread"
    } else {
        "is_starred"
    };
    tx.execute(
        &format!("UPDATE message_copies SET {column} = ?2 WHERE message_id = ?1"),
        params![message_id, i64::from(is_set)],
    )?;
    let label_id: Option<String> = tx
        .query_row(
            "SELECT id FROM collections WHERE account_id = ?1 AND UPPER(remote_id) = ?2 LIMIT 1",
            [&account_id.to_string(), label],
            |r| r.get(0),
        )
        .optional()?;
    let Some(label_id) = label_id else {
        return Ok(());
    };
    if is_set {
        let is_live: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM messages WHERE id = ?1 AND orphaned_at_ms IS NULL)",
            [&message_id],
            |r| r.get(0),
        )?;
        if is_live {
            return add_membership_tx(tx, &message_id, &label_id);
        }
        return Ok(());
    }
    tx.execute(
        "DELETE FROM message_collections WHERE message_id = ?1 AND collection_id = ?2",
        [message_id, label_id],
    )?;
    Ok(())
}

fn commit_draft_upload_tx(
    tx: &Transaction<'_>,
    account_id: AccountId,
    mutation_id: MutationId,
    draft_message_id: MessageId,
    receipt: &MutationReceipt,
    now: DateTime<Utc>,
) -> StoreResult<Option<ThreadId>> {
    let message_id = draft_message_id.to_string();
    let uploaded_id = match &receipt.appended {
        Some(copy) => Some(pigeon_core::model::imap_copy_id(
            &copy.collection_remote_id,
            copy.uid,
        )),
        None => receipt.remote_id.clone(),
    };
    if let Some(uploaded_id) = &uploaded_id {
        point_draft_ops_at_tx(
            tx,
            account_id,
            mutation_id,
            draft_message_id,
            uploaded_id,
            now,
        )?;
    }

    let Some(thread_id) = thread_of_message_tx(tx, &message_id)? else {
        return Ok(None);
    };
    if let Some(copy) = &receipt.appended {
        tx.execute(
            "DELETE FROM message_copies WHERE message_id = ?1",
            [&message_id],
        )?;
        bind_appended_copy_tx(tx, account_id, &message_id, copy, now)?;
    } else if let Some(remote_id) = &receipt.remote_id {
        tx.execute(
            "UPDATE messages SET remote_id = ?2 WHERE id = ?1",
            [&message_id, remote_id],
        )?;
    }
    adopt_remote_thread_tx(tx, thread_id, receipt)?;
    Ok(Some(thread_id))
}

/// Points the changes that wait behind an upload at the copy it made. A draft deleted here while
/// it was uploading is deleted there too.
fn point_draft_ops_at_tx(
    tx: &Transaction<'_>,
    account_id: AccountId,
    uploaded_by: MutationId,
    draft_message_id: MessageId,
    uploaded_id: &str,
    now: DateTime<Utc>,
) -> StoreResult<()> {
    let message_id = draft_message_id.to_string();
    let waiting: Vec<(String, String)> = tx
        .prepare(
            "SELECT id, op_json FROM outbox_mutations
             WHERE id != ?1 AND target_entity_kind = 'draft' AND target_entity_id = ?2
               AND status != 'failed_permanent'",
        )?
        .query_map([&uploaded_by.to_string(), &message_id], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })?
        .collect::<Result<_, _>>()?;
    let mut is_deletion_waiting = false;
    for (id, op_json) in waiting {
        let mut op: OutboxOp = parse_json(&op_json)?;
        is_deletion_waiting |= matches!(op, OutboxOp::DeleteDraft { .. });
        if let OutboxOp::UpsertDraft {
            remote_draft_id, ..
        }
        | OutboxOp::DeleteDraft {
            remote_draft_id, ..
        } = &mut op
        {
            *remote_draft_id = Some(uploaded_id.to_string());
            tx.execute(
                "UPDATE outbox_mutations SET op_json = ?2 WHERE id = ?1",
                params![id, serde_json::to_string(&op)?],
            )?;
        }
    }

    if is_deletion_waiting || thread_of_message_tx(tx, &message_id)?.is_some() {
        return Ok(());
    }
    let mutation_seq = next_mail_mutation_seq(tx)?;
    insert_mail_outbox_row(
        tx,
        MutationId::new_v7(),
        account_id,
        OutboxTargetKind::Draft,
        &message_id,
        mutation_seq,
        &OutboxOp::DeleteDraft {
            draft_message_id,
            remote_draft_id: Some(uploaded_id.to_string()),
        },
        &UndoSnapshot::None,
        OutboxStatus::Queued,
        None,
        now,
    )
}

fn bind_appended_copy_tx(
    tx: &Transaction<'_>,
    account_id: AccountId,
    message_id: &str,
    copy: &AppendedCopy,
    now: DateTime<Utc>,
) -> StoreResult<()> {
    let collection_id: Option<String> = tx
        .query_row(
            "SELECT id FROM collections WHERE account_id = ?1 AND remote_id = ?2",
            [&account_id.to_string(), &copy.collection_remote_id],
            |r| r.get(0),
        )
        .optional()?;
    let Some(collection_id) = collection_id else {
        return Ok(());
    };
    if let Some(uid_validity) = copy.uid_validity {
        for thread_id in adopt_uid_validity_tx(tx, &collection_id, uid_validity, now)? {
            refresh_thread_tx(tx, thread_id)?;
        }
    }
    let flags = tx.query_row(
        "SELECT is_unread, is_starred FROM messages WHERE id = ?1",
        [message_id],
        |r| {
            Ok(CopyFlags {
                is_unread: r.get(0)?,
                is_starred: r.get(1)?,
            })
        },
    )?;
    bind_copy_tx(tx, message_id, &collection_id, copy.uid, flags)
}

fn adopt_remote_thread_tx(
    tx: &Transaction<'_>,
    thread_id: ThreadId,
    receipt: &MutationReceipt,
) -> StoreResult<()> {
    if let Some(remote_thread_id) = &receipt.remote_thread_id {
        tx.execute(
            "UPDATE threads SET remote_thread_id = COALESCE(remote_thread_id, ?2) WHERE id = ?1",
            [&thread_id.to_string(), remote_thread_id],
        )?;
    }
    Ok(())
}

fn commit_send_tx(
    tx: &Transaction<'_>,
    account_id: AccountId,
    optimistic_message_id: MessageId,
    receipt: &MutationReceipt,
) -> StoreResult<Option<ThreadId>> {
    let message_id = optimistic_message_id.to_string();
    let row: Option<(String, String, i64)> = tx
        .query_row(
            "SELECT to_addrs_json, cc_addrs_json, sent_at_ms FROM messages WHERE id = ?1",
            [&message_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;
    let (Some((to_json, cc_json, sent_at_ms)), Some(thread_id)) =
        (row, thread_of_message_tx(tx, &message_id)?)
    else {
        return Ok(None);
    };
    tx.execute(
        "UPDATE messages SET is_optimistic_send = 0 WHERE id = ?1",
        [&message_id],
    )?;
    adopt_remote_thread_tx(tx, thread_id, receipt)?;

    if let Some(copy) = &receipt.appended {
        bind_appended_copy_tx(tx, account_id, &message_id, copy, Utc::now())?;
    } else {
        if let Some(remote_id) = &receipt.remote_id {
            tx.execute(
                "UPDATE messages SET remote_id = ?2 WHERE id = ?1",
                [&message_id, remote_id],
            )?;
        }
        if let Some(sent) = collection_with_role_tx(tx, account_id, SystemRole::Sent)? {
            add_membership_tx(tx, &message_id, &sent.to_string())?;
        }
    }

    let to: Vec<EmailAddress> = parse_json(&to_json).unwrap_or_default();
    let cc: Vec<EmailAddress> = parse_json(&cc_json).unwrap_or_default();
    for address in to.into_iter().chain(cc) {
        record_contact_interaction_tx(
            tx,
            &address.email,
            address.name.as_deref().unwrap_or_default(),
            true,
            sent_at_ms,
        )?;
    }
    Ok(Some(thread_id))
}

pub(crate) fn coalesce_pending_mail_outbox_tx(
    tx: &Transaction<'_>,
    account_id: AccountId,
) -> StoreResult<usize> {
    let rows: Vec<(String, String, String, String)> = {
        let mut stmt = tx.prepare(
            "SELECT id, target_entity_id, op_json, undo_snapshot_json
             FROM outbox_mutations
             WHERE account_id = ?1 AND status = 'queued' AND target_entity_kind = 'thread'
             ORDER BY mutation_seq ASC",
        )?;
        stmt.query_map([account_id.to_string()], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
        })?
        .collect::<Result<Vec<_>, _>>()?
    };

    let mut latest_done_by_target: BTreeMap<String, (String, Option<bool>, String)> =
        BTreeMap::new();
    let mut drop_ids: Vec<String> = Vec::new();
    let mut merged_snapshot_by_target: BTreeMap<String, String> = BTreeMap::new();

    for (id, target_id, op_json, snap_json) in rows {
        let op: OutboxOp = parse_json(&op_json)?;
        if let OutboxOp::SetThreadsDone { is_done, .. } = op {
            let next_direction = match latest_done_by_target.get(&target_id) {
                Some((_, prev_dir, _)) if *prev_dir == Some(is_done) => Some(is_done),
                Some(_) => None,
                None => Some(is_done),
            };
            if let Some((prev_id, prev_dir, prev_snap)) = latest_done_by_target
                .insert(target_id.clone(), (id, next_direction, snap_json.clone()))
            {
                let same_scope = (prev_dir == Some(is_done)).then_some(if is_done {
                    MemberScope::Done
                } else {
                    MemberScope::Reopen
                });
                let entry = merged_snapshot_by_target
                    .entry(target_id)
                    .or_insert(prev_snap);
                if let (Ok(UndoSnapshot::Thread(mut base)), Ok(UndoSnapshot::Thread(newer))) = (
                    parse_json::<UndoSnapshot>(entry),
                    parse_json::<UndoSnapshot>(&snap_json),
                ) && merge_thread_undo_snapshot(tx, &mut base, newer, same_scope)?
                {
                    *entry = serde_json::to_string(&UndoSnapshot::Thread(base))?;
                }
                drop_ids.push(prev_id);
            }
        }
    }

    for (target_id, merged_snap) in merged_snapshot_by_target {
        if let Some((keep_id, _, _)) = latest_done_by_target.get(&target_id) {
            tx.execute(
                "UPDATE outbox_mutations SET undo_snapshot_json = ?2 WHERE id = ?1",
                params![keep_id, merged_snap],
            )?;
        }
    }

    let removed = drop_ids.len();
    for id in drop_ids {
        tx.execute("DELETE FROM outbox_mutations WHERE id = ?1", [id])?;
    }
    Ok(removed)
}

fn thread_server_done_matches_tx(
    tx: &Transaction<'_>,
    thread_id: &str,
    requested_done: bool,
) -> StoreResult<bool> {
    let has_inbox: bool = tx.query_row(
        "SELECT EXISTS(
                SELECT 1
                FROM messages m
                JOIN message_collections mc ON mc.message_id = m.id
                JOIN collections c ON c.id = mc.collection_id
                WHERE m.thread_id = ?1
                  AND m.orphaned_at_ms IS NULL
                  AND m.is_draft = 0
                  AND c.system_role = 'inbox'
            )",
        [thread_id],
        |r| r.get::<_, i64>(0),
    )? != 0;
    let has_trash: bool = tx.query_row(
        "SELECT EXISTS(
                SELECT 1
                FROM messages m
                JOIN message_collections mc ON mc.message_id = m.id
                JOIN collections c ON c.id = mc.collection_id
                WHERE m.thread_id = ?1
                  AND m.orphaned_at_ms IS NULL
                  AND m.is_draft = 0
                  AND c.system_role = 'trash'
            )",
        [thread_id],
        |r| r.get::<_, i64>(0),
    )? != 0;

    if has_trash {
        return Ok(false);
    }
    Ok(if requested_done {
        !has_inbox
    } else {
        has_inbox
    })
}

fn thread_server_label_flag_matches_tx(
    tx: &Transaction<'_>,
    account_id: AccountId,
    thread_id: &str,
    label_upper: &str,
    requested: bool,
) -> StoreResult<bool> {
    let column = if label_upper == "UNREAD" {
        "is_unread"
    } else {
        "is_starred"
    };
    let differs_from_copies: bool = tx.query_row(
        &format!(
            "SELECT EXISTS(
                SELECT 1 FROM message_copies copy
                JOIN messages m ON m.id = copy.message_id
                WHERE m.thread_id = ?1 AND copy.{column} != ?2
             )"
        ),
        params![thread_id, i64::from(requested)],
        |r| r.get(0),
    )?;
    if differs_from_copies {
        return Ok(false);
    }

    let has_label_col: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM collections WHERE account_id = ?1 AND UPPER(remote_id) = ?2)",
        params![account_id.to_string(), label_upper],
        |r| r.get::<_, i64>(0),
    )? != 0;
    if !has_label_col {
        return Ok(true);
    }

    let server_has_label: bool = tx.query_row(
        "SELECT EXISTS(
                SELECT 1
                FROM messages m
                JOIN message_collections mc ON mc.message_id = m.id
                JOIN collections c ON c.id = mc.collection_id
                WHERE m.thread_id = ?1
                  AND m.orphaned_at_ms IS NULL
                  AND UPPER(c.remote_id) = ?2
            )",
        params![thread_id, label_upper],
        |r| r.get::<_, i64>(0),
    )? != 0;
    Ok(server_has_label == requested)
}

fn find_latest_queued_thread_op(
    tx: &Transaction<'_>,
    thread_id: &str,
) -> StoreResult<Option<(MutationId, i64, OutboxOp, String)>> {
    let row: Option<(String, i64, String, String)> = tx
        .query_row(
            "SELECT id, mutation_seq, op_json, undo_snapshot_json FROM outbox_mutations
             WHERE target_entity_kind = 'thread'
               AND target_entity_id = ?1
               AND status = 'queued'
             ORDER BY mutation_seq DESC
             LIMIT 1",
            [thread_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .optional()?;

    let Some((id_str, seq, op_json, undo_snapshot_json)) = row else {
        return Ok(None);
    };
    Ok(Some((
        parse_id(id_str)?,
        seq,
        parse_json(&op_json)?,
        undo_snapshot_json,
    )))
}

#[allow(clippy::too_many_arguments)]
fn insert_mail_outbox_row(
    tx: &Transaction<'_>,
    mutation_id: MutationId,
    account_id: AccountId,
    target_kind: OutboxTargetKind,
    target_id: &str,
    mutation_seq: i64,
    op: &OutboxOp,
    undo_snapshot: &UndoSnapshot,
    status: OutboxStatus,
    not_before_ms: Option<i64>,
    now: DateTime<Utc>,
) -> StoreResult<()> {
    tx.execute(
        "INSERT INTO outbox_mutations (
            id, account_id, idempotency_key, target_entity_kind, target_entity_id,
            mutation_seq, op_json, undo_snapshot_json, status, not_before_ms,
            attempts, next_retry_at_ms, last_error, created_at_ms
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, 0, NULL, NULL, ?11)",
        params![
            mutation_id.to_string(),
            account_id.to_string(),
            Uuid::now_v7().to_string(),
            target_kind.as_str(),
            target_id,
            mutation_seq,
            serde_json::to_string(op)?,
            serde_json::to_string(undo_snapshot)?,
            status.as_str(),
            not_before_ms,
            dt_to_ms(now),
        ],
    )?;
    Ok(())
}
