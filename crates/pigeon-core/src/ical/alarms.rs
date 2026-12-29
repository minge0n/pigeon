use calcard_next::icalendar::{
    ICalendar, ICalendarAction, ICalendarComponent, ICalendarComponentType, ICalendarParameterName,
    ICalendarParameterValue, ICalendarProperty, ICalendarRelated, ICalendarValue,
};
use chrono::{DateTime, Duration, Utc};
use chrono_tz::Tz;

use super::{
    IcalError, build_vtimezone_map, duration_to_chrono, is_safe_calendar_timestamp, parse_vevent,
    partial_to_utc,
};

/// When an alarm of an event goes off. A negative offset is before the start or the end.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AlarmTrigger {
    FromStart(Duration),
    FromEnd(Duration),
    At(DateTime<Utc>),
}

const MAX_ALARM_OFFSET_DAYS: i64 = 366 * 10;

impl AlarmTrigger {
    pub fn checked_fires_at(
        self,
        start: DateTime<Utc>,
        end: DateTime<Utc>,
    ) -> Option<DateTime<Utc>> {
        match self {
            Self::FromStart(offset) => start.checked_add_signed(offset),
            Self::FromEnd(offset) => end.checked_add_signed(offset),
            Self::At(at) => Some(at),
        }
    }

    pub fn fires_at(self, start: DateTime<Utc>, end: DateTime<Utc>) -> DateTime<Utc> {
        self.checked_fires_at(start, end)
            .unwrap_or_else(|| match self {
                Self::FromStart(offset) | Self::FromEnd(offset) if offset < Duration::zero() => {
                    DateTime::<Utc>::MIN_UTC
                }
                Self::FromStart(_) | Self::FromEnd(_) => DateTime::<Utc>::MAX_UTC,
                Self::At(at) => at,
            })
    }
}

/// The alarms of one `VEVENT`: a whole series, or the single occurrence that replaces another.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EventAlarms {
    pub uid: String,
    pub recurrence_id_utc: Option<DateTime<Utc>>,
    pub triggers: Vec<AlarmTrigger>,
}

/// Reads the alarms that show or play something. Alarms that send an email are the server's job.
pub fn read_event_alarms(raw_ics: &str) -> Result<Vec<EventAlarms>, IcalError> {
    let ical = ICalendar::parse(raw_ics)
        .map_err(|entry| IcalError::ParseFailed(format!("malformed iCalendar entry: {entry:?}")))?;
    let timezones = build_vtimezone_map(&ical);
    ical.components
        .iter()
        .filter(|component| component.component_type == ICalendarComponentType::VEvent)
        .map(|component| {
            let event = parse_vevent(component, &timezones)?;
            let mut triggers: Vec<AlarmTrigger> = component
                .component_ids
                .iter()
                .filter_map(|id| ical.components.get(*id as usize))
                .filter(|child| child.component_type == ICalendarComponentType::VAlarm)
                .filter(|alarm| alerts_the_user(alarm))
                .filter_map(alarm_trigger)
                .filter(|trigger| {
                    trigger
                        .checked_fires_at(event.start_utc, event.end_utc)
                        .is_some_and(is_safe_calendar_timestamp)
                })
                .collect();
            let mut seen = std::collections::HashSet::new();
            triggers.retain(|trigger| seen.insert(*trigger));
            Ok(EventAlarms {
                uid: event.uid,
                recurrence_id_utc: event.recurrence_id_utc,
                triggers,
            })
        })
        .collect()
}

fn alerts_the_user(alarm: &ICalendarComponent) -> bool {
    let action = alarm
        .property(&ICalendarProperty::Action)
        .and_then(|entry| entry.values.first());
    matches!(
        action,
        Some(ICalendarValue::Action(
            ICalendarAction::Display | ICalendarAction::Audio
        ))
    )
}

fn alarm_trigger(alarm: &ICalendarComponent) -> Option<AlarmTrigger> {
    let entry = alarm.property(&ICalendarProperty::Trigger)?;
    match entry.values.first()? {
        ICalendarValue::Duration(duration) => {
            let offset = duration_to_chrono(duration)?;
            if offset.num_days().abs() > MAX_ALARM_OFFSET_DAYS {
                return None;
            }
            let counts_from_end = matches!(
                entry.parameter(&ICalendarParameterName::Related),
                Some(ICalendarParameterValue::Related(ICalendarRelated::End))
            );
            Some(if counts_from_end {
                AlarmTrigger::FromEnd(offset)
            } else {
                AlarmTrigger::FromStart(offset)
            })
        }
        // RFC 5545 requires absolute triggers in UTC.
        ICalendarValue::PartialDateTime(at) => {
            partial_to_utc(at, Tz::UTC).ok().map(AlarmTrigger::At)
        }
        _ => None,
    }
}
