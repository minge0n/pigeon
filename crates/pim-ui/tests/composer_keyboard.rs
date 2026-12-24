use std::sync::Arc;

use gpui::{Entity, TestAppContext, VisualTestContext};
use pim_core::model::EmailAddress;
use pim_ui::{InMemoryDemoBackend, LaunchOptions, PigeonWorkspace, WorkspaceMode};

struct Harness<'a> {
    backend: Arc<InMemoryDemoBackend>,
    workspace: Entity<PigeonWorkspace>,
    cx: &'a mut VisualTestContext,
}

fn open_demo(cx: &mut TestAppContext) -> Harness<'_> {
    cx.update(|cx| pim_ui::register_ui(cx).expect("register Pigeon UI"));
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
    fn is_composing(&mut self) -> bool {
        self.workspace
            .read_with(self.cx, |ws, _| ws.composer().is_some())
    }

    fn body(&mut self) -> String {
        self.workspace.read_with(self.cx, |ws, cx| {
            ws.composer().expect("composer open").read(cx).body_text(cx)
        })
    }

    fn recipients(&mut self) -> Vec<EmailAddress> {
        self.workspace.read_with(self.cx, |ws, cx| {
            ws.composer()
                .expect("composer open")
                .read(cx)
                .recipients(cx)
        })
    }

    fn assert_navigation_keys_work(&mut self) {
        let before = self
            .workspace
            .read_with(self.cx, |ws, _| ws.selected_thread_id());
        self.cx.simulate_keystrokes("j");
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

    app.cx.simulate_keystrokes("c");
    assert!(app.is_composing());
    app.cx.simulate_input("sync@example.com,");
    app.cx.simulate_keystrokes("tab");
    app.cx.simulate_input("Subject e d j k");
    app.cx.simulate_keystrokes("tab");
    app.cx.simulate_keystrokes("e d j k # 1");
    app.cx.simulate_keystrokes("enter");
    app.cx.simulate_input("안녕하세요");

    assert_eq!(app.body(), "edjk#1\n안녕하세요");
    assert_eq!(app.recipients()[0].email, "sync@example.com");
    app.workspace.read_with(app.cx, |ws, _| {
        assert_eq!(ws.selected_thread_id(), selected);
        assert_eq!(ws.mode(), WorkspaceMode::Mail);
    });

    app.cx.simulate_keystrokes("escape");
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
    app.cx.simulate_keystrokes("r");
    assert!(app.is_composing());
    assert!(!app.recipients().is_empty(), "reply fills in the sender");

    app.cx.simulate_keystrokes("escape");
    assert!(!app.is_composing());
    assert!(
        app.workspace
            .read_with(app.cx, |ws, _| ws.toast_messages())
            .is_empty()
    );
    app.assert_navigation_keys_work();
}

#[gpui::test]
async fn docked_reply_leaves_calendar_shortcuts_working(cx: &mut TestAppContext) {
    let mut app = open_demo(cx);
    app.cx.simulate_keystrokes("r");
    app.cx.simulate_input("draft");
    app.cx.simulate_keystrokes("cmd-2");
    let anchor = app
        .workspace
        .read_with(app.cx, |ws, _| ws.calendar().anchor);
    app.cx.simulate_keystrokes("]");
    assert_ne!(
        app.workspace
            .read_with(app.cx, |ws, _| ws.calendar().anchor),
        anchor,
        "the hidden reply must not hold focus in Calendar"
    );

    app.cx.simulate_keystrokes("cmd-1");
    app.cx.simulate_input("!");
    assert_eq!(app.body(), "draft!", "the reply is still there in Mail");
}

#[gpui::test]
async fn cmd_enter_queues_the_send_and_undo_reopens_the_message(cx: &mut TestAppContext) {
    let mut app = open_demo(cx);
    app.cx.simulate_keystrokes("cmd-n cmd-enter");
    assert!(
        app.is_composing(),
        "a message without recipients stays open"
    );

    app.cx.simulate_input("minji@example.com");
    app.cx.simulate_keystrokes("tab tab");
    app.cx.simulate_input("Lunch?");
    app.cx.simulate_keystrokes("cmd-enter");
    assert!(!app.is_composing());
    assert!(pim_ui::MailUiBackend::has_pending_hold_sends(
        app.backend.as_ref()
    ));

    app.cx.simulate_keystrokes("cmd-z");
    assert!(!pim_ui::MailUiBackend::has_pending_hold_sends(
        app.backend.as_ref()
    ));
    assert_eq!(app.body(), "Lunch?");
    assert_eq!(app.recipients()[0].email, "minji@example.com");
}
