//! The main window with AI Chat open, on a stored mailbox and a scripted provider.
#![allow(
    dead_code,
    reason = "each test target compiles this module and uses its own part"
)]

use std::sync::Arc;

use chrono::{Duration, Utc};
use gpui::{Entity, TestAppContext, VisualTestContext, point, px, size};
use pigeon_ai::PersistedChatSession;
use pigeon_core::model::{CollectionId, SystemRole, ThreadId};
use pigeon_store::AiSessionStore;
use pigeon_ui::ai_chat::AiChat;
use pigeon_ui::{MailUiBackend, PigeonWorkspace, SqliteMailUiBackend};
use serde_json::Value;

use super::ai::{FakeAi, Script, ai_on, says, uses};
use super::{
    Letter, Mailbox, click, eventually, open_workspace, prefer_simplified_text, settle, shows,
};

/// The main window with AI Chat beside it.
pub struct Chat {
    pub mailbox: Mailbox,
    pub ai: FakeAi,
    pub backend: Arc<SqliteMailUiBackend>,
    pub kickoff: ThreadId,
    pub invoice: ThreadId,
    pub receipts: CollectionId,
    pub workspace: Entity<PigeonWorkspace>,
    pub cx: VisualTestContext,
}

impl Chat {
    /// The main window with the newer of two conversations open, and AI Chat beside it.
    pub fn open(cx: &mut TestAppContext) -> Self {
        let mailbox = Mailbox::open();
        mailbox.folder(&["Archive"], Some(SystemRole::Archive));
        let receipts = mailbox.folder(&["Receipts"], None);
        let hour_ago = Utc::now() - Duration::hours(1);
        let invoice = mailbox.deliver(Letter {
            subject: "Invoice 7",
            sent_at: hour_ago,
            ..Letter::default()
        });
        let kickoff = mailbox.deliver(Letter {
            subject: "Kickoff",
            html: "<p>Shall we meet on Tuesday?</p>",
            ..Letter::default()
        });
        mailbox.add_calendar();
        let ai = FakeAi::default();
        let backend = ai.backend(&mailbox, ai_on(), cx);
        prefer_simplified_text(cx);
        let (workspace, cx) = open_workspace(backend.clone(), cx);
        cx.simulate_resize(size(px(1500.0), px(1100.0)));
        cx.simulate_keystrokes("secondary-j");
        settle(cx);
        Self {
            mailbox,
            ai,
            backend,
            kickoff,
            invoice,
            receipts,
            workspace,
            cx: cx.clone(),
        }
    }

    /// Closes the main window and opens it again on a backend that has only the files to go by.
    pub fn restart(&mut self) {
        self.cx.update(|window, _| window.remove_window());
        self.cx.run_until_parked();
        self.backend = self.ai.backend(&self.mailbox, ai_on(), &mut self.cx);
        let (workspace, cx) = open_workspace(self.backend.clone(), &mut self.cx);
        cx.simulate_resize(size(px(1500.0), px(1100.0)));
        cx.simulate_keystrokes("secondary-j");
        settle(cx);
        let cx = cx.clone();
        self.workspace = workspace;
        self.cx = cx;
    }

    pub fn saved(&self) -> Option<PersistedChatSession> {
        let sessions = AiSessionStore::for_store(&self.mailbox.store);
        sessions.load_latest_session().expect("read")
    }

    pub fn view(&self) -> Entity<AiChat> {
        let chat = self
            .workspace
            .read_with(&self.cx, |it, _| it.ai_chat().cloned());
        chat.expect("a chat")
    }

    pub fn shows(&mut self, selector: &str) -> bool {
        shows(&mut self.cx, selector)
    }

    pub fn click(&mut self, selector: &str) {
        click(&mut self.cx, selector);
    }

    /// Clicks the first words of the answer.
    pub fn click_answer(&mut self) {
        let text = self.cx.debug_bounds("body-text-0").expect("an answer");
        let start = point(text.left() + px(8.0), text.center().y);
        self.cx.simulate_click(start, gpui::Modifiers::none());
        settle(&mut self.cx);
    }

    pub fn type_question(&mut self, question: &str) {
        self.cx.simulate_input(question);
        self.cx.simulate_keystrokes("enter");
    }

    /// Asks, and waits until the assistant is done.
    pub fn ask(&mut self, question: &str, script: impl IntoIterator<Item = Script>) {
        self.ai.will(script);
        self.type_question(question);
        self.wait_for_answer();
    }

    pub fn wait_for_answer(&mut self) {
        let chat = self.view();
        eventually(&mut self.cx, "the answer", |cx| {
            (!chat.read_with(cx, |it, _| it.is_answering())).then_some(())
        });
    }

    pub fn answers(&self) -> Vec<String> {
        self.view().read_with(&self.cx, |it, _| {
            it.answers().iter().map(ToString::to_string).collect()
        })
    }

    pub fn steps(&self) -> Vec<String> {
        self.view().read_with(&self.cx, |it, _| it.step_labels())
    }

    pub fn field_text(&self) -> String {
        let input = self.view().read_with(&self.cx, |it, _| it.input().clone());
        input.read_with(&self.cx, |input, _| input.text().to_string())
    }

    pub fn summary(&self, thread: ThreadId) -> pigeon_core::model::ThreadSummary {
        self.backend.thread_summary(thread).expect("a thread")
    }

    pub fn events(&self) -> Vec<pigeon_ui::bridge::CalendarEventCardVm> {
        let now = Utc::now();
        self.backend
            .list_calendar_occurrences(now, now + Duration::days(30), true)
    }

    pub fn propose(&mut self, tool: &'static str, arguments: Value) {
        self.ask("Do it", [uses(tool, arguments), says("Please check this.")]);
    }
}
