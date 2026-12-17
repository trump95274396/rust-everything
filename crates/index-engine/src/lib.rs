pub mod arena;
pub mod engine;
pub mod error;
pub mod folder_watch;
pub mod pinyin;
pub mod query;
pub mod snapshot;
pub mod store;
pub mod time_util;

pub use arena::{NameArena, NameLoc};
pub use engine::{
    ExclusionRules, GlobalEntryId, IndexHandle, MultiSearchIds, MultiSearchResult,
    MultiVolumeEngine, SearchRow, VolumeStatus,
};
pub use error::{EngineError, Result};
pub use folder_watch::{FolderChange, scan_directory_tree};
#[cfg(windows)]
pub use folder_watch::watch_directory_changes;
pub use pinyin::matches_pinyin;
pub use query::{
    CompiledQuery, QueryCancelToken, QueryCoordinator, SearchOptions, SearchResult, SortColumn,
    SortOrder, search_volume, search_volume_with_options,
};
pub use snapshot::{SnapshotIoStats, load_snapshot, save_snapshot};
pub use store::{
    ApplyUsnStats, HotEntry, IndexMemoryStats, NO_PARENT, VolumeIndex, cmp_name_ci,
    has_cased_unicode,
};
pub use time_util::{format_filetime, now_filetime, system_time_to_filetime};
