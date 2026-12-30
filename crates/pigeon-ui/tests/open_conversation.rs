//! The list of conversations while one of them is open.

mod support;

use chrono::{Duration, Utc};
use gpui::{
    Entity, Modifiers, ScrollDelta, ScrollEvent, TestAppContext, VisualTestContext, point, px,
};
use pigeon_core::model::ThreadId;
use pigeon_ui::{MailUiBackend, PigeonWorkspace};
use support::{Letter, Mailbox, click, eventually, open_workspace, shows};

fn listed(workspace: &Entity<PigeonWorkspace>, cx: &mut VisualTestContext) -> Vec<ThreadId> {
    cx.run_until_parked();
    workspace.read_with(cx, |it, _| it.threads().iter().map(|it| it.id).collect())
}

fn letter(subject: &str, minutes_ago: i64) -> Letter<'_> {
    Letter {
        subject,
        sent_at: Utc::now() - Duration::minutes(minutes_ago),
        is_unread: true,
        ..Letter::default()
    }
}

/// Three unread conversations, the newest first.
fn unread_mail(mailbox: &Mailbox) -> [ThreadId; 3] {
    [("First", 1), ("Second", 2), ("Third", 3)]
        .map(|(subject, minutes_ago)| mailbox.deliver(letter(subject, minutes_ago)))
}

#[gpui::test]
fn only_a_conversation_shows_how_many_messages_it_has(cx: &mut TestAppContext) {
    let mailbox = Mailbox::open();
    let alone = mailbox.deliver(letter("Alone", 1));
    let long =
        mailbox.deliver_conversation((0..5).map(|index| letter("Long", 10 - index)).collect());
    let backend = mailbox.backend(cx);
    let (workspace, cx) = open_workspace(backend, cx);
    assert_eq!(listed(&workspace, cx), [alone, long]);
    for density in ["compact", "dense"] {
        assert!(shows(cx, &format!("message-count-{long}")), "{density}");
        assert!(!shows(cx, &format!("message-count-{alone}")), "{density}");
        cx.simulate_keystrokes("secondary-shift-l");
    }
}

/// Opening a result marks it read, so the search would not find it again.
#[gpui::test]
fn a_search_for_unread_mail_keeps_the_result_that_is_open(cx: &mut TestAppContext) {
    let mailbox = Mailbox::open();
    let [first, second, third] = unread_mail(&mailbox);
    let read = mailbox.deliver(Letter {
        subject: "Read",
        sent_at: Utc::now() - Duration::minutes(9),
        ..Letter::default()
    });
    let backend = mailbox.backend(cx);
    let (workspace, cx) = open_workspace(backend, cx);
    assert_eq!(listed(&workspace, cx), [first, second, third, read]);
    cx.simulate_keystrokes("/");
    cx.simulate_input("is:unread");
    eventually(cx, "the search", |cx| {
        let count = workspace.read_with(cx, |it, _| it.threads().len());
        (count == 3).then_some(())
    });

    click(cx, &format!("thread-row-{third}"));
    for _ in 0..3 {
        cx.run_until_parked();
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    assert!(
        listed(&workspace, cx).contains(&third),
        "it stays in its place"
    );
    let open = workspace.read_with(cx, |it, _| it.selected_thread_id());
    assert_eq!(open, Some(third), "and nothing else opens");
    assert!(shows(cx, &format!("open-thread-row-{third}")));

    click(cx, &format!("thread-row-{first}"));
    let rows = listed(&workspace, cx);
    assert_eq!(rows, [first, second], "it leaves once something else opens");
}

#[gpui::test]
fn a_conversation_that_is_filed_elsewhere_stays_until_another_opens(cx: &mut TestAppContext) {
    let mailbox = Mailbox::open();
    let [first, second, third] = unread_mail(&mailbox);
    let backend = mailbox.backend(cx);
    let (workspace, cx) = open_workspace(backend.clone(), cx);
    click(cx, &format!("thread-row-{second}"));
    assert!(shows(cx, &format!("open-thread-row-{second}")));

    // As a sync does after someone archived it on a phone.
    backend.set_thread_done(second, true).expect("archive");
    eventually(cx, "the change to arrive", |cx| {
        let done = workspace.read_with(cx, |it, _| {
            it.threads()
                .iter()
                .any(|it| it.id == second && it.is_done_archived)
        });
        done.then_some(())
    });
    assert_eq!(listed(&workspace, cx), [first, second, third]);
    assert!(shows(cx, &format!("open-thread-row-{second}")));

    click(cx, &format!("thread-row-{third}"));
    assert_eq!(listed(&workspace, cx), [first, third]);
    let open = workspace.read_with(cx, |it, _| it.selected_thread_id());
    assert_eq!(open, Some(third));
}

#[gpui::test]
fn a_filed_conversation_also_leaves_after_the_list_grew(cx: &mut TestAppContext) {
    let mailbox = Mailbox::open();
    // Opening unread mail would read the list again.
    let letters = (0..700).map(|minutes_ago| Letter {
        is_unread: false,
        ..letter("Mail", minutes_ago)
    });
    let ids = mailbox.deliver_all(mailbox.inbox, letters.collect());
    let filed = ids[1];
    let backend = mailbox.backend(cx);
    let (workspace, cx) = open_workspace(backend.clone(), cx);
    click(cx, &format!("thread-row-{filed}"));
    backend.set_thread_done(filed, true).expect("archive");
    eventually(cx, "the change to arrive", |cx| {
        workspace.read_with(cx, |it, _| {
            let mut rows = it.threads().iter();
            rows.any(|it| it.id == filed && it.is_done_archived)
                .then_some(())
        })
    });

    let list = cx.debug_bounds("thread-list-pane").expect("the list");
    cx.simulate_event(ScrollEvent {
        position: list.center(),
        delta: ScrollDelta::Pixels(point(px(0.0), px(-1_000_000.0))),
        ..ScrollEvent::default()
    });
    cx.update(|window, _| window.refresh());
    let rows = listed(&workspace, cx);
    assert_eq!(rows.len(), ids.len(), "the next page is there");
    assert!(rows.contains(&filed), "it is still open");

    cx.simulate_click(list.center(), Modifiers::none());
    let open = workspace.read_with(cx, |it, _| it.selected_thread_id());
    assert_ne!(open, Some(filed));
    assert!(!listed(&workspace, cx).contains(&filed));
}

/// The user empties the reader, and the list stays as it is.
#[gpui::test]
fn the_open_conversation_can_be_closed(cx: &mut TestAppContext) {
    let mailbox = Mailbox::open();
    let [first, second, third] = unread_mail(&mailbox);
    let backend = mailbox.backend(cx);
    let (workspace, cx) = open_workspace(backend, cx);
    let open = |cx: &mut VisualTestContext| {
        cx.run_until_parked();
        workspace.read_with(cx, |it, _| it.selected_thread_id())
    };
    let is_page_hidden = |cx: &mut VisualTestContext| {
        cx.update(|window, cx| {
            let window = window.window_handle();
            let slot = pigeon_ui::webview::WindowWebViewRegistry::slot_for_window(window, cx);
            slot.is_none_or(|slot| slot.read(cx).loaded_messages().is_empty())
        })
    };
    type Close = fn(&mut VisualTestContext);
    let ways: [Close; 2] = [
        |cx| click(cx, "reader-close"),
        |cx| {
            cx.simulate_keystrokes("secondary-k");
            cx.simulate_input("close conversation");
            cx.simulate_keystrokes("enter");
        },
    ];
    for close in ways {
        click(cx, &format!("thread-row-{second}"));
        assert_eq!(open(cx), Some(second));
        close(cx);
        assert_eq!(open(cx), None);
        assert!(workspace.read_with(cx, |it, _| it.selected_detail().is_none()));
        assert!(shows(cx, "reader-empty"));
        assert!(!shows(cx, "reader-close") && !shows(cx, "reader-subject"));
        assert!(is_page_hidden(cx));
        assert_eq!(listed(&workspace, cx), [first, second, third]);
    }
    cx.simulate_keystrokes("j");
    assert_eq!(open(cx), Some(third), "the keyboard goes on from there");
    click(cx, "reader-close");
    cx.simulate_keystrokes("k");
    assert_eq!(open(cx), Some(third));

    click(cx, "reader-close");
    mailbox.deliver(letter("New", 0));
    eventually(cx, "new mail", |cx| {
        let listed = workspace.read_with(cx, |it, _| it.threads().len());
        (listed == 4).then_some(())
    });
    assert_eq!(open(cx), None, "new mail opens nothing");
}
