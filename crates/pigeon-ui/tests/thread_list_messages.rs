//! The messages of a conversation, open below it in the conversation list.

mod support;

use std::time::Duration as StdDuration;

use chrono::{Duration, Utc};
use gpui::{
    Bounds, Entity, Modifiers, Pixels, ScrollDelta, ScrollEvent, TestAppContext, VisualTestContext,
    point, px, size,
};
use pigeon_core::model::{MessageId, ThreadId};
use pigeon_ui::webview::{WindowWebViewRegistry, supports_embedded_webview};
use pigeon_ui::{MarkAsRead, PigeonWorkspace, ThreadViewerWindow};
use support::{
    Letter, Mailbox, StoredFile, click, eventually, only_window, open_workspace, prefer,
    prefer_simplified_text, shows,
};

fn letter(from: &'static str, minutes_ago: i64) -> Letter<'static> {
    Letter {
        from,
        sent_at: Utc::now() - Duration::minutes(minutes_ago),
        ..Letter::default()
    }
}

/// `count` messages, the newest `newest` minutes old and each a minute after the one before it.
fn conversation(mailbox: &Mailbox, count: i64, newest: i64) -> (ThreadId, Vec<MessageId>) {
    let letters = (0..count).rev().map(|index| letter("Bob", newest + index));
    let thread_id = mailbox.deliver_conversation(letters.collect());
    let stored = mailbox.store.get_thread_detail(thread_id).expect("read");
    let messages = stored.expect("a thread").messages;
    (thread_id, messages.iter().map(|it| it.id).collect())
}

fn open<'a>(
    mailbox: &Mailbox,
    cx: &'a mut TestAppContext,
) -> (Entity<PigeonWorkspace>, &'a mut VisualTestContext) {
    let backend = mailbox.backend(cx);
    let (workspace, cx) = open_workspace(backend, cx);
    cx.simulate_resize(size(px(1200.0), px(900.0)));
    cx.run_until_parked();
    (workspace, cx)
}

fn count_of(thread_id: ThreadId) -> String {
    format!("message-count-{thread_id}")
}

fn place(cx: &mut VisualTestContext, selector: String) -> Option<Bounds<Pixels>> {
    shows(cx, &selector)
        .then(|| cx.debug_bounds(selector.leak()))
        .flatten()
}

/// Which of `messages` have a row in the list, from the first one on.
fn listed(cx: &mut VisualTestContext, messages: &[MessageId]) -> usize {
    let rows = messages
        .iter()
        .filter(|id| shows(cx, &format!("list-message-{id}")));
    rows.count()
}

/// Which of `messages` the list highlights.
fn highlighted(cx: &mut VisualTestContext, messages: &[MessageId]) -> Vec<usize> {
    let rows = messages.iter().enumerate();
    rows.filter(|(_, id)| shows(cx, &format!("open-list-message-{id}")))
        .map(|(index, _)| index)
        .collect()
}

fn on_the_page(cx: &mut VisualTestContext) -> Vec<MessageId> {
    cx.run_until_parked();
    cx.update(|window, cx| {
        let slot = WindowWebViewRegistry::slot_for_window(window.window_handle(), cx);
        let slot = slot.expect("a web view");
        let messages = slot.read(cx).loaded_messages().iter();
        messages.map(|message| message.message_id).collect()
    })
}

fn selected(workspace: &Entity<PigeonWorkspace>, cx: &mut VisualTestContext) -> Option<ThreadId> {
    workspace.read_with(cx, |it, _| it.selected_thread_id())
}

#[gpui::test]
fn the_message_count_opens_the_messages_in_place(cx: &mut TestAppContext) {
    let mailbox = Mailbox::open();
    let (long, messages) = conversation(&mailbox, 5, 10);
    let below = mailbox.deliver(letter("Carol", 60));
    let first = mailbox.deliver(letter("Dana", 1));
    let (workspace, cx) = open(&mailbox, cx);

    for density in ["compact", "dense"] {
        assert!(!shows(cx, &count_of(first)), "{density}: a single message");
        let thread = place(cx, format!("thread-row-{long}")).expect("the conversation");
        let next = place(cx, format!("thread-row-{below}")).expect("the next one");
        assert_eq!(next.top(), thread.bottom());

        click(cx, &count_of(long));
        let mut end = thread.bottom();
        for message_id in &messages {
            let row = place(cx, format!("list-message-{message_id}")).expect("a message");
            assert_eq!(row.top(), end, "{density}: the oldest comes first");
            assert_eq!(row.size, thread.size);
            end = row.bottom();
        }
        let moved = place(cx, format!("thread-row-{below}")).expect("the next one");
        assert_eq!(moved.top(), end);
        assert_eq!(
            place(cx, format!("thread-row-{long}")),
            Some(thread),
            "the list does not move under the pointer"
        );
        assert_eq!(selected(&workspace, cx), Some(first), "nothing else opens");
        assert_eq!(highlighted(cx, &messages), [0_usize; 0]);

        click(cx, &count_of(long));
        assert_eq!(listed(cx, &messages), 0);
        assert_eq!(place(cx, format!("thread-row-{below}")), Some(next));
        cx.simulate_keystrokes("secondary-shift-l");
    }
}

#[cfg(target_os = "macos")]
#[gpui::test]
fn a_message_in_the_list_opens_in_the_original_view(cx: &mut TestAppContext) {
    let mailbox = Mailbox::open();
    let (long, messages) = conversation(&mailbox, 5, 10);
    mailbox.deliver(letter("Dana", 1));
    let (workspace, cx) = open(&mailbox, cx);
    click(cx, &count_of(long));

    click(cx, &format!("list-message-{}", messages[1]));
    assert_eq!(selected(&workspace, cx), Some(long));
    assert_eq!(on_the_page(cx), [messages[1]]);
    assert!(shows(cx, "open-message-row-1"), "the reader agrees");
    assert_eq!(highlighted(cx, &messages), [1]);
    assert!(!shows(cx, &format!("open-thread-row-{long}")));

    click(cx, "message-row-2");
    assert_eq!(
        highlighted(cx, &messages),
        [2],
        "the list follows the reader"
    );
    click(cx, "toggle-conversation");
    click(cx, &format!("list-message-{}", messages[0]));
    assert_eq!(on_the_page(cx), messages, "every message stays on the page");
    assert_eq!(highlighted(cx, &messages), [0]);
    click(cx, "toggle-conversation");
    assert_eq!(on_the_page(cx), [messages[0]]);

    click(cx, &format!("thread-row-{long}"));
    assert!(shows(cx, &format!("open-thread-row-{long}")));
    assert_eq!(on_the_page(cx), [messages[4]], "the newest one again");
    assert_eq!(highlighted(cx, &messages), [4]);
}

#[gpui::test]
fn a_message_in_the_list_opens_in_the_simplified_view(cx: &mut TestAppContext) {
    let mailbox = Mailbox::open();
    let (long, messages) = conversation(&mailbox, 14, 10);
    mailbox.deliver(letter("Dana", 1));
    mailbox.backend(cx);
    prefer_simplified_text(cx);
    let (_, cx) = open(&mailbox, cx);
    cx.simulate_resize(size(px(1200.0), px(560.0)));
    click(cx, &count_of(long));
    click(cx, &format!("list-message-{}", messages[1]));
    assert!(shows(cx, "message-1-open"));
    assert_eq!(highlighted(cx, &messages), [1]);

    for _ in 0..8 {
        cx.simulate_keystrokes("j");
    }
    assert!(shows(cx, "message-9-open"));
    let message = place(cx, "message-9-open".to_string()).expect("the message");
    let subject = place(cx, "reader-subject".to_string()).expect("the subject");
    let bar = place(cx, "conversation-bar".to_string()).expect("the bar");
    assert!(message.top() > subject.bottom() && message.bottom() <= bar.top() + px(1.0));
    assert_eq!(highlighted(cx, &messages), [9]);
    let row = place(cx, format!("list-message-{}", messages[9])).expect("its row");
    let list = place(cx, "thread-list-pane".to_string()).expect("the list");
    assert!(list.contains(&row.center()), "the list scrolls along");
}

#[gpui::test]
fn the_keyboard_opens_walks_and_closes_the_messages(cx: &mut TestAppContext) {
    let mailbox = Mailbox::open();
    let (long, messages) = conversation(&mailbox, 3, 10);
    let below = mailbox.deliver(letter("Carol", 60));
    let (workspace, cx) = open(&mailbox, cx);
    let is_on_thread = |cx: &mut VisualTestContext, id| shows(cx, &format!("open-thread-row-{id}"));
    assert!(is_on_thread(cx, long));

    cx.simulate_keystrokes("left");
    assert_eq!(listed(cx, &messages), 0, "there is nothing to close");
    cx.simulate_keystrokes("right");
    assert_eq!(listed(cx, &messages), 3);
    assert!(is_on_thread(cx, long));
    cx.simulate_keystrokes("right");
    assert!(!is_on_thread(cx, long));
    assert_eq!(highlighted(cx, &messages), [0]);
    cx.simulate_keystrokes("down j");
    assert_eq!(highlighted(cx, &messages), [2]);
    if supports_embedded_webview() {
        assert_eq!(on_the_page(cx), [messages[2]]);
    }
    cx.simulate_keystrokes("down");
    assert!(is_on_thread(cx, below), "the next conversation comes next");
    cx.simulate_keystrokes("up up");
    assert_eq!(selected(&workspace, cx), Some(long));
    assert_eq!(highlighted(cx, &messages), [1]);

    cx.simulate_keystrokes("left");
    assert!(is_on_thread(cx, long));
    assert_eq!(listed(cx, &messages), 3, "first to the conversation");
    cx.simulate_keystrokes("left");
    assert_eq!(listed(cx, &messages), 0, "then it closes");

    let from_palette = |cx: &mut VisualTestContext| {
        cx.simulate_keystrokes("secondary-k");
        cx.simulate_input("collapse selected conversation");
        cx.simulate_keystrokes("enter");
    };
    from_palette(cx);
    assert_eq!(listed(cx, &messages), 3);
    from_palette(cx);
    assert_eq!(listed(cx, &messages), 0);
    cx.simulate_keystrokes("j right");
    from_palette(cx);
    let toasts = workspace.read_with(cx, |it, _| it.toast_messages());
    assert_eq!(toasts, ["This conversation has only one message"]);
}

#[gpui::test]
fn an_open_conversation_keeps_up_with_its_mail(cx: &mut TestAppContext) {
    let mailbox = Mailbox::open();
    let (long, mut messages) = conversation(&mailbox, 3, 10);
    mailbox.attach_to(long, 1, vec![StoredFile::on_server("plan.pdf")]);
    let first = mailbox.deliver(letter("Dana", 1));
    mailbox.backend(cx);
    prefer(cx, |it| it.mark_as_read = MarkAsRead::WhenOpened);
    let (workspace, cx) = open(&mailbox, cx);
    click(cx, &count_of(long));
    assert_eq!(listed(cx, &messages), 3);

    let answer = Letter {
        is_unread: true,
        sent_at: Utc::now(),
        ..letter("Erin", 0)
    };
    messages.push(mailbox.answer(long, answer));
    eventually(cx, "the answer", |cx| {
        let count = workspace.read_with(cx, |it, _| it.threads()[0].message_count);
        (count == 4).then_some(())
    });
    assert_eq!(listed(cx, &messages), 4);
    let top = |cx: &mut VisualTestContext, id| {
        let row = place(cx, format!("list-message-{id}"));
        row.expect("a message").top()
    };
    assert!(top(cx, messages[3]) > top(cx, messages[2]));
    assert_eq!(selected(&workspace, cx), Some(first));

    let dot = format!("unread-list-message-{}", messages[3]);
    assert!(shows(cx, &dot));
    click(cx, &format!("list-message-{}", messages[3]));
    eventually(cx, "the mail to be read", |cx| {
        let unread = workspace.read_with(cx, |it, _| it.threads()[0].unread_count);
        (unread == 0).then_some(())
    });
    assert!(!shows(cx, &dot), "it was read");
    assert_eq!(highlighted(cx, &messages), [3]);
}

#[gpui::test]
fn a_filed_conversation_takes_its_messages_along(cx: &mut TestAppContext) {
    let mailbox = Mailbox::open();
    let (long, messages) = conversation(&mailbox, 3, 10);
    let below = mailbox.deliver(letter("Carol", 60));
    let (workspace, cx) = open(&mailbox, cx);
    let top = place(cx, format!("thread-row-{long}"))
        .expect("a row")
        .top();
    cx.simulate_keystrokes("right right");
    let next = place(cx, format!("thread-row-{below}")).expect("a row");

    cx.simulate_keystrokes("e");
    assert_eq!(selected(&workspace, cx), Some(below));
    let moving = place(cx, format!("thread-row-{below}")).expect("a row");
    assert_eq!(moving.top(), next.top(), "it starts where it was");
    cx.executor().advance_clock(StdDuration::from_secs(1));
    let settled = place(cx, format!("thread-row-{below}")).expect("a row");
    assert_eq!(settled.top(), top, "and takes the free place");

    click(cx, "filter-all");
    assert!(shows(cx, &format!("thread-row-{long}")));
    assert_eq!(
        listed(cx, &messages),
        0,
        "a conversation that left is closed"
    );
}

#[gpui::test]
fn a_click_that_picks_a_message_picks_its_conversation(cx: &mut TestAppContext) {
    let mailbox = Mailbox::open();
    let (long, messages) = conversation(&mailbox, 3, 10);
    let first = mailbox.deliver(letter("Dana", 1));
    let (workspace, cx) = open(&mailbox, cx);
    click(cx, &count_of(long));
    let row = place(cx, format!("list-message-{}", messages[1])).expect("a row");
    let command = cx.update(|_, cx| Modifiers::secondary_key(cx));
    cx.simulate_click(row.center(), command);
    let picked = workspace.read_with(cx, |it, _| it.selected_threads());
    let picked: Vec<ThreadId> = picked.iter().map(|thread| thread.id).collect();
    assert_eq!(picked, [first, long]);
    cx.simulate_keystrokes("right");
    let is_picking = workspace.read_with(cx, |it, _| it.is_multi_selecting());
    assert!(!is_picking, "the keys go on with one message");
    assert_eq!(highlighted(cx, &messages), [0]);
}

#[gpui::test]
fn the_keys_for_the_list_do_nothing_in_a_window_without_one(cx: &mut TestAppContext) {
    let mailbox = Mailbox::open();
    let (_, messages) = conversation(&mailbox, 3, 10);
    let (_, cx) = open(&mailbox, cx);
    cx.simulate_keystrokes("secondary-o");
    let (_, mut viewer) = only_window::<ThreadViewerWindow>(cx);
    viewer.simulate_keystrokes("right right");
    if supports_embedded_webview() {
        assert_eq!(on_the_page(&mut viewer), [messages[2]]);
    } else {
        assert!(shows(&mut viewer, "message-2-open") && shows(&mut viewer, "message-1-closed"));
    }
}

#[gpui::test]
fn older_mail_still_loads_below_open_conversations(cx: &mut TestAppContext) {
    let mailbox = Mailbox::open();
    let (long, messages) = conversation(&mailbox, 60, 1);
    let older = (0..510).map(|index| letter("Mail", 100 + index));
    let older = mailbox.deliver_all(mailbox.inbox, older.collect());
    let (workspace, cx) = open(&mailbox, cx);
    click(cx, &count_of(long));
    assert!(
        listed(cx, &messages) < 20,
        "rows out of sight are not drawn"
    );

    let list = place(cx, "thread-list-pane".to_string()).expect("the list");
    for _ in 0..2 {
        cx.simulate_event(ScrollEvent {
            position: list.center(),
            delta: ScrollDelta::Pixels(point(px(0.0), px(-1_000_000.0))),
            ..ScrollEvent::default()
        });
        cx.update(|window, _| window.refresh());
        cx.run_until_parked();
    }
    let count = workspace.read_with(cx, |it, _| it.threads().len());
    assert_eq!(count, older.len() + 1);
    let last = older.last().expect("the oldest");
    assert!(shows(cx, &format!("thread-row-{last}")));
}
