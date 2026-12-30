use std::io::Write;

use flate2::Compression;
use flate2::write::{DeflateEncoder, ZlibEncoder};
use pigeon_core::attachment_text::{
    AttachmentExtractionKind, ImageDimensions, MAX_ATTACHMENT_RAW_BYTES, extract_attachment_text,
    paginate_extracted_text,
};

fn build_zip(entries: &[(&str, &[u8], bool)]) -> Vec<u8> {
    let mut archive = Vec::new();
    let mut central_directory = Vec::new();

    for &(name, data, compress) in entries {
        let local_header_offset = archive.len() as u32;
        let name_bytes = name.as_bytes();
        let (method, payload): (u16, Vec<u8>) = if compress {
            let mut encoder = DeflateEncoder::new(Vec::new(), Compression::default());
            encoder.write_all(data).expect("deflate write");
            (8, encoder.finish().expect("deflate finish"))
        } else {
            (0, data.to_vec())
        };

        archive.extend_from_slice(&0x0403_4b50u32.to_le_bytes());
        archive.extend_from_slice(&20u16.to_le_bytes());
        archive.extend_from_slice(&0u16.to_le_bytes());
        archive.extend_from_slice(&method.to_le_bytes());
        archive.extend_from_slice(&0u16.to_le_bytes());
        archive.extend_from_slice(&0u16.to_le_bytes());
        archive.extend_from_slice(&0u32.to_le_bytes());
        archive.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        archive.extend_from_slice(&(data.len() as u32).to_le_bytes());
        archive.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
        archive.extend_from_slice(&0u16.to_le_bytes());
        archive.extend_from_slice(name_bytes);
        archive.extend_from_slice(&payload);

        central_directory.extend_from_slice(&0x0201_4b50u32.to_le_bytes());
        central_directory.extend_from_slice(&20u16.to_le_bytes());
        central_directory.extend_from_slice(&20u16.to_le_bytes());
        central_directory.extend_from_slice(&0u16.to_le_bytes());
        central_directory.extend_from_slice(&method.to_le_bytes());
        central_directory.extend_from_slice(&0u16.to_le_bytes());
        central_directory.extend_from_slice(&0u16.to_le_bytes());
        central_directory.extend_from_slice(&0u32.to_le_bytes());
        central_directory.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        central_directory.extend_from_slice(&(data.len() as u32).to_le_bytes());
        central_directory.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
        central_directory.extend_from_slice(&0u16.to_le_bytes());
        central_directory.extend_from_slice(&0u16.to_le_bytes());
        central_directory.extend_from_slice(&0u16.to_le_bytes());
        central_directory.extend_from_slice(&0u16.to_le_bytes());
        central_directory.extend_from_slice(&0u32.to_le_bytes());
        central_directory.extend_from_slice(&local_header_offset.to_le_bytes());
        central_directory.extend_from_slice(name_bytes);
    }

    let central_dir_offset = archive.len() as u32;
    let central_dir_size = central_directory.len() as u32;
    archive.extend_from_slice(&central_directory);

    archive.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
    archive.extend_from_slice(&0u16.to_le_bytes());
    archive.extend_from_slice(&0u16.to_le_bytes());
    archive.extend_from_slice(&(entries.len() as u16).to_le_bytes());
    archive.extend_from_slice(&(entries.len() as u16).to_le_bytes());
    archive.extend_from_slice(&central_dir_size.to_le_bytes());
    archive.extend_from_slice(&central_dir_offset.to_le_bytes());
    archive.extend_from_slice(&0u16.to_le_bytes());
    archive
}

fn build_flate_pdf(content_stream: &[u8]) -> Vec<u8> {
    let mut encoder = ZlibEncoder::new(Vec::new(), Compression::default());
    encoder.write_all(content_stream).expect("zlib write");
    let compressed = encoder.finish().expect("zlib finish");

    let mut pdf = Vec::new();
    pdf.extend_from_slice(b"%PDF-1.4\n1 0 obj\n<< /Length ");
    pdf.extend_from_slice(compressed.len().to_string().as_bytes());
    pdf.extend_from_slice(b" /Filter /FlateDecode >>\nstream\n");
    pdf.extend_from_slice(&compressed);
    pdf.extend_from_slice(b"\nendstream\nendobj\n%%EOF\n");
    pdf
}

#[test]
fn extracts_plain_text_csv_json_and_utf16_bom() {
    let csv = extract_attachment_text("budget.csv", "text/csv", b"item,amount\nCloud,4200\n")
        .expect("csv");
    assert_eq!(csv.kind, AttachmentExtractionKind::PlainText);
    assert!(csv.text.as_deref().unwrap_or("").contains("Cloud,4200"));

    let json_doc = extract_attachment_text(
        "config.json",
        "application/json",
        br#"{"owner":"Minji","quarter":"Q3"}"#,
    )
    .expect("json");
    assert_eq!(json_doc.kind, AttachmentExtractionKind::PlainText);
    assert!(json_doc.text.as_deref().unwrap_or("").contains("Minji"));

    let mut utf16_le = vec![0xFF, 0xFE];
    for unit in "안녕 Pigeon".encode_utf16() {
        utf16_le.extend_from_slice(&unit.to_le_bytes());
    }
    let decoded = extract_attachment_text("notes.txt", "text/plain", &utf16_le).expect("utf16 le");
    assert_eq!(decoded.kind, AttachmentExtractionKind::PlainText);
    assert_eq!(decoded.text.as_deref(), Some("안녕 Pigeon"));
}

#[test]
fn extracts_html_via_core_plain_text_converter() {
    let html = b"<html><head><style>body{color:red}</style></head><body><h1>Q3 Report</h1><p>Revenue grew <b>22%</b>.</p><script>alert(1)</script></body></html>";
    let extracted = extract_attachment_text("report.html", "text/html", html).expect("html");
    assert_eq!(extracted.kind, AttachmentExtractionKind::Html);
    let text = extracted.text.expect("html text");
    assert!(text.contains("Q3 Report"));
    assert!(text.contains("Revenue grew 22%"));
    assert!(!text.contains("alert(1)"));
}

#[test]
fn extracts_ics_calendar_and_nested_eml_attachments() {
    let ics = concat!(
        "BEGIN:VCALENDAR\r\n",
        "VERSION:2.0\r\n",
        "METHOD:REQUEST\r\n",
        "BEGIN:VEVENT\r\n",
        "UID:evt-9001@example.com\r\n",
        "DTSTAMP:20260601T080000Z\r\n",
        "DTSTART:20260610T090000Z\r\n",
        "DTEND:20260610T100000Z\r\n",
        "SUMMARY:Architecture Sync\r\n",
        "LOCATION:Room 4B\r\n",
        "DESCRIPTION:Review attachment reader design.\r\n",
        "END:VEVENT\r\n",
        "END:VCALENDAR\r\n"
    );
    let cal = extract_attachment_text("invite.ics", "text/calendar", ics.as_bytes()).expect("ics");
    assert_eq!(cal.kind, AttachmentExtractionKind::Calendar);
    let cal_text = cal.text.expect("ics text");
    assert!(cal_text.contains("Architecture Sync"));
    assert!(cal_text.contains("Room 4B"));
    assert!(cal_text.contains("Review attachment reader design."));

    let eml = concat!(
        "From: Jisoo <jisoo@example.com>\r\n",
        "To: Me <me@example.com>\r\n",
        "Subject: Forwarded Contract\r\n",
        "Date: Mon, 01 Jun 2026 09:00:00 +0000\r\n",
        "Content-Type: text/plain; charset=utf-8\r\n",
        "\r\n",
        "Please sign section 4 before Friday.\r\n"
    );
    let nested =
        extract_attachment_text("forwarded.eml", "message/rfc822", eml.as_bytes()).expect("eml");
    assert_eq!(nested.kind, AttachmentExtractionKind::Email);
    let eml_text = nested.text.expect("eml text");
    assert!(eml_text.contains("Forwarded Contract"));
    assert!(eml_text.contains("jisoo@example.com"));
    assert!(eml_text.contains("Please sign section 4 before Friday."));
}

#[test]
fn extracts_docx_xlsx_and_pptx_openxml_documents() {
    let docx_xml = br#"<?xml version="1.0" encoding="UTF-8"?>
<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main">
  <w:body>
    <w:p><w:r><w:t>Master Services Agreement</w:t></w:r></w:p>
    <w:p><w:r><w:t>Renewal date: 2026-09-30</w:t></w:r></w:p>
  </w:body>
</w:document>"#;
    let docx = build_zip(&[("word/document.xml", docx_xml, true)]);
    let extracted_docx = extract_attachment_text(
        "contract.docx",
        "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
        &docx,
    )
    .expect("docx");
    assert_eq!(extracted_docx.kind, AttachmentExtractionKind::Docx);
    let docx_text = extracted_docx.text.expect("docx text");
    assert!(docx_text.contains("Master Services Agreement"));
    assert!(docx_text.contains("Renewal date: 2026-09-30"));

    let shared_strings = br#"<?xml version="1.0" encoding="UTF-8"?>
<sst xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">
  <si><t>Department</t></si>
  <si><t>Engineering</t></si>
</sst>"#;
    let workbook = br#"<?xml version="1.0" encoding="UTF-8"?>
<workbook xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">
  <sheets><sheet name="Q3 Budget" sheetId="1"/></sheets>
</workbook>"#;
    let sheet1 = br#"<?xml version="1.0" encoding="UTF-8"?>
<worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">
  <sheetData>
    <row r="1"><c r="A1" t="s"><v>0</v></c><c r="B1" t="inlineStr"><is><t>Spend</t></is></c></row>
    <row r="2"><c r="A2" t="s"><v>1</v></c><c r="B2"><v>125000</v></c></row>
  </sheetData>
</worksheet>"#;
    let xlsx = build_zip(&[
        ("xl/sharedStrings.xml", shared_strings, true),
        ("xl/workbook.xml", workbook, true),
        ("xl/worksheets/sheet1.xml", sheet1, true),
    ]);
    let extracted_xlsx = extract_attachment_text(
        "budget.xlsx",
        "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
        &xlsx,
    )
    .expect("xlsx");
    assert_eq!(extracted_xlsx.kind, AttachmentExtractionKind::Xlsx);
    let xlsx_text = extracted_xlsx.text.expect("xlsx text");
    assert!(xlsx_text.contains("Q3 Budget"));
    assert!(xlsx_text.contains("Department"));
    assert!(xlsx_text.contains("Engineering"));
    assert!(xlsx_text.contains("125000"));

    let slide1 = br#"<?xml version="1.0" encoding="UTF-8"?>
<p:sld xmlns:p="http://schemas.openxmlformats.org/presentationml/2006/main" xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main">
  <p:cSld><p:spTree><p:sp><p:txBody>
    <a:p><a:r><a:t>Q3 Launch Deck</a:t></a:r></a:p>
    <a:p><a:r><a:t>Target: July 15</a:t></a:r></a:p>
  </p:txBody></p:sp></p:spTree></p:cSld>
</p:sld>"#;
    let pptx = build_zip(&[("ppt/slides/slide1.xml", slide1, true)]);
    let extracted_pptx = extract_attachment_text(
        "deck.pptx",
        "application/vnd.openxmlformats-officedocument.presentationml.presentation",
        &pptx,
    )
    .expect("pptx");
    assert_eq!(extracted_pptx.kind, AttachmentExtractionKind::Pptx);
    let pptx_text = extracted_pptx.text.expect("pptx text");
    assert!(pptx_text.contains("Q3 Launch Deck"));
    assert!(pptx_text.contains("Target: July 15"));
}

#[test]
fn extracts_flate_pdf_text_and_reports_scanned_pdf() {
    let stream = b"BT\n/F1 12 Tf\n72 720 Td\n(Invoice #2026-88) Tj\nT*\n[(Total: ) -10 ($4,500.00)] TJ\nET\n";
    let pdf = build_flate_pdf(stream);
    let extracted = extract_attachment_text("invoice.pdf", "application/pdf", &pdf).expect("pdf");
    assert_eq!(extracted.kind, AttachmentExtractionKind::Pdf);
    let text = extracted.text.expect("pdf text");
    assert!(text.contains("Invoice #2026-88"));
    assert!(text.contains("Total: $4,500.00"));

    let scanned = b"%PDF-1.4\n1 0 obj\n<< /Type /XObject /Subtype /Image /Width 100 /Height 100 >>\nendobj\n%%EOF\n";
    let scanned_res =
        extract_attachment_text("scan.pdf", "application/pdf", scanned).expect("scanned pdf");
    assert_eq!(scanned_res.kind, AttachmentExtractionKind::Pdf);
    assert!(scanned_res.text.is_none());
    assert!(
        scanned_res
            .note
            .as_deref()
            .is_some_and(|n| n.to_ascii_lowercase().contains("scanned"))
    );
}

#[test]
fn rejects_oversized_files_and_zip_or_deflate_bombs() {
    let oversized = vec![b'A'; MAX_ATTACHMENT_RAW_BYTES + 1];
    let err = extract_attachment_text("huge.txt", "text/plain", &oversized)
        .expect_err("files above 25 MiB must be rejected");
    assert!(err.contains("25 MiB") || err.contains("size limit"));

    let huge_zeros = vec![b' '; 34 * 1024 * 1024];
    let zip_bomb = build_zip(&[("word/document.xml", &huge_zeros, true)]);
    assert!(
        zip_bomb.len() < 256 * 1024,
        "compressed zip bomb fixture should be tiny"
    );
    let zip_err = extract_attachment_text(
        "bomb.docx",
        "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
        &zip_bomb,
    )
    .expect_err("zip bomb exceeding 32 MiB decompressed must be rejected");
    assert!(zip_err.to_ascii_lowercase().contains("limit") || zip_err.contains("32 MiB"));

    let pdf_bomb = build_flate_pdf(&huge_zeros);
    assert!(pdf_bomb.len() < 256 * 1024);
    let pdf_err = extract_attachment_text("bomb.pdf", "application/pdf", &pdf_bomb)
        .expect_err("deflate bomb in PDF stream must be rejected");
    assert!(pdf_err.to_ascii_lowercase().contains("limit") || pdf_err.contains("MiB"));
}

#[test]
fn extracts_image_dimensions_and_reports_unsupported_binary() {
    let mut png = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
    png.extend_from_slice(&13u32.to_be_bytes());
    png.extend_from_slice(b"IHDR");
    png.extend_from_slice(&640u32.to_be_bytes());
    png.extend_from_slice(&480u32.to_be_bytes());
    png.extend_from_slice(&[8, 6, 0, 0, 0]);
    let img = extract_attachment_text("diagram.png", "image/png", &png).expect("png");
    assert_eq!(img.kind, AttachmentExtractionKind::Image);
    assert!(img.text.is_none());
    assert_eq!(
        img.image_dimensions,
        Some(ImageDimensions {
            width: 640,
            height: 480,
        })
    );

    let bin = extract_attachment_text(
        "archive.bin",
        "application/octet-stream",
        &[0x00, 0x01, 0xFF, 0xFE, 0x10],
    )
    .expect("binary");
    assert_eq!(bin.kind, AttachmentExtractionKind::UnsupportedBinary);
    assert!(bin.text.is_none());
    assert!(bin.note.is_some());
}

#[test]
fn paginates_multibyte_cjk_and_emoji_text_on_char_boundaries() {
    let text = "한글테스트🚀🎉가나다라마바사";
    let page1 = paginate_extracted_text(text, 0, 6);
    assert_eq!(page1.slice, "한글테스트🚀");
    assert_eq!(page1.offset_chars, 0);
    assert_eq!(page1.returned_chars, 6);
    assert_eq!(page1.total_chars, 14);
    assert!(page1.has_more);
    assert_eq!(page1.next_offset_chars, Some(6));

    let page2 = paginate_extracted_text(text, 6, 6);
    assert_eq!(page2.slice, "🎉가나다라마");
    assert!(page2.has_more);
    assert_eq!(page2.next_offset_chars, Some(12));

    let page3 = paginate_extracted_text(text, 12, 6);
    assert_eq!(page3.slice, "바사");
    assert!(!page3.has_more);
    assert_eq!(page3.next_offset_chars, None);

    let past_end = paginate_extracted_text(text, 999, 6);
    assert_eq!(past_end.slice, "");
    assert!(!past_end.has_more);
    assert_eq!(past_end.next_offset_chars, None);
}
