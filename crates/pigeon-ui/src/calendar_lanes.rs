use std::cmp::Reverse;

use chrono::NaiveDate;

/// The first and the last day an event touches.
pub(crate) type DayRange = (NaiveDate, NaiveDate);

/// One unbroken stretch of an event across neighboring columns of a row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Stretch {
    pub index: usize,
    pub first_column: usize,
    pub last_column: usize,
    pub lane: usize,
    pub starts_before: bool,
    pub ends_after: bool,
}

impl Stretch {
    pub fn width(&self) -> usize {
        self.last_column - self.first_column + 1
    }

    fn covers(&self, column: usize) -> bool {
        (self.first_column..=self.last_column).contains(&column)
    }
}

/// Gives every event of a row one lane for all the columns it covers. Events over several days go
/// first, earlier and then longer ones above, and single days fill the lanes that stay free.
/// `columns` are the dates on screen, in order. They can leave out days between them.
pub(crate) fn pack_lanes(ranges: &[DayRange], columns: &[NaiveDate]) -> Vec<Stretch> {
    let mut order: Vec<usize> = (0..ranges.len()).collect();
    order.sort_by_key(|&index| {
        let (first, last) = ranges[index];
        (first == last, first, Reverse(last), index)
    });

    let mut taken: Vec<Vec<bool>> = Vec::new();
    let mut stretches = Vec::with_capacity(ranges.len());
    for index in order {
        let (first, last) = ranges[index];
        let is_covered = |date: &NaiveDate| (first..=last).contains(date);
        let (Some(first_column), Some(last_column)) = (
            columns.iter().position(is_covered),
            columns.iter().rposition(is_covered),
        ) else {
            continue;
        };
        let covered = first_column..=last_column;
        let lane = taken
            .iter()
            .position(|lane| covered.clone().all(|column| !lane[column]))
            .unwrap_or_else(|| {
                taken.push(vec![false; columns.len()]);
                taken.len() - 1
            });
        for column in covered {
            taken[lane][column] = true;
        }
        stretches.push(Stretch {
            index,
            first_column,
            last_column,
            lane,
            starts_before: first < columns[first_column],
            ends_after: last > columns[last_column],
        });
    }
    stretches
}

pub(crate) fn lane_count(stretches: &[Stretch]) -> usize {
    stretches
        .iter()
        .map(|stretch| stretch.lane + 1)
        .max()
        .unwrap_or(0)
}

/// What fits into a row that has room for `capacity` lines.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct FittedLanes {
    pub shown: Vec<Stretch>,
    /// How many events each column leaves out. A column that leaves some out keeps its last line
    /// free to say so.
    pub hidden: Vec<usize>,
}

pub(crate) fn fit_lanes(
    stretches: Vec<Stretch>,
    column_count: usize,
    capacity: usize,
) -> FittedLanes {
    let overflows: Vec<bool> = (0..column_count)
        .map(|column| {
            stretches
                .iter()
                .any(|stretch| stretch.lane >= capacity && stretch.covers(column))
        })
        .collect();
    let fits = |stretch: &Stretch| {
        let lines_left = capacity.saturating_sub(stretch.lane);
        lines_left > 1
            || lines_left == 1
                && !(stretch.first_column..=stretch.last_column).any(|column| overflows[column])
    };
    let (shown, left_out): (Vec<_>, Vec<_>) = stretches.into_iter().partition(fits);
    let hidden = (0..column_count)
        .map(|column| {
            left_out
                .iter()
                .filter(|stretch| stretch.covers(column))
                .count()
        })
        .collect();
    FittedLanes { shown, hidden }
}

#[cfg(test)]
mod tests {
    use chrono::Duration;
    use proptest::prelude::*;

    use super::*;

    fn monday() -> NaiveDate {
        NaiveDate::from_ymd_opt(2026, 12, 21).expect("valid date")
    }

    fn week() -> Vec<NaiveDate> {
        monday().iter_days().take(7).collect()
    }

    /// Days counted from Monday, first and last included.
    fn days(first: i64, last: i64) -> DayRange {
        (
            monday() + Duration::days(first),
            monday() + Duration::days(last),
        )
    }

    fn lanes_of(ranges: &[DayRange], columns: &[NaiveDate]) -> Vec<Option<usize>> {
        let stretches = pack_lanes(ranges, columns);
        (0..ranges.len())
            .map(|index| {
                let stretch = stretches.iter().find(|stretch| stretch.index == index)?;
                Some(stretch.lane)
            })
            .collect()
    }

    #[test]
    fn long_events_keep_one_lane_and_single_days_fill_the_gaps() {
        let ranges = [
            days(3, 3),
            days(1, 3),
            days(0, 2),
            days(1, 1),
            days(4, 6),
            days(1, 5),
        ];
        assert_eq!(
            lanes_of(&ranges, &week()),
            [Some(0), Some(2), Some(0), Some(3), Some(0), Some(1)],
            "Monday to Wednesday, then the longer of two that start on Tuesday"
        );
    }

    #[test]
    fn a_stretch_is_open_where_the_event_goes_on_outside_the_week() {
        let stretch = pack_lanes(&[days(-2, 9)], &week())[0];
        assert_eq!((stretch.first_column, stretch.last_column), (0, 6));
        assert!(stretch.starts_before && stretch.ends_after);

        let stretch = pack_lanes(&[days(2, 6)], &week())[0];
        assert_eq!((stretch.first_column, stretch.width()), (2, 5));
        assert!(!stretch.starts_before && !stretch.ends_after);
        assert!(pack_lanes(&[days(7, 8)], &week()).is_empty());
    }

    #[test]
    fn a_work_week_with_gaps_shows_an_event_across_its_columns() {
        let columns: Vec<NaiveDate> = [0, 2, 4].map(|day| monday() + Duration::days(day)).to_vec();
        let stretches = pack_lanes(&[days(1, 4), days(3, 3)], &columns);
        assert_eq!(stretches.len(), 1, "Thursday is not on screen");
        assert_eq!(
            (stretches[0].first_column, stretches[0].last_column),
            (1, 2)
        );
        assert!(stretches[0].starts_before, "it started on hidden Tuesday");
    }

    #[test]
    fn a_full_day_counts_what_it_leaves_out() {
        let ranges = [days(0, 3), days(0, 1), days(0, 0), days(0, 0), days(3, 3)];
        let fitted = fit_lanes(pack_lanes(&ranges, &week()), 7, 2);
        let shown: Vec<usize> = fitted.shown.iter().map(|stretch| stretch.index).collect();
        assert_eq!(shown, [0, 4]);
        assert_eq!(
            fitted.hidden,
            [3, 1, 0, 0, 0, 0, 0],
            "the second bar makes room on Monday, so Tuesday counts it too"
        );

        let everything = fit_lanes(pack_lanes(&ranges, &week()), 7, 4);
        assert_eq!(everything.shown.len(), ranges.len());
        assert_eq!(everything.hidden, [0; 7]);
    }

    proptest! {
        #[test]
        fn no_two_events_ever_share_a_place(
            spans in prop::collection::vec((-4_i64..10, 0_i64..9), 0..24),
            capacity in 1_usize..6,
        ) {
            let ranges: Vec<DayRange> = spans
                .iter()
                .map(|(first, length)| days(*first, first + length))
                .collect();
            let stretches = pack_lanes(&ranges, &week());
            for (position, one) in stretches.iter().enumerate() {
                for other in &stretches[position + 1..] {
                    let overlap = (0..7).any(|column| one.covers(column) && other.covers(column));
                    prop_assert!(one.lane != other.lane || !overlap, "{one:?} {other:?}");
                }
            }

            let fitted = fit_lanes(stretches.clone(), 7, capacity);
            for column in 0..7 {
                let here = |list: &[Stretch]| list.iter().filter(|it| it.covers(column)).count();
                prop_assert_eq!(here(&fitted.shown) + fitted.hidden[column], here(&stretches));
                let lines = fitted.shown.iter().filter(|it| it.covers(column)).map(|it| it.lane + 1);
                let last_line = capacity - usize::from(fitted.hidden[column] > 0);
                prop_assert!(lines.max().unwrap_or(0) <= last_line);
            }
        }
    }
}
