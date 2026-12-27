use std::collections::HashMap;
use std::sync::Arc;

use pigeon_core::email_ast::{EmailBlock, InlineSpan, OriginalHtml};
use pigeon_core::model::MessageId;

use crate::composer_draft::blocks_to_plain_text;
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
.gpui-heading { display: flex; align-items: baseline; gap: 12px; padding: 16px 20px 0; line-height: 20px; }
.gpui-sender { flex: 1; min-width: 0; overflow: hidden; text-overflow: ellipsis; white-space: nowrap; font-size: 13px; font-weight: 600; }
.gpui-time { flex: none; color: var(--gpui-note); font-size: 12px; font-variant-numeric: tabular-nums; }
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
    pub(crate) fn html(&self, generation: u64, picture_keys: &[String]) -> String {
        let letters = self.messages.iter().zip(picture_keys);
        let body = letters
            .map(|(message, key)| message.html(generation, key))
            .collect();
        let page = OriginalHtml {
            title: Some("Conversation".to_string()),
            css: CONVERSATION_STYLES.to_string(),
            body,
            ..OriginalHtml::default()
        };
        page_html(self.canvas(), true, &page)
    }
}

impl ConversationMessage {
    fn html(&self, generation: u64, picture_key: &str) -> String {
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
        // A shadow tree has no root element, so `:root` would match nothing there.
        let css = css.replace("</", "<\\/").replace(":root", "html");
        format!(
            "<section class=\"gpui-message\">\
<header class=\"gpui-heading\"><span class=\"gpui-sender\">{sender}</span> \
<time class=\"gpui-time\">{sent_at}</time></header>\
<div class=\"gpui-frame\"><div class=\"gpui-letter\"><template>\
<i data-gpui-images=\"{images}\"{html_attributes}></i><i{body_attributes}></i>\
<style>{LETTER_STYLES}</style><style>{css}</style>{body}\
</template></div></div></section>"
        )
    }
}

/// A message that came without HTML, for a page that shows messages of both kinds.
pub(crate) fn html_from_blocks(blocks: &[EmailBlock]) -> String {
    blocks.iter().map(block_html).collect()
}

fn block_html(block: &EmailBlock) -> String {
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
            format!("<blockquote>{}</blockquote>", html_from_blocks(blocks))
        }
        EmailBlock::Signature { blocks } => html_from_blocks(blocks),
        other => {
            let text = blocks_to_plain_text(std::slice::from_ref(other));
            paragraph(&escape_html_text(&text))
        }
    }
}

fn paragraph(html: &str) -> String {
    format!("<p style=\"white-space:pre-wrap\">{html}</p>")
}
