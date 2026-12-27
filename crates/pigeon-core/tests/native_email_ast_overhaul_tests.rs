use std::collections::BTreeSet;

use pigeon_core::email_ast::{
    EmailBlock, EmailBodyInput, ImageSource, InlineSpan, InlineStyle, build_email_ast,
};

fn paragraph_text(spans: &[InlineSpan]) -> String {
    let mut out = String::new();
    for span in spans {
        match span {
            InlineSpan::Text { text, .. }
            | InlineSpan::Link { text, .. }
            | InlineSpan::Code { text } => out.push_str(text),
        }
    }
    out
}

#[test]
fn google_calendar_invitation_and_rsvp_renders_natively_without_url_dumps() {
    let long_token = "a".repeat(380);
    let long_calendar_url =
        format!("https://calendar.google.com/calendar/event?action=VIEW&eid={long_token}");
    let long_tracker_url =
        format!("https://calendar.google.com/calendar/event?action=TRACK&eid={long_token}");

    let html = format!(
        r#"
        <!doctype html>
        <html>
        <head>
            <title>Invitation: Q1 Architecture Review</title>
            <style>.meta {{ color: #5f6368; }}</style>
        </head>
        <body>
            <div style="display:none;max-height:0;max-width:0;overflow:hidden;font-size:1px;color:transparent">
                Hidden Google Calendar preheader &#847;&zwnj;&nbsp;&#847;&zwnj;&nbsp;
            </div>
            <div itemscope itemtype="http://schema.org/Event">
                <meta itemprop="name" content="Q1 Architecture Review">
                <link itemprop="url" href="{long_calendar_url}">
            </div>
            <table role="presentation" width="100%" cellspacing="0" cellpadding="0">
                <tr>
                    <td width="16">&nbsp;</td>
                    <td>
                        <a href="{long_calendar_url}"><img src="https://ssl.gstatic.com/calendar/images/icon.png" alt="" width="24" height="24"></a>
                        <a href="{long_tracker_url}"></a>
                        <h2>Q1 Architecture Review</h2>
                        <table role="presentation" cellspacing="0" cellpadding="0">
                            <tr>
                                <td style="border: 1px solid #dadce0; border-radius: 16px; padding: 6px 16px;">
                                    <a href="https://calendar.google.com/calendar/event?action=RESPOND&amp;rst=1">Yes</a>
                                </td>
                                <td width="8">&nbsp;</td>
                                <td style="border: 1px solid #dadce0; border-radius: 16px; padding: 6px 16px;">
                                    <a href="https://calendar.google.com/calendar/event?action=RESPOND&amp;rst=3">Maybe</a>
                                </td>
                                <td width="8">&nbsp;</td>
                                <td style="border: 1px solid #dadce0; border-radius: 16px; padding: 6px 16px;">
                                    <a href="https://calendar.google.com/calendar/event?action=RESPOND&amp;rst=2">No</a>
                                </td>
                            </tr>
                        </table>
                        <table role="presentation" cellspacing="0" cellpadding="4">
                            <tr>
                                <td><strong>When</strong></td>
                                <td width="12">&nbsp;</td>
                                <td>
                                    <div>Thu Dec 25, 2026</div>
                                    <div>10:00am – 11:00am (KST)</div>
                                </td>
                            </tr>
                            <tr>
                                <td><strong>Where</strong></td>
                                <td width="12">&nbsp;</td>
                                <td>
                                    Seoul Office, 12F<br>
                                    <a href="https://maps.google.com/?q=Seoul+Office">View map</a>
                                </td>
                            </tr>
                            <tr>
                                <td><strong>Joining info</strong></td>
                                <td width="12">&nbsp;</td>
                                <td>
                                    <img src="https://fonts.gstatic.com/s/i/meet.png" style="width:20px;height:20px;" alt="">
                                    <a href="https://meet.google.com/abc-defg-hij">meet.google.com/abc-defg-hij</a>
                                </td>
                            </tr>
                            <tr>
                                <td><strong>Guests</strong></td>
                                <td width="12">&nbsp;</td>
                                <td>
                                    <ul>
                                        <li><a href="mailto:organizer@example.com">organizer@example.com</a> - organizer</li>
                                        <li><a href="mailto:guest@example.com">guest@example.com</a></li>
                                    </ul>
                                </td>
                            </tr>
                            <tr>
                                <td><strong>Organizer</strong></td>
                                <td width="12">&nbsp;</td>
                                <td><div><a href="mailto:organizer@example.com">Alice Chen</a></div></td>
                            </tr>
                        </table>
                        <p>
                            <a href="https://calendar.google.com/calendar/event?action=VIEW&amp;eid=short"><img src="https://ssl.gstatic.com/gcal.png" alt="View on Google Calendar" width="16" height="16"></a>
                            ·
                            <a href="https://calendar.google.com/calendar/r" aria-label="Open Calendar"></a>
                        </p>
                    </td>
                    <td width="16">&nbsp;</td>
                </tr>
            </table>
        </body>
        </html>
        "#
    );

    let ast = build_email_ast(&EmailBodyInput {
        html: Some(&html),
        plain_text: None,
        known_cids: &BTreeSet::new(),
        calendar_banner: None,
    });

    assert!(
        !ast.plain_search_text.contains(&long_token),
        "raw 400-char URL must never leak into visible text: {}",
        ast.plain_search_text
    );
    assert!(
        !ast.novel_snippet.contains(&long_token),
        "raw 400-char URL must never leak into snippet: {}",
        ast.novel_snippet
    );
    assert!(
        !ast.blocks
            .iter()
            .any(|b| matches!(b, EmailBlock::Image { .. })),
        "decorative 16-24px calendar/meet icons should not emit blocked image boxes: {:?}",
        ast.blocks
    );

    let action_buttons: Vec<(&str, &str)> = ast
        .blocks
        .iter()
        .filter_map(|b| match b {
            EmailBlock::ActionButton { label, href } => Some((label.as_str(), href.as_str())),
            _ => None,
        })
        .collect();
    assert_eq!(
        action_buttons,
        vec![
            (
                "Yes",
                "https://calendar.google.com/calendar/event?action=RESPOND&rst=1"
            ),
            (
                "Maybe",
                "https://calendar.google.com/calendar/event?action=RESPOND&rst=3"
            ),
            (
                "No",
                "https://calendar.google.com/calendar/event?action=RESPOND&rst=2"
            ),
        ]
    );

    let paragraphs: Vec<&[InlineSpan]> = ast
        .blocks
        .iter()
        .filter_map(|b| match b {
            EmailBlock::Paragraph { spans } => Some(spans.as_slice()),
            _ => None,
        })
        .collect();

    let bold = InlineStyle {
        bold: true,
        ..InlineStyle::default()
    };

    let when_para = paragraphs
        .iter()
        .find(|spans| paragraph_text(spans).starts_with("When:"))
        .expect("When KV paragraph");
    assert_eq!(
        when_para[0],
        InlineSpan::Text {
            text: "When:".to_string(),
            style: bold,
        }
    );
    let when_text = paragraph_text(when_para);
    assert!(
        when_text.contains("Thu Dec 25, 2026\n10:00am – 11:00am (KST)"),
        "sibling divs inside When cell must keep newline without mashing words: {when_text:?}"
    );

    let where_para = paragraphs
        .iter()
        .find(|spans| paragraph_text(spans).starts_with("Where:"))
        .expect("Where KV paragraph");
    assert!(paragraph_text(where_para).contains("Seoul Office, 12F\nView map"));
    assert!(where_para.iter().any(|span| matches!(
        span,
        InlineSpan::Link { text, href, .. }
            if text == "View map" && href == "https://maps.google.com/?q=Seoul+Office"
    )));

    let join_para = paragraphs
        .iter()
        .find(|spans| paragraph_text(spans).starts_with("Joining info:"))
        .expect("Joining info KV paragraph");
    assert!(join_para.iter().any(|span| matches!(
        span,
        InlineSpan::Link { text, href, .. }
            if text == "meet.google.com/abc-defg-hij"
                && href == "https://meet.google.com/abc-defg-hij"
    )));

    let guests_para = paragraphs
        .iter()
        .find(|spans| paragraph_text(spans).starts_with("Guests:"))
        .expect("Guests KV paragraph");
    let guests_text = paragraph_text(guests_para);
    assert!(
        guests_text.contains("Guests:\n• organizer@example.com - organizer\n• guest@example.com"),
        "guests list should stay paired under Guests: with bullets: {guests_text:?}"
    );
    assert!(guests_para.iter().any(|span| matches!(
        span,
        InlineSpan::Link { text, href, .. }
            if text == "organizer@example.com" && href == "mailto:organizer@example.com"
    )));
    assert!(guests_para.iter().any(|span| matches!(
        span,
        InlineSpan::Link { text, href, .. }
            if text == "guest@example.com" && href == "mailto:guest@example.com"
    )));

    let footer_para = paragraphs
        .iter()
        .find(|spans| paragraph_text(spans).contains("View on Google Calendar"))
        .expect("footer link paragraph");
    assert!(footer_para.iter().any(|span| matches!(
        span,
        InlineSpan::Link { text, href, .. }
            if text == "View on Google Calendar"
                && href == "https://calendar.google.com/calendar/event?action=VIEW&eid=short"
    )));
    assert!(footer_para.iter().any(|span| matches!(
        span,
        InlineSpan::Link { text, href, .. }
            if text == "Open Calendar" && href == "https://calendar.google.com/calendar/r"
    )));
}

#[test]
fn transactional_icon_rows_cta_and_three_column_data_table_strip_spacers_and_keep_line_breaks() {
    let html = r#"
        <table>
            <tr>
                <td><img src="https://linear.app/icons/issue.png" width="16" height="16" alt=""></td>
                <td><a href="https://linear.app/acme/issue/ENG-42">ENG-42</a> assigned to you</td>
            </tr>
            <tr>
                <td><img src="https://linear.app/icons/comment.png" width="20" height="20" alt="Comment"></td>
                <td><div>Alice commented:</div><div>Looks ready to merge.</div></td>
            </tr>
        </table>
        <p>
            <a style="display: inline-block; padding: 8px 16px;" href="https://linear.app/acme/issue/ENG-42">Open in Linear</a>
        </p>
        <a href="https://shop.example.com/banner-click"><img src="https://cdn.example.com/hero.jpg" alt="" width="600" height="300"></a>
        <table>
            <thead>
                <tr>
                    <th>&nbsp;</th>
                    <th>Item</th>
                    <th></th>
                    <th>Qty</th>
                    <th>Price</th>
                    <th>&#847;&zwnj;&nbsp;</th>
                </tr>
            </thead>
            <tbody>
                <tr>
                    <td>&nbsp;</td>
                    <td>Pro Plan<br>Annual Seat</td>
                    <td></td>
                    <td>2</td>
                    <td>$240.00</td>
                    <td>&nbsp;</td>
                </tr>
                <tr>
                    <td></td>
                    <td><div>Add-on Storage</div><div>100 GB</div></td>
                    <td>&nbsp;</td>
                    <td>1</td>
                    <td>$30.00</td>
                    <td></td>
                </tr>
            </tbody>
        </table>
    "#;

    let ast = build_email_ast(&EmailBodyInput {
        html: Some(html),
        plain_text: None,
        known_cids: &BTreeSet::new(),
        calendar_banner: None,
    });

    assert!(ast.blocks.iter().any(|b| matches!(
        b,
        EmailBlock::Paragraph { spans }
            if spans.iter().any(|s| matches!(
                s,
                InlineSpan::Link { text, href, .. }
                    if text == "ENG-42" && href == "https://linear.app/acme/issue/ENG-42"
            ))
    )));

    assert!(ast.blocks.iter().any(|b| matches!(
        b,
        EmailBlock::ActionButton { label, href }
            if label == "Open in Linear" && href == "https://linear.app/acme/issue/ENG-42"
    )));

    let images: Vec<_> = ast
        .blocks
        .iter()
        .filter_map(|b| match b {
            EmailBlock::Image {
                source,
                width,
                height,
                ..
            } => Some((source, *width, *height)),
            _ => None,
        })
        .collect();
    assert_eq!(
        images,
        vec![(
            &ImageSource::BlockedRemote {
                url: "https://cdn.example.com/hero.jpg".to_string(),
            },
            Some(600),
            Some(300),
        )],
        "only the 600x300 hero image should remain; 16-20px icon cells must be skipped"
    );
    assert!(
        !ast.plain_search_text.contains("banner-click"),
        "unlabeled linked hero image must not dump its href into visible text"
    );

    let table = ast
        .blocks
        .iter()
        .find_map(|b| match b {
            EmailBlock::SimpleTable { headers, rows } => Some((headers, rows)),
            _ => None,
        })
        .expect("3-column data table must stay SimpleTable");
    assert_eq!(table.0, &vec!["Item", "Qty", "Price"]);
    assert_eq!(
        table.1,
        &vec![
            vec![
                "Pro Plan\nAnnual Seat".to_string(),
                "2".to_string(),
                "$240.00".to_string()
            ],
            vec![
                "Add-on Storage\n100 GB".to_string(),
                "1".to_string(),
                "$30.00".to_string()
            ],
        ]
    );
}
