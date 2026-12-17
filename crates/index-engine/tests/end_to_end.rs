use index_engine::{
    CompiledQuery, IndexHandle, QueryCancelToken, VolumeIndex, load_snapshot, save_snapshot,
    search_volume,
};
use ntfs_core::{
    FILE_ATTR_ARCHIVE, FILE_ATTR_DIRECTORY, FileRef, MFT_RECORD_ROOT, MftEntry, UsnChange,
    UsnJournalInfo, VolumeIdentity,
};

#[test]
fn test_parallel_search_matches_serial_order_and_survives_usn_mutations_and_snapshot() {
    // 80,000 entries (> PARALLEL_THRESHOLD = 65_536) to exercise the parallel Rayon path thoroughly.
    let mut entries = Vec::with_capacity(80_010);
    entries.push(MftEntry {
        file_ref: FileRef::new(MFT_RECORD_ROOT, 5),
        parent_ref: FileRef::new(MFT_RECORD_ROOT, 5),
        name: ".".into(),
        is_dir: true,
        file_attributes: FILE_ATTR_DIRECTORY,
        size: 0,
        mtime: 10,
        ctime: 10,
    });
    entries.push(MftEntry {
        file_ref: FileRef::new(100, 1),
        parent_ref: FileRef::new(MFT_RECORD_ROOT, 5),
        name: "AlphaDir".into(),
        is_dir: true,
        file_attributes: FILE_ATTR_DIRECTORY,
        size: 0,
        mtime: 10,
        ctime: 10,
    });
    entries.push(MftEntry {
        file_ref: FileRef::new(101, 1),
        parent_ref: FileRef::new(MFT_RECORD_ROOT, 5),
        name: "BetaDir".into(),
        is_dir: true,
        file_attributes: FILE_ATTR_DIRECTORY,
        size: 0,
        mtime: 10,
        ctime: 10,
    });

    for i in 0..80_000u64 {
        let parent = if i % 2 == 0 { 100 } else { 101 };
        let name = if i == 42_424 {
            "核心架构_RustEverything.rs".to_string()
        } else {
            format!("item_{:06}.{}", i, if i % 5 == 0 { "rs" } else { "dat" })
        };
        entries.push(MftEntry {
            file_ref: FileRef::new(1000 + i, 1),
            parent_ref: FileRef::new(parent, 1),
            name,
            is_dir: false,
            file_attributes: FILE_ATTR_ARCHIVE,
            size: i * 16,
            mtime: 1000 + i as i64,
            ctime: 1000,
        });
    }

    let id = VolumeIdentity {
        mount_point: "E:".into(),
        device_path: r"\\.\E:".into(),
        volume_guid: r"\\?\Volume{E2E-TEST}\".into(),
        label: "E2E".into(),
        serial_number: 0xABCD,
    };
    let anchor = Some(UsnJournalInfo {
        usn_journal_id: 777,
        first_usn: 0,
        next_usn: 10_000,
        lowest_valid_usn: 0,
        max_usn: i64::MAX,
    });

    let index = VolumeIndex::from_mft_entries(id, anchor, entries, 0).unwrap();
    let handle = IndexHandle::new(index);

    // Parallel search on >65k entries.
    let res = handle.search("核心架构 everything", None);
    assert_eq!(res.total_matches, 1);
    handle.read(|idx| {
        assert_eq!(
            idx.full_path(res.hits[0]),
            r"E:\AlphaDir\核心架构_RustEverything.rs"
        );
    });

    // Verify all 16,001 `.rs` hits (16,000 from `i % 5 == 0` + `i == 42_424`) come back in strictly sorted order.
    let rs_res = handle.search("ext:rs", None);
    assert_eq!(rs_res.total_matches, 16_001);
    handle.read(|idx| {
        for win in rs_res.hits.windows(2) {
            assert!(idx.cmp_entries(win[0], win[1]).is_le());
        }
    });

    // Live USN mutations: rename directory AlphaDir -> GammaDir, create new file, delete old file.
    let (stats, _) = handle
        .apply_usn_changes(
            &[
                UsnChange::Rename {
                    file_ref: FileRef::new(100, 1),
                    old_parent_ref: Some(FileRef::new(MFT_RECORD_ROOT, 5)),
                    old_name: Some("AlphaDir".into()),
                    new_parent_ref: FileRef::new(MFT_RECORD_ROOT, 5),
                    new_name: "GammaDir".into(),
                    is_dir: true,
                    file_attributes: FILE_ATTR_DIRECTORY,
                    timestamp: 99_999,
                },
                UsnChange::Create {
                    file_ref: FileRef::new(900_000, 1),
                    parent_ref: FileRef::new(100, 1),
                    name: "aaa_top_sorted.rs".into(),
                    is_dir: false,
                    file_attributes: FILE_ATTR_ARCHIVE,
                    timestamp: 99_999,
                },
                UsnChange::Delete {
                    file_ref: FileRef::new(1000, 1),
                    parent_ref: FileRef::new(100, 1),
                    name: "item_000000.rs".into(),
                },
            ],
            Some(10_500),
        )
        .unwrap();
    assert_eq!(stats.renamed, 1);
    assert_eq!(stats.created, 1);
    assert_eq!(stats.deleted, 1);

    // Search immediately reflects O(1) renamed parent path AND sorted merge of tail create!
    let moved = handle.search("GammaDir/核心架构", None);
    assert_eq!(moved.total_matches, 1);
    handle.read(|idx| {
        assert_eq!(
            idx.full_path(moved.hits[0]),
            r"E:\GammaDir\核心架构_RustEverything.rs"
        );
    });

    let after_rs = handle.search("ext:rs", Some(5));
    assert_eq!(after_rs.total_matches, 16_001);
    handle.read(|idx| {
        assert_eq!(idx.name_of(after_rs.hits[0]), "aaa_top_sorted.rs");
    });

    // Persist snapshot & reload cleanly.
    let db = std::env::temp_dir().join("rust-everything-e2e-80k.db");
    handle.write(|idx| save_snapshot(idx, &db)).unwrap();
    let (loaded, _) = load_snapshot(&db).unwrap();
    let _ = std::fs::remove_file(&db);

    assert_eq!(loaded.last_usn(), Some(10_500));
    let check = search_volume(
        &loaded,
        &CompiledQuery::parse("aaa_top_sorted"),
        None,
        &QueryCancelToken::never(),
    );
    assert_eq!(check.total_matches, 1);
    assert_eq!(
        loaded.full_path(check.hits[0]),
        r"E:\GammaDir\aaa_top_sorted.rs"
    );
}

#[test]
fn test_multi_volume_cross_drive_dupe_pinyin_and_exclusions() {
    use index_engine::{ExclusionRules, MultiVolumeEngine, SearchOptions, SortColumn, SortOrder};

    let engine = MultiVolumeEngine::new();
    let mk_vol = |drive: &str, guid: &str, extra_name: &str| {
        VolumeIndex::from_mft_entries(
            VolumeIdentity {
                mount_point: drive.into(),
                device_path: format!(r"\\.\{drive}"),
                volume_guid: guid.into(),
                label: drive.into(),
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
                    name: "node_modules".into(),
                    is_dir: true,
                    file_attributes: FILE_ATTR_DIRECTORY,
                    size: 0,
                    mtime: 100,
                    ctime: 100,
                },
                MftEntry {
                    file_ref: FileRef::new(11, 1),
                    parent_ref: FileRef::new(10, 1),
                    name: "ignored.js".into(),
                    is_dir: false,
                    file_attributes: FILE_ATTR_ARCHIVE,
                    size: 10,
                    mtime: 100,
                    ctime: 100,
                },
                MftEntry {
                    file_ref: FileRef::new(20, 1),
                    parent_ref: FileRef::new(5, 5),
                    name: "shared_config.toml".into(),
                    is_dir: false,
                    file_attributes: FILE_ATTR_ARCHIVE,
                    size: if drive == "C:" { 500 } else { 1500 },
                    mtime: 200,
                    ctime: 200,
                },
                MftEntry {
                    file_ref: FileRef::new(21, 1),
                    parent_ref: FileRef::new(5, 5),
                    name: extra_name.into(),
                    is_dir: false,
                    file_attributes: FILE_ATTR_ARCHIVE,
                    size: 2048,
                    mtime: 300,
                    ctime: 300,
                },
            ],
            0,
        )
        .unwrap()
    };

    engine.upsert_volume(mk_vol("C:", "guid-c", "财务报表_2026.xlsx"));
    engine.upsert_volume(mk_vol("D:", "guid-d", "技术架构.md"));
    engine.set_exclusions(ExclusionRules {
        excluded_path_fragments: vec![r"\node_modules\".into()],
    });

    // Exclusion omits files under node_modules.
    let excl_res = engine.search_rows("ignored.js", SearchOptions::default());
    assert_eq!(excl_res.total_matches, 0);

    // Cross-volume `dupe:` catches `shared_config.toml` across C: and D:, sorted by Size Desc.
    let dupe_res = engine.search_rows(
        "dupe:",
        SearchOptions {
            sort_col: SortColumn::Size,
            sort_order: SortOrder::Desc,
            ..Default::default()
        },
    );
    assert_eq!(dupe_res.total_matches, 2);
    assert_eq!(dupe_res.rows[0].full_path, r"D:\shared_config.toml");
    assert_eq!(dupe_res.rows[1].full_path, r"C:\shared_config.toml");

    // Pinyin across multiple drives (`cwbb` -> `财务报表_2026.xlsx`, `jsjg` -> `技术架构.md`).
    let py_res = engine.search_rows(
        "cwbb | jsjg",
        SearchOptions {
            pinyin_enabled: true,
            ..Default::default()
        },
    );
    assert_eq!(py_res.total_matches, 2);
}
