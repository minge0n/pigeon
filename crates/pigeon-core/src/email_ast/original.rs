use std::cell::{Cell, RefCell};
use std::rc::Rc;

use lol_html::html_content::Element;
use lol_html::{RewriteStrSettings, doc_comments, element, rewrite_str, text};

use super::sanitize::{is_tracking_pixel, sanitize_email_html};

const SVG_NAMESPACE: &str = "http://www.w3.org/2000/svg";
const DARK_COLOR_SCHEME_CSS: &str = ":root { color-scheme: light dark; }\n";
const ALLOWED_SVG_ELEMENTS: [&str; 31] = [
    "svg",
    "path",
    "rect",
    "circle",
    "ellipse",
    "line",
    "polyline",
    "polygon",
    "g",
    "defs",
    "lineargradient",
    "radialgradient",
    "stop",
    "clippath",
    "mask",
    "symbol",
    "use",
    "tspan",
    "text",
    "pattern",
    "filter",
    "feblend",
    "fecolormatrix",
    "fecomposite",
    "fedropshadow",
    "feflood",
    "fegaussianblur",
    "feimage",
    "femerge",
    "femergenode",
    "feoffset",
];

/// The attributes of `<html>` and `<body>` that change how a message looks.
const PAGE_ATTRIBUTES: [&str; 11] = [
    "style",
    "class",
    "id",
    "dir",
    "lang",
    "bgcolor",
    "text",
    "link",
    "vlink",
    "alink",
    "background",
];
const COLOR_ATTRIBUTES: [&str; 5] = ["bgcolor", "color", "text", "link", "background"];
const COLOR_PROPERTIES: [&str; 4] = [
    "color",
    "background",
    "background-color",
    "background-image",
];
/// Values that leave the color of the page as it is.
const NEUTRAL_COLORS: [&str; 7] = [
    "inherit",
    "initial",
    "unset",
    "revert",
    "currentcolor",
    "transparent",
    "none",
];

/// A message as its sender designed it, without anything that could run, submit, or track. Unlike
/// [`super::EmailAst::sanitized_html`] it keeps style sheets, colors, and layout, so only a view
/// that blocks scripts and network access may show it.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct OriginalHtml {
    pub title: Option<String>,
    /// The style sheets of the message, in order.
    pub css: String,
    /// The attributes for `<html>` and `<body>`, ready to follow the tag name.
    pub html_attributes: String,
    pub body_attributes: String,
    pub body: String,
    /// Whether the sender chose a text color or a background anywhere.
    pub styles_colors: bool,
}

impl OriginalHtml {
    pub fn read(raw_html: &str) -> Self {
        Self::rewrite(raw_html).unwrap_or_else(|_| Self {
            body: sanitize_email_html(raw_html).html,
            ..Self::default()
        })
    }

    fn rewrite(raw_html: &str) -> Result<Self, lol_html::errors::RewritingError> {
        let page = Rc::new(RefCell::new(Self::default()));
        let dark_color_scheme_meta = Rc::new(Cell::new(false));
        let capturing_title = Rc::new(Cell::new(false));
        let (
            titled,
            styled,
            framed,
            colored,
            dark_meta,
            title_flag_text,
            title_flag_html,
            title_flag_svg,
        ) = (
            Rc::clone(&page),
            Rc::clone(&page),
            Rc::clone(&page),
            Rc::clone(&page),
            Rc::clone(&dark_color_scheme_meta),
            Rc::clone(&capturing_title),
            Rc::clone(&capturing_title),
            Rc::clone(&capturing_title),
        );

        let settings = RewriteStrSettings::new()
            .append_document_content_handler(doc_comments!(|comment| {
                comment.remove();
                Ok(())
            }))
            .append_element_content_handler(element!("title", move |_| {
                title_flag_html.set(true);
                Ok(())
            }))
            .append_element_content_handler(element!("svg title", move |_| {
                title_flag_svg.set(false);
                Ok(())
            }))
            .append_element_content_handler(text!("title", move |chunk| {
                if title_flag_text.get() {
                    titled
                        .borrow_mut()
                        .title
                        .get_or_insert_default()
                        .push_str(chunk.as_str());
                }
                Ok(())
            }))
            .append_element_content_handler(text!("style", move |chunk| {
                let css = &mut styled.borrow_mut().css;
                css.push_str(chunk.as_str());
                if chunk.last_in_text_node() {
                    css.push('\n');
                }
                Ok(())
            }))
            .append_element_content_handler(element!("svg desc", |el| {
                el.remove();
                Ok(())
            }))
            .append_element_content_handler(element!("*", move |el| {
                colored.borrow_mut().styles_colors |= chooses_colors(el);
                let tag = el.tag_name();
                if tag == "title" {
                    el.remove();
                    return Ok(());
                }
                if el.namespace_uri() == SVG_NAMESPACE {
                    sanitize_svg_element(el);
                    return Ok(());
                }
                match tag.as_str() {
                    "script" | "noscript" | "iframe" | "frame" | "frameset" | "object"
                    | "embed" | "applet" | "math" | "template" | "style" | "link" | "base"
                    | "input" | "select" | "textarea" | "audio" | "video" | "xml"
                    | "foreignobject" | "animate" | "animatemotion" | "animatetransform"
                    | "set" => el.remove(),
                    "meta" => {
                        if meta_declares_dark_color_scheme(el) {
                            dark_meta.set(true);
                        }
                        el.remove();
                    }
                    "head" | "form" => el.remove_and_keep_content(),
                    "html" => {
                        framed.borrow_mut().html_attributes = page_attributes(el);
                        el.remove_and_keep_content();
                    }
                    "body" => {
                        framed.borrow_mut().body_attributes = page_attributes(el);
                        el.remove_and_keep_content();
                    }
                    "img" if is_tracking_image(el) => el.remove(),
                    _ => drop_active_attributes(el),
                }
                Ok(())
            }));
        let body = rewrite_str(raw_html, settings)?;

        let mut page = Rc::try_unwrap(page)
            .map(RefCell::into_inner)
            .unwrap_or_else(|page| page.borrow().clone());
        if dark_color_scheme_meta.get() {
            page.css.insert_str(0, DARK_COLOR_SCHEME_CSS);
        }
        page.styles_colors |= declares_colors(&page.css);
        page.title = page
            .title
            .map(|title| title.trim().to_string())
            .filter(|title| !title.is_empty());
        page.body = body;
        Ok(page)
    }
}

/// Sanitizes an HTML fragment (such as a reusable HTML signature) while preserving safe inline
/// formatting, tables, links, colors, and images. Strips scripts, event handlers, active URIs,
/// and outer document wrappers.
pub fn sanitize_html_fragment(raw_html: &str) -> String {
    let settings = RewriteStrSettings::new()
        .append_document_content_handler(doc_comments!(|comment| {
            comment.remove();
            Ok(())
        }))
        .append_element_content_handler(element!("*", |el| {
            match el.tag_name().as_str() {
                "script" | "noscript" | "iframe" | "frame" | "frameset" | "object" | "embed"
                | "applet" | "svg" | "math" | "template" | "title" | "style" | "meta" | "link"
                | "base" | "input" | "select" | "textarea" | "audio" | "video" | "xml" => {
                    el.remove()
                }
                "html" | "head" | "body" | "form" => el.remove_and_keep_content(),
                _ => drop_active_attributes(el),
            }
            Ok(())
        }));
    rewrite_str(raw_html, settings)
        .unwrap_or_else(|_| sanitize_email_html(raw_html).html)
        .trim()
        .to_string()
}

fn page_attributes(el: &Element<'_, '_>) -> String {
    el.attributes()
        .iter()
        .filter(|attribute| {
            let name = attribute.name();
            PAGE_ATTRIBUTES.contains(&name.as_str())
                && !(name == "background" && is_active_url(&attribute.value()))
        })
        .map(|attribute| {
            let value = attribute.value().replace('"', "&quot;");
            format!(" {}=\"{value}\"", attribute.name())
        })
        .collect()
}

fn meta_declares_dark_color_scheme(el: &Element<'_, '_>) -> bool {
    let Some(name) = el.get_attribute("name") else {
        return false;
    };
    let name = name.trim();
    let is_color_scheme = name.eq_ignore_ascii_case("color-scheme")
        || name.eq_ignore_ascii_case("supported-color-schemes")
        || name.eq_ignore_ascii_case("color-schemes")
        || name.eq_ignore_ascii_case("supported-color-scheme");
    if !is_color_scheme {
        return false;
    }
    el.get_attribute("content").is_some_and(|content| {
        content
            .split_ascii_whitespace()
            .any(|token| token.eq_ignore_ascii_case("dark"))
    })
}

fn sanitize_svg_element(el: &mut Element<'_, '_>) {
    let tag = el.tag_name();
    if !ALLOWED_SVG_ELEMENTS.contains(&tag.as_str()) {
        el.remove();
        return;
    }

    let mut has_local_href = false;
    let mut has_non_local_href = false;
    let to_remove: Vec<String> = el
        .attributes()
        .iter()
        .filter_map(|attribute| {
            let name = attribute.name();
            let value = attribute.value();
            if name.starts_with("on") || matches!(name.as_str(), "ping" | "autofocus") {
                return Some(name);
            }
            if matches!(name.as_str(), "href" | "xlink:href") {
                if is_local_svg_fragment(&value) {
                    has_local_href = true;
                    return None;
                }
                has_non_local_href = true;
                return Some(name);
            }
            if matches!(
                name.as_str(),
                "fill"
                    | "stroke"
                    | "clip-path"
                    | "mask"
                    | "filter"
                    | "marker-start"
                    | "marker-mid"
                    | "marker-end"
            ) && has_non_local_url_reference(&value)
            {
                return Some(name);
            }
            None
        })
        .collect();

    if (tag == "feimage" && has_non_local_href)
        || (tag == "use" && has_non_local_href && !has_local_href)
    {
        el.remove();
        return;
    }

    for name in to_remove {
        el.remove_attribute(&name);
    }
}

fn is_local_svg_fragment(value: &str) -> bool {
    let trimmed = value.trim();
    trimmed.starts_with('#')
        && trimmed.len() > 1
        && !trimmed
            .chars()
            .any(|c| c.is_ascii_control() || c.is_ascii_whitespace())
}

fn has_non_local_url_reference(value: &str) -> bool {
    let lower = value.to_ascii_lowercase();
    let mut rest = lower.as_str();
    while let Some(pos) = rest.find("url(") {
        let after = &rest[pos + 4..];
        let target = after
            .trim_start()
            .trim_start_matches(['\'', '"'])
            .trim_start();
        if !target.starts_with('#') {
            return true;
        }
        rest = after;
    }
    false
}

fn is_tracking_image(el: &Element<'_, '_>) -> bool {
    is_tracking_pixel(
        &el.get_attribute("src").unwrap_or_default(),
        el.get_attribute("width").as_deref(),
        el.get_attribute("height").as_deref(),
        el.get_attribute("style").as_deref(),
    )
}

fn is_active_url(value: &str) -> bool {
    let normalized: String = value
        .chars()
        .filter(|c| !c.is_ascii_control())
        .collect::<String>()
        .trim_start()
        .to_ascii_lowercase();
    normalized.starts_with("javascript:")
        || normalized.starts_with("vbscript:")
        || normalized.starts_with("data:text/html")
}

fn sanitize_srcset(raw: &str) -> Option<String> {
    let mut kept = Vec::new();
    let mut rest = raw;

    while !rest.is_empty() {
        rest = rest.trim_start_matches(|c: char| c.is_ascii_whitespace() || c == ',');
        if rest.is_empty() {
            break;
        }

        let url_end = rest
            .find(|c: char| c.is_ascii_whitespace())
            .unwrap_or(rest.len());
        let raw_url = &rest[..url_end];
        rest = &rest[url_end..];

        let (url, descriptor) = if raw_url.ends_with(',') {
            (raw_url.trim_end_matches(','), "")
        } else {
            rest = rest.trim_start_matches(|c: char| c.is_ascii_whitespace());
            let mut in_parens = false;
            let mut desc_end = rest.len();
            for (i, ch) in rest.char_indices() {
                match ch {
                    '(' => in_parens = true,
                    ')' => in_parens = false,
                    ',' if !in_parens => {
                        desc_end = i;
                        break;
                    }
                    _ => {}
                }
            }
            let desc = rest[..desc_end].trim_end_matches(|c: char| c.is_ascii_whitespace());
            rest = rest.get(desc_end..).unwrap_or("");
            if let Some(after_comma) = rest.strip_prefix(',') {
                rest = after_comma;
            }
            (raw_url, desc)
        };

        if url.is_empty() || is_active_url(url) {
            continue;
        }
        if descriptor.is_empty() {
            kept.push(url.to_string());
        } else {
            kept.push(format!("{url} {descriptor}"));
        }
    }

    if kept.is_empty() {
        None
    } else {
        Some(kept.join(", "))
    }
}

fn drop_active_attributes(el: &mut Element<'_, '_>) {
    let allows_srcset = matches!(el.tag_name().as_str(), "img" | "source");
    let mut updated_srcset: Option<Option<String>> = None;

    let active: Vec<String> = el
        .attributes()
        .iter()
        .filter(|attribute| {
            let name = attribute.name();
            if name == "srcset" {
                if !allows_srcset {
                    return true;
                }
                let raw = attribute.value();
                match sanitize_srcset(&raw) {
                    Some(clean) if clean != raw => updated_srcset = Some(Some(clean)),
                    Some(_) => {}
                    None => updated_srcset = Some(None),
                }
                return false;
            }
            let runs_script = matches!(
                name.as_str(),
                "href" | "src" | "action" | "xlink:href" | "background"
            ) && is_active_url(&attribute.value());
            name.starts_with("on") || matches!(name.as_str(), "ping" | "autofocus") || runs_script
        })
        .map(|attribute| attribute.name())
        .collect();

    for name in active {
        el.remove_attribute(&name);
    }

    match updated_srcset {
        Some(Some(clean)) => {
            let _ = el.set_attribute("srcset", &clean);
        }
        Some(None) => el.remove_attribute("srcset"),
        None => {}
    }
}

fn chooses_colors(el: &Element<'_, '_>) -> bool {
    let is_chosen = |value: &str| {
        let value = value.trim().to_ascii_lowercase();
        !value.is_empty() && !NEUTRAL_COLORS.contains(&value.as_str())
    };
    COLOR_ATTRIBUTES.iter().any(|name| {
        el.get_attribute(name)
            .is_some_and(|value| is_chosen(&value))
    }) || el
        .get_attribute("style")
        .is_some_and(|style| declares_colors(&style))
}

/// Whether CSS, a whole style sheet or one `style` attribute, sets a text color or a background.
fn declares_colors(css: &str) -> bool {
    css.split(['{', '}', ';']).any(|declaration| {
        let Some((property, value)) = declaration.split_once(':') else {
            return false;
        };
        let property = property.trim().to_ascii_lowercase();
        let value = value.trim().to_ascii_lowercase();
        let value = value.trim_end_matches("!important").trim_end();
        COLOR_PROPERTIES.contains(&property.as_str())
            && !value.is_empty()
            && !NEUTRAL_COLORS.contains(&value)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_design_of_a_message_survives_and_everything_active_goes() {
        let page = OriginalHtml::read(
            r##"<!doctype html><html dir="ltr"><head><title> News </title>
            <meta http-equiv="refresh" content="0;url=https://evil.example">
            <link rel="stylesheet" href="https://evil.example/a.css"><base href="https://evil.example">
            <style>body{font-family:serif} .lead{color:#333}</style></head>
            <body bgcolor="#f6f6f6" onload="run()" style="margin:0">
            <p class="lead" onclick="run()">Hello</p>
            <a href="javascript:run()">x</a>
            <form action="https://evil.example"><b>Kept</b><input name="q"></form>
            <img src="https://cdn.example/a.png" srcset="https://cdn.example/a2.png 2x">
            <img src="https://cdn.example/open.gif" width="1" height="1">
            <script>run()</script></body></html>"##,
        );

        assert_eq!(page.title.as_deref(), Some("News"));
        assert!(page.css.contains(".lead{color:#333}"));
        assert_eq!(page.html_attributes, " dir=\"ltr\"");
        assert_eq!(
            page.body_attributes,
            " bgcolor=\"#f6f6f6\" style=\"margin:0\""
        );
        assert!(page.body.contains("<p class=\"lead\">Hello</p>"));
        assert!(page.body.contains("<b>Kept</b>"));
        assert!(page.body.contains(
            "<img src=\"https://cdn.example/a.png\" srcset=\"https://cdn.example/a2.png 2x\">"
        ));
        for gone in ["script", "run()", "evil.example", "open.gif"] {
            assert!(!page.body.contains(gone), "{gone} is still there");
        }
    }

    #[test]
    fn color_scheme_meta_preserves_dark_mode_declaration_in_css() {
        let page = OriginalHtml::read(
            r##"<!doctype html><html><head>
            <meta name="color-scheme" content="light dark">
            <meta name="supported-color-schemes" content="light dark">
            <style>.copy { font-size: 15px; }</style>
            </head><body><p class="copy">Hello</p></body></html>"##,
        );

        assert!(!page.body.contains("<meta"));
        assert!(
            page.css
                .starts_with(":root { color-scheme: light dark; }\n")
        );
        assert_eq!(
            page.css.matches("color-scheme: light dark").count(),
            1,
            "duplicate color-scheme meta tags should emit only one root declaration"
        );
        assert!(page.css.contains(".copy { font-size: 15px; }"));
        assert!(!page.styles_colors);

        let supported_only = OriginalHtml::read(
            r##"<html><head><meta name="supported-color-schemes" content="dark light"></head><body><p>Hi</p></body></html>"##,
        );
        assert!(supported_only.css.contains("color-scheme: light dark"));

        let light_only = OriginalHtml::read(
            r##"<html><head><meta name="color-scheme" content="light"></head><body><p>Hi</p></body></html>"##,
        );
        assert!(!light_only.css.contains("color-scheme"));
    }

    #[test]
    fn safe_inline_svg_survives_while_active_and_external_svg_features_are_stripped() {
        let page = OriginalHtml::read(
            r##"<html><head><title>Invoice</title></head><body>
            <svg width="24" height="24" viewBox="0 0 24 24" onload="run()" onclick="run()">
                <title>Brand Mark</title>
                <defs>
                    <linearGradient id="brand-grad"><stop offset="0%" stop-color="#111"/><stop offset="100%" stop-color="#555"/></linearGradient>
                    <clipPath id="clip-box"><rect width="24" height="24" rx="4"/></clipPath>
                    <symbol id="check"><path d="M4 12l4 4 12-12"/></symbol>
                    <linearGradient id="ext-grad" xlink:href="https://evil.test/g.svg#g"></linearGradient>
                    <filter id="ext-filter"><feImage xlink:href="https://evil.test/leak.png"/></filter>
                </defs>
                <g clip-path="url(#clip-box)">
                    <path fill="url(#brand-grad)" d="M0 0h24v24H0z" onmouseover="run()"/>
                    <circle cx="12" cy="12" r="8"/>
                    <text x="2" y="20"><tspan>OK</tspan></text>
                    <use href="#check"/>
                    <use xlink:href="#check"/>
                    <use xlink:href="https://evil.test/x#icon"/>
                    <use href="javascript:run()"/>
                    <path fill="url(https://evil.test/p.svg#p)" d="M1 1h2v2H1z"/>
                </g>
                <script>alert(1)</script>
                <foreignObject width="100" height="100"><div>injected-foreign</div></foreignObject>
                <animate attributeName="href" to="javascript:run()"/>
                <animateTransform attributeName="transform" type="rotate"/>
                <set attributeName="onmouseover" to="run()"/>
            </svg>
            </body></html>"##,
        );

        assert_eq!(page.title.as_deref(), Some("Invoice"));
        for kept in [
            "<svg width=\"24\" height=\"24\" viewBox=\"0 0 24 24\">",
            "<linearGradient id=\"brand-grad\">",
            "<clipPath id=\"clip-box\">",
            "<symbol id=\"check\">",
            "clip-path=\"url(#clip-box)\"",
            "fill=\"url(#brand-grad)\"",
            "<circle cx=\"12\" cy=\"12\" r=\"8\"/>",
            "<text x=\"2\" y=\"20\"><tspan>OK</tspan></text>",
            "<use href=\"#check\"/>",
            "<use xlink:href=\"#check\"/>",
        ] {
            assert!(
                page.body.contains(kept),
                "expected {kept:?} in sanitized body:\n{}",
                page.body
            );
        }
        for gone in [
            "onload",
            "onclick",
            "onmouseover",
            "run()",
            "<script",
            "alert(1)",
            "foreignObject",
            "injected-foreign",
            "<animate",
            "<set",
            "feImage",
            "evil.test",
            "Brand Mark",
        ] {
            assert!(
                !page.body.contains(gone),
                "expected {gone:?} to be stripped from body:\n{}",
                page.body
            );
        }
    }

    #[test]
    fn srcset_preserves_retina_and_comma_urls_while_stripping_unsafe_schemes() {
        let page = OriginalHtml::read(
            r##"<img src="https://cdn.example/logo.png" srcset="https://cdn.example/w_400,c_limit,f_auto/logo.png 1x, https://cdn.example/w_800,c_limit,f_auto/logo.png 2x">
            <img src="https://cdn.example/mix.png" srcset="javascript:alert(1) 1x, vbscript:bad 2x, data:text/html,<script>x</script> 3x, https://cdn.example/safe@2x.png 2x">
            <img src="https://cdn.example/bad.png" srcset="javascript:alert(1) 1x, data:text/html;base64,PHNjcmlwdD4= 2x">"##,
        );

        assert!(page.body.contains(
            "srcset=\"https://cdn.example/w_400,c_limit,f_auto/logo.png 1x, https://cdn.example/w_800,c_limit,f_auto/logo.png 2x\""
        ));
        assert!(
            page.body
                .contains("srcset=\"https://cdn.example/safe@2x.png 2x\"")
        );
        assert!(
            page.body
                .contains("<img src=\"https://cdn.example/bad.png\">")
        );
        for gone in ["javascript:", "vbscript:", "data:text/html"] {
            assert!(!page.body.contains(gone), "{gone} leaked into body");
        }
    }

    #[test]
    fn body_style_blocks_and_table_layout_attributes_survive() {
        let page = OriginalHtml::read(
            r##"<!doctype html><html><head>
            <link rel="stylesheet" href="https://evil.test/s.css">
            <style>.head-rule { color: #111; }</style>
            </head>
            <body bgcolor="#fafafa" background="javascript:run()">
            <style>@media (max-width: 600px) { .wrap { width: 100% !important; } }</style>
            <center>
                <table class="wrap" width="600" cellpadding="12" cellspacing="0" border="0" align="center" bgcolor="#ffffff">
                    <tr>
                        <td valign="top" width="300" height="40" background="cid:bg@acme" style="padding:16px">
                            <font face="Georgia" size="3" color="#222222">Left</font>
                        </td>
                        <td valign="middle" background="javascript:run()">Right</td>
                    </tr>
                </table>
            </center>
            </body></html>"##,
        );

        assert!(page.css.contains(".head-rule { color: #111; }"));
        assert!(
            page.css
                .contains("@media (max-width: 600px) { .wrap { width: 100% !important; } }")
        );
        assert_eq!(page.body_attributes, " bgcolor=\"#fafafa\"");
        for kept in [
            "<center>",
            "width=\"600\"",
            "cellpadding=\"12\"",
            "cellspacing=\"0\"",
            "border=\"0\"",
            "align=\"center\"",
            "bgcolor=\"#ffffff\"",
            "valign=\"top\"",
            "height=\"40\"",
            "background=\"cid:bg@acme\"",
            "style=\"padding:16px\"",
            "<font face=\"Georgia\" size=\"3\" color=\"#222222\">Left</font>",
        ] {
            assert!(
                page.body.contains(kept),
                "expected {kept:?} in body:\n{}",
                page.body
            );
        }
        for gone in ["evil.test", "javascript:", "<style", "<link"] {
            assert!(!page.body.contains(gone), "{gone} leaked into body");
        }
    }

    #[test]
    fn any_chosen_text_color_or_background_counts_and_neutral_values_do_not() {
        for colored in [
            r##"<p style="color:#222">x</p>"##,
            r##"<p style="font-size:12px; BACKGROUND-COLOR: white">x</p>"##,
            r##"<font color="navy">x</font>"##,
            r##"<table bgcolor="#ffffff"><tr><td>x</td></tr></table>"##,
            r##"<body text="black">x</body>"##,
            r##"<style>@media (min-width:1px){ td { background:#fff } }</style><p>x</p>"##,
        ] {
            assert!(OriginalHtml::read(colored).styles_colors, "{colored}");
        }
        for plain in [
            "<p>x</p>",
            r##"<p style="border-color:red;font-weight:bold">x</p>"##,
            r##"<p style="color:inherit;background:transparent !important">x</p>"##,
            "<style>p { margin: 0 }</style><p>x</p>",
        ] {
            assert!(!OriginalHtml::read(plain).styles_colors, "{plain}");
        }
    }
}
