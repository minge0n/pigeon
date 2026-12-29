use std::sync::Arc;

use chrono::Duration;
use gpui::{
    App, ClickEvent, Context, Entity, Focusable, Pixels, Render, Size, Subscription, Window, div,
    prelude::*, px, size,
};
use noon::{ModalOverlay, NoonAppExt, ToastTone, TypeScale};
use pigeon_core::ical::{AlarmTrigger, Tz};
use pigeon_core::model::Calendar;

use crate::actions::{
    CTX_EDITOR_WINDOW, CloseWindow, ComposeNew, CreateEvent, Dismiss, OpenSettings,
};
use crate::bridge::{CalendarEventCardVm, MailUiBackend};
use crate::calendar::{default_event_minutes, minute_now, today_in};
use crate::calendar_change::{note_applied_change, remember_reminder};
use crate::calendar_editor::{
    EventEditor, EventEditorContext, EventEditorEvent, EventEditorTarget,
};
use crate::calendar_layout::{CLICK_SLOT_MINUTES, DAY_MINUTES, instant_at};
use crate::calendar_series::calendar_error_message;
use crate::composer::ComposeRequest;
use crate::composer_window::open_composer_window;
use crate::event_details::answer_event;
use crate::event_reminders::{ReminderChoice, describe_lead};
use crate::event_scope::{CalendarChange, ScopePicker, ScopePickerEvent, SeriesScope};
use crate::event_viewer::open_event_viewer;
use crate::lifecycle::follow_activation;
use crate::preferences::Preferences;
use crate::secondary_windows::{
    SubjectWindow, WindowSubject, show_window, tell_main_window, windows_of, with_window_actions,
};
use crate::settings::SettingsTab;
use crate::visit::close_window;
use crate::window_frame::window_frame;
use crate::windows::{bring_forward, secondary_window_options, show_settings};

const WINDOW_SIZE: Size<Pixels> = size(px(540.0), px(620.0));
const WINDOW_MIN_SIZE: Size<Pixels> = size(px(460.0), px(500.0));
const CONTACT_POOL_LIMIT: usize = 200;

/// An event that is being made or changed, in a window of its own.
pub struct EventEditorWindow {
    backend: Arc<dyn MailUiBackend>,
    editor: Entity<EventEditor>,
    scope: Option<(Entity<ScopePicker>, Subscription)>,
    _edits: Subscription,
}

/// The next half hour of today, for as long as a new event takes.
pub(crate) fn next_slot(tz: Tz, cx: &App) -> (i64, i64) {
    let next = (minute_now(tz) / CLICK_SLOT_MINUTES + 1) * CLICK_SLOT_MINUTES;
    let length = default_event_minutes(cx);
    let start = next.min(DAY_MINUTES - length);
    (start, start + length)
}

pub(crate) fn new_event_target(backend: &dyn MailUiBackend, cx: &App) -> EventEditorTarget {
    let tz = backend.display_timezone();
    let today = today_in(tz);
    let (start, end) = next_slot(tz, cx);
    EventEditorTarget::Create {
        start: instant_at(today, start, tz),
        end: instant_at(today, end, tz),
        is_all_day: false,
    }
}

/// Opens the editor for a new event, or for one that exists. An event that is already being edited
/// keeps its window, and one that cannot be changed opens to read.
pub(crate) fn open_event_editor(
    backend: Arc<dyn MailUiBackend>,
    target: EventEditorTarget,
    cx: &mut App,
) {
    let existing = match &target {
        EventEditorTarget::Create { .. } | EventEditorTarget::Prefilled(_) => None,
        EventEditorTarget::Edit(event) => Some(event.as_ref()),
    };
    if let Some(event) = existing.filter(|event| !event.is_writable) {
        open_event_viewer(backend, event.clone(), cx).detach();
        return;
    }
    let calendars: Vec<Calendar> = backend
        .calendars()
        .into_iter()
        .filter(|calendar| calendar.is_writable)
        .collect();
    if calendars.is_empty() && existing.is_none() {
        tell_main_window(
            |workspace, _, cx| {
                workspace.push_toast(
                    "To add events, connect a calendar you can edit",
                    ToastTone::Default,
                    false,
                    cx,
                )
            },
            cx,
        );
        return;
    }

    let preferences = Preferences::global(cx);
    let reminder = match existing {
        Some(event) => preferences.event_reminders.choice(&event.ical_uid),
        None => preferences
            .default_reminder_mins
            .map_or(ReminderChoice::Never, ReminderChoice::MinutesBefore),
    };
    let context = EventEditorContext {
        tz: backend.display_timezone(),
        accounts: backend.accounts(),
        calendars,
        default_calendar: preferences.default_calendar,
        contacts: backend.search_contacts("", CONTACT_POOL_LIMIT).into(),
        reminder,
        default_reminder: describe_default_reminder(backend.as_ref(), existing, preferences),
        week_start: preferences.week_start,
    };
    let subject = existing.map(|event| WindowSubject::EventEditor(event.event_id, event.start_utc));
    let title = if existing.is_some() {
        "Edit Event"
    } else {
        "New Event"
    };
    show_window(
        subject,
        move |cx| secondary_window_options(title, WINDOW_SIZE, WINDOW_MIN_SIZE, cx),
        move |window, cx| EventEditorWindow::new(backend, context, target, window, cx),
        cx,
    )
    .detach();
}

/// Closes the event editors that have nothing to lose. One with typed changes comes forward and
/// asks about them. Returns whether any was open.
pub(crate) fn close_event_editors(cx: &mut App) -> bool {
    let editors: Vec<_> = windows_of::<EventEditorWindow>(cx).collect();
    for editor in &editors {
        editor
            .update(cx, |editor, window, cx| {
                editor.close_from_outside(window, cx)
            })
            .ok();
    }
    !editors.is_empty()
}

/// What reminds of an event the user made no choice for.
fn describe_default_reminder(
    backend: &dyn MailUiBackend,
    event: Option<&CalendarEventCardVm>,
    preferences: &Preferences,
) -> String {
    let alarms = event.map(|event| {
        backend
            .list_occurrence_alarms(event.start_utc, event.end_utc)
            .into_iter()
            .find(|other| other.event.event_id == event.event_id)
            .map(|occurrence| occurrence.alarms)
            .unwrap_or_default()
    });
    match alarms.as_deref() {
        Some([AlarmTrigger::FromStart(offset)]) if *offset <= Duration::zero() => {
            describe_lead(-offset.num_minutes())
        }
        Some([_, ..]) => "set in the calendar".to_string(),
        Some([]) | None => match preferences.default_reminder_mins {
            Some(minutes) => describe_lead(i64::from(minutes)),
            None => "none".to_string(),
        },
    }
}

impl EventEditorWindow {
    fn new(
        backend: Arc<dyn MailUiBackend>,
        context: EventEditorContext,
        target: EventEditorTarget,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        follow_activation(window, cx);
        let editor = cx.new(|cx| EventEditor::new(context, target, window, cx));
        let edits = cx.subscribe_in(&editor, window, Self::on_editor_event);
        editor.focus_handle(cx).focus(window, cx);
        let closing = cx.weak_entity();
        window.on_window_should_close(cx, move |window, cx| {
            closing
                .update(cx, |this, cx| this.request_close(window, cx))
                .ok();
            false
        });
        Self {
            backend,
            editor,
            scope: None,
            _edits: edits,
        }
    }

    pub fn editor(&self) -> &Entity<EventEditor> {
        &self.editor
    }

    pub fn is_asking_for_scope(&self) -> bool {
        self.scope.is_some()
    }

    fn request_close(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.scope.is_some() {
            self.leave_scope(window, cx);
            return;
        }
        self.editor
            .update(cx, |editor, cx| editor.request_close(window, cx));
    }

    fn close_from_outside(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.scope.is_none() {
            self.editor
                .update(cx, |editor, cx| editor.close_from_outside(window, cx));
        }
        if self.scope.is_some() || self.editor.read(cx).is_asking_to_discard() {
            bring_forward(window, cx);
        }
    }

    fn leave_scope(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.scope = None;
        self.editor.focus_handle(cx).focus(window, cx);
        cx.notify();
    }

    fn on_editor_event(
        &mut self,
        editor: &Entity<EventEditor>,
        event: &EventEditorEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let existing = editor.read(cx).existing().cloned();
        match (event, existing) {
            (EventEditorEvent::Dismissed, _) => close_window(window, cx),
            (
                EventEditorEvent::Save {
                    request: None,
                    reminder,
                },
                existing,
            ) => {
                if let Some(event) = existing {
                    remember_reminder(&event.ical_uid, *reminder, cx);
                }
                close_window(window, cx);
            }
            (
                EventEditorEvent::Save {
                    request: Some(request),
                    reminder,
                },
                existing,
            ) => {
                let label = if existing.is_some() {
                    "Event updated"
                } else {
                    "Event created"
                };
                let change = CalendarChange::Save {
                    event: existing.map(Box::new),
                    request: request.clone(),
                    label: label.into(),
                    reminder: Some(*reminder),
                };
                self.request_change(change, window, cx);
            }
            (EventEditorEvent::Delete, Some(event)) => {
                let change = CalendarChange::Delete {
                    event: Box::new(event),
                };
                self.request_change(change, window, cx);
            }
            (EventEditorEvent::Respond(response), Some(event)) => {
                let answered = answer_event(self.backend.as_ref(), &event, *response);
                editor.update(cx, |editor, cx| match answered {
                    Ok(status) => editor.show_answer(status, cx),
                    Err(err) => editor.show_error(calendar_error_message(err), cx),
                });
                tell_main_window(|workspace, _, cx| workspace.reload_snapshot(cx), cx);
            }
            (EventEditorEvent::Delete | EventEditorEvent::Respond(_), None) => {}
        }
    }

    /// Applies a change, after asking how much of the series it covers when the event repeats.
    fn request_change(
        &mut self,
        change: CalendarChange,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if change.scopes().is_empty() {
            self.apply(change, SeriesScope::AllEvents, window, cx);
            return;
        }
        let tz = self.backend.display_timezone();
        let picker = cx.new(|cx| ScopePicker::new(change, tz, cx));
        let choice = cx.subscribe_in(&picker, window, |this, picker, event, window, cx| {
            this.leave_scope(window, cx);
            if let ScopePickerEvent::Picked(scope) = event {
                let change = picker.read(cx).change().clone();
                this.apply(change, *scope, window, cx);
            }
        });
        picker.focus_handle(cx).focus(window, cx);
        self.scope = Some((picker, choice));
        cx.notify();
    }

    fn apply(
        &mut self,
        change: CalendarChange,
        scope: SeriesScope,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match change.apply(scope, self.backend.as_ref()) {
            Ok(applied) => {
                note_applied_change(applied, cx);
                close_window(window, cx);
            }
            Err(err) => self.editor.update(cx, |editor, cx| {
                editor.show_error(calendar_error_message(err), cx)
            }),
        }
    }
}

impl SubjectWindow for EventEditorWindow {
    fn subject(&self, cx: &App) -> Option<WindowSubject> {
        let event = self.editor.read(cx).existing()?;
        Some(WindowSubject::EventEditor(event.event_id, event.start_utc))
    }
}

impl Render for EventEditorWindow {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let colors = cx.noon().colors;
        let scope = self.scope.as_ref().map(|(picker, _)| {
            ModalOverlay::new("event-editor-scope")
                .centered(true)
                .on_dismiss(
                    cx.listener(|this, _: &ClickEvent, window, cx| this.leave_scope(window, cx)),
                )
                .child(picker.clone())
                .into_deferred()
        });
        let root = div()
            .id("event-editor-window")
            .key_context(CTX_EDITOR_WINDOW)
            .relative()
            .size_full()
            .bg(colors.bg)
            .text_color(colors.text_1)
            .text_size(px(TypeScale::SM))
            .on_action(
                cx.listener(|this, _: &CloseWindow, window, cx| this.request_close(window, cx)),
            )
            .on_action(cx.listener(|this, _: &Dismiss, window, cx| this.request_close(window, cx)))
            .on_action(cx.listener(|this, _: &ComposeNew, _, cx| {
                open_composer_window(this.backend.clone(), ComposeRequest::New, cx)
            }))
            .on_action(cx.listener(|this, _: &CreateEvent, _, cx| {
                let target = new_event_target(this.backend.as_ref(), cx);
                open_event_editor(this.backend.clone(), target, cx)
            }))
            .on_action(cx.listener(|this, _: &OpenSettings, _, cx| {
                show_settings(this.backend.clone(), SettingsTab::General, cx)
            }));
        let root = with_window_actions(root)
            .child(self.editor.clone())
            .children(scope);
        window_frame(root, window, cx)
    }
}
