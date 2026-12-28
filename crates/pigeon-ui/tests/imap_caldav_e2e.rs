#[path = "../../pigeon-connector/tests/support/mod.rs"]
mod support;

use std::sync::Arc;
use std::time::Duration;

use chrono::{Duration as ChronoDuration, TimeZone, Utc};
use pigeon_connector::caldav::CalDavConfig;
use pigeon_connector::coordinator::CoordinatorConfig;
use pigeon_connector::imap_smtp::{ImapAuth, ImapSmtpConfig};
use pigeon_core::ical::Tz;
use pigeon_core::mime::{
    OutgoingAttachment, OutgoingMessageDraft, build_rfc5322_message, parse_mime_message,
};
use pigeon_core::model::{
    Account, AccountId, AccountSettings, BodyCacheState, Calendar, CalendarCapabilities,
    CalendarId, Collection, DirtyEvent, EmailAddress, InboxFilterMode, ItipMethod,
    ProviderCapabilities, ProviderKind, RecurrenceScope, RsvpStatus, SyncCursor, SyncState,
    ThreadId, ThreadSummary,
};
use pigeon_store::{CalendarSyncBatch, MemoryCredentialVault, PimStore, StoreConfig};
use pigeon_ui::{
    CalendarEventUpsertRequest, CalendarRsvpAction, InviteRsvpAction, MailUiBackend, MailboxScope,
    SqliteMailUiBackend, ThreadListQuery, UndoReceipt,
};
use support::imap_server::MailServer;
use support::{ME, Mail, auth, eventually, imap_config, mail, quiet_config};
use tempfile::TempDir;
use wiremock::matchers::{body_string_contains, header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};
use zeroize::Zeroizing;

async fn mount_caldav_without_auto_schedule(mock_server: &MockServer, event_ics: &str) {
    Mock::given(method("GET"))
        .and(path("/.well-known/caldav"))
        .respond_with(ResponseTemplate::new(301).insert_header("Location", "/dav/"))
        .mount(mock_server)
        .await;

    Mock::given(method("GET"))
        .and(path("/dav/"))
        .respond_with(ResponseTemplate::new(200))
        .mount(mock_server)
        .await;

    Mock::given(method("PROPFIND"))
        .and(path("/dav/"))
        .and(body_string_contains("current-user-principal"))
        .respond_with(
            ResponseTemplate::new(207)
                .insert_header("Content-Type", "application/xml; charset=utf-8")
                .set_body_string(
                    r#"<?xml version="1.0" encoding="utf-8"?>
<D:multistatus xmlns:D="DAV:">
  <D:response>
    <D:href>/dav/</D:href>
    <D:propstat>
      <D:prop>
        <D:current-user-principal><D:href>/principals/me/</D:href></D:current-user-principal>
      </D:prop>
      <D:status>HTTP/1.1 200 OK</D:status>
    </D:propstat>
  </D:response>
</D:multistatus>"#,
                ),
        )
        .mount(mock_server)
        .await;

    Mock::given(method("PROPFIND"))
        .and(path("/principals/me/"))
        .and(body_string_contains("calendar-home-set"))
        .respond_with(
            ResponseTemplate::new(207)
                .insert_header("Content-Type", "application/xml; charset=utf-8")
                .set_body_string(
                    r#"<?xml version="1.0" encoding="utf-8"?>
<D:multistatus xmlns:D="DAV:" xmlns:C="urn:ietf:params:xml:ns:caldav">
  <D:response>
    <D:href>/principals/me/</D:href>
    <D:propstat>
      <D:prop>
        <C:calendar-home-set><D:href>/calendars/me/</D:href></C:calendar-home-set>
      </D:prop>
      <D:status>HTTP/1.1 200 OK</D:status>
    </D:propstat>
  </D:response>
</D:multistatus>"#,
                ),
        )
        .mount(mock_server)
        .await;

    Mock::given(method("PROPFIND"))
        .and(path("/principals/me/"))
        .and(body_string_contains("calendar-user-address-set"))
        .respond_with(
            ResponseTemplate::new(207)
                .insert_header("Content-Type", "application/xml; charset=utf-8")
                .set_body_string(
                    r#"<?xml version="1.0" encoding="utf-8"?>
<D:multistatus xmlns:D="DAV:" xmlns:C="urn:ietf:params:xml:ns:caldav">
  <D:response>
    <D:href>/principals/me/</D:href>
    <D:propstat>
      <D:prop>
        <C:calendar-user-address-set>
          <D:href>mailto:me@openmail.test</D:href>
        </C:calendar-user-address-set>
      </D:prop>
      <D:status>HTTP/1.1 200 OK</D:status>
    </D:propstat>
  </D:response>
</D:multistatus>"#,
                ),
        )
        .mount(mock_server)
        .await;

    // Deliberately omit `calendar-auto-schedule` so CalDAV RSVP exercises dual-path SMTP iMIP!
    Mock::given(method("OPTIONS"))
        .and(path("/calendars/me/"))
        .respond_with(ResponseTemplate::new(200).insert_header("DAV", "1, 2, calendar-access"))
        .mount(mock_server)
        .await;

    Mock::given(method("PROPFIND"))
        .and(path("/calendars/me/"))
        .and(header("Depth", "1"))
        .respond_with(
            ResponseTemplate::new(207)
                .insert_header("Content-Type", "application/xml; charset=utf-8")
                .set_body_string(
                    r#"<?xml version="1.0" encoding="utf-8"?>
<D:multistatus xmlns:D="DAV:" xmlns:C="urn:ietf:params:xml:ns:caldav" xmlns:A="http://apple.com/ns/ical/">
  <D:response>
    <D:href>/calendars/me/</D:href>
    <D:propstat>
      <D:prop><D:resourcetype><D:collection/></D:resourcetype></D:prop>
      <D:status>HTTP/1.1 200 OK</D:status>
    </D:propstat>
  </D:response>
  <D:response>
    <D:href>/calendars/me/work/</D:href>
    <D:propstat>
      <D:prop>
        <D:resourcetype><D:collection/><C:calendar/></D:resourcetype>
        <D:displayname>OpenMail Calendar</D:displayname>
        <A:calendar-color>#10b981ff</A:calendar-color>
        <D:supported-report-set>
          <D:supported-report><D:report><D:sync-collection/></D:report></D:supported-report>
        </D:supported-report-set>
      </D:prop>
      <D:status>HTTP/1.1 200 OK</D:status>
    </D:propstat>
  </D:response>
</D:multistatus>"#,
                ),
        )
        .mount(mock_server)
        .await;

    Mock::given(method("REPORT"))
        .and(path("/calendars/me/work/"))
        .and(body_string_contains("sync-collection"))
        .respond_with(
            ResponseTemplate::new(207)
                .insert_header("Content-Type", "application/xml; charset=utf-8")
                .set_body_string(
                    r#"<?xml version="1.0" encoding="utf-8"?>
<D:multistatus xmlns:D="DAV:">
  <D:response>
    <D:href>/calendars/me/work/unified-v1-invite.ics</D:href>
    <D:propstat>
      <D:prop><D:getetag>"etag-caldav-1"</D:getetag></D:prop>
      <D:status>HTTP/1.1 200 OK</D:status>
    </D:propstat>
  </D:response>
  <D:sync-token>tok-unified-1</D:sync-token>
</D:multistatus>"#,
                ),
        )
        .mount(mock_server)
        .await;

    Mock::given(method("REPORT"))
        .and(path("/calendars/me/work/"))
        .and(body_string_contains("calendar-multiget"))
        .respond_with(
            ResponseTemplate::new(207)
                .insert_header("Content-Type", "application/xml; charset=utf-8")
                .set_body_string(format!(
                    r#"<?xml version="1.0" encoding="utf-8"?>
<D:multistatus xmlns:D="DAV:" xmlns:C="urn:ietf:params:xml:ns:caldav">
  <D:response>
    <D:href>/calendars/me/work/unified-v1-invite.ics</D:href>
    <D:propstat>
      <D:prop>
        <D:getetag>"etag-caldav-1"</D:getetag>
        <C:calendar-data>{event_ics}</C:calendar-data>
      </D:prop>
      <D:status>HTTP/1.1 200 OK</D:status>
    </D:propstat>
  </D:response>
</D:multistatus>"#
                )),
        )
        .mount(mock_server)
        .await;
}

async fn wait_for_sync_idle(
    rx: &async_channel::Receiver<DirtyEvent>,
    account_id: AccountId,
    timeout: Duration,
) {
    let deadline = tokio::time::Instant::now() + timeout;
    let mut saw_syncing = false;
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        assert!(
            !remaining.is_zero(),
            "timed out waiting for SyncState::Idle for {account_id}"
        );
        let event = tokio::time::timeout(remaining, rx.recv())
            .await
            .expect("dirty event timeout")
            .expect("dirty channel closed");
        if let DirtyEvent::SyncStatusChanged {
            account_id: aid,
            state,
        } = event
            && aid == account_id
        {
            match state {
                SyncState::Syncing { .. } => saw_syncing = true,
                SyncState::Idle if saw_syncing => return,
                _ => {}
            }
        }
    }
}

async fn wait_for_outboxes_empty(store: &PimStore, account_id: AccountId, timeout: Duration) {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        let mail_empty = store
            .list_pending_mail_outbox(account_id)
            .expect("list mail outbox")
            .is_empty();
        let cal_empty = store
            .list_pending_calendar_outbox(account_id)
            .expect("list cal outbox")
            .is_empty();
        if mail_empty && cal_empty {
            let failed: Vec<(String, Option<String>)> = store
                .read_pool()
                .with_conn(|conn| {
                    let mut stmt = conn.prepare(
                        "SELECT op_json, last_error FROM outbox_mutations WHERE account_id = ?1 AND status = 'failed_permanent'
                         UNION ALL
                         SELECT op_json, last_error FROM calendar_outbox WHERE account_id = ?1 AND status = 'failed_permanent'",
                    )?;
                    let rows = stmt
                        .query_map([account_id.to_string()], |r| Ok((r.get(0)?, r.get(1)?)))?
                        .collect::<Result<Vec<_>, _>>()?;
                    Ok(rows)
                })
                .expect("query failed outbox");
            assert!(
                failed.is_empty(),
                "outbox had failed_permanent mutations for {account_id}: {failed:?}"
            );
            return;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for mail+calendar outbox drain for {account_id}"
        );
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
}

/// Another account whose calendar is already synced and overlaps the partner invite.
fn seed_busy_slot_in_other_account(backend: &SqliteMailUiBackend) -> AccountId {
    let account_id = AccountId::new_v7();
    backend
        .store()
        .upsert_account(&Account {
            id: account_id,
            provider: ProviderKind::ImapSmtpCalDav,
            primary_email: "min@acme.dev".to_string(),
            display_name: "Min".to_string(),
            accent_color_hex: 0x3b82f6,
            mail_sync_cursor: SyncCursor::None,
            mail_capabilities: ProviderCapabilities::imap_smtp_default(),
            cal_capabilities: CalendarCapabilities::caldav_default(),
            settings: AccountSettings::default(),
            created_at: Utc::now(),
        })
        .expect("upsert other account");
    let calendar_id = CalendarId::new_v7();
    backend
        .store()
        .apply_calendar_sync_batch(
            account_id,
            CalendarSyncBatch {
                calendars: vec![Calendar {
                    id: calendar_id,
                    account_id,
                    remote_id_or_href: "/calendars/min/work/".to_string(),
                    display_name: "Work".to_string(),
                    color_hex: 0x3b82f6,
                    timezone_iana: "UTC".to_string(),
                    is_primary: true,
                    is_writable: true,
                    is_visible: true,
                    sync_token_or_ctag: None,
                }],
                ..CalendarSyncBatch::default()
            },
        )
        .expect("seed calendar");
    let start_utc = Utc
        .with_ymd_and_hms(2026, 12, 22, 14, 15, 0)
        .single()
        .expect("valid time");
    backend
        .upsert_calendar_event(CalendarEventUpsertRequest {
            account_id,
            calendar_id,
            existing: None,
            scope: RecurrenceScope::EntireSeries,
            summary: "Board Review".to_string(),
            description: String::new(),
            location: None,
            conference_url: None,
            start_utc,
            end_utc: start_utc + ChronoDuration::minutes(45),
            is_all_day: false,
            rrule: None,
            guests: Vec::new(),
        })
        .expect("seed busy slot");
    account_id
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn imap_caldav_sync_archives_detects_conflicts_and_replies_over_imip() {
    let caldav_server = MockServer::start().await;
    let server = MailServer::start().await;

    let caldav_invite_ics = "BEGIN:VCALENDAR\r\n\
VERSION:2.0\r\n\
PRODID:-//Partner//Cal//EN\r\n\
BEGIN:VEVENT\r\n\
UID:unified-v1-invite@partner.io\r\n\
SEQUENCE:1\r\n\
DTSTAMP:20261221T080000Z\r\n\
DTSTART:20261222T140000Z\r\n\
DTEND:20261222T144500Z\r\n\
SUMMARY:Partner Integration Sync\r\n\
LOCATION:https://meet.google.com/abc-defg-hij\r\n\
ORGANIZER;CN=Alice Partner:mailto:organizer@partner.io\r\n\
ATTENDEE;CN=Me;PARTSTAT=NEEDS-ACTION;RSVP=TRUE:mailto:me@openmail.test\r\n\
END:VEVENT\r\n\
END:VCALENDAR\r\n";

    let email_invite_ics = "BEGIN:VCALENDAR\r\n\
VERSION:2.0\r\n\
PRODID:-//Partner//Cal//EN\r\n\
METHOD:REQUEST\r\n\
BEGIN:VEVENT\r\n\
UID:unified-v1-invite@partner.io\r\n\
SEQUENCE:1\r\n\
DTSTAMP:20261221T080000Z\r\n\
DTSTART:20261222T140000Z\r\n\
DTEND:20261222T144500Z\r\n\
SUMMARY:Partner Integration Sync\r\n\
LOCATION:https://meet.google.com/abc-defg-hij\r\n\
ORGANIZER;CN=Alice Partner:mailto:organizer@partner.io\r\n\
ATTENDEE;CN=Me;PARTSTAT=NEEDS-ACTION;RSVP=TRUE:mailto:me@openmail.test\r\n\
END:VEVENT\r\n\
END:VCALENDAR\r\n";

    let imap_invite_eml = build_rfc5322_message(&OutgoingMessageDraft {
        message_id: Some("<partner-invite-1@partner.io>".to_string()),
        in_reply_to: None,
        references: Vec::new(),
        from: EmailAddress::new(Some("Alice Partner"), "organizer@partner.io"),
        to: vec![EmailAddress::new(Some("Me"), "me@openmail.test")],
        cc: Vec::new(),
        bcc: Vec::new(),
        reply_to: Vec::new(),
        subject: "Invitation: Partner Integration Sync".to_string(),
        date: Some(Utc::now() - ChronoDuration::minutes(3)),
        text_plain: "Let's sync on the open-standards integration.".to_string(),
        text_html: Some("<p>Let's sync on the open-standards integration.</p>".to_string()),
        inline_resources: Vec::new(),
        attachments: Vec::new(),
        calendar_part: Some((ItipMethod::Request, email_invite_ics.to_string())),
    })
    .expect("build imap invite eml");

    server.deliver("INBOX", imap_invite_eml);

    mount_caldav_without_auto_schedule(&caldav_server, caldav_invite_ics).await;

    let caldav_put_mock = Mock::given(method("PUT"))
        .and(path("/calendars/me/work/unified-v1-invite.ics"))
        .and(header("If-Match", "\"etag-caldav-1\""))
        .and(body_string_contains("PARTSTAT=ACCEPTED"))
        .respond_with(ResponseTemplate::new(204).insert_header("ETag", "\"etag-caldav-2\""))
        .expect(1)
        .mount_as_scoped(&caldav_server)
        .await;

    let dir = TempDir::new().expect("tempdir");
    let vault = Arc::new(MemoryCredentialVault::new());
    let store = PimStore::open(
        StoreConfig::new(dir.path().join("pim.sqlite3"), dir.path().join("blobs")),
        vault,
    )
    .expect("open store");

    let imap_account_id = AccountId::new_v7();
    store
        .upsert_account(&Account {
            id: imap_account_id,
            provider: ProviderKind::ImapSmtpCalDav,
            primary_email: "me@openmail.test".to_string(),
            display_name: "Me OpenMail".to_string(),
            accent_color_hex: 0x10b981,
            mail_sync_cursor: SyncCursor::None,
            mail_capabilities: ProviderCapabilities::imap_smtp_default(),
            cal_capabilities: CalendarCapabilities::caldav_default(),
            settings: AccountSettings::default(),
            created_at: Utc::now(),
        })
        .expect("upsert imap account");

    let backend = SqliteMailUiBackend::new(store.clone(), tokio::runtime::Handle::current())
        .with_display_timezone(Tz::UTC);
    let other_account_id = seed_busy_slot_in_other_account(&backend);
    let dirty_rx = backend.subscribe_dirty();

    let coord_cfg = CoordinatorConfig {
        display_tz: Tz::UTC,
        ..CoordinatorConfig::default()
    };

    let imap_cfg = ImapSmtpConfig {
        account_email: "me@openmail.test".to_string(),
        ..imap_config(&server)
    };

    let imap_coord = backend
        .spawn_imap_caldav_coordinator(
            imap_account_id,
            imap_cfg,
            ImapAuth::Login {
                username: "me@openmail.test".to_string(),
                password: Zeroizing::new("app-secret".to_string()),
            },
            Some(
                CalDavConfig::basic(caldav_server.uri(), "me@openmail.test", "app-secret")
                    .with_insecure_http(true),
            ),
            coord_cfg,
        )
        .expect("spawn imap+caldav coordinator");

    imap_coord.sync_now().await.expect("imap+caldav sync");
    wait_for_sync_idle(&dirty_rx, imap_account_id, Duration::from_secs(5)).await;

    let active_threads = backend.list_threads(&ThreadListQuery {
        scope: MailboxScope::UnifiedInbox,
        inbox_filter: InboxFilterMode::ActiveOnly,
        search_chips: Vec::new(),
        free_text: String::new(),
    });
    assert_eq!(active_threads.len(), 1);
    let imap_thread = active_threads
        .iter()
        .find(|t| t.account_id == imap_account_id)
        .expect("imap thread present")
        .clone();
    assert!(
        imap_thread.has_calendar_invite,
        "IMAP .ics invite thread must populate invite_links and has_calendar_invite"
    );

    let imap_detail = backend
        .load_thread_detail(imap_thread.id)
        .expect("load imap thread detail");
    let correlated = imap_detail
        .correlated_invite
        .expect("IMAP thread must correlate via invite_links to CalDAV event");
    assert_eq!(correlated.ical_uid, "unified-v1-invite@partner.io");
    assert_eq!(
        correlated.conflicts.len(),
        1,
        "a busy slot in another account's calendar must count as a conflict"
    );
    assert_eq!(correlated.conflicts[0].summary, "Board Review");
    assert_eq!(correlated.conflicts[0].account_id, other_account_id);

    backend
        .set_thread_done(imap_thread.id, true)
        .expect("mark imap thread done");

    let active_after_done = backend.list_threads(&ThreadListQuery {
        scope: MailboxScope::UnifiedInbox,
        inbox_filter: InboxFilterMode::ActiveOnly,
        search_chips: Vec::new(),
        free_text: String::new(),
    });
    assert!(
        active_after_done.is_empty(),
        "the thread leaves the active inbox before the server answers"
    );
    let done_threads = backend.list_threads(&ThreadListQuery {
        scope: MailboxScope::UnifiedDone,
        inbox_filter: InboxFilterMode::DoneOnly,
        search_chips: Vec::new(),
        free_text: String::new(),
    });
    assert_eq!(done_threads.len(), 1);

    wait_for_outboxes_empty(&store, imap_account_id, Duration::from_secs(5)).await;

    assert_eq!(server.commands("UID MOVE"), 1);
    assert_eq!(server.count("INBOX"), 0);
    assert_eq!(server.count("Archive"), 1);

    let status = backend
        .respond_calendar_rsvp(CalendarRsvpAction {
            account_id: imap_account_id,
            calendar_id: correlated.calendar_id.expect("caldav calendar_id"),
            event_id: correlated.event_id.expect("caldav event_id"),
            ical_uid: correlated.ical_uid.clone(),
            sequence: correlated.calendar_sequence.unwrap_or(1),
            scope: RecurrenceScope::EntireSeries,
            response: RsvpStatus::Accepted,
            source_message_id: correlated.source_message_id,
        })
        .expect("accept caldav invite");
    assert_eq!(status, RsvpStatus::Accepted);

    wait_for_outboxes_empty(&store, imap_account_id, Duration::from_secs(5)).await;

    let sent_emails = server.sent();
    assert_eq!(
        sent_emails.len(),
        1,
        "non-auto-schedule CalDAV Accept must deliver exactly 1 RFC 6047 METHOD:REPLY over TLS SMTP"
    );
    let parsed_reply = parse_mime_message(&sent_emails[0]).expect("parse delivered iMIP email");
    assert_eq!(parsed_reply.to[0].email, "organizer@partner.io");
    let cal_part = parsed_reply
        .calendar_parts
        .first()
        .expect("delivered SMTP email must include text/calendar part");
    assert_eq!(cal_part.method, Some(ItipMethod::Reply));
    assert!(
        cal_part.raw_ics.contains("METHOD:REPLY"),
        "iMIP calendar part must contain METHOD:REPLY"
    );
    assert!(
        cal_part.raw_ics.contains("PARTSTAT=ACCEPTED"),
        "iMIP calendar part must contain PARTSTAT=ACCEPTED"
    );

    drop(caldav_put_mock);
    imap_coord.shutdown().await.expect("shutdown imap");
}

/// The app's backend with one account on a loopback server.
struct App {
    backend: SqliteMailUiBackend,
    account_id: AccountId,
    _dir: TempDir,
}

impl App {
    fn start(imap: ImapSmtpConfig, config: CoordinatorConfig) -> Self {
        let (dir, store, account_id) = support::open_store();
        let backend = SqliteMailUiBackend::new(store, tokio::runtime::Handle::current());
        backend
            .spawn_imap_caldav_coordinator(account_id, imap, auth(), None, config)
            .expect("start the account");
        Self {
            backend,
            account_id,
            _dir: dir,
        }
    }

    async fn sync(&self) {
        let events = self.backend.subscribe_dirty();
        self.backend
            .trigger_sync(Some(self.account_id))
            .expect("sync");
        wait_for_sync_idle(&events, self.account_id, Duration::from_secs(10)).await;
    }

    fn list(&self, scope: MailboxScope, free_text: &str) -> Vec<ThreadSummary> {
        self.backend.list_threads(&ThreadListQuery {
            scope,
            free_text: free_text.to_string(),
            ..ThreadListQuery::default()
        })
    }

    fn thread(&self, scope: MailboxScope, subject: &str) -> ThreadSummary {
        self.list(scope, "")
            .into_iter()
            .find(|thread| thread.subject == subject)
            .unwrap_or_else(|| panic!("no thread '{subject}' in {scope:?}"))
    }

    fn folder(&self, remote_id: &str) -> Collection {
        self.backend
            .collections(Some(self.account_id))
            .into_iter()
            .find(|folder| folder.remote_id == remote_id)
            .unwrap_or_else(|| panic!("no folder '{remote_id}'"))
    }

    async fn outbox_empties(&self) {
        wait_for_outboxes_empty(
            self.backend.store(),
            self.account_id,
            Duration::from_secs(10),
        )
        .await;
    }
}

const INBOX: MailboxScope = MailboxScope::UnifiedInbox;

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn opening_old_mail_downloads_it_and_its_attachment() {
    let server = MailServer::start().await;
    let old = build_rfc5322_message(&OutgoingMessageDraft {
        message_id: Some("<old@example.com>".to_string()),
        in_reply_to: None,
        references: Vec::new(),
        from: EmailAddress::new(None::<String>, "alice@example.com"),
        to: vec![EmailAddress::new(None::<String>, ME)],
        cc: Vec::new(),
        bcc: Vec::new(),
        reply_to: Vec::new(),
        subject: "Old".to_string(),
        date: Some(Utc::now()),
        text_plain: "The contract is attached".to_string(),
        text_html: None,
        inline_resources: Vec::new(),
        attachments: vec![OutgoingAttachment {
            filename: "contract.pdf".to_string(),
            mime_type: "application/pdf".to_string(),
            bytes: b"%PDF contract".to_vec(),
        }],
        calendar_part: None,
    })
    .expect("build message");
    server.deliver("INBOX", old);
    server.deliver("INBOX", mail("new", "New"));
    let mut imap = imap_config(&server);
    imap.eager_body_messages = 1;
    let app = App::start(imap, quiet_config());
    app.sync().await;
    eventually("older mail to be listed", || {
        (app.list(INBOX, "").len() == 2).then_some(())
    })
    .await;
    assert_eq!(server.body_fetches(), 1);

    let old = app.thread(INBOX, "Old");
    let open = || {
        app.backend
            .load_thread_detail(old.id)
            .expect("open the thread")
    };
    assert_ne!(
        open().messages[0].message.body_cache_state,
        BodyCacheState::BodyCached
    );
    let opened = eventually("the message to be downloaded", || {
        Some(open()).filter(|detail| !detail.attachments.is_empty())
    })
    .await;
    assert!(
        opened.messages[0]
            .ast
            .plain_search_text
            .contains("The contract is attached")
    );
    assert_eq!(
        server.body_fetches(),
        2,
        "one download, however often it is opened"
    );
    assert!(app.thread(INBOX, "Old").has_attachments);

    let attachment = &opened.attachments[0];
    let read_file = || {
        let staged = app
            .backend
            .stage_attachment_for_preview(attachment.id)
            .expect("open the attachment");
        std::fs::read(staged.local_path).expect("read the file")
    };
    assert_eq!(read_file(), b"%PDF contract");
    assert_eq!(server.body_fetches(), 2, "it is in the downloaded message");

    // Without the message and the file on this Mac, the attachment comes from the server, once.
    let store = app.backend.store();
    let message_id = opened.messages[0].message.id;
    let source = store
        .raw_eml_relpath(message_id)
        .expect("read message")
        .expect("the message is stored");
    store.blobs().delete_blob(&source).expect("delete message");
    let staged = app
        .backend
        .stage_attachment_for_preview(attachment.id)
        .expect("open the attachment");
    std::fs::remove_file(&staged.local_path).expect("delete the file");
    assert_eq!(read_file(), b"%PDF contract");
    assert_eq!(read_file(), b"%PDF contract");
    assert_eq!(server.body_fetches(), 3);

    app.backend.trash_thread(old.id).expect("trash");
    app.outbox_empties().await;
    assert!(staged.local_path.exists());
    app.backend
        .delete_thread_forever(old.id)
        .expect("delete forever");
    eventually("the file to be deleted with the message", || {
        (!staged.local_path.exists()).then_some(())
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_list_goes_on_past_500_threads() {
    let server = MailServer::start().await;
    for number in 1..=520 {
        let raw = Mail {
            id: &format!("bulk-{number}"),
            subject: &format!("Message {number:04}"),
            sent_at: Utc::now() - ChronoDuration::minutes(520 - number),
            ..Mail::default()
        }
        .build();
        server.deliver("INBOX", raw);
    }
    let mut imap = imap_config(&server);
    imap.eager_body_messages = 5;
    let app = App::start(imap, quiet_config());
    app.sync().await;
    let inbox = ThreadListQuery::default();
    let first = eventually("the whole folder to be listed", || {
        Some(app.backend.list_threads_page(&inbox, None))
            .filter(|page| page.items.len() == 500 && page.next_cursor.is_some())
    })
    .await;
    assert_eq!(first.items[0].subject, "Message 0520");
    assert_eq!(app.backend.list_threads(&inbox).len(), 500);

    let rest = eventually("the last page", || {
        let page = app
            .backend
            .list_threads_page(&inbox, first.next_cursor.as_ref());
        Some(page).filter(|page| page.items.len() == 20)
    })
    .await;
    assert_eq!(rest.items[0].subject, "Message 0020");
    assert_eq!(rest.items[19].subject, "Message 0001");
    assert!(rest.next_cursor.is_none());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn scrolling_past_the_end_asks_for_older_mail() {
    let server = MailServer::start().await;
    for number in 1..=20 {
        server.deliver(
            "INBOX",
            mail(&format!("m{number}"), &format!("Mail {number:02}")),
        );
    }
    let mut imap = imap_config(&server);
    imap.eager_body_messages = 5;
    let app = App::start(
        imap,
        CoordinatorConfig {
            backfill_pause: Duration::from_secs(3600),
            ..quiet_config()
        },
    );
    app.sync().await;
    assert_eq!(app.list(INBOX, "").len(), 5);
    app.backend.load_older_mail(&ThreadListQuery::default());
    eventually("older mail", || {
        (app.list(INBOX, "").len() == 20).then_some(())
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_search_also_finds_mail_that_only_the_server_has() {
    let server = MailServer::start().await;
    let raw = Mail {
        id: "old",
        subject: "Old plans",
        body: "The codeword is xylophone",
        ..Mail::default()
    }
    .build();
    server.deliver("INBOX", raw);
    for id in ["a", "b", "c"] {
        server.deliver("INBOX", mail(id, id));
    }
    let mut imap = imap_config(&server);
    imap.eager_body_messages = 3;
    let app = App::start(
        imap,
        CoordinatorConfig {
            backfill_pause: Duration::from_secs(3600),
            ..quiet_config()
        },
    );
    app.sync().await;
    assert!(app.list(INBOX, "xylophone").is_empty(), "not on this Mac");
    let found = eventually("the server's answer", || {
        Some(app.list(INBOX, "xylophone")).filter(|found| !found.is_empty())
    })
    .await;
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].subject, "Old plans");
    let last_year = Utc::now() - ChronoDuration::days(365);
    let old = format!("before:{}", last_year.format("%Y-%m-%d"));
    for (rule, is_match) in [
        ("subject:plans", true),
        ("subject:budget", false),
        ("in:inbox", true),
        ("in:sent", false),
        ("in:trash", false),
        (old.as_str(), false),
    ] {
        let found = app.list(INBOX, &format!("xylophone {rule}"));
        assert_eq!(!found.is_empty(), is_match, "{rule}");
    }
    assert_eq!(
        server.commands("UID SEARCH UNDELETED TEXT"),
        3,
        "once in each folder that is searched"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn folder_actions_and_their_undo_reach_the_server() {
    let server = MailServer::start().await;
    server.add_folder("Projects", None);
    for id in ["project", "junk", "trash-1", "trash-2"] {
        server.deliver("INBOX", mail(id, id));
    }
    let app = App::start(imap_config(&server), quiet_config());
    app.sync().await;
    let backend = &app.backend;
    let projects = app.folder("Projects");
    let in_projects = MailboxScope::AccountCollection(app.account_id, projects.id);
    let spam = MailboxScope::AccountCollection(app.account_id, app.folder("Junk").id);

    let moved = backend
        .move_thread(app.thread(INBOX, "project").id, projects.id)
        .expect("move");
    assert_eq!(moved.label, "Moved to Projects");
    assert_eq!(app.list(in_projects, "").len(), 1);
    app.outbox_empties().await;
    assert_eq!(server.count("Projects"), 1);
    backend.undo_mutation(&moved).expect("undo the move");
    app.outbox_empties().await;
    assert_eq!(server.count("Projects"), 0);
    assert_eq!(app.list(INBOX, "").len(), 4);

    let marked = backend
        .set_thread_spam(app.thread(INBOX, "junk").id, true)
        .expect("mark spam");
    app.outbox_empties().await;
    assert_eq!(server.count("Junk"), 1);
    assert_eq!(app.list(spam, "").len(), 1);
    assert_eq!(backend.folder_counts().spam, 1);
    backend.undo_mutation(&marked).expect("undo spam");
    app.outbox_empties().await;
    assert_eq!(server.count("INBOX"), 4);

    server.stop();
    let offline = backend
        .set_thread_spam(app.thread(INBOX, "junk").id, true)
        .expect("mark spam offline");
    eventually("the outbox to report the outage", || {
        backend.outbox_pause(app.account_id)
    })
    .await;
    backend.undo_mutation(&offline).expect("undo offline");
    assert_eq!(app.list(INBOX, "").len(), 4);
    server.restart().await;
    app.sync().await;
    assert_eq!(server.count("INBOX"), 4, "an undone change is never sent");

    for subject in ["trash-1", "trash-2", "project"] {
        backend
            .trash_thread(app.thread(INBOX, subject).id)
            .expect("trash");
    }
    app.outbox_empties().await;
    assert_eq!(server.count("Trash"), 3);
    backend
        .delete_thread_forever(app.thread(MailboxScope::UnifiedTrash, "project").id)
        .expect("delete forever");
    assert_eq!(app.list(MailboxScope::UnifiedTrash, "").len(), 2);
    app.outbox_empties().await;
    assert_eq!(server.count("Trash"), 2);
    assert_eq!(backend.empty_trash(None).expect("empty trash"), 2);
    app.outbox_empties().await;
    assert_eq!(server.count("Trash"), 0);
    assert_eq!(server.count("INBOX"), 1);
    app.sync().await;
    assert!(app.list(MailboxScope::UnifiedTrash, "").is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_invitation_is_answered_in_the_reader_of_a_mail_only_account() {
    let server = MailServer::start().await;
    let ics = |method: &str, sequence: u32| {
        format!(
            "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:-//Partner//EN\r\nMETHOD:{method}\r\n\
             BEGIN:VEVENT\r\nUID:demo@partner.io\r\nSEQUENCE:{sequence}\r\n\
             DTSTAMP:20261220T080000Z\r\nDTSTART:20270110T100000Z\r\n\
             DTEND:20270110T110000Z\r\nSUMMARY:Demo\r\nORGANIZER:mailto:alice@example.com\r\n\
             ATTENDEE;PARTSTAT=NEEDS-ACTION;RSVP=TRUE:mailto:{ME}\r\n\
             END:VEVENT\r\nEND:VCALENDAR\r\n"
        )
    };
    let deliver = |id: &str, method: ItipMethod, ics: String| {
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
    };
    deliver("Invitation", ItipMethod::Request, ics("REQUEST", 0));
    let app = App::start(imap_config(&server), quiet_config());
    app.sync().await;
    let card = || {
        let thread = app.thread(INBOX, "Invitation");
        app.backend
            .load_thread_detail(thread.id)
            .and_then(|detail| detail.correlated_invite)
            .expect("the mail shows an invitation")
    };
    assert_eq!((card().event_id, card().calendar_id), (None, None));
    assert_eq!(card().self_rsvp, Some(RsvpStatus::NeedsAction));

    let respond = || {
        let invite = card();
        app.backend.respond_to_invite(InviteRsvpAction {
            account_id: invite.account_id,
            message_id: invite.source_message_id.expect("the mail"),
            ical_uid: invite.ical_uid,
            response: RsvpStatus::Accepted,
        })
    };
    respond().expect("accept");
    assert_eq!(card().self_rsvp, Some(RsvpStatus::Accepted));
    app.outbox_empties().await;
    let sent = server.sent();
    assert_eq!(sent.len(), 1);
    let reply = parse_mime_message(&sent[0]).expect("parse the reply");
    assert_eq!(reply.calendar_parts[0].method, Some(ItipMethod::Reply));

    deliver("Off", ItipMethod::Cancel, ics("CANCEL", 1));
    app.sync().await;
    assert!(card().is_cancelled);
    let refused = respond().expect_err("there is nothing left to accept");
    assert!(refused.message().contains("cancelled"), "{refused}");
}

fn mark_not_spam(app: &App, thread_id: ThreadId) -> UndoReceipt {
    app.backend
        .set_thread_spam(thread_id, false)
        .expect("not spam")
}

fn move_to_inbox(app: &App, thread_id: ThreadId) -> UndoReceipt {
    app.backend
        .move_thread(thread_id, app.folder("INBOX").id)
        .expect("move")
}

/// Files a spam message whose conversation is also in the inbox as "Not Spam", then undoes it.
async fn undoing_not_spam_restores_both_folders(
    not_spam: fn(&App, ThreadId) -> UndoReceipt,
    spam_is_older: bool,
    is_sent: bool,
) {
    let server = MailServer::start().await;
    let (root_folder, reply_folder) = if spam_is_older {
        ("Junk", "INBOX")
    } else {
        ("INBOX", "Junk")
    };
    let root = Mail {
        id: "root",
        subject: "Plan",
        ..Mail::default()
    };
    let reply = Mail {
        id: "reply",
        subject: "Re: Plan",
        in_reply_to: Some("root"),
        sent_at: root.sent_at + ChronoDuration::minutes(1),
        ..Mail::default()
    };
    server.deliver(root_folder, root.build());
    server.deliver(reply_folder, reply.build());
    let app = App::start(imap_config(&server), quiet_config());
    app.sync().await;
    let spam = MailboxScope::AccountCollection(app.account_id, app.folder("Junk").id);
    let listed = |scope| -> Vec<(String, u32)> {
        app.list(scope, "")
            .into_iter()
            .map(|thread| (thread.subject, thread.message_count))
            .collect()
    };
    let (inbox_subject, spam_subject) = if spam_is_older {
        ("Re: Plan", "Plan")
    } else {
        ("Plan", "Re: Plan")
    };
    let before = [inbox_subject, spam_subject].map(|subject| vec![(subject.to_string(), 1)]);
    assert_eq!([listed(INBOX), listed(spam)], before);

    if !is_sent {
        server.stop();
    }
    let receipt = not_spam(&app, app.list(spam, "")[0].id);
    let [inbox, junk] = [listed(INBOX), listed(spam)];
    assert_eq!((inbox.len(), inbox[0].1), (1, 2), "one conversation");
    assert!(junk.is_empty());
    if is_sent {
        app.outbox_empties().await;
        assert_eq!((server.count("INBOX"), server.count("Junk")), (2, 0));
    } else {
        eventually("the outbox to report the outage", || {
            app.backend.outbox_pause(app.account_id)
        })
        .await;
    }

    let events = app.backend.subscribe_dirty();
    app.backend.undo_mutation(&receipt).expect("undo");
    assert_eq!([listed(INBOX), listed(spam)], before, "right after undo");
    let mut refreshed = Vec::new();
    while let Ok(event) = events.try_recv() {
        if let DirtyEvent::ThreadsChanged { thread_ids, .. } = event {
            refreshed.extend(thread_ids);
        }
    }
    for scope in [INBOX, spam] {
        let thread = &app.list(scope, "")[0];
        assert!(
            refreshed.contains(&thread.id),
            "'{}' is stale",
            thread.subject
        );
    }

    if !is_sent {
        server.restart().await;
    }
    app.outbox_empties().await;
    app.sync().await;
    assert_eq!((server.count("INBOX"), server.count("Junk")), (1, 1));
    assert_eq!([listed(INBOX), listed(spam)], before, "after a sync");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn undoing_a_sent_not_spam_leaves_a_newer_inbox_reply() {
    undoing_not_spam_restores_both_folders(mark_not_spam, true, true).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn undoing_a_sent_not_spam_leaves_an_older_inbox_parent() {
    undoing_not_spam_restores_both_folders(mark_not_spam, false, true).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn undoing_a_waiting_not_spam_leaves_a_newer_inbox_reply() {
    undoing_not_spam_restores_both_folders(mark_not_spam, true, false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn undoing_a_waiting_not_spam_leaves_an_older_inbox_parent() {
    undoing_not_spam_restores_both_folders(mark_not_spam, false, false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn undoing_a_sent_move_out_of_spam_leaves_the_inbox_message() {
    for spam_is_older in [true, false] {
        undoing_not_spam_restores_both_folders(move_to_inbox, spam_is_older, true).await;
    }
}
