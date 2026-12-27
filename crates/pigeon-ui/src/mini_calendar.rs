use chrono::{Datelike, NaiveDate};
use gpui::{ClickEvent, Context, SharedString, div, prelude::*, px};
use noon::{FontWeight, IconButton, IconName, NoonAppExt, ProjectHue, TypeScale, tabular_nums};

use crate::calendar::{CalendarViewMode, today_in};
use crate::calendar_layout::{month_grid_start, shift_anchor};
use crate::preferences::WeekStart;
use crate::workspace::PigeonWorkspace;

const SHOWN_DAYS: usize = 42;
const DATE_SIZE: f32 = 28.0;
const DOT_SIZE: f32 = 4.0;

fn grid_dates(month: NaiveDate, week_start: WeekStart) -> Vec<NaiveDate> {
    month_grid_start(month, week_start)
        .iter_days()
        .take(SHOWN_DAYS)
        .collect()
}

impl PigeonWorkspace {
    pub(crate) fn refresh_day_colors(&mut self) {
        let dates = grid_dates(self.calendar.mini_month, self.calendar.week_start);
        if let (Some(first), Some(last)) = (dates.first(), dates.last()) {
            self.calendar.day_colors = self.backend.calendar_day_indicators(*first, *last);
        }
    }

    fn page_mini_month(&mut self, steps: i32, cx: &mut Context<Self>) {
        let month = self.calendar.mini_month;
        self.calendar.mini_month = shift_anchor(CalendarViewMode::Month, month, steps);
        self.refresh_day_colors();
        cx.notify();
    }

    fn render_mini_date(
        &self,
        date: NaiveDate,
        is_shown: bool,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let colors = cx.noon().colors;
        let is_today = date == today_in(self.calendar.tz);
        let is_in_month = date.month() == self.calendar.mini_month.month();
        let dots = self
            .calendar
            .day_colors(date)
            .iter()
            .enumerate()
            .map(|(index, color_hex)| {
                let event = colors.calendar.event(ProjectHue::from_hex(*color_hex));
                div()
                    .debug_selector(move || format!("mini-dot-{date}-{index}"))
                    .size(px(DOT_SIZE))
                    .rounded_full()
                    .bg(if is_today { event.on_accent } else { event.dot })
            });
        div()
            .id(SharedString::from(format!("mini-{date}")))
            .debug_selector(move || format!("mini-{date}"))
            .flex_1()
            .h(px(DATE_SIZE + 2.0))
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
                    .relative()
                    .size(px(DATE_SIZE))
                    .pb(px(5.0))
                    .flex()
                    .items_center()
                    .justify_center()
                    .rounded_full()
                    .text_size(px(TypeScale::XS))
                    .font_features(tabular_nums())
                    .text_color(match (is_today, is_in_month) {
                        (true, _) => colors.accent_fg,
                        (false, true) => colors.text_1,
                        (false, false) => colors.text_3,
                    })
                    .when(is_shown && !is_today, |el| el.bg(colors.surface_2))
                    .when(is_today, |el| {
                        el.bg(colors.accent).font_weight(FontWeight::SEMIBOLD)
                    })
                    .when(!is_today, |el| el.hover(|style| style.bg(colors.surface_3)))
                    .child(date.day().to_string())
                    .child(
                        div()
                            .absolute()
                            .left_0()
                            .right_0()
                            .bottom(px(4.0))
                            .flex()
                            .justify_center()
                            .gap(px(2.0))
                            .children(dots),
                    ),
            )
    }

    pub(crate) fn render_mini_month(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let colors = cx.noon().colors;
        let month = self.calendar.mini_month;
        let dates = grid_dates(month, self.calendar.week_start);
        let shown = if self.calendar.view == CalendarViewMode::Month {
            Vec::new()
        } else {
            self.calendar.dates()
        };

        let weeks: Vec<_> = dates
            .chunks(7)
            .map(|week| {
                let cells: Vec<_> = week
                    .iter()
                    .map(|date| self.render_mini_date(*date, shown.contains(date), cx))
                    .collect();
                div().flex().children(cells)
            })
            .collect();
        let weekdays = dates.iter().take(7).map(|date| {
            let is_work_day = self.calendar.work_schedule.is_work_day(date.weekday());
            div()
                .flex_1()
                .flex()
                .justify_center()
                .text_size(px(TypeScale::XS2))
                .text_color(if is_work_day {
                    colors.text_2
                } else {
                    colors.text_3
                })
                .child(date.format("%a").to_string()[..1].to_string())
        });
        let page = |id: &'static str, icon: IconName, tip: &'static str, steps: i32| {
            IconButton::new(id, icon)
                .size(24.0)
                .icon_size(14.0)
                .tooltip(tip)
                .on_click(
                    cx.listener(move |this, _: &ClickEvent, _, cx| this.page_mini_month(steps, cx)),
                )
        };

        div()
            .px(px(12.0))
            .pt(px(12.0))
            .flex()
            .flex_col()
            .gap(px(2.0))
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
            .child(div().flex().pb(px(2.0)).children(weekdays))
            .children(weeks)
    }
}
