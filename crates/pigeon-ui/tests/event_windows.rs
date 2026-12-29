//! Events in windows of their own: the editor, and the viewer.

#[path = "support/calendar.rs"]
mod harness;

use chrono::Duration;
use gpui::{TestAppContext, VisualTestContext};
use harness::windows::{click, only_window, shows, windows_of};
use harness::{Calendar, span};
use pigeon_core::model::RsvpStatus;
use pigeon_ui::{EventEditorWindow, EventViewerWindow};

impl Calendar<'_> {
    fn viewer(&mut self) -> VisualTestContext {
        only_window::<EventViewerWindow>(self.cx).1
    }

    fn viewers(&mut self) -> usize {
        windows_of::<EventViewerWindow>(self.cx).len()
    }
}

#[gpui::test]
fn a_click_shows_an_event_and_two_open_it_in_one_window(cx: &mut TestAppContext) {
    let mut calendar = Calendar::open(cx);
    let start = calendar.at(1, 13, 0);
    calendar.add_event("Design review", start, 60);
    let card = calendar.grid_point(1, 13, 20);
    calendar.click(card);
    calendar.redraw();
    for part in ["event-popover", "event-when", "event-calendar-pill"] {
        assert!(shows(calendar.cx, part), "{part}");
    }
    assert_eq!((calendar.viewers(), calendar.editors()), (0, 0));
    calendar.click_on("event-popover-open");
    assert_eq!(calendar.viewers(), 1);
    assert!(!shows(calendar.cx, "event-popover"));

    calendar.double_click(card);
    calendar.cx.simulate_keystrokes("secondary-o");
    calendar.right_click(card);
    calendar.cx.simulate_keystrokes("down down enter");
    assert_eq!(calendar.viewers(), 1, "every way leads to the same window");
    let title = calendar.viewer().window_title();
    assert_eq!(title.as_deref(), Some("Design review"));
}

#[gpui::test]
fn a_viewer_hands_edits_to_the_editor_and_follows_them(cx: &mut TestAppContext) {
    let mut calendar = Calendar::open(cx);
    let start = calendar.at(1, 13, 0);
    calendar.add_event("Design review", start, 60);
    let card = calendar.grid_point(1, 13, 20);
    calendar.double_click(card);
    let mut viewer = calendar.viewer();
    click(&mut viewer, "event-viewer-edit");
    click(&mut viewer, "event-viewer-edit");
    let (_, mut editor) = only_window::<EventEditorWindow>(calendar.cx);
    editor.simulate_keystrokes("secondary-a");
    editor.simulate_input("Design sync");
    editor.simulate_keystrokes("tab tab secondary-a");
    editor.simulate_input("15:00");
    editor.simulate_keystrokes("secondary-enter");
    assert_eq!(calendar.editors(), 0);
    assert_eq!(
        calendar.spans("Design sync"),
        [span("Tue 15:00", "Tue 16:00")]
    );
    assert_eq!(viewer.window_title().as_deref(), Some("Design sync"));

    click(&mut viewer, "event-viewer-delete");
    assert_eq!(calendar.viewers(), 0);
    assert!(calendar.shown("Design sync").is_empty());
    calendar.cx.simulate_keystrokes("secondary-z");
    assert_eq!(calendar.shown("Design sync").len(), 1);
}

#[gpui::test]
fn deleting_from_a_series_asks_how_much_of_it(cx: &mut TestAppContext) {
    let mut calendar = Calendar::open(cx);
    let start = calendar.at(0, 13, 0);
    calendar.add("Lab hours", start, start + Duration::hours(1), |request| {
        request.rrule = Some("FREQ=DAILY;COUNT=3".to_string());
    });
    let tuesday = calendar.grid_point(1, 13, 20);
    calendar.double_click(tuesday);
    let mut viewer = calendar.viewer();
    click(&mut viewer, "event-viewer-delete");
    assert!(shows(&mut viewer, "scope-following-events"));
    viewer.simulate_keystrokes("escape");
    assert_eq!(calendar.viewers(), 1, "Escape only takes the question back");
    assert_eq!(calendar.shown("Lab hours").len(), 3);
    click(&mut viewer, "event-viewer-delete");
    click(&mut viewer, "scope-this-event");
    assert_eq!(calendar.shown("Lab hours").len(), 2);
}

#[gpui::test]
fn an_invitation_is_joined_and_answered_in_its_viewer(cx: &mut TestAppContext) {
    let mut calendar = Calendar::open(cx);
    let standup = calendar.shown("Daily Engineering Standup")[0].clone();
    let card = calendar.grid_point(0, 10, 10);
    calendar.double_click(card);
    let mut viewer = calendar.viewer();
    assert!(shows(&mut viewer, "event-guests"));
    click(&mut viewer, "event-details-join");
    assert_eq!(calendar.cx.cx.opened_url(), standup.conference_url);
    click(&mut viewer, "details-maybe");
    assert_eq!(
        calendar.shown("Daily Engineering Standup")[0].self_rsvp,
        Some(RsvpStatus::Tentative)
    );
}
