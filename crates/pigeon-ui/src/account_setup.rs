use std::sync::Arc;

use gpui::{
    AnyElement, App, ClickEvent, Context, Entity, EventEmitter, FocusHandle, Focusable, Render,
    ScrollHandle, SharedString, Subscription, Task, Window, div, prelude::*, px,
};
use noon::{
    Alert, AlertTone, Badge, BadgeTone, Button, ButtonSize, Field, FontWeight, HelpText, Icon,
    IconName, Label, MotionDuration, MotionExt, NoonAppExt, Radius, SETTLE_RISE_PX, Spinner,
    Switch, TypeScale,
};
use pigeon_connector::{
    ConnectionProbeError, ConnectionProbeReport, DetectedProvider, ProbeService,
};
use pigeon_core::model::{Account, ProviderKind};

use crate::account_identity::{ACCOUNT_LABEL_PLACEHOLDER, SEND_AS_PLACEHOLDER};
use crate::actions::{
    CTX_ACCOUNT_SETUP, ConfirmItem, Dismiss, InputSelectAll, SelectNextItem, SelectPrevItem,
};
use crate::bridge::{
    AccountServers, AccountVerificationError, BackendError, ImapCalDavAccountRequest,
    MailUiBackend, reject_duplicate_account,
};
use crate::external_urls::open_external_web_url;
use crate::google_sign_in::{GoogleGoal, GoogleMethod, GoogleService, GoogleSignIn};
use crate::mail_provider::{
    AddressDomain, DomainHost, MailProvider, email_domain, is_expected_calendar, needs_oauth,
    proton_bridge_servers,
};
use crate::microsoft_sign_in::{MicrosoftGoal, MicrosoftMethod, MicrosoftSignIn};
use crate::platform_text::host;
use crate::text_input::{TextInput, TextInputEvent};

/// GPUI does not clip children to rounded corners, so the end rows round their own.
const ROW_CORNER: f32 = Radius::LG - 1.0;
const ROW_HEIGHT: f32 = 48.0;
const DISABLED_OPACITY: f32 = 0.5;
const USERNAME_PLACEHOLDER: &str = "Same as your email address";
const EMAIL_HELP: &str = "Pigeon automatically tries to find the servers for your email.";
const REQUIRED: &str = "Required";
const MICROSOFT_SERVICES: &str = "Outlook Mail and Calendar";
const PASSWORD_KEPT: &str = "Leave blank to keep the current one";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SetupStep {
    Email,
    ChooseHost,
    SignIn(MailProvider),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AccountField {
    Email,
    Password,
    DisplayName,
    SendAsName,
    Username,
    ImapHost,
    ImapPort,
    SmtpHost,
    SmtpPort,
    CalDavUrl,
    GoogleClientId,
    GoogleClientSecret,
}

impl AccountField {
    const SERVERS: [Self; 6] = [
        Self::ImapHost,
        Self::ImapPort,
        Self::SmtpHost,
        Self::SmtpPort,
        Self::CalDavUrl,
        Self::Username,
    ];
    pub(crate) const GOOGLE_CLIENT: [Self; 2] = [Self::GoogleClientId, Self::GoogleClientSecret];
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InvalidAccountField {
    pub field: AccountField,
    pub message: &'static str,
}

#[derive(Debug, Clone)]
pub enum AccountSetupEvent {
    Cancelled,
    AccountAdded(Account),
    AccountUpdated(Account),
}

struct SetupForm {
    email: Entity<TextInput>,
    app_password: Entity<TextInput>,
    display_name: Entity<TextInput>,
    send_as_name: Entity<TextInput>,
    username: Entity<TextInput>,
    imap_host: Entity<TextInput>,
    imap_port: Entity<TextInput>,
    smtp_host: Entity<TextInput>,
    smtp_port: Entity<TextInput>,
    caldav_url: Entity<TextInput>,
    google_client_id: Entity<TextInput>,
    google_client_secret: Entity<TextInput>,
}

impl SetupForm {
    fn new(
        password_placeholder: &'static str,
        window: &mut Window,
        cx: &mut Context<AccountSetup>,
    ) -> Self {
        let mut input =
            |placeholder: &'static str| cx.new(|cx| TextInput::new(placeholder, window, cx));
        Self {
            email: input("you@example.com"),
            display_name: input(ACCOUNT_LABEL_PLACEHOLDER),
            send_as_name: input(SEND_AS_PLACEHOLDER),
            username: input(USERNAME_PLACEHOLDER),
            imap_host: input("imap.example.com"),
            imap_port: input("993"),
            smtp_host: input("smtp.example.com"),
            smtp_port: input("465"),
            caldav_url: input("https://caldav.example.com/"),
            google_client_id: input(REQUIRED),
            google_client_secret: cx.new(|cx| TextInput::new_masked("Optional", window, cx)),
            app_password: cx.new(|cx| TextInput::new_masked(password_placeholder, window, cx)),
        }
    }

    fn input(&self, field: AccountField) -> &Entity<TextInput> {
        match field {
            AccountField::Email => &self.email,
            AccountField::Password => &self.app_password,
            AccountField::DisplayName => &self.display_name,
            AccountField::SendAsName => &self.send_as_name,
            AccountField::Username => &self.username,
            AccountField::ImapHost => &self.imap_host,
            AccountField::ImapPort => &self.imap_port,
            AccountField::SmtpHost => &self.smtp_host,
            AccountField::SmtpPort => &self.smtp_port,
            AccountField::CalDavUrl => &self.caldav_url,
            AccountField::GoogleClientId => &self.google_client_id,
            AccountField::GoogleClientSecret => &self.google_client_secret,
        }
    }

    /// Every field but the username, which has its own subscription.
    fn lasting_inputs(&self) -> [&Entity<TextInput>; 11] {
        [
            &self.email,
            &self.app_password,
            &self.display_name,
            &self.send_as_name,
            &self.imap_host,
            &self.imap_port,
            &self.smtp_host,
            &self.smtp_port,
            &self.caldav_url,
            &self.google_client_id,
            &self.google_client_secret,
        ]
    }

    fn email(&self, cx: &App) -> String {
        self.email.read(cx).text().trim().to_string()
    }

    fn fill_servers(&self, servers: AccountServers, window: &Window, cx: &mut App) {
        for (input, value) in [
            (&self.imap_host, servers.imap_host),
            (&self.imap_port, servers.imap_port.to_string()),
            (&self.smtp_host, servers.smtp_host),
            (&self.smtp_port, servers.smtp_port.to_string()),
            (&self.caldav_url, servers.caldav_url.unwrap_or_default()),
            (&self.username, servers.username.unwrap_or_default()),
        ] {
            input.update(cx, |input, cx| input.set_text(value, window, cx));
        }
    }

    fn request(&self, provider: MailProvider, cx: &App) -> ImapCalDavAccountRequest {
        let text = |input: &Entity<TextInput>| input.read(cx).text().trim().to_string();
        let optional =
            |input: &Entity<TextInput>| Some(text(input)).filter(|text| !text.is_empty());
        let email = self.email(cx);
        let password = self.app_password.read(cx).text();
        let app_password = match provider {
            MailProvider::Gmail => password.split_whitespace().collect(),
            MailProvider::Manual => password.to_string(),
            _ => password.trim().to_string(),
        };
        ImapCalDavAccountRequest {
            display_name: optional(&self.display_name).unwrap_or_else(|| email.clone()),
            send_as_name: Some(text(&self.send_as_name)),
            email,
            username: optional(&self.username),
            imap_host: text(&self.imap_host),
            imap_port: text(&self.imap_port).parse().unwrap_or(0),
            smtp_host: text(&self.smtp_host),
            smtp_port: text(&self.smtp_port).parse().unwrap_or(0),
            caldav_url: optional(&self.caldav_url),
            app_password,
        }
    }
}

pub(crate) struct SetupProblem {
    pub(crate) title: Option<&'static str>,
    pub(crate) message: SharedString,
    /// Set when mail already works, so the account can be saved without calendars.
    pub(crate) mail_only_request: Option<ImapCalDavAccountRequest>,
}

struct Verification {
    status: &'static str,
    _task: Task<()>,
}

struct DomainSearch {
    domain: String,
    _task: Task<()>,
}

/// Signs in to an account: email address first, then its provider, then the password. Also edits
/// a connected account. Shared by onboarding and Settings.
pub struct AccountSetup {
    pub(crate) backend: Arc<dyn MailUiBackend>,
    pub(crate) step: SetupStep,
    pub(crate) editing: Option<Account>,
    chose_host: bool,
    highlighted: usize,
    root_focus: FocusHandle,
    scroll: ScrollHandle,
    form: SetupForm,
    gutter: f32,
    shows_servers: bool,
    pub(crate) problem: Option<SetupProblem>,
    verification: Option<Verification>,
    search: Option<DomainSearch>,
    needs_proton_bridge: bool,
    /// The servers in the form are the ones the domain names in DNS.
    has_found_servers: bool,
    /// The calendar address that DNS names on another domain. It is in the form, and gets the
    /// password, only while the user wants that.
    outside_calendar: Option<String>,
    pub(crate) google: GoogleSignIn,
    /// `None` when this build or this account has no use for Microsoft sign-in.
    pub(crate) microsoft: Option<MicrosoftSignIn>,
    username_events: Subscription,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<AccountSetupEvent> for AccountSetup {}

impl AccountSetup {
    pub fn new(
        backend: Arc<dyn MailUiBackend>,
        gutter: f32,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        Self::with_form(REQUIRED, backend, gutter, window, cx)
    }

    /// Starts on the sign-in step of a connected account, with its saved servers filled in.
    pub fn edit(
        account: Account,
        backend: Arc<dyn MailUiBackend>,
        gutter: f32,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let email = account.primary_email.clone();
        let saved = backend.account_servers(account.id);
        let microsoft = MicrosoftSignIn::for_account(&account, backend.as_ref());
        let provider = match &saved {
            // The address may be from anywhere, such as Gmail.
            _ if microsoft.is_some() => MailProvider::Outlook,
            Some(servers) => MailProvider::for_imap_host(&servers.imap_host),
            None if account.provider == ProviderKind::GoogleApi => MailProvider::Gmail,
            None => MailProvider::detect(&email).unwrap_or(MailProvider::Manual),
        };
        let google = GoogleSignIn::for_account(&account, saved.as_ref(), backend.as_ref());
        let servers =
            saved.unwrap_or_else(|| provider.servers(&email, AddressDomain::ProviderOwned));
        let has_no_password = google.goal == GoogleGoal::Reconnect;
        let password_placeholder = if has_no_password {
            REQUIRED
        } else {
            PASSWORD_KEPT
        };

        let mut setup = Self::with_form(password_placeholder, backend, gutter, window, cx);
        setup.form.fill_servers(servers, window, cx);
        for (input, value) in [
            (&setup.form.email, email),
            (&setup.form.display_name, account.display_name.clone()),
            (
                &setup.form.send_as_name,
                account
                    .outbound_sender_name()
                    .unwrap_or_default()
                    .to_string(),
            ),
        ] {
            input.update(cx, |input, cx| input.set_text(value, window, cx));
        }
        setup.step = SetupStep::SignIn(provider);
        setup.shows_servers = !has_no_password;
        setup.google = google;
        setup.microsoft = microsoft;
        setup.editing = Some(account);
        setup
    }

    fn with_form(
        password_placeholder: &'static str,
        backend: Arc<dyn MailUiBackend>,
        gutter: f32,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let form = SetupForm::new(password_placeholder, window, cx);
        let subscriptions = form
            .lasting_inputs()
            .into_iter()
            .map(|input| cx.subscribe_in(input, window, Self::on_input_event))
            .collect();
        let username_events = cx.subscribe_in(&form.username, window, Self::on_input_event);
        Self {
            backend,
            step: SetupStep::Email,
            editing: None,
            chose_host: false,
            highlighted: 0,
            root_focus: cx.focus_handle(),
            scroll: ScrollHandle::new(),
            form,
            gutter,
            shows_servers: false,
            problem: None,
            verification: None,
            search: None,
            needs_proton_bridge: false,
            has_found_servers: false,
            outside_calendar: None,
            google: GoogleSignIn::for_new_account(),
            microsoft: None,
            username_events,
            _subscriptions: subscriptions,
        }
    }

    pub fn step(&self) -> SetupStep {
        self.step
    }

    pub fn editing(&self) -> Option<&Account> {
        self.editing.as_ref()
    }

    /// Whether the servers, or Google or Microsoft in the browser, are being asked.
    pub fn is_verifying(&self) -> bool {
        self.verification.is_some()
    }

    /// Whether DNS is being asked who hosts the domain on the first step.
    pub fn is_searching(&self) -> bool {
        self.search.is_some()
    }

    pub fn problem(&self) -> Option<&SharedString> {
        self.problem.as_ref().map(|problem| &problem.message)
    }

    pub fn request(&self, cx: &App) -> Option<ImapCalDavAccountRequest> {
        match self.step {
            SetupStep::SignIn(provider) => Some(self.form.request(provider, cx)),
            SetupStep::Email | SetupStep::ChooseHost => None,
        }
    }

    pub fn input(&self, field: AccountField) -> &Entity<TextInput> {
        self.form.input(field)
    }

    pub(crate) fn email(&self, cx: &App) -> String {
        self.form.email(cx)
    }

    /// The heading for the window's toolbar. The first step has none.
    pub fn title(&self, cx: &App) -> Option<SharedString> {
        if self.editing.is_some() {
            if let Some(MicrosoftGoal::Connect(service)) = self.microsoft_browser_goal() {
                return Some(format!("Connect {}", service.product()).into());
            }
            return Some(match self.google.goal {
                GoogleGoal::Connect(service) if self.signs_in_with_browser() => match service {
                    GoogleService::Mail => "Connect Gmail".into(),
                    GoogleService::Calendar => "Connect Google Calendar".into(),
                },
                GoogleGoal::Switch => "Switch to Google OAuth".into(),
                _ => "Edit Account".into(),
            });
        }
        let configured_domain = || {
            let domain = email_domain(&self.form.email(cx)).unwrap_or_default();
            SharedString::from(format!("Set Up {domain}"))
        };
        match self.step {
            SetupStep::Email => None,
            SetupStep::ChooseHost => Some(match self.address_domain(cx) {
                AddressDomain::CustomerOwned => configured_domain(),
                AddressDomain::ProviderOwned => "Choose a Provider".into(),
            }),
            SetupStep::SignIn(MailProvider::Manual) if self.has_found_servers => {
                Some(configured_domain())
            }
            SetupStep::SignIn(provider) => Some(self.provider_label(provider, cx).into()),
        }
    }

    fn provider_label(&self, provider: MailProvider, cx: &App) -> &'static str {
        match provider {
            MailProvider::Outlook if needs_oauth(&self.form.email(cx)) => "Outlook",
            _ => provider.label(self.address_domain(cx)),
        }
    }

    fn address_domain(&self, cx: &App) -> AddressDomain {
        let email = self.form.email(cx);
        if needs_oauth(&email) || MailProvider::detect(&email).is_some() {
            AddressDomain::ProviderOwned
        } else {
            AddressDomain::CustomerOwned
        }
    }

    /// Whether the form leaves the sign-in to a page in the browser.
    fn opens_browser(&self) -> bool {
        self.signs_in_with_browser() || self.microsoft_browser_goal().is_some()
    }

    /// The services to choose from, then manual entry.
    pub fn host_choices(&self, cx: &App) -> Vec<MailProvider> {
        let detected = MailProvider::detect(&self.form.email(cx))
            .filter(|provider| !MailProvider::DOMAIN_HOSTS.contains(provider));
        detected
            .into_iter()
            .chain(MailProvider::DOMAIN_HOSTS)
            .chain([MailProvider::Manual])
            .collect()
    }

    fn confirm_email(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.is_searching() {
            return;
        }
        let email = self.form.email(cx);
        let Some(domain) = email_domain(&email) else {
            self.report_invalid(
                AccountField::Email,
                "Enter a valid email address",
                window,
                cx,
            );
            return;
        };
        if let Err(err) = reject_duplicate_account(&self.backend.accounts(), &email) {
            self.report_invalid(AccountField::Email, err.message().to_string(), window, cx);
            return;
        }
        if self.lacks_microsoft_client(cx) {
            // The notice below the field says why, and what else can be done.
            cx.notify();
            return;
        }
        if needs_oauth(&email) {
            self.choose_host(MailProvider::Outlook, window, cx);
            return;
        }
        match MailProvider::detect(&email) {
            Some(provider) => self.choose_host(provider, window, cx),
            None => self.search_domain(domain, window, cx),
        }
    }

    fn search_domain(&mut self, domain: String, window: &mut Window, cx: &mut Context<Self>) {
        let answer = self.backend.autodiscover_domain(domain.clone());
        let task = cx.spawn_in(window, async move |this, cx| {
            let found = answer.await;
            this.update_in(cx, |this, window, cx| {
                this.finish_search(found, window, cx);
            })
            .ok();
        });
        self.problem = None;
        self.needs_proton_bridge = false;
        self.search = Some(DomainSearch {
            domain,
            _task: task,
        });
        cx.notify();
    }

    fn finish_search(
        &mut self,
        found: Result<Option<DetectedProvider>, BackendError>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.search = None;
        let found = found.unwrap_or_else(|err| {
            tracing::info!(error = %err, "DNS did not say who hosts the domain");
            None
        });
        match found.map(DomainHost::from) {
            Some(DomainHost::Provider(provider)) => self.choose_host(provider, window, cx),
            Some(DomainHost::Servers(mut servers)) => {
                let outside_calendar = match is_expected_calendar(&self.form.email(cx), &servers) {
                    true => None,
                    false => servers.caldav_url.take(),
                };
                self.open_sign_in(MailProvider::Manual, servers, window, cx);
                self.outside_calendar = outside_calendar;
                self.has_found_servers = true;
                self.shows_servers = false;
                self.focus_field(AccountField::Password, window, cx);
            }
            Some(DomainHost::ProtonBridge) => {
                self.needs_proton_bridge = true;
                cx.notify();
            }
            None => self.show_hosts(window, cx),
        }
    }

    /// Dropping the task drops the lookup.
    fn cancel_search(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.search = None;
        self.focus_field(AccountField::Email, window, cx);
        cx.notify();
    }

    /// Whether the address on the first step takes only Microsoft sign-in, which this build has no
    /// client for.
    fn lacks_microsoft_client(&self, cx: &App) -> bool {
        self.step == SetupStep::Email
            && needs_oauth(&self.form.email(cx))
            && !self.backend.microsoft_sign_in_configured()
    }

    fn show_hosts(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.verification = None;
        self.problem = None;
        self.step = SetupStep::ChooseHost;
        self.chose_host = true;
        self.highlighted = 0;
        self.scroll = ScrollHandle::new();
        self.root_focus.focus(window, cx);
        cx.notify();
    }

    pub fn choose_host(
        &mut self,
        provider: MailProvider,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let servers = provider.servers(&self.form.email(cx), self.address_domain(cx));
        self.open_sign_in(provider, servers, window, cx);
    }

    fn enter_bridge_servers(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.open_sign_in(MailProvider::Manual, proton_bridge_servers(), window, cx);
    }

    fn open_sign_in(
        &mut self,
        provider: MailProvider,
        servers: AccountServers,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let domain = self.address_domain(cx);
        self.replace_username_input(provider.needs_username(domain), window, cx);
        self.form.fill_servers(servers, window, cx);
        self.step = SetupStep::SignIn(provider);
        self.shows_servers = provider == MailProvider::Manual;
        self.has_found_servers = false;
        self.outside_calendar = None;
        self.google = GoogleSignIn::for_new_account();
        self.microsoft = MicrosoftSignIn::for_new_account(self.backend.as_ref());
        self.problem = None;
        self.scroll = ScrollHandle::new();
        self.focus_handle(cx).focus(window, cx);
        cx.notify();
    }

    /// A text field keeps its first placeholder, and only iCloud needs a different one.
    fn replace_username_input(
        &mut self,
        asks_for_icloud: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let placeholder = if asks_for_icloud {
            "you@icloud.com"
        } else {
            USERNAME_PLACEHOLDER
        };
        self.form.username = cx.new(|cx| TextInput::new(placeholder, window, cx));
        self.username_events = cx.subscribe_in(&self.form.username, window, Self::on_input_event);
    }

    fn show_email(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.step = SetupStep::Email;
        self.chose_host = false;
        self.needs_proton_bridge = false;
        self.problem = None;
        self.form
            .app_password
            .update(cx, |input, cx| input.clear(window, cx));
        self.form.email.focus_handle(cx).focus(window, cx);
        cx.notify();
    }

    pub fn go_back(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.is_verifying() {
            self.cancel_verification(window, cx);
            return;
        }
        if self.is_searching() {
            self.cancel_search(window, cx);
            return;
        }
        if self.left_browser_sign_in() {
            self.choose_google_method(GoogleMethod::Browser, window, cx);
            return;
        }
        if self.left_microsoft_sign_in() {
            self.choose_microsoft_method(MicrosoftMethod::Browser, window, cx);
            return;
        }
        match self.step {
            SetupStep::Email => cx.emit(AccountSetupEvent::Cancelled),
            SetupStep::SignIn(_) if self.editing.is_some() => cx.emit(AccountSetupEvent::Cancelled),
            SetupStep::SignIn(_) if self.chose_host => self.show_hosts(window, cx),
            SetupStep::SignIn(_) | SetupStep::ChooseHost => self.show_email(window, cx),
        }
    }

    fn enters_servers_first(&self) -> bool {
        self.step == SetupStep::SignIn(MailProvider::Manual)
            && self.editing.is_none()
            && !self.has_found_servers
    }

    fn asks_for_username(&self, cx: &App) -> bool {
        matches!(self.step, SetupStep::SignIn(provider)
            if self.editing.is_none() && provider.needs_username(self.address_domain(cx)))
    }

    /// Every field on screen, in the order `Tab` moves through them.
    fn visible_fields(&self, cx: &App) -> Vec<AccountField> {
        if self.signs_in_with_browser() {
            return self.browser_fields();
        }
        match self.microsoft_browser_goal() {
            Some(MicrosoftGoal::Reconnect) => {
                return vec![AccountField::DisplayName, AccountField::SendAsName];
            }
            Some(MicrosoftGoal::NewAccount | MicrosoftGoal::Connect(_)) => return Vec::new(),
            None => {}
        }
        let asks_for_username = self.asks_for_username(cx);
        let credentials = asks_for_username
            .then_some(AccountField::Username)
            .into_iter()
            .chain([
                AccountField::Password,
                AccountField::DisplayName,
                AccountField::SendAsName,
            ]);
        let servers = AccountField::SERVERS.into_iter().filter(|field| {
            self.shows_servers
                && !(asks_for_username && *field == AccountField::Username)
                && !(self.google.connected.calendar && *field == AccountField::CalDavUrl)
        });
        match self.step {
            SetupStep::Email => vec![AccountField::Email],
            SetupStep::ChooseHost => Vec::new(),
            SetupStep::SignIn(_) if self.enters_servers_first() => {
                servers.chain(credentials).collect()
            }
            SetupStep::SignIn(_) => credentials.chain(servers).collect(),
        }
    }

    fn move_focus(
        &self,
        from: &Entity<TextInput>,
        step: isize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let fields = self.visible_fields(cx);
        let Some(position) = fields
            .iter()
            .position(|field| self.form.input(*field) == from)
        else {
            return;
        };
        let next = (position as isize + step).rem_euclid(fields.len() as isize) as usize;
        self.focus_field(fields[next], window, cx);
    }

    fn focus_field(&self, field: AccountField, window: &mut Window, cx: &mut Context<Self>) {
        let is_server_field = AccountField::GOOGLE_CLIENT.contains(&field)
            || AccountField::SERVERS.contains(&field)
                && !(field == AccountField::Username && self.asks_for_username(cx));
        let section = match (is_server_field, self.enters_servers_first()) {
            (true, false) | (false, true) => 2,
            (true, true) | (false, false) => 1,
        };
        self.scroll.scroll_to_item(section);
        self.form.input(field).focus_handle(cx).focus(window, cx);
    }

    fn on_input_event(
        &mut self,
        input: &Entity<TextInput>,
        event: &TextInputEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            TextInputEvent::Changed(_) => {
                self.problem = None;
                self.search = None;
                self.needs_proton_bridge = false;
                cx.notify();
            }
            TextInputEvent::Submitted(_) => self.submit(window, cx),
            TextInputEvent::TabPressed => self.move_focus(input, 1, window, cx),
            TextInputEvent::BackTabPressed => self.move_focus(input, -1, window, cx),
            TextInputEvent::Cancelled => self.go_back(window, cx),
            TextInputEvent::BackspaceOnEmpty => {}
        }
    }

    pub fn submit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        match self.microsoft_browser_goal() {
            Some(MicrosoftGoal::NewAccount | MicrosoftGoal::Connect(_)) => {
                return self.sign_in_with_microsoft(window, cx);
            }
            Some(MicrosoftGoal::Reconnect) => return self.save_names(window, cx),
            None => {}
        }
        match self.step {
            SetupStep::Email if self.needs_proton_bridge => self.enter_bridge_servers(window, cx),
            SetupStep::Email => self.confirm_email(window, cx),
            SetupStep::ChooseHost => {
                if let Some(provider) = self.host_choices(cx).get(self.highlighted) {
                    self.choose_host(*provider, window, cx);
                }
            }
            SetupStep::SignIn(_) if self.signs_in_with_browser() => match self.google.goal {
                GoogleGoal::NewAccount | GoogleGoal::Connect(_) | GoogleGoal::Switch => {
                    self.sign_in_with_google(window, cx)
                }
                GoogleGoal::Reconnect => self.save_names(window, cx),
            },
            SetupStep::SignIn(provider) => {
                let request = self.form.request(provider, cx);
                self.verify(request, window, cx);
            }
        }
    }

    fn verify(
        &mut self,
        request: ImapCalDavAccountRequest,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.is_verifying() {
            return;
        }
        let invalid = if self.asks_for_username(cx) && request.username.is_none() {
            Err(InvalidAccountField {
                field: AccountField::Username,
                message: "Enter your iCloud Mail address",
            })
        } else if self.editing.is_some() && self.google.goal != GoogleGoal::Reconnect {
            validate_account_servers(&request)
        } else {
            validate_imap_caldav_request(&request)
        };
        if let Err(invalid) = invalid {
            self.report_invalid(invalid.field, invalid.message, window, cx);
            return;
        }

        let existing = self.editing.as_ref().map(|account| account.id);
        let status = if request.caldav_url.is_some() && !self.google.connected.calendar {
            "Checking mail and calendar…"
        } else {
            "Checking mail…"
        };
        let probe = self
            .backend
            .verify_account_connection(request.clone(), existing);
        let task = cx.spawn_in(window, async move |this, cx| {
            let outcome = probe.await;
            this.update_in(cx, |this, window, cx| {
                this.finish_verification(request, outcome, window, cx)
            })
            .ok();
        });
        self.wait_for(status, task, window, cx);
    }

    /// Holds the form while `task` asks the servers, Google or Microsoft.
    pub(crate) fn wait_for(
        &mut self,
        status: &'static str,
        task: Task<()>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.problem = None;
        self.verification = Some(Verification {
            status,
            _task: task,
        });
        self.root_focus.focus(window, cx);
        cx.notify();
    }

    pub(crate) fn stop_waiting(&mut self) {
        self.verification = None;
    }

    /// Dropping the task drops the check, which closes its connection.
    pub fn cancel_verification(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.stop_waiting();
        if self.opens_browser() {
            self.focus_handle(cx).focus(window, cx);
        } else {
            self.focus_field(AccountField::Password, window, cx);
        }
        cx.notify();
    }

    fn finish_verification(
        &mut self,
        request: ImapCalDavAccountRequest,
        outcome: Result<ConnectionProbeReport, AccountVerificationError>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.stop_waiting();
        match outcome {
            Ok(report) => {
                tracing::info!(
                    mailboxes = report.mailbox_count,
                    calendars = report.calendar_count,
                    "account connection verified"
                );
                self.save(request, window, cx);
            }
            Err(AccountVerificationError::Connection(err)) => {
                self.report_connection_error(request, err, window, cx)
            }
            Err(AccountVerificationError::Backend(err)) => {
                self.report_backend_error(err, window, cx)
            }
        }
        cx.notify();
    }

    fn save(
        &mut self,
        request: ImapCalDavAccountRequest,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let saved = match &self.editing {
            Some(account) => self
                .backend
                .update_imap_caldav_account(account.id, request)
                .map(AccountSetupEvent::AccountUpdated),
            None => self
                .backend
                .add_imap_caldav_account(request)
                .map(AccountSetupEvent::AccountAdded),
        };
        match saved {
            Ok(event) => {
                self.form
                    .app_password
                    .update(cx, |input, cx| input.clear(window, cx));
                cx.emit(event);
            }
            Err(err) => self.report_backend_error(err, window, cx),
        }
    }

    /// Saves the names of an account that signs in with a browser. It has no servers and no
    /// password to save.
    fn save_names(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(account_id) = self.editing.as_ref().map(|account| account.id) else {
            return;
        };
        let text = |field| self.input(field).read(cx).text().trim().to_string();
        let saved = self.backend.update_account_identity(
            account_id,
            text(AccountField::DisplayName),
            Some(text(AccountField::SendAsName)),
        );
        match saved {
            Ok(account) => cx.emit(AccountSetupEvent::AccountUpdated(account)),
            Err(err) => self.report_problem(None, err, window, cx),
        }
        cx.notify();
    }

    pub(crate) fn report_problem(
        &mut self,
        title: Option<&'static str>,
        err: BackendError,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.problem = Some(SetupProblem {
            title,
            message: err.message().to_string().into(),
            mail_only_request: None,
        });
        self.focus_handle(cx).focus(window, cx);
    }

    pub fn connect_mail_only(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let request = self
            .problem
            .take()
            .and_then(|problem| problem.mail_only_request);
        if let Some(request) = request {
            self.save(request, window, cx);
        }
        cx.notify();
    }

    pub(crate) fn report_invalid(
        &mut self,
        field: AccountField,
        message: impl Into<SharedString>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.problem = Some(SetupProblem {
            title: None,
            message: message.into(),
            mail_only_request: None,
        });
        self.shows_servers |= AccountField::SERVERS.contains(&field);
        self.google.shows_client |= AccountField::GOOGLE_CLIENT.contains(&field);
        self.focus_field(field, window, cx);
        cx.notify();
    }

    fn report_backend_error(
        &mut self,
        err: BackendError,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let message = err.message().to_string();
        self.report_invalid(AccountField::Password, message, window, cx);
    }

    fn report_connection_error(
        &mut self,
        request: ImapCalDavAccountRequest,
        err: ConnectionProbeError,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let is_sign_in_rejected = err.is_sign_in_rejected();
        let (title, field) = match (err.service, is_sign_in_rejected) {
            (ProbeService::CalDav, _) => ("Couldn't connect calendars", AccountField::CalDavUrl),
            (_, true) => ("Sign-in failed", AccountField::Password),
            (ProbeService::Imap, false) => ("Couldn't connect", AccountField::ImapHost),
            (ProbeService::Smtp, false) => ("Couldn't connect", AccountField::SmtpHost),
        };
        let mail_only_request =
            (err.service == ProbeService::CalDav).then_some(ImapCalDavAccountRequest {
                caldav_url: None,
                ..request
            });
        self.report_invalid(field, err.to_string(), window, cx);
        if let Some(problem) = &mut self.problem {
            problem.title = Some(title);
            problem.mail_only_request = mail_only_request;
        }
        if field == AccountField::Password {
            cx.defer_in(window, |_, window, cx| {
                window.dispatch_action(Box::new(InputSelectAll), cx)
            });
        }
    }

    fn move_highlight(&mut self, step: isize, cx: &mut Context<Self>) {
        if self.step != SetupStep::ChooseHost {
            return;
        }
        let count = self.host_choices(cx).len();
        self.highlighted = (self.highlighted as isize + step).rem_euclid(count as isize) as usize;
        // The manual row sits after a heading of its own.
        let headings = if self.highlighted + 1 == count { 2 } else { 1 };
        self.scroll.scroll_to_item(self.highlighted + headings);
        cx.notify();
    }

    fn render_email_hint(&self, cx: &mut Context<Self>) -> AnyElement {
        let colors = cx.noon().colors;
        if let Some(problem) = &self.problem {
            return HelpText::new(problem.message.clone())
                .danger(true)
                .into_any_element();
        }
        if let Some(search) = &self.search {
            return div()
                .debug_selector(|| "domain-search".to_string())
                .flex()
                .items_center()
                .gap(px(6.0))
                .text_size(px(TypeScale::XS))
                .text_color(colors.text_3)
                .child(Spinner::new().size(12.0))
                .child(
                    div()
                        .min_w_0()
                        .truncate()
                        .child(format!("Finding servers for {}…", search.domain)),
                )
                .into_any_element();
        }
        let email = self.form.email(cx);
        if self.lacks_microsoft_client(cx) {
            return self.render_oauth_notice();
        }
        if self.needs_proton_bridge {
            return self.render_proton_notice();
        }
        let recognized = if needs_oauth(&email) {
            Some((MailProvider::Outlook, MICROSOFT_SERVICES.to_string()))
        } else {
            MailProvider::detect(&email).map(|provider| (provider, provider.detection_hint()))
        };
        match recognized {
            Some((provider, hint)) => div()
                .flex()
                .items_center()
                .gap(px(6.0))
                .text_size(px(TypeScale::XS))
                .text_color(colors.ok.text)
                .child(
                    Icon::new(IconName::CheckCircle)
                        .size(13.0)
                        .color(colors.ok.text),
                )
                .child(hint)
                .fade_in(
                    SharedString::from(format!("detected-{provider:?}")),
                    MotionDuration::SETTLE,
                )
                .into_any_element(),
            None if email.trim().is_empty() => div().into_any_element(),
            None => div()
                .debug_selector(|| EMAIL_HELP.to_string())
                .child(HelpText::new(EMAIL_HELP))
                .into_any_element(),
        }
    }

    fn render_oauth_notice(&self) -> AnyElement {
        div()
            .debug_selector(|| "oauth-only-notice".to_string())
            .child(
                Alert::new(AlertTone::Warn)
                    .title("This version of Pigeon can't sign in to Microsoft")
                    .description(
                        "Outlook.com, Hotmail, Live, and MSN need Sign in with Microsoft. Install \
                         the latest version to use it.",
                    ),
            )
            .fade_in("oauth-only-notice", MotionDuration::SETTLE)
            .into_any_element()
    }

    fn render_proton_notice(&self) -> AnyElement {
        div()
            .debug_selector(|| "proton-bridge-notice".to_string())
            .child(
                Alert::new(AlertTone::Info)
                    .title("Proton Mail needs Proton Mail Bridge")
                    .description(concat!(
                        "Bridge runs on this ",
                        host!(computer),
                        " (127.0.0.1). Open it and set its IMAP connection mode to SSL. Then \
                             enter the servers and password that it shows."
                    )),
            )
            .fade_in("proton-bridge-notice", MotionDuration::SETTLE)
            .into_any_element()
    }

    /// The one way on from the first step.
    fn render_email_action(&self, cx: &mut Context<Self>) -> AnyElement {
        let (selector, button) = if self.is_searching() {
            let cancel = Button::outline("cancel-search", "Cancel")
                .kbd("esc")
                .on_click(
                    cx.listener(|this, _: &ClickEvent, window, cx| this.cancel_search(window, cx)),
                );
            ("cancel-search", cancel)
        } else if self.lacks_microsoft_client(cx) {
            let manual = Button::outline("oauth-manual-settings", "Enter Servers Manually")
                .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                    this.choose_host(MailProvider::Manual, window, cx)
                }));
            ("oauth-manual-settings", manual)
        } else if self.needs_proton_bridge {
            let bridge = Button::primary("enter-bridge-servers", "Enter Bridge Servers")
                .kbd("↵")
                .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                    this.enter_bridge_servers(window, cx)
                }));
            ("enter-bridge-servers", bridge)
        } else {
            let go_on = Button::primary("continue-with-email", "Continue")
                .kbd("↵")
                .on_click(cx.listener(|this, _: &ClickEvent, window, cx| this.submit(window, cx)));
            ("continue-with-email", go_on)
        };
        div()
            .debug_selector(move || selector.to_string())
            .child(button.block(true))
            .into_any_element()
    }

    fn render_email_step(&self, cx: &mut Context<Self>) -> AnyElement {
        let next_step = self.render_email_action(cx);
        div()
            .flex()
            .flex_col()
            .gap(px(20.0))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(8.0))
                    .child(
                        Field::new()
                            .label(Label::new("Email"))
                            .control(self.form.email.clone()),
                    )
                    .child(div().min_h(px(18.0)).child(self.render_email_hint(cx))),
            )
            .child(next_step)
            .rise_in("setup-email", SETTLE_RISE_PX, MotionDuration::SETTLE)
            .into_any_element()
    }

    fn render_host_row(
        &self,
        index: usize,
        provider: MailProvider,
        is_first: bool,
        is_last: bool,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let colors = cx.noon().colors;
        let highlighted = self.root_focus.is_focused(window) && index == self.highlighted;
        let (name, services) = match provider {
            MailProvider::Manual => ("Enter servers manually", provider.services()),
            MailProvider::Outlook if self.backend.microsoft_sign_in_configured() => {
                ("Outlook or Microsoft 365", MICROSOFT_SERVICES)
            }
            _ => (self.provider_label(provider, cx), provider.services()),
        };
        div()
            .id(("mail-host", index))
            .debug_selector(move || format!("mail-host-{provider:?}"))
            .flex_shrink_0()
            .h(px(ROW_HEIGHT))
            .px(px(16.0))
            .flex()
            .items_center()
            .gap(px(12.0))
            .border_x_1()
            .border_b_1()
            .border_color(colors.border)
            .when(is_first, |el| el.border_t_1().rounded_t(px(ROW_CORNER)))
            .when(is_last, |el| el.rounded_b(px(ROW_CORNER)))
            .when(highlighted, |el| el.bg(colors.surface_2))
            .cursor_pointer()
            .on_mouse_move(cx.listener(move |this, _, _, cx| {
                if this.highlighted != index {
                    this.highlighted = index;
                    cx.notify();
                }
            }))
            .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
                this.choose_host(provider, window, cx)
            }))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .child(
                        div()
                            .truncate()
                            .text_size(px(TypeScale::SM))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(colors.text_1)
                            .child(name),
                    )
                    .child(
                        div()
                            .truncate()
                            .text_size(px(TypeScale::XS))
                            .text_color(colors.text_3)
                            .child(services),
                    ),
            )
            .child(
                Icon::new(IconName::ChevronRight)
                    .size(14.0)
                    .color(if highlighted {
                        colors.text_1
                    } else {
                        colors.text_4
                    }),
            )
            .into_any_element()
    }

    fn render_host_step(&self, window: &Window, cx: &mut Context<Self>) -> AnyElement {
        let colors = cx.noon().colors;
        let heading = |text: &'static str| {
            div()
                .flex_shrink_0()
                .pb(px(8.0))
                .text_size(px(TypeScale::XS))
                .font_weight(FontWeight::MEDIUM)
                .text_color(colors.text_3)
                .child(text)
        };
        let choices = self.host_choices(cx);
        let manual_index = choices.len() - 1;
        let presets: Vec<AnyElement> = choices[..manual_index]
            .iter()
            .enumerate()
            .map(|(index, provider)| {
                let is_last = index + 1 == manual_index;
                self.render_host_row(index, *provider, index == 0, is_last, window, cx)
            })
            .collect();
        let manual =
            self.render_host_row(manual_index, MailProvider::Manual, true, true, window, cx);
        div()
            .id("mail-hosts")
            .size_full()
            .flex()
            .flex_col()
            .overflow_y_scroll()
            .track_scroll(&self.scroll)
            .px(px(self.gutter))
            .py(px(20.0))
            .child(heading("Mail services"))
            .children(presets)
            .child(heading("Other").pt(px(16.0)))
            .child(manual)
            .fade_in("setup-hosts", MotionDuration::SETTLE)
            .into_any_element()
    }

    fn render_account_header(&self, provider: MailProvider, cx: &mut Context<Self>) -> AnyElement {
        let colors = cx.noon().colors;
        let identity = div()
            .flex()
            .items_center()
            .gap(px(8.0))
            .child(
                div()
                    .min_w_0()
                    .truncate()
                    .text_size(px(TypeScale::BASE))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(colors.text_1)
                    .child(self.form.email(cx)),
            )
            .when(provider != MailProvider::Manual, |el| {
                let badge =
                    Badge::new(self.provider_label(provider, cx)).tone(BadgeTone::Secondary);
                el.child(match provider {
                    MailProvider::Gmail => badge.icon(IconName::Google),
                    _ => badge,
                })
            })
            .child(div().flex_1())
            .when(self.editing.is_none(), |el| {
                let change = Button::ghost("change-provider", "Change Provider…")
                    .size(ButtonSize::Xs)
                    .on_click(
                        cx.listener(|this, _: &ClickEvent, window, cx| this.show_hosts(window, cx)),
                    );
                el.child(
                    div()
                        .debug_selector(|| "change-provider".to_string())
                        .flex_shrink_0()
                        .child(change),
                )
            });
        let method = if self.microsoft_browser_goal() == Some(MicrosoftGoal::Reconnect) {
            Some("Signs in with Microsoft")
        } else if self.signs_in_with_browser() && self.google.goal == GoogleGoal::Reconnect {
            Some("Signs in with Google")
        } else {
            None
        };
        div()
            .flex()
            .flex_col()
            .gap(px(4.0))
            .child(identity)
            .children(method.map(|method| {
                div()
                    .debug_selector(move || method.to_string())
                    .child(HelpText::new(method))
            }))
            .when(self.has_found_servers, |el| {
                let summary = self.describe_found_servers(cx);
                let selector = summary.clone();
                el.child(
                    div().debug_selector(|| "found-servers".to_string()).child(
                        div()
                            .debug_selector(move || selector)
                            .child(HelpText::new(summary)),
                    ),
                )
            })
            .children(self.render_outside_calendar(cx))
            .into_any_element()
    }

    /// Every host that gets the password.
    fn describe_found_servers(&self, cx: &App) -> String {
        let text = |field| self.form.input(field).read(cx).text().trim().to_string();
        let calendar = text(AccountField::CalDavUrl);
        let calendar = url::Url::parse(&calendar)
            .ok()
            .and_then(|url| url.host_str().map(str::to_string));
        let mut hosts = vec![text(AccountField::ImapHost), text(AccountField::SmtpHost)];
        hosts.extend(calendar);
        hosts.dedup();
        match hosts.as_slice() {
            [first, second, third] => format!("Connects to {first}, {second}, and {third}."),
            hosts => format!("Connects to {}.", hosts.join(" and ")),
        }
    }

    fn render_outside_calendar(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let address = self.outside_calendar.clone()?;
        let domain = email_domain(&self.form.email(cx))?;
        let is_on = self.form.caldav_url.read(cx).text() == address;
        let selector = format!("outside-calendar {address}");
        let switch = Switch::new("use-outside-calendar")
            .checked(is_on)
            .tab_stop(true)
            .on_click(cx.listener({
                let address = address.clone();
                move |this, _: &ClickEvent, window, cx| {
                    let chosen = if is_on { "" } else { address.as_str() };
                    this.form
                        .caldav_url
                        .update(cx, |input, cx| input.set_text(chosen, window, cx));
                    cx.notify();
                }
            }));
        let alert = Alert::new(AlertTone::Warn)
            .title(format!("Calendar server outside {domain}"))
            .description(format!(
                "DNS lists {address} for your calendars. Turn this on to send your password there."
            ))
            .action(
                div()
                    .debug_selector(|| "use-outside-calendar".to_string())
                    .child(switch),
            );
        let alert = div()
            .debug_selector(move || selector)
            .pt(px(8.0))
            .child(alert);
        Some(alert.into_any_element())
    }

    fn render_password_note(&self, provider: MailProvider, cx: &App) -> impl IntoElement + use<> {
        let colors = cx.noon().colors;
        div()
            .flex()
            .flex_col()
            .items_start()
            .gap(px(4.0))
            .text_size(px(TypeScale::XS))
            .line_height(px(17.0))
            .text_color(if provider == MailProvider::Outlook {
                colors.warn.text
            } else {
                colors.text_3
            })
            .child(provider.password_note())
            .when_some(provider.password_page(), |el, page| {
                el.child(
                    div()
                        .id("app-password-page")
                        .flex()
                        .items_center()
                        .gap(px(4.0))
                        .text_color(colors.text_1)
                        .font_weight(FontWeight::MEDIUM)
                        .cursor_pointer()
                        .on_click(move |_, _, cx| open_external_web_url(page, cx))
                        .child("Create an app password")
                        .child(
                            Icon::new(IconName::ArrowUpRight)
                                .size(12.0)
                                .color(colors.text_1),
                        ),
                )
            })
    }

    fn render_credentials(&self, provider: MailProvider, cx: &mut Context<Self>) -> gpui::Div {
        let keeps_password = self
            .editing
            .as_ref()
            .filter(|_| self.google.goal != GoogleGoal::Reconnect);
        let password_label = match (keeps_password, provider.has_app_passwords()) {
            (Some(_), true) => "New app password",
            (Some(_), false) => "New password",
            (None, true) => "App password",
            (None, false) => "Password",
        };
        div()
            .flex()
            .flex_col()
            .gap(px(14.0))
            .children(self.render_google_switch(cx))
            .when(self.asks_for_username(cx), |el| {
                el.child(
                    Field::new()
                        .label(Label::new("iCloud Mail address"))
                        .control(self.form.username.clone())
                        .help(HelpText::new(
                            "Apple signs you in with your @icloud.com address.",
                        )),
                )
            })
            .child(
                Field::new().label(Label::new(password_label)).control(
                    div()
                        .debug_selector(|| "account-password".to_string())
                        .flex()
                        .flex_col()
                        .gap(px(8.0))
                        .child(self.form.app_password.clone())
                        .child(self.render_password_note(provider, cx)),
                ),
            )
            .children(self.render_browser_sign_in_link(cx))
            .children(self.render_microsoft_sign_in_link(cx))
            .children(self.render_name_fields())
    }

    /// What the account is called in Pigeon, and what recipients call its owner.
    pub(crate) fn render_name_fields(&self) -> [Field; 2] {
        [
            Field::new()
                .label(Label::new("Account name (optional)"))
                .control(self.form.display_name.clone()),
            Field::new()
                .label(Label::new("Sender name (optional)"))
                .control(self.form.send_as_name.clone()),
        ]
    }

    fn render_servers(&self, cx: &App) -> gpui::Div {
        let field = |label: &'static str, input: &Entity<TextInput>| {
            Field::new().label(Label::new(label)).control(input.clone())
        };
        let host_and_port =
            |label: &'static str, host: &Entity<TextInput>, port: &Entity<TextInput>| {
                div()
                    .flex()
                    .gap(px(12.0))
                    .child(div().flex_1().min_w_0().child(field(label, host)))
                    .child(div().w(px(80.0)).child(field("Port", port)))
            };
        div()
            .flex()
            .flex_col()
            .gap(px(12.0))
            .child(host_and_port(
                "IMAP server",
                &self.form.imap_host,
                &self.form.imap_port,
            ))
            .child(host_and_port(
                "SMTP server",
                &self.form.smtp_host,
                &self.form.smtp_port,
            ))
            .when(!self.google.connected.calendar, |el| {
                el.child(field("CalDAV address (optional)", &self.form.caldav_url))
            })
            .when(!self.asks_for_username(cx), |el| {
                el.child(field("Username (optional)", &self.form.username))
            })
    }

    fn render_servers_section(&self, cx: &mut Context<Self>) -> gpui::Div {
        let colors = cx.noon().colors;
        let section = div().flex().flex_col().gap(px(14.0));
        if self.enters_servers_first() {
            return section.child(self.render_servers(cx));
        }
        let toggle = div()
            .id("toggle-servers")
            .debug_selector(|| "toggle-servers".to_string())
            .flex()
            .items_center()
            .gap(px(6.0))
            .h(px(24.0))
            .text_size(px(TypeScale::XS))
            .text_color(colors.text_3)
            .cursor_pointer()
            .hover(|style| style.text_color(colors.text_1))
            .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                this.shows_servers = !this.shows_servers;
                cx.notify();
            }))
            .child(div().size(px(14.0)).spring_to(
                "servers-chevron",
                if self.shows_servers { 90.0 } else { 0.0 },
                move |el, degrees| {
                    el.child(
                        Icon::new(IconName::ChevronRight)
                            .size(14.0)
                            .color(colors.text_3)
                            .rotate(degrees),
                    )
                },
            ))
            .child("Advanced server settings");
        section.child(toggle).when(self.shows_servers, |el| {
            el.child(self.render_servers(cx).rise_in(
                "server-settings",
                SETTLE_RISE_PX,
                MotionDuration::SETTLE,
            ))
        })
    }

    fn render_footer(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let colors = cx.noon().colors;
        let submit_label = match self.editing {
            Some(_) => "Save Changes",
            None => "Connect Account",
        };
        // Sign-in in the browser starts from its own button.
        let has_submit = match self.microsoft_browser_goal() {
            Some(goal) => goal == MicrosoftGoal::Reconnect,
            None => !self.signs_in_with_browser() || self.google.goal == GoogleGoal::Reconnect,
        };
        let secret = if self.opens_browser() {
            concat!("Your sign-in is saved in the ", host!(vault_in_full), ".")
        } else {
            concat!("Your password is saved in the ", host!(vault_in_full), ".")
        };
        let can_skip_calendars = self
            .problem
            .as_ref()
            .is_some_and(|problem| problem.mail_only_request.is_some());
        let actions = match &self.verification {
            Some(verification) => div()
                .flex()
                .items_center()
                .gap(px(10.0))
                .child(Spinner::new().size(14.0))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .text_size(px(TypeScale::SM))
                        .text_color(colors.text_2)
                        .child(verification.status),
                )
                .child(
                    div()
                        .debug_selector(|| "cancel-verification".to_string())
                        .child(
                            Button::outline("cancel-verification", "Cancel")
                                .size(ButtonSize::Sm)
                                .kbd("esc")
                                .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                                    this.cancel_verification(window, cx)
                                })),
                        ),
                ),
            None => div()
                .flex()
                .items_center()
                .gap(px(10.0))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .when(!can_skip_calendars, |el| el.child(HelpText::new(secret))),
                )
                .when(can_skip_calendars, |el| {
                    el.child(
                        Button::outline("connect-mail-only", "Connect Mail Only")
                            .size(ButtonSize::Sm)
                            .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                                this.connect_mail_only(window, cx)
                            })),
                    )
                })
                .when(has_submit, |el| {
                    el.child(
                        Button::primary("connect-account", submit_label)
                            .size(ButtonSize::Sm)
                            .kbd("↵")
                            .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                                this.submit(window, cx)
                            })),
                    )
                }),
        };
        div()
            .flex_shrink_0()
            .px(px(self.gutter))
            .py(px(16.0))
            .flex()
            .flex_col()
            .gap(px(12.0))
            .border_t_1()
            .border_color(colors.border)
            .children(self.problem.as_ref().map(|problem| {
                let alert = Alert::new(AlertTone::Danger).description(problem.message.clone());
                div()
                    .debug_selector(|| "setup-problem".to_string())
                    .child(match problem.title {
                        Some(title) => alert.title(title),
                        None => alert,
                    })
                    .rise_in(
                        SharedString::from(format!("problem-{}", problem.message)),
                        SETTLE_RISE_PX,
                        MotionDuration::SETTLE,
                    )
            }))
            .child(actions.min_h(px(ButtonSize::Sm.height_px())))
    }

    fn render_sign_in_step(&self, provider: MailProvider, cx: &mut Context<Self>) -> AnyElement {
        let is_verifying = self.is_verifying();
        let header = self.render_account_header(provider, cx);
        let sections = if self.signs_in_with_browser() {
            vec![
                header,
                self.render_browser_sign_in(cx),
                self.render_google_client(cx),
            ]
        } else if self.microsoft_browser_goal().is_some() {
            vec![header, self.render_microsoft_sign_in(cx)]
        } else {
            let credentials = self.render_credentials(provider, cx).into_any_element();
            let servers = self.render_servers_section(cx).into_any_element();
            if self.enters_servers_first() {
                vec![header, servers, credentials]
            } else {
                vec![header, credentials, servers]
            }
        };
        let fields = div()
            .id("sign-in-fields")
            .size_full()
            .flex()
            .flex_col()
            .gap(px(20.0))
            .overflow_y_scroll()
            .track_scroll(&self.scroll)
            .px(px(self.gutter))
            .py(px(20.0))
            .children(
                sections
                    .into_iter()
                    .map(|section| div().flex_shrink_0().child(section)),
            )
            .when(is_verifying, |el| el.opacity(DISABLED_OPACITY));
        div()
            .size_full()
            .flex()
            .flex_col()
            .child(
                div()
                    .relative()
                    .flex_1()
                    .min_h_0()
                    .child(fields)
                    .when(is_verifying, |el| {
                        el.child(div().absolute().inset_0().occlude())
                    }),
            )
            .child(self.render_footer(cx))
            .fade_in(
                SharedString::from(format!(
                    "setup-sign-in-{provider:?}-{:?}-{:?}",
                    self.google.method,
                    self.microsoft.as_ref().map(|microsoft| microsoft.method)
                )),
                MotionDuration::SETTLE,
            )
            .into_any_element()
    }
}

impl Focusable for AccountSetup {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        match self.visible_fields(cx).first() {
            Some(field) if !self.is_verifying() => self.form.input(*field).focus_handle(cx),
            _ => self.root_focus.clone(),
        }
    }
}

impl Render for AccountSetup {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let body = match self.step {
            SetupStep::Email => self.render_email_step(cx),
            SetupStep::ChooseHost => self.render_host_step(window, cx),
            SetupStep::SignIn(provider) => self.render_sign_in_step(provider, cx),
        };
        div()
            .key_context(CTX_ACCOUNT_SETUP)
            .track_focus(&self.root_focus)
            .w_full()
            .when(self.step != SetupStep::Email, |el| el.h_full())
            .on_action(cx.listener(|this, _: &SelectPrevItem, window, cx| {
                if this.opens_browser() {
                    window.focus_prev(cx);
                } else {
                    this.move_highlight(-1, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &SelectNextItem, window, cx| {
                if this.opens_browser() {
                    window.focus_next(cx);
                } else {
                    this.move_highlight(1, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &ConfirmItem, window, cx| {
                if !this.root_focus.is_focused(window) {
                    // A button has the focus, and Enter presses it.
                    cx.propagate();
                } else if this.step == SetupStep::ChooseHost || this.opens_browser() {
                    this.submit(window, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &Dismiss, window, cx| this.go_back(window, cx)))
            .child(body)
    }
}

/// Checks everything but the app password, which is optional when an account already has one.
pub fn validate_account_servers(req: &ImapCalDavAccountRequest) -> Result<(), InvalidAccountField> {
    let invalid = |field, message| Err(InvalidAccountField { field, message });
    if email_domain(&req.email).is_none() {
        return invalid(AccountField::Email, "Enter a valid email address");
    }
    for (host, field, missing) in [
        (
            &req.imap_host,
            AccountField::ImapHost,
            "Enter an IMAP server",
        ),
        (
            &req.smtp_host,
            AccountField::SmtpHost,
            "Enter an SMTP server",
        ),
    ] {
        let host = host.trim();
        if host.is_empty() {
            return invalid(field, missing);
        }
        if host.contains(['/', ':', ' ']) {
            return invalid(
                field,
                "Enter only the server name, such as imap.example.com",
            );
        }
    }
    for (port, field) in [
        (req.imap_port, AccountField::ImapPort),
        (req.smtp_port, AccountField::SmtpPort),
    ] {
        if port == 0 {
            return invalid(field, "Ports must be between 1 and 65535");
        }
    }
    let caldav_url = req.caldav_url.as_deref().map(str::trim).unwrap_or_default();
    if !caldav_url.is_empty() {
        match url::Url::parse(caldav_url) {
            Err(_) => {
                return invalid(AccountField::CalDavUrl, "CalDAV address isn't a valid URL");
            }
            Ok(url) if url.scheme() != "https" => {
                return invalid(
                    AccountField::CalDavUrl,
                    "CalDAV address must start with https://",
                );
            }
            Ok(_) => {}
        }
    }
    Ok(())
}

pub fn validate_imap_caldav_request(
    req: &ImapCalDavAccountRequest,
) -> Result<(), InvalidAccountField> {
    validate_account_servers(req)?;
    if req.app_password.is_empty() {
        return Err(InvalidAccountField {
            field: AccountField::Password,
            message: "Enter your password",
        });
    }
    Ok(())
}
