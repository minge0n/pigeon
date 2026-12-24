use gpui::{AnyElement, ClickEvent, Context, Entity, SharedString, Window, div, prelude::*, px};
use noon::{
    Button, ButtonSize, FontWeight, ModalSurface, NoonAppExt, Radius, ToastTone, TypeScale,
    tabular_nums,
};
use pim_core::model::{RecurrenceScope, RsvpStatus};

use crate::actions::{CTX_POPOVER, ConfirmItem, SelectNextItem, SelectPrevItem};
use crate::bridge::{
    BackendError, CalendarEventCardVm, CalendarEventUpsertRequest, CalendarRsvpAction,
};
use crate::calendar_drag::EventPreview;
use crate::calendar_editor::EventEditor;
use crate::calendar_layout::format_event_span;
use crate::calendar_recurrence::summarize_rrule;
use crate::calendar_series::{CalendarUndoReceipt, calendar_error_message};
use crate::invite_card::rsvp_confirmation;
use crate::workspace::{Overlay, PigeonWorkspace, UndoEntry};

/// Something the user asked to do to an event, before it is known how much of a series it
/// covers.
#[derive(Debug, Clone)]
pub(crate) enum CalendarChange {
    Save {
        event: Option<Box<CalendarEventCardVm>>,
        request: Box<CalendarEventUpsertRequest>,
        label: SharedString,
    },
    Delete {
        event: Box<CalendarEventCardVm>,
    },
}

impl CalendarChange {
    fn event(&self) -> Option<&CalendarEventCardVm> {
        match self {
            Self::Save { event, .. } => event.as_deref(),
            Self::Delete { event } => Some(event),
        }
    }

    /// Another repeat rule or another calendar cannot apply to a single occurrence.
    fn needs_entire_series(&self) -> bool {
        match self {
            Self::Save { event, request, .. } => event.as_ref().is_some_and(|event| {
                request.rrule != event.rrule_text || request.calendar_id != event.calendar_id
            }),
            Self::Delete { .. } => false,
        }
    }
}

#[derive(Clone)]
pub(crate) struct ScopePrompt {
    change: CalendarChange,
    choices: Vec<RecurrenceScope>,
    highlighted: usize,
    /// The editor to go back to when the user cancels.
    editor: Option<Entity<EventEditor>>,
}

impl PigeonWorkspace {
    pub(crate) fn reschedule_event(
        &mut self,
        preview: EventPreview,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let tz = self.calendar.tz;
        let moved = CalendarEventCardVm {
            start_utc: preview.span.0,
            end_utc: preview.span.1,
            ..preview.event.clone()
        };
        let mut request = preview.event.upsert_request(tz);
        (request.start_utc, request.end_utc) = moved.edit_span(tz);
        let when = format_event_span(moved.start_utc, moved.end_utc, moved.is_all_day, tz);
        let change = CalendarChange::Save {
            event: Some(Box::new(preview.event.clone())),
            request: Box::new(request),
            label: format!("Moved to {when}").into(),
        };
        self.calendar.pending_preview = Some(preview);
        self.request_calendar_change(change, None, window, cx);
    }

    /// Applies a change, after asking how much of the series it covers when the event repeats.
    pub(crate) fn request_calendar_change(
        &mut self,
        change: CalendarChange,
        editor: Option<Entity<EventEditor>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let recurrence_id = change
            .event()
            .filter(|event| event.is_recurring)
            .and_then(|event| event.recurrence_id_utc);
        let Some(recurrence_id_utc) = recurrence_id else {
            self.apply_calendar_change(change, RecurrenceScope::EntireSeries, editor, window, cx);
            return;
        };
        let mut choices = vec![RecurrenceScope::EntireSeries];
        if !change.needs_entire_series() {
            choices.insert(0, RecurrenceScope::SingleOccurrence { recurrence_id_utc });
        }
        self.overlay = Some(Overlay::RecurrenceScope(Box::new(ScopePrompt {
            change,
            choices,
            highlighted: 0,
            editor,
        })));
        self.focus_primary(window, cx);
        cx.notify();
    }

    fn apply_calendar_change(
        &mut self,
        change: CalendarChange,
        scope: RecurrenceScope,
        editor: Option<Entity<EventEditor>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.calendar.pending_preview = None;
        let (outcome, label) = match change {
            CalendarChange::Save { request, label, .. } => {
                let request = CalendarEventUpsertRequest { scope, ..*request };
                (self.backend.upsert_calendar_event(request), label)
            }
            CalendarChange::Delete { event } => (
                self.backend
                    .delete_calendar_event(&event.event_ref(), scope),
                SharedString::from(format!("Deleted {}", event.summary)),
            ),
        };
        match outcome {
            Ok(receipt) => {
                self.record_calendar_undo(label, receipt, cx);
                self.close_overlay(window, cx);
                self.reload_snapshot(cx);
            }
            Err(err) => self.show_calendar_error(err, editor, window, cx),
        }
    }

    fn record_calendar_undo(
        &mut self,
        label: SharedString,
        receipt: CalendarUndoReceipt,
        cx: &mut Context<Self>,
    ) {
        self.undo_stack.push(UndoEntry::Calendar {
            label: label.clone(),
            receipt,
        });
        self.push_toast(label, ToastTone::Success, true, cx);
    }

    fn show_calendar_error(
        &mut self,
        err: BackendError,
        editor: Option<Entity<EventEditor>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let message = calendar_error_message(err);
        let Some(editor) = editor else {
            self.close_overlay(window, cx);
            self.push_toast(message, ToastTone::Error, false, cx);
            return;
        };
        editor.update(cx, |editor, cx| editor.show_error(message, cx));
        self.overlay = Some(Overlay::EventEditor(editor));
        self.focus_primary(window, cx);
        cx.notify();
    }

    pub(crate) fn respond_to_event(
        &mut self,
        event: &CalendarEventCardVm,
        response: RsvpStatus,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let outcome = self.backend.respond_calendar_rsvp(CalendarRsvpAction {
            account_id: event.account_id,
            calendar_id: event.calendar_id,
            event_id: event.event_id,
            ical_uid: event.ical_uid.clone(),
            sequence: event.sequence,
            scope: RecurrenceScope::EntireSeries,
            response,
            source_message_id: None,
        });
        match outcome {
            Ok(status) => {
                self.close_overlay(window, cx);
                self.push_toast(rsvp_confirmation(status), ToastTone::Success, false, cx);
                self.reload_snapshot(cx);
            }
            Err(err) => self.show_calendar_error(err, None, window, cx),
        }
    }

    fn move_scope_highlight(&mut self, delta: isize, cx: &mut Context<Self>) {
        if let Some(Overlay::RecurrenceScope(prompt)) = &mut self.overlay {
            let last = prompt.choices.len() - 1;
            prompt.highlighted = prompt.highlighted.saturating_add_signed(delta).min(last);
            cx.notify();
        }
    }

    fn choose_scope(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(Overlay::RecurrenceScope(prompt)) = &self.overlay else {
            return;
        };
        let ScopePrompt {
            change,
            choices,
            editor,
            ..
        } = prompt.as_ref().clone();
        if let Some(scope) = choices.get(index) {
            self.apply_calendar_change(change, *scope, editor, window, cx);
        }
    }

    /// Leaves the prompt without changing anything: back to the editor, or back to the grid
    /// with the event where it was.
    pub(crate) fn cancel_scope_prompt(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.calendar.pending_preview = None;
        let editor = match self.overlay.take() {
            Some(Overlay::RecurrenceScope(prompt)) => prompt.editor,
            other => {
                self.overlay = other;
                return;
            }
        };
        self.overlay = editor.map(Overlay::EventEditor);
        self.focus_primary(window, cx);
        cx.notify();
    }

    fn render_scope_choice(
        &self,
        index: usize,
        prompt: &ScopePrompt,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let colors = cx.noon().colors;
        let tz = self.calendar.tz;
        let event = prompt.change.event();
        let (selector, title, detail) = match prompt.choices[index] {
            RecurrenceScope::SingleOccurrence { .. } => (
                "scope-this-event",
                "This event only",
                event.map(|event| {
                    let start = event.start_utc.with_timezone(&tz);
                    start.format("%A, %B %-d").to_string()
                }),
            ),
            RecurrenceScope::EntireSeries => (
                "scope-all-events",
                "All events in series",
                event
                    .and_then(|event| event.rrule_text.as_deref())
                    .map(|rule| summarize_rrule(rule, tz)),
            ),
        };
        let is_highlighted = index == prompt.highlighted;
        div()
            .id(selector)
            .debug_selector(move || selector.to_string())
            .px(px(12.0))
            .py(px(10.0))
            .flex()
            .flex_col()
            .gap(px(2.0))
            .rounded(px(Radius::MD))
            .border_1()
            .border_color(if is_highlighted {
                colors.border_strong
            } else {
                colors.border
            })
            .when(is_highlighted, |el| el.bg(colors.surface_2))
            .cursor_pointer()
            .hover(|style| style.bg(colors.surface_2))
            .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
                this.choose_scope(index, window, cx)
            }))
            .child(
                div()
                    .text_size(px(TypeScale::SM))
                    .font_weight(FontWeight::MEDIUM)
                    .child(title),
            )
            .children(detail.map(|detail| {
                div()
                    .text_size(px(TypeScale::XS))
                    .text_color(colors.text_3)
                    .font_features(tabular_nums())
                    .child(detail)
            }))
            .into_any_element()
    }

    pub(crate) fn render_scope_prompt(
        &self,
        prompt: &ScopePrompt,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let colors = cx.noon().colors;
        let is_deletion = matches!(prompt.change, CalendarChange::Delete { .. });
        let title = if is_deletion {
            "Delete repeating event"
        } else {
            "Change repeating event"
        };
        let summary = prompt
            .change
            .event()
            .map(|event| event.summary.clone())
            .unwrap_or_default();
        let hint = prompt
            .change
            .needs_entire_series()
            .then_some("A new repeat pattern or calendar applies to every event in the series.");
        let choices: Vec<AnyElement> = (0..prompt.choices.len())
            .map(|index| self.render_scope_choice(index, prompt, cx))
            .collect();

        div()
            .key_context(CTX_POPOVER)
            .track_focus(&self.popover_focus)
            .w_full()
            .flex()
            .justify_center()
            .on_action(
                cx.listener(|this, _: &SelectPrevItem, _, cx| this.move_scope_highlight(-1, cx)),
            )
            .on_action(
                cx.listener(|this, _: &SelectNextItem, _, cx| this.move_scope_highlight(1, cx)),
            )
            .on_action(cx.listener(|this, _: &ConfirmItem, window, cx| {
                if let Some(Overlay::RecurrenceScope(prompt)) = &this.overlay {
                    this.choose_scope(prompt.highlighted, window, cx);
                }
            }))
            .child(
                ModalSurface::new()
                    .max_width(400.0)
                    .child(
                        div()
                            .px(px(20.0))
                            .pt(px(18.0))
                            .pb(px(14.0))
                            .flex()
                            .flex_col()
                            .gap(px(4.0))
                            .child(
                                div()
                                    .text_size(px(TypeScale::MD))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .child(title),
                            )
                            .child(
                                div()
                                    .truncate()
                                    .text_size(px(TypeScale::SM))
                                    .text_color(colors.text_2)
                                    .child(summary),
                            )
                            .children(hint.map(|hint| {
                                div()
                                    .pt(px(4.0))
                                    .text_size(px(TypeScale::XS))
                                    .text_color(colors.text_3)
                                    .child(hint)
                            })),
                    )
                    .child(
                        div()
                            .px(px(20.0))
                            .flex()
                            .flex_col()
                            .gap(px(8.0))
                            .children(choices),
                    )
                    .child(
                        div().px(px(20.0)).py(px(14.0)).flex().justify_end().child(
                            Button::ghost("scope-cancel", "Cancel")
                                .size(ButtonSize::Sm)
                                .kbd("esc")
                                .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                                    this.cancel_scope_prompt(window, cx)
                                })),
                        ),
                    ),
            )
            .into_any_element()
    }
}
