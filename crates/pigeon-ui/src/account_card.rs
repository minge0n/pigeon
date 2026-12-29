use chrono::{DateTime, Utc};
use gpui::{
    AnyElement, App, ClickEvent, Context, FocusHandle, MouseDownEvent, SharedString, Window,
    deferred, div, prelude::*, px,
};
use noon::{
    Button, ButtonSize, Dot, DotKind, DropdownMenu, FontWeight, IconButton, IconName, MenuAlign,
    MenuEntry, MenuEntryItem, NoonAppExt, Radius, SettingRow, Spinner, Switch, TypeScale,
    step_menu_index, tooltip_view,
};
use pigeon_core::model::{Account, AccountId, ProviderKind, SyncState};

use crate::account_settings::{AccountQuestion, AccountSignIn};
use crate::actions::{CTX_POPOVER, ConfirmItem, Dismiss, SelectNextItem, SelectPrevItem};
use crate::bridge::{AccountServiceStatus, AccountSyncDetails};
use crate::chrome::{folder_label, sync_progress_label};
use crate::google_sign_in::{GoogleService, SWITCH_LABEL, signs_in_only_with_google};
use crate::mail_provider::GoogleHosting;
use crate::microsoft_sign_in::MicrosoftService;
use crate::platform_text::host;
use crate::settings::SettingsWindow;
use crate::sync_problem::{is_calendar_sign_in, plain_problem};

const MENU_SCRIM_LAYER: usize = 65;
const MENU_WIDTH: f32 = 224.0;
const ACCOUNT_MENU_BUTTON_SIZE: f32 = 28.0;
const KEEP_ONE_SERVICE: &str = "Keep at least one";
const APP_PASSWORD_MAIL: &str = "To disconnect this, remove the account";

/// Something that Google or Microsoft connects for an account.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ConnectedService {
    Google(GoogleService),
    Microsoft(MicrosoftService),
}

impl ConnectedService {
    pub(crate) fn product(self) -> &'static str {
        match self {
            Self::Google(service) => service.product(),
            Self::Microsoft(service) => service.product(),
        }
    }

    fn is_mail(self) -> bool {
        matches!(
            self,
            Self::Google(GoogleService::Mail) | Self::Microsoft(MicrosoftService::Mail)
        )
    }

    fn loss(self) -> String {
        let product = self.product();
        if self.is_mail() {
            format!("You won't see or send this mail in Pigeon. Your messages stay in {product}.")
        } else {
            format!("Your events stay in {product}. Changes that haven't synced will be lost.")
        }
    }
}

struct ServiceSwitch {
    service: ConnectedService,
    is_on: bool,
    /// Why the service cannot be turned off.
    locked_because: Option<&'static str>,
}

fn service_switches(sign_in: &AccountSignIn) -> Vec<ServiceSwitch> {
    let switch = |service, is_on, is_only: bool| ServiceSwitch {
        service,
        is_on,
        locked_because: (is_on && is_only).then_some(KEEP_ONE_SERVICE),
    };
    if let Some(connected) = sign_in.microsoft {
        let is_only = !(connected.mail && connected.calendar);
        return MicrosoftService::ALL
            .map(|service| {
                let is_on = service.is_in(connected);
                switch(ConnectedService::Microsoft(service), is_on, is_only)
            })
            .into();
    }
    if !sign_in.is_google {
        return Vec::new();
    }
    let has_mail = sign_in.services.mail_enabled;
    // Google Calendar takes no password, so an address alone does not connect it.
    let has_calendar = sign_in.services.calendar_uses_google_oauth;
    let is_only = !(has_mail && has_calendar);
    let mut mail = switch(
        ConnectedService::Google(GoogleService::Mail),
        has_mail,
        is_only,
    );
    if has_mail && !sign_in.services.mail_uses_google_oauth && !is_only {
        mail.locked_because = Some(APP_PASSWORD_MAIL);
    }
    let calendar = ConnectedService::Google(GoogleService::Calendar);
    vec![mail, switch(calendar, has_calendar, is_only)]
}

/// Who runs the account and what it connects, such as "Google · Mail & Calendar". The host tells
/// accounts apart only where the user typed it in.
fn describe_connection(sign_in: &AccountSignIn) -> Option<String> {
    let services = sign_in.services;
    let (provider, has_mail, has_calendar) = if let Some(connected) = sign_in.microsoft {
        ("Microsoft".to_string(), connected.mail, connected.calendar)
    } else if sign_in.is_google {
        (
            "Google".to_string(),
            services.mail_enabled,
            services.calendar_uses_google_oauth,
        )
    } else {
        (
            sign_in.servers.as_ref()?.imap_host.clone(),
            services.mail_enabled,
            services.calendar_enabled,
        )
    };
    let connected = match (has_mail, has_calendar) {
        (true, true) => "Mail & Calendar",
        (true, false) => "Mail only",
        (false, true) => "Calendar only",
        (false, false) => "Not signed in",
    };
    Some(format!("{provider} · {connected}"))
}

struct AccountStatus {
    tone: DotKind,
    /// What goes on, or when it last went well.
    note: Option<String>,
    /// What stops the account.
    problem: Option<String>,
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
    let (tone, note, problem) = match state {
        Some(SyncState::Syncing { progress }) => (
            DotKind::Info,
            Some(sync_progress_label(progress.as_ref(), folder_label)),
            None,
        ),
        Some(SyncState::AuthRequired { reason }) => {
            (DotKind::Danger, None, Some(sign_in_problem(reason)))
        }
        Some(SyncState::Error { message }) => (
            DotKind::Danger,
            None,
            Some(format!("{}. Try Sync Now.", plain_problem(message))),
        ),
        Some(SyncState::Backoff { retry_at, reason }) => (
            DotKind::Warn,
            None,
            Some(format!(
                "{}. Trying again in {}.",
                plain_problem(reason),
                describe_wait(*retry_at, now)
            )),
        ),
        Some(SyncState::Idle) | None => {
            let synced = details.last_synced_at;
            let note = synced.map(|at| format!("Synced {}", describe_age(at, now)));
            (DotKind::Ok, note, None)
        }
    };
    let waiting = match details.pending_changes {
        0 => None,
        1 => Some("1 change to upload".to_string()),
        pending => Some(format!("{pending} changes to upload")),
    };
    let notes: Vec<String> = note.into_iter().chain(waiting).collect();
    AccountStatus {
        tone,
        note: (!notes.is_empty()).then(|| notes.join(" · ")),
        problem,
    }
}

/// Whether signing in with Google, not a new password, ends a refused sign-in.
pub(crate) fn needs_google(
    provider: ProviderKind,
    services: AccountServiceStatus,
    reason: &str,
) -> bool {
    signs_in_only_with_google(provider, services)
        || (services.calendar_uses_google_oauth && is_calendar_sign_in(reason))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AccountCommand {
    Sync,
    Edit,
    SwitchToGoogle,
    Reconnect,
    UseAppPassword,
    Remove,
}

impl AccountCommand {
    fn label(self) -> &'static str {
        match self {
            Self::Sync => "Sync Now",
            Self::Edit => "Edit Account…",
            Self::SwitchToGoogle => SWITCH_LABEL,
            Self::Reconnect => "Reconnect…",
            Self::UseAppPassword => "Use App Password…",
            Self::Remove => "Remove Account…",
        }
    }

    fn icon(self) -> IconName {
        match self {
            Self::Sync => IconName::RefreshCw,
            Self::Edit => IconName::SquarePen,
            Self::SwitchToGoogle => IconName::Google,
            Self::Reconnect => IconName::Plug,
            Self::UseAppPassword => IconName::Key,
            Self::Remove => IconName::Trash,
        }
    }
}

/// The open menu of an account.
pub(crate) struct AccountMenu {
    account_id: AccountId,
    highlighted: Option<usize>,
    focus: FocusHandle,
}

impl SettingsWindow {
    /// `None` separates what removes something from the rest.
    fn account_commands(&self, account_id: AccountId) -> Vec<Option<AccountCommand>> {
        let mut commands = vec![Some(AccountCommand::Sync), Some(AccountCommand::Edit)];
        if let Some(sign_in) = self.sign_ins.get(&account_id) {
            let services = sign_in.services;
            let is_microsoft = sign_in.microsoft.is_some();
            if sign_in.google_switch == GoogleHosting::Known {
                commands.push(Some(AccountCommand::SwitchToGoogle));
            }
            let is_google_api = sign_in.provider == ProviderKind::GoogleApi;
            if is_microsoft || is_google_api || services.uses_google_oauth() {
                commands.push(Some(AccountCommand::Reconnect));
            }
            if services.mail_uses_google_oauth {
                commands.push(Some(AccountCommand::UseAppPassword));
            }
        }
        commands.extend([None, Some(AccountCommand::Remove)]);
        commands
    }

    fn run_account_command(
        &mut self,
        account_id: AccountId,
        command: AccountCommand,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.close_account_menu(window, cx);
        match command {
            AccountCommand::Sync => self.sync(Some(account_id), window, cx),
            AccountCommand::Edit => self.start_editing_account(account_id, window, cx),
            AccountCommand::SwitchToGoogle => self.switch_to_google(account_id, window, cx),
            AccountCommand::Reconnect => self.reconnect(account_id, window, cx),
            AccountCommand::UseAppPassword => self.switch_to_app_password(account_id, window, cx),
            AccountCommand::Remove => {
                self.confirming = Some((account_id, AccountQuestion::Remove));
                cx.notify();
            }
        }
    }

    fn reconnect(&mut self, account_id: AccountId, window: &mut Window, cx: &mut Context<Self>) {
        let sign_in = self.sign_ins.get(&account_id);
        if sign_in.is_some_and(|sign_in| sign_in.microsoft.is_some()) {
            self.reconnect_microsoft(account_id, window, cx);
        } else {
            self.reconnect_google(account_id, window, cx);
        }
    }

    fn open_account_menu(
        &mut self,
        account_id: AccountId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let focus = cx.focus_handle();
        focus.focus(window, cx);
        self.account_menu = Some(AccountMenu {
            account_id,
            highlighted: None,
            focus,
        });
        cx.notify();
    }

    fn close_account_menu(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.account_menu.take().is_some() {
            self.root_focus.focus(window, cx);
            cx.notify();
        }
    }

    fn account_menu_entries(
        &self,
        account_id: AccountId,
        highlighted: Option<usize>,
        cx: &mut Context<Self>,
    ) -> Vec<MenuEntry> {
        let is_syncing = matches!(
            self.sync_states.get(&account_id),
            Some(SyncState::Syncing { .. })
        );
        let commands = self.account_commands(account_id).into_iter().enumerate();
        commands
            .map(|(index, command)| {
                let Some(command) = command else {
                    return MenuEntry::separator();
                };
                MenuEntry::item(
                    MenuEntryItem::new(("account-command", index), command.label())
                        .icon(command.icon())
                        .danger(command == AccountCommand::Remove)
                        .disabled(command == AccountCommand::Sync && is_syncing)
                        .active(highlighted == Some(index))
                        .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
                            this.run_account_command(account_id, command, window, cx)
                        })),
                )
            })
            .collect()
    }

    fn step_account_menu(&mut self, direction: i8, cx: &mut Context<Self>) {
        let Some(menu) = &self.account_menu else {
            return;
        };
        let entries = self.account_menu_entries(menu.account_id, None, cx);
        let next = step_menu_index(&entries, menu.highlighted, direction);
        if let Some(menu) = &mut self.account_menu {
            menu.highlighted = next;
            cx.notify();
        }
    }

    fn confirm_account_menu(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(menu) = &self.account_menu else {
            return;
        };
        let account_id = menu.account_id;
        let commands = self.account_commands(account_id);
        if let Some(Some(command)) = menu.highlighted.and_then(|index| commands.get(index)) {
            self.run_account_command(account_id, *command, window, cx);
        }
    }

    /// Holds the keyboard while a menu is open. A press outside the menu only closes it.
    pub(crate) fn render_account_menu_scrim(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let menu = self.account_menu.as_ref()?;
        let scrim = div()
            .id("account-menu-scrim")
            .key_context(CTX_POPOVER)
            .track_focus(&menu.focus)
            .absolute()
            .inset_0()
            .occlude()
            .on_action(
                cx.listener(|this, _: &SelectPrevItem, _, cx| this.step_account_menu(-1, cx)),
            )
            .on_action(cx.listener(|this, _: &SelectNextItem, _, cx| this.step_account_menu(1, cx)))
            .on_action(cx.listener(|this, _: &ConfirmItem, window, cx| {
                this.confirm_account_menu(window, cx)
            }))
            .on_action(
                cx.listener(|this, _: &Dismiss, window, cx| this.close_account_menu(window, cx)),
            )
            .on_any_mouse_down(cx.listener(|this, _: &MouseDownEvent, window, cx| {
                this.close_account_menu(window, cx)
            }));
        Some(
            deferred(scrim)
                .with_priority(MENU_SCRIM_LAYER)
                .into_any_element(),
        )
    }

    fn render_account_menu(
        &self,
        account_id: AccountId,
        index: usize,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let menu = self.account_menu.as_ref();
        let menu = menu.filter(|menu| menu.account_id == account_id);
        let entries = menu
            .map(|menu| self.account_menu_entries(account_id, menu.highlighted, cx))
            .unwrap_or_default();
        let button = IconButton::new(("account-menu", index), IconName::More)
            .size(ACCOUNT_MENU_BUTTON_SIZE)
            .tab_stop(true)
            .active(menu.is_some())
            .tooltip("Account options")
            .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
                this.open_account_menu(account_id, window, cx)
            }));
        div()
            .debug_selector(move || format!("account-menu-{index}"))
            .flex_shrink_0()
            .child(
                DropdownMenu::new(button, entries)
                    .open(menu.is_some())
                    .align(MenuAlign::End)
                    .width(MENU_WIDTH)
                    .dense(true),
            )
            .into_any_element()
    }

    fn status_of(&self, account_id: AccountId) -> AccountStatus {
        let details = self.sync_details.get(&account_id).cloned();
        account_status(
            self.sync_states.get(&account_id),
            &details.unwrap_or_default(),
            Utc::now(),
            |folder| folder_label(&self.collections, Some(account_id), folder),
        )
    }

    fn render_account_header(
        &self,
        account: &Account,
        status: &AccountStatus,
        index: usize,
        cx: &mut Context<Self>,
    ) -> gpui::Div {
        let colors = cx.noon().colors;
        let email = &account.primary_email;
        let name = match account.display_name.trim() {
            "" => email.as_str(),
            name => name,
        };
        let connection = self.sign_ins.get(&account.id).and_then(describe_connection);
        let subtitle = [
            (name != email.as_str()).then(|| email.clone()),
            connection,
            status.note.clone(),
        ];
        let subtitle: Vec<String> = subtitle.into_iter().flatten().collect();
        let subtitle = SharedString::from(subtitle.join(" · "));
        let selector = subtitle.clone();
        let is_syncing = status.tone == DotKind::Info;
        let marker = if is_syncing {
            Spinner::new().size(12.0).into_any_element()
        } else {
            Dot::new(status.tone).size(8.0).into_any_element()
        };
        div()
            .flex()
            .items_center()
            .gap(px(12.0))
            .child(
                div()
                    .flex_shrink_0()
                    .w(px(12.0))
                    .flex()
                    .justify_center()
                    .child(marker),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .child(
                        div()
                            .truncate()
                            .text_size(px(TypeScale::BASE))
                            .font_weight(FontWeight::MEDIUM)
                            .child(name.to_string()),
                    )
                    .child(
                        div()
                            .debug_selector(move || selector.to_string())
                            .truncate()
                            .text_size(px(TypeScale::XS))
                            .text_color(colors.text_3)
                            .child(subtitle),
                    ),
            )
            .child(self.render_account_menu(account.id, index, cx))
    }

    fn render_account_problem(
        &self,
        account_id: AccountId,
        status: &AccountStatus,
        index: usize,
        cx: &mut Context<Self>,
    ) -> Option<gpui::Div> {
        let problem = SharedString::from(status.problem.clone()?);
        let selector = problem.clone();
        let colors = cx.noon().colors;
        let color = if status.tone == DotKind::Warn {
            colors.warn.text
        } else {
            colors.danger.text
        };
        Some(
            div()
                .debug_selector(move || format!("account-problem-{index}"))
                .pl(px(24.0))
                .flex()
                .items_center()
                .gap(px(12.0))
                .text_size(px(TypeScale::SM))
                .text_color(color)
                .child(
                    div()
                        .debug_selector(move || selector.to_string())
                        .flex_1()
                        .min_w_0()
                        .child(problem),
                )
                .children(self.render_sign_in_button(account_id, index, cx)),
        )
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
        let signs_in_in_browser =
            sign_in.microsoft.is_some() || needs_google(sign_in.provider, sign_in.services, reason);
        let button = if signs_in_in_browser {
            Button::primary(("account-reconnect", index), "Reconnect").on_click(cx.listener(
                move |this, _: &ClickEvent, window, cx| this.reconnect(account_id, window, cx),
            ))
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
                .child(button.size(ButtonSize::Xs).tab_stop(true))
                .into_any_element(),
        )
    }

    fn render_service(
        &self,
        account_id: AccountId,
        index: usize,
        switch: ServiceSwitch,
        cx: &mut Context<Self>,
    ) -> SettingRow {
        let ServiceSwitch {
            service,
            is_on,
            locked_because,
        } = switch;
        let kind = if service.is_mail() {
            "mail"
        } else {
            "calendar"
        };
        let state = match (is_on, locked_because) {
            (_, Some(_)) => "locked",
            (true, None) => "on",
            (false, None) => "off",
        };
        let control = Switch::new((kind, index))
            .checked(is_on)
            .disabled(locked_because.is_some())
            .tab_stop(true)
            .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
                if is_on {
                    this.confirming = Some((account_id, AccountQuestion::Disconnect(service)));
                    cx.notify();
                } else {
                    this.connect(account_id, service, window, cx);
                }
            }));
        SettingRow::new(service.product()).control(
            div()
                .id(SharedString::from(format!("{kind}-switch-tip-{index}")))
                .debug_selector(move || format!("{kind}-switch-{state}-{index}"))
                .when_some(locked_because, |el, reason| {
                    el.tooltip(move |_, cx| tooltip_view(reason, None, cx))
                })
                .child(control),
        )
    }

    fn render_question(
        &self,
        account: &Account,
        question: AccountQuestion,
        index: usize,
        cx: &mut Context<Self>,
    ) -> gpui::Div {
        let account_id = account.id;
        let email = &account.primary_email;
        let (title, consequence, confirm) = match question {
            AccountQuestion::Remove => (
                format!("Remove {email} from this {}?", host!(computer)),
                "Mail and calendars on the server stay as they are.".to_string(),
                "Remove",
            ),
            AccountQuestion::Disconnect(service) => (
                format!("Disconnect {} from {email}?", service.product()),
                service.loss(),
                "Disconnect",
            ),
        };
        div()
            .flex()
            .items_center()
            .gap(px(8.0))
            .child(render_question_text(title, Some(consequence), cx))
            .child(
                Button::outline(("account-keep", index), "Keep")
                    .size(ButtonSize::Xs)
                    .tab_stop(true)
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
                            .tab_stop(true)
                            .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
                                match question {
                                    AccountQuestion::Remove => {
                                        this.remove_account(account_id, window, cx)
                                    }
                                    AccountQuestion::Disconnect(service) => {
                                        this.disconnect(account_id, service, window, cx)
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
        let account_id = account.id;
        let status = self.status_of(account_id);
        let top = match self.confirming {
            Some((asked, question)) if asked == account_id => {
                self.render_question(account, question, index, cx)
            }
            _ => self.render_account_header(account, &status, index, cx),
        };
        let switches = self.sign_ins.get(&account_id).map(service_switches);
        let services: Vec<SettingRow> = switches
            .unwrap_or_default()
            .into_iter()
            .map(|switch| {
                self.render_service(account_id, index, switch, cx)
                    .hairline_top(true)
            })
            .collect();
        let has_services = !services.is_empty();
        div()
            .debug_selector(move || format!("account-card-{index}"))
            .px(px(16.0))
            .pt(px(14.0))
            .rounded(px(Radius::LG))
            .border_1()
            .border_color(cx.noon().colors.border)
            .child(
                div()
                    .pb(px(if has_services { 14.0 } else { 16.0 }))
                    .flex()
                    .flex_col()
                    .gap(px(14.0))
                    .child(top)
                    .children(self.render_account_problem(account_id, &status, index, cx))
                    .children(self.render_identity(account, index, cx)),
            )
            .children(services)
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
                    .text_size(px(TypeScale::SM))
                    .text_color(colors.danger.text)
                    .child(error)
            }))
            .child(
                div().flex().child(
                    Button::outline("add-account", "Add Account…")
                        .size(ButtonSize::Sm)
                        .leading_icon(IconName::Plus)
                        .tab_stop(true)
                        .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                            this.start_adding_account(window, cx)
                        })),
                ),
            )
            .into_any_element()
    }
}

/// What a card asks before it takes something away, next to the two answers.
pub(crate) fn render_question_text(
    title: impl Into<SharedString>,
    consequence: Option<String>,
    cx: &App,
) -> gpui::Div {
    div()
        .flex_1()
        .min_w_0()
        .text_size(px(TypeScale::SM))
        .font_weight(FontWeight::MEDIUM)
        .child(title.into())
        .children(consequence.map(|consequence| {
            div()
                .text_size(px(TypeScale::XS))
                .font_weight(FontWeight::REGULAR)
                .text_color(cx.noon().colors.text_2)
                .child(consequence)
        }))
}

#[cfg(test)]
mod tests {
    use chrono::Duration;
    use pigeon_core::model::GoogleSignInServices;

    use crate::bridge::AccountServers;

    use super::*;

    fn password_account(host: &str) -> AccountSignIn {
        AccountSignIn {
            servers: Some(AccountServers {
                imap_host: host.to_string(),
                ..AccountServers::default()
            }),
            services: AccountServiceStatus {
                mail_enabled: true,
                ..AccountServiceStatus::default()
            },
            is_google: false,
            google_switch: GoogleHosting::RuledOut,
            provider: ProviderKind::ImapSmtpCalDav,
            microsoft: None,
        }
    }

    #[test]
    fn only_a_server_the_user_typed_in_is_named() {
        let google = AccountSignIn {
            services: AccountServiceStatus {
                mail_enabled: true,
                mail_uses_google_oauth: true,
                calendar_enabled: true,
                calendar_uses_google_oauth: true,
            },
            is_google: true,
            ..password_account("imap.gmail.com")
        };
        let app_password = AccountSignIn {
            is_google: true,
            ..password_account("imap.gmail.com")
        };
        let microsoft = AccountSignIn {
            microsoft: Some(GoogleSignInServices::CALENDAR_ONLY),
            ..password_account("outlook.office365.com")
        };
        let unread = AccountSignIn {
            servers: None,
            ..password_account("")
        };
        for (sign_in, expected) in [
            (google, Some("Google · Mail & Calendar")),
            (app_password, Some("Google · Mail only")),
            (microsoft, Some("Microsoft · Calendar only")),
            (
                password_account("imap.fastmail.com"),
                Some("imap.fastmail.com · Mail only"),
            ),
            (unread, None),
        ] {
            assert_eq!(describe_connection(&sign_in).as_deref(), expected);
        }
    }

    #[test]
    fn a_note_says_how_fresh_an_account_is_and_a_problem_what_blocks_it() {
        let now = Utc::now();
        let synced = |ago: Duration, pending_changes| AccountSyncDetails {
            last_synced_at: Some(now - ago),
            pending_changes,
        };
        let status = |state: SyncState, details: &AccountSyncDetails| {
            account_status(Some(&state), details, now, str::to_string)
        };
        let new = AccountSyncDetails::default();

        let fresh = status(SyncState::Idle, &synced(Duration::seconds(20), 0));
        assert_eq!(fresh.note.as_deref(), Some("Synced just now"));
        assert_eq!((fresh.tone, fresh.problem), (DotKind::Ok, None));
        let waiting = status(SyncState::Idle, &synced(Duration::minutes(125), 3));
        assert_eq!(
            waiting.note.as_deref(),
            Some("Synced 2 hr ago · 3 changes to upload")
        );
        assert_eq!(status(SyncState::Idle, &new).note, None);

        for (state, tone, problem) in [
            (
                SyncState::Backoff {
                    retry_at: now + Duration::seconds(90),
                    reason: "IMAP connection failed: Connection refused (os error 61)".to_string(),
                },
                DotKind::Warn,
                "Server unreachable. Trying again in 2 min.",
            ),
            (
                SyncState::AuthRequired {
                    reason: "Invalid credentials (Failure)".to_string(),
                },
                DotKind::Danger,
                "Invalid credentials",
            ),
            (
                SyncState::AuthRequired {
                    reason: "Microsoft OAuth token rejected (invalid_grant)".to_string(),
                },
                DotKind::Danger,
                "Microsoft sign-in expired",
            ),
            (
                SyncState::Error {
                    message: "local store error: storage error: SQLite error: UNIQUE constraint \
                              failed: messages.id"
                        .to_string(),
                },
                DotKind::Danger,
                concat!(
                    "Pigeon couldn't save new mail on this ",
                    host!(computer),
                    ". Try Sync Now."
                ),
            ),
        ] {
            let status = status(state, &new);
            assert_eq!(status.tone, tone);
            assert_eq!(status.problem.as_deref(), Some(problem));
        }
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
            let is_asked = needs_google(ProviderKind::ImapSmtpCalDav, services, reason);
            assert_eq!(is_asked, expected, "{services:?}");
        }
    }
}
