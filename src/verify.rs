//! Check local artifacts against the original receipt bytes.
//!
//! A digest supplied from a trusted source pins the receipt. A matching file
//! alone establishes consistency, without authenticating the issuer.

use std::collections::HashSet;
use std::path::Path;

use sha2::{Digest, Sha256};

use crate::error::BlessError;
use crate::receipt::{self, hex_sha256, RunReceipt, StreamKind};
use crate::safe_fs;

pub(crate) struct CheckedRun {
    receipt: RunReceipt,
    digest: String,
}

impl CheckedRun {
    fn job_id(&self) -> Option<&str> {
        self.receipt
            .slurm
            .as_ref()
            .map(|s| s.job_id.as_str())
            .filter(|id| !id.is_empty())
    }

    pub(crate) fn print(&self, json: bool) {
        if json {
            let logs: Vec<_> = self
                .receipt
                .logs
                .iter()
                .map(|log| {
                    serde_json::json!({
                        "name": log.path,
                        "stream": log.stream.as_str(),
                        "size_bytes": log.size_bytes,
                        "sha256": hex_sha256(&log.sha256),
                    })
                })
                .collect();
            println!(
                "{}",
                serde_json::json!({
                    "receipt_sha256": self.digest,
                    "run_uuid": self.receipt.run_uuid,
                    "job_id": self.job_id(),
                    "exit_code": self.receipt.exit_code,
                    "logs": logs,
                })
            );
        } else {
            println!("receipt_sha256\t{}", self.digest);
            println!("run_uuid\t{}", self.receipt.run_uuid);
            println!("job_id\t{}", self.job_id().unwrap_or("-"));
            println!("exit_code\t{}", self.receipt.exit_code);
            for log in &self.receipt.logs {
                println!(
                    "log\t{}\t{}\t{}\t{}",
                    log.stream.as_str(),
                    log.size_bytes,
                    hex_sha256(&log.sha256),
                    log.path,
                );
            }
        }
    }
}

/// Resolve only the filename inside the operator-selected directory. A receipt
/// can describe a different machine or an installation that no longer exists.
fn local_name(path: &str) -> Result<&str, BlessError> {
    let name = Path::new(path)
        .file_name()
        .and_then(|s| s.to_str())
        .filter(|s| !s.chars().any(char::is_control) && !s.contains('\\'))
        .ok_or_else(|| BlessError::Config("invalid log filename in receipt".into()))?;
    if !path.ends_with(name) {
        return Err(BlessError::Config("expected a file in receipt".into()));
    }
    Ok(name)
}

pub(crate) fn check(
    path: &Path,
    dir: Option<&Path>,
    job_id: Option<&str>,
    expected: Option<&str>,
) -> Result<CheckedRun, BlessError> {
    let bytes = safe_fs::read_bounded_nofollow(path, receipt::MAX_RECEIPT_BYTES)?;
    let digest = hex_sha256(&Sha256::digest(&bytes).into());
    if expected.is_some_and(|pin| !digest.eq_ignore_ascii_case(pin)) {
        return Err(BlessError::Config("receipt SHA-256 mismatch".into()));
    }
    let mut run = CheckedRun {
        receipt: receipt::decode_receipt(&bytes)?,
        digest,
    };
    if job_id.is_some() && run.job_id() != job_id {
        return Err(BlessError::Config("Slurm job ID mismatch".into()));
    }
    if run.job_id().is_some_and(|id| id.chars().any(char::is_control)) {
        return Err(BlessError::Config("invalid Slurm job ID".into()));
    }
    let dir = dir.or_else(|| path.parent()).unwrap_or(Path::new("."));
    let mut seen = HashSet::new();
    let mut streams: [Option<(String, usize)>; 3] = [None, None, None];
    for log in &mut run.receipt.logs {
        let name = local_name(&log.path)?.to_string();
        if !seen.insert(name.clone()) {
            return Err(BlessError::Config("duplicate log filename".into()));
        }
        let slot = match log.stream {
            StreamKind::Combined => 0,
            StreamKind::Stdout => 1,
            StreamKind::Stderr => 2,
        };
        let (first, count) = streams[slot].get_or_insert_with(|| (name.clone(), 0));
        *count += 1;
        if crate::storage_backends::gzip::part_path(Path::new(first), *count) != Path::new(&name) {
            return Err(BlessError::Config("missing or out-of-order log part".into()));
        }
        log.path = name;
    }
    if !matches!(
        streams,
        [Some(_), None, None] | [None, Some(_), Some(_)]
    ) {
        return Err(BlessError::Config(
            "expected a combined log or a pair of split logs".into(),
        ));
    }
    for log in &run.receipt.logs {
        let (size, hash) = receipt::sha256_file_nofollow(&dir.join(&log.path))?;
        if size != log.size_bytes || hash != log.sha256 {
            return Err(BlessError::Config(format!(
                "size or SHA-256 mismatch for {}",
                log.path
            )));
        }
    }
    Ok(run)
}
