use std::borrow::Cow;
use std::sync::LazyLock;

use pigeon_core::email_ast::OriginalHtml;
use regex::{Captures, Regex};

const PROXY_URL: &str = "gpui-img://proxy?";
const CID_SCHEME: &str = "cid:";

fn compiled(pattern: &str) -> Option<Regex> {
    Regex::new(pattern).ok()
}

/// Who asks for a picture: a load of the page and, where the page shows several messages, one of
/// them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct PictureOrigin<'a> {
    pub(crate) generation: u64,
    pub(crate) message_key: Option<&'a str>,
}

/// Points every picture that a message loads from the network at the image proxy, which asks
/// whether `origin` may. With a message key also the pictures that come with the message name it,
/// because two messages can call different pictures the same. The rest of the message stays as its
/// sender wrote it.
pub(crate) fn through_image_proxy(page: &OriginalHtml, origin: PictureOrigin<'_>) -> OriginalHtml {
    OriginalHtml {
        title: page.title.clone(),
        css: proxied_css(&page.css, origin).into_owned(),
        html_attributes: proxied_attributes(&page.html_attributes, origin).into_owned(),
        body_attributes: proxied_attributes(&page.body_attributes, origin).into_owned(),
        body: proxied_markup(&page.body, origin).into_owned(),
        styles_colors: page.styles_colors,
    }
}

/// Whether a message has pictures that only the network can fill in. Unlike the simplified text,
/// it also has them in style sheets.
pub(crate) fn has_remote_images(page: &OriginalHtml) -> bool {
    const NEVER_LOADED: PictureOrigin<'_> = PictureOrigin {
        generation: 0,
        message_key: None,
    };
    let has_proxied =
        |text: Cow<'_, str>| matches!(text, Cow::Owned(_)) && text.contains(PROXY_URL);
    has_proxied(proxied_markup(&page.body, NEVER_LOADED))
        || has_proxied(proxied_css(&page.css, NEVER_LOADED))
        || has_proxied(proxied_attributes(&page.body_attributes, NEVER_LOADED))
        || has_proxied(proxied_attributes(&page.html_attributes, NEVER_LOADED))
}

fn proxied_markup<'t>(html: &'t str, origin: PictureOrigin<'_>) -> Cow<'t, str> {
    static TAG: LazyLock<Option<Regex>> =
        LazyLock::new(|| compiled(r#"<[a-zA-Z](?:[^>"']|"[^"]*"|'[^']*')*>"#));
    match TAG.as_ref() {
        Some(tag) => replace_all(tag, html, |found| {
            proxied_attributes(&found[0], origin).into_owned()
        }),
        None => Cow::Borrowed(html),
    }
}

/// `text` is a tag, or only the attributes of one.
fn proxied_attributes<'t>(text: &'t str, origin: PictureOrigin<'_>) -> Cow<'t, str> {
    static ATTRIBUTE: LazyLock<Option<Regex>> =
        LazyLock::new(|| compiled(r#"([^\s"'<>/=]+)\s*=\s*(?:"([^"]*)"|'([^']*)'|([^\s"'>]+))"#));
    let Some(attribute) = ATTRIBUTE.as_ref() else {
        return Cow::Borrowed(text);
    };
    replace_all(attribute, text, |found| {
        let name = &found[1];
        let value = (2..=4).find_map(|group| found.get(group));
        let value = decoded(value.map_or("", |value| value.as_str()));
        let proxied = match name.to_ascii_lowercase().as_str() {
            "src" | "background" => proxied_url(&value, origin),
            "srcset" => proxied_candidates(&value, origin),
            "style" => match proxied_css(&value, origin) {
                Cow::Owned(css) => Some(css),
                Cow::Borrowed(_) => None,
            },
            _ => None,
        };
        proxied.map_or_else(
            || found[0].to_string(),
            |value| {
                let value = value.replace('&', "&amp;").replace('"', "&quot;");
                format!("{name}=\"{value}\"")
            },
        )
    })
}

/// Rules for fonts and further style sheets stay as they are. The page may not load either.
fn proxied_css<'t>(css: &'t str, origin: PictureOrigin<'_>) -> Cow<'t, str> {
    static URL: LazyLock<Option<Regex>> = LazyLock::new(|| {
        compiled(
            r#"(?i)@import[^;]*|@font-face\s*\{[^}]*\}|url\(\s*(?:"([^"]*)"|'([^']*)'|([^\s"')]+))\s*\)"#,
        )
    });
    let Some(url) = URL.as_ref() else {
        return Cow::Borrowed(css);
    };
    replace_all(url, css, |found| {
        (1..=3)
            .find_map(|group| found.get(group))
            .and_then(|url| proxied_url(url.as_str(), origin))
            .map_or_else(|| found[0].to_string(), |url| format!("url({url})"))
    })
}

/// Reads a `srcset` as HTML defines it. A comma inside an address does not end the candidate.
fn proxied_candidates(srcset: &str, origin: PictureOrigin<'_>) -> Option<String> {
    let is_separator = |letter: char| letter.is_ascii_whitespace() || letter == ',';
    let mut rest = srcset.trim_start_matches(is_separator);
    let mut candidates = Vec::new();
    let mut has_remote = false;
    while !rest.is_empty() {
        let end = rest.find(|letter: char| letter.is_ascii_whitespace());
        let (address, after) = rest.split_at(end.unwrap_or(rest.len()));
        let url = address.trim_end_matches(',');
        let (descriptor, after) = if url.len() < address.len() {
            ("", after)
        } else {
            after.split_once(',').unwrap_or((after, ""))
        };
        let proxied = proxied_url(url, origin);
        has_remote |= proxied.is_some();
        let url = proxied.unwrap_or_else(|| url.to_string());
        candidates.push(
            format!("{url} {}", descriptor.trim())
                .trim_end()
                .to_string(),
        );
        rest = after.trim_start_matches(is_separator);
    }
    has_remote.then(|| candidates.join(", "))
}

/// `None` for an address that stays as it is.
fn proxied_url(raw: &str, origin: PictureOrigin<'_>) -> Option<String> {
    let url = raw.trim();
    let starts_with = |prefix: &str| {
        url.get(..prefix.len())
            .is_some_and(|start| start.eq_ignore_ascii_case(prefix))
    };
    let url = if starts_with("http://") || starts_with("https://") {
        Cow::Borrowed(url)
    } else if starts_with("//") {
        Cow::Owned(format!("https:{url}"))
    } else if starts_with(CID_SCHEME) {
        let content_id = &url[CID_SCHEME.len()..];
        return origin
            .message_key
            .map(|key| format!("{CID_SCHEME}{key}.{content_id}"));
    } else {
        return None;
    };
    let encoded: String = url::form_urlencoded::byte_serialize(url.as_bytes()).collect();
    let generation = origin.generation;
    let key = origin
        .message_key
        .map_or_else(String::new, |key| format!("&key={key}"));
    Some(format!("{PROXY_URL}gen={generation}{key}&url={encoded}"))
}

/// The character references that writers of HTML need in addresses and in quoted CSS.
fn decoded(value: &str) -> Cow<'_, str> {
    if !value.contains('&') {
        return Cow::Borrowed(value);
    }
    let mut text = value.to_string();
    for (reference, letter) in [
        ("&quot;", "\""),
        ("&#34;", "\""),
        ("&#x22;", "\""),
        ("&apos;", "'"),
        ("&#39;", "'"),
        ("&#x27;", "'"),
        ("&#38;", "&"),
        ("&#x26;", "&"),
        ("&amp;", "&"),
    ] {
        text = text.replace(reference, letter);
    }
    Cow::Owned(text)
}

/// Borrows when nothing changed, so a message without remote pictures is not copied.
fn replace_all<'t>(
    pattern: &Regex,
    text: &'t str,
    replace: impl Fn(&Captures<'_>) -> String,
) -> Cow<'t, str> {
    let mut out = String::new();
    let mut copied = 0;
    for found in pattern.captures_iter(text) {
        let Some(whole) = found.get(0) else {
            continue;
        };
        let replacement = replace(&found);
        if replacement != whole.as_str() {
            out.push_str(&text[copied..whole.start()]);
            out.push_str(&replacement);
            copied = whole.end();
        }
    }
    if copied == 0 {
        return Cow::Borrowed(text);
    }
    out.push_str(&text[copied..]);
    Cow::Owned(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    const LOAD: PictureOrigin<'_> = PictureOrigin {
        generation: 7,
        message_key: None,
    };
    const HERO: &str = "gpui-img://proxy?gen=7&url=https%3A%2F%2Fcdn.example%2Fhero.png";

    #[test]
    fn every_place_that_names_a_remote_picture_goes_through_the_proxy() {
        let quoted = HERO.replace('&', "&amp;");
        for (html, expected) in [
            (
                r#"<img src="https://cdn.example/hero.png" width=600>"#,
                format!(r#"<img src="{quoted}" width=600>"#),
            ),
            (
                r#"<IMG alt="a > b" SRC='//cdn.example/hero.png'>"#,
                format!(r#"<IMG alt="a > b" SRC="{quoted}">"#),
            ),
            (
                "<img src=https://cdn.example/hero.png>",
                format!(r#"<img src="{quoted}">"#),
            ),
            (
                r#"<img src="https://cdn.example/a?w=1&amp;h=2">"#,
                r#"<img src="gpui-img://proxy?gen=7&amp;url=https%3A%2F%2Fcdn.example%2Fa%3Fw%3D1%26h%3D2">"#
                    .to_string(),
            ),
            (
                r#"<td background="https://cdn.example/hero.png">"#,
                format!(r#"<td background="{quoted}">"#),
            ),
            (
                r#"<td style="color:red;background:url(&quot;https://cdn.example/hero.png&quot;) top">"#,
                format!(r#"<td style="color:red;background:url({quoted}) top">"#),
            ),
        ] {
            assert_eq!(proxied_markup(html, LOAD), expected, "{html}");
        }
        let css = "@import url(https://x.example/a.css); @font-face{src:url(https://x.example/a.woff)} \
                   .hero{background:URL( 'https://cdn.example/hero.png' )}";
        let expected = format!(
            "@import url(https://x.example/a.css); @font-face{{src:url(https://x.example/a.woff)}} \
             .hero{{background:url({HERO})}}"
        );
        assert_eq!(proxied_css(css, LOAD), expected);
    }

    #[test]
    fn each_candidate_of_a_srcset_keeps_its_descriptor() {
        for (srcset, expected) in [
            (
                "https://cdn.example/hero.png 1x, https://cdn.example/hero.png 2x",
                format!("{HERO} 1x, {HERO} 2x"),
            ),
            (
                "cid:small 300w,\n https://cdn.example/hero.png 600w",
                format!("cid:small 300w, {HERO} 600w"),
            ),
            (
                "https://cdn.example/w_2,h_1/a.png 2x",
                "gpui-img://proxy?gen=7&url=https%3A%2F%2Fcdn.example%2Fw_2%2Ch_1%2Fa.png 2x"
                    .to_string(),
            ),
            (
                "https://cdn.example/hero.png, https://cdn.example/hero.png 2x",
                format!("{HERO}, {HERO} 2x"),
            ),
        ] {
            assert_eq!(proxied_candidates(srcset, LOAD), Some(expected), "{srcset}");
        }
        assert_eq!(
            proxied_candidates("cid:a 1x, data:image/png,x 2x", LOAD),
            None
        );
    }

    #[test]
    fn in_a_conversation_every_picture_names_its_message() {
        let page = OriginalHtml::read(
            r#"<style>.a{background:url(cid:Paper)}</style>
            <img src="cid:Logo@acme"><img src="https://cdn.example/hero.png">"#,
        );
        let origin = PictureOrigin {
            message_key: Some("k1"),
            ..LOAD
        };
        let OriginalHtml { css, body, .. } = through_image_proxy(&page, origin);
        assert!(css.contains("url(cid:k1.Paper)"), "{css}");
        assert!(body.contains(r#"src="cid:k1.Logo@acme""#), "{body}");
        assert!(body.contains("gen=7&amp;key=k1&amp;url="), "{body}");
    }

    #[test]
    fn a_message_without_remote_pictures_is_left_alone() {
        let html = r#"<p title="src=https://x.example">See https://cdn.example/hero.png</p>
            <img src="cid:logo"><a href="https://x.example">x</a><td style='margin:0;color:#333'>"#;
        assert!(matches!(proxied_markup(html, LOAD), Cow::Borrowed(_)));
        assert!(!has_remote_images(&OriginalHtml::read(html)));
        let fonts = "<style>@import url(https://fonts.example/a.css);</style><p>Hi</p>";
        assert!(!has_remote_images(&OriginalHtml::read(fonts)));
        let hero = "<style>.a{background:url(https://cdn.example/a.png)}</style><p>Hi</p>";
        assert!(has_remote_images(&OriginalHtml::read(hero)));
    }
}
