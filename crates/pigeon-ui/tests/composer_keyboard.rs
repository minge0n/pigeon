mod support;

use std::sync::Arc;

use gpui::{Entity, TestAppContext, VisualTestContext};
use pigeon_core::model::EmailAddress;
use pigeon_ui::composer::Composer;
use pigeon_ui::{InMemoryDemoBackend, LaunchOptions, PigeonWorkspace, WorkspaceMode};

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

    fn recipients(&mut self) -> Vec<EmailAddress> {
        self.composer()
            .read_with(self.cx, |composer, cx| composer.recipients(cx))
    }

    fn assert_navigation_keys_work(&mut self) {
        let before = self
            .workspace
            .read_with(self.cx, |ws, _| ws.selected_thread_id());
        self.front().simulate_keystrokes("j");
        let after = self
            .workspace
            .read_with(self.cx, |ws, _| ws.selected_thread_id());
        assert_ne!(before, after, "j moves the selection");
    }
}

#[gpui::test]
async fn new_message_types_shortcut_letters_and_escape_saves_a_draft(cx: &mut TestAppContext) {
    let mut app = open_demo(cx);
    let selected = app
        .workspace
        .read_with(app.cx, |ws, _| ws.selected_thread_id());

    app.front().simulate_keystrokes("c");
    assert!(app.is_composing());
    app.front().simulate_input("sync@example.com,");
    app.front().simulate_keystrokes("tab");
    app.front().simulate_input("Subject e d j k");
    app.front().simulate_keystrokes("tab");
    app.front().simulate_keystrokes("e d j k # 1");
    app.front().simulate_keystrokes("enter");
    app.front().simulate_input("안녕하세요");

    assert_eq!(app.body(), "edjk#1\n안녕하세요");
    assert_eq!(app.recipients()[0].email, "sync@example.com");
    app.workspace.read_with(app.cx, |ws, _| {
        assert_eq!(ws.selected_thread_id(), selected);
        assert_eq!(ws.mode(), WorkspaceMode::Mail);
    });

    app.front().simulate_keystrokes("escape");
    assert!(!app.is_composing());
    assert!(
        app.workspace
            .read_with(app.cx, |ws, _| ws.toast_messages())
            .iter()
            .any(|toast| toast == "Draft saved")
    );
    app.assert_navigation_keys_work();
}

#[gpui::test]
async fn untouched_reply_closes_without_a_draft_and_restores_focus(cx: &mut TestAppContext) {
    let mut app = open_demo(cx);
    app.front().simulate_keystrokes("r");
    assert!(app.is_composing());
    assert!(!app.recipients().is_empty(), "reply fills in the sender");

    app.front().simulate_keystrokes("escape");
    assert!(!app.is_composing());
    assert!(
        app.workspace
            .read_with(app.cx, |ws, _| ws.toast_messages())
            .is_empty()
    );
    app.assert_navigation_keys_work();
}

#[gpui::test]
async fn a_reply_leaves_the_shortcuts_of_the_main_window_working(cx: &mut TestAppContext) {
    let mut app = open_demo(cx);
    app.front().simulate_keystrokes("r");
    app.front().simulate_input("draft");
    app.cx.simulate_keystrokes("secondary-2");
    let anchor = |app: &mut Harness| {
        let workspace = app.workspace.clone();
        workspace.read_with(app.cx, |ws, _| ws.calendar().anchor)
    };
    let before = anchor(&mut app);
    app.cx.simulate_keystrokes("]");
    assert_ne!(anchor(&mut app), before);
    app.front().simulate_input("!");
    assert_eq!(app.body(), "draft!", "the reply is still there");
}

#[gpui::test]
async fn cmd_enter_queues_the_send_and_undo_reopens_the_message(cx: &mut TestAppContext) {
    let mut app = open_demo(cx);
    app.front()
        .simulate_keystrokes("secondary-n secondary-enter");
    assert!(
        app.is_composing(),
        "a message without recipients stays open"
    );

    app.front().simulate_input("minji@example.com");
    app.front().simulate_keystrokes("tab tab");
    app.front().simulate_input("Lunch?");
    app.front().simulate_keystrokes("secondary-enter");
    assert!(!app.is_composing());
    assert!(pigeon_ui::MailUiBackend::has_pending_hold_sends(
        app.backend.as_ref()
    ));

    app.front().simulate_keystrokes("secondary-z");
    assert!(!pigeon_ui::MailUiBackend::has_pending_hold_sends(
        app.backend.as_ref()
    ));
    assert_eq!(app.body(), "Lunch?");
    assert_eq!(app.recipients()[0].email, "minji@example.com");
}
