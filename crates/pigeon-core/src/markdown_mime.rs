use std::collections::HashSet;
use std::fmt::Write as _;

use chrono::{DateTime, Utc};
use pulldown_cmark::{CodeBlockKind, Event, HeadingLevel, Options, Parser, Tag, TagEnd};
use serde::{Deserialize, Serialize};
use url::Url;

use crate::email_ast::{
    EmailBlock, EmailBodyInput, build_email_ast, html_to_plain_text, sanitize_html_fragment,
};
use crate::error::PimCoreError;
use crate::mime::{
    OutgoingAttachment, OutgoingInlineResource, OutgoingMessageDraft, build_rfc5322_message,
    generate_rfc_message_id,
};
use crate::model::{
    EmailAddress, normalize_filename_nfc, normalize_message_id, normalize_text_nfc,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ComposeMode {
    #[default]
    New,
    Reply,
    ReplyAll,
    Forward,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuotedReplyContext {
    pub sender: EmailAddress,
    pub sent_at: Option<DateTime<Utc>>,
    pub original_subject: String,
    pub original_plain: String,
    pub original_html: Option<String>,
    pub include_in_send: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MarkdownComposeRequest {
    pub mode: ComposeMode,
    pub message_id: Option<String>,
    pub from: EmailAddress,
    pub to: Vec<EmailAddress>,
    pub cc: Vec<EmailAddress>,
    pub bcc: Vec<EmailAddress>,
    pub reply_to: Vec<EmailAddress>,
    pub subject: String,
    pub date: Option<DateTime<Utc>>,
    pub in_reply_to: Option<String>,
    pub references: Vec<String>,
    pub markdown_body: String,
    pub html_body: Option<String>,
    pub signature_html: Option<String>,
    pub quoted_context: Option<QuotedReplyContext>,
    pub inline_resources: Vec<OutgoingInlineResource>,
    pub attachments: Vec<OutgoingAttachment>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompiledMimeEmail {
    pub rfc_message_id: String,
    pub in_reply_to: Option<String>,
    pub references: Vec<String>,
    pub text_plain: String,
    pub text_html: String,
    pub raw_rfc5322: Vec<u8>,
}

pub fn build_reply_headers(
    mode: ComposeMode,
    parent_message_id: Option<&str>,
    parent_references: &[String],
) -> (Option<String>, Vec<String>) {
    if matches!(mode, ComposeMode::New | ComposeMode::Forward) {
        return (None, Vec::new());
    }

    let in_reply_to = parent_message_id.and_then(normalize_message_id);
    let mut references = Vec::new();
    let mut seen = HashSet::new();

    for reference in parent_references {
        if let Some(norm) = normalize_message_id(reference)
            && seen.insert(norm.clone())
        {
            references.push(norm);
        }
    }

    if let Some(reply_id) = &in_reply_to
        && seen.insert(reply_id.clone())
    {
        references.push(reply_id.clone());
    }

    (in_reply_to, references)
}

pub fn build_reply_subject(mode: ComposeMode, original_subject: &str) -> String {
    let normalized = normalize_text_nfc(original_subject);
    let trimmed = normalized.trim();
    match mode {
        ComposeMode::New => trimmed.to_string(),
        ComposeMode::Reply | ComposeMode::ReplyAll => {
            let lower = trimmed.to_ascii_lowercase();
            if lower.starts_with("re:") || trimmed.starts_with("답장:") {
                trimmed.to_string()
            } else if trimmed.is_empty() {
                "Re:".to_string()
            } else {
                format!("Re: {trimmed}")
            }
        }
        ComposeMode::Forward => {
            let lower = trimmed.to_ascii_lowercase();
            if lower.starts_with("fwd:") || lower.starts_with("fw:") || trimmed.starts_with("전달:")
            {
                trimmed.to_string()
            } else if trimmed.is_empty() {
                "Fwd:".to_string()
            } else {
                format!("Fwd: {trimmed}")
            }
        }
    }
}

pub fn compute_reply_recipients(
    mode: ComposeMode,
    self_email: &str,
    parent_from: &[EmailAddress],
    parent_reply_to: &[EmailAddress],
    parent_to: &[EmailAddress],
    parent_cc: &[EmailAddress],
) -> (Vec<EmailAddress>, Vec<EmailAddress>) {
    if matches!(mode, ComposeMode::New | ComposeMode::Forward) {
        return (Vec::new(), Vec::new());
    }

    let self_norm = self_email.trim().to_ascii_lowercase();
    let primary_source = if !parent_reply_to.is_empty() {
        parent_reply_to
    } else {
        parent_from
    };

    let mut seen_to = HashSet::new();
    let mut to = Vec::new();
    for addr in primary_source {
        let norm = addr.normalized_email();
        if !norm.is_empty() && norm != self_norm && seen_to.insert(norm) {
            to.push(addr.clone());
        }
    }

    if to.is_empty() {
        for addr in parent_to {
            let norm = addr.normalized_email();
            if !norm.is_empty() && norm != self_norm && seen_to.insert(norm) {
                to.push(addr.clone());
            }
        }
    }

    if to.is_empty() {
        for addr in primary_source {
            let norm = addr.normalized_email();
            if !norm.is_empty() && seen_to.insert(norm) {
                to.push(addr.clone());
            }
        }
    }

    if mode == ComposeMode::Reply {
        return (to, Vec::new());
    }

    let mut seen_all = seen_to;
    if !self_norm.is_empty() {
        seen_all.insert(self_norm);
    }

    let mut cc = Vec::new();
    for addr in parent_to.iter().chain(parent_cc.iter()) {
        let norm = addr.normalized_email();
        if !norm.is_empty() && seen_all.insert(norm) {
            cc.push(addr.clone());
        }
    }

    (to, cc)
}

pub fn compile_markdown_to_mime(
    req: &MarkdownComposeRequest,
) -> Result<CompiledMimeEmail, PimCoreError> {
    if req.from.email.trim().is_empty() {
        return Err(PimCoreError::MimeBuildFailed(
            "sender email address is required".to_string(),
        ));
    }

    let domain = req
        .from
        .email
        .split_once('@')
        .map(|(_, d)| d)
        .unwrap_or("local");
    let rfc_message_id = req
        .message_id
        .as_deref()
        .and_then(normalize_message_id)
        .unwrap_or_else(|| generate_rfc_message_id(domain));

    let in_reply_to = req.in_reply_to.as_deref().and_then(normalize_message_id);
    let mut references = Vec::new();
    let mut seen_refs = HashSet::new();
    for reference in &req.references {
        if let Some(norm) = normalize_message_id(reference)
            && seen_refs.insert(norm.clone())
        {
            references.push(norm);
        }
    }
    if let Some(reply_id) = &in_reply_to
        && seen_refs.insert(reply_id.clone())
    {
        references.push(reply_id.clone());
    }

    let reply_recipients = OriginalRecipients {
        to: (!req.from.email.trim().is_empty()).then_some(&req.from),
        cc: &req.cc,
    };
    let text_plain = build_plain_body(
        req.mode,
        &req.markdown_body,
        req.html_body.as_deref(),
        req.signature_html.as_deref(),
        req.quoted_context.as_ref(),
        reply_recipients,
    );
    let text_html = build_html_body(
        req.mode,
        &req.markdown_body,
        req.html_body.as_deref(),
        req.signature_html.as_deref(),
        req.quoted_context.as_ref(),
        reply_recipients,
    );

    let normalized_attachments: Vec<OutgoingAttachment> = req
        .attachments
        .iter()
        .map(|att| OutgoingAttachment {
            filename: normalize_filename_nfc(&att.filename),
            mime_type: att.mime_type.clone(),
            bytes: att.bytes.clone(),
        })
        .collect();

    let draft = OutgoingMessageDraft {
        message_id: Some(rfc_message_id.clone()),
        in_reply_to: in_reply_to.clone(),
        references: references.clone(),
        from: req.from.with_nfc_name(),
        to: req.to.iter().map(EmailAddress::with_nfc_name).collect(),
        cc: req.cc.iter().map(EmailAddress::with_nfc_name).collect(),
        bcc: req.bcc.iter().map(EmailAddress::with_nfc_name).collect(),
        reply_to: req
            .reply_to
            .iter()
            .map(EmailAddress::with_nfc_name)
            .collect(),
        subject: normalize_text_nfc(&req.subject),
        date: req.date,
        text_plain: text_plain.clone(),
        text_html: Some(text_html.clone()),
        inline_resources: req.inline_resources.clone(),
        attachments: normalized_attachments,
        calendar_part: None,
    };

    let raw_rfc5322 = build_rfc5322_message(&draft)?;

    Ok(CompiledMimeEmail {
        rfc_message_id,
        in_reply_to,
        references,
        text_plain,
        text_html,
        raw_rfc5322,
    })
}

/// Lays out Markdown that is shown in the app and never sent.
pub fn markdown_to_blocks(markdown: &str) -> Vec<EmailBlock> {
    let mut html = String::new();
    render_markdown_inline_html(markdown, &mut html);
    build_email_ast(&EmailBodyInput {
        html: Some(&html),
        plain_text: None,
        known_cids: &Default::default(),
        calendar_banner: None,
    })
    .blocks
}

#[derive(Clone, Copy, Default)]
struct OriginalRecipients<'a> {
    to: Option<&'a EmailAddress>,
    cc: &'a [EmailAddress],
}

/// Takes the quote that [`compile_markdown_to_mime`] added back off a plain-text body. `None`
/// means the body does not end with that quote.
pub fn strip_quoted_plain_body(
    mode: ComposeMode,
    text_plain: &str,
    quoted: &QuotedReplyContext,
) -> Option<String> {
    let included = QuotedReplyContext {
        include_in_send: true,
        ..quoted.clone()
    };
    let body = normalize_text_nfc(text_plain).replace("\r\n", "\n");
    let trimmed_body = body.trim_end();

    let quote = build_plain_body(
        mode,
        "",
        None,
        None,
        Some(&included),
        OriginalRecipients::default(),
    );
    if let Some(stripped) = trimmed_body.strip_suffix(quote.trim_end()) {
        return Some(stripped.trim_end().to_string());
    }

    if mode != ComposeMode::Forward {
        if let Some(stripped) = strip_original_message_reply_suffix(trimmed_body, &included) {
            return Some(stripped);
        }
        let legacy = build_legacy_reply_quote(&included);
        if let Some(stripped) = trimmed_body.strip_suffix(legacy.trim_end()) {
            return Some(stripped.trim_end().to_string());
        }
    }

    None
}

fn strip_original_message_reply_suffix(
    trimmed_body: &str,
    ctx: &QuotedReplyContext,
) -> Option<String> {
    let quoted_lines = normalize_text_nfc(&quote_plain_lines(&ctx.original_plain));
    let before_body = if quoted_lines.is_empty() {
        trimmed_body
    } else {
        let suffix = format!("\n\n{quoted_lines}");
        trimmed_body.strip_suffix(&suffix)?
    };

    let marker = "-----Original Message-----";
    let marker_pos = before_body.rfind(marker)?;
    if marker_pos > 0 && !before_body[..marker_pos].ends_with('\n') {
        return None;
    }
    let header_block = &before_body[marker_pos..];
    let mut lines = header_block.lines();
    if lines.next()?.trim() != marker {
        return None;
    }

    let expected_from =
        normalize_text_nfc(&format!("From: {}", format_sender_attribution(&ctx.sender)));
    let expected_date = format!(
        "Date: {}",
        ctx.sent_at
            .map(|dt| dt.format("%Y-%m-%d %H:%M UTC").to_string())
            .unwrap_or_else(|| "earlier".to_string())
    );
    let expected_subject = normalize_text_nfc(&format!("Subject: {}", ctx.original_subject));

    if lines.next()? != expected_from || lines.next()? != expected_date {
        return None;
    }

    let mut remaining: Vec<&str> = lines.collect();
    if remaining
        .first()
        .is_some_and(|line| line.starts_with("To: "))
    {
        remaining.remove(0);
    }
    if remaining
        .first()
        .is_some_and(|line| line.starts_with("Cc: "))
    {
        remaining.remove(0);
    }
    if remaining.as_slice() != [expected_subject.as_str()] {
        return None;
    }

    Some(before_body[..marker_pos].trim_end().to_string())
}

fn build_legacy_reply_quote(ctx: &QuotedReplyContext) -> String {
    let sender_display = format_sender_attribution(&ctx.sender);
    let date_display = ctx
        .sent_at
        .map(|dt| dt.format("%Y-%m-%d %H:%M UTC").to_string())
        .unwrap_or_else(|| "earlier".to_string());
    let quoted_lines = quote_plain_lines(&ctx.original_plain);
    normalize_text_nfc(&format!(
        "On {date_display}, {sender_display} wrote:\n{quoted_lines}"
    ))
}

fn quote_plain_lines(original_plain: &str) -> String {
    let mut out = String::new();
    for line in original_plain.trim_end().lines() {
        if line.is_empty() {
            out.push_str(">\n");
        } else {
            let _ = writeln!(out, "> {line}");
        }
    }
    if out.ends_with('\n') {
        out.pop();
    }
    out
}

fn has_leading_original_message_metadata(text: &str) -> bool {
    let mut non_empty_lines = text
        .lines()
        .map(|line| line.trim_start_matches(['>', ' ', '\t']).trim())
        .filter(|line| !line.is_empty())
        .take(8);

    let Some(first) = non_empty_lines.next() else {
        return false;
    };
    let first_lower = first.to_ascii_lowercase();
    if first_lower.starts_with("-----original message-----")
        || first_lower.starts_with("---------- forwarded message ----------")
        || first.starts_with("-----원본 메시지-----")
    {
        return true;
    }

    let mut has_from = first_lower.starts_with("from:") || first.starts_with("보낸 사람:");
    let mut has_subject_or_date = first_lower.starts_with("subject:")
        || first_lower.starts_with("date:")
        || first_lower.starts_with("sent:")
        || first.starts_with("제목:")
        || first.starts_with("보낸 날짜:");
    for line in non_empty_lines.take(5) {
        let lower = line.to_ascii_lowercase();
        if lower.starts_with("from:") || line.starts_with("보낸 사람:") {
            has_from = true;
        }
        if lower.starts_with("subject:")
            || lower.starts_with("date:")
            || lower.starts_with("sent:")
            || line.starts_with("제목:")
            || line.starts_with("보낸 날짜:")
        {
            has_subject_or_date = true;
        }
    }
    has_from && has_subject_or_date
}

fn build_plain_body(
    mode: ComposeMode,
    markdown_body: &str,
    html_body: Option<&str>,
    signature_html: Option<&str>,
    quoted: Option<&QuotedReplyContext>,
    recipients: OriginalRecipients<'_>,
) -> String {
    let mut out = if markdown_body.trim().is_empty()
        && let Some(raw_html) = html_body.filter(|h| !h.trim().is_empty())
    {
        html_to_plain_text(raw_html)
    } else {
        markdown_body.trim_end().to_string()
    };

    if let Some(sig_html) = signature_html.filter(|s| !s.trim().is_empty()) {
        let plain_sig = html_to_plain_text(sig_html);
        if !plain_sig.is_empty() {
            if !out.is_empty() {
                out.push_str("\n\n");
            }
            if !plain_sig.starts_with("--") {
                out.push_str("-- \n");
            }
            out.push_str(&plain_sig);
        }
    }

    if let Some(ctx) = quoted
        && ctx.include_in_send
    {
        if !out.is_empty() {
            out.push_str("\n\n");
        }
        let sender_display = format_sender_attribution(&ctx.sender);
        let date_display = ctx
            .sent_at
            .map(|dt| dt.format("%Y-%m-%d %H:%M UTC").to_string())
            .unwrap_or_else(|| "earlier".to_string());

        if mode == ComposeMode::Forward {
            let _ = write!(
                out,
                "---------- Forwarded message ----------\nFrom: {sender_display}\nDate: {date_display}\nSubject: {}\n\n{}",
                ctx.original_subject,
                ctx.original_plain.trim_end()
            );
        } else {
            if !has_leading_original_message_metadata(&ctx.original_plain) {
                let _ = writeln!(out, "-----Original Message-----");
                let _ = writeln!(out, "From: {sender_display}");
                let _ = writeln!(out, "Date: {date_display}");
                if let Some(to_addr) = recipients.to {
                    let _ = writeln!(out, "To: {}", format_sender_attribution(to_addr));
                }
                if !recipients.cc.is_empty() {
                    let cc_list = format_address_list(recipients.cc);
                    if !cc_list.is_empty() {
                        let _ = writeln!(out, "Cc: {cc_list}");
                    }
                }
                let _ = write!(out, "Subject: {}", ctx.original_subject);
                let quoted_lines = quote_plain_lines(&ctx.original_plain);
                if !quoted_lines.is_empty() {
                    out.push_str("\n\n");
                    out.push_str(&quoted_lines);
                }
            } else {
                out.push_str(&quote_plain_lines(&ctx.original_plain));
            }
        }
    }

    normalize_text_nfc(&out)
}

fn build_html_body(
    mode: ComposeMode,
    markdown_body: &str,
    html_body: Option<&str>,
    signature_html: Option<&str>,
    quoted: Option<&QuotedReplyContext>,
    recipients: OriginalRecipients<'_>,
) -> String {
    let mut out = String::from(
        "<div style=\"font-family:-apple-system,BlinkMacSystemFont,'Segoe UI',Roboto,'Apple SD Gothic Neo','Malgun Gothic',sans-serif;font-size:14px;line-height:1.55;color:#1f2937;\">",
    );
    if let Some(raw_html) = html_body.filter(|h| !h.trim().is_empty()) {
        out.push_str(&sanitize_html_fragment(raw_html));
    } else {
        render_markdown_inline_html(markdown_body, &mut out);
    }

    if let Some(sig_html) = signature_html.filter(|s| !s.trim().is_empty()) {
        let clean_sig = sanitize_html_fragment(sig_html);
        if !clean_sig.is_empty() {
            out.push_str("<div class=\"pigeon-signature\" style=\"margin-top:16px;\">");
            out.push_str(&clean_sig);
            out.push_str("</div>");
        }
    }

    if let Some(ctx) = quoted
        && ctx.include_in_send
    {
        let sender_display = escape_html(&format_sender_attribution(&ctx.sender));
        let date_display = escape_html(
            &ctx.sent_at
                .map(|dt| dt.format("%Y-%m-%d %H:%M UTC").to_string())
                .unwrap_or_else(|| "earlier".to_string()),
        );
        let subj = escape_html(&ctx.original_subject);

        out.push_str(
            "<div class=\"gmail_quote\" style=\"margin-top:16px;padding-left:12px;border-left:2px solid #cbd5e1;color:#475569;\">",
        );
        if mode == ComposeMode::Forward {
            let _ = write!(
                out,
                "<div style=\"margin-bottom:8px;font-size:12px;color:#64748b;\"><strong>Forwarded message</strong><br>From: {sender_display}<br>Date: {date_display}<br>Subject: {subj}</div>"
            );
        } else {
            let dedup_source = ctx
                .original_html
                .as_deref()
                .filter(|h| !h.trim().is_empty())
                .map(html_to_plain_text);
            let already_headed = has_leading_original_message_metadata(
                dedup_source.as_deref().unwrap_or(&ctx.original_plain),
            );
            if !already_headed {
                let mut header = format!(
                    "<div style=\"margin-bottom:8px;font-size:12px;color:#64748b;\"><strong>-----Original Message-----</strong><br>From: {sender_display}<br>Date: {date_display}"
                );
                if let Some(to_addr) = recipients.to {
                    let to_display = escape_html(&format_sender_attribution(to_addr));
                    let _ = write!(header, "<br>To: {to_display}");
                }
                if !recipients.cc.is_empty() {
                    let cc_list = format_address_list(recipients.cc);
                    if !cc_list.is_empty() {
                        let _ = write!(header, "<br>Cc: {}", escape_html(&cc_list));
                    }
                }
                let _ = write!(header, "<br>Subject: {subj}</div>");
                out.push_str(&header);
            }
        }

        if let Some(raw_html) = &ctx.original_html
            && !raw_html.trim().is_empty()
        {
            let sanitized = ammonia::Builder::default()
                .url_schemes(HashSet::from(["http", "https", "mailto", "cid"]))
                .clean(raw_html)
                .to_string();
            out.push_str("<blockquote style=\"margin:0;padding:0;\">");
            out.push_str(&sanitized);
            out.push_str("</blockquote>");
        } else {
            out.push_str("<blockquote style=\"margin:0;padding:0;\">");
            for para in ctx.original_plain.trim().split("\n\n") {
                out.push_str("<p style=\"margin:0 0 8px 0;\">");
                for (idx, line) in para.lines().enumerate() {
                    if idx > 0 {
                        out.push_str("<br>");
                    }
                    out.push_str(&escape_html(line));
                }
                out.push_str("</p>");
            }
            out.push_str("</blockquote>");
        }
        out.push_str("</div>");
    }

    out.push_str("</div>");
    normalize_text_nfc(&out)
}

fn render_markdown_inline_html(markdown: &str, out: &mut String) {
    let options =
        Options::ENABLE_TABLES | Options::ENABLE_STRIKETHROUGH | Options::ENABLE_TASKLISTS;
    let parser = Parser::new_ext(markdown, options);

    let mut in_table_head = false;
    let mut open_link_stack: Vec<bool> = Vec::new();
    let mut in_image = false;
    let mut image_src: Option<String> = None;
    let mut image_alt = String::new();

    for event in parser {
        if in_image {
            match event {
                Event::Text(text) | Event::Code(text) => image_alt.push_str(&text),
                Event::End(TagEnd::Image) => {
                    if let Some(src) = image_src.take() {
                        let _ = write!(
                            out,
                            "<img src=\"{}\" alt=\"{}\" style=\"max-width:100%;height:auto;border-radius:4px;\">",
                            escape_attr(&src),
                            escape_attr(&image_alt),
                        );
                    }
                    image_alt.clear();
                    in_image = false;
                }
                _ => {}
            }
            continue;
        }

        match event {
            Event::Start(tag) => match tag {
                Tag::Paragraph => out.push_str("<p style=\"margin:0 0 12px 0;\">"),
                Tag::Heading { level, .. } => {
                    let (tag_name, size) = match level {
                        HeadingLevel::H1 => ("h1", "20px"),
                        HeadingLevel::H2 => ("h2", "17px"),
                        HeadingLevel::H3 => ("h3", "15px"),
                        HeadingLevel::H4 => ("h4", "14px"),
                        HeadingLevel::H5 => ("h5", "13px"),
                        HeadingLevel::H6 => ("h6", "12px"),
                    };
                    let _ = write!(
                        out,
                        "<{tag_name} style=\"margin:16px 0 8px 0;font-size:{size};font-weight:600;line-height:1.3;\">"
                    );
                }
                Tag::BlockQuote(_) => out.push_str(
                    "<blockquote style=\"margin:0 0 12px 0;padding:4px 12px;border-left:3px solid #cbd5e1;color:#475569;\">",
                ),
                Tag::CodeBlock(kind) => {
                    let lang_attr = match kind {
                        CodeBlockKind::Fenced(lang) if !lang.trim().is_empty() => {
                            format!(" data-lang=\"{}\"", escape_attr(lang.trim()))
                        }
                        _ => String::new(),
                    };
                    let _ = write!(
                        out,
                        "<pre{lang_attr} style=\"margin:0 0 12px 0;padding:10px 12px;background:#f1f5f9;border-radius:6px;overflow-x:auto;font-family:ui-monospace,SFMono-Regular,Menlo,monospace;font-size:12.5px;line-height:1.45;\"><code>"
                    );
                }
                Tag::List(None) => {
                    out.push_str("<ul style=\"margin:0 0 12px 0;padding-left:22px;\">");
                }
                Tag::List(Some(start)) => {
                    if start == 1 {
                        out.push_str("<ol style=\"margin:0 0 12px 0;padding-left:22px;\">");
                    } else {
                        let _ = write!(
                            out,
                            "<ol start=\"{start}\" style=\"margin:0 0 12px 0;padding-left:22px;\">"
                        );
                    }
                }
                Tag::Item => out.push_str("<li style=\"margin:0 0 4px 0;\">"),
                Tag::Emphasis => out.push_str("<em>"),
                Tag::Strong => out.push_str("<strong>"),
                Tag::Strikethrough => out.push_str("<del>"),
                Tag::Link {
                    dest_url, title, ..
                } => {
                    if let Some(safe) = sanitize_url(&dest_url) {
                        let title_attr = if title.is_empty() {
                            String::new()
                        } else {
                            format!(" title=\"{}\"", escape_attr(&title))
                        };
                        let _ = write!(
                            out,
                            "<a href=\"{}\"{title_attr} style=\"color:#2563eb;text-decoration:underline;\">",
                            escape_attr(&safe)
                        );
                        open_link_stack.push(true);
                    } else {
                        open_link_stack.push(false);
                    }
                }
                Tag::Image { dest_url, .. } => {
                    in_image = true;
                    image_src = sanitize_image_url(&dest_url);
                    image_alt.clear();
                }
                Tag::Table(_) => out.push_str(
                    "<table style=\"border-collapse:collapse;margin:0 0 12px 0;width:100%;font-size:13px;\">",
                ),
                Tag::TableHead => {
                    in_table_head = true;
                    out.push_str("<thead><tr>");
                }
                Tag::TableRow => out.push_str("<tr>"),
                Tag::TableCell => {
                    if in_table_head {
                        out.push_str(
                            "<th style=\"text-align:left;padding:6px 8px;border-bottom:2px solid #cbd5e1;font-weight:600;\">",
                        );
                    } else {
                        out.push_str(
                            "<td style=\"padding:6px 8px;border-bottom:1px solid #e2e8f0;\">",
                        );
                    }
                }
                _ => {}
            },
            Event::End(tag_end) => match tag_end {
                TagEnd::Paragraph => out.push_str("</p>"),
                TagEnd::Heading(level) => {
                    let tag_name = match level {
                        HeadingLevel::H1 => "h1",
                        HeadingLevel::H2 => "h2",
                        HeadingLevel::H3 => "h3",
                        HeadingLevel::H4 => "h4",
                        HeadingLevel::H5 => "h5",
                        HeadingLevel::H6 => "h6",
                    };
                    let _ = write!(out, "</{tag_name}>");
                }
                TagEnd::BlockQuote(_) => out.push_str("</blockquote>"),
                TagEnd::CodeBlock => out.push_str("</code></pre>"),
                TagEnd::List(ordered) => {
                    if ordered {
                        out.push_str("</ol>");
                    } else {
                        out.push_str("</ul>");
                    }
                }
                TagEnd::Item => out.push_str("</li>"),
                TagEnd::Emphasis => out.push_str("</em>"),
                TagEnd::Strong => out.push_str("</strong>"),
                TagEnd::Strikethrough => out.push_str("</del>"),
                TagEnd::Link => {
                    if open_link_stack.pop().unwrap_or(false) {
                        out.push_str("</a>");
                    }
                }
                TagEnd::Table => out.push_str("</tbody></table>"),
                TagEnd::TableHead => {
                    in_table_head = false;
                    out.push_str("</tr></thead><tbody>");
                }
                TagEnd::TableRow => out.push_str("</tr>"),
                TagEnd::TableCell => {
                    if in_table_head {
                        out.push_str("</th>");
                    } else {
                        out.push_str("</td>");
                    }
                }
                _ => {}
            },
            Event::Text(text) => out.push_str(&escape_html(&text)),
            Event::Code(code) => {
                let _ = write!(
                    out,
                    "<code style=\"padding:1px 4px;background:#f1f5f9;border-radius:3px;font-family:ui-monospace,SFMono-Regular,Menlo,monospace;font-size:12.5px;\">{}</code>",
                    escape_html(&code)
                );
            }
            // People press Enter once and expect a new line, such as in "Best,\nMin".
            Event::SoftBreak | Event::HardBreak => out.push_str("<br>"),
            Event::Rule => {
                out.push_str("<hr style=\"border:none;border-top:1px solid #e2e8f0;margin:14px 0;\">");
            }
            Event::TaskListMarker(checked) => {
                out.push_str(if checked { "☑ " } else { "☐ " });
            }
            Event::Html(_) | Event::InlineHtml(_) | Event::FootnoteReference(_)
            | Event::InlineMath(_) | Event::DisplayMath(_) => {}
        }
    }
}

fn sanitize_url(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let parsed = Url::parse(trimmed).ok()?;
    match parsed.scheme() {
        "http" | "https" | "mailto" => Some(trimmed.to_string()),
        _ => None,
    }
}

fn sanitize_image_url(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some(rest) = trimmed.strip_prefix("cid:")
        && !rest.trim().is_empty()
    {
        return Some(trimmed.to_string());
    }
    let parsed = Url::parse(trimmed).ok()?;
    match parsed.scheme() {
        "http" | "https" | "cid" => Some(trimmed.to_string()),
        _ => None,
    }
}

fn format_sender_attribution(sender: &EmailAddress) -> String {
    match &sender.name {
        Some(name) if !name.trim().is_empty() => format!("{} <{}>", name.trim(), sender.email),
        _ => sender.email.clone(),
    }
}

fn format_address_list(addrs: &[EmailAddress]) -> String {
    addrs
        .iter()
        .filter(|addr| !addr.email.trim().is_empty())
        .map(format_sender_attribution)
        .collect::<Vec<_>>()
        .join(", ")
}

fn escape_html(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            _ => out.push(ch),
        }
    }
    out
}

fn escape_attr(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(ch),
        }
    }
    out
}
