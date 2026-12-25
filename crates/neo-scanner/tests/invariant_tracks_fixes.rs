//! Regression tests for Domain B scanner/track invariants (`INV-B7-CE` part b
//! and `INV-B5-CE` `legacy_durations` bounds).

use std::fs;

use neo_db::{
    detail, roots,
    testing::{self, exec},
};
use neo_scanner::{NoObserver, Root, dedupe_work, scan_root};
use neo_storage::LocalStorage;

/// INV-B7b (REGRESSION):
/// Exhaustively tests `dedupe_work` over all 2^3 = 8 missing/present bitmasks
/// of 3 identical copies across 3 roots.
/// - For all 7 masks with >= 1 present copy: lowest present root in
///   `root_order` wins and all other copies point to it.
/// - For mask `0b111` (all copies missing): lowest root in `root_order` STILL
///   wins deterministically and all other copies point to it (so identical
///   missing files never appear duplicated), and `play_progress` follows the
///   canonical copy.
#[tokio::test]
async fn inv_b7b_dedupe_work_exhaustive_3_roots_dedupes_all_8_masks_including_all_missing() {
    let order = vec!["r1".to_owned(), "r2".to_owned(), "r3".to_owned()];
    for mask in 0u8..8u8 {
        let test = testing::open().await;
        exec(
            &test.db,
            "INSERT INTO roots (id, display_name) VALUES ('r1','R1'),('r2','R2'),('r3','R3');
             INSERT INTO works (id, code, title, metadata_src, created_at, updated_at)
             VALUES (1, 'RJ01000001', 'W', 'none', 0, 0);
             INSERT INTO work_locations (id, work_id, root_id, rel_path, display_path)
             VALUES (1,1,'r1',CAST('w' AS BLOB),'w'),
                    (2,1,'r2',CAST('w' AS BLOB),'w'),
                    (3,1,'r3',CAST('w' AS BLOB),'w');
             INSERT INTO users (id, name, is_admin, created_at) VALUES (1, 'u', FALSE, 0);",
        )
        .await;
        for i in 0..3u8 {
            let tid = i64::from(i + 1);
            let missing_sql = if (mask & (1 << i)) != 0 {
                "100"
            } else {
                "NULL"
            };
            exec(
                &test.db,
                &format!(
                    "INSERT INTO tracks (id, work_id, location_id, rel_path, display_path, sort_key, kind, size, missing_at)
                     VALUES ({tid}, 1, {tid}, CAST('01.mp3' AS BLOB), '01.mp3', '01.mp3', 'audio', 1000, {missing_sql});"
                ),
            )
            .await;
        }
        // Start play_progress on track 3 to confirm progress moves to the winner.
        exec(
            &test.db,
            "INSERT INTO play_progress (user_id, work_id, track_id, position_ms, updated_at)
             VALUES (1, 1, 3, 5000, 100);",
        )
        .await;

        // Run dedupe_work twice to verify idempotence.
        for _ in 0..2 {
            let mut tx = test.db.begin().await.unwrap();
            dedupe_work(&mut tx, 1, &order).await.unwrap();
            tx.commit().await.unwrap();
        }

        let rows: Vec<(i64, Option<i64>)> = testing::rows(
            &test.db,
            "SELECT id, duplicate_of FROM tracks WHERE work_id = 1 ORDER BY id",
        )
        .await;
        let visible: Vec<i64> = rows
            .iter()
            .filter(|(_, dup)| dup.is_none())
            .map(|(id, _)| *id)
            .collect();

        let expected_winner = if mask == 0b111 {
            1 // Lowest rank in root_order (`r1`) even when all copies are missing.
        } else {
            (0..3u8).find(|i| (mask & (1 << i)) == 0).unwrap() as i64 + 1
        };
        assert_eq!(visible, vec![expected_winner], "mask={mask:03b}");
        for (id, dup) in &rows {
            if *id == expected_winner {
                assert_eq!(*dup, None, "mask={mask:03b}");
            } else {
                assert_eq!(*dup, Some(expected_winner), "mask={mask:03b}");
            }
        }
        let progress_track: Option<i64> = testing::value(
            &test.db,
            "SELECT track_id FROM play_progress WHERE user_id = 1 AND work_id = 1",
        )
        .await;
        assert_eq!(progress_track, Some(expected_winner), "mask={mask:03b}");
    }

    // Reversed root_order on mask 0b111 picks r3 (track 3) as canonical winner.
    let test = testing::open().await;
    exec(
        &test.db,
        "INSERT INTO roots (id, display_name) VALUES ('r1','R1'),('r2','R2'),('r3','R3');
         INSERT INTO works (id, code, title, metadata_src, created_at, updated_at)
         VALUES (1, 'RJ01000001', 'W', 'none', 0, 0);
         INSERT INTO work_locations (id, work_id, root_id, rel_path, display_path)
         VALUES (1,1,'r1',CAST('w' AS BLOB),'w'),
                (2,1,'r2',CAST('w' AS BLOB),'w'),
                (3,1,'r3',CAST('w' AS BLOB),'w');
         INSERT INTO tracks (id, work_id, location_id, rel_path, display_path, sort_key, kind, size, missing_at)
         VALUES (1, 1, 1, CAST('01.mp3' AS BLOB), '01.mp3', '01.mp3', 'audio', 1000, 100),
                (2, 1, 2, CAST('01.mp3' AS BLOB), '01.mp3', '01.mp3', 'audio', 1000, 100),
                (3, 1, 3, CAST('01.mp3' AS BLOB), '01.mp3', '01.mp3', 'audio', 1000, 100);",
    )
    .await;
    let reversed = vec!["r3".to_owned(), "r2".to_owned(), "r1".to_owned()];
    let mut tx = test.db.begin().await.unwrap();
    dedupe_work(&mut tx, 1, &reversed).await.unwrap();
    tx.commit().await.unwrap();
    let rows: Vec<(i64, Option<i64>)> = testing::rows(
        &test.db,
        "SELECT id, duplicate_of FROM tracks WHERE work_id = 1 ORDER BY id",
    )
    .await;
    assert_eq!(rows, vec![(1, Some(3)), (2, Some(3)), (3, None)]);
}

/// INV-B5 (scanner side):
/// Out-of-range `legacy_durations` values (> `MAX_SAFE_INTEGER` ms) stored in
/// `works.extra` are ignored during scan so `tracks.duration_ms` never breaks
/// `detail::get` DTO serialization.
#[tokio::test]
async fn inv_b5_legacy_durations_ignores_out_of_range_seconds() {
    let dir = tempfile::tempdir().unwrap();
    let work_dir = dir.path().join("RJ01000001");
    fs::create_dir_all(&work_dir).unwrap();
    fs::write(work_dir.join("01.mp3"), b"audio-a").unwrap();
    fs::write(work_dir.join("02.mp3"), b"audio-b").unwrap();

    let test = testing::open().await;
    roots::sync(&test.db, &[("local", "Local")]).await.unwrap();
    exec(
        &test.db,
        r#"INSERT INTO users (name, is_admin, created_at) VALUES ('u', FALSE, 0);
           INSERT INTO works (code, title, metadata_src, extra, created_at, updated_at)
           VALUES ('RJ01000001', 'W', 'dlsite',
                   '{"legacy_durations":{"01.mp3":1000000000000000,"02.mp3":12.5}}', 0, 0);"#,
    )
    .await;
    let work_id: i64 =
        testing::value(&test.db, "SELECT id FROM works WHERE code = 'RJ01000001'").await;
    let user_id: i64 = testing::value(&test.db, "SELECT id FROM users WHERE name = 'u'").await;

    let storage = LocalStorage::new(dir.path());
    scan_root(
        &test.db,
        &Root {
            id: "local",
            storage: &storage,
            probe_after_scan: false,
            skip_unchanged: false,
        },
        &["local".to_owned()],
        &NoObserver,
        1000,
    )
    .await
    .unwrap();

    let d = detail::get(&test.db, user_id, work_id, false)
        .await
        .expect("detail::get must succeed despite oversized legacy_durations")
        .unwrap();
    let by_path: std::collections::HashMap<_, _> = d
        .tracks
        .iter()
        .map(|t| (t.path.as_str(), t.duration_ms.map(i64::from)))
        .collect();
    assert_eq!(by_path["01.mp3"], None);
    assert_eq!(by_path["02.mp3"], Some(12_500));
}
