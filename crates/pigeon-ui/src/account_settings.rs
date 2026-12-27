use std::time::Duration;

use chrono::{DateTime, Utc};
use gpui::{
    AnyElement, App, ClickEvent, Context, Entity, Focusable, SharedString, Subscription, Window,
    div, prelude::*, px,
};
use noon::{
    Badge, BadgeTone, Button, ButtonSize, ButtonVariant, ControlHeight, Dot, DotKind, FontWeight,
    Icon, IconName, NoonAppExt, ProjectHue, Radius, Spinner, TypeScale,
};
use pigeon_core::model::{Account, AccountId, GoogleSignInServices, SyncState};

use crate::account_setup::{AccountSetup, AccountSetupEvent, SetupStep};
use crate::bridge::{AccountServers, AccountServiceStatus, AccountSyncDetails, BackendError};
use crate::chrome::{folder_label, sync_progress_label, toolbar_button};
use crate::google_sign_in::{GoogleMethod, GoogleService, signs_in_only_with_google};
use crate::mail_provider::MailProvider;
use crate::microsoft_sign_in::{
    MicrosoftService, microsoft_button, microsoft_mark, microsoft_services,
};
use crate::preferences::Preferences;
use crate::settings::{SETTINGS_GUTTER, SettingsWindow};
use crate::sync_problem::{is_calendar_sign_in, plain_problem};
use crate::windows::{AccountChange, announce_account_change};

const EMAIL_STEP_WIDTH: f32 = 420.0;
const STATUS_LINE_HEIGHT: f32 = 18.0;
/// How often "Last synced 2 min ago" is brought up to date.
pub(crate) const SYNC_AGE_REFRESH_INTERVAL: Duration = Duration::from_secs(30);

pub(crate) struct AccountForm {
    pub(crate) setup: Entity<AccountSetup>,
    _subscriptions: [Subscription; 2],
}

/// What the Keychain knows about an account.
pub(crate) struct AccountSignIn {
    servers: Option<AccountServers>,
    services: AccountServiceStatus,
    is_google: bool,
    /// What Microsoft connects, for a Microsoft account.
    microsoft: Option<GoogleSignInServices>,
}

/// What an account card asks before it takes something away.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AccountQuestion {
    Remove,
    Disconnect(GoogleService),
    DisconnectMicrosoft(MicrosoftService),
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct AccountStatus {
    tone: DotKind,
    text: String,
}

fn describe_age(from: DateTime<Utc>, now: DateTime<Utc>) -> String {
    let minutes = (now - from).num_minutes();
    match minutes {
        ..1 => "just now".to_string(),
        1..60 => format!("{minutes} min ago"),
        60..1440 => format!("{} hr ago", minutes / 60),
        _ => match minutes / 1440 {
            1 => "yesterday".to_string(),
            days => format!("{days} days ago"),
        },
    }
}

fn describe_wait(until: DateTime<Utc>, now: DateTime<Utc>) -> String {
    match (until - now).num_seconds().max(1) {
        seconds @ ..60 => format!("{seconds} sec"),
        seconds => format!("{} min", (seconds + 59) / 60),
    }
}

/// Refused Google and Microsoft tokens read alike, except for the name in them.
fn sign_in_problem(reason: &str) -> String {
    if reason.contains("Microsoft OAuth") {
        "Microsoft sign-in expired".to_string()
    } else {
        plain_problem(reason)
    }
}

fn account_status(
    state: Option<&SyncState>,
    details: &AccountSyncDetails,
    now: DateTime<Utc>,
    folder_label: impl Fn(&str) -> String,
) -> AccountStatus {
    let (tone, text) = match state {
        Some(SyncState::Syncing { progress }) => (
            DotKind::Info,
            sync_progress_label(progress.as_ref(), folder_label),
        ),
        Some(SyncState::AuthRequired { reason }) => (
            DotKind::Danger,
            format!("Sign-in required: {}", sign_in_problem(reason)),
        ),
        Some(SyncState::Error { message }) => (DotKind::Danger, plain_problem(message)),
        Some(SyncState::Backoff { retry_at, reason }) => (
            DotKind::Warn,
            format!(
                "{}. Trying again in {}",
                plain_problem(reason),
                describe_wait(*retry_at, now)
            ),
        ),
        Some(SyncState::Idle) | None => match details.last_synced_at {
            Some(at) => (
                DotKind::Ok,
                format!("Connected · Last synced {}", describe_age(at, now)),
            ),
            None => (DotKind::Ok, "Connected".to_string()),
        },
    };
    let text = match details.pending_changes {
        0 => text,
        1 => format!("{text} · 1 change to upload"),
        pending => format!("{text} · {pending} changes to upload"),
    };
    AccountStatus { tone, text }
}

fn is_google_account(
    account: &Account,
    servers: Option<&AccountServers>,
    services: AccountServiceStatus,
) -> bool {
    let provider = match servers {
        Some(servers) => Some(MailProvider::for_imap_host(&servers.imap_host)),
        None => MailProvider::detect(&account.primary_email),
    };
    services.uses_google_oauth() || provider == Some(MailProvider::Gmail)
}

fn describe_connection(sign_in: Option<&AccountSignIn>) -> String {
    if let Some(microsoft) = sign_in.and_then(|sign_in| sign_in.microsoft) {
        let services = match (microsoft.mail, microsoft.calendar) {
            (true, true) => "Mail & Calendar",
            (true, false) => "Mail only",
            (false, true) => "Calendar only",
            (false, false) => "Not signed in",
        };
        return format!("Microsoft · {services}");
    }
    let Some((servers, services)) =
        sign_in.and_then(|sign_in| Some((sign_in.servers.as_ref()?, sign_in.services)))
    else {
        return "Servers unknown".to_string();
    };
    match (services.mail_enabled, services.calendar_enabled) {
        (true, true) => format!("{} · Mail & Calendar", servers.imap_host),
        (true, false) => format!("{} · Mail only", servers.imap_host),
        (false, _) => "Calendar only".to_string(),
    }
}

impl SettingsWindow {
    pub fn setup(&self) -> Option<&Entity<AccountSetup>> {
        self.form.as_ref().map(|form| &form.setup)
    }

    pub fn start_adding_account(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let backend = self.backend.clone();
        let setup = cx.new(|cx| AccountSetup::new(backend, SETTINGS_GUTTER, window, cx));
        self.open_form(setup, window, cx);
    }

    pub fn start_editing_account(
        &mut self,
        account_id: AccountId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(account) = self.account(account_id).cloned() else {
            return;
        };
        let backend = self.backend.clone();
        let setup = cx.new(|cx| AccountSetup::edit(account, backend, SETTINGS_GUTTER, window, cx));
        self.open_form(setup, window, cx);
    }

    /// Opens Google in the browser to renew the sign-in of an account.
    pub fn reconnect_google(
        &mut self,
        account_id: AccountId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let has_app_password = self
            .sign_ins
            .get(&account_id)
            .is_some_and(|sign_in| !signs_in_only_with_google(sign_in.services));
        if has_app_password {
            self.connect_google(account_id, GoogleService::Calendar, window, cx);
            return;
        }
        self.start_editing_account(account_id, window, cx);
        self.sign_in_with_google(window, cx);
    }

    /// Opens Google in the browser to add a service to an account.
    fn connect_google(
        &mut self,
        account_id: AccountId,
        service: GoogleService,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.start_editing_account(account_id, window, cx);
        if let Some(form) = &self.form {
            form.setup
                .update(cx, |setup, cx| setup.ask_for_service(service, window, cx));
        }
        self.sign_in_with_google(window, cx);
    }

    /// Opens Microsoft in the browser to renew the sign-in of an account.
    pub fn reconnect_microsoft(
        &mut self,
        account_id: AccountId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.start_editing_account(account_id, window, cx);
        if let Some(form) = &self.form {
            form.setup
                .update(cx, |setup, cx| setup.sign_in_with_microsoft(window, cx));
        }
    }

    /// Opens Microsoft in the browser to add a service to an account.
    fn connect_microsoft(
        &mut self,
        account_id: AccountId,
        service: MicrosoftService,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.start_editing_account(account_id, window, cx);
        if let Some(form) = &self.form {
            form.setup.update(cx, |setup, cx| {
                setup.ask_for_microsoft_service(service, window, cx);
                setup.sign_in_with_microsoft(window, cx);
            });
        }
    }

    fn disconnect_google(
        &mut self,
        account_id: AccountId,
        service: GoogleService,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let disconnected = match service {
            GoogleService::Mail => self.backend.disconnect_google_mail_oauth(account_id),
            GoogleService::Calendar => self.backend.disconnect_google_calendar_oauth(account_id),
        };
        self.finish_disconnecting(account_id, disconnected, window, cx);
    }

    fn disconnect_microsoft(
        &mut self,
        account_id: AccountId,
        service: MicrosoftService,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let disconnected = match service {
            MicrosoftService::Mail => self.backend.disconnect_microsoft_mail_oauth(account_id),
            MicrosoftService::Calendar => {
                self.backend.disconnect_microsoft_calendar_oauth(account_id)
            }
        };
        self.finish_disconnecting(account_id, disconnected, window, cx);
    }

    fn finish_disconnecting(
        &mut self,
        account_id: AccountId,
        disconnected: Result<(), BackendError>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.confirming = None;
        self.error = disconnected
            .err()
            .map(|err| err.message().to_string().into());
        self.sign_ins.remove(&account_id);
        self.reload(window, cx);
        if self.error.is_none()
            && let Some(account) = self.account(account_id).cloned()
        {
            announce_account_change(AccountChange::Updated(account), cx);
        }
    }

    fn sign_in_with_google(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(form) = &self.form {
            form.setup
                .update(cx, |setup, cx| setup.sign_in_with_google(window, cx));
        }
    }

    fn switch_to_app_password(
        &mut self,
        account_id: AccountId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.start_editing_account(account_id, window, cx);
        if let Some(form) = &self.form {
            form.setup.update(cx, |setup, cx| {
                setup.choose_google_method(GoogleMethod::AppPassword, window, cx)
            });
        }
    }

    fn open_form(
        &mut self,
        setup: Entity<AccountSetup>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.error = None;
        self.confirming = None;
        setup.focus_handle(cx).focus(window, cx);
        self.form = Some(AccountForm {
            _subscriptions: [
                cx.subscribe_in(&setup, window, Self::on_setup_event),
                cx.observe(&setup, |_, _, cx| cx.notify()),
            ],
            setup,
        });
        cx.notify();
    }

    fn close_form(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.form = None;
        self.root_focus.focus(window, cx);
        cx.notify();
    }

    fn on_setup_event(
        &mut self,
        _: &Entity<AccountSetup>,
        event: &AccountSetupEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.close_form(window, cx);
        let change = match event.clone() {
            AccountSetupEvent::Cancelled => return,
            AccountSetupEvent::AccountAdded(account) => AccountChange::Added(account),
            AccountSetupEvent::AccountUpdated(account) => {
                self.sign_ins.remove(&account.id);
                AccountChange::Updated(account)
            }
        };
        self.reload(window, cx);
        announce_account_change(change, cx);
    }

    pub(crate) fn account(&self, account_id: AccountId) -> Option<&Account> {
        self.accounts
            .iter()
            .find(|account| account.id == account_id)
    }

    pub(crate) fn sync(
        &mut self,
        account_id: Option<AccountId>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.error = self
            .backend
            .trigger_sync(account_id)
            .err()
            .map(|err| err.message().to_string().into());
        self.reload(window, cx);
    }

    pub fn remove_account(
        &mut self,
        account_id: AccountId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.confirming = None;
        let removed = self.account(account_id).cloned();
        match self.backend.remove_account(account_id) {
            Ok(()) => {
                self.error = None;
                Preferences::update(cx, |preferences| {
                    preferences.account_signatures.remove(&account_id);
                });
                if let Some(account) = removed {
                    announce_account_change(AccountChange::Removed(account), cx);
                }
            }
            Err(err) => self.error = Some(err.message().to_string().into()),
        }
        self.reload(window, cx);
    }

    /// Reads what each card needs. The Keychain is read only once for each account.
    pub(crate) fn refresh_account_cards(&mut self) {
        self.sync_details = self.backend.account_sync_details();
        let connected: Vec<AccountId> = self.accounts.iter().map(|account| account.id).collect();
        self.sign_ins.retain(|account_id, sign_in| {
            let is_known = sign_in.servers.is_some() || sign_in.microsoft.is_some();
            connected.contains(account_id) && is_known
        });
        for account in &self.accounts {
            let account_id = account.id;
            self.sign_ins.entry(account_id).or_insert_with(|| {
                let servers = self.backend.account_servers(account_id);
                let services = self.backend.account_services(account_id);
                let microsoft = microsoft_services(account, self.backend.as_ref());
                AccountSignIn {
                    // A Microsoft account may have a Gmail address.
                    is_google: microsoft.is_none()
                        && is_google_account(account, servers.as_ref(), services),
                    microsoft,
                    servers,
                    services,
                }
            });
        }
    }

    fn render_status(
        &self,
        account_id: AccountId,
        index: usize,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let colors = cx.noon().colors;
        let state = self.sync_states.get(&account_id);
        let details = self
            .sync_details
            .get(&account_id)
            .cloned()
            .unwrap_or_default();
        let folder_label = |folder: &str| folder_label(&self.collections, Some(account_id), folder);
        let status = account_status(state, &details, Utc::now(), folder_label);
        let text_color = match status.tone {
            DotKind::Danger => colors.danger.text,
            DotKind::Warn => colors.warn.text,
            _ => colors.text_2,
        };
        let marker = if matches!(state, Some(SyncState::Syncing { .. })) {
            Spinner::new().size(12.0).into_any_element()
        } else {
            Dot::new(status.tone).size(6.0).into_any_element()
        };
        div()
            .debug_selector(move || format!("account-status-{index}"))
            .flex()
            .items_start()
            .gap(px(8.0))
            .text_size(px(TypeScale::XS))
            .line_height(px(STATUS_LINE_HEIGHT))
            .text_color(text_color)
            .child(
                div()
                    .flex_shrink_0()
                    .w(px(12.0))
                    .h(px(ControlHeight::XS))
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(marker),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .py(px((ControlHeight::XS - STATUS_LINE_HEIGHT) / 2.0))
                    .child(status.text),
            )
            .children(self.render_sign_in_button(account_id, index, cx))
    }

    /// The way out of a refused sign-in.
    fn render_sign_in_button(
        &self,
        account_id: AccountId,
        index: usize,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let Some(SyncState::AuthRequired { reason }) = self.sync_states.get(&account_id) else {
            return None;
        };
        let sign_in = self.sign_ins.get(&account_id)?;
        let button = if sign_in.microsoft.is_some() {
            Button::primary(("account-reconnect", index), "Reconnect Microsoft…").on_click(
                cx.listener(move |this, _: &ClickEvent, window, cx| {
                    this.reconnect_microsoft(account_id, window, cx)
                }),
            )
        } else if needs_google(sign_in.services, reason) {
            Button::primary(("account-reconnect", index), "Reconnect Google…").on_click(
                cx.listener(move |this, _: &ClickEvent, window, cx| {
                    this.reconnect_google(account_id, window, cx)
                }),
            )
        } else {
            Button::primary(("account-update-password", index), "Update Password…").on_click(
                cx.listener(move |this, _: &ClickEvent, window, cx| {
                    this.start_editing_account(account_id, window, cx)
                }),
            )
        };
        Some(
            div()
                .debug_selector(move || format!("account-sign-in-{index}"))
                .child(button.size(ButtonSize::Xs))
                .into_any_element(),
        )
    }

    /// One line of what an account connects: a service, or how it signs in.
    fn render_service_line(
        icon: impl IntoElement,
        text: impl IntoElement,
        actions: impl IntoIterator<Item = AnyElement>,
        cx: &App,
    ) -> gpui::Div {
        let colors = cx.noon().colors;
        div()
            .min_h(px(ControlHeight::XS))
            .flex()
            .items_center()
            .gap(px(8.0))
            .text_size(px(TypeScale::XS))
            .text_color(colors.text_2)
            .child(icon)
            .child(div().flex_1().min_w_0().child(text))
            .children(actions)
    }

    fn render_microsoft_service(
        &self,
        account_id: AccountId,
        index: usize,
        service: MicrosoftService,
        connected: GoogleSignInServices,
        cx: &mut Context<Self>,
    ) -> gpui::Div {
        let colors = cx.noon().colors;
        let is_connected = service.is_in(connected);
        let is_last = is_connected && !(connected.mail && connected.calendar);
        let (connect_id, connect_label, disconnect_id, disconnect_label) = match service {
            MicrosoftService::Mail => (
                "connect-outlook-mail",
                "Connect Outlook Mail…",
                "disconnect-mail",
                "Disconnect Mail…",
            ),
            MicrosoftService::Calendar => (
                "connect-outlook-calendar",
                "Connect Outlook Calendar…",
                "disconnect-calendar",
                "Disconnect Calendar…",
            ),
        };
        let action = if !is_connected {
            let button = microsoft_button(
                (connect_id, index),
                connect_label,
                ButtonVariant::Outline,
                ButtonSize::Xs,
                cx,
            )
            .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
                this.connect_microsoft(account_id, service, window, cx)
            }));
            Some((connect_id, button.into_any_element()))
        } else if !is_last {
            let button = Button::outline((disconnect_id, index), disconnect_label)
                .size(ButtonSize::Xs)
                .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                    let question = AccountQuestion::DisconnectMicrosoft(service);
                    this.confirming = Some((account_id, question));
                    cx.notify();
                }));
            Some((disconnect_id, button.into_any_element()))
        } else {
            None
        };
        let (badge, state) = if is_connected {
            (Badge::new("Connected").tone(BadgeTone::Ok), "connected")
        } else {
            (Badge::new("Not connected"), "not-connected")
        };
        let text = div()
            .flex()
            .items_center()
            .gap(px(8.0))
            .child(service.product())
            .child(
                div()
                    .debug_selector(move || format!("{}-{state}-{index}", service.product()))
                    .child(badge),
            );
        Self::render_service_line(
            Icon::new(service.icon()).size(12.0).color(colors.text_3),
            text,
            action.map(|(name, button)| {
                div()
                    .debug_selector(move || format!("{name}-{index}"))
                    .child(button)
                    .into_any_element()
            }),
            cx,
        )
    }

    /// What Microsoft connects for the account, and how to change it.
    fn render_microsoft_section(
        &self,
        account_id: AccountId,
        index: usize,
        cx: &mut Context<Self>,
    ) -> Option<gpui::Div> {
        let connected = self.sign_ins.get(&account_id)?.microsoft?;
        // A refused sign-in shows the same button above, next to the reason.
        let is_refused = matches!(
            self.sync_states.get(&account_id),
            Some(SyncState::AuthRequired { .. })
        );
        let reconnect = (!is_refused).then(|| {
            div()
                .debug_selector(move || format!("reconnect-microsoft-{index}"))
                .child(
                    Button::outline(("reconnect-microsoft", index), "Reconnect Microsoft…")
                        .size(ButtonSize::Xs)
                        .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
                            this.reconnect_microsoft(account_id, window, cx)
                        })),
                )
                .into_any_element()
        });
        let colors = cx.noon().colors;
        Some(
            div()
                .debug_selector(move || format!("account-microsoft-{index}"))
                .flex()
                .flex_col()
                .gap(px(4.0))
                .children(MicrosoftService::ALL.map(|service| {
                    self.render_microsoft_service(account_id, index, service, connected, cx)
                }))
                .child(Self::render_service_line(
                    microsoft_mark(colors.text_3),
                    "Signs in with Microsoft",
                    reconnect,
                    cx,
                )),
        )
    }

    /// What Google connects for the account, and how to change it.
    fn render_google_section(
        &self,
        account_id: AccountId,
        index: usize,
        cx: &mut Context<Self>,
    ) -> Option<gpui::Div> {
        let sign_in = self.sign_ins.get(&account_id)?;
        if !sign_in.is_google {
            return None;
        }
        let services = sign_in.services;
        let icon_color = cx.noon().colors.text_3;
        let line_icon = |icon: IconName| Icon::new(icon).size(12.0).color(icon_color);
        let action = |name: &'static str, button: Button| {
            div()
                .debug_selector(move || format!("{name}-{index}"))
                .child(button.size(ButtonSize::Xs))
                .into_any_element()
        };
        let connect = |name: &'static str, label, service, cx: &mut Context<Self>| {
            let button = Button::outline((name, index), label)
                .leading_icon(IconName::Google)
                .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
                    this.connect_google(account_id, service, window, cx)
                }));
            action(name, button)
        };
        let disconnect = |name: &'static str, label, service, cx: &mut Context<Self>| {
            let button = Button::outline((name, index), label).on_click(cx.listener(
                move |this, _: &ClickEvent, _, cx| {
                    this.confirming = Some((account_id, AccountQuestion::Disconnect(service)));
                    cx.notify();
                },
            ));
            action(name, button)
        };
        // Google Calendar takes no password, so an address alone does not connect it.
        let has_calendar = services.calendar_uses_google_oauth;
        let has_both = services.mail_enabled && has_calendar;

        let mail_text = match (services.mail_enabled, services.mail_uses_google_oauth) {
            (true, true) => "Gmail connected",
            (true, false) => "Gmail connected with an app password",
            (false, _) => "Gmail is not connected",
        };
        let mail_action = if !services.mail_enabled {
            Some(connect(
                "connect-gmail",
                "Connect Gmail…",
                GoogleService::Mail,
                cx,
            ))
        } else if has_both && services.mail_uses_google_oauth {
            Some(disconnect(
                "disconnect-mail",
                "Disconnect Mail…",
                GoogleService::Mail,
                cx,
            ))
        } else {
            None
        };
        let (calendar_text, calendar_action) = if !has_calendar {
            let button = connect(
                "connect-google-calendar",
                "Connect Google Calendar…",
                GoogleService::Calendar,
                cx,
            );
            ("Google Calendar is not connected", Some(button))
        } else {
            let button = has_both.then(|| {
                disconnect(
                    "disconnect-calendar",
                    "Disconnect Calendar…",
                    GoogleService::Calendar,
                    cx,
                )
            });
            ("Google Calendar connected", button)
        };

        // A refused sign-in shows the same button above, next to the reason.
        let is_refused = matches!(
            self.sync_states.get(&account_id),
            Some(SyncState::AuthRequired { reason }) if needs_google(services, reason)
        );
        let switch = services.mail_uses_google_oauth.then(|| {
            let button =
                Button::ghost(("switch-to-app-password", index), "Switch to App Password…")
                    .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
                        this.switch_to_app_password(account_id, window, cx)
                    }));
            action("switch-to-app-password", button)
        });
        let reconnect = (!is_refused).then(|| {
            let button = Button::outline(("reconnect-google", index), "Reconnect Google…")
                .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
                    this.reconnect_google(account_id, window, cx)
                }));
            action("reconnect-google", button)
        });
        let sign_in = services.uses_google_oauth().then(|| {
            Self::render_service_line(
                line_icon(IconName::Google),
                if signs_in_only_with_google(services) {
                    "Signs in with Google"
                } else {
                    "Calendar signs in with Google"
                },
                switch.into_iter().chain(reconnect),
                cx,
            )
        });

        Some(
            div()
                .debug_selector(move || format!("account-google-{index}"))
                .flex()
                .flex_col()
                .gap(px(4.0))
                .child(Self::render_service_line(
                    line_icon(GoogleService::Mail.icon()),
                    mail_text,
                    mail_action,
                    cx,
                ))
                .child(Self::render_service_line(
                    line_icon(GoogleService::Calendar.icon()),
                    calendar_text,
                    calendar_action,
                    cx,
                ))
                .children(sign_in),
        )
    }

    fn render_actions(
        &self,
        account_id: AccountId,
        index: usize,
        cx: &mut Context<Self>,
    ) -> gpui::Div {
        let is_syncing = matches!(
            self.sync_states.get(&account_id),
            Some(SyncState::Syncing { .. })
        );
        div()
            .flex_shrink_0()
            .flex()
            .gap(px(6.0))
            .child(
                Button::outline(("account-sync", index), "Sync Now")
                    .size(ButtonSize::Xs)
                    .disabled(is_syncing)
                    .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
                        this.sync(Some(account_id), window, cx)
                    })),
            )
            .child(
                div()
                    .debug_selector(move || format!("account-edit-{index}"))
                    .child(
                        Button::outline(("account-edit", index), "Edit…")
                            .size(ButtonSize::Xs)
                            .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
                                this.start_editing_account(account_id, window, cx)
                            })),
                    ),
            )
            .child(
                Button::danger_ghost(("account-remove", index), "Remove…")
                    .size(ButtonSize::Xs)
                    .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                        this.confirming = Some((account_id, AccountQuestion::Remove));
                        cx.notify();
                    })),
            )
    }

    fn render_question(
        &self,
        account: &Account,
        question: AccountQuestion,
        index: usize,
        cx: &mut Context<Self>,
    ) -> gpui::Div {
        let colors = cx.noon().colors;
        let account_id = account.id;
        let email = &account.primary_email;
        let (title, consequence, confirm) = match question {
            AccountQuestion::Remove => (
                format!("Remove {email} from this Mac?"),
                "Mail and calendars on the server stay as they are.",
                "Remove",
            ),
            AccountQuestion::Disconnect(GoogleService::Mail) => (
                format!("Disconnect Gmail from {email}?"),
                "Pigeon stops showing and sending its mail. Your messages stay in Gmail.",
                "Disconnect Mail",
            ),
            AccountQuestion::Disconnect(GoogleService::Calendar) => (
                format!("Disconnect Google Calendar from {email}?"),
                "Your events stay in Google Calendar. Changes that are not uploaded yet are lost.",
                "Disconnect Calendar",
            ),
            AccountQuestion::DisconnectMicrosoft(MicrosoftService::Mail) => (
                format!("Disconnect Outlook Mail from {email}?"),
                "Pigeon stops showing and sending its mail. Your messages stay in Outlook.",
                "Disconnect Mail",
            ),
            AccountQuestion::DisconnectMicrosoft(MicrosoftService::Calendar) => (
                format!("Disconnect Outlook Calendar from {email}?"),
                "Your events stay in Outlook Calendar. Changes that are not uploaded yet are lost.",
                "Disconnect Calendar",
            ),
        };
        div()
            .flex()
            .items_center()
            .gap(px(8.0))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .text_size(px(TypeScale::SM))
                    .child(title)
                    .child(
                        div()
                            .text_size(px(TypeScale::XS))
                            .text_color(colors.text_3)
                            .child(consequence),
                    ),
            )
            .child(
                Button::outline(("account-keep", index), "Keep")
                    .size(ButtonSize::Xs)
                    .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                        this.confirming = None;
                        cx.notify();
                    })),
            )
            .child(
                div()
                    .debug_selector(move || format!("account-confirm-{index}"))
                    .child(
                        Button::danger(("account-confirm", index), confirm)
                            .size(ButtonSize::Xs)
                            .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
                                match question {
                                    AccountQuestion::Remove => {
                                        this.remove_account(account_id, window, cx)
                                    }
                                    AccountQuestion::Disconnect(service) => {
                                        this.disconnect_google(account_id, service, window, cx)
                                    }
                                    AccountQuestion::DisconnectMicrosoft(service) => {
                                        this.disconnect_microsoft(account_id, service, window, cx)
                                    }
                                }
                            })),
                    ),
            )
    }

    fn render_account_card(
        &self,
        index: usize,
        account: &Account,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let colors = cx.noon().colors;
        let account_id = account.id;
        let name = match account.display_name.trim() {
            "" => account.primary_email.clone(),
            name => name.to_string(),
        };
        let identity = div()
            .flex()
            .items_center()
            .gap(px(10.0))
            .child(Dot::project(ProjectHue::from_hex(account.accent_color_hex)).size(10.0))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .child(
                        div()
                            .truncate()
                            .text_size(px(TypeScale::BASE))
                            .font_weight(FontWeight::MEDIUM)
                            .child(name),
                    )
                    .child(
                        div()
                            .truncate()
                            .text_size(px(TypeScale::XS))
                            .text_color(colors.text_3)
                            .child(format!(
                                "{} · {}",
                                account.primary_email,
                                describe_connection(self.sign_ins.get(&account_id))
                            )),
                    ),
            )
            .child(self.render_actions(account_id, index, cx));
        div()
            .p(px(16.0))
            .flex()
            .flex_col()
            .gap(px(12.0))
            .rounded(px(Radius::LG))
            .border_1()
            .border_color(colors.border)
            .child(match self.confirming {
                Some((asked, question)) if asked == account_id => {
                    self.render_question(account, question, index, cx)
                }
                _ => identity,
            })
            .child(self.render_status(account_id, index, cx))
            .children(self.render_identity(account, index, cx))
            .children(self.render_google_section(account_id, index, cx))
            .children(self.render_microsoft_section(account_id, index, cx))
            .children(
                account
                    .settings
                    .mail_enabled
                    .then(|| self.render_account_signature_line(account, index, cx)),
            )
            .into_any_element()
    }

    pub(crate) fn render_accounts(&self, cx: &mut Context<Self>) -> AnyElement {
        let colors = cx.noon().colors;
        let cards: Vec<AnyElement> = self
            .accounts
            .iter()
            .enumerate()
            .map(|(index, account)| self.render_account_card(index, account, cx))
            .collect();
        div()
            .flex()
            .flex_col()
            .gap(px(12.0))
            .children(cards)
            .children(self.error.clone().map(|error| {
                div()
                    .text_size(px(TypeScale::XS))
                    .text_color(colors.danger.text)
                    .child(error)
            }))
            .child(
                div().flex().child(
                    Button::outline("add-account", "Add Account…")
                        .size(ButtonSize::Sm)
                        .leading_icon(IconName::Plus)
                        .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                            this.start_adding_account(window, cx)
                        })),
                ),
            )
            .into_any_element()
    }

    pub(crate) fn render_account_form(
        &self,
        form: &AccountForm,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let setup = form.setup.read(cx);
        let is_first_step = setup.step() == SetupStep::Email;
        let title = setup
            .title(cx)
            .unwrap_or_else(|| SharedString::from("Add an Account"));
        div()
            .size_full()
            .flex()
            .flex_col()
            .child(
                div()
                    .flex_shrink_0()
                    .px(px(SETTINGS_GUTTER - 8.0))
                    .pt(px(12.0))
                    .flex()
                    .items_center()
                    .gap(px(6.0))
                    .child(
                        toolbar_button("setup-back", IconName::ChevronLeft)
                            .tooltip("Back")
                            .shortcut("esc")
                            .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                                if let Some(form) = &this.form {
                                    form.setup.update(cx, |setup, cx| setup.go_back(window, cx));
                                }
                            })),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_size(px(TypeScale::MD))
                            .font_weight(FontWeight::SEMIBOLD)
                            .child(title),
                    ),
            )
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .when(is_first_step, |el| {
                        el.w_full()
                            .max_w(px(EMAIL_STEP_WIDTH))
                            .mx_auto()
                            .pt(px(56.0))
                    })
                    .child(form.setup.clone()),
            )
            .into_any_element()
    }
}

/// Whether signing in with Google, not a new password, ends a refused sign-in.
pub(crate) fn needs_google(services: AccountServiceStatus, reason: &str) -> bool {
    signs_in_only_with_google(services)
        || (services.calendar_uses_google_oauth && is_calendar_sign_in(reason))
}

#[cfg(test)]
mod tests {
    use chrono::Duration;

    use super::*;

    #[test]
    fn status_says_how_fresh_an_account_is_and_what_blocks_it() {
        let now = Utc::now();
        let synced = |ago: Duration, pending_changes| AccountSyncDetails {
            last_synced_at: Some(now - ago),
            pending_changes,
        };
        let text = |state: SyncState, details: AccountSyncDetails| {
            account_status(Some(&state), &details, now, str::to_string).text
        };

        assert_eq!(
            text(SyncState::Idle, synced(Duration::seconds(20), 0)),
            "Connected · Last synced just now"
        );
        assert_eq!(
            text(SyncState::Idle, synced(Duration::minutes(125), 3)),
            "Connected · Last synced 2 hr ago · 3 changes to upload"
        );
        assert_eq!(
            text(SyncState::Idle, AccountSyncDetails::default()),
            "Connected"
        );
        let backoff = SyncState::Backoff {
            retry_at: now + Duration::seconds(90),
            reason: "IMAP connection failed: Connection refused (os error 61)".to_string(),
        };
        assert_eq!(
            text(backoff, AccountSyncDetails::default()),
            "Server unreachable. Trying again in 2 min"
        );

        let rejected = SyncState::AuthRequired {
            reason: "Invalid credentials (Failure)".to_string(),
        };
        let details = AccountSyncDetails::default();
        let status = account_status(Some(&rejected), &details, now, str::to_string);
        assert_eq!(status.tone, DotKind::Danger);
        assert_eq!(status.text, "Sign-in required: Invalid credentials");

        let expired = SyncState::AuthRequired {
            reason: "Microsoft OAuth token rejected (invalid_grant)".to_string(),
        };
        assert_eq!(
            text(expired, AccountSyncDetails::default()),
            "Sign-in required: Microsoft sign-in expired"
        );
    }

    #[test]
    fn google_is_asked_again_only_for_what_it_signs_in() {
        let expired = "Google Calendar OAuth token rejected (invalid_grant)";
        let wrong_password = "Invalid credentials (Failure)";
        let status = |mail_enabled, mail_uses_google_oauth, calendar_uses_google_oauth| {
            AccountServiceStatus {
                mail_enabled,
                calendar_enabled: calendar_uses_google_oauth,
                mail_uses_google_oauth,
                calendar_uses_google_oauth,
            }
        };
        let both = status(true, true, true);
        let calendar_beside_password = status(true, false, true);
        let password = status(true, false, false);
        let calendar_only = status(false, false, true);
        for (services, reason, expected) in [
            (both, wrong_password, true),
            (calendar_beside_password, expired, true),
            (calendar_beside_password, wrong_password, false),
            (password, wrong_password, false),
            (calendar_only, "Forbidden", true),
        ] {
            assert_eq!(needs_google(services, reason), expected, "{services:?}");
        }
    }
}
