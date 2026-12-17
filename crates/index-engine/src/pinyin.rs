use pinyin::ToPinyinMulti;

/// Matches an ASCII lowercase query `needle_lower` against a UTF-8 filename `haystack`
/// using Chinese Pinyin initials, full Pinyin syllables, heteronyms, and mixed ASCII/CJK text.
///
/// Examples:
/// - `matches_pinyin("重要文档_2026.docx", b"zywd")` -> `true` (initials)
/// - `matches_pinyin("重要文档_2026.docx", b"zhongyaowendang")` -> `true` (full pinyin)
/// - `matches_pinyin("重要文档_2026.docx", b"zywendang")` -> `true` (mixed initial + full)
/// - `matches_pinyin("重复文件.txt", b"cfwj")` -> `true` (heteronym `重` = `chong`)
/// - `matches_pinyin("项目_Report.rs", b"xm_rep")` -> `true` (mixed CJK + ASCII)
pub fn matches_pinyin(haystack: &str, needle_lower: &[u8]) -> bool {
    if needle_lower.is_empty() {
        return true;
    }
    // Pinyin matching is only meaningful for ASCII alphanumeric/symbol queries against non-ASCII text.
    if !needle_lower.is_ascii() || haystack.is_ascii() {
        return false;
    }

    let chars: Vec<char> = haystack.chars().collect();
    let first = needle_lower[0];

    // Fast pre-scan: try starting a match only at positions whose ASCII byte or any Pinyin initial equals `first`.
    for start in 0..chars.len() {
        let ch = chars[start];
        let can_start = if ch.is_ascii() {
            (ch as u8).to_ascii_lowercase() == first
        } else if let Some(multi) = ch.to_pinyin_multi() {
            multi
                .into_iter()
                .any(|p| p.plain().as_bytes().first() == Some(&first))
        } else {
            false
        };

        if can_start && match_from(&chars[start..], needle_lower, 0) {
            return true;
        }
    }

    false
}

/// Recursive matcher bounded tightly by `needle.len()` (at most a few dozen bytes).
fn match_from(chars: &[char], needle: &[u8], depth: usize) -> bool {
    if needle.is_empty() {
        return true;
    }
    if chars.is_empty() || depth > 64 {
        return false;
    }

    let ch = chars[0];
    if ch.is_ascii() {
        if (ch as u8).to_ascii_lowercase() == needle[0] {
            return match_from(&chars[1..], &needle[1..], depth + 1);
        }
        return false;
    }

    let Some(multi) = ch.to_pinyin_multi() else {
        return false;
    };

    for p in multi {
        let py = p.plain().as_bytes();
        if py.is_empty() || py[0] != needle[0] {
            continue;
        }

        // Case 1: Remaining needle is a prefix of this syllable (partial typing like "zhongy" -> "重要").
        if needle.len() <= py.len() && py.starts_with(needle) {
            return true;
        }

        // Case 2: Consume full syllable (e.g. "zhong" for '重').
        if needle.len() > py.len()
            && needle.starts_with(py)
            && match_from(&chars[1..], &needle[py.len()..], depth + 1)
        {
            return true;
        }

        // Case 3: Consume initial letter only (e.g. "z" for '重').
        if match_from(&chars[1..], &needle[1..], depth + 1) {
            return true;
        }
    }

    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_pinyin_initials_full_mixed_and_heteronyms() {
        assert!(matches_pinyin("重要文档_2026.docx", b"zywd"));
        assert!(matches_pinyin("重要文档_2026.docx", b"zhongyaowendang"));
        assert!(matches_pinyin("重要文档_2026.docx", b"zywendang"));
        assert!(matches_pinyin("重要文档_2026.docx", b"wd_2026"));
        assert!(matches_pinyin("重要文档_2026.docx", b"zhongy"));
        assert!(matches_pinyin("重复文件.txt", b"cfwj"));
        assert!(matches_pinyin("项目规划_Report.rs", b"xmgh_rep"));
        assert!(!matches_pinyin("重要文档_2026.docx", b"xyz"));
        assert!(!matches_pinyin("plain_ascii.txt", b"plain"));
    }
}
