use pinyin::ToPinyinMulti;

/// Maximum recursion steps per `matches_pinyin` call to guarantee bounded latency.
const MAX_PINYIN_STEPS: usize = 4_096;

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
    let n_len = needle_lower.len();
    let mut failed: Vec<bool> = Vec::new();
    let mut steps = 0usize;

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

        if can_start {
            if failed.is_empty() {
                let table_size = chars.len().saturating_mul(n_len);
                if table_size <= 65_536 {
                    failed.resize(table_size, false);
                }
            }
            if match_from(&chars, start, needle_lower, 0, &mut failed, n_len, &mut steps) {
                return true;
            }
            if steps >= MAX_PINYIN_STEPS {
                return false;
            }
        }
    }

    false
}

/// Memoized recursive matcher bounded tightly by `(chars.len() * needle.len())` and `MAX_PINYIN_STEPS`.
fn match_from(
    chars: &[char],
    c_idx: usize,
    needle: &[u8],
    n_idx: usize,
    failed: &mut [bool],
    n_stride: usize,
    steps: &mut usize,
) -> bool {
    if n_idx >= needle.len() {
        return true;
    }
    if c_idx >= chars.len() || *steps >= MAX_PINYIN_STEPS {
        return false;
    }

    let memo_idx = c_idx * n_stride + n_idx;
    if memo_idx < failed.len() && failed[memo_idx] {
        return false;
    }
    *steps += 1;

    let rem_needle = &needle[n_idx..];
    let ch = chars[c_idx];
    if ch.is_ascii() {
        if (ch as u8).to_ascii_lowercase() == rem_needle[0]
            && match_from(chars, c_idx + 1, needle, n_idx + 1, failed, n_stride, steps)
        {
            return true;
        }
        if memo_idx < failed.len() {
            failed[memo_idx] = true;
        }
        return false;
    }

    let Some(multi) = ch.to_pinyin_multi() else {
        if memo_idx < failed.len() {
            failed[memo_idx] = true;
        }
        return false;
    };

    // Deduplicate identical plain syllables (heteronyms with different tones share the same `plain()`).
    let mut seen: [&[u8]; 8] = [&[]; 8];
    let mut seen_len = 0usize;
    let mut tried_initial = false;

    for p in multi {
        let py = p.plain().as_bytes();
        if py.is_empty() || py[0] != rem_needle[0] {
            continue;
        }
        if seen[..seen_len].contains(&py) {
            continue;
        }
        if seen_len < seen.len() {
            seen[seen_len] = py;
            seen_len += 1;
        }

        // Case 1: Remaining needle is a prefix of this syllable (partial typing like "zhongy" -> "重要").
        if rem_needle.len() <= py.len() && py.starts_with(rem_needle) {
            return true;
        }

        // Case 2: Consume full syllable (e.g. "zhong" for '重', or "a" for '啊').
        if rem_needle.len() > py.len()
            && rem_needle.starts_with(py)
            && match_from(
                chars,
                c_idx + 1,
                needle,
                n_idx + py.len(),
                failed,
                n_stride,
                steps,
            )
        {
            return true;
        }

        // Case 3: Consume initial letter only (e.g. "z" for '重').
        // Skip when `py.len() == 1` (already covered identically by Case 2) and try at most once per char.
        if py.len() > 1 && !tried_initial {
            tried_initial = true;
            if match_from(chars, c_idx + 1, needle, n_idx + 1, failed, n_stride, steps) {
                return true;
            }
        }
    }

    if memo_idx < failed.len() {
        failed[memo_idx] = true;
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

    #[test]
    fn test_pinyin_single_letter_syllables_no_exponential_blowup() {
        // Previously O(2^39) exponential hang on 1-letter syllables like `啊` ("a").
        let hay = "啊".repeat(40);
        let mut mismatch = vec![b'a'; 39];
        mismatch.push(b'z');
        let start = std::time::Instant::now();
        assert!(!matches_pinyin(&hay, &mismatch));
        assert!(start.elapsed().as_millis() < 200);

        let exact = vec![b'a'; 40];
        assert!(matches_pinyin(&hay, &exact));
    }
}
