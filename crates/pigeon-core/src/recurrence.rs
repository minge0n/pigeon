use chrono::{DateTime, Datelike, Duration, NaiveDate, NaiveDateTime, NaiveTime, Utc, Weekday};
use thiserror::Error;

use crate::ical::{
    IcalError, MAX_OCCURRENCES_PER_SERIES, Tz, expand_calendar_series, expand_events_in_window,
    local_date_time_to_utc, resolve_timezone, series_starts,
};
use crate::model::{
    AccountId, CalendarEvent, CalendarId, CalendarOccurrence, CalendarSeriesChange,
    CalendarSeriesMember, EmailAddress, EventAttendee, EventId, EventStatus, RsvpStatus,
};

const WEEKDAY_CODES: [&str; 7] = ["MO", "TU", "WE", "TH", "FR", "SA", "SU"];

#[derive(Debug, Error)]
pub enum SeriesError {
    #[error("This event no longer exists")]
    EventNotFound,

    #[error("This occurrence no longer exists")]
    OccurrenceNotFound,

    #[error("An event must end after it starts")]
    EndsBeforeStart,

    #[error("This repeat pattern can't follow that change. Change only this event instead")]
    UnsupportedShift,

    #[error("This repeat pattern never happens. Choose a different one")]
    NoOccurrences,

    #[error(transparent)]
    Ical(#[from] IcalError),
}

/// Everything the event editor can change. All-day events use UTC midnights with an exclusive
/// end, like the stored event model.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EventDraft {
    pub summary: String,
    pub description: String,
    pub location: Option<String>,
    pub conference_url: Option<String>,
    pub start_utc: DateTime<Utc>,
    pub end_utc: DateTime<Utc>,
    pub is_all_day: bool,
    pub rrule: Option<String>,
    pub guests: Vec<EmailAddress>,
    /// The zone the user read and entered the times in.
    pub timezone: Tz,
    /// Becomes the organizer when the event gets its first guest.
    pub self_address: EmailAddress,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NewEventIds {
    pub event_id: EventId,
    pub calendar_id: CalendarId,
    pub account_id: AccountId,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OccurrenceWindow {
    pub start: DateTime<Utc>,
    pub end: DateTime<Utc>,
    pub display_tz: Tz,
}

/// All `VEVENT`s that share a UID in one calendar.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EventSeries {
    master: Option<CalendarSeriesMember>,
    overrides: Vec<CalendarSeriesMember>,
}

impl EventSeries {
    pub fn from_members(members: Vec<CalendarSeriesMember>) -> Self {
        let (mut masters, overrides): (Vec<_>, Vec<_>) = members
            .into_iter()
            .partition(|member| member.event.recurrence_id_utc.is_none());
        Self {
            master: masters.pop(),
            overrides,
        }
    }

    pub fn new_event(
        ids: NewEventIds,
        draft: &EventDraft,
        now: DateTime<Utc>,
    ) -> Result<Self, SeriesError> {
        ensure_ends_after_start(draft)?;
        let mut member = CalendarSeriesMember {
            event: CalendarEvent {
                id: ids.event_id,
                calendar_id: ids.calendar_id,
                account_id: ids.account_id,
                remote_id_or_href: String::new(),
                remote_etag: None,
                ical_uid: format!("{}@pigeon.local", ids.event_id),
                recurrence_id_utc: None,
                sequence: 0,
                summary: String::new(),
                description: String::new(),
                location: None,
                conference_url: None,
                start_utc: draft.start_utc,
                end_utc: draft.end_utc,
                timezone_iana: draft.timezone.name().to_string(),
                is_all_day: draft.is_all_day,
                all_day_start_date: None,
                all_day_end_date: None,
                rrule: draft.rrule.clone(),
                rdates_utc: Vec::new(),
                exdates_utc: Vec::new(),
                status: EventStatus::Confirmed,
                organizer: None,
                organizer_dtstamp_utc: Some(now),
                self_rsvp: Some(RsvpStatus::Accepted),
                raw_ics_relpath: None,
            },
            attendees: Vec::new(),
        };
        apply_draft(&mut member, draft);
        let series = Self {
            master: Some(member),
            overrides: Vec::new(),
        };
        series.ensure_has_occurrences()?;
        Ok(series)
    }

    /// The same event for another calendar. The UID stays, so replies and copies on other
    /// devices still match it.
    pub fn moved_to(self, account_id: AccountId, calendar_id: CalendarId) -> Self {
        let members = self
            .into_members()
            .into_iter()
            .map(|mut member| {
                member.event.id = EventId::new_v7();
                member.event.account_id = account_id;
                member.event.calendar_id = calendar_id;
                member.event.remote_id_or_href = String::new();
                member.event.remote_etag = None;
                for attendee in &mut member.attendees {
                    attendee.event_id = member.event.id;
                }
                member
            })
            .collect();
        Self::from_members(members)
    }

    pub fn into_members(self) -> Vec<CalendarSeriesMember> {
        self.master.into_iter().chain(self.overrides).collect()
    }

    pub fn members(&self) -> impl Iterator<Item = &CalendarSeriesMember> {
        self.master.iter().chain(&self.overrides)
    }

    pub fn is_empty(&self) -> bool {
        self.master.is_none() && self.overrides.is_empty()
    }

    pub fn repeats(&self) -> bool {
        self.master
            .as_ref()
            .is_some_and(|master| is_recurring(&master.event))
    }

    pub fn occurrences(
        &self,
        window: &OccurrenceWindow,
    ) -> Result<Vec<CalendarOccurrence>, IcalError> {
        let overrides: Vec<CalendarEvent> = self
            .overrides
            .iter()
            .map(|member| member.event.clone())
            .collect();
        if let Some(master) = &self.master {
            expand_calendar_series(
                &master.event,
                &overrides,
                window.start,
                window.end,
                window.display_tz,
            )
        } else {
            expand_events_in_window(&overrides, window.start, window.end, window.display_tz)
        }
    }

    /// The occurrence as the calendar shows it: its override, or an instance of the master.
    pub fn occurrence(
        &self,
        recurrence_id: Option<DateTime<Utc>>,
    ) -> Result<CalendarSeriesMember, SeriesError> {
        if let Some(existing) = self.override_at(recurrence_id) {
            return Ok(existing.clone());
        }
        let master = self.master.as_ref().ok_or(SeriesError::EventNotFound)?;
        let Some(recurrence_id) = recurrence_id.filter(|_| self.repeats()) else {
            return Ok(master.clone());
        };
        if !has_instance(&master.event, recurrence_id)? {
            return Err(SeriesError::OccurrenceNotFound);
        }
        let mut instance = master.clone();
        let duration = master.event.end_utc - master.event.start_utc;
        set_times(
            &mut instance.event,
            recurrence_id,
            recurrence_id + duration,
            master.event.is_all_day,
        );
        Ok(instance)
    }

    fn override_at(&self, recurrence_id: Option<DateTime<Utc>>) -> Option<&CalendarSeriesMember> {
        let recurrence_id = recurrence_id?;
        self.overrides
            .iter()
            .find(|member| member.event.recurrence_id_utc == Some(recurrence_id))
    }

    /// Changes one occurrence by adding or updating its detached override.
    pub fn edit_occurrence(
        &mut self,
        recurrence_id: DateTime<Utc>,
        draft: &EventDraft,
        now: DateTime<Utc>,
    ) -> Result<(), SeriesError> {
        ensure_ends_after_start(draft)?;
        if self.override_at(Some(recurrence_id)).is_none() {
            if !self.repeats() {
                return self.edit_series(None, draft, now);
            }
            let mut detached = self.occurrence(Some(recurrence_id))?;
            detached.event.id = EventId::new_v7();
            detached.event.recurrence_id_utc = Some(recurrence_id);
            detached.event.rrule = None;
            detached.event.rdates_utc.clear();
            detached.event.exdates_utc.clear();
            for attendee in &mut detached.attendees {
                attendee.event_id = detached.event.id;
            }
            self.overrides.push(detached);
        }

        let target = self
            .overrides
            .iter_mut()
            .find(|member| member.event.recurrence_id_utc == Some(recurrence_id))
            .ok_or(SeriesError::OccurrenceNotFound)?;
        apply_draft(target, draft);
        target.event.rrule = None;
        mark_edited(&mut target.event, now);
        Ok(())
    }

    /// Removes one occurrence with an `EXDATE`. The series can be empty afterwards.
    pub fn remove_occurrence(
        &mut self,
        recurrence_id: DateTime<Utc>,
        now: DateTime<Utc>,
    ) -> Result<(), SeriesError> {
        let had_override = self.override_at(Some(recurrence_id)).is_some();
        self.overrides
            .retain(|member| member.event.recurrence_id_utc != Some(recurrence_id));

        let Some(master) = self.master.as_mut() else {
            return if had_override {
                Ok(())
            } else {
                Err(SeriesError::OccurrenceNotFound)
            };
        };
        if !had_override && !has_instance(&master.event, recurrence_id)? {
            return Err(SeriesError::OccurrenceNotFound);
        }
        insert_instant(&mut master.event.exdates_utc, recurrence_id);
        mark_edited(&mut master.event, now);

        if !self.has_occurrences()? {
            self.master = None;
        }
        Ok(())
    }

    /// Applies what the user changed on one occurrence to every occurrence. `touched` is the
    /// `RECURRENCE-ID` of the occurrence the draft came from.
    pub fn edit_series(
        &mut self,
        touched: Option<DateTime<Utc>>,
        draft: &EventDraft,
        now: DateTime<Utc>,
    ) -> Result<(), SeriesError> {
        ensure_ends_after_start(draft)?;
        let baseline = self.occurrence(touched)?;
        if self.master.is_none() {
            let recurrence_id = touched.ok_or(SeriesError::EventNotFound)?;
            return self.edit_occurrence(recurrence_id, draft, now);
        }
        if !self.repeats() {
            return self.edit_single_event(draft, now);
        }
        self.apply_to_all(touched, &baseline, draft, now)
    }

    fn edit_single_event(
        &mut self,
        draft: &EventDraft,
        now: DateTime<Utc>,
    ) -> Result<(), SeriesError> {
        let master = self.master.as_mut().ok_or(SeriesError::EventNotFound)?;
        let is_zoned = resolve_timezone(&master.event.timezone_iana) != Some(Tz::UTC);
        apply_draft(master, draft);
        if draft.rrule.is_some() && !draft.is_all_day && !is_zoned {
            master.event.timezone_iana = draft.timezone.name().to_string();
        }
        master.event.rrule = draft.rrule.clone();
        mark_edited(&mut master.event, now);
        self.ensure_has_occurrences()
    }

    fn apply_to_all(
        &mut self,
        touched: Option<DateTime<Utc>>,
        baseline: &CalendarSeriesMember,
        draft: &EventDraft,
        now: DateTime<Utc>,
    ) -> Result<(), SeriesError> {
        let touched_override = self.override_at(touched).map(|member| member.event.id);
        let master = self.master.as_mut().ok_or(SeriesError::EventNotFound)?;
        let old_master = master.event.clone();
        let is_new_rule = draft.rrule != old_master.rrule;
        if is_new_rule && draft.rrule.is_none() {
            return self.stop_repeating(draft, now);
        }

        let times_changed = (draft.start_utc, draft.end_utc, draft.is_all_day)
            != (
                baseline.event.start_utc,
                baseline.event.end_utc,
                baseline.event.is_all_day,
            );
        let shift = SeriesShift::between(&old_master, &baseline.event, draft);
        if times_changed {
            shift_master(
                &mut master.event,
                &old_master,
                &baseline.event,
                draft,
                &shift,
            );
            if !is_new_rule {
                let touched_date = touched.map(|id| shift.local_date(shift.apply(id)));
                shift_rule(&mut master.event, &old_master, &shift, touched_date)?;
            }
        }
        if is_new_rule {
            master.event.rrule = draft.rrule.clone();
        }
        let mut exceptions = ShiftedInstances::new(&old_master, &master.event, shift);
        if times_changed {
            for exdate in &old_master.exdates_utc {
                insert_instant(&mut master.event.exdates_utc, exceptions.shifted(*exdate)?);
            }
        }
        apply_changed_details(master, baseline, draft);
        mark_edited(&mut master.event, now);
        let new_master = master.event.clone();

        for member in &mut self.overrides {
            if times_changed && let Some(recurrence_id) = member.event.recurrence_id_utc {
                let follows_time = keeps_series_time(&member.event, &old_master);
                let shifted = exceptions.shifted(recurrence_id)?;
                member.event.recurrence_id_utc = Some(shifted);
                if follows_time {
                    let duration = new_master.end_utc - new_master.start_utc;
                    member.event.timezone_iana = new_master.timezone_iana.clone();
                    set_times(
                        &mut member.event,
                        shifted,
                        shifted + duration,
                        new_master.is_all_day,
                    );
                }
            }
            if Some(member.event.id) == touched_override {
                apply_draft(member, draft);
            } else {
                follow_master_details(&mut member.event, &old_master, &new_master);
                if guests_differ(&baseline.attendees, &draft.guests) {
                    set_guests(member, draft);
                }
            }
            mark_edited(&mut member.event, now);
        }

        if is_new_rule {
            self.drop_exceptions_outside_rule()?;
        } else if times_changed
            && touched_override.is_none()
            && let Some(touched) = touched
            && !has_instance(&new_master, exceptions.shift.apply(touched))?
        {
            return Err(SeriesError::UnsupportedShift);
        }
        self.ensure_has_occurrences()
    }

    /// Keeps the occurrence the user was looking at as a single event.
    fn stop_repeating(
        &mut self,
        draft: &EventDraft,
        now: DateTime<Utc>,
    ) -> Result<(), SeriesError> {
        let master = self.master.as_mut().ok_or(SeriesError::EventNotFound)?;
        apply_draft(master, draft);
        master.event.rrule = None;
        master.event.rdates_utc.clear();
        master.event.exdates_utc.clear();
        mark_edited(&mut master.event, now);
        self.overrides.clear();
        Ok(())
    }

    fn drop_exceptions_outside_rule(&mut self) -> Result<(), SeriesError> {
        let Some(master) = self.master.as_mut() else {
            return Ok(());
        };
        let mut rule_only = master.event.clone();
        rule_only.exdates_utc.clear();

        let mut kept_exdates = Vec::new();
        for exdate in std::mem::take(&mut master.event.exdates_utc) {
            if has_instance(&rule_only, exdate)? {
                kept_exdates.push(exdate);
            }
        }
        master.event.exdates_utc = kept_exdates;

        let mut kept_overrides = Vec::new();
        for member in std::mem::take(&mut self.overrides) {
            if let Some(recurrence_id) = member.event.recurrence_id_utc
                && is_recurring(&rule_only)
                && has_instance(&rule_only, recurrence_id)?
            {
                kept_overrides.push(member);
            }
        }
        self.overrides = kept_overrides;
        Ok(())
    }

    fn has_occurrences(&self) -> Result<bool, IcalError> {
        let has_live_override = self
            .overrides
            .iter()
            .any(|member| member.event.status != EventStatus::Cancelled);
        if has_live_override {
            return Ok(true);
        }
        let Some(master) = &self.master else {
            return Ok(false);
        };
        if !is_recurring(&master.event) {
            return Ok(true);
        }
        let excluded = master.event.exdates_utc.len() + self.overrides.len();
        let limit = u16::try_from(excluded + 1).unwrap_or(u16::MAX);
        let starts = series_starts(&master.event, limit)?;
        Ok(starts.iter().any(|start| {
            !master.event.exdates_utc.contains(start) && self.override_at(Some(*start)).is_none()
        }))
    }

    fn ensure_has_occurrences(&self) -> Result<(), SeriesError> {
        if self.has_occurrences()? {
            Ok(())
        } else {
            Err(SeriesError::NoOccurrences)
        }
    }
}

fn ensure_ends_after_start(draft: &EventDraft) -> Result<(), SeriesError> {
    if draft.end_utc > draft.start_utc {
        Ok(())
    } else {
        Err(SeriesError::EndsBeforeStart)
    }
}

pub fn is_recurring(event: &CalendarEvent) -> bool {
    event.rrule.is_some() || !event.rdates_utc.is_empty()
}

/// The `RECURRENCE-ID` of an occurrence the expander produced for `event`.
pub fn recurrence_id_of(
    event: &CalendarEvent,
    occurrence: &CalendarOccurrence,
    display_tz: Tz,
) -> Option<DateTime<Utc>> {
    if event.recurrence_id_utc.is_some() {
        return event.recurrence_id_utc;
    }
    if !is_recurring(event) {
        return None;
    }
    if !occurrence.is_all_day {
        return Some(occurrence.occurrence_start);
    }
    let date = occurrence
        .occurrence_start
        .with_timezone(&display_tz)
        .date_naive();
    Some(date.and_time(NaiveTime::MIN).and_utc())
}

pub(crate) fn has_instance(
    master: &CalendarEvent,
    recurrence_id: DateTime<Utc>,
) -> Result<bool, IcalError> {
    let occurrences = expand_calendar_series(
        master,
        &[],
        recurrence_id,
        recurrence_id + Duration::seconds(1),
        Tz::UTC,
    )?;
    Ok(occurrences
        .iter()
        .any(|occurrence| occurrence.occurrence_start == recurrence_id))
}

fn mark_edited(event: &mut CalendarEvent, now: DateTime<Utc>) {
    event.sequence += 1;
    event.organizer_dtstamp_utc = Some(now);
}

pub(crate) fn set_times(
    event: &mut CalendarEvent,
    start: DateTime<Utc>,
    end: DateTime<Utc>,
    is_all_day: bool,
) {
    event.start_utc = start;
    event.end_utc = end;
    event.is_all_day = is_all_day;
    event.all_day_start_date = is_all_day.then(|| start.date_naive());
    event.all_day_end_date = is_all_day.then(|| end.date_naive());
    if is_all_day {
        event.timezone_iana = Tz::UTC.name().to_string();
    }
}

fn apply_draft(member: &mut CalendarSeriesMember, draft: &EventDraft) {
    let event = &mut member.event;
    event.summary = draft.summary.clone();
    event.description = draft.description.clone();
    event.location = draft.location.clone();
    event.conference_url = draft.conference_url.clone();
    if event.is_all_day && !draft.is_all_day {
        event.timezone_iana = draft.timezone.name().to_string();
    }
    set_times(event, draft.start_utc, draft.end_utc, draft.is_all_day);
    set_guests(member, draft);
}

fn apply_changed_details(
    member: &mut CalendarSeriesMember,
    baseline: &CalendarSeriesMember,
    draft: &EventDraft,
) {
    let event = &mut member.event;
    if draft.summary != baseline.event.summary {
        event.summary = draft.summary.clone();
    }
    if draft.description != baseline.event.description {
        event.description = draft.description.clone();
    }
    if draft.location != baseline.event.location {
        event.location = draft.location.clone();
    }
    if draft.conference_url != baseline.event.conference_url {
        event.conference_url = draft.conference_url.clone();
    }
    if guests_differ(&baseline.attendees, &draft.guests) {
        set_guests(member, draft);
    }
}

/// Details the user never customized on this occurrence keep following the series.
fn follow_master_details(
    event: &mut CalendarEvent,
    old_master: &CalendarEvent,
    new_master: &CalendarEvent,
) {
    if event.summary == old_master.summary {
        event.summary = new_master.summary.clone();
    }
    if event.description == old_master.description {
        event.description = new_master.description.clone();
    }
    if event.location == old_master.location {
        event.location = new_master.location.clone();
    }
    if event.conference_url == old_master.conference_url {
        event.conference_url = new_master.conference_url.clone();
    }
}

pub(crate) fn keeps_series_time(event: &CalendarEvent, master: &CalendarEvent) -> bool {
    event.is_all_day == master.is_all_day
        && event.recurrence_id_utc == Some(event.start_utc)
        && event.end_utc - event.start_utc == master.end_utc - master.start_utc
}

fn is_guest(attendee: &EventAttendee) -> bool {
    !attendee.is_self && !attendee.is_organizer
}

pub fn guests_of(attendees: &[EventAttendee]) -> Vec<EmailAddress> {
    attendees
        .iter()
        .filter(|attendee| is_guest(attendee))
        .map(|attendee| EmailAddress::new(attendee.display_name.as_deref(), &attendee.email))
        .collect()
}

fn guests_differ(attendees: &[EventAttendee], guests: &[EmailAddress]) -> bool {
    let sorted = |addresses: &[EmailAddress]| {
        let mut emails: Vec<String> = addresses
            .iter()
            .map(EmailAddress::normalized_email)
            .collect();
        emails.sort();
        emails.dedup();
        emails
    };
    sorted(&guests_of(attendees)) != sorted(guests)
}

fn set_guests(member: &mut CalendarSeriesMember, draft: &EventDraft) {
    if !guests_differ(&member.attendees, &draft.guests) {
        return;
    }
    let event_id = member.event.id;
    let mut attendees = std::mem::take(&mut member.attendees);
    attendees.retain(|attendee| {
        !is_guest(attendee)
            || draft
                .guests
                .iter()
                .any(|guest| guest.normalized_email() == attendee.email.trim().to_lowercase())
    });
    for guest in &draft.guests {
        let email = guest.normalized_email();
        let is_listed = attendees
            .iter()
            .any(|attendee| attendee.email.trim().to_lowercase() == email);
        if !is_listed {
            attendees.push(EventAttendee {
                event_id,
                email,
                display_name: guest.name.clone(),
                is_organizer: false,
                is_self: false,
                partstat: RsvpStatus::NeedsAction,
                rsvp_requested: true,
                attendee_dtstamp_utc: None,
                comment: None,
            });
        }
    }

    let self_email = draft.self_address.normalized_email();
    let has_guests = attendees.iter().any(is_guest);
    if has_guests && member.event.organizer.is_none() {
        member.event.organizer = Some(draft.self_address.clone());
        attendees.retain(|attendee| attendee.email.trim().to_lowercase() != self_email);
        attendees.insert(
            0,
            EventAttendee {
                event_id,
                email: self_email,
                display_name: draft.self_address.name.clone(),
                is_organizer: true,
                is_self: true,
                partstat: RsvpStatus::Accepted,
                rsvp_requested: false,
                attendee_dtstamp_utc: None,
                comment: None,
            },
        );
    } else if !has_guests
        && member
            .event
            .organizer
            .as_ref()
            .is_some_and(|organizer| organizer.normalized_email() == self_email)
    {
        member.event.organizer = None;
        attendees.clear();
    }
    member.attendees = attendees;
}

fn insert_instant(instants: &mut Vec<DateTime<Utc>>, instant: DateTime<Utc>) {
    if let Err(position) = instants.binary_search(&instant) {
        instants.insert(position, instant);
    }
}

/// How the wall clock of a series reads its instants.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SeriesClock {
    AllDay,
    Zoned(Tz),
}

impl SeriesClock {
    fn local(self, instant: DateTime<Utc>) -> NaiveDateTime {
        match self {
            Self::AllDay => instant.naive_utc(),
            Self::Zoned(tz) => instant.with_timezone(&tz).naive_local(),
        }
    }

    fn instant(self, local: NaiveDateTime) -> DateTime<Utc> {
        match self {
            Self::AllDay => local.date().and_time(NaiveTime::MIN).and_utc(),
            Self::Zoned(tz) => local_date_time_to_utc(local.date(), local.time(), tz),
        }
    }
}

/// The wall-clock move of one occurrence, applied to the rest of its series. Wall-clock math
/// keeps "every day at 9:00" at 9:00 on both sides of a daylight-saving change.
#[derive(Debug, Clone, Copy)]
struct SeriesShift {
    from: SeriesClock,
    to: SeriesClock,
    delta: Duration,
    time_when_leaving_all_day: NaiveTime,
}

impl SeriesShift {
    fn between(master: &CalendarEvent, baseline: &CalendarEvent, draft: &EventDraft) -> Self {
        let series_tz = resolve_timezone(&master.timezone_iana).unwrap_or(Tz::UTC);
        let becomes_all_day = if draft.is_all_day == baseline.is_all_day {
            master.is_all_day
        } else {
            draft.is_all_day
        };
        let zone = if master.is_all_day || becomes_all_day {
            draft.timezone
        } else {
            series_tz
        };
        let clock = |is_all_day: bool| {
            if is_all_day {
                SeriesClock::AllDay
            } else {
                SeriesClock::Zoned(zone)
            }
        };

        let old_local = clock(baseline.is_all_day).local(baseline.start_utc);
        let new_local = clock(draft.is_all_day).local(draft.start_utc);
        let moves_time_of_day =
            master.is_all_day == baseline.is_all_day && baseline.is_all_day == draft.is_all_day;
        Self {
            from: clock(master.is_all_day),
            to: clock(becomes_all_day),
            delta: if moves_time_of_day {
                new_local - old_local
            } else {
                new_local.date() - old_local.date()
            },
            time_when_leaving_all_day: new_local.time(),
        }
    }

    fn apply(&self, instant: DateTime<Utc>) -> DateTime<Utc> {
        let shifted = self.from.local(instant) + self.delta;
        match (self.from, self.to) {
            (SeriesClock::AllDay, SeriesClock::Zoned(_)) => self
                .to
                .instant(shifted.date().and_time(self.time_when_leaving_all_day)),
            _ => self.to.instant(shifted),
        }
    }

    fn local_date(&self, shifted: DateTime<Utc>) -> NaiveDate {
        self.to.local(shifted).date()
    }
}

/// Finds where an `EXDATE` or `RECURRENCE-ID` lands once its series moved.
struct ShiftedInstances {
    old_rule: CalendarEvent,
    new_rule: CalendarEvent,
    shift: SeriesShift,
}

impl ShiftedInstances {
    fn new(old_master: &CalendarEvent, new_master: &CalendarEvent, shift: SeriesShift) -> Self {
        let without_exdates = |master: &CalendarEvent| {
            let mut rule = master.clone();
            rule.exdates_utc.clear();
            rule
        };
        Self {
            old_rule: without_exdates(old_master),
            new_rule: without_exdates(new_master),
            shift,
        }
    }

    /// Usually the plain shift. "Second Monday" to "second Tuesday" is not always one day, so
    /// those map by position: the nth occurrence stays the nth.
    fn shifted(&mut self, instant: DateTime<Utc>) -> Result<DateTime<Utc>, IcalError> {
        let shifted = self.shift.apply(instant);
        if has_instance(&self.new_rule, shifted)? {
            return Ok(shifted);
        }
        let position = series_starts(&self.old_rule, MAX_OCCURRENCES_PER_SERIES)?
            .iter()
            .position(|start| *start == instant);
        let counterpart = match position {
            Some(position) => {
                let limit = u16::try_from(position + 1).unwrap_or(u16::MAX);
                series_starts(&self.new_rule, limit)?.get(position).copied()
            }
            None => None,
        };
        Ok(counterpart.unwrap_or(shifted))
    }
}

/// Moves the master's times and extra dates. The caller re-adds its `EXDATE`s once the rule is
/// final.
fn shift_master(
    event: &mut CalendarEvent,
    old_master: &CalendarEvent,
    baseline: &CalendarEvent,
    draft: &EventDraft,
    shift: &SeriesShift,
) {
    let becomes_all_day = shift.to == SeriesClock::AllDay;
    let draft_duration = draft.end_utc - draft.start_utc;
    let changes_duration = draft_duration != baseline.end_utc - baseline.start_utc
        || becomes_all_day != old_master.is_all_day;
    let duration = if becomes_all_day == draft.is_all_day && changes_duration {
        draft_duration
    } else {
        old_master.end_utc - old_master.start_utc
    };

    let start = shift.apply(old_master.start_utc);
    if let SeriesClock::Zoned(tz) = shift.to
        && old_master.is_all_day
    {
        event.timezone_iana = tz.name().to_string();
    }
    set_times(event, start, start + duration, becomes_all_day);
    for rdate in &mut event.rdates_utc {
        *rdate = shift.apply(*rdate);
    }
    event.exdates_utc.clear();
}

fn shift_rule(
    event: &mut CalendarEvent,
    old_master: &CalendarEvent,
    shift: &SeriesShift,
    touched_date: Option<NaiveDate>,
) -> Result<(), SeriesError> {
    let Some(rule_text) = old_master.rrule.as_deref() else {
        return Ok(());
    };
    let old_clock = if old_master.is_all_day {
        SeriesClock::AllDay
    } else {
        SeriesClock::Zoned(resolve_timezone(&old_master.timezone_iana).unwrap_or(Tz::UTC))
    };
    let old_start = old_clock.local(old_master.start_utc);
    let new_date = shift.local_date(event.start_utc);
    let day_delta = (new_date - old_start.date()).num_days();

    let original = RuleParts::parse(rule_text);
    let mut rule = original.clone();
    rule.shift_until(old_clock, old_start.time(), day_delta, shift);
    if day_delta != 0 {
        rule.shift_days(day_delta, touched_date.unwrap_or(new_date));
    }
    if rule == original {
        return Ok(());
    }
    event.rrule = Some(rule.to_string());
    if day_delta != 0
        && rule.counts_months_or_years()
        && has_instance(old_master, old_master.start_utc)?
    {
        align_start_to_rule(event, shift)?;
    }
    Ok(())
}

/// Moves the first start onto the day a shifted monthly or yearly rule names in that month.
fn align_start_to_rule(event: &mut CalendarEvent, shift: &SeriesShift) -> Result<(), SeriesError> {
    let local = shift.to.local(event.start_utc);
    let first_of_month = local.date().with_day(1).unwrap_or(local.date());
    let duration = event.end_utc - event.start_utc;
    let is_all_day = event.is_all_day;

    let mut candidate = event.clone();
    candidate.rdates_utc.clear();
    let probe_start = shift.to.instant(first_of_month.and_time(local.time()));
    set_times(
        &mut candidate,
        probe_start,
        probe_start + duration,
        is_all_day,
    );
    let first_start = *series_starts(&candidate, 1)?
        .first()
        .ok_or(SeriesError::UnsupportedShift)?;
    set_times(event, first_start, first_start + duration, is_all_day);
    Ok(())
}

/// An `RRULE` split into its parts, so a shift rewrites only what it has to.
#[derive(Debug, Clone, PartialEq, Eq)]
struct RuleParts(Vec<(String, String)>);

impl std::fmt::Display for RuleParts {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        for (index, (key, value)) in self.0.iter().enumerate() {
            if index > 0 {
                f.write_str(";")?;
            }
            write!(f, "{key}={value}")?;
        }
        Ok(())
    }
}

impl RuleParts {
    fn parse(rule: &str) -> Self {
        Self(
            rule.trim()
                .trim_start_matches("RRULE:")
                .split(';')
                .filter_map(|part| part.split_once('='))
                .map(|(key, value)| (key.trim().to_ascii_uppercase(), value.trim().to_string()))
                .collect(),
        )
    }

    fn get(&self, key: &str) -> Option<&str> {
        self.0
            .iter()
            .find(|(name, _)| name == key)
            .map(|(_, value)| value.as_str())
    }

    fn set(&mut self, key: &str, value: String) {
        match self.0.iter_mut().find(|(name, _)| name == key) {
            Some((_, current)) => *current = value,
            None => self.0.push((key.to_string(), value)),
        }
    }

    fn counts_months_or_years(&self) -> bool {
        self.get("FREQ").is_some_and(|frequency| {
            frequency.eq_ignore_ascii_case("MONTHLY") || frequency.eq_ignore_ascii_case("YEARLY")
        })
    }

    /// `UNTIL` moves with the series, so the series keeps its number of occurrences.
    fn shift_until(
        &mut self,
        old_clock: SeriesClock,
        old_start_time: NaiveTime,
        day_delta: i64,
        shift: &SeriesShift,
    ) {
        const DATE: &str = "%Y%m%d";
        const DATE_TIME: &str = "%Y%m%dT%H%M%S";
        let Some(until) = self.get("UNTIL").map(str::to_ascii_uppercase) else {
            return;
        };
        let is_utc = until.ends_with('Z');
        let digits = until.trim_end_matches('Z');

        let shifted = if let Ok(date) = NaiveDate::parse_from_str(digits, DATE) {
            let shifted = date + Duration::days(day_delta);
            match (shift.from, shift.to) {
                (SeriesClock::AllDay, SeriesClock::Zoned(_)) => {
                    let end_of_day =
                        shifted.and_time(NaiveTime::MIN) + Duration::days(1) - Duration::seconds(1);
                    format!("{}Z", shift.to.instant(end_of_day).format(DATE_TIME))
                }
                _ => shifted.format(DATE).to_string(),
            }
        } else if let Ok(parsed) = NaiveDateTime::parse_from_str(digits, DATE_TIME) {
            let local = if is_utc {
                old_clock.local(parsed.and_utc())
            } else {
                parsed
            };
            match shift.to {
                SeriesClock::AllDay => {
                    let last_date = (local - (old_start_time - NaiveTime::MIN)).date();
                    (last_date + Duration::days(day_delta))
                        .format(DATE)
                        .to_string()
                }
                SeriesClock::Zoned(_) if is_utc => {
                    let moved = shift.to.instant(local + shift.delta);
                    format!("{}Z", moved.format(DATE_TIME))
                }
                SeriesClock::Zoned(_) => (local + shift.delta).format(DATE_TIME).to_string(),
            }
        } else {
            return;
        };
        self.set("UNTIL", shifted);
    }

    fn shift_days(&mut self, day_delta: i64, touched_date: NaiveDate) {
        let frequency = self.get("FREQ").unwrap_or_default().to_ascii_uppercase();
        match frequency.as_str() {
            "DAILY" | "WEEKLY" => {
                let Some(days) = self.get("BYDAY").map(str::to_string) else {
                    return;
                };
                let rotated: Option<Vec<&str>> = days
                    .split(',')
                    .map(|day| rotate_weekday(day, day_delta))
                    .collect();
                if let Some(rotated) = rotated {
                    self.set("BYDAY", rotated.join(","));
                    self.rotate_week_start(day_delta);
                }
            }
            "MONTHLY" | "YEARLY" => {
                if let Some(day) = self
                    .get("BYDAY")
                    .and_then(|day| ordinal_weekday_on(day, touched_date))
                {
                    self.set("BYDAY", day);
                }
                if let Some(day) = self
                    .get("BYMONTHDAY")
                    .and_then(|day| month_day_on(day, touched_date))
                {
                    self.set("BYMONTHDAY", day);
                }
                let names_one_month = self
                    .get("BYMONTH")
                    .is_some_and(|months| !months.contains(','));
                if names_one_month {
                    self.set("BYMONTH", touched_date.month().to_string());
                }
            }
            _ => {}
        }
    }

    /// Every other week counts from the week start, so the week start moves with the days.
    fn rotate_week_start(&mut self, day_delta: i64) {
        let interval = self
            .get("INTERVAL")
            .and_then(|interval| interval.parse::<u32>().ok())
            .unwrap_or(1);
        if interval < 2 {
            return;
        }
        if let Some(week_start) = rotate_weekday(self.get("WKST").unwrap_or("MO"), day_delta) {
            self.set("WKST", week_start.to_string());
        }
    }
}

fn rotate_weekday(code: &str, day_delta: i64) -> Option<&'static str> {
    let index = WEEKDAY_CODES
        .iter()
        .position(|known| known.eq_ignore_ascii_case(code.trim()))?;
    let rotated = (index as i64 + day_delta).rem_euclid(7) as usize;
    Some(WEEKDAY_CODES[rotated])
}

fn weekday_code(weekday: Weekday) -> &'static str {
    WEEKDAY_CODES[weekday.num_days_from_monday() as usize]
}

fn days_in_month(date: NaiveDate) -> u32 {
    let first = date.with_day(1).unwrap_or(date);
    (first + chrono::Months::new(1) - Duration::days(1)).day()
}

fn ordinal_weekday_on(rule_day: &str, date: NaiveDate) -> Option<String> {
    let rule_day = rule_day.trim();
    if rule_day.contains(',') || rule_day.len() <= 2 {
        return None;
    }
    let (ordinal, _) = rule_day.split_at_checked(rule_day.len() - 2)?;
    let counts_from_end = ordinal.parse::<i32>().ok()? < 0;
    let ordinal = if counts_from_end {
        -(((days_in_month(date) - date.day()) / 7 + 1) as i32)
    } else {
        ((date.day() - 1) / 7 + 1) as i32
    };
    Some(format!("{ordinal}{}", weekday_code(date.weekday())))
}

fn month_day_on(rule_day: &str, date: NaiveDate) -> Option<String> {
    let day: i32 = rule_day.trim().parse().ok()?;
    let shifted = if day < 0 {
        date.day() as i32 - days_in_month(date) as i32 - 1
    } else {
        date.day() as i32
    };
    Some(shifted.to_string())
}

impl CalendarSeriesChange {
    pub fn inverse(&self) -> Self {
        Self {
            prior: self.pending.clone(),
            pending: self.prior.clone(),
        }
    }

    fn prior_of(&self, pending: &CalendarSeriesMember) -> Option<&CalendarSeriesMember> {
        self.prior
            .iter()
            .find(|member| member.event.id == pending.event.id)
    }

    /// Members the change added or edited, each with its state before the change.
    pub fn edits(
        &self,
    ) -> impl Iterator<Item = (Option<&CalendarSeriesMember>, &CalendarSeriesMember)> {
        self.pending
            .iter()
            .map(|pending| (self.prior_of(pending), pending))
            .filter(|(prior, pending)| *prior != Some(*pending))
    }

    pub fn removals(&self) -> impl Iterator<Item = &CalendarSeriesMember> {
        self.prior.iter().filter(|prior| {
            !self
                .pending
                .iter()
                .any(|pending| pending.event.id == prior.event.id)
        })
    }

    /// Replays the change on `current`. Anything the change did not touch keeps its current
    /// value, so edits that reached `current` from another device survive.
    pub fn rebase(&self, current: Vec<CalendarSeriesMember>) -> Vec<CalendarSeriesMember> {
        let mut merged = current;
        for removed in self.removals() {
            merged
                .retain(|member| member.event.recurrence_id_utc != removed.event.recurrence_id_utc);
        }
        for (prior, pending) in self.edits() {
            let position = merged
                .iter()
                .position(|member| member.event.id == pending.event.id)
                .or_else(|| {
                    let recurrence_id = prior.unwrap_or(pending).event.recurrence_id_utc;
                    merged
                        .iter()
                        .position(|member| member.event.recurrence_id_utc == recurrence_id)
                });
            match (position, prior) {
                (Some(index), Some(prior)) => merge_member(&mut merged[index], prior, pending),
                (Some(index), None) => {
                    let existing_id = merged[index].event.id;
                    merged[index] = pending.clone();
                    merged[index].event.id = existing_id;
                    for attendee in &mut merged[index].attendees {
                        attendee.event_id = existing_id;
                    }
                }
                (None, _) => merged.push(pending.clone()),
            }
        }
        merged.sort_by_key(|member| member.event.recurrence_id_utc);
        merged
    }
}

pub(crate) fn times_differ(left: &CalendarEvent, right: &CalendarEvent) -> bool {
    (
        left.start_utc,
        left.end_utc,
        left.is_all_day,
        &left.timezone_iana,
    ) != (
        right.start_utc,
        right.end_utc,
        right.is_all_day,
        &right.timezone_iana,
    )
}

/// `current` with the additions and removals between `prior` and `pending` applied.
pub(crate) fn merge_instants(
    current: &[DateTime<Utc>],
    prior: &[DateTime<Utc>],
    pending: &[DateTime<Utc>],
) -> Vec<DateTime<Utc>> {
    let mut merged: Vec<DateTime<Utc>> = current
        .iter()
        .copied()
        .filter(|instant| pending.contains(instant) || !prior.contains(instant))
        .chain(
            pending
                .iter()
                .copied()
                .filter(|instant| !prior.contains(instant)),
        )
        .collect();
    merged.sort();
    merged.dedup();
    merged
}

fn merge_member(
    current: &mut CalendarSeriesMember,
    prior: &CalendarSeriesMember,
    pending: &CalendarSeriesMember,
) {
    macro_rules! take_changed {
        ($($field:ident),+ $(,)?) => {
            $(if pending.event.$field != prior.event.$field {
                current.event.$field = pending.event.$field.clone();
            })+
        };
    }
    take_changed!(
        recurrence_id_utc,
        summary,
        description,
        location,
        conference_url,
        rrule,
        status,
        organizer,
        organizer_dtstamp_utc,
        self_rsvp,
    );
    if times_differ(&prior.event, &pending.event) {
        let is_all_day = pending.event.is_all_day;
        current.event.timezone_iana = pending.event.timezone_iana.clone();
        set_times(
            &mut current.event,
            pending.event.start_utc,
            pending.event.end_utc,
            is_all_day,
        );
    }
    current.event.sequence = current.event.sequence.max(pending.event.sequence);
    current.event.exdates_utc = merge_instants(
        &current.event.exdates_utc,
        &prior.event.exdates_utc,
        &pending.event.exdates_utc,
    );
    current.event.rdates_utc = merge_instants(
        &current.event.rdates_utc,
        &prior.event.rdates_utc,
        &pending.event.rdates_utc,
    );

    let find = |attendees: &[EventAttendee], email: &str| {
        attendees
            .iter()
            .find(|attendee| attendee.email.eq_ignore_ascii_case(email))
            .cloned()
    };
    current.attendees.retain(|attendee| {
        find(&pending.attendees, &attendee.email).is_some()
            || find(&prior.attendees, &attendee.email).is_none()
    });
    for attendee in &pending.attendees {
        let before = find(&prior.attendees, &attendee.email);
        if before.as_ref() == Some(attendee) {
            continue;
        }
        let mut updated = attendee.clone();
        updated.event_id = current.event.id;
        match current
            .attendees
            .iter_mut()
            .find(|existing| existing.email.eq_ignore_ascii_case(&attendee.email))
        {
            Some(existing) => *existing = updated,
            None => current.attendees.push(updated),
        }
    }
}
