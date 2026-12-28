use std::sync::LazyLock;

use gpui::{App, div, prelude::*, px};
use noon::{FontWeight, NoonAppExt, TypeScale};
use regex::Regex;

/// What GitHub shows of the notes of a release and the app leaves out, in this order.
const NOTES_MARKUP: [(&str, &str); 8] = [
    (r"(?s)<!--.*?(?:-->|\z)", ""),
    // The links to commits behind each change, such as "([`1a2b3c4`](https://…))".
    (r"[ \t]*\((?:\[[^\]\n]*\]\([^)\s]*\)[, ]*)+\)", ""),
    (r"(?m)^\d+ commits? (?:since|in) .*$", ""),
    (r"(?m)^Built from commit .*$", ""),
    (r"(?m)^\**Full Changelog.*$", ""),
    (r"\[([^\]\n]*)\]\([^)\s]*\)", "$1"),
    (r"<?https?://[^\s>]+>?", ""),
    // The part of the code that a change is about, such as "**imap**:".
    (
        r"(?m)^([-*+•]\s+)\*\*[a-z0-9][a-z0-9._/-]*(?:\*\*:|:\*\*)\s*",
        "$1",
    ),
];
/// Sections about work on Pigeon that changes nothing for the people who use it.
const INTERNAL_NOTES: [&str; 3] = ["Refactoring", "Documentation", "Tests, Build & CI"];

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ReleaseNote {
    Heading(String),
    Item(String),
    Paragraph(String),
}

/// The notes of a release without markup. Older releases carry the Markdown of their GitHub page.
pub(crate) fn parse_release_notes(notes: &str) -> Vec<ReleaseNote> {
    static MARKUP: LazyLock<Vec<(Regex, &str)>> = LazyLock::new(|| {
        let rules = NOTES_MARKUP.into_iter();
        rules
            .filter_map(|(pattern, kept)| Some((Regex::new(pattern).ok()?, kept)))
            .collect()
    });
    let text = MARKUP
        .iter()
        .fold(notes.replace("\r\n", "\n"), |text, (markup, kept)| {
            markup.replace_all(&text, *kept).into_owned()
        });

    let mut parsed = Vec::new();
    let mut is_internal = false;
    for line in text.lines() {
        let line = line.trim().replace("**", "").replace('`', "");
        let line = line.replace("&lt;", "<");
        if let Some(heading) = line.strip_prefix('#') {
            let heading = heading.trim_start_matches('#').trim();
            is_internal = INTERNAL_NOTES.contains(&heading);
            if !is_internal {
                parsed.push(ReleaseNote::Heading(heading.to_string()));
            }
            continue;
        }
        let item = ["- ", "* ", "+ ", "• "]
            .into_iter()
            .find_map(|mark| line.strip_prefix(mark));
        let words = item.unwrap_or(&line).trim();
        if is_internal || words.is_empty() {
            continue;
        }
        let words = capitalized(words);
        parsed.push(match item {
            Some(_) => ReleaseNote::Item(words),
            None => ReleaseNote::Paragraph(words),
        });
    }
    parsed
}

fn capitalized(text: &str) -> String {
    let mut letters = text.chars();
    letters.next().map_or_else(String::new, |first| {
        first.to_uppercase().chain(letters).collect()
    })
}

/// Every note in full. Lines wrap, and those of an item line up with its first one.
pub(crate) fn render_release_notes(notes: &[ReleaseNote], cx: &App) -> gpui::Div {
    let colors = cx.noon().colors;
    let rows = notes.iter().enumerate().map(|(index, note)| {
        let row = div().debug_selector(move || format!("release-note-{index}"));
        match note {
            ReleaseNote::Heading(heading) => row
                .when(index > 0, |el| el.pt(px(10.0)))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(colors.text_1)
                .child(heading.clone()),
            ReleaseNote::Paragraph(text) => row.child(text.clone()),
            ReleaseNote::Item(text) => row
                .flex()
                .items_start()
                .gap(px(8.0))
                .child(div().flex_shrink_0().text_color(colors.text_3).child("•"))
                .child(div().flex_1().min_w_0().child(text.clone())),
        }
    });
    div()
        .w_full()
        .flex()
        .flex_col()
        .gap(px(6.0))
        .text_size(px(TypeScale::SM))
        .line_height(px(19.0))
        .text_color(colors.text_2)
        .children(rows)
}

#[cfg(test)]
mod tests {
    use super::ReleaseNote::{Heading, Item, Paragraph};
    use super::*;

    #[test]
    fn notes_of_an_older_release_lose_their_markdown() {
        let markdown = "\
14 commits since `v0.0.1` (`v0.0.1` -> `0.0.2`, [compare](https://github.com/o/r/compare/a...b)).

### Features

- **sidebar**: place New Mail above the switcher ([`632a474`](https://github.com/o/r/commit/632a474a))
- **Quick Look**: open `.heic` files ([`1`](https://github.com/o/r/1), [`2`](https://github.com/o/r/2))

### Bug Fixes

- **imap/idle:** keep a \\* flag, see [the guide](https://example.com/guide)
* a change without a scope

### Tests, Build & CI

- **spec**: record evidence ([`79f28bc`](https://github.com/o/r/commit/79f28bc8))

**Full Changelog**: https://github.com/o/r/compare/a...b

<!-- pigeon-release-version: 0.0.2 -->
<!-- pigeon-release-sha: 0f29b7118730a73635f9e2f6df381f992ff91029 -->
";
        assert_eq!(
            parse_release_notes(markdown),
            [
                Heading("Features".into()),
                Item("Place New Mail above the switcher".into()),
                Item("Quick Look: open .heic files".into()),
                Heading("Bug Fixes".into()),
                Item("Keep a \\* flag, see the guide".into()),
                Item("A change without a scope".into()),
            ]
        );
    }

    #[test]
    fn plain_notes_stay_as_they_are() {
        assert_eq!(
            parse_release_notes("Faster sync.\n• Search finds mail in every folder"),
            [
                Paragraph("Faster sync.".into()),
                Item("Search finds mail in every folder".into()),
            ]
        );
        assert_eq!(parse_release_notes("<!-- pigeon-release-sha: 1 -->\n"), []);
    }
}
