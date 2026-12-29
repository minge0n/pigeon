use std::collections::BTreeSet;

use chrono::{TimeZone, Utc};
use pigeon_core::email_ast::{
    CalendarInviteBanner, EmailBlock, EmailBodyInput, ImageSource, InlineSpan, OriginalHtml,
    WebViewFallbackReason, build_email_ast,
};
use pigeon_core::model::{EmailAddress, ItipMethod, RsvpStatus};

#[test]
fn personal_gmail_reply_splits_quote_and_signature() {
    let html = r#"
        <div dir="ltr">
            <p>Updated clause 4.2 with legal's cap. Ready to sign today.</p>
            <div class="gmail_signature">-- <br>Alice Chen<br>Acme Corp</div>
        </div>
        <div class="gmail_quote">
            <div class="gmail_attr">On Sun, Dec 20, 2026 at 5:12 PM Mingeon &lt;me@example.com&gt; wrote:</div>
            <blockquote class="gmail_quote">
                <p>Reviewed section 4.2—can legal cap liability at 12 months?</p>
            </blockquote>
        </div>
    "#;

    let ast = build_email_ast(&EmailBodyInput {
        html: Some(html),
        plain_text: None,
        known_cids: &BTreeSet::new(),
        calendar_banner: None,
    });

    assert!(!ast.requires_webview_fallback);
    assert!(ast.novel_snippet.contains("Updated clause 4.2"));
    assert!(!ast.novel_snippet.contains("Reviewed section 4.2"));
    assert!(
        ast.blocks
            .iter()
            .any(|b| matches!(b, EmailBlock::CollapsedQuote { .. }))
    );
    assert!(
        ast.blocks
            .iter()
            .any(|b| matches!(b, EmailBlock::Signature { .. }))
    );
    insta::assert_json_snapshot!("personal_gmail_reply", ast);
}

#[test]
fn dev_transactional_github_alert_unwraps_wrapper_table_and_preserves_code_and_cta() {
    let html = r#"
        <table role="presentation" width="100%">
            <tr><td>
                <h2>[gpui-mail] PR #128 merged</h2>
                <p><strong>alice</strong> merged <code>feat/hangul-ime</code> into <code>main</code>.</p>
                <pre><code class="language-rust">fn commit_preedit(&amp;mut self) -&gt; bool</code></pre>
                <table>
                    <thead><tr><th>Check</th><th>Status</th></tr></thead>
                    <tbody>
                        <tr><td>cargo test</td><td>Passed</td></tr>
                        <tr><td>cargo clippy</td><td>0 warnings</td></tr>
                    </tbody>
                </table>
                <table><tr><td style="background-color:#2563eb;border-radius:6px;padding:10px 16px;">
                    <a href="https://github.com/acme/gpui-mail/pull/128">View Pull Request</a>
                </td></tr></table>
            </td></tr>
        </table>
    "#;

    let ast = build_email_ast(&EmailBodyInput {
        html: Some(html),
        plain_text: None,
        known_cids: &BTreeSet::new(),
        calendar_banner: None,
    });

    assert!(!ast.requires_webview_fallback);
    assert!(
        ast.blocks
            .iter()
            .any(|b| matches!(b, EmailBlock::CodeBlock { .. }))
    );
    assert!(
        ast.blocks
            .iter()
            .any(|b| matches!(b, EmailBlock::SimpleTable { .. }))
    );
    assert!(
        ast.blocks
            .iter()
            .any(|b| matches!(b, EmailBlock::ActionButton { .. }))
    );
    insta::assert_json_snapshot!("dev_transactional_github_alert", ast);
}

#[test]
fn outlook_nested_reply_chain_collapses_history() {
    let html = r#"
        <div>
            <p>Sounds good—let's lock 2pm Seoul time.</p>
            <div id="appendonsend"></div>
            <hr>
            <div id="divRplyFwdMsg">
                <b>From:</b> Marcus Vance &lt;marcus@acme.io&gt;<br>
                <b>Sent:</b> Monday, December 21, 2026 8:00 AM<br>
                <b>Subject:</b> Kernel panic trace
            </div>
            <div>
                <p>Can we sync at 2pm?</p>
                <blockquote type="cite"><p>Earlier trace attached.</p></blockquote>
            </div>
        </div>
    "#;

    let ast = build_email_ast(&EmailBodyInput {
        html: Some(html),
        plain_text: None,
        known_cids: &BTreeSet::new(),
        calendar_banner: None,
    });

    assert!(!ast.requires_webview_fallback);
    assert!(ast.novel_snippet.contains("2pm Seoul time"));
    assert!(!ast.novel_snippet.contains("Earlier trace attached"));
    assert!(
        ast.blocks
            .iter()
            .any(|b| matches!(b, EmailBlock::CollapsedQuote { .. }))
    );
    insta::assert_json_snapshot!("outlook_nested_reply_chain", ast);
}

#[test]
fn hostile_xss_mso_and_trackers_are_stripped() {
    let html = r#"
        <html>
        <head><style>.evil { background: url(https://evil.example/leak.png); }</style></head>
        <body>
            <div style="display:none;max-height:0;overflow:hidden">Hidden preheader text</div>
            <!--[if mso]><table><tr><td>MSO ONLY NOISE</td></tr></table><![endif]-->
            <script>alert('xss')</script>
            <iframe src="https://evil.example/phish"></iframe>
            <form action="https://evil.example/steal"><input type="password"></form>
            <p onclick="steal()">Safe update with <a href="javascript:alert(1)">bad link</a> and <a href="https://example.com/ok">good link</a>.</p>
            <img src="https://cdn.example.com/pixel.gif" width="1" height="1" alt="">
            <img src="https://track.hubspot.com/open?id=abc" alt="">
        </body>
        </html>
    "#;

    let ast = build_email_ast(&EmailBodyInput {
        html: Some(html),
        plain_text: None,
        known_cids: &BTreeSet::new(),
        calendar_banner: None,
    });

    assert_eq!(ast.stripped_tracker_count, 2);
    assert!(ast.remote_image_urls.is_empty());
    let serialized = serde_json::to_string(&ast).unwrap();
    assert!(!serialized.contains("alert("));
    assert!(!serialized.contains("javascript:"));
    assert!(!serialized.contains("MSO ONLY NOISE"));
    assert!(!serialized.contains("Hidden preheader text"));
    assert!(serialized.contains("https://example.com/ok"));
    insta::assert_json_snapshot!("hostile_xss_and_trackers", ast);
}

#[test]
fn cid_and_remote_images_and_calendar_banner_are_tracked() {
    let mut known_cids = BTreeSet::new();
    known_cids.insert("chart@acme.io".to_string());

    let banner = CalendarInviteBanner {
        ical_uid: "uid-42@acme.io".to_string(),
        summary: "Architecture Review".to_string(),
        start_utc: Utc.with_ymd_and_hms(2026, 12, 24, 5, 0, 0).unwrap(),
        end_utc: Utc.with_ymd_and_hms(2026, 12, 24, 5, 45, 0).unwrap(),
        location: Some("Zoom".to_string()),
        conference_url: Some("https://zoom.us/j/123456".to_string()),
        organizer: Some(EmailAddress::new(Some("Priya"), "priya@acme.io")),
        method: ItipMethod::Request,
        self_rsvp: Some(RsvpStatus::NeedsAction),
    };

    let html = r#"
        <p>Here is the architecture diagram:</p>
        <img src="cid:chart@acme.io" alt="Architecture diagram" width="600" height="320">
        <img src="cid:missing@acme.io" alt="Missing inline">
        <img src="https://images.example.com/banner.jpg" alt="Hero photo" width="800" height="400">
    "#;

    let ast = build_email_ast(&EmailBodyInput {
        html: Some(html),
        plain_text: None,
        known_cids: &known_cids,
        calendar_banner: Some(banner),
    });

    assert_eq!(ast.cid_references, vec!["chart@acme.io", "missing@acme.io"]);
    assert_eq!(
        ast.remote_image_urls,
        vec!["https://images.example.com/banner.jpg"]
    );
    assert!(ast.calendar_banner.is_some());
    assert!(ast.blocks.iter().any(|b| matches!(
        b,
        EmailBlock::Image {
            source: ImageSource::Cid {
                content_id,
                available: true
            },
            ..
        } if content_id == "chart@acme.io"
    )));
    assert!(ast.blocks.iter().any(|b| matches!(
        b,
        EmailBlock::Image {
            source: ImageSource::BlockedRemote { url },
            ..
        } if url == "https://images.example.com/banner.jpg"
    )));
    insta::assert_json_snapshot!("cid_remote_and_calendar_banner", ast);
}

#[test]
fn simple_single_column_newsletter_renders_natively() {
    let html = r#"
        <table width="600" align="center">
            <tr><td>
                <h1>Systems Engineering Weekly</h1>
                <p>Issue #42 explores zero-copy GPU compositing on macOS.</p>
                <img src="https://newsletter.example.com/hero.png" alt="Metal pipeline" width="600" height="300">
                <ul>
                    <li>SQLite WAL partial indexes</li>
                    <li>Hangul UTF-16 IME invariants</li>
                </ul>
                <p>Read the full essay at <a href="https://newsletter.example.com/42">our archive</a>.</p>
            </td></tr>
        </table>
    "#;

    let ast = build_email_ast(&EmailBodyInput {
        html: Some(html),
        plain_text: None,
        known_cids: &BTreeSet::new(),
        calendar_banner: None,
    });

    assert!(!ast.requires_webview_fallback);
    assert_eq!(
        ast.remote_image_urls,
        vec!["https://newsletter.example.com/hero.png"]
    );
    insta::assert_json_snapshot!("simple_single_column_newsletter", ast);
}

#[test]
fn complex_multi_column_marketing_email_triggers_webview_fallback() {
    let html = r#"
        <style>@media (max-width: 600px) { .col { width: 100%; } }</style>
        <table width="640">
            <tr>
                <td colspan="2"><h1>Winter Collection</h1></td>
            </tr>
            <tr>
                <td>
                    <table><tr><td><img src="https://shop.example.com/a.jpg" width="280" height="200"><p>Item A</p></td></tr></table>
                </td>
                <td>
                    <table><tr><td>
                        <table><tr><td><img src="https://shop.example.com/b.jpg" width="280" height="200"><p>Item B</p></td></tr></table>
                    </td></tr></table>
                </td>
            </tr>
        </table>
    "#;

    let ast = build_email_ast(&EmailBodyInput {
        html: Some(html),
        plain_text: None,
        known_cids: &BTreeSet::new(),
        calendar_banner: None,
    });

    assert!(ast.requires_webview_fallback);
    assert!(
        ast.fallback_reasons
            .contains(&WebViewFallbackReason::MultiColumnLayoutTable)
    );
    assert!(
        ast.fallback_reasons
            .contains(&WebViewFallbackReason::DeepTableNesting)
    );
    insta::assert_json_snapshot!("complex_multi_column_marketing", ast);
}

#[test]
fn malformed_html_and_plain_text_fallback_never_panic() {
    let malformed = "<p>Unclosed <b>bold and <a href=\"https://example.com\">link<p>Next para";
    let ast = build_email_ast(&EmailBodyInput {
        html: Some(malformed),
        plain_text: None,
        known_cids: &BTreeSet::new(),
        calendar_banner: None,
    });
    assert!(ast.plain_search_text.contains("Unclosed bold"));
    assert!(ast.plain_search_text.contains("Next para"));

    let plain = concat!(
        "안녕하세요, 내일 회의 자료 공유드립니다: https://docs.example.com/q4\n",
        "\n",
        "-- \n",
        "민건\n",
        "\n",
        "On Sun, Dec 20, 2026 at 3:00 PM Alice wrote:\n",
        "> Could you share the deck before Monday?\n",
    );
    let plain_ast = build_email_ast(&EmailBodyInput {
        html: None,
        plain_text: Some(plain),
        known_cids: &BTreeSet::new(),
        calendar_banner: None,
    });
    assert!(!plain_ast.requires_webview_fallback);
    assert!(plain_ast.novel_snippet.contains("내일 회의 자료"));
    assert!(!plain_ast.novel_snippet.contains("Could you share"));
    assert!(
        plain_ast
            .blocks
            .iter()
            .any(|b| matches!(b, EmailBlock::CollapsedQuote { .. }))
    );
    assert!(
        plain_ast
            .blocks
            .iter()
            .any(|b| matches!(b, EmailBlock::Signature { .. }))
    );
    insta::assert_json_snapshot!("plain_text_korean_reply", plain_ast);
}

#[test]
fn google_calendar_rsvp_email_strips_preheader_preserves_links_and_triggers_webview_fallback() {
    let html = r#"
        <!doctype html>
        <html>
        <head>
            <title>Invitation: Design Sync</title>
            <style>.gcal-btn { border: 1px solid #dadce0; border-radius: 16px; padding: 6px 14px; }</style>
        </head>
        <body>
            <div style="display:none;font-size:1px;color:transparent;max-height:0;overflow:hidden">
                Hidden calendar preheader &#847;&zwnj;&nbsp;&#847;&zwnj;&nbsp;
            </div>
            <span style="font-size:0px;">Zero font tracker text</span>
            <xml><o:OfficeDocumentSettings><o:PixelsPerInch>96</o:PixelsPerInch></o:OfficeDocumentSettings></xml>
            <!--[if mso]><table><tr><td>OUTLOOK CONDITIONAL NOISE</td></tr></table><![endif]-->
            <script type="application/ld+json">{"@type":"Event","name":"Design Sync"}</script>
            <table cellspacing="0" cellpadding="8" border="0" style="width:100%;border:1px solid #dadce0;border-radius:8px;background-color:#ffffff;">
                <tr>
                    <td>
                        <h2>Design Sync</h2>
                        <table cellpadding="4" cellspacing="0" border="0">
                            <tr>
                                <td><strong>When</strong></td>
                                <td><div>Fri Dec 25, 2026 2:00pm – 3:00pm (KST)</div></td>
                            </tr>
                            <tr>
                                <td><strong>Where</strong></td>
                                <td><a href="https://meet.google.com/abc-defg-hij">Join with Google Meet</a></td>
                            </tr>
                            <tr>
                                <td><strong>Who</strong></td>
                                <td><ul><li>alice@example.com - organizer</li><li>user@example.com</li></ul></td>
                            </tr>
                            <tr>
                                <td><strong>Going?</strong></td>
                                <td>
                                    <a class="gcal-btn" href="https://calendar.google.com/calendar/event?action=RESPOND&amp;rst=1">Yes</a>
                                    <a class="gcal-btn" href="https://calendar.google.com/calendar/event?action=RESPOND&amp;rst=3">Maybe</a>
                                    <a class="gcal-btn" href="https://calendar.google.com/calendar/event?action=RESPOND&amp;rst=2">No</a>
                                </td>
                            </tr>
                        </table>
                    </td>
                </tr>
            </table>
        </body>
        </html>
    "#;
    let banner = CalendarInviteBanner {
        ical_uid: "gcal-design-sync@google.com".to_string(),
        summary: "Design Sync".to_string(),
        start_utc: Utc.with_ymd_and_hms(2026, 12, 25, 5, 0, 0).unwrap(),
        end_utc: Utc.with_ymd_and_hms(2026, 12, 25, 6, 0, 0).unwrap(),
        location: Some("Google Meet".to_string()),
        conference_url: Some("https://meet.google.com/abc-defg-hij".to_string()),
        organizer: Some(EmailAddress::new(Some("Alice"), "alice@example.com")),
        method: ItipMethod::Request,
        self_rsvp: Some(RsvpStatus::NeedsAction),
    };

    let ast = build_email_ast(&EmailBodyInput {
        html: Some(html),
        plain_text: None,
        known_cids: &BTreeSet::new(),
        calendar_banner: Some(banner),
    });

    assert!(ast.calendar_banner.is_some());
    assert!(
        ast.requires_webview_fallback,
        "Google Calendar RSVP layout table must opt into high-fidelity HTML view"
    );
    assert!(
        ast.fallback_reasons
            .contains(&WebViewFallbackReason::MultiColumnLayoutTable)
    );
    for leaked in [
        "Hidden calendar preheader",
        "Zero font tracker text",
        "PixelsPerInch",
        "OUTLOOK CONDITIONAL NOISE",
        "application/ld+json",
        ".gcal-btn",
        "\u{034f}",
        "\u{200c}",
    ] {
        assert!(!ast.novel_snippet.contains(leaked), "leaked {leaked:?}");
        assert!(!ast.plain_search_text.contains(leaked), "leaked {leaked:?}");
    }

    let mut links = Vec::new();
    for block in &ast.blocks {
        if let EmailBlock::Paragraph { spans } = block {
            for span in spans {
                if let InlineSpan::Link { text, href, .. } = span {
                    links.push((text.as_str(), href.as_str()));
                }
            }
        }
    }
    assert!(
        links
            .iter()
            .any(|(text, href)| *text == "Yes" && href.contains("rst=1")),
        "RSVP links must survive native AST extraction: {links:?}"
    );
    assert!(
        links
            .iter()
            .any(|(text, href)| text.contains("Google Meet") && href.contains("meet.google.com")),
        "Meet link must survive native AST extraction: {links:?}"
    );

    let original = OriginalHtml::read(html);
    assert!(original.body.contains("<table"));
    assert!(original.body.contains("border:1px solid #dadce0"));
    assert!(original.body.contains("calendar.google.com/calendar/event"));
    assert!(!original.body.contains("<script"));
    assert!(!original.body.contains("PixelsPerInch"));
    assert!(original.styles_colors);
}

#[test]
fn multibyte_utf8_style_with_important_does_not_panic() {
    let html = r#"<a href="https://example.com" style="font-family:굴림,Gulim !important;color:굴림;background:#fff;padding:8px">안녕하세요</a>"#;
    let ast = build_email_ast(&EmailBodyInput {
        html: Some(html),
        plain_text: None,
        known_cids: &BTreeSet::new(),
        calendar_banner: None,
    });
    assert!(ast.plain_search_text.contains("안녕하세요"));
}

#[test]
fn pathological_hr_quote_and_oversized_inline_css_stay_bounded_and_fast() {
    let repeated_hr = "<hr>".repeat(25_000);
    let html = format!("<div class=\"gmail_quote\">{repeated_hr}<p>Quoted line</p></div>");
    let start = std::time::Instant::now();
    let ast = build_email_ast(&EmailBodyInput {
        html: Some(&html),
        plain_text: None,
        known_cids: &BTreeSet::new(),
        calendar_banner: None,
    });
    assert!(
        start.elapsed() < std::time::Duration::from_secs(2),
        "repeated <hr> inside quote took {:?}",
        start.elapsed()
    );
    assert!(ast.plain_search_text.contains("Quoted line"));

    let huge_css = format!(
        "<style>{}</style><p>Body</p>",
        ".a{color:#111}".repeat(60_000)
    );
    let original = OriginalHtml::read(&huge_css);
    assert!(original.css.len() <= 512 * 1024 + 64);
    assert!(original.body.contains("Body"));
}

#[test]
fn bare_ampersand_flood_512kb_finishes_in_linear_time() {
    let flood = "&".repeat(512 * 1024);

    let t0 = std::time::Instant::now();
    let ast = build_email_ast(&EmailBodyInput {
        html: Some(&flood),
        plain_text: None,
        known_cids: &BTreeSet::new(),
        calendar_banner: None,
    });
    let ast_elapsed = t0.elapsed();

    let t1 = std::time::Instant::now();
    let original = OriginalHtml::read(&flood);
    let original_elapsed = t1.elapsed();

    assert!(
        ast_elapsed < std::time::Duration::from_millis(500),
        "build_email_ast on 512 KB bare '&' took {ast_elapsed:?}"
    );
    assert!(
        original_elapsed < std::time::Duration::from_millis(500),
        "OriginalHtml::read on 512 KB bare '&' took {original_elapsed:?}"
    );
    assert!(!ast.plain_search_text.is_empty());
    assert!(!original.body.is_empty());
}
