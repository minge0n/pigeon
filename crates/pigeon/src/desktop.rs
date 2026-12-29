#![allow(unsafe_code)]

use std::cell::{Cell, RefCell};
use std::ptr::NonNull;
use std::rc::Rc;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use async_channel::{Receiver, Sender};
use block2::RcBlock;
use dispatch2::{DispatchQueue, MainThreadBound};
use gpui::Window;
use objc2::rc::Retained;
use objc2::runtime::{AnyObject, Bool, Imp, Sel};
use objc2::{MainThreadMarker, sel};
use objc2_app_kit::{
    NSApplication, NSApplicationActivationOptions, NSApplicationActivationPolicy,
    NSApplicationDidBecomeActiveNotification, NSApplicationDidUnhideNotification,
    NSNormalWindowLevel, NSRunningApplication, NSView, NSWindow, NSWindowOrderingMode, NSWorkspace,
    NSWorkspaceApplicationKey, NSWorkspaceDidActivateApplicationNotification,
};
use objc2_core_foundation::{CFArray, CFDictionary, CFNumber, CFRetained, CFString, CFType};
use objc2_core_graphics::{
    CGWindowListCopyWindowInfo, CGWindowListOption, kCGNullWindowID, kCGWindowLayer,
    kCGWindowNumber, kCGWindowOwnerPID,
};
use objc2_foundation::{NSNotification, NSNotificationCenter, ns_string};
use pigeon_ui::{CameFrom, Desktop};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};

/// macOS brings Pigeon forward itself for a click on a banner, before or after it reports the click.
/// A change this recent belongs to the click.
const JUST_NOW: Duration = Duration::from_secs(1);

#[derive(Default)]
struct Seen {
    other_app: RefCell<Option<Retained<NSRunningApplication>>>,
    came_forward_at: Cell<Option<Instant>>,
    unhidden_at: Cell<Option<Instant>>,
}

fn is_just_now(at: &Cell<Option<Instant>>) -> bool {
    at.get().is_some_and(|at| at.elapsed() < JUST_NOW)
}

/// Pigeon among the other apps on this Mac. Lives as long as the app, and so do its observers.
pub struct MacOsDesktop {
    main_thread: MainThreadMarker,
    seen: Rc<Seen>,
}

impl MacOsDesktop {
    pub fn watch(main_thread: MainThreadMarker) -> Self {
        let seen = Rc::new(Seen::default());
        let workspace = NSWorkspace::sharedWorkspace();
        seen.note_other_app(workspace.frontmostApplication());

        let on_switch = RcBlock::new({
            let seen = seen.clone();
            move |notification: NonNull<NSNotification>| {
                // SAFETY: The notification center passes a notification that lives through the call.
                let info = unsafe { notification.as_ref() }.userInfo();
                // SAFETY: The key is a constant of AppKit.
                let key = unsafe { NSWorkspaceApplicationKey };
                let app = info.and_then(|info| info.objectForKey(key));
                seen.note_other_app(app.and_then(|app| app.downcast().ok()));
            }
        });
        let on_forward = RcBlock::new({
            let seen = seen.clone();
            move |_: NonNull<NSNotification>| seen.came_forward_at.set(Some(Instant::now()))
        });
        let on_unhide = RcBlock::new({
            let seen = seen.clone();
            move |_: NonNull<NSNotification>| seen.unhidden_at.set(Some(Instant::now()))
        });
        // SAFETY: The names are constants of AppKit. It posts all three on the main thread, which is
        // the only one that the blocks and what they hold are used on.
        unsafe {
            workspace
                .notificationCenter()
                .addObserverForName_object_queue_usingBlock(
                    Some(NSWorkspaceDidActivateApplicationNotification),
                    None,
                    None,
                    &on_switch,
                );
            let center = NSNotificationCenter::defaultCenter();
            center.addObserverForName_object_queue_usingBlock(
                Some(NSApplicationDidBecomeActiveNotification),
                None,
                None,
                &on_forward,
            );
            center.addObserverForName_object_queue_usingBlock(
                Some(NSApplicationDidUnhideNotification),
                None,
                None,
                &on_unhide,
            );
        }
        Self { main_thread, seen }
    }

    /// GPUI must not be in the middle of an update when AppKit calls back into its windows, so
    /// `work` waits for the main queue. GPUI opens and closes windows from there too, in order.
    fn run_after_update<T: 'static>(
        &self,
        input: T,
        work: impl FnOnce(&T, MainThreadMarker) + Send + 'static,
    ) {
        let input = MainThreadBound::new(input, self.main_thread);
        DispatchQueue::main().exec_async(move || {
            if let Some(main_thread) = MainThreadMarker::new() {
                work(input.get(main_thread), main_thread);
            }
        });
    }
}

impl Seen {
    fn note_other_app(&self, app: Option<Retained<NSRunningApplication>>) {
        let own_id = NSRunningApplication::currentApplication().processIdentifier();
        let other = app.filter(|app| {
            app.processIdentifier() != own_id
                && app.activationPolicy() == NSApplicationActivationPolicy::Regular
        });
        if other.is_some() {
            self.other_app.replace(other);
        }
    }
}

impl Desktop for MacOsDesktop {
    fn came_from(&self) -> Option<CameFrom> {
        let app = NSApplication::sharedApplication(self.main_thread);
        if app.isHidden() || is_just_now(&self.seen.unhidden_at) {
            Some(CameFrom::HiddenPigeon)
        } else if !app.isActive() || is_just_now(&self.seen.came_forward_at) {
            Some(CameFrom::OtherApp)
        } else {
            None
        }
    }

    fn keep_back(&self, main_window: &Window, came_from: CameFrom) {
        let Some(main_window) = native_window(main_window) else {
            return;
        };
        let other_app = self.seen.other_app.borrow().clone();
        self.run_after_update(
            (main_window, other_app),
            move |(main_window, other_app), _| match (came_from, other_app) {
                (CameFrom::HiddenPigeon, _) if !main_window.isMiniaturized() => {
                    main_window.orderOut(None)
                }
                (CameFrom::OtherApp, Some(other_app)) => put_behind(main_window, other_app),
                _ => {}
            },
        );
    }

    fn go_back(&self, main_window: Option<&Window>, came_from: CameFrom) {
        let main_window = main_window.and_then(native_window);
        let other_app = self.seen.other_app.borrow().clone();
        self.run_after_update(
            (main_window, other_app),
            move |(main_window, other_app), main_thread| {
                let app = NSApplication::sharedApplication(main_thread);
                match came_from {
                    CameFrom::HiddenPigeon if !app.isHidden() => {
                        hide_with_main_window(&app, main_window.as_deref())
                    }
                    CameFrom::OtherApp if app.isActive() => activate(&app, other_app.clone()),
                    _ => {}
                }
            },
        );
    }
}

fn native_window(window: &Window) -> Option<Retained<NSWindow>> {
    let handle = HasWindowHandle::window_handle(window).ok()?;
    let RawWindowHandle::AppKit(handle) = handle.as_raw() else {
        return None;
    };
    // SAFETY: GPUI keeps the NSView of a window alive for as long as the window exists, and windows
    // are only used on the main thread.
    unsafe { handle.ns_view.cast::<NSView>().as_ref() }.window()
}

/// Shows the main window again first, because only the windows that show when an app hides come back
/// with it. Behind every other window, and gone before the screen is drawn.
fn hide_with_main_window(app: &NSApplication, main_window: Option<&NSWindow>) {
    if let Some(main_window) = main_window
        && !main_window.isVisible()
        && !main_window.isMiniaturized()
    {
        main_window.orderBack(None);
    }
    app.hide(None);
}

/// Finder takes over when the other app has quit. It always runs.
fn activate(app: &NSApplication, other_app: Option<Retained<NSRunningApplication>>) {
    let running = other_app.filter(|other| !other.isTerminated());
    let finder = || {
        let id = ns_string!("com.apple.finder");
        NSRunningApplication::runningApplicationsWithBundleIdentifier(id).firstObject()
    };
    let Some(target) = running.or_else(finder) else {
        return;
    };
    app.yieldActivationToApplication(&target);
    let own = NSRunningApplication::currentApplication();
    let options = NSApplicationActivationOptions::empty();
    if !target.activateFromApplication_options(&own, options) {
        target.activateWithOptions(options);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ScreenWindow {
    number: i64,
    owner: i64,
}

/// The normal windows on the screen, the front one first.
fn windows_on_screen() -> Vec<ScreenWindow> {
    let options =
        CGWindowListOption::OptionOnScreenOnly | CGWindowListOption::ExcludeDesktopElements;
    let Some(windows) = CGWindowListCopyWindowInfo(options, kCGNullWindowID) else {
        return Vec::new();
    };
    // SAFETY: The list is documented to hold dictionaries with string keys.
    let windows =
        unsafe { CFRetained::cast_unchecked::<CFArray<CFDictionary<CFString, CFType>>>(windows) };
    // SAFETY: The keys are constants of Core Graphics.
    let (number, owner, layer) = unsafe { (kCGWindowNumber, kCGWindowOwnerPID, kCGWindowLayer) };
    let read = |window: &CFDictionary<CFString, CFType>, key| {
        window.get(key)?.downcast_ref::<CFNumber>()?.as_i64()
    };
    windows
        .iter()
        .filter(|window| read(window, layer) == Some(NSNormalWindowLevel as i64))
        .filter_map(|window| {
            Some(ScreenWindow {
                number: read(&window, number)?,
                owner: read(&window, owner)?,
            })
        })
        .collect()
}

/// The front window of `other_app`, when `window` covers it.
fn front_window_below(windows: &[ScreenWindow], window: i64, other_app: i64) -> Option<i64> {
    let place = windows.iter().position(|it| it.number == window)?;
    let other = windows.iter().position(|it| it.owner == other_app)?;
    (place < other).then(|| windows[other].number)
}

fn put_behind(main_window: &NSWindow, other_app: &NSRunningApplication) {
    let covered = front_window_below(
        &windows_on_screen(),
        main_window.windowNumber() as i64,
        other_app.processIdentifier().into(),
    );
    if let Some(covered) = covered {
        main_window.orderWindow_relativeTo(NSWindowOrderingMode::Below, covered as isize);
    }
}

static REOPEN_REQUESTS: OnceLock<Sender<()>> = OnceLock::new();

/// Takes over from GPUI, which always tells AppKit to go on. AppKit then brings a minimized window
/// back, also when the request comes from a click on a banner.
extern "C-unwind" fn should_handle_reopen(
    _: &AnyObject,
    _: Sel,
    app: &NSApplication,
    _: Bool,
) -> Bool {
    let windows = app.windows();
    let is_showing =
        |window: &NSWindow| window.isVisible() && window.level() == NSNormalWindowLevel;
    let has_window = windows.iter().any(|window| is_showing(&window))
        || app.isHidden() && !windows.iter().any(|window| window.isMiniaturized());
    if !has_window && let Some(requests) = REOPEN_REQUESTS.get() {
        let _ = requests.try_send(());
    }
    Bool::new(has_window)
}

/// Reports when macOS wants Pigeon to show a window and there is none on the screen.
pub fn reopen_requests(main_thread: MainThreadMarker) -> Receiver<()> {
    let (sender, requests) = async_channel::bounded(1);
    let delegate = NSApplication::sharedApplication(main_thread).delegate();
    let method = delegate.and_then(|delegate| {
        let delegate: &AnyObject = delegate.as_ref();
        delegate
            .class()
            .instance_method(sel!(applicationShouldHandleReopen:hasVisibleWindows:))
    });
    let Some(method) = method else {
        tracing::warn!("the app delegate does not answer requests to reopen");
        return requests;
    };
    if REOPEN_REQUESTS.set(sender).is_ok() {
        let answer: extern "C-unwind" fn(&AnyObject, Sel, &NSApplication, Bool) -> Bool =
            should_handle_reopen;
        // SAFETY: The function has the signature that AppKit declares for this method, where the
        // app is never null, and it does everything that the one it replaces did for Pigeon.
        unsafe {
            let answer = std::mem::transmute::<
                extern "C-unwind" fn(&AnyObject, Sel, &NSApplication, Bool) -> Bool,
                Imp,
            >(answer);
            method.set_implementation(answer);
        }
    }
    requests
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_main_window_moves_only_when_it_covers_the_other_app() {
        let window = |number, owner| ScreenWindow { number, owner };
        let (pigeon, safari, notes) = (1, 2, 3);
        let raised = [
            window(10, pigeon),
            window(11, pigeon),
            window(30, notes),
            window(20, safari),
            window(21, safari),
        ];
        assert_eq!(front_window_below(&raised, 11, safari), Some(20));

        let behind = [window(20, safari), window(11, pigeon), window(21, safari)];
        assert_eq!(front_window_below(&behind, 11, safari), None);
        assert_eq!(front_window_below(&raised, 99, safari), None, "minimized");
        assert_eq!(front_window_below(&raised, 11, 4), None, "no windows");
    }
}
