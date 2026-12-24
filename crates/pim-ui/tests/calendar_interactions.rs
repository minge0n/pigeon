use std::sync::Arc;

use chrono::{DateTime, Datelike, Duration, NaiveDate, NaiveTime, TimeZone, Utc};
use gpui::{
    Entity, Modifiers, MouseButton, Pixels, Point, TestAppContext, VisualTestContext, point, px,
    size,
};
use pim_core::ical::Tz;
use pim_core::model::{CalendarOutboxOp, RecurrenceScope, RsvpStatus};
use pim_ui::calendar::CalendarViewMode;
use pim_ui::{
    CalendarEventCardVm, CalendarEventUpsertRequest, InMemoryDemoBackend, LaunchOptions,
    MailUiBackend, PigeonWorkspace, WorkspaceMode,
};

const PIXELS_PER_HOUR: f32 = 52.0;

struct Calendar<'a> {
    workspace: Entity<PigeonWorkspace>,
    backend: InMemoryDemoBackend,
    cx: &'a mut VisualTestContext,
    tz: Tz,
    /// Monday of the week on screen, one week from now.
    monday: NaiveDate,
}

impl<'a> Calendar<'a> {
    /// The week after this one, in a window tall enough to show the whole day.
    fn open(cx: &'a mut TestAppContext) -> Self {
        cx.update(|cx| pim_ui::register_ui(cx).expect("register Pigeon UI"));
        let backend = InMemoryDemoBackend::seeded();
        let shared: Arc<dyn MailUiBackend> = Arc::new(backend.clone());
        let (workspace, cx) = cx.add_window_view(|window, cx| {
            let options = LaunchOptions {
                initial_mode: WorkspaceMode::Calendar,
                ..LaunchOptions::default()
            };
            PigeonWorkspace::new(shared, options, window, cx)
        });
        cx.simulate_resize(size(px(1500.0), px(1420.0)));
        cx.run_until_parked();
        cx.simulate_keystrokes("]");
        let anchor = workspace.read_with(cx, |ws, _| ws.calendar().anchor);
        let monday = anchor - Duration::days(i64::from(anchor.weekday().num_days_from_monday()));
        let tz = backend.display_timezone();
        let mut calendar = Self {
            workspace,
            backend,
            cx,
            tz,
            monday,
        };
        calendar.redraw();
        calendar
    }

    fn redraw(&mut self) {
        self.cx.update(|window, _| window.refresh());
        self.cx.run_until_parked();
    }

    fn day(&self, offset: i64) -> NaiveDate {
        self.monday + Duration::days(offset)
    }

    fn at(&self, day: i64, hour: u32, minute: u32) -> DateTime<Utc> {
        let time = NaiveTime::from_hms_opt(hour, minute, 0).expect("valid time");
        self.tz
            .from_local_datetime(&self.day(day).and_time(time))
            .earliest()
            .expect("valid local time")
            .with_timezone(&Utc)
    }

    /// Saves an event without going through the editor.
    fn add_event(&mut self, summary: &str, start: DateTime<Utc>, minutes: i64) {
        self.add(summary, start, start + Duration::minutes(minutes), |_| {});
    }

    fn add(
        &mut self,
        summary: &str,
        start: DateTime<Utc>,
        end: DateTime<Utc>,
        adjust: impl FnOnce(&mut CalendarEventUpsertRequest),
    ) {
        let calendar = self.backend.calendars().remove(0);
        let mut request = CalendarEventUpsertRequest {
            account_id: calendar.account_id,
            calendar_id: calendar.id,
            existing: None,
            scope: RecurrenceScope::EntireSeries,
            summary: summary.to_string(),
            description: String::new(),
            location: None,
            conference_url: None,
            start_utc: start,
            end_utc: end,
            is_all_day: false,
            rrule: None,
            guests: Vec::new(),
        };
        adjust(&mut request);
        self.backend
            .upsert_calendar_event(request)
            .expect("add event");
        self.cx.run_until_parked();
        self.redraw();
    }

    fn shown(&mut self, summary: &str) -> Vec<CalendarEventCardVm> {
        self.workspace.read_with(self.cx, |ws, _| {
            let mut events: Vec<_> = ws
                .calendar()
                .events()
                .iter()
                .filter(|event| event.summary == summary)
                .cloned()
                .collect();
            events.sort_by_key(|event| event.start_utc);
            events
        })
    }

    fn only(&mut self, summary: &str) -> CalendarEventCardVm {
        let events = self.shown(summary);
        assert_eq!(events.len(), 1, "exactly one {summary}");
        events[0].clone()
    }

    fn spans(&mut self, summary: &str) -> Vec<(String, String)> {
        let tz = self.tz;
        self.shown(summary)
            .into_iter()
            .map(|event| {
                (
                    event
                        .start_utc
                        .with_timezone(&tz)
                        .format("%a %H:%M")
                        .to_string(),
                    event
                        .end_utc
                        .with_timezone(&tz)
                        .format("%a %H:%M")
                        .to_string(),
                )
            })
            .collect()
    }

    fn bounds(&mut self, selector: String) -> gpui::Bounds<Pixels> {
        self.find(selector.clone())
            .unwrap_or_else(|| panic!("{selector} is on screen"))
    }

    fn find(&mut self, selector: String) -> Option<gpui::Bounds<Pixels>> {
        self.cx.debug_bounds(Box::leak(selector.into_boxed_str()))
    }

    fn grid_point(&mut self, day: i64, hour: u32, minute: u32) -> Point<Pixels> {
        let column = self.bounds(format!("day-column-{}", self.day(day)));
        let hours = hour as f32 + minute as f32 / 60.0;
        point(
            column.center().x,
            column.top() + px(hours * PIXELS_PER_HOUR + 1.0),
        )
    }

    fn click(&mut self, position: Point<Pixels>) {
        self.cx.simulate_click(position, Modifiers::none());
    }

    fn click_on(&mut self, selector: &str) {
        let bounds = self.bounds(selector.to_string());
        self.click(bounds.center());
    }

    fn right_click(&mut self, position: Point<Pixels>) {
        self.cx
            .simulate_mouse_down(position, MouseButton::Right, Modifiers::none());
        self.cx
            .simulate_mouse_up(position, MouseButton::Right, Modifiers::none());
    }

    fn press(&mut self, position: Point<Pixels>) {
        self.cx
            .simulate_mouse_down(position, MouseButton::Left, Modifiers::none());
    }

    fn drag_over(&mut self, position: Point<Pixels>, modifiers: Modifiers) {
        self.cx
            .simulate_mouse_move(position, MouseButton::Left, modifiers);
        self.redraw();
    }

    fn release(&mut self, position: Point<Pixels>) {
        self.cx
            .simulate_mouse_up(position, MouseButton::Left, Modifiers::none());
    }

    fn drag(&mut self, from: Point<Pixels>, to: Point<Pixels>, modifiers: Modifiers) {
        self.press(from);
        self.drag_over(from + (to - from) * 0.5, modifiers);
        self.drag_over(to, modifiers);
        self.release(to);
        self.redraw();
    }

    fn is_editing(&mut self) -> bool {
        self.workspace
            .read_with(self.cx, |ws, _| ws.is_event_editor_open())
    }

    fn keys(&mut self, keystrokes: &str) {
        self.cx.simulate_keystrokes(keystrokes);
        self.redraw();
    }

    fn type_text(&mut self, text: &str) {
        self.cx.simulate_input(text);
    }

    fn replace_text(&mut self, text: &str) {
        self.keys("cmd-a");
        self.type_text(text);
    }

    fn uploads(&self) -> usize {
        self.backend.calendar_outbox_ops().len()
    }
}

fn span(start: &str, end: &str) -> (String, String) {
    (start.to_string(), end.to_string())
}

#[gpui::test]
async fn dragging_an_empty_slot_prefills_the_editor(cx: &mut TestAppContext) {
    let mut calendar = Calendar::open(cx);
    let (from, to) = (
        calendar.grid_point(1, 9, 17),
        calendar.grid_point(1, 10, 40),
    );
    calendar.drag(from, to, Modifiers::none());
    assert!(calendar.is_editing());
    calendar.type_text("Quarter hours");
    calendar.keys("enter");
    assert_eq!(
        calendar.spans("Quarter hours"),
        [span("Tue 09:15", "Tue 10:45")]
    );

    let (from, to) = (calendar.grid_point(2, 9, 7), calendar.grid_point(2, 9, 51));
    calendar.drag(from, to, Modifiers::alt());
    calendar.type_text("Five minutes");
    calendar.keys("enter");
    assert_eq!(
        calendar.spans("Five minutes"),
        [span("Wed 09:05", "Wed 09:55")]
    );

    let (from, to) = (calendar.grid_point(4, 9, 7), calendar.grid_point(4, 9, 51));
    calendar.press(from);
    calendar.drag_over(to, Modifiers::none());
    calendar.cx.simulate_modifiers_change(Modifiers::alt());
    calendar.release(to);
    calendar.type_text("Option pressed late");
    calendar.keys("enter");
    assert_eq!(
        calendar.spans("Option pressed late"),
        [span("Fri 09:05", "Fri 09:55")]
    );

    let click = calendar.grid_point(3, 11, 20);
    calendar.click(click);
    calendar.type_text("One click");
    calendar.keys("enter");
    assert_eq!(
        calendar.spans("One click"),
        [span("Thu 11:00", "Thu 11:30")]
    );
}

#[gpui::test]
async fn escape_during_a_drag_cancels_it(cx: &mut TestAppContext) {
    let mut calendar = Calendar::open(cx);
    let (from, to) = (calendar.grid_point(1, 9, 0), calendar.grid_point(1, 11, 0));
    calendar.press(from);
    calendar.drag_over(to, Modifiers::none());
    calendar.keys("escape");
    calendar.release(to);
    assert!(!calendar.is_editing(), "no event was started");

    let start = calendar.at(1, 9, 0);
    calendar.add_event("Focus time", start, 120);
    calendar.press(from + point(px(0.0), px(10.0)));
    calendar.drag_over(to, Modifiers::none());
    calendar.keys("escape");
    calendar.release(from + point(px(0.0), px(10.0)));
    assert!(!calendar.is_editing(), "the release is not a click");
    assert_eq!(calendar.only("Focus time").start_utc, start);
}

#[gpui::test]
async fn dragging_an_event_moves_it_across_days_and_undo_puts_it_back(cx: &mut TestAppContext) {
    let mut calendar = Calendar::open(cx);
    let start = calendar.at(1, 13, 10);
    calendar.add_event("Design review", start, 50);

    let grab = calendar.grid_point(1, 13, 30);
    let target = calendar.grid_point(3, 15, 32);
    calendar.press(grab);
    calendar.drag_over(target, Modifiers::none());
    let preview = calendar.bounds(format!("event-preview-{}", calendar.day(3)));
    let column = calendar.bounds(format!("day-column-{}", calendar.day(3)));
    assert!(
        column.contains(&preview.center()),
        "the preview follows the pointer"
    );
    assert_eq!(
        calendar.only("Design review").start_utc,
        start,
        "nothing is saved yet"
    );
    calendar.release(target);
    calendar.redraw();

    assert!(!calendar.is_editing(), "a drag is not a click");
    assert_eq!(
        calendar.spans("Design review"),
        [span("Thu 15:15", "Thu 16:05")]
    );
    calendar.keys("cmd-z");
    assert_eq!(
        calendar.spans("Design review"),
        [span("Tue 13:10", "Tue 14:00")]
    );

    let (grab, sideways) = (
        calendar.grid_point(1, 13, 30),
        calendar.grid_point(2, 13, 33),
    );
    calendar.drag(grab, sideways, Modifiers::none());
    assert_eq!(
        calendar.spans("Design review"),
        [span("Wed 13:10", "Wed 14:00")]
    );
    let (grab, target) = (
        calendar.grid_point(2, 13, 30),
        calendar.grid_point(2, 13, 52),
    );
    calendar.drag(grab, target, Modifiers::alt());
    assert_eq!(
        calendar.spans("Design review"),
        [span("Wed 13:30", "Wed 14:20")]
    );
}

#[gpui::test]
async fn a_press_that_hardly_moves_still_opens_the_event(cx: &mut TestAppContext) {
    let mut calendar = Calendar::open(cx);
    let start = calendar.at(1, 13, 0);
    calendar.add_event("Design review", start, 60);
    let grab = calendar.grid_point(1, 13, 20);
    calendar.drag(grab, grab + point(px(2.0), px(2.0)), Modifiers::none());
    assert!(calendar.is_editing());
    calendar.keys("escape");
    assert_eq!(calendar.only("Design review").start_utc, start);
}

#[gpui::test]
async fn dragging_the_bottom_edge_changes_the_length(cx: &mut TestAppContext) {
    let mut calendar = Calendar::open(cx);
    let start = calendar.at(1, 13, 0);
    calendar.add_event("Design review", start, 60);
    let event = calendar.only("Design review");
    let day = calendar.day(1);
    let handle = format!("event-resize-{}-{day}", event.event_id);

    let edge = calendar.bounds(handle.clone()).center();
    let target = calendar.grid_point(1, 14, 42);
    calendar.drag(edge, point(edge.x, target.y), Modifiers::none());
    assert_eq!(
        calendar.spans("Design review"),
        [span("Tue 13:00", "Tue 14:45")]
    );
    calendar.keys("cmd-z");
    assert_eq!(
        calendar.spans("Design review"),
        [span("Tue 13:00", "Tue 14:00")]
    );

    let edge = calendar.bounds(handle).center();
    let target = calendar.grid_point(1, 9, 0);
    calendar.drag(edge, point(edge.x, target.y), Modifiers::none());
    assert_eq!(
        calendar.spans("Design review"),
        [span("Tue 13:00", "Tue 13:15")],
        "an event never gets shorter than a quarter hour"
    );
}

#[gpui::test]
async fn moving_a_repeating_event_asks_how_much_to_move(cx: &mut TestAppContext) {
    let mut calendar = Calendar::open(cx);
    let start = calendar.at(0, 13, 0);
    calendar.add("Lab hours", start, start + Duration::hours(1), |request| {
        request.rrule = Some("FREQ=DAILY;COUNT=4".to_string());
    });
    let original: Vec<_> = ["Mon", "Tue", "Wed", "Thu"]
        .map(|day| span(&format!("{day} 13:00"), &format!("{day} 14:00")))
        .to_vec();
    assert_eq!(calendar.spans("Lab hours"), original);
    let uploads = calendar.uploads();
    let (grab, target) = (
        calendar.grid_point(2, 13, 20),
        calendar.grid_point(2, 15, 20),
    );

    calendar.drag(grab, target, Modifiers::none());
    assert!(calendar.find("scope-this-event".to_string()).is_some());
    calendar.keys("escape");
    assert_eq!(
        calendar.spans("Lab hours"),
        original,
        "escape moves nothing"
    );
    assert_eq!(calendar.uploads(), uploads);

    calendar.drag(grab, target, Modifiers::none());
    calendar.keys("enter");
    let mut one_moved = original.clone();
    one_moved[2] = span("Wed 15:00", "Wed 16:00");
    assert_eq!(calendar.spans("Lab hours"), one_moved);
    calendar.keys("cmd-z");
    assert_eq!(calendar.spans("Lab hours"), original);

    calendar.drag(grab, target, Modifiers::none());
    calendar.keys("down enter");
    let all_moved: Vec<_> = ["Mon", "Tue", "Wed", "Thu"]
        .map(|day| span(&format!("{day} 15:00"), &format!("{day} 16:00")))
        .to_vec();
    assert_eq!(calendar.spans("Lab hours"), all_moved);
    calendar.keys("cmd-z");
    assert_eq!(calendar.spans("Lab hours"), original);
}

#[gpui::test]
async fn the_editor_rejects_what_cannot_be_saved(cx: &mut TestAppContext) {
    let mut calendar = Calendar::open(cx);
    let uploads = calendar.uploads();
    let slot = calendar.grid_point(1, 11, 5);
    calendar.click(slot);

    calendar.keys("enter");
    assert!(calendar.is_editing());
    assert!(calendar.find("event-problem-Title".to_string()).is_some());
    calendar.type_text("Planning");

    calendar.keys("tab tab tab tab");
    calendar.replace_text("10:30");
    calendar.keys("enter");
    assert!(
        calendar.is_editing(),
        "an event cannot end before it starts"
    );
    assert!(calendar.find("event-problem-Ends".to_string()).is_some());

    calendar.keys("shift-tab shift-tab shift-tab");
    calendar.replace_text("2027-02-31");
    calendar.keys("enter");
    assert!(calendar.find("event-problem-Starts".to_string()).is_some());
    assert_eq!(calendar.uploads(), uploads, "nothing was saved");

    let friday = calendar.day(4).to_string();
    calendar.replace_text(&friday);
    calendar.keys("tab");
    calendar.replace_text("9:45");
    calendar.keys("tab");
    calendar.replace_text(&friday);
    calendar.keys("enter");
    assert!(!calendar.is_editing());
    assert_eq!(calendar.spans("Planning"), [span("Fri 09:45", "Fri 10:30")]);
}

#[gpui::test]
async fn moving_the_start_in_the_editor_keeps_the_length(cx: &mut TestAppContext) {
    let mut calendar = Calendar::open(cx);
    let start = calendar.at(1, 22, 0);
    calendar.add_event("Deploy", start, 180);
    let card = calendar.grid_point(1, 22, 30);
    calendar.click(card);
    calendar.keys("tab tab");
    calendar.replace_text("20:30");
    calendar.keys("enter");
    assert_eq!(calendar.spans("Deploy"), [span("Tue 20:30", "Tue 23:30")]);

    calendar.keys("cmd-z");
    assert_eq!(calendar.spans("Deploy"), [span("Tue 22:00", "Wed 01:00")]);
    let uploads = calendar.uploads();
    calendar.click(card);
    calendar.keys("enter");
    assert_eq!(
        calendar.uploads(),
        uploads,
        "saving without a change sends nothing"
    );
}

#[gpui::test]
async fn opening_an_event_never_rewrites_text_from_the_provider(cx: &mut TestAppContext) {
    let mut calendar = Calendar::open(cx);
    let start = calendar.at(1, 13, 0);
    calendar.add("Site visit", start, start + Duration::hours(1), |request| {
        request.location = Some("Building 7\n12 Harbor Road".to_string());
        request.description = "Bring:\n- badge\n- laptop\n".to_string();
    });
    let original = calendar.only("Site visit");
    let card = calendar.grid_point(1, 13, 20);
    let uploads = calendar.uploads();
    calendar.click(card);
    calendar.keys("enter");
    assert_eq!(calendar.uploads(), uploads);

    calendar.click(card);
    calendar.keys("end");
    calendar.type_text(" (moved)");
    calendar.keys("enter");
    let renamed = calendar.only("Site visit (moved)");
    assert_eq!(renamed.location, original.location);
    assert_eq!(renamed.description, original.description);
}

#[gpui::test]
async fn an_event_can_be_made_to_repeat_and_to_stop(cx: &mut TestAppContext) {
    let mut calendar = Calendar::open(cx);
    let start = calendar.at(1, 13, 0);
    calendar.add_event("Stretch", start, 60);
    let card = calendar.grid_point(1, 13, 20);
    calendar.click(card);
    calendar.click_on("event-repeat");
    calendar.keys("down enter enter");
    assert!(!calendar.is_editing());
    assert_eq!(
        calendar.shown("Stretch").len(),
        6,
        "daily from Tuesday to Sunday"
    );
    assert_eq!(
        calendar.shown("Stretch")[0].rrule_text.as_deref(),
        Some("FREQ=DAILY")
    );

    let thursday = calendar.grid_point(3, 13, 20);
    calendar.click(thursday);
    calendar.click_on("event-repeat");
    calendar.keys("up enter enter");
    assert!(
        calendar.find("scope-this-event".to_string()).is_none(),
        "a repeat rule belongs to the whole series"
    );
    calendar.keys("enter");
    assert_eq!(calendar.spans("Stretch"), [span("Thu 13:00", "Thu 14:00")]);
}

#[gpui::test]
async fn saving_one_occurrence_keeps_the_others_and_escape_returns_to_the_editor(
    cx: &mut TestAppContext,
) {
    let mut calendar = Calendar::open(cx);
    let start = calendar.at(0, 13, 0);
    calendar.add("Lab hours", start, start + Duration::hours(1), |request| {
        request.rrule = Some("FREQ=DAILY;COUNT=3".to_string());
    });
    let card = calendar.grid_point(1, 13, 20);
    calendar.click(card);
    calendar.replace_text("Open lab");
    calendar.keys("enter");
    assert!(calendar.find("scope-all-events".to_string()).is_some());
    calendar.keys("escape");
    assert!(calendar.is_editing(), "the typed title is still there");
    calendar.keys("enter");
    calendar.click_on("scope-this-event");
    assert_eq!(calendar.spans("Open lab"), [span("Tue 13:00", "Tue 14:00")]);
    assert_eq!(calendar.shown("Lab hours").len(), 2);

    let edited = calendar.only("Open lab");
    assert!(
        edited.is_recurring,
        "the changed occurrence still belongs to its series"
    );
    assert_eq!(edited.recurrence_id_utc, Some(calendar.at(1, 13, 0)));
}

#[gpui::test]
async fn the_event_menu_deletes_duplicates_and_undoes(cx: &mut TestAppContext) {
    let mut calendar = Calendar::open(cx);
    let start = calendar.at(0, 13, 0);
    calendar.add("Lab hours", start, start + Duration::hours(1), |request| {
        request.rrule = Some("FREQ=DAILY;COUNT=3".to_string());
    });
    let card = calendar.grid_point(1, 13, 20);

    calendar.right_click(card);
    assert!(calendar.find("event-menu".to_string()).is_some());
    calendar.keys("escape");
    assert!(calendar.find("event-menu".to_string()).is_none());

    calendar.right_click(card);
    calendar.keys("up enter");
    calendar.click_on("scope-this-event");
    assert_eq!(
        calendar.spans("Lab hours"),
        [
            span("Mon 13:00", "Mon 14:00"),
            span("Wed 13:00", "Wed 14:00")
        ]
    );
    calendar.keys("cmd-z");
    assert_eq!(calendar.shown("Lab hours").len(), 3);

    calendar.right_click(card);
    calendar.keys("up enter");
    calendar.click_on("scope-all-events");
    assert!(calendar.shown("Lab hours").is_empty());
    assert!(matches!(
        calendar.backend.calendar_outbox_ops().last(),
        Some(CalendarOutboxOp::DeleteEvent { .. })
    ));
    calendar.keys("cmd-z");
    assert_eq!(calendar.shown("Lab hours").len(), 3);

    calendar.right_click(card);
    calendar.keys("up up enter");
    let copies = calendar.shown("Lab hours");
    assert_eq!(copies.len(), 4);
    assert_eq!(
        copies.iter().filter(|event| !event.is_recurring).count(),
        1,
        "the copy is a single event"
    );
}

#[gpui::test]
async fn invitations_are_joined_and_answered_from_the_menu(cx: &mut TestAppContext) {
    let mut calendar = Calendar::open(cx);
    let standup = calendar.shown("Daily Engineering Standup")[0].clone();
    let card = calendar.grid_point(0, 10, 10);
    calendar.right_click(card);
    calendar.keys("down down enter");
    assert_eq!(
        calendar.cx.cx.opened_url(),
        standup.conference_url,
        "Join opens the meeting link"
    );
    assert!(!calendar.is_editing());

    calendar.right_click(card);
    calendar.keys("down down down down down enter");
    assert_eq!(
        calendar.shown("Daily Engineering Standup")[0].self_rsvp,
        Some(RsvpStatus::Declined)
    );
}

#[gpui::test]
async fn the_join_button_on_a_day_card_does_not_open_the_event(cx: &mut TestAppContext) {
    let mut calendar = Calendar::open(cx);
    let start = calendar.at(0, 13, 0);
    calendar.add(
        "Remote review",
        start,
        start + Duration::hours(1),
        |request| {
            request.conference_url = Some("https://meet.google.com/abc-defg-hij".to_string());
        },
    );
    let event = calendar.only("Remote review");
    let monday = calendar.day(0);
    calendar.cx.simulate_keystrokes("1");
    while calendar
        .workspace
        .read_with(calendar.cx, |ws, _| ws.calendar().anchor)
        > monday
    {
        calendar.keys("[");
    }
    calendar.redraw();
    calendar.click_on(&format!("day-join-{}", event.event_id));
    assert_eq!(
        calendar.cx.cx.opened_url().as_deref(),
        Some("https://meet.google.com/abc-defg-hij")
    );
    assert!(!calendar.is_editing());
}

#[gpui::test]
async fn an_event_dropped_on_a_month_day_keeps_its_time(cx: &mut TestAppContext) {
    let mut calendar = Calendar::open(cx);
    let start = calendar.at(1, 7, 25);
    calendar.add_event("Run", start, 45);
    calendar.keys("4");
    assert_eq!(
        calendar
            .workspace
            .read_with(calendar.cx, |ws, _| ws.calendar().view),
        CalendarViewMode::Month
    );
    let event = calendar.only("Run");
    let line = calendar
        .bounds(format!("event-line-{}", event.event_id))
        .center();
    let target = calendar
        .bounds(format!("month-cell-{}", calendar.day(4)))
        .center();
    calendar.drag(line, target, Modifiers::none());
    assert_eq!(calendar.spans("Run"), [span("Fri 07:25", "Fri 08:10")]);
    assert!(
        !calendar.is_editing(),
        "the day cell does not start a new event"
    );
    calendar.keys("cmd-z");
    assert_eq!(calendar.spans("Run"), [span("Tue 07:25", "Tue 08:10")]);
}

#[gpui::test]
async fn all_day_events_cover_whole_days_and_move_between_them(cx: &mut TestAppContext) {
    let mut calendar = Calendar::open(cx);
    let slot = calendar.grid_point(1, 11, 5);
    calendar.click(slot);
    calendar.type_text("Offsite");
    let switch = calendar.bounds("event-all-day-switch".to_string());
    calendar.click(point(switch.right() - px(12.0), switch.center().y));
    calendar.keys("tab tab");
    let thursday = calendar.day(3).to_string();
    calendar.replace_text(&thursday);
    calendar.keys("enter");
    assert_eq!(calendar.spans("Offsite"), [span("Tue 00:00", "Fri 00:00")]);
    let event = calendar.only("Offsite");
    assert!(event.is_all_day);

    let line = calendar
        .bounds(format!("event-line-{}", event.event_id))
        .center();
    let column = calendar.grid_point(0, 9, 0);
    let grabbed = calendar.grid_point(1, 9, 0);
    let from = point(grabbed.x, line.y);
    calendar.drag(from, point(column.x, line.y), Modifiers::none());
    assert_eq!(calendar.spans("Offsite"), [span("Mon 00:00", "Thu 00:00")]);
}

#[gpui::test]
async fn dragging_to_the_edge_scrolls_the_grid(cx: &mut TestAppContext) {
    let mut calendar = Calendar::open(cx);
    calendar.cx.simulate_resize(size(px(1500.0), px(700.0)));
    calendar.redraw();
    let view = calendar.bounds("calendar-view".to_string());
    let column = calendar.bounds(format!("day-column-{}", calendar.day(1)));
    let from = point(column.center().x, view.bottom() - px(120.0));
    let edge = point(column.center().x, view.bottom() - px(4.0));
    calendar.press(from);
    calendar.drag_over(edge, Modifiers::none());
    for _ in 0..20 {
        calendar
            .cx
            .executor()
            .advance_clock(std::time::Duration::from_millis(8));
        calendar.redraw();
    }
    calendar.release(edge);
    calendar.type_text("Long block");
    calendar.keys("enter");
    let event = calendar.only("Long block");
    let length = event.end_utc - event.start_utc;
    assert!(
        length > Duration::minutes(180),
        "116 px of drag alone would be about two hours, got {length}"
    );
}

#[gpui::test]
async fn my_day_joins_a_running_meeting_and_offers_the_event_menu(cx: &mut TestAppContext) {
    let mut calendar = Calendar::open(cx);
    let start = Utc::now() - Duration::minutes(5);
    calendar.add(
        "Running call",
        start,
        start + Duration::hours(1),
        |request| {
            request.location = Some("https://acme.zoom.us/j/42".to_string());
            request.conference_url = Some("https://acme.zoom.us/j/42".to_string());
        },
    );
    calendar.keys("t cmd-shift-d");
    let drawer_animation = std::time::Duration::from_millis(500);
    calendar.cx.executor().advance_clock(drawer_animation);
    calendar.redraw();
    let event = calendar.only("Running call");
    calendar.click_on(&format!("my-day-join-{}", event.event_id));
    assert_eq!(
        calendar.cx.cx.opened_url().as_deref(),
        Some("https://acme.zoom.us/j/42")
    );
    assert!(!calendar.is_editing());

    let row = calendar.bounds(format!("my-day-{}", event.event_id));
    calendar.right_click(row.center());
    assert!(calendar.find("event-menu".to_string()).is_some());
}
