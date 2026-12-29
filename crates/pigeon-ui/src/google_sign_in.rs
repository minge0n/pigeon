use gpui::{
    AnyElement, App, ClickEvent, Context, Focusable, Role, Toggled, Window, div, prelude::*, px,
};
use noon::{
    Alert, AlertTone, Button, ButtonSize, Checkbox, Field, FontWeight, HelpText, Icon, IconName,
    Label, MotionDuration, MotionExt, NoonAppExt, Radius, SETTLE_RISE_PX, TypeScale, tooltip_view,
};
use pigeon_connector::google_cal_oauth::{GoogleOAuthClientConfig, GoogleOAuthScopes};
use pigeon_core::model::{Account, GoogleSignInServices, ProviderKind};

use crate::account_setup::{
    AccountField, AccountSetup, AccountSetupEvent, SetupProblem, SetupStep,
};
use crate::actions::ConfirmItem;
use crate::bridge::{
    AccountServers, AccountServiceStatus, BackendError, GoogleCalendarOAuthOutcome,
    GoogleCalendarOAuthRequest, MailUiBackend, default_is_alpha_build,
};
use crate::external_urls::open_external_web_url;
use crate::mail_provider::{GoogleHosting, MailProvider, is_google_host};

const SERVICE_TILE_HEIGHT: f32 = 44.0;
pub(crate) const SWITCH_LABEL: &str = "Switch to Google OAuth…";
const APP_PASSWORD_HELP: &str = "App passwords connect mail only.";

const SWITCH_HELP: &str = "Connects Gmail and Google Calendar. Your mail and drafts stay, and \
                           Pigeon deletes the saved app password.";

/// Whether an account has no password, so only Google can let it in again.
pub(crate) fn signs_in_only_with_google(
    provider: ProviderKind,
    status: AccountServiceStatus,
) -> bool {
    provider == ProviderKind::GoogleApi
        || status.mail_uses_google_oauth
        || (!status.mail_enabled && status.calendar_uses_google_oauth)
}

/// Whether this build can open Google: with its own client, with the one that an account saved, or
/// with one that a tester brings.
fn can_open_google(backend: &dyn MailUiBackend, connected: GoogleSignInServices) -> bool {
    backend.has_default_google_calendar_oauth_client()
        || !connected.is_empty()
        || default_is_alpha_build()
}

/// Whether Google can take over an account that signs in with a password.
pub(crate) fn google_switch(
    account: &Account,
    servers: Option<&AccountServers>,
    status: AccountServiceStatus,
    backend: &dyn MailUiBackend,
) -> GoogleHosting {
    let has_password = account.provider == ProviderKind::ImapSmtpCalDav
        && !signs_in_only_with_google(account.provider, status);
    match servers {
        Some(servers) if has_password && can_open_google(backend, status.google_services()) => {
            GoogleHosting::of(&account.primary_email, servers)
        }
        _ => GoogleHosting::RuledOut,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum GoogleService {
    Mail,
    Calendar,
}

impl GoogleService {
    const ALL: [Self; 2] = [Self::Mail, Self::Calendar];

    fn label(self) -> &'static str {
        match self {
            Self::Mail => "Mail",
            Self::Calendar => "Calendar",
        }
    }

    pub(crate) fn product(self) -> &'static str {
        match self {
            Self::Mail => "Gmail",
            Self::Calendar => "Google Calendar",
        }
    }

    fn icon(self) -> IconName {
        match self {
            Self::Mail => IconName::Mail,
            Self::Calendar => IconName::Calendar,
        }
    }

    fn tile_selector(self) -> &'static str {
        match self {
            Self::Mail => "google-service-mail",
            Self::Calendar => "google-service-calendar",
        }
    }

    fn is_in(self, scopes: GoogleOAuthScopes) -> bool {
        match self {
            Self::Mail => scopes.includes_mail(),
            Self::Calendar => scopes.includes_calendar(),
        }
    }

    /// `None` when nothing would be left to sign in to.
    fn toggled_in(self, scopes: GoogleOAuthScopes) -> Option<GoogleOAuthScopes> {
        let services = scopes.services();
        GoogleOAuthScopes::from_services(match self {
            Self::Mail => GoogleSignInServices {
                mail: !services.mail,
                ..services
            },
            Self::Calendar => GoogleSignInServices {
                calendar: !services.calendar,
                ..services
            },
        })
    }

    /// What to ask Google for when this service joins the ones in `connected`. The new sign-in
    /// replaces the saved one, and Google does not merge scopes for installed apps.
    fn scopes_with(self, connected: GoogleSignInServices) -> GoogleOAuthScopes {
        match self {
            Self::Mail if connected.calendar => GoogleOAuthScopes::MailAndCalendar,
            Self::Mail => GoogleOAuthScopes::MailOnly,
            Self::Calendar if connected.mail => GoogleOAuthScopes::MailAndCalendar,
            Self::Calendar => GoogleOAuthScopes::CalendarOnly,
        }
    }
}

const WAITING: &str = "Waiting for you to sign in to Google…";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum GoogleMethod {
    Browser,
    AppPassword,
}

/// What signing in with Google is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum GoogleGoal {
    NewAccount,
    /// An account that has no other way to sign in.
    Reconnect,
    /// One more service of a connected account.
    Connect(GoogleService),
    /// An account that signs in with an app password until now.
    Switch,
}

pub(crate) struct GoogleSignIn {
    pub(crate) method: GoogleMethod,
    pub(crate) goal: GoogleGoal,
    /// The services to ask Google for.
    pub(crate) scopes: GoogleOAuthScopes,
    /// The services that sign in with Google already.
    pub(crate) connected: GoogleSignInServices,
    /// Whether the password form offers to sign in with Google instead.
    pub(crate) hosting: GoogleHosting,
    pub(crate) shows_client: bool,
}

impl GoogleSignIn {
    pub(crate) fn for_new_account() -> Self {
        Self {
            method: GoogleMethod::Browser,
            goal: GoogleGoal::NewAccount,
            scopes: GoogleOAuthScopes::MailAndCalendar,
            connected: GoogleSignInServices {
                mail: false,
                calendar: false,
            },
            hosting: GoogleHosting::RuledOut,
            shows_client: false,
        }
    }

    pub(crate) fn for_account(
        account: &Account,
        servers: Option<&AccountServers>,
        backend: &dyn MailUiBackend,
    ) -> Self {
        let status = backend.account_services(account.id);
        let connected = status.google_services();
        let (method, goal, scopes) = if signs_in_only_with_google(account.provider, status) {
            // A sign-in that is missing from the Keychain does not say what it was for.
            let expected = if status.mail_enabled {
                GoogleOAuthScopes::MailAndCalendar
            } else {
                GoogleOAuthScopes::CalendarOnly
            };
            let scopes = GoogleOAuthScopes::from_services(connected).unwrap_or(expected);
            (GoogleMethod::Browser, GoogleGoal::Reconnect, scopes)
        } else {
            (
                GoogleMethod::AppPassword,
                GoogleGoal::Connect(GoogleService::Calendar),
                GoogleOAuthScopes::CalendarOnly,
            )
        };
        Self {
            method,
            goal,
            scopes,
            connected,
            hosting: google_switch(account, servers, status, backend),
            shows_client: false,
        }
    }
}

impl AccountSetup {
    pub(crate) fn signs_in_with_browser(&self) -> bool {
        self.step() == SetupStep::SignIn(MailProvider::Gmail)
            && self.google.method == GoogleMethod::Browser
    }

    /// Whether the form shows the app password that was chosen over Google sign-in.
    pub(crate) fn left_browser_sign_in(&self) -> bool {
        self.step() == SetupStep::SignIn(MailProvider::Gmail)
            && self.google.method == GoogleMethod::AppPassword
            && !matches!(self.google.goal, GoogleGoal::Connect(_))
    }

    pub(crate) fn choose_google_method(
        &mut self,
        method: GoogleMethod,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.google.method = method;
        self.problem = None;
        self.focus_handle(cx).focus(window, cx);
        cx.notify();
    }

    /// Shows Google sign-in for one service of a connected account.
    pub(crate) fn ask_for_service(
        &mut self,
        service: GoogleService,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.google.goal = GoogleGoal::Connect(service);
        self.google.scopes = service.scopes_with(self.google.connected);
        self.choose_google_method(GoogleMethod::Browser, window, cx);
    }

    /// Shows Google sign-in for an account that has an app password. It asks for both services,
    /// because the new sign-in replaces the one a connected calendar may have.
    pub(crate) fn ask_to_switch(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.step = SetupStep::SignIn(MailProvider::Gmail);
        self.google.goal = GoogleGoal::Switch;
        self.google.scopes = GoogleOAuthScopes::MailAndCalendar;
        self.choose_google_method(GoogleMethod::Browser, window, cx);
    }

    /// The last service stays chosen, because there would be nothing to sign in to.
    fn toggle_service(&mut self, service: GoogleService, cx: &mut Context<Self>) {
        let Some(scopes) = service.toggled_in(self.google.scopes) else {
            return;
        };
        self.google.scopes = scopes;
        self.problem = None;
        cx.notify();
    }

    pub(crate) fn browser_fields(&self) -> Vec<AccountField> {
        let names = [AccountField::DisplayName, AccountField::SendAsName]
            .into_iter()
            .filter(|_| self.google.goal == GoogleGoal::Reconnect);
        let client = AccountField::GOOGLE_CLIENT
            .into_iter()
            .filter(|_| self.google.shows_client);
        names.chain(client).collect()
    }

    /// Whether Google can only be reached with an OAuth client that the user brings.
    fn needs_own_client(&self) -> bool {
        let has_saved_client = !self.google.connected.is_empty();
        !self.backend.has_default_google_calendar_oauth_client() && !has_saved_client
    }

    /// Opens Google in the browser and waits until the user is done there.
    pub fn sign_in_with_google(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.is_verifying() {
            return;
        }
        let text = |field, cx: &Context<Self>| {
            let text = self.input(field).read(cx).text().trim().to_string();
            Some(text).filter(|text| !text.is_empty())
        };
        let client_id = text(AccountField::GoogleClientId, cx);
        let client_secret = text(AccountField::GoogleClientSecret, cx);
        if client_id.is_none() && self.needs_own_client() && !default_is_alpha_build() {
            self.problem = Some(SetupProblem {
                title: Some("This version of Pigeon can't sign in to Google"),
                message: "Use an app password, or install the latest version.".into(),
                mail_only_request: None,
            });
            cx.notify();
            return;
        }
        if client_id.is_none() && self.needs_own_client() {
            let message = match self.google.goal {
                GoogleGoal::Connect(_) | GoogleGoal::Switch => "Enter a client ID",
                _ if !self.google.scopes.includes_mail() => "Enter a client ID",
                _ => "Enter a client ID, or use an app password",
            };
            self.report_invalid(AccountField::GoogleClientId, message, window, cx);
            return;
        }

        let scopes = self.google.scopes;
        let account_id = self.editing.as_ref().map(|account| account.id);
        let start = match (account_id, client_id) {
            (None, None) => self
                .backend
                .begin_google_sign_in(Some(self.email(cx)), scopes.services()),
            (account_id, client_id) => {
                self.backend
                    .start_google_calendar_oauth(GoogleCalendarOAuthRequest {
                        account_id,
                        email: self.email(cx),
                        custom_client: client_id
                            .map(|id| GoogleOAuthClientConfig::new(id, client_secret)),
                        scopes,
                    })
            }
        };
        let task = cx.spawn_in(window, async move |this, cx| {
            let outcome = async {
                let session = start.await?;
                cx.update(|_, cx| open_external_web_url(&session.authorize_url, cx))
                    .ok();
                session.completion.await
            }
            .await;
            this.update_in(cx, |this, window, cx| {
                this.finish_google_sign_in(outcome, window, cx)
            })
            .ok();
        });
        self.wait_for(WAITING, task, window, cx);
    }

    fn finish_google_sign_in(
        &mut self,
        outcome: Result<GoogleCalendarOAuthOutcome, BackendError>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.stop_waiting();
        let connected = outcome.and_then(|outcome| match &self.editing {
            // The backend gave the account its new sign-in already.
            Some(account) => Ok(AccountSetupEvent::AccountUpdated(account.clone())),
            None => self
                .backend
                .add_google_oauth_account_with_services(
                    outcome.display_name.unwrap_or_default(),
                    outcome.email,
                    outcome.credentials,
                    outcome.services,
                )
                .map(AccountSetupEvent::AccountAdded),
        });
        match connected {
            Ok(event) => cx.emit(event),
            Err(err) => self.report_problem(Some("Google sign-in failed"), err, window, cx),
        }
        cx.notify();
    }

    /// The way back to Google sign-in from the app password form.
    pub(crate) fn render_browser_sign_in_link(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        self.left_browser_sign_in().then(|| {
            div()
                .debug_selector(|| "back-to-google".to_string())
                .flex()
                .child(
                    Button::outline("back-to-google", "Sign in with Google Instead")
                        .size(ButtonSize::Xs)
                        .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                            this.choose_google_method(GoogleMethod::Browser, window, cx)
                        })),
                )
                .into_any_element()
        })
    }

    /// The way from an app password to Google, on the form of an account that can take it.
    pub(crate) fn render_google_switch(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let description = match self.google.hosting {
            GoogleHosting::Known if self.google.connected.calendar => {
                "This account uses an app password for mail."
            }
            GoogleHosting::Known => {
                "This account uses an app password. Google OAuth also connects Google Calendar."
            }
            GoogleHosting::Possible => {
                "If Google hosts this address, you can use Google OAuth instead of a password."
            }
            GoogleHosting::RuledOut => return None,
        };
        let switch = Button::outline("switch-to-google", SWITCH_LABEL)
            .size(ButtonSize::Xs)
            .leading_icon(IconName::Google)
            .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                this.ask_to_switch(window, cx);
                this.sign_in_with_google(window, cx);
            }));
        let switch = div()
            .debug_selector(|| "switch-to-google".to_string())
            .child(switch);
        Some(
            Alert::new(AlertTone::Neutral)
                .description(description)
                .action(switch)
                .into_any_element(),
        )
    }

    /// The calendars that Google Calendar takes the place of. An account has one calendar server.
    fn replaced_calendar_host(&self, cx: &App) -> Option<String> {
        let address = self.input(AccountField::CalDavUrl).read(cx).text();
        let address = url::Url::parse(address.trim()).ok()?;
        let host = address.host_str()?.to_string();
        (!self.google.connected.calendar && !is_google_host(&host)).then_some(host)
    }

    fn render_service_tile(&self, service: GoogleService, cx: &Context<Self>) -> AnyElement {
        let tokens = cx.noon();
        let colors = tokens.colors;
        let focus_ring = tokens.shadows.focus_ring;
        let is_chosen = service.is_in(self.google.scopes);
        let is_last = service.toggled_in(self.google.scopes).is_none();
        let (text, icon, border) = if is_chosen {
            (colors.text_1, colors.text_1, colors.border_strong)
        } else {
            (colors.text_2, colors.text_3, colors.border)
        };
        let tile = div()
            .id(service.tile_selector())
            .debug_selector(move || service.tile_selector().to_string())
            .role(Role::CheckBox)
            .aria_label(service.label())
            .aria_toggled(if is_chosen {
                Toggled::True
            } else {
                Toggled::False
            })
            .flex_1()
            .min_w_0()
            .h(px(SERVICE_TILE_HEIGHT))
            .px(px(12.0))
            .flex()
            .items_center()
            .gap(px(10.0))
            .rounded(px(Radius::MD))
            .border_1()
            .border_color(border)
            .bg(colors.bg)
            .child(Icon::new(service.icon()).size(16.0).color(icon))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_size(px(TypeScale::SM))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(text)
                    .child(service.label()),
            )
            .child(
                Checkbox::new("google-service-check")
                    .checked(is_chosen)
                    .disabled(is_last),
            );
        if is_last {
            let reason = "Keep at least one selected";
            return tile
                .aria_description(reason)
                .cursor_not_allowed()
                .tooltip(move |_, cx| tooltip_view(reason, None, cx))
                .into_any_element();
        }
        tile.tab_index(0)
            .focus_visible(move |style| style.shadow(focus_ring))
            .cursor_pointer()
            .hover(move |style| style.bg(colors.surface_2))
            .on_click(
                cx.listener(move |this, _: &ClickEvent, _, cx| this.toggle_service(service, cx)),
            )
            // As in any form, Space changes the choice and Enter goes on with it.
            .on_action(cx.listener(|this, _: &ConfirmItem, window, cx| this.submit(window, cx)))
            .into_any_element()
    }

    pub(crate) fn render_browser_sign_in(&self, cx: &mut Context<Self>) -> AnyElement {
        let choice = |selector: &'static str, button: Button| {
            div()
                .debug_selector(move || selector.to_string())
                .child(button.block(true).tab_stop(true))
        };
        let sign_in =
            |id: &'static str, label: &'static str| {
                let button = match self.google.goal {
                    GoogleGoal::Reconnect => Button::outline(id, label),
                    GoogleGoal::NewAccount | GoogleGoal::Connect(_) | GoogleGoal::Switch => {
                        Button::primary(id, label).kbd("↵")
                    }
                };
                button.leading_icon(IconName::Google).on_click(cx.listener(
                    |this, _: &ClickEvent, window, cx| this.sign_in_with_google(window, cx),
                ))
            };
        let app_password = |label: &'static str| {
            Button::outline("use-app-password", label).on_click(cx.listener(
                |this, _: &ClickEvent, window, cx| {
                    this.choose_google_method(GoogleMethod::AppPassword, window, cx)
                },
            ))
        };
        let scopes = self.google.scopes;
        let choices = div().flex().flex_col().gap(px(12.0));
        match self.google.goal {
            GoogleGoal::NewAccount => {
                let tiles = GoogleService::ALL.map(|service| self.render_service_tile(service, cx));
                let services = Field::new()
                    .label(Label::new("Services"))
                    .control(div().flex().gap(px(8.0)).children(tiles));
                choices
                    .child(div().pb(px(8.0)).child(services))
                    .child(choice(
                        "sign-in-with-google",
                        sign_in("sign-in-with-google", "Sign in with Google"),
                    ))
                    .child(choice(
                        "use-app-password",
                        app_password("Use an App Password Instead"),
                    ))
                    .child(
                        div()
                            .debug_selector(|| APP_PASSWORD_HELP.to_string())
                            .child(HelpText::new(APP_PASSWORD_HELP)),
                    )
            }
            GoogleGoal::Reconnect => choices
                .children(self.render_name_fields())
                .child(choice(
                    "reconnect-google",
                    sign_in("reconnect-google", "Reconnect Google"),
                ))
                .when(scopes.includes_mail(), |el| {
                    el.child(choice(
                        "use-app-password",
                        app_password("Use an App Password Instead"),
                    ))
                }),
            GoogleGoal::Connect(service) => {
                let (id, label) = match service {
                    GoogleService::Mail => ("connect-gmail", "Connect Gmail"),
                    GoogleService::Calendar => {
                        ("connect-google-calendar", "Connect Google Calendar")
                    }
                };
                choices.child(choice(id, sign_in(id, label)))
            }
            GoogleGoal::Switch => choices
                .child(choice(
                    "switch-to-google",
                    sign_in("switch-to-google", "Switch to Google OAuth"),
                ))
                .child(HelpText::new(SWITCH_HELP))
                .children(self.replaced_calendar_host(cx).map(|host| {
                    HelpText::new(format!(
                        "Google Calendar replaces the calendars from {host}."
                    ))
                })),
        }
        .into_any_element()
    }

    /// Lets a build without an OAuth client use one that the user created.
    pub(crate) fn render_google_client(&self, cx: &mut Context<Self>) -> AnyElement {
        // Making a client of one's own is a job for testers.
        if !self.needs_own_client() || !default_is_alpha_build() {
            return div().into_any_element();
        }
        let colors = cx.noon().colors;
        let is_open = self.google.shows_client;
        let toggle = div()
            .id("toggle-google-client")
            .debug_selector(|| "toggle-google-client".to_string())
            .flex()
            .items_center()
            .gap(px(6.0))
            .h(px(24.0))
            .text_size(px(TypeScale::XS))
            .text_color(colors.text_3)
            .cursor_pointer()
            .hover(|style| style.text_color(colors.text_1))
            .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                this.google.shows_client = !this.google.shows_client;
                cx.notify();
            }))
            .child(div().size(px(14.0)).spring_to(
                "google-client-chevron",
                if is_open { 90.0 } else { 0.0 },
                move |el, degrees| {
                    el.child(
                        Icon::new(IconName::ChevronRight)
                            .size(14.0)
                            .color(colors.text_3)
                            .rotate(degrees),
                    )
                },
            ))
            .child("Google OAuth client");
        let field = |label: &'static str, field: AccountField| {
            Field::new()
                .label(Label::new(label))
                .control(self.input(field).clone())
        };
        div()
            .flex()
            .flex_col()
            .gap(px(14.0))
            .child(toggle)
            .when(is_open, |el| {
                el.child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(12.0))
                        .child(HelpText::new(
                            "This build of Pigeon has no Google client. Create one of type Desktop app in Google Cloud Console.",
                        ))
                        .child(field("Client ID", AccountField::GoogleClientId))
                        .child(field("Client secret", AccountField::GoogleClientSecret))
                        .rise_in(
                            "google-client-fields",
                            SETTLE_RISE_PX,
                            MotionDuration::SETTLE,
                        ),
                )
            })
            .into_any_element()
    }
}
