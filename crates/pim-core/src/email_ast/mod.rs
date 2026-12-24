mod dom;
mod original;
mod quotes;
mod sanitize;

use std::collections::BTreeSet;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use url::Url;

use crate::model::{EmailAddress, ItipMethod, RsvpStatus};

pub use self::original::OriginalHtml;

use self::dom::{
    ArenaDom, DomNodeKind, analyze_table_complexity, direct_row_cells, direct_table_rows,
};
use self::quotes::{
    extract_leading_attribution, is_reply_attribution_line, is_signature_start_line,
    spans_plain_text, split_trailing_quotes_and_signatures,
};
use self::sanitize::{parse_px_dimension, sanitize_email_html};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CalendarInviteBanner {
    pub ical_uid: String,
    pub summary: String,
    pub start_utc: DateTime<Utc>,
    pub end_utc: DateTime<Utc>,
    pub location: Option<String>,
    pub conference_url: Option<String>,
    pub organizer: Option<EmailAddress>,
    pub method: ItipMethod,
    pub self_rsvp: Option<RsvpStatus>,
}

#[derive(Debug, Clone)]
pub struct EmailBodyInput<'a> {
    pub html: Option<&'a str>,
    pub plain_text: Option<&'a str>,
    pub known_cids: &'a BTreeSet<String>,
    pub calendar_banner: Option<CalendarInviteBanner>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct InlineStyle {
    pub bold: bool,
    pub italic: bool,
    pub underline: bool,
    pub strikethrough: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum InlineSpan {
    Text {
        text: String,
        style: InlineStyle,
    },
    Link {
        text: String,
        href: String,
        style: InlineStyle,
    },
    Code {
        text: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ImageSource {
    Cid { content_id: String, available: bool },
    BlockedRemote { url: String },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum EmailBlock {
    Heading {
        level: u8,
        spans: Vec<InlineSpan>,
    },
    Paragraph {
        spans: Vec<InlineSpan>,
    },
    List {
        ordered: bool,
        items: Vec<Vec<EmailBlock>>,
    },
    Blockquote {
        blocks: Vec<EmailBlock>,
    },
    CodeBlock {
        language: Option<String>,
        code: String,
    },
    Divider,
    Image {
        source: ImageSource,
        alt: Option<String>,
        width: Option<u32>,
        height: Option<u32>,
    },
    SimpleTable {
        headers: Vec<String>,
        rows: Vec<Vec<String>>,
    },
    ActionButton {
        label: String,
        href: String,
    },
    Signature {
        blocks: Vec<EmailBlock>,
    },
    CollapsedQuote {
        attribution: Option<String>,
        blocks: Vec<EmailBlock>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WebViewFallbackReason {
    MultiColumnLayoutTable,
    DeepTableNesting,
    ComplexTableSpans,
    HeavyStylesheet,
    HighStrippedMarkupRatio,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EmailAst {
    pub calendar_banner: Option<CalendarInviteBanner>,
    pub blocks: Vec<EmailBlock>,
    pub remote_image_urls: Vec<String>,
    pub cid_references: Vec<String>,
    pub stripped_tracker_count: usize,
    pub requires_webview_fallback: bool,
    pub fallback_reasons: Vec<WebViewFallbackReason>,
    pub novel_snippet: String,
    pub plain_search_text: String,
    pub sanitized_html: Option<String>,
}

pub fn build_email_ast(input: &EmailBodyInput<'_>) -> EmailAst {
    if let Some(raw_html) = input.html.filter(|h| !h.trim().is_empty()) {
        return build_from_html(raw_html, input.known_cids, input.calendar_banner.clone());
    }

    if let Some(plain) = input.plain_text {
        return build_from_plain_text(plain, input.calendar_banner.clone());
    }

    EmailAst {
        calendar_banner: input.calendar_banner.clone(),
        blocks: Vec::new(),
        remote_image_urls: Vec::new(),
        cid_references: Vec::new(),
        stripped_tracker_count: 0,
        requires_webview_fallback: false,
        fallback_reasons: Vec::new(),
        novel_snippet: String::new(),
        plain_search_text: String::new(),
        sanitized_html: None,
    }
}

struct AstBuildContext<'a> {
    dom: &'a ArenaDom,
    known_cids: &'a BTreeSet<String>,
    remote_image_urls: Vec<String>,
    cid_references: Vec<String>,
    in_quote: bool,
}

impl<'a> AstBuildContext<'a> {
    fn record_remote_image(&mut self, url: &str) {
        if !self.remote_image_urls.iter().any(|u| u == url) {
            self.remote_image_urls.push(url.to_string());
        }
    }

    fn record_cid(&mut self, cid: &str) {
        if !self.cid_references.iter().any(|c| c == cid) {
            self.cid_references.push(cid.to_string());
        }
    }
}

fn build_from_html(
    raw_html: &str,
    known_cids: &BTreeSet<String>,
    calendar_banner: Option<CalendarInviteBanner>,
) -> EmailAst {
    let sanitized = sanitize_email_html(raw_html);
    let dom = ArenaDom::parse(&sanitized.html);
    let root = dom.body_or_root();
    let table_stats = analyze_table_complexity(&dom, root);

    let mut ctx = AstBuildContext {
        dom: &dom,
        known_cids,
        remote_image_urls: Vec::new(),
        cid_references: Vec::new(),
        in_quote: false,
    };

    let raw_blocks = convert_children_to_blocks(&mut ctx, root);
    let blocks = split_trailing_quotes_and_signatures(raw_blocks);

    let mut fallback_reasons = Vec::new();
    if table_stats.has_multi_column_layout_table {
        fallback_reasons.push(WebViewFallbackReason::MultiColumnLayoutTable);
    }
    if table_stats.max_table_depth >= 3 {
        fallback_reasons.push(WebViewFallbackReason::DeepTableNesting);
    }
    if table_stats.has_complex_spans {
        fallback_reasons.push(WebViewFallbackReason::ComplexTableSpans);
    }
    if sanitized.metrics.style_bytes > 4096
        || (sanitized.metrics.has_media_queries && table_stats.max_table_depth >= 2)
    {
        fallback_reasons.push(WebViewFallbackReason::HeavyStylesheet);
    }
    if sanitized.metrics.total_input_elements >= 10
        && sanitized.metrics.stripped_structural_elements * 100
            > sanitized.metrics.total_input_elements * 40
    {
        fallback_reasons.push(WebViewFallbackReason::HighStrippedMarkupRatio);
    }

    let novel_snippet = compute_novel_snippet(&blocks);
    let plain_search_text = compute_plain_search_text(&blocks);

    EmailAst {
        calendar_banner,
        blocks,
        remote_image_urls: ctx.remote_image_urls,
        cid_references: ctx.cid_references,
        stripped_tracker_count: sanitized.metrics.stripped_tracker_count,
        requires_webview_fallback: !fallback_reasons.is_empty(),
        fallback_reasons,
        novel_snippet,
        plain_search_text,
        sanitized_html: Some(sanitized.html),
    }
}

fn convert_children_to_blocks(
    ctx: &mut AstBuildContext<'_>,
    container_id: usize,
) -> Vec<EmailBlock> {
    let children = ctx.dom.node(container_id).children.clone();
    let mut blocks = Vec::new();
    let mut inline_buf: Vec<InlineSpan> = Vec::new();

    let mut idx = 0;
    while idx < children.len() {
        let child_id = children[idx];
        match &ctx.dom.node(child_id).kind {
            DomNodeKind::Comment => {
                idx += 1;
                continue;
            }
            DomNodeKind::Text(_) => {
                collect_inline_spans(ctx, child_id, InlineStyle::default(), &mut inline_buf);
                idx += 1;
                continue;
            }
            DomNodeKind::Element(_) => {}
            DomNodeKind::Document => {
                flush_inline_paragraph(&mut inline_buf, &mut blocks);
                blocks.extend(convert_children_to_blocks(ctx, child_id));
                idx += 1;
                continue;
            }
        }

        let role = ctx.dom.attr(child_id, "data-pim-role");
        if !ctx.in_quote && (role == Some("quote-boundary") || role == Some("quote-header")) {
            flush_inline_paragraph(&mut inline_buf, &mut blocks);
            let prev_in_quote = ctx.in_quote;
            ctx.in_quote = true;
            let mut quoted = Vec::new();
            if role == Some("quote-header") {
                quoted.extend(convert_node_to_blocks(ctx, child_id));
            }
            for &tail_id in &children[idx + 1..] {
                quoted.extend(convert_node_to_blocks(ctx, tail_id));
            }
            ctx.in_quote = prev_in_quote;
            while matches!(quoted.first(), Some(EmailBlock::Divider)) {
                quoted.remove(0);
            }
            let attribution = extract_leading_attribution(&mut quoted);
            if !quoted.is_empty() || attribution.is_some() {
                blocks.push(EmailBlock::CollapsedQuote {
                    attribution,
                    blocks: quoted,
                });
            }
            break;
        }

        if !ctx.in_quote && role == Some("quote") {
            flush_inline_paragraph(&mut inline_buf, &mut blocks);
            let prev_in_quote = ctx.in_quote;
            ctx.in_quote = true;
            let mut quoted = convert_children_to_blocks(ctx, child_id);
            ctx.in_quote = prev_in_quote;
            while matches!(quoted.first(), Some(EmailBlock::Divider)) {
                quoted.remove(0);
            }
            let attribution = extract_leading_attribution(&mut quoted);
            if !quoted.is_empty() || attribution.is_some() {
                blocks.push(EmailBlock::CollapsedQuote {
                    attribution,
                    blocks: quoted,
                });
            }
            idx += 1;
            continue;
        }

        if role == Some("signature") {
            flush_inline_paragraph(&mut inline_buf, &mut blocks);
            let sig_blocks = convert_children_to_blocks(ctx, child_id);
            if !sig_blocks.is_empty() {
                blocks.push(EmailBlock::Signature { blocks: sig_blocks });
            }
            idx += 1;
            continue;
        }

        let tag = ctx.dom.tag_name(child_id).unwrap_or_default();
        if is_inline_tag(tag) {
            if tag == "a"
                && ctx.dom.attr(child_id, "data-pim-cta") == Some("1")
                && let Some(href) = safe_href(ctx.dom.attr(child_id, "href"))
            {
                let label = normalize_inline_whitespace(&ctx.dom.collect_plain_text(child_id));
                if !label.is_empty() {
                    flush_inline_paragraph(&mut inline_buf, &mut blocks);
                    blocks.push(EmailBlock::ActionButton { label, href });
                    idx += 1;
                    continue;
                }
            }
            collect_inline_spans(ctx, child_id, InlineStyle::default(), &mut inline_buf);
        } else {
            flush_inline_paragraph(&mut inline_buf, &mut blocks);
            blocks.extend(convert_node_to_blocks(ctx, child_id));
        }

        idx += 1;
    }

    flush_inline_paragraph(&mut inline_buf, &mut blocks);
    blocks
}

fn convert_node_to_blocks(ctx: &mut AstBuildContext<'_>, id: usize) -> Vec<EmailBlock> {
    let Some(tag) = ctx.dom.tag_name(id) else {
        let mut inline_buf = Vec::new();
        collect_inline_spans(ctx, id, InlineStyle::default(), &mut inline_buf);
        let mut blocks = Vec::new();
        flush_inline_paragraph(&mut inline_buf, &mut blocks);
        return blocks;
    };

    if let Some(role) = ctx.dom.attr(id, "data-pim-role") {
        match role {
            "quote" if !ctx.in_quote => {
                let prev_in_quote = ctx.in_quote;
                ctx.in_quote = true;
                let mut quoted = convert_children_to_blocks(ctx, id);
                ctx.in_quote = prev_in_quote;
                while matches!(quoted.first(), Some(EmailBlock::Divider)) {
                    quoted.remove(0);
                }
                let attribution = extract_leading_attribution(&mut quoted);
                return if !quoted.is_empty() || attribution.is_some() {
                    vec![EmailBlock::CollapsedQuote {
                        attribution,
                        blocks: quoted,
                    }]
                } else {
                    Vec::new()
                };
            }
            "signature" => {
                let sig = convert_children_to_blocks(ctx, id);
                return if sig.is_empty() {
                    Vec::new()
                } else {
                    vec![EmailBlock::Signature { blocks: sig }]
                };
            }
            _ => {}
        }
    }

    match tag {
        "h1" | "h2" | "h3" | "h4" | "h5" | "h6" => {
            let level = tag.as_bytes()[1].saturating_sub(b'0').clamp(1, 6);
            let mut spans = Vec::new();
            for &child in &ctx.dom.node(id).children {
                collect_inline_spans(ctx, child, InlineStyle::default(), &mut spans);
            }
            let spans = finalize_spans(spans);
            if spans.is_empty() {
                Vec::new()
            } else {
                vec![EmailBlock::Heading { level, spans }]
            }
        }
        "p" | "div" => convert_children_to_blocks(ctx, id),
        "hr" => vec![EmailBlock::Divider],
        "img" => build_image_block(ctx, id).into_iter().collect(),
        "pre" => {
            let (language, code) = extract_code_block(ctx.dom, id);
            if code.trim().is_empty() {
                Vec::new()
            } else {
                vec![EmailBlock::CodeBlock { language, code }]
            }
        }
        "blockquote" => {
            let inner = convert_children_to_blocks(ctx, id);
            if inner.is_empty() {
                Vec::new()
            } else {
                vec![EmailBlock::Blockquote { blocks: inner }]
            }
        }
        "ul" | "ol" => {
            let ordered = tag == "ol";
            let items: Vec<Vec<EmailBlock>> = ctx
                .dom
                .node(id)
                .children
                .iter()
                .copied()
                .filter(|&c| ctx.dom.tag_name(c) == Some("li"))
                .map(|li| convert_children_to_blocks(ctx, li))
                .filter(|item| !item.is_empty())
                .collect();
            if items.is_empty() {
                Vec::new()
            } else {
                vec![EmailBlock::List { ordered, items }]
            }
        }
        "table" => convert_table_to_blocks(ctx, id),
        _ => convert_children_to_blocks(ctx, id),
    }
}

fn convert_table_to_blocks(ctx: &mut AstBuildContext<'_>, table_id: usize) -> Vec<EmailBlock> {
    let rows = direct_table_rows(ctx.dom, table_id);
    if rows.is_empty() {
        return Vec::new();
    }

    if rows.len() == 1 {
        let cells = direct_row_cells(ctx.dom, rows[0]);
        if cells.len() == 1
            && let Some(cta) = detect_cell_cta_button(ctx.dom, cells[0])
        {
            return vec![cta];
        }
    }

    let is_single_cell_wrapper = rows.iter().all(|&row_id| {
        let cells = direct_row_cells(ctx.dom, row_id);
        cells.len() <= 1 && cells.iter().all(|&c| ctx.dom.tag_name(c) == Some("td"))
    });

    if is_single_cell_wrapper {
        let mut unwrapped = Vec::new();
        for row_id in rows {
            for cell_id in direct_row_cells(ctx.dom, row_id) {
                unwrapped.extend(convert_children_to_blocks(ctx, cell_id));
            }
        }
        return unwrapped;
    }

    let mut has_nested_block = false;
    for &row_id in &rows {
        for cell_id in direct_row_cells(ctx.dom, row_id) {
            if cell_has_complex_children(ctx.dom, cell_id) {
                has_nested_block = true;
                break;
            }
        }
    }

    if has_nested_block {
        let mut flattened = Vec::new();
        for row_id in rows {
            for cell_id in direct_row_cells(ctx.dom, row_id) {
                flattened.extend(convert_children_to_blocks(ctx, cell_id));
            }
        }
        return flattened;
    }

    let mut headers = Vec::new();
    let mut data_rows = Vec::new();
    for (row_idx, row_id) in rows.into_iter().enumerate() {
        let cells = direct_row_cells(ctx.dom, row_id);
        if cells.is_empty() {
            continue;
        }
        let all_th = cells.iter().all(|&c| ctx.dom.tag_name(c) == Some("th"));
        let values: Vec<String> = cells
            .into_iter()
            .map(|c| normalize_inline_whitespace(&ctx.dom.collect_plain_text(c)))
            .collect();
        if row_idx == 0 && all_th {
            headers = values;
        } else if values.iter().any(|v| !v.is_empty()) {
            data_rows.push(values);
        }
    }

    if headers.is_empty() && data_rows.is_empty() {
        Vec::new()
    } else {
        vec![EmailBlock::SimpleTable {
            headers,
            rows: data_rows,
        }]
    }
}

fn detect_cell_cta_button(dom: &ArenaDom, cell_id: usize) -> Option<EmailBlock> {
    let mut links = Vec::new();
    collect_descendant_links(dom, cell_id, &mut links);
    if links.len() != 1 {
        return None;
    }
    let link_id = links[0];
    let is_styled_cta = dom.attr(cell_id, "data-pim-cta") == Some("1")
        || dom.attr(link_id, "data-pim-cta") == Some("1");
    if !is_styled_cta {
        return None;
    }

    let cell_text = normalize_inline_whitespace(&dom.collect_plain_text(cell_id));
    let link_text = normalize_inline_whitespace(&dom.collect_plain_text(link_id));
    if link_text.is_empty() || cell_text != link_text {
        return None;
    }

    let href = safe_href(dom.attr(link_id, "href"))?;
    Some(EmailBlock::ActionButton {
        label: link_text,
        href,
    })
}

fn collect_descendant_links(dom: &ArenaDom, id: usize, out: &mut Vec<usize>) {
    for &child in &dom.node(id).children {
        if dom.tag_name(child) == Some("a") {
            out.push(child);
        } else {
            collect_descendant_links(dom, child, out);
        }
    }
}

fn cell_has_complex_children(dom: &ArenaDom, cell_id: usize) -> bool {
    for &child in &dom.node(cell_id).children {
        if matches!(
            dom.tag_name(child),
            Some("table" | "img" | "ul" | "ol" | "pre" | "blockquote" | "h1" | "h2" | "h3")
        ) || cell_has_complex_children(dom, child)
        {
            return true;
        }
    }
    false
}

fn build_image_block(ctx: &mut AstBuildContext<'_>, id: usize) -> Option<EmailBlock> {
    let raw_src = ctx.dom.attr(id, "src")?.trim();
    if raw_src.is_empty() {
        return None;
    }

    let width = ctx.dom.attr(id, "width").and_then(parse_px_dimension);
    let height = ctx.dom.attr(id, "height").and_then(parse_px_dimension);
    let alt = ctx
        .dom
        .attr(id, "alt")
        .map(normalize_inline_whitespace)
        .filter(|s| !s.is_empty());

    let source = if let Some(cid_raw) = raw_src
        .strip_prefix("cid:")
        .or_else(|| raw_src.strip_prefix("CID:"))
    {
        let cid = cid_raw
            .trim()
            .trim_matches(|c| c == '<' || c == '>')
            .to_ascii_lowercase();
        if cid.is_empty() {
            return None;
        }
        let available = ctx.known_cids.contains(&cid);
        ctx.record_cid(&cid);
        ImageSource::Cid {
            content_id: cid,
            available,
        }
    } else {
        let parsed = Url::parse(raw_src).ok()?;
        if !matches!(parsed.scheme(), "http" | "https") {
            return None;
        }
        let normalized_url = parsed.to_string();
        ctx.record_remote_image(&normalized_url);
        ImageSource::BlockedRemote {
            url: normalized_url,
        }
    };

    Some(EmailBlock::Image {
        source,
        alt,
        width,
        height,
    })
}

fn extract_code_block(dom: &ArenaDom, pre_id: usize) -> (Option<String>, String) {
    let language = dom
        .node(pre_id)
        .children
        .iter()
        .copied()
        .find(|&c| dom.tag_name(c) == Some("code"))
        .and_then(|code_id| dom.attr(code_id, "data-pim-lang").map(ToString::to_string));
    let code = dom
        .collect_plain_text(pre_id)
        .trim_matches('\n')
        .to_string();
    (language, code)
}

fn collect_inline_spans(
    ctx: &mut AstBuildContext<'_>,
    id: usize,
    style: InlineStyle,
    out: &mut Vec<InlineSpan>,
) {
    match &ctx.dom.node(id).kind {
        DomNodeKind::Text(text) => push_text_span(out, text, style),
        DomNodeKind::Element(el) => {
            let tag = el.name.local.as_ref();
            match tag {
                "br" => push_hard_break(out, style),
                "strong" | "b" => {
                    let next = InlineStyle {
                        bold: true,
                        ..style
                    };
                    for &child in &ctx.dom.node(id).children {
                        collect_inline_spans(ctx, child, next, out);
                    }
                }
                "em" | "i" => {
                    let next = InlineStyle {
                        italic: true,
                        ..style
                    };
                    for &child in &ctx.dom.node(id).children {
                        collect_inline_spans(ctx, child, next, out);
                    }
                }
                "u" => {
                    let next = InlineStyle {
                        underline: true,
                        ..style
                    };
                    for &child in &ctx.dom.node(id).children {
                        collect_inline_spans(ctx, child, next, out);
                    }
                }
                "s" | "del" | "strike" => {
                    let next = InlineStyle {
                        strikethrough: true,
                        ..style
                    };
                    for &child in &ctx.dom.node(id).children {
                        collect_inline_spans(ctx, child, next, out);
                    }
                }
                "code" => {
                    let code = ctx.dom.collect_plain_text(id);
                    if !code.is_empty() {
                        out.push(InlineSpan::Code { text: code });
                    }
                }
                "a" => {
                    let link_text = normalize_inline_whitespace(&ctx.dom.collect_plain_text(id));
                    if let Some(href) = safe_href(ctx.dom.attr(id, "href")) {
                        let label = if link_text.is_empty() {
                            href.clone()
                        } else {
                            link_text
                        };
                        out.push(InlineSpan::Link {
                            text: label,
                            href,
                            style,
                        });
                    } else if !link_text.is_empty() {
                        push_text_span(out, &link_text, style);
                    }
                }
                _ => {
                    for &child in &ctx.dom.node(id).children {
                        collect_inline_spans(ctx, child, style, out);
                    }
                }
            }
        }
        DomNodeKind::Document | DomNodeKind::Comment => {}
    }
}

fn push_hard_break(out: &mut Vec<InlineSpan>, style: InlineStyle) {
    if let Some(InlineSpan::Text {
        text: existing,
        style: prev_style,
    }) = out.last_mut()
        && *prev_style == style
    {
        if existing.ends_with(' ') {
            existing.pop();
        }
        existing.push('\n');
        return;
    }
    out.push(InlineSpan::Text {
        text: "\n".to_string(),
        style,
    });
}

fn push_text_span(out: &mut Vec<InlineSpan>, raw: &str, style: InlineStyle) {
    let collapsed = collapse_html_whitespace(raw);
    if collapsed.is_empty() {
        return;
    }
    if let Some(InlineSpan::Text {
        text: existing,
        style: prev_style,
    }) = out.last_mut()
        && *prev_style == style
    {
        if (existing.ends_with(' ') || existing.ends_with('\n')) && collapsed.starts_with(' ') {
            existing.push_str(&collapsed[1..]);
        } else {
            existing.push_str(&collapsed);
        }
        return;
    }
    let clean = if out
        .last()
        .is_some_and(|s| matches!(s, InlineSpan::Text { text, .. } if text.ends_with('\n')))
    {
        collapsed.trim_start_matches(' ').to_string()
    } else {
        collapsed
    };
    if clean.is_empty() {
        return;
    }
    out.push(InlineSpan::Text { text: clean, style });
}

fn flush_inline_paragraph(inline_buf: &mut Vec<InlineSpan>, blocks: &mut Vec<EmailBlock>) {
    let spans = finalize_spans(std::mem::take(inline_buf));
    if !spans.is_empty() {
        blocks.push(EmailBlock::Paragraph { spans });
    }
}

fn finalize_spans(mut spans: Vec<InlineSpan>) -> Vec<InlineSpan> {
    if let Some(InlineSpan::Text { text, .. }) = spans.first_mut() {
        let trimmed = text.trim_start_matches([' ', '\n']).to_string();
        *text = trimmed;
    }
    if let Some(InlineSpan::Text { text, .. }) = spans.last_mut() {
        let trimmed = text.trim_end_matches([' ', '\n']).to_string();
        *text = trimmed;
    }
    spans.retain(|s| match s {
        InlineSpan::Text { text, .. } => !text.is_empty(),
        InlineSpan::Link { text, .. } => !text.is_empty(),
        InlineSpan::Code { text } => !text.is_empty(),
    });
    spans
}

fn is_inline_tag(tag: &str) -> bool {
    matches!(
        tag,
        "span" | "a" | "strong" | "b" | "em" | "i" | "u" | "s" | "del" | "strike" | "code" | "br"
    )
}

fn safe_href(raw: Option<&str>) -> Option<String> {
    let raw = raw?.trim();
    if raw.is_empty() {
        return None;
    }
    let parsed = Url::parse(raw).ok()?;
    match parsed.scheme() {
        "http" | "https" | "mailto" => Some(parsed.to_string()),
        _ => None,
    }
}

fn collapse_html_whitespace(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut last_space = false;
    for ch in input.chars() {
        if ch.is_whitespace() {
            if !last_space {
                out.push(' ');
                last_space = true;
            }
        } else {
            out.push(ch);
            last_space = false;
        }
    }
    out
}

fn normalize_inline_whitespace(input: &str) -> String {
    input.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn build_from_plain_text(plain: &str, calendar_banner: Option<CalendarInviteBanner>) -> EmailAst {
    let normalized = plain.replace("\r\n", "\n");
    let raw_lines: Vec<&str> = normalized.lines().collect();
    let blocks = parse_plain_lines(&raw_lines);

    let novel_snippet = compute_novel_snippet(&blocks);
    let plain_search_text = compute_plain_search_text(&blocks);

    EmailAst {
        calendar_banner,
        blocks,
        remote_image_urls: Vec::new(),
        cid_references: Vec::new(),
        stripped_tracker_count: 0,
        requires_webview_fallback: false,
        fallback_reasons: Vec::new(),
        novel_snippet,
        plain_search_text,
        sanitized_html: None,
    }
}

fn parse_plain_lines(lines: &[&str]) -> Vec<EmailBlock> {
    let mut blocks = Vec::new();
    let mut idx = 0;

    while idx < lines.len() {
        let line = lines[idx];
        let trimmed = line.trim();
        if trimmed.is_empty() {
            idx += 1;
            continue;
        }

        if is_reply_attribution_line(trimmed) {
            let quoted = parse_plain_quoted_tail(&lines[idx + 1..]);
            blocks.push(EmailBlock::CollapsedQuote {
                attribution: Some(trimmed.to_string()),
                blocks: quoted,
            });
            break;
        }

        if is_signature_start_line(line) {
            let mut sig_lines = Vec::new();
            let mut j = idx;
            while j < lines.len() {
                if j > idx && is_reply_attribution_line(lines[j].trim()) {
                    break;
                }
                sig_lines.push(lines[j]);
                j += 1;
            }
            let sig_text = sig_lines
                .into_iter()
                .map(str::trim_end)
                .collect::<Vec<_>>()
                .join("\n")
                .trim()
                .to_string();
            if !sig_text.is_empty() {
                blocks.push(EmailBlock::Signature {
                    blocks: vec![EmailBlock::Paragraph {
                        spans: linkify_plain_text(&sig_text),
                    }],
                });
            }
            idx = j;
            continue;
        }

        if trimmed.starts_with('>') {
            let mut quoted_lines = Vec::new();
            while idx < lines.len() && lines[idx].trim_start().starts_with('>') {
                let stripped = lines[idx]
                    .trim_start()
                    .strip_prefix('>')
                    .unwrap_or("")
                    .strip_prefix(' ')
                    .unwrap_or_else(|| lines[idx].trim_start().strip_prefix('>').unwrap_or(""));
                quoted_lines.push(stripped);
                idx += 1;
            }
            let inner = parse_plain_lines(&quoted_lines);
            if !inner.is_empty() {
                blocks.push(EmailBlock::Blockquote { blocks: inner });
            }
            continue;
        }

        let mut para_lines = Vec::new();
        while idx < lines.len() {
            let l = lines[idx];
            let t = l.trim();
            if t.is_empty()
                || t.starts_with('>')
                || is_reply_attribution_line(t)
                || is_signature_start_line(l)
            {
                break;
            }
            para_lines.push(t);
            idx += 1;
        }
        let joined = para_lines.join(" ");
        if !joined.is_empty() {
            blocks.push(EmailBlock::Paragraph {
                spans: linkify_plain_text(&joined),
            });
        }
    }

    blocks
}

fn parse_plain_quoted_tail(lines: &[&str]) -> Vec<EmailBlock> {
    let cleaned: Vec<String> = lines
        .iter()
        .map(|l| {
            let trimmed = l.trim_start();
            if let Some(rest) = trimmed.strip_prefix('>') {
                rest.strip_prefix(' ').unwrap_or(rest).to_string()
            } else {
                (*l).to_string()
            }
        })
        .collect();
    let refs: Vec<&str> = cleaned.iter().map(String::as_str).collect();
    parse_plain_lines(&refs)
}

fn linkify_plain_text(text: &str) -> Vec<InlineSpan> {
    let mut spans = Vec::new();
    let mut text_buf = String::new();

    for (idx, token) in text.split(' ').enumerate() {
        let prefix_space = if idx > 0 { " " } else { "" };
        if (token.starts_with("https://") || token.starts_with("http://"))
            && let Some((url_part, trailing)) = split_trailing_url_punct(token)
            && Url::parse(url_part).is_ok()
        {
            text_buf.push_str(prefix_space);
            if !text_buf.is_empty() {
                spans.push(InlineSpan::Text {
                    text: std::mem::take(&mut text_buf),
                    style: InlineStyle::default(),
                });
            }
            spans.push(InlineSpan::Link {
                text: url_part.to_string(),
                href: url_part.to_string(),
                style: InlineStyle::default(),
            });
            if !trailing.is_empty() {
                text_buf.push_str(trailing);
            }
            continue;
        }
        text_buf.push_str(prefix_space);
        text_buf.push_str(token);
    }

    if !text_buf.is_empty() {
        spans.push(InlineSpan::Text {
            text: text_buf,
            style: InlineStyle::default(),
        });
    }
    spans
}

fn split_trailing_url_punct(token: &str) -> Option<(&str, &str)> {
    let trimmed = token.trim_end_matches(['.', ',', ';', ')', ']']);
    if trimmed.is_empty() {
        return None;
    }
    Some((trimmed, &token[trimmed.len()..]))
}

fn compute_novel_snippet(blocks: &[EmailBlock]) -> String {
    let mut parts = Vec::new();
    for block in blocks {
        if matches!(
            block,
            EmailBlock::CollapsedQuote { .. } | EmailBlock::Signature { .. }
        ) {
            continue;
        }
        collect_block_text(block, &mut parts, false);
    }
    let joined = normalize_inline_whitespace(&parts.join(" "));
    truncate_chars(&joined, 200)
}

fn compute_plain_search_text(blocks: &[EmailBlock]) -> String {
    let mut parts = Vec::new();
    for block in blocks {
        collect_block_text(block, &mut parts, true);
    }
    normalize_inline_whitespace(&parts.join(" "))
}

fn collect_block_text(block: &EmailBlock, out: &mut Vec<String>, include_quotes: bool) {
    match block {
        EmailBlock::Heading { spans, .. } | EmailBlock::Paragraph { spans } => {
            let text = spans_plain_text(spans);
            if !text.trim().is_empty() {
                out.push(text);
            }
        }
        EmailBlock::List { items, .. } => {
            for item in items {
                for b in item {
                    collect_block_text(b, out, include_quotes);
                }
            }
        }
        EmailBlock::Blockquote { blocks: inner } => {
            for b in inner {
                collect_block_text(b, out, include_quotes);
            }
        }
        EmailBlock::CodeBlock { code, .. } => {
            if !code.trim().is_empty() {
                out.push(code.clone());
            }
        }
        EmailBlock::SimpleTable { headers, rows } => {
            out.extend(headers.iter().cloned());
            for row in rows {
                out.extend(row.iter().cloned());
            }
        }
        EmailBlock::ActionButton { label, .. } => out.push(label.clone()),
        EmailBlock::Image { alt: Some(alt), .. } => out.push(alt.clone()),
        EmailBlock::Signature { blocks: inner } => {
            if include_quotes {
                for b in inner {
                    collect_block_text(b, out, include_quotes);
                }
            }
        }
        EmailBlock::CollapsedQuote {
            attribution,
            blocks,
        } => {
            if include_quotes {
                if let Some(attr) = attribution {
                    out.push(attr.clone());
                }
                for b in blocks {
                    collect_block_text(b, out, include_quotes);
                }
            }
        }
        EmailBlock::Divider | EmailBlock::Image { alt: None, .. } => {}
    }
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    let mut chars = s.chars();
    let truncated: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{truncated}…")
    } else {
        truncated
    }
}
