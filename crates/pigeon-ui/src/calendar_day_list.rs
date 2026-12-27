use chrono::NaiveDate;
use gpui::{
    AnyElement, ClickEvent, Context, MouseDownEvent, Pixels, Point, Role, SharedString, Window,
    anchored, deferred, div, prelude::*, px,
};
use noon::{
    Button, ButtonSize, FontWeight, MotionDuration, MotionExt, NoonAppExt, PopoverSurface,
    TypeScale,
};

use crate::actions::{CTX_POPOVER, ConfirmItem, SelectNextItem, SelectPrevItem};
use crate::bridge::CalendarEventCardVm;
use crate::calendar::CalendarViewMode;
use crate::calendar_event_row::{EVENT_ROW_GAP, EVENT_ROW_HEIGHT, EventRow};
use crate::calendar_layout::event_dates;
use crate::workspace::{Overlay, PigeonWorkspace};

const LIST_WIDTH: f32 = 280.0;
const LIST_MAX_HEIGHT: f32 = 320.0;

/// Everything on a day that has more events than its cell in the month grid can show.
#[derive(Debug, Clone, Copy)]
pub(crate) struct DayEvents {
    date: NaiveDate,
    position: Point<Pixels>,
    highlighted: Option<usize>,
}

impl PigeonWorkspace {
    pub(crate) fn open_day_events(
        &mut self,
        date: NaiveDate,
        position: Point<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.calendar.cancel_drag();
        self.overlay = Some(Overlay::DayEvents(DayEvents {
            date,
            position,
            highlighted: None,
        }));
        self.focus_primary(window, cx);
        cx.notify();
    }

    fn day_events(&self, date: NaiveDate) -> Vec<CalendarEventCardVm> {
        self.events_in_row(&[date], |_| true)
            .into_iter()
            .map(|(event, _)| event.clone())
            .collect()
    }

    fn move_day_event_highlight(&mut self, step: isize, cx: &mut Context<Self>) {
        let Some(Overlay::DayEvents(list)) = &self.overlay else {
            return;
        };
        let last = self.day_events(list.date).len().saturating_sub(1);
        if let Some(Overlay::DayEvents(list)) = &mut self.overlay {
            list.highlighted = Some(match list.highlighted {
                Some(index) => index.saturating_add_signed(step).min(last),
                None => 0,
            });
            cx.notify();
        }
    }

    fn open_highlighted_day_event(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(Overlay::DayEvents(list)) = &self.overlay else {
            return;
        };
        let event = list
            .highlighted
            .and_then(|index| self.day_events(list.date).into_iter().nth(index));
        if let Some(event) = event {
            self.close_overlay(window, cx);
            self.edit_event(event, cx);
        }
    }

    pub(crate) fn render_day_events(&self, list: &DayEvents, cx: &mut Context<Self>) -> AnyElement {
        let colors = cx.noon().colors;
        let tz = self.calendar.tz;
        let date = list.date;
        let rows: Vec<AnyElement> = self
            .day_events(date)
            .into_iter()
            .enumerate()
            .map(|(index, event)| {
                let (first, last) = event_dates(&event, tz);
                let row = EventRow {
                    surface: "day-list",
                    event: &event,
                    first_day: date,
                    starts_before: first < date,
                    ends_after: last > date,
                };
                let is_highlighted = list.highlighted == Some(index);
                let surface = self.row_surface(&row).selected(is_highlighted);
                let hover_fill = surface.hover_fill(&colors);
                let event_id = event.event_id;
                let painted = self.paint_event_row(&row, surface, cx);
                let summary = event.summary.clone();
                painted
                    .id(SharedString::from(format!("day-list-{index}")))
                    .debug_selector(move || format!("day-list-{event_id}"))
                    .role(Role::Button)
                    .aria_label(summary)
                    .h(px(EVENT_ROW_HEIGHT + 4.0))
                    .flex_shrink_0()
                    .cursor_pointer()
                    .hover(move |style| style.bg(hover_fill))
                    .on_click(cx.listener(move |this, click: &ClickEvent, window, cx| {
                        this.calendar.press_became_drag = false;
                        this.open_clicked_event(&event, click, window, cx)
                    }))
                    .into_any_element()
            })
            .collect();
        let close = cx.listener(|this, _: &MouseDownEvent, window, cx| {
            cx.stop_propagation();
            this.close_overlay(window, cx);
        });
        let header = div()
            .flex()
            .items_center()
            .justify_between()
            .pl(px(6.0))
            .child(
                div()
                    .text_size(px(TypeScale::SM))
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(date.format("%A, %B %-d").to_string()),
            )
            .child(
                Button::ghost("day-list-open", "Open Day")
                    .size(ButtonSize::Xs)
                    .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
                        this.close_overlay(window, cx);
                        this.show_calendar_range(CalendarViewMode::Day, date, cx);
                    })),
            );
        let content = div().flex().flex_col().gap(px(6.0)).child(header).child(
            div()
                .id("day-list-events")
                .max_h(px(LIST_MAX_HEIGHT))
                .overflow_y_scroll()
                .flex()
                .flex_col()
                .gap(px(EVENT_ROW_GAP))
                .children(rows),
        );

        div()
            .track_focus(&self.overlay_focus)
            .child(
                div()
                    .key_context(CTX_POPOVER)
                    .track_focus(&self.popover_focus)
                    .on_action(cx.listener(|this, _: &SelectPrevItem, _, cx| {
                        this.move_day_event_highlight(-1, cx)
                    }))
                    .on_action(cx.listener(|this, _: &SelectNextItem, _, cx| {
                        this.move_day_event_highlight(1, cx)
                    }))
                    .on_action(cx.listener(|this, _: &ConfirmItem, window, cx| {
                        this.open_highlighted_day_event(window, cx)
                    }))
                    .child(
                        deferred(
                            div()
                                .id("day-list-scrim")
                                .absolute()
                                .inset_0()
                                .occlude()
                                .on_any_mouse_down(close),
                        )
                        .with_priority(60),
                    )
                    .child(
                        deferred(
                            anchored()
                                .position(list.position)
                                .snap_to_window_with_margin(px(8.0))
                                .child(
                                    div()
                                        .debug_selector(|| "day-list".to_string())
                                        .occlude()
                                        .child(
                                            PopoverSurface::new()
                                                .width(LIST_WIDTH)
                                                .padding(8.0)
                                                .child(content),
                                        )
                                        .fade_in("day-list-in", MotionDuration::FAST),
                                ),
                        )
                        .with_priority(61),
                    ),
            )
            .into_any_element()
    }
}
