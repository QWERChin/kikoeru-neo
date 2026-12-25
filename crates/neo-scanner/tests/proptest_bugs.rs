//! Property-based tests for historical scanner and metadata bug fixes.
//!
//! Covers:
//! - 6e7c3908 (+ f8df423a): Empty remote root returns `ScanError::Unavailable` and
//!   preserves all existing works, locations, and tracks on both OpenList & WebDAV.
//! - d25d2251: Deterministic HvdbProvider request spacing & retry timing under
//!   Tokio paused clock across arbitrary spacing, retries, backoff, and RJ/non-RJ codes.
//! - 9518df10: Partial walks sync readable siblings (including prefix-trap siblings)
//!   while leaving failed subtrees untouched and deferring cross-root progress matching.
//! - 23791296: Partial walks write an empty-string marker (not NULL) when no re-probe
//!   is pending, preventing infinite re-queuing of unchanged failed probes.
//! - d06ee58a: Partial walks preserve a pending NULL re-probe across source migrations
//!   so recovered subtrees are still probed once readable.
//! - a0abcde5: Both `mark_location_missing` and `roots::remove_stored` clear `listed_at`
//!   (not just `listing_hash`), preventing premature cross-root progress binding when a
//!   restored location fails to list.

#[path = "../../neo-storage/tests/fake_openlist/mod.rs"]
mod fake_openlist;
#[path = "../../webdav-client/tests/common/mod.rs"]
mod fake_webdav;

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Mutex,
    time::Duration,
};

use neo_db::{legacy_state, roots, testing};
use neo_scanner::{
    NoObserver, Observer, Root, ScanError,
    metadata::{HvdbConfig, HvdbProvider, MetadataError},
    scan_root,
};
use neo_storage::{OpenListStorage, WebDavStorage};
use proptest::prelude::*;
use tokio::time::Instant;

const NOW: i64 = 1_800_000_000_000;

#[derive(Default)]
struct Probes(Mutex<Vec<i64>>);

impl Observer for Probes {
    fn probe(&self, ids: &[i64]) {
        self.0.lock().unwrap().extend_from_slice(ids);
    }
}

fn make_rt() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
}

#[derive(Debug, Clone)]
enum ScanOp {
    /// Scan root A with a bitmask of failing subdirs (bit 0 = "d1", bit 1 = "d10", bit 2 = "d2")
    /// and a `skip_unchanged` flag.
    ScanA { fail_mask: u8, skip_unchanged: bool },
    /// Modify the file size in a specific subdir (0="d1", 1="d10", 2="d2") on root A.
    ModifyFile { dir_idx: usize, extra_bytes: usize },
    /// Simulate source migration via `roots::update_stored(..., location_changed = true)`.
    MigrateSourceA,
    /// Work temporarily vanishes from root A, is scanned as missing, then returns with a fault.
    VanishAndRestoreViaScan,
    /// Stored root A is removed and re-added before a failed listing.
    RemoveAndReaddRootA,
    /// Scan root B (which also holds `RJ123456/d1/track.mp3`), triggering imported progress matching.
    ScanB,
}

fn scan_op_strategy() -> impl Strategy<Value = ScanOp> {
    prop_oneof![
        // Bias toward partial and full scans to exercise all state transitions.
        4 => (0u8..8u8, any::<bool>()).prop_map(|(fail_mask, skip_unchanged)| ScanOp::ScanA {
            fail_mask,
            skip_unchanged,
        }),
        2 => (0usize..3usize, 1usize..20usize).prop_map(|(dir_idx, extra_bytes)| ScanOp::ModifyFile {
            dir_idx,
            extra_bytes,
        }),
        2 => Just(ScanOp::MigrateSourceA),
        2 => Just(ScanOp::VanishAndRestoreViaScan),
        2 => Just(ScanOp::RemoveAndReaddRootA),
        2 => Just(ScanOp::ScanB),
    ]
}

fn work_code_strategy() -> impl Strategy<Value = (String, bool)> {
    prop_oneof![
        (100_000u32..9_999_999u32).prop_map(|n| (format!("RJ{n:08}"), true)),
        (100_000u32..999_999u32).prop_map(|n| (format!("BJ{n:06}"), false)),
        (100_000u32..999_999u32).prop_map(|n| (format!("VJ{n:06}"), false)),
        Just(("NOT_A_CODE".to_owned(), false)),
    ]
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

    /// Commit 6e7c3908 (+ f8df423a): Scanning a remote root that suddenly returns an
    /// empty listing MUST fail with `ScanError::Unavailable` and leave every existing
    /// work, location, and track intact (`missing_at IS NULL`).
    #[test]
    fn empty_remote_root_preserves_all_existing_works_and_tracks(
        work_nums in prop::collection::btree_set(100_000u32..999_999u32, 1..=5),
        tracks_per_work in 1usize..=3usize,
        use_openlist in any::<bool>(),
    ) {
        let rt = make_rt();
        rt.block_on(async {
            let test_db = testing::open().await;
            let db = &test_db.db;
            roots::sync(db, &[("remote", "Remote")]).await.unwrap();
            let order = ["remote".to_owned()];

            let codes: Vec<String> = work_nums.iter().map(|n| format!("RJ{n:06}")).collect();
            let expected_tracks = (codes.len() * tracks_per_work) as i64;

            if use_openlist {
                let server = fake_openlist::start().await;
                let root_dirs: Vec<_> = codes.iter().map(|c| fake_openlist::dir(c)).collect();
                server.fake.put("/media", root_dirs);
                for code in &codes {
                    let files: Vec<_> = (0..tracks_per_work)
                        .map(|i| fake_openlist::file(&format!("{i:02}.mp3"), 128 + i as u64))
                        .collect();
                    server.fake.put(&format!("/media/{code}"), files);
                }
                let client = server.client();
                let storage = OpenListStorage::new(client.clone(), "/media").unwrap();
                let root = Root {
                    id: "remote",
                    storage: &storage,
                    probe_after_scan: false,
                    skip_unchanged: false,
                };
                let first = scan_root(db, &root, &order, &NoObserver, NOW).await.unwrap();
                prop_assert_eq!(first.works_new, codes.len() as u64);
                prop_assert_eq!(first.tracks_new, expected_tracks as u64);

                // Root suddenly becomes empty (e.g. unmounted cloud share returning empty dir).
                server.fake.put("/media", vec![]);
                client.invalidate_listing("/media");
                let second = scan_root(db, &root, &order, &NoObserver, NOW + 1).await;
                prop_assert!(matches!(second, Err(ScanError::Unavailable(_))));
            } else {
                let server = fake_webdav::start().await;
                server.fake.dir("/media");
                for code in &codes {
                    server.fake.dir(&format!("/media/{code}"));
                    for i in 0..tracks_per_work {
                        server.fake.file(&format!("/media/{code}/{i:02}.mp3"), b"audio-bytes");
                    }
                }
                let storage = WebDavStorage::new(server.client(), "/media").unwrap();
                let root = Root {
                    id: "remote",
                    storage: &storage,
                    probe_after_scan: false,
                    skip_unchanged: false,
                };
                let first = scan_root(db, &root, &order, &NoObserver, NOW).await.unwrap();
                prop_assert_eq!(first.works_new, codes.len() as u64);
                prop_assert_eq!(first.tracks_new, expected_tracks as u64);

                // Clear all child entries so the WebDAV root itself lists empty.
                for code in &codes {
                    server.fake.remove(&format!("/media/{code}"));
                }
                let second = scan_root(db, &root, &order, &NoObserver, NOW + 1).await;
                prop_assert!(matches!(second, Err(ScanError::Unavailable(_))));
            }

            let present_works: i64 =
                testing::value(db, "SELECT COUNT(*) FROM works WHERE missing_at IS NULL").await;
            let present_locs: i64 = testing::value(
                db,
                "SELECT COUNT(*) FROM work_locations WHERE missing_at IS NULL",
            )
            .await;
            let present_tracks: i64 =
                testing::value(db, "SELECT COUNT(*) FROM tracks WHERE missing_at IS NULL").await;
            prop_assert_eq!(present_works, codes.len() as i64);
            prop_assert_eq!(present_locs, codes.len() as i64);
            prop_assert_eq!(present_tracks, expected_tracks);
            Ok(())
        })?;
    }

    /// Commit d25d2251: Under Tokio paused time with immediate pre-network failures,
    /// `HvdbProvider` enforces exact spacing and exponential backoff across arbitrary
    /// parameters and mixed RJ / non-RJ sequences, with zero time spent on non-RJ codes.
    #[test]
    fn hvdb_request_spacing_and_retry_timing_is_exact(
        spacing_ms in 10u64..=400u64,
        retries in 0u32..=3u32,
        backoff_ms in 0u64..=150u64,
        codes in prop::collection::vec(work_code_strategy(), 1..=5),
    ) {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .start_paused(true)
            .build()
            .unwrap();
        rt.block_on(async {
            let spacing = Duration::from_millis(spacing_ms);
            let backoff = Duration::from_millis(backoff_ms);
            let hvdb = HvdbProvider::new(HvdbConfig {
                base: "ftp://hvdb.invalid/".parse().unwrap(),
                spacing,
                retries,
                backoff,
                wait_budget: Duration::from_secs(3600),
                ..HvdbConfig::default()
            })
            .unwrap();

            let start = Instant::now();
            // Independent exact time model of HvdbProvider::pace + HvdbProvider::get:
            let mut model_now = Duration::ZERO;
            let mut last_attempt: Option<Duration> = None;

            for (code, is_rj) in &codes {
                let res = hvdb.voice_actors(code).await;
                if !is_rj {
                    prop_assert!(res.unwrap().is_empty());
                } else {
                    prop_assert!(matches!(res, Err(MetadataError::Unavailable(_))));
                    let mut delay = backoff;
                    for attempt in 0..=retries {
                        if let Some(prev) = last_attempt {
                            model_now = model_now.max(prev + spacing);
                        }
                        last_attempt = Some(model_now);
                        if attempt < retries {
                            model_now += delay;
                            delay *= 2;
                        }
                    }
                }
                prop_assert_eq!(start.elapsed(), model_now);
            }
            Ok(())
        })?;
    }

    /// Commits 9518df10, 23791296, d06ee58a, and a0abcde5:
    /// Model-based stateful property test over arbitrary sequences of full scans,
    /// partial scans (including prefix-trap sibling subtrees `d1` vs `d10`), file
    /// mutations, source migrations, missing-location scans, stored-root removals,
    /// and cross-root scans with pending imported progress.
    #[test]
    fn partial_walk_reprobe_and_missing_location_invariants_hold_for_all_sequences(
        ops in prop::collection::vec(scan_op_strategy(), 3..=8),
    ) {
        let rt = make_rt();
        rt.block_on(async {
            // Three sibling subtrees where "d1" is a string prefix of "d10" (prefix-trap test!).
            const DIRS: [&str; 3] = ["d1", "d10", "d2"];
            let server = fake_webdav::start().await;
            let mut base_idx = 0usize;
            let base_for = |idx: usize| format!("/a{idx}");

            // Set up root A and root B with the same work RJ123456 (plus a sentinel work
            // RJ999999 so removing RJ123456 never makes root A empty).
            let mut file_sizes = [10usize, 12usize, 14usize];
            let populate_a = |base: &str, sizes: &[usize; 3]| {
                server.fake.dir(base);
                server.fake.dir(&format!("{base}/RJ999999"));
                server.fake.dir(&format!("{base}/RJ123456"));
                for (i, d) in DIRS.iter().enumerate() {
                    server.fake.dir(&format!("{base}/RJ123456/{d}"));
                    server.fake.file(
                        &format!("{base}/RJ123456/{d}/track.mp3"),
                        &vec![b'x'; sizes[i]],
                    );
                }
            };
            populate_a(&base_for(base_idx), &file_sizes);

            server.fake.dir("/b");
            server.fake.dir("/b/RJ123456");
            server.fake.dir("/b/RJ123456/d1");
            server.fake.file("/b/RJ123456/d1/track.mp3", &[b'y'; 999]);

            let test_db = testing::open().await;
            let db = &test_db.db;
            roots::sync(db, &[("a", "Root A"), ("b", "Root B")])
                .await
                .unwrap();
            let mut stored_a = roots::StoredRoot {
                id: "a".into(),
                display_name: "Root A".into(),
                kind: "webdav".into(),
                settings: serde_json::json!({"url": server.url(), "base_path": base_for(base_idx)})
                    .to_string(),
            };
            assert!(roots::insert_stored(db, &stored_a, NOW).await.unwrap());

            let order = ["a".to_owned(), "b".to_owned()];
            let probes = Probes::default();

            // Initial complete scan of root A establishes tracks with failed/empty probes.
            let storage_a0 = WebDavStorage::new(server.client(), &base_for(base_idx)).unwrap();
            let first = scan_root(
                db,
                &Root {
                    id: "a",
                    storage: &storage_a0,
                    probe_after_scan: true,
                    skip_unchanged: false,
                },
                &order,
                &probes,
                NOW,
            )
            .await
            .unwrap();
            prop_assert_eq!((first.works_new, first.tracks_new, first.works_failed), (2, 3, 0));

            let work_id: i64 =
                testing::value(db, "SELECT id FROM works WHERE code = 'RJ123456'").await;
            let loc_a_id: i64 = testing::value(
                db,
                &format!(
                    "SELECT id FROM work_locations WHERE work_id = {work_id} AND root_id = 'a'"
                ),
            )
            .await;

            // Attach pending imported progress matching `d1/track.mp3` so we can verify
            // cross-root matching is deferred whenever root A lacks a complete listing.
            testing::exec(
                db,
                "INSERT INTO users (name, is_admin, created_at) VALUES ('synthetic', FALSE, 0)",
            )
            .await;
            {
                let mut tx = db.begin().await.unwrap();
                legacy_state::put(
                    &mut tx,
                    &legacy_state::State {
                        user_id: 1,
                        code: "RJ123456".into(),
                        favorite_at: None,
                        review: None,
                        progress: Some(legacy_state::Progress {
                            updated_at: NOW,
                            position_ms: 1_000,
                            finished_at: None,
                            pending: Some((
                                r#"{"item":{"title":"track.mp3","subtitle":"d1"},"seconds":1}"#
                                    .into(),
                                None,
                                "pending".into(),
                            )),
                        }),
                    },
                )
                .await
                .unwrap();
                legacy_state::claim(&mut tx, work_id, "RJ123456")
                    .await
                    .unwrap();
                tx.commit().await.unwrap();
            }

            // Reference model state for location A:
            // - `reprobe_pending`: whether `listing_hash IS NULL` (re-probe on next walk)
            // - `has_complete_listing`: whether `listed_at IS NOT NULL`
            // - `db_sizes`: last synced size of each dir's track in DB
            let mut reprobe_pending = false;
            let mut has_complete_listing = true;
            let mut db_sizes = file_sizes;
            let mut now = NOW + 1;

            for op in ops {
                now += 1;
                probes.0.lock().unwrap().clear();

                match op {
                    ScanOp::ModifyFile { dir_idx, extra_bytes } => {
                        file_sizes[dir_idx] += extra_bytes;
                        let base = base_for(base_idx);
                        server.fake.file(
                            &format!("{base}/RJ123456/{}/track.mp3", DIRS[dir_idx]),
                            &vec![b'z'; file_sizes[dir_idx]],
                        );
                    }
                    ScanOp::MigrateSourceA => {
                        base_idx += 1;
                        let new_base = base_for(base_idx);
                        populate_a(&new_base, &file_sizes);
                        stored_a.settings =
                            serde_json::json!({"url": server.url(), "base_path": new_base})
                                .to_string();
                        assert!(
                            roots::update_stored(db, &stored_a, true, now)
                                .await
                                .unwrap()
                        );
                        // INV-B3-CE: relocating a stored root MUST clear both
                        // listing_hash and listed_at so another root's scan
                        // defers pending imported progress until re-listed.
                        let rows: Vec<(Option<String>, Option<i64>)> = testing::rows(
                            db,
                            &format!(
                                "SELECT listing_hash, listed_at FROM work_locations WHERE id = {loc_a_id}"
                            ),
                        )
                        .await;
                        let (hash, listed_at) = rows[0].clone();
                        prop_assert_eq!(hash, None);
                        prop_assert_eq!(listed_at, None);
                        reprobe_pending = true;
                        has_complete_listing = false;
                    }
                    ScanOp::VanishAndRestoreViaScan => {
                        let base = base_for(base_idx);
                        server.fake.remove(&format!("{base}/RJ123456"));
                        let storage = WebDavStorage::new(server.client(), &base).unwrap();
                        let res = scan_root(
                            db,
                            &Root {
                                id: "a",
                                storage: &storage,
                                probe_after_scan: true,
                                skip_unchanged: false,
                            },
                            &order,
                            &probes,
                            now,
                        )
                        .await
                        .unwrap();
                        prop_assert_eq!(res.locations_missing, 1);
                        // Commit a0abcde5: going missing MUST clear BOTH listing_hash AND listed_at.
                        let rows: Vec<(Option<String>, Option<i64>)> = testing::rows(
                            db,
                            &format!("SELECT listing_hash, listed_at FROM work_locations WHERE id = {loc_a_id}"),
                        )
                        .await;
                        let (hash, listed_at) = rows[0].clone();
                        prop_assert_eq!(hash, None);
                        prop_assert_eq!(listed_at, None);

                        // Restore the directory on the server, but inject a top-level 403 fault
                        // so recovery restores the location row without listing its tracks yet!
                        populate_a(&base, &file_sizes);
                        server.fake.fault(
                            &format!("{base}/RJ123456"),
                            fake_webdav::Fault::Status {
                                status: 403,
                                times: 1,
                                retry_after: None,
                            },
                        );
                        now += 1;
                        let restored = scan_root(
                            db,
                            &Root {
                                id: "a",
                                storage: &storage,
                                probe_after_scan: true,
                                skip_unchanged: false,
                            },
                            &order,
                            &probes,
                            now,
                        )
                        .await
                        .unwrap();
                        prop_assert_eq!(restored.locations_restored, 1);
                        prop_assert_eq!(restored.works_failed, 1);
                        reprobe_pending = true;
                        has_complete_listing = false;
                    }
                    ScanOp::RemoveAndReaddRootA => {
                        let mut tx = db.begin().await.unwrap();
                        roots::remove_stored(&mut tx, "a", now)
                            .await
                            .unwrap()
                            .unwrap();
                        tx.commit().await.unwrap();

                        // Commit a0abcde5: remove_stored MUST clear BOTH listing_hash AND listed_at.
                        let rows: Vec<(Option<String>, Option<i64>)> = testing::rows(
                            db,
                            &format!("SELECT listing_hash, listed_at FROM work_locations WHERE id = {loc_a_id}"),
                        )
                        .await;
                        let (hash, listed_at) = rows[0].clone();
                        prop_assert_eq!(hash, None);
                        prop_assert_eq!(listed_at, None);

                        assert!(roots::insert_stored(db, &stored_a, now + 1).await.unwrap());
                        let base = base_for(base_idx);
                        server.fake.fault(
                            &format!("{base}/RJ123456"),
                            fake_webdav::Fault::Status {
                                status: 403,
                                times: 1,
                                retry_after: None,
                            },
                        );
                        let storage = WebDavStorage::new(server.client(), &base).unwrap();
                        now += 1;
                        let restored = scan_root(
                            db,
                            &Root {
                                id: "a",
                                storage: &storage,
                                probe_after_scan: true,
                                skip_unchanged: false,
                            },
                            &order,
                            &probes,
                            now,
                        )
                        .await
                        .unwrap();
                        prop_assert_eq!(restored.works_failed, 1);
                        reprobe_pending = true;
                        has_complete_listing = false;
                    }
                    ScanOp::ScanA { fail_mask, skip_unchanged } => {
                        let base = base_for(base_idx);
                        // Note: top-level directory listing only changes when direct children change;
                        // force a non-matching walk whenever `skip_unchanged` is false OR listing_hash
                        // is NULL/"" (partial or migrated). For clean testing of partial walks when
                        // `skip_unchanged` is true, inject faults on the chosen subdirs.
                        let will_skip = skip_unchanged && has_complete_listing && !reprobe_pending;
                        if !will_skip {
                            for (i, d) in DIRS.iter().enumerate() {
                                if (fail_mask & (1 << i)) != 0 {
                                    server.fake.fault(
                                        &format!("{base}/RJ123456/{d}"),
                                        fake_webdav::Fault::Status {
                                            status: 403,
                                            times: 1,
                                            retry_after: None,
                                        },
                                    );
                                }
                            }
                        }

                        let storage = WebDavStorage::new(server.client(), &base).unwrap();
                        let summary = scan_root(
                            db,
                            &Root {
                                id: "a",
                                storage: &storage,
                                probe_after_scan: true,
                                skip_unchanged,
                            },
                            &order,
                            &probes,
                            now,
                        )
                        .await
                        .unwrap();

                        // Read current track rows for location A.
                        let track_rows: Vec<(i64, String, Option<i64>, Option<i64>)> =
                            testing::rows(
                                db,
                                &format!(
                                    "SELECT id, display_path, size, missing_at FROM tracks
                                     WHERE location_id = {loc_a_id}"
                                ),
                            )
                            .await;
                        let by_path: BTreeMap<String, (i64, Option<i64>, Option<i64>)> = track_rows
                            .into_iter()
                            .map(|(id, p, s, m)| (p, (id, s, m)))
                            .collect();

                        if !will_skip {
                            let mut expected_probed = BTreeSet::new();
                            let complete = fail_mask == 0;
                            for (i, d) in DIRS.iter().enumerate() {
                                let key = format!("{d}/track.mp3");
                                let (tid, actual_size, actual_missing) = by_path[&key];
                                if (fail_mask & (1 << i)) != 0 {
                                    // Commit 9518df10: Failed subtree tracks MUST keep prior size!
                                    prop_assert_eq!(actual_size, Some(db_sizes[i] as i64));
                                } else {
                                    // Readable sibling MUST be synced & present (even when "d1" fails
                                    // and this is prefix-trap sibling "d10"!).
                                    prop_assert_eq!(actual_size, Some(file_sizes[i] as i64));
                                    prop_assert_eq!(actual_missing, None);
                                    let changed = db_sizes[i] != file_sizes[i];
                                    if changed || reprobe_pending {
                                        expected_probed.insert(tid);
                                    }
                                    db_sizes[i] = file_sizes[i];
                                }
                            }

                            // Commits 23791296 & d06ee58a:
                            // Unchanged unprobed tracks are probed IFF `reprobe_pending` was true!
                            let actual_probed: BTreeSet<i64> =
                                summary.probe.iter().copied().collect();
                            prop_assert_eq!(actual_probed, expected_probed);

                            let rows: Vec<(Option<String>, Option<i64>)> = testing::rows(
                                db,
                                &format!("SELECT listing_hash, listed_at FROM work_locations WHERE id = {loc_a_id}"),
                            )
                            .await;
                            let (hash, listed_at) = rows[0].clone();
                            if complete {
                                prop_assert!(listed_at.is_some());
                                prop_assert!(hash.as_deref().is_some_and(|h| !h.is_empty()));
                                reprobe_pending = false;
                                has_complete_listing = true;
                            } else {
                                prop_assert_eq!(listed_at, None);
                                if reprobe_pending {
                                    // Commit d06ee58a: pending re-probe NULL MUST survive partial walk!
                                    prop_assert_eq!(hash, None);
                                } else {
                                    // Commit 23791296: non-reprobe partial walk MUST write "" marker!
                                    prop_assert_eq!(hash.as_deref(), Some(""));
                                }
                                has_complete_listing = false;
                            }
                        }
                    }
                    ScanOp::ScanB => {
                        // Record pending state BEFORE scanning B.
                        let before_pending: Vec<(String, Option<i64>)> = testing::rows(
                            db,
                            "SELECT p.state, g.track_id FROM import_pending p
                             JOIN play_progress g USING (user_id, work_id)",
                        )
                        .await;
                        let was_pending = before_pending == [("pending".to_owned(), None)];

                        let storage_b = WebDavStorage::new(server.client(), "/b").unwrap();
                        let summary_b = scan_root(
                            db,
                            &Root {
                                id: "b",
                                storage: &storage_b,
                                probe_after_scan: false,
                                skip_unchanged: false,
                            },
                            &order,
                            &NoObserver,
                            now,
                        )
                        .await
                        .unwrap();

                        let after_pending: Vec<(String, Option<i64>)> = testing::rows(
                            db,
                            "SELECT p.state, g.track_id FROM import_pending p
                             JOIN play_progress g USING (user_id, work_id)",
                        )
                        .await;

                        // Commits 9518df10 & a0abcde5:
                        // If root A has NO complete listing, scanning root B MUST defer pending
                        // imported progress (never bind it to root B's track!).
                        // Once BOTH locations exist and A is complete, pending resolves to ambiguous
                        // (track_id remains None because A and B have different-sized candidates).
                        if was_pending {
                            if !has_complete_listing {
                                prop_assert_eq!(&after_pending, &[("pending".to_owned(), None)]);
                                prop_assert_eq!(summary_b.pending_deferred, 1);
                            } else {
                                prop_assert_eq!(&after_pending, &[("ambiguous".to_owned(), None)]);
                                prop_assert_eq!(summary_b.pending_ambiguous, 1);
                            }
                        }
                    }
                }
            }
            Ok(())
        })?;
    }

    /// Commits 9518df10 & a0abcde5 (dedicated cross-root progress deferral invariant):
    /// Whether a previously listed location loses completeness via partial walk,
    /// disappearing during a scan (`mark_location_missing`), or stored-root removal
    /// (`roots::remove_stored`), scanning another root with the same work MUST defer
    /// imported progress until the restored location completes a full listing.
    #[test]
    fn incomplete_or_restored_location_always_defers_cross_root_progress(
        cause in 0u8..3u8, // 0=partial walk, 1=missing via scan, 2=remove+readd stored root
        work_num in 100_000u32..999_999u32,
        track_stem in "[a-z]{1,6}",
        size_a in 10usize..100usize,
    ) {
        let rt = make_rt();
        rt.block_on(async {
            let code = format!("RJ{work_num:06}");
            let file_name = format!("{track_stem}.mp3");
            let server = fake_webdav::start().await;
            server.fake.dir("/a");
            server.fake.dir("/a/RJ999999"); // sentinel so root A never becomes empty
            server.fake.dir(&format!("/a/{code}"));
            server.fake.dir(&format!("/a/{code}/sub"));
            server.fake.file(&format!("/a/{code}/sub/{file_name}"), &vec![b'a'; size_a]);

            let test_db = testing::open().await;
            let db = &test_db.db;
            roots::sync(db, &[("a", "A"), ("b", "B")]).await.unwrap();
            let stored_a = roots::StoredRoot {
                id: "a".into(),
                display_name: "A".into(),
                kind: "webdav".into(),
                settings: serde_json::json!({"url": server.url(), "base_path": "/a"}).to_string(),
            };
            assert!(roots::insert_stored(db, &stored_a, NOW).await.unwrap());
            let storage_a = WebDavStorage::new(server.client(), "/a").unwrap();
            let root_a = Root {
                id: "a",
                storage: &storage_a,
                probe_after_scan: false,
                skip_unchanged: true,
            };
            let order = ["a".to_owned(), "b".to_owned()];

            // Initial complete scan establishes `listed_at IS NOT NULL`.
            let first = scan_root(db, &root_a, &order, &NoObserver, NOW).await.unwrap();
            prop_assert_eq!((first.works_new, first.tracks_new), (2, 1));
            let work_id: i64 =
                testing::value(db, &format!("SELECT id FROM works WHERE code = '{code}'")).await;

            // Transition location A into an incomplete/missing state via one of the 3 causes.
            match cause {
                0 => {
                    // Partial walk: top-level succeeds, `sub` fails -> clears listed_at.
                    server.fake.fault(
                        &format!("/a/{code}/sub"),
                        fake_webdav::Fault::Status { status: 403, times: 1, retry_after: None },
                    );
                    let partial = scan_root(
                        db,
                        &Root { skip_unchanged: false, ..root_a },
                        &order,
                        &NoObserver,
                        NOW + 1,
                    )
                    .await
                    .unwrap();
                    prop_assert_eq!(partial.works_failed, 1);
                }
                1 => {
                    // Disappears during scan -> mark_location_missing MUST clear listed_at.
                    server.fake.remove(&format!("/a/{code}"));
                    let missing = scan_root(db, &root_a, &order, &NoObserver, NOW + 1).await.unwrap();
                    prop_assert_eq!(missing.locations_missing, 1);
                }
                _ => {
                    // Stored root removed -> remove_stored MUST clear listed_at.
                    let mut tx = db.begin().await.unwrap();
                    roots::remove_stored(&mut tx, "a", NOW + 1).await.unwrap().unwrap();
                    tx.commit().await.unwrap();
                }
            }

            // Attach pending imported progress for `sub/{file_name}`.
            testing::exec(
                db,
                "INSERT INTO users (name, is_admin, created_at) VALUES ('u', FALSE, 0)",
            )
            .await;
            {
                let mut tx = db.begin().await.unwrap();
                legacy_state::put(
                    &mut tx,
                    &legacy_state::State {
                        user_id: 1,
                        code: code.clone(),
                        favorite_at: None,
                        review: None,
                        progress: Some(legacy_state::Progress {
                            updated_at: NOW + 2,
                            position_ms: 1_000,
                            finished_at: None,
                            pending: Some((
                                serde_json::json!({
                                    "item": { "title": file_name, "subtitle": "sub" },
                                    "seconds": 1
                                })
                                .to_string(),
                                None,
                                "pending".into(),
                            )),
                        }),
                    },
                )
                .await
                .unwrap();
                legacy_state::claim(&mut tx, work_id, &code).await.unwrap();
                tx.commit().await.unwrap();
            }

            // For missing/removed causes, restore the location row while failing its listing!
            if cause != 0 {
                if cause == 2 {
                    assert!(roots::insert_stored(db, &stored_a, NOW + 3).await.unwrap());
                }
                server.fake.dir(&format!("/a/{code}"));
                server.fake.dir(&format!("/a/{code}/sub"));
                server.fake.file(&format!("/a/{code}/sub/{file_name}"), &vec![b'a'; size_a]);
                server.fake.fault(
                    &format!("/a/{code}"),
                    fake_webdav::Fault::Status { status: 403, times: 1, retry_after: None },
                );
                let failed = scan_root(db, &root_a, &order, &NoObserver, NOW + 3).await.unwrap();
                prop_assert_eq!(failed.works_failed, 1);
            }

            // Scan root B (different size so both candidates stay distinct): MUST defer progress!
            server.fake.dir("/b");
            server.fake.dir(&format!("/b/{code}"));
            server.fake.dir(&format!("/b/{code}/sub"));
            server.fake.file(&format!("/b/{code}/sub/{file_name}"), &vec![b'b'; size_a + 50]);
            let storage_b = WebDavStorage::new(server.client(), "/b").unwrap();
            let scanned_b = scan_root(
                db,
                &Root {
                    id: "b",
                    storage: &storage_b,
                    probe_after_scan: false,
                    skip_unchanged: true,
                },
                &order,
                &NoObserver,
                NOW + 4,
            )
            .await
            .unwrap();
            prop_assert_eq!(scanned_b.pending_deferred, 1);
            let rows: Vec<(String, Option<i64>)> = testing::rows(
                db,
                "SELECT p.state, g.track_id FROM import_pending p
                 JOIN play_progress g USING (user_id, work_id)",
            )
            .await;
            prop_assert_eq!(rows, vec![("pending".to_owned(), None)]);

            // Once root A completes a full listing, both candidates are seen -> ambiguous (never mis-bound to B).
            let recovered = scan_root(db, &root_a, &order, &NoObserver, NOW + 5).await.unwrap();
            prop_assert_eq!(recovered.works_failed, 0);
            prop_assert_eq!(recovered.pending_ambiguous, 1);
            let rows: Vec<(String, Option<i64>)> = testing::rows(
                db,
                "SELECT p.state, g.track_id FROM import_pending p
                 JOIN play_progress g USING (user_id, work_id)",
            )
            .await;
            prop_assert_eq!(rows, vec![("ambiguous".to_owned(), None)]);
            Ok(())
        })?;
    }
}
