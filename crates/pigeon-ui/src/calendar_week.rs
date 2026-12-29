use chrono::{Datelike, NaiveDate, Utc};
use gpui::{
    AnyElement, ClickEvent, Context, CursorStyle, MouseButton, MouseDownEvent, Pixels, Role,
    SharedString, div, prelude::*, px, relative,
};
use noon::{
    EventAnswer, EventLook, EventSurface, FontWeight, NoonAppExt, ProjectHue, Radius, TypeScale,
    composite_over, tabular_nums,
};
use pigeon_core::ical::local_day_bounds;

use crate::bridge::CalendarEventCardVm;
use crate::calendar::{CalendarViewMode, HOUR_HEIGHT, minute_now, minutes_to_px, today_in};
use crate::calendar_drag::{CalendarDrag, EventDragKind, EventPreview};
use crate::calendar_event_row::{
    DRAGGED_SOURCE_OPACITY, EVENT_ROW_GAP, EVENT_ROW_PITCH, EventRow, event_answer, place_stretch,
};
use crate::calendar_lanes::{Stretch, lane_count, pack_lanes};
use crate::calendar_layout::{
    DAY_MINUTES, EventSpan, TimedPlacement, day_segment, fills_whole_days, format_time_range,
    place_timed_events,
};
use crate::calendar_menu::join_button;
use crate::local_time::local_time;
use crate::workspace::PigeonWorkspace;

pub(crate) const DAY_HEADER_HEIGHT: f32 = 48.0;
const GUTTER_WIDTH: f32 = 56.0;
const GUTTER_INSET: f32 = 8.0;
const HOUR_LABEL_HEIGHT: f32 = 16.0;
const STRIP_PADDING: f32 = 4.0;
const STRIP_MIN_HEIGHT: f32 = 30.0;
/// More lanes than this scroll.
const STRIP_MAX_LANES: f32 = 5.5;
const RESIZE_HANDLE_HEIGHT: f32 = 8.0;
const NOW_LINE_HEIGHT: f32 = 2.0;
const NOW_DOT_SIZE: f32 = 10.0;
const STACKED_PREVIEW_MINUTES: i64 = 45;
/// Shorter cards have one line of small text.
const TIGHT_CARD_MINUTES: i64 = 25;
const TIME_LINE_MINUTES: i64 = 55;
const LOCATION_LINE_MINUTES: i64 = 75;

impl PigeonWorkspace {
    /// The color of a day in the grid: its place in the work schedule, and today's tint over it.
    pub(crate) fn day_surface(&self, date: NaiveDate, cx: &Context<Self>) -> gpui::Hsla {
        let calendar = cx.noon().colors.calendar;
        let base = if self.calendar.work_schedule.is_work_day(date.weekday()) {
            calendar.work
        } else {
            calendar.off
        };
        if date == today_in(self.calendar.tz) {
            composite_over(calendar.today, base)
        } else {
            base
        }
    }

    fn render_day_heading(&self, date: NaiveDate, cx: &mut Context<Self>) -> AnyElement {
        let colors = cx.noon().colors;
        let is_today = date == today_in(self.calendar.tz);
        let is_work_day = self.calendar.work_schedule.is_work_day(date.weekday());
        let (weekday_color, day_color) = match (is_today, is_work_day) {
            (true, _) => (colors.accent_fg, colors.accent_fg),
            (false, true) => (colors.text_2, colors.text_1),
            (false, false) => (colors.text_3, colors.text_3),
        };
        div()
            .id(SharedString::from(format!("day-heading-{date}")))
            .debug_selector(move || format!("day-heading-{date}"))
            .flex_1()
            .min_w_0()
            .h_full()
            .flex()
            .items_center()
            .justify_center()
            .border_l_1()
            .border_color(colors.calendar.day_line)
            .bg(self.day_surface(date, cx))
            .cursor_pointer()
            .hover(|style| style.bg(colors.surface_2))
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                this.show_calendar_range(CalendarViewMode::Day, date, cx)
            }))
            .child(
                div()
                    .h(px(28.0))
                    .px(px(12.0))
                    .flex()
                    .items_center()
                    .gap(px(6.0))
                    .rounded(px(Radius::FULL))
                    .when(is_today, |el| el.bg(colors.accent))
                    .text_size(px(TypeScale::SM))
                    .text_color(weekday_color)
                    .child(date.format("%a").to_string())
                    .child(
                        div()
                            .text_size(px(TypeScale::LG))
                            .font_weight(FontWeight::SEMIBOLD)
                            .font_features(tabular_nums())
                            .text_color(day_color)
                            .child(date.day().to_string()),
                    ),
            )
            .into_any_element()
    }

    /// Events that take whole days, as bars across the days on screen.
    fn render_all_day_strip(&self, dates: &[NaiveDate], cx: &mut Context<Self>) -> gpui::Div {
        let colors = cx.noon().colors;
        let events = self.events_in_row(dates, fills_whole_days);
        let ranges: Vec<_> = events.iter().map(|(_, range)| *range).collect();
        let shown: Vec<(&CalendarEventCardVm, Stretch)> = pack_lanes(&ranges, dates)
            .into_iter()
            .map(|stretch| (events[stretch.index].0, stretch))
            .collect();
        let stretches: Vec<Stretch> = shown.iter().map(|(_, stretch)| *stretch).collect();
        let lanes = lane_count(&stretches) as f32;
        let height_of = |lanes: f32| {
            let lines = (lanes * EVENT_ROW_PITCH - EVENT_ROW_GAP).max(0.0);
            (lines + STRIP_PADDING * 2.0).max(STRIP_MIN_HEIGHT)
        };

        let days: Vec<_> = dates
            .iter()
            .map(|date| {
                let date = *date;
                div()
                    .id(SharedString::from(format!("all-day-{date}")))
                    .debug_selector(move || format!("all-day-{date}"))
                    .flex_1()
                    .min_w_0()
                    .h_full()
                    .border_l_1()
                    .border_color(colors.calendar.day_line)
                    .bg(if self.calendar.is_day_picked(date) {
                        composite_over(colors.info.soft, self.day_surface(date, cx))
                    } else {
                        self.day_surface(date, cx)
                    })
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, press: &MouseDownEvent, _, cx| {
                            this.press_day(date, press, cx)
                        }),
                    )
                    .on_click(cx.listener(move |this, click: &ClickEvent, _, cx| {
                        if this.calendar.is_double_click_on_background(click) {
                            this.create_all_day_event((date, date), cx)
                        }
                    }))
            })
            .collect();
        let rows: Vec<_> = shown
            .iter()
            .map(|(event, stretch)| {
                let row = EventRow {
                    surface: "all-day",
                    event,
                    first_day: dates[stretch.first_column],
                    starts_before: stretch.starts_before,
                    ends_after: stretch.ends_after,
                };
                place_stretch(stretch, dates.len()).child(self.render_event_row(row, cx))
            })
            .collect();
        let preview = self.render_row_preview("all-day", dates, &shown, fills_whole_days, cx);

        div()
            .flex_shrink_0()
            .flex()
            .border_b_1()
            .border_color(colors.border_strong)
            .child(
                div()
                    .w(px(GUTTER_WIDTH))
                    .flex_shrink_0()
                    .pt(px(STRIP_PADDING))
                    .pr(px(GUTTER_INSET))
                    .h(px(STRIP_MIN_HEIGHT))
                    .flex()
                    .items_center()
                    .justify_end()
                    .pb(px(STRIP_PADDING))
                    .text_size(px(TypeScale::XS2))
                    .text_color(colors.text_2)
                    .child("All day"),
            )
            .child(
                div()
                    .id("all-day-strip")
                    .debug_selector(|| "all-day-strip".to_string())
                    .flex_1()
                    .min_w_0()
                    .max_h(px(height_of(STRIP_MAX_LANES)))
                    .overflow_y_scroll()
                    .child(
                        div()
                            .relative()
                            .h(px(height_of(lanes)))
                            .flex()
                            .children(days)
                            .child(
                                div()
                                    .absolute()
                                    .left_0()
                                    .right_0()
                                    .top(px(STRIP_PADDING))
                                    .bottom_0()
                                    .children(rows)
                                    .children(preview),
                            ),
                    ),
            )
    }

    fn render_hour_labels(&self, shows_today: bool, cx: &Context<Self>) -> Vec<AnyElement> {
        let colors = cx.noon().colors;
        let tz = self.calendar.tz;
        let now_top = minutes_to_px(minute_now(tz));
        let label = |center: Pixels| {
            div()
                .absolute()
                .right(px(GUTTER_INSET))
                .top(center - px(HOUR_LABEL_HEIGHT / 2.0))
                .h(px(HOUR_LABEL_HEIGHT))
                .flex()
                .items_center()
                .text_size(px(TypeScale::XS2))
                .font_features(tabular_nums())
        };
        let hours = (1..24_u8).filter_map(|hour| {
            let center = minutes_to_px(i64::from(hour) * 60);
            let is_under_now = shows_today && (center - now_top).abs() < px(12.0);
            (!is_under_now).then(|| {
                label(center)
                    .text_color(if self.calendar.work_schedule.is_working_hour(hour) {
                        colors.text_2
                    } else {
                        colors.text_3
                    })
                    .child(format!("{hour:02}:00"))
                    .into_any_element()
            })
        });
        let now = shows_today.then(|| {
            label(now_top)
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(colors.danger.text)
                .child(Utc::now().with_timezone(&tz).format("%H:%M").to_string())
                .into_any_element()
        });
        hours.chain(now).collect()
    }

    pub(crate) fn render_time_grid(&self, cx: &mut Context<Self>) -> AnyElement {
        let colors = cx.noon().colors;
        let today = today_in(self.calendar.tz);
        let dates = self.calendar.dates();
        let shows_today = dates.contains(&today);
        let headings: Vec<_> = dates
            .iter()
            .map(|date| self.render_day_heading(*date, cx))
            .collect();
        let columns: Vec<_> = dates
            .iter()
            .map(|date| self.render_day_column(*date, shows_today, cx))
            .collect();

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
                    .border_color(colors.calendar.hour_line)
                    .child(div().w(px(GUTTER_WIDTH)).flex_shrink_0())
                    .children(headings),
            )
            .child(self.render_all_day_strip(&dates, cx))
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
                            .h(minutes_to_px(DAY_MINUTES))
                            .child(
                                div()
                                    .relative()
                                    .w(px(GUTTER_WIDTH))
                                    .h_full()
                                    .flex_shrink_0()
                                    .children(self.render_hour_labels(shows_today, cx)),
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

    /// The hours of a work day before and after work. Other days are off as a whole.
    fn render_off_hours(&self, date: NaiveDate, cx: &Context<Self>) -> Vec<gpui::Div> {
        let calendar = cx.noon().colors.calendar;
        let schedule = self.calendar.work_schedule;
        if !schedule.is_work_day(date.weekday()) {
            return Vec::new();
        }
        let color = if date == today_in(self.calendar.tz) {
            composite_over(calendar.today, calendar.off)
        } else {
            calendar.off
        };
        let work_starts = i64::from(schedule.work_day_start_hour) * 60;
        let work_ends = i64::from(schedule.work_day_end_hour) * 60;
        [(0, work_starts), (work_ends, DAY_MINUTES)]
            .into_iter()
            .enumerate()
            .filter(|(_, (from, until))| from < until)
            .map(|(index, (from, until))| {
                div()
                    .debug_selector(move || format!("off-hours-{date}-{index}"))
                    .absolute()
                    .left_0()
                    .right_0()
                    .top(minutes_to_px(from))
                    .h(minutes_to_px(until - from))
                    .bg(color)
            })
            .collect()
    }

    fn render_now_line(&self, is_today: bool, cx: &Context<Self>) -> gpui::Div {
        let calendar = cx.noon().colors.calendar;
        let center = minutes_to_px(minute_now(self.calendar.tz));
        let line = div().absolute().left_0().right_0();
        if !is_today {
            return line.top(center).h(px(1.0)).bg(calendar.now.opacity(0.4));
        }
        line.debug_selector(|| "now-line".to_string())
            .top(center - px(NOW_LINE_HEIGHT / 2.0))
            .h(px(NOW_LINE_HEIGHT))
            .bg(calendar.now)
            .child(
                div()
                    .absolute()
                    .left(px(-NOW_DOT_SIZE / 2.0))
                    .top(px((NOW_LINE_HEIGHT - NOW_DOT_SIZE) / 2.0))
                    .size(px(NOW_DOT_SIZE))
                    .rounded_full()
                    .border_2()
                    .border_color(calendar.work)
                    .bg(calendar.now),
            )
    }

    fn render_day_column(
        &self,
        date: NaiveDate,
        shows_today: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let colors = cx.noon().colors;
        let tz = self.calendar.tz;
        let timed: Vec<&CalendarEventCardVm> = self
            .events_in_row(&[date], |event| !fills_whole_days(event))
            .into_iter()
            .map(|(event, _)| event)
            .collect();
        let spans: Vec<EventSpan> = timed
            .iter()
            .map(|event| (event.start_utc, event.end_utc))
            .collect();
        let cards: Vec<_> = place_timed_events(&spans, date, tz)
            .into_iter()
            .map(|placement| self.render_event_card(timed[placement.index], date, placement, cx))
            .collect();
        let lines = (1..48).map(|half_hour| {
            div()
                .absolute()
                .left_0()
                .right_0()
                .top(px(half_hour as f32 * HOUR_HEIGHT / 2.0))
                .h(px(1.0))
                .bg(if half_hour % 2 == 0 {
                    colors.calendar.hour_line
                } else {
                    colors.calendar.half_hour_line
                })
        });
        let now_line =
            shows_today.then(|| self.render_now_line(date == today_in(self.calendar.tz), cx));

        div()
            .id(SharedString::from(format!("day-column-{date}")))
            .debug_selector(move || format!("day-column-{date}"))
            .relative()
            .flex_1()
            .min_w_0()
            .h_full()
            .border_l_1()
            .border_color(colors.calendar.day_line)
            .bg(self.day_surface(date, cx))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, event: &MouseDownEvent, _, cx| {
                    this.press_empty_slot(date, event, cx)
                }),
            )
            .children(self.render_off_hours(date, cx))
            .children(lines)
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
        surface: EventSurface,
        cx: &Context<Self>,
    ) -> gpui::Div {
        let tokens = cx.noon();
        let is_stacked = end_min - start_min >= STACKED_PREVIEW_MINUTES;
        surface
            .selected(true)
            .paint(div(), &tokens.colors)
            .debug_selector(move || format!("event-preview-{date}"))
            .absolute()
            .left(px(2.0))
            .right(px(4.0))
            .top(minutes_to_px(start_min) + px(1.0))
            .h((minutes_to_px(end_min - start_min) - px(2.0)).max(px(12.0)))
            .shadow(tokens.shadows.lift)
            .pl(px(EventSurface::TEXT_INSET_PX))
            .pr(px(6.0))
            .flex()
            .when(is_stacked, |el| el.flex_col().py(px(4.0)))
            .when(!is_stacked, |el| el.items_center().gap(px(6.0)))
            .text_size(px(TypeScale::XS))
            .line_height(px(16.0))
            .font_features(tabular_nums())
    }

    /// The slot being drawn for a new event.
    fn render_slot_preview(&self, date: NaiveDate, cx: &Context<Self>) -> Option<gpui::Div> {
        let Some(CalendarDrag::Create {
            date: pressed_date,
            slot,
            is_drawing: true,
            ..
        }) = &self.calendar.drag
        else {
            return None;
        };
        (*pressed_date == date).then(|| {
            let clock = |minute: i64| format!("{:02}:{:02}", minute / 60 % 24, minute % 60);
            let surface = EventSurface::new(self.new_event_hue(cx), EventLook::Card);
            self.render_floating_card(date, *slot, surface, cx)
                .child(div().font_weight(FontWeight::MEDIUM).child("New event"))
                .child(div().text_color(cx.noon().colors.text_2).child(format!(
                    "{} – {}",
                    clock(slot.0),
                    clock(slot.1)
                )))
        })
    }

    /// The part of the dragged event that falls on `date`.
    fn render_timed_preview(&self, date: NaiveDate, cx: &Context<Self>) -> Option<gpui::Div> {
        let tz = self.calendar.tz;
        let EventPreview { event, span } = self.calendar.preview()?;
        if fills_whole_days(event) {
            return None;
        }
        let segment = day_segment(*span, date, tz)?;
        let hue = ProjectHue::from_hex(event.calendar_color_hex);
        let surface = EventSurface::new(hue, EventLook::Card).answer(event_answer(event));
        Some(
            self.render_floating_card(date, segment, surface, cx)
                .child(
                    div()
                        .min_w_0()
                        .truncate()
                        .font_weight(FontWeight::MEDIUM)
                        .child(event.summary.clone()),
                )
                .child(
                    div()
                        .flex_shrink_0()
                        .text_color(cx.noon().colors.text_2)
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
        let (day_start, day_end) = local_day_bounds(date, tz);
        let starts_before = event.start_utc < day_start;
        let ends_after = event.end_utc > day_end;
        let minutes = placement.end_min - placement.start_min;
        let gap = |is_open: bool| if is_open { 0.0 } else { 1.0 };
        let height = minutes_to_px(minutes) - px(gap(starts_before) + gap(ends_after));
        let is_tight = minutes < TIGHT_CARD_MINUTES;
        let has_time_line = minutes >= TIME_LINE_MINUTES;
        let lane_width = 1.0 / placement.lane_count.max(1) as f32;
        let surface = EventSurface::new(
            ProjectHue::from_hex(event.calendar_color_hex),
            EventLook::Card,
        )
        .answer(event_answer(event))
        .selected(self.calendar.is_selected(event))
        .starts_before(starts_before)
        .ends_after(ends_after);
        let is_declined = event_answer(event) == EventAnswer::Declined;
        let detail = surface.detail_color(&colors);
        let hover_fill = surface.hover_fill(&colors);
        let time = format_time_range(event.start_utc, event.end_utc, tz);
        let label = format!("{}, {time}", event.summary);
        let (pressed, opened, asked) = (event.clone(), event.clone(), event.clone());
        let join = (self.calendar.view == CalendarViewMode::Day && minutes >= 30)
            .then(|| join_button(event, "day", cx))
            .flatten();
        let detail_line = |text: String| {
            div()
                .truncate()
                .text_size(px(TypeScale::XS2))
                .text_color(detail)
                .font_features(tabular_nums())
                .child(text)
        };
        let inline_time = (!is_tight && !has_time_line && placement.lane_count == 1).then(|| {
            let start = local_time(event.start_utc, tz).format("%H:%M");
            detail_line(start.to_string()).flex_shrink_0()
        });

        let card = surface
            .paint(div(), &colors)
            .id(SharedString::from(format!(
                "event-{}-{}",
                event.event_id,
                event.start_utc.timestamp()
            )))
            .debug_selector(move || format!("event-card-{event_id}-{date}"))
            .role(Role::Button)
            .aria_label(label)
            .size_full()
            .pl(px(EventSurface::TEXT_INSET_PX))
            .pr(px(6.0))
            .py(px(match (is_tight, has_time_line) {
                (true, _) => 0.0,
                (false, true) => 4.0,
                (false, false) => 2.0,
            }))
            .flex()
            .flex_col()
            .gap(px(1.0))
            .text_size(px(if is_tight {
                TypeScale::XS2
            } else {
                TypeScale::XS
            }))
            .line_height(px(if is_tight { 13.0 } else { 16.0 }))
            .cursor_pointer()
            .hover(move |style| style.bg(hover_fill))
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
            .on_click(cx.listener(move |this, click: &ClickEvent, window, cx| {
                this.open_clicked_event(&opened, click, window, cx)
            }))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(6.0))
                    .min_w_0()
                    .child(
                        div()
                            .min_w_0()
                            .truncate()
                            .font_weight(FontWeight::SEMIBOLD)
                            .when(is_declined, |el| el.line_through())
                            .child(event.summary.clone()),
                    )
                    .children(inline_time)
                    .child(div().flex_1())
                    .children(join),
            )
            .when(has_time_line, |el| el.child(detail_line(time)))
            .when_some(
                event
                    .location
                    .clone()
                    .filter(|_| minutes >= LOCATION_LINE_MINUTES),
                |el, location| el.child(detail_line(location)),
            );

        div()
            .group("event-card")
            .absolute()
            .top(minutes_to_px(placement.start_min) + px(gap(starts_before)))
            .h(height)
            .left(relative(placement.lane as f32 * lane_width))
            .w(relative(lane_width))
            .pl(px(2.0))
            .pr(px(4.0))
            .when(self.calendar.is_drawn_elsewhere(event), |el| {
                el.opacity(DRAGGED_SOURCE_OPACITY)
            })
            .child(card)
            .children(self.render_resize_handle(event, height, date, cx))
            .into_any_element()
    }

    /// The bottom edge of a card. Only the day an event ends on has one.
    fn render_resize_handle(
        &self,
        event: &CalendarEventCardVm,
        card_height: Pixels,
        date: NaiveDate,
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
                        .bg(colors.text_2)
                        .opacity(0.0)
                        .group_hover("event-card", |style| style.opacity(1.0)),
                ),
        )
    }
}
