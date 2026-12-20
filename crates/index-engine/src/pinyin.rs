use pinyin::ToPinyinMulti;

/// Maximum recursion steps per `matches_pinyin` call to guarantee bounded latency.
const MAX_PINYIN_STEPS: usize = 4_096;
/// Stack buffer capacity for UTF-8 character decoding in `matches_pinyin`.
const STACK_CHAR_CAP: usize = 256;
/// Stack bitset words (`64 * 64 = 4096` memoization entries) before falling back to heap.
const STACK_MEMO_WORDS: usize = 64;

#[inline]
fn ascii_mask_bit(b: u8) -> u32 {
    if b.is_ascii_lowercase() {
        1u32 << (b - b'a')
    } else if b.is_ascii_uppercase() {
        1u32 << (b - b'A')
    } else if b.is_ascii_digit() {
        // Fold digits 0..=9 into bits 26..=31 (6 buckets) so all letters stay exact.
        1u32 << (26 + ((b - b'0') % 6))
    } else {
        0
    }
}

/// Computes a compact 64-bit Pinyin bloom mask for a filename:
/// - Upper 32 bits: start characters (ASCII letters/digits and all heteronym Pinyin initials).
/// - Lower 32 bits: all characters (ASCII letters/digits and every letter appearing in any Pinyin syllable).
///
/// Pure ASCII filenames return `0` since they never enter Pinyin matching.
pub fn compute_pinyin_mask(name: &str) -> u64 {
    if name.is_ascii() {
        return 0;
    }
    let mut start_bits: u32 = 0;
    let mut all_bits: u32 = 0;
    for ch in name.chars() {
        if ch.is_ascii() {
            let bit = ascii_mask_bit(ch as u8);
            start_bits |= bit;
            all_bits |= bit;
        } else if let Some(multi) = ch.to_pinyin_multi() {
            for p in multi {
                let bytes = p.plain().as_bytes();
                if let Some(&first) = bytes.first() {
                    start_bits |= ascii_mask_bit(first);
                }
                for &b in bytes {
                    all_bits |= ascii_mask_bit(b);
                }
            }
        }
    }
    ((start_bits as u64) << 32) | (all_bits as u64)
}

/// Computes `(first_bit, all_bits)` masks for an ASCII lowercase Pinyin query needle.
#[inline]
pub fn compute_needle_masks(needle_lower: &[u8]) -> (u32, u32) {
    let first_bit = needle_lower
        .first()
        .map(|&b| ascii_mask_bit(b))
        .unwrap_or(0);
    let mut all_bits = 0u32;
    for &b in needle_lower {
        all_bits |= ascii_mask_bit(b);
    }
    (first_bit, all_bits)
}

/// Returns `true` if `entry_mask` may match a needle with `(first_bit, all_bits)`.
/// False negatives are impossible.
#[inline]
pub fn pinyin_mask_may_match(entry_mask: u64, first_bit: u32, all_bits: u32) -> bool {
    let start_mask = (entry_mask >> 32) as u32;
    let all_mask = entry_mask as u32;
    (first_bit == 0 || (start_mask & first_bit) != 0) && (all_mask & all_bits) == all_bits
}

enum MemoBits<'a> {
    Stack(&'a mut [u64; STACK_MEMO_WORDS]),
    Heap(Vec<u64>),
    Disabled,
}

impl<'a> MemoBits<'a> {
    #[inline]
    fn get(&self, idx: usize) -> bool {
        let word = idx >> 6;
        let bit = 1u64 << (idx & 63);
        match self {
            Self::Stack(arr) => (arr[word] & bit) != 0,
            Self::Heap(vec) => vec.get(word).is_some_and(|w| (w & bit) != 0),
            Self::Disabled => false,
        }
    }

    #[inline]
    fn set(&mut self, idx: usize) {
        let word = idx >> 6;
        let bit = 1u64 << (idx & 63);
        match self {
            Self::Stack(arr) => arr[word] |= bit,
            Self::Heap(vec) => {
                if let Some(w) = vec.get_mut(word) {
                    *w |= bit;
                }
            }
            Self::Disabled => {}
        }
    }

    #[inline]
    fn is_enabled(&self) -> bool {
        !matches!(self, Self::Disabled)
    }
}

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

    let mut stack_chars = ['\0'; STACK_CHAR_CAP];
    let mut heap_chars = Vec::new();
    let chars: &[char] = {
        let mut count = 0usize;
        let mut overflow = false;
        for ch in haystack.chars() {
            if count < STACK_CHAR_CAP {
                stack_chars[count] = ch;
                count += 1;
            } else {
                overflow = true;
                break;
            }
        }
        if overflow {
            heap_chars.reserve(count + 32);
            heap_chars.extend_from_slice(&stack_chars[..count]);
            for ch in haystack.chars().skip(count) {
                heap_chars.push(ch);
            }
            &heap_chars
        } else {
            &stack_chars[..count]
        }
    };

    let first = needle_lower[0];
    let n_len = needle_lower.len();
    let mut memo_stack = [0u64; STACK_MEMO_WORDS];
    let mut failed: MemoBits<'_> = MemoBits::Disabled;
    let mut steps = 0usize;
    let table_size = chars.len().saturating_mul(n_len);

    // Fast pre-scan: try starting a match only at positions whose ASCII byte or any Pinyin initial equals `first`.
    for (start, &ch) in chars.iter().enumerate() {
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
            if !failed.is_enabled() && table_size > 0 && table_size <= 65_536 {
                let words = table_size.div_ceil(64);
                failed = if words <= STACK_MEMO_WORDS {
                    MemoBits::Stack(&mut memo_stack)
                } else {
                    MemoBits::Heap(vec![0u64; words])
                };
            }
            if match_from(
                chars,
                start,
                needle_lower,
                0,
                &mut failed,
                table_size,
                n_len,
                &mut steps,
            ) {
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
#[allow(clippy::too_many_arguments)]
fn match_from(
    chars: &[char],
    c_idx: usize,
    needle: &[u8],
    n_idx: usize,
    failed: &mut MemoBits<'_>,
    table_size: usize,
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
    let use_memo = failed.is_enabled() && memo_idx < table_size;
    if use_memo && failed.get(memo_idx) {
        return false;
    }
    *steps += 1;

    let rem_needle = &needle[n_idx..];
    let ch = chars[c_idx];
    if ch.is_ascii() {
        if (ch as u8).to_ascii_lowercase() == rem_needle[0]
            && match_from(
                chars,
                c_idx + 1,
                needle,
                n_idx + 1,
                failed,
                table_size,
                n_stride,
                steps,
            )
        {
            return true;
        }
        if use_memo {
            failed.set(memo_idx);
        }
        return false;
    }

    let Some(multi) = ch.to_pinyin_multi() else {
        if use_memo {
            failed.set(memo_idx);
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
                table_size,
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
            if match_from(
                chars,
                c_idx + 1,
                needle,
                n_idx + 1,
                failed,
                table_size,
                n_stride,
                steps,
            ) {
                return true;
            }
        }
    }

    if use_memo {
        failed.set(memo_idx);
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

        let mask = compute_pinyin_mask("重要文档_2026.docx");
        let (f_hit, a_hit) = compute_needle_masks(b"zywd");
        assert!(pinyin_mask_may_match(mask, f_hit, a_hit));
        let (f_full, a_full) = compute_needle_masks(b"zhongyaowendang");
        assert!(pinyin_mask_may_match(mask, f_full, a_full));
        let (f_miss, a_miss) = compute_needle_masks(b"qzx");
        assert!(!pinyin_mask_may_match(mask, f_miss, a_miss));
        assert_eq!(compute_pinyin_mask("plain_ascii.txt"), 0);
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
