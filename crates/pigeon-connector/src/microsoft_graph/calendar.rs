use std::collections::{BTreeSet, HashMap};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use chrono::{DateTime, Duration as ChronoDuration, NaiveDate, NaiveDateTime, TimeZone, Utc};
use pigeon_core::email_ast::html_to_plain_text;
use pigeon_core::ical::{Tz, normalize_timezone_iana};
use pigeon_core::model::{
    AccountId, Calendar, CalendarCapabilities, CalendarDeltaItem, CalendarEvent, CalendarId,
    CalendarMutationReceipt, CalendarOutboxMutation, CalendarOutboxOp, CalendarSeriesChange,
    CalendarSyncCursor, EmailAddress, EventAttendee, EventId, EventStatus, RecurrenceScope,
    RemoteCalendar, RsvpStatus, normalize_text_nfc,
};
use serde::{Deserialize, Serialize};
use url::form_urlencoded;

use crate::caldav::{CalDavStoreExt, CalendarDrain, ImipMailOutboxPort};
use crate::driver::{
    CalendarDeltaApplyReport, CalendarExpansionWindow, CalendarSyncDriver, ConnectorError,
    SyncBatchSink, VecBatchSink,
};
use crate::google_cal_oauth::BearerTokenProvider;
use crate::microsoft_graph::mail::GraphPagedList;
use crate::microsoft_graph::oauth::MICROSOFT_GRAPH_BASE_URL;
use crate::microsoft_graph::{GraphHttpClient, percent_encode_segment};

const CALENDAR_UTC_HEADERS: [(&str, &str); 1] = [("Prefer", "outlook.timezone=\"UTC\"")];
const CALENDAR_RETRY_MS: u64 = 1_000;

#[derive(Clone)]
pub struct MicrosoftGraphCalendarConfig {
    pub account_email: String,
    pub display_name: Option<String>,
    pub graph_base_url: String,
    pub token_source: Arc<dyn BearerTokenProvider>,
    pub max_inline_retry_wait: Option<Duration>,
}

impl MicrosoftGraphCalendarConfig {
    pub fn new(
        account_email: impl Into<String>,
        token_source: Arc<dyn BearerTokenProvider>,
    ) -> Self {
        Self {
            account_email: account_email.into(),
            display_name: None,
            graph_base_url: MICROSOFT_GRAPH_BASE_URL.to_string(),
            token_source,
            max_inline_retry_wait: None,
        }
    }

    pub fn with_base_url(mut self, base_url: impl Into<String>) -> Self {
        self.graph_base_url = base_url.into();
        self
    }

    pub fn with_display_name(mut self, display_name: Option<String>) -> Self {
        self.display_name = display_name;
        self
    }

    pub fn with_max_inline_retry_wait(mut self, max_wait: Duration) -> Self {
        self.max_inline_retry_wait = Some(max_wait);
        self
    }
}

pub struct MicrosoftGraphCalendarConnector {
    account_id: AccountId,
    self_email: String,
    client: GraphHttpClient,
    capabilities: CalendarCapabilities,
}

impl MicrosoftGraphCalendarConnector {
    pub fn new(
        config: MicrosoftGraphCalendarConfig,
        account_id: AccountId,
    ) -> Result<Self, ConnectorError> {
        let mut client =
            GraphHttpClient::new(config.graph_base_url, Arc::clone(&config.token_source))?;
        if let Some(max_wait) = config.max_inline_retry_wait {
            client = client.with_max_inline_retry_wait(max_wait);
        }
        Ok(Self {
            account_id,
            self_email: config.account_email,
            client,
            capabilities: CalendarCapabilities::microsoft_graph_default(),
        })
    }

    pub async fn sync_all_calendars(
        &mut self,
        store: &dyn CalDavStoreExt,
        window: CalendarExpansionWindow,
    ) -> Result<Vec<CalendarDeltaApplyReport>, ConnectorError> {
        let _ = store
            .save_calendar_capabilities(self.account_id, &self.capabilities)
            .await;

        let remote_calendars = self.list_calendars().await?;
        let persisted = store
            .upsert_calendars(self.account_id, remote_calendars)
            .await?;

        let mut reports = Vec::with_capacity(persisted.len());
        for cal in persisted {
            let report = self.sync_calendar_with_store(store, &cal, window).await?;
            reports.push(report);
        }
        Ok(reports)
    }

    async fn sync_calendar_with_store(
        &mut self,
        store: &dyn CalDavStoreExt,
        calendar: &Calendar,
        window: CalendarExpansionWindow,
    ) -> Result<CalendarDeltaApplyReport, ConnectorError> {
        let cursor = calendar
            .sync_token_or_ctag
            .as_deref()
            .filter(|tok| !tok.trim().is_empty())
            .map(|tok| CalendarSyncCursor::SyncToken {
                token: tok.to_string(),
            });

        let mut sink = VecBatchSink::new();
        let (next_cursor, full_replace) = match self
            .pull_calendar_events_with_mode(
                calendar.id,
                &calendar.remote_id_or_href,
                cursor.as_ref(),
                &mut sink,
            )
            .await
        {
            Ok(result) => result,
            Err(ConnectorError::CursorExpired(_)) => {
                sink = VecBatchSink::new();
                let (fresh_cursor, _) = self
                    .pull_calendar_events_with_mode(
                        calendar.id,
                        &calendar.remote_id_or_href,
                        None,
                        &mut sink,
                    )
                    .await?;
                (fresh_cursor, true)
            }
            Err(err) => return Err(err),
        };

        let report = store
            .apply_calendar_delta(
                self.account_id,
                calendar.id,
                sink.into_items(),
                Some(next_cursor),
                full_replace,
                window,
            )
            .await?;
        Ok(report)
    }

    async fn pull_calendar_events_with_mode(
        &self,
        calendar_id: CalendarId,
        remote_calendar_id: &str,
        cursor: Option<&CalendarSyncCursor>,
        sink: &mut dyn SyncBatchSink<CalendarDeltaItem>,
    ) -> Result<(CalendarSyncCursor, bool), ConnectorError> {
        let encoded_cal = percent_encode_segment(remote_calendar_id);
        let stored_delta = match cursor {
            Some(CalendarSyncCursor::SyncToken { token })
                if token.starts_with("http://") || token.starts_with("https://") =>
            {
                Some(token.clone())
            }
            _ => None,
        };
        let is_incremental = stored_delta.is_some();
        let initial_url = stored_delta
            .unwrap_or_else(|| format!("/me/calendars/{encoded_cal}/events/delta?$top=100"));

        let mut next_url = Some(initial_url);
        let mut final_delta_link: Option<String> = None;
        let mut delta_items = Vec::new();
        let mut fallback_full_list = false;

        while let Some(url) = next_url {
            let page: GraphPagedList<GraphEvent> =
                match self.client.get_json(&url, &CALENDAR_UTC_HEADERS).await {
                    Ok(page) => page,
                    Err(ConnectorError::Permanent(_)) if !is_incremental && !fallback_full_list => {
                        fallback_full_list = true;
                        let list_url = format!("/me/calendars/{encoded_cal}/events?$top=100");
                        self.client
                            .get_json(&list_url, &CALENDAR_UTC_HEADERS)
                            .await?
                    }
                    Err(err) => return Err(err),
                };

            for ev in page.value {
                if ev.removed.is_some() {
                    delta_items.push(CalendarDeltaItem::EventDeleted {
                        remote_id_or_href: ev.id,
                        ical_uid: ev.i_cal_u_id,
                    });
                    continue;
                }
                if ev
                    .event_type
                    .as_deref()
                    .is_some_and(|kind| kind.eq_ignore_ascii_case("occurrence"))
                {
                    continue;
                }
                if let Some((event, attendees, raw_ics)) =
                    graph_event_to_model(&ev, self.account_id, calendar_id, &self.self_email)
                {
                    delta_items.push(CalendarDeltaItem::EventUpserted {
                        event: Box::new(event),
                        attendees,
                        raw_ics,
                    });
                }
            }

            if let Some(delta_link) = page.delta_link {
                final_delta_link = Some(delta_link);
                break;
            }
            next_url = page.next_link;
        }

        if !delta_items.is_empty() {
            sink.push_batch(delta_items).await?;
        }

        let next_cursor = match final_delta_link {
            Some(token) => CalendarSyncCursor::SyncToken { token },
            None => CalendarSyncCursor::None,
        };
        Ok((next_cursor, !is_incremental))
    }

    pub async fn drain_calendar_outbox(
        &mut self,
        store: &dyn CalDavStoreExt,
        _imip_outbox: Option<&dyn ImipMailOutboxPort>,
        now: DateTime<Utc>,
        max_attempts: u32,
    ) -> Result<CalendarDrain, ConnectorError> {
        let mut drained = CalendarDrain::default();
        while let Some(mutation) = store
            .claim_next_calendar_mutation(self.account_id, now)
            .await?
        {
            let err = match self.send_mutation(store, &mutation).await {
                Ok(receipt) => {
                    store
                        .complete_calendar_mutation(mutation.id, &receipt)
                        .await?;
                    drained.processed += 1;
                    continue;
                }
                Err(err) => err,
            };
            if err.is_transient() {
                drained.interrupted_by = Some((mutation.id, err));
                break;
            }
            let can_pass = matches!(
                err,
                ConnectorError::Refused(_) | ConnectorError::AuthRevoked(_)
            );
            if can_pass && mutation.attempts < max_attempts {
                let backoff_ms = CALENDAR_RETRY_MS << mutation.attempts.min(6);
                let retry_at = now + ChronoDuration::milliseconds(backoff_ms as i64);
                store
                    .schedule_calendar_mutation_retry(mutation.id, &err.to_string(), retry_at)
                    .await?;
                break;
            }
            store
                .rollback_calendar_mutation(mutation.id, &err.to_string())
                .await?;
            drained.processed += 1;
        }
        Ok(drained)
    }

    async fn send_mutation(
        &self,
        store: &dyn CalDavStoreExt,
        mutation: &CalendarOutboxMutation,
    ) -> Result<CalendarMutationReceipt, ConnectorError> {
        match &mutation.op {
            CalendarOutboxOp::UpsertEvent {
                calendar_id,
                event_id,
                change,
                ..
            } => {
                let calendar = store.get_calendar(*calendar_id).await?.ok_or_else(|| {
                    ConnectorError::Permanent(format!("calendar {calendar_id} not found"))
                })?;
                if !calendar.is_writable {
                    return Err(ConnectorError::Permanent(
                        "calendar is read-only".to_string(),
                    ));
                }
                self.send_upsert_event(store, &calendar, *event_id, change.as_deref())
                    .await
            }
            CalendarOutboxOp::DeleteEvent {
                calendar_id,
                remote_id_or_href,
                ..
            } => {
                let calendar = store.get_calendar(*calendar_id).await?.ok_or_else(|| {
                    ConnectorError::Permanent(format!("calendar {calendar_id} not found"))
                })?;
                if !calendar.is_writable {
                    return Err(ConnectorError::Permanent(
                        "calendar is read-only".to_string(),
                    ));
                }
                if !is_unsynced_remote_id(remote_id_or_href) {
                    let encoded = percent_encode_segment(remote_id_or_href);
                    self.client
                        .delete_allowing_not_found(&format!("/me/events/{encoded}"), &[])
                        .await?;
                }
                Ok(CalendarMutationReceipt {
                    remote_id_or_href: remote_id_or_href.clone(),
                    new_etag: None,
                })
            }
            CalendarOutboxOp::RespondToInvite {
                calendar_id,
                ical_uid,
                scope,
                response,
                comment,
                ..
            } => {
                self.send_rsvp(
                    store,
                    *calendar_id,
                    ical_uid,
                    *scope,
                    *response,
                    comment.as_deref(),
                )
                .await
            }
        }
    }

    async fn send_upsert_event(
        &self,
        store: &dyn CalDavStoreExt,
        calendar: &Calendar,
        event_id: EventId,
        change: Option<&CalendarSeriesChange>,
    ) -> Result<CalendarMutationReceipt, ConnectorError> {
        if let Some(change) = change {
            let prior_exdates: BTreeSet<DateTime<Utc>> = change
                .prior
                .iter()
                .filter(|member| member.event.recurrence_id_utc.is_none())
                .flat_map(|member| member.event.exdates_utc.iter().copied())
                .collect();
            let pending_master = change
                .pending
                .iter()
                .find(|member| member.event.recurrence_id_utc.is_none());

            if let Some(master) = pending_master
                && !is_unsynced_remote_id(&master.event.remote_id_or_href)
            {
                let added_exdates: Vec<DateTime<Utc>> = master
                    .event
                    .exdates_utc
                    .iter()
                    .copied()
                    .filter(|dt| !prior_exdates.contains(dt))
                    .collect();
                if !added_exdates.is_empty() {
                    for exdate in added_exdates {
                        if let Some(instance_id) = self
                            .find_occurrence_instance_id(&master.event.remote_id_or_href, exdate)
                            .await?
                        {
                            let encoded = percent_encode_segment(&instance_id);
                            self.client
                                .delete_allowing_not_found(&format!("/me/events/{encoded}"), &[])
                                .await?;
                        }
                    }
                    return Ok(CalendarMutationReceipt {
                        remote_id_or_href: master.event.remote_id_or_href.clone(),
                        new_etag: master.event.remote_etag.clone(),
                    });
                }

                let prior_exception_ids: BTreeSet<DateTime<Utc>> = change
                    .prior
                    .iter()
                    .filter_map(|member| member.event.recurrence_id_utc)
                    .collect();
                if let Some(exception) = change.pending.iter().find(|member| {
                    member
                        .event
                        .recurrence_id_utc
                        .is_some_and(|rec_id| !prior_exception_ids.contains(&rec_id))
                }) {
                    let rec_id = exception
                        .event
                        .recurrence_id_utc
                        .expect("matched exception has recurrence_id_utc");
                    let target_id = if !is_unsynced_remote_id(&exception.event.remote_id_or_href)
                        && exception.event.remote_id_or_href != master.event.remote_id_or_href
                    {
                        exception.event.remote_id_or_href.clone()
                    } else {
                        self.find_occurrence_instance_id(&master.event.remote_id_or_href, rec_id)
                            .await?
                            .ok_or_else(|| {
                                ConnectorError::Permanent(
                                    "could not locate recurring occurrence instance on Microsoft Graph"
                                        .to_string(),
                                )
                            })?
                    };
                    let body =
                        build_graph_event_payload(&exception.event, &exception.attendees, false);
                    let encoded = percent_encode_segment(&target_id);
                    let updated: GraphEvent = self
                        .client
                        .patch_json(
                            &format!("/me/events/{encoded}"),
                            &CALENDAR_UTC_HEADERS,
                            &body,
                        )
                        .await?;
                    return Ok(CalendarMutationReceipt {
                        remote_id_or_href: updated.id,
                        new_etag: updated.change_key,
                    });
                }
            }
        }

        let event = store
            .get_calendar_event(event_id)
            .await?
            .ok_or_else(|| ConnectorError::Permanent(format!("event {event_id} not found")))?;
        let attendees = store.get_event_attendees(event_id).await?;
        let payload = build_graph_event_payload(&event, &attendees, true);

        if is_unsynced_remote_id(&event.remote_id_or_href) {
            let encoded_cal = percent_encode_segment(&calendar.remote_id_or_href);
            let created: GraphEvent = self
                .client
                .post_json(
                    &format!("/me/calendars/{encoded_cal}/events"),
                    &CALENDAR_UTC_HEADERS,
                    &payload,
                )
                .await?;
            Ok(CalendarMutationReceipt {
                remote_id_or_href: created.id,
                new_etag: created.change_key,
            })
        } else {
            let encoded_ev = percent_encode_segment(&event.remote_id_or_href);
            let updated: GraphEvent = self
                .client
                .patch_json(
                    &format!("/me/events/{encoded_ev}"),
                    &CALENDAR_UTC_HEADERS,
                    &payload,
                )
                .await?;
            Ok(CalendarMutationReceipt {
                remote_id_or_href: updated.id,
                new_etag: updated.change_key,
            })
        }
    }

    async fn send_rsvp(
        &self,
        store: &dyn CalDavStoreExt,
        calendar_id: CalendarId,
        ical_uid: &str,
        scope: RecurrenceScope,
        response: RsvpStatus,
        comment: Option<&str>,
    ) -> Result<CalendarMutationReceipt, ConnectorError> {
        let mut events = store
            .get_events_by_ical_uid(self.account_id, ical_uid)
            .await?;
        events.retain(|ev| {
            ev.calendar_id == calendar_id && !is_unsynced_remote_id(&ev.remote_id_or_href)
        });

        let master = events
            .iter()
            .find(|ev| ev.recurrence_id_utc.is_none())
            .or_else(|| events.first())
            .ok_or_else(|| {
                ConnectorError::Permanent(format!(
                    "no synced Microsoft Graph event found for UID {ical_uid}"
                ))
            })?;

        let target_remote_id = match scope {
            RecurrenceScope::EntireSeries => master.remote_id_or_href.clone(),
            RecurrenceScope::SingleOccurrence { recurrence_id_utc } => {
                if let Some(exception) = events
                    .iter()
                    .find(|ev| ev.recurrence_id_utc == Some(recurrence_id_utc))
                {
                    exception.remote_id_or_href.clone()
                } else {
                    self.find_occurrence_instance_id(&master.remote_id_or_href, recurrence_id_utc)
                        .await?
                        .unwrap_or_else(|| master.remote_id_or_href.clone())
                }
            }
        };

        let action = match response {
            RsvpStatus::Accepted => "accept",
            RsvpStatus::Tentative => "tentativelyAccept",
            RsvpStatus::Declined => "decline",
            RsvpStatus::NeedsAction => {
                return Ok(CalendarMutationReceipt {
                    remote_id_or_href: target_remote_id,
                    new_etag: master.remote_etag.clone(),
                });
            }
        };

        #[derive(Serialize)]
        struct RsvpBody {
            #[serde(rename = "sendResponse")]
            send_response: bool,
            #[serde(skip_serializing_if = "Option::is_none")]
            comment: Option<String>,
        }

        let encoded = percent_encode_segment(&target_remote_id);
        let path = format!("/me/events/{encoded}/{action}");
        self.client
            .post_json_no_content(
                &path,
                &[],
                &RsvpBody {
                    send_response: true,
                    comment: comment
                        .map(str::trim)
                        .filter(|text| !text.is_empty())
                        .map(normalize_text_nfc),
                },
            )
            .await?;

        Ok(CalendarMutationReceipt {
            remote_id_or_href: target_remote_id,
            new_etag: master.remote_etag.clone(),
        })
    }

    async fn find_occurrence_instance_id(
        &self,
        master_remote_id: &str,
        recurrence_id_utc: DateTime<Utc>,
    ) -> Result<Option<String>, ConnectorError> {
        let window_start = (recurrence_id_utc - ChronoDuration::hours(12)).to_rfc3339();
        let window_end = (recurrence_id_utc + ChronoDuration::hours(36)).to_rfc3339();
        let query = form_urlencoded::Serializer::new(String::new())
            .append_pair("startDateTime", &window_start)
            .append_pair("endDateTime", &window_end)
            .append_pair("$select", "id,start,originalStart")
            .finish();
        let encoded = percent_encode_segment(master_remote_id);
        let path = format!("/me/events/{encoded}/instances?{query}");
        let page: GraphPagedList<GraphEvent> =
            self.client.get_json(&path, &CALENDAR_UTC_HEADERS).await?;

        let matched = page
            .value
            .iter()
            .find(|ev| {
                let candidate = ev
                    .original_start
                    .as_deref()
                    .and_then(|raw| DateTime::parse_from_rfc3339(raw).ok())
                    .map(|dt| dt.with_timezone(&Utc))
                    .or_else(|| {
                        ev.start
                            .as_ref()
                            .and_then(|s| parse_graph_datetime(s, false).map(|(dt, _)| dt))
                    });
                candidate.is_some_and(|dt| (dt - recurrence_id_utc).num_seconds().abs() <= 60)
            })
            .or_else(|| page.value.first());
        Ok(matched.map(|ev| ev.id.clone()))
    }
}

#[async_trait]
impl CalendarSyncDriver for MicrosoftGraphCalendarConnector {
    fn capabilities(&self) -> &CalendarCapabilities {
        &self.capabilities
    }

    async fn list_calendars(&mut self) -> Result<Vec<RemoteCalendar>, ConnectorError> {
        let mut next_url = Some("/me/calendars?$top=100".to_string());
        let mut raw_calendars = Vec::new();
        while let Some(url) = next_url {
            let page: GraphPagedList<GraphCalendar> = self.client.get_json(&url, &[]).await?;
            raw_calendars.extend(page.value);
            next_url = page.next_link;
        }

        let has_explicit_default = raw_calendars
            .iter()
            .any(|cal| cal.is_default_calendar.unwrap_or(false));
        let fallback_primary = raw_calendars
            .iter()
            .position(|cal| cal.can_edit.unwrap_or(true))
            .unwrap_or(0);

        Ok(raw_calendars
            .into_iter()
            .enumerate()
            .map(|(idx, cal)| RemoteCalendar {
                remote_id_or_href: cal.id,
                display_name: if cal.name.trim().is_empty() {
                    "Calendar".to_string()
                } else {
                    cal.name
                },
                color_hex: parse_graph_calendar_color(
                    cal.hex_color.as_deref(),
                    cal.color.as_deref(),
                ),
                timezone_iana: "UTC".to_string(),
                is_primary: if has_explicit_default {
                    cal.is_default_calendar.unwrap_or(false)
                } else {
                    idx == fallback_primary
                },
                is_writable: cal.can_edit.unwrap_or(true),
            })
            .collect())
    }

    async fn pull_calendar_delta(
        &mut self,
        remote_calendar_id: &str,
        cursor: Option<&CalendarSyncCursor>,
        sink: &mut dyn SyncBatchSink<CalendarDeltaItem>,
    ) -> Result<CalendarSyncCursor, ConnectorError> {
        let (next_cursor, _) = self
            .pull_calendar_events_with_mode(CalendarId::new_v7(), remote_calendar_id, cursor, sink)
            .await?;
        Ok(next_cursor)
    }
}

#[derive(Debug, Deserialize)]
struct GraphCalendar {
    id: String,
    #[serde(default)]
    name: String,
    #[serde(rename = "hexColor")]
    hex_color: Option<String>,
    color: Option<String>,
    #[serde(rename = "canEdit")]
    can_edit: Option<bool>,
    #[serde(rename = "isDefaultCalendar")]
    is_default_calendar: Option<bool>,
}

#[derive(Debug, Deserialize)]
struct GraphEvent {
    id: String,
    #[serde(rename = "iCalUId")]
    i_cal_u_id: Option<String>,
    #[serde(rename = "changeKey")]
    change_key: Option<String>,
    subject: Option<String>,
    body: Option<GraphEventBody>,
    #[serde(rename = "bodyPreview")]
    body_preview: Option<String>,
    start: Option<GraphDateTimeTimeZone>,
    end: Option<GraphDateTimeTimeZone>,
    #[serde(rename = "isAllDay")]
    is_all_day: Option<bool>,
    #[serde(rename = "originalStartTimeZone")]
    original_start_time_zone: Option<String>,
    #[serde(rename = "originalStart")]
    original_start: Option<String>,
    location: Option<GraphLocation>,
    #[serde(rename = "onlineMeeting")]
    online_meeting: Option<GraphOnlineMeetingInfo>,
    #[serde(rename = "onlineMeetingUrl")]
    online_meeting_url: Option<String>,
    organizer: Option<GraphEventRecipient>,
    #[serde(default)]
    attendees: Vec<GraphEventAttendee>,
    #[serde(rename = "responseStatus")]
    response_status: Option<GraphResponseStatus>,
    recurrence: Option<GraphPatternedRecurrence>,
    #[serde(rename = "type")]
    event_type: Option<String>,
    #[serde(rename = "showAs")]
    show_as: Option<String>,
    #[serde(rename = "isCancelled")]
    is_cancelled: Option<bool>,
    #[serde(rename = "isReminderOn")]
    is_reminder_on: Option<bool>,
    #[serde(rename = "reminderMinutesBeforeStart")]
    reminder_minutes_before_start: Option<i32>,
    #[serde(rename = "@removed")]
    removed: Option<serde_json::Value>,
}

#[derive(Debug, Serialize, Deserialize)]
struct GraphEventBody {
    #[serde(rename = "contentType")]
    content_type: String,
    content: String,
}

#[derive(Debug, Serialize, Deserialize)]
struct GraphDateTimeTimeZone {
    #[serde(rename = "dateTime")]
    date_time: String,
    #[serde(rename = "timeZone")]
    time_zone: String,
}

#[derive(Debug, Serialize, Deserialize)]
struct GraphLocation {
    #[serde(rename = "displayName")]
    display_name: Option<String>,
}

#[derive(Debug, Deserialize)]
struct GraphOnlineMeetingInfo {
    #[serde(rename = "joinUrl")]
    join_url: Option<String>,
}

#[derive(Debug, Serialize, Deserialize)]
struct GraphEventRecipient {
    #[serde(rename = "emailAddress")]
    email_address: GraphEventEmailAddress,
}

#[derive(Debug, Serialize, Deserialize)]
struct GraphEventEmailAddress {
    #[serde(skip_serializing_if = "Option::is_none")]
    name: Option<String>,
    address: Option<String>,
}

#[derive(Debug, Serialize, Deserialize)]
struct GraphEventAttendee {
    #[serde(rename = "emailAddress")]
    email_address: GraphEventEmailAddress,
    #[serde(rename = "type", skip_serializing_if = "Option::is_none")]
    attendee_type: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    status: Option<GraphResponseStatus>,
}

#[derive(Debug, Serialize, Deserialize)]
struct GraphResponseStatus {
    response: Option<String>,
    time: Option<String>,
}

#[derive(Debug, Serialize, Deserialize)]
struct GraphPatternedRecurrence {
    pattern: GraphRecurrencePattern,
    range: GraphRecurrenceRange,
}

#[derive(Debug, Serialize, Deserialize)]
struct GraphRecurrencePattern {
    #[serde(rename = "type")]
    pattern_type: String,
    #[serde(default = "default_interval")]
    interval: u32,
    #[serde(rename = "daysOfWeek", default, skip_serializing_if = "Vec::is_empty")]
    days_of_week: Vec<String>,
    #[serde(rename = "dayOfMonth", skip_serializing_if = "Option::is_none")]
    day_of_month: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    month: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    index: Option<String>,
}

#[derive(Debug, Serialize, Deserialize)]
struct GraphRecurrenceRange {
    #[serde(rename = "type")]
    range_type: String,
    #[serde(rename = "startDate")]
    start_date: String,
    #[serde(rename = "endDate", skip_serializing_if = "Option::is_none")]
    end_date: Option<String>,
    #[serde(
        rename = "numberOfOccurrences",
        skip_serializing_if = "Option::is_none"
    )]
    number_of_occurrences: Option<u32>,
}

#[derive(Serialize)]
struct UpsertGraphEventBody {
    subject: String,
    body: GraphEventBody,
    start: GraphDateTimeTimeZone,
    end: GraphDateTimeTimeZone,
    #[serde(rename = "isAllDay")]
    is_all_day: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    location: Option<GraphLocation>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    attendees: Vec<GraphEventAttendee>,
    #[serde(skip_serializing_if = "Option::is_none")]
    recurrence: Option<GraphPatternedRecurrence>,
}

fn default_interval() -> u32 {
    1
}

fn graph_event_to_model(
    ev: &GraphEvent,
    account_id: AccountId,
    calendar_id: CalendarId,
    self_email: &str,
) -> Option<(CalendarEvent, Vec<EventAttendee>, Option<String>)> {
    let is_all_day = ev.is_all_day.unwrap_or(false);
    let start_field = ev.start.as_ref()?;
    let end_field = ev.end.as_ref()?;
    let (start_utc, start_date) = parse_graph_datetime(start_field, is_all_day)?;
    let (end_utc, end_date) = parse_graph_datetime(end_field, is_all_day)?;

    let tz_source = ev
        .original_start_time_zone
        .as_deref()
        .unwrap_or(&start_field.time_zone);
    let timezone_iana = map_windows_or_iana_timezone(tz_source);

    let event_id = EventId::new_v7();
    let organizer = ev.organizer.as_ref().and_then(|org| {
        let addr = org.email_address.address.as_deref()?.trim();
        if addr.is_empty() {
            return None;
        }
        Some(EmailAddress::new(org.email_address.name.clone(), addr))
    });
    let organizer_email = organizer.as_ref().map(EmailAddress::normalized_email);
    let self_lower = self_email.trim().to_ascii_lowercase();

    let mut self_rsvp: Option<RsvpStatus> = ev
        .response_status
        .as_ref()
        .and_then(|st| st.response.as_deref())
        .and_then(parse_graph_self_response);

    let attendees: Vec<EventAttendee> = ev
        .attendees
        .iter()
        .filter_map(|att| {
            let email = att.email_address.address.as_deref()?.trim();
            if email.is_empty() {
                return None;
            }
            let is_self = !self_lower.is_empty() && email.eq_ignore_ascii_case(&self_lower);
            let partstat = att
                .status
                .as_ref()
                .and_then(|st| st.response.as_deref())
                .map(parse_graph_attendee_response)
                .unwrap_or(RsvpStatus::NeedsAction);
            if is_self && self_rsvp.is_none() {
                self_rsvp = Some(partstat);
            }
            let is_organizer = organizer_email
                .as_deref()
                .is_some_and(|org| org.eq_ignore_ascii_case(email));
            Some(EventAttendee {
                event_id,
                email: email.to_string(),
                display_name: att
                    .email_address
                    .name
                    .clone()
                    .filter(|name| !name.trim().is_empty()),
                is_organizer,
                is_self,
                partstat,
                rsvp_requested: true,
                attendee_dtstamp_utc: att
                    .status
                    .as_ref()
                    .and_then(|st| st.time.as_deref())
                    .and_then(|raw| DateTime::parse_from_rfc3339(raw).ok())
                    .map(|dt| dt.with_timezone(&Utc)),
                comment: None,
            })
        })
        .collect();

    let description = match &ev.body {
        Some(body) if body.content_type.eq_ignore_ascii_case("html") => {
            html_to_plain_text(&body.content)
        }
        Some(body) if !body.content.trim().is_empty() => body.content.clone(),
        _ => ev.body_preview.clone().unwrap_or_default(),
    };

    let conference_url = ev
        .online_meeting
        .as_ref()
        .and_then(|meeting| meeting.join_url.as_deref())
        .or(ev.online_meeting_url.as_deref())
        .map(str::trim)
        .filter(|url| !url.is_empty())
        .map(str::to_string);

    let location = ev
        .location
        .as_ref()
        .and_then(|loc| loc.display_name.as_deref())
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_string);

    let status = if ev.is_cancelled.unwrap_or(false) {
        EventStatus::Cancelled
    } else if ev
        .show_as
        .as_deref()
        .is_some_and(|s| s.eq_ignore_ascii_case("tentative"))
    {
        EventStatus::Tentative
    } else {
        EventStatus::Confirmed
    };

    let recurrence_id_utc = if ev
        .event_type
        .as_deref()
        .is_some_and(|kind| kind.eq_ignore_ascii_case("exception"))
    {
        ev.original_start
            .as_deref()
            .and_then(|raw| DateTime::parse_from_rfc3339(raw).ok())
            .map(|dt| dt.with_timezone(&Utc))
    } else {
        None
    };

    let rrule = ev.recurrence.as_ref().and_then(graph_recurrence_to_rrule);

    let ical_uid = ev
        .i_cal_u_id
        .as_deref()
        .map(str::trim)
        .filter(|uid| !uid.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| ev.id.clone());

    let raw_ics = if ev.is_reminder_on.unwrap_or(false)
        && let Some(minutes) = ev.reminder_minutes_before_start
        && minutes >= 0
    {
        Some(synthesize_alarm_ics(&ical_uid, start_utc, end_utc, minutes))
    } else {
        None
    };

    let event = CalendarEvent {
        id: event_id,
        calendar_id,
        account_id,
        remote_id_or_href: ev.id.clone(),
        remote_etag: ev.change_key.clone(),
        ical_uid,
        recurrence_id_utc,
        sequence: 0,
        summary: ev.subject.clone().unwrap_or_default(),
        description,
        location,
        conference_url,
        start_utc,
        end_utc,
        timezone_iana,
        is_all_day,
        all_day_start_date: is_all_day.then_some(start_date),
        all_day_end_date: is_all_day.then_some(end_date),
        rrule,
        rdates_utc: Vec::new(),
        exdates_utc: Vec::new(),
        status,
        organizer,
        organizer_dtstamp_utc: None,
        self_rsvp,
        raw_ics_relpath: None,
    };

    Some((event, attendees, raw_ics))
}

fn build_graph_event_payload(
    event: &CalendarEvent,
    attendees: &[EventAttendee],
    include_recurrence: bool,
) -> UpsertGraphEventBody {
    let (start_dt, end_dt) = if event.is_all_day {
        let start_date = event
            .all_day_start_date
            .unwrap_or_else(|| event.start_utc.date_naive());
        let end_date = event.all_day_end_date.unwrap_or_else(|| {
            event
                .end_utc
                .date_naive()
                .max(start_date + ChronoDuration::days(1))
        });
        (
            format!("{start_date}T00:00:00.0000000"),
            format!("{end_date}T00:00:00.0000000"),
        )
    } else {
        (
            event.start_utc.format("%Y-%m-%dT%H:%M:%S").to_string(),
            event.end_utc.format("%Y-%m-%dT%H:%M:%S").to_string(),
        )
    };

    let recurrence = if include_recurrence {
        event.rrule.as_deref().and_then(|rrule| {
            rrule_to_graph_recurrence(
                rrule,
                event
                    .all_day_start_date
                    .unwrap_or_else(|| event.start_utc.date_naive()),
            )
        })
    } else {
        None
    };

    let graph_attendees: Vec<GraphEventAttendee> = attendees
        .iter()
        .filter(|att| !att.is_organizer && !att.email.trim().is_empty())
        .map(|att| GraphEventAttendee {
            email_address: GraphEventEmailAddress {
                name: att.display_name.as_deref().map(normalize_text_nfc),
                address: Some(att.email.clone()),
            },
            attendee_type: Some("required".to_string()),
            status: None,
        })
        .collect();

    UpsertGraphEventBody {
        subject: normalize_text_nfc(&event.summary),
        body: GraphEventBody {
            content_type: "text".to_string(),
            content: normalize_text_nfc(&event.description),
        },
        start: GraphDateTimeTimeZone {
            date_time: start_dt,
            time_zone: "UTC".to_string(),
        },
        end: GraphDateTimeTimeZone {
            date_time: end_dt,
            time_zone: "UTC".to_string(),
        },
        is_all_day: event.is_all_day,
        location: event.location.as_ref().map(|loc| GraphLocation {
            display_name: Some(normalize_text_nfc(loc)),
        }),
        attendees: graph_attendees,
        recurrence,
    }
}

fn parse_graph_datetime(
    dtz: &GraphDateTimeTimeZone,
    is_all_day: bool,
) -> Option<(DateTime<Utc>, NaiveDate)> {
    let raw = dtz.date_time.trim();
    if is_all_day
        && let Some(date_part) = raw.get(..10)
        && let Ok(date) = NaiveDate::parse_from_str(date_part, "%Y-%m-%d")
    {
        let utc = date.and_hms_opt(0, 0, 0)?.and_utc();
        return Some((utc, date));
    }

    if let Ok(parsed) = DateTime::parse_from_rfc3339(raw) {
        let utc = parsed.with_timezone(&Utc);
        return Some((utc, utc.date_naive()));
    }

    let naive = NaiveDateTime::parse_from_str(raw, "%Y-%m-%dT%H:%M:%S%.f")
        .or_else(|_| NaiveDateTime::parse_from_str(raw, "%Y-%m-%dT%H:%M:%S"))
        .ok()?;
    let iana = map_windows_or_iana_timezone(&dtz.time_zone);
    let tz = iana.parse::<Tz>().unwrap_or(Tz::UTC);
    let utc = match tz.from_local_datetime(&naive) {
        chrono::LocalResult::Single(dt) => dt.with_timezone(&Utc),
        chrono::LocalResult::Ambiguous(first, _) => first.with_timezone(&Utc),
        chrono::LocalResult::None => naive.and_utc(),
    };
    Some((utc, naive.date()))
}

fn graph_recurrence_to_rrule(rec: &GraphPatternedRecurrence) -> Option<String> {
    let mut parts = Vec::new();
    let pat = &rec.pattern;
    match pat.pattern_type.as_str() {
        "daily" => parts.push("FREQ=DAILY".to_string()),
        "weekly" => {
            parts.push("FREQ=WEEKLY".to_string());
            let days = map_graph_days_to_ical(&pat.days_of_week);
            if !days.is_empty() {
                parts.push(format!("BYDAY={}", days.join(",")));
            }
        }
        "absoluteMonthly" => {
            parts.push("FREQ=MONTHLY".to_string());
            if let Some(day) = pat.day_of_month {
                parts.push(format!("BYMONTHDAY={day}"));
            }
        }
        "relativeMonthly" => {
            parts.push("FREQ=MONTHLY".to_string());
            let pos = map_graph_index_to_pos(pat.index.as_deref());
            let days = map_graph_days_to_ical(&pat.days_of_week);
            if !days.is_empty() {
                parts.push(format!("BYDAY={}", days.join(",")));
                if let Some(pos) = pos {
                    parts.push(format!("BYSETPOS={pos}"));
                }
            }
        }
        "absoluteYearly" => {
            parts.push("FREQ=YEARLY".to_string());
            if let Some(month) = pat.month {
                parts.push(format!("BYMONTH={month}"));
            }
            if let Some(day) = pat.day_of_month {
                parts.push(format!("BYMONTHDAY={day}"));
            }
        }
        "relativeYearly" => {
            parts.push("FREQ=YEARLY".to_string());
            if let Some(month) = pat.month {
                parts.push(format!("BYMONTH={month}"));
            }
            let days = map_graph_days_to_ical(&pat.days_of_week);
            if !days.is_empty() {
                parts.push(format!("BYDAY={}", days.join(",")));
                if let Some(pos) = map_graph_index_to_pos(pat.index.as_deref()) {
                    parts.push(format!("BYSETPOS={pos}"));
                }
            }
        }
        _ => return None,
    }

    if pat.interval > 1 {
        parts.push(format!("INTERVAL={}", pat.interval));
    }

    match rec.range.range_type.as_str() {
        "numbered" => {
            if let Some(count) = rec.range.number_of_occurrences {
                parts.push(format!("COUNT={count}"));
            }
        }
        "endDate" => {
            if let Some(end_date) = rec
                .range
                .end_date
                .as_deref()
                .and_then(|s| NaiveDate::parse_from_str(s, "%Y-%m-%d").ok())
            {
                parts.push(format!("UNTIL={}T235959Z", end_date.format("%Y%m%d")));
            }
        }
        _ => {}
    }

    Some(parts.join(";"))
}

fn rrule_to_graph_recurrence(
    rrule: &str,
    start_date: NaiveDate,
) -> Option<GraphPatternedRecurrence> {
    let mut kv: HashMap<String, String> = HashMap::new();
    for segment in rrule.trim().trim_start_matches("RRULE:").split(';') {
        if let Some((key, val)) = segment.split_once('=') {
            kv.insert(key.trim().to_ascii_uppercase(), val.trim().to_string());
        }
    }

    let freq = kv.get("FREQ")?.as_str();
    let interval = kv
        .get("INTERVAL")
        .and_then(|v| v.parse::<u32>().ok())
        .unwrap_or(1)
        .max(1);

    let pattern = match freq {
        "DAILY" => GraphRecurrencePattern {
            pattern_type: "daily".to_string(),
            interval,
            days_of_week: Vec::new(),
            day_of_month: None,
            month: None,
            index: None,
        },
        "WEEKLY" => {
            let days_of_week = kv
                .get("BYDAY")
                .map(|raw| map_ical_days_to_graph(raw))
                .unwrap_or_else(|| vec![weekday_to_graph_name(start_date).to_string()]);
            GraphRecurrencePattern {
                pattern_type: "weekly".to_string(),
                interval,
                days_of_week,
                day_of_month: None,
                month: None,
                index: None,
            }
        }
        "MONTHLY" => {
            let day_of_month = kv
                .get("BYMONTHDAY")
                .and_then(|v| v.parse::<u32>().ok())
                .unwrap_or_else(|| start_date.format("%d").to_string().parse().unwrap_or(1));
            GraphRecurrencePattern {
                pattern_type: "absoluteMonthly".to_string(),
                interval,
                days_of_week: Vec::new(),
                day_of_month: Some(day_of_month),
                month: None,
                index: None,
            }
        }
        "YEARLY" => {
            let month = kv
                .get("BYMONTH")
                .and_then(|v| v.parse::<u32>().ok())
                .unwrap_or_else(|| start_date.format("%m").to_string().parse().unwrap_or(1));
            let day_of_month = kv
                .get("BYMONTHDAY")
                .and_then(|v| v.parse::<u32>().ok())
                .unwrap_or_else(|| start_date.format("%d").to_string().parse().unwrap_or(1));
            GraphRecurrencePattern {
                pattern_type: "absoluteYearly".to_string(),
                interval,
                days_of_week: Vec::new(),
                day_of_month: Some(day_of_month),
                month: Some(month),
                index: None,
            }
        }
        _ => return None,
    };

    let start_str = start_date.format("%Y-%m-%d").to_string();
    let range = if let Some(count) = kv.get("COUNT").and_then(|v| v.parse::<u32>().ok()) {
        GraphRecurrenceRange {
            range_type: "numbered".to_string(),
            start_date: start_str,
            end_date: None,
            number_of_occurrences: Some(count),
        }
    } else if let Some(until) = kv.get("UNTIL").and_then(|v| parse_ical_until_date(v)) {
        GraphRecurrenceRange {
            range_type: "endDate".to_string(),
            start_date: start_str,
            end_date: Some(until.format("%Y-%m-%d").to_string()),
            number_of_occurrences: None,
        }
    } else {
        GraphRecurrenceRange {
            range_type: "noEnd".to_string(),
            start_date: start_str,
            end_date: None,
            number_of_occurrences: None,
        }
    };

    Some(GraphPatternedRecurrence { pattern, range })
}

fn map_graph_days_to_ical(days: &[String]) -> Vec<&'static str> {
    days.iter()
        .filter_map(|day| match day.trim().to_ascii_lowercase().as_str() {
            "monday" => Some("MO"),
            "tuesday" => Some("TU"),
            "wednesday" => Some("WE"),
            "thursday" => Some("TH"),
            "friday" => Some("FR"),
            "saturday" => Some("SA"),
            "sunday" => Some("SU"),
            _ => None,
        })
        .collect()
}

fn map_ical_days_to_graph(byday: &str) -> Vec<String> {
    byday
        .split(',')
        .filter_map(|token| {
            let trimmed = token
                .trim()
                .trim_start_matches(|c: char| c.is_ascii_digit() || c == '+' || c == '-');
            match trimmed.to_ascii_uppercase().as_str() {
                "MO" => Some("monday".to_string()),
                "TU" => Some("tuesday".to_string()),
                "WE" => Some("wednesday".to_string()),
                "TH" => Some("thursday".to_string()),
                "FR" => Some("friday".to_string()),
                "SA" => Some("saturday".to_string()),
                "SU" => Some("sunday".to_string()),
                _ => None,
            }
        })
        .collect()
}

fn weekday_to_graph_name(date: NaiveDate) -> &'static str {
    use chrono::Datelike as _;
    match date.weekday() {
        chrono::Weekday::Mon => "monday",
        chrono::Weekday::Tue => "tuesday",
        chrono::Weekday::Wed => "wednesday",
        chrono::Weekday::Thu => "thursday",
        chrono::Weekday::Fri => "friday",
        chrono::Weekday::Sat => "saturday",
        chrono::Weekday::Sun => "sunday",
    }
}

fn map_graph_index_to_pos(index: Option<&str>) -> Option<i32> {
    match index?.trim().to_ascii_lowercase().as_str() {
        "first" => Some(1),
        "second" => Some(2),
        "third" => Some(3),
        "fourth" => Some(4),
        "last" => Some(-1),
        _ => None,
    }
}

fn parse_ical_until_date(raw: &str) -> Option<NaiveDate> {
    let digits: String = raw.chars().filter(|c| c.is_ascii_digit()).collect();
    if digits.len() < 8 {
        return None;
    }
    NaiveDate::parse_from_str(&digits[..8], "%Y%m%d").ok()
}

fn parse_graph_self_response(raw: &str) -> Option<RsvpStatus> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "accepted" => Some(RsvpStatus::Accepted),
        "tentativelyaccepted" => Some(RsvpStatus::Tentative),
        "declined" => Some(RsvpStatus::Declined),
        "notresponded" => Some(RsvpStatus::NeedsAction),
        _ => None,
    }
}

fn parse_graph_attendee_response(raw: &str) -> RsvpStatus {
    match raw.trim().to_ascii_lowercase().as_str() {
        "accepted" | "organizer" => RsvpStatus::Accepted,
        "tentativelyaccepted" => RsvpStatus::Tentative,
        "declined" => RsvpStatus::Declined,
        _ => RsvpStatus::NeedsAction,
    }
}

fn parse_graph_calendar_color(hex: Option<&str>, named: Option<&str>) -> u32 {
    if let Some(raw) = hex.map(str::trim).filter(|s| !s.is_empty()) {
        let trimmed = raw.trim_start_matches('#');
        if trimmed.len() == 6
            && let Ok(val) = u32::from_str_radix(trimmed, 16)
        {
            return val;
        }
    }
    match named.map(str::trim).unwrap_or_default() {
        "lightBlue" => 0x0078D4,
        "lightGreen" => 0x107C10,
        "lightOrange" => 0xD83B01,
        "lightGray" => 0x605E5C,
        "lightYellow" => 0xCA5010,
        "lightTeal" => 0x038387,
        "lightPink" => 0xE3008C,
        "lightBrown" => 0x8E562E,
        "lightRed" => 0xD13438,
        _ => 0x0078D4,
    }
}

fn map_windows_or_iana_timezone(raw: &str) -> String {
    let mapped = match raw.trim() {
        "Korea Standard Time" => "Asia/Seoul",
        "Tokyo Standard Time" => "Asia/Tokyo",
        "China Standard Time" => "Asia/Shanghai",
        "Singapore Standard Time" => "Asia/Singapore",
        "India Standard Time" => "Asia/Kolkata",
        "Pacific Standard Time" => "America/Los_Angeles",
        "Mountain Standard Time" => "America/Denver",
        "Central Standard Time" => "America/Chicago",
        "Eastern Standard Time" => "America/New_York",
        "GMT Standard Time" => "Europe/London",
        "W. Europe Standard Time" | "Central Europe Standard Time" => "Europe/Berlin",
        "Romance Standard Time" => "Europe/Paris",
        "AUS Eastern Standard Time" => "Australia/Sydney",
        "UTC" | "Coordinated Universal Time" | "" => "UTC",
        other => other,
    };
    normalize_timezone_iana(Some(mapped), "UTC")
}

fn synthesize_alarm_ics(
    uid: &str,
    start_utc: DateTime<Utc>,
    end_utc: DateTime<Utc>,
    reminder_minutes: i32,
) -> String {
    format!(
        "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:-//Pigeon//Microsoft Graph//EN\r\nBEGIN:VEVENT\r\nUID:{uid}\r\nDTSTART:{}\r\nDTEND:{}\r\nBEGIN:VALARM\r\nACTION:DISPLAY\r\nTRIGGER:-PT{reminder_minutes}M\r\nDESCRIPTION:Reminder\r\nEND:VALARM\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n",
        start_utc.format("%Y%m%dT%H%M%SZ"),
        end_utc.format("%Y%m%dT%H%M%SZ"),
    )
}

fn is_unsynced_remote_id(remote_id: &str) -> bool {
    let trimmed = remote_id.trim();
    trimmed.is_empty() || trimmed.starts_with("local-ev-")
}

#[cfg(test)]
mod tests {
    use chrono::{TimeZone, Utc};
    use unicode_normalization::UnicodeNormalization as _;

    use super::*;

    fn contains_nfd_hangul_jamo(text: &str) -> bool {
        text.chars().any(|c| ('\u{1100}'..='\u{11FF}').contains(&c))
    }

    #[test]
    fn build_graph_event_payload_normalizes_nfd_hangul_fields_to_nfc() {
        let nfd = |s: &str| -> String { s.nfd().collect() };
        let summary_nfc = "2026년 사업계획서";
        let description_nfc = "팀별 검토 회의";
        let location_nfc = "서울 본사 9층";
        let attendee_nfc = "이수진";

        let start = Utc.with_ymd_and_hms(2026, 12, 29, 5, 0, 0).unwrap();
        let end = start + ChronoDuration::hours(1);
        let event = CalendarEvent {
            id: EventId::new_v7(),
            calendar_id: CalendarId::new_v7(),
            account_id: AccountId::new_v7(),
            remote_id_or_href: "local-ev-1".to_string(),
            remote_etag: None,
            ical_uid: "graph-nfc@acme.io".to_string(),
            recurrence_id_utc: None,
            sequence: 0,
            summary: nfd(summary_nfc),
            description: nfd(description_nfc),
            location: Some(nfd(location_nfc)),
            conference_url: None,
            start_utc: start,
            end_utc: end,
            timezone_iana: "Asia/Seoul".to_string(),
            is_all_day: false,
            all_day_start_date: None,
            all_day_end_date: None,
            rrule: None,
            rdates_utc: Vec::new(),
            exdates_utc: Vec::new(),
            status: EventStatus::Confirmed,
            organizer: Some(EmailAddress::new(Some(nfd("김민건")), "min@acme.io")),
            organizer_dtstamp_utc: None,
            self_rsvp: None,
            raw_ics_relpath: None,
        };
        let attendees = vec![EventAttendee {
            event_id: event.id,
            email: "sujin@acme.io".to_string(),
            display_name: Some(nfd(attendee_nfc)),
            is_organizer: false,
            is_self: false,
            partstat: RsvpStatus::NeedsAction,
            rsvp_requested: true,
            attendee_dtstamp_utc: None,
            comment: None,
        }];

        let body = build_graph_event_payload(&event, &attendees, true);
        let json = serde_json::to_value(&body).expect("serialize graph event body");

        assert_eq!(json["subject"].as_str(), Some(summary_nfc));
        assert_eq!(json["body"]["content"].as_str(), Some(description_nfc));
        assert_eq!(json["location"]["displayName"].as_str(), Some(location_nfc));
        assert_eq!(
            json["attendees"][0]["emailAddress"]["name"].as_str(),
            Some(attendee_nfc)
        );
        assert!(!contains_nfd_hangul_jamo(&json.to_string()));
    }
}
