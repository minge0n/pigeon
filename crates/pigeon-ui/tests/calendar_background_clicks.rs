//! Clicks next to the events: what they close, and what they open.

#[path = "support/calendar.rs"]
mod harness;

use chrono::{Duration, Utc};
use gpui::{
    Modifiers, MouseButton, MouseDownEvent, MouseUpEvent, Pixels, Point, TestAppContext, point, px,
};
use harness::Calendar;
use harness::windows::windows_of;
use pigeon_ui::{EventViewerWindow, MailUiBackend};

impl Calendar<'_> {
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
fn one_click_leads_from_what_is_open_to_another_event(cx: &mut TestAppContext) {
    let mut calendar = Calendar::open(cx);
    let (first, second) = calendar.add_two_events();
    calendar.click(first);
    assert_eq!(calendar.details().as_deref(), Some("First"));
    calendar.click(second);
    assert_eq!(calendar.details().as_deref(), Some("Second"));
    calendar.click(second);
    assert_eq!(calendar.details().as_deref(), Some("Second"));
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
fn over_mail_a_click_next_to_details_only_closes_them(cx: &mut TestAppContext) {
    let mut calendar = Calendar::open(cx);
    let start = Utc::now() - Duration::minutes(5);
    calendar.add_event("Running call", start, 60);
    calendar.keys("cmd-1 cmd-shift-d");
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
