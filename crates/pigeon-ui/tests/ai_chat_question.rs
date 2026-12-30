//! What the user puts into a question for AI Chat besides words.

mod support;

use std::path::PathBuf;

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use gpui::{ClipboardItem, Image, ImageFormat, TestAppContext};
use pigeon_core::model::ThreadId;
use serde_json::json;
use support::ai::{says, uses};
use support::chat::Chat;
use support::{eventually, settle, shows};
use tempfile::TempDir;

/// The conversation that the assistant is told is open.
fn active_thread(chat: &mut Chat) -> Option<String> {
    chat.ask(
        "What is this?",
        [uses("get_workspace_context", json!({})), says("I see.")],
    );
    active_thread_of_last_question(chat)
}

fn active_thread_of_last_question(chat: &Chat) -> Option<String> {
    let context = chat.ai.tool_result("get_workspace_context").expect("asked");
    let subject = context["active_thread"]["subject"].as_str();
    subject.map(str::to_string)
}

fn wait_to_see(chat: &mut Chat, selector: &str) {
    let mut window = chat.cx.clone();
    eventually(&mut chat.cx, selector, |_| {
        shows(&mut window, selector).then_some(())
    });
}

fn choice(thread: ThreadId) -> String {
    format!("ai-chat-mention-{thread}")
}

#[gpui::test]
fn opening_mail_never_puts_it_into_the_chat(cx: &mut TestAppContext) {
    let mut chat = Chat::open(cx);
    assert!(!chat.shows("ai-chat-context") && !chat.shows("ai-chat-mentioned-0"));
    assert_eq!(active_thread(&mut chat), None);
    chat.cx.simulate_keystrokes("escape j");
    let selected = chat
        .workspace
        .read_with(&chat.cx, |it, _| it.selected_thread_id());
    assert_eq!(selected, Some(chat.invoice));
    assert!(!chat.shows("ai-chat-context") && !chat.shows("ai-chat-mentioned-0"));
    chat.cx.simulate_keystrokes("secondary-j secondary-j");
    assert_eq!(active_thread(&mut chat), None);
    assert_eq!(chat.ai.questions(), ["What is this?", "What is this?"]);
}

/// The dates in view are still offered, because nothing of the mail is in them.
#[gpui::test]
fn the_calendar_in_view_can_be_left_out(cx: &mut TestAppContext) {
    let mut chat = Chat::open(cx);
    chat.cx.simulate_keystrokes("escape secondary-2");
    settle(&mut chat.cx);
    assert!(chat.shows("ai-chat-context"));
    chat.click("ai-chat-detach");
    assert!(!chat.shows("ai-chat-context"));
    chat.click("ai-chat-attach");
    assert!(chat.shows("ai-chat-context"));
}

#[gpui::test]
fn an_at_sign_links_a_conversation_to_one_question(cx: &mut TestAppContext) {
    let mut chat = Chat::open(cx);
    let (open, other) = (chat.kickoff, chat.invoice);
    chat.cx.simulate_input("About @");
    wait_to_see(&mut chat, &choice(other));
    let first = chat.cx.debug_bounds(choice(open).leak()).expect("a row");
    let second = chat.cx.debug_bounds(choice(other).leak()).expect("a row");
    assert!(first.top() < second.top(), "the open one comes first");

    chat.cx.simulate_input("invoice");
    let mut window = chat.cx.clone();
    eventually(&mut chat.cx, "only what matches", |_| {
        (!shows(&mut window, &choice(open))).then_some(())
    });
    chat.cx.simulate_keystrokes("enter");
    assert!(chat.shows("ai-chat-mentioned-0 Invoice 7"));
    assert_eq!(chat.field_text(), "About ", "the sign did its work");

    chat.ai.will([
        uses("get_workspace_context", json!({})),
        says("Four hundred."),
    ]);
    chat.type_question("how much is it?");
    chat.wait_for_answer();
    assert_eq!(
        active_thread_of_last_question(&chat).as_deref(),
        Some("Invoice 7")
    );
    let asked = format!("About how much is it?\n\nLinked conversations:\npigeon://thread/{other}");
    assert_eq!(chat.ai.questions(), [asked.as_str()]);
    assert!(chat.shows("ai-chat-question-mention-0-0 Invoice 7"));
    assert!(!chat.shows("ai-chat-mentioned-0 Invoice 7"), "only once");

    chat.ask("And then?", [says("Nothing.")]);
    assert_eq!(chat.ai.questions(), [asked.as_str(), "And then?"]);

    chat.restart();
    assert!(chat.shows("ai-chat-question-mention-0-0 Invoice 7"));
    chat.click("ai-chat-question-mention-0-0 Invoice 7");
    let selected = chat
        .workspace
        .read_with(&chat.cx, |it, _| it.selected_thread_id());
    assert_eq!(selected, Some(other));
}

#[gpui::test]
fn the_button_links_several_and_takes_them_back(cx: &mut TestAppContext) {
    let mut chat = Chat::open(cx);
    let (kickoff, invoice) = (chat.kickoff, chat.invoice);
    for thread in [kickoff, invoice, kickoff] {
        chat.click("ai-chat-mention");
        wait_to_see(&mut chat, &choice(thread));
        chat.click(&choice(thread));
    }
    assert!(chat.shows("ai-chat-mentioned-0 Kickoff"));
    assert!(chat.shows("ai-chat-mentioned-1 Invoice 7"));
    assert!(!chat.shows("ai-chat-mentioned-2 Kickoff"), "each one once");

    chat.click("ai-chat-unmention-0");
    assert!(chat.shows("ai-chat-mentioned-0 Invoice 7"));
    chat.ask("Sum up", [says("Fine.")]);
    let asked = format!("Sum up\n\nLinked conversations:\npigeon://thread/{invoice}");
    assert_eq!(chat.ai.questions(), [asked]);
}

#[gpui::test]
fn an_at_sign_can_also_just_be_text(cx: &mut TestAppContext) {
    let mut chat = Chat::open(cx);
    chat.cx.simulate_input("ana@acme.dev");
    settle(&mut chat.cx);
    assert!(!chat.shows("ai-chat-mentions"), "this is an address");
    chat.cx.simulate_input(" @");
    assert!(chat.shows("ai-chat-mentions"));
    chat.cx.simulate_keystrokes("escape");
    assert!(!chat.shows("ai-chat-mentions"));
    chat.cx.simulate_input("home");
    assert_eq!(chat.field_text(), "ana@acme.dev @home");
    assert!(chat.shows("ai-chat-panel"), "Escape only closed the list");
}

#[gpui::test]
fn a_click_on_mail_closes_the_list_and_takes_the_keyboard(cx: &mut TestAppContext) {
    let mut chat = Chat::open(cx);
    let (kickoff, invoice) = (chat.kickoff, chat.invoice);
    chat.click("ai-chat-mention");
    assert!(chat.shows("ai-chat-mentions"));
    chat.click(&format!("thread-row-{invoice}"));
    assert!(!chat.shows("ai-chat-mentions"));
    chat.cx.simulate_keystrokes("k");
    let selected = chat
        .workspace
        .read_with(&chat.cx, |it, _| it.selected_thread_id());
    assert_eq!(selected, Some(kickoff), "the keys are for the list");
    assert_eq!(chat.field_text(), "");
}

/// Mail must not speak for the user, so its subject is not a part of what the user says.
#[gpui::test]
fn the_subject_of_linked_mail_stays_out_of_the_question(cx: &mut TestAppContext) {
    let mut chat = Chat::open(cx);
    chat.click("ai-chat-mention");
    let invoice = chat.invoice;
    wait_to_see(&mut chat, &choice(invoice));
    chat.click(&choice(invoice));
    chat.ask("Sum up", [says("Fine.")]);
    assert!(!chat.ai.questions()[0].contains("Invoice 7"));
}

fn encoded(format: image::ImageFormat) -> Vec<u8> {
    let mut bytes = std::io::Cursor::new(Vec::new());
    image::DynamicImage::new_rgb8(4, 4)
        .write_to(&mut bytes, format)
        .expect("encode");
    bytes.into_inner()
}

struct Files {
    dir: TempDir,
}

impl Files {
    fn new() -> Self {
        let dir = TempDir::new().expect("tempdir");
        Self { dir }
    }

    fn save(&self, name: &str, bytes: &[u8]) -> PathBuf {
        let path = self.dir.path().join(name);
        std::fs::write(&path, bytes).expect("write");
        path
    }
}

fn attach(chat: &mut Chat, paths: Vec<PathBuf>) {
    chat.click("ai-chat-attach-image");
    chat.cx.simulate_path_prompt_response(|_| Some(paths));
    settle(&mut chat.cx);
}

fn problem(chat: &Chat) -> Option<String> {
    chat.view().read_with(&chat.cx, |it, _| {
        it.image_problem().map(ToString::to_string)
    })
}

#[gpui::test]
fn images_come_from_files_and_the_clipboard(cx: &mut TestAppContext) {
    let mut chat = Chat::open(cx);
    let files = Files::new();
    let paths = [
        ("a.png", image::ImageFormat::Png),
        ("b.jpeg", image::ImageFormat::Jpeg),
        ("c.webp", image::ImageFormat::WebP),
    ]
    .map(|(name, format)| files.save(name, &encoded(format)));
    attach(&mut chat, paths.to_vec());
    for shown in ["ai-chat-image-0 a.png", "ai-chat-image-2 c.webp"] {
        assert!(chat.shows(shown), "{shown}");
    }
    let gif = Image::from_bytes(ImageFormat::Gif, encoded(image::ImageFormat::Gif));
    chat.cx.write_to_clipboard(ClipboardItem::new_image(&gif));
    chat.cx.simulate_keystrokes("secondary-v");
    settle(&mut chat.cx);
    assert!(chat.shows("ai-chat-image-3 Image"));
    assert_eq!(problem(&chat), None);

    attach(&mut chat, vec![paths[0].clone()]);
    assert!(!chat.shows("ai-chat-image-4 a.png"));
    assert!(problem(&chat).expect("a reason").contains('4'));

    chat.click("ai-chat-remove-image-0");
    assert!(chat.shows("ai-chat-image-0 b.jpeg"));
    assert_eq!(problem(&chat), None);
}

#[gpui::test]
fn what_is_no_image_is_refused_with_a_reason(cx: &mut TestAppContext) {
    let mut chat = Chat::open(cx);
    let files = Files::new();
    let svg = b"<svg xmlns=\"http://www.w3.org/2000/svg\"/>".to_vec();
    let huge = [encoded(image::ImageFormat::Png), vec![0; 10 * 1024 * 1024]].concat();
    let broken = encoded(image::ImageFormat::Png)[..30].to_vec();
    for (name, bytes, reason) in [
        ("logo.svg", svg.clone(), "PNG, JPEG, WebP, and GIF"),
        ("logo.png", svg, "PNG, JPEG, WebP, and GIF"),
        ("huge.png", huge, "10 MB"),
        ("broken.png", broken, "can't be read"),
    ] {
        attach(&mut chat, vec![files.save(name, &bytes)]);
        let problem = problem(&chat).expect(name);
        assert!(
            problem.contains(reason) && problem.contains(name),
            "{problem}"
        );
        assert!(chat.shows("ai-chat-image-problem"));
        assert!(!chat.shows(&format!("ai-chat-image-0 {name}")));
    }
}

#[gpui::test]
fn sent_images_stay_with_their_question(cx: &mut TestAppContext) {
    let mut chat = Chat::open(cx);
    let files = Files::new();
    let bytes = encoded(image::ImageFormat::Png);
    let cat = files.save("cat.png", &bytes);
    attach(&mut chat, vec![cat]);
    chat.ai.will([says("A cat.")]);
    chat.type_question("What is this?");
    chat.wait_for_answer();
    assert!(chat.shows("ai-chat-question-image-0-0 cat.png"));
    assert!(
        !chat.shows("ai-chat-image-0 cat.png"),
        "the next one starts empty"
    );
    assert_eq!(chat.answers(), ["A cat."]);

    chat.ask("And its color?", [says("Black.")]);
    assert_eq!(chat.ai.questions(), ["What is this?", "And its color?"]);
    let [(question, image)] = &chat.ai.images()[..] else {
        panic!("one image, not {:?}", chat.ai.images());
    };
    assert_eq!(question, "What is this?");
    assert_eq!(image.filename.as_deref(), Some("cat.png"));
    assert_eq!(image.media_type, "image/png");
    assert_eq!(STANDARD.decode(&image.data_base64).expect("base64"), bytes);
}
