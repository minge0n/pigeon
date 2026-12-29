//! Attachments come from the server only when someone asks for them.

mod support;

use std::sync::{Arc, Mutex};

use gpui::{TestAppContext, VisualTestContext};
use pigeon_ui::{InMemoryDemoBackend, QuickLookHost, QuickLookPresenter, StagedAttachmentPreview};
use pigeon_ui::{ThreadViewerWindow, WorkspaceMode};
use support::names::ATTACHMENT_IS_HERE;
use support::{Letter, Mailbox, StoredFile, click, only_window, open_demo, open_workspace, shows};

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

fn watch_quick_look(cx: &mut TestAppContext) -> Arc<Shown> {
    let shown = Arc::new(Shown::default());
    cx.update(|cx| QuickLookHost::configure(shown.clone(), cx));
    shown
}

#[gpui::test]
fn a_downloaded_attachment_stays_on_this_mac(cx: &mut TestAppContext) {
    let (_, cx) = open_demo(InMemoryDemoBackend::seeded(), WorkspaceMode::Mail, cx);
    let quick_look = watch_quick_look(cx);
    assert!(shows(cx, "attachment-not-downloaded"));

    click(cx, "attachment-chip");
    assert!(shows(cx, ATTACHMENT_IS_HERE));
    let names = quick_look.0.lock().expect("shown").clone();
    assert_eq!(names.len(), 1, "it opens as soon as it is here: {names:?}");

    cx.simulate_keystrokes("secondary-o");
    let (_, mut viewer) = only_window::<ThreadViewerWindow>(cx);
    assert!(shows(&mut viewer, ATTACHMENT_IS_HERE));
}

#[gpui::test]
fn a_program_is_not_opened_and_the_user_learns_why(cx: &mut TestAppContext) {
    let mailbox = Mailbox::open();
    let thread_id = mailbox.deliver(Letter::default());
    let program = StoredFile::downloaded("invoice.pdf.exe", b"MZ");
    mailbox.attach_to(thread_id, 0, vec![program]);
    let backend = mailbox.backend(cx);
    let (workspace, cx) = open_workspace(backend, cx);
    let quick_look = watch_quick_look(cx);
    click(cx, "attachment-chip");
    assert_eq!(
        workspace.read_with(cx, |it, _| it.toast_messages()),
        ["Pigeon doesn't open programs or scripts. Save the file only if you trust its sender."]
    );
    assert!(quick_look.0.lock().expect("shown").is_empty());
}

#[gpui::test]
fn a_download_without_a_network_says_so_and_can_be_tried_again(cx: &mut TestAppContext) {
    let mailbox = Mailbox::open();
    let thread_id = mailbox.deliver(Letter::default());
    mailbox.attach(thread_id, &["plan.pdf"]);
    let backend = mailbox.backend(cx);
    let (workspace, cx) = open_workspace(backend, cx);
    let quick_look = watch_quick_look(cx);
    assert!(shows(cx, "attachment-not-downloaded"));
    click(cx, "attachment-chip");
    let toasts = |cx: &mut VisualTestContext| workspace.read_with(cx, |it, _| it.toast_messages());
    assert_eq!(
        toasts(cx),
        ["Couldn't reach the server. Check your connection and try again."]
    );
    assert!(shows(cx, "attachment-not-downloaded"));
    assert!(quick_look.0.lock().expect("shown").is_empty());
    click(cx, "attachment-chip");
    assert_eq!(toasts(cx).len(), 2, "it can be asked for again");
}
