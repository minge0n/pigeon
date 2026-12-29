use std::sync::Arc;

use gpui::{
    AnyWindowHandle, App, ClickEvent, Context, Entity, FocusHandle, Focusable, Pixels, Render,
    Size, Subscription, Task, Window, div, prelude::*, px, size,
};
use noon::{Button, ButtonSize, IconName, ModalOverlay, NoonAppExt, TypeScale};

use crate::actions::{
    CTX_VIEWER, CloseWindow, ComposeNew, ConfirmItem, CreateEvent, Dismiss, MoveToTrash,
    OpenSettings,
};
use crate::bridge::{CalendarEventCardVm, MailUiBackend};
use crate::calendar_change::note_applied_change;
use crate::calendar_editor::EventEditorTarget;
use crate::calendar_series::calendar_error_message;
use crate::chrome::window_titlebar;
use crate::composer::ComposeRequest;
use crate::composer_window::open_composer_window;
pub(crate) use crate::event_details::find_occurrence;
use crate::event_details::{EventDetails, EventDetailsEvent};
use crate::event_editor_window::{new_event_target, open_event_editor};
use crate::event_scope::{CalendarChange, ScopePicker, ScopePickerEvent, SeriesScope};
use crate::invite_card::rsvp_confirmation;
use crate::lifecycle::follow_activation;
use crate::secondary_windows::{
    SubjectWindow, WindowSubject, WindowTitle, follow_mailbox, show_window, tell_main_window,
    with_window_actions,
};
use crate::settings::SettingsTab;
use crate::visit::close_window;
use crate::window_frame::window_frame;
use crate::windows::{secondary_window_options, show_settings};
use noon::ToastTone;

const WINDOW_SIZE: Size<Pixels> = size(px(480.0), px(520.0));
const WINDOW_MIN_SIZE: Size<Pixels> = size(px(400.0), px(400.0));
const GUTTER: f32 = 20.0;

/// One event in a window of its own.
pub struct EventViewerWindow {
    backend: Arc<dyn MailUiBackend>,
    root_focus: FocusHandle,
    title: WindowTitle,
    details: Entity<EventDetails>,
    scope: Option<(Entity<ScopePicker>, Subscription)>,
    error: Option<String>,
    _answers: Subscription,
    _mailbox: Task<()>,
}

/// Opens the viewer of an occurrence, or brings the one that shows it forward.
pub(crate) fn open_event_viewer(
    backend: Arc<dyn MailUiBackend>,
    event: CalendarEventCardVm,
    cx: &mut App,
) -> Task<Option<AnyWindowHandle>> {
    let subject = WindowSubject::Event(event.event_id, event.start_utc);
    let title = event.summary.clone();
    show_window(
        Some(subject),
        move |cx| secondary_window_options(title, WINDOW_SIZE, WINDOW_MIN_SIZE, cx),
        move |window, cx| EventViewerWindow::new(backend, event, window, cx),
        cx,
    )
}

impl EventViewerWindow {
    fn new(
        backend: Arc<dyn MailUiBackend>,
        event: CalendarEventCardVm,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        follow_activation(window, cx);
        let mut title = WindowTitle::default();
        title.update(&event.summary, window);
        let mailbox = follow_mailbox(backend.subscribe_dirty(), window, cx, Self::refresh);
        let details = cx.new(|_| EventDetails::new(backend.clone(), event));
        let answers = cx.subscribe(&details, |_, _, event, cx| {
            let EventDetailsEvent::Answered(answer) = *event;
            tell_main_window(
                move |workspace, _, cx| {
                    workspace.push_toast(rsvp_confirmation(answer), ToastTone::Success, false, cx);
                    workspace.reload_snapshot(cx);
                },
                cx,
            );
        });
        let root_focus = cx.focus_handle();
        root_focus.focus(window, cx);
        Self {
            backend,
            root_focus,
            title,
            details,
            scope: None,
            error: None,
            _answers: answers,
            _mailbox: mailbox,
        }
    }

    pub fn details(&self) -> &Entity<EventDetails> {
        &self.details
    }

    pub fn is_asking_for_scope(&self) -> bool {
        self.scope.is_some()
    }

    fn event(&self, cx: &App) -> CalendarEventCardVm {
        self.details.read(cx).event().clone()
    }

    fn refresh(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.details.update(cx, |details, cx| details.refresh(cx));
        let summary = self.event(cx).summary;
        self.title.update(&summary, window);
        cx.notify();
    }

    fn edit(&mut self, cx: &mut Context<Self>) {
        let target = EventEditorTarget::Edit(Box::new(self.event(cx)));
        open_event_editor(self.backend.clone(), target, cx);
    }

    fn delete(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let change = CalendarChange::Delete {
            event: Box::new(self.event(cx)),
        };
        if change.scopes().is_empty() {
            self.apply(change, SeriesScope::AllEvents, window, cx);
            return;
        }
        let tz = self.backend.display_timezone();
        let picker = cx.new(|cx| ScopePicker::new(change, tz, cx));
        let choice = cx.subscribe_in(&picker, window, |this, picker, event, window, cx| {
            this.scope = None;
            this.root_focus.focus(window, cx);
            if let ScopePickerEvent::Picked(scope) = event {
                let change = picker.read(cx).change().clone();
                this.apply(change, *scope, window, cx);
            }
            cx.notify();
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
            Err(err) => {
                self.error = Some(calendar_error_message(err));
                cx.notify();
            }
        }
    }

    fn dismiss(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.scope.take().is_some() {
            self.root_focus.focus(window, cx);
            cx.notify();
        } else {
            close_window(window, cx);
        }
    }

    fn render_footer(&self, cx: &mut Context<Self>) -> gpui::Div {
        let colors = cx.noon().colors;
        let details = self.details.read(cx);
        let is_editable = details.event().is_writable && !details.is_gone();
        div()
            .flex_shrink_0()
            .flex()
            .items_center()
            .gap(px(8.0))
            .px(px(GUTTER))
            .py(px(12.0))
            .border_t_1()
            .border_color(colors.border)
            .when(is_editable, |el| {
                el.child(
                    div()
                        .debug_selector(|| "event-viewer-delete".to_string())
                        .child(
                            Button::danger_ghost("event-viewer-delete", "Delete")
                                .size(ButtonSize::Sm)
                                .leading_icon(IconName::Trash)
                                .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                                    this.delete(window, cx)
                                })),
                        ),
                )
            })
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .text_size(px(TypeScale::XS))
                    .text_color(if self.error.is_some() {
                        colors.danger.text
                    } else {
                        colors.text_3
                    })
                    .children(match (&self.error, details.event().is_writable) {
                        (Some(error), _) => Some(error.clone()),
                        (None, false) => Some("Read-only calendar".to_string()),
                        (None, true) => None,
                    }),
            )
            .when(is_editable, |el| {
                el.child(
                    div()
                        .debug_selector(|| "event-viewer-edit".to_string())
                        .child(
                            Button::outline("event-viewer-edit", "Edit")
                                .size(ButtonSize::Sm)
                                .leading_icon(IconName::SquarePen)
                                .kbd("↵")
                                .on_click(cx.listener(|this, _: &ClickEvent, _, cx| this.edit(cx))),
                        ),
                )
            })
    }
}

impl SubjectWindow for EventViewerWindow {
    fn subject(&self, cx: &App) -> Option<WindowSubject> {
        let event = self.details.read(cx).event();
        Some(WindowSubject::Event(event.event_id, event.start_utc))
    }
}

impl Focusable for EventViewerWindow {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.root_focus.clone()
    }
}

impl Render for EventViewerWindow {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let colors = cx.noon().colors;
        let footer = self.render_footer(cx);
        let summary = self.event(cx).summary;
        let scope = self.scope.as_ref().map(|(picker, _)| {
            ModalOverlay::new("event-viewer-scope")
                .centered(true)
                .on_dismiss(
                    cx.listener(|this, _: &ClickEvent, window, cx| this.dismiss(window, cx)),
                )
                .child(picker.clone())
                .into_deferred()
        });
        let root = div()
            .id("event-viewer")
            .debug_selector(|| "event-viewer".to_string())
            .key_context(CTX_VIEWER)
            .track_focus(&self.root_focus)
            .relative()
            .size_full()
            .flex()
            .flex_col()
            .bg(colors.bg)
            .text_color(colors.text_1)
            .text_size(px(TypeScale::SM))
            .on_action(cx.listener(|_, _: &CloseWindow, window, cx| close_window(window, cx)))
            .on_action(cx.listener(|this, _: &Dismiss, window, cx| this.dismiss(window, cx)))
            .on_action(cx.listener(|this, _: &ConfirmItem, _, cx| {
                if this.event(cx).is_writable {
                    this.edit(cx);
                }
            }))
            .on_action(cx.listener(|this, _: &MoveToTrash, window, cx| {
                if this.event(cx).is_writable {
                    this.delete(window, cx);
                }
            }))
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
            .child(window_titlebar(
                "event-viewer-titlebar",
                summary,
                window,
                cx,
            ))
            .child(
                div()
                    .id("event-viewer-body")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .px(px(GUTTER))
                    .pt(px(18.0))
                    .pb(px(24.0))
                    .child(self.details.clone()),
            )
            .child(footer)
            .children(scope);
        window_frame(root, window, cx)
    }
}
