#[path = "support/keys.rs"]
mod keys;

use gpui::{
    ClipboardItem, Context, Entity, EntityInputHandler, Focusable, IntoElement, Modifiers,
    MouseButton, MouseDownEvent, Pixels, Point, Render, TestAppContext, VisualTestContext, Window,
    div, point, prelude::*, px,
};
use pigeon_ui::multiline_input::MultilineTextInput;
use pigeon_ui::text_input::TextInput;

const FIELD_WIDTH: f32 = 240.0;
const EDITOR_HEIGHT: f32 = 110.0;

struct Fields {
    line: Entity<TextInput>,
    password: Entity<TextInput>,
    editor: Entity<MultilineTextInput>,
}

impl Render for Fields {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div()
            .p(px(40.0))
            .w(px(FIELD_WIDTH + 80.0))
            .flex()
            .flex_col()
            .gap(px(20.0))
            .child(self.line.clone())
            .child(self.password.clone())
            .child(self.editor.clone())
    }
}

struct Harness<'a> {
    line: Entity<TextInput>,
    password: Entity<TextInput>,
    editor: Entity<MultilineTextInput>,
    cx: &'a mut VisualTestContext,
}

fn open_fields(cx: &mut TestAppContext) -> Harness<'_> {
    cx.update(|cx| pigeon_ui::register_ui(cx).expect("register Pigeon UI"));
    let (fields, cx) = cx.add_window_view(|window, cx| Fields {
        line: cx.new(|cx| TextInput::new("Subject", window, cx).with_borderless(true)),
        password: cx.new(|cx| TextInput::new_masked("Password", window, cx).with_borderless(true)),
        editor: cx.new(|cx| {
            let height = px(EDITOR_HEIGHT);
            MultilineTextInput::new("Message", height, height, window, cx)
        }),
    });
    let (line, password, editor) = fields.read_with(cx, |fields, _| {
        (
            fields.line.clone(),
            fields.password.clone(),
            fields.editor.clone(),
        )
    });
    Harness {
        line,
        password,
        editor,
        cx,
    }
}

impl Harness<'_> {
    fn focus_line(&mut self, text: &str) {
        self.line.update_in(self.cx, |input, window, cx| {
            input.set_text(text, window, cx);
            input.focus_handle(cx).focus(window, cx);
        });
        self.cx.run_until_parked();
    }

    fn focus_editor(&mut self, text: &str) {
        self.editor.update_in(self.cx, |input, window, cx| {
            input.set_text(text, window, cx);
            input.focus_handle(cx).focus(window, cx);
        });
        self.cx.run_until_parked();
    }

    fn line_text(&mut self) -> String {
        self.line
            .read_with(self.cx, |input, _| input.text().to_string())
    }

    fn line_selection(&mut self) -> String {
        self.line
            .read_with(self.cx, |input, _| input.selected_text().to_string())
    }

    fn line_caret_at(&mut self, offset: usize) -> Point<Pixels> {
        self.line
            .read_with(self.cx, |input, _| input.caret_position(offset))
            .expect("the field is painted")
    }

    fn editor_text(&mut self) -> String {
        self.editor
            .read_with(self.cx, |input, _| input.text().to_string())
    }

    fn editor_selection(&mut self) -> String {
        self.editor
            .read_with(self.cx, |input, _| input.selected_text().to_string())
    }

    fn editor_caret(&mut self) -> usize {
        self.editor
            .read_with(self.cx, |input, _| input.caret_offset())
    }

    fn editor_caret_at(&mut self, offset: usize) -> Point<Pixels> {
        self.editor
            .read_with(self.cx, |input, _| input.caret_position(offset))
            .expect("the editor is painted")
    }

    fn click(&mut self, position: Point<Pixels>, click_count: usize) {
        self.cx.simulate_event(MouseDownEvent {
            position,
            modifiers: Modifiers::none(),
            button: MouseButton::Left,
            click_count,
            first_mouse: false,
        });
        self.cx
            .simulate_mouse_up(position, MouseButton::Left, Modifiers::none());
    }

    /// Lets a scroll that the last paint asked for reach the screen.
    fn redraw(&mut self) {
        self.cx.update(|window, _| window.refresh());
        self.cx.run_until_parked();
    }

    fn press<const N: usize>(&mut self, keys: [&str; N]) {
        self.cx.simulate_keystrokes(&keys.join(" "));
    }

    fn clipboard(&mut self) -> Option<String> {
        self.cx.read_from_clipboard().and_then(|item| item.text())
    }
}

#[gpui::test]
async fn word_and_line_keys_move_select_and_delete(cx: &mut TestAppContext) {
    let mut app = open_fields(cx);
    app.focus_line("회의 notes for Monday");

    app.press([keys::SELECT_WORD_LEFT, keys::SELECT_WORD_LEFT]);
    assert_eq!(app.line_selection(), "for Monday");
    app.press([keys::WORD_LEFT, keys::WORD_RIGHT]);
    app.cx.simulate_input("!");
    assert_eq!(app.line_text(), "회의 notes! for Monday");

    app.press(["backspace", keys::DELETE_WORD_LEFT]);
    assert_eq!(app.line_text(), "회의  for Monday");
    app.press([keys::DELETE_WORD_RIGHT]);
    assert_eq!(app.line_text(), "회의  Monday");
    app.press([keys::DELETE_TO_LINE_START]);
    assert_eq!(app.line_text(), " Monday");
    app.press([keys::DELETE_TO_LINE_END]);
    assert_eq!(app.line_text(), "");
}

#[gpui::test]
async fn clipboard_keys_flatten_line_breaks_and_never_leak_a_password(cx: &mut TestAppContext) {
    let mut app = open_fields(cx);
    app.focus_line("copy me");
    app.press(["secondary-a secondary-c", keys::LINE_END, "secondary-v"]);
    assert_eq!(app.line_text(), "copy mecopy me");
    app.cx.simulate_keystrokes("secondary-a secondary-x");
    assert_eq!(app.line_text(), "");
    assert_eq!(app.clipboard().as_deref(), Some("copy mecopy me"));

    app.cx
        .write_to_clipboard(ClipboardItem::new_string("first\r\nsecond\r\n".to_string()));
    app.cx.simulate_keystrokes("secondary-v");
    assert_eq!(app.line_text(), "first second");
    app.focus_editor("");
    app.cx.simulate_keystrokes("secondary-v");
    assert_eq!(app.editor_text(), "first\nsecond\n");

    app.password.update_in(app.cx, |input, window, cx| {
        input.set_text("hunter 2", window, cx);
        input.focus_handle(cx).focus(window, cx);
    });
    app.cx
        .simulate_keystrokes("secondary-a secondary-c secondary-x");
    assert_eq!(app.clipboard().as_deref(), Some("first\r\nsecond\r\n"));
    app.press([keys::LINE_END, keys::DELETE_WORD_LEFT]);
    app.password.read_with(app.cx, |input, _| {
        assert_eq!(input.text(), "", "word keys reveal no word edges");
    });
}

#[gpui::test]
async fn hangul_copied_in_finder_pastes_as_whole_syllables(cx: &mut TestAppContext) {
    const FROM_FINDER: &str = "2026\u{1102}\u{1167}\u{11ab}_\u{1109}\u{1161}\u{110b}\u{1165}\u{11b8}\u{1100}\u{1168}\u{1112}\u{116c}\u{11a8}\u{1109}\u{1165}.pdf";
    let mut app = open_fields(cx);
    app.cx
        .write_to_clipboard(ClipboardItem::new_string(format!("{FROM_FINDER}\r\n")));

    app.focus_line("[]");
    app.cx.simulate_keystrokes("left secondary-v");
    assert_eq!(app.line_text(), "[2026년_사업계획서.pdf]");
    let caret = "[2026년_사업계획서.pdf".encode_utf16().count();
    let selected = app
        .line
        .read_with(app.cx, |input, _| input.selected_range_utf16());
    assert_eq!(selected, caret..caret);
    app.cx
        .simulate_keystrokes("backspace backspace backspace backspace backspace");
    app.cx.simulate_input("안");
    assert_eq!(app.line_text(), "[2026년_사업계획안]");

    app.focus_editor("[]");
    app.cx.simulate_keystrokes("right secondary-v");
    assert_eq!(app.editor_text(), "[2026년_사업계획서.pdf\n]");
    assert_eq!(app.editor_caret(), "[2026년_사업계획서.pdf\n".len());
    app.cx
        .simulate_keystrokes("backspace backspace backspace backspace backspace backspace");
    app.cx.simulate_input("안");
    assert_eq!(app.editor_text(), "[2026년_사업계획안]");
}

#[gpui::test]
async fn undo_and_redo_work_from_the_keyboard_and_the_edit_menu(cx: &mut TestAppContext) {
    let mut app = open_fields(cx);
    app.focus_editor("");
    app.cx.simulate_input("first draft");
    app.cx.simulate_keystrokes("enter");
    app.cx.simulate_input("more");
    app.cx.simulate_keystrokes("secondary-z");
    assert_eq!(app.editor_text(), "first draft\n");
    app.cx
        .simulate_keystrokes("secondary-z secondary-z secondary-z");
    assert_eq!(app.editor_text(), "");
    app.cx
        .simulate_keystrokes("secondary-shift-z secondary-shift-z");
    assert_eq!(app.editor_text(), "first draft\n");

    app.cx.dispatch_action(pigeon_ui::actions::UndoLastAction);
    assert_eq!(app.editor_text(), "first ");
    app.cx.dispatch_action(pigeon_ui::actions::InputRedo);
    assert_eq!(app.editor_text(), "first draft\n");
}

#[gpui::test]
async fn hangul_preedit_commits_and_clears_without_ghost_syllables(cx: &mut TestAppContext) {
    let app = open_fields(cx);
    app.line.update_in(app.cx, |input, window, cx| {
        input.focus_handle(cx).focus(window, cx);
        input.set_text("답장 ", window, cx);
        for preedit in ["ㅎ", "하", "한"] {
            input.replace_and_mark_text_in_range(None, preedit, Some(1..1), window, cx);
        }
        assert_eq!(input.text(), "답장 한");
        assert_eq!(input.marked_range_utf16(), Some(3..4));
        assert!(!input.should_allow_chip_tokenization());

        input.replace_text_in_range(None, "한", window, cx);
        input.replace_and_mark_text_in_range(None, "글", Some(1..1), window, cx);
        assert_eq!(input.text(), "답장 한글");
    });
    app.cx.simulate_keystrokes("secondary-a");
    app.line.update_in(app.cx, |input, window, cx| {
        assert_eq!(input.marked_range_utf16(), None, "a command commits it");
        assert_eq!(input.selected_text(), "답장 한글");
        input.replace_and_mark_text_in_range(None, "끝", Some(1..1), window, cx);
        input.clear(window, cx);
        assert_eq!(input.text(), "");
        assert_eq!(input.marked_range_utf16(), None);
        input.replace_text_in_range(None, "새", window, cx);
        assert_eq!(input.text(), "새");
    });
}

#[gpui::test]
async fn clicks_place_the_caret_and_multi_clicks_select(cx: &mut TestAppContext) {
    let mut app = open_fields(cx);
    let text = "안녕 hello world";
    app.focus_line(text);
    for offset in [0, "안".len(), "안녕 he".len(), text.len()] {
        let target = app.line_caret_at(offset);
        app.click(target + point(px(1.0), px(0.0)), 1);
        app.cx.simulate_input("|");
        let expected = format!("{}|{}", &text[..offset], &text[offset..]);
        assert_eq!(app.line_text(), expected);
        app.cx.simulate_keystrokes("secondary-z");
    }

    let inside_hello = app.line_caret_at("안녕 he".len()) + point(px(3.0), px(0.0));
    app.click(inside_hello, 2);
    assert_eq!(app.line_selection(), "hello");
    app.click(inside_hello, 3);
    assert_eq!(app.line_selection(), text);

    app.focus_editor("one two\nthree four");
    let inside_three = app.editor_caret_at("one two\nth".len()) + point(px(2.0), px(0.0));
    app.click(inside_three, 2);
    assert_eq!(app.editor_selection(), "three");
    app.click(inside_three, 3);
    assert_eq!(app.editor_selection(), "three four");
}

#[gpui::test]
async fn dragging_selects_by_the_unit_of_the_first_click(cx: &mut TestAppContext) {
    let mut app = open_fields(cx);
    app.focus_editor("alpha beta gamma");
    let start = app.editor_caret_at("alpha b".len());
    let end = app.editor_caret_at("alpha beta ga".len());

    app.cx
        .simulate_mouse_down(start, MouseButton::Left, Modifiers::none());
    app.cx
        .simulate_mouse_move(end, MouseButton::Left, Modifiers::none());
    assert_eq!(app.editor_selection(), "eta ga");
    app.cx
        .simulate_mouse_up(end, MouseButton::Left, Modifiers::none());
    app.cx.simulate_mouse_move(start, None, Modifiers::none());
    assert_eq!(app.editor_selection(), "eta ga", "the drag is over");

    app.cx.simulate_event(MouseDownEvent {
        position: start + point(px(2.0), px(0.0)),
        modifiers: Modifiers::none(),
        button: MouseButton::Left,
        click_count: 2,
        first_mouse: false,
    });
    app.cx
        .simulate_mouse_move(end, MouseButton::Left, Modifiers::none());
    assert_eq!(app.editor_selection(), "beta gamma");
    let first_word = app.editor_caret_at(1);
    app.cx
        .simulate_mouse_move(first_word, MouseButton::Left, Modifiers::none());
    assert_eq!(app.editor_selection(), "alpha beta");
    app.cx
        .simulate_mouse_up(first_word, MouseButton::Left, Modifiers::none());
}

#[gpui::test]
async fn vertical_keys_keep_the_preferred_column(cx: &mut TestAppContext) {
    let mut app = open_fields(cx);
    let text = "a long line\nshort\nanother long";
    app.focus_editor(text);
    app.press([keys::TEXT_END]);
    app.cx.simulate_keystrokes("up");
    assert_eq!(app.editor_caret(), "a long line\nshort".len());
    app.cx.simulate_keystrokes("down");
    assert_eq!(app.editor_caret(), text.len(), "the column survives");
    app.cx.simulate_keystrokes("up up");
    assert_eq!(app.editor_caret(), "a long line".len());
    app.cx.simulate_keystrokes("up");
    assert_eq!(app.editor_caret(), 0, "up from the first line goes home");
    app.cx.simulate_keystrokes("shift-down shift-down");
    assert_eq!(app.editor_selection(), "a long line\nshort\n");
    app.press([keys::SELECT_TO_TEXT_END]);
    assert_eq!(app.editor_selection(), text);
}

#[gpui::test]
async fn line_keys_stop_at_soft_wraps(cx: &mut TestAppContext) {
    let mut app = open_fields(cx);
    let text = "wrap this sentence over several visual rows please";
    app.focus_editor(text);
    let first_row_end = (0..text.len())
        .find(|offset| {
            let top = app.editor_caret_at(0).y;
            app.editor_caret_at(*offset).y > top
        })
        .expect("the text wraps");

    app.press([keys::LINE_END]);
    assert_eq!(app.editor_caret(), first_row_end);
    app.press([keys::LINE_END]);
    assert_eq!(app.editor_caret(), first_row_end, "it stays on its row");
    app.press([keys::LINE_START]);
    assert_eq!(app.editor_caret(), 0);
    app.press(["down", keys::LINE_START]);
    assert_eq!(app.editor_caret(), first_row_end);
    app.press([keys::SELECT_TO_LINE_END, "backspace"]);
    assert!(app.editor_text().starts_with(&text[..first_row_end]));
    assert!(app.editor_text().len() < text.len());
}

#[gpui::test]
async fn a_long_message_scrolls_to_keep_the_caret_visible(cx: &mut TestAppContext) {
    let mut app = open_fields(cx);
    app.focus_editor("");
    for _ in 0..12 {
        app.cx.simulate_keystrokes("x enter");
    }
    let scrolled = |app: &mut Harness| {
        app.editor
            .read_with(app.cx, |input, _| input.scroll_offset())
    };
    assert!(scrolled(&mut app) > px(0.0));
    app.redraw();
    let caret = app.editor_caret();
    let line = app.editor_caret_at(caret).y;
    app.press([keys::TEXT_START]);
    assert_eq!(scrolled(&mut app), px(0.0));
    app.redraw();
    let first = app.editor_caret_at(0);
    assert!(
        line - first.y < px(EDITOR_HEIGHT),
        "the caret stayed in the box"
    );

    app.click(first, 1);
    app.cx
        .simulate_mouse_down(first, MouseButton::Left, Modifiers::none());
    let below = first + point(px(0.0), px(EDITOR_HEIGHT + 20.0));
    app.cx
        .simulate_mouse_move(below, MouseButton::Left, Modifiers::none());
    for _ in 0..12 {
        app.cx
            .executor()
            .advance_clock(std::time::Duration::from_millis(40));
        app.cx.run_until_parked();
    }
    assert_eq!(app.editor_selection(), app.editor_text());
    app.cx
        .simulate_mouse_up(below, MouseButton::Left, Modifiers::none());
}

#[gpui::test]
async fn a_long_subject_scrolls_sideways_and_clicks_still_land(cx: &mut TestAppContext) {
    let mut app = open_fields(cx);
    let text = "0123456789".repeat(10);
    app.focus_line(&text);
    let left_edge = px(40.0);
    let end = app.line_caret_at(text.len());
    assert!(end.x <= left_edge + px(FIELD_WIDTH), "the caret is in view");
    assert!(
        app.line_caret_at(0).x < left_edge,
        "the start scrolled away"
    );

    let visible = app.line_caret_at(90);
    app.click(visible, 1);
    app.cx.simulate_input("|");
    assert_eq!(app.line_text(), format!("{}|{}", &text[..90], &text[90..]));
    app.press([keys::LINE_START]);
    assert_eq!(app.line_caret_at(0).x, left_edge);
}

#[gpui::test]
async fn a_right_click_opens_an_edit_menu_for_the_word_under_it(cx: &mut TestAppContext) {
    let mut app = open_fields(cx);
    app.focus_line("first second");
    let word = app.line_caret_at(2);
    app.cx
        .simulate_mouse_down(word, MouseButton::Right, Modifiers::none());
    assert_eq!(app.line_selection(), "first");

    let cut = word + point(px(30.0), px(20.0));
    app.cx.simulate_click(cut, Modifiers::none());
    assert_eq!(app.line_text(), " second");
    assert_eq!(app.clipboard().as_deref(), Some("first"));

    let start = app.line_caret_at(0);
    app.cx
        .simulate_mouse_down(start, MouseButton::Right, Modifiers::none());
    app.cx.simulate_keystrokes("escape");
    app.cx.simulate_click(cut, Modifiers::none());
    assert_eq!(app.line_text(), " second", "the menu is closed");
}
