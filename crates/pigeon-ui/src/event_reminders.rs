use std::collections::BTreeMap;

use chrono::Duration;
use pigeon_core::ical::AlarmTrigger;
use serde::{Deserialize, Serialize};

use crate::reminders::OccurrenceAlarms;

/// When the user wants to hear about one event. It is kept on this Mac, because calendar files
/// are written without alarms.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ReminderChoice {
    /// The alarms that the event brings, or else the default reminder.
    #[default]
    Default,
    Never,
    MinutesBefore(u16),
}

impl ReminderChoice {
    pub const ALL: [Self; 12] = [
        Self::Default,
        Self::Never,
        Self::MinutesBefore(0),
        Self::MinutesBefore(5),
        Self::MinutesBefore(10),
        Self::MinutesBefore(15),
        Self::MinutesBefore(30),
        Self::MinutesBefore(60),
        Self::MinutesBefore(2 * 60),
        Self::MinutesBefore(24 * 60),
        Self::MinutesBefore(2 * 24 * 60),
        Self::MinutesBefore(7 * 24 * 60),
    ];

    /// `default` says what happens without a choice.
    pub(crate) fn label(self, default: &str) -> String {
        match self {
            Self::Default => format!("Default ({default})"),
            Self::Never => "None".to_string(),
            Self::MinutesBefore(minutes) => describe_lead(i64::from(minutes)),
        }
    }
}

/// "10 minutes before", with the largest unit that fits.
pub(crate) fn describe_lead(minutes: i64) -> String {
    if minutes == 0 {
        return "At time of event".to_string();
    }
    let (count, unit) = match minutes {
        _ if minutes % (7 * 24 * 60) == 0 => (minutes / (7 * 24 * 60), "week"),
        _ if minutes % (24 * 60) == 0 => (minutes / (24 * 60), "day"),
        _ if minutes % 60 == 0 => (minutes / 60, "hour"),
        _ => (minutes, "minute"),
    };
    let plural = if count == 1 { "" } else { "s" };
    format!("{count} {unit}{plural} before")
}

/// The choices the user made, by the UID of the event. `None` means no reminder.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(transparent)]
pub struct EventReminders(BTreeMap<String, Option<u16>>);

impl EventReminders {
    pub fn choice(&self, ical_uid: &str) -> ReminderChoice {
        match self.0.get(ical_uid) {
            None => ReminderChoice::Default,
            Some(None) => ReminderChoice::Never,
            Some(Some(minutes)) => ReminderChoice::MinutesBefore(*minutes),
        }
    }

    pub fn choose(&mut self, ical_uid: &str, choice: ReminderChoice) {
        let minutes = match choice {
            ReminderChoice::Default => {
                self.0.remove(ical_uid);
                return;
            }
            ReminderChoice::Never => None,
            ReminderChoice::MinutesBefore(minutes) => Some(minutes),
        };
        self.0.insert(ical_uid.to_string(), minutes);
    }

    /// Replaces the alarms of the events that have a choice.
    pub(crate) fn apply(&self, occurrences: Vec<OccurrenceAlarms>) -> Vec<OccurrenceAlarms> {
        occurrences
            .into_iter()
            .filter_map(|mut occurrence| {
                match self.choice(&occurrence.event.ical_uid) {
                    ReminderChoice::Default => {}
                    ReminderChoice::Never => return None,
                    ReminderChoice::MinutesBefore(minutes) => {
                        let lead = Duration::minutes(i64::from(minutes));
                        occurrence.alarms = vec![AlarmTrigger::FromStart(-lead)];
                    }
                }
                Some(occurrence)
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn leads_read_in_the_largest_unit_that_fits() {
        let labels: Vec<String> = ReminderChoice::ALL[2..]
            .iter()
            .map(|choice| choice.label(""))
            .collect();
        assert_eq!(
            labels,
            [
                "At time of event",
                "5 minutes before",
                "10 minutes before",
                "15 minutes before",
                "30 minutes before",
                "1 hour before",
                "2 hours before",
                "1 day before",
                "2 days before",
                "1 week before"
            ]
        );
    }
}
