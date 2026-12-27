use std::ops::Range;

use pigeon_core::text_buffer::TextEdit;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MarkdownFormat {
    Bold,
    Italic,
    Strikethrough,
    Code,
    Link,
    BulletedList,
    NumberedList,
    Quote,
}

const CODE_FENCE: &str = "```";
const LINK_LABEL: &str = "text";
const LINK_TARGET: &str = "url";

/// Turns `format` on for the selection, or off when all of it already has that format.
pub fn toggle_format(
    format: MarkdownFormat,
    text: &str,
    selection: Range<usize>,
) -> Option<TextEdit> {
    match format {
        MarkdownFormat::Bold => toggle_inline("**", text, selection),
        MarkdownFormat::Italic => toggle_inline("*", text, selection),
        MarkdownFormat::Strikethrough => toggle_inline("~~", text, selection),
        MarkdownFormat::Code if text[selection.clone()].contains('\n') => {
            Some(toggle_code_block(text, selection))
        }
        MarkdownFormat::Code => toggle_inline("`", text, selection),
        MarkdownFormat::Link => Some(insert_link(text, selection)),
        MarkdownFormat::BulletedList => toggle_list(text, selection, false),
        MarkdownFormat::NumberedList => toggle_list(text, selection, true),
        MarkdownFormat::Quote => toggle_quote(text, selection),
    }
}

/// Non-overlapping replacements in document order, folded into one undoable edit.
#[derive(Default)]
struct EditPlan {
    splices: Vec<(Range<usize>, String)>,
}

impl EditPlan {
    fn replace(&mut self, range: Range<usize>, text: impl Into<String>) {
        self.splices.push((range, text.into()));
    }

    /// Maps an offset through the plan. Text inserted right at the offset lands before it when
    /// `follows_insertion` is set, and after it otherwise.
    fn map(&self, offset: usize, follows_insertion: bool) -> usize {
        let mut mapped = offset;
        for (range, inserted) in &self.splices {
            let is_insertion_here = range.is_empty() && range.start == offset;
            if range.end > offset || (is_insertion_here && !follows_insertion) {
                if range.start < offset {
                    mapped -= offset - range.start;
                }
                break;
            }
            mapped = mapped + inserted.len() - range.len();
        }
        mapped
    }

    fn finish(self, text: &str, selection: Range<usize>) -> Option<TextEdit> {
        let start = self.splices.first()?.0.start;
        let end = self.splices.last()?.0.end;
        let selection = if selection.is_empty() {
            let caret = self.map(selection.start, true);
            caret..caret
        } else {
            self.map(selection.start, true)..self.map(selection.end, false)
        };
        let mut replacement = String::new();
        let mut copied_to = start;
        for (range, inserted) in &self.splices {
            replacement.push_str(&text[copied_to..range.start]);
            replacement.push_str(inserted);
            copied_to = range.end;
        }
        Some(TextEdit {
            range: start..end,
            replacement,
            selection,
        })
    }
}

fn line_around(text: &str, offset: usize) -> Range<usize> {
    let start = text[..offset].rfind('\n').map_or(0, |index| index + 1);
    let end = text[offset..]
        .find('\n')
        .map_or(text.len(), |index| offset + index);
    start..end
}

/// Every line the selection touches. A selection that ends right after a line break does not
/// touch the line below it.
fn lines_in(text: &str, selection: &Range<usize>) -> Vec<Range<usize>> {
    let last = if selection.is_empty() || !text[..selection.end].ends_with('\n') {
        selection.end
    } else {
        selection.end - 1
    };
    let mut lines = vec![line_around(text, selection.start)];
    while let Some(line) = lines.last()
        && line.end < last
    {
        lines.push(line_around(text, line.end + 1));
    }
    lines
}

fn is_blank(text: &str) -> bool {
    text.trim().is_empty()
}

/// Whether `marker` is on at a spot with these runs of its character on either side. One star is
/// italic, two are bold, and three are both.
fn is_marked(marker: &str, before: usize, after: usize) -> bool {
    let run = before.min(after);
    match marker {
        "*" => run % 2 == 1,
        marker => run >= marker.len(),
    }
}

fn run_before(text: &str, marker: &str) -> usize {
    let marker = &marker[..1];
    text.len() - text.trim_end_matches(marker).len()
}

fn run_after(text: &str, marker: &str) -> usize {
    let marker = &marker[..1];
    text.len() - text.trim_start_matches(marker).len()
}

fn is_marked_around(marker: &str, text: &str, range: &Range<usize>) -> bool {
    is_marked(
        marker,
        run_before(&text[..range.start], marker),
        run_after(&text[range.end..], marker),
    )
}

fn is_marked_within(marker: &str, text: &str, range: &Range<usize>) -> bool {
    let inner = &text[range.clone()];
    if inner.len() < marker.len() * 2 {
        return false;
    }
    let content = inner.trim_matches(|ch| marker.starts_with(ch));
    is_marked(marker, run_after(inner, marker), run_before(inner, marker))
        && !content.contains(marker)
}

/// Markers of the same kind inside `range`, which would cancel out a new pair around it.
fn nested_markers(marker: &str, text: &str, range: &Range<usize>) -> Vec<Range<usize>> {
    let symbol = marker.as_bytes()[0];
    let bytes = text.as_bytes();
    let mut nested = Vec::new();
    let mut index = range.start;
    while index < range.end {
        let run = bytes[index..range.end]
            .iter()
            .take_while(|byte| **byte == symbol)
            .count();
        if run == marker.len() {
            nested.push(index..index + run);
        }
        index += run.max(1);
    }
    if nested.len() % 2 == 0 {
        nested
    } else {
        Vec::new()
    }
}

/// The parts of the selection that can carry emphasis: one per line, without the list or quote
/// marker and without outer spaces, because Markdown ignores `** bold**`.
fn inline_segments(text: &str, selection: &Range<usize>) -> Vec<Range<usize>> {
    lines_in(text, selection)
        .into_iter()
        .filter_map(|line| {
            let content = line.start + block_prefix_len(&text[line.clone()]);
            let start = selection.start.max(content).min(line.end);
            let end = selection.end.min(line.end).max(start);
            let part = &text[start..end];
            let start = start + part.len() - part.trim_start().len();
            let end = start + part.trim().len();
            (start < end).then_some(start..end)
        })
        .collect()
}

fn toggle_inline(marker: &str, text: &str, selection: Range<usize>) -> Option<TextEdit> {
    if selection.is_empty() {
        return Some(toggle_inline_at_caret(marker, text, selection.start));
    }
    let segments = inline_segments(text, &selection);
    let covered = segments.first()?.start..segments.last()?.end;
    let is_on = segments.iter().all(|segment| {
        is_marked_around(marker, text, segment) || is_marked_within(marker, text, segment)
    });

    let mut plan = EditPlan::default();
    for segment in segments {
        let len = marker.len();
        if !is_on {
            plan.replace(segment.start..segment.start, marker);
            for nested in nested_markers(marker, text, &segment) {
                plan.replace(nested, "");
            }
            plan.replace(segment.end..segment.end, marker);
        } else if is_marked_around(marker, text, &segment) {
            plan.replace(segment.start - len..segment.start, "");
            plan.replace(segment.end..segment.end + len, "");
        } else {
            plan.replace(segment.start..segment.start + len, "");
            plan.replace(segment.end - len..segment.end, "");
        }
    }
    plan.finish(text, covered)
}

fn toggle_inline_at_caret(marker: &str, text: &str, caret: usize) -> TextEdit {
    let len = marker.len();
    let here = caret..caret;
    if is_marked_around(marker, text, &here) {
        return TextEdit {
            range: caret - len..caret + len,
            replacement: String::new(),
            selection: caret - len..caret - len,
        };
    }
    let line = line_around(text, caret);
    let is_open = text[line.start..caret].matches(marker).count() % 2 == 1;
    if is_open && is_marked(marker, usize::MAX, run_after(&text[caret..], marker)) {
        return TextEdit {
            range: here,
            replacement: String::new(),
            selection: caret + len..caret + len,
        };
    }
    TextEdit {
        range: here,
        replacement: marker.repeat(2),
        selection: caret + len..caret + len,
    }
}

fn toggle_code_block(text: &str, selection: Range<usize>) -> TextEdit {
    let lines = lines_in(text, &selection);
    let block = lines[0].start..lines[lines.len() - 1].end;
    let opening = format!("{CODE_FENCE}\n");
    let closing = format!("\n{CODE_FENCE}");
    if text[..block.start].ends_with(&opening) && text[block.end..].starts_with(&closing) {
        let start = block.start - opening.len();
        return TextEdit {
            range: start..block.end + closing.len(),
            replacement: text[block.clone()].to_string(),
            selection: start..start + block.len(),
        };
    }
    let start = block.start + opening.len();
    TextEdit {
        replacement: format!("{opening}{}{closing}", &text[block.clone()]),
        selection: start..start + block.len(),
        range: block,
    }
}

fn insert_link(text: &str, selection: Range<usize>) -> TextEdit {
    let selected = text[selection.clone()].trim();
    let is_address = selected.starts_with("https://") || selected.starts_with("http://");
    let (label, target) = match (selected.is_empty(), is_address) {
        (true, _) => (LINK_LABEL, LINK_TARGET),
        (false, true) => (LINK_LABEL, selected),
        (false, false) => (selected, LINK_TARGET),
    };
    let label_start = selection.start + 1;
    let target_start = label_start + label.len() + 2;
    let placeholder = if selected.is_empty() || is_address {
        label_start..label_start + label.len()
    } else {
        target_start..target_start + target.len()
    };
    TextEdit {
        replacement: format!("[{label}]({target})"),
        selection: placeholder,
        range: selection,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ListMarker {
    Bullet,
    Number(u32),
}

struct ListPrefix<'a> {
    indent: &'a str,
    marker: ListMarker,
    symbol: &'a str,
    len: usize,
}

fn list_prefix(line: &str) -> Option<ListPrefix<'_>> {
    let unindented = line.trim_start_matches([' ', '\t']);
    let indent = &line[..line.len() - unindented.len()];
    let digits = unindented.len()
        - unindented
            .trim_start_matches(|ch| char::is_ascii_digit(&ch))
            .len();
    let (marker, symbol_len) = if digits == 0 {
        (
            ListMarker::Bullet,
            unindented
                .find(['-', '*', '+'])
                .filter(|index| *index == 0)?
                + 1,
        )
    } else {
        unindented[digits..].strip_prefix(['.', ')'])?;
        (
            ListMarker::Number(unindented[..digits].parse().ok()?),
            digits + 1,
        )
    };
    unindented[symbol_len..].strip_prefix(' ')?;
    Some(ListPrefix {
        indent,
        marker,
        symbol: &unindented[..symbol_len],
        len: indent.len() + symbol_len + 1,
    })
}

fn quote_prefix_len(line: &str) -> usize {
    match line.strip_prefix('>') {
        Some(rest) if rest.starts_with(' ') => 2,
        Some(_) => 1,
        None => 0,
    }
}

fn block_prefix_len(line: &str) -> usize {
    let quote = quote_prefix_len(line);
    quote + list_prefix(&line[quote..]).map_or(0, |prefix| prefix.len)
}

/// Without a blank line, Markdown reads the next paragraph as part of the new block.
fn separate_following_line(plan: &mut EditPlan, text: &str, block_end: usize) {
    if block_end == text.len() {
        return;
    }
    let next = &text[line_around(text, block_end + 1)];
    if !is_blank(next) && block_prefix_len(next) == 0 {
        plan.replace(block_end..block_end, "\n");
    }
}

fn toggle_list(text: &str, selection: Range<usize>, numbered: bool) -> Option<TextEdit> {
    let is_this_kind = |marker: ListMarker| matches!(marker, ListMarker::Number(_)) == numbered;
    let mut lines = lines_in(text, &selection);
    if lines.len() > 1 {
        lines.retain(|line| !is_blank(&text[line.clone()]));
    }
    let last_end = lines.last()?.end;
    let is_on = lines.iter().all(|line| {
        list_prefix(&text[line.clone()]).is_some_and(|prefix| is_this_kind(prefix.marker))
    });

    let mut plan = EditPlan::default();
    for (index, line) in lines.iter().enumerate() {
        let content = &text[line.clone()];
        let indent = content.len() - content.trim_start_matches([' ', '\t']).len();
        let prefix_end = list_prefix(content).map_or(indent, |prefix| prefix.len);
        let marker = match (is_on, numbered) {
            (true, _) => String::new(),
            (false, true) => format!("{}. ", index + 1),
            (false, false) => "- ".to_string(),
        };
        plan.replace(line.start + indent..line.start + prefix_end, marker);
    }
    if !is_on {
        separate_following_line(&mut plan, text, last_end);
    }
    plan.finish(text, selection)
}

fn toggle_quote(text: &str, selection: Range<usize>) -> Option<TextEdit> {
    let lines = lines_in(text, &selection);
    let last_end = lines.last()?.end;
    let is_on = lines
        .iter()
        .all(|line| is_blank(&text[line.clone()]) || quote_prefix_len(&text[line.clone()]) > 0)
        && lines.iter().any(|line| !is_blank(&text[line.clone()]));

    let mut plan = EditPlan::default();
    for line in &lines {
        if is_on {
            let prefix = quote_prefix_len(&text[line.clone()]);
            plan.replace(line.start..line.start + prefix, "");
        } else {
            plan.replace(line.start..line.start, "> ");
        }
    }
    if !is_on {
        separate_following_line(&mut plan, text, last_end);
    }
    plan.finish(text, selection)
}

/// What Enter does inside a list or a quote: it starts the next item, and on an empty item it
/// ends the block. The blank line it leaves there keeps the text below out of the last item.
/// `None` makes Enter a plain line break.
pub fn continue_block(text: &str, caret: usize) -> Option<TextEdit> {
    let fences_above = text[..caret]
        .lines()
        .filter(|line| line.trim_start().starts_with(CODE_FENCE))
        .count();
    if fences_above % 2 == 1 {
        return None;
    }
    let line = line_around(text, caret);
    let content = &text[line.clone()];
    let prefix_len = block_prefix_len(content);
    if prefix_len == 0 || caret < line.start + prefix_len {
        return None;
    }
    if is_blank(&content[prefix_len..]) {
        let after_blank_line = line.start + 1;
        return Some(TextEdit {
            range: line,
            replacement: "\n".to_string(),
            selection: after_blank_line..after_blank_line,
        });
    }

    let quote = &content[..quote_prefix_len(content)];
    let list = list_prefix(&content[quote.len()..]);
    let next_item = match &list {
        Some(ListPrefix {
            indent,
            marker: ListMarker::Number(number),
            symbol,
            ..
        }) => {
            let delimiter = &symbol[symbol.len() - 1..];
            format!("{indent}{}{delimiter} ", number.saturating_add(1))
        }
        Some(prefix) => format!("{}{} ", prefix.indent, prefix.symbol),
        None => String::new(),
    };
    let mut plan = EditPlan::default();
    plan.replace(caret..caret, format!("\n{quote}{next_item}"));
    if let Some(ListPrefix {
        indent,
        marker: ListMarker::Number(number),
        ..
    }) = list
    {
        renumber_after(&mut plan, text, line.end, indent, number.saturating_add(2));
    }
    plan.finish(text, caret..caret)
}

fn renumber_after(plan: &mut EditPlan, text: &str, line_end: usize, indent: &str, first: u32) {
    let mut end = line_end;
    let mut number = first;
    while end < text.len() {
        let line = line_around(text, end + 1);
        end = line.end;
        let Some(prefix) = list_prefix(&text[line.clone()]) else {
            break;
        };
        if prefix.indent.len() > indent.len() {
            continue;
        }
        let ListMarker::Number(_) = prefix.marker else {
            break;
        };
        if prefix.indent != indent {
            break;
        }
        let digits = line.start + indent.len()..line.start + prefix.len - 2;
        plan.replace(digits, number.to_string());
        number = number.saturating_add(1);
    }
}

/// Nests the selected list items one level deeper, or one level back out.
pub fn shift_list_level(text: &str, selection: Range<usize>, deeper: bool) -> Option<TextEdit> {
    let mut plan = EditPlan::default();
    for line in lines_in(text, &selection) {
        let Some(prefix) = list_prefix(&text[line.clone()]) else {
            continue;
        };
        let step = prefix.symbol.len() + 1;
        if deeper {
            plan.replace(line.start..line.start, " ".repeat(step));
        } else {
            let removed = prefix.indent.len().min(step);
            if removed > 0 {
                plan.replace(line.start..line.start + removed, "");
            }
        }
    }
    plan.finish(text, selection)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `[` and `]` mark the selection, and `|` marks a caret.
    fn parse(marked: &str) -> (String, Range<usize>) {
        if let Some(caret) = marked.find('|') {
            return (marked.replacen('|', "", 1), caret..caret);
        }
        let start = marked.find('[').expect("selection start");
        let end = marked.rfind(']').expect("selection end") - 1;
        let text = format!(
            "{}{}{}",
            &marked[..start],
            &marked[start + 1..=end],
            &marked[end + 2..]
        );
        (text, start..end)
    }

    fn show(text: &str, edit: Option<TextEdit>) -> String {
        let edit = edit.expect("an edit");
        let mut result = text.to_string();
        result.replace_range(edit.range, &edit.replacement);
        if edit.selection.is_empty() {
            result.insert(edit.selection.start, '|');
        } else {
            result.insert(edit.selection.end, ']');
            result.insert(edit.selection.start, '[');
        }
        result
    }

    fn format(kind: MarkdownFormat, marked: &str) -> String {
        let (text, selection) = parse(marked);
        show(&text, toggle_format(kind, &text, selection))
    }

    #[test]
    fn inline_formats_wrap_and_unwrap_the_selection() {
        use MarkdownFormat::*;
        for (kind, off, on) in [
            (Bold, "say [안녕] now", "say **[안녕]** now"),
            (Italic, "say [안녕] now", "say *[안녕]* now"),
            (Strikethrough, "say [no] now", "say ~~[no]~~ now"),
            (Code, "run [ls] now", "run `[ls]` now"),
            (Bold, "say *[both]* now", "say ***[both]*** now"),
            (Italic, "say **[both]** now", "say ***[both]*** now"),
        ] {
            assert_eq!(format(kind, off), on);
            assert_eq!(format(kind, on), off);
        }
        assert_eq!(format(Bold, "a [**b**] c"), "a [b] c");
        assert_eq!(format(Bold, "[a **b** c]"), "**[a b c]**");
        assert_eq!(format(Bold, "x[ word ]y"), "x **[word]** y");
        assert_eq!(
            format(Bold, "[- one\n\n- two]"),
            "- **[one**\n\n- **two]**",
            "each list item is bold by itself"
        );
    }

    #[test]
    fn a_caret_opens_then_leaves_then_drops_an_empty_pair() {
        use MarkdownFormat::*;
        assert_eq!(format(Bold, "a |"), "a **|**");
        assert_eq!(format(Bold, "a **|**"), "a |");
        assert_eq!(format(Bold, "a **b|**"), "a **b**|");
        assert_eq!(format(Italic, "**|**"), "***|***");
    }

    #[test]
    fn links_select_the_part_that_is_still_missing() {
        use MarkdownFormat::Link;
        let (text, selection) = parse("see [the doc] here");
        let edit = toggle_format(Link, &text, selection).expect("edit");
        assert_eq!(edit.replacement, "[the doc](url)");
        assert_eq!(&edit.replacement[edit.selection.start - 4..][..3], "url");

        let (text, selection) = parse("[https://pigeon.dev]");
        let edit = toggle_format(Link, &text, selection).expect("edit");
        assert_eq!(edit.replacement, "[text](https://pigeon.dev)");
        assert_eq!(edit.selection, 1..5);
    }

    #[test]
    fn block_formats_toggle_every_selected_line() {
        use MarkdownFormat::*;
        assert_eq!(format(BulletedList, "[one\n\ntwo]"), "- [one\n\n- two]");
        assert_eq!(format(BulletedList, "- [one\n- two]"), "[one\ntwo]");
        assert_eq!(
            format(NumberedList, "[- one\n- two]"),
            "[1. one\n2. two]",
            "one list kind replaces the other"
        );
        assert_eq!(format(NumberedList, "|"), "1. |");
        assert_eq!(
            format(Quote, "on|e\ntwo"),
            "> on|e\n\ntwo",
            "a blank line keeps the next paragraph out of the quote"
        );
        assert_eq!(format(Quote, "> on|e"), "on|e");
        assert_eq!(
            format(Code, "[let a;\nlet b;]"),
            "```\n[let a;\nlet b;]\n```"
        );
        assert_eq!(
            format(Code, "```\n[let a;\nlet b;]\n```"),
            "[let a;\nlet b;]"
        );
    }

    #[test]
    fn enter_continues_a_block_and_ends_it_on_an_empty_item() {
        let enter = |marked: &str| {
            let (text, caret) = parse(marked);
            continue_block(&text, caret.start).map(|edit| show(&text, Some(edit)))
        };
        assert_eq!(enter("- one|").as_deref(), Some("- one\n- |"));
        assert_eq!(enter("- one\n- |").as_deref(), Some("- one\n\n|"));
        assert_eq!(enter("> hi|").as_deref(), Some("> hi\n> |"));
        assert_eq!(
            enter("1. a|\n2. b\n   - c\n3. d").as_deref(),
            Some("1. a\n2. |\n3. b\n   - c\n4. d")
        );
        assert_eq!(enter("plain|"), None);
        assert_eq!(enter("|- one"), None);
        assert_eq!(enter("```\n- one|"), None, "code keeps plain line breaks");
    }

    #[test]
    fn tab_nests_list_items_only() {
        let shift = |marked: &str, deeper: bool| {
            let (text, selection) = parse(marked);
            shift_list_level(&text, selection, deeper).map(|edit| show(&text, Some(edit)))
        };
        assert_eq!(shift("- a\n- b|", true).as_deref(), Some("- a\n  - b|"));
        assert_eq!(shift("- a\n  - b|", false).as_deref(), Some("- a\n- b|"));
        assert_eq!(shift("1. a|", true).as_deref(), Some("   1. a|"));
        assert_eq!(shift("plain|", true), None);
        assert_eq!(shift("- a|", false), None);
    }
}
