//! Choosing a signature in the Composer, and what recipients and restored drafts get.

mod support;

use std::sync::Arc;
use std::time::Duration;

use gpui::{Entity, Modifiers, TestAppContext, VisualTestContext};
use pigeon_core::mime::{ParsedMimeMessage, parse_mime_message};
use pigeon_core::model::SignatureTemplate;
use pigeon_ui::composer::{AUTOSAVE_DELAY, Composer};
use pigeon_ui::{InMemoryDemoBackend, LaunchOptions, MailUiBackend, PigeonWorkspace};

const WORK_HTML: &str = "<p><b>Min Kim</b><br><a href=\"https://acme.dev\">acme.dev</a></p>";

struct App<'a> {
    backend: Arc<InMemoryDemoBackend>,
    cx: &'a mut VisualTestContext,
}

/// The first account signs new mail with an HTML signature, and the second one in plain text.
fn open(cx: &mut TestAppContext) -> App<'_> {
    cx.update(|cx| pigeon_ui::register_ui(cx).expect("register Pigeon UI"));
    let backend = Arc::new(InMemoryDemoBackend::seeded());
    let add = |template| {
        let saved = backend.upsert_signature_template(template);
        saved.expect("save a signature").id
    };
    let work = add(SignatureTemplate::new("Work", WORK_HTML, true));
    let short = add(SignatureTemplate::new("Short", "Min", false));
    let accounts = backend.accounts();
    for (account, template) in [(&accounts[0], work), (&accounts[1], short)] {
        backend
            .set_account_default_signatures(account.id, Some(template), None)
            .expect("choose a default");
    }
    let ui_backend = backend.clone();
    let (_, cx) = cx.add_window_view(|window, cx| {
        PigeonWorkspace::new(ui_backend, LaunchOptions::default(), window, cx)
    });
    cx.run_until_parked();
    App { backend, cx }
}

impl App<'_> {
    fn front(&mut self) -> VisualTestContext {
        support::front(self.cx)
    }

    fn write(&mut self, subject: &str, text: &str) {
        self.front().simulate_keystrokes("secondary-n");
        self.front().simulate_input("minji@example.com");
        self.front().simulate_keystrokes("tab");
        self.front().simulate_input(subject);
        self.front().simulate_keystrokes("tab");
        self.front().simulate_input(text);
    }

    fn composer(&mut self) -> Entity<Composer> {
        support::composer(self.cx).expect("composer open")
    }

    fn body(&mut self) -> String {
        self.composer()
            .read_with(self.cx, |composer, cx| composer.body_text(cx))
    }

    fn signature(&mut self) -> Option<String> {
        self.composer().read_with(self.cx, |composer, _| {
            composer.signature_name().map(str::to_string)
        })
    }

    fn click(&mut self, selector: &'static str) {
        let mut front = self.front();
        let bounds = front.debug_bounds(selector).expect(selector);
        front.simulate_click(bounds.center(), Modifiers::none());
        self.wait(Duration::from_millis(200));
    }

    /// Picks from the signature menu, which starts with "No signature".
    fn pick(&mut self, choice: &'static str) {
        self.click("composer-signature");
        self.click(choice);
    }

    fn shows_html_signature(&mut self) -> bool {
        self.front()
            .debug_bounds("composer-signature-preview")
            .is_some()
    }

    fn wait(&mut self, duration: Duration) {
        self.cx.executor().advance_clock(duration);
        self.cx.update(|window, _| window.refresh());
        self.cx.run_until_parked();
    }

    fn sent(&mut self) -> ParsedMimeMessage {
        self.front().simulate_keystrokes("secondary-enter");
        self.backend.flush_all_holds_on_quit().expect("send now");
        let messages = self.backend.sent_messages();
        let raw = &messages.last().expect("a sent message").raw_rfc5322;
        parse_mime_message(raw).expect("valid MIME")
    }
}

#[gpui::test]
async fn an_html_signature_reaches_recipients_with_its_format(cx: &mut TestAppContext) {
    let mut app = open(cx);
    app.write("Hello", "See you **tomorrow**");
    assert_eq!(app.signature().as_deref(), Some("Work"));
    assert!(app.shows_html_signature(), "it is shown as it will look");
    assert_eq!(app.body().trim_end(), "See you **tomorrow**");

    let sent = app.sent();
    let html = sent.text_html.expect("an HTML part");
    let message = html.find("<strong>tomorrow</strong>").expect("the message");
    let signature = html.find("<b>Min Kim</b>").expect("the signature");
    assert!(message < signature);
    assert!(html.contains("https://acme.dev"));
    let plain = sent.text_plain.expect("a plain part");
    assert!(
        plain.contains("Min Kim") && !plain.contains("<b>"),
        "{plain}"
    );
}

#[gpui::test]
async fn the_menu_replaces_the_signature_and_keeps_the_message(cx: &mut TestAppContext) {
    let mut app = open(cx);
    app.write("Hello", "Thanks for the notes.");
    app.pick("composer-signature-2");
    assert_eq!(app.signature().as_deref(), Some("Short"));
    assert!(!app.shows_html_signature());
    let body = app.body();
    assert!(body.starts_with("Thanks for the notes."), "{body}");
    assert!(body.trim_end().ends_with("Min"), "{body}");

    app.pick("composer-signature-0");
    assert_eq!(app.signature(), None);
    assert_eq!(app.body().trim_end(), "Thanks for the notes.");

    app.pick("composer-signature-1");
    assert!(app.shows_html_signature());
    assert_eq!(app.body().trim_end(), "Thanks for the notes.");
}

#[gpui::test]
async fn another_sender_brings_its_signature_unless_one_was_chosen(cx: &mut TestAppContext) {
    let mut app = open(cx);
    app.write("Hello", "Hi");
    app.click("composer-from");
    app.front().simulate_keystrokes("down enter");
    assert_eq!(app.signature().as_deref(), Some("Short"));
    assert!(app.body().trim_end().ends_with("Min"));

    app.pick("composer-signature-1");
    app.click("composer-from");
    app.front().simulate_keystrokes("up enter");
    app.click("composer-from");
    app.front().simulate_keystrokes("down enter");
    assert_eq!(
        app.signature().as_deref(),
        Some("Work"),
        "the user's own choice stays"
    );
}

#[gpui::test]
async fn a_reopened_draft_has_its_html_signature_once(cx: &mut TestAppContext) {
    let mut app = open(cx);
    app.write("Unfinished", "Half a thought");
    app.wait(AUTOSAVE_DELAY);
    app.front().simulate_keystrokes("escape");
    app.cx.run_until_parked();
    app.click("folder-Drafts");
    app.front().simulate_keystrokes("enter");
    app.wait(Duration::from_millis(200));
    assert_eq!(app.signature().as_deref(), Some("Work"));
    assert_eq!(app.body().trim_end(), "Half a thought");
    let html = app.sent().text_html.expect("an HTML part");
    assert_eq!(html.matches("Min Kim").count(), 1, "{html}");
}
