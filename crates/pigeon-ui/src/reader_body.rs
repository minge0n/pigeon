use std::collections::HashSet;
use std::ops::Range;
use std::sync::Arc;

use gpui::{
    AnyElement, ClickEvent, ClipboardItem, Context, FontStyle, HighlightStyle, InteractiveText,
    MouseButton, MouseDownEvent, ObjectFit, Pixels, Point, RenderImage, SharedString,
    StrikethroughStyle, StyledText, UnderlineStyle, Window, div, img, prelude::*, px, relative,
};
use noon::{
    Button, ButtonSize, CodeBlock, FontWeight, Icon, IconName, MotionDuration, MotionExt,
    NoonAppExt, NoonColors, Radius, SETTLE_RISE_PX, Separator, TypeScale, tabular_nums,
};
use pigeon_core::email_ast::{EmailBlock, ImageSource, InlineSpan, InlineStyle};
use pigeon_core::model::MessageId;

use crate::reader_selection::{
    Lead, ReaderTexts, ShortenedAddress, TextPoint, TextSource, highlight_selection, part_of,
};
use crate::reader_table::{TableColumn, TableLayout, lay_out_table, link_addresses};
use crate::thread_link::ThreadLink;

pub type QuoteKey = (MessageId, usize);

const LINK_TOOLTIP_MAX_CHARS: usize = 90;
/// A longer address that nobody gave a name is shown by its site.
const MAX_RAW_ADDRESS_CHARS: usize = 64;
const MAX_ADDRESS_CODE_CHARS: usize = 24;
/// Smaller images decorate a message and say nothing.
const DECORATIVE_IMAGE_MAX_PX: u32 = 48;
const DETAIL_LABEL_WIDTH: f32 = 112.0;
const CELL_PADDING_X: f32 = 12.0;
/// The room a letter of [`TypeScale::SM`] takes, with some to spare for wide ones.
const CELL_LETTER_WIDTH: f32 = 8.0;
/// Quotes and lists further inside are laid out flat, because GPUI goes into every level with a
/// few calls, and a sender can nest hundreds.
pub(crate) const MAX_READER_NESTING_DEPTH: usize = 32;

/// The view a message body is drawn in. It owns what clicks inside the body do.
pub(crate) trait MessageBodyHost: Sized + 'static {
    fn toggle_quote(&mut self, key: QuoteKey, cx: &mut Context<Self>);

    fn open_link(&mut self, href: &str, window: &mut Window, cx: &mut Context<Self>);

    /// Whether a click on this link would do something.
    fn opens(href: &str) -> bool {
        is_openable_link(href)
    }

    /// Whether the press that ends now selected text, so that it is not a click on a link.
    fn has_marked_text(&self) -> bool {
        false
    }

    fn show_link_menu(
        &mut self,
        _href: &str,
        _position: Point<Pixels>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) {
    }
}

#[derive(Debug, Clone)]
pub(crate) enum BodyImage {
    /// An image the user is about to send, which this Mac does not fetch.
    Placeholder,
    Blocked,
    Loading,
    Ready(Arc<RenderImage>),
    Unavailable,
}

pub(crate) fn is_openable_link(href: &str) -> bool {
    let lower = href.trim_start().to_ascii_lowercase();
    lower.starts_with("https://") || lower.starts_with("http://") || lower.starts_with("mailto:")
}

/// `meet.google.com/abc-defg-hij` or `calendar.google.com/…` for an address that is too long to
/// read. The code of a meeting stays, because people compare it.
fn short_address(text: &str) -> Option<String> {
    let text = text.trim();
    if text.chars().count() <= MAX_RAW_ADDRESS_CHARS {
        return None;
    }
    let url = url::Url::parse(text).ok()?;
    let host = url.host_str()?.trim_start_matches("www.").to_string();
    let path = url.path().trim_matches('/');
    let last = path.rsplit('/').next().unwrap_or_default();
    let is_code = last.contains('-') || last.chars().any(|letter| letter.is_ascii_digit());
    Some(if is_code && path.len() <= MAX_ADDRESS_CODE_CHARS {
        format!("{host}/{path}")
    } else {
        format!("{host}/…")
    })
}

/// What an image says in words, unless that is a file name, an address, or nothing in particular.
fn telling_alt(alt: Option<&str>) -> Option<&str> {
    const GENERIC: [&str; 8] = [
        "image", "icon", "logo", "spacer", "bullet", "arrow", "photo", "picture",
    ];
    let alt = alt?.trim();
    let lower = alt.to_ascii_lowercase();
    let is_file = lower.contains("://")
        || [".png", ".gif", ".jpg", ".jpeg", ".svg", ".webp"]
            .iter()
            .any(|ending| lower.ends_with(ending));
    let says_something = !alt.is_empty() && !is_file && !GENERIC.contains(&lower.as_str());
    says_something.then_some(alt)
}

fn is_blank(block: &EmailBlock) -> bool {
    match block {
        EmailBlock::Paragraph { spans } => spans.iter().all(|span| match span {
            InlineSpan::Text { text, .. }
            | InlineSpan::Link { text, .. }
            | InlineSpan::Code { text } => text.trim().is_empty(),
        }),
        _ => false,
    }
}

/// How many blocks from the start of `blocks` are buttons with nothing but blank lines between
/// them, and which of them are the buttons.
fn button_row(blocks: &[EmailBlock]) -> (usize, Vec<(&str, &str)>) {
    let mut length = 0;
    let mut buttons = Vec::new();
    for (index, block) in blocks.iter().enumerate() {
        match block {
            EmailBlock::ActionButton { label, href } => {
                buttons.push((label.as_str(), href.as_str()));
                length = index + 1;
            }
            block if is_blank(block) => {}
            _ => break,
        }
    }
    (length, buttons)
}

/// The blocks inside a block, from top to bottom.
fn nested_blocks(block: &EmailBlock) -> Vec<&EmailBlock> {
    match block {
        EmailBlock::List { items, .. } => items.iter().flatten().collect(),
        EmailBlock::Blockquote { blocks }
        | EmailBlock::Signature { blocks }
        | EmailBlock::CollapsedQuote { blocks, .. } => blocks.iter().collect(),
        _ => Vec::new(),
    }
}

pub(crate) fn holds_blocks(block: &EmailBlock) -> bool {
    matches!(
        block,
        EmailBlock::List { .. }
            | EmailBlock::Blockquote { .. }
            | EmailBlock::Signature { .. }
            | EmailBlock::CollapsedQuote { .. }
    )
}

/// Every block at any depth, and each one before what is inside it. Does not recurse.
pub(crate) fn all_blocks(blocks: &[EmailBlock]) -> impl Iterator<Item = &EmailBlock> {
    let mut rest: Vec<&EmailBlock> = blocks.iter().rev().collect();
    std::iter::from_fn(move || {
        let block = rest.pop()?;
        rest.extend(nested_blocks(block).into_iter().rev());
        Some(block)
    })
}

/// The keys of the quotes a reader sees first, not the ones nested inside them. The numbering
/// matches the order [`BodyRenderer`] walks the blocks in.
pub(crate) fn outer_quote_keys(message_id: MessageId, blocks: &[EmailBlock]) -> Vec<QuoteKey> {
    let mut keys = Vec::new();
    let mut next_outer = 0;
    let quotes = all_blocks(blocks).filter_map(|block| match block {
        EmailBlock::CollapsedQuote { blocks, .. } => Some(blocks),
        _ => None,
    });
    for (index, quoted) in quotes.enumerate() {
        if index == next_outer {
            keys.push((message_id, index));
            next_outer += 1 + count_quotes(quoted);
        }
    }
    keys
}

fn count_quotes(blocks: &[EmailBlock]) -> usize {
    all_blocks(blocks)
        .filter(|block| matches!(block, EmailBlock::CollapsedQuote { .. }))
        .count()
}

struct InlineText {
    text: String,
    highlights: Vec<(Range<usize>, HighlightStyle)>,
    mono_ranges: Vec<(Range<usize>, SharedString)>,
    link_ranges: Vec<Range<usize>>,
    link_targets: Vec<String>,
    addresses: Vec<ShortenedAddress>,
}

impl InlineText {
    fn build(
        spans: &[InlineSpan],
        colors: NoonColors,
        mono: &SharedString,
        opens: fn(&str) -> bool,
    ) -> Self {
        let mut inline = Self {
            text: String::new(),
            highlights: Vec::new(),
            mono_ranges: Vec::new(),
            link_ranges: Vec::new(),
            link_targets: Vec::new(),
            addresses: Vec::new(),
        };
        let spans = spans.iter().flat_map(|span| match span {
            InlineSpan::Text { text, style } => link_addresses(text, *style),
            InlineSpan::Link { .. } | InlineSpan::Code { .. } => vec![span.clone()],
        });
        for span in spans {
            let start = inline.text.len();
            match &span {
                InlineSpan::Text { text, style } => {
                    inline.text.push_str(text);
                    if *style != InlineStyle::default() {
                        inline
                            .highlights
                            .push((start..inline.text.len(), emphasis(*style, colors)));
                    }
                }
                InlineSpan::Link { text, href, style } => {
                    let short = short_address(text);
                    inline.text.push_str(short.as_deref().unwrap_or(text));
                    let range = start..inline.text.len();
                    let mut highlight = emphasis(*style, colors);
                    if ThreadLink::parse(href).is_some() {
                        highlight.background_color = Some(colors.surface_2);
                    }
                    if short.is_some() {
                        highlight.background_color = Some(colors.surface_2);
                        let address = SharedString::from(text.trim().to_string());
                        inline.addresses.push((range.clone(), address));
                    }
                    highlight.color = Some(colors.info.text);
                    highlight.underline = Some(UnderlineStyle {
                        thickness: px(1.0),
                        color: Some(colors.info.text.opacity(0.4)),
                        wavy: false,
                    });
                    inline.highlights.push((range.clone(), highlight));
                    if opens(href) {
                        inline.link_ranges.push(range);
                        inline.link_targets.push(href.clone());
                    }
                }
                InlineSpan::Code { text } => {
                    inline.text.push_str(text);
                    let range = start..inline.text.len();
                    inline.highlights.push((
                        range.clone(),
                        HighlightStyle {
                            background_color: Some(colors.surface_2),
                            ..HighlightStyle::default()
                        },
                    ));
                    inline.mono_ranges.push((range, mono.clone()));
                }
            }
        }
        inline
    }
}

fn emphasis(style: InlineStyle, colors: NoonColors) -> HighlightStyle {
    HighlightStyle {
        font_weight: style.bold.then_some(FontWeight::SEMIBOLD),
        font_style: style.italic.then_some(FontStyle::Italic),
        underline: style.underline.then_some(UnderlineStyle {
            thickness: px(1.0),
            color: None,
            wavy: false,
        }),
        strikethrough: style.strikethrough.then_some(StrikethroughStyle {
            thickness: px(1.0),
            color: Some(colors.text_3),
        }),
        ..HighlightStyle::default()
    }
}

/// Where the text of a message is noted down, so that the pointer can select it.
struct SelectableBody {
    source: TextSource,
    texts: ReaderTexts,
    selected: Option<Range<TextPoint>>,
}

pub(crate) struct BodyRenderer<'a> {
    message_id: MessageId,
    colors: NoonColors,
    open_quotes: &'a HashSet<QuoteKey>,
    image_for: &'a dyn Fn(&ImageSource) -> BodyImage,
    selectable: Option<SelectableBody>,
    /// How the next text follows the one before it. A paragraph break, unless its block says
    /// otherwise.
    next_lead: Option<Lead>,
    text_count: usize,
    next_quote: usize,
    next_element: usize,
    depth: usize,
}

impl<'a> BodyRenderer<'a> {
    pub(crate) fn new(
        message_id: MessageId,
        colors: NoonColors,
        open_quotes: &'a HashSet<QuoteKey>,
        image_for: &'a dyn Fn(&ImageSource) -> BodyImage,
    ) -> Self {
        Self {
            message_id,
            colors,
            open_quotes,
            image_for,
            selectable: None,
            next_lead: None,
            text_count: 0,
            next_quote: 0,
            next_element: 0,
            depth: 0,
        }
    }

    pub(crate) fn selectable(
        mut self,
        source: TextSource,
        texts: ReaderTexts,
        selected: Option<Range<TextPoint>>,
    ) -> Self {
        self.selectable = Some(SelectableBody {
            source,
            texts,
            selected,
        });
        self
    }

    /// Holds the text that was laid out last.
    fn text_box(&self) -> gpui::Div {
        let index = self.text_count.saturating_sub(1);
        div()
            .debug_selector(move || format!("body-text-{index}"))
            .min_w_0()
            .cursor_text()
    }

    /// Lays out one piece of text, with the part of it that is selected.
    fn text(
        &mut self,
        text: SharedString,
        highlights: Vec<(Range<usize>, HighlightStyle)>,
        addresses: Vec<ShortenedAddress>,
    ) -> StyledText {
        self.text_count += 1;
        let lead = self.next_lead.take().unwrap_or_else(Lead::paragraph);
        let styled = StyledText::new(text.clone());
        let Some(body) = &self.selectable else {
            return styled.with_highlights(highlights);
        };
        let length = text.len();
        let layout = styled.layout().clone();
        let index = body.texts.add(body.source, text, addresses, layout, lead);
        let selected = body
            .selected
            .as_ref()
            .and_then(|selected| part_of(selected, index, length));
        styled.with_highlights(match selected {
            Some(selected) => highlight_selection(highlights, selected, self.colors.selection),
            None => highlights,
        })
    }

    fn element_id(&mut self, role: &str) -> SharedString {
        self.next_element += 1;
        SharedString::from(format!(
            "body-{}-{role}-{}",
            self.message_id, self.next_element
        ))
    }

    pub(crate) fn blocks<H: MessageBodyHost>(
        &mut self,
        blocks: &[EmailBlock],
        cx: &mut Context<H>,
    ) -> Vec<AnyElement> {
        let mut elements = Vec::with_capacity(blocks.len());
        let mut rest = blocks;
        while let Some(block) = rest.first() {
            let (length, buttons) = button_row(rest);
            if buttons.len() > 1 {
                elements.push(self.buttons(&buttons, cx));
                rest = &rest[length..];
                continue;
            }
            if let Some(element) = self.block(block, cx) {
                elements.push(element);
            }
            rest = &rest[1..];
        }
        elements
    }

    /// Choices that belong together, such as the answers to an invitation, in one row.
    fn buttons<H: MessageBodyHost>(
        &mut self,
        buttons: &[(&str, &str)],
        cx: &mut Context<H>,
    ) -> AnyElement {
        let buttons: Vec<AnyElement> = buttons
            .iter()
            .enumerate()
            .map(|(index, (label, href))| {
                div()
                    .debug_selector(move || format!("body-button-{index}"))
                    .child(self.button(label, href, cx))
                    .into_any_element()
            })
            .collect();
        div()
            .flex()
            .flex_row()
            .flex_wrap()
            .gap(px(8.0))
            .children(buttons)
            .into_any_element()
    }

    fn button<H: MessageBodyHost>(
        &mut self,
        label: &str,
        href: &str,
        cx: &mut Context<H>,
    ) -> gpui::Div {
        let (href, menu_href) = (href.to_string(), href.to_string());
        let openable = H::opens(&href);
        div()
            .flex()
            .when(openable, |el| {
                el.on_mouse_down(
                    MouseButton::Right,
                    cx.listener(move |host, event: &MouseDownEvent, window, cx| {
                        host.show_link_menu(&menu_href, event.position, window, cx);
                        cx.stop_propagation();
                    }),
                )
            })
            .child(
                Button::outline(self.element_id("action"), label.to_string())
                    .size(ButtonSize::Sm)
                    .trailing_icon(IconName::ArrowUpRight)
                    .disabled(!openable)
                    .on_click(cx.listener(move |host, _: &ClickEvent, window, cx| {
                        host.open_link(&href, window, cx)
                    })),
            )
    }

    fn table<H: MessageBodyHost>(
        &mut self,
        headers: &[String],
        rows: &[Vec<String>],
        cx: &mut Context<H>,
    ) -> Option<AnyElement> {
        let table = match lay_out_table(headers, rows)? {
            TableLayout::Text(cells) => {
                let lines: Vec<AnyElement> = cells
                    .iter()
                    .filter_map(|cell| self.plain(cell, cx))
                    .collect();
                div()
                    .flex()
                    .flex_col()
                    .gap(px(6.0))
                    .min_w_0()
                    .children(lines)
                    .into_any_element()
            }
            TableLayout::Details(details) => self.details(&details, cx),
            TableLayout::Data {
                headers,
                rows,
                columns,
            } => self.data_table(&headers, &rows, &columns, cx),
        };
        Some(table)
    }

    fn plain<H: MessageBodyHost>(&mut self, text: &str, cx: &mut Context<H>) -> Option<AnyElement> {
        let span = InlineSpan::Text {
            text: text.to_string(),
            style: InlineStyle::default(),
        };
        self.inline(&[span], cx)
    }

    fn cell<H: MessageBodyHost>(
        &mut self,
        text: &str,
        separator: &'static str,
        cx: &mut Context<H>,
    ) -> Option<AnyElement> {
        self.next_lead = Some(Lead::separated_by(separator));
        let content = self.plain(text, cx);
        self.next_lead = None;
        content
    }

    fn details<H: MessageBodyHost>(
        &mut self,
        details: &[(String, String)],
        cx: &mut Context<H>,
    ) -> AnyElement {
        let colors = self.colors;
        let rows: Vec<AnyElement> = details
            .iter()
            .enumerate()
            .map(|(index, (label, value))| {
                let row_break = if index == 0 { "\n\n" } else { "\n" };
                let value_break = if label.is_empty() { row_break } else { "\t" };
                let label = self.cell(label, row_break, cx);
                let value = self.cell(value, value_break, cx);
                div()
                    .flex()
                    .items_start()
                    .gap(px(16.0))
                    .min_w_0()
                    .child(
                        div()
                            .debug_selector(move || format!("detail-label-{index}"))
                            .w(px(DETAIL_LABEL_WIDTH))
                            .flex_shrink_0()
                            .text_color(colors.text_3)
                            .children(label),
                    )
                    .child(
                        div()
                            .debug_selector(move || format!("detail-value-{index}"))
                            .flex_1()
                            .min_w_0()
                            .children(value),
                    )
                    .into_any_element()
            })
            .collect();
        div()
            .debug_selector(|| "body-details".to_string())
            .flex()
            .flex_col()
            .gap(px(8.0))
            .min_w_0()
            .text_size(px(TypeScale::BASE))
            .line_height(relative(1.5))
            .children(rows)
            .into_any_element()
    }

    fn data_row<H: MessageBodyHost>(
        &mut self,
        cells: &[String],
        columns: &[TableColumn],
        is_first: bool,
        cx: &mut Context<H>,
    ) -> gpui::Div {
        let border = self.colors.border;
        let cells: Vec<AnyElement> = cells
            .iter()
            .zip(columns)
            .enumerate()
            .map(|(index, (text, column))| {
                let content = self.cell(
                    text,
                    match (index, is_first) {
                        (0, true) => "\n\n",
                        (0, false) => "\n",
                        _ => "\t",
                    },
                    cx,
                );
                let word = column.word_chars as f32 * CELL_LETTER_WIDTH;
                div()
                    .debug_selector(move || format!("table-cell-{index}"))
                    .flex_basis(px(word + CELL_PADDING_X * 2.0))
                    .flex_grow(column.weight)
                    .flex_shrink_1()
                    .min_w_0()
                    .px(px(CELL_PADDING_X))
                    .py(px(8.0))
                    .when(index > 0, |el| el.border_l_1().border_color(border))
                    .when(column.is_numeric, |el| {
                        el.flex()
                            .justify_end()
                            .text_right()
                            .font_features(tabular_nums())
                    })
                    .children(content)
                    .into_any_element()
            })
            .collect();
        div().flex().children(cells)
    }

    fn data_table<H: MessageBodyHost>(
        &mut self,
        headers: &[String],
        rows: &[Vec<String>],
        columns: &[TableColumn],
        cx: &mut Context<H>,
    ) -> AnyElement {
        let colors = self.colors;
        let has_headers = !headers.is_empty();
        let header = has_headers.then(|| {
            self.data_row(headers, columns, true, cx)
                .bg(colors.tint)
                .font_weight(FontWeight::MEDIUM)
                .text_color(colors.text_2)
        });
        let rows: Vec<AnyElement> = rows
            .iter()
            .enumerate()
            .map(|(index, row)| {
                self.data_row(row, columns, index == 0 && !has_headers, cx)
                    .when(index > 0 || has_headers, |el| {
                        el.border_t_1().border_color(colors.border)
                    })
                    .into_any_element()
            })
            .collect();
        div()
            .debug_selector(|| "body-table".to_string())
            .flex()
            .flex_col()
            .min_w_0()
            .rounded(px(Radius::SM))
            .border_1()
            .border_color(colors.border)
            .overflow_hidden()
            .text_size(px(TypeScale::SM))
            .line_height(relative(1.45))
            .children(header)
            .children(rows)
            .into_any_element()
    }

    fn stack<H: MessageBodyHost>(
        &mut self,
        blocks: &[EmailBlock],
        cx: &mut Context<H>,
    ) -> gpui::Div {
        let content = if self.depth == MAX_READER_NESTING_DEPTH {
            self.flat_blocks(blocks, cx)
        } else {
            self.depth += 1;
            let content = self.blocks(blocks, cx);
            self.depth -= 1;
            content
        };
        div()
            .flex()
            .flex_col()
            .gap(px(10.0))
            .min_w_0()
            .children(content)
    }

    /// Lays out what the blocks and everything inside them say, one below the other.
    fn flat_blocks<H: MessageBodyHost>(
        &mut self,
        blocks: &[EmailBlock],
        cx: &mut Context<H>,
    ) -> Vec<AnyElement> {
        let mut elements = Vec::new();
        for block in all_blocks(blocks) {
            elements.extend(match block {
                EmailBlock::CollapsedQuote { attribution, .. } => {
                    self.next_quote += 1;
                    attribution.as_deref().and_then(|text| self.plain(text, cx))
                }
                block if holds_blocks(block) => None,
                block => self.block(block, cx),
            });
        }
        elements
    }

    fn block<H: MessageBodyHost>(
        &mut self,
        block: &EmailBlock,
        cx: &mut Context<H>,
    ) -> Option<AnyElement> {
        let colors = self.colors;
        let element = match block {
            EmailBlock::Heading { level, spans } => {
                let size = match level {
                    1 | 2 => TypeScale::XL,
                    3 => TypeScale::LG,
                    _ => TypeScale::MD,
                };
                div()
                    .min_w_0()
                    .pt(px(4.0))
                    .text_size(px(size))
                    .font_weight(FontWeight::SEMIBOLD)
                    .line_height(relative(1.35))
                    .child(self.inline(spans, cx)?)
                    .into_any_element()
            }
            EmailBlock::Paragraph { spans } => div()
                .min_w_0()
                .child(self.inline(spans, cx)?)
                .into_any_element(),
            EmailBlock::List { ordered, items } => {
                let mut list = div().flex().flex_col().gap(px(4.0)).min_w_0();
                for (index, item) in items.iter().enumerate() {
                    let marker = if *ordered {
                        format!("{}.", index + 1)
                    } else {
                        "•".to_string()
                    };
                    self.next_lead = Some(Lead {
                        separator: if index == 0 { "\n\n" } else { "\n" },
                        marker: format!("{marker} "),
                    });
                    list = list.child(
                        div()
                            .flex()
                            .gap(px(8.0))
                            .min_w_0()
                            .child(
                                div()
                                    .flex_shrink_0()
                                    .min_w(px(16.0))
                                    .text_color(colors.text_3)
                                    .child(marker),
                            )
                            .child(self.stack(item, cx).flex_1().gap(px(6.0))),
                    );
                }
                list.into_any_element()
            }
            EmailBlock::Blockquote { blocks } => self
                .stack(blocks, cx)
                .pl(px(14.0))
                .border_l_1()
                .border_color(colors.border_strong)
                .text_color(colors.text_2)
                .into_any_element(),
            EmailBlock::CodeBlock { language, code } => {
                let copy_value = code.clone();
                let text = self.text(code.clone().into(), Vec::new(), Vec::new());
                let block = CodeBlock::styled(self.element_id("code-copy"), text)
                    .when_some(language.clone(), |block, language| block.language(language))
                    .on_copy(move |_, _, cx| {
                        cx.write_to_clipboard(ClipboardItem::new_string(copy_value.clone()))
                    });
                self.text_box().child(block).into_any_element()
            }
            EmailBlock::Divider => Separator::horizontal().into_any_element(),
            EmailBlock::Image {
                source,
                alt,
                width,
                height,
            } => self.image((self.image_for)(source), alt.as_deref(), *width, *height)?,
            EmailBlock::SimpleTable { headers, rows } => self.table(headers, rows, cx)?,
            EmailBlock::ActionButton { label, href } => {
                self.button(label, href, cx).into_any_element()
            }
            EmailBlock::Signature { blocks } => self
                .stack(blocks, cx)
                .gap(px(4.0))
                .text_size(px(TypeScale::SM))
                .text_color(colors.text_3)
                .into_any_element(),
            EmailBlock::CollapsedQuote {
                attribution,
                blocks,
            } => self.collapsed_quote(attribution.as_deref(), blocks, cx),
        };
        Some(element)
    }

    fn collapsed_quote<H: MessageBodyHost>(
        &mut self,
        attribution: Option<&str>,
        blocks: &[EmailBlock],
        cx: &mut Context<H>,
    ) -> AnyElement {
        let colors = self.colors;
        let key = (self.message_id, self.next_quote);
        self.next_quote += 1;
        let open = self.open_quotes.contains(&key);
        let key_label = format!("{}-{}", key.0, key.1);

        let toggle = div()
            .id(SharedString::from(format!("quote-toggle-{key_label}")))
            .flex()
            .items_center()
            .gap(px(4.0))
            .h(px(24.0))
            .pl(px(2.0))
            .pr(px(8.0))
            .rounded(px(Radius::XS))
            .text_size(px(TypeScale::XS))
            .font_weight(FontWeight::MEDIUM)
            .text_color(colors.text_3)
            .cursor_pointer()
            .hover(|style| style.bg(colors.surface_2).text_color(colors.text_1))
            .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| this.toggle_quote(key, cx)))
            .child(
                div()
                    .size(px(16.0))
                    .flex()
                    .items_center()
                    .justify_center()
                    .spring_to(
                        SharedString::from(format!("quote-chevron-{key_label}")),
                        if open { 90.0 } else { 0.0 },
                        move |el, degrees| {
                            el.child(
                                Icon::new(IconName::ChevronRight)
                                    .size(13.0)
                                    .color(colors.text_3)
                                    .rotate(degrees),
                            )
                        },
                    ),
            )
            .child(if open {
                "Hide quoted text"
            } else {
                "Show quoted text"
            });

        let container = div()
            .flex()
            .flex_col()
            .items_start()
            .gap(px(8.0))
            .min_w_0()
            .child(toggle);
        if !open {
            self.next_quote += count_quotes(blocks);
            return container.into_any_element();
        }

        let quoted = self
            .stack(blocks, cx)
            .w_full()
            .pl(px(14.0))
            .border_l_1()
            .border_color(colors.border_strong)
            .text_color(colors.text_2)
            .when_some(attribution, |el, attribution| {
                el.child(
                    div()
                        .text_size(px(TypeScale::XS))
                        .text_color(colors.text_3)
                        .child(attribution.to_string()),
                )
            });
        container
            .child(quoted.rise_in(
                SharedString::from(format!("quote-body-{key_label}")),
                SETTLE_RISE_PX,
                MotionDuration::SETTLE,
            ))
            .into_any_element()
    }

    fn image(
        &self,
        image: BodyImage,
        alt: Option<&str>,
        width: Option<u32>,
        height: Option<u32>,
    ) -> Option<AnyElement> {
        let colors = self.colors;
        let (icon, label) = match image {
            BodyImage::Ready(image) => {
                let image = img(image)
                    .max_w_full()
                    .object_fit(ObjectFit::ScaleDown)
                    .rounded(px(Radius::XS))
                    .when_some(width, |el, width| el.w(px(width as f32)))
                    .when_some(height.filter(|_| width.is_none()), |el, height| {
                        el.h(px(height as f32))
                    });
                return Some(image.into_any_element());
            }
            BodyImage::Placeholder => (IconName::Image, "Image"),
            BodyImage::Blocked => (IconName::EyeOff, "Remote image blocked"),
            BodyImage::Loading => (IconName::Image, "Loading image…"),
            BodyImage::Unavailable => (IconName::Image, "Image unavailable"),
        };
        let is_small = |side: Option<u32>| side.is_some_and(|side| side <= DECORATIVE_IMAGE_MAX_PX);
        if is_small(width) || is_small(height) {
            // The banner above the message already says that images are blocked.
            let words = telling_alt(alt)?.to_string();
            return Some(
                div()
                    .debug_selector(|| "body-small-image".to_string())
                    .flex()
                    .items_center()
                    .gap(px(6.0))
                    .text_size(px(TypeScale::XS))
                    .text_color(colors.text_3)
                    .child(Icon::new(icon).size(12.0).color(colors.text_3))
                    .child(div().min_w_0().truncate().child(words))
                    .into_any_element(),
            );
        }
        let label = match alt.map(str::trim) {
            Some(alt) if !alt.is_empty() => format!("{label} · {alt}"),
            _ => label.to_string(),
        };
        let placeholder = div()
            .debug_selector(|| "body-image-placeholder".to_string())
            .flex()
            .items_center()
            .gap(px(8.0))
            .min_w_0()
            .px(px(12.0))
            .py(px(10.0))
            .rounded(px(Radius::SM))
            .border_1()
            .border_color(colors.border)
            .text_size(px(TypeScale::XS))
            .text_color(colors.text_3)
            .child(Icon::new(icon).size(14.0).color(colors.text_3))
            .child(div().min_w_0().truncate().child(label));
        Some(placeholder.into_any_element())
    }

    fn inline<H: MessageBodyHost>(
        &mut self,
        spans: &[InlineSpan],
        cx: &mut Context<H>,
    ) -> Option<AnyElement> {
        let inline = InlineText::build(spans, self.colors, &cx.noon_fonts().mono, H::opens);
        if inline.text.trim().is_empty() {
            return None;
        }
        let styled = self
            .text(inline.text.into(), inline.highlights, inline.addresses)
            .with_font_family_overrides(inline.mono_ranges);
        if inline.link_ranges.is_empty() {
            return Some(self.text_box().child(styled).into_any_element());
        }

        let targets: Arc<[SharedString]> = inline
            .link_targets
            .into_iter()
            .map(SharedString::from)
            .collect();
        let ranges = inline.link_ranges;
        let layout = styled.layout().clone();
        let link_at = {
            let (targets, ranges) = (targets.clone(), ranges.clone());
            move |index: usize| {
                let link = ranges.iter().position(|range| range.contains(&index))?;
                targets.get(link).cloned()
            }
        };
        let tooltip_link_at = link_at.clone();
        let host = cx.weak_entity();
        let text = InteractiveText::new(self.element_id("text"), styled)
            .on_click(ranges, move |index, window, cx| {
                if let Some(target) = targets.get(index) {
                    host.update(cx, |host, cx| {
                        if !host.has_marked_text() {
                            host.open_link(target, window, cx);
                        }
                    })
                    .ok();
                }
            })
            .tooltip(move |index, _, cx| {
                let target = tooltip_link_at(index)?;
                if ThreadLink::parse(&target).is_some() {
                    return Some(noon::tooltip_view("Open conversation", None, cx));
                }
                let mut label: String = target.chars().take(LINK_TOOLTIP_MAX_CHARS).collect();
                if label.len() < target.len() {
                    label.push('…');
                }
                Some(noon::tooltip_view(label, None, cx))
            });
        Some(
            self.text_box()
                .on_mouse_down(
                    MouseButton::Right,
                    cx.listener(move |host, event: &MouseDownEvent, window, cx| {
                        let index = layout.index_for_position(event.position).ok();
                        if let Some(target) = index.and_then(&link_at) {
                            host.show_link_menu(&target, event.position, window, cx);
                            cx.stop_propagation();
                        }
                    }),
                )
                .child(text)
                .into_any_element(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn long_addresses_show_their_site_and_keep_meeting_codes() {
        let padding = "x".repeat(60);
        for (address, shown) in [
            (
                "https://calendar.google.com/calendar/event?eid=",
                "calendar.google.com/…",
            ),
            (
                "https://meet.google.com/abc-defg-hij?authuser=0&hs=",
                "meet.google.com/abc-defg-hij",
            ),
            ("https://www.zoom.us/j/98412026?pwd=", "zoom.us/j/98412026"),
        ] {
            let address = format!("{address}{padding}");
            assert_eq!(short_address(&address).as_deref(), Some(shown));
        }
        let short = "https://meet.google.com/abc-defg-hij";
        assert_eq!(short_address(short), None);
        let title = "Join the weekly review of everything that happened in the last seven days";
        assert_eq!(short_address(title), None, "a named link");
    }

    #[test]
    fn only_words_that_say_something_stand_in_for_a_small_image() {
        assert_eq!(telling_alt(Some(" Organizer ")), Some("Organizer"));
        for nothing in ["", "Icon", "cal_24.png", "https://x.test/a"] {
            assert_eq!(telling_alt(Some(nothing)), None, "{nothing:?}");
        }
        assert_eq!(telling_alt(None), None);
    }

    fn paragraph(text: String) -> EmailBlock {
        let style = InlineStyle::default();
        EmailBlock::Paragraph {
            spans: vec![InlineSpan::Text { text, style }],
        }
    }

    /// `depth` blocks inside each other, and a line of text in each.
    fn nested(depth: usize, wrap: fn(Vec<EmailBlock>) -> EmailBlock) -> Vec<EmailBlock> {
        (0..depth).rev().fold(Vec::new(), |inner, level| {
            let text = paragraph(format!("Level {level}"));
            vec![wrap([vec![text], inner].concat())]
        })
    }

    fn list(content: Vec<EmailBlock>) -> EmailBlock {
        EmailBlock::List {
            ordered: false,
            items: vec![content],
        }
    }

    fn collapsed(blocks: Vec<EmailBlock>) -> EmailBlock {
        EmailBlock::CollapsedQuote {
            attribution: None,
            blocks,
        }
    }

    struct Letter {
        id: MessageId,
        blocks: Vec<EmailBlock>,
        open_quotes: HashSet<QuoteKey>,
        drawn_texts: usize,
    }

    impl MessageBodyHost for Letter {
        fn toggle_quote(&mut self, _: QuoteKey, _: &mut Context<Self>) {}
        fn open_link(&mut self, _: &str, _: &mut Window, _: &mut Context<Self>) {}
    }

    impl gpui::Render for Letter {
        fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            let colors = cx.noon().colors;
            let image_for = |_: &ImageSource| BodyImage::Blocked;
            let mut renderer = BodyRenderer::new(self.id, colors, &self.open_quotes, &image_for);
            let content = renderer.blocks(&self.blocks, cx);
            self.drawn_texts = renderer.text_count;
            div().children(content)
        }
    }

    /// Draws a letter the way the reader does, and returns how many texts it shows.
    fn drawn_texts(blocks: Vec<EmailBlock>) -> usize {
        let mut cx = gpui::TestAppContext::single();
        cx.update(|cx| crate::register_ui(cx).expect("register UI"));
        let id = MessageId::new_v7();
        let quotes = count_quotes(&blocks);
        let letter = Letter {
            id,
            blocks,
            open_quotes: (0..quotes).map(|quote| (id, quote)).collect(),
            drawn_texts: 0,
        };
        let (letter, window) = cx.add_window_view(|_, _| letter);
        window.run_until_parked();
        let count = letter.read_with(window, |letter, _| letter.drawn_texts);
        cx.quit();
        count
    }

    #[test]
    fn deep_nesting_fits_a_small_stack_and_loses_no_text() {
        const STACK_BYTES: usize = 1024 * 1024;
        let blockquote = |blocks| EmailBlock::Blockquote { blocks };
        let letters = [
            nested(120, list),
            nested(250, blockquote),
            nested(250, collapsed),
        ];
        for blocks in letters {
            let depth = all_blocks(&blocks).count() / 2;
            let drawing = std::thread::Builder::new()
                .stack_size(STACK_BYTES)
                .spawn(move || {
                    let copied = crate::composer::blocks_to_plain_text(&blocks);
                    let page = crate::conversation_page::html_from_blocks(&blocks);
                    (copied, page, drawn_texts(blocks))
                });
            let (copied, page, drawn) = drawing.expect("a thread").join().expect("no overflow");
            assert_eq!(drawn, depth);
            let last = format!("Level {}", depth - 1);
            assert!(page.contains(&last), "{page}");
            assert!(copied.is_empty() || copied.contains(&last), "{copied}");
        }
    }

    #[test]
    fn a_quote_after_deep_ones_keeps_its_number() {
        let id = MessageId::new_v7();
        let blocks = [nested(40, collapsed), nested(1, collapsed)].concat();
        assert_eq!(outer_quote_keys(id, &blocks), [(id, 0), (id, 40)]);
    }
}
