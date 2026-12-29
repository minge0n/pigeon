use std::cmp::Ordering;

use chrono::{DateTime, Datelike, Duration, Months, NaiveDate, NaiveTime, Timelike, Utc};
use noon::{TimeInterval, layout_intervals};
use pigeon_core::ical::{Tz, clamp_calendar_range, local_date_time_to_utc, local_day_bounds};
use pigeon_core::model::WorkSchedule;

use crate::bridge::CalendarEventCardVm;
use crate::calendar::CalendarViewMode;
use crate::local_time::local_time;
use crate::preferences::WeekStart;

pub const DAY_MINUTES: i64 = 24 * 60;
pub const SNAP_MINUTES: i64 = 15;
pub const FINE_SNAP_MINUTES: i64 = 5;
pub const MIN_EVENT_MINUTES: i64 = 15;
pub const CLICK_SLOT_MINUTES: i64 = 30;
pub const MIN_VISUAL_MINUTES: i64 = 20;
const EARLIEST_MORNING_MINUTE: i64 = 5 * 60;

pub type EventSpan = (DateTime<Utc>, DateTime<Utc>);

pub fn month_grid_start(date: NaiveDate, week_start: WeekStart) -> NaiveDate {
    week_start.first_day(date.with_day(1).unwrap_or(date))
}

pub fn visible_dates(
    view: CalendarViewMode,
    anchor: NaiveDate,
    schedule: &WorkSchedule,
    week_start: WeekStart,
) -> Vec<NaiveDate> {
    let (first, count) = match view {
        CalendarViewMode::Day => (anchor, 1),
        CalendarViewMode::WorkWeek => {
            return schedule.work_dates_in_week(week_start.first_day(anchor));
        }
        CalendarViewMode::Week => (week_start.first_day(anchor), 7),
        CalendarViewMode::Month => (month_grid_start(anchor, week_start), 42),
    };
    first.iter_days().take(count).collect()
}

pub fn shift_anchor(view: CalendarViewMode, anchor: NaiveDate, steps: i32) -> NaiveDate {
    match view {
        CalendarViewMode::Day => anchor + Duration::days(i64::from(steps)),
        CalendarViewMode::WorkWeek | CalendarViewMode::Week => {
            anchor + Duration::weeks(i64::from(steps))
        }
        CalendarViewMode::Month => {
            let first = anchor.with_day(1).unwrap_or(anchor);
            let months = Months::new(steps.unsigned_abs());
            let shifted = if steps >= 0 {
                first.checked_add_months(months)
            } else {
                first.checked_sub_months(months)
            };
            shifted.unwrap_or(first)
        }
    }
}

pub fn dates_bounds_utc(dates: &[NaiveDate], tz: Tz) -> Option<EventSpan> {
    let first = dates.first()?;
    let last = dates.last()?;
    Some((
        local_day_bounds(*first, tz).0,
        local_day_bounds(*last, tz).1,
    ))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TimedPlacement {
    pub index: usize,
    pub start_min: i64,
    pub end_min: i64,
    pub lane: usize,
    pub lane_count: usize,
}

/// Where an instant sits on the wall clock of `date`: 0 before that day, [`DAY_MINUTES`] after
/// it. The hour labels show wall-clock hours, so this holds on daylight-saving days too.
pub fn day_minute(instant: DateTime<Utc>, date: NaiveDate, tz: Tz) -> i64 {
    let local = local_time(instant, tz);
    match local.date_naive().cmp(&date) {
        Ordering::Less => 0,
        Ordering::Greater => DAY_MINUTES,
        Ordering::Equal => i64::from(local.hour() * 60 + local.minute()),
    }
}

/// The instant at a wall-clock minute counted from midnight of `date`. Minutes outside the day
/// fall on the days around it.
pub fn instant_at(date: NaiveDate, minute: i64, tz: Tz) -> DateTime<Utc> {
    let date = date + Duration::days(minute.div_euclid(DAY_MINUTES));
    let time = NaiveTime::MIN + Duration::minutes(minute.rem_euclid(DAY_MINUTES));
    local_date_time_to_utc(date, time, tz)
}

/// The part of a span that falls on `date`, in wall-clock minutes.
pub fn day_segment(span: EventSpan, date: NaiveDate, tz: Tz) -> Option<(i64, i64)> {
    let (day_start, day_end) = local_day_bounds(date, tz);
    let (start, end) = span;
    if start >= day_end || end <= day_start {
        return None;
    }
    let start_min = day_minute(start, date, tz).min(DAY_MINUTES - MIN_VISUAL_MINUTES);
    let end_min = day_minute(end, date, tz).max(start_min + MIN_VISUAL_MINUTES);
    Some((start_min, end_min))
}

pub fn place_timed_events(spans: &[EventSpan], day: NaiveDate, tz: Tz) -> Vec<TimedPlacement> {
    let intervals: Vec<TimeInterval> = spans
        .iter()
        .enumerate()
        .filter_map(|(index, span)| {
            let (start_min, end_min) = day_segment(*span, day, tz)?;
            Some(TimeInterval {
                id: index.to_string(),
                start_min,
                end_min,
            })
        })
        .collect();

    layout_intervals(&intervals, 0, DAY_MINUTES, 0.0)
        .into_iter()
        .filter_map(|placed| {
            Some(TimedPlacement {
                index: placed.id.parse().ok()?,
                start_min: placed.start_min,
                end_min: placed.end_min,
                lane: placed.lane,
                lane_count: placed.lane_count,
            })
        })
        .collect()
}

pub fn snap_step(is_fine: bool) -> i64 {
    if is_fine {
        FINE_SNAP_MINUTES
    } else {
        SNAP_MINUTES
    }
}

fn snap_down(minute: i64, step: i64) -> i64 {
    minute.clamp(0, DAY_MINUTES - 1).div_euclid(step) * step
}

fn snap_nearest(minute: i64, step: i64) -> i64 {
    (minute + step / 2).div_euclid(step) * step
}

/// The slot between a press at `anchor_min` and the pointer. A press without a drag selects
/// `click_minutes` from the half hour it is in.
pub fn slot_selection(
    anchor_min: i64,
    current_min: i64,
    step: i64,
    click_minutes: i64,
) -> (i64, i64) {
    let anchor = snap_down(anchor_min, step);
    let current = snap_down(current_min, step);
    if anchor == current {
        let click_step = if step < SNAP_MINUTES {
            step
        } else {
            CLICK_SLOT_MINUTES
        };
        let start = snap_down(anchor_min, click_step).min(DAY_MINUTES - click_minutes);
        return (start, start + click_minutes);
    }
    let start = anchor.min(current).min(DAY_MINUTES - MIN_EVENT_MINUTES);
    let end = (anchor.max(current) + step).max(start + MIN_EVENT_MINUTES);
    (start, end.min(DAY_MINUTES))
}

/// Follows a pointer that moved by `delta_min`. Small moves keep the minute as it is, so
/// dragging an event sideways never changes its time.
pub fn dragged_minute(origin_min: i64, delta_min: i64, step: i64) -> i64 {
    if delta_min.abs() * 2 < step {
        origin_min
    } else {
        snap_nearest(origin_min + delta_min, step)
    }
}

/// Moves an event by a pointer distance and keeps its length. An event grabbed on its first day
/// stays on the day under the pointer; one grabbed after midnight can cross it again.
pub fn moved_span(
    span: EventSpan,
    (grabbed_date, pointer_date): (NaiveDate, NaiveDate),
    delta_min: i64,
    step: i64,
    tz: Tz,
) -> EventSpan {
    let (start, end) = clamp_calendar_range(span.0, span.1);
    let start_date = local_time(start, tz).date_naive();
    let day_delta = (pointer_date - grabbed_date).num_days();
    let mut start_min = dragged_minute(day_minute(start, start_date, tz), delta_min, step);
    if start_date == grabbed_date {
        start_min = start_min.clamp(0, DAY_MINUTES - step);
    }
    let moved = instant_at(start_date + Duration::days(day_delta), start_min, tz);
    (moved, moved + (end - start))
}

/// Moves the end of an event that is drawn on `date`.
pub fn resized_span(
    span: EventSpan,
    date: NaiveDate,
    delta_min: i64,
    step: i64,
    tz: Tz,
) -> EventSpan {
    let (start, end) = clamp_calendar_range(span.0, span.1);
    let end_min = dragged_minute(day_minute(end, date, tz), delta_min, step).min(DAY_MINUTES);
    let earliest_end = start + Duration::minutes(MIN_EVENT_MINUTES);
    (start, instant_at(date, end_min, tz).max(earliest_end))
}

/// First visible minute when the calendar opens: an hour before work, or earlier when now or a
/// morning event would be hidden above it. Late in the day the grid opens an hour before now
/// instead.
pub fn opening_minute(
    schedule: &WorkSchedule,
    now_min: Option<i64>,
    first_event_min: Option<i64>,
    visible_minutes: i64,
) -> i64 {
    let hour_before_now = now_min.map(|now| (now - 60).max(0));
    let hour_before_work = (i64::from(schedule.work_day_start_hour) - 1).max(0) * 60;
    let morning_event = first_event_min.filter(|start| *start >= EARLIEST_MORNING_MINUTE);
    let opening = [hour_before_now, morning_event]
        .into_iter()
        .flatten()
        .fold(hour_before_work, i64::min);
    match (now_min, hour_before_now) {
        (Some(now), Some(hour_before_now)) if now > opening + visible_minutes => hour_before_now,
        _ => opening,
    }
}

pub fn conflict_partners(spans: &[EventSpan]) -> Vec<Option<usize>> {
    spans
        .iter()
        .enumerate()
        .map(|(index, (start, end))| {
            spans
                .iter()
                .enumerate()
                .position(|(other, (other_start, other_end))| {
                    other != index && start < other_end && other_start < end
                })
        })
        .collect()
}

/// First and last local dates the event touches.
pub fn event_dates(event: &CalendarEventCardVm, tz: Tz) -> (NaiveDate, NaiveDate) {
    let (start, end) = clamp_calendar_range(event.start_utc, event.end_utc);
    let last_instant = (end - Duration::seconds(1)).max(start);
    (
        local_time(start, tz).date_naive(),
        local_time(last_instant, tz).date_naive(),
    )
}

pub fn fills_whole_days(event: &CalendarEventCardVm) -> bool {
    event.is_all_day || event.end_utc - event.start_utc >= Duration::days(1)
}

/// Whether an event is drawn as one bar across the days it touches, instead of a line on its day.
pub fn covers_several_days(event: &CalendarEventCardVm, tz: Tz) -> bool {
    let (first, last) = event_dates(event, tz);
    first != last
}

pub fn format_time_range(start: DateTime<Utc>, end: DateTime<Utc>, tz: Tz) -> String {
    format!(
        "{} – {}",
        local_time(start, tz).format("%H:%M"),
        local_time(end, tz).format("%H:%M")
    )
}

pub fn format_event_span(
    start: DateTime<Utc>,
    end: DateTime<Utc>,
    is_all_day: bool,
    tz: Tz,
) -> String {
    let local_start = local_time(start, tz);
    let local_end = local_time(end, tz);
    if is_all_day {
        let last_day = (local_end - Duration::seconds(1)).date_naive();
        let first = local_start.format("%a, %b %-d");
        return if last_day > local_start.date_naive() {
            format!("{first} – {} · All day", last_day.format("%a, %b %-d"))
        } else {
            format!("{first} · All day")
        };
    }
    if local_start.date_naive() == local_end.date_naive() {
        format!(
            "{} · {}",
            local_start.format("%a, %b %-d"),
            format_time_range(start, end, tz)
        )
    } else {
        format!(
            "{} – {}",
            local_start.format("%a, %b %-d %H:%M"),
            local_end.format("%a, %b %-d %H:%M")
        )
    }
}

pub fn range_label(
    view: CalendarViewMode,
    anchor: NaiveDate,
    schedule: &WorkSchedule,
    week_start: WeekStart,
) -> String {
    match view {
        CalendarViewMode::Day => anchor.format("%A, %B %-d, %Y").to_string(),
        CalendarViewMode::Month => anchor.format("%B %Y").to_string(),
        CalendarViewMode::WorkWeek | CalendarViewMode::Week => {
            let dates = visible_dates(view, anchor, schedule, week_start);
            let (Some(first), Some(last)) = (dates.first(), dates.last()) else {
                return anchor.format("%B %Y").to_string();
            };
            if first == last {
                first.format("%B %-d, %Y").to_string()
            } else if first.month() == last.month() {
                format!("{} – {}", first.format("%B %-d"), last.format("%-d, %Y"))
            } else {
                format!("{} – {}", first.format("%b %-d"), last.format("%b %-d, %Y"))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    fn date(y: i32, m: u32, d: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(y, m, d).expect("valid date")
    }

    #[test]
    fn overlapping_events_share_a_day_in_separate_lanes() {
        let at = |hour, minute| Utc.with_ymd_and_hms(2026, 12, 24, hour, minute, 0).unwrap();
        let spans = [
            (at(9, 0), at(10, 0)),
            (at(9, 30), at(10, 30)),
            (at(13, 0), at(14, 0)),
        ];
        let placed = place_timed_events(&spans, date(2026, 12, 24), Tz::UTC);
        let lane = |index| {
            placed
                .iter()
                .find(|entry| entry.index == index)
                .map(|entry| (entry.lane, entry.lane_count))
                .expect("event placed")
        };
        assert_ne!(lane(0).0, lane(1).0);
        assert_eq!(lane(0).1, 2);
        assert_eq!(lane(2), (0, 1));
        assert_eq!(conflict_partners(&spans), [Some(1), Some(0), None]);
    }

    #[test]
    fn a_dragged_slot_snaps_to_quarter_hours_or_to_five_minutes_with_option() {
        let slot_selection =
            |anchor, current, step| super::slot_selection(anchor, current, step, 45);
        assert_eq!(slot_selection(600, 652, 15), (600, 660));
        assert_eq!(
            slot_selection(652, 600, 15),
            (600, 660),
            "upward drags select the same"
        );
        assert_eq!(
            slot_selection(617, 617, 15),
            (600, 645),
            "a click selects the default length"
        );
        assert_eq!(slot_selection(603, 652, 5), (600, 655));
        assert_eq!(slot_selection(617, 617, 5), (615, 660));
        assert_eq!(
            slot_selection(600, 606, 5),
            (600, 615),
            "never under a quarter hour"
        );
        assert_eq!(
            slot_selection(1430, 1439, 5),
            (1425, 1440),
            "never past midnight"
        );
    }

    #[test]
    fn dragging_moves_an_event_across_days_and_keeps_its_length() {
        let seoul = Tz::Asia__Seoul;
        let at = |day, minute| instant_at(date(2026, 12, day), minute, seoul);
        let event = (at(22, 9 * 60 + 10), at(22, 10 * 60));
        let grabbed = date(2026, 12, 22);
        let moved = |days, minutes, step| {
            let pointer = grabbed + Duration::days(days);
            moved_span(event, (grabbed, pointer), minutes, step, seoul)
        };

        assert_eq!(
            moved(0, 62, 15),
            (at(22, 10 * 60 + 15), at(22, 11 * 60 + 5))
        );
        assert_eq!(moved(0, 62, 5), (at(22, 10 * 60 + 10), at(22, 11 * 60)));
        assert_eq!(
            moved(2, 3, 15),
            (at(24, 9 * 60 + 10), at(24, 10 * 60)),
            "a sideways drag keeps the odd minute"
        );
        assert_eq!(moved(0, -900, 15).0, at(22, 0), "stops at midnight");

        let overnight = (at(22, 23 * 60), at(23, 60));
        let next_day = date(2026, 12, 23);
        assert_eq!(
            moved_span(overnight, (next_day, next_day), 120, 15, seoul).0,
            at(23, 60),
            "the part after midnight drags the whole event"
        );
    }

    #[test]
    fn a_move_over_a_clock_change_keeps_the_wall_clock_time() {
        let new_york = Tz::America__New_York;
        let saturday = date(2026, 3, 7);
        let event = (
            instant_at(saturday, 9 * 60, new_york),
            instant_at(saturday, 10 * 60, new_york),
        );
        let sunday = date(2026, 3, 8);
        let moved = moved_span(event, (saturday, sunday), 0, 15, new_york);
        assert_eq!(moved.0, instant_at(sunday, 9 * 60, new_york));
        assert_eq!(moved.0 - event.0, Duration::hours(23));
        assert_eq!(day_segment(moved, sunday, new_york), Some((540, 600)));
    }

    #[test]
    fn resizing_stops_at_a_quarter_hour_and_at_midnight() {
        let day = date(2026, 12, 22);
        let at = |minute| instant_at(day, minute, Tz::UTC);
        let event = (at(600), at(660));
        let end_after = |delta, step| resized_span(event, day, delta, step, Tz::UTC).1;
        assert_eq!(end_after(40, 15), at(705));
        assert_eq!(end_after(41, 5), at(700));
        assert_eq!(end_after(-200, 15), at(615));
        assert_eq!(end_after(5000, 15), at(DAY_MINUTES));
    }

    #[test]
    fn the_grid_opens_at_the_start_of_the_working_day() {
        let opening_minute = |now, first_event, visible| {
            super::opening_minute(&WorkSchedule::default(), now, first_event, visible)
        };
        assert_eq!(opening_minute(None, None, 600), 480);
        assert_eq!(opening_minute(Some(600), Some(570), 600), 480);
        assert_eq!(
            opening_minute(Some(400), None, 600),
            340,
            "an hour before now"
        );
        assert_eq!(
            opening_minute(None, Some(390), 600),
            390,
            "the first morning event"
        );
        assert_eq!(
            opening_minute(None, Some(30), 600),
            480,
            "not a night event"
        );
        assert_eq!(
            opening_minute(Some(1300), None, 600),
            1240,
            "now stays in view"
        );
    }

    #[test]
    fn a_work_week_shows_only_the_days_that_are_worked() {
        let mut schedule = WorkSchedule {
            work_days: [true, false, true, true, false, true, false],
            ..WorkSchedule::default()
        };
        let week_start = WeekStart::Monday;
        let anchor = date(2026, 12, 25);
        let dates = visible_dates(CalendarViewMode::WorkWeek, anchor, &schedule, week_start);
        assert_eq!(dates, [21, 23, 24, 26].map(|day| date(2026, 12, day)));
        assert_eq!(
            range_label(CalendarViewMode::WorkWeek, anchor, &schedule, week_start),
            "December 21 – 26, 2026"
        );

        schedule.work_days = [false, false, true, false, false, false, false];
        assert_eq!(
            range_label(CalendarViewMode::WorkWeek, anchor, &schedule, week_start),
            "December 23, 2026"
        );
    }

    #[test]
    fn weeks_and_months_start_on_the_chosen_day() {
        let schedule = WorkSchedule::default();
        let first =
            |view, week_start| visible_dates(view, date(2026, 12, 25), &schedule, week_start)[0];
        let (sunday, monday) = (WeekStart::Sunday, WeekStart::Monday);
        assert_eq!(first(CalendarViewMode::Week, sunday), date(2026, 12, 20));
        assert_eq!(first(CalendarViewMode::Week, monday), date(2026, 12, 21));
        assert_eq!(first(CalendarViewMode::Month, sunday), date(2026, 11, 29));
        assert_eq!(first(CalendarViewMode::Month, monday), date(2026, 11, 30));
        assert_eq!(
            first(CalendarViewMode::WorkWeek, sunday),
            date(2026, 12, 21)
        );
    }

    #[test]
    fn times_beyond_the_calendar_stay_on_its_last_day_and_keep_their_order() {
        let (first, last) = (DateTime::<Utc>::MIN_UTC, DateTime::<Utc>::MAX_UTC);
        let today = date(2026, 12, 30);
        for tz in [Tz::Asia__Seoul, Tz::Pacific__Kiritimati, Tz::Etc__GMTPlus12] {
            assert_eq!(
                day_segment((first, last), today, tz),
                Some((0, DAY_MINUTES))
            );
            let (start, end) = moved_span((first, last), (today, today), 60, 15, tz);
            assert!(start <= end, "{tz}");
            let (start, end) = resized_span((first, last), today, 60, 15, tz);
            assert!(start <= end, "{tz}");
            for is_all_day in [false, true] {
                let span = format_event_span(first, last, is_all_day, tz);
                assert!(span.contains(" – "), "{tz}: {span}");
            }
        }
    }

    #[test]
    fn month_paging_from_the_31st_lands_in_the_next_month() {
        assert_eq!(
            shift_anchor(CalendarViewMode::Month, date(2027, 1, 31), 1),
            date(2027, 2, 1)
        );
    }
}
