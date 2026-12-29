mod support;

use std::sync::Arc;
use std::time::Duration;

use chrono::{Duration as ChronoDuration, NaiveDate, Utc};
use gpui::{
    Entity, Modifiers, MouseButton, Pixels, Point, ScrollDelta, ScrollEvent, TestAppContext,
    VisualTestContext, point, px,
};
use pigeon_core::mime::parse_mime_message;
use pigeon_core::model::{
    AccountSettings, DirtyEvent, EmailAddress, SystemRole, ThreadId, ThreadSummary,
};
use pigeon_ui::webview::{
    MailtoTarget, WebViewBridgeEvent, WindowWebViewRegistry, supports_embedded_webview,
};
use pigeon_ui::{ComposerWindow, composer::AUTOSAVE_DELAY};
use pigeon_ui::{
    InMemoryDemoBackend, LaunchOptions, MailFolder, MailUiBackend, MailboxScope, PigeonWorkspace,
    THREAD_ROW_HEIGHT_COMPACT_PX, ThreadListQuery,
};
use support::origin::assert_marked_as_downloaded;
use support::{Letter, Mailbox, add_account, add_folder, front, open_workspace, windows_of};

const TOOLBAR_HEIGHT: f32 = 44.0;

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
    fn threads(&mut self) -> Vec<ThreadSummary> {
        self.workspace
            .read_with(self.cx, |ws, _| ws.threads().to_vec())
    }

    /// Who the message in the composer window goes to.
    fn recipients(&mut self) -> Vec<EmailAddress> {
        support::composer(self.cx)
            .expect("a composer is open")
            .read_with(self.cx, |composer, cx| composer.recipients(cx))
    }

    fn picked(&mut self) -> Vec<ThreadId> {
        self.workspace.read_with(self.cx, |ws, _| {
            ws.selected_threads().iter().map(|t| t.id).collect()
        })
    }

    fn row(&mut self, index: usize) -> Point<Pixels> {
        let list = self.cx.debug_bounds("thread-list-pane").expect("list");
        let y = TOOLBAR_HEIGHT + THREAD_ROW_HEIGHT_COMPACT_PX * (index as f32 + 0.5);
        list.origin + point(px(120.0), px(y))
    }

    fn click_row(&mut self, index: usize, modifiers: Modifiers) {
        let row = self.row(index);
        self.cx.simulate_click(row, modifiers);
    }

    fn right_click(&mut self, position: Point<Pixels>) {
        self.cx
            .simulate_mouse_down(position, MouseButton::Right, Modifiers::none());
        self.cx
            .simulate_mouse_up(position, MouseButton::Right, Modifiers::none());
    }

    fn right_click_on(&mut self, selector: &'static str) {
        let bounds = self.cx.debug_bounds(selector).expect(selector);
        self.right_click(bounds.origin + point(px(12.0), px(8.0)));
    }

    /// Moves to the named command with the arrow keys and presses Enter.
    fn choose(&mut self, label: &str) {
        let labels = self.menu().expect("an open menu");
        let index = labels.iter().position(|entry| entry == label);
        let steps = index.unwrap_or_else(|| panic!("{label} in {labels:?}"));
        for _ in 0..=steps {
            self.cx.simulate_keystrokes("down");
        }
        self.cx.simulate_keystrokes("enter");
    }

    fn menu(&mut self) -> Option<Vec<String>> {
        self.workspace.read_with(self.cx, |ws, _| {
            let labels = ws.open_menu_labels()?;
            Some(labels.iter().map(ToString::to_string).collect())
        })
    }

    fn toasts(&mut self) -> Vec<String> {
        self.workspace.read_with(self.cx, |ws, _| {
            ws.toast_messages()
                .iter()
                .map(ToString::to_string)
                .collect()
        })
    }

    fn select_thread_from(&mut self, sender: &str) {
        let threads = self.threads();
        let index = threads
            .iter()
            .position(|thread| {
                let mut people = thread.participants_preview.iter();
                people.any(|person| person.display_label().contains(sender))
            })
            .expect("demo sender");
        self.click_row(index, Modifiers::none());
    }

    fn clipboard(&mut self) -> Option<String> {
        self.cx.read_from_clipboard().and_then(|item| item.text())
    }

    fn unread_in(&self, scope: MailboxScope) -> usize {
        let query = ThreadListQuery {
            scope,
            ..ThreadListQuery::default()
        };
        let threads = self.backend.list_threads(&query);
        threads.iter().filter(|t| t.unread_count > 0).count()
    }
}

#[gpui::test]
async fn shift_j_extends_the_selection_and_e_archives_all_of_it_with_one_undo(
    cx: &mut TestAppContext,
) {
    let mut app = open_demo(cx);
    let before = app.threads();
    let unread = app.unread_in(MailboxScope::UnifiedInbox);
    app.cx.simulate_keystrokes("shift-j shift-down");
    let ids: Vec<ThreadId> = before[..3].iter().map(|t| t.id).collect();
    assert_eq!(app.picked(), ids);
    app.cx.simulate_keystrokes("shift-k");
    assert_eq!(app.picked(), ids[..2]);
    app.cx.simulate_keystrokes("shift-j");
    assert_eq!(
        app.unread_in(MailboxScope::UnifiedInbox),
        unread,
        "picking conversations does not read them"
    );
    assert!(app.cx.debug_bounds("reader-selection").is_some());

    app.cx.simulate_keystrokes("e");
    app.cx.executor().advance_clock(Duration::from_millis(900));
    app.cx.run_until_parked();
    let left = app.threads();
    assert_eq!(left.len(), before.len() - 3);
    assert!(left.iter().all(|thread| !ids.contains(&thread.id)));
    assert!(
        app.toasts()
            .contains(&"3 conversations marked as done".into())
    );

    app.cx.simulate_keystrokes("secondary-z");
    let restored: Vec<ThreadId> = app.threads().iter().map(|t| t.id).collect();
    assert!(ids.iter().all(|id| restored.contains(id)));
}

#[gpui::test]
async fn command_and_shift_clicks_pick_rows_and_escape_drops_them(cx: &mut TestAppContext) {
    let mut app = open_demo(cx);
    let ids: Vec<ThreadId> = app.threads().iter().map(|t| t.id).collect();
    let command = app.cx.update(|_, cx| Modifiers::secondary_key(cx));
    app.click_row(2, command);
    assert_eq!(app.picked(), [ids[0], ids[2]]);
    app.click_row(0, command);
    assert_eq!(app.picked(), [ids[2]], "one left is the current row");
    app.click_row(0, Modifiers::shift());
    assert_eq!(app.picked(), ids[..3]);
    app.cx.simulate_keystrokes("escape");
    assert_eq!(app.picked(), [ids[0]]);
    app.cx.simulate_keystrokes("secondary-a");
    assert_eq!(app.picked(), ids);
    app.cx.simulate_keystrokes("j");
    assert_eq!(app.picked().len(), 1);
}

#[gpui::test]
async fn bulk_toggles_even_out_a_mixed_selection(cx: &mut TestAppContext) {
    let mut app = open_demo(cx);
    let starred = |app: &mut Harness| {
        let threads = app.threads();
        threads.iter().filter(|t| t.is_starred).count()
    };
    assert_eq!(starred(&mut app), 1, "the demo starts mixed");
    app.cx.simulate_keystrokes("secondary-a s");
    let all = app.threads().len();
    assert_eq!(starred(&mut app), all);
    app.cx.simulate_keystrokes("s");
    assert_eq!(starred(&mut app), 0);
    app.cx.simulate_keystrokes("secondary-z secondary-z");
    assert_eq!(starred(&mut app), 1);

    app.cx.simulate_keystrokes("h enter");
    assert!(app.threads().is_empty(), "snooze takes the whole selection");
    app.cx.simulate_keystrokes("secondary-z");
    assert_eq!(app.threads().len(), all);
}

#[gpui::test]
async fn the_row_menu_acts_on_the_clicked_conversation(cx: &mut TestAppContext) {
    let mut app = open_demo(cx);
    let threads = app.threads();
    let row = app.row(1);
    app.right_click(row);
    assert_eq!(
        app.menu().expect("row menu"),
        [
            "Mark as Done",
            "Reply",
            "Reply All",
            "Forward",
            "Open in New Window",
            "Snooze…",
            "Mark as Read",
            "Pin",
            "Star",
            "Mute",
            "Move to…",
            "Mark as Spam",
            "Move to Trash"
        ]
    );
    assert_eq!(app.picked(), [threads[0].id], "the open one stays open");

    app.choose("Pin");
    assert!(app.menu().is_none());
    let pinned = app.threads();
    let clicked = pinned.iter().find(|t| t.id == threads[1].id);
    assert!(clicked.expect("still listed").is_pinned);

    app.right_click(row);
    app.cx.simulate_keystrokes("escape");
    assert!(app.menu().is_none());
    app.right_click(row);
    let outside = app.row(0);
    app.cx.simulate_click(outside, Modifiers::none());
    assert!(app.menu().is_none(), "a click outside only closes it");
    assert_eq!(app.picked(), [threads[0].id]);

    app.right_click(row);
    app.choose("Reply");
    app.workspace.read_with(app.cx, |ws, _| {
        assert_eq!(ws.selected_thread_id(), Some(threads[1].id));
    });
    assert_eq!(app.recipients().len(), 1);
}

#[gpui::test]
async fn a_folder_menu_marks_the_whole_folder_read(cx: &mut TestAppContext) {
    let mut app = open_demo(cx);
    let unread = app.unread_in(MailboxScope::UnifiedInbox);
    assert!(unread > 1);
    app.right_click_on("folder-Inbox");
    app.choose("Mark All as Read");
    assert_eq!(app.unread_in(MailboxScope::UnifiedInbox), 0);
    app.cx.simulate_keystrokes("secondary-z");
    assert_eq!(app.unread_in(MailboxScope::UnifiedInbox), unread);
}

#[gpui::test]
async fn x_opens_and_closes_the_quoted_text(cx: &mut TestAppContext) {
    let mut app = open_demo(cx);
    let has_open_quotes = |app: &mut Harness| {
        app.workspace
            .read_with(app.cx, |ws, _| ws.reader().has_open_quotes())
    };
    app.cx.simulate_keystrokes("x");
    assert!(has_open_quotes(&mut app));
    app.cx.simulate_keystrokes("x");
    assert!(!has_open_quotes(&mut app));

    app.select_thread_from("GitHub");
    app.cx.simulate_keystrokes("x");
    assert!(!has_open_quotes(&mut app));
    assert!(app.toasts().iter().any(|toast| toast.contains("no quoted")));
}

#[gpui::test]
async fn remote_images_stay_blocked_until_the_user_allows_them(cx: &mut TestAppContext) {
    let mut app = open_demo(cx);
    app.select_thread_from("Linear");
    let (message_id, sender) = app.workspace.read_with(app.cx, |ws, _| {
        let message = &ws.selected_detail().expect("newsletter").messages[0].message;
        (message.id, message.from[0].email.clone())
    });
    let allows = |app: &mut Harness| {
        app.workspace
            .read_with(app.cx, |ws, _| ws.reader().allows_remote_images(message_id))
    };
    let page_allows = |app: &mut Harness| {
        if !supports_embedded_webview() {
            return Some(allows(app));
        }
        app.cx.update(|window, cx| {
            let slot = WindowWebViewRegistry::slot_for_window(window.window_handle(), cx)?;
            slot.read(cx).loaded_remote_images_allowed()
        })
    };

    assert!(app.cx.debug_bounds("remote-images-banner").is_some());
    assert_eq!(page_allows(&mut app), Some(false));
    app.workspace
        .update(app.cx, |ws, cx| ws.allow_images_once(&[message_id], cx));
    app.cx.run_until_parked();
    assert_eq!(page_allows(&mut app), Some(true));
    assert!(app.cx.debug_bounds("remote-images-banner").is_none());
    assert!(!app.backend.sender_preference(&sender).allow_remote_images);

    app.select_thread_from("GitHub");
    app.select_thread_from("Linear");
    assert!(!allows(&mut app), "allowing one message does not last");
    app.workspace.update(app.cx, |ws, cx| {
        ws.set_sender_images_allowed(&sender, true, cx)
    });
    assert!(app.backend.sender_preference(&sender).allow_remote_images);
    app.select_thread_from("GitHub");
    app.select_thread_from("Linear");
    assert!(allows(&mut app), "allowing the sender does");

    app.right_click_on("message-sender");
    app.choose("Stop Loading Remote Images");
    assert!(!allows(&mut app));
}

#[gpui::test]
async fn sender_and_message_menus_copy_and_compose(cx: &mut TestAppContext) {
    let mut app = open_demo(cx);
    app.right_click_on("message-sender");
    app.choose("Copy Email Address");
    assert_eq!(app.clipboard().as_deref(), Some("jisu@acme.dev"));
    assert!(app.toasts().contains(&"Copied email address".into()));

    app.right_click_on("message-sender");
    app.choose("New Message to 김지수");
    let recipients = app.recipients();
    assert_eq!(recipients[0].email, "jisu@acme.dev");
    assert_eq!(recipients[0].name.as_deref(), Some("김지수"));
    support::front(app.cx).simulate_keystrokes("escape");

    app.cx.update(|_, cx| {
        let target = MailtoTarget {
            to: vec!["support@example.com".to_string()],
            cc: Vec::new(),
            bcc: Vec::new(),
            subject: Some("Help".to_string()),
            body: None,
        };
        WindowWebViewRegistry::emit_bridge_event(WebViewBridgeEvent::OpenMailto(target), cx);
    });
    app.cx.run_until_parked();
    assert_eq!(app.recipients()[0].email, "support@example.com");
}

#[gpui::test]
async fn a_message_menu_answers_that_message_and_not_the_newest(cx: &mut TestAppContext) {
    let mut app = open_demo(cx);
    app.right_click_on(if supports_embedded_webview() {
        "message-row-0"
    } else {
        "message-0-closed"
    });
    app.choose("Reply");
    assert_eq!(app.recipients()[0].email, "alice@acme.dev");
}

#[gpui::test]
async fn attachments_and_messages_save_to_the_chosen_path(cx: &mut TestAppContext) {
    let mut app = open_demo(cx);
    let dir = tempfile::tempdir().expect("tempdir");
    app.right_click_on("attachment-chip");
    app.choose("Save Attachment As…");
    let saved = dir.path().join("saved.pdf");
    let chosen = saved.clone();
    app.cx.simulate_new_path_selection(|_| Some(chosen));
    app.cx.run_until_parked();
    assert_marked_as_downloaded(&saved);
    let bytes = std::fs::read(&saved).expect("saved attachment");
    assert!(String::from_utf8_lossy(&bytes).contains("회의록-2026-12.pdf"));
    assert!(app.toasts().contains(&"Saved \"saved.pdf\"".into()));

    let more = app.cx.debug_bounds("reader-more").expect("More button");
    app.cx.simulate_click(more.center(), Modifiers::none());
    app.choose("Export Message…");
    let exported = dir.path().join("message.eml");
    let chosen = exported.clone();
    app.cx.simulate_new_path_selection(|_| Some(chosen));
    app.cx.run_until_parked();
    assert_marked_as_downloaded(&exported);
    let raw = std::fs::read(&exported).expect("exported message");
    let parsed = parse_mime_message(&raw).expect("a valid RFC 5322 message");
    assert_eq!(parsed.from[0].email, "jisu@acme.dev");
    assert!(
        parsed
            .text_html
            .expect("HTML part")
            .contains("GPUI Mail Spec")
    );
}

impl Harness<'_> {
    fn click(&mut self, selector: &str) {
        let selector: &'static str = selector.to_string().leak();
        let bounds = self.cx.debug_bounds(selector).expect(selector);
        self.cx.simulate_click(bounds.center(), Modifiers::none());
    }

    fn folder(&mut self) -> MailFolder {
        self.workspace.read_with(self.cx, |ws, _| ws.mail_folder())
    }

    fn picker_labels(&mut self) -> Option<Vec<String>> {
        self.workspace.read_with(self.cx, |ws, cx| {
            let picker = ws.folder_picker()?.read(cx);
            let labels = picker.matched_labels();
            Some(labels.iter().map(ToString::to_string).collect())
        })
    }

    fn ids_in(&self, scope: MailboxScope) -> Vec<ThreadId> {
        let threads = self.backend.list_threads(&ThreadListQuery {
            scope,
            ..ThreadListQuery::default()
        });
        threads.into_iter().map(|thread| thread.id).collect()
    }

    fn confirmation(&mut self) -> Option<String> {
        self.workspace
            .read_with(self.cx, |ws, _| ws.confirmation().map(|it| it.to_string()))
    }

    fn drag(&mut self, from: Point<Pixels>, to: Point<Pixels>) {
        let none = Modifiers::none();
        self.cx.simulate_mouse_down(from, MouseButton::Left, none);
        let started = from + point(px(8.0), px(8.0));
        self.cx
            .simulate_mouse_move(started, MouseButton::Left, none);
        self.cx.simulate_mouse_move(to, MouseButton::Left, none);
        self.cx.simulate_mouse_up(to, MouseButton::Left, none);
        self.cx.run_until_parked();
    }
}

fn folder_named(backend: &InMemoryDemoBackend, name: &str) -> pigeon_core::model::Collection {
    let mut folders = backend.collections(None).into_iter();
    folders
        .find(|folder| folder.display_name == name)
        .unwrap_or_else(|| panic!("no folder {name}"))
}

#[gpui::test]
async fn v_finds_a_folder_by_name_and_moves_the_conversation_there(cx: &mut TestAppContext) {
    let mut app = open_demo(cx);
    let moved = app.picked()[0];
    let releases = folder_named(&app.backend, "Releases");
    let in_releases = MailboxScope::AccountCollection(releases.account_id, releases.id);

    app.cx.simulate_keystrokes("v");
    let labels = app.picker_labels().expect("the picker is open");
    assert!(labels.contains(&"Engineering › Releases".to_string()));
    assert!(
        !labels
            .iter()
            .any(|label| label == "Inbox" || label == "Sent"),
        "neither where the mail is nor where it cannot go: {labels:?}"
    );
    assert!(
        !labels.iter().any(|label| label.starts_with("Receipts")),
        "folders of another account are no choice"
    );
    app.cx.simulate_input("rele");
    assert_eq!(
        app.picker_labels().expect("open")[0],
        "Engineering › Releases"
    );
    app.cx.simulate_keystrokes("enter");
    assert!(app.picker_labels().is_none());
    assert_eq!(app.ids_in(in_releases), [moved]);
    assert!(!app.picked().contains(&moved), "the next one is open");
    assert!(app.toasts().contains(&"Moved to Releases".to_string()));

    app.cx.simulate_keystrokes("secondary-z");
    assert!(app.ids_in(in_releases).is_empty());
    assert!(app.threads().iter().any(|thread| thread.id == moved));

    app.cx.simulate_keystrokes("v escape");
    assert!(app.picker_labels().is_none());
}

#[gpui::test]
async fn conversations_of_several_accounts_have_no_common_folder(cx: &mut TestAppContext) {
    let mut app = open_demo(cx);
    app.cx.simulate_keystrokes("secondary-a v");
    assert!(app.picker_labels().is_none());
    assert_eq!(app.toasts().len(), 1);
}

#[gpui::test]
async fn dragging_a_conversation_onto_a_folder_moves_it(cx: &mut TestAppContext) {
    let mut app = open_demo(cx);
    let threads = app.threads();
    let work = threads[0].account_id;
    let row_of = |account_is_work: bool| {
        threads
            .iter()
            .position(|thread| (thread.account_id == work) == account_is_work)
            .expect("demo mail of both accounts")
    };
    let design = folder_named(&app.backend, "Design");
    let in_design = MailboxScope::AccountCollection(design.account_id, design.id);
    let selector: &'static str = format!("label-{}", design.id).leak();
    let target = |app: &mut Harness| {
        let bounds = app.cx.debug_bounds(selector).expect("sidebar folder");
        bounds.center()
    };
    let before = app.ids_in(in_design);

    let (from, to) = (app.row(row_of(false)), target(&mut app));
    app.drag(from, to);
    assert_eq!(
        app.ids_in(in_design),
        before,
        "it belongs to another account"
    );

    let dragged = threads[row_of(true)].id;
    let (from, to) = (app.row(row_of(true)), target(&mut app));
    app.drag(from, to);
    assert!(app.ids_in(in_design).contains(&dragged));
    assert_eq!(app.folder(), MailFolder::Inbox, "a drop is not a click");

    let spam = app.cx.debug_bounds("folder-Spam").expect("Spam").center();
    let other = app.threads()[0].id;
    let from = app.row(0);
    app.drag(from, spam);
    assert!(app.ids_in(MailboxScope::UnifiedSpam).contains(&other));
}

#[gpui::test]
async fn spam_is_marked_and_brought_back_with_the_same_key(cx: &mut TestAppContext) {
    let mut app = open_demo(cx);
    let marked = app.picked()[0];
    app.cx.simulate_keystrokes("!");
    assert!(app.ids_in(MailboxScope::UnifiedSpam).contains(&marked));
    assert!(app.threads().iter().all(|thread| thread.id != marked));

    app.click("folder-Spam");
    assert_eq!(app.folder(), MailFolder::Spam);
    let listed: Vec<ThreadId> = app.threads().iter().map(|thread| thread.id).collect();
    assert!(listed.contains(&marked) && listed.len() == 2);
    let index = listed.iter().position(|id| *id == marked).expect("listed");
    let row = app.row(index);
    app.right_click(row);
    let menu = app.menu().expect("row menu");
    assert!(menu.contains(&"Not Spam".to_string()));
    assert!(!menu.contains(&"Mark as Spam".to_string()));
    app.cx.simulate_keystrokes("escape");

    app.click_row(index, Modifiers::none());
    app.cx.simulate_keystrokes("!");
    assert!(!app.ids_in(MailboxScope::UnifiedSpam).contains(&marked));
    app.click("folder-Inbox");
    assert!(app.threads().iter().any(|thread| thread.id == marked));
}

#[gpui::test]
async fn deleting_for_good_asks_first_and_cannot_be_undone(cx: &mut TestAppContext) {
    let mut app = open_demo(cx);
    let deleted = app.picked()[0];
    app.cx.simulate_keystrokes("alt-secondary-backspace");
    assert_eq!(app.confirmation(), None, "only from Trash and Spam");

    app.cx.simulate_keystrokes("# ");
    app.click("folder-Trash");
    app.cx.simulate_keystrokes("#");
    assert_eq!(
        app.confirmation().as_deref(),
        Some("Delete this conversation forever?")
    );
    app.cx.simulate_keystrokes("escape");
    assert_eq!(app.ids_in(MailboxScope::UnifiedTrash), [deleted]);

    app.cx.simulate_keystrokes("# enter");
    assert_eq!(app.confirmation(), None);
    assert!(app.ids_in(MailboxScope::UnifiedTrash).is_empty());
    assert!(app.backend.load_thread_detail(deleted).is_none());

    app.cx.simulate_keystrokes("secondary-z");
    assert!(app.toasts().contains(&"Nothing to undo".to_string()));
}

/// Writes a new message, closes it, and opens it again from Drafts with edits that are not saved.
fn write_and_reopen_a_draft(app: &mut Harness<'_>) -> ThreadId {
    app.cx.simulate_keystrokes("c");
    let mut message = front(app.cx);
    message.simulate_input("minji@example.com,");
    message.simulate_keystrokes("tab");
    message.simulate_input("Unfinished");
    message.simulate_keystrokes("escape");
    app.click("folder-Drafts");
    let draft = app.threads()[0].clone();
    assert_eq!(draft.subject, "Unfinished");
    app.cx.simulate_keystrokes("enter");
    front(app.cx).simulate_input(" business");
    draft.id
}

#[gpui::test]
async fn an_open_draft_that_is_trashed_closes_and_stays_in_the_trash(cx: &mut TestAppContext) {
    let mut app = open_demo(cx);
    app.cx.simulate_keystrokes("c");
    front(app.cx).simulate_input("minji@example.com,");
    let draft = write_and_reopen_a_draft(&mut app);
    assert_eq!(windows_of::<ComposerWindow>(app.cx).len(), 2);

    app.cx.simulate_keystrokes("#");
    assert_eq!(
        windows_of::<ComposerWindow>(app.cx).len(),
        1,
        "the other message stays open"
    );
    app.cx.executor().advance_clock(AUTOSAVE_DELAY * 2);
    app.cx.run_until_parked();
    assert!(!app.ids_in(MailboxScope::UnifiedDrafts).contains(&draft));
    assert!(app.ids_in(MailboxScope::UnifiedTrash).contains(&draft));

    app.cx.simulate_keystrokes("secondary-z");
    assert!(app.ids_in(MailboxScope::UnifiedDrafts).contains(&draft));
    let restored = app.backend.load_thread_detail(draft).expect("the draft");
    let text = &restored.messages[0].message.plain_search_text;
    assert!(text.contains("business"), "the last edits are kept: {text}");
}

#[gpui::test]
async fn a_draft_whose_last_edits_cannot_be_saved_is_not_trashed(cx: &mut TestAppContext) {
    let mailbox = Mailbox::open();
    mailbox.folder(&["Drafts"], Some(SystemRole::Drafts));
    mailbox.folder(&["Trash"], Some(SystemRole::Trash));
    let backend = mailbox.backend(cx);
    let (workspace, cx) = open_workspace(backend.clone(), cx);
    let subjects_in = |scope| {
        let query = ThreadListQuery {
            scope,
            ..ThreadListQuery::default()
        };
        let threads = backend.list_threads(&query).into_iter();
        threads.map(|thread| thread.subject).collect::<Vec<_>>()
    };
    let write = |subject: &str, cx: &mut VisualTestContext| {
        cx.simulate_keystrokes("c");
        let mut message = front(cx);
        message.simulate_input("minji@example.com,");
        message.simulate_keystrokes("tab");
        message.simulate_input(subject);
        message.simulate_keystrokes("tab");
        message.simulate_input("Hello");
        message
    };
    write("Finished", cx).simulate_keystrokes("escape");
    let mut message = write("Open", cx);
    cx.executor().advance_clock(AUTOSAVE_DELAY * 2);
    cx.run_until_parked();
    message.simulate_input(" again");
    let folder = cx.debug_bounds("folder-Drafts").expect("Drafts");
    cx.simulate_click(folder.center(), Modifiers::none());
    assert_eq!(subjects_in(MailboxScope::UnifiedDrafts).len(), 2);

    let messages = mailbox
        .dir
        .path()
        .join(format!("blobs/{}/eml", mailbox.account_id));
    let aside = messages.with_extension("aside");
    std::fs::rename(&messages, &aside).expect("move the messages away");
    std::fs::write(&messages, "").expect("block the folder of messages");
    cx.simulate_keystrokes("secondary-a #");
    assert_eq!(subjects_in(MailboxScope::UnifiedTrash), ["Finished"]);
    assert_eq!(subjects_in(MailboxScope::UnifiedDrafts), ["Open"]);
    let composer = support::composer(cx).expect("the composer stays open");
    composer.read_with(cx, |composer, cx| {
        assert_eq!(composer.body_text(cx), "Hello again");
        assert!(composer.error().is_some());
    });
    let not_saved = "Couldn't save the draft. Try again.";
    workspace.read_with(cx, |ws, _| {
        assert!(ws.toast_messages().iter().any(|toast| toast == not_saved));
    });

    cx.simulate_keystrokes("secondary-a v");
    cx.simulate_input("Trash");
    cx.simulate_keystrokes("enter");
    assert_eq!(subjects_in(MailboxScope::UnifiedDrafts), ["Open"]);
    assert_eq!(windows_of::<ComposerWindow>(cx).len(), 1);

    std::fs::remove_file(&messages).expect("unblock the folder of messages");
    std::fs::rename(&aside, &messages).expect("put the messages back");
    cx.simulate_keystrokes("secondary-a #");
    assert!(windows_of::<ComposerWindow>(cx).is_empty());
    assert!(subjects_in(MailboxScope::UnifiedDrafts).is_empty());
    let trashed = backend.list_threads(&ThreadListQuery {
        scope: MailboxScope::UnifiedTrash,
        ..ThreadListQuery::default()
    });
    let open = trashed.iter().find(|thread| thread.subject == "Open");
    let snippet = &open.expect("the draft is in Trash").snippet;
    assert!(
        snippet.contains("Hello again"),
        "the edits are kept: {snippet}"
    );
}

#[gpui::test]
async fn an_open_draft_that_is_deleted_forever_does_not_come_back(cx: &mut TestAppContext) {
    let mut app = open_demo(cx);
    let draft = write_and_reopen_a_draft(&mut app);
    app.cx.simulate_keystrokes("#");
    app.click("folder-Trash");
    let button = app
        .cx
        .debug_bounds("reader-edit-draft")
        .expect("Edit Draft");
    let button = button.origin + point(px(12.0), px(8.0));
    app.cx.simulate_click(button, Modifiers::none());
    front(app.cx).simulate_input(" again");
    assert_eq!(windows_of::<ComposerWindow>(app.cx).len(), 1);

    app.cx.simulate_keystrokes("# enter");
    assert!(windows_of::<ComposerWindow>(app.cx).is_empty());
    app.cx.executor().advance_clock(AUTOSAVE_DELAY * 2);
    app.cx.run_until_parked();
    assert!(app.backend.load_thread_detail(draft).is_none());
}

#[gpui::test]
async fn trash_and_spam_are_emptied_after_a_question(cx: &mut TestAppContext) {
    let mut app = open_demo(cx);
    app.cx.simulate_keystrokes("# #");
    assert_eq!(app.ids_in(MailboxScope::UnifiedTrash).len(), 2);

    app.right_click_on("folder-Trash");
    app.choose("Empty Trash…");
    assert_eq!(app.confirmation().as_deref(), Some("Empty Trash?"));
    app.cx.simulate_keystrokes("escape");
    assert_eq!(app.ids_in(MailboxScope::UnifiedTrash).len(), 2);

    app.cx
        .simulate_keystrokes("secondary-shift-backspace enter");
    app.cx.run_until_parked();
    assert!(app.ids_in(MailboxScope::UnifiedTrash).is_empty());
    assert!(
        app.toasts()
            .contains(&"2 conversations deleted forever".to_string())
    );

    assert_eq!(app.ids_in(MailboxScope::UnifiedSpam).len(), 1);
    app.cx.simulate_keystrokes("alt-secondary-j enter");
    app.cx.run_until_parked();
    assert!(app.ids_in(MailboxScope::UnifiedSpam).is_empty());
}

#[gpui::test]
async fn the_sidebar_nests_the_folders_of_each_account(cx: &mut TestAppContext) {
    let mailbox = Mailbox::open();
    let receipts = mailbox.folder(&["여행", "영수증"], None);
    let spam = mailbox.folder(&["Junk"], Some(SystemRole::Spam));
    let other = add_account(&mailbox.store, "home@example.com");
    add_folder(&mailbox.store, other, &["INBOX"], Some(SystemRole::Inbox));
    let other_spam = add_folder(&mailbox.store, other, &["Spam"], Some(SystemRole::Spam));
    let bill = mailbox.deliver_to(receipts, Letter::default());
    let junk = mailbox.deliver_to(spam, Letter::default());
    let backend = mailbox.backend(cx);
    let (workspace, cx) = open_workspace(backend, cx);

    let bounds = |cx: &mut VisualTestContext, selector: String| cx.debug_bounds(selector.leak());
    let group = format!("group-{}/여행", mailbox.account_id);
    let parent = bounds(cx, group.clone()).expect("a level without mail");
    let child = bounds(cx, format!("label-{receipts}")).expect("nested folder");
    assert!(child.top() > parent.top());
    assert!(bounds(cx, format!("label-{other_spam}")).is_some());

    cx.simulate_click(child.center(), Modifiers::none());
    let listed = |workspace: &Entity<PigeonWorkspace>, cx: &mut VisualTestContext| {
        workspace.read_with(cx, |ws, _| {
            ws.threads().iter().map(|it| it.id).collect::<Vec<_>>()
        })
    };
    assert_eq!(listed(&workspace, cx), [bill]);
    let own_spam = bounds(cx, format!("label-{spam}")).expect("the account's Spam");
    cx.simulate_click(own_spam.center(), Modifiers::none());
    assert_eq!(listed(&workspace, cx), [junk]);
    let all_spam = bounds(cx, "folder-Spam".to_string()).expect("combined Spam");
    cx.simulate_click(all_spam.center(), Modifiers::none());
    assert_eq!(listed(&workspace, cx), [junk]);

    cx.simulate_click(parent.center(), Modifiers::none());
    assert!(
        bounds(cx, format!("label-{receipts}")).is_none(),
        "a closed folder hides what is in it"
    );
}

#[gpui::test]
async fn a_long_folder_list_scrolls_and_keeps_its_row_height(cx: &mut TestAppContext) {
    let mailbox = Mailbox::open();
    let folders: Vec<_> = (0..60)
        .map(|n| mailbox.folder(&[format!("Folder {n:02}").as_str()], None))
        .collect();
    let (first, last) = (folders[0], folders[59]);
    let backend = mailbox.backend(cx);
    let (_workspace, cx) = open_workspace(backend, cx);
    let row = |folder, cx: &mut VisualTestContext| {
        cx.debug_bounds(format!("label-{folder}").leak())
            .expect("a row")
    };
    assert_eq!(row(first, cx).size.height, px(30.0));

    let sidebar = cx.debug_bounds("sidebar-panel").expect("the sidebar");
    assert!(row(last, cx).top() > sidebar.bottom());
    cx.simulate_event(ScrollEvent {
        position: sidebar.center(),
        delta: ScrollDelta::Pixels(point(px(0.0), px(-5000.0))),
        ..ScrollEvent::default()
    });
    cx.update(|window, _| window.refresh());
    cx.run_until_parked();
    assert!(row(last, cx).bottom() < sidebar.bottom());
}

#[gpui::test]
async fn search_reads_message_text_and_the_trash_when_asked(cx: &mut TestAppContext) {
    let mailbox = Mailbox::open();
    let trash = mailbox.folder(&["Trash"], Some(SystemRole::Trash));
    let budget = |subject: &'static str| Letter {
        subject,
        html: "<p>The quarterly 예산안 is attached below the fold.</p>",
        ..Letter::default()
    };
    let kept = mailbox.deliver(budget("Kept"));
    let trashed = mailbox.deliver_to(trash, budget("Binned"));
    mailbox.deliver(Letter {
        subject: "Lunch",
        html: "<p>Noodles?</p>",
        from: "김민",
        ..Letter::default()
    });
    let backend = mailbox.backend(cx);
    let (workspace, cx) = open_workspace(backend, cx);
    let mut search = |text: &str| {
        cx.simulate_keystrokes("secondary-f secondary-a backspace");
        cx.simulate_input(text);
        cx.run_until_parked();
        let mut found = workspace.read_with(cx, |ws, _| {
            ws.threads().iter().map(|it| it.id).collect::<Vec<_>>()
        });
        found.sort();
        found
    };

    assert_eq!(search("예산"), [kept], "part of a word in the body");
    let mut both = vec![kept, trashed];
    both.sort();
    assert_eq!(search("in:all 예산"), both);
    assert_eq!(search("in:trash quarterly"), [trashed]);
    assert_eq!(search("subject:kept"), [kept]);
    assert_eq!(search("ㄱㅁ").len(), 1, "initial consonants of a sender");
    assert_eq!(search("").len(), 2);
}

#[gpui::test]
async fn scrolling_loads_every_page_and_keeps_the_open_conversation(cx: &mut TestAppContext) {
    const THREADS: usize = 1200;
    let mailbox = Mailbox::open();
    let started = Utc::now() - ChronoDuration::days(2);
    let subjects: Vec<String> = (0..THREADS).map(|n| format!("Mail {n:04}")).collect();
    let letters = subjects.iter().enumerate().map(|(n, subject)| Letter {
        subject,
        sent_at: started + ChronoDuration::minutes(n as i64),
        ..Letter::default()
    });
    let ids = mailbox.deliver_all(mailbox.inbox, letters.collect());
    let backend = mailbox.backend(cx);
    let (workspace, cx) = open_workspace(backend, cx);
    let listed = |cx: &mut VisualTestContext| {
        workspace.read_with(cx, |ws, _| {
            ws.threads().iter().map(|it| it.id).collect::<Vec<_>>()
        })
    };
    let list = cx.debug_bounds("thread-list-pane").expect("list");
    let scroll_by = |rows: usize, cx: &mut VisualTestContext| {
        let distance = THREAD_ROW_HEIGHT_COMPACT_PX * rows as f32;
        cx.simulate_event(ScrollEvent {
            position: list.center(),
            delta: ScrollDelta::Pixels(point(px(0.0), px(-distance))),
            ..ScrollEvent::default()
        });
        cx.update(|window, _| window.refresh());
        cx.run_until_parked();
    };
    assert_eq!(listed(cx).len(), 500);

    scroll_by(THREADS, cx);
    assert_eq!(listed(cx).len(), 1000);
    scroll_by(100, cx);
    cx.simulate_click(list.center(), Modifiers::none());
    let deep = workspace
        .read_with(cx, |ws, _| ws.selected_thread_id())
        .expect("a row was clicked");
    assert!(listed(cx)[500..].contains(&deep));

    let newest = mailbox.deliver(Letter {
        subject: "Just now",
        ..Letter::default()
    });
    cx.run_until_parked();
    let after_arrival = listed(cx);
    assert_eq!(after_arrival[0], newest);
    assert_eq!(
        workspace.read_with(cx, |ws, _| ws.selected_thread_id()),
        Some(deep)
    );

    scroll_by(THREADS, cx);
    let expected: Vec<ThreadId> = std::iter::once(newest)
        .chain(ids.into_iter().rev())
        .collect();
    assert_eq!(listed(cx), expected, "no gap, no duplicate, in order");
}

#[gpui::test]
async fn a_custom_snooze_wakes_at_the_chosen_minute(cx: &mut TestAppContext) {
    let mut app = open_demo(cx);
    let snoozed = app.picked()[0];
    app.cx.simulate_keystrokes("h down down down down enter");
    let schedule = app.workspace.read_with(app.cx, |ws, _| {
        ws.snooze_schedule().cloned().expect("the panel is open")
    });
    let first = schedule.read_with(app.cx, |schedule, _| schedule.date());
    app.cx.simulate_keystrokes("right down");
    let chosen = schedule.read_with(app.cx, |schedule, _| schedule.date());
    assert_eq!(chosen - first, ChronoDuration::days(8), "arrows pick a day");

    app.cx.simulate_keystrokes("tab secondary-a");
    app.cx.simulate_input("2:35pm");
    app.cx.simulate_keystrokes("enter");
    let tz = app.backend.display_timezone();
    let wake_at = app
        .backend
        .thread_summary(snoozed)
        .and_then(|thread| thread.snoozed_until)
        .expect("snoozed");
    let local = wake_at.with_timezone(&tz).naive_local();
    assert_eq!(local, chosen.and_hms_opt(14, 35, 0).expect("a time"));
    assert!(app.threads().iter().all(|thread| thread.id != snoozed));
}

#[gpui::test]
async fn a_snooze_time_in_the_past_is_refused(cx: &mut TestAppContext) {
    let mut app = open_demo(cx);
    let thread = app.picked()[0];
    app.cx.simulate_keystrokes("h down down down down enter");
    let schedule = app.workspace.read_with(app.cx, |ws, _| {
        ws.snooze_schedule().cloned().expect("the panel is open")
    });
    let past = NaiveDate::from_ymd_opt(2020, 1, 1).expect("a date");
    schedule.update(app.cx, |schedule, cx| schedule.set_date(past, cx));
    app.cx.simulate_keystrokes("enter");
    assert!(schedule.read_with(app.cx, |schedule, _| schedule.problem().is_some()));
    let snoozed_until = app
        .backend
        .thread_summary(thread)
        .expect("thread")
        .snoozed_until;
    assert_eq!(snoozed_until, None);

    app.cx.simulate_keystrokes("escape");
    assert_eq!(app.picked(), [thread]);
}

#[gpui::test]
fn an_account_without_mail_has_no_messages_folders_or_sender(cx: &mut TestAppContext) {
    let mailbox = Mailbox::open();
    let other = add_account(&mailbox.store, "other@acme.dev");
    mailbox.deliver(Letter::default());
    let backend = mailbox.backend(cx);
    let (workspace, cx) = open_workspace(backend, cx);
    let disconnected: &str = format!("account-{}", mailbox.account_id).leak();
    let kept: &str = format!("account-{other}").leak();
    let listed = |cx: &mut VisualTestContext| workspace.read_with(cx, |ws, _| ws.threads().len());
    let row = cx.debug_bounds(disconnected).expect("both have mail");
    cx.simulate_click(row.center(), Modifiers::none());
    cx.run_until_parked();
    assert_eq!(listed(cx), 1);

    let settings = AccountSettings {
        mail_enabled: false,
        ..AccountSettings::default()
    };
    mailbox
        .store
        .set_account_settings(mailbox.account_id, &settings)
        .expect("disconnect mail");
    mailbox.store.publish_dirty(DirtyEvent::CollectionsChanged {
        account_id: mailbox.account_id,
    });
    cx.run_until_parked();
    assert_eq!(listed(cx), 0);
    assert!(cx.debug_bounds(disconnected).is_none());
    assert!(cx.debug_bounds(kept).is_some());

    cx.simulate_keystrokes("c");
    let composer = support::composer(cx).expect("a new message");
    let sender = composer.read_with(cx, |composer, _| composer.account_id());
    assert_eq!(sender, other);
    assert!(
        support::front(cx).debug_bounds("composer-from").is_none(),
        "there is no other sender to choose"
    );
}
