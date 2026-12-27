use std::ops::Range;

use unicode_segmentation::UnicodeSegmentation;

pub fn utf16_len(s: &str) -> usize {
    s.encode_utf16().count()
}

pub fn utf16_to_utf8_offset(s: &str, utf16_offset: usize) -> usize {
    let mut current_utf16 = 0;
    for (byte_idx, ch) in s.char_indices() {
        if current_utf16 >= utf16_offset {
            return byte_idx;
        }
        let next_utf16 = current_utf16 + ch.len_utf16();
        if utf16_offset < next_utf16 {
            return byte_idx;
        }
        current_utf16 = next_utf16;
    }
    s.len()
}

pub fn utf8_to_utf16_offset(s: &str, utf8_offset: usize) -> usize {
    let clamped = floor_char_boundary(s, utf8_offset.min(s.len()));
    s[..clamped].chars().map(char::len_utf16).sum()
}

pub fn utf16_range_to_utf8(s: &str, range: Range<usize>) -> Range<usize> {
    let (start_u16, end_u16) = normalize_range(range);
    let start = utf16_to_utf8_offset(s, start_u16);
    let end = utf16_to_utf8_offset(s, end_u16);
    start..end
}

pub fn utf8_range_to_utf16(s: &str, range: Range<usize>) -> Range<usize> {
    let (start_u8, end_u8) = normalize_range(range);
    let start = utf8_to_utf16_offset(s, start_u8);
    let end = utf8_to_utf16_offset(s, end_u8);
    start..end
}

/// The grapheme that covers byte `offset`, or the last one in `within` when `offset` is past it.
pub fn grapheme_range_at(text: &str, within: Range<usize>, offset: usize) -> Range<usize> {
    let mut under = within.start..within.start;
    for (index, grapheme) in text[within.clone()].grapheme_indices(true) {
        let start = within.start + index;
        if start > offset {
            break;
        }
        under = start..start + grapheme.len();
    }
    under
}

fn floor_char_boundary(s: &str, mut byte_idx: usize) -> usize {
    byte_idx = byte_idx.min(s.len());
    while byte_idx > 0 && !s.is_char_boundary(byte_idx) {
        byte_idx -= 1;
    }
    byte_idx
}

fn normalize_range(range: Range<usize>) -> (usize, usize) {
    if range.start <= range.end {
        (range.start, range.end)
    } else {
        (range.end, range.start)
    }
}

const UNDO_LIMIT: usize = 500;

/// Where a caret command goes, before any layout-aware line wrapping is applied.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TextMotion {
    PreviousGrapheme,
    NextGrapheme,
    PreviousWord,
    NextWord,
    LineStart,
    LineEnd,
    /// The start of the hard line, or of the one before it from there.
    PreviousParagraph,
    /// The end of the hard line, or of the one after it from there.
    NextParagraph,
    DocumentStart,
    DocumentEnd,
}

impl TextMotion {
    fn is_backward(self) -> bool {
        matches!(
            self,
            Self::PreviousGrapheme
                | Self::PreviousWord
                | Self::LineStart
                | Self::PreviousParagraph
                | Self::DocumentStart
        )
    }
}

/// One replacement of `range` by `replacement`, with the selection it leaves behind.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TextEdit {
    pub range: Range<usize>,
    pub replacement: String,
    pub selection: Range<usize>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EditKind {
    Typing,
    Deleting,
    Discrete,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct SelectionState {
    range: Range<usize>,
    reversed: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct RecordedEdit {
    at: usize,
    removed: String,
    inserted: String,
    before: SelectionState,
    after: SelectionState,
}

impl RecordedEdit {
    fn inserted_end(&self) -> usize {
        self.at + self.inserted.len()
    }

    /// Folds `next` into this edit when both belong to one run of typing or deleting.
    fn absorb(&mut self, next: &RecordedEdit, kind: EditKind) -> bool {
        let next_end = next.at + next.removed.len();
        match kind {
            EditKind::Discrete => return false,
            EditKind::Typing => {
                let is_inside = next.at >= self.at && next_end <= self.inserted_end();
                let is_append = next.removed.is_empty() && next.at == self.inserted_end();
                if !is_inside || (is_append && starts_new_word(&self.inserted, &next.inserted)) {
                    return false;
                }
                let relative = next.at - self.at..next_end - self.at;
                self.inserted.replace_range(relative, &next.inserted);
            }
            EditKind::Deleting => {
                if !self.inserted.is_empty() || !next.inserted.is_empty() {
                    return false;
                }
                if next_end == self.at {
                    self.removed.insert_str(0, &next.removed);
                    self.at = next.at;
                } else if next.at == self.at {
                    self.removed.push_str(&next.removed);
                } else {
                    return false;
                }
            }
        }
        self.after = next.after.clone();
        true
    }
}

fn starts_new_word(typed: &str, next: &str) -> bool {
    typed.chars().next_back().is_some_and(char::is_whitespace)
        && next.chars().next().is_some_and(|ch| !ch.is_whitespace())
}

fn is_word(segment: &str) -> bool {
    segment.chars().any(|ch| ch.is_alphanumeric() || ch == '_')
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct EditHistory {
    undo: Vec<RecordedEdit>,
    redo: Vec<RecordedEdit>,
    open_run: Option<EditKind>,
}

impl EditHistory {
    fn record(&mut self, edit: RecordedEdit, kind: EditKind) {
        if edit.removed == edit.inserted {
            return;
        }
        self.redo.clear();
        if self.open_run == Some(kind)
            && let Some(last) = self.undo.last_mut()
            && last.absorb(&edit, kind)
        {
            if last.removed == last.inserted {
                self.undo.pop();
                self.open_run = None;
            }
            return;
        }
        if self.undo.len() == UNDO_LIMIT {
            self.undo.remove(0);
        }
        self.undo.push(edit);
        self.open_run = Some(kind);
    }

    fn end_run(&mut self) {
        self.open_run = None;
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TextBuffer {
    text: String,
    selected_range: Range<usize>,
    marked_range: Option<Range<usize>>,
    selection_reversed: bool,
    history: EditHistory,
}

impl TextBuffer {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn from_text(text: impl Into<String>) -> Self {
        let mut buffer = Self::default();
        buffer.set_text(text);
        buffer
    }

    pub fn text(&self) -> &str {
        &self.text
    }

    pub fn is_empty(&self) -> bool {
        self.text.is_empty()
    }

    /// Replaces the document. The undo history belongs to the old one, so it goes too.
    pub fn set_text(&mut self, text: impl Into<String>) {
        self.text = text.into();
        self.marked_range = None;
        self.history = EditHistory::default();
        self.place_caret(self.text.len());
    }

    pub fn clear(&mut self) {
        self.set_text(String::new());
    }

    pub fn selected_range_utf8(&self) -> Range<usize> {
        self.selected_range.clone()
    }

    pub fn selected_range_utf16(&self) -> Range<usize> {
        utf8_range_to_utf16(&self.text, self.selected_range.clone())
    }

    pub fn selected_text(&self) -> &str {
        &self.text[self.selected_range.clone()]
    }

    pub fn has_selection(&self) -> bool {
        !self.selected_range.is_empty()
    }

    pub fn selection_reversed(&self) -> bool {
        self.selection_reversed
    }

    pub fn marked_range_utf8(&self) -> Option<Range<usize>> {
        self.marked_range.clone()
    }

    pub fn marked_range_utf16(&self) -> Option<Range<usize>> {
        self.marked_range
            .clone()
            .map(|r| utf8_range_to_utf16(&self.text, r))
    }

    pub fn has_marked_text(&self) -> bool {
        self.marked_range.is_some()
    }

    pub fn should_defer_key_to_ime(&self) -> bool {
        self.marked_range.is_some()
    }

    pub fn should_allow_chip_tokenization(&self) -> bool {
        self.marked_range.is_none()
    }

    fn selection_state(&self) -> SelectionState {
        SelectionState {
            range: self.selected_range.clone(),
            reversed: self.selection_reversed,
        }
    }

    fn place_caret(&mut self, offset: usize) {
        self.selected_range = offset..offset;
        self.selection_reversed = false;
    }

    pub fn set_selected_range_utf8(&mut self, range: Range<usize>) {
        let (start, end) = normalize_range(range);
        let start = floor_char_boundary(&self.text, start);
        let end = floor_char_boundary(&self.text, end);
        self.selected_range = start..end;
        self.selection_reversed = false;
        self.history.end_run();
    }

    pub fn set_selected_range_utf16(&mut self, range_utf16: Range<usize>) {
        self.set_selected_range_utf8(utf16_range_to_utf8(&self.text, range_utf16));
    }

    pub fn text_for_range_utf16(&self, range_utf16: Range<usize>) -> (String, Range<usize>) {
        let range_utf8 = utf16_range_to_utf8(&self.text, range_utf16);
        let adjusted_utf16 = utf8_range_to_utf16(&self.text, range_utf8.clone());
        (self.text[range_utf8].to_string(), adjusted_utf16)
    }

    fn splice(
        &mut self,
        range: Range<usize>,
        inserted: &str,
        selection: Range<usize>,
        kind: EditKind,
    ) {
        let before = self.selection_state();
        let removed = self.text[range.clone()].to_string();
        self.text.replace_range(range.clone(), inserted);
        self.selected_range = floor_char_boundary(&self.text, selection.start)
            ..floor_char_boundary(&self.text, selection.end);
        self.selection_reversed = false;
        let edit = RecordedEdit {
            at: range.start,
            removed,
            inserted: inserted.to_string(),
            before,
            after: self.selection_state(),
        };
        self.history.record(edit, kind);
    }

    /// Text typed by the user or committed by an input method.
    pub fn replace_text_in_range(&mut self, range_utf16: Option<Range<usize>>, new_text: &str) {
        let range = self.resolve_replacement_range(range_utf16);
        let caret = range.start + new_text.len();
        self.marked_range = None;
        self.splice(range, new_text, caret..caret, EditKind::Typing);
    }

    /// Text that arrives in one step, such as a paste. It undoes in one step too.
    pub fn insert_as_one_edit(&mut self, new_text: &str) {
        let range = self.resolve_replacement_range(None);
        let caret = range.start + new_text.len();
        self.marked_range = None;
        self.splice(range, new_text, caret..caret, EditKind::Discrete);
    }

    pub fn apply_edit(&mut self, edit: TextEdit) {
        self.commit_preedit();
        let (start, end) = normalize_range(edit.range);
        let start = floor_char_boundary(&self.text, start);
        let end = floor_char_boundary(&self.text, end);
        self.splice(
            start..end,
            &edit.replacement,
            edit.selection,
            EditKind::Discrete,
        );
    }

    pub fn replace_and_mark_text_in_range(
        &mut self,
        range_utf16: Option<Range<usize>>,
        new_text: &str,
        new_selected_range_utf16: Option<Range<usize>>,
    ) {
        let range = self.resolve_replacement_range(range_utf16);
        let mark_start = range.start;
        let mark_end = mark_start + new_text.len();
        let selection = match new_selected_range_utf16 {
            Some(relative) => {
                let relative = utf16_range_to_utf8(new_text, relative);
                mark_start + relative.start..mark_start + relative.end
            }
            None => mark_end..mark_end,
        };
        self.splice(range, new_text, selection, EditKind::Typing);
        self.marked_range = (!new_text.is_empty()).then_some(mark_start..mark_end);
    }

    pub fn unmark_text(&mut self) {
        self.marked_range = None;
    }

    pub fn commit_preedit(&mut self) -> bool {
        let Some(marked) = self.marked_range.take() else {
            return false;
        };
        self.place_caret(marked.end);
        true
    }

    pub fn undo(&mut self) -> bool {
        self.commit_preedit();
        let Some(edit) = self.history.undo.pop() else {
            return false;
        };
        self.text
            .replace_range(edit.at..edit.inserted_end(), &edit.removed);
        self.restore_selection(&edit.before);
        self.history.redo.push(edit);
        self.history.end_run();
        true
    }

    pub fn redo(&mut self) -> bool {
        self.commit_preedit();
        let Some(edit) = self.history.redo.pop() else {
            return false;
        };
        self.text
            .replace_range(edit.at..edit.at + edit.removed.len(), &edit.inserted);
        self.restore_selection(&edit.after);
        self.history.undo.push(edit);
        self.history.end_run();
        true
    }

    fn restore_selection(&mut self, state: &SelectionState) {
        self.selected_range = state.range.clone();
        self.selection_reversed = state.reversed;
    }

    pub fn backspace(&mut self) -> bool {
        self.delete_motion(TextMotion::PreviousGrapheme)
    }

    pub fn delete_forward(&mut self) -> bool {
        self.delete_motion(TextMotion::NextGrapheme)
    }

    /// Deletes the selection, or everything between the caret and where `motion` lands.
    pub fn delete_motion(&mut self, motion: TextMotion) -> bool {
        let target = self.motion_target(motion, true);
        self.delete_to(target, motion)
    }

    /// Like [`Self::delete_motion`] for a `target` the caller resolved from its own line layout.
    /// A line motion that has nowhere to go deletes the line break it is up against.
    pub fn delete_to(&mut self, target: usize, motion: TextMotion) -> bool {
        if self.marked_range.is_some() {
            return false;
        }
        let caret = self.cursor_offset();
        let range = if self.has_selection() {
            self.selected_range.clone()
        } else if target == caret {
            match motion {
                TextMotion::LineStart => self.prev_grapheme_boundary(caret)..caret,
                TextMotion::LineEnd => caret..self.next_grapheme_boundary(caret),
                _ => return false,
            }
        } else {
            let (start, end) = normalize_range(caret..target);
            floor_char_boundary(&self.text, start)..floor_char_boundary(&self.text, end)
        };
        if range.is_empty() {
            return false;
        }
        let is_single_step = !self.has_selection()
            && matches!(
                motion,
                TextMotion::PreviousGrapheme | TextMotion::NextGrapheme
            );
        let kind = if is_single_step {
            EditKind::Deleting
        } else {
            EditKind::Discrete
        };
        let caret = range.start;
        self.splice(range, "", caret..caret, kind);
        true
    }

    /// Where `motion` takes the caret. Without `extend`, a selection collapses to the edge that
    /// faces the motion before the motion applies.
    pub fn motion_target(&self, motion: TextMotion, extend: bool) -> usize {
        let has_selection = !extend && self.has_selection();
        let origin = match (has_selection, motion.is_backward()) {
            (true, true) => self.selected_range.start,
            (true, false) => self.selected_range.end,
            (false, _) => self.cursor_offset(),
        };
        match motion {
            TextMotion::PreviousGrapheme | TextMotion::NextGrapheme if has_selection => origin,
            TextMotion::PreviousGrapheme => self.prev_grapheme_boundary(origin),
            TextMotion::NextGrapheme => self.next_grapheme_boundary(origin),
            TextMotion::PreviousWord => self.previous_word_start(origin),
            TextMotion::NextWord => self.next_word_end(origin),
            TextMotion::LineStart => self.line_start_offset(origin),
            TextMotion::LineEnd => self.line_end_offset(origin),
            TextMotion::PreviousParagraph => {
                self.line_start_offset(self.prev_grapheme_boundary(origin))
            }
            TextMotion::NextParagraph => self.line_end_offset(self.next_grapheme_boundary(origin)),
            TextMotion::DocumentStart => 0,
            TextMotion::DocumentEnd => self.text.len(),
        }
    }

    pub fn move_by(&mut self, motion: TextMotion, extend: bool) {
        if self.marked_range.is_some() {
            return;
        }
        self.move_to(self.motion_target(motion, extend), extend);
    }

    pub fn move_to(&mut self, offset: usize, extend: bool) {
        if extend {
            self.extend_selection_to(offset);
        } else {
            self.set_selected_range_utf8(offset..offset);
        }
    }

    pub fn move_left(&mut self, extend_selection: bool) {
        self.move_by(TextMotion::PreviousGrapheme, extend_selection);
    }

    pub fn move_right(&mut self, extend_selection: bool) {
        self.move_by(TextMotion::NextGrapheme, extend_selection);
    }

    pub fn move_line_start(&mut self, extend_selection: bool) {
        self.move_by(TextMotion::LineStart, extend_selection);
    }

    pub fn move_line_end(&mut self, extend_selection: bool) {
        self.move_by(TextMotion::LineEnd, extend_selection);
    }

    pub fn insert_newline(&mut self) -> bool {
        if self.marked_range.is_some() {
            return false;
        }
        let range = self.selected_range.clone();
        let caret = range.start + 1;
        self.splice(range, "\n", caret..caret, EditKind::Typing);
        true
    }

    pub fn move_up(&mut self, extend_selection: bool) {
        if self.marked_range.is_some() {
            return;
        }
        let cursor = if !extend_selection && self.has_selection() {
            self.selected_range.start
        } else {
            self.cursor_offset()
        };
        let line_start = self.line_start_offset(cursor);
        let target = if line_start == 0 {
            0
        } else {
            let col = self.text[line_start..cursor].graphemes(true).count();
            let prev_line_end = line_start - 1;
            let prev_line_start = self.line_start_offset(prev_line_end);
            self.offset_at_grapheme_col(prev_line_start, prev_line_end, col)
        };
        self.move_to(target, extend_selection);
    }

    pub fn move_down(&mut self, extend_selection: bool) {
        if self.marked_range.is_some() {
            return;
        }
        let cursor = if !extend_selection && self.has_selection() {
            self.selected_range.end
        } else {
            self.cursor_offset()
        };
        let line_start = self.line_start_offset(cursor);
        let line_end = self.line_end_offset(cursor);
        let target = if line_end >= self.text.len() {
            self.text.len()
        } else {
            let col = self.text[line_start..cursor].graphemes(true).count();
            let next_line_start = line_end + 1;
            let next_line_end = self.line_end_offset(next_line_start);
            self.offset_at_grapheme_col(next_line_start, next_line_end, col)
        };
        self.move_to(target, extend_selection);
    }

    pub fn wrap_selection(&mut self, prefix: &str, suffix: &str) {
        self.commit_preedit();
        let range = self.selected_range.clone();
        let start = range.start + prefix.len();
        self.apply_edit(TextEdit {
            replacement: format!("{prefix}{}{suffix}", self.selected_text()),
            selection: start..start + range.len(),
            range,
        });
    }

    /// The word, gap, or symbol under the character at `offset`. At the end of a line it is the
    /// last one on that line.
    pub fn word_range_at(&self, offset: usize) -> Range<usize> {
        let line = self.line_range_at(offset);
        let mut under = line.start..line.start;
        for (index, segment) in self.text[line.clone()].split_word_bound_indices() {
            let start = line.start + index;
            if start > offset {
                break;
            }
            under = start..start + segment.len();
        }
        under
    }

    /// The hard line around `offset`, without its line break.
    pub fn line_range_at(&self, offset: usize) -> Range<usize> {
        self.line_start_offset(offset)..self.line_end_offset(offset)
    }

    /// Selects from `anchor` through `head`, keeping all of both. The caret ends up on the side
    /// of `head`, so a drag can turn around over its starting word or line.
    pub fn select_through(&mut self, anchor: Range<usize>, head: Range<usize>) {
        let is_reversed = head.start < anchor.start;
        self.set_selected_range_utf8(anchor.start.min(head.start)..anchor.end.max(head.end));
        self.selection_reversed = is_reversed;
    }

    fn previous_word_start(&self, offset: usize) -> usize {
        self.text[..floor_char_boundary(&self.text, offset)]
            .split_word_bound_indices()
            .rev()
            .find(|(_, segment)| is_word(segment))
            .map(|(index, _)| index)
            .unwrap_or(0)
    }

    fn next_word_end(&self, offset: usize) -> usize {
        let offset = floor_char_boundary(&self.text, offset);
        self.text[offset..]
            .split_word_bound_indices()
            .find(|(_, segment)| is_word(segment))
            .map(|(index, segment)| offset + index + segment.len())
            .unwrap_or(self.text.len())
    }

    fn line_start_offset(&self, offset: usize) -> usize {
        let clamped = floor_char_boundary(&self.text, offset);
        self.text[..clamped]
            .rfind('\n')
            .map(|pos| pos + 1)
            .unwrap_or(0)
    }

    fn line_end_offset(&self, offset: usize) -> usize {
        let clamped = floor_char_boundary(&self.text, offset);
        self.text[clamped..]
            .find('\n')
            .map(|rel| clamped + rel)
            .unwrap_or(self.text.len())
    }

    fn offset_at_grapheme_col(&self, line_start: usize, line_end: usize, col: usize) -> usize {
        let slice = &self.text[line_start..line_end];
        for (idx, (byte_off, _)) in slice.grapheme_indices(true).enumerate() {
            if idx == col {
                return line_start + byte_off;
            }
        }
        line_end
    }

    fn resolve_replacement_range(&self, range_utf16: Option<Range<usize>>) -> Range<usize> {
        if let Some(range) = range_utf16 {
            utf16_range_to_utf8(&self.text, range)
        } else if let Some(marked) = self.marked_range.clone() {
            marked
        } else {
            self.selected_range.clone()
        }
    }

    pub fn cursor_offset(&self) -> usize {
        if self.selection_reversed {
            self.selected_range.start
        } else {
            self.selected_range.end
        }
    }

    pub fn anchor_offset(&self) -> usize {
        if self.selection_reversed {
            self.selected_range.end
        } else {
            self.selected_range.start
        }
    }

    pub fn extend_selection_to(&mut self, new_cursor: usize) {
        let clamped = floor_char_boundary(&self.text, new_cursor);
        let anchor = self.anchor_offset();
        if clamped < anchor {
            self.selected_range = clamped..anchor;
            self.selection_reversed = true;
        } else {
            self.selected_range = anchor..clamped;
            self.selection_reversed = false;
        }
        self.history.end_run();
    }

    pub fn prev_grapheme_boundary(&self, offset: usize) -> usize {
        let clamped = floor_char_boundary(&self.text, offset);
        self.text[..clamped]
            .grapheme_indices(true)
            .next_back()
            .map(|(idx, _)| idx)
            .unwrap_or(0)
    }

    pub fn next_grapheme_boundary(&self, offset: usize) -> usize {
        let clamped = floor_char_boundary(&self.text, offset);
        self.text[clamped..]
            .grapheme_indices(true)
            .next()
            .map(|(_, grapheme)| clamped + grapheme.len())
            .unwrap_or(self.text.len())
    }
}
