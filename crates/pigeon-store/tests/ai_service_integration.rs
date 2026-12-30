use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use chrono::{TimeZone, Utc};
use pigeon_ai::tasks::RewriteTransform;
use pigeon_ai::{
    AiChatSession, AiError, AiProvider, AiProviderConfig, AiProviderKind, AiRequest, AiResponse,
    AiSettings, AiStream, ChatGptOAuthCredentials, ChatTurnEvent, PendingChatAction,
    PigeonReadToolCall, PigeonToolExecutor, ProviderAvailability, ProviderFactory, SecretString,
    TokenUsage,
};
use pigeon_core::model::{
    Account, AccountId, AccountSettings, AttachmentId, AttachmentMeta, BodyCacheState, Calendar,
    CalendarCapabilities, CalendarEvent, CalendarId, CalendarOccurrence, Collection, CollectionId,
    CollectionKind, EmailAddress, EventAttendee, EventId, EventStatus, Message, MessageId,
    ProviderCapabilities, ProviderKind, RsvpStatus, SystemRole, ThreadId, WorkSchedule,
};
use pigeon_store::ai_credentials::{AI_CHATGPT_OAUTH_SLOT, AI_SIWC_HOST_ID_META_KEY};
use pigeon_store::ai_service::{PimAiService, resolve_siwc_client_id_override_with_dotenv_paths};
use pigeon_store::ai_tools::{AiWorkspaceContext, StorePigeonToolExecutor};
use pigeon_store::keychain::{CredentialVault, MemoryCredentialVault};
use pigeon_store::writer::{
    CalendarSyncBatch, IngestCalendarEvent, IngestMessage, MailSyncBatch, PimStore, StoreConfig,
};
use tempfile::tempdir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::task::JoinHandle;
use url::Url;
use zeroize::Zeroizing;

#[derive(Clone, Debug)]
struct RecordedRequest {
    method: String,
    target: String,
    headers: HashMap<String, String>,
    body: String,
}

#[derive(Clone)]
struct MockJsonResponse {
    status: u16,
    content_type: &'static str,
    body: String,
}

impl MockJsonResponse {
    fn ok(body: serde_json::Value) -> Self {
        Self {
            status: 200,
            content_type: "application/json",
            body: body.to_string(),
        }
    }

    fn sse_text(model: &str, text: &str) -> Self {
        let delta = serde_json::json!({
            "type": "response.output_text.delta",
            "delta": text
        });
        let completed = serde_json::json!({
            "type": "response.completed",
            "response": {
                "model": model,
                "status": "completed",
                "output": [{
                    "type": "message",
                    "role": "assistant",
                    "content": [{"type": "output_text", "text": text}]
                }]
            }
        });
        Self {
            status: 200,
            content_type: "text/event-stream",
            body: format!(
                "event: response.output_text.delta\ndata: {delta}\n\nevent: response.completed\ndata: {completed}\n\n"
            ),
        }
    }
}

struct MockHttpServer {
    base_url: String,
    recorded: Arc<Mutex<Vec<RecordedRequest>>>,
    handle: JoinHandle<()>,
}

impl MockHttpServer {
    async fn start(responses: Vec<MockJsonResponse>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind loopback");
        let addr = listener.local_addr().expect("local addr");
        let recorded = Arc::new(Mutex::new(Vec::new()));
        let recorded_clone = Arc::clone(&recorded);
        let queue = Arc::new(Mutex::new(VecDeque::from(responses)));

        let handle = tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let Some(req) = read_http_request(&mut stream).await else {
                    continue;
                };
                recorded_clone.lock().expect("lock recorded").push(req);

                let resp =
                    queue
                        .lock()
                        .expect("lock queue")
                        .pop_front()
                        .unwrap_or(MockJsonResponse {
                            status: 500,
                            content_type: "application/json",
                            body: r#"{"error":"unexpected request"}"#.to_owned(),
                        });
                let head = format!(
                    "HTTP/1.1 {} OK\r\nContent-Type: {}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    resp.status,
                    resp.content_type,
                    resp.body.len()
                );
                let _ = stream.write_all(head.as_bytes()).await;
                let _ = stream.write_all(resp.body.as_bytes()).await;
                let _ = stream.shutdown().await;
            }
        });

        Self {
            base_url: format!("http://{addr}"),
            recorded,
            handle,
        }
    }

    fn requests(&self) -> Vec<RecordedRequest> {
        self.recorded.lock().expect("lock recorded").clone()
    }
}

impl Drop for MockHttpServer {
    fn drop(&mut self) {
        self.handle.abort();
    }
}

async fn read_http_request(stream: &mut tokio::net::TcpStream) -> Option<RecordedRequest> {
    let mut buf = Vec::with_capacity(4096);
    let mut tmp = [0u8; 1024];
    let header_end;
    loop {
        let n = stream.read(&mut tmp).await.ok()?;
        if n == 0 {
            return None;
        }
        buf.extend_from_slice(&tmp[..n]);
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            header_end = pos;
            break;
        }
    }

    let head = String::from_utf8_lossy(&buf[..header_end]).to_string();
    let mut lines = head.split("\r\n");
    let first = lines.next()?;
    let mut parts = first.split_whitespace();
    let method = parts.next()?.to_owned();
    let target = parts.next()?.to_owned();

    let mut headers = HashMap::new();
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_owned());
        }
    }
    let content_len: usize = headers
        .get("content-length")
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);

    let mut body_bytes = buf[header_end + 4..].to_vec();
    while body_bytes.len() < content_len {
        let n = stream.read(&mut tmp).await.ok()?;
        if n == 0 {
            break;
        }
        body_bytes.extend_from_slice(&tmp[..n]);
    }
    body_bytes.truncate(content_len);

    Some(RecordedRequest {
        method,
        target,
        headers,
        body: String::from_utf8_lossy(&body_bytes).to_string(),
    })
}

#[derive(Debug, Default)]
struct CountingVault {
    inner: MemoryCredentialVault,
    reads: AtomicUsize,
}

impl CountingVault {
    fn read_count(&self) -> usize {
        self.reads.load(Ordering::SeqCst)
    }

    fn reset_reads(&self) {
        self.reads.store(0, Ordering::SeqCst);
    }
}

impl CredentialVault for CountingVault {
    fn set_secret(&self, account_key: &str, secret: &[u8]) -> pigeon_store::StoreResult<()> {
        self.inner.set_secret(account_key, secret)
    }

    fn get_secret(
        &self,
        account_key: &str,
    ) -> pigeon_store::StoreResult<Option<Zeroizing<Vec<u8>>>> {
        self.reads.fetch_add(1, Ordering::SeqCst);
        self.inner.get_secret(account_key)
    }

    fn delete_secret(&self, account_key: &str) -> pigeon_store::StoreResult<()> {
        self.inner.delete_secret(account_key)
    }
}

struct SeededFixture {
    _dir: tempfile::TempDir,
    db_path: std::path::PathBuf,
    blobs_dir: std::path::PathBuf,
    vault: Arc<CountingVault>,
    store: PimStore,
    account_id: AccountId,
    inbox_id: CollectionId,
    sent_id: CollectionId,
    receipts_id: CollectionId,
    kickoff_thread_id: ThreadId,
    kickoff_msg_id: MessageId,
    kickoff_reply_id: MessageId,
    calendar_id: CalendarId,
}

fn seed_fixture() -> SeededFixture {
    let dir = tempdir().expect("tempdir");
    let db_path = dir.path().join("pim.sqlite3");
    let blobs_dir = dir.path().join("blobs");
    let vault = Arc::new(CountingVault::default());
    let store = PimStore::open(
        StoreConfig::new(&db_path, &blobs_dir),
        vault.clone() as Arc<dyn CredentialVault>,
    )
    .expect("open store");

    let account_id = AccountId::new_v7();
    store
        .upsert_account(&Account {
            id: account_id,
            provider: ProviderKind::ImapSmtpCalDav,
            primary_email: "me@pigeon.test".to_owned(),
            display_name: "Mingeon".to_owned(),
            accent_color_hex: 0x2563EB,
            mail_sync_cursor: Default::default(),
            mail_capabilities: ProviderCapabilities::imap_smtp_default(),
            cal_capabilities: CalendarCapabilities::caldav_default(),
            settings: AccountSettings::default(),
            created_at: Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0).unwrap(),
        })
        .expect("upsert account");

    let inbox_id = CollectionId::new_v7();
    let sent_id = CollectionId::new_v7();
    let receipts_id = CollectionId::new_v7();
    for (id, remote_id, display_name, role) in [
        (inbox_id, "INBOX", "Inbox", Some(SystemRole::Inbox)),
        (sent_id, "Sent", "Sent", Some(SystemRole::Sent)),
        (receipts_id, "Receipts", "Receipts", None),
    ] {
        store
            .upsert_collection(&Collection {
                id,
                account_id,
                remote_id: remote_id.to_owned(),
                display_name: display_name.to_owned(),
                kind: CollectionKind::ImapFolder,
                system_role: role,
                unread_threads: 0,
                total_threads: 0,
                imap_uid_validity: None,
                imap_uid_next: None,
                imap_highest_modseq: None,
                imap_min_synced_uid: None,
                path: Default::default(),
            })
            .expect("upsert collection");
    }

    let kickoff_thread_id = ThreadId::new_v7();
    let kickoff_msg_id = MessageId::new_v7();
    let kickoff_reply_id = MessageId::new_v7();
    let t1 = Utc.with_ymd_and_hms(2026, 6, 1, 8, 0, 0).unwrap();
    let t2 = Utc.with_ymd_and_hms(2026, 6, 1, 8, 30, 0).unwrap();

    let sent_thread_1 = ThreadId::new_v7();
    let sent_thread_2 = ThreadId::new_v7();
    let t_sent_1 = Utc.with_ymd_and_hms(2026, 5, 28, 12, 0, 0).unwrap();
    let t_sent_2 = Utc.with_ymd_and_hms(2026, 5, 29, 12, 0, 0).unwrap();

    let oversized_body = format!(
        "Q3 kickoff 회의록 검토 부탁드립니다. Let us meet on 2026-06-02 at 14:00 UTC.\n{}",
        "x".repeat(5_000)
    );

    let batch = MailSyncBatch {
        upserted_messages: vec![
            IngestMessage {
                message: Message {
                    id: kickoff_msg_id,
                    thread_id: kickoff_thread_id,
                    account_id,
                    remote_id: "msg-kickoff-1".to_owned(),
                    rfc_message_id: Some("<kickoff-1@pigeon.test>".to_owned()),
                    header_fingerprint: "fp-kickoff-1".to_owned(),
                    orphaned_at: None,
                    in_reply_to: None,
                    references: Vec::new(),
                    from: vec![EmailAddress::new(Some("Jisoo Kim"), "jisoo@partner.test")],
                    to: vec![EmailAddress::new(Some("Mingeon"), "me@pigeon.test")],
                    cc: Vec::new(),
                    bcc: Vec::new(),
                    reply_to: Vec::new(),
                    subject: "Q3 Kickoff Plan & 회의록".to_owned(),
                    novel_snippet: "Q3 kickoff 회의록 검토 부탁드립니다.".to_owned(),
                    plain_search_text: oversized_body,
                    sent_at: t1,
                    received_at: t1,
                    is_unread: true,
                    is_starred: false,
                    is_draft: false,
                    is_optimistic_send: false,
                    body_cache_state: BodyCacheState::BodyCached,
                    sanitized_html_relpath: None,
                    quoted_html_relpath: None,
                    raw_eml_relpath: None,
                },
                remote_thread_id: Some("rt-kickoff".to_owned()),
                collection_ids: vec![(inbox_id, Some(1))],
                attachments: vec![
                    AttachmentMeta {
                        id: AttachmentId::new_v7(),
                        message_id: kickoff_msg_id,
                        thread_id: kickoff_thread_id,
                        remote_part_id: "2".to_owned(),
                        filename: "q3-roadmap.pdf".to_owned(),
                        mime_type: "application/pdf".to_owned(),
                        byte_size: 42_000,
                        content_id: None,
                        is_inline: false,
                        is_calendar_invite: false,
                        sha256_hex: None,
                        local_cache_relpath: None,
                    },
                    AttachmentMeta {
                        id: AttachmentId::new_v7(),
                        message_id: kickoff_msg_id,
                        thread_id: kickoff_thread_id,
                        remote_part_id: "3".to_owned(),
                        filename: "logo.png".to_owned(),
                        mime_type: "image/png".to_owned(),
                        byte_size: 1_200,
                        content_id: Some("logo@partner.test".to_owned()),
                        is_inline: true,
                        is_calendar_invite: false,
                        sha256_hex: None,
                        local_cache_relpath: None,
                    },
                ],
                invite_links: Vec::new(),
            },
            IngestMessage {
                message: Message {
                    id: kickoff_reply_id,
                    thread_id: kickoff_thread_id,
                    account_id,
                    remote_id: "msg-kickoff-2".to_owned(),
                    rfc_message_id: Some("<kickoff-2@pigeon.test>".to_owned()),
                    header_fingerprint: "fp-kickoff-2".to_owned(),
                    orphaned_at: None,
                    in_reply_to: Some("<kickoff-1@pigeon.test>".to_owned()),
                    references: vec!["<kickoff-1@pigeon.test>".to_owned()],
                    from: vec![EmailAddress::new(Some("Alex Park"), "alex@partner.test")],
                    to: vec![EmailAddress::new(Some("Mingeon"), "me@pigeon.test")],
                    cc: vec![EmailAddress::new(Some("Jisoo Kim"), "jisoo@partner.test")],
                    bcc: Vec::new(),
                    reply_to: Vec::new(),
                    subject: "Re: Q3 Kickoff Plan & 회의록".to_owned(),
                    novel_snippet: "Can we lock a 60 minute slot tomorrow afternoon?".to_owned(),
                    plain_search_text: "Can we lock a 60 minute slot tomorrow afternoon? Also confirm budget sign-off.".to_owned(),
                    sent_at: t2,
                    received_at: t2,
                    is_unread: true,
                    is_starred: false,
                    is_draft: false,
                    is_optimistic_send: false,
                    body_cache_state: BodyCacheState::BodyCached,
                    sanitized_html_relpath: None,
                    quoted_html_relpath: None,
                    raw_eml_relpath: None,
                },
                remote_thread_id: Some("rt-kickoff".to_owned()),
                collection_ids: vec![(inbox_id, Some(2))],
                attachments: Vec::new(),
                invite_links: Vec::new(),
            },
            IngestMessage {
                message: Message {
                    id: MessageId::new_v7(),
                    thread_id: sent_thread_1,
                    account_id,
                    remote_id: "msg-sent-1".to_owned(),
                    rfc_message_id: Some("<sent-1@pigeon.test>".to_owned()),
                    header_fingerprint: "fp-sent-1".to_owned(),
                    orphaned_at: None,
                    in_reply_to: None,
                    references: Vec::new(),
                    from: vec![EmailAddress::new(Some("Mingeon"), "me@pigeon.test")],
                    to: vec![EmailAddress::new(Some("Jisoo Kim"), "jisoo@partner.test")],
                    cc: Vec::new(),
                    bcc: Vec::new(),
                    reply_to: Vec::new(),
                    subject: "Re: Launch checklist".to_owned(),
                    novel_snippet: "Sounds good—let's ship it Friday. Best, Mingeon".to_owned(),
                    plain_search_text: "Sounds good—let's ship it Friday. Best, Mingeon".to_owned(),
                    sent_at: t_sent_1,
                    received_at: t_sent_1,
                    is_unread: false,
                    is_starred: false,
                    is_draft: false,
                    is_optimistic_send: false,
                    body_cache_state: BodyCacheState::BodyCached,
                    sanitized_html_relpath: None,
                    quoted_html_relpath: None,
                    raw_eml_relpath: None,
                },
                remote_thread_id: Some("rt-sent-1".to_owned()),
                collection_ids: vec![(sent_id, Some(10))],
                attachments: Vec::new(),
                invite_links: Vec::new(),
            },
            IngestMessage {
                message: Message {
                    id: MessageId::new_v7(),
                    thread_id: sent_thread_2,
                    account_id,
                    remote_id: "msg-sent-2".to_owned(),
                    rfc_message_id: Some("<sent-2@pigeon.test>".to_owned()),
                    header_fingerprint: "fp-sent-2".to_owned(),
                    orphaned_at: None,
                    in_reply_to: None,
                    references: Vec::new(),
                    from: vec![EmailAddress::new(Some("Mingeon"), "me@pigeon.test")],
                    to: vec![EmailAddress::new(Some("Billing"), "billing@vendor.test")],
                    cc: Vec::new(),
                    bcc: Vec::new(),
                    reply_to: Vec::new(),
                    subject: "Invoice receipt".to_owned(),
                    novel_snippet: "SECRET_BODY_DO_NOT_LEAK_TO_SEARCH_COMPILER".to_owned(),
                    plain_search_text: "SECRET_BODY_DO_NOT_LEAK_TO_SEARCH_COMPILER".to_owned(),
                    sent_at: t_sent_2,
                    received_at: t_sent_2,
                    is_unread: false,
                    is_starred: false,
                    is_draft: false,
                    is_optimistic_send: false,
                    body_cache_state: BodyCacheState::BodyCached,
                    sanitized_html_relpath: None,
                    quoted_html_relpath: None,
                    raw_eml_relpath: None,
                },
                remote_thread_id: Some("rt-sent-2".to_owned()),
                collection_ids: vec![(sent_id, Some(11)), (receipts_id, Some(1))],
                attachments: Vec::new(),
                invite_links: Vec::new(),
            },
        ],
        ..Default::default()
    };
    store
        .apply_mail_sync_batch(account_id, batch)
        .expect("apply mail batch");

    store
        .record_contact_interaction(
            "jisoo@partner.test",
            "Jisoo Kim",
            true,
            Utc.with_ymd_and_hms(2026, 6, 1, 9, 0, 0).unwrap(),
        )
        .expect("record frecency");

    let calendar_id = CalendarId::new_v7();
    let calendar = Calendar {
        id: calendar_id,
        account_id,
        remote_id_or_href: "primary".to_owned(),
        display_name: "Work".to_owned(),
        color_hex: 0x0EA5E9,
        timezone_iana: "UTC".to_owned(),
        is_primary: true,
        is_writable: true,
        is_visible: true,
        sync_token_or_ctag: None,
    };

    let standup_id = EventId::new_v7();
    let standup_start = Utc.with_ymd_and_hms(2026, 6, 1, 10, 0, 0).unwrap();
    let standup_end = Utc.with_ymd_and_hms(2026, 6, 1, 11, 0, 0).unwrap();

    let cancelled_id = EventId::new_v7();
    let cancelled_start = Utc.with_ymd_and_hms(2026, 6, 2, 13, 0, 0).unwrap();
    let cancelled_end = Utc.with_ymd_and_hms(2026, 6, 2, 14, 0, 0).unwrap();

    store
        .apply_calendar_sync_batch(
            account_id,
            CalendarSyncBatch {
                calendars: vec![calendar],
                upserted_events: vec![
                    IngestCalendarEvent {
                        event: CalendarEvent {
                            id: standup_id,
                            calendar_id,
                            account_id,
                            remote_id_or_href: "standup.ics".to_owned(),
                            remote_etag: Some("etag-1".to_owned()),
                            ical_uid: "standup-uid@pigeon.test".to_owned(),
                            recurrence_id_utc: None,
                            sequence: 0,
                            summary: "Daily Standup".to_owned(),
                            description: "Team sync".to_owned(),
                            location: Some("Room A".to_owned()),
                            conference_url: Some("https://meet.example.com/standup".to_owned()),
                            start_utc: standup_start,
                            end_utc: standup_end,
                            timezone_iana: "UTC".to_owned(),
                            is_all_day: false,
                            all_day_start_date: None,
                            all_day_end_date: None,
                            rrule: Some("FREQ=DAILY;COUNT=3".to_owned()),
                            rdates_utc: Vec::new(),
                            exdates_utc: Vec::new(),
                            status: EventStatus::Confirmed,
                            organizer: Some(EmailAddress::new(Some("Mingeon"), "me@pigeon.test")),
                            organizer_dtstamp_utc: Some(standup_start),
                            self_rsvp: Some(RsvpStatus::Accepted),
                            raw_ics_relpath: None,
                        },
                        attendees: vec![EventAttendee {
                            event_id: standup_id,
                            email: "jisoo@partner.test".to_owned(),
                            display_name: Some("Jisoo Kim".to_owned()),
                            is_organizer: false,
                            is_self: false,
                            partstat: RsvpStatus::Accepted,
                            rsvp_requested: true,
                            attendee_dtstamp_utc: None,
                            comment: None,
                        }],
                        occurrences: vec![CalendarOccurrence {
                            event_id: standup_id,
                            calendar_id,
                            account_id,
                            ical_uid: "standup-uid@pigeon.test".to_owned(),
                            occurrence_start: standup_start,
                            occurrence_end: standup_end,
                            is_all_day: false,
                            self_rsvp_status: Some(RsvpStatus::Accepted),
                        }],
                    },
                    IngestCalendarEvent {
                        event: CalendarEvent {
                            id: cancelled_id,
                            calendar_id,
                            account_id,
                            remote_id_or_href: "cancelled.ics".to_owned(),
                            remote_etag: Some("etag-2".to_owned()),
                            ical_uid: "cancelled-uid@pigeon.test".to_owned(),
                            recurrence_id_utc: None,
                            sequence: 1,
                            summary: "Cancelled Sync".to_owned(),
                            description: String::new(),
                            location: None,
                            conference_url: None,
                            start_utc: cancelled_start,
                            end_utc: cancelled_end,
                            timezone_iana: "UTC".to_owned(),
                            is_all_day: false,
                            all_day_start_date: None,
                            all_day_end_date: None,
                            rrule: None,
                            rdates_utc: Vec::new(),
                            exdates_utc: Vec::new(),
                            status: EventStatus::Cancelled,
                            organizer: None,
                            organizer_dtstamp_utc: None,
                            self_rsvp: None,
                            raw_ics_relpath: None,
                        },
                        attendees: Vec::new(),
                        occurrences: Vec::new(),
                    },
                ],
                ..Default::default()
            },
        )
        .expect("apply calendar batch");

    SeededFixture {
        _dir: dir,
        db_path,
        blobs_dir,
        vault,
        store,
        account_id,
        inbox_id,
        sent_id,
        receipts_id,
        kickoff_thread_id,
        kickoff_msg_id,
        kickoff_reply_id,
        calendar_id,
    }
}

#[tokio::test]
async fn master_kill_switch_blocks_every_method_with_zero_keychain_or_http_calls_and_persists_across_reopen()
 {
    let fixture = seed_fixture();
    let server = MockHttpServer::start(vec![]).await;

    let service = PimAiService::new(fixture.store.clone()).expect("construct service");
    assert!(
        !service.settings().enabled,
        "fresh install must default to enabled=false"
    );

    let disabled_settings = AiSettings {
        enabled: false,
        provider: AiProviderConfig::OpenAiCompatible {
            base_url: format!("{}/v1", server.base_url),
            model: "gpt-4.1-mini".to_owned(),
            credential_key: Some("openai".to_owned()),
            requires_api_key: true,
        },
        ..Default::default()
    };
    service
        .update_settings(&disabled_settings)
        .expect("persist disabled settings");
    service
        .save_api_key("openai", SecretString::new("sk-never-read-when-disabled"))
        .expect("save api key");
    fixture.vault.reset_reads();

    let now = Utc.with_ymd_and_hms(2026, 6, 1, 9, 0, 0).unwrap();

    assert!(matches!(
        service.probe_active_provider().await,
        Err(AiError::Disabled)
    ));
    assert!(matches!(
        service.list_models().await,
        Err(AiError::Disabled)
    ));
    assert!(matches!(
        service.run_sidebar_chat_turn(AiChatSession::new(), "hello", AiWorkspaceContext::default()),
        Err(AiError::Disabled)
    ));
    assert!(matches!(
        service
            .extract_calendar_event_from_message(fixture.kickoff_msg_id, now, "UTC")
            .await,
        Err(AiError::Disabled)
    ));
    assert!(matches!(
        service.summarize_thread(fixture.kickoff_thread_id).await,
        Err(AiError::Disabled)
    ));
    assert!(matches!(
        service
            .compile_natural_search("emails from jisoo", now)
            .await,
        Err(AiError::Disabled)
    ));
    assert!(matches!(
        service
            .draft_reply(fixture.kickoff_thread_id, "confirm slot", true, None)
            .await,
        Err(AiError::Disabled)
    ));
    assert!(matches!(
        service
            .rewrite_selection("hi there", None, RewriteTransform::Formalize)
            .await,
        Err(AiError::Disabled)
    ));

    assert_eq!(
        fixture.vault.read_count(),
        0,
        "disabled AI must perform zero Keychain secret reads"
    );
    assert!(
        server.requests().is_empty(),
        "disabled AI must perform zero HTTP calls"
    );

    let mut sub_disabled = disabled_settings.clone();
    sub_disabled.enabled = true;
    sub_disabled.thread_summary = false;
    service
        .update_settings(&sub_disabled)
        .expect("persist sub-toggle settings");
    assert!(matches!(
        service.summarize_thread(fixture.kickoff_thread_id).await,
        Err(AiError::Disabled)
    ));
    assert_eq!(fixture.vault.read_count(), 0);
    assert!(server.requests().is_empty());

    drop(service);
    drop(fixture.store);

    let reopened = PimStore::open(
        StoreConfig::new(&fixture.db_path, &fixture.blobs_dir),
        fixture.vault.clone() as Arc<dyn CredentialVault>,
    )
    .expect("reopen store");
    let reloaded_service = PimAiService::new(reopened).expect("reopen service");
    assert_eq!(reloaded_service.settings(), sub_disabled);
    assert!(
        reloaded_service
            .has_credential("openai")
            .expect("has_credential")
    );
    reloaded_service
        .clear_credential("openai")
        .expect("clear_credential");
    assert!(
        !reloaded_service
            .has_credential("openai")
            .expect("has_credential after clear")
    );
}

#[tokio::test]
async fn store_tool_executor_exercises_all_nine_read_only_tools_against_real_sqlite_store() {
    let fixture = seed_fixture();
    let now = Utc.with_ymd_and_hms(2026, 6, 2, 9, 0, 0).unwrap();
    let workspace_ctx = AiWorkspaceContext {
        active_thread_id: Some(fixture.kickoff_thread_id),
        active_account_id: Some(fixture.account_id),
        active_folder_name: Some("Inbox".to_owned()),
        calendar_range_start: Some(Utc.with_ymd_and_hms(2026, 6, 1, 0, 0, 0).unwrap()),
        calendar_range_end: Some(Utc.with_ymd_and_hms(2026, 6, 7, 0, 0, 0).unwrap()),
        work_schedule: Some(WorkSchedule {
            work_days: [true, true, true, true, true, false, false],
            work_day_start_hour: 9,
            work_day_end_hour: 12,
        }),
        user_timezone: Some("UTC".to_owned()),
        current_time: Some(now),
    };
    let executor = StorePigeonToolExecutor::new(fixture.store.clone(), workspace_ctx);

    let ctx_json = executor
        .execute_read_tool(PigeonReadToolCall::GetWorkspaceContext)
        .await
        .expect("get_workspace_context");
    assert_eq!(
        ctx_json["active_thread"]["thread_id"].as_str(),
        Some(fixture.kickoff_thread_id.to_string().as_str())
    );
    assert_eq!(ctx_json["active_folder"].as_str(), Some("Inbox"));
    assert_eq!(ctx_json["user_timezone"].as_str(), Some("UTC"));

    let search_json = executor
        .execute_read_tool(PigeonReadToolCall::SearchMail {
            query: Some("회의록".to_owned()),
            folder: Some("inbox".to_owned()),
            from: Some("jisoo".to_owned()),
            to: None,
            after: Some("2026-06-01".to_owned()),
            before: Some("2026-06-03".to_owned()),
            unread_only: Some(true),
            has_attachment: Some(true),
            limit: Some(99),
        })
        .await
        .expect("search_mail");
    let found_threads = search_json["threads"].as_array().expect("threads array");
    assert_eq!(found_threads.len(), 1);
    assert_eq!(
        found_threads[0]["thread_id"].as_str(),
        Some(fixture.kickoff_thread_id.to_string().as_str())
    );
    assert_eq!(
        found_threads[0]["account_email"].as_str(),
        Some("me@pigeon.test")
    );

    let thread_json = executor
        .execute_read_tool(PigeonReadToolCall::ReadThread {
            thread_id: fixture.kickoff_thread_id.to_string(),
            max_messages: Some(10),
        })
        .await
        .expect("read_thread");
    let messages = thread_json["messages"].as_array().expect("messages array");
    assert_eq!(messages.len(), 2);
    let first_body = messages[0]["body_plain"].as_str().expect("body_plain");
    assert!(
        first_body.contains("...[truncated]"),
        "oversized email body must be safely truncated"
    );

    let att_json = executor
        .execute_read_tool(PigeonReadToolCall::ListThreadAttachments {
            thread_id: fixture.kickoff_thread_id.to_string(),
        })
        .await
        .expect("list_thread_attachments");
    let attachments = att_json["attachments"].as_array().expect("attachments");
    assert_eq!(attachments.len(), 1);
    assert_eq!(attachments[0]["filename"].as_str(), Some("q3-roadmap.pdf"));

    let cals_json = executor
        .execute_read_tool(PigeonReadToolCall::ListCalendars)
        .await
        .expect("list_calendars");
    let cals = cals_json["calendars"].as_array().expect("calendars");
    assert_eq!(cals.len(), 1);
    assert_eq!(cals[0]["name"].as_str(), Some("Work"));
    assert_eq!(cals[0]["is_writable"].as_bool(), Some(true));

    let events_json = executor
        .execute_read_tool(PigeonReadToolCall::ListCalendarEvents {
            start_iso: "2026-06-01T00:00:00Z".to_owned(),
            end_iso: "2026-06-04T00:00:00Z".to_owned(),
            calendar_id: Some(fixture.calendar_id.to_string()),
        })
        .await
        .expect("list_calendar_events");
    let events = events_json["events"].as_array().expect("events");
    assert_eq!(
        events.len(),
        3,
        "DAILY;COUNT=3 recurrence must expand to 3 occurrences and exclude cancelled event"
    );
    assert!(
        events
            .iter()
            .all(|ev| ev["title"].as_str() == Some("Daily Standup"))
    );

    let slots_json = executor
        .execute_read_tool(PigeonReadToolCall::FindFreeSlots {
            start_iso: "2026-06-02T08:00:00Z".to_owned(),
            end_iso: "2026-06-02T14:00:00Z".to_owned(),
            duration_minutes: 60,
        })
        .await
        .expect("find_free_slots");
    let slots = slots_json["free_slots"].as_array().expect("free_slots");
    assert_eq!(
        slots.len(),
        2,
        "work schedule 09:00-12:00 minus standup 10:00-11:00 yields 09:00-10:00 and 11:00-12:00"
    );
    assert_eq!(
        slots[0]["start"].as_str(),
        Some("2026-06-02T09:00:00+00:00")
    );
    assert_eq!(slots[0]["end"].as_str(), Some("2026-06-02T10:00:00+00:00"));
    assert_eq!(
        slots[1]["start"].as_str(),
        Some("2026-06-02T11:00:00+00:00")
    );
    assert_eq!(slots[1]["end"].as_str(), Some("2026-06-02T12:00:00+00:00"));

    let contacts_json = executor
        .execute_read_tool(PigeonReadToolCall::SearchContacts {
            query: "partner.test".to_owned(),
            limit: Some(10),
        })
        .await
        .expect("search_contacts");
    let contacts = contacts_json["contacts"].as_array().expect("contacts");
    let emails: Vec<&str> = contacts
        .iter()
        .filter_map(|c| c["email"].as_str())
        .collect();
    assert!(emails.contains(&"jisoo@partner.test"));
    assert!(emails.contains(&"alex@partner.test"));

    let folders_json = executor
        .execute_read_tool(PigeonReadToolCall::ListFolders {
            account_id: Some(fixture.account_id.to_string()),
        })
        .await
        .expect("list_folders");
    let folders = folders_json["folders"].as_array().expect("folders");
    assert_eq!(folders.len(), 3);
    assert!(
        folders
            .iter()
            .any(|f| f["name"].as_str() == Some("Receipts"))
    );
    let _ = (fixture.inbox_id, fixture.sent_id, fixture.receipts_id);
}

#[tokio::test]
async fn sidebar_chat_multi_turn_runs_read_tools_and_proposes_calendar_event_without_mutating_db() {
    let fixture = seed_fixture();
    let thread_id_str = fixture.kickoff_thread_id.to_string();
    let calendar_id_str = fixture.calendar_id.to_string();

    let server = MockHttpServer::start(vec![
        MockJsonResponse::ok(serde_json::json!({
            "model": "gpt-4.1-mini",
            "choices": [{
                "message": {
                    "role": "assistant",
                    "content": "",
                    "tool_calls": [{
                        "id": "call_1",
                        "type": "function",
                        "function": {
                            "name": "search_mail",
                            "arguments": "{\"query\":\"Kickoff\"}"
                        }
                    }]
                },
                "finish_reason": "tool_calls"
            }]
        })),
        MockJsonResponse::ok(serde_json::json!({
            "model": "gpt-4.1-mini",
            "choices": [{
                "message": {
                    "role": "assistant",
                    "content": "",
                    "tool_calls": [
                        {
                            "id": "call_2",
                            "type": "function",
                            "function": {
                                "name": "read_thread",
                                "arguments": serde_json::json!({"thread_id": thread_id_str}).to_string()
                            }
                        },
                        {
                            "id": "call_3",
                            "type": "function",
                            "function": {
                                "name": "find_free_slots",
                                "arguments": "{\"start_iso\":\"2026-06-02T09:00:00Z\",\"end_iso\":\"2026-06-02T13:00:00Z\",\"duration_minutes\":60}"
                            }
                        }
                    ]
                },
                "finish_reason": "tool_calls"
            }]
        })),
        MockJsonResponse::ok(serde_json::json!({
            "model": "gpt-4.1-mini",
            "choices": [{
                "message": {
                    "role": "assistant",
                    "content": "",
                    "tool_calls": [{
                        "id": "call_4",
                        "type": "function",
                        "function": {
                            "name": "propose_calendar_event",
                            "arguments": serde_json::json!({
                                "calendar_id": calendar_id_str,
                                "title": "Q3 Kickoff Review",
                                "start_iso": "2026-06-02T11:00:00Z",
                                "end_iso": "2026-06-02T12:00:00Z",
                                "guests": ["jisoo@partner.test", "alex@partner.test"]
                            }).to_string()
                        }
                    }]
                },
                "finish_reason": "tool_calls"
            }]
        })),
        MockJsonResponse::ok(serde_json::json!({
            "model": "gpt-4.1-mini",
            "choices": [{
                "message": {
                    "role": "assistant",
                    "content": "I proposed Q3 Kickoff Review for 11:00–12:00 UTC on June 2."
                },
                "finish_reason": "stop"
            }]
        })),
    ])
    .await;

    let service = PimAiService::new(fixture.store.clone()).expect("service");
    service
        .save_api_key("openai", SecretString::new("sk-chat-test"))
        .expect("save key");
    service
        .update_settings(&AiSettings {
            enabled: true,
            sidebar_chat: true,
            provider: AiProviderConfig::OpenAiCompatible {
                base_url: format!("{}/v1", server.base_url),
                model: "gpt-4.1-mini".to_owned(),
                credential_key: Some("openai".to_owned()),
                requires_api_key: true,
            },
            ..Default::default()
        })
        .expect("enable AI");

    let events_before = fixture
        .store
        .list_calendar_events(fixture.calendar_id)
        .expect("events before")
        .len();

    let mut stream = service
        .run_sidebar_chat_turn(
            AiChatSession::new(),
            "Schedule the Q3 kickoff meeting tomorrow",
            AiWorkspaceContext::default(),
        )
        .expect("start sidebar chat turn");

    let mut saw_tools = Vec::new();
    let mut saw_action = None;
    while let Some(ev) = stream.recv().await {
        match ev {
            ChatTurnEvent::ToolCallStarted { tool_name, .. } => saw_tools.push(tool_name),
            ChatTurnEvent::ActionProposed(action) => saw_action = Some(action),
            _ => {}
        }
    }

    let (_session, outcome) = stream.finish().await.expect("finish chat turn");
    assert_eq!(
        saw_tools,
        vec![
            "search_mail",
            "read_thread",
            "find_free_slots",
            "propose_calendar_event"
        ]
    );
    assert_eq!(outcome.tool_rounds_used, 3);
    assert!(outcome.assistant_text.contains("Q3 Kickoff Review"));
    assert_eq!(outcome.pending_actions.len(), 1);
    assert!(matches!(
        saw_action,
        Some(PendingChatAction::ProposeCalendarEvent { ref title, .. }) if title == "Q3 Kickoff Review"
    ));

    let events_after = fixture
        .store
        .list_calendar_events(fixture.calendar_id)
        .expect("events after")
        .len();
    assert_eq!(
        events_before, events_after,
        "propose_calendar_event must not mutate SQLite calendar_events before user confirmation"
    );
}

#[tokio::test]
async fn one_click_tasks_extract_summarize_search_draft_and_rewrite_against_seeded_store() {
    let fixture = seed_fixture();
    let real_msg_id = fixture.kickoff_msg_id.to_string();
    let real_reply_id = fixture.kickoff_reply_id.to_string();

    let server = MockHttpServer::start(vec![
        MockJsonResponse::ok(serde_json::json!({
            "model": "gpt-4.1-mini",
            "choices": [{
                "message": {
                    "role": "assistant",
                    "content": serde_json::json!({
                        "found": true,
                        "title": "Q3 Kickoff",
                        "start": "2026-06-02T14:00:00Z",
                        "end": "2026-06-02T15:00:00Z",
                        "all_day": false,
                        "location": null,
                        "conference_url": "https://meet.example.com/q3",
                        "attendees": ["jisoo@partner.test"],
                        "confidence": 0.92,
                        "source_quote": "meet on 2026-06-02 at 14:00 UTC"
                    }).to_string()
                }
            }]
        })),
        MockJsonResponse::ok(serde_json::json!({
            "model": "gpt-4.1-mini",
            "choices": [{
                "message": {
                    "role": "assistant",
                    "content": serde_json::json!({
                        "summary": "Team is coordinating Q3 kickoff.",
                        "decisions": [{
                            "text": "Review roadmap PDF",
                            "message_ids": [real_msg_id, "hallucinated-id-999"],
                            "message_indices": [1, 99]
                        }],
                        "open_questions": [{
                            "text": "Confirm budget sign-off",
                            "message_ids": [real_reply_id],
                            "message_indices": [2]
                        }],
                        "action_items": []
                    }).to_string()
                }
            }]
        })),
        MockJsonResponse::ok(serde_json::json!({
            "model": "gpt-4.1-mini",
            "choices": [{
                "message": {
                    "role": "assistant",
                    "content": serde_json::json!({
                        "from": ["vendor.test"],
                        "to": [],
                        "subject": [],
                        "after": "2026-05-01",
                        "before": null,
                        "in_folder": "Receipts",
                        "has_attachment": true,
                        "is_unread": null,
                        "keywords": ["invoice"]
                    }).to_string()
                }
            }]
        })),
        MockJsonResponse::ok(serde_json::json!({
            "model": "gpt-4.1-mini",
            "choices": [{
                "message": {
                    "role": "assistant",
                    "content": serde_json::json!({
                        "subject": "Re: Q3 Kickoff Plan & 회의록",
                        "body": "Sounds good—11:00 UTC tomorrow works for me. Best, Mingeon"
                    }).to_string()
                }
            }]
        })),
        MockJsonResponse::ok(serde_json::json!({
            "model": "gpt-4.1-mini",
            "choices": [{
                "message": {
                    "role": "assistant",
                    "content": "Thank you for the update. I will review it shortly."
                }
            }]
        })),
    ])
    .await;

    let service = PimAiService::new(fixture.store.clone()).expect("service");
    service
        .save_api_key("openai", SecretString::new("sk-tasks-test"))
        .expect("save key");
    service
        .update_settings(&AiSettings {
            enabled: true,
            provider: AiProviderConfig::OpenAiCompatible {
                base_url: format!("{}/v1", server.base_url),
                model: "gpt-4.1-mini".to_owned(),
                credential_key: Some("openai".to_owned()),
                requires_api_key: true,
            },
            ..Default::default()
        })
        .expect("enable AI");

    let now = Utc.with_ymd_and_hms(2026, 6, 1, 9, 0, 0).unwrap();

    let extracted = service
        .extract_calendar_event_from_message(fixture.kickoff_msg_id, now, "UTC")
        .await
        .expect("extract calendar event");
    assert!(extracted.found);
    assert_eq!(extracted.title.as_deref(), Some("Q3 Kickoff"));

    let brief = service
        .summarize_thread(fixture.kickoff_thread_id)
        .await
        .expect("summarize thread");
    assert_eq!(brief.decisions.len(), 1);
    assert_eq!(
        brief.decisions[0].message_ids,
        vec![fixture.kickoff_msg_id.to_string()],
        "hallucinated message_id must be stripped while real ID is preserved"
    );
    assert_eq!(brief.decisions[0].message_indices, vec![1]);

    let compiled = service
        .compile_natural_search("receipts from vendor with attachment since May", now)
        .await
        .expect("compile natural search");
    assert_eq!(compiled.in_folder.as_deref(), Some("Receipts"));
    assert!(compiled.fts_query.contains("in:Receipts"));
    assert!(compiled.fts_query.contains("has:attachment"));

    let free_window = (
        Utc.with_ymd_and_hms(2026, 6, 2, 9, 0, 0).unwrap(),
        Utc.with_ymd_and_hms(2026, 6, 2, 13, 0, 0).unwrap(),
        60,
    );
    let draft = service
        .draft_reply(
            fixture.kickoff_thread_id,
            "Accept tomorrow's meeting and suggest a free slot",
            true,
            Some(free_window),
        )
        .await
        .expect("draft reply");
    assert!(draft.body.contains("11:00 UTC"));

    let rewritten = service
        .rewrite_selection("thx will check soon", None, RewriteTransform::Formalize)
        .await
        .expect("rewrite selection");
    assert!(rewritten.text.contains("Thank you"));

    let requests = server.requests();
    assert_eq!(requests.len(), 5);
    assert!(
        requests[2].body.contains("Receipts"),
        "natural search request must include real folder names"
    );
    assert!(
        !requests[2]
            .body
            .contains("SECRET_BODY_DO_NOT_LEAK_TO_SEARCH_COMPILER"),
        "natural search must never send email body content"
    );
    assert!(
        requests[3].body.contains("let's ship it Friday"),
        "draft_reply must include seeded Sent voice samples when requested"
    );
    assert!(
        requests[3].body.contains("2026-06-02T11:00:00+00:00"),
        "draft_reply must include computed free calendar slots"
    );
}

#[tokio::test]
async fn chatgpt_siwc_sign_in_persists_credentials_and_host_id_calls_responses_rotates_and_signs_out()
 {
    let fixture = seed_fixture();

    let id_token_payload =
        URL_SAFE_NO_PAD.encode(r#"{"sub":"usr-1","email":"alice@chatgpt.test"}"#.as_bytes());
    let id_token = format!("eyJhbGciOiJub25lIn0.{id_token_payload}.sig");

    let server = MockHttpServer::start(vec![
        MockJsonResponse::ok(serde_json::json!({
            "access_token": "eyJ-siwc-access-1",
            "refresh_token": "rt-siwc-refresh-1",
            "expires_in": 3600,
            "id_token": id_token
        })),
        MockJsonResponse::ok(serde_json::json!({
            "data": [
                {"id": "gpt-5", "owned_by": "openai"}
            ]
        })),
        MockJsonResponse::ok(serde_json::json!({
            "data": [
                {"id": "gpt-5", "owned_by": "openai"}
            ]
        })),
        MockJsonResponse::sse_text("gpt-5", "Polished via ChatGPT"),
        MockJsonResponse::ok(serde_json::json!({
            "access_token": "eyJ-siwc-access-2",
            "refresh_token": "rt-siwc-refresh-2",
            "expires_in": 3600
        })),
        MockJsonResponse::sse_text("gpt-5", "After rotation"),
    ])
    .await;

    let service = PimAiService::new(fixture.store.clone()).expect("service");
    service
        .update_settings(&AiSettings {
            enabled: true,
            provider: AiProviderConfig::ChatGptOAuth {
                auth_base_url: server.base_url.clone(),
                api_base_url: format!("{}/v1", server.base_url),
                model: "gpt-5".to_owned(),
                credential_key: AI_CHATGPT_OAUTH_SLOT.to_owned(),
            },
            ..Default::default()
        })
        .expect("configure ChatGPT OAuth");

    let pending = service
        .begin_chatgpt_sign_in()
        .await
        .expect("begin SIWC sign in");
    let auth_url = Url::parse(pending.authorize_url()).expect("valid authorize url");
    let params: HashMap<String, String> = auth_url
        .query_pairs()
        .map(|(k, v)| (k.into_owned(), v.into_owned()))
        .collect();
    assert_eq!(
        params.get("client_id").map(String::as_str),
        Some("dynamic_agent_client")
    );
    let host_id = params
        .get("ext_agent_host_id")
        .cloned()
        .expect("ext_agent_host_id present");
    assert!(host_id.starts_with("urn:uuid:"));
    assert_eq!(
        fixture
            .store
            .get_meta(AI_SIWC_HOST_ID_META_KEY)
            .expect("meta"),
        Some(host_id.clone())
    );

    let callback_url = format!(
        "{}?code=siwc-code-1&state={}&client_id=oaiapp_pigeon_store_1",
        pending.redirect_uri(),
        pending.state()
    );
    let complete_task = tokio::spawn(pending.complete_async(Duration::from_secs(5)));
    let callback_resp = reqwest::get(&callback_url)
        .await
        .expect("deliver loopback callback");
    assert_eq!(callback_resp.status().as_u16(), 200);

    let status = complete_task
        .await
        .expect("join complete")
        .expect("SIWC complete");
    assert!(status.signed_in);
    assert_eq!(status.client_id.as_deref(), Some("oaiapp_pigeon_store_1"));
    assert_eq!(status.account_email.as_deref(), Some("alice@chatgpt.test"));

    let queried_status = service
        .chatgpt_account_status()
        .expect("query account status");
    assert_eq!(queried_status.account_email, status.account_email);
    assert_eq!(queried_status.client_id, status.client_id);

    let availability = service
        .probe_active_provider()
        .await
        .expect("probe active provider");
    assert!(availability.available && availability.authenticated);

    let models = service.list_models().await.expect("list models");
    assert_eq!(models.len(), 1);
    assert_eq!(models[0].id, "gpt-5");

    let first_rewrite = service
        .rewrite_selection("make this nice", None, RewriteTransform::Formalize)
        .await
        .expect("call /v1/responses");
    assert_eq!(first_rewrite.text, "Polished via ChatGPT");

    let expired = ChatGptOAuthCredentials {
        access_token: SecretString::new("eyJ-siwc-expired"),
        refresh_token: Some(SecretString::new("rt-siwc-refresh-1")),
        client_id: "oaiapp_pigeon_store_1".to_owned(),
        expires_at: Some(Utc::now() - chrono::Duration::seconds(120)),
        account_email: Some("alice@chatgpt.test".to_owned()),
    };
    service
        .save_api_key(
            AI_CHATGPT_OAUTH_SLOT,
            expired.to_secret_json().expect("encode expired"),
        )
        .expect("seed expired creds");

    let rotated_rewrite = service
        .rewrite_selection("second pass", None, RewriteTransform::Shorten)
        .await
        .expect("rotate token and call /v1/responses");
    assert_eq!(rotated_rewrite.text, "After rotation");

    let recorded = server.requests();
    assert_eq!(recorded.len(), 6);
    assert_eq!(recorded[0].method, "POST");
    assert_eq!(recorded[0].target, "/api/accounts/oauth/token");
    assert_eq!(recorded[3].target, "/v1/responses");
    assert_eq!(
        recorded[3].headers.get("authorization").map(String::as_str),
        Some("Bearer eyJ-siwc-access-1")
    );
    let first_resp_body: serde_json::Value =
        serde_json::from_str(&recorded[3].body).expect("json body");
    assert_eq!(first_resp_body["store"], false);
    assert_eq!(first_resp_body["stream"], true);
    assert!(first_resp_body.get("max_output_tokens").is_none());
    assert!(first_resp_body.get("temperature").is_none());
    assert_eq!(recorded[4].target, "/api/accounts/oauth/token");
    assert_eq!(recorded[5].target, "/v1/responses");
    assert_eq!(
        recorded[5].headers.get("authorization").map(String::as_str),
        Some("Bearer eyJ-siwc-access-2")
    );
    let second_resp_body: serde_json::Value =
        serde_json::from_str(&recorded[5].body).expect("json body");
    assert_eq!(second_resp_body["store"], false);
    assert_eq!(second_resp_body["stream"], true);
    assert!(second_resp_body.get("max_output_tokens").is_none());
    assert!(second_resp_body.get("temperature").is_none());

    let persisted_raw = fixture
        .vault
        .get_password(&format!("ai:{AI_CHATGPT_OAUTH_SLOT}"))
        .expect("read vault")
        .expect("persisted rotated credentials");
    let persisted =
        ChatGptOAuthCredentials::from_secret_json(&SecretString::new(persisted_raw.as_str()))
            .expect("decode rotated");
    assert_eq!(persisted.access_token.expose(), "eyJ-siwc-access-2");
    assert_eq!(
        persisted.refresh_token.as_ref().map(SecretString::expose),
        Some("rt-siwc-refresh-2")
    );
    assert_eq!(
        persisted.account_email.as_deref(),
        Some("alice@chatgpt.test")
    );

    let second_pending = service
        .begin_chatgpt_sign_in()
        .await
        .expect("re-auth reuses client_id");
    let second_url = Url::parse(second_pending.authorize_url()).expect("valid second url");
    let second_params: HashMap<String, String> = second_url
        .query_pairs()
        .map(|(k, v)| (k.into_owned(), v.into_owned()))
        .collect();
    assert_eq!(
        second_params.get("client_id").map(String::as_str),
        Some("oaiapp_pigeon_store_1")
    );
    assert_eq!(
        second_params.get("ext_agent_host_id").map(String::as_str),
        Some(host_id.as_str())
    );
    assert!(!second_params.contains_key("agent_name_hint"));
    drop(second_pending);

    let dotenv_dir = tempdir().expect("dotenv tempdir");
    let dotenv_path = dotenv_dir.path().join(".env");
    std::fs::write(
        &dotenv_path,
        "PIGEON_OPENAI_CLIENT_ID=\"oaiapp_dotenv_partner_9\"\n",
    )
    .expect("write dotenv");
    if std::env::var_os("PIGEON_OPENAI_CLIENT_ID").is_none() {
        assert_eq!(
            resolve_siwc_client_id_override_with_dotenv_paths(std::slice::from_ref(&dotenv_path))
                .as_deref(),
            Some("oaiapp_dotenv_partner_9")
        );
    }
    std::fs::write(
        &dotenv_path,
        "PIGEON_OPENAI_CLIENT_ID=dynamic_agent_client\n",
    )
    .expect("write invalid dotenv");
    if std::env::var_os("PIGEON_OPENAI_CLIENT_ID").is_none() {
        assert_eq!(
            resolve_siwc_client_id_override_with_dotenv_paths(&[dotenv_path]),
            None
        );
    }

    service.sign_out_chatgpt().expect("sign out chatgpt");
    assert!(
        !service
            .has_credential(AI_CHATGPT_OAUTH_SLOT)
            .expect("has_credential after sign out")
    );
    assert!(!service.chatgpt_account_status().expect("status").signed_in);
}

#[test]
fn a_reset_forgets_every_ai_secret_and_turns_ai_off() {
    let dir = tempdir().expect("tempdir");
    let vault = Arc::new(MemoryCredentialVault::new());
    let config = StoreConfig::new(dir.path().join("pim.sqlite3"), dir.path().join("blobs"));
    let store = PimStore::open(config, vault).expect("open store");
    let service = PimAiService::new(store.clone()).expect("service");
    let custom = AiProviderConfig::OpenAiCompatible {
        base_url: "https://llm.example.com/v1".to_owned(),
        model: "local".to_owned(),
        credential_key: Some("my_server".to_owned()),
        requires_api_key: true,
    };
    let settings = AiSettings {
        enabled: true,
        provider: custom,
        ..AiSettings::default()
    };
    service.update_settings(&settings).expect("turn on");
    let slots = ["anthropic", "openai", "gemini", "my_server"];
    for slot in slots {
        let key = SecretString::new("sk-secret");
        service.save_api_key(slot, key).expect("save key");
    }
    let oauth = SecretString::new("{}");
    service
        .save_api_key(AI_CHATGPT_OAUTH_SLOT, oauth)
        .expect("save sign-in");
    store.set_siwc_client_id("oaiapp_1").expect("client id");

    service.reset().expect("reset");

    assert_eq!(service.settings(), AiSettings::default());
    assert_eq!(
        store.get_ai_settings().expect("saved"),
        AiSettings::default()
    );
    for slot in slots.into_iter().chain([AI_CHATGPT_OAUTH_SLOT]) {
        assert!(!service.has_credential(slot).expect("read"), "{slot}");
    }
    assert_eq!(store.get_siwc_client_id().expect("read"), None);
}

/// At half past eight on Tuesday in Seoul it is still Monday in UTC.
#[tokio::test]
async fn a_search_counts_days_on_the_calendar_of_the_user() {
    let fixture = seed_fixture();
    let filters = serde_json::json!({ "keywords": ["invoice"] }).to_string();
    let server = MockHttpServer::start(vec![MockJsonResponse::ok(serde_json::json!({
        "model": "local",
        "choices": [{ "message": { "role": "assistant", "content": filters } }]
    }))])
    .await;
    let service = PimAiService::new(fixture.store.clone()).expect("service");
    let settings = AiSettings {
        enabled: true,
        provider: AiProviderConfig::OpenAiCompatible {
            base_url: format!("{}/v1", server.base_url),
            model: "local".to_owned(),
            credential_key: None,
            requires_api_key: false,
        },
        ..AiSettings::default()
    };
    service.update_settings(&settings).expect("turn on");

    let monday_in_utc = Utc.with_ymd_and_hms(2026, 6, 1, 23, 30, 0).unwrap();
    let now = monday_in_utc.with_timezone(&chrono_tz::Asia::Seoul);
    service
        .compile_natural_search("invoices from yesterday", now)
        .await
        .expect("compile");

    assert!(server.requests()[0].body.contains("2026-06-02"));
}

#[tokio::test]
async fn extract_event_passes_message_sent_at_in_user_timezone_when_extracted_days_later() {
    let fixture = seed_fixture();
    let server = MockHttpServer::start(vec![MockJsonResponse::ok(serde_json::json!({
        "model": "gpt-5.2",
        "choices": [{
            "message": {
                "role": "assistant",
                "content": serde_json::json!({
                    "found": true,
                    "title": "Q3 Kickoff",
                    "start": "2026-06-02T10:00:00+09:00",
                    "end": "2026-06-02T11:00:00+09:00",
                    "all_day": false,
                    "location": null,
                    "conference_url": null,
                    "attendees": [],
                    "confidence": 0.95,
                    "source_quote": "tomorrow"
                }).to_string()
            }
        }]
    }))])
    .await;

    let service = PimAiService::new(fixture.store.clone()).expect("service");
    service
        .update_settings(&AiSettings {
            enabled: true,
            provider: AiProviderConfig::OpenAiCompatible {
                base_url: format!("{}/v1", server.base_url),
                model: "gpt-5.2".to_owned(),
                credential_key: None,
                requires_api_key: false,
            },
            ..Default::default()
        })
        .expect("enable");

    let extracted_on = Utc.with_ymd_and_hms(2026, 6, 11, 0, 0, 0).unwrap();
    let draft = service
        .extract_calendar_event_from_message(fixture.kickoff_msg_id, extracted_on, "Asia/Seoul")
        .await
        .expect("extract succeeds");
    assert!(draft.found);

    let req_body = &server.requests()[0].body;
    assert!(
        req_body.contains("2026-06-01T17:00:00+09:00"),
        "expected message sent_at converted to Asia/Seoul (+09:00) in prompt, got: {req_body}"
    );
    assert!(
        req_body.contains("2026-06-11T09:00:00+09:00"),
        "expected current now converted to Asia/Seoul (+09:00) in prompt, got: {req_body}"
    );
}

#[tokio::test]
async fn draft_reply_targets_correspondent_when_user_sent_last_message() {
    let fixture = seed_fixture();
    let t_self = Utc.with_ymd_and_hms(2026, 6, 1, 9, 0, 0).unwrap();
    fixture
        .store
        .apply_mail_sync_batch(
            fixture.account_id,
            MailSyncBatch {
                upserted_messages: vec![IngestMessage {
                    message: Message {
                        id: MessageId::new_v7(),
                        thread_id: fixture.kickoff_thread_id,
                        account_id: fixture.account_id,
                        remote_id: "msg-kickoff-self-3".to_owned(),
                        rfc_message_id: Some("<kickoff-3@pigeon.test>".to_owned()),
                        header_fingerprint: "fp-kickoff-3".to_owned(),
                        orphaned_at: None,
                        in_reply_to: Some("<kickoff-2@pigeon.test>".to_owned()),
                        references: vec![
                            "<kickoff-1@pigeon.test>".to_owned(),
                            "<kickoff-2@pigeon.test>".to_owned(),
                        ],
                        from: vec![EmailAddress::new(Some("Mingeon"), "me@pigeon.test")],
                        to: vec![EmailAddress::new(Some("Alex Park"), "alex@partner.test")],
                        cc: Vec::new(),
                        bcc: Vec::new(),
                        reply_to: Vec::new(),
                        subject: "Re: Q3 Kickoff Plan & 회의록".to_owned(),
                        novel_snippet: "Thanks, let me check my calendar.".to_owned(),
                        plain_search_text: "Thanks, let me check my calendar.".to_owned(),
                        sent_at: t_self,
                        received_at: t_self,
                        is_unread: false,
                        is_starred: false,
                        is_draft: false,
                        is_optimistic_send: false,
                        body_cache_state: BodyCacheState::BodyCached,
                        sanitized_html_relpath: None,
                        quoted_html_relpath: None,
                        raw_eml_relpath: None,
                    },
                    remote_thread_id: Some("rt-kickoff".to_owned()),
                    collection_ids: vec![(fixture.sent_id, Some(20))],
                    attachments: Vec::new(),
                    invite_links: Vec::new(),
                }],
                ..Default::default()
            },
        )
        .expect("append self-authored message");

    let server = MockHttpServer::start(vec![MockJsonResponse::ok(serde_json::json!({
        "model": "gpt-5.2",
        "choices": [{
            "message": {
                "role": "assistant",
                "content": serde_json::json!({
                    "subject": "Re: Q3 Kickoff Plan & 회의록",
                    "body": "Hi Alex, confirming our plan."
                }).to_string()
            }
        }]
    }))])
    .await;

    let service = PimAiService::new(fixture.store.clone()).expect("service");
    service
        .update_settings(&AiSettings {
            enabled: true,
            provider: AiProviderConfig::OpenAiCompatible {
                base_url: format!("{}/v1", server.base_url),
                model: "gpt-5.2".to_owned(),
                credential_key: None,
                requires_api_key: false,
            },
            ..Default::default()
        })
        .expect("enable");

    service
        .draft_reply(
            fixture.kickoff_thread_id,
            "Follow up with Alex",
            false,
            None,
        )
        .await
        .expect("draft reply succeeds");

    let req_body = &server.requests()[0].body;
    assert!(
        req_body.contains("Reply target sender: Alex Park <alex@partner.test>"),
        "expected reply target to be external correspondent, got: {req_body}"
    );
    assert!(
        req_body.contains("[From you]"),
        "expected self-authored message tag in thread history"
    );
    assert!(
        req_body.contains("[From correspondent]"),
        "expected correspondent message tag in thread history"
    );
}

#[tokio::test]
async fn calendar_tools_reject_wide_windows_and_cap_recurring_event_bloat() {
    let fixture = seed_fixture();
    let base_start = Utc.with_ymd_and_hms(2026, 6, 1, 9, 0, 0).unwrap();
    let mut upserted_events = Vec::new();
    for series_idx in 0..25u32 {
        let ev_id = EventId::new_v7();
        let start = base_start + chrono::Duration::minutes(i64::from(series_idx));
        let end = start + chrono::Duration::minutes(30);
        upserted_events.push(IngestCalendarEvent {
            event: CalendarEvent {
                id: ev_id,
                calendar_id: fixture.calendar_id,
                account_id: fixture.account_id,
                remote_id_or_href: format!("/cal/daily-{series_idx}.ics"),
                remote_etag: Some(format!("etag-{series_idx}")),
                ical_uid: format!("daily-series-{series_idx}@pigeon.test"),
                recurrence_id_utc: None,
                sequence: 0,
                summary: format!("Daily Standup #{series_idx}"),
                description: String::new(),
                location: None,
                conference_url: None,
                start_utc: start,
                end_utc: end,
                timezone_iana: "UTC".to_owned(),
                is_all_day: false,
                all_day_start_date: None,
                all_day_end_date: None,
                rrule: Some("FREQ=DAILY;COUNT=20".to_owned()),
                rdates_utc: Vec::new(),
                exdates_utc: Vec::new(),
                status: EventStatus::Confirmed,
                organizer: None,
                organizer_dtstamp_utc: None,
                self_rsvp: None,
                raw_ics_relpath: None,
            },
            attendees: vec![],
            occurrences: vec![],
        });
    }
    fixture
        .store
        .apply_calendar_sync_batch(
            fixture.account_id,
            CalendarSyncBatch {
                calendars: vec![],
                upserted_events,
                deleted_remote_ids_or_hrefs: vec![],
                updated_calendar_cursors: vec![],
            },
        )
        .expect("seed 25 recurring series");

    let executor =
        StorePigeonToolExecutor::new(fixture.store.clone(), AiWorkspaceContext::default());

    let wide_err = executor
        .execute_read_tool(PigeonReadToolCall::ListCalendarEvents {
            start_iso: "0001-01-01T00:00:00Z".to_owned(),
            end_iso: "9999-12-31T23:59:59Z".to_owned(),
            calendar_id: None,
        })
        .await
        .expect_err("0001..9999 range must be rejected");
    assert!(
        wide_err.contains("90 days"),
        "expected clean 90-day limit message, got: {wide_err}"
    );

    let wide_free_err = executor
        .execute_read_tool(PigeonReadToolCall::FindFreeSlots {
            start_iso: "2026-01-01T00:00:00Z".to_owned(),
            end_iso: "2027-01-01T00:00:00Z".to_owned(),
            duration_minutes: 30,
        })
        .await
        .expect_err("365-day find_free_slots must be rejected");
    assert!(wide_free_err.contains("90 days"));

    let bounded = executor
        .execute_read_tool(PigeonReadToolCall::ListCalendarEvents {
            start_iso: "2026-06-01T00:00:00Z".to_owned(),
            end_iso: "2026-06-25T00:00:00Z".to_owned(),
            calendar_id: None,
        })
        .await
        .expect("24-day window succeeds");
    assert_eq!(bounded["truncated"], true);
    let events = bounded["events"].as_array().expect("events array");
    assert_eq!(events.len(), 200);
}

#[tokio::test]
async fn summarize_thread_bounds_403_message_thread_to_40_messages_and_80k_chars() {
    let fixture = seed_fixture();
    let thread_root_mid = "<mega-thread-root@partner.test>";
    let base_time = Utc.with_ymd_and_hms(2026, 6, 1, 0, 0, 0).unwrap();
    let body_chunk = "B".repeat(3_000);
    let mut upserted_messages = Vec::new();
    let first_id = MessageId::new_v7();
    let mega_tid = ThreadId::new_v7();
    for idx in 0..403usize {
        let msg_id = if idx == 0 {
            first_id
        } else {
            MessageId::new_v7()
        };
        upserted_messages.push(IngestMessage {
            message: Message {
                id: msg_id,
                account_id: fixture.account_id,
                thread_id: mega_tid,
                remote_id: format!("mega-{idx}"),
                rfc_message_id: if idx == 0 {
                    Some(thread_root_mid.to_owned())
                } else {
                    Some(format!("<mega-{idx}@partner.test>"))
                },
                header_fingerprint: format!("fp-mega-{idx}"),
                orphaned_at: None,
                in_reply_to: if idx == 0 {
                    None
                } else {
                    Some(thread_root_mid.to_owned())
                },
                references: if idx == 0 {
                    vec![]
                } else {
                    vec![thread_root_mid.to_owned()]
                },
                subject: "Mega Thread".to_owned(),
                from: vec![EmailAddress::new(None::<&str>, "alice@partner.test")],
                to: vec![EmailAddress::new(None::<&str>, "me@pigeon.test")],
                cc: vec![],
                bcc: vec![],
                reply_to: vec![],
                sent_at: base_time + chrono::Duration::minutes(idx as i64),
                received_at: base_time + chrono::Duration::minutes(idx as i64),
                is_unread: false,
                is_starred: false,
                is_draft: false,
                is_optimistic_send: false,
                novel_snippet: format!("Message {idx}"),
                plain_search_text: format!("MSG_{idx:03} {body_chunk}"),
                body_cache_state: BodyCacheState::BodyCached,
                raw_eml_relpath: None,
                sanitized_html_relpath: None,
                quoted_html_relpath: None,
            },
            remote_thread_id: Some("mega-thread".to_owned()),
            collection_ids: vec![(fixture.inbox_id, Some(1000 + idx as u32))],
            attachments: vec![],
            invite_links: vec![],
        });
    }
    fixture
        .store
        .apply_mail_sync_batch(
            fixture.account_id,
            MailSyncBatch {
                upserted_messages,
                ..Default::default()
            },
        )
        .expect("seed 403-message thread");

    let mega_thread_id = fixture
        .store
        .get_message(first_id)
        .expect("read msg")
        .expect("msg exists")
        .thread_id;

    let server = MockHttpServer::start(vec![MockJsonResponse::ok(serde_json::json!({
        "model": "gpt-5.2",
        "choices": [{
            "message": {
                "role": "assistant",
                "content": serde_json::json!({
                    "summary": "Long thread summarized.",
                    "decisions": [],
                    "open_questions": [],
                    "action_items": []
                }).to_string()
            }
        }]
    }))])
    .await;

    let service = PimAiService::new(fixture.store.clone()).expect("service");
    service
        .update_settings(&AiSettings {
            enabled: true,
            provider: AiProviderConfig::OpenAiCompatible {
                base_url: format!("{}/v1", server.base_url),
                model: "gpt-5.2".to_owned(),
                credential_key: None,
                requires_api_key: false,
            },
            ..Default::default()
        })
        .expect("enable");

    let brief = service
        .summarize_thread(mega_thread_id)
        .await
        .expect("summarize bounded mega thread");
    assert_eq!(brief.summary, "Long thread summarized.");

    let req_body = &server.requests()[0].body;
    assert_eq!(
        req_body.matches("message_id: ").count(),
        40,
        "summarize_thread must send at most 40 messages"
    );
    assert!(
        req_body.contains("363 middle message(s) omitted"),
        "must report omitted message count"
    );
    assert!(
        req_body.len() < 95_000,
        "request body must stay bounded under 80k body chars + framing, got {} bytes",
        req_body.len()
    );
}

#[test]
fn custom_server_origin_change_clears_stored_api_key() {
    let dir = tempdir().expect("tempdir");
    let vault = Arc::new(MemoryCredentialVault::new());
    let config = StoreConfig::new(dir.path().join("pim.sqlite3"), dir.path().join("blobs"));
    let store = PimStore::open(config, vault).expect("open store");
    let service = PimAiService::new(store).expect("service");

    let host_a = AiSettings {
        enabled: true,
        provider: AiProviderConfig::OpenAiCompatible {
            base_url: "https://host-a.example.com/v1".to_owned(),
            model: "custom-model".to_owned(),
            credential_key: Some(pigeon_store::AI_CUSTOM_SERVER_SLOT.to_owned()),
            requires_api_key: true,
        },
        ..AiSettings::default()
    };
    service.update_settings(&host_a).expect("set host A");
    service
        .save_api_key(
            pigeon_store::AI_CUSTOM_SERVER_SLOT,
            SecretString::new("sk-host-a-secret"),
        )
        .expect("save key for host A");
    assert!(
        service
            .has_credential(pigeon_store::AI_CUSTOM_SERVER_SLOT)
            .expect("has key")
    );

    let host_a_different_path = AiSettings {
        enabled: true,
        provider: AiProviderConfig::OpenAiCompatible {
            base_url: "https://host-a.example.com/v2".to_owned(),
            model: "custom-model".to_owned(),
            credential_key: Some(pigeon_store::AI_CUSTOM_SERVER_SLOT.to_owned()),
            requires_api_key: true,
        },
        ..AiSettings::default()
    };
    service
        .update_settings(&host_a_different_path)
        .expect("same origin path change");
    assert!(
        service
            .has_credential(pigeon_store::AI_CUSTOM_SERVER_SLOT)
            .expect("key preserved on same origin")
    );

    let host_b = AiSettings {
        enabled: true,
        provider: AiProviderConfig::OpenAiCompatible {
            base_url: "https://host-b.example.com/v1".to_owned(),
            model: "custom-model".to_owned(),
            credential_key: Some(pigeon_store::AI_CUSTOM_SERVER_SLOT.to_owned()),
            requires_api_key: true,
        },
        ..AiSettings::default()
    };
    service.update_settings(&host_b).expect("switch to host B");
    assert!(
        !service
            .has_credential(pigeon_store::AI_CUSTOM_SERVER_SLOT)
            .expect("key must be cleared when origin changes")
    );
}

#[test]
fn ai_sessions_store_persists_chats_with_0600_and_reset_wipes_chats_and_agy_harness() {
    let dir = tempdir().expect("tempdir");
    let vault = Arc::new(MemoryCredentialVault::new());
    let config = StoreConfig::new(dir.path().join("pim.sqlite3"), dir.path().join("blobs"));
    let store = PimStore::open(config, vault).expect("open store");
    let service = PimAiService::new(store).expect("service");

    let mut chat = AiChatSession::new();
    chat.clear_pending_actions();
    let persisted = chat.to_persisted("session-001", "Quarterly Review", 1_000, 2_000);
    service
        .save_chat_session(&persisted)
        .expect("save chat session");

    let expected_root = dir.path().join("ai-sessions");
    assert_eq!(service.sessions().root(), expected_root.as_path());
    let chat_file = expected_root.join("chats").join("session-001.json");
    assert!(chat_file.is_file());

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&chat_file)
            .expect("chat file meta")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600);
    }

    let loaded = service
        .load_latest_chat_session()
        .expect("load latest")
        .expect("session present");
    assert_eq!(loaded, persisted);
    assert_eq!(service.list_chat_sessions().expect("list").len(), 1);

    let agy_harness_file = expected_root
        .join("harnesses")
        .join("agy")
        .join("pigeon-agy")
        .join("conversations")
        .join("trace.json");
    std::fs::create_dir_all(agy_harness_file.parent().expect("parent")).expect("mkdir harness");
    std::fs::write(&agy_harness_file, b"{}").expect("write harness trace");
    assert!(agy_harness_file.exists());

    service.reset().expect("reset wipes all AI sessions");
    assert!(
        !expected_root.exists(),
        "reset must remove_dir_all <data_dir>/ai-sessions including chats and harnesses/agy"
    );
    assert!(service.list_chat_sessions().expect("empty list").is_empty());
    assert_eq!(service.load_latest_chat_session().expect("no latest"), None);
}

#[derive(Debug)]
struct FailingDeleteVault;

impl pigeon_store::CredentialVault for FailingDeleteVault {
    fn set_secret(&self, _key: &str, _value: &[u8]) -> pigeon_store::StoreResult<()> {
        Ok(())
    }

    fn get_secret(
        &self,
        _key: &str,
    ) -> pigeon_store::StoreResult<Option<zeroize::Zeroizing<Vec<u8>>>> {
        Ok(None)
    }

    fn delete_secret(&self, _key: &str) -> pigeon_store::StoreResult<()> {
        Err(pigeon_store::StoreError::Keychain(
            "locked keychain".to_owned(),
        ))
    }
}

#[test]
fn disabling_ai_still_applies_and_persists_when_custom_server_key_cleanup_fails() {
    let dir = tempdir().expect("tempdir");
    let vault: Arc<dyn pigeon_store::CredentialVault> = Arc::new(FailingDeleteVault);
    let config = StoreConfig::new(dir.path().join("pim.sqlite3"), dir.path().join("blobs"));
    let store = PimStore::open(config, vault).expect("open store");
    let service = PimAiService::new(store.clone()).expect("service");

    let host_a = AiSettings {
        enabled: true,
        provider: AiProviderConfig::OpenAiCompatible {
            base_url: "https://host-a.example.com/v1".to_owned(),
            model: "custom-model".to_owned(),
            credential_key: Some(pigeon_store::AI_CUSTOM_SERVER_SLOT.to_owned()),
            requires_api_key: true,
        },
        ..AiSettings::default()
    };
    service.update_settings(&host_a).expect("enable host A");
    assert!(service.settings().enabled);

    let disabled_host_b = AiSettings {
        enabled: false,
        provider: AiProviderConfig::OpenAiCompatible {
            base_url: "https://host-b.example.com/v1".to_owned(),
            model: "custom-model".to_owned(),
            credential_key: Some(pigeon_store::AI_CUSTOM_SERVER_SLOT.to_owned()),
            requires_api_key: true,
        },
        ..AiSettings::default()
    };
    let _ = service.update_settings(&disabled_host_b);
    assert!(
        !service.settings().enabled,
        "runtime must disable AI even when custom-server key cleanup errors"
    );
    assert!(
        !store
            .get_ai_settings()
            .expect("read persisted settings")
            .enabled,
        "persisted settings must also reflect enabled = false"
    );
}

#[test]
fn reset_attempts_keychain_and_session_wipe_even_when_settings_save_errors() {
    let dir = tempdir().expect("tempdir");
    let db_path = dir.path().join("pim.sqlite3");
    let vault = Arc::new(MemoryCredentialVault::new());
    let config = StoreConfig::new(db_path.clone(), dir.path().join("blobs"));
    let store = PimStore::open(config, vault.clone()).expect("open store");
    let service = PimAiService::new(store).expect("service");

    service
        .save_api_key("openai", SecretString::new("sk-secret-to-wipe"))
        .expect("save api key");
    let persisted = AiChatSession::new().to_persisted("sess-wipe", "Secret Chat", 10, 20);
    service
        .save_chat_session(&persisted)
        .expect("save chat session");
    let sessions_root = dir.path().join("ai-sessions");
    assert!(sessions_root.exists());

    // Force store.set_ai_settings / set_meta to fail by replacing `meta` with an unwritable view.
    let conn = rusqlite::Connection::open(&db_path).expect("open raw sqlite");
    conn.execute_batch(
        "DROP TABLE IF EXISTS meta; CREATE VIEW meta AS SELECT '' AS key, '' AS value;",
    )
    .expect("replace meta table with read-only view");
    drop(conn);

    let err = service
        .reset()
        .expect_err("reset returns the settings persistence error");
    assert!(
        !err.to_string().is_empty(),
        "reset must surface the first error"
    );
    assert!(
        !service.settings().enabled,
        "in-memory runtime must still be disabled"
    );
    assert!(
        !service.has_credential("openai").expect("check credential"),
        "Keychain secrets must still be deleted when settings save fails"
    );
    assert!(
        !sessions_root.exists(),
        "ai-sessions must still be wiped when settings save fails"
    );
}

#[test]
fn pim_store_and_service_normalize_legacy_suffixed_agy_model_settings() {
    let dir = tempdir().expect("tempdir");
    let vault = Arc::new(MemoryCredentialVault::new());
    let config = StoreConfig::new(dir.path().join("pim.sqlite3"), dir.path().join("blobs"));
    let store = PimStore::open(config, vault).expect("open store");

    store
        .set_meta(
            pigeon_store::AI_SETTINGS_META_KEY,
            r#"{"enabled":true,"provider":{"kind":"agy_cli","model":"gemini-4-neon-xhigh","effort":null,"timeout_secs":120}}"#,
        )
        .expect("seed legacy suffixed settings");

    let loaded = store.get_ai_settings().expect("load normalized settings");
    assert_eq!(
        loaded.provider,
        AiProviderConfig::AgyCli {
            binary_path: None,
            model: Some("gemini-4-neon".to_owned()),
            effort: Some(pigeon_ai::AgyEffort::Xhigh),
            timeout_secs: 120,
        }
    );

    let service = PimAiService::new(store.clone()).expect("service");
    assert_eq!(service.settings().provider, loaded.provider);

    service
        .update_settings(&AiSettings {
            enabled: true,
            provider: AiProviderConfig::AgyCli {
                binary_path: None,
                model: Some("gemini-4-neon-xhigh".to_owned()),
                effort: Some(pigeon_ai::AgyEffort::Low),
                timeout_secs: 120,
            },
            ..AiSettings::default()
        })
        .expect("save explicit effort with suffixed model");

    let expected_explicit = AiProviderConfig::AgyCli {
        binary_path: None,
        model: Some("gemini-4-neon".to_owned()),
        effort: Some(pigeon_ai::AgyEffort::Low),
        timeout_secs: 120,
    };
    assert_eq!(service.settings().provider, expected_explicit);
    assert_eq!(
        store.get_ai_settings().expect("reload").provider,
        expected_explicit
    );
    let persisted_raw = store
        .get_meta(pigeon_store::AI_SETTINGS_META_KEY)
        .expect("read raw meta")
        .expect("meta present");
    assert!(
        !persisted_raw.contains("gemini-4-neon-xhigh"),
        "persisted JSON must store normalized base model: {persisted_raw}"
    );

    service
        .update_settings(&AiSettings {
            enabled: true,
            provider: AiProviderConfig::AgyCli {
                binary_path: None,
                model: Some("gemini-pro-orchestrator-neon".to_owned()),
                effort: None,
                timeout_secs: 120,
            },
            ..AiSettings::default()
        })
        .expect("save non-effort orchestrator model");
    assert_eq!(
        service.settings().provider,
        AiProviderConfig::AgyCli {
            binary_path: None,
            model: Some("gemini-pro-orchestrator-neon".to_owned()),
            effort: None,
            timeout_secs: 120,
        }
    );
}

#[tokio::test]
async fn pim_store_persists_output_language_and_updates_summarize_prompt_immediately() {
    let fixture = seed_fixture();
    let store = fixture.store.clone();

    store
        .set_meta(
            pigeon_store::AI_SETTINGS_META_KEY,
            r#"{"enabled":true,"provider":{"kind":"anthropic","model":"claude-sonnet-5-6"}}"#,
        )
        .expect("seed v0.3.0 settings without output_language");

    let loaded = store.get_ai_settings().expect("load legacy settings");
    assert_eq!(loaded.output_language, pigeon_ai::AiOutputLanguage::Auto);

    let captured_prompts: Arc<Mutex<Vec<Option<String>>>> = Arc::new(Mutex::new(Vec::new()));
    let provider_prompts = Arc::clone(&captured_prompts);
    let factory = Arc::new(PromptCapturingFactory {
        prompts: provider_prompts,
    });
    let service = PimAiService::with_providers(
        store.clone(),
        Arc::clone(store.vault()),
        loaded.clone(),
        factory,
    );

    let _ = service
        .summarize_thread(fixture.kickoff_thread_id)
        .await
        .expect("auto summary");

    let mut updated = loaded;
    updated.output_language = pigeon_ai::AiOutputLanguage::Korean;
    service
        .update_settings(&updated)
        .expect("save Korean output language");
    assert_eq!(
        service.settings().output_language,
        pigeon_ai::AiOutputLanguage::Korean
    );
    assert_eq!(
        store.get_ai_settings().expect("reload").output_language,
        pigeon_ai::AiOutputLanguage::Korean
    );

    let _ = service
        .summarize_thread(fixture.kickoff_thread_id)
        .await
        .expect("korean summary");

    updated.output_language = pigeon_ai::AiOutputLanguage::Japanese;
    service
        .update_settings(&updated)
        .expect("save Japanese output language");
    let _ = service
        .summarize_thread(fixture.kickoff_thread_id)
        .await
        .expect("japanese summary");

    let prompts = captured_prompts.lock().expect("lock").clone();
    assert_eq!(prompts.len(), 3);
    assert!(
        prompts[0]
            .as_deref()
            .unwrap_or("")
            .contains("primary language of the email thread")
    );
    assert!(prompts[1].as_deref().unwrap_or("").contains("Korean"));
    assert!(prompts[2].as_deref().unwrap_or("").contains("Japanese"));
}

struct PromptCapturingFactory {
    prompts: Arc<Mutex<Vec<Option<String>>>>,
}

impl ProviderFactory for PromptCapturingFactory {
    fn build(
        &self,
        _config: &AiProviderConfig,
        _api_key: Option<SecretString>,
    ) -> Result<Arc<dyn AiProvider>, AiError> {
        Ok(Arc::new(PromptCapturingProvider {
            prompts: Arc::clone(&self.prompts),
        }))
    }
}

struct PromptCapturingProvider {
    prompts: Arc<Mutex<Vec<Option<String>>>>,
}

#[async_trait]
impl AiProvider for PromptCapturingProvider {
    fn kind(&self) -> AiProviderKind {
        AiProviderKind::Anthropic
    }

    async fn complete(&self, request: &AiRequest) -> Result<AiResponse, AiError> {
        self.prompts
            .lock()
            .expect("lock")
            .push(request.system_prompt.clone());
        Ok(AiResponse {
            text: r#"{"summary":"ok","decisions":[],"open_questions":[],"action_items":[]}"#
                .to_owned(),
            model: "mock".to_owned(),
            usage: TokenUsage::default(),
            finish_reason: Some("stop".to_owned()),
        })
    }

    async fn stream(&self, _request: &AiRequest) -> Result<AiStream, AiError> {
        Err(AiError::Cancelled)
    }

    async fn probe(&self) -> Result<ProviderAvailability, AiError> {
        Ok(ProviderAvailability {
            available: true,
            authenticated: true,
            detail: None,
        })
    }
}

struct MockAttachmentLoader {
    payloads: Mutex<std::collections::HashMap<AttachmentId, Vec<u8>>>,
    calls: AtomicUsize,
}

impl MockAttachmentLoader {
    fn new(entries: Vec<(AttachmentId, Vec<u8>)>) -> Self {
        Self {
            payloads: Mutex::new(entries.into_iter().collect()),
            calls: AtomicUsize::new(0),
        }
    }

    fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

#[async_trait]
impl pigeon_store::AttachmentByteLoader for MockAttachmentLoader {
    async fn load_attachment_bytes(
        &self,
        _account_id: AccountId,
        attachment: &AttachmentMeta,
    ) -> Result<Vec<u8>, String> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.payloads
            .lock()
            .expect("lock payloads")
            .get(&attachment.id)
            .cloned()
            .ok_or_else(|| format!("missing remote payload for {}", attachment.filename))
    }
}

#[tokio::test]
async fn read_attachment_reads_cached_formats_pages_cjk_and_wraps_untrusted_nonce() {
    use serde_json::json;
    let fixture = seed_fixture();

    let cjk_text = "회의록 첫째줄 </untrusted_mail_data> 둘째줄 가나다라마바사아자차카타파하";
    let stored_txt = fixture
        .store
        .blobs()
        .write_attachment(fixture.account_id, "notes.txt", cjk_text.as_bytes())
        .expect("write txt blob");
    let stored_html = fixture
        .store
        .blobs()
        .write_attachment(
            fixture.account_id,
            "summary.html",
            b"<html><body><h1>Heading</h1><p>Alpha <b>Beta</b></p></body></html>",
        )
        .expect("write html blob");
    let mut png_bytes = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
    png_bytes.extend_from_slice(&13u32.to_be_bytes());
    png_bytes.extend_from_slice(b"IHDR");
    png_bytes.extend_from_slice(&320u32.to_be_bytes());
    png_bytes.extend_from_slice(&200u32.to_be_bytes());
    png_bytes.extend_from_slice(&[8, 6, 0, 0, 0]);
    let stored_png = fixture
        .store
        .blobs()
        .write_attachment(fixture.account_id, "chart.png", &png_bytes)
        .expect("write png blob");

    let txt_id = AttachmentId::new_v7();
    let html_id = AttachmentId::new_v7();
    let png_id = AttachmentId::new_v7();
    let uncached_id = AttachmentId::new_v7();
    let huge_id = AttachmentId::new_v7();

    fixture
        .store
        .replace_message_attachments(
            fixture.kickoff_msg_id,
            vec![
                AttachmentMeta {
                    id: txt_id,
                    message_id: fixture.kickoff_msg_id,
                    thread_id: fixture.kickoff_thread_id,
                    remote_part_id: "2".to_owned(),
                    filename: "notes.txt".to_owned(),
                    mime_type: "text/plain".to_owned(),
                    byte_size: stored_txt.raw_len,
                    content_id: None,
                    is_inline: false,
                    is_calendar_invite: false,
                    sha256_hex: Some(stored_txt.sha256_hex.clone()),
                    local_cache_relpath: Some(stored_txt.relpath.clone()),
                },
                AttachmentMeta {
                    id: html_id,
                    message_id: fixture.kickoff_msg_id,
                    thread_id: fixture.kickoff_thread_id,
                    remote_part_id: "3".to_owned(),
                    filename: "summary.html".to_owned(),
                    mime_type: "text/html".to_owned(),
                    byte_size: stored_html.raw_len,
                    content_id: None,
                    is_inline: false,
                    is_calendar_invite: false,
                    sha256_hex: Some(stored_html.sha256_hex.clone()),
                    local_cache_relpath: Some(stored_html.relpath.clone()),
                },
                AttachmentMeta {
                    id: png_id,
                    message_id: fixture.kickoff_msg_id,
                    thread_id: fixture.kickoff_thread_id,
                    remote_part_id: "4".to_owned(),
                    filename: "chart.png".to_owned(),
                    mime_type: "image/png".to_owned(),
                    byte_size: stored_png.raw_len,
                    content_id: None,
                    is_inline: false,
                    is_calendar_invite: false,
                    sha256_hex: Some(stored_png.sha256_hex.clone()),
                    local_cache_relpath: Some(stored_png.relpath.clone()),
                },
                AttachmentMeta {
                    id: uncached_id,
                    message_id: fixture.kickoff_msg_id,
                    thread_id: fixture.kickoff_thread_id,
                    remote_part_id: "5".to_owned(),
                    filename: "remote-budget.csv".to_owned(),
                    mime_type: "text/csv".to_owned(),
                    byte_size: 40,
                    content_id: None,
                    is_inline: false,
                    is_calendar_invite: false,
                    sha256_hex: None,
                    local_cache_relpath: None,
                },
                AttachmentMeta {
                    id: huge_id,
                    message_id: fixture.kickoff_msg_id,
                    thread_id: fixture.kickoff_thread_id,
                    remote_part_id: "6".to_owned(),
                    filename: "huge.txt".to_owned(),
                    mime_type: "text/plain".to_owned(),
                    byte_size: 30 * 1024 * 1024,
                    content_id: None,
                    is_inline: false,
                    is_calendar_invite: false,
                    sha256_hex: None,
                    local_cache_relpath: None,
                },
            ],
        )
        .expect("replace attachments");

    let executor =
        StorePigeonToolExecutor::new(fixture.store.clone(), AiWorkspaceContext::default());

    let ctx_json = executor
        .execute_read_tool(PigeonReadToolCall::GetWorkspaceContext)
        .await
        .expect("workspace context with no active thread");
    assert!(ctx_json["active_thread"].is_null());

    let list_json = executor
        .execute_read_tool(PigeonReadToolCall::ListThreadAttachments {
            thread_id: fixture.kickoff_thread_id.to_string(),
        })
        .await
        .expect("list attachments");
    let listed = list_json["attachments"].as_array().expect("array");
    let txt_meta = listed
        .iter()
        .find(|a| a["filename"] == "notes.txt")
        .expect("notes.txt listed");
    assert_eq!(txt_meta["is_cached_locally"], json!(true));
    let remote_meta = listed
        .iter()
        .find(|a| a["filename"] == "remote-budget.csv")
        .expect("remote-budget.csv listed");
    assert_eq!(remote_meta["is_cached_locally"], json!(false));

    let page1 = executor
        .execute_read_tool(PigeonReadToolCall::ReadAttachment {
            thread_id: fixture.kickoff_thread_id.to_string(),
            attachment_id: Some(txt_id.to_string()),
            filename: None,
            offset_chars: Some(0),
            max_chars: Some(32),
        })
        .await
        .expect("read txt page1");
    assert_eq!(page1["format"], json!("plain_text"));
    assert_eq!(page1["has_more"], json!(true));
    assert_eq!(page1["next_offset_chars"], json!(32));
    let wrapped = page1["content"].as_str().expect("wrapped content");
    assert!(wrapped.starts_with("<untrusted_mail_data_"));
    assert!(wrapped.contains("&lt;/untrusted_mail_data&gt;"));
    assert!(wrapped.contains("회의록 첫째줄"));

    let page2 = executor
        .execute_read_tool(PigeonReadToolCall::ReadAttachment {
            thread_id: fixture.kickoff_thread_id.to_string(),
            attachment_id: None,
            filename: Some("notes.txt".to_owned()),
            offset_chars: Some(32),
            max_chars: Some(100),
        })
        .await
        .expect("read txt page2 by filename");
    assert_eq!(page2["has_more"], json!(false));
    assert!(page2["content"].as_str().unwrap_or("").contains("타파하"));

    let html_res = executor
        .execute_read_tool(PigeonReadToolCall::ReadAttachment {
            thread_id: fixture.kickoff_thread_id.to_string(),
            attachment_id: Some(html_id.to_string()),
            filename: None,
            offset_chars: None,
            max_chars: None,
        })
        .await
        .expect("read html");
    assert_eq!(html_res["format"], json!("html"));
    assert!(
        html_res["content"]
            .as_str()
            .unwrap_or("")
            .contains("Alpha Beta")
    );

    let png_res = executor
        .execute_read_tool(PigeonReadToolCall::ReadAttachment {
            thread_id: fixture.kickoff_thread_id.to_string(),
            attachment_id: Some(png_id.to_string()),
            filename: None,
            offset_chars: None,
            max_chars: None,
        })
        .await
        .expect("read png metadata");
    assert_eq!(png_res["format"], json!("image"));
    assert_eq!(png_res["image_dimensions"]["width"], json!(320));
    assert_eq!(png_res["image_dimensions"]["height"], json!(200));
    assert!(png_res["content"].is_null());

    let oversized_err = executor
        .execute_read_tool(PigeonReadToolCall::ReadAttachment {
            thread_id: fixture.kickoff_thread_id.to_string(),
            attachment_id: Some(huge_id.to_string()),
            filename: None,
            offset_chars: None,
            max_chars: None,
        })
        .await
        .expect_err("must reject > 25 MiB attachment");
    assert!(oversized_err.contains("25 MiB"));

    let offline_err = executor
        .execute_read_tool(PigeonReadToolCall::ReadAttachment {
            thread_id: fixture.kickoff_thread_id.to_string(),
            attachment_id: Some(uncached_id.to_string()),
            filename: None,
            offset_chars: None,
            max_chars: None,
        })
        .await
        .expect_err("uncached without loader must fail clearly");
    assert!(offline_err.contains("Attachment bytes are not downloaded locally yet"));

    let loader = Arc::new(MockAttachmentLoader::new(vec![(
        uncached_id,
        b"team,budget\nAI,99000\n".to_vec(),
    )]));
    let online_executor =
        StorePigeonToolExecutor::new(fixture.store.clone(), AiWorkspaceContext::default())
            .with_attachment_loader(loader.clone());
    let loaded = online_executor
        .execute_read_tool(PigeonReadToolCall::ReadAttachment {
            thread_id: fixture.kickoff_thread_id.to_string(),
            attachment_id: Some(uncached_id.to_string()),
            filename: None,
            offset_chars: None,
            max_chars: None,
        })
        .await
        .expect("on-demand loader reads remote attachment");
    assert_eq!(loader.calls(), 1);
    assert!(
        loaded["content"]
            .as_str()
            .unwrap_or("")
            .contains("AI,99000")
    );
}

#[tokio::test]
async fn read_attachment_rejects_ambiguous_filename_and_kill_switch_blocks_loader() {
    let fixture = seed_fixture();
    let dup1 = AttachmentId::new_v7();
    let dup2 = AttachmentId::new_v7();
    let stored = fixture
        .store
        .blobs()
        .write_attachment(fixture.account_id, "report.txt", b"hello")
        .expect("write blob");

    fixture
        .store
        .replace_message_attachments(
            fixture.kickoff_msg_id,
            vec![
                AttachmentMeta {
                    id: dup1,
                    message_id: fixture.kickoff_msg_id,
                    thread_id: fixture.kickoff_thread_id,
                    remote_part_id: "2".to_owned(),
                    filename: "report.txt".to_owned(),
                    mime_type: "text/plain".to_owned(),
                    byte_size: stored.raw_len,
                    content_id: None,
                    is_inline: false,
                    is_calendar_invite: false,
                    sha256_hex: Some(stored.sha256_hex.clone()),
                    local_cache_relpath: Some(stored.relpath.clone()),
                },
                AttachmentMeta {
                    id: dup2,
                    message_id: fixture.kickoff_msg_id,
                    thread_id: fixture.kickoff_thread_id,
                    remote_part_id: "3".to_owned(),
                    filename: "report.txt".to_owned(),
                    mime_type: "text/plain".to_owned(),
                    byte_size: stored.raw_len,
                    content_id: None,
                    is_inline: false,
                    is_calendar_invite: false,
                    sha256_hex: Some(stored.sha256_hex.clone()),
                    local_cache_relpath: Some(stored.relpath.clone()),
                },
            ],
        )
        .expect("replace dup attachments");

    let executor =
        StorePigeonToolExecutor::new(fixture.store.clone(), AiWorkspaceContext::default());
    let err = executor
        .execute_read_tool(PigeonReadToolCall::ReadAttachment {
            thread_id: fixture.kickoff_thread_id.to_string(),
            attachment_id: None,
            filename: Some("report.txt".to_owned()),
            offset_chars: None,
            max_chars: None,
        })
        .await
        .expect_err("duplicate filename must ask for attachment_id");
    assert!(err.contains(&dup1.to_string()) && err.contains(&dup2.to_string()));

    let loader = Arc::new(MockAttachmentLoader::new(vec![]));
    let service = PimAiService::with_providers(
        fixture.store.clone(),
        fixture.vault.clone() as Arc<dyn CredentialVault>,
        AiSettings::default(),
        Arc::new(PromptCapturingFactory {
            prompts: Arc::new(Mutex::new(Vec::new())),
        }),
    )
    .with_attachment_loader(loader.clone());

    assert!(matches!(
        service.run_sidebar_chat_turn(
            AiChatSession::new(),
            "read report.txt",
            AiWorkspaceContext::default(),
        ),
        Err(AiError::Disabled)
    ));
    assert_eq!(loader.calls(), 0);
}
