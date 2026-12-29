use chrono::{Datelike, NaiveDate};
use gpui::{
    AnyElement, ClickEvent, Context, MouseButton, MouseDownEvent, SharedString, Window, div,
    prelude::*, px,
};
use noon::{FontWeight, NoonAppExt, Radius, TypeScale, tabular_nums};

use crate::bridge::CalendarEventCardVm;
use crate::calendar::{CalendarViewMode, default_event_minutes, today_in};
use crate::calendar_event_row::{
    EVENT_ROW_GAP, EVENT_ROW_HEIGHT, EVENT_ROW_PITCH, EventRow, place_stretch,
};
use crate::calendar_lanes::{Stretch, fit_lanes, pack_lanes};
use crate::chrome::TOOLBAR_HEIGHT;
use crate::window_frame::content_size;
use crate::workspace::PigeonWorkspace;

const WEEKDAY_ROW_HEIGHT: f32 = 28.0;
const DATE_ROW_HEIGHT: f32 = 28.0;
const WEEKS: usize = 6;
/// When an event starts that is made by a double-click on a day without a time of day.
const NEW_EVENT_START_MINUTE: i64 = 9 * 60;

impl PigeonWorkspace {
    pub(crate) fn render_month(&self, window: &Window, cx: &mut Context<Self>) -> AnyElement {
        let colors = cx.noon().colors;
        let dates = self.calendar.dates();
        let grid_height =
            content_size(window).height / px(1.0) - TOOLBAR_HEIGHT - WEEKDAY_ROW_HEIGHT;
        let room = grid_height / WEEKS as f32 - DATE_ROW_HEIGHT;
        let capacity = (room / EVENT_ROW_PITCH).floor().max(1.0) as usize;

        let schedule = self.calendar.work_schedule;
        let weekdays = dates.iter().take(7).enumerate().map(|(column, date)| {
            let is_work_day = schedule.is_work_day(date.weekday());
            div()
                .flex_1()
                .flex()
                .items_center()
                .px(px(9.0))
                .when(column > 0, |el| {
                    el.border_l_1().border_color(colors.calendar.day_line)
                })
                .bg(if is_work_day {
                    colors.calendar.work
                } else {
                    colors.calendar.off
                })
                .text_size(px(TypeScale::XS))
                .font_weight(FontWeight::MEDIUM)
                .text_color(if is_work_day {
                    colors.text_2
                } else {
                    colors.text_3
                })
                .child(date.format("%a").to_string())
        });
        let weeks: Vec<AnyElement> = dates
            .chunks(7)
            .map(|week| self.render_month_week(week, capacity, cx))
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
                    .h(px(WEEKDAY_ROW_HEIGHT))
                    .children(weekdays),
            )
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

    fn render_month_week(
        &self,
        week: &[NaiveDate],
        capacity: usize,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let colors = cx.noon().colors;
        let is_any = |_: &CalendarEventCardVm| true;
        let events = self.events_in_row(week, is_any);
        let ranges: Vec<_> = events.iter().map(|(_, range)| *range).collect();
        let fitted = fit_lanes(pack_lanes(&ranges, week), week.len(), capacity);
        let shown: Vec<(&CalendarEventCardVm, Stretch)> = fitted
            .shown
            .iter()
            .map(|stretch| (events[stretch.index].0, *stretch))
            .collect();

        let cells: Vec<_> = week
            .iter()
            .enumerate()
            .map(|(column, date)| {
                self.render_month_cell(*date, cx).when(column > 0, |el| {
                    el.border_l_1().border_color(colors.calendar.day_line)
                })
            })
            .collect();
        let rows: Vec<_> = shown
            .iter()
            .map(|(event, stretch)| {
                let row = EventRow {
                    surface: "month",
                    event,
                    first_day: week[stretch.first_column],
                    starts_before: stretch.starts_before,
                    ends_after: stretch.ends_after,
                };
                place_stretch(stretch, week.len()).child(self.render_event_row(row, cx))
            })
            .collect();
        let overflow: Vec<_> = fitted
            .hidden
            .iter()
            .enumerate()
            .filter(|(_, hidden)| **hidden > 0)
            .map(|(column, hidden)| {
                let stretch = Stretch {
                    index: 0,
                    first_column: column,
                    last_column: column,
                    lane: capacity - 1,
                    starts_before: false,
                    ends_after: false,
                };
                place_stretch(&stretch, week.len()).child(self.render_overflow(
                    week[column],
                    *hidden,
                    cx,
                ))
            })
            .collect();

        div()
            .relative()
            .flex_1()
            .min_h_0()
            .overflow_hidden()
            .border_t_1()
            .border_color(colors.calendar.day_line)
            .flex()
            .children(cells)
            .child(
                div()
                    .absolute()
                    .top(px(DATE_ROW_HEIGHT))
                    .left_0()
                    .right_0()
                    .h(px(capacity as f32 * EVENT_ROW_PITCH - EVENT_ROW_GAP))
                    .children(rows)
                    .children(overflow)
                    .children(self.render_row_preview("month", week, &shown, is_any, cx)),
            )
            .into_any_element()
    }

    fn render_overflow(
        &self,
        date: NaiveDate,
        hidden: usize,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let colors = cx.noon().colors;
        div()
            .id(SharedString::from(format!("month-more-{date}")))
            .debug_selector(move || format!("month-more-{date}"))
            .h(px(EVENT_ROW_HEIGHT))
            .px(px(6.0))
            .flex()
            .items_center()
            .rounded(px(Radius::XS))
            .text_size(px(TypeScale::XS))
            .font_weight(FontWeight::MEDIUM)
            .text_color(colors.text_2)
            .font_features(tabular_nums())
            .cursor_pointer()
            .hover(|style| style.bg(colors.surface_2).text_color(colors.text_1))
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_click(cx.listener(move |this, click: &ClickEvent, window, cx| {
                cx.stop_propagation();
                this.open_day_events(date, click.position(), window, cx)
            }))
            .child(format!("+{hidden} more"))
    }

    fn render_month_cell(
        &self,
        date: NaiveDate,
        cx: &mut Context<Self>,
    ) -> gpui::Stateful<gpui::Div> {
        let colors = cx.noon().colors;
        let is_in_month = date.month() == self.calendar.anchor.month();
        let is_today = date == today_in(self.calendar.tz);
        let label = if date.day() == 1 && !is_today {
            date.format("%b %-d").to_string()
        } else {
            date.day().to_string()
        };

        div()
            .id(SharedString::from(format!("month-cell-{date}")))
            .debug_selector(move || format!("month-cell-{date}"))
            .relative()
            .flex_1()
            .min_w_0()
            .overflow_hidden()
            .bg(self.day_surface(date, cx))
            .when(self.calendar.is_day_picked(date), |el| {
                el.child(div().absolute().inset_0().bg(colors.info.soft))
            })
            .hover(|style| style.bg(colors.surface_2))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, press: &MouseDownEvent, _, cx| {
                    this.press_day(date, press, cx)
                }),
            )
            .on_click(cx.listener(move |this, click: &ClickEvent, _, cx| {
                if this.calendar.is_double_click_on_background(click) {
                    let end = NEW_EVENT_START_MINUTE + default_event_minutes(cx);
                    this.create_event_at(date, (NEW_EVENT_START_MINUTE, end), cx)
                }
            }))
            .child(
                div()
                    .h(px(DATE_ROW_HEIGHT))
                    .pl(px(3.0))
                    .flex()
                    .items_center()
                    .child(
                        div()
                            .id(SharedString::from(format!("month-date-{date}")))
                            .min_w(px(22.0))
                            .h(px(22.0))
                            .px(px(6.0))
                            .flex()
                            .items_center()
                            .justify_center()
                            .rounded_full()
                            .text_size(px(TypeScale::XS))
                            .font_weight(if is_in_month {
                                FontWeight::MEDIUM
                            } else {
                                FontWeight::REGULAR
                            })
                            .font_features(tabular_nums())
                            .text_color(match (is_today, is_in_month) {
                                (true, _) => colors.accent_fg,
                                (false, true) => colors.text_1,
                                (false, false) => colors.text_3,
                            })
                            .when(is_today, |el| {
                                el.bg(colors.accent).font_weight(FontWeight::SEMIBOLD)
                            })
                            .cursor_pointer()
                            .when(!is_today, |el| el.hover(|style| style.bg(colors.surface_3)))
                            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                            .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                                cx.stop_propagation();
                                this.show_calendar_range(CalendarViewMode::Day, date, cx)
                            }))
                            .child(label),
                    ),
            )
    }
}
