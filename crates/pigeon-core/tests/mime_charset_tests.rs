use std::collections::BTreeSet;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use encoding_rs::{EUC_KR, GB18030, ISO_2022_JP, SHIFT_JIS};
use pigeon_core::email_ast::{EmailBlock, EmailBodyInput, OriginalHtml, build_email_ast};
use pigeon_core::mime::parse_mime_message;

fn cp949_bytes(s: &str) -> Vec<u8> {
    let (bytes, _, had_errors) = EUC_KR.encode(s);
    assert!(!had_errors, "failed to encode {s:?} as CP949/EUC-KR");
    bytes.into_owned()
}

#[test]
fn kistep_euc_kr_cp949_raw_headers_rfc2047_and_html_body_decode_cleanly() {
    let sender_name = "범부처통합연구지원시스템";
    let subject_text = "[범부처통합연구지원시스템] NST 연구개발 과제 안내";
    let greeting_bytes: &[u8] = b"\xBE\xC8\xB3\xE7\xC7\xCF\xBC\xBC\xBF\xE4.";
    assert_eq!(cp949_bytes("안녕하세요."), greeting_bytes);

    let subject_cp949 = cp949_bytes(subject_text);
    let split_at = 9;
    let subject_ew1 = STANDARD.encode(&subject_cp949[..split_at]);
    let subject_ew2 = STANDARD.encode(&subject_cp949[split_at..]);

    let mut html_body = Vec::new();
    html_body.extend_from_slice(
        br#"<!doctype html><html><head><meta http-equiv="Content-Type" content="text/html; charset=euc-kr"></head><body><img src="https://iris.go.kr/logo.png" width="240" height="60" alt=""#,
    );
    html_body.extend_from_slice(&cp949_bytes("IRIS 범부처통합연구지원시스템"));
    html_body.extend_from_slice(br#""><p>"#);
    html_body.extend_from_slice(greeting_bytes);
    html_body.extend_from_slice(b" ");
    html_body.extend_from_slice(&cp949_bytes("과제 공고 뷁 확인 바랍니다."));
    html_body.extend_from_slice(b"</p></body></html>");

    let mut raw = Vec::new();
    raw.extend_from_slice(b"From: ");
    raw.extend_from_slice(&cp949_bytes(sender_name));
    raw.extend_from_slice(b" <iris-info@kistep.re.kr>\r\n");
    raw.extend_from_slice(b"To: ");
    raw.extend_from_slice(&cp949_bytes("연구자"));
    raw.extend_from_slice(b" <researcher@example.com>\r\n");
    raw.extend_from_slice(
        format!("Subject: =?ks_c_5601-1987?B?{subject_ew1}?=\r\n =?ksc5601?B?{subject_ew2}?=\r\n")
            .as_bytes(),
    );
    raw.extend_from_slice(b"Message-ID: <iris-cp949@kistep.re.kr>\r\n");
    raw.extend_from_slice(b"MIME-Version: 1.0\r\n");
    raw.extend_from_slice(b"Content-Type: text/html\r\n");
    raw.extend_from_slice(b"Content-Transfer-Encoding: base64\r\n\r\n");
    raw.extend_from_slice(STANDARD.encode(&html_body).as_bytes());
    raw.extend_from_slice(b"\r\n");

    let parsed = parse_mime_message(&raw).expect("parse CP949 kistep email");
    assert_eq!(parsed.subject, subject_text);
    assert_eq!(parsed.from.len(), 1);
    assert_eq!(parsed.from[0].email, "iris-info@kistep.re.kr");
    assert_eq!(parsed.from[0].name.as_deref(), Some(sender_name));
    assert_eq!(parsed.to.len(), 1);
    assert_eq!(parsed.to[0].name.as_deref(), Some("연구자"));

    let decoded_html = parsed.text_html.as_deref().expect("decoded HTML");
    assert!(decoded_html.contains("안녕하세요."));
    assert!(decoded_html.contains("과제 공고 뷁 확인 바랍니다."));
    assert!(decoded_html.contains("IRIS 범부처통합연구지원시스템"));

    let ast = build_email_ast(&EmailBodyInput {
        html: Some(decoded_html),
        plain_text: parsed.text_plain.as_deref(),
        known_cids: &BTreeSet::new(),
        calendar_banner: None,
    });
    assert!(ast.novel_snippet.contains("안녕하세요."));
    assert!(
        ast.plain_search_text
            .contains("과제 공고 뷁 확인 바랍니다.")
    );
    assert!(ast.blocks.iter().any(|b| matches!(
        b,
        EmailBlock::Image { alt: Some(alt), .. } if alt == "IRIS 범부처통합연구지원시스템"
    )));

    let original = OriginalHtml::read(decoded_html);
    assert!(original.body.contains("안녕하세요."));
    assert!(
        !original.body.to_ascii_lowercase().contains("euc-kr"),
        "OriginalHtml must strip legacy meta charset declarations"
    );

    for surface in [
        parsed.subject.as_str(),
        parsed.from[0].name.as_deref().unwrap_or_default(),
        parsed.to[0].name.as_deref().unwrap_or_default(),
        decoded_html,
        ast.novel_snippet.as_str(),
        ast.plain_search_text.as_str(),
        original.body.as_str(),
    ] {
        assert!(
            !surface.contains('\u{FFFD}'),
            "replacement char leaked into decoded surface: {surface:?}"
        );
    }
}

#[test]
fn mislabeled_utf8_us_ascii_and_cjk_windows1252_legacy_charsets_decode_cleanly() {
    let mut mislabeled = Vec::new();
    mislabeled.extend_from_slice(b"From: sender@kistep.re.kr\r\n");
    mislabeled.extend_from_slice(b"Subject: ");
    mislabeled.extend_from_slice(&cp949_bytes("연구비 정산 안내"));
    mislabeled.extend_from_slice(b"\r\nContent-Type: text/plain; charset=utf-8\r\n\r\n");
    mislabeled.extend_from_slice(b"\xBE\xC8\xB3\xE7\xC7\xCF\xBC\xBC\xBF\xE4.");
    let parsed_kr = parse_mime_message(&mislabeled).expect("parse mislabeled CP949");
    assert_eq!(parsed_kr.subject, "연구비 정산 안내");
    assert_eq!(parsed_kr.text_plain.as_deref(), Some("안녕하세요."));

    let sjis_bytes = SHIFT_JIS.encode("日本語テスト").0;
    let mut raw_sjis = b"From: jp@example.jp\r\nSubject: ShiftJIS\r\nContent-Type: text/plain; charset=shift_jis\r\n\r\n".to_vec();
    raw_sjis.extend_from_slice(&sjis_bytes);
    assert_eq!(
        parse_mime_message(&raw_sjis)
            .expect("shift_jis")
            .text_plain
            .as_deref(),
        Some("日本語テスト")
    );

    let iso2022_bytes = ISO_2022_JP.encode("会議のお知らせ").0;
    let mut raw_iso = b"From: jp@example.jp\r\nSubject: ISO2022JP\r\nContent-Type: text/plain; charset=iso-2022-jp\r\n\r\n".to_vec();
    raw_iso.extend_from_slice(&iso2022_bytes);
    assert_eq!(
        parse_mime_message(&raw_iso)
            .expect("iso-2022-jp")
            .text_plain
            .as_deref(),
        Some("会議のお知らせ")
    );

    let gb_bytes = GB18030.encode("中文测试通知").0;
    let mut raw_gb = b"From: cn@example.cn\r\nSubject: GB18030\r\nContent-Type: text/plain; charset=gb18030\r\n\r\n".to_vec();
    raw_gb.extend_from_slice(&gb_bytes);
    assert_eq!(
        parse_mime_message(&raw_gb)
            .expect("gb18030")
            .text_plain
            .as_deref(),
        Some("中文测试通知")
    );

    let raw_win1252 = b"From: fr@example.fr\r\nSubject: Caf\xe9\r\nContent-Type: text/plain; charset=us-ascii\r\n\r\nR\xe9sum\xe9 & caf\xe9";
    let parsed_win = parse_mime_message(raw_win1252).expect("windows-1252");
    assert_eq!(parsed_win.subject, "Café");
    assert_eq!(parsed_win.text_plain.as_deref(), Some("Résumé & café"));

    let att_name_b64 = STANDARD.encode(cp949_bytes("과제안내.pdf"));
    let raw_att = format!(
        concat!(
            "From: iris@kistep.re.kr\r\n",
            "Subject: =?ms949?Q?=BE=C8=B3=E7?=\r\n",
            "MIME-Version: 1.0\r\n",
            "Content-Type: multipart/mixed; boundary=\"b1\"\r\n\r\n",
            "--b1\r\n",
            "Content-Type: text/plain; charset=utf-8\r\n\r\n",
            "Body\r\n",
            "--b1\r\n",
            "Content-Type: application/pdf; name=\"=?korean?B?{att_name_b64}?=\"\r\n",
            "Content-Disposition: attachment; filename=\"=?korean?B?{att_name_b64}?=\"\r\n",
            "Content-Transfer-Encoding: base64\r\n\r\n",
            "JVBERi0=\r\n",
            "--b1--\r\n",
        ),
        att_name_b64 = att_name_b64
    );
    let parsed_att = parse_mime_message(raw_att.as_bytes()).expect("parse attachment");
    assert_eq!(parsed_att.subject, "안녕");
    assert_eq!(parsed_att.attachments.len(), 1);
    assert_eq!(parsed_att.attachments[0].filename, "과제안내.pdf");
}

#[test]
fn decode_text_bytes_honors_html_meta_charset_when_declared_iso_8859_1() {
    let html = cp949_bytes(
        "<html><head><meta charset=\"euc-kr\"></head><body>한글 공지사항 뷁</body></html>",
    );
    let decoded = pigeon_core::mime::decode_text_bytes(&html, Some("iso-8859-1"), true, None);
    assert!(decoded.contains("한글 공지사항 뷁"), "decoded={decoded}");
    assert!(!decoded.contains('\u{FFFD}'));
}
