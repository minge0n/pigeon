mod organizer;

use std::collections::BTreeSet;

use calcard_next::common::{CalendarScale, PartialDateTime};
use calcard_next::icalendar::{
    ICalendar, ICalendarComponent, ICalendarComponentType, ICalendarEntry, ICalendarMethod,
    ICalendarParameter, ICalendarParameterName, ICalendarParameterValue,
    ICalendarParticipationStatus, ICalendarProperty, ICalendarStatus, ICalendarValue,
    ICalendarValueType, Uri,
};
use chrono::{DateTime, Datelike, Duration, NaiveDate, Timelike, Utc};
use thiserror::Error;

use crate::error::PimCoreError;
use crate::ical::{
    IcalError, ParsedIcalEvent, parse_icalendar, resolve_timezone, serialize_icalendar,
    should_apply_itip_update,
};
use crate::mime::{
    OutgoingAttachment, OutgoingMessageDraft, build_rfc5322_message, generate_rfc_message_id,
};
use crate::model::{
    CalendarEvent, CalendarSeriesChange, CalendarSeriesMember, EmailAddress, EventAttendee,
    EventId, EventStatus, ItipMethod, RecurrenceScope, RsvpStatus, normalize_text_nfc,
};
use crate::recurrence::{merge_instants, times_differ};
use crate::vtimezone::vtimezone_calendar;

pub use organizer::{GuestNotice, GuestNoticeKind, build_guest_notice_email, guest_notices};

pub const DEFAULT_ITIP_PRODID: &str = "-//Pigeon//iTIP 1.0//EN";
pub const DEFAULT_CALDAV_PRODID: &str = "-//Pigeon//CalDAV 1.0//EN";

#[derive(Debug, Error)]
pub enum ItipError {
    #[error(transparent)]
    Ical(#[from] IcalError),

    #[error("this invitation names no organizer to reply to")]
    MissingOrganizer,

    #[error("iCalendar resource does not contain a matching VEVENT for UID {0}")]
    EventNotFound(String),

    #[error("failed to build RFC 6047 iMIP email: {0}")]
    MimeBuild(#[from] PimCoreError),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttendeeIdentitySet {
    pub primary_email: String,
    pub display_name: Option<String>,
    pub aliases: Vec<String>,
    pub calendar_user_addresses: Vec<String>,
}

impl AttendeeIdentitySet {
    pub fn new(primary_email: impl Into<String>) -> Self {
        Self {
            primary_email: primary_email.into(),
            display_name: None,
            aliases: Vec::new(),
            calendar_user_addresses: Vec::new(),
        }
    }

    pub fn with_display_name(mut self, display_name: Option<String>) -> Self {
        self.display_name = display_name;
        self
    }

    pub fn with_aliases(mut self, aliases: impl IntoIterator<Item = impl Into<String>>) -> Self {
        self.aliases = aliases.into_iter().map(Into::into).collect();
        self
    }

    pub fn with_calendar_user_addresses(
        mut self,
        addresses: impl IntoIterator<Item = impl Into<String>>,
    ) -> Self {
        self.calendar_user_addresses = addresses.into_iter().map(Into::into).collect();
        self
    }

    pub fn matches_address(&self, raw_uri_or_email: &str) -> bool {
        let candidate = normalize_calendar_address(raw_uri_or_email);
        if candidate.is_empty() {
            return false;
        }
        if normalize_calendar_address(&self.primary_email) == candidate {
            return true;
        }
        self.aliases
            .iter()
            .chain(self.calendar_user_addresses.iter())
            .any(|addr| normalize_calendar_address(addr) == candidate)
    }

    pub fn primary_mailto(&self) -> String {
        let trimmed = self.primary_email.trim();
        if has_mailto_prefix(trimmed) {
            trimmed.to_string()
        } else {
            format!("mailto:{trimmed}")
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PatchedIcsResult {
    pub raw_ics: String,
    pub matched_attendee_uri: String,
    pub uid: String,
    pub sequence: i32,
}

#[derive(Debug, Clone)]
pub struct ItipReplyRequest<'a> {
    pub source_ics: &'a str,
    pub identity: &'a AttendeeIdentitySet,
    pub scope: RecurrenceScope,
    pub response: RsvpStatus,
    pub comment: Option<&'a str>,
    pub dtstamp_utc: DateTime<Utc>,
    pub prodid: Option<&'a str>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BuiltItipReply {
    pub ics: String,
    pub organizer: EmailAddress,
    pub responding_attendee_uri: String,
    pub uid: String,
    pub sequence: i32,
    pub summary: String,
}

#[derive(Debug, Clone)]
pub struct ImipReplyEmailRequest<'a> {
    pub reply: &'a BuiltItipReply,
    pub from: EmailAddress,
    pub response: RsvpStatus,
    pub comment: Option<&'a str>,
    pub in_reply_to: Option<String>,
    pub references: Vec<String>,
    pub message_id: Option<String>,
    pub date: DateTime<Utc>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BuiltImipEmail {
    pub rfc_message_id: String,
    pub subject: String,
    pub to: Vec<EmailAddress>,
    pub text_plain: String,
    pub raw_rfc5322: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExistingEventState {
    pub event_id: Option<EventId>,
    pub uid: String,
    pub recurrence_id_utc: Option<DateTime<Utc>>,
    pub sequence: i32,
    pub start_utc: DateTime<Utc>,
    pub end_utc: DateTime<Utc>,
    pub organizer_dtstamp_utc: Option<DateTime<Utc>>,
    pub status: EventStatus,
    pub attendees: Vec<EventAttendee>,
}

impl ExistingEventState {
    pub fn new(event: &CalendarEvent, attendees: Vec<EventAttendee>) -> Self {
        Self {
            event_id: Some(event.id),
            uid: event.ical_uid.clone(),
            recurrence_id_utc: event.recurrence_id_utc,
            sequence: event.sequence,
            start_utc: event.start_utc,
            end_utc: event.end_utc,
            organizer_dtstamp_utc: event.organizer_dtstamp_utc,
            status: event.status,
            attendees,
        }
    }

    /// The revision a reply is about. Guests do not get every revision: a skipped occurrence
    /// raises the `SEQUENCE` of a series, but they only hear of that occurrence. A reply that
    /// names the current time is therefore up to date.
    fn replied_sequence(&self, reply: &ParsedIcalEvent) -> i32 {
        let is_current_time = (self.start_utc, self.end_utc) == (reply.start_utc, reply.end_utc);
        if is_current_time {
            self.sequence.max(reply.sequence)
        } else {
            reply.sequence
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ItipIngestAction {
    UpsertRequest {
        parsed: Box<ParsedIcalEvent>,
        sequence_advanced: bool,
    },
    UpdateAttendeePartstat {
        uid: String,
        recurrence_id_utc: Option<DateTime<Utc>>,
        sequence: i32,
        attendee_email: String,
        partstat: RsvpStatus,
        attendee_dtstamp_utc: Option<DateTime<Utc>>,
        comment: Option<String>,
    },
    CancelSeries {
        uid: String,
        sequence: i32,
        dtstamp_utc: Option<DateTime<Utc>>,
    },
    CancelOccurrence {
        uid: String,
        recurrence_id_utc: DateTime<Utc>,
        sequence: i32,
        dtstamp_utc: Option<DateTime<Utc>>,
        parsed: Box<ParsedIcalEvent>,
    },
    IgnoredStale {
        uid: String,
        recurrence_id_utc: Option<DateTime<Utc>>,
        reason: String,
    },
}

pub fn patch_ics_rsvp(
    raw_ics: &str,
    identity: &AttendeeIdentitySet,
    scope: RecurrenceScope,
    response: RsvpStatus,
    comment: Option<&str>,
    dtstamp_utc: DateTime<Utc>,
    strip_method_for_caldav: bool,
) -> Result<PatchedIcsResult, ItipError> {
    let parsed_doc = parse_icalendar(raw_ics)?;
    let mut ical = parsed_doc.raw_ical;

    if strip_method_for_caldav {
        strip_vcalendar_method(&mut ical);
    }

    let vevent_indices = collect_vevent_indices(&ical);
    if vevent_indices.len() != parsed_doc.events.len() || vevent_indices.is_empty() {
        return Err(ItipError::Ical(IcalError::MissingComponent("VEVENT")));
    }

    let (target_comp_idx, uid, sequence) = match scope {
        RecurrenceScope::EntireSeries => {
            let pos = parsed_doc
                .events
                .iter()
                .position(|e| e.recurrence_id_utc.is_none())
                .unwrap_or(0);
            let ev = &parsed_doc.events[pos];
            (vevent_indices[pos], ev.uid.clone(), ev.sequence)
        }
        RecurrenceScope::SingleOccurrence { recurrence_id_utc } => {
            if let Some(pos) = parsed_doc
                .events
                .iter()
                .position(|e| e.recurrence_id_utc == Some(recurrence_id_utc))
            {
                let ev = &parsed_doc.events[pos];
                (vevent_indices[pos], ev.uid.clone(), ev.sequence)
            } else {
                let master_pos = parsed_doc
                    .events
                    .iter()
                    .position(|e| e.recurrence_id_utc.is_none())
                    .unwrap_or(0);
                let master_parsed = &parsed_doc.events[master_pos];
                let master_idx = vevent_indices[master_pos];
                let exc_idx = clone_master_as_detached_exception(
                    &mut ical,
                    master_idx,
                    master_parsed,
                    recurrence_id_utc,
                );
                (exc_idx, master_parsed.uid.clone(), master_parsed.sequence)
            }
        }
    };

    let target = &mut ical.components[target_comp_idx];
    set_or_insert_dtstamp(target, dtstamp_utc);
    let matched_attendee_uri = patch_attendee_partstat(target, identity, response);
    if let Some(note) = comment.map(str::trim).filter(|s| !s.is_empty()) {
        set_or_insert_text_property(target, ICalendarProperty::Comment, note);
    }

    Ok(PatchedIcsResult {
        raw_ics: serialize_icalendar(&ical),
        matched_attendee_uri,
        uid,
        sequence,
    })
}

/// Brings the organizer's newer `VEVENT`s from an emailed `REQUEST` into the user's own copy of
/// the event. The user's alarms and `X-*` properties stay.
pub fn merge_request_into_ics(own_ics: &str, request_ics: &str) -> Result<String, ItipError> {
    let own = parse_icalendar(own_ics)?;
    let request = parse_icalendar(request_ics)?;
    let mut ical = own.raw_ical;
    let own_indices = collect_vevent_indices(&ical);
    let request_indices = collect_vevent_indices(&request.raw_ical);

    let mut tzids: BTreeSet<String> = BTreeSet::new();
    for (event, index) in request.events.iter().zip(request_indices) {
        let mut vevent = request.raw_ical.components[index].clone();
        vevent.component_ids.clear();
        let known = own.events.iter().zip(&own_indices).find(|(own, _)| {
            own.uid == event.uid && own.recurrence_id_utc == event.recurrence_id_utc
        });
        if known.is_some_and(|(own, _)| own.sequence >= event.sequence) {
            continue;
        }
        for entry in &vevent.entries {
            record_entry_tzid(entry, &mut tzids);
        }
        let Some((_, own_index)) = known else {
            attach_vevent(&mut ical, vevent);
            continue;
        };
        let own_vevent = &mut ical.components[*own_index];
        let own_extensions = own_vevent
            .entries
            .iter()
            .filter(|entry| {
                matches!(entry.name, ICalendarProperty::Other(_))
                    && !vevent.has_property(&entry.name)
            })
            .cloned()
            .collect::<Vec<_>>();
        vevent.entries.extend(own_extensions);
        own_vevent.entries = vevent.entries;
    }
    forget_defined_tzids(&ical, &mut tzids);
    copy_referenced_vtimezones(&request.raw_ical, &tzids, &mut ical);
    add_missing_vtimezones(&mut ical);
    Ok(serialize_icalendar(&ical))
}

pub fn upsert_event_into_ics(
    existing_raw_ics: Option<&str>,
    event: &CalendarEvent,
    attendees: &[EventAttendee],
    dtstamp_utc: DateTime<Utc>,
) -> Result<String, ItipError> {
    if let Some(existing) = existing_raw_ics.filter(|s| !s.trim().is_empty()) {
        let parsed_doc = parse_icalendar(existing)?;
        let mut ical = parsed_doc.raw_ical;
        strip_vcalendar_method(&mut ical);

        let vevent_indices = collect_vevent_indices(&ical);
        let target_idx = parsed_doc
            .events
            .iter()
            .position(|e| e.uid == event.ical_uid && e.recurrence_id_utc == event.recurrence_id_utc)
            .or_else(|| {
                if event.recurrence_id_utc.is_none() {
                    parsed_doc
                        .events
                        .iter()
                        .position(|e| e.recurrence_id_utc.is_none())
                } else {
                    None
                }
            })
            .and_then(|pos| vevent_indices.get(pos).copied());

        if let Some(idx) = target_idx {
            let comp = &mut ical.components[idx];
            apply_calendar_event_fields_to_vevent(comp, event, attendees, dtstamp_utc);
            return Ok(serialize_icalendar(&ical));
        }

        attach_vevent(
            &mut ical,
            build_vevent_from_calendar_event(event, attendees, dtstamp_utc),
        );
        return Ok(serialize_icalendar(&ical));
    }

    let mut ical = empty_caldav_calendar();
    attach_vevent(
        &mut ical,
        build_vevent_from_calendar_event(event, attendees, dtstamp_utc),
    );
    Ok(serialize_icalendar(&ical))
}

fn empty_caldav_calendar() -> ICalendar {
    let mut vcal = ICalendarComponent::new(ICalendarComponentType::VCalendar);
    vcal.add_property(
        ICalendarProperty::Version,
        ICalendarValue::Text("2.0".to_string()),
    );
    vcal.add_property(
        ICalendarProperty::Prodid,
        ICalendarValue::Text(DEFAULT_CALDAV_PRODID.to_string()),
    );
    vcal.add_property(
        ICalendarProperty::Calscale,
        ICalendarValue::CalendarScale(CalendarScale::Gregorian),
    );
    ICalendar {
        components: vec![vcal],
    }
}

fn scheduling_calendar(method: ICalendarMethod, prodid: &str) -> ICalendar {
    let mut vcal = ICalendarComponent::new(ICalendarComponentType::VCalendar);
    vcal.add_property(
        ICalendarProperty::Version,
        ICalendarValue::Text("2.0".to_string()),
    );
    vcal.add_property(
        ICalendarProperty::Prodid,
        ICalendarValue::Text(prodid.to_string()),
    );
    vcal.add_property(ICalendarProperty::Method, ICalendarValue::Method(method));
    ICalendar {
        components: vec![vcal],
    }
}

fn attach_vevent(ical: &mut ICalendar, vevent: ICalendarComponent) -> usize {
    let index = ical.components.len();
    ical.components.push(vevent);
    if let Some(vcal) = ical
        .components
        .iter_mut()
        .find(|c| c.component_type == ICalendarComponentType::VCalendar)
    {
        vcal.component_ids.push(index as u32);
    }
    index
}

/// Replays a local edit on the calendar resource `current_ics`. Properties the edit did not
/// change stay exactly as the server sent them.
pub fn apply_series_change_to_ics(
    current_ics: Option<&str>,
    change: &CalendarSeriesChange,
    dtstamp_utc: DateTime<Utc>,
) -> Result<String, ItipError> {
    let (mut ical, parsed_events) = match current_ics.filter(|raw| !raw.trim().is_empty()) {
        Some(raw) => {
            let parsed = parse_icalendar(raw)?;
            (parsed.raw_ical, parsed.events)
        }
        None => (empty_caldav_calendar(), Vec::new()),
    };
    strip_vcalendar_method(&mut ical);
    let vevent_indices = collect_vevent_indices(&ical);
    let find_vevent = |event: &CalendarEvent| {
        parsed_events
            .iter()
            .position(|parsed| {
                parsed.uid == event.ical_uid && parsed.recurrence_id_utc == event.recurrence_id_utc
            })
            .and_then(|position| {
                Some((*vevent_indices.get(position)?, parsed_events.get(position)?))
            })
    };

    for removed in change.removals() {
        if let Some((index, _)) = find_vevent(&removed.event) {
            detach_component(&mut ical, index);
        }
    }

    let master_ref = change
        .pending
        .iter()
        .find(|member| member.event.recurrence_id_utc.is_none());
    for (prior, pending) in change.edits() {
        let located = prior
            .and_then(|prior| find_vevent(&prior.event))
            .or_else(|| find_vevent(&pending.event));
        let mut patch = VeventPatch {
            prior,
            pending,
            current: None,
            series_is_all_day: master_ref
                .map_or(pending.event.is_all_day, |master| master.event.is_all_day),
            series_timezone: master_ref.map_or(pending.event.timezone_iana.as_str(), |master| {
                master.event.timezone_iana.as_str()
            }),
            dtstamp_utc,
        };
        if let Some((index, parsed)) = located {
            patch.current = Some(parsed);
            patch.apply(&mut ical.components[index]);
            continue;
        }

        patch.prior = None;
        let master = parsed_events
            .iter()
            .position(|parsed| parsed.recurrence_id_utc.is_none())
            .and_then(|position| {
                Some((*vevent_indices.get(position)?, parsed_events.get(position)?))
            });
        let index = match (pending.event.recurrence_id_utc, master) {
            (Some(recurrence_id), Some((master_index, master_parsed))) => {
                clone_master_as_detached_exception(
                    &mut ical,
                    master_index,
                    master_parsed,
                    recurrence_id,
                )
            }
            _ => attach_vevent(
                &mut ical,
                ICalendarComponent::new(ICalendarComponentType::VEvent),
            ),
        };
        patch.apply(&mut ical.components[index]);
    }

    add_missing_vtimezones(&mut ical);
    Ok(serialize_icalendar(&ical))
}

/// Unlinks a component. The serializer walks links from the root, so an unlinked component and
/// its children are not written.
fn detach_component(ical: &mut ICalendar, index: usize) {
    for component in &mut ical.components {
        component.component_ids.retain(|id| *id as usize != index);
    }
}

fn forget_defined_tzids(ical: &ICalendar, tzids: &mut BTreeSet<String>) {
    for component in &ical.components {
        if component.component_type == ICalendarComponentType::VTimezone
            && let Some(tzid) = component
                .property(&ICalendarProperty::Tzid)
                .and_then(|entry| entry.values.first())
                .and_then(ICalendarValue::as_text)
        {
            tzids.remove(tzid);
        }
    }
}

fn add_missing_vtimezones(ical: &mut ICalendar) {
    let mut tzids: BTreeSet<String> = BTreeSet::new();
    let mut first_year = i32::MAX;
    for component in &ical.components {
        if component.component_type != ICalendarComponentType::VEvent {
            continue;
        }
        for entry in &component.entries {
            record_entry_tzid(entry, &mut tzids);
            if entry.name == ICalendarProperty::Dtstart
                && let Some(ICalendarValue::PartialDateTime(start)) = entry.values.first()
                && let Some(year) = start.year
            {
                first_year = first_year.min(i32::from(year));
            }
        }
    }
    forget_defined_tzids(ical, &mut tzids);
    for tzid in tzids {
        let Some(tz) = resolve_timezone(&tzid) else {
            continue;
        };
        if let Ok(source) = ICalendar::parse(vtimezone_calendar(tz, &tzid, first_year)) {
            copy_referenced_vtimezones(&source, &BTreeSet::from([tzid]), ical);
        }
    }
}

/// Writes one member's changed fields into its `VEVENT`. Without a `prior`, every field counts
/// as changed.
struct VeventPatch<'a> {
    prior: Option<&'a CalendarSeriesMember>,
    pending: &'a CalendarSeriesMember,
    current: Option<&'a ParsedIcalEvent>,
    series_is_all_day: bool,
    series_timezone: &'a str,
    dtstamp_utc: DateTime<Utc>,
}

impl VeventPatch<'_> {
    fn changed<T: PartialEq>(&self, field: impl Fn(&CalendarEvent) -> &T) -> bool {
        self.prior
            .is_none_or(|prior| field(&prior.event) != field(&self.pending.event))
    }

    fn apply(&self, comp: &mut ICalendarComponent) {
        let event = &self.pending.event;
        set_or_insert_text_property(comp, ICalendarProperty::Uid, &event.ical_uid);
        let sequence = self.current.map_or(event.sequence, |current| {
            current.sequence.max(event.sequence)
        });
        set_or_insert_sequence(comp, i64::from(sequence));
        set_or_insert_dtstamp(comp, self.dtstamp_utc);
        if comp.has_property(&ICalendarProperty::LastModified) {
            replace_or_push_entry(
                comp,
                ICalendarEntry {
                    name: ICalendarProperty::LastModified,
                    params: Vec::new(),
                    values: vec![ICalendarValue::PartialDateTime(Box::new(
                        utc_to_partial_datetime(self.dtstamp_utc),
                    ))],
                },
            );
        }

        if self.changed(|event| &event.summary) {
            set_or_insert_text_property(comp, ICalendarProperty::Summary, &event.summary);
        }
        if self.changed(|event| &event.description) {
            remove_extension_property(comp, "X-ALT-DESC");
            set_or_remove_text_property(comp, ICalendarProperty::Description, &event.description);
        }
        if self.changed(|event| &event.location) {
            remove_extension_property(comp, "X-APPLE-STRUCTURED-LOCATION");
            set_or_remove_text_property(
                comp,
                ICalendarProperty::Location,
                event.location.as_deref().unwrap_or_default(),
            );
        }
        if self.changed(|event| &event.status) {
            set_or_insert_status(comp, event.status);
        }
        self.apply_times(comp);
        self.apply_recurrence(comp);
        self.apply_attendees(comp);
    }

    fn apply_times(&self, comp: &mut ICalendarComponent) {
        let event = &self.pending.event;
        let is_unchanged = self
            .prior
            .is_some_and(|prior| !times_differ(&prior.event, event));
        if is_unchanged {
            return;
        }
        let template = comp.property(&ICalendarProperty::Dtstart).cloned();
        let entry = |property: ICalendarProperty, instant: DateTime<Utc>| {
            zoned_entry(
                property,
                template.as_ref(),
                instant,
                event.is_all_day,
                &event.timezone_iana,
            )
        };
        let start = entry(ICalendarProperty::Dtstart, event.start_utc);
        let end = entry(ICalendarProperty::Dtend, event.end_utc);
        replace_or_push_entry(comp, start);
        comp.entries
            .retain(|entry| entry.name != ICalendarProperty::Duration);
        replace_or_push_entry(comp, end);
    }

    fn apply_recurrence(&self, comp: &mut ICalendarComponent) {
        let event = &self.pending.event;
        if let Some(recurrence_id) = event.recurrence_id_utc {
            if self.changed(|event| &event.recurrence_id_utc) {
                let template = comp
                    .property(&ICalendarProperty::RecurrenceId)
                    .cloned()
                    .filter(|entry| entry.tz_id().is_some());
                replace_or_push_entry(
                    comp,
                    zoned_entry(
                        ICalendarProperty::RecurrenceId,
                        template.as_ref(),
                        recurrence_id,
                        self.series_is_all_day,
                        self.series_timezone,
                    ),
                );
            }
            return;
        }

        if self.changed(|event| &event.rrule) {
            comp.entries
                .retain(|entry| entry.name != ICalendarProperty::Rrule);
            if let Some(rule) = event.rrule.as_deref() {
                comp.entries.push(ICalendarEntry {
                    name: ICalendarProperty::Rrule,
                    params: Vec::new(),
                    values: vec![ICalendarValue::Text(rule.trim().to_string())],
                });
            }
        }
        let current_exdates = self.current.map_or(&[][..], |parsed| &parsed.exdates_utc);
        let current_rdates = self.current.map_or(&[][..], |parsed| &parsed.rdates_utc);
        self.apply_instants(comp, ICalendarProperty::Exdate, current_exdates, |event| {
            &event.exdates_utc
        });
        self.apply_instants(comp, ICalendarProperty::Rdate, current_rdates, |event| {
            &event.rdates_utc
        });
    }

    fn apply_instants(
        &self,
        comp: &mut ICalendarComponent,
        property: ICalendarProperty,
        current: &[DateTime<Utc>],
        field: impl Fn(&CalendarEvent) -> &Vec<DateTime<Utc>>,
    ) {
        let event = &self.pending.event;
        let prior = self.prior.map_or(&[][..], |prior| field(&prior.event));
        let merged = merge_instants(current, prior, field(event));
        let changes_type = self
            .prior
            .is_some_and(|prior| prior.event.is_all_day != event.is_all_day);
        let removes_any = current.iter().any(|instant| !merged.contains(instant));

        let to_write: Vec<DateTime<Utc>> = if removes_any || changes_type {
            comp.entries.retain(|entry| entry.name != property);
            merged
        } else {
            merged
                .into_iter()
                .filter(|instant| !current.contains(instant))
                .collect()
        };
        let template = comp.property(&ICalendarProperty::Dtstart).cloned();
        for instant in to_write {
            comp.entries.push(zoned_entry(
                property.clone(),
                template.as_ref(),
                instant,
                event.is_all_day,
                &event.timezone_iana,
            ));
        }
    }

    fn apply_attendees(&self, comp: &mut ICalendarComponent) {
        let event = &self.pending.event;
        if self.changed(|event| &event.organizer) {
            match &event.organizer {
                None => comp
                    .entries
                    .retain(|entry| entry.name != ICalendarProperty::Organizer),
                Some(organizer) if !comp.has_property(&ICalendarProperty::Organizer) => {
                    add_address_property(
                        comp,
                        ICalendarProperty::Organizer,
                        organizer.name.as_deref(),
                        &organizer.email,
                        Vec::new(),
                    );
                }
                Some(_) => {}
            }
        }

        let prior_attendees = self.prior.map_or(&[][..], |prior| &prior.attendees);
        let is_listed = |attendees: &[EventAttendee], entry: &ICalendarEntry| {
            attendees
                .iter()
                .any(|attendee| entry_has_address(entry, &attendee.email))
        };
        comp.entries.retain(|entry| {
            let was_removed = (self.prior.is_none() || is_listed(prior_attendees, entry))
                && !is_listed(&self.pending.attendees, entry);
            entry.name != ICalendarProperty::Attendee || !was_removed
        });
        for attendee in &self.pending.attendees {
            if prior_attendees.contains(attendee) {
                continue;
            }
            let partstat = rsvp_to_calcard_partstat(attendee.partstat);
            let existing = comp
                .properties_mut(&ICalendarProperty::Attendee)
                .find(|entry| entry_has_address(entry, &attendee.email));
            if let Some(entry) = existing {
                set_or_replace_partstat_param(entry, partstat);
                continue;
            }
            let mut params = vec![ICalendarParameter::partstat(
                ICalendarParameterValue::Partstat(partstat),
            )];
            if attendee.rsvp_requested {
                params.push(ICalendarParameter::rsvp(true));
            }
            add_address_property(
                comp,
                ICalendarProperty::Attendee,
                attendee.display_name.as_deref(),
                &attendee.email,
                params,
            );
        }
    }
}

fn entry_has_address(entry: &ICalendarEntry, email: &str) -> bool {
    extract_raw_uri(entry)
        .is_some_and(|uri| normalize_calendar_address(&uri) == normalize_calendar_address(email))
}

fn add_address_property(
    comp: &mut ICalendarComponent,
    property: ICalendarProperty,
    name: Option<&str>,
    email: &str,
    mut params: Vec<ICalendarParameter>,
) {
    if let Some(name) = name.map(str::trim).filter(|name| !name.is_empty()) {
        params.insert(0, ICalendarParameter::cn(normalize_text_nfc(name)));
    }
    comp.add_property_with_params(
        property,
        params,
        ICalendarValue::Uri(Uri::Location(format!("mailto:{}", email.trim()))),
    );
}

fn set_or_remove_text_property(
    comp: &mut ICalendarComponent,
    property: ICalendarProperty,
    value: &str,
) {
    if value.trim().is_empty() {
        comp.entries.retain(|entry| entry.name != property);
    } else {
        set_or_insert_text_property(comp, property, value);
    }
}

fn remove_extension_property(comp: &mut ICalendarComponent, name: &str) {
    comp.entries.retain(|entry| {
        !matches!(&entry.name, ICalendarProperty::Other(other) if other.eq_ignore_ascii_case(name))
    });
}

/// Reuses the resource's own `TZID` when it names the same zone, so its `VTIMEZONE` still fits.
fn zoned_entry(
    property: ICalendarProperty,
    template: Option<&ICalendarEntry>,
    instant: DateTime<Utc>,
    is_all_day: bool,
    timezone_iana: &str,
) -> ICalendarEntry {
    let template_zone = template
        .and_then(|entry| entry.tz_id())
        .and_then(resolve_timezone);
    if !is_all_day && template_zone.is_some() && template_zone == resolve_timezone(timezone_iana) {
        return build_shifted_datetime_entry(property, template, instant, false);
    }
    build_event_boundary_entry(property, instant, is_all_day, None, timezone_iana)
}

pub fn build_itip_reply(req: &ItipReplyRequest<'_>) -> Result<BuiltItipReply, ItipError> {
    let parsed_doc = parse_icalendar(req.source_ics)?;
    let vevent_indices = collect_vevent_indices(&parsed_doc.raw_ical);
    if vevent_indices.len() != parsed_doc.events.len() || vevent_indices.is_empty() {
        return Err(ItipError::Ical(IcalError::MissingComponent("VEVENT")));
    }

    let (source_pos, synthesize_recurrence_id) = match req.scope {
        RecurrenceScope::EntireSeries => {
            let pos = parsed_doc
                .events
                .iter()
                .position(|e| e.recurrence_id_utc.is_none())
                .unwrap_or(0);
            (pos, None)
        }
        RecurrenceScope::SingleOccurrence { recurrence_id_utc } => {
            if let Some(pos) = parsed_doc
                .events
                .iter()
                .position(|e| e.recurrence_id_utc == Some(recurrence_id_utc))
            {
                (pos, None)
            } else {
                let pos = parsed_doc
                    .events
                    .iter()
                    .position(|e| e.recurrence_id_utc.is_none())
                    .unwrap_or(0);
                (pos, Some(recurrence_id_utc))
            }
        }
    };

    let source_parsed = &parsed_doc.events[source_pos];
    let source_comp = &parsed_doc.raw_ical.components[vevent_indices[source_pos]];

    let organizer_entry = source_comp
        .property(&ICalendarProperty::Organizer)
        .cloned()
        .ok_or(ItipError::MissingOrganizer)?;
    let organizer = source_parsed
        .organizer
        .as_ref()
        .map(EmailAddress::with_nfc_name)
        .ok_or(ItipError::MissingOrganizer)?;

    let (reply_attendee_entry, responding_attendee_uri) =
        build_reply_attendee_entry(source_comp, req.identity, req.response);

    let mut reply_vevent = ICalendarComponent::new(ICalendarComponentType::VEvent);
    reply_vevent.add_uid(&source_parsed.uid);
    reply_vevent.add_sequence(i64::from(source_parsed.sequence));
    reply_vevent.add_dtstamp(utc_to_partial_datetime(req.dtstamp_utc));

    let mut referenced_tzids: BTreeSet<String> = BTreeSet::new();

    if let Some(rec_utc) = synthesize_recurrence_id {
        let dtstart_entry = source_comp.property(&ICalendarProperty::Dtstart);
        let duration = (source_parsed.end_utc - source_parsed.start_utc).max(Duration::zero());
        let rec_entry = build_shifted_datetime_entry(
            ICalendarProperty::RecurrenceId,
            dtstart_entry,
            rec_utc,
            source_parsed.is_all_day,
        );
        record_entry_tzid(&rec_entry, &mut referenced_tzids);
        reply_vevent.entries.push(rec_entry);

        let start_entry = build_shifted_datetime_entry(
            ICalendarProperty::Dtstart,
            dtstart_entry,
            rec_utc,
            source_parsed.is_all_day,
        );
        record_entry_tzid(&start_entry, &mut referenced_tzids);
        reply_vevent.entries.push(start_entry);

        let end_entry = build_shifted_datetime_entry(
            ICalendarProperty::Dtend,
            source_comp
                .property(&ICalendarProperty::Dtend)
                .or(dtstart_entry),
            rec_utc + duration,
            source_parsed.is_all_day,
        );
        record_entry_tzid(&end_entry, &mut referenced_tzids);
        reply_vevent.entries.push(end_entry);
    } else {
        if let Some(rec_entry) = source_comp
            .property(&ICalendarProperty::RecurrenceId)
            .cloned()
        {
            record_entry_tzid(&rec_entry, &mut referenced_tzids);
            reply_vevent.entries.push(rec_entry);
        }
        if let Some(start_entry) = source_comp.property(&ICalendarProperty::Dtstart).cloned() {
            record_entry_tzid(&start_entry, &mut referenced_tzids);
            reply_vevent.entries.push(start_entry);
        }
        if let Some(end_entry) = source_comp.property(&ICalendarProperty::Dtend).cloned() {
            record_entry_tzid(&end_entry, &mut referenced_tzids);
            reply_vevent.entries.push(end_entry);
        } else if let Some(dur_entry) = source_comp.property(&ICalendarProperty::Duration).cloned()
        {
            reply_vevent.entries.push(dur_entry);
        }
    }

    let summary_nfc = normalize_text_nfc(&source_parsed.summary);
    reply_vevent.add_property(
        ICalendarProperty::Summary,
        ICalendarValue::Text(summary_nfc.clone()),
    );
    reply_vevent.entries.push(organizer_entry);
    reply_vevent.entries.push(reply_attendee_entry);

    if let Some(comment) = req.comment.map(str::trim).filter(|s| !s.is_empty()) {
        reply_vevent.add_property(
            ICalendarProperty::Comment,
            ICalendarValue::Text(normalize_text_nfc(comment)),
        );
    }

    let mut reply_ical = scheduling_calendar(
        ICalendarMethod::Reply,
        req.prodid.unwrap_or(DEFAULT_ITIP_PRODID),
    );

    copy_referenced_vtimezones(&parsed_doc.raw_ical, &referenced_tzids, &mut reply_ical);

    attach_vevent(&mut reply_ical, reply_vevent);

    Ok(BuiltItipReply {
        ics: serialize_icalendar(&reply_ical),
        organizer,
        responding_attendee_uri,
        uid: source_parsed.uid.clone(),
        sequence: source_parsed.sequence,
        summary: summary_nfc,
    })
}

pub fn build_imip_reply_email(
    req: &ImipReplyEmailRequest<'_>,
) -> Result<BuiltImipEmail, ItipError> {
    let status_label = match req.response {
        RsvpStatus::Accepted => "Accepted",
        RsvpStatus::Tentative => "Tentative",
        RsvpStatus::Declined => "Declined",
        RsvpStatus::NeedsAction => "Response",
    };

    let subject = if req.reply.summary.trim().is_empty() {
        format!("{status_label}: Calendar Invitation")
    } else {
        format!("{status_label}: {}", req.reply.summary.trim())
    };

    let mut text_plain = format!(
        "{} has responded {} to \"{}\".",
        req.from.display_label(),
        status_label,
        req.reply.summary.trim()
    );
    if let Some(comment) = req.comment.map(str::trim).filter(|s| !s.is_empty()) {
        text_plain.push_str("\n\nComment: ");
        text_plain.push_str(comment);
    }

    ImipEmail {
        method: ItipMethod::Reply,
        ics: req.reply.ics.clone(),
        from: req.from.clone(),
        to: vec![req.reply.organizer.clone()],
        subject,
        text_plain,
        in_reply_to: req.in_reply_to.clone(),
        references: req.references.clone(),
        message_id: req.message_id.clone(),
        date: req.date,
    }
    .build()
}

struct ImipEmail {
    method: ItipMethod,
    ics: String,
    from: EmailAddress,
    to: Vec<EmailAddress>,
    subject: String,
    text_plain: String,
    in_reply_to: Option<String>,
    references: Vec<String>,
    message_id: Option<String>,
    date: DateTime<Utc>,
}

impl ImipEmail {
    /// The attached copy is for mail apps that ignore the `text/calendar` part.
    fn build(self) -> Result<BuiltImipEmail, ItipError> {
        let domain = self.from.email.split_once('@').map_or("local", |(_, d)| d);
        let rfc_message_id = self
            .message_id
            .unwrap_or_else(|| generate_rfc_message_id(domain));
        let ics = normalize_text_nfc(&self.ics);
        let subject = normalize_text_nfc(&self.subject);
        let text_plain = normalize_text_nfc(&self.text_plain);
        let from = self.from.with_nfc_name();
        let to: Vec<EmailAddress> = self.to.iter().map(EmailAddress::with_nfc_name).collect();
        let draft = OutgoingMessageDraft {
            message_id: Some(rfc_message_id.clone()),
            in_reply_to: self.in_reply_to,
            references: self.references,
            from,
            to,
            cc: Vec::new(),
            bcc: Vec::new(),
            reply_to: Vec::new(),
            subject,
            date: Some(self.date),
            text_plain,
            text_html: None,
            inline_resources: Vec::new(),
            attachments: vec![OutgoingAttachment {
                filename: "invite.ics".to_string(),
                mime_type: "application/ics".to_string(),
                bytes: ics.as_bytes().to_vec(),
            }],
            calendar_part: Some((self.method, ics)),
        };
        let raw_rfc5322 = build_rfc5322_message(&draft)?;
        Ok(BuiltImipEmail {
            rfc_message_id,
            subject: draft.subject,
            to: draft.to,
            text_plain: draft.text_plain,
            raw_rfc5322,
        })
    }
}

pub fn process_inbound_itip(
    raw_ics: &str,
    existing_events: &[ExistingEventState],
) -> Result<Vec<ItipIngestAction>, ItipError> {
    let parsed_doc = parse_icalendar(raw_ics)?;
    let method = parsed_doc.method.unwrap_or(ItipMethod::Request);
    let vevent_indices = collect_vevent_indices(&parsed_doc.raw_ical);
    let mut actions = Vec::new();

    for (idx, event) in parsed_doc.events.into_iter().enumerate() {
        let existing = find_matching_existing(existing_events, &event.uid, event.recurrence_id_utc);
        let comment = vevent_indices.get(idx).and_then(|&comp_idx| {
            parsed_doc.raw_ical.components[comp_idx]
                .property(&ICalendarProperty::Comment)
                .and_then(|e| e.values.first())
                .and_then(ICalendarValue::as_text)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToString::to_string)
        });

        match method {
            ItipMethod::Request | ItipMethod::Publish | ItipMethod::Counter => {
                if let Some(prev) = existing {
                    if !should_apply_itip_update(
                        prev.sequence,
                        prev.organizer_dtstamp_utc,
                        event.sequence,
                        event.dtstamp_utc,
                    ) {
                        actions.push(ItipIngestAction::IgnoredStale {
                            uid: event.uid,
                            recurrence_id_utc: event.recurrence_id_utc,
                            reason: format!(
                                "incoming REQUEST (seq={}, dtstamp={:?}) older than local (seq={}, dtstamp={:?})",
                                event.sequence,
                                event.dtstamp_utc,
                                prev.sequence,
                                prev.organizer_dtstamp_utc
                            ),
                        });
                        continue;
                    }
                    let sequence_advanced = event.sequence > prev.sequence;
                    actions.push(ItipIngestAction::UpsertRequest {
                        parsed: Box::new(event),
                        sequence_advanced,
                    });
                } else {
                    actions.push(ItipIngestAction::UpsertRequest {
                        parsed: Box::new(event),
                        sequence_advanced: false,
                    });
                }
            }
            ItipMethod::Reply => {
                if event.attendees.is_empty() {
                    actions.push(ItipIngestAction::IgnoredStale {
                        uid: event.uid,
                        recurrence_id_utc: event.recurrence_id_utc,
                        reason: "METHOD:REPLY contained no ATTENDEE property".to_string(),
                    });
                    continue;
                }

                for att in &event.attendees {
                    if let Some(prev) = existing {
                        let existing_att_dtstamp = prev
                            .attendees
                            .iter()
                            .find(|a| a.email.eq_ignore_ascii_case(&att.email))
                            .and_then(|a| a.attendee_dtstamp_utc);

                        // RFC 5546 §2.1.5: enforce (SEQUENCE, attendee DTSTAMP) ordering.
                        if !should_apply_itip_update(
                            prev.sequence,
                            existing_att_dtstamp,
                            prev.replied_sequence(&event),
                            event.dtstamp_utc,
                        ) {
                            actions.push(ItipIngestAction::IgnoredStale {
                                uid: event.uid.clone(),
                                recurrence_id_utc: event.recurrence_id_utc,
                                reason: format!(
                                    "incoming REPLY from {} (seq={}, dtstamp={:?}) older than local (seq={}, attendee_dtstamp={:?})",
                                    att.email,
                                    event.sequence,
                                    event.dtstamp_utc,
                                    prev.sequence,
                                    existing_att_dtstamp
                                ),
                            });
                            continue;
                        }
                    }

                    actions.push(ItipIngestAction::UpdateAttendeePartstat {
                        uid: event.uid.clone(),
                        recurrence_id_utc: event.recurrence_id_utc,
                        sequence: event.sequence,
                        attendee_email: att.email.clone(),
                        partstat: att.partstat,
                        attendee_dtstamp_utc: event.dtstamp_utc,
                        comment: comment.clone(),
                    });
                }
            }
            ItipMethod::Cancel => {
                if let Some(prev) = existing
                    && !should_apply_itip_update(
                        prev.sequence,
                        prev.organizer_dtstamp_utc,
                        event.sequence,
                        event.dtstamp_utc,
                    )
                {
                    actions.push(ItipIngestAction::IgnoredStale {
                        uid: event.uid,
                        recurrence_id_utc: event.recurrence_id_utc,
                        reason: format!(
                            "incoming CANCEL (seq={}, dtstamp={:?}) older than local (seq={}, dtstamp={:?})",
                            event.sequence,
                            event.dtstamp_utc,
                            prev.sequence,
                            prev.organizer_dtstamp_utc
                        ),
                    });
                    continue;
                }

                if let Some(rec_id) = event.recurrence_id_utc {
                    let mut cancelled_event = event;
                    cancelled_event.status = EventStatus::Cancelled;
                    actions.push(ItipIngestAction::CancelOccurrence {
                        uid: cancelled_event.uid.clone(),
                        recurrence_id_utc: rec_id,
                        sequence: cancelled_event.sequence,
                        dtstamp_utc: cancelled_event.dtstamp_utc,
                        parsed: Box::new(cancelled_event),
                    });
                } else {
                    actions.push(ItipIngestAction::CancelSeries {
                        uid: event.uid,
                        sequence: event.sequence,
                        dtstamp_utc: event.dtstamp_utc,
                    });
                }
            }
        }
    }

    Ok(actions)
}

pub fn apply_itip_action_to_event(
    event: &mut CalendarEvent,
    attendees: &mut Vec<EventAttendee>,
    action: &ItipIngestAction,
) -> bool {
    match action {
        ItipIngestAction::UpsertRequest { parsed, .. } => {
            if parsed.uid != event.ical_uid || parsed.recurrence_id_utc != event.recurrence_id_utc {
                return false;
            }
            event.sequence = parsed.sequence;
            event.summary = parsed.summary.clone();
            event.description = parsed.description.clone();
            event.location = parsed.location.clone();
            event.conference_url = parsed.conference_url.clone();
            event.start_utc = parsed.start_utc;
            event.end_utc = parsed.end_utc;
            event.timezone_iana = parsed.timezone_iana.clone();
            event.is_all_day = parsed.is_all_day;
            event.all_day_start_date = parsed.all_day_start_date;
            event.all_day_end_date = parsed.all_day_end_date;
            event.rrule = parsed.rrule.clone();
            event.rdates_utc = parsed.rdates_utc.clone();
            event.exdates_utc = parsed.exdates_utc.clone();
            event.status = parsed.status;
            event.organizer = parsed.organizer.clone();
            event.organizer_dtstamp_utc = parsed.dtstamp_utc;
            true
        }
        ItipIngestAction::UpdateAttendeePartstat {
            uid,
            recurrence_id_utc,
            attendee_email,
            partstat,
            attendee_dtstamp_utc,
            comment,
            ..
        } => {
            if *uid != event.ical_uid || *recurrence_id_utc != event.recurrence_id_utc {
                return false;
            }
            if let Some(existing) = attendees
                .iter_mut()
                .find(|a| a.email.eq_ignore_ascii_case(attendee_email))
            {
                existing.partstat = *partstat;
                existing.attendee_dtstamp_utc = *attendee_dtstamp_utc;
                if let Some(c) = comment {
                    existing.comment = Some(c.clone());
                }
                if existing.is_self {
                    event.self_rsvp = Some(*partstat);
                }
            } else {
                attendees.push(EventAttendee {
                    event_id: event.id,
                    email: attendee_email.to_ascii_lowercase(),
                    display_name: None,
                    is_organizer: false,
                    is_self: false,
                    partstat: *partstat,
                    rsvp_requested: false,
                    attendee_dtstamp_utc: *attendee_dtstamp_utc,
                    comment: comment.clone(),
                });
            }
            true
        }
        ItipIngestAction::CancelSeries {
            uid,
            sequence,
            dtstamp_utc,
        } => {
            if *uid != event.ical_uid || event.recurrence_id_utc.is_some() {
                return false;
            }
            event.status = EventStatus::Cancelled;
            event.sequence = (*sequence).max(event.sequence);
            event.organizer_dtstamp_utc = dtstamp_utc.or(event.organizer_dtstamp_utc);
            true
        }
        ItipIngestAction::CancelOccurrence {
            uid,
            recurrence_id_utc,
            sequence,
            dtstamp_utc,
            ..
        } => {
            if *uid != event.ical_uid || event.recurrence_id_utc != Some(*recurrence_id_utc) {
                return false;
            }
            event.status = EventStatus::Cancelled;
            event.sequence = (*sequence).max(event.sequence);
            event.organizer_dtstamp_utc = dtstamp_utc.or(event.organizer_dtstamp_utc);
            true
        }
        ItipIngestAction::IgnoredStale { .. } => false,
    }
}

fn find_matching_existing<'a>(
    existing_events: &'a [ExistingEventState],
    uid: &str,
    recurrence_id_utc: Option<DateTime<Utc>>,
) -> Option<&'a ExistingEventState> {
    existing_events
        .iter()
        .find(|e| e.uid == uid && e.recurrence_id_utc == recurrence_id_utc)
        .or_else(|| {
            recurrence_id_utc.and_then(|_| {
                existing_events
                    .iter()
                    .find(|e| e.uid == uid && e.recurrence_id_utc.is_none())
            })
        })
}

fn collect_vevent_indices(ical: &ICalendar) -> Vec<usize> {
    ical.components
        .iter()
        .enumerate()
        .filter_map(|(idx, c)| (c.component_type == ICalendarComponentType::VEvent).then_some(idx))
        .collect()
}

fn strip_vcalendar_method(ical: &mut ICalendar) {
    if let Some(vcal) = ical
        .components
        .iter_mut()
        .find(|c| c.component_type == ICalendarComponentType::VCalendar)
    {
        vcal.entries
            .retain(|entry| entry.name != ICalendarProperty::Method);
    }
}

fn clone_master_as_detached_exception(
    ical: &mut ICalendar,
    master_idx: usize,
    master_parsed: &ParsedIcalEvent,
    recurrence_id_utc: DateTime<Utc>,
) -> usize {
    let master = ical.components[master_idx].clone();
    let duration = (master_parsed.end_utc - master_parsed.start_utc).max(Duration::zero());
    let dtstart_template = master.property(&ICalendarProperty::Dtstart).cloned();
    let dtend_template = master.property(&ICalendarProperty::Dtend).cloned();

    let mut exc = ICalendarComponent {
        component_type: ICalendarComponentType::VEvent,
        entries: master
            .entries
            .into_iter()
            .filter(|entry| {
                !matches!(
                    entry.name,
                    ICalendarProperty::Rrule
                        | ICalendarProperty::Rdate
                        | ICalendarProperty::Exdate
                        | ICalendarProperty::RecurrenceId
                        | ICalendarProperty::Dtstart
                        | ICalendarProperty::Dtend
                )
            })
            .collect(),
        component_ids: Vec::new(),
    };

    exc.entries.push(build_shifted_datetime_entry(
        ICalendarProperty::RecurrenceId,
        dtstart_template.as_ref(),
        recurrence_id_utc,
        master_parsed.is_all_day,
    ));
    exc.entries.push(build_shifted_datetime_entry(
        ICalendarProperty::Dtstart,
        dtstart_template.as_ref(),
        recurrence_id_utc,
        master_parsed.is_all_day,
    ));
    if dtend_template.is_some() || !exc.has_property(&ICalendarProperty::Duration) {
        exc.entries.push(build_shifted_datetime_entry(
            ICalendarProperty::Dtend,
            dtend_template.as_ref().or(dtstart_template.as_ref()),
            recurrence_id_utc + duration,
            master_parsed.is_all_day,
        ));
    }

    let child_subcomponents: Vec<ICalendarComponent> = master
        .component_ids
        .iter()
        .filter_map(|&cid| ical.components.get(cid as usize).cloned())
        .collect();

    let exc_idx = ical.components.len();
    ical.components.push(exc);

    for child in child_subcomponents {
        let child_id = ical.components.len() as u32;
        ical.components.push(child);
        ical.components[exc_idx].component_ids.push(child_id);
    }

    if let Some(vcal) = ical
        .components
        .iter_mut()
        .find(|c| c.component_type == ICalendarComponentType::VCalendar)
    {
        vcal.component_ids.push(exc_idx as u32);
    }

    exc_idx
}

fn patch_attendee_partstat(
    vevent: &mut ICalendarComponent,
    identity: &AttendeeIdentitySet,
    response: RsvpStatus,
) -> String {
    let target_partstat = rsvp_to_calcard_partstat(response);

    for entry in vevent.properties_mut(&ICalendarProperty::Attendee) {
        let Some(raw_uri) = extract_raw_uri(entry) else {
            continue;
        };
        if !identity.matches_address(&raw_uri) {
            continue;
        }
        set_or_replace_partstat_param(entry, target_partstat);
        entry
            .params
            .retain(|p| p.name != ICalendarParameterName::Rsvp);
        return raw_uri;
    }

    let primary_uri = identity.primary_mailto();
    let mut params = Vec::new();
    if let Some(cn) = identity
        .display_name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        params.push(ICalendarParameter::cn(normalize_text_nfc(cn)));
    }
    params.push(ICalendarParameter::partstat(
        ICalendarParameterValue::Partstat(target_partstat),
    ));

    vevent.add_property_with_params(
        ICalendarProperty::Attendee,
        params,
        ICalendarValue::Uri(Uri::Location(primary_uri.clone())),
    );
    primary_uri
}

fn build_reply_attendee_entry(
    source_comp: &ICalendarComponent,
    identity: &AttendeeIdentitySet,
    response: RsvpStatus,
) -> (ICalendarEntry, String) {
    let target_partstat = rsvp_to_calcard_partstat(response);

    for entry in source_comp.properties(&ICalendarProperty::Attendee) {
        let Some(raw_uri) = extract_raw_uri(entry) else {
            continue;
        };
        if !identity.matches_address(&raw_uri) {
            continue;
        }

        let mut params = Vec::new();
        if let Some(cn) = entry
            .parameter(&ICalendarParameterName::Cn)
            .and_then(ICalendarParameterValue::as_text)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .or_else(|| {
                identity
                    .display_name
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
            })
        {
            params.push(ICalendarParameter::cn(normalize_text_nfc(cn)));
        }
        params.push(ICalendarParameter::partstat(
            ICalendarParameterValue::Partstat(target_partstat),
        ));

        let values = if entry.values.is_empty() {
            vec![ICalendarValue::Uri(Uri::Location(raw_uri.clone()))]
        } else {
            entry.values.clone()
        };

        return (
            ICalendarEntry {
                name: ICalendarProperty::Attendee,
                params,
                values,
            },
            raw_uri,
        );
    }

    let primary_uri = identity.primary_mailto();
    let mut params = Vec::new();
    if let Some(cn) = identity
        .display_name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        params.push(ICalendarParameter::cn(normalize_text_nfc(cn)));
    }
    params.push(ICalendarParameter::partstat(
        ICalendarParameterValue::Partstat(target_partstat),
    ));

    (
        ICalendarEntry {
            name: ICalendarProperty::Attendee,
            params,
            values: vec![ICalendarValue::Uri(Uri::Location(primary_uri.clone()))],
        },
        primary_uri,
    )
}

fn apply_calendar_event_fields_to_vevent(
    comp: &mut ICalendarComponent,
    event: &CalendarEvent,
    attendees: &[EventAttendee],
    dtstamp_utc: DateTime<Utc>,
) {
    set_or_insert_text_property(comp, ICalendarProperty::Uid, &event.ical_uid);
    set_or_insert_sequence(comp, i64::from(event.sequence));
    set_or_insert_dtstamp(comp, dtstamp_utc);
    set_or_insert_text_property(comp, ICalendarProperty::Summary, &event.summary);

    if event.description.is_empty() {
        comp.entries
            .retain(|e| e.name != ICalendarProperty::Description);
    } else {
        set_or_insert_text_property(comp, ICalendarProperty::Description, &event.description);
    }

    if let Some(loc) = event
        .location
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        set_or_insert_text_property(comp, ICalendarProperty::Location, loc);
    } else {
        comp.entries
            .retain(|e| e.name != ICalendarProperty::Location);
    }

    set_or_insert_status(comp, event.status);

    let dtstart_entry = build_event_boundary_entry(
        ICalendarProperty::Dtstart,
        event.start_utc,
        event.is_all_day,
        event.all_day_start_date,
        &event.timezone_iana,
    );
    let dtend_entry = build_event_boundary_entry(
        ICalendarProperty::Dtend,
        event.end_utc,
        event.is_all_day,
        event.all_day_end_date,
        &event.timezone_iana,
    );
    replace_or_push_entry(comp, dtstart_entry);
    comp.entries
        .retain(|e| e.name != ICalendarProperty::Duration);
    replace_or_push_entry(comp, dtend_entry);

    if let Some(rec_id) = event.recurrence_id_utc {
        let rec_entry = build_event_boundary_entry(
            ICalendarProperty::RecurrenceId,
            rec_id,
            event.is_all_day,
            event.is_all_day.then(|| rec_id.date_naive()),
            &event.timezone_iana,
        );
        replace_or_push_entry(comp, rec_entry);
    }

    if let Some(rrule_text) = event
        .rrule
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let stripped = rrule_text
            .strip_prefix("RRULE:")
            .or_else(|| rrule_text.strip_prefix("rrule:"))
            .unwrap_or(rrule_text);
        replace_or_push_entry(
            comp,
            ICalendarEntry {
                name: ICalendarProperty::Rrule,
                params: Vec::new(),
                values: vec![ICalendarValue::Text(stripped.to_string())],
            },
        );
    } else {
        comp.entries.retain(|e| e.name != ICalendarProperty::Rrule);
    }

    if let Some(org) = &event.organizer
        && !comp.has_property(&ICalendarProperty::Organizer)
    {
        let mut params = Vec::new();
        if let Some(cn) = org.name.as_deref().filter(|s| !s.trim().is_empty()) {
            params.push(ICalendarParameter::cn(normalize_text_nfc(cn)));
        }
        comp.add_property_with_params(
            ICalendarProperty::Organizer,
            params,
            ICalendarValue::Uri(Uri::Location(format!("mailto:{}", org.email.trim()))),
        );
    }

    if !attendees.is_empty() {
        for att in attendees {
            if let Some(existing_entry) =
                comp.properties_mut(&ICalendarProperty::Attendee)
                    .find(|entry| {
                        extract_raw_uri(entry).is_some_and(|uri| {
                            normalize_calendar_address(&uri)
                                == att.email.trim().to_ascii_lowercase()
                        })
                    })
            {
                set_or_replace_partstat_param(
                    existing_entry,
                    rsvp_to_calcard_partstat(att.partstat),
                );
            } else {
                let mut params = Vec::new();
                if let Some(cn) = att.display_name.as_deref().filter(|s| !s.trim().is_empty()) {
                    params.push(ICalendarParameter::cn(normalize_text_nfc(cn)));
                }
                params.push(ICalendarParameter::partstat(
                    ICalendarParameterValue::Partstat(rsvp_to_calcard_partstat(att.partstat)),
                ));
                if att.rsvp_requested {
                    params.push(ICalendarParameter::rsvp(true));
                }
                comp.add_property_with_params(
                    ICalendarProperty::Attendee,
                    params,
                    ICalendarValue::Uri(Uri::Location(format!("mailto:{}", att.email.trim()))),
                );
            }
        }
    }
}

fn build_vevent_from_calendar_event(
    event: &CalendarEvent,
    attendees: &[EventAttendee],
    dtstamp_utc: DateTime<Utc>,
) -> ICalendarComponent {
    let mut comp = ICalendarComponent::new(ICalendarComponentType::VEvent);
    apply_calendar_event_fields_to_vevent(&mut comp, event, attendees, dtstamp_utc);
    comp
}

fn build_event_boundary_entry(
    prop: ICalendarProperty,
    dt_utc: DateTime<Utc>,
    is_all_day: bool,
    all_day_date: Option<NaiveDate>,
    timezone_iana: &str,
) -> ICalendarEntry {
    if is_all_day {
        let date = all_day_date.unwrap_or_else(|| dt_utc.date_naive());
        return ICalendarEntry {
            name: prop,
            params: vec![ICalendarParameter::new(
                ICalendarParameterName::Value,
                ICalendarParameterValue::Value(ICalendarValueType::Date),
            )],
            values: vec![ICalendarValue::PartialDateTime(Box::new(
                naive_date_to_partial(date),
            ))],
        };
    }

    if !timezone_iana.eq_ignore_ascii_case("UTC")
        && let Some(tz) = resolve_timezone(timezone_iana)
    {
        let local = dt_utc.with_timezone(&tz);
        return ICalendarEntry {
            name: prop,
            params: vec![ICalendarParameter::new(
                ICalendarParameterName::Tzid,
                ICalendarParameterValue::Text(tz.name().to_string()),
            )],
            values: vec![ICalendarValue::PartialDateTime(Box::new(
                local_to_partial_datetime(&local),
            ))],
        };
    }

    ICalendarEntry {
        name: prop,
        params: Vec::new(),
        values: vec![ICalendarValue::PartialDateTime(Box::new(
            utc_to_partial_datetime(dt_utc),
        ))],
    }
}

fn build_shifted_datetime_entry(
    prop: ICalendarProperty,
    template: Option<&ICalendarEntry>,
    target_utc: DateTime<Utc>,
    is_all_day: bool,
) -> ICalendarEntry {
    if is_all_day {
        let date = target_utc.date_naive();
        return ICalendarEntry {
            name: prop,
            params: vec![ICalendarParameter::new(
                ICalendarParameterName::Value,
                ICalendarParameterValue::Value(ICalendarValueType::Date),
            )],
            values: vec![ICalendarValue::PartialDateTime(Box::new(
                naive_date_to_partial(date),
            ))],
        };
    }

    if let Some(tzid) = template.and_then(|e| e.tz_id())
        && let Some(tz) = resolve_timezone(tzid)
    {
        let local = target_utc.with_timezone(&tz);
        return ICalendarEntry {
            name: prop,
            params: vec![ICalendarParameter::new(
                ICalendarParameterName::Tzid,
                ICalendarParameterValue::Text(tzid.to_string()),
            )],
            values: vec![ICalendarValue::PartialDateTime(Box::new(
                local_to_partial_datetime(&local),
            ))],
        };
    }

    ICalendarEntry {
        name: prop,
        params: Vec::new(),
        values: vec![ICalendarValue::PartialDateTime(Box::new(
            utc_to_partial_datetime(target_utc),
        ))],
    }
}

fn copy_referenced_vtimezones(
    source: &ICalendar,
    referenced_tzids: &BTreeSet<String>,
    dest: &mut ICalendar,
) {
    if referenced_tzids.is_empty() {
        return;
    }

    for comp in &source.components {
        if comp.component_type != ICalendarComponentType::VTimezone {
            continue;
        }
        let Some(tzid) = comp
            .property(&ICalendarProperty::Tzid)
            .and_then(|e| e.values.first())
            .and_then(ICalendarValue::as_text)
        else {
            continue;
        };
        if !referenced_tzids.contains(tzid) {
            continue;
        }

        let tz_id = dest.components.len() as u32;
        dest.components[0].component_ids.push(tz_id);
        dest.components.push(ICalendarComponent {
            component_type: ICalendarComponentType::VTimezone,
            entries: comp.entries.clone(),
            component_ids: Vec::new(),
        });

        for &child_id in &comp.component_ids {
            if let Some(child) = source.components.get(child_id as usize) {
                let new_child_id = dest.components.len() as u32;
                dest.components.push(ICalendarComponent {
                    component_type: child.component_type.clone(),
                    entries: child.entries.clone(),
                    component_ids: Vec::new(),
                });
                dest.components[tz_id as usize]
                    .component_ids
                    .push(new_child_id);
            }
        }
    }
}

fn record_entry_tzid(entry: &ICalendarEntry, tzids: &mut BTreeSet<String>) {
    if let Some(tzid) = entry.tz_id() {
        tzids.insert(tzid.to_string());
    }
}

fn set_or_insert_dtstamp(comp: &mut ICalendarComponent, dtstamp_utc: DateTime<Utc>) {
    let entry = ICalendarEntry {
        name: ICalendarProperty::Dtstamp,
        params: Vec::new(),
        values: vec![ICalendarValue::PartialDateTime(Box::new(
            utc_to_partial_datetime(dtstamp_utc),
        ))],
    };
    replace_or_push_entry(comp, entry);
}

fn set_or_insert_sequence(comp: &mut ICalendarComponent, sequence: i64) {
    let entry = ICalendarEntry {
        name: ICalendarProperty::Sequence,
        params: Vec::new(),
        values: vec![ICalendarValue::Integer(sequence)],
    };
    replace_or_push_entry(comp, entry);
}

fn set_or_insert_status(comp: &mut ICalendarComponent, status: EventStatus) {
    let calcard_status = match status {
        EventStatus::Confirmed => ICalendarStatus::Confirmed,
        EventStatus::Tentative => ICalendarStatus::Tentative,
        EventStatus::Cancelled => ICalendarStatus::Cancelled,
    };
    let entry = ICalendarEntry {
        name: ICalendarProperty::Status,
        params: Vec::new(),
        values: vec![ICalendarValue::Status(calcard_status)],
    };
    replace_or_push_entry(comp, entry);
}

fn set_or_insert_text_property(
    comp: &mut ICalendarComponent,
    prop: ICalendarProperty,
    value: &str,
) {
    let normalized = if prop == ICalendarProperty::Uid {
        value.to_string()
    } else {
        normalize_text_nfc(value)
    };
    let entry = ICalendarEntry {
        name: prop,
        params: Vec::new(),
        values: vec![ICalendarValue::Text(normalized)],
    };
    replace_or_push_entry(comp, entry);
}

fn replace_or_push_entry(comp: &mut ICalendarComponent, entry: ICalendarEntry) {
    if let Some(existing) = comp.entries.iter_mut().find(|e| e.name == entry.name) {
        *existing = entry;
    } else {
        comp.entries.push(entry);
    }
}

fn set_or_replace_partstat_param(
    entry: &mut ICalendarEntry,
    partstat: ICalendarParticipationStatus,
) {
    if let Some(existing) = entry
        .params
        .iter_mut()
        .find(|p| p.name == ICalendarParameterName::Partstat)
    {
        existing.value = ICalendarParameterValue::Partstat(partstat);
    } else {
        entry.params.push(ICalendarParameter::partstat(
            ICalendarParameterValue::Partstat(partstat),
        ));
    }
}

fn extract_raw_uri(entry: &ICalendarEntry) -> Option<String> {
    entry
        .values
        .first()
        .and_then(ICalendarValue::as_text)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
}

fn rsvp_to_calcard_partstat(status: RsvpStatus) -> ICalendarParticipationStatus {
    match status {
        RsvpStatus::NeedsAction => ICalendarParticipationStatus::NeedsAction,
        RsvpStatus::Accepted => ICalendarParticipationStatus::Accepted,
        RsvpStatus::Tentative => ICalendarParticipationStatus::Tentative,
        RsvpStatus::Declined => ICalendarParticipationStatus::Declined,
    }
}

fn utc_to_partial_datetime(dt: DateTime<Utc>) -> PartialDateTime {
    PartialDateTime {
        year: Some(dt.year() as u16),
        month: Some(dt.month() as u8),
        day: Some(dt.day() as u8),
        hour: Some(dt.hour() as u8),
        minute: Some(dt.minute() as u8),
        second: Some(dt.second() as u8),
        tz_hour: Some(0),
        tz_minute: Some(0),
        tz_minus: false,
    }
}

fn local_to_partial_datetime(dt: &DateTime<chrono_tz::Tz>) -> PartialDateTime {
    PartialDateTime {
        year: Some(dt.year() as u16),
        month: Some(dt.month() as u8),
        day: Some(dt.day() as u8),
        hour: Some(dt.hour() as u8),
        minute: Some(dt.minute() as u8),
        second: Some(dt.second() as u8),
        tz_hour: None,
        tz_minute: None,
        tz_minus: false,
    }
}

fn naive_date_to_partial(date: NaiveDate) -> PartialDateTime {
    PartialDateTime {
        year: Some(date.year() as u16),
        month: Some(date.month() as u8),
        day: Some(date.day() as u8),
        hour: None,
        minute: None,
        second: None,
        tz_hour: None,
        tz_minute: None,
        tz_minus: false,
    }
}

fn has_mailto_prefix(raw: &str) -> bool {
    raw.split_once(':')
        .is_some_and(|(scheme, _)| scheme.eq_ignore_ascii_case("mailto"))
}

pub fn normalize_calendar_address(raw: &str) -> String {
    let trimmed = raw.trim();
    let without_scheme = trimmed
        .split_once(':')
        .filter(|(scheme, _)| scheme.eq_ignore_ascii_case("mailto"))
        .map_or(trimmed, |(_, addr)| addr);
    without_scheme.trim().to_ascii_lowercase()
}
