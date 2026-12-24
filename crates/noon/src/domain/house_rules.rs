use serde::{Deserialize, Serialize};

use crate::icons::ICON_MAX_SIZE_PX;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum HouseRuleKind {
    ForbiddenEmoji,
    FractionalFontSize,
    LeftEdgeColorStripe,
    OversizedIcon,
    HardcodedHexColor,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AuditOptions {
    pub allow_raw_hex_colors: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HouseRuleViolation {
    pub file: String,
    pub line: usize,
    pub rule: HouseRuleKind,
    pub snippet: String,
    pub message: String,
}

const FORBIDDEN_PLACEHOLDER_CHARS: &[char] = &[
    '\u{1F4C5}',
    '\u{1F4CE}',
    '\u{2709}',
    '\u{1F507}',
    '\u{25F7}',
    '\u{25E7}',
    '\u{25E8}',
    '\u{270E}',
    '\u{25B2}',
    '\u{25CB}',
];

fn is_forbidden_glyph(ch: char) -> bool {
    if FORBIDDEN_PLACEHOLDER_CHARS.contains(&ch) {
        return true;
    }
    let code = ch as u32;
    matches!(
        code,
        0x25A0..=0x25FF
            | 0x2600..=0x26FF
            | 0x2700..=0x27BF
            | 0x2B00..=0x2BFF
            | 0x1F000..=0x1F2FF
            | 0x1F300..=0x1FAFF
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StringState {
    None,
    Standard,
    Raw { hashes: usize },
}

fn is_ident_char(ch: char) -> bool {
    ch.is_ascii_alphanumeric() || ch == '_'
}

fn match_raw_string_start(chars: &[char], i: usize) -> Option<(usize, usize)> {
    if chars[i] != 'r' {
        return None;
    }
    let valid_prefix = match i {
        0 => true,
        1 => !is_ident_char(chars[0]) || chars[0] == 'b',
        _ => !is_ident_char(chars[i - 1]) || (chars[i - 1] == 'b' && !is_ident_char(chars[i - 2])),
    };
    if !valid_prefix {
        return None;
    }
    let mut j = i + 1;
    while j < chars.len() && chars[j] == '#' {
        j += 1;
    }
    if j < chars.len() && chars[j] == '"' {
        Some((j - (i + 1), j + 1))
    } else {
        None
    }
}

fn split_code_preserving_and_masking_strings(
    line: &str,
    in_block_comment: &mut bool,
    string_state: &mut StringState,
) -> (String, String) {
    let mut with_strings = String::with_capacity(line.len());
    let mut code_only = String::with_capacity(line.len());
    let chars: Vec<char> = line.chars().collect();
    let mut i = 0;

    while i < chars.len() {
        if *in_block_comment {
            if i + 1 < chars.len() && chars[i] == '*' && chars[i + 1] == '/' {
                *in_block_comment = false;
                i += 2;
            } else {
                i += 1;
            }
            continue;
        }

        match *string_state {
            StringState::Standard => {
                with_strings.push(chars[i]);
                if chars[i] == '\\' && i + 1 < chars.len() {
                    with_strings.push(chars[i + 1]);
                    i += 2;
                    continue;
                }
                if chars[i] == '"' {
                    *string_state = StringState::None;
                    code_only.push('"');
                }
                i += 1;
                continue;
            }
            StringState::Raw { hashes } => {
                if chars[i] == '"'
                    && i + hashes < chars.len()
                    && chars[i + 1..=i + hashes].iter().all(|&c| c == '#')
                {
                    for &c in &chars[i..=i + hashes] {
                        with_strings.push(c);
                        code_only.push(c);
                    }
                    *string_state = StringState::None;
                    i += 1 + hashes;
                    continue;
                }
                with_strings.push(chars[i]);
                i += 1;
                continue;
            }
            StringState::None => {}
        }

        if i + 1 < chars.len() && chars[i] == '/' && chars[i + 1] == '/' {
            break;
        }
        if i + 1 < chars.len() && chars[i] == '/' && chars[i + 1] == '*' {
            *in_block_comment = true;
            i += 2;
            continue;
        }
        if chars[i] == '\'' {
            if i + 2 < chars.len()
                && chars[i + 1] != '\\'
                && chars[i + 1] != '\''
                && chars[i + 2] == '\''
            {
                for &c in &chars[i..=i + 2] {
                    with_strings.push(c);
                    code_only.push(c);
                }
                i += 3;
                continue;
            }
            if i + 3 < chars.len() && chars[i + 1] == '\\' && chars[i + 3] == '\'' {
                for &c in &chars[i..=i + 3] {
                    with_strings.push(c);
                    code_only.push(c);
                }
                i += 4;
                continue;
            }
        }
        if let Some((hashes, next_i)) = match_raw_string_start(&chars, i) {
            for &c in &chars[i..next_i] {
                with_strings.push(c);
                code_only.push(c);
            }
            *string_state = StringState::Raw { hashes };
            i = next_i;
            continue;
        }
        if chars[i] == '"' {
            *string_state = StringState::Standard;
        }
        with_strings.push(chars[i]);
        code_only.push(chars[i]);
        i += 1;
    }

    (with_strings, code_only)
}

fn extract_leading_f32(input: &str) -> Option<f32> {
    let trimmed = input.trim_start();
    let end = trimmed
        .find(|c: char| !(c.is_ascii_digit() || c == '.'))
        .unwrap_or(trimmed.len());
    if end == 0 {
        return None;
    }
    trimmed[..end].parse::<f32>().ok()
}

fn scan_call_f32_args(code: &str, marker: &str) -> Vec<f32> {
    let mut values = Vec::new();
    let mut rest = code;
    while let Some(pos) = rest.find(marker) {
        let after = &rest[pos + marker.len()..];
        if let Some(val) = extract_leading_f32(after) {
            values.push(val);
        }
        rest = after;
    }
    values
}

fn scan_icon_sizes(code: &str) -> Vec<f32> {
    let mut sizes = scan_call_f32_args(code, ".icon_size(");
    let mut rest = code;
    while let Some(icon_pos) = rest.find("Icon::new(") {
        let after_icon = &rest[icon_pos + "Icon::new(".len()..];
        if let Some(size_pos) = after_icon.find(".size(") {
            let segment = &after_icon[..size_pos];
            if !segment.contains(';')
                && let Some(val) = extract_leading_f32(&after_icon[size_pos + ".size(".len()..])
            {
                sizes.push(val);
            }
        }
        rest = after_icon;
    }
    sizes
}

fn has_ident_boundary_before(haystack: &str, pos: usize) -> bool {
    haystack[..pos]
        .chars()
        .next_back()
        .is_none_or(|c| !(c.is_ascii_alphanumeric() || c == '_' || c == '-'))
}

fn scan_px_values_in_css_decl(decl: &str) -> Vec<f32> {
    let mut values = Vec::new();
    let bytes = decl.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i].is_ascii_digit() {
            let start = i;
            let mut saw_dot = false;
            while i < bytes.len() && (bytes[i].is_ascii_digit() || (!saw_dot && bytes[i] == b'.')) {
                if bytes[i] == b'.' {
                    saw_dot = true;
                }
                i += 1;
            }
            if decl[i..].starts_with("px")
                && let Ok(val) = decl[start..i].parse::<f32>()
            {
                values.push(val);
                i += 2;
                continue;
            }
        }
        i += 1;
    }
    values
}

fn scan_css_property_px(src: &str, property_colon: &str) -> Vec<f32> {
    let lower = src.to_ascii_lowercase();
    let mut values = Vec::new();
    let mut offset = 0;
    while let Some(rel) = lower[offset..].find(property_colon) {
        let pos = offset + rel;
        if has_ident_boundary_before(&lower, pos) {
            let after = &lower[pos + property_colon.len()..];
            let end = after.find([';', '}', '"']).unwrap_or(after.len());
            values.extend(scan_px_values_in_css_decl(&after[..end]));
        }
        offset = pos + property_colon.len();
    }
    values
}

fn has_hardcoded_hex_color_call(code: &str) -> bool {
    for marker in ["rgb(", "rgba(", "hex("] {
        let mut offset = 0;
        while let Some(rel) = code[offset..].find(marker) {
            let pos = offset + rel;
            if has_ident_boundary_before(code, pos) {
                let arg = code[pos + marker.len()..].trim_start();
                if arg.starts_with("0x") || arg.starts_with("0X") {
                    return true;
                }
            }
            offset = pos + marker.len();
        }
    }
    false
}

pub fn audit_source_str(file_name: &str, rust_src: &str) -> Vec<HouseRuleViolation> {
    audit_source_str_with_options(file_name, rust_src, AuditOptions::default())
}

pub fn audit_source_str_with_options(
    file_name: &str,
    rust_src: &str,
    options: AuditOptions,
) -> Vec<HouseRuleViolation> {
    let mut violations = Vec::new();
    let mut in_block_comment = false;
    let mut string_state = StringState::None;

    for (idx, raw_line) in rust_src.lines().enumerate() {
        let line_no = idx + 1;
        let trimmed_raw = raw_line.trim();
        if trimmed_raw.starts_with("#[cfg(test)]") {
            break;
        }

        let (with_strings, code_only) = split_code_preserving_and_masking_strings(
            raw_line,
            &mut in_block_comment,
            &mut string_state,
        );
        let snippet = with_strings.trim();
        let code_snippet = code_only.trim();
        if snippet.is_empty() {
            continue;
        }

        if let Some(bad_char) = snippet.chars().find(|&c| is_forbidden_glyph(c)) {
            violations.push(HouseRuleViolation {
                file: file_name.to_string(),
                line: line_no,
                rule: HouseRuleKind::ForbiddenEmoji,
                snippet: snippet.to_string(),
                message: format!(
                    "Forbidden emoji or placeholder glyph '{bad_char}' (U+{:04X}); use noon::Icon instead",
                    bad_char as u32
                ),
            });
        }

        let mut font_sizes = scan_call_f32_args(code_snippet, "text_size(px(");
        font_sizes.extend(scan_css_property_px(snippet, "font-size:"));
        font_sizes.extend(scan_css_property_px(snippet, "font:"));
        for font_px in font_sizes {
            let is_fractional = (font_px - font_px.round()).abs() > 1e-4;
            if is_fractional || font_px < 11.0 {
                violations.push(HouseRuleViolation {
                    file: file_name.to_string(),
                    line: line_no,
                    rule: HouseRuleKind::FractionalFontSize,
                    snippet: snippet.to_string(),
                    message: format!(
                        "Non-integer or sub-11px font size px({font_px}); use TypeScale integers (11..=28)"
                    ),
                });
            }
        }

        let has_stripe_shorthand = code_snippet.contains(".border_l_2(")
            || code_snippet.contains(".border_l_4(")
            || code_snippet.contains(".border_l_8(");
        let has_stripe_px = scan_call_f32_args(code_snippet, ".border_l(px(")
            .into_iter()
            .any(|w| w >= 2.0);
        let has_css_border_left_stripe = scan_css_property_px(snippet, "border-left:")
            .into_iter()
            .any(|w| w >= 2.0);
        if has_stripe_shorthand || has_stripe_px || has_css_border_left_stripe {
            violations.push(HouseRuleViolation {
                file: file_name.to_string(),
                line: line_no,
                rule: HouseRuleKind::LeftEdgeColorStripe,
                snippet: snippet.to_string(),
                message: "Colored left-edge stripe border is forbidden; use a 1px hairline or ProjectHue Dot".to_string(),
            });
        }

        for icon_px in scan_icon_sizes(code_snippet) {
            if icon_px > ICON_MAX_SIZE_PX {
                violations.push(HouseRuleViolation {
                    file: file_name.to_string(),
                    line: line_no,
                    rule: HouseRuleKind::OversizedIcon,
                    snippet: snippet.to_string(),
                    message: format!(
                        "Icon size {icon_px}px exceeds Noon maximum of {ICON_MAX_SIZE_PX}px"
                    ),
                });
            }
        }

        if !options.allow_raw_hex_colors && has_hardcoded_hex_color_call(code_snippet) {
            violations.push(HouseRuleViolation {
                file: file_name.to_string(),
                line: line_no,
                rule: HouseRuleKind::HardcodedHexColor,
                snippet: snippet.to_string(),
                message: "Hardcoded hex color literal is forbidden in UI code; use NoonColors semantic tokens".to_string(),
            });
        }
    }

    violations
}
