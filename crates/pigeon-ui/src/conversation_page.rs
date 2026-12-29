use std::collections::HashMap;
use std::sync::Arc;

use pigeon_core::email_ast::{EmailBlock, InlineSpan, OriginalHtml};
use pigeon_core::model::{EmailAddress, MessageId};

use crate::account_identity::visible_text;
use crate::composer_draft::blocks_to_plain_text;
use crate::reader::envelope::{HIDE_DETAILS, MessageEnvelope, SHOW_DETAILS, distinct_name};
use crate::reader_body::{MAX_READER_NESTING_DEPTH, all_blocks, holds_blocks};
use crate::remote_sources::{PictureOrigin, through_image_proxy};
use crate::theme::ThemeMode;
use crate::webview::{InlineCidResource, MessageCanvas, escape_html_text, page_html};

/// Every message of a conversation on one page, one below the other. `webview_conversation.js`
/// gives each of them a shadow tree, so the styles of one sender never reach the mail of another.
/// A `:host` rule still reaches the element that holds the shadow tree and beats the styles of
/// Pigeon there, so `.gpui-frame` outside of it is what keeps a message in its place.
#[derive(Debug, Clone)]
pub struct SandboxedConversation {
    pub messages: Vec<ConversationMessage>,
    /// One for each message, in the same order.
    pub envelopes: Vec<MessageEnvelope>,
    pub strips_link_tracking: bool,
    pub theme: ThemeMode,
    /// The page the user picked for this conversation.
    pub chosen_page: Option<ThemeMode>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConversationMessage {
    pub message_id: MessageId,
    pub sender: String,
    pub sent_at: String,
    pub page: Arc<OriginalHtml>,
    pub cid_resources: Arc<HashMap<String, InlineCidResource>>,
    pub remote_images_allowed: bool,
    pub is_dark_aware: bool,
}

const CONVERSATION_STYLES: &str = r#"
body { padding: 0 0 20px; }
.gpui-message + .gpui-message { border-top: 1px solid var(--gpui-border); }
.gpui-heading { display: flex; flex-wrap: wrap; align-items: baseline; gap: 0 12px; padding: 16px 20px 0; line-height: 20px; }
.gpui-sender { flex: 2 1 0; min-width: 0; max-width: max-content; overflow: hidden; text-overflow: ellipsis; white-space: nowrap; font-size: 13px; font-weight: 600; }
.gpui-address { flex: 1 1 0; min-width: 0; max-width: max-content; margin-left: -6px; overflow: hidden; text-overflow: ellipsis; white-space: nowrap; color: var(--gpui-note); font-size: 12px; }
.gpui-time { flex: none; margin-left: auto; color: var(--gpui-note); font-size: 12px; font-variant-numeric: tabular-nums; }
.gpui-envelope { flex: 0 0 100%; min-width: 0; color: var(--gpui-note); font-size: 12px; line-height: 18px; }
.gpui-envelope summary { display: flex; align-items: center; gap: 7px; width: fit-content; max-width: calc(100% + 6px); box-sizing: border-box; margin-left: -6px; padding: 2px 9px 2px 6px; border-radius: 4px; list-style: none; cursor: pointer; }
.gpui-envelope summary::-webkit-details-marker { display: none; }
.gpui-envelope summary::after { content: ""; flex: none; width: 4px; height: 4px; border: solid currentColor; border-width: 0 1.5px 1.5px 0; transform: rotate(-45deg); }
.gpui-envelope[open] summary::after { transform: translateY(-1px) rotate(45deg); }
.gpui-envelope summary:hover { background: color-mix(in srgb, currentColor 8%, transparent); color: var(--gpui-fg); }
.gpui-recipients { min-width: 0; overflow: hidden; text-overflow: ellipsis; white-space: nowrap; }
.gpui-envelope[open] .gpui-recipients { display: none; }
.gpui-envelope summary:empty::before { content: "SHOW_DETAILS"; }
.gpui-envelope[open] summary::before { content: "HIDE_DETAILS"; }
.gpui-envelope b { font-weight: 500; }
.gpui-fields bdi { display: inline-block; max-width: 100%; }
.gpui-fields bdi span { color: var(--gpui-note); }
.gpui-fields { display: grid; grid-template-columns: 56px minmax(0, 1fr); gap: 4px 12px; margin: 0; padding-top: 4px; }
.gpui-fields dt { font-weight: 500; }
.gpui-fields dd { margin: 0; color: var(--gpui-fg); overflow-wrap: anywhere; font-variant-numeric: tabular-nums; }
@media (prefers-reduced-motion: no-preference) { .gpui-envelope summary::after { transition: transform 120ms ease-out; } }
.gpui-frame { position: relative; isolation: isolate; contain: layout paint style; overflow-x: auto; }
"#;

/// Follows the styles that every page starts with, inside the shadow tree of a message.
const LETTER_STYLES: &str = r#"
:where(body) { min-height: 0; }
* { transition: none !important; }
"#;

impl SandboxedConversation {
    /// All messages share one page, so one that has only a light design decides for all of them.
    pub fn canvas(&self) -> MessageCanvas {
        let is_dark_aware = self.messages.iter().all(|message| message.is_dark_aware);
        MessageCanvas::new(self.chosen_page.unwrap_or(self.theme), is_dark_aware)
    }

    /// `picture_keys` has one key for each message. Only the page that Pigeon writes knows them, so
    /// a message whose pictures are blocked cannot use the permission of another one.
    #[cfg_attr(
        not(target_os = "macos"),
        expect(dead_code, reason = "only the web view of macOS shows pages")
    )]
    pub(crate) fn html(&self, generation: u64, picture_keys: &[String]) -> String {
        let letters = self.messages.iter().zip(&self.envelopes).zip(picture_keys);
        let body = letters
            .map(|((message, envelope), key)| message.html(envelope, generation, key))
            .collect();
        let page = OriginalHtml {
            title: Some("Conversation".to_string()),
            css: CONVERSATION_STYLES
                .replace("SHOW_DETAILS", SHOW_DETAILS)
                .replace("HIDE_DETAILS", HIDE_DETAILS),
            body,
            ..OriginalHtml::default()
        };
        page_html(self.canvas(), true, &page)
    }
}

impl ConversationMessage {
    fn html(&self, envelope: &MessageEnvelope, generation: u64, picture_key: &str) -> String {
        let OriginalHtml {
            css,
            html_attributes,
            body_attributes,
            body,
            ..
        } = through_image_proxy(
            &self.page,
            PictureOrigin {
                generation,
                message_key: Some(picture_key),
            },
        );
        let images = if self.remote_images_allowed {
            "allowed"
        } else {
            "blocked"
        };
        let (sender, sent_at) = (
            escape_html_text(&self.sender),
            escape_html_text(&self.sent_at),
        );
        let named = envelope
            .from
            .first()
            .filter(|it| distinct_name(it).is_some());
        let email = named.map_or_else(String::new, |address| {
            escape_html_text(&format!("<{}>", visible_text(&address.email)))
        });
        let envelope = envelope_html(envelope);
        // A shadow tree has no root element, so `:root` would match nothing there.
        let css = css.replace("</", "<\\/").replace(":root", "html");
        format!(
            "<section class=\"gpui-message\">\
<header class=\"gpui-heading\"><span class=\"gpui-sender\">{sender}</span> \
<span class=\"gpui-address\">{email}</span> <time class=\"gpui-time\">{sent_at}</time>{envelope}</header>\
<div class=\"gpui-frame\"><div class=\"gpui-letter\"><template>\
<i data-gpui-images=\"{images}\"{html_attributes}></i><i{body_attributes}></i>\
<style>{LETTER_STYLES}</style><style>{css}</style>{body}\
</template></div></div></section>"
        )
    }
}

/// `details` opens and closes without a script, which the page of a message may not run.
fn envelope_html(envelope: &MessageEnvelope) -> String {
    let recipients = envelope.recipients();
    let groups = recipients.iter().map(|field| {
        let names = escape_html_text(&field.preview());
        format!("<b>{}:</b> <bdi>{names}</bdi>", field.label)
    });
    let groups: Vec<String> = groups.collect();
    let summary = if groups.is_empty() {
        String::new()
    } else {
        format!(
            "<span class=\"gpui-recipients\">{}</span>",
            groups.join(" · ")
        )
    };
    let fields: String = envelope
        .people()
        .iter()
        .map(|field| {
            let last = field.people.len() - 1;
            let people = field.people.iter().enumerate();
            let people = people.map(|(index, it)| person_html(it, index < last));
            let people: Vec<String> = people.collect();
            format!("<dt>{}</dt><dd>{}</dd>", field.label, people.join(" "))
        })
        .collect();
    let date = escape_html_text(&envelope.date);
    format!(
        "<details class=\"gpui-envelope\">\
<summary>{summary}</summary>\
<dl class=\"gpui-fields\">{fields}<dt>Date</dt><dd>{date}</dd></dl></details>"
    )
}

fn person_html(address: &EmailAddress, has_next: bool) -> String {
    let email = escape_html_text(&visible_text(&address.email));
    let person = distinct_name(address).map_or_else(
        || email.clone(),
        |name| format!("{} <span>&lt;{email}&gt;</span>", escape_html_text(&name)),
    );
    let separator = if has_next { "," } else { "" };
    format!("<bdi>{person}{separator}</bdi>")
}

/// A message that came without HTML, for a page that shows messages of both kinds.
pub(crate) fn html_from_blocks(blocks: &[EmailBlock]) -> String {
    html_at_depth(blocks, 0)
}

fn html_at_depth(blocks: &[EmailBlock], depth: usize) -> String {
    if depth < MAX_READER_NESTING_DEPTH {
        return blocks
            .iter()
            .map(|block| block_html(block, depth))
            .collect();
    }
    all_blocks(blocks)
        .filter(|block| !holds_blocks(block))
        .map(|block| block_html(block, depth))
        .collect()
}

fn block_html(block: &EmailBlock, depth: usize) -> String {
    match block {
        EmailBlock::Heading { spans, .. } | EmailBlock::Paragraph { spans } => paragraph(
            &spans
                .iter()
                .map(|span| match span {
                    InlineSpan::Text { text, .. } | InlineSpan::Code { text } => {
                        escape_html_text(text)
                    }
                    InlineSpan::Link { text, href, .. } => format!(
                        "<a href=\"{}\">{}</a>",
                        escape_html_text(href),
                        escape_html_text(text)
                    ),
                })
                .collect::<String>(),
        ),
        EmailBlock::Blockquote { blocks } | EmailBlock::CollapsedQuote { blocks, .. } => {
            format!(
                "<blockquote>{}</blockquote>",
                html_at_depth(blocks, depth + 1)
            )
        }
        EmailBlock::Signature { blocks } => html_at_depth(blocks, depth + 1),
        other => {
            let text = blocks_to_plain_text(std::slice::from_ref(other));
            paragraph(&escape_html_text(&text))
        }
    }
}

fn paragraph(html: &str) -> String {
    format!("<p style=\"white-space:pre-wrap\">{html}</p>")
}
