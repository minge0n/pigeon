//! Attachments come from the server only when someone asks for them.

mod support;

use std::sync::{Arc, Mutex};

use gpui::{TestAppContext, VisualTestContext};
use pigeon_core::model::{AttachmentId, AttachmentMeta};
use pigeon_store::{IngestMessage, MailSyncBatch};
use pigeon_ui::{InMemoryDemoBackend, QuickLookHost, QuickLookPresenter, StagedAttachmentPreview};
use pigeon_ui::{ThreadViewerWindow, WorkspaceMode};
use support::{Letter, Mailbox, click, only_window, open_demo, open_workspace, shows};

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
    assert!(shows(cx, "attachment-on-this-mac"));
    let names = quick_look.0.lock().expect("shown").clone();
    assert_eq!(names.len(), 1, "it opens as soon as it is here: {names:?}");

    cx.simulate_keystrokes("cmd-o");
    let (_, mut viewer) = only_window::<ThreadViewerWindow>(cx);
    assert!(shows(&mut viewer, "attachment-on-this-mac"));
}

fn deliver_with_attachment(mailbox: &Mailbox) {
    let thread_id = mailbox.deliver(Letter::default());
    let stored = mailbox.store.get_thread_detail(thread_id).expect("read");
    let message = stored.expect("a thread").messages.remove(0);
    let attachment = AttachmentMeta {
        id: AttachmentId::new_v7(),
        message_id: message.id,
        thread_id,
        remote_part_id: "2".to_string(),
        filename: "plan.pdf".to_string(),
        mime_type: "application/pdf".to_string(),
        byte_size: 2048,
        content_id: None,
        is_inline: false,
        is_calendar_invite: false,
        sha256_hex: None,
        local_cache_relpath: None,
    };
    mailbox
        .store
        .apply_mail_sync_batch(
            mailbox.account_id,
            MailSyncBatch {
                upserted_messages: vec![IngestMessage {
                    message,
                    remote_thread_id: None,
                    collection_ids: vec![(mailbox.inbox, None)],
                    attachments: vec![attachment],
                    invite_links: Vec::new(),
                }],
                ..MailSyncBatch::default()
            },
        )
        .expect("add the attachment");
}

#[gpui::test]
fn a_download_without_a_network_says_so_and_can_be_tried_again(cx: &mut TestAppContext) {
    let mailbox = Mailbox::open();
    deliver_with_attachment(&mailbox);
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
