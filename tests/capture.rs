//! Exercise local capture and verification through the installed command surface.
#![cfg(unix)]

use sha2::{Digest, Sha256};
use std::fs;
use std::path::Path;
use std::process::{Command, Output, Stdio};
use std::{thread, time::Duration};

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
    let digest = hex::encode(Sha256::digest(fs::read(dir.join("run.bin")).unwrap()));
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
    let out = capture(
        dir,
        &["--split", "-o", "before/a.log.gz"],
        "echo hi; echo err >&2",
    );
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

#[test]
fn receipt_destination_is_exclusive_before_and_after_the_run() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    for (receipt, output) in [
        ("./run.bin", "run.bin"),
        ("./part_stderr.log.gz", "part.log.gz"),
        ("./part_stdout.log.gz", "part.log.gz"),
    ] {
        let mut cmd = bless(dir);
        if output == "part.log.gz" {
            cmd.arg("--split");
        }
        let out = cmd
            .args([
                "--receipt",
                receipt,
                "-o",
                output,
                "--",
                "sh",
                "-c",
                "touch ran",
            ])
            .output()
            .unwrap();
        assert!(!out.status.success());
        assert!(!dir.join("ran").exists());
        assert_eq!(fs::read_dir(dir).unwrap().count(), 0);
    }
    let path = dir.join("run.bin");
    let out = capture(dir, &["-o", "first.gz"], "printf first > run.bin");
    assert!(!out.status.success());
    assert_eq!(fs::read(&path).unwrap(), b"first");
    let out = capture(dir, &["-o", "second.gz"], "touch ran");
    assert!(!out.status.success());
    assert_eq!(fs::read(&path).unwrap(), b"first");
    assert!(!dir.join("ran").exists());
    assert!(!dir.join("second.gz").exists());
}

#[test]
fn logs_and_receipts_stay_private_with_a_permissive_umask() {
    use std::os::unix::fs::PermissionsExt;

    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let out = Command::new("sh")
        .current_dir(dir)
        .args([
            "-c",
            "umask 000; exec \"$@\"",
            "sh",
            env!("CARGO_BIN_EXE_bless"),
        ])
        .args([
            "--receipt",
            "run.bin",
            "--split",
            "-o",
            "r.gz",
            "--",
            "true",
        ])
        .output()
        .unwrap();
    success(&out);
    for f in ["run.bin", "r_stdout.log.gz", "r_stderr.log.gz"] {
        let mode = fs::metadata(dir.join(f)).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }
}

#[test]
fn an_oversized_line_is_omitted_in_full_and_the_next_line_is_drained() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let out = capture(
        dir,
        &["-o", "run.gz"],
        "printf 'private-prefix'; head -c 1048577 /dev/zero | tr '\\000' x; printf 'private-suffix\\nkept\\n'",
    );
    assert!(!out.status.success());
    assert!(!dir.join("run.bin").exists());
    let text = String::from_utf8(out.stdout).unwrap();
    assert!(text.contains("kept"));
    assert!(!text.contains("private-"));
    assert!(text.len() < 4096);
    assert!(String::from_utf8_lossy(&out.stderr).contains("incomplete"));
}

#[test]
fn a_pipe_still_open_after_the_child_exits_cannot_produce_a_complete_receipt() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let out = capture(dir, &["-o", "run.gz"], "sleep 1 & echo started; exit 0");
    assert!(!out.status.success());
    assert!(!dir.join("run.bin").exists());
    assert!(String::from_utf8_lossy(&out.stderr).contains("incomplete"));
}

#[test]
fn a_slow_reader_of_the_output_costs_no_line() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let child = bless(dir)
        .args(["--receipt", "run.bin", "-o", "run.gz", "--", "seq", "5000"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    // The command ends at once, and bless waits until its own output is read.
    thread::sleep(Duration::from_secs(1));
    let out = child.wait_with_output().unwrap();
    success(&out);
    let text = String::from_utf8(out.stdout).unwrap();
    assert_eq!(text.matches(" INFO] ").count(), 5000);
    success(&verify(dir, &[]));
}

#[test]
fn a_lost_log_cannot_be_replaced_by_a_different_file_at_finish() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let out = capture(
        dir,
        &["-o", "run.gz"],
        "mv run.gz old.gz; echo other > run.gz; echo one",
    );
    assert!(!out.status.success());
    assert!(!dir.join("run.bin").exists());
    assert_eq!(fs::read(dir.join("run.gz")).unwrap(), b"other\n");
}

#[test]
fn rotation_is_per_stream_and_every_segment_is_queryable() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let out = capture(
        dir,
        &["--split", "--rotate-bytes", "1"],
        "printf 'first\\nsecond\\n'; printf 'third\\nfourth\\n' >&2",
    );
    success(&out);
    let checked = verify(dir, &[]);
    success(&checked);
    let run: serde_json::Value = serde_json::from_slice(&checked.stdout).unwrap();
    let logs = run["logs"].as_array().unwrap();
    let id = run["run_uuid"].as_str().unwrap();
    let show = bless(dir).args(["show", id]).output().unwrap();
    success(&show);
    let rows = String::from_utf8(show.stdout).unwrap();
    assert_eq!(rows.lines().count(), logs.len() + 1);
    let mut rendered = String::new();
    for log in logs {
        use std::io::Read;
        let name = log["name"].as_str().unwrap();
        assert!(rows.contains(name));
        let file = fs::File::open(dir.join(name)).unwrap();
        let mut text = String::new();
        flate2::read::GzDecoder::new(file)
            .read_to_string(&mut text)
            .unwrap();
        assert_eq!(text.lines().count(), 1);
        rendered.push_str(&text);
    }
    for word in ["first", "second", "third", "fourth"] {
        assert_eq!(rendered.matches(word).count(), 1);
    }
    for stream in ["stdout", "stderr"] {
        assert!(rows.contains(&format!("_{stream}.part000002.log.gz")));
    }
    let dest = dir.join("copies");
    fs::create_dir(&dest).unwrap();
    success(
        &bless(&dest)
            .arg("--dir")
            .arg(dir)
            .args(["fetch", id])
            .output()
            .unwrap(),
    );
    assert_eq!(fs::read_dir(&dest).unwrap().count(), logs.len());
    let missing = dir.join(format!("run_{id}_stdout.part000002.log.gz"));
    fs::remove_file(&missing).unwrap();
    reject(&verify(dir, &[]));
}

#[test]
fn a_blocked_rotation_keeps_both_streams_readable_and_omits_the_receipt() {
    use std::io::Read;
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let occupied = dir.join("r_stdout.part000002.log.gz");
    fs::write(&occupied, b"existing").unwrap();
    let out = capture(
        dir,
        &["--split", "-o", "r.log.gz", "--rotate-bytes", "1"],
        "echo first; echo next; echo other >&2",
    );
    assert!(!out.status.success());
    assert!(!dir.join("run.bin").exists());
    assert_eq!(fs::read(&occupied).unwrap(), b"existing");
    for (stream, word) in [("stdout", "first"), ("stderr", "other")] {
        let path = dir.join(format!("r_{stream}.log.gz"));
        let mut text = String::new();
        flate2::read::GzDecoder::new(fs::File::open(path).unwrap())
            .read_to_string(&mut text)
            .unwrap();
        assert!(text.contains(word));
    }
}

#[test]
fn reject_env_masks_that_cannot_match_a_single_text_line_before_capture() {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;

    for value in [
        b"sample-a\nsample-b".as_slice(),
        b"sample-a\rsample-b",
        b"sample-a\xffsample-b",
    ] {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let out = bless(dir)
            .args(["--redact-env", "MASK", "--receipt", "run.bin"])
            .args(["--", "touch", "ran"])
            .env("MASK", OsStr::from_bytes(value))
            .output()
            .unwrap();
        reject(&out);
        let error = String::from_utf8(out.stderr).unwrap();
        assert!(error.contains("--redact-env") && error.contains("MASK"));
        assert!(!error.contains("sample-"));
        assert_eq!(fs::read_dir(dir).unwrap().count(), 0);
    }
}

#[test]
fn empty_and_unset_environment_masks_are_harmless() {
    let tmp = tempfile::tempdir().unwrap();
    let out = bless(tmp.path())
        .args(["--redact-env", "EMPTY", "--redact-env", "ABSENT"])
        .args(["--receipt", "run.bin", "--", "echo", "test-line"])
        .env("EMPTY", "")
        .env_remove("ABSENT")
        .output()
        .unwrap();
    success(&out);
    assert!(String::from_utf8(out.stdout).unwrap().contains("test-line"));
    success(&verify(tmp.path(), &[]));
}

#[test]
fn capture_settings_are_explicit_strict_and_preserve_all_redactions() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let config = dir.join("bless.json");
    fs::write(
        &config,
        r#"{"label":"default","dir":"logs","split":true,"redact_env":["ALPHA"],"scrub_env":["GAMMA"]}"#,
    )
    .unwrap();
    success(&bless(dir).args(["-o", "-", "--", "true"]).output().unwrap());
    assert!(!dir.join("logs").exists());
    let out = bless(dir)
        .args([
            "--config",
            "bless.json",
            "--label",
            "chosen",
            "--redact-env",
            "BETA",
            "--receipt",
            "run.bin",
        ])
        .args([
            "--",
            "sh",
            "-c",
            "echo \"$ALPHA $BETA $GAMMA\"; test -z \"$GAMMA\" && echo gone",
        ])
        .env("ALPHA", "first-value")
        .env("BETA", "second-value")
        .env("GAMMA", "third-value")
        .output()
        .unwrap();
    success(&out);
    let text = String::from_utf8(out.stdout).unwrap();
    assert!(text.contains("gone"));
    assert!(!text.contains("-value"));
    let out = verify(dir, &["--dir", "logs"]);
    success(&out);
    let run: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    let logs = run["logs"].as_array().unwrap();
    assert_eq!(logs.len(), 2);
    assert!(logs
        .iter()
        .all(|log| log["name"].as_str().unwrap().starts_with("chosen_")));
    for body in [
        r#"{"args":["touch","ran"]}"#,
        r#"{"command":"touch ran"}"#,
        r#"{"redact_en":["ALPHA"]}"#,
        r#"{"rotate_bytes":0}"#,
        r#"{"split":true,"split":false}"#,
    ] {
        fs::write(&config, body).unwrap();
        let out = bless(dir)
            .args(["--config", "bless.json", "--", "touch", "ran"])
            .output()
            .unwrap();
        assert!(!out.status.success());
        assert!(!dir.join("ran").exists());
    }
}

#[test]
fn an_offline_bundle_contains_only_pinned_files_and_can_be_rechecked() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    success(&capture(
        dir,
        &["--split", "-o", "run.gz"],
        "echo hello; echo world >&2",
    ));
    let bytes = fs::read(dir.join("run.bin")).unwrap();
    let digest = hex::encode(Sha256::digest(&bytes));
    fs::write(dir.join("unrelated"), b"other").unwrap();
    let pack = |name: &str| {
        bless(dir)
            .args([
                "pack",
                "run.bin",
                "--receipt-sha256",
                &digest,
                "--job-id",
                "4123",
                "-o",
                name,
            ])
            .output()
            .unwrap()
    };
    success(&pack("bundle.tar.gz"));
    let bundle = fs::read(dir.join("bundle.tar.gz")).unwrap();
    reject(&pack("bundle.tar.gz"));
    success(&pack("another.tar.gz"));
    assert_eq!(bundle, fs::read(dir.join("another.tar.gz")).unwrap());
    let dest = dir.join("unpacked");
    fs::create_dir(&dest).unwrap();
    success(
        &Command::new("tar")
            .current_dir(&dest)
            .args(["-xzf", "../bundle.tar.gz"])
            .output()
            .unwrap(),
    );
    assert_eq!(fs::read_dir(&dest).unwrap().count(), 3);
    assert_eq!(fs::read(dest.join("run.bin")).unwrap(), bytes);
    success(&verify(&dest, &["--receipt-sha256", &digest]));
    fs::write(dir.join("run_stdout.log.gz"), b"changed").unwrap();
    reject(&pack("broken.tar.gz"));
    assert!(!dir.join("broken.tar.gz").exists());
}

#[test]
fn cli_diagnostics_keep_argv_in_the_private_receipt_only() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let out = bless(dir)
        .args([
            "--receipt",
            "run.bin",
            "-o",
            "run.gz",
            "--",
            "true",
            "argument-only-marker",
        ])
        .output()
        .unwrap();
    success(&out);
    assert!(!String::from_utf8_lossy(&out.stdout).contains("argument-only-marker"));
    let result = bless(dir)
        .args(["receipt", "run.bin", "--json"])
        .output()
        .unwrap();
    success(&result);
    let receipt: serde_json::Value = serde_json::from_slice(&result.stdout).unwrap();
    assert_eq!(receipt["args"][0], "argument-only-marker");
    let result = verify(dir, &[]);
    success(&result);
    assert!(!String::from_utf8_lossy(&result.stdout).contains("argument-only-marker"));
}

#[test]
fn a_line_at_the_limit_allows_crlf_and_a_final_unterminated_line() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let out = capture(
        dir,
        &["-o", "run.gz"],
        "head -c 1048576 /dev/zero | tr '\\000' x; printf '\\r\\nkept'",
    );
    success(&out);
    let text = String::from_utf8(out.stdout).unwrap();
    assert!(text.contains(&"x".repeat(1048576)));
    assert!(!text.contains('\r'));
    assert!(text.contains("kept"));
    success(&verify(dir, &[]));
}

#[test]
fn an_array_task_step_and_run_must_match_the_same_receipt() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let out = bless(dir)
        .args([
            "--receipt",
            "run.bin",
            "--label",
            "sample",
            "-o",
            "run.gz",
            "--",
            "true",
        ])
        .env("SLURM_JOB_ID", "451")
        .env("SLURM_ARRAY_JOB_ID", "450")
        .env("SLURM_ARRAY_TASK_ID", "3")
        .env("SLURM_STEP_ID", "batch")
        .env("SLURM_JOB_NODELIST", "private-nodes")
        .output()
        .unwrap();
    success(&out);
    let pins = [
        "--job-id",
        "451",
        "--array-job-id",
        "450",
        "--array-task-id",
        "3",
        "--step-id",
        "batch",
    ];
    let out = verify(dir, &pins);
    success(&out);
    let summary: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(summary["summary_version"], 1);
    assert_eq!(summary["array_job_id"], "450");
    assert_eq!(summary["array_task_id"], "3");
    assert_eq!(summary["step_id"], "batch");
    assert_eq!(summary["label"], "sample");
    assert!(summary["duration_ms"].is_u64());
    assert!(summary["started_at"].is_string());
    assert!(summary["finished_at"].is_string());
    assert!(!String::from_utf8_lossy(&out.stdout).contains("private-nodes"));
    success(&verify(
        dir,
        &["--run-uuid", summary["run_uuid"].as_str().unwrap()],
    ));
    for flag in [
        "--array-job-id",
        "--array-task-id",
        "--step-id",
        "--run-uuid",
    ] {
        reject(&verify(dir, &[flag, "other"]));
    }
}

#[test]
fn working_directory_and_log_directory_are_independent() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    fs::create_dir(dir.join("worker")).unwrap();
    fs::write(
        dir.join("settings.json"),
        r#"{"cwd":"worker","dir":"logs","label":"sample"}"#,
    )
    .unwrap();
    let out = bless(dir)
        .args([
            "--config",
            "settings.json",
            "--receipt",
            "run.bin",
            "--",
            "touch",
            "ran",
        ])
        .output()
        .unwrap();
    success(&out);
    assert!(dir.join("worker/ran").exists());
    assert!(!dir.join("ran").exists());
    assert!(!dir.join("worker/logs").exists());
    success(&verify(dir, &["--dir", "logs"]));
}
