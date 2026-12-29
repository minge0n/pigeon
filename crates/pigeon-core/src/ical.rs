mod alarms;

use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet, BinaryHeap, HashMap, HashSet};
use std::path::PathBuf;
use std::str::FromStr;

use calcard_next::common::PartialDateTime;
use calcard_next::icalendar::{
    ICalendar, ICalendarComponent, ICalendarComponentType, ICalendarDuration, ICalendarEntry,
    ICalendarMethod, ICalendarParameterName, ICalendarParameterValue, ICalendarPeriod,
    ICalendarProperty, ICalendarStatus, ICalendarValue, ICalendarValueType,
};
use chrono::{DateTime, Duration, FixedOffset, NaiveDate, NaiveDateTime, NaiveTime, TimeZone, Utc};
pub use chrono_tz::Tz;
use rrule::{RRule, RRuleSet, Unvalidated};
use thiserror::Error;
use url::Url;

use crate::model::{
    AccountId, CalendarEvent, CalendarId, CalendarOccurrence, EmailAddress, EventId, EventStatus,
    InviteLink, ItipMethod, MessageId, RsvpStatus, ThreadId, normalize_text_nfc,
};

pub use alarms::{AlarmTrigger, EventAlarms, read_event_alarms};

pub(crate) const MAX_OCCURRENCES_PER_SERIES: u16 = 4096;
pub(crate) const MAX_RRULE_OCCURRENCES: usize = 4_000;
pub(crate) const MAX_RRULE_SCAN_ITERATIONS: usize = 100_000;

/// Safe calendar date/timestamp bounds leaving >= 24h margin inside RFC 5545 4-digit years
/// (`0001..=9999`) so converting any stored or parsed UTC timestamp to any `±24h` timezone
/// never overflows `chrono::DateTime<Tz>` / `NaiveDate`.
pub const MIN_SAFE_CALENDAR_DATE: NaiveDate = match NaiveDate::from_ymd_opt(1, 1, 2) {
    Some(date) => date,
    None => unreachable!(),
};
pub const MAX_SAFE_CALENDAR_DATE: NaiveDate = match NaiveDate::from_ymd_opt(9999, 12, 30) {
    Some(date) => date,
    None => unreachable!(),
};
pub const MIN_SAFE_CALENDAR_UTC: DateTime<Utc> = match MIN_SAFE_CALENDAR_DATE.and_hms_opt(0, 0, 0) {
    Some(naive) => naive.and_utc(),
    None => unreachable!(),
};
pub const MAX_SAFE_CALENDAR_UTC: DateTime<Utc> =
    match MAX_SAFE_CALENDAR_DATE.and_hms_opt(23, 59, 59) {
        Some(naive) => naive.and_utc(),
        None => unreachable!(),
    };

pub fn is_safe_calendar_timestamp(dt: DateTime<Utc>) -> bool {
    (MIN_SAFE_CALENDAR_UTC..=MAX_SAFE_CALENDAR_UTC).contains(&dt)
}

pub fn is_safe_calendar_date(date: NaiveDate) -> bool {
    (MIN_SAFE_CALENDAR_DATE..=MAX_SAFE_CALENDAR_DATE).contains(&date)
}

pub fn clamp_calendar_timestamp(dt: DateTime<Utc>) -> DateTime<Utc> {
    dt.clamp(MIN_SAFE_CALENDAR_UTC, MAX_SAFE_CALENDAR_UTC)
}

pub fn clamp_calendar_ms(ms: i64) -> DateTime<Utc> {
    let min_ms = MIN_SAFE_CALENDAR_UTC.timestamp_millis();
    let max_ms = MAX_SAFE_CALENDAR_UTC.timestamp_millis();
    let clamped = ms.clamp(min_ms, max_ms);
    Utc.timestamp_millis_opt(clamped)
        .single()
        .unwrap_or(MIN_SAFE_CALENDAR_UTC)
}

pub fn clamp_calendar_range(
    start: DateTime<Utc>,
    end: DateTime<Utc>,
) -> (DateTime<Utc>, DateTime<Utc>) {
    let start = clamp_calendar_timestamp(start);
    let end = clamp_calendar_timestamp(end).max(start);
    (start, end)
}

pub fn clamp_calendar_date(date: NaiveDate) -> NaiveDate {
    date.clamp(MIN_SAFE_CALENDAR_DATE, MAX_SAFE_CALENDAR_DATE)
}

fn content_line_name_and_value(line: &str) -> Option<(&str, &str)> {
    let trimmed = line.trim();
    let mut in_quotes = false;
    let mut colon_idx = None;
    for (idx, byte) in trimmed.bytes().enumerate() {
        match byte {
            b'"' => in_quotes = !in_quotes,
            b':' if !in_quotes => {
                colon_idx = Some(idx);
                break;
            }
            _ => {}
        }
    }
    let colon = colon_idx?;
    let header = &trimmed[..colon];
    let name = header.split(';').next().unwrap_or(header).trim();
    let value = trimmed[colon + 1..].trim();
    Some((name, value))
}

fn is_valarm_boundary(line: &str, keyword: &str) -> bool {
    content_line_name_and_value(line).is_some_and(|(name, value)| {
        name.eq_ignore_ascii_case(keyword) && value.eq_ignore_ascii_case("VALARM")
    })
}

/// Removes all `VALARM` components from an untrusted iCalendar payload so emailed invitations
/// cannot plant arbitrary alert triggers without user consent.
pub fn strip_valarms_from_ics(raw_ics: &str) -> String {
    let mut logical_lines: Vec<String> = Vec::new();
    for raw_line in raw_ics.split('\n') {
        let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        if (line.starts_with(' ') || line.starts_with('\t'))
            && let Some(prev) = logical_lines.last_mut()
        {
            prev.push_str(&line[1..]);
        } else {
            logical_lines.push(line.to_string());
        }
    }

    let mut out = String::with_capacity(raw_ics.len());
    let mut valarm_depth = 0usize;
    for line in logical_lines {
        if is_valarm_boundary(&line, "BEGIN") {
            valarm_depth += 1;
            continue;
        }
        if is_valarm_boundary(&line, "END") {
            valarm_depth = valarm_depth.saturating_sub(1);
            continue;
        }
        if valarm_depth > 0 {
            continue;
        }
        out.push_str(&line);
        out.push_str("\r\n");
    }
    out
}

/// Validates an external meeting or conference URL, allowing only `https://` or `http://`
/// with a non-empty host. Rejects `file://`, UNC paths, `javascript:`, `ms-*`, etc.
pub fn sanitize_meeting_url(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let parsed = Url::parse(trimmed).ok()?;
    if matches!(parsed.scheme(), "https" | "http") && parsed.host_str().is_some() {
        Some(trimmed.to_string())
    } else {
        None
    }
}

#[derive(Debug, Error)]
pub enum IcalError {
    #[error("failed to parse iCalendar payload: {0}")]
    ParseFailed(String),

    #[error("missing required iCalendar component: {0}")]
    MissingComponent(&'static str),

    #[error("invalid iCalendar date/time value: {0}")]
    InvalidDateTime(String),

    #[error("invalid recurrence rule: {0}")]
    InvalidRecurrenceRule(String),

    #[error("invalid expansion window: start {start} must precede end {end}")]
    InvalidWindow {
        start: DateTime<Utc>,
        end: DateTime<Utc>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedIcalAttendee {
    pub email: String,
    pub display_name: Option<String>,
    pub partstat: RsvpStatus,
    pub rsvp_requested: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedIcalEvent {
    pub uid: String,
    pub recurrence_id_utc: Option<DateTime<Utc>>,
    pub recurrence_id_date: Option<NaiveDate>,
    pub sequence: i32,
    pub dtstamp_utc: Option<DateTime<Utc>>,
    pub summary: String,
    pub description: String,
    pub location: Option<String>,
    pub conference_url: Option<String>,
    pub start_utc: DateTime<Utc>,
    pub end_utc: DateTime<Utc>,
    pub timezone_iana: String,
    pub is_all_day: bool,
    pub all_day_start_date: Option<NaiveDate>,
    pub all_day_end_date: Option<NaiveDate>,
    pub rrule: Option<String>,
    pub rdates_utc: Vec<DateTime<Utc>>,
    pub exdates_utc: Vec<DateTime<Utc>>,
    pub status: EventStatus,
    pub organizer: Option<EmailAddress>,
    pub attendees: Vec<ParsedIcalAttendee>,
}

impl ParsedIcalEvent {
    pub fn to_invite_link(
        &self,
        method: ItipMethod,
        message_id: MessageId,
        thread_id: ThreadId,
        account_id: AccountId,
        raw_invite_ics_relpath: String,
    ) -> InviteLink {
        InviteLink {
            message_id,
            thread_id,
            account_id,
            itip_method: method,
            ical_uid: self.uid.clone(),
            recurrence_id_utc: self.recurrence_id_utc,
            sequence: self.sequence,
            snapshot_start: self.start_utc,
            snapshot_end: self.end_utc,
            snapshot_summary: self.summary.clone(),
            organizer_email: self.organizer.as_ref().map(|o| o.email.clone()),
            raw_invite_ics_relpath,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedIcalDocument {
    pub method: Option<ItipMethod>,
    pub events: Vec<ParsedIcalEvent>,
    pub raw_ical: ICalendar,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LayoutInputEvent {
    pub event_id: EventId,
    pub start_ms: i64,
    pub end_ms: i64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct PositionedCalendarEvent {
    pub event_id: EventId,
    pub start_ms: i64,
    pub end_ms: i64,
    pub cluster_index: usize,
    pub column_index: usize,
    pub total_columns: usize,
    pub top_ratio: f32,
    pub height_ratio: f32,
}

pub fn map_windows_tzid_to_iana(tzid: &str) -> Option<&'static str> {
    let normalized = clean_tzid(tzid).to_ascii_lowercase();
    match normalized.as_str() {
        "utc" | "gmt" | "z" | "etc/utc" | "etc/gmt" | "coordinated universal time" => Some("UTC"),
        "korea standard time" | "kst" => Some("Asia/Seoul"),
        "tokyo standard time" | "jst" => Some("Asia/Tokyo"),
        "china standard time" => Some("Asia/Shanghai"),
        "taipei standard time" => Some("Asia/Taipei"),
        "singapore standard time" => Some("Asia/Singapore"),
        "india standard time" | "ist" => Some("Asia/Kolkata"),
        "se asia standard time" => Some("Asia/Bangkok"),
        "arabian standard time" => Some("Asia/Dubai"),
        "arab standard time" => Some("Asia/Riyadh"),
        "israel standard time" => Some("Asia/Jerusalem"),
        "pacific standard time" | "pacific daylight time" | "pst" | "pdt" => {
            Some("America/Los_Angeles")
        }
        "mountain standard time" | "mountain daylight time" | "mst" | "mdt" => {
            Some("America/Denver")
        }
        "us mountain standard time" => Some("America/Phoenix"),
        "central standard time" | "central daylight time" | "cst" | "cdt" => {
            Some("America/Chicago")
        }
        "eastern standard time" | "eastern daylight time" | "est" | "edt" => {
            Some("America/New_York")
        }
        "us eastern standard time" => Some("America/Indianapolis"),
        "atlantic standard time" => Some("America/Halifax"),
        "newfoundland standard time" => Some("America/St_Johns"),
        "alaskan standard time" => Some("America/Anchorage"),
        "hawaiian standard time" => Some("Pacific/Honolulu"),
        "gmt standard time" => Some("Europe/London"),
        "greenwich standard time" => Some("Atlantic/Reykjavik"),
        "w. europe standard time" | "cet" | "cest" => Some("Europe/Berlin"),
        "central europe standard time" => Some("Europe/Budapest"),
        "central european standard time" => Some("Europe/Warsaw"),
        "romance standard time" => Some("Europe/Paris"),
        "e. europe standard time" => Some("Europe/Chisinau"),
        "fle standard time" => Some("Europe/Kiev"),
        "gtb standard time" => Some("Europe/Bucharest"),
        "russian standard time" => Some("Europe/Moscow"),
        "turkey standard time" => Some("Europe/Istanbul"),
        "aus eastern standard time" => Some("Australia/Sydney"),
        "cen. australia standard time" => Some("Australia/Adelaide"),
        "aus central standard time" => Some("Australia/Darwin"),
        "e. australia standard time" => Some("Australia/Brisbane"),
        "w. australia standard time" => Some("Australia/Perth"),
        "new zealand standard time" => Some("Pacific/Auckland"),
        "e. south america standard time" => Some("America/Sao_Paulo"),
        "argentina standard time" => Some("America/Buenos_Aires"),
        "sa pacific standard time" => Some("America/Bogota"),
        "central standard time (mexico)" => Some("America/Mexico_City"),
        "south africa standard time" => Some("Africa/Johannesburg"),
        "egypt standard time" => Some("Africa/Cairo"),
        "e. africa standard time" => Some("Africa/Nairobi"),
        _ => None,
    }
}

pub fn resolve_timezone(tzid: &str) -> Option<Tz> {
    let cleaned = clean_tzid(tzid);
    if cleaned.is_empty() {
        return None;
    }

    if let Ok(tz) = Tz::from_str(cleaned) {
        return Some(tz);
    }

    if let Some(iana) = map_windows_tzid_to_iana(cleaned)
        && let Ok(tz) = Tz::from_str(iana)
    {
        return Some(tz);
    }

    for (idx, ch) in cleaned.char_indices() {
        if ch == '/' {
            let candidate = &cleaned[idx + 1..];
            if let Ok(tz) = Tz::from_str(candidate) {
                return Some(tz);
            }
            if let Some(iana) = map_windows_tzid_to_iana(candidate)
                && let Ok(tz) = Tz::from_str(iana)
            {
                return Some(tz);
            }
        }
    }

    None
}

pub fn normalize_timezone_iana(tzid: Option<&str>, fallback: &str) -> String {
    tzid.and_then(resolve_timezone)
        .or_else(|| resolve_timezone(fallback))
        .unwrap_or(Tz::UTC)
        .name()
        .to_string()
}

pub fn detect_system_timezone() -> Option<Tz> {
    detect_system_timezone_with_dotenv_paths(&crate::dotenv::default_dotenv_paths())
}

pub fn detect_system_timezone_with_dotenv_paths(dotenv_paths: &[PathBuf]) -> Option<Tz> {
    if let Ok(env_tz) = std::env::var("TZ") {
        let trimmed = env_tz.trim().trim_start_matches(':');
        if let Some(tz) = resolve_timezone(trimmed) {
            return Some(tz);
        }
    }

    if let Some(dotenv_tz) = crate::dotenv::resolve_env_key_from_dotenv_paths("TZ", dotenv_paths) {
        let trimmed = dotenv_tz.trim().trim_start_matches(':');
        if let Some(tz) = resolve_timezone(trimmed) {
            return Some(tz);
        }
    }

    if let Ok(target) = std::fs::read_link("/etc/localtime") {
        let path_str = target.to_string_lossy();
        if let Some((_, zone)) = path_str.split_once("zoneinfo/")
            && let Some(tz) = resolve_timezone(zone)
        {
            return Some(tz);
        }
    }

    None
}

pub fn resolve_display_timezone(primary_calendar_tz: Option<&str>) -> Tz {
    resolve_display_timezone_with_override(None, primary_calendar_tz)
}

pub fn resolve_display_timezone_with_override(
    tz_override: Option<&str>,
    primary_calendar_tz: Option<&str>,
) -> Tz {
    tz_override
        .map(|raw| raw.trim().trim_start_matches(':'))
        .and_then(resolve_timezone)
        .or_else(detect_system_timezone)
        .or_else(|| primary_calendar_tz.and_then(resolve_timezone))
        .unwrap_or(Tz::UTC)
}

pub fn local_date_time_to_utc(date: NaiveDate, time: NaiveTime, tz: Tz) -> DateTime<Utc> {
    resolve_local_datetime(date.and_time(time), tz)
}

pub fn local_day_bounds(date: NaiveDate, tz: Tz) -> (DateTime<Utc>, DateTime<Utc>) {
    let start = local_date_time_to_utc(date, NaiveTime::MIN, tz);
    let next_date = date.succ_opt().unwrap_or(date);
    let end = local_date_time_to_utc(next_date, NaiveTime::MIN, tz);
    (start, end)
}

pub fn extract_conference_url(candidates: &[Option<&str>]) -> Option<String> {
    for text in candidates.iter().flatten() {
        if let Some(found) = find_conference_url_in_text(text) {
            return Some(found);
        }
    }
    None
}

pub fn parse_icalendar(raw_ics: &str) -> Result<ParsedIcalDocument, IcalError> {
    if raw_ics.trim().is_empty() {
        return Err(IcalError::ParseFailed(
            "empty iCalendar payload".to_string(),
        ));
    }

    let ical = ICalendar::parse(raw_ics)
        .map_err(|entry| IcalError::ParseFailed(format!("malformed iCalendar entry: {entry:?}")))?;

    let method = ical
        .components
        .iter()
        .find(|c| c.component_type == ICalendarComponentType::VCalendar)
        .and_then(extract_calendar_method);

    let vtz_map = build_vtimezone_map(&ical);

    let mut events = Vec::new();
    for component in &ical.components {
        if component.component_type == ICalendarComponentType::VEvent {
            events.push(parse_vevent(component, &vtz_map)?);
        }
    }

    if events.is_empty() {
        return Err(IcalError::MissingComponent("VEVENT"));
    }

    Ok(ParsedIcalDocument {
        method,
        events,
        raw_ical: ical,
    })
}

pub fn serialize_icalendar(ical: &ICalendar) -> String {
    let mut normalized = ical.clone();
    for comp in &mut normalized.components {
        for entry in &mut comp.entries {
            if matches!(
                entry.name,
                ICalendarProperty::Summary
                    | ICalendarProperty::Description
                    | ICalendarProperty::Location
                    | ICalendarProperty::Comment
            ) {
                for value in &mut entry.values {
                    if let ICalendarValue::Text(text) = value {
                        *text = normalize_text_nfc(text);
                    }
                }
            }
            for param in &mut entry.params {
                if param.name == ICalendarParameterName::Cn
                    && let ICalendarParameterValue::Text(text) = &mut param.value
                {
                    *text = normalize_text_nfc(text);
                }
            }
        }
    }
    let mut out = String::new();
    let _ = normalized.write_to(&mut out);
    out
}

pub fn should_apply_itip_update(
    existing_sequence: i32,
    existing_dtstamp: Option<DateTime<Utc>>,
    incoming_sequence: i32,
    incoming_dtstamp: Option<DateTime<Utc>>,
) -> bool {
    // RFC 5546 §2.1.5: higher SEQUENCE always wins; equal SEQUENCE uses DTSTAMP tie-break.
    if incoming_sequence > existing_sequence {
        return true;
    }
    if incoming_sequence < existing_sequence {
        return false;
    }
    match (existing_dtstamp, incoming_dtstamp) {
        (Some(existing), Some(incoming)) => incoming >= existing,
        (Some(_), None) => false,
        (None, _) => true,
    }
}

pub fn floating_all_day_bounds(
    start_date: NaiveDate,
    end_date: NaiveDate,
    display_tz: Tz,
) -> (DateTime<Utc>, DateTime<Utc>) {
    let effective_end = if end_date > start_date {
        end_date
    } else {
        start_date + Duration::days(1)
    };
    let start_utc = resolve_local_midnight(start_date, display_tz);
    let end_utc = resolve_local_midnight(effective_end, display_tz);
    (start_utc, end_utc)
}

pub fn expand_calendar_series(
    master: &CalendarEvent,
    exceptions: &[CalendarEvent],
    window_start: DateTime<Utc>,
    window_end: DateTime<Utc>,
    display_tz: Tz,
) -> Result<Vec<CalendarOccurrence>, IcalError> {
    if window_start >= window_end {
        return Err(IcalError::InvalidWindow {
            start: window_start,
            end: window_end,
        });
    }

    let mut suppressed_ms: HashSet<i64> = master
        .exdates_utc
        .iter()
        .map(|dt| dt.timestamp_millis())
        .collect();
    let mut suppressed_dates: HashSet<NaiveDate> = master
        .exdates_utc
        .iter()
        .map(|dt| {
            if dt.time() == NaiveTime::MIN {
                dt.date_naive()
            } else {
                dt.with_timezone(&display_tz).date_naive()
            }
        })
        .collect();

    for exc in exceptions {
        if let Some(rec_id) = exc.recurrence_id_utc {
            suppressed_ms.insert(rec_id.timestamp_millis());
            if rec_id.time() == NaiveTime::MIN {
                suppressed_dates.insert(rec_id.date_naive());
            } else {
                suppressed_dates.insert(rec_id.with_timezone(&display_tz).date_naive());
            }
        }
    }

    let mut occurrences = Vec::new();

    if master.status != EventStatus::Cancelled {
        if master.is_all_day {
            expand_all_day_master(
                master,
                window_start,
                window_end,
                display_tz,
                &suppressed_ms,
                &suppressed_dates,
                &mut occurrences,
            )?;
        } else {
            expand_timed_master(
                master,
                window_start,
                window_end,
                &suppressed_ms,
                &mut occurrences,
            )?;
        }
    }

    for exc in exceptions {
        if exc.status == EventStatus::Cancelled {
            continue;
        }
        emit_single_event_occurrence(exc, window_start, window_end, display_tz, &mut occurrences);
    }

    occurrences.sort_by_key(|occ| (occ.occurrence_start, occ.occurrence_end, occ.event_id));
    Ok(occurrences)
}

pub fn expand_events_in_window(
    events: &[CalendarEvent],
    window_start: DateTime<Utc>,
    window_end: DateTime<Utc>,
    display_tz: Tz,
) -> Result<Vec<CalendarOccurrence>, IcalError> {
    if window_start >= window_end {
        return Err(IcalError::InvalidWindow {
            start: window_start,
            end: window_end,
        });
    }

    struct EventSeriesGroup<'a> {
        master: Option<&'a CalendarEvent>,
        exceptions: Vec<&'a CalendarEvent>,
    }

    let mut grouped: BTreeMap<(CalendarId, &str), EventSeriesGroup<'_>> = BTreeMap::new();

    for event in events {
        let entry = grouped
            .entry((event.calendar_id, event.ical_uid.as_str()))
            .or_insert_with(|| EventSeriesGroup {
                master: None,
                exceptions: Vec::new(),
            });
        if event.recurrence_id_utc.is_none() {
            entry.master = Some(event);
        } else {
            entry.exceptions.push(event);
        }
    }

    let mut all_occurrences = Vec::new();
    for group in grouped.into_values() {
        if let Some(master_ev) = group.master {
            let owned_exceptions: Vec<CalendarEvent> =
                group.exceptions.into_iter().cloned().collect();
            match expand_calendar_series(
                master_ev,
                &owned_exceptions,
                window_start,
                window_end,
                display_tz,
            ) {
                Ok(series_occs) => all_occurrences.extend(series_occs),
                Err(_) => {
                    for exc in &owned_exceptions {
                        if exc.status == EventStatus::Cancelled {
                            continue;
                        }
                        emit_single_event_occurrence(
                            exc,
                            window_start,
                            window_end,
                            display_tz,
                            &mut all_occurrences,
                        );
                    }
                }
            }
        } else {
            for exc in group.exceptions {
                if exc.status == EventStatus::Cancelled {
                    continue;
                }
                emit_single_event_occurrence(
                    exc,
                    window_start,
                    window_end,
                    display_tz,
                    &mut all_occurrences,
                );
            }
        }
    }

    all_occurrences.sort_by_key(|occ| (occ.occurrence_start, occ.occurrence_end, occ.event_id));
    Ok(all_occurrences)
}

pub fn layout_overlapping_events(
    events: &[LayoutInputEvent],
    day_start_ms: i64,
    day_end_ms: i64,
) -> Vec<PositionedCalendarEvent> {
    if day_end_ms <= day_start_ms || events.is_empty() {
        return Vec::new();
    }

    let day_span = (day_end_ms - day_start_ms) as f64;
    let mut clipped: Vec<(EventId, i64, i64)> = events
        .iter()
        .filter_map(|ev| {
            let start = ev.start_ms.max(day_start_ms);
            let end = ev.end_ms.min(day_end_ms);
            (end > start).then_some((ev.event_id, start, end))
        })
        .collect();

    if clipped.is_empty() {
        return Vec::new();
    }

    clipped.sort_by(|a, b| {
        a.1.cmp(&b.1)
            .then_with(|| b.2.cmp(&a.2))
            .then_with(|| a.0.cmp(&b.0))
    });

    let mut positioned = Vec::with_capacity(clipped.len());
    let mut cluster_start_idx = 0usize;
    let mut cluster_max_end = clipped[0].2;
    let mut cluster_index = 0usize;

    for idx in 1..=clipped.len() {
        let ends_cluster = idx == clipped.len() || clipped[idx].1 >= cluster_max_end;
        if ends_cluster {
            assign_cluster_columns(
                &clipped[cluster_start_idx..idx],
                cluster_index,
                day_start_ms,
                day_span,
                &mut positioned,
            );
            if idx < clipped.len() {
                cluster_start_idx = idx;
                cluster_max_end = clipped[idx].2;
                cluster_index += 1;
            }
        } else {
            cluster_max_end = cluster_max_end.max(clipped[idx].2);
        }
    }

    positioned
}

fn assign_cluster_columns(
    cluster: &[(EventId, i64, i64)],
    cluster_index: usize,
    day_start_ms: i64,
    day_span: f64,
    out: &mut Vec<PositionedCalendarEvent>,
) {
    let mut active: BinaryHeap<Reverse<(i64, usize)>> = BinaryHeap::new();
    let mut free_cols: BinaryHeap<Reverse<usize>> = BinaryHeap::new();
    let mut assigned: Vec<(EventId, i64, i64, usize)> = Vec::with_capacity(cluster.len());
    let mut total_columns = 0usize;

    for &(event_id, start_ms, end_ms) in cluster {
        while let Some(&Reverse((col_end, col_idx))) = active.peek() {
            if col_end <= start_ms {
                active.pop();
                free_cols.push(Reverse(col_idx));
            } else {
                break;
            }
        }

        let col_idx = match free_cols.pop() {
            Some(Reverse(col)) => col,
            None => {
                let col = total_columns;
                total_columns += 1;
                col
            }
        };

        active.push(Reverse((end_ms, col_idx)));
        assigned.push((event_id, start_ms, end_ms, col_idx));
    }

    for (event_id, start_ms, end_ms, column_index) in assigned {
        let top_ratio = ((start_ms - day_start_ms) as f64 / day_span) as f32;
        let height_ratio = ((end_ms - start_ms) as f64 / day_span) as f32;
        out.push(PositionedCalendarEvent {
            event_id,
            start_ms,
            end_ms,
            cluster_index,
            column_index,
            total_columns,
            top_ratio,
            height_ratio,
        });
    }
}

fn expand_all_day_master(
    master: &CalendarEvent,
    window_start: DateTime<Utc>,
    window_end: DateTime<Utc>,
    display_tz: Tz,
    suppressed_ms: &HashSet<i64>,
    suppressed_dates: &HashSet<NaiveDate>,
    out: &mut Vec<CalendarOccurrence>,
) -> Result<(), IcalError> {
    let start_date = master
        .all_day_start_date
        .unwrap_or_else(|| master.start_utc.date_naive());
    let span_days = master
        .all_day_end_date
        .map(|end| (end - start_date).num_days().max(1))
        .unwrap_or_else(|| ((master.end_utc - master.start_utc).num_days()).max(1));

    let mut candidate_dates: BTreeSet<NaiveDate> = BTreeSet::new();

    if master.rrule.is_none() && master.rdates_utc.is_empty() {
        candidate_dates.insert(start_date);
    } else {
        let after_utc = window_start
            .checked_sub_signed(Duration::days(span_days.saturating_add(2)))
            .unwrap_or(MIN_SAFE_CALENDAR_UTC)
            .clamp(MIN_SAFE_CALENDAR_UTC, MAX_SAFE_CALENDAR_UTC)
            .with_timezone(&rrule::Tz::UTC);
        let before_utc = window_end
            .checked_add_signed(Duration::days(2))
            .unwrap_or(MAX_SAFE_CALENDAR_UTC)
            .clamp(MIN_SAFE_CALENDAR_UTC, MAX_SAFE_CALENDAR_UTC)
            .with_timezone(&rrule::Tz::UTC);
        let rrule_set = all_day_rule_set_for_window(master, start_date, Some(after_utc))?
            .after(after_utc)
            .before(before_utc)
            .limit();

        let expanded_dates = catch_rrule_panic("all-day recurrence expansion", || {
            let mut dates = Vec::new();
            let mut matched = 0usize;
            for dt in rrule_set.into_iter().take(MAX_RRULE_SCAN_ITERATIONS) {
                if dt > before_utc {
                    break;
                }
                if dt >= after_utc {
                    dates.push(dt.date_naive());
                    matched += 1;
                    if matched >= MAX_RRULE_OCCURRENCES {
                        break;
                    }
                }
            }
            Ok(dates)
        })?;
        candidate_dates.extend(expanded_dates);
    }

    for date in candidate_dates {
        if suppressed_dates.contains(&date) {
            continue;
        }
        let Ok(span_days_u64) = u64::try_from(span_days) else {
            continue;
        };
        let Some(end_date) = date.checked_add_days(chrono::Days::new(span_days_u64)) else {
            continue;
        };
        let (occ_start, occ_end) = floating_all_day_bounds(date, end_date, display_tz);
        if suppressed_ms.contains(&occ_start.timestamp_millis()) {
            continue;
        }
        if occ_end > window_start && occ_start < window_end {
            out.push(CalendarOccurrence {
                event_id: master.id,
                calendar_id: master.calendar_id,
                account_id: master.account_id,
                ical_uid: master.ical_uid.clone(),
                occurrence_start: occ_start,
                occurrence_end: occ_end,
                is_all_day: true,
                self_rsvp_status: master.self_rsvp,
            });
        }
    }

    Ok(())
}

fn expand_timed_master(
    master: &CalendarEvent,
    window_start: DateTime<Utc>,
    window_end: DateTime<Utc>,
    suppressed_ms: &HashSet<i64>,
    out: &mut Vec<CalendarOccurrence>,
) -> Result<(), IcalError> {
    let duration = (master.end_utc - master.start_utc).max(Duration::zero());
    let mut candidate_starts: BTreeSet<DateTime<Utc>> = BTreeSet::new();

    if master.rrule.is_none() && master.rdates_utc.is_empty() {
        candidate_starts.insert(master.start_utc);
    } else {
        let iana_tz = resolve_timezone(&master.timezone_iana).unwrap_or(Tz::UTC);
        let rrule_tz = rrule::Tz::Tz(iana_tz);
        let after_dt = window_start
            .checked_sub_signed(duration)
            .and_then(|dt| dt.checked_sub_signed(Duration::seconds(1)))
            .unwrap_or(MIN_SAFE_CALENDAR_UTC)
            .clamp(MIN_SAFE_CALENDAR_UTC, MAX_SAFE_CALENDAR_UTC)
            .with_timezone(&rrule_tz);
        let before_dt = clamp_calendar_timestamp(window_end).with_timezone(&rrule_tz);
        let rrule_set = timed_rule_set_for_window(master, Some(after_dt))?
            .after(after_dt)
            .before(before_dt)
            .limit();

        let expanded_starts = catch_rrule_panic("timed recurrence expansion", || {
            let mut starts = Vec::new();
            let mut matched = 0usize;
            for dt in rrule_set.into_iter().take(MAX_RRULE_SCAN_ITERATIONS) {
                if dt > before_dt {
                    break;
                }
                if dt >= after_dt {
                    starts.push(dt.with_timezone(&Utc));
                    matched += 1;
                    if matched >= MAX_RRULE_OCCURRENCES {
                        break;
                    }
                }
            }
            Ok(starts)
        })?;
        candidate_starts.extend(expanded_starts);
    }

    for occ_start in candidate_starts {
        if suppressed_ms.contains(&occ_start.timestamp_millis()) {
            continue;
        }
        let Some(occ_end) = occ_start.checked_add_signed(duration) else {
            continue;
        };
        let overlaps = if duration.is_zero() {
            occ_start >= window_start && occ_start < window_end
        } else {
            occ_end > window_start && occ_start < window_end
        };
        if overlaps {
            out.push(CalendarOccurrence {
                event_id: master.id,
                calendar_id: master.calendar_id,
                account_id: master.account_id,
                ical_uid: master.ical_uid.clone(),
                occurrence_start: occ_start,
                occurrence_end: occ_end,
                is_all_day: false,
                self_rsvp_status: master.self_rsvp,
            });
        }
    }

    Ok(())
}

fn fast_forward_rrule_start(
    rule: &RRule,
    local_start: DateTime<rrule::Tz>,
    iana_tz: Tz,
    seek_after: DateTime<rrule::Tz>,
) -> Option<DateTime<rrule::Tz>> {
    if rule.get_until().is_some_and(|until| *until < seek_after) {
        return None;
    }
    let can_fast_forward = rule.get_count().is_none()
        && rule.get_by_set_pos().is_empty()
        && rule.get_interval() == 1
        && matches!(
            rule.get_freq(),
            rrule::Frequency::Daily | rrule::Frequency::Hourly
        )
        && seek_after > local_start;
    if can_fast_forward {
        for back_days in 2..=8 {
            let Some(target_date) = seek_after
                .date_naive()
                .checked_sub_days(chrono::Days::new(back_days))
            else {
                break;
            };
            if target_date <= local_start.date_naive() {
                break;
            }
            let candidate =
                resolve_local_datetime(target_date.and_time(local_start.time()), iana_tz)
                    .with_timezone(&local_start.timezone());
            if candidate.time() == local_start.time()
                && candidate > local_start
                && rule.get_until().is_none_or(|until| candidate <= *until)
            {
                return Some(candidate);
            }
        }
    }
    Some(local_start)
}

fn all_day_rule_set_for_window(
    master: &CalendarEvent,
    start_date: NaiveDate,
    seek_after: Option<DateTime<rrule::Tz>>,
) -> Result<RRuleSet, IcalError> {
    let dt_start = rrule::Tz::UTC.from_utc_datetime(&start_date.and_time(NaiveTime::MIN));
    let mut rrule_set = match &master.rrule {
        Some(rule_text) => {
            let validated = parse_and_validate_rrule(rule_text, dt_start, Tz::UTC)?;
            match seek_after
                .map(|after| fast_forward_rrule_start(&validated, dt_start, Tz::UTC, after))
            {
                Some(None) => RRuleSet::new(dt_start),
                Some(Some(fast_start)) if fast_start != dt_start => {
                    let shifted = parse_and_validate_rrule(rule_text, fast_start, Tz::UTC)?;
                    RRuleSet::new(fast_start).rrule(shifted)
                }
                _ => RRuleSet::new(dt_start).rrule(validated),
            }
        }
        None => RRuleSet::new(dt_start).rdate(dt_start),
    };
    for rdate in &master.rdates_utc {
        let midnight = rdate.date_naive().and_time(NaiveTime::MIN);
        rrule_set = rrule_set.rdate(rrule::Tz::UTC.from_utc_datetime(&midnight));
    }
    Ok(rrule_set)
}

fn timed_rule_set_for_window(
    master: &CalendarEvent,
    seek_after: Option<DateTime<rrule::Tz>>,
) -> Result<RRuleSet, IcalError> {
    let iana_tz = resolve_timezone(&master.timezone_iana).unwrap_or(Tz::UTC);
    let rrule_tz = rrule::Tz::Tz(iana_tz);
    let local_start = clamp_calendar_timestamp(master.start_utc).with_timezone(&rrule_tz);
    let mut rrule_set = match &master.rrule {
        Some(rule_text) => {
            let validated = parse_and_validate_rrule(rule_text, local_start, iana_tz)?;
            match seek_after
                .map(|after| fast_forward_rrule_start(&validated, local_start, iana_tz, after))
            {
                Some(None) => RRuleSet::new(local_start),
                Some(Some(fast_start)) if fast_start != local_start => {
                    let shifted = parse_and_validate_rrule(rule_text, fast_start, iana_tz)?;
                    RRuleSet::new(fast_start).rrule(shifted)
                }
                _ => RRuleSet::new(local_start).rrule(validated),
            }
        }
        None => RRuleSet::new(local_start).rdate(local_start),
    };
    for rdate in &master.rdates_utc {
        rrule_set = rrule_set.rdate(clamp_calendar_timestamp(*rdate).with_timezone(&rrule_tz));
    }
    Ok(rrule_set)
}

/// The first `limit` starts the master generates, before any `EXDATE` or override applies.
/// All-day starts are UTC midnights, like `RECURRENCE-ID` values.
pub(crate) fn series_starts(
    master: &CalendarEvent,
    limit: u16,
) -> Result<Vec<DateTime<Utc>>, IcalError> {
    let rrule_set = if master.is_all_day {
        let start_date = master
            .all_day_start_date
            .unwrap_or_else(|| master.start_utc.date_naive());
        all_day_rule_set_for_window(master, start_date, None)?
    } else {
        timed_rule_set_for_window(master, None)?
    };
    catch_rrule_panic("series starts expansion", || {
        Ok(rrule_set
            .all(limit)
            .dates
            .into_iter()
            .map(|start| start.with_timezone(&Utc))
            .collect())
    })
}

fn emit_single_event_occurrence(
    event: &CalendarEvent,
    window_start: DateTime<Utc>,
    window_end: DateTime<Utc>,
    display_tz: Tz,
    out: &mut Vec<CalendarOccurrence>,
) {
    let (occ_start, occ_end) = if event.is_all_day {
        let start_date = event
            .all_day_start_date
            .unwrap_or_else(|| event.start_utc.date_naive());
        let end_date = event
            .all_day_end_date
            .or_else(|| start_date.checked_add_days(chrono::Days::new(1)))
            .unwrap_or(start_date);
        floating_all_day_bounds(start_date, end_date, display_tz)
    } else {
        (event.start_utc, event.end_utc)
    };

    let overlaps = if occ_end == occ_start {
        occ_start >= window_start && occ_start < window_end
    } else {
        occ_end > window_start && occ_start < window_end
    };

    if overlaps {
        out.push(CalendarOccurrence {
            event_id: event.id,
            calendar_id: event.calendar_id,
            account_id: event.account_id,
            ical_uid: event.ical_uid.clone(),
            occurrence_start: occ_start,
            occurrence_end: occ_end,
            is_all_day: event.is_all_day,
            self_rsvp_status: event.self_rsvp,
        });
    }
}

fn catch_rrule_panic<T>(
    context: &str,
    f: impl FnOnce() -> Result<T, IcalError>,
) -> Result<T, IcalError> {
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)) {
        Ok(res) => res,
        Err(_) => Err(IcalError::InvalidRecurrenceRule(format!(
            "{context}: recurrence engine rejected malformed rule"
        ))),
    }
}

fn parse_and_validate_rrule(
    raw_rule: &str,
    local_start: DateTime<rrule::Tz>,
    iana_tz: Tz,
) -> Result<RRule, IcalError> {
    if !raw_rule.is_ascii() {
        return Err(IcalError::InvalidRecurrenceRule(
            "recurrence rule must contain only ASCII characters".to_string(),
        ));
    }

    let stripped = raw_rule
        .trim()
        .strip_prefix("RRULE:")
        .or_else(|| raw_rule.trim().strip_prefix("rrule:"))
        .unwrap_or(raw_rule.trim());

    catch_rrule_panic(stripped, || {
        let mut unvalidated: RRule<Unvalidated> = stripped
            .parse()
            .map_err(|e| IcalError::InvalidRecurrenceRule(format!("{stripped}: {e}")))?;

        if matches!(
            unvalidated.get_freq(),
            rrule::Frequency::Secondly | rrule::Frequency::Minutely
        ) {
            return Err(IcalError::InvalidRecurrenceRule(format!(
                "{stripped}: SECONDLY and MINUTELY frequencies are not supported"
            )));
        }

        // rrule 0.14 requires UNTIL to be in Tz::UTC when DTSTART uses an IANA timezone.
        if let Some(until) = unvalidated.get_until() {
            let resolved_utc = if until.timezone() != rrule::Tz::UTC {
                let naive = until.naive_local();
                resolve_local_datetime(naive, iana_tz)
            } else {
                until.with_timezone(&Utc)
            };
            let clamped_utc = clamp_calendar_timestamp(resolved_utc);
            if until.timezone() != rrule::Tz::UTC || clamped_utc != resolved_utc {
                unvalidated = unvalidated.until(clamped_utc.with_timezone(&rrule::Tz::UTC));
            }
        }

        unvalidated
            .validate(local_start)
            .map_err(|e| IcalError::InvalidRecurrenceRule(format!("{stripped}: {e}")))
    })
}

fn build_vtimezone_map(ical: &ICalendar) -> HashMap<String, Tz> {
    let mut map = HashMap::new();
    for comp in &ical.components {
        if comp.component_type != ICalendarComponentType::VTimezone {
            continue;
        }
        let mut raw_tzid: Option<&str> = None;
        let mut resolved: Option<Tz> = None;

        for entry in &comp.entries {
            match (&entry.name, entry.values.first()) {
                (ICalendarProperty::Tzid, Some(ICalendarValue::Text(id))) => {
                    raw_tzid = Some(id.as_str());
                    if resolved.is_none() {
                        resolved = resolve_timezone(id);
                    }
                }
                (ICalendarProperty::Other(name), Some(ICalendarValue::Text(val)))
                    if name.eq_ignore_ascii_case("X-LIC-LOCATION") =>
                {
                    if let Some(tz) = resolve_timezone(val.strip_prefix("SystemV/").unwrap_or(val))
                    {
                        resolved = Some(tz);
                    }
                }
                _ => {}
            }
        }

        if let (Some(id), Some(tz)) = (raw_tzid, resolved) {
            map.insert(id.to_string(), tz);
            map.insert(clean_tzid(id).to_ascii_lowercase(), tz);
        }
    }
    map
}

fn extract_calendar_method(vcal: &ICalendarComponent) -> Option<ItipMethod> {
    let entry = vcal.property(&ICalendarProperty::Method)?;
    match entry.values.first()? {
        ICalendarValue::Method(m) => Some(match m {
            ICalendarMethod::Request => ItipMethod::Request,
            ICalendarMethod::Reply => ItipMethod::Reply,
            ICalendarMethod::Cancel => ItipMethod::Cancel,
            ICalendarMethod::Publish => ItipMethod::Publish,
            ICalendarMethod::Counter => ItipMethod::Counter,
            _ => return None,
        }),
        ICalendarValue::Text(t) => ItipMethod::from_str(t).ok(),
        _ => None,
    }
}

fn parse_vevent(
    comp: &ICalendarComponent,
    vtz_map: &HashMap<String, Tz>,
) -> Result<ParsedIcalEvent, IcalError> {
    let uid = comp
        .uid()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| IcalError::ParseFailed("VEVENT missing UID".to_string()))?
        .to_string();

    let sequence = comp
        .property(&ICalendarProperty::Sequence)
        .and_then(|e| e.values.first())
        .and_then(ICalendarValue::as_integer)
        .and_then(|v| i32::try_from(v).ok())
        .unwrap_or(0);

    let dtstamp_utc = comp
        .property(&ICalendarProperty::Dtstamp)
        .and_then(|e| parse_entry_first_datetime(e, Tz::UTC, vtz_map).ok())
        .map(|(dt, _, _)| dt)
        .filter(|dt| is_safe_calendar_timestamp(*dt));

    let summary = comp
        .property(&ICalendarProperty::Summary)
        .and_then(|e| e.values.first())
        .and_then(ICalendarValue::as_text)
        .unwrap_or_default()
        .to_string();

    let description = comp
        .property(&ICalendarProperty::Description)
        .and_then(|e| e.values.first())
        .and_then(ICalendarValue::as_text)
        .unwrap_or_default()
        .to_string();

    let location = comp
        .property(&ICalendarProperty::Location)
        .and_then(|e| e.values.first())
        .and_then(ICalendarValue::as_text)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string);

    let explicit_conference = extract_explicit_conference_prop(comp);
    let conference_url = explicit_conference
        .or_else(|| extract_conference_url(&[location.as_deref(), Some(description.as_str())]));

    let status = match comp.status() {
        Some(ICalendarStatus::Confirmed) => EventStatus::Confirmed,
        Some(ICalendarStatus::Tentative) => EventStatus::Tentative,
        Some(ICalendarStatus::Cancelled) => EventStatus::Cancelled,
        _ => EventStatus::Confirmed,
    };

    let dtstart_entry = comp
        .property(&ICalendarProperty::Dtstart)
        .ok_or_else(|| IcalError::InvalidDateTime(format!("VEVENT {uid} missing DTSTART")))?;

    let is_all_day = entry_is_date_only(dtstart_entry);
    let (start_utc, event_tz, all_day_start_date) = if is_all_day {
        let date = parse_entry_first_date(dtstart_entry)?;
        if !is_safe_calendar_date(date) {
            return Err(IcalError::InvalidDateTime(format!(
                "VEVENT {uid} DTSTART date out of supported range: {date}"
            )));
        }
        let utc = date
            .and_hms_opt(0, 0, 0)
            .ok_or_else(|| IcalError::InvalidDateTime(date.to_string()))?
            .and_utc();
        (utc, Tz::UTC, Some(date))
    } else {
        let (utc, tz, _) = parse_entry_first_datetime(dtstart_entry, Tz::UTC, vtz_map)?;
        if !is_safe_calendar_timestamp(utc) {
            return Err(IcalError::InvalidDateTime(format!(
                "VEVENT {uid} DTSTART out of supported range: {utc}"
            )));
        }
        (utc, tz, None)
    };

    let (end_utc, all_day_end_date) = if is_all_day {
        let start_date = all_day_start_date.expect("all-day event has start date");
        let end_date = if let Some(dtend_entry) = comp.property(&ICalendarProperty::Dtend) {
            let parsed = parse_entry_first_date(dtend_entry)?;
            if !is_safe_calendar_date(parsed) {
                return Err(IcalError::InvalidDateTime(format!(
                    "VEVENT {uid} DTEND date out of supported range: {parsed}"
                )));
            }
            if parsed > start_date {
                parsed
            } else {
                start_date
                    .checked_add_days(chrono::Days::new(1))
                    .filter(|d| is_safe_calendar_date(*d))
                    .ok_or_else(|| {
                        IcalError::InvalidDateTime(format!("VEVENT {uid} end date overflow"))
                    })?
            }
        } else if let Some(dur_entry) = comp.property(&ICalendarProperty::Duration)
            && let Some(ICalendarValue::Duration(dur)) = dur_entry.values.first()
        {
            if dur.neg {
                return Err(IcalError::InvalidDateTime(format!(
                    "VEVENT {uid} negative duration"
                )));
            }
            let days = i64::from(dur.weeks)
                .checked_mul(7)
                .and_then(|w| w.checked_add(i64::from(dur.days)))
                .ok_or_else(|| {
                    IcalError::InvalidDateTime(format!("VEVENT {uid} duration overflow"))
                })?
                .max(1);
            let days_u64 = u64::try_from(days).map_err(|_| {
                IcalError::InvalidDateTime(format!("VEVENT {uid} duration overflow"))
            })?;
            start_date
                .checked_add_days(chrono::Days::new(days_u64))
                .filter(|d| is_safe_calendar_date(*d))
                .ok_or_else(|| {
                    IcalError::InvalidDateTime(format!("VEVENT {uid} end date overflow"))
                })?
        } else {
            start_date
                .checked_add_days(chrono::Days::new(1))
                .filter(|d| is_safe_calendar_date(*d))
                .ok_or_else(|| {
                    IcalError::InvalidDateTime(format!("VEVENT {uid} end date overflow"))
                })?
        };
        let end_utc = end_date
            .and_hms_opt(0, 0, 0)
            .ok_or_else(|| IcalError::InvalidDateTime(end_date.to_string()))?
            .and_utc();
        (end_utc, Some(end_date))
    } else if let Some(dtend_entry) = comp.property(&ICalendarProperty::Dtend) {
        let (end_utc, _, _) = parse_entry_first_datetime(dtend_entry, event_tz, vtz_map)?;
        if !is_safe_calendar_timestamp(end_utc) {
            return Err(IcalError::InvalidDateTime(format!(
                "VEVENT {uid} DTEND out of supported range: {end_utc}"
            )));
        }
        (end_utc.max(start_utc), None)
    } else if let Some(dur_entry) = comp.property(&ICalendarProperty::Duration)
        && let Some(ICalendarValue::Duration(dur)) = dur_entry.values.first()
    {
        if dur.neg {
            return Err(IcalError::InvalidDateTime(format!(
                "VEVENT {uid} negative duration"
            )));
        }
        let delta = duration_to_chrono(dur)
            .ok_or_else(|| IcalError::InvalidDateTime(format!("VEVENT {uid} duration overflow")))?;
        let end = start_utc
            .checked_add_signed(delta)
            .filter(|dt| is_safe_calendar_timestamp(*dt))
            .ok_or_else(|| IcalError::InvalidDateTime(format!("VEVENT {uid} end time overflow")))?;
        (end.max(start_utc), None)
    } else {
        (start_utc, None)
    };

    let (recurrence_id_utc, recurrence_id_date) =
        if let Some(rec_entry) = comp.property(&ICalendarProperty::RecurrenceId) {
            if entry_is_date_only(rec_entry) {
                let d = parse_entry_first_date(rec_entry)?;
                if !is_safe_calendar_date(d) {
                    return Err(IcalError::InvalidDateTime(format!(
                        "VEVENT {uid} RECURRENCE-ID date out of supported range: {d}"
                    )));
                }
                let utc = d
                    .and_hms_opt(0, 0, 0)
                    .ok_or_else(|| IcalError::InvalidDateTime(d.to_string()))?
                    .and_utc();
                (Some(utc), Some(d))
            } else {
                let (dt, _, _) = parse_entry_first_datetime(rec_entry, event_tz, vtz_map)?;
                if !is_safe_calendar_timestamp(dt) {
                    return Err(IcalError::InvalidDateTime(format!(
                        "VEVENT {uid} RECURRENCE-ID out of supported range: {dt}"
                    )));
                }
                (Some(dt), None)
            }
        } else {
            (None, None)
        };

    let rrule = comp
        .property(&ICalendarProperty::Rrule)
        .and_then(|e| e.values.first())
        .and_then(|v| match v {
            ICalendarValue::RecurrenceRule(rule) => Some(rule.to_string()),
            ICalendarValue::Text(text) => Some(text.clone()),
            _ => None,
        })
        .map(|raw| {
            raw.trim()
                .strip_prefix("RRULE:")
                .or_else(|| raw.trim().strip_prefix("rrule:"))
                .unwrap_or(raw.trim())
                .to_string()
        })
        .filter(|s| !s.is_empty());

    let mut rdates_utc = Vec::new();
    for entry in comp.properties(&ICalendarProperty::Rdate) {
        collect_entry_datetimes(entry, event_tz, vtz_map, &mut rdates_utc);
    }

    let mut exdates_utc = Vec::new();
    for entry in comp.properties(&ICalendarProperty::Exdate) {
        collect_entry_datetimes(entry, event_tz, vtz_map, &mut exdates_utc);
    }

    let organizer = comp
        .property(&ICalendarProperty::Organizer)
        .and_then(|entry| {
            let email = entry.calendar_address()?.trim().to_ascii_lowercase();
            if email.is_empty() {
                return None;
            }
            let cn = entry
                .parameter(&ICalendarParameterName::Cn)
                .and_then(ICalendarParameterValue::as_text)
                .map(str::trim)
                .filter(|s| !s.is_empty());
            Some(EmailAddress::new(cn, email))
        });

    let mut attendees = Vec::new();
    for entry in comp.properties(&ICalendarProperty::Attendee) {
        let Some(raw_addr) = entry.calendar_address() else {
            continue;
        };
        let email = raw_addr.trim().to_ascii_lowercase();
        if email.is_empty() {
            continue;
        }
        let display_name = entry
            .parameter(&ICalendarParameterName::Cn)
            .and_then(ICalendarParameterValue::as_text)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string);
        let partstat = entry
            .parameter(&ICalendarParameterName::Partstat)
            .and_then(ICalendarParameterValue::as_text)
            .and_then(|s| RsvpStatus::from_str(s).ok())
            .unwrap_or(RsvpStatus::NeedsAction);
        let rsvp_requested =
            entry
                .parameter(&ICalendarParameterName::Rsvp)
                .is_some_and(|v| match v {
                    ICalendarParameterValue::Bool(b) => *b,
                    ICalendarParameterValue::Text(t) => t.eq_ignore_ascii_case("TRUE"),
                    _ => false,
                });
        attendees.push(ParsedIcalAttendee {
            email,
            display_name,
            partstat,
            rsvp_requested,
        });
    }

    Ok(ParsedIcalEvent {
        uid,
        recurrence_id_utc,
        recurrence_id_date,
        sequence,
        dtstamp_utc,
        summary,
        description,
        location,
        conference_url,
        start_utc,
        end_utc,
        timezone_iana: event_tz.name().to_string(),
        is_all_day,
        all_day_start_date,
        all_day_end_date,
        rrule,
        rdates_utc,
        exdates_utc,
        status,
        organizer,
        attendees,
    })
}

fn extract_explicit_conference_prop(comp: &ICalendarComponent) -> Option<String> {
    for entry in &comp.entries {
        let is_conf = matches!(entry.name, ICalendarProperty::Conference)
            || matches!(
                &entry.name,
                ICalendarProperty::Other(name)
                    if name.eq_ignore_ascii_case("X-GOOGLE-CONFERENCE")
                        || name.eq_ignore_ascii_case("X-MICROSOFT-SKYPETEAMSMEETINGURL")
            );
        if !is_conf {
            continue;
        }
        for value in &entry.values {
            if let Some(raw) = value.as_text()
                && let Some(safe) = sanitize_meeting_url(raw)
            {
                return Some(safe);
            }
        }
    }
    None
}

fn entry_is_date_only(entry: &ICalendarEntry) -> bool {
    if matches!(
        entry.parameter(&ICalendarParameterName::Value),
        Some(ICalendarParameterValue::Value(ICalendarValueType::Date))
    ) {
        return true;
    }
    matches!(
        entry.values.first(),
        Some(ICalendarValue::PartialDateTime(dt))
            if dt.year.is_some()
                && dt.month.is_some()
                && dt.day.is_some()
                && dt.hour.is_none()
                && dt.minute.is_none()
                && dt.second.is_none()
    )
}

fn parse_entry_first_date(entry: &ICalendarEntry) -> Result<NaiveDate, IcalError> {
    let dt = entry
        .values
        .first()
        .and_then(ICalendarValue::as_partial_date_time)
        .ok_or_else(|| IcalError::InvalidDateTime("expected DATE value".to_string()))?;
    partial_to_naive_date(dt)
}

fn parse_entry_first_datetime(
    entry: &ICalendarEntry,
    default_tz: Tz,
    vtz_map: &HashMap<String, Tz>,
) -> Result<(DateTime<Utc>, Tz, Option<NaiveDate>), IcalError> {
    let dt = entry
        .values
        .first()
        .and_then(ICalendarValue::as_partial_date_time)
        .ok_or_else(|| IcalError::InvalidDateTime("expected DATE-TIME value".to_string()))?;
    let entry_tz = resolve_entry_tz(entry, default_tz, vtz_map);
    let utc = partial_to_utc(dt, entry_tz)?;
    let date_only = (dt.hour.is_none() && dt.minute.is_none() && dt.second.is_none())
        .then(|| partial_to_naive_date(dt).ok())
        .flatten();
    Ok((utc, entry_tz, date_only))
}

fn collect_entry_datetimes(
    entry: &ICalendarEntry,
    default_tz: Tz,
    vtz_map: &HashMap<String, Tz>,
    out: &mut Vec<DateTime<Utc>>,
) {
    let tz = resolve_entry_tz(entry, default_tz, vtz_map);
    for value in &entry.values {
        match value {
            ICalendarValue::PartialDateTime(dt) => {
                if let Ok(utc) = partial_to_utc(dt, tz)
                    && is_safe_calendar_timestamp(utc)
                {
                    out.push(utc);
                }
            }
            ICalendarValue::Period(ICalendarPeriod::Range { start, .. })
            | ICalendarValue::Period(ICalendarPeriod::Duration { start, .. }) => {
                if let Ok(utc) = partial_to_utc(start, tz)
                    && is_safe_calendar_timestamp(utc)
                {
                    out.push(utc);
                }
            }
            _ => {}
        }
    }
}

fn resolve_entry_tz(entry: &ICalendarEntry, default_tz: Tz, vtz_map: &HashMap<String, Tz>) -> Tz {
    let Some(raw_tzid) = entry.tz_id() else {
        return default_tz;
    };
    if let Some(&mapped) = vtz_map.get(raw_tzid) {
        return mapped;
    }
    let lowered = clean_tzid(raw_tzid).to_ascii_lowercase();
    if let Some(&mapped) = vtz_map.get(&lowered) {
        return mapped;
    }
    resolve_timezone(raw_tzid).unwrap_or(default_tz)
}

fn partial_to_naive_date(dt: &PartialDateTime) -> Result<NaiveDate, IcalError> {
    let year = i32::from(
        dt.year
            .ok_or_else(|| IcalError::InvalidDateTime("missing year".to_string()))?,
    );
    let month = u32::from(
        dt.month
            .ok_or_else(|| IcalError::InvalidDateTime("missing month".to_string()))?,
    );
    let day = u32::from(
        dt.day
            .ok_or_else(|| IcalError::InvalidDateTime("missing day".to_string()))?,
    );
    NaiveDate::from_ymd_opt(year, month, day)
        .ok_or_else(|| IcalError::InvalidDateTime(format!("{year:04}-{month:02}-{day:02}")))
}

fn partial_to_utc(dt: &PartialDateTime, tz: Tz) -> Result<DateTime<Utc>, IcalError> {
    let date = partial_to_naive_date(dt)?;
    let hour = u32::from(dt.hour.unwrap_or(0));
    let minute = u32::from(dt.minute.unwrap_or(0));
    let second = u32::from(dt.second.unwrap_or(0));
    let naive = date.and_hms_opt(hour, minute, second).ok_or_else(|| {
        IcalError::InvalidDateTime(format!("{date} {hour:02}:{minute:02}:{second:02}"))
    })?;

    if let Some(tz_hour) = dt.tz_hour {
        let total_secs = i32::from(tz_hour) * 3600 + i32::from(dt.tz_minute.unwrap_or(0)) * 60;
        let signed_secs = if dt.tz_minus { -total_secs } else { total_secs };
        let offset = FixedOffset::east_opt(signed_secs)
            .ok_or_else(|| IcalError::InvalidDateTime(format!("invalid offset {signed_secs}s")))?;
        return Ok(offset
            .from_local_datetime(&naive)
            .single()
            .ok_or_else(|| IcalError::InvalidDateTime(naive.to_string()))?
            .with_timezone(&Utc));
    }

    Ok(resolve_local_datetime(naive, tz))
}

fn resolve_local_datetime(naive: NaiveDateTime, tz: Tz) -> DateTime<Utc> {
    match tz.from_local_datetime(&naive) {
        chrono::LocalResult::Single(dt) => dt.with_timezone(&Utc),
        chrono::LocalResult::Ambiguous(earliest, _) => earliest.with_timezone(&Utc),
        chrono::LocalResult::None => {
            // Preserve offset within DST spring-forward gap by interpreting with pre-transition offset.
            if let Some(shifted_before) = naive.checked_sub_signed(Duration::hours(3))
                && let Some(before) = tz.from_local_datetime(&shifted_before).earliest()
            {
                use chrono::Offset as _;
                let fixed = before.offset().fix();
                if let Some(shifted) = fixed.from_local_datetime(&naive).single() {
                    return shifted.with_timezone(&Utc);
                }
            }
            for mins in 1..=180 {
                if let Some(shifted_after) = naive.checked_add_signed(Duration::minutes(mins))
                    && let Some(dt) = tz.from_local_datetime(&shifted_after).earliest()
                {
                    return dt.with_timezone(&Utc);
                }
            }
            naive.and_utc()
        }
    }
}

fn resolve_local_midnight(date: NaiveDate, tz: Tz) -> DateTime<Utc> {
    let naive = date.and_hms_opt(0, 0, 0).expect("00:00:00 is always valid");
    resolve_local_datetime(naive, tz)
}

fn duration_to_chrono(dur: &ICalendarDuration) -> Option<Duration> {
    let weeks_secs = i64::from(dur.weeks).checked_mul(7 * 86_400)?;
    let days_secs = i64::from(dur.days).checked_mul(86_400)?;
    let hours_secs = i64::from(dur.hours).checked_mul(3600)?;
    let minutes_secs = i64::from(dur.minutes).checked_mul(60)?;
    let total_secs = weeks_secs
        .checked_add(days_secs)?
        .checked_add(hours_secs)?
        .checked_add(minutes_secs)?
        .checked_add(i64::from(dur.seconds))?;
    let signed_secs = if dur.neg {
        total_secs.checked_neg()?
    } else {
        total_secs
    };
    Duration::try_seconds(signed_secs)
}

fn clean_tzid(raw: &str) -> &str {
    raw.trim()
        .trim_matches('"')
        .trim_matches('\'')
        .trim_start_matches("TZID=")
        .trim()
}

fn find_conference_url_in_text(text: &str) -> Option<String> {
    for raw_token in text.split_whitespace() {
        let cleaned = raw_token
            .trim_matches(|ch: char| matches!(ch, '<' | '>' | '(' | ')' | '[' | ']' | '"' | '\''))
            .trim_end_matches(|ch: char| {
                matches!(ch, '.' | ',' | ';' | ':' | '!' | '?' | ')' | '>')
            });
        if !(cleaned.starts_with("https://") || cleaned.starts_with("http://")) {
            continue;
        }
        let Ok(url) = Url::parse(cleaned) else {
            continue;
        };
        let Some(host) = url.host_str() else {
            continue;
        };
        let host_lower = host.to_ascii_lowercase();
        let path_lower = url.path().to_ascii_lowercase();
        let is_meeting = host_lower == "meet.google.com"
            || ((host_lower == "zoom.us" || host_lower.ends_with(".zoom.us"))
                && (path_lower.starts_with("/j/")
                    || path_lower.starts_with("/w/")
                    || path_lower.starts_with("/my/")
                    || path_lower.starts_with("/s/")))
            || host_lower == "teams.microsoft.com"
            || host_lower == "teams.live.com"
            || host_lower == "webex.com"
            || host_lower.ends_with(".webex.com")
            || host_lower == "meet.jit.si"
            || host_lower == "whereby.com"
            || host_lower == "around.co"
            || host_lower.ends_with(".around.co");

        if is_meeting {
            return Some(cleaned.to_string());
        }
    }
    None
}
