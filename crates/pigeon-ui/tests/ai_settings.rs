//! The AI tab of Settings.

mod support;

use std::sync::Arc;

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use gpui::{Entity, TestAppContext, VisualTestContext};
use pigeon_ai::{
    AgyEffort, AiOutputLanguage, AiProviderConfig, AiProviderKind, AiSettings,
    DEFAULT_LM_STUDIO_BASE_URL, DEFAULT_OLLAMA_BASE_URL,
};
use pigeon_store::{AI_SETTINGS_META_KEY, AiSessionStore, ai_credential_key};
use pigeon_ui::select::Select;
use pigeon_ui::{MailUiBackend, SettingsTab, SettingsWindow, SqliteMailUiBackend};
use serde_json::json;
use support::ai::{FakeAi, Script, ai_on, says};
use support::{Mailbox, click, eventually, open_settings, open_workspace, settle, shows};
use wiremock::matchers::{method, path_regex};
use wiremock::{Mock, MockServer, ResponseTemplate};

struct Tab {
    mailbox: Mailbox,
    ai: FakeAi,
    backend: Arc<SqliteMailUiBackend>,
    settings: Entity<SettingsWindow>,
    cx: VisualTestContext,
}

fn with(provider: AiProviderConfig) -> AiSettings {
    AiSettings {
        provider,
        ..ai_on()
    }
}

impl Tab {
    fn open(settings: AiSettings, cx: &mut TestAppContext) -> Self {
        Self::open_with_models(settings, &[], cx)
    }

    fn open_with_models(
        settings: AiSettings,
        models: &[&'static str],
        cx: &mut TestAppContext,
    ) -> Self {
        let mailbox = Mailbox::open();
        let ai = FakeAi::default();
        ai.offers_models(models.iter().copied());
        let backend = ai.backend(&mailbox, settings, cx);
        let (settings, cx) = open_settings(backend.clone(), SettingsTab::Ai, cx);
        Self {
            mailbox,
            ai,
            backend,
            settings,
            cx,
        }
    }

    fn click(&mut self, selector: &str) {
        click(&mut self.cx, selector);
    }

    fn shows(&mut self, selector: &str) -> bool {
        shows(&mut self.cx, selector)
    }

    fn wait_to_see(&mut self, selector: &str) {
        let cx = &mut self.cx;
        cx.executor().allow_parking();
        let mut window = cx.clone();
        eventually(cx, selector, |_| shows(&mut window, selector).then_some(()));
    }

    fn saved(&self) -> AiSettings {
        self.mailbox.store.get_ai_settings().expect("read")
    }

    fn pick(&mut self, picker: fn(&SettingsWindow) -> &Entity<Select>, label: &str) {
        let picker = self
            .settings
            .read_with(&self.cx, |it, _| picker(it).clone());
        self.cx.update(|_, cx| {
            picker.update(cx, |select, cx| {
                let labels = select.labels();
                let index = labels.iter().position(|it| it == label);
                select.pick(index.unwrap_or_else(|| panic!("{label} in {labels:?}")), cx)
            })
        });
        self.cx.run_until_parked();
    }

    fn pick_provider(&mut self, label: &str) {
        self.pick(SettingsWindow::ai_provider_picker, label);
    }

    fn type_into(&mut self, selector: &str, text: &str) {
        self.click(selector);
        self.cx.simulate_keystrokes("secondary-a backspace");
        self.cx.simulate_input(text);
        self.cx.run_until_parked();
    }

    fn models(&self) -> Vec<String> {
        let picker = self
            .settings
            .read_with(&self.cx, |it, _| it.ai_model_picker().clone());
        let labels = picker.read_with(&self.cx, |picker, _| picker.labels());
        labels.iter().map(ToString::to_string).collect()
    }

    fn wait_for_models(&mut self, expected: &[&str]) {
        let picker = self
            .settings
            .read_with(&self.cx, |it, _| it.ai_model_picker().clone());
        eventually(&mut self.cx, &format!("{expected:?}"), |cx| {
            let labels = picker.read_with(cx, |picker, _| picker.labels());
            (labels == expected).then_some(())
        });
    }

    fn problem(&self) -> Option<String> {
        self.settings
            .read_with(&self.cx, |it, _| it.ai_problem().map(ToString::to_string))
    }

    fn wait_for_status(&mut self) -> String {
        let settings = self.settings.clone();
        eventually(&mut self.cx, "a status", |cx| {
            settings.read_with(cx, |it, _| it.ai_status())
        })
        .to_string()
    }

    fn secret(&self, name: &str) -> Option<String> {
        let key = ai_credential_key(name).expect("a name");
        let secret = self.mailbox.store.vault().get_password(&key);
        secret.expect("read").map(|secret| secret.to_string())
    }
}

#[gpui::test]
fn only_the_switch_is_there_until_ai_is_on(cx: &mut TestAppContext) {
    let mut tab = Tab::open(AiSettings::default(), cx);
    assert!(tab.shows("ai-enable"));
    for section in ["ai-provider-section", "ai-features-section"] {
        assert!(!tab.shows(section), "{section}");
    }

    tab.click("ai-enable");
    assert!(tab.saved().enabled);
    for section in ["ai-provider-section", "ai-features-section"] {
        assert!(tab.shows(section), "{section}");
    }

    tab.click("ai-enable");
    assert!(!tab.saved().enabled);
    assert!(!tab.shows("ai-provider-section"));
    assert_eq!(tab.ai.calls(), 0);
}

#[gpui::test]
fn each_feature_switch_is_saved(cx: &mut TestAppContext) {
    let mut tab = Tab::open(ai_on(), cx);
    type Read = fn(&AiSettings) -> bool;
    let switches: [(&str, Read); 5] = [
        ("ai-feature-chat", |it| it.sidebar_chat),
        ("ai-feature-summary", |it| it.thread_summary),
        ("ai-feature-events", |it| it.event_extraction),
        ("ai-feature-search", |it| it.nl_search),
        ("ai-feature-writing", |it| it.compose_assist),
    ];
    for (switch, is_on) in switches {
        assert!(is_on(&tab.saved()), "{switch}");
        tab.click(switch);
        assert!(!is_on(&tab.saved()), "{switch}");
        tab.click(switch);
        assert_eq!(tab.saved(), ai_on(), "{switch} changes nothing else");
    }
}

#[gpui::test]
fn the_response_language_is_saved_and_leaves_with_ai(cx: &mut TestAppContext) {
    let korean = AiSettings {
        output_language: AiOutputLanguage::Korean,
        ..ai_on()
    };
    let mut tab = Tab::open(korean.clone(), cx);
    let picked = |tab: &Tab| {
        let picker = tab
            .settings
            .read_with(&tab.cx, |it, _| it.ai_language_picker().clone());
        picker.read_with(&tab.cx, |it, _| it.labels()[it.selected()].to_string())
    };
    assert!(tab.shows("ai-language"));
    assert_eq!(picked(&tab), "Korean");
    for language in AiOutputLanguage::ALL {
        tab.pick(SettingsWindow::ai_language_picker, language.label());
        assert_eq!(tab.saved().output_language, language);
        assert_eq!(tab.saved().provider, korean.provider);
    }

    tab.click("ai-enable");
    assert!(!tab.shows("ai-language"));
}

#[gpui::test]
fn every_provider_can_be_picked_and_keeps_its_setup(cx: &mut TestAppContext) {
    let mut tab = Tab::open(with(AiProviderConfig::anthropic("claude-custom")), cx);
    for (label, kind) in [
        ("Sign in with ChatGPT", AiProviderKind::ChatGptOAuth),
        ("Claude (Claude Code CLI)", AiProviderKind::ClaudeAgentCli),
        ("Google Antigravity (agy CLI)", AiProviderKind::AgyCli),
        ("Google Gemini (API Key)", AiProviderKind::Gemini),
        (
            "OpenAI / Compatible (API Key)",
            AiProviderKind::OpenAiCompatible,
        ),
    ] {
        tab.pick_provider(label);
        assert_eq!(tab.saved().provider.kind(), kind);
    }

    tab.pick_provider("Anthropic (API Key)");
    let provider = tab.saved().provider;
    assert_eq!(provider, AiProviderConfig::anthropic("claude-custom"));
}

#[gpui::test]
fn a_key_goes_to_the_keychain_and_nowhere_else(cx: &mut TestAppContext) {
    let mut tab = Tab::open(with(AiProviderConfig::anthropic("claude")), cx);
    tab.wait_to_see("ai-key-save");
    tab.type_into("ai-key", " sk-ant-secret ");
    tab.click("ai-key-save");

    assert!(tab.shows("ai-key-saved"));
    assert_eq!(tab.secret("anthropic").as_deref(), Some("sk-ant-secret"));
    let row = tab.mailbox.store.get_meta(AI_SETTINGS_META_KEY);
    assert!(!row.expect("read").expect("a row").contains("sk-ant"));

    tab.click("ai-check");
    assert_eq!(tab.wait_for_status(), "Connected");
    assert_eq!(tab.ai.last_key().as_deref(), Some("sk-ant-secret"));

    tab.click("ai-key-clear");
    assert!(tab.shows("ai-key-save"));
    assert_eq!(tab.secret("anthropic"), None);
    let status = tab.settings.read_with(&tab.cx, |it, _| it.ai_status());
    assert_eq!(status, None, "the old answer was about the old key");
}

#[gpui::test]
fn servers_on_this_mac_need_no_key(cx: &mut TestAppContext) {
    let mut tab = Tab::open(with(AiProviderConfig::openai("gpt")), cx);
    tab.wait_to_see("ai-key-save");
    for (server, address) in [
        ("ai-server-Ollama", DEFAULT_OLLAMA_BASE_URL),
        ("ai-server-LM Studio", DEFAULT_LM_STUDIO_BASE_URL),
    ] {
        tab.click(server);
        let AiProviderConfig::OpenAiCompatible {
            base_url,
            requires_api_key,
            credential_key,
            ..
        } = tab.saved().provider
        else {
            panic!("the same kind of provider");
        };
        assert_eq!(base_url, address);
        assert!(!requires_api_key && credential_key.is_none());
        assert!(!tab.shows("ai-key-save"), "{server}");
    }

    tab.type_into("ai-model-name", "llama3.2");
    tab.cx.simulate_keystrokes("enter");
    assert_eq!(
        tab.saved().provider,
        AiProviderConfig::lm_studio("llama3.2")
    );
}

/// The key for OpenAI must not go to a server that someone typed in.
#[gpui::test]
fn a_custom_server_has_a_key_of_its_own(cx: &mut TestAppContext) {
    let mut tab = Tab::open(with(AiProviderConfig::openai("gpt")), cx);
    tab.wait_to_see("ai-key-save");
    tab.type_into("ai-key", "sk-openai");
    tab.click("ai-key-save");

    tab.click("ai-server-Custom");
    tab.type_into("ai-address", "llm.example.com");
    tab.cx.simulate_keystrokes("enter");
    assert!(tab.problem().is_some(), "this is no address");
    tab.type_into("ai-address", "https://llm.example.com/v1");
    tab.cx.simulate_keystrokes("enter");
    assert_eq!(tab.problem(), None);

    tab.wait_to_see("ai-key-save");
    tab.click("ai-check");
    tab.wait_for_status();
    assert_eq!(tab.ai.last_key(), None);
    let AiProviderConfig::OpenAiCompatible { base_url, .. } = tab.saved().provider else {
        panic!("the same kind of provider");
    };
    assert_eq!(base_url, "https://llm.example.com/v1");
    assert_eq!(tab.secret("openai").as_deref(), Some("sk-openai"));
}

#[gpui::test]
fn a_command_line_tool_says_whether_it_is_ready(cx: &mut TestAppContext) {
    let mut tab = Tab::open(with(AiProviderConfig::anthropic("claude")), cx);
    tab.ai.is_available(true, true);
    tab.ai.offers_models(["claude-sonnet-4-6"]);
    tab.pick_provider("Claude (Claude Code CLI)");
    tab.wait_for_models(&["Default", "claude-sonnet-4-6", "Other…"]);
    assert_eq!(tab.wait_for_status(), "Ready");

    for (available, authenticated, expected) in [
        (
            false,
            false,
            "Claude Code isn't installed, or its path is wrong",
        ),
        (
            true,
            false,
            "Claude Code isn't signed in. Run claude in Terminal and sign in there.",
        ),
    ] {
        tab.ai.is_available(available, authenticated);
        tab.click("ai-check");
        assert_eq!(tab.wait_for_status(), expected);
    }

    tab.pick(SettingsWindow::ai_model_picker, "claude-sonnet-4-6");
    tab.type_into("ai-binary", "/opt/tools/claude");
    tab.cx.simulate_keystrokes("enter");
    let AiProviderConfig::ClaudeAgentCli {
        binary_path, model, ..
    } = tab.saved().provider
    else {
        panic!("Claude Code");
    };
    assert_eq!(model.as_deref(), Some("claude-sonnet-4-6"));
    assert_eq!(binary_path, Some("/opt/tools/claude".into()));
}

/// Only providers that need a key first have names to start with. What a tool or an account really
/// has is not known before it says so.
#[gpui::test]
fn no_model_is_made_up_before_the_provider_answers(cx: &mut TestAppContext) {
    let mut tab = Tab::open(with(AiProviderConfig::chatgpt_oauth("gpt-saved")), cx);
    assert_eq!(tab.models(), ["gpt-saved", "Other…"]);
    for (provider, expected) in [
        ("Claude (Claude Code CLI)", vec!["Default", "Other…"]),
        ("Google Antigravity (agy CLI)", vec!["Default", "Other…"]),
        (
            "Anthropic (API Key)",
            vec![
                "claude-sonnet-5-6",
                "claude-opus-5-6",
                "claude-sonnet-4-6",
                "Other…",
            ],
        ),
        (
            "OpenAI / Compatible (API Key)",
            vec!["gpt-5.2", "gpt-5.1", "Other…"],
        ),
        (
            "Google Gemini (API Key)",
            vec!["gemini-3-flash-preview", "gemini-3.1-pro-preview", "Other…"],
        ),
    ] {
        tab.pick_provider(provider);
        assert_eq!(tab.models(), expected, "{provider}");
    }
}

#[gpui::test]
fn a_command_line_tool_is_asked_for_its_models_without_a_click(cx: &mut TestAppContext) {
    let mut saved = AiProviderConfig::agy_cli();
    if let AiProviderConfig::AgyCli { model, .. } = &mut saved {
        *model = Some("my-model".to_string());
    }
    let mut tab = Tab::open_with_models(with(saved), &["gemini-4-neon", "gemini-helium"], cx);
    tab.wait_for_models(&[
        "Default",
        "my-model",
        "gemini-4-neon",
        "gemini-helium",
        "Other…",
    ]);

    tab.ai.offers_models(["opus", "sonnet"]);
    tab.pick_provider("Claude (Claude Code CLI)");
    tab.wait_for_models(&["Default", "opus", "sonnet", "Other…"]);
    tab.pick(SettingsWindow::ai_model_picker, "opus");
    tab.wait_for_status();
    let calls = tab.ai.calls();
    tab.pick(SettingsWindow::ai_model_picker, "sonnet");
    tab.wait_for_status();
    assert_eq!(tab.ai.calls(), calls + 1, "only the status is asked again");

    tab.ai.offers_models(["opus", "haiku"]);
    tab.click("ai-list-models");
    tab.wait_for_models(&["Default", "sonnet", "opus", "haiku", "Other…"]);
}

/// The tool was missing, and the user told where it is.
#[gpui::test]
fn a_new_path_brings_the_models_of_the_tool(cx: &mut TestAppContext) {
    let mut tab = Tab::open(with(AiProviderConfig::claude_agent_cli()), cx);
    tab.wait_for_status();
    tab.cx.run_until_parked();
    assert_eq!(tab.models(), ["Default", "Other…"]);
    assert_eq!(tab.problem(), None, "nobody asked for a list");

    tab.ai.offers_models(["opus"]);
    tab.type_into("ai-binary", "/opt/tools/claude");
    tab.cx.simulate_keystrokes("enter");
    tab.wait_for_models(&["Default", "opus", "Other…"]);
}

#[gpui::test]
fn a_list_that_the_user_asked_for_says_when_it_is_empty(cx: &mut TestAppContext) {
    let mut tab = Tab::open(with(AiProviderConfig::agy_cli()), cx);
    tab.wait_for_status();
    assert!(!tab.shows("ai-model-name"));
    tab.click("ai-list-models");
    tab.wait_to_see("ai-model-name");
    assert!(tab.problem().is_some());
}

#[gpui::test]
fn antigravity_has_models_and_an_effort(cx: &mut TestAppContext) {
    let mut tab = Tab::open_with_models(with(AiProviderConfig::agy_cli()), &["gemini-4-neon"], cx);
    tab.wait_for_models(&["Default", "gemini-4-neon", "Other…"]);
    tab.pick(SettingsWindow::ai_model_picker, "gemini-4-neon");
    tab.pick(SettingsWindow::ai_effort_picker, "Extra High");
    let AiProviderConfig::AgyCli { model, effort, .. } = tab.saved().provider else {
        panic!("Antigravity");
    };
    assert_eq!(model.as_deref(), Some("gemini-4-neon"));
    assert_eq!(effort, Some(AgyEffort::Xhigh));
}

/// `agy models` prints names like this, so people type them.
#[gpui::test]
fn an_effort_in_the_name_of_a_model_goes_to_its_own_menu(cx: &mut TestAppContext) {
    let mut tab = Tab::open(with(AiProviderConfig::agy_cli()), cx);
    tab.wait_for_status();
    let picked = |tab: &Tab, picker: fn(&SettingsWindow) -> &Entity<Select>| {
        let picker = tab.settings.read_with(&tab.cx, |it, _| picker(it).clone());
        picker.read_with(&tab.cx, |it, _| it.labels()[it.selected()].to_string())
    };
    for (typed, effort) in [
        ("gemini-4-neon-xhigh", "Extra High"),
        ("gemini-4-neon-low", "Low"),
    ] {
        tab.pick(SettingsWindow::ai_model_picker, "Other…");
        tab.cx.simulate_keystrokes("secondary-a");
        tab.cx.simulate_input(typed);
        tab.cx.simulate_keystrokes("enter");
        assert_eq!(
            picked(&tab, SettingsWindow::ai_model_picker),
            "gemini-4-neon"
        );
        assert_eq!(picked(&tab, SettingsWindow::ai_effort_picker), effort);
    }
}

#[gpui::test]
fn models_come_from_the_provider_or_the_keyboard(cx: &mut TestAppContext) {
    let mut tab = Tab::open(with(AiProviderConfig::ollama("old")), cx);
    tab.ai.offers_models(["llama3.2", "qwen3"]);
    assert_eq!(tab.ai.calls(), 0, "the list waits until it is asked for");
    tab.click("ai-list-models");
    tab.wait_for_models(&["old", "llama3.2", "qwen3", "Other…"]);
    tab.pick(SettingsWindow::ai_model_picker, "qwen3");
    assert_eq!(tab.saved().provider, AiProviderConfig::ollama("qwen3"));

    tab.pick(SettingsWindow::ai_model_picker, "Other…");
    tab.cx.simulate_keystrokes("secondary-a");
    tab.cx.simulate_input("mistral");
    tab.cx.simulate_keystrokes("enter");
    assert_eq!(tab.saved().provider, AiProviderConfig::ollama("mistral"));
    tab.cx.simulate_keystrokes("down");
    let current = tab.settings.read_with(&tab.cx, |it, _| it.tab());
    assert_eq!(
        current,
        SettingsTab::General,
        "the keyboard is back on the tabs"
    );
}

fn chatgpt_at(server: &MockServer) -> AiProviderConfig {
    AiProviderConfig::ChatGptOAuth {
        auth_base_url: server.uri(),
        api_base_url: format!("{}/v1", server.uri()),
        model: "gpt-5.2".to_string(),
        credential_key: "chatgpt_oauth".to_string(),
    }
}

/// Signs in the way ChatGPT does: it sends the browser back to Pigeon with a code.
#[gpui::test]
fn signing_in_with_chatgpt_goes_through_the_browser(cx: &mut TestAppContext) {
    let server = start_chatgpt(cx);
    let mut tab = Tab::open(with(chatgpt_at(&server)), cx);
    tab.ai.offers_models(["gpt-live"]);
    tab.wait_to_see("ai-sign-in");
    assert_eq!(tab.ai.calls(), 0, "nobody is signed in");

    tab.click("ai-sign-in");
    assert!(tab.shows("ai-sign-in-waiting"));
    let first = eventually(&mut tab.cx, "the browser", |cx| cx.opened_url());
    assert!(first.starts_with(&server.uri()), "{first}");
    tab.click("ai-sign-in-cancel");
    assert!(tab.shows("ai-sign-in"));

    tab.click("ai-sign-in");
    let page = eventually(&mut tab.cx, "the browser", |cx| {
        cx.opened_url().filter(|page| *page != first)
    });
    return_from_browser(&page, &tab.backend);
    tab.wait_to_see("ai-sign-out");
    let account = tab.backend.chatgpt_account().expect("read");
    assert_eq!(account.account_email.as_deref(), Some("me@chatgpt.test"));
    tab.wait_for_models(&["gpt-5.2", "gpt-live", "Other…"]);

    tab.click("tab-General");
    tab.ai.offers_models(["gpt-newer"]);
    tab.click("tab-AI");
    tab.wait_for_models(&["gpt-5.2", "gpt-newer", "Other…"]);

    tab.click("ai-sign-out");
    assert!(tab.shows("ai-sign-in"));
    assert_eq!(tab.models(), ["gpt-5.2", "Other…"], "they went with it");
    assert_eq!(tab.secret("chatgpt_oauth"), None);
}

/// The browser takes a while, and the user looks at something else meanwhile.
#[gpui::test]
fn a_sign_in_goes_on_while_another_tab_is_open(cx: &mut TestAppContext) {
    let server = start_chatgpt(cx);
    let mut tab = Tab::open(with(chatgpt_at(&server)), cx);
    tab.wait_to_see("ai-sign-in");
    tab.click("ai-sign-in");
    let page = eventually(&mut tab.cx, "the browser", |cx| cx.opened_url());

    tab.click("tab-General");
    tab.click("tab-AI");
    assert!(tab.shows("ai-sign-in-waiting"));
    tab.click("tab-General");
    return_from_browser(&page, &tab.backend);
    tab.click("tab-AI");
    tab.wait_to_see("ai-sign-out");
}

#[gpui::test]
fn turning_ai_off_gives_up_a_sign_in(cx: &mut TestAppContext) {
    let server = start_chatgpt(cx);
    let mut tab = Tab::open(with(chatgpt_at(&server)), cx);
    tab.wait_to_see("ai-sign-in");
    tab.click("ai-sign-in");
    let page = eventually(&mut tab.cx, "the browser", |cx| cx.opened_url());

    tab.click("ai-enable");
    let callback = callback_of(&page);
    eventually(&mut tab.cx, "nobody to listen", |_| {
        let address = (callback.host_str()?, callback.port()?);
        std::net::TcpStream::connect(address).is_err().then_some(())
    });
    tab.click("ai-enable");
    tab.wait_to_see("ai-sign-in");
}

#[gpui::test]
fn clearing_the_history_keeps_the_provider(cx: &mut TestAppContext) {
    let mut tab = Tab::open(with(AiProviderConfig::anthropic("claude")), cx);
    tab.wait_to_see("ai-key-save");
    tab.type_into("ai-key", "sk-ant-secret");
    tab.click("ai-key-save");
    let before = tab.saved();
    let sessions = AiSessionStore::for_store(&tab.mailbox.store);
    let (workspace, main) = open_workspace(tab.backend.clone(), cx);
    main.simulate_keystrokes("secondary-j");
    settle(main);
    tab.ai.will([says("Hi."), Script::Hangs]);
    main.simulate_input("Hello");
    main.simulate_keystrokes("enter");
    eventually(main, "the chat to be saved", |_| {
        sessions.load_latest_session().expect("read")
    });
    std::fs::create_dir_all(sessions.agy_harness_dir().join("pigeon-agy")).expect("agy files");
    main.simulate_input("And then?");
    main.simulate_keystrokes("enter");
    let ai = tab.ai.clone();
    eventually(main, "the next request", |_| {
        (ai.hanging() == 1).then_some(())
    });

    tab.click("ai-history-clear");
    assert!(sessions.root().exists(), "it asks first");
    tab.click("ai-history-keep");
    assert!(!tab.shows("ai-history-confirm"));
    tab.click("ai-history-clear");
    tab.click("ai-history-confirm");

    assert!(!sessions.root().exists());
    eventually(&mut tab.cx, "the answer to stop", |_| {
        (ai.given_up() == 1).then_some(())
    });
    let answers = workspace.read_with(&tab.cx, |it, cx| {
        it.ai_chat().expect("a chat").read(cx).answers().len()
    });
    assert_eq!(answers, 0, "the open chat is gone too");
    assert!(!sessions.root().exists(), "and it is not saved again");
    assert_eq!(tab.saved(), before);
    assert_eq!(tab.secret("anthropic").as_deref(), Some("sk-ant-secret"));
}

/// A run that ended badly can leave mail in the files of a tool.
#[gpui::test]
fn old_files_of_tools_go_at_the_next_start(cx: &mut TestAppContext) {
    for (settings, is_kept) in [(AiSettings::default(), true), (ai_on(), false)] {
        let mailbox = Mailbox::open();
        let harness = AiSessionStore::for_store(&mailbox.store).agy_harness_dir();
        let logs = harness.join("pigeon-agy").join("log");
        std::fs::create_dir_all(&logs).expect("a folder");
        let old = std::fs::File::create(logs.join("old.log")).expect("a file");
        let long_ago = std::time::SystemTime::now() - std::time::Duration::from_secs(48 * 3600);
        old.set_modified(long_ago).expect("an old file");
        std::fs::File::create(logs.join("new.log")).expect("a file");

        let backend = FakeAi::default().backend(&mailbox, settings, cx);
        let is_there = |name: &str| logs.join(name).exists();
        if !is_kept {
            eventually(cx, "the old file to go", |_| {
                (!is_there("old.log")).then_some(())
            });
        }
        drop(backend);
        assert_eq!(is_there("old.log"), is_kept);
        assert!(is_there("new.log"));
    }
}

/// Both windows show the same choice.
#[gpui::test]
fn the_main_window_opens_its_ai_tab(cx: &mut TestAppContext) {
    let mailbox = Mailbox::open();
    let ai = FakeAi::default();
    let backend = ai.backend(&mailbox, ai_on(), cx);
    ai.will([support::ai::Script::Fails(
        pigeon_ai::AiError::AuthRequired {
            provider: AiProviderKind::OpenAiCompatible,
            detail: String::new(),
        },
    )]);
    let (_, cx) = open_workspace(backend, cx);
    cx.simulate_keystrokes("secondary-j");
    settle(cx);
    cx.simulate_input("Hello");
    cx.simulate_keystrokes("enter");
    let mut window = cx.clone();
    eventually(cx, "the problem", |_| {
        shows(&mut window, "ai-chat-settings").then_some(())
    });
    click(cx, "ai-chat-settings");
    let (settings, _) = support::only_window::<SettingsWindow>(cx);
    assert_eq!(settings.read_with(cx, |it, _| it.tab()), SettingsTab::Ai);
}

fn start_chatgpt(cx: &mut TestAppContext) -> MockServer {
    cx.update(|cx| pigeon_ui::register_ui(cx).expect("register UI"));
    cx.executor().allow_parking();
    let runtime = cx.update(|cx| cx.global::<pigeon_ui::TokioRuntime>().handle());
    runtime.block_on(async {
        let server = MockServer::start().await;
        let claims = URL_SAFE_NO_PAD.encode(r#"{"sub":"1","email":"me@chatgpt.test"}"#);
        let tokens = json!({
            "id_token": format!("e30.{claims}.sig"),
            "access_token": "access",
            "refresh_token": "refresh",
            "token_type": "Bearer",
            "expires_in": 3600,
        });
        Mock::given(method("POST"))
            .and(path_regex("token$"))
            .respond_with(ResponseTemplate::new(200).set_body_json(tokens))
            .mount(&server)
            .await;
        server
    })
}

fn callback_of(page: &str) -> url::Url {
    let page = url::Url::parse(page).expect("a page");
    let redirect = page.query_pairs().find(|(name, _)| name == "redirect_uri");
    redirect.expect("a way back").1.parse().expect("an address")
}

fn return_from_browser(page: &str, backend: &SqliteMailUiBackend) {
    let mut callback = callback_of(page);
    let page = url::Url::parse(page).expect("a page");
    let state = page.query_pairs().find(|(name, _)| name == "state");
    let state = state.expect("a state").1.to_string();
    callback
        .query_pairs_mut()
        .append_pair("code", "a-code")
        .append_pair("state", &state)
        .append_pair("client_id", "oaiapp_test");
    backend.tokio_handle().block_on(async move {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let address = (
            callback.host_str().expect("host"),
            callback.port().expect("port"),
        );
        let mut stream = tokio::net::TcpStream::connect(address)
            .await
            .expect("Pigeon listens");
        let target = &callback[url::Position::BeforePath..];
        let request =
            format!("GET {target} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n");
        stream.write_all(request.as_bytes()).await.expect("go back");
        let mut answer = String::new();
        stream.read_to_string(&mut answer).await.expect("a page");
    });
}
