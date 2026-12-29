use std::collections::HashSet;
use std::rc::Rc;
use std::time::{Duration, Instant};

use gpui::{AnyWindowHandle, App, Global, Window, WindowId};

use crate::preferences::Preferences;
use crate::windows::{find_window, show_main_window};
use crate::workspace::PigeonWorkspace;

/// How long the last window of a visit waits for the other app to come forward.
const LEAVE_TIMEOUT: Duration = Duration::from_millis(500);
/// A click on a banner reaches Pigeon as a click and as a request to reopen, in either order. This
/// is how far apart they may be.
const REOPEN_GRACE: Duration = Duration::from_millis(300);

/// Where someone was when they clicked a notification.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CameFrom {
    /// Another app was in front of the windows of Pigeon.
    OtherApp,
    /// Another app was in front and Pigeon was hidden, as it is after its main window closes.
    HiddenPigeon,
}

/// The windows of other apps, and the place of Pigeon among them.
pub trait Desktop: 'static {
    /// `None` when Pigeon was in front already.
    fn came_from(&self) -> Option<CameFrom>;

    /// Puts the main window back where it was, in case macOS brought it along with Pigeon.
    fn keep_back(&self, main_window: &Window, came_from: CameFrom);

    /// Brings the app from before the visit to the front. Pigeon hides again if it was hidden.
    fn go_back(&self, main_window: Option<&Window>, came_from: CameFrom);
}

/// What someone does in Pigeon after a notification brought them there from another app. AppKit
/// brings the next window of an app forward when one closes. At the end of a visit that would be
/// the main window, so the other app has to be in front by then.
struct Visit {
    came_from: CameFrom,
    windows: HashSet<WindowId>,
    /// Those that were used since Pigeon last came forward. Only they are in front of the other app.
    in_use: HashSet<WindowId>,
}

pub struct DesktopHost {
    desktop: Rc<dyn Desktop>,
    clicked_at: Option<Instant>,
    visit: Option<Visit>,
    /// Closes as soon as another app is in front.
    leaving: Option<WindowId>,
}

impl Global for DesktopHost {}

impl DesktopHost {
    pub fn configure(desktop: Rc<dyn Desktop>, cx: &mut App) {
        cx.set_global(Self {
            desktop,
            clicked_at: None,
            visit: None,
            leaving: None,
        });
    }
}

fn host(cx: &mut App) -> Option<&mut DesktopHost> {
    cx.has_global::<DesktopHost>()
        .then(|| cx.global_mut::<DesktopHost>())
}

/// The visit that is going on, without the windows that closed.
fn current_visit(cx: &mut App) -> Option<&mut Visit> {
    let open: HashSet<_> = cx
        .windows()
        .iter()
        .map(AnyWindowHandle::window_id)
        .collect();
    let host = host(cx)?;
    if let Some(visit) = &mut host.visit {
        visit.windows.retain(|window| open.contains(window));
        visit.in_use.retain(|window| open.contains(window));
    }
    host.visit.take_if(|visit| visit.windows.is_empty());
    host.visit.as_mut()
}

fn keep_main_window_back(came_from: CameFrom, cx: &mut App) {
    let Some(desktop) = host(cx).map(|host| host.desktop.clone()) else {
        return;
    };
    if let Some(main_window) = find_window::<PigeonWorkspace>(cx) {
        main_window
            .update(cx, |_, window, _| desktop.keep_back(window, came_from))
            .ok();
    }
}

fn go_back(came_from: CameFrom, cx: &mut App) {
    let Some(desktop) = host(cx).map(|host| host.desktop.clone()) else {
        return;
    };
    let told = find_window::<PigeonWorkspace>(cx).is_some_and(|main_window| {
        main_window
            .update(cx, |_, window, _| desktop.go_back(Some(window), came_from))
            .is_ok()
    });
    if !told {
        desktop.go_back(None, came_from);
    }
}

/// Someone clicked a notification that opens a viewer. Has to run before the viewer opens, because
/// a new window brings every window of a hidden app back.
pub(crate) fn arrive(cx: &mut App) -> Option<CameFrom> {
    let now = cx.background_executor().now();
    let host = host(cx)?;
    host.clicked_at = Some(now);
    let came_from = host.desktop.came_from()?;
    keep_main_window_back(came_from, cx);
    Some(came_from)
}

/// The viewer of a clicked notification is open. A visit that is still going on continues.
pub(crate) fn begin_visit(came_from: Option<CameFrom>, viewer: AnyWindowHandle, cx: &mut App) {
    let ongoing = current_visit(cx).map(|visit| visit.came_from);
    let Some(from) = came_from.or(ongoing) else {
        return;
    };
    if came_from.is_some() {
        keep_main_window_back(from, cx);
    }
    let Some(host) = host(cx) else {
        return;
    };
    let visit = host.visit.get_or_insert_with(|| Visit {
        came_from: from,
        windows: HashSet::new(),
        in_use: HashSet::new(),
    });
    if from == CameFrom::HiddenPigeon {
        visit.came_from = from;
    }
    visit.windows.insert(viewer.window_id());
    visit.in_use.insert(viewer.window_id());
}

/// Someone wants to see the main window, so there is nothing to go back to.
pub(crate) fn end_visit(cx: &mut App) {
    if let Some(host) = host(cx) {
        host.visit = None;
    }
}

pub(crate) fn on_activation_change(window: &mut Window, cx: &mut App) {
    let handle = window.window_handle();
    let id = handle.window_id();
    if !window.is_window_active() {
        let is_leaving =
            host(cx).is_some_and(|host| host.leaving.take_if(|it| *it == id).is_some());
        if is_leaving {
            window.remove_window();
        }
        cx.defer(|cx| {
            if cx.active_window().is_none()
                && let Some(visit) = current_visit(cx)
            {
                visit.in_use.clear();
            }
        });
    } else if handle.downcast::<PigeonWorkspace>().is_some() {
        end_visit(cx);
    } else if let Some(visit) = current_visit(cx) {
        visit.windows.insert(id);
        visit.in_use.insert(id);
    }
}

/// Closes a window that is not the main one. The last one in use during a visit first lets the
/// other app come forward.
pub(crate) fn close_window(window: &mut Window, cx: &mut App) {
    let id = window.window_handle().window_id();
    if host(cx).is_some_and(|host| host.leaving == Some(id)) {
        return;
    }
    let Some(visit) = current_visit(cx) else {
        window.remove_window();
        return;
    };
    let was_visited = visit.windows.remove(&id);
    visit.in_use.remove(&id);
    if !was_visited || !visit.in_use.is_empty() {
        window.remove_window();
        return;
    }

    let came_from = if visit.windows.is_empty() {
        visit.came_from
    } else {
        CameFrom::OtherApp
    };
    go_back(came_from, cx);
    if !window.is_window_active() {
        window.remove_window();
        return;
    }
    if let Some(host) = host(cx) {
        host.leaving = Some(id);
    }
    window
        .spawn(cx, async move |cx| {
            cx.background_executor().timer(LEAVE_TIMEOUT).await;
            cx.update(|window, _| window.remove_window()).ok();
        })
        .detach();
}

/// macOS asks for a window, because someone clicked Pigeon in the Dock while it shows none. It asks
/// the same after a click on a banner, which opens a window of its own.
pub fn reopen_main_window(cx: &mut App) {
    let style = Preferences::global(cx).notification_style;
    if !style.uses_notification_center() {
        show_main_window(cx);
        return;
    }
    cx.spawn(async move |cx| {
        cx.background_executor().timer(REOPEN_GRACE).await;
        cx.update(|cx| {
            let now = cx.background_executor().now();
            let clicked_at = host(cx).and_then(|host| host.clicked_at);
            let is_for_banner = clicked_at.is_some_and(|at| now - at <= 2 * REOPEN_GRACE);
            if !is_for_banner {
                show_main_window(cx);
            }
        });
    })
    .detach();
}
