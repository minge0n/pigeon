use std::ops::Range;
use std::time::Duration;

use gpui::{
    Action, AnyElement, App, Bounds, ClickEvent, ClipboardItem, Context, DispatchPhase, Entity,
    EntityInputHandler, FocusHandle, InteractiveElement, LineLayout, MouseButton, MouseDownEvent,
    MouseMoveEvent, MouseUpEvent, Pixels, Point, Subscription, Task, TextRun, UnderlineStyle,
    Window, anchored, deferred, div, point, prelude::*, px,
};
use noon::{ContextMenu, MenuEntry, MenuEntryItem};
use pigeon_core::text_buffer::{TextBuffer, TextMotion, grapheme_range_at};

use crate::actions::{
    InputBackspace, InputCopy, InputCut, InputDelete, InputDeleteToLineEnd, InputDeleteToLineStart,
    InputDeleteWordLeft, InputDeleteWordRight, InputDocumentEnd, InputDocumentStart, InputEnd,
    InputHome, InputLeft, InputPaste, InputRedo, InputRight, InputSelectAll,
    InputSelectDocumentEnd, InputSelectDocumentStart, InputSelectEnd, InputSelectHome,
    InputSelectLeft, InputSelectRight, InputSelectWordLeft, InputSelectWordRight,
    InputShowCharacterPalette, InputUndo, InputWordLeft, InputWordRight, UndoLastAction,
};

const CARET_BLINK_INTERVAL: Duration = Duration::from_millis(530);
const FIELD_MENU_WIDTH: f32 = 200.0;
const FIELD_MENU_SCRIM_LAYER: usize = 66;
const DRAG_SCROLL_INTERVAL: Duration = Duration::from_millis(40);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SelectionUnit {
    Character,
    Word,
    Line,
}

struct SelectionDrag {
    unit: SelectionUnit,
    anchor: Range<usize>,
    pointer: Point<Pixels>,
    autoscroll: Option<Task<()>>,
}

/// The part of a text field that does not depend on how its text is laid out.
pub(crate) struct FieldCore {
    pub(crate) focus_handle: FocusHandle,
    pub(crate) buffer: TextBuffer,
    drag: Option<SelectionDrag>,
    menu_position: Option<Point<Pixels>>,
    is_caret_hidden: bool,
    blink: Option<Task<()>>,
    _focus_subscriptions: [Subscription; 2],
}

impl FieldCore {
    pub(crate) fn new<F: TextField>(window: &mut Window, cx: &mut Context<F>) -> Self {
        let focus_handle = cx.focus_handle();
        let on_focus = cx.on_focus(&focus_handle, window, |this, _, cx| this.restart_blink(cx));
        let on_blur = cx.on_blur(&focus_handle, window, |this, window, cx| {
            this.commit_preedit(window, cx);
            this.core_mut().blink = None;
            this.core_mut().drag = None;
            this.core_mut().menu_position = None;
            cx.notify();
        });
        Self {
            focus_handle,
            buffer: TextBuffer::new(),
            drag: None,
            menu_position: None,
            is_caret_hidden: false,
            blink: None,
            _focus_subscriptions: [on_focus, on_blur],
        }
    }

    pub(crate) fn shows_caret(&self, window: &Window) -> bool {
        !self.is_caret_hidden
            && self.focus_handle.is_focused(window)
            && window.is_window_active()
            && !self.buffer.has_selection()
    }
}

/// Keyboard, clipboard, undo, and mouse behavior shared by the single-line and multi-line fields.
pub(crate) trait TextField: EntityInputHandler {
    fn core(&self) -> &FieldCore;
    fn core_mut(&mut self) -> &mut FieldCore;

    /// The caret position nearest to a window position.
    fn caret_offset_at(&self, position: Point<Pixels>) -> usize;

    /// The start of the character under a window position.
    fn character_offset_at(&self, position: Point<Pixels>) -> usize;

    fn is_outside_viewport(&self, position: Point<Pixels>) -> bool;

    fn on_text_changed(&mut self, window: &mut Window, cx: &mut Context<Self>);

    fn on_selection_changed(&mut self, _window: &mut Window, _cx: &mut Context<Self>) {}

    fn normalize_pasted(&self, text: &str) -> String;

    fn is_masked(&self) -> bool {
        false
    }

    fn motion_target(&self, motion: TextMotion, extend: bool) -> usize {
        self.core().buffer.motion_target(motion, extend)
    }

    /// Runs after `motion` moved the caret, for state that depends on how it got there.
    fn after_motion(&mut self, _motion: TextMotion) {}

    fn restart_blink(&mut self, cx: &mut Context<Self>) {
        self.core_mut().is_caret_hidden = false;
        self.core_mut().blink = Some(cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(CARET_BLINK_INTERVAL).await;
                let toggled = this.update(cx, |this, cx| {
                    this.core_mut().is_caret_hidden = !this.core().is_caret_hidden;
                    cx.notify();
                });
                if toggled.is_err() {
                    break;
                }
            }
        }));
    }

    fn text_changed(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.restart_blink(cx);
        window.notify_text_input_changed(&self.core().focus_handle);
        self.on_text_changed(window, cx);
        cx.notify();
    }

    fn selection_changed(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.restart_blink(cx);
        window.notify_text_selection_changed(&self.core().focus_handle);
        self.on_selection_changed(window, cx);
        cx.notify();
    }

    fn commit_preedit(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if !self.core_mut().buffer.commit_preedit() {
            return false;
        }
        discard_macos_marked_text();
        self.text_changed(window, cx);
        true
    }

    /// While the input method composes, editing keys belong to it.
    fn defers_to_ime(&self, cx: &mut Context<Self>) -> bool {
        let defers = self.core().buffer.should_defer_key_to_ime();
        if defers {
            cx.propagate();
        }
        defers
    }

    fn resolve_motion(&self, motion: TextMotion) -> TextMotion {
        match motion {
            TextMotion::PreviousWord if self.is_masked() => TextMotion::DocumentStart,
            TextMotion::NextWord if self.is_masked() => TextMotion::DocumentEnd,
            motion => motion,
        }
    }

    fn move_caret(
        &mut self,
        motion: TextMotion,
        extend: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.defers_to_ime(cx) {
            return;
        }
        let motion = self.resolve_motion(motion);
        let target = self.motion_target(motion, extend);
        self.core_mut().buffer.move_to(target, extend);
        self.selection_changed(window, cx);
        self.after_motion(motion);
    }

    fn delete(&mut self, motion: TextMotion, window: &mut Window, cx: &mut Context<Self>) {
        if self.defers_to_ime(cx) {
            return;
        }
        let motion = self.resolve_motion(motion);
        let target = self.motion_target(motion, true);
        if self.core_mut().buffer.delete_to(target, motion) {
            self.text_changed(window, cx);
        }
    }

    fn undo(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.commit_preedit(window, cx);
        if self.core_mut().buffer.undo() {
            self.text_changed(window, cx);
        }
    }

    fn redo(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.commit_preedit(window, cx);
        if self.core_mut().buffer.redo() {
            self.text_changed(window, cx);
        }
    }

    fn select_all(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.commit_preedit(window, cx);
        let end = self.core().buffer.text().len();
        self.core_mut().buffer.set_selected_range_utf8(0..end);
        self.selection_changed(window, cx);
    }

    fn copy(&mut self, cx: &mut Context<Self>) -> bool {
        let buffer = &self.core().buffer;
        if self.is_masked() || !buffer.has_selection() {
            return false;
        }
        let selected = buffer.selected_text().to_string();
        cx.write_to_clipboard(ClipboardItem::new_string(selected));
        true
    }

    fn cut(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.commit_preedit(window, cx);
        if self.copy(cx) {
            self.core_mut().buffer.insert_as_one_edit("");
            self.text_changed(window, cx);
        }
    }

    fn paste_from_clipboard(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(text) = cx.read_from_clipboard().and_then(|item| item.text()) {
            self.paste_text(&text, window, cx);
        }
    }

    fn paste_text(&mut self, text: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.commit_preedit(window, cx);
        let normalized = self.normalize_pasted(text);
        if normalized.is_empty() {
            return;
        }
        self.core_mut().buffer.insert_as_one_edit(&normalized);
        self.text_changed(window, cx);
    }

    fn begin_selection(
        &mut self,
        event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.commit_preedit(window, cx);
        self.core().focus_handle.clone().focus(window, cx);
        let unit = match event.click_count {
            0 | 1 => SelectionUnit::Character,
            2 => SelectionUnit::Word,
            _ => SelectionUnit::Line,
        };
        let pressed = unit_range_at(self, unit, event.position);
        let buffer = &mut self.core_mut().buffer;
        let anchor = if event.modifiers.shift {
            buffer.anchor_offset()..buffer.anchor_offset()
        } else {
            pressed.clone()
        };
        buffer.select_through(anchor.clone(), pressed);
        self.core_mut().drag = Some(SelectionDrag {
            unit,
            anchor,
            pointer: event.position,
            autoscroll: None,
        });
        self.selection_changed(window, cx);
    }

    fn drag_selection_to(
        &mut self,
        position: Point<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(drag) = &self.core().drag else {
            return;
        };
        let (unit, anchor) = (drag.unit, drag.anchor.clone());
        let head = unit_range_at(self, unit, position);
        self.core_mut().buffer.select_through(anchor, head);
        let is_outside = self.is_outside_viewport(position);
        if let Some(drag) = &mut self.core_mut().drag {
            drag.pointer = position;
            match (is_outside, drag.autoscroll.is_some()) {
                (true, false) => drag.autoscroll = Some(keep_scrolling(window, cx)),
                (false, true) => drag.autoscroll = None,
                _ => {}
            }
        }
        self.selection_changed(window, cx);
    }

    fn end_selection(&mut self) {
        self.core_mut().drag = None;
    }

    /// Opens Cut, Copy, and Paste. A press outside the selection moves it to the word pressed.
    fn open_field_menu(
        &mut self,
        event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        cx.stop_propagation();
        window.prevent_default();
        self.commit_preedit(window, cx);
        self.core().focus_handle.clone().focus(window, cx);
        let pressed = self.character_offset_at(event.position);
        let selected = self.core().buffer.selected_range_utf8();
        if !selected.contains(&pressed) {
            let word = unit_range_at(self, SelectionUnit::Word, event.position);
            self.core_mut().buffer.set_selected_range_utf8(word);
            self.selection_changed(window, cx);
        }
        self.core_mut().menu_position = Some(event.position);
        cx.notify();
    }

    fn close_field_menu(&mut self, cx: &mut Context<Self>) -> bool {
        let was_open = self.core_mut().menu_position.take().is_some();
        if was_open {
            cx.notify();
        }
        was_open
    }
}

type FieldCommand<F> = fn(&mut F, &mut Window, &mut Context<F>);

/// The open Cut, Copy, and Paste menu, over a clear layer that closes it.
pub(crate) fn render_field_menu<F: TextField>(
    field: &F,
    window: &Window,
    cx: &mut Context<F>,
) -> Option<AnyElement> {
    let position = field.core().menu_position?;
    let can_copy = field.core().buffer.has_selection() && !field.is_masked();
    let has_text = !field.core().buffer.is_empty();
    let commands: [(&str, &str, bool, FieldCommand<F>); 4] = [
        ("Cut", "⌘X", can_copy, |field, window, cx| {
            field.cut(window, cx)
        }),
        ("Copy", "⌘C", can_copy, |field, _, cx| {
            field.copy(cx);
        }),
        ("Paste", "⌘V", true, |field, window, cx| {
            field.paste_from_clipboard(window, cx)
        }),
        ("Select All", "⌘A", has_text, |field, window, cx| {
            field.select_all(window, cx)
        }),
    ];
    let entries = commands
        .into_iter()
        .map(|(label, keys, is_enabled, run)| {
            MenuEntry::item(
                MenuEntryItem::new(label, label)
                    .shortcut(keys)
                    .disabled(!is_enabled)
                    .on_click(cx.listener(move |field, _: &ClickEvent, window, cx| {
                        field.close_field_menu(cx);
                        run(field, window, cx);
                    })),
            )
        })
        .collect();
    let close = |field: &mut F, _: &MouseDownEvent, window: &mut Window, cx: &mut Context<F>| {
        cx.stop_propagation();
        window.prevent_default();
        field.close_field_menu(cx);
    };
    let viewport = window.viewport_size();
    let scrim = div()
        .w(viewport.width)
        .h(viewport.height)
        .occlude()
        .on_mouse_down(MouseButton::Left, cx.listener(close))
        .on_mouse_down(MouseButton::Right, cx.listener(close));
    let layer = div().absolute().child(
        deferred(anchored().position(point(px(0.0), px(0.0))).child(scrim))
            .with_priority(FIELD_MENU_SCRIM_LAYER),
    );
    let menu = ContextMenu::new(entries)
        .width(FIELD_MENU_WIDTH)
        .dense(true)
        .at(position);
    Some(layer.child(menu).into_any_element())
}

fn unit_range_at<F: TextField>(
    field: &F,
    unit: SelectionUnit,
    position: Point<Pixels>,
) -> Range<usize> {
    let buffer = &field.core().buffer;
    match unit {
        SelectionUnit::Character => {
            let caret = field.caret_offset_at(position);
            caret..caret
        }
        SelectionUnit::Word if !field.is_masked() => {
            buffer.word_range_at(field.character_offset_at(position))
        }
        SelectionUnit::Word | SelectionUnit::Line => {
            buffer.line_range_at(field.character_offset_at(position))
        }
    }
}

/// Holding the pointer still past the edge keeps the selection growing, as in AppKit.
fn keep_scrolling<F: TextField>(window: &mut Window, cx: &mut Context<F>) -> Task<()> {
    cx.spawn_in(window, async move |this, cx| {
        loop {
            cx.background_executor().timer(DRAG_SCROLL_INTERVAL).await;
            let is_dragging = this.update_in(cx, |this, window, cx| {
                let pointer = this.core().drag.as_ref().map(|drag| drag.pointer);
                if let Some(pointer) = pointer {
                    this.drag_selection_to(pointer, window, cx);
                }
                pointer.is_some()
            });
            if !is_dragging.unwrap_or(false) {
                break;
            }
        }
    })
}

/// Follows a selection drag anywhere in the window, not only over the field.
pub(crate) fn track_selection_drag<F: TextField>(field: &Entity<F>, window: &mut Window, cx: &App) {
    if field.read(cx).core().drag.is_none() {
        return;
    }
    window.on_mouse_event({
        let field = field.clone();
        move |event: &MouseMoveEvent, phase, window, cx| {
            if phase != DispatchPhase::Capture {
                return;
            }
            field.update(cx, |field, cx| {
                if event.pressed_button == Some(MouseButton::Left) {
                    field.drag_selection_to(event.position, window, cx);
                } else {
                    field.end_selection();
                }
            });
        }
    });
    window.on_mouse_event({
        let field = field.clone();
        move |_: &MouseUpEvent, phase, _, cx| {
            if phase == DispatchPhase::Capture {
                field.update(cx, |field, _| field.end_selection());
            }
        }
    });
}

pub(crate) fn on_input<F: TextField, E: InteractiveElement, A: Action>(
    element: E,
    cx: &mut Context<F>,
    run: impl Fn(&mut F, &mut Window, &mut Context<F>) + 'static,
) -> E {
    element.on_action(cx.listener(move |this, _: &A, window, cx| run(this, window, cx)))
}

macro_rules! bind_input {
    ($element:expr, $cx:expr, $($action:ty => $run:expr),+ $(,)?) => {{
        let element = $element;
        $(let element = $crate::text_editing::on_input::<_, _, $action>(element, $cx, $run);)+
        element
    }};
}
pub(crate) use bind_input;

pub(crate) fn with_field_actions<F: TextField, E: InteractiveElement>(
    element: E,
    cx: &mut Context<F>,
) -> E {
    use TextMotion::*;
    bind_input!(element, cx,
        InputBackspace => |this: &mut F, window, cx| this.delete(PreviousGrapheme, window, cx),
        InputDelete => |this: &mut F, window, cx| this.delete(NextGrapheme, window, cx),
        InputDeleteWordLeft => |this: &mut F, window, cx| this.delete(PreviousWord, window, cx),
        InputDeleteWordRight => |this: &mut F, window, cx| this.delete(NextWord, window, cx),
        InputDeleteToLineStart => |this: &mut F, window, cx| {
            this.commit_preedit(window, cx);
            this.delete(LineStart, window, cx);
        },
        InputDeleteToLineEnd => |this: &mut F, window, cx| {
            this.commit_preedit(window, cx);
            this.delete(LineEnd, window, cx);
        },
        InputLeft => |this: &mut F, window, cx| this.move_caret(PreviousGrapheme, false, window, cx),
        InputRight => |this: &mut F, window, cx| this.move_caret(NextGrapheme, false, window, cx),
        InputSelectLeft => |this: &mut F, window, cx| this.move_caret(PreviousGrapheme, true, window, cx),
        InputSelectRight => |this: &mut F, window, cx| this.move_caret(NextGrapheme, true, window, cx),
        InputWordLeft => |this: &mut F, window, cx| this.move_caret(PreviousWord, false, window, cx),
        InputWordRight => |this: &mut F, window, cx| this.move_caret(NextWord, false, window, cx),
        InputSelectWordLeft => |this: &mut F, window, cx| this.move_caret(PreviousWord, true, window, cx),
        InputSelectWordRight => |this: &mut F, window, cx| this.move_caret(NextWord, true, window, cx),
        InputHome => |this: &mut F, window, cx| this.move_caret(LineStart, false, window, cx),
        InputEnd => |this: &mut F, window, cx| this.move_caret(LineEnd, false, window, cx),
        InputSelectHome => |this: &mut F, window, cx| this.move_caret(LineStart, true, window, cx),
        InputSelectEnd => |this: &mut F, window, cx| this.move_caret(LineEnd, true, window, cx),
        InputDocumentStart => |this: &mut F, window, cx| this.move_caret(DocumentStart, false, window, cx),
        InputDocumentEnd => |this: &mut F, window, cx| this.move_caret(DocumentEnd, false, window, cx),
        InputSelectDocumentStart => |this: &mut F, window, cx| this.move_caret(DocumentStart, true, window, cx),
        InputSelectDocumentEnd => |this: &mut F, window, cx| this.move_caret(DocumentEnd, true, window, cx),
        InputSelectAll => |this: &mut F, window, cx| this.select_all(window, cx),
        InputCopy => |this: &mut F, _, cx| { this.copy(cx); },
        InputCut => |this: &mut F, window, cx| this.cut(window, cx),
        InputPaste => |this: &mut F, window, cx| this.paste_from_clipboard(window, cx),
        InputUndo => |this: &mut F, window, cx| this.undo(window, cx),
        UndoLastAction => |this: &mut F, window, cx| this.undo(window, cx),
        InputRedo => |this: &mut F, window, cx| this.redo(window, cx),
        InputShowCharacterPalette => |_: &mut F, window: &mut Window, _| window.show_character_palette(),
    )
}

/// The character that covers `x`, limited to one visual row.
pub(crate) fn character_at_x(
    layout: &LineLayout,
    text: &str,
    row: Range<usize>,
    x: Pixels,
) -> Range<usize> {
    grapheme_range_at(text, row, layout.index_for_x(x).unwrap_or(layout.len))
}

/// The caret position nearest to `x`, limited to one visual row.
pub(crate) fn caret_at_x(layout: &LineLayout, text: &str, row: Range<usize>, x: Pixels) -> usize {
    let under = character_at_x(layout, text, row, x);
    let left = layout.x_for_index(under.start);
    let right = if under.end >= layout.len {
        layout.width
    } else {
        layout.x_for_index(under.end)
    };
    if x - left < right - x {
        under.start
    } else {
        under.end
    }
}

/// Splits `base` so the marked (uncommitted) part of the text is underlined.
pub(crate) fn runs_with_preedit(base: TextRun, marked: Option<Range<usize>>) -> Vec<TextRun> {
    let len = base.len;
    let Some(marked) = marked.filter(|marked| marked.end <= len) else {
        return vec![base];
    };
    let underline = UnderlineStyle {
        color: Some(base.color),
        thickness: px(1.5),
        wavy: false,
    };
    [
        TextRun {
            len: marked.start,
            ..base.clone()
        },
        TextRun {
            len: marked.end - marked.start,
            underline: Some(underline),
            ..base.clone()
        },
        TextRun {
            len: len - marked.end,
            ..base
        },
    ]
    .into_iter()
    .filter(|run| run.len > 0)
    .collect()
}

pub(crate) fn is_beside(bounds: Bounds<Pixels>, position: Point<Pixels>) -> bool {
    position.x < bounds.left() || position.x > bounds.right()
}

/// Tells AppKit to forget its composition. Otherwise the syllable it still holds lands in
/// whichever field gets focus next.
pub(crate) fn discard_macos_marked_text() {
    #[cfg(target_os = "macos")]
    {
        if let Some(mtm) = objc2::MainThreadMarker::new()
            && let Some(input_ctx) = objc2_app_kit::NSTextInputContext::currentInputContext(mtm)
        {
            input_ctx.discardMarkedText();
        }
    }
}
