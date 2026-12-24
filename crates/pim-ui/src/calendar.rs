use std::cell::Cell;
use std::rc::Rc;

use chrono::{DateTime, Datelike, Duration, NaiveDate, Utc};
use gpui::{
    AnyElement, Bounds, ClickEvent, Context, CursorStyle, Entity, ModifiersChangedEvent,
    MouseButton, MouseDownEvent, Pixels, Point, ScrollHandle, SharedString, Task, Window, div,
    point, prelude::*, px, relative,
};
use noon::{
    Button, ButtonSize, Dot, FontWeight, Icon, IconButton, IconName, MotionDuration, MotionExt,
    NoonAppExt, ProjectHue, Radius, SETTLE_RISE_PX, Segment, SegmentedControl, SegmentedSize,
    ToastTone, TypeScale, tabular_nums,
};
use pim_core::ical::{Tz, local_day_bounds};
use pim_core::model::{Calendar, CalendarId, EventId, RsvpStatus};

use crate::actions::*;
use crate::bridge::{CalendarEventCardVm, MailUiBackend};
use crate::calendar_change::CalendarChange;
use crate::calendar_drag::{CalendarDrag, EventDragKind, EventPreview};
use crate::calendar_editor::{
    EventEditor, EventEditorContext, EventEditorEvent, EventEditorTarget,
};
use crate::calendar_layout::{
    CLICK_SLOT_MINUTES, DAY_MINUTES, EventSpan, TimedPlacement, dates_bounds_utc, day_minute,
    day_segment, event_dates, fills_whole_days, format_time_range, instant_at, month_grid_start,
    occurs_on, opening_minute, place_timed_events, range_label, shift_anchor, visible_dates,
};
use crate::calendar_menu::join_button;
use crate::chrome::{TOOLBAR_HEIGHT, toolbar, toolbar_button, toolbar_group};
use crate::workspace::{Overlay, PigeonWorkspace, WorkspaceMode};

pub(crate) const HOUR_HEIGHT: f32 = 52.0;
const GUTTER_WIDTH: f32 = 56.0;
const DAY_HEADER_HEIGHT: f32 = 48.0;
const MONTH_EVENT_HEIGHT: f32 = 20.0;
const MONTH_CHROME_HEIGHT: f32 = 74.0;
const COLLAPSED_CONTROLS_WIDTH: f32 = 320.0;
const TIGHT_TOOLBAR_WIDTH: f32 = 720.0;
const PALETTE_PILL_ROOM: f32 = 200.0;
const MONTH_CELL_HEADER_HEIGHT: f32 = 30.0;
const HOUR_LABEL_CLEARANCE: f32 = 12.0;
const RESIZE_HANDLE_HEIGHT: f32 = 8.0;
const DRAGGED_SOURCE_OPACITY: f32 = 0.35;
const STACKED_PREVIEW_MINUTES: i64 = 45;
const CONTACT_POOL_LIMIT: usize = 200;
/// How far from its old time an event that was moved is looked for.
const MOVED_EVENT_SEARCH: Duration = Duration::days(14);
/// What stays visible above an event that is scrolled to.
const CONTEXT_ABOVE_EVENT_MINUTES: i64 = 60;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CalendarViewMode {
    Day,
    WorkWeek,
    #[default]
    Week,
    Month,
}

impl CalendarViewMode {
    fn short_label(self) -> &'static str {
        match self {
            Self::Day => "D",
            Self::WorkWeek => "WW",
            Self::Week => "W",
            Self::Month => "M",
        }
    }

    const ALL: [Self; 4] = [Self::Day, Self::WorkWeek, Self::Week, Self::Month];

    fn label(self) -> &'static str {
        match self {
            Self::Day => "Day",
            Self::WorkWeek => "Work week",
            Self::Week => "Week",
            Self::Month => "Month",
        }
    }
}

pub struct CalendarState {
    pub view: CalendarViewMode,
    pub anchor: NaiveDate,
    /// Reading the zone hits the database, so rendering uses this copy.
    pub(crate) tz: Tz,
    mini_month: NaiveDate,
    calendars: Vec<Calendar>,
    events: Vec<CalendarEventCardVm>,
    pub(crate) today_events: Vec<CalendarEventCardVm>,
    generation: u64,
    pub(crate) scroll: ScrollHandle,
    has_opened_time_grid: bool,
    pub(crate) drag: Option<CalendarDrag>,
    /// The occurrence that a notification led to, until the user moves on.
    selected: Option<(EventId, DateTime<Utc>)>,
    /// The dropped event, shown at its new place while the user picks a recurrence scope.
    pub(crate) pending_preview: Option<EventPreview>,
    /// Set once a press moved or was cancelled, so its release does not also count as a click.
    pub(crate) press_became_drag: bool,
    pub(crate) pointer: Point<Pixels>,
    pub(crate) day_area: Rc<Cell<Bounds<Pixels>>>,
    pub(crate) autoscroll: Option<Task<()>>,
}

fn today_in(tz: Tz) -> NaiveDate {
    Utc::now().with_timezone(&tz).date_naive()
}

fn minute_now(tz: Tz) -> i64 {
    day_minute(Utc::now(), today_in(tz), tz)
}

fn minutes_to_px(minutes: i64) -> Pixels {
    px(minutes as f32 / 60.0 * HOUR_HEIGHT)
}

fn spans(events: &[&CalendarEventCardVm]) -> Vec<EventSpan> {
    events
        .iter()
        .map(|event| (event.start_utc, event.end_utc))
        .collect()
}

impl CalendarState {
    pub fn new(backend: &dyn MailUiBackend) -> Self {
        let tz = backend.display_timezone();
        let today = today_in(tz);
        Self {
            view: CalendarViewMode::Week,
            anchor: today,
            tz,
            mini_month: today.with_day(1).unwrap_or(today),
            calendars: Vec::new(),
            events: Vec::new(),
            today_events: Vec::new(),
            generation: 0,
            scroll: ScrollHandle::new(),
            has_opened_time_grid: false,
            drag: None,
            selected: None,
            pending_preview: None,
            press_became_drag: false,
            pointer: Point::default(),
            day_area: Rc::new(Cell::new(Bounds::default())),
            autoscroll: None,
        }
    }

    pub fn events(&self) -> &[CalendarEventCardVm] {
        &self.events
    }

    pub fn selected_event(&self) -> Option<&CalendarEventCardVm> {
        self.events.iter().find(|event| self.is_selected(event))
    }

    fn is_selected(&self, event: &CalendarEventCardVm) -> bool {
        self.selected == Some((event.event_id, event.start_utc))
    }

    /// Returns whether an event was selected.
    pub(crate) fn clear_selected(&mut self) -> bool {
        self.selected.take().is_some()
    }

    pub(crate) fn cancel_drag(&mut self) -> bool {
        self.autoscroll = None;
        let was_dragging = self.drag.take().is_some();
        self.press_became_drag |= was_dragging;
        was_dragging
    }

    /// The event that is drawn away from its saved place, by a drag or by a pending question.
    fn preview(&self) -> Option<&EventPreview> {
        match &self.drag {
            Some(CalendarDrag::Event(drag)) if drag.has_moved => Some(&drag.preview),
            _ => self.pending_preview.as_ref(),
        }
    }

    fn is_drawn_elsewhere(&self, event: &CalendarEventCardVm) -> bool {
        self.preview().is_some_and(|preview| {
            preview.event.event_id == event.event_id && preview.event.start_utc == event.start_utc
        })
    }

    fn set_anchor(&mut self, anchor: NaiveDate) {
        self.anchor = anchor;
        self.mini_month = anchor.with_day(1).unwrap_or(anchor);
    }

    fn events_on(&self, date: NaiveDate, tz: Tz) -> impl Iterator<Item = &CalendarEventCardVm> {
        self.events
            .iter()
            .filter(move |event| occurs_on(event, date, tz))
    }
}

fn load_events(
    backend: &dyn MailUiBackend,
    dates: &[NaiveDate],
    tz: Tz,
) -> Vec<CalendarEventCardVm> {
    let (Some(first), Some(last)) = (dates.first(), dates.last()) else {
        return Vec::new();
    };
    let Some((start, end)) = dates_bounds_utc(dates, tz) else {
        return Vec::new();
    };
    let zone_slack = Duration::days(1);
    backend
        .list_calendar_occurrences(start - zone_slack, end + zone_slack, true)
        .into_iter()
        .filter(|event| {
            let (event_first, event_last) = event_dates(event, tz);
            event_first <= *last && event_last >= *first
        })
        .collect()
}

impl PigeonWorkspace {
    pub fn calendar(&self) -> &CalendarState {
        &self.calendar
    }

    pub fn is_event_editor_open(&self) -> bool {
        matches!(self.overlay, Some(Overlay::EventEditor(_)))
    }

    pub(crate) fn refresh_calendar(&mut self, _cx: &mut Context<Self>) {
        let tz = self.backend.display_timezone();
        self.calendar.tz = tz;
        let dates = visible_dates(self.calendar.view, self.calendar.anchor);
        self.calendar.calendars = self.backend.calendars();
        self.calendar.events = load_events(self.backend.as_ref(), &dates, tz);
        self.calendar.today_events = load_events(self.backend.as_ref(), &[today_in(tz)], tz);
    }

    fn show_calendar_range(
        &mut self,
        view: CalendarViewMode,
        anchor: NaiveDate,
        cx: &mut Context<Self>,
    ) {
        self.calendar.view = view;
        self.calendar.set_anchor(anchor);
        self.calendar.clear_selected();
        self.calendar.cancel_drag();
        self.calendar.generation += 1;
        self.refresh_calendar(cx);
        cx.notify();
    }

    fn set_calendar_view(&mut self, view: CalendarViewMode, cx: &mut Context<Self>) {
        if self.mode == WorkspaceMode::Calendar && self.calendar.view != view {
            self.show_calendar_range(view, self.calendar.anchor, cx);
        }
    }

    fn page_calendar(&mut self, steps: i32, cx: &mut Context<Self>) {
        if self.mode == WorkspaceMode::Calendar {
            let view = self.calendar.view;
            self.show_calendar_range(view, shift_anchor(view, self.calendar.anchor, steps), cx);
        }
    }

    fn go_to_today(&mut self, cx: &mut Context<Self>) {
        if self.mode == WorkspaceMode::Calendar {
            let today = today_in(self.calendar.tz);
            self.show_calendar_range(self.calendar.view, today, cx);
        }
    }

    /// Goes to the day of an occurrence and selects it. An event that was moved since is selected
    /// where it is now, and one that is gone leaves its day on screen.
    pub(crate) fn show_occurrence(
        &mut self,
        event_id: EventId,
        start_utc: DateTime<Utc>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let tz = self.calendar.tz;
        let nearby = MOVED_EVENT_SEARCH;
        let occurrence = self
            .backend
            .list_calendar_occurrences(start_utc - nearby, start_utc + nearby, true)
            .into_iter()
            .filter(|event| event.event_id == event_id)
            .min_by_key(|event| (event.start_utc - start_utc).abs());
        let date = match &occurrence {
            Some(event) => event_dates(event, tz).0,
            None => start_utc.with_timezone(&tz).date_naive(),
        };
        self.show_calendar_range(self.calendar.view, date, cx);
        if let Some(event) = occurrence {
            self.calendar.selected = Some((event.event_id, event.start_utc));
            if !fills_whole_days(&event) {
                self.calendar.has_opened_time_grid = true;
                let minute = day_minute(event.start_utc, date, tz) - CONTEXT_ABOVE_EVENT_MINUTES;
                let top = minutes_to_px(minute.max(0));
                self.calendar.scroll.set_offset(point(px(0.0), -top));
            }
        }
        self.ensure_valid_focus(window, cx);
    }

    pub(crate) fn open_selected_event(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(event) = self.calendar.selected_event().cloned() {
            self.open_event(event, window, cx);
        }
    }

    pub(crate) fn open_event(
        &mut self,
        event: CalendarEventCardVm,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.calendar.clear_selected();
        self.open_event_editor(EventEditorTarget::Edit(Box::new(event)), window, cx);
    }

    fn open_event_editor(
        &mut self,
        target: EventEditorTarget,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let calendars: Vec<Calendar> = self
            .calendar
            .calendars
            .iter()
            .filter(|calendar| calendar.is_writable)
            .cloned()
            .collect();
        if calendars.is_empty() && matches!(target, EventEditorTarget::Create { .. }) {
            self.push_toast(
                "Connect a calendar you can edit first",
                ToastTone::Default,
                false,
                cx,
            );
            return;
        }
        let context = EventEditorContext {
            tz: self.calendar.tz,
            accounts: self.accounts.clone(),
            calendars,
            contacts: self.backend.search_contacts("", CONTACT_POOL_LIMIT).into(),
        };
        let editor = cx.new(|cx| EventEditor::new(context, target, window, cx));
        self.subscriptions
            .push(cx.subscribe_in(&editor, window, Self::on_event_editor_event));
        self.overlay = Some(Overlay::EventEditor(editor));
        self.focus_primary(window, cx);
        cx.notify();
    }

    fn on_event_editor_event(
        &mut self,
        editor: &Entity<EventEditor>,
        event: &EventEditorEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let existing = editor.read(cx).existing().cloned();
        match (event, existing) {
            (EventEditorEvent::Dismissed, _) => self.close_overlay(window, cx),
            (EventEditorEvent::Save(request), existing) => {
                let label = if existing.is_some() {
                    "Event updated"
                } else {
                    "Event created"
                };
                let change = CalendarChange::Save {
                    event: existing.map(Box::new),
                    request: request.clone(),
                    label: label.into(),
                };
                self.request_calendar_change(change, Some(editor.clone()), window, cx);
            }
            (EventEditorEvent::Delete, Some(event)) => {
                let change = CalendarChange::Delete {
                    event: Box::new(event),
                };
                self.request_calendar_change(change, Some(editor.clone()), window, cx);
            }
            (EventEditorEvent::Respond(response), Some(event)) => {
                self.respond_to_event(&event, *response, window, cx);
            }
            (EventEditorEvent::Delete | EventEditorEvent::Respond(_), None) => {}
        }
    }

    pub(crate) fn create_event_at(
        &mut self,
        date: NaiveDate,
        (start_min, end_min): (i64, i64),
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let tz = self.calendar.tz;
        self.open_event_editor(
            EventEditorTarget::Create {
                start: instant_at(date, start_min, tz),
                end: instant_at(date, end_min, tz),
            },
            window,
            cx,
        );
    }

    pub(crate) fn on_create_event(
        &mut self,
        _: &CreateEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let tz = self.calendar.tz;
        let today = today_in(tz);
        let shows_today = visible_dates(self.calendar.view, self.calendar.anchor).contains(&today);
        let date = if self.mode == WorkspaceMode::Mail || shows_today {
            today
        } else {
            self.calendar.anchor
        };
        let next_slot = (minute_now(tz) / CLICK_SLOT_MINUTES + 1) * CLICK_SLOT_MINUTES;
        let start = next_slot.min(DAY_MINUTES - 2 * CLICK_SLOT_MINUTES);
        self.create_event_at(date, (start, start + 2 * CLICK_SLOT_MINUTES), window, cx);
    }

    fn toggle_calendar_visibility(
        &mut self,
        calendar_id: CalendarId,
        visible: bool,
        cx: &mut Context<Self>,
    ) {
        if let Err(err) = self.backend.set_calendar_visible(calendar_id, visible) {
            self.push_toast(err.to_string(), ToastTone::Error, false, cx);
        }
        self.refresh_calendar(cx);
        cx.notify();
    }

    /// Puts the working day on screen the first time the time grid opens.
    fn open_time_grid(&mut self, window: &Window) {
        let is_time_grid = self.calendar.view != CalendarViewMode::Month;
        if !is_time_grid || std::mem::replace(&mut self.calendar.has_opened_time_grid, true) {
            return;
        }
        let tz = self.calendar.tz;
        let dates = visible_dates(self.calendar.view, self.calendar.anchor);
        let now = dates.contains(&today_in(tz)).then(|| minute_now(tz));
        let first_event = self
            .calendar
            .events
            .iter()
            .filter(|event| !fills_whole_days(event))
            .map(|event| {
                let date = event.start_utc.with_timezone(&tz).date_naive();
                day_minute(event.start_utc, date, tz)
            })
            .min();
        let grid_height =
            window.viewport_size().height - px(TOOLBAR_HEIGHT) - px(DAY_HEADER_HEIGHT);
        let visible_minutes = (grid_height / px(HOUR_HEIGHT) * 60.0) as i64;
        let minute = opening_minute(now, first_event, visible_minutes);
        let top = (minutes_to_px(minute) - px(HOUR_LABEL_CLEARANCE)).max(px(0.0));
        self.calendar.scroll.set_offset(point(px(0.0), -top));
    }

    pub(crate) fn render_calendar(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        self.open_time_grid(window);
        let colors = cx.noon().colors;
        let drag_tracker = self.render_drag_tracker(cx);
        let grid = match self.calendar.view {
            CalendarViewMode::Month => self.render_month(window, cx),
            _ => self.render_time_grid(cx),
        };
        div()
            .id("calendar-view")
            .debug_selector(|| "calendar-view".to_string())
            .key_context("CalendarView")
            .track_focus(&self.calendar_focus)
            .relative()
            .size_full()
            .flex()
            .flex_col()
            .bg(colors.bg)
            .capture_any_mouse_down(cx.listener(|this, _, window, cx| {
                this.calendar.press_became_drag = false;
                this.calendar_focus.focus(window, cx);
                cx.notify();
            }))
            .on_modifiers_changed(cx.listener(|this, event: &ModifiersChangedEvent, _, cx| {
                this.on_drag_modifiers(event.modifiers, cx)
            }))
            .child(self.render_calendar_toolbar(window, cx))
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .flex()
                    .flex_col()
                    .child(grid)
                    .rise_in(
                        SharedString::from(format!(
                            "calendar-{}-{}",
                            self.mode_generation, self.calendar.generation
                        )),
                        SETTLE_RISE_PX,
                        MotionDuration::SETTLE,
                    ),
            )
            .child(drag_tracker)
            .into_any_element()
    }

    fn render_calendar_toolbar(
        &self,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let colors = cx.noon().colors;
        let current = self.calendar.view;
        let controls_width = if self.sidebar.open {
            0.0
        } else {
            COLLAPSED_CONTROLS_WIDTH
        };
        let room = self.content_width(window) - controls_width;
        let is_tight = room < TIGHT_TOOLBAR_WIDTH;
        let segments = CalendarViewMode::ALL.map(|view| {
            Segment::new(
                SharedString::from(format!("view-{}", view.label())),
                if is_tight {
                    view.short_label()
                } else {
                    view.label()
                },
            )
            .active(view == current)
            .on_click(
                cx.listener(move |this, _: &ClickEvent, _, cx| this.set_calendar_view(view, cx)),
            )
        });
        let leading = self.render_leading_toolbar(window, cx);

        toolbar("calendar-toolbar", colors)
            .gap(px(0.0))
            .pr(px(8.0))
            .children(leading)
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .items_center()
                    .gap(px(10.0))
                    .pl(px(16.0))
                    .child(
                        div()
                            .min_w_0()
                            .truncate()
                            .text_size(px(TypeScale::MD))
                            .font_weight(FontWeight::SEMIBOLD)
                            .child(range_label(current, self.calendar.anchor)),
                    )
                    .child(
                        toolbar_group()
                            .child(
                                toolbar_button("calendar-prev", IconName::ChevronLeft)
                                    .tooltip("Previous")
                                    .shortcut("[")
                                    .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                                        this.page_calendar(-1, cx)
                                    })),
                            )
                            .child(
                                toolbar_button("calendar-next", IconName::ChevronRight)
                                    .tooltip("Next")
                                    .shortcut("]")
                                    .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                                        this.page_calendar(1, cx)
                                    })),
                            )
                            .child(
                                Button::outline("calendar-today", "Today")
                                    .size(ButtonSize::Xs)
                                    .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                                        this.go_to_today(cx)
                                    })),
                            ),
                    )
                    .child(div().flex_1())
                    .child(
                        toolbar_group()
                            .gap(px(8.0))
                            .child(
                                SegmentedControl::new("calendar-views")
                                    .size(SegmentedSize::Sm)
                                    .segments(segments),
                            )
                            .child(
                                toolbar_button("calendar-new-event", IconName::Plus)
                                    .tooltip("New event")
                                    .shortcut("⇧⌘N")
                                    .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                                        this.on_create_event(&CreateEvent, window, cx)
                                    })),
                            ),
                    )
                    .child(self.render_trailing_toolbar(room - PALETTE_PILL_ROOM, cx)),
            )
    }

    fn render_day_heading(
        &self,
        date: NaiveDate,
        today: NaiveDate,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let colors = cx.noon().colors;
        let is_today = date == today;
        div()
            .id(SharedString::from(format!("day-heading-{date}")))
            .flex_1()
            .min_w_0()
            .h_full()
            .flex()
            .items_center()
            .justify_center()
            .gap(px(6.0))
            .border_l_1()
            .border_color(colors.border)
            .text_size(px(TypeScale::XS))
            .text_color(colors.text_3)
            .cursor_pointer()
            .hover(|style| style.bg(colors.surface))
            .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                this.show_calendar_range(CalendarViewMode::Day, date, cx)
            }))
            .child(date.format("%a").to_string())
            .child(
                div()
                    .min_w(px(24.0))
                    .h(px(24.0))
                    .px(px(4.0))
                    .flex()
                    .items_center()
                    .justify_center()
                    .rounded_full()
                    .text_size(px(TypeScale::BASE))
                    .font_weight(FontWeight::MEDIUM)
                    .font_features(tabular_nums())
                    .text_color(if is_today {
                        colors.accent_fg
                    } else {
                        colors.text_1
                    })
                    .when(is_today, |el| el.bg(colors.accent))
                    .child(date.day().to_string()),
            )
    }

    fn render_all_day_lane(
        &self,
        dates: &[NaiveDate],
        cx: &mut Context<Self>,
    ) -> Option<impl IntoElement + use<>> {
        let colors = cx.noon().colors;
        let tz = self.calendar.tz;
        let columns: Vec<Vec<CalendarEventCardVm>> = dates
            .iter()
            .map(|date| {
                self.calendar
                    .events_on(*date, tz)
                    .filter(|event| fills_whole_days(event))
                    .cloned()
                    .collect()
            })
            .collect();
        if columns.iter().all(Vec::is_empty) {
            return None;
        }
        let columns: Vec<AnyElement> = columns
            .into_iter()
            .zip(dates)
            .map(|(events, date)| {
                let lines: Vec<AnyElement> = events
                    .into_iter()
                    .map(|event| self.render_event_line("all-day", *date, event, cx))
                    .collect();
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .gap(px(2.0))
                    .p(px(3.0))
                    .border_l_1()
                    .border_color(colors.border)
                    .children(lines)
                    .children(self.render_line_preview(*date, true, cx))
                    .into_any_element()
            })
            .collect();
        Some(
            div()
                .flex_shrink_0()
                .flex()
                .min_h(px(28.0))
                .border_b_1()
                .border_color(colors.border)
                .child(
                    div()
                        .w(px(GUTTER_WIDTH))
                        .flex_shrink_0()
                        .pt(px(6.0))
                        .pr(px(8.0))
                        .flex()
                        .justify_end()
                        .text_size(px(TypeScale::XS2))
                        .text_color(colors.text_3)
                        .child("All day"),
                )
                .children(columns),
        )
    }

    /// One-line event used by the all-day lane and month cells.
    fn render_event_line(
        &self,
        surface: &str,
        date: NaiveDate,
        event: CalendarEventCardVm,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let colors = cx.noon().colors;
        let whole_day = fills_whole_days(&event);
        let declined = event.self_rsvp == Some(RsvpStatus::Declined);
        let is_source = self.calendar.is_drawn_elsewhere(&event);
        let event_id = event.event_id;
        let (pressed, opened, asked) = (event.clone(), event.clone(), event.clone());
        self.render_line_content(&event, cx)
            .debug_selector(move || format!("event-line-{event_id}"))
            .id(SharedString::from(format!(
                "{surface}-{date}-{}-{}",
                event.event_id,
                event.start_utc.timestamp()
            )))
            .when(whole_day, |el| {
                el.border_1().border_color(colors.border).bg(colors.surface)
            })
            .when(declined, |el| el.opacity(0.5).line_through())
            .when(is_source, |el| el.opacity(DRAGGED_SOURCE_OPACITY))
            .when(self.calendar.is_selected(&event), |el| {
                el.border_1()
                    .border_color(colors.info.base)
                    .bg(colors.info.soft)
            })
            .cursor_pointer()
            .hover(|style| style.bg(colors.surface_2))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, mouse: &MouseDownEvent, _, cx| {
                    this.press_event(&pressed, EventDragKind::MoveDay, mouse, cx)
                }),
            )
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(move |this, mouse: &MouseDownEvent, window, cx| {
                    this.open_event_menu(&asked, mouse, window, cx)
                }),
            )
            .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
                cx.stop_propagation();
                this.open_clicked_event(&opened, window, cx)
            }))
            .into_any_element()
    }

    fn open_clicked_event(
        &mut self,
        event: &CalendarEventCardVm,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.calendar.press_became_drag {
            self.open_event(event.clone(), window, cx);
        }
    }

    fn render_line_content(&self, event: &CalendarEventCardVm, cx: &Context<Self>) -> gpui::Div {
        let colors = cx.noon().colors;
        let time = (!fills_whole_days(event)).then(|| {
            event
                .start_utc
                .with_timezone(&self.calendar.tz)
                .format("%H:%M")
                .to_string()
        });
        div()
            .h(px(MONTH_EVENT_HEIGHT))
            .px(px(5.0))
            .flex()
            .flex_shrink_0()
            .items_center()
            .gap(px(5.0))
            .min_w_0()
            .rounded(px(5.0))
            .text_size(px(TypeScale::XS2))
            .child(Dot::project(ProjectHue::from_hex(event.calendar_color_hex)).size(6.0))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_color(colors.text_1)
                    .child(event.summary.clone()),
            )
            .when_some(time, |el, time| {
                el.child(
                    div()
                        .flex_shrink_0()
                        .text_color(colors.text_3)
                        .font_features(tabular_nums())
                        .child(time),
                )
            })
    }

    /// The dragged event on a day it would land on, for surfaces that show one line per event.
    fn render_line_preview(
        &self,
        date: NaiveDate,
        whole_day_only: bool,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let preview = self.calendar.preview()?;
        let moved = CalendarEventCardVm {
            start_utc: preview.span.0,
            end_utc: preview.span.1,
            ..preview.event.clone()
        };
        let is_shown = occurs_on(&moved, date, self.calendar.tz)
            && (fills_whole_days(&moved) || !whole_day_only);
        is_shown.then(|| {
            let tokens = cx.noon();
            let (colors, shadow) = (tokens.colors, tokens.shadows.segment);
            self.render_line_content(&moved, cx)
                .debug_selector(move || format!("event-preview-{date}"))
                .border_1()
                .border_color(colors.text_1)
                .bg(colors.surface)
                .shadow(shadow)
                .into_any_element()
        })
    }

    fn render_time_grid(&self, cx: &mut Context<Self>) -> AnyElement {
        let colors = cx.noon().colors;
        let tz = self.calendar.tz;
        let now = Utc::now();
        let today = today_in(tz);
        let dates = visible_dates(self.calendar.view, self.calendar.anchor);
        let shows_today = dates.contains(&today);
        let now_top = minutes_to_px(minute_now(tz));

        let headings: Vec<_> = dates
            .iter()
            .map(|date| self.render_day_heading(*date, today, cx).into_any_element())
            .collect();
        let columns: Vec<_> = dates
            .iter()
            .map(|date| self.render_day_column(*date, *date == today, cx))
            .collect();
        let hour_labels = (1..24).map(|hour| {
            let top = minutes_to_px(hour * 60) - px(8.0);
            div()
                .absolute()
                .right(px(8.0))
                .top(top)
                .h(px(16.0))
                .flex()
                .items_center()
                .text_size(px(TypeScale::XS2))
                .text_color(colors.text_3)
                .font_features(tabular_nums())
                .when(
                    shows_today && (top + px(8.0) - now_top).abs() < px(12.0),
                    |el| el.opacity(0.0),
                )
                .child(format!("{hour:02}:00"))
        });
        let now_label = shows_today.then(|| {
            div()
                .absolute()
                .right(px(8.0))
                .top(now_top - px(8.0))
                .h(px(16.0))
                .flex()
                .items_center()
                .text_size(px(TypeScale::XS2))
                .font_weight(FontWeight::MEDIUM)
                .text_color(colors.danger.text)
                .font_features(tabular_nums())
                .child(now.with_timezone(&tz).format("%H:%M").to_string())
        });
        let grid_height = minutes_to_px(DAY_MINUTES);

        div()
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .child(
                div()
                    .flex_shrink_0()
                    .flex()
                    .h(px(DAY_HEADER_HEIGHT))
                    .border_b_1()
                    .border_color(colors.border)
                    .child(div().w(px(GUTTER_WIDTH)).flex_shrink_0())
                    .children(headings),
            )
            .children(self.render_all_day_lane(&dates, cx))
            .child(
                div()
                    .id("calendar-scroll")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .track_scroll(&self.calendar.scroll)
                    .child(
                        div()
                            .flex()
                            .h(grid_height)
                            .child(
                                div()
                                    .relative()
                                    .w(px(GUTTER_WIDTH))
                                    .h_full()
                                    .flex_shrink_0()
                                    .children(hour_labels)
                                    .children(now_label),
                            )
                            .child(
                                div()
                                    .relative()
                                    .flex_1()
                                    .min_w_0()
                                    .h_full()
                                    .flex()
                                    .child(self.render_day_area_probe())
                                    .children(columns),
                            ),
                    ),
            )
            .into_any_element()
    }

    fn render_day_column(
        &self,
        date: NaiveDate,
        is_today: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let colors = cx.noon().colors;
        let tz = self.calendar.tz;
        let timed: Vec<&CalendarEventCardVm> = self
            .calendar
            .events_on(date, tz)
            .filter(|event| !fills_whole_days(event))
            .collect();
        let cards: Vec<_> = place_timed_events(&spans(&timed), date, tz)
            .into_iter()
            .map(|placement| self.render_event_card(timed[placement.index], date, placement, cx))
            .collect();
        let hour_lines = (1..24).map(|hour| {
            div()
                .absolute()
                .left_0()
                .right_0()
                .top(minutes_to_px(hour * 60))
                .h(px(1.0))
                .bg(colors.border)
        });
        let now_line = is_today.then(|| {
            div()
                .absolute()
                .left_0()
                .right_0()
                .top(minutes_to_px(minute_now(tz)))
                .h(px(1.0))
                .bg(colors.danger.base)
                .child(
                    div()
                        .absolute()
                        .left(px(-3.0))
                        .top(px(-3.0))
                        .size(px(7.0))
                        .rounded_full()
                        .bg(colors.danger.base),
                )
        });

        div()
            .id(SharedString::from(format!("day-column-{date}")))
            .debug_selector(move || format!("day-column-{date}"))
            .relative()
            .flex_1()
            .min_w_0()
            .h_full()
            .border_l_1()
            .border_color(colors.border)
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, event: &MouseDownEvent, _, cx| {
                    this.press_empty_slot(date, event, cx)
                }),
            )
            .children(hour_lines)
            .children(cards)
            .children(now_line)
            .children(self.render_slot_preview(date, cx))
            .children(self.render_timed_preview(date, cx))
            .into_any_element()
    }

    fn render_floating_card(
        &self,
        date: NaiveDate,
        (start_min, end_min): (i64, i64),
        cx: &Context<Self>,
    ) -> gpui::Div {
        let tokens = cx.noon();
        let colors = tokens.colors;
        let is_stacked = end_min - start_min >= STACKED_PREVIEW_MINUTES;
        div()
            .debug_selector(move || format!("event-preview-{date}"))
            .absolute()
            .left(px(2.0))
            .right(px(4.0))
            .top(minutes_to_px(start_min) + px(1.0))
            .h((minutes_to_px(end_min - start_min) - px(2.0)).max(px(12.0)))
            .overflow_hidden()
            .rounded(px(Radius::XS))
            .border_1()
            .border_color(colors.text_1)
            .bg(colors.surface)
            .shadow(tokens.shadows.segment)
            .px(px(6.0))
            .flex()
            .when(is_stacked, |el| el.flex_col().py(px(4.0)))
            .when(!is_stacked, |el| el.items_center().gap(px(6.0)))
            .text_size(px(TypeScale::XS2))
            .line_height(px(15.0))
            .font_features(tabular_nums())
    }

    /// The slot being drawn for a new event.
    fn render_slot_preview(&self, date: NaiveDate, cx: &Context<Self>) -> Option<gpui::Div> {
        let Some(CalendarDrag::Create {
            date: pressed_date,
            slot,
            ..
        }) = &self.calendar.drag
        else {
            return None;
        };
        (*pressed_date == date).then(|| {
            let clock = |minute: i64| format!("{:02}:{:02}", minute / 60 % 24, minute % 60);
            self.render_floating_card(date, *slot, cx)
                .child(div().font_weight(FontWeight::MEDIUM).child("New event"))
                .child(format!("{} – {}", clock(slot.0), clock(slot.1)))
        })
    }

    /// The part of the dragged event that falls on `date`.
    fn render_timed_preview(&self, date: NaiveDate, cx: &Context<Self>) -> Option<gpui::Div> {
        let colors = cx.noon().colors;
        let tz = self.calendar.tz;
        let EventPreview { event, span } = self.calendar.preview()?;
        if fills_whole_days(event) {
            return None;
        }
        let segment = day_segment(*span, date, tz)?;
        let is_stacked = segment.1 - segment.0 >= STACKED_PREVIEW_MINUTES;
        let hue = ProjectHue::from_hex(event.calendar_color_hex);
        Some(
            self.render_floating_card(date, segment, cx)
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(6.0))
                        .min_w_0()
                        .child(Dot::project(hue).size(6.0))
                        .child(
                            div()
                                .min_w_0()
                                .truncate()
                                .text_size(px(TypeScale::XS))
                                .font_weight(FontWeight::MEDIUM)
                                .child(event.summary.clone()),
                        ),
                )
                .child(
                    div()
                        .flex_shrink_0()
                        .when(is_stacked, |el| el.pl(px(12.0)))
                        .text_color(colors.text_2)
                        .child(format_time_range(span.0, span.1, tz)),
                ),
        )
    }

    fn render_event_card(
        &self,
        event: &CalendarEventCardVm,
        date: NaiveDate,
        placement: TimedPlacement,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let colors = cx.noon().colors;
        let tz = self.calendar.tz;
        let event_id = event.event_id;
        let minutes = placement.end_min - placement.start_min;
        let height = minutes_to_px(minutes) - px(2.0);
        let is_one_line_tight = minutes < 25;
        let shows_time = minutes >= 55;
        let shows_location = minutes >= 75;
        let lane_width = 1.0 / placement.lane_count.max(1) as f32;
        let status = event.self_rsvp;
        let is_tentative = matches!(
            status,
            Some(RsvpStatus::NeedsAction | RsvpStatus::Tentative)
        );
        let declined = status == Some(RsvpStatus::Declined);
        let is_source = self.calendar.is_drawn_elsewhere(event);
        let hue = ProjectHue::from_hex(event.calendar_color_hex);
        let (pressed, opened, asked) = (event.clone(), event.clone(), event.clone());
        let join = (self.calendar.view == CalendarViewMode::Day && minutes >= 30)
            .then(|| join_button(event, "day", cx))
            .flatten();

        let card = div()
            .id(SharedString::from(format!(
                "event-{}-{}",
                event.event_id,
                event.start_utc.timestamp()
            )))
            .debug_selector(move || format!("event-card-{event_id}-{date}"))
            .size_full()
            .overflow_hidden()
            .rounded(px(Radius::XS))
            .border_1()
            .border_color(colors.border_strong)
            .when(is_tentative, |el| el.border_dashed())
            .when(self.calendar.is_selected(event), |el| {
                el.border_color(colors.info.base).bg(colors.info.soft)
            })
            .when(declined, |el| el.opacity(0.5))
            .px(px(6.0))
            .py(px(match (is_one_line_tight, shows_time) {
                (true, _) => 0.0,
                (false, true) => 5.0,
                (false, false) => 2.0,
            }))
            .flex()
            .flex_col()
            .gap(px(1.0))
            .text_size(px(if is_one_line_tight {
                TypeScale::XS2
            } else {
                TypeScale::XS
            }))
            .line_height(px(if is_one_line_tight { 13.0 } else { 16.0 }))
            .cursor_pointer()
            .hover(|style| style.bg(colors.surface_2))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, mouse: &MouseDownEvent, _, cx| {
                    this.press_event(&pressed, EventDragKind::MoveTime, mouse, cx)
                }),
            )
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(move |this, mouse: &MouseDownEvent, window, cx| {
                    this.open_event_menu(&asked, mouse, window, cx)
                }),
            )
            .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
                this.open_clicked_event(&opened, window, cx)
            }))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(6.0))
                    .min_w_0()
                    .child(Dot::project(hue).size(6.0))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .font_weight(FontWeight::MEDIUM)
                            .when(declined, |el| el.line_through())
                            .child(event.summary.clone()),
                    )
                    .children(join),
            )
            .when(shows_time, |el| {
                el.child(
                    div()
                        .pl(px(12.0))
                        .truncate()
                        .text_size(px(TypeScale::XS2))
                        .text_color(colors.text_3)
                        .font_features(tabular_nums())
                        .child(format_time_range(event.start_utc, event.end_utc, tz)),
                )
            })
            .when_some(
                event.location.clone().filter(|_| shows_location),
                |el, location| {
                    el.child(
                        div()
                            .pl(px(12.0))
                            .truncate()
                            .text_size(px(TypeScale::XS2))
                            .text_color(colors.text_3)
                            .child(location),
                    )
                },
            );

        div()
            .group("event-card")
            .absolute()
            .top(minutes_to_px(placement.start_min) + px(1.0))
            .h(height)
            .left(relative(placement.lane as f32 * lane_width))
            .w(relative(lane_width))
            .pl(px(2.0))
            .pr(px(4.0))
            .when(is_source, |el| el.opacity(DRAGGED_SOURCE_OPACITY))
            .child(
                // Hover tints are translucent, so the hour lines need something solid above them.
                div()
                    .size_full()
                    .rounded(px(Radius::XS))
                    .bg(colors.surface)
                    .child(card),
            )
            .children(self.render_resize_handle(event, date, height, cx))
            .into_any_element()
    }

    /// The bottom edge of a card. Only the day an event ends on has one.
    fn render_resize_handle(
        &self,
        event: &CalendarEventCardVm,
        date: NaiveDate,
        card_height: Pixels,
        cx: &mut Context<Self>,
    ) -> Option<impl IntoElement + use<>> {
        let ends_here = event.end_utc <= local_day_bounds(date, self.calendar.tz).1;
        if !event.is_writable || !ends_here {
            return None;
        }
        let colors = cx.noon().colors;
        let event_id = event.event_id;
        let pressed = event.clone();
        Some(
            div()
                .debug_selector(move || format!("event-resize-{event_id}-{date}"))
                .absolute()
                .bottom_0()
                .left(px(2.0))
                .right(px(4.0))
                .h(px(RESIZE_HANDLE_HEIGHT).min(card_height / 3.0))
                .flex()
                .items_end()
                .justify_center()
                .pb(px(2.0))
                .occlude()
                .cursor(CursorStyle::ResizeUpDown)
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, mouse: &MouseDownEvent, _, cx| {
                        this.press_event(&pressed, EventDragKind::ResizeEnd, mouse, cx)
                    }),
                )
                .child(
                    div()
                        .w(px(20.0))
                        .h(px(2.0))
                        .rounded_full()
                        .bg(colors.text_3)
                        .opacity(0.0)
                        .group_hover("event-card", |style| style.opacity(1.0)),
                ),
        )
    }

    fn render_month(&self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let colors = cx.noon().colors;
        let today = today_in(self.calendar.tz);
        let dates = visible_dates(CalendarViewMode::Month, self.calendar.anchor);
        let cell_height = (window.viewport_size().height / px(1.0) - MONTH_CHROME_HEIGHT) / 6.0;
        let slots = ((cell_height - MONTH_CELL_HEADER_HEIGHT) / (MONTH_EVENT_HEIGHT + 1.0))
            .floor()
            .max(1.0) as usize;

        let weekday_row = div()
            .flex_shrink_0()
            .flex()
            .h(px(28.0))
            .border_b_1()
            .border_color(colors.border)
            .children(dates.iter().take(7).map(|date| {
                div()
                    .flex_1()
                    .flex()
                    .items_center()
                    .px(px(8.0))
                    .text_size(px(TypeScale::XS2))
                    .text_color(colors.text_3)
                    .child(date.format("%a").to_string())
            }));
        let weeks: Vec<_> = dates
            .chunks(7)
            .enumerate()
            .map(|(row, week)| {
                let cells: Vec<_> = week
                    .iter()
                    .enumerate()
                    .map(|(column, date)| {
                        self.render_month_cell(*date, today, slots, cx)
                            .when(column > 0, |el| el.border_l_1().border_color(colors.border))
                    })
                    .collect();
                div()
                    .flex_1()
                    .min_h_0()
                    .flex()
                    .when(row > 0, |el| el.border_t_1().border_color(colors.border))
                    .children(cells)
            })
            .collect();

        div()
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .child(weekday_row)
            .child(
                div()
                    .relative()
                    .flex_1()
                    .min_h_0()
                    .flex()
                    .flex_col()
                    .child(self.render_day_area_probe())
                    .children(weeks),
            )
            .into_any_element()
    }

    fn render_month_cell(
        &self,
        date: NaiveDate,
        today: NaiveDate,
        slots: usize,
        cx: &mut Context<Self>,
    ) -> gpui::Stateful<gpui::Div> {
        let colors = cx.noon().colors;
        let tz = self.calendar.tz;
        let in_month = date.month() == self.calendar.anchor.month();
        let is_today = date == today;
        let mut events: Vec<CalendarEventCardVm> =
            self.calendar.events_on(date, tz).cloned().collect();
        events.sort_by_key(|event| (!fills_whole_days(event), event.start_utc));
        let preview = self.render_line_preview(date, false, cx);
        let slots = slots.saturating_sub(usize::from(preview.is_some()));
        let visible = if events.len() > slots {
            slots.saturating_sub(1)
        } else {
            events.len()
        };
        let hidden = events.len() - visible;
        let lines: Vec<_> = events
            .into_iter()
            .take(visible)
            .map(|event| self.render_event_line("month", date, event, cx))
            .collect();

        div()
            .id(SharedString::from(format!("month-cell-{date}")))
            .debug_selector(move || format!("month-cell-{date}"))
            .flex_1()
            .min_w_0()
            .overflow_hidden()
            .p(px(3.0))
            .flex()
            .flex_col()
            .gap(px(1.0))
            .when(preview.is_some(), |el| el.bg(colors.tint))
            .hover(|style| style.bg(colors.tint))
            .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
                if !this.calendar.press_became_drag {
                    this.create_event_at(date, (9 * 60, 10 * 60), window, cx)
                }
            }))
            .child(
                div().flex().flex_shrink_0().child(
                    div()
                        .id(SharedString::from(format!("month-date-{date}")))
                        .min_w(px(22.0))
                        .h(px(22.0))
                        .px(px(4.0))
                        .flex()
                        .items_center()
                        .justify_center()
                        .rounded_full()
                        .text_size(px(TypeScale::XS))
                        .font_features(tabular_nums())
                        .text_color(match (is_today, in_month) {
                            (true, _) => colors.accent_fg,
                            (false, true) => colors.text_1,
                            (false, false) => colors.text_4,
                        })
                        .when(is_today, |el| {
                            el.bg(colors.accent).font_weight(FontWeight::MEDIUM)
                        })
                        .cursor_pointer()
                        .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                            cx.stop_propagation();
                            this.show_calendar_range(CalendarViewMode::Day, date, cx)
                        }))
                        .child(date.day().to_string()),
                ),
            )
            .children(preview)
            .children(lines)
            .when(hidden > 0, |el| {
                el.child(
                    div()
                        .id(SharedString::from(format!("month-more-{date}")))
                        .h(px(MONTH_EVENT_HEIGHT))
                        .px(px(5.0))
                        .flex()
                        .items_center()
                        .text_size(px(TypeScale::XS2))
                        .text_color(colors.text_3)
                        .cursor_pointer()
                        .hover(|style| style.text_color(colors.text_1))
                        .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                            cx.stop_propagation();
                            this.show_calendar_range(CalendarViewMode::Day, date, cx)
                        }))
                        .child(format!("{hidden} more")),
                )
            })
    }

    fn render_mini_month(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let colors = cx.noon().colors;
        let today = today_in(self.calendar.tz);
        let month = self.calendar.mini_month;
        let selected = visible_dates(self.calendar.view, self.calendar.anchor);
        let highlights_range = self.calendar.view != CalendarViewMode::Month;
        let dates: Vec<NaiveDate> = month_grid_start(month).iter_days().take(42).collect();

        let weeks = dates.chunks(7).map(|week| {
            div().flex().children(week.iter().map(|date| {
                let date = *date;
                let is_today = date == today;
                let in_range = highlights_range && selected.contains(&date);
                div()
                    .id(SharedString::from(format!("mini-{date}")))
                    .flex_1()
                    .h(px(26.0))
                    .flex()
                    .items_center()
                    .justify_center()
                    .cursor_pointer()
                    .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
                        this.show_calendar_range(this.calendar.view, date, cx);
                        this.focus_primary(window, cx);
                    }))
                    .child(
                        div()
                            .size(px(24.0))
                            .flex()
                            .items_center()
                            .justify_center()
                            .rounded_full()
                            .text_size(px(TypeScale::XS2))
                            .font_features(tabular_nums())
                            .text_color(match (is_today, date.month() == month.month()) {
                                (true, _) => colors.accent_fg,
                                (false, true) => colors.text_1,
                                (false, false) => colors.text_4,
                            })
                            .when(in_range && !is_today, |el| el.bg(colors.surface_2))
                            .when(is_today, |el| el.bg(colors.accent))
                            .when(!is_today, |el| el.hover(|style| style.bg(colors.surface_3)))
                            .child(date.day().to_string()),
                    )
            }))
        });
        let weekday_labels = dates.iter().take(7).map(|date| {
            div()
                .flex_1()
                .flex()
                .justify_center()
                .text_size(px(TypeScale::XS2))
                .text_color(colors.text_3)
                .child(date.format("%a").to_string()[..1].to_string())
        });
        let page = |id: &'static str, icon: IconName, tip: &'static str, steps: i32| {
            IconButton::new(id, icon)
                .size(24.0)
                .icon_size(14.0)
                .tooltip(tip)
                .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                    this.calendar.mini_month =
                        shift_anchor(CalendarViewMode::Month, this.calendar.mini_month, steps);
                    cx.notify();
                }))
        };

        div()
            .px(px(12.0))
            .pt(px(12.0))
            .flex()
            .flex_col()
            .gap(px(4.0))
            .child(
                div()
                    .flex()
                    .items_center()
                    .pl(px(6.0))
                    .pb(px(4.0))
                    .child(
                        div()
                            .flex_1()
                            .text_size(px(TypeScale::SM))
                            .font_weight(FontWeight::MEDIUM)
                            .child(month.format("%B %Y").to_string()),
                    )
                    .child(page(
                        "mini-prev",
                        IconName::ChevronLeft,
                        "Previous month",
                        -1,
                    ))
                    .child(page("mini-next", IconName::ChevronRight, "Next month", 1)),
            )
            .child(div().flex().children(weekday_labels))
            .children(weeks)
    }

    fn render_calendar_toggle(
        &self,
        calendar: &Calendar,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let colors = cx.noon().colors;
        let calendar_id = calendar.id;
        let visible = calendar.is_visible;
        let hue = ProjectHue::from_hex(calendar.color_hex);
        div()
            .id(SharedString::from(format!("calendar-toggle-{calendar_id}")))
            .h(px(30.0))
            .mx(px(8.0))
            .px(px(8.0))
            .flex()
            .items_center()
            .gap(px(10.0))
            .rounded(px(Radius::SM))
            .text_size(px(TypeScale::SM))
            .text_color(if visible {
                colors.text_1
            } else {
                colors.text_3
            })
            .cursor_pointer()
            .hover(|style| style.bg(colors.surface))
            .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                this.toggle_calendar_visibility(calendar_id, !visible, cx)
            }))
            .child(if visible {
                Dot::project(hue).size(8.0)
            } else {
                Dot::muted().size(8.0)
            })
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .child(calendar.display_name.clone()),
            )
            .child(
                Icon::new(if visible {
                    IconName::Eye
                } else {
                    IconName::EyeOff
                })
                .size(14.0)
                .color(if visible {
                    colors.text_3
                } else {
                    colors.text_4
                }),
            )
    }

    pub(crate) fn render_calendar_sidebar(
        &mut self,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let colors = cx.noon().colors;
        let groups: Vec<_> = self
            .accounts
            .iter()
            .filter_map(|account| {
                let rows: Vec<_> = self
                    .calendar
                    .calendars
                    .iter()
                    .filter(|calendar| calendar.account_id == account.id)
                    .map(|calendar| self.render_calendar_toggle(calendar, cx).into_any_element())
                    .collect();
                (!rows.is_empty()).then(|| {
                    div()
                        .flex()
                        .flex_col()
                        .child(
                            div()
                                .px(px(16.0))
                                .pt(px(16.0))
                                .pb(px(6.0))
                                .truncate()
                                .text_size(px(TypeScale::XS2))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(colors.text_3)
                                .child(account.primary_email.clone()),
                        )
                        .children(rows)
                })
            })
            .collect();

        div()
            .id("calendar-sidebar")
            .size_full()
            .flex()
            .flex_col()
            .overflow_y_scroll()
            .pb(px(12.0))
            .child(self.render_mini_month(cx))
            .children(groups)
            .into_any_element()
    }

    pub(crate) fn on_calendar_today(
        &mut self,
        _: &CalendarToday,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.go_to_today(cx)
    }

    pub(crate) fn on_calendar_prev(
        &mut self,
        _: &CalendarPrev,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.page_calendar(-1, cx)
    }

    pub(crate) fn on_calendar_next(
        &mut self,
        _: &CalendarNext,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.page_calendar(1, cx)
    }

    pub(crate) fn on_calendar_day_view(
        &mut self,
        _: &CalendarDayView,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.set_calendar_view(CalendarViewMode::Day, cx)
    }

    pub(crate) fn on_calendar_work_week_view(
        &mut self,
        _: &CalendarWorkWeekView,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.set_calendar_view(CalendarViewMode::WorkWeek, cx)
    }

    pub(crate) fn on_calendar_week_view(
        &mut self,
        _: &CalendarWeekView,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.set_calendar_view(CalendarViewMode::Week, cx)
    }

    pub(crate) fn on_calendar_month_view(
        &mut self,
        _: &CalendarMonthView,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.set_calendar_view(CalendarViewMode::Month, cx)
    }
}
