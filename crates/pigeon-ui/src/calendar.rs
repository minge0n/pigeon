use std::cell::Cell;
use std::collections::BTreeMap;
use std::rc::Rc;

use chrono::{DateTime, Datelike, Duration, NaiveDate, Utc};
use gpui::{
    Action, AnyElement, App, Bounds, ClickEvent, Context, ModifiersChangedEvent, MouseButton,
    MouseDownEvent, Pixels, Point, ScrollHandle, SharedString, Task, Window, div, point,
    prelude::*, px,
};
use noon::{
    Button, ButtonSize, Dot, FontWeight, Icon, IconButton, IconName, MotionDuration, MotionExt,
    NoonAppExt, ProjectHue, Radius, SETTLE_RISE_PX, Segment, SegmentedControl, SegmentedSize,
    ToastTone, TypeScale, tabular_nums,
};
use pigeon_core::ical::{Tz, clamp_calendar_timestamp};
use pigeon_core::model::{Calendar, CalendarId, EventId, WorkSchedule};

use crate::actions::*;
use crate::bridge::{CalendarEventCardVm, MailUiBackend};
use crate::calendar_drag::{CalendarDrag, EventPreview, PressSeries};
use crate::calendar_editor::{EventEditorTarget, new_event_calendar};
use crate::calendar_layout::{
    DAY_MINUTES, dates_bounds_utc, day_minute, event_dates, fills_whole_days, instant_at,
    opening_minute, range_label, shift_anchor, visible_dates,
};
use crate::calendar_week::DAY_HEADER_HEIGHT;
use crate::chrome::{TOOLBAR_HEIGHT, toolbar, toolbar_button, toolbar_group};
use crate::event_editor_window::{close_event_editors, next_slot, open_event_editor};
use crate::event_viewer::open_event_viewer;
use crate::local_time::local_time;
use crate::preferences::{Preferences, WeekStart};
use crate::shortcuts;
use crate::window_frame::content_size;
use crate::workspace::{PigeonWorkspace, WorkspaceMode};

pub(crate) const HOUR_HEIGHT: f32 = 52.0;
const COLLAPSED_CONTROLS_WIDTH: f32 = 320.0;
const TIGHT_TOOLBAR_WIDTH: f32 = 720.0;
const PALETTE_PILL_ROOM: f32 = 200.0;
/// Each fits the longest label of its view, such as "Wednesday, September 23, 2026".
const DAY_LABEL_WIDTH: f32 = 236.0;
const WEEK_LABEL_WIDTH: f32 = 188.0;
const MONTH_LABEL_WIDTH: f32 = 126.0;
const HOUR_LABEL_CLEARANCE: f32 = 12.0;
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
            Self::WorkWeek => "Work",
            Self::Week => "W",
            Self::Month => "M",
        }
    }

    const ALL: [Self; 4] = [Self::Day, Self::WorkWeek, Self::Week, Self::Month];

    fn label(self) -> &'static str {
        match self {
            Self::Day => "Day",
            Self::WorkWeek => "Work Week",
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
    pub(crate) work_schedule: WorkSchedule,
    pub(crate) week_start: WeekStart,
    pub(crate) mini_month: NaiveDate,
    /// The colors of the calendars that have something on each day of the mini calendar.
    pub(crate) day_colors: BTreeMap<NaiveDate, Vec<u32>>,
    calendars: Vec<Calendar>,
    events: Vec<CalendarEventCardVm>,
    pub(crate) today_events: Vec<CalendarEventCardVm>,
    generation: u64,
    pub(crate) scroll: ScrollHandle,
    has_opened_time_grid: bool,
    pub(crate) drag: Option<CalendarDrag>,
    /// The occurrence that was clicked or that a notification led to, until the user moves on.
    pub(crate) selected: Option<(EventId, DateTime<Utc>)>,
    /// The dropped event, shown at its new place while the user picks a recurrence scope.
    pub(crate) pending_preview: Option<EventPreview>,
    /// Set once a press moved or was cancelled, so its release does not also count as a click.
    pub(crate) press_became_drag: bool,
    pub(crate) press_series: PressSeries,
    pub(crate) pointer: Point<Pixels>,
    pub(crate) day_area: Rc<Cell<Bounds<Pixels>>>,
    pub(crate) autoscroll: Option<Task<()>>,
}

pub(crate) fn today_in(tz: Tz) -> NaiveDate {
    Utc::now().with_timezone(&tz).date_naive()
}

pub(crate) fn minute_now(tz: Tz) -> i64 {
    day_minute(Utc::now(), today_in(tz), tz)
}

/// How long a new event takes until the user changes that.
pub(crate) fn default_event_minutes(cx: &App) -> i64 {
    i64::from(Preferences::global(cx).default_event_mins)
}

pub(crate) fn minutes_to_px(minutes: i64) -> Pixels {
    px(minutes as f32 / 60.0 * HOUR_HEIGHT)
}

impl CalendarState {
    pub fn new(backend: &dyn MailUiBackend, preferences: &Preferences) -> Self {
        let tz = backend.display_timezone();
        let today = today_in(tz);
        Self {
            view: CalendarViewMode::Week,
            anchor: today,
            tz,
            work_schedule: preferences.work_schedule,
            week_start: preferences.week_start,
            day_colors: BTreeMap::new(),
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
            press_series: PressSeries::Elsewhere,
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

    /// The days on screen, in order. A work week leaves out the days off.
    pub fn dates(&self) -> Vec<NaiveDate> {
        visible_dates(self.view, self.anchor, &self.work_schedule, self.week_start)
    }

    /// The colors of up to three calendars with something on `date`, in the mini calendar.
    pub fn day_colors(&self, date: NaiveDate) -> &[u32] {
        self.day_colors
            .get(&date)
            .map(Vec::as_slice)
            .unwrap_or_default()
    }

    /// Whether a new event is being drawn across `date`.
    pub(crate) fn is_day_picked(&self, date: NaiveDate) -> bool {
        matches!(&self.drag, Some(CalendarDrag::Days { anchor, to, has_moved: true })
            if (*anchor.min(to)..=*anchor.max(to)).contains(&date))
    }

    pub(crate) fn is_selected(&self, event: &CalendarEventCardVm) -> bool {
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
    pub(crate) fn preview(&self) -> Option<&EventPreview> {
        match &self.drag {
            Some(CalendarDrag::Event(drag)) if drag.has_moved => Some(&drag.preview),
            _ => self.pending_preview.as_ref(),
        }
    }

    pub(crate) fn is_drawn_elsewhere(&self, event: &CalendarEventCardVm) -> bool {
        self.preview().is_some_and(|preview| {
            preview.event.event_id == event.event_id && preview.event.start_utc == event.start_utc
        })
    }

    fn set_anchor(&mut self, anchor: NaiveDate) {
        self.anchor = anchor;
        self.mini_month = anchor.with_day(1).unwrap_or(anchor);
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

    pub(crate) fn refresh_calendar(&mut self, cx: &mut Context<Self>) {
        let tz = self.backend.display_timezone();
        self.calendar.tz = tz;
        let preferences = Preferences::global(cx);
        self.calendar.work_schedule = preferences.work_schedule;
        self.calendar.week_start = preferences.week_start;
        let dates = self.calendar.dates();
        self.calendar.calendars = self.backend.calendars();
        self.calendar.events = load_events(self.backend.as_ref(), &dates, tz);
        self.calendar.today_events = load_events(self.backend.as_ref(), &[today_in(tz)], tz);
        self.refresh_day_colors();
    }

    pub(crate) fn show_calendar_range(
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
        let start_utc = clamp_calendar_timestamp(start_utc);
        let nearby = MOVED_EVENT_SEARCH;
        let occurrence = self
            .backend
            .list_calendar_occurrences(start_utc - nearby, start_utc + nearby, true)
            .into_iter()
            .filter(|event| event.event_id == event_id)
            .min_by_key(|event| (event.start_utc - start_utc).abs());
        let date = match &occurrence {
            Some(event) => event_dates(event, tz).0,
            None => local_time(start_utc, tz).date_naive(),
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

    pub(crate) fn open_selected_event(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        if let Some(event) = self.calendar.selected_event().cloned() {
            self.edit_event(event, cx);
        }
    }

    /// Opens an event in its editor window, or in a viewer window when it cannot be changed.
    pub(crate) fn edit_event(&mut self, event: CalendarEventCardVm, cx: &mut Context<Self>) {
        let target = EventEditorTarget::Edit(Box::new(event));
        open_event_editor(self.backend.clone(), target, cx);
    }

    pub(crate) fn view_event(&mut self, event: CalendarEventCardVm, cx: &mut Context<Self>) {
        open_event_viewer(self.backend.clone(), event, cx).detach();
    }

    /// One click shows what an event is about. Two open it in a window of its own.
    pub(crate) fn open_clicked_event(
        &mut self,
        event: &CalendarEventCardVm,
        click: &ClickEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.calendar.press_became_drag {
            return;
        }
        if click.click_count() >= 2 {
            self.close_overlay(window, cx);
            self.view_event(event.clone(), cx);
        } else {
            close_event_editors(cx);
            self.show_event_popover(event.clone(), click.position(), window, cx);
        }
    }

    pub(crate) fn create_event_at(
        &mut self,
        date: NaiveDate,
        (start_min, end_min): (i64, i64),
        cx: &mut Context<Self>,
    ) {
        let tz = self.calendar.tz;
        let target = EventEditorTarget::Create {
            start: instant_at(date, start_min, tz),
            end: instant_at(date, end_min, tz),
            is_all_day: false,
        };
        open_event_editor(self.backend.clone(), target, cx);
    }

    /// Starts an event that takes every day from the first to the last.
    pub(crate) fn create_all_day_event(
        &mut self,
        (first, last): (NaiveDate, NaiveDate),
        cx: &mut Context<Self>,
    ) {
        let tz = self.calendar.tz;
        let target = EventEditorTarget::Create {
            start: instant_at(first, 0, tz),
            end: instant_at(last, DAY_MINUTES, tz),
            is_all_day: true,
        };
        open_event_editor(self.backend.clone(), target, cx);
    }

    /// The color of the calendar that new events go to.
    pub(crate) fn new_event_hue(&self, cx: &App) -> ProjectHue {
        let chosen = Preferences::global(cx).default_calendar;
        new_event_calendar(&self.calendar.calendars, chosen).map_or(ProjectHue::Slate, |calendar| {
            ProjectHue::from_hex(calendar.color_hex)
        })
    }

    pub(crate) fn on_create_event(
        &mut self,
        _: &CreateEvent,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let tz = self.calendar.tz;
        let today = today_in(tz);
        let shows_today = self.calendar.dates().contains(&today);
        let date = if self.mode == WorkspaceMode::Mail || shows_today {
            today
        } else {
            self.calendar.anchor
        };
        self.create_event_at(date, next_slot(tz, cx), cx);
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
        let dates = self.calendar.dates();
        let now = dates.contains(&today_in(tz)).then(|| minute_now(tz));
        let first_event = self
            .calendar
            .events
            .iter()
            .filter(|event| !fills_whole_days(event))
            .map(|event| {
                let date = local_time(event.start_utc, tz).date_naive();
                day_minute(event.start_utc, date, tz)
            })
            .min();
        let grid_height = content_size(window).height - px(TOOLBAR_HEIGHT) - px(DAY_HEADER_HEIGHT);
        let visible_minutes = (grid_height / px(HOUR_HEIGHT) * 60.0) as i64;
        let schedule = self.calendar.work_schedule;
        let minute = opening_minute(&schedule, now, first_event, visible_minutes);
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
            .capture_any_mouse_down(cx.listener(|this, press: &MouseDownEvent, window, cx| {
                this.calendar.begin_press(press.click_count);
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
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, press: &MouseDownEvent, _, cx| {
                            this.press_background(press, cx);
                        }),
                    )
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

    /// Previous and Next come first and the label keeps its width, so nothing moves under the
    /// pointer while the user pages.
    fn render_calendar_navigation(&self, is_tight: bool, cx: &mut Context<Self>) -> gpui::Div {
        let view = self.calendar.view;
        let (tooltip_prev, tooltip_next) = match view {
            CalendarViewMode::Day => ("Previous day", "Next day"),
            CalendarViewMode::WorkWeek | CalendarViewMode::Week => ("Previous week", "Next week"),
            CalendarViewMode::Month => ("Previous month", "Next month"),
        };
        let page = |id: &'static str, icon, tooltip: &'static str, action: &dyn Action, steps| {
            div().debug_selector(move || id.to_string()).child(
                toolbar_button(id, icon)
                    .tooltip(tooltip)
                    .when_some(shortcuts::hint(action, cx), IconButton::shortcut)
                    .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                        this.page_calendar(steps, cx)
                    })),
            )
        };
        let arrows = toolbar_group()
            .child(page(
                "calendar-prev",
                IconName::ChevronLeft,
                tooltip_prev,
                &CalendarPrev,
                -1,
            ))
            .child(page(
                "calendar-next",
                IconName::ChevronRight,
                tooltip_next,
                &CalendarNext,
                1,
            ));
        let today = toolbar_group().child(
            div().debug_selector(|| "calendar-today".to_string()).child(
                Button::outline("calendar-today", "Today")
                    .size(ButtonSize::Xs)
                    .on_click(cx.listener(|this, _: &ClickEvent, _, cx| this.go_to_today(cx))),
            ),
        );
        let (label, width) = match view {
            CalendarViewMode::Day if is_tight => {
                let date = self.calendar.anchor.format("%a, %b %-d, %Y");
                (date.to_string(), WEEK_LABEL_WIDTH)
            }
            _ => {
                let schedule = self.calendar.work_schedule;
                let width = match view {
                    CalendarViewMode::Day => DAY_LABEL_WIDTH,
                    CalendarViewMode::Month => MONTH_LABEL_WIDTH,
                    CalendarViewMode::WorkWeek | CalendarViewMode::Week => WEEK_LABEL_WIDTH,
                };
                let week_start = self.calendar.week_start;
                let label = range_label(view, self.calendar.anchor, &schedule, week_start);
                (label, width)
            }
        };
        div()
            .min_w_0()
            .flex()
            .items_center()
            .gap(px(8.0))
            .child(arrows)
            .child(
                div()
                    .debug_selector(|| "calendar-range".to_string())
                    .w(px(width))
                    .flex_shrink(1.0)
                    .min_w_0()
                    .truncate()
                    .text_size(px(TypeScale::MD))
                    .font_weight(FontWeight::SEMIBOLD)
                    .font_features(tabular_nums())
                    .child(label),
            )
            .child(today)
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
        let room = self.content_width(window, cx) - controls_width;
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
                    .pl(px(10.0))
                    .child(self.render_calendar_navigation(is_tight, cx))
                    .child(div().flex_1())
                    .child(
                        toolbar_group().child(
                            SegmentedControl::new("calendar-views")
                                .size(SegmentedSize::Sm)
                                .segments(segments),
                        ),
                    )
                    .child(self.render_trailing_toolbar(room - PALETTE_PILL_ROOM, cx)),
            )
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
            .hover(|style| style.bg(colors.tint))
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
