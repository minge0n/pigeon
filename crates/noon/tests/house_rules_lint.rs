use std::path::{Path, PathBuf};

use noon::domain::house_rules::{
    AuditOptions, HouseRuleKind, audit_source_str, audit_source_str_with_options,
};

fn collect_rust_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let mut entries: Vec<_> = std::fs::read_dir(dir)
        .expect("read source dir")
        .map(|entry| entry.expect("dir entry").path())
        .collect();
    entries.sort();
    for path in entries {
        if path.is_dir() {
            collect_rust_files(&path, out);
        } else if path.extension().and_then(|s| s.to_str()) == Some("rs") {
            out.push(path);
        }
    }
}

#[test]
fn detects_forbidden_emoji_and_placeholder_glyphs() {
    let src = r#"
        fn view() {
            let a = "📅 Calendar";
            let b = "📎 Attachment";
            let c = "✉ Mail";
            let d = "🔇 Muted";
        }
    "#;
    let violations = audit_source_str("sample.rs", src);
    let emoji_violations: Vec<_> = violations
        .iter()
        .filter(|v| v.rule == HouseRuleKind::ForbiddenEmoji)
        .collect();
    assert_eq!(emoji_violations.len(), 4);
    assert_eq!(emoji_violations[0].line, 3);
    assert_eq!(emoji_violations[3].line, 6);
}

#[test]
fn detects_fractional_and_sub_11px_font_sizes() {
    let src = r#"
        fn row() {
            div().text_size(px(9.5));
            div().text_size(px(10.5));
            div().text_size(px(11.5));
            div().text_size(px(12.5));
            div().text_size(px(10.0));
            div().text_size(px(14.0));
        }
    "#;
    let violations = audit_source_str("font.rs", src);
    let font_violations: Vec<_> = violations
        .iter()
        .filter(|v| v.rule == HouseRuleKind::FractionalFontSize)
        .collect();
    assert_eq!(font_violations.len(), 5);
    assert!(font_violations.iter().all(|v| v.line != 8));
}

#[test]
fn detects_left_edge_colored_card_stripes() {
    let src = r#"
        fn card() {
            div().border_l_2().border_color(colors.info.base);
            div().border_l_4().border_color(colors.warn.base);
            div().border_l(px(3.0));
            div().border_l_1().border_color(colors.border);
        }
    "#;
    let violations = audit_source_str("card.rs", src);
    let stripe_violations: Vec<_> = violations
        .iter()
        .filter(|v| v.rule == HouseRuleKind::LeftEdgeColorStripe)
        .collect();
    assert_eq!(stripe_violations.len(), 3);
    assert!(stripe_violations.iter().all(|v| v.line != 6));
}

#[test]
fn detects_oversized_icons_above_24px() {
    let src = r#"
        fn empty() {
            Icon::new(IconName::Mail).size(32.0);
            Icon::new(IconName::Inbox).size(24.5);
            IconButton::new("b", IconName::Plus).icon_size(28.0);
            Icon::new(IconName::Check).size(24.0);
            Icon::new(IconName::Check).size(16.0);
        }
    "#;
    let violations = audit_source_str("empty.rs", src);
    let icon_violations: Vec<_> = violations
        .iter()
        .filter(|v| v.rule == HouseRuleKind::OversizedIcon)
        .collect();
    assert_eq!(icon_violations.len(), 3);
    assert_eq!(icon_violations[0].line, 3);
    assert_eq!(icon_violations[1].line, 4);
    assert_eq!(icon_violations[2].line, 5);
}

#[test]
fn ignores_comments_test_modules_and_clean_noon_code() {
    let src = r#"
        // 📅 comment mentioning px(10.5) and border_l_4() and Icon::new(IconName::Mail).size(48.0)
        fn clean() {
            let icon = Icon::new(IconName::Calendar).size(16.0);
            let box_el = div()
                .border_1()
                .border_color(colors.border)
                .text_size(px(TypeScale::BASE))
                .child("Today");
        }

        #[cfg(test)]
        mod tests {
            fn fixture() {
                let bad = "📅";
                let s = div().text_size(px(9.5)).border_l_4();
            }
        }
    "#;
    let violations = audit_source_str("clean.rs", src);
    assert!(
        violations.is_empty(),
        "expected no violations, got: {violations:?}"
    );
}

#[test]
fn detects_embedded_css_fractional_fonts_and_thick_left_borders() {
    let src = r#"
        fn css() {
            let a = "body { font: 13.5px/1.55 sans-serif; }";
            let b = "p { font-size: 12.5px; }";
            let c = "blockquote { border-left: 2px solid #000; }";
            let ok = "body { font: 14px/1.6 sans-serif; } blockquote { border-left: 1px solid var(--b); }";
        }
    "#;
    let violations = audit_source_str("webview.rs", src);
    let font_violations: Vec<_> = violations
        .iter()
        .filter(|v| v.rule == HouseRuleKind::FractionalFontSize)
        .collect();
    let border_violations: Vec<_> = violations
        .iter()
        .filter(|v| v.rule == HouseRuleKind::LeftEdgeColorStripe)
        .collect();
    assert_eq!(font_violations.len(), 2);
    assert_eq!(border_violations.len(), 1);
    assert!(violations.iter().all(|v| v.line != 6));
}

#[test]
fn detects_extended_symbol_ranges_and_hardcoded_hex_colors() {
    let src = r#"
        fn view() {
            let star = "⭐ Favorite";
            let shape = "▪ Bullet";
            let card = "🅰 Badge";
            let a = rgb(0x112233);
            let b = gpui::rgba(0x11223344);
            let c = hex(0xabcdef);
            let ok = ProjectHue::from_hex(0x0a6cff);
        }
    "#;
    let violations = audit_source_str("view.rs", src);
    let emoji_count = violations
        .iter()
        .filter(|v| v.rule == HouseRuleKind::ForbiddenEmoji)
        .count();
    let hex_violations: Vec<_> = violations
        .iter()
        .filter(|v| v.rule == HouseRuleKind::HardcodedHexColor)
        .collect();
    assert_eq!(emoji_count, 3);
    assert_eq!(hex_violations.len(), 3);
    assert!(hex_violations.iter().all(|v| v.line != 9));

    let allowed = audit_source_str_with_options(
        "tokens.rs",
        src,
        AuditOptions {
            allow_raw_hex_colors: true,
        },
    );
    assert!(
        allowed
            .iter()
            .all(|v| v.rule != HouseRuleKind::HardcodedHexColor)
    );
}

#[test]
fn detects_violations_after_double_slash_inside_multiline_strings() {
    let src = r###"
        fn template() {
            let std_html = "
                <a href=\"https://example.com\" style=\"font-size: 12.5px\">link</a>
            ";
            let raw_html = r#"
                <a href="https://example.com" style="border-left: 3px solid #000">link</a>
            "#;
        }
    "###;
    let violations = audit_source_str("template.rs", src);
    assert!(
        violations
            .iter()
            .any(|v| v.rule == HouseRuleKind::FractionalFontSize && v.line == 4),
        "expected FractionalFontSize on line 4 after https://, got: {violations:?}"
    );
    assert!(
        violations
            .iter()
            .any(|v| v.rule == HouseRuleKind::LeftEdgeColorStripe && v.line == 7),
        "expected LeftEdgeColorStripe on line 7 after https://, got: {violations:?}"
    );
}

#[test]
fn noon_all_sources_and_examples_have_zero_house_rule_violations() {
    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut files = Vec::new();
    collect_rust_files(&manifest_dir.join("src"), &mut files);
    collect_rust_files(&manifest_dir.join("examples"), &mut files);

    assert!(
        files.len() >= 50,
        "expected at least 50 Rust files in noon src + examples, got {}",
        files.len()
    );

    for path in files {
        let rel = path
            .strip_prefix(manifest_dir)
            .unwrap_or(&path)
            .display()
            .to_string()
            .replace('\\', "/");
        let src = std::fs::read_to_string(&path).expect("read rust source");
        let options = AuditOptions {
            allow_raw_hex_colors: rel == "src/tokens.rs",
        };
        let violations = audit_source_str_with_options(&rel, &src, options);
        assert!(
            violations.is_empty(),
            "house-rule violations in {rel}: {violations:?}"
        );
    }
}
