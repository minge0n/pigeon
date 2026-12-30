use std::sync::Arc;

use gpui::{
    AnyWindowHandle, App, Context, Entity, Focusable, Pixels, Render, Size, Subscription, Task,
    Window, div, prelude::*, px, size,
};
use noon::{NoonAppExt, ToastTone, TypeScale};
use pigeon_core::model::{ThreadId, ThreadSummary};

use crate::actions::{
    CTX_ROOT, CloseWindow, ComposeNew, CreateEvent, Dismiss, OpenSettings, SyncNow, UndoLastAction,
};
use crate::bridge::MailUiBackend;
use crate::chrome::window_titlebar;
use crate::composer::ComposeRequest;
use crate::event_editor_window::{new_event_target, open_event_editor};
use crate::secondary_windows::{
    SubjectWindow, WindowSubject, WindowTitle, show_window, tell_main_window, with_window_actions,
};
use crate::settings::SettingsTab;
use crate::visit::close_window;
use crate::windows::{secondary_window_options, show_settings};
use crate::workspace::PigeonWorkspace;

const WINDOW_SIZE: Size<Pixels> = size(px(780.0), px(680.0));
const WINDOW_MIN_SIZE: Size<Pixels> = size(px(560.0), px(440.0));

/// One conversation in a window of its own.
pub struct ThreadViewerWindow {
    thread_id: ThreadId,
    reader: Entity<PigeonWorkspace>,
    title: WindowTitle,
    _reader_changes: Subscription,
}

/// Opens the viewer of a conversation, or brings the one that shows it forward.
pub(crate) fn open_thread_viewer(
    backend: Arc<dyn MailUiBackend>,
    thread_id: ThreadId,
    cx: &mut App,
) -> Task<Option<AnyWindowHandle>> {
    show_window(
        Some(WindowSubject::Thread(thread_id)),
        |cx| secondary_window_options("Conversation", WINDOW_SIZE, WINDOW_MIN_SIZE, cx),
        move |window, cx| ThreadViewerWindow::new(backend, thread_id, window, cx),
        cx,
    )
}

impl ThreadViewerWindow {
    fn new(
        backend: Arc<dyn MailUiBackend>,
        thread_id: ThreadId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let reader = cx.new(|cx| PigeonWorkspace::new_viewer(backend, thread_id, window, cx));
        reader.update(cx, |reader, cx| reader.focus_primary(window, cx));
        let reader_changes = cx.observe_in(&reader, window, |this, reader, window, cx| {
            let title = reader.read(cx).viewed_subject();
            this.title.update(&title, window);
        });
        let subject = reader.read(cx).viewed_subject();
        let mut title = WindowTitle::default();
        title.update(&subject, window);
        Self {
            thread_id,
            reader,
            title,
            _reader_changes: reader_changes,
        }
    }

    pub fn thread_id(&self) -> ThreadId {
        self.thread_id
    }

    /// The reader, which works like the one in the main window.
    pub fn reader(&self) -> &Entity<PigeonWorkspace> {
        &self.reader
    }
}

impl SubjectWindow for ThreadViewerWindow {
    fn subject(&self, _: &App) -> Option<WindowSubject> {
        Some(WindowSubject::Thread(self.thread_id))
    }
}

impl Focusable for ThreadViewerWindow {
    fn focus_handle(&self, cx: &App) -> gpui::FocusHandle {
        self.reader.focus_handle(cx)
    }
}

impl Render for ThreadViewerWindow {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        self.reader.clone()
    }
}

impl PigeonWorkspace {
    pub(crate) fn view_thread(&mut self, thread_id: ThreadId, cx: &mut Context<Self>) {
        open_thread_viewer(self.backend.clone(), thread_id, cx).detach();
    }

    fn viewed_subject(&self) -> String {
        self.mail
            .selected_summary()
            .map(|thread| thread.subject.trim())
            .filter(|subject| !subject.is_empty())
            .unwrap_or("Conversation")
            .to_string()
    }

    /// A viewer has a list of one conversation, filed where the user finds it now.
    pub(crate) fn reload_viewed_thread(&mut self, thread_id: ThreadId, cx: &mut Context<Self>) {
        let summary = self.backend.thread_summary(thread_id);
        if let Some(summary) = &summary {
            self.mail.folder = self.folder_holding(summary);
        }
        self.mail.selected = summary.as_ref().map(|summary| summary.id);
        self.mail.threads = summary.into_iter().collect();
        self.reload_detail(cx);
    }

    /// Closes a viewer whose conversation the user just threw away. The main window takes over the
    /// chance to undo that.
    pub(crate) fn leave_viewer(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.viewed_thread.is_none() {
            return;
        }
        let leaving: Vec<ThreadSummary> =
            self.mail.selected_summary().cloned().into_iter().collect();
        if let Some(toast) = self.toasts.pop() {
            let undo = self.undo_stack.pop().filter(|_| toast.undoable);
            tell_main_window(
                move |workspace, window, cx| {
                    workspace.advance_past(&leaving, window, cx);
                    let is_undoable = undo.is_some();
                    workspace.undo_stack.extend(undo);
                    workspace.push_toast(toast.message, ToastTone::Default, is_undoable, cx);
                    workspace.reload_snapshot(cx);
                },
                cx,
            );
        }
        close_window(window, cx);
    }

    fn dismiss_in_viewer(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.overlay.is_some() {
            self.close_overlay(window, cx);
        } else if self.reader.text.clear() {
            cx.notify();
        } else {
            close_window(window, cx);
        }
    }

    pub(crate) fn render_viewer(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let colors = cx.noon().colors;
        let width = window.viewport_size().width / px(1.0);
        let titlebar = window_titlebar("thread-viewer-titlebar", self.viewed_subject(), window, cx);
        let reader = self.render_reader(width, cx);
        let overlay = self.render_overlay(window, cx);
        let toasts = self.render_toasts(cx);

        if !self.root_focus.contains_focused(window, cx) {
            cx.defer_in(window, |this, window, cx| {
                this.ensure_valid_focus(window, cx)
            });
        }

        let root = div()
            .id("thread-viewer")
            .debug_selector(|| "thread-viewer".to_string())
            .key_context(CTX_ROOT)
            .track_focus(&self.root_focus)
            .relative()
            .size_full()
            .flex()
            .flex_col()
            .bg(colors.bg)
            .text_color(colors.text_1)
            .text_size(px(TypeScale::SM))
            .child(titlebar)
            .child(
                div()
                    .id("thread-viewer-reader")
                    .key_context("MailView")
                    .track_focus(&self.mail_focus)
                    .flex_1()
                    .min_h_0()
                    .capture_any_mouse_down(cx.listener(|this, _, window, cx| {
                        this.mail_focus.focus(window, cx);
                        cx.notify();
                    }))
                    .child(reader),
            )
            .children(overlay)
            .child(toasts)
            .on_action(cx.listener(|_, _: &CloseWindow, window, cx| close_window(window, cx)))
            .on_action(
                cx.listener(|this, _: &Dismiss, window, cx| this.dismiss_in_viewer(window, cx)),
            )
            .on_action(
                cx.listener(|this, _: &UndoLastAction, window, cx| this.undo_last(window, cx)),
            )
            .on_action(cx.listener(|this, _: &SyncNow, _, cx| this.sync_now(cx)))
            .on_action(cx.listener(|this, _: &ComposeNew, _, cx| {
                this.open_composer(ComposeRequest::New, cx)
            }))
            .on_action(cx.listener(|this, _: &CreateEvent, _, cx| {
                let target = new_event_target(this.backend.as_ref(), cx);
                open_event_editor(this.backend.clone(), target, cx)
            }))
            .on_action(cx.listener(|this, _: &OpenSettings, _, cx| {
                show_settings(this.backend.clone(), SettingsTab::General, cx)
            }));
        self.register_message_actions(with_window_actions(root), window, cx)
    }
}
