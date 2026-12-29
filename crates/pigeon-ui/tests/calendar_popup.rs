//! The event editor window: how it opens, what it asks before it closes, and what it saves.

#[path = "support/calendar.rs"]
mod harness;

use gpui::{TestAppContext, point, px, size};
use harness::{Calendar, span};
use pigeon_core::model::RsvpStatus;
use pigeon_ui::{Preferences, ReminderChoice};

impl Calendar<'_> {
    fn is_asking_to_discard(&mut self) -> bool {
        self.find("event-discard-question".to_string()).is_some()
    }
}

#[gpui::test]
async fn save_stays_in_reach_in_the_smallest_window(cx: &mut TestAppContext) {
    let mut calendar = Calendar::open(cx);
    for smallest in [size(px(540.0), px(620.0)), size(px(460.0), px(500.0))] {
        calendar.keys("secondary-shift-n");
        let mut editor = calendar.front();
        editor.simulate_resize(smallest);
        let window = gpui::Bounds::new(point(px(0.0), px(0.0)), smallest);
        for control in ["event-save", "event-all-day-switch", "event-length"] {
            let bounds = editor.debug_bounds(control).expect(control);
            assert!(
                bounds.right() <= window.right(),
                "{control} at {smallest:?}"
            );
        }
        let save = editor.debug_bounds("event-save").expect("Save");
        assert!(window.contains(&save.center()));
        calendar.keys("escape");
        assert!(
            !calendar.is_editing(),
            "nothing was typed, so nothing is asked"
        );
    }
}

#[gpui::test]
async fn a_double_click_on_a_free_slot_opens_one_editor(cx: &mut TestAppContext) {
    let mut calendar = Calendar::open(cx);
    let slot = calendar.grid_point(2, 14, 5);
    calendar.double_click(slot);
    assert_eq!(calendar.editors(), 1);
    calendar.type_text("Pairing");
    calendar.keys("tab secondary-enter");
    assert!(!calendar.is_editing());
    assert_eq!(calendar.spans("Pairing"), [span("Wed 14:00", "Wed 15:00")]);

    let card = calendar.grid_point(2, 14, 10);
    calendar.edit(card);
    calendar.replace_text("Pairing with Bob");
    calendar.keys("secondary-enter");
    assert_eq!(calendar.shown("Pairing").len(), 0);
    assert_eq!(calendar.shown("Pairing with Bob").len(), 1);
}

#[gpui::test]
async fn unsaved_changes_are_never_lost_without_a_question(cx: &mut TestAppContext) {
    let mut calendar = Calendar::open(cx);
    calendar.keys("secondary-shift-n");
    calendar.type_text("Half a thought");
    calendar.keys("secondary-w");
    assert!(calendar.is_editing() && calendar.is_asking_to_discard());
    calendar.keys("escape");
    assert!(calendar.is_editing(), "Escape takes the question back");
    assert!(!calendar.is_asking_to_discard());

    calendar.click_on("event-cancel");
    calendar.redraw();
    assert!(calendar.is_asking_to_discard());
    calendar.click_on("event-keep-editing");
    calendar.redraw();
    calendar.type_text(", now whole");
    assert!(
        !calendar.front().simulate_close(),
        "the red button asks too"
    );
    calendar.redraw();
    assert!(calendar.is_asking_to_discard());
    calendar.click_on("event-discard");
    calendar.redraw();
    assert!(!calendar.is_editing());
    assert_eq!(calendar.uploads(), 0);
}

#[gpui::test]
async fn answering_in_the_editor_keeps_what_was_typed(cx: &mut TestAppContext) {
    let mut calendar = Calendar::open(cx);
    let card = calendar.grid_point(0, 10, 10);
    calendar.edit(card);
    calendar.replace_text("Standup, renamed");
    calendar.click_on("rsvp-maybe");
    calendar.redraw();
    assert_eq!(
        calendar.shown("Daily Engineering Standup")[0].self_rsvp,
        Some(RsvpStatus::Tentative),
        "the answer is sent at once"
    );
    assert!(calendar.is_editing());
    calendar.keys("escape");
    assert!(
        calendar.is_asking_to_discard(),
        "the new name is still there, and still not saved"
    );
}

#[gpui::test]
async fn the_reminder_of_an_event_is_chosen_in_its_editor(cx: &mut TestAppContext) {
    let mut calendar = Calendar::open(cx);
    calendar.keys("secondary-shift-n");
    calendar.type_text("Dentist");
    calendar.click_on("event-reminder");
    calendar.redraw();
    let hour_before = ReminderChoice::ALL
        .iter()
        .position(|choice| *choice == ReminderChoice::MinutesBefore(60))
        .expect("one hour is offered");
    calendar.click_on(&format!("event-reminder-{hour_before}"));
    calendar.keys("secondary-enter");
    let uid = calendar.only("Dentist").ical_uid;
    let choice = calendar
        .cx
        .update(|_, cx| Preferences::global(cx).event_reminders.choice(&uid));
    assert_eq!(choice, ReminderChoice::MinutesBefore(60));
}
