//! Check local artifacts against the original receipt bytes.
//!
//! A digest supplied from a trusted source pins the receipt. A matching file
//! alone establishes consistency, without authenticating the issuer.

mod archive;

use std::collections::HashSet;
use std::io::{self, Read};
use std::path::Path;

use sha2::{Digest, Sha256};

use crate::cli::ReceiptFiles;
use crate::error::BlessError;
use crate::receipt::{self, hex_sha256, RunReceipt, StreamKind};
use crate::safe_fs;

/// What `verify` prints about a run that passed every check.
pub(crate) enum View<'a> {
    Lines,
    Json,
    Otlp,
    /// With the license of the crate.
    RoCrate(Option<&'a str>),
}

struct Inventory {
    bytes: Vec<u8>,
    receipt: RunReceipt,
    digest: String,
}

impl Inventory {
    fn slurm(&self, field: fn(&receipt::SlurmMeta) -> &String) -> Option<&str> {
        self.receipt
            .slurm
            .as_ref()
            .map(field)
            .map(String::as_str)
            .filter(|v| !v.is_empty())
    }

    fn print(&self, json: bool) {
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
                    "summary_version": 1,
                    "receipt_sha256": self.digest,
                    "label": self.receipt.label,
                    "started_at": self.receipt.started_at,
                    "finished_at": self.receipt.finished_at,
                    "duration_ms": self.receipt.duration_ms,
                    "max_rss_kib": self.receipt.max_rss_kib,
                    "signal": self.receipt.signal,
                    "signaled_by_bless": self.receipt.signaled_by_bless,
                    "array_job_id": self.slurm(|s| &s.array_job_id),
                    "array_task_id": self.slurm(|s| &s.array_task_id),
                    "step_id": self.slurm(|s| &s.step_id),
                    "partition": self.slurm(|s| &s.partition),
                    "run_uuid": self.receipt.run_uuid,
                    "job_id": self.slurm(|s| &s.job_id),
                    "exit_code": self.receipt.exit_code,
                    "logs": logs,
                })
            );
        } else {
            println!("receipt_sha256\t{}", self.digest);
            println!("run_uuid\t{}", self.receipt.run_uuid);
            println!("job_id\t{}", self.slurm(|s| &s.job_id).unwrap_or("-"));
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

fn load(input: &ReceiptFiles) -> Result<Inventory, BlessError> {
    let bytes = safe_fs::read_bounded_nofollow(&input.path, receipt::MAX_RECEIPT_BYTES)?;
    inventory(input, bytes)
}

fn inventory(input: &ReceiptFiles, bytes: Vec<u8>) -> Result<Inventory, BlessError> {
    let expected = input.receipt_sha256.as_deref();
    let digest = hex_sha256(&Sha256::digest(&bytes).into());
    if expected.is_some_and(|pin| !digest.eq_ignore_ascii_case(pin)) {
        return Err(BlessError::Config("receipt SHA-256 mismatch".into()));
    }
    let mut run = Inventory {
        receipt: receipt::decode_receipt(&bytes)?,
        bytes,
        digest,
    };
    let pins = [
        (
            "run UUID",
            input.run_uuid.as_deref(),
            Some(run.receipt.run_uuid.as_str()),
        ),
        (
            "Slurm job ID",
            input.job_id.as_deref(),
            run.slurm(|s| &s.job_id),
        ),
        (
            "array job ID",
            input.array_job_id.as_deref(),
            run.slurm(|s| &s.array_job_id),
        ),
        (
            "array task ID",
            input.array_task_id.as_deref(),
            run.slurm(|s| &s.array_task_id),
        ),
        (
            "step ID",
            input.step_id.as_deref(),
            run.slurm(|s| &s.step_id),
        ),
    ];
    for (name, pin, actual) in pins {
        if actual.is_some_and(|id| id.chars().any(char::is_control)) {
            return Err(BlessError::Config(format!("invalid {name}")));
        }
        if pin.is_some() && pin != actual {
            return Err(BlessError::Config(format!("{name} mismatch")));
        }
    }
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
            return Err(BlessError::Config(
                "missing or out-of-order log part".into(),
            ));
        }
        log.path = name;
    }
    if !matches!(streams, [Some(_), None, None] | [None, Some(_), Some(_)]) {
        return Err(BlessError::Config(
            "expected a combined log or a pair of split logs".into(),
        ));
    }
    Ok(run)
}

struct DigestReader<R> {
    reader: R,
    hash: Sha256,
    size: u64,
}

impl<R: Read> Read for DigestReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.reader.read(buf)?;
        self.hash.update(&buf[..n]);
        self.size += n as u64;
        Ok(n)
    }
}

/// Stream the same bytes to the consumer and the digest. Refuse an
/// unexpected length before spending time on a large file.
fn check_log(
    log: &receipt::LogArtifact,
    size: u64,
    source: impl Read,
    consume: impl FnOnce(&mut dyn Read) -> io::Result<()>,
) -> io::Result<()> {
    let mismatch = || {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("size or SHA-256 mismatch for {}", log.path),
        )
    };
    if size != log.size_bytes {
        return Err(mismatch());
    }
    let mut reader = DigestReader {
        reader: source.take(size.saturating_add(1)),
        hash: Sha256::new(),
        size: 0,
    };
    consume(&mut reader)?;
    let digest: [u8; 32] = reader.hash.finalize().into();
    if reader.size != log.size_bytes || digest != log.sha256 {
        return Err(mismatch());
    }
    Ok(())
}

fn drain(reader: &mut dyn Read) -> io::Result<()> {
    io::copy(reader, &mut io::sink())?;
    Ok(())
}

fn header(size: u64) -> tar::Header {
    let mut header = tar::Header::new_gnu();
    header.set_entry_type(tar::EntryType::Regular);
    header.set_mode(0o600);
    header.set_uid(0);
    header.set_gid(0);
    header.set_mtime(0);
    header.set_size(size);
    header
}

impl Inventory {
    /// Read only the named files, once each. For export, hash the same stream
    /// the tar writer receives. A changed file invalidates the temporary archive.
    fn visit_logs(
        &self,
        dir: &Path,
        mut consume: impl FnMut(&receipt::LogArtifact, &mut dyn Read) -> io::Result<()>,
    ) -> io::Result<()> {
        for log in &self.receipt.logs {
            let file = safe_fs::open_read_nofollow(&dir.join(&log.path))?;
            check_log(log, file.metadata()?.len(), file, |reader| {
                consume(log, reader)
            })?;
        }
        Ok(())
    }
}

pub(crate) fn verify(
    input: &ReceiptFiles,
    dir: Option<&Path>,
    archive: bool,
    view: View<'_>,
) -> Result<(), BlessError> {
    let inventory = if archive {
        archive::verify(input)?
    } else {
        let inventory = load(input)?;
        let dir = dir.unwrap_or_else(|| safe_fs::parent_dir(&input.path));
        inventory.visit_logs(dir, |_, reader| drain(reader))?;
        inventory
    };
    match view {
        View::Lines => inventory.print(false),
        View::Json => inventory.print(true),
        View::Otlp => crate::otlp::write(&inventory.receipt, &inventory.digest)?,
        View::RoCrate(license) => {
            let now = jiff::Timestamp::now();
            let crate_json =
                crate::ro_crate::metadata(&inventory.receipt, &inventory.digest, license, now)?;
            let text = serde_json::to_string_pretty(&crate_json).map_err(io::Error::other)?;
            println!("{text}");
        }
    }
    Ok(())
}

pub(crate) fn pack(
    input: &ReceiptFiles,
    dir: Option<&Path>,
    dest: &Path,
) -> Result<(), BlessError> {
    let inventory = load(input)?;
    let dir = dir.unwrap_or_else(|| safe_fs::parent_dir(&input.path));
    let name = input
        .path
        .file_name()
        .and_then(|s| s.to_str())
        .ok_or_else(|| BlessError::Config("expected a UTF-8 receipt filename".into()))?;
    local_name(name)?;
    if inventory.receipt.logs.iter().any(|log| log.path == name) {
        return Err(BlessError::Config(
            "receipt and log have the same filename".into(),
        ));
    }
    if dest == Path::new("-") {
        return Err(BlessError::Config("pack requires an output file".into()));
    }
    safe_fs::publish_new(dest, |file| {
        let gzip = flate2::write::GzEncoder::new(file, flate2::Compression::fast());
        let mut archive = tar::Builder::new(gzip);
        let bytes = &inventory.bytes;
        archive.append_data(&mut header(bytes.len() as u64), name, bytes.as_slice())?;
        inventory.visit_logs(dir, |log, reader| {
            archive.append_data(&mut header(log.size_bytes), &log.path, reader)
        })?;
        archive.into_inner()?.finish()?;
        Ok(())
    })?;
    Ok(())
}
