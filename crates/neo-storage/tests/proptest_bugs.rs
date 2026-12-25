//! Property-based tests for historical storage bug fixes.
//!
//! Covers:
//! - 6e7c3908: Empty remote root must be `Unavailable` across list/walk/walk_partial
//!   for both OpenList and WebDAV, while empty non-root subdirectories remain valid.
//! - 9518df10: `walk_partial` isolates failed subdirectories (including prefix-trap
//!   siblings like `a` vs `ab`), maps vanished children to `Unavailable`, fails the
//!   whole call when the walked root itself fails, and preserves OpenList's
//!   deterministic ordering + first-entry semantics for repeated names.

#[path = "fake_openlist/mod.rs"]
mod fake_openlist;
#[path = "../../webdav-client/tests/common/mod.rs"]
mod fake_webdav;

use std::collections::{BTreeMap, BTreeSet};

use neo_storage::{EntryKind, OpenListStorage, RawPath, Storage, StorageError, WebDavStorage};
use proptest::prelude::*;

fn raw(path: &str) -> RawPath {
    RawPath::new(path.as_bytes().to_vec()).unwrap()
}

fn base_path_strategy() -> impl Strategy<Value = String> {
    prop_oneof![
        Just("/".to_owned()),
        prop::collection::vec("[a-z]{1,6}", 1..=3)
            .prop_map(|parts| format!("/{}", parts.join("/"))),
    ]
}

fn dir_name_strategy() -> impl Strategy<Value = String> {
    // Include short names that frequently form prefix traps (`a` vs `ab`, `d1` vs `d10`).
    prop_oneof![
        Just("a".to_owned()),
        Just("ab".to_owned()),
        Just("d1".to_owned()),
        Just("d10".to_owned()),
        Just("mp3".to_owned()),
        Just("wav".to_owned()),
        "[a-z]{1,4}[0-9]{0,2}",
    ]
}

fn join_base(base: &str, rel: &str) -> String {
    if base == "/" {
        if rel.is_empty() {
            "/".to_owned()
        } else {
            format!("/{rel}")
        }
    } else if rel.is_empty() {
        base.to_owned()
    } else {
        format!("{base}/{rel}")
    }
}

fn make_rt() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
}

fn prop_config(cases: u32) -> ProptestConfig {
    ProptestConfig {
        cases,
        failure_persistence: None,
        ..ProptestConfig::default()
    }
}

proptest! {
    #![proptest_config(prop_config(24))]

    /// Commit 6e7c3908: Across arbitrary base paths and non-root directory layouts,
    /// an empty remote root MUST always return `StorageError::Unavailable` for
    /// `list`, `walk`, and `walk_partial`, while empty non-root subdirectories MUST
    /// succeed with empty results on BOTH OpenList and WebDAV.
    #[test]
    fn empty_remote_root_is_always_unavailable_while_empty_subdirs_are_valid(
        base in base_path_strategy(),
        subdir_names in prop::collection::btree_set(dir_name_strategy(), 1..=4),
        use_openlist in any::<bool>(),
    ) {
        let rt = make_rt();
        rt.block_on(async {
            if use_openlist {
                let server = fake_openlist::start().await;
                // 1. Empty root must fail with Unavailable on list, walk, and walk_partial.
                server.fake.put(&base, vec![]);
                let storage = OpenListStorage::new(server.client(), &base).unwrap();
                prop_assert!(matches!(
                    storage.list(&RawPath::root()).await,
                    Err(StorageError::Unavailable(_))
                ));
                prop_assert!(matches!(
                    storage.walk(&RawPath::root()).await,
                    Err(StorageError::Unavailable(_))
                ));
                prop_assert!(matches!(
                    storage.walk_partial(&RawPath::root()).await,
                    Err(StorageError::Unavailable(_))
                ));

                // 2. Populating root with empty subdirectories makes root valid AND every
                //    empty subdirectory valid with empty entries (use a fresh client so
                //    openlist-client's in-memory listing cache doesn't serve step 1's empty root).
                let dirs: Vec<_> = subdir_names.iter().map(|n| fake_openlist::dir(n)).collect();
                server.fake.put(&base, dirs);
                for name in &subdir_names {
                    server.fake.put(&join_base(&base, name), vec![]);
                }
                let storage = OpenListStorage::new(server.client(), &base).unwrap();
                let listed = storage.list(&RawPath::root()).await.unwrap();
                prop_assert_eq!(listed.len(), subdir_names.len());
                for name in &subdir_names {
                    let sub = raw(name);
                    prop_assert!(storage.list(&sub).await.unwrap().is_empty());
                    prop_assert!(storage.walk(&sub).await.unwrap().is_empty());
                    let pw = storage.walk_partial(&sub).await.unwrap();
                    prop_assert!(pw.entries.is_empty());
                    prop_assert!(pw.failed.is_empty());
                }
            } else {
                let server = fake_webdav::start().await;
                if base != "/" {
                    // Create intermediate ancestors for WebDAV fake.
                    let mut acc = String::new();
                    for seg in base.trim_matches('/').split('/') {
                        acc.push('/');
                        acc.push_str(seg);
                        server.fake.dir(&acc);
                    }
                } else {
                    server.fake.dir("");
                }
                let storage = WebDavStorage::new(server.client(), &base).unwrap();
                prop_assert!(matches!(
                    storage.list(&RawPath::root()).await,
                    Err(StorageError::Unavailable(_))
                ));
                prop_assert!(matches!(
                    storage.walk(&RawPath::root()).await,
                    Err(StorageError::Unavailable(_))
                ));
                prop_assert!(matches!(
                    storage.walk_partial(&RawPath::root()).await,
                    Err(StorageError::Unavailable(_))
                ));

                for name in &subdir_names {
                    server.fake.dir(&join_base(&base, name));
                }
                let listed = storage.list(&RawPath::root()).await.unwrap();
                prop_assert_eq!(listed.len(), subdir_names.len());
                for name in &subdir_names {
                    let sub = raw(name);
                    prop_assert!(storage.list(&sub).await.unwrap().is_empty());
                    prop_assert!(storage.walk(&sub).await.unwrap().is_empty());
                    let pw = storage.walk_partial(&sub).await.unwrap();
                    prop_assert!(pw.entries.is_empty());
                    prop_assert!(pw.failed.is_empty());
                }
            }
            Ok(())
        })?;
    }

    /// Commit 9518df10: `walk_partial` traverses every readable subtree, isolates
    /// every failed subdirectory (mapping child NotFound to Unavailable while failing
    /// the entire call if the walked directory itself fails), never leaks failed
    /// descendants, and keeps OpenList's deterministic sorted order & duplicate entries.
    #[test]
    fn walk_partial_isolates_failed_subtrees_and_preserves_openlist_order_and_duplicates(
        subdirs in prop::collection::btree_map(
            dir_name_strategy(),
            (
                prop::collection::btree_set("[a-z]{1,4}\\.mp3", 1..=3),
                prop_oneof![Just(0u8), Just(1u8), Just(2u8)], // 0=ok, 1=403/500, 2=vanished(NotFound)
            ),
            2..=5,
        ),
        top_dup_sizes in (1u64..100, 101u64..200),
        fail_root in any::<bool>(),
        use_openlist in any::<bool>(),
    ) {
        let rt = make_rt();
        rt.block_on(async {
            if use_openlist {
                let server = fake_openlist::start().await;
                server.fake.put("/media", vec![fake_openlist::dir("RJ01")]);
                let mut work_entries: Vec<_> = subdirs.keys().map(|d| fake_openlist::dir(d)).collect();
                // Repeated filename at top level: OpenList must keep both in original order
                // so the scanner's first-entry-wins logic sees the first size first.
                work_entries.push(fake_openlist::file("dup.mp3", top_dup_sizes.0));
                work_entries.push(fake_openlist::file("dup.mp3", top_dup_sizes.1));
                server.fake.put("/media/RJ01", work_entries);

                let mut expected_failed = BTreeSet::new();
                let mut expected_readable_files = BTreeSet::new();
                for (dir_name, (files, fault_kind)) in &subdirs {
                    let full_dir = format!("/media/RJ01/{dir_name}");
                    if *fault_kind == 0 {
                        let entries: Vec<_> = files
                            .iter()
                            .map(|f| fake_openlist::file(f, 16))
                            .collect();
                        server.fake.put(&full_dir, entries);
                        for f in files {
                            expected_readable_files.insert(format!("{dir_name}/{f}"));
                        }
                    } else if *fault_kind == 1 {
                        // Upstream 500 error (retried by openlist-client up to 3 times).
                        for _ in 0..5 {
                            server.fake.fault(
                                "list",
                                &full_dir,
                                fake_openlist::Fault::Status(502, None),
                            );
                        }
                        expected_failed.insert(dir_name.clone());
                    } else {
                        // Child vanished mid-walk: must become Unavailable in `failed`.
                        server.fake.fault(
                            "list",
                            &full_dir,
                            fake_openlist::Fault::Code(500, "failed get objs: object not found"),
                        );
                        expected_failed.insert(dir_name.clone());
                    }
                }
                if fail_root {
                    server.fake.fault(
                        "list",
                        "/media/RJ01",
                        fake_openlist::Fault::Code(500, "failed get objs: object not found"),
                    );
                }

                let mut cfg = server.config();
                cfg.list_concurrency = 3;
                let storage = OpenListStorage::new(
                    openlist_client::Client::new(cfg).unwrap(),
                    "/media",
                )
                .unwrap();

                let result = storage.walk_partial(&raw("RJ01")).await;
                if fail_root {
                    prop_assert_eq!(result, Err(StorageError::NotFound));
                    return Ok(());
                }
                let walk = result.unwrap();

                // Entries and failures are sorted deterministically by path.
                prop_assert!(walk.entries.windows(2).all(|w| w[0].path <= w[1].path));
                prop_assert!(walk.failed.windows(2).all(|w| w[0].0 <= w[1].0));

                // Duplicate top-level file keeps both entries in original order (first entry first).
                let dup_sizes: Vec<Option<u64>> = walk
                    .entries
                    .iter()
                    .filter(|e| e.path.as_bytes() == b"dup.mp3")
                    .map(|e| e.entry.size)
                    .collect();
                prop_assert_eq!(dup_sizes, vec![Some(top_dup_sizes.0), Some(top_dup_sizes.1)]);

                // Exact failed directory set, and vanished children never report NotFound.
                let actual_failed: BTreeSet<String> = walk
                    .failed
                    .iter()
                    .map(|(p, err)| {
                        assert!(!matches!(err, StorageError::NotFound), "child error must not be NotFound");
                        p.to_string_lossy()
                    })
                    .collect();
                prop_assert_eq!(actual_failed, expected_failed.clone());

                // Readable files match exactly, and NO file under a failed subdir appears.
                let actual_files: BTreeSet<String> = walk
                    .entries
                    .iter()
                    .filter(|e| e.entry.kind == EntryKind::File && e.path.as_bytes() != b"dup.mp3")
                    .map(|e| e.path.to_string_lossy())
                    .collect();
                prop_assert_eq!(actual_files, expected_readable_files);
            } else {
                let server = fake_webdav::start().await;
                server.fake.dir("/media");
                server.fake.dir("/media/RJ01");

                let mut expected_failed = BTreeSet::new();
                let mut expected_readable_files = BTreeSet::new();
                let mut entries_by_dir: BTreeMap<String, Vec<String>> = BTreeMap::new();
                for (dir_name, (files, fault_kind)) in &subdirs {
                    let full_dir = format!("/media/RJ01/{dir_name}");
                    server.fake.dir(&full_dir);
                    for f in files {
                        server.fake.file(&format!("{full_dir}/{f}"), b"audio");
                        entries_by_dir.entry(dir_name.clone()).or_default().push(f.clone());
                    }
                    if *fault_kind == 0 {
                        for f in files {
                            expected_readable_files.insert(format!("{dir_name}/{f}"));
                        }
                    } else if *fault_kind == 1 {
                        server.fake.fault(
                            &full_dir,
                            fake_webdav::Fault::Status {
                                status: 403,
                                times: 1,
                                retry_after: None,
                            },
                        );
                        expected_failed.insert(dir_name.clone());
                    } else {
                        server.fake.fault(
                            &full_dir,
                            fake_webdav::Fault::Status {
                                status: 404,
                                times: 1,
                                retry_after: None,
                            },
                        );
                        expected_failed.insert(dir_name.clone());
                    }
                }
                if fail_root {
                    server.fake.fault(
                        "/media/RJ01",
                        fake_webdav::Fault::Status {
                            status: 403,
                            times: 1,
                            retry_after: None,
                        },
                    );
                }

                let storage = WebDavStorage::new(server.client(), "/media").unwrap();
                let result = storage.walk_partial(&raw("RJ01")).await;
                if fail_root {
                    prop_assert!(result.is_err());
                    return Ok(());
                }
                let walk = result.unwrap();

                let actual_failed: BTreeSet<String> = walk
                    .failed
                    .iter()
                    .map(|(p, err)| {
                        assert!(!matches!(err, StorageError::NotFound), "child error must not be NotFound");
                        p.to_string_lossy()
                    })
                    .collect();
                prop_assert_eq!(actual_failed, expected_failed);

                let actual_files: BTreeSet<String> = walk
                    .entries
                    .iter()
                    .filter(|e| e.entry.kind == EntryKind::File)
                    .map(|e| e.path.to_string_lossy())
                    .collect();
                prop_assert_eq!(actual_files, expected_readable_files);
            }
            Ok(())
        })?;
    }
}
