use std::io::Write;

use flate2::Compression;
use flate2::write::{DeflateEncoder, ZlibEncoder};
use pigeon_core::attachment_text::{
    AttachmentExtractionKind, ImageDimensions, MAX_ATTACHMENT_RAW_BYTES, MAX_OUTPUT_TEXT_BYTES,
    extract_attachment_text, paginate_extracted_text,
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

#[test]
fn bounds_output_text_for_xlsx_shared_string_bomb_and_plain_text() {
    let shared = format!("<sst><si><t>{}</t></si></sst>", "A".repeat(1_000_000));
    let mut sheet = String::from("<worksheet><sheetData>");
    for _ in 0..1_000 {
        sheet.push_str("<row><c t=\"s\"><v>0</v></c></row>");
    }
    sheet.push_str("</sheetData></worksheet>");
    let xlsx_bomb = build_zip(&[
        ("xl/sharedStrings.xml", shared.as_bytes(), true),
        ("xl/worksheets/sheet1.xml", sheet.as_bytes(), true),
    ]);
    assert!(xlsx_bomb.len() < 32 * 1024);

    let extracted = extract_attachment_text(
        "bomb.xlsx",
        "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
        &xlsx_bomb,
    )
    .expect("xlsx bomb returns bounded output");
    assert!(extracted.truncated);
    assert!(extracted.note.is_some());
    let text = extracted.text.expect("non-empty bounded text");
    assert!(text.len() <= MAX_OUTPUT_TEXT_BYTES);
    assert!(text.contains("AAAA"));

    let big_txt = vec![b'x'; MAX_OUTPUT_TEXT_BYTES * 4];
    let plain = extract_attachment_text("big.txt", "text/plain", &big_txt).expect("big txt");
    assert!(plain.truncated);
    assert_eq!(
        plain.text.as_deref().map(str::len),
        Some(MAX_OUTPUT_TEXT_BYTES)
    );
}

#[test]
fn traverses_deeply_nested_docx_paragraphs_linearly_and_bounds_output() {
    let mut xml = String::from("<w:document xmlns:w=\"w\"><w:body>");
    for _ in 0..200 {
        xml.push_str("<w:p>");
    }
    xml.push_str("<w:t>UniqueToken</w:t>");
    for _ in 0..200 {
        xml.push_str("</w:p>");
    }
    xml.push_str("</w:body></w:document>");
    let docx = build_zip(&[("word/document.xml", xml.as_bytes(), true)]);

    let extracted = extract_attachment_text(
        "nested.docx",
        "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
        &docx,
    )
    .expect("nested docx");
    assert!(!extracted.truncated);
    assert_eq!(extracted.text.as_deref(), Some("UniqueToken"));

    let mut deep_xml = String::from("<w:document xmlns:w=\"w\"><w:body>");
    for _ in 0..15_000 {
        deep_xml.push_str("<w:p>");
    }
    deep_xml.push_str("<w:t>DeepLeaf</w:t>");
    for _ in 0..15_000 {
        deep_xml.push_str("</w:p>");
    }
    deep_xml.push_str("</w:body></w:document>");
    let deep_docx = build_zip(&[("word/document.xml", deep_xml.as_bytes(), true)]);
    let deep_res = extract_attachment_text("deep.docx", "", &deep_docx).expect("deep docx");
    assert_eq!(deep_res.text.as_deref(), Some("DeepLeaf"));
}

fn zlib_compress(data: &[u8]) -> Vec<u8> {
    let mut encoder = ZlibEncoder::new(Vec::new(), Compression::default());
    encoder.write_all(data).expect("zlib write");
    encoder.finish().expect("zlib finish")
}

#[test]
fn pdf_isolates_per_font_tounicode_maps_and_skips_oversized_images() {
    let cmap1 = zlib_compress(b"1 beginbfchar\n<01> <0041>\nendbfchar\n");
    let cmap2 = zlib_compress(b"1 beginbfchar\n<01> <0042>\nendbfchar\n");
    let content =
        zlib_compress(b"BT /F1 12 Tf <01> Tj /F2 12 Tf <01> Tj /F3 12 Tf (!\" hello) Tj ET");
    let huge_image = zlib_compress(&vec![0x5Au8; 16 * 1024 * 1024]);

    let mut pdf = Vec::new();
    pdf.extend_from_slice(b"%PDF-1.4\n");
    pdf.extend_from_slice(b"1 0 obj\n<< /Type /Page /Resources 2 0 R /Contents 3 0 R >>\nendobj\n");
    pdf.extend_from_slice(
        b"2 0 obj\n<< /Font << /F1 4 0 R /F2 5 0 R /F3 6 0 R >> /XObject << /Im1 9 0 R >> >>\nendobj\n",
    );
    pdf.extend_from_slice(
        format!(
            "3 0 obj\n<< /Length {} /Filter /FlateDecode >>\nstream\n",
            content.len()
        )
        .as_bytes(),
    );
    pdf.extend_from_slice(&content);
    pdf.extend_from_slice(b"\nendstream\nendobj\n");
    pdf.extend_from_slice(
        b"4 0 obj\n<< /Type /Font /Subtype /TrueType /ToUnicode 7 0 R >>\nendobj\n",
    );
    pdf.extend_from_slice(
        b"5 0 obj\n<< /Type /Font /Subtype /TrueType /ToUnicode 8 0 R >>\nendobj\n",
    );
    pdf.extend_from_slice(
        b"6 0 obj\n<< /Type /Font /Subtype /TrueType /Encoding /MacRomanEncoding >>\nendobj\n",
    );
    pdf.extend_from_slice(
        format!(
            "7 0 obj\n<< /Length {} /Filter /FlateDecode >>\nstream\n",
            cmap1.len()
        )
        .as_bytes(),
    );
    pdf.extend_from_slice(&cmap1);
    pdf.extend_from_slice(b"\nendstream\nendobj\n");
    pdf.extend_from_slice(
        format!(
            "8 0 obj\n<< /Length {} /Filter /FlateDecode >>\nstream\n",
            cmap2.len()
        )
        .as_bytes(),
    );
    pdf.extend_from_slice(&cmap2);
    pdf.extend_from_slice(b"\nendstream\nendobj\n");
    pdf.extend_from_slice(
        format!(
            "9 0 obj\n<< /Type /XObject /Subtype /Image /Width 2880 /Height 1800 /Length {} /Filter /FlateDecode >>\nstream\n",
            huge_image.len()
        )
        .as_bytes(),
    );
    pdf.extend_from_slice(&huge_image);
    pdf.extend_from_slice(b"\nendstream\nendobj\n%%EOF\n");

    let extracted = extract_attachment_text("multi.pdf", "application/pdf", &pdf)
        .expect("multi-font pdf with huge image succeeds");
    assert_eq!(extracted.text.as_deref(), Some("AB!\" hello"));
    assert!(!extracted.truncated);
}

#[test]
fn pdf_handles_bfrange_arrays_overflow_cmap_amplification_and_unmapped_cid() {
    let array_cmap =
        zlib_compress(b"1 beginbfrange\n<01> <03> [<0043> <0041> <0054>]\nendbfrange\n");
    let array_content = zlib_compress(b"BT /F1 12 Tf <010203> Tj ET");
    let mut array_pdf = b"%PDF-1.4\n".to_vec();
    for (num, data) in [(1, &array_cmap), (2, &array_content)] {
        array_pdf.extend_from_slice(
            format!(
                "{num} 0 obj\n<< /Length {} /Filter /FlateDecode >>\nstream\n",
                data.len()
            )
            .as_bytes(),
        );
        array_pdf.extend_from_slice(data);
        array_pdf.extend_from_slice(b"\nendstream\nendobj\n");
    }
    array_pdf.extend_from_slice(b"%%EOF\n");
    let array_res =
        extract_attachment_text("array.pdf", "application/pdf", &array_pdf).expect("array bfrange");
    assert_eq!(array_res.text.as_deref(), Some("CAT"));

    let overflow_cmap = zlib_compress(b"1 beginbfrange\n<01> <05> <FFFFFFFF>\nendbfrange\n");
    let ok_content = zlib_compress(b"BT (Safe) Tj ET");
    let mut overflow_pdf = b"%PDF-1.4\n".to_vec();
    for (num, data) in [(1, &overflow_cmap), (2, &ok_content)] {
        overflow_pdf.extend_from_slice(
            format!(
                "{num} 0 obj\n<< /Length {} /Filter /FlateDecode >>\nstream\n",
                data.len()
            )
            .as_bytes(),
        );
        overflow_pdf.extend_from_slice(data);
        overflow_pdf.extend_from_slice(b"\nendstream\nendobj\n");
    }
    overflow_pdf.extend_from_slice(b"%%EOF\n");
    let overflow_res = extract_attachment_text("overflow.pdf", "application/pdf", &overflow_pdf)
        .expect("overflow cmap must not panic");
    assert_eq!(overflow_res.text.as_deref(), Some("Safe"));

    let amp_cmap = zlib_compress(
        format!(
            "1 beginbfchar\n<01> <{}>\nendbfchar\n",
            "0041".repeat(50_000)
        )
        .as_bytes(),
    );
    let amp_content = zlib_compress(format!("BT <{}> Tj ET", "01".repeat(10_000)).as_bytes());
    let mut amp_pdf = b"%PDF-1.4\n".to_vec();
    for (num, data) in [(1, &amp_cmap), (2, &amp_content)] {
        amp_pdf.extend_from_slice(
            format!(
                "{num} 0 obj\n<< /Length {} /Filter /FlateDecode >>\nstream\n",
                data.len()
            )
            .as_bytes(),
        );
        amp_pdf.extend_from_slice(data);
        amp_pdf.extend_from_slice(b"\nendstream\nendobj\n");
    }
    amp_pdf.extend_from_slice(b"%%EOF\n");
    let amp_res = extract_attachment_text("amp.pdf", "application/pdf", &amp_pdf)
        .expect("cmap amplification bounded");
    assert!(amp_res.truncated);
    assert!(amp_res.text.expect("bounded").len() <= MAX_OUTPUT_TEXT_BYTES);

    let cid_content = zlib_compress(b"BT /C1 12 Tf <048504d805e4> Tj ET");
    let mut cid_pdf = Vec::new();
    cid_pdf.extend_from_slice(b"%PDF-1.4\n");
    cid_pdf.extend_from_slice(
        b"1 0 obj\n<< /Type /Page /Resources << /Font << /C1 2 0 R >> >> /Contents 3 0 R >>\nendobj\n",
    );
    cid_pdf.extend_from_slice(
        b"2 0 obj\n<< /Type /Font /Subtype /Type0 /Encoding /Identity-H >>\nendobj\n",
    );
    cid_pdf.extend_from_slice(
        format!(
            "3 0 obj\n<< /Length {} /Filter /FlateDecode >>\nstream\n",
            cid_content.len()
        )
        .as_bytes(),
    );
    cid_pdf.extend_from_slice(&cid_content);
    cid_pdf.extend_from_slice(b"\nendstream\nendobj\n%%EOF\n");
    let cid_res =
        extract_attachment_text("cid.pdf", "application/pdf", &cid_pdf).expect("unmapped cid");
    assert!(cid_res.text.is_none());
    assert!(
        cid_res
            .note
            .as_deref()
            .is_some_and(|n| n.contains("no extractable text"))
    );
}

#[test]
fn decodes_korean_cp949_euc_kr_text_attachments() {
    let cp949_csv: &[u8] = &[0xc7, 0xd1, 0xb1, 0xdb, 0x2c, 0x31, 0x0a];
    let extracted = extract_attachment_text("korean.csv", "text/csv", cp949_csv).expect("cp949");
    assert_eq!(extracted.kind, AttachmentExtractionKind::PlainText);
    assert_eq!(extracted.text.as_deref(), Some("한글,1\n"));
}

#[test]
fn xlsx_bounds_nested_and_total_shared_strings_and_nested_cells_linearly() {
    let nested_si = format!(
        "<sst>{}<t>{}</t>{}</sst>",
        "<si>".repeat(5_000),
        "A".repeat(262_144),
        "</si>".repeat(5_000)
    );
    let nested_xlsx = build_zip(&[
        ("xl/sharedStrings.xml", nested_si.as_bytes(), true),
        (
            "xl/worksheets/sheet1.xml",
            b"<worksheet><sheetData><row><c t=\"s\"><v>0</v></c></row></sheetData></worksheet>",
            true,
        ),
    ]);
    let nested_res = extract_attachment_text("nested_si.xlsx", "", &nested_xlsx)
        .expect("nested <si> must not amplify memory");
    assert!(nested_res.text.is_none());

    let mut huge_sst = String::from("<sst>");
    let big_entry = "B".repeat(200_000);
    for _ in 0..30 {
        huge_sst.push_str("<si><t>");
        huge_sst.push_str(&big_entry);
        huge_sst.push_str("</t></si>");
    }
    huge_sst.push_str("</sst>");
    let capped_xlsx = build_zip(&[
        ("xl/sharedStrings.xml", huge_sst.as_bytes(), true),
        (
            "xl/worksheets/sheet1.xml",
            b"<worksheet><sheetData><row><c t=\"s\"><v>29</v></c></row></sheetData></worksheet>",
            true,
        ),
    ]);
    let capped_res = extract_attachment_text("capped_sst.xlsx", "", &capped_xlsx)
        .expect("total sharedStrings table cap succeeds cleanly");
    assert!(capped_res.text.is_none());

    let nested_cells = format!(
        "<worksheet><sheetData>{}<is><t>ok</t></is>{}</sheetData></worksheet>",
        "<row><c t=\"inlineStr\">".repeat(4_000),
        "</c></row>".repeat(4_000)
    );
    let cell_xlsx = build_zip(&[("xl/worksheets/sheet1.xml", nested_cells.as_bytes(), true)]);
    let cell_res = extract_attachment_text("nested_cells.xlsx", "", &cell_xlsx)
        .expect("nested <row><c> completes linearly");
    assert!(cell_res.text.is_none());
}

#[test]
fn pdf_unpacks_objstm_deduplicates_incremental_pages_and_refuses_blind_cmap_guessing() {
    let cmap_text = concat!(
        "1 beginbfchar\n<01> <0049>\n<02> <004E>\n<03> <0056>\nendbfchar\n",
        "1 beginbfrange\n<0B> <0D> <D835DEFC>\nendbfrange\n"
    );
    let cmap = zlib_compress(cmap_text.as_bytes());
    let content = zlib_compress(b"BT /F1 12 Tf <010203> Tj <0B0C0D> Tj ET");

    let obj2 = b"<< /Type /Page /Contents 5 0 R /Resources 3 0 R >>";
    let obj3 = b"<< /Font << /F1 4 0 R >> >>";
    let obj4 = b"<< /Type /Font /Subtype /Type0 /ToUnicode 6 0 R >>";
    let off2 = 0usize;
    let off3 = obj2.len() + 1;
    let off4 = off3 + obj3.len() + 1;
    let header = format!("2 {off2} 3 {off3} 4 {off4}\n");
    let first = header.len();
    let mut objstm_plain = header.into_bytes();
    objstm_plain.extend_from_slice(obj2);
    objstm_plain.push(b'\n');
    objstm_plain.extend_from_slice(obj3);
    objstm_plain.push(b'\n');
    objstm_plain.extend_from_slice(obj4);
    let objstm_compressed = zlib_compress(&objstm_plain);

    let mut objstm_pdf = b"%PDF-1.5\n".to_vec();
    objstm_pdf.extend_from_slice(
        format!(
            "1 0 obj\n<< /Type /ObjStm /N 3 /First {first} /Length {} /Filter /FlateDecode >>\nstream\n",
            objstm_compressed.len()
        )
        .as_bytes(),
    );
    objstm_pdf.extend_from_slice(&objstm_compressed);
    objstm_pdf.extend_from_slice(b"\nendstream\nendobj\n");
    for (num, data) in [(5, &content), (6, &cmap)] {
        objstm_pdf.extend_from_slice(
            format!(
                "{num} 0 obj\n<< /Length {} /Filter /FlateDecode >>\nstream\n",
                data.len()
            )
            .as_bytes(),
        );
        objstm_pdf.extend_from_slice(data);
        objstm_pdf.extend_from_slice(b"\nendstream\nendobj\n");
    }
    objstm_pdf.extend_from_slice(b"%%EOF\n");

    let objstm_res = extract_attachment_text("modern.pdf", "application/pdf", &objstm_pdf)
        .expect("ObjStm PDF extracts cleanly");
    assert_eq!(objstm_res.note, None);
    assert_eq!(
        objstm_res.text.as_deref(),
        Some("INV\u{1D6FC}\u{1D6FD}\u{1D6FE}")
    );

    let v1_stream = zlib_compress(b"BT (Old Draft) Tj ET");
    let v2_stream = zlib_compress(b"BT (Final Signed) Tj ET");
    let mut inc_pdf = b"%PDF-1.4\n".to_vec();
    inc_pdf.extend_from_slice(b"1 0 obj\n<< /Type /Page /Contents 2 0 R >>\nendobj\n");
    inc_pdf.extend_from_slice(
        format!(
            "2 0 obj\n<< /Length {} /Filter /FlateDecode >>\nstream\n",
            v1_stream.len()
        )
        .as_bytes(),
    );
    inc_pdf.extend_from_slice(&v1_stream);
    inc_pdf.extend_from_slice(b"\nendstream\nendobj\n");
    inc_pdf.extend_from_slice(b"1 0 obj\n<< /Type /Page /Contents 3 0 R >>\nendobj\n");
    inc_pdf.extend_from_slice(
        format!(
            "3 0 obj\n<< /Length {} /Filter /FlateDecode >>\nstream\n",
            v2_stream.len()
        )
        .as_bytes(),
    );
    inc_pdf.extend_from_slice(&v2_stream);
    inc_pdf.extend_from_slice(b"\nendstream\nendobj\n%%EOF\n");

    let inc_res = extract_attachment_text("incremental.pdf", "application/pdf", &inc_pdf)
        .expect("incremental PDF extracts");
    assert_eq!(inc_res.text.as_deref(), Some("Final Signed"));

    let cmap_a = zlib_compress(b"1 beginbfchar\n<01> <0041>\nendbfchar\n");
    let cmap_b = zlib_compress(b"1 beginbfchar\n<01> <2207>\nendbfchar\n");
    let ambig_content = zlib_compress(b"BT /F2 12 Tf <01> Tj /F1 12 Tf <01> Tj ET");
    let mut ambig_pdf = b"%PDF-1.4\n".to_vec();
    for (num, data) in [(1, &cmap_a), (2, &cmap_b), (3, &ambig_content)] {
        ambig_pdf.extend_from_slice(
            format!(
                "{num} 0 obj\n<< /Length {} /Filter /FlateDecode >>\nstream\n",
                data.len()
            )
            .as_bytes(),
        );
        ambig_pdf.extend_from_slice(data);
        ambig_pdf.extend_from_slice(b"\nendstream\nendobj\n");
    }
    ambig_pdf.extend_from_slice(b"%%EOF\n");

    let ambig_res = extract_attachment_text("ambig.pdf", "application/pdf", &ambig_pdf)
        .expect("ambiguous multi-cmap fallback must not guess");
    assert!(ambig_res.text.is_none());
    assert!(
        ambig_res
            .note
            .as_deref()
            .is_some_and(|n| n.contains("Unicode map"))
    );
}

#[test]
fn pdf_shares_cmaps_across_fonts_and_scans_many_non_stream_objects_linearly() {
    let mut cmap_src = String::from("1000 beginbfchar\n");
    for i in 0..1_000u32 {
        cmap_src.push_str(&format!("<{i:04X}> <0041>\n"));
    }
    cmap_src.push_str("endbfchar\n");
    let cmap = zlib_compress(cmap_src.as_bytes());
    let content = zlib_compress(b"BT /F0 12 Tf <0001> Tj ET");

    let fonts: String = (0..300).map(|i| format!("/F{i} 4 0 R ")).collect();
    let mut shared_pdf = b"%PDF-1.4\n".to_vec();
    shared_pdf.extend_from_slice(
        b"4 0 obj\n<< /Type /Font /Subtype /Type0 /Encoding /Identity-H /ToUnicode 6 0 R >>\nendobj\n",
    );
    shared_pdf.extend_from_slice(format!("7 0 obj\n<< /Font << {fonts}>> >>\nendobj\n").as_bytes());
    for (num, data) in [(5, &content), (6, &cmap)] {
        shared_pdf.extend_from_slice(
            format!(
                "{num} 0 obj\n<< /Length {} /Filter /FlateDecode >>\nstream\n",
                data.len()
            )
            .as_bytes(),
        );
        shared_pdf.extend_from_slice(data);
        shared_pdf.extend_from_slice(b"\nendstream\nendobj\n");
    }
    for i in 0..200 {
        let obj_num = 100 + i;
        shared_pdf.extend_from_slice(
            format!(
                "{obj_num} 0 obj\n<< /Type /Page /Contents 5 0 R /Resources 7 0 R >>\nendobj\n"
            )
            .as_bytes(),
        );
    }
    shared_pdf.extend_from_slice(b"%%EOF\n");

    let shared_res = extract_attachment_text("shared_cmap.pdf", "application/pdf", &shared_pdf)
        .expect("shared cmap across 300 fonts and 200 pages succeeds");
    assert!(
        shared_res
            .text
            .as_deref()
            .is_some_and(|t| t.starts_with('A'))
    );

    let mut many_pdf = b"%PDF-1.4\n".to_vec();
    let tiny_content = zlib_compress(b"BT (Linear Scan OK) Tj ET");
    many_pdf.extend_from_slice(b"1 0 obj\n<< /Type /Page /Contents 2 0 R >>\nendobj\n");
    many_pdf.extend_from_slice(
        format!(
            "2 0 obj\n<< /Length {} /Filter /FlateDecode >>\nstream\n",
            tiny_content.len()
        )
        .as_bytes(),
    );
    many_pdf.extend_from_slice(&tiny_content);
    many_pdf.extend_from_slice(b"\nendstream\nendobj\n");
    for i in 10..50_010u32 {
        many_pdf.extend_from_slice(format!("{i} 0 obj\nendobj\n").as_bytes());
    }
    many_pdf.extend_from_slice(b"%%EOF\n");

    let many_res = extract_attachment_text("many_objs.pdf", "application/pdf", &many_pdf)
        .expect("50k non-stream objects extract linearly");
    assert_eq!(many_res.text.as_deref(), Some("Linear Scan OK"));
}

#[test]
fn pdf_avoids_objstm_aliasing_and_quadratic_paths_and_flags_object_cap() {
    use std::time::{Duration, Instant};

    let mut aliased_header = String::with_capacity(65_537 * 10);
    for obj_num in 10..65_547u32 {
        aliased_header.push_str(&format!("{obj_num} 0 "));
    }
    let first = aliased_header.len();
    let mut aliased_plain = aliased_header.into_bytes();
    aliased_plain.extend_from_slice(b"<< /Type /Page /Contents 5 0 R >>");
    aliased_plain.resize(first + 1024 * 1024, b' ');
    let aliased_compressed = zlib_compress(&aliased_plain);
    let page_content = zlib_compress(b"BT (Aliased ObjStm OK) Tj ET");

    let mut aliased_pdf = b"%PDF-1.5\n".to_vec();
    aliased_pdf.extend_from_slice(
        format!(
            "1 0 obj\n<< /Type /ObjStm /N 65537 /First {first} /Length {} /Filter /FlateDecode >>\nstream\n",
            aliased_compressed.len()
        )
        .as_bytes(),
    );
    aliased_pdf.extend_from_slice(&aliased_compressed);
    aliased_pdf.extend_from_slice(b"\nendstream\nendobj\n");
    aliased_pdf.extend_from_slice(
        format!(
            "5 0 obj\n<< /Length {} /Filter /FlateDecode >>\nstream\n",
            page_content.len()
        )
        .as_bytes(),
    );
    aliased_pdf.extend_from_slice(&page_content);
    aliased_pdf.extend_from_slice(b"\nendstream\nendobj\n%%EOF\n");

    let t0 = Instant::now();
    let aliased_res =
        extract_attachment_text("aliased_objstm.pdf", "application/pdf", &aliased_pdf)
            .expect("aliased ObjStm extracts cleanly");
    assert!(
        t0.elapsed() < Duration::from_secs(2),
        "aliased ObjStm took {:?}",
        t0.elapsed()
    );
    assert_eq!(aliased_res.text.as_deref(), Some("Aliased ObjStm OK"));
    assert!(
        aliased_res.truncated,
        "exceeding 65,536 ObjStm entries must mark truncated"
    );
    assert!(
        aliased_res
            .note
            .as_deref()
            .is_some_and(|n| n.contains("65,536")),
        "expected object-cap diagnostic note, got {:?}",
        aliased_res.note
    );

    let mut blank_pdf = b"%PDF-1.4\n".to_vec();
    blank_pdf.resize(blank_pdf.len() + 400 * 1024, b'\n');
    let blank_content = zlib_compress(b"BT (Blank Lines OK) Tj ET");
    blank_pdf.extend_from_slice(b"1 0 obj\n<< /Type /Page /Contents 2 0 R >>\nendobj\n");
    blank_pdf.extend_from_slice(
        format!(
            "2 0 obj\n<< /Length {} /Filter /FlateDecode >>\nstream\n",
            blank_content.len()
        )
        .as_bytes(),
    );
    blank_pdf.extend_from_slice(&blank_content);
    blank_pdf.extend_from_slice(b"\nendstream\nendobj\n%%EOF\n");

    let t1 = Instant::now();
    let blank_res = extract_attachment_text("blank_lines.pdf", "application/pdf", &blank_pdf)
        .expect("400 KiB blank lines extract linearly");
    assert!(
        t1.elapsed() < Duration::from_secs(2),
        "400 KiB blank lines took {:?}",
        t1.elapsed()
    );
    assert_eq!(blank_res.text.as_deref(), Some("Blank Lines OK"));

    let mut missing_endobj_pdf = b"%PDF-1.4\n".to_vec();
    let ok_stream = zlib_compress(b"BT (Missing Endobj OK) Tj ET");
    missing_endobj_pdf.extend_from_slice(b"1 0 obj\n<< /Type /Page /Contents 2 0 R >>\nendobj\n");
    missing_endobj_pdf.extend_from_slice(
        format!(
            "2 0 obj\n<< /Length {} /Filter /FlateDecode >>\nstream\n",
            ok_stream.len()
        )
        .as_bytes(),
    );
    missing_endobj_pdf.extend_from_slice(&ok_stream);
    missing_endobj_pdf.extend_from_slice(b"\nendstream\n");
    for obj_num in 10..20_010u32 {
        missing_endobj_pdf.extend_from_slice(
            format!("{obj_num} 0 obj\n<< /Length 0 >>\nstream\n\nendstream\n").as_bytes(),
        );
    }
    missing_endobj_pdf.extend_from_slice(b"%%EOF\n");

    let t2 = Instant::now();
    let missing_endobj_res =
        extract_attachment_text("missing_endobj.pdf", "application/pdf", &missing_endobj_pdf)
            .expect("20k streams missing endobj extract linearly");
    assert!(
        t2.elapsed() < Duration::from_secs(2),
        "20k missing endobj streams took {:?}",
        t2.elapsed()
    );
    assert_eq!(
        missing_endobj_res.text.as_deref(),
        Some("Missing Endobj OK")
    );

    let xobj_entries: String = (0..100).map(|i| format!("/Im{i} 8 0 R ")).collect();
    let shared_xobj_content = zlib_compress(b"BT (Shared XObj) Tj ET");
    let mut shared_xobj_pdf = b"%PDF-1.4\n".to_vec();
    shared_xobj_pdf.extend_from_slice(
        format!("7 0 obj\n<< /XObject << {xobj_entries}>> >>\nendobj\n").as_bytes(),
    );
    shared_xobj_pdf.extend_from_slice(
        b"8 0 obj\n<< /Type /XObject /Subtype /Image /Length 0 >>\nstream\n\nendstream\nendobj\n",
    );
    shared_xobj_pdf.extend_from_slice(
        format!(
            "5 0 obj\n<< /Length {} /Filter /FlateDecode >>\nstream\n",
            shared_xobj_content.len()
        )
        .as_bytes(),
    );
    shared_xobj_pdf.extend_from_slice(&shared_xobj_content);
    shared_xobj_pdf.extend_from_slice(b"\nendstream\nendobj\n");
    for obj_num in 100..10_100u32 {
        shared_xobj_pdf.extend_from_slice(
            format!(
                "{obj_num} 0 obj\n<< /Type /Page /Contents 5 0 R /Resources 7 0 R >>\nendobj\n"
            )
            .as_bytes(),
        );
    }
    shared_xobj_pdf.extend_from_slice(b"%%EOF\n");

    let t3 = Instant::now();
    let shared_xobj_res =
        extract_attachment_text("shared_xobj.pdf", "application/pdf", &shared_xobj_pdf)
            .expect("10k pages sharing /Resources /XObject extract linearly");
    assert!(
        t3.elapsed() < Duration::from_secs(2),
        "10k shared /XObject pages took {:?}",
        t3.elapsed()
    );
    assert!(
        shared_xobj_res
            .text
            .as_deref()
            .is_some_and(|t| t.starts_with("Shared XObj"))
    );
}

#[test]
fn pdf_contents_array_with_large_whitespace_and_tokens_scans_linearly() {
    use std::time::{Duration, Instant};

    let content = zlib_compress(b"BT (Contents Whitespace OK) Tj ET");
    let mut pdf = b"%PDF-1.4\n1 0 obj\n<< /Type /Page /Contents [".to_vec();
    pdf.resize(pdf.len() + 256 * 1024, b' ');
    pdf.extend_from_slice(b"% comment 99 0 R\n(98 0 R) /Noise 2 0 R");
    pdf.resize(pdf.len() + 256 * 1024, b'\t');
    pdf.extend_from_slice(b"] >>\nendobj\n");
    pdf.extend_from_slice(
        format!(
            "2 0 obj\n<< /Length {} /Filter /FlateDecode >>\nstream\n",
            content.len()
        )
        .as_bytes(),
    );
    pdf.extend_from_slice(&content);
    pdf.extend_from_slice(b"\nendstream\nendobj\n%%EOF\n");

    let t0 = Instant::now();
    let res = extract_attachment_text("contents_ws.pdf", "application/pdf", &pdf)
        .expect("512 KiB whitespace in /Contents array extracts linearly");
    let elapsed = t0.elapsed();
    assert!(
        elapsed < Duration::from_secs(1),
        "512 KiB /Contents whitespace took {elapsed:?}"
    );
    assert_eq!(res.text.as_deref(), Some("Contents Whitespace OK"));
}

#[test]
fn pdf_caches_indirect_subdicts_and_inherited_parent_resources_across_many_pages() {
    use std::time::{Duration, Instant};

    let content = zlib_compress(b"BT /F0 12 Tf (OK) Tj ET");
    let font_entries: String = (0..50).map(|i| format!("/F{i} 4 0 R ")).collect();
    let xobj_entries: String = (0..50).map(|i| format!("/Im{i} 8 0 R ")).collect();

    let mut inline_subdict_pdf = b"%PDF-1.4\n".to_vec();
    inline_subdict_pdf.extend_from_slice(
        b"4 0 obj\n<< /Type /Font /Subtype /Type1 /Encoding /WinAnsiEncoding >>\nendobj\n",
    );
    inline_subdict_pdf
        .extend_from_slice(format!("6 0 obj\n<< {font_entries}>>\nendobj\n").as_bytes());
    inline_subdict_pdf
        .extend_from_slice(format!("7 0 obj\n<< {xobj_entries}>>\nendobj\n").as_bytes());
    inline_subdict_pdf.extend_from_slice(
        b"8 0 obj\n<< /Type /XObject /Subtype /Image /Length 0 >>\nstream\n\nendstream\nendobj\n",
    );
    inline_subdict_pdf.extend_from_slice(
        format!(
            "5 0 obj\n<< /Length {} /Filter /FlateDecode >>\nstream\n",
            content.len()
        )
        .as_bytes(),
    );
    inline_subdict_pdf.extend_from_slice(&content);
    inline_subdict_pdf.extend_from_slice(b"\nendstream\nendobj\n");
    for obj_num in 100..8_100u32 {
        inline_subdict_pdf.extend_from_slice(
            format!(
                "{obj_num} 0 obj\n<< /Type /Page /Contents 5 0 R /Resources << /Font 6 0 R /XObject 7 0 R >> >>\nendobj\n"
            )
            .as_bytes(),
        );
    }
    inline_subdict_pdf.extend_from_slice(b"%%EOF\n");

    let t0 = Instant::now();
    let inline_res =
        extract_attachment_text("inline_subdict.pdf", "application/pdf", &inline_subdict_pdf)
            .expect(
                "8k pages with inline /Resources << /Font 6 0 R /XObject 7 0 R >> extract linearly",
            );
    let elapsed_inline = t0.elapsed();
    assert!(
        elapsed_inline < Duration::from_secs(2),
        "8k inline subdict pages took {elapsed_inline:?}"
    );
    assert!(
        inline_res
            .text
            .as_deref()
            .is_some_and(|t| t.starts_with("OK"))
    );

    let kids: String = (100..8_100u32).map(|n| format!("{n} 0 R ")).collect();
    let mut inherited_pdf = b"%PDF-1.4\n".to_vec();
    inherited_pdf.extend_from_slice(
        format!(
            "2 0 obj\n<< /Type /Pages /Kids [ {kids}] /Count 8000 /Resources << /Font << {font_entries}>> /XObject << {xobj_entries}>> >> >>\nendobj\n"
        )
        .as_bytes(),
    );
    inherited_pdf.extend_from_slice(
        b"4 0 obj\n<< /Type /Font /Subtype /Type1 /Encoding /WinAnsiEncoding >>\nendobj\n",
    );
    inherited_pdf.extend_from_slice(
        b"8 0 obj\n<< /Type /XObject /Subtype /Image /Length 0 >>\nstream\n\nendstream\nendobj\n",
    );
    inherited_pdf.extend_from_slice(
        format!(
            "5 0 obj\n<< /Length {} /Filter /FlateDecode >>\nstream\n",
            content.len()
        )
        .as_bytes(),
    );
    inherited_pdf.extend_from_slice(&content);
    inherited_pdf.extend_from_slice(b"\nendstream\nendobj\n");
    for obj_num in 100..8_100u32 {
        inherited_pdf.extend_from_slice(
            format!("{obj_num} 0 obj\n<< /Type /Page /Parent 2 0 R /Contents 5 0 R >>\nendobj\n")
                .as_bytes(),
        );
    }
    inherited_pdf.extend_from_slice(b"%%EOF\n");

    let t1 = Instant::now();
    let inherited_res =
        extract_attachment_text("inherited_parent.pdf", "application/pdf", &inherited_pdf)
            .expect("8k pages inheriting /Resources from /Pages extract linearly");
    let elapsed_inherited = t1.elapsed();
    assert!(
        elapsed_inherited < Duration::from_secs(2),
        "8k inherited parent /Resources pages took {elapsed_inherited:?}"
    );
    assert!(
        inherited_res
            .text
            .as_deref()
            .is_some_and(|t| t.starts_with("OK"))
    );
}

#[test]
fn pdf_cmap_repeated_bfrange_respects_cumulative_entry_budget() {
    use std::time::{Duration, Instant};

    let mut cmap_src = String::from("2000 beginbfrange\n");
    for _ in 0..2_000 {
        cmap_src.push_str("<0000> <1000> <0041>\n");
    }
    cmap_src.push_str("endbfrange\n");
    let cmap = zlib_compress(cmap_src.as_bytes());
    let content = zlib_compress(b"BT /F1 12 Tf <0000> Tj ET");

    let mut pdf = b"%PDF-1.4\n".to_vec();
    pdf.extend_from_slice(
        b"1 0 obj\n<< /Type /Page /Contents 3 0 R /Resources << /Font << /F1 2 0 R >> >> >>\nendobj\n",
    );
    pdf.extend_from_slice(
        b"2 0 obj\n<< /Type /Font /Subtype /Type0 /Encoding /Identity-H /ToUnicode 4 0 R >>\nendobj\n",
    );
    for (num, data) in [(3, &content), (4, &cmap)] {
        pdf.extend_from_slice(
            format!(
                "{num} 0 obj\n<< /Length {} /Filter /FlateDecode >>\nstream\n",
                data.len()
            )
            .as_bytes(),
        );
        pdf.extend_from_slice(data);
        pdf.extend_from_slice(b"\nendstream\nendobj\n");
    }
    pdf.extend_from_slice(b"%%EOF\n");

    let t0 = Instant::now();
    let res = extract_attachment_text("repeated_bfrange.pdf", "application/pdf", &pdf)
        .expect("repeated bfrange CMap caps total attempts");
    let elapsed = t0.elapsed();
    assert!(
        elapsed < Duration::from_secs(1),
        "repeated bfrange CMap took {elapsed:?}"
    );
    assert_eq!(res.text.as_deref(), Some("A"));
}

#[test]
fn pdf_decompression_budget_exhaustion_sets_truncated_and_note() {
    let mut page_plain = b"BT (Budget Page OK) Tj ET\n".to_vec();
    page_plain.resize(8 * 1024 * 1024, b' ');
    let big_stream = zlib_compress(&page_plain);
    let late_stream = zlib_compress(b"BT (Omitted Late Page) Tj ET");

    let mut pdf = b"%PDF-1.4\n".to_vec();
    for page_idx in 0..4u32 {
        let page_obj = 10 + page_idx * 2;
        let stream_obj = page_obj + 1;
        pdf.extend_from_slice(
            format!("{page_obj} 0 obj\n<< /Type /Page /Contents {stream_obj} 0 R >>\nendobj\n")
                .as_bytes(),
        );
        pdf.extend_from_slice(
            format!(
                "{stream_obj} 0 obj\n<< /Length {} /Filter /FlateDecode >>\nstream\n",
                big_stream.len()
            )
            .as_bytes(),
        );
        pdf.extend_from_slice(&big_stream);
        pdf.extend_from_slice(b"\nendstream\nendobj\n");
    }
    pdf.extend_from_slice(b"30 0 obj\n<< /Type /Page /Contents 31 0 R >>\nendobj\n");
    pdf.extend_from_slice(
        format!(
            "31 0 obj\n<< /Length {} /Filter /FlateDecode >>\nstream\n",
            late_stream.len()
        )
        .as_bytes(),
    );
    pdf.extend_from_slice(&late_stream);
    pdf.extend_from_slice(b"\nendstream\nendobj\n%%EOF\n");

    let res = extract_attachment_text("budget_exhausted.pdf", "application/pdf", &pdf)
        .expect("budget-exhausted PDF returns partial text with truncation flag");
    assert!(
        res.text
            .as_deref()
            .is_some_and(|t| t.contains("Budget Page OK") && !t.contains("Omitted Late Page")),
        "expected early page text and omitted late page, got {:?}",
        res.text
    );
    assert!(
        res.truncated,
        "exhausting 32 MiB decompression budget must set truncated = true"
    );
    assert!(
        res.note.as_deref().is_some_and(|n| n.contains("32 MiB")),
        "expected 32 MiB budget note, got {:?}",
        res.note
    );
}

#[test]
fn pdf_deep_pages_hierarchy_does_not_poison_shallow_page_resources() {
    let cmap = zlib_compress(b"1 beginbfchar\n<0001> <005A>\nendbfchar\n");
    let shallow_content = zlib_compress(b"BT /F1 12 Tf <0001> Tj ET");
    let deep_content = zlib_compress(b"BT /F1 12 Tf <0001> Tj ET");

    let build_pdf = |depth: u32, deep_first: bool| -> Vec<u8> {
        let mut pdf = b"%PDF-1.4\n".to_vec();
        pdf.extend_from_slice(
            b"2 0 obj\n<< /Type /Font /Subtype /Type0 /Encoding /Identity-H /ToUnicode 3 0 R >>\nendobj\n",
        );
        for (num, data) in [(3u32, &cmap), (4, &shallow_content), (5, &deep_content)] {
            pdf.extend_from_slice(
                format!(
                    "{num} 0 obj\n<< /Length {} /Filter /FlateDecode >>\nstream\n",
                    data.len()
                )
                .as_bytes(),
            );
            pdf.extend_from_slice(data);
            pdf.extend_from_slice(b"\nendstream\nendobj\n");
        }
        pdf.extend_from_slice(
            b"10 0 obj\n<< /Type /Pages /Resources << /Font << /F1 2 0 R >> >> >>\nendobj\n",
        );
        let deepest_parent = 10 + depth;
        for level in 11..=deepest_parent {
            let parent = level - 1;
            pdf.extend_from_slice(
                format!("{level} 0 obj\n<< /Type /Pages /Parent {parent} 0 R >>\nendobj\n")
                    .as_bytes(),
            );
        }
        let deep_page = format!(
            "201 0 obj\n<< /Type /Page /Parent {deepest_parent} 0 R /Contents 5 0 R >>\nendobj\n"
        );
        let shallow_page = b"202 0 obj\n<< /Type /Page /Parent 11 0 R /Contents 4 0 R >>\nendobj\n";
        if deep_first {
            pdf.extend_from_slice(deep_page.as_bytes());
            pdf.extend_from_slice(shallow_page);
        } else {
            pdf.extend_from_slice(shallow_page);
            pdf.extend_from_slice(deep_page.as_bytes());
        }
        pdf.extend_from_slice(b"%%EOF\n");
        pdf
    };

    let ten_deep_first = extract_attachment_text(
        "ten_deep_first.pdf",
        "application/pdf",
        &build_pdf(10, true),
    )
    .expect("10-level deep-first PDF extracts");
    let ten_shallow_first = extract_attachment_text(
        "ten_shallow_first.pdf",
        "application/pdf",
        &build_pdf(10, false),
    )
    .expect("10-level shallow-first PDF extracts");
    assert_eq!(ten_deep_first.text.as_deref(), Some("Z\nZ"));
    assert_eq!(ten_deep_first.text, ten_shallow_first.text);

    let cap_deep_first = extract_attachment_text(
        "cap_deep_first.pdf",
        "application/pdf",
        &build_pdf(75, true),
    )
    .expect("75-level deep-first PDF extracts without cache poisoning");
    let cap_shallow_first = extract_attachment_text(
        "cap_shallow_first.pdf",
        "application/pdf",
        &build_pdf(75, false),
    )
    .expect("75-level shallow-first PDF extracts");
    assert_eq!(cap_deep_first.text.as_deref(), Some("Z\nZ"));
    assert_eq!(cap_deep_first.text, cap_shallow_first.text);
}

#[test]
fn pdf_document_wide_cmap_entry_budget_caps_memory_and_sets_truncated() {
    use std::time::{Duration, Instant};

    let mut cmap_src = String::from("16 beginbfrange\n");
    for block in 0..16u32 {
        let start = block * 4_096;
        let end = start + 4_095;
        cmap_src.push_str(&format!("<{start:04X}> <{end:04X}> <0041>\n"));
    }
    cmap_src.push_str("endbfrange\n");
    let cmap = zlib_compress(cmap_src.as_bytes());
    let content = zlib_compress(b"BT /F0 12 Tf <0000> Tj ET");

    let mut font_entries = String::new();
    for i in 0..200u32 {
        font_entries.push_str(&format!("/F{i} {} 0 R ", 100 + i));
    }

    let mut pdf = b"%PDF-1.4\n".to_vec();
    pdf.extend_from_slice(
        format!(
            "1 0 obj\n<< /Type /Page /Contents 2 0 R /Resources << /Font << {font_entries}>> >> >>\nendobj\n"
        )
        .as_bytes(),
    );
    pdf.extend_from_slice(
        format!(
            "2 0 obj\n<< /Length {} /Filter /FlateDecode >>\nstream\n",
            content.len()
        )
        .as_bytes(),
    );
    pdf.extend_from_slice(&content);
    pdf.extend_from_slice(b"\nendstream\nendobj\n");
    for i in 0..200u32 {
        let font_obj = 100 + i;
        let cmap_obj = 400 + i;
        pdf.extend_from_slice(
            format!(
                "{font_obj} 0 obj\n<< /Type /Font /Subtype /Type0 /Encoding /Identity-H /ToUnicode {cmap_obj} 0 R >>\nendobj\n"
            )
            .as_bytes(),
        );
        pdf.extend_from_slice(
            format!(
                "{cmap_obj} 0 obj\n<< /Length {} /Filter /FlateDecode >>\nstream\n",
                cmap.len()
            )
            .as_bytes(),
        );
        pdf.extend_from_slice(&cmap);
        pdf.extend_from_slice(b"\nendstream\nendobj\n");
    }
    pdf.extend_from_slice(b"%%EOF\n");

    let t0 = Instant::now();
    let res = extract_attachment_text("many_cmaps.pdf", "application/pdf", &pdf)
        .expect("200 distinct full CMaps stay bounded");
    let elapsed = t0.elapsed();
    assert!(
        elapsed < Duration::from_secs(1),
        "200 distinct full CMaps took {elapsed:?}"
    );
    assert_eq!(res.text.as_deref(), Some("A"));
    assert!(
        res.truncated,
        "exceeding document-wide CMap entry budget must set truncated = true"
    );
    assert!(
        res.note.as_deref().is_some_and(|n| n.contains("CMap")),
        "expected CMap budget note, got {:?}",
        res.note
    );
}

#[test]
fn pdf_repeated_contents_stream_refs_do_not_rescan_or_reinflate() {
    use std::time::{Duration, Instant};

    let repeated_refs = "5 0 R ".repeat(4_000);
    let ok_dict_stream = zlib_compress(b"BT (Repeated Dict OK) Tj ET");
    let mut big_dict = String::from("<< /Subtype /Image /Length 0 ");
    big_dict.push_str(&"/Pad 1 ".repeat(8_000));
    big_dict.push_str(">>");

    let mut huge_dict_pdf = b"%PDF-1.4\n".to_vec();
    huge_dict_pdf.extend_from_slice(
        format!("1 0 obj\n<< /Type /Page /Contents [ {repeated_refs}6 0 R ] >>\nendobj\n")
            .as_bytes(),
    );
    huge_dict_pdf.extend_from_slice(
        format!("5 0 obj\n{big_dict}\nstream\n\nendstream\nendobj\n").as_bytes(),
    );
    huge_dict_pdf.extend_from_slice(
        format!(
            "6 0 obj\n<< /Length {} /Filter /FlateDecode >>\nstream\n",
            ok_dict_stream.len()
        )
        .as_bytes(),
    );
    huge_dict_pdf.extend_from_slice(&ok_dict_stream);
    huge_dict_pdf.extend_from_slice(b"\nendstream\nendobj\n%%EOF\n");

    let t0 = Instant::now();
    let dict_res = extract_attachment_text("repeated_dict.pdf", "application/pdf", &huge_dict_pdf)
        .expect("repeated refs to huge-dict stream extract fast");
    let elapsed_dict = t0.elapsed();
    assert!(
        elapsed_dict < Duration::from_secs(1),
        "repeated huge-dict stream refs took {elapsed_dict:?}"
    );
    assert_eq!(dict_res.text.as_deref(), Some("Repeated Dict OK"));

    let empty_flate = zlib_compress(b"");
    let ok_flate_stream = zlib_compress(b"BT (Repeated Empty Flate OK) Tj ET");
    let mut empty_flate_pdf = b"%PDF-1.4\n".to_vec();
    empty_flate_pdf.extend_from_slice(
        format!("1 0 obj\n<< /Type /Page /Contents [ {repeated_refs}6 0 R ] >>\nendobj\n")
            .as_bytes(),
    );
    empty_flate_pdf.extend_from_slice(
        format!(
            "5 0 obj\n<< /Length {} /Filter /FlateDecode >>\nstream\n",
            empty_flate.len()
        )
        .as_bytes(),
    );
    empty_flate_pdf.extend_from_slice(&empty_flate);
    empty_flate_pdf.extend_from_slice(b"\nendstream\nendobj\n");
    empty_flate_pdf.extend_from_slice(
        format!(
            "6 0 obj\n<< /Length {} /Filter /FlateDecode >>\nstream\n",
            ok_flate_stream.len()
        )
        .as_bytes(),
    );
    empty_flate_pdf.extend_from_slice(&ok_flate_stream);
    empty_flate_pdf.extend_from_slice(b"\nendstream\nendobj\n%%EOF\n");

    let t1 = Instant::now();
    let flate_res = extract_attachment_text(
        "repeated_empty_flate.pdf",
        "application/pdf",
        &empty_flate_pdf,
    )
    .expect("repeated refs to zero-output Flate stream extract fast");
    let elapsed_flate = t1.elapsed();
    assert!(
        elapsed_flate < Duration::from_secs(1),
        "repeated zero-output Flate refs took {elapsed_flate:?}"
    );
    assert_eq!(flate_res.text.as_deref(), Some("Repeated Empty Flate OK"));

    let capped_refs = "5 0 R ".repeat(70_000);
    let mut capped_pdf = b"%PDF-1.4\n".to_vec();
    capped_pdf.extend_from_slice(
        format!("1 0 obj\n<< /Type /Page /Contents [ 6 0 R {capped_refs}] >>\nendobj\n").as_bytes(),
    );
    capped_pdf.extend_from_slice(
        format!(
            "5 0 obj\n<< /Length {} /Filter /FlateDecode >>\nstream\n",
            empty_flate.len()
        )
        .as_bytes(),
    );
    capped_pdf.extend_from_slice(&empty_flate);
    capped_pdf.extend_from_slice(b"\nendstream\nendobj\n");
    capped_pdf.extend_from_slice(
        format!(
            "6 0 obj\n<< /Length {} /Filter /FlateDecode >>\nstream\n",
            ok_flate_stream.len()
        )
        .as_bytes(),
    );
    capped_pdf.extend_from_slice(&ok_flate_stream);
    capped_pdf.extend_from_slice(b"\nendstream\nendobj\n%%EOF\n");

    let t2 = Instant::now();
    let capped_res = extract_attachment_text("capped_refs.pdf", "application/pdf", &capped_pdf)
        .expect("70k repeated /Contents refs cap cleanly");
    let elapsed_capped = t2.elapsed();
    assert!(
        elapsed_capped < Duration::from_secs(1),
        "70k repeated /Contents refs took {elapsed_capped:?}"
    );
    assert_eq!(capped_res.text.as_deref(), Some("Repeated Empty Flate OK"));
    assert!(
        capped_res.truncated,
        "exceeding 65,536 content stream refs must set truncated = true"
    );
    assert!(
        capped_res
            .note
            .as_deref()
            .is_some_and(|n| n.contains("65,536")),
        "expected content stream ref cap note, got {:?}",
        capped_res.note
    );
}

#[test]
fn pdf_shared_mapping_free_tounicode_cmap_is_cached_across_fonts() {
    use std::time::{Duration, Instant};

    let empty_cmap_raw = vec![b' '; 8 * 1024 * 1024];
    let empty_cmap = zlib_compress(&empty_cmap_raw);
    let content = zlib_compress(b"BT /F0 12 Tf (Shared Empty CMap OK) Tj ET");

    let mut font_entries = String::from("/F0 3 0 R ");
    for i in 1..=150u32 {
        font_entries.push_str(&format!("/F{i} {} 0 R ", 100 + i));
    }

    let mut pdf = b"%PDF-1.4\n".to_vec();
    pdf.extend_from_slice(
        format!(
            "1 0 obj\n<< /Type /Page /Contents 2 0 R /Resources << /Font << {font_entries}>> >> >>\nendobj\n"
        )
        .as_bytes(),
    );
    pdf.extend_from_slice(
        format!(
            "2 0 obj\n<< /Length {} /Filter /FlateDecode >>\nstream\n",
            content.len()
        )
        .as_bytes(),
    );
    pdf.extend_from_slice(&content);
    pdf.extend_from_slice(b"\nendstream\nendobj\n");
    pdf.extend_from_slice(
        b"3 0 obj\n<< /Type /Font /Subtype /Type1 /Encoding /WinAnsiEncoding >>\nendobj\n",
    );
    pdf.extend_from_slice(
        format!(
            "4 0 obj\n<< /Length {} /Filter /FlateDecode >>\nstream\n",
            empty_cmap.len()
        )
        .as_bytes(),
    );
    pdf.extend_from_slice(&empty_cmap);
    pdf.extend_from_slice(b"\nendstream\nendobj\n");
    for i in 1..=150u32 {
        let font_obj = 100 + i;
        pdf.extend_from_slice(
            format!(
                "{font_obj} 0 obj\n<< /Type /Font /Subtype /Type1 /ToUnicode 4 0 R >>\nendobj\n"
            )
            .as_bytes(),
        );
    }
    pdf.extend_from_slice(b"%%EOF\n");

    let t0 = Instant::now();
    let res = extract_attachment_text("shared_empty_cmap.pdf", "application/pdf", &pdf)
        .expect("150 fonts sharing an 8 MiB mapping-free CMap extract linearly");
    let elapsed = t0.elapsed();
    assert!(
        elapsed < Duration::from_secs(2),
        "150 fonts sharing an 8 MiB mapping-free CMap took {elapsed:?}"
    );
    assert_eq!(res.text.as_deref(), Some("Shared Empty CMap OK"));
}

#[test]
fn pdf_deep_pages_hierarchy_caches_ancestors_across_many_pages() {
    use std::time::{Duration, Instant};

    let cmap = zlib_compress(b"1 beginbfchar\n<0001> <005A>\nendbfchar\n");
    let content = zlib_compress(b"BT /F1 12 Tf <0001> Tj ET");
    let pad = "/Pad 1 ".repeat(1_000);

    let build_pdf = |deep_first: bool| -> Vec<u8> {
        let mut pdf = b"%PDF-1.4\n".to_vec();
        pdf.extend_from_slice(
            b"2 0 obj\n<< /Type /Font /Subtype /Type0 /Encoding /Identity-H /ToUnicode 3 0 R >>\nendobj\n",
        );
        for (num, data) in [(3u32, &cmap), (4, &content)] {
            pdf.extend_from_slice(
                format!(
                    "{num} 0 obj\n<< /Length {} /Filter /FlateDecode >>\nstream\n",
                    data.len()
                )
                .as_bytes(),
            );
            pdf.extend_from_slice(data);
            pdf.extend_from_slice(b"\nendstream\nendobj\n");
        }
        pdf.extend_from_slice(
            b"10 0 obj\n<< /Type /Pages /Resources << /Font << /F1 2 0 R >> >> >>\nendobj\n",
        );
        let deepest_parent = 85u32;
        for level in 11..=deepest_parent {
            let parent = level - 1;
            pdf.extend_from_slice(
                format!("{level} 0 obj\n<< /Type /Pages {pad}/Parent {parent} 0 R >>\nendobj\n")
                    .as_bytes(),
            );
        }
        let mut pages: Vec<String> = (0..1_000u32)
            .map(|i| {
                let page_obj = 200 + i;
                let parent = if i == 0 { 11 } else { deepest_parent };
                format!("{page_obj} 0 obj\n<< /Type /Page /Parent {parent} 0 R /Contents 4 0 R >>\nendobj\n")
            })
            .collect();
        if deep_first {
            pages.reverse();
        }
        for page in pages {
            pdf.extend_from_slice(page.as_bytes());
        }
        pdf.extend_from_slice(b"%%EOF\n");
        pdf
    };

    let t0 = Instant::now();
    let deep_first = extract_attachment_text(
        "deep_pages_1000_deep_first.pdf",
        "application/pdf",
        &build_pdf(true),
    )
    .expect("1000 pages under 75-level /Pages chain extract linearly");
    let elapsed_deep = t0.elapsed();
    assert!(
        elapsed_deep < Duration::from_secs(2),
        "1000 pages under 75-level /Pages chain (deep-first) took {elapsed_deep:?}"
    );

    let t1 = Instant::now();
    let shallow_first = extract_attachment_text(
        "deep_pages_1000_shallow_first.pdf",
        "application/pdf",
        &build_pdf(false),
    )
    .expect("1000 pages under 75-level /Pages chain (shallow-first) extract linearly");
    let elapsed_shallow = t1.elapsed();
    assert!(
        elapsed_shallow < Duration::from_secs(2),
        "1000 pages under 75-level /Pages chain (shallow-first) took {elapsed_shallow:?}"
    );

    assert_eq!(deep_first.text, shallow_first.text);
    assert_eq!(
        deep_first.text.as_deref().map(|t| t.lines().count()),
        Some(1_000)
    );
    assert!(
        deep_first
            .text
            .as_deref()
            .is_some_and(|t| t.lines().all(|line| line == "Z"))
    );
}

#[test]
fn pdf_xobject_do_caches_subtype_and_resources_for_large_dicts() {
    use std::time::{Duration, Instant};

    let pad = "/Pad 1 ".repeat(100_000);
    let page_stream = zlib_compress(b"/Im1 Do\n/Fm1 Do");
    let form_stream = zlib_compress(b"BT /F1 12 Tf (X) Tj ET");

    let mut pdf = b"%PDF-1.4\n".to_vec();
    pdf.extend_from_slice(
        b"2 0 obj\n<< /Type /Font /Subtype /Type1 /Encoding /WinAnsiEncoding >>\nendobj\n",
    );
    pdf.extend_from_slice(b"3 0 obj\n<< /XObject << /Im1 4 0 R /Fm1 5 0 R >> >>\nendobj\n");
    pdf.extend_from_slice(
        format!("4 0 obj\n<< {pad}/Type /XObject /Subtype /Image /Length 0 >>\nstream\n\nendstream\nendobj\n")
            .as_bytes(),
    );
    pdf.extend_from_slice(
        format!(
            "5 0 obj\n<< {pad}/Type /XObject /Subtype /Form /Resources << /Font << /F1 2 0 R >> >> /Length {} /Filter /FlateDecode >>\nstream\n",
            form_stream.len()
        )
        .as_bytes(),
    );
    pdf.extend_from_slice(&form_stream);
    pdf.extend_from_slice(b"\nendstream\nendobj\n");
    pdf.extend_from_slice(
        format!(
            "6 0 obj\n<< /Length {} /Filter /FlateDecode >>\nstream\n",
            page_stream.len()
        )
        .as_bytes(),
    );
    pdf.extend_from_slice(&page_stream);
    pdf.extend_from_slice(b"\nendstream\nendobj\n");
    for i in 0..1_000u32 {
        let page_obj = 100 + i;
        pdf.extend_from_slice(
            format!(
                "{page_obj} 0 obj\n<< /Type /Page /Contents 6 0 R /Resources 3 0 R >>\nendobj\n"
            )
            .as_bytes(),
        );
    }
    pdf.extend_from_slice(b"%%EOF\n");

    let t0 = Instant::now();
    let res = extract_attachment_text("large_xobj_dicts.pdf", "application/pdf", &pdf)
        .expect("1000 pages invoking Do on large-dict Image and Form XObjects extract linearly");
    let elapsed = t0.elapsed();
    assert!(
        elapsed < Duration::from_secs(2),
        "1000 pages invoking Do on large-dict XObjects took {elapsed:?}"
    );
    assert_eq!(res.text.as_deref().map(|t| t.lines().count()), Some(1_000));
    assert!(
        res.text
            .as_deref()
            .is_some_and(|t| t.lines().all(|line| line == "X"))
    );
}

#[test]
fn pdf_indirect_contents_array_extracts_all_streams() {
    let part1 = zlib_compress(b"BT (Indirect Part One) Tj ET");
    let part2 = zlib_compress(b"BT (Indirect Part Two) Tj ET");

    let mut pdf = b"%PDF-1.4\n".to_vec();
    pdf.extend_from_slice(b"1 0 obj\n<< /Type /Page /Contents 5 0 R >>\nendobj\n");
    pdf.extend_from_slice(b"5 0 obj\n[ 6 0 R 7 0 R ]\nendobj\n");
    for (num, data) in [(6u32, &part1), (7, &part2)] {
        pdf.extend_from_slice(
            format!(
                "{num} 0 obj\n<< /Length {} /Filter /FlateDecode >>\nstream\n",
                data.len()
            )
            .as_bytes(),
        );
        pdf.extend_from_slice(data);
        pdf.extend_from_slice(b"\nendstream\nendobj\n");
    }
    pdf.extend_from_slice(b"%%EOF\n");

    let res = extract_attachment_text("indirect_contents_array.pdf", "application/pdf", &pdf)
        .expect("indirect /Contents array extracts all referenced streams");
    assert_eq!(
        res.text.as_deref(),
        Some("Indirect Part One\nIndirect Part Two")
    );
}

#[test]
fn pdf_indirect_non_array_contents_caches_and_extracts_linearly() {
    use std::time::{Duration, Instant};

    let real_stream = zlib_compress(b"BT (Non-Array Contents Cached OK) Tj ET");
    let mut pdf = b"%PDF-1.4\n".to_vec();
    pdf.extend_from_slice(b"5 0 obj\n");
    pdf.resize(pdf.len() + 4 * 1024 * 1024, b' ');
    pdf.extend_from_slice(b"null\nendobj\n");
    pdf.extend_from_slice(
        format!(
            "6 0 obj\n<< /Length {} /Filter /FlateDecode >>\nstream\n",
            real_stream.len()
        )
        .as_bytes(),
    );
    pdf.extend_from_slice(&real_stream);
    pdf.extend_from_slice(b"\nendstream\nendobj\n");
    for i in 0..20_000u32 {
        let page_obj = 100 + i;
        pdf.extend_from_slice(
            format!("{page_obj} 0 obj\n<< /Type /Page /Contents 5 0 R >>\nendobj\n").as_bytes(),
        );
    }
    pdf.extend_from_slice(b"25000 0 obj\n<< /Type /Page /Contents 6 0 R >>\nendobj\n%%EOF\n");

    let t0 = Instant::now();
    let res = extract_attachment_text("non_array_contents_20k.pdf", "application/pdf", &pdf)
        .expect("20k pages referencing padded non-array /Contents extract linearly");
    let elapsed = t0.elapsed();
    assert!(
        elapsed < Duration::from_secs(1),
        "20k pages referencing padded non-array /Contents took {elapsed:?}"
    );
    assert_eq!(res.text.as_deref(), Some("Non-Array Contents Cached OK"));
}

#[test]
fn pdf_flate_streams_ending_in_eol_bytes_decompress_losslessly() {
    fn pad_payload_for_zlib_s1(mut payload: Vec<u8>, target_s1: u32) -> Vec<u8> {
        payload.extend_from_slice(b"\n%");
        let current_s1 = payload
            .iter()
            .fold(1u32, |acc, &b| (acc + u32::from(b)) % 65_521);
        let mut delta = (target_s1 + 65_521 - current_s1) % 65_521;
        while delta > 122 {
            payload.push(b'a');
            delta -= u32::from(b'a');
        }
        if delta > 0 {
            if delta < 32 {
                delta += 65_521;
                while delta > 122 {
                    payload.push(b'a');
                    delta -= u32::from(b'a');
                }
            }
            payload.push(delta as u8);
        }
        payload
    }

    let cases: [(&str, u32, &[u8]); 3] = [
        ("LF-End", 0x050A, b"\x0A"),
        ("CR-End", 0x050D, b"\x0D"),
        ("CRLF-End", 0x0D0A, b"\x0D\x0A"),
    ];

    let mut pdf = b"%PDF-1.4\n".to_vec();
    let mut next_obj = 10u32;

    for (label, target_s1, expected_suffix) in cases {
        let content_raw =
            pad_payload_for_zlib_s1(format!("BT (Direct {label}) Tj ET").into_bytes(), target_s1);
        let content_flate = zlib_compress(&content_raw);
        assert!(
            content_flate.ends_with(expected_suffix),
            "expected {label} content zlib stream to end with {expected_suffix:02X?}, got {:02X?}",
            &content_flate[content_flate.len().saturating_sub(4)..]
        );

        let page_obj = next_obj;
        let stream_obj = next_obj + 1;
        next_obj += 2;
        pdf.extend_from_slice(
            format!("{page_obj} 0 obj\n<< /Type /Page /Contents {stream_obj} 0 R >>\nendobj\n")
                .as_bytes(),
        );
        pdf.extend_from_slice(
            format!(
                "{stream_obj} 0 obj\n<< /Length {} /Filter /FlateDecode >>\nstream\n",
                content_flate.len()
            )
            .as_bytes(),
        );
        pdf.extend_from_slice(&content_flate);
        pdf.extend_from_slice(b"endstream\nendobj\n");

        let fallback_raw = pad_payload_for_zlib_s1(
            format!("BT (Fallback {label}) Tj ET").into_bytes(),
            target_s1,
        );
        let fallback_flate = zlib_compress(&fallback_raw);
        assert!(fallback_flate.ends_with(expected_suffix));

        let fb_page_obj = next_obj;
        let fb_stream_obj = next_obj + 1;
        next_obj += 2;
        pdf.extend_from_slice(
            format!(
                "{fb_page_obj} 0 obj\n<< /Type /Page /Contents {fb_stream_obj} 0 R >>\nendobj\n"
            )
            .as_bytes(),
        );
        pdf.extend_from_slice(
            format!(
                "{fb_stream_obj} 0 obj\n<< /Length 99999 0 R /Filter /FlateDecode >>\nstream\n"
            )
            .as_bytes(),
        );
        pdf.extend_from_slice(&fallback_flate);
        pdf.extend_from_slice(b"\nendstream\nendobj\n");

        let objstm_page_num = next_obj;
        let objstm_stream_num = next_obj + 1;
        let objstm_num = next_obj + 2;
        next_obj += 3;

        let objstm_text = zlib_compress(format!("BT (ObjStm {label}) Tj ET").as_bytes());
        pdf.extend_from_slice(
            format!(
                "{objstm_stream_num} 0 obj\n<< /Length {} /Filter /FlateDecode >>\nstream\n",
                objstm_text.len()
            )
            .as_bytes(),
        );
        pdf.extend_from_slice(&objstm_text);
        pdf.extend_from_slice(b"\nendstream\nendobj\n");

        let objstm_header = format!("{objstm_page_num} 0 ");
        let objstm_body = format!("<< /Type /Page /Contents {objstm_stream_num} 0 R >>");
        let mut objstm_plain = Vec::new();
        objstm_plain.extend_from_slice(objstm_header.as_bytes());
        objstm_plain.extend_from_slice(objstm_body.as_bytes());
        let objstm_padded = pad_payload_for_zlib_s1(objstm_plain, target_s1);
        let objstm_flate = zlib_compress(&objstm_padded);
        assert!(
            objstm_flate.ends_with(expected_suffix),
            "expected {label} ObjStm zlib stream to end with {expected_suffix:02X?}"
        );
        pdf.extend_from_slice(
            format!(
                "{objstm_num} 0 obj\n<< /Type /ObjStm /N 1 /First {} /Length {} /Filter /FlateDecode >>\nstream\n",
                objstm_header.len(),
                objstm_flate.len()
            )
            .as_bytes(),
        );
        pdf.extend_from_slice(&objstm_flate);
        pdf.extend_from_slice(b"endstream\nendobj\n");
    }
    pdf.extend_from_slice(b"%%EOF\n");

    let res = extract_attachment_text("flate_eol_endings.pdf", "application/pdf", &pdf)
        .expect("Flate streams ending in 0x0A, 0x0D, and 0x0D 0x0A decompress losslessly");
    let text = res.text.expect("expected extracted text");
    for (label, _, _) in cases {
        assert!(
            text.contains(&format!("Direct {label}")),
            "missing Direct {label} in {text:?}"
        );
        assert!(
            text.contains(&format!("Fallback {label}")),
            "missing Fallback {label} in {text:?}"
        );
        assert!(
            text.contains(&format!("ObjStm {label}")),
            "missing ObjStm {label} in {text:?}"
        );
    }
}

#[test]
fn pdf_shared_indirect_encoding_dict_is_cached_across_fonts() {
    use std::time::{Duration, Instant};

    let pad = "/Pad 1 ".repeat(300_000);
    let content = zlib_compress(b"BT /F1 12 Tf (Shared\\222Encoding OK) Tj ET");
    let mut font_entries = String::new();
    for i in 1..=1_000u32 {
        font_entries.push_str(&format!("/F{i} {} 0 R ", 100 + i));
    }

    let mut pdf = b"%PDF-1.4\n".to_vec();
    pdf.extend_from_slice(
        format!(
            "1 0 obj\n<< /Type /Page /Contents 2 0 R /Resources << /Font << {font_entries}>> >> >>\nendobj\n"
        )
        .as_bytes(),
    );
    pdf.extend_from_slice(
        format!(
            "2 0 obj\n<< /Length {} /Filter /FlateDecode >>\nstream\n",
            content.len()
        )
        .as_bytes(),
    );
    pdf.extend_from_slice(&content);
    pdf.extend_from_slice(b"\nendstream\nendobj\n");
    pdf.extend_from_slice(
        format!("9 0 obj\n<< /Type /Encoding {pad}/BaseEncoding /WinAnsiEncoding >>\nendobj\n")
            .as_bytes(),
    );
    for i in 1..=1_000u32 {
        let font_obj = 100 + i;
        pdf.extend_from_slice(
            format!(
                "{font_obj} 0 obj\n<< /Type /Font /Subtype /Type1 /Encoding 9 0 R >>\nendobj\n"
            )
            .as_bytes(),
        );
    }
    pdf.extend_from_slice(b"%%EOF\n");

    let t0 = Instant::now();
    let res = extract_attachment_text("shared_indirect_encoding.pdf", "application/pdf", &pdf)
        .expect("1000 fonts sharing a multi-MB indirect /Encoding dict extract linearly");
    let elapsed = t0.elapsed();
    assert!(
        elapsed < Duration::from_secs(1),
        "1000 fonts sharing a multi-MB indirect /Encoding dict took {elapsed:?}"
    );
    assert_eq!(res.text.as_deref(), Some("Shared\u{2019}Encoding OK"));
}

#[test]
fn pdf_form_xobject_do_and_page_local_overrides_avoid_hashmap_cloning() {
    use std::time::{Duration, Instant};

    let mut font_entries = String::new();
    for i in 1..=9_840u32 {
        font_entries.push_str(&format!("/F{i} 4 0 R "));
    }
    let mut xobj_entries = String::new();
    for i in 1..=160u32 {
        xobj_entries.push_str(&format!("/Fm{i} {} 0 R ", 100 + i));
    }

    let mut page_stream_src = String::new();
    for i in 1..=160u32 {
        page_stream_src.push_str(&format!("/Fm{i} Do\n"));
    }
    let page_stream = zlib_compress(page_stream_src.as_bytes());

    let mut pdf_do = b"%PDF-1.4\n".to_vec();
    pdf_do.extend_from_slice(
        b"4 0 obj\n<< /Type /Font /Subtype /Type1 /Encoding /WinAnsiEncoding >>\nendobj\n",
    );
    pdf_do.extend_from_slice(
        b"5 0 obj\n<< /Type /Font /Subtype /Type1 /Encoding /MacRomanEncoding >>\nendobj\n",
    );
    pdf_do.extend_from_slice(
        format!("3 0 obj\n<< /Font << {font_entries}>> /XObject << {xobj_entries}>> >>\nendobj\n")
            .as_bytes(),
    );
    pdf_do.extend_from_slice(
        format!(
            "6 0 obj\n<< /Length {} /Filter /FlateDecode >>\nstream\n",
            page_stream.len()
        )
        .as_bytes(),
    );
    pdf_do.extend_from_slice(&page_stream);
    pdf_do.extend_from_slice(b"\nendstream\nendobj\n");

    let form_body = b"BT /FLocal 12 Tf (\\222) Tj /F1 12 Tf (\\222) Tj ET";
    for i in 1..=160u32 {
        let obj_num = 100 + i;
        pdf_do.extend_from_slice(
            format!(
                "{obj_num} 0 obj\n<< /Type /XObject /Subtype /Form /Resources << /Font << /FLocal 5 0 R >> >> /Length {} >>\nstream\n",
                form_body.len()
            )
            .as_bytes(),
        );
        pdf_do.extend_from_slice(form_body);
        pdf_do.extend_from_slice(b"\nendstream\nendobj\n");
    }
    for page in 0..32u32 {
        let page_obj = 500 + page;
        pdf_do.extend_from_slice(
            format!(
                "{page_obj} 0 obj\n<< /Type /Page /Resources 3 0 R /Contents 6 0 R >>\nendobj\n"
            )
            .as_bytes(),
        );
    }
    pdf_do.extend_from_slice(b"%%EOF\n");

    let t0 = Instant::now();
    let res_do = extract_attachment_text("form_do_scope_chain.pdf", "application/pdf", &pdf_do)
        .expect("32 pages x 160 Form XObject Do draws over 10k shared resources extract cleanly");
    let elapsed_do = t0.elapsed();
    assert!(
        elapsed_do < Duration::from_millis(150),
        "32 pages with 10k shared resources and 5,120 Form XObject Do draws took {elapsed_do:?}"
    );
    let do_text = res_do.text.as_deref().expect("expected Form XObject text");
    assert_eq!(do_text.lines().count(), 5_120);
    assert!(
        do_text.lines().all(|line| line == "\u{00ED}\u{2019}"),
        "Form XObjects should resolve local MacRoman override and inherited WinAnsi font"
    );

    let mut inherited_fonts = String::new();
    for i in 1..=10_000u32 {
        inherited_fonts.push_str(&format!("/F{i} 5 0 R "));
    }
    let inherited_stream = zlib_compress(b"BT /F9999 12 Tf (\\222) Tj ET");
    let local_stream = zlib_compress(b"BT /FLocal 12 Tf (\\222) Tj /F9999 12 Tf (\\222) Tj ET");
    let mut pdf_pages = b"%PDF-1.4\n".to_vec();
    pdf_pages.extend_from_slice(
        b"4 0 obj\n<< /Type /Font /Subtype /Type1 /Encoding /WinAnsiEncoding >>\nendobj\n",
    );
    pdf_pages.extend_from_slice(
        b"5 0 obj\n<< /Type /Font /Subtype /Type1 /Encoding /MacRomanEncoding >>\nendobj\n",
    );
    pdf_pages.extend_from_slice(
        format!(
            "2 0 obj\n<< /Type /Pages /Resources << /Font << {inherited_fonts}>> >> >>\nendobj\n"
        )
        .as_bytes(),
    );
    pdf_pages.extend_from_slice(
        format!(
            "6 0 obj\n<< /Length {} /Filter /FlateDecode >>\nstream\n",
            inherited_stream.len()
        )
        .as_bytes(),
    );
    pdf_pages.extend_from_slice(&inherited_stream);
    pdf_pages.extend_from_slice(b"\nendstream\nendobj\n");
    pdf_pages.extend_from_slice(
        format!(
            "7 0 obj\n<< /Length {} /Filter /FlateDecode >>\nstream\n",
            local_stream.len()
        )
        .as_bytes(),
    );
    pdf_pages.extend_from_slice(&local_stream);
    pdf_pages.extend_from_slice(b"\nendstream\nendobj\n");
    for page in 0..1_000u32 {
        let page_obj = 100 + page;
        pdf_pages.extend_from_slice(
            format!("{page_obj} 0 obj\n<< /Type /Page /Parent 2 0 R /Contents 6 0 R >>\nendobj\n")
                .as_bytes(),
        );
    }
    pdf_pages.extend_from_slice(
        b"1200 0 obj\n<< /Type /Page /Parent 2 0 R /Resources << /Font << /FLocal 4 0 R >> >> /Contents 7 0 R >>\nendobj\n%%EOF\n",
    );

    let t1 = Instant::now();
    let res_pages = extract_attachment_text("page_inherited_1k.pdf", "application/pdf", &pdf_pages)
        .expect("1,000 pages inheriting 10k /Pages fonts extract cleanly");
    let elapsed_pages = t1.elapsed();
    assert!(
        elapsed_pages < Duration::from_millis(150),
        "1,000 pages inheriting 10k /Pages fonts took {elapsed_pages:?}"
    );
    let pages_text = res_pages
        .text
        .as_deref()
        .expect("expected 1,000-page inherited text");
    let lines: Vec<&str> = pages_text.lines().collect();
    assert_eq!(lines.len(), 1_001);
    assert!(
        lines[..1_000].iter().all(|&line| line == "\u{00ED}"),
        "pages without own /Resources should inherit 10k /Pages MacRoman fonts"
    );
    assert_eq!(
        lines[1_000], "\u{2019}\u{2019}",
        "page with own /Resources replaces ancestor /Pages /Resources per ISO 32000-1"
    );
}

#[test]
fn pdf_form_xobject_draw_cap_truncates_with_diagnostic_note() {
    let mut xobj_entries = String::new();
    let mut page_stream_src = String::new();
    for i in 1..=70u32 {
        xobj_entries.push_str(&format!("/Fm{i} {} 0 R ", 100 + i));
        page_stream_src.push_str(&format!("/Fm{i} Do\n"));
    }
    let page_stream = zlib_compress(page_stream_src.as_bytes());
    let first_form = b"BT (First) Tj ET";
    let empty_form = b"BT () Tj ET";

    let mut pdf = b"%PDF-1.4\n".to_vec();
    pdf.extend_from_slice(
        format!("3 0 obj\n<< /XObject << {xobj_entries}>> >>\nendobj\n").as_bytes(),
    );
    pdf.extend_from_slice(
        format!(
            "6 0 obj\n<< /Length {} /Filter /FlateDecode >>\nstream\n",
            page_stream.len()
        )
        .as_bytes(),
    );
    pdf.extend_from_slice(&page_stream);
    pdf.extend_from_slice(b"\nendstream\nendobj\n");
    for i in 1..=70u32 {
        let obj_num = 100 + i;
        let body: &[u8] = if i == 1 { first_form } else { empty_form };
        pdf.extend_from_slice(
            format!(
                "{obj_num} 0 obj\n<< /Type /XObject /Subtype /Form /Length {} >>\nstream\n",
                body.len()
            )
            .as_bytes(),
        );
        pdf.extend_from_slice(body);
        pdf.extend_from_slice(b"\nendstream\nendobj\n");
    }
    for page in 0..1_000u32 {
        let page_obj = 500 + page;
        pdf.extend_from_slice(
            format!(
                "{page_obj} 0 obj\n<< /Type /Page /Resources 3 0 R /Contents 6 0 R >>\nendobj\n"
            )
            .as_bytes(),
        );
    }
    pdf.extend_from_slice(b"%%EOF\n");

    let res = extract_attachment_text("xobject_draw_cap.pdf", "application/pdf", &pdf)
        .expect("exceeding 65,536 Form XObject draws should truncate cleanly");
    assert!(res.truncated, "expected truncated=true when draw cap hit");
    assert!(
        res.note
            .as_deref()
            .is_some_and(|n| n.contains("65,536 Form XObject draw")),
        "expected Form XObject draw cap diagnostic note, got {:?}",
        res.note
    );
    assert!(
        res.text.as_deref().is_some_and(|t| t.contains("First")),
        "expected earlier Form XObjects to still extract"
    );
}

#[test]
fn pdf_deep_pages_ancestors_inherit_root_tounicode_at_64_65_and_200_levels() {
    let cmap = b"/CIDInit /ProcSet findresource begin\n\
        1 beginbfchar\n\
        <0001> <D55C>\n\
        endbfchar\n\
        end\n";
    let content = zlib_compress(b"BT /F1 12 Tf <0001> Tj ET");

    for depth in [64u32, 65, 200] {
        let mut pdf = b"%PDF-1.4\n".to_vec();
        pdf.extend_from_slice(
            format!("3 0 obj\n<< /Length {} >>\nstream\n", cmap.len()).as_bytes(),
        );
        pdf.extend_from_slice(cmap);
        pdf.extend_from_slice(b"endstream\nendobj\n");
        pdf.extend_from_slice(
            b"2 0 obj\n<< /Type /Font /Subtype /Type0 /ToUnicode 3 0 R >>\nendobj\n",
        );
        pdf.extend_from_slice(
            format!(
                "4 0 obj\n<< /Length {} /Filter /FlateDecode >>\nstream\n",
                content.len()
            )
            .as_bytes(),
        );
        pdf.extend_from_slice(&content);
        pdf.extend_from_slice(b"\nendstream\nendobj\n");
        pdf.extend_from_slice(
            b"10 0 obj\n<< /Type /Pages /Resources << /Font << /F1 2 0 R >> >> >>\nendobj\n",
        );
        for level in 1..=depth {
            let node_obj = 10 + level;
            let parent_obj = node_obj - 1;
            pdf.extend_from_slice(
                format!("{node_obj} 0 obj\n<< /Type /Pages /Parent {parent_obj} 0 R >>\nendobj\n")
                    .as_bytes(),
            );
        }
        let deepest_parent = 10 + depth;
        pdf.extend_from_slice(
            format!(
                "1000 0 obj\n<< /Type /Page /Parent {deepest_parent} 0 R /Contents 4 0 R >>\nendobj\n%%EOF\n"
            )
            .as_bytes(),
        );

        let res = extract_attachment_text("deep_ancestors.pdf", "application/pdf", &pdf)
            .expect("deep /Pages chain should inherit root ToUnicode font");
        assert_eq!(
            res.text.as_deref(),
            Some("한"),
            "root ToUnicode font must still resolve at {depth} /Pages ancestors"
        );
    }
}

#[test]
fn pdf_many_tj_operators_under_deep_pages_chain_run_in_constant_time_per_tj() {
    use std::time::{Duration, Instant};

    let mut stream_src = String::from("BT /MissingFont 12 Tf ");
    for _ in 0..25_000 {
        stream_src.push_str("() Tj ");
    }
    stream_src.push_str("/F1 12 Tf ");
    for _ in 0..25_000 {
        stream_src.push_str("() Tj ");
    }
    stream_src.push_str("(\\222) Tj ET");
    let content = zlib_compress(stream_src.as_bytes());

    let mut pdf = b"%PDF-1.4\n".to_vec();
    pdf.extend_from_slice(
        b"2 0 obj\n<< /Type /Font /Subtype /Type1 /Encoding /WinAnsiEncoding >>\nendobj\n",
    );
    pdf.extend_from_slice(
        format!(
            "3 0 obj\n<< /Length {} /Filter /FlateDecode >>\nstream\n",
            content.len()
        )
        .as_bytes(),
    );
    pdf.extend_from_slice(&content);
    pdf.extend_from_slice(b"\nendstream\nendobj\n");
    pdf.extend_from_slice(
        b"10 0 obj\n<< /Type /Pages /Resources << /Font << /F1 2 0 R >> >> >>\nendobj\n",
    );
    for level in 1..=80u32 {
        let node_obj = 10 + level;
        let parent_obj = node_obj - 1;
        pdf.extend_from_slice(
            format!("{node_obj} 0 obj\n<< /Type /Pages /Parent {parent_obj} 0 R >>\nendobj\n")
                .as_bytes(),
        );
    }
    pdf.extend_from_slice(
        b"500 0 obj\n<< /Type /Page /Parent 90 0 R /Contents 3 0 R >>\nendobj\n%%EOF\n",
    );

    let t0 = Instant::now();
    let res = extract_attachment_text("deep_many_tj.pdf", "application/pdf", &pdf)
        .expect("50k Tj operators under 80-level /Pages chain extract cleanly");
    let elapsed = t0.elapsed();
    assert!(
        elapsed < Duration::from_millis(50),
        "50k Tj operators under 80-level /Pages chain took {elapsed:?}"
    );
    assert_eq!(res.text.as_deref(), Some("\u{2019}"));
}

#[test]
fn pdf_oversized_font_name_with_100k_tj_operators_is_bounded_and_fast() {
    use std::time::{Duration, Instant};

    let huge_name = "A".repeat(1024 * 1024);
    let mut stream_src = format!("BT /F1 12 Tf (\\222) Tj /{huge_name} 12 Tf ");
    for _ in 0..100_000 {
        stream_src.push_str("() Tj ");
    }
    stream_src.push_str("(\\222) Tj (OK) Tj ET");
    let content = zlib_compress(stream_src.as_bytes());

    let mut pdf = b"%PDF-1.4\n".to_vec();
    pdf.extend_from_slice(
        b"2 0 obj\n<< /Type /Font /Subtype /Type1 /Encoding /MacRomanEncoding >>\nendobj\n",
    );
    pdf.extend_from_slice(
        format!(
            "3 0 obj\n<< /Length {} /Filter /FlateDecode >>\nstream\n",
            content.len()
        )
        .as_bytes(),
    );
    pdf.extend_from_slice(&content);
    pdf.extend_from_slice(b"\nendstream\nendobj\n");
    pdf.extend_from_slice(
        b"1 0 obj\n<< /Type /Page /Resources << /Font << /F1 2 0 R >> >> /Contents 3 0 R >>\nendobj\n%%EOF\n",
    );

    let t0 = Instant::now();
    let res = extract_attachment_text("huge_font_name_100k_tj.pdf", "application/pdf", &pdf)
        .expect("1 MiB font name + 100k Tj operators extract cleanly");
    let elapsed = t0.elapsed();
    assert!(
        elapsed < Duration::from_millis(50),
        "1 MiB font name + 100k Tj operators took {elapsed:?}"
    );
    assert_eq!(
        res.text.as_deref(),
        Some("\u{00ED}\u{2019}OK"),
        "oversized Tf name should clear active font rather than retaining /F1"
    );
}

#[test]
fn pdf_q_tf_q_and_form_xobject_do_isolate_active_font_state() {
    let form_stream = b"BT /FLocal 12 Tf (\\222) Tj ET";
    let mut page_src = String::from("BT /FWin 12 Tf (\\222) Tj ");
    page_src.push_str("q /FMac 12 Tf (\\222) Tj ");
    for _ in 0..70 {
        page_src.push_str("q ");
    }
    page_src.push_str("/FWin 12 Tf (\\222) Tj ");
    for _ in 0..70 {
        page_src.push_str("Q ");
    }
    page_src.push_str("(\\222) Tj Q ");
    page_src.push_str("(\\222) Tj /Fm1 Do (\\222) Tj ET");
    let page_stream = zlib_compress(page_src.as_bytes());

    let mut pdf = b"%PDF-1.4\n".to_vec();
    pdf.extend_from_slice(
        b"2 0 obj\n<< /Type /Font /Subtype /Type1 /Encoding /WinAnsiEncoding >>\nendobj\n",
    );
    pdf.extend_from_slice(
        b"3 0 obj\n<< /Type /Font /Subtype /Type1 /Encoding /MacRomanEncoding >>\nendobj\n",
    );
    pdf.extend_from_slice(
        format!(
            "4 0 obj\n<< /Type /XObject /Subtype /Form /Resources << /Font << /FLocal 3 0 R >> >> /Length {} >>\nstream\n",
            form_stream.len()
        )
        .as_bytes(),
    );
    pdf.extend_from_slice(form_stream);
    pdf.extend_from_slice(b"\nendstream\nendobj\n");
    pdf.extend_from_slice(
        format!(
            "5 0 obj\n<< /Length {} /Filter /FlateDecode >>\nstream\n",
            page_stream.len()
        )
        .as_bytes(),
    );
    pdf.extend_from_slice(&page_stream);
    pdf.extend_from_slice(b"\nendstream\nendobj\n");
    pdf.extend_from_slice(
        b"1 0 obj\n<< /Type /Page /Resources << /Font << /FWin 2 0 R /FMac 3 0 R >> /XObject << /Fm1 4 0 R >> >> /Contents 5 0 R >>\nendobj\n%%EOF\n",
    );

    let res = extract_attachment_text("q_tf_do_font_scoping.pdf", "application/pdf", &pdf)
        .expect("q/Q and Form XObject Do should scope active font state");
    assert_eq!(
        res.text.as_deref(),
        Some("\u{2019}\u{00ED}\u{2019}\u{00ED}\u{2019}\u{00ED}\n\u{2019}")
    );
}
