use chrono::{TimeZone, Utc};
use pigeon_core::markdown_mime::{
    ComposeMode, MarkdownComposeRequest, QuotedReplyContext, build_reply_headers,
    build_reply_subject, compile_markdown_to_mime, compute_reply_recipients,
};
use pigeon_core::mime::{OutgoingAttachment, OutgoingInlineResource, parse_mime_message};
use pigeon_core::model::EmailAddress;
use unicode_normalization::UnicodeNormalization;

fn fixed_time() -> chrono::DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 12, 21, 9, 30, 0).unwrap()
}

#[test]
fn compiles_korean_and_english_markdown_into_multipart_alternative_with_inline_styles() {
    let markdown = "\
# 주간 아키텍처 요약

안녕하세요! **120 Hz GPUI** 컴포저 *테스트*입니다.

- 항목 1: `TextBuffer` UTF-16 안전성
- 항목 2: [Spec 문서](https://docs.acme.dev/gpui-mail)

> 인용문 테스트

```rust
fn hello() -> &'static str {
    \"안녕\"
}
```
";

    let compiled = compile_markdown_to_mime(&MarkdownComposeRequest {
        mode: ComposeMode::New,
        message_id: Some("<01940000-0000-7000-8000-000000000001@gpui-mail.acme.dev>".to_string()),
        from: EmailAddress::new(Some("Min"), "min@acme.dev"),
        to: vec![EmailAddress::new(Some("김지수"), "jisu@acme.dev")],
        cc: Vec::new(),
        bcc: Vec::new(),
        reply_to: Vec::new(),
        subject: "한글 Markdown MIME 테스트".to_string(),
        date: Some(fixed_time()),
        in_reply_to: None,
        references: Vec::new(),
        markdown_body: markdown.to_string(),
        html_body: None,
        signature_html: None,
        quoted_context: None,
        inline_resources: Vec::new(),
        attachments: Vec::new(),
    })
    .expect("compile markdown email");

    assert_eq!(
        compiled.rfc_message_id,
        "<01940000-0000-7000-8000-000000000001@gpui-mail.acme.dev>"
    );
    assert!(!compiled.text_html.contains("<style"));
    assert!(!compiled.text_html.contains("<link"));

    let raw_str = String::from_utf8_lossy(&compiled.raw_rfc5322);
    assert!(raw_str.contains("multipart/alternative"));

    let parsed = parse_mime_message(&compiled.raw_rfc5322).expect("round-trip parse");
    assert_eq!(
        parsed.rfc_message_id.as_deref(),
        Some("<01940000-0000-7000-8000-000000000001@gpui-mail.acme.dev>")
    );
    assert_eq!(parsed.subject, "한글 Markdown MIME 테스트");
    assert_eq!(parsed.to.len(), 1);
    assert_eq!(parsed.to[0].email, "jisu@acme.dev");
    assert!(
        parsed
            .text_plain
            .as_deref()
            .is_some_and(|p| p.contains("주간 아키텍처 요약") && p.contains("TextBuffer"))
    );
    assert!(parsed.text_html.as_deref().is_some_and(|h| {
        h.contains("<h1")
            && h.contains("<strong>120 Hz GPUI</strong>")
            && h.contains("<em>테스트</em>")
            && h.contains("https://docs.acme.dev/gpui-mail")
            && h.contains("<blockquote")
            && h.contains("<pre")
    }));

    insta::assert_snapshot!("korean_english_markdown_html", compiled.text_html);
    insta::assert_snapshot!("korean_english_markdown_plain", compiled.text_plain);
}

#[test]
fn compiles_reply_with_references_chain_and_collapsed_quote_context() {
    let (in_reply_to, references) = build_reply_headers(
        ComposeMode::ReplyAll,
        Some("<parent-2@acme.dev>"),
        &[
            "<root-1@acme.dev>".to_string(),
            "<parent-2@acme.dev>".to_string(),
        ],
    );
    assert_eq!(in_reply_to.as_deref(), Some("<parent-2@acme.dev>"));
    assert_eq!(
        references,
        vec![
            "<root-1@acme.dev>".to_string(),
            "<parent-2@acme.dev>".to_string()
        ]
    );

    assert_eq!(
        build_reply_subject(ComposeMode::Reply, "Architecture Review"),
        "Re: Architecture Review"
    );
    assert_eq!(
        build_reply_subject(ComposeMode::Reply, "Re: Architecture Review"),
        "Re: Architecture Review"
    );
    assert_eq!(
        build_reply_subject(ComposeMode::Forward, "Architecture Review"),
        "Fwd: Architecture Review"
    );
    assert_eq!(
        build_reply_subject(ComposeMode::Forward, "Fwd: Architecture Review"),
        "Fwd: Architecture Review"
    );

    let alice = EmailAddress::new(Some("Alice"), "alice@acme.dev");
    let bob = EmailAddress::new(Some("Bob"), "bob@acme.dev");
    let carol = EmailAddress::new(Some("Carol"), "carol@acme.dev");
    let me = EmailAddress::new(Some("Min"), "min@acme.dev");

    let (reply_to, reply_cc) = compute_reply_recipients(
        ComposeMode::Reply,
        "min@acme.dev",
        std::slice::from_ref(&alice),
        &[],
        &[me.clone(), bob.clone()],
        std::slice::from_ref(&carol),
    );
    assert_eq!(reply_to, vec![alice.clone()]);
    assert!(reply_cc.is_empty());

    let (all_to, all_cc) = compute_reply_recipients(
        ComposeMode::ReplyAll,
        "min@acme.dev",
        std::slice::from_ref(&alice),
        &[],
        &[me.clone(), bob.clone()],
        std::slice::from_ref(&carol),
    );
    assert_eq!(all_to, vec![alice.clone()]);
    assert_eq!(all_cc, vec![bob, carol]);

    let compiled = compile_markdown_to_mime(&MarkdownComposeRequest {
        mode: ComposeMode::ReplyAll,
        message_id: Some("<reply-3@gpui-mail.acme.dev>".to_string()),
        from: me,
        to: all_to,
        cc: all_cc,
        bcc: Vec::new(),
        reply_to: Vec::new(),
        subject: build_reply_subject(ComposeMode::ReplyAll, "Architecture Review"),
        date: Some(fixed_time()),
        in_reply_to,
        references,
        markdown_body: "확인했습니다. 내일 반영하겠습니다.".to_string(),
        html_body: None,
        signature_html: None,
        quoted_context: Some(QuotedReplyContext {
            sender: alice,
            sent_at: Some(fixed_time()),
            original_subject: "Architecture Review".to_string(),
            original_plain: "Please review the attached spec.".to_string(),
            original_html: None,
            include_in_send: true,
        }),
        inline_resources: Vec::new(),
        attachments: Vec::new(),
    })
    .expect("compile reply");

    let parsed = parse_mime_message(&compiled.raw_rfc5322).expect("parse reply");
    assert_eq!(parsed.in_reply_to.as_deref(), Some("<parent-2@acme.dev>"));
    assert_eq!(
        parsed.references,
        vec![
            "<root-1@acme.dev>".to_string(),
            "<parent-2@acme.dev>".to_string()
        ]
    );
    assert!(
        parsed
            .text_plain
            .as_deref()
            .is_some_and(|p| p.contains("> Please review the attached spec."))
    );
    assert!(parsed.text_html.as_deref().is_some_and(
        |h| h.contains("gmail_quote") && h.contains("Please review the attached spec.")
    ));
}

#[test]
fn compiles_cid_related_and_mixed_multipart_with_nfc_normalized_attachment_filenames() {
    let nfd_filename: String = "분기보고서-최종.pdf".nfd().collect();
    let expected_nfc: String = "분기보고서-최종.pdf".nfc().collect();
    assert_ne!(nfd_filename, expected_nfc);

    let compiled = compile_markdown_to_mime(&MarkdownComposeRequest {
        mode: ComposeMode::New,
        message_id: None,
        from: EmailAddress::new(Some("Min"), "min@acme.dev"),
        to: vec![EmailAddress::new(Some("Alice"), "alice@acme.dev")],
        cc: Vec::new(),
        bcc: Vec::new(),
        reply_to: Vec::new(),
        subject: "Inline Image + NFC Attachment".to_string(),
        date: Some(fixed_time()),
        in_reply_to: None,
        references: Vec::new(),
        markdown_body: "See diagram:\n\n![Architecture](cid:diagram-1@gpui-mail)".to_string(),
        html_body: None,
        signature_html: None,
        quoted_context: None,
        inline_resources: vec![OutgoingInlineResource {
            content_id: "diagram-1@gpui-mail".to_string(),
            mime_type: "image/png".to_string(),
            bytes: vec![0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a],
        }],
        attachments: vec![OutgoingAttachment {
            filename: nfd_filename,
            mime_type: "application/pdf".to_string(),
            bytes: b"%PDF-1.7 nfc-check".to_vec(),
        }],
    })
    .expect("compile mixed+related mime");

    assert!(compiled.rfc_message_id.starts_with('<'));
    assert!(compiled.rfc_message_id.ends_with("@pigeon.acme.dev>"));

    let raw_str = String::from_utf8_lossy(&compiled.raw_rfc5322);
    assert!(raw_str.contains("multipart/mixed"));
    assert!(raw_str.contains("multipart/related"));
    assert!(raw_str.contains("multipart/alternative"));

    let parsed = parse_mime_message(&compiled.raw_rfc5322).expect("parse mixed+related");
    assert!(parsed.cid_map.contains_key("diagram-1@gpui-mail"));
    let file_attachments: Vec<_> = parsed.attachments.iter().filter(|a| !a.is_inline).collect();
    assert_eq!(file_attachments.len(), 1);
    assert_eq!(file_attachments[0].filename, expected_nfc);
    assert_eq!(file_attachments[0].bytes, b"%PDF-1.7 nfc-check");
}

#[test]
fn strips_unsafe_javascript_links_from_compiled_markdown_html() {
    let compiled = compile_markdown_to_mime(&MarkdownComposeRequest {
        mode: ComposeMode::New,
        message_id: Some("<safe-link@gpui-mail.acme.dev>".to_string()),
        from: EmailAddress::new(Some("Min"), "min@acme.dev"),
        to: vec![EmailAddress::new(Some("Alice"), "alice@acme.dev")],
        cc: Vec::new(),
        bcc: Vec::new(),
        reply_to: Vec::new(),
        subject: "Safety".to_string(),
        date: Some(fixed_time()),
        in_reply_to: None,
        references: Vec::new(),
        markdown_body: "[Click](javascript:alert(1)) and [Safe](https://example.com)".to_string(),
        html_body: None,
        signature_html: None,
        quoted_context: None,
        inline_resources: Vec::new(),
        attachments: Vec::new(),
    })
    .expect("compile safe markdown");

    assert!(!compiled.text_html.contains("javascript:"));
    assert!(compiled.text_html.contains("https://example.com"));
}

#[test]
fn compiles_html_signature_as_multipart_alternative_with_stripped_plain_text_and_xss_removal() {
    let sig_html = r#"
        <table><tr><td>
            <strong style="color:#111827">Mingeon Kim</strong><br>
            <a href="https://example.com" onclick="alert(1)">Acme Engineering</a>
            <script>steal()</script>
        </td></tr></table>
    "#;
    let compiled = compile_markdown_to_mime(&MarkdownComposeRequest {
        mode: ComposeMode::New,
        message_id: Some("<html-sig@gpui-mail.acme.dev>".to_string()),
        from: EmailAddress::new(Some("Mingeon Kim"), "user@example.com"),
        to: vec![EmailAddress::new(Some("Alice"), "alice@example.com")],
        cc: Vec::new(),
        bcc: Vec::new(),
        reply_to: Vec::new(),
        subject: "HTML Signature".to_string(),
        date: Some(fixed_time()),
        in_reply_to: None,
        references: Vec::new(),
        markdown_body: "See attached notes.".to_string(),
        html_body: None,
        signature_html: Some(sig_html.to_string()),
        quoted_context: None,
        inline_resources: Vec::new(),
        attachments: vec![OutgoingAttachment {
            filename: "notes.txt".to_string(),
            mime_type: "text/plain".to_string(),
            bytes: b"hello".to_vec(),
        }],
    })
    .expect("compile html signature email");

    let raw_str = String::from_utf8_lossy(&compiled.raw_rfc5322);
    assert!(raw_str.contains("multipart/mixed"));
    assert!(raw_str.contains("multipart/alternative"));

    let parsed = parse_mime_message(&compiled.raw_rfc5322).expect("parse mime");
    let plain = parsed
        .text_plain
        .as_deref()
        .expect("text/plain part")
        .replace("\r\n", "\n");
    assert!(plain.contains("See attached notes."), "{plain}");
    assert!(plain.contains("-- \nMingeon Kim"), "{plain}");
    assert!(plain.contains("Acme Engineering"), "{plain}");
    assert!(!plain.contains("<table"), "{plain}");
    assert!(!plain.contains("steal()"), "{plain}");

    let html = parsed.text_html.as_deref().expect("text/html part");
    assert!(html.contains("pigeon-signature"), "{html}");
    assert!(html.contains("<table"), "{html}");
    assert!(html.contains("Mingeon Kim"), "{html}");
    assert!(html.contains("https://example.com"), "{html}");
    assert!(!html.contains("<script"), "{html}");
    assert!(!html.contains("onclick"), "{html}");
}

fn contains_nfd_hangul_jamo(text: &str) -> bool {
    text.chars().any(|c| ('\u{1100}'..='\u{11FF}').contains(&c))
}

#[test]
fn compile_markdown_to_mime_normalizes_subject_names_body_signature_quote_and_attachments_to_nfc() {
    let nfd = |s: &str| -> String { s.nfd().collect() };

    assert_eq!(
        build_reply_subject(ComposeMode::Reply, &nfd("답장: 2026년 사업계획서")),
        "답장: 2026년 사업계획서"
    );

    let compiled = compile_markdown_to_mime(&MarkdownComposeRequest {
        mode: ComposeMode::Reply,
        message_id: Some("<md-nfc@acme.dev>".to_string()),
        from: EmailAddress::new(Some(nfd("김민건")), "min@acme.dev"),
        to: vec![EmailAddress::new(Some(nfd("이수진")), "sujin@acme.dev")],
        cc: vec![EmailAddress::new(Some(nfd("박영희")), "younghee@acme.dev")],
        bcc: vec![EmailAddress::new(Some(nfd("최지훈")), "jihoon@acme.dev")],
        reply_to: vec![EmailAddress::new(Some(nfd("회신담당")), "reply@acme.dev")],
        subject: nfd("2026년 사업계획서"),
        date: Some(fixed_time()),
        in_reply_to: Some("<parent@acme.dev>".to_string()),
        references: vec!["<parent@acme.dev>".to_string()],
        markdown_body: nfd("**2026년 사업계획서** 최종본을 전달드립니다."),
        html_body: None,
        signature_html: Some(nfd("<p>감사합니다.<br>김민건 드림</p>")),
        quoted_context: Some(QuotedReplyContext {
            sender: EmailAddress::new(Some(nfd("이수진")), "sujin@acme.dev"),
            sent_at: Some(fixed_time()),
            original_subject: nfd("2026년 사업계획서 초안"),
            original_plain: nfd("초안 검토 부탁드립니다."),
            original_html: None,
            include_in_send: true,
        }),
        inline_resources: Vec::new(),
        attachments: vec![OutgoingAttachment {
            filename: nfd("2026년_사업계획서.pdf"),
            mime_type: "application/pdf".to_string(),
            bytes: b"%PDF-1.7".to_vec(),
        }],
    })
    .expect("compile nfd markdown");

    assert!(!contains_nfd_hangul_jamo(&compiled.text_plain));
    assert!(!contains_nfd_hangul_jamo(&compiled.text_html));
    assert!(compiled.text_plain.contains("2026년 사업계획서"));
    assert!(compiled.text_plain.contains("김민건 드림"));
    assert!(compiled.text_plain.contains("초안 검토 부탁드립니다."));
    assert!(
        compiled
            .text_html
            .contains("<strong>2026년 사업계획서</strong>")
    );
    assert!(compiled.text_html.contains("김민건 드림"));

    let parsed = parse_mime_message(&compiled.raw_rfc5322).expect("parse compiled mime");
    assert_eq!(parsed.subject, "2026년 사업계획서");
    assert_eq!(parsed.from[0].name.as_deref(), Some("김민건"));
    assert_eq!(parsed.to[0].name.as_deref(), Some("이수진"));
    assert_eq!(parsed.cc[0].name.as_deref(), Some("박영희"));
    assert_eq!(parsed.bcc[0].name.as_deref(), Some("최지훈"));
    assert_eq!(parsed.reply_to[0].name.as_deref(), Some("회신담당"));
    assert_eq!(parsed.attachments[0].filename, "2026년_사업계획서.pdf");

    for text in [
        parsed.subject.as_str(),
        parsed.from[0].name.as_deref().unwrap(),
        parsed.to[0].name.as_deref().unwrap(),
        parsed.cc[0].name.as_deref().unwrap(),
        parsed.bcc[0].name.as_deref().unwrap(),
        parsed.reply_to[0].name.as_deref().unwrap(),
        parsed.text_plain.as_deref().unwrap(),
        parsed.text_html.as_deref().unwrap(),
        parsed.attachments[0].filename.as_str(),
    ] {
        assert!(!contains_nfd_hangul_jamo(text), "found NFD jamo in: {text}");
    }
}

#[test]
fn reply_include_original_prepends_metadata_without_fabricating_recipients_and_avoids_duplication()
{
    use pigeon_core::markdown_mime::strip_quoted_plain_body;

    let alice = EmailAddress::new(Some("Alice <Eng> & Co"), "alice@acme.dev");
    let me = EmailAddress::new(Some("Min"), "min@acme.dev");
    let bob = EmailAddress::new(Some("Bob"), "bob@acme.dev");
    let new_cc = EmailAddress::new(Some("New Cc"), "newcc@acme.dev");

    let reply_all_quote = QuotedReplyContext {
        sender: alice.clone(),
        sent_at: Some(fixed_time()),
        original_subject: "Q3 Budget & <Risk>".to_string(),
        original_plain: "Please review Q3 numbers.".to_string(),
        original_html: Some("<p>Please review Q3 numbers.</p>".to_string()),
        include_in_send: true,
    };

    let compiled_all = compile_markdown_to_mime(&MarkdownComposeRequest {
        mode: ComposeMode::ReplyAll,
        message_id: Some("<reply-meta-all@acme.dev>".to_string()),
        from: me.clone(),
        to: vec![alice.clone(), bob.clone()],
        cc: vec![new_cc.clone()],
        bcc: Vec::new(),
        reply_to: Vec::new(),
        subject: build_reply_subject(ComposeMode::ReplyAll, "Q3 Budget & <Risk>"),
        date: Some(fixed_time()),
        in_reply_to: Some("<orig-1@acme.dev>".to_string()),
        references: vec!["<orig-1@acme.dev>".to_string()],
        markdown_body: "Looks good to me.".to_string(),
        html_body: None,
        signature_html: None,
        quoted_context: Some(reply_all_quote.clone()),
        inline_resources: Vec::new(),
        attachments: Vec::new(),
    })
    .expect("compile reply all");

    let parsed_all = parse_mime_message(&compiled_all.raw_rfc5322).expect("parse reply all");
    let plain_all = parsed_all
        .text_plain
        .as_deref()
        .expect("plain")
        .replace("\r\n", "\n");
    let html_all = parsed_all.text_html.as_deref().expect("html");

    for expected in [
        "-----Original Message-----",
        "From: Alice <Eng> & Co <alice@acme.dev>",
        "Date: 2026-12-21 09:30 UTC",
        "Subject: Q3 Budget & <Risk>",
        "> Please review Q3 numbers.",
    ] {
        assert!(
            plain_all.contains(expected),
            "missing `{expected}` in:\n{plain_all}"
        );
    }
    assert!(
        !plain_all.contains("\nTo:"),
        "unexpected To in:\n{plain_all}"
    );
    assert!(
        !plain_all.contains("\nCc:"),
        "unexpected Cc in:\n{plain_all}"
    );
    assert!(!plain_all.contains("min@acme.dev"), "{plain_all}");
    assert!(!plain_all.contains("newcc@acme.dev"), "{plain_all}");

    let meta_pos = plain_all
        .find("-----Original Message-----")
        .expect("header");
    let body_pos = plain_all.find("> Please review Q3 numbers.").expect("body");
    assert!(meta_pos < body_pos, "metadata must precede quoted body");

    assert!(
        html_all.contains("-----Original Message-----"),
        "{html_all}"
    );
    assert!(
        html_all.contains("From: Alice &lt;Eng&gt; &amp; Co &lt;alice@acme.dev&gt;"),
        "{html_all}"
    );
    assert!(
        html_all.contains("Date: 2026-12-21 09:30 UTC"),
        "{html_all}"
    );
    assert!(
        html_all.contains("Subject: Q3 Budget &amp; &lt;Risk&gt;"),
        "{html_all}"
    );
    assert!(!html_all.contains("To:"), "unexpected To in:\n{html_all}");
    assert!(!html_all.contains("Cc:"), "unexpected Cc in:\n{html_all}");
    assert!(!html_all.contains("min@acme.dev"), "{html_all}");
    assert!(!html_all.contains("newcc@acme.dev"), "{html_all}");

    assert_eq!(
        strip_quoted_plain_body(ComposeMode::ReplyAll, &plain_all, &reply_all_quote).as_deref(),
        Some("Looks good to me.")
    );

    let pre_headed_plain = concat!(
        "-----Original Message-----\n",
        "From: Alice <alice@acme.dev>\n",
        "Date: 2026-12-21 09:30 UTC\n",
        "To: Bo <bo@acme.dev>, min@acme.dev\n",
        "Cc: Cy <cy@acme.dev>\n",
        "Subject: Q3 Budget\n\n",
        "Body line"
    );
    let pre_headed_html = concat!(
        "<p>-----Original Message-----<br>",
        "From: Alice &lt;alice@acme.dev&gt;<br>",
        "Date: 2026-12-21 09:30 UTC<br>",
        "To: Bo &lt;bo@acme.dev&gt;, min@acme.dev<br>",
        "Cc: Cy &lt;cy@acme.dev&gt;<br>",
        "Subject: Q3 Budget</p>",
        "<p>Body line</p>"
    );
    let compiled_dedup = compile_markdown_to_mime(&MarkdownComposeRequest {
        mode: ComposeMode::ReplyAll,
        message_id: Some("<reply-dedup@acme.dev>".to_string()),
        from: me.clone(),
        to: vec![alice.clone()],
        cc: vec![new_cc],
        bcc: Vec::new(),
        reply_to: Vec::new(),
        subject: "Re: Q3 Budget".to_string(),
        date: Some(fixed_time()),
        in_reply_to: Some("<orig-1@acme.dev>".to_string()),
        references: vec!["<orig-1@acme.dev>".to_string()],
        markdown_body: "Noted.".to_string(),
        html_body: None,
        signature_html: None,
        quoted_context: Some(QuotedReplyContext {
            sender: alice.clone(),
            sent_at: Some(fixed_time()),
            original_subject: "Q3 Budget".to_string(),
            original_plain: pre_headed_plain.to_string(),
            original_html: Some(pre_headed_html.to_string()),
            include_in_send: true,
        }),
        inline_resources: Vec::new(),
        attachments: Vec::new(),
    })
    .expect("compile dedup reply");
    assert_eq!(
        compiled_dedup
            .text_plain
            .matches("-----Original Message-----")
            .count(),
        1
    );
    assert_eq!(compiled_dedup.text_plain.matches("From:").count(), 1);
    assert_eq!(compiled_dedup.text_plain.matches("To:").count(), 1);
    assert_eq!(compiled_dedup.text_plain.matches("Cc:").count(), 1);
    assert_eq!(compiled_dedup.text_plain.matches("Subject:").count(), 1);
    assert!(
        compiled_dedup
            .text_plain
            .contains("> To: Bo <bo@acme.dev>, min@acme.dev")
    );
    assert!(compiled_dedup.text_plain.contains("> Cc: Cy <cy@acme.dev>"));
    assert!(!compiled_dedup.text_plain.contains("newcc@acme.dev"));

    assert_eq!(
        compiled_dedup
            .text_html
            .matches("-----Original Message-----")
            .count(),
        1
    );
    assert_eq!(compiled_dedup.text_html.matches("From:").count(), 1);
    assert_eq!(compiled_dedup.text_html.matches("To:").count(), 1);
    assert_eq!(compiled_dedup.text_html.matches("Cc:").count(), 1);
    assert_eq!(compiled_dedup.text_html.matches("Subject:").count(), 1);
    assert!(
        compiled_dedup
            .text_html
            .contains("To: Bo &lt;bo@acme.dev&gt;, min@acme.dev")
    );
    assert!(
        compiled_dedup
            .text_html
            .contains("Cc: Cy &lt;cy@acme.dev&gt;")
    );
    assert!(!compiled_dedup.text_html.contains("newcc@acme.dev"));

    let compiled_plain_only_dedup = compile_markdown_to_mime(&MarkdownComposeRequest {
        mode: ComposeMode::Reply,
        message_id: Some("<reply-dedup-plain@acme.dev>".to_string()),
        from: me,
        to: vec![alice.clone()],
        cc: Vec::new(),
        bcc: Vec::new(),
        reply_to: Vec::new(),
        subject: "Re: Q3 Budget".to_string(),
        date: Some(fixed_time()),
        in_reply_to: Some("<orig-1@acme.dev>".to_string()),
        references: vec!["<orig-1@acme.dev>".to_string()],
        markdown_body: "Plain noted.".to_string(),
        html_body: None,
        signature_html: None,
        quoted_context: Some(QuotedReplyContext {
            sender: alice,
            sent_at: Some(fixed_time()),
            original_subject: "Q3 Budget".to_string(),
            original_plain: pre_headed_plain.to_string(),
            original_html: None,
            include_in_send: true,
        }),
        inline_resources: Vec::new(),
        attachments: Vec::new(),
    })
    .expect("compile plain-only dedup reply");
    assert_eq!(
        compiled_plain_only_dedup
            .text_plain
            .matches("-----Original Message-----")
            .count(),
        1
    );
    assert_eq!(
        compiled_plain_only_dedup
            .text_html
            .matches("-----Original Message-----")
            .count(),
        1
    );
}
