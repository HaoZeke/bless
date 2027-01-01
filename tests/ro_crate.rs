//! A run as RO-Crate metadata: what it says about the run and what it keeps
//! back. The CI checks the same output with the validator of the RO-Crate
//! community.
#![cfg(unix)]

use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;
use std::fs;
use std::path::Path;
use std::process::{Command, Output};

const JOB_ID: &str = "471100000042";
const SOLVER: &str = "https://example.org/solver";
const CRATE: [&str; 7] = [
    "verify",
    "run.bin",
    "--ro-crate",
    "--software-url",
    SOLVER,
    "--software-version",
    "1.4.2",
];

fn bless(dir: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_bless"))
        .current_dir(dir)
        .env("SLURM_JOB_ID", JOB_ID)
        .env("SLURM_JOB_NODELIST", "secret-node")
        .args(args)
        .output()
        .unwrap()
}

fn metadata(dir: &Path, more: &[&str]) -> Value {
    let out = bless(dir, &[&CRATE[..], more].concat());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{stderr}");
    serde_json::from_slice(&out.stdout).unwrap()
}

fn entity<'a>(metadata: &'a Value, id: &Value) -> &'a Value {
    let graph = metadata["@graph"].as_array().unwrap();
    let mut found = graph.iter().filter(|entity| entity["@id"] == *id);
    let first = found.next().unwrap_or_else(|| panic!("no entity {id}"));
    assert!(found.next().is_none(), "{id} is there twice");
    first
}

/// The ids that the entities of `metadata` point to.
fn references(metadata: &Value) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    for entity in metadata["@graph"].as_array().unwrap() {
        for value in entity.as_object().unwrap().values() {
            let list = value
                .as_array()
                .map_or(std::slice::from_ref(value), Vec::as_slice);
            out.extend(
                list.iter()
                    .filter_map(|v| Some(v["@id"].as_str()?.to_string())),
            );
        }
    }
    out
}

#[test]
fn a_run_is_described_with_its_logs_and_its_outcome() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let script = "echo out; echo err >&2; exit 3";
    let run = [
        "--label",
        "case 7",
        "--split",
        "--receipt",
        "run.bin",
        "--meta",
        "why=secret-note",
    ];
    let captured = bless(dir, &[&run[..], &["--", "/bin/sh", "-c", script]].concat());
    assert_eq!(captured.status.code(), Some(3));

    let crate_json = metadata(dir, &[]);
    let root = entity(&crate_json, &json!("./"));
    assert_eq!(root["name"], "case 7: run of sh");
    assert_eq!(
        root["conformsTo"]["@id"],
        "https://w3id.org/ro/wfrun/process/0.6"
    );
    assert_eq!(root["license"], "No license is stated for this run.");
    let action = entity(&crate_json, &root["mentions"]["@id"]);
    assert_eq!(action["@type"], "CreateAction");
    assert_eq!(action["description"], format!("/bin/sh -c '{script}'"));
    assert_eq!(
        action["actionStatus"],
        "http://schema.org/FailedActionStatus"
    );
    assert_eq!(action["error"], "exit code 3");
    let software = entity(&crate_json, &action["instrument"]["@id"]);
    assert_eq!(software["name"], "sh");
    assert_eq!(software["url"], SOLVER);
    assert_eq!(software["version"], "1.4.2");
    let pin = hex::encode(Sha256::digest(fs::read(dir.join("run.bin")).unwrap()));
    assert_eq!(
        entity(&crate_json, &action["identifier"]["@id"])["value"],
        pin
    );

    assert_eq!(action["result"], root["hasPart"]);
    let names: Vec<_> = root["hasPart"]
        .as_array()
        .unwrap()
        .iter()
        .map(|part| {
            let file = entity(&crate_json, &part["@id"]);
            let path = file["@id"].as_str().unwrap().replace("%20", " ");
            let bytes = fs::read(dir.join(path)).unwrap();
            assert_eq!(file["@type"], "File");
            assert_eq!(file["contentSize"], bytes.len().to_string());
            assert_eq!(file["sha256"], hex::encode(Sha256::digest(&bytes)));
            file["name"].as_str().unwrap()
        })
        .collect();
    assert_eq!(names, ["Standard output", "Standard error"]);

    for id in references(&crate_json) {
        if id != "https://w3id.org/ro/crate/1.3" {
            entity(&crate_json, &json!(id));
        }
    }

    let receipt = bless(dir, &["receipt", "run.bin", "--json"]);
    let receipt: Value = serde_json::from_slice(&receipt.stdout).unwrap();
    let text = crate_json.to_string();
    for private in [
        receipt["hostname"].as_str().unwrap(),
        "secret-",
        JOB_ID,
        "run.bin",
    ] {
        assert!(!text.contains(private), "{private} in {text}");
    }
}

#[test]
fn a_license_is_a_link_or_a_sentence() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    assert!(bless(dir, &["--receipt", "run.bin", "--", "true"])
        .status
        .success());

    let url = "https://spdx.org/licenses/CC-BY-4.0";
    let linked = metadata(dir, &["--license", url]);
    let root = entity(&linked, &json!("./"));
    assert_eq!(root["license"]["@id"], url);
    assert_eq!(entity(&linked, &json!(url))["@type"], "CreativeWork");
    assert_eq!(root["name"], "Run of true");
    let action = entity(&linked, &root["mentions"]["@id"]);
    assert_eq!(
        action["actionStatus"],
        "http://schema.org/CompletedActionStatus"
    );
    assert!(action.get("error").is_none());

    let said = metadata(dir, &["--license", "Ask the group before reuse."]);
    assert_eq!(
        entity(&said, &json!("./"))["license"],
        "Ask the group before reuse."
    );
}

#[test]
fn a_changed_log_gives_no_crate() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let run = [
        "-o",
        "run.log.gz",
        "--receipt",
        "run.bin",
        "--",
        "echo",
        "hi",
    ];
    assert!(bless(dir, &run).status.success());
    fs::write(dir.join("run.log.gz"), "changed").unwrap();
    let out = bless(dir, &CRATE);
    assert_eq!(out.status.code(), Some(1));
    assert!(out.stdout.is_empty());
}

#[test]
fn a_crate_describes_the_directory_of_the_receipt() {
    let tmp = tempfile::tempdir().unwrap();
    for (before, after) in [
        (&[][..], &["--json"][..]),
        (&[], &["--otlp"]),
        (&[], &["--archive"]),
        (&[], &["--dir", "logs"]),
        (&["--dir", "logs"], &[]),
    ] {
        let args = [before, &CRATE, after].concat();
        assert_eq!(bless(tmp.path(), &args).status.code(), Some(2), "{args:?}");
    }
    // The program of a crate has to have both, and they have no use without it.
    for args in [
        &CRATE[..3],
        &CRATE[..5],
        &["verify", "run.bin", "--license", "MIT"],
    ] {
        assert_eq!(bless(tmp.path(), args).status.code(), Some(2), "{args:?}");
    }
}
