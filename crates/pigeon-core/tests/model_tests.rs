use std::str::FromStr;

use chrono::{NaiveDate, TimeZone, Utc};
use pigeon_core::model::{
    AccountId, CalendarEvent, CalendarId, CalendarOutboxOp, CollectionId, CollectionKind,
    DirtyEvent, EmailAddress, EventId, EventStatus, InboxFilterMode, ItipMethod, MessageId,
    MutationId, OutboxOp, OutboxStatus, OutboxTargetKind, ProviderKind, RecurrenceScope,
    RsvpStatus, SenderPreference, SyncCursor, SyncState, SystemRole, ThreadId, ThreadSummary,
    normalize_filename_nfc, normalize_message_id, normalize_subject,
};
use unicode_normalization::UnicodeNormalization;

#[test]
fn uuidv7_ids_parse_display_and_serialize_transparently() {
    let account_id = AccountId::new_v7();
    let encoded = serde_json::to_string(&account_id).expect("serialize id");
    assert_eq!(encoded, format!("\"{account_id}\""));

    let parsed = AccountId::from_str(&account_id.to_string()).expect("parse id");
    assert_eq!(parsed, account_id);

    assert_eq!(account_id.as_uuid().get_version_num(), 7);
    assert!(AccountId::from_str("not-a-uuid").is_err());
}

#[test]
fn inbox_filter_mode_cycles_active_done_inline_all() {
    assert_eq!(
        InboxFilterMode::ActiveOnly.cycle(),
        InboxFilterMode::DoneOnly
    );
    assert_eq!(
        InboxFilterMode::DoneOnly.cycle(),
        InboxFilterMode::ActiveAndDoneInline
    );
    assert_eq!(
        InboxFilterMode::ActiveAndDoneInline.cycle(),
        InboxFilterMode::All
    );
    assert_eq!(InboxFilterMode::All.cycle(), InboxFilterMode::ActiveOnly);
}

#[test]
fn sync_progress_fraction_uses_messages_then_folders_and_clamps() {
    use pigeon_core::model::SyncProgress;

    let msg_progress = SyncProgress {
        folder: Some("Inbox".to_string()),
        synced_messages: 50,
        total_messages: Some(200),
        folders_done: 1,
        folders_total: 4,
    };
    assert_eq!(msg_progress.fraction(), Some(0.25));

    let clamped = SyncProgress {
        folder: Some("Inbox".to_string()),
        synced_messages: 250,
        total_messages: Some(200),
        folders_done: 1,
        folders_total: 4,
    };
    assert_eq!(clamped.fraction(), Some(1.0));

    let folder_only = SyncProgress {
        folder: Some("Sent".to_string()),
        synced_messages: 0,
        total_messages: None,
        folders_done: 2,
        folders_total: 4,
    };
    assert_eq!(folder_only.fraction(), Some(0.5));

    let empty = SyncProgress::default();
    assert_eq!(empty.fraction(), None);

    let state = SyncState::syncing(Some(msg_progress.clone()));
    assert!(state.is_syncing());
    assert_eq!(state.progress(), Some(&msg_progress));
}

#[test]
fn thread_summary_active_state_excludes_snoozed_threads() {
    let now = Utc.with_ymd_and_hms(2026, 12, 21, 9, 0, 0).unwrap();
    let mut thread = ThreadSummary {
        id: ThreadId::new_v7(),
        account_id: AccountId::new_v7(),
        remote_thread_id: Some("gmail-th-1".to_string()),
        subject: "Q4 Renewal".to_string(),
        normalized_subject: "q4 renewal".to_string(),
        snippet: "Updated clause 4.2".to_string(),
        participants_preview: vec![EmailAddress::new(Some("Alice"), "alice@acme.io")],
        message_count: 2,
        unread_count: 1,
        in_inbox: true,
        is_done_archived: false,
        in_trash_only: false,
        is_pinned: false,
        is_starred: false,
        is_muted: false,
        has_attachments: false,
        has_calendar_invite: false,
        invite_rsvp_status: None,
        snoozed_until: None,
        last_message_at: now,
        collection_badges: vec![CollectionId::new_v7()],
    };

    assert!(thread.is_active());

    thread.snoozed_until = Some(now + chrono::Duration::hours(4));
    assert!(!thread.is_active());

    thread.snoozed_until = None;
    thread.in_inbox = false;
    thread.is_done_archived = true;
    assert!(!thread.is_active());
}

#[test]
fn sql_and_ical_enum_string_round_trips() {
    assert_eq!(
        ProviderKind::from_str("imap_smtp_caldav").unwrap(),
        ProviderKind::ImapSmtpCalDav
    );
    assert_eq!(ProviderKind::ImapSmtpCalDav.as_str(), "imap_smtp_caldav");
    assert_eq!(
        ProviderKind::from_str("google_api").unwrap(),
        ProviderKind::GoogleApi
    );
    assert_eq!(ProviderKind::GoogleApi.as_str(), "google_api");

    assert_eq!(
        CollectionKind::from_str("imap_folder").unwrap(),
        CollectionKind::ImapFolder
    );
    assert_eq!(
        CollectionKind::from_str("gmail_label").unwrap(),
        CollectionKind::GmailLabel
    );
    assert_eq!(CollectionKind::GmailLabel.as_str(), "gmail_label");

    let gmail_cursor = pigeon_core::model::SyncCursor::Gmail {
        history_id: Some("42001".to_string()),
        backfill_page_token: Some("next-page".to_string()),
    };
    let encoded_cursor = serde_json::to_string(&gmail_cursor).expect("serialize gmail cursor");
    let decoded_cursor: pigeon_core::model::SyncCursor =
        serde_json::from_str(&encoded_cursor).expect("deserialize gmail cursor");
    assert_eq!(decoded_cursor, gmail_cursor);

    let mail_caps = pigeon_core::model::ProviderCapabilities::google_api_default();
    assert_eq!(mail_caps.provider_kind, ProviderKind::GoogleApi);
    assert!(mail_caps.supports_multi_membership);
    assert!(mail_caps.supports_server_thread_id);
    assert!(mail_caps.supports_native_query_syntax);

    let cal_caps = pigeon_core::model::CalendarCapabilities::google_api_default();
    assert!(cal_caps.supports_sync_token);
    assert!(cal_caps.supports_caldav_auto_schedule);
    assert_eq!(
        SystemRole::from_str("all_mail").unwrap(),
        SystemRole::AllMail
    );
    assert_eq!(
        OutboxTargetKind::from_str("calendar_event").unwrap(),
        OutboxTargetKind::CalendarEvent
    );
    assert_eq!(
        OutboxStatus::from_str("pending_hold").unwrap(),
        OutboxStatus::PendingHold
    );
    assert_eq!(
        EventStatus::from_str("cancelled").unwrap(),
        EventStatus::Cancelled
    );
    assert_eq!(ItipMethod::from_str("REPLY").unwrap(), ItipMethod::Reply);

    assert_eq!(
        RsvpStatus::from_str("NEEDS-ACTION").unwrap(),
        RsvpStatus::NeedsAction
    );
    assert_eq!(
        RsvpStatus::from_str("needs_action").unwrap(),
        RsvpStatus::NeedsAction
    );
    assert_eq!(RsvpStatus::Accepted.as_ical_partstat(), "ACCEPTED");
    assert_eq!(RsvpStatus::NeedsAction.as_str(), "needs_action");
}

#[test]
fn nfc_filename_normalization_converts_macos_nfd_and_sanitizes_separators() {
    let nfd: String = "회의록_2026.pdf".nfd().collect();
    assert_ne!(nfd, "회의록_2026.pdf");

    assert_eq!(normalize_filename_nfc(&nfd), "회의록_2026.pdf");
    assert_eq!(
        normalize_filename_nfc("../etc/비밀/보고서.pdf"),
        "보고서.pdf"
    );
    assert_eq!(normalize_filename_nfc("   "), "attachment");
}

#[test]
fn nfc_filename_normalization_strips_bidi_spoofing_characters() {
    assert_eq!(
        normalize_filename_nfc("invoice\u{202E}fdp.exe"),
        "invoicefdp.exe"
    );
    assert_eq!(
        normalize_filename_nfc(
            "\u{202A}\u{202B}\u{202C}\u{202D}\u{2066}\u{2067}\u{2068}\u{2069}\u{200E}\u{200F}\u{061C}report.pdf"
        ),
        "report.pdf"
    );
    assert_eq!(normalize_filename_nfc("\u{202E}\u{2066}"), "attachment");
    for raw in ["e\u{200E}\u{301}.txt", "e\x00\u{301}.txt"] {
        let normalized = normalize_filename_nfc(raw);
        assert_eq!(normalized, "é.txt");
        assert_eq!(normalize_filename_nfc(&normalized), normalized);
    }
}

#[test]
fn nfc_filename_normalization_neutralizes_windows_hostile_and_reserved_names() {
    let cases = [
        ("C:evil.pdf", "C_evil.pdf"),
        ("C:version.dll", "C_version.dll"),
        (r"\\server\share\x.dll", "x.dll"),
        ("file.txt:ads", "file.txt_ads"),
        ("What now?.pdf", "What now_.pdf"),
        ("a|b.pdf", "a_b.pdf"),
        ("say \"hi\".pdf", "say _hi_.pdf"),
        ("star*.csv", "star_.csv"),
        ("a<b>c.txt", "a_b_c.txt"),
        ("bad\x00\x1F\x7Fname.bin", "badname.bin"),
        ("invite.ics\n", "invite.ics"),
        ("CON.txt", "_CON.txt"),
        ("nul.pdf", "_nul.pdf"),
        ("nul.tar.gz", "_nul.tar.gz"),
        ("com1", "_com1"),
        ("COM\u{00B2}.log", "_COM\u{00B2}.log"),
        ("lpt\u{00B3}", "_lpt\u{00B3}"),
        ("CON .txt", "_CON .txt"),
        ("trailing. .", "trailing"),
        ("foo.", "foo"),
        ("foo. ", "foo"),
        (".", "attachment"),
        ("..", "attachment"),
        ("...", "attachment"),
    ];

    for (raw, expected) in cases {
        let normalized = normalize_filename_nfc(raw);
        assert_eq!(normalized, expected, "raw filename: {raw:?}");
        assert_eq!(
            normalize_filename_nfc(&normalized),
            normalized,
            "normalization must be idempotent for {raw:?}"
        );
    }
}

#[test]
fn subject_and_message_id_normalization() {
    assert_eq!(
        normalize_subject("Re: Fwd: [gpui-mail]   Q4 Renewal  "),
        "[gpui-mail] q4 renewal"
    );
    assert_eq!(normalize_subject("답장: Re: 일정 공유"), "일정 공유");
    assert_eq!(
        normalize_message_id("  <ABC-123@Example.COM>  "),
        Some("<abc-123@example.com>".to_string())
    );
    assert_eq!(
        normalize_message_id("raw-id@example.com"),
        Some("<raw-id@example.com>".to_string())
    );
    assert_eq!(normalize_message_id("   "), None);
    assert_eq!(
        normalize_message_id(r#"<your message of "Mon, 1 Jan 2026">"#),
        None
    );
    assert_eq!(normalize_message_id("<unclosed"), None);
    assert_eq!(normalize_message_id(r#"quoted"id@example.com"#), None);
}

#[test]
fn calendar_event_outbox_and_dirty_event_serialize_round_trip() {
    let ts = Utc.with_ymd_and_hms(2026, 12, 24, 14, 0, 0).unwrap();
    let event = CalendarEvent {
        id: EventId::new_v7(),
        calendar_id: CalendarId::new_v7(),
        account_id: AccountId::new_v7(),
        remote_id_or_href: "evt-1".to_string(),
        remote_etag: Some("\"etag-1\"".to_string()),
        ical_uid: "uid-1@acme.io".to_string(),
        recurrence_id_utc: None,
        sequence: 2,
        summary: "Offsite".to_string(),
        description: "Annual planning".to_string(),
        location: Some("Seoul".to_string()),
        conference_url: Some("https://meet.google.com/abc-defg-hij".to_string()),
        start_utc: ts,
        end_utc: ts + chrono::Duration::days(1),
        timezone_iana: "Asia/Seoul".to_string(),
        is_all_day: true,
        all_day_start_date: Some(NaiveDate::from_ymd_opt(2026, 12, 24).unwrap()),
        all_day_end_date: Some(NaiveDate::from_ymd_opt(2026, 12, 25).unwrap()),
        rrule: Some("FREQ=YEARLY;COUNT=3".to_string()),
        rdates_utc: vec![ts + chrono::Duration::days(30)],
        exdates_utc: vec![],
        status: EventStatus::Confirmed,
        organizer: Some(EmailAddress::new(Some("Alice"), "alice@acme.io")),
        organizer_dtstamp_utc: Some(ts),
        self_rsvp: Some(RsvpStatus::Accepted),
        raw_ics_relpath: None,
    };

    let json = serde_json::to_string(&event).unwrap();
    assert!(json.contains("\"2026-12-24\""));
    let decoded: CalendarEvent = serde_json::from_str(&json).unwrap();
    assert_eq!(decoded.all_day_start_date, event.all_day_start_date);
    assert_eq!(decoded.rdates_utc.len(), 1);

    let op = OutboxOp::SetThreadsDone {
        thread_ids: vec![ThreadId::new_v7()],
        is_done: true,
    };
    let op_back: OutboxOp = serde_json::from_str(&serde_json::to_string(&op).unwrap()).unwrap();
    assert_eq!(op_back, op);

    let cal_op = CalendarOutboxOp::RespondToInvite {
        account_id: event.account_id,
        calendar_id: event.calendar_id,
        ical_uid: event.ical_uid.clone(),
        sequence: 2,
        scope: RecurrenceScope::EntireSeries,
        response: RsvpStatus::Accepted,
        comment: Some("See you there".to_string()),
        source_message_id: Some(MessageId::new_v7()),
    };
    let cal_back: CalendarOutboxOp =
        serde_json::from_str(&serde_json::to_string(&cal_op).unwrap()).unwrap();
    assert_eq!(cal_back, cal_op);

    let dirty = DirtyEvent::SyncStatusChanged {
        account_id: event.account_id,
        state: SyncState::Idle,
    };
    let dirty_back: DirtyEvent =
        serde_json::from_str(&serde_json::to_string(&dirty).unwrap()).unwrap();
    assert_eq!(dirty_back, dirty);

    let pref = SenderPreference {
        sender_email_or_domain: "news@substack.com".to_string(),
        prefer_original_html: true,
        allow_remote_images: false,
        updated_at: ts,
    };
    assert!(pref.prefer_original_html);

    assert_eq!(SyncCursor::None, SyncCursor::default());
    let _ = MutationId::new_v7();
}
