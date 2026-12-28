use gpui::{
    App, IntoElement, ParentElement, RenderOnce, SharedString, Styled, TextOverflow, Window, div,
    px,
};
use unicode_normalization::UnicodeNormalization;
use unicode_segmentation::UnicodeSegmentation;

const FILE_NAME_MAX_WIDTH_PX: f32 = 260.0;
const EXTENSION_MAX_CHARS: usize = 12;
const INNER_EXTENSION_MAX_CHARS: usize = 4;
const STEM_TAIL_CHARS: usize = 2;

#[derive(IntoElement)]
pub struct Truncate {
    text: SharedString,
}

impl Truncate {
    pub fn new(text: impl Into<SharedString>) -> Self {
        Self { text: text.into() }
    }
}

impl RenderOnce for Truncate {
    fn render(self, _window: &mut Window, _cx: &mut App) -> impl IntoElement {
        div()
            .min_w_0()
            .overflow_hidden()
            .text_ellipsis()
            .whitespace_nowrap()
            .child(self.text)
    }
}

/// A file name on one line. A name that does not fit loses its middle, as in `Quarterly…v3.pdf`,
/// so its extension stays in view.
#[derive(IntoElement)]
pub struct FileName {
    name: SharedString,
}

impl FileName {
    pub fn new(name: impl Into<SharedString>) -> Self {
        let name: String = name.into().nfc().collect();
        Self { name: name.into() }
    }
}

impl RenderOnce for FileName {
    fn render(self, _window: &mut Window, _cx: &mut App) -> impl IntoElement {
        let ending = format!("…{}", file_name_tail(&self.name));
        div()
            .min_w_0()
            .max_w(px(FILE_NAME_MAX_WIDTH_PX))
            .overflow_hidden()
            // GPUI lets a line run past its box by a part of a pixel before it shortens it.
            .pr(px(1.0))
            .whitespace_nowrap()
            .text_overflow(TextOverflow::Truncate(ending.into()))
            .child(self.name)
    }
}

/// The end of a name that says which file it is: `v3.pdf`, or `28.tar.gz`.
fn file_name_tail(name: &str) -> &str {
    let stem = file_stem(name);
    let tail_start = stem
        .grapheme_indices(true)
        .nth_back(STEM_TAIL_CHARS - 1)
        .map_or(0, |(index, _)| index);
    let stem_tail =
        stem[tail_start..].trim_start_matches(|ch: char| ch.is_whitespace() || "-_.".contains(ch));
    &name[stem.len() - stem_tail.len()..]
}

/// The name without its extension, or without both parts of one like `.tar.gz` or `.min.js`.
fn file_stem(name: &str) -> &str {
    let is_extension = |ch: char| ch.is_ascii_graphic();
    let Some(stem) = strip_extension(name, EXTENSION_MAX_CHARS, is_extension) else {
        return name;
    };
    let is_inner_extension = |ch: char| ch.is_ascii_lowercase();
    strip_extension(stem, INNER_EXTENSION_MAX_CHARS, is_inner_extension).unwrap_or(stem)
}

fn strip_extension(name: &str, max_chars: usize, allows: impl Fn(char) -> bool) -> Option<&str> {
    let (stem, extension) = name.rsplit_once('.')?;
    let is_hidden_file = stem.trim_start_matches('.').is_empty();
    let is_extension = (1..=max_chars).contains(&extension.len()) && extension.chars().all(allows);
    (!is_hidden_file && is_extension).then_some(stem)
}

#[cfg(test)]
mod tests {
    use super::{FileName, file_name_tail};

    #[test]
    fn a_name_from_finder_is_drawn_with_whole_syllables() {
        let from_finder = "2026\u{1102}\u{1167}\u{11ab}_\u{1109}\u{1161}\u{110b}\u{1165}\u{11b8}\u{1100}\u{1168}\u{1112}\u{116c}\u{11a8}\u{1109}\u{1165}.pdf";
        assert_eq!(FileName::new(from_finder).name, "2026년_사업계획서.pdf");
    }

    #[test]
    fn the_tail_holds_the_whole_extension_and_the_characters_before_it() {
        for (name, tail) in [
            ("12345678901.pdf", "01.pdf"),
            ("2026년도_사업계획서_최종수정본_v3.pdf", "v3.pdf"),
            ("2026년_하반기_정산보고서_최종본_1.pdf", "1.pdf"),
            ("분기 보고서 최종.hwp", "최종.hwp"),
            ("archive-backup-20261228.tar.gz", "28.tar.gz"),
            ("vendor-bundle.min.js", "le.min.js"),
            ("Team settings.mobileconfig", "gs.mobileconfig"),
            ("Dr.Kim.pdf", "im.pdf"),
            ("1.pdf", "1.pdf"),
            ("family 👨‍👩‍👧.png", "👨‍👩‍👧.png"),
        ] {
            assert_eq!(file_name_tail(name), tail, "{name}");
        }
    }

    #[test]
    fn a_dot_that_starts_no_extension_is_part_of_the_name() {
        for (name, tail) in [
            ("Makefile", "le"),
            (".env", "nv"),
            (".env.production", "nv.production"),
            ("Notes v1. Read this before the meeting", "ng"),
            ("ends with a dot.", "t."),
            ("", ""),
        ] {
            assert_eq!(file_name_tail(name), tail, "{name}");
        }
    }
}
