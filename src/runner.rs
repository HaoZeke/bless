use std::collections::BTreeSet;
use std::fmt;
use std::process::{ExitStatus, Stdio};
use std::sync::Arc;
use std::time::Duration;

use log::{error, info, warn};
use tokio::io::{AsyncBufReadExt, AsyncRead, BufReader};
use tokio::process::{Child, Command};
use tokio::task::JoinHandle;

use crate::error::BlessError;
#[cfg(unix)]
use crate::terminal::{self, Group};

#[cfg(unix)]
use std::{
    os::{
        fd::{AsFd, AsRawFd, OwnedFd},
        unix::process::ExitStatusExt,
    },
    pin::Pin,
};
#[cfg(unix)]
use tokio::signal::unix::{signal, Signal, SignalKind};

/// How long a process that outlives the command may hold an output pipe open.
const PIPE_DRAIN: Duration = Duration::from_millis(250);
const DEFAULT_TERM_GRACE: Duration = Duration::from_secs(10);

/// Bless reads this for its own MongoDB client. Wrapped commands must not
/// inherit the credential. Every other variable is left intact unless named
/// with `--scrub-env`.
pub(crate) const SCRUBBED_ENV: &[&str] = &["MONGODB_URI"];

/// Redacts exact secret values resolved from `--redact-env` variables before
/// captured lines or receipt arguments reach logs or disk.
#[derive(Clone, Default)]
pub struct Redactor {
    secrets: Arc<Vec<String>>,
}

impl fmt::Debug for Redactor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Redactor")
            .field("count", &self.secrets.len())
            .field("values", &"[REDACTED]")
            .finish()
    }
}

impl Redactor {
    /// Build a redactor from literal secret values (sorted longest-first).
    pub fn from_values<I, S>(values: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        let mut unique: Vec<String> = values
            .into_iter()
            .map(Into::into)
            .filter(|v| !v.is_empty())
            .collect();
        unique.sort_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
        unique.dedup();
        Self {
            secrets: Arc::new(unique),
        }
    }

    /// Resolve non-empty values for `names` from the current process environment.
    ///
    /// Returns the [`Redactor`] and the sorted, deduplicated list of variable
    /// names (never values).
    pub fn from_env_vars(names: &[String]) -> Result<(Self, Vec<String>), BlessError> {
        let mut sorted = BTreeSet::new();
        for name in names {
            validate_env_var_name("--redact-env", name)?;
            sorted.insert(name.clone());
        }
        let mut values = Vec::new();
        for name in &sorted {
            // The capture path sees one UTF-8 line at a time and strips CRLF.
            // A value outside that domain cannot be masked reliably.
            match std::env::var(name) {
                Ok(value) if value.is_empty() => continue,
                Ok(value) if !value.contains(['\r', '\n']) => values.push(value),
                Err(std::env::VarError::NotPresent) => continue,
                _ => {
                    return Err(BlessError::Config(format!(
                        "--redact-env requires a single UTF-8 line for {name}"
                    )));
                }
            }
        }
        Ok((Self::from_values(values), sorted.into_iter().collect()))
    }

    /// Replace every configured secret value in `text` with `"[REDACTED]"`.
    pub fn redact(&self, text: &str) -> String {
        if self.secrets.is_empty() || text.is_empty() {
            return text.to_string();
        }
        let mut out = text.to_string();
        for secret in self.secrets.iter() {
            if out.contains(secret.as_str()) {
                out = out.replace(secret.as_str(), "[REDACTED]");
            }
        }
        out
    }
}

/// Validate a variable name passed to `--scrub-env` or `--redact-env`.
pub(crate) fn validate_env_var_name(flag: &str, name: &str) -> Result<(), BlessError> {
    if name.is_empty()
        || name.trim() != name
        || name.contains(['=', '\0'])
        || name.chars().any(char::is_control)
    {
        return Err(BlessError::Config(format!(
            "{flag} requires a valid environment variable name (got '{name}')"
        )));
    }
    Ok(())
}

/// Build the sorted, deduplicated list of scrubbed env var names (always
/// including `MONGODB_URI`).
pub(crate) fn normalize_scrub_env(extra: &[String]) -> Result<Vec<String>, BlessError> {
    let mut names = BTreeSet::new();
    for builtin in SCRUBBED_ENV {
        names.insert((*builtin).to_string());
    }
    for name in extra {
        validate_env_var_name("--scrub-env", name)?;
        names.insert(name.clone());
    }
    Ok(names.into_iter().collect())
}

/// Execution options for [`run_command_with_options`].
#[derive(Debug, Clone)]
pub struct RunOptions {
    pub scrub_env: Vec<String>,
    pub redactor: Redactor,
    pub term_grace: Duration,
}

impl Default for RunOptions {
    fn default() -> Self {
        Self {
            scrub_env: Vec::new(),
            redactor: Redactor::default(),
            term_grace: DEFAULT_TERM_GRACE,
        }
    }
}

/// Result returned by [`run_command_with_options`].
#[derive(Debug)]
pub struct RunResult {
    pub status: ExitStatus,
    pub signaled_by_bless: bool,
    pub max_rss_kib: Option<u64>,
    /// False if a line exceeded the limit or an inherited pipe stayed open.
    pub capture_complete: bool,
}

pub fn exit_code_from_status(status: ExitStatus) -> u8 {
    if let Some(code) = status.code() {
        return code as u8;
    }

    #[cfg(unix)]
    if let Some(sig) = status.signal() {
        return 128 + sig as u8;
    }

    1
}

/// POSIX signal number that terminated the child, if any.
pub fn signal_from_status(status: ExitStatus) -> Option<u32> {
    #[cfg(unix)]
    {
        status.signal().and_then(|s| u32::try_from(s).ok())
    }
    #[cfg(not(unix))]
    {
        let _ = status;
        None
    }
}

/// Peak RSS in KiB of reaped child processes (`getrusage(RUSAGE_CHILDREN)`).
#[cfg(unix)]
pub fn children_max_rss_kib() -> Option<u64> {
    // SAFETY: `rusage` is a plain C struct where all-zero bytes are valid.
    let mut usage: libc::rusage = unsafe { std::mem::zeroed() };
    // SAFETY: `usage` is valid writable memory for getrusage(2).
    let rc = unsafe { libc::getrusage(libc::RUSAGE_CHILDREN, &mut usage) };
    if rc != 0 || usage.ru_maxrss <= 0 {
        return None;
    }
    let raw = usage.ru_maxrss as u64;
    // Linux and BSD report ru_maxrss in KiB; macOS reports bytes.
    #[cfg(target_os = "macos")]
    let kib = raw / 1024;
    #[cfg(not(target_os = "macos"))]
    let kib = raw;
    Some(kib)
}

#[cfg(not(unix))]
pub fn children_max_rss_kib() -> Option<u64> {
    None
}

pub async fn run_command(command: &str, args: &[String]) -> Result<ExitStatus, BlessError> {
    let result = run_command_with_options(command, args, &RunOptions::default()).await?;
    Ok(result.status)
}

pub async fn run_command_with_options(
    command: &str,
    args: &[String],
    opts: &RunOptions,
) -> Result<RunResult, BlessError> {
    run_in_directory(command, args, opts, None, None).await
}

pub(crate) async fn run_in_directory(
    command: &str,
    args: &[String],
    opts: &RunOptions,
    cwd: Option<&std::path::Path>,
    exported_run_uuid: Option<&str>,
) -> Result<RunResult, BlessError> {
    let scrubbed = normalize_scrub_env(&opts.scrub_env)?;

    // Register Unix termination handlers before spawning so a SIGTERM/SIGINT
    // arriving immediately after fork is still forwarded cleanly.
    #[cfg(unix)]
    terminal::watch_senders()?;
    #[cfg(unix)]
    let sigterm = signal(SignalKind::terminate())?;
    #[cfg(unix)]
    let sigint = signal(SignalKind::interrupt())?;

    // argv is passed through as a vector. Bless does not join it into a shell
    // command, so arguments that look like flags stay arguments of `command`.
    let mut cmd = Command::new(command);
    if let Some(cwd) = cwd {
        cmd.current_dir(cwd);
    }
    if let Some(id) = exported_run_uuid {
        cmd.env("BLESS_RUN_UUID", id);
    }
    cmd.args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    for key in &scrubbed {
        cmd.env_remove(key);
    }

    #[cfg(unix)]
    let group = Group::prepare(&mut cmd);

    let mut child = cmd.spawn()?;

    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| BlessError::Io(std::io::Error::other("stdout pipe unavailable")))?;
    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| BlessError::Io(std::io::Error::other("stderr pipe unavailable")))?;
    #[cfg(unix)]
    let pipes = [
        stdout.as_fd().try_clone_to_owned()?,
        stderr.as_fd().try_clone_to_owned()?,
    ];

    let out_redactor = opts.redactor.clone();
    let stdout_task = tokio::spawn(async move {
        read_log_lines(stdout, "stdout", |line| {
            let clean = out_redactor.redact(&line);
            info!("{clean}");
        })
        .await
    });

    let err_redactor = opts.redactor.clone();
    let stderr_task = tokio::spawn(async move {
        read_log_lines(stderr, "stderr", |line| {
            let clean = err_redactor.redact(&line);
            warn!("{clean}");
        })
        .await
    });

    #[cfg(unix)]
    let (status, signaled_by_bless) =
        wait_and_forward(&mut child, group, sigterm, sigint, opts.term_grace).await?;

    #[cfg(not(unix))]
    let (status, signaled_by_bless) = tokio::select! {
        status = child.wait() => (status?, false),
        _ = tokio::signal::ctrl_c() => {
            let _ = child.kill().await;
            error!("Interrupted by signal");
            (child.wait().await?, true)
        }
    };

    #[cfg(unix)]
    let held_open = |i: usize| has_writer(&pipes[i]);
    // Elsewhere bless cannot tell, so a slow log counts as an open pipe.
    #[cfg(not(unix))]
    let held_open = |_: usize| true;
    let (stdout_done, stderr_done) = tokio::join!(
        finish_reader(stdout_task, || held_open(0)),
        finish_reader(stderr_task, || held_open(1)),
    );
    let (stdout_done, stderr_done) = (stdout_done?, stderr_done?);
    let max_rss_kib = children_max_rss_kib();

    Ok(RunResult {
        status,
        signaled_by_bless,
        max_rss_kib,
        capture_complete: stdout_done && stderr_done,
    })
}

// Buffer a whole physical line before redaction. Splitting a redacted value
// across separately logged chunks could expose part of the value.
const LINE_LIMIT: usize = 1024 * 1024;

async fn read_log_lines<R, F>(reader: R, stream: &str, mut emit: F) -> std::io::Result<bool>
where
    R: AsyncRead + Unpin,
    F: FnMut(String),
{
    let mut reader = BufReader::new(reader);
    let mut buf = Vec::new();
    let mut discard = false;
    let mut complete = true;
    loop {
        let chunk = reader.fill_buf().await?;
        let eof = chunk.is_empty();
        if eof && buf.is_empty() && !discard {
            break;
        }
        let newline = chunk.iter().position(|&byte| byte == b'\n');
        let n = newline.unwrap_or(chunk.len());
        // Allow one pending CR, including when CR and LF span two reads.
        if !discard && n <= LINE_LIMIT + 1 - buf.len() {
            buf.extend_from_slice(&chunk[..n]);
        } else {
            discard = true;
        }
        reader.consume(n + usize::from(newline.is_some()));
        if newline.is_none() && !eof {
            continue;
        }
        if newline.is_some() && buf.last() == Some(&b'\r') {
            buf.pop();
        }
        if discard || buf.len() > LINE_LIMIT {
            error!("{stream} line exceeds {LINE_LIMIT} bytes, entire line omitted");
            complete = false;
        } else {
            match std::str::from_utf8(&buf) {
                Ok(line) => emit(line.to_string()),
                Err(_) => {
                    error!("{stream} contained invalid UTF-8; logging a lossy line and continuing");
                    emit(String::from_utf8_lossy(&buf).into_owned());
                }
            }
        }
        buf.clear();
        discard = false;
    }
    Ok(complete)
}

/// Wait until a reader has the last line of its pipe. Returns whether the log
/// is complete. It is not when another process holds the pipe open. When only
/// bless is behind, with a slow disk or a slow reader of its own output, it
/// takes the time it needs.
async fn finish_reader(
    mut reader: JoinHandle<std::io::Result<bool>>,
    held_open: impl Fn() -> bool,
) -> Result<bool, BlessError> {
    let ended = match tokio::time::timeout(PIPE_DRAIN, &mut reader).await {
        Ok(ended) => ended,
        Err(_) => {
            if held_open() {
                reader.abort();
            }
            // A cancelled reader may still use an encoder, so wait for it too.
            reader.await
        }
    };
    match ended {
        Ok(result) => result.map_err(BlessError::Io),
        Err(err) if err.is_cancelled() => {
            error!("child exited while an output pipe remained open");
            Ok(false)
        }
        Err(err) => Err(BlessError::Io(std::io::Error::other(format!(
            "log reader failed: {err}"
        )))),
    }
}

/// Whether any process can still write to the pipe behind this read end.
#[cfg(unix)]
fn has_writer(pipe: &OwnedFd) -> bool {
    let mut state = libc::pollfd {
        fd: pipe.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    // SAFETY: `state` is one valid entry, and a timeout of 0 does not wait.
    unsafe { libc::poll(&mut state, 1, 0) };
    state.revents & libc::POLLHUP == 0
}

/// Return when the sleep ends. Without one that is never.
#[cfg(unix)]
async fn elapsed(sleep: &mut Option<Pin<Box<tokio::time::Sleep>>>) {
    match sleep {
        Some(sleep) => sleep.await,
        None => std::future::pending().await,
    }
}

/// Wait for the command. A signal that another process sends to bless goes on
/// to the command, which has `grace` to end from the first one on. Also
/// returns whether bless sent a signal.
#[cfg(unix)]
async fn wait_and_forward(
    child: &mut Child,
    group: Group,
    mut sigterm: Signal,
    mut sigint: Signal,
    grace: Duration,
) -> std::io::Result<(ExitStatus, bool)> {
    let pass_on = |child: &Child, sig| {
        if let Some(pid) = child.id() {
            group.signal(pid as i32, sig);
        }
    };
    let mut grace_ends = None;
    loop {
        tokio::select! {
            status = child.wait() => return Ok((status?, grace_ends.is_some())),
            _ = sigterm.recv() => {
                if !group.must_pass_on(libc::SIGTERM) {
                    continue;
                }
                error!("Received SIGTERM; forwarding to the command");
                pass_on(child, libc::SIGTERM);
            }
            _ = sigint.recv() => {
                if !group.must_pass_on(libc::SIGINT) {
                    // The command got this Ctrl-C too and decides whether to end.
                    if grace_ends.is_none() {
                        error!("Received SIGINT");
                    }
                    continue;
                }
                error!("Received SIGINT; forwarding to the command");
                pass_on(child, libc::SIGINT);
            }
            () = elapsed(&mut grace_ends) => {
                error!("The command did not end in {} s; killing it", grace.as_secs());
                pass_on(child, libc::SIGKILL);
                let _ = child.kill().await;
                return Ok((child.wait().await?, true));
            }
        }
        grace_ends.get_or_insert_with(|| Box::pin(tokio::time::sleep(grace)));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    use std::os::unix::process::ExitStatusExt;

    #[cfg(unix)]
    #[test]
    fn maps_unix_signal_to_128_plus_n() {
        let term = ExitStatus::from_raw(libc::SIGTERM);
        assert_eq!(exit_code_from_status(term), 128 + libc::SIGTERM as u8);
        assert_eq!(signal_from_status(term), Some(libc::SIGTERM as u32));

        let kill = ExitStatus::from_raw(libc::SIGKILL);
        assert_eq!(exit_code_from_status(kill), 128 + libc::SIGKILL as u8);
        assert_eq!(signal_from_status(kill), Some(libc::SIGKILL as u32));

        let int = ExitStatus::from_raw(libc::SIGINT);
        assert_eq!(exit_code_from_status(int), 128 + libc::SIGINT as u8);
    }

    #[cfg(unix)]
    #[test]
    fn maps_unix_wait_status_exit_code() {
        let status = ExitStatus::from_raw(42 << 8);
        assert_eq!(exit_code_from_status(status), 42);
        assert_eq!(signal_from_status(status), None);

        let status = ExitStatus::from_raw(0);
        assert_eq!(exit_code_from_status(status), 0);
        assert_eq!(signal_from_status(status), None);
    }

    #[test]
    fn redactor_replaces_longest_first_and_redacts_debug() {
        let redactor = Redactor::from_values(["abc", "abcdef", ""]);
        assert_eq!(
            redactor.redact("key=abcdef and abc"),
            "key=[REDACTED] and [REDACTED]"
        );
        let dbg = format!("{redactor:?}");
        assert!(!dbg.contains("abcdef"), "Debug leaked secret: {dbg}");
        assert!(!dbg.contains("abc"), "Debug leaked secret: {dbg}");
        assert!(dbg.contains("[REDACTED]"), "{dbg}");
    }

    #[test]
    fn normalize_scrub_env_includes_builtin_and_validates() {
        let names = normalize_scrub_env(&["B2_KEY".into(), "MONGODB_URI".into()]).unwrap();
        assert_eq!(names, vec!["B2_KEY".to_string(), "MONGODB_URI".to_string()]);
        assert!(normalize_scrub_env(&["BAD=NAME".into()]).is_err());
        assert!(normalize_scrub_env(&["".into()]).is_err());
    }
}
