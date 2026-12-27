use std::ops::Range;

use pigeon_core::text_buffer::{
    TextBuffer, TextEdit, TextMotion, utf8_range_to_utf16, utf8_to_utf16_offset, utf16_len,
    utf16_range_to_utf8, utf16_to_utf8_offset,
};
use proptest::prelude::*;

#[test]
fn utf16_utf8_conversions_handle_hangul_and_surrogate_pair_emoji() {
    let sample = "a한😀b";
    assert_eq!(utf16_len(sample), 5);

    assert_eq!(utf16_to_utf8_offset(sample, 0), 0);
    assert_eq!(utf16_to_utf8_offset(sample, 1), 1);
    assert_eq!(utf16_to_utf8_offset(sample, 2), 4);
    assert_eq!(utf16_to_utf8_offset(sample, 3), 4);
    assert_eq!(utf16_to_utf8_offset(sample, 4), 8);
    assert_eq!(utf16_to_utf8_offset(sample, 5), 9);
    assert_eq!(utf16_to_utf8_offset(sample, 999), 9);

    assert_eq!(utf8_to_utf16_offset(sample, 0), 0);
    assert_eq!(utf8_to_utf16_offset(sample, 1), 1);
    assert_eq!(utf8_to_utf16_offset(sample, 2), 1);
    assert_eq!(utf8_to_utf16_offset(sample, 4), 2);
    assert_eq!(utf8_to_utf16_offset(sample, 6), 2);
    assert_eq!(utf8_to_utf16_offset(sample, 8), 4);
    assert_eq!(utf8_to_utf16_offset(sample, 9), 5);
    assert_eq!(utf8_to_utf16_offset(sample, 500), 5);

    assert_eq!(
        utf16_range_to_utf8(sample, Range { start: 4, end: 1 }),
        1..8
    );
    assert_eq!(utf8_range_to_utf16(sample, 1..8), 1..4);
}

#[test]
fn hangul_two_set_composition_and_backspace_guard() {
    let mut buf = TextBuffer::new();
    buf.replace_text_in_range(None, "안녕하세");
    assert_eq!(buf.text(), "안녕하세");
    assert!(!buf.has_marked_text());
    assert!(buf.should_allow_chip_tokenization());

    buf.replace_and_mark_text_in_range(None, "ㅇ", None);
    assert_eq!(buf.text(), "안녕하세ㅇ");
    assert!(buf.has_marked_text());
    assert!(buf.should_defer_key_to_ime());
    assert!(!buf.should_allow_chip_tokenization());
    assert_eq!(buf.marked_range_utf16(), Some(4..5));

    assert!(!buf.backspace());
    assert_eq!(buf.text(), "안녕하세ㅇ");

    buf.replace_and_mark_text_in_range(None, "요", None);
    assert_eq!(buf.text(), "안녕하세 요".replace(' ', ""));
    assert_eq!(buf.marked_range_utf16(), Some(4..5));
    assert_eq!(buf.selected_range_utf16(), 5..5);

    buf.replace_and_mark_text_in_range(None, "ㅇ", None);
    assert_eq!(buf.text(), "안녕하세ㅇ");

    buf.replace_and_mark_text_in_range(None, "", None);
    assert_eq!(buf.text(), "안녕하세");
    assert_eq!(buf.marked_range_utf16(), None);
    assert_eq!(buf.selected_range_utf16(), 4..4);

    assert!(buf.backspace());
    assert_eq!(buf.text(), "안녕하");
}

#[test]
fn commit_preedit_is_idempotent_and_prevents_double_insertion() {
    let mut buf = TextBuffer::from_text("안녕하세");
    buf.replace_and_mark_text_in_range(None, "요", None);
    assert_eq!(buf.text(), "안녕하세요");
    assert_eq!(buf.marked_range_utf16(), Some(4..5));

    assert!(buf.commit_preedit());
    assert_eq!(buf.text(), "안녕하세요");
    assert_eq!(buf.marked_range_utf16(), None);
    assert_eq!(buf.selected_range_utf16(), 5..5);

    assert!(!buf.commit_preedit());
    assert_eq!(buf.text(), "안녕하세요");
    assert_eq!(buf.selected_range_utf16(), 5..5);
}

#[test]
fn grapheme_movement_and_deletion_respect_emoji_clusters() {
    let mut buf = TextBuffer::from_text("a👨‍👩‍👧‍👦한");
    assert_eq!(
        buf.selected_range_utf8(),
        buf.text().len()..buf.text().len()
    );

    buf.move_left(false);
    assert_eq!(&buf.text()[buf.selected_range_utf8().start..], "한");

    buf.move_left(false);
    assert_eq!(&buf.text()[buf.selected_range_utf8().start..], "👨‍👩‍👧‍👦한");

    assert!(buf.delete_forward());
    assert_eq!(buf.text(), "a한");

    let (slice, adjusted) = buf.text_for_range_utf16(0..99);
    assert_eq!(slice, "a한");
    assert_eq!(adjusted, 0..2);
}

#[test]
fn multiline_cursor_movement_newline_and_markdown_wrap_respect_ime_preedit() {
    let mut buf = TextBuffer::from_text("첫째 줄\n둘째 줄 테스트\n셋째");
    buf.set_selected_range_utf8("첫째 줄\n둘째".len().."첫째 줄\n둘째".len());

    buf.move_up(false);
    assert_eq!(buf.selected_range_utf8().start, "첫째".len());

    buf.move_down(false);
    assert_eq!(buf.selected_range_utf8().start, "첫째 줄\n둘째".len());

    buf.move_line_start(false);
    assert_eq!(buf.selected_range_utf8().start, "첫째 줄\n".len());

    buf.move_line_end(false);
    assert_eq!(
        buf.selected_range_utf8().start,
        "첫째 줄\n둘째 줄 테스트".len()
    );

    buf.replace_and_mark_text_in_range(None, "한", None);
    assert!(!buf.insert_newline());
    buf.commit_preedit();
    assert!(buf.insert_newline());
    assert!(buf.text().contains("둘째 줄 테스트한\n"));

    let mut md = TextBuffer::from_text("hello world");
    md.set_selected_range_utf8(6..11);
    md.wrap_selection("**", "**");
    assert_eq!(md.text(), "hello **world**");
}

fn caret_at(text: &str, caret: usize) -> TextBuffer {
    let mut buf = TextBuffer::from_text(text);
    buf.set_selected_range_utf8(caret..caret);
    buf
}

fn type_text(buf: &mut TextBuffer, text: &str) {
    for ch in text.chars() {
        buf.replace_text_in_range(None, &ch.to_string());
    }
}

#[test]
fn word_motions_stop_at_unicode_word_edges() {
    let text = "Hi, 안녕하세요 don't stop_me";
    let after = |needle: &str| text.find(needle).expect("needle in text") + needle.len();
    let mut buf = caret_at(text, 0);

    let mut stops = Vec::new();
    for _ in 0..5 {
        buf.move_by(TextMotion::NextWord, false);
        stops.push(buf.cursor_offset());
    }
    assert_eq!(
        stops,
        [
            after("Hi"),
            after("안녕하세요"),
            after("don't"),
            text.len(),
            text.len()
        ]
    );

    buf.move_by(TextMotion::PreviousWord, true);
    buf.move_by(TextMotion::PreviousWord, true);
    assert_eq!(buf.selected_text(), "don't stop_me");
    assert!(buf.selection_reversed());

    buf.move_by(TextMotion::PreviousWord, false);
    assert_eq!(buf.cursor_offset(), "Hi, ".len());
}

#[test]
fn word_and_line_deletions_respect_the_caret() {
    let mut buf = caret_at("첫 줄 하나\n둘째 줄", "첫 줄 하나".len());
    assert!(buf.delete_motion(TextMotion::PreviousWord));
    assert_eq!(buf.text(), "첫 줄 \n둘째 줄");
    assert!(buf.delete_motion(TextMotion::LineStart));
    assert_eq!(buf.text(), "\n둘째 줄");

    assert!(
        buf.delete_motion(TextMotion::LineEnd),
        "kills the line break"
    );
    assert_eq!(buf.text(), "둘째 줄");
    assert!(buf.delete_motion(TextMotion::NextWord));
    assert_eq!(buf.text(), " 줄");
    assert!(buf.delete_motion(TextMotion::LineEnd));
    assert_eq!(buf.text(), "");
    assert!(!buf.delete_motion(TextMotion::LineEnd));
}

#[test]
fn undo_reverts_typing_word_by_word_and_redo_replays_it() {
    let mut buf = TextBuffer::from_text("");
    type_text(&mut buf, "hello big world");

    assert!(buf.undo());
    assert_eq!(buf.text(), "hello big ");
    assert!(buf.undo());
    assert_eq!(buf.text(), "hello ");
    assert!(buf.redo());
    assert_eq!(buf.text(), "hello big ");

    type_text(&mut buf, "!");
    assert!(!buf.redo(), "a new edit drops the redo stack");
    buf.backspace();
    buf.backspace();
    assert_eq!(buf.text(), "hello big");
    assert!(buf.undo());
    assert_eq!(buf.text(), "hello big !", "a run of deletes undoes as one");
}

#[test]
fn undo_treats_a_hangul_syllable_run_as_one_edit() {
    let mut buf = TextBuffer::from_text("메모: ");
    for preedit in ["ㅎ", "하", "한"] {
        buf.replace_and_mark_text_in_range(None, preedit, None);
    }
    buf.replace_text_in_range(None, "한");
    for preedit in ["ㄱ", "그", "글"] {
        buf.replace_and_mark_text_in_range(None, preedit, None);
    }
    assert_eq!(buf.text(), "메모: 한글");

    assert!(buf.undo());
    assert_eq!(buf.text(), "메모: ");
    assert!(!buf.has_marked_text());
    assert!(!buf.undo());
    assert!(buf.redo());
    assert_eq!(buf.text(), "메모: 한글");
}

#[test]
fn a_formatting_edit_undoes_to_the_exact_prior_selection() {
    let mut buf = TextBuffer::from_text("hello world");
    buf.set_selected_range_utf8(6..11);
    buf.extend_selection_to(6);
    buf.apply_edit(TextEdit {
        range: 0..5,
        replacement: "HELLO".to_string(),
        selection: 0..5,
    });
    assert_eq!(buf.selected_text(), "HELLO");
    assert!(buf.undo());
    assert_eq!(buf.text(), "hello world");
    assert_eq!(buf.selected_range_utf8(), 6..6);
}

#[test]
fn word_and_line_selection_follow_the_clicked_character() {
    let text = "Lunch at 12:30?\n내일 봐요";
    let buf = TextBuffer::from_text(text);
    let word = |offset: usize| &text[buf.word_range_at(offset)];
    assert_eq!(word(2), "Lunch");
    assert_eq!(word(5), " ");
    assert_eq!(word(text.find('?').expect("question mark")), "?");
    assert_eq!(word(text.find('\n').expect("line break")), "?");
    assert_eq!(word(text.find('봐').expect("word")), "봐요");
    assert_eq!(&text[buf.line_range_at(3)], "Lunch at 12:30?");

    let mut drag = TextBuffer::from_text("one two three");
    drag.select_through(4..7, 8..13);
    assert_eq!(drag.selected_text(), "two three");
    drag.select_through(4..7, 0..3);
    assert_eq!(drag.selected_text(), "one two");
    assert_eq!(drag.cursor_offset(), 0);
}

#[derive(Debug, Clone)]
enum FuzzOp {
    Replace {
        range: Option<Range<usize>>,
        text: String,
    },
    Mark {
        range: Option<Range<usize>>,
        text: String,
        sel: Option<Range<usize>>,
    },
    Unmark,
    CommitPreedit,
    SetSelection(Range<usize>),
    Backspace,
    DeleteForward,
    MoveLeft(bool),
    MoveRight(bool),
    ReadRange(Range<usize>),
    Motion(TextMotion, bool),
    DeleteMotion(TextMotion),
    Undo,
    Redo,
}

fn motion_strategy() -> impl Strategy<Value = TextMotion> {
    prop_oneof![
        Just(TextMotion::PreviousWord),
        Just(TextMotion::NextWord),
        Just(TextMotion::LineStart),
        Just(TextMotion::LineEnd),
        Just(TextMotion::PreviousParagraph),
        Just(TextMotion::NextParagraph),
        Just(TextMotion::DocumentStart),
        Just(TextMotion::DocumentEnd),
    ]
}

fn mixed_unicode_string() -> impl Strategy<Value = String> {
    let alphabet = prop_oneof![
        Just("a"),
        Just(" "),
        Just("한"),
        Just("글"),
        Just("ㅎ"),
        Just("ㅏ"),
        Just("ㄴ"),
        Just("😀"),
        Just("🚀"),
        Just("👨‍👩‍👧‍👦"),
        Just("e\u{0301}"),
        Just("\n"),
    ];
    prop::collection::vec(alphabet, 0..8).prop_map(|parts| parts.concat())
}

fn opt_range() -> impl Strategy<Value = Option<Range<usize>>> {
    prop_oneof![
        Just(None),
        (0usize..24, 0usize..24).prop_map(|(a, b)| Some(a..b)),
    ]
}

fn fuzz_op_strategy() -> impl Strategy<Value = FuzzOp> {
    prop_oneof![
        (opt_range(), mixed_unicode_string())
            .prop_map(|(range, text)| FuzzOp::Replace { range, text }),
        (opt_range(), mixed_unicode_string(), opt_range())
            .prop_map(|(range, text, sel)| FuzzOp::Mark { range, text, sel }),
        Just(FuzzOp::Unmark),
        Just(FuzzOp::CommitPreedit),
        (0usize..24, 0usize..24).prop_map(|(a, b)| FuzzOp::SetSelection(a..b)),
        Just(FuzzOp::Backspace),
        Just(FuzzOp::DeleteForward),
        any::<bool>().prop_map(FuzzOp::MoveLeft),
        any::<bool>().prop_map(FuzzOp::MoveRight),
        (0usize..24, 0usize..24).prop_map(|(a, b)| FuzzOp::ReadRange(a..b)),
        (motion_strategy(), any::<bool>()).prop_map(|(m, extend)| FuzzOp::Motion(m, extend)),
        motion_strategy().prop_map(FuzzOp::DeleteMotion),
        Just(FuzzOp::Undo),
        Just(FuzzOp::Redo),
    ]
}

fn assert_buffer_invariants(buf: &TextBuffer) {
    let text = buf.text();
    let sel = buf.selected_range_utf8();
    assert!(sel.start <= sel.end);
    assert!(sel.end <= text.len());
    assert!(text.is_char_boundary(sel.start));
    assert!(text.is_char_boundary(sel.end));

    let sel16 = buf.selected_range_utf16();
    assert_eq!(utf16_range_to_utf8(text, sel16), sel);

    if let Some(marked) = buf.marked_range_utf8() {
        assert!(marked.start <= marked.end);
        assert!(marked.end <= text.len());
        assert!(text.is_char_boundary(marked.start));
        assert!(text.is_char_boundary(marked.end));
        assert!(buf.should_defer_key_to_ime());
        assert!(!buf.should_allow_chip_tokenization());

        let marked16 = buf.marked_range_utf16().unwrap();
        assert_eq!(utf16_range_to_utf8(text, marked16), marked);
    } else {
        assert!(!buf.should_defer_key_to_ime());
        assert!(buf.should_allow_chip_tokenization());
    }
}

proptest! {
    #[test]
    fn proptest_utf16_utf8_round_trip_never_splits_char_boundaries(
        s in mixed_unicode_string(),
        u16_idx in 0usize..40,
        u8_idx in 0usize..80,
    ) {
        let converted_u8 = utf16_to_utf8_offset(&s, u16_idx);
        prop_assert!(converted_u8 <= s.len());
        prop_assert!(s.is_char_boundary(converted_u8));

        let round_trip_u16 = utf8_to_utf16_offset(&s, converted_u8);
        prop_assert!(round_trip_u16 <= utf16_len(&s));
        prop_assert_eq!(utf16_to_utf8_offset(&s, round_trip_u16), converted_u8);

        let clamped_u16 = utf8_to_utf16_offset(&s, u8_idx);
        prop_assert!(clamped_u16 <= utf16_len(&s));
        let back_u8 = utf16_to_utf8_offset(&s, clamped_u16);
        prop_assert!(s.is_char_boundary(back_u8));
    }

    #[test]
    fn proptest_text_buffer_arbitrary_ime_sequences_preserve_all_invariants(
        initial in mixed_unicode_string(),
        ops in prop::collection::vec(fuzz_op_strategy(), 1..40),
    ) {
        let mut buf = TextBuffer::from_text(initial.clone());
        assert_buffer_invariants(&buf);

        for op in ops {
            match op {
                FuzzOp::Replace { range, text } => buf.replace_text_in_range(range, &text),
                FuzzOp::Mark { range, text, sel } => buf.replace_and_mark_text_in_range(range, &text, sel),
                FuzzOp::Unmark => buf.unmark_text(),
                FuzzOp::CommitPreedit => {
                    let had = buf.has_marked_text();
                    let committed = buf.commit_preedit();
                    prop_assert_eq!(had, committed);
                    prop_assert!(!buf.commit_preedit());
                }
                FuzzOp::SetSelection(r) => buf.set_selected_range_utf16(r),
                FuzzOp::Backspace => {
                    let before = buf.text().to_string();
                    let had_mark = buf.has_marked_text();
                    let mutated = buf.backspace();
                    if had_mark {
                        prop_assert!(!mutated);
                        prop_assert_eq!(buf.text(), before);
                    }
                }
                FuzzOp::DeleteForward => {
                    let before = buf.text().to_string();
                    let had_mark = buf.has_marked_text();
                    let mutated = buf.delete_forward();
                    if had_mark {
                        prop_assert!(!mutated);
                        prop_assert_eq!(buf.text(), before);
                    }
                }
                FuzzOp::MoveLeft(ext) => buf.move_left(ext),
                FuzzOp::MoveRight(ext) => buf.move_right(ext),
                FuzzOp::ReadRange(r) => {
                    let (slice, adj) = buf.text_for_range_utf16(r);
                    let u8_r = utf16_range_to_utf8(buf.text(), adj);
                    prop_assert_eq!(slice, &buf.text()[u8_r]);
                }
                FuzzOp::Motion(motion, extend) => buf.move_by(motion, extend),
                FuzzOp::DeleteMotion(motion) => {
                    buf.delete_motion(motion);
                }
                FuzzOp::Undo => {
                    buf.undo();
                }
                FuzzOp::Redo => {
                    buf.redo();
                }
            }
            assert_buffer_invariants(&buf);
        }

        while buf.redo() {}
        let latest = buf.text().to_string();
        while buf.undo() {
            assert_buffer_invariants(&buf);
        }
        prop_assert_eq!(buf.text(), initial);
        while buf.redo() {}
        prop_assert_eq!(buf.text(), latest);
    }
}
