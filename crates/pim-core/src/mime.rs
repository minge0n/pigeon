use std::collections::HashMap;
use std::str::FromStr;

use chrono::{DateTime, Utc};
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
};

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

    let rfc_message_id = message.message_id().and_then(normalize_message_id);
    let in_reply_to = message
        .in_reply_to()
        .and_then(|list| list.iter().next())
        .and_then(normalize_message_id);
    let references: Vec<String> = message
        .references()
        .map(|list| list.iter().filter_map(normalize_message_id).collect())
        .unwrap_or_default();

    let from = collect_addresses(message.from());
    let to = collect_addresses(message.to());
    let cc = collect_addresses(message.cc());
    let bcc = collect_addresses(message.bcc());
    let reply_to = collect_addresses(message.reply_to());
    let subject = message.subject().unwrap_or_default().to_string();
    let sent_at = message
        .date()
        .and_then(|dt| DateTime::from_timestamp(dt.to_timestamp(), 0));

    let mut plain_parts: Vec<String> = Vec::new();
    let mut html_parts: Vec<String> = Vec::new();
    let mut cid_map: HashMap<String, InlineResource> = HashMap::new();
    let mut attachments: Vec<ParsedAttachment> = Vec::new();
    let mut calendar_parts: Vec<CalendarInvitePart> = Vec::new();

    for (idx, part) in message.root().parts().enumerate() {
        if matches!(part.kind(), PartKind::Multipart) {
            continue;
        }

        let mime_type = format_mime_type(part.content_type());
        let raw_filename = part.attachment_name();

        if is_attached_email(&part) {
            attachments.push(attached_email(idx, &part, raw_filename));
            continue;
        }

        let is_ics_filename = raw_filename
            .map(|name| name.to_ascii_lowercase().ends_with(".ics"))
            .unwrap_or(false);
        let is_calendar = part.is_content_type("text", "calendar")
            || part.is_content_type("application", "ics")
            || is_ics_filename;

        if is_calendar {
            let raw_ics = part
                .text()
                .map(|t| t.into_owned())
                .unwrap_or_else(|| String::from_utf8_lossy(part.decoded().as_ref()).into_owned());
            let method = part
                .content_type()
                .and_then(|ct| ct.attribute("method"))
                .and_then(|m| ItipMethod::from_str(m).ok())
                .or_else(|| extract_ics_method(&raw_ics));
            let filename = raw_filename.map(normalize_filename_nfc);
            calendar_parts.push(CalendarInvitePart {
                method,
                filename: filename.clone(),
                raw_ics,
            });
        }

        let content_id = part
            .content_id()
            .map(|cid| {
                cid.trim()
                    .trim_matches(|ch| ch == '<' || ch == '>')
                    .to_string()
            })
            .filter(|cid| !cid.is_empty());

        if let Some(cid) = &content_id {
            let bytes = part.decoded().into_owned();
            cid_map.insert(
                cid.to_ascii_lowercase(),
                InlineResource {
                    content_id: cid.clone(),
                    mime_type: mime_type.clone(),
                    filename: raw_filename.map(normalize_filename_nfc),
                    bytes,
                },
            );
        }

        let is_explicit_attachment = part.is_attachment()
            || part
                .content_disposition()
                .is_some_and(|d| d.ctype().eq_ignore_ascii_case("attachment"))
            || (raw_filename.is_some()
                && !part.is_content_type("text", "plain")
                && !part.is_content_type("text", "html"));

        if is_explicit_attachment {
            let bytes = part.decoded().into_owned();
            let sha256_hex = sha256_hex(&bytes);
            let filename = raw_filename
                .map(normalize_filename_nfc)
                .unwrap_or_else(|| format!("part-{idx}"));
            attachments.push(ParsedAttachment {
                part_id: idx.to_string(),
                filename,
                mime_type,
                byte_size: bytes.len() as u64,
                content_id,
                is_inline: part.is_inline(),
                is_calendar_invite: is_calendar,
                sha256_hex,
                bytes,
            });
            continue;
        }

        if part.is_content_type("text", "html") {
            if let Some(html) = part.text() {
                html_parts.push(html.into_owned());
            }
        } else if (part.is_content_type("text", "plain")
            || (part.content_type().is_none() && matches!(part.kind(), PartKind::Text)))
            && let Some(plain) = part.text()
        {
            plain_parts.push(plain.into_owned());
        }
    }

    let text_plain = (!plain_parts.is_empty()).then(|| plain_parts.join("\n"));
    let text_html = (!html_parts.is_empty()).then(|| html_parts.join("\n"));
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
        .subject(draft.subject.as_str());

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
        draft.text_plain.as_str(),
    )];

    if let Some(html) = &draft.text_html {
        alt_parts.push(MimePart::new(
            BuilderContentType::new("text/html").attribute("charset", "UTF-8"),
            html.as_str(),
        ));
    }

    if let Some((method, raw_ics)) = &draft.calendar_part {
        alt_parts.push(MimePart::new(
            BuilderContentType::new("text/calendar")
                .attribute("method", method.as_str())
                .attribute("charset", "UTF-8"),
            raw_ics.as_str(),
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
    BuilderAddress::new_address(addr.name.as_deref(), addr.email.as_str())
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
