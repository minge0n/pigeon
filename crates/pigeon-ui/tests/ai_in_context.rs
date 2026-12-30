//! AI in the reader, the search and the composer.

mod support;

use std::sync::Arc;
use std::time::Duration as StdDuration;

use chrono::{Duration, Utc};
use gpui::{
    ClipboardItem, Entity, Focusable, Modifiers, MouseButton, MouseDownEvent, MouseUpEvent, Pixels,
    Point, TestAppContext, VisualTestContext, point, px, size,
};
use noon::TypeScale;
use pigeon_ai::{AiOutputLanguage, AiProviderConfig, AiSettings};
use pigeon_core::model::{MessageId, ThreadId};
use pigeon_store::ai_credential_key;
use pigeon_ui::composer::Composer;
#[cfg(target_os = "macos")]
use pigeon_ui::webview::WindowWebViewRegistry;
use pigeon_ui::{
    EventEditorWindow, MailUiBackend, MessageView, PigeonWorkspace, SqliteMailUiBackend,
};
use serde_json::{Value, json};
use support::ai::{FakeAi, Script, ai_on, answers, says};
use support::keys;
use support::names::{UNLOCK_IT, VAULT};
use support::{
    Letter, Mailbox, click, composer, eventually, front, open_workspace, prefer,
    prefer_simplified_text, press, shows, windows_of,
};

/// The test text system draws every letter of the summary this wide.
const SUMMARY_LETTER: f32 = TypeScale::SM * 0.6;

struct App {
    mailbox: Mailbox,
    ai: FakeAi,
    backend: Arc<SqliteMailUiBackend>,
    thread: ThreadId,
    workspace: Entity<PigeonWorkspace>,
    cx: VisualTestContext,
}

impl App {
    /// The main window with a conversation of two messages open, the second one unfolded.
    fn open(cx: &mut TestAppContext) -> Self {
        let mailbox = Mailbox::open();
        mailbox.deliver(Letter {
            subject: "Invoice 7",
            from: "Billing",
            sent_at: Utc::now() - Duration::hours(3),
            ..Letter::default()
        });
        let now = Utc::now();
        let thread = mailbox.deliver_conversation(vec![
            Letter {
                subject: "Kickoff",
                from: "Ana",
                html: "<p>Shall we meet on Tuesday at 3?</p>",
                sent_at: now - Duration::hours(1),
                ..Letter::default()
            },
            Letter {
                subject: "Re: Kickoff",
                from: "Ben",
                html: "<p>Works for me.</p>",
                sent_at: now,
                ..Letter::default()
            },
        ]);
        mailbox.add_calendar();
        let ai = FakeAi::default();
        let backend = ai.backend(&mailbox, ai_on(), cx);
        prefer_simplified_text(cx);
        let (workspace, cx) = open_workspace(backend.clone(), cx);
        cx.simulate_resize(size(px(1500.0), px(1000.0)));
        cx.run_until_parked();
        Self {
            mailbox,
            ai,
            backend,
            thread,
            workspace,
            cx: cx.clone(),
        }
    }

    fn shows(&mut self, selector: &str) -> bool {
        shows(&mut self.cx, selector)
    }

    fn click(&mut self, selector: &str) {
        click(&mut self.cx, selector);
    }

    fn wait_to_see(&mut self, selector: &str) {
        let mut window = self.cx.clone();
        eventually(&mut self.cx, selector, |_| {
            shows(&mut window, selector).then_some(())
        });
    }

    fn set(&mut self, settings: AiSettings) {
        let backend = self.backend.clone();
        self.cx
            .update(|_, cx| pigeon_ui::ai::change_settings(backend.as_ref(), settings, cx))
            .expect("save");
        self.cx.run_until_parked();
    }

    fn message_ids(&self) -> Vec<MessageId> {
        let detail = self
            .backend
            .load_thread_detail(self.thread)
            .expect("a thread");
        let messages = detail.messages.iter();
        messages.map(|message| message.message.id).collect()
    }

    fn brief(&self) -> Value {
        let messages = self.message_ids();
        json!({
            "summary": "Ana and Ben agree on a kickoff.",
            "decisions": [{
                "text": "Meet on Tuesday at 3",
                "message_ids": [messages[0].to_string(), "made-up"],
                "message_indices": [1],
            }],
            "open_questions": [],
            "action_items": [],
        })
    }

    fn toasts(&self) -> Vec<String> {
        let toasts = self
            .workspace
            .read_with(&self.cx, |it, _| it.toast_messages());
        toasts.iter().map(ToString::to_string).collect()
    }

    fn wait_for_toast(&mut self) -> String {
        let workspace = self.workspace.clone();
        eventually(&mut self.cx, "a toast", |cx| {
            workspace.read_with(cx, |it, _| it.toast_messages()).pop()
        })
        .to_string()
    }

    fn search_text(&self) -> String {
        self.workspace.read_with(&self.cx, |it, cx| {
            it.search_input().read(cx).text().to_string()
        })
    }
}

#[gpui::test]
fn a_summary_leads_back_to_the_messages(cx: &mut TestAppContext) {
    let mut app = App::open(cx);
    assert!(app.shows("message-0-closed"));
    app.ai.will([answers(app.brief())]);
    app.click("summarize-conversation");
    app.wait_to_see("summary-source-0");
    assert!(
        !app.shows("summary-source-1"),
        "a made-up source is no source"
    );

    app.click("summary-source-0");
    assert!(app.shows("message-0-open"));
    assert!(app.shows("conversation-summary"), "the summary stays");

    app.click("dismiss-summary");
    assert!(!app.shows("conversation-summary"));
}

#[gpui::test]
fn the_keyboard_closes_the_summary(cx: &mut TestAppContext) {
    let mut app = App::open(cx);
    for key in ["enter", "space"] {
        app.ai.will([answers(app.brief())]);
        app.click("summarize-conversation");
        app.wait_to_see("summary-source-0");
        app.cx.simulate_keystrokes("tab tab");
        press(&mut app.cx, key);
        assert!(!app.shows("conversation-summary"), "{key}");
    }
}

#[gpui::test]
fn the_original_view_has_the_summary_too(cx: &mut TestAppContext) {
    let mut app = App::open(cx);
    prefer(&mut app.cx, |it| {
        it.message_view = MessageView::OriginalHtml
    });
    app.ai.will([answers(app.brief())]);
    app.click("summarize-conversation");
    app.wait_to_see("summary-source-0");
}

/// Everything the brief of [`App`] says, as it is copied.
const WHOLE_BRIEF: &str = "Ana and Ben agree on a kickoff.\n\nDecisions\n• Meet on Tuesday at 3";

impl App {
    fn open_summary(cx: &mut TestAppContext, view: MessageView) -> Self {
        let mut app = App::open(cx);
        prefer(&mut app.cx, |it| it.message_view = view);
        app.ai.will([answers(app.brief())]);
        app.click("summarize-conversation");
        app.wait_to_see("summary-source-0");
        app.cx.executor().advance_clock(StdDuration::from_secs(1));
        app.cx.run_until_parked();
        app
    }

    /// The left edge of a letter of the summary.
    fn letter(&mut self, selector: &'static str, letter: usize) -> Point<Pixels> {
        let text = self.cx.debug_bounds(selector).expect(selector);
        text.origin + point(px(SUMMARY_LETTER * letter as f32 + 1.0), px(6.0))
    }

    fn drag(&mut self, from: Point<Pixels>, to: Point<Pixels>) {
        let none = Modifiers::none();
        self.cx.simulate_mouse_down(from, MouseButton::Left, none);
        self.cx.simulate_mouse_move(to, MouseButton::Left, none);
        self.cx.simulate_mouse_up(to, MouseButton::Left, none);
    }

    fn copied(&mut self) -> String {
        self.cx
            .write_to_clipboard(ClipboardItem::new_string("nothing".to_string()));
        self.cx.simulate_keystrokes("secondary-c");
        let copied = self.cx.read_from_clipboard().and_then(|item| item.text());
        copied.unwrap_or_default()
    }
}

#[gpui::test]
fn the_summary_can_be_selected_and_copied(cx: &mut TestAppContext) {
    for view in [MessageView::Clean, MessageView::OriginalHtml] {
        let mut app = App::open_summary(cx, view);
        let from = app.letter("summary-text-0", 4);
        let to = app.letter("summary-text-0", 11);
        app.drag(from, to);
        assert_eq!(app.copied(), "and Ben", "{view:?}");

        let end = app.letter("summary-text-2", 4);
        app.drag(from, end);
        let across = "and Ben agree on a kickoff.\n\nDecisions\n• Meet";
        assert_eq!(app.copied(), across, "{view:?}");
        app.drag(end, from);
        assert_eq!(app.copied(), across, "{view:?}, upwards");
        app.cx.simulate_keystrokes("secondary-a");
        assert_eq!(app.copied(), WHOLE_BRIEF, "{view:?}");
        let picks = |app: &App| {
            app.workspace
                .read_with(&app.cx, |it, _| it.is_multi_selecting())
        };
        assert!(!picks(&app), "the list keeps out of it");

        app.cx.simulate_keystrokes("escape");
        assert_eq!(app.copied(), "nothing", "{view:?}");
        app.click("summary-source-0");
        assert!(
            app.shows("conversation-summary"),
            "the source got its click"
        );
        app.drag(from, to);
        app.click("dismiss-summary");
        assert!(!app.shows("conversation-summary"), "{view:?}");
        assert_eq!(app.copied(), "nothing", "{view:?}");
        app.cx.update(|window, _| window.remove_window());
    }
}

/// The page has a selection of its own, and Copy belongs to what has the keyboard.
#[cfg(target_os = "macos")]
#[gpui::test]
fn the_page_copies_its_own_text(cx: &mut TestAppContext) {
    let mut app = App::open_summary(cx, MessageView::OriginalHtml);
    let from = app.letter("summary-text-0", 4);
    let to = app.letter("summary-text-0", 11);
    app.drag(from, to);
    app.cx.update(|window, cx| {
        let page = WindowWebViewRegistry::slot_for_window(window.window_handle(), cx);
        let page = page.expect("the page").focus_handle(cx);
        page.focus(window, cx);
    });
    assert_eq!(app.copied(), "nothing");
    app.drag(from, to);
    assert_eq!(app.copied(), "and Ben", "the keyboard is back");
}

#[gpui::test]
fn a_double_click_takes_a_word_of_the_summary(cx: &mut TestAppContext) {
    let mut app = App::open_summary(cx, MessageView::OriginalHtml);
    let position = app.letter("summary-text-2", 10);
    for click_count in 1..=2 {
        app.cx.simulate_event(MouseDownEvent {
            button: MouseButton::Left,
            position,
            modifiers: Modifiers::none(),
            click_count,
            first_mouse: false,
        });
        app.cx.simulate_event(MouseUpEvent {
            button: MouseButton::Left,
            position,
            modifiers: Modifiers::none(),
            click_count,
        });
    }
    assert_eq!(app.copied(), "Tuesday");
}

/// A long summary scrolls above a message without a design, and what is scrolled away lies behind
/// the text of the message.
#[cfg(target_os = "macos")]
#[gpui::test]
fn hidden_lines_of_the_summary_take_no_clicks(cx: &mut TestAppContext) {
    let mailbox = Mailbox::open();
    let now = Utc::now();
    mailbox.deliver_conversation(vec![
        Letter {
            html: "<p>Shall we meet?</p>",
            sent_at: now - Duration::hours(1),
            ..Letter::default()
        },
        Letter {
            plain_text: Some("Works for me."),
            sent_at: now,
            ..Letter::default()
        },
    ]);
    let ai = FakeAi::default();
    let backend = ai.backend(&mailbox, ai_on(), cx);
    let (_, cx) = open_workspace(backend, cx);
    cx.simulate_resize(size(px(1500.0), px(1000.0)));
    let points: Vec<Value> = (0..60)
        .map(|index| json!({ "text": format!("Point {index}"), "message_ids": [], "message_indices": [] }))
        .collect();
    ai.will([answers(json!({
        "summary": "Long",
        "decisions": points,
        "open_questions": [],
        "action_items": [],
    }))]);
    click(cx, "summarize-conversation");
    let mut window = cx.clone();
    eventually(cx, "the summary", |_| {
        shows(&mut window, "summary-text-0").then_some(())
    });
    let text = cx.debug_bounds("body-text-0").expect("the message");
    let hidden = cx.debug_bounds("summary-text-40").expect("a line far down");
    assert!(
        hidden.top() > text.top(),
        "the summary is longer than its place"
    );
    let x = hidden.center().x;
    assert!(text.left() < x && x < text.right());
    for y in [2.0, 7.0, 12.0, 17.0] {
        for click_count in 1..=3 {
            let position = point(x, text.top() + px(y));
            cx.simulate_event(MouseDownEvent {
                button: MouseButton::Left,
                position,
                modifiers: Modifiers::none(),
                click_count,
                first_mouse: false,
            });
            cx.simulate_mouse_up(position, MouseButton::Left, Modifiers::none());
        }
        cx.simulate_keystrokes("secondary-c");
        let copied = cx.read_from_clipboard().and_then(|item| item.text());
        assert_eq!(copied.as_deref(), Some("Works for me."), "{y}");
    }
}

#[gpui::test]
fn another_conversation_ends_the_summary(cx: &mut TestAppContext) {
    let mut app = App::open(cx);
    app.ai.will([Script::Hangs]);
    app.click("summarize-conversation");
    assert!(app.shows("conversation-summary"));
    let ai = app.ai.clone();
    eventually(&mut app.cx, "the request", |_| {
        (ai.hanging() == 1).then_some(())
    });

    app.cx.simulate_keystrokes("j");
    assert!(!app.shows("conversation-summary"));
    eventually(&mut app.cx, "its end", |_| {
        (ai.given_up() == 1).then_some(())
    });
}

#[gpui::test]
fn a_new_language_ends_a_summary_in_the_old_one(cx: &mut TestAppContext) {
    let mut app = App::open(cx);
    app.ai.will([answers(app.brief())]);
    app.click("summarize-conversation");
    app.wait_to_see("summary-source-0");
    app.set(AiSettings {
        nl_search: false,
        ..ai_on()
    });
    assert!(app.shows("summary-source-0"), "another choice keeps it");

    app.set(AiSettings {
        output_language: AiOutputLanguage::Korean,
        ..ai_on()
    });
    assert!(!app.shows("conversation-summary"));
    app.ai.will([answers(app.brief())]);
    app.click("summarize-conversation");
    app.wait_to_see("summary-source-0");
    assert!(app.ai.last_system().contains("in Korean"));
}

#[gpui::test]
fn a_failed_summary_can_be_tried_again(cx: &mut TestAppContext) {
    let mut app = App::open(cx);
    app.ai.will([says("I would rather not.")]);
    app.click("summarize-conversation");
    app.wait_to_see("summary-problem");
    app.ai.will([answers(app.brief())]);
    app.click("retry-summary");
    app.wait_to_see("summary-source-0");
    assert!(!app.shows("summary-problem"));
}

#[gpui::test]
fn an_event_from_a_message_opens_filled_in(cx: &mut TestAppContext) {
    let mut app = App::open(cx);
    let start = (Utc::now() + Duration::days(3)).format("%Y-%m-%dT15:00:00+00:00");
    app.ai.will([answers(json!({
        "found": true,
        "title": "Kickoff",
        "start": start.to_string(),
        "end": null,
        "all_day": false,
        "location": null,
        "conference_url": "https://meet.example.com/abc",
        "attendees": ["me@acme.dev", "Ana <ana@acme.dev>"],
        "confidence": 0.9,
        "source_quote": "meet on Tuesday at 3",
    }))]);
    app.click("extract-event");
    eventually(&mut app.cx, "the editor", |cx| {
        (windows_of::<EventEditorWindow>(cx).len() == 1).then_some(())
    });
    let events = |app: &App| {
        let now = Utc::now();
        let days = now..now + Duration::days(10);
        app.backend
            .list_calendar_occurrences(days.start, days.end, true)
    };
    assert!(events(&app).is_empty(), "it waits for the user");

    let mut editor = front(&mut app.cx);
    editor.simulate_keystrokes("secondary-enter");
    editor.run_until_parked();
    let saved = events(&app);
    assert_eq!(saved.len(), 1);
    assert_eq!(saved[0].summary, "Kickoff");
    assert_eq!(
        saved[0]
            .start_utc
            .format("%Y-%m-%dT%H:%M:%S+00:00")
            .to_string(),
        start.to_string()
    );
    assert_eq!(saved[0].end_utc - saved[0].start_utc, Duration::hours(1));
    assert_eq!(
        saved[0].location.as_deref(),
        Some("https://meet.example.com/abc")
    );
    let guests = pigeon_core::recurrence::guests_of(&saved[0].attendees);
    let guests: Vec<&str> = guests.iter().map(|guest| guest.email.as_str()).collect();
    assert_eq!(guests, ["ana@acme.dev"], "nobody invites themselves");
}

/// "Tomorrow" is a day after the message was sent, where the user is.
#[gpui::test]
fn an_event_is_looked_for_in_the_time_zone_of_the_user(cx: &mut TestAppContext) {
    let mailbox = Mailbox::open();
    let sent_at = "2026-03-02T20:30:00Z".parse().expect("a time");
    mailbox.deliver(Letter {
        html: "<p>Lunch tomorrow at noon?</p>",
        sent_at,
        ..Letter::default()
    });
    let ai = FakeAi::default();
    let seoul = pigeon_core::ical::Tz::Asia__Seoul;
    let backend = ai.backend_with(&mailbox, ai_on(), |it| it.with_display_timezone(seoul), cx);
    let (_, cx) = open_workspace(backend, cx);
    cx.simulate_resize(size(px(1500.0), px(1000.0)));
    ai.will([answers(json!({ "found": false }))]);
    click(cx, "extract-event");
    eventually(cx, "the request", |_| (ai.calls() == 1).then_some(()));
    let prompt = ai.last_prompt();
    assert!(prompt.contains("2026-03-03T05:30:00+09:00"), "{prompt}");
    assert!(prompt.contains("User timezone: Asia/Seoul"), "{prompt}");
}

#[gpui::test]
fn a_locked_keychain_is_explained_in_plain_words(cx: &mut TestAppContext) {
    let mut app = App::open(cx);
    let settings = AiSettings {
        provider: AiProviderConfig::anthropic("claude"),
        ..ai_on()
    };
    app.set(settings);
    let key = ai_credential_key("anthropic").expect("a name");
    let vault = app.mailbox.store.vault();
    vault.set_secret(&key, &[0xff]).expect("an unreadable key");
    app.click("extract-event");
    assert_eq!(
        app.wait_for_toast(),
        format!("Pigeon couldn't read the {VAULT}. {UNLOCK_IT} and try again.")
    );
}

#[gpui::test]
fn a_message_without_an_event_opens_nothing(cx: &mut TestAppContext) {
    let mut app = App::open(cx);
    app.ai.will([answers(json!({ "found": false }))]);
    app.click("extract-event");
    assert_eq!(app.wait_for_toast(), "AI found no event in this message");
    assert!(windows_of::<EventEditorWindow>(&mut app.cx).is_empty());
}

/// The menu of a message asks about that message, not about the newest one.
#[gpui::test]
fn the_message_menu_looks_at_its_own_message(cx: &mut TestAppContext) {
    let mut app = App::open(cx);
    app.ai.will([answers(json!({ "found": false }))]);
    let first = app.cx.debug_bounds("message-0-closed").expect("a message");
    app.cx
        .simulate_mouse_down(first.center(), gpui::MouseButton::Right, Default::default());
    app.cx.run_until_parked();
    let labels = app
        .workspace
        .read_with(&app.cx, |it, _| it.open_menu_labels());
    let labels = labels.expect("a menu");
    let index = labels
        .iter()
        .position(|it| it == "Extract Event")
        .expect("the entry");
    app.cx
        .simulate_keystrokes(&vec!["down"; index + 1].join(" "));
    app.cx.simulate_keystrokes("enter");
    app.wait_for_toast();
    assert!(app.ai.last_prompt().contains("Shall we meet on Tuesday"));
}

#[gpui::test]
fn a_phrase_becomes_a_filter_that_the_user_sees(cx: &mut TestAppContext) {
    let mut app = App::open(cx);
    app.cx.simulate_keystrokes("secondary-f");
    app.cx.simulate_input("the bill from billing");
    app.ai.will([answers(
        json!({ "from": ["Billing"], "subject": ["Invoice"] }),
    )]);
    app.click("ai-search");
    let workspace = app.workspace.clone();
    eventually(&mut app.cx, "the filter", |cx| {
        let text = workspace.read_with(cx, |it, cx| it.search_input().read(cx).text().to_string());
        (text == "from:Billing subject:Invoice").then_some(())
    });
    let subjects = |app: &App| -> Vec<String> {
        app.workspace.read_with(&app.cx, |it, _| {
            it.threads().iter().map(|it| it.subject.clone()).collect()
        })
    };
    assert_eq!(subjects(&app), ["Invoice 7"]);

    app.cx.simulate_keystrokes("secondary-z");
    assert_eq!(app.search_text(), "the bill from billing");
}

#[gpui::test]
fn the_keyboard_reaches_ai_search_and_the_summary(cx: &mut TestAppContext) {
    let mut app = App::open(cx);
    app.cx.simulate_keystrokes("secondary-f");
    app.cx.simulate_input("bill");
    app.ai.will([Script::Hangs]);
    app.cx.simulate_keystrokes("tab enter");
    let ai = app.ai.clone();
    eventually(&mut app.cx, "the search", |_| {
        (ai.hanging() == 1).then_some(())
    });

    app.cx.simulate_keystrokes("escape");
    app.ai.will([Script::Hangs]);
    app.cx.simulate_keystrokes("tab enter");
    eventually(&mut app.cx, "the summary", |_| {
        (ai.calls() == 2).then_some(())
    });
    assert!(app.shows("conversation-summary"));
}

#[gpui::test]
fn typing_on_ends_the_search_for_a_filter(cx: &mut TestAppContext) {
    let mut app = App::open(cx);
    app.cx.simulate_keystrokes("secondary-f");
    app.cx.simulate_input("bill");
    app.ai.will([Script::Hangs]);
    app.click("ai-search");
    let ai = app.ai.clone();
    eventually(&mut app.cx, "the request", |_| {
        (ai.hanging() == 1).then_some(())
    });
    app.cx.simulate_input("ing");
    eventually(&mut app.cx, "its end", |_| {
        (ai.given_up() == 1).then_some(())
    });
    assert_eq!(app.search_text(), "billing");
    assert_eq!(app.toasts(), [""; 0]);
}

struct Writing {
    app: App,
    composer: Entity<Composer>,
    cx: VisualTestContext,
}

impl Writing {
    /// A reply to the open conversation, with some text.
    fn reply(text: &str, cx: &mut TestAppContext) -> Self {
        let mut app = App::open(cx);
        app.cx.simulate_keystrokes("r");
        let composer = composer(&mut app.cx).expect("a composer");
        let mut cx = front(&mut app.cx);
        cx.update(|window, cx| {
            let body = composer.read(cx).body().clone();
            body.focus_handle(cx).focus(window, cx);
        });
        cx.simulate_input(text);
        Self { app, composer, cx }
    }

    fn body(&self) -> String {
        self.composer.read_with(&self.cx, |it, cx| it.body_text(cx))
    }

    /// Runs an entry of the menu by its place in there.
    fn choose(&mut self, entry: usize) {
        click(&mut self.cx, "composer-assist");
        self.cx.simulate_keystrokes(&vec!["down"; entry].join(" "));
        self.cx.simulate_keystrokes("enter");
    }

    fn wait_for_body(&mut self, expected: &str) {
        let composer = self.composer.clone();
        eventually(&mut self.cx, expected, |cx| {
            (composer.read_with(cx, |it, cx| it.body_text(cx)) == expected).then_some(())
        });
    }
}

const DRAFT_REPLY: usize = 1;
const SHORTEN: usize = 2;
const TRANSLATE: usize = 6;

#[gpui::test]
fn notes_become_a_reply_and_undo_brings_them_back(cx: &mut TestAppContext) {
    let mut writing = Writing::reply("yes, bring slides", cx);
    let reply = json!({ "subject": null, "body": "Yes, that works. Please bring the slides." });
    writing.app.ai.will([answers(reply)]);
    writing.choose(DRAFT_REPLY);
    writing.wait_for_body("Yes, that works. Please bring the slides.");
    let prompt = writing.app.ai.last_prompt();
    assert!(prompt.contains("yes, bring slides") && prompt.contains("Works for me."));

    writing.cx.simulate_keystrokes("secondary-z");
    assert_eq!(writing.body(), "yes, bring slides");
}

/// The user wrote last, but answers what the other person wrote.
#[gpui::test]
fn a_reply_answers_the_other_person(cx: &mut TestAppContext) {
    let mailbox = Mailbox::open();
    let now = Utc::now();
    mailbox.deliver_conversation(vec![
        Letter {
            subject: "Budget",
            html: "<p>Can you send the budget?</p>",
            sent_at: now - Duration::hours(1),
            ..Letter::default()
        },
        Letter {
            subject: "Re: Budget",
            from: "Me",
            from_address: "me@acme.dev",
            html: "<p>I will look for it.</p>",
            sent_at: now,
            ..Letter::default()
        },
    ]);
    let ai = FakeAi::default();
    let backend = ai.backend(&mailbox, ai_on(), cx);
    let (_, cx) = open_workspace(backend, cx);
    cx.simulate_keystrokes("r");
    let mut message = front(cx);
    ai.will([Script::Hangs]);
    click(&mut message, "composer-assist");
    message.simulate_keystrokes("down enter");
    eventually(cx, "the request", |_| (ai.calls() == 1).then_some(()));
    let prompt = ai.last_prompt();
    for expected in [
        "Reply target sender: Alice <sender@example.com>",
        "Reply target message:\nCan you send the budget?",
        "[From you] Me <me@acme.dev>",
    ] {
        assert!(prompt.contains(expected), "{expected} in {prompt}");
    }
}

#[gpui::test]
fn only_the_selected_text_is_rewritten(cx: &mut TestAppContext) {
    let mut writing = Writing::reply("Keep this. Make that much shorter.", cx);
    let selected = [keys::SELECT_WORD_LEFT; 4].join(" ");
    writing.cx.simulate_keystrokes(&selected);
    writing.app.ai.will([says("Trim that.")]);
    writing.choose(SHORTEN);
    writing.wait_for_body("Keep this. Trim that.");
    let prompt = writing.app.ai.last_prompt();
    assert!(
        prompt.contains("Selected text:\nMake that much shorter.\n"),
        "{prompt}"
    );
}

#[gpui::test]
fn a_translation_asks_for_the_language(cx: &mut TestAppContext) {
    let mut writing = Writing::reply("Good morning", cx);
    writing.app.ai.will([says("좋은 아침입니다")]);
    click(&mut writing.cx, "composer-assist");
    writing
        .cx
        .simulate_keystrokes(&["down"; TRANSLATE].join(" "));
    writing.cx.simulate_keystrokes("enter");
    assert_eq!(writing.app.ai.calls(), 0, "it asks which one first");
    writing.cx.simulate_keystrokes("down down enter");
    writing.wait_for_body("좋은 아침입니다");
    assert!(writing.app.ai.last_prompt().contains("into Korean"));
}

#[gpui::test]
fn text_that_changed_meanwhile_is_never_replaced(cx: &mut TestAppContext) {
    let mut writing = Writing::reply("First", cx);
    let gate = writing.app.ai.will_say_later("Second");
    writing.choose(SHORTEN);
    let ai = writing.app.ai.clone();
    eventually(&mut writing.cx, "the request", |_| {
        (ai.calls() == 1).then_some(())
    });
    writing.cx.simulate_keystrokes(keys::LINE_START);
    writing.cx.simulate_input("My ");
    gate.open();
    let composer = writing.composer.clone();
    eventually(&mut writing.cx, "a word about it", |cx| {
        composer.read_with(cx, |it, _| it.error().cloned())
    });
    assert_eq!(writing.body(), "My First");
}

#[gpui::test]
fn a_rewrite_can_be_cancelled(cx: &mut TestAppContext) {
    let mut writing = Writing::reply("First", cx);
    writing.app.ai.will([Script::Hangs]);
    writing.choose(SHORTEN);
    let ai = writing.app.ai.clone();
    eventually(&mut writing.cx, "the request", |_| {
        (ai.hanging() == 1).then_some(())
    });
    click(&mut writing.cx, "composer-assist-cancel");
    eventually(&mut writing.cx, "its end", |_| {
        (ai.given_up() == 1).then_some(())
    });
    writing.cx.simulate_input("!");
    assert_eq!(writing.body(), "First!", "the keyboard is back in the text");
}

/// The signature is the user's own and stays below whatever AI writes.
#[gpui::test]
fn a_signature_is_left_alone(cx: &mut TestAppContext) {
    let mut app = App::open(cx);
    let signature = pigeon_core::model::SignatureTemplate::new("Work", "Best, Min", false);
    let id = app
        .backend
        .upsert_signature_template(signature)
        .expect("save")
        .id;
    let account = app.mailbox.account_id;
    app.backend
        .set_account_default_signatures(account, None, Some(id))
        .expect("choose");
    let templates = app.backend.signature_templates();
    prefer(&mut app.cx, move |it| {
        it.signature_templates = templates.clone()
    });
    app.cx.simulate_keystrokes("r");
    let composer = composer(&mut app.cx).expect("a composer");
    let mut cx = front(&mut app.cx);
    cx.simulate_input("hello there");
    app.ai.will([says("Hello.")]);
    let mut writing = Writing { app, composer, cx };
    writing.choose(SHORTEN);
    writing.wait_for_body("Hello.\n\nBest, Min");
    assert!(!writing.app.ai.last_prompt().contains("Best, Min"));
}
