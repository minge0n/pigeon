use chrono::{DateTime, Utc};
use gpui::{
    AnyElement, App, ClickEvent, Context, EventEmitter, FocusHandle, Focusable, Render,
    SharedString, Window, div, prelude::*, px,
};
use noon::{
    Button, ButtonSize, FontWeight, ModalSurface, NoonAppExt, Radius, TypeScale, tabular_nums,
};
use pigeon_core::ical::Tz;
use pigeon_core::model::RecurrenceScope;

use crate::actions::{CTX_POPOVER, ConfirmItem, SelectNextItem, SelectPrevItem};
use crate::bridge::{BackendError, CalendarEventCardVm, CalendarEventUpsertRequest, MailUiBackend};
use crate::calendar_menu::invited_status;
use crate::calendar_recurrence::summarize_rrule;
use crate::calendar_series::CalendarUndoReceipt;
use crate::event_reminders::ReminderChoice;
use crate::local_time::local_time;

/// Something the user asked to do to an event, before it is known how much of a series it
/// covers.
#[derive(Debug, Clone)]
pub(crate) enum CalendarChange {
    Save {
        event: Option<Box<CalendarEventCardVm>>,
        request: Box<CalendarEventUpsertRequest>,
        label: SharedString,
        /// `None` leaves the reminder of the event as it is.
        reminder: Option<ReminderChoice>,
    },
    Delete {
        event: Box<CalendarEventCardVm>,
    },
}

/// How much of a repeating event a change covers, counted from the occurrence the user picked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SeriesScope {
    ThisEvent { recurrence_id_utc: DateTime<Utc> },
    ThisAndFollowing,
    AllEvents,
}

/// What a change did, with everything that takes it back.
#[derive(Debug, Clone)]
pub(crate) struct AppliedChange {
    pub(crate) label: SharedString,
    pub(crate) receipt: CalendarUndoReceipt,
    /// The reminder the user chose, with the UID of the event it is for.
    pub(crate) reminder: Option<(String, ReminderChoice)>,
}

impl CalendarChange {
    fn event(&self) -> Option<&CalendarEventCardVm> {
        match self {
            Self::Save { event, .. } => event.as_deref(),
            Self::Delete { event } => Some(event),
        }
    }

    /// Another repeat rule or another calendar cannot apply to a single occurrence.
    fn needs_series(&self) -> bool {
        match self {
            Self::Save { event, request, .. } => event.as_ref().is_some_and(|event| {
                request.rrule != event.rrule_text || request.calendar_id != event.calendar_id
            }),
            Self::Delete { .. } => false,
        }
    }

    /// The parts of the series the user can choose from. It is empty when the event does not
    /// repeat, so there is nothing to ask.
    pub(crate) fn scopes(&self) -> Vec<SeriesScope> {
        let occurrence = self
            .event()
            .filter(|event| event.is_recurring)
            .and_then(|event| Some((event, event.recurrence_id_utc?)));
        let Some((event, recurrence_id_utc)) = occurrence else {
            return Vec::new();
        };
        // Someone else's series can only be split by its organizer.
        let is_own_series = event.rrule_text.is_some() && invited_status(event).is_none();
        let mut scopes = Vec::new();
        if !self.needs_series() {
            scopes.push(SeriesScope::ThisEvent { recurrence_id_utc });
        }
        if is_own_series {
            scopes.push(SeriesScope::ThisAndFollowing);
        }
        scopes.push(SeriesScope::AllEvents);
        scopes
    }

    pub(crate) fn apply(
        self,
        scope: SeriesScope,
        backend: &dyn MailUiBackend,
    ) -> Result<AppliedChange, BackendError> {
        let stored_scope = match scope {
            SeriesScope::ThisEvent { recurrence_id_utc } => {
                Some(RecurrenceScope::SingleOccurrence { recurrence_id_utc })
            }
            SeriesScope::AllEvents => Some(RecurrenceScope::EntireSeries),
            SeriesScope::ThisAndFollowing => None,
        };
        let (receipt, label, reminder) = match self {
            Self::Save {
                request,
                label,
                reminder,
                ..
            } => {
                let receipt = match stored_scope {
                    Some(scope) => backend
                        .upsert_calendar_event(CalendarEventUpsertRequest { scope, ..*request })?,
                    None => backend.change_following_events(*request)?,
                };
                (receipt, label, reminder)
            }
            Self::Delete { event } => {
                let event_ref = event.event_ref();
                let receipt = match stored_scope {
                    Some(scope) => backend.delete_calendar_event(&event_ref, scope)?,
                    None => backend.delete_following_events(&event_ref)?,
                };
                (receipt, format!("Deleted {}", event.summary).into(), None)
            }
        };
        let reminder = reminder.and_then(|reminder| {
            let saved = receipt.changes.first()?;
            Some((saved.key.ical_uid.clone(), reminder))
        });
        Ok(AppliedChange {
            label,
            receipt,
            reminder,
        })
    }
}

pub(crate) enum ScopePickerEvent {
    Picked(SeriesScope),
    Cancelled,
}

/// Asks how much of a series a change covers.
pub(crate) struct ScopePicker {
    focus: FocusHandle,
    change: CalendarChange,
    scopes: Vec<SeriesScope>,
    highlighted: usize,
    tz: Tz,
}

impl EventEmitter<ScopePickerEvent> for ScopePicker {}

impl ScopePicker {
    pub(crate) fn new(change: CalendarChange, tz: Tz, cx: &mut Context<Self>) -> Self {
        let scopes = change.scopes();
        let highlighted = if change.needs_series() {
            scopes.len().saturating_sub(1)
        } else {
            0
        };
        Self {
            focus: cx.focus_handle(),
            change,
            scopes,
            highlighted,
            tz,
        }
    }

    pub(crate) fn change(&self) -> &CalendarChange {
        &self.change
    }

    fn move_highlight(&mut self, delta: isize, cx: &mut Context<Self>) {
        let last = self.scopes.len().saturating_sub(1);
        self.highlighted = self.highlighted.saturating_add_signed(delta).min(last);
        cx.notify();
    }

    fn pick(&mut self, index: usize, cx: &mut Context<Self>) {
        if let Some(scope) = self.scopes.get(index) {
            cx.emit(ScopePickerEvent::Picked(*scope));
        }
    }

    fn render_scope(&self, index: usize, cx: &mut Context<Self>) -> AnyElement {
        let colors = cx.noon().colors;
        let tz = self.tz;
        let event = self.change.event();
        let day = event.map(|event| {
            let start = local_time(event.start_utc, tz);
            start.format("%A, %B %-d").to_string()
        });
        let (selector, title, detail) = match self.scopes[index] {
            SeriesScope::ThisEvent { .. } => ("scope-this-event", "This event", day),
            SeriesScope::ThisAndFollowing => (
                "scope-following-events",
                "This and following events",
                day.map(|day| format!("From {day} on")),
            ),
            SeriesScope::AllEvents => (
                "scope-all-events",
                "All events",
                event
                    .and_then(|event| event.rrule_text.as_deref())
                    .map(|rule| summarize_rrule(rule, tz)),
            ),
        };
        let is_highlighted = index == self.highlighted;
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
            .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| this.pick(index, cx)))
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
}

impl Focusable for ScopePicker {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl Render for ScopePicker {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let colors = cx.noon().colors;
        let title = match self.change {
            CalendarChange::Delete { .. } => "Delete repeating event",
            CalendarChange::Save { .. } => "Change repeating event",
        };
        let summary = self
            .change
            .event()
            .map(|event| event.summary.clone())
            .unwrap_or_default();
        let hint = self
            .change
            .needs_series()
            .then_some("You can't change the repeat or calendar for just one event.");
        let scopes: Vec<AnyElement> = (0..self.scopes.len())
            .map(|index| self.render_scope(index, cx))
            .collect();

        div()
            .key_context(CTX_POPOVER)
            .track_focus(&self.focus)
            .w_full()
            .flex()
            .justify_center()
            .on_action(cx.listener(|this, _: &SelectPrevItem, _, cx| this.move_highlight(-1, cx)))
            .on_action(cx.listener(|this, _: &SelectNextItem, _, cx| this.move_highlight(1, cx)))
            .on_action(cx.listener(|this, _: &ConfirmItem, _, cx| this.pick(this.highlighted, cx)))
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
                            .children(scopes),
                    )
                    .child(
                        div().px(px(20.0)).py(px(14.0)).flex().justify_end().child(
                            Button::ghost("scope-cancel", "Cancel")
                                .size(ButtonSize::Sm)
                                .kbd("esc")
                                .on_click(cx.listener(|_, _: &ClickEvent, _, cx| {
                                    cx.emit(ScopePickerEvent::Cancelled)
                                })),
                        ),
                    ),
            )
    }
}
