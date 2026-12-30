//! The original message that a reply takes along.

mod support;

use std::sync::Arc;

use chrono::{DateTime, Utc};
use gpui::{TestAppContext, VisualTestContext};
use pigeon_core::mime::{ParsedMimeMessage, parse_mime_message};
use pigeon_core::model::{EmailAddress, ThreadId};
use pigeon_ui::composer::draft_from_saved_message;
use pigeon_ui::{ComposerDraftPayload, MailUiBackend, SqliteMailUiBackend};
use support::{Letter, Mailbox, composer, front, open_workspace};

const HEADER: &str = "-----Original Message-----\n\
    From: Alice <alice@example.com>\n\
    Date: 2026-12-30 09:12 UTC\n\
    To: Bo <bo@example.com>, me@acme.dev\n\
    Cc: Cy <cy@example.com>\n\
    Subject: Q&A <draft>";

struct Reply {
    _mailbox: Mailbox,
    backend: Arc<SqliteMailUiBackend>,
    thread: ThreadId,
    cx: VisualTestContext,
}

fn address(name: Option<&str>, email: &str) -> EmailAddress {
    EmailAddress {
        name: name.map(str::to_string),
        email: email.to_string(),
    }
}

impl Reply {
    fn to(letter: Letter, cx: &mut TestAppContext) -> Self {
        let mailbox = Mailbox::open();
        let thread = mailbox.deliver(letter);
        let backend = mailbox.backend(cx);
        let (_, cx) = open_workspace(backend.clone(), cx);
        Self {
            _mailbox: mailbox,
            backend,
            thread,
            cx: cx.clone(),
        }
    }

    /// Writes `text`, closes the composer, and returns the draft as other mail apps see it.
    fn save(&mut self, key: &str, text: &str) -> ParsedMimeMessage {
        self.cx.simulate_keystrokes(key);
        front(&mut self.cx).simulate_input(text);
        front(&mut self.cx).simulate_keystrokes("escape");
        self.cx.run_until_parked();
        assert!(composer(&mut self.cx).is_none(), "the draft is saved");
        let detail = self.backend.load_thread_detail(self.thread);
        let detail = detail.expect("a conversation");
        let mut messages = detail.messages.iter().rev();
        let draft = messages.find(|it| it.message.is_draft).expect("a draft");
        let raw = self.backend.load_raw_message(draft.message.id);
        parse_mime_message(&raw.expect("read")).expect("a message")
    }

    fn reopened(&self) -> ComposerDraftPayload {
        let detail = self.backend.load_thread_detail(self.thread);
        let detail = detail.expect("a conversation");
        let draft = draft_from_saved_message(&detail, self.backend.as_ref());
        draft.expect("readable").expect("a draft")
    }
}

fn letter() -> Letter<'static> {
    Letter {
        subject: "Q&A <draft>",
        from: "Alice",
        from_address: "alice@example.com",
        to: vec![
            address(Some("Bo"), "bo@example.com"),
            address(None, "me@acme.dev"),
        ],
        cc: vec![address(Some("Cy"), "cy@example.com")],
        html: "<p>Shall we meet?</p>",
        sent_at: "2026-12-30T09:12:00Z"
            .parse::<DateTime<Utc>>()
            .expect("a time"),
        ..Letter::default()
    }
}

/// Lines without the marks of a quote.
fn unquoted(text: &str) -> String {
    let lines = text.lines().map(|line| line.trim_start_matches(['>', ' ']));
    lines.collect::<Vec<_>>().join("\n")
}

#[gpui::test]
fn a_reply_says_who_the_original_went_to(cx: &mut TestAppContext) {
    for key in ["r", "a"] {
        let mut reply = Reply::to(letter(), cx);
        let draft = reply.save(key, "Yes");
        let plain = unquoted(&draft.text_plain.expect("plain text").replace("\r\n", "\n"));
        let quote = format!("{HEADER}\n\nShall we meet?");
        assert!(plain.contains(&quote), "{key}: {plain}");
        assert_eq!(plain.matches("Original Message").count(), 1, "{key}");

        let html = draft.text_html.expect("HTML");
        let header = html.find("Original Message").expect("the header");
        let body = html.find("Shall we meet?").expect("the original");
        assert!(header < body, "{key}");
        for line in [
            "From: Alice &lt;alice@example.com&gt;",
            "To: Bo &lt;bo@example.com&gt;, me@acme.dev",
            "Cc: Cy &lt;cy@example.com&gt;",
            "Subject: Q&amp;A &lt;draft&gt;",
        ] {
            assert!(html[header..body].contains(line), "{key}: {line} in {html}");
        }

        let reopened = reply.reopened();
        assert_eq!(reopened.markdown_body, "Yes", "{key}");
        assert!(reopened.quoted_context.expect("a quote").include_in_send);
        reply.cx.update(|window, _| window.remove_window());
    }
}

#[gpui::test]
fn a_header_only_names_what_there_is(cx: &mut TestAppContext) {
    let alone = Letter {
        cc: Vec::new(),
        plain_text: Some("Only words"),
        ..letter()
    };
    let mut reply = Reply::to(alone, cx);
    let draft = reply.save("r", "Yes");
    let plain = unquoted(&draft.text_plain.expect("plain text").replace("\r\n", "\n"));
    assert!(plain.contains("me@acme.dev\nSubject: Q&A <draft>\n\nOnly words"));
    assert!(!plain.contains("Cc:"));
}

#[gpui::test]
fn the_preview_shows_the_header_above_the_original(cx: &mut TestAppContext) {
    let mut reply = Reply::to(letter(), cx);
    reply.cx.simulate_keystrokes("r");
    let composer = composer(&mut reply.cx).expect("a composer");
    front(&mut reply.cx).simulate_keystrokes("secondary-shift-p");
    let shown = composer.read_with(&reply.cx, |composer, _| {
        format!("{:?}", composer.preview().expect("a preview").blocks)
    });
    let places = [
        "From: Alice <alice@example.com>",
        "To: Bo <bo@example.com>, me@acme.dev",
        "Cc: Cy <cy@example.com>",
        "Subject: Q&A <draft>",
        "Shall we meet?",
    ]
    .map(|text| {
        shown
            .find(text)
            .unwrap_or_else(|| panic!("{text} in {shown}"))
    });
    assert!(places.is_sorted(), "{shown}");
}

/// Pigeon 0.3.0 saved drafts without the header.
#[gpui::test]
fn an_older_draft_still_gives_its_text_back(cx: &mut TestAppContext) {
    let mut reply = Reply::to(letter(), cx);
    reply.save("r", "Yes");
    let mut draft = reply.reopened();
    let quote = draft.quoted_context.as_mut().expect("a quote");
    quote.original_plain = "Shall we meet?".to_string();
    quote.original_html = Some("<p>Shall we meet?</p>".to_string());
    reply.backend.save_draft(draft).expect("save");

    let reopened = reply.reopened();
    assert_eq!(reopened.markdown_body, "Yes");
    let quote = reopened.quoted_context.expect("a quote");
    assert!(quote.include_in_send);
    assert!(quote.original_plain.starts_with(HEADER), "it gets one now");
}
