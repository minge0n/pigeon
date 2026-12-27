use std::collections::{BTreeMap, BTreeSet, HashMap};

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use pigeon_core::ical::{expand_events_in_window, parse_icalendar};
use pigeon_core::model::{
    AccountId, Calendar, CalendarDeltaItem, CalendarEvent, CalendarId, CalendarMutationReceipt,
    CalendarOccurrence, CalendarOutboxMutation, CalendarSyncCursor, EventAttendee, EventId,
    InviteLink, ItipMethod, MessageId, MutationId, RemoteCalendar, ThreadId,
};
use pigeon_store::{
    CalendarRangeQuery, CalendarSyncBatch, ConflictQuery, IngestCalendarEvent, PimStore, StoreError,
};

use crate::driver::{
    CalendarConflictItem, CalendarDeltaApplyReport, CalendarExpansionWindow, CalendarStorePort,
    PortError,
};

fn map_store_err(err: StoreError) -> PortError {
    match err {
        StoreError::NotFound { kind, id } => PortError::NotFound(format!("{kind} {id}")),
        other => PortError::Storage(other.to_string()),
    }
}

fn map_join_err(err: tokio::task::JoinError) -> PortError {
    PortError::Storage(format!("blocking calendar store task failed: {err}"))
}

fn cursor_to_token(cursor: Option<CalendarSyncCursor>) -> Option<String> {
    match cursor {
        Some(CalendarSyncCursor::SyncToken { token }) => Some(token),
        Some(CalendarSyncCursor::CTag { ctag }) => Some(ctag),
        Some(CalendarSyncCursor::None) | None => None,
    }
}

#[derive(Clone)]
pub struct PimStoreCalendarAdapter {
    store: PimStore,
}

impl PimStoreCalendarAdapter {
    pub fn new(store: PimStore) -> Self {
        Self { store }
    }

    pub fn store(&self) -> &PimStore {
        &self.store
    }
}

#[async_trait]
impl CalendarStorePort for PimStoreCalendarAdapter {
    async fn upsert_calendars(
        &self,
        account_id: AccountId,
        calendars: Vec<RemoteCalendar>,
    ) -> Result<Vec<Calendar>, PortError> {
        let store = self.store.clone();
        tokio::task::spawn_blocking(move || {
            let existing: HashMap<String, Calendar> = store
                .list_calendars(Some(account_id))
                .map_err(map_store_err)?
                .into_iter()
                .map(|cal| (cal.remote_id_or_href.clone(), cal))
                .collect();

            let mapped: Vec<Calendar> = calendars
                .into_iter()
                .map(|remote| {
                    let prev = existing.get(&remote.remote_id_or_href);
                    Calendar {
                        id: prev.map(|c| c.id).unwrap_or_else(CalendarId::new_v7),
                        account_id,
                        remote_id_or_href: remote.remote_id_or_href,
                        display_name: remote.display_name,
                        color_hex: remote.color_hex,
                        timezone_iana: remote.timezone_iana,
                        is_primary: remote.is_primary,
                        is_writable: remote.is_writable,
                        is_visible: prev.map(|c| c.is_visible).unwrap_or(true),
                        sync_token_or_ctag: prev.and_then(|c| c.sync_token_or_ctag.clone()),
                    }
                })
                .collect();

            store
                .apply_calendar_sync_batch(
                    account_id,
                    CalendarSyncBatch {
                        calendars: mapped,
                        ..Default::default()
                    },
                )
                .map_err(map_store_err)?;

            store
                .list_calendars(Some(account_id))
                .map_err(map_store_err)
        })
        .await
        .map_err(map_join_err)?
    }

    async fn list_calendars(&self, account_id: AccountId) -> Result<Vec<Calendar>, PortError> {
        let store = self.store.clone();
        tokio::task::spawn_blocking(move || {
            store
                .list_calendars(Some(account_id))
                .map_err(map_store_err)
        })
        .await
        .map_err(map_join_err)?
    }

    async fn get_calendar(&self, calendar_id: CalendarId) -> Result<Option<Calendar>, PortError> {
        let store = self.store.clone();
        tokio::task::spawn_blocking(move || store.get_calendar(calendar_id).map_err(map_store_err))
            .await
            .map_err(map_join_err)?
    }

    async fn get_calendar_by_remote_id(
        &self,
        account_id: AccountId,
        remote_id_or_href: &str,
    ) -> Result<Option<Calendar>, PortError> {
        let store = self.store.clone();
        let remote = remote_id_or_href.to_string();
        tokio::task::spawn_blocking(move || {
            store
                .get_calendar_by_remote_id(account_id, &remote)
                .map_err(map_store_err)
        })
        .await
        .map_err(map_join_err)?
    }

    async fn get_calendar_event(
        &self,
        event_id: EventId,
    ) -> Result<Option<CalendarEvent>, PortError> {
        let store = self.store.clone();
        tokio::task::spawn_blocking(move || {
            store.get_calendar_event(event_id).map_err(map_store_err)
        })
        .await
        .map_err(map_join_err)?
    }

    async fn get_calendar_event_by_remote(
        &self,
        calendar_id: CalendarId,
        remote_id_or_href: &str,
    ) -> Result<Option<CalendarEvent>, PortError> {
        let store = self.store.clone();
        let remote = remote_id_or_href.to_string();
        tokio::task::spawn_blocking(move || {
            store
                .get_calendar_event_by_remote(calendar_id, &remote)
                .map_err(map_store_err)
        })
        .await
        .map_err(map_join_err)?
    }

    async fn get_events_by_ical_uid(
        &self,
        account_id: AccountId,
        ical_uid: &str,
    ) -> Result<Vec<CalendarEvent>, PortError> {
        let store = self.store.clone();
        let uid = ical_uid.to_string();
        tokio::task::spawn_blocking(move || {
            store
                .get_events_by_ical_uid(account_id, &uid)
                .map_err(map_store_err)
        })
        .await
        .map_err(map_join_err)?
    }

    async fn get_event_attendees(
        &self,
        event_id: EventId,
    ) -> Result<Vec<EventAttendee>, PortError> {
        let store = self.store.clone();
        tokio::task::spawn_blocking(move || {
            store.get_event_attendees(event_id).map_err(map_store_err)
        })
        .await
        .map_err(map_join_err)?
    }

    async fn apply_calendar_delta(
        &self,
        account_id: AccountId,
        calendar_id: CalendarId,
        items: Vec<CalendarDeltaItem>,
        next_cursor: Option<CalendarSyncCursor>,
        full_replace: bool,
        window: CalendarExpansionWindow,
    ) -> Result<CalendarDeltaApplyReport, PortError> {
        let store = self.store.clone();
        tokio::task::spawn_blocking(move || {
            apply_calendar_delta_blocking(
                &store,
                account_id,
                calendar_id,
                items,
                next_cursor,
                full_replace,
                window,
            )
        })
        .await
        .map_err(map_join_err)?
    }

    async fn correlate_inbound_ics_message(
        &self,
        account_id: AccountId,
        message_id: MessageId,
        thread_id: ThreadId,
        raw_ics: &str,
    ) -> Result<Vec<InviteLink>, PortError> {
        let store = self.store.clone();
        let raw_ics = raw_ics.to_string();
        tokio::task::spawn_blocking(move || {
            let parsed = parse_icalendar(&raw_ics)
                .map_err(|err| PortError::Storage(format!("invalid inbound .ics: {err}")))?;
            let stored = store
                .blobs()
                .write_ics(account_id, &raw_ics)
                .map_err(map_store_err)?;
            let method = parsed.method.unwrap_or(ItipMethod::Request);
            let links: Vec<InviteLink> = parsed
                .events
                .iter()
                .map(|ev| {
                    ev.to_invite_link(
                        method,
                        message_id,
                        thread_id,
                        account_id,
                        stored.relpath.clone(),
                    )
                })
                .collect();

            store
                .upsert_invite_links_and_correlate_threads(account_id, &links)
                .map_err(map_store_err)?;

            Ok(links)
        })
        .await
        .map_err(map_join_err)?
    }

    async fn list_calendar_occurrences(
        &self,
        window_start: DateTime<Utc>,
        window_end: DateTime<Utc>,
        visible_only: bool,
    ) -> Result<Vec<CalendarOccurrence>, PortError> {
        let store = self.store.clone();
        tokio::task::spawn_blocking(move || {
            store
                .list_calendar_occurrences(&CalendarRangeQuery {
                    window_start,
                    window_end,
                    visible_only,
                })
                .map_err(map_store_err)
        })
        .await
        .map_err(map_join_err)?
    }

    async fn find_calendar_conflicts(
        &self,
        window_start: DateTime<Utc>,
        window_end: DateTime<Utc>,
        exclude_ical_uid: Option<String>,
        exclude_declined: bool,
        visible_only: bool,
    ) -> Result<Vec<CalendarConflictItem>, PortError> {
        let store = self.store.clone();
        tokio::task::spawn_blocking(move || {
            let hits = store
                .find_calendar_conflicts(&ConflictQuery {
                    window_start,
                    window_end,
                    exclude_ical_uid,
                    exclude_declined,
                    visible_only,
                })
                .map_err(map_store_err)?;
            Ok(hits
                .into_iter()
                .map(|item| CalendarConflictItem {
                    occurrence: item.occurrence,
                    summary: item.summary,
                    location: item.location,
                    conference_url: item.conference_url,
                    calendar_color_hex: item.calendar_color_hex,
                })
                .collect())
        })
        .await
        .map_err(map_join_err)?
    }

    async fn claim_next_calendar_mutation(
        &self,
        account_id: AccountId,
        now: DateTime<Utc>,
    ) -> Result<Option<CalendarOutboxMutation>, PortError> {
        let store = self.store.clone();
        tokio::task::spawn_blocking(move || {
            store
                .claim_next_calendar_mutation(account_id, now)
                .map_err(map_store_err)
        })
        .await
        .map_err(map_join_err)?
    }

    async fn complete_calendar_mutation(
        &self,
        mutation_id: MutationId,
        receipt: &CalendarMutationReceipt,
    ) -> Result<(), PortError> {
        let store = self.store.clone();
        let remote_id =
            (!receipt.remote_id_or_href.is_empty()).then(|| receipt.remote_id_or_href.clone());
        let new_etag = receipt.new_etag.clone();
        tokio::task::spawn_blocking(move || {
            store
                .complete_calendar_mutation_with_receipt(mutation_id, remote_id, new_etag)
                .map_err(map_store_err)
        })
        .await
        .map_err(map_join_err)?
    }

    async fn schedule_calendar_mutation_retry(
        &self,
        mutation_id: MutationId,
        error: &str,
        next_retry_at: DateTime<Utc>,
    ) -> Result<(), PortError> {
        let store = self.store.clone();
        let error = error.to_string();
        tokio::task::spawn_blocking(move || {
            store
                .fail_calendar_mutation_with_backoff(mutation_id, error, next_retry_at)
                .map_err(map_store_err)
        })
        .await
        .map_err(map_join_err)?
    }

    async fn pause_calendar_mutation(
        &self,
        mutation_id: MutationId,
        retry_at: DateTime<Utc>,
        reason: &str,
    ) -> Result<(), PortError> {
        let store = self.store.clone();
        let reason = reason.to_string();
        tokio::task::spawn_blocking(move || {
            store
                .pause_calendar_mutation(mutation_id, retry_at, reason)
                .map_err(map_store_err)
        })
        .await
        .map_err(map_join_err)?
    }

    async fn rollback_calendar_mutation(
        &self,
        mutation_id: MutationId,
        reason: &str,
    ) -> Result<(), PortError> {
        let store = self.store.clone();
        let reason = reason.to_string();
        tokio::task::spawn_blocking(move || {
            store
                .rollback_calendar_mutation(mutation_id, reason)
                .map_err(map_store_err)
        })
        .await
        .map_err(map_join_err)?
    }

    async fn read_ics_blob(&self, relpath: &str) -> Result<String, PortError> {
        let store = self.store.clone();
        let relpath = relpath.to_string();
        tokio::task::spawn_blocking(move || {
            store
                .blobs()
                .read_ics(&relpath, None)
                .map_err(map_store_err)
        })
        .await
        .map_err(map_join_err)?
    }
}

pub(crate) fn apply_calendar_delta_blocking(
    store: &PimStore,
    account_id: AccountId,
    calendar_id: CalendarId,
    items: Vec<CalendarDeltaItem>,
    next_cursor: Option<CalendarSyncCursor>,
    full_replace: bool,
    window: CalendarExpansionWindow,
) -> Result<CalendarDeltaApplyReport, PortError> {
    // Only a server sync moves the cursor, and only a server sync brings whole resources. An
    // emailed invitation can hold a single occurrence of a series.
    let brings_whole_resources = next_cursor.is_some();
    let mut prepared_upserts: Vec<(CalendarEvent, Vec<EventAttendee>)> = Vec::new();
    let mut deleted_remotes: Vec<(String, Option<String>)> = Vec::new();

    for item in items {
        match item {
            CalendarDeltaItem::EventUpserted {
                event,
                mut attendees,
                raw_ics,
            } => {
                let mut ev = *event;
                ev.account_id = account_id;
                ev.calendar_id = calendar_id;
                if let Some(ics_text) = raw_ics
                    && (brings_whole_resources || ev.remote_id_or_href.is_empty())
                {
                    let stored = store
                        .blobs()
                        .write_ics(account_id, &ics_text)
                        .map_err(map_store_err)?;
                    ev.raw_ics_relpath = Some(stored.relpath);
                }
                for att in &mut attendees {
                    att.event_id = ev.id;
                }
                prepared_upserts.push((ev, attendees));
            }
            CalendarDeltaItem::EventDeleted {
                remote_id_or_href,
                ical_uid,
            } => {
                deleted_remotes.push((remote_id_or_href, ical_uid));
            }
        }
    }

    let upserted_events = prepared_upserts.len();
    let deleted_events = deleted_remotes.len();
    let sync_token = cursor_to_token(next_cursor);

    if full_replace {
        let events_only: Vec<CalendarEvent> =
            prepared_upserts.iter().map(|(e, _)| e.clone()).collect();
        let expanded = expand_events_in_window(
            &events_only,
            window.window_start,
            window.window_end,
            window.display_tz,
        )
        .map_err(|err| PortError::Storage(format!("recurrence expansion failed: {err}")))?;

        let expanded_occurrences = expanded.len();
        let mut occs_by_event: HashMap<EventId, Vec<CalendarOccurrence>> = HashMap::new();
        for occ in expanded {
            occs_by_event.entry(occ.event_id).or_default().push(occ);
        }

        let mut uids: BTreeSet<String> = BTreeSet::new();
        let mut ingest_items = Vec::with_capacity(prepared_upserts.len());
        for (ev, attendees) in prepared_upserts {
            uids.insert(ev.ical_uid.clone());
            let occurrences = occs_by_event.remove(&ev.id).unwrap_or_default();
            ingest_items.push(IngestCalendarEvent {
                event: ev,
                attendees,
                occurrences,
            });
        }

        store
            .replace_calendar_events_for_full_resync(
                account_id,
                calendar_id,
                ingest_items,
                sync_token,
            )
            .map_err(map_store_err)?;

        let mut correlated = BTreeSet::new();
        for uid in uids {
            let threads = store
                .sync_threads_rsvp_for_ical_uid(account_id, &uid)
                .map_err(map_store_err)?;
            correlated.extend(threads);
        }

        return Ok(CalendarDeltaApplyReport {
            calendar_id,
            upserted_events,
            deleted_events,
            expanded_occurrences,
            correlated_threads: correlated.into_iter().collect(),
        });
    }

    let mut touched_uids: BTreeSet<String> = BTreeSet::new();
    let mut batch_deletes = Vec::with_capacity(deleted_remotes.len());

    for (remote_id, opt_uid) in deleted_remotes {
        if let Some(uid) = opt_uid {
            touched_uids.insert(uid);
        } else if let Some(existing) = store
            .get_calendar_event_by_remote(calendar_id, &remote_id)
            .map_err(map_store_err)?
        {
            touched_uids.insert(existing.ical_uid);
        }
        batch_deletes.push((calendar_id, remote_id));
    }

    let mut batch_upserts = Vec::with_capacity(prepared_upserts.len());
    let mut members_by_uid: BTreeMap<String, Vec<Option<DateTime<Utc>>>> = BTreeMap::new();
    for (ev, attendees) in prepared_upserts {
        touched_uids.insert(ev.ical_uid.clone());
        members_by_uid
            .entry(ev.ical_uid.clone())
            .or_default()
            .push(ev.recurrence_id_utc);
        batch_upserts.push(IngestCalendarEvent {
            event: ev,
            attendees,
            occurrences: Vec::new(),
        });
    }

    if brings_whole_resources {
        for (uid, recurrence_ids) in members_by_uid {
            store
                .retain_series_members(calendar_id, &uid, recurrence_ids)
                .map_err(map_store_err)?;
        }
    }

    let updated_calendar_cursors = sync_token
        .map(|tok| vec![(calendar_id, Some(tok))])
        .unwrap_or_default();

    store
        .apply_calendar_sync_batch(
            account_id,
            CalendarSyncBatch {
                calendars: Vec::new(),
                upserted_events: batch_upserts,
                deleted_remote_ids_or_hrefs: batch_deletes,
                updated_calendar_cursors,
            },
        )
        .map_err(map_store_err)?;

    let mut expanded_occurrences = 0usize;
    let mut correlated = BTreeSet::new();

    for uid in touched_uids {
        let series_events = store
            .list_calendar_events_for_uid_in_calendar(calendar_id, &uid)
            .map_err(map_store_err)?;

        let expanded = expand_events_in_window(
            &series_events,
            window.window_start,
            window.window_end,
            window.display_tz,
        )
        .map_err(|err| PortError::Storage(format!("recurrence expansion failed: {err}")))?;
        expanded_occurrences += expanded.len();

        let mut grouped: BTreeMap<EventId, Vec<CalendarOccurrence>> = BTreeMap::new();
        for occ in expanded {
            grouped.entry(occ.event_id).or_default().push(occ);
        }
        let occs_by_event: Vec<(EventId, Vec<CalendarOccurrence>)> = grouped.into_iter().collect();

        store
            .replace_series_occurrences(account_id, calendar_id, &uid, occs_by_event)
            .map_err(map_store_err)?;

        let threads = store
            .sync_threads_rsvp_for_ical_uid(account_id, &uid)
            .map_err(map_store_err)?;
        correlated.extend(threads);
    }

    Ok(CalendarDeltaApplyReport {
        calendar_id,
        upserted_events,
        deleted_events,
        expanded_occurrences,
        correlated_threads: correlated.into_iter().collect(),
    })
}
