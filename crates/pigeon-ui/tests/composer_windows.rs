//! Messages are written in windows of their own.

#[path = "support/windows.rs"]
mod windows;

use gpui::TestAppContext;
use pigeon_ui::{
    ComposerWindow, InMemoryDemoBackend, MailFolder, MailUiBackend, MailboxScope, PigeonWorkspace,
    ThreadListQuery, WorkspaceMode,
};
use windows::{click, composer, front, only_window, open_demo, windows_of};

fn drafts_titled(backend: &InMemoryDemoBackend, subject: &str) -> usize {
    let drafts = backend.list_threads(&ThreadListQuery {
        scope: MailboxScope::UnifiedDrafts,
        ..ThreadListQuery::default()
    });
    drafts.iter().filter(|it| it.subject == subject).count()
}

#[gpui::test]
fn several_messages_are_written_side_by_side(cx: &mut TestAppContext) {
    let backend = InMemoryDemoBackend::seeded();
    let (workspace, cx) = open_demo(backend.clone(), WorkspaceMode::Mail, cx);
    for (key, title) in [
        ("secondary-n", "New Message"),
        ("r", "Reply"),
        ("a", "Reply"),
        ("f", "Fwd"),
    ] {
        let before = windows_of::<ComposerWindow>(cx).len();
        cx.simulate_keystrokes(key);
        assert_eq!(windows_of::<ComposerWindow>(cx).len(), before + 1, "{key}");
        let mut message = front(cx);
        assert!(message.debug_bounds("composer").is_some());
        if key == "f" {
            let shown = message.window_title().unwrap_or_default();
            assert!(shown.starts_with(title), "{shown}");
        }
    }

    let mut message = front(cx);
    message.simulate_input("minji@example.com,");
    message.simulate_keystrokes("secondary-w");
    assert_eq!(windows_of::<ComposerWindow>(cx).len(), 3);
    let toasts = workspace.read_with(cx, |it, _| it.toast_messages());
    assert_eq!(
        toasts,
        ["Draft saved"],
        "the main window says what happened"
    );

    front(cx).simulate_keystrokes("secondary-w");
    assert_eq!(windows_of::<ComposerWindow>(cx).len(), 2);
    let toasts = workspace.read_with(cx, |it, _| it.toast_messages());
    assert_eq!(toasts.len(), 1, "an untouched reply leaves nothing behind");
}

#[gpui::test]
fn a_sent_message_closes_its_window_and_can_be_taken_back(cx: &mut TestAppContext) {
    let backend = InMemoryDemoBackend::seeded();
    let (workspace, cx) = open_demo(backend.clone(), WorkspaceMode::Mail, cx);
    cx.simulate_keystrokes("c");
    let mut message = front(cx);
    message.simulate_input("minji@example.com");
    message.simulate_keystrokes("tab");
    message.simulate_input("Lunch?");
    assert_eq!(message.window_title().as_deref(), Some("Lunch?"));
    message.simulate_keystrokes("secondary-enter");
    assert!(windows_of::<ComposerWindow>(cx).is_empty());
    assert!(backend.has_pending_hold_sends());
    let toasts = workspace.read_with(cx, |it, _| it.toast_messages());
    assert_eq!(toasts, ["Sending in 10s"]);

    cx.simulate_keystrokes("secondary-z");
    assert!(!backend.has_pending_hold_sends());
    let (_, mut reopened) = only_window::<ComposerWindow>(cx);
    assert_eq!(reopened.window_title().as_deref(), Some("Lunch?"));
}

#[gpui::test]
fn a_draft_opens_in_one_window_and_is_not_listed_twice(cx: &mut TestAppContext) {
    let backend = InMemoryDemoBackend::seeded();
    let (workspace, cx) = open_demo(backend.clone(), WorkspaceMode::Mail, cx);
    cx.simulate_keystrokes("c");
    let mut message = front(cx);
    message.simulate_keystrokes("tab");
    message.simulate_input("Unfinished");
    message.simulate_keystrokes("escape");
    assert_eq!(drafts_titled(&backend, "Unfinished"), 1);

    click(cx, "folder-Drafts");
    let folder = workspace.read_with(cx, |it, _| it.mail_folder());
    assert_eq!(folder, MailFolder::Drafts);
    cx.simulate_keystrokes("enter");
    let first = composer(cx).expect("the draft opens");
    cx.simulate_keystrokes("enter");
    assert_eq!(windows_of::<ComposerWindow>(cx).len(), 1);
    assert_eq!(composer(cx), Some(first), "the open window is used again");
    assert_eq!(windows_of::<PigeonWorkspace>(cx).len(), 1);
}
