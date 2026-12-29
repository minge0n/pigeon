//! What Windows and Linux do differently. The conventions of the keyboard and the windows follow the
//! system that GPUI reports, so these tests cover all three systems on any of them.

mod support;

use std::cell::Cell;
use std::rc::Rc;
use std::sync::Arc;

use gpui::{
    Decorations, OperatingSystem, PlatformInfo, PlatformTarget, TestAppContext, Tiling,
    VisualTestContext, WindowHandle,
};
use pigeon_ui::actions::{HideOtherApps, ShowAllApps};
use pigeon_ui::lifecycle::guard_quit;
use pigeon_ui::{
    ComposerWindow, InMemoryDemoBackend, LaunchOptions, MailUiBackend, PigeonWorkspace,
    open_launch_window, open_main_window,
};
use support::{click, composer, front, shows, windows_of};

/// Pigeon as it runs on `os`, and how often it quit.
fn start(os: OperatingSystem, cx: &mut TestAppContext) -> (WindowHandle<PigeonWorkspace>, Exits) {
    cx.set_platform_info(PlatformInfo {
        os,
        target: PlatformTarget::Native,
    });
    let backend = Arc::new(InMemoryDemoBackend::seeded());
    let exits = Exits::default();
    let counted = exits.0.clone();
    cx.update(|cx| {
        pigeon_ui::register_ui(cx).expect("register UI");
        let exit = Rc::new(move |_: &mut gpui::App| counted.set(counted.get() + 1));
        guard_quit(backend.clone(), exit, cx);
        open_launch_window(backend, LaunchOptions::default(), cx).detach();
    });
    let main = windows_of::<PigeonWorkspace>(cx).pop();
    (main.expect("the main window is open"), exits)
}

#[derive(Default)]
struct Exits(Rc<Cell<usize>>);

impl Exits {
    /// Waits as long as a window that takes over may need.
    fn count(&self, cx: &mut TestAppContext) -> usize {
        cx.executor()
            .advance_clock(std::time::Duration::from_secs(1));
        cx.run_until_parked();
        self.0.get()
    }
}

fn main_window(window: WindowHandle<PigeonWorkspace>, cx: &TestAppContext) -> VisualTestContext {
    VisualTestContext::from_window(window.into(), cx)
}

fn ctrl_edits_text(os: OperatingSystem, cx: &mut TestAppContext) {
    let (main, _) = start(os, cx);
    main_window(main, cx).simulate_keystrokes("ctrl-n");
    let mut message = front(cx);
    message.simulate_keystrokes("tab tab");
    for (keys, expected) in [
        ("ctrl-a", "!"),
        ("ctrl-left", "one !two"),
        ("ctrl-left ctrl-left ctrl-right", "one! two"),
        ("ctrl-shift-left", "one !"),
        ("ctrl-backspace", "one !"),
        ("ctrl-home ctrl-delete", "! two"),
        ("ctrl-shift-home", "!"),
        ("ctrl-backspace ctrl-z", "one two!"),
        ("ctrl-backspace ctrl-z ctrl-y", "one !"),
        (
            "ctrl-shift-left ctrl-c ctrl-insert end shift-insert",
            "one twotwo!",
        ),
    ] {
        message.simulate_keystrokes("ctrl-a");
        message.simulate_input("one two");
        message.simulate_keystrokes(keys);
        message.simulate_input("!");
        let composer = composer(cx).expect("the message is open");
        let body = composer.read_with(cx, |it, cx| it.body_text(cx));
        assert_eq!(body, expected, "{keys} on {os:?}");
    }

    message.simulate_keystrokes("ctrl-a ctrl-b");
    let composer = composer(cx).expect("the message is open");
    let body = composer.read_with(cx, |it, cx| it.body_text(cx));
    assert_eq!(body, "**one twotwo!**", "ctrl-b does not move the caret");
}

#[gpui::test]
fn ctrl_edits_text_on_windows_and_linux(windows: &mut TestAppContext, linux: &mut TestAppContext) {
    ctrl_edits_text(OperatingSystem::Windows, windows);
    ctrl_edits_text(OperatingSystem::Linux, linux);
}

#[gpui::test]
fn only_macos_hides_other_apps(mac: &mut TestAppContext, windows: &mut TestAppContext) {
    for (os, is_offered, cx) in [
        (OperatingSystem::Mac, true, mac),
        // GPUI panics when it is asked to on Windows.
        (OperatingSystem::Windows, false, windows),
    ] {
        start(os, cx);
        cx.update(|cx| {
            assert_eq!(cx.is_action_available(&HideOtherApps), is_offered, "{os:?}");
            assert_eq!(cx.is_action_available(&ShowAllApps), is_offered, "{os:?}");
        });
    }
}

#[gpui::test]
fn the_last_window_ends_the_app_on_linux(cx: &mut TestAppContext) {
    let (main, exits) = start(OperatingSystem::Linux, cx);
    let mut main = main_window(main, cx);
    main.simulate_keystrokes("ctrl-n");
    assert!(main.simulate_close(), "the close button works");
    main.simulate_keystrokes("ctrl-w");
    assert!(windows_of::<PigeonWorkspace>(cx).is_empty());
    assert_eq!(exits.count(cx), 0, "a message is still open");
    front(cx).simulate_keystrokes("ctrl-w");
    assert!(windows_of::<ComposerWindow>(cx).is_empty());
    assert_eq!(exits.count(cx), 1);
}

#[gpui::test]
fn a_window_that_replaces_the_last_one_keeps_the_app_open(cx: &mut TestAppContext) {
    let (main, exits) = start(OperatingSystem::Windows, cx);
    main.update(cx, |_, window, cx| {
        let backend: Arc<dyn MailUiBackend> = Arc::new(InMemoryDemoBackend::seeded());
        open_main_window(backend, LaunchOptions::default(), cx).detach();
        window.remove_window();
    })
    .expect("the main window is open");
    assert_eq!(windows_of::<PigeonWorkspace>(cx).len(), 1);
    assert_eq!(exits.count(cx), 0);
}

#[gpui::test]
fn pigeon_draws_a_title_bar_only_where_the_system_draws_none(cx: &mut TestAppContext) {
    let (window, _) = start(OperatingSystem::Linux, cx);
    let mut main = main_window(window, cx);
    assert!(!shows(&mut main, "window-title-bar"));
    let sidebar = main.debug_bounds("sidebar-footer").expect("a sidebar");

    cx.simulate_window_decorations_change(
        window.into(),
        Decorations::Client {
            tiling: Tiling::default(),
        },
    );
    main.update(|window, _| window.refresh());
    let bar = main.debug_bounds("window-title-bar").expect("a title bar");
    let toolbar = main.debug_bounds("sidebar-toolbar").expect("a toolbar");
    assert_eq!(bar.bottom(), toolbar.top(), "the content starts below it");
    assert_eq!(
        main.debug_bounds("sidebar-footer")
            .expect("a sidebar")
            .bottom(),
        sidebar.bottom(),
        "and still ends with the window"
    );

    click(&mut main, "window-close");
    assert!(windows_of::<PigeonWorkspace>(cx).is_empty());
}
