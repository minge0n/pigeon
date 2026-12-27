mod support;

use std::fs;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use chrono::{DateTime, Duration, SubsecRound, TimeZone, Utc};
use pigeon_connector::cal_store_adapter::PimStoreCalendarAdapter;
use pigeon_connector::caldav::{CalDavConfig, CalDavConnector};
use pigeon_connector::coordinator::{AccountCoordinator, CoordinatorCalendar, CoordinatorConfig};
use pigeon_connector::driver::{
    CalendarExpansionWindow, CalendarStorePort, CalendarSyncDriver, InMemoryConnectorStore,
};
use pigeon_connector::fake::FakeMailConnector;
use pigeon_connector::{InviteAnswer, InviteAnswerError, answer_invite};
use pigeon_core::ical::{ParsedIcalEvent, Tz, parse_icalendar};
use pigeon_core::mime::{OutgoingMessageDraft, build_rfc5322_message, parse_mime_message};
use pigeon_core::model::{
    Account, AccountId, AccountSettings, BodyCacheState, Calendar, CalendarCapabilities,
    CalendarEvent, Collection, CollectionId, CollectionKind, DirtyEvent, EmailAddress, EventId,
    EventStatus, InviteLink, ItipMethod, Message, MessageId, OutboxOp, OutboxStatus,
    ProviderCapabilities, ProviderKind, RecurrenceScope, RsvpStatus, SyncState, SystemRole,
    ThreadId,
};
use pigeon_core::recurrence::{
    EventDraft, EventSeries, NewEventIds, OccurrenceWindow, SeriesError,
};
use pigeon_store::keychain::MemoryCredentialVault;
use pigeon_store::outbox::CalendarRsvpRequest;
use pigeon_store::writer::{IngestMessage, MailSyncBatch, PimStore, StoreConfig};
use pigeon_store::{CalendarRangeQuery, CalendarSeriesKey, InviteKey, StoreError};
use support::caldav_server::{CalDavServer, Reported};
use support::imap_server::MailServer;
use support::{Client, ME, eventually, imap_config, open_store, open_store_in, quiet_config};
use wiremock::matchers::{body_string_contains, header, method, path};
use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

fn series_key(event: &CalendarEvent) -> CalendarSeriesKey {
    CalendarSeriesKey {
        account_id: event.account_id,
        calendar_id: event.calendar_id,
        ical_uid: event.ical_uid.clone(),
    }
}

fn occurrence_window(window: CalendarExpansionWindow) -> OccurrenceWindow {
    OccurrenceWindow {
        start: window.window_start,
        end: window.window_end,
        display_tz: window.display_tz,
    }
}

struct TestDir(PathBuf);

impl TestDir {
    fn new(prefix: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("gpui-mail-{prefix}-{}", AccountId::new_v7()));
        fs::create_dir_all(&dir).expect("create test dir");
        Self(dir)
    }

    fn path(&self) -> &PathBuf {
        &self.0
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn open_caldav_store(prefix: &str) -> (TestDir, PimStore, AccountId, CollectionId) {
    let dir = TestDir::new(prefix);
    let config = StoreConfig::new(dir.path().join("caldav.sqlite"), dir.path().join("blobs"));
    let store = PimStore::open(config, Arc::new(MemoryCredentialVault::new())).expect("open store");

    let account_id = AccountId::new_v7();
    let inbox_id = CollectionId::new_v7();
    store
        .upsert_account(&Account {
            id: account_id,
            provider: ProviderKind::ImapSmtpCalDav,
            primary_email: "me@example.com".to_string(),
            display_name: "Mingeon".to_string(),
            accent_color_hex: 0x0078D4,
            mail_sync_cursor: Default::default(),
            mail_capabilities: ProviderCapabilities::imap_smtp_default(),
            cal_capabilities: CalendarCapabilities::caldav_default(),
            settings: AccountSettings::default(),
            created_at: Utc.timestamp_millis_opt(1_700_000_000_000).unwrap(),
        })
        .expect("upsert account");

    store
        .upsert_collection(&Collection {
            id: inbox_id,
            account_id,
            remote_id: "INBOX".to_string(),
            display_name: "Inbox".to_string(),
            kind: CollectionKind::ImapFolder,
            system_role: Some(SystemRole::Inbox),
            unread_threads: 0,
            total_threads: 0,
            imap_uid_validity: None,
            imap_uid_next: None,
            imap_highest_modseq: None,
            imap_min_synced_uid: None,
            path: Default::default(),
        })
        .expect("upsert inbox");

    (dir, store, account_id, inbox_id)
}

async fn mount_standard_discovery(
    mock_server: &MockServer,
    dav_header: &str,
    supports_sync_collection: bool,
) {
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
          <D:href>mailto:me@example.com</D:href>
          <D:href>mailto:me.alias@work.example.com</D:href>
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

    Mock::given(method("OPTIONS"))
        .and(path("/calendars/me/"))
        .respond_with(ResponseTemplate::new(200).insert_header("DAV", dav_header))
        .mount(mock_server)
        .await;

    let report_set_xml = if supports_sync_collection {
        "<D:supported-report-set><D:supported-report><D:report><D:sync-collection/></D:report></D:supported-report></D:supported-report-set>"
    } else {
        "<D:supported-report-set/>"
    };

    Mock::given(method("PROPFIND"))
        .and(path("/calendars/me/"))
        .and(header("Depth", "1"))
        .respond_with(
            ResponseTemplate::new(207)
                .insert_header("Content-Type", "application/xml; charset=utf-8")
                .set_body_string(format!(
                    r#"<?xml version="1.0" encoding="utf-8"?>
<D:multistatus xmlns:D="DAV:" xmlns:C="urn:ietf:params:xml:ns:caldav" xmlns:A="http://apple.com/ns/ical/">
  <D:response>
    <D:href>/calendars/me/work/</D:href>
    <D:propstat>
      <D:prop>
        <D:resourcetype><D:collection/><C:calendar/></D:resourcetype>
        <D:displayname>Work</D:displayname>
        <A:calendar-color>#1a73e8</A:calendar-color>
        {report_set_xml}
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

fn sample_caldav_event_ics(uid: &str, summary: &str, partstat: &str, extra_x_prop: &str) -> String {
    format!(
        concat!(
            "BEGIN:VCALENDAR\r\n",
            "VERSION:2.0\r\n",
            "PRODID:-//TestServer//CalDAV//EN\r\n",
            "BEGIN:VEVENT\r\n",
            "UID:{uid}\r\n",
            "SEQUENCE:1\r\n",
            "DTSTAMP:20260501T090000Z\r\n",
            "DTSTART:20260510T100000Z\r\n",
            "DTEND:20260510T110000Z\r\n",
            "SUMMARY:{summary}\r\n",
            "ORGANIZER;CN=\"Alice Org\":mailto:organizer@acme.io\r\n",
            "ATTENDEE;CN=\"Mingeon Alias\";PARTSTAT={partstat};RSVP=TRUE:MAILTO:Me.Alias@Work.Example.COM\r\n",
            "ATTENDEE;CN=\"Bob Peer\";PARTSTAT=ACCEPTED:mailto:bob@acme.io\r\n",
            "{extra_x_prop}",
            "BEGIN:VALARM\r\n",
            "ACTION:DISPLAY\r\n",
            "TRIGGER:-PT15M\r\n",
            "DESCRIPTION:Reminder\r\n",
            "END:VALARM\r\n",
            "END:VEVENT\r\n",
            "END:VCALENDAR\r\n",
        ),
        uid = uid,
        summary = summary,
        partstat = partstat,
        extra_x_prop = extra_x_prop,
    )
}

#[tokio::test]
async fn well_known_discovery_sync_collection_delta_and_valid_sync_token_recovery() {
    let mock_server = MockServer::start().await;
    let (_dir, store, account_id, _inbox) = open_caldav_store("caldav-sync-coll");
    let adapter = Arc::new(PimStoreCalendarAdapter::new(store.clone()));

    mount_standard_discovery(
        &mock_server,
        "1, 2, calendar-access, calendar-auto-schedule",
        true,
    )
    .await;

    let ev1_ics = sample_caldav_event_ics(
        "ev1@acme.io",
        "Initial Planning",
        "NEEDS-ACTION",
        "X-APPLE-STRUCTURED-LOCATION:geo:37.5,127.0\r\n",
    );
    let ev2_ics = sample_caldav_event_ics("ev2@acme.io", "Follow-up Review", "ACCEPTED", "");

    // 1. Initial sync-collection (empty <D:sync-token/>).
    Mock::given(method("REPORT"))
        .and(path("/calendars/me/work/"))
        .and(body_string_contains("sync-collection"))
        .and(body_string_contains("<D:sync-token/>"))
        .respond_with(
            ResponseTemplate::new(207)
                .insert_header("Content-Type", "application/xml; charset=utf-8")
                .set_body_string(
                    r#"<?xml version="1.0" encoding="utf-8"?>
<D:multistatus xmlns:D="DAV:">
  <D:response>
    <D:href>/calendars/me/work/ev1.ics</D:href>
    <D:propstat>
      <D:prop><D:getetag>"etag-1"</D:getetag></D:prop>
      <D:status>HTTP/1.1 200 OK</D:status>
    </D:propstat>
  </D:response>
  <D:sync-token>https://cal.example.com/sync/tok-1</D:sync-token>
</D:multistatus>"#,
                ),
        )
        .up_to_n_times(1)
        .mount(&mock_server)
        .await;

    Mock::given(method("REPORT"))
        .and(path("/calendars/me/work/"))
        .and(body_string_contains("calendar-multiget"))
        .and(body_string_contains("/calendars/me/work/ev1.ics"))
        .respond_with(
            ResponseTemplate::new(207)
                .insert_header("Content-Type", "application/xml; charset=utf-8")
                .set_body_string(format!(
                    r#"<?xml version="1.0" encoding="utf-8"?>
<D:multistatus xmlns:D="DAV:" xmlns:C="urn:ietf:params:xml:ns:caldav">
  <D:response>
    <D:href>/calendars/me/work/ev1.ics</D:href>
    <D:propstat>
      <D:prop>
        <D:getetag>"etag-1"</D:getetag>
        <C:calendar-data>{ev1_ics}</C:calendar-data>
      </D:prop>
      <D:status>HTTP/1.1 200 OK</D:status>
    </D:propstat>
  </D:response>
</D:multistatus>"#
                )),
        )
        .expect(1)
        .mount(&mock_server)
        .await;

    let mut caldav = CalDavConnector::new(
        CalDavConfig::basic(mock_server.uri(), "me@example.com", "secret").with_insecure_http(true),
        account_id,
        "me@example.com",
    )
    .expect("create caldav connector")
    .with_pim_store_adapter(adapter.clone());

    let info = caldav.discover().await.expect("discover caldav");
    assert_eq!(info.principal_href, "/principals/me/");
    assert_eq!(info.calendar_home_set_href, "/calendars/me/");
    assert!(info.supports_calendar_auto_schedule);
    assert!(
        info.calendar_user_address_set
            .iter()
            .any(|a| a.eq_ignore_ascii_case("mailto:me.alias@work.example.com"))
    );
    assert!(caldav.capabilities().supports_caldav_auto_schedule);

    let window = CalendarExpansionWindow {
        window_start: Utc.with_ymd_and_hms(2026, 5, 1, 0, 0, 0).unwrap(),
        window_end: Utc.with_ymd_and_hms(2026, 5, 31, 0, 0, 0).unwrap(),
        display_tz: Tz::UTC,
    };

    let reports = caldav
        .sync_all_calendars(adapter.as_ref(), window)
        .await
        .expect("bootstrap sync");
    assert_eq!(reports.len(), 1);
    assert_eq!(reports[0].upserted_events, 1);

    let cal = store
        .get_calendar_by_remote_id(account_id, "/calendars/me/work/")
        .expect("get cal")
        .expect("exists");
    assert_eq!(
        cal.sync_token_or_ctag.as_deref(),
        Some("https://cal.example.com/sync/tok-1")
    );
    let stored_ev1 = store
        .get_calendar_event_by_remote(cal.id, "/calendars/me/work/ev1.ics")
        .expect("get ev1")
        .expect("ev1 persisted");
    let raw_blob = adapter
        .read_ics_blob(stored_ev1.raw_ics_relpath.as_deref().expect("blob relpath"))
        .await
        .expect("read lossless blob");
    assert!(raw_blob.contains("X-APPLE-STRUCTURED-LOCATION:geo:37.5,127.0"));
    assert!(raw_blob.contains("BEGIN:VALARM"));

    // 2. Delta sync-collection with tok-1 -> adds ev2.ics, deletes ev1.ics.
    Mock::given(method("REPORT"))
        .and(path("/calendars/me/work/"))
        .and(body_string_contains("https://cal.example.com/sync/tok-1"))
        .respond_with(
            ResponseTemplate::new(207)
                .insert_header("Content-Type", "application/xml; charset=utf-8")
                .set_body_string(
                    r#"<?xml version="1.0" encoding="utf-8"?>
<D:multistatus xmlns:D="DAV:">
  <D:response>
    <D:href>/calendars/me/work/ev2.ics</D:href>
    <D:propstat>
      <D:prop><D:getetag>"etag-2"</D:getetag></D:prop>
      <D:status>HTTP/1.1 200 OK</D:status>
    </D:propstat>
  </D:response>
  <D:response>
    <D:href>/calendars/me/work/ev1.ics</D:href>
    <D:status>HTTP/1.1 404 Not Found</D:status>
  </D:response>
  <D:sync-token>https://cal.example.com/sync/tok-2</D:sync-token>
</D:multistatus>"#,
                ),
        )
        .expect(1)
        .mount(&mock_server)
        .await;

    Mock::given(method("REPORT"))
        .and(path("/calendars/me/work/"))
        .and(body_string_contains("calendar-multiget"))
        .and(body_string_contains("/calendars/me/work/ev2.ics"))
        .respond_with(
            ResponseTemplate::new(207)
                .insert_header("Content-Type", "application/xml; charset=utf-8")
                .set_body_string(format!(
                    r#"<?xml version="1.0" encoding="utf-8"?>
<D:multistatus xmlns:D="DAV:" xmlns:C="urn:ietf:params:xml:ns:caldav">
  <D:response>
    <D:href>/calendars/me/work/ev2.ics</D:href>
    <D:propstat>
      <D:prop>
        <D:getetag>"etag-2"</D:getetag>
        <C:calendar-data>{ev2_ics}</C:calendar-data>
      </D:prop>
      <D:status>HTTP/1.1 200 OK</D:status>
    </D:propstat>
  </D:response>
</D:multistatus>"#
                )),
        )
        .mount(&mock_server)
        .await;

    let delta = caldav
        .sync_calendar_with_store(adapter.as_ref(), "/calendars/me/work/", window)
        .await
        .expect("delta sync");
    assert_eq!(delta.upserted_events, 1);
    assert_eq!(delta.deleted_events, 1);

    let events_after_delta = store.list_calendar_events(cal.id).expect("list events");
    assert_eq!(events_after_delta.len(), 1);
    assert_eq!(events_after_delta[0].ical_uid, "ev2@acme.io");

    // 3. Expired sync-token (403 valid-sync-token) -> automatic full resync recovery.
    Mock::given(method("REPORT"))
        .and(path("/calendars/me/work/"))
        .and(body_string_contains("https://cal.example.com/sync/tok-2"))
        .respond_with(
            ResponseTemplate::new(403)
                .insert_header("Content-Type", "application/xml; charset=utf-8")
                .set_body_string(r#"<?xml version="1.0"?><D:error xmlns:D="DAV:"><D:valid-sync-token/></D:error>"#),
        )
        .expect(1)
        .mount(&mock_server)
        .await;

    Mock::given(method("REPORT"))
        .and(path("/calendars/me/work/"))
        .and(body_string_contains("<D:sync-token/>"))
        .respond_with(
            ResponseTemplate::new(207)
                .insert_header("Content-Type", "application/xml; charset=utf-8")
                .set_body_string(
                    r#"<?xml version="1.0" encoding="utf-8"?>
<D:multistatus xmlns:D="DAV:">
  <D:response>
    <D:href>/calendars/me/work/ev2.ics</D:href>
    <D:propstat>
      <D:prop><D:getetag>"etag-2"</D:getetag></D:prop>
      <D:status>HTTP/1.1 200 OK</D:status>
    </D:propstat>
  </D:response>
  <D:sync-token>https://cal.example.com/sync/tok-3</D:sync-token>
</D:multistatus>"#,
                ),
        )
        .expect(1)
        .mount(&mock_server)
        .await;

    let recovered = caldav
        .sync_calendar_with_store(adapter.as_ref(), "/calendars/me/work/", window)
        .await
        .expect("recover from expired sync token");
    assert_eq!(recovered.upserted_events, 1);
    let cal_final = store.get_calendar(cal.id).expect("get").expect("exists");
    assert_eq!(
        cal_final.sync_token_or_ctag.as_deref(),
        Some("https://cal.example.com/sync/tok-3")
    );
}

#[tokio::test]
async fn ctag_and_etag_fallback_syncs_only_changed_resources_and_short_circuits_unchanged_ctag() {
    let mock_server = MockServer::start().await;
    let (_dir, store, account_id, _inbox) = open_caldav_store("caldav-ctag");
    let adapter = Arc::new(PimStoreCalendarAdapter::new(store.clone()));

    mount_standard_discovery(&mock_server, "1, 2, calendar-access", false).await;

    let ev_a = sample_caldav_event_ics("a@acme.io", "Event A", "ACCEPTED", "");
    let ev_b_v1 = sample_caldav_event_ics("b@acme.io", "Event B v1", "ACCEPTED", "");
    let ev_b_v2 = sample_caldav_event_ics("b@acme.io", "Event B v2", "TENTATIVE", "");

    // Initial CTag = ctag-1.
    Mock::given(method("PROPFIND"))
        .and(path("/calendars/me/work/"))
        .and(header("Depth", "0"))
        .and(body_string_contains("getctag"))
        .respond_with(
            ResponseTemplate::new(207)
                .insert_header("Content-Type", "application/xml; charset=utf-8")
                .set_body_string(
                    r#"<?xml version="1.0" encoding="utf-8"?>
<D:multistatus xmlns:D="DAV:" xmlns:CS="http://calendarserver.org/ns/">
  <D:response>
    <D:href>/calendars/me/work/</D:href>
    <D:propstat>
      <D:prop><CS:getctag>ctag-1</CS:getctag></D:prop>
      <D:status>HTTP/1.1 200 OK</D:status>
    </D:propstat>
  </D:response>
</D:multistatus>"#,
                ),
        )
        .up_to_n_times(2)
        .mount(&mock_server)
        .await;

    Mock::given(method("PROPFIND"))
        .and(path("/calendars/me/work/"))
        .and(header("Depth", "1"))
        .respond_with(
            ResponseTemplate::new(207)
                .insert_header("Content-Type", "application/xml; charset=utf-8")
                .set_body_string(
                    r#"<?xml version="1.0" encoding="utf-8"?>
<D:multistatus xmlns:D="DAV:">
  <D:response>
    <D:href>/calendars/me/work/</D:href>
    <D:propstat>
      <D:prop><D:resourcetype><D:collection/></D:resourcetype></D:prop>
      <D:status>HTTP/1.1 200 OK</D:status>
    </D:propstat>
  </D:response>
  <D:response>
    <D:href>/calendars/me/work/a.ics</D:href>
    <D:propstat>
      <D:prop><D:getetag>"e-a1"</D:getetag><D:getcontenttype>text/calendar</D:getcontenttype><D:resourcetype/></D:prop>
      <D:status>HTTP/1.1 200 OK</D:status>
    </D:propstat>
  </D:response>
  <D:response>
    <D:href>/calendars/me/work/b.ics</D:href>
    <D:propstat>
      <D:prop><D:getetag>"e-b1"</D:getetag><D:getcontenttype>text/calendar</D:getcontenttype><D:resourcetype/></D:prop>
      <D:status>HTTP/1.1 200 OK</D:status>
    </D:propstat>
  </D:response>
</D:multistatus>"#,
                ),
        )
        .up_to_n_times(1)
        .mount(&mock_server)
        .await;

    Mock::given(method("REPORT"))
        .and(path("/calendars/me/work/"))
        .and(body_string_contains("calendar-multiget"))
        .and(body_string_contains("/calendars/me/work/a.ics"))
        .and(body_string_contains("/calendars/me/work/b.ics"))
        .respond_with(
            ResponseTemplate::new(207)
                .insert_header("Content-Type", "application/xml; charset=utf-8")
                .set_body_string(format!(
                    r#"<?xml version="1.0" encoding="utf-8"?>
<D:multistatus xmlns:D="DAV:" xmlns:C="urn:ietf:params:xml:ns:caldav">
  <D:response>
    <D:href>/calendars/me/work/a.ics</D:href>
    <D:propstat>
      <D:prop><D:getetag>"e-a1"</D:getetag><C:calendar-data>{ev_a}</C:calendar-data></D:prop>
      <D:status>HTTP/1.1 200 OK</D:status>
    </D:propstat>
  </D:response>
  <D:response>
    <D:href>/calendars/me/work/b.ics</D:href>
    <D:propstat>
      <D:prop><D:getetag>"e-b1"</D:getetag><C:calendar-data>{ev_b_v1}</C:calendar-data></D:prop>
      <D:status>HTTP/1.1 200 OK</D:status>
    </D:propstat>
  </D:response>
</D:multistatus>"#
                )),
        )
        .expect(1)
        .mount(&mock_server)
        .await;

    let mut caldav = CalDavConnector::new(
        CalDavConfig::basic(mock_server.uri(), "me@example.com", "secret").with_insecure_http(true),
        account_id,
        "me@example.com",
    )
    .expect("create connector")
    .with_pim_store_adapter(adapter.clone());

    let window = CalendarExpansionWindow {
        window_start: Utc.with_ymd_and_hms(2026, 5, 1, 0, 0, 0).unwrap(),
        window_end: Utc.with_ymd_and_hms(2026, 5, 31, 0, 0, 0).unwrap(),
        display_tz: Tz::UTC,
    };

    let reports = caldav
        .sync_all_calendars(adapter.as_ref(), window)
        .await
        .expect("initial ctag sync");
    assert_eq!(reports[0].upserted_events, 2);

    // Second sync with unchanged ctag-1 MUST short-circuit (0 ListResources / 0 multiget).
    let noop = caldav
        .sync_calendar_with_store(adapter.as_ref(), "/calendars/me/work/", window)
        .await
        .expect("unchanged ctag short-circuits");
    assert_eq!(noop.upserted_events, 0);
    assert_eq!(noop.deleted_events, 0);

    // Third sync: ctag advances to ctag-2; a.ics deleted, b.ics ETag changed -> only b.ics fetched.
    Mock::given(method("PROPFIND"))
        .and(path("/calendars/me/work/"))
        .and(header("Depth", "0"))
        .and(body_string_contains("getctag"))
        .respond_with(
            ResponseTemplate::new(207)
                .insert_header("Content-Type", "application/xml; charset=utf-8")
                .set_body_string(
                    r#"<?xml version="1.0" encoding="utf-8"?>
<D:multistatus xmlns:D="DAV:" xmlns:CS="http://calendarserver.org/ns/">
  <D:response>
    <D:href>/calendars/me/work/</D:href>
    <D:propstat>
      <D:prop><CS:getctag>ctag-2</CS:getctag></D:prop>
      <D:status>HTTP/1.1 200 OK</D:status>
    </D:propstat>
  </D:response>
</D:multistatus>"#,
                ),
        )
        .expect(1)
        .mount(&mock_server)
        .await;

    Mock::given(method("PROPFIND"))
        .and(path("/calendars/me/work/"))
        .and(header("Depth", "1"))
        .respond_with(
            ResponseTemplate::new(207)
                .insert_header("Content-Type", "application/xml; charset=utf-8")
                .set_body_string(
                    r#"<?xml version="1.0" encoding="utf-8"?>
<D:multistatus xmlns:D="DAV:">
  <D:response>
    <D:href>/calendars/me/work/b.ics</D:href>
    <D:propstat>
      <D:prop><D:getetag>"e-b2"</D:getetag><D:getcontenttype>text/calendar</D:getcontenttype><D:resourcetype/></D:prop>
      <D:status>HTTP/1.1 200 OK</D:status>
    </D:propstat>
  </D:response>
</D:multistatus>"#,
                ),
        )
        .expect(1)
        .mount(&mock_server)
        .await;

    Mock::given(method("REPORT"))
        .and(path("/calendars/me/work/"))
        .and(body_string_contains("calendar-multiget"))
        .and(body_string_contains("/calendars/me/work/b.ics"))
        .respond_with(
            ResponseTemplate::new(207)
                .insert_header("Content-Type", "application/xml; charset=utf-8")
                .set_body_string(format!(
                    r#"<?xml version="1.0" encoding="utf-8"?>
<D:multistatus xmlns:D="DAV:" xmlns:C="urn:ietf:params:xml:ns:caldav">
  <D:response>
    <D:href>/calendars/me/work/b.ics</D:href>
    <D:propstat>
      <D:prop><D:getetag>"e-b2"</D:getetag><C:calendar-data>{ev_b_v2}</C:calendar-data></D:prop>
      <D:status>HTTP/1.1 200 OK</D:status>
    </D:propstat>
  </D:response>
</D:multistatus>"#
                )),
        )
        .expect(1)
        .mount(&mock_server)
        .await;

    let updated = caldav
        .sync_calendar_with_store(adapter.as_ref(), "/calendars/me/work/", window)
        .await
        .expect("ctag-2 diff sync");
    assert_eq!(updated.upserted_events, 1);
    assert_eq!(updated.deleted_events, 1);

    let cal = store
        .get_calendar_by_remote_id(account_id, "/calendars/me/work/")
        .expect("get cal")
        .expect("exists");
    let remaining = store.list_calendar_events(cal.id).expect("list");
    assert_eq!(remaining.len(), 1);
    assert_eq!(remaining[0].summary, "Event B v2");
}

#[tokio::test]
async fn if_match_412_refetches_remote_ics_retries_losslessly_and_rolls_back_persistent_conflict() {
    let mock_server = MockServer::start().await;
    let (_dir, store, account_id, _inbox) = open_caldav_store("caldav-412");
    let adapter = Arc::new(PimStoreCalendarAdapter::new(store.clone()));

    mount_standard_discovery(
        &mock_server,
        "1, 2, calendar-access, calendar-auto-schedule",
        true,
    )
    .await;

    let initial_ics = sample_caldav_event_ics(
        "conflict-ev@acme.io",
        "Design Sync",
        "NEEDS-ACTION",
        "X-CUSTOM-ORIG:alpha\r\n",
    );
    let remote_updated_ics = sample_caldav_event_ics(
        "conflict-ev@acme.io",
        "Design Sync",
        "NEEDS-ACTION",
        "X-REMOTE-IPHONE:preserve-after-412\r\n",
    );

    // Seed calendar & event in local store via sync-collection.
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
    <D:href>/calendars/me/work/conflict.ics</D:href>
    <D:propstat>
      <D:prop><D:getetag>"etag-1"</D:getetag></D:prop>
      <D:status>HTTP/1.1 200 OK</D:status>
    </D:propstat>
  </D:response>
  <D:sync-token>tok-1</D:sync-token>
</D:multistatus>"#,
                ),
        )
        .up_to_n_times(1)
        .mount(&mock_server)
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
    <D:href>/calendars/me/work/conflict.ics</D:href>
    <D:propstat>
      <D:prop><D:getetag>"etag-1"</D:getetag><C:calendar-data>{initial_ics}</C:calendar-data></D:prop>
      <D:status>HTTP/1.1 200 OK</D:status>
    </D:propstat>
  </D:response>
</D:multistatus>"#
                )),
        )
        .up_to_n_times(1)
        .mount(&mock_server)
        .await;

    let mut caldav = CalDavConnector::new(
        CalDavConfig::basic(mock_server.uri(), "me@example.com", "secret").with_insecure_http(true),
        account_id,
        "me@example.com",
    )
    .expect("connector")
    .with_pim_store_adapter(adapter.clone());

    let window = CalendarExpansionWindow {
        window_start: Utc.with_ymd_and_hms(2026, 5, 1, 0, 0, 0).unwrap(),
        window_end: Utc.with_ymd_and_hms(2026, 5, 31, 0, 0, 0).unwrap(),
        display_tz: Tz::UTC,
    };
    caldav
        .sync_all_calendars(adapter.as_ref(), window)
        .await
        .expect("seed sync");

    let cal = store
        .get_calendar_by_remote_id(account_id, "/calendars/me/work/")
        .expect("get cal")
        .expect("exists");
    let ev = store
        .get_calendar_event_by_remote(cal.id, "/calendars/me/work/conflict.ics")
        .expect("get ev")
        .expect("exists");

    // 1. Local edit enqueued with stale If-Match: "etag-1" -> 412 -> refetch -> lossless retry with "etag-2"!
    Mock::given(method("PUT"))
        .and(path("/calendars/me/work/conflict.ics"))
        .and(header("If-Match", "\"etag-1\""))
        .respond_with(ResponseTemplate::new(412))
        .expect(1)
        .mount(&mock_server)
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
    <D:href>/calendars/me/work/conflict.ics</D:href>
    <D:propstat>
      <D:prop><D:getetag>"etag-2"</D:getetag><C:calendar-data>{remote_updated_ics}</C:calendar-data></D:prop>
      <D:status>HTTP/1.1 200 OK</D:status>
    </D:propstat>
  </D:response>
</D:multistatus>"#
                )),
        )
        .expect(1)
        .mount(&mock_server)
        .await;

    Mock::given(method("PUT"))
        .and(path("/calendars/me/work/conflict.ics"))
        .and(header("If-Match", "\"etag-2\""))
        .and(body_string_contains("SUMMARY:Design Sync (Renamed)"))
        .and(body_string_contains("X-REMOTE-IPHONE:preserve-after-412"))
        .and(body_string_contains("BEGIN:VALARM"))
        .respond_with(ResponseTemplate::new(204).insert_header("ETag", "\"etag-3\""))
        .expect(1)
        .mount(&mock_server)
        .await;

    store
        .change_calendar_series(series_key(&ev), occurrence_window(window), |series| {
            let members = series
                .into_members()
                .into_iter()
                .map(|mut member| {
                    member.event.summary = "Design Sync (Renamed)".to_string();
                    member
                })
                .collect();
            Ok(EventSeries::from_members(members))
        })
        .expect("rename locally");

    let drained = drain(&mut caldav, &adapter).await;
    assert_eq!(drained, 1);

    let after_retry = store
        .get_calendar_event(ev.id)
        .expect("get ev")
        .expect("exists");
    assert_eq!(after_retry.remote_etag.as_deref(), Some("\"etag-3\""));

    // 2. Persistent 412 (retry disabled) on RSVP rolls back local optimistic RSVP state cleanly.
    let mut no_retry_caldav = CalDavConnector::new(
        CalDavConfig::basic(mock_server.uri(), "me@example.com", "secret")
            .with_insecure_http(true)
            .with_retry_once_on_412(false),
        account_id,
        "me@example.com",
    )
    .expect("connector")
    .with_pim_store_adapter(adapter.clone());
    no_retry_caldav.discover().await.expect("discover");

    Mock::given(method("PUT"))
        .and(path("/calendars/me/work/conflict.ics"))
        .and(header("If-Match", "\"etag-3\""))
        .respond_with(ResponseTemplate::new(412))
        .expect(1)
        .mount(&mock_server)
        .await;

    store
        .enqueue_calendar_rsvp(CalendarRsvpRequest {
            account_id,
            calendar_id: cal.id,
            event_id: ev.id,
            ical_uid: "conflict-ev@acme.io".to_string(),
            sequence: 1,
            scope: RecurrenceScope::EntireSeries,
            response: RsvpStatus::Declined,
            comment: None,
            source_message_id: None,
        })
        .expect("enqueue rsvp");

    assert_eq!(
        store.get_calendar_event(ev.id).unwrap().unwrap().self_rsvp,
        Some(RsvpStatus::Declined)
    );
    drain(&mut no_retry_caldav, &adapter).await;
    assert_eq!(
        store.get_calendar_event(ev.id).unwrap().unwrap().self_rsvp,
        Some(RsvpStatus::NeedsAction)
    );
}

#[tokio::test]
async fn dual_path_rsvp_auto_schedule_puts_caldav_only_and_emits_zero_smtp_replies() {
    let mock_server = MockServer::start().await;
    let (_dir, store, account_id, _inbox) = open_caldav_store("caldav-auto-sched");
    let adapter = Arc::new(PimStoreCalendarAdapter::new(store.clone()));

    mount_standard_discovery(
        &mock_server,
        "1, 2, calendar-access, calendar-auto-schedule",
        true,
    )
    .await;

    let remote_ics = sample_caldav_event_ics(
        "auto-rsvp@acme.io",
        "Auto-Scheduled Sync",
        "NEEDS-ACTION",
        "X-APPLE-TRAVEL-ADVISORY-BEHAVIOR:AUTOMATIC\r\n",
    );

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
    <D:href>/calendars/me/work/auto.ics</D:href>
    <D:propstat>
      <D:prop><D:getetag>"etag-auto-1"</D:getetag></D:prop>
      <D:status>HTTP/1.1 200 OK</D:status>
    </D:propstat>
  </D:response>
  <D:sync-token>tok-auto-1</D:sync-token>
</D:multistatus>"#,
                ),
        )
        .expect(1)
        .mount(&mock_server)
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
    <D:href>/calendars/me/work/auto.ics</D:href>
    <D:propstat>
      <D:prop><D:getetag>"etag-auto-1"</D:getetag><C:calendar-data>{remote_ics}</C:calendar-data></D:prop>
      <D:status>HTTP/1.1 200 OK</D:status>
    </D:propstat>
  </D:response>
</D:multistatus>"#
                )),
        )
        .expect(1)
        .mount(&mock_server)
        .await;

    Mock::given(method("PUT"))
        .and(path("/calendars/me/work/auto.ics"))
        .and(header("If-Match", "\"etag-auto-1\""))
        .and(body_string_contains("PARTSTAT=ACCEPTED"))
        .and(body_string_contains(
            "X-APPLE-TRAVEL-ADVISORY-BEHAVIOR:AUTOMATIC",
        ))
        .and(body_string_contains("BEGIN:VALARM"))
        .respond_with(ResponseTemplate::new(204).insert_header("ETag", "\"etag-auto-2\""))
        .expect(1)
        .mount(&mock_server)
        .await;

    let mut caldav = CalDavConnector::new(
        CalDavConfig::basic(mock_server.uri(), "me@example.com", "secret").with_insecure_http(true),
        account_id,
        "me@example.com",
    )
    .expect("connector")
    .with_pim_store_adapter(adapter.clone());

    let window = CalendarExpansionWindow {
        window_start: Utc.with_ymd_and_hms(2026, 5, 1, 0, 0, 0).unwrap(),
        window_end: Utc.with_ymd_and_hms(2026, 5, 31, 0, 0, 0).unwrap(),
        display_tz: Tz::UTC,
    };
    caldav
        .sync_all_calendars(adapter.as_ref(), window)
        .await
        .expect("sync");
    assert!(caldav.capabilities().supports_caldav_auto_schedule);

    let cal = store
        .get_calendar_by_remote_id(account_id, "/calendars/me/work/")
        .expect("cal")
        .expect("exists");
    let ev = store
        .get_calendar_event_by_remote(cal.id, "/calendars/me/work/auto.ics")
        .expect("ev")
        .expect("exists");

    store
        .enqueue_calendar_rsvp(CalendarRsvpRequest {
            account_id,
            calendar_id: cal.id,
            event_id: ev.id,
            ical_uid: "auto-rsvp@acme.io".to_string(),
            sequence: 1,
            scope: RecurrenceScope::EntireSeries,
            response: RsvpStatus::Accepted,
            comment: None,
            source_message_id: None,
        })
        .expect("enqueue rsvp");

    let drained = drain(&mut caldav, &adapter).await;
    assert_eq!(drained, 1);

    // Path 1 invariant: server advertises calendar-auto-schedule -> ZERO SMTP METHOD:REPLY queued!
    let mail_outbox = store
        .list_pending_mail_outbox(account_id)
        .expect("list mail outbox");
    assert!(
        mail_outbox.is_empty(),
        "auto-scheduling CalDAV server must emit 0 SMTP METHOD:REPLY emails, found: {mail_outbox:?}"
    );
}

#[tokio::test]
async fn dual_path_rsvp_without_auto_schedule_imports_email_ics_and_enqueues_rfc6047_smtp_reply() {
    let mock_server = MockServer::start().await;
    let (_dir, store, account_id, inbox_id) = open_caldav_store("caldav-imip-fallback");
    let adapter = Arc::new(PimStoreCalendarAdapter::new(store.clone()));

    mount_standard_discovery(&mock_server, "1, 2, calendar-access", true).await;

    // Initial calendar is empty (invite arrived ONLY via email!).
    Mock::given(method("REPORT"))
        .and(path("/calendars/me/work/"))
        .and(body_string_contains("sync-collection"))
        .respond_with(
            ResponseTemplate::new(207)
                .insert_header("Content-Type", "application/xml; charset=utf-8")
                .set_body_string(
                    r#"<?xml version="1.0" encoding="utf-8"?>
<D:multistatus xmlns:D="DAV:">
  <D:sync-token>tok-empty-1</D:sync-token>
</D:multistatus>"#,
                ),
        )
        .expect(1)
        .mount(&mock_server)
        .await;

    // Non-auto-schedule RSVP must import the event via PUT (If-None-Match: *) with RECURRENCE-ID & PARTSTAT=DECLINED.
    Mock::given(method("PUT"))
        .and(path("/calendars/me/work/weekly-imip-99_acme.io.ics"))
        .and(header("If-None-Match", "*"))
        .and(body_string_contains("RECURRENCE-ID:20260517T100000Z"))
        .and(body_string_contains("PARTSTAT=DECLINED"))
        .and(body_string_contains("X-MICROSOFT-CDO-BUSYSTATUS:BUSY"))
        .respond_with(ResponseTemplate::new(201).insert_header("ETag", "\"etag-imported-1\""))
        .expect(1)
        .mount(&mock_server)
        .await;

    let mut caldav = CalDavConnector::new(
        CalDavConfig::basic(mock_server.uri(), "me@example.com", "secret").with_insecure_http(true),
        account_id,
        "me@example.com",
    )
    .expect("connector")
    .with_pim_store_adapter(adapter.clone());

    let window = CalendarExpansionWindow {
        window_start: Utc.with_ymd_and_hms(2026, 5, 1, 0, 0, 0).unwrap(),
        window_end: Utc.with_ymd_and_hms(2026, 5, 31, 0, 0, 0).unwrap(),
        display_tz: Tz::UTC,
    };
    caldav
        .sync_all_calendars(adapter.as_ref(), window)
        .await
        .expect("sync empty cal");
    assert!(!caldav.capabilities().supports_caldav_auto_schedule);

    let cal = store
        .get_calendar_by_remote_id(account_id, "/calendars/me/work/")
        .expect("cal")
        .expect("exists");

    // Seed inbound email carrying the .ics invite (not yet on CalDAV).
    let thread_id = ThreadId::new_v7();
    let message_id = MessageId::new_v7();
    let t0 = Utc.with_ymd_and_hms(2026, 5, 10, 10, 0, 0).unwrap();
    let occ2 = t0 + Duration::days(7);

    store
        .apply_mail_sync_batch(
            account_id,
            MailSyncBatch {
                upserted_messages: vec![IngestMessage {
                    message: Message {
                        id: message_id,
                        thread_id,
                        account_id,
                        remote_id: "imap-invite-1".to_string(),
                        rfc_message_id: Some("<weekly-invite-99@acme.io>".to_string()),
                        header_fingerprint: "fp-imip-99".to_string(),
                        orphaned_at: None,
                        in_reply_to: None,
                        references: Vec::new(),
                        from: vec![EmailAddress::new(Some("Alice Org"), "organizer@acme.io")],
                        to: vec![EmailAddress::new(Some("Mingeon"), "me@example.com")],
                        cc: Vec::new(),
                        bcc: Vec::new(),
                        reply_to: Vec::new(),
                        subject: "Invitation: Weekly Staff".to_string(),
                        novel_snippet: "Weekly staff invite".to_string(),
                        plain_search_text: "Weekly staff invite".to_string(),
                        sent_at: t0,
                        received_at: t0,
                        is_unread: true,
                        is_starred: false,
                        is_draft: false,
                        is_optimistic_send: false,
                        body_cache_state: BodyCacheState::BodyCached,
                        sanitized_html_relpath: None,
                        quoted_html_relpath: None,
                        raw_eml_relpath: None,
                    },
                    remote_thread_id: Some("t-imip-99".to_string()),
                    collection_ids: vec![(inbox_id, None)],
                    attachments: Vec::new(),
                    invite_links: Vec::new(),
                }],
                ..Default::default()
            },
        )
        .expect("seed mail");

    let email_invite_ics = concat!(
        "BEGIN:VCALENDAR\r\n",
        "VERSION:2.0\r\n",
        "PRODID:-//Acme//Calendar//EN\r\n",
        "METHOD:REQUEST\r\n",
        "BEGIN:VEVENT\r\n",
        "UID:weekly-imip-99@acme.io\r\n",
        "SEQUENCE:2\r\n",
        "DTSTAMP:20260501T090000Z\r\n",
        "DTSTART:20260510T100000Z\r\n",
        "DTEND:20260510T110000Z\r\n",
        "RRULE:FREQ=WEEKLY;COUNT=4\r\n",
        "SUMMARY:Weekly Staff\r\n",
        "ORGANIZER;CN=\"Alice Org\":mailto:organizer@acme.io\r\n",
        "ATTENDEE;CN=\"Mingeon Alias\";PARTSTAT=NEEDS-ACTION;RSVP=TRUE:MAILTO:Me.Alias@Work.Example.COM\r\n",
        "ATTENDEE;CN=\"Bob Peer\";PARTSTAT=ACCEPTED:mailto:bob@acme.io\r\n",
        "ATTENDEE;CN=\"Carol Private\";PARTSTAT=TENTATIVE:mailto:carol@secret.org\r\n",
        "X-MICROSOFT-CDO-BUSYSTATUS:BUSY\r\n",
        "END:VEVENT\r\n",
        "END:VCALENDAR\r\n",
    );

    adapter
        .correlate_inbound_ics_message(account_id, message_id, thread_id, email_invite_ics)
        .await
        .expect("correlate email invite");

    let ingest_actions = caldav
        .apply_inbound_itip_message(adapter.as_ref(), cal.id, email_invite_ics, window)
        .await
        .expect("ingest inbound email invite locally");
    assert_eq!(ingest_actions.len(), 1);

    let local_events = store
        .get_events_by_ical_uid(account_id, "weekly-imip-99@acme.io")
        .expect("local event exists after inbound iTIP ingest");
    assert_eq!(local_events.len(), 1);
    assert!(
        local_events[0].remote_id_or_href.is_empty(),
        "email-only invite should not yet have a CalDAV remote href before RSVP import"
    );

    // Enqueue single-occurrence Declined RSVP on the email-only invite.
    store
        .enqueue_calendar_rsvp(CalendarRsvpRequest {
            account_id,
            calendar_id: cal.id,
            event_id: local_events[0].id,
            ical_uid: "weekly-imip-99@acme.io".to_string(),
            sequence: 2,
            scope: RecurrenceScope::SingleOccurrence {
                recurrence_id_utc: occ2,
            },
            response: RsvpStatus::Declined,
            comment: Some("Out of office that week".to_string()),
            source_message_id: Some(message_id),
        })
        .expect("enqueue rsvp");

    let drained = drain(&mut caldav, &adapter).await;
    assert_eq!(drained, 1);

    // Path 2 invariant: MUST enqueue exactly 1 Queued SendMessage carrying RFC 6047 METHOD:REPLY to ORGANIZER!
    let mail_outbox = store
        .list_pending_mail_outbox(account_id)
        .expect("list mail outbox");
    assert_eq!(mail_outbox.len(), 1);
    assert_eq!(mail_outbox[0].status, OutboxStatus::Queued);

    let raw_eml_relpath = match &mail_outbox[0].op {
        OutboxOp::SendMessage {
            raw_eml_relpath, ..
        } => raw_eml_relpath.clone(),
        other => panic!("expected SendMessage, got {other:?}"),
    };

    let raw_eml = store
        .blobs()
        .read_raw_eml(&raw_eml_relpath, None)
        .expect("read queued imip reply eml");
    let parsed_email = parse_mime_message(&raw_eml).expect("parse queued imip email");
    assert_eq!(parsed_email.to.len(), 1);
    assert_eq!(parsed_email.to[0].email, "organizer@acme.io");
    assert_eq!(parsed_email.subject, "Declined: Weekly Staff");

    let reply_part = parsed_email
        .calendar_parts
        .iter()
        .find(|p| p.method == Some(ItipMethod::Reply))
        .expect("RFC 6047 text/calendar; method=REPLY part present");
    let unfolded_ics = reply_part.raw_ics.replace("\r\n ", "");
    assert!(unfolded_ics.contains("METHOD:REPLY"));
    assert!(unfolded_ics.contains("RECURRENCE-ID:20260517T100000Z"));
    assert!(unfolded_ics.contains("PARTSTAT=DECLINED"));
    assert!(unfolded_ics.contains("MAILTO:Me.Alias@Work.Example.COM"));
    assert!(!unfolded_ics.contains("bob@acme.io"));
    assert!(!unfolded_ics.contains("carol@secret.org"));

    let reparsed_reply = parse_icalendar(&reply_part.raw_ics).expect("valid reply ics");
    assert_eq!(reparsed_reply.method, Some(ItipMethod::Reply));
    assert_eq!(reparsed_reply.events[0].attendees.len(), 1);
    assert_eq!(
        reparsed_reply.events[0].attendees[0].email,
        "me.alias@work.example.com"
    );
    assert_eq!(
        reparsed_reply.events[0].attendees[0].partstat,
        RsvpStatus::Declined
    );
}

#[tokio::test]
async fn inbound_itip_reply_cancel_persists_to_store_and_delete_sends_if_match_etag() {
    let mock_server = MockServer::start().await;
    let (_dir, store, account_id, _inbox) = open_caldav_store("caldav-itip-delete");
    let adapter = Arc::new(PimStoreCalendarAdapter::new(store.clone()));

    mount_standard_discovery(
        &mock_server,
        "1, 2, calendar-access, calendar-auto-schedule",
        true,
    )
    .await;

    let remote_ics = sample_caldav_event_ics("org-ev@acme.io", "Weekly Review", "ACCEPTED", "");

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
    <D:href>/calendars/me/work/org-ev.ics</D:href>
    <D:propstat>
      <D:prop><D:getetag>"etag-del-1"</D:getetag></D:prop>
      <D:status>HTTP/1.1 200 OK</D:status>
    </D:propstat>
  </D:response>
  <D:sync-token>tok-del-1</D:sync-token>
</D:multistatus>"#,
                ),
        )
        .expect(1)
        .mount(&mock_server)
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
    <D:href>/calendars/me/work/org-ev.ics</D:href>
    <D:propstat>
      <D:prop><D:getetag>"etag-del-1"</D:getetag><C:calendar-data>{remote_ics}</C:calendar-data></D:prop>
      <D:status>HTTP/1.1 200 OK</D:status>
    </D:propstat>
  </D:response>
</D:multistatus>"#
                )),
        )
        .expect(1)
        .mount(&mock_server)
        .await;

    Mock::given(method("DELETE"))
        .and(path("/calendars/me/work/org-ev.ics"))
        .and(header("If-Match", "\"etag-del-1\""))
        .respond_with(ResponseTemplate::new(204))
        .expect(1)
        .mount(&mock_server)
        .await;

    let mut caldav = CalDavConnector::new(
        CalDavConfig::basic(mock_server.uri(), "me@example.com", "secret").with_insecure_http(true),
        account_id,
        "me@example.com",
    )
    .expect("connector")
    .with_pim_store_adapter(adapter.clone());

    let window = CalendarExpansionWindow {
        window_start: Utc.with_ymd_and_hms(2026, 5, 1, 0, 0, 0).unwrap(),
        window_end: Utc.with_ymd_and_hms(2026, 5, 31, 0, 0, 0).unwrap(),
        display_tz: Tz::UTC,
    };
    caldav
        .sync_all_calendars(adapter.as_ref(), window)
        .await
        .expect("sync");

    let cal = store
        .get_calendar_by_remote_id(account_id, "/calendars/me/work/")
        .expect("cal")
        .expect("exists");
    let ev = store
        .get_calendar_event_by_remote(cal.id, "/calendars/me/work/org-ev.ics")
        .expect("ev")
        .expect("exists");

    // Same SEQUENCE (1) with newer DTSTAMP updates Bob's PARTSTAT from ACCEPTED -> DECLINED in SQLite.
    let newer_reply = concat!(
        "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nMETHOD:REPLY\r\n",
        "BEGIN:VEVENT\r\nUID:org-ev@acme.io\r\nSEQUENCE:1\r\nDTSTAMP:20260502T120000Z\r\n",
        "DTSTART:20260510T100000Z\r\nDTEND:20260510T110000Z\r\nSUMMARY:Weekly Review\r\n",
        "ORGANIZER:mailto:organizer@acme.io\r\n",
        "ATTENDEE;PARTSTAT=DECLINED:mailto:bob@acme.io\r\n",
        "END:VEVENT\r\nEND:VCALENDAR\r\n"
    );
    caldav
        .apply_inbound_itip_message(adapter.as_ref(), cal.id, newer_reply, window)
        .await
        .expect("apply newer reply");

    let attendees = store.get_event_attendees(ev.id).expect("attendees");
    let bob = attendees
        .iter()
        .find(|a| a.email == "bob@acme.io")
        .expect("bob");
    assert_eq!(bob.partstat, RsvpStatus::Declined);

    // Enqueue conditional DELETE with If-Match: "etag-del-1" and drain outbox.
    store
        .change_calendar_series(series_key(&ev), occurrence_window(window), |_| {
            Ok(EventSeries::default())
        })
        .expect("delete locally");
    let drained = drain(&mut caldav, &adapter).await;
    assert_eq!(drained, 1);
    assert!(
        store
            .get_calendar_event(ev.id)
            .expect("get deleted")
            .is_none()
    );
}

async fn drain(caldav: &mut CalDavConnector, store: &PimStoreCalendarAdapter) -> usize {
    let drained = caldav
        .drain_calendar_outbox(store, Some(store), Utc::now(), 5)
        .await
        .expect("drain the calendar outbox");
    assert!(drained.interrupted_by.is_none(), "{drained:?}");
    drained.processed
}

/// A CalDAV server with one resource and real `If-Match` / `If-None-Match` rules.
#[derive(Clone, Default)]
struct SingleResourceServer(Arc<Mutex<ResourceState>>);

#[derive(Default)]
struct ResourceState {
    href: String,
    ics: Option<String>,
    version: u32,
    conflicts: u32,
}

impl SingleResourceServer {
    fn ics(&self) -> Option<String> {
        self.0.lock().expect("server state").ics.clone()
    }

    fn edit_elsewhere(&self, edit: impl FnOnce(&str) -> String) {
        let mut state = self.0.lock().expect("server state");
        state.ics = Some(edit(state.ics.as_deref().expect("resource exists")));
        state.version += 1;
    }

    fn conflicts(&self) -> u32 {
        self.0.lock().expect("server state").conflicts
    }
}

impl Respond for SingleResourceServer {
    fn respond(&self, request: &Request) -> ResponseTemplate {
        let mut state = self.0.lock().expect("server state");
        let header = |name: &str| {
            request
                .headers
                .get(name)
                .and_then(|value| value.to_str().ok())
                .map(str::to_string)
        };
        let etag = format!("\"v{}\"", state.version);
        let allowed = match (&state.ics, header("If-Match"), header("If-None-Match")) {
            (Some(_), Some(expected), _) => expected == etag || expected == "*",
            (Some(_), None, None) => true,
            (None, _, Some(_)) => true,
            _ => false,
        };
        match request.method.as_str() {
            "PUT" if allowed => {
                state.href = request.url.path().to_string();
                state.ics = Some(String::from_utf8(request.body.clone()).expect("UTF-8 body"));
                state.version += 1;
                let etag = format!("\"v{}\"", state.version);
                ResponseTemplate::new(201).insert_header("ETag", etag.as_str())
            }
            "DELETE" if allowed => {
                state.ics = None;
                ResponseTemplate::new(204)
            }
            "PUT" | "DELETE" => {
                state.conflicts += 1;
                ResponseTemplate::new(412)
            }
            _ => {
                let resource = state.ics.as_ref().map_or_else(String::new, |ics| {
                    format!(
                        "<D:response><D:href>{}</D:href><D:propstat><D:prop>\
                         <D:getetag>{etag}</D:getetag><C:calendar-data>{ics}</C:calendar-data>\
                         </D:prop><D:status>HTTP/1.1 200 OK</D:status></D:propstat></D:response>",
                        state.href
                    )
                });
                ResponseTemplate::new(207)
                    .insert_header("Content-Type", "application/xml; charset=utf-8")
                    .set_body_string(format!(
                        "<?xml version=\"1.0\" encoding=\"utf-8\"?>\
                         <D:multistatus xmlns:D=\"DAV:\" xmlns:C=\"urn:ietf:params:xml:ns:caldav\">\
                         {resource}<D:sync-token>tok-{}</D:sync-token></D:multistatus>",
                        state.version
                    ))
            }
        }
    }
}

#[tokio::test]
async fn repeating_event_edits_reach_the_server_and_merge_with_other_devices() {
    let mock_server = MockServer::start().await;
    let (_dir, store, account_id, _inbox) = open_caldav_store("caldav-series");
    let adapter = Arc::new(PimStoreCalendarAdapter::new(store.clone()));
    mount_standard_discovery(&mock_server, "1, 2, calendar-access", true).await;
    let server = SingleResourceServer::default();
    Mock::given(wiremock::matchers::any())
        .respond_with(server.clone())
        .mount(&mock_server)
        .await;

    let window = CalendarExpansionWindow {
        window_start: Utc.with_ymd_and_hms(2026, 5, 1, 0, 0, 0).unwrap(),
        window_end: Utc.with_ymd_and_hms(2026, 5, 31, 0, 0, 0).unwrap(),
        display_tz: Tz::Asia__Seoul,
    };
    let mut caldav = CalDavConnector::new(
        CalDavConfig::basic(mock_server.uri(), "me@example.com", "secret").with_insecure_http(true),
        account_id,
        "me@example.com",
    )
    .expect("connector")
    .with_pim_store_adapter(adapter.clone());
    caldav
        .sync_all_calendars(adapter.as_ref(), window)
        .await
        .expect("first sync finds an empty calendar");
    let calendar = store
        .get_calendar_by_remote_id(account_id, "/calendars/me/work/")
        .expect("read calendar")
        .expect("calendar synced");

    let start = Utc.with_ymd_and_hms(2026, 5, 4, 1, 0, 0).unwrap();
    let day = move |offset: i64| start + Duration::days(offset);
    let draft = move |start: chrono::DateTime<Utc>, summary: &str| EventDraft {
        summary: summary.to_string(),
        description: String::new(),
        location: None,
        conference_url: None,
        start_utc: start,
        end_utc: start + Duration::minutes(30),
        is_all_day: false,
        rrule: Some("FREQ=DAILY;COUNT=5".to_string()),
        guests: Vec::new(),
        timezone: Tz::Asia__Seoul,
        self_address: EmailAddress::new(Some("Me"), "me@example.com"),
    };
    let ids = pigeon_core::recurrence::NewEventIds {
        event_id: pigeon_core::model::EventId::new_v7(),
        calendar_id: calendar.id,
        account_id,
    };
    let created = EventSeries::new_event(ids, &draft(start, "Standup"), start).expect("draft");
    let key = series_key(&created.members().next().expect("master").event);
    let edit = |change: Box<dyn FnOnce(&mut EventSeries) + Send>| {
        store
            .change_calendar_series(key.clone(), occurrence_window(window), move |mut series| {
                change(&mut series);
                Ok(series)
            })
            .expect("edit locally")
    };
    let local_starts = || {
        store
            .list_calendar_occurrences(&CalendarRangeQuery {
                window_start: window.window_start,
                window_end: window.window_end,
                visible_only: true,
            })
            .expect("list occurrences")
            .into_iter()
            .map(|occurrence| occurrence.occurrence_start)
            .collect::<Vec<_>>()
    };
    let remote_starts = || {
        let parsed = parse_icalendar(&server.ics().expect("resource")).expect("valid resource");
        let events: Vec<CalendarEvent> = parsed
            .events
            .iter()
            .map(|event| {
                let identity = caldav_identity();
                pigeon_connector::caldav::sync::parsed_event_to_model(
                    event,
                    account_id,
                    calendar.id,
                    "",
                    None,
                    &identity,
                )
                .0
            })
            .collect();
        pigeon_core::ical::expand_events_in_window(
            &events,
            window.window_start,
            window.window_end,
            window.display_tz,
        )
        .expect("expand")
        .into_iter()
        .map(|occurrence| occurrence.occurrence_start)
        .collect::<Vec<_>>()
    };

    // Four edits queue up before the first one is sent.
    edit(Box::new(move |series| *series = created));
    edit(Box::new(move |series| {
        series
            .remove_occurrence(day(1), start)
            .expect("skip Tuesday")
    }));
    edit(Box::new(move |series| {
        let moved = draft(day(2) + Duration::hours(3), "Standup (late)");
        series
            .edit_occurrence(day(2), &moved, start)
            .expect("move Wednesday");
    }));
    edit(Box::new(move |series| {
        let moved = draft(day(3) + Duration::hours(1), "Standup");
        series
            .edit_series(Some(day(3)), &moved, start)
            .expect("move all");
    }));
    let drained = drain(&mut caldav, &adapter).await;
    assert_eq!(drained, 4);
    let hour = Duration::hours(1);
    assert_eq!(
        local_starts(),
        [
            day(0) + hour,
            day(2) + hour * 3,
            day(3) + hour,
            day(4) + hour
        ]
    );
    assert_eq!(remote_starts(), local_starts());
    assert_eq!(
        server.conflicts(),
        0,
        "each edit builds on the previous ETag"
    );

    // Another device renames the series while this one deletes Friday.
    server.edit_elsewhere(|ics| ics.replace("SUMMARY:Standup\r\n", "SUMMARY:Daily sync\r\n"));
    edit(Box::new(move |series| {
        series
            .remove_occurrence(day(4) + hour, start)
            .expect("skip Friday")
    }));
    drain(&mut caldav, &adapter).await;
    assert_eq!(server.conflicts(), 1);
    assert!(
        server
            .ics()
            .expect("resource")
            .contains("SUMMARY:Daily sync")
    );
    assert_eq!(remote_starts(), local_starts());

    // Another device drops the moved Wednesday. The next sync removes the leftover override.
    server.edit_elsewhere(|ics| {
        let first_end = ics.find("END:VEVENT").expect("master") + "END:VEVENT\r\n".len();
        let without_override = format!("{}END:VCALENDAR\r\n", &ics[..first_end]);
        without_override.replace("DTSTAMP", "EXDATE:20260506T020000Z\r\nDTSTAMP")
    });
    caldav
        .sync_all_calendars(adapter.as_ref(), window)
        .await
        .expect("sync");
    assert_eq!(local_starts(), [day(0) + hour, day(3) + hour]);

    edit(Box::new(|series| *series = EventSeries::default()));
    drain(&mut caldav, &adapter).await;
    assert_eq!(server.ics(), None);
    assert!(
        store
            .list_calendar_events(calendar.id)
            .expect("list")
            .is_empty()
    );
}

#[tokio::test]
async fn a_calendar_change_made_offline_waits_and_is_sent_once() {
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .and_then(|listener| listener.local_addr())
        .expect("free port")
        .port();
    let resource = SingleResourceServer::default();
    let start_server = || async {
        let listener = (0..200)
            .find_map(|_| {
                let bound = std::net::TcpListener::bind(("127.0.0.1", port));
                bound
                    .inspect_err(|_| std::thread::sleep(std::time::Duration::from_millis(10)))
                    .ok()
            })
            .expect("listen on the same port");
        let server = MockServer::builder().listener(listener).start().await;
        mount_standard_discovery(&server, "1, 2, calendar-access", true).await;
        Mock::given(wiremock::matchers::any())
            .respond_with(resource.clone())
            .mount(&server)
            .await;
        server
    };
    let (_dir, store, account_id, _inbox) = open_caldav_store("caldav-offline");
    let adapter = Arc::new(PimStoreCalendarAdapter::new(store.clone()));
    let config = CalDavConfig::basic(
        format!("http://127.0.0.1:{port}"),
        "me@example.com",
        "secret",
    )
    .with_insecure_http(true);
    let connector = CalDavConnector::new(config, account_id, "me@example.com")
        .expect("connector")
        .with_pim_store_adapter(adapter.clone());
    let (events_tx, events) = async_channel::unbounded();
    let (handle, _join) = AccountCoordinator::spawn_with_calendar(
        account_id,
        Box::new(FakeMailConnector::seeded_default("me@example.com")),
        Arc::new(InMemoryConnectorStore::new()),
        Some(CoordinatorCalendar {
            connector: Box::new(connector),
            store: adapter,
        }),
        events_tx,
        CoordinatorConfig {
            base_backoff: std::time::Duration::from_millis(10),
            max_backoff: std::time::Duration::from_millis(20),
            ..CoordinatorConfig::default()
        },
    );

    let server = start_server().await;
    handle.sync_now().await.expect("sync");
    while !matches!(
        events.recv().await.expect("the coordinator runs"),
        DirtyEvent::SyncStatusChanged {
            state: SyncState::Idle,
            ..
        }
    ) {}
    let calendar = store
        .get_calendar_by_remote_id(account_id, "/calendars/me/work/")
        .expect("read calendar")
        .expect("calendar synced");
    drop(server);

    let start = Utc::now() + Duration::days(1);
    let draft = EventDraft {
        summary: "Planned offline".to_string(),
        description: String::new(),
        location: None,
        conference_url: None,
        start_utc: start,
        end_utc: start + Duration::minutes(30),
        is_all_day: false,
        rrule: None,
        guests: Vec::new(),
        timezone: Tz::UTC,
        self_address: EmailAddress::new(Some("Me"), "me@example.com"),
    };
    let ids = pigeon_core::recurrence::NewEventIds {
        event_id: pigeon_core::model::EventId::new_v7(),
        calendar_id: calendar.id,
        account_id,
    };
    let created = EventSeries::new_event(ids, &draft, start).expect("draft");
    let key = series_key(&created.members().next().expect("event").event);
    let window = occurrence_window(CalendarExpansionWindow::rolling_around(Utc::now(), Tz::UTC));
    store
        .change_calendar_series(key, window, move |_| Ok(created))
        .expect("create the event");
    handle.flush_outbox().await.expect("flush");
    let pending = || {
        store
            .list_pending_calendar_outbox(account_id)
            .expect("calendar outbox")
    };
    // Far more retries than the five a refused change gets.
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    let (waiting, pause) = loop {
        let waiting = pending();
        let pause = store.outbox_pause(account_id).expect("pause");
        // Between two retries, not during one.
        if let (OutboxStatus::Paused, Some(pause)) = (waiting[0].status, pause) {
            break (waiting, pause);
        }
        assert!(std::time::Instant::now() < deadline, "{waiting:?}");
        tokio::time::sleep(std::time::Duration::from_millis(1)).await;
    };
    assert_eq!(waiting.len(), 1);
    assert_eq!(waiting[0].attempts, 0);
    assert!(!pause.reason.is_empty());
    assert!(resource.ics().is_none());

    let server = start_server().await;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while !pending().is_empty() {
        assert!(std::time::Instant::now() < deadline, "{:?}", pending());
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert!(
        resource
            .ics()
            .is_some_and(|ics| ics.contains("Planned offline"))
    );
    let requests = server.received_requests().await.expect("request log");
    let puts = requests
        .iter()
        .filter(|request| request.method.as_str() == "PUT")
        .count();
    assert_eq!(puts, 1);
    assert!(store.outbox_pause(account_id).expect("pause").is_none());
}

fn caldav_identity() -> pigeon_core::itip::AttendeeIdentitySet {
    pigeon_core::itip::AttendeeIdentitySet::new("me@example.com")
}

// ---------------------------------------------------------------------------
// Mail to the guests of the user's own events (ACT-024)
// ---------------------------------------------------------------------------

const BOB: &str = "bob@acme.io";
const CAROL: &str = "carol@acme.io";
const ONE_CALENDAR: [(&str, Reported); 1] = [(
    "work",
    Reported {
        privileges: None,
        components: None,
    },
)];

fn first_day() -> DateTime<Utc> {
    (Utc::now() + Duration::days(7)).trunc_subsecs(0)
}

fn standup(start: DateTime<Utc>, guests: &[&str]) -> EventDraft {
    EventDraft {
        summary: "Standup".to_string(),
        description: String::new(),
        location: None,
        conference_url: None,
        start_utc: start,
        end_utc: start + Duration::minutes(30),
        is_all_day: false,
        rrule: Some("FREQ=DAILY;COUNT=5".to_string()),
        guests: guests
            .iter()
            .map(|email| EmailAddress::new(None::<String>, *email))
            .collect(),
        timezone: Tz::Asia__Seoul,
        self_address: EmailAddress::new(Some("Me"), ME),
    }
}

/// One mail that reached the SMTP server.
#[derive(Debug)]
struct SentMail {
    method: ItipMethod,
    to: Vec<String>,
    subject: String,
    ics: String,
    events: Vec<ParsedIcalEvent>,
}

impl SentMail {
    fn only_event(&self) -> &ParsedIcalEvent {
        assert_eq!(self.events.len(), 1, "{}", self.ics);
        &self.events[0]
    }
}

fn read_mail(raw: &[u8]) -> SentMail {
    let mail = parse_mime_message(raw).expect("parse mail");
    let part = mail.calendar_parts.first().expect("a text/calendar part");
    let calendar = parse_icalendar(&part.raw_ics).expect("valid iCalendar");
    assert_eq!(part.method, calendar.method, "RFC 6047 section 2.4");
    SentMail {
        method: calendar.method.expect("METHOD"),
        to: mail.to.iter().map(EmailAddress::normalized_email).collect(),
        subject: mail.subject,
        ics: part.raw_ics.replace("\r\n ", ""),
        events: calendar.events,
    }
}

fn calendar_named(client: &Client, name: &str) -> Calendar {
    client
        .store
        .list_calendars(Some(client.account_id))
        .expect("list calendars")
        .into_iter()
        .find(|calendar| calendar.display_name == name)
        .unwrap_or_else(|| panic!("no calendar '{name}'"))
}

fn edit_window() -> OccurrenceWindow {
    occurrence_window(CalendarExpansionWindow::rolling_around(Utc::now(), Tz::UTC))
}

/// An event of the user, edited like the app does it.
struct Meeting<'a> {
    client: &'a Client,
    server: &'a MailServer,
    key: CalendarSeriesKey,
}

impl<'a> Meeting<'a> {
    fn plan(client: &'a Client, server: &'a MailServer, draft: &EventDraft) -> Self {
        let calendar = calendar_named(client, "work");
        let ids = NewEventIds {
            event_id: EventId::new_v7(),
            calendar_id: calendar.id,
            account_id: client.account_id,
        };
        let created = EventSeries::new_event(ids, draft, Utc::now()).expect("valid draft");
        let meeting = Self {
            client,
            server,
            key: series_key(&created.members().next().expect("master").event),
        };
        meeting.edit(move |series| {
            *series = created;
            Ok(())
        });
        meeting
    }

    fn edit(
        &self,
        change: impl FnOnce(&mut EventSeries) -> Result<(), SeriesError> + Send + 'static,
    ) {
        self.client
            .store
            .change_calendar_series(self.key.clone(), edit_window(), move |mut series| {
                change(&mut series)?;
                Ok(series)
            })
            .expect("edit the event");
    }

    /// The mails that go out when the queued edits are sent.
    async fn mail_sent(&self) -> Vec<SentMail> {
        let before = self.server.sent().len();
        self.client.flush().await;
        self.server.sent()[before..]
            .iter()
            .map(|raw| read_mail(raw))
            .collect()
    }

    fn members(&self) -> Vec<CalendarEvent> {
        self.client
            .store
            .list_calendar_events_for_uid_in_calendar(self.key.calendar_id, &self.key.ical_uid)
            .expect("read the series")
    }
}

#[tokio::test]
async fn guests_get_one_correct_mail_for_each_change_of_an_event() {
    let mail = MailServer::start().await;
    let caldav = CalDavServer::start(&ONE_CALENDAR).await;
    let client = Client::connect_with_calendar(&mail, caldav.config());
    client.sync_ok().await;
    let start = first_day();
    let day = move |offset: i64| start + Duration::days(offset);

    let meeting = Meeting::plan(&client, &mail, &standup(start, &[BOB, CAROL]));
    let sent = meeting.mail_sent().await;
    assert_eq!(sent.len(), 1, "one mail for both guests: {sent:#?}");
    assert_eq!(sent[0].method, ItipMethod::Request);
    assert_eq!(sent[0].to, [BOB, CAROL]);
    assert_eq!(sent[0].subject, "Invitation: Standup");
    let created = sent[0].only_event().clone();
    assert_eq!(created.sequence, 0);
    assert_eq!(created.rrule.as_deref(), Some("FREQ=DAILY;COUNT=5"));
    assert_eq!(created.organizer.expect("organizer").email, ME);

    let later = standup(start + Duration::hours(1), &[BOB, CAROL]);
    meeting.edit(move |series| series.edit_series(Some(day(0)), &later, Utc::now()));
    let sent = meeting.mail_sent().await;
    assert_eq!(sent.len(), 1, "{sent:#?}");
    let moved = sent[0].only_event();
    assert_eq!((sent[0].method, moved.sequence), (ItipMethod::Request, 1));
    assert_eq!(moved.start_utc, start + Duration::hours(1));
    assert!(moved.dtstamp_utc >= created.dtstamp_utc);
    let hour = Duration::hours(1);

    let only_bob = standup(start + hour, &[BOB]);
    meeting.edit(move |series| series.edit_series(Some(day(0) + hour), &only_bob, Utc::now()));
    let sent = meeting.mail_sent().await;
    assert_eq!(sent.len(), 2, "{sent:#?}");
    assert_eq!(
        (sent[0].method, &sent[0].to[..]),
        (ItipMethod::Request, &[BOB.to_string()][..])
    );
    assert_eq!(
        (sent[1].method, &sent[1].to[..]),
        (ItipMethod::Cancel, &[CAROL.to_string()][..])
    );
    assert_eq!(sent[1].only_event().sequence, 2);
    assert!(!sent[1].ics.contains(BOB), "Carol's mail is about Carol");

    let mut one_day = standup(day(1) + hour * 3, &[BOB]);
    one_day.summary = "Standup (late)".to_string();
    meeting.edit(move |series| series.edit_occurrence(day(1) + hour, &one_day, Utc::now()));
    let sent = meeting.mail_sent().await;
    assert_eq!(sent.len(), 1, "{sent:#?}");
    let occurrence = sent[0].only_event();
    assert_eq!(sent[0].method, ItipMethod::Request);
    assert_eq!(occurrence.recurrence_id_utc, Some(day(1) + hour));
    assert_eq!(occurrence.start_utc, day(1) + hour * 3);

    meeting.edit(move |series| series.remove_occurrence(day(2) + hour, Utc::now()));
    let sent = meeting.mail_sent().await;
    assert_eq!(sent.len(), 1, "{sent:#?}");
    assert_eq!(sent[0].method, ItipMethod::Cancel);
    assert_eq!(
        sent[0].only_event().recurrence_id_utc,
        Some(day(2) + hour),
        "the rest of the series goes on"
    );

    let last_sequence = meeting
        .members()
        .iter()
        .map(|event| event.sequence)
        .max()
        .expect("the event exists");
    let saved = caldav.resources("work").remove(0);
    assert!(
        saved.contains(&format!("SEQUENCE:{last_sequence}\r\n")),
        "{saved}"
    );
    meeting.edit(|series| {
        *series = EventSeries::default();
        Ok(())
    });
    let sent = meeting.mail_sent().await;
    assert_eq!(sent.len(), 1, "{sent:#?}");
    assert_eq!(
        (sent[0].method, &sent[0].to[..]),
        (ItipMethod::Cancel, &[BOB.to_string()][..])
    );
    let cancelled = sent[0].only_event();
    assert_eq!(cancelled.recurrence_id_utc, None);
    assert_eq!(cancelled.sequence, last_sequence + 1);
    assert_eq!(cancelled.status, EventStatus::Cancelled);
    assert!(caldav.resources("work").is_empty());
}

#[tokio::test]
async fn a_server_that_schedules_itself_leaves_nothing_to_mail() {
    let mail = MailServer::start().await;
    let caldav = CalDavServer::start_scheduling(&ONE_CALENDAR).await;
    let client = Client::connect_with_calendar(&mail, caldav.config());
    client.sync_ok().await;
    let start = first_day();

    let meeting = Meeting::plan(&client, &mail, &standup(start, &[BOB, CAROL]));
    client.flush().await;
    let without_carol = standup(start + Duration::hours(1), &[BOB]);
    meeting.edit(move |series| series.edit_series(Some(start), &without_carol, Utc::now()));
    client.flush().await;
    meeting.edit(|series| {
        *series = EventSeries::default();
        Ok(())
    });
    client.flush().await;

    assert_eq!(caldav.requested("PUT").len(), 2);
    assert_eq!(caldav.requested("DELETE").len(), 1);
    assert!(mail.sent().is_empty(), "the server mails the guests");
    assert_eq!(client.failed_changes(), 0);
}

#[tokio::test]
async fn an_invitation_made_offline_waits_and_goes_out_once_even_after_a_crash() {
    let mail = MailServer::start().await;
    let caldav = CalDavServer::start(&ONE_CALENDAR).await;
    let client = Client::connect_with_calendar(&mail, caldav.config());
    client.sync_ok().await;
    mail.stop();

    let _meeting = Meeting::plan(&client, &mail, &standup(first_day(), &[BOB]));
    let copy_of_the_queue = |sql: &'static str| {
        client
            .store
            .writer()
            .transact(move |tx| Ok((tx.execute_batch(sql)?, Vec::new())))
            .expect("copy the queued change");
    };
    copy_of_the_queue("CREATE TABLE before_the_crash AS SELECT * FROM calendar_outbox");
    client.handle.flush_outbox().await.expect("flush");
    eventually("the invitation to wait for the mail server", || {
        let pending = client
            .store
            .list_pending_mail_outbox(client.account_id)
            .expect("mail outbox");
        (pending.len() == 1 && pending[0].status == OutboxStatus::Paused).then_some(())
    })
    .await;
    assert_eq!(
        caldav.requested("PUT").len(),
        1,
        "the calendar is reachable"
    );
    assert!(mail.sent().is_empty());

    mail.restart().await;
    client.outbox_empties().await;
    assert_eq!(mail.sent().len(), 1);

    // A crash after the upload, but before it was noted, makes the change run again.
    copy_of_the_queue("INSERT INTO calendar_outbox SELECT * FROM before_the_crash");
    client.flush().await;
    assert!(caldav.requested("PUT").len() > 1, "the change ran again");
    assert_eq!(mail.sent().len(), 1, "the guests hear of it once");
}

#[tokio::test]
async fn moving_an_event_to_another_calendar_cancels_nothing() {
    let mail = MailServer::start().await;
    let calendars = [ONE_CALENDAR[0], ("private", Reported::default())];
    let caldav = CalDavServer::start(&calendars).await;
    let client = Client::connect_with_calendar(&mail, caldav.config());
    client.sync_ok().await;
    let meeting = Meeting::plan(&client, &mail, &standup(first_day(), &[BOB]));
    meeting.mail_sent().await;

    let target = CalendarSeriesKey {
        calendar_id: calendar_named(&client, "private").id,
        ..meeting.key.clone()
    };
    let receipts = client
        .store
        .move_calendar_series(meeting.key.clone(), target, edit_window(), Ok)
        .expect("move the event");
    let sent = meeting.mail_sent().await;
    assert!(caldav.resources("work").is_empty());
    assert_eq!(caldav.resources("private").len(), 1);
    assert!(
        sent.iter().all(|mail| mail.method == ItipMethod::Request),
        "{sent:#?}"
    );

    for receipt in receipts.iter().rev() {
        client
            .store
            .undo_calendar_series_change(receipt, edit_window())
            .expect("undo the move");
    }
    let sent = meeting.mail_sent().await;
    assert_eq!(caldav.resources("work").len(), 1);
    assert!(caldav.resources("private").is_empty());
    assert!(
        sent.iter().all(|mail| mail.method == ItipMethod::Request),
        "{sent:#?}"
    );
}

#[tokio::test]
async fn an_undone_deletion_invites_the_guests_again_with_a_newer_revision() {
    let mail = MailServer::start().await;
    let caldav = CalDavServer::start(&ONE_CALENDAR).await;
    let client = Client::connect_with_calendar(&mail, caldav.config());
    client.sync_ok().await;
    let meeting = Meeting::plan(&client, &mail, &standup(first_day(), &[BOB]));
    meeting.mail_sent().await;

    let deletion = client
        .store
        .change_calendar_series(meeting.key.clone(), edit_window(), |_| {
            Ok(EventSeries::default())
        })
        .expect("delete");
    let cancelled = meeting.mail_sent().await.remove(0);
    client
        .store
        .undo_calendar_series_change(&deletion, edit_window())
        .expect("undo");
    let restored = meeting.mail_sent().await.remove(0);
    assert_eq!(cancelled.method, ItipMethod::Cancel);
    assert_eq!(restored.method, ItipMethod::Request);
    assert!(
        restored.only_event().sequence > cancelled.only_event().sequence,
        "a guest's calendar ignores anything that is not newer than the cancellation"
    );
}

fn itip_mail(id: &str, from: &str, to: &str, method: ItipMethod, ics: &str) -> Vec<u8> {
    build_rfc5322_message(&OutgoingMessageDraft {
        message_id: Some(format!("<{id}@example.com>")),
        in_reply_to: None,
        references: Vec::new(),
        from: EmailAddress::new(None::<String>, from),
        to: vec![EmailAddress::new(None::<String>, to)],
        cc: Vec::new(),
        bcc: Vec::new(),
        reply_to: Vec::new(),
        subject: format!("Mail {id}"),
        date: Some(Utc::now()),
        text_plain: "An invitation".to_string(),
        text_html: None,
        inline_resources: Vec::new(),
        attachments: Vec::new(),
        calendar_part: Some((method, ics.to_string())),
    })
    .expect("build mail")
}

#[tokio::test]
async fn replies_reach_the_event_and_the_users_own_cancel_does_not() {
    let mail = MailServer::start().await;
    let caldav = CalDavServer::start(&ONE_CALENDAR).await;
    let client = Client::connect_with_calendar(&mail, caldav.config());
    client.sync_ok().await;
    let start = first_day();
    let meeting = Meeting::plan(&client, &mail, &standup(start, &[BOB, CAROL]));
    let invitation = meeting.mail_sent().await.remove(0);
    meeting.edit(move |series| series.remove_occurrence(start + Duration::days(1), Utc::now()));
    meeting.mail_sent().await;
    let only_bob = standup(start, &[BOB]);
    meeting.edit(move |series| series.edit_series(Some(start), &only_bob, Utc::now()));
    let sent = meeting.mail_sent().await;
    let removal = sent
        .iter()
        .find(|mail| mail.method == ItipMethod::Cancel)
        .expect("Carol is taken off the list");

    // The calendar brings the same revision that Carol's mail has.
    client.sync_ok().await;

    // Bob answered the first invitation before the other changes, and never got the revision that
    // skipped a day.
    let reply = invitation
        .ics
        .replace("METHOD:REQUEST", "METHOD:REPLY")
        .lines()
        .filter(|line| !line.starts_with("ATTENDEE") || line.contains(BOB))
        .map(|line| match line.starts_with("DTSTAMP") {
            true => "DTSTAMP:20260101T000000Z\r\n".to_string(),
            false => line.replace("NEEDS-ACTION", "ACCEPTED") + "\r\n",
        })
        .collect::<String>();
    mail.deliver(
        "INBOX",
        itip_mail("reply", BOB, ME, ItipMethod::Reply, &reply),
    );
    // Another computer of the user saved its copy of the mail to Carol.
    mail.deliver(
        "Sent",
        itip_mail("own", ME, CAROL, ItipMethod::Cancel, &removal.ics),
    );
    client.sync_ok().await;

    let event = meeting.members().remove(0);
    assert_eq!(event.status, EventStatus::Confirmed);
    let bob = client
        .store
        .get_event_attendees(event.id)
        .expect("attendees")
        .into_iter()
        .find(|attendee| attendee.email == BOB)
        .expect("Bob is invited");
    assert_eq!(bob.partstat, RsvpStatus::Accepted);
    assert!(
        meeting.mail_sent().await.is_empty(),
        "an answer is no news for the other guests"
    );
    let saved = caldav.resources("work").remove(0);
    assert!(
        saved.contains(&format!("PARTSTAT=ACCEPTED;RSVP=TRUE:mailto:{BOB}")),
        "{saved}"
    );
}

// ---------------------------------------------------------------------------
// Answers without a calendar (ACT-025)
// ---------------------------------------------------------------------------

const ALICE: &str = "alice@partner.io";
const DEMO_UID: &str = "demo-1@partner.io";

fn demo_ics(method: &str, sequence: u32, dtstamp: &str) -> String {
    format!(
        "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:-//Partner//EN\r\nMETHOD:{method}\r\n\
         BEGIN:VEVENT\r\nUID:{DEMO_UID}\r\nSEQUENCE:{sequence}\r\nDTSTAMP:{dtstamp}\r\n\
         DTSTART:20270110T100000Z\r\nDTEND:20270110T110000Z\r\nSUMMARY:Demo\r\n\
         ORGANIZER;CN=Alice:mailto:{ALICE}\r\n\
         ATTENDEE;PARTSTAT=NEEDS-ACTION;RSVP=TRUE:mailto:{ME}\r\n\
         ATTENDEE;PARTSTAT=ACCEPTED:mailto:{BOB}\r\n\
         END:VEVENT\r\nEND:VCALENDAR\r\n"
    )
}

fn deliver_demo(server: &MailServer, id: &str, method: ItipMethod, sequence: u32, dtstamp: &str) {
    let ics = demo_ics(method.as_str(), sequence, dtstamp);
    server.deliver("INBOX", itip_mail(id, ALICE, ME, method, &ics));
}

fn invitation(client: &Client, subject: &str) -> InviteLink {
    client
        .detail(client.thread(subject).id)
        .invite_links
        .remove(0)
}

fn answer(client: &Client, subject: &str, response: RsvpStatus) -> Result<(), InviteAnswerError> {
    let link = invitation(client, subject);
    let answer = InviteAnswer {
        account_id: client.account_id,
        message_id: link.message_id,
        ical_uid: link.ical_uid,
        response,
    };
    answer_invite(&client.store, &answer, Utc::now())
}

fn shown_answer(client: &Client, subject: &str) -> Option<RsvpStatus> {
    let status = client
        .store
        .invite_status(&InviteKey::of(&invitation(client, subject)))
        .expect("invite status");
    let in_list = client.thread(subject).invite_rsvp_status;
    if let Some(rsvp) = status.rsvp {
        assert_eq!(in_list, Some(rsvp), "the list and the reader agree");
    }
    in_list
}

#[tokio::test]
async fn a_mail_only_account_answers_and_keeps_the_answer_across_a_restart() {
    let server = MailServer::start().await;
    deliver_demo(&server, "first", ItipMethod::Request, 1, "20261220T080000Z");
    let (dir, store, account_id) = open_store();
    let client = Client::resume(store, account_id, imap_config(&server), quiet_config());
    client.sync_ok().await;
    assert_eq!(
        shown_answer(&client, "Mail first"),
        Some(RsvpStatus::NeedsAction)
    );

    answer(&client, "Mail first", RsvpStatus::Accepted).expect("accept");
    assert_eq!(
        shown_answer(&client, "Mail first"),
        Some(RsvpStatus::Accepted),
        "at once, before the mail is out"
    );
    client.flush().await;
    let sent: Vec<SentMail> = server.sent().iter().map(|raw| read_mail(raw)).collect();
    assert_eq!(sent.len(), 1);
    assert_eq!(
        (sent[0].method, &sent[0].to[..]),
        (ItipMethod::Reply, &[ALICE.to_string()][..])
    );
    let accepted = sent[0].only_event().clone();
    assert_eq!((accepted.uid.as_str(), accepted.sequence), (DEMO_UID, 1));
    assert_eq!(accepted.attendees.len(), 1, "only the user's own answer");
    assert_eq!(accepted.attendees[0].email, ME);
    assert_eq!(accepted.attendees[0].partstat, RsvpStatus::Accepted);
    client.quit().await;

    let store = open_store_in(&dir);
    let client = Client::resume(store, account_id, imap_config(&server), quiet_config());
    assert_eq!(
        shown_answer(&client, "Mail first"),
        Some(RsvpStatus::Accepted)
    );
    client.sync_ok().await;
    assert_eq!(
        shown_answer(&client, "Mail first"),
        Some(RsvpStatus::Accepted)
    );
    answer(&client, "Mail first", RsvpStatus::Accepted).expect("accept again");
    client.flush().await;
    assert_eq!(server.sent().len(), 1, "a second click sends nothing");

    let mut last_dtstamp = accepted.dtstamp_utc;
    for response in [RsvpStatus::Tentative, RsvpStatus::Declined] {
        let before = server.sent().len();
        answer(&client, "Mail first", response).expect("change the answer");
        client.flush().await;
        let sent = server.sent();
        assert_eq!(sent.len(), before + 1);
        let reply = read_mail(&sent[before]);
        assert_eq!(reply.only_event().attendees[0].partstat, response);
        assert!(reply.only_event().dtstamp_utc > last_dtstamp);
        last_dtstamp = reply.only_event().dtstamp_utc;
    }
    assert_eq!(
        shown_answer(&client, "Mail first"),
        Some(RsvpStatus::Declined)
    );
    assert!(
        client
            .store
            .list_calendars(Some(account_id))
            .expect("calendars")
            .is_empty(),
        "nothing made up a calendar"
    );
    client.quit().await;
}

#[tokio::test]
async fn the_organizers_newest_message_decides_where_an_invitation_stands() {
    let server = MailServer::start().await;
    deliver_demo(&server, "first", ItipMethod::Request, 1, "20261220T080000Z");
    let client = Client::connect(&server);
    client.sync_ok().await;
    answer(&client, "Mail first", RsvpStatus::Accepted).expect("accept");
    client.flush().await;

    // Older mail can arrive later. It changes nothing.
    deliver_demo(&server, "older", ItipMethod::Request, 0, "20261219T080000Z");
    client.sync_ok().await;
    assert_eq!(
        shown_answer(&client, "Mail first"),
        Some(RsvpStatus::Accepted)
    );

    deliver_demo(&server, "moved", ItipMethod::Request, 2, "20261221T080000Z");
    client.sync_ok().await;
    for subject in ["Mail first", "Mail moved"] {
        assert_eq!(
            shown_answer(&client, subject),
            Some(RsvpStatus::NeedsAction)
        );
    }
    answer(&client, "Mail first", RsvpStatus::Tentative).expect("answer from the old mail");
    client.flush().await;
    let sent = server.sent();
    assert_eq!(sent.len(), 2);
    assert_eq!(
        read_mail(&sent[1]).only_event().sequence,
        2,
        "the reply is to the newest revision"
    );

    deliver_demo(&server, "off", ItipMethod::Cancel, 3, "20261222T080000Z");
    client.sync_ok().await;
    let status = client
        .store
        .invite_status(&InviteKey::of(&invitation(&client, "Mail moved")))
        .expect("invite status");
    assert!(status.is_cancelled);
    let refused = answer(&client, "Mail moved", RsvpStatus::Accepted);
    assert!(
        matches!(refused, Err(InviteAnswerError::Cancelled)),
        "{refused:?}"
    );
    client.flush().await;
    assert_eq!(server.sent().len(), 2);
}

#[tokio::test]
async fn an_answer_puts_an_unsynced_event_in_a_calendar_when_there_is_one() {
    for schedules_itself in [false, true] {
        let server = MailServer::start().await;
        let caldav = if schedules_itself {
            CalDavServer::start_scheduling(&ONE_CALENDAR).await
        } else {
            CalDavServer::start(&ONE_CALENDAR).await
        };
        // The first sync reads the mail before it knows of any calendar.
        deliver_demo(&server, "first", ItipMethod::Request, 1, "20261220T080000Z");
        let client = Client::connect_with_calendar(&server, caldav.config());
        client.sync_ok().await;
        assert!(
            client
                .store
                .get_events_by_ical_uid(client.account_id, DEMO_UID)
                .expect("events")
                .is_empty()
        );

        answer(&client, "Mail first", RsvpStatus::Accepted).expect("accept");
        client.flush().await;
        let saved = caldav.resources("work");
        assert_eq!(saved.len(), 1);
        assert!(
            saved[0].contains(&format!("PARTSTAT=ACCEPTED:mailto:{ME}")),
            "{}",
            saved[0]
        );
        let expected_mail = usize::from(!schedules_itself);
        assert_eq!(
            server.sent().len(),
            expected_mail,
            "exactly one reply in all"
        );
        assert_eq!(
            shown_answer(&client, "Mail first"),
            Some(RsvpStatus::Accepted)
        );
    }
}

#[tokio::test]
async fn an_answer_to_one_occurrence_leaves_the_series_alone() {
    let whole = demo_ics("REQUEST", 1, "20261220T080000Z")
        .replace("SUMMARY:", "RRULE:FREQ=WEEKLY;COUNT=4\r\nSUMMARY:");
    let one_day = demo_ics("REQUEST", 2, "20261221T080000Z").replace(
        "DTSTART:20270110T100000Z\r\nDTEND:20270110T110000Z",
        "RECURRENCE-ID:20270117T100000Z\r\nDTSTART:20270117T140000Z\r\nDTEND:20270117T150000Z",
    );
    let second_week = Utc.with_ymd_and_hms(2027, 1, 17, 10, 0, 0).single();
    for has_calendar in [false, true] {
        let server = MailServer::start().await;
        let caldav = CalDavServer::start(&ONE_CALENDAR).await;
        let client = if has_calendar {
            Client::connect_with_calendar(&server, caldav.config())
        } else {
            Client::connect(&server)
        };
        client.sync_ok().await;
        for (id, ics) in [("series", &whole), ("one-day", &one_day)] {
            server.deliver("INBOX", itip_mail(id, ALICE, ME, ItipMethod::Request, ics));
            client.sync_ok().await;
        }

        answer(&client, "Mail series", RsvpStatus::Accepted).expect("accept the series");
        client.flush().await;
        answer(&client, "Mail one-day", RsvpStatus::Declined).expect("decline one day");
        client.flush().await;
        let sent = server.sent();
        assert_eq!(sent.len(), 2, "calendar: {has_calendar}");
        for (raw, recurrence_id, sequence) in [(&sent[0], None, 1), (&sent[1], second_week, 2)] {
            let reply = read_mail(raw);
            assert_eq!(reply.only_event().recurrence_id_utc, recurrence_id);
            assert_eq!(reply.only_event().sequence, sequence);
        }
        let shown = |subject| shown_answer(&client, subject);
        assert_eq!(shown("Mail series"), Some(RsvpStatus::Accepted));
        assert_eq!(shown("Mail one-day"), Some(RsvpStatus::Declined));
        if !has_calendar {
            continue;
        }
        let saved = parse_icalendar(&caldav.resources("work")[0]).expect("valid resource");
        let answers: Vec<_> = saved
            .events
            .iter()
            .map(|event| (event.recurrence_id_utc, event.start_utc, partstat(event)))
            .collect();
        let first_week = second_week.expect("valid time") - Duration::days(7);
        let moved_to = second_week.expect("valid time") + Duration::hours(4);
        assert_eq!(
            answers,
            [
                (None, first_week, RsvpStatus::Accepted),
                (second_week, moved_to, RsvpStatus::Declined),
            ]
        );
    }
}

fn partstat(event: &ParsedIcalEvent) -> RsvpStatus {
    event
        .attendees
        .iter()
        .find(|attendee| attendee.email == ME)
        .expect("the user is invited")
        .partstat
}

#[tokio::test]
async fn accepting_a_rescheduled_event_brings_the_new_time_to_the_calendar() {
    let server = MailServer::start().await;
    let caldav = CalDavServer::start(&ONE_CALENDAR).await;
    let own_copy = demo_ics("", 1, "20261220T080000Z")
        .replace("METHOD:\r\n", "")
        .replace(
            "END:VEVENT",
            "X-NOTE:mine\r\nBEGIN:VALARM\r\nACTION:DISPLAY\r\nTRIGGER:-PT5M\r\n\
             DESCRIPTION:Demo\r\nEND:VALARM\r\nEND:VEVENT",
        );
    caldav.save("work", "demo.ics", &own_copy);
    let client = Client::connect_with_calendar(&server, caldav.config());
    client.sync_ok().await;
    let moved = demo_ics("REQUEST", 2, "20261221T080000Z")
        .replace("20270110T100000Z", "20270111T090000Z")
        .replace("20270110T110000Z", "20270111T100000Z");
    server.deliver(
        "INBOX",
        itip_mail("moved", ALICE, ME, ItipMethod::Request, &moved),
    );
    client.sync_ok().await;

    answer(&client, "Mail moved", RsvpStatus::Accepted).expect("accept the new time");
    client.flush().await;
    let saved = caldav.resources("work").remove(0);
    let event = parse_icalendar(&saved)
        .expect("valid resource")
        .events
        .remove(0);
    assert_eq!(
        Some(event.start_utc),
        Utc.with_ymd_and_hms(2027, 1, 11, 9, 0, 0).single()
    );
    assert_eq!(
        (event.sequence, partstat(&event)),
        (2, RsvpStatus::Accepted)
    );
    assert!(
        saved.contains("X-NOTE:mine") && saved.contains("TRIGGER:-PT5M"),
        "{saved}"
    );
    let reply = read_mail(&server.sent()[0]);
    assert_eq!(
        reply.only_event().sequence,
        2,
        "the organizer ignores a reply to the old time"
    );
}

// ---------------------------------------------------------------------------
// Calendars the user cannot change (ACT-026)
// ---------------------------------------------------------------------------

const READ_ONLY: &str = "<D:privilege><D:read/></D:privilege>\
     <D:privilege><D:read-current-user-privilege-set/></D:privilege>\
     <D:privilege><D:write-properties/></D:privilege>";
const FULL_ACCESS: &str =
    "<D:privilege><D:read/></D:privilege><D:privilege><D:write/></D:privilege>";
const EVENTS_ONLY: &str = "<C:comp name=\"VEVENT\"/>";

fn shared(privileges: &'static str) -> Reported {
    Reported {
        privileges: Some(privileges),
        components: Some(EVENTS_ONLY),
    }
}

#[tokio::test]
async fn privileges_and_component_sets_decide_what_is_writable() {
    const NO_DELETE: &str = "<D:privilege><D:write-content/></D:privilege>\
         <D:privilege><D:bind/></D:privilege>";
    const CONTENT_ONLY: &str = "<D:privilege><D:write-content/></D:privilege>\
         <D:privilege><D:bind/></D:privilege><D:privilege><D:unbind/></D:privilege>";
    let calendars = [
        ("holidays", shared(READ_ONLY), false),
        (
            "tasks",
            Reported {
                privileges: Some(FULL_ACCESS),
                components: Some("<C:comp name=\"VTODO\"/>"),
            },
            false,
        ),
        ("nothing", shared(""), false),
        ("no-delete", shared(NO_DELETE), false),
        ("work", shared(FULL_ACCESS), true),
        ("delegated", shared(CONTENT_ONLY), true),
        ("owned", shared("<D:privilege><D:all/></D:privilege>"), true),
        ("plain-server", Reported::default(), true),
    ];
    let server = MailServer::start().await;
    let caldav = CalDavServer::start(&calendars.map(|(name, reported, _)| (name, reported))).await;
    let client = Client::connect_with_calendar(&server, caldav.config());
    client.sync_ok().await;
    for (name, _, is_writable) in calendars {
        assert_eq!(
            calendar_named(&client, name).is_writable,
            is_writable,
            "{name}"
        );
    }
    assert!(
        calendar_named(&client, "work").is_primary,
        "new events start in a calendar that takes them"
    );
}

fn holiday_ics() -> String {
    let day = first_day().format("%Y%m%dT%H%M%SZ");
    format!(
        "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:-//Holidays//EN\r\nBEGIN:VEVENT\r\n\
         UID:holiday\r\nSEQUENCE:0\r\nDTSTAMP:20261201T000000Z\r\nDTSTART:{day}\r\n\
         DURATION:PT1H\r\nSUMMARY:Holiday\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n"
    )
}

#[tokio::test]
async fn edits_of_a_read_only_calendar_stop_before_the_server() {
    let server = MailServer::start().await;
    let calendars = [
        ("work", shared(FULL_ACCESS)),
        ("holidays", shared(READ_ONLY)),
    ];
    let caldav = CalDavServer::start(&calendars).await;
    caldav.save("holidays", "holiday.ics", &holiday_ics());
    let client = Client::connect_with_calendar(&server, caldav.config());
    client.sync_ok().await;
    let holidays = calendar_named(&client, "holidays");
    let holiday = client
        .store
        .list_calendar_events(holidays.id)
        .expect("events")
        .remove(0);
    let new_event = |calendar: &Calendar| {
        let ids = NewEventIds {
            event_id: EventId::new_v7(),
            calendar_id: calendar.id,
            account_id: client.account_id,
        };
        EventSeries::new_event(ids, &standup(first_day(), &[]), Utc::now()).expect("draft")
    };
    let create = |calendar: &Calendar| {
        let created = new_event(calendar);
        let key = series_key(&created.members().next().expect("master").event);
        client
            .store
            .change_calendar_series(key, edit_window(), move |_| Ok(created))
    };

    let mut renamed = standup(holiday.start_utc, &[]);
    renamed.rrule = None;
    let changed = client.store.change_calendar_series(
        series_key(&holiday),
        edit_window(),
        move |mut series| {
            series.edit_series(None, &renamed, Utc::now())?;
            Ok(series)
        },
    );
    let deleted = client
        .store
        .change_calendar_series(series_key(&holiday), edit_window(), |_| {
            Ok(EventSeries::default())
        });
    for refused in [create(&holidays), changed, deleted] {
        assert!(
            matches!(refused, Err(StoreError::ReadOnlyCalendar)),
            "{refused:?}"
        );
    }
    let target = CalendarSeriesKey {
        calendar_id: calendar_named(&client, "work").id,
        ..series_key(&holiday)
    };
    let moved = client
        .store
        .move_calendar_series(series_key(&holiday), target, edit_window(), Ok);
    assert!(
        matches!(moved, Err(StoreError::ReadOnlyCalendar)),
        "{moved:?}"
    );
    let replied = client.store.enqueue_calendar_rsvp(CalendarRsvpRequest {
        account_id: client.account_id,
        calendar_id: holidays.id,
        event_id: holiday.id,
        ical_uid: holiday.ical_uid.clone(),
        sequence: 0,
        scope: RecurrenceScope::EntireSeries,
        response: RsvpStatus::Accepted,
        comment: None,
        source_message_id: None,
    });
    assert!(
        matches!(replied, Err(StoreError::ReadOnlyCalendar)),
        "{replied:?}"
    );

    let queued = client
        .store
        .list_pending_calendar_outbox(client.account_id)
        .expect("calendar outbox");
    assert!(queued.is_empty(), "{queued:?}");
    client.flush().await;
    assert!(caldav.requested("PUT").is_empty() && caldav.requested("DELETE").is_empty());
    assert_eq!(
        client
            .store
            .list_calendar_events(holidays.id)
            .expect("events"),
        [holiday]
    );

    create(&calendar_named(&client, "work")).expect("this one takes events");
    client.flush().await;
    assert_eq!(caldav.requested("PUT").len(), 1);
}

#[tokio::test]
async fn a_change_queued_before_the_calendar_became_read_only_is_dropped_unsent() {
    let server = MailServer::start().await;
    let caldav = CalDavServer::start(&[("work", shared(FULL_ACCESS))]).await;
    let (dir, store, account_id) = open_store();
    let start = |store| {
        let caldav = Some(caldav.config());
        Client::resume_with_calendar(
            store,
            account_id,
            imap_config(&server),
            caldav,
            quiet_config(),
        )
    };
    let client = start(store);
    client.sync_ok().await;
    client.quit().await;
    let client = start(open_store_in(&dir));
    let meeting = Meeting::plan(&client, &server, &standup(first_day(), &[BOB]));
    caldav.report("work", shared(READ_ONLY));

    client.sync_ok().await;
    client.outbox_empties().await;
    assert!(!calendar_named(&client, "work").is_writable);
    assert!(caldav.requested("PUT").is_empty());
    assert!(
        server.sent().is_empty(),
        "nobody is invited to an event that was not saved"
    );
    assert!(meeting.members().is_empty(), "the event goes away again");
}

#[tokio::test]
async fn an_invitation_that_only_a_read_only_calendar_shows_is_answered_by_mail() {
    let server = MailServer::start().await;
    let caldav = CalDavServer::start(&[("team", shared(READ_ONLY))]).await;
    let shown = demo_ics("PUBLISH", 1, "20261220T080000Z").replace("METHOD:PUBLISH\r\n", "");
    caldav.save("team", "demo.ics", &shown);
    deliver_demo(&server, "first", ItipMethod::Request, 1, "20261220T080000Z");
    let client = Client::connect_with_calendar(&server, caldav.config());
    client.sync_ok().await;

    answer(&client, "Mail first", RsvpStatus::Declined).expect("decline");
    client.flush().await;
    let sent = server.sent();
    assert_eq!(sent.len(), 1);
    assert_eq!(read_mail(&sent[0]).method, ItipMethod::Reply);
    assert!(caldav.requested("PUT").is_empty());
    client.sync_ok().await;
    assert_eq!(
        shown_answer(&client, "Mail first"),
        Some(RsvpStatus::Declined),
        "the calendar still says NEEDS-ACTION, and cannot be told"
    );
}

#[tokio::test]
async fn imip_reply_and_organizer_request_use_send_as_name_not_account_label() {
    let server = MailServer::start().await;
    deliver_demo(&server, "first", ItipMethod::Request, 1, "20261220T080000Z");
    let (_dir, store, account_id) = open_store();
    let mut account = store.get_account(account_id).unwrap().unwrap();
    account.display_name = "Work".to_string();
    account.settings.send_as_name = Some("Mingeon Kim".to_string());
    store.upsert_account(&account).expect("save identity");

    let client = Client::resume(
        store.clone(),
        account_id,
        imap_config(&server),
        quiet_config(),
    );
    client.sync_ok().await;
    answer(&client, "Mail first", RsvpStatus::Accepted).expect("accept");
    client.flush().await;

    let sent = server.sent();
    assert_eq!(sent.len(), 1);
    let parsed_reply = parse_mime_message(&sent[0]).expect("parse reply");
    assert_eq!(parsed_reply.from[0].name.as_deref(), Some("Mingeon Kim"));
    assert_eq!(parsed_reply.from[0].email, ME);
    let reply_ics = parsed_reply.calendar_parts[0].raw_ics.replace("\r\n ", "");
    assert!(
        reply_ics.contains("CN=Mingeon Kim") || reply_ics.contains("CN=\"Mingeon Kim\""),
        "{reply_ics}"
    );
    assert!(!reply_ics.contains("Work"), "{reply_ics}");

    account.settings.send_as_name = Some(String::new());
    store.upsert_account(&account).expect("clear send_as_name");
    answer(&client, "Mail first", RsvpStatus::Tentative).expect("tentative");
    client.flush().await;

    let sent = server.sent();
    assert_eq!(sent.len(), 2);
    let bare_reply = parse_mime_message(&sent[1]).expect("parse bare reply");
    assert_eq!(bare_reply.from[0].name, None);
    assert_eq!(bare_reply.from[0].email, ME);
    let bare_ics = bare_reply.calendar_parts[0].raw_ics.replace("\r\n ", "");
    assert!(!bare_ics.contains("Work"), "{bare_ics}");
    assert!(!bare_ics.contains("Mingeon Kim"), "{bare_ics}");
    client.quit().await;

    let mail2 = MailServer::start().await;
    let caldav = CalDavServer::start(&ONE_CALENDAR).await;
    let (_dir2, store2, account_id2) = open_store();
    let mut org_account = store2.get_account(account_id2).unwrap().unwrap();
    org_account.display_name = "Work".to_string();
    org_account.settings.send_as_name = Some("Mingeon Kim".to_string());
    store2
        .upsert_account(&org_account)
        .expect("save organizer identity");
    let caldav_cfg = caldav
        .config()
        .with_display_name(org_account.outbound_sender_name().map(str::to_string));
    let org_client = Client::resume_with_calendar(
        store2,
        account_id2,
        imap_config(&mail2),
        Some(caldav_cfg),
        quiet_config(),
    );
    org_client.sync_ok().await;

    let mut draft = standup(first_day(), &[BOB]);
    draft.self_address = org_account.outbound_email_address();
    let meeting = Meeting::plan(&org_client, &mail2, &draft);
    let requests = meeting.mail_sent().await;
    assert_eq!(requests.len(), 1);
    let raw_req = mail2.sent();
    let parsed_req = parse_mime_message(&raw_req[0]).expect("parse request");
    assert_eq!(parsed_req.from[0].name.as_deref(), Some("Mingeon Kim"));
    assert_eq!(parsed_req.from[0].email, ME);
    let req_ics = &requests[0].ics;
    assert!(
        req_ics.contains("ORGANIZER;CN=\"Mingeon Kim\":mailto:me@example.com")
            || req_ics.contains("ORGANIZER;CN=Mingeon Kim:mailto:me@example.com"),
        "{req_ics}"
    );
    assert!(!req_ics.contains("Work"), "{req_ics}");
    org_client.quit().await;
}
