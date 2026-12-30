use std::ops::Range;

use gpui::{
    App, AvailableSpace, Bounds, ClipboardEntry, ClipboardItem, Context, CursorStyle, Element,
    ElementId, ElementInputHandler, Entity, EntityInputHandler, EventEmitter, FocusHandle,
    Focusable, GlobalElementId, InspectorElementId, IntoElement, KeyContext, LayoutId, MouseButton,
    MouseDownEvent, PaintQuad, Pixels, Point, Render, ScrollHandle, SharedString, Size, Style,
    TextAlign, TextRun, UTF16Selection, Window, WrappedLine, div, fill, point, prelude::*, px,
    relative, size,
};
use noon::{NoonAppExt, TypeScale};
use pigeon_core::text_buffer::{
    TextEdit, TextMotion, utf8_to_utf16_offset, utf16_len, utf16_range_to_utf8,
};
use unicode_normalization::UnicodeNormalization;

use crate::actions::{
    CTX_IME_COMPOSING, CTX_MULTILINE_INPUT, CTX_SUBMITS_ON_RETURN, CTX_TEXT_INPUT, InputBackTab,
    InputCancel, InputLineDown, InputLineUp, InputNewline, InputPageDown, InputPageUp,
    InputParagraphDown, InputParagraphUp, InputSelectLineDown, InputSelectLineUp,
    InputSelectParagraphDown, InputSelectParagraphUp, InputSubmit, InputTab,
};
use crate::text_editing::{
    FieldCore, TextField, bind_input, caret_at_x, character_at_x, discard_macos_marked_text,
    render_field_menu, runs_with_preedit, track_selection_drag, with_field_actions,
};

const LINE_HEIGHT_PX: f32 = 22.0;
const CARET_INSET_PX: f32 = 3.0;
const CARET_WIDTH_PX: f32 = 1.5;
const NEWLINE_SELECTION_WIDTH_PX: f32 = 6.0;

/// Decides what Enter does at a caret offset. `None` inserts a plain line break.
pub type NewlineRule = fn(&str, usize) -> Option<TextEdit>;

#[derive(Debug, Clone)]
pub enum MultilineInputEvent {
    Changed,
    /// The caret or the selection moved, and the text stayed the same.
    SelectionChanged,
    Cancelled,
    TabPressed,
    BackTabPressed,
    /// A paste of files from Finder, or of an image that has no text form.
    PastedFiles(ClipboardItem),
    /// Return, in a field where it sends the text.
    Submitted,
}

pub struct MultilineTextInput {
    core: FieldCore,
    placeholder: SharedString,
    /// The height it asks for, whatever the text.
    preferred_height: Pixels,
    /// The height it still accepts from a parent that runs out of room.
    min_height: Pixels,
    max_height: Pixels,
    /// Takes the room its parent has left, so a click below the text still lands in the field.
    fills: bool,
    newline_rule: Option<NewlineRule>,
    submits_on_return: bool,
    scroll_handle: ScrollHandle,
    viewport_height: Pixels,
    layout: Option<MultilineLayout>,
    preferred_x: Option<Pixels>,
    affinity: CaretAffinity,
    reveal_caret: bool,
}

/// Which row owns the caret at a soft wrap, where one offset is both the end of a row and the
/// start of the next.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum CaretAffinity {
    #[default]
    NextRow,
    PreviousRow,
}

struct MultilineLayout {
    text: SharedString,
    bounds: Bounds<Pixels>,
    line_height: Pixels,
    lines: Vec<PositionedLine>,
}

struct PositionedLine {
    start: usize,
    top: Pixels,
    line: WrappedLine,
}

/// One visual row. Byte offsets are absolute, and `start_x` is where the row begins in the
/// unwrapped line.
struct Row<'a> {
    line: &'a PositionedLine,
    range: Range<usize>,
    start_x: Pixels,
    top: Pixels,
    is_wrapped: bool,
}

impl PositionedLine {
    fn end(&self) -> usize {
        self.start + self.line.len()
    }

    fn height(&self, line_height: Pixels) -> Pixels {
        self.line.size(line_height).height
    }

    fn rows(&self, line_height: Pixels) -> Vec<Row<'_>> {
        let runs = self.line.runs();
        let mut starts = vec![(0, px(0.0))];
        starts.extend(self.line.wrap_boundaries().iter().map(|boundary| {
            let glyph = &runs[boundary.run_ix].glyphs[boundary.glyph_ix];
            (glyph.index, glyph.position.x)
        }));
        starts
            .iter()
            .enumerate()
            .map(|(index, (start, start_x))| {
                let next_start = starts.get(index + 1).map(|(next, _)| *next);
                Row {
                    line: self,
                    range: self.start + start
                        ..self.start + next_start.unwrap_or_else(|| self.line.len()),
                    start_x: *start_x,
                    top: self.top + line_height * index as f32,
                    is_wrapped: next_start.is_some(),
                }
            })
            .collect()
    }
}

impl Row<'_> {
    fn x_for(&self, offset: usize) -> Pixels {
        self.line
            .line
            .unwrapped_layout
            .x_for_index(offset - self.line.start)
            - self.start_x
    }

    fn local_range(&self) -> Range<usize> {
        self.range.start - self.line.start..self.range.end - self.line.start
    }
}

impl MultilineLayout {
    fn rows(&self) -> impl DoubleEndedIterator<Item = Row<'_>> {
        self.lines
            .iter()
            .flat_map(|line| line.rows(self.line_height))
    }

    fn row_for_offset(&self, offset: usize, affinity: CaretAffinity) -> Option<Row<'_>> {
        let line = self.lines.iter().rev().find(|line| line.start <= offset)?;
        line.rows(self.line_height)
            .into_iter()
            .rev()
            .find(|row| match affinity {
                CaretAffinity::NextRow => row.range.start <= offset,
                CaretAffinity::PreviousRow => {
                    row.range.start < offset || row.range.start == line.start
                }
            })
    }

    fn caret_point(&self, offset: usize, affinity: CaretAffinity) -> Option<Point<Pixels>> {
        let row = self.row_for_offset(offset, affinity)?;
        Some(point(row.x_for(offset.min(row.line.end())), row.top))
    }

    fn row_at_y(&self, y: Pixels) -> Option<Row<'_>> {
        self.rows()
            .rev()
            .find(|row| row.top <= y)
            .or_else(|| self.rows().next())
    }

    fn height(&self) -> Pixels {
        self.lines
            .last()
            .map(|line| line.top + line.height(self.line_height))
            .unwrap_or_default()
    }

    fn caret_at(&self, position: Point<Pixels>) -> (usize, CaretAffinity) {
        if position.y < px(0.0) {
            return (0, CaretAffinity::NextRow);
        }
        if position.y >= self.height() {
            return (self.text.len(), CaretAffinity::NextRow);
        }
        let Some(row) = self.row_at_y(position.y) else {
            return (0, CaretAffinity::NextRow);
        };
        let layout = &row.line.line.unwrapped_layout;
        let x = position.x.max(px(0.0)) + row.start_x;
        let offset = row.line.start + caret_at_x(layout, &row.line.line.text, row.local_range(), x);
        let is_row_end = row.is_wrapped && offset == row.range.end;
        let affinity = if is_row_end {
            CaretAffinity::PreviousRow
        } else {
            CaretAffinity::NextRow
        };
        (offset, affinity)
    }

    fn character_at(&self, position: Point<Pixels>) -> usize {
        let Some(row) = self.row_at_y(position.y) else {
            return 0;
        };
        let layout = &row.line.line.unwrapped_layout;
        let x = position.x.max(px(0.0)) + row.start_x;
        if x >= layout.width {
            return row.range.end;
        }
        row.line.start + character_at_x(layout, &row.line.line.text, row.local_range(), x).start
    }

    fn selection_quads(&self, range: Range<usize>, color: gpui::Hsla) -> Vec<PaintQuad> {
        let origin = self.bounds.origin;
        self.rows()
            .filter(|row| range.start <= row.range.end && range.end >= row.range.start)
            .filter_map(|row| {
                let left = row.x_for(range.start.max(row.range.start));
                let continues = range.end > row.range.end;
                let right = if continues && row.is_wrapped {
                    self.bounds.size.width
                } else if continues {
                    row.x_for(row.range.end) + px(NEWLINE_SELECTION_WIDTH_PX)
                } else {
                    row.x_for(range.end.min(row.range.end))
                };
                (right > left).then(|| {
                    fill(
                        Bounds::from_corners(
                            point(origin.x + left, origin.y + row.top),
                            point(origin.x + right, origin.y + row.top + self.line_height),
                        ),
                        color,
                    )
                })
            })
            .collect()
    }
}

impl EventEmitter<MultilineInputEvent> for MultilineTextInput {}

impl MultilineTextInput {
    pub fn new(
        placeholder: impl Into<SharedString>,
        min_height: Pixels,
        max_height: Pixels,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        Self {
            core: FieldCore::new(window, cx),
            placeholder: placeholder.into(),
            preferred_height: min_height,
            min_height,
            max_height,
            fills: false,
            newline_rule: None,
            submits_on_return: false,
            scroll_handle: ScrollHandle::new(),
            viewport_height: px(0.0),
            layout: None,
            preferred_x: None,
            affinity: CaretAffinity::default(),
            reveal_caret: false,
        }
    }

    /// Lets a parent with little room squeeze the field down to `min_height`.
    pub fn shrinking_to(mut self, min_height: Pixels) -> Self {
        self.min_height = min_height.min(self.preferred_height);
        self
    }

    pub fn filling(mut self) -> Self {
        self.fills = true;
        self
    }

    pub fn with_newline_rule(mut self, rule: NewlineRule) -> Self {
        self.newline_rule = Some(rule);
        self
    }

    /// Return sends the text, and Shift-Return starts a new line.
    pub fn submitting_on_return(mut self) -> Self {
        self.submits_on_return = true;
        self
    }

    pub fn text(&self) -> &str {
        self.core.buffer.text()
    }

    pub fn selected_text(&self) -> &str {
        self.core.buffer.selected_text()
    }

    pub fn selected_range_utf8(&self) -> Range<usize> {
        self.core.buffer.selected_range_utf8()
    }

    pub fn caret_offset(&self) -> usize {
        self.core.buffer.cursor_offset()
    }

    pub fn has_marked_text(&self) -> bool {
        self.core.buffer.has_marked_text()
    }

    pub fn scroll_offset(&self) -> Pixels {
        -self.scroll_handle.offset().y
    }

    /// Replaces the whole text and puts the caret at the start, ahead of any signature.
    pub fn set_text(&mut self, text: &str, window: &Window, cx: &mut Context<Self>) {
        discard_macos_marked_text();
        self.core.buffer.set_text(text);
        self.core.buffer.set_selected_range_utf8(0..0);
        window.notify_text_input_changed(&self.core.focus_handle);
        cx.notify();
    }

    pub fn commit_preedit(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        TextField::commit_preedit(self, window, cx)
    }

    /// Inserts text at the caret as one undoable step.
    pub fn insert_text(&mut self, text: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.paste_text(text, window, cx);
    }

    /// Applies one undoable change that did not come from typing.
    pub fn apply_edit(&mut self, edit: TextEdit, window: &mut Window, cx: &mut Context<Self>) {
        self.commit_preedit(window, cx);
        self.core.buffer.apply_edit(edit);
        self.text_changed(window, cx);
    }

    /// Where the caret for byte `offset` sits in the window, once the field has been painted.
    pub fn caret_position(&self, offset: usize) -> Option<Point<Pixels>> {
        let layout = self.current_layout()?;
        let caret = layout.caret_point(offset, CaretAffinity::NextRow)?;
        Some(layout.bounds.origin + caret + point(px(0.0), layout.line_height / 2.0))
    }

    fn key_context(&self) -> KeyContext {
        let mut context = KeyContext::default();
        context.add(CTX_TEXT_INPUT);
        context.add(CTX_MULTILINE_INPUT);
        if self.submits_on_return {
            context.add(CTX_SUBMITS_ON_RETURN);
        }
        if self.core.buffer.has_marked_text() {
            context.add(CTX_IME_COMPOSING);
        }
        context
    }

    fn current_layout(&self) -> Option<&MultilineLayout> {
        self.layout
            .as_ref()
            .filter(|layout| layout.text.as_ref() == self.text())
    }

    fn move_vertically(
        &mut self,
        rows: f32,
        extend_selection: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.defers_to_ime(cx) {
            return;
        }
        let buffer = &self.core.buffer;
        let selection = buffer.selected_range_utf8();
        let origin = match (extend_selection || selection.is_empty(), rows < 0.0) {
            (true, _) => buffer.cursor_offset(),
            (false, true) => selection.start,
            (false, false) => selection.end,
        };
        let target = self.current_layout().and_then(|layout| {
            let caret = layout.caret_point(origin, self.affinity)?;
            let x = self.preferred_x.unwrap_or(caret.x);
            let y = caret.y + layout.line_height * (rows + 0.5);
            let stays_inside = y >= px(0.0) && y < layout.height();
            Some((stays_inside.then_some(x), layout.caret_at(point(x, y))))
        });
        let Some((preferred_x, (offset, affinity))) = target else {
            if rows < 0.0 {
                self.core.buffer.move_up(extend_selection);
            } else {
                self.core.buffer.move_down(extend_selection);
            }
            self.selection_changed(window, cx);
            return;
        };
        self.core.buffer.move_to(offset, extend_selection);
        self.selection_changed(window, cx);
        self.preferred_x = preferred_x;
        self.affinity = affinity;
    }

    fn scroll_by_page(&mut self, direction: f32, cx: &mut Context<Self>) {
        let page = (self.scroll_handle.bounds().size.height - px(LINE_HEIGHT_PX)).max(px(0.0));
        let mut offset = self.scroll_handle.offset();
        let furthest = self.scroll_handle.max_offset().y.abs();
        offset.y = (offset.y - page * direction).clamp(-furthest, px(0.0));
        self.scroll_handle.set_offset(offset);
        cx.notify();
    }

    fn insert_newline(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.defers_to_ime(cx) {
            return;
        }
        let buffer = &mut self.core.buffer;
        let edit = match self.newline_rule {
            Some(rule) if !buffer.has_selection() => rule(buffer.text(), buffer.cursor_offset()),
            _ => None,
        };
        match edit {
            Some(edit) => buffer.apply_edit(edit),
            None => {
                buffer.insert_newline();
            }
        }
        self.text_changed(window, cx);
    }

    fn on_mouse_down(
        &mut self,
        event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.begin_selection(event, window, cx);
        self.adopt_pointer_affinity(event.position);
    }

    fn content_position(&self, position: Point<Pixels>) -> Option<Point<Pixels>> {
        let layout = self.current_layout()?;
        Some(position - layout.bounds.origin)
    }

    fn adopt_pointer_affinity(&mut self, position: Point<Pixels>) {
        if let Some(local) = self.content_position(position)
            && let Some(layout) = self.current_layout()
        {
            self.affinity = layout.caret_at(local).1;
        }
    }

    fn reveal_caret_in_viewport(&mut self, caret: Bounds<Pixels>) {
        let viewport = self.scroll_handle.bounds();
        let mut offset = self.scroll_handle.offset();
        let row_top = caret.top() - px(CARET_INSET_PX);
        let row_bottom = caret.bottom() + px(CARET_INSET_PX);
        if row_bottom > viewport.bottom() {
            offset.y -= row_bottom - viewport.bottom();
        } else if row_top < viewport.top() {
            offset.y += viewport.top() - row_top;
        } else {
            return;
        }
        self.scroll_handle.set_offset(offset);
    }
}

impl TextField for MultilineTextInput {
    fn core(&self) -> &FieldCore {
        &self.core
    }

    fn core_mut(&mut self) -> &mut FieldCore {
        &mut self.core
    }

    fn caret_offset_at(&self, position: Point<Pixels>) -> usize {
        match (self.content_position(position), self.current_layout()) {
            (Some(local), Some(layout)) => layout.caret_at(local).0,
            _ => self.text().len(),
        }
    }

    fn character_offset_at(&self, position: Point<Pixels>) -> usize {
        match (self.content_position(position), self.current_layout()) {
            (Some(local), Some(layout)) => layout.character_at(local),
            _ => self.text().len(),
        }
    }

    fn is_outside_viewport(&self, position: Point<Pixels>) -> bool {
        let viewport = self.scroll_handle.bounds();
        position.y < viewport.top() || position.y > viewport.bottom()
    }

    fn on_text_changed(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        self.preferred_x = None;
        self.affinity = CaretAffinity::NextRow;
        self.reveal_caret = true;
        cx.emit(MultilineInputEvent::Changed);
    }

    fn on_selection_changed(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        self.preferred_x = None;
        self.affinity = CaretAffinity::NextRow;
        self.reveal_caret = true;
        cx.emit(MultilineInputEvent::SelectionChanged);
    }

    fn normalize_pasted(&self, text: &str) -> String {
        text.nfc()
            .collect::<String>()
            .replace("\r\n", "\n")
            .replace('\r', "\n")
    }

    fn motion_target(&self, motion: TextMotion, extend: bool) -> usize {
        let buffer = &self.core.buffer;
        let is_backward = match motion {
            TextMotion::LineStart => true,
            TextMotion::LineEnd => false,
            _ => return buffer.motion_target(motion, extend),
        };
        let selection = buffer.selected_range_utf8();
        let origin = match (extend || selection.is_empty(), is_backward) {
            (true, _) => buffer.cursor_offset(),
            (false, true) => selection.start,
            (false, false) => selection.end,
        };
        self.current_layout()
            .and_then(|layout| layout.row_for_offset(origin, self.affinity))
            .map(|row| {
                if is_backward {
                    row.range.start
                } else {
                    row.range.end
                }
            })
            .unwrap_or_else(|| buffer.motion_target(motion, extend))
    }

    fn after_motion(&mut self, motion: TextMotion) {
        if motion == TextMotion::LineEnd {
            self.affinity = CaretAffinity::PreviousRow;
        }
    }

    fn paste_from_clipboard(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(item) = cx.read_from_clipboard() else {
            return;
        };
        let holds = |is_kind: fn(&ClipboardEntry) -> bool| item.entries().iter().any(is_kind);
        let holds_files = holds(|entry| matches!(entry, ClipboardEntry::ExternalPaths(_)));
        let holds_image = holds(|entry| matches!(entry, ClipboardEntry::Image(_)));
        match item.text() {
            Some(text) if !holds_files => self.paste_text(&text, window, cx),
            _ if holds_files || holds_image => cx.emit(MultilineInputEvent::PastedFiles(item)),
            _ => {}
        }
    }
}

impl Focusable for MultilineTextInput {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.core.focus_handle.clone()
    }
}

impl EntityInputHandler for MultilineTextInput {
    fn text_for_range(
        &mut self,
        range_utf16: Range<usize>,
        actual_range: &mut Option<Range<usize>>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<String> {
        let (slice, adjusted_utf16) = self.core.buffer.text_for_range_utf16(range_utf16);
        actual_range.replace(adjusted_utf16);
        Some(slice)
    }

    fn selected_text_range(
        &mut self,
        _ignore_disabled_input: bool,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<UTF16Selection> {
        Some(UTF16Selection {
            range: self.core.buffer.selected_range_utf16(),
            reversed: self.core.buffer.selection_reversed(),
        })
    }

    fn set_selected_text_range(
        &mut self,
        range_utf16: Range<usize>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.core.buffer.set_selected_range_utf16(range_utf16);
        self.selection_changed(window, cx);
    }

    fn text_length_utf16(
        &mut self,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<usize> {
        Some(utf16_len(self.text()))
    }

    fn marked_text_range(
        &self,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<Range<usize>> {
        self.core.buffer.marked_range_utf16()
    }

    fn unmark_text(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.core.buffer.unmark_text();
        window.notify_text_input_changed(&self.core.focus_handle);
        cx.notify();
    }

    fn replace_text_in_range(
        &mut self,
        range_utf16: Option<Range<usize>>,
        new_text: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.core
            .buffer
            .replace_text_in_range(range_utf16, new_text);
        self.text_changed(window, cx);
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        range_utf16: Option<Range<usize>>,
        new_text: &str,
        new_selected_range_utf16: Option<Range<usize>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.core.buffer.replace_and_mark_text_in_range(
            range_utf16,
            new_text,
            new_selected_range_utf16,
        );
        self.text_changed(window, cx);
    }

    fn paste(&mut self, item: ClipboardItem, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(text) = item.text() {
            self.paste_text(&text, window, cx);
        }
    }

    fn bounds_for_range(
        &mut self,
        range_utf16: Range<usize>,
        bounds: Bounds<Pixels>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<Bounds<Pixels>> {
        let fallback = Bounds::new(bounds.origin, size(px(1.0), px(LINE_HEIGHT_PX)));
        let range = utf16_range_to_utf8(self.text(), range_utf16);
        let Some(layout) = self.current_layout() else {
            return Some(fallback);
        };
        let Some(start) = layout.caret_point(range.start, CaretAffinity::NextRow) else {
            return Some(fallback);
        };
        let end = layout
            .caret_point(range.end, CaretAffinity::PreviousRow)
            .filter(|end| end.y == start.y)
            .unwrap_or(start);
        Some(Bounds::from_corners(
            bounds.origin + start,
            bounds.origin + point(end.x, end.y + layout.line_height),
        ))
    }

    fn selection_bounds_for_range(
        &mut self,
        range_utf16: Range<usize>,
        bounds: Bounds<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Vec<Bounds<Pixels>> {
        self.bounds_for_range(range_utf16, bounds, window, cx)
            .into_iter()
            .collect()
    }

    fn character_index_for_point(
        &mut self,
        point: Point<Pixels>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<usize> {
        self.current_layout()?;
        let offset = self.caret_offset_at(point);
        Some(utf8_to_utf16_offset(self.text(), offset))
    }
}

struct MultilineTextElement {
    input: Entity<MultilineTextInput>,
}

struct MultilinePrepaint {
    layout: Option<MultilineLayout>,
    is_placeholder: bool,
    caret: Option<Bounds<Pixels>>,
    selections: Vec<PaintQuad>,
}

fn base_run(len: usize, window: &Window, color: gpui::Hsla) -> TextRun {
    TextRun {
        len,
        font: window.text_style().font(),
        color,
        background_color: None,
        underline: None,
        strikethrough: None,
    }
}

fn shape_lines(
    text: &SharedString,
    runs: &[TextRun],
    wrap_width: Option<Pixels>,
    line_height: Pixels,
    window: &mut Window,
) -> Vec<PositionedLine> {
    let font_size = window.text_style().font_size.to_pixels(window.rem_size());
    let shaped = window
        .text_system()
        .shape_text(text.clone(), font_size, runs, wrap_width, None)
        .unwrap_or_default();
    let mut top = px(0.0);
    let mut start = 0;
    shaped
        .into_iter()
        .map(|line| {
            let positioned = PositionedLine { start, top, line };
            top += positioned.height(line_height);
            start = positioned.end() + '\n'.len_utf8();
            positioned
        })
        .collect()
}

/// Leaves room for a caret after the last character of a full row.
fn wrap_width(width: Pixels) -> Pixels {
    (width - px(CARET_WIDTH_PX)).max(px(1.0))
}

impl Element for MultilineTextElement {
    type RequestLayoutState = ();
    type PrepaintState = MultilinePrepaint;

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        let input = self.input.read(cx);
        let text: SharedString = if input.text().is_empty() {
            input.placeholder.clone()
        } else {
            input.text().to_string().into()
        };
        let run = base_run(text.len(), window, cx.noon().colors.text_1);
        let preferred_height = input.preferred_height;
        let line_height = window.line_height();
        let mut style = Style::default();
        style.size.width = relative(1.0).into();
        let layout_id = window.request_measured_layout(
            style,
            move |known: Size<Option<Pixels>>, available: Size<AvailableSpace>, window, _cx| {
                let width = known.width.or(match available.width {
                    AvailableSpace::Definite(width) => Some(width),
                    AvailableSpace::MinContent | AvailableSpace::MaxContent => None,
                });
                let lines = shape_lines(
                    &text,
                    std::slice::from_ref(&run),
                    width.map(wrap_width),
                    line_height,
                    window,
                );
                let height = lines
                    .last()
                    .map(|line| line.top + line.height(line_height))
                    .unwrap_or(line_height)
                    .max(preferred_height);
                size(width.unwrap_or_default(), height)
            },
        );
        (layout_id, ())
    }

    fn prepaint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        window: &mut Window,
        cx: &mut App,
    ) -> Self::PrepaintState {
        let input = self.input.read(cx);
        let buffer = &input.core.buffer;
        let colors = cx.noon().colors;
        let line_height = window.line_height();
        let is_placeholder = buffer.is_empty();
        let (text, color): (SharedString, _) = if is_placeholder {
            (input.placeholder.clone(), colors.text_3)
        } else {
            (buffer.text().to_string().into(), colors.text_1)
        };
        let runs = runs_with_preedit(
            base_run(text.len(), window, color),
            buffer.marked_range_utf8().filter(|_| !is_placeholder),
        );
        let width = Some(wrap_width(bounds.size.width));
        let lines = shape_lines(&text, &runs, width, line_height, window);
        let layout = MultilineLayout {
            text,
            bounds,
            line_height,
            lines,
        };

        let caret_point = if is_placeholder {
            Some(point(px(0.0), px(0.0)))
        } else {
            layout.caret_point(buffer.cursor_offset(), input.affinity)
        };
        let caret = caret_point.map(|caret| {
            Bounds::new(
                bounds.origin + caret + point(px(0.0), px(CARET_INSET_PX)),
                size(px(CARET_WIDTH_PX), line_height - px(CARET_INSET_PX * 2.0)),
            )
        });
        let selections = if buffer.has_selection() {
            layout.selection_quads(buffer.selected_range_utf8(), colors.selection)
        } else {
            Vec::new()
        };

        MultilinePrepaint {
            layout: Some(layout),
            is_placeholder,
            caret,
            selections,
        }
    }

    fn paint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        prepaint: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        let focus_handle = self.input.read(cx).core.focus_handle.clone();
        window.handle_input(
            &focus_handle,
            ElementInputHandler::new(bounds, self.input.clone()),
            cx,
        );
        track_selection_drag(&self.input, window, cx);

        for selection in prepaint.selections.drain(..) {
            window.paint_quad(selection);
        }

        let Some(layout) = prepaint.layout.take() else {
            return;
        };
        for line in &layout.lines {
            let origin = point(bounds.left(), bounds.top() + line.top);
            if let Err(err) = line.line.paint(
                origin,
                layout.line_height,
                TextAlign::Left,
                None,
                window,
                cx,
            ) {
                tracing::debug!(error = ?err, "failed to paint multiline input line");
            }
        }

        if let Some(caret) = prepaint.caret
            && self.input.read(cx).core.shows_caret(window)
        {
            window.paint_quad(fill(caret, cx.noon().colors.text_1));
        }

        let is_placeholder = prepaint.is_placeholder;
        let caret = prepaint.caret;
        let is_focused = focus_handle.is_focused(window);
        let scrolled = self.input.update(cx, |input, _| {
            input.layout = (!is_placeholder).then_some(layout);
            let viewport_height = input.scroll_handle.bounds().size.height;
            let was_resized = input.viewport_height != viewport_height;
            input.viewport_height = viewport_height;
            let reveals_caret = std::mem::take(&mut input.reveal_caret) || was_resized;
            if !(is_focused && reveals_caret) {
                return false;
            }
            let before = input.scroll_handle.offset();
            if let Some(caret) = caret {
                input.reveal_caret_in_viewport(caret);
            }
            input.scroll_handle.offset() != before
        });
        if scrolled {
            window.request_animation_frame();
        }
    }
}

impl Render for MultilineTextInput {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let menu = render_field_menu(self, window, cx);
        let field = div()
            .id("multiline-input")
            .key_context(self.key_context())
            .track_focus(&self.core.focus_handle)
            .track_scroll(&self.scroll_handle)
            .w_full()
            .when(self.fills, |el| el.flex_1())
            .when(!self.fills, |el| el.flex_initial())
            .min_h(self.min_height)
            .max_h(self.max_height)
            .overflow_y_scroll()
            .cursor(CursorStyle::IBeam)
            .text_size(px(TypeScale::BASE))
            .line_height(px(LINE_HEIGHT_PX))
            .text_color(cx.noon().colors.text_1);
        let field = with_field_actions(field, cx);
        bind_input!(field, cx,
            InputNewline => Self::insert_newline,
            InputSubmit => |this: &mut Self, window, cx| {
                if this.defers_to_ime(cx) {
                    return;
                }
                this.commit_preedit(window, cx);
                cx.emit(MultilineInputEvent::Submitted);
            },
            InputLineUp => |this: &mut Self, window, cx| this.move_vertically(-1.0, false, window, cx),
            InputLineDown => |this: &mut Self, window, cx| this.move_vertically(1.0, false, window, cx),
            InputSelectLineUp => |this: &mut Self, window, cx| this.move_vertically(-1.0, true, window, cx),
            InputSelectLineDown => |this: &mut Self, window, cx| this.move_vertically(1.0, true, window, cx),
            InputParagraphUp => |this: &mut Self, window, cx| {
                this.move_caret(TextMotion::PreviousParagraph, false, window, cx)
            },
            InputParagraphDown => |this: &mut Self, window, cx| {
                this.move_caret(TextMotion::NextParagraph, false, window, cx)
            },
            InputSelectParagraphUp => |this: &mut Self, window, cx| {
                this.move_caret(TextMotion::PreviousParagraph, true, window, cx)
            },
            InputSelectParagraphDown => |this: &mut Self, window, cx| {
                this.move_caret(TextMotion::NextParagraph, true, window, cx)
            },
            InputPageUp => |this: &mut Self, _, cx| this.scroll_by_page(-1.0, cx),
            InputPageDown => |this: &mut Self, _, cx| this.scroll_by_page(1.0, cx),
            InputTab => |this: &mut Self, _, cx| {
                if !this.defers_to_ime(cx) {
                    cx.emit(MultilineInputEvent::TabPressed);
                }
            },
            InputBackTab => |this: &mut Self, _, cx| {
                if !this.defers_to_ime(cx) {
                    cx.emit(MultilineInputEvent::BackTabPressed);
                }
            },
            InputCancel => |this: &mut Self, window, cx| {
                if this.close_field_menu(cx) {
                    return;
                }
                this.commit_preedit(window, cx);
                cx.emit(MultilineInputEvent::Cancelled);
            },
        )
        .on_mouse_down(MouseButton::Left, cx.listener(Self::on_mouse_down))
        .on_mouse_down(MouseButton::Right, cx.listener(Self::open_field_menu))
        .child(MultilineTextElement { input: cx.entity() })
        .children(menu)
    }
}
