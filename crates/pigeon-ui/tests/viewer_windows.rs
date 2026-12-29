//! A conversation in a window of its own.

#[path = "support/windows.rs"]
mod windows;

use std::sync::Arc;

use gpui::{
    Modifiers, MouseButton, MouseDownEvent, MouseUpEvent, TestAppContext, VisualTestContext,
};
use pigeon_ui::{
    BackgroundQa, ComposerWindow, InMemoryDemoBackend, MailUiBackend, PigeonWorkspace, SettingsTab,
    ThreadListQuery, ThreadViewerWindow, WorkspaceMode,
};
use windows::{click, only_window, open_demo, open_settings, shows, windows_of};

fn double_click(cx: &mut VisualTestContext, selector: &str) {
    let selector: &'static str = Box::leak(selector.to_string().into_boxed_str());
    let position = cx.debug_bounds(selector).expect(selector).center();
    for click_count in 1..=2 {
        cx.simulate_event(MouseDownEvent {
            button: MouseButton::Left,
            position,
            modifiers: Modifiers::none(),
            click_count,
            first_mouse: false,
        });
        cx.simulate_event(MouseUpEvent {
            button: MouseButton::Left,
            position,
            modifiers: Modifiers::none(),
            click_count,
        });
    }
}

#[gpui::test]
fn each_conversation_has_at_most_one_viewer(cx: &mut TestAppContext) {
    let (workspace, cx) = open_demo(InMemoryDemoBackend::seeded(), WorkspaceMode::Mail, cx);
    let threads = workspace.read_with(cx, |it, _| it.threads().to_vec());
    double_click(cx, &format!("thread-row-{}", threads[1].id));
    let (viewer, mut window) = only_window::<ThreadViewerWindow>(cx);
    assert_eq!(viewer.read_with(cx, |it, _| it.thread_id()), threads[1].id);
    assert_eq!(
        window.window_title().as_deref(),
        Some(threads[1].subject.as_str())
    );
    for control in ["message-header", "reader-more", "thread-viewer-titlebar"] {
        assert!(shows(&mut window, control), "{control}");
    }
    assert!(!shows(&mut window, "reader-open-window"));

    cx.simulate_keystrokes("secondary-o secondary-o");
    click(cx, "reader-open-window");
    assert_eq!(windows_of::<ThreadViewerWindow>(cx).len(), 1);
    cx.simulate_keystrokes("k secondary-o");
    assert_eq!(windows_of::<ThreadViewerWindow>(cx).len(), 2);
}

#[gpui::test]
fn an_open_viewer_comes_forward_except_in_background_checks(cx: &mut TestAppContext) {
    let backend = InMemoryDemoBackend::seeded();
    let (_, cx) = open_demo(backend.clone(), WorkspaceMode::Mail, cx);
    cx.simulate_keystrokes("secondary-o");
    let viewer = windows_of::<ThreadViewerWindow>(cx)[0];
    let (_, mut settings) = open_settings(Arc::new(backend), SettingsTab::General, cx);
    let settings_window = settings.update(|window, _| {
        window.activate_window();
        window.window_handle()
    });
    let active = |cx: &mut VisualTestContext| {
        cx.run_until_parked();
        cx.update(|_, cx| cx.active_window())
    };
    assert_eq!(active(cx), Some(settings_window));
    cx.simulate_keystrokes("secondary-o");
    assert_eq!(active(cx), Some(viewer.into()));

    cx.update(|_, cx| cx.set_global(BackgroundQa));
    settings.update(|window, _| window.activate_window());
    cx.simulate_keystrokes("secondary-o");
    assert_eq!(active(cx), Some(settings_window));
}

#[gpui::test]
fn a_viewer_files_and_answers_its_conversation(cx: &mut TestAppContext) {
    let backend = InMemoryDemoBackend::seeded();
    let (workspace, cx) = open_demo(backend.clone(), WorkspaceMode::Mail, cx);
    cx.simulate_keystrokes("j secondary-o");
    let (viewer, mut window) = only_window::<ThreadViewerWindow>(cx);
    let thread_id = viewer.read_with(cx, |it, _| it.thread_id());
    let summary = || backend.thread_summary(thread_id).expect("it exists");
    let was_starred = summary().is_starred;
    window.simulate_keystrokes("s");
    assert_eq!(summary().is_starred, !was_starred);

    window.simulate_keystrokes("e");
    assert!(summary().is_done_archived);
    assert_eq!(
        windows_of::<ThreadViewerWindow>(cx).len(),
        1,
        "it stays open"
    );
    window.simulate_keystrokes("e");
    assert!(!summary().is_done_archived, "Done turned into Reopen");

    for key in ["r", "a", "f"] {
        window.simulate_keystrokes(key);
    }
    assert_eq!(windows_of::<ComposerWindow>(cx).len(), 3);

    let listed = |cx: &mut VisualTestContext| {
        workspace.read_with(cx, |it, _| it.threads().iter().any(|it| it.id == thread_id))
    };
    assert!(listed(cx));
    window.simulate_keystrokes("secondary-backspace");
    assert!(windows_of::<ThreadViewerWindow>(cx).is_empty());
    assert!(!listed(cx));
    cx.simulate_keystrokes("secondary-z");
    assert!(listed(cx), "the main window can take it back");
}

#[gpui::test]
fn a_viewer_answers_an_invitation(cx: &mut TestAppContext) {
    let backend = InMemoryDemoBackend::seeded();
    let (workspace, cx) = open_demo(backend.clone(), WorkspaceMode::Mail, cx);
    let threads = backend.list_threads(&ThreadListQuery::default());
    let invite = threads.iter().find(|it| it.has_calendar_invite);
    let invite = invite.expect("the demo has an invitation").id;
    click(cx, &format!("thread-row-{invite}"));
    cx.simulate_keystrokes("secondary-o");
    let (_, mut window) = only_window::<ThreadViewerWindow>(cx);
    click(&mut window, "invite-tentative");
    let answer = workspace.read_with(cx, |it: &PigeonWorkspace, _| {
        let detail = it.selected_detail().expect("open in the main window too");
        let invite = detail.correlated_invite.as_ref().expect("an invitation");
        invite.self_rsvp
    });
    assert_eq!(answer, Some(pigeon_core::model::RsvpStatus::Tentative));
}

#[gpui::test]
fn escape_and_command_w_close_only_the_viewer(cx: &mut TestAppContext) {
    let (_, cx) = open_demo(InMemoryDemoBackend::seeded(), WorkspaceMode::Mail, cx);
    for key in ["escape", "secondary-w"] {
        cx.simulate_keystrokes("secondary-o");
        let (_, mut window) = only_window::<ThreadViewerWindow>(cx);
        window.simulate_keystrokes(key);
        assert!(windows_of::<ThreadViewerWindow>(cx).is_empty(), "{key}");
    }
    assert_eq!(windows_of::<PigeonWorkspace>(cx).len(), 1);
}

#[cfg(target_os = "macos")]
#[gpui::test]
fn closing_a_viewer_lets_go_of_its_web_page(cx: &mut TestAppContext) {
    let (_, cx) = open_demo(InMemoryDemoBackend::seeded(), WorkspaceMode::Mail, cx);
    cx.simulate_keystrokes("secondary-o");
    let (_, mut window) = only_window::<ThreadViewerWindow>(cx);
    let page = window.update(|window, cx| {
        let slot =
            pigeon_ui::webview::WindowWebViewRegistry::slot_for_window(window.window_handle(), cx);
        slot.expect("the mail is on a page").downgrade()
    });
    window.simulate_keystrokes("secondary-w");
    cx.run_until_parked();
    assert!(page.upgrade().is_none());
}
