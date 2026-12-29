use chrono::{DateTime, Duration, NaiveTime, Utc};
use pigeon_connector::driver::CalendarExpansionWindow;
use pigeon_core::ical::Tz;
use pigeon_core::model::{
    AccountId, Calendar, CalendarEvent, CalendarId, CalendarOccurrence, EmailAddress,
    EventAttendee, RecurrenceScope,
};
use pigeon_core::recurrence::{
    EventDraft, EventSeries, OccurrenceWindow, SeriesError, is_recurring, recurrence_id_of,
};
use pigeon_store::{CalendarSeriesKey, CalendarSeriesReceipt};

use crate::bridge::{BackendError, CalendarEventCardVm, CalendarEventUpsertRequest};
use crate::local_time::local_time;

const FALLBACK_CALENDAR_COLOR: u32 = 0x3b82f6;

/// The occurrence a calendar action started from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CalendarEventRef {
    pub account_id: AccountId,
    pub calendar_id: CalendarId,
    pub ical_uid: String,
    /// `None` for an event that does not repeat.
    pub recurrence_id_utc: Option<DateTime<Utc>>,
}

impl CalendarEventRef {
    pub(crate) fn series_key(&self) -> CalendarSeriesKey {
        CalendarSeriesKey {
            account_id: self.account_id,
            calendar_id: self.calendar_id,
            ical_uid: self.ical_uid.clone(),
        }
    }
}

/// The series changes one calendar action made, in order. Moving an event between calendars
/// makes two.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CalendarUndoReceipt {
    pub changes: Vec<CalendarSeriesReceipt>,
}

impl CalendarEventCardVm {
    pub fn event_ref(&self) -> CalendarEventRef {
        CalendarEventRef {
            account_id: self.account_id,
            calendar_id: self.calendar_id,
            ical_uid: self.ical_uid.clone(),
            recurrence_id_utc: self.recurrence_id_utc,
        }
    }

    /// All-day times as UTC midnights, the form edits use. Cards show them in `tz`.
    pub(crate) fn edit_span(&self, tz: Tz) -> (DateTime<Utc>, DateTime<Utc>) {
        if !self.is_all_day {
            return (self.start_utc, self.end_utc);
        }
        let midnight = |instant: DateTime<Utc>| {
            let date = local_time(instant, tz).date_naive();
            date.and_time(NaiveTime::MIN).and_utc()
        };
        (midnight(self.start_utc), midnight(self.end_utc))
    }

    /// A save request that changes nothing yet.
    pub(crate) fn upsert_request(&self, tz: Tz) -> CalendarEventUpsertRequest {
        let (start_utc, end_utc) = self.edit_span(tz);
        CalendarEventUpsertRequest {
            account_id: self.account_id,
            calendar_id: self.calendar_id,
            existing: Some(self.event_ref()),
            scope: RecurrenceScope::EntireSeries,
            summary: self.summary.clone(),
            description: self.description.clone(),
            location: self.location.clone(),
            conference_url: self.conference_url.clone(),
            start_utc,
            end_utc,
            is_all_day: self.is_all_day,
            rrule: self.rrule_text.clone(),
            guests: pigeon_core::recurrence::guests_of(&self.attendees),
        }
    }
}

pub(crate) fn event_draft(
    request: &CalendarEventUpsertRequest,
    timezone: Tz,
    self_address: EmailAddress,
) -> EventDraft {
    EventDraft {
        summary: request.summary.clone(),
        description: request.description.clone(),
        location: request.location.clone(),
        conference_url: request.conference_url.clone(),
        start_utc: request.start_utc,
        end_utc: request.end_utc,
        is_all_day: request.is_all_day,
        rrule: request.rrule.clone(),
        guests: request.guests.clone(),
        timezone,
        self_address,
    }
}

pub(crate) fn edit_in_scope(
    mut series: EventSeries,
    recurrence_id: Option<DateTime<Utc>>,
    scope: RecurrenceScope,
    draft: &EventDraft,
    now: DateTime<Utc>,
) -> Result<EventSeries, SeriesError> {
    match scope {
        RecurrenceScope::SingleOccurrence { recurrence_id_utc } => {
            series.edit_occurrence(recurrence_id_utc, draft, now)?;
        }
        RecurrenceScope::EntireSeries => series.edit_series(recurrence_id, draft, now)?,
    }
    Ok(series)
}

pub(crate) fn delete_in_scope(
    mut series: EventSeries,
    recurrence_id: Option<DateTime<Utc>>,
    scope: RecurrenceScope,
    now: DateTime<Utc>,
) -> Result<EventSeries, SeriesError> {
    // Someone invited to single dates of a series holds overrides without the series itself.
    let lone_occurrence = recurrence_id.filter(|_| !series.repeats());
    let removed = match scope {
        RecurrenceScope::SingleOccurrence { recurrence_id_utc } => Some(recurrence_id_utc),
        RecurrenceScope::EntireSeries => lone_occurrence,
    };
    match removed {
        Some(recurrence_id) => {
            series.remove_occurrence(recurrence_id, now)?;
            Ok(series)
        }
        None => Ok(EventSeries::default()),
    }
}

/// Series errors are written for the user, so they go on screen without a technical prefix.
pub(crate) fn calendar_error_message(err: BackendError) -> String {
    match err {
        BackendError::Failed(message) => message,
        BackendError::NotFound(_) => SeriesError::EventNotFound.to_string(),
    }
}

/// The span that stored occurrences cover, like the one CalDAV sync expands into.
pub(crate) fn stored_occurrence_window(display_tz: Tz) -> OccurrenceWindow {
    let window = CalendarExpansionWindow::rolling_around(Utc::now(), display_tz);
    OccurrenceWindow {
        start: window.window_start,
        end: window.window_end,
        display_tz,
    }
}

/// Whether the stored occurrences answer a query. Sync may have run a while ago, so the last
/// weeks of the window do not count.
pub(crate) fn is_stored(start: DateTime<Utc>, end: DateTime<Utc>, display_tz: Tz) -> bool {
    let stored = stored_occurrence_window(display_tz);
    start >= stored.start + Duration::days(7) && end <= stored.end - Duration::days(30)
}

/// `series_master` is the event itself, or the master of an override.
pub(crate) fn occurrence_card(
    occurrence: CalendarOccurrence,
    event: &CalendarEvent,
    attendees: Vec<EventAttendee>,
    series_master: Option<&CalendarEvent>,
    calendar: Option<&Calendar>,
    display_tz: Tz,
) -> CalendarEventCardVm {
    CalendarEventCardVm {
        event_id: event.id,
        calendar_id: event.calendar_id,
        account_id: event.account_id,
        recurrence_id_utc: recurrence_id_of(event, &occurrence, display_tz),
        ical_uid: occurrence.ical_uid,
        remote_id_or_href: event.remote_id_or_href.clone(),
        remote_etag: event.remote_etag.clone(),
        summary: event.summary.clone(),
        description: event.description.clone(),
        location: event.location.clone(),
        conference_url: event.conference_url.clone(),
        start_utc: occurrence.occurrence_start,
        end_utc: occurrence.occurrence_end,
        is_all_day: occurrence.is_all_day,
        calendar_color_hex: calendar.map_or(FALLBACK_CALENDAR_COLOR, |calendar| calendar.color_hex),
        calendar_name: calendar.map_or_else(
            || "Calendar".to_string(),
            |calendar| calendar.display_name.clone(),
        ),
        is_writable: calendar.is_none_or(|calendar| calendar.is_writable),
        is_recurring: series_master.is_some_and(is_recurring),
        rrule_text: series_master.and_then(|master| master.rrule.clone()),
        sequence: event.sequence,
        organizer: event.organizer.clone(),
        self_rsvp: occurrence.self_rsvp_status.or(event.self_rsvp),
        attendees,
    }
}
