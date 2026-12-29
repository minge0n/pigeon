//! Mail in the design of its sender, with the controls of the reader around it. Only macOS has a web
//! view for it.
#![cfg(target_os = "macos")]

mod support;

use std::collections::HashMap;
use std::sync::Arc;

use chrono::{Duration, Utc};
use gpui::{Entity, TestAppContext, VisualTestContext, px, size};
use noon::ThemePreference;
use pigeon_core::email_ast::OriginalHtml;
use pigeon_core::model::{MessageId, RsvpStatus};
use pigeon_ui::webview::{
    InlineCidResource, SandboxedMessageDocument, WebViewSlot, WindowWebViewRegistry,
};
use pigeon_ui::{
    InMemoryDemoBackend, MailUiBackend, PigeonWorkspace, ThemeMode, ThreadListQuery,
    ThreadViewerWindow, WorkspaceMode,
};
use support::{Letter, Mailbox, click, only_window, open_demo, open_workspace, prefer, shows};

fn slot(cx: &mut VisualTestContext) -> Option<Entity<WebViewSlot>> {
    cx.run_until_parked();
    cx.update(|window, cx| WindowWebViewRegistry::slot_for_window(window.window_handle(), cx))
}

/// The message in the web view of a window.
fn on_the_page(cx: &mut VisualTestContext) -> Option<MessageId> {
    slot(cx)?.read_with(cx, |slot, _| slot.loaded_message_id())
}

/// Every message of the open conversation, oldest first.
fn messages(workspace: &Entity<PigeonWorkspace>, cx: &mut VisualTestContext) -> Vec<MessageId> {
    workspace.read_with(cx, |it, _| {
        let detail = it.selected_detail().expect("an open conversation");
        detail.messages.iter().map(|it| it.message.id).collect()
    })
}

fn letter(html: &str, minutes_ago: i64) -> Letter<'_> {
    Letter {
        html,
        sent_at: Utc::now() - Duration::minutes(minutes_ago),
        ..Letter::default()
    }
}

/// Seven messages, of which the fifth has no HTML.
fn long_conversation(mailbox: &Mailbox) {
    let pages: Vec<String> = (0..7)
        .map(|index| format!("<p>Reply {index}</p>"))
        .collect();
    let mut letters: Vec<Letter<'_>> = pages
        .iter()
        .zip((10..=70).rev().step_by(10))
        .map(|(html, minutes_ago)| letter(html, minutes_ago))
        .collect();
    letters[4].plain_text = Some("Only words");
    mailbox.deliver_conversation(letters);
}

/// The web view is above everything that GPUI draws below it, so it may not reach under the bar.
#[gpui::test]
fn the_page_ends_above_the_bar_in_the_smallest_window(cx: &mut TestAppContext) {
    let mailbox = Mailbox::open();
    long_conversation(&mailbox);
    let backend = mailbox.backend(cx);
    let (_, cx) = open_workspace(backend, cx);
    cx.simulate_keystrokes("secondary-o");
    let (_, mut viewer) = only_window::<ThreadViewerWindow>(cx);
    viewer.simulate_resize(size(px(560.0), px(440.0)));
    assert!(on_the_page(&mut viewer).is_some());
    let mut place = |part| viewer.debug_bounds(part).expect(part);
    let (page, bar) = (place("sandboxed-webview-slot"), place("conversation-bar"));
    assert_eq!(page.bottom(), bar.top());
    assert_eq!(bar.bottom(), px(440.0));
    assert!(page.size.height > px(60.0), "{page:?}");
}

/// The messages in the web view of a window, from top to bottom.
fn all_on_the_page(cx: &mut VisualTestContext) -> Vec<MessageId> {
    let slot = slot(cx).expect("a web view");
    slot.read_with(cx, |slot, _| {
        let messages = slot.loaded_messages().iter();
        messages.map(|message| message.message_id).collect()
    })
}

#[gpui::test]
fn the_list_has_every_message_and_marks_the_open_one(cx: &mut TestAppContext) {
    let mailbox = Mailbox::open();
    long_conversation(&mailbox);
    let backend = mailbox.backend(cx);
    let (workspace, cx) = open_workspace(backend, cx);
    cx.simulate_resize(size(px(1200.0), px(900.0)));
    let all = messages(&workspace, cx);
    let row = |cx: &mut VisualTestContext, index: usize| {
        let selector: &'static str = Box::leak(format!("message-row-{index}").into_boxed_str());
        cx.debug_bounds(selector).expect("every message has a row")
    };
    assert_eq!(on_the_page(cx), Some(all[6]), "the newest message opens");
    for index in 0..7 {
        assert!(shows(cx, &format!("message-row-{index}")), "{index}");
        let is_marked = shows(cx, &format!("open-message-row-{index}"));
        assert_eq!(is_marked, index == 6, "{index}");
    }
    let list = cx.debug_bounds("reader-message-list").expect("the list");
    assert!(
        row(cx, 6).bottom() <= list.bottom(),
        "the open message is in view"
    );
    assert!(row(cx, 0).bottom() < row(cx, 1).bottom(), "oldest first");

    click(cx, "message-row-3");
    assert_eq!(on_the_page(cx), Some(all[3]));
    assert!(shows(cx, "open-message-row-3") && !shows(cx, "open-message-row-6"));

    click(cx, "message-row-4");
    assert_eq!(
        on_the_page(cx),
        None,
        "a message without HTML needs no web view"
    );
    assert!(shows(cx, "body-text-0"), "its text is still there");
    click(cx, "message-row-5");
    assert_eq!(on_the_page(cx), Some(all[5]), "and there is a way back");
}

/// How many whole rows of the list above the page are in view.
fn rows_in_view(count: usize, cx: &mut VisualTestContext) -> usize {
    assert!(shows(cx, "reader-message-list"));
    let list = cx.debug_bounds("reader-message-list").expect("the list");
    let toggle = cx.debug_bounds("toggle-message-list");
    let end = toggle.map_or(list.bottom(), |toggle| toggle.top());
    let selectors = (0..count).map(|index| format!("message-row-{index}").leak() as &'static str);
    selectors
        .filter_map(|selector| cx.debug_bounds(selector))
        .filter(|row| row.top() >= list.top() && row.bottom() <= end)
        .count()
}

/// The list, the header of the open message and the page follow each other without an overlap.
fn assert_parts_are_stacked(cx: &mut VisualTestContext) {
    let mut place = |part: &'static str| cx.debug_bounds(part).expect(part);
    let (list, message) = (place("reader-message-list"), place("message-header"));
    let (header, page) = (place("reader-page-header"), place("sandboxed-webview-slot"));
    let bar = place("conversation-bar");
    assert!(list.bottom() <= message.top(), "{list:?} {message:?}");
    assert!(
        message.bottom() <= header.bottom(),
        "{message:?} {header:?}"
    );
    assert_eq!(page.top(), header.bottom());
    assert_eq!(page.bottom(), bar.top());
}

#[gpui::test]
fn a_long_list_opens_to_every_message_and_closes_again(cx: &mut TestAppContext) {
    let mailbox = Mailbox::open();
    let short = mailbox.deliver_conversation(vec![
        letter("<p>One</p>", 90),
        letter("<p>Two</p>", 85),
        letter("<p>Three</p>", 80),
    ]);
    long_conversation(&mailbox);
    let backend = mailbox.backend(cx);
    let (workspace, cx) = open_workspace(backend, cx);
    cx.simulate_resize(size(px(1200.0), px(900.0)));
    let long = workspace.read_with(cx, |it, _| it.selected_thread_id().expect("open"));
    assert!(shows(cx, "open-message-row-6"));
    assert_eq!(rows_in_view(7, cx), 3);
    assert_parts_are_stacked(cx);
    let page = cx.debug_bounds("sandboxed-webview-slot").expect("a page");

    click(cx, "toggle-message-list");
    assert_eq!(rows_in_view(7, cx), 7);
    assert_parts_are_stacked(cx);
    click(cx, "message-row-0");
    assert_eq!(rows_in_view(7, cx), 7, "it stays open for the next message");

    click(cx, "toggle-message-list");
    assert_eq!(rows_in_view(7, cx), 3);
    assert_eq!(cx.debug_bounds("sandboxed-webview-slot"), Some(page));
    let list = cx.debug_bounds("reader-message-list").expect("the list");
    let row = cx.debug_bounds("message-row-0").expect("a row");
    assert!(row.top() >= list.top(), "the open message is in view");

    cx.simulate_keystrokes("escape tab tab tab tab tab tab tab tab enter");
    assert_eq!(rows_in_view(7, cx), 7, "with the keyboard");
    cx.simulate_keystrokes("space");
    assert_eq!(rows_in_view(7, cx), 3);
    click(cx, "toggle-message-list");

    click(cx, &format!("thread-row-{short}"));
    assert!(shows(cx, "message-row-2"));
    assert!(!shows(cx, "toggle-message-list"), "all three are there");
    click(cx, &format!("thread-row-{long}"));
    assert_eq!(
        rows_in_view(7, cx),
        3,
        "a conversation opens with a short list"
    );
}

#[gpui::test]
fn a_list_of_forty_messages_leaves_room_for_the_open_one(cx: &mut TestAppContext) {
    let mailbox = Mailbox::open();
    let letters = (0..40).map(|index| letter("<p>Reply</p>", 100 - index));
    mailbox.deliver_conversation(letters.collect());
    let backend = mailbox.backend(cx);
    let (_, cx) = open_workspace(backend, cx);
    for (height, fewest, room_for_page) in
        [(1400.0, 12, 600.0), (900.0, 9, 200.0), (640.0, 4, 140.0)]
    {
        cx.simulate_resize(size(px(1200.0), px(height)));
        assert_eq!(rows_in_view(40, cx), 3, "{height}");
        click(cx, "toggle-message-list");
        let rows = rows_in_view(40, cx);
        assert!(rows >= fewest && rows <= 12, "{height}: {rows}");
        assert_parts_are_stacked(cx);
        let page = cx.debug_bounds("sandboxed-webview-slot").expect("a page");
        assert!(page.size.height >= px(room_for_page), "{height}: {page:?}");
        let list = cx.debug_bounds("reader-message-list").expect("the list");
        let open = cx.debug_bounds("message-row-39").expect("a row");
        assert!(list.contains(&open.center()), "the open message is in view");
        click(cx, "toggle-message-list");
    }
}

#[gpui::test]
fn the_keyboard_goes_through_the_list_and_stays_there(cx: &mut TestAppContext) {
    let mailbox = Mailbox::open();
    long_conversation(&mailbox);
    let backend = mailbox.backend(cx);
    let (workspace, cx) = open_workspace(backend, cx);
    cx.simulate_resize(size(px(1200.0), px(900.0)));
    let all = messages(&workspace, cx);

    cx.simulate_keystrokes("tab enter");
    assert_eq!(on_the_page(cx), Some(all[0]));
    cx.simulate_keystrokes("tab tab space");
    assert_eq!(on_the_page(cx), Some(all[2]), "the row kept the keyboard");
    let list = cx.debug_bounds("reader-message-list").expect("the list");
    let row = cx.debug_bounds("message-row-2").expect("a row");
    assert!(list.contains(&row.center()), "it scrolls into view");
    cx.simulate_keystrokes("shift-tab enter");
    assert_eq!(on_the_page(cx), Some(all[1]));

    cx.simulate_keystrokes("escape enter");
    assert_eq!(on_the_page(cx), Some(all[1]), "Enter is for the list again");
}

#[gpui::test]
fn a_conversation_expands_onto_one_page_and_collapses_to_the_open_message(cx: &mut TestAppContext) {
    let mailbox = Mailbox::open();
    long_conversation(&mailbox);
    let backend = mailbox.backend(cx);
    let (workspace, cx) = open_workspace(backend, cx);
    cx.simulate_resize(size(px(1200.0), px(900.0)));
    let all = messages(&workspace, cx);
    click(cx, "message-row-3");

    click(cx, "toggle-conversation");
    assert_eq!(all_on_the_page(cx), all, "also the one without HTML");
    assert!(
        !shows(cx, "reader-message-list"),
        "the page is the list now"
    );
    assert!(shows(cx, "conversation-bar"));

    click(cx, "toggle-conversation");
    assert_eq!(all_on_the_page(cx), [all[3]]);
    assert!(shows(cx, "open-message-row-3"));

    click(cx, "reader-view");
    click(cx, "toggle-conversation");
    for index in 0..7 {
        assert!(shows(cx, &format!("message-{index}-open")), "{index}");
    }
    click(cx, "toggle-conversation");
    for index in 0..7 {
        let is_open = shows(cx, &format!("message-{index}-open"));
        assert_eq!(is_open, index == 3, "{index}");
    }

    click(cx, "toggle-conversation");
    mailbox.deliver(Letter {
        subject: "Another one",
        sent_at: Utc::now() + Duration::minutes(1),
        ..Letter::default()
    });
    cx.run_until_parked();
    cx.simulate_keystrokes("k");
    assert!(
        !shows(cx, "conversation-bar"),
        "a single message has nothing to expand"
    );
    cx.simulate_keystrokes("j");
    assert_eq!(
        all_on_the_page(cx),
        [all[6]],
        "a conversation opens with one message again"
    );
}

#[gpui::test]
fn a_conversation_without_html_opens_in_the_reader(cx: &mut TestAppContext) {
    let mailbox = Mailbox::open();
    mailbox.deliver(Letter {
        plain_text: Some("Lunch at noon?"),
        ..Letter::default()
    });
    let backend = mailbox.backend(cx);
    let (_, cx) = open_workspace(backend, cx);
    assert!(shows(cx, "body-text-0"));
    assert!(!shows(cx, "reader-page-header"));
    assert!(!shows(cx, "reader-view"), "there is nothing to switch to");
    assert_eq!(on_the_page(cx), None);
}

#[gpui::test]
fn the_page_keeps_the_invitation_the_images_and_the_files(cx: &mut TestAppContext) {
    let backend = InMemoryDemoBackend::seeded();
    let (workspace, cx) = open_demo(backend.clone(), WorkspaceMode::Mail, cx);
    let threads = backend.list_threads(&ThreadListQuery::default());

    let with_file = threads.iter().find(|it| it.has_attachments);
    click(cx, &format!("thread-row-{}", with_file.expect("a file").id));
    assert!(on_the_page(cx).is_some());
    click(cx, "attachment-chip");
    assert!(shows(cx, "attachment-on-this-mac"));

    let invite = threads.iter().find(|it| it.has_calendar_invite);
    click(
        cx,
        &format!("thread-row-{}", invite.expect("an invitation").id),
    );
    assert!(on_the_page(cx).is_some());
    click(cx, "invite-accept");
    let answer = workspace.read_with(cx, |it, _| {
        let detail = it.selected_detail().expect("open");
        detail
            .correlated_invite
            .as_ref()
            .expect("an invitation")
            .self_rsvp
    });
    assert_eq!(answer, Some(RsvpStatus::Accepted));

    let news = threads.iter().find(|it| it.subject.starts_with("Linear"));
    click(
        cx,
        &format!("thread-row-{}", news.expect("a newsletter").id),
    );
    let allows = |cx: &mut VisualTestContext| {
        slot(cx).and_then(|slot| slot.read_with(cx, |it, _| it.loaded_remote_images_allowed()))
    };
    assert_eq!(allows(cx), Some(false));
    click(cx, "load-images");
    assert_eq!(allows(cx), Some(true));
    assert!(!shows(cx, "remote-images-banner"));

    cx.simulate_keystrokes("secondary-o");
    let (_, mut viewer) = only_window::<ThreadViewerWindow>(cx);
    for part in [
        "reader-page-header",
        "message-header",
        "remote-images-banner",
        "reader-view",
    ] {
        assert!(shows(&mut viewer, part), "{part} in a window of its own");
    }
    assert!(on_the_page(&mut viewer).is_some());
}

#[gpui::test]
fn a_dark_theme_offers_the_original_colors_for_one_conversation(cx: &mut TestAppContext) {
    let (_, cx) = open_demo(InMemoryDemoBackend::seeded(), WorkspaceMode::Mail, cx);
    prefer(cx, |it| it.choose_appearance(ThemePreference::Light));
    assert!(on_the_page(cx).is_some());
    assert!(!shows(cx, "reader-page-dark") && !shows(cx, "reader-page-light"));

    let loads = |cx: &mut VisualTestContext| {
        let slot = slot(cx).expect("a page");
        slot.read_with(cx, |slot, _| slot.load_count())
    };
    let place = |cx: &mut VisualTestContext| {
        let page = cx.debug_bounds("sandboxed-webview-slot").expect("a page");
        let toggle = cx
            .debug_bounds("reader-page-dark")
            .or_else(|| cx.debug_bounds("reader-page-light"));
        (page, toggle)
    };
    let before = loads(cx);
    let light_theme_page = place(cx).0;
    prefer(cx, |it| it.choose_appearance(ThemePreference::Dark));
    assert!(
        shows(cx, "reader-page-dark"),
        "mail follows the theme on its own"
    );
    let dark_page = place(cx);
    assert_eq!(dark_page.0, light_theme_page);
    click(cx, "reader-page-dark");
    assert!(shows(cx, "reader-page-light"));
    assert_eq!(place(cx), dark_page, "the original colors move nothing");
    click(cx, "reader-page-light");
    assert!(shows(cx, "reader-page-dark"));
    assert_eq!(place(cx), dark_page);
    assert_eq!(loads(cx), before, "the same page only changes its colors");

    click(cx, "reader-page-dark");
    cx.simulate_keystrokes("j");
    assert!(
        shows(cx, "reader-page-dark"),
        "the next conversation is dark again"
    );
}

#[gpui::test]
fn the_header_and_the_buttons_stay_in_place_between_the_views(cx: &mut TestAppContext) {
    let (_, cx) = open_demo(InMemoryDemoBackend::seeded(), WorkspaceMode::Mail, cx);
    prefer(cx, |it| it.choose_appearance(ThemePreference::Dark));
    for width in [1500.0, 1280.0, 1160.0, 1040.0] {
        cx.simulate_resize(size(px(width), px(900.0)));
        let places = |cx: &mut VisualTestContext| {
            assert!(shows(cx, "reader-view"));
            let last = cx.debug_bounds("toggle-my-day").expect("the last button");
            assert!(last.right() <= px(width), "{width}: {last:?}");
            ["reader-subject", "reader-view", "reader-more"]
                .map(|part| cx.debug_bounds(part).expect(part))
        };
        let original = places(cx);
        click(cx, "reader-view");
        assert!(!shows(cx, "sandboxed-webview-slot"));
        assert_eq!(places(cx), original, "{width}");
        click(cx, "reader-view");
        assert_eq!(places(cx), original, "{width}");
    }
}

#[gpui::test]
fn the_message_on_the_page_stays_open_in_the_simplified_view(cx: &mut TestAppContext) {
    let mailbox = Mailbox::open();
    mailbox.deliver_conversation(vec![
        letter("<p>First</p>", 20),
        letter("<p>Second</p>", 10),
    ]);
    let backend = mailbox.backend(cx);
    let (workspace, cx) = open_workspace(backend, cx);
    let all = messages(&workspace, cx);
    click(cx, "message-row-0");
    assert_eq!(on_the_page(cx), Some(all[0]));

    click(cx, "reader-view");
    assert_eq!(on_the_page(cx), None);
    assert!(shows(cx, "body-text-0"));
    cx.simulate_keystrokes("secondary-shift-o");
    assert_eq!(
        on_the_page(cx),
        Some(all[0]),
        "and it is still the one on the page"
    );
}

#[gpui::test]
fn a_page_loads_again_only_when_something_in_it_changed(cx: &mut TestAppContext) {
    let (_, cx) = open_demo(InMemoryDemoBackend::seeded(), WorkspaceMode::Calendar, cx);
    let slot = cx
        .update(WindowWebViewRegistry::get_or_create_for_window)
        .expect("a web view");
    let first = SandboxedMessageDocument {
        message_id: MessageId::new_v7(),
        page: Arc::new(OriginalHtml::read(
            "<style>p{color:red}</style><p>Room 4F</p>",
        )),
        cid_resources: Arc::default(),
        remote_images_allowed: false,
        strips_link_tracking: true,
        theme: ThemeMode::Dark,
        is_dark_aware: false,
        chosen_page: None,
    };
    let with_page = |html: &str| SandboxedMessageDocument {
        page: Arc::new(OriginalHtml::read(html)),
        ..first.clone()
    };
    let with_image = |name: &str| {
        let image = InlineCidResource {
            mime_type: "image/png".to_string(),
            bytes: Vec::new(),
        };
        SandboxedMessageDocument {
            cid_resources: Arc::new(HashMap::from([(name.to_string(), image)])),
            ..first.clone()
        }
    };
    let mut loads = |document: SandboxedMessageDocument| {
        slot.update(cx, |slot, cx| {
            slot.sync_document(document, cx);
            slot.load_count()
        })
    };
    assert_eq!(loads(first.clone()), 1);
    let same = with_page("<style>p{color:red}</style><p>Room 4F</p>");
    assert_eq!(loads(same), 1, "drawing the window again changes nothing");
    let moved = with_page("<style>p{color:red}</style><p>Room 5F</p>");
    assert_eq!(loads(moved), 2, "the text changed and is just as long");
    let restyled = with_page("<style>p{color:tan}</style><p>Room 5F</p>");
    assert_eq!(loads(restyled), 3, "only the style changed");
    assert_eq!(loads(with_image("logo@a")), 4);
    assert_eq!(
        loads(with_image("logo@b")),
        5,
        "another inline image arrived"
    );
    let black = SandboxedMessageDocument {
        theme: ThemeMode::TrueBlack,
        ..with_image("logo@b")
    };
    assert_eq!(loads(black), 5, "a new theme only restyles the page");
}
