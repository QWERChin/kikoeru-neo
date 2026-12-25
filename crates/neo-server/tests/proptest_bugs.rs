//! Property-based tests for historical server, roots, secrets, and workspace bug fixes.
//!
//! Covers:
//! - 7d361fd1: Atomic remote library address + password commits via immutable
//!   versioned secret files, strict `password_version` validation, and crash-safe
//!   reclamation.
//! - 689fcc19: Password cleanup ownership (preserving config-owned paths through
//!   symlinks/relative aliases and un-superseded legacy files) and lost-ack retry
//!   location comparison against BOTH committed and registered locations.
//! - c5ac3cae: No self dev-dependency on `neo-server` (prevents hijacking
//!   `--features neo-server/jemalloc`).
//! - 76e9b58c: Dev profile keeps `tikv-jemalloc-sys` optimized (`opt-level >= 1`).
//! - 85ea8445: Root and desktop workspaces share the exact patched `sqlx` pin
//!   and bundle `libsqlite3-sys >= 0.39.1` (RUSTSEC-2026-0459).

mod common;

#[path = "../../webdav-client/tests/common/mod.rs"]
mod fake_webdav;

use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Path, PathBuf},
    time::Duration,
};

use axum::http::StatusCode;
use common::{Req, app, assert_error};
use neo_db::roots as db_roots;
use neo_server::roots::{StoredSettings, cleanup_passwords, lock_secrets, write_password};
use proptest::prelude::*;
use serde_json::json;

fn prop_config(cases: u32) -> ProptestConfig {
    ProptestConfig {
        cases,
        failure_persistence: None,
        ..ProptestConfig::default()
    }
}

fn make_rt() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
}

fn valid_hex32_strategy() -> impl Strategy<Value = String> {
    prop::collection::vec(prop::sample::select(b"0123456789abcdefABCDEF".to_vec()), 32)
        .prop_map(|bytes| String::from_utf8(bytes).unwrap())
}

fn arbitrary_version_strategy() -> impl Strategy<Value = String> {
    prop_oneof![
        valid_hex32_strategy(),
        Just("".to_owned()),
        Just("../escape".to_owned()),
        Just("a/b".to_owned()),
        Just("0".repeat(31)),
        Just("0".repeat(33)),
        Just("g".repeat(32)),
        prop::collection::vec(
            prop::sample::select(vec![
                '0', '9', 'a', 'f', 'A', 'F', 'g', 'z', '.', '/', '\\', '-', '_', '\0',
            ]),
            0..40,
        )
        .prop_map(|chars| chars.into_iter().collect()),
    ]
}

#[derive(Debug, Clone)]
enum RootKindSpec {
    Local,
    LegacyRemote,
    VersionedRemote,
}

#[derive(Debug, Clone)]
enum EditOp {
    UpdateSameOriginNoPassword {
        base_suffix: u8,
    },
    UpdateSameOriginNewPassword {
        base_suffix: u8,
        pw_tag: u16,
    },
    UpdateNewOriginWithPassword {
        host_idx: u8,
        base_suffix: u8,
        pw_tag: u16,
    },
    UpdateNewOriginWithoutPassword {
        host_idx: u8,
    },
    InjectOrphanPassword {
        pw_tag: u16,
    },
    RunCleanup,
}

fn edit_op_strategy() -> impl Strategy<Value = EditOp> {
    prop_oneof![
        2 => (0u8..4).prop_map(|base_suffix| EditOp::UpdateSameOriginNoPassword { base_suffix }),
        3 => (0u8..4, 1u16..1000).prop_map(|(base_suffix, pw_tag)| EditOp::UpdateSameOriginNewPassword { base_suffix, pw_tag }),
        3 => (0u8..3, 0u8..4, 1u16..1000).prop_map(|(host_idx, base_suffix, pw_tag)| EditOp::UpdateNewOriginWithPassword { host_idx, base_suffix, pw_tag }),
        2 => (0u8..3).prop_map(|host_idx| EditOp::UpdateNewOriginWithoutPassword { host_idx }),
        2 => (1u16..1000).prop_map(|pw_tag| EditOp::InjectOrphanPassword { pw_tag }),
        2 => Just(EditOp::RunCleanup),
    ]
}

fn remote_settings(url: &str, base_path: &str, version: Option<String>) -> StoredSettings {
    StoredSettings::WebDav {
        url: url.into(),
        base_path: base_path.into(),
        username: "u".into(),
        password_version: version,
        list_concurrency: None,
        auto_scan_interval: None,
    }
}

fn parse_semver3(v: &str) -> (u32, u32, u32) {
    let mut parts = v
        .split(['.', '-', '+'])
        .take(3)
        .map(|p| p.parse::<u32>().unwrap_or(0));
    (
        parts.next().unwrap_or(0),
        parts.next().unwrap_or(0),
        parts.next().unwrap_or(0),
    )
}

/// Commits c5ac3cae, 76e9b58c, and 85ea8445:
/// Structural workspace invariants preventing self dev-dependency feature hijacking,
/// fortify `-O0` build breaks, and SQLx/SQLite RUSTSEC-2026-0459 pin drift.
#[test]
fn workspace_manifests_and_lockfiles_satisfy_historical_build_and_security_invariants() {
    let repo_root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap();

    let root_toml: toml::Value =
        toml::from_str(&fs::read_to_string(repo_root.join("Cargo.toml")).unwrap()).unwrap();
    let members = root_toml["workspace"]["members"].as_array().unwrap();

    // 1. Commit c5ac3cae: No binary crate in the workspace may list itself in [dev-dependencies],
    //    because `--features <pkg>/<feat>` then applies to the dev-dep instead of the binary!
    for member in members {
        let rel = member.as_str().unwrap();
        let manifest_path = repo_root.join(rel).join("Cargo.toml");
        let manifest: toml::Value =
            toml::from_str(&fs::read_to_string(&manifest_path).unwrap()).unwrap();
        let pkg_name = manifest["package"]["name"].as_str().unwrap();
        let has_bin =
            manifest.get("bin").is_some() || repo_root.join(rel).join("src/main.rs").exists();
        if has_bin
            && let Some(dev_deps) = manifest.get("dev-dependencies").and_then(|v| v.as_table())
        {
            assert!(
                !dev_deps.contains_key(pkg_name),
                "binary crate {pkg_name} must not declare itself in [dev-dependencies] (commit c5ac3cae)"
            );
        }
    }

    // 2. Commit 76e9b58c: tikv-jemalloc-sys must keep dev opt-level >= 1 (Nix fortify headers reject -O0),
    //    and neo-server's jemalloc feature must wire dep:tikv-jemallocator.
    let jemalloc_opt = root_toml["profile"]["dev"]["package"]["tikv-jemalloc-sys"]["opt-level"]
        .as_integer()
        .expect("profile.dev.package.tikv-jemalloc-sys.opt-level must be set");
    assert!(
        jemalloc_opt >= 1,
        "tikv-jemalloc-sys opt-level must be >= 1"
    );

    let server_toml: toml::Value = toml::from_str(
        &fs::read_to_string(repo_root.join("crates/neo-server/Cargo.toml")).unwrap(),
    )
    .unwrap();
    let jemalloc_feat = server_toml["features"]["jemalloc"].as_array().unwrap();
    assert!(
        jemalloc_feat
            .iter()
            .any(|v| v.as_str() == Some("dep:tikv-jemallocator")),
        "neo-server jemalloc feature must enable dep:tikv-jemallocator"
    );

    // 3. Commit 85ea8445: Root and desktop workspaces must pin the exact same sqlx git+rev,
    //    and every libsqlite3-sys in both lockfiles must be >= 0.39.1 (RUSTSEC-2026-0459).
    let desktop_toml: toml::Value = toml::from_str(
        &fs::read_to_string(repo_root.join("desktop/src-tauri/Cargo.toml")).unwrap(),
    )
    .unwrap();
    let root_sqlx = &root_toml["workspace"]["dependencies"]["sqlx"];
    let desktop_sqlx = &desktop_toml["dev-dependencies"]["sqlx"];
    assert_eq!(root_sqlx.get("git"), desktop_sqlx.get("git"));
    assert_eq!(root_sqlx.get("rev"), desktop_sqlx.get("rev"));

    for lock_rel in ["Cargo.lock", "desktop/src-tauri/Cargo.lock"] {
        let lock: toml::Value =
            toml::from_str(&fs::read_to_string(repo_root.join(lock_rel)).unwrap()).unwrap();
        let pkgs = lock["package"].as_array().unwrap();
        let sqlite_pkgs: Vec<&str> = pkgs
            .iter()
            .filter(|p| p["name"].as_str() == Some("libsqlite3-sys"))
            .map(|p| p["version"].as_str().unwrap())
            .collect();
        assert!(
            !sqlite_pkgs.is_empty(),
            "expected libsqlite3-sys in {lock_rel}"
        );
        for ver in sqlite_pkgs {
            assert!(
                parse_semver3(ver) >= (0, 39, 1),
                "{lock_rel} has vulnerable libsqlite3-sys {ver} (< 0.39.1)"
            );
        }
    }
}

proptest! {
    #![proptest_config(prop_config(64))]

    /// Commit 7d361fd1: `StoredSettings::password_path` accepts a `password_version`
    /// IF AND ONLY IF it is exactly 32 ASCII hex digits, and whenever accepted the
    /// path stays strictly inside `<data_dir>/secrets/roots/`.
    #[test]
    fn password_version_validation_matches_exact_32_hex_predicate(
        version in arbitrary_version_strategy(),
        id in "[a-z0-9][a-z0-9_-]{0,12}",
    ) {
        let base = Path::new("/synthetic-data");
        let settings = remote_settings("http://example.test/", "/", Some(version.clone()));
        let expected_ok = version.len() == 32 && version.bytes().all(|b| b.is_ascii_hexdigit());
        let result = settings.password_path(base, &id);
        prop_assert_eq!(result.is_ok(), expected_ok, "version={:?}", version);
        if let Ok(path) = result {
            let expected_dir = base.join("secrets/roots");
            let expected_file = format!("{id}.{version}.password");
            prop_assert_eq!(path.parent(), Some(expected_dir.as_path()));
            prop_assert_eq!(
                path.file_name().and_then(|n| n.to_str()),
                Some(expected_file.as_str())
            );
        }
    }
}

proptest! {
    #![proptest_config(prop_config(24))]

    /// Commits 7d361fd1 & 689fcc19 (P0 cleanup ownership):
    /// Across arbitrary combinations of stored DB roots (local, legacy, versioned),
    /// orphan versioned files, legacy files, non-managed files, and config-owned
    /// password paths (direct, `../` relative, and Unix symlinks), `cleanup_passwords`
    /// deletes a file IF AND ONLY IF it is NOT canonical-configured, NOT canonical-DB-
    /// referenced, and IS either a managed versioned file or a superseded legacy file.
    #[test]
    fn cleanup_passwords_preserves_every_owned_configured_and_unmanaged_file(
        root_specs in prop::collection::vec(
            prop_oneof![
                Just(RootKindSpec::Local),
                Just(RootKindSpec::LegacyRemote),
                Just(RootKindSpec::VersionedRemote),
            ],
            1..=5,
        ),
        legacy_presence in prop::collection::vec(any::<bool>(), 5),
        orphan_count in 0usize..=3usize,
        configured_mask in 0u16..64u16,
        use_symlink_alias in any::<bool>(),
    ) {
        let rt = make_rt();
        rt.block_on(async {
            let dir = tempfile::tempdir().unwrap();
            let db = neo_db::Db::open_sqlite(&dir.path().join("neo.sqlite3"))
                .await
                .unwrap();
            let _lock = lock_secrets(dir.path()).unwrap();
            let secrets = dir.path().join("secrets/roots");
            fs::create_dir_all(&secrets).unwrap();
            fs::create_dir_all(dir.path().join("alias")).unwrap();

            // Track every file created in `secrets/roots` -> (expected_bytes, managed_deletable_if_unreferenced)
            let mut all_files: BTreeMap<PathBuf, (String, bool)> = BTreeMap::new();
            let mut db_referenced: BTreeSet<PathBuf> = BTreeSet::new();
            let mut superseded_ids: BTreeSet<String> = BTreeSet::new();

            for (i, kind) in root_specs.iter().enumerate() {
                let id = format!("r{i}");
                let settings = match kind {
                    RootKindSpec::Local => StoredSettings::Local {
                        path: dir.path().to_owned(),
                        watch: None,
                        auto_scan_interval: None,
                    },
                    RootKindSpec::LegacyRemote => {
                        let legacy_path = secrets.join(format!("{id}.password"));
                        let content = format!("legacy-live-{i}");
                        fs::write(&legacy_path, &content).unwrap();
                        let canon = fs::canonicalize(&legacy_path).unwrap();
                        all_files.insert(canon.clone(), (content, false));
                        db_referenced.insert(canon);
                        remote_settings("http://example.test/", "/", None)
                    }
                    RootKindSpec::VersionedRemote => {
                        let pw = format!("ver-live-{i}");
                        let ver = write_password(dir.path(), &id, &pw).unwrap();
                        let vpath = secrets.join(format!("{id}.{ver}.password"));
                        let canon = fs::canonicalize(&vpath).unwrap();
                        all_files.insert(canon.clone(), (pw, true));
                        db_referenced.insert(canon);
                        superseded_ids.insert(id.clone());
                        remote_settings("http://example.test/", "/", Some(ver))
                    }
                };
                assert!(
                    db_roots::insert_stored(&db, &settings.to_stored(&id, &id), 0)
                        .await
                        .unwrap()
                );

                // Optionally place a legacy `{id}.password` file alongside local/versioned roots.
                if legacy_presence[i] && !matches!(kind, RootKindSpec::LegacyRemote) {
                    let legacy_path = secrets.join(format!("{id}.password"));
                    let content = format!("legacy-extra-{i}");
                    fs::write(&legacy_path, &content).unwrap();
                    let canon = fs::canonicalize(&legacy_path).unwrap();
                    let superseded = superseded_ids.contains(&id);
                    all_files.insert(canon, (content, superseded));
                }
            }

            // Unknown legacy file (never superseded) + non-managed files: MUST ALWAYS survive.
            for (name, body) in [
                ("unknown.password", "unknown-legacy"),
                ("notes.txt", "keep-me"),
                ("BAD_UPPER.password", "invalid-id"),
                ("r0.nothex32.password", "invalid-version"),
            ] {
                let p = secrets.join(name);
                fs::write(&p, body).unwrap();
                all_files.insert(fs::canonicalize(&p).unwrap(), (body.into(), false));
            }

            // Orphan versioned files: deletable unless protected by configured_passwords.
            for k in 0..orphan_count {
                let pw = format!("orphan-{k}");
                let ver = write_password(dir.path(), &format!("orph{k}"), &pw).unwrap();
                let p = secrets.join(format!("orph{k}.{ver}.password"));
                all_files.insert(fs::canonicalize(&p).unwrap(), (pw, true));
            }

            // Pick a subset of existing files to protect via `configured_passwords`
            // (using relative `alias/../` paths and optional symlinks to verify canonicalization).
            let mut configured_paths = Vec::new();
            let mut configured_canon = BTreeSet::new();
            for (idx, (canon, _)) in all_files.iter().enumerate() {
                if idx < 16 && (configured_mask & (1 << idx)) != 0 {
                    configured_canon.insert(canon.clone());
                    let fname = canon.file_name().unwrap().to_str().unwrap();
                    let rel_alias = dir.path().join("alias/../secrets/roots").join(fname);
                    #[cfg(unix)]
                    let exposed = if use_symlink_alias {
                        let link = dir.path().join(format!("cfg-link-{idx}"));
                        std::os::unix::fs::symlink(&rel_alias, &link).unwrap();
                        link
                    } else {
                        rel_alias
                    };
                    #[cfg(not(unix))]
                    let exposed = rel_alias;
                    configured_paths.push(exposed);
                }
            }

            cleanup_passwords(dir.path(), &db, &configured_paths)
                .await
                .unwrap();

            for (canon, (expected_body, managed_deletable)) in &all_files {
                let protected =
                    db_referenced.contains(canon) || configured_canon.contains(canon);
                let should_exist = protected || !managed_deletable;
                prop_assert_eq!(
                    canon.exists(),
                    should_exist,
                    "file {:?}: protected={} managed_deletable={}",
                    canon.file_name(),
                    protected,
                    managed_deletable
                );
                if should_exist {
                    prop_assert_eq!(fs::read_to_string(canon).unwrap(), expected_body.clone());
                }
            }

            db.close().await;
            Ok(())
        })?;
    }

    /// Commit 7d361fd1: Across arbitrary HTTP sequences of remote root updates,
    /// failed origin-change requests without passwords, orphan password writes, and
    /// cleanups, the committed URL and readable password file ALWAYS form an exact
    /// committed pair (never pairing an old URL with a new password or vice versa).
    #[test]
    fn remote_root_edit_sequence_keeps_url_and_password_atomically_paired(
        ops in prop::collection::vec(edit_op_strategy(), 3..=10),
    ) {
        let rt = make_rt();
        rt.block_on(async {
            let app = app().await;
            app.user("admin", true).await;
            let token = app.login("admin").await;

            let hosts = ["http://host0.test/", "http://host1.test/", "http://host2.test/"];
            let mut committed_host = 0usize;
            let mut committed_base = "/b0".to_owned();
            let mut committed_pw = "pw-init".to_owned();

            // Create initial stored remote root with skip_check=true.
            let (status, body) = app
                .send(Req::post("/api/admin/roots").token(&token).json(json!({
                    "id": "nas",
                    "display_name": "NAS",
                    "skip_check": true,
                    "settings": {
                        "type": "webdav",
                        "url": hosts[committed_host],
                        "base_path": committed_base,
                        "username": "u",
                        "password": committed_pw,
                    }
                })))
                .await;
            prop_assert_eq!(status, StatusCode::CREATED, "{}", body);

            for op in ops {
                match op {
                    EditOp::UpdateSameOriginNoPassword { base_suffix } => {
                        let next_base = format!("/b{base_suffix}");
                        let (status, body) = app
                            .send(Req::put("/api/admin/roots/nas").token(&token).json(json!({
                                "display_name": "NAS",
                                "skip_check": true,
                                "settings": {
                                    "type": "webdav",
                                    "url": hosts[committed_host],
                                    "base_path": next_base,
                                    "username": "u",
                                }
                            })))
                            .await;
                        prop_assert_eq!(status, StatusCode::OK, "{}", body);
                        committed_base = next_base;
                    }
                    EditOp::UpdateSameOriginNewPassword { base_suffix, pw_tag } => {
                        let next_base = format!("/b{base_suffix}");
                        let next_pw = format!("pw-{pw_tag}");
                        let (status, body) = app
                            .send(Req::put("/api/admin/roots/nas").token(&token).json(json!({
                                "display_name": "NAS",
                                "skip_check": true,
                                "settings": {
                                    "type": "webdav",
                                    "url": hosts[committed_host],
                                    "base_path": next_base,
                                    "username": "u",
                                    "password": next_pw,
                                }
                            })))
                            .await;
                        prop_assert_eq!(status, StatusCode::OK, "{}", body);
                        committed_base = next_base;
                        committed_pw = next_pw;
                    }
                    EditOp::UpdateNewOriginWithPassword { host_idx, base_suffix, pw_tag } => {
                        let next_host = usize::from(host_idx);
                        let next_base = format!("/b{base_suffix}");
                        let next_pw = format!("pw-{pw_tag}");
                        let (status, body) = app
                            .send(Req::put("/api/admin/roots/nas").token(&token).json(json!({
                                "display_name": "NAS",
                                "skip_check": true,
                                "settings": {
                                    "type": "webdav",
                                    "url": hosts[next_host],
                                    "base_path": next_base,
                                    "username": "u",
                                    "password": next_pw,
                                }
                            })))
                            .await;
                        prop_assert_eq!(status, StatusCode::OK, "{}", body);
                        committed_host = next_host;
                        committed_base = next_base;
                        committed_pw = next_pw;
                    }
                    EditOp::UpdateNewOriginWithoutPassword { host_idx } => {
                        let target_host = (committed_host + 1 + usize::from(host_idx) % 2) % hosts.len();
                        let (status, body) = app
                            .send(Req::put("/api/admin/roots/nas").token(&token).json(json!({
                                "display_name": "NAS",
                                "skip_check": true,
                                "settings": {
                                    "type": "webdav",
                                    "url": hosts[target_host],
                                    "base_path": committed_base,
                                    "username": "u",
                                }
                            })))
                            .await;
                        // Switching server origin without providing a new password MUST be rejected!
                        assert_error(status, &body, StatusCode::BAD_REQUEST, "invalid_request");
                    }
                    EditOp::InjectOrphanPassword { pw_tag } => {
                        // Simulate a crashed write before DB commit.
                        write_password(app.data_dir(), "nas", &format!("uncommitted-{pw_tag}"))
                            .unwrap();
                    }
                    EditOp::RunCleanup => {
                        let _lock = lock_secrets(app.data_dir()).unwrap();
                        cleanup_passwords(app.data_dir(), &app.db, &[]).await.unwrap();
                        // After cleanup, ONLY the single committed password file survives.
                        let count = fs::read_dir(app.data_dir().join("secrets/roots"))
                            .unwrap()
                            .count();
                        prop_assert_eq!(count, 1);
                    }
                }

                // Invariant after EVERY operation: DB settings + referenced password file
                // match the exact committed (url, base_path, password) triple!
                let rows = db_roots::list_stored(&app.db).await.unwrap();
                prop_assert_eq!(rows.len(), 1);
                let stored: StoredSettings = serde_json::from_str(&rows[0].settings).unwrap();
                let pw_path = stored.password_path(app.data_dir(), "nas").unwrap();
                let disk_pw = fs::read_to_string(&pw_path).unwrap();
                let StoredSettings::WebDav { url, base_path, password_version, .. } = stored else {
                    panic!("expected WebDav");
                };
                prop_assert!(password_version.is_some());
                prop_assert_eq!(url, hosts[committed_host]);
                prop_assert_eq!(base_path, committed_base.clone());
                prop_assert_eq!(disk_pw, committed_pw.clone());
            }

            app.state.scheduler().shutdown(Duration::from_secs(5)).await;
            Ok(())
        })?;
    }

    /// Commit 689fcc19 (P2 retry finding): When a lost commit acknowledgement causes
    /// DB (`committed_loc`) and in-memory registry (`registered_loc`) to diverge, a
    /// subsequent PUT to `new_loc` MUST treat the location as changed iff
    /// `new_loc != committed_loc || new_loc != registered_loc`: blocking active scans
    /// with 409 `scan_running`, invalidating stale listing digests when idle, and
    /// checking password reuse ONLY against `committed_loc`'s origin.
    #[test]
    fn lost_ack_drift_compares_both_committed_and_registered_locations(
        registered_base_idx in 0u8..3,
        committed_base_idx in 0u8..3,
        new_base_idx in 0u8..3,
        scan_active in any::<bool>(),
    ) {
        let rt = make_rt();
        rt.block_on(async {
            let app = app().await;
            app.user("admin", true).await;
            let token = app.login("admin").await;
            let server = fake_webdav::start().await;
            for idx in 0..3 {
                server.fake.dir(&format!("/v{idx}"));
            }

            let reg_base = format!("/v{registered_base_idx}");
            let com_base = format!("/v{committed_base_idx}");
            let new_base = format!("/v{new_base_idx}");

            // Create root at registered_base (both registry and DB start here).
            let (status, body) = app
                .send(Req::post("/api/admin/roots").token(&token).json(json!({
                    "id": "nas",
                    "display_name": "NAS",
                    "skip_check": true,
                    "settings": {
                        "type": "webdav",
                        "url": server.url(),
                        "base_path": reg_base,
                        "username": fake_webdav::USER,
                        "password": fake_webdav::PASSWORD,
                    }
                })))
                .await;
            prop_assert_eq!(status, StatusCode::CREATED, "{}", body);

            // Simulate a lost commit ack: move DB directly to `com_base` while leaving
            // in-memory registry pointing at `reg_base`.
            if com_base != reg_base {
                let ver = write_password(app.data_dir(), "nas", fake_webdav::PASSWORD).unwrap();
                let committed = StoredSettings::WebDav {
                    url: server.url(),
                    base_path: com_base.clone(),
                    username: fake_webdav::USER.into(),
                    password_version: Some(ver),
                    list_concurrency: None,
                    auto_scan_interval: None,
                };
                assert!(
                    db_roots::update_stored(
                        &app.db,
                        &committed.to_stored("nas", "NAS"),
                        true,
                        neo_db::now_ms(),
                    )
                    .await
                    .unwrap()
                );
            }

            // Seed a work location on `nas` with a non-null listing digest (simulating a
            // scan run with the stale registered client!).
            app.exec(
                "INSERT INTO works (id, code, title, metadata_src, created_at, updated_at)
                 VALUES (1, 'RJ000001', 'Synthetic', 'folder', 0, 0);
                 INSERT INTO work_locations (work_id, root_id, rel_path, display_path, listing_hash, listed_at)
                 VALUES (1, 'nas', X'524A303030303031', 'RJ000001', 'stale-digest', 100);",
            )
            .await;

            if scan_active {
                neo_db::tasks::enqueue(
                    &app.db,
                    "scan",
                    Some("scan:nas"),
                    r#"{"root":"nas"}"#,
                    None,
                    0,
                )
                .await
                .unwrap();
            }

            let expected_location_changed = new_base != com_base || new_base != reg_base;

            let (status, body) = app
                .send(Req::put("/api/admin/roots/nas").token(&token).json(json!({
                    "display_name": "NAS",
                    "skip_check": true,
                    "settings": {
                        "type": "webdav",
                        "url": server.url(),
                        "base_path": new_base,
                        "username": fake_webdav::USER,
                        "password": fake_webdav::PASSWORD,
                    }
                })))
                .await;

            if expected_location_changed && scan_active {
                assert_error(status, &body, StatusCode::CONFLICT, "scan_running");
            } else {
                prop_assert_eq!(status, StatusCode::OK, "{}", body);
                let hash: Option<String> = neo_db::testing::value(
                    &app.db,
                    "SELECT listing_hash FROM work_locations WHERE root_id = 'nas'",
                )
                .await;
                if expected_location_changed {
                    prop_assert_eq!(hash, None, "stale digest must be invalidated");
                } else {
                    prop_assert_eq!(hash.as_deref(), Some("stale-digest"));
                }
            }

            app.state.scheduler().shutdown(Duration::from_secs(5)).await;
            Ok(())
        })?;
    }
}
