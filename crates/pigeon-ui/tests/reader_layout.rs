//! How the built-in reader lays out tables, buttons, addresses and blocked images.

mod support;

use gpui::{
    Bounds, Entity, Modifiers, MouseButton, Pixels, TestAppContext, VisualTestContext, point, px,
    size,
};
use pigeon_ui::PigeonWorkspace;
use pigeon_ui::webview::supports_embedded_webview;
use support::{Letter, Mailbox, open_workspace, prefer_simplified_text};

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
    let backend = mailbox.backend(cx);
    prefer_simplified_text(cx);
    let (workspace, cx) = open_workspace(backend, cx);
    cx.simulate_resize(size(px(1200.0), px(900.0)));
    cx.run_until_parked();
    Reader {
        _mailbox: mailbox,
        workspace,
        cx,
    }
}

impl Reader<'_> {
    fn find(&mut self, selector: &'static str) -> Option<Bounds<Pixels>> {
        self.cx.debug_bounds(selector)
    }

    fn bounds(&mut self, selector: &'static str) -> Bounds<Pixels> {
        self.find(selector).expect(selector)
    }
}

const DETAILS: &str = "<table><tr><td>When</td><td>Thursday Dec 31, 2026 at 2pm</td></tr>\
     <tr><td>Location</td><td>Seoul HQ</td></tr></table>";

#[gpui::test]
async fn names_and_values_line_up_in_two_columns(cx: &mut TestAppContext) {
    let mut reader = open_message(DETAILS, cx);
    let labels = [
        reader.bounds("detail-label-0"),
        reader.bounds("detail-label-1"),
    ];
    let values = [
        reader.bounds("detail-value-0"),
        reader.bounds("detail-value-1"),
    ];
    assert!((px(100.0)..=px(130.0)).contains(&labels[0].size.width));
    assert_eq!(labels[0].left(), labels[1].left());
    assert_eq!(values[0].left(), values[1].left());
    assert_eq!(labels[0].top(), values[0].top());
    assert!(labels[1].top() >= values[0].bottom());
    assert!(reader.find("body-table").is_none(), "no grid lines");
}

#[gpui::test]
async fn an_empty_column_takes_no_room_and_words_stay_whole(cx: &mut TestAppContext) {
    let long = "Needs a bigger disk before the end of January, or the nightly rebuild will fail";
    let html = format!(
        "<table><tr><th>Service</th><th></th><th>Owner</th><th>Cost</th><th>Notes</th></tr>\
         <tr><td>gateway</td><td></td><td>Alice</td><td>$1,204</td><td>{long}</td></tr></table>"
    );
    let mut reader = open_message(&html, cx);
    let table = reader.bounds("body-table");
    let cells = [
        "table-cell-0",
        "table-cell-1",
        "table-cell-2",
        "table-cell-3",
    ]
    .map(|cell| reader.bounds(cell));
    assert!(
        reader.find("table-cell-4").is_none(),
        "four columns are left"
    );
    assert!((cells[3].right() - table.right()).abs() <= px(1.5));
    assert!(cells[3].size.width > cells[1].size.width);
    let letter = px(noon::TypeScale::SM * 0.6);
    let padding = px(24.0);
    assert!(cells[1].size.width - padding >= letter * 5.0, "Owner");
    assert!(cells[2].size.width - padding >= letter * 6.0, "$1,204");
}

#[gpui::test]
async fn buttons_in_a_row_share_a_line_until_it_is_full(cx: &mut TestAppContext) {
    let button = |label: &str, path: &str| {
        format!(
            "<td><a style=\"background:#1a73e8;color:#fff;padding:8px 16px\" \
             href=\"https://calendar.example.com/{path}\">{label}</a></td>"
        )
    };
    let html = format!(
        "<p>Going?</p><table><tr>{}{}{}</tr></table>",
        button("Yes", "yes"),
        button("No", "no"),
        button("Maybe", "maybe")
    );
    let mut reader = open_message(&html, cx);
    let buttons = ["body-button-0", "body-button-1", "body-button-2"].map(|id| reader.bounds(id));
    assert_eq!(buttons[0].top(), buttons[1].top());
    assert_eq!(buttons[1].top(), buttons[2].top());
    assert!(buttons[0].right() < buttons[1].left() && buttons[1].right() < buttons[2].left());
    reader
        .cx
        .simulate_click(buttons[1].center(), Modifiers::none());
    assert_eq!(
        reader.cx.cx.opened_url().as_deref(),
        Some("https://calendar.example.com/no")
    );
}

#[gpui::test]
async fn a_long_address_is_short_on_screen_and_whole_when_opened(cx: &mut TestAppContext) {
    let address = format!("https://meet.google.com/abc-defg-hij?hs={}", "7".repeat(80));
    let mut reader = open_message(&format!("<p>{address}</p>"), cx);
    let text = reader.bounds("body-text-0");
    assert!(text.size.height < px(30.0), "it fits on one line");
    let link = text.origin + point(px(12.0), px(8.0));
    reader.cx.simulate_click(link, Modifiers::none());
    assert_eq!(reader.cx.cx.opened_url(), Some(address.clone()));

    let start = text.origin + point(px(1.0), px(8.0));
    let end = point(text.right() - px(1.0), start.y);
    reader
        .cx
        .simulate_mouse_down(start, MouseButton::Left, Modifiers::none());
    reader
        .cx
        .simulate_mouse_move(end, MouseButton::Left, Modifiers::none());
    reader
        .cx
        .simulate_mouse_up(end, MouseButton::Left, Modifiers::none());
    reader.cx.simulate_keystrokes("secondary-c");
    let copied = reader.cx.read_from_clipboard().and_then(|item| item.text());
    assert_eq!(copied, Some(address), "a copy is never cut short");
}

#[gpui::test]
async fn small_blocked_images_leave_no_empty_boxes(cx: &mut TestAppContext) {
    let mut reader = open_message(
        "<p>Hello</p><p><img src=\"https://cdn.example.com/a.png\" width=\"24\" height=\"24\">\
         <img src=\"https://cdn.example.com/b.png\" width=\"20\" height=\"20\" alt=\"Twitter\"></p>",
        cx,
    );
    assert!(reader.find("body-image-placeholder").is_none());
    let named = reader.bounds("body-small-image");
    assert!(named.size.height <= px(24.0), "its name stays, in one line");

    let mut reader = open_message(
        "<p><img src=\"https://cdn.example.com/chart.png\" width=\"560\" height=\"200\"></p>",
        reader.cx,
    );
    assert!(reader.find("body-image-placeholder").is_some());
}

#[gpui::test]
async fn a_complex_design_opens_in_the_reader_and_html_only_on_request(cx: &mut TestAppContext) {
    let nested = "<table><tr><td>".repeat(8) + "Deep" + &"</td></tr></table>".repeat(8);
    let html = format!("<html><body>{nested}<p>Read me</p></body></html>");
    let mut reader = open_message(&html, cx);
    let wants_html = reader.workspace.read_with(reader.cx, |ws, _| {
        let detail = ws.selected_detail().expect("open conversation");
        detail.messages[0].ast.requires_webview_fallback
    });
    assert!(
        wants_html,
        "the message is one of those that used to switch"
    );
    assert!(reader.find("body-text-0").is_some(), "the reader shows it");
    assert!(reader.find("reader-page-header").is_none());

    reader.cx.simulate_keystrokes("secondary-shift-o");
    reader.cx.run_until_parked();
    let has_page = supports_embedded_webview();
    assert_eq!(reader.find("body-text-0").is_none(), has_page);
    assert_eq!(reader.find("reader-page-header").is_some(), has_page);
}
