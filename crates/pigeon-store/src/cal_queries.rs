use std::collections::{BTreeSet, HashSet};

use chrono::{DateTime, Utc};
use pigeon_core::model::{
    AccountId, Calendar, CalendarEvent, CalendarId, CalendarOccurrence, CalendarOutboxOp,
    DirtyEvent, EventAttendee, EventId, InviteLink, MutationId, RsvpStatus, ThreadId,
};
use rusqlite::{Connection, OptionalExtension, Transaction, params};

use crate::calendar_series::{
    CalendarSeriesKey, complete_series_deletion_tx, complete_series_upsert_tx,
    has_pending_series_upsert_tx,
};
use crate::codec::{
    dt_to_ms, format_naive_date_opt, parse_id, parse_json, row_to_calendar, row_to_calendar_event,
    row_to_calendar_occurrence, row_to_event_attendee, row_to_invite_link,
};
use crate::error::{StoreError, StoreResult};
use crate::invite_states::known_rsvp_of_thread;
use crate::outbox::apply_pending_calendar_overlays_tx;
use crate::writer::{IngestCalendarEvent, PimStore};

pub const SHORT_SPAN_BOUND_MS: i64 = 86_400_000;

const RANGE_UNION_SQL: &str = "SELECT event_id, calendar_id, account_id, ical_uid,
        occurrence_start_ms, occurrence_end_ms, is_all_day, self_rsvp_status
 FROM calendar_occurrences
 WHERE occurrence_start_ms >= ?1 - 86400000
   AND occurrence_start_ms < ?2
   AND occurrence_end_ms > ?1
   AND (occurrence_end_ms - occurrence_start_ms) <= 86400000
 UNION ALL
 SELECT event_id, calendar_id, account_id, ical_uid,
        occurrence_start_ms, occurrence_end_ms, is_all_day, self_rsvp_status
 FROM calendar_occurrences
 WHERE (occurrence_end_ms - occurrence_start_ms) > 86400000
   AND occurrence_start_ms < ?2
   AND occurrence_end_ms > ?1";

#[derive(Debug, Clone)]
pub struct CalendarRangeQuery {
    pub window_start: DateTime<Utc>,
    pub window_end: DateTime<Utc>,
    pub visible_only: bool,
}

#[derive(Debug, Clone)]
pub struct ConflictQuery {
    pub window_start: DateTime<Utc>,
    pub window_end: DateTime<Utc>,
    pub exclude_ical_uid: Option<String>,
    pub exclude_declined: bool,
    pub visible_only: bool,
}

#[derive(Debug, Clone)]
pub struct CalendarOccurrenceWithEvent {
    pub occurrence: CalendarOccurrence,
    pub summary: String,
    pub location: Option<String>,
    pub conference_url: Option<String>,
    pub calendar_color_hex: u32,
}

pub fn explain_calendar_range_plan(
    conn: &Connection,
    window_start: DateTime<Utc>,
    window_end: DateTime<Utc>,
) -> StoreResult<Vec<String>> {
    let sql = format!("EXPLAIN QUERY PLAN {RANGE_UNION_SQL}");
    let mut stmt = conn.prepare(&sql)?;
    let lines = stmt
        .query_map(params![dt_to_ms(window_start), dt_to_ms(window_end)], |r| {
            r.get::<_, String>(3)
        })?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(lines)
}

pub fn list_calendar_occurrences_on_conn(
    conn: &Connection,
    query: &CalendarRangeQuery,
) -> StoreResult<Vec<CalendarOccurrence>> {
    let start_ms = dt_to_ms(query.window_start);
    let end_ms = dt_to_ms(query.window_end);

    let visible_calendars: Option<HashSet<CalendarId>> = if query.visible_only {
        let mut stmt = conn.prepare("SELECT id FROM calendars WHERE is_visible = 1")?;
        let ids = stmt
            .query_map([], |r| r.get::<_, String>(0))?
            .collect::<Result<Vec<_>, _>>()?
            .into_iter()
            .map(parse_id)
            .collect::<StoreResult<HashSet<_>>>()?;
        Some(ids)
    } else {
        None
    };

    let mut stmt = conn.prepare(RANGE_UNION_SQL)?;
    let rows = stmt
        .query_map(params![start_ms, end_ms], |r| {
            Ok(row_to_calendar_occurrence(r))
        })?
        .collect::<Result<Vec<_>, _>>()?;

    let mut occurrences = Vec::with_capacity(rows.len());
    for row in rows {
        let occ = row?;
        if let Some(visible) = &visible_calendars
            && !visible.contains(&occ.calendar_id)
        {
            continue;
        }
        occurrences.push(occ);
    }

    occurrences.sort_by_key(|occ| (occ.occurrence_start, occ.occurrence_end, occ.event_id));
    Ok(occurrences)
}

pub fn find_calendar_conflicts_on_conn(
    conn: &Connection,
    query: &ConflictQuery,
) -> StoreResult<Vec<CalendarOccurrenceWithEvent>> {
    let occurrences = list_calendar_occurrences_on_conn(
        conn,
        &CalendarRangeQuery {
            window_start: query.window_start,
            window_end: query.window_end,
            visible_only: query.visible_only,
        },
    )?;

    let mut results = Vec::new();
    for occ in occurrences {
        if occ.is_all_day {
            continue;
        }
        if let Some(exclude_uid) = &query.exclude_ical_uid
            && occ.ical_uid == *exclude_uid
        {
            continue;
        }
        if query.exclude_declined && occ.self_rsvp_status == Some(RsvpStatus::Declined) {
            continue;
        }

        let meta: Option<(String, Option<String>, Option<String>, i64)> = conn
            .query_row(
                "SELECT ce.summary, ce.location, ce.conference_url, c.color_hex
                 FROM calendar_events ce
                 JOIN calendars c ON c.id = ce.calendar_id
                 WHERE ce.id = ?1
                   AND LOWER(ce.status) != 'cancelled'",
                [occ.event_id.to_string()],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .optional()?;

        if let Some((summary, location, conference_url, color_hex)) = meta {
            results.push(CalendarOccurrenceWithEvent {
                occurrence: occ,
                summary,
                location,
                conference_url,
                calendar_color_hex: u32::try_from(color_hex).unwrap_or(0),
            });
        }
    }

    Ok(results)
}

impl PimStore {
    pub fn list_calendar_occurrences(
        &self,
        query: &CalendarRangeQuery,
    ) -> StoreResult<Vec<CalendarOccurrence>> {
        self.read_pool()
            .with_conn(|conn| list_calendar_occurrences_on_conn(conn, query))
    }

    pub fn find_calendar_conflicts(
        &self,
        query: &ConflictQuery,
    ) -> StoreResult<Vec<CalendarOccurrenceWithEvent>> {
        self.read_pool()
            .with_conn(|conn| find_calendar_conflicts_on_conn(conn, query))
    }

    pub fn get_event_attendees(&self, event_id: EventId) -> StoreResult<Vec<EventAttendee>> {
        self.read_pool().with_conn(|conn| {
            let mut stmt = conn.prepare(
                "SELECT event_id, email, display_name, is_organizer, is_self,
                        partstat, rsvp_requested, attendee_dtstamp_ms, comment
                 FROM event_attendees
                 WHERE event_id = ?1
                 ORDER BY is_organizer DESC, email ASC",
            )?;
            let rows = stmt
                .query_map([event_id.to_string()], |r| Ok(row_to_event_attendee(r)))?
                .collect::<Result<Vec<_>, _>>()?;
            rows.into_iter().collect()
        })
    }

    pub fn get_events_by_ical_uid(
        &self,
        account_id: AccountId,
        ical_uid: &str,
    ) -> StoreResult<Vec<CalendarEvent>> {
        let uid = ical_uid.to_string();
        self.read_pool().with_conn(|conn| {
            let mut stmt = conn.prepare(
                "SELECT id, calendar_id, account_id, remote_id_or_href, remote_etag, ical_uid,
                        recurrence_id_ms, sequence, summary, description, location, conference_url,
                        start_ms, end_ms, timezone_iana, is_all_day, all_day_start_date,
                        all_day_end_date, rrule_text, rdates_json, exdates_json, status,
                        organizer_email, organizer_name, organizer_dtstamp_ms, self_rsvp_status,
                        raw_ics_relpath
                 FROM calendar_events
                 WHERE account_id = ?1 AND ical_uid = ?2
                 ORDER BY recurrence_id_ms ASC",
            )?;
            let rows = stmt
                .query_map(params![account_id.to_string(), uid], |r| {
                    Ok(row_to_calendar_event(r))
                })?
                .collect::<Result<Vec<_>, _>>()?;
            rows.into_iter().collect()
        })
    }

    pub fn get_calendar(&self, calendar_id: CalendarId) -> StoreResult<Option<Calendar>> {
        self.read_pool().with_conn(|conn| {
            conn.query_row(
                "SELECT id, account_id, remote_id_or_href, display_name, color_hex,
                        timezone_iana, is_primary, is_writable, is_visible, sync_token_or_ctag
                 FROM calendars WHERE id = ?1",
                [calendar_id.to_string()],
                |r| Ok(row_to_calendar(r)),
            )
            .optional()?
            .transpose()
        })
    }

    pub fn get_calendar_by_remote_id(
        &self,
        account_id: AccountId,
        remote_id_or_href: &str,
    ) -> StoreResult<Option<Calendar>> {
        let remote = remote_id_or_href.to_string();
        self.read_pool().with_conn(|conn| {
            conn.query_row(
                "SELECT id, account_id, remote_id_or_href, display_name, color_hex,
                        timezone_iana, is_primary, is_writable, is_visible, sync_token_or_ctag
                 FROM calendars WHERE account_id = ?1 AND remote_id_or_href = ?2",
                params![account_id.to_string(), remote],
                |r| Ok(row_to_calendar(r)),
            )
            .optional()?
            .transpose()
        })
    }

    pub fn list_calendar_events(&self, calendar_id: CalendarId) -> StoreResult<Vec<CalendarEvent>> {
        self.read_pool().with_conn(|conn| {
            let mut stmt = conn.prepare(
                "SELECT id, calendar_id, account_id, remote_id_or_href, remote_etag, ical_uid,
                        recurrence_id_ms, sequence, summary, description, location, conference_url,
                        start_ms, end_ms, timezone_iana, is_all_day, all_day_start_date,
                        all_day_end_date, rrule_text, rdates_json, exdates_json, status,
                        organizer_email, organizer_name, organizer_dtstamp_ms, self_rsvp_status,
                        raw_ics_relpath
                 FROM calendar_events
                 WHERE calendar_id = ?1
                 ORDER BY start_ms ASC, recurrence_id_ms ASC",
            )?;
            let rows = stmt
                .query_map([calendar_id.to_string()], |r| Ok(row_to_calendar_event(r)))?
                .collect::<Result<Vec<_>, _>>()?;
            rows.into_iter().collect()
        })
    }

    pub fn list_calendar_events_for_uid_in_calendar(
        &self,
        calendar_id: CalendarId,
        ical_uid: &str,
    ) -> StoreResult<Vec<CalendarEvent>> {
        let uid = ical_uid.to_string();
        self.read_pool().with_conn(|conn| {
            let mut stmt = conn.prepare(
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
            let rows = stmt
                .query_map(params![calendar_id.to_string(), uid], |r| {
                    Ok(row_to_calendar_event(r))
                })?
                .collect::<Result<Vec<_>, _>>()?;
            rows.into_iter().collect()
        })
    }

    pub fn get_calendar_event_by_remote(
        &self,
        calendar_id: CalendarId,
        remote_id_or_href: &str,
    ) -> StoreResult<Option<CalendarEvent>> {
        let remote = remote_id_or_href.to_string();
        self.read_pool().with_conn(|conn| {
            conn.query_row(
                "SELECT id, calendar_id, account_id, remote_id_or_href, remote_etag, ical_uid,
                        recurrence_id_ms, sequence, summary, description, location, conference_url,
                        start_ms, end_ms, timezone_iana, is_all_day, all_day_start_date,
                        all_day_end_date, rrule_text, rdates_json, exdates_json, status,
                        organizer_email, organizer_name, organizer_dtstamp_ms, self_rsvp_status,
                        raw_ics_relpath
                 FROM calendar_events
                 WHERE calendar_id = ?1 AND remote_id_or_href = ?2",
                params![calendar_id.to_string(), remote],
                |r| Ok(row_to_calendar_event(r)),
            )
            .optional()?
            .transpose()
        })
    }

    pub fn set_calendar_visible(
        &self,
        calendar_id: CalendarId,
        is_visible: bool,
    ) -> StoreResult<()> {
        self.writer().transact(move |tx| {
            let account_id_str: Option<String> = tx
                .query_row(
                    "SELECT account_id FROM calendars WHERE id = ?1",
                    [calendar_id.to_string()],
                    |r| r.get(0),
                )
                .optional()?;
            let Some(account_id_str) = account_id_str else {
                return Err(StoreError::NotFound {
                    kind: "calendar",
                    id: calendar_id.to_string(),
                });
            };
            tx.execute(
                "UPDATE calendars SET is_visible = ?2 WHERE id = ?1",
                params![calendar_id.to_string(), i64::from(is_visible)],
            )?;
            Ok((
                (),
                vec![DirtyEvent::CalendarChanged {
                    account_id: parse_id(account_id_str)?,
                    calendar_id,
                }],
            ))
        })
    }

    pub fn list_calendar_occurrences_with_events(
        &self,
        query: &CalendarRangeQuery,
    ) -> StoreResult<Vec<CalendarOccurrenceWithEvent>> {
        self.read_pool().with_conn(|conn| {
            find_calendar_conflicts_on_conn(
                conn,
                &ConflictQuery {
                    window_start: query.window_start,
                    window_end: query.window_end,
                    exclude_ical_uid: None,
                    exclude_declined: false,
                    visible_only: query.visible_only,
                },
            )
        })
    }

    pub fn list_invite_links_by_uid(
        &self,
        account_id: AccountId,
        ical_uid: &str,
    ) -> StoreResult<Vec<InviteLink>> {
        let uid = ical_uid.to_string();
        self.read_pool().with_conn(|conn| {
            let mut stmt = conn.prepare(
                "SELECT message_id, thread_id, account_id, itip_method, ical_uid,
                        recurrence_id_ms, sequence, snapshot_start_ms, snapshot_end_ms,
                        snapshot_summary, organizer_email, raw_invite_ics_relpath
                 FROM invite_links
                 WHERE account_id = ?1 AND ical_uid = ?2
                 ORDER BY sequence DESC, message_id DESC",
            )?;
            let rows = stmt
                .query_map(params![account_id.to_string(), uid], |r| {
                    Ok(row_to_invite_link(r))
                })?
                .collect::<Result<Vec<_>, _>>()?;
            rows.into_iter().collect()
        })
    }

    pub fn replace_calendar_events_for_full_resync(
        &self,
        account_id: AccountId,
        calendar_id: CalendarId,
        events: Vec<IngestCalendarEvent>,
        sync_token_or_ctag: Option<String>,
    ) -> StoreResult<()> {
        self.writer().transact(move |tx| {
            let cal_str = calendar_id.to_string();
            let mut retained_ids: HashSet<String> = HashSet::with_capacity(events.len());
            let mut retained_events: Vec<(EventId, String)> = Vec::with_capacity(events.len());

            for item in events {
                let persisted_id = upsert_event_and_children_tx(tx, &item)?;
                retained_ids.insert(persisted_id.to_string());
                retained_events.push((persisted_id, item.event.ical_uid));
            }

            let existing: Vec<(String, String)> = {
                let mut stmt =
                    tx.prepare("SELECT id, ical_uid FROM calendar_events WHERE calendar_id = ?1")?;
                stmt.query_map([&cal_str], |r| Ok((r.get(0)?, r.get(1)?)))?
                    .collect::<Result<Vec<_>, _>>()?
            };

            let remote_uids: HashSet<&str> = retained_events
                .iter()
                .map(|(_, uid)| uid.as_str())
                .collect();
            for (old_id, ical_uid) in existing {
                if retained_ids.contains(&old_id) {
                    continue;
                }
                let is_known_remotely = remote_uids.contains(ical_uid.as_str());
                let key = CalendarSeriesKey {
                    account_id,
                    calendar_id,
                    ical_uid,
                };
                let is_waiting_to_upload =
                    !is_known_remotely && has_pending_series_upsert_tx(tx, &key)?;
                if !is_waiting_to_upload {
                    tx.execute("DELETE FROM calendar_events WHERE id = ?1", [&old_id])?;
                }
            }

            for (event_id, ical_uid) in retained_events {
                apply_pending_calendar_overlays_tx(tx, event_id, &ical_uid)?;
            }

            tx.execute(
                "UPDATE calendars SET sync_token_or_ctag = ?2 WHERE id = ?1",
                params![cal_str, sync_token_or_ctag],
            )?;

            Ok((
                (),
                vec![DirtyEvent::CalendarChanged {
                    account_id,
                    calendar_id,
                }],
            ))
        })
    }

    pub fn replace_series_occurrences(
        &self,
        account_id: AccountId,
        calendar_id: CalendarId,
        ical_uid: &str,
        occurrences_by_event: Vec<(EventId, Vec<CalendarOccurrence>)>,
    ) -> StoreResult<()> {
        let uid = ical_uid.to_string();
        self.writer().transact(move |tx| {
            let cal_str = calendar_id.to_string();
            tx.execute(
                "DELETE FROM calendar_occurrences WHERE calendar_id = ?1 AND ical_uid = ?2",
                params![cal_str, uid],
            )?;

            let mut touched_events: BTreeSet<EventId> = BTreeSet::new();
            for (event_id, occurrences) in occurrences_by_event {
                let eid_str = event_id.to_string();
                for occ in occurrences {
                    tx.execute(
                        "INSERT INTO calendar_occurrences (
                            event_id, calendar_id, account_id, ical_uid,
                            occurrence_start_ms, occurrence_end_ms, is_all_day, self_rsvp_status
                         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                        params![
                            eid_str,
                            occ.calendar_id.to_string(),
                            occ.account_id.to_string(),
                            occ.ical_uid,
                            dt_to_ms(occ.occurrence_start),
                            dt_to_ms(occ.occurrence_end),
                            i64::from(occ.is_all_day),
                            occ.self_rsvp_status.map(RsvpStatus::as_str),
                        ],
                    )?;
                }
                touched_events.insert(event_id);
            }

            for event_id in touched_events {
                apply_pending_calendar_overlays_tx(tx, event_id, &uid)?;
            }

            Ok((
                (),
                vec![DirtyEvent::CalendarChanged {
                    account_id,
                    calendar_id,
                }],
            ))
        })
    }

    pub fn upsert_invite_links_and_correlate_threads(
        &self,
        account_id: AccountId,
        links: &[InviteLink],
    ) -> StoreResult<Vec<ThreadId>> {
        let links = links.to_vec();
        self.writer().transact(move |tx| {
            let acc_str = account_id.to_string();
            let mut touched_threads: BTreeSet<ThreadId> = BTreeSet::new();

            for link in &links {
                tx.execute(
                    "INSERT INTO invite_links (
                        message_id, thread_id, account_id, itip_method, ical_uid,
                        recurrence_id_ms, sequence, snapshot_start_ms, snapshot_end_ms,
                        snapshot_summary, organizer_email, raw_invite_ics_relpath
                     ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)
                     ON CONFLICT(message_id, ical_uid) DO UPDATE SET
                        itip_method = excluded.itip_method,
                        recurrence_id_ms = excluded.recurrence_id_ms,
                        sequence = excluded.sequence,
                        snapshot_start_ms = excluded.snapshot_start_ms,
                        snapshot_end_ms = excluded.snapshot_end_ms,
                        snapshot_summary = excluded.snapshot_summary,
                        organizer_email = excluded.organizer_email,
                        raw_invite_ics_relpath = excluded.raw_invite_ics_relpath",
                    params![
                        link.message_id.to_string(),
                        link.thread_id.to_string(),
                        acc_str,
                        link.itip_method.as_str(),
                        link.ical_uid,
                        link.recurrence_id_utc.map(dt_to_ms),
                        i64::from(link.sequence),
                        dt_to_ms(link.snapshot_start),
                        dt_to_ms(link.snapshot_end),
                        link.snapshot_summary,
                        link.organizer_email,
                        link.raw_invite_ics_relpath,
                    ],
                )?;

                let correlated_rsvp: Option<String> = tx
                    .query_row(
                        "SELECT self_rsvp_status
                         FROM calendar_events
                         WHERE account_id = ?1 AND ical_uid = ?2 AND self_rsvp_status IS NOT NULL
                         ORDER BY recurrence_id_ms IS NOT NULL ASC
                         LIMIT 1",
                        params![acc_str, link.ical_uid],
                        |r| r.get(0),
                    )
                    .optional()?;

                tx.execute(
                    "UPDATE threads
                     SET has_calendar_invite = 1,
                         invite_rsvp_status = COALESCE(?2, invite_rsvp_status)
                     WHERE id = ?1",
                    params![link.thread_id.to_string(), correlated_rsvp],
                )?;
                touched_threads.insert(link.thread_id);
            }

            let thread_ids: Vec<ThreadId> = touched_threads.into_iter().collect();
            let dirty = if thread_ids.is_empty() {
                Vec::new()
            } else {
                vec![DirtyEvent::ThreadsChanged {
                    account_id,
                    thread_ids: thread_ids.clone(),
                }]
            };
            Ok((thread_ids, dirty))
        })
    }

    /// Shows what is known now about an event on the conversations that invite to it.
    pub fn sync_threads_rsvp_for_ical_uid(
        &self,
        account_id: AccountId,
        ical_uid: &str,
    ) -> StoreResult<Vec<ThreadId>> {
        let uid = ical_uid.to_string();
        self.writer().transact(move |tx| {
            let acc_str = account_id.to_string();
            let thread_id_strs: Vec<String> = {
                let mut stmt = tx.prepare(
                    "SELECT DISTINCT thread_id FROM invite_links
                     WHERE account_id = ?1 AND ical_uid = ?2",
                )?;
                stmt.query_map(params![acc_str, uid], |r| r.get(0))?
                    .collect::<Result<Vec<_>, _>>()?
            };

            let mut thread_ids = Vec::with_capacity(thread_id_strs.len());
            for tid_str in thread_id_strs {
                let rsvp = known_rsvp_of_thread(tx, &tid_str)?;
                tx.execute(
                    "UPDATE threads
                     SET has_calendar_invite = 1,
                         invite_rsvp_status = COALESCE(?2, invite_rsvp_status)
                     WHERE id = ?1",
                    params![tid_str, rsvp],
                )?;
                thread_ids.push(parse_id(tid_str)?);
            }

            let dirty = if thread_ids.is_empty() {
                Vec::new()
            } else {
                vec![DirtyEvent::ThreadsChanged {
                    account_id,
                    thread_ids: thread_ids.clone(),
                }]
            };
            Ok((thread_ids, dirty))
        })
    }

    pub fn complete_calendar_mutation_with_receipt(
        &self,
        mutation_id: MutationId,
        remote_id_or_href: Option<String>,
        new_etag: Option<String>,
    ) -> StoreResult<()> {
        self.writer().transact(move |tx| {
            let mid_str = mutation_id.to_string();
            let row: Option<(String, String, String)> = tx
                .query_row(
                    "SELECT account_id, target_entity_id, op_json FROM calendar_outbox WHERE id = ?1",
                    [&mid_str],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .optional()?;

            let Some((acc_str, target_id, op_json)) = row else {
                return Err(StoreError::NotFound {
                    kind: "calendar_outbox",
                    id: mid_str,
                });
            };

            let account_id: AccountId = parse_id(acc_str)?;
            let op: CalendarOutboxOp = parse_json(&op_json)?;
            let mut dirty = Vec::new();
            tx.execute("DELETE FROM calendar_outbox WHERE id = ?1", [&mid_str])?;

            match op {
                CalendarOutboxOp::UpsertEvent {
                    calendar_id,
                    event_id,
                    ..
                } => {
                    let ical_uid: Option<String> = tx
                        .query_row(
                            "SELECT ical_uid FROM calendar_events WHERE id = ?1",
                            [event_id.to_string()],
                            |r| r.get(0),
                        )
                        .optional()?;
                    let key = CalendarSeriesKey {
                        account_id,
                        calendar_id,
                        ical_uid: ical_uid.unwrap_or(target_id),
                    };
                    complete_series_upsert_tx(
                        tx,
                        &key,
                        remote_id_or_href.as_deref(),
                        new_etag.as_deref(),
                    )?;
                    dirty.push(DirtyEvent::CalendarChanged {
                        account_id,
                        calendar_id,
                    });
                }
                CalendarOutboxOp::DeleteEvent {
                    calendar_id,
                    remote_id_or_href,
                    ..
                } => {
                    let ical_uid: Option<String> = tx
                        .query_row(
                            "SELECT ical_uid FROM calendar_events
                             WHERE calendar_id = ?1
                               AND (id = ?2 OR ical_uid = ?2
                                    OR (remote_id_or_href = ?3 AND ?3 != ''))
                             LIMIT 1",
                            params![calendar_id.to_string(), target_id, remote_id_or_href],
                            |r| r.get(0),
                        )
                        .optional()?;
                    if let Some(ical_uid) = ical_uid {
                        let key = CalendarSeriesKey {
                            account_id,
                            calendar_id,
                            ical_uid,
                        };
                        complete_series_deletion_tx(tx, &key)?;
                    }
                    dirty.push(DirtyEvent::CalendarChanged {
                        account_id,
                        calendar_id,
                    });
                }
                CalendarOutboxOp::RespondToInvite {
                    calendar_id,
                    ical_uid,
                    ..
                } => {
                    let key = CalendarSeriesKey {
                        account_id,
                        calendar_id,
                        ical_uid,
                    };
                    complete_series_upsert_tx(
                        tx,
                        &key,
                        remote_id_or_href.as_deref(),
                        new_etag.as_deref(),
                    )?;
                    dirty.push(DirtyEvent::CalendarChanged {
                        account_id,
                        calendar_id,
                    });
                }
            }

            Ok(((), dirty))
        })
    }
}

pub(crate) fn upsert_event_and_children_tx(
    tx: &Transaction<'_>,
    item: &IngestCalendarEvent,
) -> StoreResult<EventId> {
    let ev = &item.event;
    let cal_id = ev.calendar_id.to_string();
    let rec_ms = ev.recurrence_id_utc.map(dt_to_ms);

    let existing_id: Option<String> = match rec_ms {
        None => tx
            .query_row(
                "SELECT id FROM calendar_events
                 WHERE calendar_id = ?1 AND ical_uid = ?2 AND recurrence_id_ms IS NULL",
                params![cal_id, ev.ical_uid],
                |r| r.get(0),
            )
            .optional()?,
        Some(ms) => tx
            .query_row(
                "SELECT id FROM calendar_events
                 WHERE calendar_id = ?1 AND ical_uid = ?2 AND recurrence_id_ms = ?3",
                params![cal_id, ev.ical_uid, ms],
                |r| r.get(0),
            )
            .optional()?,
    };

    let target_id = match existing_id {
        Some(id_str) => parse_id(id_str)?,
        None => ev.id,
    };
    let eid_str = target_id.to_string();

    let rdates_ms: Vec<i64> = ev.rdates_utc.iter().copied().map(dt_to_ms).collect();
    let exdates_ms: Vec<i64> = ev.exdates_utc.iter().copied().map(dt_to_ms).collect();
    let organizer_email = ev.organizer.as_ref().map(|o| o.email.as_str());
    let organizer_name = ev.organizer.as_ref().and_then(|o| o.name.as_deref());

    tx.execute(
        "INSERT INTO calendar_events (
            id, calendar_id, account_id, remote_id_or_href, remote_etag, ical_uid,
            recurrence_id_ms, sequence, summary, description, location, conference_url,
            start_ms, end_ms, timezone_iana, is_all_day, all_day_start_date,
            all_day_end_date, rrule_text, rdates_json, exdates_json, status,
            organizer_email, organizer_name, organizer_dtstamp_ms, self_rsvp_status,
            raw_ics_relpath
         ) VALUES (
            ?1, ?2, ?3, ?4, ?5, ?6,
            ?7, ?8, ?9, ?10, ?11, ?12,
            ?13, ?14, ?15, ?16, ?17,
            ?18, ?19, ?20, ?21, ?22,
            ?23, ?24, ?25, ?26, ?27
         )
         ON CONFLICT(id) DO UPDATE SET
            remote_id_or_href = excluded.remote_id_or_href,
            remote_etag = excluded.remote_etag,
            sequence = excluded.sequence,
            summary = excluded.summary,
            description = excluded.description,
            location = excluded.location,
            conference_url = excluded.conference_url,
            start_ms = excluded.start_ms,
            end_ms = excluded.end_ms,
            timezone_iana = excluded.timezone_iana,
            is_all_day = excluded.is_all_day,
            all_day_start_date = excluded.all_day_start_date,
            all_day_end_date = excluded.all_day_end_date,
            rrule_text = excluded.rrule_text,
            rdates_json = excluded.rdates_json,
            exdates_json = excluded.exdates_json,
            status = excluded.status,
            organizer_email = excluded.organizer_email,
            organizer_name = excluded.organizer_name,
            organizer_dtstamp_ms = excluded.organizer_dtstamp_ms,
            self_rsvp_status = excluded.self_rsvp_status,
            raw_ics_relpath = COALESCE(excluded.raw_ics_relpath, calendar_events.raw_ics_relpath)",
        params![
            eid_str,
            cal_id,
            ev.account_id.to_string(),
            ev.remote_id_or_href,
            ev.remote_etag,
            ev.ical_uid,
            rec_ms,
            i64::from(ev.sequence),
            ev.summary,
            ev.description,
            ev.location,
            ev.conference_url,
            dt_to_ms(ev.start_utc),
            dt_to_ms(ev.end_utc),
            ev.timezone_iana,
            i64::from(ev.is_all_day),
            format_naive_date_opt(ev.all_day_start_date),
            format_naive_date_opt(ev.all_day_end_date),
            ev.rrule,
            serde_json::to_string(&rdates_ms)?,
            serde_json::to_string(&exdates_ms)?,
            ev.status.as_str(),
            organizer_email,
            organizer_name,
            ev.organizer_dtstamp_utc.map(dt_to_ms),
            ev.self_rsvp.map(RsvpStatus::as_str),
            ev.raw_ics_relpath,
        ],
    )?;

    tx.execute(
        "DELETE FROM event_attendees WHERE event_id = ?1",
        [&eid_str],
    )?;
    for att in &item.attendees {
        tx.execute(
            "INSERT INTO event_attendees (
                event_id, email, display_name, is_organizer, is_self,
                partstat, rsvp_requested, attendee_dtstamp_ms, comment
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            params![
                eid_str,
                att.email,
                att.display_name,
                i64::from(att.is_organizer),
                i64::from(att.is_self),
                att.partstat.as_str(),
                i64::from(att.rsvp_requested),
                att.attendee_dtstamp_utc.map(dt_to_ms),
                att.comment,
            ],
        )?;
    }

    tx.execute(
        "DELETE FROM calendar_occurrences WHERE event_id = ?1",
        [&eid_str],
    )?;
    for occ in &item.occurrences {
        tx.execute(
            "INSERT INTO calendar_occurrences (
                event_id, calendar_id, account_id, ical_uid,
                occurrence_start_ms, occurrence_end_ms, is_all_day, self_rsvp_status
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![
                eid_str,
                occ.calendar_id.to_string(),
                occ.account_id.to_string(),
                occ.ical_uid,
                dt_to_ms(occ.occurrence_start),
                dt_to_ms(occ.occurrence_end),
                i64::from(occ.is_all_day),
                occ.self_rsvp_status.map(RsvpStatus::as_str),
            ],
        )?;
    }

    Ok(target_id)
}
