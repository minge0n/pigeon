//! Clicks next to the events: they close what is open, and only a double-click starts an event.

#[path = "support/calendar.rs"]
mod harness;

use chrono::{Duration, Utc};
use gpui::{
    Modifiers, MouseButton, MouseDownEvent, MouseUpEvent, Pixels, Point, TestAppContext, point, px,
    size,
};
use harness::windows::{click, only_window, windows_of};
use harness::{Calendar, span};
use pigeon_ui::{EventEditorWindow, EventViewerWindow, MailUiBackend};

/// An empty part of each grid that a click can hit, and the key that shows it.
const EMPTY_PARTS: [(&str, &str); 3] = [("3", "day-column"), ("3", "all-day"), ("4", "month-cell")];

impl Calendar<'_> {
    /// A point on Saturday, which has no events.
    fn empty_point(&mut self, part: &str) -> Point<Pixels> {
        let saturday = self.day(5);
        let bounds = self.bounds(format!("{part}-{saturday}"));
        point(bounds.center().x, bounds.bottom() - px(6.0))
    }

    fn press_second_time(&mut self, position: Point<Pixels>) {
        self.cx.simulate_event(MouseDownEvent {
            button: MouseButton::Left,
            position,
            modifiers: Modifiers::none(),
            click_count: 2,
            first_mouse: false,
        });
    }

    fn release_second_time(&mut self, position: Point<Pixels>) {
        self.cx.simulate_event(MouseUpEvent {
            button: MouseButton::Left,
            position,
            modifiers: Modifiers::none(),
            click_count: 2,
        });
    }

    fn details(&mut self) -> Option<String> {
        self.redraw();
        self.workspace.read_with(self.cx, |workspace, cx| {
            let details = workspace.event_popover()?.read(cx);
            Some(details.event().summary.clone())
        })
    }

    fn add_two_events(&mut self) -> (Point<Pixels>, Point<Pixels>) {
        for (day, summary) in [(1, "First"), (4, "Second")] {
            let start = self.at(day, 13, 0);
            self.add_event(summary, start, 60);
        }
        (self.grid_point(1, 13, 20), self.grid_point(4, 13, 20))
    }
}

#[gpui::test]
fn a_click_on_an_empty_part_closes_details_and_starts_nothing(cx: &mut TestAppContext) {
    let mut calendar = Calendar::open(cx);
    calendar.add_two_events();
    let event_id = calendar.only("First").event_id;
    let tuesday = calendar.day(1);
    for (view, part) in EMPTY_PARTS {
        calendar.keys(view);
        let event = match view {
            "4" => calendar.bounds(format!("event-line-{event_id}")),
            _ => calendar.bounds(format!("event-card-{event_id}-{tuesday}")),
        };
        let empty = calendar.empty_point(part);

        calendar.click(event.center());
        assert_eq!(calendar.details().as_deref(), Some("First"), "{part}");
        calendar.click(empty);
        assert_eq!(calendar.details(), None, "{part}");
        assert!(!calendar.is_editing(), "{part}");

        calendar.click(event.center());
        assert!(calendar.details().is_some(), "{part}");
        calendar.double_click(empty);
        assert_eq!(calendar.details(), None, "{part}");
        assert!(
            !calendar.is_editing(),
            "{part}: the first press only closes"
        );
    }
}

#[gpui::test]
fn a_click_on_an_empty_part_closes_an_editor_and_starts_no_other(cx: &mut TestAppContext) {
    let mut calendar = Calendar::open(cx);
    let (first, _) = calendar.add_two_events();
    for (view, part) in EMPTY_PARTS {
        calendar.keys(view);
        let empty = calendar.empty_point(part);
        calendar.keys("secondary-shift-n");
        assert_eq!(calendar.editors(), 1, "{part}");
        calendar.click(empty);
        assert_eq!(calendar.editors(), 0, "{part}");

        calendar.keys("secondary-shift-n");
        calendar.double_click(empty);
        assert_eq!(calendar.editors(), 0, "{part}: the first press only closes");
    }

    calendar.keys("3");
    calendar.edit(first);
    let empty = calendar.empty_point("day-column");
    calendar.click(empty);
    assert_eq!(calendar.editors(), 0, "an event that exists");

    calendar.keys("secondary-shift-n");
    calendar.click_on("event-reminder");
    calendar.click(empty);
    assert_eq!(calendar.editors(), 0, "also while a list is open in it");

    calendar.click(first);
    calendar.cx.simulate_keystrokes("secondary-shift-n");
    assert_eq!(calendar.editors(), 1);
    assert!(calendar.details().is_some());
    calendar.click(empty);
    assert_eq!(calendar.details(), None);
    assert_eq!(calendar.editors(), 0, "together with open details");
}

#[gpui::test]
fn one_click_leads_from_what_is_open_to_another_event(cx: &mut TestAppContext) {
    let mut calendar = Calendar::open(cx);
    let (first, second) = calendar.add_two_events();
    calendar.click(first);
    assert_eq!(calendar.details().as_deref(), Some("First"));
    calendar.click(second);
    assert_eq!(calendar.details().as_deref(), Some("Second"));
    calendar.click(second);
    assert_eq!(calendar.details().as_deref(), Some("Second"));

    calendar.keys("escape secondary-shift-n");
    assert!(calendar.is_editing());
    calendar.click(first);
    assert_eq!(calendar.details().as_deref(), Some("First"));
    assert!(!calendar.is_editing());
}

#[gpui::test]
fn only_a_double_click_starts_an_event_on_an_empty_part(cx: &mut TestAppContext) {
    let mut calendar = Calendar::open(cx);
    for (view, part) in EMPTY_PARTS {
        calendar.keys(view);
        let empty = calendar.empty_point(part);
        calendar.click(empty);
        calendar.redraw();
        assert!(!calendar.is_editing(), "{part}");
        calendar.drag(empty, empty + point(px(2.0), px(-2.0)), Modifiers::none());
        assert!(!calendar.is_editing(), "{part}: the pointer hardly moved");

        calendar.double_click(empty);
        assert_eq!(calendar.editors(), 1, "{part}");
        calendar.keys("escape");
        assert!(!calendar.is_editing());
    }
}

#[gpui::test]
fn clicks_inside_details_and_editors_leave_them_open(cx: &mut TestAppContext) {
    let mut calendar = Calendar::open(cx);
    let (first, _) = calendar.add_two_events();
    calendar.click(first);
    calendar.redraw();
    calendar.click_on("event-when");
    assert_eq!(calendar.details().as_deref(), Some("First"));

    calendar.keys("escape secondary-shift-n");
    let (_, mut editor) = only_window::<EventEditorWindow>(calendar.cx);
    click(&mut editor, "event-all-day-switch");
    assert!(calendar.is_editing());
}

#[gpui::test]
fn a_click_next_to_an_editor_asks_before_it_drops_typed_text(cx: &mut TestAppContext) {
    let mut calendar = Calendar::open(cx);
    calendar.keys("secondary-shift-n");
    calendar.type_text("Half a thought");
    let empty = calendar.empty_point("day-column");
    for _ in 0..2 {
        calendar.click(empty);
        calendar.redraw();
        assert_eq!(calendar.editors(), 1);
        calendar.bounds("event-discard-question".to_string());
    }
    calendar.click_on("event-keep-editing");
    calendar.redraw();
    calendar.type_text(", now whole");
    calendar.keys("secondary-enter");
    assert_eq!(calendar.shown("Half a thought, now whole").len(), 1);
}

#[gpui::test]
fn a_double_click_on_a_free_slot_can_still_be_dragged_longer(cx: &mut TestAppContext) {
    let mut calendar = Calendar::open(cx);
    let (from, to) = (calendar.grid_point(5, 9, 5), calendar.grid_point(5, 10, 40));
    calendar.click(from);
    calendar.press_second_time(from);
    calendar.drag_over(to, Modifiers::none());
    calendar.release_second_time(to);
    calendar.redraw();
    assert_eq!(calendar.editors(), 1);
    calendar.type_text("Stretch");
    calendar.keys("secondary-enter");
    assert_eq!(calendar.spans("Stretch"), [span("Sat 09:00", "Sat 10:45")]);
}

#[gpui::test]
fn a_double_click_opens_an_event_after_its_details_faded_in(cx: &mut TestAppContext) {
    let mut calendar = Calendar::open(cx);
    let (first, _) = calendar.add_two_events();
    let whole_pixels = first.map(|length| length.round());
    for drift in [px(-1.0), px(0.0), px(2.0)] {
        calendar.click(whole_pixels);
        assert!(calendar.details().is_some());
        let drifted = whole_pixels + point(drift, drift);
        calendar.press_second_time(drifted);
        calendar.release_second_time(drifted);
        let viewers = windows_of::<EventViewerWindow>(calendar.cx);
        assert_eq!(viewers.len(), 1, "the pointer drifted by {drift}");
        assert_eq!(calendar.details(), None);
        viewers[0]
            .update(calendar.cx, |_, window, _| window.remove_window())
            .expect("the viewer is open");
    }
}

#[gpui::test]
fn a_click_on_an_empty_part_closes_the_event_menu_and_the_list_of_a_day(cx: &mut TestAppContext) {
    let mut calendar = Calendar::open(cx);
    let (first, _) = calendar.add_two_events();
    let empty = calendar.empty_point("day-column");
    calendar.right_click(first);
    calendar.redraw();
    calendar.bounds("event-menu".to_string());
    calendar.double_click(empty);
    assert!(calendar.find("event-menu".to_string()).is_none());
    assert!(!calendar.is_editing());

    let tuesday = calendar.day(1);
    for hour in 8..18 {
        let start = calendar.at(1, hour, 0);
        calendar.add_event("Meeting", start, 30);
    }
    calendar.keys("4");
    calendar.cx.simulate_resize(size(px(1200.0), px(700.0)));
    calendar.redraw();
    let empty = calendar.empty_point("month-cell");
    calendar.click_on(&format!("month-more-{tuesday}"));
    calendar.redraw();
    calendar.bounds("day-list".to_string());
    calendar.double_click(empty);
    assert!(calendar.find("day-list".to_string()).is_none());
    assert!(!calendar.is_editing());
}

#[gpui::test]
fn over_mail_a_click_next_to_details_only_closes_them(cx: &mut TestAppContext) {
    let mut calendar = Calendar::open(cx);
    let start = Utc::now() - Duration::minutes(5);
    calendar.add_event("Running call", start, 60);
    calendar.keys("secondary-1 secondary-shift-d");
    calendar
        .cx
        .executor()
        .advance_clock(std::time::Duration::from_millis(500));
    calendar.redraw();
    let around_now = (start - Duration::hours(1), start + Duration::hours(1));
    let event_id = calendar
        .backend
        .list_calendar_occurrences(around_now.0, around_now.1, true)
        .into_iter()
        .find(|event| event.summary == "Running call")
        .expect("the event was added")
        .event_id;
    calendar.click_on(&format!("my-day-{event_id}"));
    assert_eq!(calendar.details().as_deref(), Some("Running call"));
    let selected = |calendar: &mut Calendar| {
        calendar.workspace.read_with(calendar.cx, |workspace, _| {
            workspace.selected_detail().map(|it| it.summary.id)
        })
    };
    let before = selected(&mut calendar);
    calendar.click(point(px(400.0), px(400.0)));
    assert_eq!(calendar.details(), None);
    assert_eq!(selected(&mut calendar), before);
}
