use std::path::PathBuf;

use gpui::{
    AnyElement, ClickEvent, Context, Entity, Focusable, SharedString, Task, Window, div,
    prelude::*, px,
};
use noon::{
    Badge, Button, ButtonSize, Dot, NoonAppExt, Segment, SegmentedControl, SegmentedSize,
    SettingRow, Spinner, TypeScale,
};
use pigeon_ai::{
    AgyEffort, AiError, AiProviderConfig, AiProviderKind, DEFAULT_ANTHROPIC_MODEL,
    DEFAULT_CHATGPT_MODEL, DEFAULT_GEMINI_MODEL, DEFAULT_LM_STUDIO_BASE_URL,
    DEFAULT_OLLAMA_BASE_URL, DEFAULT_OPENAI_BASE_URL, DEFAULT_OPENAI_MODEL, ProviderAvailability,
    SecretString, split_agy_model_effort_suffix,
};
use pigeon_store::AI_CUSTOM_SERVER_SLOT;
use url::{Host, Url};

use crate::ai::{self, AiProblem, provider_name};
use crate::ai_settings::{ConnectionCheck, Credential};
use crate::external_urls::open_external_web_url;
use crate::platform_text::host;
use crate::select::{Select, SelectEvent, SelectOption};
use crate::settings::SettingsWindow;
use crate::text_input::TextInput;

const FIELD_WIDTH: f32 = 260.0;
const OTHER_MODEL: &str = "Other…";

pub(crate) const PROVIDERS: [(AiProviderKind, &str); 6] = [
    (AiProviderKind::ChatGptOAuth, "Sign in with ChatGPT"),
    (AiProviderKind::ClaudeAgentCli, "Claude (Claude Code CLI)"),
    (AiProviderKind::AgyCli, "Google Antigravity (agy CLI)"),
    (AiProviderKind::Anthropic, "Anthropic (API Key)"),
    (
        AiProviderKind::OpenAiCompatible,
        "OpenAI / Compatible (API Key)",
    ),
    (AiProviderKind::Gemini, "Google Gemini (API Key)"),
];

const EFFORTS: [(Option<AgyEffort>, &str); 5] = [
    (None, "Default"),
    (Some(AgyEffort::Low), "Low"),
    (Some(AgyEffort::Medium), "Medium"),
    (Some(AgyEffort::High), "High"),
    (Some(AgyEffort::Xhigh), "Extra High"),
];

pub(crate) fn provider_index(kind: AiProviderKind) -> usize {
    let mut providers = PROVIDERS.iter();
    providers.position(|(it, _)| *it == kind).unwrap_or(0)
}

/// How a provider is set up when it is picked for the first time.
fn first_config(kind: AiProviderKind) -> AiProviderConfig {
    match kind {
        AiProviderKind::ChatGptOAuth => AiProviderConfig::chatgpt_oauth(DEFAULT_CHATGPT_MODEL),
        AiProviderKind::ClaudeAgentCli => AiProviderConfig::claude_agent_cli(),
        AiProviderKind::AgyCli => AiProviderConfig::agy_cli(),
        AiProviderKind::Anthropic => AiProviderConfig::anthropic(DEFAULT_ANTHROPIC_MODEL),
        AiProviderKind::OpenAiCompatible => AiProviderConfig::openai(DEFAULT_OPENAI_MODEL),
        AiProviderKind::Gemini => AiProviderConfig::gemini(DEFAULT_GEMINI_MODEL),
    }
}

/// The models to offer before the provider was asked for its list. Tools and ChatGPT are asked as
/// soon as they are ready, so nothing is made up for them.
fn known_models(config: &AiProviderConfig) -> &'static [&'static str] {
    const CLAUDE: [&str; 3] = [
        DEFAULT_ANTHROPIC_MODEL,
        "claude-opus-5-6",
        "claude-sonnet-4-6",
    ];
    match config {
        AiProviderConfig::ChatGptOAuth { .. }
        | AiProviderConfig::ClaudeAgentCli { .. }
        | AiProviderConfig::AgyCli { .. } => &[],
        AiProviderConfig::Anthropic { .. } => &CLAUDE,
        AiProviderConfig::OpenAiCompatible { base_url, .. }
            if base_url == DEFAULT_OPENAI_BASE_URL =>
        {
            &[DEFAULT_OPENAI_MODEL, "gpt-5.1"]
        }
        AiProviderConfig::OpenAiCompatible { .. } => &[],
        AiProviderConfig::Gemini { .. } => &[DEFAULT_GEMINI_MODEL, "gemini-3.1-pro-preview"],
    }
}

fn is_command_line(config: &AiProviderConfig) -> bool {
    matches!(
        config.kind(),
        AiProviderKind::ClaudeAgentCli | AiProviderKind::AgyCli
    )
}

fn model_of(config: &AiProviderConfig) -> Option<&str> {
    let model = match config {
        AiProviderConfig::Anthropic { model, .. }
        | AiProviderConfig::OpenAiCompatible { model, .. }
        | AiProviderConfig::Gemini { model, .. }
        | AiProviderConfig::ChatGptOAuth { model, .. } => model.as_str(),
        AiProviderConfig::ClaudeAgentCli { model, .. } | AiProviderConfig::AgyCli { model, .. } => {
            model.as_deref()?
        }
    };
    (!model.is_empty()).then_some(model)
}

fn set_model(config: &mut AiProviderConfig, chosen: Option<String>) {
    match config {
        AiProviderConfig::Anthropic { model, .. }
        | AiProviderConfig::OpenAiCompatible { model, .. }
        | AiProviderConfig::Gemini { model, .. }
        | AiProviderConfig::ChatGptOAuth { model, .. } => *model = chosen.unwrap_or_default(),
        AiProviderConfig::ClaudeAgentCli { model, .. } | AiProviderConfig::AgyCli { model, .. } => {
            *model = chosen
        }
    }
}

fn binary_of(config: &AiProviderConfig) -> Option<&PathBuf> {
    match config {
        AiProviderConfig::ClaudeAgentCli { binary_path, .. }
        | AiProviderConfig::AgyCli { binary_path, .. } => binary_path.as_ref(),
        _ => None,
    }
}

/// Takes a typed name. Antigravity lists some models once for each effort, and the effort has a
/// menu of its own.
fn name_model(config: &mut AiProviderConfig, name: String) {
    if let AiProviderConfig::AgyCli { model, effort, .. } = config
        && let (base, Some(typed)) = split_agy_model_effort_suffix(&name)
    {
        *model = Some(base.to_string());
        *effort = Some(typed);
        return;
    }
    set_model(config, Some(name));
}

/// Who asks for the list of models.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ModelListing {
    /// The user pressed the button and wants to know what came of it.
    ByUser,
    /// The tab fills its menu. When that fails, the menu stays as it is.
    Automatic,
}

/// The servers that speak the protocol of OpenAI.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Server {
    OpenAi,
    Ollama,
    LmStudio,
    Custom,
}

impl Server {
    const ALL: [Self; 4] = [Self::OpenAi, Self::Ollama, Self::LmStudio, Self::Custom];

    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::OpenAi => "OpenAI",
            Self::Ollama => "Ollama",
            Self::LmStudio => "LM Studio",
            Self::Custom => "Custom",
        }
    }

    /// Where a custom server is.
    pub(crate) fn host(config: &AiProviderConfig) -> Option<SharedString> {
        let AiProviderConfig::OpenAiCompatible { base_url, .. } = config else {
            return None;
        };
        let host = parse_address(base_url)?.host_str()?.to_string();
        Some(host.into())
    }

    pub(crate) fn of(config: &AiProviderConfig) -> Option<Self> {
        let AiProviderConfig::OpenAiCompatible {
            base_url,
            credential_key,
            ..
        } = config
        else {
            return None;
        };
        Some(match (base_url.as_str(), credential_key) {
            (_, Some(key)) if key == AI_CUSTOM_SERVER_SLOT => Self::Custom,
            (DEFAULT_OPENAI_BASE_URL, _) => Self::OpenAi,
            (DEFAULT_OLLAMA_BASE_URL, _) => Self::Ollama,
            (DEFAULT_LM_STUDIO_BASE_URL, _) => Self::LmStudio,
            _ => Self::Custom,
        })
    }

    fn config(self) -> AiProviderConfig {
        match self {
            Self::OpenAi => AiProviderConfig::openai(DEFAULT_OPENAI_MODEL),
            Self::Ollama => AiProviderConfig::ollama(""),
            Self::LmStudio => AiProviderConfig::lm_studio(""),
            // A name of its own keeps the key for OpenAI away from other servers.
            Self::Custom => AiProviderConfig::OpenAiCompatible {
                base_url: String::new(),
                model: String::new(),
                credential_key: Some(AI_CUSTOM_SERVER_SLOT.to_string()),
                requires_api_key: false,
            },
        }
    }
}

fn parse_address(text: &str) -> Option<Url> {
    let url = Url::parse(text).ok()?;
    (matches!(url.scheme(), "http" | "https") && url.has_host()).then_some(url)
}

/// Whether others on the way to the server could read along.
fn is_exposed(address: &str) -> bool {
    parse_address(address).is_some_and(|url| {
        let is_local = match url.host() {
            Some(Host::Domain(name)) => name == "localhost" || name.ends_with(".localhost"),
            Some(Host::Ipv4(ip)) => ip.is_loopback(),
            Some(Host::Ipv6(ip)) => ip.is_loopback(),
            None => false,
        };
        url.scheme() == "http" && !is_local
    })
}

fn field(id: &'static str, input: &Entity<TextInput>) -> gpui::Div {
    div()
        .debug_selector(move || id.to_string())
        .w(px(FIELD_WIDTH))
        .child(input.clone())
}

fn show_text(
    input: &Entity<TextInput>,
    text: &str,
    window: &Window,
    cx: &mut Context<SettingsWindow>,
) {
    if input.read(cx).text() != text {
        input.update(cx, |input, cx| input.set_text(text, window, cx));
    }
}

impl SettingsWindow {
    /// Brings the fields in line with the provider, and drops what was known about the one before.
    pub(crate) fn follow_provider(
        &mut self,
        previous: Option<&AiProviderConfig>,
        config: &AiProviderConfig,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let place = |config: &AiProviderConfig| {
            let address = match config {
                AiProviderConfig::OpenAiCompatible { base_url, .. } => base_url.clone(),
                _ => binary_of(config)
                    .map(|path| path.display().to_string())
                    .unwrap_or_default(),
            };
            let key = config.credential_key().map(str::to_string);
            (config.kind(), key, address)
        };
        self.ai.check = ConnectionCheck::Idle;
        if previous.is_some_and(|previous| place(previous) != place(config)) {
            self.ai.sign_in = None;
        }
        if previous.map(place) != Some(place(config)) {
            self.ai.listing = None;
            self.ai.listed_models.clear();
            self.ai.names_model = model_of(config).is_none() && !is_command_line(config);
            self.read_ai_credential(config, cx);
            self.fill_model_menu(cx);
        }
        if let AiProviderConfig::OpenAiCompatible { base_url, .. } = config {
            show_text(&self.ai.address, base_url, window, cx);
        }
        let binary = binary_of(config).map(|path| path.display().to_string());
        show_text(&self.ai.binary, &binary.unwrap_or_default(), window, cx);
        show_text(
            &self.ai.model_name,
            model_of(config).unwrap_or_default(),
            window,
            cx,
        );
        self.refresh_model_choices(config, cx);
        if let AiProviderConfig::AgyCli { effort, .. } = config {
            let picked = EFFORTS.iter().position(|(it, _)| it == effort).unwrap_or(0);
            let options = EFFORTS.map(|(_, label)| SelectOption::new(label)).to_vec();
            self.ai
                .effort
                .update(cx, |select, cx| select.set_options(options, picked, cx));
        }
        if is_command_line(config) {
            self.check_ai_provider(cx);
        }
    }

    fn refresh_model_choices(&mut self, config: &AiProviderConfig, cx: &mut Context<Self>) {
        let current = model_of(config).map(str::to_string);
        let known = known_models(config).iter().map(ToString::to_string);
        let offered = match self.ai.listed_models.is_empty() {
            true => known.collect(),
            false => self.ai.listed_models.clone(),
        };
        let unlisted = current.clone().filter(|current| !offered.contains(current));
        let choices: Vec<Option<String>> = is_command_line(config)
            .then_some(None)
            .into_iter()
            .chain(unlisted.into_iter().chain(offered).map(Some))
            .collect();
        let picked = choices.iter().position(|it| *it == current).unwrap_or(0);
        let options = choices
            .iter()
            .map(|choice| SelectOption::new(choice.clone().unwrap_or("Default".to_string())))
            .chain([SelectOption::new(OTHER_MODEL)])
            .collect();
        self.ai.model_choices = choices;
        self.ai
            .model
            .update(cx, |select, cx| select.set_options(options, picked, cx));
    }

    fn read_ai_credential(&mut self, config: &AiProviderConfig, cx: &mut Context<Self>) {
        self.ai.credential = Credential::Unknown;
        let Some(name) = config.credential_key().map(str::to_string) else {
            return;
        };
        let is_chatgpt = config.kind() == AiProviderKind::ChatGptOAuth;
        let backend = self.backend.clone();
        let reading = cx.background_executor().spawn(async move {
            if is_chatgpt {
                return backend.chatgpt_account().map(Credential::from).ok();
            }
            match backend.has_ai_key(&name) {
                Ok(true) => Some(Credential::Key),
                Ok(false) => Some(Credential::Missing),
                Err(_) => None,
            }
        });
        self.ai.reading_credential = cx.spawn(async move |this, cx| {
            let credential = reading.await;
            this.update(cx, |this, cx| {
                match credential {
                    Some(credential) => {
                        this.ai.credential = credential;
                        this.fill_model_menu(cx);
                    }
                    None => {
                        this.ai.credential = Credential::Missing;
                        this.ai.problem = Some(
                            concat!(
                                "Pigeon couldn't read the ",
                                host!(vault),
                                ". ",
                                host!(unlock_it),
                                " and open this tab again."
                            )
                            .into(),
                        );
                    }
                }
                cx.notify();
            })
            .ok();
        });
    }

    fn change_provider(
        &mut self,
        change: impl FnOnce(&mut AiProviderConfig),
        cx: &mut Context<Self>,
    ) {
        self.change_ai(|settings| change(&mut settings.provider), cx);
    }

    pub(crate) fn on_ai_provider_picked(
        &mut self,
        _: &Entity<Select>,
        event: &SelectEvent,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let SelectEvent::Picked(index) = *event;
        let Some((kind, _)) = PROVIDERS.get(index).copied() else {
            return;
        };
        let current = self.ai.shown.clone();
        if let Some(current) = current.filter(|current| current.kind() != kind) {
            self.ai.left.insert(current.kind(), current);
            let next = self.ai.left.remove(&kind);
            self.change_provider(|it| *it = next.unwrap_or_else(|| first_config(kind)), cx);
        }
    }

    pub(crate) fn on_ai_model_picked(
        &mut self,
        _: &Entity<Select>,
        event: &SelectEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let SelectEvent::Picked(index) = *event;
        match self.ai.model_choices.get(index).cloned() {
            Some(model) => self.change_provider(|config| set_model(config, model), cx),
            None => {
                self.ai.names_model = true;
                self.ai.model_name.focus_handle(cx).focus(window, cx);
                cx.notify();
            }
        }
    }

    pub(crate) fn on_ai_effort_picked(
        &mut self,
        _: &Entity<Select>,
        event: &SelectEvent,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let SelectEvent::Picked(index) = *event;
        let chosen = EFFORTS.get(index).and_then(|(effort, _)| *effort);
        self.change_provider(
            |config| {
                if let AiProviderConfig::AgyCli { effort, .. } = config {
                    *effort = chosen;
                }
            },
            cx,
        );
    }

    pub(crate) fn save_ai_model_name(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(config) = self.ai.shown.clone().filter(|_| self.ai.names_model) else {
            return;
        };
        let name = self.ai.model_name.read(cx).text().trim().to_string();
        let has_choice = model_of(&config).is_some() || is_command_line(&config);
        self.ai.names_model = name.is_empty() && !has_choice;
        if !name.is_empty() {
            self.change_provider(|config| name_model(config, name), cx);
        }
        self.refresh_model_choices(&ai::settings(cx).provider, cx);
        if !self.ai.names_model && self.ai.model_name.focus_handle(cx).is_focused(window) {
            self.root_focus.focus(window, cx);
        }
        cx.notify();
    }

    pub(crate) fn save_ai_address(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        let is_custom = self.ai.shown.as_ref().and_then(Server::of) == Some(Server::Custom);
        let address = self.ai.address.read(cx).text().trim().to_string();
        if !is_custom || address.is_empty() {
            return;
        }
        if parse_address(&address).is_none() {
            self.ai.problem = Some("Enter an address like http://127.0.0.1:8000/v1".into());
            cx.notify();
            return;
        }
        self.change_provider(
            |config| {
                if let AiProviderConfig::OpenAiCompatible { base_url, .. } = config {
                    *base_url = address;
                }
            },
            cx,
        );
    }

    pub(crate) fn save_ai_binary(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        let path = self.ai.binary.read(cx).text().trim().to_string();
        let path = (!path.is_empty()).then(|| PathBuf::from(path));
        self.change_provider(
            |config| {
                if let AiProviderConfig::ClaudeAgentCli { binary_path, .. }
                | AiProviderConfig::AgyCli { binary_path, .. } = config
                {
                    *binary_path = path;
                }
            },
            cx,
        );
    }

    fn choose_server(&mut self, server: Server, cx: &mut Context<Self>) {
        self.change_provider(|config| *config = server.config(), cx);
    }

    pub(crate) fn save_ai_key(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let name = self.ai.shown.as_ref().and_then(|it| it.credential_key());
        let Some(name) = name.map(str::to_string) else {
            return;
        };
        let key = self.ai.key.read(cx).text().trim().to_string();
        if key.is_empty() {
            return;
        }
        self.root_focus.focus(window, cx);
        match self.backend.save_ai_key(&name, SecretString::new(key)) {
            Ok(()) => {
                self.ai.key.update(cx, |key, cx| key.clear(window, cx));
                self.ai.credential = Credential::Key;
                self.ai.check = ConnectionCheck::Idle;
                self.ai.problem = None;
            }
            Err(err) => {
                tracing::warn!(error = %err, "an AI key was not saved");
                self.ai.problem = Some(
                    concat!(
                        "Couldn't save the key in the ",
                        host!(vault),
                        ". ",
                        host!(unlock_it),
                        " and try again."
                    )
                    .into(),
                );
            }
        }
        cx.notify();
    }

    fn clear_ai_key(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let name = self.ai.shown.as_ref().and_then(|it| it.credential_key());
        let Some(name) = name.map(str::to_string) else {
            return;
        };
        self.root_focus.focus(window, cx);
        match self.backend.clear_ai_key(&name) {
            Ok(()) => {
                self.ai.credential = Credential::Missing;
                self.ai.check = ConnectionCheck::Idle;
                self.ai.problem = None;
            }
            Err(err) => {
                tracing::warn!(error = %err, "an AI key was not deleted");
                self.ai.problem = Some(
                    concat!(
                        "Couldn't delete the key. ",
                        host!(unlock_vault),
                        " and try again."
                    )
                    .into(),
                );
            }
        }
        cx.notify();
    }

    /// Opens ChatGPT in the browser and waits until the user is done there.
    fn sign_in_with_chatgpt(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.root_focus.focus(window, cx);
        self.ai.problem = None;
        let start = self.backend.begin_chatgpt_sign_in();
        self.ai.sign_in = Some(cx.spawn_in(window, async move |this, cx| {
            let account = async {
                let session = start.await?;
                cx.update(|_, cx| open_external_web_url(&session.authorize_url, cx))
                    .ok();
                session.completion.await
            }
            .await;
            this.update(cx, |this, cx| {
                this.ai.sign_in = None;
                match account {
                    Ok(account) => {
                        this.ai.reading_credential = Task::ready(());
                        this.ai.credential = Credential::from(account);
                        this.fill_model_menu(cx);
                    }
                    Err(AiError::Timeout { .. }) => {
                        this.ai.problem = Some("The sign-in took too long. Start it again.".into());
                    }
                    Err(err) => {
                        tracing::warn!(error = %err, "ChatGPT sign-in failed");
                        this.ai.problem =
                            Some("ChatGPT didn't complete the sign-in. Try again.".into());
                    }
                }
                cx.notify();
            })
            .ok();
        }));
        cx.notify();
    }

    fn cancel_chatgpt_sign_in(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.root_focus.focus(window, cx);
        self.ai.sign_in = None;
        cx.notify();
    }

    fn sign_out_of_chatgpt(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.root_focus.focus(window, cx);
        match self.backend.sign_out_of_chatgpt() {
            Ok(()) => {
                self.ai.credential = Credential::Missing;
                self.ai.check = ConnectionCheck::Idle;
                self.ai.listing = None;
                self.ai.listed_models.clear();
                self.ai.problem = None;
                self.refresh_model_choices(&ai::settings(cx).provider, cx);
            }
            Err(err) => {
                tracing::warn!(error = %err, "could not sign out of ChatGPT");
                self.ai.problem = Some(
                    concat!(
                        "Couldn't sign out. ",
                        host!(unlock_vault),
                        " and try again."
                    )
                    .into(),
                );
            }
        }
        cx.notify();
    }

    fn check_ai_provider(&mut self, cx: &mut Context<Self>) {
        let check = self.backend.check_ai_provider();
        let request = cx.spawn(async move |this, cx| {
            let answer = check.await;
            this.update(cx, |this, cx| {
                this.ai.check = match answer {
                    Ok(availability) => ConnectionCheck::Answered(availability),
                    Err(err) => ConnectionCheck::Failed(ai::problem(&err, cx)),
                };
                cx.notify();
            })
            .ok();
        });
        self.ai.check = ConnectionCheck::Running { _request: request };
        cx.notify();
    }

    /// Asks a tool, or the account that is signed in, for its models unless they are known.
    fn fill_model_menu(&mut self, cx: &mut Context<Self>) {
        let is_ready = match self.ai.shown.as_ref().map(AiProviderConfig::kind) {
            Some(AiProviderKind::AgyCli | AiProviderKind::ClaudeAgentCli) => true,
            Some(AiProviderKind::ChatGptOAuth) => {
                matches!(self.ai.credential, Credential::ChatGpt(_))
            }
            _ => false,
        };
        if is_ready && self.ai.listed_models.is_empty() && self.ai.listing.is_none() {
            self.list_ai_models(ModelListing::Automatic, cx);
        }
    }

    fn list_ai_models(&mut self, listing: ModelListing, cx: &mut Context<Self>) {
        let request = self.backend.list_ai_models();
        if listing == ModelListing::ByUser {
            self.ai.problem = None;
        }
        self.ai.listing = Some(cx.spawn(async move |this, cx| {
            let models = request.await;
            this.update(cx, |this, cx| {
                this.ai.listing = None;
                match (models, listing) {
                    (Ok(models), _) if !models.is_empty() => {
                        this.ai.listed_models = models.into_iter().map(|it| it.id).collect();
                        if listing == ModelListing::ByUser {
                            this.ai.names_model = false;
                        }
                        this.refresh_model_choices(&ai::settings(cx).provider, cx);
                    }
                    (Ok(_), ModelListing::ByUser) => {
                        this.ai.problem =
                            Some("This provider lists no models. Type the name of one.".into());
                        this.ai.names_model = true;
                    }
                    (Err(err), ModelListing::ByUser) => {
                        this.ai.problem = Some(ai::problem(&err, cx).message)
                    }
                    (Ok(_), ModelListing::Automatic) => {}
                    (Err(err), ModelListing::Automatic) => {
                        tracing::warn!(error = %err, "the models of the AI provider were not read")
                    }
                }
                cx.notify();
            })
            .ok();
        }));
        cx.notify();
    }

    pub(crate) fn panel_button(
        &self,
        id: &'static str,
        button: Button,
        run: fn(&mut Self, &mut Window, &mut Context<Self>),
        cx: &mut Context<Self>,
    ) -> gpui::Div {
        div().debug_selector(move || id.to_string()).child(
            button.size(ButtonSize::Sm).tab_stop(true).on_click(
                cx.listener(move |this, _: &ClickEvent, window, cx| run(this, window, cx)),
            ),
        )
    }

    fn render_chatgpt_account(&self, cx: &mut Context<Self>) -> SettingRow {
        let row = SettingRow::new("Account");
        if self.ai.sign_in.is_some() {
            let cancel = self.panel_button(
                "ai-sign-in-cancel",
                Button::outline("ai-sign-in-cancel", "Cancel"),
                Self::cancel_chatgpt_sign_in,
                cx,
            );
            return row.description("Waiting for browser sign-in…").control(
                div()
                    .debug_selector(|| "ai-sign-in-waiting".to_string())
                    .flex()
                    .items_center()
                    .gap(px(10.0))
                    .child(Spinner::new().size(14.0))
                    .child(cancel),
            );
        }
        match &self.ai.credential {
            Credential::ChatGpt(email) => {
                let status = match email {
                    Some(email) => format!("Signed in as {email}"),
                    None => "Signed in".to_string(),
                };
                row.description(status).control(self.panel_button(
                    "ai-sign-out",
                    Button::outline("ai-sign-out", "Sign Out"),
                    Self::sign_out_of_chatgpt,
                    cx,
                ))
            }
            Credential::Unknown => row,
            Credential::Missing | Credential::Key => {
                row.description("Not signed in").control(self.panel_button(
                    "ai-sign-in",
                    Button::primary("ai-sign-in", "Sign in with ChatGPT"),
                    Self::sign_in_with_chatgpt,
                    cx,
                ))
            }
        }
    }

    fn render_key_row(&self, is_optional: bool, cx: &mut Context<Self>) -> SettingRow {
        let row = SettingRow::new("API key").description(match is_optional {
            true => concat!(
                "Only if the server asks for one. Kept in your ",
                host!(vault),
                "."
            ),
            false => concat!("Kept in your ", host!(vault)),
        });
        match &self.ai.credential {
            Credential::Unknown => row,
            Credential::Key | Credential::ChatGpt(_) => row.control(
                div()
                    .flex()
                    .items_center()
                    .gap(px(10.0))
                    .child(
                        div()
                            .debug_selector(|| "ai-key-saved".to_string())
                            .child(Badge::new("Saved")),
                    )
                    .child(self.panel_button(
                        "ai-key-clear",
                        Button::outline("ai-key-clear", "Clear"),
                        Self::clear_ai_key,
                        cx,
                    )),
            ),
            Credential::Missing => row.control(
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.0))
                    .child(field("ai-key", &self.ai.key).w(px(200.0)))
                    .child(
                        self.panel_button(
                            "ai-key-save",
                            Button::outline("ai-key-save", "Save")
                                .disabled(self.ai.key.read(cx).text().trim().is_empty()),
                            Self::save_ai_key,
                            cx,
                        ),
                    ),
            ),
        }
    }

    fn render_model_row(&self, cx: &mut Context<Self>) -> SettingRow {
        let choice = match self.ai.names_model {
            true => field("ai-model-name", &self.ai.model_name).into_any_element(),
            false => self.ai.model.clone().into_any_element(),
        };
        let list = self.panel_button(
            "ai-list-models",
            Button::outline("ai-list-models", "List Models"),
            |this, _, cx| this.list_ai_models(ModelListing::ByUser, cx),
            cx,
        );
        SettingRow::new("Model").control(
            div()
                .flex()
                .items_center()
                .gap(px(8.0))
                .children(self.ai.listing.is_some().then(|| Spinner::new().size(14.0)))
                .child(choice)
                .child(list),
        )
    }

    fn render_server_rows(
        &self,
        server: Server,
        config: &AiProviderConfig,
        cx: &mut Context<Self>,
    ) -> Vec<SettingRow> {
        let servers = SegmentedControl::new("ai-server")
            .size(SegmentedSize::Sm)
            .tab_stop(true)
            .segments(Server::ALL.map(|choice| {
                let id = SharedString::from(format!("ai-server-{}", choice.label()));
                Segment::new(id, choice.label())
                    .active(choice == server)
                    .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                        if choice != server {
                            this.choose_server(choice, cx)
                        }
                    }))
            }));
        let mut rows = vec![SettingRow::new("Server").control(servers)];
        let AiProviderConfig::OpenAiCompatible { base_url, .. } = config else {
            return rows;
        };
        match server {
            Server::Custom => {
                let mut address = SettingRow::new("Base URL");
                if is_exposed(base_url) {
                    address = address.description(
                        "This address isn't encrypted. Others on the network could read your mail.",
                    );
                }
                rows.push(address.control(field("ai-address", &self.ai.address)));
                rows.push(self.render_key_row(true, cx));
            }
            Server::OpenAi => rows.push(self.render_key_row(false, cx)),
            Server::Ollama | Server::LmStudio => {}
        }
        rows
    }

    fn render_binary_row(&self, command: &'static str) -> SettingRow {
        SettingRow::new("Path to the tool")
            .description(format!("Only if Pigeon can't find {command} by itself"))
            .control(field("ai-binary", &self.ai.binary))
    }

    fn render_connection_row(
        &self,
        config: &AiProviderConfig,
        cx: &mut Context<Self>,
    ) -> SettingRow {
        let is_tool = is_command_line(config);
        let status = match &self.ai.check {
            ConnectionCheck::Idle => None,
            ConnectionCheck::Running { .. } => Some((Dot::muted(), "Checking…".into())),
            ConnectionCheck::Answered(answer) => {
                let (is_ready, text) = describe(answer, config);
                let dot = if is_ready { Dot::ok() } else { Dot::warn() };
                Some((dot, text))
            }
            ConnectionCheck::Failed(problem) => Some((Dot::warn(), problem.message.clone())),
        };
        let (title, label) = match is_tool {
            true => ("Status", "Check Status"),
            false => ("Connection", "Test Connection"),
        };
        let button = self.panel_button(
            "ai-check",
            Button::outline("ai-check", label),
            |this, _, cx| this.check_ai_provider(cx),
            cx,
        );
        let status = status.map(|(dot, text)| {
            div()
                .debug_selector(|| "ai-status".to_string())
                .max_w(px(300.0))
                .flex()
                .items_center()
                .gap(px(8.0))
                .text_size(px(TypeScale::SM))
                .text_color(cx.noon().colors.text_2)
                .child(div().flex_shrink_0().child(dot.size(8.0)))
                .child(div().min_w_0().child(text))
        });
        SettingRow::new(title).control(
            div()
                .flex()
                .items_center()
                .gap(px(12.0))
                .children(status)
                .child(button),
        )
    }

    pub(crate) fn render_provider_card(
        &self,
        config: &AiProviderConfig,
        cx: &mut Context<Self>,
    ) -> gpui::Div {
        let mut rows = vec![SettingRow::new("Provider").control(self.ai.provider.clone())];
        match config {
            AiProviderConfig::ChatGptOAuth { .. } => rows.push(self.render_chatgpt_account(cx)),
            AiProviderConfig::Anthropic { .. } | AiProviderConfig::Gemini { .. } => {
                rows.push(self.render_key_row(false, cx))
            }
            AiProviderConfig::OpenAiCompatible { .. } => {
                let server = Server::of(config).unwrap_or(Server::Custom);
                rows.extend(self.render_server_rows(server, config, cx));
            }
            AiProviderConfig::ClaudeAgentCli { .. } => rows.push(self.render_binary_row("claude")),
            AiProviderConfig::AgyCli { .. } => rows.push(self.render_binary_row("agy")),
        }
        rows.push(self.render_model_row(cx));
        if matches!(config, AiProviderConfig::AgyCli { .. }) {
            rows.push(SettingRow::new("Effort").control(self.ai.effort.clone()));
        }
        rows.push(self.render_connection_row(config, cx));
        let rows: Vec<AnyElement> = rows
            .into_iter()
            .enumerate()
            .map(|(index, row)| row.hairline_top(index > 0).into_any_element())
            .collect();
        self.render_card(rows, cx)
    }

    /// What the check of the provider said, as the tab shows it.
    pub fn ai_status(&self) -> Option<SharedString> {
        match &self.ai.check {
            ConnectionCheck::Answered(answer) => Some(describe(answer, self.ai.shown.as_ref()?).1),
            ConnectionCheck::Failed(problem) => Some(problem.message.clone()),
            ConnectionCheck::Idle | ConnectionCheck::Running { .. } => None,
        }
    }

    pub fn ai_provider_picker(&self) -> &Entity<Select> {
        &self.ai.provider
    }

    pub fn ai_model_picker(&self) -> &Entity<Select> {
        &self.ai.model
    }

    pub fn ai_effort_picker(&self) -> &Entity<Select> {
        &self.ai.effort
    }

    pub fn ai_problem(&self) -> Option<&SharedString> {
        self.ai.problem.as_ref()
    }
}

fn describe(answer: &ProviderAvailability, config: &AiProviderConfig) -> (bool, SharedString) {
    let kind = config.kind();
    let name = provider_name(kind, config);
    match (
        answer.available,
        answer.authenticated,
        is_command_line(config),
    ) {
        (true, true, true) => (true, "Ready".into()),
        (true, true, false) => (true, "Connected".into()),
        (true, false, _) => {
            let refused = AiError::AuthRequired {
                provider: kind,
                detail: String::new(),
            };
            (false, AiProblem::new(&refused, config).message)
        }
        (false, _, true) => (
            false,
            format!("{name} isn't installed, or its path is wrong").into(),
        ),
        (false, _, false) => (false, format!("{name} can't be reached").into()),
    }
}
