use gpui::{
    AnyElement, App, ClickEvent, Context, Entity, SharedString, Subscription, Window, div,
    prelude::*, px,
};
use noon::{Button, ButtonSize, Field, HelpText, Label, NoonAppExt, TypeScale};
use pigeon_core::model::{Account, AccountId, EmailAddress};

use crate::settings::SettingsWindow;
use crate::text_input::{TextInput, TextInputEvent};
use crate::windows::{AccountChange, announce_account_change};

pub(crate) const ACCOUNT_LABEL_PLACEHOLDER: &str = "Work";
pub(crate) const SEND_AS_PLACEHOLDER: &str = "Alex Kim";
pub(crate) const ACCOUNT_LABEL_HELP: &str = "Shown only in Pigeon.";
pub(crate) const SEND_AS_HELP: &str =
    "Shown to people you write to. Leave blank to show only your address.";

/// `Alex Kim <alex@example.com>`, or the address alone.
pub(crate) fn mailbox_text(address: &EmailAddress) -> String {
    match address.name.as_deref().map(str::trim) {
        Some(name) if !name.is_empty() => format!("{name} <{}>", address.email),
        _ => address.email.clone(),
    }
}

/// What the account is called in Pigeon, when that says more than the sender does.
pub(crate) fn distinct_label(account: &Account) -> Option<&str> {
    let label = account.display_name.trim();
    let is_distinct = !label.is_empty()
        && !label.eq_ignore_ascii_case(&account.primary_email)
        && Some(label) != account.outbound_sender_name();
    is_distinct.then_some(label)
}

fn label_of(account: &Account) -> String {
    let label = account.display_name.trim();
    if label.eq_ignore_ascii_case(&account.primary_email) {
        String::new()
    } else {
        label.to_string()
    }
}

fn sender_of(account: &Account) -> String {
    account
        .outbound_sender_name()
        .unwrap_or_default()
        .to_string()
}

/// The two names of an account: the one the user sees, and the one recipients see.
pub(crate) struct IdentityForm {
    label: Entity<TextInput>,
    send_as: Entity<TextInput>,
    saved: (String, String),
    problem: Option<SharedString>,
    _subscriptions: [Subscription; 2],
}

impl IdentityForm {
    fn new(account: &Account, window: &mut Window, cx: &mut Context<SettingsWindow>) -> Self {
        let account_id = account.id;
        let saved = (label_of(account), sender_of(account));
        let mut field = |placeholder: &'static str, text: &str| {
            let text = text.to_string();
            cx.new(|cx| {
                let mut input = TextInput::new(placeholder, window, cx);
                input.set_text(text, window, cx);
                input
            })
        };
        let label = field(ACCOUNT_LABEL_PLACEHOLDER, &saved.0);
        let send_as = field(SEND_AS_PLACEHOLDER, &saved.1);
        let subscriptions = [&label, &send_as].map(|input| {
            cx.subscribe_in(input, window, move |this, input, event, window, cx| {
                this.on_identity_input(account_id, input, event, window, cx)
            })
        });
        Self {
            label,
            send_as,
            saved,
            problem: None,
            _subscriptions: subscriptions,
        }
    }

    fn typed(&self, cx: &App) -> (String, String) {
        let text = |input: &Entity<TextInput>| input.read(cx).text().trim().to_string();
        (text(&self.label), text(&self.send_as))
    }

    fn is_changed(&self, cx: &App) -> bool {
        self.typed(cx) != self.saved
    }

    fn show_saved(&mut self, window: &mut Window, cx: &mut Context<SettingsWindow>) {
        self.problem = None;
        let (label, send_as) = self.saved.clone();
        for (input, text) in [(&self.label, label), (&self.send_as, send_as)] {
            input.update(cx, |input, cx| input.set_text(text, window, cx));
        }
    }
}

impl SettingsWindow {
    pub(crate) fn refresh_identities(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let accounts = self.accounts.clone();
        self.identities
            .retain(|id, _| accounts.iter().any(|account| account.id == *id));
        for account in &accounts {
            let Some(form) = self.identities.get_mut(&account.id) else {
                let form = IdentityForm::new(account, window, cx);
                self.identities.insert(account.id, form);
                continue;
            };
            let current = (label_of(account), sender_of(account));
            let is_changed = form.is_changed(cx);
            if std::mem::replace(&mut form.saved, current.clone()) != current && !is_changed {
                form.show_saved(window, cx);
            }
        }
    }

    pub fn identity_inputs(
        &self,
        account_id: AccountId,
    ) -> Option<(&Entity<TextInput>, &Entity<TextInput>)> {
        let form = self.identities.get(&account_id)?;
        Some((&form.label, &form.send_as))
    }

    fn on_identity_input(
        &mut self,
        account_id: AccountId,
        input: &Entity<TextInput>,
        event: &TextInputEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            TextInputEvent::Changed(_) => {
                if let Some(form) = self.identities.get_mut(&account_id) {
                    form.problem = None;
                }
                cx.notify();
            }
            TextInputEvent::Submitted(_) => self.save_identity(account_id, window, cx),
            TextInputEvent::Cancelled => {
                self.revert_identity(account_id, window, cx);
                self.root_focus.focus(window, cx);
            }
            TextInputEvent::TabPressed | TextInputEvent::BackTabPressed => {
                let Some(form) = self.identities.get(&account_id) else {
                    return;
                };
                let other = if *input == form.label {
                    form.send_as.clone()
                } else {
                    form.label.clone()
                };
                gpui::Focusable::focus_handle(&other, cx).focus(window, cx);
            }
            TextInputEvent::BackspaceOnEmpty => {}
        }
    }

    fn revert_identity(
        &mut self,
        account_id: AccountId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(form) = self.identities.get_mut(&account_id) {
            form.show_saved(window, cx);
            cx.notify();
        }
    }

    fn save_identity(
        &mut self,
        account_id: AccountId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(form) = self.identities.get_mut(&account_id) else {
            return;
        };
        if !form.is_changed(cx) {
            return;
        }
        let (label, send_as) = form.typed(cx);
        let saved = self
            .backend
            .update_account_identity(account_id, label, Some(send_as));
        match saved {
            Ok(account) => {
                form.saved = form.typed(cx);
                self.reload(window, cx);
                announce_account_change(AccountChange::Updated(account), cx);
            }
            Err(err) => {
                form.problem = Some(err.message().to_string().into());
                cx.notify();
            }
        }
    }

    pub(crate) fn render_identity(
        &self,
        account: &Account,
        index: usize,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let account_id = account.id;
        let form = self.identities.get(&account_id)?;
        let colors = cx.noon().colors;
        let (_, send_as) = form.typed(cx);
        let sender = mailbox_text(&EmailAddress::new(Some(send_as), &account.primary_email));
        let field = |label: &'static str, input: &Entity<TextInput>, help: &'static str| {
            div().flex_1().min_w_0().child(
                Field::new()
                    .label(Label::new(label))
                    .control(input.clone())
                    .help(HelpText::new(help)),
            )
        };
        let note = match &form.problem {
            Some(problem) => div().text_color(colors.danger.text).child(problem.clone()),
            None => div()
                .debug_selector(move || format!("account-sender-{index}"))
                .text_color(colors.text_2)
                .child(format!("Recipients see {sender}")),
        };
        let actions = form.is_changed(cx).then(|| {
            div()
                .flex()
                .flex_shrink_0()
                .gap(px(6.0))
                .child(
                    Button::ghost(("identity-revert", index), "Revert")
                        .size(ButtonSize::Xs)
                        .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
                            this.revert_identity(account_id, window, cx)
                        })),
                )
                .child(
                    div()
                        .debug_selector(move || format!("identity-save-{index}"))
                        .child(
                            Button::primary(("identity-save", index), "Save")
                                .size(ButtonSize::Xs)
                                .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
                                    this.save_identity(account_id, window, cx)
                                })),
                        ),
                )
        });
        Some(
            div()
                .flex()
                .flex_col()
                .gap(px(8.0))
                .child(
                    div()
                        .flex()
                        .items_start()
                        .gap(px(16.0))
                        .child(field("Account label", &form.label, ACCOUNT_LABEL_HELP))
                        .child(field("Send-as name", &form.send_as, SEND_AS_HELP)),
                )
                .child(
                    div()
                        .min_h(px(24.0))
                        .flex()
                        .items_center()
                        .gap(px(8.0))
                        .text_size(px(TypeScale::XS))
                        .child(note.flex_1().min_w_0().truncate())
                        .children(actions),
                )
                .into_any_element(),
        )
    }
}
