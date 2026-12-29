use chrono::{DateTime, Duration, NaiveDate, NaiveDateTime, NaiveTime, Utc};
use pigeon_ai::tasks::ExtractedCalendarDraft;
use pigeon_core::ical::{Tz, local_date_time_to_utc};
use pigeon_core::model::{Calendar, CalendarId, EmailAddress, RecurrenceScope};

use crate::bridge::CalendarEventUpsertRequest;
use crate::calendar_editor::new_event_calendar;
use crate::recipient_field::{is_deliverable, parse_recipient};

/// A new event that AI worked out. It is only a proposal until the user saves it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EventPrefill {
    pub title: String,
    /// All-day events run from one local midnight to another.
    pub start: DateTime<Utc>,
    pub end: DateTime<Utc>,
    pub is_all_day: bool,
    pub location: Option<String>,
    pub notes: String,
    pub guests: Vec<EmailAddress>,
    /// `None` takes the calendar that new events go to.
    pub calendar_id: Option<CalendarId>,
}

/// When an event takes place, the way [`EventPrefill`] has it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct EventTime {
    pub(crate) start: DateTime<Utc>,
    pub(crate) end: DateTime<Utc>,
    pub(crate) is_all_day: bool,
}

#[derive(Debug, Clone, Copy)]
enum Moment {
    At(DateTime<Utc>),
    On(NaiveDate),
}

impl Moment {
    /// Models leave out the offset now and then. They mean the clock on the wall.
    fn parse(text: &str, tz: Tz) -> Option<Self> {
        let text = text.trim();
        if let Ok(instant) = DateTime::parse_from_rfc3339(text) {
            return Some(Self::At(instant.to_utc()));
        }
        if let Ok(date) = NaiveDate::parse_from_str(text, "%Y-%m-%d") {
            return Some(Self::On(date));
        }
        ["%Y-%m-%dT%H:%M:%S", "%Y-%m-%dT%H:%M", "%Y-%m-%d %H:%M"]
            .iter()
            .find_map(|format| NaiveDateTime::parse_from_str(text, format).ok())
            .map(|local| Self::At(local_date_time_to_utc(local.date(), local.time(), tz)))
    }

    fn first_day(self, tz: Tz) -> NaiveDate {
        match self {
            Self::At(instant) => instant.with_timezone(&tz).date_naive(),
            Self::On(date) => date,
        }
    }

    /// A date names the last day itself. A midnight is where the day before it ends.
    fn last_day(self, tz: Tz) -> NaiveDate {
        match self {
            Self::At(instant) => (instant - Duration::seconds(1))
                .with_timezone(&tz)
                .date_naive(),
            Self::On(date) => date,
        }
    }
}

impl EventTime {
    /// `None` when the start is not a time at all. An event without a usable end takes
    /// `default_length`.
    pub(crate) fn parse(
        start: &str,
        end: Option<&str>,
        is_all_day: bool,
        default_length: Duration,
        tz: Tz,
    ) -> Option<Self> {
        let start = Moment::parse(start, tz)?;
        let end = end.and_then(|end| Moment::parse(end, tz));
        if let (Moment::At(start), false) = (start, is_all_day) {
            let end = match end {
                Some(Moment::At(end)) if end > start => end,
                _ => start + default_length,
            };
            return Some(Self {
                start,
                end,
                is_all_day: false,
            });
        }
        let first = start.first_day(tz);
        let last = end.map_or(first, |end| end.last_day(tz)).max(first);
        let midnight = |date| local_date_time_to_utc(date, NaiveTime::MIN, tz);
        Some(Self {
            start: midnight(first),
            end: midnight(last.succ_opt()?),
            is_all_day: true,
        })
    }
}

pub(crate) fn guests_from(addresses: &[String]) -> Vec<EmailAddress> {
    addresses
        .iter()
        .filter_map(|address| parse_recipient(address))
        .filter(is_deliverable)
        .collect()
}

impl EventPrefill {
    /// The event that a message is about. Without a time in the message it gets `fallback`.
    pub(crate) fn from_message(
        draft: ExtractedCalendarDraft,
        own_addresses: &[String],
        fallback: EventTime,
        tz: Tz,
    ) -> Self {
        let length = fallback.end - fallback.start;
        let time = draft
            .start
            .as_deref()
            .and_then(|start| {
                EventTime::parse(start, draft.end.as_deref(), draft.all_day, length, tz)
            })
            .unwrap_or(fallback);
        let (location, notes) = match (draft.location, draft.conference_url) {
            (Some(place), Some(link)) if !place.contains(&link) => (Some(place), link),
            (Some(place), _) => (Some(place), String::new()),
            (None, link) => (link, String::new()),
        };
        let is_own = |guest: &EmailAddress| {
            let mut own = own_addresses.iter();
            own.any(|address| address.eq_ignore_ascii_case(&guest.email))
        };
        let mut guests = guests_from(&draft.attendees);
        guests.retain(|guest| !is_own(guest));
        Self {
            title: draft.title.unwrap_or_default(),
            start: time.start,
            end: time.end,
            is_all_day: time.is_all_day,
            location,
            notes,
            guests,
            calendar_id: None,
        }
    }

    /// The calendar this goes to. `None` when the user has none that takes events.
    pub(crate) fn calendar<'a>(
        &self,
        calendars: &'a [Calendar],
        default: Option<CalendarId>,
    ) -> Option<&'a Calendar> {
        new_event_calendar(calendars, self.calendar_id.or(default))
    }

    pub(crate) fn save_request(&self, calendar: &Calendar, tz: Tz) -> CalendarEventUpsertRequest {
        // All-day events are stored between UTC midnights.
        let stored = |instant: DateTime<Utc>| match self.is_all_day {
            true => {
                let date = instant.with_timezone(&tz).date_naive();
                date.and_time(NaiveTime::MIN).and_utc()
            }
            false => instant,
        };
        CalendarEventUpsertRequest {
            account_id: calendar.account_id,
            calendar_id: calendar.id,
            existing: None,
            scope: RecurrenceScope::EntireSeries,
            summary: self.title.clone(),
            description: self.notes.clone(),
            location: self.location.clone(),
            conference_url: pigeon_core::ical::extract_conference_url(&[
                self.location.as_deref(),
                Some(&self.notes),
            ]),
            start_utc: stored(self.start),
            end_utc: stored(self.end),
            is_all_day: self.is_all_day,
            rrule: None,
            guests: self.guests.clone(),
        }
    }
}

#[cfg(test)]
mod tests {
    use chrono::TimeZone;

    use super::*;

    const SEOUL: Tz = Tz::Asia__Seoul;

    fn local(day: u32, hour: u32) -> DateTime<Utc> {
        let local = SEOUL.with_ymd_and_hms(2026, 6, day, hour, 0, 0);
        local.single().expect("a time").to_utc()
    }

    fn time(start: &str, end: Option<&str>, is_all_day: bool) -> Option<EventTime> {
        EventTime::parse(start, end, is_all_day, Duration::hours(1), SEOUL)
    }

    #[test]
    fn a_time_without_an_offset_is_the_time_on_the_wall() {
        let expected = Some(EventTime {
            start: local(9, 15),
            end: local(9, 16),
            is_all_day: false,
        });
        assert_eq!(
            time(
                "2026-06-09T15:00:00+09:00",
                Some("2026-06-09T07:00:00Z"),
                false
            ),
            expected
        );
        assert_eq!(time("2026-06-09T15:00", None, false), expected);
        assert_eq!(
            time("2026-06-09T15:00:00", Some("2026-06-09T14:00:00"), false),
            expected,
            "an end before the start is no end"
        );
        assert_eq!(time("next Tuesday", None, false), None);
    }

    #[test]
    fn whole_days_end_on_the_day_that_was_named() {
        let days = |last: u32| {
            Some(EventTime {
                start: local(9, 0),
                end: local(last + 1, 0),
                is_all_day: true,
            })
        };
        assert_eq!(time("2026-06-09", None, false), days(9));
        assert_eq!(time("2026-06-09", Some("2026-06-11"), true), days(11));
        assert_eq!(
            time(
                "2026-06-09T00:00:00+09:00",
                Some("2026-06-10T00:00:00+09:00"),
                true
            ),
            days(9),
            "a midnight closes the day before it"
        );
    }

    #[test]
    fn a_message_fills_in_only_what_it_says() {
        let fallback = EventTime {
            start: local(1, 9),
            end: local(1, 10),
            is_all_day: false,
        };
        let draft = ExtractedCalendarDraft {
            found: true,
            title: Some("Kickoff".to_string()),
            start: None,
            end: None,
            all_day: false,
            location: Some("Room 4".to_string()),
            conference_url: Some("https://meet.example.com/abc".to_string()),
            attendees: ["ME@acme.dev", "Ana <ana@acme.dev>", "the design team"]
                .map(str::to_string)
                .to_vec(),
            confidence: 0.5,
            source_quote: None,
        };
        let own = ["me@acme.dev".to_string()];
        let event = EventPrefill::from_message(draft, &own, fallback, SEOUL);
        assert_eq!((event.start, event.end), (fallback.start, fallback.end));
        assert_eq!(event.location.as_deref(), Some("Room 4"));
        assert_eq!(event.notes, "https://meet.example.com/abc");
        let guests: Vec<&str> = event.guests.iter().map(|it| it.email.as_str()).collect();
        assert_eq!(guests, ["ana@acme.dev"], "neither the user nor a mere name");
    }

    #[test]
    fn whole_days_are_saved_between_utc_midnights() {
        let calendar = Calendar {
            id: CalendarId::new_v7(),
            account_id: pigeon_core::model::AccountId::new_v7(),
            remote_id_or_href: String::new(),
            display_name: "Work".to_string(),
            color_hex: 0,
            timezone_iana: "Asia/Seoul".to_string(),
            is_primary: true,
            is_writable: true,
            is_visible: true,
            sync_token_or_ctag: None,
        };
        let event = EventPrefill {
            title: "Offsite".to_string(),
            start: local(9, 0),
            end: local(11, 0),
            is_all_day: true,
            location: None,
            notes: String::new(),
            guests: Vec::new(),
            calendar_id: None,
        };
        let request = event.save_request(&calendar, SEOUL);
        let utc = |day| Utc.with_ymd_and_hms(2026, 6, day, 0, 0, 0).unwrap();
        assert_eq!((request.start_utc, request.end_utc), (utc(9), utc(11)));
    }
}
