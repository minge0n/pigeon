use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use async_trait::async_trait;
use pigeon_ai::{
    AiCapability, AiError, AiMessage, AiProvider, AiProviderConfig, AiProviderKind, AiRequest,
    AiResponse, AiRuntime, AiSettings, AiStream, AiStreamEvent, CredentialStore, JsonSchemaSpec,
    ProviderAvailability, ProviderFactory, SecretString, TokenUsage,
};
use serde::Deserialize;
use tokio::sync::mpsc;

struct CountingCredentials {
    lookups: AtomicUsize,
    secret: Option<SecretString>,
}

impl CountingCredentials {
    fn new(secret: Option<&str>) -> Self {
        Self {
            lookups: AtomicUsize::new(0),
            secret: secret.map(SecretString::new),
        }
    }

    fn count(&self) -> usize {
        self.lookups.load(Ordering::SeqCst)
    }
}

#[async_trait]
impl CredentialStore for CountingCredentials {
    async fn resolve(&self, _key: &str) -> Result<Option<SecretString>, AiError> {
        self.lookups.fetch_add(1, Ordering::SeqCst);
        Ok(self.secret.clone())
    }
}

struct SpyProvider {
    calls: Arc<AtomicUsize>,
    response_text: String,
    stream_cancelled: Option<Arc<AtomicBool>>,
}

#[async_trait]
impl AiProvider for SpyProvider {
    fn kind(&self) -> AiProviderKind {
        AiProviderKind::Anthropic
    }

    async fn complete(&self, _request: &AiRequest) -> Result<AiResponse, AiError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Ok(AiResponse {
            text: self.response_text.clone(),
            model: "spy-model".to_owned(),
            usage: TokenUsage::default(),
            finish_reason: Some("stop".to_owned()),
        })
    }

    async fn stream(&self, _request: &AiRequest) -> Result<AiStream, AiError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let (tx, rx) = mpsc::channel(4);
        let cancelled_flag = self.stream_cancelled.clone();
        let handle = tokio::spawn(async move {
            let _guard = DropFlag(cancelled_flag);
            let _ = tx.send(AiStreamEvent::Delta("chunk-1".to_owned())).await;
            futures::future::pending::<()>().await;
        });
        Ok(AiStream::from_channel(rx, Some(handle)))
    }

    async fn probe(&self) -> Result<ProviderAvailability, AiError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Ok(ProviderAvailability {
            available: true,
            authenticated: true,
            detail: None,
        })
    }
}

struct DropFlag(Option<Arc<AtomicBool>>);

impl Drop for DropFlag {
    fn drop(&mut self) {
        if let Some(flag) = &self.0 {
            flag.store(true, Ordering::SeqCst);
        }
    }
}

struct SpyFactory {
    builds: AtomicUsize,
    provider_calls: Arc<AtomicUsize>,
    response_text: String,
    stream_cancelled: Option<Arc<AtomicBool>>,
}

impl SpyFactory {
    fn new(response_text: impl Into<String>) -> Self {
        Self {
            builds: AtomicUsize::new(0),
            provider_calls: Arc::new(AtomicUsize::new(0)),
            response_text: response_text.into(),
            stream_cancelled: None,
        }
    }

    fn with_cancel_flag(mut self, flag: Arc<AtomicBool>) -> Self {
        self.stream_cancelled = Some(flag);
        self
    }

    fn build_count(&self) -> usize {
        self.builds.load(Ordering::SeqCst)
    }

    fn call_count(&self) -> usize {
        self.provider_calls.load(Ordering::SeqCst)
    }
}

impl ProviderFactory for SpyFactory {
    fn build(
        &self,
        _config: &AiProviderConfig,
        _api_key: Option<SecretString>,
    ) -> Result<Arc<dyn AiProvider>, AiError> {
        self.builds.fetch_add(1, Ordering::SeqCst);
        Ok(Arc::new(SpyProvider {
            calls: Arc::clone(&self.provider_calls),
            response_text: self.response_text.clone(),
            stream_cancelled: self.stream_cancelled.clone(),
        }))
    }
}

fn sample_request(capability: AiCapability) -> AiRequest {
    AiRequest::new(capability, vec![AiMessage::user("hello")])
}

#[test]
fn default_settings_are_fail_closed_and_deserializing_empty_json_stays_disabled() {
    let default_settings = AiSettings::default();
    assert!(!default_settings.enabled);
    for cap in AiCapability::ALL {
        assert!(!default_settings.is_capability_enabled(cap));
    }

    let from_empty: AiSettings = serde_json::from_str("{}").expect("empty object deserializes");
    assert_eq!(from_empty, default_settings);
    assert!(!from_empty.enabled);
}

#[test]
fn secret_string_redacts_debug_and_display() {
    let secret = SecretString::new("sk-ant-super-secret-key-999");
    let debug_output = format!("{secret:?}");
    let display_output = format!("{secret}");
    assert!(!debug_output.contains("sk-ant"));
    assert!(!display_output.contains("sk-ant"));
    assert_eq!(debug_output, "[REDACTED]");
    assert_eq!(display_output, "[REDACTED]");
    assert_eq!(secret.expose(), "sk-ant-super-secret-key-999");
}

#[tokio::test]
async fn master_kill_switch_blocks_all_operations_before_credentials_or_provider() {
    let settings = AiSettings {
        enabled: false,
        event_extraction: true,
        thread_summary: true,
        nl_search: true,
        compose_assist: true,
        triage_and_guardrails: true,
        ..Default::default()
    };

    let creds = Arc::new(CountingCredentials::new(Some("sk-secret")));
    let factory = Arc::new(SpyFactory::new(r#"{"ok":true}"#));
    let runtime = AiRuntime::with_factory(settings, creds.clone(), factory.clone());

    let req = sample_request(AiCapability::EventExtraction);
    assert!(matches!(
        runtime.complete(&req).await,
        Err(AiError::Disabled)
    ));
    assert!(matches!(runtime.stream(&req).await, Err(AiError::Disabled)));

    #[derive(Debug, Deserialize)]
    struct Dummy {
        #[allow(dead_code)]
        ok: bool,
    }
    assert!(matches!(
        runtime.complete_structured::<Dummy>(&req).await,
        Err(AiError::Disabled)
    ));
    assert!(matches!(runtime.probe().await, Err(AiError::Disabled)));

    assert_eq!(creds.count(), 0);
    assert_eq!(factory.build_count(), 0);
    assert_eq!(factory.call_count(), 0);
}

#[tokio::test]
async fn capability_sub_toggle_blocks_disabled_capability_without_touching_credentials() {
    let settings = AiSettings {
        enabled: true,
        event_extraction: false,
        thread_summary: true,
        ..Default::default()
    };

    let creds = Arc::new(CountingCredentials::new(Some("sk-secret")));
    let factory = Arc::new(SpyFactory::new("summary ok"));
    let runtime = AiRuntime::with_factory(settings, creds.clone(), factory.clone());

    let blocked = sample_request(AiCapability::EventExtraction);
    assert!(matches!(
        runtime.complete(&blocked).await,
        Err(AiError::Disabled)
    ));
    assert_eq!(creds.count(), 0);
    assert_eq!(factory.build_count(), 0);
    assert_eq!(factory.call_count(), 0);

    let allowed = sample_request(AiCapability::ThreadSummary);
    let response = runtime
        .complete(&allowed)
        .await
        .expect("enabled capability succeeds");
    assert_eq!(response.text, "summary ok");
    assert_eq!(creds.count(), 1);
    assert_eq!(factory.build_count(), 1);
    assert_eq!(factory.call_count(), 1);
}

#[tokio::test]
async fn structured_completion_validates_and_deserializes_json_output() {
    #[derive(Debug, Deserialize, PartialEq, Eq)]
    struct Parsed {
        title: String,
        count: u32,
    }

    let settings = AiSettings {
        enabled: true,
        ..Default::default()
    };

    let creds = Arc::new(CountingCredentials::new(Some("sk-secret")));
    let factory = Arc::new(SpyFactory::new(
        "```json\n{\"title\":\"Sync\",\"count\":2}\n```",
    ));
    let runtime = AiRuntime::with_factory(settings.clone(), creds.clone(), factory);

    let req = sample_request(AiCapability::EventExtraction).with_response_schema(
        JsonSchemaSpec::new("parsed", serde_json::json!({"type": "object"})),
    );
    let result = runtime
        .complete_structured::<Parsed>(&req)
        .await
        .expect("valid json deserializes");
    assert_eq!(
        result.value,
        Parsed {
            title: "Sync".to_owned(),
            count: 2
        }
    );

    let bad_factory = Arc::new(SpyFactory::new("not valid json at all"));
    let bad_runtime = AiRuntime::with_factory(settings, creds, bad_factory);
    let err = bad_runtime
        .complete_structured::<Parsed>(&req)
        .await
        .expect_err("invalid json fails cleanly");
    assert!(matches!(err, AiError::StructuredOutputInvalid { .. }));
}

#[tokio::test]
async fn dropping_ai_stream_aborts_producer_task() {
    let settings = AiSettings {
        enabled: true,
        ..Default::default()
    };

    let cancelled = Arc::new(AtomicBool::new(false));
    let creds = Arc::new(CountingCredentials::new(Some("sk-secret")));
    let factory = Arc::new(SpyFactory::new("").with_cancel_flag(Arc::clone(&cancelled)));
    let runtime = AiRuntime::with_factory(settings, creds, factory);

    let mut stream = runtime
        .stream(&sample_request(AiCapability::ComposeAssist))
        .await
        .expect("stream starts");
    let first = stream.recv().await.expect("first delta arrives");
    assert!(matches!(first, AiStreamEvent::Delta(ref d) if d == "chunk-1"));

    drop(stream);
    tokio::time::sleep(std::time::Duration::from_millis(30)).await;
    assert!(cancelled.load(Ordering::SeqCst));
}
