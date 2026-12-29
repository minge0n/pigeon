mod support;

use gpui::{
    Bounds, Entity, Modifiers, MouseButton, MouseDownEvent, MouseUpEvent, Pixels, Point,
    TestAppContext, VisualTestContext, point, px,
};
use noon::TypeScale;
use pigeon_ui::{PigeonWorkspace, ThreadViewerWindow};
use support::{Letter, Mailbox, only_window, open_workspace, prefer_simplified_text};

/// The test text system draws every letter this wide in message text, and an emoji twice as wide.
const LETTER: f32 = TypeScale::MD * 0.6;

struct Reader<'a> {
    _mailbox: Mailbox,
    workspace: Entity<PigeonWorkspace>,
    cx: &'a mut VisualTestContext,
}

fn open_message<'a>(html: &str, cx: &'a mut TestAppContext) -> Reader<'a> {
    let mailbox = Mailbox::open();
    mailbox.deliver(Letter {
        html,
        ..Letter::default()
    });
    mailbox.deliver(Letter {
        subject: "Older",
        sent_at: chrono::Utc::now() - chrono::Duration::hours(1),
        ..Letter::default()
    });
    let backend = mailbox.backend(cx);
    prefer_simplified_text(cx);
    let (workspace, cx) = open_workspace(backend, cx);
    Reader {
        _mailbox: mailbox,
        workspace,
        cx,
    }
}

impl Reader<'_> {
    fn text(&mut self, index: usize) -> Bounds<Pixels> {
        let selector: &'static str = format!("body-text-{index}").leak();
        self.cx.debug_bounds(selector).expect(selector)
    }

    /// The left edge of a letter in the first line of a paragraph.
    fn letter(&mut self, paragraph: usize, letter: usize) -> Point<Pixels> {
        let bounds = self.text(paragraph);
        bounds.origin + point(px(LETTER * letter as f32 + 1.0), px(8.0))
    }

    fn drag(&mut self, from: Point<Pixels>, to: Point<Pixels>) {
        let none = Modifiers::none();
        self.cx.simulate_mouse_down(from, MouseButton::Left, none);
        self.cx.simulate_mouse_move(to, MouseButton::Left, none);
        self.cx.simulate_mouse_up(to, MouseButton::Left, none);
    }

    fn click_times(&mut self, position: Point<Pixels>, click_count: usize) {
        for count in 1..=click_count {
            self.cx.simulate_event(MouseDownEvent {
                button: MouseButton::Left,
                position,
                modifiers: Modifiers::none(),
                click_count: count,
                first_mouse: false,
            });
            self.cx.simulate_event(MouseUpEvent {
                button: MouseButton::Left,
                position,
                modifiers: Modifiers::none(),
                click_count: count,
            });
        }
    }

    /// Presses Cmd+C and returns what is on the clipboard.
    fn copied(&mut self) -> Option<String> {
        self.cx
            .write_to_clipboard(gpui::ClipboardItem::new_string(String::new()));
        self.cx.simulate_keystrokes("secondary-c");
        let text = self.cx.read_from_clipboard()?.text()?;
        (!text.is_empty()).then_some(text)
    }
}

#[gpui::test]
async fn a_drag_copies_exactly_what_it_covers(cx: &mut TestAppContext) {
    let mut reader = open_message("<p>Hello brave world</p><p>안녕 세상 끝</p>", cx);
    assert_eq!(reader.copied(), None, "nothing is selected yet");

    let (from, to) = (reader.letter(0, 6), reader.letter(0, 11));
    reader.drag(from, to);
    assert_eq!(reader.copied().as_deref(), Some("brave"));

    let (from, to) = (reader.letter(0, 12), reader.letter(1, 2));
    reader.drag(from, to);
    assert_eq!(reader.copied().as_deref(), Some("world\n\n안녕"));
    reader.drag(to, from);
    assert_eq!(
        reader.copied().as_deref(),
        Some("world\n\n안녕"),
        "a drag up selects the same"
    );

    let far_below = reader.text(1).bottom_right() + point(px(40.0), px(200.0));
    reader.drag(from, far_below);
    assert_eq!(reader.copied().as_deref(), Some("world\n\n안녕 세상 끝"));

    reader.cx.simulate_click(far_below, Modifiers::none());
    assert_eq!(reader.copied(), None, "a click elsewhere drops it");
}

#[gpui::test]
async fn double_and_triple_clicks_take_a_word_and_a_paragraph(cx: &mut TestAppContext) {
    let mut reader = open_message(
        "<p>내일까지 확인했습니다! 감사합니다.</p><p>Second one</p>",
        cx,
    );
    let last_letter_of_word = reader.letter(0, 10) + point(px(LETTER * 0.8), px(0.0));
    reader.click_times(last_letter_of_word, 2);
    assert_eq!(reader.copied().as_deref(), Some("확인했습니다"));

    reader.click_times(last_letter_of_word, 3);
    assert_eq!(
        reader.copied().as_deref(),
        Some("내일까지 확인했습니다! 감사합니다.")
    );
}

#[gpui::test]
async fn emoji_and_joined_letters_are_never_cut(cx: &mut TestAppContext) {
    let mut reader = open_message("<p>a👩‍💻b</p>", cx);
    let bounds = reader.text(0);
    let mut seen = std::collections::BTreeSet::new();
    for step in 0..40 {
        let from = bounds.origin + point(px(1.0), px(8.0));
        reader.drag(from, from + point(px(step as f32 * 3.0), px(0.0)));
        seen.extend(reader.copied());
    }
    let whole: Vec<&str> = seen.iter().map(String::as_str).collect();
    assert_eq!(whole, ["a", "a👩‍💻", "a👩‍💻b"]);
}

#[gpui::test]
async fn shift_click_extends_and_select_all_takes_the_message(cx: &mut TestAppContext) {
    let mut reader = open_message(
        "<p>One two</p><ol><li>first</li><li>second</li></ol>\
         <table><tr><th>Who</th><th>When</th></tr><tr><td>Min</td><td>Now</td></tr></table>\
         <pre><code>let a = 1;\nlet b = 2;</code></pre>",
        cx,
    );
    let start = reader.letter(0, 4);
    reader.cx.simulate_click(start, Modifiers::none());
    let end = reader.letter(1, 5);
    reader.cx.simulate_click(end, Modifiers::shift());
    assert_eq!(reader.copied().as_deref(), Some("two\n\n1. first"));

    reader.cx.simulate_keystrokes("secondary-a");
    assert_eq!(
        reader.copied().as_deref(),
        Some(
            "One two\n\n1. first\n2. second\n\nWho\tWhen\nMin\tNow\n\n\
             let a = 1;\nlet b = 2;"
        )
    );
    assert!(
        !reader
            .workspace
            .read_with(reader.cx, |ws, _| ws.is_multi_selecting()),
        "Select All stays in the text"
    );

    let first_row = reader.cx.debug_bounds("thread-list-pane").expect("list");
    let row = first_row.origin + point(px(120.0), px(80.0));
    reader.cx.simulate_click(row, Modifiers::none());
    assert_eq!(reader.copied(), None);
    reader.cx.simulate_keystrokes("secondary-a");
    assert!(
        reader
            .workspace
            .read_with(reader.cx, |ws, _| ws.is_multi_selecting())
    );
}

#[gpui::test]
async fn links_open_on_a_click_and_not_after_a_drag(cx: &mut TestAppContext) {
    let mut reader = open_message(
        r#"<p><a href="https://acme.dev/spec">the full spec</a></p>"#,
        cx,
    );
    let (from, to) = (reader.letter(0, 1), reader.letter(0, 8));
    reader.drag(from, to);
    assert_eq!(reader.cx.opened_url(), None);
    assert_eq!(reader.copied().as_deref(), Some("he full"));

    reader.cx.simulate_click(from, Modifiers::none());
    assert_eq!(
        reader.cx.opened_url().as_deref(),
        Some("https://acme.dev/spec")
    );
}

#[gpui::test]
async fn shortcuts_and_quotes_work_while_text_is_selected(cx: &mut TestAppContext) {
    let mut reader = open_message(
        "<p>Agreed on all points</p><div class=\"gmail_quote\"><div>Bob wrote:</div>\
         <blockquote><p>Shall we ship?</p></blockquote></div>",
        cx,
    );
    let word = reader.letter(0, 2);
    reader.click_times(word, 2);
    reader.cx.simulate_keystrokes("s");
    assert!(
        reader
            .workspace
            .read_with(reader.cx, |ws, _| ws.threads()[0].is_starred)
    );
    assert_eq!(reader.copied().as_deref(), Some("Agreed"));

    reader.cx.simulate_keystrokes("x");
    assert_eq!(reader.copied(), None, "the text moved, so it is dropped");
    let quoted = reader.letter(2, 1);
    reader.click_times(quoted, 3);
    assert_eq!(reader.copied().as_deref(), Some("Shall we ship?"));

    reader.cx.simulate_keystrokes("escape");
    assert_eq!(reader.copied(), None);
    reader.click_times(quoted, 2);
    reader.cx.simulate_keystrokes("j");
    assert_eq!(reader.copied(), None, "another conversation is open");
}

#[gpui::test]
async fn a_right_click_offers_to_copy_the_word_under_it(cx: &mut TestAppContext) {
    let mut reader = open_message("<p>Copy this please</p>", cx);
    let word = reader.letter(0, 6);
    let none = Modifiers::none();
    reader
        .cx
        .simulate_mouse_down(word, MouseButton::Right, none);
    reader.cx.simulate_mouse_up(word, MouseButton::Right, none);
    let labels = reader
        .workspace
        .read_with(reader.cx, |ws, _| ws.open_menu_labels())
        .expect("a menu");
    assert_eq!(labels, ["Copy", "Select All", "Copy Message Text"]);
    reader.cx.simulate_keystrokes("down enter");
    let copied = reader.cx.read_from_clipboard().and_then(|item| item.text());
    assert_eq!(copied.as_deref(), Some("this"));
}

/// A window with one conversation has no list, so Select All can only mean the text.
#[gpui::test]
async fn select_all_in_a_viewer_takes_the_text_without_a_click_first(cx: &mut TestAppContext) {
    let reader = open_message("<p>One</p><p>Two</p>", cx);
    reader.cx.simulate_keystrokes("secondary-o");
    let (_, mut viewer) = only_window::<ThreadViewerWindow>(reader.cx);
    viewer.simulate_keystrokes("secondary-a secondary-c");
    let copied = viewer.read_from_clipboard().and_then(|item| item.text());
    assert_eq!(copied.as_deref(), Some("One\n\nTwo"));
}
