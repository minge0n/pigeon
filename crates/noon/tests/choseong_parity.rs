use noon::utils::choseong::{contains_with_choseong, initials, match_score};

#[test]
fn extracts_hangul_choseong_and_preserves_other_characters() {
    assert_eq!(initials("제품"), "ㅈㅍ");
    assert_eq!(initials("한글"), "ㅎㄱ");
    assert_eq!(initials("제품 런칭"), "ㅈㅍ ㄹㅊ");
    assert_eq!(initials("회의록 v2"), "ㅎㅇㄹ v2");
    assert_eq!(initials("Pigeon Mail"), "Pigeon Mail");
}

#[test]
fn matches_choseong_mixed_hangul_and_latin_queries() {
    assert!(contains_with_choseong("제품 리뷰", "ㅈㅍ"));
    assert!(contains_with_choseong("제품 런칭", "ㅈㅍㄹ"));
    assert!(contains_with_choseong("회의록", "ㅎㅇ"));
    assert!(contains_with_choseong("고객 인터뷰", "ㄱㅇ"));
    assert!(contains_with_choseong("제품 런칭", "제ㅍ"));
    assert!(contains_with_choseong("한글 메일 확인", "ㅎㄱ"));
    assert!(contains_with_choseong("Pigeon Inbox", "inbox"));
    assert!(contains_with_choseong("Pigeon Inbox", "PIG"));
    assert!(!contains_with_choseong("제품 리뷰", "ㅎㄱ"));
    assert!(!contains_with_choseong("Pigeon Inbox", "calendar"));
}

#[test]
fn match_score_prefers_prefix_over_substring_and_choseong() {
    let prefix = match_score("Inbox", "inb").expect("prefix match");
    let substr = match_score("My Inbox", "inb").expect("substring match");
    assert!(prefix > substr);

    let choseong = match_score("제품 리뷰", "ㅈㅍ").expect("choseong match");
    assert!(choseong > 0);
    assert_eq!(match_score("제품 리뷰", "zzz"), None);
}
