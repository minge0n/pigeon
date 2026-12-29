use std::sync::Arc;

use gpui::{
    App, Context, Entity, Focusable, Pixels, Render, Size, Subscription, Window, WindowHandle, div,
    prelude::*, px, size,
};
use noon::{NoonAppExt, TypeScale};
use pigeon_core::model::{MessageId, ThreadId, ThreadSummary};

use crate::actions::{
    CTX_COMPOSER_WINDOW, CloseWindow, ComposeNew, CreateEvent, Dismiss, OpenSettings,
};
use crate::bridge::{BackendError, MailUiBackend};
use crate::composer::{ComposeRequest, Composer, ComposerEvent, ComposerStart, UnsavedEdits};
use crate::event_editor_window::{new_event_target, open_event_editor};
use crate::lifecycle::follow_activation;
use crate::secondary_windows::{
    SubjectWindow, WindowSubject, WindowTitle, note_draft_in_window, show_window, tell_main_window,
    windows_of, with_window_actions,
};
use crate::settings::SettingsTab;
use crate::visit::close_window;
use crate::window_frame::window_frame;
use crate::windows::{secondary_window_options, show_settings};

const WINDOW_SIZE: Size<Pixels> = size(px(680.0), px(560.0));
const WINDOW_MIN_SIZE: Size<Pixels> = size(px(520.0), px(420.0));

/// One message that is being written, in a window of its own.
pub struct ComposerWindow {
    backend: Arc<dyn MailUiBackend>,
    composer: Entity<Composer>,
    title: WindowTitle,
    _subscriptions: [Subscription; 4],
}

/// Opens a composer. A saved draft that is being written already keeps its window. Does nothing
/// without an account to write from.
pub(crate) fn open_composer_window(
    backend: Arc<dyn MailUiBackend>,
    request: ComposeRequest,
    cx: &mut App,
) {
    let accounts = backend.mail_accounts();
    let Some(start) = request.prepare(&accounts, cx) else {
        return;
    };
    let subject = start.draft.draft_message_id.map(WindowSubject::Draft);
    show_window(
        subject,
        |cx| secondary_window_options("New Message", WINDOW_SIZE, WINDOW_MIN_SIZE, cx),
        move |window, cx| ComposerWindow::new(backend, accounts, start, window, cx),
        cx,
    )
    .detach();
}

impl ComposerWindow {
    fn new(
        backend: Arc<dyn MailUiBackend>,
        accounts: Vec<pigeon_core::model::Account>,
        start: ComposerStart,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        follow_activation(window, cx);
        let composer = cx.new(|cx| Composer::open(backend.clone(), accounts, start, window, cx));
        composer.focus_handle(cx).focus(window, cx);
        let subscriptions = [
            cx.subscribe_in(&composer, window, Self::on_composer_event),
            cx.observe_in(&composer, window, |this, _, window, cx| {
                this.follow_message(window, cx)
            }),
            cx.on_release({
                let window = cx.entity_id();
                move |_, cx| note_draft_in_window(window, None, cx)
            }),
            cx.on_app_quit(|this, cx| {
                if let Err(err) = this.composer.read(cx).save_draft(cx) {
                    tracing::warn!(error = %err, "failed saving an open draft on quit");
                }
                std::future::ready(())
            }),
        ];
        let closing = cx.weak_entity();
        window.on_window_should_close(cx, move |window, cx| {
            closing.update(cx, |this, cx| this.close(window, cx)).ok();
            false
        });
        let mut composer_window = Self {
            backend,
            composer,
            title: WindowTitle::default(),
            _subscriptions: subscriptions,
        };
        composer_window.follow_message(window, cx);
        composer_window
    }

    pub fn composer(&self) -> &Entity<Composer> {
        &self.composer
    }

    fn saved_draft_id(&self, cx: &App) -> Option<MessageId> {
        self.composer.read(cx).saved_draft_id()
    }

    fn follow_message(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let title = self.composer.read(cx).window_title(cx);
        self.title.update(&title, window);
        let draft = self.saved_draft_id(cx);
        note_draft_in_window(cx.entity_id(), draft, cx);
    }

    /// Keeps a message with content as a draft and drops an empty one. The window stays open when
    /// the draft cannot be saved, or while the message is on its way.
    fn close(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.composer
            .update(cx, |composer, cx| composer.close(window, cx));
    }

    fn on_composer_event(
        &mut self,
        _: &Entity<Composer>,
        event: &ComposerEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let outcome = event.clone();
        tell_main_window(
            move |workspace, _, cx| workspace.on_message_finished(outcome, cx),
            cx,
        );
        close_window(window, cx);
    }
}

/// The composers of drafts that are about to be trashed or deleted. A save after that would put the
/// draft back, so they stop saving first and close once the draft is gone.
#[must_use]
#[derive(Default)]
pub(crate) struct HeldDrafts {
    windows: Vec<(ThreadId, WindowHandle<ComposerWindow>)>,
    unsaved: Vec<(ThreadId, BackendError)>,
}

impl HeldDrafts {
    pub(crate) fn of(threads: &[ThreadSummary], edits: UnsavedEdits, cx: &mut App) -> Self {
        let windows: Vec<_> = windows_of::<ComposerWindow>(cx).collect();
        let mut drafts = Self::default();
        for handle in windows {
            let held = handle.update(cx, |this, window, cx| {
                this.composer.update(cx, |composer, cx| {
                    composer.hold_draft_of(threads, edits, window, cx)
                })
            });
            match held {
                Ok(Some((thread_id, Ok(())))) => drafts.windows.push((thread_id, handle)),
                Ok(Some((thread_id, Err(err)))) => drafts.unsaved.push((thread_id, err)),
                Ok(None) | Err(_) => {}
            }
        }
        drafts
    }

    /// Fails for a thread with edits that exist only in an open composer. It has to stay in place.
    pub(crate) fn ensure_saved(&self, thread_id: ThreadId) -> Result<(), BackendError> {
        let unsaved = self.unsaved.iter().find(|(id, _)| *id == thread_id);
        unsaved.map_or(Ok(()), |(_, err)| Err(err.clone()))
    }

    pub(crate) fn close_those_of(self, gone: &[ThreadSummary], cx: &mut App) {
        for (thread_id, handle) in self.windows {
            let is_gone = gone.iter().any(|thread| thread.id == thread_id);
            let updated = handle.update(cx, |this, window, cx| {
                if is_gone {
                    close_window(window, cx);
                } else {
                    this.composer.update(cx, Composer::release_draft);
                }
            });
            if let Err(err) = updated {
                tracing::warn!(error = %err, "a composer closed before its draft was gone");
            }
        }
    }
}

impl SubjectWindow for ComposerWindow {
    fn subject(&self, cx: &App) -> Option<WindowSubject> {
        self.saved_draft_id(cx).map(WindowSubject::Draft)
    }
}

impl Render for ComposerWindow {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let colors = cx.noon().colors;
        let root = div()
            .id("composer-window")
            .key_context(CTX_COMPOSER_WINDOW)
            .size_full()
            .bg(colors.bg)
            .text_color(colors.text_1)
            .text_size(px(TypeScale::SM))
            .on_action(cx.listener(|this, _: &CloseWindow, window, cx| this.close(window, cx)))
            .on_action(cx.listener(|this, _: &Dismiss, window, cx| this.close(window, cx)))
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
        let root = with_window_actions(root).child(self.composer.clone());
        window_frame(root, window, cx)
    }
}
