use std::collections::{HashMap, HashSet};
use std::str::FromStr;

use base64::Engine as _;
use base64::engine::general_purpose::{STANDARD, STANDARD_NO_PAD};
use chrono::{DateTime, Utc};
use encoding_rs::Encoding;
use mail_builder::MessageBuilder;
use mail_builder::headers::address::Address as BuilderAddress;
use mail_builder::headers::content_type::ContentType as BuilderContentType;
use mail_builder::headers::date::Date as BuilderDate;
use mail_builder::headers::message_id::MessageId as BuilderMessageId;
use mail_builder::mime::MimePart;
use mail_parser::{AddressList, MessageParser, MessagePart, PartKind};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::error::PimCoreError;
use crate::model::{
    EmailAddress, ItipMethod, normalize_filename_nfc, normalize_message_id, normalize_subject,
    normalize_text_nfc,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PartDisposition {
    Attachment,
    Inline,
    Unspecified,
}

impl PartDisposition {
    pub fn from_header(value: Option<&str>) -> Self {
        let Some(raw) = value else {
            return Self::Unspecified;
        };
        let token = raw.split(';').next().unwrap_or_default().trim();
        if token.eq_ignore_ascii_case("attachment") {
            Self::Attachment
        } else if token.eq_ignore_ascii_case("inline") {
            Self::Inline
        } else {
            Self::Unspecified
        }
    }
}

pub fn normalize_content_id(raw: &str) -> Option<String> {
    let normalized = raw.trim().trim_matches(|ch| ch == '<' || ch == '>').trim();
    (!normalized.is_empty()).then(|| normalized.to_string())
}

pub fn is_image_mime_type(mime_type: &str) -> bool {
    mime_type
        .trim()
        .get(..6)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("image/"))
}

pub fn extract_html_referenced_cids(html: &str) -> HashSet<String> {
    let mut cids = HashSet::new();
    let bytes = html.as_bytes();
    let mut i = 0;
    while i + 4 <= bytes.len() {
        if bytes[i..i + 4].eq_ignore_ascii_case(b"cid:") {
            let preceded_by_ident = i > 0
                && (bytes[i - 1].is_ascii_alphanumeric()
                    || bytes[i - 1] == b'_'
                    || bytes[i - 1] == b'-');
            if !preceded_by_ident {
                let mut start = i + 4;
                while start < bytes.len() && bytes[start].is_ascii_whitespace() {
                    start += 1;
                }
                if start < bytes.len() && bytes[start] == b'<' {
                    start += 1;
                }
                let mut end = start;
                while end < bytes.len() && !is_cid_delimiter(bytes, end) {
                    end += 1;
                }
                if end > start
                    && let Some(token) = html.get(start..end)
                    && let Some(norm) = normalize_content_id(token)
                {
                    let lower = norm.to_ascii_lowercase();
                    if let Some(decoded) = percent_decode_cid(&lower)
                        && let Some(decoded_norm) = normalize_content_id(&decoded)
                    {
                        cids.insert(decoded_norm.to_ascii_lowercase());
                    }
                    cids.insert(lower);
                }
                i = end;
                continue;
            }
        }
        i += 1;
    }
    cids
}

pub fn cid_is_referenced(referenced_cids: &HashSet<String>, content_id: &str) -> bool {
    let Some(norm) = normalize_content_id(content_id) else {
        return false;
    };
    let lower = norm.to_ascii_lowercase();
    referenced_cids.contains(&lower)
        || percent_decode_cid(&lower)
            .and_then(|decoded| normalize_content_id(&decoded))
            .is_some_and(|decoded| referenced_cids.contains(&decoded.to_ascii_lowercase()))
}

pub fn classify_attachment_is_inline(
    mime_type: &str,
    disposition: PartDisposition,
    has_explicit_filename: bool,
    content_id: Option<&str>,
    is_calendar_invite: bool,
    referenced_html_cids: Option<&HashSet<String>>,
) -> bool {
    if is_calendar_invite {
        return disposition == PartDisposition::Inline;
    }

    if !is_image_mime_type(mime_type) {
        return false;
    }

    let normalized_cid = content_id.and_then(normalize_content_id);

    if let Some(referenced) = referenced_html_cids {
        return normalized_cid
            .as_deref()
            .is_some_and(|cid| cid_is_referenced(referenced, cid));
    }

    match disposition {
        PartDisposition::Attachment => false,
        PartDisposition::Inline => true,
        PartDisposition::Unspecified => normalized_cid.is_some() && !has_explicit_filename,
    }
}

pub fn fallback_attachment_filename(
    part_id: &str,
    mime_type: &str,
    is_inline: bool,
    is_calendar_invite: bool,
) -> String {
    if is_calendar_invite {
        return "invite.ics".to_string();
    }
    let prefix = if is_inline { "inline" } else { "attachment" };
    let id = part_id.trim();
    let label = if id.is_empty() { "1" } else { id };
    let ext = mime_type_extension(mime_type);
    format!("{prefix}-{label}{ext}")
}

fn mime_type_extension(mime_type: &str) -> &'static str {
    let base = mime_type
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    match base.as_str() {
        "image/png" => ".png",
        "image/jpeg" | "image/jpg" => ".jpg",
        "image/gif" => ".gif",
        "image/webp" => ".webp",
        "image/svg+xml" => ".svg",
        "image/bmp" => ".bmp",
        "image/heic" => ".heic",
        "image/tiff" => ".tiff",
        "application/pdf" => ".pdf",
        "text/plain" => ".txt",
        "text/html" => ".html",
        _ => "",
    }
}

fn is_cid_delimiter(bytes: &[u8], idx: usize) -> bool {
    let b = bytes[idx];
    if matches!(
        b,
        b'"' | b'\'' | b'<' | b'>' | b')' | b';' | b',' | b' ' | b'\t' | b'\r' | b'\n'
    ) {
        return true;
    }
    if b == b'&' {
        let rest = &bytes[idx + 1..];
        return rest.starts_with(b"quot;")
            || rest.starts_with(b"apos;")
            || rest.starts_with(b"#34;")
            || rest.starts_with(b"#39;")
            || rest.starts_with(b"gt;")
            || rest.starts_with(b"lt;");
    }
    false
}

fn percent_decode_cid(input: &str) -> Option<String> {
    if !input.as_bytes().contains(&b'%') {
        return None;
    }
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (hex_nibble(bytes[i + 1]), hex_nibble(bytes[i + 2]))
        {
            out.push((hi << 4) | lo);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    Some(String::from_utf8_lossy(&out).into_owned())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InlineResource {
    pub content_id: String,
    pub mime_type: String,
    pub filename: Option<String>,
    pub bytes: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedAttachment {
    pub part_id: String,
    pub filename: String,
    pub mime_type: String,
    pub byte_size: u64,
    pub content_id: Option<String>,
    pub is_inline: bool,
    pub is_calendar_invite: bool,
    pub sha256_hex: String,
    pub bytes: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CalendarInvitePart {
    pub method: Option<ItipMethod>,
    pub filename: Option<String>,
    pub raw_ics: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedMimeMessage {
    pub rfc_message_id: Option<String>,
    pub in_reply_to: Option<String>,
    pub references: Vec<String>,
    pub from: Vec<EmailAddress>,
    pub to: Vec<EmailAddress>,
    pub cc: Vec<EmailAddress>,
    pub bcc: Vec<EmailAddress>,
    pub reply_to: Vec<EmailAddress>,
    pub subject: String,
    pub sent_at: Option<DateTime<Utc>>,
    pub text_plain: Option<String>,
    pub text_html: Option<String>,
    pub cid_map: HashMap<String, InlineResource>,
    pub attachments: Vec<ParsedAttachment>,
    pub calendar_parts: Vec<CalendarInvitePart>,
    pub header_fingerprint: String,
}

impl ParsedMimeMessage {
    /// Finds an attachment listed earlier. Two files can share a name, and part numbers changed
    /// between versions, so both together win over either.
    pub fn find_attachment(&self, part_id: &str, filename: &str) -> Option<&ParsedAttachment> {
        let filename = normalize_filename_nfc(filename);
        let has_name = |attachment: &&ParsedAttachment| attachment.filename == filename;
        let has_part = |attachment: &&ParsedAttachment| attachment.part_id == part_id;
        let mut attachments = self.attachments.iter();
        attachments
            .clone()
            .find(|attachment| has_name(attachment) && has_part(attachment))
            .or_else(|| attachments.clone().find(has_name))
            .or_else(|| attachments.find(has_part))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutgoingInlineResource {
    pub content_id: String,
    pub mime_type: String,
    pub bytes: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutgoingAttachment {
    pub filename: String,
    pub mime_type: String,
    pub bytes: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutgoingMessageDraft {
    pub message_id: Option<String>,
    pub in_reply_to: Option<String>,
    pub references: Vec<String>,
    pub from: EmailAddress,
    pub to: Vec<EmailAddress>,
    pub cc: Vec<EmailAddress>,
    pub bcc: Vec<EmailAddress>,
    pub reply_to: Vec<EmailAddress>,
    pub subject: String,
    pub date: Option<DateTime<Utc>>,
    pub text_plain: String,
    pub text_html: Option<String>,
    pub inline_resources: Vec<OutgoingInlineResource>,
    pub attachments: Vec<OutgoingAttachment>,
    pub calendar_part: Option<(ItipMethod, String)>,
}

pub fn generate_rfc_message_id(domain: &str) -> String {
    let clean_domain = domain.trim().trim_start_matches('@');
    let host = if clean_domain.is_empty() {
        "local"
    } else {
        clean_domain
    };
    format!("<{}@pigeon.{}>", Uuid::now_v7(), host)
}

pub fn parse_mime_message(raw: &[u8]) -> Result<ParsedMimeMessage, PimCoreError> {
    if raw.is_empty() {
        return Err(PimCoreError::MimeParseFailed(
            "empty RFC 5322 payload".to_string(),
        ));
    }

    let message = MessageParser::new()
        .parse(raw)
        .ok_or_else(|| PimCoreError::MimeParseFailed("malformed MIME input".to_string()))?;

    let mut plain_parts: Vec<String> = Vec::new();
    let mut html_parts: Vec<String> = Vec::new();
    let mut cid_map: HashMap<String, InlineResource> = HashMap::new();
    let mut pending_attachments: Vec<PendingMimeAttachment> = Vec::new();
    let mut calendar_parts: Vec<CalendarInvitePart> = Vec::new();
    let mut body_charset_hint: Option<String> = None;

    for part in message.root().parts() {
        if matches!(part.kind(), PartKind::Multipart) {
            continue;
        }
        if body_charset_hint.is_none()
            && let Some(cs) = part
                .content_type()
                .and_then(|ct| ct.attribute("charset"))
                .filter(|cs| !is_ascii_or_utf8_label(cs) && resolve_charset(cs).is_some())
        {
            body_charset_hint = Some(cs.to_string());
        }
        if body_charset_hint.is_none() && part.is_content_type("text", "html") {
            let decoded = part.decoded();
            if let Some(sniffed) = sniff_html_meta_charset(decoded.as_ref())
                .filter(|cs| !is_ascii_or_utf8_label(cs) && resolve_charset(cs).is_some())
            {
                body_charset_hint = Some(sniffed);
            }
        }
    }

    let raw_headers = extract_unfolded_headers(raw);

    let rfc_message_id = message.message_id().and_then(normalize_message_id);
    let in_reply_to = message
        .in_reply_to()
        .and_then(|list| list.iter().next())
        .and_then(normalize_message_id);
    let references: Vec<String> = message
        .references()
        .map(|list| list.iter().filter_map(normalize_message_id).collect())
        .unwrap_or_default();

    let from = decode_address_header(
        "from",
        message.from(),
        &raw_headers,
        body_charset_hint.as_deref(),
    );
    let to = decode_address_header(
        "to",
        message.to(),
        &raw_headers,
        body_charset_hint.as_deref(),
    );
    let cc = decode_address_header(
        "cc",
        message.cc(),
        &raw_headers,
        body_charset_hint.as_deref(),
    );
    let bcc = decode_address_header(
        "bcc",
        message.bcc(),
        &raw_headers,
        body_charset_hint.as_deref(),
    );
    let reply_to = decode_address_header(
        "reply-to",
        message.reply_to(),
        &raw_headers,
        body_charset_hint.as_deref(),
    );
    let subject = decode_subject_header(
        message.subject(),
        &raw_headers,
        body_charset_hint.as_deref(),
    );
    let sent_at = message
        .date()
        .and_then(|dt| DateTime::from_timestamp(dt.to_timestamp(), 0));

    for (idx, part) in message.root().parts().enumerate() {
        if matches!(part.kind(), PartKind::Multipart) {
            continue;
        }

        let mime_type = format_mime_type(part.content_type());
        let raw_filename = decode_part_attachment_name(&part, body_charset_hint.as_deref());

        if is_attached_email(&part) {
            pending_attachments.push(PendingMimeAttachment {
                attachment: attached_email(idx, &part, raw_filename.as_deref()),
                disposition: PartDisposition::Attachment,
                has_explicit_filename: true,
                only_if_not_inline: false,
            });
            continue;
        }

        let is_ics_filename = raw_filename
            .as_deref()
            .map(|name| name.to_ascii_lowercase().ends_with(".ics"))
            .unwrap_or(false);
        let is_calendar = part.is_content_type("text", "calendar")
            || part.is_content_type("application", "ics")
            || is_ics_filename;

        if is_calendar {
            let declared_charset = part.content_type().and_then(|ct| ct.attribute("charset"));
            let raw_bytes = part.decoded();
            let raw_ics = decode_text_bytes(
                raw_bytes.as_ref(),
                declared_charset,
                false,
                body_charset_hint.as_deref(),
            );
            let method = part
                .content_type()
                .and_then(|ct| ct.attribute("method"))
                .and_then(|m| ItipMethod::from_str(m).ok())
                .or_else(|| extract_ics_method(&raw_ics));
            let filename = raw_filename.as_deref().map(normalize_filename_nfc);
            calendar_parts.push(CalendarInvitePart {
                method,
                filename: filename.clone(),
                raw_ics,
            });
        }

        let content_id = part.content_id().and_then(normalize_content_id);

        if let Some(cid) = &content_id {
            let bytes = part.decoded().into_owned();
            cid_map.insert(
                cid.to_ascii_lowercase(),
                InlineResource {
                    content_id: cid.clone(),
                    mime_type: mime_type.clone(),
                    filename: raw_filename.as_deref().map(normalize_filename_nfc),
                    bytes,
                },
            );
        }

        let disposition =
            PartDisposition::from_header(part.content_disposition().map(|d| d.ctype()));
        let has_explicit_filename = raw_filename.is_some();
        let is_explicit_attachment = if is_calendar {
            disposition == PartDisposition::Attachment || has_explicit_filename
        } else {
            part.is_attachment()
                || disposition == PartDisposition::Attachment
                || (has_explicit_filename
                    && !part.is_content_type("text", "plain")
                    && !part.is_content_type("text", "html"))
        };

        if is_explicit_attachment {
            let bytes = part.decoded().into_owned();
            let sha256_hex = sha256_hex(&bytes);
            let part_id = idx.to_string();
            let filename = raw_filename
                .as_deref()
                .map(normalize_filename_nfc)
                .unwrap_or_else(|| {
                    fallback_attachment_filename(&part_id, &mime_type, false, is_calendar)
                });
            pending_attachments.push(PendingMimeAttachment {
                attachment: ParsedAttachment {
                    part_id,
                    filename,
                    mime_type,
                    byte_size: bytes.len() as u64,
                    content_id,
                    is_inline: false,
                    is_calendar_invite: is_calendar,
                    sha256_hex,
                    bytes,
                },
                disposition,
                has_explicit_filename,
                only_if_not_inline: false,
            });
            continue;
        }

        if part.is_content_type("text", "html") {
            let declared_charset = part.content_type().and_then(|ct| ct.attribute("charset"));
            let raw_bytes = part.decoded();
            if !raw_bytes.is_empty() {
                html_parts.push(decode_text_bytes(
                    raw_bytes.as_ref(),
                    declared_charset,
                    true,
                    body_charset_hint.as_deref(),
                ));
            }
        } else if part.is_content_type("text", "plain")
            || (part.content_type().is_none() && matches!(part.kind(), PartKind::Text))
        {
            let declared_charset = part.content_type().and_then(|ct| ct.attribute("charset"));
            let raw_bytes = part.decoded();
            if !raw_bytes.is_empty() {
                plain_parts.push(decode_text_bytes(
                    raw_bytes.as_ref(),
                    declared_charset,
                    false,
                    body_charset_hint.as_deref(),
                ));
            }
        } else if !is_calendar && is_unreferenced_binary_attachment_type(&mime_type) {
            let bytes = part.decoded().into_owned();
            if !bytes.is_empty() {
                let sha256_hex = sha256_hex(&bytes);
                let part_id = idx.to_string();
                let filename = fallback_attachment_filename(&part_id, &mime_type, false, false);
                pending_attachments.push(PendingMimeAttachment {
                    attachment: ParsedAttachment {
                        part_id,
                        filename,
                        mime_type,
                        byte_size: bytes.len() as u64,
                        content_id,
                        is_inline: false,
                        is_calendar_invite: false,
                        sha256_hex,
                        bytes,
                    },
                    disposition,
                    has_explicit_filename: false,
                    only_if_not_inline: true,
                });
            }
        }
    }

    let text_plain = (!plain_parts.is_empty()).then(|| plain_parts.join("\n"));
    let text_html = (!html_parts.is_empty()).then(|| html_parts.join("\n"));
    let referenced_cids = text_html
        .as_deref()
        .map(extract_html_referenced_cids)
        .unwrap_or_default();
    let mut attachments = Vec::with_capacity(pending_attachments.len());
    for mut pending in pending_attachments {
        let is_inline = classify_attachment_is_inline(
            &pending.attachment.mime_type,
            pending.disposition,
            pending.has_explicit_filename,
            pending.attachment.content_id.as_deref(),
            pending.attachment.is_calendar_invite,
            Some(&referenced_cids),
        );
        if pending.only_if_not_inline && is_inline {
            continue;
        }
        pending.attachment.is_inline = is_inline;
        if !pending.has_explicit_filename {
            pending.attachment.filename = fallback_attachment_filename(
                &pending.attachment.part_id,
                &pending.attachment.mime_type,
                is_inline,
                pending.attachment.is_calendar_invite,
            );
        }
        attachments.push(pending.attachment);
    }
    let header_fingerprint =
        compute_header_fingerprint(rfc_message_id.as_deref(), &from, &to, &subject, sent_at);

    Ok(ParsedMimeMessage {
        rfc_message_id,
        in_reply_to,
        references,
        from,
        to,
        cc,
        bcc,
        reply_to,
        subject,
        sent_at,
        text_plain,
        text_html,
        cid_map,
        attachments,
        calendar_parts,
        header_fingerprint,
    })
}

struct PendingMimeAttachment {
    attachment: ParsedAttachment,
    disposition: PartDisposition,
    has_explicit_filename: bool,
    only_if_not_inline: bool,
}

fn is_unreferenced_binary_attachment_type(mime_type: &str) -> bool {
    let lower = mime_type.trim().to_ascii_lowercase();
    if matches!(
        lower.as_str(),
        "application/pgp-signature"
            | "application/pkcs7-signature"
            | "application/x-pkcs7-signature"
    ) {
        return false;
    }
    lower.starts_with("image/")
        || lower.starts_with("application/")
        || lower.starts_with("audio/")
        || lower.starts_with("video/")
}

fn is_attached_email(part: &MessagePart<'_>) -> bool {
    matches!(part.kind(), PartKind::Message(_))
        || part.is_content_type("message", "rfc822")
        || part.is_content_type("message", "global")
}

fn attached_email(
    idx: usize,
    part: &MessagePart<'_>,
    raw_filename: Option<&str>,
) -> ParsedAttachment {
    let subject = part
        .nested()
        .and_then(|nested| nested.subject())
        .map(str::trim)
        .filter(|subject| !subject.is_empty());
    let filename = match (raw_filename, subject) {
        (Some(name), _) => normalize_filename_nfc(name),
        (None, Some(subject)) => {
            normalize_filename_nfc(&format!("{}.eml", subject.replace(['/', '\\', ':'], "-")))
        }
        (None, None) => "Attached message.eml".to_string(),
    };
    let bytes = part.decoded().into_owned();
    ParsedAttachment {
        part_id: idx.to_string(),
        filename,
        mime_type: "message/rfc822".to_string(),
        byte_size: bytes.len() as u64,
        content_id: None,
        is_inline: false,
        is_calendar_invite: false,
        sha256_hex: sha256_hex(&bytes),
        bytes,
    }
}

pub fn build_rfc5322_message(draft: &OutgoingMessageDraft) -> Result<Vec<u8>, PimCoreError> {
    if draft.from.email.trim().is_empty() {
        return Err(PimCoreError::MimeBuildFailed(
            "sender email address is required".to_string(),
        ));
    }

    let mut builder = MessageBuilder::new()
        .from(to_builder_address(&draft.from))
        .subject(normalize_text_nfc(&draft.subject));

    if !draft.to.is_empty() {
        builder = builder.to(to_builder_address_list(&draft.to));
    }
    if !draft.cc.is_empty() {
        builder = builder.cc(to_builder_address_list(&draft.cc));
    }
    if !draft.bcc.is_empty() {
        builder = builder.bcc(to_builder_address_list(&draft.bcc));
    }
    if !draft.reply_to.is_empty() {
        builder = builder.reply_to(to_builder_address_list(&draft.reply_to));
    }

    if let Some(msg_id) = &draft.message_id {
        builder = builder.message_id(strip_angle_brackets(msg_id));
    }
    if let Some(in_reply_to) = &draft.in_reply_to {
        builder = builder.in_reply_to(strip_angle_brackets(in_reply_to));
    }
    if !draft.references.is_empty() {
        let refs: Vec<&str> = draft
            .references
            .iter()
            .map(|r| strip_angle_brackets(r))
            .collect();
        builder = builder.references(BuilderMessageId::new_list(refs.into_iter()));
    }
    if let Some(date) = draft.date {
        builder = builder.date(BuilderDate::new(date.timestamp()));
    }

    let mut alt_parts: Vec<MimePart<'_>> = vec![MimePart::new(
        BuilderContentType::new("text/plain").attribute("charset", "UTF-8"),
        normalize_text_nfc(&draft.text_plain),
    )];

    if let Some(html) = &draft.text_html {
        alt_parts.push(MimePart::new(
            BuilderContentType::new("text/html").attribute("charset", "UTF-8"),
            normalize_text_nfc(html),
        ));
    }

    if let Some((method, raw_ics)) = &draft.calendar_part {
        alt_parts.push(MimePart::new(
            BuilderContentType::new("text/calendar")
                .attribute("method", method.as_str())
                .attribute("charset", "UTF-8"),
            normalize_text_nfc(raw_ics),
        ));
    }

    let mut root_body = if alt_parts.len() == 1 {
        alt_parts.remove(0)
    } else {
        MimePart::new("multipart/alternative", alt_parts)
    };

    if !draft.inline_resources.is_empty() {
        let mut related_parts = vec![root_body];
        for inline in &draft.inline_resources {
            related_parts.push(
                MimePart::new(inline.mime_type.as_str(), inline.bytes.as_slice())
                    .inline()
                    .cid(strip_angle_brackets(&inline.content_id)),
            );
        }
        root_body = MimePart::new("multipart/related", related_parts);
    }

    if !draft.attachments.is_empty() {
        let mut mixed_parts = vec![root_body];
        for attachment in &draft.attachments {
            let nfc_name = normalize_filename_nfc(&attachment.filename);
            mixed_parts.push(
                MimePart::new(attachment.mime_type.as_str(), attachment.bytes.as_slice())
                    .attachment(nfc_name),
            );
        }
        root_body = MimePart::new("multipart/mixed", mixed_parts);
    }

    builder = builder.body(root_body);

    let mut bytes = Vec::new();
    builder.serialize(&mut bytes);
    Ok(bytes)
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(64);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
}

fn compute_header_fingerprint(
    rfc_message_id: Option<&str>,
    from: &[EmailAddress],
    to: &[EmailAddress],
    subject: &str,
    sent_at: Option<DateTime<Utc>>,
) -> String {
    let mut hasher = Sha256::new();
    if let Some(id) = rfc_message_id {
        hasher.update(id.as_bytes());
    }
    hasher.update(b"\x1f");
    for addr in from {
        hasher.update(addr.normalized_email().as_bytes());
        hasher.update(b",");
    }
    hasher.update(b"\x1f");
    for addr in to {
        hasher.update(addr.normalized_email().as_bytes());
        hasher.update(b",");
    }
    hasher.update(b"\x1f");
    hasher.update(normalize_subject(subject).as_bytes());
    hasher.update(b"\x1f");
    if let Some(dt) = sent_at {
        hasher.update(dt.timestamp().to_string().as_bytes());
    }
    let digest = hasher.finalize();
    let mut out = String::with_capacity(64);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
}

fn collect_addresses(list: Option<AddressList<'_>>) -> Vec<EmailAddress> {
    let Some(list) = list else {
        return Vec::new();
    };
    list.mailboxes()
        .filter_map(|mb| {
            let email = mb.address()?.trim();
            if email.is_empty() {
                return None;
            }
            Some(EmailAddress::new(mb.name(), email))
        })
        .collect()
}

fn format_mime_type(ct: Option<mail_parser::ContentType<'_>>) -> String {
    match ct {
        Some(ct) => match ct.subtype() {
            Some(sub) => format!(
                "{}/{}",
                ct.ctype().to_ascii_lowercase(),
                sub.to_ascii_lowercase()
            ),
            None => ct.ctype().to_ascii_lowercase(),
        },
        None => "application/octet-stream".to_string(),
    }
}

fn extract_ics_method(raw_ics: &str) -> Option<ItipMethod> {
    for line in raw_ics.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed
            .strip_prefix("METHOD:")
            .or_else(|| trimmed.strip_prefix("method:"))
            && let Ok(method) = ItipMethod::from_str(rest)
        {
            return Some(method);
        }
    }
    None
}

fn to_builder_address<'a>(addr: &'a EmailAddress) -> BuilderAddress<'a> {
    BuilderAddress::new_address(
        addr.name.as_deref().map(normalize_text_nfc),
        addr.email.as_str(),
    )
}

fn to_builder_address_list<'a>(addrs: &'a [EmailAddress]) -> BuilderAddress<'a> {
    if addrs.len() == 1 {
        to_builder_address(&addrs[0])
    } else {
        BuilderAddress::new_list(addrs.iter().map(to_builder_address).collect())
    }
}

fn strip_angle_brackets(s: &str) -> &str {
    s.trim().trim_matches(|ch| ch == '<' || ch == '>').trim()
}

fn is_ascii_or_utf8_label(label: &str) -> bool {
    let trimmed = label.trim().trim_matches(|c| c == '"' || c == '\'').trim();
    matches!(
        trimmed.to_ascii_lowercase().as_str(),
        "utf-8" | "utf8" | "us-ascii" | "ascii" | "ansi_x3.4-1968"
    )
}

fn is_latin1_label(label: &str) -> bool {
    let trimmed = label.trim().trim_matches(|c| c == '"' || c == '\'').trim();
    matches!(
        trimmed.to_ascii_lowercase().as_str(),
        "iso-8859-1"
            | "iso_8859-1"
            | "iso8859-1"
            | "iso88591"
            | "latin1"
            | "l1"
            | "ibm819"
            | "cp819"
    )
}

fn resolve_charset(label: &str) -> Option<&'static Encoding> {
    let trimmed = label.trim().trim_matches(|c| c == '"' || c == '\'').trim();
    if trimmed.is_empty() {
        return None;
    }
    let lower = trimmed.to_ascii_lowercase();
    match lower.as_str() {
        "euc-kr" | "euc_kr" | "euckr" | "ks_c_5601-1987" | "ks-c-5601-1987" | "ks_c_5601_1987"
        | "ks_c_5601-1989" | "ksc5601" | "ksc_5601" | "ksc-5601" | "cp949" | "ms949"
        | "windows-949" | "windows_949" | "x-windows-949" | "korean" | "iso-ir-149" | "cseuckr" => {
            Some(encoding_rs::EUC_KR)
        }
        _ => Encoding::for_label(lower.as_bytes()),
    }
}

pub fn decode_text_bytes(
    bytes: &[u8],
    declared_charset: Option<&str>,
    html_sniff: bool,
    fallback_charset: Option<&str>,
) -> String {
    if bytes.is_empty() {
        return String::new();
    }

    if let Some((bom_enc, bom_len)) = Encoding::for_bom(bytes) {
        return bom_enc
            .decode_without_bom_handling(&bytes[bom_len..])
            .0
            .into_owned();
    }

    let has_iso_2022_esc = bytes
        .windows(2)
        .any(|w| w == [0x1b, b'$'] || w == [0x1b, b'(']);
    if has_iso_2022_esc
        && (declared_charset.is_none()
            || declared_charset.and_then(resolve_charset) == Some(encoding_rs::ISO_2022_JP))
    {
        return encoding_rs::ISO_2022_JP
            .decode_without_bom_handling(bytes)
            .0
            .into_owned();
    }

    if html_sniff
        && declared_charset.is_some_and(is_latin1_label)
        && let Some(sniffed) = sniff_html_meta_charset(bytes)
    {
        if matches!(sniffed.to_ascii_lowercase().as_str(), "utf-8" | "utf8") {
            if let Ok(utf8) = std::str::from_utf8(bytes) {
                return utf8.to_string();
            }
        } else if !is_ascii_or_utf8_label(&sniffed)
            && !is_latin1_label(&sniffed)
            && let Some(enc) = resolve_charset(&sniffed)
        {
            let (decoded, had_errors) = enc.decode_without_bom_handling(bytes);
            if !had_errors {
                return decoded.into_owned();
            }
        }
    }

    if let Some(label) = declared_charset
        && !is_ascii_or_utf8_label(label)
        && let Some(enc) = resolve_charset(label)
    {
        let (decoded, had_errors) = enc.decode_without_bom_handling(bytes);
        if !had_errors {
            return decoded.into_owned();
        }
        if let Ok(utf8) = std::str::from_utf8(bytes) {
            return utf8.to_string();
        }
        return decoded.into_owned();
    }

    if let Ok(utf8) = std::str::from_utf8(bytes) {
        return utf8.to_string();
    }

    let sniffed_enc = if html_sniff {
        sniff_html_meta_charset(bytes)
            .filter(|cs| !is_ascii_or_utf8_label(cs))
            .and_then(|cs| resolve_charset(&cs))
    } else {
        None
    };

    if let Some(enc) = sniffed_enc {
        let (decoded, had_errors) = enc.decode_without_bom_handling(bytes);
        if !had_errors {
            return decoded.into_owned();
        }
    }

    let fallback_enc = fallback_charset
        .filter(|cs| !is_ascii_or_utf8_label(cs))
        .and_then(resolve_charset);
    if let Some(enc) = fallback_enc {
        let (decoded, had_errors) = enc.decode_without_bom_handling(bytes);
        if !had_errors {
            return decoded.into_owned();
        }
    }

    for enc in [
        encoding_rs::EUC_KR,
        encoding_rs::SHIFT_JIS,
        encoding_rs::GB18030,
        encoding_rs::BIG5,
    ] {
        let (decoded, had_errors) = enc.decode_without_bom_handling(bytes);
        if !had_errors {
            return decoded.into_owned();
        }
    }

    if let Some(enc) = sniffed_enc {
        return enc.decode_without_bom_handling(bytes).0.into_owned();
    }
    if let Some(enc) = fallback_enc {
        return enc.decode_without_bom_handling(bytes).0.into_owned();
    }

    encoding_rs::WINDOWS_1252
        .decode_without_bom_handling(bytes)
        .0
        .into_owned()
}

pub fn sniff_html_meta_charset(bytes: &[u8]) -> Option<String> {
    let head = &bytes[..bytes.len().min(8192)];
    let mut pos = 0;
    while pos + 5 < head.len() {
        let Some(rel_lt) = head[pos..].iter().position(|&b| b == b'<') else {
            break;
        };
        let tag_start = pos + rel_lt;
        if tag_start + 5 < head.len()
            && head[tag_start + 1..tag_start + 5].eq_ignore_ascii_case(b"meta")
            && matches!(head[tag_start + 5], b' ' | b'\t' | b'\r' | b'\n' | b'/')
            && let Some(rel_gt) = head[tag_start..].iter().position(|&b| b == b'>')
        {
            let tag = &head[tag_start..tag_start + rel_gt];
            if let Some(charset) = extract_charset_param_bytes(tag) {
                return Some(charset);
            }
            pos = tag_start + rel_gt + 1;
            continue;
        }
        pos = tag_start + 1;
    }
    None
}

pub fn extract_charset_from_content_type(content_type: &str) -> Option<String> {
    extract_charset_param_bytes(content_type.as_bytes())
}

fn extract_charset_param_bytes(slice: &[u8]) -> Option<String> {
    let needle = b"charset";
    let mut i = 0;
    while i + needle.len() < slice.len() {
        if slice[i..i + needle.len()].eq_ignore_ascii_case(needle) {
            let valid_before = i == 0
                || !(slice[i - 1].is_ascii_alphanumeric() || matches!(slice[i - 1], b'-' | b'_'));
            if valid_before {
                let mut j = i + needle.len();
                while j < slice.len() && slice[j].is_ascii_whitespace() {
                    j += 1;
                }
                if j < slice.len() && slice[j] == b'=' {
                    j += 1;
                    while j < slice.len() && slice[j].is_ascii_whitespace() {
                        j += 1;
                    }
                    if j < slice.len() && matches!(slice[j], b'"' | b'\'') {
                        j += 1;
                    }
                    while j < slice.len() && slice[j].is_ascii_whitespace() {
                        j += 1;
                    }
                    let start = j;
                    while j < slice.len()
                        && (slice[j].is_ascii_alphanumeric()
                            || matches!(slice[j], b'-' | b'_' | b'.'))
                    {
                        j += 1;
                    }
                    if j > start {
                        return std::str::from_utf8(&slice[start..j])
                            .ok()
                            .map(ToString::to_string);
                    }
                }
            }
        }
        i += 1;
    }
    None
}

const MAX_DECODED_HEADER_BYTES: usize = 16 * 1024;
const MAX_ENCODED_WORD_BYTES: usize = 2048;

fn truncate_str_bytes(input: &str, max_bytes: usize) -> &str {
    if input.len() <= max_bytes {
        input
    } else {
        &input[..input.floor_char_boundary(max_bytes)]
    }
}

fn extract_unfolded_headers(raw_headers: &[u8]) -> Vec<(String, Vec<u8>)> {
    let mut headers: Vec<(String, Vec<u8>)> = Vec::new();
    for raw_line in raw_headers.split(|&b| b == b'\n') {
        let line = raw_line.strip_suffix(b"\r").unwrap_or(raw_line);
        if line.is_empty() {
            break;
        }
        if matches!(line[0], b' ' | b'\t') {
            if let Some((_, val)) = headers.last_mut()
                && val.len() < MAX_DECODED_HEADER_BYTES
            {
                let trimmed = trim_ascii_ws(line);
                if !trimmed.is_empty() {
                    if !val.is_empty() {
                        val.push(b' ');
                    }
                    let remaining = MAX_DECODED_HEADER_BYTES.saturating_sub(val.len());
                    val.extend_from_slice(&trimmed[..trimmed.len().min(remaining)]);
                }
            }
            continue;
        }
        if let Some(colon) = line.iter().position(|&b| b == b':')
            && let Ok(name) = std::str::from_utf8(&line[..colon])
        {
            let trimmed = trim_ascii_ws(&line[colon + 1..]);
            let value = trimmed[..trimmed.len().min(MAX_DECODED_HEADER_BYTES)].to_vec();
            headers.push((name.trim().to_ascii_lowercase(), value));
        }
    }
    headers
}

fn trim_ascii_ws(bytes: &[u8]) -> &[u8] {
    let start = bytes
        .iter()
        .position(|b| !b.is_ascii_whitespace())
        .unwrap_or(bytes.len());
    let end = bytes
        .iter()
        .rposition(|b| !b.is_ascii_whitespace())
        .map_or(start, |idx| idx + 1);
    &bytes[start..end]
}

fn raw_header_needs_custom_decode(raw_val: &[u8]) -> bool {
    raw_val.iter().any(|&b| b >= 0x80) || raw_val.windows(2).any(|w| w == b"=?")
}

fn decode_subject_header(
    parsed_subject: Option<&str>,
    raw_headers: &[(String, Vec<u8>)],
    fallback_charset: Option<&str>,
) -> String {
    if let Some((_, raw_val)) = raw_headers.iter().find(|(name, _)| name == "subject")
        && (raw_header_needs_custom_decode(raw_val)
            || parsed_subject.is_some_and(|s| s.contains('\u{FFFD}') || s.contains("=?")))
    {
        return decode_header_bytes(raw_val, fallback_charset);
    }
    truncate_str_bytes(parsed_subject.unwrap_or_default(), MAX_DECODED_HEADER_BYTES).to_string()
}

fn decode_address_header(
    header_name: &str,
    parsed: Option<AddressList<'_>>,
    raw_headers: &[(String, Vec<u8>)],
    fallback_charset: Option<&str>,
) -> Vec<EmailAddress> {
    let collected = collect_addresses(parsed);
    let raw_values: Vec<&[u8]> = raw_headers
        .iter()
        .filter(|(name, _)| name == header_name)
        .map(|(_, val)| val.as_slice())
        .collect();
    let needs_custom = raw_values
        .iter()
        .any(|val| raw_header_needs_custom_decode(val) || val.contains(&b'('))
        || collected.iter().any(|addr| {
            addr.name
                .as_deref()
                .is_some_and(|n| n.contains('\u{FFFD}') || n.contains("=?"))
        });

    if !needs_custom {
        return collected;
    }

    let mut decoded = Vec::new();
    for raw_val in raw_values {
        decoded.extend(parse_raw_address_header(raw_val, fallback_charset));
    }
    if decoded.is_empty() {
        collected
    } else {
        decoded
    }
}

struct StrippedAddressPart {
    without_comments: Vec<u8>,
    comments: Vec<Vec<u8>>,
}

fn strip_rfc5322_comments(part: &[u8]) -> StrippedAddressPart {
    let mut without_comments = Vec::with_capacity(part.len());
    let mut comments = Vec::new();
    let mut current_comment = Vec::new();
    let mut in_quotes = false;
    let mut escaped = false;
    let mut paren_depth = 0usize;

    for &b in part {
        if escaped {
            escaped = false;
            if paren_depth > 0 {
                current_comment.push(b);
            } else {
                without_comments.push(b);
            }
            continue;
        }
        if paren_depth > 0 {
            match b {
                b'\\' => escaped = true,
                b'(' => {
                    paren_depth += 1;
                    current_comment.push(b);
                }
                b')' => {
                    paren_depth -= 1;
                    if paren_depth == 0 {
                        comments.push(std::mem::take(&mut current_comment));
                    } else {
                        current_comment.push(b);
                    }
                }
                _ => current_comment.push(b),
            }
            continue;
        }
        match b {
            b'\\' if in_quotes => {
                escaped = true;
                without_comments.push(b);
            }
            b'"' => {
                in_quotes = !in_quotes;
                without_comments.push(b);
            }
            b'(' if !in_quotes => {
                paren_depth = 1;
                if without_comments
                    .last()
                    .is_some_and(|last| !last.is_ascii_whitespace())
                {
                    without_comments.push(b' ');
                }
            }
            _ => without_comments.push(b),
        }
    }

    StrippedAddressPart {
        without_comments,
        comments,
    }
}

fn find_unquoted_angle_addr(bytes: &[u8]) -> Option<(usize, usize)> {
    let mut in_quotes = false;
    let mut escaped = false;
    let mut last_open: Option<usize> = None;

    for (idx, &b) in bytes.iter().enumerate() {
        if escaped {
            escaped = false;
            continue;
        }
        match b {
            b'\\' if in_quotes => escaped = true,
            b'"' => in_quotes = !in_quotes,
            b'<' if !in_quotes => last_open = Some(idx),
            _ => {}
        }
    }

    let open = last_open?;
    let rel_close = bytes[open + 1..].iter().position(|&b| b == b'>')?;
    Some((open, open + 1 + rel_close))
}

fn is_unsafe_display_char(ch: char) -> bool {
    ch.is_control()
        || matches!(
            ch,
            '\u{061C}'
                | '\u{200B}'
                | '\u{200E}'
                | '\u{200F}'
                | '\u{202A}'..='\u{202E}'
                | '\u{2066}'..='\u{2069}'
                | '\u{FEFF}'
        )
}

fn sanitize_comment_display_name(decoded: &str) -> Option<String> {
    let mut out = String::with_capacity(decoded.len());
    let mut angle_depth = 0usize;
    for ch in decoded.chars() {
        match ch {
            '<' => angle_depth += 1,
            '>' => angle_depth = angle_depth.saturating_sub(1),
            _ if angle_depth > 0 || is_unsafe_display_char(ch) => {}
            _ => out.push(ch),
        }
    }
    let trimmed = out.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

fn rfc2047_encoded_word_len(bytes: &[u8]) -> Option<usize> {
    if !bytes.starts_with(b"=?") {
        return None;
    }
    let is_word_byte = |b: u8| (0x21..=0x7E).contains(&b) && b != b'?';
    let mut i = 2;
    let charset_start = i;
    while i < bytes.len() && is_word_byte(bytes[i]) {
        i += 1;
    }
    if i == charset_start || bytes.get(i) != Some(&b'?') {
        return None;
    }
    i += 1;

    let encoding = *bytes.get(i)?;
    if !matches!(encoding, b'B' | b'b' | b'Q' | b'q') || bytes.get(i + 1) != Some(&b'?') {
        return None;
    }
    i += 2;

    let text_start = i;
    while i < bytes.len() && is_word_byte(bytes[i]) {
        i += 1;
    }
    if i == text_start || bytes.get(i..i + 2) != Some(b"?=") {
        return None;
    }
    Some(i + 2)
}

fn last_top_level_semicolon(bytes: &[u8]) -> Option<usize> {
    let mut in_quotes = false;
    let mut escaped = false;
    let mut angle_depth = 0usize;
    let mut paren_depth = 0usize;
    let mut encoded_word_end = 0usize;
    let mut last_semi = None;

    for (idx, &b) in bytes.iter().enumerate() {
        if idx < encoded_word_end {
            continue;
        }
        if escaped {
            escaped = false;
            continue;
        }
        if b == b'='
            && !in_quotes
            && angle_depth == 0
            && paren_depth == 0
            && let Some(len) = rfc2047_encoded_word_len(&bytes[idx..])
        {
            encoded_word_end = idx + len;
            continue;
        }
        match b {
            b'\\' if in_quotes || paren_depth > 0 => escaped = true,
            b'"' if paren_depth == 0 => in_quotes = !in_quotes,
            b'<' if !in_quotes && paren_depth == 0 => angle_depth += 1,
            b'>' if !in_quotes && paren_depth == 0 => angle_depth = angle_depth.saturating_sub(1),
            b'(' if !in_quotes => paren_depth += 1,
            b')' if !in_quotes => paren_depth = paren_depth.saturating_sub(1),
            b';' if !in_quotes && angle_depth == 0 && paren_depth == 0 => last_semi = Some(idx),
            _ => {}
        }
    }
    last_semi
}

fn parse_raw_address_header(raw_val: &[u8], fallback_charset: Option<&str>) -> Vec<EmailAddress> {
    let mut parts: Vec<&[u8]> = Vec::new();
    let mut in_quotes = false;
    let mut escaped = false;
    let mut angle_depth = 0usize;
    let mut paren_depth = 0usize;
    let mut encoded_word_end = 0usize;
    let mut last_top_level_semi: Option<Option<usize>> = None;
    let mut start = 0usize;

    for (idx, &b) in raw_val.iter().enumerate() {
        if idx < encoded_word_end {
            continue;
        }
        if escaped {
            escaped = false;
            continue;
        }
        if b == b'='
            && !in_quotes
            && angle_depth == 0
            && paren_depth == 0
            && let Some(len) = rfc2047_encoded_word_len(&raw_val[idx..])
        {
            encoded_word_end = idx + len;
            continue;
        }
        match b {
            b'\\' if in_quotes || paren_depth > 0 => escaped = true,
            b'"' if paren_depth == 0 => in_quotes = !in_quotes,
            b'<' if !in_quotes && paren_depth == 0 => angle_depth += 1,
            b'>' if !in_quotes && paren_depth == 0 => angle_depth = angle_depth.saturating_sub(1),
            b'(' if !in_quotes => paren_depth += 1,
            b')' if !in_quotes => paren_depth = paren_depth.saturating_sub(1),
            b':' if !in_quotes && angle_depth == 0 && paren_depth == 0 => {
                let last_semi = *last_top_level_semi.get_or_insert_with(|| {
                    last_top_level_semicolon(&raw_val[idx + 1..]).map(|rel| idx + 1 + rel)
                });
                if last_semi.is_some_and(|last| last > idx) {
                    start = idx + 1;
                }
            }
            b',' | b';' if !in_quotes && angle_depth == 0 && paren_depth == 0 => {
                parts.push(&raw_val[start..idx]);
                start = idx + 1;
            }
            _ => {}
        }
    }
    if start < raw_val.len() {
        parts.push(&raw_val[start..]);
    }

    let mut out = Vec::new();
    for part in parts {
        let trimmed = trim_ascii_ws(part);
        if trimmed.is_empty() {
            continue;
        }
        let stripped = strip_rfc5322_comments(trimmed);
        let cleaned = trim_ascii_ws(&stripped.without_comments);
        if cleaned.is_empty() {
            continue;
        }

        if let Some((open, close)) = find_unquoted_angle_addr(cleaned) {
            let email_bytes = trim_ascii_ws(&cleaned[open + 1..close]);
            let email = decode_text_bytes(email_bytes, None, false, fallback_charset);
            let email = email.trim();
            if email.is_empty() {
                continue;
            }
            let raw_name = unquote_header_phrase(trim_ascii_ws(&cleaned[..open]));
            let base_name = decode_header_bytes(&raw_name, fallback_charset);
            let base_name = base_name.trim();
            let mut combined = base_name.to_string();
            for comment in &stripped.comments {
                let c = trim_ascii_ws(comment);
                if c.is_empty() {
                    continue;
                }
                let decoded = decode_header_bytes(c, fallback_charset);
                if let Some(sanitized) = sanitize_comment_display_name(&decoded) {
                    if base_name.is_empty() {
                        if !combined.is_empty() {
                            combined.push(' ');
                        }
                        combined.push_str(&sanitized);
                    } else {
                        combined.push_str(" (");
                        combined.push_str(&sanitized);
                        combined.push(')');
                    }
                }
            }
            out.push(EmailAddress::new(
                (!combined.is_empty()).then_some(combined),
                email,
            ));
            continue;
        }

        let email = decode_text_bytes(cleaned, None, false, fallback_charset);
        let email = email.trim();
        if email.contains('@') && !email.contains(char::is_whitespace) {
            let comment_name = if stripped.comments.is_empty() {
                None
            } else {
                let mut joined = Vec::new();
                for comment in &stripped.comments {
                    let c = trim_ascii_ws(comment);
                    if !c.is_empty() {
                        if !joined.is_empty() {
                            joined.push(b' ');
                        }
                        joined.extend_from_slice(c);
                    }
                }
                let decoded = decode_header_bytes(&joined, fallback_charset);
                sanitize_comment_display_name(&decoded)
            };
            out.push(EmailAddress::new(comment_name, email));
        }
    }
    out
}

fn unquote_header_phrase(bytes: &[u8]) -> Vec<u8> {
    if bytes.len() >= 2 && bytes.first() == Some(&b'"') && bytes.last() == Some(&b'"') {
        let inner = &bytes[1..bytes.len() - 1];
        let mut unescaped = Vec::with_capacity(inner.len());
        let mut i = 0;
        while i < inner.len() {
            if inner[i] == b'\\' && i + 1 < inner.len() {
                unescaped.push(inner[i + 1]);
                i += 2;
            } else {
                unescaped.push(inner[i]);
                i += 1;
            }
        }
        unescaped
    } else {
        bytes.to_vec()
    }
}

fn decode_part_attachment_name(
    part: &MessagePart<'_>,
    fallback_charset: Option<&str>,
) -> Option<String> {
    let parsed_name = part.attachment_name();
    let raw_headers = extract_unfolded_headers(part.raw_headers());
    let has_raw_non_ascii = raw_headers.iter().any(|(name, val)| {
        matches!(name.as_str(), "content-disposition" | "content-type")
            && raw_header_needs_custom_decode(val)
    });
    let parsed_is_clean = parsed_name.is_some_and(|n| !n.contains('\u{FFFD}') && !n.contains("=?"));

    if parsed_is_clean && !has_raw_non_ascii {
        return parsed_name.map(ToString::to_string);
    }

    for (header_name, param_name) in [
        ("content-disposition", "filename"),
        ("content-type", "name"),
    ] {
        if let Some((_, raw_val)) = raw_headers.iter().find(|(n, _)| n == header_name)
            && let Some(raw_param) = extract_mime_param_bytes(raw_val, param_name)
        {
            let decoded = decode_header_bytes(&raw_param, fallback_charset);
            let trimmed = decoded.trim();
            if !trimmed.is_empty() && !trimmed.contains('\u{FFFD}') {
                return Some(trimmed.to_string());
            }
        }
    }

    parsed_name.map(|name| {
        if name.contains("=?") {
            decode_header_bytes(name.as_bytes(), fallback_charset)
        } else {
            name.to_string()
        }
    })
}

fn extract_mime_param_bytes(header_val: &[u8], param_name: &str) -> Option<Vec<u8>> {
    let needle = param_name.as_bytes();
    let mut i = 0;
    while i + needle.len() < header_val.len() {
        if header_val[i..i + needle.len()].eq_ignore_ascii_case(needle) {
            let valid_before = i == 0 || matches!(header_val[i - 1], b';' | b' ' | b'\t');
            if valid_before {
                let mut j = i + needle.len();
                while j < header_val.len() && header_val[j].is_ascii_whitespace() {
                    j += 1;
                }
                if j < header_val.len() && header_val[j] == b'=' {
                    j += 1;
                    while j < header_val.len() && header_val[j].is_ascii_whitespace() {
                        j += 1;
                    }
                    if j < header_val.len() && header_val[j] == b'"' {
                        j += 1;
                        let mut val = Vec::new();
                        while j < header_val.len() {
                            if header_val[j] == b'\\' && j + 1 < header_val.len() {
                                val.push(header_val[j + 1]);
                                j += 2;
                            } else if header_val[j] == b'"' {
                                break;
                            } else {
                                val.push(header_val[j]);
                                j += 1;
                            }
                        }
                        if !val.is_empty() {
                            return Some(val);
                        }
                    } else {
                        let start = j;
                        while j < header_val.len() && header_val[j] != b';' {
                            j += 1;
                        }
                        let val = trim_ascii_ws(&header_val[start..j]);
                        if !val.is_empty() {
                            return Some(val.to_vec());
                        }
                    }
                }
            }
        }
        i += 1;
    }
    None
}

enum HeaderSegment {
    Raw(Vec<u8>),
    EncodedWord { charset: String, payload: Vec<u8> },
}

pub fn decode_header_bytes(raw: &[u8], fallback_charset: Option<&str>) -> String {
    let raw = &raw[..raw.len().min(MAX_DECODED_HEADER_BYTES)];
    let mut segments: Vec<HeaderSegment> = Vec::new();
    let mut pos = 0usize;
    let mut next_close_hint: Option<usize> = Some(0);

    while pos < raw.len() {
        if let Some(rel) = raw[pos..].windows(2).position(|w| w == b"=?") {
            let ew_start = pos + rel;
            if let Some(close_hint) = next_close_hint
                && close_hint < ew_start + 2
            {
                next_close_hint = raw[ew_start + 2..]
                    .windows(2)
                    .position(|w| w == b"?=")
                    .map(|offset| ew_start + 2 + offset);
            }
            let Some(close_abs) = next_close_hint else {
                push_raw_segment(&mut segments, &raw[pos..]);
                break;
            };
            if close_abs.saturating_sub(ew_start) <= MAX_ENCODED_WORD_BYTES
                && let Some((charset, payload, ew_end)) = parse_encoded_word(&raw[ew_start..])
            {
                let between = &raw[pos..ew_start];
                let skip_ws = matches!(segments.last(), Some(HeaderSegment::EncodedWord { .. }))
                    && between.iter().all(|b| b.is_ascii_whitespace());
                if !between.is_empty() && !skip_ws {
                    segments.push(HeaderSegment::Raw(between.to_vec()));
                }
                if let Some(HeaderSegment::EncodedWord {
                    charset: prev_charset,
                    payload: prev_payload,
                }) = segments.last_mut()
                    && same_charset_group(prev_charset, &charset)
                {
                    prev_payload.extend_from_slice(&payload);
                } else {
                    segments.push(HeaderSegment::EncodedWord { charset, payload });
                }
                pos = ew_start + ew_end;
                continue;
            }
            let next_pos = ew_start + 2;
            push_raw_segment(&mut segments, &raw[pos..next_pos]);
            pos = next_pos;
        } else {
            push_raw_segment(&mut segments, &raw[pos..]);
            break;
        }
    }

    let mut out = String::new();
    for segment in segments {
        match segment {
            HeaderSegment::Raw(bytes) => {
                out.push_str(&decode_text_bytes(&bytes, None, false, fallback_charset));
            }
            HeaderSegment::EncodedWord { charset, payload } => {
                out.push_str(&decode_text_bytes(
                    &payload,
                    Some(&charset),
                    false,
                    fallback_charset,
                ));
            }
        }
    }
    out
}

fn push_raw_segment(segments: &mut Vec<HeaderSegment>, bytes: &[u8]) {
    if bytes.is_empty() {
        return;
    }
    if let Some(HeaderSegment::Raw(existing)) = segments.last_mut() {
        existing.extend_from_slice(bytes);
    } else {
        segments.push(HeaderSegment::Raw(bytes.to_vec()));
    }
}

fn same_charset_group(a: &str, b: &str) -> bool {
    match (resolve_charset(a), resolve_charset(b)) {
        (Some(ea), Some(eb)) => ea == eb,
        _ => a.eq_ignore_ascii_case(b),
    }
}

fn parse_encoded_word(slice: &[u8]) -> Option<(String, Vec<u8>, usize)> {
    if !slice.starts_with(b"=?") {
        return None;
    }
    let slice = &slice[..slice.len().min(MAX_ENCODED_WORD_BYTES)];
    let rest = &slice[2..];
    let q1 = rest.iter().take(128).position(|&b| b == b'?')?;
    let charset_raw = &rest[..q1];
    if charset_raw.is_empty() || charset_raw.iter().any(|b| b.is_ascii_whitespace()) {
        return None;
    }
    let charset_bytes = charset_raw
        .iter()
        .position(|&b| b == b'*')
        .map_or(charset_raw, |star| &charset_raw[..star]);
    let charset = std::str::from_utf8(charset_bytes).ok()?.to_string();

    let after_q1 = &rest[q1 + 1..];
    if after_q1.len() < 4 || after_q1[1] != b'?' {
        return None;
    }
    let encoding = after_q1[0];
    let text_start = &after_q1[2..];
    let mut end_rel = None;
    let mut idx = 0usize;
    while idx + 1 < text_start.len() {
        let b = text_start[idx];
        if b.is_ascii_whitespace() {
            return None;
        }
        if b == b'?' && text_start[idx + 1] == b'=' {
            end_rel = Some(idx);
            break;
        }
        idx += 1;
    }
    let end_rel = end_rel?;
    let encoded_text = &text_start[..end_rel];

    let payload = match encoding {
        b'B' | b'b' => STANDARD
            .decode(encoded_text)
            .or_else(|_| {
                let unpadded: Vec<u8> = encoded_text
                    .iter()
                    .copied()
                    .filter(|&b| b != b'=')
                    .collect();
                STANDARD_NO_PAD.decode(&unpadded)
            })
            .ok()?,
        b'Q' | b'q' => decode_q_encoding(encoded_text),
        _ => return None,
    };

    let total_len = 2 + q1 + 1 + 2 + end_rel + 2;
    Some((charset, payload, total_len))
}

fn decode_q_encoding(input: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(input.len());
    let mut i = 0;
    while i < input.len() {
        match input[i] {
            b'_' => {
                out.push(b' ');
                i += 1;
            }
            b'=' if i + 2 < input.len() => {
                if let (Some(hi), Some(lo)) = (hex_nibble(input[i + 1]), hex_nibble(input[i + 2])) {
                    out.push((hi << 4) | lo);
                    i += 3;
                } else {
                    out.push(b'=');
                    i += 1;
                }
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    out
}

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}
