use std::collections::{HashMap, HashSet};

use chrono::{DateTime, Utc};
use gpui::{
    AnyWindowHandle, App, Context, Div, EntityId, Global, Render, Stateful, Task, Window,
    WindowHandle, WindowOptions, prelude::*,
};
use pigeon_core::model::{EventId, MessageId, ThreadId};

use crate::actions::{MinimizeWindow, ToggleTheme, ZoomWindow};
use crate::composer_window::ComposerWindow;
use crate::event_editor_window::EventEditorWindow;
use crate::event_viewer::EventViewerWindow;
use crate::theme::{follow_system_appearance, toggle_appearance};
use crate::thread_viewer::ThreadViewerWindow;
use crate::visit::close_window;
use crate::windows::{bring_forward, find_window};
use crate::workspace::PigeonWorkspace;

/// Something that is open in at most one window of its kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum WindowSubject {
    Thread(ThreadId),
    Event(EventId, DateTime<Utc>),
    EventEditor(EventId, DateTime<Utc>),
    Draft(MessageId),
    Update,
}

/// The subjects whose windows are on their way, because GPUI opens a window only a moment after it
/// is asked to. Open windows are found through GPUI itself, so nothing has to be cleaned up when
/// one closes.
#[derive(Default)]
struct OpeningWindows(HashSet<WindowSubject>);

impl Global for OpeningWindows {}

/// A window that shows one subject.
pub(crate) trait SubjectWindow: Render + 'static {
    fn subject(&self, cx: &App) -> Option<WindowSubject>;
}

pub(crate) fn windows_of<T: 'static>(cx: &App) -> impl Iterator<Item = WindowHandle<T>> {
    cx.windows()
        .into_iter()
        .filter_map(|window| window.downcast::<T>())
}

fn window_showing<T: SubjectWindow>(subject: WindowSubject, cx: &App) -> Option<WindowHandle<T>> {
    windows_of::<T>(cx).find(|window| {
        window
            .read(cx)
            .is_ok_and(|view| view.subject(cx) == Some(subject))
    })
}

/// Brings the window that shows `subject` forward, or opens one with `build`. Without a subject
/// every call opens a new window. The task ends once the window is in front of the others, and has
/// nothing to return when it is still on its way from an earlier call or could not open.
pub(crate) fn show_window<T: SubjectWindow>(
    subject: Option<WindowSubject>,
    options: impl FnOnce(&App) -> WindowOptions + 'static,
    build: impl FnOnce(&mut Window, &mut Context<T>) -> T + 'static,
    cx: &mut App,
) -> Task<Option<AnyWindowHandle>> {
    // Finding and updating a window must wait until the caller's own window is released.
    cx.spawn(async move |cx| {
        if let Some(subject) = subject {
            let shown = cx.update(|cx| {
                let window = window_showing::<T>(subject, cx)?;
                window
                    .update(cx, |_, window, cx| bring_forward(window, cx))
                    .ok()?;
                Some(window.into())
            });
            if shown.is_some() {
                return shown;
            }
            if !cx.update(|cx| cx.default_global::<OpeningWindows>().0.insert(subject)) {
                return None;
            }
        }
        let opened = cx.update(|cx| {
            let options = options(cx);
            cx.open_window(options, move |window, cx| {
                follow_system_appearance(window, cx);
                window.on_window_should_close(cx, |window, cx| {
                    close_window(window, cx);
                    false
                });
                cx.new(|cx| build(window, cx))
            })
        });
        let opened = opened.await;
        if let Some(subject) = subject {
            cx.update(|cx| cx.default_global::<OpeningWindows>().0.remove(&subject));
        }
        opened
            .inspect_err(|err| tracing::error!(error = %err, "could not open a window"))
            .ok()
            .map(Into::into)
    })
}

/// Closes every composer, editor and viewer, and drops what is not saved in them.
pub(crate) fn close_secondary_windows(cx: &mut App) {
    fn close<T: 'static>(cx: &mut App) {
        for window in windows_of::<T>(cx).collect::<Vec<_>>() {
            window
                .update(cx, |_, window, _| window.remove_window())
                .ok();
        }
    }
    close::<ComposerWindow>(cx);
    close::<EventEditorWindow>(cx);
    close::<EventViewerWindow>(cx);
    close::<ThreadViewerWindow>(cx);
}

/// The saved draft behind each composer window. Views ask for it while they draw, and GPUI moves a
/// view to the window whose drawing reads it, so composer windows write it down here instead.
#[derive(Default)]
struct DraftsInWindows(HashMap<EntityId, MessageId>);

impl Global for DraftsInWindows {}

pub(crate) fn note_draft_in_window(window: EntityId, draft: Option<MessageId>, cx: &mut App) {
    let drafts = &mut cx.default_global::<DraftsInWindows>().0;
    match draft {
        Some(draft) => drafts.insert(window, draft),
        None => drafts.remove(&window),
    };
}

/// Whether a draft is open in a composer. Its conversation does not list it as well.
pub(crate) fn is_being_written(draft: MessageId, cx: &App) -> bool {
    cx.try_global::<DraftsInWindows>()
        .is_some_and(|drafts| drafts.0.values().any(|open| *open == draft))
}

/// Tells the main window about something that happened in another one. It stays where it is.
pub(crate) fn tell_main_window(
    news: impl FnOnce(&mut PigeonWorkspace, &mut Window, &mut Context<PigeonWorkspace>) + 'static,
    cx: &mut App,
) {
    cx.defer(move |cx| {
        if let Some(workspace) = find_window::<PigeonWorkspace>(cx) {
            workspace.update(cx, news).ok();
        }
    });
}

/// The commands that every secondary window has.
pub(crate) fn with_window_actions(root: Stateful<Div>) -> Stateful<Div> {
    root.on_action(|_: &MinimizeWindow, window, _| window.minimize_window())
        .on_action(|_: &ZoomWindow, window, _| window.zoom_window())
        .on_action(|_: &ToggleTheme, _, cx| toggle_appearance(cx))
}

/// The name of a window in the Window menu and in Mission Control.
#[derive(Default)]
pub(crate) struct WindowTitle(String);

impl WindowTitle {
    pub(crate) fn update(&mut self, title: &str, window: &mut Window) {
        if self.0 != title {
            self.0 = title.to_string();
            window.set_window_title(title);
        }
    }
}

/// Watches the mailbox for as long as `view` is open.
pub(crate) fn follow_mailbox<T: 'static>(
    dirty: async_channel::Receiver<pigeon_core::model::DirtyEvent>,
    window: &mut Window,
    cx: &mut Context<T>,
    refresh: impl Fn(&mut T, &mut Window, &mut Context<T>) + 'static,
) -> gpui::Task<()> {
    cx.spawn_in(window, async move |this, cx| {
        while dirty.recv().await.is_ok() {
            while dirty.try_recv().is_ok() {}
            let refreshed = this.update_in(cx, |this, window, cx| refresh(this, window, cx));
            if refreshed.is_err() {
                break;
            }
        }
    })
}

/// Runs `update` on every reader: the one of the main window and those of viewer windows.
pub(crate) fn update_readers(
    update: impl Fn(&mut PigeonWorkspace, &mut Context<PigeonWorkspace>) + 'static,
    cx: &mut App,
) {
    cx.defer(move |cx| {
        for window in windows_of::<PigeonWorkspace>(cx).collect::<Vec<_>>() {
            window
                .update(cx, |reader, _, cx| {
                    update(reader, cx);
                    cx.notify();
                })
                .ok();
        }
        for window in windows_of::<ThreadViewerWindow>(cx).collect::<Vec<_>>() {
            window
                .update(cx, |viewer, _, cx| {
                    viewer.reader().update(cx, |reader, cx| {
                        update(reader, cx);
                        cx.notify();
                    })
                })
                .ok();
        }
    });
}
