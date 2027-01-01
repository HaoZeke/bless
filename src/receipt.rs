//! Cap'n Proto-first run receipts (`schema/bless_receipt.capnp`).
//!
//! `--receipt PATH` writes an unpacked binary Cap'n Proto `RunReceipt`
//! atomically without following symlinks. `bless receipt PATH` decodes the
//! binary frame under explicit `CAPNP-01` limits (hard size ceiling,
//! bounded traversal/nesting, trailing-byte rejection, semantic invariant
//! validation, and zero fallback from binary to JSON).

use std::fmt::Write as _;
use std::io::{self, Cursor, Read, Write};
use std::path::Path;

use sha2::{Digest, Sha256};

use crate::annotations::Annotations;
use crate::bless_receipt_capnp::{self, run_receipt};
use crate::error::BlessError;
use crate::logger::GzipFile;
use crate::query::is_uuid_like;
use crate::safe_fs;

/// Current canonical wire schema version written into `RunReceipt.schemaVersion`.
pub const RECEIPT_SCHEMA_VERSION: u32 = bless_receipt_capnp::RECEIPT_SCHEMA_VERSION;

/// Hard upper bound on a single serialized `RunReceipt` frame (64 KiB).
pub const MAX_RECEIPT_BYTES: usize = 64 * 1024;

/// Cap'n Proto traversal budget in 64-bit words for `RunReceipt`. The library
/// refuses a larger frame unread, so this covers every frame within the bound.
pub const RECEIPT_TRAVERSAL_LIMIT_WORDS: usize = MAX_RECEIPT_BYTES / 8;

/// Tight Cap'n Proto pointer nesting depth for `RunReceipt`.
pub const RECEIPT_NESTING_LIMIT: i32 = 8;

const HASH_BUF_LEN: usize = 64 * 1024;

/// Validated log stream kind (`StreamKind::Unset` is rejected at decode time).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StreamKind {
    Combined,
    Stdout,
    Stderr,
}

impl StreamKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Combined => "combined",
            Self::Stdout => "stdout",
            Self::Stderr => "stderr",
        }
    }

    fn to_wire(self) -> bless_receipt_capnp::StreamKind {
        match self {
            Self::Combined => bless_receipt_capnp::StreamKind::Combined,
            Self::Stdout => bless_receipt_capnp::StreamKind::Stdout,
            Self::Stderr => bless_receipt_capnp::StreamKind::Stderr,
        }
    }

    fn from_wire(
        raw: Result<bless_receipt_capnp::StreamKind, capnp::NotInSchema>,
    ) -> Result<Self, BlessError> {
        match raw {
            Ok(bless_receipt_capnp::StreamKind::Combined) => Ok(Self::Combined),
            Ok(bless_receipt_capnp::StreamKind::Stdout) => Ok(Self::Stdout),
            Ok(bless_receipt_capnp::StreamKind::Stderr) => Ok(Self::Stderr),
            Ok(bless_receipt_capnp::StreamKind::Unset) => Err(BlessError::Config(
                "receipt LogArtifact has unset stream kind".into(),
            )),
            Err(_) => Err(BlessError::Config(
                "receipt LogArtifact has unknown stream kind".into(),
            )),
        }
    }
}

/// Finalized gzip log artifact recorded in a receipt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LogArtifact {
    pub stream: StreamKind,
    pub path: String,
    pub size_bytes: u64,
    pub sha256: [u8; 32],
}

/// Slurm job metadata captured from `SLURM_*` environment variables.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SlurmMeta {
    pub job_id: String,
    pub array_job_id: String,
    pub array_task_id: String,
    pub step_id: String,
    pub job_name: String,
    pub partition: String,
    pub nodelist: String,
    pub cpus_per_task: String,
    pub mem_per_node: String,
    pub cluster_name: String,
}

impl SlurmMeta {
    fn is_empty(&self) -> bool {
        self.job_id.is_empty()
            && self.array_job_id.is_empty()
            && self.array_task_id.is_empty()
            && self.step_id.is_empty()
            && self.job_name.is_empty()
            && self.partition.is_empty()
            && self.nodelist.is_empty()
            && self.cpus_per_task.is_empty()
            && self.mem_per_node.is_empty()
            && self.cluster_name.is_empty()
    }
}

/// Validated domain representation of a `bless` Cap'n Proto `RunReceipt`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunReceipt {
    pub schema_version: u32,
    pub run_uuid: String,
    pub label: String,
    pub command: String,
    pub args: Vec<String>,
    pub hostname: String,
    pub started_at: String,
    pub finished_at: String,
    pub duration_ms: u64,
    pub exit_code: u8,
    pub signal: Option<u32>,
    pub max_rss_kib: Option<u64>,
    pub signaled_by_bless: bool,
    pub slurm: Option<SlurmMeta>,
    pub logs: Vec<LogArtifact>,
    pub scrubbed_env: Vec<String>,
    pub redacted_env: Vec<String>,
}

/// Read `SLURM_*` environment variables into [`SlurmMeta`], returning `None`
/// when none are set and non-empty.
pub fn collect_slurm_meta() -> Option<SlurmMeta> {
    collect_slurm_meta_with(|key| std::env::var(key).ok())
}

fn collect_slurm_meta_with<F>(mut get: F) -> Option<SlurmMeta>
where
    F: FnMut(&str) -> Option<String>,
{
    let non_empty = |v: Option<String>| v.filter(|s| !s.is_empty()).unwrap_or_default();
    let nodelist = non_empty(get("SLURM_JOB_NODELIST").or_else(|| get("SLURM_NODELIST")));
    let meta = SlurmMeta {
        job_id: non_empty(get("SLURM_JOB_ID")),
        array_job_id: non_empty(get("SLURM_ARRAY_JOB_ID")),
        array_task_id: non_empty(get("SLURM_ARRAY_TASK_ID")),
        step_id: non_empty(get("SLURM_STEP_ID")),
        job_name: non_empty(get("SLURM_JOB_NAME")),
        partition: non_empty(get("SLURM_JOB_PARTITION")),
        nodelist,
        cpus_per_task: non_empty(get("SLURM_CPUS_PER_TASK")),
        mem_per_node: non_empty(get("SLURM_MEM_PER_NODE")),
        cluster_name: non_empty(get("SLURM_CLUSTER_NAME")),
    };
    if meta.is_empty() {
        None
    } else {
        Some(meta)
    }
}

/// Detect the local hostname via `gethostname(2)` on Unix, falling back to
/// `HOSTNAME` / `COMPUTERNAME` and finally `"unknown"`.
pub fn detect_hostname() -> String {
    #[cfg(unix)]
    {
        let mut buf = [0 as libc::c_char; 256];
        // SAFETY: `buf` is valid writable memory of length `buf.len()`.
        let rc = unsafe { libc::gethostname(buf.as_mut_ptr(), buf.len()) };
        if rc == 0 {
            buf[buf.len() - 1] = 0;
            // SAFETY: last byte is guaranteed NUL.
            let cstr = unsafe { std::ffi::CStr::from_ptr(buf.as_ptr()) };
            if let Ok(name) = cstr.to_str() {
                let trimmed = name.trim();
                if !trimmed.is_empty() {
                    return trimmed.to_string();
                }
            }
        }
    }
    std::env::var("HOSTNAME")
        .or_else(|_| std::env::var("COMPUTERNAME"))
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "unknown".to_string())
}

/// Stream-hash each finalized gzip file with FIPS 180-4 SHA-256 without
/// following symlinks or loading whole logs into memory.
pub fn hash_gzip_artifacts(files: &[GzipFile]) -> Result<Vec<LogArtifact>, BlessError> {
    let mut artifacts = Vec::with_capacity(files.len());
    for file in files {
        let stream = match file.stream {
            None | Some("") => StreamKind::Combined,
            Some("stdout") => StreamKind::Stdout,
            Some("stderr") => StreamKind::Stderr,
            Some(other) => {
                return Err(BlessError::Config(format!(
                    "unexpected log stream name '{other}'"
                )));
            }
        };
        let (size_bytes, sha256) = sha256_file_nofollow(&file.path)?;
        artifacts.push(LogArtifact {
            stream,
            path: file.path.to_string_lossy().into_owned(),
            size_bytes,
            sha256,
        });
    }
    Ok(artifacts)
}

fn sha256_file_nofollow(path: &Path) -> Result<(u64, [u8; 32]), BlessError> {
    let mut file = safe_fs::open_read_nofollow(path)?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; HASH_BUF_LEN];
    let mut total = 0u64;
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        total = total.saturating_add(n as u64);
    }
    let digest: [u8; 32] = hasher.finalize().into();
    Ok((total, digest))
}

fn validate_identifier(field: &str, value: &str) -> Result<(), BlessError> {
    if value.is_empty() {
        return Err(BlessError::Config(format!(
            "receipt field '{field}' must not be empty"
        )));
    }
    if value.trim() != value {
        return Err(BlessError::Config(format!(
            "receipt field '{field}' must not have leading or trailing whitespace"
        )));
    }
    if value.chars().any(char::is_control) {
        return Err(BlessError::Config(format!(
            "receipt field '{field}' must not contain control characters"
        )));
    }
    Ok(())
}

fn validate_receipt(receipt: &RunReceipt) -> Result<(), BlessError> {
    if receipt.schema_version != RECEIPT_SCHEMA_VERSION {
        return Err(BlessError::Config(format!(
            "unsupported receipt schemaVersion {} (expected {RECEIPT_SCHEMA_VERSION})",
            receipt.schema_version
        )));
    }
    validate_identifier("run_uuid", &receipt.run_uuid)?;
    if !is_uuid_like(&receipt.run_uuid) {
        return Err(BlessError::Config(format!(
            "receipt run_uuid '{}' is not a valid UUID",
            receipt.run_uuid
        )));
    }
    validate_identifier("label", &receipt.label)?;
    if receipt.command.is_empty() {
        return Err(BlessError::Config(
            "receipt field 'command' must not be empty".into(),
        ));
    }
    validate_identifier("hostname", &receipt.hostname)?;
    validate_identifier("started_at", &receipt.started_at)?;
    validate_identifier("finished_at", &receipt.finished_at)?;
    for log in &receipt.logs {
        if log.path.is_empty() {
            return Err(BlessError::Config(
                "receipt LogArtifact path must not be empty".into(),
            ));
        }
    }
    for name in &receipt.scrubbed_env {
        validate_identifier("scrubbed_env", name)?;
    }
    for name in &receipt.redacted_env {
        validate_identifier("redacted_env", name)?;
    }
    Ok(())
}

/// Encode a validated [`RunReceipt`] and the operator's notes as a single
/// unpacked Cap'n Proto frame.
pub fn encode_receipt(receipt: &RunReceipt, notes: &Annotations) -> Result<Vec<u8>, BlessError> {
    validate_receipt(receipt)?;

    let mut message = capnp::message::Builder::new_default();
    {
        let mut root = message.init_root::<run_receipt::Builder>();
        root.set_schema_version(receipt.schema_version);
        root.set_run_uuid(&receipt.run_uuid);
        root.set_label(&receipt.label);
        root.set_command(&receipt.command);
        {
            let mut args_b = root.reborrow().init_args(receipt.args.len() as u32);
            for (i, arg) in receipt.args.iter().enumerate() {
                args_b.set(i as u32, arg.as_str());
            }
        }
        root.set_hostname(&receipt.hostname);
        root.set_started_at(&receipt.started_at);
        root.set_finished_at(&receipt.finished_at);
        root.set_duration_ms(receipt.duration_ms);
        root.set_exit_code(receipt.exit_code);
        match receipt.signal {
            Some(sig) => {
                root.set_has_signal(true);
                root.set_signal(sig);
            }
            None => {
                root.set_has_signal(false);
                root.set_signal(0);
            }
        }
        match receipt.max_rss_kib {
            Some(kib) => {
                root.set_has_max_rss_kib(true);
                root.set_max_rss_kib(kib);
            }
            None => {
                root.set_has_max_rss_kib(false);
                root.set_max_rss_kib(0);
            }
        }
        root.set_signaled_by_bless(receipt.signaled_by_bless);

        if let Some(ref slurm) = receipt.slurm {
            let mut slurm_b = root.reborrow().init_slurm();
            slurm_b.set_job_id(&slurm.job_id);
            slurm_b.set_array_job_id(&slurm.array_job_id);
            slurm_b.set_array_task_id(&slurm.array_task_id);
            slurm_b.set_step_id(&slurm.step_id);
            slurm_b.set_job_name(&slurm.job_name);
            slurm_b.set_partition(&slurm.partition);
            slurm_b.set_nodelist(&slurm.nodelist);
            slurm_b.set_cpus_per_task(&slurm.cpus_per_task);
            slurm_b.set_mem_per_node(&slurm.mem_per_node);
            slurm_b.set_cluster_name(&slurm.cluster_name);
        }

        {
            let mut logs_b = root.reborrow().init_logs(receipt.logs.len() as u32);
            for (i, log) in receipt.logs.iter().enumerate() {
                let mut item = logs_b.reborrow().get(i as u32);
                item.set_stream(log.stream.to_wire());
                item.set_path(&log.path);
                item.set_size_bytes(log.size_bytes);
                item.set_sha256(&log.sha256[..]);
            }
        }

        {
            let mut scrubbed_b = root
                .reborrow()
                .init_scrubbed_env(receipt.scrubbed_env.len() as u32);
            for (i, name) in receipt.scrubbed_env.iter().enumerate() {
                scrubbed_b.set(i as u32, name.as_str());
            }
        }

        {
            let mut redacted_b = root
                .reborrow()
                .init_redacted_env(receipt.redacted_env.len() as u32);
            for (i, name) in receipt.redacted_env.iter().enumerate() {
                redacted_b.set(i as u32, name.as_str());
            }
        }

        let entries = notes.entries();
        if !entries.is_empty() {
            let mut notes_b = root.reborrow().init_annotations(entries.len() as u32);
            for (i, (key, value)) in entries.iter().enumerate() {
                let mut item = notes_b.reborrow().get(i as u32);
                item.set_key(key);
                item.set_value(value);
            }
        }
    }

    let mut buf = Vec::new();
    capnp::serialize::write_message(&mut buf, &message).map_err(|e| {
        BlessError::Io(io::Error::other(format!(
            "failed to serialize Cap'n Proto receipt: {e}"
        )))
    })?;
    if buf.len() > MAX_RECEIPT_BYTES {
        return Err(BlessError::Config(format!(
            "encoded receipt ({} bytes) exceeds maximum size of {MAX_RECEIPT_BYTES} bytes",
            buf.len()
        )));
    }
    Ok(buf)
}

fn read_required_text(
    has_field: bool,
    field: &str,
    res: capnp::Result<capnp::text::Reader<'_>>,
) -> Result<String, BlessError> {
    if !has_field {
        return Err(BlessError::Config(format!(
            "receipt missing required field '{field}'"
        )));
    }
    let reader =
        res.map_err(|e| BlessError::Config(format!("invalid Cap'n Proto text in '{field}': {e}")))?;
    let s = reader
        .to_str()
        .map_err(|e| BlessError::Config(format!("invalid UTF-8 in '{field}': {e}")))?;
    Ok(s.to_string())
}

fn read_optional_text(
    field: &str,
    res: capnp::Result<capnp::text::Reader<'_>>,
) -> Result<String, BlessError> {
    let reader =
        res.map_err(|e| BlessError::Config(format!("invalid Cap'n Proto text in '{field}': {e}")))?;
    let s = reader
        .to_str()
        .map_err(|e| BlessError::Config(format!("invalid UTF-8 in '{field}': {e}")))?;
    Ok(s.to_string())
}

fn read_text_list(
    field: &str,
    has_field: bool,
    res: capnp::Result<capnp::text_list::Reader<'_>>,
) -> Result<Vec<String>, BlessError> {
    if !has_field {
        return Ok(Vec::new());
    }
    let list =
        res.map_err(|e| BlessError::Config(format!("invalid Cap'n Proto list in '{field}': {e}")))?;
    let mut out = Vec::with_capacity(list.len() as usize);
    for i in 0..list.len() {
        let item = list
            .get(i)
            .map_err(|e| BlessError::Config(format!("invalid item in '{field}[{i}]': {e}")))?
            .to_str()
            .map_err(|e| BlessError::Config(format!("invalid UTF-8 in '{field}[{i}]': {e}")))?;
        out.push(item.to_string());
    }
    Ok(out)
}

/// Decode and validate a single unpacked Cap'n Proto `RunReceipt` frame under
/// strict `CAPNP-01` limits. Never falls back to JSON. The result leaves out
/// the operator's notes, so no summary built from it can carry them.
pub fn decode_receipt(bytes: &[u8]) -> Result<RunReceipt, BlessError> {
    decode_frame(bytes).map(|(receipt, _)| receipt)
}

fn decode_frame(bytes: &[u8]) -> Result<(RunReceipt, Annotations), BlessError> {
    if bytes.is_empty() {
        return Err(BlessError::Config("receipt frame is empty".into()));
    }
    if bytes.len() > MAX_RECEIPT_BYTES {
        return Err(BlessError::Config(format!(
            "receipt frame ({} bytes) exceeds maximum allowed size of {MAX_RECEIPT_BYTES} bytes",
            bytes.len()
        )));
    }

    let mut opts = capnp::message::ReaderOptions::new();
    opts.traversal_limit_in_words(Some(RECEIPT_TRAVERSAL_LIMIT_WORDS))
        .nesting_limit(RECEIPT_NESTING_LIMIT);

    let mut cursor = Cursor::new(bytes);
    let reader = capnp::serialize::read_message(&mut cursor, opts)
        .map_err(|e| BlessError::Config(format!("invalid Cap'n Proto receipt: {e}")))?;

    let consumed = cursor.position() as usize;
    if consumed != bytes.len() {
        return Err(BlessError::Config(format!(
            "receipt contains {} trailing bytes after Cap'n Proto frame",
            bytes.len() - consumed
        )));
    }

    let root = reader
        .get_root::<run_receipt::Reader>()
        .map_err(|e| BlessError::Config(format!("invalid Cap'n Proto RunReceipt root: {e}")))?;

    let schema_version = root.get_schema_version();
    if schema_version != RECEIPT_SCHEMA_VERSION {
        return Err(BlessError::Config(format!(
            "unsupported receipt schemaVersion {schema_version} (expected {RECEIPT_SCHEMA_VERSION})"
        )));
    }

    let run_uuid = read_required_text(root.has_run_uuid(), "run_uuid", root.get_run_uuid())?;
    let label = read_required_text(root.has_label(), "label", root.get_label())?;
    let command = read_required_text(root.has_command(), "command", root.get_command())?;
    let args = read_text_list("args", root.has_args(), root.get_args())?;
    let hostname = read_required_text(root.has_hostname(), "hostname", root.get_hostname())?;
    let started_at =
        read_required_text(root.has_started_at(), "started_at", root.get_started_at())?;
    let finished_at = read_required_text(
        root.has_finished_at(),
        "finished_at",
        root.get_finished_at(),
    )?;
    let duration_ms = root.get_duration_ms();
    let exit_code = root.get_exit_code();

    let signal = if root.get_has_signal() {
        Some(root.get_signal())
    } else if root.get_signal() != 0 {
        return Err(BlessError::Config(
            "receipt has non-zero signal while hasSignal is false".into(),
        ));
    } else {
        None
    };

    let max_rss_kib = if root.get_has_max_rss_kib() {
        Some(root.get_max_rss_kib())
    } else if root.get_max_rss_kib() != 0 {
        return Err(BlessError::Config(
            "receipt has non-zero maxRssKib while hasMaxRssKib is false".into(),
        ));
    } else {
        None
    };

    let signaled_by_bless = root.get_signaled_by_bless();

    let slurm = if root.has_slurm() {
        let s = root
            .get_slurm()
            .map_err(|e| BlessError::Config(format!("invalid SlurmMeta in receipt: {e}")))?;
        Some(SlurmMeta {
            job_id: read_optional_text("slurm.job_id", s.get_job_id())?,
            array_job_id: read_optional_text("slurm.array_job_id", s.get_array_job_id())?,
            array_task_id: read_optional_text("slurm.array_task_id", s.get_array_task_id())?,
            step_id: read_optional_text("slurm.step_id", s.get_step_id())?,
            job_name: read_optional_text("slurm.job_name", s.get_job_name())?,
            partition: read_optional_text("slurm.partition", s.get_partition())?,
            nodelist: read_optional_text("slurm.nodelist", s.get_nodelist())?,
            cpus_per_task: read_optional_text("slurm.cpus_per_task", s.get_cpus_per_task())?,
            mem_per_node: read_optional_text("slurm.mem_per_node", s.get_mem_per_node())?,
            cluster_name: read_optional_text("slurm.cluster_name", s.get_cluster_name())?,
        })
    } else {
        None
    };

    let mut logs = Vec::new();
    if root.has_logs() {
        let list = root
            .get_logs()
            .map_err(|e| BlessError::Config(format!("invalid logs list in receipt: {e}")))?;
        logs.reserve(list.len() as usize);
        for i in 0..list.len() {
            let item = list.get(i);
            let stream = StreamKind::from_wire(item.get_stream())?;
            let path = read_required_text(item.has_path(), "logs.path", item.get_path())?;
            let size_bytes = item.get_size_bytes();
            if !item.has_sha256() {
                return Err(BlessError::Config(format!(
                    "receipt logs[{i}] missing required sha256 digest"
                )));
            }
            let raw_hash = item.get_sha256().map_err(|e| {
                BlessError::Config(format!("invalid sha256 bytes in receipt logs[{i}]: {e}"))
            })?;
            let sha256: [u8; 32] = raw_hash.try_into().map_err(|_| {
                BlessError::Config(format!(
                    "receipt logs[{i}] sha256 must be 32 bytes (got {})",
                    raw_hash.len()
                ))
            })?;
            logs.push(LogArtifact {
                stream,
                path,
                size_bytes,
                sha256,
            });
        }
    }

    let scrubbed_env = read_text_list(
        "scrubbed_env",
        root.has_scrubbed_env(),
        root.get_scrubbed_env(),
    )?;
    let redacted_env = read_text_list(
        "redacted_env",
        root.has_redacted_env(),
        root.get_redacted_env(),
    )?;

    let list = root
        .get_annotations()
        .map_err(|e| BlessError::Config(format!("invalid annotations in receipt: {e}")))?;
    let mut notes = Annotations::default();
    for (i, item) in list.iter().enumerate() {
        let key = read_optional_text("annotations.key", item.get_key())?;
        let value = read_optional_text("annotations.value", item.get_value())?;
        notes.insert(&key, &value).map_err(|reason| {
            BlessError::Config(format!("receipt annotation {} {reason}", i + 1))
        })?;
    }

    let receipt = RunReceipt {
        schema_version,
        run_uuid,
        label,
        command,
        args,
        hostname,
        started_at,
        finished_at,
        duration_ms,
        exit_code,
        signal,
        max_rss_kib,
        signaled_by_bless,
        slurm,
        logs,
        scrubbed_env,
        redacted_env,
    };
    validate_receipt(&receipt)?;
    Ok((receipt, notes))
}

/// Atomically write a Cap'n Proto `RunReceipt` to `path` without following symlinks.
pub fn write_receipt_file(
    path: &Path,
    receipt: &RunReceipt,
    notes: &Annotations,
) -> Result<(), BlessError> {
    let bytes = encode_receipt(receipt, notes)?;
    // A valid frame must also fit the reader's traversal budget.
    decode_receipt(&bytes)?;
    safe_fs::publish_new(path, |file| file.write_all(&bytes))?;
    Ok(())
}

/// Read and strictly decode a Cap'n Proto `RunReceipt` from `path`.
pub fn read_receipt_file(path: &Path) -> Result<RunReceipt, BlessError> {
    let bytes = safe_fs::read_bounded_nofollow(path, MAX_RECEIPT_BYTES)?;
    decode_receipt(&bytes)
}

/// Read the operator's notes from a receipt that is valid as a whole.
pub fn read_annotations(path: &Path) -> Result<Annotations, BlessError> {
    let bytes = safe_fs::read_bounded_nofollow(path, MAX_RECEIPT_BYTES)?;
    decode_frame(&bytes).map(|(_, notes)| notes)
}

/// Format a 32-byte digest as 64 lowercase hexadecimal characters.
pub fn hex_sha256(bytes: &[u8; 32]) -> String {
    let mut out = String::with_capacity(64);
    for b in bytes {
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

/// Render a decoded receipt as deterministic key/value TSV lines for human or shell inspection.
pub fn format_receipt_tsv(receipt: &RunReceipt) -> String {
    let mut out = String::new();
    let _ = writeln!(&mut out, "schema_version\t{}", receipt.schema_version);
    let _ = writeln!(&mut out, "run_uuid\t{}", receipt.run_uuid);
    let _ = writeln!(&mut out, "label\t{}", receipt.label);
    let _ = writeln!(&mut out, "command\t{}", receipt.command);
    let _ = writeln!(&mut out, "args\t{}", receipt.args.join(" "));
    let _ = writeln!(&mut out, "hostname\t{}", receipt.hostname);
    let _ = writeln!(&mut out, "started_at\t{}", receipt.started_at);
    let _ = writeln!(&mut out, "finished_at\t{}", receipt.finished_at);
    let _ = writeln!(&mut out, "duration_ms\t{}", receipt.duration_ms);
    let _ = writeln!(&mut out, "exit_code\t{}", receipt.exit_code);
    match receipt.signal {
        Some(sig) => {
            let _ = writeln!(&mut out, "signal\t{sig}");
        }
        None => {
            let _ = writeln!(&mut out, "signal\t-");
        }
    }
    match receipt.max_rss_kib {
        Some(kib) => {
            let _ = writeln!(&mut out, "max_rss_kib\t{kib}");
        }
        None => {
            let _ = writeln!(&mut out, "max_rss_kib\t-");
        }
    }
    let _ = writeln!(&mut out, "signaled_by_bless\t{}", receipt.signaled_by_bless);
    if !receipt.scrubbed_env.is_empty() {
        let _ = writeln!(&mut out, "scrubbed_env\t{}", receipt.scrubbed_env.join(","));
    }
    if !receipt.redacted_env.is_empty() {
        let _ = writeln!(&mut out, "redacted_env\t{}", receipt.redacted_env.join(","));
    }
    if let Some(ref slurm) = receipt.slurm {
        for (k, v) in [
            ("slurm.job_id", slurm.job_id.as_str()),
            ("slurm.array_job_id", slurm.array_job_id.as_str()),
            ("slurm.array_task_id", slurm.array_task_id.as_str()),
            ("slurm.step_id", slurm.step_id.as_str()),
            ("slurm.job_name", slurm.job_name.as_str()),
            ("slurm.partition", slurm.partition.as_str()),
            ("slurm.nodelist", slurm.nodelist.as_str()),
            ("slurm.cpus_per_task", slurm.cpus_per_task.as_str()),
            ("slurm.mem_per_node", slurm.mem_per_node.as_str()),
            ("slurm.cluster_name", slurm.cluster_name.as_str()),
        ] {
            if !v.is_empty() {
                let _ = writeln!(&mut out, "{k}\t{v}");
            }
        }
    }
    for (i, log) in receipt.logs.iter().enumerate() {
        let _ = writeln!(
            &mut out,
            "log[{i}]\t{}\t{}\t{}\t{}",
            log.stream.as_str(),
            log.size_bytes,
            hex_sha256(&log.sha256),
            log.path
        );
    }
    out
}

/// Opt-in JSON inspection projection (`bless receipt PATH --json`).
///
/// The canonical artifact on disk is always binary Cap'n Proto; JSON is only
/// produced on demand when printing for human or shell interop.
pub fn format_receipt_json(receipt: &RunReceipt) -> Result<String, BlessError> {
    let slurm_val = receipt.slurm.as_ref().map(|s| {
        serde_json::json!({
            "job_id": s.job_id,
            "array_job_id": s.array_job_id,
            "array_task_id": s.array_task_id,
            "step_id": s.step_id,
            "job_name": s.job_name,
            "partition": s.partition,
            "nodelist": s.nodelist,
            "cpus_per_task": s.cpus_per_task,
            "mem_per_node": s.mem_per_node,
            "cluster_name": s.cluster_name,
        })
    });
    let logs_val: Vec<_> = receipt
        .logs
        .iter()
        .map(|l| {
            serde_json::json!({
                "stream": l.stream.as_str(),
                "path": l.path,
                "size_bytes": l.size_bytes,
                "sha256": hex_sha256(&l.sha256),
            })
        })
        .collect();
    let doc = serde_json::json!({
        "schema_version": receipt.schema_version,
        "run_uuid": receipt.run_uuid,
        "label": receipt.label,
        "command": receipt.command,
        "args": receipt.args,
        "hostname": receipt.hostname,
        "started_at": receipt.started_at,
        "finished_at": receipt.finished_at,
        "duration_ms": receipt.duration_ms,
        "exit_code": receipt.exit_code,
        "signal": receipt.signal,
        "max_rss_kib": receipt.max_rss_kib,
        "signaled_by_bless": receipt.signaled_by_bless,
        "slurm": slurm_val,
        "logs": logs_val,
        "scrubbed_env": receipt.scrubbed_env,
        "redacted_env": receipt.redacted_env,
    });
    let mut rendered = serde_json::to_string_pretty(&doc)
        .map_err(|e| BlessError::Config(format!("failed to render receipt JSON: {e}")))?;
    rendered.push('\n');
    Ok(rendered)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::fs;
    use std::path::PathBuf;

    const TEST_UUID: &str = "11111111-2222-3333-4444-555555555555";

    fn encode_receipt(receipt: &RunReceipt) -> Result<Vec<u8>, BlessError> {
        super::encode_receipt(receipt, &Annotations::default())
    }

    fn sample_receipt() -> RunReceipt {
        RunReceipt {
            schema_version: RECEIPT_SCHEMA_VERSION,
            run_uuid: TEST_UUID.into(),
            label: "stage5-core".into(),
            command: "ttech-cite-tools".into(),
            args: vec!["build-core".into(), "--shards".into(), "64".into()],
            hostname: "amd-compute-2".into(),
            started_at: "2026-12-29T10:00:00Z".into(),
            finished_at: "2026-12-29T10:15:30Z".into(),
            duration_ms: 930_000,
            exit_code: 0,
            signal: None,
            max_rss_kib: Some(12_345_678),
            signaled_by_bless: false,
            slurm: Some(SlurmMeta {
                job_id: "2009359".into(),
                array_job_id: String::new(),
                array_task_id: String::new(),
                step_id: "0".into(),
                job_name: "ook-s5-core496m".into(),
                partition: "128cpu_256mem".into(),
                nodelist: "amd-compute-2".into(),
                cpus_per_task: "16".into(),
                mem_per_node: "65536".into(),
                cluster_name: "elja".into(),
            }),
            logs: vec![
                LogArtifact {
                    stream: StreamKind::Stdout,
                    path: "logs/stage5-core_stdout.log.gz".into(),
                    size_bytes: 4096,
                    sha256: [0xAB; 32],
                },
                LogArtifact {
                    stream: StreamKind::Stderr,
                    path: "logs/stage5-core_stderr.log.gz".into(),
                    size_bytes: 128,
                    sha256: [0xCD; 32],
                },
            ],
            scrubbed_env: vec!["MONGODB_URI".into()],
            redacted_env: vec!["AWS_SECRET_ACCESS_KEY".into()],
        }
    }

    #[test]
    fn round_trip_full_and_minimal_receipts() {
        let full = sample_receipt();
        let bytes = encode_receipt(&full).unwrap();
        let decoded = decode_receipt(&bytes).unwrap();
        assert_eq!(decoded, full);

        let minimal = RunReceipt {
            schema_version: RECEIPT_SCHEMA_VERSION,
            run_uuid: TEST_UUID.into(),
            label: "quick".into(),
            command: "true".into(),
            args: Vec::new(),
            hostname: "localhost".into(),
            started_at: "2026-12-29T10:00:00Z".into(),
            finished_at: "2026-12-29T10:00:00Z".into(),
            duration_ms: 1,
            exit_code: 143,
            signal: Some(15),
            max_rss_kib: None,
            signaled_by_bless: true,
            slurm: None,
            logs: Vec::new(),
            scrubbed_env: Vec::new(),
            redacted_env: Vec::new(),
        };
        let min_bytes = encode_receipt(&minimal).unwrap();
        let min_decoded = decode_receipt(&min_bytes).unwrap();
        assert_eq!(min_decoded, minimal);
    }

    #[test]
    fn cross_offset_unaligned_slices_decode_identically() {
        let receipt = sample_receipt();
        let encoded = encode_receipt(&receipt).unwrap();
        for offset in 0..8usize {
            let mut padded = vec![0xFFu8; offset];
            padded.extend_from_slice(&encoded);
            let decoded = decode_receipt(&padded[offset..]).unwrap();
            assert_eq!(decoded, receipt, "failed at alignment offset {offset}");
        }
    }

    #[test]
    fn rejects_empty_truncated_trailing_and_oversized_frames() {
        assert!(decode_receipt(&[]).is_err());

        let encoded = encode_receipt(&sample_receipt()).unwrap();
        assert!(decode_receipt(&encoded[..encoded.len() - 1]).is_err());
        assert!(decode_receipt(&encoded[..8]).is_err());

        let mut trailing = encoded.clone();
        trailing.push(0x00);
        let err = decode_receipt(&trailing).unwrap_err();
        assert!(err.to_string().contains("trailing"), "{err}");

        let huge = vec![0u8; MAX_RECEIPT_BYTES + 1];
        let err = decode_receipt(&huge).unwrap_err();
        assert!(err.to_string().contains("exceeds maximum"), "{err}");
    }

    #[test]
    fn rejects_json_input_without_fallback() {
        let json = br#"{"schema_version":1,"run_uuid":"11111111-2222-3333-4444-555555555555"}"#;
        let err = decode_receipt(json).unwrap_err();
        assert!(
            err.to_string().contains("Cap'n Proto") || err.to_string().contains("schemaVersion"),
            "unexpected error for JSON input: {err}"
        );
    }

    #[test]
    fn rejects_wrong_schema_version_unset_stream_and_bad_sha256_len() {
        // Build raw frame with schemaVersion = 99
        let mut msg = capnp::message::Builder::new_default();
        {
            let mut root = msg.init_root::<run_receipt::Builder>();
            root.set_schema_version(99);
            root.set_run_uuid(TEST_UUID);
            root.set_label("lab");
            root.set_command("true");
            root.set_hostname("host");
            root.set_started_at("2026-12-29T10:00:00Z");
            root.set_finished_at("2026-12-29T10:00:00Z");
        }
        let mut buf = Vec::new();
        capnp::serialize::write_message(&mut buf, &msg).unwrap();
        let err = decode_receipt(&buf).unwrap_err();
        assert!(err.to_string().contains("schemaVersion"), "{err}");

        // Build raw frame with StreamKind::Unset
        let mut msg = capnp::message::Builder::new_default();
        {
            let mut root = msg.init_root::<run_receipt::Builder>();
            root.set_schema_version(RECEIPT_SCHEMA_VERSION);
            root.set_run_uuid(TEST_UUID);
            root.set_label("lab");
            root.set_command("true");
            root.set_hostname("host");
            root.set_started_at("2026-12-29T10:00:00Z");
            root.set_finished_at("2026-12-29T10:00:00Z");
            let mut logs = root.init_logs(1);
            let mut item = logs.reborrow().get(0);
            item.set_stream(bless_receipt_capnp::StreamKind::Unset);
            item.set_path("out.log.gz");
            item.set_sha256(&[0u8; 32]);
        }
        let mut buf = Vec::new();
        capnp::serialize::write_message(&mut buf, &msg).unwrap();
        let err = decode_receipt(&buf).unwrap_err();
        assert!(err.to_string().contains("unset stream"), "{err}");

        // Build raw frame with 31-byte sha256
        let mut msg = capnp::message::Builder::new_default();
        {
            let mut root = msg.init_root::<run_receipt::Builder>();
            root.set_schema_version(RECEIPT_SCHEMA_VERSION);
            root.set_run_uuid(TEST_UUID);
            root.set_label("lab");
            root.set_command("true");
            root.set_hostname("host");
            root.set_started_at("2026-12-29T10:00:00Z");
            root.set_finished_at("2026-12-29T10:00:00Z");
            let mut logs = root.init_logs(1);
            let mut item = logs.reborrow().get(0);
            item.set_stream(bless_receipt_capnp::StreamKind::Combined);
            item.set_path("out.log.gz");
            item.set_sha256(&[0u8; 31]);
        }
        let mut buf = Vec::new();
        capnp::serialize::write_message(&mut buf, &msg).unwrap();
        let err = decode_receipt(&buf).unwrap_err();
        assert!(err.to_string().contains("32 bytes"), "{err}");
    }

    #[test]
    fn the_largest_frame_is_readable() {
        let mut receipt = sample_receipt();
        receipt.args.push("x".repeat(MAX_RECEIPT_BYTES));
        let bytes = loop {
            match encode_receipt(&receipt) {
                Ok(bytes) => break bytes,
                Err(_) => {
                    let arg = receipt.args.last_mut().unwrap();
                    arg.truncate(arg.len() - 8);
                }
            }
        };
        assert!(bytes.len() > MAX_RECEIPT_BYTES - 16, "{}", bytes.len());
        assert_eq!(decode_receipt(&bytes).unwrap(), receipt);
    }

    #[test]
    fn a_long_command_line_leaves_room_for_every_note() {
        let mut receipt = sample_receipt();
        receipt.args.push("x".repeat(32 * 1024));
        let mut notes = Annotations::default();
        for key in ["a", "b", "c", "d", "e", "f", "g", "h"] {
            notes.insert(key, &"x".repeat(1023)).unwrap();
        }
        let bytes = super::encode_receipt(&receipt, &notes).unwrap();
        let (run, kept) = decode_frame(&bytes).unwrap();
        assert_eq!(run, receipt);
        assert_eq!(kept.entries(), notes.entries());
    }

    #[test]
    fn rejects_annotations_that_bless_never_writes() {
        for entries in [
            &[("", "value")][..],
            &[("key", "two\nlines")],
            &[("key", "one"), ("key", "two")],
        ] {
            let mut message = capnp::message::Builder::new_default();
            let mut root = message.init_root::<run_receipt::Builder>();
            root.set_schema_version(RECEIPT_SCHEMA_VERSION);
            root.set_run_uuid(TEST_UUID);
            root.set_label("lab");
            root.set_command("true");
            root.set_hostname("host");
            root.set_started_at("2026-12-29T10:00:00Z");
            root.set_finished_at("2026-12-29T10:00:00Z");
            let mut list = root.init_annotations(entries.len() as u32);
            for (i, &(key, value)) in entries.iter().enumerate() {
                let mut item = list.reborrow().get(i as u32);
                item.set_key(key);
                item.set_value(value);
            }
            let mut bytes = Vec::new();
            capnp::serialize::write_message(&mut bytes, &message).unwrap();
            let err = decode_receipt(&bytes).unwrap_err();
            assert!(err.to_string().contains("receipt annotation"), "{err}");
        }
    }

    #[test]
    fn rejects_untrimmed_or_control_char_identifiers() {
        let mut bad = sample_receipt();
        bad.label = " leading".into();
        assert!(encode_receipt(&bad).is_err());

        let mut bad = sample_receipt();
        bad.label = "bad\nlabel".into();
        assert!(encode_receipt(&bad).is_err());

        let mut bad = sample_receipt();
        bad.run_uuid = "not-a-uuid".into();
        assert!(encode_receipt(&bad).is_err());
    }

    #[test]
    fn sha256_matches_fips_180_4_known_vectors() {
        let dir = tempfile::tempdir().unwrap();
        let empty = dir.path().join("empty.log.gz");
        fs::write(&empty, b"").unwrap();
        let hello = dir.path().join("hello.log.gz");
        fs::write(&hello, b"hello\n").unwrap();

        let files = vec![
            GzipFile {
                path: empty,
                stream: None,
            },
            GzipFile {
                path: hello,
                stream: Some("stdout"),
            },
        ];
        let hashed = hash_gzip_artifacts(&files).unwrap();
        assert_eq!(hashed.len(), 2);
        assert_eq!(hashed[0].stream, StreamKind::Combined);
        assert_eq!(hashed[0].size_bytes, 0);
        assert_eq!(
            hex_sha256(&hashed[0].sha256),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(hashed[1].stream, StreamKind::Stdout);
        assert_eq!(hashed[1].size_bytes, 6);
        assert_eq!(
            hex_sha256(&hashed[1].sha256),
            "5891b5b522d5df086d0ff0b110fbd9d21bb4fc7163af34d08286a2e846f6be03"
        );
    }

    #[test]
    fn collect_slurm_meta_returns_none_when_unset_and_some_when_set() {
        let empty: HashMap<&str, &str> = HashMap::new();
        assert!(collect_slurm_meta_with(|k| empty.get(k).map(|v| (*v).to_string())).is_none());

        let mut env = HashMap::new();
        env.insert("SLURM_JOB_ID", "2009359");
        env.insert("SLURM_NODELIST", "amd-compute-2");
        env.insert("SLURM_JOB_PARTITION", "128cpu_256mem");
        let meta = collect_slurm_meta_with(|k| env.get(k).map(|v| (*v).to_string())).unwrap();
        assert_eq!(meta.job_id, "2009359");
        assert_eq!(meta.nodelist, "amd-compute-2");
        assert_eq!(meta.partition, "128cpu_256mem");
        assert!(meta.array_job_id.is_empty());
    }

    #[test]
    fn file_write_read_and_projections() {
        let dir = tempfile::tempdir().unwrap();
        let path: PathBuf = dir.path().join("run.capnp.bin");
        let receipt = sample_receipt();
        write_receipt_file(&path, &receipt, &Annotations::default()).unwrap();
        let loaded = read_receipt_file(&path).unwrap();
        assert_eq!(loaded, receipt);

        let tsv = format_receipt_tsv(&loaded);
        assert!(tsv.contains("schema_version\t1\n"));
        assert!(tsv.contains(&format!("run_uuid\t{TEST_UUID}\n")));
        assert!(tsv.contains("slurm.job_id\t2009359\n"));
        assert!(tsv.contains("log[0]\tstdout\t4096\t"));

        let json_str = format_receipt_json(&loaded).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&json_str).unwrap();
        assert_eq!(parsed["schema_version"], 1);
        assert_eq!(parsed["run_uuid"], TEST_UUID);
        assert_eq!(parsed["slurm"]["job_id"], "2009359");
        assert_eq!(parsed["logs"][0]["stream"], "stdout");
    }
}
