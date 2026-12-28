use std::collections::BTreeMap;

use super::*;
use crate::ical::Tz;
use crate::recurrence::{has_instance, is_recurring, keeps_series_time, set_times};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GuestNoticeKind {
    Invitation,
    Update,
    Cancellation,
    /// The event goes on without these guests.
    Removal,
}

impl GuestNoticeKind {
    pub fn method(self) -> ItipMethod {
        match self {
            Self::Invitation | Self::Update => ItipMethod::Request,
            Self::Cancellation | Self::Removal => ItipMethod::Cancel,
        }
    }
}

/// One message that an organizer owes some of the guests.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GuestNotice {
    pub kind: GuestNoticeKind,
    pub recipients: Vec<EmailAddress>,
    pub ics: String,
    /// What the mail text describes.
    pub event: CalendarEvent,
}

/// A `VEVENT` some guests get with `METHOD:REQUEST`.
struct Invitation {
    event: CalendarEvent,
    /// The answers so far were for another time.
    asks_again: bool,
}

/// A `VEVENT` some guests get with `METHOD:CANCEL`.
struct Cancellation {
    event: CalendarEvent,
    kind: GuestNoticeKind,
}

struct GuestPlan {
    address: EmailAddress,
    is_new: bool,
    invitations: Vec<usize>,
    cancellations: Vec<usize>,
}

struct Planner<'a> {
    identity: &'a AttendeeIdentitySet,
    invitations: Vec<Invitation>,
    cancellations: Vec<Cancellation>,
    guests: BTreeMap<String, GuestPlan>,
}

/// The messages an edit calls for, when the server does not send them itself. `saved_ics` is the
/// resource as the server holds it after the edit, or `None` when it was deleted. Empty unless
/// `identity` organizes the event.
pub fn guest_notices(
    change: &CalendarSeriesChange,
    saved_ics: Option<&str>,
    identity: &AttendeeIdentitySet,
    dtstamp_utc: DateTime<Utc>,
) -> Result<Vec<GuestNotice>, ItipError> {
    let mut planner = Planner {
        identity,
        invitations: Vec::new(),
        cancellations: Vec::new(),
        guests: BTreeMap::new(),
    };
    planner.plan(change)?;
    planner.into_notices(change, saved_ics, dtstamp_utc)
}

fn master_of(members: &[CalendarSeriesMember]) -> Option<&CalendarSeriesMember> {
    members
        .iter()
        .find(|member| member.event.recurrence_id_utc.is_none())
}

fn is_listed(guests: &[&EventAttendee], guest: &EventAttendee) -> bool {
    guests
        .iter()
        .any(|other| other.email.eq_ignore_ascii_case(&guest.email))
}

fn instance_of(master: &CalendarEvent, recurrence_id: DateTime<Utc>) -> CalendarEvent {
    let mut instance = master.clone();
    let duration = master.end_utc - master.start_utc;
    instance.recurrence_id_utc = Some(recurrence_id);
    instance.rrule = None;
    instance.rdates_utc.clear();
    instance.exdates_utc.clear();
    set_times(
        &mut instance,
        recurrence_id,
        recurrence_id + duration,
        master.is_all_day,
    );
    instance
}

fn guest_list(member: &CalendarSeriesMember) -> BTreeSet<String> {
    member
        .attendees
        .iter()
        .map(|attendee| attendee.email.trim().to_ascii_lowercase())
        .collect()
}

/// The occurrences an edit took out of a series, if it changed nothing else that the guests do
/// not know. The revision and their own answers do not count.
fn skipped_occurrences(
    prior: &CalendarSeriesMember,
    pending: &CalendarSeriesMember,
) -> Option<Vec<DateTime<Utc>>> {
    let mut otherwise = pending.clone();
    otherwise.event.exdates_utc = prior.event.exdates_utc.clone();
    otherwise.event.sequence = prior.event.sequence;
    otherwise.event.organizer_dtstamp_utc = prior.event.organizer_dtstamp_utc;
    if guest_list(prior) == guest_list(pending) {
        otherwise.attendees = prior.attendees.clone();
    }
    let brings_one_back = prior
        .event
        .exdates_utc
        .iter()
        .any(|exdate| !pending.event.exdates_utc.contains(exdate));
    if otherwise != *prior || brings_one_back {
        return None;
    }
    let skipped = pending
        .event
        .exdates_utc
        .iter()
        .copied()
        .filter(|exdate| !prior.event.exdates_utc.contains(exdate))
        .collect();
    Some(skipped)
}

/// Whether the guests have to answer again, as RFC 5546 section 2.1.4 lists for a new `SEQUENCE`.
fn moves_event(before: &CalendarEvent, after: &CalendarEvent) -> bool {
    if after.recurrence_id_utc.is_some() && before.recurrence_id_utc.is_none() {
        return !keeps_series_time(after, before);
    }
    times_differ(before, after) || before.rrule != after.rrule
}

impl Planner<'_> {
    fn guests_of<'m>(&self, member: &'m CalendarSeriesMember) -> Vec<&'m EventAttendee> {
        let organizes = member
            .event
            .organizer
            .as_ref()
            .is_some_and(|organizer| self.identity.matches_address(&organizer.email));
        if !organizes {
            return Vec::new();
        }
        member
            .attendees
            .iter()
            .filter(|attendee| {
                !attendee.is_organizer
                    && !self.identity.matches_address(&attendee.email)
                    && attendee.email.contains('@')
            })
            .collect()
    }

    fn plan_for(&mut self, guest: &EventAttendee) -> &mut GuestPlan {
        self.guests
            .entry(guest.email.trim().to_ascii_lowercase())
            .or_insert_with(|| GuestPlan {
                address: EmailAddress::new(guest.display_name.as_deref(), &guest.email)
                    .with_nfc_name(),
                is_new: false,
                invitations: Vec::new(),
                cancellations: Vec::new(),
            })
    }

    fn cancel(&mut self, guests: &[&EventAttendee], event: CalendarEvent, kind: GuestNoticeKind) {
        if guests.is_empty() {
            return;
        }
        let index = self.cancellations.len();
        self.cancellations.push(Cancellation { event, kind });
        for guest in guests {
            self.plan_for(guest).cancellations.push(index);
        }
    }

    fn invite(
        &mut self,
        guests: &[&EventAttendee],
        known: &[&EventAttendee],
        event: CalendarEvent,
        asks_again: bool,
    ) {
        let index = self.invitations.len();
        self.invitations.push(Invitation { event, asks_again });
        for guest in guests {
            let is_new = !is_listed(known, guest);
            let plan = self.plan_for(guest);
            plan.is_new |= is_new;
            plan.invitations.push(index);
        }
    }

    fn plan(&mut self, change: &CalendarSeriesChange) -> Result<(), ItipError> {
        let prior_master = master_of(&change.prior);
        let pending_master = master_of(&change.pending);
        let mut skipped: Vec<DateTime<Utc>> = Vec::new();
        let mut resends_series = false;

        for (prior, pending) in change.edits() {
            let is_master = pending.event.recurrence_id_utc.is_none();
            if let Some(prior) = prior
                && let Some(occurrences) = skipped_occurrences(prior, pending)
            {
                for occurrence in occurrences {
                    self.skip_occurrence(change, pending, occurrence);
                    skipped.push(occurrence);
                }
                continue;
            }
            resends_series |= is_master;

            let before = prior.or(prior_master.filter(|_| !is_master));
            let known = before.map_or_else(Vec::new, |member| self.guests_of(member));
            let invited = self.guests_of(pending);
            let dropped: Vec<&EventAttendee> = known
                .iter()
                .copied()
                .filter(|guest| !is_listed(&invited, guest))
                .collect();
            if let Some(before) = before {
                let mut event = pending.event.clone();
                event.organizer = before.event.organizer.clone();
                self.cancel(&dropped, event, GuestNoticeKind::Removal);
            }
            let asks_again =
                before.is_some_and(|before| moves_event(&before.event, &pending.event));
            self.invite(&invited, &known, pending.event.clone(), asks_again);
        }

        let last_sequence = change
            .prior
            .iter()
            .map(|member| member.event.sequence)
            .max()
            .unwrap_or_default();
        for removed in change.removals() {
            let guests = self.guests_of(removed);
            let mut event = removed.event.clone();
            let Some(recurrence_id) = removed.event.recurrence_id_utc else {
                event.sequence = last_sequence + 1;
                self.cancel(&guests, event, GuestNoticeKind::Cancellation);
                continue;
            };
            if skipped.contains(&recurrence_id) {
                continue;
            }
            event.sequence += 1;
            let Some(master) = pending_master else {
                self.cancel(&guests, event, GuestNoticeKind::Cancellation);
                continue;
            };
            let in_series = self.guests_of(master);
            let (staying, leaving): (Vec<&EventAttendee>, Vec<&EventAttendee>) = guests
                .iter()
                .copied()
                .partition(|guest| is_listed(&in_series, guest));
            self.cancel(&leaving, event.clone(), GuestNoticeKind::Removal);

            let returns_to_series = is_recurring(&master.event)
                && has_instance(&master.event, recurrence_id).map_err(ItipError::Ical)?;
            if returns_to_series && !resends_series {
                let mut instance = instance_of(&master.event, recurrence_id);
                instance.sequence = instance.sequence.max(event.sequence);
                self.invite(&staying, &guests, instance, true);
            }
        }
        Ok(())
    }

    fn skip_occurrence(
        &mut self,
        change: &CalendarSeriesChange,
        master: &CalendarSeriesMember,
        occurrence: DateTime<Utc>,
    ) {
        let detached = change
            .prior
            .iter()
            .find(|member| member.event.recurrence_id_utc == Some(occurrence));
        let mut event = match detached {
            Some(detached) => detached.event.clone(),
            None => instance_of(&master.event, occurrence),
        };
        event.sequence = master
            .event
            .sequence
            .max(detached.map_or(0, |detached| detached.event.sequence + 1));
        let guests = self.guests_of(detached.unwrap_or(master));
        self.cancel(&guests, event, GuestNoticeKind::Cancellation);
    }

    /// Guests who get the same `VEVENT`s share one mail.
    fn into_notices(
        self,
        change: &CalendarSeriesChange,
        saved_ics: Option<&str>,
        dtstamp_utc: DateTime<Utc>,
    ) -> Result<Vec<GuestNotice>, ItipError> {
        let mut invited: BTreeMap<(Vec<usize>, bool), Vec<EmailAddress>> = BTreeMap::new();
        let mut cancelled: BTreeMap<Vec<usize>, Vec<EmailAddress>> = BTreeMap::new();
        for plan in self.guests.into_values() {
            if !plan.invitations.is_empty() {
                invited
                    .entry((plan.invitations, plan.is_new))
                    .or_default()
                    .push(plan.address.clone());
            }
            let whole_series = plan
                .cancellations
                .iter()
                .copied()
                .find(|index| self.cancellations[*index].event.recurrence_id_utc.is_none());
            let cancellations = whole_series.map_or(plan.cancellations, |index| vec![index]);
            if !cancellations.is_empty() {
                cancelled
                    .entry(cancellations)
                    .or_default()
                    .push(plan.address);
            }
        }

        let mut notices = Vec::new();
        if let Some(saved_ics) = saved_ics {
            for ((indices, is_new), recipients) in invited {
                let items: Vec<&Invitation> = indices
                    .iter()
                    .map(|index| &self.invitations[*index])
                    .collect();
                notices.push(GuestNotice {
                    kind: if is_new {
                        GuestNoticeKind::Invitation
                    } else {
                        GuestNoticeKind::Update
                    },
                    recipients,
                    ics: request_ics(saved_ics, &items, self.identity, dtstamp_utc)?,
                    event: items[0].event.clone(),
                });
            }
        }
        let master = master_of(&change.prior).map(|member| &member.event);
        for (indices, recipients) in cancelled {
            let items: Vec<&Cancellation> = indices
                .iter()
                .map(|index| &self.cancellations[*index])
                .collect();
            notices.push(GuestNotice {
                kind: items[0].kind,
                ics: cancel_ics(&items, &recipients, master, dtstamp_utc),
                recipients,
                event: items[0].event.clone(),
            });
        }
        Ok(notices)
    }
}

fn request_ics(
    saved_ics: &str,
    invitations: &[&Invitation],
    identity: &AttendeeIdentitySet,
    dtstamp_utc: DateTime<Utc>,
) -> Result<String, ItipError> {
    let saved = parse_icalendar(saved_ics)?;
    let mut source = saved.raw_ical;
    let vevent_indices = collect_vevent_indices(&source);
    let find = |recurrence_id: Option<DateTime<Utc>>| {
        let position = saved
            .events
            .iter()
            .position(|event| event.recurrence_id_utc == recurrence_id)?;
        Some((*vevent_indices.get(position)?, saved.events.get(position)?))
    };

    let mut tzids: BTreeSet<String> = BTreeSet::new();
    let mut vevents = Vec::with_capacity(invitations.len());
    for invitation in invitations {
        let event = &invitation.event;
        let index = match (find(event.recurrence_id_utc), event.recurrence_id_utc) {
            (Some((index, _)), _) => index,
            (None, Some(recurrence_id)) if let Some((master_index, master)) = find(None) => {
                clone_master_as_detached_exception(&mut source, master_index, master, recurrence_id)
            }
            _ => return Err(ItipError::EventNotFound(event.ical_uid.clone())),
        };
        let mut vevent = source.components[index].clone();
        // The alarms in there are the organizer's own.
        vevent.component_ids.clear();
        let saved_sequence = find(event.recurrence_id_utc)
            .or_else(|| find(None))
            .map_or(0, |(_, saved)| saved.sequence);
        set_or_insert_sequence(&mut vevent, i64::from(saved_sequence.max(event.sequence)));
        set_or_insert_dtstamp(&mut vevent, dtstamp_utc);
        for entry in &mut vevent.entries {
            prepare_for_guests(entry, invitation.asks_again, identity);
            record_entry_tzid(entry, &mut tzids);
        }
        vevents.push(vevent);
    }

    let mut ical = scheduling_calendar(ICalendarMethod::Request, DEFAULT_ITIP_PRODID);
    copy_referenced_vtimezones(&source, &tzids, &mut ical);
    for vevent in vevents {
        attach_vevent(&mut ical, vevent);
    }
    add_missing_vtimezones(&mut ical);
    Ok(serialize_icalendar(&ical))
}

fn prepare_for_guests(
    entry: &mut ICalendarEntry,
    asks_again: bool,
    identity: &AttendeeIdentitySet,
) {
    if !matches!(
        entry.name,
        ICalendarProperty::Attendee | ICalendarProperty::Organizer
    ) {
        return;
    }
    // RFC 6638 section 7: these are between the organizer and their own server.
    entry.params.retain(|param| {
        !matches!(
            param.name,
            ICalendarParameterName::ScheduleAgent
                | ICalendarParameterName::ScheduleForceSend
                | ICalendarParameterName::ScheduleStatus
        )
    });
    let is_guest = entry.name == ICalendarProperty::Attendee
        && extract_raw_uri(entry).is_some_and(|uri| !identity.matches_address(&uri));
    if is_guest && asks_again {
        set_or_replace_partstat_param(entry, ICalendarParticipationStatus::NeedsAction);
        entry
            .params
            .retain(|param| param.name != ICalendarParameterName::Rsvp);
        entry.params.push(ICalendarParameter::rsvp(true));
    }
}

fn cancel_ics(
    cancellations: &[&Cancellation],
    recipients: &[EmailAddress],
    master: Option<&CalendarEvent>,
    dtstamp_utc: DateTime<Utc>,
) -> String {
    let mut ical = scheduling_calendar(ICalendarMethod::Cancel, DEFAULT_ITIP_PRODID);
    for cancellation in cancellations {
        let mut event = cancellation.event.clone();
        event.status = EventStatus::Cancelled;
        event.description.clear();
        event.rrule = None;
        event.rdates_utc.clear();
        event.exdates_utc.clear();
        let attendees = recipients
            .iter()
            .map(|recipient| EventAttendee {
                event_id: event.id,
                email: recipient.email.clone(),
                display_name: recipient.name.clone(),
                is_organizer: false,
                is_self: false,
                partstat: RsvpStatus::NeedsAction,
                rsvp_requested: false,
                attendee_dtstamp_utc: None,
                comment: None,
            })
            .collect();
        let member = CalendarSeriesMember { event, attendees };
        let series = master.unwrap_or(&member.event);
        let index = attach_vevent(
            &mut ical,
            ICalendarComponent::new(ICalendarComponentType::VEvent),
        );
        VeventPatch {
            prior: None,
            pending: &member,
            current: None,
            series_is_all_day: series.is_all_day,
            series_timezone: &series.timezone_iana,
            dtstamp_utc,
        }
        .apply(&mut ical.components[index]);
        // RFC 5546 section 3.2.5: STATUS only says that the event is off for everyone.
        if cancellation.kind == GuestNoticeKind::Removal {
            ical.components[index]
                .entries
                .retain(|entry| entry.name != ICalendarProperty::Status);
        }
    }
    add_missing_vtimezones(&mut ical);
    serialize_icalendar(&ical)
}

/// Wraps a notice as RFC 6047 mail. The text tells guests without a calendar app what happened.
pub fn build_guest_notice_email(
    notice: &GuestNotice,
    from: &EmailAddress,
    message_id: String,
    date: DateTime<Utc>,
) -> Result<BuiltImipEmail, ItipError> {
    let event = &notice.event;
    let title = Some(event.summary.trim())
        .filter(|summary| !summary.is_empty())
        .unwrap_or("Untitled event");
    let organizer = from.display_label();
    let (label, sentence) = match notice.kind {
        GuestNoticeKind::Invitation => (
            "Invitation",
            format!("{organizer} invites you to \"{title}\"."),
        ),
        GuestNoticeKind::Update => (
            "Updated invitation",
            format!("{organizer} updated \"{title}\"."),
        ),
        GuestNoticeKind::Cancellation => {
            ("Cancelled", format!("{organizer} cancelled \"{title}\"."))
        }
        GuestNoticeKind::Removal => (
            "Cancelled",
            format!("{organizer} took you off the guest list of \"{title}\"."),
        ),
    };

    let mut text_plain = format!("{sentence}\n\nWhen: {}", describe_time(event));
    if let Some(location) = event.location.as_deref().map(str::trim)
        && !location.is_empty()
    {
        text_plain.push_str("\nWhere: ");
        text_plain.push_str(location);
    }
    let description = event.description.trim();
    if notice.kind.method() == ItipMethod::Request && !description.is_empty() {
        text_plain.push_str("\n\n");
        text_plain.push_str(description);
    }

    ImipEmail {
        method: notice.kind.method(),
        ics: notice.ics.clone(),
        from: from.clone(),
        to: notice.recipients.clone(),
        subject: format!("{label}: {title}"),
        text_plain,
        in_reply_to: None,
        references: Vec::new(),
        message_id: Some(message_id),
        date,
    }
    .build()
}

fn describe_time(event: &CalendarEvent) -> String {
    const DATE: &str = "%A, %-d %B %Y";
    let mut text = if event.is_all_day {
        let first = event.start_utc.date_naive();
        let last = (event.end_utc - Duration::days(1)).date_naive().max(first);
        if first == last {
            first.format(DATE).to_string()
        } else {
            format!("{} to {}", first.format(DATE), last.format(DATE))
        }
    } else {
        let tz = resolve_timezone(&event.timezone_iana).unwrap_or(Tz::UTC);
        let (start, end) = (
            event.start_utc.with_timezone(&tz),
            event.end_utc.with_timezone(&tz),
        );
        let end_format = if start.date_naive() == end.date_naive() {
            "%H:%M".to_string()
        } else {
            format!("{DATE}, %H:%M")
        };
        format!(
            "{} to {} ({})",
            start.format(&format!("{DATE}, %H:%M")),
            end.format(&end_format),
            tz.name()
        )
    };
    if is_recurring(event) {
        text.push_str(", repeats");
    }
    text
}
