use pigeon_core::email_ast::{EmailBlock, InlineSpan};
use pigeon_core::markdown_mime::markdown_to_blocks;
use pigeon_core::model::{MessageId, ThreadId};
use url::Url;

use crate::webview::percent_decode;

const PREFIX: &str = "pigeon://thread/";
/// Mail can only link to web pages, so the parser that answers share with it drops every other
/// link. Nobody can own this address.
const STAND_IN: &str = "https://thread.pigeon.invalid/";

/// `pigeon://thread/<id>`, or `pigeon://thread/<id>?message=<id>` for one of its messages.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ThreadLink {
    pub(crate) thread_id: ThreadId,
    pub(crate) message_id: Option<MessageId>,
}

impl ThreadLink {
    pub(crate) fn parse(href: &str) -> Option<Self> {
        let url = Url::parse(href.trim()).ok()?;
        if !url.as_str().starts_with(PREFIX) {
            return None;
        }
        let id = percent_decode(url.path().strip_prefix('/')?);
        let mut query = url.query_pairs();
        Some(Self {
            thread_id: id.parse().ok()?,
            message_id: query
                .find(|(name, _)| name == "message")
                .and_then(|(_, id)| id.parse().ok()),
        })
    }

    pub(crate) fn address(thread_id: ThreadId) -> String {
        format!("{PREFIX}{thread_id}")
    }
}

/// The blocks of an answer, with its links to conversations.
pub(crate) fn answer_blocks(markdown: &str) -> Vec<EmailBlock> {
    let mut blocks = markdown_to_blocks(&markdown.replace(PREFIX, STAND_IN));
    let mut rest: Vec<&mut EmailBlock> = blocks.iter_mut().collect();
    while let Some(block) = rest.pop() {
        match block {
            EmailBlock::Heading { spans, .. } | EmailBlock::Paragraph { spans } => {
                spans.iter_mut().for_each(restore_span)
            }
            EmailBlock::List { items, .. } => rest.extend(items.iter_mut().flatten()),
            EmailBlock::Blockquote { blocks }
            | EmailBlock::Signature { blocks }
            | EmailBlock::CollapsedQuote { blocks, .. } => rest.extend(blocks),
            EmailBlock::CodeBlock { code, .. } => restore(code),
            EmailBlock::SimpleTable { headers, rows } => {
                let cells = headers.iter_mut().chain(rows.iter_mut().flatten());
                cells.for_each(restore);
            }
            EmailBlock::ActionButton { label, href } => {
                restore(label);
                restore(href);
            }
            EmailBlock::Divider | EmailBlock::Image { .. } => {}
        }
    }
    blocks
}

fn restore_span(span: &mut InlineSpan) {
    match span {
        InlineSpan::Text { text, .. } | InlineSpan::Code { text } => restore(text),
        InlineSpan::Link { text, href, .. } => {
            restore(text);
            restore(href);
        }
    }
}

fn restore(text: &mut String) {
    if text.contains(STAND_IN) {
        *text = text.replace(STAND_IN, PREFIX);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_part_of_an_answer_keeps_its_addresses() {
        let id = ThreadId::new_v7();
        let address = ThreadLink::address(id);
        let markdown = format!(
            "See [this]({address}) and `{address}`.\n\n- [Again]({address}?message={id})\n\n\
             ```\n{address}\n```\n\n| Mail |\n| --- |\n| `{address}` |"
        );
        let blocks = answer_blocks(&markdown);
        let shown = format!("{blocks:?}");
        assert!(!shown.contains(STAND_IN), "{shown}");
        assert_eq!(shown.matches(&address).count(), 5, "{shown}");
    }

    #[test]
    fn only_whole_addresses_of_conversations_count() {
        let id = ThreadId::new_v7();
        let message_id = MessageId::new_v7();
        let link = ThreadLink::parse(&format!("pigeon://thread/{id}?message={message_id}"));
        let expected = ThreadLink {
            thread_id: id,
            message_id: Some(message_id),
        };
        assert_eq!(link, Some(expected));
        for other in [
            format!("pigeon://user@thread/{id}"),
            format!("pigeon://thread:80/{id}"),
            format!("https://thread/{id}"),
            format!("pigeon:thread/{id}"),
            format!("pigeon://thread/{id}/"),
            "pigeon://thread/".to_string(),
        ] {
            assert_eq!(ThreadLink::parse(&other), None, "{other}");
        }
    }
}
