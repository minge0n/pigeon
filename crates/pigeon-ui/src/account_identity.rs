use gpui::{
    AnyElement, App, ClickEvent, Context, Entity, SharedString, Subscription, Window, div,
    prelude::*, px,
};
use noon::{Button, ButtonSize, Field, HelpText, Label};
use pigeon_core::model::{Account, AccountId, EmailAddress};

use crate::settings::SettingsWindow;
use crate::text_input::{TextInput, TextInputEvent};
use crate::windows::{AccountChange, announce_account_change};

pub(crate) const ACCOUNT_LABEL_PLACEHOLDER: &str = "Work";
pub(crate) const SEND_AS_PLACEHOLDER: &str = "Alex Kim";

/// The non-joiner and the joiner. They shape words in Persian and Indic scripts, and hold together
/// emoji of several parts.
const JOINERS: [char; 2] = ['\u{200C}', '\u{200D}'];

/// `text` without the characters that turn it around, hide in it, or break its line. With them, a
/// sender can make one address look like another.
pub(crate) fn visible_text(text: &str) -> String {
    let shown = visible_name_text(text).replace(JOINERS, "");
    shown.trim().to_string()
}

/// [`visible_text`] with the joiners left in place.
fn visible_name_text(text: &str) -> String {
    let is_disguise = |ch: char| {
        matches!(
            ch,
            '\u{00AD}'
                | '\u{061C}'
                | '\u{200B}'
                | '\u{200E}'..='\u{200F}'
                | '\u{202A}'..='\u{202E}'
                | '\u{2060}'..='\u{206F}'
                | '\u{FEFF}'
        )
    };
    let breaks_line =
        |ch: char| ch.is_control() && ch.is_whitespace() || matches!(ch, '\u{2028}' | '\u{2029}');
    let shown: String = text
        .chars()
        .map(|ch| if breaks_line(ch) { ' ' } else { ch })
        .filter(|ch| !ch.is_control() && !is_disguise(*ch))
        .collect();
    shown.trim().to_string()
}

/// What can be shown of a name. It keeps its [`JOINERS`], unless there is nothing else in it.
pub(crate) fn visible_name(name: Option<&str>) -> Option<String> {
    name.filter(|name| !visible_text(name).is_empty())
        .map(visible_name_text)
}

/// `Alex Kim`, or the address of someone without a name.
pub(crate) fn person_label(address: &EmailAddress) -> String {
    visible_name(address.name.as_deref()).unwrap_or_else(|| visible_text(&address.email))
}

/// `Alex Kim <alex@example.com>`, or the address alone.
pub(crate) fn mailbox_text(address: &EmailAddress) -> String {
    let email = visible_text(&address.email);
    match visible_name(address.name.as_deref()) {
        Some(name) => format!("{name} <{email}>"),
        None => email,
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
        let field = |label: &'static str, input: &Entity<TextInput>| {
            div()
                .flex_1()
                .min_w_0()
                .child(Field::new().label(Label::new(label)).control(input.clone()))
        };
        let problem = form
            .problem
            .clone()
            .map(|problem| HelpText::new(problem).danger(true));
        let actions = form.is_changed(cx).then(|| {
            div()
                .flex()
                .flex_shrink_0()
                .gap(px(6.0))
                .child(
                    Button::ghost(("identity-revert", index), "Revert")
                        .size(ButtonSize::Xs)
                        .tab_stop(true)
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
                                .tab_stop(true)
                                .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
                                    this.save_identity(account_id, window, cx)
                                })),
                        ),
                )
        });
        let has_footer = actions.is_some() || problem.is_some();
        let footer = has_footer.then(|| {
            div()
                .flex()
                .items_center()
                .gap(px(8.0))
                .child(div().flex_1().min_w_0().children(problem))
                .children(actions)
        });
        Some(
            div()
                .flex()
                .flex_col()
                .gap(px(10.0))
                .child(
                    div()
                        .flex()
                        .items_start()
                        .gap(px(12.0))
                        .child(field("Account name", &form.label))
                        .child(field("Sender name", &form.send_as)),
                )
                .children(footer)
                .into_any_element(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_disguised_person_shows_the_real_address() {
        let person = |name: &str, email: &str| EmailAddress::new(Some(name), email);
        for (address, mailbox, label) in [
            (
                person("\u{202E}moc.knab@oec\u{202C}", "mallory@evil.example"),
                "moc.knab@oec <mallory@evil.example>",
                "moc.knab@oec",
            ),
            (
                person(
                    "Ana\r\nBcc:\tall\u{85}\u{0}",
                    "ana\u{200B}@\u{2066}acme.dev\u{7F}",
                ),
                "Ana  Bcc: all <ana@acme.dev>",
                "Ana  Bcc: all",
            ),
            (
                person("\u{200B}\u{FEFF}\u{2060}\u{200D}", "mallory@evil.example"),
                "mallory@evil.example",
                "mallory@evil.example",
            ),
            (
                person("김민지 · Ünal", "minji@example.com"),
                "김민지 · Ünal <minji@example.com>",
                "김민지 · Ünal",
            ),
            (
                person("علی\u{200C}رضا", "ali\u{200C}@example.com"),
                "علی\u{200C}رضا <ali@example.com>",
                "علی\u{200C}رضا",
            ),
            (
                person(
                    "Mia 👩\u{200D}💻\u{200B}\u{202E}",
                    "mia\u{200D}@example.com",
                ),
                "Mia 👩\u{200D}💻 <mia@example.com>",
                "Mia 👩\u{200D}💻",
            ),
        ] {
            assert_eq!(mailbox_text(&address), mailbox);
            assert_eq!(person_label(&address), label);
        }
    }

    #[test]
    fn every_direction_mark_is_removed() {
        let marks = ('\u{202A}'..='\u{202E}')
            .chain('\u{2066}'..='\u{2069}')
            .chain('\u{200B}'..='\u{200F}')
            .chain(['\u{061C}', '\u{2060}', '\u{FEFF}']);
        for mark in marks {
            let text = format!("a{mark}b");
            assert_eq!(visible_text(&text), "ab", "{mark:?}");
            if !JOINERS.contains(&mark) {
                assert_eq!(visible_name(Some(&text)).as_deref(), Some("ab"), "{mark:?}");
            }
        }
    }
}
