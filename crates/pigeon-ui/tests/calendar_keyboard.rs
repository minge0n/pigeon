mod support;

use std::sync::Arc;

use chrono::{Datelike, Duration, Weekday};
use gpui::{
    ClipboardItem, Entity, Modifiers, MouseButton, TestAppContext, VisualTestContext, point, px,
};
use pigeon_core::model::RsvpStatus;
use pigeon_ui::calendar::CalendarViewMode;
use pigeon_ui::{
    EventEditorWindow, InMemoryDemoBackend, LaunchOptions, PigeonWorkspace, WorkspaceMode,
};
use unicode_normalization::UnicodeNormalization;

fn open_calendar(cx: &mut TestAppContext) -> (Entity<PigeonWorkspace>, &mut VisualTestContext) {
    cx.update(|cx| pigeon_ui::register_ui(cx).expect("register Pigeon UI"));
    let (workspace, cx) = cx.add_window_view(|window, cx| {
        PigeonWorkspace::new(
            Arc::new(InMemoryDemoBackend::seeded()),
            LaunchOptions {
                initial_mode: WorkspaceMode::Calendar,
                select_invite: true,
                ..LaunchOptions::default()
            },
            window,
            cx,
        )
    });
    cx.run_until_parked();
    (workspace, cx)
}

#[gpui::test]
async fn number_and_bracket_keys_switch_views_and_page(cx: &mut TestAppContext) {
    let (workspace, cx) = open_calendar(cx);
    let today = workspace.read_with(cx, |ws, _| ws.calendar().anchor);
    for (key, view) in [
        ("1", CalendarViewMode::Day),
        ("2", CalendarViewMode::WorkWeek),
        ("4", CalendarViewMode::Month),
        ("3", CalendarViewMode::Week),
    ] {
        cx.simulate_keystrokes(key);
        assert_eq!(workspace.read_with(cx, |ws, _| ws.calendar().view), view);
    }

    cx.simulate_keystrokes("] ]");
    assert_eq!(
        workspace.read_with(cx, |ws, _| ws.calendar().anchor),
        today + Duration::weeks(2)
    );
    cx.simulate_keystrokes("[");
    assert_eq!(
        workspace.read_with(cx, |ws, _| ws.calendar().anchor),
        today + Duration::weeks(1)
    );
    cx.simulate_keystrokes("t");
    assert_eq!(workspace.read_with(cx, |ws, _| ws.calendar().anchor), today);
}

#[gpui::test]
async fn dragging_a_day_column_creates_an_event_from_the_keyboard(cx: &mut TestAppContext) {
    let (workspace, cx) = open_calendar(cx);
    cx.simulate_keystrokes("1 ]");
    let anchor = |cx: &mut VisualTestContext| workspace.read_with(cx, |ws, _| ws.calendar().anchor);
    while anchor(cx).weekday() != Weekday::Sat {
        cx.simulate_keystrokes("]");
    }
    cx.run_until_parked();
    let date = anchor(cx);
    let column = cx
        .debug_bounds(Box::leak(format!("day-column-{date}").into_boxed_str()))
        .expect("day column rendered");
    let view = cx.debug_bounds("calendar-view").expect("calendar rendered");
    let start = point(column.center().x, view.center().y);
    cx.simulate_mouse_down(start, MouseButton::Left, Modifiers::none());
    cx.simulate_mouse_move(
        start + point(px(0.0), px(78.0)),
        MouseButton::Left,
        Modifiers::none(),
    );
    cx.simulate_mouse_up(
        start + point(px(0.0), px(78.0)),
        MouseButton::Left,
        Modifiers::none(),
    );
    let (_, mut editor) = support::only_window::<EventEditorWindow>(cx);
    editor.simulate_input("디자인 리뷰 1 2 3");
    editor.simulate_keystrokes("enter");
    assert!(support::windows_of::<EventEditorWindow>(cx).is_empty());
    workspace.read_with(cx, |ws, _| {
        let created = ws
            .calendar()
            .events()
            .iter()
            .find(|event| event.summary == "디자인 리뷰 1 2 3")
            .expect("event shows up in the grid");
        let minutes = (created.end_utc - created.start_utc).num_minutes();
        assert!(
            (90..=105).contains(&minutes),
            "dragged 90 minutes, got {minutes}"
        );
    });

    cx.simulate_keystrokes("4");
    assert_eq!(
        workspace.read_with(cx, |ws, _| ws.calendar().view),
        CalendarViewMode::Month,
        "focus returns to the calendar"
    );
}

#[gpui::test]
async fn hangul_copied_in_finder_is_composed_in_an_event(cx: &mut TestAppContext) {
    let (workspace, cx) = open_calendar(cx);
    let copy = |cx: &mut VisualTestContext, text: &str| {
        cx.write_to_clipboard(ClipboardItem::new_string(text.nfd().collect()));
    };
    cx.simulate_keystrokes("secondary-shift-n");
    let (_, mut editor) = support::only_window::<EventEditorWindow>(cx);
    copy(&mut editor, "사업계획 회의");
    editor.simulate_keystrokes("secondary-v shift-tab");
    copy(&mut editor, "분기 보고서.pdf 검토");
    editor.simulate_keystrokes("secondary-v secondary-enter");
    assert!(support::windows_of::<EventEditorWindow>(cx).is_empty());
    workspace.read_with(cx, |ws, _| {
        let events = ws.calendar().events();
        let created = events.iter().find(|event| event.summary == "사업계획 회의");
        let created = created.expect("event shows up in the grid");
        assert_eq!(created.description, "분기 보고서.pdf 검토");
    });
}

#[gpui::test]
async fn accepting_an_invite_updates_the_thread_and_the_calendar(cx: &mut TestAppContext) {
    let (workspace, cx) = open_calendar(cx);
    cx.simulate_keystrokes("secondary-1");
    let uid = workspace.read_with(cx, |ws, _| {
        ws.selected_detail()
            .and_then(|detail| detail.correlated_invite.as_ref())
            .map(|invite| invite.ical_uid.clone())
            .expect("the demo mailbox has an invite")
    });
    let accept = cx.debug_bounds("invite-accept").expect("RSVP controls");
    cx.simulate_click(accept.center(), Modifiers::none());
    cx.run_until_parked();

    workspace.read_with(cx, |ws, _| {
        let invite = ws
            .selected_detail()
            .and_then(|detail| detail.correlated_invite.as_ref())
            .expect("invite still shown");
        assert_eq!(invite.self_rsvp, Some(RsvpStatus::Accepted));
        let event = ws
            .calendar()
            .events()
            .iter()
            .find(|event| event.ical_uid == uid)
            .expect("invite event on the calendar");
        assert_eq!(event.self_rsvp, Some(RsvpStatus::Accepted));
    });
}
