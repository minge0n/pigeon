use chrono::NaiveDate;
use gpui::{
    ClickEvent, Context, MouseButton, MouseDownEvent, Role, SharedString, div, prelude::*, px,
    relative,
};
use noon::{
    EventAnswer, EventLook, EventSurface, FontWeight, Icon, IconName, NoonAppExt, ProjectHue,
    TypeScale, tabular_nums,
};
use pigeon_core::ical::Tz;
use pigeon_core::model::RsvpStatus;

use crate::bridge::CalendarEventCardVm;
use crate::calendar_drag::EventDragKind;
use crate::calendar_lanes::{DayRange, Stretch, pack_lanes};
use crate::calendar_layout::{covers_several_days, event_dates, fills_whole_days};
use crate::local_time::local_time;
use crate::workspace::PigeonWorkspace;

pub(crate) const EVENT_ROW_HEIGHT: f32 = 20.0;
pub(crate) const EVENT_ROW_GAP: f32 = 2.0;
pub(crate) const EVENT_ROW_PITCH: f32 = EVENT_ROW_HEIGHT + EVENT_ROW_GAP;
pub(crate) const DRAGGED_SOURCE_OPACITY: f32 = 0.35;
const OPEN_EDGE_INSET_PX: f32 = 4.0;

pub(crate) fn event_answer(event: &CalendarEventCardVm) -> EventAnswer {
    match event.self_rsvp {
        Some(RsvpStatus::NeedsAction | RsvpStatus::Tentative) => EventAnswer::Open,
        Some(RsvpStatus::Declined) => EventAnswer::Declined,
        Some(RsvpStatus::Accepted) | None => EventAnswer::Going,
    }
}

/// One line that stands for an event in a row of days. An event over several weeks has one line in
/// each of them.
#[derive(Clone, Copy)]
pub(crate) struct EventRow<'a> {
    pub surface: &'static str,
    pub event: &'a CalendarEventCardVm,
    /// The first day of this line, not of the event.
    pub first_day: NaiveDate,
    pub starts_before: bool,
    pub ends_after: bool,
}

impl EventRow<'_> {
    fn look(&self, tz: Tz) -> EventLook {
        if fills_whole_days(self.event) || covers_several_days(self.event, tz) {
            EventLook::Bar
        } else {
            EventLook::Card
        }
    }

    /// When a timed event starts, or when it ends on the last of its lines.
    fn time(&self, tz: Tz) -> Option<String> {
        if self.event.is_all_day {
            return None;
        }
        let clock = |instant: chrono::DateTime<chrono::Utc>| {
            local_time(instant, tz).format("%H:%M").to_string()
        };
        match (self.starts_before, self.ends_after) {
            (false, _) => Some(clock(self.event.start_utc)),
            (true, false) => Some(format!("until {}", clock(self.event.end_utc))),
            (true, true) => None,
        }
    }

    fn selector(&self) -> String {
        let event_id = self.event.event_id;
        if self.starts_before {
            format!("event-line-{event_id}-{}", self.first_day)
        } else {
            format!("event-line-{event_id}")
        }
    }
}

/// Puts a line where its stretch lies in a row of `column_count` equal columns.
pub(crate) fn place_stretch(stretch: &Stretch, column_count: usize) -> gpui::Div {
    let share = |columns: usize| relative(columns as f32 / column_count as f32);
    div()
        .absolute()
        .top(px(stretch.lane as f32 * EVENT_ROW_PITCH))
        .h(px(EVENT_ROW_HEIGHT))
        .left(share(stretch.first_column))
        .w(share(stretch.width()))
        .pl(px(if stretch.starts_before { 0.0 } else { 3.0 }))
        .pr(px(if stretch.ends_after { 0.0 } else { 4.0 }))
}

impl PigeonWorkspace {
    /// The events on any of `dates` that `is_included`, in a lasting order, with their days.
    pub(crate) fn events_in_row(
        &self,
        dates: &[NaiveDate],
        is_included: impl Fn(&CalendarEventCardVm) -> bool,
    ) -> Vec<(&CalendarEventCardVm, DayRange)> {
        let tz = self.calendar.tz;
        let mut events: Vec<_> = self
            .calendar
            .events()
            .iter()
            .filter(|event| is_included(event))
            .map(|event| (event, event_dates(event, tz)))
            .filter(|(_, (first, last))| dates.iter().any(|date| (first..=last).contains(&date)))
            .collect();
        events.sort_by_key(|(event, _)| (!event.is_all_day, event.start_utc, event.event_id));
        events
    }

    pub(crate) fn row_surface(&self, row: &EventRow<'_>) -> EventSurface {
        EventSurface::new(
            ProjectHue::from_hex(row.event.calendar_color_hex),
            row.look(self.calendar.tz),
        )
        .answer(event_answer(row.event))
        .starts_before(row.starts_before)
        .ends_after(row.ends_after)
    }

    pub(crate) fn paint_event_row(
        &self,
        row: &EventRow<'_>,
        surface: EventSurface,
        cx: &Context<Self>,
    ) -> gpui::Div {
        let colors = cx.noon().colors;
        let tz = self.calendar.tz;
        let is_bar = row.look(tz) == EventLook::Bar;
        let is_declined = event_answer(row.event) == EventAnswer::Declined;
        let detail = surface.detail_color(&colors);
        let edge = |icon: IconName| Icon::new(icon).size(10.0).color(detail);

        surface
            .paint(div(), &colors)
            .size_full()
            .flex()
            .items_center()
            .gap(px(5.0))
            .pl(px(if row.starts_before {
                OPEN_EDGE_INSET_PX
            } else {
                EventSurface::TEXT_INSET_PX
            }))
            .pr(px(OPEN_EDGE_INSET_PX))
            .text_size(px(TypeScale::XS))
            .line_height(px(16.0))
            .when(row.starts_before, |el| {
                el.child(edge(IconName::ChevronLeft))
            })
            .child(
                div()
                    .when(!is_bar, |el| el.flex_1())
                    .min_w_0()
                    .truncate()
                    .font_weight(FontWeight::MEDIUM)
                    .when(is_declined, |el| el.line_through())
                    .child(row.event.summary.clone()),
            )
            .children(row.time(tz).map(|time| {
                div()
                    .flex_shrink_0()
                    .text_size(px(TypeScale::XS2))
                    .text_color(detail)
                    .font_features(tabular_nums())
                    .child(time)
            }))
            .when(is_bar, |el| el.child(div().flex_1()))
            .when(row.ends_after, |el| el.child(edge(IconName::ChevronRight)))
    }

    pub(crate) fn render_event_row(
        &self,
        row: EventRow<'_>,
        cx: &mut Context<Self>,
    ) -> gpui::Stateful<gpui::Div> {
        let colors = cx.noon().colors;
        let event = row.event;
        let surface = self
            .row_surface(&row)
            .selected(self.calendar.is_selected(event));
        let hover_fill = surface.hover_fill(&colors);
        let selector = row.selector();
        let (pressed, opened, asked) = (event.clone(), event.clone(), event.clone());
        self.paint_event_row(&row, surface, cx)
            .id(SharedString::from(format!(
                "{}-{}-{}-{}",
                row.surface,
                row.first_day,
                event.event_id,
                event.start_utc.timestamp()
            )))
            .debug_selector(move || selector)
            .role(Role::Button)
            .aria_label(event.summary.clone())
            .when(self.calendar.is_drawn_elsewhere(event), |el| {
                el.opacity(DRAGGED_SOURCE_OPACITY)
            })
            .cursor_pointer()
            .hover(move |style| style.bg(hover_fill))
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
            .on_click(cx.listener(move |this, click: &ClickEvent, window, cx| {
                cx.stop_propagation();
                this.open_clicked_event(&opened, click, window, cx)
            }))
    }

    /// The dragged event on the days of a row where it would land.
    pub(crate) fn render_row_preview(
        &self,
        surface: &'static str,
        dates: &[NaiveDate],
        shown: &[(&CalendarEventCardVm, Stretch)],
        is_included: impl Fn(&CalendarEventCardVm) -> bool,
        cx: &Context<Self>,
    ) -> Option<gpui::Div> {
        let preview = self.calendar.preview()?;
        let moved = CalendarEventCardVm {
            start_utc: preview.span.0,
            end_utc: preview.span.1,
            ..preview.event.clone()
        };
        if !is_included(&moved) {
            return None;
        }
        let range = event_dates(&moved, self.calendar.tz);
        let mut stretch = pack_lanes(&[range], dates).pop()?;
        stretch.lane = shown
            .iter()
            .find(|(event, _)| self.calendar.is_drawn_elsewhere(event))
            .map_or(0, |(_, source)| source.lane);
        let first_day = dates[stretch.first_column];
        let row = EventRow {
            surface,
            event: &moved,
            first_day,
            starts_before: stretch.starts_before,
            ends_after: stretch.ends_after,
        };
        let painted = self
            .paint_event_row(&row, self.row_surface(&row).selected(true), cx)
            .debug_selector(move || format!("event-preview-{first_day}"))
            .shadow(cx.noon().shadows.segment);
        Some(place_stretch(&stretch, dates.len()).child(painted))
    }
}
