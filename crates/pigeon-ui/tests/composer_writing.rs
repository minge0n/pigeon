mod support;

use std::sync::Arc;
use std::time::Duration;

use chrono::Utc;
use gpui::{
    ClipboardItem, Entity, ExternalPaths, FileDropEvent, Image, ImageFormat, Modifiers,
    TestAppContext, VisualTestContext, point, px,
};
use pigeon_core::email_ast::{EmailBlock, InlineSpan};
use pigeon_core::mime::parse_mime_message;
use pigeon_core::model::{AttachmentId, AttachmentMeta, DirtyEvent, OutboxOp, ThreadSummary};
use pigeon_ui::attachment_files::MAX_TOTAL_ATTACHMENT_BYTES;
use pigeon_ui::composer::{
    AUTOSAVE_DELAY, Composer, ComposerPane, DraftStatus, draft_from_saved_message,
};
use pigeon_ui::webview::{MailtoTarget, parse_mailto_url};
use pigeon_ui::{
    InMemoryDemoBackend, LaunchOptions, MailUiBackend, MailboxScope, PigeonWorkspace, Preferences,
    ThreadListQuery,
};
use support::Mailbox;
use support::keys;
use unicode_normalization::UnicodeNormalization;

struct Harness<'a> {
    backend: Arc<InMemoryDemoBackend>,
    workspace: Entity<PigeonWorkspace>,
    cx: &'a mut VisualTestContext,
}

fn open_demo(cx: &mut TestAppContext) -> Harness<'_> {
    cx.update(|cx| pigeon_ui::register_ui(cx).expect("register Pigeon UI"));
    let backend = Arc::new(InMemoryDemoBackend::seeded());
    let ui_backend = backend.clone();
    let (workspace, cx) = cx.add_window_view(|window, cx| {
        PigeonWorkspace::new(ui_backend, LaunchOptions::default(), window, cx)
    });
    cx.run_until_parked();
    Harness {
        backend,
        workspace,
        cx,
    }
}

impl Harness<'_> {
    fn front(&mut self) -> VisualTestContext {
        support::front(self.cx)
    }

    fn composer(&mut self) -> Entity<Composer> {
        support::composer(self.cx).expect("composer open")
    }

    fn is_composing(&mut self) -> bool {
        support::composer(self.cx).is_some()
    }

    fn body(&mut self) -> String {
        self.composer()
            .read_with(self.cx, |composer, cx| composer.body_text(cx))
    }

    /// Opens a new message to one valid recipient, with the caret in the message text.
    fn start_message(&mut self, subject: &str) {
        self.front().simulate_keystrokes("secondary-n");
        self.front().simulate_input("minji@example.com");
        self.front().simulate_keystrokes("tab");
        self.front().simulate_input(subject);
        self.front().simulate_keystrokes("tab");
    }

    fn drafts(&self) -> Vec<ThreadSummary> {
        self.backend.list_threads(&ThreadListQuery {
            scope: MailboxScope::UnifiedDrafts,
            ..ThreadListQuery::default()
        })
    }

    fn drafts_titled(&self, subject: &str) -> usize {
        let drafts = self.drafts();
        let titled = drafts.iter().filter(|draft| draft.subject == subject);
        titled.count()
    }

    fn wait(&mut self, duration: Duration) {
        self.cx.executor().advance_clock(duration);
        self.cx.run_until_parked();
    }

    fn error(&mut self) -> Option<String> {
        self.composer().read_with(self.cx, |composer, _| {
            composer.error().map(ToString::to_string)
        })
    }

    fn click(&mut self, selector: &'static str) {
        let bounds = self.front().debug_bounds(selector).expect(selector);
        self.front()
            .simulate_click(bounds.center(), Modifiers::none());
    }
}

#[gpui::test]
async fn formatting_keys_edit_the_message_and_undo_in_one_step(cx: &mut TestAppContext) {
    let mut app = open_demo(cx);
    app.start_message("Plan");
    app.front().simulate_input("lunch");
    app.front().simulate_keystrokes(keys::SELECT_WORD_LEFT);
    app.front().simulate_keystrokes("secondary-b");
    assert_eq!(app.body(), "**lunch**");
    app.front().simulate_keystrokes("secondary-i");
    assert_eq!(app.body(), "***lunch***");
    app.front()
        .simulate_keystrokes("secondary-b secondary-shift-x");
    assert_eq!(app.body(), "*~~lunch~~*");
    app.front()
        .simulate_keystrokes("secondary-z secondary-z secondary-z secondary-z");
    assert_eq!(app.body(), "lunch");

    app.front()
        .simulate_keystrokes("secondary-e secondary-` secondary-shift-k");
    assert_eq!(app.body(), "[lunch](url)");
    app.front().simulate_input("https://pigeon.dev");
    assert_eq!(app.body(), "[lunch](https://pigeon.dev)", "url is selected");

    app.front().simulate_keystrokes("secondary-a backspace");
    app.front().simulate_input("one");
    app.front().simulate_keystrokes("secondary-* enter");
    app.front().simulate_input("two");
    app.front().simulate_keystrokes("tab");
    assert_eq!(app.body(), "- one\n  - two");
    app.front()
        .simulate_keystrokes("shift-tab secondary-a secondary-&");
    assert_eq!(app.body(), "1. one\n2. two");
    app.front().simulate_keystrokes("secondary-a secondary->");
    assert_eq!(app.body(), "> 1. one\n> 2. two");

    app.front().simulate_keystrokes("secondary-a");
    app.front().simulate_input("bold");
    app.front().simulate_keystrokes("secondary-a");
    let strip = app
        .front()
        .debug_bounds("composer-format-strip")
        .expect("format buttons");
    let bold_button = strip.origin + point(px(27.0), px(21.0));
    app.front().simulate_click(bold_button, Modifiers::none());
    app.front().simulate_input("er");
    assert_eq!(app.body(), "**er**", "the message keeps the focus");
}

#[gpui::test]
async fn preview_shows_the_rendered_message_and_escape_returns_to_writing(cx: &mut TestAppContext) {
    let mut app = open_demo(cx);
    app.start_message("Plan");
    app.front()
        .simulate_input("**안녕**\nBest\n\n| a | b |\n| - | - |\n| 1 | 2 |");
    app.front().simulate_keystrokes("secondary-shift-p");

    app.composer().read_with(app.cx, |composer, _| {
        assert_eq!(composer.pane(), ComposerPane::Preview);
        let blocks = &composer.preview().expect("rendered message").blocks;
        assert!(blocks.iter().any(|block| matches!(
            block,
            EmailBlock::Paragraph { spans } if spans.iter().any(|span| matches!(
                span,
                InlineSpan::Text { text, style } if text == "안녕" && style.bold
            ))
        )));
        assert!(blocks.iter().any(|block| matches!(
            block,
            EmailBlock::SimpleTable { headers, rows }
                if headers == &["a", "b"] && rows == &[["1", "2"]]
        )));
    });
    assert!(app.front().debug_bounds("composer-preview-body").is_some());

    app.front().simulate_keystrokes("secondary-b escape");
    assert!(app.is_composing(), "escape only leaves the preview");
    app.front().simulate_input("!");
    assert!(app.body().ends_with("| 1 | 2 |!"), "the caret did not move");
}

#[gpui::test]
async fn attached_files_reach_the_sent_message_and_huge_ones_are_refused(cx: &mut TestAppContext) {
    let mut app = open_demo(cx);
    let dir = tempfile::tempdir().expect("tempdir");
    let report = dir.path().join("보고서.pdf");
    std::fs::write(&report, b"%PDF-1.7 report").expect("write");
    let huge = dir.path().join("video.mov");
    std::fs::File::create(&huge)
        .and_then(|file| file.set_len(MAX_TOTAL_ATTACHMENT_BYTES + 1))
        .expect("sparse file");

    app.start_message("Report");
    app.front().simulate_keystrokes("secondary-shift-u");
    app.front().simulate_path_prompt_response(|options| {
        assert!(options.files && options.multiple && !options.directories);
        Some(vec![report, huge])
    });
    app.cx.run_until_parked();

    let error = app.error().expect("the video is refused");
    assert!(error.contains("video.mov") && error.contains("25 MB"));
    app.composer().read_with(app.cx, |composer, _| {
        assert_eq!(composer.attachment_names(), ["보고서.pdf"]);
    });

    app.front().simulate_keystrokes("secondary-enter");
    assert!(!app.is_composing());
    app.backend.flush_all_holds_on_quit().expect("send now");
    let sent = app.backend.sent_messages();
    let parsed = parse_mime_message(&sent[0].raw_rfc5322).expect("valid MIME");
    assert_eq!(parsed.attachments.len(), 1);
    assert_eq!(parsed.attachments[0].filename, "보고서.pdf");
    assert_eq!(parsed.attachments[0].mime_type, "application/pdf");
    assert_eq!(parsed.attachments[0].bytes, b"%PDF-1.7 report");
}

#[gpui::test]
async fn an_error_is_shown_in_full_above_the_buttons(cx: &mut TestAppContext) {
    let mut app = open_demo(cx);
    let dir = tempfile::tempdir().expect("tempdir");
    let huge = dir
        .path()
        .join(format!("{}.mov", "holiday video ".repeat(15)));
    std::fs::File::create(&huge)
        .and_then(|file| file.set_len(MAX_TOTAL_ATTACHMENT_BYTES + 1))
        .expect("sparse file");
    app.start_message("Video");
    app.front().simulate_keystrokes("secondary-shift-u");
    app.front()
        .simulate_path_prompt_response(|_| Some(vec![huge]));
    app.cx.run_until_parked();

    let error = app.front().debug_bounds("composer-error").expect("the row");
    let discard = app
        .front()
        .debug_bounds("composer-discard")
        .expect("discard");
    let composer = app.front().debug_bounds("composer").expect("composer");
    assert_eq!(error.size.width, composer.size.width);
    assert!(error.size.height > px(50.0), "a long error wraps");
    assert!(error.bottom() <= discard.top());
}

#[gpui::test]
async fn dropped_files_and_pasted_images_attach_too(cx: &mut TestAppContext) {
    let mut app = open_demo(cx);
    let dir = tempfile::tempdir().expect("tempdir");
    let notes = dir.path().join("notes.txt");
    std::fs::write(&notes, b"notes").expect("write");
    app.start_message("Files");

    let position = app
        .front()
        .debug_bounds("composer")
        .expect("composer")
        .center();
    app.front().simulate_event(FileDropEvent::Entered {
        position,
        paths: ExternalPaths(vec![notes].into()),
    });
    app.front()
        .simulate_event(FileDropEvent::Submit { position });
    let image = Image::from_bytes(ImageFormat::Png, b"png".to_vec());
    app.cx.write_to_clipboard(ClipboardItem::new_image(&image));
    app.front().simulate_keystrokes("secondary-v");
    app.composer().read_with(app.cx, |composer, cx| {
        assert_eq!(
            composer.attachment_names(),
            ["notes.txt", "Pasted image.png"]
        );
        assert_eq!(composer.body_text(cx), "");
    });
}

#[gpui::test]
async fn an_incomplete_address_is_flagged_at_once_and_blocks_sending(cx: &mut TestAppContext) {
    let mut app = open_demo(cx);
    app.front().simulate_keystrokes("secondary-n");
    app.front()
        .simulate_input("\"Kim, Minji\" <minji@example.com>, zoe@");
    assert!(
        app.front()
            .debug_bounds("composer-invalid-recipient")
            .is_none()
    );
    app.front().simulate_keystrokes("tab");
    let warning = app.front().debug_bounds("composer-invalid-recipient");
    assert!(warning.is_some(), "shown as soon as the address is done");

    app.front().simulate_keystrokes("secondary-enter");
    assert!(app.is_composing());
    let warning = app.front().debug_bounds("composer-invalid-recipient");
    assert!(warning.is_some() && app.error().is_none(), "said once");
    assert!(!app.backend.has_pending_hold_sends());

    app.front().simulate_keystrokes("backspace");
    let recipients = app
        .composer()
        .read_with(app.cx, |composer, cx| composer.recipients(cx));
    assert_eq!(recipients.len(), 1);
    assert_eq!(recipients[0].name.as_deref(), Some("Kim, Minji"));
    app.front().simulate_keystrokes("secondary-enter");
    assert!(app.backend.has_pending_hold_sends());
}

#[gpui::test]
async fn shift_tab_walks_the_fields_backwards(cx: &mut TestAppContext) {
    let mut app = open_demo(cx);
    app.start_message("Subject");
    app.front().simulate_keystrokes("shift-tab");
    app.front().simulate_input(" line");
    app.front().simulate_keystrokes("shift-tab");
    app.front().simulate_input("bob@example.com,");
    app.composer().read_with(app.cx, |composer, cx| {
        assert_eq!(composer.recipients(cx).len(), 2);
    });
    app.wait(AUTOSAVE_DELAY);
    assert_eq!(app.drafts_titled("Subject line"), 1);
}

#[gpui::test]
async fn drafts_autosave_after_a_pause_and_discard_deletes_them(cx: &mut TestAppContext) {
    let mut app = open_demo(cx);
    let before = app.drafts().len();
    app.start_message("Autosave");
    app.front().simulate_input("half a thought");
    app.wait(AUTOSAVE_DELAY - Duration::from_millis(100));
    assert_eq!(app.drafts().len(), before, "still typing");

    app.front().simulate_input("!");
    app.wait(AUTOSAVE_DELAY - Duration::from_millis(100));
    assert_eq!(app.drafts().len(), before, "each edit restarts the wait");
    app.wait(Duration::from_millis(100));
    assert_eq!(app.drafts_titled("Autosave"), 1);
    app.composer().read_with(app.cx, |composer, _| {
        assert_eq!(composer.draft_status(), DraftStatus::Saved);
    });

    app.front().simulate_input(" and more");
    app.wait(AUTOSAVE_DELAY);
    assert_eq!(app.drafts().len(), before + 1, "it updates the same draft");

    app.composer()
        .update_in(app.cx, |composer, window, cx| composer.discard(window, cx));
    app.cx.run_until_parked();
    assert!(!app.is_composing());
    assert_eq!(app.drafts().len(), before);
    app.wait(AUTOSAVE_DELAY * 2);
    assert_eq!(app.drafts().len(), before, "no late save brings it back");

    app.front().simulate_keystrokes("secondary-z");
    assert_eq!(app.body(), "half a thought! and more");
}

#[gpui::test]
async fn sending_removes_the_autosaved_draft_for_good(cx: &mut TestAppContext) {
    let mut app = open_demo(cx);
    app.start_message("Sent soon");
    app.wait(AUTOSAVE_DELAY);
    assert_eq!(app.drafts_titled("Sent soon"), 1);
    app.front().simulate_input("bye");
    app.front().simulate_keystrokes("secondary-enter");
    app.wait(AUTOSAVE_DELAY * 2);
    assert_eq!(app.drafts_titled("Sent soon"), 0);

    app.front().simulate_keystrokes("secondary-z");
    assert_eq!(app.body(), "bye");
    app.front().simulate_keystrokes("escape");
    assert_eq!(app.drafts_titled("Sent soon"), 1, "undoing keeps a draft");
}

#[gpui::test]
async fn emptying_a_message_leaves_no_draft_behind(cx: &mut TestAppContext) {
    let mut app = open_demo(cx);
    let before = app.drafts().len();
    app.front().simulate_keystrokes("r");
    app.front().simulate_input("never mind");
    app.wait(AUTOSAVE_DELAY);
    assert_eq!(app.drafts().len(), before + 1);
    app.front()
        .simulate_keystrokes("secondary-a backspace escape");
    assert_eq!(app.drafts().len(), before);
}

#[gpui::test]
async fn a_saved_reply_reopens_with_its_markdown_files_and_quote(cx: &mut TestAppContext) {
    let mut app = open_demo(cx);
    let dir = tempfile::tempdir().expect("tempdir");
    let notes = dir.path().join("notes.txt");
    std::fs::write(&notes, b"notes").expect("write");

    app.front().simulate_keystrokes("r");
    app.front()
        .simulate_input("**Yes**, see [this](https://x.dev)");
    app.composer().update_in(app.cx, |composer, window, cx| {
        composer.attach_paths(vec![notes], window, cx)
    });
    app.cx.run_until_parked();
    app.front().simulate_keystrokes("escape");
    assert!(!app.is_composing());

    let saved = app.workspace.read_with(app.cx, |ws, _| {
        let conversation = ws.selected_detail().expect("open conversation");
        draft_from_saved_message(conversation, app.backend.as_ref())
    });
    let draft = saved.expect("readable draft").expect("a saved draft");
    assert_eq!(draft.markdown_body, "**Yes**, see [this](https://x.dev)");
    assert_eq!(draft.attachments[0].bytes, b"notes");
    assert!(draft.in_reply_to.is_some());
    let quote = draft.quoted_context.expect("the quote is kept apart");
    assert!(quote.include_in_send && quote.original_html.is_some());
}

#[gpui::test]
async fn forwarding_brings_the_attachments_along(cx: &mut TestAppContext) {
    let mut app = open_demo(cx);
    app.front().simulate_keystrokes("f");
    app.composer().read_with(app.cx, |composer, _| {
        assert_eq!(composer.attachment_names(), ["회의록-2026-12.pdf"]);
    });
    app.front().simulate_keystrokes("escape");
    assert!(
        app.workspace
            .read_with(app.cx, |ws, _| ws.toast_messages())
            .is_empty(),
        "an untouched forward is not a draft"
    );
}

#[gpui::test]
async fn hangul_copied_in_finder_is_composed_in_every_field(cx: &mut TestAppContext) {
    let mut app = open_demo(cx);
    let paste = |app: &mut Harness, text: &str| {
        let decomposed = text.nfd().collect();
        app.cx
            .write_to_clipboard(ClipboardItem::new_string(decomposed));
        app.front().simulate_keystrokes("secondary-v");
    };
    app.front().simulate_keystrokes("secondary-n");
    paste(&mut app, "김민지 <minji@example.com>,");
    app.front().simulate_keystrokes("tab");
    paste(&mut app, "사업계획서");
    app.front().simulate_keystrokes("tab");
    paste(&mut app, "회의록을 보냅니다");
    app.composer().read_with(app.cx, |composer, cx| {
        assert_eq!(composer.recipients(cx)[0].name.as_deref(), Some("김민지"));
    });
    assert_eq!(app.body(), "회의록을 보냅니다");
    app.front().simulate_keystrokes("escape");
    assert_eq!(app.drafts_titled("사업계획서"), 1);
}

#[gpui::test]
async fn a_forwarded_name_is_composed_and_cannot_disguise_its_extension(cx: &mut TestAppContext) {
    let mut app = open_demo(cx);
    let (thread, message_id) = app.workspace.read_with(app.cx, |ws, _| {
        let thread = ws.selected_detail().expect("open conversation");
        let newest = thread.messages.last().expect("a message");
        (thread.summary.clone(), newest.message.id)
    });
    let attachment = AttachmentMeta {
        id: AttachmentId::new_v7(),
        message_id,
        thread_id: thread.id,
        remote_part_id: "9".to_string(),
        filename: "사업\u{202E}계획서.pdf".nfd().collect(),
        mime_type: "application/pdf".to_string(),
        byte_size: 4,
        content_id: None,
        is_inline: false,
        is_calendar_invite: false,
        sha256_hex: None,
        local_cache_relpath: None,
    };
    app.backend
        .add_demo_attachment(thread.id, attachment, b"%PDF".to_vec());
    app.backend.emit_dirty_event(DirtyEvent::ThreadsChanged {
        account_id: thread.account_id,
        thread_ids: vec![thread.id],
    });
    app.cx.run_until_parked();
    app.front().simulate_keystrokes("f");
    app.composer().read_with(app.cx, |composer, _| {
        let names = composer.attachment_names();
        assert!(names.contains(&"사업계획서.pdf".to_string()), "{names:?}");
    });
}

#[gpui::test]
async fn the_from_menu_switches_the_sending_account(cx: &mut TestAppContext) {
    let mut app = open_demo(cx);
    app.start_message("From home");
    app.wait(AUTOSAVE_DELAY);
    let accounts = app.backend.accounts();
    app.click("composer-from");
    app.front().simulate_keystrokes("down enter");
    app.composer().read_with(app.cx, |composer, _| {
        assert_eq!(composer.account_id(), accounts[1].id);
    });
    app.wait(AUTOSAVE_DELAY);
    let drafts = app.drafts();
    let moved: Vec<_> = drafts
        .iter()
        .filter(|draft| draft.subject == "From home")
        .collect();
    assert_eq!(moved.len(), 1, "the draft moves with the account");
    assert_eq!(moved[0].account_id, accounts[1].id);

    app.click("composer-from");
    app.front().simulate_keystrokes("escape");
    assert!(app.is_composing(), "escape closes only the menu");
    app.click("composer-from");
    let from = app.front().debug_bounds("composer-from").expect("trigger");
    let outside = from.origin + point(px(0.0), px(300.0));
    app.front().simulate_click(outside, Modifiers::none());
    app.front().simulate_keystrokes("secondary-enter");
    app.backend.flush_all_holds_on_quit().expect("send now");
    let raw = app.backend.sent_messages()[0].raw_rfc5322.clone();
    let sent = parse_mime_message(&raw).expect("valid MIME");
    assert_eq!(sent.from[0].email, accounts[1].primary_email);
}

fn list(addresses: &[&str]) -> Vec<String> {
    addresses.iter().map(ToString::to_string).collect()
}

#[test]
fn mailto_links_are_read_as_rfc_6068_says() {
    let full = parse_mailto_url(
        "mailto:a@example.com,b@example.com?cc=c@example.com&bcc=d@example.com\
         &subject=Hi%20there&body=Line1%0D%0ALine2",
    );
    assert_eq!(
        full,
        Some(MailtoTarget {
            to: list(&["a@example.com", "b@example.com"]),
            cc: list(&["c@example.com"]),
            bcc: list(&["d@example.com"]),
            subject: Some("Hi there".to_string()),
            body: Some("Line1\nLine2".to_string()),
        })
    );

    for (url, to) in [
        ("MAILTO:a+news@example.com", list(&["a+news@example.com"])),
        (
            "mailto:?to=a@example.com&TO=b@example.com",
            list(&["a@example.com", "b@example.com"]),
        ),
        (
            "mailto:a@example.com%2Cb@example.com",
            list(&["a@example.com", "b@example.com"]),
        ),
        (
            "mailto:%22Kim%2C%20Min%22%20%3Cmin@example.com%3E",
            list(&["\"Kim, Min\" <min@example.com>"]),
        ),
        ("mailto:%EA%B9%80%40example.com", list(&["김@example.com"])),
    ] {
        let target = parse_mailto_url(url).unwrap_or_else(|| panic!("{url} is a link"));
        assert_eq!(target.to, to, "{url}");
    }

    let sneaky = parse_mailto_url("mailto:a@example.com?subject=Hi%0D%0ABcc:%20x@example.com");
    let subject = sneaky.and_then(|target| target.subject).expect("a subject");
    assert!(!subject.contains(char::is_control), "{subject:?}");

    for other in ["", "mailto:", "mailto:?", "https://example.com", "메일to:a"] {
        assert_eq!(parse_mailto_url(other), None, "{other:?}");
    }
}

#[gpui::test]
async fn the_undo_send_choice_sets_how_long_mail_is_held(cx: &mut TestAppContext) {
    let mailbox = Mailbox::open();
    let backend = mailbox.backend(cx);
    let (workspace, cx) = support::open_workspace(backend, cx);
    let queued_sends = || {
        let queued = mailbox.store.list_pending_mail_outbox(mailbox.account_id);
        let mut queued = queued.expect("read the outbox");
        queued.retain(|change| matches!(change.op, OutboxOp::SendMessage { .. }));
        queued
    };
    for seconds in [30, 5, 0] {
        cx.update(|_, cx| {
            Preferences::update(cx, |preferences| preferences.undo_send_delay_secs = seconds)
        });
        let subject = format!("held for {seconds}");
        let asked_at = Utc::now();
        cx.simulate_keystrokes("secondary-n");
        let mut message = support::front(cx);
        message.simulate_input("minji@example.com");
        message.simulate_keystrokes("tab");
        message.simulate_input(&subject);
        message.simulate_keystrokes("secondary-enter");
        cx.run_until_parked();

        let queued = queued_sends();
        assert_eq!(queued.len(), 1, "{subject}");
        let held = queued[0]
            .not_before
            .map_or(0, |at| (at - asked_at).num_seconds());
        let expected = i64::from(seconds);
        assert!(
            (expected..=expected + 5).contains(&held),
            "{subject}: {held}"
        );

        let toasts = workspace.read_with(cx, |ws, _| ws.toast_messages());
        let toast = toasts.last().expect("a toast").to_string();
        cx.simulate_keystrokes("secondary-z");
        cx.run_until_parked();
        let left = queued_sends();
        if seconds == 0 {
            assert_eq!(toast, "Sending message");
            assert_eq!(left.len(), 1, "there is nothing to undo");
        } else {
            assert_eq!(toast, format!("Sending in {seconds}s"));
            assert!(left.is_empty(), "undo takes the message back");
            assert!(support::composer(cx).is_some(), "the message is open again");
            support::front(cx).simulate_keystrokes("escape");
        }
    }
}
