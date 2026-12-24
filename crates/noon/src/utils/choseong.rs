const CHOSEONG: [char; 19] = [
    'ㄱ', 'ㄲ', 'ㄴ', 'ㄷ', 'ㄸ', 'ㄹ', 'ㅁ', 'ㅂ', 'ㅃ', 'ㅅ', 'ㅆ', 'ㅇ', 'ㅈ', 'ㅉ', 'ㅊ', 'ㅋ',
    'ㅌ', 'ㅍ', 'ㅎ',
];

pub fn initials(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        let code = ch as u32;
        if (0xAC00..=0xD7A3).contains(&code) {
            let idx = ((code - 0xAC00) / 588) as usize;
            out.push(CHOSEONG[idx]);
        } else {
            out.push(ch);
        }
    }
    out
}

fn has_choseong_jamo(text: &str) -> bool {
    text.chars().any(|ch| ('ㄱ'..='ㅎ').contains(&ch))
}

fn strip_whitespace(text: &str) -> String {
    text.chars().filter(|ch| !ch.is_whitespace()).collect()
}

pub fn contains_with_choseong(text: &str, query: &str) -> bool {
    let q = query.trim();
    if q.is_empty() {
        return true;
    }
    let t_lower = text.to_lowercase();
    let q_lower = q.to_lowercase();
    if t_lower.contains(&q_lower) {
        return true;
    }
    if has_choseong_jamo(&q_lower) {
        let bare_t = strip_whitespace(&initials(&t_lower));
        let bare_q = strip_whitespace(&initials(&q_lower));
        return bare_t.contains(&bare_q);
    }
    false
}

pub fn match_score(text: &str, query: &str) -> Option<u32> {
    let q = query.trim();
    if q.is_empty() {
        return Some(1);
    }
    let t_lower = text.to_lowercase();
    let q_lower = q.to_lowercase();
    if t_lower == q_lower {
        return Some(100);
    }
    if t_lower.starts_with(&q_lower) {
        return Some(80);
    }
    if t_lower.contains(&q_lower) {
        return Some(60);
    }
    if has_choseong_jamo(&q_lower) {
        let bare_t = strip_whitespace(&initials(&t_lower));
        let bare_q = strip_whitespace(&initials(&q_lower));
        if bare_t.starts_with(&bare_q) {
            return Some(50);
        }
        if bare_t.contains(&bare_q) {
            return Some(35);
        }
    }
    None
}
