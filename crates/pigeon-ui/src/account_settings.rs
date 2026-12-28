use std::time::Duration;

use gpui::{AnyElement, Context, Entity, Focusable, Subscription, Window, div, prelude::*, px};
use pigeon_core::model::{Account, AccountId, GoogleSignInServices, ProviderKind};

use crate::account_card::ConnectedService;
use crate::account_setup::{AccountSetup, AccountSetupEvent, SetupStep};
use crate::bridge::{AccountServers, AccountServiceStatus, BackendError};
use crate::google_sign_in::{
    GoogleMethod, GoogleService, google_switch, signs_in_only_with_google,
};
use crate::mail_provider::{GoogleHosting, MailProvider};
use crate::microsoft_sign_in::{MicrosoftService, microsoft_services};
use crate::preferences::Preferences;
use crate::settings::{SETTINGS_GUTTER, SettingsWindow};
use crate::windows::{AccountChange, announce_account_change};

const EMAIL_STEP_WIDTH: f32 = 420.0;
/// How often "Synced 2 min ago" is brought up to date.
pub(crate) const SYNC_AGE_REFRESH_INTERVAL: Duration = Duration::from_secs(30);

pub(crate) struct AccountForm {
    pub(crate) setup: Entity<AccountSetup>,
    _subscriptions: [Subscription; 2],
}

/// What the Keychain knows about an account.
pub(crate) struct AccountSignIn {
    pub(crate) servers: Option<AccountServers>,
    pub(crate) services: AccountServiceStatus,
    pub(crate) is_google: bool,
    /// What Pigeon knows when it offers Google instead of an app password.
    pub(crate) google_switch: GoogleHosting,
    pub(crate) provider: ProviderKind,
    /// What Microsoft connects, for a Microsoft account.
    pub(crate) microsoft: Option<GoogleSignInServices>,
}

/// What an account card asks before it takes something away.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AccountQuestion {
    Remove,
    Disconnect(ConnectedService),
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
    account.provider == ProviderKind::GoogleApi
        || services.uses_google_oauth()
        || provider == Some(MailProvider::Gmail)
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
            .is_some_and(|sign_in| !signs_in_only_with_google(sign_in.provider, sign_in.services));
        if has_app_password {
            self.connect_google(account_id, GoogleService::Calendar, window, cx);
            return;
        }
        self.start_editing_account(account_id, window, cx);
        self.sign_in_with_google(window, cx);
    }

    /// Opens Google in the browser to replace the app password of an account.
    pub(crate) fn switch_to_google(
        &mut self,
        account_id: AccountId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.start_editing_account(account_id, window, cx);
        if let Some(form) = &self.form {
            form.setup
                .update(cx, |setup, cx| setup.ask_to_switch(window, cx));
        }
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

    /// Opens the browser to add a service to an account.
    pub(crate) fn connect(
        &mut self,
        account_id: AccountId,
        service: ConnectedService,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match service {
            ConnectedService::Google(service) => {
                self.connect_google(account_id, service, window, cx)
            }
            ConnectedService::Microsoft(service) => {
                self.connect_microsoft(account_id, service, window, cx)
            }
        }
    }

    pub(crate) fn disconnect(
        &mut self,
        account_id: AccountId,
        service: ConnectedService,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        use ConnectedService::{Google, Microsoft};
        let backend = &self.backend;
        let disconnected = match service {
            Google(GoogleService::Mail) => backend.disconnect_google_mail_oauth(account_id),
            Google(GoogleService::Calendar) => backend.disconnect_google_calendar_oauth(account_id),
            Microsoft(MicrosoftService::Mail) => {
                backend.disconnect_microsoft_mail_oauth(account_id)
            }
            Microsoft(MicrosoftService::Calendar) => {
                backend.disconnect_microsoft_calendar_oauth(account_id)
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

    /// Runs after the fields of a new form report the text they were filled with. That report
    /// clears whatever problem the form shows.
    fn sign_in_with_google(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        cx.defer_in(window, |this, window, cx| {
            if let Some(form) = &this.form {
                form.setup
                    .update(cx, |setup, cx| setup.sign_in_with_google(window, cx));
            }
        });
    }

    pub(crate) fn switch_to_app_password(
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
                    google_switch: google_switch(
                        account,
                        servers.as_ref(),
                        services,
                        self.backend.as_ref(),
                    ),
                    provider: account.provider,
                    microsoft,
                    servers,
                    services,
                }
            });
        }
    }

    pub(crate) fn render_account_form(
        &self,
        setup: &Entity<AccountSetup>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let is_first_step = setup.read(cx).step() == SetupStep::Email;
        div()
            .flex_1()
            .min_h_0()
            .when(is_first_step, |el| {
                el.w_full()
                    .max_w(px(EMAIL_STEP_WIDTH))
                    .mx_auto()
                    .pt(px(56.0))
            })
            .child(setup.clone())
            .into_any_element()
    }
}
