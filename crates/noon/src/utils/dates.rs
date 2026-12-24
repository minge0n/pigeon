use chrono::{DateTime, Datelike, Duration, NaiveDate, NaiveTime, Timelike, Utc};
use chrono_tz::Tz;
use serde::{Deserialize, Serialize};

pub const DAY_MINUTES: i64 = 1440;

const WEEKDAYS_KO: [&str; 7] = ["일", "월", "화", "수", "목", "금", "토"];
const WEEKDAYS_EN: [&str; 7] = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];
const MONTHS_EN: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Clock {
    pub date: String,
    pub minutes: i64,
}

pub fn parse_iso_date(value: &str) -> Option<NaiveDate> {
    if value.len() != 10 {
        return None;
    }
    NaiveDate::parse_from_str(value, "%Y-%m-%d").ok()
}

pub fn is_iso_date(value: &str) -> bool {
    parse_iso_date(value).is_some()
}

pub fn format_iso_date(date: NaiveDate) -> String {
    date.format("%Y-%m-%d").to_string()
}

pub fn to_day(date: &str) -> Option<i64> {
    let parsed = parse_iso_date(date)?;
    let epoch = NaiveDate::from_ymd_opt(1970, 1, 1)?;
    Some((parsed - epoch).num_days())
}

pub fn from_day(day: i64) -> String {
    let epoch = NaiveDate::from_ymd_opt(1970, 1, 1).expect("unix epoch is valid");
    format_iso_date(epoch + Duration::days(day))
}

pub fn add_days(date: &str, days: i64) -> Option<String> {
    Some(from_day(to_day(date)? + days))
}

pub fn diff_days(a: &str, b: &str) -> Option<i64> {
    Some(to_day(a)? - to_day(b)?)
}

pub fn weekday(date: &str) -> Option<u32> {
    Some(parse_iso_date(date)?.weekday().num_days_from_sunday())
}

pub fn is_valid_time_zone(tz: &str) -> bool {
    tz.parse::<Tz>().is_ok()
}

pub fn today_in(time_zone: &str, now: DateTime<Utc>) -> String {
    if let Ok(tz) = time_zone.parse::<Tz>() {
        format_iso_date(now.with_timezone(&tz).date_naive())
    } else {
        format_iso_date(now.date_naive())
    }
}

pub fn start_of_week(date: &str) -> Option<String> {
    let wd = i64::from(weekday(date)?);
    let offset = if wd == 0 { -6 } else { 1 - wd };
    add_days(date, offset)
}

pub fn end_of_month(date: &str) -> Option<String> {
    let parsed = parse_iso_date(date)?;
    let (next_y, next_m) = if parsed.month() == 12 {
        (parsed.year() + 1, 1)
    } else {
        (parsed.year(), parsed.month() + 1)
    };
    let first_next = NaiveDate::from_ymd_opt(next_y, next_m, 1)?;
    Some(format_iso_date(first_next - Duration::days(1)))
}

pub fn min_date<'a>(a: Option<&'a str>, b: Option<&'a str>) -> Option<&'a str> {
    match (a, b) {
        (None, b) => b,
        (a, None) => a,
        (Some(a), Some(b)) => Some(if a < b { a } else { b }),
    }
}

pub fn max_date<'a>(a: Option<&'a str>, b: Option<&'a str>) -> Option<&'a str> {
    match (a, b) {
        (None, b) => b,
        (a, None) => a,
        (Some(a), Some(b)) => Some(if a > b { a } else { b }),
    }
}

pub fn format_relative_ko(date: &str, today: &str) -> String {
    let (Some(d), Some(t)) = (parse_iso_date(date), parse_iso_date(today)) else {
        return date.to_string();
    };
    let diff = (d - t).num_days();
    if diff == 0 {
        return "오늘".to_string();
    }
    if diff == 1 {
        return "내일".to_string();
    }
    if diff == 2 {
        return "모레".to_string();
    }
    if diff == -1 {
        return "어제".to_string();
    }
    let wd = WEEKDAYS_KO[d.weekday().num_days_from_sunday() as usize];
    if diff > 2 && diff < 7 {
        return format!("{wd}요일");
    }
    if d.year() == t.year() {
        format!("{}월 {}일 ({wd})", d.month(), d.day())
    } else {
        format!("{}년 {}월 {}일 ({wd})", d.year(), d.month(), d.day())
    }
}

pub fn format_relative_en(date: &str, today: &str) -> String {
    let (Some(d), Some(t)) = (parse_iso_date(date), parse_iso_date(today)) else {
        return date.to_string();
    };
    let diff = (d - t).num_days();
    if diff == 0 {
        return "Today".to_string();
    }
    if diff == 1 {
        return "Tomorrow".to_string();
    }
    if diff == -1 {
        return "Yesterday".to_string();
    }
    if diff > 1 && diff < 7 {
        return WEEKDAYS_EN[d.weekday().num_days_from_sunday() as usize].to_string();
    }
    let mon = MONTHS_EN[(d.month() - 1) as usize];
    if d.year() == t.year() {
        format!("{mon} {}", d.day())
    } else {
        format!("{mon} {}, {}", d.day(), d.year())
    }
}

pub fn format_short_ko(date: &str) -> String {
    let Some(d) = parse_iso_date(date) else {
        return date.to_string();
    };
    let wd = WEEKDAYS_KO[d.weekday().num_days_from_sunday() as usize];
    format!("{}/{} ({wd})", d.month(), d.day())
}

pub fn format_days_ko(days: i64) -> String {
    let abs = days.abs();
    if abs >= 7 && abs % 7 == 0 {
        format!("{}주", abs / 7)
    } else {
        format!("{abs}일")
    }
}

pub fn parse_iso_time(value: &str) -> Option<NaiveTime> {
    if value.len() != 5 {
        return None;
    }
    NaiveTime::parse_from_str(value, "%H:%M").ok()
}

pub fn is_iso_time(value: &str) -> bool {
    parse_iso_time(value).is_some()
}

pub fn to_minutes(time: &str) -> Option<i64> {
    let parsed = parse_iso_time(time)?;
    Some(i64::from(parsed.hour()) * 60 + i64::from(parsed.minute()))
}

pub fn from_minutes(minutes: i64) -> String {
    let clamped = minutes.clamp(0, DAY_MINUTES - 1);
    format!("{:02}:{:02}", clamped / 60, clamped % 60)
}

pub fn now_in(time_zone: &str, now: DateTime<Utc>) -> Clock {
    if let Ok(tz) = time_zone.parse::<Tz>() {
        let local = now.with_timezone(&tz);
        Clock {
            date: format_iso_date(local.date_naive()),
            minutes: i64::from(local.hour()) * 60 + i64::from(local.minute()),
        }
    } else {
        Clock {
            date: format_iso_date(now.date_naive()),
            minutes: i64::from(now.hour()) * 60 + i64::from(now.minute()),
        }
    }
}

pub fn clock_index(date: &str, minutes: i64) -> Option<i64> {
    Some(to_day(date)? * DAY_MINUTES + minutes)
}

pub fn minutes_until(date: &str, time: &str, now: &Clock) -> Option<i64> {
    Some(clock_index(date, to_minutes(time)?)? - clock_index(&now.date, now.minutes)?)
}

pub fn is_past_due(due_date: &str, due_time: Option<&str>, now: &Clock) -> bool {
    if due_date != now.date {
        return due_date < now.date.as_str();
    }
    due_time
        .and_then(to_minutes)
        .is_some_and(|mins| mins <= now.minutes)
}

pub fn date_time_key(date: &str, time: Option<&str>, missing_is_end: bool) -> String {
    let fallback = if missing_is_end { "24:00" } else { "00:00" };
    format!("{date}T{}", time.unwrap_or(fallback))
}

pub fn span_in_order(
    start_date: Option<&str>,
    start_time: Option<&str>,
    due_date: Option<&str>,
    due_time: Option<&str>,
) -> bool {
    let (Some(sd), Some(dd)) = (start_date, due_date) else {
        return true;
    };
    if sd != dd {
        return sd < dd;
    }
    match (start_time, due_time) {
        (Some(st), Some(dt)) => st <= dt,
        _ => true,
    }
}

pub fn format_time_ko(time: &str) -> String {
    let Some(total) = to_minutes(time) else {
        return time.to_string();
    };
    let h = total / 60;
    let m = total % 60;
    let h12 = if h % 12 == 0 { 12 } else { h % 12 };
    let period = if h < 12 { "오전" } else { "오후" };
    format!("{period} {h12}:{m:02}")
}

pub fn format_time_range_ko(from: &str, to: &str) -> String {
    let a = format_time_ko(from);
    let b = format_time_ko(to);
    let a_prefix: String = a.chars().take(2).collect();
    let b_prefix: String = b.chars().take(2).collect();
    if a_prefix == b_prefix {
        let rest: String = b.chars().skip(3).collect();
        format!("{a} – {rest}")
    } else {
        format!("{a} – {b}")
    }
}

pub fn format_duration_ko(minutes: i64) -> String {
    let abs = minutes.abs();
    if abs < 60 {
        return format!("{}분", abs.max(1));
    }
    if abs < DAY_MINUTES {
        let h = abs / 60;
        let m = abs % 60;
        if m > 0 {
            return format!("{h}시간 {m}분");
        }
        return format!("{h}시간");
    }
    format!("{}일", abs / DAY_MINUTES)
}

pub fn format_duration_en(minutes: i64) -> String {
    let abs = minutes.abs();
    if abs < 60 {
        return format!("{}m", abs.max(1));
    }
    if abs < DAY_MINUTES {
        let h = abs / 60;
        let m = abs % 60;
        if m > 0 {
            return format!("{h}h {m}m");
        }
        return format!("{h}h");
    }
    format!("{}d", abs / DAY_MINUTES)
}
