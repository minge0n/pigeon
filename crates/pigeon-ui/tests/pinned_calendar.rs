//! Choices about the calendar that are made once in Settings.

#[path = "support/calendar.rs"]
mod harness;

use std::sync::Arc;

use chrono::{Datelike, Weekday};
use gpui::TestAppContext;
use harness::windows::{click, only_window, open_settings, prefer, preferences};
use harness::{Calendar, span};
use pigeon_ui::{EventEditorWindow, MailUiBackend, ReminderChoice, SettingsTab, WeekStart};

#[gpui::test]
fn a_new_event_starts_with_the_pinned_calendar_length_and_reminder(cx: &mut TestAppContext) {
    let mut calendar = Calendar::open(cx);
    let writable: Vec<_> = calendar
        .backend
        .calendars()
        .into_iter()
        .filter(|it| it.is_writable)
        .collect();
    let unpinned = writable.iter().find(|it| it.is_primary);
    let unpinned = unpinned.expect("a primary calendar").id;
    let chosen = writable
        .iter()
        .find(|it| it.id != unpinned)
        .expect("the demo has a second calendar to write to")
        .clone();
    let (view, mut settings) = open_settings(
        Arc::new(calendar.backend.clone()),
        SettingsTab::Calendar,
        calendar.cx,
    );
    let index = writable.iter().position(|it| it.id == chosen.id);
    view.update(&mut settings, |view, cx| {
        view.default_calendar_picker()
            .clone()
            .update(cx, |picker, cx| picker.pick(index.expect("listed"), cx))
    });
    click(&mut settings, "event-length-45m");
    click(&mut settings, "reminder-30m");
    let pinned = preferences(calendar.cx);
    assert_eq!(pinned.default_calendar, Some(chosen.id));
    assert_eq!(pinned.default_event_mins, 45);

    let slot = calendar.grid_point(2, 14, 5);
    calendar.double_click(slot);
    calendar.type_text("Pinned");
    calendar.keys("secondary-enter");
    assert_eq!(calendar.spans("Pinned"), [span("Wed 14:00", "Wed 14:45")]);
    let event = calendar.only("Pinned");
    assert_eq!(event.calendar_id, chosen.id);
    let reminder = preferences(calendar.cx)
        .event_reminders
        .choice(&event.ical_uid);
    assert_eq!(reminder, ReminderChoice::MinutesBefore(30));
}

#[gpui::test]
fn every_calendar_view_starts_the_week_on_the_chosen_day(cx: &mut TestAppContext) {
    let mut calendar = Calendar::open(cx);
    let first = |calendar: &mut Calendar| {
        calendar
            .workspace
            .read_with(calendar.cx, |it, _| it.calendar().dates()[0].weekday())
    };
    assert_eq!(first(&mut calendar), Weekday::Mon);
    let (_, mut settings) = open_settings(
        Arc::new(calendar.backend.clone()),
        SettingsTab::Calendar,
        calendar.cx,
    );
    click(&mut settings, "week-start-Sunday");
    assert_eq!(preferences(calendar.cx).week_start, WeekStart::Sunday);
    settings.simulate_keystrokes("escape");
    assert_eq!(first(&mut calendar), Weekday::Sun);
    calendar.keys("4");
    assert_eq!(first(&mut calendar), Weekday::Sun);

    let anchor = calendar
        .workspace
        .read_with(calendar.cx, |it, _| it.calendar().anchor);
    let first_of_month = anchor.with_day(1).expect("a month has a first day");
    let grid_start = WeekStart::Sunday.first_day(first_of_month);
    let mini = calendar.bounds(format!("mini-{grid_start}"));
    let next = grid_start.succ_opt().expect("the next day");
    let beside = calendar.bounds(format!("mini-{next}"));
    assert_eq!(mini.top(), beside.top());
    assert!(mini.left() < beside.left(), "Sunday comes first");
}

#[gpui::test]
fn without_a_default_reminder_a_new_event_has_none(cx: &mut TestAppContext) {
    let mut calendar = Calendar::open(cx);
    prefer(calendar.cx, |it| it.default_reminder_mins = None);
    calendar.keys("secondary-shift-n");
    let _ = only_window::<EventEditorWindow>(calendar.cx);
    calendar.type_text("Quiet");
    calendar.keys("secondary-enter");
    let uid = calendar.only("Quiet").ical_uid;
    let reminder = preferences(calendar.cx).event_reminders.choice(&uid);
    assert_eq!(reminder, ReminderChoice::Never);
}
