//! Choices about reading and writing mail that are made once in Settings.

#[path = "support/windows.rs"]
mod windows;

use std::sync::Arc;
use std::time::Duration;

use gpui::{Entity, TestAppContext, VisualTestContext};
use pigeon_core::model::ThreadId;
use pigeon_ui::{
    AfterFiling, InMemoryDemoBackend, MailUiBackend, MarkAsRead, PigeonWorkspace, SettingsTab,
    ThreadListQuery, WorkspaceMode,
};
use windows::{click, composer, front, open_demo, open_settings, prefer, preferences, shows};

fn ids(workspace: &Entity<PigeonWorkspace>, cx: &mut VisualTestContext) -> Vec<ThreadId> {
    workspace.read_with(cx, |it, _| it.threads().iter().map(|it| it.id).collect())
}

fn selected(workspace: &Entity<PigeonWorkspace>, cx: &mut VisualTestContext) -> Option<ThreadId> {
    workspace.read_with(cx, |it, _| it.selected_thread_id())
}

#[gpui::test]
fn the_number_of_bodies_to_download_reaches_every_account(cx: &mut TestAppContext) {
    let backend = InMemoryDemoBackend::seeded();
    let (_, cx) = open_demo(backend.clone(), WorkspaceMode::Mail, cx);
    let counts = || -> Vec<u32> {
        let accounts = backend.accounts().into_iter();
        accounts
            .map(|it| it.settings.recent_full_body_count)
            .collect()
    };
    assert!(counts().len() > 1);
    assert!(counts().iter().all(|count| *count == 100));
    let (_, mut settings) = open_settings(Arc::new(backend.clone()), SettingsTab::Mail, cx);
    click(&mut settings, "recent-bodies-500");
    assert_eq!(preferences(cx).recent_full_body_count, 500);
    assert!(counts().iter().all(|count| *count == 500), "{:?}", counts());
}

#[gpui::test]
fn mail_is_marked_read_at_once_after_a_moment_or_by_hand(cx: &mut TestAppContext) {
    let backend = InMemoryDemoBackend::seeded();
    let (workspace, cx) = open_demo(backend.clone(), WorkspaceMode::Mail, cx);
    let is_unread = |thread_id: ThreadId| {
        let threads = backend.list_threads(&ThreadListQuery::default());
        let thread = threads.into_iter().find(|it| it.id == thread_id);
        thread.expect("in the inbox").unread_count > 0
    };
    for thread in ids(&workspace, cx) {
        backend
            .set_thread_unread(thread, true)
            .expect("mark unread");
    }
    cx.run_until_parked();

    cx.simulate_keystrokes("j");
    let opened = selected(&workspace, cx).expect("a conversation");
    assert!(!is_unread(opened), "at once by default");

    prefer(cx, |it| it.mark_as_read = MarkAsRead::AfterTwoSeconds);
    cx.simulate_keystrokes("j");
    let skimmed = selected(&workspace, cx).expect("a conversation");
    cx.executor().advance_clock(Duration::from_millis(1500));
    cx.run_until_parked();
    cx.simulate_keystrokes("j");
    let read = selected(&workspace, cx).expect("a conversation");
    cx.executor().advance_clock(Duration::from_millis(2100));
    cx.run_until_parked();
    assert!(is_unread(skimmed), "it was only open for a moment");
    assert!(!is_unread(read));

    prefer(cx, |it| it.mark_as_read = MarkAsRead::Manually);
    cx.simulate_keystrokes("k");
    assert_eq!(selected(&workspace, cx), Some(skimmed));
    cx.executor().advance_clock(Duration::from_secs(10));
    cx.run_until_parked();
    assert!(is_unread(skimmed));
    cx.simulate_keystrokes("u");
    assert!(!is_unread(skimmed));
}

#[gpui::test]
fn filing_a_conversation_opens_the_neighbor_the_user_wants(cx: &mut TestAppContext) {
    let (workspace, cx) = open_demo(InMemoryDemoBackend::seeded(), WorkspaceMode::Mail, cx);
    let settle = |cx: &mut VisualTestContext| {
        cx.executor().advance_clock(Duration::from_millis(700));
        cx.run_until_parked();
    };
    let all = ids(&workspace, cx);
    let file_second = |after_filing, cx: &mut VisualTestContext| {
        prefer(cx, |it| it.after_filing = after_filing);
        click(cx, &format!("thread-row-{}", all[1]));
        cx.simulate_keystrokes("e");
        settle(cx);
        assert_eq!(ids(&workspace, cx).len(), all.len() - 1);
        selected(&workspace, cx)
    };

    let next = file_second(AfterFiling::NextConversation, cx);
    assert_eq!(next, Some(all[2]));
    cx.simulate_keystrokes("secondary-z");
    let previous = file_second(AfterFiling::PreviousConversation, cx);
    assert_eq!(previous, Some(all[0]));
    cx.simulate_keystrokes("secondary-z");
    let none = file_second(AfterFiling::ReturnToList, cx);
    assert_eq!(none, None, "no conversation is open");
    cx.simulate_keystrokes("j");
    assert_eq!(
        selected(&workspace, cx),
        Some(all[2]),
        "the list goes on where it was"
    );
}

#[gpui::test]
fn new_mail_and_replies_come_from_the_chosen_account(cx: &mut TestAppContext) {
    let backend = InMemoryDemoBackend::seeded();
    let accounts = backend.mail_accounts();
    let (workspace, cx) = open_demo(backend.clone(), WorkspaceMode::Mail, cx);
    let receiver = workspace.read_with(cx, |it, _| {
        it.selected_detail().expect("open mail").summary.account_id
    });
    let other = accounts.iter().find(|account| account.id != receiver);
    let other = other.expect("the demo has two accounts").id;
    prefer(cx, |it| it.default_sender = Some(other));

    let mut writes_from = |keys: &str| {
        cx.simulate_keystrokes(keys);
        let message = composer(cx).expect("a composer opens");
        let sender = message.read_with(cx, |it, _| it.account_id());
        front(cx).simulate_keystrokes("escape");
        sender
    };
    assert_eq!(writes_from("c"), other);
    assert_eq!(
        writes_from("r"),
        receiver,
        "replies go back the way mail came"
    );

    let (_, mut settings) = open_settings(Arc::new(backend), SettingsTab::Mail, cx);
    assert!(shows(&mut settings, "default-sender"));
    click(&mut settings, "setting-reply-from-receiver");
    cx.simulate_keystrokes("r");
    let message = composer(cx).expect("a reply");
    assert_eq!(message.read_with(cx, |it, _| it.account_id()), other);
}
