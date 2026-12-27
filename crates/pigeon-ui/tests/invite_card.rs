//! Invitations of an account that has mail and no calendar, answered in the reader.

#[path = "../../pigeon-connector/tests/support/mod.rs"]
mod servers;
mod support;

use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::sync::Arc;

use chrono::{Duration, Utc};
use gpui::{Entity, Modifiers, Pixels, TestAppContext, VisualTestContext};
use pigeon_connector::coordinator::CoordinatorConfig;
use pigeon_core::mime::{OutgoingMessageDraft, build_rfc5322_message, parse_mime_message};
use pigeon_core::model::{AccountId, EmailAddress, ItipMethod, RsvpStatus};
use pigeon_store::PimStore;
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

fn set_writable(dir: &Path, is_writable: bool) {
    for entry in std::fs::read_dir(dir).expect("list").flatten() {
        if entry.path().is_dir() {
            set_writable(&entry.path(), is_writable);
        }
    }
    let mode = if is_writable { 0o700 } else { 0o500 };
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(mode)).expect("change mode");
}

#[gpui::test]
fn an_answer_that_fails_can_be_tried_again(cx: &mut TestAppContext) {
    let app = invited(cx);
    let mut card = Card::open(app.backend.clone(), cx);
    let files = app.dir.path().join("blobs");
    set_writable(&files, false);
    card.click("invite-accept");
    let has_failed = card.shows("invite-reply-failed");
    set_writable(&files, true);
    assert!(has_failed, "the disk refuses the reply");
    assert!(card.toasts().is_empty());
    assert_eq!(stored_answer(&app.backend), Some(RsvpStatus::NeedsAction));

    card.click("invite-reply-retry");
    assert!(!card.shows("invite-reply-failed"));
    wait_until(card.cx, "the reply", || {
        answers(&app.server) == ["ACCEPTED"]
    });
}
