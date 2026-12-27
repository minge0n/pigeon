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
