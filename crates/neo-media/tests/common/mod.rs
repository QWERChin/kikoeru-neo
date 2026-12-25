#![allow(dead_code)]

use std::{
    path::{Path, PathBuf},
    process::Command,
};

use neo_media::CacheKey;

pub fn ffmpeg_lavfi(dir: &Path, name: &str, inputs: &[&str], extra: &[&str]) -> PathBuf {
    let path = dir.join(name);
    let mut cmd = Command::new("ffmpeg");
    cmd.args(["-nostdin", "-hide_banner", "-loglevel", "error"]);
    for input in inputs {
        cmd.args(["-f", "lavfi", "-i"]).arg(input);
    }
    let status = cmd
        .args(extra)
        .arg("-y")
        .arg(&path)
        .status()
        .expect("ffmpeg must be on PATH for these tests");
    assert!(status.success());
    path
}

pub fn cache_key(path: &[u8], size: u64, params: &'static str) -> CacheKey {
    CacheKey {
        root_id: "local".into(),
        source_version: 0,
        path: path.to_vec(),
        size,
        mtime: Some(1_700_000_000_000),
        params,
    }
}

pub fn assert_empty_dir(path: &Path) {
    assert_eq!(std::fs::read_dir(path).unwrap().count(), 0);
}
