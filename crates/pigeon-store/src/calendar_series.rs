use std::collections::HashMap;

use chrono::{DateTime, Duration, Utc};
use pigeon_core::ical::{Tz, clamp_calendar_timestamp, resolve_timezone};
use pigeon_core::model::{
    AccountId, CalendarEvent, CalendarId, CalendarOccurrence, CalendarOutboxOp,
    CalendarSeriesChange, CalendarSeriesMember, DirtyEvent, EventId, MutationId, OutboxStatus,
    OutboxTargetKind,
};
use pigeon_core::recurrence::{EventSeries, OccurrenceWindow, SeriesError, is_recurring};
use rusqlite::{Connection, OptionalExtension, Transaction, params};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::cal_queries::upsert_event_and_children_tx;
use crate::codec::{dt_to_ms, parse_id, parse_json, row_to_calendar_event, row_to_event_attendee};
use crate::error::{StoreError, StoreResult};
use crate::outbox::{UndoSnapshot, next_calendar_mutation_seq};
use crate::writer::{IngestCalendarEvent, PimStore};

const ACTIVE_STATUSES: &str = "status IN ('queued', 'in_flight', 'retry_backoff', 'paused')";

/// One calendar resource: every `VEVENT` with this UID in this calendar.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct CalendarSeriesKey {
    pub account_id: AccountId,
    pub calendar_id: CalendarId,
    pub ical_uid: String,
}

/// What a local calendar edit did, so it can be undone.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CalendarSeriesReceipt {
    pub key: CalendarSeriesKey,
    pub change: CalendarSeriesChange,
    /// `None` when the edit never has to reach the server.
    pub mutation_id: Option<MutationId>,
    /// Whether this is one half of a move to another calendar.
    pub is_move: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CalendarSeriesUndoSnapshot {
    pub calendar_id: CalendarId,
    pub ical_uid: String,
    pub window_start: DateTime<Utc>,
    pub window_end: DateTime<Utc>,
    pub display_tz: String,
}

impl CalendarSeriesUndoSnapshot {
    fn new(key: &CalendarSeriesKey, window: &OccurrenceWindow) -> Self {
        Self {
            calendar_id: key.calendar_id,
            ical_uid: key.ical_uid.clone(),
            window_start: window.start,
            window_end: window.end,
            display_tz: window.display_tz.name().to_string(),
        }
    }

    fn window(&self) -> OccurrenceWindow {
        OccurrenceWindow {
            start: self.window_start,
            end: self.window_end,
            display_tz: resolve_timezone(&self.display_tz).unwrap_or(Tz::UTC),
        }
    }

    fn key(&self, account_id: AccountId) -> CalendarSeriesKey {
        CalendarSeriesKey {
            account_id,
            calendar_id: self.calendar_id,
            ical_uid: self.ical_uid.clone(),
        }
    }
}

/// Where the resource lives on the server and which version of it is cached.
#[derive(Debug, Clone, Default)]
struct RemoteResource {
    remote_id_or_href: String,
    remote_etag: Option<String>,
    raw_ics_relpath: Option<String>,
}

impl RemoteResource {
    fn of(members: &[CalendarSeriesMember]) -> Option<Self> {
        let member = members
            .iter()
            .find(|member| !member.event.remote_id_or_href.is_empty())
            .or(members.first())?;
        Some(Self {
            remote_id_or_href: member.event.remote_id_or_href.clone(),
            remote_etag: member.event.remote_etag.clone(),
            raw_ics_relpath: member.event.raw_ics_relpath.clone(),
        })
    }

    fn stamp(&self, members: &mut [CalendarSeriesMember]) {
        for member in members {
            member.event.remote_id_or_href = self.remote_id_or_href.clone();
            member.event.remote_etag = self.remote_etag.clone();
            member.event.raw_ics_relpath = self.raw_ics_relpath.clone();
        }
    }
}

struct QueuedSeriesOp {
    id: String,
    op: CalendarOutboxOp,
    was_attempted: bool,
}

impl PimStore {
    pub fn calendar_series(
        &self,
        calendar_id: CalendarId,
        ical_uid: &str,
    ) -> StoreResult<EventSeries> {
        let uid = ical_uid.to_string();
        self.read_pool()
            .with_conn(|conn| read_series(conn, calendar_id, &uid).map(EventSeries::from_members))
    }

    /// Edits a series, re-expands it, and queues the edit for the server, all in one
    /// transaction. An edit that leaves the series empty deletes it.
    pub fn change_calendar_series<F>(
        &self,
        key: CalendarSeriesKey,
        window: OccurrenceWindow,
        edit: F,
    ) -> StoreResult<CalendarSeriesReceipt>
    where
        F: FnOnce(EventSeries) -> Result<EventSeries, SeriesError> + Send + 'static,
    {
        self.writer().transact(move |tx| {
            ensure_writable_tx(tx, key.calendar_id)?;
            let prior = read_series(tx, key.calendar_id, &key.ical_uid)?;
            let resource = RemoteResource::of(&prior);
            let mut pending = edit(EventSeries::from_members(prior.clone()))
                .map_err(StoreError::Series)?
                .into_members();
            if prior.is_empty() && pending.is_empty() {
                return Err(StoreError::Series(SeriesError::EventNotFound));
            }
            if let Some(resource) = resource {
                resource.stamp(&mut pending);
            }

            let change = CalendarSeriesChange { prior, pending };
            let receipt = queue_series_change_tx(tx, &key, &window, change, false)?;
            Ok((receipt, vec![calendar_changed(&key)]))
        })
    }

    /// Edits a series and moves it to another calendar. The guests stay invited, so nothing is
    /// cancelled where it was.
    pub fn move_calendar_series<F>(
        &self,
        from: CalendarSeriesKey,
        to: CalendarSeriesKey,
        window: OccurrenceWindow,
        edit: F,
    ) -> StoreResult<Vec<CalendarSeriesReceipt>>
    where
        F: FnOnce(EventSeries) -> Result<EventSeries, SeriesError> + Send + 'static,
    {
        self.writer().transact(move |tx| {
            ensure_writable_tx(tx, from.calendar_id)?;
            ensure_writable_tx(tx, to.calendar_id)?;
            let leaving = read_series(tx, from.calendar_id, &from.ical_uid)?;
            let arriving = edit(EventSeries::from_members(leaving.clone()))
                .map_err(StoreError::Series)?
                .moved_to(to.account_id, to.calendar_id)
                .into_members();
            let creation = CalendarSeriesChange {
                prior: Vec::new(),
                pending: arriving,
            };
            let deletion = CalendarSeriesChange {
                prior: leaving,
                pending: Vec::new(),
            };
            let receipts = vec![
                queue_series_change_tx(tx, &to, &window, creation, true)?,
                queue_series_change_tx(tx, &from, &window, deletion, true)?,
            ];
            Ok((
                receipts,
                vec![calendar_changed(&to), calendar_changed(&from)],
            ))
        })
    }

    /// Takes a local edit back. An edit still waiting in the outbox is dropped; anything the
    /// server may have seen gets a compensating edit.
    pub fn undo_calendar_series_change(
        &self,
        receipt: &CalendarSeriesReceipt,
        window: OccurrenceWindow,
    ) -> StoreResult<()> {
        let CalendarSeriesReceipt {
            key,
            change,
            mutation_id,
            is_move,
        } = receipt.clone();
        self.writer().transact(move |tx| {
            let current = read_series(tx, key.calendar_id, &key.ical_uid)?;
            let resource = RemoteResource::of(&current);

            let never_left = match mutation_id {
                Some(id) => take_unsent_mutation_tx(tx, id, &key)?,
                None => false,
            };
            if never_left {
                let mut restored = change.prior;
                resource
                    .or_else(|| RemoteResource::of(&restored))
                    .unwrap_or_default()
                    .stamp(&mut restored);
                write_series_tx(tx, &key, &restored, &window)?;
                return Ok(((), vec![calendar_changed(&key)]));
            }

            ensure_writable_tx(tx, key.calendar_id)?;
            let was_deletion = change.pending.is_empty();
            let compensation = if was_deletion {
                let mut restored = change.prior;
                for member in &mut restored {
                    // The cancellation that guests may have by now took the next number.
                    member.event.sequence += 2;
                }
                let cached_ics =
                    RemoteResource::of(&restored).and_then(|resource| resource.raw_ics_relpath);
                resource
                    .unwrap_or(RemoteResource {
                        raw_ics_relpath: cached_ics,
                        ..RemoteResource::default()
                    })
                    .stamp(&mut restored);
                CalendarSeriesChange {
                    prior: Vec::new(),
                    pending: restored,
                }
            } else {
                if current.is_empty() {
                    return Err(StoreError::Series(SeriesError::EventNotFound));
                }
                let mut pending = change.inverse().rebase(current.clone());
                resource.unwrap_or_default().stamp(&mut pending);
                supersede_sequences(&current, &mut pending);
                CalendarSeriesChange {
                    prior: current,
                    pending,
                }
            };
            queue_series_change_tx(tx, &key, &window, compensation, is_move)?;
            Ok(((), vec![calendar_changed(&key)]))
        })
    }

    /// Records the resource text the server now holds, so the next edit patches that version.
    pub fn record_series_ics(
        &self,
        calendar_id: CalendarId,
        ical_uid: &str,
        raw_ics_relpath: &str,
    ) -> StoreResult<()> {
        let (uid, relpath) = (ical_uid.to_string(), raw_ics_relpath.to_string());
        self.writer().transact(move |tx| {
            tx.execute(
                "UPDATE calendar_events SET raw_ics_relpath = ?3
                 WHERE calendar_id = ?1 AND ical_uid = ?2",
                params![calendar_id.to_string(), uid, relpath],
            )?;
            Ok(((), Vec::new()))
        })
    }

    /// Drops overrides that a freshly fetched resource no longer contains.
    pub fn retain_series_members(
        &self,
        calendar_id: CalendarId,
        ical_uid: &str,
        recurrence_ids: Vec<Option<DateTime<Utc>>>,
    ) -> StoreResult<()> {
        let uid = ical_uid.to_string();
        self.writer().transact(move |tx| {
            for member in read_series(tx, calendar_id, &uid)? {
                if !recurrence_ids.contains(&member.event.recurrence_id_utc) {
                    tx.execute(
                        "DELETE FROM calendar_events WHERE id = ?1",
                        [member.event.id.to_string()],
                    )?;
                }
            }
            Ok(((), Vec::new()))
        })
    }

    /// Adds the occurrences that came into `window` since each event was last synced. Without
    /// this, a series that never changes would run out after a year, and an event booked far
    /// ahead would never show up.
    pub fn extend_occurrences(&self, window: OccurrenceWindow) -> StoreResult<()> {
        let nearly_covered = window.end - Duration::days(35);
        let incomplete: Vec<(String, String, String)> = self.read_pool().with_conn(|conn| {
            let mut stmt = conn.prepare(
                "WITH coverage AS (
                    SELECT e.account_id, e.calendar_id, e.ical_uid, e.rrule_text,
                           e.start_ms, e.end_ms,
                           (SELECT MAX(o.occurrence_start_ms) FROM calendar_occurrences o
                            WHERE o.event_id = e.id) AS last_start_ms
                    FROM calendar_events e
                 )
                 SELECT DISTINCT account_id, calendar_id, ical_uid FROM coverage
                 WHERE CASE
                    WHEN rrule_text IS NOT NULL THEN last_start_ms IS NULL OR last_start_ms < ?3
                    ELSE last_start_ms IS NULL AND start_ms < ?2 AND end_ms > ?1
                 END",
            )?;
            let rows = stmt
                .query_map(
                    params![
                        dt_to_ms(window.start),
                        dt_to_ms(window.end),
                        dt_to_ms(nearly_covered)
                    ],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )?
                .collect::<Result<_, _>>()?;
            Ok(rows)
        })?;

        for (account_id, calendar_id, ical_uid) in incomplete {
            let key = CalendarSeriesKey {
                account_id: parse_id(account_id)?,
                calendar_id: parse_id(calendar_id)?,
                ical_uid,
            };
            let members = self
                .read_pool()
                .with_conn(|conn| read_series(conn, key.calendar_id, &key.ical_uid))?;
            if members.is_empty() {
                continue;
            }
            let occurrences = EventSeries::from_members(members.clone())
                .occurrences(&window)
                .unwrap_or_default();
            if occurrences.is_empty() {
                continue;
            }
            self.writer().transact(move |tx| {
                let is_being_deleted = active_series_ops_tx(tx, &key)?
                    .last()
                    .is_some_and(|last| matches!(last.op, CalendarOutboxOp::DeleteEvent { .. }));
                if is_being_deleted {
                    return Ok(((), Vec::new()));
                }
                let current_members = read_series(tx, key.calendar_id, &key.ical_uid)?;
                if current_members.is_empty() {
                    return Ok(((), Vec::new()));
                }
                let occurrences = if current_members == members {
                    occurrences
                } else {
                    EventSeries::from_members(current_members)
                        .occurrences(&window)
                        .unwrap_or_default()
                };
                let mut added = 0;
                for occurrence in &occurrences {
                    added += insert_occurrence_tx(tx, occurrence)?;
                }
                let dirty = (added > 0).then(|| calendar_changed(&key));
                Ok(((), dirty.into_iter().collect()))
            })?;
        }
        Ok(())
    }
}

fn insert_occurrence_tx(
    tx: &Transaction<'_>,
    occurrence: &CalendarOccurrence,
) -> StoreResult<usize> {
    let inserted = tx.execute(
        "INSERT OR IGNORE INTO calendar_occurrences (
            event_id, calendar_id, account_id, ical_uid,
            occurrence_start_ms, occurrence_end_ms, is_all_day, self_rsvp_status
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        params![
            occurrence.event_id.to_string(),
            occurrence.calendar_id.to_string(),
            occurrence.account_id.to_string(),
            occurrence.ical_uid,
            dt_to_ms(occurrence.occurrence_start),
            dt_to_ms(occurrence.occurrence_end),
            i64::from(occurrence.is_all_day),
            occurrence.self_rsvp_status.map(|status| status.as_str()),
        ],
    )?;
    Ok(inserted)
}

fn calendar_changed(key: &CalendarSeriesKey) -> DirtyEvent {
    DirtyEvent::CalendarChanged {
        account_id: key.account_id,
        calendar_id: key.calendar_id,
    }
}

fn is_unsynced(remote_id: &str) -> bool {
    remote_id.trim().is_empty()
}

/// Makes an undo newer than what it undoes, for guests and for other devices. An override that
/// goes away leaves its number to the series, so that later changes of that occurrence are newer.
fn supersede_sequences(current: &[CalendarSeriesMember], pending: &mut [CalendarSeriesMember]) {
    let newest_removed = current
        .iter()
        .filter(|existing| {
            !pending
                .iter()
                .any(|member| member.event.id == existing.event.id)
        })
        .map(|removed| removed.event.sequence)
        .max();
    for member in pending {
        let before = current
            .iter()
            .find(|existing| existing.event.id == member.event.id);
        if let Some(before) = before
            && before != &*member
        {
            member.event.sequence = before.event.sequence + 1;
        }
        if let Some(newest_removed) = newest_removed
            && member.event.recurrence_id_utc.is_none()
        {
            member.event.sequence = member.event.sequence.max(newest_removed + 1);
        }
    }
}

pub(crate) fn read_series(
    conn: &Connection,
    calendar_id: CalendarId,
    ical_uid: &str,
) -> StoreResult<Vec<CalendarSeriesMember>> {
    let mut events = conn.prepare_cached(
        "SELECT id, calendar_id, account_id, remote_id_or_href, remote_etag, ical_uid,
                recurrence_id_ms, sequence, summary, description, location, conference_url,
                start_ms, end_ms, timezone_iana, is_all_day, all_day_start_date,
                all_day_end_date, rrule_text, rdates_json, exdates_json, status,
                organizer_email, organizer_name, organizer_dtstamp_ms, self_rsvp_status,
                raw_ics_relpath
         FROM calendar_events
         WHERE calendar_id = ?1 AND ical_uid = ?2
         ORDER BY recurrence_id_ms ASC",
    )?;
    let mut attendees = conn.prepare_cached(
        "SELECT event_id, email, display_name, is_organizer, is_self,
                partstat, rsvp_requested, attendee_dtstamp_ms, comment
         FROM event_attendees
         WHERE event_id = ?1
         ORDER BY is_organizer DESC, email ASC",
    )?;
    let events: Vec<CalendarEvent> = events
        .query_map(params![calendar_id.to_string(), ical_uid], |r| {
            Ok(row_to_calendar_event(r))
        })?
        .collect::<Result<Vec<_>, _>>()?
        .into_iter()
        .collect::<StoreResult<_>>()?;
    events
        .into_iter()
        .map(|event| {
            let attendees = attendees
                .query_map([event.id.to_string()], |r| Ok(row_to_event_attendee(r)))?
                .collect::<Result<Vec<_>, _>>()?
                .into_iter()
                .collect::<StoreResult<_>>()?;
            Ok(CalendarSeriesMember { event, attendees })
        })
        .collect()
}

/// Single events always get their occurrence, however far away they are.
fn covering_window(
    window: &OccurrenceWindow,
    members: &[CalendarSeriesMember],
) -> OccurrenceWindow {
    let slack = Duration::days(1);
    let mut covering = *window;
    for member in members.iter().filter(|member| !is_recurring(&member.event)) {
        if let Some(start) = member.event.start_utc.checked_sub_signed(slack) {
            covering.start = covering.start.min(clamp_calendar_timestamp(start));
        }
        if let Some(end) = member.event.end_utc.checked_add_signed(slack) {
            covering.end = covering.end.max(clamp_calendar_timestamp(end));
        }
    }
    covering
}

/// Replies to single occurrences live on the occurrence rows, so a rebuild carries them over.
fn read_occurrence_replies_tx(
    tx: &Transaction<'_>,
    key: &CalendarSeriesKey,
) -> StoreResult<HashMap<(String, i64), Option<String>>> {
    let mut stmt = tx.prepare_cached(
        "SELECT o.event_id, o.occurrence_start_ms, o.self_rsvp_status
         FROM calendar_occurrences o
         JOIN calendar_events e ON e.id = o.event_id
         WHERE e.calendar_id = ?1 AND e.ical_uid = ?2
           AND o.self_rsvp_status IS NOT e.self_rsvp_status",
    )?;
    let replies = stmt
        .query_map(params![key.calendar_id.to_string(), key.ical_uid], |r| {
            Ok(((r.get(0)?, r.get(1)?), r.get(2)?))
        })?
        .collect::<Result<_, _>>()?;
    Ok(replies)
}

fn delete_series_rows_tx(tx: &Transaction<'_>, key: &CalendarSeriesKey) -> StoreResult<()> {
    tx.execute(
        "DELETE FROM calendar_events WHERE calendar_id = ?1 AND ical_uid = ?2",
        params![key.calendar_id.to_string(), key.ical_uid],
    )?;
    Ok(())
}

fn hide_series_tx(tx: &Transaction<'_>, key: &CalendarSeriesKey) -> StoreResult<()> {
    tx.execute(
        "DELETE FROM calendar_occurrences WHERE calendar_id = ?1 AND ical_uid = ?2",
        params![key.calendar_id.to_string(), key.ical_uid],
    )?;
    Ok(())
}

fn write_series_tx(
    tx: &Transaction<'_>,
    key: &CalendarSeriesKey,
    members: &[CalendarSeriesMember],
    window: &OccurrenceWindow,
) -> StoreResult<()> {
    let mut occurrences = EventSeries::from_members(members.to_vec())
        .occurrences(window)
        .map_err(|err| StoreError::Series(err.into()))?;
    let single: Vec<CalendarSeriesMember> = members
        .iter()
        .filter(|member| !is_recurring(&member.event))
        .cloned()
        .collect();
    if !single.is_empty() {
        let covering = covering_window(window, &single);
        let singles = EventSeries::from_members(single)
            .occurrences(&covering)
            .map_err(|err| StoreError::Series(err.into()))?;
        occurrences.retain(|item| !singles.iter().any(|s| s.event_id == item.event_id));
        occurrences.extend(singles);
    }
    let mut by_event: HashMap<EventId, Vec<CalendarOccurrence>> = HashMap::new();
    let replies = read_occurrence_replies_tx(tx, key)?;
    for mut occurrence in occurrences {
        let reply_key = (
            occurrence.event_id.to_string(),
            dt_to_ms(occurrence.occurrence_start),
        );
        if let Some(reply) = replies.get(&reply_key) {
            occurrence.self_rsvp_status = reply.clone().map(parse_id).transpose()?;
        }
        by_event
            .entry(occurrence.event_id)
            .or_default()
            .push(occurrence);
    }

    delete_series_rows_tx(tx, key)?;
    for member in members {
        upsert_event_and_children_tx(
            tx,
            &IngestCalendarEvent {
                event: member.event.clone(),
                attendees: member.attendees.clone(),
                occurrences: by_event.remove(&member.event.id).unwrap_or_default(),
            },
        )?;
    }
    Ok(())
}

/// Refuses a change that the server of a read-only calendar would refuse.
pub(crate) fn ensure_writable_tx(tx: &Transaction<'_>, calendar_id: CalendarId) -> StoreResult<()> {
    let is_writable: Option<bool> = tx
        .query_row(
            "SELECT is_writable FROM calendars WHERE id = ?1",
            [calendar_id.to_string()],
            |r| r.get(0),
        )
        .optional()?;
    match is_writable {
        Some(true) => Ok(()),
        Some(false) => Err(StoreError::ReadOnlyCalendar),
        None => Err(StoreError::NotFound {
            kind: "calendar",
            id: calendar_id.to_string(),
        }),
    }
}

fn queue_series_change_tx(
    tx: &Transaction<'_>,
    key: &CalendarSeriesKey,
    window: &OccurrenceWindow,
    change: CalendarSeriesChange,
    is_move: bool,
) -> StoreResult<CalendarSeriesReceipt> {
    let mutation_id = match change.pending.first() {
        None => queue_series_deletion_tx(tx, key, window, &change.prior, is_move)?,
        Some(first) => {
            write_series_tx(tx, key, &change.pending, window)?;
            let op = CalendarOutboxOp::UpsertEvent {
                calendar_id: key.calendar_id,
                event_id: first.event.id,
                expected_etag: first.event.remote_etag.clone(),
                change: Some(Box::new(change.clone())),
            };
            Some(insert_series_op_tx(tx, key, window, &op)?)
        }
    };
    Ok(CalendarSeriesReceipt {
        key: key.clone(),
        change,
        mutation_id,
        is_move,
    })
}

fn queue_series_deletion_tx(
    tx: &Transaction<'_>,
    key: &CalendarSeriesKey,
    window: &OccurrenceWindow,
    prior: &[CalendarSeriesMember],
    is_move: bool,
) -> StoreResult<Option<MutationId>> {
    let resource = RemoteResource::of(prior).unwrap_or_default();
    let queued_ops = active_series_ops_tx(tx, key)?;
    let may_exist_remotely = !is_unsynced(&resource.remote_id_or_href)
        || queued_ops.iter().any(|queued| queued.was_attempted);
    if !may_exist_remotely {
        for queued in queued_ops {
            tx.execute("DELETE FROM calendar_outbox WHERE id = ?1", [&queued.id])?;
        }
        delete_series_rows_tx(tx, key)?;
        return Ok(None);
    }
    hide_series_tx(tx, key)?;
    let op = CalendarOutboxOp::DeleteEvent {
        calendar_id: key.calendar_id,
        remote_id_or_href: resource.remote_id_or_href,
        expected_etag: resource.remote_etag,
        cancelled: if is_move { Vec::new() } else { prior.to_vec() },
    };
    insert_series_op_tx(tx, key, window, &op).map(Some)
}

fn insert_series_op_tx(
    tx: &Transaction<'_>,
    key: &CalendarSeriesKey,
    window: &OccurrenceWindow,
    op: &CalendarOutboxOp,
) -> StoreResult<MutationId> {
    let mutation_id = MutationId::new_v7();
    let snapshot = UndoSnapshot::CalendarSeries(CalendarSeriesUndoSnapshot::new(key, window));
    tx.execute(
        "INSERT INTO calendar_outbox (
            id, account_id, idempotency_key, target_entity_kind, target_entity_id,
            mutation_seq, op_json, undo_snapshot_json, status, attempts,
            next_retry_at_ms, last_error, created_at_ms
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, 0, NULL, NULL, ?10)",
        params![
            mutation_id.to_string(),
            key.account_id.to_string(),
            Uuid::now_v7().to_string(),
            OutboxTargetKind::CalendarEvent.as_str(),
            key.ical_uid,
            next_calendar_mutation_seq(tx)?,
            serde_json::to_string(op)?,
            serde_json::to_string(&snapshot)?,
            OutboxStatus::Queued.as_str(),
            dt_to_ms(Utc::now()),
        ],
    )?;
    Ok(mutation_id)
}

fn active_series_ops_tx(
    tx: &Transaction<'_>,
    key: &CalendarSeriesKey,
) -> StoreResult<Vec<QueuedSeriesOp>> {
    let mut stmt = tx.prepare(&format!(
        "SELECT id, op_json, undo_snapshot_json, attempts > 0 FROM calendar_outbox
         WHERE account_id = ?1 AND target_entity_id = ?2 AND {ACTIVE_STATUSES}
         ORDER BY mutation_seq ASC"
    ))?;
    let rows: Vec<(String, String, String, bool)> = stmt
        .query_map(params![key.account_id.to_string(), key.ical_uid], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
        })?
        .collect::<Result<_, _>>()?;
    let mut ops = Vec::with_capacity(rows.len());
    for (id, op_json, snapshot_json, was_attempted) in rows {
        if let UndoSnapshot::CalendarSeries(snapshot) = parse_json(&snapshot_json)?
            && snapshot.calendar_id == key.calendar_id
        {
            ops.push(QueuedSeriesOp {
                id,
                op: parse_json(&op_json)?,
                was_attempted,
            });
        }
    }
    Ok(ops)
}

/// Removes the newest edit of the series from the outbox if no attempt to send it was made.
fn take_unsent_mutation_tx(
    tx: &Transaction<'_>,
    mutation_id: MutationId,
    key: &CalendarSeriesKey,
) -> StoreResult<bool> {
    let id = mutation_id.to_string();
    let is_newest = active_series_ops_tx(tx, key)?
        .last()
        .is_some_and(|newest| newest.id == id);
    if !is_newest {
        return Ok(false);
    }
    let removed = tx.execute(
        "DELETE FROM calendar_outbox WHERE id = ?1 AND status = 'queued' AND attempts = 0",
        [&id],
    )?;
    Ok(removed > 0)
}

/// Replays queued local edits over rows a sync just rewrote.
pub(crate) fn overlay_series_op_tx(
    tx: &Transaction<'_>,
    event_id: EventId,
    op: CalendarOutboxOp,
    snapshot: &CalendarSeriesUndoSnapshot,
) -> StoreResult<()> {
    let account_id: Option<String> = tx
        .query_row(
            "SELECT account_id FROM calendar_events WHERE id = ?1 AND calendar_id = ?2",
            params![event_id.to_string(), snapshot.calendar_id.to_string()],
            |r| r.get(0),
        )
        .optional()?;
    let Some(account_id) = account_id else {
        return Ok(());
    };
    let key = snapshot.key(parse_id(account_id)?);
    match op {
        CalendarOutboxOp::DeleteEvent { .. } => hide_series_tx(tx, &key),
        CalendarOutboxOp::UpsertEvent {
            change: Some(change),
            ..
        } => {
            let current = read_series(tx, key.calendar_id, &key.ical_uid)?;
            let resource = RemoteResource::of(&current).unwrap_or_default();
            let mut merged = change.rebase(current);
            resource.stamp(&mut merged);
            write_series_tx(tx, &key, &merged, &snapshot.window())
        }
        CalendarOutboxOp::UpsertEvent { change: None, .. }
        | CalendarOutboxOp::RespondToInvite { .. } => Ok(()),
    }
}

/// Takes a refused edit out of the local series. Edits queued after it stay, rebuilt on what is
/// left.
pub(crate) fn rollback_series_op_tx(
    tx: &Transaction<'_>,
    account_id: AccountId,
    op: CalendarOutboxOp,
    snapshot: &CalendarSeriesUndoSnapshot,
) -> StoreResult<()> {
    let key = snapshot.key(account_id);
    let current = read_series(tx, key.calendar_id, &key.ical_uid)?;
    let resource = RemoteResource::of(&current).unwrap_or_default();
    let later_ops = active_series_ops_tx(tx, &key)?;
    let mut state = current;
    for undone in later_ops.iter().rev().map(|later| &later.op).chain([&op]) {
        if let CalendarOutboxOp::UpsertEvent {
            change: Some(change),
            ..
        } = undone
        {
            state = change.inverse().rebase(state);
        }
    }
    let mut is_deleted = false;

    for later in later_ops {
        match later.op {
            CalendarOutboxOp::UpsertEvent {
                calendar_id,
                event_id,
                expected_etag,
                change: Some(change),
            } => {
                let depends_on_missing_event = state.is_empty() && !change.prior.is_empty();
                if depends_on_missing_event {
                    fail_op_tx(tx, &later.id, "the event was never saved")?;
                    continue;
                }
                let pending = change.rebase(state.clone());
                let rebuilt = CalendarOutboxOp::UpsertEvent {
                    calendar_id,
                    event_id,
                    expected_etag,
                    change: Some(Box::new(CalendarSeriesChange {
                        prior: if change.prior.is_empty() {
                            Vec::new()
                        } else {
                            state
                        },
                        pending: pending.clone(),
                    })),
                };
                replace_op_tx(tx, &later.id, &rebuilt)?;
                state = pending;
                is_deleted = false;
            }
            CalendarOutboxOp::DeleteEvent { .. } if state.is_empty() => {
                fail_op_tx(tx, &later.id, "the event was never saved")?;
            }
            CalendarOutboxOp::DeleteEvent { .. } => is_deleted = true,
            CalendarOutboxOp::UpsertEvent { change: None, .. }
            | CalendarOutboxOp::RespondToInvite { .. } => {}
        }
    }

    resource.stamp(&mut state);
    write_series_tx(tx, &key, &state, &snapshot.window())?;
    if is_deleted {
        hide_series_tx(tx, &key)?;
    }
    Ok(())
}

fn fail_op_tx(tx: &Transaction<'_>, id: &str, reason: &str) -> StoreResult<()> {
    tx.execute(
        "UPDATE calendar_outbox SET status = 'failed_permanent', last_error = ?2 WHERE id = ?1",
        params![id, reason],
    )?;
    Ok(())
}

fn replace_op_tx(tx: &Transaction<'_>, id: &str, op: &CalendarOutboxOp) -> StoreResult<()> {
    tx.execute(
        "UPDATE calendar_outbox SET op_json = ?2 WHERE id = ?1",
        params![id, serde_json::to_string(op)?],
    )?;
    Ok(())
}

/// The server accepted an edit: every member of the resource now has this address and version,
/// and edits still in the queue have to build on it.
pub(crate) fn complete_series_upsert_tx(
    tx: &Transaction<'_>,
    key: &CalendarSeriesKey,
    remote_id_or_href: Option<&str>,
    new_etag: Option<&str>,
) -> StoreResult<()> {
    tx.execute(
        "UPDATE calendar_events
         SET remote_id_or_href = COALESCE(?3, remote_id_or_href),
             remote_etag = COALESCE(?4, remote_etag)
         WHERE calendar_id = ?1 AND ical_uid = ?2",
        params![
            key.calendar_id.to_string(),
            key.ical_uid,
            remote_id_or_href,
            new_etag
        ],
    )?;
    for mut queued in active_series_ops_tx(tx, key)? {
        match &mut queued.op {
            CalendarOutboxOp::UpsertEvent { expected_etag, .. } => {
                *expected_etag = new_etag.map(str::to_string);
            }
            CalendarOutboxOp::DeleteEvent {
                remote_id_or_href: queued_remote,
                expected_etag,
                ..
            } => {
                if let Some(remote) = remote_id_or_href {
                    *queued_remote = remote.to_string();
                }
                *expected_etag = new_etag.map(str::to_string);
            }
            CalendarOutboxOp::RespondToInvite { .. } => continue,
        }
        replace_op_tx(tx, &queued.id, &queued.op)?;
    }
    Ok(())
}

/// The server deleted the resource. If an undo is already queued behind the deletion, the rows
/// stay and the next upload creates the resource again.
pub(crate) fn complete_series_deletion_tx(
    tx: &Transaction<'_>,
    key: &CalendarSeriesKey,
) -> StoreResult<()> {
    let is_restoring = active_series_ops_tx(tx, key)?
        .iter()
        .any(|queued| matches!(queued.op, CalendarOutboxOp::UpsertEvent { .. }));
    if !is_restoring {
        return delete_series_rows_tx(tx, key);
    }
    tx.execute(
        "UPDATE calendar_events SET remote_id_or_href = '', remote_etag = NULL
         WHERE calendar_id = ?1 AND ical_uid = ?2",
        params![key.calendar_id.to_string(), key.ical_uid],
    )?;
    Ok(())
}

/// Series with a queued upload that the server cannot know about yet.
pub(crate) fn has_pending_series_upsert_tx(
    tx: &Transaction<'_>,
    key: &CalendarSeriesKey,
) -> StoreResult<bool> {
    Ok(active_series_ops_tx(tx, key)?
        .iter()
        .any(|queued| matches!(queued.op, CalendarOutboxOp::UpsertEvent { .. })))
}
