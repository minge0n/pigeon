//! AI is off until the user turns it on, and off means that nothing of it is left.

mod support;

use std::sync::Arc;

use gpui::{Entity, OwnedMenuItem, TestAppContext, VisualTestContext, px, size};
use pigeon_ai::{AiChatSession, AiError, AiSettings};
use pigeon_store::{AiSessionStore, AiWorkspaceContext};
use pigeon_ui::bridge::ChatQuestion;
use pigeon_ui::{MailUiBackend, PendingChatImage, PigeonWorkspace, SqliteMailUiBackend};
use support::ai::{FakeAi, Script, ai_on};
use support::{
    Letter, Mailbox, click, composer, eventually, front, open_workspace, prefer_simplified_text,
    shows,
};

/// Everything in the main window that only AI brings.
const MAIN_WINDOW_CHROME: [&str; 4] = [
    "toggle-ai-chat",
    "ai-chat-panel",
    "summarize-conversation",
    "extract-event",
];
const AI_COMMANDS: [&str; 4] = [
    "Toggle AI Chat",
    "Summarize conversation",
    "Extract event from message",
    "Search with AI",
];

struct App {
    mailbox: Mailbox,
    ai: FakeAi,
    backend: Arc<SqliteMailUiBackend>,
}

impl App {
    fn new(settings: AiSettings, cx: &mut TestAppContext) -> Self {
        let mailbox = Mailbox::open();
        mailbox.deliver(Letter {
            subject: "Kickoff",
            html: "<p>Shall we meet on Tuesday at 3?</p>",
            ..Letter::default()
        });
        let ai = FakeAi::default();
        let backend = ai.backend(&mailbox, settings, cx);
        prefer_simplified_text(cx);
        Self {
            mailbox,
            ai,
            backend,
        }
    }

    fn open<'a>(
        &self,
        cx: &'a mut TestAppContext,
    ) -> (Entity<PigeonWorkspace>, &'a mut VisualTestContext) {
        let (workspace, cx) = open_workspace(self.backend.clone(), cx);
        cx.simulate_resize(size(px(1500.0), px(1000.0)));
        cx.run_until_parked();
        (workspace, cx)
    }

    fn set(&self, settings: AiSettings, cx: &mut VisualTestContext) {
        let backend = self.backend.clone();
        cx.update(|_, cx| pigeon_ui::ai::change_settings(backend.as_ref(), settings, cx))
            .expect("save");
        cx.run_until_parked();
    }
}

fn shown_chrome(cx: &mut VisualTestContext) -> Vec<&'static str> {
    let chrome = MAIN_WINDOW_CHROME.into_iter();
    chrome.filter(|selector| shows(cx, selector)).collect()
}

fn palette_commands(
    workspace: &Entity<PigeonWorkspace>,
    cx: &mut VisualTestContext,
) -> Vec<&'static str> {
    cx.simulate_keystrokes("secondary-k");
    let labels = workspace.read_with(cx, |workspace, cx| {
        let palette = workspace.palette().expect("the palette opens");
        palette.read(cx).matched_labels()
    });
    cx.simulate_keystrokes("escape");
    let labels = labels.into_iter();
    labels.filter(|it| AI_COMMANDS.contains(it)).collect()
}

/// The actions that the keymap can still start, by name.
fn bound_ai_actions(cx: &mut VisualTestContext) -> Vec<String> {
    cx.update(|_, cx| {
        let keymap = cx.key_bindings();
        let keymap = keymap.borrow();
        let names = keymap.bindings().map(|it| it.action().name().to_string());
        names
            .filter(|name| name.contains("Ai") || name.contains("WritingHelp"))
            .collect()
    })
}

fn menu_titles(cx: &mut VisualTestContext) -> Vec<String> {
    let menus = cx.update(|_, cx| cx.get_menus()).unwrap_or_default();
    let items = menus.into_iter().flat_map(|menu| menu.items);
    items
        .filter_map(|item| match item {
            OwnedMenuItem::Action { name, .. } => Some(name),
            _ => None,
        })
        .filter(|name| name.contains("AI"))
        .collect()
}

#[gpui::test]
fn a_fresh_install_shows_and_runs_nothing_of_ai(cx: &mut TestAppContext) {
    let app = App::new(AiSettings::default(), cx);
    let (workspace, cx) = app.open(cx);

    assert_eq!(shown_chrome(cx), [""; 0]);
    assert_eq!(palette_commands(&workspace, cx), [""; 0]);
    assert_eq!(bound_ai_actions(cx), [""; 0]);
    assert_eq!(menu_titles(cx), [""; 0]);
    cx.simulate_keystrokes("secondary-f");
    assert!(shows(cx, "search-field"));
    assert!(!shows(cx, "ai-search"));
    cx.simulate_keystrokes("escape r");
    assert!(shows(&mut front(cx), "composer-format-strip"));
    assert!(!shows(&mut front(cx), "composer-assist"));
    assert_eq!(app.ai.calls(), 0);
}

#[gpui::test]
fn turning_ai_on_brings_every_control_to_the_open_windows(cx: &mut TestAppContext) {
    let app = App::new(AiSettings::default(), cx);
    let (workspace, cx) = app.open(cx);
    cx.simulate_keystrokes("r");
    assert!(!shows(&mut front(cx), "composer-assist"));

    app.set(ai_on(), cx);

    assert!(shows(&mut front(cx), "composer-assist"));
    assert_eq!(
        shown_chrome(cx),
        ["toggle-ai-chat", "summarize-conversation", "extract-event"],
        "the panel itself waits until it is asked for"
    );
    assert_eq!(palette_commands(&workspace, cx), AI_COMMANDS);
    assert_eq!(
        bound_ai_actions(cx),
        ["pigeon::ToggleAiChat", "composer::ShowWritingHelp"]
    );
    assert_eq!(menu_titles(cx), ["Show AI Chat"]);
    assert_eq!(app.ai.calls(), 0, "nothing is asked before the user asks");
}

#[gpui::test]
fn turning_ai_off_stops_the_answer_and_takes_everything_away(cx: &mut TestAppContext) {
    let app = App::new(ai_on(), cx);
    let (workspace, cx) = app.open(cx);
    cx.simulate_keystrokes("r");
    app.ai.will([Script::Hangs, Script::Hangs]);
    click(cx, "summarize-conversation");
    cx.simulate_keystrokes("secondary-j");
    assert!(shows(cx, "ai-chat-panel"));
    cx.simulate_input("What is this about?");
    cx.simulate_keystrokes("enter");
    let ai = app.ai.clone();
    eventually(cx, "both requests", |_| (ai.hanging() == 2).then_some(()));

    app.set(AiSettings::default(), cx);

    eventually(cx, "both to stop", |_| (ai.given_up() == 2).then_some(()));
    assert_eq!(shown_chrome(cx), [""; 0]);
    assert!(!shows(cx, "conversation-summary"));
    assert!(!shows(&mut front(cx), "composer-assist"));
    assert_eq!(palette_commands(&workspace, cx), [""; 0]);
    assert_eq!(bound_ai_actions(cx), [""; 0]);
    assert_eq!(menu_titles(cx), [""; 0]);
    let mode = workspace.read_with(cx, |it, _| it.mode());
    cx.simulate_keystrokes("secondary-2");
    assert_ne!(
        workspace.read_with(cx, |it, _| it.mode()),
        mode,
        "the keyboard goes on working once its field is gone"
    );
}

/// What was saved while AI was on stays where it is, unread, until AI is on again.
#[gpui::test]
fn saved_chats_are_left_alone_while_ai_is_off(cx: &mut TestAppContext) {
    let app = App::new(AiSettings::default(), cx);
    let sessions = AiSessionStore::for_store(&app.mailbox.store);
    let chat = AiChatSession::new().to_persisted("a-chat", "Hello", 1, 1);
    assert!(app.backend.save_ai_chat(&chat).is_err());
    let (_, cx) = app.open(cx);
    assert!(!sessions.root().exists(), "nothing is written");

    sessions.save_session(&chat).expect("save");
    assert_eq!(app.backend.latest_ai_chat().expect("read"), None);
    app.set(ai_on(), cx);
    let latest = app.backend.latest_ai_chat().expect("read");
    assert_eq!(latest, Some(chat));
}

fn png(bytes: &[u8]) -> PendingChatImage {
    PendingChatImage {
        filename: Some("cat.png".to_string()),
        media_type: "image/png".to_string(),
        bytes: bytes.into(),
    }
}

const PNG_SIGNATURE: &[u8] = b"\x89PNG\r\n\x1a\n";

#[gpui::test]
fn images_go_nowhere_while_ai_is_off_or_when_they_are_bad(cx: &mut TestAppContext) {
    let app = App::new(AiSettings::default(), cx);
    let ask = |images: Vec<PendingChatImage>| {
        let question = ChatQuestion {
            text: "What is this?".to_string(),
            images,
        };
        let context = AiWorkspaceContext::default();
        let turn = app.backend.ask_ai(AiChatSession::new(), question, context);
        turn.err().expect("refused")
    };
    let chat_is_off = AiSettings {
        sidebar_chat: false,
        ..ai_on()
    };
    for settings in [AiSettings::default(), chat_is_off] {
        app.backend.save_ai_settings(&settings).expect("save");
        for image in [png(PNG_SIGNATURE), png(b"no image")] {
            assert!(matches!(ask(vec![image]), AiError::Disabled));
        }
    }

    app.backend.save_ai_settings(&ai_on()).expect("save");
    for images in [vec![png(b"no image")], vec![png(PNG_SIGNATURE); 5]] {
        assert!(matches!(ask(images), AiError::InvalidRequest(_)));
    }
    assert_eq!(app.ai.calls(), 0);
}

/// The palette was built while AI was on.
#[gpui::test]
fn an_open_palette_does_not_outlive_the_switch(cx: &mut TestAppContext) {
    let app = App::new(ai_on(), cx);
    let (workspace, cx) = app.open(cx);
    cx.simulate_keystrokes("secondary-k");
    app.set(AiSettings::default(), cx);
    assert!(!workspace.read_with(cx, |it, _| it.is_palette_open()));
}

#[gpui::test]
fn each_feature_has_a_switch_of_its_own(cx: &mut TestAppContext) {
    let app = App::new(ai_on(), cx);
    let (workspace, cx) = app.open(cx);
    type Flip = fn(&mut AiSettings);
    let features: [(Flip, &str, Option<&str>); 4] = [
        (
            |it| it.sidebar_chat = false,
            "toggle-ai-chat",
            Some("Toggle AI Chat"),
        ),
        (
            |it| it.thread_summary = false,
            "summarize-conversation",
            Some("Summarize conversation"),
        ),
        (
            |it| it.event_extraction = false,
            "extract-event",
            Some("Extract event from message"),
        ),
        (
            |it| it.nl_search = false,
            "ai-search",
            Some("Search with AI"),
        ),
    ];
    cx.simulate_keystrokes("secondary-f");
    for (flip, control, command) in features {
        assert!(shows(cx, control), "{control}");
        let mut settings = ai_on();
        flip(&mut settings);
        app.set(settings, cx);
        assert!(!shows(cx, control), "{control}");
        let commands = palette_commands(&workspace, cx);
        assert_eq!(commands.len(), AI_COMMANDS.len() - 1);
        assert!(!commands.contains(&command.expect("a command")));
        app.set(ai_on(), cx);
        cx.simulate_keystrokes("secondary-f");
    }

    cx.simulate_keystrokes("escape r");
    let settings = AiSettings {
        compose_assist: false,
        ..ai_on()
    };
    assert!(shows(&mut front(cx), "composer-assist"));
    app.set(settings, cx);
    assert!(!shows(&mut front(cx), "composer-assist"));
    assert!(composer(cx).is_some());
}
