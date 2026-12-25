#![allow(dead_code)]

use std::{
    fs,
    path::Path,
    process::{Command, Output},
};

use sqlx::{
    SqlitePool,
    sqlite::{SqliteConnectOptions, SqlitePoolOptions},
};

pub async fn create_old_db(old: &Path, sql: &str) {
    fs::create_dir_all(old.join("sqlite")).unwrap();
    let pool = SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(
            SqliteConnectOptions::new()
                .filename(old.join("sqlite/db.sqlite3"))
                .create_if_missing(true),
        )
        .await
        .unwrap();
    sqlx::raw_sql(sqlx::AssertSqlSafe(sql.to_owned()))
        .execute(&pool)
        .await
        .unwrap();
    pool.close().await;
}

pub async fn open_neo_db(target: &Path, read_only: bool) -> SqlitePool {
    SqlitePoolOptions::new()
        .connect_with(
            SqliteConnectOptions::new()
                .filename(target.join("neo.sqlite3"))
                .read_only(read_only),
        )
        .await
        .unwrap()
}

pub fn run_import_legacy(source: &Path, target: Option<&Path>, extra: &[&str]) -> Output {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_kikoeru-neo"));
    cmd.env_remove("KIKOERU_DATA_DIR")
        .env_remove("KIKOERU_LISTEN")
        .env_remove("RUST_LOG");
    if let Some(t) = target {
        cmd.arg("--data-dir").arg(t);
    }
    cmd.arg("import-legacy")
        .arg("--source")
        .arg(source)
        .args(extra)
        .output()
        .unwrap()
}

pub fn text(out: &[u8]) -> String {
    String::from_utf8_lossy(out).into_owned()
}

pub async fn count(pool: &SqlitePool, sql: &'static str) -> i64 {
    sqlx::query_scalar(sql).fetch_one(pool).await.unwrap()
}
