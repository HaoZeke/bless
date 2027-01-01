use flate2::write::GzEncoder;
use flate2::Compression;
use log::{Level, Log, Metadata, Record};
use sha2::{Digest, Sha256};
use std::fs::File;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use crate::safe_fs::create_exclusive;
use crate::when;

/// Digest exactly the compressed bytes accepted by the file, including short
/// writes. A receipt also checks what is readable by name after finalization.
struct LogFile {
    file: File,
    hash: Sha256,
    size: u64,
}

impl Write for LogFile {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let n = self.file.write(buf)?;
        self.hash.update(&buf[..n]);
        self.size += n as u64;
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.file.flush()
    }
}

type Encoder = GzEncoder<LogFile>;

fn open_encoder(path: &Path) -> io::Result<Encoder> {
    let writer = LogFile {
        file: create_exclusive(path)?,
        hash: Sha256::new(),
        size: 0,
    };
    Ok(GzEncoder::new(writer, Compression::default()))
}

/// Part one keeps the original path. Later parts are standalone gzip files.
pub(crate) fn part_path(first: &Path, part: usize) -> PathBuf {
    if part == 1 {
        return first.to_path_buf();
    }
    let name = first.file_name().unwrap_or_default().to_string_lossy();
    let stem = name
        .strip_suffix(".log.gz")
        .or_else(|| name.strip_suffix(".gz"))
        .unwrap_or(&name);
    first.with_file_name(format!("{stem}.part{part:06}.log.gz"))
}

/// Only accept the spelling produced by part_path, preserving dots in labels.
pub(crate) fn part_stem(stem: &str) -> (&str, usize) {
    if let Some((base, digits)) = stem.rsplit_once(".part") {
        if let Ok(part) = digits.parse::<usize>() {
            if part >= 2 && digits == format!("{part:06}") {
                return (base, part);
            }
        }
    }
    (stem, 1)
}

pub(crate) fn part_number(name: &str) -> usize {
    name.strip_suffix(".log.gz")
        .map(|stem| part_stem(stem).1)
        .unwrap_or(1)
}

struct Capture {
    active: Option<Encoder>,
    completed: Vec<(u64, [u8; 32])>,
    failure: Option<io::Error>,
    rotate_bytes: Option<u64>,
    rotation_failure: Option<io::Error>,
    rendered: u64,
}

impl Capture {
    // log::Log cannot return an error. All handles report the first one
    // when the caller closes the stream, even if finalization succeeds.
    fn record(&mut self, result: io::Result<()>) {
        if let Err(err) = result {
            self.failure.get_or_insert(err);
        }
    }

    fn close(&mut self) -> io::Result<()> {
        if let Some(encoder) = self.active.take() {
            let writer = encoder.finish()?;
            writer.file.sync_all()?;
            self.completed
                .push((writer.size, writer.hash.finalize().into()));
        }
        Ok(())
    }

    fn write_line(&mut self, path: &Path, line: &str) -> io::Result<()> {
        let size = line.len() as u64;
        if self.active.is_some()
            && self.rendered > 0
            && self
                .rotate_bytes
                .is_some_and(|limit| self.rendered.saturating_add(size) > limit)
        {
            // Reserve the next name while the current encoder is still usable.
            // A collision must not discard this record or the rest of the run.
            let next = part_path(path, self.completed.len() + 2);
            match open_encoder(&next) {
                Ok(encoder) => {
                    self.close()?;
                    self.active = Some(encoder);
                    self.rendered = 0;
                }
                Err(err) => {
                    self.rotate_bytes = None;
                    self.rotation_failure = Some(io::Error::new(
                        err.kind(),
                        format!("cannot open {}: {err}", next.display()),
                    ));
                }
            }
        }
        if let Some(encoder) = &mut self.active {
            self.rendered = self.rendered.saturating_add(size);
            encoder.write_all(line.as_bytes())?;
            // Make live output readable before the trailer is written.
            encoder.flush()?;
        }
        Ok(())
    }
}

#[derive(Clone)]
pub struct GzipLogWrapper {
    encoder: Arc<Mutex<Capture>>,
    path: PathBuf,
}

impl GzipLogWrapper {
    /// Create a new private gzip file, refusing any existing name.
    pub fn new(filename: impl AsRef<Path>) -> io::Result<Self> {
        let path = filename.as_ref().to_path_buf();
        let active = Some(open_encoder(&path)?);
        let state = Capture {
            active,
            completed: Vec::new(),
            failure: None,
            rotate_bytes: None,
            rotation_failure: None,
            rendered: 0,
        };
        Ok(Self {
            encoder: Arc::new(Mutex::new(state)),
            path,
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub(crate) fn rotate_at(&self, limit: std::num::NonZeroU64) {
        self.lock_encoder().rotate_bytes = Some(limit.get());
    }

    pub(crate) fn paths(&self) -> impl Iterator<Item = PathBuf> + '_ {
        let parts = {
            let state = self.lock_encoder();
            state.completed.len() + usize::from(state.active.is_some())
        };
        (1..=parts).map(|number| part_path(self.path(), number))
    }

    fn lock_encoder(&self) -> std::sync::MutexGuard<'_, Capture> {
        self.encoder
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub(crate) fn digests(&self) -> Vec<(u64, [u8; 32])> {
        self.lock_encoder().completed.clone()
    }

    pub fn finish(&self) -> io::Result<()> {
        let mut state = self.lock_encoder();
        let result = state.close();
        state.record(result);
        if let Some(err) = state.rotation_failure.as_ref().or(state.failure.as_ref()) {
            return Err(io::Error::new(
                err.kind(),
                format!("writing {} failed: {err}", self.path.display()),
            ));
        }
        Ok(())
    }
}

impl Log for GzipLogWrapper {
    fn enabled(&self, metadata: &Metadata) -> bool {
        metadata.level() <= Level::Trace
    }

    fn log(&self, record: &Record) {
        if self.enabled(record.metadata()) {
            let line = format!(
                "[{} {}] {}\n",
                when::rfc3339(std::time::SystemTime::now()),
                record.level(),
                record.args()
            );
            let mut state = self.lock_encoder();
            if state.failure.is_none() {
                let result = state.write_line(&self.path, &line);
                state.record(result);
            }
        }
    }

    fn flush(&self) {
        let mut state = self.lock_encoder();
        if let Some(encoder) = &mut state.active {
            let result = encoder.flush();
            state.record(result);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::read::GzDecoder;
    use log::{Level, Record};
    use std::io::Read;

    #[test]
    fn finish_then_gunzip_yields_timestamped_level_line() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("wrap.log.gz");
        let wrapper = GzipLogWrapper::new(path.to_str().unwrap()).unwrap();

        wrapper.log(
            &Record::builder()
                .args(format_args!("hello-gzip"))
                .level(Level::Info)
                .target("bless")
                .module_path(Some("bless"))
                .file(Some("gzip.rs"))
                .line(Some(1))
                .build(),
        );
        wrapper.finish().unwrap();

        let mut text = String::new();
        GzDecoder::new(File::open(&path).unwrap())
            .read_to_string(&mut text)
            .unwrap();
        let line = text.lines().next().expect("expected a log line");

        let rest = line
            .strip_prefix('[')
            .and_then(|s| s.split_once("] "))
            .expect("expected [timestamp LEVEL] msg");
        let (inside, msg) = rest;
        let mut parts = inside.split_whitespace();
        let ts = parts.next().expect("timestamp");
        let level = parts.next().expect("LEVEL");
        assert!(
            parts.next().is_none(),
            "extra fields inside brackets: {inside}"
        );
        assert!(ts.contains('T'), "rfc3339 timestamp: {ts}");
        assert_eq!(level, "INFO");
        assert_eq!(msg, "hello-gzip");
    }

    #[test]
    fn log_is_readable_before_finish() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("live.log.gz");
        let wrapper = GzipLogWrapper::new(path.to_str().unwrap()).unwrap();
        wrapper.log(
            &Record::builder()
                .args(format_args!("live-line"))
                .level(Level::Info)
                .target("bless")
                .module_path(Some("bless"))
                .file(Some("gzip.rs"))
                .line(Some(1))
                .build(),
        );
        let logged = std::fs::read(&path).unwrap();
        assert!(
            logged.len() > 10,
            "only the gzip header reached disk ({} bytes)",
            logged.len()
        );
    }

    #[test]
    fn clones_preserve_the_first_write_error_and_finish_the_other_stream() {
        let dir = tempfile::tempdir().unwrap();
        let out = GzipLogWrapper::new(dir.path().join("stdout.gz")).unwrap();
        let err = GzipLogWrapper::new(dir.path().join("stderr.gz")).unwrap();
        let failed = out.clone();
        // Replace the sink with a read-only descriptor while it is still open.
        out.lock_encoder().active.as_mut().unwrap().get_mut().file =
            File::open(out.path()).unwrap();
        let line = Record::builder()
            .args(format_args!("line"))
            .level(Level::Info)
            .build();
        failed.log(&line);
        assert!(out.lock_encoder().failure.is_some());
        err.log(&line);
        let handles = crate::logger::LoggerHandles {
            gzip_logger: None,
            stdout_gzip: Some(Box::new(out)),
            stderr_gzip: Some(Box::new(err.clone())),
        };
        let first = handles.finish_all().unwrap_err().to_string();
        assert_eq!(
            failed.finish().unwrap_err().to_string(),
            first.trim_start_matches("I/O error: ")
        );
        assert!(err.lock_encoder().active.is_none());
        let mut text = String::new();
        GzDecoder::new(File::open(err.path()).unwrap())
            .read_to_string(&mut text)
            .unwrap();
        assert!(text.contains("line"));
    }

    fn poison_encoder(wrapper: &GzipLogWrapper) {
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = wrapper.encoder.lock().unwrap();
            panic!("poison encoder mutex");
        }));
        assert!(wrapper.encoder.lock().is_err());
    }

    #[test]
    fn log_and_flush_recover_from_poison() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("poison.log.gz");
        let wrapper = GzipLogWrapper::new(path.to_str().unwrap()).unwrap();
        poison_encoder(&wrapper);
        wrapper.log(
            &Record::builder()
                .args(format_args!("after poison"))
                .level(Level::Info)
                .target("bless")
                .build(),
        );
        wrapper.flush();
        wrapper.finish().unwrap();
        assert!(path.exists());
        assert!(path.metadata().unwrap().len() > 0);
    }

    #[cfg(unix)]
    #[test]
    fn new_does_not_follow_symlink() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("secret");
        std::fs::write(&target, b"secret").unwrap();
        let link = dir.path().join("out.log.gz");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        let result = GzipLogWrapper::new(link.to_str().unwrap());
        assert!(result.is_err(), "symlink output must fail");
        assert_eq!(std::fs::read(&target).unwrap(), b"secret");
    }

    #[test]
    fn new_does_not_truncate_existing_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("out.log.gz");
        std::fs::write(&path, b"keep-me").unwrap();
        let result = GzipLogWrapper::new(path.to_str().unwrap());
        assert!(result.is_err(), "existing output must fail");
        assert_eq!(std::fs::read(&path).unwrap(), b"keep-me");
    }
}
