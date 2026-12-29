use chrono::{DateTime, Utc};
use gpui::{
    AnyElement, BoxShadow, ClickEvent, Context, HighlightStyle, MouseButton, MouseDownEvent,
    SharedString, StyledText, div, prelude::*, px, relative,
};
use noon::{
    FontWeight, MotionDuration, MotionExt, NoonAppExt, NoonColors, Radius, SETTLE_RISE_PX,
    TypeScale, tabular_nums,
};
use pigeon_core::ical::Tz;
use pigeon_core::model::{EmailAddress, Message, MessageId};

use super::display_name;
use crate::account_identity::{visible_name, visible_text};
use crate::actions::{OpenThread, QuickLookAttachment};
use crate::local_time::local_time;
use crate::workspace::PigeonWorkspace;

const RECIPIENT_PREVIEW_LIMIT: usize = 2;
const FIELD_LABEL_WIDTH_PX: f32 = 56.0;
const TOGGLE_INSET_PX: f32 = 6.0;
const PERSON_INSET_PX: f32 = 4.0;

pub(crate) const SHOW_DETAILS: &str = "Show Details";
pub(crate) const HIDE_DETAILS: &str = "Hide Details";

/// Who sent a message, who got it, and when.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MessageEnvelope {
    pub from: Vec<EmailAddress>,
    /// Empty when answers go to the sender anyway.
    pub reply_to: Vec<EmailAddress>,
    pub to: Vec<EmailAddress>,
    pub cc: Vec<EmailAddress>,
    pub bcc: Vec<EmailAddress>,
    pub date: String,
}

pub(crate) struct EnvelopeField<'a> {
    pub(crate) label: &'static str,
    pub(crate) people: &'a [EmailAddress],
}

impl EnvelopeField<'_> {
    /// The first names, and how many more there are.
    pub(crate) fn preview(&self) -> String {
        let listed = self.people.len().min(RECIPIENT_PREVIEW_LIMIT);
        let names: Vec<String> = self.people[..listed].iter().map(display_name).collect();
        let names = names.join(", ");
        match self.people.len() - listed {
            0 => names,
            hidden => format!("{names} +{hidden}"),
        }
    }
}

impl MessageEnvelope {
    pub(crate) fn of(message: &Message, tz: Tz) -> Self {
        let is_sender = |address: &EmailAddress| {
            let email = address.normalized_email();
            message.from.iter().any(|it| it.normalized_email() == email)
        };
        let reply_to = if message.reply_to.iter().all(is_sender) {
            Vec::new()
        } else {
            message.reply_to.clone()
        };
        Self {
            from: message.from.clone(),
            reply_to,
            to: message.to.clone(),
            cc: message.cc.clone(),
            bcc: message.bcc.clone(),
            date: format_full_time(message.sent_at, tz),
        }
    }

    pub(crate) fn recipients(&self) -> Vec<EnvelopeField<'_>> {
        fields([("To", &self.to), ("Cc", &self.cc), ("Bcc", &self.bcc)])
    }

    pub(crate) fn people(&self) -> Vec<EnvelopeField<'_>> {
        let mut people = fields([("From", &self.from), ("Reply-To", &self.reply_to)]);
        people.extend(self.recipients());
        people
    }
}

fn fields<'a, const N: usize>(
    fields: [(&'static str, &'a Vec<EmailAddress>); N],
) -> Vec<EnvelopeField<'a>> {
    fields
        .into_iter()
        .filter(|(_, people)| !people.is_empty())
        .map(|(label, people)| EnvelopeField { label, people })
        .collect()
}

fn format_full_time(at: DateTime<Utc>, tz: Tz) -> String {
    local_time(at, tz).format("%b %-d, %Y at %H:%M").to_string()
}

/// `None` when the name is missing or only repeats the email address.
pub(crate) fn distinct_name(address: &EmailAddress) -> Option<String> {
    visible_name(address.name.as_deref())
        .filter(|name| !visible_text(name).eq_ignore_ascii_case(&visible_text(&address.email)))
}

impl PigeonWorkspace {
    /// The recipients in one line. A click on it shows or hides every address.
    pub(super) fn render_envelope_toggle(
        &self,
        message_id: MessageId,
        envelope: &MessageEnvelope,
        is_open: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let colors = cx.noon().colors;
        // A shadow outside would also be painted behind the text, as the row has no fill.
        let focus_ring = BoxShadow::new(px(0.0), px(0.0), colors.ring_color)
            .spread_radius(px(2.0))
            .inset();
        let recipients = envelope.recipients();
        let summary = if is_open || recipients.is_empty() {
            let label = if is_open { HIDE_DETAILS } else { SHOW_DETAILS };
            div().child(label).into_any_element()
        } else {
            render_recipient_summary(&recipients, colors)
        };
        let chevron = self.render_chevron(format!("envelope-chevron-{message_id}"), is_open, cx);
        div()
            .id(SharedString::from(format!("envelope-toggle-{message_id}")))
            .debug_selector(|| "envelope-toggle".to_string())
            .tab_index(0)
            .role(gpui::Role::Button)
            .aria_label("Message details")
            .aria_expanded(is_open)
            .self_start()
            .max_w_full()
            .min_w_0()
            .flex()
            .items_center()
            .gap(px(2.0))
            .ml(px(-TOGGLE_INSET_PX))
            .pl(px(TOGGLE_INSET_PX))
            .pr(px(2.0))
            .py(px(2.0))
            .rounded(px(Radius::XS))
            .text_size(px(TypeScale::XS))
            .text_color(colors.text_3)
            .cursor_pointer()
            .hover(|style| style.bg(colors.tint).text_color(colors.text_2))
            .focus_visible(move |style| style.shadow(vec![focus_ring]))
            .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                cx.stop_propagation();
                this.toggle_envelope(message_id, cx)
            }))
            // Enter and Space mean something else in the rest of the window.
            .on_action(
                cx.listener(move |this, _: &OpenThread, _, cx| {
                    this.toggle_envelope(message_id, cx)
                }),
            )
            .on_action(cx.listener(move |this, _: &QuickLookAttachment, _, cx| {
                this.toggle_envelope(message_id, cx)
            }))
            .child(summary)
            .child(chevron)
            .into_any_element()
    }

    fn toggle_envelope(&mut self, message_id: MessageId, cx: &mut Context<Self>) {
        if !self.reader.open_envelopes.remove(&message_id) {
            self.reader.open_envelopes.insert(message_id);
        }
        cx.notify();
    }

    /// Every address of a message in full, below each other in two columns.
    pub(super) fn render_envelope(
        &self,
        message_id: MessageId,
        envelope: &MessageEnvelope,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let colors = cx.noon().colors;
        let mut rows: Vec<AnyElement> = Vec::new();
        for field in envelope.people() {
            let last = field.people.len() - 1;
            let people = field.people.iter().enumerate().map(|(index, address)| {
                let separator = if index < last { "," } else { "" };
                let place = format!("{}-{index}", field.label.to_ascii_lowercase());
                self.render_person(message_id, place, address, separator, cx)
            });
            let people = div()
                .flex()
                .flex_wrap()
                .mx(px(-PERSON_INSET_PX))
                .children(people);
            rows.push(render_field(field.label, people.into_any_element(), colors));
        }
        let date = div()
            .debug_selector(|| "envelope-date".to_string())
            .font_features(tabular_nums())
            .child(envelope.date.clone());
        rows.push(render_field("Date", date.into_any_element(), colors));
        div()
            .id(SharedString::from(format!("envelope-{message_id}")))
            .debug_selector(|| "envelope".to_string())
            .min_w_0()
            .flex()
            .flex_col()
            .gap(px(4.0))
            .pt(px(4.0))
            .text_size(px(TypeScale::XS))
            .line_height(relative(1.5))
            .text_color(colors.text_1)
            .cursor_default()
            // A click between two addresses must not close the message around them.
            .on_click(|_, _, cx| cx.stop_propagation())
            .children(rows)
            .rise_in(
                SharedString::from(format!("envelope-rise-{message_id}")),
                SETTLE_RISE_PX,
                MotionDuration::SETTLE,
            )
            .into_any_element()
    }

    fn render_person(
        &self,
        message_id: MessageId,
        place: String,
        address: &EmailAddress,
        separator: &'static str,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let colors = cx.noon().colors;
        let (clicked, right_clicked) = (address.clone(), address.clone());
        let shown_email = visible_text(&address.email);
        let text = match distinct_name(address) {
            Some(name) => {
                let text = format!("{name} <{shown_email}>{separator}");
                let note = HighlightStyle::color(colors.text_2);
                let email = name.len() + 1..text.len();
                StyledText::new(text).with_highlights([(email, note)])
            }
            None => StyledText::new(format!("{shown_email}{separator}")),
        };
        div()
            .id(SharedString::from(format!("envelope-{message_id}-{place}")))
            .debug_selector(move || format!("envelope-{place}"))
            .max_w_full()
            .min_w_0()
            .px(px(PERSON_INSET_PX))
            .rounded(px(Radius::XS))
            .cursor_pointer()
            .hover(|style| style.bg(colors.tint))
            .on_click(cx.listener(move |this, event: &ClickEvent, window, cx| {
                cx.stop_propagation();
                this.open_address_menu(&clicked, event.position(), window, cx)
            }))
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(move |this, event: &MouseDownEvent, window, cx| {
                    cx.stop_propagation();
                    this.open_address_menu(&right_clicked, event.position, window, cx)
                }),
            )
            .child(text)
            .into_any_element()
    }
}

fn render_recipient_summary(recipients: &[EnvelopeField<'_>], colors: NoonColors) -> AnyElement {
    let label = HighlightStyle {
        color: Some(colors.text_3),
        font_weight: Some(FontWeight::MEDIUM),
        ..HighlightStyle::default()
    };
    let mut text = String::new();
    let mut labels = Vec::new();
    for field in recipients {
        let start = text.len();
        if start > 0 {
            text.push_str("  ·  ");
        }
        text.push_str(field.label);
        text.push(':');
        labels.push((start..text.len(), label));
        text.push(' ');
        text.push_str(&field.preview());
    }
    div()
        .debug_selector(|| "envelope-summary".to_string())
        .min_w_0()
        .truncate()
        .text_color(colors.text_2)
        .font_features(tabular_nums())
        .child(StyledText::new(text).with_highlights(labels))
        .into_any_element()
}

fn render_field(label: &'static str, value: AnyElement, colors: NoonColors) -> AnyElement {
    div()
        .min_w_0()
        .flex()
        .items_start()
        .gap(px(12.0))
        .child(
            div()
                .flex_shrink_0()
                .w(px(FIELD_LABEL_WIDTH_PX))
                .font_weight(FontWeight::MEDIUM)
                .text_color(colors.text_3)
                .child(label),
        )
        .child(div().flex_1().min_w_0().child(value))
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use chrono::TimeZone;

    use super::*;

    #[test]
    fn the_full_date_uses_the_24_hour_clock() {
        let afternoon = Utc.with_ymd_and_hms(2026, 12, 28, 14, 5, 0).unwrap();
        assert_eq!(
            format_full_time(afternoon, Tz::UTC),
            "Dec 28, 2026 at 14:05"
        );
    }
}
