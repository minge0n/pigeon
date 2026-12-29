//! The calendar in a test window, with the demo mailbox behind it.
#![allow(
    dead_code,
    reason = "each test target compiles this module and uses its own part"
)]

use std::sync::Arc;

use chrono::{DateTime, Datelike, Duration, NaiveDate, NaiveTime, TimeZone, Utc};
use gpui::{
    Entity, Modifiers, MouseButton, MouseDownEvent, MouseUpEvent, Pixels, Point, TestAppContext,
    VisualTestContext, point, px, size,
};
use pigeon_core::ical::Tz;
use pigeon_core::model::RecurrenceScope;
use pigeon_ui::{
    CalendarEventCardVm, CalendarEventUpsertRequest, EventEditorWindow, InMemoryDemoBackend,
    LaunchOptions, MailUiBackend, PigeonWorkspace, WorkspaceMode,
};

#[path = "windows.rs"]
pub mod windows;

pub const PIXELS_PER_HOUR: f32 = 52.0;

pub struct Calendar<'a> {
    pub workspace: Entity<PigeonWorkspace>,
    pub backend: InMemoryDemoBackend,
    pub cx: &'a mut VisualTestContext,
    pub tz: Tz,
    /// Monday of the week on screen, one week from now.
    pub monday: NaiveDate,
}

impl<'a> Calendar<'a> {
    /// The week after this one, in a window tall enough to show the whole day.
    pub fn open(cx: &'a mut TestAppContext) -> Self {
        cx.update(|cx| pigeon_ui::register_ui(cx).expect("register Pigeon UI"));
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

    /// The editor or viewer that is open, or else the calendar.
    pub fn front(&mut self) -> VisualTestContext {
        windows::front(self.cx)
    }

    /// Lets what fades finish, and draws again.
    pub fn redraw(&mut self) {
        let fade = std::time::Duration::from_millis(200);
        self.cx.executor().advance_clock(fade);
        self.front().update(|window, _| window.refresh());
        self.cx.update(|window, _| window.refresh());
        self.cx.run_until_parked();
    }

    pub fn day(&self, offset: i64) -> NaiveDate {
        self.monday + Duration::days(offset)
    }

    pub fn at(&self, day: i64, hour: u32, minute: u32) -> DateTime<Utc> {
        let time = NaiveTime::from_hms_opt(hour, minute, 0).expect("valid time");
        self.tz
            .from_local_datetime(&self.day(day).and_time(time))
            .earliest()
            .expect("valid local time")
            .with_timezone(&Utc)
    }

    /// Saves an event without going through the editor.
    pub fn add_event(&mut self, summary: &str, start: DateTime<Utc>, minutes: i64) {
        self.add(summary, start, start + Duration::minutes(minutes), |_| {});
    }

    pub fn add(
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

    pub fn shown(&mut self, summary: &str) -> Vec<CalendarEventCardVm> {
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

    pub fn only(&mut self, summary: &str) -> CalendarEventCardVm {
        let events = self.shown(summary);
        assert_eq!(events.len(), 1, "exactly one {summary}");
        events[0].clone()
    }

    pub fn spans(&mut self, summary: &str) -> Vec<(String, String)> {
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

    pub fn bounds(&mut self, selector: String) -> gpui::Bounds<Pixels> {
        self.find(selector.clone())
            .unwrap_or_else(|| panic!("{selector} is on screen"))
    }

    pub fn find(&mut self, selector: String) -> Option<gpui::Bounds<Pixels>> {
        let selector = Box::leak(selector.into_boxed_str());
        self.front()
            .debug_bounds(selector)
            .or_else(|| self.cx.debug_bounds(selector))
    }

    pub fn grid_point(&mut self, day: i64, hour: u32, minute: u32) -> Point<Pixels> {
        let column = self.bounds(format!("day-column-{}", self.day(day)));
        let hours = hour as f32 + minute as f32 / 60.0;
        point(
            column.center().x,
            column.top() + px(hours * PIXELS_PER_HOUR + 1.0),
        )
    }

    pub fn click(&mut self, position: Point<Pixels>) {
        self.cx.simulate_click(position, Modifiers::none());
    }

    pub fn click_on(&mut self, selector: &str) {
        let leaked: &'static str = Box::leak(selector.to_string().into_boxed_str());
        let mut front = self.front();
        match front.debug_bounds(leaked) {
            Some(bounds) => front.simulate_click(bounds.center(), Modifiers::none()),
            None => {
                let bounds = self.bounds(selector.to_string());
                self.click(bounds.center());
            }
        }
        self.cx.run_until_parked();
    }

    /// Opens the editor of the event at `position` through its popover.
    pub fn edit(&mut self, position: Point<Pixels>) {
        self.click(position);
        self.redraw();
        self.keys("enter");
        assert!(self.is_editing(), "the popover leads to the editor");
    }

    pub fn double_click(&mut self, position: Point<Pixels>) {
        for click_count in 1..=2 {
            self.cx.simulate_event(MouseDownEvent {
                button: MouseButton::Left,
                position,
                modifiers: Modifiers::none(),
                click_count,
                first_mouse: false,
            });
            self.cx.simulate_event(MouseUpEvent {
                button: MouseButton::Left,
                position,
                modifiers: Modifiers::none(),
                click_count,
            });
        }
        self.redraw();
    }

    pub fn right_click(&mut self, position: Point<Pixels>) {
        self.cx
            .simulate_mouse_down(position, MouseButton::Right, Modifiers::none());
        self.cx
            .simulate_mouse_up(position, MouseButton::Right, Modifiers::none());
    }

    pub fn press(&mut self, position: Point<Pixels>) {
        self.cx
            .simulate_mouse_down(position, MouseButton::Left, Modifiers::none());
    }

    pub fn drag_over(&mut self, position: Point<Pixels>, modifiers: Modifiers) {
        self.cx
            .simulate_mouse_move(position, MouseButton::Left, modifiers);
        self.redraw();
    }

    pub fn release(&mut self, position: Point<Pixels>) {
        self.cx
            .simulate_mouse_up(position, MouseButton::Left, Modifiers::none());
    }

    pub fn drag(&mut self, from: Point<Pixels>, to: Point<Pixels>, modifiers: Modifiers) {
        self.press(from);
        self.drag_over(from + (to - from) * 0.5, modifiers);
        self.drag_over(to, modifiers);
        self.release(to);
        self.redraw();
    }

    pub fn is_editing(&mut self) -> bool {
        self.editors() > 0
    }

    pub fn editors(&mut self) -> usize {
        windows::windows_of::<EventEditorWindow>(self.cx).len()
    }

    pub fn keys(&mut self, keystrokes: &str) {
        for keystroke in keystrokes.split(' ') {
            self.front().simulate_keystrokes(keystroke);
        }
        self.redraw();
    }

    pub fn type_text(&mut self, text: &str) {
        self.front().simulate_input(text);
    }

    pub fn replace_text(&mut self, text: &str) {
        self.keys("secondary-a");
        self.type_text(text);
    }

    pub fn uploads(&self) -> usize {
        self.backend.calendar_outbox_ops().len()
    }
}

pub fn span(start: &str, end: &str) -> (String, String) {
    (start.to_string(), end.to_string())
}
