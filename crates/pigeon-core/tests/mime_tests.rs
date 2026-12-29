use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use chrono::{TimeZone, Utc};
use pigeon_core::mime::{
    OutgoingAttachment, OutgoingInlineResource, OutgoingMessageDraft, build_rfc5322_message,
    generate_rfc_message_id, parse_mime_message,
};
use pigeon_core::model::{EmailAddress, ItipMethod};
use unicode_normalization::UnicodeNormalization;

#[test]
fn parses_multipart_message_with_cid_map_nfc_attachment_and_ics_invite() {
    let nfd_filename: String = "회의록.pdf".nfd().collect();
    let raw = format!(
        concat!(
            "From: Alice Chen <alice@acme.io>\r\n",
            "To: Mingeon <me@example.com>\r\n",
            "Subject: Q4 Sign-off\r\n",
            "Date: Mon, 21 Dec 2026 09:30:00 +0000\r\n",
            "Message-ID: <msg-001@acme.io>\r\n",
            "In-Reply-To: <msg-000@acme.io>\r\n",
            "References: <root@acme.io> <msg-000@acme.io>\r\n",
            "MIME-Version: 1.0\r\n",
            "Content-Type: multipart/mixed; boundary=\"outer\"\r\n",
            "\r\n",
            "--outer\r\n",
            "Content-Type: multipart/related; boundary=\"rel\"\r\n",
            "\r\n",
            "--rel\r\n",
            "Content-Type: multipart/alternative; boundary=\"alt\"\r\n",
            "\r\n",
            "--alt\r\n",
            "Content-Type: text/plain; charset=utf-8\r\n",
            "\r\n",
            "Please review the Q4 sign-off.\r\n",
            "--alt\r\n",
            "Content-Type: text/html; charset=utf-8\r\n",
            "\r\n",
            "<p>Please review the Q4 sign-off.</p><img src=\"cid:logo@acme.io\">\r\n",
            "--alt\r\n",
            "Content-Type: text/calendar; method=REQUEST; charset=utf-8\r\n",
            "\r\n",
            "BEGIN:VCALENDAR\r\nMETHOD:REQUEST\r\nBEGIN:VEVENT\r\nUID:evt-1@acme.io\r\nSUMMARY:Q4 Sign-off\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n",
            "--alt--\r\n",
            "--rel\r\n",
            "Content-Type: image/png; name=\"logo.png\"\r\n",
            "Content-Disposition: inline; filename=\"logo.png\"\r\n",
            "Content-ID: <logo@acme.io>\r\n",
            "Content-Transfer-Encoding: base64\r\n",
            "\r\n",
            "iVBORw0KGgo=\r\n",
            "--rel--\r\n",
            "--outer\r\n",
            "Content-Type: application/pdf; name=\"{nfd}\"\r\n",
            "Content-Disposition: attachment; filename=\"{nfd}\"\r\n",
            "Content-Transfer-Encoding: base64\r\n",
            "\r\n",
            "JVBERi0xLjQK\r\n",
            "--outer--\r\n"
        ),
        nfd = nfd_filename
    );

    let parsed = parse_mime_message(raw.as_bytes()).expect("parse MIME");
    assert_eq!(parsed.subject, "Q4 Sign-off");
    assert_eq!(parsed.rfc_message_id.as_deref(), Some("<msg-001@acme.io>"));
    assert_eq!(parsed.in_reply_to.as_deref(), Some("<msg-000@acme.io>"));
    assert_eq!(
        parsed.references,
        vec![
            "<root@acme.io>".to_string(),
            "<msg-000@acme.io>".to_string()
        ]
    );
    assert_eq!(parsed.from.len(), 1);
    assert_eq!(parsed.from[0].email, "alice@acme.io");
    assert_eq!(parsed.from[0].name.as_deref(), Some("Alice Chen"));
    assert_eq!(
        parsed.sent_at,
        Some(Utc.with_ymd_and_hms(2026, 12, 21, 9, 30, 0).unwrap())
    );
    assert!(
        parsed
            .text_plain
            .as_deref()
            .unwrap()
            .contains("Please review")
    );
    assert!(
        parsed
            .text_html
            .as_deref()
            .unwrap()
            .contains("cid:logo@acme.io")
    );

    let inline = parsed.cid_map.get("logo@acme.io").expect("cid resource");
    assert_eq!(inline.mime_type, "image/png");
    assert!(!inline.bytes.is_empty());

    assert_eq!(parsed.calendar_parts.len(), 1);
    assert_eq!(parsed.calendar_parts[0].method, Some(ItipMethod::Request));
    assert!(
        parsed.calendar_parts[0]
            .raw_ics
            .contains("UID:evt-1@acme.io")
    );

    let pdf = parsed
        .attachments
        .iter()
        .find(|a| a.mime_type == "application/pdf")
        .expect("pdf attachment");
    assert_eq!(pdf.filename, "회의록.pdf");
    assert_eq!(pdf.bytes, b"%PDF-1.4\n");
    assert_eq!(pdf.sha256_hex.len(), 64);
    assert_eq!(parsed.header_fingerprint.len(), 64);
}

#[test]
fn builds_and_round_trips_rfc5322_message_with_inline_attachment_and_imip() {
    let msg_id = generate_rfc_message_id("acme.io");
    assert!(msg_id.starts_with('<'));
    assert!(msg_id.ends_with("@pigeon.acme.io>"));

    let nfd_name: String = "계약서.txt".nfd().collect();
    let draft = OutgoingMessageDraft {
        message_id: Some(msg_id.clone()),
        in_reply_to: Some("<parent@acme.io>".to_string()),
        references: vec!["<root@acme.io>".to_string(), "<parent@acme.io>".to_string()],
        from: EmailAddress::new(Some("Mingeon"), "me@acme.io"),
        to: vec![EmailAddress::new(Some("Alice"), "alice@acme.io")],
        cc: vec![EmailAddress::new(None::<String>, "team@acme.io")],
        bcc: vec![],
        reply_to: vec![],
        subject: "Accepted: Q4 Sign-off".to_string(),
        date: Some(Utc.with_ymd_and_hms(2026, 12, 21, 10, 0, 0).unwrap()),
        text_plain: "Accepted—see you there.".to_string(),
        text_html: Some("<p>Accepted—see you there.</p><img src=\"cid:sig@acme.io\">".to_string()),
        inline_resources: vec![OutgoingInlineResource {
            content_id: "sig@acme.io".to_string(),
            mime_type: "image/png".to_string(),
            bytes: vec![137, 80, 78, 71],
        }],
        attachments: vec![OutgoingAttachment {
            filename: nfd_name,
            mime_type: "text/plain".to_string(),
            bytes: b"hello world".to_vec(),
        }],
        calendar_part: Some((
            ItipMethod::Reply,
            "BEGIN:VCALENDAR\r\nMETHOD:REPLY\r\nEND:VCALENDAR\r\n".to_string(),
        )),
    };

    let raw = build_rfc5322_message(&draft).expect("build rfc5322");
    let parsed = parse_mime_message(&raw).expect("parse built rfc5322");

    assert_eq!(parsed.rfc_message_id.as_deref(), Some(msg_id.as_str()));
    assert_eq!(parsed.in_reply_to.as_deref(), Some("<parent@acme.io>"));
    assert_eq!(parsed.subject, "Accepted: Q4 Sign-off");
    assert_eq!(parsed.to.len(), 1);
    assert_eq!(parsed.cc.len(), 1);
    assert!(parsed.cid_map.contains_key("sig@acme.io"));
    assert_eq!(parsed.calendar_parts.len(), 1);
    assert_eq!(parsed.calendar_parts[0].method, Some(ItipMethod::Reply));

    let att = parsed
        .attachments
        .iter()
        .find(|a| a.filename == "계약서.txt")
        .expect("NFC normalized attachment");
    assert_eq!(att.bytes, b"hello world");
}

#[test]
fn a_forwarded_email_is_one_savable_attachment_apart_from_the_covering_note() {
    let forwarded = concat!(
        "From: Minji <minji@acme.dev>\r\n",
        "To: Me <me@acme.dev>\r\n",
        "Subject: Q3/Q4 budget\r\n",
        "Message-ID: <budget@acme.dev>\r\n",
        "MIME-Version: 1.0\r\n",
        "Content-Type: multipart/mixed; boundary=\"inner\"\r\n",
        "\r\n",
        "--inner\r\n",
        "Content-Type: text/plain\r\n",
        "\r\n",
        "The numbers are inside.\r\n",
        "--inner\r\n",
        "Content-Type: application/pdf; name=\"budget.pdf\"\r\n",
        "Content-Disposition: attachment; filename=\"budget.pdf\"\r\n",
        "Content-Transfer-Encoding: base64\r\n",
        "\r\n",
        "JVBERi0=\r\n",
        "--inner--\r\n",
    );
    let raw = format!(
        concat!(
            "From: Jun <jun@acme.dev>\r\n",
            "To: Me <me@acme.dev>\r\n",
            "Subject: Fwd\r\n",
            "Message-ID: <fwd@acme.dev>\r\n",
            "MIME-Version: 1.0\r\n",
            "Content-Type: multipart/mixed; boundary=\"outer\"\r\n",
            "\r\n",
            "--outer\r\n",
            "Content-Type: text/plain\r\n",
            "\r\n",
            "Please check this one.\r\n",
            "--outer\r\n",
            "Content-Type: message/rfc822\r\n",
            "\r\n",
            "{forwarded}\r\n",
            "--outer--\r\n",
        ),
        forwarded = forwarded,
    );

    let parsed = parse_mime_message(raw.as_bytes()).expect("parse");

    assert_eq!(parsed.rfc_message_id.as_deref(), Some("<fwd@acme.dev>"));
    let text = parsed.text_plain.as_deref().expect("covering note");
    assert_eq!(text.trim(), "Please check this one.");
    assert_eq!(parsed.attachments.len(), 1);
    let attached = &parsed.attachments[0];
    assert_eq!(attached.filename, "Q3-Q4 budget.eml");
    assert_eq!(attached.mime_type, "message/rfc822");
    let reopened = parse_mime_message(&attached.bytes).expect("the saved file opens");
    assert_eq!(
        reopened.rfc_message_id.as_deref(),
        Some("<budget@acme.dev>")
    );
    assert_eq!(reopened.attachments[0].filename, "budget.pdf");
}

fn contains_nfd_hangul_jamo(text: &str) -> bool {
    text.chars().any(|c| ('\u{1100}'..='\u{11FF}').contains(&c))
}

#[test]
fn build_rfc5322_message_normalizes_all_outgoing_nfd_hangul_fields_to_nfc() {
    let nfd = |s: &str| -> String { s.nfd().collect() };
    let subject_nfc = "2026년 사업계획서 공유";
    let from_name_nfc = "김민건";
    let to_name_nfc = "이수진";
    let cc_name_nfc = "박영희";
    let bcc_name_nfc = "최지훈";
    let reply_to_name_nfc = "회신담당자";
    let plain_nfc = "첨부한 2026년 사업계획서 확인 부탁드립니다.";
    let html_nfc = "<p>첨부한 <strong>2026년 사업계획서</strong> 확인 부탁드립니다.</p>";
    let filename_nfc = "2026년_사업계획서.pdf";
    let ics_nfc = "BEGIN:VCALENDAR\r\nMETHOD:REQUEST\r\nBEGIN:VEVENT\r\nUID:nfc-1@acme.io\r\nSUMMARY:2026년 사업계획서 검토\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n";

    let draft = OutgoingMessageDraft {
        message_id: Some("<nfc-out@acme.io>".to_string()),
        in_reply_to: None,
        references: Vec::new(),
        from: EmailAddress::new(Some(nfd(from_name_nfc)), "from@acme.io"),
        to: vec![EmailAddress::new(Some(nfd(to_name_nfc)), "to@acme.io")],
        cc: vec![EmailAddress::new(Some(nfd(cc_name_nfc)), "cc@acme.io")],
        bcc: vec![EmailAddress::new(Some(nfd(bcc_name_nfc)), "bcc@acme.io")],
        reply_to: vec![EmailAddress::new(
            Some(nfd(reply_to_name_nfc)),
            "reply@acme.io",
        )],
        subject: nfd(subject_nfc),
        date: Some(Utc.with_ymd_and_hms(2026, 12, 28, 9, 0, 0).unwrap()),
        text_plain: nfd(plain_nfc),
        text_html: Some(nfd(html_nfc)),
        inline_resources: Vec::new(),
        attachments: vec![OutgoingAttachment {
            filename: nfd(filename_nfc),
            mime_type: "application/pdf".to_string(),
            bytes: b"%PDF-1.7".to_vec(),
        }],
        calendar_part: Some((ItipMethod::Request, nfd(ics_nfc))),
    };

    let raw = build_rfc5322_message(&draft).expect("build rfc5322");
    let parsed = parse_mime_message(&raw).expect("parse built rfc5322");

    assert_eq!(parsed.subject, subject_nfc);
    assert!(!contains_nfd_hangul_jamo(&parsed.subject));
    assert_eq!(parsed.from[0].name.as_deref(), Some(from_name_nfc));
    assert_eq!(parsed.to[0].name.as_deref(), Some(to_name_nfc));
    assert_eq!(parsed.cc[0].name.as_deref(), Some(cc_name_nfc));
    assert_eq!(parsed.bcc[0].name.as_deref(), Some(bcc_name_nfc));
    assert_eq!(parsed.reply_to[0].name.as_deref(), Some(reply_to_name_nfc));

    for name in [
        parsed.from[0].name.as_deref().unwrap(),
        parsed.to[0].name.as_deref().unwrap(),
        parsed.cc[0].name.as_deref().unwrap(),
        parsed.bcc[0].name.as_deref().unwrap(),
        parsed.reply_to[0].name.as_deref().unwrap(),
    ] {
        assert!(!contains_nfd_hangul_jamo(name));
    }

    let plain = parsed.text_plain.as_deref().expect("plain part");
    assert!(plain.contains(plain_nfc), "{plain}");
    assert!(!contains_nfd_hangul_jamo(plain));

    let html = parsed.text_html.as_deref().expect("html part");
    assert!(html.contains("2026년 사업계획서"), "{html}");
    assert!(!contains_nfd_hangul_jamo(html));

    let att = parsed
        .attachments
        .iter()
        .find(|a| a.mime_type == "application/pdf")
        .expect("pdf attachment");
    assert_eq!(att.filename, filename_nfc);
    assert!(!contains_nfd_hangul_jamo(&att.filename));

    assert_eq!(parsed.calendar_parts.len(), 1);
    let ics = &parsed.calendar_parts[0].raw_ics;
    assert!(ics.contains("SUMMARY:2026년 사업계획서 검토"), "{ics}");
    assert!(!contains_nfd_hangul_jamo(ics));
}

#[test]
fn gmail_web_attachment_with_content_id_is_not_inline() {
    let encoded_name = BASE64_STANDARD.encode("팁스 과제 구입품 라벨_A4 6칸.xltx".as_bytes());
    let raw = format!(
        concat!(
            "From: Group Sender <sender@example.com>\r\n",
            "To: Archive <archive@example.com>\r\n",
            "Subject: [Archive/Files] =?UTF-8?B?{name}?=\r\n",
            "Date: Tue, 29 Dec 2026 09:00:00 +0000\r\n",
            "Message-ID: <gmail-cid-xltx@example.com>\r\n",
            "MIME-Version: 1.0\r\n",
            "Content-Type: multipart/mixed; boundary=\"mix\"\r\n",
            "\r\n",
            "--mix\r\n",
            "Content-Type: text/html; charset=UTF-8\r\n",
            "\r\n",
            "<div dir=\"ltr\">라벨 템플릿 공유드립니다.</div>\r\n",
            "--mix\r\n",
            "Content-Type: application/vnd.openxmlformats-officedocument.spreadsheetml.template; name=\"=?UTF-8?B?{name}?=\"\r\n",
            "Content-Disposition: attachment; filename=\"=?UTF-8?B?{name}?=\"\r\n",
            "Content-Transfer-Encoding: base64\r\n",
            "Content-ID: <f_my6zbqbu0>\r\n",
            "X-Attachment-Id: f_my6zbqbu0\r\n",
            "\r\n",
            "UEsDBBQAAAAIA==\r\n",
            "--mix--\r\n",
        ),
        name = encoded_name,
    );

    let parsed = parse_mime_message(raw.as_bytes()).expect("parse gmail mime");
    assert_eq!(parsed.attachments.len(), 1);
    let att = &parsed.attachments[0];
    assert_eq!(att.filename, "팁스 과제 구입품 라벨_A4 6칸.xltx");
    assert_eq!(att.content_id.as_deref(), Some("f_my6zbqbu0"));
    assert!(!att.is_inline);
}

#[test]
fn apple_mail_inline_pdf_is_visible_file_attachment() {
    let raw = concat!(
        "From: Apple Mail User <apple@example.com>\r\n",
        "To: Me <me@example.com>\r\n",
        "Subject: Signed contract\r\n",
        "Date: Tue, 29 Dec 2026 09:05:00 +0000\r\n",
        "Message-ID: <apple-inline-pdf@example.com>\r\n",
        "MIME-Version: 1.0\r\n",
        "Content-Type: multipart/mixed; boundary=\"mix\"\r\n",
        "\r\n",
        "--mix\r\n",
        "Content-Type: text/html; charset=UTF-8\r\n",
        "\r\n",
        "<p>Please find the contract attached.</p>\r\n",
        "--mix\r\n",
        "Content-Type: application/pdf; name=\"contract.pdf\"\r\n",
        "Content-Disposition: inline; filename=\"contract.pdf\"\r\n",
        "Content-ID: <inline-pdf-cid>\r\n",
        "Content-Transfer-Encoding: base64\r\n",
        "\r\n",
        "JVBERi0xLjQK\r\n",
        "--mix--\r\n",
    );

    let parsed = parse_mime_message(raw.as_bytes()).expect("parse apple mail pdf");
    assert_eq!(parsed.attachments.len(), 1);
    assert_eq!(parsed.attachments[0].filename, "contract.pdf");
    assert!(!parsed.attachments[0].is_inline);
}

#[test]
fn referenced_cid_logo_stays_inline_while_unreferenced_cid_photo_is_regular_attachment() {
    let raw = concat!(
        "From: Alice <alice@example.com>\r\n",
        "To: Me <me@example.com>\r\n",
        "Subject: Logo and photo\r\n",
        "Date: Tue, 29 Dec 2026 09:10:00 +0000\r\n",
        "Message-ID: <logo-and-photo@example.com>\r\n",
        "MIME-Version: 1.0\r\n",
        "Content-Type: multipart/mixed; boundary=\"mix\"\r\n",
        "\r\n",
        "--mix\r\n",
        "Content-Type: text/html; charset=UTF-8\r\n",
        "\r\n",
        "<p>Hi!</p><img src=\"cid:logo123%40acme.io\" alt=\"Logo\">\r\n",
        "--mix\r\n",
        "Content-Type: image/png; name=\"logo.png\"\r\n",
        "Content-Disposition: inline; filename=\"logo.png\"\r\n",
        "Content-ID: <LOGO123@acme.io>\r\n",
        "Content-Transfer-Encoding: base64\r\n",
        "\r\n",
        "iVBORw0KGgo=\r\n",
        "--mix\r\n",
        "Content-Type: image/jpeg; name=\"photo.jpg\"\r\n",
        "Content-Disposition: attachment; filename=\"photo.jpg\"\r\n",
        "Content-ID: <f_photo1>\r\n",
        "Content-Transfer-Encoding: base64\r\n",
        "\r\n",
        "/9j/4AAQSkZJRg==\r\n",
        "--mix\r\n",
        "Content-Type: image/png\r\n",
        "Content-Disposition: inline\r\n",
        "Content-ID: <unreferenced-paste>\r\n",
        "Content-Transfer-Encoding: base64\r\n",
        "\r\n",
        "iVBORw0KGgo=\r\n",
        "--mix--\r\n",
    );

    let parsed = parse_mime_message(raw.as_bytes()).expect("parse logo and photo");
    let logo = parsed
        .attachments
        .iter()
        .find(|a| a.filename == "logo.png")
        .expect("logo attachment");
    assert!(logo.is_inline);

    let photo = parsed
        .attachments
        .iter()
        .find(|a| a.filename == "photo.jpg")
        .expect("photo attachment");
    assert!(!photo.is_inline);

    let pasted = parsed
        .attachments
        .iter()
        .find(|a| a.content_id.as_deref() == Some("unreferenced-paste"))
        .expect("unreferenced nameless image promoted to visible attachment");
    assert!(!pasted.is_inline);
    assert!(pasted.filename.ends_with(".png"), "{}", pasted.filename);
}

#[test]
fn pathological_encoded_word_subject_decodes_in_linear_time_and_bounded_size() {
    let raw_subject = "=?utf-8?q?".repeat(26_000);
    let raw = format!(
        "From: sender@example.com\r\nTo: recv@example.com\r\nSubject: {raw_subject}\r\n\r\nBody\r\n"
    );
    let start = std::time::Instant::now();
    let parsed = parse_mime_message(raw.as_bytes()).expect("parse pathological subject");
    assert!(
        start.elapsed() < std::time::Duration::from_millis(500),
        "pathological subject took {:?}",
        start.elapsed()
    );
    assert!(parsed.subject.len() <= 16 * 1024);
}

#[test]
fn rfc5322_comments_in_address_headers_never_override_mailbox_address() {
    let spoofed_encoded = concat!(
        "From: attacker@evil.com (=?utf-8?q?x?= <boss@corp.com>)\r\n",
        "To: victim@example.com\r\n",
        "Subject: Spoofed From\r\n",
        "\r\n",
        "Body\r\n"
    );
    let parsed = parse_mime_message(spoofed_encoded.as_bytes()).expect("parse spoofed from");
    assert_eq!(parsed.from.len(), 1);
    assert_eq!(parsed.from[0].email, "attacker@evil.com");
    assert!(
        !parsed.from[0]
            .name
            .as_deref()
            .unwrap_or_default()
            .contains("boss@corp.com"),
        "comment display name must strip angle-bracketed addresses: {:?}",
        parsed.from[0].name
    );

    let spoofed_ascii = concat!(
        "From: attacker@evil.com (<boss@corp.com>)\r\n",
        "To: victim@example.com\r\n",
        "Subject: ASCII comment spoof\r\n",
        "\r\n",
        "Body\r\n"
    );
    let parsed_ascii = parse_mime_message(spoofed_ascii.as_bytes()).expect("parse ascii spoof");
    assert_eq!(parsed_ascii.from.len(), 1);
    assert_eq!(parsed_ascii.from[0].email, "attacker@evil.com");

    let nested_comment = concat!(
        "From: attacker@evil.com (outer (=?utf-8?q?inner?= <boss@corp.com>))\r\n",
        "To: victim@example.com\r\n",
        "Subject: Nested comment spoof\r\n",
        "\r\n",
        "Body\r\n"
    );
    let parsed_nested = parse_mime_message(nested_comment.as_bytes()).expect("parse nested");
    assert_eq!(parsed_nested.from.len(), 1);
    assert_eq!(parsed_nested.from[0].email, "attacker@evil.com");

    // Normal quoted display name with parentheses and normal RFC 2047 display name still work.
    let legit = concat!(
        "From: \"Boss (Corp)\" <boss@corp.com>\r\n",
        "Reply-To: =?utf-8?B?QWxpY2UgU21pdGg=?= <alice@corp.com>\r\n",
        "To: user@example.com (Alice Smith)\r\n",
        "Subject: Legit\r\n",
        "\r\n",
        "Body\r\n"
    );
    let parsed_legit = parse_mime_message(legit.as_bytes()).expect("parse legit");
    assert_eq!(parsed_legit.from.len(), 1);
    assert_eq!(parsed_legit.from[0].email, "boss@corp.com");
    assert_eq!(parsed_legit.from[0].name.as_deref(), Some("Boss (Corp)"));
    assert_eq!(parsed_legit.reply_to.len(), 1);
    assert_eq!(parsed_legit.reply_to[0].email, "alice@corp.com");
    assert_eq!(
        parsed_legit.reply_to[0].name.as_deref(),
        Some("Alice Smith")
    );
    assert_eq!(parsed_legit.to.len(), 1);
    assert_eq!(parsed_legit.to[0].email, "user@example.com");
    assert_eq!(parsed_legit.to[0].name.as_deref(), Some("Alice Smith"));
}

#[test]
fn comment_display_name_preserves_zwnj_and_zwj_while_stripping_bidi_and_zero_width_space() {
    let raw = concat!(
        "From: ali@example.com (\u{0639}\u{0644}\u{06CC}\u{200C}\u{0631}\u{0636}\u{0627})\r\n",
        "To: dev@example.com (\u{1F469}\u{200D}\u{1F4BB} \u{202E}Dev\u{200B}\u{FEFF}\u{200E}\u{200F}\u{061C}\u{2066}\u{2069})\r\n",
        "Subject: Joiner preservation\r\n",
        "\r\n",
        "Body\r\n"
    );
    let parsed = parse_mime_message(raw.as_bytes()).expect("parse joiner comment headers");
    assert_eq!(parsed.from.len(), 1);
    assert_eq!(parsed.from[0].email, "ali@example.com");
    assert_eq!(
        parsed.from[0].name.as_deref(),
        Some("\u{0639}\u{0644}\u{06CC}\u{200C}\u{0631}\u{0636}\u{0627}")
    );

    assert_eq!(parsed.to.len(), 1);
    assert_eq!(parsed.to[0].email, "dev@example.com");
    assert_eq!(
        parsed.to[0].name.as_deref(),
        Some("\u{1F469}\u{200D}\u{1F4BB} Dev")
    );
}

#[test]
fn rfc5322_group_addresses_and_display_phrase_comments_parse_cleanly() {
    let raw = concat!(
        "From: Kim (Sales) <kim@example.com>\r\n",
        "To: Team (A): a@x.com, b@x.com;, c@x.com\r\n",
        "Cc: Undisclosed (hidden):;\r\n",
        "Reply-To: Spoofed (<boss@corp.com>) <real@example.com>\r\n",
        "Subject: Group and comment addresses\r\n",
        "\r\n",
        "Body\r\n"
    );
    let parsed = parse_mime_message(raw.as_bytes()).expect("parse group and comment headers");

    assert_eq!(parsed.from.len(), 1);
    assert_eq!(parsed.from[0].email, "kim@example.com");
    assert_eq!(parsed.from[0].name.as_deref(), Some("Kim (Sales)"));

    let to_emails: Vec<&str> = parsed.to.iter().map(|a| a.email.as_str()).collect();
    assert_eq!(to_emails, vec!["a@x.com", "b@x.com", "c@x.com"]);

    assert!(parsed.cc.is_empty(), "empty group must yield no addresses");

    assert_eq!(parsed.reply_to.len(), 1);
    assert_eq!(parsed.reply_to[0].email, "real@example.com");
    assert_eq!(parsed.reply_to[0].name.as_deref(), Some("Spoofed"));
}

#[test]
fn repeated_top_level_colons_in_512kb_address_header_parse_in_linear_time() {
    let header_value = format!("(x){}", ":".repeat(16 * 1024));
    let mut raw = String::with_capacity(512 * 1024 + 512);
    raw.push_str("From: sender@example.com\r\n");
    for _ in 0..32 {
        raw.push_str("To: ");
        raw.push_str(&header_value);
        raw.push_str("\r\n");
    }
    raw.push_str("Subject: Linear colon scan\r\n\r\nBody\r\n");

    let t0 = std::time::Instant::now();
    let parsed = parse_mime_message(raw.as_bytes()).expect("parse 512 KB repeated colon headers");
    let elapsed = t0.elapsed();
    assert!(
        elapsed < std::time::Duration::from_secs(1),
        "parse_mime_message on 512 KB repeated top-level ':' headers took {elapsed:?}"
    );
    assert_eq!(parsed.from.len(), 1);
    assert_eq!(parsed.from[0].email, "sender@example.com");
}

#[test]
fn rfc2047_encoded_word_colon_is_not_treated_as_group_terminator() {
    let raw = concat!(
        "From: attacker@evil.com (=?utf-8?q?x?= <boss@corp.com>)\r\n",
        "To: =?utf-8?Q?A:_B?= <a@x.com>; b@x.com\r\n",
        "Cc: =?utf-8?Q?Team?= : c@x.com, d@x.com;\r\n",
        "Subject: Encoded word colon\r\n",
        "\r\n",
        "Body\r\n"
    );
    let parsed = parse_mime_message(raw.as_bytes()).expect("parse encoded word colon headers");

    assert_eq!(parsed.from.len(), 1);
    assert_eq!(parsed.from[0].email, "attacker@evil.com");

    assert_eq!(parsed.to.len(), 2);
    assert_eq!(parsed.to[0].email, "a@x.com");
    assert_eq!(parsed.to[0].name.as_deref(), Some("A: B"));
    assert_eq!(parsed.to[1].email, "b@x.com");
    assert_eq!(parsed.to[1].name, None);

    let cc_emails: Vec<&str> = parsed.cc.iter().map(|a| a.email.as_str()).collect();
    assert_eq!(cc_emails, vec!["c@x.com", "d@x.com"]);
}
