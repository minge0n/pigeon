//! What can be done with a draft, which is not what can be done with mail.

mod support;

use std::sync::Arc;

use gpui::{Entity, Modifiers, MouseButton, TestAppContext, VisualTestContext, px, size};
use pigeon_core::model::ThreadId;
use pigeon_ui::{
    MailUiBackend, MailboxScope, PigeonWorkspace, SqliteMailUiBackend, ThreadListQuery,
};
use support::{Letter, Mailbox, click, composer, front, open_workspace, shows};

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
    let alone = app.drafts().into_iter().find(|id| *id != received);
    let alone = alone.expect("a draft of its own");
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

#[gpui::test]
fn several_drafts_are_only_thrown_away_together(cx: &mut TestAppContext) {
    let mut app = App::open(cx);
    app.cx.simulate_keystrokes("secondary-a");
    let draft = app.drafts()[0];
    assert_eq!(app.menu_of(draft), ["Move to Trash"]);
}
