//! Caller annotations belong to the private receipt. A summary is safe to route.
#![cfg(unix)]

use flate2::read::GzDecoder;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::fs;
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Command, Output, Stdio};
use std::{ptr, thread};

fn run(dir: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_bless"))
        .current_dir(dir)
        .env("TEST_MASK", "mask-this-value")
        .args(args)
        .output()
        .unwrap()
}

fn read(dir: &Path, args: &[&str]) -> Vec<u8> {
    let out = run(dir, args);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    out.stdout
}

fn private(bytes: &[u8]) {
    let text = String::from_utf8_lossy(bytes);
    for value in ["mask-this-value", "run-note-private", "touch unexpected"] {
        assert!(!text.contains(value));
    }
}

#[test]
fn annotations_follow_the_receipt_and_stay_out_of_observations() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let receipt = "capture.bin";
    let child = run(
        dir,
        &[
            "--receipt",
            receipt,
            "--meta",
            "revision=run-note-private",
            "--meta",
            "note=literal $(touch unexpected) a=b",
            "--meta",
            "input.id=case-mask-this-value",
            "--redact-env",
            "TEST_MASK",
            "--",
            "sh",
            "-c",
            "echo result; exit 7",
        ],
    );
    assert_eq!(child.status.code(), Some(7));
    private(&child.stdout);
    private(&child.stderr);
    assert!(!dir.join("unexpected").exists());
    let frame = fs::read(dir.join(receipt)).unwrap();
    assert!(!String::from_utf8_lossy(&frame).contains("mask-this-value"));
    let fields = read(dir, &["receipt", receipt, "--annotations"]);
    assert_eq!(
        serde_json::from_slice::<Value>(&fields).unwrap(),
        json!({
            "revision": "run-note-private",
            "note": "literal $(touch unexpected) a=b",
            "input.id": "case-[REDACTED]",
        })
    );
    private(&read(dir, &["receipt", receipt]));
    private(&read(dir, &["receipt", receipt, "--json"]));
    let mut log = Vec::new();
    let file = fs::read_dir(dir)
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .find(|p| p.extension().is_some_and(|s| s == "gz"))
        .unwrap();
    GzDecoder::new(fs::File::open(file).unwrap())
        .read_to_end(&mut log)
        .unwrap();
    assert!(String::from_utf8_lossy(&log).contains("result"));
    private(&log);
    let digest = hex::encode(Sha256::digest(&frame));
    read(dir, &["pack", receipt, "-o", "transfer.tar.gz"]);
    for projection in ["--json", "--otlp"] {
        let local = read(
            dir,
            &["verify", receipt, "--receipt-sha256", &digest, projection],
        );
        let packed = read(
            dir,
            &[
                "verify",
                "--archive",
                "transfer.tar.gz",
                "--receipt-sha256",
                &digest,
                projection,
            ],
        );
        assert_eq!(packed, local);
        private(&local);
    }
}

#[test]
fn invalid_metadata_never_starts_a_job_or_prints_its_value() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    for field in [
        "run-note-private",
        "=run-note-private",
        "key=",
        "a b=run-note-private",
        "key=one\nrun-note-private",
        "other=run-note-private",
        "9key=value",
        &format!("{}=x", "x".repeat(65)),
        &format!("key={}", "x".repeat(1025)),
    ] {
        let out = run(
            dir,
            &[
                "--receipt",
                "invalid.bin",
                "--meta",
                "other=one",
                "--meta",
                field,
                "--",
                "touch",
                "started",
            ],
        );
        assert!(!out.status.success());
        private(&out.stderr);
        assert!(out.stdout.is_empty());
        assert_eq!(fs::read_dir(dir).unwrap().count(), 0);
    }
    let no_receipt = run(
        dir,
        &["--meta", "key=run-note-private", "--", "touch", "started"],
    );
    assert!(!no_receipt.status.success());
    private(&no_receipt.stderr);
    assert_eq!(fs::read_dir(dir).unwrap().count(), 0);
}

#[test]
fn one_bounded_map_per_receipt() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let mut fields: Vec<String> = (0..32).map(|i| format!("--meta=k{i}=v{i}")).collect();
    fields[0] = format!("--meta={}={}", "z".repeat(64), "x".repeat(1024));
    let mut args: Vec<_> = fields.iter().map(String::as_str).collect();
    args.extend(["--receipt", "max.bin", "--", "true"]);
    read(dir, &args);
    let bytes = read(dir, &["receipt", "max.bin", "--annotations"]);
    assert_eq!(
        serde_json::from_slice::<Value>(&bytes)
            .unwrap()
            .as_object()
            .unwrap()
            .len(),
        32
    );
    let mut args: Vec<_> = fields.iter().map(String::as_str).collect();
    args.extend([
        "--meta=extra=value",
        "--receipt",
        "extra.bin",
        "--",
        "touch",
        "extra-started",
    ]);
    let out = run(dir, &args);
    assert!(!out.status.success());
    assert!(!dir.join("extra.bin").exists() && !dir.join("extra-started").exists());
    read(dir, &["--receipt", "plain.bin", "--", "true"]);
    let plain = read(dir, &["receipt", "plain.bin", "--annotations"]);
    assert_eq!(serde_json::from_slice::<Value>(&plain).unwrap(), json!({}));
}

/// Ask for notes in a new session, on `terminal` when there is one.
fn interactive(dir: &Path, terminal: Option<&OwnedFd>) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_bless"));
    let terminal = terminal.map(AsRawFd::as_raw_fd);
    // SAFETY: setsid and ioctl are async-signal-safe and use no shared memory.
    unsafe {
        cmd.pre_exec(move || {
            let attached = libc::setsid() != -1
                && terminal.is_none_or(|fd| libc::ioctl(fd, libc::TIOCSCTTY as _, 0) != -1);
            attached.then_some(()).ok_or_else(io::Error::last_os_error)
        });
    }
    cmd.current_dir(dir)
        .args(["--receipt", "run.bin", "--interactive"]);
    cmd
}

#[test]
fn typed_notes_leave_standard_input_to_the_command() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let (mut near, mut far) = (-1, -1);
    // SAFETY: openpty sets both descriptors, and each one gets a single owner.
    let (mut keyboard, terminal) = unsafe {
        let none = ptr::null_mut();
        let rc = libc::openpty(&mut near, &mut far, none, ptr::null_mut(), ptr::null_mut());
        assert_eq!(rc, 0, "{}", io::Error::last_os_error());
        (fs::File::from_raw_fd(near), OwnedFd::from_raw_fd(far))
    };
    keyboard
        .write_all(b"no separator\ncase=run-note-private\nmode=$(touch unexpected)\n\n")
        .unwrap();
    // A terminal program reads what its terminal shows, and macOS ends the first
    // process of a session only after that.
    let mut screen = keyboard.try_clone().unwrap();
    thread::spawn(move || io::copy(&mut screen, &mut io::sink()));
    let mut child = interactive(dir, Some(&terminal))
        .args(["--meta", "revision=abc", "--", "cat"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    stdin.write_all(b"from the pipe\n").unwrap();
    drop(stdin);
    let out = child.wait_with_output().unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(String::from_utf8_lossy(&out.stdout).contains("from the pipe"));
    private(&out.stdout);
    private(&out.stderr);
    assert!(!dir.join("unexpected").exists());
    let notes = read(dir, &["receipt", "run.bin", "--annotations"]);
    assert_eq!(
        serde_json::from_slice::<Value>(&notes).unwrap(),
        json!({
            "revision": "abc",
            "case": "run-note-private",
            "mode": "$(touch unexpected)",
        })
    );
}

#[test]
fn questions_need_a_terminal() {
    let tmp = tempfile::tempdir().unwrap();
    let out = interactive(tmp.path(), None)
        .args(["--", "touch", "started"])
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("controlling terminal"));
    assert_eq!(fs::read_dir(tmp.path()).unwrap().count(), 0);
}
