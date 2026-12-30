//! An AI provider that says what a test tells it to. Everything above it is the real thing: the
//! store, the tools, and the loop that lets a model use them.
#![allow(
    dead_code,
    reason = "each test target compiles this module and uses its own part"
)]

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use gpui::TestAppContext;
use pigeon_ai::{
    AiError, AiModelInfo, AiProvider, AiProviderConfig, AiProviderKind, AiRequest, AiResponse,
    AiSettings, AiStream, ChatImageAttachment, ChatTranscriptMessage, ProviderAvailability,
    ProviderFactory, ProviderToolTurnRequest, ProviderToolTurnResponse, SecretString, TokenUsage,
    ToolCallRequest,
};
use pigeon_ui::{MailUiBackend, SqliteMailUiBackend, TokioRuntime};
use serde_json::Value;

use super::Mailbox;

/// One answer of the provider.
pub enum Script {
    Says(String),
    /// Uses tools, given as names and arguments.
    Uses(Vec<(&'static str, Value)>),
    Fails(AiError),
    /// Never answers. The request ends when the app gives it up.
    Hangs,
    /// Answers once the test opens the gate.
    SaysLater(String, tokio::sync::oneshot::Receiver<()>),
}

/// Holds an answer back until the test lets it go.
pub struct Gate(tokio::sync::oneshot::Sender<()>);

impl Gate {
    pub fn open(self) {
        self.0.send(()).expect("the request still waits");
    }
}

pub fn says(text: impl Into<String>) -> Script {
    Script::Says(text.into())
}

pub fn answers(json: Value) -> Script {
    Script::Says(json.to_string())
}

pub fn uses(tool: &'static str, arguments: Value) -> Script {
    Script::Uses(vec![(tool, arguments)])
}

#[derive(Default)]
struct Recorded {
    script: VecDeque<Script>,
    availability: Option<ProviderAvailability>,
    models: Vec<&'static str>,
    /// Everything asked of a provider: requests, checks and model lists.
    calls: usize,
    configs: Vec<AiProviderConfig>,
    keys: Vec<Option<String>>,
    prompts: Vec<String>,
    system_prompts: Vec<String>,
    /// The questions of the user in the latest request of a chat.
    questions: Vec<String>,
    /// The images in that request, each with its question.
    images: Vec<(String, ChatImageAttachment)>,
    tool_results: Vec<(String, Value)>,
    hanging: usize,
    given_up: usize,
}

#[derive(Clone, Default)]
pub struct FakeAi(Arc<Mutex<Recorded>>);

/// Counts a request that the app dropped before it was answered.
struct GiveUp(FakeAi);

impl Drop for GiveUp {
    fn drop(&mut self) {
        let mut state = self.0.0.lock().expect("fake AI");
        state.hanging -= 1;
        state.given_up += 1;
    }
}

impl FakeAi {
    pub fn will(&self, script: impl IntoIterator<Item = Script>) {
        self.0.lock().expect("fake AI").script.extend(script);
    }

    pub fn will_say_later(&self, text: &str) -> Gate {
        let (gate, opened) = tokio::sync::oneshot::channel();
        self.will([Script::SaysLater(text.to_string(), opened)]);
        Gate(gate)
    }

    pub fn is_available(&self, available: bool, authenticated: bool) {
        self.0.lock().expect("fake AI").availability = Some(ProviderAvailability {
            available,
            authenticated,
            detail: None,
        });
    }

    pub fn offers_models(&self, models: impl IntoIterator<Item = &'static str>) {
        self.0.lock().expect("fake AI").models = models.into_iter().collect();
    }

    pub fn calls(&self) -> usize {
        self.0.lock().expect("fake AI").calls
    }

    /// Requests that wait for an answer right now.
    pub fn hanging(&self) -> usize {
        self.0.lock().expect("fake AI").hanging
    }

    pub fn given_up(&self) -> usize {
        self.0.lock().expect("fake AI").given_up
    }

    pub fn last_config(&self) -> Option<AiProviderConfig> {
        self.0.lock().expect("fake AI").configs.last().cloned()
    }

    pub fn last_key(&self) -> Option<String> {
        let state = self.0.lock().expect("fake AI");
        state.keys.last().cloned().flatten()
    }

    pub fn last_prompt(&self) -> String {
        let state = self.0.lock().expect("fake AI");
        state.prompts.last().cloned().unwrap_or_default()
    }

    pub fn last_system(&self) -> String {
        let state = self.0.lock().expect("fake AI");
        state.system_prompts.last().cloned().unwrap_or_default()
    }

    pub fn questions(&self) -> Vec<String> {
        self.0.lock().expect("fake AI").questions.clone()
    }

    pub fn images(&self) -> Vec<(String, ChatImageAttachment)> {
        self.0.lock().expect("fake AI").images.clone()
    }

    /// What a tool told the model, the newest first.
    pub fn tool_result(&self, tool: &str) -> Option<Value> {
        let state = self.0.lock().expect("fake AI");
        let mut results = state.tool_results.iter().rev();
        results
            .find(|(name, _)| name == tool)
            .map(|(_, content)| content.clone())
    }

    /// The app's backend on this mailbox, with AI set the way a user left it.
    pub fn backend(
        &self,
        mailbox: &Mailbox,
        settings: AiSettings,
        cx: &mut TestAppContext,
    ) -> Arc<SqliteMailUiBackend> {
        self.backend_with(mailbox, settings, |backend| backend, cx)
    }

    pub fn backend_with(
        &self,
        mailbox: &Mailbox,
        settings: AiSettings,
        set_up: impl FnOnce(SqliteMailUiBackend) -> SqliteMailUiBackend,
        cx: &mut TestAppContext,
    ) -> Arc<SqliteMailUiBackend> {
        cx.executor().allow_parking();
        let runtime = cx.update(|cx| {
            if !cx.has_global::<TokioRuntime>() {
                pigeon_ui::register_ui(cx).expect("register UI");
            }
            cx.global::<TokioRuntime>().handle()
        });
        mailbox.store.set_ai_settings(&settings).expect("settings");
        let backend = SqliteMailUiBackend::new(mailbox.store.clone(), runtime);
        let backend = set_up(backend.with_ai_providers(Arc::new(self.clone())));
        let backend = Arc::new(backend);
        assert_eq!(backend.ai_settings(), settings);
        backend
    }

    async fn answer(&self) -> Result<Script, AiError> {
        let next = {
            let mut state = self.0.lock().expect("fake AI");
            state.script.pop_front()
        };
        match next.expect("the test scripted enough answers") {
            Script::Fails(err) => Err(err),
            Script::Hangs => {
                self.0.lock().expect("fake AI").hanging += 1;
                let _given_up = GiveUp(self.clone());
                std::future::pending().await
            }
            Script::SaysLater(text, opened) => {
                opened.await.expect("the test opens the gate");
                Ok(Script::Says(text))
            }
            answer => Ok(answer),
        }
    }
}

pub fn ai_on() -> AiSettings {
    AiSettings {
        enabled: true,
        provider: AiProviderConfig::ollama("test-model"),
        ..AiSettings::default()
    }
}

impl ProviderFactory for FakeAi {
    fn build(
        &self,
        config: &AiProviderConfig,
        api_key: Option<SecretString>,
    ) -> Result<Arc<dyn AiProvider>, AiError> {
        let mut state = self.0.lock().expect("fake AI");
        state.configs.push(config.clone());
        let key = api_key.map(|key| key.expose().to_string());
        state.keys.push(key);
        Ok(Arc::new(self.clone()))
    }
}

#[async_trait]
impl AiProvider for FakeAi {
    fn kind(&self) -> AiProviderKind {
        self.last_config()
            .map_or(AiProviderKind::OpenAiCompatible, |config| config.kind())
    }

    async fn complete(&self, request: &AiRequest) -> Result<AiResponse, AiError> {
        {
            let mut state = self.0.lock().expect("fake AI");
            state.calls += 1;
            let messages = request.messages.iter();
            let prompt: Vec<_> = messages.map(|it| it.content.clone()).collect();
            state.prompts.push(prompt.join("\n"));
            let system = request.system_prompt.clone();
            state.system_prompts.push(system.unwrap_or_default());
        }
        let Script::Says(text) = self.answer().await? else {
            panic!("only a chat can use tools");
        };
        Ok(AiResponse {
            text,
            model: "test-model".to_string(),
            usage: TokenUsage::default(),
            finish_reason: None,
        })
    }

    async fn stream(&self, _: &AiRequest) -> Result<AiStream, AiError> {
        Err(AiError::InvalidRequest(
            "the app does not stream single answers".to_string(),
        ))
    }

    async fn probe(&self) -> Result<ProviderAvailability, AiError> {
        let mut state = self.0.lock().expect("fake AI");
        state.calls += 1;
        Ok(state.availability.clone().unwrap_or(ProviderAvailability {
            available: true,
            authenticated: true,
            detail: None,
        }))
    }

    async fn list_models(&self) -> Result<Vec<AiModelInfo>, AiError> {
        let mut state = self.0.lock().expect("fake AI");
        state.calls += 1;
        let models = state.models.iter();
        Ok(models
            .map(|id| AiModelInfo {
                id: id.to_string(),
                display_name: None,
                owned_by: None,
            })
            .collect())
    }

    async fn complete_tool_turn(
        &self,
        request: &ProviderToolTurnRequest,
    ) -> Result<ProviderToolTurnResponse, AiError> {
        {
            let mut state = self.0.lock().expect("fake AI");
            state.calls += 1;
            state.tool_results.clear();
            state.questions.clear();
            state.images.clear();
            for (index, message) in request.messages.iter().enumerate() {
                match message {
                    ChatTranscriptMessage::User { content } => {
                        state.questions.push(content.clone());
                        let images = request.images_for_message(index).iter().cloned();
                        let images = images.map(|image| (content.clone(), image));
                        state.images.extend(images);
                    }
                    ChatTranscriptMessage::ToolResult(result) => state
                        .tool_results
                        .push((result.tool_name.clone(), result.content.clone())),
                    ChatTranscriptMessage::Assistant { .. } => {}
                }
            }
        }
        let (text, tool_calls) = match self.answer().await? {
            Script::Uses(tools) => {
                let calls = tools.into_iter().enumerate();
                let calls = calls.map(|(index, (name, arguments))| ToolCallRequest {
                    call_id: format!("call-{index}-{name}"),
                    name: name.to_string(),
                    arguments,
                    thought_signature: None,
                });
                (String::new(), calls.collect())
            }
            Script::Says(text) => (text, Vec::new()),
            Script::Fails(_) | Script::Hangs | Script::SaysLater(..) => {
                unreachable!("answered above")
            }
        };
        Ok(ProviderToolTurnResponse {
            text,
            tool_calls,
            model: "test-model".to_string(),
            usage: TokenUsage::default(),
            finish_reason: None,
        })
    }
}
