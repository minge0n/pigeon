use chrono::{Datelike, NaiveDate, NaiveDateTime, Weekday};
use pigeon_core::ical::Tz;

use crate::local_time::local_time;

const DATE: &str = "%Y%m%d";
const DATE_TIME: &str = "%Y%m%dT%H%M%S";
const WORKDAYS: [Weekday; 5] = [
    Weekday::Mon,
    Weekday::Tue,
    Weekday::Wed,
    Weekday::Thu,
    Weekday::Fri,
];

/// The repeat patterns the editor offers. Any other rule is shown and kept as it is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RepeatPreset {
    Never,
    Daily,
    Weekdays,
    Weekly,
    EveryTwoWeeks,
    Monthly,
    Yearly,
}

impl RepeatPreset {
    pub const ALL: [Self; 7] = [
        Self::Never,
        Self::Daily,
        Self::Weekdays,
        Self::Weekly,
        Self::EveryTwoWeeks,
        Self::Monthly,
        Self::Yearly,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::Never => "Does not repeat",
            Self::Daily => "Daily",
            Self::Weekdays => "Weekdays, Mon–Fri",
            Self::Weekly => "Weekly",
            Self::EveryTwoWeeks => "Every 2 weeks",
            Self::Monthly => "Monthly",
            Self::Yearly => "Yearly",
        }
    }

    /// Rules without `BYDAY` or `BYMONTHDAY` take the day from the event's own start.
    pub fn rrule(self) -> Option<&'static str> {
        match self {
            Self::Never => None,
            Self::Daily => Some("FREQ=DAILY"),
            Self::Weekdays => Some("FREQ=WEEKLY;BYDAY=MO,TU,WE,TH,FR"),
            Self::Weekly => Some("FREQ=WEEKLY"),
            Self::EveryTwoWeeks => Some("FREQ=WEEKLY;INTERVAL=2"),
            Self::Monthly => Some("FREQ=MONTHLY"),
            Self::Yearly => Some("FREQ=YEARLY"),
        }
    }

    /// The preset that means the same as `rrule` for an event that starts on `start`.
    pub fn matching(rrule: Option<&str>, start: NaiveDate) -> Option<Self> {
        let Some(rrule) = rrule else {
            return Some(Self::Never);
        };
        let rule = RuleSummary::parse(rrule)?;
        if rule.has_other_parts || rule.ends.is_some() || rule.ordinal_day.is_some() {
            return None;
        }
        let repeats_on_start_day = rule.weekdays.is_empty() || rule.weekdays == [start.weekday()];
        let repeats_on_start_date = rule.weekdays.is_empty()
            && rule
                .month_day
                .is_none_or(|day| u32::try_from(day) == Ok(start.day()))
            && rule.month.is_none_or(|month| month == start.month());
        let has_dates = rule.month_day.is_some() || rule.month.is_some();
        match (rule.unit, rule.interval) {
            (RepeatUnit::Day, 1) if rule.weekdays.is_empty() && !has_dates => Some(Self::Daily),
            (RepeatUnit::Week, 1) if rule.weekdays == WORKDAYS && !has_dates => {
                Some(Self::Weekdays)
            }
            (RepeatUnit::Week, 1) if repeats_on_start_day && !has_dates => Some(Self::Weekly),
            (RepeatUnit::Week, 2) if repeats_on_start_day && !has_dates => {
                Some(Self::EveryTwoWeeks)
            }
            (RepeatUnit::Month, 1) if repeats_on_start_date && rule.month.is_none() => {
                Some(Self::Monthly)
            }
            (RepeatUnit::Year, 1) if repeats_on_start_date => Some(Self::Yearly),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RepeatUnit {
    Day,
    Week,
    Month,
    Year,
}

impl RepeatUnit {
    fn adverb(self) -> &'static str {
        match self {
            Self::Day => "daily",
            Self::Week => "weekly",
            Self::Month => "monthly",
            Self::Year => "yearly",
        }
    }

    fn plural(self) -> &'static str {
        match self {
            Self::Day => "days",
            Self::Week => "weeks",
            Self::Month => "months",
            Self::Year => "years",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum RepeatEnd {
    Until(String),
    Count(u32),
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct RuleSummary {
    unit: RepeatUnit,
    interval: u32,
    weekdays: Vec<Weekday>,
    ordinal_day: Option<(i32, Weekday)>,
    month_day: Option<i32>,
    month: Option<u32>,
    ends: Option<RepeatEnd>,
    has_other_parts: bool,
}

fn weekday_from_code(code: &str) -> Option<Weekday> {
    match code {
        "MO" => Some(Weekday::Mon),
        "TU" => Some(Weekday::Tue),
        "WE" => Some(Weekday::Wed),
        "TH" => Some(Weekday::Thu),
        "FR" => Some(Weekday::Fri),
        "SA" => Some(Weekday::Sat),
        "SU" => Some(Weekday::Sun),
        _ => None,
    }
}

impl RuleSummary {
    fn parse(rrule: &str) -> Option<Self> {
        let upper = rrule.trim().to_ascii_uppercase();
        let parts: Vec<(&str, &str)> = upper
            .trim_start_matches("RRULE:")
            .split(';')
            .filter_map(|part| part.split_once('='))
            .collect();
        let unit = match parts.iter().find(|(key, _)| *key == "FREQ")?.1 {
            "DAILY" => RepeatUnit::Day,
            "WEEKLY" => RepeatUnit::Week,
            "MONTHLY" => RepeatUnit::Month,
            "YEARLY" => RepeatUnit::Year,
            _ => return None,
        };
        let mut summary = Self {
            unit,
            interval: 1,
            weekdays: Vec::new(),
            ordinal_day: None,
            month_day: None,
            month: None,
            ends: None,
            has_other_parts: false,
        };
        for (key, value) in parts {
            let is_understood = match key {
                "FREQ" | "WKST" => true,
                "INTERVAL" => value.parse().map(|n| summary.interval = n).is_ok(),
                "COUNT" => value
                    .parse()
                    .map(|n| summary.ends = Some(RepeatEnd::Count(n)))
                    .is_ok(),
                "UNTIL" => {
                    summary.ends = Some(RepeatEnd::Until(value.to_string()));
                    true
                }
                "BYDAY" => summary.read_weekdays(value),
                "BYMONTHDAY" => value.parse().map(|n| summary.month_day = Some(n)).is_ok(),
                "BYMONTH" => value.parse().map(|n| summary.month = Some(n)).is_ok(),
                _ => false,
            };
            summary.has_other_parts |= !is_understood;
        }
        Some(summary)
    }

    fn read_weekdays(&mut self, value: &str) -> bool {
        let plain: Option<Vec<Weekday>> = value.split(',').map(weekday_from_code).collect();
        if let Some(mut weekdays) = plain {
            weekdays.sort_by_key(|day| day.num_days_from_monday());
            self.weekdays = weekdays;
            return true;
        }
        let ordinal = value
            .split_at_checked(value.len().saturating_sub(2))
            .and_then(|(ordinal, code)| Some((ordinal.parse().ok()?, weekday_from_code(code)?)));
        self.ordinal_day = ordinal;
        ordinal.is_some()
    }

    fn describe(&self, tz: Tz) -> String {
        let is_every_workday =
            self.unit != RepeatUnit::Month && self.interval == 1 && self.weekdays == WORKDAYS;
        let mut text = if is_every_workday {
            "every weekday".to_string()
        } else if self.interval > 1 {
            format!("every {} {}", self.interval, self.unit.plural())
        } else {
            self.unit.adverb().to_string()
        };
        if !self.weekdays.is_empty() && !is_every_workday {
            let days: Vec<String> = self.weekdays.iter().map(Weekday::to_string).collect();
            text.push_str(&format!(" on {}", days.join(", ")));
        }
        if let Some((ordinal, weekday)) = self.ordinal_day {
            let position = match ordinal {
                1 => "first",
                2 => "second",
                3 => "third",
                4 => "fourth",
                -1 => "last",
                _ => "fifth",
            };
            text.push_str(&format!(" on the {position} {weekday}"));
        }
        match self.month_day {
            Some(-1) => text.push_str(" on the last day"),
            Some(day) if day > 0 => text.push_str(&format!(" on day {day}")),
            _ => {}
        }
        match &self.ends {
            Some(RepeatEnd::Count(1)) => text.push_str(", once"),
            Some(RepeatEnd::Count(count)) => text.push_str(&format!(", {count} times")),
            Some(RepeatEnd::Until(until)) => {
                if let Some(date) = local_until_date(until, tz) {
                    text.push_str(&format!(" until {}", date.format("%b %-d, %Y")));
                }
            }
            None => {}
        }
        text
    }
}

fn local_until_date(until: &str, tz: Tz) -> Option<NaiveDate> {
    let digits = until.trim_end_matches('Z');
    if let Ok(date) = NaiveDate::parse_from_str(digits, DATE) {
        return Some(date);
    }
    let parsed = NaiveDateTime::parse_from_str(digits, DATE_TIME).ok()?;
    Some(if until.ends_with('Z') {
        local_time(parsed.and_utc(), tz).date_naive()
    } else {
        parsed.date()
    })
}

/// "Repeats every 2 weeks on Mon, Wed until Jan 4, 2027".
pub fn summarize_rrule(rrule: &str, tz: Tz) -> String {
    match RuleSummary::parse(rrule) {
        Some(rule) => format!("Repeats {}", rule.describe(tz)),
        None => "Repeats on a custom schedule".to_string(),
    }
}

/// The repeat rule as a menu label.
pub fn repeat_label(rrule: Option<&str>, start: NaiveDate, tz: Tz) -> String {
    if let Some(preset) = RepeatPreset::matching(rrule, start) {
        return preset.label().to_string();
    }
    let Some(rule) = rrule.and_then(RuleSummary::parse) else {
        return "Custom schedule".to_string();
    };
    let text = rule.describe(tz);
    let mut chars = text.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().chain(chars).collect(),
        None => text,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn thursday() -> NaiveDate {
        NaiveDate::from_ymd_opt(2026, 12, 24).expect("valid date")
    }

    #[test]
    fn every_preset_is_recognized_again() {
        for preset in RepeatPreset::ALL {
            assert_eq!(
                RepeatPreset::matching(preset.rrule(), thursday()),
                Some(preset)
            );
        }
    }

    #[test]
    fn rules_from_other_apps_match_a_preset_only_when_they_mean_the_same() {
        let matching = |rule| RepeatPreset::matching(Some(rule), thursday());
        assert_eq!(
            matching("RRULE:FREQ=WEEKLY;WKST=SU;INTERVAL=1;BYDAY=TH"),
            Some(RepeatPreset::Weekly)
        );
        assert_eq!(
            matching("FREQ=YEARLY;BYMONTH=12;BYMONTHDAY=24"),
            Some(RepeatPreset::Yearly)
        );
        assert_eq!(matching("FREQ=WEEKLY;BYDAY=TU"), None);
        assert_eq!(matching("FREQ=WEEKLY;COUNT=5"), None);
        assert_eq!(matching("FREQ=MONTHLY;BYDAY=4TH"), None);
        assert_eq!(matching("FREQ=MONTHLY;BYDAY=TH;BYSETPOS=-1"), None);
        assert_eq!(matching("FREQ=MONTHLY;BYMONTH=12"), None);
    }

    #[test]
    fn custom_rules_read_as_a_sentence() {
        let summary = |rule| summarize_rrule(rule, Tz::America__New_York);
        assert_eq!(
            summary("FREQ=WEEKLY;INTERVAL=2;BYDAY=WE,MO;UNTIL=20270104T045959Z"),
            "Repeats every 2 weeks on Mon, Wed until Jan 3, 2027"
        );
        assert_eq!(
            summary("FREQ=WEEKLY;BYDAY=MO,TU,WE,TH,FR"),
            "Repeats every weekday"
        );
        assert_eq!(
            summary("FREQ=MONTHLY;BYDAY=-1FR;COUNT=6"),
            "Repeats monthly on the last Fri, 6 times"
        );
        assert_eq!(summary("FREQ=HOURLY"), "Repeats on a custom schedule");
        assert_eq!(
            repeat_label(Some("FREQ=DAILY;INTERVAL=3"), thursday(), Tz::UTC),
            "Every 3 days"
        );
    }
}
