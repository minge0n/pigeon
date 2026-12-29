//! Where the calendar draws its events, shading and controls.

#[path = "support/calendar.rs"]
mod harness;

use chrono::{Datelike, Duration, Weekday};
use gpui::{Bounds, Modifiers, Pixels, TestAppContext, px, size};
use harness::{Calendar, PIXELS_PER_HOUR, span};
use pigeon_ui::calendar::CalendarViewMode;
use pigeon_ui::{MailUiBackend, Preferences};

fn near(left: Pixels, right: Pixels) -> bool {
    (left - right).abs() <= px(1.5)
}

fn hours(count: f32) -> Pixels {
    px(count * PIXELS_PER_HOUR)
}

impl Calendar<'_> {
    fn add_days(&mut self, summary: &str, first: i64, end: i64) {
        let (first, end) = (self.day(first), self.day(end));
        let midnight = |day: chrono::NaiveDate| day.and_time(chrono::NaiveTime::MIN).and_utc();
        self.add(summary, midnight(first), midnight(end), |request| {
            request.is_all_day = true
        });
    }

    fn line(&mut self, summary: &str) -> Bounds<Pixels> {
        let event_id = self.only(summary).event_id;
        self.bounds(format!("event-line-{event_id}"))
    }

    fn view(&mut self) -> CalendarViewMode {
        self.workspace
            .read_with(self.cx, |ws, _| ws.calendar().view)
    }
}

#[gpui::test]
async fn an_event_over_several_days_is_one_bar_without_seams(cx: &mut TestAppContext) {
    let mut calendar = Calendar::open(cx);
    calendar.add_days("Offsite", 1, 4);
    calendar.add_days("Holiday", 3, 5);
    calendar.add_days("Errand", 4, 5);

    let (tuesday, thursday) = (calendar.day(1), calendar.day(3));
    let first = calendar.bounds(format!("day-column-{tuesday}"));
    let last = calendar.bounds(format!("day-column-{thursday}"));
    let offsite = calendar.line("Offsite");
    let holiday = calendar.line("Holiday");
    let errand = calendar.line("Errand");
    let strip = calendar.bounds("all-day-strip".to_string());
    assert!((offsite.left() - first.left()).abs() < px(6.0));
    assert!((offsite.right() - last.right()).abs() < px(6.0));
    assert!(holiday.top() >= offsite.bottom(), "they meet on Thursday");
    assert_eq!(errand.top(), offsite.top(), "a free lane is used again");
    assert!(strip.bottom() >= holiday.bottom(), "the strip makes room");
}

#[gpui::test]
async fn a_month_bar_goes_on_in_the_next_week_up_to_the_edges(cx: &mut TestAppContext) {
    let mut calendar = Calendar::open(cx);
    calendar.add_days("Winter break", 5, 9);
    let start = calendar.at(4, 16, 0);
    let end = calendar.at(8, 11, 0);
    calendar.add("Migration", start, end, |_| {});
    calendar.keys("4");

    let (sunday, monday) = (calendar.day(6), calendar.day(7));
    let week_end = calendar.bounds(format!("month-cell-{sunday}"));
    let week_start = calendar.bounds(format!("month-cell-{monday}"));
    let mut lanes = Vec::new();
    for summary in ["Winter break", "Migration"] {
        let event_id = calendar.only(summary).event_id;
        let before = calendar.bounds(format!("event-line-{event_id}"));
        let after = calendar.bounds(format!("event-line-{event_id}-{monday}"));
        assert!(near(before.right(), week_end.right()), "{summary}");
        assert!(near(after.left(), week_start.left()), "{summary}");
        assert!(after.top() > week_end.bottom(), "{summary}");
        lanes.push((before.top(), after.top()));
    }
    assert!(lanes[0].0 != lanes[1].0 && lanes[0].1 != lanes[1].1);
}

#[gpui::test]
async fn a_night_event_is_cut_at_midnight_without_a_gap(cx: &mut TestAppContext) {
    let mut calendar = Calendar::open(cx);
    let (start, end) = (calendar.at(2, 22, 30), calendar.at(3, 1, 30));
    calendar.add("Night deploy", start, end, |_| {});
    let event_id = calendar.only("Night deploy").event_id;
    let (wednesday, thursday) = (calendar.day(2), calendar.day(3));
    let evening = calendar.bounds(format!("event-card-{event_id}-{wednesday}"));
    let morning = calendar.bounds(format!("event-card-{event_id}-{thursday}"));
    let column = calendar.bounds(format!("day-column-{wednesday}"));
    let next_column = calendar.bounds(format!("day-column-{thursday}"));
    assert!(near(evening.top(), column.top() + hours(22.5)));
    assert!(near(evening.bottom(), column.top() + hours(24.0)));
    assert!(near(morning.top(), next_column.top()));
    assert!(near(morning.size.height, hours(1.5)));
}

#[gpui::test]
async fn work_week_and_shading_follow_the_working_hours(cx: &mut TestAppContext) {
    let mut calendar = Calendar::open(cx);
    let shown = |calendar: &mut Calendar| -> Vec<Weekday> {
        let days: Vec<_> = (0..7).map(|offset| calendar.day(offset)).collect();
        days.into_iter()
            .filter(|day| calendar.find(format!("day-column-{day}")).is_some())
            .map(|day| day.weekday())
            .collect()
    };
    let monday = calendar.day(0);
    let saturday = calendar.day(5);
    let morning = calendar.bounds(format!("off-hours-{monday}-0"));
    let evening = calendar.bounds(format!("off-hours-{monday}-1"));
    let column = calendar.bounds(format!("day-column-{monday}"));
    assert!(near(morning.bottom(), column.top() + hours(9.0)));
    assert!(near(evening.top(), column.top() + hours(18.0)));
    assert!(near(evening.bottom(), column.top() + hours(24.0)));
    assert!(
        calendar.find(format!("off-hours-{saturday}-0")).is_none(),
        "a day off is shaded as a whole"
    );

    calendar.keys("2");
    assert_eq!(calendar.view(), CalendarViewMode::WorkWeek);
    assert_eq!(
        shown(&mut calendar),
        [
            Weekday::Mon,
            Weekday::Tue,
            Weekday::Wed,
            Weekday::Thu,
            Weekday::Fri
        ]
    );

    calendar.cx.update(|_, cx| {
        Preferences::update(cx, |preferences| {
            let schedule = &mut preferences.work_schedule;
            schedule.work_days = [true, true, true, true, false, false, false];
            schedule.work_day_start_hour = 7;
            schedule.work_day_end_hour = 16;
        })
    });
    calendar.redraw();
    assert_eq!(
        shown(&mut calendar),
        [Weekday::Mon, Weekday::Tue, Weekday::Wed, Weekday::Thu]
    );
    let morning = calendar.bounds(format!("off-hours-{monday}-0"));
    assert!(near(morning.size.height, hours(7.0)));
}

#[gpui::test]
async fn more_events_than_fit_open_in_a_list_of_the_day(cx: &mut TestAppContext) {
    let mut calendar = Calendar::open(cx);
    for hour in 8..18 {
        let start = calendar.at(1, hour, 0);
        calendar.add_event(&format!("Meeting {hour}"), start, 30);
    }
    calendar.keys("4");
    calendar.cx.simulate_resize(size(px(1200.0), px(700.0)));
    calendar.redraw();
    let last = calendar.only("Meeting 17").event_id;
    assert!(calendar.find(format!("event-line-{last}")).is_none());

    let tuesday = calendar.day(1);
    calendar.click_on(&format!("month-more-{tuesday}"));
    calendar.redraw();
    let list = calendar.bounds("day-list".to_string());
    let window = calendar.cx.update(|window, _| window.viewport_size());
    assert!(list.bottom() <= window.height && list.right() <= window.width);
    for hour in 8..18 {
        let event_id = calendar.only(&format!("Meeting {hour}")).event_id;
        calendar.bounds(format!("day-list-{event_id}"));
    }
    assert!(!calendar.is_editing());
    calendar.keys("escape");
    assert!(calendar.find("day-list".to_string()).is_none());

    calendar.click_on(&format!("month-more-{tuesday}"));
    let first = calendar.only("Meeting 8").event_id;
    calendar.redraw();
    calendar.click_on(&format!("day-list-{first}"));
    calendar.redraw();
    assert!(
        calendar.find("event-popover".to_string()).is_some(),
        "an entry opens its event"
    );
}

#[gpui::test]
async fn a_day_of_the_small_month_has_a_dot_per_calendar_up_to_three(cx: &mut TestAppContext) {
    let mut calendar = Calendar::open(cx);
    let days: Vec<_> = (0..7).map(|offset| calendar.day(offset)).collect();
    let day = days
        .into_iter()
        .find(|day| calendar.find(format!("mini-dot-{day}-0")).is_none())
        .expect("a free day in the next week");
    let offset = (day - calendar.monday).num_days();
    let start = calendar.at(offset, 9, 0);
    calendar.add_event("One", start, 30);
    calendar.add_event("Another in the same calendar", start, 30);
    let dot = calendar.bounds(format!("mini-dot-{day}-0"));
    assert_eq!(dot.size, size(px(4.0), px(4.0)));
    assert!(calendar.find(format!("mini-dot-{day}-1")).is_none());

    let mut colors: Vec<u32> = Vec::new();
    for target in calendar.backend.calendars() {
        if !target.is_writable {
            continue;
        }
        colors.push(target.color_hex);
        calendar.add("More", start, start + Duration::hours(1), |request| {
            request.account_id = target.account_id;
            request.calendar_id = target.id;
        });
    }
    colors.sort_unstable();
    colors.dedup();
    let dots = (0..6)
        .filter(|index| calendar.find(format!("mini-dot-{day}-{index}")).is_some())
        .count();
    assert_eq!(dots, colors.len().min(3));
}

#[gpui::test]
async fn paging_buttons_stay_under_the_pointer(cx: &mut TestAppContext) {
    let mut calendar = Calendar::open(cx);
    for view in ["1", "2", "3", "4"] {
        calendar.keys(view);
        let controls = [
            "calendar-prev",
            "calendar-next",
            "calendar-range",
            "calendar-today",
        ];
        let places: Vec<_> = controls.map(|id| calendar.bounds(id.to_string())).to_vec();
        assert!(places[0].right() <= places[1].left());
        assert!(places[1].right() <= places[2].left());
        assert!(places[2].right() <= places[3].left());
        let anchor = |calendar: &mut Calendar| {
            calendar
                .workspace
                .read_with(calendar.cx, |ws, _| ws.calendar().anchor)
        };
        let start = anchor(&mut calendar);
        for _ in 0..12 {
            calendar.click(places[1].center());
            calendar.redraw();
            let now: Vec<_> = controls.map(|id| calendar.bounds(id.to_string())).to_vec();
            assert_eq!(now, places, "view {view}");
        }
        assert!(anchor(&mut calendar) > start);
        calendar.click(places[3].center());
        calendar.redraw();
    }
}

#[gpui::test]
async fn dragging_over_days_starts_an_event_for_all_of_them(cx: &mut TestAppContext) {
    let mut calendar = Calendar::open(cx);
    let (tuesday, thursday) = (calendar.day(1), calendar.day(3));
    let from = calendar.bounds(format!("all-day-{tuesday}")).center();
    let to = calendar.bounds(format!("all-day-{thursday}")).center();
    calendar.drag(from, to, Modifiers::none());
    assert!(calendar.is_editing());
    calendar.type_text("Conference");
    calendar.keys("secondary-enter");
    assert_eq!(
        calendar.spans("Conference"),
        [span("Tue 00:00", "Fri 00:00")]
    );

    calendar.keys("4");
    let (monday, friday) = (calendar.day(7), calendar.day(4));
    let lower = |bounds: Bounds<Pixels>| gpui::point(bounds.center().x, bounds.bottom() - px(4.0));
    let from = lower(calendar.bounds(format!("month-cell-{monday}")));
    let to = lower(calendar.bounds(format!("month-cell-{friday}")));
    calendar.drag(from, to, Modifiers::none());
    calendar.type_text("Backwards");
    calendar.keys("secondary-enter");
    let event = calendar.only("Backwards");
    assert!(event.is_all_day);
    assert_eq!(
        calendar.spans("Backwards"),
        [span("Fri 00:00", "Tue 00:00")]
    );
}
