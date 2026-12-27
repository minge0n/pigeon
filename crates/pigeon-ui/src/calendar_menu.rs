use gpui::{
    AnyElement, App, Context, MouseButton, MouseDownEvent, Pixels, Point, SharedString, Window,
    anchored, deferred, div, prelude::*, px,
};
use noon::{
    ContextMenu, FontWeight, Icon, IconName, MenuEntry, MenuEntryItem, MotionDuration, MotionExt,
    NoonAppExt, Radius, TypeScale, step_menu_index,
};
use pigeon_core::model::RsvpStatus;

use crate::actions::{CTX_POPOVER, ConfirmItem, SelectNextItem, SelectPrevItem};
use crate::bridge::CalendarEventCardVm;
use crate::event_scope::CalendarChange;
use crate::workspace::{Overlay, PigeonWorkspace};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EventCommand {
    Edit,
    OpenWindow,
    Join,
    Respond(RsvpStatus),
    Duplicate,
    Delete,
}

impl EventCommand {
    fn id(self) -> &'static str {
        match self {
            Self::Edit => "event-menu-edit",
            Self::OpenWindow => "event-menu-open-window",
            Self::Join => "event-menu-join",
            Self::Respond(RsvpStatus::Accepted) => "event-menu-accept",
            Self::Respond(RsvpStatus::Tentative) => "event-menu-tentative",
            Self::Respond(_) => "event-menu-decline",
            Self::Duplicate => "event-menu-duplicate",
            Self::Delete => "event-menu-delete",
        }
    }
}

#[derive(Clone)]
pub(crate) struct EventMenu {
    event: Box<CalendarEventCardVm>,
    position: Point<Pixels>,
    highlighted: Option<usize>,
}

/// The reply of an invited account. Organizers and events without guests have none.
pub(crate) fn invited_status(event: &CalendarEventCardVm) -> Option<RsvpStatus> {
    event
        .attendees
        .iter()
        .find(|attendee| attendee.is_self && !attendee.is_organizer)
        .map(|attendee| event.self_rsvp.unwrap_or(attendee.partstat))
}

/// What the menu of an event offers. `None` is a separator.
fn event_menu_rows(event: &CalendarEventCardVm) -> Vec<Option<EventCommand>> {
    let mut rows = Vec::new();
    if event.is_writable {
        rows.push(Some(EventCommand::Edit));
    }
    rows.push(Some(EventCommand::OpenWindow));
    if event.conference_url.is_some() {
        rows.push(Some(EventCommand::Join));
    }
    if invited_status(event).is_some() {
        rows.extend([
            None,
            Some(EventCommand::Respond(RsvpStatus::Accepted)),
            Some(EventCommand::Respond(RsvpStatus::Tentative)),
            Some(EventCommand::Respond(RsvpStatus::Declined)),
        ]);
    }
    if event.is_writable {
        rows.extend([
            None,
            Some(EventCommand::Duplicate),
            Some(EventCommand::Delete),
        ]);
    }
    rows
}

/// Opens the meeting link without also clicking or dragging the card around the button.
pub(crate) fn join_button(
    event: &CalendarEventCardVm,
    surface: &str,
    cx: &App,
) -> Option<AnyElement> {
    let url = event.conference_url.clone()?;
    let colors = cx.noon().colors;
    let selector = format!("{surface}-join-{}", event.event_id);
    let id = format!("{selector}-{}", event.start_utc.timestamp());
    Some(
        div()
            .id(SharedString::from(id))
            .debug_selector(move || selector)
            .flex_shrink_0()
            .h(px(20.0))
            .px(px(9.0))
            .flex()
            .items_center()
            .gap(px(4.0))
            .rounded(px(Radius::FULL))
            .border_1()
            .border_color(colors.border_strong)
            .bg(colors.bg)
            .text_size(px(TypeScale::XS2))
            .font_weight(FontWeight::MEDIUM)
            .text_color(colors.text_1)
            .cursor_pointer()
            .hover(|style| style.bg(colors.surface_3))
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_click(move |_, _, cx| {
                cx.stop_propagation();
                cx.open_url(&url);
            })
            .child("Join")
            .child(
                Icon::new(IconName::ArrowUpRight)
                    .size(11.0)
                    .color(colors.text_2),
            )
            .into_any_element(),
    )
}

impl PigeonWorkspace {
    pub(crate) fn open_event_menu(
        &mut self,
        event: &CalendarEventCardVm,
        mouse: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        cx.stop_propagation();
        self.calendar.cancel_drag();
        self.overlay = Some(Overlay::EventMenu(EventMenu {
            event: Box::new(event.clone()),
            position: mouse.position,
            highlighted: None,
        }));
        self.focus_primary(window, cx);
        cx.notify();
    }

    fn event_menu_entry(
        &self,
        event: &CalendarEventCardVm,
        command: EventCommand,
        cx: &mut Context<Self>,
    ) -> MenuEntryItem {
        let (label, icon) = match command {
            EventCommand::Edit => ("Edit…", IconName::SquarePen),
            EventCommand::OpenWindow => ("Open in New Window", IconName::External),
            EventCommand::Join => ("Join meeting", IconName::Link),
            EventCommand::Respond(RsvpStatus::Accepted) => ("Accept", IconName::CheckCircle),
            EventCommand::Respond(RsvpStatus::Declined) => ("Decline", IconName::XCircle),
            EventCommand::Respond(_) => ("Maybe", IconName::Help),
            EventCommand::Duplicate => ("Duplicate", IconName::Copy),
            EventCommand::Delete => ("Delete", IconName::Trash),
        };
        let entry = MenuEntryItem::new(command.id(), label)
            .icon(icon)
            .danger(command == EventCommand::Delete)
            .on_click(
                cx.listener(move |this, _, window, cx| this.run_event_command(command, window, cx)),
            );
        match command {
            EventCommand::Respond(response) => {
                entry.checked(invited_status(event) == Some(response))
            }
            _ => entry,
        }
    }

    fn event_menu_entries(&self, menu: &EventMenu, cx: &mut Context<Self>) -> Vec<MenuEntry> {
        event_menu_rows(&menu.event)
            .into_iter()
            .enumerate()
            .map(|(index, command)| match command {
                Some(command) => MenuEntry::item(
                    self.event_menu_entry(&menu.event, command, cx)
                        .active(menu.highlighted == Some(index)),
                ),
                None => MenuEntry::separator(),
            })
            .collect()
    }

    fn move_event_menu_highlight(&mut self, direction: i8, cx: &mut Context<Self>) {
        let Some(Overlay::EventMenu(menu)) = &self.overlay else {
            return;
        };
        let menu = menu.clone();
        let entries = self.event_menu_entries(&menu, cx);
        let next = step_menu_index(&entries, menu.highlighted, direction);
        if let Some(Overlay::EventMenu(menu)) = &mut self.overlay {
            menu.highlighted = next;
            cx.notify();
        }
    }

    fn run_highlighted_event_command(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(Overlay::EventMenu(menu)) = &self.overlay else {
            return;
        };
        let highlighted = menu
            .highlighted
            .and_then(|index| event_menu_rows(&menu.event).get(index).copied().flatten());
        if let Some(command) = highlighted {
            self.run_event_command(command, window, cx);
        }
    }

    fn run_event_command(
        &mut self,
        command: EventCommand,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(Overlay::EventMenu(menu)) = self.overlay.take() else {
            return;
        };
        let event = *menu.event;
        match command {
            EventCommand::Edit => {
                self.close_overlay(window, cx);
                self.edit_event(event, cx);
            }
            EventCommand::OpenWindow => {
                self.close_overlay(window, cx);
                self.view_event(event, cx);
            }
            EventCommand::Join => {
                if let Some(url) = &event.conference_url {
                    cx.open_url(url);
                }
                self.close_overlay(window, cx);
            }
            EventCommand::Respond(response) => {
                self.respond_to_event(&event, response, window, cx);
            }
            EventCommand::Duplicate => self.duplicate_event(event, window, cx),
            EventCommand::Delete => {
                let change = CalendarChange::Delete {
                    event: Box::new(event),
                };
                self.request_calendar_change(change, window, cx);
            }
        }
    }

    /// Copies this one occurrence. Guests stay behind, so nobody gets a second invitation.
    fn duplicate_event(
        &mut self,
        event: CalendarEventCardVm,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let mut request = event.upsert_request(self.calendar.tz);
        request.existing = None;
        request.rrule = None;
        request.guests.clear();
        let change = CalendarChange::Save {
            event: None,
            request: Box::new(request),
            label: format!("Duplicated {}", event.summary).into(),
            reminder: None,
        };
        self.request_calendar_change(change, window, cx);
    }

    pub(crate) fn render_event_menu(&self, menu: &EventMenu, cx: &mut Context<Self>) -> AnyElement {
        let entries = self.event_menu_entries(menu, cx);
        let close = cx.listener(|this, _: &MouseDownEvent, window, cx| {
            cx.stop_propagation();
            this.close_overlay(window, cx);
        });
        let scrim = deferred(
            div()
                .id("event-menu-scrim")
                .absolute()
                .inset_0()
                .occlude()
                .on_any_mouse_down(close),
        )
        .with_priority(60);
        let menu = deferred(
            anchored()
                .position(menu.position)
                .snap_to_window_with_margin(px(8.0))
                .child(
                    div()
                        .debug_selector(|| "event-menu".to_string())
                        .occlude()
                        .child(ContextMenu::new(entries).width(208.0).dense(true))
                        .fade_in("event-menu-in", MotionDuration::FAST),
                ),
        )
        .with_priority(61);

        div()
            .track_focus(&self.overlay_focus)
            .child(
                div()
                    .key_context(CTX_POPOVER)
                    .track_focus(&self.popover_focus)
                    .on_action(cx.listener(|this, _: &SelectPrevItem, _, cx| {
                        this.move_event_menu_highlight(-1, cx)
                    }))
                    .on_action(cx.listener(|this, _: &SelectNextItem, _, cx| {
                        this.move_event_menu_highlight(1, cx)
                    }))
                    .on_action(cx.listener(|this, _: &ConfirmItem, window, cx| {
                        this.run_highlighted_event_command(window, cx)
                    }))
                    .child(scrim)
                    .child(menu),
            )
            .into_any_element()
    }
}
