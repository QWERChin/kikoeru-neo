//! Reproducible synthetic benchmark across kikoeru-neo hot paths.
//!
//! Uses only disposable temporary directories and synthetic SQLite databases.
//! Run with:
//!   cargo run --release --locked -p neo-server --example perf_bench

use std::{
    fs,
    hint::black_box,
    path::Path,
    time::{Duration, Instant},
};

use axum::{
    body::Body,
    http::{Request, StatusCode, header},
};
use futures_util::future::join_all;
use neo_db::{
    Db, detail, library, roots, tasks,
    works::{self, Filter, ListQuery, Order, Scope, Sort},
};
use neo_media::{
    CacheKey,
    subtitle::{self, SubtitleFormat},
};
use neo_scanner::{NoObserver, Root, names, scan_root};
use neo_server::{
    datadir::DataDir,
    http::{self, AppState},
    token::{Audience, Tokens},
};
use neo_storage::LocalStorage;
use sqlx::Executor;
use tower::ServiceExt;

const NOW: i64 = 1_800_000_000_000;
const DB_WORKS: i64 = 20_000;
const DB_CIRCLES: i64 = 200;
const DB_VAS: i64 = 500;
const DB_TAGS: i64 = 200;
const DB_TRACKS_PER_WORK: i64 = 8;
const SCAN_WORKS: usize = 1_000;
const SCAN_TRACKS_PER_WORK: usize = 8;

fn median_us(mut samples: Vec<Duration>) -> f64 {
    samples.sort_unstable();
    let mid = samples.len() / 2;
    let d = if samples.len().is_multiple_of(2) {
        (samples[mid - 1] + samples[mid]) / 2
    } else {
        samples[mid]
    };
    d.as_secs_f64() * 1_000_000.0
}

fn print_row(name: &str, median_us: f64, note: &str) {
    if median_us >= 1_000.0 {
        println!("{name:<36} | {:>10.2} ms | {note}", median_us / 1_000.0);
    } else {
        println!("{name:<36} | {:>10.1} us | {note}", median_us);
    }
}

async fn bench_async<F, Fut>(warmup: usize, iters: usize, mut f: F) -> f64
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = ()>,
{
    for _ in 0..warmup {
        f().await;
    }
    let mut samples = Vec::with_capacity(iters);
    for _ in 0..iters {
        let start = Instant::now();
        f().await;
        samples.push(start.elapsed());
    }
    median_us(samples)
}

fn bench_sync<F>(warmup: usize, iters: usize, mut f: F) -> f64
where
    F: FnMut(),
{
    for _ in 0..warmup {
        f();
    }
    let mut samples = Vec::with_capacity(iters);
    for _ in 0..iters {
        let start = Instant::now();
        f();
        samples.push(start.elapsed());
    }
    median_us(samples)
}

async fn seed_large_db(db: &Db) {
    let pool = &db.sqlite().expect("sqlite").write;
    let mut tx = pool.begin().await.unwrap();

    tx.execute("INSERT INTO roots (id, display_name, status) VALUES ('local', 'Local', 'ok'), ('cloud', 'Cloud', 'ok')")
        .await
        .unwrap();
    tx.execute("INSERT INTO users (id, name, is_admin, token_version, created_at) VALUES (1, 'bench', 1, 1, 1000)")
        .await
        .unwrap();

    for c in 1..=DB_CIRCLES {
        let name = if c == 42 {
            "Synthetic Rare Circle 042".to_owned()
        } else {
            format!("Synthetic Circle {c:04}")
        };
        sqlx::query("INSERT INTO circles (id, name) VALUES ($1, $2)")
            .bind(c)
            .bind(name)
            .execute(&mut *tx)
            .await
            .unwrap();
    }
    for v in 1..=DB_VAS {
        let id = format!("va-{v:04}");
        let name = if v == 77 {
            "Synthetic Rare Voice 077".to_owned()
        } else {
            format!("Synthetic VA {v:04}")
        };
        sqlx::query("INSERT INTO vas (id, name) VALUES ($1, $2)")
            .bind(id)
            .bind(name)
            .execute(&mut *tx)
            .await
            .unwrap();
    }
    for t in 1..=DB_TAGS {
        sqlx::query("INSERT INTO tags (id, name) VALUES ($1, $2)")
            .bind(t)
            .bind(format!("Synthetic Tag {t:04}"))
            .execute(&mut *tx)
            .await
            .unwrap();
    }

    // Batch insert works in chunks of 500 for fast setup.
    for chunk_start in (1..=DB_WORKS).step_by(500) {
        let chunk_end = (chunk_start + 499).min(DB_WORKS);
        let mut qb = sqlx::QueryBuilder::<sqlx::Sqlite>::new(
            "INSERT INTO works (id, code, title, circle_id, release_date, nsfw, rate_average, rate_count, metadata_src, cover_src, cover_version, created_at, updated_at) ",
        );
        qb.push_values(chunk_start..=chunk_end, |mut b, w| {
            let code = format!("RJ{w:08}");
            let title = if w % 5000 == 0 {
                format!("Synthetic RareNeedle Work {w:05}")
            } else {
                format!("Synthetic Drama Title {w:05}")
            };
            let circle_id = (w % DB_CIRCLES) + 1;
            let year = 2015 + (w % 12);
            let month = 1 + ((w / 12) % 12);
            let day = 1 + ((w / 144) % 28);
            let release = if w % 20 == 0 {
                None
            } else {
                Some(format!("{year:04}-{month:02}-{day:02}"))
            };
            let rating = if w % 15 == 0 {
                None
            } else {
                Some(3.0 + ((w % 200) as f64) / 100.0)
            };
            let created = NOW - (DB_WORKS - w) * 1000;
            b.push_bind(w)
                .push_bind(code)
                .push_bind(title)
                .push_bind(circle_id)
                .push_bind(release)
                .push_bind(0i64)
                .push_bind(rating)
                .push_bind(Some(10i64))
                .push_bind("dlsite")
                .push_bind("dlsite")
                .push_bind(1i64)
                .push_bind(created)
                .push_bind(created);
        });
        qb.build().execute(&mut *tx).await.unwrap();

        let mut lq = sqlx::QueryBuilder::<sqlx::Sqlite>::new(
            "INSERT INTO work_locations (id, work_id, root_id, rel_path, display_path, listed_at) ",
        );
        lq.push_values(chunk_start..=chunk_end, |mut b, w| {
            let root_id = if w % 10 == 0 { "cloud" } else { "local" };
            let rel = format!("RJ{w:08}");
            b.push_bind(w)
                .push_bind(w)
                .push_bind(root_id)
                .push_bind(rel.as_bytes().to_vec())
                .push_bind(rel)
                .push_bind(NOW);
        });
        lq.build().execute(&mut *tx).await.unwrap();

        // 2 tags per work; tag 199 is rare (~25 works) to model realistic selective tag filtering.
        let mut wt =
            sqlx::QueryBuilder::<sqlx::Sqlite>::new("INSERT INTO work_tags (work_id, tag_id) ");
        let mut tag_pairs = Vec::with_capacity(1000);
        for w in chunk_start..=chunk_end {
            let t1 = (w % (DB_TAGS - 1)) + 1;
            tag_pairs.push((w, t1));
            let t2 = if w % 800 == 0 {
                DB_TAGS
            } else {
                ((w * 7) % (DB_TAGS - 1)) + 1
            };
            if t2 != t1 {
                tag_pairs.push((w, t2));
            }
        }
        wt.push_values(tag_pairs, |mut b, (w, t)| {
            b.push_bind(w).push_bind(t);
        });
        wt.build().execute(&mut *tx).await.unwrap();

        // 2 VAs per work; va-0500 is rare (~25 works).
        let mut wv =
            sqlx::QueryBuilder::<sqlx::Sqlite>::new("INSERT INTO work_vas (work_id, va_id) ");
        let mut va_pairs = Vec::with_capacity(1000);
        for w in chunk_start..=chunk_end {
            let v1 = (w % (DB_VAS - 1)) + 1;
            va_pairs.push((w, format!("va-{v1:04}")));
            let v2 = if w % 800 == 0 {
                DB_VAS
            } else {
                ((w * 13) % (DB_VAS - 1)) + 1
            };
            if v2 != v1 {
                va_pairs.push((w, format!("va-{v2:04}")));
            }
        }
        wv.push_values(va_pairs, |mut b, (w, v)| {
            b.push_bind(w).push_bind(v);
        });
        wv.build().execute(&mut *tx).await.unwrap();
    }

    // Tracks: 8 per work for first 5,000 works (40,000 tracks) plus 200 tracks + 50 subtitles on work 1.
    let mut track_id = 1i64;
    for chunk_start in (1..=5_000i64).step_by(200) {
        let chunk_end = (chunk_start + 199).min(5_000);
        let mut tq = sqlx::QueryBuilder::<sqlx::Sqlite>::new(
            "INSERT INTO tracks (id, work_id, location_id, rel_path, display_path, sort_key, kind, size, mtime, duration_ms) ",
        );
        let mut rows = Vec::new();
        for w in chunk_start..=chunk_end {
            let count = if w == 1 { 200 } else { DB_TRACKS_PER_WORK };
            for t in 1..=count {
                let p = format!("mp3/Track_{t:03}.mp3");
                let sk = format!(
                    "mp3/track_{:02}{t}.mp3",
                    if t < 10 {
                        1
                    } else if t < 100 {
                        2
                    } else {
                        3
                    }
                );
                rows.push((
                    track_id,
                    w,
                    w,
                    p,
                    sk,
                    "audio",
                    1_000_000i64,
                    NOW,
                    Some(180_000i64),
                ));
                track_id += 1;
            }
            if w == 1 {
                for s in 1..=50 {
                    let p = format!("mp3/Track_{s:03}.lrc");
                    let sk = format!("mp3/track_{:02}{s}.lrc", if s < 10 { 1 } else { 2 });
                    rows.push((track_id, w, w, p, sk, "subtitle", 2_000i64, NOW, None));
                    track_id += 1;
                }
            }
        }
        tq.push_values(rows, |mut b, r| {
            b.push_bind(r.0)
                .push_bind(r.1)
                .push_bind(r.2)
                .push_bind(r.3.as_bytes().to_vec())
                .push_bind(r.3)
                .push_bind(r.4)
                .push_bind(r.5)
                .push_bind(r.6)
                .push_bind(r.7)
                .push_bind(r.8);
        });
        tq.build().execute(&mut *tx).await.unwrap();
    }

    // 100 favorites, 100 play_progress, 100 reviews for user 1.
    for i in 1..=100i64 {
        let w = i * 190;
        let ts = NOW - (100 - i) * 60_000;
        sqlx::query("INSERT INTO favorites (user_id, work_id, created_at) VALUES (1, $1, $2)")
            .bind(w)
            .bind(ts)
            .execute(&mut *tx)
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO play_progress (user_id, work_id, track_id, position_ms, group_path, updated_at)
             VALUES (1, $1, $2, 30000, 'mp3', $3)",
        )
        .bind(w)
        .bind(if w <= 5000 { Some(1i64) } else { None })
        .bind(ts)
        .execute(&mut *tx)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO reviews (user_id, work_id, rating, text, updated_at) VALUES (1, $1, 5, 'ok', $2)",
        )
        .bind(w)
        .bind(if i % 10 == 0 { None } else { Some(ts) })
        .execute(&mut *tx)
        .await
        .unwrap();
    }

    // 5,000 task rows (3,000 done, 2,000 queued probes).
    for chunk_start in (1..=5_000i64).step_by(500) {
        let chunk_end = (chunk_start + 499).min(5_000);
        let mut tq = sqlx::QueryBuilder::<sqlx::Sqlite>::new(
            "INSERT INTO tasks (kind, dedupe_key, state, payload, created_at, updated_at) ",
        );
        tq.push_values(chunk_start..=chunk_end, |mut b, i| {
            let state = if i <= 3_000 { "done" } else { "queued" };
            let key = format!("probe:{i}:0:100:100");
            b.push_bind("probe")
                .push_bind(key)
                .push_bind(state)
                .push_bind(r#"{"track_id":1}"#)
                .push_bind(NOW - (5_000 - i) * 100)
                .push_bind(NOW - (5_000 - i) * 100);
        });
        tq.build().execute(&mut *tx).await.unwrap();
    }

    tx.commit().await.unwrap();
}

fn make_synthetic_library(root: &Path, works: usize, tracks_per_work: usize) {
    fs::create_dir_all(root).unwrap();
    let template = root.join(".template.mp3");
    fs::write(&template, vec![0u8; 256]).unwrap();
    for w in 1..=works {
        let dir = root
            .join(format!("RJ{w:08} Synthetic Drama {w:04}"))
            .join("mp3");
        fs::create_dir_all(&dir).unwrap();
        for t in 1..=tracks_per_work {
            fs::hard_link(&template, dir.join(format!("{t:02} Track {t}.mp3"))).unwrap();
        }
    }
    fs::remove_file(&template).unwrap();
}

async fn bench_database() {
    let dir = tempfile::tempdir().unwrap();
    let db = Db::open_sqlite(&dir.path().join("bench.sqlite3"))
        .await
        .unwrap();
    let t0 = Instant::now();
    seed_large_db(&db).await;
    println!(
        "# Seeded {DB_WORKS} works, 40k+ tracks, 5k tasks in {:.2}s",
        t0.elapsed().as_secs_f64()
    );

    let list_q = |scope: Scope, sort: Sort, filter: Filter| ListQuery {
        user_id: 1,
        scope,
        sort,
        order: Order::Desc,
        filter,
        limit: 40,
        offset: 0,
    };

    // 1. Default library listing (added desc)
    let q = list_q(Scope::Library, Sort::Added, Filter::default());
    let us = bench_async(3, 25, || async {
        let total = works::count(&db, &q).await.unwrap();
        let items = works::list(&db, &q).await.unwrap();
        assert_eq!(total, DB_WORKS);
        assert_eq!(items.len(), 40);
        black_box((total, items));
    })
    .await;
    print_row("db_works_list_added_p1", us, "count+list 20k works");

    // 2. Release sort
    let q = list_q(Scope::Library, Sort::Release, Filter::default());
    let us = bench_async(3, 25, || async {
        let total = works::count(&db, &q).await.unwrap();
        let items = works::list(&db, &q).await.unwrap();
        assert_eq!(total, DB_WORKS);
        assert_eq!(items.len(), 40);
        black_box((total, items));
    })
    .await;
    print_row("db_works_list_release_p1", us, "count+list 20k works");

    // 3. Rating sort
    let q = list_q(Scope::Library, Sort::Rating, Filter::default());
    let us = bench_async(3, 25, || async {
        let total = works::count(&db, &q).await.unwrap();
        let items = works::list(&db, &q).await.unwrap();
        assert_eq!(total, DB_WORKS);
        assert_eq!(items.len(), 40);
        black_box((total, items));
    })
    .await;
    print_row("db_works_list_rating_p1", us, "count+list 20k works");

    // 4. Filter by selective tag (~25 matches out of 20k)
    let q = list_q(
        Scope::Library,
        Sort::Added,
        Filter {
            tag: Some(DB_TAGS),
            ..Filter::default()
        },
    );
    let us = bench_async(3, 25, || async {
        let total = works::count(&db, &q).await.unwrap();
        let items = works::list(&db, &q).await.unwrap();
        assert_eq!(total, 25);
        assert_eq!(items.len(), 25);
        black_box((total, items));
    })
    .await;
    print_row("db_works_filter_tag_rare", us, "25/20k matches");

    // 5. Filter by selective VA (~25 matches out of 20k)
    let q = list_q(
        Scope::Library,
        Sort::Added,
        Filter {
            va: Some(format!("va-{DB_VAS:04}")),
            ..Filter::default()
        },
    );
    let us = bench_async(3, 25, || async {
        let total = works::count(&db, &q).await.unwrap();
        let items = works::list(&db, &q).await.unwrap();
        assert_eq!(total, 25);
        assert_eq!(items.len(), 25);
        black_box((total, items));
    })
    .await;
    print_row("db_works_filter_va_rare", us, "25/20k matches");

    // 6. Filter by circle (~100 matches out of 20k)
    let q = list_q(
        Scope::Library,
        Sort::Added,
        Filter {
            circle: Some(42),
            ..Filter::default()
        },
    );
    let us = bench_async(3, 25, || async {
        let total = works::count(&db, &q).await.unwrap();
        let items = works::list(&db, &q).await.unwrap();
        assert_eq!(total, 100);
        assert_eq!(items.len(), 40);
        black_box((total, items));
    })
    .await;
    print_row("db_works_filter_circle", us, "100/20k matches");

    // 7. Filter by root (cloud: 2,000 matches)
    let q = list_q(
        Scope::Library,
        Sort::Added,
        Filter {
            root: Some("cloud".to_owned()),
            ..Filter::default()
        },
    );
    let us = bench_async(3, 25, || async {
        let total = works::count(&db, &q).await.unwrap();
        let items = works::list(&db, &q).await.unwrap();
        assert_eq!(total, 2_000);
        assert_eq!(items.len(), 40);
        black_box((total, items));
    })
    .await;
    print_row("db_works_filter_root", us, "2k/20k matches");

    // 8. Text search q (rare title keyword)
    let q = list_q(
        Scope::Library,
        Sort::Added,
        Filter {
            q: Some("RareNeedle".to_owned()),
            ..Filter::default()
        },
    );
    let us = bench_async(3, 15, || async {
        let total = works::count(&db, &q).await.unwrap();
        let items = works::list(&db, &q).await.unwrap();
        assert_eq!(total, 4);
        assert_eq!(items.len(), 4);
        black_box((total, items));
    })
    .await;
    print_row("db_works_search_q_rare", us, "4/20k matches");

    // 9. Favorites page (100 favorites out of 20k works)
    let q = list_q(Scope::Favorites, Sort::Added, Filter::default());
    let us = bench_async(3, 25, || async {
        let total = works::count(&db, &q).await.unwrap();
        let items = works::list(&db, &q).await.unwrap();
        assert_eq!(total, 100);
        assert_eq!(items.len(), 40);
        black_box((total, items));
    })
    .await;
    print_row("db_favorites_page", us, "100 favs / 20k works");

    // 10. History page (100 history entries out of 20k works)
    let q = list_q(Scope::History, Sort::Added, Filter::default());
    let us = bench_async(3, 25, || async {
        let total = works::count(&db, &q).await.unwrap();
        let items = works::list(&db, &q).await.unwrap();
        assert_eq!(total, 100);
        assert_eq!(items.len(), 40);
        black_box((total, items));
    })
    .await;
    print_row("db_history_page", us, "100 hist / 20k works");

    // 11. Reviews page (100 reviews out of 20k works)
    let q = list_q(Scope::Reviews, Sort::Added, Filter::default());
    let us = bench_async(3, 25, || async {
        let total = works::count(&db, &q).await.unwrap();
        let items = works::list(&db, &q).await.unwrap();
        assert_eq!(total, 100);
        assert_eq!(items.len(), 40);
        black_box((total, items));
    })
    .await;
    print_row("db_reviews_page", us, "100 revs / 20k works");

    // 12. Library facets (circles, vas, tags)
    let us = bench_async(2, 15, || async {
        let c = library::circles(&db).await.unwrap();
        let v = library::vas(&db).await.unwrap();
        let t = library::tags(&db).await.unwrap();
        assert_eq!(c.len(), DB_CIRCLES as usize);
        assert_eq!(v.len(), DB_VAS as usize);
        assert_eq!(t.len(), DB_TAGS as usize);
        black_box((c, v, t));
    })
    .await;
    print_row("db_facets_circles_vas_tags", us, "200c + 500v + 200t");

    // 13. Work detail (200 tracks + 50 subtitles)
    let us = bench_async(3, 25, || async {
        let d = detail::get(&db, 1, 1, true).await.unwrap().unwrap();
        assert_eq!(d.tracks.len(), 250);
        black_box(d);
    })
    .await;
    print_row("db_work_detail_250_tracks", us, "200 audio + 50 sub");

    // 14. Tasks list + count + enqueue with queue_limit (5,000 tasks in table)
    let mut seq = 100_000i64;
    let us = bench_async(3, 25, || {
        seq += 1;
        let key = format!("transcode:bench-{seq}");
        let db = db.clone();
        async move {
            let total = tasks::count(&db, None, Some("analysis")).await.unwrap();
            let list = tasks::list(&db, None, Some("analysis"), 40, 0)
                .await
                .unwrap();
            let enq = tasks::enqueue(&db, "transcode", Some(&key), "{}", Some(1000), NOW)
                .await
                .unwrap();
            assert!(total >= 5_000);
            assert_eq!(list.len(), 40);
            black_box((total, list, enq));
        }
    })
    .await;
    print_row("db_tasks_list_count_enqueue", us, "5k tasks in table");

    db.close().await;
}

async fn bench_scanner() {
    let lib_tmp = tempfile::tempdir().unwrap();
    let db_tmp = tempfile::tempdir().unwrap();
    let lib_dir = lib_tmp.path().join("library");
    make_synthetic_library(&lib_dir, SCAN_WORKS, SCAN_TRACKS_PER_WORK);
    let storage = LocalStorage::new(&lib_dir);
    let order = vec!["local".to_owned()];

    // Initial scan (with 2,000 pending import rows in DB for other works to expose missing index!)
    let db = Db::open_sqlite(&db_tmp.path().join("scan.sqlite3"))
        .await
        .unwrap();
    roots::sync(&db, &[("local", "Local")]).await.unwrap();
    {
        let pool = &db.sqlite().unwrap().write;
        let mut tx = pool.begin().await.unwrap();
        tx.execute("INSERT INTO users (id, name, is_admin, created_at) VALUES (1, 'u', 1, 0)")
            .await
            .unwrap();
        for w in 1..=2_000i64 {
            let id = 100_000 + w;
            sqlx::query(
                "INSERT INTO works (id, code, title, metadata_src, created_at, updated_at)
                 VALUES ($1, $2, 'other', 'dlsite', 0, 0)",
            )
            .bind(id)
            .bind(format!("VJ{id:08}"))
            .execute(&mut *tx)
            .await
            .unwrap();
            sqlx::query(
                "INSERT INTO import_pending (user_id, work_id, source, state)
                 VALUES (1, $1, '{}', 'pending')",
            )
            .bind(id)
            .execute(&mut *tx)
            .await
            .unwrap();
        }
        tx.commit().await.unwrap();
    }

    let root = Root {
        id: "local",
        storage: &storage,
        probe_after_scan: true,
        skip_unchanged: false,
    };

    let t0 = Instant::now();
    let s1 = scan_root(&db, &root, &order, &NoObserver, NOW)
        .await
        .unwrap();
    let initial_us = t0.elapsed().as_secs_f64() * 1_000_000.0;
    assert_eq!(s1.works_new as usize, SCAN_WORKS);
    assert_eq!(s1.tracks_new as usize, SCAN_WORKS * SCAN_TRACKS_PER_WORK);
    print_row(
        "scanner_initial_1000w_8000t",
        initial_us,
        "1k works, 8k tracks + 2k pending",
    );

    // Unchanged local rescan (median of 3 runs)
    let rescan_us = bench_async(1, 3, || async {
        let s = scan_root(&db, &root, &order, &NoObserver, NOW + 1000)
            .await
            .unwrap();
        assert_eq!(s.works_found as usize, SCAN_WORKS);
        assert_eq!(s.tracks_new, 0);
        assert_eq!(s.tracks_changed, 0);
        black_box(s);
    })
    .await;
    print_row(
        "scanner_rescan_unchanged_1000w",
        rescan_us,
        "1k unchanged works, 8k tracks",
    );

    db.close().await;
}

fn bench_cpu_kernels() {
    // 1. Scanner names hot loop: display_text + sort_key + work_code
    let paths: Vec<Vec<u8>> = (0..10_000)
        .map(|i| {
            if i % 3 == 0 {
                format!(
                    "[Circle] RJ{:08} 音声トラック/mp3/Track {:02} 番外編.mp3",
                    1_000_000 + i,
                    i % 99
                )
                .into_bytes()
            } else {
                format!(
                    "RJ{:08}/mp3/track_{:03}_part_{:02}.mp3",
                    1_000_000 + i,
                    i % 500,
                    i % 20
                )
                .into_bytes()
            }
        })
        .collect();
    let us = bench_sync(2, 10, || {
        let mut total = 0usize;
        for p in &paths {
            let d = names::display_text(p);
            let sk = names::sort_key(&d);
            let code = names::work_code(&d);
            total += sk.len() + code.map_or(0, |c| c.len());
        }
        black_box(total);
    });
    print_row("scanner_names_10k_paths", us, "display+sort_key+work_code");

    // 2. Subtitle conversion: 5,000 SRT cues + 5,000 ASS cues + 5,000 LRC lines
    let mut srt = String::new();
    let mut ass = String::from(
        "[Script Info]\nTitle: bench\n\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n",
    );
    let mut lrc = String::new();
    for i in 0..5_000u64 {
        let s = i * 2;
        let e = s + 1;
        let (sh, sm, ss) = (s / 3600, (s / 60) % 60, s % 60);
        let (eh, em, es) = (e / 3600, (e / 60) % 60, e % 60);
        srt.push_str(&format!(
            "{}\n{sh:02}:{sm:02}:{ss:02},000 --> {eh:02}:{em:02}:{es:02},500\n<i>Line &amp; {i}</i>\n\n",
            i + 1
        ));
        ass.push_str(&format!(
            "Dialogue: 0,{sh}:{sm:02}:{ss:02}.00,{eh}:{em:02}:{es:02}.50,Default,,0,0,0,,{{\\b1}}Line {i}\\NSecond\n"
        ));
        lrc.push_str(&format!(
            "[{:02}:{:02}.00]Lyric line {i} & more\n",
            s / 60,
            s % 60
        ));
    }
    let us = bench_sync(2, 10, || {
        let a = subtitle::to_webvtt(SubtitleFormat::Srt, &srt);
        let b = subtitle::to_webvtt(SubtitleFormat::Ass, &ass);
        let c = subtitle::to_webvtt(SubtitleFormat::Lrc, &lrc);
        assert!(a.starts_with("WEBVTT"));
        assert!(b.starts_with("WEBVTT"));
        assert!(c.starts_with("WEBVTT"));
        black_box((a.len(), b.len(), c.len()));
    });
    print_row(
        "media_subtitle_15k_cues_vtt",
        us,
        "5k SRT + 5k ASS + 5k LRC",
    );

    // 3. CacheKey::digest 50k iterations
    let key = CacheKey {
        root_id: "local".to_owned(),
        source_version: 2,
        path: b"RJ01234567/mp3/01_long_track_name_for_benchmark.flac".to_vec(),
        size: 123_456_789,
        mtime: Some(NOW),
        params: "aac-192k",
    };
    let us = bench_sync(2, 10, || {
        let mut acc = 0usize;
        for _ in 0..50_000 {
            acc += key.digest().len();
        }
        black_box(acc);
    });
    print_row("media_cache_key_digest_50k", us, "50k SHA-256 hex digests");
}

async fn bench_cached_thumbnails() {
    let dir = tempfile::tempdir().unwrap();
    let data_dir = DataDir::prepare(&dir.path().join("data")).unwrap();
    let db = Db::open_sqlite(&data_dir.database()).await.unwrap();
    let pool = &db.sqlite().unwrap().write;
    sqlx::query("INSERT INTO users (id, name, is_admin, token_version, created_at) VALUES (1, 'u', 1, 7, 0)")
        .execute(pool)
        .await
        .unwrap();

    // Generate 1 tiny synthetic JPEG and write 40 covers + 40 pre-warmed thumbnails.
    let img = image::RgbImage::from_pixel(64, 64, image::Rgb([120, 160, 200]));
    let mut jpeg = Vec::new();
    image::codecs::jpeg::JpegEncoder::new_with_quality(&mut jpeg, 85)
        .encode_image(&img)
        .unwrap();
    for id in 1..=40i64 {
        sqlx::query(
            "INSERT INTO works (id, code, title, metadata_src, cover_src, cover_version, created_at, updated_at)
             VALUES ($1, $2, 't', 'dlsite', 'dlsite', 1, 0, 0)",
        )
        .bind(id)
        .bind(format!("RJ{id:08}"))
        .execute(pool)
        .await
        .unwrap();
        fs::write(data_dir.root().join(format!("covers/{id}.jpg")), &jpeg).unwrap();
        fs::write(
            data_dir.root().join(format!("cache/thumbs/{id}-1.jpg")),
            &jpeg,
        )
        .unwrap();
    }

    let key = data_dir.load_or_create_jwt_key().unwrap();
    let tokens = Tokens::new(&key);
    let media_token = tokens
        .issue(1, 7, Audience::Media, neo_server::token::now_secs())
        .unwrap()
        .token;
    let state = AppState::new(db.clone(), tokens, Vec::new()).with_data_dir(data_dir);
    state.set_ready();
    let app = http::router(state);

    let us = bench_async(3, 20, || {
        let app = app.clone();
        let token = media_token.clone();
        async move {
            let futs = (1..=40).map(|id| {
                let app = app.clone();
                let req = Request::builder()
                    .uri(format!("/api/works/{id}/cover?size=thumb&token={token}"))
                    .header(header::ACCEPT, "image/jpeg")
                    .body(Body::empty())
                    .unwrap();
                async move {
                    let resp = app.oneshot(req).await.unwrap();
                    assert_eq!(resp.status(), StatusCode::OK);
                }
            });
            join_all(futs).await;
        }
    })
    .await;
    print_row(
        "http_40_cached_thumbs_parallel",
        us,
        "40 concurrent thumb hits",
    );

    db.close().await;
}

#[tokio::main]
async fn main() {
    println!("=== kikoeru-neo Rust Performance Benchmark (synthetic) ===");
    println!("{:<36} | {:>13} | Notes", "Benchmark", "Median");
    println!("{}", "-".repeat(80));
    bench_database().await;
    bench_scanner().await;
    bench_cpu_kernels();
    bench_cached_thumbnails().await;
}
