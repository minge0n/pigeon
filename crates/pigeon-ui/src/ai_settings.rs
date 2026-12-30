use std::collections::HashMap;

use gpui::{
    AnyElement, App, ClickEvent, Context, Entity, Focusable, Role, SharedString, Subscription,
    Task, Window, div, prelude::*, px,
};
use noon::{Button, HelpText, NoonAppExt, SettingRow, Switch, TypeScale};
use pigeon_ai::{
    AiOutputLanguage, AiProviderConfig, AiProviderKind, AiSettings, ProviderAvailability,
};
use pigeon_store::ChatGptAccountStatus;

use crate::account_card::render_question_text;
use crate::ai::{self, AiProblem};
use crate::ai_provider_settings::{PROVIDERS, provider_index};
use crate::platform_text::host;
use crate::select::{Select, SelectEvent, SelectOption};
use crate::settings::{SettingsTab, SettingsWindow};
use crate::text_input::{TextInput, TextInputEvent};

const PICKER_WIDTH: f32 = 260.0;

/// What the Keychain has for the chosen provider.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Credential {
    Unknown,
    Missing,
    Key,
    ChatGpt(Option<String>),
}

pub(crate) enum ConnectionCheck {
    Idle,
    Running { _request: Task<()> },
    Answered(ProviderAvailability),
    Failed(AiProblem),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HistoryClearing {
    Idle,
    Asking,
    Done,
}

/// The AI tab. Everything that runs here stops when its task is dropped.
pub(crate) struct AiPanel {
    pub(crate) provider: Entity<Select>,
    pub(crate) model: Entity<Select>,
    /// What the model list offers, in order. `None` leaves the choice to a command-line tool.
    pub(crate) model_choices: Vec<Option<String>>,
    pub(crate) model_name: Entity<TextInput>,
    /// Whether the user types the name of a model instead of picking one.
    pub(crate) names_model: bool,
    /// The models that the provider has for this user.
    pub(crate) listed_models: Vec<String>,
    pub(crate) listing: Option<Task<()>>,
    pub(crate) effort: Entity<Select>,
    pub(crate) key: Entity<TextInput>,
    pub(crate) address: Entity<TextInput>,
    pub(crate) binary: Entity<TextInput>,
    pub(crate) credential: Credential,
    pub(crate) reading_credential: Task<()>,
    pub(crate) sign_in: Option<Task<()>>,
    pub(crate) check: ConnectionCheck,
    /// How the other providers were set up before the user left them.
    pub(crate) left: HashMap<AiProviderKind, AiProviderConfig>,
    /// The provider that the fields show.
    pub(crate) shown: Option<AiProviderConfig>,
    pub(crate) problem: Option<SharedString>,
    language: Entity<Select>,
    history: HistoryClearing,
    _events: Vec<Subscription>,
}

/// Runs `commit` when the user is done with a field: on Return and when the field loses the
/// keyboard.
fn commit_when_done(
    field: &Entity<TextInput>,
    commit: fn(&mut SettingsWindow, &mut Window, &mut Context<SettingsWindow>),
    window: &mut Window,
    cx: &mut Context<SettingsWindow>,
) -> [Subscription; 2] {
    let typing = cx.subscribe_in(
        field,
        window,
        move |this, _, event, window, cx| match event {
            TextInputEvent::Submitted(_) => commit(this, window, cx),
            TextInputEvent::TabPressed => window.focus_next(cx),
            TextInputEvent::BackTabPressed => window.focus_prev(cx),
            TextInputEvent::Cancelled => this.root_focus.focus(window, cx),
            TextInputEvent::Changed(_) | TextInputEvent::BackspaceOnEmpty => {}
        },
    );
    let focus = field.focus_handle(cx);
    [typing, cx.on_blur(&focus, window, commit)]
}

impl AiPanel {
    pub(crate) fn new(window: &mut Window, cx: &mut Context<SettingsWindow>) -> Self {
        let providers = PROVIDERS
            .map(|(_, label)| SelectOption::new(label))
            .to_vec();
        let mut select = |id: &'static str, name: &'static str, options| {
            cx.new(|cx| Select::new(id, name, options, 0, cx).width(PICKER_WIDTH))
        };
        let provider = select("ai-provider", "Provider", providers);
        let model = select("ai-model", "Model", Vec::new());
        let effort = select("ai-effort", "Effort", Vec::new());
        let languages = AiOutputLanguage::ALL.map(|language| SelectOption::new(language.label()));
        let language = select("ai-language", "Response language", languages.to_vec());
        let model_name = cx.new(|cx| TextInput::new("Model name", window, cx));
        let key = cx.new(|cx| TextInput::new_masked("Paste your key", window, cx));
        let address = cx.new(|cx| TextInput::new("http://127.0.0.1:8000/v1", window, cx));
        let binary = cx.new(|cx| TextInput::new("Found automatically", window, cx));
        let mut events = vec![
            cx.subscribe_in(&provider, window, SettingsWindow::on_ai_provider_picked),
            cx.subscribe_in(&model, window, SettingsWindow::on_ai_model_picked),
            cx.subscribe_in(&effort, window, SettingsWindow::on_ai_effort_picked),
            cx.subscribe_in(&language, window, SettingsWindow::on_ai_language_picked),
            cx.subscribe_in(&key, window, |this, _, event, window, cx| match event {
                TextInputEvent::Submitted(_) => this.save_ai_key(window, cx),
                TextInputEvent::TabPressed => window.focus_next(cx),
                TextInputEvent::BackTabPressed => window.focus_prev(cx),
                TextInputEvent::Cancelled => this.root_focus.focus(window, cx),
                TextInputEvent::Changed(_) => cx.notify(),
                TextInputEvent::BackspaceOnEmpty => {}
            }),
        ];
        events.extend(commit_when_done(
            &model_name,
            SettingsWindow::save_ai_model_name,
            window,
            cx,
        ));
        events.extend(commit_when_done(
            &address,
            SettingsWindow::save_ai_address,
            window,
            cx,
        ));
        events.extend(commit_when_done(
            &binary,
            SettingsWindow::save_ai_binary,
            window,
            cx,
        ));
        Self {
            provider,
            model,
            model_choices: Vec::new(),
            model_name,
            names_model: false,
            listed_models: Vec::new(),
            listing: None,
            effort,
            key,
            address,
            binary,
            credential: Credential::Unknown,
            reading_credential: Task::ready(()),
            sign_in: None,
            check: ConnectionCheck::Idle,
            left: HashMap::new(),
            shown: None,
            problem: None,
            language,
            history: HistoryClearing::Idle,
            _events: events,
        }
    }

    /// Gives up every request and forgets what they said. A sign-in goes on in the browser, and so
    /// it does here.
    fn let_go(&mut self) {
        self.listing = None;
        self.reading_credential = Task::ready(());
        self.check = ConnectionCheck::Idle;
        self.credential = Credential::Unknown;
        self.listed_models.clear();
        self.names_model = false;
        self.shown = None;
        self.history = HistoryClearing::Idle;
    }

    /// Takes the question back. Returns whether there was one.
    pub(crate) fn stop_clearing_history(&mut self) -> bool {
        let was_asking = self.history == HistoryClearing::Asking;
        if was_asking {
            self.history = HistoryClearing::Idle;
        }
        was_asking
    }
}

impl From<ChatGptAccountStatus> for Credential {
    fn from(account: ChatGptAccountStatus) -> Self {
        match account.signed_in {
            true => Self::ChatGpt(account.account_email),
            false => Self::Missing,
        }
    }
}

type FeatureFlip = fn(&mut AiSettings) -> &mut bool;

const FEATURES: [(&str, &str, &str, FeatureFlip); 5] = [
    (
        "ai-feature-chat",
        "AI Chat sidebar",
        "Answers questions about your mail and calendar",
        |settings| &mut settings.sidebar_chat,
    ),
    (
        "ai-feature-summary",
        "Conversation summaries",
        "Lists decisions, open questions, and action items",
        |settings| &mut settings.thread_summary,
    ),
    (
        "ai-feature-events",
        "Calendar event extraction",
        "Fills in a new event from a message",
        |settings| &mut settings.event_extraction,
    ),
    (
        "ai-feature-search",
        "Search with AI",
        "Turns your words into a search filter",
        |settings| &mut settings.nl_search,
    ),
    (
        "ai-feature-writing",
        "Reply & writing help",
        "Drafts replies and rewrites your text",
        |settings| &mut settings.compose_assist,
    ),
];

impl SettingsWindow {
    pub(crate) fn change_ai(
        &mut self,
        change: impl FnOnce(&mut AiSettings),
        cx: &mut Context<Self>,
    ) {
        let mut settings = ai::settings(cx);
        change(&mut settings);
        let saved = ai::change_settings(self.backend.as_ref(), settings, cx);
        self.ai.problem = saved.err().map(|err| {
            tracing::warn!(error = %err, "the AI settings were not saved");
            "Couldn't save this choice. Try again.".into()
        });
        cx.notify();
    }

    /// Shows the settings as they are now. The Keychain and the tools of a provider are only
    /// asked while the user looks at this tab with AI on.
    pub(crate) fn refresh_ai_tab(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        cx.notify();
        let settings = ai::settings(cx);
        if !settings.enabled {
            self.ai.sign_in = None;
        }
        if !settings.enabled || self.tab() != SettingsTab::Ai {
            self.ai.let_go();
            return;
        }
        self.show_ai_language(settings.output_language, cx);
        let config = settings.provider;
        let previous = self.ai.shown.replace(config.clone());
        if previous.as_ref() == Some(&config) {
            return;
        }
        let picked = provider_index(config.kind());
        self.ai.provider.update(cx, |provider, cx| {
            let options = PROVIDERS.map(|(_, label)| SelectOption::new(label));
            provider.set_options(options.to_vec(), picked, cx)
        });
        self.follow_provider(previous.as_ref(), &config, window, cx);
    }

    fn show_ai_language(&self, language: AiOutputLanguage, cx: &mut Context<Self>) {
        let mut languages = AiOutputLanguage::ALL.into_iter();
        let picked = languages.position(|it| it == language).unwrap_or(0);
        self.ai.language.update(cx, |select, cx| {
            let options = AiOutputLanguage::ALL.map(|it| SelectOption::new(it.label()));
            select.set_options(options.to_vec(), picked, cx);
        });
    }

    fn on_ai_language_picked(
        &mut self,
        _: &Entity<Select>,
        event: &SelectEvent,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let SelectEvent::Picked(index) = *event;
        if let Some(language) = AiOutputLanguage::ALL.get(index).copied() {
            self.change_ai(|settings| settings.output_language = language, cx);
        }
    }

    pub fn ai_language_picker(&self) -> &Entity<Select> {
        &self.ai.language
    }

    fn render_feature_switches(&self, settings: &AiSettings, cx: &mut Context<Self>) -> AnyElement {
        let rows =
            FEATURES
                .into_iter()
                .enumerate()
                .map(|(index, (id, title, description, flip))| {
                    let is_on = *flip(&mut settings.clone());
                    let switch =
                        Switch::new(id)
                            .checked(is_on)
                            .tab_stop(true)
                            .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                                this.change_ai(|settings| *flip(settings) = !is_on, cx)
                            }));
                    SettingRow::new(title)
                        .description(description)
                        .control(div().debug_selector(move || id.to_string()).child(switch))
                        .hairline_top(index > 0)
                        .into_any_element()
                });
        let language = SettingRow::new("Response language")
            .description("For chats, summaries, and writing help")
            .control(
                div()
                    .debug_selector(|| "ai-language".to_string())
                    .child(self.ai.language.clone()),
            )
            .hairline_top(true)
            .into_any_element();
        self.render_card(rows.chain([language]).collect(), cx)
            .into_any_element()
    }

    fn ask_to_clear_ai_history(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        self.ai.history = HistoryClearing::Asking;
        cx.notify();
    }

    fn keep_ai_history(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.root_focus.focus(window, cx);
        self.ai.stop_clearing_history();
        cx.notify();
    }

    fn clear_ai_history(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.root_focus.focus(window, cx);
        self.ai.history = HistoryClearing::Idle;
        self.ai.problem = None;
        ai::forget_chats(cx);
        // By then the open chat has stopped its answer, which could still write to these files.
        cx.defer_in(window, |this, _, cx| {
            match this.backend.clear_ai_history() {
                Ok(()) => this.ai.history = HistoryClearing::Done,
                Err(err) => {
                    tracing::warn!(error = %err, "the AI history was not cleared");
                    this.ai.problem =
                        Some("Couldn't clear all of the AI history. Try again.".into());
                }
            }
            cx.notify();
        });
        cx.notify();
    }

    fn render_history(&self, cx: &mut Context<Self>) -> AnyElement {
        if self.ai.history == HistoryClearing::Asking {
            let consequence = "Your chats can't be brought back. The provider and its key stay.";
            let question =
                render_question_text("Clear the AI history?", Some(consequence.to_string()), cx);
            let keep = Button::outline("ai-history-keep", "Keep");
            let confirm = Button::danger("ai-history-confirm", "Clear AI History");
            let row = div()
                .py(px(12.0))
                .flex()
                .items_center()
                .gap(px(8.0))
                .child(question)
                .child(self.panel_button("ai-history-keep", keep, Self::keep_ai_history, cx))
                .child(self.panel_button(
                    "ai-history-confirm",
                    confirm,
                    Self::clear_ai_history,
                    cx,
                ));
            return self
                .render_card(vec![row.into_any_element()], cx)
                .into_any_element();
        }
        let description = match self.ai.history {
            HistoryClearing::Done => "AI history cleared",
            HistoryClearing::Idle | HistoryClearing::Asking => {
                concat!(
                    "Chats and the files of command-line tools, kept on this ",
                    host!(computer)
                )
            }
        };
        let clear = Button::outline("ai-history-clear", "Clear AI History…");
        let row = SettingRow::new("Saved AI history")
            .description(description)
            .control(self.panel_button(
                "ai-history-clear",
                clear,
                Self::ask_to_clear_ai_history,
                cx,
            ));
        self.render_card(vec![row.into_any_element()], cx)
            .into_any_element()
    }

    fn render_ai_problem(&self, cx: &App) -> Option<AnyElement> {
        let problem = self.ai.problem.clone()?;
        Some(
            div()
                .id("ai-problem")
                .debug_selector(|| "ai-problem".to_string())
                .role(Role::Alert)
                .text_size(px(TypeScale::SM))
                .text_color(cx.noon().colors.danger.text)
                .child(problem)
                .into_any_element(),
        )
    }

    pub(crate) fn render_ai(&self, cx: &mut Context<Self>) -> AnyElement {
        let settings = ai::settings(cx);
        let is_on = settings.enabled;
        let switch = Switch::new("ai-enable")
            .checked(is_on)
            .tab_stop(true)
            .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                this.change_ai(|settings| settings.enabled = !is_on, cx)
            }));
        let master = SettingRow::new("Enable AI")
            .description("Turn off to remove all AI buttons, panels, and connections from Pigeon.")
            .control(
                div()
                    .debug_selector(|| "ai-enable".to_string())
                    .child(switch),
            );
        let tab = div()
            .flex()
            .flex_col()
            .gap(px(24.0))
            .child(self.render_card(vec![master.into_any_element()], cx))
            .children(self.render_ai_problem(cx));
        if !is_on {
            return tab.into_any_element();
        }
        let provider = div()
            .flex()
            .flex_col()
            .gap(px(8.0))
            .child(self.render_provider_card(&settings.provider, cx))
            .child(HelpText::new(
                "Pigeon sends mail and calendar details to this provider only when you use an AI \
                 feature. For a Google account, use a local model or a plan that doesn't train on \
                 your data.",
            ));
        let features = self.render_feature_switches(&settings, cx);
        let history = self.render_history(cx);
        tab.child(
            self.render_section("Provider", provider, cx)
                .debug_selector(|| "ai-provider-section".to_string()),
        )
        .child(
            self.render_section("Features", features, cx)
                .debug_selector(|| "ai-features-section".to_string()),
        )
        .child(self.render_section("History", history, cx))
        .into_any_element()
    }
}
