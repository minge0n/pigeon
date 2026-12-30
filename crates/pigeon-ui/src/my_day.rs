use chrono::Utc;
use gpui::{
    AnyElement, ClickEvent, Context, MouseButton, MouseDownEvent, SharedString, Window, div,
    prelude::*, px,
};
use noon::utils::dates::format_duration_en;
use noon::{
    Button, ButtonSize, Dot, FontWeight, Icon, IconButton, IconName, NoonAppExt, ProjectHue,
    Radius, TypeScale, tabular_nums,
};
use pigeon_core::model::RsvpStatus;

use crate::actions::CreateEvent;
use crate::bridge::CalendarEventCardVm;
use crate::calendar_layout::{EventSpan, conflict_partners, fills_whole_days, format_time_range};
use crate::calendar_menu::join_button;
use crate::chrome::{toolbar, toolbar_button, toolbar_group};
use crate::shortcuts;
use crate::workspace::PigeonWorkspace;

impl PigeonWorkspace {
    fn render_agenda_row(
        &self,
        event: &CalendarEventCardVm,
        overlaps_with: Option<&str>,
        is_next: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let colors = cx.noon().colors;
        let tz = self.calendar.tz;
        let now = Utc::now();
        let whole_day = fills_whole_days(event);
        let is_past = !whole_day && event.end_utc <= now;
        let in_progress = !whole_day && event.start_utc <= now && now < event.end_utc;
        let when = if whole_day {
            "All day".to_string()
        } else {
            format_time_range(event.start_utc, event.end_utc, tz)
        };
        let hint = if in_progress {
            Some("Now".to_string())
        } else if is_next {
            let minutes = (event.start_utc - now).num_minutes().max(1);
            Some(format!("in {}", format_duration_en(minutes)))
        } else {
            None
        };
        let (opened, asked) = (event.clone(), event.clone());
        let join = (!is_past)
            .then(|| join_button(event, "my-day", cx))
            .flatten();
        let event_id = event.event_id;

        div()
            .id(SharedString::from(format!(
                "my-day-{}-{}",
                event.event_id,
                event.start_utc.timestamp()
            )))
            .debug_selector(move || format!("my-day-{event_id}"))
            .px(px(12.0))
            .py(px(10.0))
            .flex()
            .flex_col()
            .gap(px(3.0))
            .min_w_0()
            .rounded(px(Radius::MD))
            .border_1()
            .border_color(if in_progress || is_next {
                colors.border_strong
            } else {
                colors.border
            })
            .bg(colors.card_bg)
            .when(is_past, |el| el.opacity(0.55))
            .cursor_pointer()
            .hover(|style| style.bg(colors.surface_2))
            .on_click(cx.listener(move |this, click: &ClickEvent, window, cx| {
                this.calendar.press_became_drag = false;
                this.open_clicked_event(&opened, click, window, cx)
            }))
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(move |this, mouse: &MouseDownEvent, window, cx| {
                    this.open_event_menu(&asked, mouse, window, cx)
                }),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(8.0))
                    .text_size(px(TypeScale::XS2))
                    .text_color(colors.text_3)
                    .font_features(tabular_nums())
                    .child(when)
                    .children(hint.map(|hint| {
                        div()
                            .flex_shrink_0()
                            .text_color(colors.text_1)
                            .font_weight(FontWeight::MEDIUM)
                            .child(hint)
                    })),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.0))
                    .min_w_0()
                    .child(Dot::project(ProjectHue::from_hex(event.calendar_color_hex)).size(8.0))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_size(px(TypeScale::SM))
                            .font_weight(FontWeight::MEDIUM)
                            .child(event.summary.clone()),
                    )
                    .children(join),
            )
            .when_some(event.location.clone(), |el, location| {
                el.child(
                    div()
                        .pl(px(16.0))
                        .truncate()
                        .text_size(px(TypeScale::XS))
                        .text_color(colors.text_3)
                        .child(location),
                )
            })
            .when_some(overlaps_with, |el, other| {
                el.child(
                    div()
                        .pl(px(16.0))
                        .flex()
                        .items_center()
                        .gap(px(6.0))
                        .min_w_0()
                        .text_size(px(TypeScale::XS))
                        .text_color(colors.warn.text)
                        .child(
                            Icon::new(IconName::Alert)
                                .size(12.0)
                                .color(colors.warn.text),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .truncate()
                                .child(format!("Overlaps {other}")),
                        ),
                )
            })
            .into_any_element()
    }

    pub(crate) fn render_my_day(
        &mut self,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let colors = cx.noon().colors;
        let tz = self.calendar.tz;
        let now = Utc::now();
        let events: Vec<&CalendarEventCardVm> = self
            .calendar
            .today_events
            .iter()
            .filter(|event| event.self_rsvp != Some(RsvpStatus::Declined))
            .collect();
        let (whole_day, timed): (Vec<_>, Vec<_>) = events
            .into_iter()
            .partition(|event| fills_whole_days(event));
        let timed_spans: Vec<EventSpan> = timed
            .iter()
            .map(|event| (event.start_utc, event.end_utc))
            .collect();
        let partners = conflict_partners(&timed_spans);
        let next = timed.iter().position(|event| event.start_utc > now);
        let is_empty = whole_day.is_empty() && timed.is_empty();

        let mut rows: Vec<AnyElement> = whole_day
            .into_iter()
            .map(|event| self.render_agenda_row(event, None, false, cx))
            .collect();
        rows.extend(timed.iter().enumerate().map(|(index, event)| {
            let overlap = partners[index].map(|other| timed[other].summary.as_str());
            self.render_agenda_row(event, overlap, next == Some(index), cx)
        }));

        let header = toolbar("my-day-toolbar", colors)
            .pl(px(16.0))
            .pr(px(8.0))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .items_baseline()
                    .gap(px(8.0))
                    .child(
                        div()
                            .text_size(px(TypeScale::BASE))
                            .font_weight(FontWeight::SEMIBOLD)
                            .child("My Day"),
                    )
                    .child(
                        div()
                            .text_size(px(TypeScale::XS))
                            .text_color(colors.text_3)
                            .child(now.with_timezone(&tz).format("%a, %b %-d").to_string()),
                    ),
            )
            .child(
                toolbar_group()
                    .child(
                        toolbar_button("my-day-create", IconName::Plus)
                            .tooltip("New event")
                            .when_some(shortcuts::hint(&CreateEvent, cx), IconButton::shortcut)
                            .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                                this.on_create_event(&CreateEvent, window, cx)
                            })),
                    )
                    .child(self.render_rail_toggles(cx)),
            );
        let body = if is_empty {
            div()
                .flex_1()
                .flex()
                .flex_col()
                .items_center()
                .justify_center()
                .gap(px(10.0))
                .child(
                    Icon::new(IconName::CalendarClock)
                        .size(20.0)
                        .color(colors.text_4),
                )
                .child(
                    div()
                        .text_size(px(TypeScale::SM))
                        .text_color(colors.text_2)
                        .child("Nothing scheduled today"),
                )
                .child(
                    Button::outline("my-day-empty-create", "New Event")
                        .size(ButtonSize::Xs)
                        .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                            this.on_create_event(&CreateEvent, window, cx)
                        })),
                )
                .into_any_element()
        } else {
            div()
                .id("my-day-agenda")
                .flex_1()
                .min_h_0()
                .overflow_y_scroll()
                .p(px(12.0))
                .flex()
                .flex_col()
                .gap(px(8.0))
                .children(rows)
                .into_any_element()
        };

        div()
            .size_full()
            .flex()
            .flex_col()
            .child(header)
            .child(body)
            .into_any_element()
    }
}
