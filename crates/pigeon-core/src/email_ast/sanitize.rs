use std::cell::RefCell;
use std::rc::Rc;

use lol_html::{RewriteStrSettings, doc_comments, element, rewrite_str, text};
use url::Url;

use super::dom::{ArenaDom, DomNodeKind};

#[derive(Debug, Default, Clone)]
pub(crate) struct SanitizeMetrics {
    pub total_input_elements: usize,
    pub stripped_structural_elements: usize,
    pub stripped_tracker_count: usize,
    pub style_bytes: usize,
    pub has_media_queries: bool,
}

#[derive(Debug, Clone)]
pub(crate) struct SanitizedHtml {
    pub html: String,
    pub metrics: SanitizeMetrics,
}

pub(crate) fn sanitize_email_html(raw_html: &str) -> SanitizedHtml {
    let metrics = Rc::new(RefCell::new(SanitizeMetrics::default()));
    let rewritten = run_lol_html_prepass(raw_html, Rc::clone(&metrics))
        .unwrap_or_else(|_| raw_html.to_string());
    let bounded = super::dom::flatten_html_if_deep(&rewritten);
    let cleaned = run_ammonia_whitelist(&bounded);
    let final_metrics = metrics.borrow().clone();

    SanitizedHtml {
        html: cleaned,
        metrics: final_metrics,
    }
}

fn run_lol_html_prepass(
    raw_html: &str,
    metrics: Rc<RefCell<SanitizeMetrics>>,
) -> Result<String, lol_html::errors::RewritingError> {
    let m_count = Rc::clone(&metrics);
    let m_style = Rc::clone(&metrics);
    let m_structural = Rc::clone(&metrics);
    let m_img = Rc::clone(&metrics);
    let m_hidden = Rc::clone(&metrics);

    let settings = RewriteStrSettings::new()
        .append_document_content_handler(doc_comments!(|c| {
            c.remove();
            Ok(())
        }))
        .append_element_content_handler(element!("*", move |el| {
            m_count.borrow_mut().total_input_elements += 1;
            let tag = el.tag_name();
            if matches!(
                tag.as_str(),
                "head" | "title" | "meta" | "link" | "script" | "noscript" | "xml"
            ) {
                el.remove();
                return Ok(());
            }
            Ok(())
        }))
        .append_element_content_handler(element!("style", |el| {
            el.remove_and_keep_content();
            Ok(())
        }))
        .append_element_content_handler(text!("style", move |chunk| {
            let s = chunk.as_str();
            let mut m = m_style.borrow_mut();
            m.style_bytes += s.len();
            if s.to_ascii_lowercase().contains("@media") {
                m.has_media_queries = true;
            }
            chunk.remove();
            Ok(())
        }))
        .append_element_content_handler(element!("iframe, object, embed, form, svg", move |el| {
            m_structural.borrow_mut().stripped_structural_elements += 1;
            el.remove();
            Ok(())
        }))
        .append_element_content_handler(element!("[hidden], [style]", move |el| {
            if el.tag_name() == "img" {
                return Ok(());
            }
            let hidden_attr = el.has_attribute("hidden");
            let hidden_style = el
                .get_attribute("style")
                .is_some_and(|style| is_hidden_inline_style(&style));
            if hidden_attr || hidden_style {
                m_hidden.borrow_mut().stripped_structural_elements += 1;
                el.remove();
            }
            Ok(())
        }))
        .append_element_content_handler(element!("img", move |el| {
            let src = el.get_attribute("src").unwrap_or_default();
            let width = el.get_attribute("width");
            let height = el.get_attribute("height");
            let style = el.get_attribute("style");
            if is_tracking_pixel(&src, width.as_deref(), height.as_deref(), style.as_deref()) {
                m_img.borrow_mut().stripped_tracker_count += 1;
                el.remove();
                return Ok(());
            }
            if let Some(style_val) = style.as_deref() {
                if width.is_none()
                    && let Some(w) = parse_style_px(style_val, "width")
                {
                    let _ = el.set_attribute("width", &w.to_string());
                }
                if height.is_none()
                    && let Some(h) = parse_style_px(style_val, "height")
                {
                    let _ = el.set_attribute("height", &h.to_string());
                }
            }
            Ok(())
        }))
        .append_element_content_handler(element!(
            ".gmail_quote, .gmail_extra, .yahoo_quoted, blockquote[type='cite']",
            |el| {
                let _ = el.set_attribute("data-pim-role", "quote");
                Ok(())
            }
        ))
        .append_element_content_handler(element!("#appendonsend", |el| {
            let _ = el.set_attribute("data-pim-role", "quote-boundary");
            Ok(())
        }))
        .append_element_content_handler(element!("#divRplyFwdMsg, .OutlookMessageHeader", |el| {
            let _ = el.set_attribute("data-pim-role", "quote-header");
            Ok(())
        }))
        .append_element_content_handler(element!(
            ".gmail_signature, .signature, .pigeon-signature, [data-smartmail='gmail_signature']",
            |el| {
                let _ = el.set_attribute("data-pim-role", "signature");
                Ok(())
            }
        ))
        .append_element_content_handler(element!("td[style], a[style]", |el| {
            if let Some(style) = el.get_attribute("style")
                && is_cta_button_style(&style, el.tag_name() == "a")
            {
                let _ = el.set_attribute("data-pim-cta", "1");
            }
            Ok(())
        }))
        .append_element_content_handler(element!("code[class]", |el| {
            if let Some(class_attr) = el.get_attribute("class")
                && let Some(lang) = extract_code_language(&class_attr)
            {
                let _ = el.set_attribute("data-pim-lang", &lang);
            }
            Ok(())
        }));

    rewrite_str(raw_html, settings)
}

const HTML_NAMESPACE: &str = "http://www.w3.org/1999/xhtml";

fn is_allowed_sanitized_tag(tag: &str) -> bool {
    matches!(
        tag,
        "h1" | "h2"
            | "h3"
            | "h4"
            | "h5"
            | "h6"
            | "p"
            | "div"
            | "span"
            | "br"
            | "hr"
            | "a"
            | "strong"
            | "b"
            | "em"
            | "i"
            | "u"
            | "s"
            | "del"
            | "strike"
            | "code"
            | "pre"
            | "ul"
            | "ol"
            | "li"
            | "blockquote"
            | "table"
            | "thead"
            | "tbody"
            | "tfoot"
            | "tr"
            | "th"
            | "td"
            | "img"
    )
}

fn is_clean_content_tag(tag: &str) -> bool {
    matches!(
        tag,
        "script" | "style" | "noscript" | "iframe" | "object" | "svg" | "xml" | "head" | "title"
    )
}

fn is_void_sanitized_tag(tag: &str) -> bool {
    matches!(tag, "br" | "hr" | "img")
}

fn is_allowed_sanitized_attr(tag: &str, attr: &str) -> bool {
    if attr == "data-pim-role" {
        return true;
    }
    match tag {
        "a" => matches!(attr, "href" | "title" | "aria-label" | "data-pim-cta"),
        "img" => matches!(attr, "src" | "alt" | "title" | "width" | "height"),
        "td" => matches!(attr, "colspan" | "rowspan" | "data-pim-cta"),
        "th" => matches!(attr, "colspan" | "rowspan"),
        "code" => attr == "data-pim-lang",
        _ => false,
    }
}

fn is_allowed_sanitized_url(raw: &str) -> bool {
    let cleaned: String = raw
        .chars()
        .filter(|ch| !ch.is_ascii_control())
        .collect::<String>();
    let trimmed = cleaned.trim();
    if trimmed.is_empty() {
        return true;
    }
    match Url::parse(trimmed) {
        Ok(parsed) => matches!(parsed.scheme(), "http" | "https" | "mailto" | "cid"),
        Err(url::ParseError::RelativeUrlWithoutBase) => {
            if trimmed.starts_with("//") {
                return false;
            }
            let prefix = trimmed.split(['/', '?', '#']).next().unwrap_or("");
            !prefix.contains(':')
        }
        Err(_) => false,
    }
}

fn push_html_escaped_text(out: &mut String, text: &str) {
    for ch in text.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '\u{00A0}' => out.push_str("&nbsp;"),
            _ => out.push(ch),
        }
    }
}

fn push_html_escaped_attr(out: &mut String, value: &str) {
    for ch in value.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '"' => out.push_str("&quot;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '\u{00A0}' => out.push_str("&nbsp;"),
            _ => out.push(ch),
        }
    }
}

/// Linear-time HTML5 whitelist sanitizer avoiding `html5ever::serialize::write_escaped`'s
/// quadratic scan on runs of bare `&` / `0xC2` bytes.
fn run_ammonia_whitelist(html: &str) -> String {
    let dom = ArenaDom::parse_fragment_no_script(html);
    let root = dom.node(0).children.first().copied().unwrap_or(0);

    enum Step<'a> {
        Enter(usize),
        Close(&'a str),
    }

    let mut out = String::with_capacity(html.len().min(64 * 1024));
    let mut stack: Vec<Step<'_>> = dom
        .node(root)
        .children
        .iter()
        .rev()
        .map(|&id| Step::Enter(id))
        .collect();

    while let Some(step) = stack.pop() {
        match step {
            Step::Close(tag) => {
                out.push_str("</");
                out.push_str(tag);
                out.push('>');
            }
            Step::Enter(id) => match &dom.node(id).kind {
                DomNodeKind::Text(text) => push_html_escaped_text(&mut out, text),
                DomNodeKind::Comment => {}
                DomNodeKind::Document => {
                    for &child in dom.node(id).children.iter().rev() {
                        stack.push(Step::Enter(child));
                    }
                }
                DomNodeKind::Element(el) => {
                    if &*el.name.ns != HTML_NAMESPACE {
                        continue;
                    }
                    let tag = el.name.local.as_ref();
                    if is_clean_content_tag(tag) {
                        continue;
                    }
                    if !is_allowed_sanitized_tag(tag) {
                        for &child in dom.node(id).children.iter().rev() {
                            stack.push(Step::Enter(child));
                        }
                        continue;
                    }
                    out.push('<');
                    out.push_str(tag);
                    for (name, value) in &el.attrs {
                        let lower_name = name.to_ascii_lowercase();
                        if !is_allowed_sanitized_attr(tag, &lower_name) {
                            continue;
                        }
                        if matches!((tag, lower_name.as_str()), ("a", "href") | ("img", "src"))
                            && !is_allowed_sanitized_url(value)
                        {
                            continue;
                        }
                        out.push(' ');
                        out.push_str(&lower_name);
                        out.push_str("=\"");
                        push_html_escaped_attr(&mut out, value);
                        out.push('"');
                    }
                    if tag == "a" {
                        out.push_str(" rel=\"noopener noreferrer\"");
                    }
                    out.push('>');
                    if !is_void_sanitized_tag(tag) {
                        stack.push(Step::Close(tag));
                        for &child in dom.node(id).children.iter().rev() {
                            stack.push(Step::Enter(child));
                        }
                    }
                }
            },
        }
    }

    out
}

fn is_hidden_inline_style(style: &str) -> bool {
    let mut overflow_hidden = false;
    let mut max_height_zero = false;
    let mut max_width_zero = false;
    let mut height_zero = false;
    let mut width_zero = false;
    let mut color_transparent = false;
    let mut tiny_font = false;

    for decl in style.split(';') {
        let Some((raw_prop, raw_val)) = decl.split_once(':') else {
            continue;
        };
        let prop = compact_css(raw_prop);
        let val = compact_css(raw_val);
        let val = val.trim_end_matches("!important");
        match prop.as_str() {
            "display" if val == "none" => return true,
            "visibility" if val == "hidden" => return true,
            "mso-hide" if val == "all" => return true,
            "opacity" if is_zero_css_number(val) => return true,
            "font-size" if is_zero_css_length(val) => return true,
            "font-size" if parse_px_dimension(val) == Some(1) => tiny_font = true,
            "color" if val == "transparent" => color_transparent = true,
            "overflow" if val == "hidden" => overflow_hidden = true,
            "max-height" if is_zero_css_length(val) => max_height_zero = true,
            "max-width" if is_zero_css_length(val) => max_width_zero = true,
            "height" if is_zero_css_length(val) => height_zero = true,
            "width" if is_zero_css_length(val) => width_zero = true,
            _ => {}
        }
    }

    (max_height_zero && overflow_hidden)
        || (max_width_zero && overflow_hidden)
        || (height_zero && overflow_hidden)
        || (width_zero && overflow_hidden)
        || (tiny_font && color_transparent)
}

fn is_zero_css_number(val: &str) -> bool {
    let stripped = val.trim_end_matches('%');
    !stripped.is_empty() && stripped.parse::<f32>().ok().is_some_and(|n| n == 0.0)
}

fn is_zero_css_length(val: &str) -> bool {
    let stripped = val
        .trim_end_matches("px")
        .trim_end_matches("pt")
        .trim_end_matches("em")
        .trim_end_matches("rem")
        .trim_end_matches('%');
    !stripped.is_empty() && stripped.parse::<f32>().ok().is_some_and(|n| n == 0.0)
}

fn is_cta_button_style(style: &str, is_anchor: bool) -> bool {
    let mut has_bg = false;
    let mut has_full_border = false;
    let mut has_border_radius = false;
    let mut has_padding = false;
    let mut has_inline_block = false;

    for decl in style.split(';') {
        let Some((raw_prop, raw_val)) = decl.split_once(':') else {
            continue;
        };
        let prop = compact_css(raw_prop);
        let stripped_raw = strip_important(raw_val);
        let val = compact_css(stripped_raw);
        match prop.as_str() {
            "background-color" if !val.is_empty() && val != "transparent" && val != "none" => {
                has_bg = true;
            }
            "background" if val.starts_with('#') || val.starts_with("rgb") => has_bg = true,
            "border" if is_visible_border(stripped_raw) => has_full_border = true,
            "border-radius" if !is_zero_css_shorthand(stripped_raw) => has_border_radius = true,
            "padding" | "padding-left" | "padding-right" | "padding-top" | "padding-bottom"
                if !is_zero_css_shorthand(stripped_raw) =>
            {
                has_padding = true;
            }
            "display" if val == "inline-block" => has_inline_block = true,
            _ => {}
        }
    }

    let has_shape = has_border_radius || has_padding;
    (has_bg && has_shape)
        || (has_full_border && has_shape)
        || (is_anchor && has_inline_block && has_padding)
}

fn strip_important(raw_val: &str) -> &str {
    let trimmed = raw_val.trim();
    if let Some(split) = trimmed.len().checked_sub(10)
        && let Some((prefix, suffix)) = trimmed.split_at_checked(split)
        && suffix.eq_ignore_ascii_case("!important")
    {
        prefix.trim()
    } else {
        trimmed
    }
}

fn is_zero_css_shorthand(raw_val: &str) -> bool {
    let mut saw_token = false;
    for token in raw_val.split_whitespace() {
        saw_token = true;
        if !is_zero_css_length(&token.to_ascii_lowercase()) {
            return false;
        }
    }
    saw_token
}

fn is_visible_border(raw_val: &str) -> bool {
    let tokens: Vec<String> = raw_val
        .split_whitespace()
        .map(str::to_ascii_lowercase)
        .collect();
    if tokens.is_empty() {
        return false;
    }
    if tokens.iter().any(|t| t == "none" || t == "hidden") {
        return false;
    }
    !tokens.iter().all(|t| is_zero_css_length(t))
        && !tokens.first().is_some_and(|t| is_zero_css_length(t))
}

fn compact_css(style: &str) -> String {
    style
        .chars()
        .filter(|ch| !ch.is_ascii_whitespace())
        .map(|ch| ch.to_ascii_lowercase())
        .collect()
}

fn extract_code_language(class_attr: &str) -> Option<String> {
    class_attr.split_whitespace().find_map(|token| {
        token
            .strip_prefix("language-")
            .or_else(|| token.strip_prefix("lang-"))
            .filter(|lang| {
                !lang.is_empty()
                    && lang
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
            })
            .map(|lang| lang.to_ascii_lowercase())
    })
}

pub(super) fn is_tracking_pixel(
    src: &str,
    width_attr: Option<&str>,
    height_attr: Option<&str>,
    style_attr: Option<&str>,
) -> bool {
    if style_attr.is_some_and(is_hidden_inline_style) {
        return true;
    }

    let w = width_attr
        .and_then(parse_px_dimension)
        .or_else(|| style_attr.and_then(|s| parse_style_px(s, "width")));
    let h = height_attr
        .and_then(parse_px_dimension)
        .or_else(|| style_attr.and_then(|s| parse_style_px(s, "height")));

    if w.is_some_and(|px| px <= 1) || h.is_some_and(|px| px <= 1) {
        return true;
    }

    let Ok(parsed) = Url::parse(src.trim()) else {
        return false;
    };
    if !matches!(parsed.scheme(), "http" | "https") {
        return false;
    }

    let host = parsed.host_str().unwrap_or_default().to_ascii_lowercase();
    let path_and_query = format!(
        "{}?{}",
        parsed.path().to_ascii_lowercase(),
        parsed.query().unwrap_or_default().to_ascii_lowercase()
    );

    const TRACKER_HOSTS: &[&str] = &[
        "track.hubspot.com",
        "t.sidekickopen",
        "open.mailchimp.com",
        "list-manage.com",
        "sendgrid.net",
        "mailgun.org",
        "doubleclick.net",
        "google-analytics.com",
        "pixel.monitor1.returnpath.net",
        "links.iterable.com",
        "trk.klclick.com",
    ];

    if TRACKER_HOSTS.iter().any(|domain| host.contains(domain))
        && (path_and_query.contains("/open")
            || path_and_query.contains("/wf/open")
            || path_and_query.contains("/track/open")
            || path_and_query.contains("/o/")
            || path_and_query.contains("/collect")
            || host.starts_with("track.")
            || host.starts_with("pixel."))
    {
        return true;
    }

    path_and_query.contains("/track/open")
        || path_and_query.contains("/pixel.gif")
        || path_and_query.contains("/spacer.gif")
}

pub(crate) fn parse_px_dimension(raw: &str) -> Option<u32> {
    let trimmed = raw
        .trim()
        .to_ascii_lowercase()
        .trim_end_matches("px")
        .trim()
        .to_string();
    if trimmed.is_empty() || trimmed.ends_with('%') {
        return None;
    }
    trimmed
        .parse::<f32>()
        .ok()
        .map(|v| v.max(0.0).round() as u32)
}

fn parse_style_px(style: &str, prop: &str) -> Option<u32> {
    let prefix = format!("{prop}:");
    for decl in style.split(';') {
        let compact = compact_css(decl);
        if let Some(val) = compact.strip_prefix(&prefix) {
            return parse_px_dimension(val);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bare_ampersand_flood_512kb_sanitizes_in_linear_time() {
        let flood = "&".repeat(512 * 1024);
        let t0 = std::time::Instant::now();
        let sanitized = sanitize_email_html(&flood);
        let elapsed = t0.elapsed();
        assert!(
            elapsed < std::time::Duration::from_millis(100),
            "sanitize_email_html on 512 KB bare '&' took {elapsed:?}"
        );
        assert_eq!(sanitized.html.len(), 512 * 1024 * 5);
    }

    #[test]
    fn html_attribute_serialization_escapes_angle_brackets() {
        let input = r#"<a href="https://example.com" title="a < b & c > d">link</a>"#;
        let sanitized = sanitize_email_html(input);
        assert!(
            sanitized
                .html
                .contains(r#"title="a &lt; b &amp; c &gt; d""#),
            "expected escaped angle brackets in attribute, got: {}",
            sanitized.html
        );
    }
}
