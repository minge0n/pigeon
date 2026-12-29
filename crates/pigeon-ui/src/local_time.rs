use chrono::{DateTime, Utc};
use pigeon_core::ical::{Tz, clamp_calendar_timestamp};

/// The wall clock of `tz` at `instant`. Mail and calendars name times that chrono can hold only in
/// UTC, and reading their local date would panic. Those become the nearest time that is safe.
pub(crate) fn local_time(instant: DateTime<Utc>, tz: Tz) -> DateTime<Tz> {
    clamp_calendar_timestamp(instant).with_timezone(&tz)
}
