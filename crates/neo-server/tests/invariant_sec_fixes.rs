//! Regression tests for Domain C security, auth, and path-safety fixes in
//! `neo-server`.

mod common;

use std::fs;

use axum::http::{StatusCode, header};
use common::{KEY, Req, app, assert_error};
use neo_media::{CacheKey, HLS_COPY_PARAMS};
use neo_server::{
    datadir::DataDir,
    token::{API_TTL, Audience, Tokens},
};

/// Inverts `INV-C4`: `DataDir::prepare` refuses symlinked `neo.sqlite3`
/// (dangling or live) before opening/creating, and `DataDir::clear_tmp`
/// refuses symlinked `cache` or `cache/tmp` directories and never follows
/// symlinked children.
#[cfg(unix)]
#[test]
fn inv_c4_datadir_prepare_and_clear_tmp_never_follow_symlinks() {
    use std::os::unix::fs::symlink;

    let tmp = tempfile::tempdir().unwrap();
    let outside = tmp.path().join("outside");
    fs::create_dir_all(&outside).unwrap();

    // (a) Dangling symlink at data/neo.sqlite3 -> outside/created-by-prepare.db
    let data = tmp.path().join("data");
    fs::create_dir_all(&data).unwrap();
    let escaped_db = outside.join("created-by-prepare.db");
    symlink(&escaped_db, data.join("neo.sqlite3")).unwrap();
    assert!(DataDir::prepare(&data).is_err());
    assert!(
        !escaped_db.exists(),
        "DataDir::prepare must never create a file through a dangling neo.sqlite3 symlink"
    );

    // (b) Symlink pointing at an existing file outside data_dir is also refused.
    let existing_outside = outside.join("existing.db");
    fs::write(&existing_outside, b"keep").unwrap();
    fs::remove_file(data.join("neo.sqlite3")).unwrap();
    symlink(&existing_outside, data.join("neo.sqlite3")).unwrap();
    assert!(DataDir::prepare(&data).is_err());
    assert_eq!(fs::read(&existing_outside).unwrap(), b"keep");

    // (c) Symlinked cache/tmp -> outside/victim_dir must fail and preserve outside files.
    let data2 = tmp.path().join("data2");
    let dir2 = DataDir::prepare(&data2).unwrap();
    let victim_dir = outside.join("victim_dir");
    fs::create_dir_all(&victim_dir).unwrap();
    let victim_file = victim_dir.join("precious.txt");
    fs::write(&victim_file, b"important").unwrap();
    fs::remove_dir(data2.join("cache/tmp")).unwrap();
    symlink(&victim_dir, data2.join("cache/tmp")).unwrap();
    assert!(dir2.clear_tmp().is_err());
    assert!(
        victim_file.is_file(),
        "clear_tmp must not delete files via symlinked cache/tmp"
    );

    // (d) Symlinked cache -> outside/fake_cache (containing tmp/) must also fail.
    let data3 = tmp.path().join("data3");
    let dir3 = DataDir::prepare(&data3).unwrap();
    let fake_cache_tmp = outside.join("fake_cache/tmp");
    fs::create_dir_all(&fake_cache_tmp).unwrap();
    let precious2 = fake_cache_tmp.join("precious2.txt");
    fs::write(&precious2, b"stay").unwrap();
    fs::remove_dir_all(data3.join("cache")).unwrap();
    symlink(outside.join("fake_cache"), data3.join("cache")).unwrap();
    assert!(dir3.clear_tmp().is_err());
    assert!(
        precious2.is_file(),
        "clear_tmp must not traverse a symlinked cache directory"
    );

    // (e) A symlink planted inside cache/tmp is unlinked without touching its target,
    // while real files and nested directories inside cache/tmp are removed.
    let data4 = tmp.path().join("data4");
    let dir4 = DataDir::prepare(&data4).unwrap();
    let tmp4 = data4.join("cache/tmp");
    fs::write(tmp4.join("leftover.part"), b"x").unwrap();
    fs::create_dir_all(tmp4.join("nested/sub")).unwrap();
    fs::write(tmp4.join("nested/sub/a"), b"y").unwrap();
    symlink(&victim_dir, tmp4.join("evil-dir-link")).unwrap();
    dir4.clear_tmp().unwrap();
    assert_eq!(fs::read_dir(&tmp4).unwrap().count(), 0);
    assert!(
        victim_file.is_file(),
        "unlinking a child symlink in cache/tmp must not delete its target's contents"
    );
}

/// Inverts `INV-C5`: HLS segment requests bind `{set}` strictly to track `{id}`
/// so another track's cached segments return `404` and cannot be read through
/// a different track ID (even after the original track becomes missing).
#[tokio::test]
async fn inv_c5_hls_segment_strictly_binds_set_to_track_id() {
    let app = app().await;
    app.user("admin", true).await;
    let uid = app.user("alice", false).await;
    let token = app.login("alice").await;

    let work_dir = app.library().join("RJ01000001");
    fs::create_dir_all(&work_dir).unwrap();
    fs::write(work_dir.join("v10.mkv"), b"video-10-src").unwrap();
    fs::write(work_dir.join("v11.mkv"), b"video-11-src").unwrap();
    let m10 = fs::metadata(work_dir.join("v10.mkv")).unwrap();
    let m11 = fs::metadata(work_dir.join("v11.mkv")).unwrap();
    let mtime10 = m10
        .modified()
        .unwrap()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64;
    let mtime11 = m11
        .modified()
        .unwrap()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64;

    app.exec(&format!(
        "INSERT INTO roots (id, display_name) VALUES ('lib', 'Lib');
         INSERT INTO works (id, code, title, metadata_src, created_at, updated_at)
         VALUES (1, 'RJ01000001', 'W', 'none', 0, 0);
         INSERT INTO work_locations (id, work_id, root_id, rel_path, display_path)
         VALUES (1, 1, 'lib', X'524a3031303030303031', 'RJ01000001');
         INSERT INTO tracks (id, work_id, location_id, rel_path, display_path, sort_key, kind, size, mtime)
         VALUES (10, 1, 1, X'7631302e6d6b76', 'v10.mkv', 'v10.mkv', 'video', {}, {mtime10}),
                (11, 1, 1, X'7631312e6d6b76', 'v11.mkv', 'v11.mkv', 'video', {}, {mtime11});",
        m10.len(),
        m11.len()
    ))
    .await;

    // Publish a synthetic HLS set for track 10 in cache/transcode/<digest>.hls/.
    let key10 = CacheKey {
        root_id: "lib".into(),
        source_version: 0,
        path: b"RJ01000001/v10.mkv".to_vec(),
        size: m10.len(),
        mtime: Some(mtime10),
        params: HLS_COPY_PARAMS,
    };
    let set_dir = app
        .data_dir()
        .join(format!("cache/transcode/{}.hls", key10.digest()));
    fs::create_dir_all(&set_dir).unwrap();
    fs::write(
        set_dir.join("index.m3u8"),
        "#EXTM3U\n#EXT-X-TARGETDURATION:6\n#EXTINF:6.0,\nseg-00000.ts\n#EXT-X-ENDLIST\n",
    )
    .unwrap();
    fs::write(set_dir.join("seg-00000.ts"), b"TRACK-10-SECRET-TS-SEGMENT").unwrap();

    let mtok = app.media_token_for(uid).await;

    // Cold-start access for track 10 (before fetching playlist) still works because
    // the set matches track 10's computed CacheKey.
    let generation = fs::metadata(set_dir.join("index.m3u8"))
        .unwrap()
        .modified()
        .unwrap()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let direct_set_id = format!("{}-{generation}", key10.digest());
    let (st_cold, _, cold_bytes) = app
        .send_raw(Req::get(&format!(
            "/api/tracks/10/hls/{direct_set_id}/seg-00000.ts?token={mtok}"
        )))
        .await;
    assert_eq!(st_cold, StatusCode::OK);
    assert_eq!(cold_bytes, b"TRACK-10-SECRET-TS-SEGMENT");

    // Fetch track 10's playlist to obtain its signed segment URI `{set}/seg-00000.ts`.
    let (st_pl, _, pl_bytes) = app
        .send_raw(Req::get("/api/tracks/10/hls/index.m3u8").token(&token))
        .await;
    assert_eq!(st_pl, StatusCode::OK);
    let pl = String::from_utf8(pl_bytes).unwrap();
    let seg_line = pl.lines().find(|l| l.contains("seg-00000.ts")).unwrap();
    let set_id = seg_line.split('/').next().unwrap();

    // Even while track 10 is present, track 11 cannot read track 10's set.
    let (st_cross_live, body_cross_live) = app
        .send(Req::get(&format!(
            "/api/tracks/11/hls/{set_id}/seg-00000.ts?token={mtok}"
        )))
        .await;
    assert_error(
        st_cross_live,
        &body_cross_live,
        StatusCode::NOT_FOUND,
        "not_found",
    );

    // Mark track 10 missing: track 10 returns 410 Gone, track 11 still returns 404.
    app.exec("UPDATE tracks SET missing_at = 999 WHERE id = 10;")
        .await;
    let (st_10, body_10) = app
        .send(Req::get(&format!(
            "/api/tracks/10/hls/{set_id}/seg-00000.ts?token={mtok}"
        )))
        .await;
    assert_error(st_10, &body_10, StatusCode::GONE, "missing");

    let (st_11, body_11) = app
        .send(Req::get(&format!(
            "/api/tracks/11/hls/{set_id}/seg-00000.ts?token={mtok}"
        )))
        .await;
    assert_error(st_11, &body_11, StatusCode::NOT_FOUND, "not_found");

    // Restoring track 10 but bumping root source_version invalidates the old set.
    app.exec(
        "UPDATE tracks SET missing_at = NULL WHERE id = 10;
         UPDATE roots SET source_version = 1 WHERE id = 'lib';",
    )
    .await;
    let (st_reloc, body_reloc) = app
        .send(Req::get(&format!(
            "/api/tracks/10/hls/{set_id}/seg-00000.ts?token={mtok}"
        )))
        .await;
    assert_error(st_reloc, &body_reloc, StatusCode::NOT_FOUND, "not_found");
}

/// Inverts `INV-C6`: `CoverUser` caps and deduplicates `kikoeru-media` cookies
/// per request so repeated revoked cookies cannot amplify JWT+DB lookups.
#[tokio::test]
async fn inv_c6_cover_user_caps_and_deduplicates_cookies() {
    let app = app().await;
    let uid = app.user("alice", false).await;
    let ver: i64 = sqlx::query_scalar("SELECT token_version FROM users WHERE id = ?")
        .bind(uid)
        .fetch_one(&app.db.sqlite().unwrap().read)
        .await
        .unwrap();
    let revoked_tok = app.media_token(uid, ver.wrapping_add(1));
    let valid_tok = app.media_token(uid, ver);
    app.exec(
        "INSERT INTO works (id, code, title, metadata_src, created_at, updated_at)
         VALUES (1, 'RJ01000001', 'W', 'none', 0, 0);",
    )
    .await;

    // 40 duplicate revoked cookies before 1 valid cookie must be rejected (cap reached).
    let mut dup_pairs: Vec<String> = (0..40)
        .map(|_| format!("kikoeru-media={revoked_tok}"))
        .collect();
    dup_pairs.push(format!("kikoeru-media={valid_tok}"));
    let (st_dup, _, _) = app
        .send_raw(Req::get("/api/works/1/cover").header("cookie", &dup_pairs.join("; ")))
        .await;
    assert_eq!(st_dup, StatusCode::UNAUTHORIZED);

    // 40 distinct revoked cookies before 1 valid cookie must also be rejected.
    let mut distinct_pairs: Vec<String> = (1..=40)
        .map(|offset| {
            let tok = app.media_token(uid, ver.wrapping_add(offset));
            format!("kikoeru-media={tok}")
        })
        .collect();
    distinct_pairs.push(format!("kikoeru-media={valid_tok}"));
    let (st_distinct, _, _) = app
        .send_raw(Req::get("/api/works/1/cover").header("cookie", &distinct_pairs.join("; ")))
        .await;
    assert_eq!(st_distinct, StatusCode::UNAUTHORIZED);

    // Legitimate dual-cookie fallback between HTTPS and HTTP names still works,
    // even if one name carries repeated stale cookies.
    let mut cross_name: Vec<String> = (0..10)
        .map(|_| format!("__Secure-kikoeru-media={revoked_tok}"))
        .collect();
    cross_name.push(format!("kikoeru-media={valid_tok}"));
    let (st_ok, _, _) = app
        .send_raw(Req::get("/api/works/1/cover").header("cookie", &cross_name.join("; ")))
        .await;
    assert_eq!(st_ok, StatusCode::OK);
}

/// Inverts `INV-C9b`: `Tokens::issue()` never overflows `u64` or `i64` for
/// timestamps near `i64::MAX / 1000` or `u64::MAX`.
#[test]
fn inv_c9b_tokens_issue_saturates_without_overflow() {
    let tokens = Tokens::new(KEY);

    // Exact boundary that previously panicked in debug and wrapped negative in release.
    let boundary_exp = (i64::MAX as u64 / 1000) + 1;
    let boundary_now = boundary_exp - API_TTL.as_secs();
    let issued = tokens.issue(1, 0, Audience::Api, boundary_now).unwrap();
    assert_eq!(issued.expires_at_ms, i64::MAX);

    // Extreme timestamps up to u64::MAX also saturate safely.
    for now in [i64::MAX as u64, u64::MAX - 10, u64::MAX] {
        for aud in [Audience::Api, Audience::Media] {
            let issued = tokens.issue(1, 0, aud, now).unwrap();
            assert_eq!(issued.expires_at_ms, i64::MAX);
        }
    }

    // Normal timestamps remain exact.
    let normal_now = 1_700_000_000u64;
    let normal = tokens.issue(1, 0, Audience::Api, normal_now).unwrap();
    assert_eq!(
        normal.expires_at_ms,
        i64::try_from(normal_now + API_TTL.as_secs()).unwrap() * 1000
    );
}

fn crc32(bytes: &[u8]) -> u32 {
    let mut crc = !0u32;
    for byte in bytes {
        crc ^= u32::from(*byte);
        for _ in 0..8 {
            crc = if crc & 1 == 1 {
                (crc >> 1) ^ 0xedb8_8320
            } else {
                crc >> 1
            };
        }
    }
    !crc
}

/// Builds a tiny PNG whose IHDR claims `width x height` RGB pixels so only
/// explicit `image::Limits` can refuse it before allocating the pixel buffer.
fn png_claiming(width: u32, height: u32) -> Vec<u8> {
    let mut png = b"\x89PNG\r\n\x1a\n".to_vec();
    let mut chunk = |kind: &[u8], data: &[u8]| {
        png.extend_from_slice(&u32::try_from(data.len()).unwrap().to_be_bytes());
        let body = [kind, data].concat();
        png.extend_from_slice(&body);
        png.extend_from_slice(&crc32(&body).to_be_bytes());
    };
    let header = [
        &width.to_be_bytes()[..],
        &height.to_be_bytes(),
        &[8, 2, 0, 0, 0],
    ]
    .concat();
    chunk(b"IHDR", &header);
    chunk(b"IDAT", &[0x78, 0x9c, 0x03, 0x00, 0x00, 0x00, 0x00, 0x01]);
    chunk(b"IEND", &[]);
    png
}

/// Tests `INV-C2-CE` (server side): cover thumbnail decoding enforces explicit
/// `image::Limits` (max dimensions and max allocation bytes) and falls back
/// cleanly to the placeholder SVG without allocating huge pixel buffers.
#[tokio::test]
async fn inv_c2_cover_thumbnail_rejects_decompression_bombs() {
    let app = app().await;
    app.user("alice", true).await;
    let token = app.login("alice").await;
    app.exec(
        "INSERT INTO works (id, code, title, metadata_src, cover_src, cover_version, created_at, updated_at)
         VALUES (1, 'RJ01000001', 'Bomb1', 'dlsite', 'dlsite', 1, 0, 0),
                (2, 'RJ01000002', 'Bomb2', 'dlsite', 'dlsite', 1, 0, 0),
                (3, 'RJ01000003', 'Valid', 'dlsite', 'dlsite', 1, 0, 0);",
    )
    .await;

    // 1. Exceeds max image side (> 16384 px).
    fs::write(app.data_dir().join("covers/1.jpg"), png_claiming(1, 16_385)).unwrap();
    let (st1, h1, body1) = app
        .send_raw(Req::get("/api/works/1/cover?size=thumb").token(&token))
        .await;
    assert_eq!(st1, StatusCode::OK);
    assert_eq!(h1[header::CONTENT_TYPE], "image/svg+xml");
    assert!(body1.starts_with(b"<svg"));
    assert!(!app.data_dir().join("cache/thumbs/1-1.jpg").exists());

    // 2. Within side limits (16384 x 6000), but 16384 * 6000 * 3 > 256 MiB max_alloc.
    fs::write(
        app.data_dir().join("covers/2.jpg"),
        png_claiming(16_384, 6_000),
    )
    .unwrap();
    let (st2, h2, body2) = app
        .send_raw(Req::get("/api/works/2/cover?size=thumb").token(&token))
        .await;
    assert_eq!(st2, StatusCode::OK);
    assert_eq!(h2[header::CONTENT_TYPE], "image/svg+xml");
    assert!(body2.starts_with(b"<svg"));
    assert!(!app.data_dir().join("cache/thumbs/2-1.jpg").exists());

    // 3. A normal image within limits still renders and caches a JPEG thumbnail.
    image::RgbImage::from_pixel(640, 320, image::Rgb([12, 34, 56]))
        .save_with_format(
            app.data_dir().join("covers/3.jpg"),
            image::ImageFormat::Jpeg,
        )
        .unwrap();
    let (st3, h3, body3) = app
        .send_raw(Req::get("/api/works/3/cover?size=thumb").token(&token))
        .await;
    assert_eq!(st3, StatusCode::OK);
    assert_eq!(h3[header::CONTENT_TYPE], "image/jpeg");
    let thumb = image::load_from_memory(&body3).unwrap();
    assert_eq!((thumb.width(), thumb.height()), (480, 240));
    assert!(app.data_dir().join("cache/thumbs/3-1.jpg").is_file());
}
