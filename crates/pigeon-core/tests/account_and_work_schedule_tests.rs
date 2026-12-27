use chrono::{NaiveDate, Utc, Weekday};
use pigeon_core::markdown_mime::{ComposeMode, MarkdownComposeRequest, compile_markdown_to_mime};
use pigeon_core::mime::parse_mime_message;
use pigeon_core::model::{
    Account, AccountId, AccountSettings, CalendarCapabilities, EmailAddress, ProviderCapabilities,
    ProviderKind, SyncCursor, WorkSchedule,
};

fn test_account(display_name: &str, send_as_name: Option<&str>) -> Account {
    Account {
        id: AccountId::new_v7(),
        provider: ProviderKind::ImapSmtpCalDav,
        primary_email: "user@example.com".to_string(),
        display_name: display_name.to_string(),
        accent_color_hex: 0x3b82f6,
        mail_sync_cursor: SyncCursor::None,
        mail_capabilities: ProviderCapabilities::imap_smtp_default(),
        cal_capabilities: CalendarCapabilities::caldav_default(),
        settings: AccountSettings {
            send_as_name: send_as_name.map(str::to_string),
            ..AccountSettings::default()
        },
        created_at: Utc::now(),
    }
}

fn compile_from_header(account: &Account) -> (Vec<EmailAddress>, String) {
    let compiled = compile_markdown_to_mime(&MarkdownComposeRequest {
        mode: ComposeMode::New,
        message_id: Some("<test-send-as@example.com>".to_string()),
        from: account.outbound_email_address(),
        to: vec![EmailAddress::new(Some("Alice"), "alice@example.com")],
        cc: Vec::new(),
        bcc: Vec::new(),
        reply_to: Vec::new(),
        subject: "Identity check".to_string(),
        date: Some(Utc::now()),
        in_reply_to: None,
        references: Vec::new(),
        markdown_body: "Hello".to_string(),
        html_body: None,
        signature_html: None,
        quoted_context: None,
        inline_resources: Vec::new(),
        attachments: Vec::new(),
    })
    .expect("compile mime");
    let parsed = parse_mime_message(&compiled.raw_rfc5322).expect("parse mime");
    let raw = String::from_utf8(compiled.raw_rfc5322).expect("utf8 mime");
    (parsed.from, raw)
}

#[test]
fn account_send_as_name_three_state_resolution_and_legacy_json() {
    let legacy: AccountSettings =
        serde_json::from_str(r#"{"sync_window_days":90,"undo_send_delay_secs":10}"#)
            .expect("legacy settings json deserializes");
    assert_eq!(legacy.send_as_name, None);
    assert!(legacy.mail_enabled);

    let fallback = test_account("Mingeon Kim", None);
    assert_eq!(fallback.send_as_name(), None);
    assert_eq!(fallback.outbound_sender_name(), Some("Mingeon Kim"));

    let email_as_label = test_account("USER@EXAMPLE.COM", None);
    assert_eq!(email_as_label.outbound_sender_name(), None);

    let explicit = test_account("Work", Some("  Mingeon Kim  "));
    assert_eq!(explicit.display_name, "Work");
    assert_eq!(explicit.send_as_name(), Some("Mingeon Kim"));
    assert_eq!(explicit.outbound_sender_name(), Some("Mingeon Kim"));
    let (from, raw) = compile_from_header(&explicit);
    assert_eq!(from.len(), 1);
    assert_eq!(from[0].name.as_deref(), Some("Mingeon Kim"));
    assert_eq!(from[0].email, "user@example.com");
    let from_line = raw
        .lines()
        .find(|line| line.starts_with("From:"))
        .expect("From header");
    assert!(from_line.contains("Mingeon Kim"), "{from_line}");
    assert!(!from_line.contains("Work"), "{from_line}");

    let bare = test_account("Work", Some("   "));
    assert_eq!(bare.display_name, "Work");
    assert_eq!(bare.send_as_name(), None);
    assert_eq!(bare.outbound_sender_name(), None);
    let (from, raw) = compile_from_header(&bare);
    assert_eq!(from.len(), 1);
    assert_eq!(from[0].name, None);
    assert_eq!(from[0].email, "user@example.com");
    let from_line = raw
        .lines()
        .find(|line| line.starts_with("From:"))
        .expect("From header");
    assert!(!from_line.contains("Work"), "{from_line}");
}

#[test]
fn work_schedule_defaults_invariants_and_weekday_queries() {
    let mut schedule = WorkSchedule::default();
    assert_eq!(schedule.count(), 5);
    assert_eq!(schedule.work_day_start_hour, 9);
    assert_eq!(schedule.work_day_end_hour, 18);
    assert!(schedule.is_working_datetime(Weekday::Mon, 9));
    assert!(schedule.is_working_datetime(Weekday::Fri, 17));
    assert!(!schedule.is_working_datetime(Weekday::Fri, 18));
    assert!(!schedule.is_working_datetime(Weekday::Sat, 10));

    for day in [Weekday::Tue, Weekday::Wed, Weekday::Thu, Weekday::Fri] {
        assert!(schedule.set_work_day(day, false));
    }
    assert_eq!(schedule.count(), 1);
    assert!(!schedule.set_work_day(Weekday::Mon, false));
    assert!(!schedule.toggle_work_day(Weekday::Mon));
    assert!(schedule.is_work_day(Weekday::Mon));

    assert!(!schedule.set_work_hours(18, 18));
    assert!(!schedule.set_work_hours(20, 9));
    assert!(!schedule.set_work_hours(24, 24));
    assert!(!schedule.set_work_hours(0, 0));
    assert!(!schedule.set_work_hours(8, 25));
    assert_eq!(
        (schedule.work_day_start_hour, schedule.work_day_end_hour),
        (9, 18)
    );

    assert!(schedule.set_work_hours(8, 17));
    assert!(schedule.set_work_day_start_hour(17));
    assert_eq!(
        (schedule.work_day_start_hour, schedule.work_day_end_hour),
        (17, 18)
    );
    assert!(schedule.set_work_day_end_hour(17));
    assert_eq!(
        (schedule.work_day_start_hour, schedule.work_day_end_hour),
        (16, 17)
    );

    let broken = WorkSchedule {
        work_days: [false; 7],
        work_day_start_hour: 25,
        work_day_end_hour: 0,
    }
    .normalized();
    assert_eq!(broken.count(), 1);
    assert!(broken.is_work_day(Weekday::Mon));
    assert_eq!(broken.work_day_start_hour, 23);
    assert_eq!(broken.work_day_end_hour, 24);

    let sun_to_thu = WorkSchedule {
        work_days: [true, true, true, true, false, false, true],
        work_day_start_hour: 8,
        work_day_end_hour: 16,
    };
    assert_eq!(
        sun_to_thu.ordered_weekdays(Weekday::Sun),
        vec![
            Weekday::Sun,
            Weekday::Mon,
            Weekday::Tue,
            Weekday::Wed,
            Weekday::Thu,
        ]
    );
    let week_start = NaiveDate::from_ymd_opt(2026, 12, 20).expect("Sunday");
    assert_eq!(
        sun_to_thu.work_dates_in_week(week_start),
        vec![
            NaiveDate::from_ymd_opt(2026, 12, 20).unwrap(),
            NaiveDate::from_ymd_opt(2026, 12, 21).unwrap(),
            NaiveDate::from_ymd_opt(2026, 12, 22).unwrap(),
            NaiveDate::from_ymd_opt(2026, 12, 23).unwrap(),
            NaiveDate::from_ymd_opt(2026, 12, 24).unwrap(),
        ]
    );
}
