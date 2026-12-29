mod dom;
mod original;
mod quotes;
mod sanitize;

use std::collections::BTreeSet;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use url::Url;

use crate::model::{EmailAddress, ItipMethod, RsvpStatus};

pub use self::original::{OriginalHtml, sanitize_html_fragment};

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

/// Extracts clean, line-preserving plain text from an HTML fragment or email body.
pub fn html_to_plain_text(raw_html: &str) -> String {
    if raw_html.trim().is_empty() {
        return String::new();
    }
    let sanitized = sanitize_email_html(raw_html);
    let dom = ArenaDom::parse(&sanitized.html);
    let root = dom.body_or_root();
    let mut raw = String::new();
    collect_structured_plain_text(&dom, root, &mut raw);
    let mut lines = Vec::new();
    let mut prev_blank = false;
    for line in raw.lines() {
        let cleaned = normalize_inline_whitespace(line);
        if cleaned.is_empty() {
            if !prev_blank && !lines.is_empty() {
                lines.push(String::new());
                prev_blank = true;
            }
        } else {
            lines.push(cleaned);
            prev_blank = false;
        }
    }
    while lines.last().is_some_and(String::is_empty) {
        lines.pop();
    }
    lines.join("\n")
}

fn collect_structured_plain_text(dom: &ArenaDom, root: usize, out: &mut String) {
    enum Step {
        Enter(usize),
        TrChild { id: usize, idx: usize },
        BlockEnd,
    }

    let mut stack = vec![Step::Enter(root)];
    while let Some(step) = stack.pop() {
        match step {
            Step::BlockEnd => {
                if !out.ends_with('\n') {
                    out.push('\n');
                }
            }
            Step::TrChild { id, idx } => {
                if idx > 0 && !out.ends_with([' ', '\n']) {
                    out.push(' ');
                }
                stack.push(Step::Enter(id));
            }
            Step::Enter(id) => match &dom.node(id).kind {
                DomNodeKind::Text(t) => out.push_str(t),
                DomNodeKind::Comment => {}
                DomNodeKind::Document => {
                    for &child in dom.node(id).children.iter().rev() {
                        stack.push(Step::Enter(child));
                    }
                }
                DomNodeKind::Element(el) => {
                    let tag = &*el.name.local;
                    if tag == "br" {
                        out.push('\n');
                        continue;
                    }
                    let is_block = matches!(
                        tag,
                        "p" | "div"
                            | "li"
                            | "tr"
                            | "h1"
                            | "h2"
                            | "h3"
                            | "h4"
                            | "h5"
                            | "h6"
                            | "blockquote"
                            | "hr"
                    );
                    if is_block {
                        if !out.is_empty() && !out.ends_with('\n') {
                            out.push('\n');
                        }
                        stack.push(Step::BlockEnd);
                    }
                    let children = &dom.node(id).children;
                    if tag == "tr" {
                        for (idx, &child) in children.iter().enumerate().rev() {
                            stack.push(Step::TrChild { id: child, idx });
                        }
                    } else {
                        for &child in children.iter().rev() {
                            stack.push(Step::Enter(child));
                        }
                    }
                }
            },
        }
    }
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

enum BlockFrameKind {
    Root,
    Transparent,
    Blockquote,
    Quote { prev_in_quote: bool },
    Signature,
    List { ordered: bool },
    ListItem,
}

enum BlockWorkItem {
    Node(usize),
    TableCell(usize),
    ReadyBlock(EmailBlock),
}

struct BlockFrame {
    kind: BlockFrameKind,
    queue: Vec<BlockWorkItem>,
    blocks: Vec<EmailBlock>,
    list_items: Vec<Vec<EmailBlock>>,
    inline_buf: Vec<InlineSpan>,
}

impl BlockFrame {
    fn from_children(kind: BlockFrameKind, dom: &ArenaDom, container_id: usize) -> Self {
        let queue = dom
            .node(container_id)
            .children
            .iter()
            .rev()
            .copied()
            .map(BlockWorkItem::Node)
            .collect();
        Self {
            kind,
            queue,
            blocks: Vec::new(),
            list_items: Vec::new(),
            inline_buf: Vec::new(),
        }
    }

    fn from_list(ordered: bool, dom: &ArenaDom, list_id: usize) -> Self {
        let queue = dom
            .node(list_id)
            .children
            .iter()
            .rev()
            .copied()
            .filter(|&c| dom.tag_name(c) == Some("li"))
            .map(BlockWorkItem::Node)
            .collect();
        Self {
            kind: BlockFrameKind::List { ordered },
            queue,
            blocks: Vec::new(),
            list_items: Vec::new(),
            inline_buf: Vec::new(),
        }
    }

    fn from_work(kind: BlockFrameKind, mut work: Vec<BlockWorkItem>) -> Self {
        work.reverse();
        Self {
            kind,
            queue: work,
            blocks: Vec::new(),
            list_items: Vec::new(),
            inline_buf: Vec::new(),
        }
    }
}

fn convert_children_to_blocks(
    ctx: &mut AstBuildContext<'_>,
    container_id: usize,
) -> Vec<EmailBlock> {
    let mut frames = vec![BlockFrame::from_children(
        BlockFrameKind::Root,
        ctx.dom,
        container_id,
    )];

    while let Some(frame) = frames.last_mut() {
        let Some(item) = frame.queue.pop() else {
            flush_inline_paragraph(&mut frame.inline_buf, &mut frame.blocks);
            let finished = frames.pop().expect("frame exists");
            match finished.kind {
                BlockFrameKind::Root => return finished.blocks,
                BlockFrameKind::Transparent => {
                    if let Some(parent) = frames.last_mut() {
                        parent.blocks.extend(finished.blocks);
                    }
                }
                BlockFrameKind::Blockquote => {
                    if !finished.blocks.is_empty()
                        && let Some(parent) = frames.last_mut()
                    {
                        parent.blocks.push(EmailBlock::Blockquote {
                            blocks: finished.blocks,
                        });
                    }
                }
                BlockFrameKind::Quote { prev_in_quote } => {
                    ctx.in_quote = prev_in_quote;
                    let mut quoted = finished.blocks;
                    let leading_dividers = quoted
                        .iter()
                        .take_while(|block| matches!(block, EmailBlock::Divider))
                        .count();
                    if leading_dividers > 0 {
                        quoted.drain(..leading_dividers);
                    }
                    let attribution = extract_leading_attribution(&mut quoted);
                    if (!quoted.is_empty() || attribution.is_some())
                        && let Some(parent) = frames.last_mut()
                    {
                        parent.blocks.push(EmailBlock::CollapsedQuote {
                            attribution,
                            blocks: quoted,
                        });
                    }
                }
                BlockFrameKind::Signature => {
                    if !finished.blocks.is_empty()
                        && let Some(parent) = frames.last_mut()
                    {
                        parent.blocks.push(EmailBlock::Signature {
                            blocks: finished.blocks,
                        });
                    }
                }
                BlockFrameKind::ListItem => {
                    if !finished.blocks.is_empty()
                        && let Some(parent) = frames.last_mut()
                    {
                        parent.list_items.push(finished.blocks);
                    }
                }
                BlockFrameKind::List { ordered } => {
                    if !finished.list_items.is_empty()
                        && let Some(parent) = frames.last_mut()
                    {
                        parent.blocks.push(EmailBlock::List {
                            ordered,
                            items: finished.list_items,
                        });
                    }
                }
            }
            continue;
        };

        if matches!(frame.kind, BlockFrameKind::List { .. }) {
            if let BlockWorkItem::Node(li_id) = item {
                frames.push(BlockFrame::from_children(
                    BlockFrameKind::ListItem,
                    ctx.dom,
                    li_id,
                ));
            }
            continue;
        }

        match item {
            BlockWorkItem::ReadyBlock(block) => {
                flush_inline_paragraph(&mut frame.inline_buf, &mut frame.blocks);
                frame.blocks.push(block);
            }
            BlockWorkItem::TableCell(cell_id) => {
                flush_inline_paragraph(&mut frame.inline_buf, &mut frame.blocks);
                frames.push(BlockFrame::from_children(
                    BlockFrameKind::Transparent,
                    ctx.dom,
                    cell_id,
                ));
            }
            BlockWorkItem::Node(child_id) => {
                match &ctx.dom.node(child_id).kind {
                    DomNodeKind::Comment => continue,
                    DomNodeKind::Text(_) => {
                        collect_inline_spans(
                            ctx,
                            child_id,
                            InlineStyle::default(),
                            &mut frame.inline_buf,
                        );
                        continue;
                    }
                    DomNodeKind::Document => {
                        flush_inline_paragraph(&mut frame.inline_buf, &mut frame.blocks);
                        frames.push(BlockFrame::from_children(
                            BlockFrameKind::Transparent,
                            ctx.dom,
                            child_id,
                        ));
                        continue;
                    }
                    DomNodeKind::Element(_) => {}
                }

                let role = ctx.dom.attr(child_id, "data-pim-role");
                if !ctx.in_quote && (role == Some("quote-boundary") || role == Some("quote-header"))
                {
                    flush_inline_paragraph(&mut frame.inline_buf, &mut frame.blocks);
                    let mut remaining = std::mem::take(&mut frame.queue);
                    if role == Some("quote-header") {
                        remaining.push(BlockWorkItem::Node(child_id));
                    }
                    let prev_in_quote = ctx.in_quote;
                    ctx.in_quote = true;
                    frames.push(BlockFrame {
                        kind: BlockFrameKind::Quote { prev_in_quote },
                        queue: remaining,
                        blocks: Vec::new(),
                        list_items: Vec::new(),
                        inline_buf: Vec::new(),
                    });
                    continue;
                }

                if !ctx.in_quote && role == Some("quote") {
                    flush_inline_paragraph(&mut frame.inline_buf, &mut frame.blocks);
                    let prev_in_quote = ctx.in_quote;
                    ctx.in_quote = true;
                    frames.push(BlockFrame::from_children(
                        BlockFrameKind::Quote { prev_in_quote },
                        ctx.dom,
                        child_id,
                    ));
                    continue;
                }

                if role == Some("signature") {
                    flush_inline_paragraph(&mut frame.inline_buf, &mut frame.blocks);
                    frames.push(BlockFrame::from_children(
                        BlockFrameKind::Signature,
                        ctx.dom,
                        child_id,
                    ));
                    continue;
                }

                let tag = ctx.dom.tag_name(child_id).unwrap_or_default();
                if is_inline_tag(tag) {
                    if tag == "a" {
                        if ctx.dom.attr(child_id, "data-pim-cta") == Some("1")
                            && let Some(href) = safe_href(ctx.dom.attr(child_id, "href"))
                        {
                            let label = link_visible_label(ctx.dom, child_id);
                            if !label.is_empty() {
                                flush_inline_paragraph(&mut frame.inline_buf, &mut frame.blocks);
                                frame.blocks.push(EmailBlock::ActionButton { label, href });
                                continue;
                            }
                        }
                        if let Some(img_id) =
                            standalone_unlabeled_block_image_in_link(ctx.dom, child_id)
                        {
                            flush_inline_paragraph(&mut frame.inline_buf, &mut frame.blocks);
                            if let Some(img_block) = build_image_block(ctx, img_id) {
                                frame.blocks.push(img_block);
                            }
                            continue;
                        }
                    }
                    collect_inline_spans(
                        ctx,
                        child_id,
                        InlineStyle::default(),
                        &mut frame.inline_buf,
                    );
                    continue;
                }

                flush_inline_paragraph(&mut frame.inline_buf, &mut frame.blocks);
                match tag {
                    "h1" | "h2" | "h3" | "h4" | "h5" | "h6" => {
                        let level = tag.as_bytes()[1].saturating_sub(b'0').clamp(1, 6);
                        let mut spans = Vec::new();
                        for &grand in &ctx.dom.node(child_id).children {
                            collect_inline_spans(ctx, grand, InlineStyle::default(), &mut spans);
                        }
                        let spans = finalize_spans(spans);
                        if !spans.is_empty() {
                            frame.blocks.push(EmailBlock::Heading { level, spans });
                        }
                    }
                    "hr" => frame.blocks.push(EmailBlock::Divider),
                    "img" => {
                        if let Some(block) = build_image_block(ctx, child_id) {
                            frame.blocks.push(block);
                        }
                    }
                    "pre" => {
                        let (language, code) = extract_code_block(ctx.dom, child_id);
                        if !code.trim().is_empty() {
                            frame.blocks.push(EmailBlock::CodeBlock { language, code });
                        }
                    }
                    "blockquote" => {
                        frames.push(BlockFrame::from_children(
                            BlockFrameKind::Blockquote,
                            ctx.dom,
                            child_id,
                        ));
                    }
                    "ul" | "ol" => {
                        frames.push(BlockFrame::from_list(tag == "ol", ctx.dom, child_id));
                    }
                    "table" => {
                        let work = expand_table_to_work(ctx, child_id);
                        if !work.is_empty() {
                            frames.push(BlockFrame::from_work(BlockFrameKind::Transparent, work));
                        }
                    }
                    _ => {
                        frames.push(BlockFrame::from_children(
                            BlockFrameKind::Transparent,
                            ctx.dom,
                            child_id,
                        ));
                    }
                }
            }
        }
    }

    Vec::new()
}

const SMALL_ICON_MAX_PX: u32 = 36;
const KV_LABEL_MAX_CHARS: usize = 32;
const CTA_LABEL_MAX_CHARS: usize = 80;

fn expand_table_to_work(ctx: &mut AstBuildContext<'_>, table_id: usize) -> Vec<BlockWorkItem> {
    let rows = direct_table_rows(ctx.dom, table_id);
    if rows.is_empty() {
        return Vec::new();
    }

    let row_active_cells: Vec<Vec<usize>> = rows
        .iter()
        .map(|&row_id| {
            direct_row_cells(ctx.dom, row_id)
                .into_iter()
                .filter(|&cell_id| !is_empty_spacer_cell(ctx.dom, cell_id))
                .collect()
        })
        .collect();

    if rows.len() == 1
        && let Some(buttons) = detect_row_cta_buttons(ctx.dom, &row_active_cells[0])
    {
        return buttons.into_iter().map(BlockWorkItem::ReadyBlock).collect();
    }

    let is_single_column_wrapper = row_active_cells
        .iter()
        .all(|cells| cells.len() <= 1 && cells.iter().all(|&c| ctx.dom.tag_name(c) == Some("td")));
    if is_single_column_wrapper {
        let mut unwrapped = Vec::new();
        for cells in row_active_cells {
            for cell_id in cells {
                if let Some(cta) = detect_cell_cta_button(ctx.dom, cell_id) {
                    unwrapped.push(BlockWorkItem::ReadyBlock(cta));
                } else {
                    unwrapped.push(BlockWorkItem::TableCell(cell_id));
                }
            }
        }
        return unwrapped;
    }

    let has_complex = rows.iter().any(|&row_id| {
        direct_row_cells(ctx.dom, row_id)
            .into_iter()
            .any(|cell_id| cell_has_complex_children(ctx.dom, cell_id))
    });

    if !has_complex && let Some(simple_table) = build_simple_table_if_data(ctx.dom, &rows) {
        return vec![BlockWorkItem::ReadyBlock(simple_table)];
    }

    let mut out = Vec::new();
    for cells in row_active_cells {
        if cells.is_empty() {
            continue;
        }
        if let Some(buttons) = detect_row_cta_buttons(ctx.dom, &cells) {
            out.extend(buttons.into_iter().map(BlockWorkItem::ReadyBlock));
            continue;
        }

        let effective = strip_leading_small_icon_cells(ctx.dom, &cells);
        match effective {
            [only_cell] => {
                if let Some(cta) = detect_cell_cta_button(ctx.dom, *only_cell) {
                    out.push(BlockWorkItem::ReadyBlock(cta));
                } else {
                    out.push(BlockWorkItem::TableCell(*only_cell));
                }
            }
            [label_cell, value_cell] => {
                if let Some(kv_blocks) = try_convert_kv_row(ctx, *label_cell, *value_cell) {
                    out.extend(kv_blocks.into_iter().map(BlockWorkItem::ReadyBlock));
                } else {
                    for &cell_id in effective {
                        if let Some(cta) = detect_cell_cta_button(ctx.dom, cell_id) {
                            out.push(BlockWorkItem::ReadyBlock(cta));
                        } else {
                            out.push(BlockWorkItem::TableCell(cell_id));
                        }
                    }
                }
            }
            _ => {
                for &cell_id in effective {
                    if let Some(cta) = detect_cell_cta_button(ctx.dom, cell_id) {
                        out.push(BlockWorkItem::ReadyBlock(cta));
                    } else {
                        out.push(BlockWorkItem::TableCell(cell_id));
                    }
                }
            }
        }
    }
    out
}

fn build_simple_table_if_data(dom: &ArenaDom, rows: &[usize]) -> Option<EmailBlock> {
    let mut headers = Vec::new();
    let mut data_rows = Vec::new();

    for (row_idx, &row_id) in rows.iter().enumerate() {
        let cells = direct_row_cells(dom, row_id);
        if cells.is_empty() {
            continue;
        }
        let all_th = cells.iter().all(|&c| dom.tag_name(c) == Some("th"));
        let values: Vec<String> = cells
            .into_iter()
            .map(|c| normalize_cell_multiline_text(&dom.collect_plain_text(c)))
            .collect();
        if row_idx == 0 && all_th {
            headers = values;
        } else if values.iter().any(|v| !v.is_empty()) {
            data_rows.push(values);
        }
    }

    if headers.is_empty() && data_rows.is_empty() {
        return None;
    }

    let max_cols = headers
        .len()
        .max(data_rows.iter().map(Vec::len).max().unwrap_or(0));
    let keep_cols: Vec<usize> = (0..max_cols)
        .filter(|&col| {
            let header_non_empty = headers.get(col).is_some_and(|v| !v.is_empty());
            let any_row_non_empty = data_rows
                .iter()
                .any(|row| row.get(col).is_some_and(|v| !v.is_empty()));
            header_non_empty || any_row_non_empty
        })
        .collect();

    if keep_cols.is_empty() {
        return None;
    }

    let headers: Vec<String> = if headers.is_empty() {
        Vec::new()
    } else {
        keep_cols
            .iter()
            .filter_map(|&c| headers.get(c).cloned())
            .collect()
    };
    let data_rows: Vec<Vec<String>> = data_rows
        .into_iter()
        .map(|row| {
            keep_cols
                .iter()
                .filter_map(|&c| row.get(c).cloned())
                .collect()
        })
        .filter(|row: &Vec<String>| row.iter().any(|v| !v.is_empty()))
        .collect();

    if headers.is_empty() && data_rows.is_empty() {
        None
    } else {
        Some(EmailBlock::SimpleTable {
            headers,
            rows: data_rows,
        })
    }
}

fn detect_row_cta_buttons(dom: &ArenaDom, active_cells: &[usize]) -> Option<Vec<EmailBlock>> {
    if !(1..=4).contains(&active_cells.len()) {
        return None;
    }
    let mut buttons = Vec::with_capacity(active_cells.len());
    for &cell_id in active_cells {
        buttons.push(detect_cell_cta_button(dom, cell_id)?);
    }
    Some(buttons)
}

fn detect_cell_cta_button(dom: &ArenaDom, cell_id: usize) -> Option<EmailBlock> {
    let mut links = Vec::new();
    collect_descendant_links(dom, cell_id, &mut links);
    if links.len() != 1 {
        return None;
    }
    let link_id = links[0];
    let is_styled_cta = dom.attr(cell_id, "data-pim-cta") == Some("1")
        || dom.attr(link_id, "data-pim-cta") == Some("1")
        || has_descendant_cta_td(dom, cell_id);
    if !is_styled_cta {
        return None;
    }

    let cell_text = normalize_inline_whitespace(&dom.collect_plain_text(cell_id));
    let link_text = link_visible_label(dom, link_id);
    if link_text.is_empty() || link_text.chars().count() > CTA_LABEL_MAX_CHARS {
        return None;
    }
    if !cell_text.is_empty() && cell_text != link_text {
        return None;
    }

    let href = safe_href(dom.attr(link_id, "href"))?;
    Some(EmailBlock::ActionButton {
        label: link_text,
        href,
    })
}

fn has_descendant_cta_td(dom: &ArenaDom, root: usize) -> bool {
    let mut stack: Vec<usize> = dom.node(root).children.to_vec();
    while let Some(id) = stack.pop() {
        if dom.tag_name(id) == Some("td") && dom.attr(id, "data-pim-cta") == Some("1") {
            return true;
        }
        stack.extend(dom.node(id).children.iter().copied());
    }
    false
}

fn collect_descendant_links(dom: &ArenaDom, root: usize, out: &mut Vec<usize>) {
    let mut stack: Vec<usize> = dom.node(root).children.iter().rev().copied().collect();
    while let Some(id) = stack.pop() {
        if dom.tag_name(id) == Some("a") {
            out.push(id);
        } else {
            stack.extend(dom.node(id).children.iter().rev().copied());
        }
    }
}

fn cell_has_complex_children(dom: &ArenaDom, cell_id: usize) -> bool {
    let mut stack: Vec<usize> = dom.node(cell_id).children.to_vec();
    while let Some(id) = stack.pop() {
        if matches!(
            dom.tag_name(id),
            Some(
                "table"
                    | "img"
                    | "ul"
                    | "ol"
                    | "pre"
                    | "blockquote"
                    | "h1"
                    | "h2"
                    | "h3"
                    | "h4"
                    | "h5"
                    | "h6"
            )
        ) || (dom.tag_name(id) == Some("a") && dom.attr(id, "href").is_some())
        {
            return true;
        }
        stack.extend(dom.node(id).children.iter().copied());
    }
    false
}

fn is_empty_spacer_cell(dom: &ArenaDom, cell_id: usize) -> bool {
    if !normalize_inline_whitespace(&dom.collect_plain_text(cell_id)).is_empty() {
        return false;
    }
    !has_descendant_tag(dom, cell_id, &["img", "hr", "pre"])
        && !has_labeled_empty_link(dom, cell_id)
}

fn has_labeled_empty_link(dom: &ArenaDom, root: usize) -> bool {
    let mut stack: Vec<usize> = dom.node(root).children.to_vec();
    while let Some(id) = stack.pop() {
        if dom.tag_name(id) == Some("a")
            && safe_href(dom.attr(id, "href")).is_some()
            && !link_fallback_label(dom, id).is_empty()
        {
            return true;
        }
        stack.extend(dom.node(id).children.iter().copied());
    }
    false
}

fn has_descendant_tag(dom: &ArenaDom, root: usize, tags: &[&str]) -> bool {
    let mut stack: Vec<usize> = dom.node(root).children.to_vec();
    while let Some(id) = stack.pop() {
        if dom.tag_name(id).is_some_and(|t| tags.contains(&t)) {
            return true;
        }
        stack.extend(dom.node(id).children.iter().copied());
    }
    false
}

fn is_small_icon_img(dom: &ArenaDom, img_id: usize) -> bool {
    let width = dom.attr(img_id, "width").and_then(parse_px_dimension);
    let height = dom.attr(img_id, "height").and_then(parse_px_dimension);
    match (width, height) {
        (Some(w), Some(h)) => w <= SMALL_ICON_MAX_PX && h <= SMALL_ICON_MAX_PX,
        (Some(w), None) => w <= SMALL_ICON_MAX_PX,
        (None, Some(h)) => h <= SMALL_ICON_MAX_PX,
        (None, None) => false,
    }
}

fn is_small_icon_cell(dom: &ArenaDom, cell_id: usize) -> bool {
    if !normalize_inline_whitespace(&dom.collect_plain_text(cell_id)).is_empty() {
        return false;
    }
    let mut imgs = Vec::new();
    collect_descendant_imgs(dom, cell_id, &mut imgs);
    !imgs.is_empty() && imgs.iter().all(|&img_id| is_small_icon_img(dom, img_id))
}

fn collect_descendant_imgs(dom: &ArenaDom, root: usize, out: &mut Vec<usize>) {
    let mut stack: Vec<usize> = dom.node(root).children.iter().rev().copied().collect();
    while let Some(id) = stack.pop() {
        if dom.tag_name(id) == Some("img") {
            out.push(id);
        } else {
            stack.extend(dom.node(id).children.iter().rev().copied());
        }
    }
}

fn strip_leading_small_icon_cells<'a>(dom: &ArenaDom, cells: &'a [usize]) -> &'a [usize] {
    let mut start = 0;
    while start + 1 < cells.len() && is_small_icon_cell(dom, cells[start]) {
        start += 1;
    }
    &cells[start..]
}

fn is_kv_label_cell(dom: &ArenaDom, cell_id: usize) -> bool {
    if cell_has_complex_children(dom, cell_id) {
        return false;
    }
    let label = normalize_inline_whitespace(&dom.collect_plain_text(cell_id));
    !label.is_empty() && label.chars().count() <= KV_LABEL_MAX_CHARS
}

fn single_inline_table_cell(dom: &ArenaDom, table_id: usize) -> Option<usize> {
    let rows = direct_table_rows(dom, table_id);
    if rows.len() != 1 {
        return None;
    }
    let active: Vec<usize> = direct_row_cells(dom, rows[0])
        .into_iter()
        .filter(|&c| !is_empty_spacer_cell(dom, c))
        .collect();
    let effective = strip_leading_small_icon_cells(dom, &active);
    if effective.len() == 1 {
        Some(effective[0])
    } else {
        None
    }
}

fn is_kv_value_cell(dom: &ArenaDom, root: usize) -> bool {
    let mut stack: Vec<usize> = dom.node(root).children.to_vec();
    while let Some(child) = stack.pop() {
        match dom.tag_name(child) {
            Some("pre" | "blockquote" | "h1" | "h2" | "h3") => return false,
            Some("img") if !is_small_icon_img(dom, child) => return false,
            Some("table") => {
                let Some(inner_cell) = single_inline_table_cell(dom, child) else {
                    return false;
                };
                stack.extend(dom.node(inner_cell).children.iter().copied());
            }
            _ => {
                stack.extend(dom.node(child).children.iter().copied());
            }
        }
    }
    true
}

fn detect_cell_cta_buttons_only(dom: &ArenaDom, cell_id: usize) -> Option<Vec<EmailBlock>> {
    let mut links = Vec::new();
    collect_descendant_links(dom, cell_id, &mut links);
    if !(1..=4).contains(&links.len()) {
        return None;
    }

    let mut buttons = Vec::with_capacity(links.len());
    let mut combined_link_text = String::new();
    for &link_id in &links {
        let is_cta = dom.attr(link_id, "data-pim-cta") == Some("1")
            || parent_td_is_cta(dom, link_id, cell_id);
        if !is_cta {
            return None;
        }
        let label = link_visible_label(dom, link_id);
        if label.is_empty() || label.chars().count() > CTA_LABEL_MAX_CHARS {
            return None;
        }
        let href = safe_href(dom.attr(link_id, "href"))?;
        if !combined_link_text.is_empty() {
            combined_link_text.push(' ');
        }
        combined_link_text.push_str(&label);
        buttons.push(EmailBlock::ActionButton { label, href });
    }

    let cell_text = normalize_inline_whitespace(&dom.collect_plain_text(cell_id));
    if cell_text == combined_link_text {
        Some(buttons)
    } else {
        None
    }
}

fn parent_td_is_cta(dom: &ArenaDom, mut node_id: usize, stop_at: usize) -> bool {
    while let Some(parent) = dom.node(node_id).parent {
        if dom.tag_name(parent) == Some("td") && dom.attr(parent, "data-pim-cta") == Some("1") {
            return true;
        }
        if parent == stop_at {
            break;
        }
        node_id = parent;
    }
    false
}

fn try_convert_kv_row(
    ctx: &mut AstBuildContext<'_>,
    label_cell: usize,
    value_cell: usize,
) -> Option<Vec<EmailBlock>> {
    if !is_kv_label_cell(ctx.dom, label_cell) {
        return None;
    }
    let raw_label = normalize_inline_whitespace(&ctx.dom.collect_plain_text(label_cell));
    let bold_style = InlineStyle {
        bold: true,
        ..InlineStyle::default()
    };

    if let Some(buttons) = detect_cell_cta_buttons_only(ctx.dom, value_cell) {
        let mut out = Vec::with_capacity(1 + buttons.len());
        out.push(EmailBlock::Paragraph {
            spans: vec![InlineSpan::Text {
                text: raw_label,
                style: bold_style,
            }],
        });
        out.extend(buttons);
        return Some(out);
    }

    if !is_kv_value_cell(ctx.dom, value_cell) {
        return None;
    }

    let mut value_spans = Vec::new();
    let mut starts_with_list = false;
    collect_kv_value_spans(ctx, value_cell, &mut value_spans, &mut starts_with_list);
    let value_spans = finalize_spans(value_spans);
    if value_spans.is_empty() {
        return Some(Vec::new());
    }

    let label_prefix = format_kv_label(&raw_label);
    let separator = if starts_with_list { "\n" } else { " " };
    let mut spans = Vec::with_capacity(value_spans.len() + 2);
    spans.push(InlineSpan::Text {
        text: label_prefix,
        style: bold_style,
    });

    let mut iter = value_spans.into_iter();
    if let Some(first) = iter.next() {
        match first {
            InlineSpan::Text { text, style } if style == InlineStyle::default() => {
                spans.push(InlineSpan::Text {
                    text: format!("{separator}{text}"),
                    style,
                });
            }
            other => {
                spans.push(InlineSpan::Text {
                    text: separator.to_string(),
                    style: InlineStyle::default(),
                });
                spans.push(other);
            }
        }
        spans.extend(iter);
    }

    Some(vec![EmailBlock::Paragraph { spans }])
}

fn format_kv_label(label: &str) -> String {
    if label.ends_with([':', '：', '?']) {
        label.to_string()
    } else {
        format!("{label}:")
    }
}

fn collect_kv_value_spans(
    ctx: &mut AstBuildContext<'_>,
    root_container: usize,
    root_out: &mut Vec<InlineSpan>,
    root_starts_with_list: &mut bool,
) {
    enum KvFrameKind {
        Root,
        List { ordered: bool, item_num: usize },
        ListItem { ordered: bool },
    }

    struct KvFrame {
        kind: KvFrameKind,
        stack: Vec<usize>,
        out: Vec<InlineSpan>,
        starts_with_list: bool,
    }

    let initial_children: Vec<usize> = ctx
        .dom
        .node(root_container)
        .children
        .iter()
        .rev()
        .copied()
        .collect();
    let mut frames = vec![KvFrame {
        kind: KvFrameKind::Root,
        stack: initial_children,
        out: std::mem::take(root_out),
        starts_with_list: *root_starts_with_list,
    }];

    while let Some(frame) = frames.last_mut() {
        let Some(child_id) = frame.stack.pop() else {
            let finished = frames.pop().expect("kv frame exists");
            match finished.kind {
                KvFrameKind::Root => {
                    *root_out = finished.out;
                    *root_starts_with_list = finished.starts_with_list;
                    return;
                }
                KvFrameKind::List { .. } => {
                    if let Some(parent) = frames.last_mut() {
                        for span in finished.out {
                            append_span(&mut parent.out, span);
                        }
                    }
                }
                KvFrameKind::ListItem { ordered } => {
                    let item_spans = finalize_spans(finished.out);
                    if item_spans.is_empty() {
                        continue;
                    }
                    if let Some(parent) = frames.last_mut() {
                        let item_num = match &mut parent.kind {
                            KvFrameKind::List { item_num, .. } => {
                                *item_num += 1;
                                *item_num
                            }
                            _ => 1,
                        };
                        if !spans_are_blank(&parent.out) && !spans_end_with_newline(&parent.out) {
                            push_hard_break(&mut parent.out, InlineStyle::default());
                        }
                        let bullet = if ordered {
                            format!("{item_num}. ")
                        } else {
                            "• ".to_string()
                        };
                        push_text_span(&mut parent.out, &bullet, InlineStyle::default());
                        for span in item_spans {
                            append_span(&mut parent.out, span);
                        }
                    }
                }
            }
            continue;
        };

        if let KvFrameKind::List { ordered, .. } = frame.kind {
            let li_children: Vec<usize> = ctx
                .dom
                .node(child_id)
                .children
                .iter()
                .rev()
                .copied()
                .collect();
            frames.push(KvFrame {
                kind: KvFrameKind::ListItem { ordered },
                stack: li_children,
                out: Vec::new(),
                starts_with_list: false,
            });
            continue;
        }

        match &ctx.dom.node(child_id).kind {
            DomNodeKind::Comment | DomNodeKind::Document => {}
            DomNodeKind::Text(_) => {
                collect_inline_spans(ctx, child_id, InlineStyle::default(), &mut frame.out);
            }
            DomNodeKind::Element(el) => {
                let tag = el.name.local.as_ref();
                match tag {
                    "img" => {}
                    "div" | "p" => {
                        if !spans_are_blank(&frame.out) && !spans_end_with_newline(&frame.out) {
                            push_hard_break(&mut frame.out, InlineStyle::default());
                        }
                        frame
                            .stack
                            .extend(ctx.dom.node(child_id).children.iter().rev().copied());
                    }
                    "ul" | "ol" => {
                        let ordered = tag == "ol";
                        if spans_are_blank(&frame.out) {
                            frame.out.clear();
                            frame.starts_with_list = true;
                        }
                        let list_items: Vec<usize> = ctx
                            .dom
                            .node(child_id)
                            .children
                            .iter()
                            .rev()
                            .copied()
                            .filter(|&c| ctx.dom.tag_name(c) == Some("li"))
                            .collect();
                        if !list_items.is_empty() {
                            if !spans_are_blank(&frame.out) && !spans_end_with_newline(&frame.out) {
                                push_hard_break(&mut frame.out, InlineStyle::default());
                            }
                            frames.push(KvFrame {
                                kind: KvFrameKind::List {
                                    ordered,
                                    item_num: 0,
                                },
                                stack: list_items,
                                out: Vec::new(),
                                starts_with_list: false,
                            });
                        }
                    }
                    "table" => {
                        if let Some(inner_cell) = single_inline_table_cell(ctx.dom, child_id) {
                            if !spans_are_blank(&frame.out) && !spans_end_with_newline(&frame.out) {
                                push_hard_break(&mut frame.out, InlineStyle::default());
                            }
                            frame
                                .stack
                                .extend(ctx.dom.node(inner_cell).children.iter().rev().copied());
                        }
                    }
                    _ => {
                        collect_inline_spans(ctx, child_id, InlineStyle::default(), &mut frame.out);
                    }
                }
            }
        }
    }
}

fn spans_are_blank(spans: &[InlineSpan]) -> bool {
    spans.iter().all(|span| match span {
        InlineSpan::Text { text, .. } => text.trim().is_empty(),
        InlineSpan::Link { text, .. } | InlineSpan::Code { text } => text.trim().is_empty(),
    })
}

fn spans_end_with_newline(spans: &[InlineSpan]) -> bool {
    matches!(spans.last(), Some(InlineSpan::Text { text, .. }) if text.ends_with('\n'))
}

fn append_span(out: &mut Vec<InlineSpan>, span: InlineSpan) {
    if let InlineSpan::Text { text, style } = span {
        if let Some(InlineSpan::Text {
            text: existing,
            style: prev_style,
        }) = out.last_mut()
            && *prev_style == style
        {
            existing.push_str(&text);
            return;
        }
        out.push(InlineSpan::Text { text, style });
    } else {
        out.push(span);
    }
}

fn link_visible_label(dom: &ArenaDom, link_id: usize) -> String {
    let text = normalize_inline_whitespace(&dom.collect_plain_text(link_id));
    if !text.is_empty() {
        return text;
    }
    link_fallback_label(dom, link_id)
}

fn link_fallback_label(dom: &ArenaDom, link_id: usize) -> String {
    if let Some(aria) = dom
        .attr(link_id, "aria-label")
        .map(normalize_inline_whitespace)
        .filter(|s| !s.is_empty())
    {
        return aria;
    }
    if let Some(title) = dom
        .attr(link_id, "title")
        .map(normalize_inline_whitespace)
        .filter(|s| !s.is_empty())
    {
        return title;
    }
    find_descendant_img_alt(dom, link_id).unwrap_or_default()
}

fn find_descendant_img_alt(dom: &ArenaDom, root: usize) -> Option<String> {
    let mut stack: Vec<usize> = dom.node(root).children.iter().rev().copied().collect();
    while let Some(id) = stack.pop() {
        if dom.tag_name(id) == Some("img")
            && let Some(alt) = dom
                .attr(id, "alt")
                .or_else(|| dom.attr(id, "title"))
                .map(normalize_inline_whitespace)
                .filter(|s| !s.is_empty())
        {
            return Some(alt);
        }
        stack.extend(dom.node(id).children.iter().rev().copied());
    }
    None
}

fn standalone_unlabeled_block_image_in_link(dom: &ArenaDom, link_id: usize) -> Option<usize> {
    if !link_visible_label(dom, link_id).is_empty() {
        return None;
    }
    let mut imgs = Vec::new();
    collect_descendant_imgs(dom, link_id, &mut imgs);
    if imgs.len() == 1 && !is_small_icon_img(dom, imgs[0]) {
        Some(imgs[0])
    } else {
        None
    }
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
    root: usize,
    root_style: InlineStyle,
    out: &mut Vec<InlineSpan>,
) {
    let mut stack = vec![(root, root_style)];
    while let Some((id, style)) = stack.pop() {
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
                        for &child in ctx.dom.node(id).children.iter().rev() {
                            stack.push((child, next));
                        }
                    }
                    "em" | "i" => {
                        let next = InlineStyle {
                            italic: true,
                            ..style
                        };
                        for &child in ctx.dom.node(id).children.iter().rev() {
                            stack.push((child, next));
                        }
                    }
                    "u" => {
                        let next = InlineStyle {
                            underline: true,
                            ..style
                        };
                        for &child in ctx.dom.node(id).children.iter().rev() {
                            stack.push((child, next));
                        }
                    }
                    "s" | "del" | "strike" => {
                        let next = InlineStyle {
                            strikethrough: true,
                            ..style
                        };
                        for &child in ctx.dom.node(id).children.iter().rev() {
                            stack.push((child, next));
                        }
                    }
                    "code" => {
                        let code = ctx.dom.collect_plain_text(id);
                        if !code.is_empty() {
                            out.push(InlineSpan::Code { text: code });
                        }
                    }
                    "a" => {
                        let link_text =
                            normalize_inline_whitespace(&ctx.dom.collect_plain_text(id));
                        if let Some(href) = safe_href(ctx.dom.attr(id, "href")) {
                            let label = if link_text.is_empty() {
                                link_fallback_label(ctx.dom, id)
                            } else {
                                link_text
                            };
                            if !label.is_empty() {
                                out.push(InlineSpan::Link {
                                    text: label,
                                    href,
                                    style,
                                });
                            }
                        } else if !link_text.is_empty() {
                            push_text_span(out, &link_text, style);
                        }
                    }
                    _ => {
                        for &child in ctx.dom.node(id).children.iter().rev() {
                            stack.push((child, style));
                        }
                    }
                }
            }
            DomNodeKind::Document | DomNodeKind::Comment => {}
        }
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
    let mut leading_empty = 0usize;
    for span in &mut spans {
        let InlineSpan::Text { text, .. } = span else {
            break;
        };
        let trimmed = text.trim_start_matches([' ', '\n']);
        if trimmed.is_empty() {
            leading_empty += 1;
            continue;
        }
        if trimmed.len() != text.len() {
            *text = trimmed.to_string();
        }
        break;
    }
    if leading_empty > 0 {
        spans.drain(..leading_empty);
    }
    while let Some(InlineSpan::Text { text, .. }) = spans.last_mut() {
        let trimmed = text.trim_end_matches([' ', '\n']).to_string();
        if trimmed.is_empty() {
            spans.pop();
            continue;
        }
        *text = trimmed;
        break;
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

fn is_invisible_preheader_char(ch: char) -> bool {
    matches!(
        ch,
        '\u{034f}' | '\u{200b}' | '\u{200c}' | '\u{feff}' | '\u{00ad}'
    )
}

fn collapse_html_whitespace(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut last_space = false;
    for ch in input.chars() {
        if is_invisible_preheader_char(ch) {
            continue;
        }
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
    let filtered: String = input
        .chars()
        .filter(|&ch| !is_invisible_preheader_char(ch))
        .collect();
    filtered.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn normalize_cell_multiline_text(input: &str) -> String {
    let lines: Vec<String> = input
        .split('\n')
        .map(normalize_inline_whitespace)
        .filter(|line| !line.is_empty())
        .collect();
    lines.join("\n")
}

const MAX_PLAIN_QUOTE_DEPTH: usize = 64;

fn build_from_plain_text(plain: &str, calendar_banner: Option<CalendarInviteBanner>) -> EmailAst {
    let normalized = plain.replace("\r\n", "\n");
    let raw_lines: Vec<&str> = normalized.lines().collect();
    let blocks = parse_plain_lines(&raw_lines, 0);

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

fn strip_one_quote_prefix(line: &str) -> Option<&str> {
    let rest = line.trim_start().strip_prefix('>')?;
    Some(rest.strip_prefix(' ').unwrap_or(rest))
}

fn strip_all_quote_prefixes(mut line: &str) -> &str {
    while let Some(rest) = strip_one_quote_prefix(line) {
        line = rest;
    }
    line
}

fn parse_plain_flat_paragraphs(lines: &[&str]) -> Vec<EmailBlock> {
    let mut blocks = Vec::new();
    let mut idx = 0;
    while idx < lines.len() {
        if lines[idx].trim().is_empty() {
            idx += 1;
            continue;
        }
        let mut para_lines = Vec::new();
        while idx < lines.len() {
            let t = lines[idx].trim();
            if t.is_empty() {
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

fn parse_plain_lines(lines: &[&str], quote_depth: usize) -> Vec<EmailBlock> {
    let mut blocks = Vec::new();
    let mut idx = 0;

    while idx < lines.len() {
        let line = lines[idx];
        let trimmed = line.trim();
        if trimmed.is_empty() {
            idx += 1;
            continue;
        }

        if quote_depth < MAX_PLAIN_QUOTE_DEPTH && is_reply_attribution_line(trimmed) {
            let quoted = parse_plain_quoted_tail(&lines[idx + 1..], quote_depth + 1);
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
                if j > idx
                    && quote_depth < MAX_PLAIN_QUOTE_DEPTH
                    && is_reply_attribution_line(lines[j].trim())
                {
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
                let stripped = if quote_depth >= MAX_PLAIN_QUOTE_DEPTH {
                    strip_all_quote_prefixes(lines[idx])
                } else {
                    strip_one_quote_prefix(lines[idx]).unwrap_or("")
                };
                quoted_lines.push(stripped);
                idx += 1;
            }
            if quote_depth >= MAX_PLAIN_QUOTE_DEPTH {
                blocks.extend(parse_plain_flat_paragraphs(&quoted_lines));
            } else {
                let inner = parse_plain_lines(&quoted_lines, quote_depth + 1);
                if !inner.is_empty() {
                    blocks.push(EmailBlock::Blockquote { blocks: inner });
                }
            }
            continue;
        }

        let mut para_lines = Vec::new();
        while idx < lines.len() {
            let l = lines[idx];
            let t = l.trim();
            if t.is_empty()
                || t.starts_with('>')
                || (quote_depth < MAX_PLAIN_QUOTE_DEPTH && is_reply_attribution_line(t))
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

fn parse_plain_quoted_tail(lines: &[&str], quote_depth: usize) -> Vec<EmailBlock> {
    let cleaned: Vec<&str> = lines
        .iter()
        .map(|&l| strip_one_quote_prefix(l).unwrap_or(l))
        .collect();
    parse_plain_lines(&cleaned, quote_depth)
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

fn collect_block_text(root: &EmailBlock, out: &mut Vec<String>, include_quotes: bool) {
    let mut stack = vec![root];
    while let Some(block) = stack.pop() {
        match block {
            EmailBlock::Heading { spans, .. } | EmailBlock::Paragraph { spans } => {
                let text = spans_plain_text(spans);
                if !text.trim().is_empty() {
                    out.push(text);
                }
            }
            EmailBlock::List { items, .. } => {
                for item in items.iter().rev() {
                    for b in item.iter().rev() {
                        stack.push(b);
                    }
                }
            }
            EmailBlock::Blockquote { blocks: inner } => {
                for b in inner.iter().rev() {
                    stack.push(b);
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
                    for b in inner.iter().rev() {
                        stack.push(b);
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
                    for b in blocks.iter().rev() {
                        stack.push(b);
                    }
                }
            }
            EmailBlock::Divider | EmailBlock::Image { alt: None, .. } => {}
        }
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
