//! Verify transported runs without creating files from archive members.
#![cfg(unix)]

use std::fs;
use std::io::{Read, Write};
use std::path::Path;
use std::process::{Command, Output};

use flate2::{read::GzDecoder, write::GzEncoder, Compression};
use sha2::{Digest, Sha256};

fn bless(dir: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_bless"))
        .current_dir(dir)
        .args(args)
        .env("SLURM_JOB_ID", "749")
        .output()
        .unwrap()
}

fn success(out: Output) -> Vec<u8> {
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    out.stdout
}

fn pack(dir: &Path, receipt: &str, flags: &[&str]) -> Vec<u8> {
    let mut args = vec!["--receipt", receipt, "--split"];
    args.extend_from_slice(flags);
    args.extend([
        "--",
        "sh",
        "-c",
        "printf 'a\\nb\\n'; printf 'c\\nd\\n' >&2; exit 7",
    ]);
    assert_eq!(bless(dir, &args).status.code(), Some(7));
    success(bless(dir, &["pack", receipt, "-o", "packed.gz"]));
    fs::read(dir.join("packed.gz")).unwrap()
}

fn reject(dir: &Path, bytes: &[u8], flags: &[&str]) {
    fs::write(dir.join("received.gz"), bytes).unwrap();
    let mut args = vec!["verify", "--archive", "received.gz", "--otlp"];
    args.extend_from_slice(flags);
    let out = bless(dir, &args);
    assert!(!out.status.success());
    assert!(out.stdout.is_empty());
    assert_eq!(fs::read_dir(dir).unwrap().count(), 1);
}

#[test]
fn transferred_run_preserves_all_summaries_and_pins() {
    let receipt = format!("{}.bin", "run".repeat(40));
    let source = tempfile::tempdir().unwrap();
    let dir = source.path();
    let bytes = pack(dir, &receipt, &["--rotate-bytes", "1", "--label", "solve"]);
    let digest = hex::encode(Sha256::digest(fs::read(dir.join(&receipt)).unwrap()));
    let local = |args: &[&str]| {
        let mut cmd = vec!["verify", receipt.as_str()];
        cmd.extend_from_slice(args);
        success(bless(dir, &cmd))
    };
    let json = local(&["--json"]);
    let otlp = local(&["--otlp"]);
    let text = local(&[]);
    let run: serde_json::Value = serde_json::from_slice(&json).unwrap();
    assert_eq!(run["exit_code"], 7);
    assert!(run["logs"].as_array().unwrap().len() > 2);
    drop(source);

    let dest = tempfile::tempdir().unwrap();
    let dir = dest.path();
    fs::write(dir.join("received.gz"), &bytes).unwrap();
    let uuid = run["run_uuid"].as_str().unwrap();
    let mut args = vec![
        "verify",
        "--archive",
        "received.gz",
        "--receipt-sha256",
        &digest,
        "--job-id",
        "749",
        "--run-uuid",
        uuid,
    ];
    assert_eq!(success(bless(dir, &args)), text);
    args.push("--json");
    assert_eq!(success(bless(dir, &args)), json);
    args.pop();
    args.push("--otlp");
    assert_eq!(success(bless(dir, &args)), otlp);
    reject(dir, &bytes, &["--receipt-sha256", &"0".repeat(64)]);
    reject(dir, &bytes, &["--job-id", "750"]);
    reject(
        dir,
        &bytes,
        &["--run-uuid", "c01dcc58-11ba-4cdf-8244-dca3a25104bb"],
    );
    reject(dir, &bytes, &["--dir", "."]);
}

fn decompress(bytes: &[u8]) -> Vec<u8> {
    let mut tar = Vec::new();
    GzDecoder::new(bytes).read_to_end(&mut tar).unwrap();
    tar
}

fn compress(bytes: &[u8]) -> Vec<u8> {
    let mut gzip = GzEncoder::new(Vec::new(), Compression::fast());
    gzip.write_all(bytes).unwrap();
    gzip.finish().unwrap()
}

#[test]
fn only_one_complete_run_is_allowed() {
    let source = tempfile::tempdir().unwrap();
    let packed = pack(source.path(), "run.bin", &["-o", "run.gz"]);
    let dest = tempfile::tempdir().unwrap();
    let dir = dest.path();
    let check = |bytes: &[u8]| reject(dir, bytes, &[]);
    let mut crc = packed.clone();
    crc[packed.len() - 8] ^= 1;
    check(&crc);
    check(&packed[..packed.len() - 1]);
    check(&[packed.as_slice(), b"tail"].concat());
    check(&[packed.as_slice(), &packed].concat());
    let tar = decompress(&packed);
    check(&compress(&tar[..tar.len() - 512]));
    check(&compress(&[tar.as_slice(), &[0; 512]].concat()));
    let mut archive = tar::Archive::new(tar.as_slice());
    let entries: Vec<_> = archive
        .entries()
        .unwrap()
        .map(|entry| {
            let mut entry = entry.unwrap();
            let mut bytes = Vec::new();
            entry.read_to_end(&mut bytes).unwrap();
            (entry.header().clone(), bytes)
        })
        .collect();
    assert_eq!(entries.len(), 3);
    let bundle = |members: &[(tar::Header, Vec<u8>)]| {
        let mut writer = tar::Builder::new(Vec::new());
        for (header, data) in members {
            let mut h = header.clone();
            h.set_size(data.len() as u64);
            h.set_cksum();
            writer.append(&h, data.as_slice()).unwrap();
        }
        compress(&writer.into_inner().unwrap())
    };
    fs::write(dir.join("received.gz"), bundle(&entries)).unwrap();
    success(bless(dir, &["verify", "--archive", "received.gz"]));
    check(&bundle(&entries[..2]));
    let mut extra = entries.clone();
    extra.push(entries[1].clone());
    check(&bundle(&extra));
    let mut switched = entries.clone();
    switched.swap(1, 2);
    check(&bundle(&switched));
    let mut altered = entries.clone();
    altered[2].1[0] ^= 1;
    check(&bundle(&altered));
    let mut renamed = entries.clone();
    renamed[1].0.set_path("other.gz").unwrap();
    check(&bundle(&renamed));
    let mut link = entries.clone();
    link[0].0.set_entry_type(tar::EntryType::Symlink);
    link[0].0.set_link_name("elsewhere").unwrap();
    check(&bundle(&link));
    let mut nested = entries.clone();
    nested[0].0.set_path("dir/run.bin").unwrap();
    check(&bundle(&nested));
    let mut enlarged = entries;
    enlarged[0].1.resize(65537, 0);
    check(&bundle(&enlarged));
}

/// A global directory may precede the subcommand or follow it.
#[test]
fn an_archive_and_a_directory_are_incompatible_in_either_order() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    pack(dir, "run.bin", &["-o", "run.gz"]);
    for args in [
        ["--dir", ".", "verify", "--archive", "packed.gz"],
        ["verify", "--archive", "packed.gz", "--dir", "."],
    ] {
        let out = bless(dir, &args);
        assert_eq!(out.status.code(), Some(2));
        assert!(out.stdout.is_empty());
    }
}
