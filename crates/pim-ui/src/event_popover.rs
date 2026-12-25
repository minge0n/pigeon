use gpui::{
    AnyElement, ClickEvent, Context, Entity, MouseDownEvent, Pixels, Point, Subscription, Window,
    anchored, deferred, div, prelude::*, px,
};
use noon::{
    Button, ButtonSize, IconButton, IconName, MotionDuration, MotionExt, PopoverSurface, ToastTone,
};

use crate::actions::{CTX_POPOVER, ConfirmItem};
use crate::bridge::CalendarEventCardVm;
use crate::event_details::{EventDetails, EventDetailsEvent};
use crate::event_scope::CalendarChange;
use crate::invite_card::rsvp_confirmation;
use crate::workspace::{Overlay, PigeonWorkspace};

const POPOVER_WIDTH: f32 = 360.0;
const POPOVER_PADDING: f32 = 16.0;
const DETAILS_MAX_HEIGHT: f32 = 380.0;

/// What a clicked event is about, next to where it was clicked.
pub(crate) struct EventPopover {
    details: Entity<EventDetails>,
    position: Point<Pixels>,
    _answers: Subscription,
}

impl EventPopover {
    pub(crate) fn event(&self, cx: &gpui::App) -> CalendarEventCardVm {
        self.details.read(cx).event().clone()
    }

    pub(crate) fn refresh(&self, cx: &mut gpui::App) {
        self.details.update(cx, |details, cx| details.refresh(cx));
    }
}

impl PigeonWorkspace {
    /// The event whose details are open next to it.
    pub fn event_popover(&self) -> Option<&Entity<EventDetails>> {
        match &self.overlay {
            Some(Overlay::Event(popover)) => Some(&popover.details),
            _ => None,
        }
    }

    pub(crate) fn show_event_popover(
        &mut self,
        event: CalendarEventCardVm,
        position: Point<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.calendar.selected = Some((event.event_id, event.start_utc));
        let details = cx.new(|_| EventDetails::new(self.backend.clone(), event));
        let answers = cx.subscribe(&details, |this, _, event, cx| {
            let EventDetailsEvent::Answered(answer) = *event;
            this.push_toast(rsvp_confirmation(answer), ToastTone::Success, false, cx);
            this.reload_snapshot(cx);
        });
        self.overlay = Some(Overlay::Event(EventPopover {
            details,
            position,
            _answers: answers,
        }));
        self.focus_primary(window, cx);
        cx.notify();
    }

    fn leave_event_popover(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<CalendarEventCardVm> {
        let Some(Overlay::Event(popover)) = &self.overlay else {
            return None;
        };
        let event = popover.event(cx);
        self.close_overlay(window, cx);
        Some(event)
    }

    fn edit_popover_event(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(event) = self.leave_event_popover(window, cx) {
            self.edit_event(event, cx);
        }
    }

    pub(crate) fn view_popover_event(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(event) = self.leave_event_popover(window, cx) {
            self.view_event(event, cx);
        }
    }

    pub(crate) fn render_event_popover(
        &self,
        popover: &EventPopover,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let is_writable = popover.details.read(cx).event().is_writable;
        // The second press of a double-click lands here, because the popover opened in between.
        let close = cx.listener(|this, press: &MouseDownEvent, window, cx| {
            cx.stop_propagation();
            if press.click_count >= 2 {
                this.view_popover_event(window, cx);
            } else {
                this.close_overlay(window, cx);
            }
        });
        let delete = IconButton::new("event-popover-delete", IconName::Trash)
            .size(28.0)
            .icon_size(15.0)
            .tooltip("Delete event")
            .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                if let Some(event) = this.leave_event_popover(window, cx) {
                    let change = CalendarChange::Delete {
                        event: Box::new(event),
                    };
                    this.request_calendar_change(change, window, cx);
                }
            }));
        let footer = div()
            .flex()
            .items_center()
            .gap(px(8.0))
            .when(is_writable, |el| {
                el.child(
                    div()
                        .debug_selector(|| "event-popover-delete".to_string())
                        .child(delete),
                )
            })
            .child(div().flex_1())
            .child(
                div()
                    .debug_selector(|| "event-popover-open".to_string())
                    .child(
                        Button::ghost("event-popover-open", "Open in New Window")
                            .size(ButtonSize::Sm)
                            .kbd("⌘O")
                            .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                                this.view_popover_event(window, cx)
                            })),
                    ),
            )
            .when(is_writable, |el| {
                el.child(
                    div()
                        .debug_selector(|| "event-popover-edit".to_string())
                        .child(
                            Button::outline("event-popover-edit", "Edit")
                                .size(ButtonSize::Sm)
                                .kbd("↵")
                                .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                                    this.edit_popover_event(window, cx)
                                })),
                        ),
                )
            });
        let content = div()
            .flex()
            .flex_col()
            .gap(px(14.0))
            .child(
                div()
                    .id("event-popover-details")
                    .max_h(px(DETAILS_MAX_HEIGHT))
                    .overflow_y_scroll()
                    .child(popover.details.clone()),
            )
            .child(footer);

        div()
            .track_focus(&self.overlay_focus)
            .child(
                div()
                    .key_context(CTX_POPOVER)
                    .track_focus(&self.popover_focus)
                    .on_action(cx.listener(|this, _: &ConfirmItem, window, cx| {
                        this.edit_popover_event(window, cx)
                    }))
                    .child(
                        deferred(
                            div()
                                .id("event-popover-scrim")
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
                                .position(popover.position)
                                .snap_to_window_with_margin(px(8.0))
                                .child(
                                    div()
                                        .debug_selector(|| "event-popover".to_string())
                                        .occlude()
                                        .child(
                                            PopoverSurface::new()
                                                .width(POPOVER_WIDTH)
                                                .padding(POPOVER_PADDING)
                                                .child(content),
                                        )
                                        .fade_in("event-popover-in", MotionDuration::FAST),
                                ),
                        )
                        .with_priority(61),
                    ),
            )
            .into_any_element()
    }
}
