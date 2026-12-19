use std::process::{ExitStatus, Stdio};
use std::time::Duration;

use log::{error, info, warn};
use tokio::io::{AsyncBufReadExt, AsyncRead, BufReader};
use tokio::process::{Child, Command};

use crate::error::BlessError;

#[cfg(unix)]
use std::os::unix::process::ExitStatusExt;

const PIPE_DRAIN: Duration = Duration::from_millis(250);

/// Bless reads this for its own MongoDB client. Wrapped commands must not
/// inherit the credential. Every other variable is left intact.
const SCRUBBED_ENV: &[&str] = &["MONGODB_URI"];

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

pub async fn run_command(command: &str, args: &[String]) -> Result<ExitStatus, BlessError> {
    // argv is passed through as a vector. Bless does not join it into a shell
    // command, so arguments that look like flags stay arguments of `command`.
    let mut cmd = Command::new(command);
    cmd.args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    for key in SCRUBBED_ENV {
        cmd.env_remove(key);
    }

    #[cfg(unix)]
    {
        cmd.process_group(0);
    }

    let mut child = cmd.spawn()?;

    let stdout = child.stdout.take().expect("stdout piped");
    let stderr = child.stderr.take().expect("stderr piped");

    let stdout_task =
        tokio::spawn(async move { read_log_lines(stdout, "stdout", |line| info!("{line}")).await });

    let stderr_task =
        tokio::spawn(async move { read_log_lines(stderr, "stderr", |line| warn!("{line}")).await });

    let status = tokio::select! {
        status = child.wait() => status?,
        _ = tokio::signal::ctrl_c() => {
            interrupt_child(&mut child).await;
            error!("Interrupted by signal");
            child.wait().await?
        }
    };

    drain_readers(stdout_task, stderr_task).await?;

    Ok(status)
}

async fn read_log_lines<R, F>(reader: R, stream: &str, mut emit: F) -> std::io::Result<()>
where
    R: AsyncRead + Unpin,
    F: FnMut(String),
{
    let mut reader = BufReader::new(reader);
    let mut buf = Vec::new();
    loop {
        buf.clear();
        let n = reader.read_until(b'\n', &mut buf).await?;
        if n == 0 {
            break;
        }
        if buf.last() == Some(&b'\n') {
            buf.pop();
            if buf.last() == Some(&b'\r') {
                buf.pop();
            }
        }
        match std::str::from_utf8(&buf) {
            Ok(line) => emit(line.to_string()),
            Err(_) => {
                error!("{stream} contained invalid UTF-8; logging a lossy line and continuing");
                emit(String::from_utf8_lossy(&buf).into_owned());
            }
        }
    }
    Ok(())
}

async fn drain_readers(
    stdout_task: tokio::task::JoinHandle<std::io::Result<()>>,
    stderr_task: tokio::task::JoinHandle<std::io::Result<()>>,
) -> Result<(), BlessError> {
    let stdout_abort = stdout_task.abort_handle();
    let stderr_abort = stderr_task.abort_handle();
    let drain = async {
        let (stdout_res, stderr_res) = tokio::join!(stdout_task, stderr_task);
        join_reader(stdout_res)?;
        join_reader(stderr_res)?;
        Ok(())
    };
    match tokio::time::timeout(PIPE_DRAIN, drain).await {
        Ok(result) => result,
        Err(_) => {
            stdout_abort.abort();
            stderr_abort.abort();
            Ok(())
        }
    }
}

fn join_reader(res: Result<std::io::Result<()>, tokio::task::JoinError>) -> Result<(), BlessError> {
    match res {
        Ok(Ok(())) => Ok(()),
        Ok(Err(err)) => Err(BlessError::Io(err)),
        Err(err) if err.is_cancelled() => Ok(()),
        Err(err) => Err(BlessError::Io(std::io::Error::other(format!(
            "log reader failed: {err}"
        )))),
    }
}

#[cfg(unix)]
async fn interrupt_child(child: &mut Child) {
    const INTERRUPT_GRACE: Duration = Duration::from_millis(200);

    if let Some(pid) = child.id() {
        // process_group(0) makes the child's pid the process group id.
        let pgid = pid as i32;
        // SAFETY: `-pgid` is the child's process group. kill(2) with a
        // negative pid targets that group; ESRCH is ignored if it is gone.
        unsafe {
            libc::kill(-pgid, libc::SIGINT);
        }
        tokio::select! {
            status = child.wait() => {
                let _ = status;
                return;
            }
            _ = tokio::time::sleep(INTERRUPT_GRACE) => {}
        }
        unsafe {
            libc::kill(-pgid, libc::SIGKILL);
        }
    }
    let _ = child.kill().await;
}

#[cfg(windows)]
async fn interrupt_child(child: &mut Child) {
    let _ = child.kill().await;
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

        let kill = ExitStatus::from_raw(libc::SIGKILL);
        assert_eq!(exit_code_from_status(kill), 128 + libc::SIGKILL as u8);

        let int = ExitStatus::from_raw(libc::SIGINT);
        assert_eq!(exit_code_from_status(int), 128 + libc::SIGINT as u8);
    }

    #[cfg(unix)]
    #[test]
    fn maps_unix_wait_status_exit_code() {
        let status = ExitStatus::from_raw(42 << 8);
        assert_eq!(exit_code_from_status(status), 42);

        let status = ExitStatus::from_raw(0);
        assert_eq!(exit_code_from_status(status), 0);
    }
}
