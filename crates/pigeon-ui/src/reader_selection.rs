use std::cell::RefCell;
use std::collections::HashMap;
use std::ops::Range;
use std::rc::Rc;
use std::time::Duration;

use gpui::{
    AnyElement, App, Bounds, ClipboardItem, Context, DispatchPhase, Entity, Focusable,
    HighlightStyle, HitboxBehavior, Hsla, MouseButton, MouseDownEvent, MouseMoveEvent,
    MouseUpEvent, Pixels, Point, ScrollHandle, SharedString, StyledText, Task, TextLayout,
    WeakEntity, Window, canvas, point, prelude::*, px,
};
use noon::IconName;
use pigeon_core::model::MessageId;
use pigeon_core::text_buffer::{TextBuffer, grapheme_range_at};

use crate::actions::{InputCopy, InputSelectAll};
use crate::composer::blocks_to_plain_text;
use crate::webview::{WebViewSlot, WindowWebViewRegistry};
use crate::workspace::PigeonWorkspace;
use crate::workspace_menu::{MenuPlacement, MenuSpec};

const AUTOSCROLL_FRAME: Duration = Duration::from_millis(16);
const AUTOSCROLL_EDGE: Pixels = px(28.0);
const AUTOSCROLL_MAX_STEP: f32 = 14.0;

/// How a piece of text follows the one before it when both are copied.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Lead {
    pub(crate) separator: &'static str,
    /// The marker of a list item, which is drawn apart from its text.
    pub(crate) marker: String,
}

impl Lead {
    pub(crate) fn paragraph() -> Self {
        Self::separated_by("\n\n")
    }

    pub(crate) fn separated_by(separator: &'static str) -> Self {
        Self {
            separator,
            marker: String::new(),
        }
    }
}

pub(crate) type ShortenedAddress = (Range<usize>, SharedString);

/// A run of text that is laid out on its own: a paragraph, a table cell, or a code block.
struct TextPiece {
    text: SharedString,
    /// Where an address is drawn shortened, and the address itself, from left to right.
    addresses: Vec<ShortenedAddress>,
    layout: TextLayout,
    lead: Lead,
}

impl TextPiece {
    /// The text in `part`. An address that is covered as a whole is copied as a whole.
    fn copy(&self, part: Range<usize>) -> String {
        let mut copied = String::new();
        let mut at = part.start;
        for (shown, address) in &self.addresses {
            if shown.start >= at && shown.end <= part.end {
                copied.push_str(self.text.get(at..shown.start).unwrap_or_default());
                copied.push_str(address);
                at = shown.end;
            }
        }
        copied.push_str(self.text.get(at..part.end).unwrap_or_default());
        copied
    }
}

/// Text that is selected and copied as a whole, however many pieces it has.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum TextSource {
    Message(MessageId),
    /// What AI says about the open conversation.
    Summary,
    /// Every question and answer of AI Chat.
    Chat,
}

/// A part of the window that scrolls on its own. Text that is scrolled out of one can lie behind
/// another, so each area only knows its own text.
#[derive(Clone)]
pub(crate) struct SelectionArea {
    pub(crate) scroll: ScrollHandle,
    pub(crate) holds: fn(TextSource) -> bool,
}

/// A view with text that the pointer selects.
pub(crate) trait SelectsText: Sized + 'static {
    fn text(&self) -> &ReaderText;

    fn text_mut(&mut self) -> &mut ReaderText;

    /// Runs after a press that selects from here on.
    fn on_text_pressed(&mut self, _: &mut Window, _: &mut Context<Self>) {}

    fn show_text_menu(
        &mut self,
        _: &MouseDownEvent,
        _: &SelectionArea,
        _: &mut Window,
        _: &mut Context<Self>,
    ) {
    }
}

/// A place between two letters of a text, as a piece and a byte offset in it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct TextPoint {
    pub(crate) piece: usize,
    pub(crate) offset: usize,
}

/// The text on screen, in reading order. Every frame writes it anew.
#[derive(Clone, Default)]
pub(crate) struct ReaderTexts(Rc<RefCell<HashMap<TextSource, Vec<TextPiece>>>>);

impl std::fmt::Debug for ReaderTexts {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("ReaderTexts")
            .field(&self.0.borrow().len())
            .finish()
    }
}

impl ReaderTexts {
    pub(crate) fn clear(&self) {
        self.0.borrow_mut().clear();
    }

    /// Returns the index of the added piece.
    pub(crate) fn add(
        &self,
        source: TextSource,
        text: SharedString,
        addresses: Vec<ShortenedAddress>,
        layout: TextLayout,
        lead: Lead,
    ) -> usize {
        let mut sources = self.0.borrow_mut();
        let pieces = sources.entry(source).or_default();
        pieces.push(TextPiece {
            text,
            addresses,
            layout,
            lead,
        });
        pieces.len() - 1
    }

    fn whole(&self, source: TextSource) -> Option<Range<TextPoint>> {
        let sources = self.0.borrow();
        let pieces = sources.get(&source)?;
        let last = pieces.last()?;
        let start = TextPoint {
            piece: 0,
            offset: 0,
        };
        let end = TextPoint {
            piece: pieces.len() - 1,
            offset: last.text.len(),
        };
        Some(start..end)
    }

    /// The text of `area` that is under `position`, and the place in it.
    fn hit(
        &self,
        area: &SelectionArea,
        position: Point<Pixels>,
        granularity: Granularity,
    ) -> Option<(TextSource, TextPoint)> {
        let sources = self.0.borrow();
        sources.iter().find_map(|(source, pieces)| {
            if !(area.holds)(*source) {
                return None;
            }
            let index = pieces
                .iter()
                .position(|piece| piece.layout.bounds().contains(&position))?;
            let offset = offset_at(&pieces[index], position, granularity);
            Some((
                *source,
                TextPoint {
                    piece: index,
                    offset,
                },
            ))
        })
    }

    /// The place in a text that is closest to `position`, which can be outside of it.
    fn closest(
        &self,
        source: TextSource,
        position: Point<Pixels>,
        granularity: Granularity,
    ) -> Option<TextPoint> {
        let sources = self.0.borrow();
        let pieces = sources.get(&source)?;
        let (index, piece) = pieces.iter().enumerate().min_by(|(_, a), (_, b)| {
            let distance = |piece: &TextPiece| distance_to(piece.layout.bounds(), position);
            let (a, b) = (distance(a), distance(b));
            a.partial_cmp(&b).unwrap_or(std::cmp::Ordering::Equal)
        })?;
        let bounds = piece.layout.bounds();
        let offset = if position.y < bounds.top() {
            0
        } else if position.y > bounds.bottom() {
            piece.text.len()
        } else {
            offset_at(piece, position, granularity)
        };
        Some(TextPoint {
            piece: index,
            offset,
        })
    }

    /// The word or paragraph around a place.
    fn unit_at(
        &self,
        source: TextSource,
        at: TextPoint,
        granularity: Granularity,
    ) -> Range<TextPoint> {
        let sources = self.0.borrow();
        let text = sources
            .get(&source)
            .and_then(|pieces| pieces.get(at.piece))
            .map(|piece| piece.text.clone())
            .unwrap_or_default();
        let range = match granularity {
            Granularity::Letter => at.offset..at.offset,
            Granularity::Word => TextBuffer::from_text(text.to_string()).word_range_at(at.offset),
            Granularity::Paragraph => 0..text.len(),
        };
        let point = |offset| TextPoint {
            piece: at.piece,
            offset,
        };
        point(range.start)..point(range.end)
    }

    /// What `range` covers, with the breaks and list markers between its paragraphs.
    fn copy(&self, source: TextSource, range: &Range<TextPoint>) -> String {
        let sources = self.0.borrow();
        let Some(pieces) = sources.get(&source) else {
            return String::new();
        };
        let mut copied = String::new();
        for (index, piece) in pieces.iter().enumerate() {
            let Some(part) = part_of(range, index, piece.text.len()) else {
                continue;
            };
            if index > range.start.piece {
                copied.push_str(piece.lead.separator);
                copied.push_str(&piece.lead.marker);
            }
            copied.push_str(&piece.copy(part));
        }
        copied
    }
}

fn distance_to(bounds: Bounds<Pixels>, position: Point<Pixels>) -> (Pixels, Pixels) {
    let outside =
        |value: Pixels, low: Pixels, high: Pixels| (low - value).max(value - high).max(px(0.0));
    (
        outside(position.y, bounds.top(), bounds.bottom()),
        outside(position.x, bounds.left(), bounds.right()),
    )
}

/// The gap between two letters that is closest to `position`. A word or a paragraph is found by the
/// letter under the pointer instead.
fn offset_at(piece: &TextPiece, position: Point<Pixels>, granularity: Granularity) -> usize {
    let text = piece.text.as_ref();
    let under = match piece.layout.index_for_position(position) {
        Ok(index) | Err(index) => index.min(text.len()),
    };
    let letter = grapheme_range_at(text, 0..text.len(), under);
    if granularity != Granularity::Letter {
        return letter.start;
    }
    let (Some(start), Some(end)) = (
        piece.layout.position_for_index(letter.start),
        piece.layout.position_for_index(letter.end),
    ) else {
        return letter.start;
    };
    let is_past_middle = start.y == end.y && position.x > start.x + (end.x - start.x) / 2.0;
    if is_past_middle {
        letter.end
    } else {
        letter.start
    }
}

/// Lays out `text` as the next piece of `source`, with the part of it that is selected. Returns
/// the index of the piece too.
pub(crate) fn selectable_text(
    texts: &ReaderTexts,
    source: TextSource,
    selected: Option<&Range<TextPoint>>,
    text: SharedString,
    lead: Lead,
    color: Hsla,
) -> (usize, StyledText) {
    let styled = StyledText::new(text.clone());
    let length = text.len();
    let index = texts.add(source, text, Vec::new(), styled.layout().clone(), lead);
    let part = selected.and_then(|selected| part_of(selected, index, length));
    let highlights = highlight_selection(Vec::new(), part.unwrap_or_default(), color);
    (index, styled.with_highlights(highlights))
}

/// The bytes of piece `index`, which is `len` long, that `range` covers.
pub(crate) fn part_of(range: &Range<TextPoint>, index: usize, len: usize) -> Option<Range<usize>> {
    if index < range.start.piece || index > range.end.piece {
        return None;
    }
    let start = if index == range.start.piece {
        range.start.offset
    } else {
        0
    };
    let end = if index == range.end.piece {
        range.end.offset
    } else {
        len
    };
    Some(start.min(len)..end.min(len))
}

/// Draws `selected` behind text that may already have highlights of its own. They are in order and
/// do not overlap.
pub(crate) fn highlight_selection(
    highlights: Vec<(Range<usize>, HighlightStyle)>,
    selected: Range<usize>,
    color: Hsla,
) -> Vec<(Range<usize>, HighlightStyle)> {
    if selected.is_empty() {
        return highlights;
    }
    let on_selection = |style: HighlightStyle| HighlightStyle {
        background_color: Some(color),
        ..style
    };
    let mut merged = Vec::with_capacity(highlights.len() + 2);
    let mut covered = selected.start;
    for (range, style) in highlights {
        let inside = range.start.max(selected.start)..range.end.min(selected.end);
        if inside.is_empty() {
            if range.start >= selected.end && covered < selected.end {
                merged.push((
                    covered..selected.end,
                    on_selection(HighlightStyle::default()),
                ));
                covered = selected.end;
            }
            merged.push((range, style));
            continue;
        }
        if range.start < inside.start {
            merged.push((range.start..inside.start, style));
        }
        if covered < inside.start {
            merged.push((
                covered..inside.start,
                on_selection(HighlightStyle::default()),
            ));
        }
        covered = inside.end;
        merged.push((inside.clone(), on_selection(style)));
        if inside.end < range.end {
            merged.push((inside.end..range.end, style));
        }
    }
    if covered < selected.end {
        merged.push((
            covered..selected.end,
            on_selection(HighlightStyle::default()),
        ));
    }
    merged
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Granularity {
    Letter,
    Word,
    Paragraph,
}

impl Granularity {
    fn of_click(click_count: usize) -> Self {
        match click_count {
            0 | 1 => Self::Letter,
            2 => Self::Word,
            _ => Self::Paragraph,
        }
    }
}

/// Runs from where the press was to where the pointer is, in whole words or paragraphs after a
/// double or triple click.
#[derive(Debug, Clone)]
struct TextSelection {
    source: TextSource,
    granularity: Granularity,
    anchor: Range<TextPoint>,
    head: Range<TextPoint>,
}

impl TextSelection {
    fn range(&self) -> Range<TextPoint> {
        self.anchor.start.min(self.head.start)..self.anchor.end.max(self.head.end)
    }
}

/// The text of a view, and what of it is selected.
#[derive(Debug, Default)]
pub(crate) struct ReaderText {
    pub(crate) texts: ReaderTexts,
    pub(crate) scroll: ScrollHandle,
    /// What scrolls while a drag rests near its edge.
    dragged_in: ScrollHandle,
    selection: Option<TextSelection>,
    /// The text that was clicked last. Select All stays in it.
    focused: Option<TextSource>,
    is_dragging: bool,
    pointer: Point<Pixels>,
    autoscroll: Option<Task<()>>,
}

impl ReaderText {
    pub(crate) fn selected_in(&self, source: TextSource) -> Option<Range<TextPoint>> {
        let selection = self.selection.as_ref()?;
        let range = selection.range();
        (selection.source == source && !range.is_empty()).then_some(range)
    }

    pub(crate) fn selected_text(&self) -> Option<String> {
        let selection = self.selection.as_ref()?;
        let range = self.selected_in(selection.source)?;
        Some(self.texts.copy(selection.source, &range))
    }

    /// Whether the press that is now being released marked text.
    pub(crate) fn has_marked_text(&self) -> bool {
        self.is_dragging && self.selected_text().is_some()
    }

    /// Returns whether text was selected.
    pub(crate) fn clear(&mut self) -> bool {
        let had_text = self.selected_text().is_some();
        self.selection = None;
        self.focused = None;
        self.is_dragging = false;
        self.autoscroll = None;
        had_text
    }

    /// Drops the selection when it is in a text that goes away.
    pub(crate) fn clear_source(&mut self, source: TextSource) {
        if self.focused == Some(source) {
            self.clear();
        }
    }

    /// The text that was clicked last, while it is on screen.
    pub(crate) fn focused(&self) -> Option<TextSource> {
        self.focused
            .filter(|source| self.texts.whole(*source).is_some())
    }

    pub(crate) fn start_over(&mut self) {
        self.clear();
        self.texts.clear();
        self.scroll = ScrollHandle::new();
    }

    /// Returns whether there was text to press on.
    fn press(&mut self, event: &MouseDownEvent, area: &SelectionArea) -> bool {
        let granularity = Granularity::of_click(event.click_count);
        let Some((source, at)) = self.texts.hit(area, event.position, granularity) else {
            self.clear();
            return false;
        };
        self.focused = Some(source);
        self.is_dragging = true;
        self.dragged_in = area.scroll.clone();
        self.pointer = event.position;
        let same_message = self
            .selection
            .as_mut()
            .filter(|selection| event.modifiers.shift && selection.source == source);
        if let Some(selection) = same_message {
            let granularity = selection.granularity;
            selection.head = self.texts.unit_at(source, at, granularity);
            return true;
        }
        let unit = self.texts.unit_at(source, at, granularity);
        self.selection = Some(TextSelection {
            source,
            granularity,
            anchor: unit.clone(),
            head: unit,
        });
        true
    }

    fn drag_to(&mut self, position: Point<Pixels>) {
        self.pointer = position;
        let Some(selection) = &mut self.selection else {
            return;
        };
        if let Some(at) = self
            .texts
            .closest(selection.source, position, selection.granularity)
        {
            selection.head = self
                .texts
                .unit_at(selection.source, at, selection.granularity);
        }
    }

    pub(crate) fn select_all(&mut self, source: TextSource) {
        if let Some(all) = self.texts.whole(source) {
            self.focused = Some(source);
            self.selection = Some(TextSelection {
                source,
                granularity: Granularity::Letter,
                anchor: all.start..all.start,
                head: all.end..all.end,
            });
        }
    }

    fn autoscroll_step(&self) -> Pixels {
        if !self.is_dragging {
            return px(0.0);
        }
        let viewport = self.dragged_in.bounds();
        let above = (viewport.top() + AUTOSCROLL_EDGE - self.pointer.y).max(px(0.0));
        let below = (self.pointer.y - (viewport.bottom() - AUTOSCROLL_EDGE)).max(px(0.0));
        let speed = |depth: Pixels| (depth / AUTOSCROLL_EDGE).min(1.0) * AUTOSCROLL_MAX_STEP;
        px(speed(above) - speed(below))
    }
}

/// Listens for presses on the text of `area`. It lies below the text, so links and buttons get
/// their clicks first.
pub(crate) fn render_selection_layer<V: SelectsText>(
    area: SelectionArea,
    cx: &mut Context<V>,
) -> AnyElement {
    let host = cx.weak_entity();
    canvas(
        |bounds, window, _| window.insert_hitbox(bounds, HitboxBehavior::Normal),
        move |_, hitbox, window, _| {
            let pressed = host.clone();
            window.on_mouse_event(move |event: &MouseDownEvent, phase, window, cx| {
                if phase == DispatchPhase::Bubble && hitbox.is_hovered(window) {
                    pressed
                        .update(cx, |this, cx| press_text(this, event, &area, window, cx))
                        .ok();
                }
            });
            let is_dragging = |host: &WeakEntity<V>, cx: &App| {
                host.upgrade()
                    .is_some_and(|host| host.read(cx).text().is_dragging)
            };
            let dragged = host.clone();
            window.on_mouse_event(move |event: &MouseMoveEvent, phase, window, cx| {
                if phase == DispatchPhase::Bubble && is_dragging(&dragged, cx) {
                    dragged
                        .update(cx, |this, cx| drag_text(this, event, window, cx))
                        .ok();
                }
            });
            window.on_mouse_event(move |event: &MouseUpEvent, phase, _, cx| {
                let ends_drag = event.button == MouseButton::Left && is_dragging(&host, cx);
                if phase == DispatchPhase::Bubble && ends_drag {
                    host.update(cx, |this, cx| {
                        let text = this.text_mut();
                        text.is_dragging = false;
                        text.autoscroll = None;
                        cx.notify();
                    })
                    .ok();
                }
            });
        },
    )
    .absolute()
    .inset_0()
    .into_any_element()
}

fn press_text<V: SelectsText>(
    view: &mut V,
    event: &MouseDownEvent,
    area: &SelectionArea,
    window: &mut Window,
    cx: &mut Context<V>,
) {
    match event.button {
        MouseButton::Left => {
            if view.text_mut().press(event, area) {
                view.on_text_pressed(window, cx);
            }
        }
        MouseButton::Right => view.show_text_menu(event, area, window, cx),
        _ => return,
    }
    cx.notify();
}

fn drag_text<V: SelectsText>(
    view: &mut V,
    event: &MouseMoveEvent,
    window: &mut Window,
    cx: &mut Context<V>,
) {
    let text = view.text_mut();
    if event.pressed_button != Some(MouseButton::Left) {
        text.is_dragging = false;
        return;
    }
    text.drag_to(event.position);
    autoscroll(view, window, cx);
    cx.notify();
}

/// Scrolls the text while a drag rests near the top or bottom of its area.
fn autoscroll<V: SelectsText>(view: &mut V, window: &mut Window, cx: &mut Context<V>) {
    let text = view.text_mut();
    if text.autoscroll.is_some() || text.autoscroll_step() == px(0.0) {
        return;
    }
    let scrolling = cx.spawn_in(window, async move |this, cx| {
        loop {
            cx.background_executor().timer(AUTOSCROLL_FRAME).await;
            let scrolled = this.update_in(cx, |this, _, cx| {
                let text = this.text_mut();
                let step = text.autoscroll_step();
                if step == px(0.0) {
                    text.autoscroll = None;
                    return false;
                }
                let scroll = text.dragged_in.clone();
                let lowest = -scroll.max_offset().y;
                let next = (scroll.offset().y + step).clamp(lowest, px(0.0));
                scroll.set_offset(point(px(0.0), next));
                text.drag_to(text.pointer);
                cx.notify();
                true
            });
            if !matches!(scrolled, Ok(true)) {
                break;
            }
        }
    });
    view.text_mut().autoscroll = Some(scrolling);
}

impl SelectsText for PigeonWorkspace {
    fn text(&self) -> &ReaderText {
        &self.reader.text
    }

    fn text_mut(&mut self) -> &mut ReaderText {
        &mut self.reader.text
    }

    /// Like any Mac app, a right-click outside the selection first selects the word under it.
    fn show_text_menu(
        &mut self,
        event: &MouseDownEvent,
        area: &SelectionArea,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let text = &mut self.reader.text;
        let Some((source, at)) = text.texts.hit(area, event.position, Granularity::Word) else {
            return;
        };
        let is_on_selection = text
            .selected_in(source)
            .is_some_and(|range| range.start <= at && at <= range.end);
        if !is_on_selection {
            let word = text.texts.unit_at(source, at, Granularity::Word);
            text.focused = Some(source);
            text.selection = Some(TextSelection {
                source,
                granularity: Granularity::Letter,
                anchor: word.start..word.start,
                head: word.end..word.end,
            });
        }
        let (whole, label, copied) = match source {
            TextSource::Message(message_id) => {
                let message = self.message(message_id);
                let text = message.map(|message| blocks_to_plain_text(&message.ast.blocks));
                (text, "Copy Message Text", "Copied message text")
            }
            TextSource::Summary | TextSource::Chat => {
                let texts = &self.reader.text.texts;
                let text = texts.whole(source).map(|all| texts.copy(source, &all));
                (text, "Copy Summary", "Copied summary")
            }
        };
        let whole = whole.unwrap_or_default();
        let entries = vec![
            MenuSpec::item("Copy", IconName::Copy, |this, window, cx| {
                this.copy_selected_text(window, cx)
            })
            .shortcut(InputCopy),
            MenuSpec::item("Select All", IconName::FileText, move |this, _, cx| {
                this.reader.text.select_all(source);
                cx.notify();
            })
            .shortcut(InputSelectAll),
            MenuSpec::Separator,
            MenuSpec::item(label, IconName::Copy, move |this, _, cx| {
                this.copy_text(whole.clone(), copied, cx)
            }),
        ];
        self.open_menu(MenuPlacement::At(event.position), None, entries, window, cx);
    }
}

impl PigeonWorkspace {
    pub fn selected_text(&self) -> Option<String> {
        self.reader.text.selected_text()
    }

    /// The web view that shows the open mail in its own design. It keeps a selection of its own.
    fn open_page(&self, window: &Window, cx: &App) -> Option<Entity<WebViewSlot>> {
        let window = Window::window_handle(window);
        WindowWebViewRegistry::slot_for_window(window, cx).filter(|slot| !slot.read(cx).is_blank())
    }

    pub(crate) fn copy_selected_text(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let page = self.open_page(window, cx);
        let has_page_keyboard =
            |page: &Entity<WebViewSlot>| page.focus_handle(cx).is_focused(window);
        let selected = self.reader.text.selected_text();
        match (page, selected) {
            (Some(page), selected) if selected.is_none() || has_page_keyboard(&page) => {
                page.update(cx, |page, cx| page.copy_selection(cx));
            }
            (_, Some(text)) => cx.write_to_clipboard(ClipboardItem::new_string(text)),
            (_, None) => {}
        }
    }

    /// Selects the text of the mail that was clicked last, or else every conversation. A window
    /// with one conversation has only its text to select.
    pub(crate) fn select_all(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let is_viewer = self.viewed_thread.is_some();
        let focused = self.reader.text.focused();
        if let Some(page) = self.open_page(window, cx)
            && (is_viewer && focused.is_none() || page.focus_handle(cx).is_focused(window))
        {
            page.read(cx).select_all();
            return;
        }
        let only_message = self.mail.detail.as_ref().filter(|_| is_viewer);
        let only_message = only_message
            .and_then(|detail| self.page_message(detail, cx))
            .map(|message| TextSource::Message(message.message.id));
        match focused.or(only_message) {
            Some(source) => {
                self.reader.text.select_all(source);
                cx.notify();
            }
            None => self.select_all_threads(window, cx),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_selection_is_drawn_behind_highlights_without_losing_them() {
        let selection = gpui::red();
        let link = HighlightStyle {
            color: Some(gpui::blue()),
            ..HighlightStyle::default()
        };
        let code = HighlightStyle {
            background_color: Some(gpui::green()),
            ..HighlightStyle::default()
        };
        let merged = highlight_selection(vec![(4..8, link), (12..16, code)], 2..14, selection);

        let ranges: Vec<_> = merged.iter().map(|(range, _)| range.clone()).collect();
        assert_eq!(ranges, [2..4, 4..8, 8..12, 12..14, 14..16]);
        let backgrounds: Vec<_> = merged.iter().map(|(_, it)| it.background_color).collect();
        assert_eq!(
            backgrounds,
            [
                Some(selection),
                Some(selection),
                Some(selection),
                Some(selection),
                Some(gpui::green())
            ]
        );
        assert_eq!(merged[1].1.color, Some(gpui::blue()));

        let after = highlight_selection(vec![(8..10, link)], 2..6, selection);
        let ranges: Vec<_> = after.into_iter().map(|(range, _)| range).collect();
        assert_eq!(ranges, [2..6, 8..10]);
    }
}
