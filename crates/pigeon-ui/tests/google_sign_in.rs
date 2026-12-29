#[path = "support/google.rs"]
mod google;
#[path = "../../pigeon-connector/tests/support/mod.rs"]
mod servers;
mod support;

use std::sync::Arc;

use google::{APP_PASSWORD, ApiLetter, AuthorizePage, CLIENT_ID, FakeGoogle};
use gpui::{KeyUpEvent, Keystroke, Modifiers, TestAppContext, VisualTestContext, WindowHandle};
use pigeon_connector::google_cal_oauth::{
    GOOGLE_CALENDAR_OAUTH_SCOPE, GOOGLE_GMAIL_MODIFY_SCOPE, GOOGLE_GMAIL_SEND_SCOPE,
    GOOGLE_GMAIL_SETTINGS_BASIC_SCOPE, GOOGLE_MAIL_OAUTH_SCOPE, GoogleOAuthClientConfig,
};
use pigeon_core::model::{
    Account, InboxFilterMode, ProviderKind, SyncCursor, SyncState, ThreadSummary,
};
use pigeon_store::{
    CalDavOAuthCredentials, CredentialVault, MemoryCredentialVault, PimStore, StoreConfig,
    ThreadListQuery, caldav_password_key, imap_password_key, smtp_password_key,
};
use pigeon_ui::{
    AccountField, ComposerWindow, GoogleSignInServices, ImapCalDavAccountRequest, LaunchOptions,
    MailUiBackend, OnboardingWindow, PigeonWorkspace, SettingsTab, SettingsWindow,
    SqliteMailUiBackend, TokioRuntime, WorkspaceMode, open_launch_window, show_settings,
};
use servers::imap_server::MailServer;
use support::names::COMPUTER;
use support::{eventually, wait_until};
use tempfile::TempDir;
use tokio::runtime::Handle;
use unicode_normalization::UnicodeNormalization;

struct App {
    _dir: TempDir,
    runtime: Handle,
    vault: Arc<MemoryCredentialVault>,
    backend: Arc<SqliteMailUiBackend>,
    google: Arc<FakeGoogle>,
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
        Self::with_client(|google| Some(google.client()), cx)
    }

    fn with_client(
        client: impl FnOnce(&FakeGoogle) -> Option<GoogleOAuthClientConfig>,
        cx: &mut TestAppContext,
    ) -> Self {
        cx.update(|cx| pigeon_ui::register_ui(cx).expect("register UI"));
        cx.executor().allow_parking();
        let runtime = cx.update(|cx| cx.global::<TokioRuntime>().handle());
        let google = Arc::new(runtime.block_on(FakeGoogle::start()));
        let _entered = runtime.enter();
        let dir = TempDir::new().expect("tempdir");
        let vault = Arc::new(MemoryCredentialVault::new());
        let config = StoreConfig::new(dir.path().join("pim.sqlite3"), dir.path().join("blobs"));
        let store = PimStore::open(config, vault.clone()).expect("open store");
        let backend = SqliteMailUiBackend::new(store, runtime.clone())
            .with_google_services(google.services(client(&google)))
            .with_google_api_endpoints(google.api_base_url(), google.api_base_url())
            .with_connection_verifier(google.password_verifier());
        Self {
            _dir: dir,
            runtime: runtime.clone(),
            vault,
            backend: Arc::new(backend),
            google,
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
        AuthorizePage::open(&url)
    }

    fn approve(&self, page: &AuthorizePage, email: &str) {
        self.runtime.block_on(self.google.approve(page, email));
    }

    fn only_account(&self) -> Account {
        let mut accounts = self.backend.accounts();
        assert_eq!(accounts.len(), 1);
        accounts.remove(0)
    }

    fn refresh_token(&self, account: &Account) -> Option<String> {
        let saved = self.vault.get_caldav_oauth(account.id).expect("read vault");
        saved.map(|credentials| credentials.refresh_token.clone())
    }

    fn add_password_account(&self) -> Account {
        self.add_password_account_on("Min", "min@gmail.com", "imap.gmail.com")
    }

    fn add_password_account_on(&self, name: &str, email: &str, imap_host: &str) -> Account {
        self.backend
            .add_imap_caldav_account(ImapCalDavAccountRequest {
                display_name: name.to_string(),
                send_as_name: None,
                email: email.to_string(),
                username: None,
                imap_host: imap_host.to_string(),
                imap_port: 993,
                smtp_host: imap_host.replace("imap.", "smtp."),
                smtp_port: 465,
                caldav_url: None,
                app_password: APP_PASSWORD.to_string(),
            })
            .expect("add account")
    }

    fn add_google_account(&self) -> Account {
        self.add_google_account_with(GoogleSignInServices::ALL)
    }

    fn add_google_account_with(&self, services: GoogleSignInServices) -> Account {
        let credentials = CalDavOAuthCredentials {
            client_id: CLIENT_ID.to_string(),
            client_secret: None,
            refresh_token: "expired".to_string(),
            access_token: None,
            expires_at: None,
            mail_xoauth2: services.mail,
        };
        self.backend
            .add_google_oauth_account_with_services(
                "Min".to_string(),
                "min@gmail.com".to_string(),
                credentials,
                services,
            )
            .expect("add account")
    }

    fn saved_password(&self, account: &Account) -> Option<String> {
        let saved = self.vault.get_password(&imap_password_key(account.id));
        saved
            .expect("read vault")
            .map(|password| password.to_string())
    }

    fn inbox(&self) -> Vec<ThreadSummary> {
        let query = ThreadListQuery {
            account_id: None,
            filter_mode: InboxFilterMode::All,
            limit: 50,
            cursor: None,
        };
        let page = self.backend.store().list_threads(&query);
        page.expect("list threads").items
    }

    /// What the only account connects.
    fn services(&self) -> GoogleSignInServices {
        let status = self.backend.account_services(self.only_account().id);
        GoogleSignInServices {
            mail: status.mail_enabled,
            calendar: status.calendar_enabled,
        }
    }
}

fn asks_for(page: &AuthorizePage) -> GoogleSignInServices {
    GoogleSignInServices {
        mail: page.param("scope").contains(GOOGLE_GMAIL_MODIFY_SCOPE),
        calendar: page.param("scope").contains(GOOGLE_CALENDAR_OAUTH_SCOPE),
    }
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

/// Runs a command from the menu of the first account.
fn choose(settings: WindowHandle<SettingsWindow>, item: &'static str, cx: &mut TestAppContext) {
    click(settings, "account-menu-0", cx);
    click(settings, item, cx);
}

/// Whether the menu of the first account has a command.
fn offers(
    settings: WindowHandle<SettingsWindow>,
    item: &'static str,
    cx: &mut TestAppContext,
) -> bool {
    click(settings, "account-menu-0", cx);
    let is_offered = shows(settings, item, cx);
    keys(settings, "escape", cx);
    is_offered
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
fn one_click_connects_gmail_and_google_calendar(cx: &mut TestAppContext) {
    let app = App::start(cx);
    let onboarding = app.onboard("min@gmail.com", cx);
    let mut window = VisualTestContext::from_window(onboarding.into(), cx);
    let google = window.debug_bounds("sign-in-with-google").expect("primary");
    let password = window.debug_bounds("use-app-password").expect("fallback");
    assert!(google.bottom() <= password.top(), "Google comes first");

    click(onboarding, "sign-in-with-google", cx);
    let page = app.browser(None, cx);
    for scope in [
        GOOGLE_GMAIL_MODIFY_SCOPE,
        GOOGLE_GMAIL_SEND_SCOPE,
        GOOGLE_GMAIL_SETTINGS_BASIC_SCOPE,
        GOOGLE_CALENDAR_OAUTH_SCOPE,
    ] {
        assert!(page.param("scope").contains(scope), "{scope}");
    }
    assert_eq!(page.param("client_id"), CLIENT_ID);
    assert_eq!(page.param("login_hint"), "min@gmail.com");
    assert!(app.backend.accounts().is_empty(), "nothing is saved yet");
    assert!(shows(onboarding, "cancel-verification", cx));

    app.approve(&page, "min@gmail.com");
    let backend = app.backend.clone();
    wait_until(cx, "the account", || !backend.accounts().is_empty());
    assert!(find::<PigeonWorkspace>(cx).is_some());
    let account = app.only_account();
    assert_eq!(
        account.display_name, "Min Kim",
        "the name comes from Google"
    );
    assert!(app.backend.has_google_mail_oauth(account.id));
    assert!(app.backend.has_google_calendar_oauth(account.id));
    assert_eq!(app.refresh_token(&account).as_deref(), Some("refresh-1"));
}

#[gpui::test]
fn a_cancelled_or_refused_sign_in_leaves_the_app_password(cx: &mut TestAppContext) {
    let app = App::start(cx);
    let onboarding = app.onboard("min@gmail.com", cx);
    let is_waiting = |cx: &mut TestAppContext| shows(onboarding, "cancel-verification", cx);

    keys(onboarding, "enter", cx);
    let page = app.browser(None, cx);
    click(onboarding, "cancel-verification", cx);
    assert!(!is_waiting(cx));
    wait_until(cx, "the listener to close", || {
        !app.runtime.block_on(page.is_awaited())
    });

    let first = cx.opened_url();
    keys(onboarding, "enter", cx);
    let page = app.browser(first, cx);
    app.runtime.block_on(page.deny());
    wait_to_see(onboarding, "setup-problem", cx);
    assert!(app.backend.accounts().is_empty());

    click(onboarding, "use-app-password", cx);
    assert!(!shows(onboarding, "setup-problem", cx));
    type_text(onboarding, "abcd efgh ijkl mnop", cx);
    keys(onboarding, "enter", cx);
    let backend = app.backend.clone();
    wait_until(cx, "the account", || !backend.accounts().is_empty());
    let account = app.only_account();
    assert!(!app.backend.has_google_calendar_oauth(account.id));
    let servers = app.backend.account_servers(account.id).expect("servers");
    assert_eq!(servers.caldav_url, None);
    let password = app
        .vault
        .get_password(&imap_password_key(account.id))
        .expect("read vault");
    assert_eq!(password.as_deref().map(String::as_str), Some(APP_PASSWORD));
}

#[gpui::test]
fn the_keyboard_reaches_both_ways_to_sign_in_and_goes_back(cx: &mut TestAppContext) {
    let app = App::start(cx);
    let onboarding = app.onboard("min@gmail.com", cx);
    keys(onboarding, "tab tab tab tab", cx);
    press(onboarding, "enter", cx);
    assert!(shows(onboarding, "back-to-google", cx));
    assert_eq!(cx.opened_url(), None);
    keys(onboarding, "escape", cx);
    assert!(shows(onboarding, "sign-in-with-google", cx));
    keys(onboarding, "escape", cx);
    assert!(shows(onboarding, "continue-with-email", cx));
}

#[gpui::test]
fn a_build_without_a_google_client_takes_one_or_an_app_password(cx: &mut TestAppContext) {
    let app = App::with_client(|_| None, cx);
    let onboarding = app.onboard("min@gmail.com", cx);
    click(onboarding, "sign-in-with-google", cx);
    assert_eq!(cx.opened_url(), None, "there is no client to sign in with");
    assert!(shows(onboarding, "use-app-password", cx));
    let is_asked = onboarding
        .update(cx, |onboarding, window, cx| {
            let setup = onboarding.setup().read(cx);
            let client = setup.input(AccountField::GoogleClientId);
            gpui::Focusable::focus_handle(client, cx).is_focused(window)
        })
        .expect("onboarding is open");
    assert!(is_asked);

    type_text(onboarding, "my-client.oauth.example", cx);
    keys(onboarding, "enter", cx);
    let page = app.browser(None, cx);
    assert_eq!(page.param("client_id"), "my-client.oauth.example");
    keys(onboarding, "escape", cx);

    click(onboarding, "use-app-password", cx);
    type_text(onboarding, "abcd efgh ijkl mnop", cx);
    keys(onboarding, "enter", cx);
    let backend = app.backend.clone();
    wait_until(cx, "the account", || !backend.accounts().is_empty());
}

#[gpui::test]
fn an_app_password_account_adds_google_calendar_later(cx: &mut TestAppContext) {
    let app = App::start(cx);
    let account = app.add_password_account();
    app.launch(cx);
    let settings = open_account_settings(&app, cx);
    assert!(!offers(settings, "menu-item-Reconnect…", cx));

    click(settings, "calendar-switch-off-0", cx);
    let page = app.browser(None, cx);
    assert!(page.param("scope").contains(GOOGLE_CALENDAR_OAUTH_SCOPE));
    assert!(!page.param("scope").contains(GOOGLE_GMAIL_MODIFY_SCOPE));
    assert!(!page.param("scope").contains(GOOGLE_MAIL_OAUTH_SCOPE));
    app.approve(&page, "min@gmail.com");
    let backend = app.backend.clone();
    wait_until(cx, "the calendar", || {
        backend.has_google_calendar_oauth(account.id)
    });
    assert!(!app.backend.has_google_mail_oauth(account.id));
    wait_to_see(settings, "calendar-switch-on-0", cx);
    assert!(offers(settings, "menu-item-Reconnect…", cx));

    // Google Calendar refuses passwords, so a new one is only checked for mail.
    choose(settings, "menu-item-Edit Account…", cx);
    type_text(settings, "abcd efgh ijkl mnop", cx);
    keys(settings, "enter", cx);
    wait_to_see(settings, "account-card-0", cx);
    assert!(app.backend.has_google_calendar_oauth(account.id));
}

#[gpui::test]
fn an_expired_google_sign_in_is_renewed_for_the_same_account_only(cx: &mut TestAppContext) {
    let app = App::start(cx);
    let account = app.add_google_account();
    app.backend.require_sign_in(
        account.id,
        "Google Calendar OAuth token rejected (invalid_grant)",
    );
    app.launch(cx);
    let workspace = find::<PigeonWorkspace>(cx).expect("the workspace opens");
    click(workspace, "sign-in-again", cx);
    let settings = find::<SettingsWindow>(cx).expect("Settings opens");
    let page = app.browser(None, cx);

    app.approve(&page, "someone.else@gmail.com");
    let problem = eventually(cx, "a reason", |cx| setup_problem(settings, cx));
    assert!(
        problem.contains("someone.else@gmail.com") && problem.contains("min@gmail.com"),
        "{problem}"
    );
    assert_eq!(app.refresh_token(&account).as_deref(), Some("expired"));

    let first = cx.opened_url();
    click(settings, "reconnect-google", cx);
    let page = app.browser(first, cx);
    app.approve(&page, "min@gmail.com");
    wait_until(cx, "the new sign-in", || {
        app.refresh_token(&account).as_deref() == Some("refresh-2")
    });
    wait_to_see(settings, "account-card-0", cx);
    let states = app.backend.sync_states();
    assert_eq!(states.get(&account.id), Some(&SyncState::Idle));
    eventually(cx, "the alert to go away", |cx| {
        (!shows(workspace, "sign-in-alert", cx)).then_some(())
    });
}

#[gpui::test]
fn a_google_account_switches_to_an_app_password_and_keeps_its_calendar(cx: &mut TestAppContext) {
    let app = App::start(cx);
    let account = app.add_google_account();
    app.launch(cx);
    let settings = open_account_settings(&app, cx);

    choose(settings, "menu-item-Use App Password…", cx);
    keys(settings, "enter", cx);
    assert_eq!(
        setup_problem(settings, cx).as_deref(),
        Some("Enter your password"),
        "there is no saved password to keep"
    );
    type_text(settings, "abcd efgh ijkl mnop", cx);
    keys(settings, "enter", cx);
    let backend = app.backend.clone();
    wait_until(cx, "the switch", || {
        !backend.has_google_mail_oauth(account.id)
    });
    assert!(app.backend.has_google_calendar_oauth(account.id));
    let servers = app.backend.account_servers(account.id).expect("servers");
    assert!(servers.caldav_url.is_some());
}

/// A rename touches nothing but the names: not the tokens, the sync cursor, or a sign-in that
/// Google already refused.
#[gpui::test]
fn a_google_account_is_renamed_without_a_new_sign_in(cx: &mut TestAppContext) {
    let app = App::start(cx);
    let account = Account {
        mail_sync_cursor: SyncCursor::Gmail {
            history_id: Some("300".to_string()),
            backfill_page_token: None,
        },
        ..app.add_google_account()
    };
    app.backend.store().upsert_account(&account).expect("sync");
    app.backend.require_sign_in(account.id, "invalid_grant");
    let refused = app.backend.sync_states();
    let settings = open_account_settings(&app, cx);

    choose(settings, "menu-item-Edit Account…", cx);
    assert!(shows(settings, "Signs in with Google", cx));
    assert!(!shows(settings, "account-password", cx));
    assert!(!shows(settings, "toggle-servers", cx));
    assert!(!shows(settings, "switch-to-google", cx));
    let decomposed = |text: &str| text.nfd().collect::<String>();
    keys(settings, "secondary-a", cx);
    type_text(settings, &decomposed(" 회사 메일 "), cx);
    keys(settings, "tab secondary-a", cx);
    type_text(settings, &decomposed("김민"), cx);
    keys(settings, "enter", cx);

    wait_to_see(settings, "min@gmail.com · Google · Mail & Calendar", cx);
    let reopened = SqliteMailUiBackend::new(app.backend.store().clone(), app.runtime.clone());
    let renamed = reopened.accounts().remove(0);
    assert_eq!(renamed.display_name, "회사 메일");
    assert_eq!(renamed.outbound_sender_name(), Some("김민"));
    assert_eq!(renamed.provider, ProviderKind::GoogleApi);
    assert_eq!(renamed.mail_sync_cursor, account.mail_sync_cursor);
    assert_eq!(app.refresh_token(&account).as_deref(), Some("expired"));
    assert_eq!(app.backend.sync_states(), refused);
    assert_eq!(cx.opened_url(), None);
}

#[gpui::test]
fn a_google_account_that_the_keychain_forgot_still_asks_google(cx: &mut TestAppContext) {
    let app = App::start(cx);
    let account = app.add_google_account();
    app.vault.delete_caldav_oauth(account.id).expect("forget");
    let settings = open_account_settings(&app, cx);
    choose(settings, "menu-item-Edit Account…", cx);
    assert!(shows(settings, "Signs in with Google", cx));
    assert!(!shows(settings, "account-password", cx));
    keys(settings, "escape", cx);

    choose(settings, "menu-item-Reconnect…", cx);
    let page = app.browser(None, cx);
    assert_eq!(asks_for(&page), GoogleSignInServices::ALL);
}

/// The coordinator that ran the account over IMAP goes on with the Google APIs, on the same mail.
#[gpui::test]
fn an_app_password_account_switches_to_google_in_place(cx: &mut TestAppContext) {
    let app = App::start(cx);
    let letters = [
        ApiLetter {
            id: "gm-1",
            rfc_message_id: "<kept@example.com>",
            subject: "Before the switch",
        },
        ApiLetter {
            id: "gm-2",
            rfc_message_id: "<new@example.com>",
            subject: "After the switch",
        },
    ];
    app.runtime
        .block_on(app.google.serve_api("min@gmail.com", &letters));
    let account = app.add_password_account();
    let imap = app.runtime.block_on(MailServer::start());
    imap.deliver("INBOX", servers::mail("kept", "Before the switch"));
    app.backend
        .spawn_imap_caldav_coordinator(
            account.id,
            servers::imap_config(&imap),
            servers::auth(),
            None,
            servers::quiet_config(),
        )
        .expect("start syncing");
    app.backend.trigger_sync(Some(account.id)).expect("sync");
    wait_until(cx, "mail over IMAP", || app.inbox().len() == 1);
    let kept = app.inbox().remove(0).id;

    app.launch(cx);
    let settings = open_account_settings(&app, cx);
    choose(settings, "menu-item-Switch to Google OAuth…", cx);
    let page = app.browser(None, cx);
    assert_eq!(page.param("login_hint"), "min@gmail.com");
    assert_eq!(asks_for(&page), GoogleSignInServices::ALL);
    app.approve(&page, "min@gmail.com");

    wait_to_see(settings, "mail-switch-on-0", cx);
    assert!(shows(settings, "calendar-switch-on-0", cx));
    let switched = app.only_account();
    assert_eq!(switched.id, account.id);
    assert_eq!(switched.provider, ProviderKind::GoogleApi);
    assert_eq!(switched.display_name, "Min", "Google calls them Min Kim");
    assert_eq!(app.refresh_token(&account).as_deref(), Some("refresh-1"));
    for key in [imap_password_key, smtp_password_key, caldav_password_key] {
        let password = app.vault.get_password(&key(account.id));
        assert!(
            password.expect("read vault").is_none(),
            "{}",
            key(account.id)
        );
    }

    wait_until(cx, "mail over the Gmail API", || app.inbox().len() == 2);
    let conversation = app.inbox().into_iter().find(|thread| thread.id == kept);
    assert_eq!(
        conversation.expect("the same conversation").subject,
        "Before the switch"
    );
    let synced_at = |app: &App| {
        let details = app.backend.account_sync_details();
        details.get(&account.id).and_then(|it| it.last_synced_at)
    };
    wait_until(cx, "the first sync to end", || {
        app.backend.sync_states().get(&account.id) == Some(&SyncState::Idle)
    });
    let before = synced_at(&app);
    imap.clear_log();
    app.backend.trigger_sync(Some(account.id)).expect("sync");
    wait_until(cx, "another sync", || synced_at(&app) > before);
    assert_eq!(imap.log(), Vec::<String>::new(), "IMAP is out of use");

    assert!(!offers(settings, "menu-item-Switch to Google OAuth…", cx));
    assert!(offers(settings, "menu-item-Reconnect…", cx));
}

#[gpui::test]
fn only_an_app_password_account_of_google_offers_the_switch(cx: &mut TestAppContext) {
    let app = App::start(cx);
    for (email, imap_host, in_menu, in_form) in [
        ("issac@gmail.com", "imap.gmail.com", true, true),
        ("user@corp.io", "imap.gmail.com", true, true),
        ("user@corp.io", "imap.googlemail.com", true, true),
        // Nothing says who runs these servers, so only the form asks.
        ("user@corp.io", "imap.corp.io", false, true),
        ("user@me.com", "imap.mail.me.com", false, false),
        ("user@corp.io", "outlook.office365.com", false, false),
    ] {
        let account = app.add_password_account_on("User", email, imap_host);
        let settings = open_account_settings(&app, cx);
        let is_offered = offers(settings, "menu-item-Switch to Google OAuth…", cx);
        assert_eq!(is_offered, in_menu, "{email} on {imap_host}");
        choose(settings, "menu-item-Edit Account…", cx);
        assert!(shows(settings, "account-password", cx));
        let is_offered = shows(settings, "switch-to-google", cx);
        assert_eq!(is_offered, in_form, "{email} on {imap_host}");
        settings
            .update(cx, |_, window, _| window.remove_window())
            .expect("Settings is open");
        app.backend.remove_account(account.id).expect("remove");
    }
}

#[gpui::test]
fn the_edit_form_switches_an_account_that_has_no_name_yet(cx: &mut TestAppContext) {
    let app = App::start(cx);
    for name in ["user@corp.io", "user"] {
        let account = app.add_password_account_on(name, "user@corp.io", "imap.corp.io");
        let settings = open_account_settings(&app, cx);
        choose(settings, "menu-item-Edit Account…", cx);
        let before = cx.opened_url();
        click(settings, "switch-to-google", cx);
        let page = app.browser(before, cx);
        assert_eq!(page.param("login_hint"), "user@corp.io");
        app.approve(&page, "user@corp.io");
        wait_to_see(settings, "mail-switch-on-0", cx);

        let switched = app.only_account();
        assert_eq!(switched.id, account.id);
        assert_eq!(switched.display_name, "Min Kim", "Google knows the name");
        let servers = app.backend.account_servers(account.id).expect("servers");
        assert_eq!(servers.imap_host, "imap.gmail.com");
        settings
            .update(cx, |_, window, _| window.remove_window())
            .expect("Settings is open");
        app.backend.remove_account(account.id).expect("remove");
    }
}

#[gpui::test]
fn a_switch_takes_only_the_google_account_of_the_same_address(cx: &mut TestAppContext) {
    let app = App::start(cx);
    app.add_password_account_on("Issac", "issac@gmail.com", "imap.gmail.com");
    let account = app.only_account();
    let is_untouched = || {
        app.only_account() == account
            && app.refresh_token(&account).is_none()
            && app.saved_password(&account).as_deref() == Some(APP_PASSWORD)
    };
    let settings = open_account_settings(&app, cx);
    choose(settings, "menu-item-Switch to Google OAuth…", cx);
    let page = app.browser(None, cx);
    app.approve(&page, "work@company.com");
    let problem = eventually(cx, "a reason", |cx| setup_problem(settings, cx));
    assert_eq!(
        problem,
        "Signed in as work@company.com. Sign in with issac@gmail.com to switch this account."
    );
    assert!(is_untouched());

    app.google.hide_identity();
    let before = cx.opened_url();
    click(settings, "switch-to-google", cx);
    let page = app.browser(before, cx);
    app.approve(&page, "issac@gmail.com");
    eventually(cx, "a reason", |cx| setup_problem(settings, cx));
    assert!(is_untouched(), "nobody knows whose sign-in it is");
}

#[gpui::test]
fn a_switch_without_a_google_client_asks_for_one(cx: &mut TestAppContext) {
    let app = App::with_client(|_| None, cx);
    app.add_password_account();
    let settings = open_account_settings(&app, cx);
    choose(settings, "menu-item-Switch to Google OAuth…", cx);
    assert_eq!(
        setup_problem(settings, cx).as_deref(),
        Some("Enter a client ID")
    );
    assert_eq!(cx.opened_url(), None);
}

#[gpui::test]
fn mail_alone_signs_in_and_the_calendar_comes_and_goes_in_settings(cx: &mut TestAppContext) {
    let app = App::start(cx);
    let onboarding = app.onboard("min@gmail.com", cx);
    let help = "App passwords connect mail only.";
    assert!(shows(onboarding, help, cx));
    click(onboarding, "google-service-calendar", cx);
    click(onboarding, "google-service-mail", cx);

    click(onboarding, "sign-in-with-google", cx);
    let page = app.browser(None, cx);
    assert_eq!(
        asks_for(&page),
        GoogleSignInServices::MAIL_ONLY,
        "the last service stays chosen"
    );
    app.approve(&page, "min@gmail.com");
    let workspace = eventually(cx, "the workspace", find::<PigeonWorkspace>);
    assert_eq!(app.services(), GoogleSignInServices::MAIL_ONLY);
    assert_eq!(mode(workspace, cx), WorkspaceMode::Mail);

    let settings = open_account_settings(&app, cx);
    click(settings, "mail-switch-locked-0", cx);
    assert!(
        !shows(settings, "account-confirm-0", cx),
        "nothing would be left"
    );
    let first = cx.opened_url();
    click(settings, "calendar-switch-off-0", cx);
    let page = app.browser(first, cx);
    assert_eq!(
        asks_for(&page),
        GoogleSignInServices::ALL,
        "the new sign-in replaces the one that Gmail uses"
    );
    app.approve(&page, "min@gmail.com");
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
    let onboarding = app.onboard("min@gmail.com", cx);
    keys(onboarding, "tab", cx);
    press(onboarding, "space", cx);
    keys(onboarding, "enter", cx);
    let page = app.browser(None, cx);
    assert_eq!(asks_for(&page), GoogleSignInServices::CALENDAR_ONLY);
    app.approve(&page, "min@gmail.com");
    let workspace = eventually(cx, "the workspace", find::<PigeonWorkspace>);
    assert_eq!(app.services(), GoogleSignInServices::CALENDAR_ONLY);
    assert_eq!(mode(workspace, cx), WorkspaceMode::Calendar);

    keys(workspace, "secondary-n", cx);
    assert!(find::<ComposerWindow>(cx).is_none());
    workspace
        .read_with(cx, |workspace, _| {
            assert_eq!(
                workspace.toast_messages(),
                ["Connect a mail account in Settings to send email"]
            );
        })
        .expect("the workspace is open");

    keys(workspace, "secondary-1", cx);
    assert!(shows(workspace, "no-mail-account", cx));
    assert!(
        !shows(workspace, "account-unified", cx),
        "there are no folders"
    );
    keys(workspace, "/ secondary-2 secondary-1", cx);
    assert_eq!(
        mode(workspace, cx),
        WorkspaceMode::Mail,
        "shortcuts still work"
    );

    click(workspace, "add-mail-account", cx);
    let settings = find::<SettingsWindow>(cx).expect("Settings opens");
    keys(settings, "escape", cx);
    assert!(
        shows(settings, "calendar-switch-locked-0", cx),
        "nothing would be left"
    );
    let first = cx.opened_url();
    click(settings, "mail-switch-off-0", cx);
    let page = app.browser(first, cx);
    assert_eq!(
        asks_for(&page),
        GoogleSignInServices::ALL,
        "the new sign-in replaces the one that the calendar uses"
    );
    app.approve(&page, "min@gmail.com");
    wait_to_see(settings, "mail-switch-on-0", cx);
    assert_eq!(app.services(), GoogleSignInServices::ALL);
    assert!(!shows(workspace, "no-mail-account", cx));
    assert!(shows(workspace, "account-unified", cx));

    click(settings, "mail-switch-on-0", cx);
    click(settings, "account-confirm-0", cx);
    assert_eq!(app.services(), GoogleSignInServices::CALENDAR_ONLY);
    assert!(shows(workspace, "no-mail-account", cx));
}

#[gpui::test]
fn a_new_address_starts_with_both_services_chosen(cx: &mut TestAppContext) {
    let app = App::start(cx);
    let onboarding = app.onboard("min@gmail.com", cx);
    click(onboarding, "google-service-mail", cx);
    keys(onboarding, "escape", cx);
    keys(onboarding, "enter", cx);
    click(onboarding, "sign-in-with-google", cx);
    assert_eq!(asks_for(&app.browser(None, cx)), GoogleSignInServices::ALL);
}

#[gpui::test]
fn signing_in_again_asks_only_for_the_connected_service(cx: &mut TestAppContext) {
    let app = App::start(cx);
    let account = app.add_google_account_with(GoogleSignInServices::CALENDAR_ONLY);
    app.backend.require_sign_in(
        account.id,
        "Google Calendar OAuth token rejected (invalid_grant)",
    );
    app.launch(cx);
    let workspace = find::<PigeonWorkspace>(cx).expect("the workspace opens");
    click(workspace, "sign-in-again", cx);
    let page = app.browser(None, cx);
    assert_eq!(asks_for(&page), GoogleSignInServices::CALENDAR_ONLY);
    app.approve(&page, "min@gmail.com");
    wait_until(cx, "the new sign-in", || {
        app.refresh_token(&account).as_deref() == Some("refresh-1")
    });
    assert_eq!(app.services(), GoogleSignInServices::CALENDAR_ONLY);
}

/// The card names the provider, never one of its servers, and explains a failure in a sentence.
#[gpui::test]
fn an_account_card_says_who_runs_it_and_what_went_wrong(cx: &mut TestAppContext) {
    let app = App::start(cx);
    let account = app.add_google_account();
    app.launch(cx);
    let settings = open_account_settings(&app, cx);
    assert!(shows(
        settings,
        "min@gmail.com · Google · Mail & Calendar",
        cx
    ));
    assert!(!shows(settings, "account-problem-0", cx));

    app.backend.require_sign_in(
        account.id,
        "local store error: storage error: SQLite error: UNIQUE constraint failed: messages.id",
    );
    cx.run_until_parked();
    let problem = format!("Pigeon couldn't save new mail on this {COMPUTER}").leak();
    wait_to_see(settings, problem, cx);
    assert!(shows(settings, "account-sign-in-0", cx));
}

#[gpui::test]
fn the_account_menu_works_from_the_keyboard(cx: &mut TestAppContext) {
    let app = App::start(cx);
    app.add_google_account();
    app.launch(cx);
    let settings = open_account_settings(&app, cx);
    click(settings, "account-menu-0", cx);
    keys(settings, "up enter", cx);
    assert!(
        shows(settings, "account-confirm-0", cx),
        "the last command asks before it removes the account"
    );
    assert!(
        !shows(settings, "menu-item-Sync Now", cx),
        "the menu is closed"
    );
    assert_eq!(app.backend.accounts().len(), 1);
}
