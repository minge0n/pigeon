use std::time::Duration;

use chrono::NaiveDate;
use gpui::{
    Bounds, ClickEvent, Context, CursorStyle, DispatchPhase, Entity, IntoElement, Modifiers,
    MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, Pixels, Point, Window, canvas, div,
    point, prelude::*, px,
};
use pigeon_core::ical::Tz;

use crate::bridge::CalendarEventCardVm;
use crate::calendar::{CalendarState, CalendarViewMode, HOUR_HEIGHT, default_event_minutes};
use crate::calendar_layout::{
    DAY_MINUTES, EventSpan, moved_span, resized_span, slot_selection, snap_step,
};
use crate::event_editor_window::close_event_editors;
use crate::workspace::PigeonWorkspace;

/// Below this distance a press is still a click.
const DRAG_THRESHOLD_PX: f32 = 4.0;
const AUTOSCROLL_EDGE_PX: f32 = 36.0;
const AUTOSCROLL_MAX_STEP_PX: f32 = 14.0;
const AUTOSCROLL_FRAME: Duration = Duration::from_millis(8);

/// What the first press of a click, double-click or triple-click did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PressSeries {
    /// It hit an event or a control, or it became a drag.
    Elsewhere,
    /// It closed what was open.
    ClosedSomething,
    /// It hit an empty part of the calendar while nothing was open.
    Background,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum EventDragKind {
    /// Follows the pointer across times and days.
    MoveTime,
    /// Follows the pointer across days and keeps the time: all-day events and the month grid.
    MoveDay,
    ResizeEnd,
}

/// An event shown at a place it is not saved at yet.
#[derive(Debug, Clone)]
pub(crate) struct EventPreview {
    pub event: CalendarEventCardVm,
    pub span: EventSpan,
}

#[derive(Debug, Clone)]
pub(crate) struct EventDrag {
    pub kind: EventDragKind,
    pub preview: EventPreview,
    grabbed_date: NaiveDate,
    grabbed_min: i64,
    pressed_at: Point<Pixels>,
    pub has_moved: bool,
}

#[derive(Debug, Clone)]
pub(crate) enum CalendarDrag {
    Create {
        date: NaiveDate,
        anchor_min: i64,
        slot: (i64, i64),
        pressed_at: Point<Pixels>,
        /// A single press draws a slot only once it moves.
        is_drawing: bool,
    },
    /// Days for a new all-day event, picked in the month grid or in the all-day strip.
    Days {
        anchor: NaiveDate,
        to: NaiveDate,
        has_moved: bool,
    },
    Event(Box<EventDrag>),
}

impl CalendarDrag {
    fn is_dragging(&self) -> bool {
        match self {
            Self::Create { is_drawing, .. } => *is_drawing,
            Self::Days { has_moved, .. } => *has_moved,
            Self::Event(drag) => drag.has_moved,
        }
    }

    fn follows_time(&self) -> bool {
        match self {
            Self::Create { is_drawing, .. } => *is_drawing,
            Self::Days { .. } => false,
            Self::Event(drag) => drag.has_moved && drag.kind != EventDragKind::MoveDay,
        }
    }

    fn cursor(&self) -> CursorStyle {
        match self {
            Self::Create { .. } | Self::Days { .. } => CursorStyle::Arrow,
            Self::Event(drag) if drag.kind == EventDragKind::ResizeEnd => CursorStyle::ResizeUpDown,
            Self::Event(_) => CursorStyle::ClosedHand,
        }
    }
}

impl CalendarState {
    pub(crate) fn begin_press(&mut self, click_count: usize) {
        let continues_a_drag = std::mem::take(&mut self.press_became_drag);
        if click_count == 1 || continues_a_drag {
            self.press_series = PressSeries::Elsewhere;
        }
    }

    /// Whether a click on a day that has no hours starts an event there.
    pub(crate) fn is_double_click_on_background(&self, click: &ClickEvent) -> bool {
        click.click_count() == 2
            && self.press_series == PressSeries::Background
            && !self.press_became_drag
    }
}

impl EventDrag {
    fn span_at(
        &self,
        date: NaiveDate,
        minute: i64,
        step: i64,
        original: EventSpan,
        tz: Tz,
    ) -> EventSpan {
        let days = (self.grabbed_date, date);
        let delta_min = minute - self.grabbed_min;
        match self.kind {
            EventDragKind::MoveTime => moved_span(original, days, delta_min, step, tz),
            EventDragKind::MoveDay => moved_span(original, days, 0, step, tz),
            EventDragKind::ResizeEnd => {
                resized_span(original, self.grabbed_date, delta_min, step, tz)
            }
        }
    }
}

impl PigeonWorkspace {
    fn minute_at(&self, position: Point<Pixels>) -> i64 {
        let scroll = &self.calendar.scroll;
        let y = position.y - scroll.bounds().top() - scroll.offset().y;
        (((y / px(HOUR_HEIGHT)) * 60.0) as i64).clamp(0, DAY_MINUTES)
    }

    /// The day under the pointer, or the nearest one when the pointer left the grid.
    fn date_at(&self, position: Point<Pixels>) -> Option<NaiveDate> {
        let dates = self.calendar.dates();
        let columns = if self.calendar.view == CalendarViewMode::Month {
            7
        } else {
            dates.len()
        };
        let rows = dates.len() / columns;
        let area = self.calendar.day_area.get();
        let cell = |offset: Pixels, length: Pixels, count: usize| {
            let share = (offset / length.max(px(1.0))) * count as f32;
            (share.max(0.0) as usize).min(count - 1)
        };
        let column = cell(position.x - area.left(), area.size.width, columns);
        let row = cell(position.y - area.top(), area.size.height, rows);
        dates.get(row * columns + column).copied()
    }

    /// A press on an empty part of the calendar closes an open editor. Returns whether an event
    /// may start here, which takes a double-click or a drag.
    pub(crate) fn press_background(
        &mut self,
        press: &MouseDownEvent,
        cx: &mut Context<Self>,
    ) -> bool {
        if press.click_count == 1 {
            self.calendar.clear_selected();
            if close_event_editors(cx) {
                self.calendar.press_series = PressSeries::ClosedSomething;
            } else if self.calendar.press_series == PressSeries::Elsewhere {
                self.calendar.press_series = PressSeries::Background;
            }
        }
        press.click_count <= 2 && self.calendar.press_series == PressSeries::Background
    }

    pub(crate) fn press_empty_slot(
        &mut self,
        date: NaiveDate,
        event: &MouseDownEvent,
        cx: &mut Context<Self>,
    ) {
        cx.stop_propagation();
        if !self.press_background(event, cx) {
            return;
        }
        let anchor_min = self.minute_at(event.position);
        let step = snap_step(event.modifiers.alt);
        self.calendar.pointer = event.position;
        self.calendar.drag = Some(CalendarDrag::Create {
            date,
            anchor_min,
            slot: slot_selection(anchor_min, anchor_min, step, default_event_minutes(cx)),
            pressed_at: event.position,
            is_drawing: event.click_count == 2,
        });
        cx.notify();
    }

    /// A press on a day that has no hours. Moving on to another day starts an all-day event.
    pub(crate) fn press_day(
        &mut self,
        date: NaiveDate,
        press: &MouseDownEvent,
        cx: &mut Context<Self>,
    ) {
        cx.stop_propagation();
        if !self.press_background(press, cx) {
            return;
        }
        self.calendar.pointer = press.position;
        self.calendar.drag = Some(CalendarDrag::Days {
            anchor: date,
            to: date,
            has_moved: false,
        });
        cx.notify();
    }

    pub(crate) fn press_event(
        &mut self,
        event: &CalendarEventCardVm,
        kind: EventDragKind,
        mouse: &MouseDownEvent,
        cx: &mut Context<Self>,
    ) {
        cx.stop_propagation();
        if !event.is_writable {
            return;
        }
        let Some(grabbed_date) = self.date_at(mouse.position) else {
            return;
        };
        self.calendar.pointer = mouse.position;
        self.calendar.drag = Some(CalendarDrag::Event(Box::new(EventDrag {
            kind,
            preview: EventPreview {
                event: event.clone(),
                span: (event.start_utc, event.end_utc),
            },
            grabbed_date,
            grabbed_min: self.minute_at(mouse.position),
            pressed_at: mouse.position,
            has_moved: false,
        })));
    }

    fn drag_to(&mut self, position: Point<Pixels>, modifiers: Modifiers, cx: &mut Context<Self>) {
        let minute = self.minute_at(position);
        let pointer_date = self.date_at(position);
        let step = snap_step(modifiers.alt);
        let click_minutes = default_event_minutes(cx);
        let tz = self.calendar.tz;
        let Some(drag) = &mut self.calendar.drag else {
            return;
        };
        let changed = match drag {
            CalendarDrag::Create {
                anchor_min,
                slot,
                pressed_at,
                is_drawing,
                ..
            } => {
                let starts_now = !*is_drawing && is_past_threshold(*pressed_at, position);
                *is_drawing |= starts_now;
                let next = slot_selection(*anchor_min, minute, step, click_minutes);
                std::mem::replace(slot, next) != next || starts_now
            }
            CalendarDrag::Days {
                anchor,
                to,
                has_moved,
            } => match pointer_date {
                Some(date) => {
                    *has_moved |= date != *anchor;
                    std::mem::replace(to, date) != date
                }
                None => false,
            },
            CalendarDrag::Event(drag) => {
                let starts_now = !drag.has_moved && is_past_threshold(drag.pressed_at, position);
                drag.has_moved |= starts_now;
                match pointer_date {
                    Some(date) if drag.has_moved => {
                        let event = &drag.preview.event;
                        let original = (event.start_utc, event.end_utc);
                        let next = drag.span_at(date, minute, step, original, tz);
                        std::mem::replace(&mut drag.preview.span, next) != next || starts_now
                    }
                    _ => false,
                }
            }
        };
        if drag.is_dragging() {
            self.calendar.press_became_drag = true;
        }
        if changed {
            cx.notify();
        }
    }

    fn on_drag_move(
        &mut self,
        event: &MouseMoveEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.calendar.drag.is_none() {
            return;
        }
        if event.pressed_button != Some(MouseButton::Left) {
            self.calendar.cancel_drag();
            cx.notify();
            return;
        }
        self.calendar.pointer = event.position;
        self.drag_to(event.position, event.modifiers, cx);
        self.autoscroll_while_dragging(window, cx);
    }

    fn on_drag_end(&mut self, event: &MouseUpEvent, window: &mut Window, cx: &mut Context<Self>) {
        if event.button != MouseButton::Left {
            return;
        }
        let Some(drag) = self.calendar.drag.take() else {
            return;
        };
        self.calendar.autoscroll = None;
        cx.notify();
        match drag {
            CalendarDrag::Create {
                date,
                slot,
                is_drawing,
                ..
            } => {
                if is_drawing {
                    self.create_event_at(date, slot, cx);
                }
            }
            CalendarDrag::Days {
                anchor,
                to,
                has_moved,
            } => {
                if has_moved {
                    self.create_all_day_event((anchor.min(to), anchor.max(to)), cx);
                }
            }
            CalendarDrag::Event(drag) => {
                let event = &drag.preview.event;
                let is_unchanged = drag.preview.span == (event.start_utc, event.end_utc);
                if drag.has_moved && !is_unchanged {
                    self.reschedule_event(drag.preview, window, cx);
                }
            }
        }
    }

    /// Scrolls the time grid while the pointer rests near its top or bottom edge.
    fn autoscroll_while_dragging(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.calendar.autoscroll.is_some() || self.autoscroll_step() == px(0.0) {
            return;
        }
        let task = cx.spawn_in(window, async move |this, cx| {
            loop {
                cx.background_executor().timer(AUTOSCROLL_FRAME).await;
                let scrolled = this.update_in(cx, |this, window, cx| {
                    let step = this.autoscroll_step();
                    if step == px(0.0) {
                        this.calendar.autoscroll = None;
                        return false;
                    }
                    let scroll = &this.calendar.scroll;
                    let lowest = -scroll.max_offset().y;
                    let next = (scroll.offset().y + step).clamp(lowest, px(0.0));
                    scroll.set_offset(point(px(0.0), next));
                    this.drag_to(this.calendar.pointer, window.modifiers(), cx);
                    cx.notify();
                    true
                });
                if !matches!(scrolled, Ok(true)) {
                    break;
                }
            }
        });
        self.calendar.autoscroll = Some(task);
    }

    fn autoscroll_step(&self) -> Pixels {
        let follows_time = self
            .calendar
            .drag
            .as_ref()
            .is_some_and(CalendarDrag::follows_time);
        if !follows_time {
            return px(0.0);
        }
        let viewport = self.calendar.scroll.bounds();
        let edge = px(AUTOSCROLL_EDGE_PX);
        let y = self.calendar.pointer.y;
        let above = (viewport.top() + edge - y).max(px(0.0));
        let below = (y - (viewport.bottom() - edge)).max(px(0.0));
        let speed = |depth: Pixels| (depth / edge).min(1.0) * AUTOSCROLL_MAX_STEP_PX;
        px(speed(above) - speed(below))
    }

    pub(crate) fn on_drag_modifiers(&mut self, modifiers: Modifiers, cx: &mut Context<Self>) {
        if self
            .calendar
            .drag
            .as_ref()
            .is_some_and(CalendarDrag::is_dragging)
        {
            self.drag_to(self.calendar.pointer, modifiers, cx);
        }
    }

    /// Follows the pointer everywhere, also outside the grid and the window. While something is
    /// dragged, a cover keeps the cursor steady and stops the cards below from reacting.
    pub(crate) fn render_drag_tracker(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let workspace = cx.entity();
        let cover = self
            .calendar
            .drag
            .as_ref()
            .filter(|drag| drag.is_dragging())
            .map(|drag| div().absolute().inset_0().occlude().cursor(drag.cursor()));
        div()
            .absolute()
            .inset_0()
            .child(
                canvas(
                    |_, _, _| (),
                    move |_, (), window, _| listen_for_drag(workspace, window),
                )
                .size_0(),
            )
            .children(cover)
    }

    /// Records where the day cells are, so a pointer position maps to a day.
    pub(crate) fn render_day_area_probe(&self) -> impl IntoElement + use<> {
        let day_area = self.calendar.day_area.clone();
        canvas(
            move |bounds: Bounds<Pixels>, _, _| day_area.set(bounds),
            |_, (), _, _| {},
        )
        .absolute()
        .inset_0()
    }
}

pub(crate) fn is_past_threshold(pressed_at: Point<Pixels>, position: Point<Pixels>) -> bool {
    (position - pressed_at).magnitude() >= DRAG_THRESHOLD_PX.into()
}

fn listen_for_drag(workspace: Entity<PigeonWorkspace>, window: &mut Window) {
    let on_move = workspace.clone();
    window.on_mouse_event(move |event: &MouseMoveEvent, phase, window, cx| {
        if phase == DispatchPhase::Capture {
            on_move.update(cx, |this, cx| this.on_drag_move(event, window, cx));
        }
    });
    window.on_mouse_event(move |event: &MouseUpEvent, phase, window, cx| {
        if phase == DispatchPhase::Capture {
            workspace.update(cx, |this, cx| this.on_drag_end(event, window, cx));
        }
    });
}
