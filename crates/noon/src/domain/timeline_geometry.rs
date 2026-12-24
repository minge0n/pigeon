use serde::{Deserialize, Serialize};

use crate::utils::dates::{
    DAY_MINUTES, add_days, format_relative_ko, format_short_ko, format_time_ko,
    format_time_range_ko, from_day, to_day, to_minutes,
};

pub const ZOOM_STOPS: [f32; 12] = [
    24.0, 36.0, 56.0, 88.0, 140.0, 220.0, 360.0, 576.0, 960.0, 1440.0, 2160.0, 2880.0,
];
pub const MIN_SCALE: f32 = ZOOM_STOPS[0];
pub const MAX_SCALE: f32 = ZOOM_STOPS[ZOOM_STOPS.len() - 1];
pub const DEFAULT_SCALE: f32 = 36.0;
pub const HOUR_SCALE: f32 = 300.0;

pub fn clamp_scale(scale: f32) -> f32 {
    scale.clamp(MIN_SCALE, MAX_SCALE)
}

pub fn step_scale(scale: f32, dir: i8) -> f32 {
    if dir > 0 {
        ZOOM_STOPS
            .iter()
            .copied()
            .find(|&z| z > scale * 1.02)
            .unwrap_or(MAX_SCALE)
    } else {
        ZOOM_STOPS
            .iter()
            .rev()
            .copied()
            .find(|&z| z < scale / 1.02)
            .unwrap_or(MIN_SCALE)
    }
}

pub fn snap_minutes(scale: f32) -> i64 {
    let ppm = scale / DAY_MINUTES as f32;
    if 15.0 * ppm >= 10.0 {
        15
    } else if 30.0 * ppm >= 10.0 {
        30
    } else {
        60
    }
}

pub fn hour_step(scale: f32) -> u32 {
    let per_hour = scale / 24.0;
    [1, 2, 3, 6, 12]
        .into_iter()
        .find(|&h| (h as f32) * per_hour >= 44.0)
        .unwrap_or(12)
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct TimelineSpan {
    pub start_date: Option<String>,
    pub due_date: Option<String>,
    pub start_time: Option<String>,
    pub due_time: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum TimelineDragMode {
    Move,
    Start,
    End,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DaySpan {
    pub start: String,
    pub end: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClockSpan {
    pub start_min: i64,
    pub end_min: i64,
}

pub fn day_span(span: &TimelineSpan) -> Option<DaySpan> {
    let start = span.start_date.as_ref().or(span.due_date.as_ref())?;
    let end = span.due_date.as_ref().or(span.start_date.as_ref())?;
    Some(DaySpan {
        start: start.clone(),
        end: end.clone(),
    })
}

pub fn has_time(span: &TimelineSpan) -> bool {
    (span.start_date.is_some() && span.start_time.is_some())
        || (span.due_date.is_some() && span.due_time.is_some())
}

fn at_minutes(date: &str, minutes: i64) -> Option<i64> {
    Some(to_day(date)? * DAY_MINUTES + minutes)
}

fn split_minutes(index: i64) -> (String, String) {
    let day = index.div_euclid(DAY_MINUTES);
    let m = index.rem_euclid(DAY_MINUTES);
    (from_day(day), format!("{:02}:{:02}", m / 60, m % 60))
}

pub fn clock_span(span: &TimelineSpan) -> Option<ClockSpan> {
    let sp = day_span(span)?;
    let st = match (&span.start_date, &span.start_time) {
        (Some(_), Some(t)) => to_minutes(t),
        _ => None,
    };
    let dt = match (&span.due_date, &span.due_time) {
        (Some(_), Some(t)) => to_minutes(t),
        _ => None,
    };

    let mut a = at_minutes(&sp.start, st.unwrap_or(0))?;
    let mut b = at_minutes(&sp.end, dt.unwrap_or(DAY_MINUTES))?;
    if sp.start == sp.end {
        if st.is_some() && dt.is_none() {
            b = (a + 60).min(at_minutes(&sp.end, DAY_MINUTES)?);
        }
        if st.is_none() && dt.is_some() {
            a = (b - 60).max(at_minutes(&sp.start, 0)?);
        }
    }
    if b - a < 15 {
        b = a + 15;
    }
    Some(ClockSpan {
        start_min: a,
        end_min: b,
    })
}

pub fn next_by_days(
    span: &TimelineSpan,
    mode: TimelineDragMode,
    delta_days: i64,
) -> Option<TimelineSpan> {
    let sp = day_span(span)?;
    match mode {
        TimelineDragMode::Move => Some(TimelineSpan {
            start_date: span
                .start_date
                .as_deref()
                .and_then(|d| add_days(d, delta_days)),
            due_date: span
                .due_date
                .as_deref()
                .and_then(|d| add_days(d, delta_days)),
            start_time: None,
            due_time: None,
        }),
        TimelineDragMode::End => {
            let shifted = add_days(&sp.end, delta_days)?;
            let end = if shifted < sp.start {
                sp.start.clone()
            } else {
                shifted
            };
            let start_date = span
                .start_date
                .clone()
                .or_else(|| span.due_date.as_ref().map(|_| sp.start.clone()));
            Some(TimelineSpan {
                start_date,
                due_date: Some(end),
                start_time: None,
                due_time: None,
            })
        }
        TimelineDragMode::Start => {
            let shifted = add_days(&sp.start, delta_days)?;
            let start = if shifted > sp.end {
                sp.end.clone()
            } else {
                shifted
            };
            Some(TimelineSpan {
                start_date: Some(start),
                due_date: span.due_date.clone().or(Some(sp.end)),
                start_time: None,
                due_time: None,
            })
        }
    }
}

pub fn next_by_minutes(
    span: &TimelineSpan,
    mode: TimelineDragMode,
    delta_minutes: i64,
    snap: i64,
) -> Option<TimelineSpan> {
    let st = match (&span.start_date, &span.start_time) {
        (Some(d), Some(t)) => at_minutes(d, to_minutes(t)?),
        _ => None,
    };
    let dt = match (&span.due_date, &span.due_time) {
        (Some(d), Some(t)) => at_minutes(d, to_minutes(t)?),
        _ => None,
    };
    let days = (delta_minutes as f64 / DAY_MINUTES as f64).round() as i64;

    match mode {
        TimelineDragMode::Move => {
            if st.is_none() && dt.is_none() {
                return next_by_days(span, TimelineDragMode::Move, days);
            }
            let anchor = st.or(dt)?;
            let day_shift =
                (anchor + delta_minutes).div_euclid(DAY_MINUTES) - anchor.div_euclid(DAY_MINUTES);
            let mut out = TimelineSpan {
                start_date: span.start_date.clone(),
                due_date: span.due_date.clone(),
                start_time: None,
                due_time: None,
            };
            if let Some(s_min) = st {
                let (d, t) = split_minutes(s_min + delta_minutes);
                out.start_date = Some(d);
                out.start_time = Some(t);
            } else if let Some(sd) = span.start_date.as_deref() {
                out.start_date = add_days(sd, day_shift);
            }
            if let Some(d_min) = dt {
                let (d, t) = split_minutes(d_min + delta_minutes);
                out.due_date = Some(d);
                out.due_time = Some(t);
            } else if let Some(dd) = span.due_date.as_deref() {
                out.due_date = add_days(dd, day_shift);
            }
            Some(out)
        }
        TimelineDragMode::End => {
            let Some(d_min) = dt else {
                return next_by_days(span, TimelineDragMode::End, days);
            };
            let floor = match &span.start_date {
                Some(sd) => st.or_else(|| at_minutes(sd, 0))? + snap,
                None => i64::MIN,
            };
            let (d, t) = split_minutes((d_min + delta_minutes).max(floor));
            Some(TimelineSpan {
                start_date: span.start_date.clone(),
                due_date: Some(d),
                start_time: None,
                due_time: Some(t),
            })
        }
        TimelineDragMode::Start => {
            let Some(s_min) = st else {
                return next_by_days(span, TimelineDragMode::Start, days);
            };
            let ceil = match &span.due_date {
                Some(dd) => dt.or_else(|| at_minutes(dd, DAY_MINUTES))? - snap,
                None => i64::MAX,
            };
            let (d, t) = split_minutes((s_min + delta_minutes).min(ceil));
            Some(TimelineSpan {
                start_date: Some(d),
                start_time: Some(t),
                due_date: span.due_date.clone(),
                due_time: None,
            })
        }
    }
}

pub fn apply_span(base: &TimelineSpan, next: &TimelineSpan) -> TimelineSpan {
    TimelineSpan {
        start_date: next.start_date.clone(),
        due_date: next.due_date.clone(),
        start_time: if next.start_date.is_some() {
            next.start_time.clone().or_else(|| base.start_time.clone())
        } else {
            None
        },
        due_time: if next.due_date.is_some() {
            next.due_time.clone().or_else(|| base.due_time.clone())
        } else {
            None
        },
    }
}

fn with_time(label: String, time: Option<&str>) -> String {
    match time {
        Some(t) => format!("{label} {}", format_time_ko(t)),
        None => label,
    }
}

pub fn span_label(span: &TimelineSpan, today: &str) -> Option<String> {
    let s = span.start_date.as_deref();
    let d = span.due_date.as_deref();
    let st = s.and(span.start_time.as_deref());
    let dt = d.and(span.due_time.as_deref());

    if let (Some(sd), Some(dd)) = (s, d) {
        if sd != dd {
            if sd <= today && dd >= today {
                return Some(format!(
                    "{}까지",
                    with_time(format_relative_ko(dd, today), dt)
                ));
            }
            return Some(format!(
                "{} – {}",
                format_short_ko(sd),
                with_time(format_short_ko(dd), dt)
            ));
        }
        if let (Some(st_v), Some(dt_v)) = (st, dt) {
            return Some(format!(
                "{} {}",
                format_relative_ko(dd, today),
                format_time_range_ko(st_v, dt_v)
            ));
        }
        if let Some(st_v) = st {
            return Some(format!(
                "{}부터",
                with_time(format_relative_ko(dd, today), Some(st_v))
            ));
        }
    }

    let one = d.or(s)?;
    let time = if d.is_some() { dt } else { st };
    Some(with_time(format_relative_ko(one, today), time))
}

pub fn days_label(sp: &DaySpan) -> String {
    if sp.start == sp.end {
        return format_short_ko(&sp.start);
    }
    let md = |d: &str| {
        let month: u32 = d.get(5..7).and_then(|v| v.parse().ok()).unwrap_or(0);
        let day: u32 = d.get(8..10).and_then(|v| v.parse().ok()).unwrap_or(0);
        format!("{month}/{day}")
    };
    format!("{} – {}", md(&sp.start), md(&sp.end))
}

pub fn bar_time(span: &TimelineSpan) -> Option<String> {
    let strip_leading_zero = |v: &str| v.strip_prefix('0').unwrap_or(v).to_string();
    if span.start_date.is_some()
        && let Some(st) = span.start_time.as_deref()
    {
        return Some(strip_leading_zero(st));
    }
    if span.due_date.is_some()
        && let Some(dt) = span.due_time.as_deref()
    {
        return Some(format!("~{}", strip_leading_zero(dt)));
    }
    None
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TimeInterval {
    pub id: String,
    pub start_min: i64,
    pub end_min: i64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PlacedInterval {
    pub id: String,
    pub start_min: i64,
    pub end_min: i64,
    pub cluster_id: usize,
    pub lane: usize,
    pub lane_count: usize,
    pub start_frac: f32,
    pub span_frac: f32,
    pub left_px: f32,
    pub width_px: f32,
}

pub fn layout_intervals(
    intervals: &[TimeInterval],
    range_start_min: i64,
    range_end_min: i64,
    total_width_px: f32,
) -> Vec<PlacedInterval> {
    if intervals.is_empty() {
        return Vec::new();
    }

    let range_len = (range_end_min - range_start_min).max(1) as f32;
    let width_px = total_width_px.max(0.0);

    let mut sorted: Vec<TimeInterval> = intervals
        .iter()
        .cloned()
        .map(|mut item| {
            if item.end_min <= item.start_min {
                item.end_min = item.start_min + 1;
            }
            item
        })
        .collect();
    sorted.sort_by(|a, b| {
        a.start_min
            .cmp(&b.start_min)
            .then_with(|| a.end_min.cmp(&b.end_min))
            .then_with(|| a.id.cmp(&b.id))
    });

    let mut clusters: Vec<Vec<TimeInterval>> = Vec::new();
    let mut current_cluster: Vec<TimeInterval> = Vec::new();
    let mut cluster_end = i64::MIN;

    for item in sorted {
        if current_cluster.is_empty() {
            cluster_end = item.end_min;
            current_cluster.push(item);
        } else if item.start_min < cluster_end {
            cluster_end = cluster_end.max(item.end_min);
            current_cluster.push(item);
        } else {
            clusters.push(current_cluster);
            cluster_end = item.end_min;
            current_cluster = vec![item];
        }
    }
    if !current_cluster.is_empty() {
        clusters.push(current_cluster);
    }

    let mut placed = Vec::with_capacity(intervals.len());
    for (cluster_id, cluster) in clusters.into_iter().enumerate() {
        let mut lane_ends: Vec<i64> = Vec::new();
        let mut assigned: Vec<(TimeInterval, usize)> = Vec::with_capacity(cluster.len());

        for item in cluster {
            let lane = if let Some(existing) = lane_ends
                .iter()
                .position(|&end_time| end_time <= item.start_min)
            {
                lane_ends[existing] = item.end_min;
                existing
            } else {
                lane_ends.push(item.end_min);
                lane_ends.len() - 1
            };
            assigned.push((item, lane));
        }

        let lane_count = lane_ends.len().max(1);
        for (item, lane) in assigned {
            let clamped_start = item.start_min.clamp(range_start_min, range_end_min);
            let clamped_end = item.end_min.clamp(clamped_start, range_end_min);
            let start_frac = (clamped_start - range_start_min) as f32 / range_len;
            let span_frac = (clamped_end - clamped_start) as f32 / range_len;
            placed.push(PlacedInterval {
                id: item.id,
                start_min: item.start_min,
                end_min: item.end_min,
                cluster_id,
                lane,
                lane_count,
                start_frac,
                span_frac,
                left_px: start_frac * width_px,
                width_px: span_frac * width_px,
            });
        }
    }

    placed
}
