use gpui::{App, Context, Entity, Subscription, Window, prelude::*};
use noon::ToastTone;
use pigeon_core::model::RsvpStatus;

use crate::bridge::CalendarEventCardVm;
use crate::calendar_drag::EventPreview;
use crate::calendar_layout::format_event_span;
use crate::calendar_series::calendar_error_message;
use crate::event_details::answer_event;
use crate::event_reminders::ReminderChoice;
use crate::event_scope::{
    AppliedChange, CalendarChange, ScopePicker, ScopePickerEvent, SeriesScope,
};
use crate::invite_card::rsvp_confirmation;
use crate::preferences::Preferences;
use crate::secondary_windows::tell_main_window;
use crate::workspace::{Overlay, PigeonWorkspace, UndoEntry};

/// The question of how much of a series a change in the calendar covers.
pub(crate) struct ScopeQuestion {
    pub(crate) picker: Entity<ScopePicker>,
    _choice: Subscription,
}

pub(crate) fn remember_reminder(ical_uid: &str, reminder: ReminderChoice, cx: &mut App) {
    Preferences::update(cx, |preferences| {
        preferences.event_reminders.choose(ical_uid, reminder)
    });
}

/// Files a change that another window made, so that the main window shows it and can undo it.
pub(crate) fn note_applied_change(applied: AppliedChange, cx: &mut App) {
    tell_main_window(
        move |workspace, _, cx| workspace.record_applied_change(applied, cx),
        cx,
    );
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
            reminder: None,
        };
        self.calendar.pending_preview = Some(preview);
        self.request_calendar_change(change, window, cx);
    }

    /// Applies a change, after asking how much of the series it covers when the event repeats.
    pub(crate) fn request_calendar_change(
        &mut self,
        change: CalendarChange,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if change.scopes().is_empty() {
            self.apply_calendar_change(change, SeriesScope::AllEvents, window, cx);
            return;
        }
        let tz = self.calendar.tz;
        let picker = cx.new(|cx| ScopePicker::new(change, tz, cx));
        let choice = cx.subscribe_in(
            &picker,
            window,
            |this, picker, event, window, cx| match event {
                ScopePickerEvent::Picked(scope) => {
                    let change = picker.read(cx).change().clone();
                    this.apply_calendar_change(change, *scope, window, cx);
                }
                ScopePickerEvent::Cancelled => this.close_overlay(window, cx),
            },
        );
        self.overlay = Some(Overlay::RecurrenceScope(ScopeQuestion {
            picker,
            _choice: choice,
        }));
        self.focus_primary(window, cx);
        cx.notify();
    }

    fn apply_calendar_change(
        &mut self,
        change: CalendarChange,
        scope: SeriesScope,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let applied = change.apply(scope, self.backend.as_ref());
        self.close_overlay(window, cx);
        match applied {
            Ok(applied) => self.record_applied_change(applied, cx),
            Err(err) => self.push_toast(calendar_error_message(err), ToastTone::Error, false, cx),
        }
    }

    pub(crate) fn record_applied_change(&mut self, applied: AppliedChange, cx: &mut Context<Self>) {
        if let Some((ical_uid, reminder)) = &applied.reminder {
            remember_reminder(ical_uid, *reminder, cx);
        }
        self.undo_stack.push(UndoEntry::Calendar {
            label: applied.label.clone(),
            receipt: applied.receipt,
        });
        self.push_toast(applied.label, ToastTone::Success, true, cx);
        self.reload_snapshot(cx);
    }

    pub(crate) fn respond_to_event(
        &mut self,
        event: &CalendarEventCardVm,
        response: RsvpStatus,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let answered = answer_event(self.backend.as_ref(), event, response);
        self.close_overlay(window, cx);
        match answered {
            Ok(status) => {
                self.push_toast(rsvp_confirmation(status), ToastTone::Success, false, cx);
                self.reload_snapshot(cx);
            }
            Err(err) => self.push_toast(calendar_error_message(err), ToastTone::Error, false, cx),
        }
    }
}
