//! Finds the windows that the app opened.
#![allow(
    dead_code,
    reason = "each test target compiles this module and uses its own part"
)]

use std::sync::Arc;

use gpui::{
    AnyWindowHandle, Entity, KeyUpEvent, Keystroke, Modifiers, Render, TestAppContext,
    VisualTestContext, WindowHandle, px, size,
};
use pigeon_ui::composer::Composer;
use pigeon_ui::{
    ComposerWindow, EventEditorWindow, EventViewerWindow, InMemoryDemoBackend, LaunchOptions,
    MailUiBackend, MessageView, PigeonWorkspace, Preferences, SettingsTab, SettingsWindow,
    ThreadViewerWindow, WorkspaceMode, show_settings,
};

/// The main window on the demo mailbox, big enough to show every control.
pub fn open_demo(
    backend: InMemoryDemoBackend,
    mode: WorkspaceMode,
    cx: &mut TestAppContext,
) -> (Entity<PigeonWorkspace>, &mut VisualTestContext) {
    cx.update(|cx| pigeon_ui::register_ui(cx).expect("register Pigeon UI"));
    let (workspace, cx) = cx.add_window_view(|window, cx| {
        let options = LaunchOptions {
            initial_mode: mode,
            ..LaunchOptions::default()
        };
        PigeonWorkspace::new(Arc::new(backend), options, window, cx)
    });
    cx.simulate_resize(size(px(1500.0), px(1420.0)));
    cx.run_until_parked();
    (workspace, cx)
}

/// Opens Settings on `tab`, tall enough to need no scrolling.
pub fn open_settings(
    backend: Arc<dyn MailUiBackend>,
    tab: SettingsTab,
    cx: &mut TestAppContext,
) -> (Entity<SettingsWindow>, VisualTestContext) {
    cx.update(|cx| show_settings(backend, tab, cx));
    let (settings, window) = only_window::<SettingsWindow>(cx);
    window.simulate_resize(size(px(900.0), px(1800.0)));
    window.run_until_parked();
    (settings, window)
}

pub fn shows(cx: &mut VisualTestContext, selector: &str) -> bool {
    let selector: &'static str = Box::leak(selector.to_string().into_boxed_str());
    cx.update(|window, _| window.refresh());
    cx.run_until_parked();
    cx.debug_bounds(selector).is_some()
}

/// Lets panels that slide come to rest, so that a click lands where the control stays.
pub fn settle(cx: &mut VisualTestContext) {
    cx.executor()
        .advance_clock(std::time::Duration::from_secs(1));
    cx.update(|window, _| window.refresh());
    cx.run_until_parked();
}

pub fn click(cx: &mut VisualTestContext, selector: &str) {
    let selector: &'static str = Box::leak(selector.to_string().into_boxed_str());
    cx.update(|window, _| window.refresh());
    cx.run_until_parked();
    let bounds = cx.debug_bounds(selector).expect(selector);
    cx.simulate_click(bounds.center(), Modifiers::none());
    cx.run_until_parked();
}

/// Presses a key and lets it go, which is when a focused control answers.
pub fn press(cx: &mut VisualTestContext, key: &'static str) {
    cx.simulate_keystrokes(key);
    cx.simulate_event(KeyUpEvent {
        keystroke: Keystroke::parse(key).expect("a key"),
    });
    cx.run_until_parked();
}

pub fn prefer(cx: &mut TestAppContext, change: impl Fn(&mut Preferences)) {
    cx.update(|cx| Preferences::update(cx, change));
    cx.run_until_parked();
}

/// Mail in the text styles of Pigeon, which draws it with elements that a test can find.
pub fn prefer_simplified_text(cx: &mut TestAppContext) {
    prefer(cx, |it| it.message_view = MessageView::Clean);
}

pub fn preferences(cx: &mut TestAppContext) -> Preferences {
    cx.update(|cx| Preferences::get(cx))
}

/// The open windows of one kind, the newest last.
pub fn windows_of<T: 'static>(cx: &mut TestAppContext) -> Vec<WindowHandle<T>> {
    cx.run_until_parked();
    cx.update(|cx| cx.windows())
        .into_iter()
        .filter_map(|window| window.downcast::<T>())
        .collect()
}

pub fn only_window<T: Render>(cx: &mut TestAppContext) -> (Entity<T>, VisualTestContext) {
    let windows = windows_of::<T>(cx);
    assert_eq!(windows.len(), 1, "exactly one such window is open");
    let view = windows[0].root(cx).expect("the window is open");
    (view, VisualTestContext::from_window(windows[0].into(), cx))
}

/// The window that takes the keyboard: the newest composer, editor or viewer, or else the main one.
pub fn front(cx: &mut TestAppContext) -> VisualTestContext {
    fn newest<T: 'static>(cx: &mut TestAppContext) -> Option<AnyWindowHandle> {
        windows_of::<T>(cx).pop().map(Into::into)
    }
    let window = newest::<ComposerWindow>(cx)
        .or_else(|| newest::<EventEditorWindow>(cx))
        .or_else(|| newest::<EventViewerWindow>(cx))
        .or_else(|| newest::<ThreadViewerWindow>(cx))
        .or_else(|| newest::<PigeonWorkspace>(cx))
        .expect("a window is open");
    let mut window = VisualTestContext::from_window(window, cx);
    window.update(|window, _| {
        if !window.is_window_active() {
            window.activate_window();
        }
    });
    window.run_until_parked();
    window
}

/// The message in the newest composer window.
pub fn composer(cx: &mut TestAppContext) -> Option<Entity<Composer>> {
    let window = windows_of::<ComposerWindow>(cx).pop()?;
    window
        .read_with(cx, |window, _| window.composer().clone())
        .ok()
}
