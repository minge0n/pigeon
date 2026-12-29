mod support;

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use gpui::{App, Focusable, Modifiers, TestAppContext, VisualTestContext, WindowHandle, point, px};
use pigeon_connector::{
    ConnectionProbeError, ConnectionProbeReport, DEFAULT_AUTODISCOVER_TIMEOUT, DnsError,
    DnsResolver, MxRecord, ProbeFailure, ProbeService, SrvRecord,
    autodiscover_domain_with_resolver,
};
use pigeon_core::model::{InboxFilterMode, SyncState};
use pigeon_store::{
    CredentialVault, MemoryCredentialVault, PimStore, StoreConfig, imap_password_key,
};
use pigeon_ui::sqlite_backend::DomainLookup;
use pigeon_ui::{
    AccountField, AccountSetup, AccountVerificationError, ConnectionVerifier,
    ImapCalDavAccountRequest, InMemoryDemoBackend, LaunchOptions, MailProvider, MailUiBackend,
    OnboardingWindow, PigeonWorkspace, Preferences, SettingsTab, SettingsWindow, SetupStep,
    SqliteMailUiBackend, ThreadListDensity, TokioRuntime, open_launch_window,
};
use support::eventually;
use tempfile::TempDir;

fn launch(cx: &mut TestAppContext, backend: Arc<dyn MailUiBackend>) {
    cx.update(|cx| open_launch_window(backend, LaunchOptions::default(), cx).detach());
    cx.run_until_parked();
}

fn window<T: 'static>(cx: &mut TestAppContext) -> Option<WindowHandle<T>> {
    cx.run_until_parked();
    cx.update(|cx| {
        cx.windows()
            .into_iter()
            .find_map(|window| window.downcast::<T>())
    })
}

fn window_count(cx: &mut TestAppContext) -> usize {
    cx.run_until_parked();
    cx.update(|cx| cx.windows().len())
}

fn keys<T: 'static>(cx: &mut TestAppContext, window: WindowHandle<T>, keystrokes: &str) {
    let mut cx = VisualTestContext::from_window(window.into(), cx);
    cx.simulate_keystrokes(keystrokes);
    cx.run_until_parked();
}

fn type_text<T: 'static>(cx: &mut TestAppContext, window: WindowHandle<T>, text: &str) {
    let mut cx = VisualTestContext::from_window(window.into(), cx);
    cx.simulate_input(text);
    cx.run_until_parked();
}

/// Answers for the domains of these tests. `silent.example` never answers, `late.example` runs out
/// of time, and other domains have no records.
#[derive(Clone, Default)]
struct ScriptedDns {
    unanswered: Arc<AtomicUsize>,
}

/// Counts a question for as long as someone waits for its answer.
struct Question(Arc<AtomicUsize>);

impl Drop for Question {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

#[async_trait]
impl DnsResolver for ScriptedDns {
    async fn lookup_mx(&self, domain: &str) -> Result<Vec<MxRecord>, DnsError> {
        let exchange = match domain {
            "silent.example" => {
                self.unanswered.fetch_add(1, Ordering::SeqCst);
                let _question = Question(self.unanswered.clone());
                std::future::pending::<()>().await;
                return Err(DnsError::TimedOut);
            }
            "workspace.example" => "aspmx.l.google.com.",
            "fast.example" => "in1-smtp.messagingengine.com.",
            "cloud.example" => "mx01.mail.icloud.com.",
            "private.example" => "mail.protonmail.ch.",
            "self-hosted.example" => "mail.self-hosted.example.",
            "hijacked.example" => "mail.hijacked.example.",
            "late.example" => std::future::pending().await,
            _ => return Ok(Vec::new()),
        };
        Ok(vec![MxRecord {
            preference: 1,
            exchange: exchange.to_string(),
        }])
    }

    async fn lookup_txt(&self, _: &str) -> Result<Vec<String>, DnsError> {
        Ok(Vec::new())
    }

    async fn lookup_srv(&self, name: &str) -> Result<Vec<SrvRecord>, DnsError> {
        let (port, target) = match name {
            "_imaps._tcp.self-hosted.example" => (993, "imap.self-hosted.example"),
            "_submissions._tcp.self-hosted.example" => (465, "smtp.self-hosted.example"),
            "_caldavs._tcp.self-hosted.example" => (443, "dav.self-hosted.example"),
            "_imaps._tcp.hijacked.example" => (993, "mail.hijacked.example"),
            "_submissions._tcp.hijacked.example" => (465, "mail.hijacked.example"),
            "_caldavs._tcp.hijacked.example" => (8443, "dav.attacker.test"),
            _ => return Ok(Vec::new()),
        };
        Ok(vec![SrvRecord {
            priority: 0,
            weight: 0,
            port,
            target: target.to_string(),
        }])
    }
}

impl ScriptedDns {
    fn lookup(&self) -> DomainLookup {
        let dns = self.clone();
        Arc::new(move |domain| {
            let dns = dns.clone();
            Box::pin(async move {
                let limit = match domain.as_str() {
                    "late.example" => Duration::from_millis(50),
                    _ => DEFAULT_AUTODISCOVER_TIMEOUT,
                };
                autodiscover_domain_with_resolver(&domain, &dns, limit).await
            })
        })
    }

    fn unanswered(&self) -> usize {
        self.unanswered.load(Ordering::SeqCst)
    }
}

struct EmptyApp {
    _dir: TempDir,
    vault: Arc<MemoryCredentialVault>,
    backend: Arc<SqliteMailUiBackend>,
    verifier: ScriptedVerifier,
    dns: ScriptedDns,
    onboarding: WindowHandle<OnboardingWindow>,
}

type VerificationOutcome = Result<ConnectionProbeReport, AccountVerificationError>;

/// Stands in for the mail servers. Every check waits until the test answers it.
struct ScriptedVerifier {
    checked: Arc<Mutex<Vec<ImapCalDavAccountRequest>>>,
    answer: async_channel::Sender<VerificationOutcome>,
}

impl ScriptedVerifier {
    fn install() -> (Self, ConnectionVerifier) {
        let (answer, answers) = async_channel::unbounded::<VerificationOutcome>();
        let checked = Arc::new(Mutex::new(Vec::new()));
        let log = Arc::clone(&checked);
        let verifier: ConnectionVerifier = Arc::new(move |request| {
            log.lock().expect("request log").push(request);
            let answers = answers.clone();
            Box::pin(async move {
                match answers.recv().await {
                    Ok(outcome) => outcome,
                    Err(_) => std::future::pending().await,
                }
            })
        });
        (Self { checked, answer }, verifier)
    }

    fn accept(&self, cx: &mut TestAppContext) {
        self.reply(
            Ok(ConnectionProbeReport {
                mailbox_count: 5,
                calendar_count: Some(1),
            }),
            cx,
        );
    }

    fn reject(&self, service: ProbeService, failure: ProbeFailure, cx: &mut TestAppContext) {
        let err = ConnectionProbeError {
            service,
            endpoint: "server.test:993".to_string(),
            failure,
        };
        self.reply(Err(AccountVerificationError::Connection(err)), cx);
    }

    fn reply(&self, outcome: VerificationOutcome, cx: &mut TestAppContext) {
        self.answer.try_send(outcome).expect("the backend is alive");
        cx.run_until_parked();
    }

    fn last_checked(&self) -> ImapCalDavAccountRequest {
        let checked = self.checked.lock().expect("request log");
        checked.last().cloned().expect("a check ran")
    }

    /// The backend keeps one receiver, and every running check holds another.
    fn running_checks(&self) -> usize {
        self.answer.receiver_count() - 1
    }
}

fn open_sqlite_app(
    cx: &mut TestAppContext,
) -> (
    TempDir,
    Arc<MemoryCredentialVault>,
    Arc<SqliteMailUiBackend>,
    ScriptedVerifier,
    ScriptedDns,
) {
    cx.executor().allow_parking();
    cx.update(|cx| pigeon_ui::register_ui(cx).expect("register UI"));
    let dir = TempDir::new().expect("tempdir");
    let vault = Arc::new(MemoryCredentialVault::new());
    let store = PimStore::open(
        StoreConfig::new(dir.path().join("pim.sqlite3"), dir.path().join("blobs")),
        vault.clone(),
    )
    .expect("open store");
    let handle = cx.update(|cx| cx.global::<TokioRuntime>().handle());
    let (verifier, hook) = ScriptedVerifier::install();
    let dns = ScriptedDns::default();
    let backend = SqliteMailUiBackend::new(store, handle)
        .with_connection_verifier(hook)
        .with_domain_lookup(dns.lookup());
    (dir, vault, Arc::new(backend), verifier, dns)
}

fn launch_without_accounts(cx: &mut TestAppContext) -> EmptyApp {
    let (dir, vault, backend, verifier, dns) = open_sqlite_app(cx);
    launch(cx, backend.clone());
    let onboarding = window::<OnboardingWindow>(cx).expect("onboarding opens without accounts");
    assert_eq!(window_count(cx), 1, "no empty workspace window opens");
    EmptyApp {
        _dir: dir,
        vault,
        backend,
        verifier,
        dns,
        onboarding,
    }
}

impl EmptyApp {
    fn read<R>(&self, cx: &mut TestAppContext, read: impl FnOnce(&AccountSetup, &App) -> R) -> R {
        self.onboarding
            .read_with(cx, |onboarding, cx| read(onboarding.setup().read(cx), cx))
            .expect("onboarding is open")
    }

    fn step(&self, cx: &mut TestAppContext) -> SetupStep {
        self.read(cx, |setup, _| setup.step())
    }

    fn problem(&self, cx: &mut TestAppContext) -> Option<String> {
        self.read(cx, |setup, _| setup.problem().map(ToString::to_string))
    }

    fn is_focused(&self, field: AccountField, cx: &mut TestAppContext) -> bool {
        self.onboarding
            .update(cx, |onboarding, window, cx| {
                let input = onboarding.setup().read(cx).input(field).clone();
                input.focus_handle(cx).is_focused(window)
            })
            .expect("onboarding is open")
    }

    fn enter_email(&self, cx: &mut TestAppContext, email: &str) {
        type_text(cx, self.onboarding, email);
        keys(cx, self.onboarding, "enter");
    }

    fn shows(&self, selector: &'static str, cx: &mut TestAppContext) -> bool {
        VisualTestContext::from_window(self.onboarding.into(), cx)
            .debug_bounds(selector)
            .is_some()
    }

    fn click(&self, selector: &'static str, cx: &mut TestAppContext) {
        let mut window = VisualTestContext::from_window(self.onboarding.into(), cx);
        let bounds = window.debug_bounds(selector).expect(selector);
        window.simulate_click(bounds.center(), Modifiers::default());
        window.run_until_parked();
    }

    fn clear_email(&self, cx: &mut TestAppContext) {
        keys(cx, self.onboarding, "secondary-a backspace");
    }

    /// Enters an address on an unknown domain and waits for what DNS says.
    fn look_up(&self, email: &str, cx: &mut TestAppContext) -> SetupStep {
        self.enter_email(cx, email);
        eventually(cx, "DNS", |cx| {
            let is_done = self.read(cx, |setup, _| !setup.is_searching());
            is_done.then(|| self.step(cx))
        })
    }

    fn submit_gmail(&self, cx: &mut TestAppContext) {
        self.enter_email(cx, "min@gmail.com");
        self.click("use-app-password", cx);
        type_text(cx, self.onboarding, "abcd efgh ijkl mnop");
        keys(cx, self.onboarding, "enter");
    }
}

#[gpui::test]
async fn a_known_address_skips_provider_and_server_questions(cx: &mut TestAppContext) {
    let app = launch_without_accounts(cx);
    assert_eq!(app.step(cx), SetupStep::Email);

    app.enter_email(cx, "min@");
    assert_eq!(app.step(cx), SetupStep::Email);
    assert_eq!(
        app.problem(cx).as_deref(),
        Some("Enter a valid email address")
    );

    app.enter_email(cx, "iCloud.com");
    assert_eq!(app.step(cx), SetupStep::SignIn(MailProvider::ICloud));
    assert!(app.is_focused(AccountField::Password, cx));
    assert_eq!(app.problem(cx), None);

    keys(cx, app.onboarding, "escape");
    assert_eq!(app.step(cx), SetupStep::Email);
}

#[gpui::test]
async fn a_personal_microsoft_address_is_stopped_before_a_password_is_asked(
    cx: &mut TestAppContext,
) {
    let app = launch_without_accounts(cx);
    app.enter_email(cx, "min@outlook.com");
    assert!(app.shows("oauth-only-notice", cx));
    assert_eq!(app.step(cx), SetupStep::Email);
    assert_eq!(app.verifier.running_checks(), 0);

    app.onboarding
        .update(cx, |onboarding, window, cx| {
            let email = onboarding
                .setup()
                .read(cx)
                .input(AccountField::Email)
                .clone();
            email.update(cx, |email, cx| email.set_text("min@", window, cx));
        })
        .expect("onboarding is open");
    app.enter_email(cx, "hotmail.co.uk");
    assert!(app.shows("oauth-only-notice", cx));

    app.click("oauth-manual-settings", cx);
    assert_eq!(app.step(cx), SetupStep::SignIn(MailProvider::Manual));
}

#[gpui::test]
fn dns_leads_straight_to_the_host_of_a_custom_domain(cx: &mut TestAppContext) {
    let app = launch_without_accounts(cx);
    let google = SetupStep::SignIn(MailProvider::Gmail);
    assert_eq!(app.look_up("ceo@workspace.example", cx), google);
    assert!(app.shows("sign-in-with-google", cx));
    assert!(app.shows("use-app-password", cx));
    assert_eq!(
        app.read(cx, |setup, cx| setup.title(cx)).as_deref(),
        Some("Google Workspace")
    );
    keys(cx, app.onboarding, "escape");
    assert_eq!(
        app.step(cx),
        SetupStep::Email,
        "there was nothing to choose"
    );

    app.clear_email(cx);
    let fastmail = SetupStep::SignIn(MailProvider::Fastmail);
    assert_eq!(app.look_up("ceo@fast.example", cx), fastmail);
    assert!(app.is_focused(AccountField::Password, cx));
    app.click("change-provider", cx);
    assert_eq!(app.step(cx), SetupStep::ChooseHost);
}

#[gpui::test]
fn servers_named_in_dns_are_filled_in_and_shown(cx: &mut TestAppContext) {
    let app = launch_without_accounts(cx);
    let manual = SetupStep::SignIn(MailProvider::Manual);
    assert_eq!(app.look_up("ceo@self-hosted.example", cx), manual);
    assert!(app.shows("found-servers", cx));
    assert!(app.is_focused(AccountField::Password, cx));

    type_text(cx, app.onboarding, "secret");
    keys(cx, app.onboarding, "enter");
    let checked = app.verifier.last_checked();
    assert_eq!(
        (checked.imap_host.as_str(), checked.imap_port),
        ("imap.self-hosted.example", 993)
    );
    assert_eq!(
        (checked.smtp_host.as_str(), checked.smtp_port),
        ("smtp.self-hosted.example", 465)
    );
    assert_eq!(
        checked.caldav_url.as_deref(),
        Some("https://dav.self-hosted.example")
    );
    let hosts = "Connects to imap.self-hosted.example, smtp.self-hosted.example, and dav.self-hosted.example.";
    assert!(app.shows(hosts, cx), "each of them gets the password");
}

#[gpui::test]
fn a_calendar_host_on_another_domain_gets_no_password_unasked(cx: &mut TestAppContext) {
    const ONLY_MAIL: &str = "Connects to mail.hijacked.example.";
    const WITH_CALENDAR: &str = "Connects to mail.hijacked.example and dav.attacker.test.";
    let app = launch_without_accounts(cx);
    let checked_calendar = |cx: &mut TestAppContext| {
        app.onboarding
            .update(cx, |onboarding, window, cx| {
                onboarding.setup().clone().update(cx, |setup, cx| {
                    let password = setup.input(AccountField::Password).clone();
                    password.update(cx, |it, cx| it.set_text("secret", window, cx));
                    setup.submit(window, cx);
                    setup.cancel_verification(window, cx);
                })
            })
            .expect("onboarding is open");
        cx.run_until_parked();
        app.verifier.last_checked().caldav_url
    };
    app.look_up("ceo@hijacked.example", cx);
    assert!(app.shows("outside-calendar https://dav.attacker.test:8443", cx));
    assert!(app.shows(ONLY_MAIL, cx));
    assert_eq!(checked_calendar(cx), None);

    app.click("use-outside-calendar", cx);
    assert!(app.shows(WITH_CALENDAR, cx));
    keys(cx, app.onboarding, "escape");
    assert_eq!(app.step(cx), SetupStep::Email);
    app.look_up("", cx);
    assert!(app.shows(ONLY_MAIL, cx), "every search asks again");

    app.click("use-outside-calendar", cx);
    assert_eq!(
        checked_calendar(cx).as_deref(),
        Some("https://dav.attacker.test:8443")
    );
    app.click("use-outside-calendar", cx);
    assert!(app.shows(ONLY_MAIL, cx));
}

#[gpui::test]
fn proton_mail_is_sent_to_its_bridge(cx: &mut TestAppContext) {
    let app = launch_without_accounts(cx);
    assert_eq!(app.look_up("ceo@private.example", cx), SetupStep::Email);
    assert!(app.shows("proton-bridge-notice", cx));
    app.click("enter-bridge-servers", cx);
    assert_eq!(app.step(cx), SetupStep::SignIn(MailProvider::Manual));
    keys(cx, app.onboarding, "escape");
    assert_eq!(app.look_up("", cx), SetupStep::Email);
    keys(cx, app.onboarding, "enter");
    assert_eq!(
        app.step(cx),
        SetupStep::SignIn(MailProvider::Manual),
        "Enter does what the button says"
    );
    let request = app
        .read(cx, |setup, cx| setup.request(cx))
        .expect("the sign-in step has a request");
    assert_eq!(
        (request.imap_host.as_str(), request.imap_port),
        ("127.0.0.1", 1143)
    );
    assert_eq!(
        (request.smtp_host.as_str(), request.smtp_port),
        ("127.0.0.1", 1025)
    );
}

#[gpui::test]
fn a_lookup_ends_when_the_address_changes_or_it_is_cancelled(cx: &mut TestAppContext) {
    let app = launch_without_accounts(cx);
    let ask = |cx: &mut TestAppContext| {
        app.enter_email(cx, "ceo@silent.example");
        assert!(app.shows("domain-search", cx));
        eventually(cx, "the question", |_| {
            (app.dns.unanswered() == 1).then_some(())
        });
    };
    let is_over = |cx: &mut TestAppContext| {
        assert!(!app.shows("domain-search", cx));
        assert_eq!(app.step(cx), SetupStep::Email);
        eventually(cx, "the end", |_| (app.dns.unanswered() == 0).then_some(()));
    };

    ask(cx);
    type_text(cx, app.onboarding, "s");
    is_over(cx);
    for cancel in ["escape", "button"] {
        app.clear_email(cx);
        ask(cx);
        match cancel {
            "escape" => keys(cx, app.onboarding, "escape"),
            _ => app.click("cancel-search", cx),
        }
        is_over(cx);
        assert!(app.is_focused(AccountField::Email, cx), "{cancel}");
    }
}

#[gpui::test]
fn a_domain_that_dns_does_not_explain_offers_presets_and_manual_servers(cx: &mut TestAppContext) {
    let app = launch_without_accounts(cx);
    assert_eq!(app.look_up("ceo@late.example", cx), SetupStep::ChooseHost);
    keys(cx, app.onboarding, "escape");
    app.clear_email(cx);
    assert_eq!(app.look_up("ceo@acme.example", cx), SetupStep::ChooseHost);
    let choices = app.read(cx, |setup, cx| setup.host_choices(cx));
    assert_eq!(choices.first(), Some(&MailProvider::Gmail));
    assert_eq!(choices.last(), Some(&MailProvider::Manual));

    keys(cx, app.onboarding, "enter");
    assert_eq!(app.step(cx), SetupStep::SignIn(MailProvider::Gmail));
    let workspace = app
        .read(cx, |setup, cx| setup.request(cx))
        .expect("the sign-in step has a request");
    assert_eq!(
        (workspace.imap_host.as_str(), workspace.imap_port),
        ("imap.gmail.com", 993)
    );
    assert_eq!(
        (workspace.smtp_host.as_str(), workspace.smtp_port),
        ("smtp.gmail.com", 465)
    );
    assert_eq!(workspace.caldav_url, None);

    keys(cx, app.onboarding, "escape");
    assert_eq!(app.step(cx), SetupStep::ChooseHost);
    keys(cx, app.onboarding, "up enter");
    assert_eq!(app.step(cx), SetupStep::SignIn(MailProvider::Manual));
    let manual = app
        .read(cx, |setup, cx| setup.request(cx))
        .expect("the sign-in step has a request");
    assert_eq!(
        (manual.imap_host, manual.smtp_host, manual.caldav_url),
        (String::new(), String::new(), None)
    );
    assert!(app.is_focused(AccountField::ImapHost, cx));
    type_text(cx, app.onboarding, "mail.acme.example");
    let host = app
        .read(cx, |setup, cx| setup.request(cx))
        .map(|request| request.imap_host);
    assert_eq!(host.as_deref(), Some("mail.acme.example"));
}

#[gpui::test]
fn icloud_custom_domains_sign_in_with_the_icloud_address(cx: &mut TestAppContext) {
    let app = launch_without_accounts(cx);
    let icloud = SetupStep::SignIn(MailProvider::ICloud);
    assert_eq!(app.look_up("ceo@cloud.example", cx), icloud);

    keys(cx, app.onboarding, "tab");
    type_text(cx, app.onboarding, "app-password");
    keys(cx, app.onboarding, "enter");
    assert_eq!(app.verifier.running_checks(), 0);
    assert!(app.is_focused(AccountField::Username, cx));

    type_text(cx, app.onboarding, "min@icloud.com");
    keys(cx, app.onboarding, "enter");
    let checked = app.verifier.last_checked();
    assert_eq!(checked.email, "ceo@cloud.example");
    assert_eq!(checked.username.as_deref(), Some("min@icloud.com"));
}

#[gpui::test]
async fn onboarding_opens_the_workspace_only_after_the_servers_accept(cx: &mut TestAppContext) {
    let app = launch_without_accounts(cx);
    app.submit_gmail(cx);
    assert!(app.read(cx, |setup, _| setup.is_verifying()));
    assert!(app.backend.accounts().is_empty(), "nothing is saved yet");

    app.verifier.reject(
        ProbeService::Imap,
        ProbeFailure::SignInRejected { server_reply: None },
        cx,
    );
    assert!(
        app.problem(cx)
            .is_some_and(|problem| problem.starts_with("IMAP sign-in failed"))
    );
    assert!(app.is_focused(AccountField::Password, cx));
    assert!(app.backend.accounts().is_empty());
    assert!(window::<PigeonWorkspace>(cx).is_none());

    type_text(cx, app.onboarding, "qrst uvwx yzab cdef");
    keys(cx, app.onboarding, "enter");
    assert_eq!(
        app.verifier.last_checked().app_password,
        "qrstuvwxyzabcdef",
        "typing replaces the rejected password"
    );
    app.verifier
        .reject(ProbeService::Smtp, ProbeFailure::Refused, cx);
    assert!(
        app.is_focused(AccountField::SmtpHost, cx),
        "server settings open on the host that failed"
    );

    keys(cx, app.onboarding, "enter");
    app.verifier.accept(cx);
    let workspace = window::<PigeonWorkspace>(cx).expect("the workspace opens");
    assert!(window::<OnboardingWindow>(cx).is_none());
    assert!(
        workspace
            .read_with(cx, |workspace, _| workspace.has_accounts())
            .expect("workspace is open")
    );
    let account = app.backend.accounts().remove(0);
    let password = app
        .vault
        .get_password(&imap_password_key(account.id))
        .expect("read vault")
        .expect("password saved");
    assert_eq!(
        password.as_str(),
        "qrstuvwxyzabcdef",
        "Google shows app passwords in groups of four"
    );
}

#[gpui::test]
async fn cancel_stops_a_slow_check_and_keeps_the_form(cx: &mut TestAppContext) {
    let app = launch_without_accounts(cx);
    app.submit_gmail(cx);
    assert_eq!(app.verifier.running_checks(), 1);

    keys(cx, app.onboarding, "escape");
    assert_eq!(app.verifier.running_checks(), 0, "the check is dropped");
    assert!(!app.read(cx, |setup, _| setup.is_verifying()));
    assert_eq!(app.step(cx), SetupStep::SignIn(MailProvider::Gmail));
    let request = app.read(cx, |setup, cx| setup.request(cx));
    assert_eq!(
        request.map(|request| request.app_password).as_deref(),
        Some("abcdefghijklmnop")
    );
    assert!(app.backend.accounts().is_empty());
}

#[gpui::test]
async fn mail_connects_alone_when_only_the_calendar_fails(cx: &mut TestAppContext) {
    let app = launch_without_accounts(cx);
    app.enter_email(cx, "min@fastmail.com");
    type_text(cx, app.onboarding, "app-password");
    keys(cx, app.onboarding, "enter");
    app.verifier
        .reject(ProbeService::CalDav, ProbeFailure::HttpStatus(404), cx);
    assert!(app.is_focused(AccountField::CalDavUrl, cx));

    app.onboarding
        .update(cx, |onboarding, window, cx| {
            let setup = onboarding.setup().clone();
            setup.update(cx, |setup, cx| setup.connect_mail_only(window, cx));
        })
        .expect("onboarding is open");
    assert!(window::<PigeonWorkspace>(cx).is_some());
    let account = app.backend.accounts().remove(0);
    let servers = app
        .backend
        .account_servers(account.id)
        .expect("servers are saved");
    assert_eq!(servers.caldav_url, None);
}

#[gpui::test]
async fn a_rejected_password_is_replaced_in_place(cx: &mut TestAppContext) {
    let (_dir, vault, backend, verifier, _) = open_sqlite_app(cx);
    let account = backend
        .add_imap_caldav_account(ImapCalDavAccountRequest {
            display_name: "Work".to_string(),
            send_as_name: None,
            email: "min@acme.test".to_string(),
            username: None,
            imap_host: "imap.acme.test".to_string(),
            imap_port: 993,
            smtp_host: "smtp.acme.test".to_string(),
            smtp_port: 465,
            caldav_url: Some("https://caldav.acme.test/".to_string()),
            app_password: "expired".to_string(),
        })
        .expect("add the account");
    backend.require_sign_in(account.id, "Invalid credentials");
    launch(cx, backend.clone());
    let workspace = window::<PigeonWorkspace>(cx).expect("the workspace opens");

    let alert = VisualTestContext::from_window(workspace.into(), cx)
        .debug_bounds("sign-in-alert")
        .expect("the workspace asks for a new password");
    let button = point(alert.right() - px(90.0), alert.top() + px(30.0));
    VisualTestContext::from_window(workspace.into(), cx)
        .simulate_click(button, Modifiers::default());
    let settings = window::<SettingsWindow>(cx).expect("Settings opens");
    let edited = settings
        .read_with(cx, |settings, cx| {
            let setup = settings.setup()?.read(cx);
            setup.editing().map(|account| account.id)
        })
        .expect("Settings is open");
    assert_eq!(edited, Some(account.id));

    keys(cx, settings, "enter");
    assert_eq!(
        verifier.last_checked().app_password,
        "expired",
        "a blank password checks the saved one"
    );
    verifier.reject(
        ProbeService::Imap,
        ProbeFailure::SignInRejected { server_reply: None },
        cx,
    );
    assert!(matches!(
        backend.sync_states().get(&account.id),
        Some(SyncState::AuthRequired { .. })
    ));

    type_text(cx, settings, "renewed");
    keys(cx, settings, "enter");
    verifier.accept(cx);

    let password = vault
        .get_password(&imap_password_key(account.id))
        .expect("read vault")
        .expect("password saved");
    assert_eq!(password.as_str(), "renewed");
    let account_ids: Vec<_> = backend
        .accounts()
        .iter()
        .map(|account| account.id)
        .collect();
    assert_eq!(
        account_ids,
        [account.id],
        "the account keeps its local mail"
    );
    assert_eq!(
        backend.sync_states().get(&account.id),
        Some(&SyncState::Idle)
    );
    assert!(
        settings
            .read_with(cx, |settings, _| settings.setup().is_none())
            .expect("Settings is open"),
        "the form closes"
    );
    assert!(
        VisualTestContext::from_window(workspace.into(), cx)
            .debug_bounds("sign-in-alert")
            .is_none(),
        "the alert is gone"
    );
}

#[gpui::test]
async fn removing_the_last_account_returns_to_onboarding(cx: &mut TestAppContext) {
    cx.update(|cx| pigeon_ui::register_ui(cx).expect("register UI"));
    launch(cx, Arc::new(InMemoryDemoBackend::seeded()));
    let workspace = window::<PigeonWorkspace>(cx).expect("demo opens the workspace");
    keys(cx, workspace, "secondary-shift-a");
    let settings = window::<SettingsWindow>(cx).expect("Settings opens");
    let remove_first = |cx: &mut TestAppContext| {
        settings
            .update(cx, |settings, window, cx| {
                let account_id = settings.accounts()[0].id;
                settings.remove_account(account_id, window, cx)
            })
            .expect("Settings is open")
    };

    remove_first(cx);
    assert_eq!(window_count(cx), 2, "one account is left");
    remove_first(cx);
    assert!(window::<OnboardingWindow>(cx).is_some());
    assert_eq!(window_count(cx), 1, "the workspace and Settings close");
}

#[gpui::test]
async fn settings_is_one_window_that_drives_the_workspace(cx: &mut TestAppContext) {
    cx.update(|cx| pigeon_ui::register_ui(cx).expect("register UI"));
    launch(cx, Arc::new(InMemoryDemoBackend::seeded()));
    let workspace = window::<PigeonWorkspace>(cx).expect("demo opens the workspace");
    assert!(window::<OnboardingWindow>(cx).is_none());

    keys(cx, workspace, "secondary-,");
    let settings = window::<SettingsWindow>(cx).expect("Settings opens");
    let tab = |cx: &mut TestAppContext| {
        settings
            .read_with(cx, |settings, _| settings.tab())
            .expect("Settings is open")
    };
    assert_eq!(tab(cx), SettingsTab::General);
    keys(cx, workspace, "secondary-shift-a");
    assert_eq!(window_count(cx), 2, "the open window is reused");
    assert_eq!(tab(cx), SettingsTab::Accounts);
    let adds_account = settings
        .read_with(cx, |settings, _| settings.setup().is_some())
        .expect("Settings is open");
    assert!(adds_account, "Add Account goes straight to the form");
    keys(cx, settings, "escape down");
    assert_eq!(tab(cx), SettingsTab::Mail);

    cx.update(|cx| {
        Preferences::update(cx, |preferences| {
            preferences.density = ThreadListDensity::UltraDense;
            preferences.inbox_filter = InboxFilterMode::DoneOnly;
        })
    });
    cx.run_until_parked();
    workspace
        .read_with(cx, |workspace, _| {
            assert_eq!(workspace.density(), ThreadListDensity::UltraDense);
            assert_eq!(workspace.inbox_filter(), InboxFilterMode::DoneOnly);
        })
        .expect("workspace is open");

    keys(cx, settings, "escape");
    assert_eq!(window_count(cx), 1);
    keys(cx, workspace, "secondary-shift-l");
    let density = cx.update(|cx| Preferences::get(cx).density);
    assert_eq!(density, ThreadListDensity::Compact);
}
