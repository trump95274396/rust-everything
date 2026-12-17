use crate::pinyin::matches_pinyin;
use crate::store::{VolumeIndex, has_cased_unicode};
use crate::time_util::{
    SECS_PER_DAY, civil_from_days, days_from_civil, filetime_to_unix_secs, now_filetime,
    parse_date_ymd, unix_secs_to_filetime,
};
use memchr::{memchr2, memmem};
use ntfs_core::{
    FILE_ATTR_ARCHIVE, FILE_ATTR_DIRECTORY, FILE_ATTR_HIDDEN, FILE_ATTR_READONLY,
    FILE_ATTR_REPARSE_POINT, FILE_ATTR_SYSTEM,
};
use rayon::prelude::*;
use regex::RegexBuilder;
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
            Self::Audio => "ext:aac;ac3;aif;aifc;aiff;au;cda;dts;fla;flac;m4a;mid;midi;mka;mp2;mp3;ogg;opus;wav;wma",
            Self::Compressed => "ext:7z;ace;arj;bz2;cab;gz;gzip;jar;rar;tar;tgz;xz;z;zip;zst",
            Self::Document => "ext:c;chm;cpp;csv;doc;docm;docx;dot;dotx;h;hpp;htm;html;ini;java;js;json;md;odt;pdf;ppt;pptx;py;rs;rtf;toml;ts;txt;xls;xlsx;xml;yaml;yml",
            Self::Executable => "ext:bat;cmd;com;exe;msi;msp;ps1;scr",
            Self::Folder => "folder:",
            Self::Picture => "ext:avif;bmp;gif;heic;ico;jpe;jpeg;jpg;png;psd;svg;tga;tif;tiff;webp",
            Self::Video => "ext:asf;avi;flv;m2ts;m4v;mkv;mov;mp4;mpeg;mpg;mts;ogv;rm;rmvb;ts;vob;webm;wmv",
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

#[derive(Debug, Clone, Copy, Default)]
pub struct SearchOptions {
    pub offset: usize,
    pub limit: Option<usize>,
    pub sort_col: SortColumn,
    pub sort_order: SortOrder,
    pub pinyin_enabled: bool,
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DupeMode {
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

impl MatcherCore {
    fn new(term: &str, case_sensitive: bool) -> Self {
        if case_sensitive {
            return Self::Exact(Box::new(memmem::Finder::new(term.as_bytes()).into_owned()));
        }
        if has_cased_unicode(term) {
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

    fn ascii_lower_needle(&self) -> Option<&[u8]> {
        match self {
            Self::AsciiCi { needle_lower, .. } => Some(needle_lower.as_slice()),
            _ => None,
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
fn contains_ascii_ci_simd(haystack: &[u8], needle_lower: &[u8], first_lo: u8, first_hi: u8) -> bool {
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

fn wildcard_match(text: &[u8], pat: &[u8], case_sensitive: bool) -> bool {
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

enum LeafPred {
    MatchAll,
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
        prefix: String,
        case_sensitive: bool,
    },
    EndsWith {
        suffix: String,
        case_sensitive: bool,
    },
    ChildMatch {
        /// Index into precomputed `child_parent_sets` for the volume.
        slot: usize,
    },
    Parent {
        target_normalized: String,
    },
    ExactName {
        target: String,
        case_sensitive: bool,
    },
    Name {
        matcher: MatcherCore,
        whole_word: bool,
        force_pinyin: bool,
        allow_auto_pinyin: bool,
    },
    FullPath {
        matcher: MatcherCore,
        whole_word: bool,
    },
    Wildcard {
        pattern: Vec<u8>,
        case_sensitive: bool,
        match_path: bool,
    },
    Regex {
        regex: Box<regex::Regex>,
        match_path: bool,
    },
}

enum Expr {
    And(Vec<Expr>),
    Or(Vec<Expr>),
    Not(Box<Expr>),
    Leaf(LeafPred),
}

impl Expr {
    #[inline]
    fn eval(
        &self,
        index: &VolumeIndex,
        entry_id: u32,
        pinyin_enabled: bool,
        child_sets: &[HashSet<u32>],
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
                    path_scratch,
                    path_ready,
                )
            }),
            Self::Not(inner) => !inner.eval(
                index,
                entry_id,
                pinyin_enabled,
                child_sets,
                path_scratch,
                path_ready,
            ),
            Self::Leaf(pred) => eval_leaf(
                pred,
                index,
                entry_id,
                pinyin_enabled,
                child_sets,
                path_scratch,
                path_ready,
            ),
        }
    }

    fn is_match_all(&self) -> bool {
        matches!(self, Self::Leaf(LeafPred::MatchAll))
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
fn eval_leaf(
    pred: &LeafPred,
    index: &VolumeIndex,
    entry_id: u32,
    pinyin_enabled: bool,
    child_sets: &[HashSet<u32>],
    path_scratch: &mut String,
    path_ready: &mut bool,
) -> bool {
    let hot = index.hot_entry(entry_id);
    match pred {
        LeafPred::MatchAll => true,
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
        } => {
            let name = index.arena.get_str(hot.name_loc, hot.name_len());
            if *case_sensitive {
                name.starts_with(prefix.as_str())
            } else {
                name.to_lowercase().starts_with(&prefix.to_lowercase())
            }
        }
        LeafPred::EndsWith {
            suffix,
            case_sensitive,
        } => {
            let name = index.arena.get_str(hot.name_loc, hot.name_len());
            if *case_sensitive {
                name.ends_with(suffix.as_str())
            } else {
                name.to_lowercase().ends_with(&suffix.to_lowercase())
            }
        }
        LeafPred::ChildMatch { slot } => {
            hot.is_dir()
                && child_sets
                    .get(*slot)
                    .is_some_and(|set| set.contains(&entry_id))
        }
        LeafPred::Parent { target_normalized } => {
            let parent_path = index.parent_path(entry_id);
            parent_path.eq_ignore_ascii_case(target_normalized)
        }
        LeafPred::ExactName {
            target,
            case_sensitive,
        } => {
            let name = index.arena.get_str(hot.name_loc, hot.name_len());
            if *case_sensitive {
                name == target
            } else {
                name.eq_ignore_ascii_case(target)
            }
        }
        LeafPred::Name {
            matcher,
            whole_word,
            force_pinyin,
            allow_auto_pinyin,
        } => {
            let name_bytes = index.arena.get_bytes(hot.name_loc, hot.name_len());
            if *force_pinyin {
                if hot.is_ascii() {
                    return false;
                }
                if let Some(needle) = matcher.ascii_lower_needle() {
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
                && let Some(needle) = matcher.ascii_lower_needle()
            {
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
            pattern,
            case_sensitive,
            match_path,
        } => {
            let bytes = if *match_path {
                ensure_full_path(index, entry_id, path_scratch, path_ready).as_bytes()
            } else {
                index.arena.get_bytes(hot.name_loc, hot.name_len())
            };
            wildcard_match(bytes, pattern, *case_sensitive)
        }
        LeafPred::Regex { regex, match_path } => {
            let text = if *match_path {
                ensure_full_path(index, entry_id, path_scratch, path_ready)
            } else {
                index.arena.get_str(hot.name_loc, hot.name_len())
            };
            regex.is_match(text)
        }
    }
}

/// Compiled Everything query AST supporting full boolean algebra, 20+ search functions, Pinyin, `content:`, and dupes.
pub struct CompiledQuery {
    root: Expr,
    pub dupe_mode: DupeMode,
    /// `child:<pattern>` clauses evaluated once per volume in O(N) into matching parent directory sets.
    child_matchers: Vec<MatcherCore>,
    /// `content:<text>` post-filter evaluated lazily in parallel ONLY on metadata/name survivors!
    pub(crate) content_terms: Vec<(MatcherCore, bool)>, // (matcher, case_sensitive)
    pub highlight_terms: Vec<String>,
}

impl CompiledQuery {
    pub fn parse(raw: &str) -> Self {
        let tokens = lex_query(raw);
        let mut parser = Parser {
            tokens: &tokens,
            pos: 0,
            dupe_mode: DupeMode::None,
            child_matchers: Vec::new(),
            content_terms: Vec::new(),
            highlight_terms: Vec::new(),
        };
        let root = parser.parse_or().unwrap_or(Expr::Leaf(LeafPred::MatchAll));
        Self {
            root,
            dupe_mode: parser.dupe_mode,
            child_matchers: parser.child_matchers,
            content_terms: parser.content_terms,
            highlight_terms: parser.highlight_terms,
        }
    }

    pub(crate) fn into_for_multi_volume(self) -> (Self, DupeMode, Vec<String>) {
        let dupe = self.dupe_mode;
        let highlights = self.highlight_terms;
        (
            Self {
                root: self.root,
                dupe_mode: DupeMode::None,
                child_matchers: self.child_matchers,
                content_terms: self.content_terms,
                highlight_terms: Vec::new(),
            },
            dupe,
            highlights,
        )
    }

    pub fn is_match_all(&self) -> bool {
        self.dupe_mode == DupeMode::None
            && self.child_matchers.is_empty()
            && self.content_terms.is_empty()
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
        if index.hot_entry(entry_id).is_deleted() {
            return false;
        }
        let mut path_ready = false;
        self.root.eval(
            index,
            entry_id,
            pinyin_enabled,
            child_sets,
            path_scratch,
            &mut path_ready,
        )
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
                while i < chars.len() {
                    let c = chars[i];
                    if c == '"' {
                        in_quotes = !in_quotes;
                        i += 1;
                        continue;
                    }
                    if !in_quotes && (c.is_whitespace() || matches!(c, '|' | '(' | ')')) {
                        break;
                    }
                    word.push(c);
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
    dupe_mode: DupeMode,
    child_matchers: Vec<MatcherCore>,
    content_terms: Vec<(MatcherCore, bool)>,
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

    fn parse_or(&mut self) -> Option<Expr> {
        let first = self.parse_and()?;
        let mut items = vec![first];
        while matches!(self.peek(), Some(Token::Or)) {
            self.next();
            if let Some(rhs) = self.parse_and() {
                items.push(rhs);
            }
        }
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
        if matches!(self.peek(), Some(Token::Not)) {
            self.next();
            let inner = self.parse_unary()?;
            return Some(Expr::Not(Box::new(inner)));
        }
        self.parse_primary()
    }

    fn parse_primary(&mut self) -> Option<Expr> {
        match self.peek()? {
            Token::LParen => {
                self.next();
                let inner = self.parse_or();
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
        let mut case_sensitive = false;
        let mut match_full_path = false;
        let mut whole_word = false;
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
            } else if let Some(after) =
                strip_prefix_ascii_ci(rest, "pinyin:").or_else(|| strip_prefix_ascii_ci(rest, "py:"))
            {
                force_pinyin = true;
                rest = after;
            } else {
                break;
            }
        }

        // Duplicate modes.
        if rest.eq_ignore_ascii_case("dupe:") {
            self.dupe_mode = DupeMode::Name;
            return Expr::Leaf(LeafPred::MatchAll);
        }
        if rest.eq_ignore_ascii_case("sizedupe:") {
            self.dupe_mode = DupeMode::Size;
            return Expr::Leaf(LeafPred::Kind(KindFilter::FilesOnly));
        }
        if rest.eq_ignore_ascii_case("dmdupe:") {
            self.dupe_mode = DupeMode::DateModified;
            return Expr::Leaf(LeafPred::MatchAll);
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
                .map(|s| s.trim().trim_start_matches('.').as_bytes().to_ascii_lowercase())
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
            return parse_size_spec(size_spec)
                .map(|r| Expr::Leaf(LeafPred::Size(r)))
                .unwrap_or(Expr::Leaf(LeafPred::MatchAll));
        }

        // Date Modified & Date Created filters.
        if let Some(dm_spec) = strip_prefix_ascii_ci(rest, "dm:")
            .or_else(|| strip_prefix_ascii_ci(rest, "datemodified:"))
        {
            return parse_time_spec(dm_spec)
                .map(|r| Expr::Leaf(LeafPred::DateModified(r)))
                .unwrap_or(Expr::Leaf(LeafPred::MatchAll));
        }
        if let Some(dc_spec) = strip_prefix_ascii_ci(rest, "dc:")
            .or_else(|| strip_prefix_ascii_ci(rest, "datecreated:"))
        {
            return parse_time_spec(dc_spec)
                .map(|r| Expr::Leaf(LeafPred::DateCreated(r)))
                .unwrap_or(Expr::Leaf(LeafPred::MatchAll));
        }

        // Windows Attributes filter (`attrib:h`, `attrib:hs`, `attrib:r`).
        if let Some(attr_spec) =
            strip_prefix_ascii_ci(rest, "attrib:").or_else(|| strip_prefix_ascii_ci(rest, "attributes:"))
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
            return parse_u64_range(len_spec)
                .map(|r| Expr::Leaf(LeafPred::NameLen(r)))
                .unwrap_or(Expr::Leaf(LeafPred::MatchAll));
        }

        // Folder depth (`depth:1`, `parents:<=3`).
        if let Some(depth_spec) =
            strip_prefix_ascii_ci(rest, "depth:").or_else(|| strip_prefix_ascii_ci(rest, "parents:"))
        {
            return parse_u64_range(depth_spec)
                .map(|r| Expr::Leaf(LeafPred::Depth(r)))
                .unwrap_or(Expr::Leaf(LeafPred::MatchAll));
        }

        // Direct child count (`childcount:>50`, `childcount:0`).
        if let Some(cc_spec) = strip_prefix_ascii_ci(rest, "childcount:") {
            return parse_u64_range(cc_spec)
                .map(|r| Expr::Leaf(LeafPred::ChildCount(r)))
                .unwrap_or(Expr::Leaf(LeafPred::MatchAll));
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

        // StartsWith / EndsWith.
        if let Some(pre) = strip_prefix_ascii_ci(rest, "startwith:") {
            return Expr::Leaf(LeafPred::StartsWith {
                prefix: pre.to_string(),
                case_sensitive,
            });
        }
        if let Some(suf) = strip_prefix_ascii_ci(rest, "endwith:") {
            return Expr::Leaf(LeafPred::EndsWith {
                suffix: suf.to_string(),
                case_sensitive,
            });
        }

        // Exact parent directory filter.
        if let Some(parent_spec) = strip_prefix_ascii_ci(rest, "parent:") {
            let norm = parent_spec
                .replace('/', "\\")
                .trim_end_matches('\\')
                .to_string();
            return Expr::Leaf(LeafPred::Parent {
                target_normalized: norm,
            });
        }

        // Streaming file content search (`content:TODO` — only scans files passing all other filters!).
        if let Some(content_spec) = strip_prefix_ascii_ci(rest, "content:") {
            if !content_spec.is_empty() {
                self.content_terms
                    .push((MatcherCore::new(content_spec, case_sensitive), case_sensitive));
                return Expr::Leaf(LeafPred::Kind(KindFilter::FilesOnly));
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
                Err(_) => Expr::Leaf(LeafPred::MatchAll),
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
            return Expr::Leaf(LeafPred::ExactName {
                target: normalized,
                case_sensitive,
            });
        }

        if !force_pinyin && (normalized.contains('*') || normalized.contains('?')) {
            let pat = if case_sensitive {
                normalized.into_bytes()
            } else {
                normalized.as_bytes().to_ascii_lowercase()
            };
            return Expr::Leaf(LeafPred::Wildcard {
                pattern: pat,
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
            Expr::Leaf(LeafPred::Name {
                matcher,
                whole_word,
                force_pinyin,
                allow_auto_pinyin,
            })
        }
    }
}

fn parse_u64_range(spec: &str) -> Option<U64Range> {
    let s = spec.trim();
    if let Some((a, b)) = s.split_once("..").or_else(|| s.split_once('-')) {
        let min = if a.is_empty() { None } else { a.trim().parse().ok() };
        let max = if b.is_empty() { None } else { b.trim().parse().ok() };
        return Some(U64Range { min, max });
    }
    if let Some(rest) = s.strip_prefix(">=") {
        return Some(U64Range { min: rest.trim().parse().ok(), max: None });
    }
    if let Some(rest) = s.strip_prefix('>') {
        return Some(U64Range {
            min: rest.trim().parse::<u64>().ok().map(|v| v.saturating_add(1)),
            max: None,
        });
    }
    if let Some(rest) = s.strip_prefix("<=") {
        return Some(U64Range { min: None, max: rest.trim().parse().ok() });
    }
    if let Some(rest) = s.strip_prefix('<') {
        return Some(U64Range {
            min: None,
            max: rest.trim().parse::<u64>().ok().map(|v| v.saturating_sub(1)),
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
    match s.as_str() {
        "empty" => return Some(U64Range { min: Some(0), max: Some(0) }),
        "tiny" => return Some(U64Range { min: Some(1), max: Some(10 * 1024) }),
        "small" => return Some(U64Range { min: Some(10 * 1024), max: Some(100 * 1024) }),
        "medium" => return Some(U64Range { min: Some(100 * 1024), max: Some(1024 * 1024) }),
        "large" => return Some(U64Range { min: Some(1024 * 1024), max: Some(16 * 1024 * 1024) }),
        "huge" => return Some(U64Range { min: Some(16 * 1024 * 1024), max: Some(128 * 1024 * 1024) }),
        "gigantic" => return Some(U64Range { min: Some(128 * 1024 * 1024), max: None }),
        _ => {}
    }

    if let Some((a, b)) = s.split_once("..").or_else(|| s.split_once('-')) {
        let min = if a.is_empty() { None } else { parse_byte_amount(a) };
        let max = if b.is_empty() { None } else { parse_byte_amount(b) };
        return Some(U64Range { min, max });
    }
    if let Some(rest) = s.strip_prefix(">=") {
        return Some(U64Range { min: parse_byte_amount(rest), max: None });
    }
    if let Some(rest) = s.strip_prefix('>') {
        return Some(U64Range {
            min: parse_byte_amount(rest).map(|v| v.saturating_add(1)),
            max: None,
        });
    }
    if let Some(rest) = s.strip_prefix("<=") {
        return Some(U64Range { min: None, max: parse_byte_amount(rest) });
    }
    if let Some(rest) = s.strip_prefix('<') {
        return Some(U64Range {
            min: None,
            max: parse_byte_amount(rest).map(|v| v.saturating_sub(1)),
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
    let now_unix = filetime_to_unix_secs(now_filetime());
    let today_day = now_unix.div_euclid(SECS_PER_DAY);
    let (year, month, _day) = civil_from_days(today_day);

    match s.as_str() {
        "today" => {
            return Some(TimeRange {
                min_ft: Some(unix_secs_to_filetime(today_day * SECS_PER_DAY)),
                max_ft: None,
            });
        }
        "yesterday" => {
            return Some(TimeRange {
                min_ft: Some(unix_secs_to_filetime((today_day - 1) * SECS_PER_DAY)),
                max_ft: Some(unix_secs_to_filetime(today_day * SECS_PER_DAY - 1)),
            });
        }
        "thisweek" | "last7days" => {
            return Some(TimeRange {
                min_ft: Some(unix_secs_to_filetime((today_day - 7) * SECS_PER_DAY)),
                max_ft: None,
            });
        }
        "last30days" => {
            return Some(TimeRange {
                min_ft: Some(unix_secs_to_filetime((today_day - 30) * SECS_PER_DAY)),
                max_ft: None,
            });
        }
        "thismonth" => {
            let start_day = days_from_civil(year, month, 1);
            return Some(TimeRange {
                min_ft: Some(unix_secs_to_filetime(start_day * SECS_PER_DAY)),
                max_ft: None,
            });
        }
        "thisyear" => {
            let start_day = days_from_civil(year, 1, 1);
            return Some(TimeRange {
                min_ft: Some(unix_secs_to_filetime(start_day * SECS_PER_DAY)),
                max_ft: None,
            });
        }
        _ => {}
    }

    if let Some((a, b)) = s.split_once("..") {
        let min_ft = if a.is_empty() {
            None
        } else {
            parse_date_ymd(a).map(|(lo, _)| lo)
        };
        let max_ft = if b.is_empty() {
            None
        } else {
            parse_date_ymd(b).map(|(_, hi)| hi)
        };
        return Some(TimeRange { min_ft, max_ft });
    }
    if let Some(rest) = s.strip_prefix(">=") {
        return parse_date_ymd(rest).map(|(lo, _)| TimeRange {
            min_ft: Some(lo),
            max_ft: None,
        });
    }
    if let Some(rest) = s.strip_prefix('>') {
        return parse_date_ymd(rest).map(|(_, hi)| TimeRange {
            min_ft: Some(hi.saturating_add(1)),
            max_ft: None,
        });
    }
    if let Some(rest) = s.strip_prefix("<=") {
        return parse_date_ymd(rest).map(|(_, hi)| TimeRange {
            min_ft: None,
            max_ft: Some(hi),
        });
    }
    if let Some(rest) = s.strip_prefix('<') {
        return parse_date_ymd(rest).map(|(lo, _)| TimeRange {
            min_ft: None,
            max_ft: Some(lo.saturating_sub(1)),
        });
    }
    let (lo, hi) = parse_date_ymd(&s)?;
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
fn compute_child_parent_sets(index: &VolumeIndex, matchers: &[MatcherCore]) -> Vec<HashSet<u32>> {
    if matchers.is_empty() {
        return Vec::new();
    }
    let mut sets: Vec<HashSet<u32>> = matchers.iter().map(|_| HashSet::new()).collect();
    for id in 0..index.hot.len() {
        let h = index.hot[id];
        if h.is_deleted() {
            continue;
        }
        let parent = index.parents[id];
        if parent == crate::store::NO_PARENT {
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
    sets
}

/// Streams a file in chunks (capped at 32 MiB) to check if all `content:` terms appear inside it.
fn file_matches_content(path: &str, terms: &[(MatcherCore, bool)], cancel: &QueryCancelToken) -> bool {
    if cancel.is_cancelled() {
        return false;
    }
    let Ok(mut file) = File::open(path) else {
        return false;
    };
    let Ok(meta) = file.metadata() else {
        return false;
    };
    if meta.len() == 0 || meta.len() > MAX_CONTENT_SCAN_BYTES {
        return false;
    }
    let mut buf = Vec::with_capacity(meta.len().min(512 * 1024) as usize);
    if file.read_to_end(&mut buf).is_err() {
        return false;
    }
    terms.iter().all(|(m, _)| m.matches(&buf, false))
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
    let started = Instant::now();
    let prefix_len = index.sorted_prefix_len;
    let has_dirty = !index.dirty_sorted_ids.is_empty();
    let default_order =
        options.sort_col == SortColumn::Name && options.sort_order == SortOrder::Asc;

    if query.is_match_all()
        && default_order
        && !has_dirty
        && index.deleted_count == 0
        && prefix_len == index.hot.len()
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

    let child_sets = compute_child_parent_sets(index, &query.child_matchers);

    let mut main_hits: Vec<u32> = if prefix_len >= PARALLEL_THRESHOLD {
        let num_chunks = prefix_len.div_ceil(PARALLEL_CHUNK_LEN);
        let chunk_results: Vec<Vec<u32>> = (0..num_chunks)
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
                    if query.matches_entry(
                        index,
                        eid,
                        options.pinyin_enabled,
                        &child_sets,
                        &mut path_scratch,
                    ) {
                        local.push(eid);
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
            if query.matches_entry(
                index,
                eid,
                options.pinyin_enabled,
                &child_sets,
                &mut path_scratch,
            ) {
                local.push(eid);
            }
        }
        local
    };

    let mut overlay_hits = Vec::new();
    let mut path_scratch = String::new();
    if has_dirty {
        for &eid in &index.dirty_sorted_ids {
            if query.matches_entry(
                index,
                eid,
                options.pinyin_enabled,
                &child_sets,
                &mut path_scratch,
            ) {
                overlay_hits.push(eid);
            }
        }
    }
    for id in prefix_len..index.hot.len() {
        let eid = id as u32;
        if query.matches_entry(
            index,
            eid,
            options.pinyin_enabled,
            &child_sets,
            &mut path_scratch,
        ) {
            overlay_hits.push(eid);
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

    let mut hits = if overlay_hits.is_empty() {
        main_hits
    } else if default_order {
        overlay_hits.sort_unstable_by(|&a, &b| index.cmp_entries(a, b));
        let mut merged = Vec::with_capacity(main_hits.len() + overlay_hits.len());
        let (mut i, mut j) = (0, 0);
        while i < main_hits.len() && j < overlay_hits.len() {
            if index.cmp_entries(main_hits[i], overlay_hits[j]) != std::cmp::Ordering::Greater {
                merged.push(main_hits[i]);
                i += 1;
            } else {
                merged.push(overlay_hits[j]);
                j += 1;
            }
        }
        merged.extend_from_slice(&main_hits[i..]);
        merged.extend_from_slice(&overlay_hits[j..]);
        main_hits.clear();
        merged
    } else {
        main_hits.append(&mut overlay_hits);
        main_hits
    };

    // Post-filter `content:<text>` in parallel ONLY over surviving candidate files!
    if !query.content_terms.is_empty() {
        hits = hits
            .into_par_iter()
            .filter(|&id| {
                if cancel.is_cancelled() || index.hot_entry(id).is_dir() {
                    return false;
                }
                let p = index.full_path(id);
                file_matches_content(&p, &query.content_terms, cancel)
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
    }

    // Duplicate filters (`dupe:`, `sizedupe:`, `dmdupe:`).
    match query.dupe_mode {
        DupeMode::None => {}
        DupeMode::Name => {
            let mut counts: HashMap<String, u32> = HashMap::with_capacity(hits.len());
            for &id in &hits {
                *counts.entry(index.name_of(id).to_lowercase()).or_insert(0) += 1;
            }
            hits.retain(|&id| {
                counts
                    .get(&index.name_of(id).to_lowercase())
                    .copied()
                    .unwrap_or(0)
                    > 1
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

    if !default_order && hits.len() > 1 {
        sort_volume_hits(index, &mut hits, options.sort_col, options.sort_order);
    }

    let total_matches = hits.len();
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

fn sort_volume_hits(index: &VolumeIndex, hits: &mut [u32], col: SortColumn, order: SortOrder) {
    let desc = order == SortOrder::Desc;
    match col {
        SortColumn::Name => {
            hits.par_sort_unstable_by(|&a, &b| {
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
            hits.par_sort_unstable_by(|&a, &b| {
                let cmp = index.size_of(a).cmp(&index.size_of(b));
                let ordered = if desc { cmp.reverse() } else { cmp };
                ordered.then_with(|| a.cmp(&b))
            });
        }
        SortColumn::DateModified => {
            hits.par_sort_unstable_by(|&a, &b| {
                let cmp = index.mtime_of(a).cmp(&index.mtime_of(b));
                let ordered = if desc { cmp.reverse() } else { cmp };
                ordered.then_with(|| a.cmp(&b))
            });
        }
        SortColumn::DateCreated => {
            hits.par_sort_unstable_by(|&a, &b| {
                let cmp = index.ctime_of(a).cmp(&index.ctime_of(b));
                let ordered = if desc { cmp.reverse() } else { cmp };
                ordered.then_with(|| a.cmp(&b))
            });
        }
        SortColumn::Extension => {
            hits.par_sort_unstable_by(|&a, &b| {
                let ea = index.extension_of(a).to_ascii_lowercase();
                let eb = index.extension_of(b).to_ascii_lowercase();
                let cmp = ea.cmp(&eb);
                let ordered = if desc { cmp.reverse() } else { cmp };
                ordered.then_with(|| index.cmp_entries(a, b))
            });
        }
        SortColumn::Attributes => {
            hits.par_sort_unstable_by(|&a, &b| {
                let cmp = index.file_attrs_of(a).cmp(&index.file_attrs_of(b));
                let ordered = if desc { cmp.reverse() } else { cmp };
                ordered.then_with(|| index.cmp_entries(a, b))
            });
        }
        SortColumn::Path => {
            hits.par_sort_unstable_by(|&a, &b| {
                let pa = index.parent_path(a);
                let pb = index.parent_path(b);
                let cmp = pa.to_ascii_lowercase().cmp(&pb.to_ascii_lowercase());
                let ordered = if desc { cmp.reverse() } else { cmp };
                ordered.then_with(|| index.cmp_entries(a, b))
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ntfs_core::{FILE_ATTR_ARCHIVE, FILE_ATTR_DIRECTORY, FileRef, MftEntry, VolumeIdentity};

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
            entry(12, 11, "notepad.exe", false, 200_000, old, old, FILE_ATTR_ARCHIVE),
            entry(13, 11, "cmd.exe", false, 300_000, old, old, FILE_ATTR_ARCHIVE),
            entry(20, 5, "Docs", true, 0, today, today, FILE_ATTR_DIRECTORY),
            entry(25, 20, "EmptySub", true, 0, today, today, FILE_ATTR_DIRECTORY),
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
            entry(22, 20, "ÜBER_notes.txt", false, 500, today, today, FILE_ATTR_ARCHIVE),
            entry(23, 20, "Cargo.toml", false, 1200, today, today, FILE_ATTR_ARCHIVE),
            entry(24, 10, "Cargo.toml", false, 1200, old, old, FILE_ATTR_ARCHIVE),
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
        let r = search_volume(&index, &CompiledQuery::parse("child:Cargo.toml"), None, &token);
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
        let r = search_volume(&index, &CompiledQuery::parse("startwith:note endwith:.exe"), None, &token);
        assert_eq!(r.total_matches, 1);
        assert_eq!(index.name_of(r.hits[0]), "notepad.exe");

        // `len:>18`.
        let r = search_volume(&index, &CompiledQuery::parse("len:>18"), None, &token);
        assert_eq!(r.total_matches, 1);

        // `dc:today` (date created).
        let r = search_volume(&index, &CompiledQuery::parse("file: dc:today"), None, &token);
        assert_eq!(r.total_matches, 3);

        // `folder: size:>1mb` works because folder sizes are computed recursively!
        let r = search_volume(&index, &CompiledQuery::parse("folder: size:>1mb"), None, &token);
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
    }
}
