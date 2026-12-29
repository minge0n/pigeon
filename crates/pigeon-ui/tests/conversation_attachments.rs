//! Every file of a conversation in one list, whichever message it came with.

mod support;

use std::path::Path;
use std::sync::{Arc, Mutex};

use chrono::{DateTime, Duration, TimeZone, Utc};
use gpui::{Entity, Modifiers, Pixels, TestAppContext, VisualTestContext, point, px, size};
use pigeon_core::model::ThreadId;
use pigeon_ui::webview::supports_embedded_webview;
use pigeon_ui::{
    MailUiBackend, PigeonWorkspace, QuickLookHost, QuickLookPresenter, StagedAttachmentPreview,
    ThreadViewerWindow,
};
use support::{
    Letter, Mailbox, StoredFile, click, only_window, open_workspace, prefer_simplified_text, shows,
    windows_of,
};
use tempfile::TempDir;

const BUTTON: &str = "conversation-attachments";
const PANEL: &str = "conversation-attachments-panel";

/// Stands in for Quick Look.
#[derive(Default)]
struct Shown(Mutex<Vec<String>>);

impl QuickLookPresenter for Shown {
    fn present_files(&self, files: &[StagedAttachmentPreview], _: usize) -> Result<(), String> {
        let names = files.iter().map(|file| file.nfc_filename.clone());
        self.0.lock().expect("shown").extend(names);
        Ok(())
    }
}

fn hour(hour: u32) -> DateTime<Utc> {
    let at = Utc.with_ymd_and_hms(2025, 3, 4, hour, 5, 0);
    at.single().expect("a time")
}

fn letter(from: &str, sent_at: DateTime<Utc>) -> Letter<'_> {
    Letter {
        from,
        sent_at,
        ..Letter::default()
    }
}

/// Bob sends two files and a logo in the second of three messages.
fn deliver_contract(mailbox: &Mailbox) -> ThreadId {
    let thread_id = mailbox.deliver_conversation(vec![
        letter("Alice", hour(1)),
        letter("Bob", hour(2)),
        letter("Alice", hour(3)),
    ]);
    mailbox.attach_to(
        thread_id,
        1,
        vec![
            StoredFile::downloaded("계약서.pdf", b"contract"),
            StoredFile::downloaded("budget.xltx", b"budget"),
            StoredFile {
                is_inline: true,
                ..StoredFile::downloaded("logo.png", b"logo")
            },
        ],
    );
    thread_id
}

fn open<'a>(
    mailbox: &Mailbox,
    cx: &'a mut TestAppContext,
) -> (Entity<PigeonWorkspace>, &'a mut VisualTestContext) {
    let backend = mailbox.backend(cx);
    let (workspace, cx) = open_workspace(backend, cx);
    cx.simulate_resize(size(px(1200.0), px(900.0)));
    cx.run_until_parked();
    (workspace, cx)
}

fn toasts(workspace: &Entity<PigeonWorkspace>, cx: &mut VisualTestContext) -> Vec<String> {
    cx.run_until_parked();
    workspace.read_with(cx, |it, _| {
        it.toast_messages()
            .iter()
            .map(ToString::to_string)
            .collect()
    })
}

fn save_all_into(folder: &Path, cx: &mut VisualTestContext) {
    click(cx, "save-all-attachments");
    let folder = folder.to_path_buf();
    cx.simulate_path_prompt_response(move |prompt| {
        assert!(prompt.directories && !prompt.files && !prompt.multiple);
        Some(vec![folder])
    });
    cx.run_until_parked();
}

#[gpui::test]
fn the_list_names_each_file_and_the_message_it_came_with(cx: &mut TestAppContext) {
    let mailbox = Mailbox::open();
    deliver_contract(&mailbox);
    let backend = mailbox.backend(cx);
    prefer_simplified_text(cx);
    let (_, cx) = open(&mailbox, cx);
    assert!(shows(cx, "message-1-closed"));
    assert!(!shows(cx, "attachment-chip"), "the files are out of sight");
    assert!(shows(cx, "2 Attachments"), "the logo is not one of them");
    assert!(!shows(cx, PANEL));

    click(cx, BUTTON);
    let sent_at = hour(2).with_timezone(&backend.display_timezone());
    let source = sent_at.format("Bob, %b %-d, %Y · %H:%M").to_string();
    assert!(shows(cx, &source), "{source}");
    for (part, is_there) in [
        ("conversation-attachment-0", true),
        ("conversation-attachment-1", true),
        ("conversation-attachment-2", false),
        ("save-all-attachments", true),
    ] {
        assert_eq!(shows(cx, part), is_there, "{part}");
    }
}

#[gpui::test]
fn the_list_closes_on_escape_a_click_outside_and_a_second_click(cx: &mut TestAppContext) {
    let mailbox = Mailbox::open();
    deliver_contract(&mailbox);
    let (_, cx) = open(&mailbox, cx);
    let close: [fn(&mut VisualTestContext); 3] = [
        |cx| cx.simulate_keystrokes("escape"),
        |cx| cx.simulate_click(point(px(600.0), px(880.0)), Modifiers::none()),
        |cx| click(cx, BUTTON),
    ];
    for close in close {
        click(cx, BUTTON);
        assert!(shows(cx, PANEL));
        close(cx);
        assert!(!shows(cx, PANEL));
    }
}

#[gpui::test]
fn jumping_opens_the_closed_message_and_scrolls_to_it(cx: &mut TestAppContext) {
    let mailbox = Mailbox::open();
    let senders: Vec<_> = (0..14).map(|index| letter("Bob", hour(index))).collect();
    let thread_id = mailbox.deliver_conversation(senders);
    mailbox.attach_to(thread_id, 9, vec![StoredFile::on_server("plan.pdf")]);
    mailbox.backend(cx);
    prefer_simplified_text(cx);
    let (_, cx) = open(&mailbox, cx);
    cx.simulate_resize(size(px(1200.0), px(440.0)));
    let top = |cx: &mut VisualTestContext, part: &'static str| -> Pixels {
        cx.update(|window, _| window.refresh());
        cx.run_until_parked();
        cx.debug_bounds(part).expect(part).top()
    };
    let bar = top(cx, "conversation-bar");
    assert!(top(cx, "message-9-closed") > bar, "it is below the fold");

    click(cx, BUTTON);
    assert!(!shows(cx, "save-all-attachments"), "there is only one file");
    click(cx, "jump-to-message-0");
    assert!(!shows(cx, PANEL));
    let message = top(cx, "message-9-open");
    let subject = top(cx, "reader-subject");
    assert!(
        message > subject && message < bar,
        "{message:?} above {bar:?}"
    );
    assert!(top(cx, "attachment-chip") < bar);
}

#[cfg(target_os = "macos")]
#[gpui::test]
fn jumping_puts_the_message_on_the_page_of_the_original_view(cx: &mut TestAppContext) {
    let mailbox = Mailbox::open();
    deliver_contract(&mailbox);
    let (_, cx) = open(&mailbox, cx);
    assert!(shows(cx, "open-message-row-2"));
    click(cx, BUTTON);
    click(cx, "jump-to-message-0");
    assert!(!shows(cx, PANEL));
    assert!(shows(cx, "open-message-row-1"));
}

#[gpui::test]
fn a_file_in_the_list_opens_and_saves_like_one_below_its_message(cx: &mut TestAppContext) {
    let mailbox = Mailbox::open();
    deliver_contract(&mailbox);
    let (workspace, cx) = open(&mailbox, cx);
    let quick_look = Arc::new(Shown::default());
    cx.update(|_, cx| QuickLookHost::configure(quick_look.clone(), cx));
    click(cx, BUTTON);
    click(cx, "conversation-attachment-1");
    cx.simulate_keystrokes("down enter");
    cx.run_until_parked();
    assert_eq!(
        *quick_look.0.lock().expect("shown"),
        ["budget.xltx", "계약서.pdf"],
        "with the mouse, then with the keyboard"
    );

    let folder = TempDir::new().expect("tempdir");
    let copy = folder.path().join("copy.pdf");
    click(cx, "save-conversation-attachment-0");
    cx.simulate_new_path_selection(|_| Some(copy.clone()));
    assert_eq!(toasts(&workspace, cx), ["Saved \"copy.pdf\""]);
    assert_eq!(std::fs::read(copy).expect("the copy"), b"contract");
    assert!(shows(cx, PANEL), "the next file is one click away");
}

#[gpui::test]
fn saving_all_files_keeps_every_version_and_what_was_there(cx: &mut TestAppContext) {
    let mailbox = Mailbox::open();
    let thread_id =
        mailbox.deliver_conversation(vec![letter("Alice", hour(1)), letter("Bob", hour(2))]);
    let versions: [&[u8]; 2] = [b"first", b"second"];
    for (index, bytes) in versions.into_iter().enumerate() {
        let file = StoredFile::downloaded("report.pdf", bytes);
        mailbox.attach_to(thread_id, index, vec![file]);
    }
    let folder = TempDir::new().expect("tempdir");
    let read = |name: &str| std::fs::read_to_string(folder.path().join(name)).expect(name);
    std::fs::write(folder.path().join("report.pdf"), "mine").expect("write");

    let (workspace, cx) = open(&mailbox, cx);
    click(cx, BUTTON);
    save_all_into(folder.path(), cx);
    assert_eq!(toasts(&workspace, cx), ["Saved 2 attachments"]);
    assert_eq!(read("report.pdf"), "mine");
    assert_eq!(read("report 2.pdf"), "first");
    assert_eq!(read("report 3.pdf"), "second");
}

fn png(width: u32, height: u32) -> Vec<u8> {
    let mut file = std::io::Cursor::new(Vec::new());
    image::RgbImage::new(width, height)
        .write_to(&mut file, image::ImageFormat::Png)
        .expect("encode");
    file.into_inner()
}

#[gpui::test]
fn a_picture_that_cannot_be_drawn_is_listed_and_can_be_saved(cx: &mut TestAppContext) {
    let mailbox = Mailbox::open();
    let thread_id = mailbox.deliver(Letter {
        html: r#"<p>Hello</p><img src="cid:0@example.com"><img src="cid:1%40example.com">
                 <img src="cid:2@example.com">"#,
        ..Letter::default()
    });
    let (photo, panorama) = (png(3, 2), png(8193, 1));
    let inline = |name, bytes| StoredFile {
        is_inline: true,
        ..StoredFile::downloaded(name, bytes)
    };
    let files = vec![
        inline("photo.png", &photo),
        inline("panorama.png", &panorama),
        inline("drawing.svg", b"<svg/>"),
    ];
    mailbox.attach_to(thread_id, 0, files);
    mailbox.backend(cx);
    prefer_simplified_text(cx);
    let (workspace, cx) = open(&mailbox, cx);
    assert!(shows(cx, "attachment-chip"), "below the message");
    assert!(shows(cx, "2 Attachments"), "the photo is in the text");

    let folder = TempDir::new().expect("tempdir");
    click(cx, BUTTON);
    save_all_into(folder.path(), cx);
    assert_eq!(toasts(&workspace, cx), ["Saved 2 attachments"]);
    let read = |name: &str| std::fs::read(folder.path().join(name)).expect(name);
    assert_eq!(read("panorama.png"), panorama);
    assert_eq!(read("drawing.svg"), b"<svg/>");
}

#[gpui::test]
fn a_file_that_cannot_be_downloaded_does_not_stop_the_others(cx: &mut TestAppContext) {
    let mailbox = Mailbox::open();
    let thread_id =
        mailbox.deliver_conversation(vec![letter("Alice", hour(1)), letter("Bob", hour(2))]);
    mailbox.attach_to(thread_id, 0, vec![StoredFile::on_server("lost.pdf")]);
    let kept = StoredFile::downloaded("kept.pdf", b"kept");
    mailbox.attach_to(thread_id, 1, vec![kept]);
    let folder = TempDir::new().expect("tempdir");
    let (workspace, cx) = open(&mailbox, cx);
    click(cx, BUTTON);
    save_all_into(folder.path(), cx);
    assert_eq!(
        toasts(&workspace, cx),
        ["Saved 1 of 2 attachments. Try saving the rest one by one."]
    );
    assert!(folder.path().join("kept.pdf").exists());
    assert!(!folder.path().join("lost.pdf").exists());
}

#[gpui::test]
fn saving_all_files_blames_the_folder_only_when_it_is_at_fault(cx: &mut TestAppContext) {
    const OFFLINE: &str = "Couldn't reach the server. Check your connection and try again.";
    const NOT_WRITTEN: &str = "Couldn't save the file. Try again, or choose another folder.";
    let mailbox = Mailbox::open();
    let deliver = |from, sent_at| {
        mailbox.deliver_conversation(vec![letter(from, hour(sent_at)), letter(from, hour(5))])
    };
    let on_server = deliver("Alice", 1);
    let lost = ["lost.pdf", "gone.pdf"].map(StoredFile::on_server);
    mailbox.attach_to(on_server, 0, lost.into());
    let on_this_mac = deliver("Bob", 2);
    let kept = ["kept.pdf", "here.pdf"].map(|name| StoredFile::downloaded(name, b"kept"));
    mailbox.attach_to(on_this_mac, 0, kept.into());
    let mixed = deliver("Carol", 3);
    let one_of_each = vec![
        StoredFile::downloaded("kept.pdf", b"kept"),
        StoredFile::on_server("lost.pdf"),
    ];
    mailbox.attach_to(mixed, 0, one_of_each);

    let folder = TempDir::new().expect("tempdir");
    let missing = folder.path().join("missing");
    let (workspace, cx) = open(&mailbox, cx);
    let mut expected = Vec::new();
    for (thread_id, folder, message) in [
        (on_server, folder.path(), OFFLINE),
        (on_this_mac, missing.as_path(), NOT_WRITTEN),
        (mixed, missing.as_path(), NOT_WRITTEN),
    ] {
        click(cx, &format!("thread-row-{thread_id}"));
        click(cx, BUTTON);
        save_all_into(folder, cx);
        expected.push(message);
        assert_eq!(toasts(&workspace, cx), expected);
        cx.simulate_keystrokes("escape");
    }
}

#[gpui::test]
fn saving_one_file_that_cannot_be_downloaded_does_not_blame_the_folder(cx: &mut TestAppContext) {
    let mailbox = Mailbox::open();
    let thread_id =
        mailbox.deliver_conversation(vec![letter("Alice", hour(1)), letter("Bob", hour(2))]);
    mailbox.attach_to(thread_id, 0, vec![StoredFile::on_server("lost.pdf")]);
    let folder = TempDir::new().expect("tempdir");
    let (workspace, cx) = open(&mailbox, cx);
    click(cx, BUTTON);
    click(cx, "save-conversation-attachment-0");
    cx.simulate_new_path_selection(|_| Some(folder.path().join("lost.pdf")));
    assert_eq!(
        toasts(&workspace, cx),
        ["Couldn't reach the server. Check your connection and try again."]
    );
}

#[gpui::test]
fn the_button_stays_away_where_it_has_nothing_to_add(cx: &mut TestAppContext) {
    let mailbox = Mailbox::open();
    let now = Utc::now();
    let alone = mailbox.deliver(letter("Carol", now));
    mailbox.attach(alone, &["plan.pdf"]);
    let without_files = mailbox.deliver_conversation(vec![
        letter("Alice", now - Duration::hours(2)),
        letter("Bob", now - Duration::hours(1)),
    ]);
    let logo = StoredFile {
        is_inline: true,
        ..StoredFile::on_server("logo.png")
    };
    mailbox.attach_to(without_files, 0, vec![logo]);
    let (workspace, cx) = open(&mailbox, cx);
    assert!(shows(cx, "attachment-chip"));
    let is_on_top = supports_embedded_webview();
    assert_eq!(!shows(cx, BUTTON), is_on_top, "the file is on the page");

    click(cx, &format!("thread-row-{without_files}"));
    let newest = if is_on_top {
        "message-row-1"
    } else {
        "message-1-open"
    };
    assert!(shows(cx, newest));
    assert!(!shows(cx, BUTTON));
    cx.simulate_keystrokes("secondary-k");
    cx.simulate_input("show attachments");
    cx.simulate_keystrokes("enter");
    assert!(!shows(cx, PANEL));
    assert_eq!(
        toasts(&workspace, cx),
        ["No attachments in this conversation"]
    );
}

#[gpui::test]
fn the_palette_shows_the_list_without_the_button_too(cx: &mut TestAppContext) {
    let mailbox = Mailbox::open();
    let thread_id = mailbox.deliver(Letter::default());
    mailbox.attach(thread_id, &["plan.pdf"]);
    let (_, cx) = open(&mailbox, cx);
    cx.simulate_keystrokes("secondary-k");
    cx.simulate_input("show attachments");
    cx.simulate_keystrokes("enter");
    assert!(shows(cx, "conversation-attachment-0"));
    assert!(!shows(cx, "jump-to-message-0"), "there is one message");
}

#[gpui::test]
fn a_viewer_window_has_the_list_too(cx: &mut TestAppContext) {
    let mailbox = Mailbox::open();
    deliver_contract(&mailbox);
    let (_, cx) = open(&mailbox, cx);
    cx.simulate_keystrokes("secondary-o");
    let (_, mut viewer) = only_window::<ThreadViewerWindow>(cx);
    click(&mut viewer, BUTTON);
    assert!(shows(&mut viewer, "conversation-attachment-1"));
    viewer.simulate_keystrokes("escape");
    assert!(!shows(&mut viewer, PANEL));
    assert_eq!(windows_of::<ThreadViewerWindow>(cx).len(), 1, "it stays");

    click(&mut viewer, BUTTON);
    click(&mut viewer, "jump-to-message-1");
    let is_open = |cx: &mut VisualTestContext, index: usize| {
        shows(
            cx,
            &if supports_embedded_webview() {
                format!("open-message-row-{index}")
            } else {
                format!("message-{index}-open")
            },
        )
    };
    assert!(is_open(&mut viewer, 1));
    assert!(is_open(cx, 2) && !is_open(cx, 1), "the main window stays");
}
