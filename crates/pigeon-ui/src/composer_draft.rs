use gpui::App;
use pigeon_core::email_ast::{EmailBlock, InlineSpan};
use pigeon_core::markdown_mime::{
    ComposeMode, QuotedReplyContext, build_reply_headers, build_reply_subject,
    compute_reply_recipients, strip_quoted_plain_body,
};
use pigeon_core::mime::{OutgoingAttachment, ParsedMimeMessage, parse_mime_message};
use pigeon_core::model::{Account, EmailAddress, Message, SignatureTemplate, normalize_message_id};

use crate::account_identity::{mailbox_text, visible_text};
use crate::bridge::{
    BackendError, ComposerDraftPayload, MailUiBackend, MessageDetail, ThreadDetail,
};
use crate::preferences::Preferences;
use crate::reader_body::{MAX_READER_NESTING_DEPTH, all_blocks, holds_blocks};
use crate::recipient_field::parse_recipient;
use crate::signatures::plain_form_at_end;
use crate::webview::{MailtoTarget, escape_html_text};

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
    plain_text_at_depth(blocks, 0)
}

fn plain_text_at_depth(blocks: &[EmailBlock], depth: usize) -> String {
    let shown: Vec<&EmailBlock> = if depth < MAX_READER_NESTING_DEPTH {
        blocks.iter().collect()
    } else {
        all_blocks(blocks)
            .filter(|block| !holds_blocks(block))
            .collect()
    };
    let paragraphs: Vec<String> = shown
        .into_iter()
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
                    format!("{marker} {}", plain_text_at_depth(item, depth + 1))
                })
                .collect::<Vec<_>>()
                .join("\n"),
            EmailBlock::Blockquote { blocks } => plain_text_at_depth(blocks, depth + 1)
                .lines()
                .map(|line| format!("> {line}"))
                .collect::<Vec<_>>()
                .join("\n"),
            EmailBlock::Signature { blocks } => plain_text_at_depth(blocks, depth + 1),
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

/// The account that new mail comes from.
pub(crate) fn default_sender<'a>(accounts: &'a [Account], cx: &App) -> Option<&'a Account> {
    let chosen = Preferences::global(cx).default_sender;
    accounts
        .iter()
        .find(|account| Some(account.id) == chosen)
        .or(accounts.first())
}

pub(crate) fn blank_draft(account: &Account, mode: ComposeMode, cx: &App) -> ComposerDraftPayload {
    let signature = Preferences::global(cx).resolve_signature_for(account, mode);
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
        markdown_body: signature_block(signature.as_ref()),
        html_body: None,
        signature_html: signature_html(signature.as_ref()),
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
    let receiver = Preferences::global(cx)
        .reply_from_receiving_account
        .then_some(thread.summary.account_id);
    let account = receiver
        .and_then(|id| accounts.iter().find(|account| account.id == id))
        .or_else(|| default_sender(accounts, cx))?;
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

    // A reply from another account cannot join a conversation in the mailbox of this one.
    let joins_thread = mode != ComposeMode::Forward && account.id == thread.summary.account_id;
    draft.thread_id = joins_thread.then_some(thread.summary.id);
    draft.to = to;
    draft.cc = cc;
    draft.subject = build_reply_subject(mode, &message.subject);
    draft.in_reply_to = in_reply_to;
    draft.references = references;
    draft.quoted_context = quoted_context(mode, parent);
    Some(draft)
}

/// A plain-text signature as it sits in the text of an empty message. One in HTML goes with the
/// message instead, because its tags have no place in the text.
pub(crate) fn signature_block(signature: Option<&SignatureTemplate>) -> String {
    signature
        .filter(|signature| !signature.is_html && !signature.is_empty())
        .map(|signature| format!("\n\n{}", signature.body.trim()))
        .unwrap_or_default()
}

pub(crate) fn signature_html(signature: Option<&SignatureTemplate>) -> Option<String> {
    signature
        .filter(|signature| signature.is_html)
        .map(SignatureTemplate::sanitized_html_body)
        .filter(|html| !html.is_empty())
}

/// The signature a message was written with. A draft from the Drafts folder has only the plain form
/// of an HTML signature in its text, which is taken out here and sent as HTML again.
pub(crate) fn signature_of_draft(
    draft: &mut ComposerDraftPayload,
    account: Option<&Account>,
    preferences: &Preferences,
) -> Option<SignatureTemplate> {
    let default =
        account.and_then(|account| preferences.resolve_signature_for(account, draft.mode));
    if let Some(html) = &draft.signature_html {
        let templates = default.iter().chain(&preferences.signature_templates);
        let known = templates
            .filter(|template| template.is_html)
            .find(|template| template.sanitized_html_body() == *html);
        return Some(
            known
                .cloned()
                .unwrap_or_else(|| SignatureTemplate::new("From this draft", html.clone(), true)),
        );
    }
    let candidates: Vec<SignatureTemplate> = default
        .into_iter()
        .chain(preferences.signature_templates.iter().cloned())
        .filter(|template| !template.is_empty())
        .collect();
    let in_text = candidates
        .iter()
        .find(|template| {
            !template.is_html
                && draft
                    .markdown_body
                    .ends_with(&signature_block(Some(template)))
        })
        .cloned();
    if in_text.is_some() || draft.draft_message_id.is_none() {
        return in_text;
    }
    let (template, range) = candidates.into_iter().find_map(|template| {
        let range = plain_form_at_end(&draft.markdown_body, &template)?;
        Some((template, range))
    })?;
    draft.markdown_body.truncate(range.start);
    draft.signature_html = signature_html(Some(&template));
    Some(template)
}

/// What a reply says about the message below it. Only the message itself knows who it went to, so
/// this is a part of the original here. A forwarded message gets its header when it is sent.
fn original_header(message: &Message) -> Vec<String> {
    let people = |label: &str, people: &[EmailAddress]| {
        let names: Vec<String> = people.iter().map(mailbox_text).collect();
        (!names.is_empty()).then(|| format!("{label}: {}", names.join(", ")))
    };
    let date = message.sent_at.format("%Y-%m-%d %H:%M UTC");
    [
        Some("-----Original Message-----".to_string()),
        people("From", &message.from),
        Some(format!("Date: {date}")),
        people("To", &message.to),
        people("Cc", &message.cc),
        Some(format!("Subject: {}", visible_text(&message.subject))),
    ]
    .into_iter()
    .flatten()
    .collect()
}

fn quoted_context(mode: ComposeMode, parent: &MessageDetail) -> Option<QuotedReplyContext> {
    let quote = bare_quote(parent)?;
    if mode == ComposeMode::Forward {
        return Some(quote);
    }
    let header = original_header(&parent.message);
    let html = quote.original_html.map(|html| {
        let lines: Vec<String> = header.iter().map(|line| escape_html_text(line)).collect();
        format!("<p>{}</p>{html}", lines.join("<br>"))
    });
    Some(QuotedReplyContext {
        original_plain: format!("{}\n\n{}", header.join("\n"), quote.original_plain),
        original_html: html,
        ..quote
    })
}

fn bare_quote(parent: &MessageDetail) -> Option<QuotedReplyContext> {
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

/// Rebuilds an editable draft from the newest one in a conversation.
pub fn draft_from_saved_message(
    thread: &ThreadDetail,
    backend: &dyn MailUiBackend,
) -> Result<Option<ComposerDraftPayload>, BackendError> {
    let mut messages = thread.messages.iter();
    let newest = messages.rfind(|detail| detail.message.is_draft);
    newest
        .map(|saved| draft_of_message(thread, saved, backend))
        .transpose()
}

/// Rebuilds an editable draft from `saved`, which is one of the messages of `thread`.
pub(crate) fn draft_of_message(
    thread: &ThreadDetail,
    saved: &MessageDetail,
    backend: &dyn MailUiBackend,
) -> Result<ComposerDraftPayload, BackendError> {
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
    Ok(ComposerDraftPayload {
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
        html_body: None,
        signature_html: None,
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
    })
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
    let Some(mut quote) = parent.and_then(|parent| quoted_context(mode, parent)) else {
        return (plain, None);
    };
    // Drafts of Pigeon 0.3.0 have no header above the original.
    let without_header = || {
        let quote = parent.and_then(bare_quote)?;
        strip_quoted_plain_body(mode, &plain, &quote)
    };
    match strip_quoted_plain_body(mode, &plain, &quote).or_else(without_header) {
        Some(body) => (body, Some(quote)),
        None => {
            quote.include_in_send = false;
            (plain, Some(quote))
        }
    }
}
