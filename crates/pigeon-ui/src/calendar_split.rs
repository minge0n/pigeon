use chrono::{DateTime, Duration, Utc};
use pigeon_core::ical::Tz;
use pigeon_core::model::{
    AccountId, CalendarEvent, CalendarId, CalendarSeriesMember, EmailAddress, EventId, RsvpStatus,
};
use pigeon_core::recurrence::{EventDraft, EventSeries, OccurrenceWindow, SeriesError, guests_of};

use crate::bridge::{BackendError, CalendarEventUpsertRequest, rejected};
use crate::calendar_series::CalendarEventRef;

/// A repeating event that is cut in two at one of its occurrences.
pub(crate) struct SplitSeries {
    pub earlier: EventSeries,
    pub later: EventSeries,
}

/// The parts of a repeat rule without the ones that say when it ends.
fn endless_parts(rrule: &str) -> impl Iterator<Item = &str> {
    rrule
        .trim_start_matches("RRULE:")
        .split(';')
        .filter(|part| {
            let key = part.split('=').next().unwrap_or_default();
            !part.is_empty() && !matches!(key.to_ascii_uppercase().as_str(), "COUNT" | "UNTIL")
        })
}

fn with_end(rrule: &str, end: String) -> String {
    let mut parts: Vec<&str> = endless_parts(rrule).collect();
    parts.push(&end);
    parts.join(";")
}

fn count_of(rrule: &str) -> Option<usize> {
    rrule.split(';').find_map(|part| {
        let (key, value) = part.trim_start_matches("RRULE:").split_once('=')?;
        let is_count = key.eq_ignore_ascii_case("COUNT");
        is_count.then(|| value.trim().parse().ok()).flatten()
    })
}

/// How often the rule alone happens before `end`. Removed occurrences count too.
fn occurrences_before(master: &CalendarEvent, end: DateTime<Utc>) -> Result<usize, SeriesError> {
    let mut rule_only = master.clone();
    rule_only.exdates_utc.clear();
    rule_only.rdates_utc.clear();
    let window = OccurrenceWindow {
        start: master.start_utc - Duration::days(1),
        end,
        display_tz: Tz::UTC,
    };
    let series = EventSeries::from_members(vec![CalendarSeriesMember {
        event: rule_only,
        attendees: Vec::new(),
    }]);
    let occurrences = series.occurrences(&window)?;
    Ok(occurrences
        .iter()
        .filter(|occurrence| occurrence.occurrence_start < end)
        .count())
}

fn draft_of(member: &CalendarSeriesMember, rrule: String) -> EventDraft {
    let event = &member.event;
    EventDraft {
        summary: event.summary.clone(),
        description: event.description.clone(),
        location: event.location.clone(),
        conference_url: event.conference_url.clone(),
        start_utc: event.start_utc,
        end_utc: event.end_utc,
        is_all_day: event.is_all_day,
        rrule: Some(rrule),
        guests: guests_of(&member.attendees),
        timezone: Tz::UTC,
        self_address: event
            .organizer
            .clone()
            .unwrap_or_else(|| EmailAddress::new(None::<String>, "")),
    }
}

fn master_and_rule(series: &EventSeries) -> Result<(CalendarSeriesMember, String), SeriesError> {
    let master = series
        .members()
        .find(|member| member.event.recurrence_id_utc.is_none())
        .ok_or(SeriesError::EventNotFound)?;
    let rrule = master
        .event
        .rrule
        .clone()
        .ok_or(SeriesError::UnsupportedShift)?;
    Ok((master.clone(), rrule))
}

/// Whether nothing comes before the occurrence, so that it and what follows are the whole series.
pub(crate) fn starts_with(series: &EventSeries, recurrence_id: DateTime<Utc>) -> bool {
    master_and_rule(series).is_ok_and(|(master, _)| recurrence_id <= master.event.start_utc)
}

/// Ends the series right before one of its occurrences.
fn end_before(
    series: EventSeries,
    recurrence_id: DateTime<Utc>,
    now: DateTime<Utc>,
) -> Result<EventSeries, SeriesError> {
    let (master, rrule) = master_and_rule(&series)?;
    let until = if master.event.is_all_day {
        let last_day = recurrence_id - Duration::days(1);
        format!("UNTIL={}", last_day.format("%Y%m%d"))
    } else {
        let last_second = recurrence_id - Duration::seconds(1);
        format!("UNTIL={}", last_second.format("%Y%m%dT%H%M%SZ"))
    };
    let draft = draft_of(&master, with_end(&rrule, until));
    let mut members = series.into_members();
    for member in &mut members {
        member.event.rdates_utc.retain(|date| *date < recurrence_id);
    }
    let mut earlier = EventSeries::from_members(members);
    earlier.edit_series(None, &draft, now)?;
    Ok(earlier)
}

/// Everything from an occurrence on as a series of its own, not changed yet. Changed and removed
/// occurrences come along, and the guests are asked again.
fn continue_from(
    series: &EventSeries,
    recurrence_id: DateTime<Utc>,
    (account_id, calendar_id): (AccountId, CalendarId),
) -> Result<EventSeries, SeriesError> {
    let (master, rrule) = master_and_rule(series)?;
    let rest = match count_of(&rrule) {
        Some(count) => {
            let left = count.saturating_sub(occurrences_before(&master.event, recurrence_id)?);
            with_end(&rrule, format!("COUNT={}", left.max(1)))
        }
        None => rrule,
    };
    let uid = format!("{}@pigeon.local", EventId::new_v7());
    let members = series
        .clone()
        .moved_to(account_id, calendar_id)
        .into_members()
        .into_iter()
        .filter(|member| {
            let id = member.event.recurrence_id_utc;
            id.is_none_or(|id| id >= recurrence_id)
        })
        .map(|mut member| {
            let event = &mut member.event;
            event.ical_uid = uid.clone();
            event.sequence = 0;
            event.raw_ics_relpath = None;
            if event.recurrence_id_utc.is_none() {
                let length = event.end_utc - event.start_utc;
                event.start_utc = recurrence_id;
                event.end_utc = recurrence_id + length;
                event.all_day_start_date = event.is_all_day.then(|| event.start_utc.date_naive());
                event.all_day_end_date = event.is_all_day.then(|| event.end_utc.date_naive());
                event.rrule = Some(rest.clone());
                event.exdates_utc.retain(|date| *date >= recurrence_id);
                event.rdates_utc.retain(|date| *date >= recurrence_id);
            }
            for attendee in &mut member.attendees {
                if !attendee.is_self && !attendee.is_organizer {
                    attendee.partstat = RsvpStatus::NeedsAction;
                }
            }
            member
        })
        .collect();
    Ok(EventSeries::from_members(members))
}

/// Applies an edit to an occurrence and everything after it. What came before keeps its old form.
pub(crate) fn split_series(
    series: EventSeries,
    recurrence_id: DateTime<Utc>,
    target: (AccountId, CalendarId),
    draft: &EventDraft,
    now: DateTime<Utc>,
) -> Result<SplitSeries, SeriesError> {
    let (_, old_rule) = master_and_rule(&series)?;
    let mut later = continue_from(&series, recurrence_id, target)?;
    let keeps_rule = draft.rrule.as_ref() == Some(&old_rule);
    let rrule = if keeps_rule {
        Some(master_and_rule(&later)?.1)
    } else {
        draft.rrule.clone()
    };
    let draft = EventDraft {
        rrule,
        ..draft.clone()
    };
    later.edit_series(Some(recurrence_id), &draft, now)?;
    Ok(SplitSeries {
        earlier: end_before(series, recurrence_id, now)?,
        later,
    })
}

/// The occurrence an edit starts from. Only an occurrence of a series has others after it.
pub(crate) fn occurrence_in(
    request: &CalendarEventUpsertRequest,
) -> Result<(CalendarEventRef, DateTime<Utc>), BackendError> {
    let existing = request
        .existing
        .clone()
        .ok_or_else(|| rejected(SeriesError::EventNotFound))?;
    let recurrence_id = recurrence_id_in(&existing)?;
    Ok((existing, recurrence_id))
}

pub(crate) fn recurrence_id_in(event: &CalendarEventRef) -> Result<DateTime<Utc>, BackendError> {
    event
        .recurrence_id_utc
        .ok_or_else(|| rejected(SeriesError::OccurrenceNotFound))
}

/// Without anything before the occurrence, nothing is left of the series.
pub(crate) fn end_series_before(
    series: EventSeries,
    recurrence_id: DateTime<Utc>,
) -> Result<EventSeries, SeriesError> {
    if starts_with(&series, recurrence_id) {
        return Ok(EventSeries::default());
    }
    end_before(series, recurrence_id, Utc::now())
}
