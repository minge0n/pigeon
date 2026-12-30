//! What can be done with a draft, which is not what can be done with mail.

mod support;

use std::sync::Arc;

use chrono::{Duration, Utc};
use gpui::{Entity, Modifiers, MouseButton, TestAppContext, VisualTestContext, px, size};
use pigeon_core::model::{CollectionId, MessageId, SystemRole, ThreadId};
use pigeon_store::{IngestMessage, MailSyncBatch};
use pigeon_ui::{
    MailUiBackend, MailboxScope, PigeonWorkspace, SqliteMailUiBackend, ThreadListQuery,
};
use support::{Letter, Mailbox, click, composer, eventually, front, open_workspace, shows};

const DRAFT_ACTIONS: [&str; 3] = ["reader-edit", "reader-delete-draft", "reader-close"];
const MAIL_ACTIONS: [&str; 4] = [
    "reader-done",
    "reader-snooze",
    "reader-reply",
    "reader-more",
];

struct App {
    _mailbox: Mailbox,
    backend: Arc<SqliteMailUiBackend>,
    workspace: Entity<PigeonWorkspace>,
    received: ThreadId,
    cx: VisualTestContext,
}

impl App {
    /// The Drafts folder with a new message, and with a reply to mail in the inbox.
    fn open(cx: &mut TestAppContext) -> Self {
        let mailbox = Mailbox::open();
        let received = mailbox.deliver(Letter {
            subject: "Lunch",
            html: "<p>Noon?</p>",
            ..Letter::default()
        });
        let backend = mailbox.backend(cx);
        let (workspace, cx) = open_workspace(backend.clone(), cx);
        cx.simulate_resize(size(px(1500.0), px(900.0)));
        let mut app = Self {
            _mailbox: mailbox,
            backend,
            workspace,
            received,
            cx: cx.clone(),
        };
        app.write("r", "At one");
        app.write("secondary-n", "Alone");
        app.click("folder-Drafts");
        assert_eq!(app.drafts().len(), 2);
        app
    }

    fn write(&mut self, key: &str, text: &str) {
        self.cx.simulate_keystrokes(key);
        let composer = composer(&mut self.cx).expect("a composer");
        let mut window = front(&mut self.cx);
        window.update(|window, cx| {
            let body = composer.read(cx).body().clone();
            gpui::Focusable::focus_handle(&body, cx).focus(window, cx);
        });
        window.simulate_input(text);
        window.simulate_keystrokes("escape");
        self.cx.run_until_parked();
    }

    fn click(&mut self, selector: &str) {
        click(&mut self.cx, selector);
    }

    fn shown(&mut self, selectors: &[&'static str]) -> Vec<&'static str> {
        let selectors = selectors.iter().copied();
        selectors
            .filter(|selector| shows(&mut self.cx, selector))
            .collect()
    }

    fn drafts(&self) -> Vec<ThreadId> {
        let query = ThreadListQuery {
            scope: MailboxScope::UnifiedDrafts,
            ..ThreadListQuery::default()
        };
        let drafts = self.backend.list_threads(&query);
        drafts.iter().map(|thread| thread.id).collect()
    }

    fn body(&mut self) -> Option<String> {
        let composer = composer(&mut self.cx)?;
        Some(composer.read_with(&self.cx, |it, cx| it.body_text(cx)))
    }

    /// The draft that answers nothing.
    fn alone(&self) -> ThreadId {
        let mut drafts = self.drafts().into_iter();
        let alone = drafts.find(|id| *id != self.received);
        alone.expect("a draft of its own")
    }

    fn is_in_inbox(&self, thread: ThreadId) -> bool {
        let summary = self.backend.thread_summary(thread);
        summary.is_some_and(|thread| thread.in_inbox && !thread.in_trash_only)
    }

    fn message_count(&self, thread: ThreadId) -> usize {
        let detail = self.backend.load_thread_detail(thread);
        detail.map_or(0, |detail| detail.messages.len())
    }

    fn menu_of(&mut self, thread: ThreadId) -> Vec<String> {
        let row = format!("thread-row-{thread}");
        assert!(shows(&mut self.cx, &row));
        let row = self.cx.debug_bounds(row.leak()).expect("a row").center();
        self.cx
            .simulate_mouse_down(row, MouseButton::Right, Modifiers::none());
        self.cx.run_until_parked();
        let labels = self
            .workspace
            .read_with(&self.cx, |it, _| it.open_menu_labels());
        let labels = labels.expect("a menu");
        self.cx.simulate_keystrokes("escape");
        labels.iter().map(ToString::to_string).collect()
    }
}

#[gpui::test]
fn a_draft_has_buttons_of_its_own(cx: &mut TestAppContext) {
    let mut app = App::open(cx);
    for draft in app.drafts() {
        app.click(&format!("thread-row-{draft}"));
        assert_eq!(app.shown(&DRAFT_ACTIONS), DRAFT_ACTIONS);
        assert_eq!(app.shown(&MAIL_ACTIONS), [""; 0]);
        let menu = app.menu_of(draft);
        assert_eq!(menu, ["Edit Draft", "Open in New Window", "Delete Draft"]);
    }
    app.click("folder-Inbox");
    let received = app.received;
    app.click(&format!("thread-row-{received}"));
    assert_eq!(app.shown(&MAIL_ACTIONS), MAIL_ACTIONS, "mail keeps its own");
    assert_eq!(app.shown(&DRAFT_ACTIONS), ["reader-close"]);

    app.cx.simulate_resize(size(px(860.0), px(700.0)));
    app.click("folder-Drafts");
    assert_eq!(
        app.shown(&DRAFT_ACTIONS),
        DRAFT_ACTIONS,
        "in small windows too"
    );
}

#[gpui::test]
fn a_draft_can_be_edited_and_deleted_and_brought_back(cx: &mut TestAppContext) {
    let mut app = App::open(cx);
    let received = app.received;
    let alone = app.alone();
    for (draft, text, left) in [(alone, "Alone", 0), (received, "At one", 1)] {
        app.click(&format!("thread-row-{draft}"));
        app.click("reader-edit");
        assert_eq!(app.body().as_deref(), Some(text));
        front(&mut app.cx).simulate_keystrokes("escape");

        app.click("reader-delete-draft");
        assert!(!app.drafts().contains(&draft));
        assert!(!shows(&mut app.cx, &format!("thread-row-{draft}")));
        assert_eq!(app.message_count(draft), left, "the mail it answers stays");
        assert_eq!(app.body(), None);
        app.cx.simulate_keystrokes("secondary-z");
        assert_eq!(app.body().as_deref(), Some(text), "undo brings it back");
        front(&mut app.cx).simulate_keystrokes("escape");
        app.cx.run_until_parked();
    }
    assert_eq!(app.drafts().len(), 2);
}

/// What was typed after the last save is not lost to a click on Delete.
#[gpui::test]
fn deleting_a_draft_that_is_open_closes_its_window(cx: &mut TestAppContext) {
    let mut app = App::open(cx);
    let received = app.received;
    app.click(&format!("thread-row-{received}"));
    app.click("reader-edit");
    let composer = composer(&mut app.cx).expect("a composer");
    let mut window = front(&mut app.cx);
    window.update(|window, cx| {
        let body = composer.read(cx).body().clone();
        gpui::Focusable::focus_handle(&body, cx).focus(window, cx);
    });
    window.simulate_input("Sure. ");
    app.click("reader-delete-draft");
    assert_eq!(app.body(), None);
    assert!(!app.drafts().contains(&received));
    app.cx.simulate_keystrokes("secondary-z");
    assert_eq!(app.body().as_deref(), Some("Sure. At one"));
}

/// The inbox has the mail that one of them answers.
#[gpui::test]
fn several_drafts_are_deleted_and_restored_together(cx: &mut TestAppContext) {
    let mut app = App::open(cx);
    app.cx.simulate_keystrokes("secondary-a");
    let draft = app.drafts()[0];
    assert_eq!(app.menu_of(draft), ["Delete Drafts"]);
    assert!(app.shown(&["bulk-done", "bulk-snooze"]).is_empty());
    app.cx.simulate_keystrokes("#");
    assert!(app.drafts().is_empty());
    assert!(app.is_in_inbox(app.received), "the mail stays");
    app.cx.simulate_keystrokes("secondary-z");
    assert_eq!(app.drafts().len(), 2);
    assert_eq!(app.body(), None, "no window opens for each of them");
}

/// Presses every key that files or answers mail, and expects that nothing happens.
fn assert_not_for_mail(app: &mut App, draft: ThreadId) {
    for key in ["h", "e", "v", "!", "r", "a", "f"] {
        app.cx.simulate_keystrokes(key);
        app.cx.run_until_parked();
        let is_covered = app.workspace.read_with(&app.cx, |it, _| {
            it.is_snooze_picker_open() || it.folder_picker().is_some()
        });
        assert!(!is_covered, "{key}");
        assert_eq!(app.body(), None, "{key}");
        let thread = app.backend.thread_summary(draft).expect("the draft");
        assert!(!thread.is_done_archived, "{key}");
        assert!(app.drafts().contains(&draft), "{key}");
    }
    app.cx.simulate_keystrokes("secondary-k");
    for command in ["snooze", "mark done", "reply", "forward"] {
        app.cx.simulate_input(command);
        let palette = app
            .workspace
            .read_with(&app.cx, |it, _| it.palette().expect("the palette").clone());
        let labels = palette.read_with(&app.cx, |it, _| it.matched_labels());
        assert_eq!(labels, [""; 0], "{command}");
        app.cx.simulate_keystrokes("secondary-a backspace");
    }
    app.cx.simulate_keystrokes("escape");
}

#[gpui::test]
fn the_keyboard_neither_files_nor_answers_a_draft(cx: &mut TestAppContext) {
    let mut app = App::open(cx);
    for draft in app.drafts() {
        app.click(&format!("thread-row-{draft}"));
        assert_not_for_mail(&mut app, draft);
    }
    let received = app.received;
    assert!(app.is_in_inbox(received));

    app.click(&format!("thread-row-{received}"));
    app.cx.simulate_keystrokes("#");
    assert!(!app.drafts().contains(&received), "the draft is gone");
    assert!(app.is_in_inbox(received), "and the mail it answers is not");
    assert_eq!(app.message_count(received), 1);
}

#[gpui::test]
fn a_draft_that_a_search_finds_is_still_a_draft(cx: &mut TestAppContext) {
    let mut app = App::open(cx);
    let alone = app.alone();
    app.click("folder-Inbox");
    app.cx.simulate_keystrokes("/");
    app.cx.simulate_input("Alone");
    let workspace = app.workspace.clone();
    eventually(&mut app.cx, "the draft", |cx| {
        let is_only = |ws: &PigeonWorkspace| matches!(ws.threads(), [only] if only.id == alone);
        workspace.read_with(cx, |it, _| is_only(it)).then_some(())
    });
    app.click(&format!("thread-row-{alone}"));
    assert_eq!(app.shown(&DRAFT_ACTIONS), DRAFT_ACTIONS);
    let menu = app.menu_of(alone);
    assert_eq!(menu, ["Edit Draft", "Open in New Window", "Delete Draft"]);
    assert_not_for_mail(&mut app, alone);

    app.cx.simulate_keystrokes("enter");
    assert_eq!(app.body().as_deref(), Some("Alone"), "Return edits it");
    front(&mut app.cx).simulate_keystrokes("escape");
    app.cx.simulate_keystrokes("#");
    assert_eq!(app.drafts(), [app.received]);
}

/// Turns a stored message into a draft, as a server names it.
fn make_draft(mailbox: &Mailbox, drafts: CollectionId, thread: ThreadId, id: MessageId) {
    let detail = mailbox.store.get_thread_detail(thread).expect("read");
    let messages = detail.expect("a thread").messages;
    let message = messages.iter().find(|message| message.id == id);
    let mut message = message.expect("a message").clone();
    message.is_draft = true;
    let batch = MailSyncBatch {
        upserted_messages: vec![IngestMessage {
            message,
            remote_thread_id: None,
            collection_ids: vec![(drafts, None)],
            attachments: Vec::new(),
            invite_links: Vec::new(),
        }],
        ..MailSyncBatch::default()
    };
    let account = mailbox.account_id;
    let stored = mailbox.store.apply_mail_sync_batch(account, batch);
    stored.expect("store the draft");
}

#[gpui::test]
fn edit_and_delete_mean_the_draft_in_view(cx: &mut TestAppContext) {
    let mailbox = Mailbox::open();
    let drafts = mailbox.folder(&["Drafts"], Some(SystemRole::Drafts));
    let hours_ago = |hours| Utc::now() - Duration::hours(hours);
    let thread = mailbox.deliver(Letter {
        subject: "Lunch",
        sent_at: hours_ago(3),
        ..Letter::default()
    });
    let [older, newer] = [("older words", 2), ("newer words", 1)].map(|(text, hours)| {
        let answer = Letter {
            subject: "Lunch",
            plain_text: Some(text),
            sent_at: hours_ago(hours),
            ..Letter::default()
        };
        let id = mailbox.answer(thread, answer);
        make_draft(&mailbox, drafts, thread, id);
        id
    });
    let backend = mailbox.backend(cx);
    let (_, cx) = open_workspace(backend.clone(), cx);
    cx.simulate_resize(size(px(1500.0), px(900.0)));
    click(cx, "folder-Drafts");
    click(cx, &format!("thread-row-{thread}"));
    let edited = |cx: &mut VisualTestContext| {
        click(cx, "reader-edit");
        let composer = composer(cx).expect("a composer");
        let text = composer.read_with(cx, |it, cx| it.body_text(cx));
        front(cx).simulate_keystrokes("escape");
        cx.run_until_parked();
        text
    };
    assert_eq!(edited(cx), "newer words", "without a choice");
    click(cx, &format!("message-count-{thread}"));
    click(cx, &format!("list-message-{older}"));
    assert_eq!(edited(cx), "older words");

    click(cx, "reader-delete-draft");
    let left = backend.load_thread_detail(thread).expect("the thread");
    let mut left = left.messages.iter().map(|message| message.message.id);
    assert!(left.clone().all(|id| id != older));
    assert!(left.any(|id| id == newer));
}

/// Only the headers of it are here, as of a draft that was written on a phone.
#[gpui::test]
fn a_draft_that_was_never_downloaded_can_be_deleted(cx: &mut TestAppContext) {
    let mailbox = Mailbox::open();
    let drafts = mailbox.folder(&["Drafts"], Some(SystemRole::Drafts));
    let thread = mailbox.deliver_to(drafts, Letter::default());
    let detail = mailbox.store.get_thread_detail(thread).expect("read");
    let message = detail.expect("a thread").messages[0].id;
    make_draft(&mailbox, drafts, thread, message);
    let source = mailbox.store.raw_eml_relpath(message).expect("read");
    if let Some(source) = source {
        let blobs = mailbox.store.blobs();
        blobs.delete_blob(&source).expect("forget the source");
    }
    let backend = mailbox.backend(cx);
    let (workspace, cx) = open_workspace(backend.clone(), cx);
    click(cx, "folder-Drafts");
    click(cx, &format!("thread-row-{thread}"));
    cx.simulate_keystrokes("#");
    assert!(backend.load_thread_detail(thread).is_none());
    let toasts = workspace.read_with(cx, |it, _| it.toast_messages());
    assert_eq!(toasts.last().map(AsRef::as_ref), Some("Draft deleted"));
}
