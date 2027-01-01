//! Exercise local capture and verification through the installed command surface.
#![cfg(unix)]

use sha2::{Digest, Sha256};
use std::fs;
use std::path::Path;
use std::process::{Command, Output};

fn bless(dir: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_bless"));
    cmd.current_dir(dir);
    cmd
}

fn success(out: &Output) {
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

fn capture(dir: &Path, flags: &[&str], script: &str) -> Output {
    bless(dir)
        .args(["--label", "run", "--receipt", "run.bin"])
        .args(flags)
        .args(["--", "sh", "-c", script])
        .env("SLURM_JOB_ID", "4123")
        .output()
        .unwrap()
}

fn verify(dir: &Path, flags: &[&str]) -> Output {
    bless(dir)
        .args(["verify", "run.bin", "--json"])
        .args(flags)
        .output()
        .unwrap()
}

fn reject(out: &Output) {
    assert!(!out.status.success());
    assert!(out.stdout.is_empty());
}

#[test]
fn verifies_a_failed_child_and_detects_a_same_size_edit() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let out = capture(dir, &["-o", "run.gz"], "echo content; exit 7");
    assert_eq!(out.status.code(), Some(7));
    let digest = format!("{:x}", Sha256::digest(fs::read(dir.join("run.bin")).unwrap()));
    let out = verify(dir, &["--receipt-sha256", &digest, "--job-id", "4123"]);
    success(&out);
    let row: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(row["receipt_sha256"], digest);
    assert_eq!(row["exit_code"], 7);
    assert_eq!(row["job_id"], "4123");
    assert_eq!(row["logs"][0]["name"], "run.gz");
    assert!(row.get("args").is_none());
    reject(&verify(dir, &["--receipt-sha256", &"0".repeat(64)]));
    reject(&verify(dir, &["--job-id", "4124"]));
    let path = dir.join("run.gz");
    let mut data = fs::read(&path).unwrap();
    data[3] ^= 1;
    fs::write(path, data).unwrap();
    reject(&verify(dir, &[]));
}

#[test]
fn verifies_both_streams_only_inside_the_selected_directory() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let src = dir.join("before");
    fs::create_dir(&src).unwrap();
    let out = capture(dir, &["--split", "-o", "before/a.log.gz"], "echo hi; echo err >&2");
    success(&out);
    reject(&verify(dir, &[]));
    fs::rename(&src, dir.join("after")).unwrap();
    let flags = ["--dir", "after"];
    let out = verify(dir, &flags);
    success(&out);
    let row: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(row["logs"].as_array().unwrap().len(), 2);
    let log = dir.join("after/a_stderr.log.gz");
    let saved = dir.join("saved");
    fs::rename(&log, &saved).unwrap();
    reject(&verify(dir, &flags));
    std::os::unix::fs::symlink(&saved, &log).unwrap();
    reject(&verify(dir, &flags));
}

#[test]
fn inspection_works_without_a_log_but_file_verification_refuses_it() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    success(&capture(dir, &["-o", "-"], "true"));
    success(&bless(dir).args(["receipt", "run.bin"]).output().unwrap());
    reject(&verify(dir, &[]));
}
