//! HTML mail where GPUI cannot place a web view into a window. Nobody chose the native reader here:
//! the preferences still ask for the design of the sender.
#![cfg(not(target_os = "macos"))]

mod support;

use std::sync::Arc;

use chrono::{Duration, Utc};
use gpui::{TestAppContext, VisualTestContext, px, size};
use pigeon_core::model::RsvpStatus;
use pigeon_ui::webview::{WindowWebViewRegistry, supports_embedded_webview};
use pigeon_ui::{
    InMemoryDemoBackend, MailUiBackend, MessageView, SettingsTab, ThreadListQuery,
    ThreadViewerWindow, WorkspaceMode,
};
use support::names::ATTACHMENT_IS_HERE;
use support::{
    Letter, Mailbox, StoredFile, click, only_window, open_demo, open_settings, open_workspace,
    preferences, shows,
};

fn has_web_view(cx: &mut VisualTestContext) -> bool {
    cx.run_until_parked();
    let slot =
        cx.update(|window, cx| WindowWebViewRegistry::slot_for_window(window.window_handle(), cx));
    slot.is_some() || shows(cx, "reader-page-header") || shows(cx, "sandboxed-webview-slot")
}

/// Three messages with HTML. The first has two files.
fn deliver_conversation(mailbox: &Mailbox) {
    let letters = [
        "<h1>Plan</h1><table><tr><td><b>Room</b></td><td>4</td></tr></table>",
        "<p>Fine with <a href=\"https://pigeon.dev\">me</a></p>",
        "<p>See you there</p>",
    ];
    let letters = letters.into_iter().zip([30, 20, 10]);
    let letters = letters.map(|(html, minutes_ago)| Letter {
        html,
        sent_at: Utc::now() - Duration::minutes(minutes_ago),
        ..Letter::default()
    });
    let thread_id = mailbox.deliver_conversation(letters.collect());
    let files = vec![
        StoredFile::downloaded("plan.pdf", b"plan"),
        StoredFile::downloaded("map.png", b"map"),
    ];
    mailbox.attach_to(thread_id, 0, files);
}

#[gpui::test]
fn an_html_conversation_opens_expands_and_finds_its_files(cx: &mut TestAppContext) {
    let mailbox = Mailbox::open();
    deliver_conversation(&mailbox);
    let backend = mailbox.backend(cx);
    let (_, cx) = open_workspace(backend, cx);
    cx.simulate_resize(size(px(1200.0), px(900.0)));
    assert!(!supports_embedded_webview());
    assert_eq!(preferences(cx).message_view, MessageView::OriginalHtml);

    let open_messages = |cx: &mut VisualTestContext| {
        [0, 1, 2].map(|index| shows(cx, &format!("message-{index}-open")))
    };
    assert_eq!(open_messages(cx), [false, false, true]);
    assert!(!has_web_view(cx));
    assert!(!shows(cx, "reader-view"), "there is no other view");
    cx.simulate_keystrokes("ctrl-shift-o");
    assert!(!has_web_view(cx), "the shortcut for it does nothing");

    click(cx, "toggle-conversation");
    assert_eq!(open_messages(cx), [true; 3]);
    click(cx, "toggle-conversation");
    assert_eq!(open_messages(cx), [false, false, true]);

    click(cx, "conversation-attachments");
    assert!(shows(cx, "save-all-attachments"));
    click(cx, "jump-to-message-0");
    assert_eq!(open_messages(cx), [true, false, true]);

    cx.simulate_keystrokes("ctrl-o");
    let (_, mut viewer) = only_window::<ThreadViewerWindow>(cx);
    assert!(shows(&mut viewer, "message-2-open"));
    assert!(!has_web_view(&mut viewer));
}

#[gpui::test]
fn html_mail_keeps_its_files_invitation_and_images(cx: &mut TestAppContext) {
    let backend = InMemoryDemoBackend::seeded();
    let (workspace, cx) = open_demo(backend.clone(), WorkspaceMode::Mail, cx);
    let threads = backend.list_threads(&ThreadListQuery::default());

    let with_file = threads.iter().find(|it| it.has_attachments);
    click(cx, &format!("thread-row-{}", with_file.expect("a file").id));
    click(cx, "attachment-chip");
    assert!(shows(cx, ATTACHMENT_IS_HERE));

    let invite = threads.iter().find(|it| it.has_calendar_invite);
    let invite = invite.expect("an invitation").id;
    click(cx, &format!("thread-row-{invite}"));
    click(cx, "invite-accept");
    let answer = workspace.read_with(cx, |it, _| {
        let detail = it.selected_detail().expect("open");
        let invite = detail.correlated_invite.as_ref();
        invite.expect("an invitation").self_rsvp
    });
    assert_eq!(answer, Some(RsvpStatus::Accepted));

    let news = threads.iter().find(|it| it.subject.starts_with("Linear"));
    let news = news.expect("a newsletter").id;
    click(cx, &format!("thread-row-{news}"));
    assert!(shows(cx, "remote-images-banner"));
    click(cx, "load-images");
    assert!(!shows(cx, "remote-images-banner"));
    assert!(!has_web_view(cx));
}

#[gpui::test]
fn the_choice_of_a_view_is_kept_for_a_system_that_has_two(cx: &mut TestAppContext) {
    let backend = InMemoryDemoBackend::seeded();
    let (_, cx) = open_demo(backend.clone(), WorkspaceMode::Mail, cx);
    let (_, mut settings) = open_settings(Arc::new(backend), SettingsTab::Mail, cx);
    click(&mut settings, "setting-simplified-text");
    assert_eq!(preferences(cx).message_view, MessageView::OriginalHtml);
}
