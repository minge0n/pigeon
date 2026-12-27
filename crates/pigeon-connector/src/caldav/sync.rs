use std::collections::{BTreeSet, HashMap};

use chrono::{DateTime, Utc};
use libdav::names;
use pigeon_core::ical::{ParsedIcalEvent, normalize_timezone_iana, parse_icalendar};
use pigeon_core::itip::{
    AttendeeIdentitySet, BuiltImipEmail, ImipReplyEmailRequest, ItipReplyRequest,
    apply_series_change_to_ics, build_guest_notice_email, build_imip_reply_email, build_itip_reply,
    guest_notices, merge_request_into_ics, patch_ics_rsvp, upsert_event_into_ics,
};
use pigeon_core::model::{
    AccountId, Calendar, CalendarCapabilities, CalendarDeltaItem, CalendarEvent, CalendarId,
    CalendarMutationReceipt, CalendarOutboxOp, CalendarSeriesChange, CalendarSyncCursor,
    EmailAddress, EventAttendee, EventId, MutationId, RecurrenceScope, RemoteCalendar, RsvpStatus,
};
use pigeon_store::InviteKey;

use crate::caldav::client::{CalDavTransport, FoundCalendar};
use crate::caldav::xml::parse_apple_color_hex;
use crate::caldav::{CalDavStoreExt, ImipMailOutboxPort};
use crate::driver::{
    CalendarDeltaApplyReport, CalendarExpansionWindow, ConnectorError, SyncBatchSink, VecBatchSink,
};

pub fn found_calendar_to_remote_calendar(
    found: &FoundCalendar,
    is_primary: bool,
) -> RemoteCalendar {
    let coll = &found.collection;
    let display_name = coll
        .properties
        .iter()
        .find(|(prop, _)| *prop == &names::DISPLAY_NAME)
        .and_then(|(_, val)| val.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
        .unwrap_or_else(|| coll.href.clone());

    let color_hex = coll
        .properties
        .iter()
        .find(|(prop, _)| *prop == &names::CALENDAR_COLOUR)
        .and_then(|(_, val)| val.as_deref())
        .and_then(parse_apple_color_hex)
        .unwrap_or(0x0078D4);

    RemoteCalendar {
        remote_id_or_href: coll.href.clone(),
        display_name,
        color_hex,
        timezone_iana: "UTC".to_string(),
        is_primary,
        is_writable: found.is_writable,
    }
}

#[allow(clippy::too_many_arguments)]
pub async fn pull_calendar_delta(
    transport: &CalDavTransport,
    store: Option<&dyn CalDavStoreExt>,
    account_id: AccountId,
    calendar_id: CalendarId,
    calendar_href: &str,
    identity: &AttendeeIdentitySet,
    supports_sync_collection: bool,
    cursor: Option<&CalendarSyncCursor>,
    sink: &mut dyn SyncBatchSink<CalendarDeltaItem>,
) -> Result<CalendarSyncCursor, ConnectorError> {
    let use_sync_collection = match cursor {
        Some(CalendarSyncCursor::SyncToken { .. }) => true,
        Some(CalendarSyncCursor::CTag { .. }) => false,
        Some(CalendarSyncCursor::None) | None => supports_sync_collection,
    };

    if use_sync_collection {
        let token = match cursor {
            Some(CalendarSyncCursor::SyncToken { token }) => Some(token.as_str()),
            _ => None,
        };
        match pull_via_sync_collection(
            transport,
            account_id,
            calendar_id,
            calendar_href,
            identity,
            token,
            sink,
        )
        .await
        {
            Ok(next) => return Ok(next),
            Err(ConnectorError::Permanent(_)) if token.is_none() => {}
            Err(err) => return Err(err),
        }
    }

    pull_via_ctag_etag(
        transport,
        store,
        account_id,
        calendar_id,
        calendar_href,
        identity,
        cursor,
        sink,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn pull_via_sync_collection(
    transport: &CalDavTransport,
    account_id: AccountId,
    calendar_id: CalendarId,
    calendar_href: &str,
    identity: &AttendeeIdentitySet,
    sync_token: Option<&str>,
    sink: &mut dyn SyncBatchSink<CalendarDeltaItem>,
) -> Result<CalendarSyncCursor, ConnectorError> {
    let resp = transport.sync_collection(calendar_href, sync_token).await?;

    let mut delta_items = Vec::new();
    for deleted_href in resp.deleted {
        delta_items.push(CalendarDeltaItem::EventDeleted {
            remote_id_or_href: deleted_href,
            ical_uid: None,
        });
    }

    let changed_hrefs: Vec<String> = resp.changed.into_iter().map(|r| r.href).collect();
    if !changed_hrefs.is_empty() {
        let fetched = transport
            .get_calendar_resources(calendar_href, &changed_hrefs)
            .await?;
        for resource in fetched {
            match resource.content {
                Ok(content) => {
                    append_parsed_resource_deltas(
                        account_id,
                        calendar_id,
                        &resource.href,
                        Some(content.etag),
                        &content.data,
                        identity,
                        &mut delta_items,
                    );
                }
                Err(status) if status == http::StatusCode::NOT_FOUND => {
                    delta_items.push(CalendarDeltaItem::EventDeleted {
                        remote_id_or_href: resource.href,
                        ical_uid: None,
                    });
                }
                Err(_) => {}
            }
        }
    }

    if !delta_items.is_empty() {
        sink.push_batch(delta_items).await?;
    }

    Ok(CalendarSyncCursor::SyncToken {
        token: resp.new_sync_token,
    })
}

#[allow(clippy::too_many_arguments)]
async fn pull_via_ctag_etag(
    transport: &CalDavTransport,
    store: Option<&dyn CalDavStoreExt>,
    account_id: AccountId,
    calendar_id: CalendarId,
    calendar_href: &str,
    identity: &AttendeeIdentitySet,
    cursor: Option<&CalendarSyncCursor>,
    sink: &mut dyn SyncBatchSink<CalendarDeltaItem>,
) -> Result<CalendarSyncCursor, ConnectorError> {
    let prev_ctag = match cursor {
        Some(CalendarSyncCursor::CTag { ctag }) if !ctag.is_empty() => Some(ctag.as_str()),
        _ => None,
    };

    let meta = transport.fetch_calendar_meta(calendar_href).await.ok();
    let remote_ctag = meta.and_then(|m| m.ctag);

    if let (Some(prev), Some(curr)) = (prev_ctag, remote_ctag.as_deref())
        && prev == curr
    {
        return Ok(CalendarSyncCursor::CTag {
            ctag: curr.to_string(),
        });
    }

    let listed = transport.list_resources(calendar_href).await?;
    let local_etags: HashMap<String, Option<String>> = match store {
        Some(s) => s.list_local_calendar_etags(calendar_id).await?,
        None => HashMap::new(),
    };

    let mut remote_hrefs: BTreeSet<String> = BTreeSet::new();
    let mut hrefs_to_fetch: Vec<String> = Vec::new();

    for res in listed {
        if res.resource_type.is_collection {
            continue;
        }
        let is_calendar_item = res
            .content_type
            .as_deref()
            .is_none_or(|ct| ct.to_ascii_lowercase().contains("text/calendar"))
            || res.href.ends_with(".ics");
        if !is_calendar_item {
            continue;
        }
        remote_hrefs.insert(res.href.clone());
        let unchanged = local_etags
            .get(&res.href)
            .is_some_and(|local_etag| local_etag.is_some() && *local_etag == res.etag);
        if !unchanged {
            hrefs_to_fetch.push(res.href);
        }
    }

    let mut delta_items = Vec::new();
    for local_href in local_etags.keys() {
        if !remote_hrefs.contains(local_href) {
            delta_items.push(CalendarDeltaItem::EventDeleted {
                remote_id_or_href: local_href.clone(),
                ical_uid: None,
            });
        }
    }

    if !hrefs_to_fetch.is_empty() {
        let fetched = transport
            .get_calendar_resources(calendar_href, &hrefs_to_fetch)
            .await?;
        for resource in fetched {
            if let Ok(content) = resource.content {
                append_parsed_resource_deltas(
                    account_id,
                    calendar_id,
                    &resource.href,
                    Some(content.etag),
                    &content.data,
                    identity,
                    &mut delta_items,
                );
            }
        }
    }

    if !delta_items.is_empty() {
        sink.push_batch(delta_items).await?;
    }

    match remote_ctag {
        Some(ctag) => Ok(CalendarSyncCursor::CTag { ctag }),
        None => Ok(CalendarSyncCursor::None),
    }
}

#[allow(clippy::too_many_arguments)]
pub async fn sync_calendar_with_recovery(
    transport: &CalDavTransport,
    store: &dyn CalDavStoreExt,
    account_id: AccountId,
    calendar_href: &str,
    identity: &AttendeeIdentitySet,
    supports_sync_collection: bool,
    window: CalendarExpansionWindow,
) -> Result<CalendarDeltaApplyReport, ConnectorError> {
    let calendar = store
        .get_calendar_by_remote_id(account_id, calendar_href)
        .await?
        .ok_or_else(|| {
            ConnectorError::Permanent(format!("calendar {calendar_href} not found in local store"))
        })?;

    let initial_cursor = calendar.sync_token_or_ctag.clone().map(|tok| {
        if supports_sync_collection {
            CalendarSyncCursor::SyncToken { token: tok }
        } else {
            CalendarSyncCursor::CTag { ctag: tok }
        }
    });

    let mut sink = VecBatchSink::new();
    match pull_calendar_delta(
        transport,
        Some(store),
        account_id,
        calendar.id,
        calendar_href,
        identity,
        supports_sync_collection,
        initial_cursor.as_ref(),
        &mut sink,
    )
    .await
    {
        Ok(next_cursor) => {
            let full_replace = initial_cursor.is_none();
            let items = sink.into_items();
            if !full_replace && items.is_empty() && initial_cursor.as_ref() == Some(&next_cursor) {
                return Ok(CalendarDeltaApplyReport {
                    calendar_id: calendar.id,
                    upserted_events: 0,
                    deleted_events: 0,
                    expanded_occurrences: 0,
                    correlated_threads: Vec::new(),
                });
            }
            let report = store
                .apply_calendar_delta(
                    account_id,
                    calendar.id,
                    items,
                    Some(next_cursor),
                    full_replace,
                    window,
                )
                .await?;
            Ok(report)
        }
        Err(ConnectorError::CursorExpired(_)) => {
            let mut full_sink = VecBatchSink::new();
            let next_cursor = pull_calendar_delta(
                transport,
                Some(store),
                account_id,
                calendar.id,
                calendar_href,
                identity,
                supports_sync_collection,
                None,
                &mut full_sink,
            )
            .await?;
            let report = store
                .apply_calendar_delta(
                    account_id,
                    calendar.id,
                    full_sink.into_items(),
                    Some(next_cursor),
                    true,
                    window,
                )
                .await?;
            Ok(report)
        }
        Err(err) => Err(err),
    }
}

/// Sends one queued calendar change to the server, and queues the mail that goes with it.
pub struct ChangeSender<'a> {
    pub transport: &'a CalDavTransport,
    pub store: &'a dyn CalDavStoreExt,
    pub imip_outbox: Option<&'a dyn ImipMailOutboxPort>,
    pub identity: &'a AttendeeIdentitySet,
    pub capabilities: &'a CalendarCapabilities,
    pub retry_once_on_412: bool,
    pub account_id: AccountId,
    pub mutation_id: MutationId,
    pub now: DateTime<Utc>,
}

impl ChangeSender<'_> {
    pub async fn send(
        &self,
        op: &CalendarOutboxOp,
    ) -> Result<CalendarMutationReceipt, ConnectorError> {
        let calendar_id = match op {
            CalendarOutboxOp::UpsertEvent { calendar_id, .. }
            | CalendarOutboxOp::DeleteEvent { calendar_id, .. }
            | CalendarOutboxOp::RespondToInvite { calendar_id, .. } => *calendar_id,
        };
        let calendar = self.store.get_calendar(calendar_id).await?.ok_or_else(|| {
            ConnectorError::Permanent(format!("calendar {calendar_id} not found"))
        })?;
        if !calendar.is_writable {
            return Err(ConnectorError::Permanent(
                "this calendar is read-only".to_string(),
            ));
        }

        match op {
            CalendarOutboxOp::UpsertEvent {
                event_id,
                expected_etag,
                change,
                ..
            } => {
                let event = self
                    .store
                    .get_calendar_event(*event_id)
                    .await?
                    .ok_or_else(|| {
                        ConnectorError::Permanent(format!("calendar event {event_id} not found"))
                    })?;
                let expected_etag = expected_etag.as_deref();
                match change {
                    Some(change) => {
                        let upload = SeriesUpload {
                            sender: self,
                            calendar: &calendar,
                            event: &event,
                            change,
                        };
                        upload.send(expected_etag).await
                    }
                    None => {
                        self.upload_whole_event(&calendar, &event, expected_etag)
                            .await
                    }
                }
            }
            CalendarOutboxOp::DeleteEvent {
                remote_id_or_href,
                expected_etag,
                cancelled,
                ..
            } => {
                let receipt = CalendarMutationReceipt {
                    remote_id_or_href: remote_id_or_href.clone(),
                    new_etag: None,
                };
                if is_unsynced_remote_id(remote_id_or_href) {
                    return Ok(receipt);
                }
                self.delete(&calendar, remote_id_or_href, expected_etag.as_deref())
                    .await?;
                let deletion = CalendarSeriesChange {
                    prior: cancelled.clone(),
                    pending: Vec::new(),
                };
                self.notify_guests(&deletion, None).await?;
                Ok(receipt)
            }
            CalendarOutboxOp::RespondToInvite {
                ical_uid,
                scope,
                response,
                comment,
                ..
            } => {
                self.respond_to_invite(&calendar, ical_uid, *scope, *response, comment.as_deref())
                    .await
            }
        }
    }

    /// Changes queued by builds that did not record what was edited yet.
    async fn upload_whole_event(
        &self,
        calendar: &Calendar,
        event: &CalendarEvent,
        expected_etag: Option<&str>,
    ) -> Result<CalendarMutationReceipt, ConnectorError> {
        let attendees = self.store.get_event_attendees(event.id).await?;
        let existing_raw_ics = match &event.raw_ics_relpath {
            Some(relpath) => self.store.read_ics_blob(relpath).await.ok(),
            None => None,
        };
        let ics_body =
            upsert_event_into_ics(existing_raw_ics.as_deref(), event, &attendees, self.now)
                .map_err(|e| {
                    ConnectorError::Permanent(format!("failed to serialize event .ics: {e}"))
                })?;

        if is_unsynced_remote_id(&event.remote_id_or_href) {
            let target_href = join_calendar_href(
                &calendar.remote_id_or_href,
                &sanitize_uid_for_href(&event.ical_uid),
            );
            let new_etag = self
                .transport
                .put_create(&target_href, ics_body.clone())
                .await?;
            let _ = self.store.store_ics_blob(event.account_id, &ics_body).await;
            return Ok(CalendarMutationReceipt {
                remote_id_or_href: target_href,
                new_etag,
            });
        }

        let target_href = event.remote_id_or_href.clone();
        let etag = expected_etag
            .or(event.remote_etag.as_deref())
            .unwrap_or("*");
        let uploaded = self
            .transport
            .put_update(&target_href, ics_body.clone(), etag)
            .await;
        let (new_etag, saved_ics) = match uploaded {
            Ok(new_etag) => (new_etag, ics_body),
            Err(ConnectorError::Conflict412(_)) if self.retry_once_on_412 => {
                let (fresh_ics, fresh_etag) = fetch_single_remote_ics(
                    self.transport,
                    &calendar.remote_id_or_href,
                    &target_href,
                )
                .await?;
                let merged_ics =
                    upsert_event_into_ics(Some(&fresh_ics), event, &attendees, self.now).map_err(
                        |e| {
                            ConnectorError::Permanent(format!(
                                "failed to re-merge event .ics after 412: {e}"
                            ))
                        },
                    )?;
                let new_etag = self
                    .transport
                    .put_update(&target_href, merged_ics.clone(), &fresh_etag)
                    .await?;
                (new_etag, merged_ics)
            }
            Err(err) => return Err(err),
        };
        let _ = self
            .store
            .store_ics_blob(event.account_id, &saved_ics)
            .await;
        Ok(CalendarMutationReceipt {
            remote_id_or_href: target_href,
            new_etag,
        })
    }

    async fn delete(
        &self,
        calendar: &Calendar,
        href: &str,
        expected_etag: Option<&str>,
    ) -> Result<(), ConnectorError> {
        match self.transport.delete_resource(href, expected_etag).await {
            Err(ConnectorError::Conflict412(_)) if self.retry_once_on_412 => {
                let (_, fresh_etag) =
                    fetch_single_remote_ics(self.transport, &calendar.remote_id_or_href, href)
                        .await?;
                self.transport
                    .delete_resource(href, Some(&fresh_etag))
                    .await
            }
            deleted => deleted,
        }
    }

    /// Mails the guests what changed. A server with RFC 6638 `calendar-auto-schedule` did that
    /// itself when it took the change.
    async fn notify_guests(
        &self,
        change: &CalendarSeriesChange,
        saved_ics: Option<&str>,
    ) -> Result<(), ConnectorError> {
        if self.capabilities.supports_caldav_auto_schedule {
            return Ok(());
        }
        let notices = guest_notices(change, saved_ics, self.identity, self.now).map_err(|e| {
            ConnectorError::Permanent(format!("failed to build the mail to the guests: {e}"))
        })?;
        for (index, notice) in notices.iter().enumerate() {
            let email =
                build_guest_notice_email(notice, &self.sender(), self.message_id(index), self.now)
                    .map_err(|e| {
                        ConnectorError::Permanent(format!("failed to build RFC 6047 mail: {e}"))
                    })?;
            self.queue_mail(&email).await?;
        }
        Ok(())
    }

    fn sender(&self) -> EmailAddress {
        EmailAddress::new(
            self.identity.display_name.clone(),
            self.identity.primary_email.clone(),
        )
    }

    /// The same change always gets the same id, so running it again queues no second mail.
    fn message_id(&self, index: usize) -> String {
        let domain = self
            .identity
            .primary_email
            .rsplit_once('@')
            .map_or("local", |(_, domain)| domain)
            .to_ascii_lowercase();
        format!("<{}.{index}@pigeon.{domain}>", self.mutation_id)
    }

    async fn queue_mail(&self, email: &BuiltImipEmail) -> Result<(), ConnectorError> {
        let outbox = self.imip_outbox.ok_or_else(|| {
            ConnectorError::Permanent(
                "ImipMailOutboxPort is required when calendar-auto-schedule is unavailable"
                    .to_string(),
            )
        })?;
        outbox
            .enqueue_imip_email(self.account_id, self.sender(), email, self.now)
            .await?;
        Ok(())
    }

    async fn respond_to_invite(
        &self,
        calendar: &Calendar,
        ical_uid: &str,
        scope: RecurrenceScope,
        response: RsvpStatus,
        comment: Option<&str>,
    ) -> Result<CalendarMutationReceipt, ConnectorError> {
        let mut local_events = self
            .store
            .get_events_by_ical_uid(self.account_id, ical_uid)
            .await?;
        local_events.retain(|event| event.calendar_id == calendar.id);
        let saved = local_events
            .iter()
            .find(|event| !is_unsynced_remote_id(&event.remote_id_or_href));
        let requests = self.newest_requests(ical_uid, scope).await?;

        let (href, new_etag, source_ics, final_ics) = match saved {
            Some(event) => {
                let href = event.remote_id_or_href.clone();
                let cached_ics = match &event.raw_ics_relpath {
                    Some(relpath) => self.store.read_ics_blob(relpath).await.ok(),
                    None => None,
                };
                let uploaded = match (cached_ics, &event.remote_etag) {
                    (Some(cached_ics), Some(etag)) => {
                        let source = with_requests(cached_ics, &requests)?;
                        let patched = self.answered(&source, scope, response, comment)?;
                        self.transport
                            .put_update(&href, patched.clone(), etag)
                            .await
                            .map(|new_etag| (new_etag, source, patched))
                    }
                    _ => Err(ConnectorError::Conflict412(
                        "the version on the server is not known".to_string(),
                    )),
                };
                let (new_etag, source, patched) = match uploaded {
                    Err(ConnectorError::Conflict412(_)) if self.retry_once_on_412 => {
                        let (fresh_ics, fresh_etag) = fetch_single_remote_ics(
                            self.transport,
                            &calendar.remote_id_or_href,
                            &href,
                        )
                        .await?;
                        let source = with_requests(fresh_ics, &requests)?;
                        let patched = self.answered(&source, scope, response, comment)?;
                        let new_etag = self
                            .transport
                            .put_update(&href, patched.clone(), &fresh_etag)
                            .await?;
                        (new_etag, source, patched)
                    }
                    uploaded => uploaded?,
                };
                (href, new_etag, source, patched)
            }
            None => {
                let emailed = match (requests.split_first(), local_events.first()) {
                    (Some((oldest, newer)), _) => with_requests(oldest.clone(), newer)?,
                    (None, Some(event)) if let Some(relpath) = &event.raw_ics_relpath => {
                        self.store.read_ics_blob(relpath).await?
                    }
                    _ => {
                        return Err(ConnectorError::Permanent(format!(
                            "no local calendar event or email invite found for UID {ical_uid}"
                        )));
                    }
                };
                let patched = self.answered(&emailed, scope, response, comment)?;
                let href = join_calendar_href(
                    &calendar.remote_id_or_href,
                    &sanitize_uid_for_href(ical_uid),
                );
                let new_etag = self.transport.put_create(&href, patched.clone()).await?;
                (href, new_etag, emailed, patched)
            }
        };

        self.store
            .record_series_ics(self.account_id, calendar.id, ical_uid, &final_ics)
            .await?;

        // RFC 6638 dual-path RSVP: emit SMTP METHOD:REPLY only when the server does NOT auto-schedule.
        if !self.capabilities.supports_caldav_auto_schedule {
            let reply = build_itip_reply(&ItipReplyRequest {
                source_ics: &source_ics,
                identity: self.identity,
                scope,
                response,
                comment,
                dtstamp_utc: self.now,
                prodid: None,
            })
            .map_err(|e| {
                ConnectorError::Permanent(format!("failed to build RFC 5546 METHOD:REPLY: {e}"))
            })?;

            let built_email = build_imip_reply_email(&ImipReplyEmailRequest {
                reply: &reply,
                from: self.sender(),
                response,
                comment,
                in_reply_to: None,
                references: Vec::new(),
                message_id: Some(self.message_id(0)),
                date: self.now,
            })
            .map_err(|e| {
                ConnectorError::Permanent(format!("failed to build RFC 6047 iMIP email: {e}"))
            })?;

            self.queue_mail(&built_email).await?;
        }

        Ok(CalendarMutationReceipt {
            remote_id_or_href: href,
            new_etag,
        })
    }

    /// The newest `REQUEST` for the series, and then the one for the answered occurrence. Mail can
    /// be ahead of the calendar: on a server that does not schedule, nobody but the user's own
    /// apps puts an update in the user's copy of the event.
    async fn newest_requests(
        &self,
        ical_uid: &str,
        scope: RecurrenceScope,
    ) -> Result<Vec<String>, ConnectorError> {
        let mut recurrence_ids = vec![None];
        if let RecurrenceScope::SingleOccurrence { recurrence_id_utc } = scope {
            recurrence_ids.push(Some(recurrence_id_utc));
        }
        let mut requests = Vec::new();
        for recurrence_id_utc in recurrence_ids {
            let key = InviteKey {
                account_id: self.account_id,
                ical_uid: ical_uid.to_string(),
                recurrence_id_utc,
            };
            if let Some(relpath) = self.store.find_invite_ics_relpath(&key).await? {
                requests.push(self.store.read_ics_blob(&relpath).await?);
            }
        }
        Ok(requests)
    }

    fn answered(
        &self,
        ics: &str,
        scope: RecurrenceScope,
        response: RsvpStatus,
        comment: Option<&str>,
    ) -> Result<String, ConnectorError> {
        patch_ics_rsvp(ics, self.identity, scope, response, comment, self.now, true)
            .map(|patched| patched.raw_ics)
            .map_err(|e| ConnectorError::Permanent(format!("failed to patch .ics PARTSTAT: {e}")))
    }
}

fn with_requests(own_ics: String, requests: &[String]) -> Result<String, ConnectorError> {
    requests.iter().try_fold(own_ics, |ics, request| {
        merge_request_into_ics(&ics, request).map_err(|e| {
            ConnectorError::Permanent(format!(
                "failed to update the event from the invitation: {e}"
            ))
        })
    })
}

/// Uploads one local edit of a calendar resource.
struct SeriesUpload<'a> {
    sender: &'a ChangeSender<'a>,
    calendar: &'a Calendar,
    event: &'a CalendarEvent,
    change: &'a CalendarSeriesChange,
}

impl SeriesUpload<'_> {
    async fn send(
        &self,
        expected_etag: Option<&str>,
    ) -> Result<CalendarMutationReceipt, ConnectorError> {
        let transport = self.sender.transport;
        let merges_on_conflict = self.sender.retry_once_on_412;
        let cached_ics = match &self.event.raw_ics_relpath {
            Some(relpath) => self.sender.store.read_ics_blob(relpath).await.ok(),
            None => None,
        };

        if is_unsynced_remote_id(&self.event.remote_id_or_href) {
            let href = join_calendar_href(
                &self.calendar.remote_id_or_href,
                &sanitize_uid_for_href(&self.event.ical_uid),
            );
            let body = self.edited(cached_ics.as_deref())?;
            return match transport.put_create(&href, body.clone()).await {
                Ok(new_etag) => self.finish(href, new_etag, &body).await,
                Err(ConnectorError::Conflict412(_)) if merges_on_conflict => {
                    self.merge_into_remote(href).await
                }
                Err(err) => Err(err),
            };
        }

        let href = self.event.remote_id_or_href.clone();
        let etag = self.event.remote_etag.as_deref().or(expected_etag);
        let (Some(cached_ics), Some(etag)) = (cached_ics, etag) else {
            return self.merge_into_remote(href).await;
        };
        let body = self.edited(Some(&cached_ics))?;
        match transport.put_update(&href, body.clone(), etag).await {
            Ok(new_etag) => self.finish(href, new_etag, &body).await,
            Err(ConnectorError::Conflict412(_)) if merges_on_conflict => {
                self.merge_into_remote(href).await
            }
            Err(err) => Err(err),
        }
    }

    fn edited(&self, current_ics: Option<&str>) -> Result<String, ConnectorError> {
        apply_series_change_to_ics(current_ics, self.change, self.sender.now).map_err(|e| {
            ConnectorError::Permanent(format!("failed to apply the edit to the event .ics: {e}"))
        })
    }

    async fn merge_into_remote(
        &self,
        href: String,
    ) -> Result<CalendarMutationReceipt, ConnectorError> {
        let transport = self.sender.transport;
        let (remote_ics, remote_etag) =
            fetch_single_remote_ics(transport, &self.calendar.remote_id_or_href, &href).await?;
        let body = self.edited(Some(&remote_ics))?;
        // Servers without `sync-collection` reveal foreign edits only through a changed ETag.
        let keeps_etag = self.sender.capabilities.supports_sync_token;
        let new_etag = transport
            .put_update(&href, body.clone(), &remote_etag)
            .await?
            .filter(|_| keeps_etag);
        self.finish(href, new_etag, &body).await
    }

    async fn finish(
        &self,
        remote_id_or_href: String,
        new_etag: Option<String>,
        body: &str,
    ) -> Result<CalendarMutationReceipt, ConnectorError> {
        self.sender
            .store
            .record_series_ics(
                self.event.account_id,
                self.event.calendar_id,
                &self.event.ical_uid,
                body,
            )
            .await?;
        self.sender.notify_guests(self.change, Some(body)).await?;
        Ok(CalendarMutationReceipt {
            remote_id_or_href,
            new_etag,
        })
    }
}

fn is_unsynced_remote_id(remote_id: &str) -> bool {
    let trimmed = remote_id.trim();
    trimmed.is_empty() || trimmed.starts_with("local-ev-")
}

async fn fetch_single_remote_ics(
    transport: &CalDavTransport,
    calendar_href: &str,
    resource_href: &str,
) -> Result<(String, String), ConnectorError> {
    let fetched = transport
        .get_calendar_resources(calendar_href, &[resource_href.to_string()])
        .await?;
    let resource = fetched
        .into_iter()
        .find(|r| r.href == resource_href)
        .ok_or_else(|| {
            ConnectorError::Permanent(format!(
                "CalDAV server did not return resource {resource_href} on re-fetch"
            ))
        })?;
    let content = resource.content.map_err(|status| {
        ConnectorError::Permanent(format!(
            "CalDAV re-fetch of {resource_href} returned status {status}"
        ))
    })?;
    Ok((content.data, content.etag))
}

pub fn parsed_event_to_model(
    parsed: &ParsedIcalEvent,
    account_id: AccountId,
    calendar_id: CalendarId,
    remote_href: &str,
    remote_etag: Option<String>,
    identity: &AttendeeIdentitySet,
) -> (CalendarEvent, Vec<EventAttendee>) {
    let event_id = EventId::new_v7();
    let organizer_email = parsed.organizer.as_ref().map(|o| o.normalized_email());

    let mut self_rsvp: Option<RsvpStatus> = None;
    let attendees: Vec<EventAttendee> = parsed
        .attendees
        .iter()
        .map(|att| {
            let is_self = identity.matches_address(&att.email);
            if is_self {
                self_rsvp = Some(att.partstat);
            }
            let is_organizer = organizer_email
                .as_deref()
                .is_some_and(|org| org.eq_ignore_ascii_case(&att.email));
            EventAttendee {
                event_id,
                email: att.email.clone(),
                display_name: att.display_name.clone(),
                is_organizer,
                is_self,
                partstat: att.partstat,
                rsvp_requested: att.rsvp_requested,
                // Without an answer there is no reply to compare the first one with.
                attendee_dtstamp_utc: parsed
                    .dtstamp_utc
                    .filter(|_| att.partstat != RsvpStatus::NeedsAction),
                comment: None,
            }
        })
        .collect();

    let event = CalendarEvent {
        id: event_id,
        calendar_id,
        account_id,
        remote_id_or_href: remote_href.to_string(),
        remote_etag,
        ical_uid: parsed.uid.clone(),
        recurrence_id_utc: parsed.recurrence_id_utc,
        sequence: parsed.sequence,
        summary: parsed.summary.clone(),
        description: parsed.description.clone(),
        location: parsed.location.clone(),
        conference_url: parsed.conference_url.clone(),
        start_utc: parsed.start_utc,
        end_utc: parsed.end_utc,
        timezone_iana: normalize_timezone_iana(Some(&parsed.timezone_iana), "UTC"),
        is_all_day: parsed.is_all_day,
        all_day_start_date: parsed.all_day_start_date,
        all_day_end_date: parsed.all_day_end_date,
        rrule: parsed.rrule.clone(),
        rdates_utc: parsed.rdates_utc.clone(),
        exdates_utc: parsed.exdates_utc.clone(),
        status: parsed.status,
        organizer: parsed.organizer.clone(),
        organizer_dtstamp_utc: parsed.dtstamp_utc,
        self_rsvp,
        raw_ics_relpath: None,
    };

    (event, attendees)
}

fn append_parsed_resource_deltas(
    account_id: AccountId,
    calendar_id: CalendarId,
    href: &str,
    etag: Option<String>,
    raw_ics: &str,
    identity: &AttendeeIdentitySet,
    out: &mut Vec<CalendarDeltaItem>,
) {
    let Ok(doc) = parse_icalendar(raw_ics) else {
        return;
    };

    for parsed in &doc.events {
        let (event, attendees) = parsed_event_to_model(
            parsed,
            account_id,
            calendar_id,
            href,
            etag.clone(),
            identity,
        );
        out.push(CalendarDeltaItem::EventUpserted {
            event: Box::new(event),
            attendees,
            raw_ics: Some(raw_ics.to_string()),
        });
    }
}

pub fn sanitize_uid_for_href(uid: &str) -> String {
    let cleaned: String = uid
        .trim()
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || matches!(ch, '-' | '.') {
                ch
            } else {
                '_'
            }
        })
        .collect();
    let stem = if cleaned.is_empty() {
        "event".to_string()
    } else {
        cleaned
    };
    if stem.ends_with(".ics") {
        stem
    } else {
        format!("{stem}.ics")
    }
}

fn join_calendar_href(calendar_href: &str, filename: &str) -> String {
    let base = calendar_href.trim_end_matches('/');
    format!("{base}/{filename}")
}
