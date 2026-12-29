use std::collections::HashMap;
use std::sync::Arc;

use async_trait::async_trait;
use chrono::{DateTime, Duration, NaiveDate, NaiveDateTime, TimeZone, Utc};
use pigeon_core::ical::Tz;
use pigeon_core::itip::AttendeeIdentitySet;
use pigeon_core::model::{
    AccountId, Calendar, CalendarCapabilities, CalendarDeltaItem, CalendarEvent, CalendarId,
    CalendarMutationReceipt, CalendarOutboxMutation, CalendarOutboxOp, CalendarSeriesMember,
    CalendarSyncCursor, EmailAddress, EventAttendee, EventId, EventStatus, RecurrenceScope,
    RemoteCalendar, RsvpStatus, normalize_text_nfc,
};
use reqwest::header::IF_MATCH;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::caldav::{CalDavStoreExt, CalendarDrain, ImipMailOutboxPort};
use crate::driver::{
    CalendarDeltaApplyReport, CalendarExpansionWindow, CalendarSyncDriver, ConnectorError,
    SyncBatchSink,
};
use crate::google_api::DEFAULT_GCAL_API_BASE_URL;
use crate::google_api::http::{
    GoogleApiError, GoogleHttpClient, GoogleHttpConfig, percent_encode_segment,
};
use crate::google_cal_oauth::BearerTokenProvider;

const DEFAULT_CALENDAR_COLOR_HEX: u32 = 0x4285f4;
const CALENDAR_RETRY_MS: u64 = 1000;

#[derive(Debug, Clone)]
pub struct GoogleCalendarApiConfig {
    pub base_url: String,
    pub http: GoogleHttpConfig,
    pub aliases: Vec<String>,
    pub display_name: Option<String>,
}

impl Default for GoogleCalendarApiConfig {
    fn default() -> Self {
        Self {
            base_url: DEFAULT_GCAL_API_BASE_URL.to_string(),
            http: GoogleHttpConfig::default(),
            aliases: Vec::new(),
            display_name: None,
        }
    }
}

impl GoogleCalendarApiConfig {
    pub fn with_base_url(mut self, base_url: impl Into<String>) -> Self {
        self.base_url = base_url.into().trim_end_matches('/').to_string();
        self
    }

    pub fn with_http_config(mut self, http: GoogleHttpConfig) -> Self {
        self.http = http;
        self
    }

    pub fn with_display_name(mut self, display_name: Option<String>) -> Self {
        self.display_name = display_name;
        self
    }

    pub fn with_aliases(mut self, aliases: impl IntoIterator<Item = impl Into<String>>) -> Self {
        self.aliases = aliases.into_iter().map(Into::into).collect();
        self
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GoogleCalendarEntry {
    pub id: String,
    #[serde(default)]
    pub summary: Option<String>,
    #[serde(default)]
    pub summary_override: Option<String>,
    #[serde(default)]
    pub background_color: Option<String>,
    #[serde(default)]
    pub time_zone: Option<String>,
    #[serde(default)]
    pub access_role: Option<String>,
    #[serde(default)]
    pub primary: Option<bool>,
    #[serde(default)]
    pub selected: Option<bool>,
    #[serde(default)]
    pub deleted: Option<bool>,
    #[serde(default)]
    pub default_reminders: Vec<GoogleReminderOverride>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct GoogleCalendarListResponse {
    #[serde(default)]
    items: Vec<GoogleCalendarEntry>,
    #[serde(default)]
    next_page_token: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GoogleEventDateTime {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub date: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub date_time: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub time_zone: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GoogleEventPerson {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub email: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    #[serde(default, rename = "self", skip_serializing_if = "Option::is_none")]
    pub is_self: Option<bool>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GoogleEventAttendee {
    pub email: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub organizer: Option<bool>,
    #[serde(default, rename = "self", skip_serializing_if = "Option::is_none")]
    pub is_self: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub response_status: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub comment: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub optional: Option<bool>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GoogleConferenceData {
    #[serde(default)]
    pub entry_points: Vec<GoogleConferenceEntryPoint>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GoogleConferenceEntryPoint {
    #[serde(default)]
    pub entry_point_type: Option<String>,
    #[serde(default)]
    pub uri: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GoogleEventReminders {
    #[serde(default)]
    pub use_default: bool,
    #[serde(default)]
    pub overrides: Vec<GoogleReminderOverride>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GoogleReminderOverride {
    #[serde(default)]
    pub method: Option<String>,
    #[serde(default)]
    pub minutes: i32,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GoogleCalendarEvent {
    pub id: String,
    #[serde(default)]
    pub etag: Option<String>,
    #[serde(default)]
    pub status: Option<String>,
    #[serde(default)]
    pub summary: Option<String>,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub location: Option<String>,
    #[serde(default)]
    pub hangout_link: Option<String>,
    #[serde(default)]
    pub conference_data: Option<GoogleConferenceData>,
    #[serde(default)]
    pub start: Option<GoogleEventDateTime>,
    #[serde(default)]
    pub end: Option<GoogleEventDateTime>,
    #[serde(default)]
    pub original_start_time: Option<GoogleEventDateTime>,
    #[serde(default)]
    pub recurring_event_id: Option<String>,
    #[serde(default)]
    pub recurrence: Vec<String>,
    #[serde(default)]
    pub transparency: Option<String>,
    #[serde(default, rename = "iCalUID")]
    pub ical_uid: Option<String>,
    #[serde(default)]
    pub sequence: Option<i32>,
    #[serde(default)]
    pub organizer: Option<GoogleEventPerson>,
    #[serde(default)]
    pub attendees: Vec<GoogleEventAttendee>,
    #[serde(default)]
    pub reminders: Option<GoogleEventReminders>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct GoogleEventsListResponse {
    #[serde(default)]
    items: Vec<GoogleCalendarEvent>,
    #[serde(default)]
    next_page_token: Option<String>,
    #[serde(default)]
    next_sync_token: Option<String>,
    #[serde(default)]
    time_zone: Option<String>,
    #[serde(default)]
    default_reminders: Vec<GoogleReminderOverride>,
}

#[derive(Debug)]
pub struct GoogleEventsPageBatch {
    pub events: Vec<GoogleCalendarEvent>,
    pub next_sync_token: Option<String>,
    pub time_zone: Option<String>,
    pub default_reminders: Vec<GoogleReminderOverride>,
}

#[derive(Clone)]
pub struct GoogleCalendarClient {
    http: GoogleHttpClient,
    base_url: String,
}

impl GoogleCalendarClient {
    pub fn new(
        token_source: Arc<dyn BearerTokenProvider>,
        config: GoogleCalendarApiConfig,
    ) -> Result<Self, ConnectorError> {
        let http = GoogleHttpClient::new(token_source, config.http)?;
        Ok(Self {
            http,
            base_url: config.base_url.trim_end_matches('/').to_string(),
        })
    }

    fn url(&self, path: &str) -> String {
        format!("{}{path}", self.base_url)
    }

    pub async fn list_calendars(&self) -> Result<Vec<GoogleCalendarEntry>, GoogleApiError> {
        let mut all = Vec::new();
        let mut page_token: Option<String> = None;
        loop {
            let mut query = vec![("maxResults", "250".to_string())];
            if let Some(tok) = page_token.as_deref() {
                query.push(("pageToken", tok.to_string()));
            }
            let resp = self
                .http
                .get(&self.url("/users/me/calendarList"), &query)
                .await?;
            let page: GoogleCalendarListResponse =
                resp.json().map_err(GoogleApiError::Connector)?;
            all.extend(
                page.items
                    .into_iter()
                    .filter(|entry| !entry.deleted.unwrap_or(false)),
            );
            match page.next_page_token.filter(|t| !t.is_empty()) {
                Some(next) => page_token = Some(next),
                None => break,
            }
        }
        Ok(all)
    }

    pub async fn list_events(
        &self,
        calendar_id: &str,
        sync_token: Option<&str>,
    ) -> Result<GoogleEventsPageBatch, GoogleApiError> {
        let encoded_cal = percent_encode_segment(calendar_id);
        let endpoint = self.url(&format!("/calendars/{encoded_cal}/events"));
        let mut all_events = Vec::new();
        let mut page_token: Option<String> = None;
        let mut next_sync_token: Option<String> = None;
        let mut time_zone: Option<String> = None;
        let mut default_reminders: Vec<GoogleReminderOverride> = Vec::new();

        loop {
            let mut query = vec![("maxResults", "250".to_string())];
            if let Some(tok) = sync_token.filter(|s| !s.is_empty()) {
                query.push(("syncToken", tok.to_string()));
                query.push(("showDeleted", "true".to_string()));
            } else {
                query.push(("singleEvents", "false".to_string()));
                query.push(("showDeleted", "false".to_string()));
            }
            if let Some(tok) = page_token.as_deref() {
                query.push(("pageToken", tok.to_string()));
            }
            let resp = self.http.get(&endpoint, &query).await?;
            let page: GoogleEventsListResponse = resp.json().map_err(GoogleApiError::Connector)?;
            if time_zone.is_none() {
                time_zone = page.time_zone;
            }
            if default_reminders.is_empty() && !page.default_reminders.is_empty() {
                default_reminders = page.default_reminders;
            }
            all_events.extend(page.items);
            if let Some(tok) = page.next_sync_token.filter(|t| !t.is_empty()) {
                next_sync_token = Some(tok);
            }
            match page.next_page_token.filter(|t| !t.is_empty()) {
                Some(next) => page_token = Some(next),
                None => break,
            }
        }

        Ok(GoogleEventsPageBatch {
            events: all_events,
            next_sync_token,
            time_zone,
            default_reminders,
        })
    }

    pub async fn get_event(
        &self,
        calendar_id: &str,
        event_id: &str,
    ) -> Result<GoogleCalendarEvent, GoogleApiError> {
        let encoded_cal = percent_encode_segment(calendar_id);
        let encoded_ev = percent_encode_segment(event_id);
        let resp = self
            .http
            .get(
                &self.url(&format!("/calendars/{encoded_cal}/events/{encoded_ev}")),
                &[],
            )
            .await?;
        resp.json().map_err(GoogleApiError::Connector)
    }

    pub async fn list_instances(
        &self,
        calendar_id: &str,
        master_event_id: &str,
        original_start: &str,
    ) -> Result<Vec<GoogleCalendarEvent>, GoogleApiError> {
        let encoded_cal = percent_encode_segment(calendar_id);
        let encoded_ev = percent_encode_segment(master_event_id);
        let resp = self
            .http
            .get(
                &self.url(&format!(
                    "/calendars/{encoded_cal}/events/{encoded_ev}/instances"
                )),
                &[("originalStart", original_start.to_string())],
            )
            .await?;
        let page: GoogleEventsListResponse = resp.json().map_err(GoogleApiError::Connector)?;
        Ok(page.items)
    }

    pub async fn create_event(
        &self,
        calendar_id: &str,
        payload: &Value,
    ) -> Result<GoogleCalendarEvent, GoogleApiError> {
        let encoded_cal = percent_encode_segment(calendar_id);
        let resp = self
            .http
            .post_json(
                &self.url(&format!("/calendars/{encoded_cal}/events")),
                &[
                    ("sendUpdates", "all".to_string()),
                    ("conferenceDataVersion", "1".to_string()),
                ],
                Some(payload),
                &[],
            )
            .await?;
        resp.json().map_err(GoogleApiError::Connector)
    }

    pub async fn patch_event(
        &self,
        calendar_id: &str,
        event_id: &str,
        payload: &Value,
        etag: Option<&str>,
    ) -> Result<GoogleCalendarEvent, GoogleApiError> {
        let encoded_cal = percent_encode_segment(calendar_id);
        let encoded_ev = percent_encode_segment(event_id);
        let mut headers = Vec::new();
        if let Some(tag) = etag.filter(|s| !s.is_empty()) {
            headers.push((IF_MATCH, tag.to_string()));
        }
        let resp = self
            .http
            .patch_json(
                &self.url(&format!("/calendars/{encoded_cal}/events/{encoded_ev}")),
                &[
                    ("sendUpdates", "all".to_string()),
                    ("conferenceDataVersion", "1".to_string()),
                ],
                Some(payload),
                &headers,
            )
            .await?;
        resp.json().map_err(GoogleApiError::Connector)
    }

    pub async fn delete_event(
        &self,
        calendar_id: &str,
        event_id: &str,
        etag: Option<&str>,
    ) -> Result<(), GoogleApiError> {
        let encoded_cal = percent_encode_segment(calendar_id);
        let encoded_ev = percent_encode_segment(event_id);
        let mut headers = Vec::new();
        if let Some(tag) = etag.filter(|s| !s.is_empty()) {
            headers.push((IF_MATCH, tag.to_string()));
        }
        match self
            .http
            .delete(
                &self.url(&format!("/calendars/{encoded_cal}/events/{encoded_ev}")),
                &[("sendUpdates", "all".to_string())],
                &headers,
            )
            .await
        {
            Ok(_) => Ok(()),
            Err(err) if err.is_not_found() || err.is_gone() => Ok(()),
            Err(err) => Err(err),
        }
    }
}

pub struct GoogleCalendarConnector {
    client: GoogleCalendarClient,
    capabilities: CalendarCapabilities,
    account_id: AccountId,
    self_email: String,
    display_name: Option<String>,
    aliases: Vec<String>,
    calendar_default_reminders: HashMap<String, Vec<GoogleReminderOverride>>,
}

impl GoogleCalendarConnector {
    pub fn new(
        token_source: Arc<dyn BearerTokenProvider>,
        config: GoogleCalendarApiConfig,
        account_id: AccountId,
        self_email: impl Into<String>,
    ) -> Result<Self, ConnectorError> {
        let display_name = config.display_name.clone();
        let aliases = config.aliases.clone();
        let client = GoogleCalendarClient::new(token_source, config)?;
        Ok(Self {
            client,
            capabilities: CalendarCapabilities::google_api_default(),
            account_id,
            self_email: self_email.into(),
            display_name,
            aliases,
            calendar_default_reminders: HashMap::new(),
        })
    }

    pub fn identity_set(&self) -> AttendeeIdentitySet {
        AttendeeIdentitySet::new(self.self_email.clone())
            .with_display_name(self.display_name.clone())
            .with_aliases(self.aliases.clone())
    }

    pub async fn sync_all_calendars(
        &mut self,
        store: &dyn CalDavStoreExt,
        window: CalendarExpansionWindow,
    ) -> Result<Vec<CalendarDeltaApplyReport>, ConnectorError> {
        let remote_calendars = self.list_calendars().await?;
        let _ = store
            .save_calendar_capabilities(self.account_id, &self.capabilities)
            .await;
        let persisted = store
            .upsert_calendars(self.account_id, remote_calendars)
            .await?;

        let mut reports = Vec::with_capacity(persisted.len());
        for cal in persisted {
            if let Some(report) = self.sync_calendar_if_present(store, &cal, window).await? {
                reports.push(report);
            }
        }
        Ok(reports)
    }

    pub async fn sync_calendar_with_store(
        &mut self,
        store: &dyn CalDavStoreExt,
        calendar: &Calendar,
        window: CalendarExpansionWindow,
    ) -> Result<CalendarDeltaApplyReport, ConnectorError> {
        let (batch, full_replace) = self
            .fetch_events_with_cursor_recovery(calendar)
            .await
            .map_err(GoogleApiError::into_connector_error)?;
        self.apply_events_batch(store, calendar, batch, full_replace, window)
            .await
    }

    async fn sync_calendar_if_present(
        &mut self,
        store: &dyn CalDavStoreExt,
        calendar: &Calendar,
        window: CalendarExpansionWindow,
    ) -> Result<Option<CalendarDeltaApplyReport>, ConnectorError> {
        let (batch, full_replace) = match self.fetch_events_with_cursor_recovery(calendar).await {
            Ok(result) => result,
            Err(err) if err.is_not_found() && !calendar.is_primary => {
                tracing::warn!(
                    account_id = %self.account_id,
                    calendar_id = %calendar.id,
                    "skipping secondary Google Calendar that returned HTTP 404"
                );
                return Ok(None);
            }
            Err(err) => return Err(err.into_connector_error()),
        };
        let report = self
            .apply_events_batch(store, calendar, batch, full_replace, window)
            .await?;
        Ok(Some(report))
    }

    async fn fetch_events_with_cursor_recovery(
        &self,
        calendar: &Calendar,
    ) -> Result<(GoogleEventsPageBatch, bool), GoogleApiError> {
        let existing_token = calendar
            .sync_token_or_ctag
            .as_deref()
            .filter(|tok| !tok.is_empty());

        match self
            .client
            .list_events(&calendar.remote_id_or_href, existing_token)
            .await
        {
            Ok(batch) => Ok((batch, existing_token.is_none())),
            Err(err) if err.is_gone() || (err.is_not_found() && existing_token.is_some()) => {
                let fresh = self
                    .client
                    .list_events(&calendar.remote_id_or_href, None)
                    .await?;
                Ok((fresh, true))
            }
            Err(err) => Err(err),
        }
    }

    async fn apply_events_batch(
        &mut self,
        store: &dyn CalDavStoreExt,
        calendar: &Calendar,
        batch: GoogleEventsPageBatch,
        full_replace: bool,
        window: CalendarExpansionWindow,
    ) -> Result<CalendarDeltaApplyReport, ConnectorError> {
        let calendar_tz = batch
            .time_zone
            .as_deref()
            .filter(|tz| !tz.is_empty())
            .unwrap_or(&calendar.timezone_iana)
            .to_string();
        let default_reminders = if !batch.default_reminders.is_empty() {
            batch.default_reminders
        } else {
            self.calendar_default_reminders
                .get(&calendar.remote_id_or_href)
                .cloned()
                .unwrap_or_default()
        };

        let identity = self.identity_set();
        let mut master_uids_by_id: HashMap<String, String> = HashMap::new();
        for ev in &batch.events {
            if ev.recurring_event_id.is_none()
                && let Some(uid) = &ev.ical_uid
            {
                master_uids_by_id.insert(ev.id.clone(), uid.clone());
            }
        }

        let mut delta_items = Vec::with_capacity(batch.events.len());
        for ev in batch.events {
            let item = self
                .google_event_to_delta(
                    store,
                    calendar.id,
                    &calendar_tz,
                    &default_reminders,
                    &master_uids_by_id,
                    &identity,
                    ev,
                )
                .await?;
            if let Some(item) = item {
                delta_items.push(item);
            }
        }

        let next_cursor = batch
            .next_sync_token
            .map(|token| CalendarSyncCursor::SyncToken { token })
            .or(Some(CalendarSyncCursor::None));

        let report = store
            .apply_calendar_delta(
                self.account_id,
                calendar.id,
                delta_items,
                next_cursor,
                full_replace,
                window,
            )
            .await?;

        Ok(report)
    }

    #[allow(clippy::too_many_arguments)]
    async fn google_event_to_delta(
        &self,
        store: &dyn CalDavStoreExt,
        calendar_id: CalendarId,
        calendar_tz: &str,
        default_reminders: &[GoogleReminderOverride],
        master_uids_by_id: &HashMap<String, String>,
        identity: &AttendeeIdentitySet,
        ev: GoogleCalendarEvent,
    ) -> Result<Option<CalendarDeltaItem>, ConnectorError> {
        let status = parse_event_status(ev.status.as_deref());
        if status == EventStatus::Cancelled && ev.recurring_event_id.is_none() {
            return Ok(Some(CalendarDeltaItem::EventDeleted {
                remote_id_or_href: ev.id,
                ical_uid: ev.ical_uid,
            }));
        }

        let mut resolved_ical_uid = ev.ical_uid.clone();
        if resolved_ical_uid.is_none()
            && let Some(master_id) = &ev.recurring_event_id
        {
            if let Some(uid) = master_uids_by_id.get(master_id) {
                resolved_ical_uid = Some(uid.clone());
            } else if let Some(stored_master) = store
                .get_calendar_event_by_remote(calendar_id, master_id)
                .await?
            {
                resolved_ical_uid = Some(stored_master.ical_uid);
            }
        }

        if status == EventStatus::Cancelled && ev.recurring_event_id.is_some() {
            let Some(ical_uid) = resolved_ical_uid else {
                return Ok(Some(CalendarDeltaItem::EventDeleted {
                    remote_id_or_href: ev.id,
                    ical_uid: None,
                }));
            };
            let recurrence_id_utc = ev
                .original_start_time
                .as_ref()
                .and_then(|dt| parse_google_datetime(dt, calendar_tz).map(|p| p.utc));
            let Some(rec_utc) = recurrence_id_utc else {
                return Ok(Some(CalendarDeltaItem::EventDeleted {
                    remote_id_or_href: ev.id,
                    ical_uid: Some(ical_uid),
                }));
            };
            let event_id = EventId::new_v7();
            let model = CalendarEvent {
                id: event_id,
                calendar_id,
                account_id: self.account_id,
                remote_id_or_href: ev.id,
                remote_etag: ev.etag,
                ical_uid,
                recurrence_id_utc: Some(rec_utc),
                sequence: ev.sequence.unwrap_or(0),
                summary: ev.summary.unwrap_or_default(),
                description: ev.description.unwrap_or_default(),
                location: ev.location.filter(|s| !s.trim().is_empty()),
                conference_url: None,
                start_utc: rec_utc,
                end_utc: rec_utc,
                timezone_iana: calendar_tz.to_string(),
                is_all_day: ev
                    .original_start_time
                    .as_ref()
                    .is_some_and(|dt| dt.date.is_some()),
                all_day_start_date: None,
                all_day_end_date: None,
                rrule: None,
                rdates_utc: Vec::new(),
                exdates_utc: Vec::new(),
                status: EventStatus::Cancelled,
                organizer: None,
                organizer_dtstamp_utc: None,
                self_rsvp: None,
                raw_ics_relpath: None,
            };
            return Ok(Some(CalendarDeltaItem::EventUpserted {
                event: Box::new(model),
                attendees: Vec::new(),
                raw_ics: None,
            }));
        }

        let Some(start_raw) = ev.start.as_ref() else {
            return Ok(None);
        };
        let Some(parsed_start) = parse_google_datetime(start_raw, calendar_tz) else {
            return Ok(None);
        };
        let parsed_end = ev
            .end
            .as_ref()
            .and_then(|dt| parse_google_datetime(dt, calendar_tz))
            .unwrap_or_else(|| ParsedGoogleDateTime {
                utc: if parsed_start.is_all_day {
                    parsed_start.utc + Duration::days(1)
                } else {
                    parsed_start.utc + Duration::hours(1)
                },
                is_all_day: parsed_start.is_all_day,
                date: parsed_start.date.map(|d| d + Duration::days(1)),
                timezone: parsed_start.timezone.clone(),
            });

        let recurrence_id_utc = ev
            .original_start_time
            .as_ref()
            .and_then(|dt| parse_google_datetime(dt, calendar_tz).map(|p| p.utc));
        let (rrule, rdates_utc, exdates_utc) = parse_google_recurrence(&ev.recurrence, calendar_tz);
        let conference_url = extract_conference_url(&ev);
        let organizer = ev.organizer.as_ref().and_then(|org| {
            let email = org.email.as_deref()?.trim();
            if email.is_empty() {
                return None;
            }
            Some(EmailAddress::new(org.display_name.clone(), email))
        });

        let event_id = EventId::new_v7();
        let mut self_rsvp: Option<RsvpStatus> = None;
        let mut attendees = Vec::with_capacity(ev.attendees.len());
        for att in &ev.attendees {
            let is_self = att.is_self.unwrap_or(false) || identity.matches_address(&att.email);
            let partstat = parse_google_rsvp(att.response_status.as_deref());
            if is_self {
                self_rsvp = Some(partstat);
            }
            attendees.push(EventAttendee {
                event_id,
                email: att.email.trim().to_string(),
                display_name: att
                    .display_name
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string),
                is_organizer: att.organizer.unwrap_or(false),
                is_self,
                partstat,
                rsvp_requested: !att.organizer.unwrap_or(false),
                attendee_dtstamp_utc: None,
                comment: att
                    .comment
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string),
            });
        }

        let ical_uid = resolved_ical_uid.unwrap_or_else(|| ev.id.clone());
        let event = CalendarEvent {
            id: event_id,
            calendar_id,
            account_id: self.account_id,
            remote_id_or_href: ev.id.clone(),
            remote_etag: ev.etag.clone(),
            ical_uid,
            recurrence_id_utc,
            sequence: ev.sequence.unwrap_or(0),
            summary: ev.summary.clone().unwrap_or_default(),
            description: ev.description.clone().unwrap_or_default(),
            location: ev
                .location
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string),
            conference_url,
            start_utc: parsed_start.utc,
            end_utc: parsed_end.utc,
            timezone_iana: parsed_start.timezone,
            is_all_day: parsed_start.is_all_day,
            all_day_start_date: parsed_start.date,
            all_day_end_date: parsed_end.date,
            rrule,
            rdates_utc,
            exdates_utc,
            status,
            organizer,
            organizer_dtstamp_utc: None,
            self_rsvp,
            raw_ics_relpath: None,
        };

        let effective_reminders = match &ev.reminders {
            Some(rem) if !rem.use_default => rem.overrides.as_slice(),
            _ => default_reminders,
        };
        let raw_ics = synthesize_ics(
            &event,
            &attendees,
            ev.transparency.as_deref(),
            effective_reminders,
        );

        Ok(Some(CalendarDeltaItem::EventUpserted {
            event: Box::new(event),
            attendees,
            raw_ics: Some(raw_ics),
        }))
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
                let retry_at = now + Duration::milliseconds(backoff_ms as i64);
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
        &mut self,
        store: &dyn CalDavStoreExt,
        mutation: &CalendarOutboxMutation,
    ) -> Result<CalendarMutationReceipt, ConnectorError> {
        match &mutation.op {
            CalendarOutboxOp::UpsertEvent {
                calendar_id,
                event_id,
                expected_etag,
                change,
            } => {
                let calendar = require_writable_calendar(store, *calendar_id).await?;
                let target_event = store.get_calendar_event(*event_id).await?.ok_or_else(|| {
                    ConnectorError::Permanent(format!("event {event_id} missing from local store"))
                })?;
                if let Some(series_change) = change
                    && !series_change.pending.is_empty()
                {
                    return self
                        .send_series_change(
                            &calendar,
                            &target_event,
                            &series_change.pending,
                            expected_etag.as_deref(),
                        )
                        .await;
                }
                let attendees = store.get_event_attendees(target_event.id).await?;
                self.upsert_single_event(
                    &calendar,
                    &target_event,
                    &attendees,
                    expected_etag.as_deref(),
                )
                .await
            }
            CalendarOutboxOp::DeleteEvent {
                calendar_id,
                remote_id_or_href,
                expected_etag,
                ..
            } => {
                let calendar = require_writable_calendar(store, *calendar_id).await?;
                if is_unsynced_remote_id(remote_id_or_href) {
                    return Ok(CalendarMutationReceipt {
                        remote_id_or_href: remote_id_or_href.clone(),
                        new_etag: None,
                    });
                }
                self.delete_with_412_retry(
                    &calendar.remote_id_or_href,
                    remote_id_or_href,
                    expected_etag.as_deref(),
                )
                .await?;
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
                let calendar = require_writable_calendar(store, *calendar_id).await?;
                self.respond_to_invite(
                    store,
                    &calendar,
                    ical_uid,
                    *scope,
                    *response,
                    comment.as_deref(),
                )
                .await
            }
        }
    }

    async fn send_series_change(
        &self,
        calendar: &Calendar,
        target_event: &CalendarEvent,
        pending: &[CalendarSeriesMember],
        expected_etag: Option<&str>,
    ) -> Result<CalendarMutationReceipt, ConnectorError> {
        let mut master_remote_id: Option<String> = None;
        let mut receipt: Option<CalendarMutationReceipt> = None;

        // Upload master event first so single-occurrence overrides can resolve its remote ID.
        for member in pending
            .iter()
            .filter(|m| m.event.recurrence_id_utc.is_none())
        {
            let r = self
                .upsert_single_event(
                    calendar,
                    &member.event,
                    &member.attendees,
                    (member.event.id == target_event.id)
                        .then_some(expected_etag)
                        .flatten(),
                )
                .await?;
            master_remote_id = Some(r.remote_id_or_href.clone());
            if member.event.id == target_event.id || receipt.is_none() {
                receipt = Some(r);
            }
        }

        for member in pending
            .iter()
            .filter(|m| m.event.recurrence_id_utc.is_some())
        {
            let mut override_event = member.event.clone();
            if is_unsynced_remote_id(&override_event.remote_id_or_href)
                && let (Some(master_id), Some(rec_utc)) = (
                    master_remote_id.as_deref(),
                    override_event.recurrence_id_utc,
                )
            {
                let instance_id = self
                    .resolve_instance_id(
                        &calendar.remote_id_or_href,
                        master_id,
                        rec_utc,
                        override_event.is_all_day,
                    )
                    .await?;
                override_event.remote_id_or_href = instance_id;
            }
            let r = self
                .upsert_single_event(
                    calendar,
                    &override_event,
                    &member.attendees,
                    (member.event.id == target_event.id)
                        .then_some(expected_etag)
                        .flatten(),
                )
                .await?;
            if member.event.id == target_event.id || receipt.is_none() {
                receipt = Some(r);
            }
        }

        receipt.ok_or_else(|| {
            ConnectorError::Permanent("calendar series change had no pending events".to_string())
        })
    }

    async fn upsert_single_event(
        &self,
        calendar: &Calendar,
        event: &CalendarEvent,
        attendees: &[EventAttendee],
        expected_etag: Option<&str>,
    ) -> Result<CalendarMutationReceipt, ConnectorError> {
        let payload = event_to_google_payload(event, attendees);
        if is_unsynced_remote_id(&event.remote_id_or_href) {
            let created = self
                .client
                .create_event(&calendar.remote_id_or_href, &payload)
                .await
                .map_err(GoogleApiError::into_connector_error)?;
            return Ok(CalendarMutationReceipt {
                remote_id_or_href: created.id,
                new_etag: created.etag,
            });
        }

        let etag = expected_etag.or(event.remote_etag.as_deref());
        let updated = match self
            .client
            .patch_event(
                &calendar.remote_id_or_href,
                &event.remote_id_or_href,
                &payload,
                etag,
            )
            .await
        {
            Ok(ev) => ev,
            Err(err) if err.is_conflict_412() => {
                let fresh = self
                    .client
                    .get_event(&calendar.remote_id_or_href, &event.remote_id_or_href)
                    .await
                    .map_err(GoogleApiError::into_connector_error)?;
                self.client
                    .patch_event(
                        &calendar.remote_id_or_href,
                        &event.remote_id_or_href,
                        &payload,
                        fresh.etag.as_deref(),
                    )
                    .await
                    .map_err(GoogleApiError::into_connector_error)?
            }
            Err(err) => return Err(err.into_connector_error()),
        };

        Ok(CalendarMutationReceipt {
            remote_id_or_href: updated.id,
            new_etag: updated.etag,
        })
    }

    async fn delete_with_412_retry(
        &self,
        calendar_remote_id: &str,
        event_id: &str,
        expected_etag: Option<&str>,
    ) -> Result<(), ConnectorError> {
        match self
            .client
            .delete_event(calendar_remote_id, event_id, expected_etag)
            .await
        {
            Ok(()) => Ok(()),
            Err(err) if err.is_conflict_412() => {
                let fresh = self
                    .client
                    .get_event(calendar_remote_id, event_id)
                    .await
                    .map_err(GoogleApiError::into_connector_error)?;
                self.client
                    .delete_event(calendar_remote_id, event_id, fresh.etag.as_deref())
                    .await
                    .map_err(GoogleApiError::into_connector_error)
            }
            Err(err) => Err(err.into_connector_error()),
        }
    }

    async fn resolve_instance_id(
        &self,
        calendar_remote_id: &str,
        master_event_id: &str,
        recurrence_id_utc: DateTime<Utc>,
        is_all_day: bool,
    ) -> Result<String, ConnectorError> {
        let original_start = recurrence_id_utc.to_rfc3339();
        if let Ok(instances) = self
            .client
            .list_instances(calendar_remote_id, master_event_id, &original_start)
            .await
            && let Some(first) = instances.into_iter().next()
        {
            return Ok(first.id);
        }
        let suffix = if is_all_day {
            recurrence_id_utc.format("%Y%m%d").to_string()
        } else {
            recurrence_id_utc.format("%Y%m%dT%H%M%SZ").to_string()
        };
        Ok(format!("{master_event_id}_{suffix}"))
    }

    async fn respond_to_invite(
        &self,
        store: &dyn CalDavStoreExt,
        calendar: &Calendar,
        ical_uid: &str,
        scope: RecurrenceScope,
        response: RsvpStatus,
        comment: Option<&str>,
    ) -> Result<CalendarMutationReceipt, ConnectorError> {
        let mut local_events = store
            .get_events_by_ical_uid(self.account_id, ical_uid)
            .await?;
        local_events.retain(|ev| ev.calendar_id == calendar.id);

        let target_event = match scope {
            RecurrenceScope::SingleOccurrence { recurrence_id_utc } => local_events
                .iter()
                .find(|ev| ev.recurrence_id_utc == Some(recurrence_id_utc))
                .or_else(|| {
                    local_events
                        .iter()
                        .find(|ev| ev.recurrence_id_utc.is_none())
                })
                .or_else(|| local_events.first()),
            RecurrenceScope::EntireSeries => local_events
                .iter()
                .find(|ev| ev.recurrence_id_utc.is_none())
                .or_else(|| local_events.first()),
        }
        .ok_or_else(|| {
            ConnectorError::Permanent(format!(
                "no local Google Calendar event found for UID {ical_uid}"
            ))
        })?;

        if is_unsynced_remote_id(&target_event.remote_id_or_href) {
            return Err(ConnectorError::Refused(format!(
                "event {ical_uid} has not synced to Google Calendar yet"
            )));
        }

        let target_remote_id = match scope {
            RecurrenceScope::SingleOccurrence { recurrence_id_utc }
                if target_event.recurrence_id_utc.is_none() =>
            {
                self.resolve_instance_id(
                    &calendar.remote_id_or_href,
                    &target_event.remote_id_or_href,
                    recurrence_id_utc,
                    target_event.is_all_day,
                )
                .await?
            }
            _ => target_event.remote_id_or_href.clone(),
        };

        let identity = self.identity_set();
        let response_str = rsvp_to_google_status(response);
        let comment_clean = comment
            .map(str::trim)
            .filter(|c| !c.is_empty())
            .map(normalize_text_nfc);

        let (mut remote_attendees, fresh_etag) = match self
            .client
            .get_event(&calendar.remote_id_or_href, &target_remote_id)
            .await
        {
            Ok(ev) => (ev.attendees, ev.etag),
            Err(err) if err.is_not_found() => {
                let stored = store.get_event_attendees(target_event.id).await?;
                let mapped = stored.iter().map(model_attendee_to_google).collect();
                (mapped, target_event.remote_etag.clone())
            }
            Err(err) => return Err(err.into_connector_error()),
        };

        let mut updated_self = false;
        for att in &mut remote_attendees {
            if att.is_self.unwrap_or(false) || identity.matches_address(&att.email) {
                att.response_status = Some(response_str.to_string());
                if let Some(c) = comment_clean.as_ref() {
                    att.comment = Some(c.clone());
                }
                updated_self = true;
            }
        }
        if !updated_self {
            remote_attendees.push(GoogleEventAttendee {
                email: self.self_email.clone(),
                display_name: self.display_name.as_deref().map(normalize_text_nfc),
                organizer: None,
                is_self: Some(true),
                response_status: Some(response_str.to_string()),
                comment: comment_clean,
                optional: None,
            });
        }

        let payload = json!({ "attendees": remote_attendees });
        let patched = self
            .client
            .patch_event(
                &calendar.remote_id_or_href,
                &target_remote_id,
                &payload,
                fresh_etag.as_deref(),
            )
            .await
            .map_err(GoogleApiError::into_connector_error)?;

        Ok(CalendarMutationReceipt {
            remote_id_or_href: patched.id,
            new_etag: patched.etag,
        })
    }
}

#[async_trait]
impl CalendarSyncDriver for GoogleCalendarConnector {
    fn capabilities(&self) -> &CalendarCapabilities {
        &self.capabilities
    }

    async fn list_calendars(&mut self) -> Result<Vec<RemoteCalendar>, ConnectorError> {
        let entries = self
            .client
            .list_calendars()
            .await
            .map_err(GoogleApiError::into_connector_error)?;
        self.calendar_default_reminders.clear();
        let mut calendars = Vec::with_capacity(entries.len());
        for entry in entries {
            if !entry.default_reminders.is_empty() {
                self.calendar_default_reminders
                    .insert(entry.id.clone(), entry.default_reminders.clone());
            }
            calendars.push(calendar_entry_to_remote(entry));
        }
        Ok(calendars)
    }

    async fn pull_calendar_delta(
        &mut self,
        remote_calendar_id: &str,
        cursor: Option<&CalendarSyncCursor>,
        sink: &mut dyn SyncBatchSink<CalendarDeltaItem>,
    ) -> Result<CalendarSyncCursor, ConnectorError> {
        let token = match cursor {
            Some(CalendarSyncCursor::SyncToken { token }) if !token.is_empty() => {
                Some(token.as_str())
            }
            _ => None,
        };
        let batch = match self.client.list_events(remote_calendar_id, token).await {
            Ok(batch) => batch,
            Err(err) if err.is_gone() => {
                return Err(ConnectorError::CursorExpired(
                    "Google Calendar syncToken expired (HTTP 410)".to_string(),
                ));
            }
            Err(err) => return Err(err.into_connector_error()),
        };

        let calendar_tz = batch.time_zone.as_deref().unwrap_or("UTC");
        let identity = self.identity_set();
        let default_reminders = &batch.default_reminders;
        let calendar_id = CalendarId::new_v7();
        let mut items = Vec::with_capacity(batch.events.len());
        let mut master_uids_by_id: HashMap<String, String> = HashMap::new();
        for ev in &batch.events {
            if ev.recurring_event_id.is_none()
                && let Some(uid) = &ev.ical_uid
            {
                master_uids_by_id.insert(ev.id.clone(), uid.clone());
            }
        }
        for ev in batch.events {
            if parse_event_status(ev.status.as_deref()) == EventStatus::Cancelled
                && ev.recurring_event_id.is_none()
            {
                items.push(CalendarDeltaItem::EventDeleted {
                    remote_id_or_href: ev.id,
                    ical_uid: ev.ical_uid,
                });
                continue;
            }
            if let Some(delta) = google_event_to_delta_stateless(
                self.account_id,
                calendar_id,
                calendar_tz,
                default_reminders,
                &master_uids_by_id,
                &identity,
                ev,
            ) {
                items.push(delta);
            }
        }
        if !items.is_empty() {
            sink.push_batch(items).await?;
        }
        Ok(batch
            .next_sync_token
            .map(|token| CalendarSyncCursor::SyncToken { token })
            .unwrap_or(CalendarSyncCursor::None))
    }
}

fn google_event_to_delta_stateless(
    account_id: AccountId,
    calendar_id: CalendarId,
    calendar_tz: &str,
    default_reminders: &[GoogleReminderOverride],
    master_uids_by_id: &HashMap<String, String>,
    identity: &AttendeeIdentitySet,
    ev: GoogleCalendarEvent,
) -> Option<CalendarDeltaItem> {
    let status = parse_event_status(ev.status.as_deref());
    let start_raw = ev.start.as_ref()?;
    let parsed_start = parse_google_datetime(start_raw, calendar_tz)?;
    let parsed_end = ev
        .end
        .as_ref()
        .and_then(|dt| parse_google_datetime(dt, calendar_tz))
        .unwrap_or_else(|| ParsedGoogleDateTime {
            utc: parsed_start.utc + Duration::hours(1),
            is_all_day: parsed_start.is_all_day,
            date: parsed_start.date.map(|d| d + Duration::days(1)),
            timezone: parsed_start.timezone.clone(),
        });
    let recurrence_id_utc = ev
        .original_start_time
        .as_ref()
        .and_then(|dt| parse_google_datetime(dt, calendar_tz).map(|p| p.utc));
    let (rrule, rdates_utc, exdates_utc) = parse_google_recurrence(&ev.recurrence, calendar_tz);
    let ical_uid = ev
        .ical_uid
        .clone()
        .or_else(|| {
            ev.recurring_event_id
                .as_ref()
                .and_then(|mid| master_uids_by_id.get(mid).cloned())
        })
        .unwrap_or_else(|| ev.id.clone());
    let event_id = EventId::new_v7();
    let mut self_rsvp = None;
    let attendees: Vec<EventAttendee> = ev
        .attendees
        .iter()
        .map(|att| {
            let is_self = att.is_self.unwrap_or(false) || identity.matches_address(&att.email);
            let partstat = parse_google_rsvp(att.response_status.as_deref());
            if is_self {
                self_rsvp = Some(partstat);
            }
            EventAttendee {
                event_id,
                email: att.email.trim().to_string(),
                display_name: att.display_name.clone(),
                is_organizer: att.organizer.unwrap_or(false),
                is_self,
                partstat,
                rsvp_requested: !att.organizer.unwrap_or(false),
                attendee_dtstamp_utc: None,
                comment: att.comment.clone(),
            }
        })
        .collect();
    let organizer = ev.organizer.as_ref().and_then(|o| {
        let email = o.email.as_deref()?.trim();
        (!email.is_empty()).then(|| EmailAddress::new(o.display_name.clone(), email))
    });
    let event = CalendarEvent {
        id: event_id,
        calendar_id,
        account_id,
        remote_id_or_href: ev.id.clone(),
        remote_etag: ev.etag.clone(),
        ical_uid,
        recurrence_id_utc,
        sequence: ev.sequence.unwrap_or(0),
        summary: ev.summary.clone().unwrap_or_default(),
        description: ev.description.clone().unwrap_or_default(),
        location: ev.location.clone(),
        conference_url: extract_conference_url(&ev),
        start_utc: parsed_start.utc,
        end_utc: parsed_end.utc,
        timezone_iana: parsed_start.timezone,
        is_all_day: parsed_start.is_all_day,
        all_day_start_date: parsed_start.date,
        all_day_end_date: parsed_end.date,
        rrule,
        rdates_utc,
        exdates_utc,
        status,
        organizer,
        organizer_dtstamp_utc: None,
        self_rsvp,
        raw_ics_relpath: None,
    };
    let effective_reminders = match &ev.reminders {
        Some(rem) if !rem.use_default => rem.overrides.as_slice(),
        _ => default_reminders,
    };
    let raw_ics = synthesize_ics(
        &event,
        &attendees,
        ev.transparency.as_deref(),
        effective_reminders,
    );
    Some(CalendarDeltaItem::EventUpserted {
        event: Box::new(event),
        attendees,
        raw_ics: Some(raw_ics),
    })
}

pub(crate) fn calendar_entry_to_remote(entry: GoogleCalendarEntry) -> RemoteCalendar {
    let display_name = entry
        .summary_override
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            entry
                .summary
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
        })
        .unwrap_or(&entry.id)
        .to_string();
    let color_hex = entry
        .background_color
        .as_deref()
        .and_then(parse_hex_color)
        .unwrap_or(DEFAULT_CALENDAR_COLOR_HEX);
    let timezone_iana = entry
        .time_zone
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("UTC")
        .to_string();
    let is_writable = matches!(entry.access_role.as_deref(), Some("owner" | "writer"));
    RemoteCalendar {
        remote_id_or_href: entry.id,
        display_name,
        color_hex,
        timezone_iana,
        is_primary: entry.primary.unwrap_or(false),
        is_writable,
    }
}

async fn require_writable_calendar(
    store: &dyn CalDavStoreExt,
    calendar_id: CalendarId,
) -> Result<Calendar, ConnectorError> {
    let calendar = store
        .get_calendar(calendar_id)
        .await?
        .ok_or_else(|| ConnectorError::Permanent(format!("calendar {calendar_id} not found")))?;
    if !calendar.is_writable {
        return Err(ConnectorError::Permanent(format!(
            "calendar '{}' is read-only",
            calendar.display_name
        )));
    }
    Ok(calendar)
}

fn is_unsynced_remote_id(remote_id: &str) -> bool {
    let trimmed = remote_id.trim();
    trimmed.is_empty() || trimmed.starts_with("local-ev-")
}

fn parse_hex_color(raw: &str) -> Option<u32> {
    let trimmed = raw.trim().trim_start_matches('#');
    if trimmed.len() == 6 {
        u32::from_str_radix(trimmed, 16).ok()
    } else {
        None
    }
}

fn parse_event_status(raw: Option<&str>) -> EventStatus {
    match raw.map(str::to_ascii_lowercase).as_deref() {
        Some("tentative") => EventStatus::Tentative,
        Some("cancelled" | "canceled") => EventStatus::Cancelled,
        _ => EventStatus::Confirmed,
    }
}

fn parse_google_rsvp(raw: Option<&str>) -> RsvpStatus {
    match raw.map(str::to_ascii_lowercase).as_deref() {
        Some("accepted") => RsvpStatus::Accepted,
        Some("tentative") => RsvpStatus::Tentative,
        Some("declined") => RsvpStatus::Declined,
        _ => RsvpStatus::NeedsAction,
    }
}

fn rsvp_to_google_status(status: RsvpStatus) -> &'static str {
    match status {
        RsvpStatus::NeedsAction => "needsAction",
        RsvpStatus::Accepted => "accepted",
        RsvpStatus::Tentative => "tentative",
        RsvpStatus::Declined => "declined",
    }
}

struct ParsedGoogleDateTime {
    utc: DateTime<Utc>,
    is_all_day: bool,
    date: Option<NaiveDate>,
    timezone: String,
}

fn parse_google_datetime(
    dt: &GoogleEventDateTime,
    calendar_tz: &str,
) -> Option<ParsedGoogleDateTime> {
    if let Some(date_str) = dt.date.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        let date = NaiveDate::parse_from_str(date_str, "%Y-%m-%d").ok()?;
        let utc = date.and_hms_opt(0, 0, 0)?.and_utc();
        return Some(ParsedGoogleDateTime {
            utc,
            is_all_day: true,
            date: Some(date),
            timezone: dt
                .time_zone
                .clone()
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| calendar_tz.to_string()),
        });
    }
    let raw = dt
        .date_time
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())?;
    let utc = DateTime::parse_from_rfc3339(raw).ok()?.with_timezone(&Utc);
    let timezone = dt
        .time_zone
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(calendar_tz)
        .to_string();
    Some(ParsedGoogleDateTime {
        utc,
        is_all_day: false,
        date: None,
        timezone,
    })
}

fn extract_conference_url(ev: &GoogleCalendarEvent) -> Option<String> {
    if let Some(conf) = &ev.conference_data {
        if let Some(video_url) = conf.entry_points.iter().find_map(|ep| {
            let is_video = ep
                .entry_point_type
                .as_deref()
                .is_some_and(|t| t.eq_ignore_ascii_case("video"));
            if !is_video {
                return None;
            }
            ep.uri
                .as_deref()
                .and_then(pigeon_core::ical::sanitize_meeting_url)
        }) {
            return Some(video_url);
        }
        if let Some(http_url) = conf.entry_points.iter().find_map(|ep| {
            ep.uri
                .as_deref()
                .and_then(pigeon_core::ical::sanitize_meeting_url)
        }) {
            return Some(http_url);
        }
    }
    ev.hangout_link
        .as_deref()
        .and_then(pigeon_core::ical::sanitize_meeting_url)
}

fn parse_google_recurrence(
    lines: &[String],
    default_tz: &str,
) -> (Option<String>, Vec<DateTime<Utc>>, Vec<DateTime<Utc>>) {
    let mut rrule = None;
    let mut rdates = Vec::new();
    let mut exdates = Vec::new();

    for line in lines {
        let trimmed = line.trim();
        let upper = trimmed.to_ascii_uppercase();
        if upper.starts_with("RRULE:") {
            let val = trimmed[6..].trim();
            if !val.is_empty() {
                rrule = Some(val.to_string());
            }
        } else if upper.starts_with("EXDATE") {
            exdates.extend(parse_ical_date_list_line(trimmed, default_tz));
        } else if upper.starts_with("RDATE") {
            rdates.extend(parse_ical_date_list_line(trimmed, default_tz));
        }
    }

    (rrule, rdates, exdates)
}

fn parse_ical_date_list_line(line: &str, default_tz: &str) -> Vec<DateTime<Utc>> {
    let Some((head, values)) = line.split_once(':') else {
        return Vec::new();
    };
    let tzid = head
        .split(';')
        .skip(1)
        .find_map(|param| {
            let (k, v) = param.split_once('=')?;
            k.eq_ignore_ascii_case("TZID").then_some(v.trim())
        })
        .unwrap_or(default_tz);
    let tz: Tz = tzid.parse().unwrap_or(Tz::UTC);

    let mut out = Vec::new();
    for raw in values.split(',').map(str::trim).filter(|s| !s.is_empty()) {
        if raw.len() == 8
            && let Ok(date) = NaiveDate::parse_from_str(raw, "%Y%m%d")
            && let Some(naive) = date.and_hms_opt(0, 0, 0)
        {
            out.push(naive.and_utc());
        } else if raw.ends_with('Z')
            && let Ok(naive) = NaiveDateTime::parse_from_str(raw, "%Y%m%dT%H%M%SZ")
        {
            out.push(naive.and_utc());
        } else if let Ok(naive) = NaiveDateTime::parse_from_str(raw, "%Y%m%dT%H%M%S")
            && let Some(local) = tz.from_local_datetime(&naive).earliest()
        {
            out.push(local.with_timezone(&Utc));
        }
    }
    out
}

fn event_to_google_payload(event: &CalendarEvent, attendees: &[EventAttendee]) -> Value {
    let (start, end) = if event.is_all_day {
        let start_date = event
            .all_day_start_date
            .unwrap_or_else(|| event.start_utc.date_naive());
        let end_date = event.all_day_end_date.unwrap_or_else(|| {
            event
                .end_utc
                .date_naive()
                .max(start_date + Duration::days(1))
        });
        (
            GoogleEventDateTime {
                date: Some(start_date.format("%Y-%m-%d").to_string()),
                date_time: None,
                time_zone: None,
            },
            GoogleEventDateTime {
                date: Some(end_date.format("%Y-%m-%d").to_string()),
                date_time: None,
                time_zone: None,
            },
        )
    } else {
        let tz = (!event.timezone_iana.trim().is_empty()).then(|| event.timezone_iana.clone());
        (
            GoogleEventDateTime {
                date: None,
                date_time: Some(event.start_utc.to_rfc3339()),
                time_zone: tz.clone(),
            },
            GoogleEventDateTime {
                date: None,
                date_time: Some(event.end_utc.to_rfc3339()),
                time_zone: tz,
            },
        )
    };

    let mut map = serde_json::Map::new();
    map.insert(
        "summary".to_string(),
        json!(normalize_text_nfc(&event.summary)),
    );
    map.insert(
        "description".to_string(),
        json!(normalize_text_nfc(&event.description)),
    );
    if let Some(location) = &event.location {
        map.insert("location".to_string(), json!(normalize_text_nfc(location)));
    }
    map.insert("start".to_string(), json!(start));
    map.insert("end".to_string(), json!(end));
    map.insert(
        "status".to_string(),
        json!(match event.status {
            EventStatus::Confirmed => "confirmed",
            EventStatus::Tentative => "tentative",
            EventStatus::Cancelled => "cancelled",
        }),
    );
    if !event.ical_uid.is_empty() && is_unsynced_remote_id(&event.remote_id_or_href) {
        map.insert("iCalUID".to_string(), json!(event.ical_uid));
    }
    if event.recurrence_id_utc.is_none() {
        let mut recurrence = Vec::new();
        if let Some(rrule) = event
            .rrule
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let line = if rrule.to_ascii_uppercase().starts_with("RRULE:") {
                rrule.to_string()
            } else {
                format!("RRULE:{rrule}")
            };
            recurrence.push(line);
        }
        if !event.exdates_utc.is_empty() {
            let formatted: Vec<String> = event
                .exdates_utc
                .iter()
                .map(|dt| dt.format("%Y%m%dT%H%M%SZ").to_string())
                .collect();
            recurrence.push(format!("EXDATE:{}", formatted.join(",")));
        }
        if !recurrence.is_empty() {
            map.insert("recurrence".to_string(), json!(recurrence));
        }
    }
    if !attendees.is_empty() {
        let mapped: Vec<GoogleEventAttendee> =
            attendees.iter().map(model_attendee_to_google).collect();
        map.insert("attendees".to_string(), json!(mapped));
    }
    Value::Object(map)
}

fn model_attendee_to_google(att: &EventAttendee) -> GoogleEventAttendee {
    GoogleEventAttendee {
        email: att.email.clone(),
        display_name: att.display_name.as_deref().map(normalize_text_nfc),
        organizer: att.is_organizer.then_some(true),
        is_self: att.is_self.then_some(true),
        response_status: Some(rsvp_to_google_status(att.partstat).to_string()),
        comment: att.comment.as_deref().map(normalize_text_nfc),
        optional: None,
    }
}

fn synthesize_ics(
    event: &CalendarEvent,
    attendees: &[EventAttendee],
    transparency: Option<&str>,
    reminders: &[GoogleReminderOverride],
) -> String {
    let summary_nfc = normalize_text_nfc(&event.summary);
    let mut lines = vec![
        "BEGIN:VCALENDAR".to_string(),
        "VERSION:2.0".to_string(),
        "PRODID:-//Pigeon//Google Calendar API v3//EN".to_string(),
        "BEGIN:VEVENT".to_string(),
        format!("UID:{}", escape_ics_text(&event.ical_uid)),
        format!("SEQUENCE:{}", event.sequence),
        format!("SUMMARY:{}", escape_ics_text(&summary_nfc)),
    ];
    if !event.description.is_empty() {
        lines.push(format!(
            "DESCRIPTION:{}",
            escape_ics_text(&normalize_text_nfc(&event.description))
        ));
    }
    if let Some(loc) = &event.location {
        lines.push(format!(
            "LOCATION:{}",
            escape_ics_text(&normalize_text_nfc(loc))
        ));
    }
    if let Some(url) = &event.conference_url {
        lines.push(format!("X-GOOGLE-CONFERENCE:{url}"));
    }
    if event.is_all_day {
        let start = event
            .all_day_start_date
            .unwrap_or_else(|| event.start_utc.date_naive());
        let end = event
            .all_day_end_date
            .unwrap_or_else(|| event.end_utc.date_naive());
        lines.push(format!("DTSTART;VALUE=DATE:{}", start.format("%Y%m%d")));
        lines.push(format!("DTEND;VALUE=DATE:{}", end.format("%Y%m%d")));
    } else {
        lines.push(format!(
            "DTSTART:{}",
            event.start_utc.format("%Y%m%dT%H%M%SZ")
        ));
        lines.push(format!("DTEND:{}", event.end_utc.format("%Y%m%dT%H%M%SZ")));
    }
    if let Some(rec) = event.recurrence_id_utc {
        lines.push(format!("RECURRENCE-ID:{}", rec.format("%Y%m%dT%H%M%SZ")));
    }
    if let Some(rrule) = &event.rrule {
        lines.push(format!("RRULE:{rrule}"));
    }
    if !event.exdates_utc.is_empty() {
        let ex: Vec<String> = event
            .exdates_utc
            .iter()
            .map(|d| d.format("%Y%m%dT%H%M%SZ").to_string())
            .collect();
        lines.push(format!("EXDATE:{}", ex.join(",")));
    }
    lines.push(format!(
        "STATUS:{}",
        event.status.as_str().to_ascii_uppercase()
    ));
    let transp = if transparency.is_some_and(|t| t.eq_ignore_ascii_case("transparent")) {
        "TRANSPARENT"
    } else {
        "OPAQUE"
    };
    lines.push(format!("TRANSP:{transp}"));
    if let Some(org) = &event.organizer {
        if let Some(name) = &org.name {
            lines.push(format!(
                "ORGANIZER;CN={}:mailto:{}",
                escape_ics_param(&normalize_text_nfc(name)),
                org.email
            ));
        } else {
            lines.push(format!("ORGANIZER:mailto:{}", org.email));
        }
    }
    for att in attendees {
        let mut params = vec![format!("PARTSTAT={}", att.partstat.as_ical_partstat())];
        if let Some(name) = &att.display_name {
            params.push(format!(
                "CN={}",
                escape_ics_param(&normalize_text_nfc(name))
            ));
        }
        lines.push(format!(
            "ATTENDEE;{}:mailto:{}",
            params.join(";"),
            att.email
        ));
    }
    for rem in reminders {
        if rem.minutes >= 0 {
            lines.push("BEGIN:VALARM".to_string());
            lines.push("ACTION:DISPLAY".to_string());
            lines.push(format!("DESCRIPTION:{}", escape_ics_text(&summary_nfc)));
            lines.push(format!("TRIGGER:-PT{}M", rem.minutes));
            lines.push("END:VALARM".to_string());
        }
    }
    lines.push("END:VEVENT".to_string());
    lines.push("END:VCALENDAR".to_string());
    format!("{}\r\n", lines.join("\r\n"))
}

fn escape_ics_text(input: &str) -> String {
    input
        .replace('\\', "\\\\")
        .replace('\n', "\\n")
        .replace('\r', "")
        .replace(';', "\\;")
        .replace(',', "\\,")
}

fn escape_ics_param(input: &str) -> String {
    let cleaned = input.replace(['"', '\r', '\n'], "");
    if cleaned.contains([';', ':', ',']) {
        format!("\"{cleaned}\"")
    } else {
        cleaned
    }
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
    fn event_to_google_payload_and_synthesized_ics_normalize_nfd_hangul_to_nfc() {
        let nfd = |s: &str| -> String { s.nfd().collect() };
        let summary_nfc = "2026년 사업계획서";
        let description_nfc = "분기별 목표 점검";
        let location_nfc = "서울 본사 9층";
        let organizer_nfc = "김민건";
        let attendee_nfc = "이수진";
        let comment_nfc = "참석합니다";

        let start = Utc.with_ymd_and_hms(2026, 12, 29, 5, 0, 0).unwrap();
        let end = start + Duration::hours(1);
        let event = CalendarEvent {
            id: EventId::new_v7(),
            calendar_id: CalendarId::new_v7(),
            account_id: AccountId::new_v7(),
            remote_id_or_href: "local-ev-1".to_string(),
            remote_etag: None,
            ical_uid: "gcal-nfc@acme.io".to_string(),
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
            organizer: Some(EmailAddress::new(Some(nfd(organizer_nfc)), "min@acme.io")),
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
            partstat: RsvpStatus::Accepted,
            rsvp_requested: true,
            attendee_dtstamp_utc: None,
            comment: Some(nfd(comment_nfc)),
        }];

        let payload = event_to_google_payload(&event, &attendees);
        assert_eq!(payload["summary"].as_str(), Some(summary_nfc));
        assert_eq!(payload["description"].as_str(), Some(description_nfc));
        assert_eq!(payload["location"].as_str(), Some(location_nfc));
        assert_eq!(
            payload["attendees"][0]["displayName"].as_str(),
            Some(attendee_nfc)
        );
        assert_eq!(
            payload["attendees"][0]["comment"].as_str(),
            Some(comment_nfc)
        );
        assert!(!contains_nfd_hangul_jamo(&payload.to_string()));

        let ics = synthesize_ics(&event, &attendees, None, &[]);
        assert!(ics.contains(&format!("SUMMARY:{summary_nfc}")), "{ics}");
        assert!(
            ics.contains(&format!("DESCRIPTION:{description_nfc}")),
            "{ics}"
        );
        assert!(ics.contains(&format!("LOCATION:{location_nfc}")), "{ics}");
        assert!(ics.contains(&format!("CN={organizer_nfc}")), "{ics}");
        assert!(ics.contains(&format!("CN={attendee_nfc}")), "{ics}");
        assert!(!contains_nfd_hangul_jamo(&ics));
    }
}
