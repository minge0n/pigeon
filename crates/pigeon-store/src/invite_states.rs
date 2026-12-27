use std::collections::BTreeSet;

use chrono::{DateTime, Utc};
use pigeon_core::ical::should_apply_itip_update;
use pigeon_core::model::{
    AccountId, DirtyEvent, InviteLink, ItipMethod, MessageId, RsvpStatus, ThreadId,
};
use rusqlite::{Connection, OptionalExtension, Row, Transaction, params};
use serde::{Deserialize, Serialize};

use crate::codec::{dt_to_ms, parse_id, row_to_invite_link};
use crate::error::StoreResult;
use crate::outbox::{MutationOutcome, SendHoldRequest, enqueue_send_with_hold_and_draft_tx};
use crate::writer::PimStore;

/// Names an emailed invitation: a whole event, or one occurrence of it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InviteKey {
    pub account_id: AccountId,
    pub ical_uid: String,
    pub recurrence_id_utc: Option<DateTime<Utc>>,
}

impl InviteKey {
    pub fn of(link: &InviteLink) -> Self {
        Self {
            account_id: link.account_id,
            ical_uid: link.ical_uid.clone(),
            recurrence_id_utc: link.recurrence_id_utc,
        }
    }

    fn recurrence_id_ms(&self) -> Option<i64> {
        self.recurrence_id_utc.map(dt_to_ms)
    }
}

/// What a `REQUEST` or `CANCEL` from the organizer says about an invitation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InviteRevision {
    pub key: InviteKey,
    pub sequence: i32,
    pub dtstamp_utc: Option<DateTime<Utc>>,
    pub is_cancelled: bool,
}

/// What the app knows about an invitation, whether or not a calendar holds the event.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct InviteStatus {
    pub rsvp: Option<RsvpStatus>,
    /// When the last reply was mailed. `None` when there was none for the current revision.
    pub replied_at: Option<DateTime<Utc>>,
    pub is_cancelled: bool,
}

/// An answer that is mailed to the organizer, without a calendar to put it in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MailedAnswer {
    pub key: InviteKey,
    pub sequence: i32,
    pub response: RsvpStatus,
    /// The `DTSTAMP` of the reply.
    pub replied_at: DateTime<Utc>,
}

/// Takes an answer back when its reply could not be sent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MailedAnswerUndo {
    key: InviteKey,
    replied_at_ms: i64,
    prev_rsvp: RsvpStatus,
    prev_replied_at_ms: Option<i64>,
}

struct StateRow {
    sequence: i32,
    dtstamp_utc: Option<DateTime<Utc>>,
    is_cancelled: bool,
    rsvp: RsvpStatus,
    replied_at_ms: Option<i64>,
}

fn row_to_state(row: &Row<'_>) -> StoreResult<StateRow> {
    let dtstamp_ms: Option<i64> = row.get(1)?;
    Ok(StateRow {
        sequence: row.get(0)?,
        dtstamp_utc: dtstamp_ms.and_then(DateTime::from_timestamp_millis),
        is_cancelled: row.get(2)?,
        rsvp: parse_id(row.get(3)?)?,
        replied_at_ms: row.get(4)?,
    })
}

fn read_state(conn: &Connection, key: &InviteKey) -> StoreResult<Option<StateRow>> {
    conn.query_row(
        "SELECT sequence, organizer_dtstamp_ms, is_cancelled, rsvp_status, replied_at_ms
         FROM invite_states
         WHERE account_id = ?1 AND ical_uid = ?2 AND recurrence_id_ms IS ?3",
        params![
            key.account_id.to_string(),
            key.ical_uid,
            key.recurrence_id_ms()
        ],
        |r| Ok(row_to_state(r)),
    )
    .optional()?
    .transpose()
}

fn write_state_tx(tx: &Transaction<'_>, key: &InviteKey, state: &StateRow) -> StoreResult<()> {
    tx.execute(
        "DELETE FROM invite_states
         WHERE account_id = ?1 AND ical_uid = ?2 AND recurrence_id_ms IS ?3",
        params![
            key.account_id.to_string(),
            key.ical_uid,
            key.recurrence_id_ms()
        ],
    )?;
    tx.execute(
        "INSERT INTO invite_states (
            account_id, ical_uid, recurrence_id_ms, sequence, organizer_dtstamp_ms,
            is_cancelled, rsvp_status, replied_at_ms
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        params![
            key.account_id.to_string(),
            key.ical_uid,
            key.recurrence_id_ms(),
            state.sequence,
            state.dtstamp_utc.map(dt_to_ms),
            state.is_cancelled,
            state.rsvp.as_str(),
            state.replied_at_ms,
        ],
    )?;
    Ok(())
}

/// The answer to show for an invitation. A calendar the user can edit has the last word. After
/// it comes the reply that was mailed, and then what a read-only calendar says.
pub(crate) fn known_rsvp(
    conn: &Connection,
    account_id: &str,
    ical_uid: &str,
    recurrence_id_ms: Option<i64>,
) -> StoreResult<Option<String>> {
    let rsvp = conn
        .prepare_cached(
            "SELECT rsvp FROM (
                SELECT e.self_rsvp_status AS rsvp, e.recurrence_id_ms,
                       CASE WHEN c.is_writable = 1 THEN 0 ELSE 2 END AS rank
                FROM calendar_events e
                JOIN calendars c ON c.id = e.calendar_id
                WHERE e.account_id = ?1 AND e.ical_uid = ?2 AND e.self_rsvp_status IS NOT NULL
                UNION ALL
                SELECT rsvp_status, recurrence_id_ms, 1
                FROM invite_states
                WHERE account_id = ?1 AND ical_uid = ?2 AND recurrence_id_ms IS ?3
                  AND replied_at_ms IS NOT NULL
             )
             ORDER BY rank, recurrence_id_ms IS NOT ?3, recurrence_id_ms
             LIMIT 1",
        )?
        .query_row(params![account_id, ical_uid, recurrence_id_ms], |r| {
            r.get(0)
        })
        .optional()?;
    Ok(rsvp)
}

/// The answer to the newest invitation of a conversation that has one.
pub(crate) fn known_rsvp_of_thread(
    conn: &Connection,
    thread_id: &str,
) -> StoreResult<Option<String>> {
    let invitations: Vec<(String, String, Option<i64>)> = conn
        .prepare_cached(
            "SELECT account_id, ical_uid, recurrence_id_ms FROM invite_links
             WHERE thread_id = ?1
             ORDER BY sequence DESC, message_id DESC",
        )?
        .query_map([thread_id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
        .collect::<Result<_, _>>()?;
    for (account_id, ical_uid, recurrence_id_ms) in invitations {
        let rsvp = known_rsvp(conn, &account_id, &ical_uid, recurrence_id_ms)?;
        if rsvp.is_some() {
            return Ok(rsvp);
        }
    }
    Ok(None)
}

/// Shows the known answer on every conversation with this invitation. `otherwise` is for an
/// invitation without one, and `None` leaves those as they are.
fn show_rsvp_tx(
    tx: &Transaction<'_>,
    key: &InviteKey,
    otherwise: Option<RsvpStatus>,
) -> StoreResult<Vec<ThreadId>> {
    let account_id = key.account_id.to_string();
    let recurrence_id_ms = key.recurrence_id_ms();
    let shown = known_rsvp(tx, &account_id, &key.ical_uid, recurrence_id_ms)?
        .or(otherwise.map(|rsvp| rsvp.as_str().to_string()));
    let threads: BTreeSet<String> = tx
        .prepare(
            "UPDATE threads SET invite_rsvp_status = COALESCE(?4, invite_rsvp_status)
             WHERE id IN (
                 SELECT thread_id FROM invite_links
                 WHERE account_id = ?1 AND ical_uid = ?2 AND recurrence_id_ms IS ?3
             )
             RETURNING id",
        )?
        .query_map(
            params![account_id, key.ical_uid, recurrence_id_ms, shown],
            |r| r.get(0),
        )?
        .collect::<Result<_, _>>()?;
    threads.into_iter().map(parse_id).collect()
}

fn threads_changed(account_id: AccountId, thread_ids: Vec<ThreadId>) -> Vec<DirtyEvent> {
    if thread_ids.is_empty() {
        return Vec::new();
    }
    vec![DirtyEvent::ThreadsChanged {
        account_id,
        thread_ids,
    }]
}

pub(crate) fn undo_mailed_answer_tx(
    tx: &Transaction<'_>,
    undo: &MailedAnswerUndo,
) -> StoreResult<Vec<ThreadId>> {
    let Some(state) = read_state(tx, &undo.key)? else {
        return Ok(Vec::new());
    };
    if state.replied_at_ms != Some(undo.replied_at_ms) {
        return Ok(Vec::new());
    }
    write_state_tx(
        tx,
        &undo.key,
        &StateRow {
            rsvp: undo.prev_rsvp,
            replied_at_ms: undo.prev_replied_at_ms,
            ..state
        },
    )?;
    show_rsvp_tx(tx, &undo.key, Some(undo.prev_rsvp))
}

impl PimStore {
    /// Follows the organizer's messages in the order of RFC 5546, whatever order they arrive in.
    /// A newer `SEQUENCE` asks for a new answer.
    pub fn record_invite_revisions(&self, revisions: Vec<InviteRevision>) -> StoreResult<()> {
        self.writer().transact(move |tx| {
            let mut dirty = Vec::new();
            for revision in revisions {
                let known = read_state(tx, &revision.key)?;
                let is_outdated = known.as_ref().is_some_and(|known| {
                    !should_apply_itip_update(
                        known.sequence,
                        known.dtstamp_utc,
                        revision.sequence,
                        revision.dtstamp_utc,
                    )
                });
                if is_outdated {
                    continue;
                }
                let answered = known.filter(|known| {
                    revision.is_cancelled
                        || (known.sequence == revision.sequence && !known.is_cancelled)
                });
                let asks_for_answer = answered.is_none() && !revision.is_cancelled;
                write_state_tx(
                    tx,
                    &revision.key,
                    &StateRow {
                        sequence: revision.sequence,
                        dtstamp_utc: revision.dtstamp_utc,
                        is_cancelled: revision.is_cancelled,
                        rsvp: answered
                            .as_ref()
                            .map_or(RsvpStatus::NeedsAction, |known| known.rsvp),
                        replied_at_ms: answered.and_then(|known| known.replied_at_ms),
                    },
                )?;
                let threads = show_rsvp_tx(
                    tx,
                    &revision.key,
                    asks_for_answer.then_some(RsvpStatus::NeedsAction),
                )?;
                dirty.extend(threads_changed(revision.key.account_id, threads));
            }
            Ok(((), dirty))
        })
    }

    pub fn invite_status(&self, key: &InviteKey) -> StoreResult<InviteStatus> {
        self.read_pool().with_conn(|conn| {
            let state = read_state(conn, key)?;
            let series = InviteKey {
                recurrence_id_utc: None,
                ..key.clone()
            };
            let is_series_cancelled =
                read_state(conn, &series)?.is_some_and(|series| series.is_cancelled);
            let rsvp = known_rsvp(
                conn,
                &key.account_id.to_string(),
                &key.ical_uid,
                key.recurrence_id_ms(),
            )?;
            Ok(InviteStatus {
                rsvp: rsvp.map(parse_id).transpose()?,
                replied_at: state
                    .as_ref()
                    .and_then(|state| state.replied_at_ms)
                    .and_then(DateTime::from_timestamp_millis),
                is_cancelled: is_series_cancelled || state.is_some_and(|state| state.is_cancelled),
            })
        })
    }

    /// Whether an answer to the invitation is still on its way to the organizer, by mail or
    /// through the calendar server.
    pub fn is_invite_reply_waiting(&self, key: &InviteKey) -> StoreResult<bool> {
        self.read_pool().with_conn(|conn| {
            let is_waiting = conn.query_row(
                "SELECT EXISTS(
                     SELECT 1 FROM outbox_mutations
                     WHERE account_id = ?1
                       AND status IN ('pending_hold', 'queued', 'in_flight', 'retry_backoff', 'paused')
                       AND json_extract(op_json, '$.kind') = 'send_message'
                       AND json_extract(op_json, '$.smtp_transmitted') = 0
                       AND json_extract(undo_snapshot_json, '$.invite_answer.key.ical_uid') = ?2
                 ) OR EXISTS(
                     SELECT 1 FROM calendar_outbox
                     WHERE account_id = ?1
                       AND status IN ('queued', 'in_flight', 'retry_backoff', 'paused')
                       AND json_extract(op_json, '$.kind') = 'respond_to_invite'
                       AND json_extract(op_json, '$.ical_uid') = ?2
                 )",
                [&key.account_id.to_string(), &key.ical_uid],
                |r| r.get(0),
            )?;
            Ok(is_waiting)
        })
    }

    /// Keeps an answer and queues the reply that carries it, or neither.
    pub fn mail_invite_answer(
        &self,
        answer: MailedAnswer,
        reply: SendHoldRequest,
    ) -> StoreResult<MutationOutcome> {
        self.writer().transact(move |tx| {
            let known = read_state(tx, &answer.key)?;
            let replied_at_ms = dt_to_ms(answer.replied_at);
            let undo = MailedAnswerUndo {
                key: answer.key.clone(),
                replied_at_ms,
                prev_rsvp: known
                    .as_ref()
                    .map_or(RsvpStatus::NeedsAction, |known| known.rsvp),
                prev_replied_at_ms: known.as_ref().and_then(|known| known.replied_at_ms),
            };
            write_state_tx(
                tx,
                &answer.key,
                &StateRow {
                    sequence: known
                        .as_ref()
                        .map_or(answer.sequence, |known| known.sequence.max(answer.sequence)),
                    dtstamp_utc: known.as_ref().and_then(|known| known.dtstamp_utc),
                    is_cancelled: known.as_ref().is_some_and(|known| known.is_cancelled),
                    rsvp: answer.response,
                    replied_at_ms: Some(replied_at_ms),
                },
            )?;
            let (outcome, mut dirty) =
                enqueue_send_with_hold_and_draft_tx(tx, reply, None, Some(undo))?;
            let threads = show_rsvp_tx(tx, &answer.key, None)?;
            dirty.extend(threads_changed(answer.key.account_id, threads));
            Ok((outcome, dirty))
        })
    }

    /// The mail with the newest `REQUEST` for an invitation.
    pub fn newest_invite_request(&self, key: &InviteKey) -> StoreResult<Option<InviteLink>> {
        let links = self.list_invite_links_by_uid(key.account_id, &key.ical_uid)?;
        Ok(links
            .into_iter()
            .filter(|link| {
                link.itip_method == ItipMethod::Request
                    && link.recurrence_id_utc == key.recurrence_id_utc
            })
            .max_by_key(|link| (link.sequence, link.message_id)))
    }

    pub fn invite_link(
        &self,
        message_id: MessageId,
        ical_uid: &str,
    ) -> StoreResult<Option<InviteLink>> {
        self.read_pool().with_conn(|conn| {
            conn.query_row(
                "SELECT message_id, thread_id, account_id, itip_method, ical_uid,
                        recurrence_id_ms, sequence, snapshot_start_ms, snapshot_end_ms,
                        snapshot_summary, organizer_email, raw_invite_ics_relpath
                 FROM invite_links
                 WHERE message_id = ?1 AND ical_uid = ?2",
                params![message_id.to_string(), ical_uid],
                |r| Ok(row_to_invite_link(r)),
            )
            .optional()?
            .transpose()
        })
    }
}
