use std::collections::HashMap;
use std::rc::Rc;

use gpui::{
    App, ClickEvent, Context, Entity, EventEmitter, FocusHandle, Focusable, MouseButton, Render,
    SharedString, Subscription, Window, anchored, deferred, div, point, prelude::*, px,
};
use noon::utils::choseong::match_score;
use noon::{
    Avatar, AvatarSize, FontWeight, Icon, IconName, MotionDuration, MotionExt, NoonAppExt,
    PopoverSurface, Radius, SETTLE_RISE_PX, TypeScale,
};
use pigeon_core::model::{ContactFrecency, EmailAddress, RsvpStatus};

use crate::account_identity::{person_label, visible_text};
use crate::actions::{CTX_RECIPIENT_FIELD, SelectNextItem, SelectPrevItem};
use crate::text_input::{TextInput, TextInputEvent};

const SUGGESTION_LIMIT: usize = 5;
const FIELD_LABEL_WIDTH: f32 = 56.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecipientFieldEvent {
    Changed,
    Advance,
    Retreat,
    Cancelled,
}

pub struct RecipientField {
    label: &'static str,
    contacts: Rc<[ContactFrecency]>,
    recipients: Vec<EmailAddress>,
    /// The answers of invited people, by address.
    replies: HashMap<String, RsvpStatus>,
    input: Entity<TextInput>,
    suggestions: Vec<EmailAddress>,
    highlighted: usize,
    _subscriptions: [Subscription; 2],
}

impl EventEmitter<RecipientFieldEvent> for RecipientField {}

const MAX_ADDRESS_LEN: usize = 254;
const MAX_LOCAL_PART_LEN: usize = 64;

/// Whether a mail server would accept this address: the everyday form of RFC 5321, plus
/// internationalized names.
pub fn is_deliverable(address: &EmailAddress) -> bool {
    let email = address.email.trim();
    let Some((local, domain)) = email.rsplit_once('@') else {
        return false;
    };
    email.len() <= MAX_ADDRESS_LEN && is_local_part(local) && is_domain(domain)
}

fn is_local_part(local: &str) -> bool {
    !local.is_empty()
        && local.len() <= MAX_LOCAL_PART_LEN
        && local.split('.').all(|atom| {
            !atom.is_empty()
                && atom
                    .chars()
                    .all(|ch| ch.is_alphanumeric() || "!#$%&'*+/=?^_`{|}~-".contains(ch))
        })
}

fn is_domain(domain: &str) -> bool {
    let labels: Vec<&str> = domain.split('.').collect();
    let is_label = |label: &&str| {
        !label.is_empty()
            && label.len() <= 63
            && !label.starts_with('-')
            && !label.ends_with('-')
            && label.chars().all(|ch| ch.is_alphanumeric() || ch == '-')
    };
    let has_top_level = labels
        .last()
        .is_some_and(|top| top.chars().count() >= 2 && !top.chars().all(|ch| ch.is_ascii_digit()));
    labels.len() >= 2 && has_top_level && labels.iter().all(is_label)
}

/// Splits a typed or pasted list at the commas and semicolons between addresses, and leaves the
/// ones inside a quoted name alone. The last part is still being typed.
fn split_recipients(text: &str) -> Vec<&str> {
    let mut parts = Vec::new();
    let mut start = 0;
    let mut is_quoted = false;
    for (index, ch) in text.char_indices() {
        match ch {
            '"' => is_quoted = !is_quoted,
            ',' | ';' if !is_quoted => {
                parts.push(&text[start..index]);
                start = index + ch.len_utf8();
            }
            _ => {}
        }
    }
    parts.push(&text[start..]);
    parts
}

/// Addresses pasted one per line arrive here with spaces between them.
fn parse_recipients(part: &str) -> Vec<EmailAddress> {
    let words: Vec<EmailAddress> = part
        .split_whitespace()
        .map(|word| EmailAddress::new(None::<String>, word))
        .collect();
    if words.len() > 1 && words.iter().all(is_deliverable) {
        return words;
    }
    parse_recipient(part).into_iter().collect()
}

pub fn parse_recipient(text: &str) -> Option<EmailAddress> {
    let text = text.trim().trim_end_matches([',', ';']).trim();
    if text.is_empty() {
        return None;
    }
    if let Some((name, rest)) = text.split_once('<')
        && let Some((email, _)) = rest.split_once('>')
    {
        let name = name.trim().trim_matches('"').trim();
        return Some(EmailAddress::new(Some(name), email));
    }
    Some(EmailAddress::new(None::<String>, text))
}

fn add_unique(recipients: &mut Vec<EmailAddress>, address: EmailAddress) {
    let is_new = recipients
        .iter()
        .all(|existing| existing.normalized_email() != address.normalized_email());
    if is_new {
        recipients.push(address);
    }
}

pub fn suggest_contacts(
    contacts: &[ContactFrecency],
    query: &str,
    chosen: &[EmailAddress],
) -> Vec<EmailAddress> {
    let query = query.trim();
    if query.is_empty() {
        return Vec::new();
    }
    let mut scored: Vec<(u32, EmailAddress)> = contacts
        .iter()
        .filter_map(|contact| {
            let score = match_score(&contact.display_name, query)
                .max(match_score(&contact.email, query))?;
            let address = EmailAddress::new(Some(&contact.display_name), &contact.email);
            Some((score, address))
        })
        .filter(|(_, address)| {
            chosen
                .iter()
                .all(|existing| existing.normalized_email() != address.normalized_email())
        })
        .collect();
    scored.sort_by_key(|(score, _)| std::cmp::Reverse(*score));
    scored
        .into_iter()
        .map(|(_, address)| address)
        .take(SUGGESTION_LIMIT)
        .collect()
}

impl RecipientField {
    pub fn new(
        label: &'static str,
        contacts: Rc<[ContactFrecency]>,
        recipients: Vec<EmailAddress>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let input = cx.new(|cx| TextInput::new("", window, cx).with_borderless(true));
        let on_event = cx.subscribe_in(&input, window, Self::on_input_event);
        let input_focus = input.focus_handle(cx);
        let on_blur = cx.on_blur(&input_focus, window, |this, window, cx| {
            this.suggestions.clear();
            this.tokenize_typed(window, cx);
            cx.notify();
        });
        Self {
            label,
            contacts,
            recipients,
            replies: HashMap::new(),
            input,
            suggestions: Vec::new(),
            highlighted: 0,
            _subscriptions: [on_event, on_blur],
        }
    }

    /// Shows next to each name how that person answered an invitation.
    pub fn with_replies(mut self, replies: HashMap<String, RsvpStatus>) -> Self {
        self.replies = replies;
        self
    }

    /// Chips plus any address still being typed.
    pub fn recipients(&self, cx: &App) -> Vec<EmailAddress> {
        let mut recipients = self.recipients.clone();
        for part in split_recipients(self.input.read(cx).text()) {
            for address in parse_recipients(part) {
                add_unique(&mut recipients, address);
            }
        }
        recipients
    }

    /// The first finished recipient that no server would accept.
    pub fn invalid_recipient(&self) -> Option<&EmailAddress> {
        self.recipients
            .iter()
            .find(|address| !is_deliverable(address))
    }

    pub fn commit_preedit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.input.update(cx, |input, cx| {
            input.commit_preedit(window, cx);
        });
    }

    pub fn tokenize_typed(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.input.read(cx).text().trim().is_empty() {
            self.recipients = self.recipients(cx);
            self.reset_query(window, cx);
        }
    }

    /// Turns every finished address in the input into a chip and keeps the one being typed.
    fn tokenize_finished(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let text = self.input.read(cx).text().to_string();
        let mut parts = split_recipients(&text);
        let typing = parts.pop().unwrap_or_default().trim_start().to_string();
        if parts.is_empty() {
            return false;
        }
        for address in parts.into_iter().flat_map(parse_recipients) {
            add_unique(&mut self.recipients, address);
        }
        self.input
            .update(cx, |input, cx| input.set_text(typing, window, cx));
        true
    }

    fn reset_query(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.suggestions.clear();
        self.highlighted = 0;
        self.input.update(cx, |input, cx| input.clear(window, cx));
        cx.emit(RecipientFieldEvent::Changed);
        cx.notify();
    }

    fn accept(&mut self, address: EmailAddress, window: &mut Window, cx: &mut Context<Self>) {
        add_unique(&mut self.recipients, address);
        self.reset_query(window, cx);
    }

    fn confirm(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let typed = parse_recipient(self.input.read(cx).text());
        let suggestion = self.suggestions.get(self.highlighted).cloned();
        match (typed, suggestion) {
            (None, _) => cx.emit(RecipientFieldEvent::Advance),
            (Some(typed), Some(suggestion))
                if !is_deliverable(&typed)
                    || typed.normalized_email() == suggestion.normalized_email() =>
            {
                self.accept(suggestion, window, cx)
            }
            (Some(typed), _) => self.accept(typed, window, cx),
        }
    }

    fn on_input_event(
        &mut self,
        input: &Entity<TextInput>,
        event: &TextInputEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            TextInputEvent::Changed(text) => {
                if input.read(cx).should_allow_chip_tokenization()
                    && self.tokenize_finished(window, cx)
                {
                    return;
                }
                self.suggestions = suggest_contacts(&self.contacts, text, &self.recipients);
                self.highlighted = 0;
                cx.emit(RecipientFieldEvent::Changed);
                cx.notify();
            }
            TextInputEvent::Submitted(_) => self.confirm(window, cx),
            TextInputEvent::TabPressed => {
                if !input.read(cx).text().trim().is_empty() {
                    self.confirm(window, cx);
                }
                cx.emit(RecipientFieldEvent::Advance);
            }
            TextInputEvent::BackTabPressed => {
                self.tokenize_typed(window, cx);
                cx.emit(RecipientFieldEvent::Retreat);
            }
            TextInputEvent::BackspaceOnEmpty => {
                if self.recipients.pop().is_some() {
                    cx.emit(RecipientFieldEvent::Changed);
                    cx.notify();
                }
            }
            TextInputEvent::Cancelled => {
                if self.suggestions.is_empty() {
                    cx.emit(RecipientFieldEvent::Cancelled);
                } else {
                    self.suggestions.clear();
                    cx.notify();
                }
            }
        }
    }

    fn move_highlight(&mut self, delta: isize, cx: &mut Context<Self>) {
        let Some(last) = self.suggestions.len().checked_sub(1) else {
            return;
        };
        self.highlighted = self.highlighted.saturating_add_signed(delta).min(last);
        cx.notify();
    }

    fn render_chip(
        &self,
        index: usize,
        address: &EmailAddress,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let colors = cx.noon().colors;
        let deliverable = is_deliverable(address);
        let label: SharedString = person_label(address).into();
        let email: SharedString = visible_text(&address.email).into();
        let reply = self.replies.get(&address.normalized_email()).copied();
        let reply_mark = reply.and_then(|reply| match reply {
            RsvpStatus::Accepted => Some((IconName::Check, colors.ok.text)),
            RsvpStatus::Tentative => Some((IconName::Help, colors.warn.text)),
            RsvpStatus::Declined => Some((IconName::X, colors.danger.text)),
            RsvpStatus::NeedsAction => None,
        });
        div()
            .id(("recipient", index))
            .h(px(24.0))
            .max_w_full()
            .min_w_0()
            .pl(px(8.0))
            .pr(px(4.0))
            .flex()
            .items_center()
            .gap(px(4.0))
            .rounded(px(Radius::XS))
            .bg(if deliverable {
                colors.surface_2
            } else {
                colors.danger.soft
            })
            .text_size(px(TypeScale::XS))
            .font_weight(FontWeight::MEDIUM)
            .text_color(if deliverable {
                colors.text_1
            } else {
                colors.danger.text
            })
            .tooltip(move |_, cx| {
                let label: SharedString = match (deliverable, reply) {
                    (false, _) => "Not a complete email address".into(),
                    (true, Some(RsvpStatus::Accepted)) => format!("{email} accepted").into(),
                    (true, Some(RsvpStatus::Tentative)) => format!("{email} replied maybe").into(),
                    (true, Some(RsvpStatus::Declined)) => format!("{email} declined").into(),
                    (true, Some(RsvpStatus::NeedsAction)) => {
                        format!("{email} hasn't replied").into()
                    }
                    (true, None) => email.clone(),
                };
                noon::tooltip_view(label, None, cx)
            })
            .children(reply_mark.map(|(icon, color)| Icon::new(icon).size(12.0).color(color)))
            .child(div().min_w_0().truncate().child(label))
            .child(
                div()
                    .id(("recipient-remove", index))
                    .size(px(16.0))
                    .flex_shrink_0()
                    .flex()
                    .items_center()
                    .justify_center()
                    .rounded(px(4.0))
                    .cursor_pointer()
                    .hover(|style| style.bg(colors.surface_3))
                    .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                        if index < this.recipients.len() {
                            this.recipients.remove(index);
                            cx.emit(RecipientFieldEvent::Changed);
                            cx.notify();
                        }
                    }))
                    .child(Icon::new(IconName::X).size(10.0).color(colors.text_3)),
            )
    }

    fn render_suggestions(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let colors = cx.noon().colors;
        let rows = self.suggestions.iter().enumerate().map(|(index, address)| {
            let choice = address.clone();
            div()
                .id(("recipient-suggestion", index))
                .h(px(40.0))
                .px(px(8.0))
                .flex()
                .items_center()
                .gap(px(10.0))
                .rounded(px(Radius::SM))
                .cursor_pointer()
                .when(index == self.highlighted, |el| el.bg(colors.surface_2))
                .hover(|style| style.bg(colors.surface_2))
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, _, window, cx| {
                        cx.stop_propagation();
                        window.prevent_default();
                        this.input.focus_handle(cx).focus(window, cx);
                        this.accept(choice.clone(), window, cx);
                    }),
                )
                .child(Avatar::new(person_label(address)).size(AvatarSize::Sm))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .child(
                            div()
                                .truncate()
                                .text_size(px(TypeScale::SM))
                                .child(person_label(address)),
                        )
                        .child(
                            div()
                                .truncate()
                                .text_size(px(TypeScale::XS2))
                                .text_color(colors.text_3)
                                .child(visible_text(&address.email)),
                        ),
                )
        });
        deferred(
            anchored().offset(point(px(0.0), px(4.0))).child(
                div()
                    .occlude()
                    .child(
                        PopoverSurface::new()
                            .width(320.0)
                            .child(div().flex().flex_col().children(rows)),
                    )
                    .rise_in(
                        "recipient-suggestions",
                        SETTLE_RISE_PX,
                        MotionDuration::FAST,
                    ),
            ),
        )
        .with_priority(70)
    }
}

impl Focusable for RecipientField {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.input.focus_handle(cx)
    }
}

impl Render for RecipientField {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let colors = cx.noon().colors;
        let focused = self.input.focus_handle(cx).is_focused(window);
        let chips: Vec<_> = self
            .recipients
            .iter()
            .enumerate()
            .map(|(index, address)| self.render_chip(index, address, cx).into_any_element())
            .collect();
        let suggestions = (focused && !self.suggestions.is_empty())
            .then(|| self.render_suggestions(cx).into_any_element());

        div()
            .key_context(CTX_RECIPIENT_FIELD)
            .on_action(cx.listener(|this, _: &SelectPrevItem, _, cx| this.move_highlight(-1, cx)))
            .on_action(cx.listener(|this, _: &SelectNextItem, _, cx| this.move_highlight(1, cx)))
            .flex_1()
            .min_w_0()
            .flex()
            .items_start()
            .when(!self.label.is_empty(), |el| {
                el.child(
                    div()
                        .w(px(FIELD_LABEL_WIDTH))
                        .h(px(24.0))
                        .flex_shrink_0()
                        .flex()
                        .items_center()
                        .text_size(px(TypeScale::XS))
                        .text_color(colors.text_3)
                        .child(self.label),
                )
            })
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap(px(4.0))
                    .children(chips)
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(96.0))
                            .child(self.input.clone())
                            .children(suggestions),
                    ),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn contact(name: &str, email: &str) -> ContactFrecency {
        ContactFrecency {
            email: email.to_string(),
            display_name: name.to_string(),
            sent_count: 0,
            received_count: 0,
            last_interaction_at: chrono::DateTime::UNIX_EPOCH,
        }
    }

    #[test]
    fn choseong_query_finds_a_korean_contact_and_skips_chosen_ones() {
        let contacts = [
            contact("김민지", "minji@example.com"),
            contact("Alice Kim", "alice@example.com"),
        ];
        let minji = EmailAddress::new(Some("김민지"), "minji@example.com");
        assert_eq!(
            suggest_contacts(&contacts, "ㄱㅁㅈ", &[]).first(),
            Some(&minji)
        );
        assert!(suggest_contacts(&contacts, "ㄱㅁㅈ", &[minji]).is_empty());
    }

    #[test]
    fn deliverable_addresses_follow_smtp_syntax() {
        let deliverable = |email: &str| is_deliverable(&EmailAddress::new(None::<String>, email));
        for valid in [
            "alice@example.com",
            "first.last+tag@mail.example.co.kr",
            "o'neil@example.com",
            "민지@예시.한국",
        ] {
            assert!(deliverable(valid), "{valid}");
        }
        for invalid in [
            "alice@",
            "@example.com",
            "alice",
            "alice@example",
            "alice@example.c",
            "alice@example..com",
            "alice@-example.com",
            ".alice@example.com",
            "al ice@example.com",
            "alice@example.com>",
            "a@b@example.com",
            "alice@192.168.0.1",
        ] {
            assert!(!deliverable(invalid), "{invalid}");
        }
    }

    #[test]
    fn a_pasted_list_splits_outside_quoted_names() {
        let parsed: Vec<EmailAddress> =
            split_recipients("\"Kim, Minji\" <minji@example.com>; bob@example.com, al")
                .into_iter()
                .flat_map(parse_recipients)
                .collect();
        assert_eq!(
            parsed,
            [
                EmailAddress::new(Some("Kim, Minji"), "minji@example.com"),
                EmailAddress::new(None::<String>, "bob@example.com"),
                EmailAddress::new(None::<String>, "al"),
            ]
        );
        assert_eq!(parse_recipients("a@example.com b@example.com").len(), 2);
        assert_eq!(parse_recipients("Ann Lee").len(), 1);
    }

    #[test]
    fn parses_named_and_bare_recipients() {
        assert_eq!(
            parse_recipient("\"Kim, Minji\" <minji@example.com>;"),
            Some(EmailAddress::new(Some("Kim, Minji"), "minji@example.com"))
        );
        assert!(is_deliverable(
            &parse_recipient("a@b.co,").expect("address")
        ));
        assert!(!is_deliverable(&parse_recipient("minji").expect("address")));
        assert_eq!(parse_recipient(" , "), None);
    }
}
