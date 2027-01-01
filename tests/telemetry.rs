//! Check the handoff between child processes, receipts and OTLP log consumers.
#![cfg(unix)]

use serde_json::Value;
use sha2::{Digest, Sha256};
use std::fs;
use std::path::Path;
use std::process::Command;

fn bless(dir: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_bless"));
    cmd.current_dir(dir).env_remove("BLESS_RUN_UUID");
    cmd
}

fn field<'a>(event: &'a Value, key: &str) -> &'a Value {
    let matches: Vec<_> = event["attributes"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|attr| attr["key"] == key)
        .collect();
    assert_eq!(matches.len(), 1, "{key}");
    &matches[0]["value"]
}

#[test]
fn export_one_private_run_as_one_otlp_request() {
    for (status, level, severity) in [(0, 9, "INFO"), (7, 17, "ERROR")] {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let captured = bless(dir)
            .args([
                "--label",
                "private-label",
                "--receipt",
                "receipt.bin",
                "--split",
            ])
            .args(["--export-run-uuid", "--", "sh", "-c"])
            .arg(format!(
                "printf %s \"$BLESS_RUN_UUID\" > actual; echo private-line; exit {status}"
            ))
            .env("BLESS_RUN_UUID", "parent")
            .env("SLURM_JOB_ID", "44")
            .env("SLURM_ARRAY_JOB_ID", "40")
            .env("SLURM_ARRAY_TASK_ID", "4")
            .env("SLURM_STEP_ID", "batch")
            .env("SLURM_JOB_PARTITION", "private-partition")
            .output()
            .unwrap();
        assert_eq!(captured.status.code(), Some(status));
        let id = fs::read_to_string(dir.join("actual")).unwrap();
        uuid::Uuid::parse_str(&id).unwrap();
        let pin = hex::encode(Sha256::digest(fs::read(dir.join("receipt.bin")).unwrap()));
        let args = [
            "verify",
            "receipt.bin",
            "--job-id",
            "44",
            "--run-uuid",
            &id,
            "--receipt-sha256",
            &pin,
            "--otlp",
        ];
        let out = bless(dir).args(args).output().unwrap();
        assert!(out.status.success(), "{:?}", out.stderr);
        let text = String::from_utf8(out.stdout).unwrap();
        assert_eq!(text.lines().count(), 1);
        for private in [
            "private-", ".log.gz", "actual", "SLURM_", "hostname", "command",
        ] {
            assert!(!text.contains(private));
        }
        let body: Value = serde_json::from_str(&text).unwrap();
        let resource_logs = body["resourceLogs"].as_array().unwrap();
        assert_eq!(resource_logs.len(), 1);
        let scope_logs = resource_logs[0]["scopeLogs"].as_array().unwrap();
        assert_eq!(scope_logs.len(), 1);
        let logs = scope_logs[0]["logRecords"].as_array().unwrap();
        assert_eq!(logs.len(), 1);
        let event = &logs[0];
        assert_eq!(event["eventName"], "bless.run.finished");
        assert_eq!(event["severityNumber"], level);
        assert_eq!(event["severityText"], severity);
        assert!(event.get("traceId").is_none() && event.get("spanId").is_none());
        assert!(
            event["timeUnixNano"]
                .as_str()
                .unwrap()
                .parse::<u64>()
                .unwrap()
                > 0
        );
        assert_eq!(field(event, "bless.run.id")["stringValue"], id);
        assert_eq!(field(event, "bless.receipt.sha256")["stringValue"], pin);
        assert_eq!(
            field(event, "log.record.uid")["stringValue"],
            format!("bless.run.finished:{pin}")
        );
        assert_eq!(
            field(event, "process.exit.code")["intValue"],
            status.to_string()
        );
        assert_eq!(field(event, "bless.log.count")["intValue"], "2");
        for (key, value) in [
            ("bless.slurm.job.id", "44"),
            ("bless.slurm.array.job.id", "40"),
            ("bless.slurm.array.task.id", "4"),
            ("bless.slurm.step.id", "batch"),
        ] {
            assert_eq!(field(event, key)["stringValue"], value);
        }
        assert_eq!(
            bless(dir).args(args).output().unwrap().stdout,
            text.as_bytes()
        );
        for extra in ["--json", "--otlp"] {
            let refusal = bless(dir).args(args).arg(extra).output().unwrap();
            assert!(!refusal.status.success() && refusal.stdout.is_empty());
        }
        let log = fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().path())
            .find(|p| p.extension().is_some_and(|ext| ext == "gz"))
            .unwrap();
        fs::write(log, b"changed").unwrap();
        let altered = bless(dir).args(args).output().unwrap();
        assert!(!altered.status.success() && altered.stdout.is_empty());
    }
}

#[test]
fn exporting_an_attempt_id_is_explicit_and_conflicting_settings_stop_before_spawn() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let shell = ["--", "sh", "-c", "printf %s \"$BLESS_RUN_UUID\" > actual"];
    let run = bless(dir).args(["-o", "-"]).args(shell).output().unwrap();
    assert!(run.status.success());
    assert_eq!(fs::read(dir.join("actual")).unwrap(), b"");
    fs::write(dir.join("cfg.json"), r#"{"export_run_uuid":true}"#).unwrap();
    for flag in ["--scrub-env", "--redact-env"] {
        let out = bless(dir)
            .args(["--config", "cfg.json", flag, "BLESS_RUN_UUID"])
            .args(["--", "touch", "ran"])
            .output()
            .unwrap();
        assert!(!out.status.success());
        assert!(!dir.join("ran").exists());
    }
    let run = bless(dir)
        .args(["--config", "cfg.json", "--receipt", "run.bin"])
        .args(shell)
        .output()
        .unwrap();
    assert!(run.status.success());
    let uuid = fs::read_to_string(dir.join("actual")).unwrap();
    let result = bless(dir)
        .args(["verify", "run.bin", "--run-uuid", &uuid, "--json"])
        .output()
        .unwrap();
    assert!(result.status.success());
    assert_eq!(
        serde_json::from_slice::<Value>(&result.stdout).unwrap()["run_uuid"],
        uuid
    );
}
