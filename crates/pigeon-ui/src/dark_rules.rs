use std::sync::LazyLock;

use pigeon_core::email_ast::OriginalHtml;
use regex::Regex;

/// Whether a message brings a dark design of its own: colors for both appearances, or a rule for
/// dark ones that sets backgrounds as well as text. Many templates only announce dark mode or swap
/// a logo in it, and would stay dark text on a dark page if that counted.
pub fn declares_dark_mode(page: &OriginalHtml) -> bool {
    let css = without_comments_and_strings(&page.css);
    css.contains("light-dark(")
        || has_light_dark_attribute(page)
        || dark_blocks(&css).any(sets_text_and_background)
}

/// Lowercase, so that every brace and keyword that is left belongs to a rule.
fn without_comments_and_strings(css: &str) -> String {
    static IGNORED: LazyLock<Option<Regex>> = LazyLock::new(|| {
        Regex::new(r#"(?s)/\*.*?(?:\*/|$)|"(?:[^"\\\n]|\\.)*"|'(?:[^'\\\n]|\\.)*'"#).ok()
    });
    let css = IGNORED
        .as_ref()
        .map_or(css.into(), |ignored| ignored.replace_all(css, " "));
    css.to_ascii_lowercase()
}

fn has_light_dark_attribute(page: &OriginalHtml) -> bool {
    static STYLED_TAG: LazyLock<Option<Regex>> = LazyLock::new(|| {
        Regex::new(
            r#"(?i)<[a-z][^\s>]*(?:\s+[^\s=>"]+(?:="[^"]*")?)*?\s+style="[^"]*\blight-dark\("#,
        )
        .ok()
    });
    let is_styled = |html: &str| STYLED_TAG.as_ref().is_some_and(|tag| tag.is_match(html));
    is_styled(&page.body)
        || is_styled(&format!("<html{}>", page.html_attributes))
        || is_styled(&format!("<body{}>", page.body_attributes))
}

/// The contents of each `@media` block that applies to dark appearances.
fn dark_blocks(css: &str) -> impl Iterator<Item = &str> {
    const MEDIA: &str = "@media";
    css.match_indices(MEDIA).filter_map(|(start, _)| {
        let (queries, block) = css[start + MEDIA.len()..].split_once('{')?;
        queries
            .split(',')
            .any(is_dark_query)
            .then(|| until_closed(block))
    })
}

fn is_dark_query(query: &str) -> bool {
    static DARK: LazyLock<Option<Regex>> =
        LazyLock::new(|| Regex::new(r"prefers-color-scheme\s*:\s*dark").ok());
    let is_negated = query.split_ascii_whitespace().any(|word| word == "not");
    !is_negated && DARK.as_ref().is_some_and(|dark| dark.is_match(query))
}

/// Like a browser, takes a block that never closes to the end of the style sheet.
fn until_closed(block: &str) -> &str {
    let mut depth = 1;
    for (index, letter) in block.char_indices() {
        match letter {
            '{' => depth += 1,
            '}' => depth -= 1,
            _ => {}
        }
        if depth == 0 {
            return &block[..index];
        }
    }
    block
}

fn sets_text_and_background(block: &str) -> bool {
    let sets = |properties: &[&str]| {
        block.split(['{', '}', ';']).any(|declaration| {
            declaration
                .split_once(':')
                .is_some_and(|(property, value)| {
                    properties.contains(&property.trim()) && is_color(value)
                })
        })
    };
    sets(&["color"]) && sets(&["background", "background-color"])
}

/// A picture alone, or a value that takes the color of something else, says nothing about whether
/// text is readable.
fn is_color(value: &str) -> bool {
    const NOT_A_COLOR: [&str; 8] = [
        "",
        "none",
        "transparent",
        "inherit",
        "initial",
        "unset",
        "revert",
        "currentcolor",
    ];
    let value = value.trim().trim_end_matches("!important").trim_end();
    !NOT_A_COLOR.contains(&value) && !value.starts_with("url(")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_rules_that_color_text_and_backgrounds_count_as_a_dark_design() {
        const DARK: &str = "@media (prefers-color-scheme: dark)";
        for (expected, html) in [
            (true, format!("<style>{DARK}{{body{{background:#000;color:#fff}}}}</style>")),
            (
                true,
                "<style>@MEDIA screen and (Prefers-Color-Scheme:DARK){\
                 @media (min-width:1px){p{margin:0}} \
                 td{BACKGROUND-COLOR:#111 !important} p{Color:#eee}}</style>"
                    .to_string(),
            ),
            (
                true,
                format!("<style>{DARK}{{ /* }} */ a::after{{content:'}}'}} p{{background:#000;color:#fff"),
            ),
            (true, "<style>p{color:light-dark(#111,#eee)}</style>".to_string()),
            (
                true,
                r#"<p title="a > b" STYLE="margin:0;color:light-dark(#111,#eee)">x</p>"#.to_string(),
            ),
            (true, r#"<body style="color:light-dark(#111,#eee)">x</body>"#.to_string()),
            (
                false,
                format!("<style>{DARK}{{.dark{{display:block}}.light{{display:none}}}} p{{background:#fff;color:#222}}</style>"),
            ),
            (false, format!("<style>{DARK}{{p{{color:#fff}}}}</style>")),
            (false, format!("<style>{DARK}{{p{{background:#000;border-color:#fff}}}}</style>")),
            (
                false,
                format!("<style>{DARK}{{p{{background:transparent !important;color:#fff}} .logo{{background:url(dark.png)}}}}</style>"),
            ),
            (
                false,
                "<style>@media not all and (prefers-color-scheme: dark){p{background:#fff;color:#222}}</style>"
                    .to_string(),
            ),
            (
                false,
                "<style>@media (prefers-color-scheme: light){p{background:#fff;color:#222}}</style>"
                    .to_string(),
            ),
            (
                false,
                format!("<style>/* {DARK}{{p{{background:#000;color:#fff}}}} light-dark( */</style>"),
            ),
            (
                false,
                format!("<p>{DARK} {{ p {{ background: #000; color: #fff }} }} &lt;p style=\"color:light-dark(#111,#eee)\"&gt;</p>"),
            ),
        ] {
            assert_eq!(declares_dark_mode(&OriginalHtml::read(&html)), expected, "{html}");
        }
    }
}
