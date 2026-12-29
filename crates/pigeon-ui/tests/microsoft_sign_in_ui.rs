//! Microsoft sign-in in onboarding and Settings, on the real backend and its loopback listener. A
//! Microsoft on this Mac answers, and the test plays the part of the browser.

mod support;

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use gpui::{KeyUpEvent, Keystroke, Modifiers, TestAppContext, VisualTestContext, WindowHandle};
use pigeon_connector::microsoft_graph::oauth::{
    MICROSOFT_CALENDARS_READWRITE_SCOPE, MICROSOFT_MAIL_READWRITE_SCOPE, pkce_s256_challenge,
};
use pigeon_connector::microsoft_graph::{MicrosoftOAuthClientConfig, MicrosoftOAuthCredentials};
use pigeon_connector::{
    DEFAULT_AUTODISCOVER_TIMEOUT, DnsError, DnsResolver, MxRecord, SrvRecord,
    autodiscover_domain_with_resolver,
};
use pigeon_core::model::{Account, ProviderKind, SyncState};
use pigeon_store::{
    MemoryCredentialVault, PimStore, StoreConfig, get_vault_json, microsoft_oauth_key,
};
use pigeon_ui::sqlite_backend::{DomainLookup, MicrosoftServices};
use pigeon_ui::{
    GoogleSignInServices, LaunchOptions, MailProvider, MailUiBackend, OnboardingWindow,
    PigeonWorkspace, SettingsTab, SettingsWindow, SetupStep, SqliteMailUiBackend, TokioRuntime,
    WorkspaceMode, open_launch_window, show_settings,
};
use serde_json::json;
use support::{eventually, wait_until};
use tempfile::TempDir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::runtime::Handle;
use url::Url;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, Request, ResponseTemplate};

const CLIENT_ID: &str = "00000000-0000-0000-0000-00000000c0de";

/// Who signed in last in the browser, and what they allowed.
#[derive(Default)]
struct Session {
    email: String,
    challenge: String,
    scope: String,
    sign_ins: usize,
    hides_identity: bool,
}

type Shared = Arc<Mutex<Session>>;

struct FakeMicrosoft {
    web: MockServer,
    session: Shared,
}

fn token_reply(session: &Session, request: &Request) -> ResponseTemplate {
    let form: HashMap<String, String> = url::form_urlencoded::parse(&request.body)
        .into_owned()
        .collect();
    let sent = |name: &str| form.get(name).map(String::as_str).unwrap_or("");
    let is_valid = sent("client_id") == CLIENT_ID
        && sent("code") == format!("code-{}", session.sign_ins)
        && pkce_s256_challenge(sent("code_verifier")) == session.challenge;
    if !is_valid {
        return ResponseTemplate::new(400).set_body_json(json!({ "error": "invalid_grant" }));
    }
    ResponseTemplate::new(200).set_body_json(json!({
        "token_type": "Bearer",
        "scope": session.scope,
        "expires_in": 3600,
        "access_token": format!("access-{}", session.sign_ins),
        "refresh_token": format!("refresh-{}", session.sign_ins),
    }))
}

/// Graph answers only for what the last sign-in allowed.
fn graph_reply(session: &Session, request: &Request) -> ResponseTemplate {
    let bearer = format!("Bearer access-{}", session.sign_ins);
    let is_signed_in = request
        .headers
        .get("authorization")
        .is_some_and(|sent| sent.as_bytes() == bearer.as_bytes());
    if !is_signed_in {
        return ResponseTemplate::new(401);
    }
    let (scope, body) = match request.url.path() {
        "/v1.0/me" if session.hides_identity => return ResponseTemplate::new(503),
        "/v1.0/me" => (
            "User.Read",
            json!({ "displayName": "Min Kim", "userPrincipalName": session.email }),
        ),
        "/v1.0/me/mailFolders" => (
            MICROSOFT_MAIL_READWRITE_SCOPE,
            json!({ "value": [
                { "id": "inbox", "displayName": "Inbox", "wellKnownName": "inbox", "childFolderCount": 0 }
            ]}),
        ),
        "/v1.0/me/calendars" => (
            MICROSOFT_CALENDARS_READWRITE_SCOPE,
            json!({ "value": [
                { "id": "work", "name": "Work", "canEdit": true, "isDefaultCalendar": true }
            ]}),
        ),
        _ => return ResponseTemplate::new(404),
    };
    if session.scope.split(' ').any(|allowed| allowed == scope) {
        ResponseTemplate::new(200).set_body_json(body)
    } else {
        ResponseTemplate::new(403)
    }
}

impl FakeMicrosoft {
    async fn start() -> Self {
        let web = MockServer::start().await;
        let session = Shared::default();
        let shared = session.clone();
        Mock::given(method("POST"))
            .and(path("/token"))
            .respond_with(move |request: &Request| {
                token_reply(&shared.lock().expect("session"), request)
            })
            .mount(&web)
            .await;
        let shared = session.clone();
        Mock::given(method("GET"))
            .respond_with(move |request: &Request| {
                graph_reply(&shared.lock().expect("session"), request)
            })
            .mount(&web)
            .await;
        Self { web, session }
    }

    fn graph_base_url(&self) -> String {
        format!("{}/v1.0", self.web.uri())
    }

    fn token_endpoint(&self) -> String {
        format!("{}/token", self.web.uri())
    }

    fn client(&self) -> MicrosoftOAuthClientConfig {
        MicrosoftOAuthClientConfig {
            auth_endpoint: format!("{}/authorize", self.web.uri()),
            token_endpoint: self.token_endpoint(),
            graph_base_url: self.graph_base_url(),
            ..MicrosoftOAuthClientConfig::new(CLIENT_ID, None)
        }
    }
}

/// What the browser was asked to open.
struct AuthorizePage {
    params: HashMap<String, String>,
}

impl AuthorizePage {
    fn param(&self, name: &str) -> &str {
        self.params.get(name).map(String::as_str).unwrap_or("")
    }

    fn asks_for(&self) -> GoogleSignInServices {
        let asks = |scope: &str| self.param("scope").split(' ').any(|asked| asked == scope);
        GoogleSignInServices {
            mail: asks(MICROSOFT_MAIL_READWRITE_SCOPE),
            calendar: asks(MICROSOFT_CALENDARS_READWRITE_SCOPE),
        }
    }

    fn port(&self) -> u16 {
        let back = Url::parse(self.param("redirect_uri")).expect("a redirect address");
        back.port().expect("a loopback port")
    }

    async fn return_to_pigeon(&self, answer: &[(&str, &str)]) {
        let query = url::form_urlencoded::Serializer::new(String::new())
            .append_pair("state", self.param("state"))
            .extend_pairs(answer)
            .finish();
        let port = self.port();
        let mut stream = TcpStream::connect(("127.0.0.1", port))
            .await
            .expect("Pigeon listens");
        let request = format!("GET /?{query} HTTP/1.1\r\nHost: localhost:{port}\r\n\r\n");
        stream.write_all(request.as_bytes()).await.expect("ask");
        let mut page = String::new();
        stream.read_to_string(&mut page).await.expect("a page");
        assert!(page.starts_with("HTTP/1.1 200"), "{page}");
    }

    async fn is_awaited(&self) -> bool {
        TcpStream::connect(("127.0.0.1", self.port())).await.is_ok()
    }
}

/// `contoso.example` gets its mail from Exchange Online. No other domain has records.
struct ExchangeDns;

#[async_trait]
impl DnsResolver for ExchangeDns {
    async fn lookup_mx(&self, domain: &str) -> Result<Vec<MxRecord>, DnsError> {
        let is_hosted = domain == "contoso.example";
        let record = is_hosted.then(|| MxRecord {
            preference: 0,
            exchange: "contoso-example.mail.protection.outlook.com.".to_string(),
        });
        Ok(record.into_iter().collect())
    }

    async fn lookup_txt(&self, _: &str) -> Result<Vec<String>, DnsError> {
        Ok(Vec::new())
    }

    async fn lookup_srv(&self, _: &str) -> Result<Vec<SrvRecord>, DnsError> {
        Ok(Vec::new())
    }
}

fn exchange_lookup() -> DomainLookup {
    Arc::new(|domain| {
        Box::pin(async move {
            autodiscover_domain_with_resolver(&domain, &ExchangeDns, DEFAULT_AUTODISCOVER_TIMEOUT)
                .await
        })
    })
}

struct App {
    _dir: TempDir,
    runtime: Handle,
    vault: Arc<MemoryCredentialVault>,
    backend: Arc<SqliteMailUiBackend>,
    microsoft: FakeMicrosoft,
}

fn find<T: 'static>(cx: &mut TestAppContext) -> Option<WindowHandle<T>> {
    cx.run_until_parked();
    cx.update(|cx| {
        let mut windows = cx.windows().into_iter();
        windows.find_map(|window| window.downcast::<T>())
    })
}

fn shows<T: 'static>(
    window: WindowHandle<T>,
    selector: &'static str,
    cx: &mut TestAppContext,
) -> bool {
    VisualTestContext::from_window(window.into(), cx)
        .debug_bounds(selector)
        .is_some()
}

fn click<T: 'static>(window: WindowHandle<T>, selector: &'static str, cx: &mut TestAppContext) {
    let mut cx = VisualTestContext::from_window(window.into(), cx);
    let bounds = cx.debug_bounds(selector).expect(selector);
    cx.simulate_click(bounds.center(), Modifiers::none());
    cx.run_until_parked();
}

fn type_text<T: 'static>(window: WindowHandle<T>, text: &str, cx: &mut TestAppContext) {
    VisualTestContext::from_window(window.into(), cx).simulate_input(text);
    cx.run_until_parked();
}

fn keys<T: 'static>(window: WindowHandle<T>, keystrokes: &str, cx: &mut TestAppContext) {
    VisualTestContext::from_window(window.into(), cx).simulate_keystrokes(keystrokes);
    cx.run_until_parked();
}

/// A focused button answers when the key goes up again.
fn press<T: 'static>(window: WindowHandle<T>, key: &'static str, cx: &mut TestAppContext) {
    let mut cx = VisualTestContext::from_window(window.into(), cx);
    cx.simulate_keystrokes(key);
    cx.simulate_event(KeyUpEvent {
        keystroke: Keystroke::parse(key).expect("a key"),
    });
    cx.run_until_parked();
}

fn wait_to_see<T: 'static>(
    window: WindowHandle<T>,
    selector: &'static str,
    cx: &mut TestAppContext,
) {
    eventually(cx, selector, |cx| shows(window, selector, cx).then_some(()));
}

impl App {
    fn start(cx: &mut TestAppContext) -> Self {
        Self::with_client(|microsoft| Some(microsoft.client()), cx)
    }

    fn with_client(
        client: impl FnOnce(&FakeMicrosoft) -> Option<MicrosoftOAuthClientConfig>,
        cx: &mut TestAppContext,
    ) -> Self {
        cx.update(|cx| pigeon_ui::register_ui(cx).expect("register UI"));
        cx.executor().allow_parking();
        let runtime = cx.update(|cx| cx.global::<TokioRuntime>().handle());
        let microsoft = runtime.block_on(FakeMicrosoft::start());
        let dir = TempDir::new().expect("tempdir");
        let vault = Arc::new(MemoryCredentialVault::new());
        let config = StoreConfig::new(dir.path().join("pim.sqlite3"), dir.path().join("blobs"));
        let store = PimStore::open(config, vault.clone()).expect("open store");
        let backend = SqliteMailUiBackend::new(store, runtime.clone())
            .with_domain_lookup(exchange_lookup())
            .with_microsoft_services(MicrosoftServices {
                client: client(&microsoft),
                graph_base_url: microsoft.graph_base_url(),
                verifier: MicrosoftServices::live().verifier,
            });
        Self {
            _dir: dir,
            runtime,
            vault,
            backend: Arc::new(backend),
            microsoft,
        }
    }

    fn launch(&self, cx: &mut TestAppContext) {
        let backend = self.backend.clone();
        cx.update(|cx| open_launch_window(backend, LaunchOptions::default(), cx).detach());
        cx.run_until_parked();
    }

    fn onboard(&self, email: &str, cx: &mut TestAppContext) -> WindowHandle<OnboardingWindow> {
        self.launch(cx);
        let onboarding = find::<OnboardingWindow>(cx).expect("onboarding opens");
        type_text(onboarding, email, cx);
        keys(onboarding, "enter", cx);
        onboarding
    }

    /// Waits for the page that Pigeon opens in the browser. The test platform only records it.
    fn browser(&self, before: Option<String>, cx: &mut TestAppContext) -> AuthorizePage {
        let url = eventually(cx, "the browser", |cx| {
            cx.opened_url().filter(|url| Some(url) != before.as_ref())
        });
        let url = Url::parse(&url).expect("a URL");
        AuthorizePage {
            params: url.query_pairs().into_owned().collect(),
        }
    }

    /// Chooses `email` in the browser and allows the access that Pigeon asks for.
    fn approve(&self, page: &AuthorizePage, email: &str) {
        let code = {
            let mut session = self.microsoft.session.lock().expect("session");
            session.email = email.to_string();
            session.challenge = page.param("code_challenge").to_string();
            session.scope = page.param("scope").to_string();
            session.sign_ins += 1;
            format!("code-{}", session.sign_ins)
        };
        self.runtime
            .block_on(page.return_to_pigeon(&[("code", &code)]));
    }

    fn only_account(&self) -> Account {
        let mut accounts = self.backend.accounts();
        assert_eq!(accounts.len(), 1);
        accounts.remove(0)
    }

    /// An account whose saved sign-in is `expired`.
    fn add_microsoft_account(&self, email: &str) -> Account {
        let credentials = MicrosoftOAuthCredentials {
            client_id: CLIENT_ID.to_string(),
            client_secret: None,
            refresh_token: "expired".to_string(),
            access_token: None,
            expires_at: None,
            mail_enabled: true,
            calendar_enabled: true,
            token_endpoint: Some(self.microsoft.token_endpoint()),
            graph_base_url: Some(self.microsoft.graph_base_url()),
        };
        self.backend
            .add_microsoft_oauth_account_with_services(
                "Min".to_string(),
                email.to_string(),
                credentials,
                GoogleSignInServices::ALL,
            )
            .expect("add account")
    }

    fn refresh_token(&self, account: &Account) -> String {
        let key = microsoft_oauth_key(account.id);
        let saved: Option<MicrosoftOAuthCredentials> =
            get_vault_json(self.vault.as_ref(), &key).expect("read vault");
        saved.expect("a saved sign-in").refresh_token.clone()
    }

    /// What the only account connects.
    fn services(&self) -> GoogleSignInServices {
        self.backend
            .microsoft_account_services(self.only_account().id)
    }
}

fn step(onboarding: WindowHandle<OnboardingWindow>, cx: &mut TestAppContext) -> SetupStep {
    onboarding
        .read_with(cx, |onboarding, cx| onboarding.setup().read(cx).step())
        .expect("onboarding is open")
}

fn title(onboarding: WindowHandle<OnboardingWindow>, cx: &mut TestAppContext) -> String {
    onboarding
        .read_with(cx, |onboarding, cx| onboarding.setup().read(cx).title(cx))
        .expect("onboarding is open")
        .unwrap_or_default()
        .to_string()
}

fn mode(workspace: WindowHandle<PigeonWorkspace>, cx: &mut TestAppContext) -> WorkspaceMode {
    workspace
        .read_with(cx, |workspace, _| workspace.mode())
        .expect("the workspace is open")
}

fn open_account_settings(app: &App, cx: &mut TestAppContext) -> WindowHandle<SettingsWindow> {
    cx.update(|cx| show_settings(app.backend.clone(), SettingsTab::Accounts, cx));
    find::<SettingsWindow>(cx).expect("Settings opens")
}

fn setup_problem(
    settings: WindowHandle<SettingsWindow>,
    cx: &mut TestAppContext,
) -> Option<String> {
    settings
        .read_with(cx, |settings, cx| {
            let problem = settings.setup()?.read(cx).problem()?;
            Some(problem.to_string())
        })
        .expect("Settings is open")
}

#[gpui::test]
fn a_personal_address_connects_mail_and_calendar_in_one_click(cx: &mut TestAppContext) {
    let app = App::start(cx);
    let onboarding = app.onboard("min@outlook.com", cx);
    assert_eq!(title(onboarding, cx), "Outlook");
    assert!(shows(onboarding, "microsoft-mark", cx));
    assert!(
        !shows(onboarding, "use-imap-password", cx),
        "Microsoft refuses every password for its own addresses"
    );

    click(onboarding, "sign-in-with-microsoft", cx);
    let page = app.browser(None, cx);
    assert_eq!(page.asks_for(), GoogleSignInServices::ALL);
    assert_eq!(page.param("client_id"), CLIENT_ID);
    assert_eq!(page.param("login_hint"), "min@outlook.com");
    assert!(app.backend.accounts().is_empty(), "nothing is saved yet");

    app.approve(&page, "min@outlook.com");
    eventually(cx, "the workspace", find::<PigeonWorkspace>);
    let account = app.only_account();
    assert_eq!(account.provider, ProviderKind::MicrosoftGraph);
    assert_eq!(account.primary_email, "min@outlook.com");
    assert_eq!(account.display_name, "Min Kim", "Microsoft knows the name");
    assert_eq!(app.services(), GoogleSignInServices::ALL);
}

#[gpui::test]
fn a_domain_on_exchange_online_signs_in_with_microsoft_or_a_password(cx: &mut TestAppContext) {
    let app = App::start(cx);
    let onboarding = app.onboard("min@contoso.example", cx);
    wait_to_see(onboarding, "sign-in-with-microsoft", cx);
    assert_eq!(title(onboarding, cx), "Microsoft 365");

    keys(onboarding, "tab tab tab tab", cx);
    press(onboarding, "enter", cx);
    assert!(shows(onboarding, "back-to-microsoft", cx));
    assert_eq!(cx.opened_url(), None);
    keys(onboarding, "escape", cx);
    assert!(shows(onboarding, "sign-in-with-microsoft", cx));
    click(onboarding, "use-imap-password", cx);
    click(onboarding, "back-to-microsoft", cx);

    keys(onboarding, "enter", cx);
    let page = app.browser(None, cx);
    app.approve(&page, "min.kim@contoso.example");
    eventually(cx, "the workspace", find::<PigeonWorkspace>);
    assert_eq!(
        app.only_account().primary_email,
        "min.kim@contoso.example",
        "the address comes from Microsoft"
    );
}

#[gpui::test]
fn microsoft_can_be_chosen_for_an_address_that_dns_does_not_explain(cx: &mut TestAppContext) {
    let app = App::start(cx);
    let onboarding = app.onboard("min@acme.example", cx);
    wait_to_see(onboarding, "mail-host-Outlook", cx);
    click(onboarding, "mail-host-Outlook", cx);
    assert!(shows(onboarding, "sign-in-with-microsoft", cx));
    assert!(shows(onboarding, "use-imap-password", cx));

    click(onboarding, "change-provider", cx);
    click(onboarding, "mail-host-Fastmail", cx);
    assert!(!shows(onboarding, "sign-in-with-microsoft", cx));
}

#[gpui::test]
fn mail_alone_signs_in_and_the_calendar_comes_and_goes_in_settings(cx: &mut TestAppContext) {
    let app = App::start(cx);
    let onboarding = app.onboard("min@outlook.com", cx);
    click(onboarding, "microsoft-service-calendar", cx);
    click(onboarding, "microsoft-service-mail", cx);

    click(onboarding, "sign-in-with-microsoft", cx);
    let page = app.browser(None, cx);
    assert_eq!(
        page.asks_for(),
        GoogleSignInServices::MAIL_ONLY,
        "the last service stays chosen"
    );
    app.approve(&page, "min@outlook.com");
    let workspace = eventually(cx, "the workspace", find::<PigeonWorkspace>);
    assert_eq!(app.services(), GoogleSignInServices::MAIL_ONLY);
    assert_eq!(mode(workspace, cx), WorkspaceMode::Mail);

    let settings = open_account_settings(&app, cx);
    assert!(
        shows(settings, "mail-switch-locked-0", cx),
        "nothing would be left"
    );
    let first = cx.opened_url();
    click(settings, "calendar-switch-off-0", cx);
    let page = app.browser(first, cx);
    assert_eq!(
        page.asks_for(),
        GoogleSignInServices::ALL,
        "the new sign-in replaces the one that mail uses"
    );
    app.approve(&page, "min@outlook.com");
    wait_to_see(settings, "calendar-switch-on-0", cx);
    assert_eq!(app.services(), GoogleSignInServices::ALL);

    click(settings, "calendar-switch-on-0", cx);
    assert_eq!(app.services(), GoogleSignInServices::ALL, "it asks first");
    click(settings, "account-confirm-0", cx);
    assert_eq!(app.services(), GoogleSignInServices::MAIL_ONLY);
    assert!(shows(settings, "calendar-switch-off-0", cx));
}

#[gpui::test]
fn the_calendar_alone_signs_in_and_mail_comes_and_goes_in_settings(cx: &mut TestAppContext) {
    let app = App::start(cx);
    let onboarding = app.onboard("min@outlook.com", cx);
    keys(onboarding, "tab", cx);
    press(onboarding, "space", cx);
    keys(onboarding, "enter", cx);
    let page = app.browser(None, cx);
    assert_eq!(page.asks_for(), GoogleSignInServices::CALENDAR_ONLY);
    app.approve(&page, "min@outlook.com");
    let workspace = eventually(cx, "the workspace", find::<PigeonWorkspace>);
    assert_eq!(app.services(), GoogleSignInServices::CALENDAR_ONLY);
    assert_eq!(mode(workspace, cx), WorkspaceMode::Calendar);

    let settings = open_account_settings(&app, cx);
    assert!(
        shows(settings, "calendar-switch-locked-0", cx),
        "nothing would be left"
    );
    let first = cx.opened_url();
    click(settings, "mail-switch-off-0", cx);
    let page = app.browser(first, cx);
    assert_eq!(page.asks_for(), GoogleSignInServices::ALL);
    app.approve(&page, "min@outlook.com");
    wait_to_see(settings, "mail-switch-on-0", cx);
    assert_eq!(app.services(), GoogleSignInServices::ALL);

    click(settings, "mail-switch-on-0", cx);
    click(settings, "account-confirm-0", cx);
    assert_eq!(app.services(), GoogleSignInServices::CALENDAR_ONLY);
    keys(workspace, "secondary-1", cx);
    assert!(shows(workspace, "no-mail-account", cx));
}

#[gpui::test]
fn a_cancelled_or_refused_sign_in_saves_nothing_and_can_be_tried_again(cx: &mut TestAppContext) {
    let app = App::start(cx);
    let onboarding = app.onboard("min@outlook.com", cx);

    keys(onboarding, "enter", cx);
    let page = app.browser(None, cx);
    click(onboarding, "cancel-verification", cx);
    assert!(!shows(onboarding, "cancel-verification", cx));
    assert!(!shows(onboarding, "setup-problem", cx));
    wait_until(cx, "the listener to close", || {
        !app.runtime.block_on(page.is_awaited())
    });

    let first = cx.opened_url();
    keys(onboarding, "enter", cx);
    let page = app.browser(first, cx);
    app.runtime
        .block_on(page.return_to_pigeon(&[("error", "access_denied")]));
    wait_to_see(onboarding, "setup-problem", cx);
    assert!(app.backend.accounts().is_empty());

    let second = cx.opened_url();
    keys(onboarding, "enter", cx);
    assert!(!shows(onboarding, "setup-problem", cx));
    let page = app.browser(second, cx);
    app.approve(&page, "min@outlook.com");
    eventually(cx, "the workspace", find::<PigeonWorkspace>);
    assert_eq!(app.services(), GoogleSignInServices::ALL);
}

/// A personal Microsoft account can have any address, also one from Gmail.
#[gpui::test]
fn an_expired_sign_in_is_renewed_for_the_same_account_only(cx: &mut TestAppContext) {
    let app = App::start(cx);
    let account = app.add_microsoft_account("min@gmail.com");
    app.backend.require_sign_in(
        account.id,
        "Microsoft OAuth token rejected (invalid_grant: expired)",
    );
    app.launch(cx);
    let settings = open_account_settings(&app, cx);
    click(settings, "account-sign-in-0", cx);
    let page = app.browser(None, cx);
    app.approve(&page, "someone.else@outlook.com");
    let problem = eventually(cx, "a reason", |cx| setup_problem(settings, cx));
    assert!(
        problem.contains("someone.else@outlook.com") && problem.contains("min@gmail.com"),
        "{problem}"
    );
    assert_eq!(app.refresh_token(&account), "expired");

    let first = cx.opened_url();
    click(settings, "reconnect-microsoft", cx);
    let page = app.browser(first, cx);
    app.approve(&page, "min@gmail.com");
    wait_until(cx, "the new sign-in", || {
        app.refresh_token(&account) == "refresh-2"
    });
    wait_to_see(settings, "account-card-0", cx);
    let states = app.backend.sync_states();
    assert_eq!(states.get(&account.id), Some(&SyncState::Idle));
    assert!(!shows(settings, "account-problem-0", cx));
}

#[gpui::test]
fn a_renewed_sign_in_is_refused_when_microsoft_does_not_say_whose_it_is(cx: &mut TestAppContext) {
    let app = App::start(cx);
    let account = app.add_microsoft_account("min@outlook.com");
    app.microsoft
        .session
        .lock()
        .expect("session")
        .hides_identity = true;
    app.backend.require_sign_in(
        account.id,
        "Microsoft OAuth token rejected (invalid_grant: expired)",
    );
    app.launch(cx);
    let settings = open_account_settings(&app, cx);
    click(settings, "account-sign-in-0", cx);
    let page = app.browser(None, cx);
    app.approve(&page, "someone.else@outlook.com");
    let problem = eventually(cx, "an answer", |cx| {
        let is_replaced = app.refresh_token(&account) != "expired";
        is_replaced
            .then(|| "the sign-in was replaced".to_string())
            .or_else(|| setup_problem(settings, cx))
    });
    assert!(problem.contains("Microsoft"), "{problem}");
    assert_eq!(app.refresh_token(&account), "expired");
}

#[gpui::test]
fn a_microsoft_account_is_renamed_without_a_new_sign_in(cx: &mut TestAppContext) {
    let app = App::start(cx);
    let account = app.add_microsoft_account("min@contoso.example");
    let settings = open_account_settings(&app, cx);

    click(settings, "account-menu-0", cx);
    assert!(!shows(settings, "menu-item-Switch to Google OAuth…", cx));
    click(settings, "menu-item-Edit Account…", cx);
    assert!(shows(settings, "Signs in with Microsoft", cx));
    assert!(!shows(settings, "account-password", cx));
    assert!(!shows(settings, "toggle-servers", cx));
    assert!(!shows(settings, "switch-to-google", cx));
    keys(settings, "secondary-a", cx);
    type_text(settings, "Min at work", cx);
    keys(settings, "enter", cx);
    wait_to_see(
        settings,
        "min@contoso.example · Microsoft · Mail & Calendar",
        cx,
    );
    let renamed = app.only_account();
    assert_eq!(renamed.display_name, "Min at work");
    assert_eq!(renamed.provider, ProviderKind::MicrosoftGraph);
    assert_eq!(app.refresh_token(&account), "expired");
    assert_eq!(cx.opened_url(), None);
    assert_eq!(app.services(), GoogleSignInServices::ALL);
    assert_eq!(
        app.backend.account_servers(account.id),
        None,
        "it has no mail servers to save"
    );
}

#[gpui::test]
fn a_build_without_a_microsoft_client_offers_only_what_can_work(cx: &mut TestAppContext) {
    let app = App::with_client(|_| None, cx);
    let onboarding = app.onboard("min@outlook.com", cx);
    assert!(shows(onboarding, "oauth-only-notice", cx));
    assert_eq!(step(onboarding, cx), SetupStep::Email);

    keys(onboarding, "secondary-a backspace", cx);
    type_text(onboarding, "min@contoso.example", cx);
    keys(onboarding, "enter", cx);
    eventually(cx, "the password form", |cx| {
        (step(onboarding, cx) == SetupStep::SignIn(MailProvider::Outlook)).then_some(())
    });
    assert!(!shows(onboarding, "sign-in-with-microsoft", cx));
    assert!(!shows(onboarding, "back-to-microsoft", cx));
}
