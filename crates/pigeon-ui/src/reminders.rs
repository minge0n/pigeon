use std::collections::HashMap;

use chrono::{DateTime, Duration, NaiveDate, Utc};
use pigeon_core::ical::{AlarmTrigger, Tz, clamp_calendar_range, local_day_bounds};
use pigeon_core::model::{EventId, RsvpStatus};

use crate::bridge::CalendarEventCardVm;
use crate::local_time::local_time;

/// How far ahead events are read. An alarm that is set earlier goes off once its event is this
/// close.
pub(crate) const REMINDER_HORIZON: Duration = Duration::days(31);
/// Alarms can also be set after the start or the end of an event.
pub(crate) const REMINDER_LOOKBACK: Duration = Duration::days(1);
/// How long after its time a reminder still says something new about a running event.
const LATE_AFTER_START: Duration = Duration::minutes(5);
/// How old the alarm of an event can be that was only just added, such as an invitation.
const LATE_WHEN_ADDED: Duration = Duration::hours(1);

/// An occurrence on a visible calendar, with the alarms that its event brings.
#[derive(Debug, Clone)]
pub struct OccurrenceAlarms {
    pub event: CalendarEventCardVm,
    pub alarms: Vec<AlarmTrigger>,
}

#[derive(Debug, Clone)]
pub struct Reminder {
    pub at: DateTime<Utc>,
    /// When the event starts for the user. All-day events start at their local midnight.
    pub start: DateTime<Utc>,
    pub end: DateTime<Utc>,
    pub event: CalendarEventCardVm,
}

/// One alarm of one occurrence. An event that moves gets new alarms.
type ReminderKey = (EventId, DateTime<Utc>);

#[derive(Debug, Clone, Copy)]
struct Tracked {
    is_done: bool,
    /// Whether its time had passed too long ago when the event was found.
    is_stale: bool,
}

/// Knows when each event reminds, and announces every reminder once.
#[derive(Debug, Default)]
pub struct ReminderSchedule {
    upcoming: Vec<Reminder>,
    tracked: HashMap<ReminderKey, Tracked>,
    /// The latest reminder that an earlier run of the app announced.
    announced_until: Option<DateTime<Utc>>,
    has_planned: bool,
}

fn local_bounds(event: &CalendarEventCardVm, tz: Tz) -> (DateTime<Utc>, DateTime<Utc>) {
    let (start, end) = clamp_calendar_range(event.start_utc, event.end_utc);
    if !event.is_all_day {
        return (start, end);
    }
    let midnight = |date: NaiveDate| local_day_bounds(date, tz).0;
    (midnight(start.date_naive()), midnight(end.date_naive()))
}

impl ReminderSchedule {
    pub fn resuming_after(announced_until: Option<DateTime<Utc>>) -> Self {
        Self {
            announced_until,
            ..Self::default()
        }
    }

    /// Replaces the plan. An event without alarms of its own reminds `default_lead` before it
    /// starts, or not at all. All-day events only remind when they say so.
    pub fn plan(
        &mut self,
        occurrences: Vec<OccurrenceAlarms>,
        default_lead: Option<Duration>,
        tz: Tz,
        now: DateTime<Utc>,
    ) {
        self.upcoming.clear();
        for OccurrenceAlarms { event, alarms } in occurrences {
            if event.self_rsvp == Some(RsvpStatus::Declined) {
                continue;
            }
            let (start, end) = local_bounds(&event, tz);
            let default_alarm = default_lead
                .filter(|_| alarms.is_empty() && !event.is_all_day)
                .map(|lead| AlarmTrigger::FromStart(-lead));
            for trigger in alarms.into_iter().chain(default_alarm) {
                let at = trigger.fires_at(start, end);
                // A fixed time belongs to the occurrence that comes after it, not to all of them.
                let is_for_other_occurrence =
                    matches!(trigger, AlarmTrigger::At(_)) && event.is_recurring && at < now;
                if is_for_other_occurrence {
                    continue;
                }
                self.upcoming.push(Reminder {
                    at,
                    start,
                    end,
                    event: event.clone(),
                });
            }
        }
        self.upcoming
            .sort_by_key(|reminder| (reminder.at, reminder.start));

        let is_first_plan = !std::mem::replace(&mut self.has_planned, true);
        self.tracked
            .retain(|(_, at), _| *at > now - REMINDER_HORIZON);
        let last_run = self.announced_until.filter(|_| is_first_plan);
        for reminder in &self.upcoming {
            let was_announced = last_run.is_some_and(|announced| reminder.at <= announced);
            let was_missed = last_run.is_some_and(|announced| reminder.at > announced);
            self.tracked
                .entry((reminder.event.event_id, reminder.at))
                .or_insert(Tracked {
                    is_done: was_announced,
                    is_stale: now - reminder.at > LATE_WHEN_ADDED && !was_missed,
                });
        }
    }

    /// The time of the next reminder that has not been announced.
    pub fn next_at(&self) -> Option<DateTime<Utc>> {
        self.upcoming
            .iter()
            .find(|reminder| !self.is_done(reminder))
            .map(|reminder| reminder.at)
    }

    /// The reminders whose time has come. An occurrence that is due more than once, for example
    /// after the Mac slept, is announced once.
    pub fn take_due(&mut self, now: DateTime<Utc>) -> Vec<Reminder> {
        let mut due: Vec<Reminder> = Vec::new();
        for reminder in &self.upcoming {
            if reminder.at > now {
                break;
            }
            let Some(tracked) = self
                .tracked
                .get_mut(&(reminder.event.event_id, reminder.at))
                .filter(|tracked| !tracked.is_done)
            else {
                continue;
            };
            tracked.is_done = true;

            let is_news = reminder.start > now || now - reminder.at <= LATE_AFTER_START;
            if !is_news || tracked.is_stale {
                continue;
            }
            let same_occurrence = due.iter_mut().find(|other| {
                other.event.event_id == reminder.event.event_id && other.start == reminder.start
            });
            match same_occurrence {
                Some(earlier) => *earlier = reminder.clone(),
                None => due.push(reminder.clone()),
            }
        }
        due
    }

    fn is_done(&self, reminder: &Reminder) -> bool {
        self.tracked
            .get(&(reminder.event.event_id, reminder.at))
            .is_some_and(|tracked| tracked.is_done)
    }
}

/// Says when the event of a reminder takes place, such as `Starts in 45m · 14:00 KST`.
pub(crate) fn reminder_summary(reminder: &Reminder, now: DateTime<Utc>, tz: Tz) -> String {
    let start = local_time(reminder.start, tz);
    if reminder.event.is_all_day {
        let days = (start.date_naive() - now.with_timezone(&tz).date_naive()).num_days();
        return match days {
            0 => "Today, all day".to_string(),
            1 => "Tomorrow, all day".to_string(),
            _ => format!("{}, all day", start.format("%a, %b %-d")),
        };
    }
    let clock = start.format("%H:%M %Z");
    let minutes = ((reminder.start - now).num_seconds() + 59).div_euclid(60);
    if minutes <= 0 {
        let end = local_time(reminder.end, tz).format("%H:%M %Z");
        return if now >= reminder.end {
            format!("Ended · {end}")
        } else if now - reminder.start <= LATE_AFTER_START {
            format!("Starting now · {clock}")
        } else {
            format!("Ends at {end}")
        };
    }
    let (hours, rest) = (minutes / 60, minutes % 60);
    match (hours, rest) {
        (0, _) => format!("Starts in {minutes}m · {clock}"),
        (1..=23, 0) => format!("Starts in {hours}h · {clock}"),
        (1..=23, _) => format!("Starts in {hours}h {rest}m · {clock}"),
        _ => format!("{} · {clock}", start.format("%a, %b %-d")),
    }
}

#[cfg(test)]
mod tests {
    use chrono::TimeZone;
    use pigeon_core::model::{AccountId, CalendarId};

    use super::*;

    const LEAD: Option<Duration> = Some(Duration::minutes(10));

    fn noon() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 4, 1, 12, 0, 0).unwrap()
    }

    fn event(start_utc: DateTime<Utc>, alarms: &[AlarmTrigger]) -> OccurrenceAlarms {
        OccurrenceAlarms {
            event: CalendarEventCardVm {
                event_id: EventId::new_v7(),
                calendar_id: CalendarId::new_v7(),
                account_id: AccountId::new_v7(),
                ical_uid: "review@acme.dev".to_string(),
                recurrence_id_utc: None,
                remote_id_or_href: String::new(),
                remote_etag: None,
                summary: "Review".to_string(),
                description: String::new(),
                location: None,
                conference_url: None,
                start_utc,
                end_utc: start_utc + Duration::hours(1),
                is_all_day: false,
                calendar_color_hex: 0,
                calendar_name: "Work".to_string(),
                is_writable: true,
                is_recurring: false,
                rrule_text: None,
                sequence: 0,
                organizer: None,
                self_rsvp: None,
                attendees: Vec::new(),
            },
            alarms: alarms.to_vec(),
        }
    }

    fn before(minutes: i64) -> AlarmTrigger {
        AlarmTrigger::FromStart(-Duration::minutes(minutes))
    }

    /// Every minute at which something is announced between noon and `hours` later.
    fn announced_minutes(schedule: &mut ReminderSchedule, hours: i64) -> Vec<i64> {
        (0..=hours * 60)
            .filter(|minute| {
                let now = noon() + Duration::minutes(*minute);
                !schedule.take_due(now).is_empty()
            })
            .collect()
    }

    #[test]
    fn an_event_reminds_at_its_own_alarms_and_not_at_the_default() {
        let mut schedule = ReminderSchedule::default();
        let start = noon() + Duration::hours(2);
        let occurrence = event(start, &[before(45), before(5)]);
        schedule.plan(vec![occurrence.clone()], LEAD, Tz::UTC, noon());
        assert_eq!(schedule.next_at(), Some(start - Duration::minutes(45)));
        assert_eq!(announced_minutes(&mut schedule, 3), [75, 115]);

        schedule.plan(vec![occurrence], LEAD, Tz::UTC, noon());
        assert!(
            announced_minutes(&mut schedule, 3).is_empty(),
            "a new plan does not repeat reminders"
        );
    }

    #[test]
    fn an_event_without_alarms_follows_every_choice_of_the_default() {
        for (lead, expected) in [
            (None, vec![]),
            (Some(0), vec![120]),
            (Some(5), vec![115]),
            (Some(60), vec![60]),
        ] {
            let mut schedule = ReminderSchedule::default();
            let occurrence = event(noon() + Duration::hours(2), &[]);
            schedule.plan(
                vec![occurrence],
                lead.map(Duration::minutes),
                Tz::UTC,
                noon(),
            );
            assert_eq!(
                announced_minutes(&mut schedule, 3),
                expected,
                "lead {lead:?}"
            );
        }
    }

    #[test]
    fn declined_events_stay_quiet_and_all_day_events_need_an_alarm() {
        let mut declined = event(noon() + Duration::hours(1), &[before(5)]);
        declined.event.self_rsvp = Some(RsvpStatus::Declined);
        let mut holiday = event(Utc.with_ymd_and_hms(2026, 4, 2, 0, 0, 0).unwrap(), &[]);
        holiday.event.is_all_day = true;
        let mut trip = holiday.clone();
        trip.event.event_id = EventId::new_v7();
        // 18:00 in Seoul on the day before.
        trip.alarms = vec![before(6 * 60)];

        let mut schedule = ReminderSchedule::default();
        let seoul = Tz::Asia__Seoul;
        let occurrences = vec![declined, holiday, trip.clone()];
        let morning = noon() - Duration::hours(12);
        schedule.plan(occurrences, LEAD, seoul, morning);

        let six_pm = Utc.with_ymd_and_hms(2026, 4, 1, 9, 0, 0).unwrap();
        assert_eq!(schedule.next_at(), Some(six_pm));
        let due = schedule.take_due(six_pm);
        assert_eq!(due.len(), 1);
        assert_eq!(due[0].event.event_id, trip.event.event_id);
        assert_eq!(
            reminder_summary(&due[0], six_pm, seoul),
            "Tomorrow, all day"
        );
        assert_eq!(schedule.next_at(), None);
    }

    #[test]
    fn reminders_missed_while_asleep_are_announced_once_if_the_event_is_still_ahead() {
        let mut schedule = ReminderSchedule::default();
        let ahead = event(noon() + Duration::hours(5), &[before(240), before(120)]);
        let over = event(noon() + Duration::hours(1), &[]);
        schedule.plan(vec![ahead.clone(), over], LEAD, Tz::UTC, noon());

        let woke_at = noon() + Duration::hours(4);
        let due = schedule.take_due(woke_at);
        assert_eq!(due.len(), 1, "one banner for two missed alarms");
        assert_eq!(due[0].event.event_id, ahead.event.event_id);
        assert_eq!(
            reminder_summary(&due[0], woke_at, Tz::UTC),
            "Starts in 1h · 17:00 UTC"
        );
    }

    #[test]
    fn a_restart_announces_what_was_missed_and_repeats_nothing() {
        let week_ahead = || event(noon() + Duration::days(3), &[before(7 * 24 * 60)]);
        let alarm_at = week_ahead().event.start_utc - Duration::days(7);

        let mut missed = ReminderSchedule::resuming_after(Some(alarm_at - Duration::hours(1)));
        missed.plan(vec![week_ahead()], LEAD, Tz::UTC, noon());
        assert_eq!(missed.take_due(noon()).len(), 1);

        let mut repeated = ReminderSchedule::resuming_after(Some(alarm_at));
        repeated.plan(vec![week_ahead()], LEAD, Tz::UTC, noon());
        assert!(repeated.take_due(noon()).is_empty());

        let mut first_sync = ReminderSchedule::default();
        first_sync.plan(vec![week_ahead()], LEAD, Tz::UTC, noon());
        assert!(
            first_sync.take_due(noon()).is_empty(),
            "a new account does not announce old alarms"
        );
    }

    #[test]
    fn an_invitation_that_arrives_late_still_reminds() {
        let mut schedule = ReminderSchedule::resuming_after(Some(noon()));
        schedule.plan(Vec::new(), LEAD, Tz::UTC, noon());
        let soon = event(noon() + Duration::minutes(4), &[]);
        schedule.plan(vec![soon], LEAD, Tz::UTC, noon());
        assert_eq!(schedule.take_due(noon()).len(), 1);
    }

    #[test]
    fn a_fixed_time_alarm_of_a_repeating_event_goes_off_once() {
        let at = noon() + Duration::minutes(30);
        let mut first = event(noon() + Duration::hours(1), &[AlarmTrigger::At(at)]);
        first.event.is_recurring = true;
        let mut second = first.clone();
        second.event.start_utc += Duration::days(1);
        let occurrences = || vec![first.clone(), second.clone()];

        let mut schedule = ReminderSchedule::default();
        schedule.plan(occurrences(), LEAD, Tz::UTC, noon());
        assert_eq!(announced_minutes(&mut schedule, 2), [30]);
        let next_day = noon() + Duration::days(1);
        schedule.plan(occurrences(), LEAD, Tz::UTC, next_day);
        assert!(schedule.take_due(next_day).is_empty());
    }
}
