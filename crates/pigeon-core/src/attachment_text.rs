use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;
use std::io::Read;
use std::sync::Arc;

use encoding_rs::EUC_KR;
use flate2::read::{DeflateDecoder, ZlibDecoder};
use roxmltree::{Document, Node};

use crate::email_ast::html_to_plain_text;
use crate::ical::parse_icalendar;
use crate::mime::parse_mime_message;
use crate::model::EmailAddress;

pub const MAX_ATTACHMENT_RAW_BYTES: usize = 25 * 1024 * 1024;
pub const MAX_DECOMPRESSED_ARCHIVE_BYTES: usize = 32 * 1024 * 1024;
pub const MAX_OUTPUT_TEXT_BYTES: usize = 256 * 1024;
pub const DEFAULT_ATTACHMENT_MAX_CHARS: usize = 16_000;
pub const MAX_ATTACHMENT_PAGE_CHARS: usize = 24_000;

const MAX_ZIP_ENTRIES: usize = 4_096;
const MAX_SINGLE_ZIP_ENTRY_BYTES: usize = 16 * 1024 * 1024;
const MAX_XLSX_SHARED_STRINGS_TOTAL_BYTES: usize = 4 * 1024 * 1024;
const MAX_SINGLE_PDF_STREAM_BYTES: usize = 8 * 1024 * 1024;
const MAX_PDF_OBJSTM_OBJECTS: usize = 65_536;
const MAX_HTML_INPUT_BYTES: usize = 4 * 1024 * 1024;
const MAX_ICS_INPUT_BYTES: usize = 4 * 1024 * 1024;
const MAX_CMAP_ENTRY_BYTES: usize = 1_024;
const MAX_CMAP_ENTRIES: usize = 65_536;
const MAX_TOTAL_PDF_CMAP_ENTRIES: usize = 131_072;
const MAX_PDF_CONTENT_STREAM_REFS: usize = 65_536;
const MAX_PDF_CONTENT_SCAN_BYTES: usize = MAX_DECOMPRESSED_ARCHIVE_BYTES;
const MAX_PDF_CMAP_SCAN_BYTES: usize = MAX_DECOMPRESSED_ARCHIVE_BYTES;
const MAX_PDF_XOBJECT_DEPTH: usize = 8;
const MAX_PDF_XOBJECT_DRAWS: usize = 65_536;
const MAX_PDF_NAME_LOOKUP_LEN: usize = 256;
const MAX_PDF_GRAPHICS_STATE_DEPTH: usize = 64;
const TRUNCATED_OUTPUT_NOTE: &str = "Extracted text was truncated at the 256 KiB safety limit.";
const OBJSTM_CAP_NOTE: &str =
    "PDF exceeded the 65,536 object safety cap; later pages may be omitted.";
const PDF_BUDGET_EXHAUSTED_NOTE: &str =
    "PDF exceeded the 32 MiB decompression safety limit; later pages or streams were omitted.";
const PDF_CMAP_BUDGET_EXHAUSTED_NOTE: &str =
    "PDF exceeded the ToUnicode CMap safety limit; some font mappings were omitted.";
const PDF_CONTENT_REFS_CAP_NOTE: &str = "PDF exceeded the 65,536 content stream reference safety limit; later pages or streams were omitted.";
const PDF_XOBJECT_DRAWS_CAP_NOTE: &str =
    "PDF exceeded the 65,536 Form XObject draw safety limit; later Form XObjects were omitted.";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AttachmentExtractionKind {
    PlainText,
    Html,
    Calendar,
    Email,
    Docx,
    Xlsx,
    Pptx,
    Pdf,
    Image,
    UnsupportedBinary,
}

impl AttachmentExtractionKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::PlainText => "plain_text",
            Self::Html => "html",
            Self::Calendar => "calendar",
            Self::Email => "email",
            Self::Docx => "docx",
            Self::Xlsx => "xlsx",
            Self::Pptx => "pptx",
            Self::Pdf => "pdf",
            Self::Image => "image",
            Self::UnsupportedBinary => "unsupported_binary",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ImageDimensions {
    pub width: u32,
    pub height: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExtractedAttachmentText {
    pub kind: AttachmentExtractionKind,
    pub text: Option<String>,
    pub image_dimensions: Option<ImageDimensions>,
    pub note: Option<String>,
    pub truncated: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PaginatedText {
    pub slice: String,
    pub offset_chars: usize,
    pub returned_chars: usize,
    pub total_chars: usize,
    pub has_more: bool,
    pub next_offset_chars: Option<usize>,
}

struct BoundedTextBuilder {
    buf: String,
    limit: usize,
    truncated: bool,
}

impl BoundedTextBuilder {
    fn new(limit: usize) -> Self {
        Self {
            buf: String::new(),
            limit,
            truncated: false,
        }
    }

    fn is_empty(&self) -> bool {
        self.buf.is_empty()
    }

    fn is_full(&self) -> bool {
        self.truncated
    }

    fn remaining(&self) -> usize {
        self.limit.saturating_sub(self.buf.len())
    }

    fn mark_truncated(&mut self) {
        self.truncated = true;
    }

    fn ends_with(&self, ch: char) -> bool {
        self.buf.ends_with(ch)
    }

    fn ends_with_space_or_newline(&self) -> bool {
        self.buf.ends_with([' ', '\n'])
    }

    fn push_str(&mut self, s: &str) -> bool {
        if s.is_empty() {
            return !self.is_full();
        }
        if self.buf.len() >= self.limit {
            self.truncated = true;
            return false;
        }
        let remaining = self.limit - self.buf.len();
        if s.len() <= remaining {
            self.buf.push_str(s);
            true
        } else {
            let cut = floor_char_boundary(s, remaining);
            self.buf.push_str(&s[..cut]);
            self.truncated = true;
            false
        }
    }

    fn push_char(&mut self, ch: char) -> bool {
        if self.buf.len().saturating_add(ch.len_utf8()) > self.limit {
            self.truncated = true;
            return false;
        }
        self.buf.push(ch);
        true
    }

    fn push_fmt(&mut self, args: std::fmt::Arguments<'_>) -> bool {
        if self.is_full() {
            return false;
        }
        let mut temp = String::new();
        let _ = temp.write_fmt(args);
        self.push_str(&temp)
    }

    fn finish(self) -> (String, bool) {
        (self.buf, self.truncated)
    }
}

fn floor_char_boundary(s: &str, max_bytes: usize) -> usize {
    let mut idx = max_bytes.min(s.len());
    while idx > 0 && !s.is_char_boundary(idx) {
        idx -= 1;
    }
    idx
}

pub fn extract_attachment_text(
    filename: &str,
    mime_type: &str,
    bytes: &[u8],
) -> Result<ExtractedAttachmentText, String> {
    if bytes.len() > MAX_ATTACHMENT_RAW_BYTES {
        return Err(format!(
            "attachment exceeds the 25 MiB size limit ({} bytes)",
            bytes.len()
        ));
    }

    let kind = classify_attachment(filename, mime_type);
    match kind {
        AttachmentExtractionKind::PlainText => {
            let (text, truncated) = decode_text_bytes_bounded(bytes, MAX_OUTPUT_TEXT_BYTES);
            Ok(build_text_result(kind, Some(text), truncated))
        }
        AttachmentExtractionKind::Html => {
            let (raw_html, input_truncated) =
                decode_text_bytes_bounded(bytes, MAX_HTML_INPUT_BYTES);
            let plain = html_to_plain_text(&raw_html);
            let mut out = BoundedTextBuilder::new(MAX_OUTPUT_TEXT_BYTES);
            out.push_str(&plain);
            if input_truncated {
                out.mark_truncated();
            }
            let (text, truncated) = out.finish();
            Ok(build_text_result(kind, Some(text), truncated))
        }
        AttachmentExtractionKind::Calendar => {
            let (text, truncated) = extract_ics_text(bytes);
            Ok(build_text_result(kind, Some(text), truncated))
        }
        AttachmentExtractionKind::Email => {
            let (text, truncated) = extract_eml_text(bytes)?;
            Ok(build_text_result(kind, Some(text), truncated))
        }
        AttachmentExtractionKind::Docx => {
            let (text, truncated) = extract_docx_text(bytes)?;
            Ok(build_text_result(kind, non_empty_text(text), truncated))
        }
        AttachmentExtractionKind::Xlsx => {
            let (text, truncated) = extract_xlsx_text(bytes)?;
            Ok(build_text_result(kind, non_empty_text(text), truncated))
        }
        AttachmentExtractionKind::Pptx => {
            let (text, truncated) = extract_pptx_text(bytes)?;
            Ok(build_text_result(kind, non_empty_text(text), truncated))
        }
        AttachmentExtractionKind::Pdf => extract_pdf_text(bytes),
        AttachmentExtractionKind::Image => {
            let dims = parse_image_dimensions(bytes);
            let note = match dims {
                Some(d) => format!(
                    "Binary image attachment ({}x{}); image content is not text-extractable.",
                    d.width, d.height
                ),
                None => {
                    "Binary image attachment; image content is not text-extractable.".to_owned()
                }
            };
            Ok(ExtractedAttachmentText {
                kind,
                text: None,
                image_dimensions: dims,
                note: Some(note),
                truncated: false,
            })
        }
        AttachmentExtractionKind::UnsupportedBinary => Ok(ExtractedAttachmentText {
            kind,
            text: None,
            image_dimensions: None,
            note: Some(format!(
                "Binary attachment ({mime_type}) is not text-extractable."
            )),
            truncated: false,
        }),
    }
}

fn build_text_result(
    kind: AttachmentExtractionKind,
    text: Option<String>,
    truncated: bool,
) -> ExtractedAttachmentText {
    let note = truncated.then(|| TRUNCATED_OUTPUT_NOTE.to_owned());
    ExtractedAttachmentText {
        kind,
        text,
        image_dimensions: None,
        note,
        truncated,
    }
}

pub fn paginate_extracted_text(
    full_text: &str,
    offset_chars: usize,
    max_chars: usize,
) -> PaginatedText {
    let total_chars = full_text.chars().count();
    let clamped_max = max_chars.clamp(1, MAX_ATTACHMENT_PAGE_CHARS);

    if offset_chars >= total_chars {
        return PaginatedText {
            slice: String::new(),
            offset_chars,
            returned_chars: 0,
            total_chars,
            has_more: false,
            next_offset_chars: None,
        };
    }

    let start_byte = nth_char_byte_offset(full_text, offset_chars);
    let end_char = offset_chars.saturating_add(clamped_max).min(total_chars);
    let end_byte = nth_char_byte_offset(full_text, end_char);
    let slice = full_text[start_byte..end_byte].to_owned();
    let returned_chars = end_char - offset_chars;
    let has_more = end_char < total_chars;
    let next_offset_chars = has_more.then_some(end_char);

    PaginatedText {
        slice,
        offset_chars,
        returned_chars,
        total_chars,
        has_more,
        next_offset_chars,
    }
}

fn nth_char_byte_offset(s: &str, char_idx: usize) -> usize {
    if char_idx == 0 {
        return 0;
    }
    s.char_indices()
        .nth(char_idx)
        .map_or(s.len(), |(byte_idx, _)| byte_idx)
}

fn non_empty_text(text: String) -> Option<String> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_owned())
    }
}

fn classify_attachment(filename: &str, mime_type: &str) -> AttachmentExtractionKind {
    let mime = mime_type
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    let ext = filename
        .rsplit_once('.')
        .map(|(_, ext)| ext.trim().to_ascii_lowercase())
        .unwrap_or_default();

    if mime == "application/pdf" || ext == "pdf" {
        return AttachmentExtractionKind::Pdf;
    }
    if mime == "application/vnd.openxmlformats-officedocument.wordprocessingml.document"
        || ext == "docx"
    {
        return AttachmentExtractionKind::Docx;
    }
    if mime == "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet" || ext == "xlsx"
    {
        return AttachmentExtractionKind::Xlsx;
    }
    if mime == "application/vnd.openxmlformats-officedocument.presentationml.presentation"
        || ext == "pptx"
    {
        return AttachmentExtractionKind::Pptx;
    }
    if mime == "text/html" || matches!(ext.as_str(), "html" | "htm") {
        return AttachmentExtractionKind::Html;
    }
    if mime == "text/calendar" || ext == "ics" {
        return AttachmentExtractionKind::Calendar;
    }
    if mime == "message/rfc822" || ext == "eml" {
        return AttachmentExtractionKind::Email;
    }
    if mime.starts_with("image/")
        || matches!(
            ext.as_str(),
            "png"
                | "jpg"
                | "jpeg"
                | "gif"
                | "webp"
                | "bmp"
                | "tif"
                | "tiff"
                | "ico"
                | "heic"
                | "heif"
                | "avif"
                | "svg"
        )
    {
        return AttachmentExtractionKind::Image;
    }
    if mime.starts_with("text/")
        || matches!(
            mime.as_str(),
            "application/json"
                | "application/ld+json"
                | "application/xml"
                | "application/xhtml+xml"
                | "application/yaml"
                | "application/x-yaml"
                | "application/toml"
                | "application/javascript"
                | "application/x-javascript"
                | "application/typescript"
                | "application/sql"
                | "application/x-sh"
                | "application/x-shellscript"
                | "application/csv"
                | "application/vcard"
        )
        || matches!(
            ext.as_str(),
            "txt"
                | "md"
                | "markdown"
                | "csv"
                | "tsv"
                | "json"
                | "jsonl"
                | "ndjson"
                | "xml"
                | "yaml"
                | "yml"
                | "toml"
                | "ini"
                | "cfg"
                | "conf"
                | "log"
                | "sql"
                | "rs"
                | "py"
                | "js"
                | "mjs"
                | "cjs"
                | "ts"
                | "tsx"
                | "jsx"
                | "c"
                | "h"
                | "cpp"
                | "cc"
                | "cxx"
                | "hpp"
                | "java"
                | "kt"
                | "go"
                | "sh"
                | "bash"
                | "zsh"
                | "css"
                | "scss"
                | "rb"
                | "php"
                | "swift"
                | "diff"
                | "patch"
                | "vcf"
                | "vcard"
                | "env"
                | "gitignore"
                | "dockerfile"
                | "makefile"
        )
    {
        return AttachmentExtractionKind::PlainText;
    }

    AttachmentExtractionKind::UnsupportedBinary
}

fn decode_text_bytes_bounded(bytes: &[u8], limit: usize) -> (String, bool) {
    if let Some(rest) = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]) {
        return decode_utf8_lossy_bounded(rest, limit);
    }
    if let Some(rest) = bytes.strip_prefix(&[0xFF, 0xFE]) {
        return decode_utf16_bounded(rest, true, limit);
    }
    if let Some(rest) = bytes.strip_prefix(&[0xFE, 0xFF]) {
        return decode_utf16_bounded(rest, false, limit);
    }

    if is_valid_utf8_prefix(bytes, limit) {
        return decode_utf8_lossy_bounded(bytes, limit);
    }

    if looks_like_euc_kr(bytes) {
        return decode_euc_kr_bounded(bytes, limit);
    }

    decode_utf8_lossy_bounded(bytes, limit)
}

fn is_valid_utf8_prefix(bytes: &[u8], limit: usize) -> bool {
    let prefix_len = bytes.len().min(limit);
    let prefix = &bytes[..prefix_len];
    match std::str::from_utf8(prefix) {
        Ok(_) => true,
        Err(err) => err.error_len().is_none() && prefix_len < bytes.len(),
    }
}

fn decode_utf8_lossy_bounded(bytes: &[u8], limit: usize) -> (String, bool) {
    let mut out = BoundedTextBuilder::new(limit);
    let mut cursor = 0usize;
    while cursor < bytes.len() && !out.is_full() {
        let remaining_input = &bytes[cursor..];
        let chunk_len = remaining_input.len().min(out.remaining().clamp(64, 4096));
        let slice = &remaining_input[..chunk_len];
        match std::str::from_utf8(slice) {
            Ok(valid) => {
                cursor += valid.len();
                if !out.push_str(valid) {
                    break;
                }
            }
            Err(err) => {
                let valid_up_to = err.valid_up_to();
                if valid_up_to > 0 {
                    let valid = &slice[..valid_up_to];
                    if let Ok(text) = std::str::from_utf8(valid) {
                        cursor += valid_up_to;
                        if !out.push_str(text) {
                            break;
                        }
                    }
                }
                match err.error_len() {
                    Some(bad_len) => {
                        cursor += bad_len;
                        if !out.push_char(char::REPLACEMENT_CHARACTER) {
                            break;
                        }
                    }
                    None => {
                        let extended_end = (cursor + 4).min(bytes.len());
                        match std::str::from_utf8(&bytes[cursor..extended_end]) {
                            Ok(valid) => {
                                cursor = extended_end;
                                if !out.push_str(valid) {
                                    break;
                                }
                            }
                            Err(ext_err) if ext_err.valid_up_to() > 0 => {
                                let len = ext_err.valid_up_to();
                                if let Ok(text) = std::str::from_utf8(&bytes[cursor..cursor + len])
                                {
                                    cursor += len;
                                    if !out.push_str(text) {
                                        break;
                                    }
                                }
                            }
                            Err(ext_err) => {
                                let step = ext_err
                                    .error_len()
                                    .unwrap_or_else(|| bytes.len().saturating_sub(cursor).max(1));
                                cursor = (cursor + step).min(bytes.len());
                                if !out.push_char(char::REPLACEMENT_CHARACTER) {
                                    break;
                                }
                            }
                        }
                    }
                }
            }
        }
    }
    if cursor < bytes.len() {
        out.mark_truncated();
    }
    out.finish()
}

fn decode_utf16_bounded(rest: &[u8], little_endian: bool, limit: usize) -> (String, bool) {
    let mut out = BoundedTextBuilder::new(limit);
    let pairs = rest.as_chunks::<2>().0;
    let iter = pairs.iter().map(|&pair| {
        if little_endian {
            u16::from_le_bytes(pair)
        } else {
            u16::from_be_bytes(pair)
        }
    });
    for decoded in char::decode_utf16(iter) {
        let ch = decoded.unwrap_or(char::REPLACEMENT_CHARACTER);
        if !out.push_char(ch) {
            break;
        }
    }
    out.finish()
}

fn looks_like_euc_kr(bytes: &[u8]) -> bool {
    let sample_len = bytes.len().min(64 * 1024);
    let sample = &bytes[..sample_len];
    if !sample.iter().any(|&b| b >= 0x80) {
        return false;
    }
    let mut decoder = EUC_KR.new_decoder_without_bom_handling();
    let mut decoded = String::with_capacity(sample_len.min(8 * 1024));
    let mut offset = 0usize;
    let mut chunk_buf = String::with_capacity(4 * 1024);
    let is_complete = sample_len == bytes.len();
    while offset < sample.len() {
        let end = (offset + 2048).min(sample.len());
        let last = is_complete && end == sample.len();
        chunk_buf.clear();
        let (_res, read, had_errors) =
            decoder.decode_to_string(&sample[offset..end], &mut chunk_buf, last);
        if had_errors {
            return false;
        }
        if decoded.len() < 4096 {
            decoded.push_str(&chunk_buf);
        }
        if read == 0 {
            break;
        }
        offset += read;
    }
    decoded
        .chars()
        .any(|ch| matches!(ch as u32, 0xAC00..=0xD7A3 | 0x3131..=0x318E | 0x4E00..=0x9FFF))
}

fn decode_euc_kr_bounded(bytes: &[u8], limit: usize) -> (String, bool) {
    let mut out = BoundedTextBuilder::new(limit);
    let mut decoder = EUC_KR.new_decoder_without_bom_handling();
    let mut chunk_buf = String::with_capacity(8 * 1024);
    let mut offset = 0usize;
    while offset < bytes.len() && !out.is_full() {
        let end = (offset + 4096).min(bytes.len());
        let last = end == bytes.len();
        chunk_buf.clear();
        let (_res, read, _) = decoder.decode_to_string(&bytes[offset..end], &mut chunk_buf, last);
        offset += read;
        if !out.push_str(&chunk_buf) {
            break;
        }
        if read == 0 {
            break;
        }
    }
    if offset < bytes.len() {
        out.mark_truncated();
    }
    out.finish()
}

fn extract_ics_text(bytes: &[u8]) -> (String, bool) {
    let (raw, input_truncated) = decode_text_bytes_bounded(bytes, MAX_ICS_INPUT_BYTES);
    let Ok(parsed) = parse_icalendar(&raw) else {
        let mut out = BoundedTextBuilder::new(MAX_OUTPUT_TEXT_BYTES);
        out.push_str(&raw);
        if input_truncated {
            out.mark_truncated();
        }
        return out.finish();
    };

    let mut out = BoundedTextBuilder::new(MAX_OUTPUT_TEXT_BYTES);
    if let Some(method) = parsed.method {
        let _ = out.push_fmt(format_args!("Calendar Method: {method:?}\n"));
    }
    for (idx, event) in parsed.events.iter().enumerate() {
        if out.is_full() {
            out.mark_truncated();
            break;
        }
        if idx > 0 && !out.push_char('\n') {
            break;
        }
        if !out.push_fmt(format_args!("Event: {}\n", event.summary)) {
            break;
        }
        if !out.push_fmt(format_args!("Start: {}\n", event.start_utc.to_rfc3339())) {
            break;
        }
        if !out.push_fmt(format_args!("End: {}\n", event.end_utc.to_rfc3339())) {
            break;
        }
        if event.is_all_day && !out.push_str("All-day: true\n") {
            break;
        }
        if let Some(location) = event
            .location
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            && !out.push_fmt(format_args!("Location: {location}\n"))
        {
            break;
        }
        if let Some(organizer) = &event.organizer
            && !out.push_fmt(format_args!(
                "Organizer: {}\n",
                format_email_address(organizer)
            ))
        {
            break;
        }
        if !event.attendees.is_empty() {
            let names: Vec<String> = event
                .attendees
                .iter()
                .map(|att| match att.display_name.as_deref().map(str::trim) {
                    Some(name) if !name.is_empty() => format!("{name} <{}>", att.email),
                    _ => att.email.clone(),
                })
                .collect();
            if !out.push_fmt(format_args!("Attendees: {}\n", names.join(", "))) {
                break;
            }
        }
        if let Some(rrule) = event
            .rrule
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            && !out.push_fmt(format_args!("Recurrence: {rrule}\n"))
        {
            break;
        }
        let desc = event.description.trim();
        if !desc.is_empty() && !out.push_fmt(format_args!("Description:\n{desc}\n")) {
            break;
        }
    }
    if input_truncated {
        out.mark_truncated();
    }
    let (text, truncated) = out.finish();
    (text.trim().to_owned(), truncated)
}

fn extract_eml_text(bytes: &[u8]) -> Result<(String, bool), String> {
    let parsed = parse_mime_message(bytes).map_err(|err| format!("failed to parse .eml: {err}"))?;
    let mut out = BoundedTextBuilder::new(MAX_OUTPUT_TEXT_BYTES);
    let _ = out.push_fmt(format_args!("Subject: {}\n", parsed.subject));
    if !parsed.from.is_empty() {
        let _ = out.push_fmt(format_args!(
            "From: {}\n",
            format_email_addresses(&parsed.from)
        ));
    }
    if !parsed.to.is_empty() {
        let _ = out.push_fmt(format_args!("To: {}\n", format_email_addresses(&parsed.to)));
    }
    if !parsed.cc.is_empty() {
        let _ = out.push_fmt(format_args!("Cc: {}\n", format_email_addresses(&parsed.cc)));
    }
    if let Some(sent_at) = parsed.sent_at {
        let _ = out.push_fmt(format_args!("Date: {}\n", sent_at.to_rfc3339()));
    }

    let body = parsed
        .text_plain
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .or_else(|| {
            parsed
                .text_html
                .as_deref()
                .map(html_to_plain_text)
                .filter(|s| !s.trim().is_empty())
        })
        .unwrap_or_default();

    if !body.is_empty() && out.push_char('\n') && out.push_str(&body) {
        let _ = out.push_char('\n');
    }

    let non_inline: Vec<&str> = parsed
        .attachments
        .iter()
        .filter(|a| !a.is_inline)
        .map(|a| a.filename.as_str())
        .collect();
    if !non_inline.is_empty() && !out.is_full() {
        let _ = out.push_fmt(format_args!(
            "\nNested attachments: {}\n",
            non_inline.join(", ")
        ));
    }

    let (text, truncated) = out.finish();
    Ok((text.trim().to_owned(), truncated))
}

fn format_email_address(addr: &EmailAddress) -> String {
    match addr
        .name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(name) => format!("{name} <{}>", addr.email),
        None => addr.email.clone(),
    }
}

fn format_email_addresses(addrs: &[EmailAddress]) -> String {
    addrs
        .iter()
        .map(format_email_address)
        .collect::<Vec<_>>()
        .join(", ")
}

struct ZipEntry {
    name: String,
    compression_method: u16,
    compressed_size: usize,
    uncompressed_size: usize,
    local_header_offset: usize,
}

fn parse_zip_central_directory(bytes: &[u8]) -> Result<Vec<ZipEntry>, String> {
    const EOCD_SIG: [u8; 4] = [0x50, 0x4b, 0x05, 0x06];
    const CD_SIG: [u8; 4] = [0x50, 0x4b, 0x01, 0x02];
    const MIN_EOCD_LEN: usize = 22;

    if bytes.len() < MIN_EOCD_LEN {
        return Err("invalid Office OpenXML archive (truncated)".to_owned());
    }

    let search_start = bytes.len().saturating_sub(MIN_EOCD_LEN + 65_535);
    let eocd_pos = (search_start..=bytes.len() - MIN_EOCD_LEN)
        .rev()
        .find(|&idx| bytes[idx..idx + 4] == EOCD_SIG)
        .ok_or_else(|| "invalid Office OpenXML archive (missing ZIP directory)".to_owned())?;

    let entry_count = usize::from(read_u16_le(bytes, eocd_pos + 10)?);
    if entry_count > MAX_ZIP_ENTRIES {
        return Err(format!(
            "archive exceeds entry count limit ({entry_count} > {MAX_ZIP_ENTRIES})"
        ));
    }
    let cd_size = read_u32_le(bytes, eocd_pos + 12)? as usize;
    let cd_offset = read_u32_le(bytes, eocd_pos + 16)? as usize;
    let cd_end = cd_offset
        .checked_add(cd_size)
        .ok_or_else(|| "ZIP central directory bounds overflow".to_owned())?;
    if cd_end > eocd_pos {
        return Err("invalid ZIP central directory offset".to_owned());
    }

    let mut cursor = cd_offset;
    let mut entries = Vec::with_capacity(entry_count.min(256));
    for _ in 0..entry_count {
        if cursor + 46 > cd_end || bytes[cursor..cursor + 4] != CD_SIG {
            return Err("corrupt ZIP central directory entry".to_owned());
        }
        let compression_method = read_u16_le(bytes, cursor + 10)?;
        let compressed_size = read_u32_le(bytes, cursor + 20)? as usize;
        let uncompressed_size = read_u32_le(bytes, cursor + 24)? as usize;
        let name_len = usize::from(read_u16_le(bytes, cursor + 28)?);
        let extra_len = usize::from(read_u16_le(bytes, cursor + 30)?);
        let comment_len = usize::from(read_u16_le(bytes, cursor + 32)?);
        let local_header_offset = read_u32_le(bytes, cursor + 42)? as usize;

        let name_start = cursor + 46;
        let name_end = name_start + name_len;
        let next_cursor = name_end + extra_len + comment_len;
        if next_cursor > cd_end {
            return Err("corrupt ZIP entry metadata".to_owned());
        }
        let name = String::from_utf8_lossy(&bytes[name_start..name_end]).into_owned();
        entries.push(ZipEntry {
            name,
            compression_method,
            compressed_size,
            uncompressed_size,
            local_header_offset,
        });
        cursor = next_cursor;
    }

    Ok(entries)
}

fn read_zip_entry_bytes(
    archive: &[u8],
    entry: &ZipEntry,
    remaining_budget: &mut usize,
) -> Result<Vec<u8>, String> {
    const LFH_SIG: [u8; 4] = [0x50, 0x4b, 0x03, 0x04];

    if entry.uncompressed_size > *remaining_budget
        || entry.uncompressed_size > MAX_SINGLE_ZIP_ENTRY_BYTES
    {
        return Err("decompressed archive exceeds 32 MiB safety limit".to_owned());
    }

    let lfh = entry.local_header_offset;
    if lfh + 30 > archive.len() || archive[lfh..lfh + 4] != LFH_SIG {
        return Err("corrupt ZIP local file header".to_owned());
    }
    let local_name_len = usize::from(read_u16_le(archive, lfh + 26)?);
    let local_extra_len = usize::from(read_u16_le(archive, lfh + 28)?);
    let data_start = lfh
        .checked_add(30)
        .and_then(|v| v.checked_add(local_name_len))
        .and_then(|v| v.checked_add(local_extra_len))
        .ok_or_else(|| "ZIP entry offset overflow".to_owned())?;
    let data_end = data_start
        .checked_add(entry.compressed_size)
        .ok_or_else(|| "ZIP entry size overflow".to_owned())?;
    if data_end > archive.len() {
        return Err("truncated ZIP entry payload".to_owned());
    }

    let payload = &archive[data_start..data_end];
    let entry_cap = (*remaining_budget).min(MAX_SINGLE_ZIP_ENTRY_BYTES);

    let out = match entry.compression_method {
        0 => {
            if payload.len() > entry_cap {
                return Err("decompressed archive exceeds 32 MiB safety limit".to_owned());
            }
            payload.to_vec()
        }
        8 => read_bounded_deflate(payload, entry_cap)?,
        method => {
            return Err(format!("unsupported ZIP compression method {method}"));
        }
    };

    *remaining_budget = remaining_budget.saturating_sub(out.len());
    Ok(out)
}

fn read_bounded_deflate(compressed: &[u8], limit: usize) -> Result<Vec<u8>, String> {
    let decoder = DeflateDecoder::new(compressed);
    let mut limited = decoder.take((limit as u64).saturating_add(1));
    let mut out = Vec::new();
    limited
        .read_to_end(&mut out)
        .map_err(|err| format!("failed to deflate archive entry: {err}"))?;
    if out.len() > limit {
        return Err("decompressed archive exceeds 32 MiB safety limit".to_owned());
    }
    Ok(out)
}

fn read_u16_le(bytes: &[u8], offset: usize) -> Result<u16, String> {
    let slice = bytes
        .get(offset..offset + 2)
        .ok_or_else(|| "unexpected end of ZIP data".to_owned())?;
    Ok(u16::from_le_bytes([slice[0], slice[1]]))
}

fn read_u32_le(bytes: &[u8], offset: usize) -> Result<u32, String> {
    let slice = bytes
        .get(offset..offset + 4)
        .ok_or_else(|| "unexpected end of ZIP data".to_owned())?;
    Ok(u32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]))
}

fn walk_ooxml_paragraphs(root: Node<'_, '_>, out: &mut BoundedTextBuilder, header: Option<&str>) {
    let mut p_depth = 0usize;
    let mut line_has_text = false;
    let mut pending_newline = false;
    let mut wrote_header = header.is_none();

    let mut cursor = Some(root);
    let mut descending = true;

    while let Some(node) = cursor {
        if out.is_full() {
            break;
        }

        if descending {
            if node.is_element() {
                match node.tag_name().name() {
                    "p" => {
                        if line_has_text {
                            pending_newline = true;
                            line_has_text = false;
                        }
                        p_depth += 1;
                    }
                    "t" if p_depth > 0 => {
                        if let Some(text) = node.text()
                            && !text.is_empty()
                        {
                            if !wrote_header {
                                if let Some(h) = header {
                                    if !out.is_empty() && !out.push_str("\n\n") {
                                        break;
                                    }
                                    if !out.push_str(h) || !out.push_char('\n') {
                                        break;
                                    }
                                }
                                wrote_header = true;
                            }
                            if pending_newline {
                                if !out.push_char('\n') {
                                    break;
                                }
                                pending_newline = false;
                            }
                            if !out.push_str(text) {
                                break;
                            }
                            line_has_text = true;
                        }
                    }
                    "tab" if p_depth > 0 => {
                        if line_has_text && !out.push_char('\t') {
                            break;
                        }
                    }
                    "br" | "cr" if p_depth > 0 && line_has_text => {
                        if !out.push_char('\n') {
                            break;
                        }
                        line_has_text = false;
                        pending_newline = false;
                    }
                    _ => {}
                }
            }

            if let Some(child) = node.first_child() {
                cursor = Some(child);
                continue;
            }
            descending = false;
        } else {
            if node.is_element() && node.tag_name().name() == "p" {
                p_depth = p_depth.saturating_sub(1);
                if line_has_text {
                    pending_newline = true;
                    line_has_text = false;
                }
            }

            if node == root {
                break;
            }
            if let Some(sibling) = node.next_sibling() {
                cursor = Some(sibling);
                descending = true;
            } else {
                cursor = node.parent();
            }
        }
    }
}

fn extract_docx_text(bytes: &[u8]) -> Result<(String, bool), String> {
    let entries = parse_zip_central_directory(bytes)?;
    let mut budget = MAX_DECOMPRESSED_ARCHIVE_BYTES;
    let doc_entry = entries
        .iter()
        .find(|e| e.name.eq_ignore_ascii_case("word/document.xml"))
        .ok_or_else(|| "DOCX archive is missing word/document.xml".to_owned())?;

    let xml_bytes = read_zip_entry_bytes(bytes, doc_entry, &mut budget)?;
    let xml = String::from_utf8_lossy(&xml_bytes);
    let doc = Document::parse(&xml).map_err(|err| format!("invalid DOCX XML: {err}"))?;

    let mut out = BoundedTextBuilder::new(MAX_OUTPUT_TEXT_BYTES);
    walk_ooxml_paragraphs(doc.root(), &mut out, None);
    Ok(out.finish())
}

fn extract_xlsx_text(bytes: &[u8]) -> Result<(String, bool), String> {
    let entries = parse_zip_central_directory(bytes)?;
    let mut budget = MAX_DECOMPRESSED_ARCHIVE_BYTES;

    let (shared_strings, shared_strings_truncated) = match entries
        .iter()
        .find(|e| e.name.eq_ignore_ascii_case("xl/sharedStrings.xml"))
    {
        Some(entry) => {
            let xml_bytes = read_zip_entry_bytes(bytes, entry, &mut budget)?;
            parse_xlsx_shared_strings(&String::from_utf8_lossy(&xml_bytes))?
        }
        None => (Vec::new(), false),
    };

    let sheet_names = match entries
        .iter()
        .find(|e| e.name.eq_ignore_ascii_case("xl/workbook.xml"))
    {
        Some(entry) => {
            let xml_bytes = read_zip_entry_bytes(bytes, entry, &mut budget)?;
            parse_xlsx_sheet_names(&String::from_utf8_lossy(&xml_bytes))
        }
        None => Vec::new(),
    };

    let mut sheets: Vec<(u32, &ZipEntry)> = entries
        .iter()
        .filter_map(|e| {
            let lower = e.name.to_ascii_lowercase();
            let suffix = lower
                .strip_prefix("xl/worksheets/sheet")?
                .strip_suffix(".xml")?;
            let index: u32 = suffix.parse().ok()?;
            Some((index, e))
        })
        .collect();
    sheets.sort_by_key(|(idx, _)| *idx);

    let mut out = BoundedTextBuilder::new(MAX_OUTPUT_TEXT_BYTES);
    for (sheet_pos, (sheet_num, entry)) in sheets.into_iter().enumerate() {
        if out.is_full() {
            out.mark_truncated();
            break;
        }
        let xml_bytes = read_zip_entry_bytes(bytes, entry, &mut budget)?;
        let xml = String::from_utf8_lossy(&xml_bytes);
        let doc = Document::parse(&xml).map_err(|err| format!("invalid XLSX sheet XML: {err}"))?;

        let label = sheet_names
            .get(sheet_pos)
            .cloned()
            .unwrap_or_else(|| format!("Sheet{sheet_num}"));

        extract_xlsx_sheet_rows(
            doc.root(),
            &label,
            &shared_strings,
            shared_strings_truncated,
            &mut out,
        );
    }

    Ok(out.finish())
}

fn extract_xlsx_sheet_rows(
    root: Node<'_, '_>,
    label: &str,
    shared_strings: &[String],
    shared_strings_truncated: bool,
    out: &mut BoundedTextBuilder,
) {
    let mut wrote_sheet_header = false;
    let mut wrote_any_row = false;
    let mut cursor = Some(root);
    let mut descending = true;

    while let Some(node) = cursor {
        if out.is_full() {
            out.mark_truncated();
            break;
        }

        if descending {
            if node.is_element() && node.tag_name().name() == "row" {
                extract_xlsx_row_cells(
                    node,
                    label,
                    shared_strings,
                    shared_strings_truncated,
                    &mut wrote_sheet_header,
                    &mut wrote_any_row,
                    out,
                );
                descending = false;
                continue;
            }
            if let Some(child) = node.first_child() {
                cursor = Some(child);
                continue;
            }
            descending = false;
        } else {
            if node == root {
                break;
            }
            if let Some(sibling) = node.next_sibling() {
                cursor = Some(sibling);
                descending = true;
            } else {
                cursor = node.parent();
            }
        }
    }
}

fn extract_xlsx_row_cells(
    row: Node<'_, '_>,
    label: &str,
    shared_strings: &[String],
    shared_strings_truncated: bool,
    wrote_sheet_header: &mut bool,
    wrote_any_row: &mut bool,
    out: &mut BoundedTextBuilder,
) {
    let mut wrote_cell_in_row = false;
    for cell in row
        .children()
        .filter(|n| n.is_element() && n.tag_name().name() == "c")
    {
        if out.is_full() {
            out.mark_truncated();
            break;
        }
        let cell_type = cell.attribute("t").unwrap_or("");
        let value: Option<std::borrow::Cow<'_, str>> = match cell_type {
            "s" => {
                let idx = cell
                    .children()
                    .find(|n| n.is_element() && n.tag_name().name() == "v")
                    .and_then(|n| n.text())
                    .and_then(|raw| raw.trim().parse::<usize>().ok());
                match idx {
                    Some(i) => match shared_strings.get(i) {
                        Some(s) => Some(std::borrow::Cow::Borrowed(s.as_str())),
                        None => {
                            if shared_strings_truncated {
                                out.mark_truncated();
                            }
                            None
                        }
                    },
                    None => None,
                }
            }
            "inlineStr" => {
                let inline = collect_tag_text_iterative(
                    cell,
                    "t",
                    &["row", "c"],
                    out.remaining().saturating_add(1),
                );
                Some(std::borrow::Cow::Owned(inline))
            }
            "b" => {
                let raw = cell
                    .children()
                    .find(|n| n.is_element() && n.tag_name().name() == "v")
                    .and_then(|n| n.text())
                    .unwrap_or("");
                if raw.trim() == "1" {
                    Some(std::borrow::Cow::Borrowed("TRUE"))
                } else {
                    Some(std::borrow::Cow::Borrowed("FALSE"))
                }
            }
            _ => cell
                .children()
                .find(|n| n.is_element() && n.tag_name().name() == "v")
                .and_then(|n| n.text())
                .map(std::borrow::Cow::Borrowed),
        };

        let Some(val) = value.filter(|v| !v.is_empty()) else {
            continue;
        };

        if !*wrote_sheet_header {
            if !out.is_empty() && !out.push_str("\n\n") {
                break;
            }
            if !out.push_fmt(format_args!("--- Sheet: {label} ---\n")) {
                break;
            }
            *wrote_sheet_header = true;
        }
        if !wrote_cell_in_row {
            if *wrote_any_row && !out.push_char('\n') {
                break;
            }
            wrote_cell_in_row = true;
            *wrote_any_row = true;
        } else if !out.push_char('\t') {
            break;
        }
        if !out.push_str(&val) {
            break;
        }
    }
}

fn parse_xlsx_shared_strings(xml: &str) -> Result<(Vec<String>, bool), String> {
    let doc = Document::parse(xml).map_err(|err| format!("invalid XLSX sharedStrings: {err}"))?;
    let mut strings = Vec::new();
    let mut remaining_bytes = MAX_XLSX_SHARED_STRINGS_TOTAL_BYTES;
    let mut truncated = false;
    let entry_overhead = std::mem::size_of::<String>();

    let root = doc.root();
    let mut cursor = Some(root);
    let mut descending = true;

    while let Some(node) = cursor {
        if descending {
            if node.is_element() && node.tag_name().name() == "si" {
                if remaining_bytes < entry_overhead {
                    truncated = true;
                    break;
                }
                let entry_cap =
                    (remaining_bytes - entry_overhead).min(MAX_OUTPUT_TEXT_BYTES.saturating_add(1));
                let text = collect_tag_text_iterative(node, "t", &["si"], entry_cap);
                let cost = entry_overhead.saturating_add(text.len());
                remaining_bytes = remaining_bytes.saturating_sub(cost);
                strings.push(text);
                if remaining_bytes == 0 {
                    truncated = true;
                    break;
                }
                descending = false;
                continue;
            }
            if let Some(child) = node.first_child() {
                cursor = Some(child);
                continue;
            }
            descending = false;
        } else {
            if node == root {
                break;
            }
            if let Some(sibling) = node.next_sibling() {
                cursor = Some(sibling);
                descending = true;
            } else {
                cursor = node.parent();
            }
        }
    }

    Ok((strings, truncated))
}

fn parse_xlsx_sheet_names(xml: &str) -> Vec<String> {
    let Ok(doc) = Document::parse(xml) else {
        return Vec::new();
    };
    doc.descendants()
        .filter(|n| n.is_element() && n.tag_name().name() == "sheet")
        .filter_map(|n| n.attribute("name").map(str::to_owned))
        .collect()
}

fn extract_pptx_text(bytes: &[u8]) -> Result<(String, bool), String> {
    let entries = parse_zip_central_directory(bytes)?;
    let mut budget = MAX_DECOMPRESSED_ARCHIVE_BYTES;

    let mut slides: Vec<(u32, &ZipEntry)> = entries
        .iter()
        .filter_map(|e| {
            let lower = e.name.to_ascii_lowercase();
            let suffix = lower
                .strip_prefix("ppt/slides/slide")?
                .strip_suffix(".xml")?;
            let index: u32 = suffix.parse().ok()?;
            Some((index, e))
        })
        .collect();
    slides.sort_by_key(|(idx, _)| *idx);

    let mut out = BoundedTextBuilder::new(MAX_OUTPUT_TEXT_BYTES);
    for (slide_num, entry) in slides {
        if out.is_full() {
            out.mark_truncated();
            break;
        }
        let xml_bytes = read_zip_entry_bytes(bytes, entry, &mut budget)?;
        let xml = String::from_utf8_lossy(&xml_bytes);
        let doc = Document::parse(&xml).map_err(|err| format!("invalid PPTX slide XML: {err}"))?;
        let header = format!("--- Slide {slide_num} ---");
        walk_ooxml_paragraphs(doc.root(), &mut out, Some(&header));
    }

    Ok(out.finish())
}

fn collect_tag_text_iterative(
    root: Node<'_, '_>,
    tag: &str,
    skip_tags: &[&str],
    max_bytes: usize,
) -> String {
    let mut out = BoundedTextBuilder::new(max_bytes);
    let mut cursor = root.first_child();
    let mut descending = true;

    while let Some(node) = cursor {
        if out.is_full() {
            break;
        }
        if descending {
            if node.is_element() {
                let name = node.tag_name().name();
                if skip_tags.contains(&name) {
                    descending = false;
                    continue;
                }
                if name == tag
                    && let Some(chunk) = node.text()
                    && !out.push_str(chunk)
                {
                    break;
                }
            }
            if let Some(child) = node.first_child() {
                cursor = Some(child);
                continue;
            }
            descending = false;
        } else {
            if let Some(sibling) = node.next_sibling() {
                cursor = Some(sibling);
                descending = true;
            } else {
                let parent = node.parent();
                if parent == Some(root) {
                    break;
                }
                cursor = parent;
            }
        }
    }

    out.finish().0
}

struct PdfStreamSlice<'a> {
    dict: &'a [u8],
    raw: &'a [u8],
    is_flate: bool,
    exact_length: bool,
}

struct PdfIndirectObject<'a> {
    obj_num: u32,
    gen_num: u16,
    header_bytes: &'a [u8],
    stream: Option<PdfStreamSlice<'a>>,
}

struct UnpackedObjStm {
    buffer: Vec<u8>,
    entries: Vec<(u32, usize, usize)>,
}

#[derive(Clone, Default)]
struct PdfCMap {
    map: HashMap<Vec<u8>, String>,
    has_two_byte_keys: bool,
    has_one_byte_keys: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PdfFontEncoding {
    Default,
    WinAnsi,
    MacRoman,
    UnmappedCid,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CachedPdfEncoding {
    Other,
    WinAnsi,
    MacRoman,
    Identity,
}

#[derive(Clone)]
struct PdfFontInfo {
    to_unicode: Option<Arc<PdfCMap>>,
    encoding: PdfFontEncoding,
}

type PdfFontMap = Arc<HashMap<Vec<u8>, PdfFontInfo>>;
type PdfXObjectMap = Arc<HashMap<Vec<u8>, u32>>;

#[derive(Clone, Default)]
struct ResolvedPageResources {
    fonts: Option<PdfFontMap>,
    xobjects: Option<PdfXObjectMap>,
}

#[derive(Clone, Default)]
struct PdfResourceScope {
    fonts: Vec<PdfFontMap>,
    xobjects: Vec<PdfXObjectMap>,
}

impl PdfResourceScope {
    fn has_fonts(&self) -> bool {
        !self.fonts.is_empty()
    }

    fn get_font(&self, name: &[u8]) -> Option<&PdfFontInfo> {
        self.fonts.iter().rev().find_map(|layer| layer.get(name))
    }

    fn get_xobject(&self, name: &[u8]) -> Option<u32> {
        self.xobjects
            .iter()
            .rev()
            .find_map(|layer| layer.get(name).copied())
    }

    fn push_overlay(&mut self, overlay: &ResolvedPageResources) -> (bool, bool) {
        let pushed_fonts = if let Some(fonts) = &overlay.fonts {
            self.fonts.push(Arc::clone(fonts));
            true
        } else {
            false
        };
        let pushed_xobjects = if let Some(xobjects) = &overlay.xobjects {
            self.xobjects.push(Arc::clone(xobjects));
            true
        } else {
            false
        };
        (pushed_fonts, pushed_xobjects)
    }

    fn pop_overlay(&mut self, pushed: (bool, bool)) {
        if pushed.0 {
            self.fonts.pop();
        }
        if pushed.1 {
            self.xobjects.pop();
        }
    }
}

#[derive(Clone)]
enum CachedXObjectMeta {
    NonForm,
    Form {
        resources: Option<ResolvedPageResources>,
    },
}

struct PdfExtractionState {
    remaining_budget: usize,
    remaining_content_scan_bytes: usize,
    remaining_cmap_scan_bytes: usize,
    remaining_cmap_entries: usize,
    visited_content_stream_refs: usize,
    visited_xobject_draws: usize,
    saw_oversized_stream: bool,
    exhausted_decompression_budget: bool,
    exhausted_cmap_budget: bool,
    had_unmapped_cid: bool,
    hit_objstm_object_cap: bool,
    hit_content_stream_ref_cap: bool,
    hit_xobject_draw_cap: bool,
    decoded_stream_cache: HashMap<u32, Option<Arc<[u8]>>>,
    cmap_cache: HashMap<u32, Option<Arc<PdfCMap>>>,
    encoding_cache: HashMap<u32, CachedPdfEncoding>,
    font_info_cache: HashMap<u32, PdfFontInfo>,
    font_dict_cache: HashMap<u32, Option<PdfFontMap>>,
    xobject_dict_cache: HashMap<u32, Option<PdfXObjectMap>>,
    xobject_meta_cache: HashMap<u32, CachedXObjectMeta>,
    resource_font_cache: HashMap<u32, Option<PdfFontMap>>,
    resource_xobject_cache: HashMap<u32, Option<PdfXObjectMap>>,
    parent_resources_cache: HashMap<u32, ResolvedPageResources>,
    indirect_contents_cache: HashMap<u32, Vec<u32>>,
}

enum PdfDecompressOutcome {
    Ok(Vec<u8>),
    Oversized,
    Corrupt,
}

fn extract_pdf_text(bytes: &[u8]) -> Result<ExtractedAttachmentText, String> {
    let raw_objects = parse_pdf_indirect_objects(bytes);
    let mut state = PdfExtractionState {
        remaining_budget: MAX_DECOMPRESSED_ARCHIVE_BYTES,
        remaining_content_scan_bytes: MAX_PDF_CONTENT_SCAN_BYTES,
        remaining_cmap_scan_bytes: MAX_PDF_CMAP_SCAN_BYTES,
        remaining_cmap_entries: MAX_TOTAL_PDF_CMAP_ENTRIES,
        visited_content_stream_refs: 0,
        visited_xobject_draws: 0,
        saw_oversized_stream: false,
        exhausted_decompression_budget: false,
        exhausted_cmap_budget: false,
        had_unmapped_cid: false,
        hit_objstm_object_cap: false,
        hit_content_stream_ref_cap: false,
        hit_xobject_draw_cap: false,
        decoded_stream_cache: HashMap::new(),
        cmap_cache: HashMap::new(),
        encoding_cache: HashMap::new(),
        font_info_cache: HashMap::new(),
        font_dict_cache: HashMap::new(),
        xobject_dict_cache: HashMap::new(),
        xobject_meta_cache: HashMap::new(),
        resource_font_cache: HashMap::new(),
        resource_xobject_cache: HashMap::new(),
        parent_resources_cache: HashMap::new(),
        indirect_contents_cache: HashMap::new(),
    };

    let unpacked_objstms = unpack_pdf_object_streams(&raw_objects, &mut state);

    let mut objects: Vec<PdfIndirectObject<'_>> = Vec::with_capacity(raw_objects.len());
    let mut by_num: HashMap<u32, usize> = HashMap::with_capacity(raw_objects.len());

    for (raw_idx, obj) in raw_objects.into_iter().enumerate() {
        upsert_pdf_object(&mut objects, &mut by_num, obj);
        if let Some(unpacked) = unpacked_objstms.get(&raw_idx) {
            for &(obj_num, start, end) in &unpacked.entries {
                upsert_pdf_object(
                    &mut objects,
                    &mut by_num,
                    PdfIndirectObject {
                        obj_num,
                        gen_num: 0,
                        header_bytes: &unpacked.buffer[start..end],
                        stream: None,
                    },
                );
            }
        }
    }

    let page_indices: Vec<usize> = objects
        .iter()
        .enumerate()
        .filter(|(_, obj)| is_pdf_page_dict(obj.header_bytes))
        .map(|(idx, _)| idx)
        .collect();

    let mut out = BoundedTextBuilder::new(MAX_OUTPUT_TEXT_BYTES);

    if !page_indices.is_empty() {
        for page_idx in page_indices {
            if out.is_full() {
                out.mark_truncated();
                break;
            }
            let remaining_refs =
                MAX_PDF_CONTENT_STREAM_REFS.saturating_sub(state.visited_content_stream_refs);
            if remaining_refs == 0 {
                state.hit_content_stream_ref_cap = true;
                break;
            }
            let page_dict = objects[page_idx].header_bytes;
            let mut resources =
                resolve_page_resources_cached(page_dict, &objects, &by_num, &mut state);
            let (content_refs, page_refs_capped) =
                parse_pdf_contents_refs(page_dict, &objects, &by_num, &mut state, remaining_refs);

            let mut visited_xobjs = HashSet::new();
            for obj_num in content_refs {
                if out.is_full() {
                    out.mark_truncated();
                    break;
                }
                state.visited_content_stream_refs += 1;
                let Some(&idx) = by_num.get(&obj_num) else {
                    continue;
                };
                let Some(stream) = &objects[idx].stream else {
                    continue;
                };
                let Some(decoded) = decode_pdf_stream_cached(obj_num, stream, &mut state) else {
                    continue;
                };
                if decoded.is_empty() {
                    continue;
                }
                if !consume_content_scan_budget(decoded.len(), &mut state) {
                    break;
                }
                if !out.is_empty() && !out.ends_with('\n') && !out.push_char('\n') {
                    break;
                }
                extract_text_from_pdf_content_stream(
                    &decoded,
                    &mut resources,
                    None,
                    &objects,
                    &by_num,
                    &mut state,
                    &mut out,
                    &mut visited_xobjs,
                    0,
                );
            }
            if !out.is_full() && page_refs_capped {
                state.hit_content_stream_ref_cap = true;
                break;
            }
        }
    } else {
        extract_pdf_fallback_streams(bytes, &mut state, &mut out);
    }

    let (raw_text, out_truncated) = out.finish();
    let truncated = out_truncated
        || state.hit_objstm_object_cap
        || state.exhausted_decompression_budget
        || state.exhausted_cmap_budget
        || state.hit_content_stream_ref_cap
        || state.hit_xobject_draw_cap;
    let cleaned = raw_text.trim().to_owned();
    let readable = !cleaned.is_empty() && is_readable_extracted_text(&cleaned);

    if !readable {
        if state.saw_oversized_stream {
            return Err("PDF FlateDecode stream exceeded safety limit".to_owned());
        }
        let mut notes: Vec<&str> = Vec::new();
        if state.hit_objstm_object_cap {
            notes.push(OBJSTM_CAP_NOTE);
        }
        if state.exhausted_decompression_budget {
            notes.push(PDF_BUDGET_EXHAUSTED_NOTE);
        }
        if state.exhausted_cmap_budget {
            notes.push(PDF_CMAP_BUDGET_EXHAUSTED_NOTE);
        }
        if state.hit_content_stream_ref_cap {
            notes.push(PDF_CONTENT_REFS_CAP_NOTE);
        }
        if state.hit_xobject_draw_cap {
            notes.push(PDF_XOBJECT_DRAWS_CAP_NOTE);
        }
        notes.push(
            "PDF contains no extractable text (it may be scanned/image-only, encrypted, or use embedded fonts without a Unicode map).",
        );
        return Ok(ExtractedAttachmentText {
            kind: AttachmentExtractionKind::Pdf,
            text: None,
            image_dimensions: None,
            note: Some(notes.join(" ")),
            truncated: state.hit_objstm_object_cap
                || state.exhausted_decompression_budget
                || state.exhausted_cmap_budget
                || state.hit_content_stream_ref_cap
                || state.hit_xobject_draw_cap,
        });
    }

    let mut notes: Vec<&str> = Vec::new();
    if out_truncated {
        notes.push(TRUNCATED_OUTPUT_NOTE);
    }
    if state.hit_objstm_object_cap {
        notes.push(OBJSTM_CAP_NOTE);
    }
    if state.exhausted_decompression_budget {
        notes.push(PDF_BUDGET_EXHAUSTED_NOTE);
    }
    if state.exhausted_cmap_budget {
        notes.push(PDF_CMAP_BUDGET_EXHAUSTED_NOTE);
    }
    if state.hit_content_stream_ref_cap {
        notes.push(PDF_CONTENT_REFS_CAP_NOTE);
    }
    if state.hit_xobject_draw_cap {
        notes.push(PDF_XOBJECT_DRAWS_CAP_NOTE);
    }
    if state.had_unmapped_cid {
        notes.push(
            "Some text in this PDF uses embedded fonts without a Unicode map and could not be extracted.",
        );
    }
    let note = (!notes.is_empty()).then(|| notes.join(" "));

    Ok(ExtractedAttachmentText {
        kind: AttachmentExtractionKind::Pdf,
        text: Some(cleaned),
        image_dimensions: None,
        note,
        truncated,
    })
}

fn extract_pdf_fallback_streams(
    bytes: &[u8],
    state: &mut PdfExtractionState,
    out: &mut BoundedTextBuilder,
) {
    let mut standalone_cmaps: Vec<PdfCMap> = Vec::new();
    let mut content_streams: Vec<Vec<u8>> = Vec::new();

    let mut cursor = 0usize;
    while let Some(rel_stream) = find_subsequence(&bytes[cursor..], b"stream") {
        let stream_kw = cursor + rel_stream;
        if stream_kw >= 3 && &bytes[stream_kw - 3..stream_kw] == b"end" {
            cursor = stream_kw + 6;
            continue;
        }
        let mut data_start = stream_kw + 6;
        if bytes.get(data_start..data_start + 2) == Some(b"\r\n") {
            data_start += 2;
        } else if bytes.get(data_start) == Some(&b'\n') || bytes.get(data_start) == Some(&b'\r') {
            data_start += 1;
        } else {
            cursor = stream_kw + 6;
            continue;
        }

        let dict_start = stream_kw.saturating_sub(2_048);
        let dict_window = trim_to_last_pdf_dict(&bytes[dict_start..stream_kw]);
        if state.remaining_budget == 0 {
            if !is_non_text_pdf_stream_dict(dict_window) {
                state.exhausted_decompression_budget = true;
                break;
            }
            cursor = stream_kw + 6;
            continue;
        }
        let is_flate = has_pdf_name_token(dict_window, b"FlateDecode");

        let endstream_pos = locate_endstream(bytes, data_start, dict_window);
        let Some((data_end, exact_length)) = endstream_pos else {
            break;
        };

        let stream = PdfStreamSlice {
            dict: dict_window,
            raw: &bytes[data_start..data_end],
            is_flate,
            exact_length,
        };
        if let Some(decoded) = decode_pdf_stream_if_text(&stream, state) {
            if find_subsequence(&decoded, b"beginbfchar").is_some()
                || find_subsequence(&decoded, b"beginbfrange").is_some()
            {
                if !state.exhausted_cmap_budget && consume_cmap_scan_budget(decoded.len(), state) {
                    let mut cmap = PdfCMap::default();
                    parse_tounicode_cmap(&decoded, &mut cmap, state);
                    if !cmap.map.is_empty() {
                        standalone_cmaps.push(cmap);
                    }
                }
            } else if find_subsequence(&decoded, b"BT").is_some() {
                content_streams.push(decoded);
            }
        }

        cursor = data_end.saturating_add(9).min(bytes.len());
    }

    if standalone_cmaps.len() > 1 {
        state.had_unmapped_cid = true;
        return;
    }

    let single_cmap = standalone_cmaps.first();
    let mut empty_scope = PdfResourceScope::default();
    let empty_by_num = HashMap::new();
    let mut visited = HashSet::new();
    for stream in &content_streams {
        if out.is_full() {
            out.mark_truncated();
            break;
        }
        if !consume_content_scan_budget(stream.len(), state) {
            break;
        }
        if !out.is_empty() && !out.ends_with('\n') && !out.push_char('\n') {
            break;
        }
        extract_text_from_pdf_content_stream(
            stream,
            &mut empty_scope,
            single_cmap,
            &[],
            &empty_by_num,
            state,
            out,
            &mut visited,
            0,
        );
    }
}

fn upsert_pdf_object<'a>(
    objects: &mut Vec<PdfIndirectObject<'a>>,
    by_num: &mut HashMap<u32, usize>,
    obj: PdfIndirectObject<'a>,
) {
    if let Some(&existing_idx) = by_num.get(&obj.obj_num) {
        if obj.gen_num >= objects[existing_idx].gen_num {
            objects[existing_idx] = obj;
        }
    } else {
        let idx = objects.len();
        by_num.insert(obj.obj_num, idx);
        objects.push(obj);
    }
}

fn unpack_pdf_object_streams(
    raw_objects: &[PdfIndirectObject<'_>],
    state: &mut PdfExtractionState,
) -> HashMap<usize, UnpackedObjStm> {
    let mut unpacked = HashMap::new();
    let mut total_unpacked = 0usize;

    for (raw_idx, obj) in raw_objects.iter().enumerate() {
        if pdf_dict_name_value(obj.header_bytes, b"Type") != Some(b"ObjStm") {
            continue;
        }
        if total_unpacked >= MAX_PDF_OBJSTM_OBJECTS {
            state.hit_objstm_object_cap = true;
            break;
        }
        if state.remaining_budget == 0 {
            state.exhausted_decompression_budget = true;
            break;
        }
        let Some(stream) = &obj.stream else {
            continue;
        };
        let Some(count) = parse_direct_pdf_usize(stream.dict, b"N") else {
            continue;
        };
        let Some(first) = parse_direct_pdf_usize(stream.dict, b"First") else {
            continue;
        };
        if count == 0 {
            continue;
        }
        let Some(decoded) = decode_pdf_stream_if_text(stream, state) else {
            continue;
        };
        if first > decoded.len() {
            continue;
        }

        let remaining_cap = MAX_PDF_OBJSTM_OBJECTS.saturating_sub(total_unpacked);
        let limit = count.min(remaining_cap);
        let mut pairs: Vec<(u32, usize)> = Vec::with_capacity(limit.min(1_024));
        let mut tokens = decoded[..first]
            .split(|b| b.is_ascii_whitespace())
            .filter(|s| !s.is_empty());
        while pairs.len() < limit {
            let (Some(num_tok), Some(off_tok)) = (tokens.next(), tokens.next()) else {
                break;
            };
            let (Ok(num_str), Ok(off_str)) =
                (std::str::from_utf8(num_tok), std::str::from_utf8(off_tok))
            else {
                break;
            };
            let (Ok(obj_num), Ok(rel_offset)) = (num_str.parse::<u32>(), off_str.parse::<usize>())
            else {
                break;
            };
            pairs.push((obj_num, rel_offset));
        }
        if count > remaining_cap || (pairs.len() == remaining_cap && tokens.next().is_some()) {
            state.hit_objstm_object_cap = true;
        }

        if pairs.is_empty() {
            continue;
        }

        let mut positioned: Vec<(usize, usize, u32)> = pairs
            .into_iter()
            .enumerate()
            .filter_map(|(order, (obj_num, rel_offset))| {
                let start = first.checked_add(rel_offset)?;
                (start < decoded.len()).then_some((start, order, obj_num))
            })
            .collect();
        positioned.sort_unstable_by_key(|&(start, order, _)| (start, order));
        positioned.dedup_by_key(|entry| entry.0);

        let mut entries = Vec::with_capacity(positioned.len());
        for idx in 0..positioned.len() {
            let (start, _, obj_num) = positioned[idx];
            let end = positioned.get(idx + 1).map_or(decoded.len(), |next| next.0);
            if start < end {
                entries.push((obj_num, start, end));
            }
        }

        if !entries.is_empty() {
            total_unpacked = total_unpacked.saturating_add(entries.len());
            unpacked.insert(
                raw_idx,
                UnpackedObjStm {
                    buffer: decoded,
                    entries,
                },
            );
        }
    }

    unpacked
}

fn parse_pdf_indirect_objects(bytes: &[u8]) -> Vec<PdfIndirectObject<'_>> {
    let mut objects = Vec::new();
    let mut i = 0usize;
    while i < bytes.len() {
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        let Some((obj_num, gen_num, body_start)) = match_indirect_obj_header(bytes, i) else {
            if let Some(next_nl) = bytes[i..].iter().position(|&b| b == b'\n' || b == b'\r') {
                i += next_nl + 1;
            } else {
                break;
            }
            continue;
        };

        let val_start = skip_pdf_ws_and_comments(bytes, body_start);
        let (header_bytes, stream, next_cursor) =
            if bytes.get(val_start..val_start + 2) == Some(b"<<") {
                let Some(dict_end) = find_balanced_pdf_dict_end(bytes, val_start) else {
                    break;
                };
                let after_dict = skip_pdf_ws_and_comments(bytes, dict_end);
                if bytes.get(after_dict..after_dict + 6) == Some(b"stream")
                    && let Some(data_start) = stream_data_start(bytes, after_dict + 6)
                {
                    let dict_slice = &bytes[val_start..dict_end];
                    let Some((data_end, exact_length)) =
                        locate_endstream(bytes, data_start, dict_slice)
                    else {
                        break;
                    };
                    let mut endstream_kw = data_end;
                    while endstream_kw < bytes.len()
                        && matches!(bytes[endstream_kw], b'\r' | b'\n' | b' ' | b'\t')
                    {
                        endstream_kw += 1;
                    }
                    let after_endstream =
                        if bytes.get(endstream_kw..endstream_kw + 9) == Some(b"endstream") {
                            endstream_kw + 9
                        } else {
                            data_end.saturating_add(9).min(bytes.len())
                        };
                    let after_ws = skip_pdf_ws_and_comments(bytes, after_endstream);
                    let obj_end = if bytes.get(after_ws..after_ws + 6) == Some(b"endobj")
                        && bytes
                            .get(after_ws + 6)
                            .is_none_or(|&b| is_pdf_delimiter_or_space(b))
                    {
                        after_ws + 6
                    } else {
                        after_endstream
                    };
                    let is_flate = has_pdf_name_token(dict_slice, b"FlateDecode");
                    (
                        dict_slice,
                        Some(PdfStreamSlice {
                            dict: dict_slice,
                            raw: &bytes[data_start..data_end],
                            is_flate,
                            exact_length,
                        }),
                        obj_end,
                    )
                } else if let Some(end_pos) = find_keyword_token(bytes, dict_end, b"endobj") {
                    (&bytes[val_start..end_pos], None, end_pos + 6)
                } else {
                    break;
                }
            } else if let Some(end_pos) = find_keyword_token(bytes, val_start, b"endobj") {
                (&bytes[val_start..end_pos], None, end_pos + 6)
            } else {
                break;
            };

        objects.push(PdfIndirectObject {
            obj_num,
            gen_num,
            header_bytes,
            stream,
        });
        i = next_cursor;
    }
    objects
}

fn stream_data_start(bytes: &[u8], after_stream_kw: usize) -> Option<usize> {
    if bytes.get(after_stream_kw..after_stream_kw + 2) == Some(b"\r\n") {
        Some(after_stream_kw + 2)
    } else if matches!(bytes.get(after_stream_kw), Some(b'\n' | b'\r')) {
        Some(after_stream_kw + 1)
    } else {
        None
    }
}

fn skip_pdf_ws_and_comments(bytes: &[u8], mut i: usize) -> usize {
    while i < bytes.len() {
        if bytes[i].is_ascii_whitespace() {
            i += 1;
        } else if bytes[i] == b'%' {
            while i < bytes.len() && bytes[i] != b'\n' && bytes[i] != b'\r' {
                i += 1;
            }
        } else {
            break;
        }
    }
    i
}

fn find_balanced_pdf_dict_end(bytes: &[u8], start: usize) -> Option<usize> {
    if bytes.get(start..start + 2) != Some(b"<<") {
        return None;
    }
    let mut i = start;
    let mut depth = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'(' {
            let (_, next_i) = parse_pdf_literal_string(bytes, i);
            i = next_i;
            continue;
        }
        if bytes[i] == b'%' {
            while i < bytes.len() && bytes[i] != b'\n' && bytes[i] != b'\r' {
                i += 1;
            }
            continue;
        }
        if bytes.get(i..i + 2) == Some(b"<<") {
            depth += 1;
            i += 2;
            continue;
        }
        if bytes.get(i..i + 2) == Some(b">>") {
            depth = depth.saturating_sub(1);
            i += 2;
            if depth == 0 {
                return Some(i);
            }
            continue;
        }
        i += 1;
    }
    None
}

fn match_indirect_obj_header(bytes: &[u8], start: usize) -> Option<(u32, u16, usize)> {
    let mut i = start;
    while i < bytes.len() && matches!(bytes[i], b' ' | b'\t') {
        i += 1;
    }
    let num_start = i;
    while i < bytes.len() && bytes[i].is_ascii_digit() {
        i += 1;
    }
    if i == num_start || i - num_start > 10 {
        return None;
    }
    let obj_num = std::str::from_utf8(&bytes[num_start..i])
        .ok()?
        .parse::<u32>()
        .ok()?;
    let ws1 = i;
    while i < bytes.len() && matches!(bytes[i], b' ' | b'\t') {
        i += 1;
    }
    if i == ws1 {
        return None;
    }
    let gen_start = i;
    while i < bytes.len() && bytes[i].is_ascii_digit() {
        i += 1;
    }
    if i == gen_start || i - gen_start > 6 {
        return None;
    }
    let gen_num = std::str::from_utf8(&bytes[gen_start..i])
        .ok()?
        .parse::<u16>()
        .ok()?;
    let ws2 = i;
    while i < bytes.len() && matches!(bytes[i], b' ' | b'\t') {
        i += 1;
    }
    if i == ws2 {
        return None;
    }
    if bytes.get(i..i + 3) != Some(b"obj") {
        return None;
    }
    let after = i + 3;
    if let Some(&next) = bytes.get(after)
        && !is_pdf_delimiter_or_space(next)
    {
        return None;
    }
    Some((obj_num, gen_num, after))
}

fn find_keyword_token(haystack: &[u8], from: usize, keyword: &[u8]) -> Option<usize> {
    let mut cursor = from;
    while cursor < haystack.len() {
        let rel = find_subsequence(&haystack[cursor..], keyword)?;
        let pos = cursor + rel;
        let left_ok = pos == 0 || is_pdf_delimiter_or_space(haystack[pos - 1]);
        let right_pos = pos + keyword.len();
        let right_ok =
            right_pos == haystack.len() || is_pdf_delimiter_or_space(haystack[right_pos]);
        if left_ok && right_ok {
            return Some(pos);
        }
        cursor = pos + 1;
    }
    None
}

fn locate_endstream(bytes: &[u8], data_start: usize, dict: &[u8]) -> Option<(usize, bool)> {
    if let Some(len) = parse_direct_pdf_length(dict)
        && let Some(candidate) = data_start.checked_add(len)
        && candidate <= bytes.len()
    {
        let mut check = candidate;
        while check < bytes.len() && matches!(bytes[check], b'\r' | b'\n' | b' ' | b'\t') {
            check += 1;
        }
        if bytes.get(check..check + 9) == Some(b"endstream") {
            return Some((candidate, true));
        }
    }
    let rel_end = find_subsequence(&bytes[data_start..], b"endstream")?;
    Some((data_start + rel_end, false))
}

fn parse_direct_pdf_length(dict: &[u8]) -> Option<usize> {
    parse_direct_pdf_usize(dict, b"Length")
}

fn parse_direct_pdf_usize(dict: &[u8], key: &[u8]) -> Option<usize> {
    let value = pdf_dict_value_slice(dict, key)?;
    let mut i = 0usize;
    while i < value.len() && value[i].is_ascii_whitespace() {
        i += 1;
    }
    let num_start = i;
    while i < value.len() && value[i].is_ascii_digit() {
        i += 1;
    }
    if i == num_start {
        return None;
    }
    let num: usize = std::str::from_utf8(&value[num_start..i])
        .ok()?
        .parse()
        .ok()?;
    let mut j = i;
    while j < value.len() && value[j].is_ascii_whitespace() {
        j += 1;
    }
    if j < value.len() && value[j].is_ascii_digit() {
        while j < value.len() && value[j].is_ascii_digit() {
            j += 1;
        }
        while j < value.len() && value[j].is_ascii_whitespace() {
            j += 1;
        }
        if value.get(j) == Some(&b'R') {
            return None;
        }
    }
    Some(num)
}

fn trim_to_last_pdf_dict(window: &[u8]) -> &[u8] {
    if let Some(pos) = window.windows(2).rposition(|w| w == b"<<") {
        &window[pos..]
    } else {
        window
    }
}

fn is_non_text_pdf_stream_dict(dict: &[u8]) -> bool {
    if let Some(subtype) = pdf_dict_name_value(dict, b"Subtype")
        && matches!(
            subtype,
            b"Image" | b"CIDFontType0C" | b"OpenType" | b"Type1C" | b"TrueType" | b"XML"
        )
    {
        return true;
    }
    if let Some(obj_type) = pdf_dict_name_value(dict, b"Type")
        && matches!(obj_type, b"Metadata" | b"XRef" | b"FontDescriptor")
    {
        return true;
    }
    if pdf_dict_value_slice(dict, b"Length1").is_some() {
        return true;
    }
    if pdf_dict_value_slice(dict, b"Alternate").is_some()
        && pdf_dict_value_slice(dict, b"N").is_some()
    {
        return true;
    }
    if has_pdf_name_token(dict, b"DCTDecode")
        || has_pdf_name_token(dict, b"JPXDecode")
        || has_pdf_name_token(dict, b"JBIG2Decode")
        || has_pdf_name_token(dict, b"CCITTFaxDecode")
    {
        return true;
    }
    false
}

fn decode_pdf_stream_if_text(
    stream: &PdfStreamSlice<'_>,
    state: &mut PdfExtractionState,
) -> Option<Vec<u8>> {
    if is_non_text_pdf_stream_dict(stream.dict) {
        return None;
    }
    if state.remaining_budget == 0 {
        state.exhausted_decompression_budget = true;
        return None;
    }
    if stream.is_flate {
        let cap = state.remaining_budget.min(MAX_SINGLE_PDF_STREAM_BYTES);
        let budget_limited = state.remaining_budget < MAX_SINGLE_PDF_STREAM_BYTES;
        let budget_before = state.remaining_budget;
        let mut outcome = decompress_pdf_flate(stream.raw, cap, &mut state.remaining_budget);
        if matches!(outcome, PdfDecompressOutcome::Corrupt) {
            let trimmed = trim_trailing_pdf_eol(stream.raw);
            if trimmed.len() < stream.raw.len() {
                let mut retry_budget = budget_before;
                let retry_outcome = decompress_pdf_flate(trimmed, cap, &mut retry_budget);
                state.remaining_budget = state.remaining_budget.min(retry_budget);
                outcome = retry_outcome;
            }
        }
        match outcome {
            PdfDecompressOutcome::Ok(buf) => Some(buf),
            PdfDecompressOutcome::Oversized => {
                state.saw_oversized_stream = true;
                if budget_limited || state.remaining_budget == 0 {
                    state.exhausted_decompression_budget = true;
                }
                None
            }
            PdfDecompressOutcome::Corrupt => None,
        }
    } else {
        let raw = if stream.exact_length {
            stream.raw
        } else {
            trim_trailing_pdf_eol(stream.raw)
        };
        if raw.len() > MAX_SINGLE_PDF_STREAM_BYTES || raw.len() > state.remaining_budget {
            state.saw_oversized_stream = true;
            if raw.len() > state.remaining_budget {
                state.exhausted_decompression_budget = true;
            }
            return None;
        }
        state.remaining_budget = state.remaining_budget.saturating_sub(raw.len());
        Some(raw.to_vec())
    }
}

fn decode_pdf_stream_cached(
    obj_num: u32,
    stream: &PdfStreamSlice<'_>,
    state: &mut PdfExtractionState,
) -> Option<Arc<[u8]>> {
    if let Some(cached) = state.decoded_stream_cache.get(&obj_num) {
        return cached.as_ref().map(Arc::clone);
    }
    let decoded = decode_pdf_stream_if_text(stream, state).map(Arc::<[u8]>::from);
    state
        .decoded_stream_cache
        .insert(obj_num, decoded.as_ref().map(Arc::clone));
    decoded
}

fn consume_content_scan_budget(len: usize, state: &mut PdfExtractionState) -> bool {
    if len == 0 {
        return true;
    }
    if len > state.remaining_content_scan_bytes {
        state.exhausted_decompression_budget = true;
        return false;
    }
    state.remaining_content_scan_bytes -= len;
    true
}

fn consume_cmap_scan_budget(len: usize, state: &mut PdfExtractionState) -> bool {
    if len == 0 {
        return true;
    }
    if len > state.remaining_cmap_scan_bytes {
        state.exhausted_cmap_budget = true;
        return false;
    }
    state.remaining_cmap_scan_bytes -= len;
    true
}

fn is_pdf_page_dict(dict: &[u8]) -> bool {
    pdf_dict_name_value(dict, b"Type") == Some(b"Page")
}

fn resolve_page_resources_cached(
    page_dict: &[u8],
    objects: &[PdfIndirectObject<'_>],
    by_num: &HashMap<u32, usize>,
    state: &mut PdfExtractionState,
) -> PdfResourceScope {
    // ISO 32000-1 §7.7.3.4: /Resources is inherited atomically; a node's own entry replaces ancestors.
    let base = if let Some(res_val) = pdf_dict_value_slice(page_dict, b"Resources") {
        resolve_resources_value(res_val, objects, by_num, state)
    } else if let Some(parent_val) = pdf_dict_value_slice(page_dict, b"Parent")
        && let Some(parent_num) = parse_leading_indirect_ref(parent_val)
    {
        resolve_parent_resources_cached(parent_num, objects, by_num, state)
    } else {
        ResolvedPageResources::default()
    };
    let mut scope = PdfResourceScope::default();
    scope.push_overlay(&base);
    scope
}

fn resolve_parent_resources_cached(
    start_parent_num: u32,
    objects: &[PdfIndirectObject<'_>],
    by_num: &HashMap<u32, usize>,
    state: &mut PdfExtractionState,
) -> ResolvedPageResources {
    let mut chain: Vec<u32> = Vec::new();
    let mut visited: HashSet<u32> = HashSet::new();
    let mut cur = start_parent_num;
    let mut resolved = ResolvedPageResources::default();

    loop {
        if let Some(cached) = state.parent_resources_cache.get(&cur) {
            resolved = cached.clone();
            break;
        }
        if !visited.insert(cur) {
            break;
        }
        let Some(&parent_idx) = by_num.get(&cur) else {
            break;
        };
        let parent_dict = objects[parent_idx].header_bytes;
        chain.push(cur);
        if let Some(res_val) = pdf_dict_value_slice(parent_dict, b"Resources") {
            resolved = resolve_resources_value(res_val, objects, by_num, state);
            break;
        }
        if let Some(grandparent_val) = pdf_dict_value_slice(parent_dict, b"Parent")
            && let Some(grandparent_num) = parse_leading_indirect_ref(grandparent_val)
        {
            cur = grandparent_num;
            continue;
        }
        break;
    }

    for node_num in chain {
        state
            .parent_resources_cache
            .insert(node_num, resolved.clone());
    }
    resolved
}

fn resolve_resources_value(
    res_val: &[u8],
    objects: &[PdfIndirectObject<'_>],
    by_num: &HashMap<u32, usize>,
    state: &mut PdfExtractionState,
) -> ResolvedPageResources {
    let trimmed = skip_pdf_ws(res_val);
    let (res_obj_num, resources_dict) = if !trimmed.starts_with(b"<<")
        && let Some(obj_num) = parse_leading_indirect_ref(trimmed)
        && let Some(&idx) = by_num.get(&obj_num)
    {
        (Some(obj_num), objects[idx].header_bytes)
    } else {
        (None, extract_inline_pdf_dict(res_val))
    };
    let fonts = build_resource_font_map_cached(res_obj_num, resources_dict, objects, by_num, state);
    let xobjects =
        build_resource_xobject_map_cached(res_obj_num, resources_dict, objects, by_num, state);
    ResolvedPageResources { fonts, xobjects }
}

fn extract_inline_pdf_dict(value: &[u8]) -> &[u8] {
    let trimmed = skip_pdf_ws(value);
    if trimmed.starts_with(b"<<") {
        extract_balanced_pdf_dict(trimmed).unwrap_or(trimmed)
    } else {
        b""
    }
}

fn build_resource_font_map_cached(
    res_obj_num: Option<u32>,
    resources_dict: &[u8],
    objects: &[PdfIndirectObject<'_>],
    by_num: &HashMap<u32, usize>,
    state: &mut PdfExtractionState,
) -> Option<PdfFontMap> {
    if let Some(obj_num) = res_obj_num
        && let Some(cached) = state.resource_font_cache.get(&obj_num)
    {
        return cached.clone();
    }
    let fonts = match pdf_dict_value_slice(resources_dict, b"Font") {
        None => None,
        Some(font_val) => {
            let trimmed = skip_pdf_ws(font_val);
            if !trimmed.starts_with(b"<<")
                && let Some(font_dict_obj_num) = parse_leading_indirect_ref(trimmed)
            {
                if let Some(cached) = state.font_dict_cache.get(&font_dict_obj_num) {
                    cached.clone()
                } else {
                    let font_dict = by_num
                        .get(&font_dict_obj_num)
                        .map_or(&b""[..], |&idx| objects[idx].header_bytes);
                    let parsed = parse_font_dict_entries(font_dict, objects, by_num, state);
                    let map = (!parsed.is_empty()).then(|| Arc::new(parsed));
                    state.font_dict_cache.insert(font_dict_obj_num, map.clone());
                    map
                }
            } else {
                let font_dict = extract_inline_pdf_dict(font_val);
                let parsed = parse_font_dict_entries(font_dict, objects, by_num, state);
                (!parsed.is_empty()).then(|| Arc::new(parsed))
            }
        }
    };
    if let Some(obj_num) = res_obj_num {
        state.resource_font_cache.insert(obj_num, fonts.clone());
    }
    fonts
}

fn parse_font_dict_entries(
    font_dict: &[u8],
    objects: &[PdfIndirectObject<'_>],
    by_num: &HashMap<u32, usize>,
    state: &mut PdfExtractionState,
) -> HashMap<Vec<u8>, PdfFontInfo> {
    let mut fonts = HashMap::new();
    for (name, val) in parse_pdf_dict_entries(font_dict) {
        if name.len() > MAX_PDF_NAME_LOOKUP_LEN {
            continue;
        }
        let trimmed = skip_pdf_ws(val);
        if !trimmed.starts_with(b"<<")
            && let Some(font_obj_num) = parse_leading_indirect_ref(trimmed)
        {
            if let Some(cached) = state.font_info_cache.get(&font_obj_num) {
                fonts.insert(name.to_vec(), cached.clone());
                continue;
            }
            let Some(&idx) = by_num.get(&font_obj_num) else {
                continue;
            };
            let resolved_font_dict = objects[idx].header_bytes;
            if resolved_font_dict.is_empty() {
                continue;
            }
            let info = parse_pdf_font_info(resolved_font_dict, objects, by_num, state);
            state.font_info_cache.insert(font_obj_num, info.clone());
            fonts.insert(name.to_vec(), info);
            continue;
        }
        let resolved_font_dict = extract_inline_pdf_dict(val);
        if resolved_font_dict.is_empty() {
            continue;
        }
        let info = parse_pdf_font_info(resolved_font_dict, objects, by_num, state);
        fonts.insert(name.to_vec(), info);
    }
    fonts
}

fn build_resource_xobject_map_cached(
    res_obj_num: Option<u32>,
    resources_dict: &[u8],
    objects: &[PdfIndirectObject<'_>],
    by_num: &HashMap<u32, usize>,
    state: &mut PdfExtractionState,
) -> Option<PdfXObjectMap> {
    if let Some(obj_num) = res_obj_num
        && let Some(cached) = state.resource_xobject_cache.get(&obj_num)
    {
        return cached.clone();
    }
    let xobjects = match pdf_dict_value_slice(resources_dict, b"XObject") {
        None => None,
        Some(xobj_val) => {
            let trimmed = skip_pdf_ws(xobj_val);
            if !trimmed.starts_with(b"<<")
                && let Some(xobj_dict_obj_num) = parse_leading_indirect_ref(trimmed)
            {
                if let Some(cached) = state.xobject_dict_cache.get(&xobj_dict_obj_num) {
                    cached.clone()
                } else {
                    let xobj_dict = by_num
                        .get(&xobj_dict_obj_num)
                        .map_or(&b""[..], |&idx| objects[idx].header_bytes);
                    let parsed = parse_xobject_dict_entries(xobj_dict);
                    let map = (!parsed.is_empty()).then(|| Arc::new(parsed));
                    state
                        .xobject_dict_cache
                        .insert(xobj_dict_obj_num, map.clone());
                    map
                }
            } else {
                let xobj_dict = extract_inline_pdf_dict(xobj_val);
                let parsed = parse_xobject_dict_entries(xobj_dict);
                (!parsed.is_empty()).then(|| Arc::new(parsed))
            }
        }
    };
    if let Some(obj_num) = res_obj_num {
        state
            .resource_xobject_cache
            .insert(obj_num, xobjects.clone());
    }
    xobjects
}

fn parse_xobject_dict_entries(xobj_dict: &[u8]) -> HashMap<Vec<u8>, u32> {
    let mut xobjects = HashMap::new();
    for (name, val) in parse_pdf_dict_entries(xobj_dict) {
        if name.len() > MAX_PDF_NAME_LOOKUP_LEN {
            continue;
        }
        if let Some(obj_num) = parse_leading_indirect_ref(val) {
            xobjects.insert(name.to_vec(), obj_num);
        }
    }
    xobjects
}

fn parse_pdf_font_info(
    font_dict: &[u8],
    objects: &[PdfIndirectObject<'_>],
    by_num: &HashMap<u32, usize>,
    state: &mut PdfExtractionState,
) -> PdfFontInfo {
    let to_unicode = pdf_dict_value_slice(font_dict, b"ToUnicode")
        .and_then(parse_leading_indirect_ref)
        .and_then(|cmap_obj_num| {
            if let Some(cached) = state.cmap_cache.get(&cmap_obj_num) {
                return cached.as_ref().map(Arc::clone);
            }
            if state.exhausted_cmap_budget {
                return None;
            }
            let Some(&idx) = by_num.get(&cmap_obj_num) else {
                state.cmap_cache.insert(cmap_obj_num, None);
                return None;
            };
            let Some(stream) = objects[idx].stream.as_ref() else {
                state.cmap_cache.insert(cmap_obj_num, None);
                return None;
            };
            let Some(decoded) = decode_pdf_stream_cached(cmap_obj_num, stream, state) else {
                state.cmap_cache.insert(cmap_obj_num, None);
                return None;
            };
            if !consume_cmap_scan_budget(decoded.len(), state) {
                return None;
            }
            let mut cmap = PdfCMap::default();
            parse_tounicode_cmap(&decoded, &mut cmap, state);
            let shared = (!cmap.map.is_empty()).then(|| Arc::new(cmap));
            state
                .cmap_cache
                .insert(cmap_obj_num, shared.as_ref().map(Arc::clone));
            shared
        });

    let subtype = pdf_dict_name_value(font_dict, b"Subtype");
    let base_encoding = resolve_pdf_font_encoding(font_dict, objects, by_num, state);

    let encoding = if to_unicode.is_none()
        && (subtype == Some(b"Type0") || base_encoding == CachedPdfEncoding::Identity)
    {
        PdfFontEncoding::UnmappedCid
    } else if base_encoding == CachedPdfEncoding::MacRoman {
        PdfFontEncoding::MacRoman
    } else if base_encoding == CachedPdfEncoding::WinAnsi {
        PdfFontEncoding::WinAnsi
    } else {
        PdfFontEncoding::Default
    };

    PdfFontInfo {
        to_unicode,
        encoding,
    }
}

fn classify_pdf_encoding_name(name: Option<&[u8]>) -> CachedPdfEncoding {
    match name {
        Some(b"Identity-H" | b"Identity-V") => CachedPdfEncoding::Identity,
        Some(b"MacRomanEncoding") => CachedPdfEncoding::MacRoman,
        Some(b"WinAnsiEncoding") => CachedPdfEncoding::WinAnsi,
        _ => CachedPdfEncoding::Other,
    }
}

fn parse_leading_pdf_name(bytes: &[u8]) -> Option<&[u8]> {
    let rest = skip_pdf_ws(bytes).strip_prefix(b"/")?;
    let mut end = 0usize;
    while end < rest.len() && !is_pdf_delimiter_or_space(rest[end]) {
        end += 1;
    }
    (end > 0).then_some(&rest[..end])
}

fn resolve_pdf_font_encoding(
    font_dict: &[u8],
    objects: &[PdfIndirectObject<'_>],
    by_num: &HashMap<u32, usize>,
    state: &mut PdfExtractionState,
) -> CachedPdfEncoding {
    if let Some(name) = pdf_dict_name_value(font_dict, b"Encoding") {
        return classify_pdf_encoding_name(Some(name));
    }
    let Some(enc_val) = pdf_dict_value_slice(font_dict, b"Encoding") else {
        return CachedPdfEncoding::Other;
    };
    let trimmed = skip_pdf_ws(enc_val);
    if !trimmed.starts_with(b"<<")
        && let Some(enc_obj_num) = parse_leading_indirect_ref(trimmed)
    {
        if let Some(&cached) = state.encoding_cache.get(&enc_obj_num) {
            return cached;
        }
        let resolved = match by_num.get(&enc_obj_num) {
            Some(&idx) => {
                let body = objects[idx].header_bytes;
                let name = parse_leading_pdf_name(body)
                    .or_else(|| pdf_dict_name_value(body, b"BaseEncoding"));
                classify_pdf_encoding_name(name)
            }
            None => CachedPdfEncoding::Other,
        };
        state.encoding_cache.insert(enc_obj_num, resolved);
        return resolved;
    }
    let enc_dict = extract_inline_pdf_dict(enc_val);
    classify_pdf_encoding_name(pdf_dict_name_value(enc_dict, b"BaseEncoding"))
}

fn parse_pdf_contents_refs(
    page_dict: &[u8],
    objects: &[PdfIndirectObject<'_>],
    by_num: &HashMap<u32, usize>,
    state: &mut PdfExtractionState,
    limit: usize,
) -> (Vec<u32>, bool) {
    let Some(val) = pdf_dict_value_slice(page_dict, b"Contents") else {
        return (Vec::new(), false);
    };
    let trimmed = skip_pdf_ws(val);
    if let Some(single) = parse_leading_indirect_ref(trimmed) {
        if let Some(cached) = state.indirect_contents_cache.get(&single) {
            if cached.len() > limit {
                return (cached[..limit].to_vec(), true);
            }
            return (cached.clone(), false);
        }
        let refs = if let Some(&idx) = by_num.get(&single) {
            if objects[idx].stream.is_some() {
                vec![single]
            } else {
                let body_start = skip_pdf_ws_and_comments(objects[idx].header_bytes, 0);
                let body = &objects[idx].header_bytes[body_start..];
                if body.starts_with(b"[") {
                    let (refs, capped) = parse_pdf_ref_array(body, limit);
                    if !capped {
                        state.indirect_contents_cache.insert(single, refs.clone());
                    }
                    return (refs, capped);
                }
                Vec::new()
            }
        } else {
            Vec::new()
        };
        state.indirect_contents_cache.insert(single, refs.clone());
        if refs.len() > limit {
            return (refs[..limit].to_vec(), true);
        }
        return (refs, false);
    }
    if trimmed.starts_with(b"[") {
        return parse_pdf_ref_array(trimmed, limit);
    }
    (Vec::new(), false)
}

fn parse_pdf_ref_array(bytes: &[u8], limit: usize) -> (Vec<u32>, bool) {
    let mut refs = Vec::new();
    let mut i = 1usize;
    while i < bytes.len() {
        i = skip_pdf_ws_and_comments(bytes, i);
        if i >= bytes.len() || bytes[i] == b']' {
            break;
        }
        if bytes[i].is_ascii_digit()
            && let Some((num, consumed)) = parse_indirect_ref_with_len(&bytes[i..])
        {
            if refs.len() >= limit {
                return (refs, true);
            }
            refs.push(num);
            i += consumed;
            continue;
        }
        i = skip_pdf_token(bytes, i);
    }
    (refs, false)
}

fn resolve_xobject_meta_cached(
    obj_num: u32,
    objects: &[PdfIndirectObject<'_>],
    by_num: &HashMap<u32, usize>,
    state: &mut PdfExtractionState,
) -> CachedXObjectMeta {
    if let Some(cached) = state.xobject_meta_cache.get(&obj_num) {
        return cached.clone();
    }
    let meta = match by_num
        .get(&obj_num)
        .and_then(|&idx| objects[idx].stream.as_ref())
    {
        Some(xobj_stream) if pdf_dict_name_value(xobj_stream.dict, b"Subtype") == Some(b"Form") => {
            let resources = pdf_dict_value_slice(xobj_stream.dict, b"Resources")
                .map(|val| resolve_resources_value(val, objects, by_num, state))
                .filter(|res| res.fonts.is_some() || res.xobjects.is_some());
            CachedXObjectMeta::Form { resources }
        }
        _ => CachedXObjectMeta::NonForm,
    };
    state.xobject_meta_cache.insert(obj_num, meta.clone());
    meta
}

fn skip_pdf_token(bytes: &[u8], start: usize) -> usize {
    match bytes.get(start) {
        None => start,
        Some(&b'(') => parse_pdf_literal_string(bytes, start).1,
        Some(&b'<') if bytes.get(start + 1) == Some(&b'<') => {
            find_balanced_pdf_dict_end(bytes, start).unwrap_or(bytes.len())
        }
        Some(&b'<') => parse_pdf_hex_string(bytes, start).1,
        Some(&b'[') => {
            let mut i = start + 1;
            let mut depth = 1usize;
            while i < bytes.len() && depth > 0 {
                if bytes[i] == b'(' {
                    i = parse_pdf_literal_string(bytes, i).1;
                } else if bytes[i] == b'%' {
                    while i < bytes.len() && bytes[i] != b'\n' && bytes[i] != b'\r' {
                        i += 1;
                    }
                } else if bytes[i] == b'[' {
                    depth += 1;
                    i += 1;
                } else if bytes[i] == b']' {
                    depth -= 1;
                    i += 1;
                } else {
                    i += 1;
                }
            }
            i
        }
        Some(&b'/') => {
            let mut i = start + 1;
            while i < bytes.len() && !is_pdf_delimiter_or_space(bytes[i]) {
                i += 1;
            }
            i
        }
        Some(&b) if !is_pdf_delimiter_or_space(b) => {
            let mut i = start + 1;
            while i < bytes.len() && !is_pdf_delimiter_or_space(bytes[i]) {
                i += 1;
            }
            i
        }
        Some(_) => start + 1,
    }
}

fn skip_pdf_ws(mut s: &[u8]) -> &[u8] {
    while let Some(&b) = s.first() {
        if b.is_ascii_whitespace() {
            s = &s[1..];
        } else {
            break;
        }
    }
    s
}

fn extract_balanced_pdf_dict(slice: &[u8]) -> Option<&[u8]> {
    let start = find_subsequence(slice, b"<<")?;
    let mut i = start;
    let mut depth = 0usize;
    while i < slice.len() {
        if slice[i] == b'(' {
            let (_, next_i) = parse_pdf_literal_string(slice, i);
            i = next_i;
            continue;
        }
        if slice.get(i..i + 2) == Some(b"<<") {
            depth += 1;
            i += 2;
            continue;
        }
        if slice.get(i..i + 2) == Some(b">>") {
            depth = depth.saturating_sub(1);
            i += 2;
            if depth == 0 {
                return Some(&slice[start..i]);
            }
            continue;
        }
        i += 1;
    }
    Some(&slice[start..])
}

fn pdf_dict_value_slice<'a>(dict: &'a [u8], key: &[u8]) -> Option<&'a [u8]> {
    let inner = strip_outer_dict_delimiters(dict);
    let mut i = 0usize;
    let mut dict_depth = 0usize;
    let mut arr_depth = 0usize;
    while i < inner.len() {
        let b = inner[i];
        if b == b'(' {
            let (_, next_i) = parse_pdf_literal_string(inner, i);
            i = next_i;
            continue;
        }
        if inner.get(i..i + 2) == Some(b"<<") {
            dict_depth += 1;
            i += 2;
            continue;
        }
        if inner.get(i..i + 2) == Some(b">>") {
            dict_depth = dict_depth.saturating_sub(1);
            i += 2;
            continue;
        }
        if b == b'[' {
            arr_depth += 1;
            i += 1;
            continue;
        }
        if b == b']' {
            arr_depth = arr_depth.saturating_sub(1);
            i += 1;
            continue;
        }
        if dict_depth == 0 && arr_depth == 0 && b == b'/' {
            let name_start = i + 1;
            let mut name_end = name_start;
            while name_end < inner.len() && !is_pdf_delimiter_or_space(inner[name_end]) {
                name_end += 1;
            }
            if &inner[name_start..name_end] == key {
                return Some(&inner[name_end..]);
            }
            i = name_end;
            continue;
        }
        i += 1;
    }
    None
}

fn strip_outer_dict_delimiters(dict: &[u8]) -> &[u8] {
    let trimmed = skip_pdf_ws(dict);
    if let Some(after_open) = trimmed.strip_prefix(b"<<") {
        if let Some(balanced) = extract_balanced_pdf_dict(trimmed)
            && balanced.len() >= 4
        {
            return &balanced[2..balanced.len() - 2];
        }
        return after_open;
    }
    trimmed
}

fn pdf_dict_name_value<'a>(dict: &'a [u8], key: &[u8]) -> Option<&'a [u8]> {
    let val = skip_pdf_ws(pdf_dict_value_slice(dict, key)?);
    let rest = val.strip_prefix(b"/")?;
    let mut end = 0usize;
    while end < rest.len() && !is_pdf_delimiter_or_space(rest[end]) {
        end += 1;
    }
    (end > 0).then_some(&rest[..end])
}

fn has_pdf_name_token(bytes: &[u8], name: &[u8]) -> bool {
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'/' {
            let start = i + 1;
            let mut end = start;
            while end < bytes.len() && !is_pdf_delimiter_or_space(bytes[end]) {
                end += 1;
            }
            if &bytes[start..end] == name {
                return true;
            }
            i = end;
        } else {
            i += 1;
        }
    }
    false
}

fn parse_pdf_dict_entries(dict: &[u8]) -> Vec<(&[u8], &[u8])> {
    let inner = strip_outer_dict_delimiters(dict);
    let mut entries = Vec::new();
    let mut i = 0usize;
    while i < inner.len() {
        while i < inner.len() && inner[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= inner.len() || inner[i] != b'/' {
            i += 1;
            continue;
        }
        let name_start = i + 1;
        let mut name_end = name_start;
        while name_end < inner.len() && !is_pdf_delimiter_or_space(inner[name_end]) {
            name_end += 1;
        }
        let key = &inner[name_start..name_end];
        i = name_end;
        while i < inner.len() && inner[i].is_ascii_whitespace() {
            i += 1;
        }
        let val_start = i;
        if inner.get(i..i + 2) == Some(b"<<") {
            if let Some(sub) = extract_balanced_pdf_dict(&inner[i..]) {
                entries.push((key, sub));
                i += sub.len();
                continue;
            }
        } else if let Some((_, consumed)) = parse_indirect_ref_with_len(&inner[i..]) {
            entries.push((key, &inner[val_start..val_start + consumed]));
            i += consumed;
            continue;
        } else {
            while i < inner.len() && inner[i] != b'/' {
                i += 1;
            }
            entries.push((key, &inner[val_start..i]));
            continue;
        }
        i += 1;
    }
    entries
}

fn parse_leading_indirect_ref(bytes: &[u8]) -> Option<u32> {
    parse_indirect_ref_with_len(bytes).map(|(num, _)| num)
}

fn parse_indirect_ref_with_len(bytes: &[u8]) -> Option<(u32, usize)> {
    let mut i = 0usize;
    while i < bytes.len() && bytes[i].is_ascii_whitespace() {
        i += 1;
    }
    let num_start = i;
    while i < bytes.len() && bytes[i].is_ascii_digit() {
        i += 1;
    }
    if i == num_start || i - num_start > 10 {
        return None;
    }
    let obj_num = std::str::from_utf8(&bytes[num_start..i])
        .ok()?
        .parse::<u32>()
        .ok()?;
    let ws1 = i;
    while i < bytes.len() && bytes[i].is_ascii_whitespace() {
        i += 1;
    }
    if i == ws1 {
        return None;
    }
    let gen_start = i;
    while i < bytes.len() && bytes[i].is_ascii_digit() {
        i += 1;
    }
    if i == gen_start || i - gen_start > 6 {
        return None;
    }
    let ws2 = i;
    while i < bytes.len() && bytes[i].is_ascii_whitespace() {
        i += 1;
    }
    if i == ws2 || bytes.get(i) != Some(&b'R') {
        return None;
    }
    let end = i + 1;
    if let Some(&next) = bytes.get(end)
        && !is_pdf_delimiter_or_space(next)
    {
        return None;
    }
    Some((obj_num, end))
}

fn trim_trailing_pdf_eol(mut slice: &[u8]) -> &[u8] {
    if let Some(stripped) = slice.strip_suffix(b"\r\n") {
        slice = stripped;
    } else if let Some(stripped) = slice.strip_suffix(b"\n") {
        slice = stripped;
    } else if let Some(stripped) = slice.strip_suffix(b"\r") {
        slice = stripped;
    }
    slice
}

fn decompress_pdf_flate(
    compressed: &[u8],
    limit: usize,
    remaining_budget: &mut usize,
) -> PdfDecompressOutcome {
    let mut zlib_out = Vec::new();
    let zlib_res = ZlibDecoder::new(compressed)
        .take((limit as u64).saturating_add(1))
        .read_to_end(&mut zlib_out);
    *remaining_budget = remaining_budget.saturating_sub(zlib_out.len());
    if zlib_out.len() > limit {
        return PdfDecompressOutcome::Oversized;
    }
    if zlib_res.is_ok() {
        return PdfDecompressOutcome::Ok(zlib_out);
    }

    if *remaining_budget == 0 {
        return PdfDecompressOutcome::Oversized;
    }

    let raw_limit = limit.min(*remaining_budget);
    let mut raw_out = Vec::new();
    let raw_res = DeflateDecoder::new(compressed)
        .take((raw_limit as u64).saturating_add(1))
        .read_to_end(&mut raw_out);
    *remaining_budget = remaining_budget.saturating_sub(raw_out.len());
    if raw_out.len() > raw_limit {
        return PdfDecompressOutcome::Oversized;
    }
    if raw_res.is_ok() {
        return PdfDecompressOutcome::Ok(raw_out);
    }

    PdfDecompressOutcome::Corrupt
}

enum CMapToken {
    Hex(Vec<u8>),
    ArrayStart,
    ArrayEnd,
    Word(String),
}

fn tokenize_cmap(text: &str) -> Vec<CMapToken> {
    let mut tokens = Vec::new();
    let bytes = text.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        if b.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        if b == b'%' {
            while i < bytes.len() && bytes[i] != b'\n' && bytes[i] != b'\r' {
                i += 1;
            }
            continue;
        }
        if b == b'<' && bytes.get(i + 1) != Some(&b'<') {
            if let Some(rel_end) = bytes[i + 1..].iter().position(|&c| c == b'>') {
                let hex_str = &text[i + 1..i + 1 + rel_end];
                if let Some(decoded) = decode_hex_bytes(hex_str) {
                    tokens.push(CMapToken::Hex(decoded));
                }
                i += rel_end + 2;
                continue;
            }
            break;
        }
        if b == b'[' {
            tokens.push(CMapToken::ArrayStart);
            i += 1;
            continue;
        }
        if b == b']' {
            tokens.push(CMapToken::ArrayEnd);
            i += 1;
            continue;
        }
        let start = i;
        while i < bytes.len()
            && !bytes[i].is_ascii_whitespace()
            && !matches!(bytes[i], b'<' | b'>' | b'[' | b']' | b'%')
        {
            i += 1;
        }
        if i == start {
            i += 1;
            continue;
        }
        tokens.push(CMapToken::Word(text[start..i].to_owned()));
    }
    tokens
}

fn consume_cmap_entry_budget(
    processed_entries: &mut usize,
    state: &mut PdfExtractionState,
) -> bool {
    if *processed_entries >= MAX_CMAP_ENTRIES {
        return false;
    }
    if state.remaining_cmap_entries == 0 {
        state.exhausted_cmap_budget = true;
        return false;
    }
    *processed_entries += 1;
    state.remaining_cmap_entries -= 1;
    true
}

fn insert_cmap_entry(
    cmap: &mut PdfCMap,
    key: Vec<u8>,
    mut value: String,
    processed_entries: &mut usize,
    state: &mut PdfExtractionState,
) -> bool {
    if !consume_cmap_entry_budget(processed_entries, state) {
        return false;
    }
    if key.is_empty() || value.is_empty() {
        return true;
    }
    if value.len() > MAX_CMAP_ENTRY_BYTES {
        let cut = floor_char_boundary(&value, MAX_CMAP_ENTRY_BYTES);
        value.truncate(cut);
    }
    if key.len() == 2 {
        cmap.has_two_byte_keys = true;
    } else if key.len() == 1 {
        cmap.has_one_byte_keys = true;
    }
    cmap.map.insert(key, value);
    true
}

fn parse_tounicode_cmap(data: &[u8], cmap: &mut PdfCMap, state: &mut PdfExtractionState) {
    let text = String::from_utf8_lossy(data);
    let tokens = tokenize_cmap(&text);
    let mut i = 0usize;
    let mut mode = 0u8;
    let mut processed_entries = 0usize;

    while i < tokens.len() && processed_entries < MAX_CMAP_ENTRIES && !state.exhausted_cmap_budget {
        match &tokens[i] {
            CMapToken::Word(w) if w == "beginbfchar" => {
                mode = 1;
                i += 1;
            }
            CMapToken::Word(w) if w == "endbfchar" => {
                mode = 0;
                i += 1;
            }
            CMapToken::Word(w) if w == "beginbfrange" => {
                mode = 2;
                i += 1;
            }
            CMapToken::Word(w) if w == "endbfrange" => {
                mode = 0;
                i += 1;
            }
            CMapToken::Hex(src) if mode == 1 => {
                if let Some(CMapToken::Hex(dst)) = tokens.get(i + 1) {
                    if let Some(decoded) = decode_utf16be_hex(dst) {
                        if !insert_cmap_entry(
                            cmap,
                            src.clone(),
                            decoded,
                            &mut processed_entries,
                            state,
                        ) {
                            break;
                        }
                    } else if !consume_cmap_entry_budget(&mut processed_entries, state) {
                        break;
                    }
                    i += 2;
                } else {
                    i += 1;
                }
            }
            CMapToken::Hex(low_bytes) if mode == 2 => {
                let Some(CMapToken::Hex(high_bytes)) = tokens.get(i + 1) else {
                    i += 1;
                    continue;
                };
                if low_bytes.len() != high_bytes.len()
                    || low_bytes.is_empty()
                    || low_bytes.len() > 2
                {
                    i += 2;
                    continue;
                }
                let start = bytes_to_u32(low_bytes);
                let end = bytes_to_u32(high_bytes);
                let key_len = low_bytes.len();
                match tokens.get(i + 2) {
                    Some(CMapToken::ArrayStart) => {
                        let mut j = i + 3;
                        let mut offset = 0u32;
                        while j < tokens.len()
                            && processed_entries < MAX_CMAP_ENTRIES
                            && !state.exhausted_cmap_budget
                        {
                            match &tokens[j] {
                                CMapToken::ArrayEnd => {
                                    j += 1;
                                    break;
                                }
                                CMapToken::Hex(dst) => {
                                    if let Some(code) = start.checked_add(offset)
                                        && code <= end
                                        && offset <= 4_096
                                    {
                                        if let Some(decoded) = decode_utf16be_hex(dst) {
                                            if !insert_cmap_entry(
                                                cmap,
                                                encode_cmap_key(code, key_len),
                                                decoded,
                                                &mut processed_entries,
                                                state,
                                            ) {
                                                break;
                                            }
                                        } else if !consume_cmap_entry_budget(
                                            &mut processed_entries,
                                            state,
                                        ) {
                                            break;
                                        }
                                    }
                                    offset = offset.saturating_add(1);
                                    j += 1;
                                }
                                _ => {
                                    j += 1;
                                }
                            }
                        }
                        i = j;
                    }
                    Some(CMapToken::Hex(dst_bytes)) => {
                        if end >= start && end - start <= 4_096 {
                            if dst_bytes.len() == 4 {
                                let hi = u16::from_be_bytes([dst_bytes[0], dst_bytes[1]]);
                                let lo = u16::from_be_bytes([dst_bytes[2], dst_bytes[3]]);
                                if (0xD800..=0xDBFF).contains(&hi)
                                    && (0xDC00..=0xDFFF).contains(&lo)
                                {
                                    for offset in 0..=(end - start) {
                                        let Some(code) = start.checked_add(offset) else {
                                            break;
                                        };
                                        let Some(new_lo) = lo.checked_add(offset as u16) else {
                                            break;
                                        };
                                        if !(0xDC00..=0xDFFF).contains(&new_lo) {
                                            break;
                                        }
                                        if let Some(Ok(ch)) =
                                            char::decode_utf16([hi, new_lo]).next()
                                        {
                                            if !insert_cmap_entry(
                                                cmap,
                                                encode_cmap_key(code, key_len),
                                                ch.to_string(),
                                                &mut processed_entries,
                                                state,
                                            ) {
                                                break;
                                            }
                                        } else if !consume_cmap_entry_budget(
                                            &mut processed_entries,
                                            state,
                                        ) {
                                            break;
                                        }
                                    }
                                }
                            } else if dst_bytes.len() <= 2 {
                                let dst_start = bytes_to_u32(dst_bytes);
                                for offset in 0..=(end - start) {
                                    let Some(code) = start.checked_add(offset) else {
                                        break;
                                    };
                                    let Some(dst_code) = dst_start.checked_add(offset) else {
                                        break;
                                    };
                                    if let Some(ch) = char::from_u32(dst_code) {
                                        if !insert_cmap_entry(
                                            cmap,
                                            encode_cmap_key(code, key_len),
                                            ch.to_string(),
                                            &mut processed_entries,
                                            state,
                                        ) {
                                            break;
                                        }
                                    } else if !consume_cmap_entry_budget(
                                        &mut processed_entries,
                                        state,
                                    ) {
                                        break;
                                    }
                                }
                            }
                        }
                        i += 3;
                    }
                    _ => {
                        i += 2;
                    }
                }
            }
            _ => {
                i += 1;
            }
        }
    }
}

fn encode_cmap_key(code: u32, key_len: usize) -> Vec<u8> {
    if key_len == 1 {
        vec![code as u8]
    } else {
        (code as u16).to_be_bytes().to_vec()
    }
}

fn bytes_to_u32(bytes: &[u8]) -> u32 {
    bytes
        .iter()
        .take(4)
        .fold(0u32, |acc, &b| (acc << 8) | u32::from(b))
}

fn decode_utf16be_hex(bytes: &[u8]) -> Option<String> {
    if bytes.is_empty() || !bytes.len().is_multiple_of(2) {
        return None;
    }
    let max_units = MAX_CMAP_ENTRY_BYTES.min(bytes.len() / 2);
    let units: Vec<u16> = bytes[..max_units * 2]
        .as_chunks::<2>()
        .0
        .iter()
        .map(|&pair| u16::from_be_bytes(pair))
        .collect();
    Some(String::from_utf16_lossy(&units))
}

#[derive(Clone)]
enum ActivePdfFont {
    Default,
    Resolved(PdfFontInfo),
    FallbackCmap,
    UnmappedFallback,
}

#[allow(clippy::too_many_arguments)]
fn extract_text_from_pdf_content_stream(
    stream: &[u8],
    resources: &mut PdfResourceScope,
    single_fallback_cmap: Option<&PdfCMap>,
    objects: &[PdfIndirectObject<'_>],
    by_num: &HashMap<u32, usize>,
    state: &mut PdfExtractionState,
    out: &mut BoundedTextBuilder,
    visited_xobjs: &mut HashSet<u32>,
    depth: usize,
) {
    let mut in_text_object = false;
    let mut operands: Vec<PdfOperand<'_>> = Vec::new();
    let mut active_font = if !resources.has_fonts() && single_fallback_cmap.is_some() {
        ActivePdfFont::FallbackCmap
    } else {
        ActivePdfFont::Default
    };
    let mut graphics_state_stack: Vec<ActivePdfFont> = Vec::new();
    let mut overflow_graphics_depth = 0usize;
    let mut first_fallback_font: Option<&[u8]> = None;
    let mut multiple_fallback_fonts = false;
    let mut i = 0usize;

    while i < stream.len() && !out.is_full() {
        let b = stream[i];
        if b.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        if b == b'%' {
            while i < stream.len() && stream[i] != b'\n' && stream[i] != b'\r' {
                i += 1;
            }
            continue;
        }
        if b == b'(' {
            let (raw, next_i) = parse_pdf_literal_string(stream, i);
            operands.push(PdfOperand::Bytes(raw));
            i = next_i;
            continue;
        }
        if b == b'<' {
            if stream.get(i + 1) == Some(&b'<') {
                i += 2;
                continue;
            }
            let (raw, next_i) = parse_pdf_hex_string(stream, i);
            operands.push(PdfOperand::Bytes(raw));
            i = next_i;
            continue;
        }
        if b == b'>' && stream.get(i + 1) == Some(&b'>') {
            i += 2;
            continue;
        }
        if b == b'[' {
            let (arr, next_i) = parse_pdf_array(stream, i);
            operands.push(PdfOperand::Array(arr));
            i = next_i;
            continue;
        }
        if b == b'/' {
            let name_start = i + 1;
            i = name_start;
            while i < stream.len() && !is_pdf_delimiter_or_space(stream[i]) {
                i += 1;
            }
            let name_slice = &stream[name_start..i];
            if name_slice.len() <= MAX_PDF_NAME_LOOKUP_LEN {
                operands.push(PdfOperand::Name(name_slice));
            } else {
                operands.push(PdfOperand::OversizedName);
            }
            continue;
        }

        let start = i;
        while i < stream.len() && !is_pdf_delimiter_or_space(stream[i]) {
            i += 1;
        }
        if i == start {
            i += 1;
            continue;
        }
        let token = &stream[start..i];
        if let Ok(num_str) = std::str::from_utf8(token)
            && let Ok(num) = num_str.parse::<f64>()
        {
            operands.push(PdfOperand::Number(num));
            continue;
        }

        match token {
            b"BT" => {
                in_text_object = true;
            }
            b"ET" => {
                if in_text_object && !out.is_empty() && !out.ends_with('\n') {
                    let _ = out.push_char('\n');
                }
                in_text_object = false;
            }
            b"q" => {
                if graphics_state_stack.len() < MAX_PDF_GRAPHICS_STATE_DEPTH {
                    graphics_state_stack.push(active_font.clone());
                } else {
                    overflow_graphics_depth += 1;
                }
            }
            b"Q" => {
                if overflow_graphics_depth > 0 {
                    overflow_graphics_depth -= 1;
                } else if let Some(saved_font) = graphics_state_stack.pop() {
                    active_font = saved_font;
                }
            }
            b"Tf" => {
                let font_operand = operands.iter().rev().find_map(|op| match op {
                    PdfOperand::Name(n) => Some(Some(*n)),
                    PdfOperand::OversizedName => Some(None),
                    _ => None,
                });
                if let Some(maybe_name) = font_operand {
                    if resources.has_fonts() {
                        active_font = maybe_name
                            .and_then(|name| resources.get_font(name))
                            .cloned()
                            .map_or(ActivePdfFont::Default, ActivePdfFont::Resolved);
                    } else if single_fallback_cmap.is_some() {
                        match maybe_name {
                            None => {
                                multiple_fallback_fonts = true;
                                active_font = ActivePdfFont::UnmappedFallback;
                            }
                            Some(name) => {
                                if !multiple_fallback_fonts {
                                    match first_fallback_font {
                                        None => first_fallback_font = Some(name),
                                        Some(first) if first != name => {
                                            multiple_fallback_fonts = true;
                                        }
                                        Some(_) => {}
                                    }
                                }
                                active_font = if multiple_fallback_fonts {
                                    ActivePdfFont::UnmappedFallback
                                } else {
                                    ActivePdfFont::FallbackCmap
                                };
                            }
                        }
                    } else {
                        active_font = ActivePdfFont::Default;
                    }
                }
            }
            b"Do"
                if depth < MAX_PDF_XOBJECT_DEPTH
                    && !out.is_full()
                    && !state.hit_xobject_draw_cap =>
            {
                if let Some(PdfOperand::Name(xobj_name)) = operands.last()
                    && let Some(obj_num) = resources.get_xobject(xobj_name)
                    && visited_xobjs.insert(obj_num)
                    && let CachedXObjectMeta::Form {
                        resources: form_resources,
                    } = resolve_xobject_meta_cached(obj_num, objects, by_num, state)
                {
                    if state.visited_xobject_draws >= MAX_PDF_XOBJECT_DRAWS {
                        state.hit_xobject_draw_cap = true;
                    } else {
                        state.visited_xobject_draws += 1;
                        if let Some(&idx) = by_num.get(&obj_num)
                            && let Some(xobj_stream) = &objects[idx].stream
                            && let Some(decoded) =
                                decode_pdf_stream_cached(obj_num, xobj_stream, state)
                            && !decoded.is_empty()
                            && consume_content_scan_budget(decoded.len(), state)
                        {
                            let pushed = form_resources
                                .as_ref()
                                .map(|res| resources.push_overlay(res));
                            extract_text_from_pdf_content_stream(
                                &decoded,
                                resources,
                                single_fallback_cmap,
                                objects,
                                by_num,
                                state,
                                out,
                                visited_xobjs,
                                depth + 1,
                            );
                            if let Some(pushed) = pushed {
                                resources.pop_overlay(pushed);
                            }
                        }
                    }
                }
            }
            b"Tj" if in_text_object => {
                if let Some(PdfOperand::Bytes(raw)) = operands.last() {
                    decode_with_active_font(
                        raw,
                        &active_font,
                        single_fallback_cmap,
                        multiple_fallback_fonts,
                        state,
                        out,
                    );
                }
            }
            b"'" | b"\"" if in_text_object => {
                if !out.is_empty() && !out.ends_with('\n') && !out.push_char('\n') {
                    break;
                }
                if let Some(PdfOperand::Bytes(raw)) = operands.last() {
                    decode_with_active_font(
                        raw,
                        &active_font,
                        single_fallback_cmap,
                        multiple_fallback_fonts,
                        state,
                        out,
                    );
                }
            }
            b"TJ" if in_text_object => {
                if let Some(PdfOperand::Array(items)) = operands.last() {
                    for item in items {
                        if out.is_full() {
                            break;
                        }
                        match item {
                            PdfOperand::Bytes(raw) => {
                                decode_with_active_font(
                                    raw,
                                    &active_font,
                                    single_fallback_cmap,
                                    multiple_fallback_fonts,
                                    state,
                                    out,
                                );
                            }
                            PdfOperand::Number(kern)
                                if *kern < -180.0 && !out.ends_with_space_or_newline() =>
                            {
                                let _ = out.push_char(' ');
                            }
                            _ => {}
                        }
                    }
                }
            }
            b"T*" if in_text_object => {
                if !out.is_empty() && !out.ends_with('\n') {
                    let _ = out.push_char('\n');
                }
            }
            b"Td" | b"TD" if in_text_object => {
                let dy = match operands.last() {
                    Some(PdfOperand::Number(val)) => *val,
                    _ => 0.0,
                };
                if dy.abs() > 0.1 && !out.is_empty() && !out.ends_with('\n') {
                    let _ = out.push_char('\n');
                }
            }
            _ => {}
        }
        operands.clear();
    }
}

fn decode_with_active_font(
    raw: &[u8],
    active_font: &ActivePdfFont,
    single_fallback_cmap: Option<&PdfCMap>,
    multiple_fallback_fonts: bool,
    state: &mut PdfExtractionState,
    out: &mut BoundedTextBuilder,
) {
    match active_font {
        ActivePdfFont::Default => {
            decode_pdf_text_bytes_into(raw, None, None, state, out);
        }
        ActivePdfFont::Resolved(font_info) => {
            decode_pdf_text_bytes_into(raw, Some(font_info), None, state, out);
        }
        ActivePdfFont::FallbackCmap if !multiple_fallback_fonts => {
            decode_pdf_text_bytes_into(raw, None, single_fallback_cmap, state, out);
        }
        ActivePdfFont::FallbackCmap | ActivePdfFont::UnmappedFallback => {
            state.had_unmapped_cid = true;
        }
    }
}

enum PdfOperand<'a> {
    Bytes(Vec<u8>),
    Name(&'a [u8]),
    OversizedName,
    Number(f64),
    Array(Vec<PdfOperand<'a>>),
}

fn is_pdf_delimiter_or_space(b: u8) -> bool {
    b.is_ascii_whitespace()
        || matches!(
            b,
            b'(' | b')' | b'<' | b'>' | b'[' | b']' | b'{' | b'}' | b'/' | b'%'
        )
}

fn parse_pdf_literal_string(stream: &[u8], start: usize) -> (Vec<u8>, usize) {
    let mut out = Vec::new();
    let mut i = start + 1;
    let mut depth = 1usize;

    while i < stream.len() && depth > 0 {
        match stream[i] {
            b'\\' => {
                i += 1;
                if i >= stream.len() {
                    break;
                }
                match stream[i] {
                    b'n' => {
                        out.push(b'\n');
                        i += 1;
                    }
                    b'r' => {
                        out.push(b'\r');
                        i += 1;
                    }
                    b't' => {
                        out.push(b'\t');
                        i += 1;
                    }
                    b'b' => {
                        out.push(0x08);
                        i += 1;
                    }
                    b'f' => {
                        out.push(0x0C);
                        i += 1;
                    }
                    b'(' | b')' | b'\\' => {
                        out.push(stream[i]);
                        i += 1;
                    }
                    b'\r' => {
                        i += 1;
                        if stream.get(i) == Some(&b'\n') {
                            i += 1;
                        }
                    }
                    b'\n' => {
                        i += 1;
                    }
                    b'0'..=b'7' => {
                        let mut val = u32::from(stream[i] - b'0');
                        i += 1;
                        for _ in 0..2 {
                            if let Some(&d @ b'0'..=b'7') = stream.get(i) {
                                val = (val << 3) + u32::from(d - b'0');
                                i += 1;
                            } else {
                                break;
                            }
                        }
                        out.push((val & 0xFF) as u8);
                    }
                    other => {
                        out.push(other);
                        i += 1;
                    }
                }
            }
            b'(' => {
                depth += 1;
                out.push(b'(');
                i += 1;
            }
            b')' => {
                depth -= 1;
                if depth > 0 {
                    out.push(b')');
                }
                i += 1;
            }
            other => {
                out.push(other);
                i += 1;
            }
        }
    }

    (out, i)
}

fn parse_pdf_hex_string(stream: &[u8], start: usize) -> (Vec<u8>, usize) {
    let mut i = start + 1;
    let mut hex = String::new();
    while i < stream.len() && stream[i] != b'>' {
        let b = stream[i];
        if b.is_ascii_hexdigit() {
            hex.push(b as char);
        }
        i += 1;
    }
    if i < stream.len() && stream[i] == b'>' {
        i += 1;
    }
    (decode_hex_bytes(&hex).unwrap_or_default(), i)
}

fn decode_hex_bytes(hex: &str) -> Option<Vec<u8>> {
    let digits: Vec<u8> = hex
        .bytes()
        .filter(u8::is_ascii_hexdigit)
        .map(|b| match b {
            b'0'..=b'9' => b - b'0',
            b'a'..=b'f' => b - b'a' + 10,
            b'A'..=b'F' => b - b'A' + 10,
            _ => 0,
        })
        .collect();
    if digits.is_empty() {
        return Some(Vec::new());
    }
    let mut out = Vec::with_capacity(digits.len().div_ceil(2));
    let mut idx = 0;
    while idx < digits.len() {
        let hi = digits[idx];
        let lo = digits.get(idx + 1).copied().unwrap_or(0);
        out.push((hi << 4) | lo);
        idx += 2;
    }
    Some(out)
}

fn parse_pdf_array<'a>(stream: &'a [u8], start: usize) -> (Vec<PdfOperand<'a>>, usize) {
    let mut items = Vec::new();
    let mut i = start + 1;
    while i < stream.len() {
        let b = stream[i];
        if b.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        if b == b']' {
            i += 1;
            break;
        }
        if b == b'(' {
            let (raw, next_i) = parse_pdf_literal_string(stream, i);
            items.push(PdfOperand::Bytes(raw));
            i = next_i;
            continue;
        }
        if b == b'<' && stream.get(i + 1) != Some(&b'<') {
            let (raw, next_i) = parse_pdf_hex_string(stream, i);
            items.push(PdfOperand::Bytes(raw));
            i = next_i;
            continue;
        }
        let tok_start = i;
        while i < stream.len() && !is_pdf_delimiter_or_space(stream[i]) {
            i += 1;
        }
        if i == tok_start {
            i += 1;
            continue;
        }
        if let Ok(s) = std::str::from_utf8(&stream[tok_start..i])
            && let Ok(num) = s.parse::<f64>()
        {
            items.push(PdfOperand::Number(num));
        }
    }
    (items, i)
}

fn decode_pdf_text_bytes_into(
    raw: &[u8],
    font_info: Option<&PdfFontInfo>,
    fallback_cmap: Option<&PdfCMap>,
    state: &mut PdfExtractionState,
    out: &mut BoundedTextBuilder,
) {
    if raw.is_empty() || out.is_full() {
        return;
    }
    if raw.len() >= 2 && raw[0] == 0xFE && raw[1] == 0xFF {
        let pairs = raw[2..].as_chunks::<2>().0;
        for decoded in char::decode_utf16(pairs.iter().map(|&p| u16::from_be_bytes(p))) {
            let ch = decoded.unwrap_or(char::REPLACEMENT_CHARACTER);
            if !out.push_char(ch) {
                break;
            }
        }
        return;
    }

    let active_cmap = font_info
        .and_then(|f| f.to_unicode.as_deref())
        .or(fallback_cmap);

    if let Some(cmap) = active_cmap {
        let mut i = 0usize;
        while i < raw.len() && !out.is_full() {
            if cmap.has_two_byte_keys
                && i + 2 <= raw.len()
                && let Some(ch) = cmap.map.get(&raw[i..i + 2])
            {
                let _ = out.push_str(ch);
                i += 2;
            } else if cmap.has_one_byte_keys
                && let Some(ch) = cmap.map.get(&raw[i..i + 1])
            {
                let _ = out.push_str(ch);
                i += 1;
            } else {
                let b = raw[i];
                if b.is_ascii_graphic() || matches!(b, b' ' | b'\t' | b'\n') {
                    let _ = out.push_char(b as char);
                }
                i += 1;
            }
        }
        return;
    }

    let encoding = font_info.map_or(PdfFontEncoding::Default, |f| f.encoding);
    match encoding {
        PdfFontEncoding::UnmappedCid => {
            state.had_unmapped_cid = true;
        }
        PdfFontEncoding::MacRoman => {
            for &b in raw {
                if let Some(ch) = decode_mac_roman_byte(b)
                    && !out.push_char(ch)
                {
                    break;
                }
            }
        }
        PdfFontEncoding::WinAnsi => {
            for &b in raw {
                if let Some(ch) = decode_win_ansi_byte(b)
                    && !out.push_char(ch)
                {
                    break;
                }
            }
        }
        PdfFontEncoding::Default => {
            if let Ok(utf8) = std::str::from_utf8(raw) {
                for ch in utf8.chars() {
                    if !ch.is_control() || matches!(ch, '\t' | '\n' | '\r') {
                        let mapped = if ch == '\r' { '\n' } else { ch };
                        if !out.push_char(mapped) {
                            break;
                        }
                    }
                }
            } else {
                for &b in raw {
                    if let Some(ch) = decode_win_ansi_byte(b)
                        && !out.push_char(ch)
                    {
                        break;
                    }
                }
            }
        }
    }
}

fn decode_mac_roman_byte(b: u8) -> Option<char> {
    if b < 0x80 {
        return decode_ascii_text_byte(b);
    }
    const MAC_ROMAN_HIGH: [char; 128] = [
        'Ä', 'Å', 'Ç', 'É', 'Ñ', 'Ö', 'Ü', 'á', 'à', 'â', 'ä', 'ã', 'å', 'ç', 'é', 'è', 'ê', 'ë',
        'í', 'ì', 'î', 'ï', 'ñ', 'ó', 'ò', 'ô', 'ö', 'õ', 'ú', 'ù', 'û', 'ü', '†', '°', '¢', '£',
        '§', '•', '¶', 'ß', '®', '©', '™', '´', '¨', '≠', 'Æ', 'Ø', '∞', '±', '≤', '≥', '¥', 'µ',
        '∂', '∑', '∏', 'π', '∫', 'ª', 'º', 'Ω', 'æ', 'ø', '¿', '¡', '¬', '√', 'ƒ', '≈', '∆', '«',
        '»', '…', '\u{00A0}', 'À', 'Ã', 'Õ', 'Œ', 'œ', '–', '—', '“', '”', '‘', '’', '÷', '◊', 'ÿ',
        'Ÿ', '⁄', '€', '‹', '›', 'ﬁ', 'ﬂ', '‡', '·', '‚', '„', '‰', 'Â', 'Ê', 'Á', 'Ë', 'È', 'Í',
        'Î', 'Ï', 'Ì', 'Ó', 'Ô', '\u{F8FF}', 'Ò', 'Ú', 'Û', 'Ù', 'ı', 'ˆ', '˜', '¯', '˘', '˙', '˚',
        '¸', '˝', '˛', 'ˇ',
    ];
    Some(MAC_ROMAN_HIGH[(b - 0x80) as usize])
}

fn decode_win_ansi_byte(b: u8) -> Option<char> {
    if b < 0x80 {
        return decode_ascii_text_byte(b);
    }
    if b >= 0xA0 {
        return Some(b as char);
    }
    const WIN_ANSI_C1: [Option<char>; 32] = [
        Some('€'),
        None,
        Some('‚'),
        Some('ƒ'),
        Some('„'),
        Some('…'),
        Some('†'),
        Some('‡'),
        Some('ˆ'),
        Some('‰'),
        Some('Š'),
        Some('‹'),
        Some('Œ'),
        None,
        Some('Ž'),
        None,
        None,
        Some('‘'),
        Some('’'),
        Some('“'),
        Some('”'),
        Some('•'),
        Some('–'),
        Some('—'),
        Some('˜'),
        Some('™'),
        Some('š'),
        Some('›'),
        Some('œ'),
        None,
        Some('ž'),
        Some('Ÿ'),
    ];
    WIN_ANSI_C1[(b - 0x80) as usize]
}

fn decode_ascii_text_byte(b: u8) -> Option<char> {
    match b {
        0x20..=0x7E => Some(b as char),
        b'\t' | b'\n' => Some(b as char),
        b'\r' => Some('\n'),
        _ => None,
    }
}

fn is_readable_extracted_text(text: &str) -> bool {
    let mut non_ws = 0usize;
    let mut garbage = 0usize;
    for ch in text.chars() {
        if ch.is_whitespace() {
            continue;
        }
        non_ws += 1;
        let code = ch as u32;
        if ch == char::REPLACEMENT_CHARACTER
            || ch.is_control()
            || (0xE000..=0xF8FF).contains(&code)
            || (0xF0000..=0x10FFFF).contains(&code)
        {
            garbage += 1;
        }
    }
    if non_ws == 0 {
        return false;
    }
    garbage.saturating_mul(5) < non_ws.saturating_mul(3)
}

fn find_subsequence(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || needle.len() > haystack.len() {
        return None;
    }
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

fn parse_image_dimensions(bytes: &[u8]) -> Option<ImageDimensions> {
    parse_png_dimensions(bytes)
        .or_else(|| parse_gif_dimensions(bytes))
        .or_else(|| parse_webp_dimensions(bytes))
        .or_else(|| parse_jpeg_dimensions(bytes))
}

fn parse_png_dimensions(bytes: &[u8]) -> Option<ImageDimensions> {
    if bytes.len() < 24 || &bytes[0..8] != b"\x89PNG\r\n\x1a\n" || &bytes[12..16] != b"IHDR" {
        return None;
    }
    let width = u32::from_be_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]);
    let height = u32::from_be_bytes([bytes[20], bytes[21], bytes[22], bytes[23]]);
    Some(ImageDimensions { width, height })
}

fn parse_gif_dimensions(bytes: &[u8]) -> Option<ImageDimensions> {
    if bytes.len() < 10 || (&bytes[0..6] != b"GIF87a" && &bytes[0..6] != b"GIF89a") {
        return None;
    }
    let width = u32::from(u16::from_le_bytes([bytes[6], bytes[7]]));
    let height = u32::from(u16::from_le_bytes([bytes[8], bytes[9]]));
    Some(ImageDimensions { width, height })
}

fn parse_webp_dimensions(bytes: &[u8]) -> Option<ImageDimensions> {
    if bytes.len() < 30 || &bytes[0..4] != b"RIFF" || &bytes[8..12] != b"WEBP" {
        return None;
    }
    match &bytes[12..16] {
        b"VP8X" => {
            let width = 1
                + (u32::from(bytes[24])
                    | (u32::from(bytes[25]) << 8)
                    | (u32::from(bytes[26]) << 16));
            let height = 1
                + (u32::from(bytes[27])
                    | (u32::from(bytes[28]) << 8)
                    | (u32::from(bytes[29]) << 16));
            Some(ImageDimensions { width, height })
        }
        b"VP8L" if bytes.get(20) == Some(&0x2F) => {
            let bits = u32::from_le_bytes([bytes[21], bytes[22], bytes[23], bytes[24]]);
            let width = (bits & 0x3FFF) + 1;
            let height = ((bits >> 14) & 0x3FFF) + 1;
            Some(ImageDimensions { width, height })
        }
        b"VP8 " if bytes.get(23..26) == Some(&[0x9D, 0x01, 0x2A]) => {
            let width = u32::from(u16::from_le_bytes([bytes[26], bytes[27]]) & 0x3FFF);
            let height = u32::from(u16::from_le_bytes([bytes[28], bytes[29]]) & 0x3FFF);
            Some(ImageDimensions { width, height })
        }
        _ => None,
    }
}

fn parse_jpeg_dimensions(bytes: &[u8]) -> Option<ImageDimensions> {
    if bytes.len() < 4 || bytes[0] != 0xFF || bytes[1] != 0xD8 {
        return None;
    }
    let mut i = 2usize;
    while i + 4 < bytes.len() {
        while i < bytes.len() && bytes[i] != 0xFF {
            i += 1;
        }
        while i < bytes.len() && bytes[i] == 0xFF {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        let marker = bytes[i];
        i += 1;
        if marker == 0xD9 || marker == 0xDA {
            break;
        }
        if (0xD0..=0xD8).contains(&marker) || marker == 0x01 {
            continue;
        }
        let len = usize::from(u16::from_be_bytes([*bytes.get(i)?, *bytes.get(i + 1)?]));
        if len < 2 || i + len > bytes.len() {
            break;
        }
        if matches!(
            marker,
            0xC0 | 0xC1
                | 0xC2
                | 0xC3
                | 0xC5
                | 0xC6
                | 0xC7
                | 0xC9
                | 0xCA
                | 0xCB
                | 0xCD
                | 0xCE
                | 0xCF
        ) && len >= 7
        {
            let height = u32::from(u16::from_be_bytes([bytes[i + 3], bytes[i + 4]]));
            let width = u32::from(u16::from_be_bytes([bytes[i + 5], bytes[i + 6]]));
            return Some(ImageDimensions { width, height });
        }
        i += len;
    }
    None
}
