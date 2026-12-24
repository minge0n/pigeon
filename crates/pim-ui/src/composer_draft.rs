use gpui::App;
use pim_core::email_ast::{EmailBlock, InlineSpan};
use pim_core::markdown_mime::{
    ComposeMode, QuotedReplyContext, build_reply_headers, build_reply_subject,
    compute_reply_recipients, strip_quoted_plain_body,
};
use pim_core::mime::{OutgoingAttachment, ParsedMimeMessage, parse_mime_message};
use pim_core::model::{Account, AccountId, EmailAddress, normalize_message_id};

use crate::bridge::{
    BackendError, ComposerDraftPayload, MailUiBackend, MessageDetail, ThreadDetail,
};
use crate::preferences::Preferences;
use crate::recipient_field::parse_recipient;
use crate::webview::MailtoTarget;

fn spans_text(spans: &[InlineSpan]) -> String {
    spans
        .iter()
        .map(|span| match span {
            InlineSpan::Text { text, .. }
            | InlineSpan::Link { text, .. }
            | InlineSpan::Code { text } => text.as_str(),
        })
        .collect()
}

pub fn blocks_to_plain_text(blocks: &[EmailBlock]) -> String {
    let paragraphs: Vec<String> = blocks
        .iter()
        .map(|block| match block {
            EmailBlock::Heading { spans, .. } | EmailBlock::Paragraph { spans } => {
                spans_text(spans)
            }
            EmailBlock::List { ordered, items } => items
                .iter()
                .enumerate()
                .map(|(index, item)| {
                    let marker = if *ordered {
                        format!("{}.", index + 1)
                    } else {
                        "-".to_string()
                    };
                    format!("{marker} {}", blocks_to_plain_text(item))
                })
                .collect::<Vec<_>>()
                .join("\n"),
            EmailBlock::Blockquote { blocks } => blocks_to_plain_text(blocks)
                .lines()
                .map(|line| format!("> {line}"))
                .collect::<Vec<_>>()
                .join("\n"),
            EmailBlock::Signature { blocks } => blocks_to_plain_text(blocks),
            EmailBlock::CodeBlock { language, code } => format!(
                "```{}\n{}\n```",
                language.as_deref().unwrap_or_default(),
                code.trim_end()
            ),
            EmailBlock::Divider => "---".to_string(),
            EmailBlock::Image { alt, .. } => alt.clone().unwrap_or_default(),
            EmailBlock::SimpleTable { headers, rows } => std::iter::once(headers)
                .filter(|headers| !headers.is_empty())
                .chain(rows)
                .map(|row| row.join(" | "))
                .collect::<Vec<_>>()
                .join("\n"),
            EmailBlock::ActionButton { label, href } => format!("{label}: {href}"),
            EmailBlock::CollapsedQuote { .. } => String::new(),
        })
        .filter(|text| !text.trim().is_empty())
        .collect();
    paragraphs.join("\n\n")
}

pub(crate) fn blank_draft(account: &Account, mode: ComposeMode, cx: &App) -> ComposerDraftPayload {
    ComposerDraftPayload {
        account_id: account.id,
        draft_message_id: None,
        thread_id: None,
        mode,
        to: Vec::new(),
        cc: Vec::new(),
        bcc: Vec::new(),
        subject: String::new(),
        in_reply_to: None,
        references: Vec::new(),
        markdown_body: signature_block(account.id, cx),
        quoted_context: None,
        attachments: Vec::new(),
    }
}

pub(crate) fn response_draft(
    accounts: &[Account],
    mode: ComposeMode,
    thread: &ThreadDetail,
    parent: Option<&MessageDetail>,
    cx: &App,
) -> Option<ComposerDraftPayload> {
    let account = accounts
        .iter()
        .find(|account| account.id == thread.summary.account_id)
        .or(accounts.first())?;
    let mut draft = blank_draft(account, mode, cx);
    let Some(parent) = parent else {
        return Some(draft);
    };
    let message = &parent.message;
    let (to, cc) = compute_reply_recipients(
        mode,
        &account.primary_email,
        &message.from,
        &message.reply_to,
        &message.to,
        &message.cc,
    );
    let (in_reply_to, references) =
        build_reply_headers(mode, message.rfc_message_id.as_deref(), &message.references);

    draft.thread_id = (mode != ComposeMode::Forward).then_some(thread.summary.id);
    draft.to = to;
    draft.cc = cc;
    draft.subject = build_reply_subject(mode, &message.subject);
    draft.in_reply_to = in_reply_to;
    draft.references = references;
    draft.quoted_context = quoted_context(parent);
    Some(draft)
}

/// The signature as it sits below an empty message.
pub(crate) fn signature_block(account_id: AccountId, cx: &App) -> String {
    Preferences::global(cx)
        .signature_for(account_id)
        .map(|signature| format!("\n\n{}", signature.trim()))
        .unwrap_or_default()
}

fn quoted_context(parent: &MessageDetail) -> Option<QuotedReplyContext> {
    let message = &parent.message;
    Some(QuotedReplyContext {
        sender: message.from.first()?.clone(),
        sent_at: Some(message.sent_at),
        original_subject: message.subject.clone(),
        original_plain: blocks_to_plain_text(&parent.ast.blocks),
        original_html: parent.ast.sanitized_html.clone(),
        include_in_send: true,
    })
}

pub(crate) fn mailto_draft(
    account: &Account,
    target: MailtoTarget,
    cx: &App,
) -> ComposerDraftPayload {
    let addresses = |list: Vec<String>| -> Vec<EmailAddress> {
        list.iter()
            .filter_map(|text| parse_recipient(text))
            .collect()
    };
    let blank = blank_draft(account, ComposeMode::New, cx);
    ComposerDraftPayload {
        to: addresses(target.to),
        cc: addresses(target.cc),
        bcc: addresses(target.bcc),
        subject: target.subject.unwrap_or_default(),
        markdown_body: format!("{}{}", target.body.unwrap_or_default(), blank.markdown_body),
        ..blank
    }
}

/// Rebuilds an editable draft from a saved message in the Drafts folder.
pub fn draft_from_saved_message(
    thread: &ThreadDetail,
    backend: &dyn MailUiBackend,
) -> Result<Option<ComposerDraftPayload>, BackendError> {
    let Some(saved) = thread
        .messages
        .iter()
        .rfind(|detail| detail.message.is_draft)
    else {
        return Ok(None);
    };
    let message = &saved.message;
    let raw = backend.load_raw_message(message.id)?;
    let source = parse_mime_message(&raw).map_err(|err| BackendError::Failed(err.to_string()))?;

    let parent = source.in_reply_to.as_ref().and_then(|parent_id| {
        thread.messages.iter().find(|detail| {
            let rfc_id = detail.message.rfc_message_id.as_deref();
            rfc_id.and_then(normalize_message_id).as_ref() == Some(parent_id)
        })
    });
    let mode = if source.in_reply_to.is_some() {
        ComposeMode::Reply
    } else {
        ComposeMode::New
    };
    let (markdown_body, quoted_context) = split_saved_body(mode, &source, saved, parent);
    Ok(Some(ComposerDraftPayload {
        account_id: message.account_id,
        draft_message_id: Some(message.id),
        thread_id: Some(message.thread_id),
        mode,
        to: message.to.clone(),
        cc: message.cc.clone(),
        bcc: message.bcc.clone(),
        subject: message.subject.clone(),
        in_reply_to: source.in_reply_to,
        references: source.references,
        markdown_body,
        quoted_context,
        attachments: source
            .attachments
            .into_iter()
            .filter(|attachment| !attachment.is_inline)
            .map(|attachment| OutgoingAttachment {
                filename: attachment.filename,
                mime_type: attachment.mime_type,
                bytes: attachment.bytes,
            })
            .collect(),
    }))
}

/// The plain-text part of a Pigeon draft is the Markdown the user typed, with the quote below it.
/// Splitting the two brings back the original HTML quote and the switch that leaves it out.
fn split_saved_body(
    mode: ComposeMode,
    source: &ParsedMimeMessage,
    saved: &MessageDetail,
    parent: Option<&MessageDetail>,
) -> (String, Option<QuotedReplyContext>) {
    let plain = match &source.text_plain {
        Some(plain) => plain.replace("\r\n", "\n").trim_end().to_string(),
        None => blocks_to_plain_text(&saved.ast.blocks),
    };
    let Some(mut quote) = parent.and_then(quoted_context) else {
        return (plain, None);
    };
    match strip_quoted_plain_body(mode, &plain, &quote) {
        Some(body) => (body, Some(quote)),
        None => {
            quote.include_in_send = false;
            (plain, Some(quote))
        }
    }
}
