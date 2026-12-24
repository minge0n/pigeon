use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;

use lol_html::{RewriteStrSettings, doc_comments, element, rewrite_str, text};
use url::Url;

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
    let cleaned = run_ammonia_whitelist(&rewritten);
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
                "head" | "title" | "meta" | "link" | "script" | "noscript"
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
            ".gmail_signature, .signature, [data-smartmail='gmail_signature']",
            |el| {
                let _ = el.set_attribute("data-pim-role", "signature");
                Ok(())
            }
        ))
        .append_element_content_handler(element!("td[style], a[style]", |el| {
            if let Some(style) = el.get_attribute("style")
                && is_cta_button_style(&style)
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

fn run_ammonia_whitelist(html: &str) -> String {
    let tags: HashSet<&str> = [
        "h1",
        "h2",
        "h3",
        "h4",
        "h5",
        "h6",
        "p",
        "div",
        "span",
        "br",
        "hr",
        "a",
        "strong",
        "b",
        "em",
        "i",
        "u",
        "s",
        "del",
        "strike",
        "code",
        "pre",
        "ul",
        "ol",
        "li",
        "blockquote",
        "table",
        "thead",
        "tbody",
        "tfoot",
        "tr",
        "th",
        "td",
        "img",
    ]
    .into_iter()
    .collect();

    let mut tag_attributes: HashMap<&str, HashSet<&str>> = HashMap::new();
    tag_attributes.insert("a", ["href", "title", "data-pim-cta"].into_iter().collect());
    tag_attributes.insert(
        "img",
        ["src", "alt", "title", "width", "height"]
            .into_iter()
            .collect(),
    );
    tag_attributes.insert(
        "td",
        ["colspan", "rowspan", "data-pim-cta"].into_iter().collect(),
    );
    tag_attributes.insert("th", ["colspan", "rowspan"].into_iter().collect());
    tag_attributes.insert("code", ["data-pim-lang"].into_iter().collect());

    let url_schemes: HashSet<&str> = ["http", "https", "mailto", "cid"].into_iter().collect();

    let mut builder = ammonia::Builder::empty();
    builder
        .tags(tags)
        .tag_attributes(tag_attributes)
        .add_generic_attributes(["data-pim-role"])
        .url_schemes(url_schemes)
        .strip_comments(true)
        .clean_content_tags(
            ["script", "style", "noscript", "iframe", "object", "svg"]
                .into_iter()
                .collect(),
        );

    builder.clean(html).to_string()
}

fn is_hidden_inline_style(style: &str) -> bool {
    let normalized = compact_css(style);
    normalized.contains("display:none")
        || normalized.contains("visibility:hidden")
        || normalized.contains("opacity:0;")
        || normalized.ends_with("opacity:0")
        || normalized.contains("mso-hide:all")
        || (normalized.contains("max-height:0") && normalized.contains("overflow:hidden"))
        || (normalized.contains("font-size:0") && normalized.contains("line-height:0"))
}

fn is_cta_button_style(style: &str) -> bool {
    let normalized = compact_css(style);
    let has_bg = normalized.contains("background-color:") || normalized.contains("background:#");
    let has_shape = normalized.contains("border-radius:") || normalized.contains("padding:");
    has_bg && has_shape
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
