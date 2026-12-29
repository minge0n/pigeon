use std::ops::Range;

use gpui::{
    App, Bounds, Context, CursorStyle, Element, ElementId, ElementInputHandler, Entity,
    EntityInputHandler, EventEmitter, FocusHandle, Focusable, GlobalElementId, InspectorElementId,
    IntoElement, KeyContext, LayoutId, MouseButton, MouseDownEvent, PaintQuad, Pixels, Point,
    Render, ShapedLine, SharedString, Style, TextRun, UTF16Selection, Window, div, fill, point,
    prelude::*, px, relative, size,
};
use noon::{ControlHeight, FontWeight, NoonAppExt, Radius, TypeScale};
use pigeon_core::text_buffer::{
    TextEdit, TextMotion, utf8_to_utf16_offset, utf16_len, utf16_range_to_utf8,
};
use unicode_normalization::UnicodeNormalization;

use crate::actions::{
    CTX_IME_COMPOSING, CTX_TEXT_INPUT, InputBackTab, InputCancel, InputSubmit, InputTab,
};
use crate::text_editing::{
    FieldCore, TextField, caret_at_x, character_at_x, discard_macos_marked_text, is_beside,
    render_field_menu, runs_with_preedit, track_selection_drag, with_field_actions,
};

const CARET_WIDTH_PX: f32 = 1.5;
const MASK_GLYPH: char = '•';

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TextInputEvent {
    Changed(String),
    Submitted(String),
    TabPressed,
    BackTabPressed,
    Cancelled,
    BackspaceOnEmpty,
}

struct LineView {
    line: ShapedLine,
    bounds: Bounds<Pixels>,
}

pub struct TextInput {
    core: FieldCore,
    placeholder: SharedString,
    masked: bool,
    borderless: bool,
    is_title: bool,
    view: Option<LineView>,
    scroll_x: Pixels,
}

impl EventEmitter<TextInputEvent> for TextInput {}

impl TextInput {
    pub fn new(
        placeholder: impl Into<SharedString>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        Self::new_with_mask(placeholder, false, window, cx)
    }

    pub fn new_masked(
        placeholder: impl Into<SharedString>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        Self::new_with_mask(placeholder, true, window, cx)
    }

    fn new_with_mask(
        placeholder: impl Into<SharedString>,
        masked: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        Self {
            core: FieldCore::new(window, cx),
            placeholder: placeholder.into(),
            masked,
            borderless: false,
            is_title: false,
            view: None,
            scroll_x: px(0.0),
        }
    }

    pub fn with_borderless(mut self, borderless: bool) -> Self {
        self.borderless = borderless;
        self
    }

    /// Large text without a frame, for the name of what a form is about.
    pub fn with_title_look(mut self) -> Self {
        self.borderless = true;
        self.is_title = true;
        self
    }

    pub fn text(&self) -> &str {
        self.core.buffer.text()
    }

    pub fn has_marked_text(&self) -> bool {
        self.core.buffer.has_marked_text()
    }

    pub fn should_allow_chip_tokenization(&self) -> bool {
        self.core.buffer.should_allow_chip_tokenization()
    }

    pub fn marked_range_utf16(&self) -> Option<Range<usize>> {
        self.core.buffer.marked_range_utf16()
    }

    pub fn selected_range_utf16(&self) -> Range<usize> {
        self.core.buffer.selected_range_utf16()
    }

    pub fn selected_text(&self) -> &str {
        self.core.buffer.selected_text()
    }

    pub fn set_text(&mut self, text: impl Into<String>, window: &Window, cx: &mut Context<Self>) {
        discard_macos_marked_text();
        self.core.buffer.set_text(text);
        self.scroll_x = px(0.0);
        window.notify_text_input_changed(&self.core.focus_handle);
        cx.emit(TextInputEvent::Changed(self.text().to_string()));
        cx.notify();
    }

    /// Replaces the whole text as one step that Undo takes back.
    pub fn replace_text(&mut self, text: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.commit_preedit(window, cx);
        self.core.buffer.apply_edit(TextEdit {
            range: 0..self.text().len(),
            replacement: text.to_string(),
            selection: text.len()..text.len(),
        });
        self.text_changed(window, cx);
    }

    pub fn clear(&mut self, window: &Window, cx: &mut Context<Self>) {
        self.set_text(String::new(), window, cx);
    }

    pub fn commit_preedit(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        TextField::commit_preedit(self, window, cx)
    }

    /// Where the caret for byte `offset` sits in the window, once the field has been painted.
    pub fn caret_position(&self, offset: usize) -> Option<Point<Pixels>> {
        let view = self.view.as_ref()?;
        let x = view.line.x_for_index(self.display_offset(offset));
        Some(point(
            view.bounds.left() - self.scroll_x + x,
            view.bounds.center().y,
        ))
    }

    fn key_context(&self) -> KeyContext {
        let mut ctx = KeyContext::default();
        ctx.add(CTX_TEXT_INPUT);
        if self.core.buffer.has_marked_text() {
            ctx.add(CTX_IME_COMPOSING);
        }
        ctx
    }

    fn display_text(&self) -> SharedString {
        if self.masked {
            MASK_GLYPH
                .to_string()
                .repeat(self.text().chars().count())
                .into()
        } else {
            self.text().to_string().into()
        }
    }

    fn display_offset(&self, offset: usize) -> usize {
        if !self.masked {
            return offset;
        }
        let end = offset.min(self.text().len());
        self.text()[..end].chars().count() * MASK_GLYPH.len_utf8()
    }

    fn text_offset(&self, display_offset: usize) -> usize {
        if !self.masked {
            return display_offset;
        }
        self.text()
            .char_indices()
            .nth(display_offset / MASK_GLYPH.len_utf8())
            .map(|(index, _)| index)
            .unwrap_or(self.text().len())
    }

    /// The painted line, unless the text changed since.
    fn current_view(&self) -> Option<&LineView> {
        self.view
            .as_ref()
            .filter(|view| !self.text().is_empty() && view.line.text == self.display_text())
    }

    fn on_submit(&mut self, _: &InputSubmit, window: &mut Window, cx: &mut Context<Self>) {
        if self.defers_to_ime(cx) {
            return;
        }
        self.commit_preedit(window, cx);
        cx.emit(TextInputEvent::Submitted(self.text().to_string()));
    }

    fn on_tab(&mut self, _: &InputTab, _: &mut Window, cx: &mut Context<Self>) {
        if !self.defers_to_ime(cx) {
            cx.emit(TextInputEvent::TabPressed);
        }
    }

    fn on_back_tab(&mut self, _: &InputBackTab, _: &mut Window, cx: &mut Context<Self>) {
        if !self.defers_to_ime(cx) {
            cx.emit(TextInputEvent::BackTabPressed);
        }
    }

    fn on_cancel(&mut self, _: &InputCancel, window: &mut Window, cx: &mut Context<Self>) {
        if self.close_field_menu(cx) {
            return;
        }
        self.commit_preedit(window, cx);
        cx.emit(TextInputEvent::Cancelled);
    }

    fn on_mouse_down(
        &mut self,
        event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.begin_selection(event, window, cx);
    }
}

impl TextField for TextInput {
    fn core(&self) -> &FieldCore {
        &self.core
    }

    fn core_mut(&mut self) -> &mut FieldCore {
        &mut self.core
    }

    fn caret_offset_at(&self, position: Point<Pixels>) -> usize {
        let Some(view) = self.current_view() else {
            return self.text().len();
        };
        let x = position.x - view.bounds.left() + self.scroll_x;
        let row = 0..view.line.text.len();
        self.text_offset(caret_at_x(&view.line, &view.line.text, row, x))
    }

    fn character_offset_at(&self, position: Point<Pixels>) -> usize {
        let Some(view) = self.current_view() else {
            return self.text().len();
        };
        let x = position.x - view.bounds.left() + self.scroll_x;
        let row = 0..view.line.text.len();
        if x >= view.line.width {
            return self.text().len();
        }
        self.text_offset(character_at_x(&view.line, &view.line.text, row, x).start)
    }

    fn is_outside_viewport(&self, position: Point<Pixels>) -> bool {
        self.view
            .as_ref()
            .is_some_and(|view| is_beside(view.bounds, position))
    }

    fn on_text_changed(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        cx.emit(TextInputEvent::Changed(self.text().to_string()));
    }

    fn normalize_pasted(&self, text: &str) -> String {
        text.trim_end_matches(['\r', '\n'])
            .nfc()
            .collect::<String>()
            .replace("\r\n", "\n")
            .replace(['\r', '\n'], " ")
    }

    fn is_masked(&self) -> bool {
        self.masked
    }

    fn delete(&mut self, motion: TextMotion, window: &mut Window, cx: &mut Context<Self>) {
        if self.defers_to_ime(cx) {
            return;
        }
        if self.core.buffer.is_empty() && motion == TextMotion::PreviousGrapheme {
            cx.emit(TextInputEvent::BackspaceOnEmpty);
            return;
        }
        let motion = self.resolve_motion(motion);
        if self.core.buffer.delete_motion(motion) {
            self.text_changed(window, cx);
        }
    }
}

impl Focusable for TextInput {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.core.focus_handle.clone()
    }
}

impl EntityInputHandler for TextInput {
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

    fn paste(&mut self, item: gpui::ClipboardItem, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(text) = item.text() {
            self.paste_text(&text, window, cx);
        }
    }

    fn replace_text_in_range(
        &mut self,
        range_utf16: Option<Range<usize>>,
        new_text: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let single_line = new_text.replace(['\r', '\n'], " ");
        self.core
            .buffer
            .replace_text_in_range(range_utf16, &single_line);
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

    fn bounds_for_range(
        &mut self,
        range_utf16: Range<usize>,
        bounds: Bounds<Pixels>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<Bounds<Pixels>> {
        let Some(view) = self.current_view() else {
            return Some(Bounds::new(
                bounds.origin,
                size(px(1.0), bounds.size.height.max(px(14.0))),
            ));
        };
        let range = utf16_range_to_utf8(self.text(), range_utf16);
        let x_for = |offset: usize| {
            bounds.left() - self.scroll_x + view.line.x_for_index(self.display_offset(offset))
        };
        Some(Bounds::from_corners(
            point(x_for(range.start), bounds.top()),
            point(x_for(range.end), bounds.bottom()),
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
        self.current_view()?;
        let offset = self.caret_offset_at(point);
        Some(utf8_to_utf16_offset(self.text(), offset))
    }
}

struct TextInputElement {
    input: Entity<TextInput>,
}

struct TextInputPrepaint {
    line: Option<ShapedLine>,
    caret: PaintQuad,
    selection: Option<PaintQuad>,
    scroll_x: Pixels,
}

impl Element for TextInputElement {
    type RequestLayoutState = ();
    type PrepaintState = TextInputPrepaint;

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
        let mut style = Style::default();
        style.size.width = relative(1.0).into();
        style.size.height = window.line_height().into();
        (window.request_layout(style, [], cx), ())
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
        let noon = cx.noon().colors;
        let style = window.text_style();
        let is_empty = buffer.is_empty();
        let (display_text, text_color) = if is_empty {
            (input.placeholder.clone(), noon.text_3)
        } else {
            (input.display_text(), noon.text_1)
        };
        let base_run = TextRun {
            len: display_text.len(),
            font: style.font(),
            color: text_color,
            background_color: None,
            underline: None,
            strikethrough: None,
        };
        let marked = buffer
            .marked_range_utf8()
            .filter(|_| !is_empty)
            .map(|range| input.display_offset(range.start)..input.display_offset(range.end));
        let line = window.text_system().shape_line(
            display_text,
            style.font_size.to_pixels(window.rem_size()),
            &runs_with_preedit(base_run, marked),
            None,
        );

        let x_for = |offset: usize| {
            if is_empty {
                px(0.0)
            } else {
                line.x_for_index(input.display_offset(offset))
            }
        };
        let caret_x = x_for(buffer.cursor_offset());
        let caret_width = px(CARET_WIDTH_PX);
        let scroll_x = if is_empty || !input.core.focus_handle.is_focused(window) {
            px(0.0)
        } else {
            let content_width = line.width + caret_width;
            let furthest = (content_width - bounds.size.width).max(px(0.0));
            let lowest = (caret_x + caret_width - bounds.size.width).max(px(0.0));
            input
                .scroll_x
                .clamp(lowest, caret_x.max(lowest))
                .min(furthest)
        };

        let left = bounds.left() - scroll_x;
        let selected = buffer.selected_range_utf8();
        let selection = buffer.has_selection().then(|| {
            fill(
                Bounds::from_corners(
                    point(left + x_for(selected.start), bounds.top()),
                    point(left + x_for(selected.end), bounds.bottom()),
                ),
                noon.selection,
            )
        });
        let caret = fill(
            Bounds::new(
                point(left + caret_x, bounds.top() + px(1.0)),
                size(caret_width, (bounds.size.height - px(2.0)).max(px(8.0))),
            ),
            noon.text_1,
        );

        TextInputPrepaint {
            line: Some(line),
            caret,
            selection,
            scroll_x,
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

        let Some(line) = prepaint.line.take() else {
            return;
        };
        let shows_caret = self.input.read(cx).core.shows_caret(window);
        window.with_content_mask(Some(gpui::ContentMask { bounds }), |window| {
            if let Some(selection) = prepaint.selection.take() {
                window.paint_quad(selection);
            }
            let origin = point(bounds.left() - prepaint.scroll_x, bounds.top());
            if let Err(err) = line.paint(
                origin,
                window.line_height(),
                gpui::TextAlign::Left,
                None,
                window,
                cx,
            ) {
                tracing::debug!(error = ?err, "failed to paint text input line");
            }
            if shows_caret {
                window.paint_quad(prepaint.caret.clone());
            }
        });

        let scroll_x = prepaint.scroll_x;
        self.input.update(cx, |input, _| {
            input.view = Some(LineView { line, bounds });
            input.scroll_x = scroll_x;
        });
    }
}

impl Render for TextInput {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let focused = self.core.focus_handle.is_focused(window);
        let menu = render_field_menu(self, window, cx);
        let tokens = cx.noon();
        let noon = tokens.colors;

        let mut container = div()
            .w_full()
            .min_w_0()
            .flex()
            .items_center()
            .key_context(self.key_context())
            .track_focus(&self.core.focus_handle)
            .cursor(CursorStyle::IBeam)
            .text_size(px(TypeScale::SM))
            .line_height(px(18.0));
        if self.is_title {
            container = container
                .text_size(px(TypeScale::XL2))
                .line_height(px(28.0))
                .font_weight(FontWeight::SEMIBOLD);
        }

        if self.borderless {
            container = container.bg(noon.input_bg).py(px(2.0));
        } else {
            let border_color = if focused { noon.ring_color } else { noon.input };
            container = container
                .min_h(px(ControlHeight::SM))
                .bg(noon.field)
                .border_1()
                .border_color(border_color)
                .rounded(px(Radius::MD))
                .px(px(10.0))
                .py(px(5.0))
                .when(focused, |el| el.shadow(tokens.shadows.ring));
        }

        with_field_actions(container, cx)
            .on_action(cx.listener(Self::on_submit))
            .on_action(cx.listener(Self::on_tab))
            .on_action(cx.listener(Self::on_back_tab))
            .on_action(cx.listener(Self::on_cancel))
            .on_mouse_down(MouseButton::Left, cx.listener(Self::on_mouse_down))
            .on_mouse_down(MouseButton::Right, cx.listener(Self::open_field_menu))
            .child(TextInputElement { input: cx.entity() })
            .children(menu)
    }
}
