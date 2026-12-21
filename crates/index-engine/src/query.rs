use crate::pinyin::{compute_needle_masks, matches_pinyin, pinyin_mask_may_match};
use crate::store::{ExclusionBitmap, NO_PARENT, VolumeIndex, cmp_name_ci, has_cased_unicode};
use crate::time_util::{
    SECS_PER_DAY, civil_from_days, days_from_civil, filetime_to_unix_secs, local_utc_offset_secs,
    now_filetime, parse_date_ymd_with_offset, unix_secs_to_filetime,
};
use memchr::{memchr2, memmem};
use ntfs_core::{
    FILE_ATTR_ARCHIVE, FILE_ATTR_DIRECTORY, FILE_ATTR_HIDDEN, FILE_ATTR_READONLY,
    FILE_ATTR_REPARSE_POINT, FILE_ATTR_SYSTEM,
};
use rayon::prelude::*;
use regex::RegexBuilder;
use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::Read;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

const PARALLEL_CHUNK_LEN: usize = 32_768;
const PARALLEL_THRESHOLD: usize = 65_536;
const CANCEL_CHECK_STRIDE: usize = 4_096;
/// Max file size scanned by `content:` to keep searches snappy and safe (32 MiB).
const MAX_CONTENT_SCAN_BYTES: u64 = 32 * 1024 * 1024;
/// Streaming chunk size for `content:` scans (64 KiB per worker).
const CONTENT_SCAN_CHUNK_BYTES: usize = 64 * 1024;
/// Maximum query AST nesting depth (guards against stack overflow on crafted `(((` queries).
const MAX_AST_DEPTH: usize = 64;

/// Built-in Voidtools Everything search filters (accessible via GUI pill bar, IPC, HTTP, CLI).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum BuiltInFilter {
    #[default]
    All = 0,
    Audio = 1,
    Compressed = 2,
    Document = 3,
    Executable = 4,
    Folder = 5,
    Picture = 6,
    Video = 7,
}

impl BuiltInFilter {
    pub const ALL: [Self; 8] = [
        Self::All,
        Self::Audio,
        Self::Compressed,
        Self::Document,
        Self::Executable,
        Self::Folder,
        Self::Picture,
        Self::Video,
    ];

    pub fn from_u8(v: u8) -> Self {
        match v {
            1 => Self::Audio,
            2 => Self::Compressed,
            3 => Self::Document,
            4 => Self::Executable,
            5 => Self::Folder,
            6 => Self::Picture,
            7 => Self::Video,
            _ => Self::All,
        }
    }

    pub fn from_key(s: &str) -> Option<Self> {
        match s.to_ascii_lowercase().as_str() {
            "all" | "everything" | "" => Some(Self::All),
            "audio" | "music" => Some(Self::Audio),
            "zip" | "compressed" | "archive" => Some(Self::Compressed),
            "doc" | "document" | "docs" => Some(Self::Document),
            "exe" | "executable" | "app" => Some(Self::Executable),
            "folder" | "dir" | "folders" => Some(Self::Folder),
            "pic" | "picture" | "image" | "img" => Some(Self::Picture),
            "video" | "movie" => Some(Self::Video),
            _ => None,
        }
    }

    pub fn label_zh(self) -> &'static str {
        match self {
            Self::All => "全部",
            Self::Audio => "音频",
            Self::Compressed => "压缩包",
            Self::Document => "文档",
            Self::Executable => "程序",
            Self::Folder => "文件夹",
            Self::Picture => "图片",
            Self::Video => "视频",
        }
    }

    pub fn query_prefix(self) -> &'static str {
        match self {
            Self::All => "",
            Self::Audio => {
                "ext:aac;ac3;aif;aifc;aiff;au;cda;dts;fla;flac;m4a;mid;midi;mka;mp2;mp3;ogg;opus;wav;wma"
            }
            Self::Compressed => "ext:7z;ace;arj;bz2;cab;gz;gzip;jar;rar;tar;tgz;xz;z;zip;zst",
            Self::Document => {
                "ext:c;chm;cpp;csv;doc;docm;docx;dot;dotx;h;hpp;htm;html;ini;java;js;json;md;odt;pdf;ppt;pptx;py;rs;rtf;toml;ts;txt;xls;xlsx;xml;yaml;yml"
            }
            Self::Executable => "ext:bat;cmd;com;exe;msi;msp;ps1;scr",
            Self::Folder => "folder:",
            Self::Picture => "ext:avif;bmp;gif;heic;ico;jpe;jpeg;jpg;png;psd;svg;tga;tif;tiff;webp",
            Self::Video => {
                "ext:asf;avi;flv;m2ts;m4v;mkv;mov;mp4;mpeg;mpg;mts;ogv;rm;rmvb;ts;vob;webm;wmv"
            }
        }
    }
}

/// Sortable columns matching Voidtools Everything.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SortColumn {
    #[default]
    Name = 0,
    Path = 1,
    Size = 2,
    DateModified = 3,
    DateCreated = 4,
    Extension = 5,
    Attributes = 6,
}

impl SortColumn {
    pub fn from_u8(v: u8) -> Self {
        match v {
            1 => Self::Path,
            2 => Self::Size,
            3 => Self::DateModified,
            4 => Self::DateCreated,
            5 => Self::Extension,
            6 => Self::Attributes,
            _ => Self::Name,
        }
    }

    pub fn parse_str(s: &str) -> Option<Self> {
        match s.to_ascii_lowercase().as_str() {
            "name" | "n" => Some(Self::Name),
            "path" | "p" => Some(Self::Path),
            "size" | "s" => Some(Self::Size),
            "dm" | "date" | "mtime" | "modified" => Some(Self::DateModified),
            "dc" | "created" | "ctime" => Some(Self::DateCreated),
            "ext" | "extension" => Some(Self::Extension),
            "attr" | "attrib" | "attributes" => Some(Self::Attributes),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SortOrder {
    #[default]
    Asc = 0,
    Desc = 1,
}

/// Default matching flags supplied alongside a structured [`QuerySpec`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct MatchFlags {
    pub case_sensitive: bool,
    pub whole_word: bool,
    pub match_path: bool,
    pub is_regex: bool,
}

/// Structured query descriptor replacing ad-hoc prefix string concatenation across IPC/HTTP/ETP/GUI/CLI.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct QuerySpec {
    pub text: String,
    pub filter: BuiltInFilter,
    pub dupe_mode: DupeMode,
    pub flags: MatchFlags,
}

impl QuerySpec {
    pub fn from_raw(raw: &str) -> Self {
        Self {
            text: raw.to_string(),
            filter: BuiltInFilter::All,
            dupe_mode: DupeMode::None,
            flags: MatchFlags::default(),
        }
    }
}

/// Controls whether and how `content:` predicates may perform disk I/O on Rayon worker threads.
///
/// The guard returned by `WithThreadGuard` is intentionally `!Send` so OS thread impersonation
/// (`ImpersonateLoggedOnUser` / `RevertToSelf`) always drops on the exact same OS thread that entered it.
#[derive(Clone, Default)]
pub enum ContentIoPolicy {
    #[default]
    AllowDirect,
    Deny,
    WithThreadGuard(Arc<dyn Fn() -> std::io::Result<Box<dyn std::any::Any>> + Send + Sync>),
}

impl std::fmt::Debug for ContentIoPolicy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::AllowDirect => f.write_str("AllowDirect"),
            Self::Deny => f.write_str("Deny"),
            Self::WithThreadGuard(_) => f.write_str("WithThreadGuard(...)"),
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct SearchOptions {
    pub offset: usize,
    pub limit: Option<usize>,
    pub sort_col: SortColumn,
    pub sort_order: SortOrder,
    pub pinyin_enabled: bool,
    pub content_io: ContentIoPolicy,
}

#[derive(Debug, Clone, Default)]
pub struct QueryCoordinator {
    generation: Arc<AtomicU64>,
}

impl QueryCoordinator {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn next_token(&self) -> QueryCancelToken {
        let gen_id = self.generation.fetch_add(1, Ordering::SeqCst) + 1;
        QueryCancelToken {
            generation: Arc::clone(&self.generation),
            expected: gen_id,
        }
    }

    pub fn cancel_all(&self) {
        self.generation.fetch_add(1, Ordering::SeqCst);
    }
}

#[derive(Debug, Clone)]
pub struct QueryCancelToken {
    generation: Arc<AtomicU64>,
    expected: u64,
}

impl QueryCancelToken {
    pub fn never() -> Self {
        Self {
            generation: Arc::new(AtomicU64::new(0)),
            expected: 0,
        }
    }

    #[inline]
    pub fn is_cancelled(&self) -> bool {
        self.generation.load(Ordering::Relaxed) != self.expected
    }
}

#[derive(Debug, Clone)]
pub struct SearchResult {
    pub hits: Vec<u32>,
    pub total_matches: usize,
    pub cancelled: bool,
    pub elapsed_us: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DupeMode {
    #[default]
    None,
    Name,
    Size,
    DateModified,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum KindFilter {
    FilesOnly,
    FoldersOnly,
}

#[derive(Debug, Clone, Copy)]
struct U64Range {
    min: Option<u64>,
    max: Option<u64>,
}

impl U64Range {
    /// Unsatisfiable range matching no `u64` value (used for `<0` and `>u64::MAX`).
    const EMPTY: Self = Self {
        min: Some(1),
        max: Some(0),
    };

    #[inline]
    fn contains(&self, val: u64) -> bool {
        if let Some(lo) = self.min
            && val < lo
        {
            return false;
        }
        if let Some(hi) = self.max
            && val > hi
        {
            return false;
        }
        true
    }
}

#[derive(Debug, Clone, Copy)]
struct TimeRange {
    min_ft: Option<i64>,
    max_ft: Option<i64>,
}

impl TimeRange {
    #[inline]
    fn contains(&self, ft: i64) -> bool {
        if ft <= 0 {
            return false;
        }
        if let Some(lo) = self.min_ft
            && ft < lo
        {
            return false;
        }
        if let Some(hi) = self.max_ft
            && ft > hi
        {
            return false;
        }
        true
    }
}

pub(crate) enum MatcherCore {
    Exact(Box<memmem::Finder<'static>>),
    AsciiCi {
        needle_lower: Vec<u8>,
        first_lo: u8,
        first_hi: u8,
        unicode_lower: String,
    },
    UnicodeCi {
        unicode_lower: String,
    },
}

/// Returns true when a case-insensitive query term contains any non-ASCII character that
/// participates in Unicode case folding (uppercase, lowercase, or titlecase — e.g. `ü`, `Ü`, `ῌ`).
#[inline]
fn term_has_casefold_unicode(s: &str) -> bool {
    s.chars().any(|c| {
        !c.is_ascii()
            && (c.to_lowercase().ne(std::iter::once(c)) || c.to_uppercase().ne(std::iter::once(c)))
    })
}

impl MatcherCore {
    fn new(term: &str, case_sensitive: bool) -> Self {
        if case_sensitive {
            return Self::Exact(Box::new(memmem::Finder::new(term.as_bytes()).into_owned()));
        }
        if term_has_casefold_unicode(term) {
            return Self::UnicodeCi {
                unicode_lower: term.to_lowercase(),
            };
        }
        if !term.bytes().any(|b| b.is_ascii_alphabetic()) {
            return Self::Exact(Box::new(memmem::Finder::new(term.as_bytes()).into_owned()));
        }
        let needle_lower: Vec<u8> = term.bytes().map(|b| b.to_ascii_lowercase()).collect();
        let first_lo = needle_lower[0];
        let first_hi = first_lo.to_ascii_uppercase();
        Self::AsciiCi {
            needle_lower,
            first_lo,
            first_hi,
            unicode_lower: term.to_lowercase(),
        }
    }

    #[inline]
    fn matches(&self, haystack_bytes: &[u8], haystack_has_cased_unicode: bool) -> bool {
        match self {
            Self::Exact(finder) => finder.find(haystack_bytes).is_some(),
            Self::AsciiCi {
                needle_lower,
                first_lo,
                first_hi,
                unicode_lower,
            } => {
                if !haystack_has_cased_unicode {
                    contains_ascii_ci_simd(haystack_bytes, needle_lower, *first_lo, *first_hi)
                } else {
                    let s = std::str::from_utf8(haystack_bytes).unwrap_or("");
                    s.to_lowercase().contains(unicode_lower.as_str())
                }
            }
            Self::UnicodeCi { unicode_lower } => {
                let s = std::str::from_utf8(haystack_bytes).unwrap_or("");
                s.to_lowercase().contains(unicode_lower.as_str())
            }
        }
    }

    #[inline]
    fn matches_whole_word(&self, haystack_bytes: &[u8], haystack_has_cased_unicode: bool) -> bool {
        let (needle, case_sensitive) = match self {
            Self::Exact(f) => (f.needle(), true),
            Self::AsciiCi { needle_lower, .. } if !haystack_has_cased_unicode => {
                (needle_lower.as_slice(), false)
            }
            Self::AsciiCi { unicode_lower, .. } | Self::UnicodeCi { unicode_lower } => {
                let lower = std::str::from_utf8(haystack_bytes)
                    .unwrap_or("")
                    .to_lowercase();
                return find_whole_word_bytes(lower.as_bytes(), unicode_lower.as_bytes(), true);
            }
        };
        find_whole_word_bytes(haystack_bytes, needle, case_sensitive)
    }

    #[inline]
    fn matches_lossy(&self, bytes: &[u8]) -> bool {
        match self {
            Self::Exact(finder) => finder.find(bytes).is_some(),
            Self::AsciiCi {
                needle_lower,
                first_lo,
                first_hi,
                ..
            } => contains_ascii_ci_simd(bytes, needle_lower, *first_lo, *first_hi),
            Self::UnicodeCi { unicode_lower } => {
                let text = String::from_utf8_lossy(bytes);
                text.to_lowercase().contains(unicode_lower.as_str())
            }
        }
    }

    #[inline]
    fn overlap_bytes(&self) -> usize {
        match self {
            Self::Exact(finder) => finder.needle().len().saturating_sub(1).min(4096),
            Self::AsciiCi { needle_lower, .. } => needle_lower.len().saturating_sub(1).min(4096),
            Self::UnicodeCi { unicode_lower } => unicode_lower
                .len()
                .saturating_mul(2)
                .saturating_add(4)
                .min(4096),
        }
    }
}

fn find_whole_word_bytes(haystack: &[u8], needle: &[u8], case_sensitive: bool) -> bool {
    if needle.is_empty() || needle.len() > haystack.len() {
        return false;
    }
    let last = haystack.len() - needle.len();
    for i in 0..=last {
        let eq = if case_sensitive {
            &haystack[i..i + needle.len()] == needle
        } else {
            haystack[i..i + needle.len()].eq_ignore_ascii_case(needle)
        };
        if eq {
            let left_ok = i == 0 || !is_word_byte(haystack[i - 1]);
            let right_ok =
                i + needle.len() == haystack.len() || !is_word_byte(haystack[i + needle.len()]);
            if left_ok && right_ok {
                return true;
            }
        }
    }
    false
}

#[inline]
fn is_word_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

#[inline]
fn contains_ascii_ci_simd(
    haystack: &[u8],
    needle_lower: &[u8],
    first_lo: u8,
    first_hi: u8,
) -> bool {
    let nlen = needle_lower.len();
    if nlen == 0 {
        return true;
    }
    if nlen > haystack.len() {
        return false;
    }
    if nlen == 1 {
        return memchr2(first_lo, first_hi, haystack).is_some();
    }

    let tail = &needle_lower[1..];
    let last_start = haystack.len() - nlen;
    let mut pos = 0usize;
    while pos <= last_start {
        let Some(rel) = memchr2(first_lo, first_hi, &haystack[pos..=last_start]) else {
            return false;
        };
        let idx = pos + rel;
        if haystack[idx + 1..idx + nlen].eq_ignore_ascii_case(tail) {
            return true;
        }
        pos = idx + 1;
    }
    false
}

fn wildcard_match_bytes_ascii(text: &[u8], pat: &[u8], case_sensitive: bool) -> bool {
    let (mut ti, mut pi) = (0usize, 0usize);
    let mut star_pi: Option<usize> = None;
    let mut star_ti = 0usize;

    while ti < text.len() {
        if pi < pat.len() && pat[pi] == b'*' {
            star_pi = Some(pi);
            pi += 1;
            star_ti = ti;
        } else if pi < pat.len()
            && (pat[pi] == b'?'
                || if case_sensitive {
                    text[ti] == pat[pi]
                } else {
                    text[ti].eq_ignore_ascii_case(&pat[pi])
                })
        {
            ti += 1;
            pi += 1;
        } else if let Some(sp) = star_pi {
            pi = sp + 1;
            star_ti += 1;
            ti = star_ti;
        } else {
            return false;
        }
    }
    while pi < pat.len() && pat[pi] == b'*' {
        pi += 1;
    }
    pi == pat.len()
}

fn wildcard_match_chars(text: &[char], pat: &[char]) -> bool {
    let (mut ti, mut pi) = (0usize, 0usize);
    let mut star_pi: Option<usize> = None;
    let mut star_ti = 0usize;

    while ti < text.len() {
        if pi < pat.len() && pat[pi] == '*' {
            star_pi = Some(pi);
            pi += 1;
            star_ti = ti;
        } else if pi < pat.len() && (pat[pi] == '?' || text[ti] == pat[pi]) {
            ti += 1;
            pi += 1;
        } else if let Some(sp) = star_pi {
            pi = sp + 1;
            star_ti += 1;
            ti = star_ti;
        } else {
            return false;
        }
    }
    while pi < pat.len() && pat[pi] == '*' {
        pi += 1;
    }
    pi == pat.len()
}

fn wildcard_match_str(
    text: &str,
    pat_chars: &[char],
    pat_ascii: Option<&[u8]>,
    case_sensitive: bool,
) -> bool {
    if let Some(pat_b) = pat_ascii
        && text.is_ascii()
    {
        return wildcard_match_bytes_ascii(text.as_bytes(), pat_b, case_sensitive);
    }
    let text_chars: Vec<char> = if case_sensitive {
        text.chars().collect()
    } else {
        text.chars().flat_map(|c| c.to_lowercase()).collect()
    };
    wildcard_match_chars(&text_chars, pat_chars)
}

enum LeafPred {
    MatchAll,
    MatchNone,
    Kind(KindFilter),
    Ext(Vec<Vec<u8>>),
    Size(U64Range),
    DateModified(TimeRange),
    DateCreated(TimeRange),
    Attributes(u32),
    NameLen(U64Range),
    Depth(U64Range),
    ChildCount(U64Range),
    EmptyDir,
    RootOnly,
    StartsWith {
        /// Pre-lowercased when `!case_sensitive`.
        prefix: String,
        case_sensitive: bool,
        is_ascii: bool,
    },
    EndsWith {
        /// Pre-lowercased when `!case_sensitive`.
        suffix: String,
        case_sensitive: bool,
        is_ascii: bool,
    },
    ChildMatch {
        /// Index into precomputed `child_parent_sets` for the volume.
        slot: usize,
    },
    Parent {
        /// Index into precomputed `parent_sets` for the volume.
        slot: usize,
    },
    ExactName {
        target: String,
        case_sensitive: bool,
        has_cased_unicode: bool,
    },
    Name {
        matcher: MatcherCore,
        whole_word: bool,
        force_pinyin: bool,
        allow_auto_pinyin: bool,
        pinyin_needle: Option<Vec<u8>>,
        pinyin_first_bit: u32,
        pinyin_all_bits: u32,
    },
    FullPath {
        matcher: MatcherCore,
        whole_word: bool,
    },
    Wildcard {
        /// Pre-lowercased when `!case_sensitive`.
        pattern_chars: Vec<char>,
        pattern_ascii: Option<Vec<u8>>,
        case_sensitive: bool,
        match_path: bool,
    },
    Regex {
        regex: Box<regex::Regex>,
        match_path: bool,
    },
    Content {
        matcher: MatcherCore,
    },
    /// Scoped per-volume duplicate predicate emitted inside `!` or `|` so global `dupe_mode` is never hijacked.
    Dupe(DupeMode),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TriState {
    True,
    False,
    Unknown,
}

impl From<bool> for TriState {
    #[inline]
    fn from(v: bool) -> Self {
        if v { Self::True } else { Self::False }
    }
}

enum Expr {
    And(Vec<Expr>),
    Or(Vec<Expr>),
    Not(Box<Expr>),
    Leaf(LeafPred),
}

#[derive(Default)]
struct ParentEntrySet {
    dir_ids: HashSet<u32>,
    match_root_no_parent: bool,
    match_orphan: bool,
}

impl ParentEntrySet {
    #[inline]
    fn matches(&self, index: &VolumeIndex, entry_id: u32) -> bool {
        let p = index.parent_of(entry_id);
        if p == NO_PARENT {
            if entry_id == index.root_entry_id() {
                self.match_root_no_parent
            } else {
                self.match_orphan
            }
        } else {
            self.dir_ids.contains(&p)
        }
    }
}

impl Expr {
    #[inline]
    #[allow(clippy::too_many_arguments)]
    fn eval(
        &self,
        index: &VolumeIndex,
        entry_id: u32,
        pinyin_enabled: bool,
        child_sets: &[HashSet<u32>],
        parent_sets: &[ParentEntrySet],
        dupe_sets: &ScopedDupeSets,
        path_scratch: &mut String,
        path_ready: &mut bool,
    ) -> bool {
        match self {
            Self::And(children) => children.iter().all(|c| {
                c.eval(
                    index,
                    entry_id,
                    pinyin_enabled,
                    child_sets,
                    parent_sets,
                    dupe_sets,
                    path_scratch,
                    path_ready,
                )
            }),
            Self::Or(children) => children.iter().any(|c| {
                c.eval(
                    index,
                    entry_id,
                    pinyin_enabled,
                    child_sets,
                    parent_sets,
                    dupe_sets,
                    path_scratch,
                    path_ready,
                )
            }),
            Self::Not(inner) => !inner.eval(
                index,
                entry_id,
                pinyin_enabled,
                child_sets,
                parent_sets,
                dupe_sets,
                path_scratch,
                path_ready,
            ),
            Self::Leaf(pred) => eval_leaf(
                pred,
                index,
                entry_id,
                pinyin_enabled,
                child_sets,
                parent_sets,
                dupe_sets,
                path_scratch,
                path_ready,
            ),
        }
    }

    /// Evaluates metadata/name predicates without performing disk I/O for `content:` leaves.
    /// Returns `TriState::Unknown` only when disk content scanning is required to decide the entry.
    #[allow(clippy::too_many_arguments)]
    fn eval_no_io(
        &self,
        index: &VolumeIndex,
        entry_id: u32,
        pinyin_enabled: bool,
        child_sets: &[HashSet<u32>],
        parent_sets: &[ParentEntrySet],
        dupe_sets: &ScopedDupeSets,
        path_scratch: &mut String,
        path_ready: &mut bool,
    ) -> TriState {
        match self {
            Self::And(children) => {
                let mut saw_unknown = false;
                for c in children {
                    match c.eval_no_io(
                        index,
                        entry_id,
                        pinyin_enabled,
                        child_sets,
                        parent_sets,
                        dupe_sets,
                        path_scratch,
                        path_ready,
                    ) {
                        TriState::False => return TriState::False,
                        TriState::Unknown => saw_unknown = true,
                        TriState::True => {}
                    }
                }
                if saw_unknown {
                    TriState::Unknown
                } else {
                    TriState::True
                }
            }
            Self::Or(children) => {
                let mut saw_unknown = false;
                for c in children {
                    match c.eval_no_io(
                        index,
                        entry_id,
                        pinyin_enabled,
                        child_sets,
                        parent_sets,
                        dupe_sets,
                        path_scratch,
                        path_ready,
                    ) {
                        TriState::True => return TriState::True,
                        TriState::Unknown => saw_unknown = true,
                        TriState::False => {}
                    }
                }
                if saw_unknown {
                    TriState::Unknown
                } else {
                    TriState::False
                }
            }
            Self::Not(inner) => match inner.eval_no_io(
                index,
                entry_id,
                pinyin_enabled,
                child_sets,
                parent_sets,
                dupe_sets,
                path_scratch,
                path_ready,
            ) {
                TriState::True => TriState::False,
                TriState::False => TriState::True,
                TriState::Unknown => TriState::Unknown,
            },
            Self::Leaf(LeafPred::Content { .. }) => {
                if index.hot_entry(entry_id).is_dir() {
                    TriState::False
                } else {
                    TriState::Unknown
                }
            }
            Self::Leaf(pred) => TriState::from(eval_leaf(
                pred,
                index,
                entry_id,
                pinyin_enabled,
                child_sets,
                parent_sets,
                dupe_sets,
                path_scratch,
                path_ready,
            )),
        }
    }

    /// Full AST evaluation including streaming `content:` file reads.
    #[allow(clippy::too_many_arguments)]
    fn eval_with_io(
        &self,
        index: &VolumeIndex,
        entry_id: u32,
        pinyin_enabled: bool,
        child_sets: &[HashSet<u32>],
        parent_sets: &[ParentEntrySet],
        dupe_sets: &ScopedDupeSets,
        path_scratch: &mut String,
        path_ready: &mut bool,
        cancel: &QueryCancelToken,
    ) -> bool {
        match self {
            Self::And(children) => children.iter().all(|c| {
                !cancel.is_cancelled()
                    && c.eval_with_io(
                        index,
                        entry_id,
                        pinyin_enabled,
                        child_sets,
                        parent_sets,
                        dupe_sets,
                        path_scratch,
                        path_ready,
                        cancel,
                    )
            }),
            Self::Or(children) => children.iter().any(|c| {
                !cancel.is_cancelled()
                    && c.eval_with_io(
                        index,
                        entry_id,
                        pinyin_enabled,
                        child_sets,
                        parent_sets,
                        dupe_sets,
                        path_scratch,
                        path_ready,
                        cancel,
                    )
            }),
            Self::Not(inner) => {
                if cancel.is_cancelled() {
                    return false;
                }
                !inner.eval_with_io(
                    index,
                    entry_id,
                    pinyin_enabled,
                    child_sets,
                    parent_sets,
                    dupe_sets,
                    path_scratch,
                    path_ready,
                    cancel,
                )
            }
            Self::Leaf(LeafPred::Content { matcher }) => {
                if index.hot_entry(entry_id).is_dir() || cancel.is_cancelled() {
                    return false;
                }
                let path = ensure_full_path(index, entry_id, path_scratch, path_ready);
                file_matches_single_content(path, matcher, cancel)
            }
            Self::Leaf(pred) => eval_leaf(
                pred,
                index,
                entry_id,
                pinyin_enabled,
                child_sets,
                parent_sets,
                dupe_sets,
                path_scratch,
                path_ready,
            ),
        }
    }

    fn is_match_all(&self) -> bool {
        matches!(self, Self::Leaf(LeafPred::MatchAll))
    }

    fn contains_content(&self) -> bool {
        match self {
            Self::And(cs) | Self::Or(cs) => cs.iter().any(|c| c.contains_content()),
            Self::Not(inner) => inner.contains_content(),
            Self::Leaf(LeafPred::Content { .. }) => true,
            Self::Leaf(_) => false,
        }
    }

    fn collect_scoped_dupes(&self, out: &mut [bool; 3]) {
        match self {
            Self::And(cs) | Self::Or(cs) => {
                for c in cs {
                    c.collect_scoped_dupes(out);
                }
            }
            Self::Not(inner) => inner.collect_scoped_dupes(out),
            Self::Leaf(LeafPred::Dupe(DupeMode::Name)) => out[0] = true,
            Self::Leaf(LeafPred::Dupe(DupeMode::Size)) => out[1] = true,
            Self::Leaf(LeafPred::Dupe(DupeMode::DateModified)) => out[2] = true,
            Self::Leaf(_) => {}
        }
    }
}

#[inline]
fn ensure_full_path<'a>(
    index: &VolumeIndex,
    entry_id: u32,
    path_scratch: &'a mut String,
    path_ready: &mut bool,
) -> &'a str {
    if !*path_ready {
        index.write_full_path(entry_id, path_scratch);
        *path_ready = true;
    }
    path_scratch.as_str()
}

#[inline]
#[allow(clippy::too_many_arguments)]
fn eval_leaf(
    pred: &LeafPred,
    index: &VolumeIndex,
    entry_id: u32,
    pinyin_enabled: bool,
    child_sets: &[HashSet<u32>],
    parent_sets: &[ParentEntrySet],
    dupe_sets: &ScopedDupeSets,
    path_scratch: &mut String,
    path_ready: &mut bool,
) -> bool {
    let hot = index.hot_entry(entry_id);
    match pred {
        LeafPred::MatchAll => true,
        LeafPred::MatchNone => false,
        LeafPred::Kind(KindFilter::FilesOnly) => !hot.is_dir(),
        LeafPred::Kind(KindFilter::FoldersOnly) => hot.is_dir(),
        LeafPred::Ext(exts) => {
            if hot.is_dir() {
                return false;
            }
            let name = index.arena.get_bytes(hot.name_loc, hot.name_len());
            let Some(ext) = extract_ext_bytes(name) else {
                return false;
            };
            exts.iter().any(|want| ext.eq_ignore_ascii_case(want))
        }
        LeafPred::Size(range) => range.contains(index.size_of(entry_id)),
        LeafPred::DateModified(range) => range.contains(index.mtime_of(entry_id)),
        LeafPred::DateCreated(range) => range.contains(index.ctime_of(entry_id)),
        LeafPred::Attributes(mask) => (index.file_attrs_of(entry_id) & *mask) == *mask,
        LeafPred::NameLen(range) => {
            let name = index.arena.get_str(hot.name_loc, hot.name_len());
            range.contains(name.chars().count() as u64)
        }
        LeafPred::Depth(range) => range.contains(index.depth_of(entry_id) as u64),
        LeafPred::ChildCount(range) => {
            hot.is_dir() && range.contains(index.child_count_of(entry_id) as u64)
        }
        LeafPred::EmptyDir => hot.is_dir() && index.child_count_of(entry_id) == 0,
        LeafPred::RootOnly => index.depth_of(entry_id) == 1,
        LeafPred::StartsWith {
            prefix,
            case_sensitive,
            is_ascii,
        } => {
            let name = index.arena.get_str(hot.name_loc, hot.name_len());
            if *case_sensitive {
                name.starts_with(prefix.as_str())
            } else if *is_ascii && !hot.has_cased_unicode() {
                let nb = name.as_bytes();
                let pb = prefix.as_bytes();
                nb.len() >= pb.len() && nb[..pb.len()].eq_ignore_ascii_case(pb)
            } else {
                name.to_lowercase().starts_with(prefix.as_str())
            }
        }
        LeafPred::EndsWith {
            suffix,
            case_sensitive,
            is_ascii,
        } => {
            let name = index.arena.get_str(hot.name_loc, hot.name_len());
            if *case_sensitive {
                name.ends_with(suffix.as_str())
            } else if *is_ascii && !hot.has_cased_unicode() {
                let nb = name.as_bytes();
                let sb = suffix.as_bytes();
                nb.len() >= sb.len() && nb[nb.len() - sb.len()..].eq_ignore_ascii_case(sb)
            } else {
                name.to_lowercase().ends_with(suffix.as_str())
            }
        }
        LeafPred::ChildMatch { slot } => {
            hot.is_dir()
                && child_sets
                    .get(*slot)
                    .is_some_and(|set| set.contains(&entry_id))
        }
        LeafPred::Parent { slot } => parent_sets
            .get(*slot)
            .is_some_and(|set| set.matches(index, entry_id)),
        LeafPred::ExactName {
            target,
            case_sensitive,
            has_cased_unicode: target_cu,
        } => {
            let name = index.arena.get_str(hot.name_loc, hot.name_len());
            if *case_sensitive {
                name == target
            } else {
                cmp_name_ci(name, hot.has_cased_unicode(), target, *target_cu)
                    == std::cmp::Ordering::Equal
            }
        }
        LeafPred::Name {
            matcher,
            whole_word,
            force_pinyin,
            allow_auto_pinyin,
            pinyin_needle,
            pinyin_first_bit,
            pinyin_all_bits,
        } => {
            let name_bytes = index.arena.get_bytes(hot.name_loc, hot.name_len());
            if *force_pinyin {
                if hot.is_ascii() {
                    return false;
                }
                if let Some(needle) = pinyin_needle.as_deref() {
                    if !pinyin_mask_may_match(
                        index.pinyin_mask_of(entry_id),
                        *pinyin_first_bit,
                        *pinyin_all_bits,
                    ) {
                        return false;
                    }
                    let name_str = index.arena.get_str(hot.name_loc, hot.name_len());
                    return matches_pinyin(name_str, needle);
                }
                return false;
            }

            let direct = if *whole_word {
                matcher.matches_whole_word(name_bytes, hot.has_cased_unicode())
            } else {
                matcher.matches(name_bytes, hot.has_cased_unicode())
            };
            if direct {
                return true;
            }

            if (pinyin_enabled && *allow_auto_pinyin)
                && !hot.is_ascii()
                && let Some(needle) = pinyin_needle.as_deref()
            {
                if !pinyin_mask_may_match(
                    index.pinyin_mask_of(entry_id),
                    *pinyin_first_bit,
                    *pinyin_all_bits,
                ) {
                    return false;
                }
                let name_str = index.arena.get_str(hot.name_loc, hot.name_len());
                return matches_pinyin(name_str, needle);
            }
            false
        }
        LeafPred::FullPath {
            matcher,
            whole_word,
        } => {
            let full = ensure_full_path(index, entry_id, path_scratch, path_ready);
            let bytes = full.as_bytes();
            let cased_uni = !full.is_ascii() && has_cased_unicode(full);
            if *whole_word {
                matcher.matches_whole_word(bytes, cased_uni)
            } else {
                matcher.matches(bytes, cased_uni)
            }
        }
        LeafPred::Wildcard {
            pattern_chars,
            pattern_ascii,
            case_sensitive,
            match_path,
        } => {
            let text = if *match_path {
                ensure_full_path(index, entry_id, path_scratch, path_ready)
            } else {
                index.arena.get_str(hot.name_loc, hot.name_len())
            };
            wildcard_match_str(
                text,
                pattern_chars,
                pattern_ascii.as_deref(),
                *case_sensitive,
            )
        }
        LeafPred::Regex { regex, match_path } => {
            let text = if *match_path {
                ensure_full_path(index, entry_id, path_scratch, path_ready)
            } else {
                index.arena.get_str(hot.name_loc, hot.name_len())
            };
            regex.is_match(text)
        }
        LeafPred::Content { .. } => false,
        LeafPred::Dupe(mode) => dupe_sets.matches(*mode, entry_id),
    }
}

#[derive(Default)]
struct ScopedDupeSets {
    by_name: Option<HashSet<u32>>,
    by_size: Option<HashSet<u32>>,
    by_dm: Option<HashSet<u32>>,
}

impl ScopedDupeSets {
    #[inline]
    fn matches(&self, mode: DupeMode, entry_id: u32) -> bool {
        match mode {
            DupeMode::None => true,
            DupeMode::Name => self.by_name.as_ref().is_some_and(|s| s.contains(&entry_id)),
            DupeMode::Size => self.by_size.as_ref().is_some_and(|s| s.contains(&entry_id)),
            DupeMode::DateModified => self.by_dm.as_ref().is_some_and(|s| s.contains(&entry_id)),
        }
    }
}

fn compute_scoped_dupe_sets(
    index: &VolumeIndex,
    needed_modes: [bool; 3],
    cancel: &QueryCancelToken,
) -> Option<ScopedDupeSets> {
    let mut sets = ScopedDupeSets::default();
    if !needed_modes[0] && !needed_modes[1] && !needed_modes[2] {
        return Some(sets);
    }
    let n = index.len_slots();
    if needed_modes[0] {
        let mut counts: HashMap<Cow<'_, str>, u32> = HashMap::new();
        let mut stack = [0u8; 256];
        for i in 0..n {
            if (i & (CANCEL_CHECK_STRIDE - 1)) == 0 && cancel.is_cancelled() {
                return None;
            }
            let eid = i as u32;
            if index.hot_entry(eid).is_deleted() || index.is_virtual_container_root(eid) {
                continue;
            }
            let name = index.name_of(eid);
            let key = lowercase_key_cow(name, &mut stack);
            if let Some(c) = counts.get_mut(key.as_ref()) {
                *c += 1;
            } else {
                let owned: Cow<'_, str> =
                    if name.is_ascii() && !name.bytes().any(|b| b.is_ascii_uppercase()) {
                        Cow::Borrowed(name)
                    } else {
                        Cow::Owned(key.into_owned())
                    };
                counts.insert(owned, 1);
            }
        }
        let mut matched = HashSet::new();
        for i in 0..n {
            let eid = i as u32;
            if index.hot_entry(eid).is_deleted() || index.is_virtual_container_root(eid) {
                continue;
            }
            let key = lowercase_key_cow(index.name_of(eid), &mut stack);
            if counts.get(key.as_ref()).copied().unwrap_or(0) > 1 {
                matched.insert(eid);
            }
        }
        sets.by_name = Some(matched);
    }
    if needed_modes[1] {
        let mut counts: HashMap<u64, u32> = HashMap::new();
        for i in 0..n {
            if (i & (CANCEL_CHECK_STRIDE - 1)) == 0 && cancel.is_cancelled() {
                return None;
            }
            let eid = i as u32;
            let h = index.hot_entry(eid);
            if h.is_deleted() || h.is_dir() || index.is_virtual_container_root(eid) {
                continue;
            }
            let sz = index.size_of(eid);
            if sz > 0 {
                *counts.entry(sz).or_insert(0) += 1;
            }
        }
        let mut matched = HashSet::new();
        for i in 0..n {
            let eid = i as u32;
            let h = index.hot_entry(eid);
            if h.is_deleted() || h.is_dir() || index.is_virtual_container_root(eid) {
                continue;
            }
            if counts.get(&index.size_of(eid)).copied().unwrap_or(0) > 1 {
                matched.insert(eid);
            }
        }
        sets.by_size = Some(matched);
    }
    if needed_modes[2] {
        let mut counts: HashMap<i64, u32> = HashMap::new();
        for i in 0..n {
            if (i & (CANCEL_CHECK_STRIDE - 1)) == 0 && cancel.is_cancelled() {
                return None;
            }
            let eid = i as u32;
            if index.hot_entry(eid).is_deleted() || index.is_virtual_container_root(eid) {
                continue;
            }
            let mt = index.mtime_of(eid);
            if mt > 0 {
                *counts.entry(mt).or_insert(0) += 1;
            }
        }
        let mut matched = HashSet::new();
        for i in 0..n {
            let eid = i as u32;
            if index.hot_entry(eid).is_deleted() || index.is_virtual_container_root(eid) {
                continue;
            }
            if counts.get(&index.mtime_of(eid)).copied().unwrap_or(0) > 1 {
                matched.insert(eid);
            }
        }
        sets.by_dm = Some(matched);
    }
    Some(sets)
}

/// Compiled Everything query AST supporting full boolean algebra, 20+ search functions, Pinyin, `content:`, and dupes.
pub struct CompiledQuery {
    root: Expr,
    pub dupe_mode: DupeMode,
    /// `child:<pattern>` clauses evaluated once per volume in O(N) into matching parent directory sets.
    child_matchers: Vec<MatcherCore>,
    /// `parent:<path>` clauses pre-resolved per volume into matching parent entry sets.
    parent_targets: Vec<(String, bool)>,
    /// Whether the AST contains at least one `content:<text>` predicate requiring lazy disk scanning.
    has_content: bool,
    /// Precomputed bitmask of scoped per-volume `LeafPred::Dupe` modes (`[name, size, dm]`).
    scoped_dupes: [bool; 3],
    pub highlight_terms: Vec<String>,
}

impl CompiledQuery {
    pub fn parse(raw: &str) -> Self {
        Self::compile(&QuerySpec::from_raw(raw))
    }

    /// Compiles a structured [`QuerySpec`] without string concatenation hacks.
    pub fn compile(spec: &QuerySpec) -> Self {
        let mut dupe_mode = spec.dupe_mode;
        let (mut root, mut child_matchers, mut parent_targets, highlight_terms) =
            if spec.flags.is_regex {
                let expr = if spec.text.is_empty() {
                    Expr::Leaf(LeafPred::MatchAll)
                } else {
                    match RegexBuilder::new(&spec.text)
                        .case_insensitive(!spec.flags.case_sensitive)
                        .build()
                    {
                        Ok(re) => Expr::Leaf(LeafPred::Regex {
                            regex: Box::new(re),
                            match_path: spec.flags.match_path,
                        }),
                        Err(_) => Expr::Leaf(LeafPred::MatchNone),
                    }
                };
                (expr, Vec::new(), Vec::new(), Vec::new())
            } else {
                let tokens = lex_query(&spec.text);
                let mut parser = Parser {
                    tokens: &tokens,
                    pos: 0,
                    depth: 0,
                    default_flags: spec.flags,
                    allow_global_dupe: true,
                    dupe_mode,
                    child_matchers: Vec::new(),
                    parent_targets: Vec::new(),
                    highlight_terms: Vec::new(),
                };
                let parsed_root = parser.parse_top_level();
                dupe_mode = parser.dupe_mode;
                (
                    parsed_root,
                    parser.child_matchers,
                    parser.parent_targets,
                    parser.highlight_terms,
                )
            };

        // Intersect structured `BuiltInFilter` directly into the AST (zero string concatenation).
        if spec.filter != BuiltInFilter::All {
            let filter_q = Self::parse_filter_ast(spec.filter);
            child_matchers.extend(filter_q.child_matchers);
            parent_targets.extend(filter_q.parent_targets);
            root = if root.is_match_all() {
                filter_q.root
            } else if filter_q.root.is_match_all() {
                root
            } else {
                collapse_and(vec![filter_q.root, root])
            };
        }

        let has_content = root.contains_content();
        let mut scoped_dupes = [false; 3];
        root.collect_scoped_dupes(&mut scoped_dupes);
        Self {
            root,
            dupe_mode,
            child_matchers,
            parent_targets,
            has_content,
            scoped_dupes,
            highlight_terms,
        }
    }

    fn parse_filter_ast(filter: BuiltInFilter) -> Self {
        let prefix = filter.query_prefix();
        let tokens = lex_query(prefix);
        let mut parser = Parser {
            tokens: &tokens,
            pos: 0,
            depth: 0,
            default_flags: MatchFlags::default(),
            allow_global_dupe: false,
            dupe_mode: DupeMode::None,
            child_matchers: Vec::new(),
            parent_targets: Vec::new(),
            highlight_terms: Vec::new(),
        };
        let root = parser.parse_top_level();
        Self {
            root,
            dupe_mode: DupeMode::None,
            child_matchers: parser.child_matchers,
            parent_targets: parser.parent_targets,
            has_content: false,
            scoped_dupes: [false; 3],
            highlight_terms: Vec::new(),
        }
    }

    #[inline]
    pub fn has_content(&self) -> bool {
        self.has_content
    }

    pub(crate) fn into_for_multi_volume(self) -> (Self, DupeMode, Vec<String>) {
        let dupe = self.dupe_mode;
        let highlights = self.highlight_terms;
        (
            Self {
                root: self.root,
                dupe_mode: DupeMode::None,
                child_matchers: self.child_matchers,
                parent_targets: self.parent_targets,
                has_content: self.has_content,
                scoped_dupes: self.scoped_dupes,
                highlight_terms: Vec::new(),
            },
            dupe,
            highlights,
        )
    }

    pub fn is_match_all(&self) -> bool {
        self.dupe_mode == DupeMode::None
            && self.child_matchers.is_empty()
            && self.parent_targets.is_empty()
            && !self.has_content
            && !self.scoped_dupes.iter().any(|&v| v)
            && self.root.is_match_all()
    }

    #[inline]
    pub fn matches_entry(
        &self,
        index: &VolumeIndex,
        entry_id: u32,
        pinyin_enabled: bool,
        child_sets: &[HashSet<u32>],
        path_scratch: &mut String,
    ) -> bool {
        if index.hot_entry(entry_id).is_deleted() || index.is_virtual_container_root(entry_id) {
            return false;
        }
        let parent_sets =
            compute_parent_entry_sets(index, &self.parent_targets, &QueryCancelToken::never())
                .unwrap_or_default();
        let dupe_sets = compute_scoped_dupe_sets(index, self.scoped_dupes, &QueryCancelToken::never())
            .unwrap_or_default();
        let mut path_ready = false;
        if self.has_content {
            let never = QueryCancelToken::never();
            self.root.eval_with_io(
                index,
                entry_id,
                pinyin_enabled,
                child_sets,
                &parent_sets,
                &dupe_sets,
                path_scratch,
                &mut path_ready,
                &never,
            )
        } else {
            self.root.eval(
                index,
                entry_id,
                pinyin_enabled,
                child_sets,
                &parent_sets,
                &dupe_sets,
                path_scratch,
                &mut path_ready,
            )
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Token {
    Or,
    LParen,
    RParen,
    Not,
    Word(String),
}

fn word_has_regex_prefix(word: &str) -> bool {
    let mut rest = word;
    loop {
        if let Some(after) = strip_prefix_ascii_ci(rest, "case:")
            .or_else(|| strip_prefix_ascii_ci(rest, "path:"))
            .or_else(|| strip_prefix_ascii_ci(rest, "ww:"))
            .or_else(|| strip_prefix_ascii_ci(rest, "wholeword:"))
            .or_else(|| strip_prefix_ascii_ci(rest, "exact:"))
            .or_else(|| strip_prefix_ascii_ci(rest, "pinyin:"))
            .or_else(|| strip_prefix_ascii_ci(rest, "py:"))
        {
            rest = after;
        } else {
            return strip_prefix_ascii_ci(rest, "regex:").is_some();
        }
    }
}

fn lex_query(raw: &str) -> Vec<Token> {
    let mut tokens = Vec::new();
    let chars: Vec<char> = raw.chars().collect();
    let mut i = 0;

    while i < chars.len() {
        let ch = chars[i];
        if ch.is_whitespace() {
            i += 1;
            continue;
        }
        match ch {
            '|' => {
                tokens.push(Token::Or);
                i += 1;
            }
            '(' => {
                tokens.push(Token::LParen);
                i += 1;
            }
            ')' => {
                tokens.push(Token::RParen);
                i += 1;
            }
            '!' => {
                tokens.push(Token::Not);
                i += 1;
            }
            _ => {
                let mut word = String::new();
                let mut in_quotes = false;
                let mut in_regex = false;
                let mut paren_depth: usize = 0;
                let mut regex_escaped = false;
                let mut in_char_class = false;
                let mut char_class_pos: usize = 0;
                let mut class_negated = false;

                while i < chars.len() {
                    let c = chars[i];
                    if c == '"' {
                        in_quotes = !in_quotes;
                        regex_escaped = false;
                        i += 1;
                        continue;
                    }
                    if !in_quotes {
                        if c.is_whitespace() {
                            break;
                        }
                        if in_regex {
                            if regex_escaped {
                                regex_escaped = false;
                                if in_char_class {
                                    char_class_pos += 1;
                                }
                            } else if c == '\\' {
                                regex_escaped = true;
                                if in_char_class {
                                    char_class_pos += 1;
                                }
                            } else if in_char_class {
                                if c == ']' {
                                    // Leading `]` (or `^]`) in a regex character class is a literal char.
                                    if char_class_pos == 0 || (char_class_pos == 1 && class_negated)
                                    {
                                        char_class_pos += 1;
                                    } else {
                                        in_char_class = false;
                                    }
                                } else {
                                    if char_class_pos == 0 && c == '^' {
                                        class_negated = true;
                                    }
                                    char_class_pos += 1;
                                }
                            } else if c == '[' {
                                in_char_class = true;
                                char_class_pos = 0;
                                class_negated = false;
                            } else if c == '(' {
                                paren_depth += 1;
                            } else if c == ')' {
                                if paren_depth > 0 {
                                    paren_depth -= 1;
                                } else {
                                    // Closing paren belongs to an enclosing query group `(regex:...)`.
                                    break;
                                }
                            }
                        } else {
                            if c == '|' {
                                break;
                            }
                            if c == '(' {
                                // Mid-word `(` (e.g. `test(1).txt`) stays part of the token.
                                paren_depth += 1;
                            } else if c == ')' {
                                if paren_depth > 0 {
                                    paren_depth -= 1;
                                } else {
                                    // Unpaired mid-word `)` terminates the word so outer grouping closes cleanly.
                                    break;
                                }
                            }
                        }
                    }
                    word.push(c);
                    if !in_regex && c == ':' && word_has_regex_prefix(&word) {
                        in_regex = true;
                    }
                    i += 1;
                }
                if !word.is_empty() {
                    tokens.push(Token::Word(word));
                }
            }
        }
    }

    tokens
}

struct Parser<'a> {
    tokens: &'a [Token],
    pos: usize,
    depth: usize,
    default_flags: MatchFlags,
    allow_global_dupe: bool,
    dupe_mode: DupeMode,
    child_matchers: Vec<MatcherCore>,
    parent_targets: Vec<(String, bool)>,
    highlight_terms: Vec<String>,
}

impl<'a> Parser<'a> {
    fn peek(&self) -> Option<&'a Token> {
        self.tokens.get(self.pos)
    }

    fn next(&mut self) -> Option<&'a Token> {
        let t = self.tokens.get(self.pos);
        if t.is_some() {
            self.pos += 1;
        }
        t
    }

    /// Parses the full token stream at the top level, consuming any stray unmatched `)`
    /// instead of silently dropping trailing query terms (e.g. `foo) bar`).
    fn parse_top_level(&mut self) -> Expr {
        let mut or_branches: Vec<Expr> = Vec::new();
        let mut cur_and: Vec<Expr> = Vec::new();
        let has_or = self.tokens.iter().any(|t| matches!(t, Token::Or));
        let prev_allow = self.allow_global_dupe;
        if has_or {
            self.allow_global_dupe = false;
        }

        while let Some(tok) = self.peek() {
            match tok {
                Token::RParen => {
                    // Stray unmatched closing parenthesis at top level: skip it and continue.
                    self.next();
                }
                Token::Or => {
                    self.next();
                    if !cur_and.is_empty() {
                        or_branches.push(collapse_and(std::mem::take(&mut cur_and)));
                    }
                }
                _ => {
                    if let Some(expr) = self.parse_and() {
                        if !expr.is_match_all() {
                            cur_and.push(expr);
                        }
                    } else {
                        self.next();
                    }
                }
            }
        }

        if !cur_and.is_empty() {
            or_branches.push(collapse_and(cur_and));
        }
        self.allow_global_dupe = prev_allow;

        match or_branches.len() {
            0 => Expr::Leaf(LeafPred::MatchAll),
            1 => or_branches.pop().unwrap(),
            _ => Expr::Or(or_branches),
        }
    }

    fn parse_or(&mut self) -> Option<Expr> {
        let prev_allow = self.allow_global_dupe;
        // Peek ahead inside this parenthesized group up to matching ')' to see if there is an `|`.
        let mut depth = 0usize;
        let mut group_has_or = false;
        for t in &self.tokens[self.pos..] {
            match t {
                Token::LParen => depth += 1,
                Token::RParen => {
                    if depth == 0 {
                        break;
                    }
                    depth -= 1;
                }
                Token::Or if depth == 0 => {
                    group_has_or = true;
                    break;
                }
                _ => {}
            }
        }
        if group_has_or {
            self.allow_global_dupe = false;
        }
        let first = self.parse_and()?;
        let mut items = vec![first];
        while matches!(self.peek(), Some(Token::Or)) {
            self.next();
            if let Some(rhs) = self.parse_and() {
                items.push(rhs);
            }
        }
        self.allow_global_dupe = prev_allow;
        if items.len() == 1 {
            items.pop()
        } else {
            Some(Expr::Or(items))
        }
    }

    fn parse_and(&mut self) -> Option<Expr> {
        let mut items = Vec::new();
        while let Some(tok) = self.peek() {
            if matches!(tok, Token::Or | Token::RParen) {
                break;
            }
            if let Some(expr) = self.parse_unary() {
                if !expr.is_match_all() {
                    items.push(expr);
                }
            } else {
                break;
            }
        }
        match items.len() {
            0 => Some(Expr::Leaf(LeafPred::MatchAll)),
            1 => items.pop(),
            _ => Some(Expr::And(items)),
        }
    }

    fn parse_unary(&mut self) -> Option<Expr> {
        // Fold arbitrarily many consecutive `!` iteratively (zero stack growth on `!!!!...`).
        let mut negated = false;
        while matches!(self.peek(), Some(Token::Not)) {
            self.next();
            negated = !negated;
        }
        let prev_allow = self.allow_global_dupe;
        if negated {
            self.allow_global_dupe = false;
        }
        let inner = self.parse_primary()?;
        self.allow_global_dupe = prev_allow;
        if negated {
            Some(Expr::Not(Box::new(inner)))
        } else {
            Some(inner)
        }
    }

    fn parse_primary(&mut self) -> Option<Expr> {
        match self.peek()? {
            Token::LParen => {
                if self.depth >= MAX_AST_DEPTH {
                    // Excess parenthesis nesting: flatten by skipping consecutive `(` iteratively
                    // so crafted `((((...` queries cannot overflow the Rust call stack.
                    while matches!(self.peek(), Some(Token::LParen)) {
                        self.next();
                    }
                    let expr = match self.peek() {
                        Some(Token::Word(_)) => {
                            let Token::Word(word) = self.next()? else {
                                unreachable!()
                            };
                            Some(self.parse_word(word))
                        }
                        Some(Token::Not) => {
                            let mut neg = false;
                            while matches!(self.peek(), Some(Token::Not)) {
                                self.next();
                                neg = !neg;
                            }
                            if let Some(Token::Word(_)) = self.peek() {
                                let Token::Word(word) = self.next()? else {
                                    unreachable!()
                                };
                                let e = self.parse_word(word);
                                Some(if neg { Expr::Not(Box::new(e)) } else { e })
                            } else {
                                Some(Expr::Leaf(LeafPred::MatchAll))
                            }
                        }
                        _ => Some(Expr::Leaf(LeafPred::MatchAll)),
                    };
                    while matches!(self.peek(), Some(Token::RParen)) {
                        self.next();
                    }
                    return expr;
                }
                self.next();
                self.depth += 1;
                let inner = self.parse_or();
                self.depth -= 1;
                if matches!(self.peek(), Some(Token::RParen)) {
                    self.next();
                }
                inner
            }
            Token::Word(_) => {
                let Token::Word(word) = self.next()? else {
                    unreachable!()
                };
                Some(self.parse_word(word))
            }
            _ => None,
        }
    }

    fn parse_word(&mut self, raw: &str) -> Expr {
        let mut rest = raw;
        let mut case_sensitive = self.default_flags.case_sensitive;
        let mut match_full_path = self.default_flags.match_path;
        let mut whole_word = self.default_flags.whole_word;
        let mut exact_name = false;
        let mut is_regex = false;
        let mut force_pinyin = false;

        loop {
            if let Some(after) = strip_prefix_ascii_ci(rest, "case:") {
                case_sensitive = true;
                rest = after;
            } else if let Some(after) = strip_prefix_ascii_ci(rest, "path:") {
                match_full_path = true;
                rest = after;
            } else if let Some(after) = strip_prefix_ascii_ci(rest, "ww:")
                .or_else(|| strip_prefix_ascii_ci(rest, "wholeword:"))
            {
                whole_word = true;
                rest = after;
            } else if let Some(after) = strip_prefix_ascii_ci(rest, "exact:") {
                exact_name = true;
                rest = after;
            } else if let Some(after) = strip_prefix_ascii_ci(rest, "regex:") {
                is_regex = true;
                rest = after;
                break;
            } else if let Some(after) = strip_prefix_ascii_ci(rest, "pinyin:")
                .or_else(|| strip_prefix_ascii_ci(rest, "py:"))
            {
                force_pinyin = true;
                rest = after;
            } else {
                break;
            }
        }

        // Duplicate modes: promote to global cross-volume dupe mode ONLY on positive top-level AND spine;
        // inside `!` or `|`, emit a scoped `LeafPred::Dupe` so boolean semantics are preserved!
        if rest.eq_ignore_ascii_case("dupe:") {
            if self.allow_global_dupe {
                self.dupe_mode = DupeMode::Name;
                return Expr::Leaf(LeafPred::MatchAll);
            }
            return Expr::Leaf(LeafPred::Dupe(DupeMode::Name));
        }
        if rest.eq_ignore_ascii_case("sizedupe:") {
            if self.allow_global_dupe {
                self.dupe_mode = DupeMode::Size;
                return Expr::Leaf(LeafPred::Kind(KindFilter::FilesOnly));
            }
            return Expr::Leaf(LeafPred::Dupe(DupeMode::Size));
        }
        if rest.eq_ignore_ascii_case("dmdupe:") {
            if self.allow_global_dupe {
                self.dupe_mode = DupeMode::DateModified;
                return Expr::Leaf(LeafPred::MatchAll);
            }
            return Expr::Leaf(LeafPred::Dupe(DupeMode::DateModified));
        }

        // Kind / empty / root shortcuts.
        if rest.eq_ignore_ascii_case("file:") {
            return Expr::Leaf(LeafPred::Kind(KindFilter::FilesOnly));
        }
        if rest.eq_ignore_ascii_case("folder:") || rest.eq_ignore_ascii_case("dir:") {
            return Expr::Leaf(LeafPred::Kind(KindFilter::FoldersOnly));
        }
        if rest.eq_ignore_ascii_case("empty:") {
            return Expr::Leaf(LeafPred::EmptyDir);
        }
        if rest.eq_ignore_ascii_case("root:") {
            return Expr::Leaf(LeafPred::RootOnly);
        }

        // Built-in filter macro shorthands (e.g. `audio:`, `pic:`, `video:`, `doc:`, `zip:`, `exe:`).
        if rest.eq_ignore_ascii_case("audio:") {
            return CompiledQuery::parse(BuiltInFilter::Audio.query_prefix()).root;
        }
        if rest.eq_ignore_ascii_case("zip:") || rest.eq_ignore_ascii_case("compressed:") {
            return CompiledQuery::parse(BuiltInFilter::Compressed.query_prefix()).root;
        }
        if rest.eq_ignore_ascii_case("doc:") {
            return CompiledQuery::parse(BuiltInFilter::Document.query_prefix()).root;
        }
        if rest.eq_ignore_ascii_case("exe:") {
            return CompiledQuery::parse(BuiltInFilter::Executable.query_prefix()).root;
        }
        if rest.eq_ignore_ascii_case("pic:") {
            return CompiledQuery::parse(BuiltInFilter::Picture.query_prefix()).root;
        }
        if rest.eq_ignore_ascii_case("video:") {
            return CompiledQuery::parse(BuiltInFilter::Video.query_prefix()).root;
        }

        // Extension filter.
        if let Some(ext_spec) = strip_prefix_ascii_ci(rest, "ext:") {
            let exts: Vec<Vec<u8>> = ext_spec
                .split([';', ','])
                .map(|s| {
                    s.trim()
                        .trim_start_matches('.')
                        .as_bytes()
                        .to_ascii_lowercase()
                })
                .filter(|v| !v.is_empty())
                .collect();
            return if !exts.is_empty() {
                Expr::Leaf(LeafPred::Ext(exts))
            } else {
                Expr::Leaf(LeafPred::MatchAll)
            };
        }

        // Size filter.
        if let Some(size_spec) = strip_prefix_ascii_ci(rest, "size:") {
            if size_spec.trim().is_empty() {
                return Expr::Leaf(LeafPred::MatchAll);
            }
            return parse_size_spec(size_spec)
                .map(|r| Expr::Leaf(LeafPred::Size(r)))
                .unwrap_or(Expr::Leaf(LeafPred::MatchNone));
        }

        // Date Modified & Date Created filters.
        if let Some(dm_spec) = strip_prefix_ascii_ci(rest, "dm:")
            .or_else(|| strip_prefix_ascii_ci(rest, "datemodified:"))
        {
            if dm_spec.trim().is_empty() {
                return Expr::Leaf(LeafPred::MatchAll);
            }
            return parse_time_spec(dm_spec)
                .map(|r| Expr::Leaf(LeafPred::DateModified(r)))
                .unwrap_or(Expr::Leaf(LeafPred::MatchNone));
        }
        if let Some(dc_spec) = strip_prefix_ascii_ci(rest, "dc:")
            .or_else(|| strip_prefix_ascii_ci(rest, "datecreated:"))
        {
            if dc_spec.trim().is_empty() {
                return Expr::Leaf(LeafPred::MatchAll);
            }
            return parse_time_spec(dc_spec)
                .map(|r| Expr::Leaf(LeafPred::DateCreated(r)))
                .unwrap_or(Expr::Leaf(LeafPred::MatchNone));
        }

        // Windows Attributes filter (`attrib:h`, `attrib:hs`, `attrib:r`).
        if let Some(attr_spec) = strip_prefix_ascii_ci(rest, "attrib:")
            .or_else(|| strip_prefix_ascii_ci(rest, "attributes:"))
        {
            let mut mask = 0u32;
            for ch in attr_spec.chars() {
                match ch.to_ascii_lowercase() {
                    'r' => mask |= FILE_ATTR_READONLY,
                    'h' => mask |= FILE_ATTR_HIDDEN,
                    's' => mask |= FILE_ATTR_SYSTEM,
                    'd' => mask |= FILE_ATTR_DIRECTORY,
                    'a' => mask |= FILE_ATTR_ARCHIVE,
                    'l' => mask |= FILE_ATTR_REPARSE_POINT,
                    _ => {}
                }
            }
            return if mask != 0 {
                Expr::Leaf(LeafPred::Attributes(mask))
            } else {
                Expr::Leaf(LeafPred::MatchAll)
            };
        }

        // Filename length (`len:>40`, `len:10..20`).
        if let Some(len_spec) = strip_prefix_ascii_ci(rest, "len:") {
            if len_spec.trim().is_empty() {
                return Expr::Leaf(LeafPred::MatchAll);
            }
            return parse_u64_range(len_spec)
                .map(|r| Expr::Leaf(LeafPred::NameLen(r)))
                .unwrap_or(Expr::Leaf(LeafPred::MatchNone));
        }

        // Folder depth (`depth:1`, `parents:<=3`).
        if let Some(depth_spec) = strip_prefix_ascii_ci(rest, "depth:")
            .or_else(|| strip_prefix_ascii_ci(rest, "parents:"))
        {
            if depth_spec.trim().is_empty() {
                return Expr::Leaf(LeafPred::MatchAll);
            }
            return parse_u64_range(depth_spec)
                .map(|r| Expr::Leaf(LeafPred::Depth(r)))
                .unwrap_or(Expr::Leaf(LeafPred::MatchNone));
        }

        // Direct child count (`childcount:>50`, `childcount:0`).
        if let Some(cc_spec) = strip_prefix_ascii_ci(rest, "childcount:") {
            if cc_spec.trim().is_empty() {
                return Expr::Leaf(LeafPred::MatchAll);
            }
            return parse_u64_range(cc_spec)
                .map(|r| Expr::Leaf(LeafPred::ChildCount(r)))
                .unwrap_or(Expr::Leaf(LeafPred::MatchNone));
        }

        // Folders containing a direct child matching `<text>` (`child:Cargo.toml`).
        if let Some(child_spec) = strip_prefix_ascii_ci(rest, "child:") {
            if !child_spec.is_empty() {
                let slot = self.child_matchers.len();
                self.child_matchers
                    .push(MatcherCore::new(child_spec, case_sensitive));
                return Expr::Leaf(LeafPred::ChildMatch { slot });
            }
            return Expr::Leaf(LeafPred::MatchAll);
        }

        // StartsWith / EndsWith (pre-lowercased when case-insensitive so eval allocates nothing).
        if let Some(pre) = strip_prefix_ascii_ci(rest, "startwith:") {
            let stored = if case_sensitive {
                pre.to_string()
            } else {
                pre.to_lowercase()
            };
            let is_ascii = stored.is_ascii();
            return Expr::Leaf(LeafPred::StartsWith {
                prefix: stored,
                case_sensitive,
                is_ascii,
            });
        }
        if let Some(suf) = strip_prefix_ascii_ci(rest, "endwith:") {
            let stored = if case_sensitive {
                suf.to_string()
            } else {
                suf.to_lowercase()
            };
            let is_ascii = stored.is_ascii();
            return Expr::Leaf(LeafPred::EndsWith {
                suffix: stored,
                case_sensitive,
                is_ascii,
            });
        }

        // Exact parent directory filter.
        if let Some(parent_spec) = strip_prefix_ascii_ci(rest, "parent:") {
            let norm = parent_spec
                .replace('/', "\\")
                .trim_end_matches('\\')
                .to_string();
            let cu = !norm.is_ascii() && has_cased_unicode(&norm);
            let slot = self.parent_targets.len();
            self.parent_targets.push((norm, cu));
            return Expr::Leaf(LeafPred::Parent { slot });
        }

        // Streaming file content search evaluated as a true AST node (supports `!content:` and `|`).
        if let Some(content_spec) = strip_prefix_ascii_ci(rest, "content:") {
            if !content_spec.is_empty() {
                return Expr::Leaf(LeafPred::Content {
                    matcher: MatcherCore::new(content_spec, case_sensitive),
                });
            }
            return Expr::Leaf(LeafPred::MatchAll);
        }

        if rest.is_empty() {
            return Expr::Leaf(LeafPred::MatchAll);
        }

        if is_regex {
            return match RegexBuilder::new(rest)
                .case_insensitive(!case_sensitive)
                .build()
            {
                Ok(re) => Expr::Leaf(LeafPred::Regex {
                    regex: Box::new(re),
                    match_path: match_full_path,
                }),
                Err(_) => Expr::Leaf(LeafPred::MatchNone),
            };
        }

        let normalized = if rest.contains('/') {
            match_full_path = true;
            rest.replace('/', "\\")
        } else {
            if rest.contains('\\') {
                match_full_path = true;
            }
            rest.to_string()
        };

        if exact_name {
            self.highlight_terms.push(normalized.to_lowercase());
            let cu = !normalized.is_ascii() && has_cased_unicode(&normalized);
            return Expr::Leaf(LeafPred::ExactName {
                target: normalized,
                case_sensitive,
                has_cased_unicode: cu,
            });
        }

        if !force_pinyin && (normalized.contains('*') || normalized.contains('?')) {
            let pat_str = if case_sensitive {
                normalized.clone()
            } else {
                normalized.to_lowercase()
            };
            let pattern_ascii = pat_str.is_ascii().then(|| pat_str.as_bytes().to_vec());
            let pattern_chars: Vec<char> = pat_str.chars().collect();
            return Expr::Leaf(LeafPred::Wildcard {
                pattern_chars,
                pattern_ascii,
                case_sensitive,
                match_path: match_full_path,
            });
        }

        if !match_full_path {
            self.highlight_terms.push(normalized.to_lowercase());
        }

        let matcher = MatcherCore::new(&normalized, case_sensitive);
        if match_full_path {
            Expr::Leaf(LeafPred::FullPath {
                matcher,
                whole_word,
            })
        } else {
            let allow_auto_pinyin = !case_sensitive && !whole_word;
            let pinyin_needle = if normalized.is_ascii() && !normalized.is_empty() {
                Some(normalized.as_bytes().to_ascii_lowercase())
            } else {
                None
            };
            let (pinyin_first_bit, pinyin_all_bits) = pinyin_needle
                .as_deref()
                .map(compute_needle_masks)
                .unwrap_or((0, 0));
            Expr::Leaf(LeafPred::Name {
                matcher,
                whole_word,
                force_pinyin,
                allow_auto_pinyin,
                pinyin_needle,
                pinyin_first_bit,
                pinyin_all_bits,
            })
        }
    }
}

fn collapse_and(mut items: Vec<Expr>) -> Expr {
    match items.len() {
        0 => Expr::Leaf(LeafPred::MatchAll),
        1 => items.pop().unwrap(),
        _ => Expr::And(items),
    }
}

fn parse_u64_range(spec: &str) -> Option<U64Range> {
    let s = spec.trim();
    if s.is_empty() {
        return None;
    }
    if let Some((a, b)) = s.split_once("..").or_else(|| s.split_once('-')) {
        let a = a.trim();
        let b = b.trim();
        if a.is_empty() && b.is_empty() {
            return None;
        }
        let min = if a.is_empty() {
            None
        } else {
            Some(a.parse().ok()?)
        };
        let max = if b.is_empty() {
            None
        } else {
            Some(b.parse().ok()?)
        };
        return Some(U64Range { min, max });
    }
    if let Some(rest) = s.strip_prefix(">=") {
        return Some(U64Range {
            min: Some(rest.trim().parse().ok()?),
            max: None,
        });
    }
    if let Some(rest) = s.strip_prefix('>') {
        let v: u64 = rest.trim().parse().ok()?;
        return Some(match v.checked_add(1) {
            Some(lo) => U64Range {
                min: Some(lo),
                max: None,
            },
            None => U64Range::EMPTY,
        });
    }
    if let Some(rest) = s.strip_prefix("<=") {
        return Some(U64Range {
            min: None,
            max: Some(rest.trim().parse().ok()?),
        });
    }
    if let Some(rest) = s.strip_prefix('<') {
        let v: u64 = rest.trim().parse().ok()?;
        return Some(match v.checked_sub(1) {
            Some(hi) => U64Range {
                min: None,
                max: Some(hi),
            },
            None => U64Range::EMPTY,
        });
    }
    let exact = s.parse::<u64>().ok()?;
    Some(U64Range {
        min: Some(exact),
        max: Some(exact),
    })
}

fn parse_size_spec(spec: &str) -> Option<U64Range> {
    let s = spec.trim().to_ascii_lowercase();
    if s.is_empty() {
        return None;
    }
    match s.as_str() {
        "empty" => {
            return Some(U64Range {
                min: Some(0),
                max: Some(0),
            });
        }
        "tiny" => {
            return Some(U64Range {
                min: Some(1),
                max: Some(10 * 1024),
            });
        }
        "small" => {
            return Some(U64Range {
                min: Some(10 * 1024),
                max: Some(100 * 1024),
            });
        }
        "medium" => {
            return Some(U64Range {
                min: Some(100 * 1024),
                max: Some(1024 * 1024),
            });
        }
        "large" => {
            return Some(U64Range {
                min: Some(1024 * 1024),
                max: Some(16 * 1024 * 1024),
            });
        }
        "huge" => {
            return Some(U64Range {
                min: Some(16 * 1024 * 1024),
                max: Some(128 * 1024 * 1024),
            });
        }
        "gigantic" => {
            return Some(U64Range {
                min: Some(128 * 1024 * 1024),
                max: None,
            });
        }
        _ => {}
    }

    if let Some((a, b)) = s.split_once("..").or_else(|| s.split_once('-')) {
        let a = a.trim();
        let b = b.trim();
        if a.is_empty() && b.is_empty() {
            return None;
        }
        let min = if a.is_empty() {
            None
        } else {
            Some(parse_byte_amount(a)?)
        };
        let max = if b.is_empty() {
            None
        } else {
            Some(parse_byte_amount(b)?)
        };
        return Some(U64Range { min, max });
    }
    if let Some(rest) = s.strip_prefix(">=") {
        return Some(U64Range {
            min: Some(parse_byte_amount(rest)?),
            max: None,
        });
    }
    if let Some(rest) = s.strip_prefix('>') {
        let v = parse_byte_amount(rest)?;
        return Some(match v.checked_add(1) {
            Some(lo) => U64Range {
                min: Some(lo),
                max: None,
            },
            None => U64Range::EMPTY,
        });
    }
    if let Some(rest) = s.strip_prefix("<=") {
        return Some(U64Range {
            min: None,
            max: Some(parse_byte_amount(rest)?),
        });
    }
    if let Some(rest) = s.strip_prefix('<') {
        let v = parse_byte_amount(rest)?;
        return Some(match v.checked_sub(1) {
            Some(hi) => U64Range {
                min: None,
                max: Some(hi),
            },
            None => U64Range::EMPTY,
        });
    }
    let exact = parse_byte_amount(&s)?;
    Some(U64Range {
        min: Some(exact),
        max: Some(exact),
    })
}

fn parse_byte_amount(s: &str) -> Option<u64> {
    let s = s.trim();
    let idx = s.find(|c: char| !c.is_ascii_digit()).unwrap_or(s.len());
    let num: u64 = s[..idx].parse().ok()?;
    let unit = s[idx..].trim();
    let mult: u64 = match unit {
        "" | "b" => 1,
        "k" | "kb" | "kib" => 1024,
        "m" | "mb" | "mib" => 1024 * 1024,
        "g" | "gb" | "gib" => 1024 * 1024 * 1024,
        "t" | "tb" | "tib" => 1024 * 1024 * 1024 * 1024,
        _ => return None,
    };
    Some(num.saturating_mul(mult))
}

fn parse_time_spec(spec: &str) -> Option<TimeRange> {
    let s = spec.trim().to_ascii_lowercase();
    if s.is_empty() {
        return None;
    }
    let tz_offset = local_utc_offset_secs();
    let local_now_unix = filetime_to_unix_secs(now_filetime()).saturating_add(tz_offset);
    let today_day = local_now_unix.div_euclid(SECS_PER_DAY);
    let (year, month, _day) = civil_from_days(today_day);
    let local_day_start_ft = |d: i64| unix_secs_to_filetime(d * SECS_PER_DAY - tz_offset);

    match s.as_str() {
        "today" => {
            return Some(TimeRange {
                min_ft: Some(local_day_start_ft(today_day)),
                max_ft: None,
            });
        }
        "yesterday" => {
            return Some(TimeRange {
                min_ft: Some(local_day_start_ft(today_day - 1)),
                max_ft: Some(local_day_start_ft(today_day) - 1),
            });
        }
        "thisweek" | "last7days" => {
            return Some(TimeRange {
                min_ft: Some(local_day_start_ft(today_day - 7)),
                max_ft: None,
            });
        }
        "last30days" => {
            return Some(TimeRange {
                min_ft: Some(local_day_start_ft(today_day - 30)),
                max_ft: None,
            });
        }
        "thismonth" => {
            let start_day = days_from_civil(year, month, 1);
            return Some(TimeRange {
                min_ft: Some(local_day_start_ft(start_day)),
                max_ft: None,
            });
        }
        "thisyear" => {
            let start_day = days_from_civil(year, 1, 1);
            return Some(TimeRange {
                min_ft: Some(local_day_start_ft(start_day)),
                max_ft: None,
            });
        }
        _ => {}
    }

    if let Some((a, b)) = s.split_once("..") {
        let a = a.trim();
        let b = b.trim();
        if a.is_empty() && b.is_empty() {
            return None;
        }
        let min_ft = if a.is_empty() {
            None
        } else {
            Some(parse_date_ymd_with_offset(a, tz_offset)?.0)
        };
        let max_ft = if b.is_empty() {
            None
        } else {
            Some(parse_date_ymd_with_offset(b, tz_offset)?.1)
        };
        return Some(TimeRange { min_ft, max_ft });
    }
    if let Some(rest) = s.strip_prefix(">=") {
        return parse_date_ymd_with_offset(rest.trim(), tz_offset).map(|(lo, _)| TimeRange {
            min_ft: Some(lo),
            max_ft: None,
        });
    }
    if let Some(rest) = s.strip_prefix('>') {
        return parse_date_ymd_with_offset(rest.trim(), tz_offset).map(|(_, hi)| TimeRange {
            min_ft: Some(hi.saturating_add(1)),
            max_ft: None,
        });
    }
    if let Some(rest) = s.strip_prefix("<=") {
        return parse_date_ymd_with_offset(rest.trim(), tz_offset).map(|(_, hi)| TimeRange {
            min_ft: None,
            max_ft: Some(hi),
        });
    }
    if let Some(rest) = s.strip_prefix('<') {
        return parse_date_ymd_with_offset(rest.trim(), tz_offset).map(|(lo, _)| TimeRange {
            min_ft: None,
            max_ft: Some(lo.saturating_sub(1)),
        });
    }
    let (lo, hi) = parse_date_ymd_with_offset(&s, tz_offset)?;
    Some(TimeRange {
        min_ft: Some(lo),
        max_ft: Some(hi),
    })
}

#[inline]
fn extract_ext_bytes(name: &[u8]) -> Option<&[u8]> {
    let dot = memchr::memrchr(b'.', name)?;
    if dot == 0 || dot + 1 >= name.len() {
        return None;
    }
    Some(&name[dot + 1..])
}

#[inline]
fn strip_prefix_ascii_ci<'a>(s: &'a str, prefix: &str) -> Option<&'a str> {
    if s.len() >= prefix.len()
        && s.is_char_boundary(prefix.len())
        && s[..prefix.len()].eq_ignore_ascii_case(prefix)
    {
        return Some(&s[prefix.len()..]);
    }
    None
}

/// Precomputes the set of parent directory IDs having at least one live child matching `matcher`.
/// Returns `None` if cancelled mid-scan.
fn compute_child_parent_sets(
    index: &VolumeIndex,
    matchers: &[MatcherCore],
    cancel: &QueryCancelToken,
) -> Option<Vec<HashSet<u32>>> {
    if matchers.is_empty() {
        return Some(Vec::new());
    }
    let len = index.hot.len();
    if len >= PARALLEL_THRESHOLD {
        let num_chunks = len.div_ceil(PARALLEL_CHUNK_LEN);
        let sets = (0..num_chunks)
            .into_par_iter()
            .fold(
                || -> Vec<HashSet<u32>> { matchers.iter().map(|_| HashSet::new()).collect() },
                |mut local, chunk_idx| {
                    let start = chunk_idx * PARALLEL_CHUNK_LEN;
                    let end = (start + PARALLEL_CHUNK_LEN).min(len);
                    for id in start..end {
                        if (id & (CANCEL_CHECK_STRIDE - 1)) == 0 && cancel.is_cancelled() {
                            break;
                        }
                        let h = index.hot[id];
                        if h.is_deleted() {
                            continue;
                        }
                        let parent = index.parents[id];
                        if parent == NO_PARENT {
                            continue;
                        }
                        let bytes = index.arena.get_bytes(h.name_loc, h.name_len());
                        let cased_uni = h.has_cased_unicode();
                        for (slot, m) in matchers.iter().enumerate() {
                            if m.matches(bytes, cased_uni) {
                                local[slot].insert(parent);
                            }
                        }
                    }
                    local
                },
            )
            .reduce(
                || matchers.iter().map(|_| HashSet::new()).collect(),
                |mut acc, part| {
                    for (a, p) in acc.iter_mut().zip(part) {
                        a.extend(p);
                    }
                    acc
                },
            );
        if cancel.is_cancelled() {
            return None;
        }
        return Some(sets);
    }

    let mut sets: Vec<HashSet<u32>> = matchers.iter().map(|_| HashSet::new()).collect();
    for id in 0..len {
        if (id & (CANCEL_CHECK_STRIDE - 1)) == 0 && cancel.is_cancelled() {
            return None;
        }
        let h = index.hot[id];
        if h.is_deleted() {
            continue;
        }
        let parent = index.parents[id];
        if parent == NO_PARENT {
            continue;
        }
        let bytes = index.arena.get_bytes(h.name_loc, h.name_len());
        let cased_uni = h.has_cased_unicode();
        for (slot, m) in matchers.iter().enumerate() {
            if m.matches(bytes, cased_uni) {
                sets[slot].insert(parent);
            }
        }
    }
    Some(sets)
}

/// Pre-resolves `parent:<path>` targets into matching parent entry ID sets for O(1) lookup during scan.
fn compute_parent_entry_sets(
    index: &VolumeIndex,
    targets: &[(String, bool)],
    cancel: &QueryCancelToken,
) -> Option<Vec<ParentEntrySet>> {
    if targets.is_empty() {
        return Some(Vec::new());
    }
    let mount = index.identity.mount_point.as_str();
    let orphan_label = if mount.is_empty() {
        Cow::Borrowed("<orphan>")
    } else {
        Cow::Owned(format!(r"{mount}\<orphan>"))
    };
    let orphan_cu = !orphan_label.is_ascii() && has_cased_unicode(&orphan_label);

    let mut sets = Vec::with_capacity(targets.len());
    let mut active_indices = Vec::new();
    for (i, (target, target_cu)) in targets.iter().enumerate() {
        let mut set = ParentEntrySet::default();
        if target.is_empty() {
            set.match_root_no_parent = true;
            sets.push(set);
            continue;
        }
        if cmp_name_ci(&orphan_label, orphan_cu, target, *target_cu) == std::cmp::Ordering::Equal {
            set.match_orphan = true;
        }
        // Drive-prefix fast-reject when the volume has a single drive mount point (e.g. "C:").
        let tb = target.as_bytes();
        let mb = mount.as_bytes();
        if mb.len() >= 2
            && mb[1] == b':'
            && tb.len() >= 2
            && tb[0].is_ascii_alphabetic()
            && tb[1] == b':'
            && !mb[0].eq_ignore_ascii_case(&tb[0])
        {
            sets.push(set);
            continue;
        }
        active_indices.push(i);
        sets.push(set);
    }

    if active_indices.is_empty() {
        return Some(sets);
    }

    let mut path_scratch = String::new();
    for id in 0..index.hot.len() {
        if (id & (CANCEL_CHECK_STRIDE - 1)) == 0 && cancel.is_cancelled() {
            return None;
        }
        let h = index.hot[id];
        if h.is_deleted() || !h.is_dir() {
            continue;
        }
        let eid = id as u32;
        index.write_full_path(eid, &mut path_scratch);
        let p_cu = !path_scratch.is_ascii() && has_cased_unicode(&path_scratch);
        for &slot in &active_indices {
            let (ref target, target_cu) = targets[slot];
            if cmp_name_ci(&path_scratch, p_cu, target, target_cu) == std::cmp::Ordering::Equal {
                sets[slot].dir_ids.insert(eid);
            }
        }
    }
    Some(sets)
}

#[inline]
pub(crate) fn lowercase_key_cow<'a>(name: &'a str, stack_buf: &'a mut [u8; 256]) -> Cow<'a, str> {
    if name.is_ascii() {
        if !name.bytes().any(|b| b.is_ascii_uppercase()) {
            return Cow::Borrowed(name);
        }
        if name.len() <= stack_buf.len() {
            for (dst, &src) in stack_buf[..name.len()].iter_mut().zip(name.as_bytes()) {
                *dst = src.to_ascii_lowercase();
            }
            // SAFETY: ASCII lowercasing preserves UTF-8 validity.
            let s = unsafe { std::str::from_utf8_unchecked(&stack_buf[..name.len()]) };
            return Cow::Borrowed(s);
        }
        Cow::Owned(name.to_ascii_lowercase())
    } else {
        Cow::Owned(name.to_lowercase())
    }
}

/// Streams a regular file in bounded 64 KiB chunks (capped strictly by `.take(MAX_CONTENT_SCAN_BYTES)`)
/// with overlap across chunk boundaries so matches spanning chunks or non-UTF-8 bytes are handled safely.
fn file_matches_single_content(
    path: &str,
    matcher: &MatcherCore,
    cancel: &QueryCancelToken,
) -> bool {
    if cancel.is_cancelled() {
        return false;
    }
    let Ok(file) = File::open(path) else {
        return false;
    };
    let Ok(meta) = file.metadata() else {
        return false;
    };
    if !meta.is_file() || meta.len() == 0 || meta.len() > MAX_CONTENT_SCAN_BYTES {
        return false;
    }

    let overlap = matcher.overlap_bytes();
    let mut reader = file.take(MAX_CONTENT_SCAN_BYTES);
    let mut buf = vec![0u8; CONTENT_SCAN_CHUNK_BYTES + overlap];
    let mut carry = 0usize;

    loop {
        if cancel.is_cancelled() {
            return false;
        }
        let mut filled = carry;
        while filled < buf.len() {
            match reader.read(&mut buf[filled..]) {
                Ok(0) => break,
                Ok(n) => filled += n,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => return false,
            }
        }
        if filled == carry {
            break;
        }
        if matcher.matches_lossy(&buf[..filled]) {
            return true;
        }
        if filled < buf.len() {
            break;
        }
        if overlap > 0 {
            let keep = overlap.min(filled);
            buf.copy_within(filled - keep..filled, 0);
            carry = keep;
        } else {
            carry = 0;
        }
    }
    false
}

pub fn search_volume(
    index: &VolumeIndex,
    query: &CompiledQuery,
    limit: Option<usize>,
    cancel: &QueryCancelToken,
) -> SearchResult {
    search_volume_with_options(
        index,
        query,
        SearchOptions {
            limit,
            ..Default::default()
        },
        cancel,
    )
}

pub fn search_volume_with_options(
    index: &VolumeIndex,
    query: &CompiledQuery,
    options: SearchOptions,
    cancel: &QueryCancelToken,
) -> SearchResult {
    search_volume_with_options_and_exclusions(index, query, options, None, cancel)
}

pub(crate) fn search_volume_with_options_and_exclusions(
    index: &VolumeIndex,
    query: &CompiledQuery,
    options: SearchOptions,
    exclusions: Option<&ExclusionBitmap>,
    cancel: &QueryCancelToken,
) -> SearchResult {
    let started = Instant::now();
    if cancel.is_cancelled() {
        return SearchResult {
            hits: Vec::new(),
            total_matches: 0,
            cancelled: true,
            elapsed_us: started.elapsed().as_micros() as u64,
        };
    }

    let prefix_len = index.sorted_prefix_len;
    let has_dirty = !index.dirty_sorted_ids.is_empty();
    let default_order =
        options.sort_col == SortColumn::Name && options.sort_order == SortOrder::Asc;

    if exclusions.is_none()
        && query.is_match_all()
        && default_order
        && !has_dirty
        && index.deleted_count == 0
        && prefix_len == index.hot.len()
        && !index.identity.mount_point.is_empty()
    {
        let total = prefix_len;
        let start = options.offset.min(total);
        let end = options
            .limit
            .map(|l| start.saturating_add(l).min(total))
            .unwrap_or(total);
        let hits: Vec<u32> = (start as u32..end as u32).collect();
        return SearchResult {
            hits,
            total_matches: total,
            cancelled: false,
            elapsed_us: started.elapsed().as_micros() as u64,
        };
    }

    let Some(child_sets) = compute_child_parent_sets(index, &query.child_matchers, cancel) else {
        return SearchResult {
            hits: Vec::new(),
            total_matches: 0,
            cancelled: true,
            elapsed_us: started.elapsed().as_micros() as u64,
        };
    };
    let Some(parent_sets) = compute_parent_entry_sets(index, &query.parent_targets, cancel) else {
        return SearchResult {
            hits: Vec::new(),
            total_matches: 0,
            cancelled: true,
            elapsed_us: started.elapsed().as_micros() as u64,
        };
    };
    let Some(dupe_sets) = compute_scoped_dupe_sets(index, query.scoped_dupes, cancel) else {
        return SearchResult {
            hits: Vec::new(),
            total_matches: 0,
            cancelled: true,
            elapsed_us: started.elapsed().as_micros() as u64,
        };
    };

    let eval_stage1 = |eid: u32, path_scratch: &mut String| -> Option<(u32, bool)> {
        if index.hot_entry(eid).is_deleted() || index.is_virtual_container_root(eid) {
            return None;
        }
        if let Some(bm) = exclusions
            && bm.is_excluded(eid)
        {
            return None;
        }
        if !query.has_content {
            let mut path_ready = false;
            if query.root.eval(
                index,
                eid,
                options.pinyin_enabled,
                &child_sets,
                &parent_sets,
                &dupe_sets,
                path_scratch,
                &mut path_ready,
            ) {
                Some((eid, false))
            } else {
                None
            }
        } else {
            let mut path_ready = false;
            match query.root.eval_no_io(
                index,
                eid,
                options.pinyin_enabled,
                &child_sets,
                &parent_sets,
                &dupe_sets,
                path_scratch,
                &mut path_ready,
            ) {
                TriState::True => Some((eid, false)),
                TriState::Unknown => Some((eid, true)),
                TriState::False => None,
            }
        }
    };

    let mut main_candidates: Vec<(u32, bool)> = if prefix_len >= PARALLEL_THRESHOLD {
        let num_chunks = prefix_len.div_ceil(PARALLEL_CHUNK_LEN);
        let chunk_results: Vec<Vec<(u32, bool)>> = (0..num_chunks)
            .into_par_iter()
            .map(|chunk_idx| {
                let start = chunk_idx * PARALLEL_CHUNK_LEN;
                let end = (start + PARALLEL_CHUNK_LEN).min(prefix_len);
                let mut local = Vec::new();
                let mut path_scratch = String::new();
                for id in start..end {
                    if (id & (CANCEL_CHECK_STRIDE - 1)) == 0 && cancel.is_cancelled() {
                        break;
                    }
                    let eid = id as u32;
                    if has_dirty && index.dirty_sorted_ids.contains(&eid) {
                        continue;
                    }
                    if let Some(cand) = eval_stage1(eid, &mut path_scratch) {
                        local.push(cand);
                    }
                }
                local
            })
            .collect();

        if cancel.is_cancelled() {
            return SearchResult {
                hits: Vec::new(),
                total_matches: 0,
                cancelled: true,
                elapsed_us: started.elapsed().as_micros() as u64,
            };
        }

        let total_cap: usize = chunk_results.iter().map(|v| v.len()).sum();
        let mut flat = Vec::with_capacity(total_cap);
        for mut part in chunk_results {
            flat.append(&mut part);
        }
        flat
    } else {
        let mut local = Vec::new();
        let mut path_scratch = String::new();
        for id in 0..prefix_len {
            if (id & (CANCEL_CHECK_STRIDE - 1)) == 0 && cancel.is_cancelled() {
                return SearchResult {
                    hits: Vec::new(),
                    total_matches: 0,
                    cancelled: true,
                    elapsed_us: started.elapsed().as_micros() as u64,
                };
            }
            let eid = id as u32;
            if has_dirty && index.dirty_sorted_ids.contains(&eid) {
                continue;
            }
            if let Some(cand) = eval_stage1(eid, &mut path_scratch) {
                local.push(cand);
            }
        }
        local
    };

    let mut overlay_candidates: Vec<(u32, bool)> = Vec::new();
    let mut path_scratch = String::new();
    if has_dirty {
        for (i, &eid) in index.dirty_sorted_ids.iter().enumerate() {
            if (i & (CANCEL_CHECK_STRIDE - 1)) == 0 && cancel.is_cancelled() {
                return SearchResult {
                    hits: Vec::new(),
                    total_matches: 0,
                    cancelled: true,
                    elapsed_us: started.elapsed().as_micros() as u64,
                };
            }
            if let Some(cand) = eval_stage1(eid, &mut path_scratch) {
                overlay_candidates.push(cand);
            }
        }
    }
    for id in prefix_len..index.hot.len() {
        if (id & (CANCEL_CHECK_STRIDE - 1)) == 0 && cancel.is_cancelled() {
            return SearchResult {
                hits: Vec::new(),
                total_matches: 0,
                cancelled: true,
                elapsed_us: started.elapsed().as_micros() as u64,
            };
        }
        let eid = id as u32;
        if let Some(cand) = eval_stage1(eid, &mut path_scratch) {
            overlay_candidates.push(cand);
        }
    }

    if cancel.is_cancelled() {
        return SearchResult {
            hits: Vec::new(),
            total_matches: 0,
            cancelled: true,
            elapsed_us: started.elapsed().as_micros() as u64,
        };
    }

    let merged_candidates: Vec<(u32, bool)> = if overlay_candidates.is_empty() {
        main_candidates
    } else if default_order {
        overlay_candidates.sort_unstable_by(|&(a, _), &(b, _)| index.cmp_entries(a, b));
        let mut merged = Vec::with_capacity(main_candidates.len() + overlay_candidates.len());
        let (mut i, mut j) = (0, 0);
        while i < main_candidates.len() && j < overlay_candidates.len() {
            if index.cmp_entries(main_candidates[i].0, overlay_candidates[j].0)
                != std::cmp::Ordering::Greater
            {
                merged.push(main_candidates[i]);
                i += 1;
            } else {
                merged.push(overlay_candidates[j]);
                j += 1;
            }
        }
        merged.extend_from_slice(&main_candidates[i..]);
        merged.extend_from_slice(&overlay_candidates[j..]);
        main_candidates.clear();
        merged
    } else {
        main_candidates.append(&mut overlay_candidates);
        main_candidates
    };

    // Stage 2: lazily evaluate AST nodes with `content:` in parallel ONLY for `TriState::Unknown` survivors,
    // strictly honoring `options.content_io` (impersonation guard acquired/dropped per OS worker thread chunk).
    let mut hits: Vec<u32> = if query.has_content {
        let resolved: Vec<u32> = match &options.content_io {
            ContentIoPolicy::Deny => merged_candidates
                .into_iter()
                .filter_map(|(eid, needs_io)| (!needs_io).then_some(eid))
                .collect(),
            ContentIoPolicy::AllowDirect => merged_candidates
                .into_par_iter()
                .filter_map(|(eid, needs_io)| {
                    if cancel.is_cancelled() {
                        return None;
                    }
                    if !needs_io {
                        return Some(eid);
                    }
                    let mut scratch = String::new();
                    let mut path_ready = false;
                    query
                        .root
                        .eval_with_io(
                            index,
                            eid,
                            options.pinyin_enabled,
                            &child_sets,
                            &parent_sets,
                            &dupe_sets,
                            &mut scratch,
                            &mut path_ready,
                            cancel,
                        )
                        .then_some(eid)
                })
                .collect(),
            ContentIoPolicy::WithThreadGuard(acquire_guard) => {
                let mut chunks: Vec<Vec<u32>> = merged_candidates
                    .par_chunks(32)
                    .map(|chunk| {
                        let mut local = Vec::new();
                        let mut _guard: Option<Box<dyn std::any::Any>> = None;
                        let mut guard_failed = false;
                        let mut scratch = String::new();
                        for &(eid, needs_io) in chunk {
                            if cancel.is_cancelled() {
                                break;
                            }
                            if !needs_io {
                                local.push(eid);
                                continue;
                            }
                            if guard_failed {
                                continue;
                            }
                            if _guard.is_none() {
                                match acquire_guard() {
                                    Ok(g) => _guard = Some(g),
                                    Err(_) => {
                                        // Fail closed: never read disk as elevated service account!
                                        guard_failed = true;
                                        continue;
                                    }
                                }
                            }
                            let mut path_ready = false;
                            if query.root.eval_with_io(
                                index,
                                eid,
                                options.pinyin_enabled,
                                &child_sets,
                                &parent_sets,
                                &dupe_sets,
                                &mut scratch,
                                &mut path_ready,
                                cancel,
                            ) {
                                local.push(eid);
                            }
                        }
                        // `_guard` drops right here on the exact OS worker thread that acquired it.
                        local
                    })
                    .collect();
                let total: usize = chunks.iter().map(|c| c.len()).sum();
                let mut flat = Vec::with_capacity(total);
                for mut c in chunks.drain(..) {
                    flat.append(&mut c);
                }
                flat
            }
        };
        if cancel.is_cancelled() {
            return SearchResult {
                hits: Vec::new(),
                total_matches: 0,
                cancelled: true,
                elapsed_us: started.elapsed().as_micros() as u64,
            };
        }
        resolved
    } else {
        merged_candidates.into_iter().map(|(eid, _)| eid).collect()
    };

    // Duplicate filters (`dupe:`, `sizedupe:`, `dmdupe:`).
    match query.dupe_mode {
        DupeMode::None => {}
        DupeMode::Name => {
            let mut counts: HashMap<Cow<'_, str>, u32> = HashMap::with_capacity(hits.len());
            let mut stack_buf = [0u8; 256];
            for &id in &hits {
                let name = index.name_of(id);
                let key = lowercase_key_cow(name, &mut stack_buf);
                if let Some(cnt) = counts.get_mut(key.as_ref()) {
                    *cnt += 1;
                } else {
                    let owned_key: Cow<'_, str> = if name.is_ascii() {
                        if !name.bytes().any(|b| b.is_ascii_uppercase()) {
                            Cow::Borrowed(name)
                        } else {
                            Cow::Owned(key.into_owned())
                        }
                    } else {
                        Cow::Owned(key.into_owned())
                    };
                    counts.insert(owned_key, 1);
                }
            }
            hits.retain(|&id| {
                let key = lowercase_key_cow(index.name_of(id), &mut stack_buf);
                counts.get(key.as_ref()).copied().unwrap_or(0) > 1
            });
        }
        DupeMode::Size => {
            let mut counts: HashMap<u64, u32> = HashMap::with_capacity(hits.len());
            for &id in &hits {
                let sz = index.size_of(id);
                if sz > 0 && !index.hot_entry(id).is_dir() {
                    *counts.entry(sz).or_insert(0) += 1;
                }
            }
            hits.retain(|&id| {
                !index.hot_entry(id).is_dir()
                    && counts.get(&index.size_of(id)).copied().unwrap_or(0) > 1
            });
        }
        DupeMode::DateModified => {
            let mut counts: HashMap<i64, u32> = HashMap::with_capacity(hits.len());
            for &id in &hits {
                let mt = index.mtime_of(id);
                if mt > 0 {
                    *counts.entry(mt).or_insert(0) += 1;
                }
            }
            hits.retain(|&id| counts.get(&index.mtime_of(id)).copied().unwrap_or(0) > 1);
        }
    }

    let total_matches = hits.len();
    if options.limit == Some(0) {
        hits.clear();
        return SearchResult {
            hits,
            total_matches,
            cancelled: false,
            elapsed_us: started.elapsed().as_micros() as u64,
        };
    }

    if !default_order && hits.len() > 1 {
        let top_k = options
            .limit
            .map(|l| options.offset.saturating_add(l))
            .filter(|&k| k > 0 && k <= 32_768 && k.saturating_mul(4) < hits.len());
        sort_volume_hits(
            index,
            &mut hits,
            options.sort_col,
            options.sort_order,
            top_k,
        );
    }

    if options.offset > 0 || options.limit.is_some() {
        let start = options.offset.min(total_matches);
        let end = options
            .limit
            .map(|l| start.saturating_add(l).min(total_matches))
            .unwrap_or(total_matches);
        hits = hits[start..end].to_vec();
    }

    SearchResult {
        hits,
        total_matches,
        cancelled: false,
        elapsed_us: started.elapsed().as_micros() as u64,
    }
}

fn sort_with_optional_top_k<T, F>(slice: &mut [T], top_k: Option<usize>, cmp: F)
where
    T: Send,
    F: Fn(&T, &T) -> std::cmp::Ordering + Sync,
{
    if let Some(k) = top_k
        && k > 0
        && k < slice.len()
    {
        slice.select_nth_unstable_by(k - 1, &cmp);
        slice[..k].sort_unstable_by(&cmp);
    } else {
        slice.par_sort_unstable_by(&cmp);
    }
}

fn sort_volume_hits(
    index: &VolumeIndex,
    hits: &mut [u32],
    col: SortColumn,
    order: SortOrder,
    top_k: Option<usize>,
) {
    let desc = order == SortOrder::Desc;
    match col {
        SortColumn::Name => {
            sort_with_optional_top_k(hits, top_k, |&a, &b| {
                let da = index.hot_entry(a).is_dir();
                let db = index.hot_entry(b).is_dir();
                match db.cmp(&da) {
                    std::cmp::Ordering::Equal => {
                        let cmp = index.cmp_entries(a, b);
                        if desc { cmp.reverse() } else { cmp }
                    }
                    other => other,
                }
            });
        }
        SortColumn::Size => {
            sort_with_optional_top_k(hits, top_k, |&a, &b| {
                let cmp = index.size_of(a).cmp(&index.size_of(b));
                let ordered = if desc { cmp.reverse() } else { cmp };
                ordered.then_with(|| a.cmp(&b))
            });
        }
        SortColumn::DateModified => {
            sort_with_optional_top_k(hits, top_k, |&a, &b| {
                let cmp = index.mtime_of(a).cmp(&index.mtime_of(b));
                let ordered = if desc { cmp.reverse() } else { cmp };
                ordered.then_with(|| a.cmp(&b))
            });
        }
        SortColumn::DateCreated => {
            sort_with_optional_top_k(hits, top_k, |&a, &b| {
                let cmp = index.ctime_of(a).cmp(&index.ctime_of(b));
                let ordered = if desc { cmp.reverse() } else { cmp };
                ordered.then_with(|| a.cmp(&b))
            });
        }
        SortColumn::Extension => {
            sort_with_optional_top_k(hits, top_k, |&a, &b| {
                let ha = index.hot_entry(a);
                let hb = index.hot_entry(b);
                let ea = index.extension_of(a);
                let eb = index.extension_of(b);
                let cmp = cmp_name_ci(
                    ea,
                    ha.has_cased_unicode() && has_cased_unicode(ea),
                    eb,
                    hb.has_cased_unicode() && has_cased_unicode(eb),
                );
                let ordered = if desc { cmp.reverse() } else { cmp };
                ordered.then_with(|| index.cmp_entries(a, b))
            });
        }
        SortColumn::Attributes => {
            sort_with_optional_top_k(hits, top_k, |&a, &b| {
                let cmp = index.file_attrs_of(a).cmp(&index.file_attrs_of(b));
                let ordered = if desc { cmp.reverse() } else { cmp };
                ordered.then_with(|| index.cmp_entries(a, b))
            });
        }
        SortColumn::Path => {
            // Cache each unique parent directory path once so the comparator allocates nothing.
            let mut parent_cache: HashMap<u32, (String, bool)> = HashMap::new();
            let key_for = |eid: u32| -> u32 {
                let p = index.parent_of(eid);
                if p == NO_PARENT && eid == index.root_entry_id() {
                    NO_PARENT
                } else if p == NO_PARENT {
                    u32::MAX - 1
                } else {
                    p
                }
            };
            for &eid in hits.iter() {
                let key = key_for(eid);
                parent_cache.entry(key).or_insert_with(|| {
                    let p = index.parent_path(eid);
                    let cu = has_cased_unicode(&p);
                    (p, cu)
                });
            }
            sort_with_optional_top_k(hits, top_k, |&a, &b| {
                let (pa, ca) = parent_cache
                    .get(&key_for(a))
                    .map(|(s, c)| (s.as_str(), *c))
                    .unwrap_or(("", false));
                let (pb, cb) = parent_cache
                    .get(&key_for(b))
                    .map(|(s, c)| (s.as_str(), *c))
                    .unwrap_or(("", false));
                let cmp = cmp_name_ci(pa, ca, pb, cb);
                let ordered = if desc { cmp.reverse() } else { cmp };
                ordered.then_with(|| index.cmp_entries(a, b))
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ntfs_core::{
        FILE_ATTR_ARCHIVE, FILE_ATTR_DIRECTORY, FileRef, MftEntry, UsnChange, VolumeIdentity,
    };

    fn sample_index() -> VolumeIndex {
        let id = VolumeIdentity {
            mount_point: "C:".into(),
            device_path: r"\\.\C:".into(),
            volume_guid: "test-guid".into(),
            label: "OS".into(),
            serial_number: 1,
        };
        let entry = |rec, parent, name: &str, is_dir, size, mtime, ctime, attrs| MftEntry {
            file_ref: FileRef::new(rec, 1),
            parent_ref: FileRef::new(parent, 1),
            name: name.into(),
            is_dir,
            file_attributes: attrs,
            size,
            mtime,
            ctime,
        };
        let today = now_filetime();
        let old = unix_secs_to_filetime(days_from_civil(2020, 1, 15) * SECS_PER_DAY);
        let entries = vec![
            entry(5, 5, ".", true, 0, today, old, FILE_ATTR_DIRECTORY),
            entry(10, 5, "Windows", true, 0, old, old, FILE_ATTR_DIRECTORY),
            entry(11, 10, "System32", true, 0, old, old, FILE_ATTR_DIRECTORY),
            entry(
                12,
                11,
                "notepad.exe",
                false,
                200_000,
                old,
                old,
                FILE_ATTR_ARCHIVE,
            ),
            entry(
                13,
                11,
                "cmd.exe",
                false,
                300_000,
                old,
                old,
                FILE_ATTR_ARCHIVE,
            ),
            entry(20, 5, "Docs", true, 0, today, today, FILE_ATTR_DIRECTORY),
            entry(
                25,
                20,
                "EmptySub",
                true,
                0,
                today,
                today,
                FILE_ATTR_DIRECTORY,
            ),
            entry(
                21,
                20,
                "2026项目规划_Report.docx",
                false,
                5 * 1024 * 1024,
                today,
                today,
                FILE_ATTR_ARCHIVE | FILE_ATTR_HIDDEN,
            ),
            entry(
                22,
                20,
                "ÜBER_notes.txt",
                false,
                500,
                today,
                today,
                FILE_ATTR_ARCHIVE,
            ),
            entry(
                23,
                20,
                "Cargo.toml",
                false,
                1200,
                today,
                today,
                FILE_ATTR_ARCHIVE,
            ),
            entry(
                24,
                10,
                "Cargo.toml",
                false,
                1200,
                old,
                old,
                FILE_ATTR_ARCHIVE,
            ),
        ];
        VolumeIndex::from_mft_entries(id, None, entries, 0).unwrap()
    }

    #[test]
    fn test_extended_everything_functions() {
        let index = sample_index();
        let token = QueryCancelToken::never();

        // `empty:` finds EmptySub.
        let r = search_volume(&index, &CompiledQuery::parse("empty:"), None, &token);
        assert_eq!(r.total_matches, 1);
        assert_eq!(index.name_of(r.hits[0]), "EmptySub");

        // `child:Cargo.toml` finds both Docs and Windows!
        let r = search_volume(
            &index,
            &CompiledQuery::parse("child:Cargo.toml"),
            None,
            &token,
        );
        assert_eq!(r.total_matches, 2);

        // `attrib:h` finds hidden docx.
        let r = search_volume(&index, &CompiledQuery::parse("attrib:h"), None, &token);
        assert_eq!(r.total_matches, 1);
        assert_eq!(index.name_of(r.hits[0]), "2026项目规划_Report.docx");

        // `sizedupe:` finds the two 1200-byte Cargo.toml files.
        let r = search_volume(&index, &CompiledQuery::parse("sizedupe:"), None, &token);
        assert_eq!(r.total_matches, 2);

        // `root:` finds depth == 1 (Windows, Docs).
        let r = search_volume(&index, &CompiledQuery::parse("root:"), None, &token);
        assert_eq!(r.total_matches, 2);

        // `startwith:note` and `endwith:.exe`.
        let r = search_volume(
            &index,
            &CompiledQuery::parse("startwith:note endwith:.exe"),
            None,
            &token,
        );
        assert_eq!(r.total_matches, 1);
        assert_eq!(index.name_of(r.hits[0]), "notepad.exe");

        // `len:>18`.
        let r = search_volume(&index, &CompiledQuery::parse("len:>18"), None, &token);
        assert_eq!(r.total_matches, 1);

        // `dc:today` (date created).
        let r = search_volume(
            &index,
            &CompiledQuery::parse("file: dc:today"),
            None,
            &token,
        );
        assert_eq!(r.total_matches, 3);

        // `folder: size:>1mb` works because folder sizes are computed recursively!
        let r = search_volume(
            &index,
            &CompiledQuery::parse("folder: size:>1mb"),
            None,
            &token,
        );
        assert!(r.hits.iter().any(|&id| index.name_of(id) == "Docs"));
    }

    #[test]
    fn test_content_search_reads_real_file() {
        let dir = std::env::temp_dir().join(format!("re-content-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("hit.rs"), "fn hello() { /* MAGIC_NEEDLE_42 */ }").unwrap();
        std::fs::write(dir.join("miss.rs"), "fn other() {}").unwrap();

        let idx = crate::folder_watch::scan_directory_tree(&dir, 0, None).unwrap();
        let r = search_volume(
            &idx,
            &CompiledQuery::parse("ext:rs content:magic_needle_42"),
            None,
            &QueryCancelToken::never(),
        );
        assert_eq!(r.total_matches, 1);
        assert_eq!(idx.name_of(r.hits[0]), "hit.rs");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_query_cancellation_aborts_stale_token() {
        let coord = QueryCoordinator::new();
        let old_token = coord.next_token();
        let _new_token = coord.next_token();
        assert!(old_token.is_cancelled());

        let index = sample_index();
        let res = search_volume(&index, &CompiledQuery::parse("exe"), None, &old_token);
        assert!(res.cancelled);
        assert!(res.hits.is_empty());

        // Match-all fast path and `child:` precomputation must also honor cancellation.
        let r_all = search_volume(&index, &CompiledQuery::parse(""), None, &old_token);
        assert!(r_all.cancelled);
        assert!(r_all.hits.is_empty());

        let r_child = search_volume(
            &index,
            &CompiledQuery::parse("child:Cargo.toml"),
            None,
            &old_token,
        );
        assert!(r_child.cancelled);
        assert!(r_child.hits.is_empty());
    }

    #[test]
    fn test_deep_nesting_parens_and_nots_do_not_overflow_stack() {
        let index = sample_index();
        let token = QueryCancelToken::never();

        let deep_parens = format!("{}notepad{}", "(".repeat(2000), ")".repeat(2000));
        let q1 = CompiledQuery::parse(&deep_parens);
        let r1 = search_volume(&index, &q1, None, &token);
        assert_eq!(r1.total_matches, 1);
        assert_eq!(index.name_of(r1.hits[0]), "notepad.exe");

        let deep_nots = format!("{}notepad", "!".repeat(2001));
        let q2 = CompiledQuery::parse(&deep_nots);
        let r2 = search_volume(&index, &q2, None, &token);
        assert!(r2.total_matches > 0);
        assert!(r2.hits.iter().all(|&id| index.name_of(id) != "notepad.exe"));
    }

    #[test]
    fn test_lexer_regex_midword_parens_and_stray_rparen() {
        let mut index = sample_index();
        index
            .apply_usn_changes(
                &[UsnChange::Create {
                    file_ref: FileRef::new(900, 1),
                    parent_ref: FileRef::new(20, 1),
                    name: "test(1).txt".into(),
                    is_dir: false,
                    file_attributes: FILE_ATTR_ARCHIVE,
                    timestamp: 1000,
                }],
                None,
            )
            .unwrap();
        let token = QueryCancelToken::never();

        // Regex with alternation and capture group must not be split by lexer.
        let r_re = search_volume(
            &index,
            &CompiledQuery::parse("regex:^(notepad|cmd)\\.exe$"),
            None,
            &token,
        );
        assert_eq!(r_re.total_matches, 2);

        // Regex inside query grouping parens.
        let r_grp = search_volume(
            &index,
            &CompiledQuery::parse("(regex:^note(pad)+\\.exe$ | exact:cmd.exe)"),
            None,
            &token,
        );
        assert_eq!(r_grp.total_matches, 2);

        // Mid-word parens in filenames.
        let r_mid = search_volume(&index, &CompiledQuery::parse("test(1).txt"), None, &token);
        assert_eq!(r_mid.total_matches, 1);
        assert_eq!(index.name_of(r_mid.hits[0]), "test(1).txt");

        // Regex with character class containing `)` (including inside outer grouping parens).
        let r_cls = search_volume(
            &index,
            &CompiledQuery::parse("regex:test\\(1[)]\\.txt"),
            None,
            &token,
        );
        assert_eq!(r_cls.total_matches, 1);
        assert_eq!(index.name_of(r_cls.hits[0]), "test(1).txt");

        let r_cls_grp = search_volume(
            &index,
            &CompiledQuery::parse("(regex:test\\(1[)]\\.txt | regex:^cmd\\.exe$)"),
            None,
            &token,
        );
        assert_eq!(r_cls_grp.total_matches, 2);

        let r_cls_neg = search_volume(
            &index,
            &CompiledQuery::parse("regex:^test\\([^)]+[)]\\.txt$"),
            None,
            &token,
        );
        assert_eq!(r_cls_neg.total_matches, 1);

        // Stray unmatched `)` must NOT drop trailing query terms (`notepad) .exe` == `notepad .exe`).
        let r_stray = search_volume(&index, &CompiledQuery::parse("notepad) .exe"), None, &token);
        assert_eq!(r_stray.total_matches, 1);
        assert_eq!(index.name_of(r_stray.hits[0]), "notepad.exe");
    }

    #[test]
    fn test_wildcard_unicode_chars_and_case_folding() {
        let mut index = sample_index();
        index
            .apply_usn_changes(
                &[
                    UsnChange::Create {
                        file_ref: FileRef::new(901, 1),
                        parent_ref: FileRef::new(20, 1),
                        name: "测试甲.txt".into(),
                        is_dir: false,
                        file_attributes: FILE_ATTR_ARCHIVE,
                        timestamp: 1000,
                    },
                    UsnChange::Create {
                        file_ref: FileRef::new(902, 1),
                        parent_ref: FileRef::new(20, 1),
                        name: "测试甲乙.txt".into(),
                        is_dir: false,
                        file_attributes: FILE_ATTR_ARCHIVE,
                        timestamp: 1000,
                    },
                ],
                None,
            )
            .unwrap();
        let token = QueryCancelToken::never();

        // `?` matches exactly 1 Unicode char (3-byte CJK scalar), not 1 byte.
        let r_cjk = search_volume(&index, &CompiledQuery::parse("测试?.txt"), None, &token);
        assert_eq!(r_cjk.total_matches, 1);
        assert_eq!(index.name_of(r_cjk.hits[0]), "测试甲.txt");

        // Non-ASCII case-insensitive wildcard `ü*` matches `ÜBER_notes.txt`.
        let r_uni = search_volume(&index, &CompiledQuery::parse("ü*notes.txt"), None, &token);
        assert_eq!(r_uni.total_matches, 1);
        assert_eq!(index.name_of(r_uni.hits[0]), "ÜBER_notes.txt");

        // Lowercase non-ASCII substring `ü` / `über` must also match `ÜBER_notes.txt`.
        let r_sub = search_volume(&index, &CompiledQuery::parse("ü"), None, &token);
        assert_eq!(r_sub.total_matches, 1);
        assert_eq!(index.name_of(r_sub.hits[0]), "ÜBER_notes.txt");
    }

    #[test]
    fn test_range_bounds_invalid_operands_and_pinyin_digits_case() {
        let index = sample_index();
        let token = QueryCancelToken::never();

        // `<0` and `>u64::MAX` must match nothing.
        assert_eq!(
            search_volume(&index, &CompiledQuery::parse("size:<0"), None, &token).total_matches,
            0
        );
        assert_eq!(
            search_volume(&index, &CompiledQuery::parse("len:<0"), None, &token).total_matches,
            0
        );
        assert_eq!(
            search_volume(&index, &CompiledQuery::parse("depth:<0"), None, &token).total_matches,
            0
        );
        assert_eq!(
            search_volume(&index, &CompiledQuery::parse("childcount:<0"), None, &token)
                .total_matches,
            0
        );
        assert_eq!(
            search_volume(
                &index,
                &CompiledQuery::parse("size:>18446744073709551615"),
                None,
                &token
            )
            .total_matches,
            0
        );

        // Invalid operand returns MatchNone so `!size:>abc` matches all entries instead of 0.
        assert_eq!(
            search_volume(&index, &CompiledQuery::parse("size:>abc"), None, &token).total_matches,
            0
        );
        assert_eq!(
            search_volume(&index, &CompiledQuery::parse("len:a..b"), None, &token).total_matches,
            0
        );
        assert_eq!(
            search_volume(&index, &CompiledQuery::parse("!size:>abc"), None, &token).total_matches,
            index.live_len()
        );

        // `py:<digits>` and `case:py:<ascii>` work properly.
        let r_py_digits = search_volume(&index, &CompiledQuery::parse("py:2026"), None, &token);
        assert_eq!(r_py_digits.total_matches, 1);
        assert_eq!(
            index.name_of(r_py_digits.hits[0]),
            "2026项目规划_Report.docx"
        );

        let r_case_py = search_volume(&index, &CompiledQuery::parse("case:py:xmgh"), None, &token);
        assert_eq!(r_case_py.total_matches, 1);
        assert_eq!(index.name_of(r_case_py.hits[0]), "2026项目规划_Report.docx");
    }

    #[test]
    fn test_content_boolean_or_not_streaming_chunk_boundary_and_non_utf8() {
        let dir = std::env::temp_dir().join(format!("re-content-adv-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        // File A: spans the 64 KiB streaming chunk boundary with needle straddling byte 65536.
        let mut f_a = vec![b'x'; CONTENT_SCAN_CHUNK_BYTES - 4];
        f_a.extend_from_slice(b"CROSS_BOUNDARY_TOKEN");
        f_a.extend_from_slice(&[b'y'; 128]);
        std::fs::write(dir.join("a.bin"), &f_a).unwrap();

        // File B: contains invalid UTF-8 bytes alongside Unicode `ÜBER_SECRET`.
        let mut f_b = vec![0xFFu8, 0xFE, 0x80, 0x00];
        f_b.extend_from_slice("prefix ÜBER_SECRET suffix".as_bytes());
        f_b.extend_from_slice(&[0xC0, 0xAF]);
        std::fs::write(dir.join("b.bin"), &f_b).unwrap();

        // File C: neither token.
        std::fs::write(dir.join("c.bin"), b"nothing interesting here").unwrap();

        let idx = crate::folder_watch::scan_directory_tree(&dir, 0, None).unwrap();
        let token = QueryCancelToken::never();

        // Streaming cross-chunk match.
        let r_cross = search_volume(
            &idx,
            &CompiledQuery::parse("ext:bin content:cross_boundary_token"),
            None,
            &token,
        );
        assert_eq!(r_cross.total_matches, 1);
        assert_eq!(idx.name_of(r_cross.hits[0]), "a.bin");

        // Non-UTF-8 file with Unicode case-insensitive content match.
        let r_uni = search_volume(
            &idx,
            &CompiledQuery::parse("ext:bin content:über_secret"),
            None,
            &token,
        );
        assert_eq!(r_uni.total_matches, 1);
        assert_eq!(idx.name_of(r_uni.hits[0]), "b.bin");

        // `content:a | content:b` evaluates true OR (not global AND).
        let r_or = search_volume(
            &idx,
            &CompiledQuery::parse("ext:bin (content:cross_boundary_token | content:über_secret)"),
            None,
            &token,
        );
        assert_eq!(r_or.total_matches, 2);

        // `!content:cross_boundary_token` negates only the content predicate, finding b.bin and c.bin.
        let r_not = search_volume(
            &idx,
            &CompiledQuery::parse("ext:bin !content:cross_boundary_token"),
            None,
            &token,
        );
        assert_eq!(r_not.total_matches, 2);
        let names: Vec<&str> = r_not.hits.iter().map(|&id| idx.name_of(id)).collect();
        assert!(names.contains(&"b.bin"));
        assert!(names.contains(&"c.bin"));

        // ContentIoPolicy::Deny blocks disk reads cleanly.
        let r_deny = search_volume_with_options(
            &idx,
            &CompiledQuery::parse("ext:bin content:cross_boundary_token"),
            SearchOptions {
                content_io: ContentIoPolicy::Deny,
                ..Default::default()
            },
            &token,
        );
        assert_eq!(r_deny.total_matches, 0);

        // ContentIoPolicy::WithThreadGuard acquires and drops per chunk, failing closed on Err.
        let entered = Arc::new(AtomicU64::new(0));
        let entered_clone = Arc::clone(&entered);
        struct CountDrop(Arc<AtomicU64>);
        impl Drop for CountDrop {
            fn drop(&mut self) {
                self.0.fetch_add(1, Ordering::SeqCst);
            }
        }
        let dropped = Arc::new(AtomicU64::new(0));
        let dropped_clone = Arc::clone(&dropped);
        let r_guarded = search_volume_with_options(
            &idx,
            &CompiledQuery::parse("ext:bin content:cross_boundary_token"),
            SearchOptions {
                content_io: ContentIoPolicy::WithThreadGuard(Arc::new(move || {
                    entered_clone.fetch_add(1, Ordering::SeqCst);
                    Ok(Box::new(CountDrop(Arc::clone(&dropped_clone))) as Box<dyn std::any::Any>)
                })),
                ..Default::default()
            },
            &token,
        );
        assert_eq!(r_guarded.total_matches, 1);
        assert_eq!(entered.load(Ordering::SeqCst), dropped.load(Ordering::SeqCst));
        assert!(entered.load(Ordering::SeqCst) >= 1);

        let r_fail_closed = search_volume_with_options(
            &idx,
            &CompiledQuery::parse("ext:bin content:cross_boundary_token"),
            SearchOptions {
                content_io: ContentIoPolicy::WithThreadGuard(Arc::new(|| {
                    Err(std::io::Error::new(
                        std::io::ErrorKind::PermissionDenied,
                        "impersonation denied",
                    ))
                })),
                ..Default::default()
            },
            &token,
        );
        assert_eq!(r_fail_closed.total_matches, 0);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_query_spec_flags_and_scoped_dupe_boolean_logic() {
        let index = VolumeIndex::from_mft_entries(
            VolumeIdentity {
                mount_point: "C:".into(),
                device_path: r"\\.\C:".into(),
                volume_guid: "g-dupe-spec".into(),
                label: "Test".into(),
                serial_number: 1,
            },
            None,
            vec![
                MftEntry {
                    file_ref: FileRef::new(5, 5),
                    parent_ref: FileRef::new(5, 5),
                    name: ".".into(),
                    is_dir: true,
                    file_attributes: FILE_ATTR_DIRECTORY,
                    size: 0,
                    mtime: 100,
                    ctime: 100,
                },
                MftEntry {
                    file_ref: FileRef::new(10, 1),
                    parent_ref: FileRef::new(5, 5),
                    name: "SubDir".into(),
                    is_dir: true,
                    file_attributes: FILE_ATTR_DIRECTORY,
                    size: 0,
                    mtime: 100,
                    ctime: 100,
                },
                MftEntry {
                    file_ref: FileRef::new(20, 1),
                    parent_ref: FileRef::new(5, 5),
                    name: "dup.txt".into(),
                    is_dir: false,
                    file_attributes: FILE_ATTR_ARCHIVE,
                    size: 100,
                    mtime: 100,
                    ctime: 100,
                },
                MftEntry {
                    file_ref: FileRef::new(21, 1),
                    parent_ref: FileRef::new(10, 1),
                    name: "dup.txt".into(),
                    is_dir: false,
                    file_attributes: FILE_ATTR_ARCHIVE,
                    size: 200,
                    mtime: 100,
                    ctime: 100,
                },
                MftEntry {
                    file_ref: FileRef::new(22, 1),
                    parent_ref: FileRef::new(5, 5),
                    name: "unique File.rs".into(),
                    is_dir: false,
                    file_attributes: FILE_ATTR_ARCHIVE,
                    size: 300,
                    mtime: 100,
                    ctime: 100,
                },
                MftEntry {
                    file_ref: FileRef::new(23, 1),
                    parent_ref: FileRef::new(5, 5),
                    name: "UPPER.txt".into(),
                    is_dir: false,
                    file_attributes: FILE_ATTR_ARCHIVE,
                    size: 200,
                    mtime: 100,
                    ctime: 100,
                },
            ],
            0,
        )
        .unwrap();
        let tok = QueryCancelToken::never();

        // `!dupe:` must NOT promote global dupe_mode; it should return non-duplicate names!
        let r_not_dupe = search_volume(&index, &CompiledQuery::parse("file: !dupe:"), None, &tok);
        let nd_names: Vec<&str> = r_not_dupe.hits.iter().map(|&i| index.name_of(i)).collect();
        assert_eq!(nd_names.len(), 2);
        assert!(nd_names.contains(&"unique File.rs"));
        assert!(nd_names.contains(&"UPPER.txt"));

        // `ext:rs | sizedupe:` must keep `unique File.rs` (size 300, unique) AND the two 200B files!
        let r_or_dupe =
            search_volume(&index, &CompiledQuery::parse("ext:rs | sizedupe:"), None, &tok);
        let od_names: Vec<&str> = r_or_dupe.hits.iter().map(|&i| index.name_of(i)).collect();
        assert_eq!(od_names.len(), 3);
        assert!(od_names.contains(&"unique File.rs"));
        assert!(od_names.contains(&"dup.txt"));
        assert!(od_names.contains(&"UPPER.txt"));

        // Structured QuerySpec with MatchFlags::case_sensitive and multi-word regex.
        let r_case = search_volume(
            &index,
            &CompiledQuery::compile(&QuerySpec {
                text: "UPPER".into(),
                filter: BuiltInFilter::All,
                dupe_mode: DupeMode::None,
                flags: MatchFlags {
                    case_sensitive: true,
                    ..Default::default()
                },
            }),
            None,
            &tok,
        );
        assert_eq!(r_case.total_matches, 1);

        let r_regex = search_volume(
            &index,
            &CompiledQuery::compile(&QuerySpec {
                text: r"^unique\s+File\.rs$".into(),
                filter: BuiltInFilter::Document,
                dupe_mode: DupeMode::None,
                flags: MatchFlags {
                    case_sensitive: true,
                    is_regex: true,
                    ..Default::default()
                },
            }),
            None,
            &tok,
        );
        assert_eq!(r_regex.total_matches, 1);
        assert_eq!(index.name_of(r_regex.hits[0]), "unique File.rs");
    }
}
