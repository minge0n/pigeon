use std::collections::HashMap;
use std::fmt::Write as _;
use std::io::Read;

use flate2::read::{DeflateDecoder, ZlibDecoder};
use roxmltree::Document;

use crate::email_ast::html_to_plain_text;
use crate::ical::parse_icalendar;
use crate::mime::parse_mime_message;
use crate::model::EmailAddress;

pub const MAX_ATTACHMENT_RAW_BYTES: usize = 25 * 1024 * 1024;
pub const MAX_DECOMPRESSED_ARCHIVE_BYTES: usize = 32 * 1024 * 1024;
pub const DEFAULT_ATTACHMENT_MAX_CHARS: usize = 16_000;
pub const MAX_ATTACHMENT_PAGE_CHARS: usize = 24_000;

const MAX_ZIP_ENTRIES: usize = 4_096;
const MAX_SINGLE_ZIP_ENTRY_BYTES: usize = 16 * 1024 * 1024;
const MAX_SINGLE_PDF_STREAM_BYTES: usize = 8 * 1024 * 1024;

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
            let text = decode_text_bytes(bytes);
            Ok(ExtractedAttachmentText {
                kind,
                text: Some(text),
                image_dimensions: None,
                note: None,
            })
        }
        AttachmentExtractionKind::Html => {
            let raw_html = decode_text_bytes(bytes);
            let plain = html_to_plain_text(&raw_html);
            Ok(ExtractedAttachmentText {
                kind,
                text: Some(plain),
                image_dimensions: None,
                note: None,
            })
        }
        AttachmentExtractionKind::Calendar => {
            let text = extract_ics_text(bytes);
            Ok(ExtractedAttachmentText {
                kind,
                text: Some(text),
                image_dimensions: None,
                note: None,
            })
        }
        AttachmentExtractionKind::Email => {
            let text = extract_eml_text(bytes)?;
            Ok(ExtractedAttachmentText {
                kind,
                text: Some(text),
                image_dimensions: None,
                note: None,
            })
        }
        AttachmentExtractionKind::Docx => {
            let text = extract_docx_text(bytes)?;
            Ok(ExtractedAttachmentText {
                kind,
                text: non_empty_text(text),
                image_dimensions: None,
                note: None,
            })
        }
        AttachmentExtractionKind::Xlsx => {
            let text = extract_xlsx_text(bytes)?;
            Ok(ExtractedAttachmentText {
                kind,
                text: non_empty_text(text),
                image_dimensions: None,
                note: None,
            })
        }
        AttachmentExtractionKind::Pptx => {
            let text = extract_pptx_text(bytes)?;
            Ok(ExtractedAttachmentText {
                kind,
                text: non_empty_text(text),
                image_dimensions: None,
                note: None,
            })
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
            })
        }
        AttachmentExtractionKind::UnsupportedBinary => Ok(ExtractedAttachmentText {
            kind,
            text: None,
            image_dimensions: None,
            note: Some(format!(
                "Binary attachment ({mime_type}) is not text-extractable."
            )),
        }),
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

fn decode_text_bytes(bytes: &[u8]) -> String {
    if let Some(rest) = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]) {
        return String::from_utf8_lossy(rest).into_owned();
    }
    if let Some(rest) = bytes.strip_prefix(&[0xFF, 0xFE]) {
        let units: Vec<u16> = rest
            .as_chunks::<2>()
            .0
            .iter()
            .map(|&pair| u16::from_le_bytes(pair))
            .collect();
        return String::from_utf16_lossy(&units);
    }
    if let Some(rest) = bytes.strip_prefix(&[0xFE, 0xFF]) {
        let units: Vec<u16> = rest
            .as_chunks::<2>()
            .0
            .iter()
            .map(|&pair| u16::from_be_bytes(pair))
            .collect();
        return String::from_utf16_lossy(&units);
    }
    String::from_utf8_lossy(bytes).into_owned()
}

fn extract_ics_text(bytes: &[u8]) -> String {
    let raw = decode_text_bytes(bytes);
    let Ok(parsed) = parse_icalendar(&raw) else {
        return raw;
    };

    let mut out = String::new();
    if let Some(method) = parsed.method {
        let _ = writeln!(&mut out, "Calendar Method: {method:?}");
    }
    for (idx, event) in parsed.events.iter().enumerate() {
        if idx > 0 {
            out.push('\n');
        }
        let _ = writeln!(&mut out, "Event: {}", event.summary);
        let _ = writeln!(&mut out, "Start: {}", event.start_utc.to_rfc3339());
        let _ = writeln!(&mut out, "End: {}", event.end_utc.to_rfc3339());
        if event.is_all_day {
            out.push_str("All-day: true\n");
        }
        if let Some(location) = event
            .location
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let _ = writeln!(&mut out, "Location: {location}");
        }
        if let Some(organizer) = &event.organizer {
            let _ = writeln!(&mut out, "Organizer: {}", format_email_address(organizer));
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
            let _ = writeln!(&mut out, "Attendees: {}", names.join(", "));
        }
        if let Some(rrule) = event
            .rrule
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let _ = writeln!(&mut out, "Recurrence: {rrule}");
        }
        let desc = event.description.trim();
        if !desc.is_empty() {
            let _ = writeln!(&mut out, "Description:\n{desc}");
        }
    }
    out.trim().to_owned()
}

fn extract_eml_text(bytes: &[u8]) -> Result<String, String> {
    let parsed = parse_mime_message(bytes).map_err(|err| format!("failed to parse .eml: {err}"))?;
    let mut out = String::new();
    let _ = writeln!(&mut out, "Subject: {}", parsed.subject);
    if !parsed.from.is_empty() {
        let _ = writeln!(&mut out, "From: {}", format_email_addresses(&parsed.from));
    }
    if !parsed.to.is_empty() {
        let _ = writeln!(&mut out, "To: {}", format_email_addresses(&parsed.to));
    }
    if !parsed.cc.is_empty() {
        let _ = writeln!(&mut out, "Cc: {}", format_email_addresses(&parsed.cc));
    }
    if let Some(sent_at) = parsed.sent_at {
        let _ = writeln!(&mut out, "Date: {}", sent_at.to_rfc3339());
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

    if !body.is_empty() {
        out.push('\n');
        out.push_str(&body);
        out.push('\n');
    }

    let non_inline: Vec<&str> = parsed
        .attachments
        .iter()
        .filter(|a| !a.is_inline)
        .map(|a| a.filename.as_str())
        .collect();
    if !non_inline.is_empty() {
        let _ = writeln!(&mut out, "\nNested attachments: {}", non_inline.join(", "));
    }

    Ok(out.trim().to_owned())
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

fn extract_docx_text(bytes: &[u8]) -> Result<String, String> {
    let entries = parse_zip_central_directory(bytes)?;
    let mut budget = MAX_DECOMPRESSED_ARCHIVE_BYTES;
    let doc_entry = entries
        .iter()
        .find(|e| e.name.eq_ignore_ascii_case("word/document.xml"))
        .ok_or_else(|| "DOCX archive is missing word/document.xml".to_owned())?;

    let xml_bytes = read_zip_entry_bytes(bytes, doc_entry, &mut budget)?;
    let xml = String::from_utf8_lossy(&xml_bytes);
    let doc = Document::parse(&xml).map_err(|err| format!("invalid DOCX XML: {err}"))?;

    let mut out = String::new();
    for node in doc.descendants() {
        if !node.is_element() {
            continue;
        }
        if node.tag_name().name() == "p" {
            let mut para = String::new();
            for desc in node.descendants() {
                if !desc.is_element() {
                    continue;
                }
                match desc.tag_name().name() {
                    "t" => {
                        if let Some(text) = desc.text() {
                            para.push_str(text);
                        }
                    }
                    "tab" => para.push('\t'),
                    "br" | "cr" => para.push('\n'),
                    _ => {}
                }
            }
            let trimmed = para.trim_end();
            if !trimmed.is_empty() {
                if !out.is_empty() {
                    out.push('\n');
                }
                out.push_str(trimmed);
            }
        }
    }
    Ok(out)
}

fn extract_xlsx_text(bytes: &[u8]) -> Result<String, String> {
    let entries = parse_zip_central_directory(bytes)?;
    let mut budget = MAX_DECOMPRESSED_ARCHIVE_BYTES;

    let shared_strings = match entries
        .iter()
        .find(|e| e.name.eq_ignore_ascii_case("xl/sharedStrings.xml"))
    {
        Some(entry) => {
            let xml_bytes = read_zip_entry_bytes(bytes, entry, &mut budget)?;
            parse_xlsx_shared_strings(&String::from_utf8_lossy(&xml_bytes))?
        }
        None => Vec::new(),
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

    let mut out = String::new();
    for (sheet_pos, (sheet_num, entry)) in sheets.into_iter().enumerate() {
        let xml_bytes = read_zip_entry_bytes(bytes, entry, &mut budget)?;
        let xml = String::from_utf8_lossy(&xml_bytes);
        let doc = Document::parse(&xml).map_err(|err| format!("invalid XLSX sheet XML: {err}"))?;

        let label = sheet_names
            .get(sheet_pos)
            .cloned()
            .unwrap_or_else(|| format!("Sheet{sheet_num}"));

        let mut rows_text = Vec::new();
        for row in doc
            .descendants()
            .filter(|n| n.is_element() && n.tag_name().name() == "row")
        {
            let mut cells = Vec::new();
            for cell in row
                .children()
                .filter(|n| n.is_element() && n.tag_name().name() == "c")
            {
                let cell_type = cell.attribute("t").unwrap_or("");
                let value = match cell_type {
                    "s" => cell
                        .children()
                        .find(|n| n.is_element() && n.tag_name().name() == "v")
                        .and_then(|n| n.text())
                        .and_then(|raw| raw.trim().parse::<usize>().ok())
                        .and_then(|idx| shared_strings.get(idx))
                        .cloned()
                        .unwrap_or_default(),
                    "inlineStr" => collect_descendant_tag_text(cell, "t"),
                    "b" => {
                        let raw = cell
                            .children()
                            .find(|n| n.is_element() && n.tag_name().name() == "v")
                            .and_then(|n| n.text())
                            .unwrap_or("");
                        if raw.trim() == "1" {
                            "TRUE".to_owned()
                        } else {
                            "FALSE".to_owned()
                        }
                    }
                    _ => cell
                        .children()
                        .find(|n| n.is_element() && n.tag_name().name() == "v")
                        .and_then(|n| n.text())
                        .map(str::to_owned)
                        .unwrap_or_default(),
                };
                if !value.is_empty() {
                    cells.push(value);
                }
            }
            if !cells.is_empty() {
                rows_text.push(cells.join("\t"));
            }
        }

        if !rows_text.is_empty() {
            if !out.is_empty() {
                out.push_str("\n\n");
            }
            let _ = writeln!(&mut out, "--- Sheet: {label} ---");
            out.push_str(&rows_text.join("\n"));
        }
    }

    Ok(out)
}

fn parse_xlsx_shared_strings(xml: &str) -> Result<Vec<String>, String> {
    let doc = Document::parse(xml).map_err(|err| format!("invalid XLSX sharedStrings: {err}"))?;
    let mut strings = Vec::new();
    for si in doc
        .descendants()
        .filter(|n| n.is_element() && n.tag_name().name() == "si")
    {
        strings.push(collect_descendant_tag_text(si, "t"));
    }
    Ok(strings)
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

fn extract_pptx_text(bytes: &[u8]) -> Result<String, String> {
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

    let mut out = String::new();
    for (slide_num, entry) in slides {
        let xml_bytes = read_zip_entry_bytes(bytes, entry, &mut budget)?;
        let xml = String::from_utf8_lossy(&xml_bytes);
        let doc = Document::parse(&xml).map_err(|err| format!("invalid PPTX slide XML: {err}"))?;

        let mut paragraphs = Vec::new();
        for p in doc
            .descendants()
            .filter(|n| n.is_element() && n.tag_name().name() == "p")
        {
            let text = collect_descendant_tag_text(p, "t");
            let trimmed = text.trim();
            if !trimmed.is_empty() {
                paragraphs.push(trimmed.to_owned());
            }
        }

        if !paragraphs.is_empty() {
            if !out.is_empty() {
                out.push_str("\n\n");
            }
            let _ = writeln!(&mut out, "--- Slide {slide_num} ---");
            out.push_str(&paragraphs.join("\n"));
        }
    }

    Ok(out)
}

fn collect_descendant_tag_text(node: roxmltree::Node<'_, '_>, tag: &str) -> String {
    let mut text = String::new();
    for desc in node.descendants() {
        if desc.is_element()
            && desc.tag_name().name() == tag
            && let Some(chunk) = desc.text()
        {
            text.push_str(chunk);
        }
    }
    text
}

fn extract_pdf_text(bytes: &[u8]) -> Result<ExtractedAttachmentText, String> {
    let mut remaining_budget = MAX_DECOMPRESSED_ARCHIVE_BYTES;
    let mut streams: Vec<Vec<u8>> = Vec::new();
    let mut cmap: HashMap<Vec<u8>, String> = HashMap::new();

    let mut cursor = 0usize;
    while let Some(rel_stream) = find_subsequence(&bytes[cursor..], b"stream") {
        let stream_kw = cursor + rel_stream;
        let dict_start = stream_kw.saturating_sub(1_024);
        let dict_window = &bytes[dict_start..stream_kw];
        let is_flate = find_subsequence(dict_window, b"FlateDecode").is_some();

        let mut data_start = stream_kw + 6;
        if bytes.get(data_start..data_start + 2) == Some(b"\r\n") {
            data_start += 2;
        } else if bytes.get(data_start) == Some(&b'\n') || bytes.get(data_start) == Some(&b'\r') {
            data_start += 1;
        } else {
            cursor = stream_kw + 6;
            continue;
        }

        let Some(rel_end) = find_subsequence(&bytes[data_start..], b"endstream") else {
            break;
        };
        let mut data_end = data_start + rel_end;
        while data_end > data_start
            && matches!(bytes[data_end - 1], b'\n' | b'\r')
            && data_end - data_start > 0
        {
            if is_flate {
                break;
            }
            data_end -= 1;
        }

        let raw_stream = &bytes[data_start..data_end];
        let decoded = if is_flate {
            let trimmed_stream = trim_trailing_pdf_eol(raw_stream);
            let cap = remaining_budget.min(MAX_SINGLE_PDF_STREAM_BYTES);
            match decompress_pdf_flate(trimmed_stream, cap)? {
                Some(buf) => {
                    remaining_budget = remaining_budget.saturating_sub(buf.len());
                    buf
                }
                None => {
                    cursor = data_start + rel_end + 9;
                    continue;
                }
            }
        } else {
            if raw_stream.len() > remaining_budget {
                return Err("PDF content exceeds 32 MiB safety limit".to_owned());
            }
            remaining_budget = remaining_budget.saturating_sub(raw_stream.len());
            raw_stream.to_vec()
        };

        if find_subsequence(&decoded, b"beginbfchar").is_some()
            || find_subsequence(&decoded, b"beginbfrange").is_some()
        {
            parse_tounicode_cmap(&decoded, &mut cmap);
        } else if find_subsequence(&decoded, b"BT").is_some() {
            streams.push(decoded);
        }

        cursor = data_start + rel_end + 9;
    }

    let mut extracted = String::new();
    for stream in &streams {
        let piece = extract_text_from_pdf_content_stream(stream, &cmap);
        let trimmed = piece.trim();
        if !trimmed.is_empty() {
            if !extracted.is_empty() {
                extracted.push('\n');
            }
            extracted.push_str(trimmed);
        }
    }

    let cleaned = extracted.trim().to_owned();
    if cleaned.is_empty() {
        Ok(ExtractedAttachmentText {
            kind: AttachmentExtractionKind::Pdf,
            text: None,
            image_dimensions: None,
            note: Some(
                "PDF contains no extractable text (it may be scanned/image-only or encrypted)."
                    .to_owned(),
            ),
        })
    } else {
        Ok(ExtractedAttachmentText {
            kind: AttachmentExtractionKind::Pdf,
            text: Some(cleaned),
            image_dimensions: None,
            note: None,
        })
    }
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

fn decompress_pdf_flate(compressed: &[u8], limit: usize) -> Result<Option<Vec<u8>>, String> {
    let mut zlib_out = Vec::new();
    let zlib_res = ZlibDecoder::new(compressed)
        .take((limit as u64).saturating_add(1))
        .read_to_end(&mut zlib_out);
    if zlib_out.len() > limit {
        return Err("PDF FlateDecode stream exceeded 32 MiB safety limit".to_owned());
    }
    if zlib_res.is_ok() {
        return Ok(Some(zlib_out));
    }

    let mut raw_out = Vec::new();
    let raw_res = DeflateDecoder::new(compressed)
        .take((limit as u64).saturating_add(1))
        .read_to_end(&mut raw_out);
    if raw_out.len() > limit {
        return Err("PDF FlateDecode stream exceeded 32 MiB safety limit".to_owned());
    }
    if raw_res.is_ok() {
        return Ok(Some(raw_out));
    }

    Ok(None)
}

fn parse_tounicode_cmap(data: &[u8], cmap: &mut HashMap<Vec<u8>, String>) {
    let text = String::from_utf8_lossy(data);
    let mut in_bfchar = false;
    let mut in_bfrange = false;

    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.ends_with("beginbfchar") {
            in_bfchar = true;
            continue;
        }
        if trimmed == "endbfchar" {
            in_bfchar = false;
            continue;
        }
        if trimmed.ends_with("beginbfrange") {
            in_bfrange = true;
            continue;
        }
        if trimmed == "endbfrange" {
            in_bfrange = false;
            continue;
        }

        if in_bfchar {
            let hex_tokens = extract_hex_tokens(trimmed);
            if hex_tokens.len() >= 2
                && let Some(decoded) = decode_utf16be_hex(&hex_tokens[1])
            {
                cmap.insert(hex_tokens[0].clone(), decoded);
            }
        } else if in_bfrange {
            let hex_tokens = extract_hex_tokens(trimmed);
            if hex_tokens.len() >= 3
                && hex_tokens[0].len() == hex_tokens[1].len()
                && hex_tokens[0].len() <= 2
            {
                let start = bytes_to_u32(&hex_tokens[0]);
                let end = bytes_to_u32(&hex_tokens[1]);
                let dst_start = bytes_to_u32(&hex_tokens[2]);
                if end >= start && end - start <= 1_024 {
                    for offset in 0..=(end - start) {
                        let code = start + offset;
                        let key = if hex_tokens[0].len() == 1 {
                            vec![code as u8]
                        } else {
                            (code as u16).to_be_bytes().to_vec()
                        };
                        if let Some(ch) = char::from_u32(dst_start + offset) {
                            cmap.insert(key, ch.to_string());
                        }
                    }
                }
            }
        }
    }
}

fn extract_hex_tokens(line: &str) -> Vec<Vec<u8>> {
    let mut tokens = Vec::new();
    let bytes = line.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'<'
            && let Some(rel_end) = bytes[i + 1..].iter().position(|&b| b == b'>')
        {
            let hex_str = &line[i + 1..i + 1 + rel_end];
            if let Some(decoded) = decode_hex_bytes(hex_str) {
                tokens.push(decoded);
            }
            i += rel_end + 2;
        } else {
            i += 1;
        }
    }
    tokens
}

fn bytes_to_u32(bytes: &[u8]) -> u32 {
    bytes.iter().fold(0u32, |acc, &b| (acc << 8) | u32::from(b))
}

fn decode_utf16be_hex(bytes: &[u8]) -> Option<String> {
    if bytes.is_empty() || !bytes.len().is_multiple_of(2) {
        return None;
    }
    let units: Vec<u16> = bytes
        .as_chunks::<2>()
        .0
        .iter()
        .map(|&pair| u16::from_be_bytes(pair))
        .collect();
    Some(String::from_utf16_lossy(&units))
}

fn extract_text_from_pdf_content_stream(stream: &[u8], cmap: &HashMap<Vec<u8>, String>) -> String {
    let mut out = String::new();
    let mut in_text_object = false;
    let mut operands: Vec<PdfOperand> = Vec::new();
    let mut i = 0usize;

    while i < stream.len() {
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
            i += 1;
            while i < stream.len() && !is_pdf_delimiter_or_space(stream[i]) {
                i += 1;
            }
            operands.clear();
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
                    out.push('\n');
                }
                in_text_object = false;
            }
            b"Tj" if in_text_object => {
                if let Some(PdfOperand::Bytes(raw)) = operands.last() {
                    out.push_str(&decode_pdf_text_bytes(raw, cmap));
                }
            }
            b"'" | b"\"" if in_text_object => {
                if !out.is_empty() && !out.ends_with('\n') {
                    out.push('\n');
                }
                if let Some(PdfOperand::Bytes(raw)) = operands.last() {
                    out.push_str(&decode_pdf_text_bytes(raw, cmap));
                }
            }
            b"TJ" if in_text_object => {
                if let Some(PdfOperand::Array(items)) = operands.last() {
                    for item in items {
                        match item {
                            PdfOperand::Bytes(raw) => {
                                out.push_str(&decode_pdf_text_bytes(raw, cmap));
                            }
                            PdfOperand::Number(kern)
                                if *kern < -180.0 && !out.ends_with([' ', '\n']) =>
                            {
                                out.push(' ');
                            }
                            _ => {}
                        }
                    }
                }
            }
            b"T*" if in_text_object => {
                if !out.is_empty() && !out.ends_with('\n') {
                    out.push('\n');
                }
            }
            b"Td" | b"TD" if in_text_object => {
                let dy = match operands.last() {
                    Some(PdfOperand::Number(val)) => *val,
                    _ => 0.0,
                };
                if dy.abs() > 0.1 && !out.is_empty() && !out.ends_with('\n') {
                    out.push('\n');
                }
            }
            _ => {}
        }
        operands.clear();
    }

    out
}

enum PdfOperand {
    Bytes(Vec<u8>),
    Number(f64),
    Array(Vec<PdfOperand>),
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

fn parse_pdf_array(stream: &[u8], start: usize) -> (Vec<PdfOperand>, usize) {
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

fn decode_pdf_text_bytes(raw: &[u8], cmap: &HashMap<Vec<u8>, String>) -> String {
    if raw.len() >= 2 && raw[0] == 0xFE && raw[1] == 0xFF {
        let units: Vec<u16> = raw[2..]
            .as_chunks::<2>()
            .0
            .iter()
            .map(|&pair| u16::from_be_bytes(pair))
            .collect();
        return String::from_utf16_lossy(&units);
    }

    if !cmap.is_empty() {
        let mut mapped = String::new();
        let mut matched_any = false;
        let mut i = 0;
        while i < raw.len() {
            if i + 2 <= raw.len()
                && let Some(ch) = cmap.get(&raw[i..i + 2])
            {
                mapped.push_str(ch);
                matched_any = true;
                i += 2;
            } else if let Some(ch) = cmap.get(&raw[i..i + 1]) {
                mapped.push_str(ch);
                matched_any = true;
                i += 1;
            } else {
                mapped.push(raw[i] as char);
                i += 1;
            }
        }
        if matched_any {
            return mapped;
        }
    }

    if let Ok(utf8) = std::str::from_utf8(raw) {
        return utf8.to_owned();
    }
    raw.iter().map(|&b| b as char).collect()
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
