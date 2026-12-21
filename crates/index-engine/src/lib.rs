pub mod arena;
pub mod config;
pub mod efu;
pub mod engine;
pub mod error;
pub mod folder_watch;
pub mod pinyin;
pub mod query;
pub mod snapshot;
pub mod store;
pub mod time_util;
pub mod util;

pub use arena::{NameArena, NameLoc};
pub use config::{AppConfig, Bookmark};
pub use efu::{
    ExportFormat, ExportRow, StreamExporter, export_csv, export_efu, export_txt, import_efu,
};
pub use engine::{
    EntryRenderView, ExclusionRules, GlobalEntryId, IndexHandle, MultiSearchIds, MultiSearchResult,
    MultiVolumeEngine, SearchRow, VolumeStatus,
};
pub use error::{EngineError, Result};
#[cfg(windows)]
pub use folder_watch::watch_directory_changes;
pub use folder_watch::{FolderChange, folder_volume_guid, scan_directory_tree};
pub use pinyin::{
    compute_needle_masks, compute_pinyin_mask, matches_pinyin, pinyin_mask_may_match,
};
pub use query::{
    BuiltInFilter, CompiledQuery, ContentIoPolicy, DupeMode, MatchFlags, QueryCancelToken,
    QueryCoordinator, QuerySpec, SearchOptions, SearchResult, SortColumn, SortOrder, search_volume,
    search_volume_with_options,
};
pub use snapshot::{
    PreparedSnapshot, SnapshotIoStats, load_snapshot, prepare_snapshot, prepare_snapshot_clean,
    save_snapshot, write_prepared_snapshot,
};
pub use store::{
    ApplyUsnStats, HotEntry, IndexMemoryStats, NO_PARENT, SparsePinyinMasks, VolumeIndex,
    cmp_name_ci, format_attributes, has_cased_unicode,
};
pub use time_util::{
    format_filetime, local_utc_offset_secs, now_filetime, system_time_to_filetime,
};
pub use util::{
    atomic_replace_file, atomic_write_file, escape_ini_val, format_size, strip_verbatim_prefix,
    unescape_ini_val,
};
