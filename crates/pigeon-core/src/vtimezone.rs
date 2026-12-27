use std::fmt::Write as _;

use chrono::{
    DateTime, Datelike, Duration, NaiveDateTime, NaiveTime, Offset, TimeZone, Utc, Weekday,
};

use crate::ical::Tz;

const RULE_CHECK_YEARS: i32 = 4;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Transition {
    at: DateTime<Utc>,
    offset_before: i32,
    offset_after: i32,
}

impl Transition {
    /// RFC 5545 gives an onset in the wall-clock time that was in force before it.
    fn onset(&self) -> NaiveDateTime {
        self.at.naive_utc() + Duration::seconds(i64::from(self.offset_before))
    }

    fn starts_daylight_time(&self) -> bool {
        self.offset_after > self.offset_before
    }
}

fn offset_seconds(tz: Tz, at: DateTime<Utc>) -> i32 {
    tz.offset_from_utc_datetime(&at.naive_utc())
        .fix()
        .local_minus_utc()
}

fn year_start(year: i32) -> Option<DateTime<Utc>> {
    Utc.with_ymd_and_hms(year, 1, 1, 0, 0, 0).single()
}

fn transitions_in(tz: Tz, year: i32) -> Vec<Transition> {
    let (Some(start), Some(end)) = (year_start(year), year_start(year + 1)) else {
        return Vec::new();
    };
    let mut transitions = Vec::new();
    let mut day = start;
    while day < end {
        let next_day = day + Duration::days(1);
        let (offset_before, offset_after) = (offset_seconds(tz, day), offset_seconds(tz, next_day));
        if offset_before != offset_after {
            let (mut before, mut after) = (day, next_day);
            while after - before > Duration::seconds(1) {
                let middle = before + (after - before) / 2;
                if offset_seconds(tz, middle) == offset_before {
                    before = middle;
                } else {
                    after = middle;
                }
            }
            transitions.push(Transition {
                at: after,
                offset_before,
                offset_after,
            });
        }
        day = next_day;
    }
    transitions
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct YearlyRule {
    month: u32,
    ordinal: i32,
    weekday: Weekday,
    time: NaiveTime,
    offset_before: i32,
    offset_after: i32,
}

impl YearlyRule {
    fn candidates(transition: &Transition) -> [Self; 2] {
        let onset = transition.onset();
        let rule = |ordinal: i32| Self {
            month: onset.month(),
            ordinal,
            weekday: onset.weekday(),
            time: onset.time(),
            offset_before: transition.offset_before,
            offset_after: transition.offset_after,
        };
        [rule(((onset.day() - 1) / 7 + 1) as i32), rule(-1)]
    }

    fn matches(&self, transition: &Transition) -> bool {
        let onset = transition.onset();
        let is_last_week = (onset.date() + Duration::days(7)).month() != onset.month();
        Self::candidates(transition)
            .iter()
            .any(|candidate| candidate == self && (self.ordinal > 0 || is_last_week))
    }
}

fn yearly_rule(tz: Tz, transition: &Transition, year: i32) -> Option<YearlyRule> {
    YearlyRule::candidates(transition).into_iter().find(|rule| {
        (year..=year + RULE_CHECK_YEARS).all(|checked| {
            transitions_in(tz, checked)
                .iter()
                .any(|other| rule.matches(other))
        })
    })
}

fn format_offset(seconds: i32) -> String {
    let sign = if seconds < 0 { '-' } else { '+' };
    let minutes = seconds.abs() / 60;
    format!("{sign}{:02}{:02}", minutes / 60, minutes % 60)
}

fn weekday_code(weekday: Weekday) -> String {
    weekday.to_string()[..2].to_ascii_uppercase()
}

fn write_observance(out: &mut String, transition: &Transition, rule: Option<YearlyRule>) {
    let kind = if transition.starts_daylight_time() {
        "DAYLIGHT"
    } else {
        "STANDARD"
    };
    let recurrence = rule.map_or_else(String::new, |rule| {
        format!(
            "RRULE:FREQ=YEARLY;BYMONTH={};BYDAY={}{}\r\n",
            rule.month,
            rule.ordinal,
            weekday_code(rule.weekday)
        )
    });
    let _ = write!(
        out,
        "BEGIN:{kind}\r\nDTSTART:{}\r\n{recurrence}TZOFFSETFROM:{}\r\nTZOFFSETTO:{}\r\nEND:{kind}\r\n",
        transition.onset().format("%Y%m%dT%H%M%S"),
        format_offset(transition.offset_before),
        format_offset(transition.offset_after),
    );
}

/// A calendar that holds only the `VTIMEZONE` for `tz`, valid from the year before `from_year`.
/// RFC 5545 requires one for every `TZID` a resource uses.
pub(crate) fn vtimezone_calendar(tz: Tz, tzid: &str, from_year: i32) -> String {
    let first_year = from_year - 1;
    let mut out = format!("BEGIN:VCALENDAR\r\nVERSION:2.0\r\nBEGIN:VTIMEZONE\r\nTZID:{tzid}\r\n");

    let first_transitions = transitions_in(tz, first_year);
    let rules: Vec<Option<YearlyRule>> = first_transitions
        .iter()
        .map(|transition| yearly_rule(tz, transition, first_year))
        .collect();
    let repeats_yearly = !rules.is_empty() && rules.iter().all(Option::is_some);

    if repeats_yearly {
        for (transition, rule) in first_transitions.iter().zip(rules) {
            write_observance(&mut out, transition, rule);
        }
    } else {
        let start = year_start(first_year).unwrap_or(DateTime::UNIX_EPOCH);
        let offset = offset_seconds(tz, start);
        let base = Transition {
            at: start,
            offset_before: offset,
            offset_after: offset,
        };
        write_observance(&mut out, &base, None);
        for transition in (first_year..=from_year + 2 * RULE_CHECK_YEARS)
            .flat_map(|year| transitions_in(tz, year))
        {
            write_observance(&mut out, &transition, None);
        }
    }
    out.push_str("END:VTIMEZONE\r\nEND:VCALENDAR\r\n");
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn daylight_saving_zones_get_yearly_rules() {
        let new_york = vtimezone_calendar(Tz::America__New_York, "America/New_York", 2026);
        assert!(new_york.contains(
            "BEGIN:DAYLIGHT\r\nDTSTART:20250309T020000\r\nRRULE:FREQ=YEARLY;BYMONTH=3;BYDAY=2SU\r\nTZOFFSETFROM:-0500\r\nTZOFFSETTO:-0400\r\n"
        ));
        assert!(new_york.contains("RRULE:FREQ=YEARLY;BYMONTH=11;BYDAY=1SU"));

        let berlin = vtimezone_calendar(Tz::Europe__Berlin, "Europe/Berlin", 2026);
        assert!(berlin.contains("RRULE:FREQ=YEARLY;BYMONTH=3;BYDAY=-1SU"));
        assert!(berlin.contains("RRULE:FREQ=YEARLY;BYMONTH=10;BYDAY=-1SU"));
    }

    #[test]
    fn zones_without_daylight_saving_get_one_fixed_offset() {
        let seoul = vtimezone_calendar(Tz::Asia__Seoul, "Asia/Seoul", 2026);
        assert_eq!(seoul.matches("BEGIN:STANDARD").count(), 1);
        assert!(!seoul.contains("DAYLIGHT"));
        assert!(seoul.contains("TZOFFSETFROM:+0900\r\nTZOFFSETTO:+0900"));
    }
}
