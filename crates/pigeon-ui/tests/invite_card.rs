//! Invitations of an account that has mail and no calendar, answered in the reader.

#[path = "../../pigeon-connector/tests/support/mod.rs"]
mod servers;
mod support;

use std::path::Path;
use std::sync::Arc;

use chrono::{Duration, Utc};
use gpui::{Entity, Modifiers, Pixels, TestAppContext, VisualTestContext};
use pigeon_connector::coordinator::CoordinatorConfig;
use pigeon_core::mime::{OutgoingMessageDraft, build_rfc5322_message, parse_mime_message};
use pigeon_core::model::{
    AccountId, AttachmentId, AttachmentMeta, BodyCacheState, EmailAddress, ItipMethod, Message,
    MessageId, RsvpStatus, ThreadId,
};
use pigeon_store::{IngestMessage, MailSyncBatch, PimStore};
use pigeon_ui::{
    LaunchOptions, MailUiBackend, PigeonWorkspace, SqliteMailUiBackend, ThreadListQuery,
    TokioRuntime,
};
use servers::imap_server::MailServer;
use servers::{ME, auth, imap_config, quiet_config};
use support::{eventually, ics_time, wait_until};

const CHOICES: [&str; 3] = ["invite-accept", "invite-tentative", "invite-decline"];

fn deliver(server: &MailServer, id: &str, method: ItipMethod, sequence: u32) {
    let start = Utc::now() + Duration::days(3);
    let ics = format!(
        "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:-//Partner//EN\r\nMETHOD:{}\r\n\
         BEGIN:VEVENT\r\nUID:demo@partner.io\r\nSEQUENCE:{sequence}\r\n\
         DTSTAMP:20260101T080000Z\r\nDTSTART:{}\r\nDTEND:{}\r\nSUMMARY:Demo\r\n\
         ORGANIZER:mailto:alice@example.com\r\n\
         ATTENDEE;PARTSTAT=NEEDS-ACTION;RSVP=TRUE:mailto:{ME}\r\n\
         END:VEVENT\r\nEND:VCALENDAR\r\n",
        if method == ItipMethod::Cancel {
            "CANCEL"
        } else {
            "REQUEST"
        },
        ics_time(start),
        ics_time(start + Duration::hours(1)),
    );
    let mail = OutgoingMessageDraft {
        message_id: Some(format!("<{id}@example.com>")),
        in_reply_to: None,
        references: Vec::new(),
        from: EmailAddress::new(None::<String>, "alice@example.com"),
        to: vec![EmailAddress::new(None::<String>, ME)],
        cc: Vec::new(),
        bcc: Vec::new(),
        reply_to: Vec::new(),
        subject: id.to_string(),
        date: Some(Utc::now()),
        text_plain: String::new(),
        text_html: None,
        inline_resources: Vec::new(),
        attachments: Vec::new(),
        calendar_part: Some((method, ics)),
    };
    server.deliver("INBOX", build_rfc5322_message(&mail).expect("build mail"));
}

fn connect(
    store: PimStore,
    account_id: AccountId,
    server: &MailServer,
    config: CoordinatorConfig,
    cx: &mut TestAppContext,
) -> Arc<SqliteMailUiBackend> {
    let handle = cx.update(|cx| cx.global::<TokioRuntime>().handle());
    let backend = Arc::new(SqliteMailUiBackend::new(store, handle));
    backend
        .spawn_imap_caldav_coordinator(account_id, imap_config(server), auth(), None, config)
        .expect("start the account");
    backend.trigger_sync(None).expect("sync");
    let synced = backend.clone();
    wait_until(cx, "the invitation", || {
        !synced.list_threads(&ThreadListQuery::default()).is_empty()
    });
    backend
}

struct Card<'a> {
    workspace: Entity<PigeonWorkspace>,
    cx: &'a mut VisualTestContext,
}

impl<'a> Card<'a> {
    fn open(backend: Arc<SqliteMailUiBackend>, cx: &'a mut TestAppContext) -> Self {
        let (workspace, cx) = cx.add_window_view(|window, cx| {
            PigeonWorkspace::new(backend, LaunchOptions::default(), window, cx)
        });
        let mut card = Self { workspace, cx };
        card.wait_for("invite-card");
        card
    }

    fn shows(&mut self, selector: &'static str) -> bool {
        self.cx.run_until_parked();
        self.cx.debug_bounds(selector).is_some()
    }

    fn wait_for(&mut self, selector: &'static str) {
        eventually(self.cx, selector, |cx| {
            let window = cx.update(|cx| cx.windows()[0]);
            let mut cx = VisualTestContext::from_window(window, cx);
            cx.debug_bounds(selector).map(|_| ())
        });
    }

    fn widths(&mut self) -> [Pixels; 3] {
        self.cx.run_until_parked();
        CHOICES.map(|id| self.cx.debug_bounds(id).expect(id).size.width)
    }

    fn click(&mut self, selector: &'static str) {
        let button = self.cx.debug_bounds(selector).expect(selector);
        self.cx.simulate_click(button.center(), Modifiers::none());
        self.cx.run_until_parked();
    }

    fn toasts(&mut self) -> Vec<String> {
        let toasts = self
            .workspace
            .read_with(self.cx, |ws, _| ws.toast_messages());
        toasts.iter().map(ToString::to_string).collect()
    }
}

/// The answers in the replies that the organizer got.
fn answers(server: &MailServer) -> Vec<String> {
    let sent = server.sent();
    let replies = sent
        .iter()
        .map(|raw| parse_mime_message(raw).expect("mail"));
    replies
        .map(|reply| {
            assert_eq!(reply.to[0].email, "alice@example.com");
            let ics = &reply.calendar_parts[0].raw_ics;
            let (_, answer) = ics.split_once("PARTSTAT=").expect("an answer");
            let end = answer.find([';', ':', '\r']).expect("the end");
            answer[..end].to_string()
        })
        .collect()
}

fn stored_answer(backend: &SqliteMailUiBackend) -> Option<RsvpStatus> {
    let inbox = backend.list_threads(&ThreadListQuery::default());
    let invited = inbox.iter().find(|thread| thread.has_calendar_invite)?;
    backend
        .load_thread_detail(invited.id)?
        .correlated_invite?
        .self_rsvp
}

struct Invited {
    server: MailServer,
    backend: Arc<SqliteMailUiBackend>,
    account_id: AccountId,
    dir: tempfile::TempDir,
}

fn invited(cx: &mut TestAppContext) -> Invited {
    cx.update(|cx| pigeon_ui::register_ui(cx).expect("register UI"));
    cx.executor().allow_parking();
    let handle = cx.update(|cx| cx.global::<TokioRuntime>().handle());
    let server = handle.block_on(MailServer::start());
    deliver(&server, "Invitation", ItipMethod::Request, 0);
    let (dir, store, account_id) = servers::open_store();
    let backend = connect(store, account_id, &server, quiet_config(), cx);
    Invited {
        server,
        backend,
        account_id,
        dir,
    }
}

#[gpui::test]
fn an_answer_goes_out_by_mail_and_stays_on_the_card(cx: &mut TestAppContext) {
    let app = invited(cx);
    let mut card = Card::open(app.backend.clone(), cx);
    let unanswered = card.widths();
    card.click("invite-accept");
    assert_eq!(card.toasts(), ["Invitation accepted"]);
    wait_until(card.cx, "the reply", || {
        answers(&app.server) == ["ACCEPTED"]
    });
    let accepted = card.widths();
    assert!(accepted[0] > unanswered[0], "the answer has a check mark");
    assert_eq!(accepted[1..], unanswered[1..]);

    let Invited {
        server,
        backend,
        account_id,
        dir,
    } = app;
    card.cx.update(|window, _| window.remove_window());
    card.cx.run_until_parked();
    backend.remove_coordinator(account_id);
    drop(backend);

    let store = servers::open_store_in(&dir);
    let backend = connect(store, account_id, &server, quiet_config(), cx);
    let mut card = Card::open(backend.clone(), cx);
    assert_eq!(card.widths(), accepted, "a restart keeps the answer");
    card.click("invite-decline");
    wait_until(card.cx, "the new answer", || {
        answers(&server) == ["ACCEPTED", "DECLINED"]
    });
    let declined = card.widths();
    assert_eq!(declined[0], unanswered[0]);
    assert!(declined[2] > unanswered[2]);
    assert_eq!(stored_answer(&backend), Some(RsvpStatus::Declined));
}

#[gpui::test]
fn a_cancelled_invitation_cannot_be_answered(cx: &mut TestAppContext) {
    let app = invited(cx);
    let mut card = Card::open(app.backend.clone(), cx);
    assert!(!card.shows("invite-cancelled"));
    deliver(&app.server, "Off", ItipMethod::Cancel, 1);
    app.backend.trigger_sync(None).expect("sync");
    card.wait_for("invite-cancelled");
    for choice in CHOICES {
        card.click(choice);
    }
    assert!(card.toasts().is_empty());
    assert!(!card.shows("invite-reply-failed"));
    assert_eq!(app.backend.unsent_message_count(), 0);
    assert!(answers(&app.server).is_empty());
}

#[gpui::test]
fn a_reply_waits_for_the_server_in_plain_sight(cx: &mut TestAppContext) {
    let app = invited(cx);
    app.server.stop();
    let mut card = Card::open(app.backend.clone(), cx);
    card.click("invite-tentative");
    card.wait_for("invite-reply-waiting");
    let handle = card.cx.update(|_, cx| cx.global::<TokioRuntime>().handle());
    handle.block_on(app.server.restart());
    app.backend.trigger_sync(None).expect("sync");
    wait_until(card.cx, "the reply", || {
        answers(&app.server) == ["TENTATIVE"]
    });
    eventually(card.cx, "the note to go away", |cx| {
        let window = cx.update(|cx| cx.windows()[0]);
        let mut cx = VisualTestContext::from_window(window, cx);
        cx.debug_bounds("invite-reply-waiting")
            .is_none()
            .then_some(())
    });
}

/// Runs `act` while a file is in the place of the folder `dir`, so nothing can be saved there.
fn without_folder<T>(dir: &Path, act: impl FnOnce() -> T) -> T {
    let kept = dir.with_extension("kept");
    std::fs::rename(dir, &kept).expect("move the folder away");
    std::fs::write(dir, "").expect("take its place");
    let result = act();
    std::fs::remove_file(dir).expect("make room");
    std::fs::rename(&kept, dir).expect("move the folder back");
    result
}

#[gpui::test]
fn an_answer_that_fails_can_be_tried_again(cx: &mut TestAppContext) {
    let app = invited(cx);
    let mut card = Card::open(app.backend.clone(), cx);
    let files = app.dir.path().join("blobs");
    let has_failed = without_folder(&files, || {
        card.click("invite-accept");
        card.shows("invite-reply-failed")
    });
    assert!(has_failed, "the disk refuses the reply");
    assert!(card.toasts().is_empty());
    assert_eq!(stored_answer(&app.backend), Some(RsvpStatus::NeedsAction));

    card.click("invite-reply-retry");
    assert!(!card.shows("invite-reply-failed"));
    wait_until(card.cx, "the reply", || {
        answers(&app.server) == ["ACCEPTED"]
    });
}

#[gpui::test]
fn opening_a_cached_invite_missing_links_self_heals_and_renders_the_card(cx: &mut TestAppContext) {
    cx.update(|cx| pigeon_ui::register_ui(cx).expect("register UI"));
    cx.executor().allow_parking();
    let handle = cx.update(|cx| cx.global::<TokioRuntime>().handle());
    let server = handle.block_on(MailServer::start());
    let (_dir, store, account_id) = servers::open_store();
    let backend = Arc::new(SqliteMailUiBackend::new(store.clone(), handle));
    backend
        .spawn_imap_caldav_coordinator(
            account_id,
            imap_config(&server),
            auth(),
            None,
            quiet_config(),
        )
        .expect("start the account");
    backend.trigger_sync(None).expect("initial sync");
    wait_until(cx, "inbox collection synced", || {
        store
            .list_collections(account_id)
            .ok()
            .is_some_and(|cols| cols.iter().any(|c| c.remote_id == "INBOX"))
    });

    // Deliver a valid invite to the server, then pre-seed the store as an already-BodyCached
    // message whose synthetic .eml.zst lacks text/calendar and has 0 invite_links.
    deliver(&server, "SelfHeal", ItipMethod::Request, 0);
    let inbox_id = store
        .list_collections(account_id)
        .expect("collections")
        .into_iter()
        .find(|c| c.remote_id == "INBOX")
        .expect("inbox")
        .id;
    let raw_eml = concat!(
        "From: alice@example.com\r\n",
        "To: me@example.com\r\n",
        "Subject: SelfHeal\r\n",
        "Message-ID: <SelfHeal@example.com>\r\n",
        "MIME-Version: 1.0\r\n",
        "Content-Type: text/plain; charset=UTF-8\r\n\r\n",
        "Invite body without calendar part\r\n"
    );
    let raw_blob = store
        .blobs()
        .write_raw_eml(account_id, raw_eml.as_bytes())
        .expect("write eml");
    let msg_id = MessageId::new_v7();
    let placeholder_tid = ThreadId::new_v7();
    let now = Utc::now();
    let ingest = IngestMessage {
        message: Message {
            id: msg_id,
            thread_id: placeholder_tid,
            account_id,
            remote_id: "imap:selfheal".to_string(),
            rfc_message_id: Some("<SelfHeal@example.com>".to_string()),
            header_fingerprint: "fp-selfheal".to_string(),
            orphaned_at: None,
            in_reply_to: None,
            references: Vec::new(),
            from: vec![EmailAddress::new(None::<String>, "alice@example.com")],
            to: vec![EmailAddress::new(None::<String>, ME)],
            cc: Vec::new(),
            bcc: Vec::new(),
            reply_to: Vec::new(),
            subject: "SelfHeal".to_string(),
            novel_snippet: "Invite body without calendar part".to_string(),
            plain_search_text: "Invite body without calendar part".to_string(),
            sent_at: now,
            received_at: now,
            is_unread: true,
            is_starred: false,
            is_draft: false,
            is_optimistic_send: false,
            body_cache_state: BodyCacheState::BodyCached,
            sanitized_html_relpath: None,
            quoted_html_relpath: None,
            raw_eml_relpath: Some(raw_blob.relpath),
        },
        remote_thread_id: None,
        collection_ids: vec![(inbox_id, Some(1))],
        attachments: vec![AttachmentMeta {
            id: AttachmentId::new_v7(),
            message_id: msg_id,
            thread_id: placeholder_tid,
            remote_part_id: "imap:INBOX:1:2:base64".to_string(),
            filename: "invite.ics".to_string(),
            mime_type: "text/calendar".to_string(),
            byte_size: 512,
            content_id: None,
            is_inline: false,
            is_calendar_invite: true,
            sha256_hex: None,
            local_cache_relpath: None,
        }],
        invite_links: Vec::new(),
    };
    let batch = MailSyncBatch {
        upserted_messages: vec![ingest],
        ..MailSyncBatch::default()
    };
    store
        .apply_mail_sync_batch(account_id, batch)
        .expect("seed broken cached invite");

    let tid = store
        .get_message_thread_id(msg_id)
        .expect("tid")
        .expect("exists");
    let before = backend.load_thread_detail(tid).expect("thread detail");
    assert!(
        before.correlated_invite.is_none(),
        "before on-open rehydration there is no correlated invite"
    );

    // load_thread_detail triggered background rehydration; wait until correlated_invite appears
    // and verify the RSVP card renders in the workspace.
    wait_until(cx, "on-open self-heal correlated_invite", || {
        backend
            .load_thread_detail(tid)
            .and_then(|detail| detail.correlated_invite)
            .is_some()
    });
    let mut card = Card::open(backend.clone(), cx);
    assert!(card.shows("invite-card"));
    card.cx.update(|window, _| window.remove_window());
    card.cx.run_until_parked();
    backend.remove_coordinator(account_id);
}
