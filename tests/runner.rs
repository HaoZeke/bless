#[cfg(test)]
mod tests {
    use std::sync::{Mutex, Once};

    use bless::runner::run_command;

    static CAPTURED: Mutex<Vec<String>> = Mutex::new(Vec::new());
    static LOGGER: Once = Once::new();
    static ENV_LOCK: Mutex<()> = Mutex::new(());

    struct CaptureLogger;

    impl log::Log for CaptureLogger {
        fn enabled(&self, _metadata: &log::Metadata) -> bool {
            true
        }

        fn log(&self, record: &log::Record) {
            CAPTURED.lock().unwrap().push(record.args().to_string());
        }

        fn flush(&self) {}
    }

    fn init_capture_logger() {
        LOGGER.call_once(|| {
            let _ = log::set_boxed_logger(Box::new(CaptureLogger));
            log::set_max_level(log::LevelFilter::Info);
        });
    }

    fn captured_lines() -> Vec<String> {
        CAPTURED.lock().unwrap().clone()
    }

    #[tokio::test]
    async fn test_successful_command() {
        let result = run_command("echo", &["hello".into()]).await;
        assert!(result.is_ok(), "Expected command to succeed");
        let status = result.unwrap();
        assert!(status.success());
    }

    #[tokio::test]
    async fn test_true_command() {
        let result = run_command("true", &[]).await;
        assert!(result.is_ok(), "Expected true to succeed");
        let status = result.unwrap();
        assert!(status.success());
        assert_eq!(bless::runner::exit_code_from_status(status), 0);
    }

    #[tokio::test]
    async fn test_printf_burst_is_drained() {
        init_capture_logger();
        let args = [
            "-c".into(),
            "i=1; while [ \"$i\" -le 500 ]; do printf 'bless-drain-burst-%s\\n' \"$i\"; i=$((i+1)); done".into(),
        ];
        let status = run_command("bash", &args).await.expect("printf burst");
        assert!(status.success());
        let prefix = "bless-drain-burst-";
        let mut got: Vec<u32> = captured_lines()
            .into_iter()
            .filter_map(|line| line.strip_prefix(prefix)?.parse().ok())
            .collect();
        got.sort_unstable();
        got.dedup();
        assert_eq!(got, (1..=500).collect::<Vec<_>>());
    }

    #[tokio::test]
    async fn test_grandchild_holding_pipe_does_not_hang() {
        let args = ["-c".into(), "sleep 10 & echo done".into()];
        let fut = run_command("bash", &args);
        let result = tokio::time::timeout(std::time::Duration::from_secs(5), fut).await;
        assert!(
            result.is_ok(),
            "run_command must return after the child exits even if a grandchild holds a pipe"
        );
        let status = result.unwrap().expect("run_command should succeed");
        assert!(status.success());
    }

    #[tokio::test]
    async fn test_failing_command() {
        let result = run_command("false", &[]).await;
        assert!(
            result.is_ok(),
            "Command should return Ok with non-zero status"
        );
        let status = result.unwrap();
        assert!(!status.success());
    }

    #[tokio::test]
    async fn test_nonexistent_command() {
        let result = run_command("nonexistent_command_xyz", &[]).await;
        assert!(result.is_err(), "Expected error for nonexistent command");
    }

    #[tokio::test]
    async fn test_exit_code_passthrough() {
        let result = run_command("bash", &["-c".into(), "exit 42".into()]).await;
        assert!(result.is_ok());
        let status = result.unwrap();
        assert_eq!(status.code(), Some(42));
        assert_eq!(bless::runner::exit_code_from_status(status), 42);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_signal_death_maps_to_128_plus_signal() {
        let result = run_command("bash", &["-c".into(), "kill -s TERM $$".into()]).await;
        assert!(result.is_ok());
        let status = result.unwrap();
        assert_eq!(status.code(), None);
        assert_eq!(bless::runner::exit_code_from_status(status), 128 + 15);
    }

    #[tokio::test]
    async fn invalid_utf8_does_not_drop_following_lines() {
        init_capture_logger();
        let script =
            r#"printf 'before-utf8-marker\n'; printf '\377\n'; printf 'after-utf8-marker\n'"#;
        let status = run_command("bash", &["-c".into(), script.into()])
            .await
            .expect("command should still finish");
        assert!(status.success());
        let lines = captured_lines();
        assert!(
            lines.iter().any(|line| line.contains("before-utf8-marker")),
            "{lines:?}"
        );
        assert!(
            lines.iter().any(|line| line.contains("after-utf8-marker")),
            "{lines:?}"
        );
        assert!(
            lines.iter().any(|line| line.contains("invalid UTF-8")),
            "{lines:?}"
        );
    }

    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn child_does_not_inherit_mongodb_uri() {
        init_capture_logger();
        let _guard = ENV_LOCK.lock().unwrap();
        let prev = std::env::var("MONGODB_URI").ok();
        let secret = "mongodb://user:s3cret@127.0.0.1/bless";
        // SAFETY: exclusive ENV_LOCK. set_var is unsafe on rustc 1.87+.
        #[allow(unused_unsafe)]
        unsafe {
            std::env::set_var("MONGODB_URI", secret);
        }
        struct Restore(Option<String>);
        impl Drop for Restore {
            fn drop(&mut self) {
                #[allow(unused_unsafe)]
                unsafe {
                    match &self.0 {
                        Some(value) => std::env::set_var("MONGODB_URI", value),
                        None => std::env::remove_var("MONGODB_URI"),
                    }
                }
            }
        }
        let _restore = Restore(prev);

        let script = r#"printf 'bless-env-marker=[%s]\n' "$MONGODB_URI""#;
        let status = run_command("bash", &["-c".into(), script.into()])
            .await
            .expect("env probe");
        assert!(status.success());
        let lines = captured_lines();
        let hit = lines
            .iter()
            .find(|line| line.contains("bless-env-marker="))
            .unwrap_or_else(|| panic!("missing marker in {lines:?}"));
        assert!(
            hit.contains("bless-env-marker=[]"),
            "child saw MONGODB_URI: {hit}"
        );
        assert!(!hit.contains("s3cret"), "{hit}");
    }

    #[tokio::test]
    async fn test_command_with_stdout_and_stderr() {
        // run_command logs stdout as INFO and stderr as WARN via the log crate
        // This test verifies the command completes successfully
        let result = run_command("bash", &["-c".into(), "echo out && echo err 1>&2".into()]).await;
        assert!(result.is_ok());
        assert!(result.unwrap().success());
    }

    #[test]
    fn binary_passthrough_exit_42() {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("run.log.gz");
        let status = std::process::Command::new(env!("CARGO_BIN_EXE_bless"))
            .args(["-o", out.to_str().unwrap(), "--", "bash", "-c", "exit 42"])
            .status()
            .expect("spawn bless");
        assert_eq!(status.code(), Some(42));
    }

    #[test]
    fn binary_self_error_exits_1_and_prefixes_stderr() {
        let output = std::process::Command::new(env!("CARGO_BIN_EXE_bless"))
            .args(["-o", "/no/such/dir/x.log.gz", "--", "true"])
            .output()
            .expect("spawn bless");
        assert_eq!(output.status.code(), Some(1));
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.starts_with("bless:"),
            "stderr should start with bless:, got {stderr:?}"
        );
    }

    #[cfg(feature = "serve")]
    #[test]
    fn binary_remote_closes_when_local_gzip_open_fails() {
        use std::io::{BufRead, BufReader};
        use std::process::{Command, Stdio};
        use std::time::{Duration, Instant};

        let data = tempfile::tempdir().unwrap();
        let port = {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            listener.local_addr().unwrap().port()
        };
        let serve_addr = format!("127.0.0.1:{port}");
        let mut server = Command::new(env!("CARGO_BIN_EXE_bless"))
            .args(["--serve", &serve_addr])
            .env("XDG_DATA_HOME", data.path())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn bless --serve");

        let stderr = server.stderr.take().expect("server stderr");
        let (tx, rx) = std::sync::mpsc::channel::<String>();
        std::thread::spawn(move || {
            let reader = BufReader::new(stderr);
            for line in reader.lines().map_while(Result::ok) {
                let _ = tx.send(line);
            }
        });

        let deadline = Instant::now() + Duration::from_secs(5);
        let mut listen_addr = None;
        while Instant::now() < deadline {
            match rx.recv_timeout(Duration::from_millis(50)) {
                Ok(line) => {
                    if let Some(rest) = line.strip_prefix("[serve] listening on ") {
                        listen_addr = Some(rest.trim().to_string());
                        break;
                    }
                }
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
            }
        }
        let addr = listen_addr.expect("serve should print listening address");

        let status = Command::new(env!("CARGO_BIN_EXE_bless"))
            .args([
                "--remote",
                &addr,
                "--local",
                "-o",
                "/no/such/dir/bless-missing.gz",
                "--",
                "true",
            ])
            .status()
            .expect("spawn bless --remote");
        assert_eq!(status.code(), Some(1));

        let index = data
            .path()
            .join("bless")
            .join("sessions")
            .join("index.json");
        let index_deadline = Instant::now() + Duration::from_secs(2);
        while !index.exists() && Instant::now() < index_deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        let body = std::fs::read_to_string(&index).unwrap_or_else(|e| {
            let _ = server.kill();
            panic!("expected closed-session index at {}: {e}", index.display());
        });
        assert!(
            body.contains("\"exit_code\":1"),
            "server should record close after logger failure, got {body}"
        );

        let _ = server.kill();
        let _ = server.wait();
    }
}
