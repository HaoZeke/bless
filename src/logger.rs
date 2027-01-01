use crate::cli::OutputFormat;
use crate::error::BlessError;
use crate::storage_backends::gzip::GzipLogWrapper;
use crate::when;
use log::Log;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

pub struct LoggerConfig<'a> {
    pub label: &'a str,
    pub uuid: &'a str,
    pub no_timestamp: bool,
    pub format: &'a OutputFormat,
    pub output: Option<&'a str>,
    pub split: bool,
    pub dir: Option<&'a Path>,
}

pub struct LoggerHandles {
    pub gzip_logger: Option<Box<GzipLogWrapper>>,
    pub stdout_gzip: Option<Box<GzipLogWrapper>>,
    pub stderr_gzip: Option<Box<GzipLogWrapper>>,
}

/// One gzip file the logger opened.
///
/// Combined logs have `stream == None`. `--split` sets `stream` to
/// `"stdout"` or `"stderr"` so Mongo persist and receipts can tag each file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GzipFile {
    pub path: PathBuf,
    pub stream: Option<&'static str>,
}

impl LoggerHandles {
    fn writers(&self) -> impl Iterator<Item = &GzipLogWrapper> {
        [
            self.gzip_logger.as_deref(),
            self.stdout_gzip.as_deref(),
            self.stderr_gzip.as_deref(),
        ]
        .into_iter()
        .flatten()
    }

    pub fn rotate_at(&self, limit: std::num::NonZeroU64) {
        for writer in self.writers() {
            writer.rotate_at(limit);
        }
    }

    pub fn finish_all(&self) -> Result<(), BlessError> {
        let mut failure = None;
        for writer in self.writers() {
            if let Err(err) = writer.finish() {
                failure.get_or_insert(err);
            }
        }
        failure.map_or(Ok(()), |err| Err(err.into()))
    }

    pub fn digests(&self) -> impl Iterator<Item = (u64, [u8; 32])> + '_ {
        self.writers().flat_map(GzipLogWrapper::digests)
    }

    /// Gzip paths this logger created. Empty for `-o -`.
    pub fn gzip_files(&self) -> Vec<GzipFile> {
        let mut files = Vec::new();
        for (logger, stream) in [
            (self.gzip_logger.as_deref(), None),
            (self.stdout_gzip.as_deref(), Some("stdout")),
            (self.stderr_gzip.as_deref(), Some("stderr")),
        ] {
            if let Some(writer) = logger {
                files.extend(writer.paths().map(|path| GzipFile { path, stream }));
            }
        }
        files
    }

    /// Files `--use-mongodb` should persist after `finish_all`.
    ///
    /// `-o -` opens no gzip, so there is nothing to upload.
    #[cfg_attr(not(feature = "mongodb"), allow(dead_code))]
    pub fn require_gzip_files(&self) -> Result<Vec<GzipFile>, BlessError> {
        let files = self.gzip_files();
        if files.is_empty() {
            Err(BlessError::Config(
                "--use-mongodb requires a gzip log file; -o - writes nothing to persist".into(),
            ))
        } else {
            Ok(files)
        }
    }
}

/// Insert `_stdout` / `_stderr` before the log extension.
///
/// `.log.gz` is a compound extension so `foo.log.gz` becomes
/// `foo_stdout.log.gz`. A bare `.gz` (`build_log.gz` from the README)
/// becomes `build_log_stdout.log.gz`. A path with no extension gets
/// `_{stream}.log.gz`. The two stream names never resolve to one path.
pub(crate) fn split_stream_path(base: &str, stream: &str) -> String {
    if let Some(stem) = base.strip_suffix(".log.gz") {
        format!("{stem}_{stream}.log.gz")
    } else if let Some(stem) = base.strip_suffix(".gz") {
        format!("{stem}_{stream}.log.gz")
    } else {
        format!("{base}_{stream}.log.gz")
    }
}

/// Combined (non-`--split`) gzip archives every level.
///
/// Shared by the local and `--use-mongodb` single-file paths.
pub(crate) fn is_combined_file_level(level: log::Level) -> bool {
    matches!(
        level,
        log::Level::Trace
            | log::Level::Debug
            | log::Level::Info
            | log::Level::Warn
            | log::Level::Error
    )
}

/// Command stdout and bless metadata belong in the stdout gzip.
pub(crate) fn is_stdout_split_level(level: log::Level) -> bool {
    matches!(level, log::Level::Info | log::Level::Trace)
}

/// Command stderr and command-failure lines belong in the stderr gzip.
pub(crate) fn is_stderr_split_level(level: log::Level) -> bool {
    matches!(level, log::Level::Warn | log::Level::Error)
}

fn join_default_dir(dir: Option<&Path>, filename: String) -> PathBuf {
    match dir {
        Some(base) => base.join(filename),
        None => PathBuf::from(filename),
    }
}

/// Gzip paths this config will create. Empty for `-o -`, with or without `--split`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum LogTargets {
    StdoutOnly,
    SingleFile(PathBuf),
    Split { stdout: PathBuf, stderr: PathBuf },
}

pub(crate) fn resolve_log_targets(config: &LoggerConfig) -> LogTargets {
    match config.output {
        Some("-") => LogTargets::StdoutOnly,
        Some(path) if config.split => LogTargets::Split {
            stdout: PathBuf::from(split_stream_path(path, "stdout")),
            stderr: PathBuf::from(split_stream_path(path, "stderr")),
        },
        Some(path) => LogTargets::SingleFile(PathBuf::from(path)),
        None => {
            let base = format!("{}_{}.log.gz", config.label, config.uuid);
            if config.split {
                LogTargets::Split {
                    stdout: join_default_dir(config.dir, split_stream_path(&base, "stdout")),
                    stderr: join_default_dir(config.dir, split_stream_path(&base, "stderr")),
                }
            } else {
                LogTargets::SingleFile(join_default_dir(config.dir, base))
            }
        }
    }
}

/// Check aliases before creating any log or starting the command. Compare
/// the parent directory identities even when the final files do not exist.
pub(crate) fn check_receipt_target(
    config: &LoggerConfig,
    receipt: &Path,
    rotates: bool,
) -> Result<(), BlessError> {
    use crate::safe_fs::{parent_dir, require_new};
    if config.output.is_none() {
        validate_default_label_names(config)?;
        if let Some(dir) = config.dir {
            fs::create_dir_all(dir)?;
        }
    }
    require_new(receipt)?;
    let name = receipt
        .file_name()
        .ok_or_else(|| BlessError::Config("expected a receipt filename".into()))?;
    let parent = fs::canonicalize(parent_dir(receipt))?;
    let check = |log: &Path| -> Result<(), BlessError> {
        use crate::storage_backends::gzip::{part_number, part_path};
        let part = part_number(&name.to_string_lossy());
        let matches = log.file_name() == Some(name)
            || (rotates && part > 1 && part_path(log, part).file_name() == Some(name));
        if matches && fs::canonicalize(parent_dir(log))? == parent {
            return Err(BlessError::Config(
                "the receipt and each log require distinct paths".into(),
            ));
        }
        Ok(())
    };
    match resolve_log_targets(config) {
        LogTargets::StdoutOnly => Ok(()),
        LogTargets::SingleFile(path) => check(&path),
        LogTargets::Split { stdout, stderr } => {
            check(&stdout)?;
            check(&stderr)
        }
    }
}

fn validate_log_name(name: &str) -> Result<(), BlessError> {
    let path = Path::new(name);
    let single = path.components().count() == 1
        && matches!(
            path.components().next(),
            Some(std::path::Component::Normal(_))
        );
    if name.is_empty()
        || !single
        || name.contains(['/', '\\', '\0'])
        || name.chars().any(char::is_control)
    {
        return Err(BlessError::Config(
            "label must be a single filename component without separators or control characters"
                .into(),
        ));
    }
    Ok(())
}

fn validate_default_label_names(config: &LoggerConfig) -> Result<(), BlessError> {
    let base = format!("{}_{}.log.gz", config.label, config.uuid);
    if config.split {
        validate_log_name(&split_stream_path(&base, "stdout"))?;
        validate_log_name(&split_stream_path(&base, "stderr"))
    } else {
        validate_log_name(&base)
    }
}

/// Open gzip wrappers for the resolved targets. Creates no files for `-o -`.
///
/// Default names (`--label` / uuid, no explicit `-o`) must stay inside the
/// target directory (`--dir` or the working directory). Explicit `-o` paths
/// are created exclusively and do not follow a trailing symlink.
pub(crate) fn open_gzip_handles(config: &LoggerConfig) -> Result<LoggerHandles, BlessError> {
    if config.output.is_none() {
        validate_default_label_names(config)?;
        if let Some(dir) = config.dir {
            fs::create_dir_all(dir)?;
        }
    }
    let targets = resolve_log_targets(config);
    let mut handles = LoggerHandles {
        gzip_logger: None,
        stdout_gzip: None,
        stderr_gzip: None,
    };
    match targets {
        LogTargets::StdoutOnly => {}
        LogTargets::SingleFile(path) => {
            handles.gzip_logger = Some(Box::new(GzipLogWrapper::new(&path)?));
        }
        LogTargets::Split { stdout, stderr } => {
            handles.stdout_gzip = Some(Box::new(GzipLogWrapper::new(&stdout)?));
            handles.stderr_gzip = Some(Box::new(GzipLogWrapper::new(&stderr)?));
        }
    }
    Ok(handles)
}

pub fn setup_logger(config: &LoggerConfig) -> Result<LoggerHandles, BlessError> {
    setup_logger_with_extra(config, None)
}

fn apply_dispatch(dispatch: fern::Dispatch, extra: Option<Box<dyn Log>>) -> Result<(), BlessError> {
    let dispatch = if let Some(extra) = extra {
        dispatch.chain(
            fern::Dispatch::new()
                .chain(extra)
                .level(log::LevelFilter::Trace),
        )
    } else {
        dispatch
    };
    dispatch.apply()?;
    Ok(())
}

pub fn setup_logger_with_extra(
    config: &LoggerConfig,
    extra: Option<Box<dyn Log>>,
) -> Result<LoggerHandles, BlessError> {
    let no_timestamp = config.no_timestamp;
    let format = config.format.clone();

    let stdout_dispatch = fern::Dispatch::new()
        .format(move |out, message, record| match format {
            OutputFormat::Jsonl => {
                let ts = when::rfc3339(SystemTime::now());
                let json = serde_json::json!({
                    "ts": ts,
                    "level": record.level().to_string(),
                    "msg": message.to_string(),
                });
                out.finish(format_args!("{}", json));
            }
            OutputFormat::Log => {
                if no_timestamp {
                    out.finish(format_args!("[{}] {}", record.level(), message));
                } else {
                    out.finish(format_args!(
                        "[{} {}] {}",
                        when::rfc3339(SystemTime::now()),
                        record.level(),
                        message
                    ));
                }
            }
        })
        .chain(std::io::stdout())
        .level(log::LevelFilter::Trace);

    let handles = open_gzip_handles(config)?;

    if let (Some(stdout_logger), Some(stderr_logger)) = (&handles.stdout_gzip, &handles.stderr_gzip)
    {
        let stdout_clone = Box::new(stdout_logger.as_ref().clone()) as Box<dyn Log>;
        let stderr_clone = Box::new(stderr_logger.as_ref().clone()) as Box<dyn Log>;

        let stdout_file_dispatch = fern::Dispatch::new()
            .filter(|metadata| is_stdout_split_level(metadata.level()))
            .chain(stdout_clone)
            .level(log::LevelFilter::Trace);

        let stderr_file_dispatch = fern::Dispatch::new()
            .filter(|metadata| is_stderr_split_level(metadata.level()))
            .chain(stderr_clone)
            .level(log::LevelFilter::Trace);

        apply_dispatch(
            fern::Dispatch::new()
                .chain(stdout_dispatch)
                .chain(stdout_file_dispatch)
                .chain(stderr_file_dispatch),
            extra,
        )?;
    } else if let Some(file_logger) = &handles.gzip_logger {
        let logger_clone = Box::new(file_logger.as_ref().clone()) as Box<dyn Log>;

        let file_dispatch = fern::Dispatch::new()
            .filter(|metadata| is_combined_file_level(metadata.level()))
            .chain(logger_clone)
            .level(log::LevelFilter::Trace);

        apply_dispatch(
            fern::Dispatch::new()
                .chain(stdout_dispatch)
                .chain(file_dispatch),
            extra,
        )?;
    } else {
        apply_dispatch(fern::Dispatch::new().chain(stdout_dispatch), extra)?;
    }

    log::trace!("Label: {} UUID: {}", config.label, config.uuid);

    Ok(handles)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    fn fmt() -> OutputFormat {
        OutputFormat::Log
    }

    fn config<'a>(
        output: Option<&'a str>,
        split: bool,
        format: &'a OutputFormat,
        uuid: &'a str,
    ) -> LoggerConfig<'a> {
        LoggerConfig {
            label: "lab",
            uuid,
            no_timestamp: true,
            format,
            output,
            split,
            dir: None,
        }
    }

    #[test]
    fn split_stream_path_compound_log_gz() {
        assert_eq!(
            split_stream_path("foo.log.gz", "stdout"),
            "foo_stdout.log.gz"
        );
        assert_eq!(
            split_stream_path("foo.log.gz", "stderr"),
            "foo_stderr.log.gz"
        );
    }

    #[test]
    fn split_stream_path_bare_gz() {
        assert_eq!(
            split_stream_path("build_log.gz", "stdout"),
            "build_log_stdout.log.gz"
        );
        assert_eq!(
            split_stream_path("build_log.gz", "stderr"),
            "build_log_stderr.log.gz"
        );
    }

    #[test]
    fn split_stream_path_no_extension() {
        assert_eq!(split_stream_path("out", "stdout"), "out_stdout.log.gz");
        assert_eq!(split_stream_path("out", "stderr"), "out_stderr.log.gz");
    }

    #[test]
    fn split_stream_paths_never_collide() {
        for base in ["foo.log.gz", "build_log.gz", "out", "dir/run.log.gz"] {
            let stdout = split_stream_path(base, "stdout");
            let stderr = split_stream_path(base, "stderr");
            assert_ne!(stdout, stderr, "colliding paths for {base}");
            assert_ne!(stdout, base);
            assert_ne!(stderr, base);
        }
    }

    #[test]
    fn dash_output_is_stdout_only_without_split() {
        let format = fmt();
        let cfg = config(Some("-"), false, &format, "u1");
        assert_eq!(resolve_log_targets(&cfg), LogTargets::StdoutOnly);
    }

    #[test]
    fn dash_output_is_stdout_only_with_split() {
        let format = fmt();
        let cfg = config(Some("-"), true, &format, "u1");
        assert_eq!(resolve_log_targets(&cfg), LogTargets::StdoutOnly);
    }

    #[test]
    fn dash_output_with_split_creates_no_gzip() {
        let format = fmt();
        let uuid = format!("nolog-{}", uuid::Uuid::new_v4());
        let cfg = config(Some("-"), true, &format, &uuid);
        let handles = open_gzip_handles(&cfg).unwrap();
        assert!(handles.gzip_logger.is_none());
        assert!(handles.stdout_gzip.is_none());
        assert!(handles.stderr_gzip.is_none());
        assert!(handles.gzip_files().is_empty());
        assert!(!Path::new(&format!("lab_{uuid}.log.gz")).exists());
        assert!(!Path::new(&format!("lab_{uuid}_stdout.log.gz")).exists());
        assert!(!Path::new(&format!("lab_{uuid}_stderr.log.gz")).exists());
    }

    fn assert_files_match_targets(handles: &LoggerHandles, targets: &LogTargets) {
        let files = handles.gzip_files();
        match targets {
            LogTargets::StdoutOnly => {
                assert!(files.is_empty());
            }
            LogTargets::SingleFile(path) => {
                assert_eq!(files.len(), 1);
                assert_eq!(files[0].path, *path);
                assert_eq!(files[0].stream, None);
            }
            LogTargets::Split { stdout, stderr } => {
                assert_eq!(files.len(), 2);
                assert_eq!(files[0].path, *stdout);
                assert_eq!(files[0].stream, Some("stdout"));
                assert_eq!(files[1].path, *stderr);
                assert_eq!(files[1].stream, Some("stderr"));
            }
        }
    }

    #[test]
    fn handle_paths_match_resolve_targets_stdout_only() {
        let format = fmt();
        let cfg = config(Some("-"), false, &format, "u1");
        let targets = resolve_log_targets(&cfg);
        assert_eq!(targets, LogTargets::StdoutOnly);
        let handles = open_gzip_handles(&cfg).unwrap();
        assert_files_match_targets(&handles, &targets);
    }

    #[test]
    fn handle_paths_match_resolve_targets_single_file() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().join("run.log.gz");
        let base_str = base.to_str().unwrap();
        let format = fmt();
        let cfg = config(Some(base_str), false, &format, "u1");
        let targets = resolve_log_targets(&cfg);
        let handles = open_gzip_handles(&cfg).unwrap();
        assert_files_match_targets(&handles, &targets);
        assert!(base.exists());
        handles.finish_all().unwrap();
    }

    #[test]
    fn default_single_uses_label_uuid_name() {
        let format = fmt();
        let cfg = config(None, false, &format, "abcd");
        assert_eq!(
            resolve_log_targets(&cfg),
            LogTargets::SingleFile(PathBuf::from("lab_abcd.log.gz"))
        );
    }

    #[test]
    fn dir_option_places_default_logs_inside_dir_and_creates_it() {
        let root = tempfile::tempdir().unwrap();
        let log_dir = root.path().join("nested").join("bless");
        let format = fmt();
        let cfg = LoggerConfig {
            label: "step1",
            uuid: "abcd",
            no_timestamp: true,
            format: &format,
            output: None,
            split: true,
            dir: Some(&log_dir),
        };
        let handles = open_gzip_handles(&cfg).unwrap();
        assert!(log_dir.join("step1_abcd_stdout.log.gz").exists());
        assert!(log_dir.join("step1_abcd_stderr.log.gz").exists());
        handles.finish_all().unwrap();
    }

    #[test]
    fn handle_paths_match_resolve_targets_split() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().join("build_log.gz");
        let base_str = base.to_str().unwrap();
        let format = fmt();
        let cfg = config(Some(base_str), true, &format, "u1");
        let targets = resolve_log_targets(&cfg);
        let handles = open_gzip_handles(&cfg).unwrap();
        assert_files_match_targets(&handles, &targets);
        handles.finish_all().unwrap();
    }

    #[test]
    fn require_gzip_files_rejects_stdout_only() {
        let format = fmt();
        let cfg = config(Some("-"), false, &format, "u1");
        let handles = open_gzip_handles(&cfg).unwrap();
        let err = handles.require_gzip_files().unwrap_err();
        match err {
            BlessError::Config(msg) => {
                assert!(msg.contains("--use-mongodb"));
                assert!(msg.contains("-o -"));
                assert!(!msg.contains("Path("));
            }
            other => panic!("expected Config, got {other:?}"),
        }
    }

    #[test]
    fn require_gzip_files_returns_opened_paths() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().join("keep.log.gz");
        let base_str = base.to_str().unwrap();
        let format = fmt();
        let cfg = config(Some(base_str), false, &format, "u1");
        let handles = open_gzip_handles(&cfg).unwrap();
        let files = handles.require_gzip_files().unwrap();
        assert_eq!(files, handles.gzip_files());
        handles.finish_all().unwrap();
    }

    #[test]
    fn split_writes_two_distinct_paths() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().join("build_log.gz");
        let base_str = base.to_str().unwrap();
        let format = fmt();
        let cfg = config(Some(base_str), true, &format, "u1");

        match resolve_log_targets(&cfg) {
            LogTargets::Split { stdout, stderr } => {
                assert_ne!(stdout, stderr);
                assert!(stdout
                    .to_string_lossy()
                    .ends_with("build_log_stdout.log.gz"));
                assert!(stderr
                    .to_string_lossy()
                    .ends_with("build_log_stderr.log.gz"));
                let handles = open_gzip_handles(&cfg).unwrap();
                assert!(stdout.exists());
                assert!(stderr.exists());
                assert!(!base.exists());
                handles.finish_all().unwrap();
            }
            other => panic!("expected split targets, got {other:?}"),
        }
    }

    #[test]
    fn default_split_uses_label_uuid_stream_names() {
        let format = fmt();
        let cfg = config(None, true, &format, "abcd");
        assert_eq!(
            resolve_log_targets(&cfg),
            LogTargets::Split {
                stdout: PathBuf::from("lab_abcd_stdout.log.gz"),
                stderr: PathBuf::from("lab_abcd_stderr.log.gz"),
            }
        );
    }

    #[test]
    fn combined_file_level_accepts_error_and_trace() {
        assert!(is_combined_file_level(log::Level::Error));
        assert!(is_combined_file_level(log::Level::Trace));
        assert!(is_combined_file_level(log::Level::Debug));
        assert!(is_combined_file_level(log::Level::Info));
        assert!(is_combined_file_level(log::Level::Warn));
    }

    #[test]
    fn stdout_split_level_is_info_and_trace_only() {
        assert!(is_stdout_split_level(log::Level::Info));
        assert!(is_stdout_split_level(log::Level::Trace));
        assert!(!is_stdout_split_level(log::Level::Warn));
        assert!(!is_stdout_split_level(log::Level::Error));
        assert!(!is_stdout_split_level(log::Level::Debug));
    }

    #[test]
    fn stderr_split_level_is_warn_and_error_only() {
        assert!(is_stderr_split_level(log::Level::Warn));
        assert!(is_stderr_split_level(log::Level::Error));
        assert!(!is_stderr_split_level(log::Level::Info));
        assert!(!is_stderr_split_level(log::Level::Trace));
        assert!(!is_stderr_split_level(log::Level::Debug));
    }

    struct RemoveFile(std::path::PathBuf);

    impl Drop for RemoveFile {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }

    fn assert_rejected_default_label(label: &str, split: bool, dir: Option<&Path>) {
        let uuid = uuid::Uuid::new_v4().to_string();
        let format = fmt();
        let cfg = LoggerConfig {
            label,
            uuid: &uuid,
            no_timestamp: true,
            format: &format,
            output: None,
            split,
            dir,
        };
        let paths = match resolve_log_targets(&cfg) {
            LogTargets::StdoutOnly => Vec::new(),
            LogTargets::SingleFile(path) => vec![path],
            LogTargets::Split { stdout, stderr } => vec![stdout, stderr],
        };
        let _guards: Vec<_> = paths.iter().map(|p| RemoveFile(p.clone())).collect();
        let result = open_gzip_handles(&cfg);
        let created: Vec<_> = paths.iter().filter(|p| p.exists()).cloned().collect();
        assert!(
            result.is_err(),
            "label {label:?} split={split} must be rejected"
        );
        assert!(
            created.is_empty(),
            "label {label:?} wrote outside the explicit -o path: {created:?}"
        );
    }

    #[test]
    fn log_name_allows_spaces_and_unicode() {
        validate_log_name("my run_abcd.log.gz").unwrap();
        validate_log_name("café_abcd.log.gz").unwrap();
    }

    #[test]
    fn default_label_path_escape_is_rejected() {
        let tmp = tempfile::tempdir().unwrap();
        assert_rejected_default_label("../bless-label-escape", false, None);
        assert_rejected_default_label("../bless-label-escape", true, None);
        assert_rejected_default_label("../bless-label-escape", false, Some(tmp.path()));
        let abs = format!("/tmp/bless-label-abs-{}", uuid::Uuid::new_v4());
        assert_rejected_default_label(&abs, false, None);
        assert_rejected_default_label("a\\b", false, None);
        assert_rejected_default_label("a\nb", false, None);
    }
}
