use std::cell::RefCell;
use std::rc::Rc;

use lol_html::html_content::Element;
use lol_html::{RewriteStrSettings, doc_comments, element, rewrite_str, text};

use super::sanitize::{is_tracking_pixel, sanitize_email_html};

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
        let (titled, styled, framed, colored) = (
            Rc::clone(&page),
            Rc::clone(&page),
            Rc::clone(&page),
            Rc::clone(&page),
        );

        let settings = RewriteStrSettings::new()
            .append_document_content_handler(doc_comments!(|comment| {
                comment.remove();
                Ok(())
            }))
            .append_element_content_handler(text!("title", move |chunk| {
                titled
                    .borrow_mut()
                    .title
                    .get_or_insert_default()
                    .push_str(chunk.as_str());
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
            .append_element_content_handler(element!("*", move |el| {
                colored.borrow_mut().styles_colors |= chooses_colors(el);
                match el.tag_name().as_str() {
                    "script" | "noscript" | "iframe" | "frame" | "frameset" | "object"
                    | "embed" | "applet" | "svg" | "math" | "template" | "title" | "style"
                    | "meta" | "link" | "base" | "input" | "select" | "textarea" | "audio"
                    | "video" | "xml" => el.remove(),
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
        .filter(|attribute| PAGE_ATTRIBUTES.contains(&attribute.name().as_str()))
        .map(|attribute| {
            let value = attribute.value().replace('"', "&quot;");
            format!(" {}=\"{value}\"", attribute.name())
        })
        .collect()
}

fn is_tracking_image(el: &Element<'_, '_>) -> bool {
    is_tracking_pixel(
        &el.get_attribute("src").unwrap_or_default(),
        el.get_attribute("width").as_deref(),
        el.get_attribute("height").as_deref(),
        el.get_attribute("style").as_deref(),
    )
}

/// `srcset` would win over the rewritten `src` of an image.
fn drop_active_attributes(el: &mut Element<'_, '_>) {
    let active: Vec<String> = el
        .attributes()
        .iter()
        .filter(|attribute| {
            let name = attribute.name();
            let runs_script = matches!(name.as_str(), "href" | "src" | "action" | "xlink:href")
                && {
                    let lower = attribute.value().trim_start().to_ascii_lowercase();
                    lower.starts_with("javascript:")
                        || lower.starts_with("vbscript:")
                        || lower.starts_with("data:text/html")
                };
            name.starts_with("on")
                || matches!(name.as_str(), "srcset" | "ping" | "autofocus")
                || runs_script
        })
        .map(|attribute| attribute.name())
        .collect();
    for name in active {
        el.remove_attribute(&name);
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
        assert!(
            page.body
                .contains("<img src=\"https://cdn.example/a.png\">")
        );
        for gone in ["script", "run()", "evil.example", "open.gif", "srcset"] {
            assert!(!page.body.contains(gone), "{gone} is still there");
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
