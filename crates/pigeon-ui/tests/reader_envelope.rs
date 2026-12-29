//! The line below the sender that opens up to every address of a message.

mod support;

use chrono::{Duration, Utc};
use gpui::{
    Bounds, Entity, Modifiers, MouseButton, Pixels, TestAppContext, VisualTestContext, px, size,
};
use pigeon_core::model::EmailAddress;
use pigeon_ui::{PigeonWorkspace, ThreadViewerWindow};
use support::{Letter, Mailbox, click, only_window, open_workspace, prefer_simplified_text, shows};

fn person(name: &str) -> EmailAddress {
    let email = format!("{}@example.com", name.to_ascii_lowercase());
    EmailAddress::new(Some(name), email)
}

fn letter<'a>(minutes_ago: i64) -> Letter<'a> {
    Letter {
        to: vec![person("Bob")],
        cc: vec![person("Carol")],
        sent_at: Utc::now() - Duration::minutes(minutes_ago),
        ..Letter::default()
    }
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

fn place(cx: &mut VisualTestContext, selector: &str) -> Bounds<Pixels> {
    assert!(shows(cx, selector), "{selector}");
    let selector: &'static str = Box::leak(selector.to_string().into_boxed_str());
    cx.debug_bounds(selector).expect("it was just there")
}

fn menu(workspace: &Entity<PigeonWorkspace>, cx: &mut VisualTestContext) -> Vec<String> {
    let labels = workspace.read_with(cx, |it, _| it.open_menu_labels());
    labels
        .unwrap_or_default()
        .iter()
        .map(ToString::to_string)
        .collect()
}

#[gpui::test]
fn a_click_shows_every_address_in_full_and_another_one_hides_them(cx: &mut TestAppContext) {
    let mailbox = Mailbox::open();
    let long = format!("{}@example.com", "very-long-".repeat(20));
    let mut to: Vec<EmailAddress> = (0..24)
        .map(|index| person(&format!("Guest{index}")))
        .collect();
    to.push(EmailAddress::new(Some("Long"), long));
    mailbox.deliver(Letter {
        reply_to: vec![person("Desk")],
        to,
        bcc: vec![person("Dan")],
        ..letter(0)
    });
    let (_, cx) = open(&mailbox, cx);
    assert!(shows(cx, "envelope-summary") && !shows(cx, "envelope"));
    let toggle = place(cx, "envelope-toggle");

    click(cx, "envelope-toggle");
    assert!(!shows(cx, "envelope-summary"));
    let envelope = place(cx, "envelope");
    assert_eq!(place(cx, "envelope-toggle").origin, toggle.origin);
    let guests = (0..25).map(|index| format!("envelope-to-{index}"));
    let others = ["from", "reply-to", "cc", "bcc"].map(|field| format!("envelope-{field}-0"));
    for person in guests.chain(others) {
        let person_place = place(cx, &person);
        assert!(
            person_place.right() <= envelope.right() + px(4.0),
            "{person}"
        );
    }
    let short = place(cx, "envelope-to-0").size.height;
    assert!(
        place(cx, "envelope-to-24").size.height >= short * 2.0,
        "a long address wraps"
    );
    assert!(place(cx, "envelope-date").top() >= place(cx, "envelope-bcc-0").bottom());

    click(cx, "envelope-toggle");
    assert!(shows(cx, "envelope-summary") && !shows(cx, "envelope"));
}

#[gpui::test]
fn only_an_address_that_adds_something_is_shown(cx: &mut TestAppContext) {
    let mailbox = Mailbox::open();
    mailbox.deliver(Letter {
        from: "Sender@Example.com",
        reply_to: vec![EmailAddress::new(Some("Help Desk"), "SENDER@example.com")],
        cc: Vec::new(),
        ..letter(0)
    });
    let (_, cx) = open(&mailbox, cx);
    assert!(
        !shows(cx, "message-sender-email"),
        "the name is the address"
    );
    click(cx, "envelope-toggle");
    assert!(shows(cx, "envelope-from-0") && shows(cx, "envelope-to-0"));
    for absent in ["envelope-reply-to-0", "envelope-cc-0", "envelope-bcc-0"] {
        assert!(!shows(cx, absent), "{absent}");
    }
}

#[gpui::test]
fn each_address_has_its_menu_and_leaves_the_message_open(cx: &mut TestAppContext) {
    let mailbox = Mailbox::open();
    mailbox.deliver_conversation(vec![
        letter(20),
        Letter {
            reply_to: vec![person("Desk")],
            bcc: vec![person("Dan")],
            ..letter(10)
        },
    ]);
    prefer_simplified(cx, &mailbox);
    let (workspace, cx) = open(&mailbox, cx);
    click(cx, "envelope-toggle");
    for (field, name) in [
        ("from", "Alice"),
        ("reply-to", "Desk"),
        ("to", "Bob"),
        ("cc", "Carol"),
        ("bcc", "Dan"),
    ] {
        let selector = format!("envelope-{field}-0");
        for button in [MouseButton::Left, MouseButton::Right] {
            let center = place(cx, &selector).center();
            cx.simulate_mouse_down(center, button, Modifiers::none());
            cx.simulate_mouse_up(center, button, Modifiers::none());
            cx.run_until_parked();
            let commands = menu(&workspace, cx);
            assert_eq!(
                commands,
                [
                    "Copy Email Address".to_string(),
                    format!("New Message to {name}")
                ],
                "{selector} {button:?}"
            );
            cx.simulate_keystrokes("down enter");
            let email = if name == "Alice" {
                "sender"
            } else {
                &name.to_ascii_lowercase()
            };
            let copied = cx.read_from_clipboard().and_then(|item| item.text());
            assert_eq!(copied, Some(format!("{email}@example.com")));
        }
    }
    let gap = place(cx, "envelope-date");
    cx.simulate_click(
        gap.top_right() - gpui::point(px(2.0), px(-4.0)),
        Modifiers::none(),
    );
    assert!(shows(cx, "message-1-open") && shows(cx, "envelope"));
}

#[gpui::test]
fn messages_open_their_addresses_on_their_own_until_the_conversation_changes(
    cx: &mut TestAppContext,
) {
    let mailbox = Mailbox::open();
    mailbox.deliver_conversation(vec![
        Letter {
            bcc: vec![person("Dan")],
            ..letter(30)
        },
        letter(20),
    ]);
    mailbox.deliver(Letter {
        subject: "Another one",
        cc: Vec::new(),
        ..letter(0)
    });
    prefer_simplified(cx, &mailbox);
    let (_, cx) = open(&mailbox, cx);
    cx.simulate_keystrokes("j");
    click(cx, "toggle-conversation");
    assert!(shows(cx, "message-0-open") && shows(cx, "message-1-open"));

    // The last one drawn is found first, which is the newest message.
    click(cx, "envelope-toggle");
    assert!(shows(cx, "envelope-cc-0"));
    assert!(
        !shows(cx, "envelope-bcc-0"),
        "the older message stays closed"
    );
    assert!(shows(cx, "message-0-open") && shows(cx, "message-1-open"));

    cx.simulate_keystrokes("k");
    assert!(!shows(cx, "envelope"));
    cx.simulate_keystrokes("j");
    assert!(shows(cx, "envelope-summary") && !shows(cx, "envelope"));
}

#[gpui::test]
fn the_keyboard_opens_the_addresses_in_both_windows(cx: &mut TestAppContext) {
    let mailbox = Mailbox::open();
    mailbox.deliver(letter(0));
    let (_, cx) = open(&mailbox, cx);
    cx.simulate_keystrokes("secondary-o");
    let (_, mut viewer) = only_window::<ThreadViewerWindow>(cx);
    for window in [cx, &mut viewer] {
        window.simulate_keystrokes("tab enter");
        assert!(shows(window, "envelope"));
        window.simulate_keystrokes("space");
        assert!(!shows(window, "envelope"));
    }
}

/// The backend registers the UI, which preferences need.
fn prefer_simplified(cx: &mut TestAppContext, mailbox: &Mailbox) {
    mailbox.backend(cx);
    prefer_simplified_text(cx);
}
