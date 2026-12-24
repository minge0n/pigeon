use std::collections::HashSet;
use std::ops::Range;
use std::sync::Arc;

use gpui::{
    AnyElement, ClickEvent, ClipboardItem, Context, FontStyle, HighlightStyle, Image,
    InteractiveText, MouseButton, MouseDownEvent, ObjectFit, Pixels, Point, SharedString,
    StrikethroughStyle, StyledText, UnderlineStyle, Window, div, img, prelude::*, px, relative,
};
use noon::{
    Button, ButtonSize, CodeBlock, FontTokens, FontWeight, Icon, IconName, MotionDuration,
    MotionExt, NoonColors, Radius, SETTLE_RISE_PX, Separator, TypeScale,
};
use pim_core::email_ast::{EmailBlock, ImageSource, InlineSpan, InlineStyle};
use pim_core::model::MessageId;

use crate::reader_selection::{Lead, ReaderTexts, TextPoint, highlight_selection, part_of};

pub type QuoteKey = (MessageId, usize);

const LINK_TOOLTIP_MAX_CHARS: usize = 90;

/// The view a message body is drawn in. It owns what clicks inside the body do.
pub(crate) trait MessageBodyHost: Sized + 'static {
    fn toggle_quote(&mut self, key: QuoteKey, cx: &mut Context<Self>);

    fn open_link(&mut self, href: &str, window: &mut Window, cx: &mut Context<Self>);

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
    Ready(Arc<Image>),
    Unavailable,
}

fn is_openable_link(href: &str) -> bool {
    let lower = href.trim_start().to_ascii_lowercase();
    lower.starts_with("https://") || lower.starts_with("http://") || lower.starts_with("mailto:")
}

/// The keys of the quotes a reader sees first, not the ones nested inside them. The numbering
/// matches the order [`BodyRenderer`] walks the blocks in.
pub(crate) fn outer_quote_keys(message_id: MessageId, blocks: &[EmailBlock]) -> Vec<QuoteKey> {
    fn collect(blocks: &[EmailBlock], next: &mut usize, found: &mut Vec<usize>) {
        for block in blocks {
            match block {
                EmailBlock::CollapsedQuote { blocks, .. } => {
                    found.push(*next);
                    *next += 1 + count_quotes(blocks);
                }
                EmailBlock::Blockquote { blocks } | EmailBlock::Signature { blocks } => {
                    collect(blocks, next, found)
                }
                EmailBlock::List { items, .. } => {
                    for item in items {
                        collect(item, next, found);
                    }
                }
                _ => {}
            }
        }
    }
    let mut found = Vec::new();
    collect(blocks, &mut 0, &mut found);
    found.into_iter().map(|index| (message_id, index)).collect()
}

fn count_quotes(blocks: &[EmailBlock]) -> usize {
    blocks
        .iter()
        .map(|block| match block {
            EmailBlock::CollapsedQuote { blocks, .. } => 1 + count_quotes(blocks),
            EmailBlock::Blockquote { blocks } | EmailBlock::Signature { blocks } => {
                count_quotes(blocks)
            }
            EmailBlock::List { items, .. } => items.iter().map(|item| count_quotes(item)).sum(),
            _ => 0,
        })
        .sum()
}

struct InlineText {
    text: String,
    highlights: Vec<(Range<usize>, HighlightStyle)>,
    mono_ranges: Vec<(Range<usize>, SharedString)>,
    link_ranges: Vec<Range<usize>>,
    link_targets: Vec<String>,
}

impl InlineText {
    fn build(spans: &[InlineSpan], colors: NoonColors) -> Self {
        let mut inline = Self {
            text: String::new(),
            highlights: Vec::new(),
            mono_ranges: Vec::new(),
            link_ranges: Vec::new(),
            link_targets: Vec::new(),
        };
        for span in spans {
            let start = inline.text.len();
            match span {
                InlineSpan::Text { text, style } => {
                    inline.text.push_str(text);
                    if *style != InlineStyle::default() {
                        inline
                            .highlights
                            .push((start..inline.text.len(), emphasis(*style, colors)));
                    }
                }
                InlineSpan::Link { text, href, style } => {
                    inline.text.push_str(text);
                    let range = start..inline.text.len();
                    let mut highlight = emphasis(*style, colors);
                    highlight.color = Some(colors.info.text);
                    highlight.underline = Some(UnderlineStyle {
                        thickness: px(1.0),
                        color: Some(colors.info.text.opacity(0.4)),
                        wavy: false,
                    });
                    inline.highlights.push((range.clone(), highlight));
                    if is_openable_link(href) {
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
                    inline
                        .mono_ranges
                        .push((range, FontTokens::MONO_FAMILY.into()));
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
        }
    }

    pub(crate) fn selectable(
        mut self,
        texts: ReaderTexts,
        selected: Option<Range<TextPoint>>,
    ) -> Self {
        self.selectable = Some(SelectableBody { texts, selected });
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
    ) -> StyledText {
        self.text_count += 1;
        let lead = self.next_lead.take().unwrap_or_else(Lead::paragraph);
        let styled = StyledText::new(text.clone());
        let Some(body) = &self.selectable else {
            return styled.with_highlights(highlights);
        };
        let length = text.len();
        let index = body
            .texts
            .add(self.message_id, text, styled.layout().clone(), lead);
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
        for block in blocks {
            if let Some(element) = self.block(block, cx) {
                elements.push(element);
            }
        }
        elements
    }

    fn stack<H: MessageBodyHost>(
        &mut self,
        blocks: &[EmailBlock],
        cx: &mut Context<H>,
    ) -> gpui::Div {
        div()
            .flex()
            .flex_col()
            .gap(px(10.0))
            .min_w_0()
            .children(self.blocks(blocks, cx))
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
                let text = self.text(code.clone().into(), Vec::new());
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
            } => self.image((self.image_for)(source), alt.as_deref(), *width, *height),
            EmailBlock::SimpleTable { headers, rows } => {
                let mut cells = |row: &[String], is_first_row: bool| -> Vec<AnyElement> {
                    row.iter()
                        .enumerate()
                        .map(|(column, text)| {
                            self.next_lead =
                                Some(Lead::separated_by(match (column, is_first_row) {
                                    (0, true) => "\n\n",
                                    (0, false) => "\n",
                                    _ => "\t",
                                }));
                            let text = self.text(text.clone().into(), Vec::new());
                            self.text_box()
                                .flex_1()
                                .px(px(10.0))
                                .py(px(6.0))
                                .child(text)
                                .into_any_element()
                        })
                        .collect()
                };
                let mut table = div()
                    .flex()
                    .flex_col()
                    .min_w_0()
                    .rounded(px(Radius::SM))
                    .border_1()
                    .border_color(colors.border)
                    .overflow_hidden()
                    .text_size(px(TypeScale::SM))
                    .line_height(relative(1.45));
                if !headers.is_empty() {
                    table = table.child(
                        div()
                            .flex()
                            .bg(colors.tint)
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(colors.text_2)
                            .children(cells(headers, true)),
                    );
                }
                for (index, row) in rows.iter().enumerate() {
                    table = table.child(
                        div()
                            .flex()
                            .when(index > 0 || !headers.is_empty(), |el| {
                                el.border_t_1().border_color(colors.border)
                            })
                            .children(cells(row, index == 0 && headers.is_empty())),
                    );
                }
                table.into_any_element()
            }
            EmailBlock::ActionButton { label, href } => {
                let href = href.clone();
                let menu_href = href.clone();
                let openable = is_openable_link(&href);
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
                        Button::outline(self.element_id("action"), label.clone())
                            .size(ButtonSize::Sm)
                            .trailing_icon(IconName::ArrowUpRight)
                            .disabled(!openable)
                            .on_click(cx.listener(move |host, _: &ClickEvent, window, cx| {
                                host.open_link(&href, window, cx)
                            })),
                    )
                    .into_any_element()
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
    ) -> AnyElement {
        let colors = self.colors;
        let (icon, label) = match image {
            BodyImage::Ready(image) => {
                return img(image)
                    .max_w_full()
                    .object_fit(ObjectFit::ScaleDown)
                    .rounded(px(Radius::XS))
                    .when_some(width, |el, width| el.w(px(width as f32)))
                    .when_some(height.filter(|_| width.is_none()), |el, height| {
                        el.h(px(height as f32))
                    })
                    .into_any_element();
            }
            BodyImage::Placeholder => (IconName::Image, "Image"),
            BodyImage::Blocked => (IconName::EyeOff, "Remote image blocked"),
            BodyImage::Loading => (IconName::Image, "Loading image"),
            BodyImage::Unavailable => (IconName::Image, "Image unavailable"),
        };
        let label = match alt.map(str::trim) {
            Some(alt) if !alt.is_empty() => format!("{label} · {alt}"),
            _ => label.to_string(),
        };
        div()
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
            .child(div().min_w_0().truncate().child(label))
            .into_any_element()
    }

    fn inline<H: MessageBodyHost>(
        &mut self,
        spans: &[InlineSpan],
        cx: &mut Context<H>,
    ) -> Option<AnyElement> {
        let inline = InlineText::build(spans, self.colors);
        if inline.text.trim().is_empty() {
            return None;
        }
        let styled = self
            .text(inline.text.into(), inline.highlights)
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
