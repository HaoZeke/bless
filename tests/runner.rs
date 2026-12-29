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

    #[test]
    fn binary_dir_wraps_and_queries_in_target_directory() {
        let dir = tempfile::tempdir().unwrap();
        let log_dir = dir.path().join("run-logs");
        let work_dir = dir.path().join("caller-cwd");
        std::fs::create_dir_all(&work_dir).unwrap();

        let status = std::process::Command::new(env!("CARGO_BIN_EXE_bless"))
            .current_dir(&work_dir)
            .args([
                "--label",
                "hpcstep",
                "--dir",
                log_dir.to_str().unwrap(),
                "--",
                "echo",
                "from-dir-test",
            ])
            .status()
            .expect("spawn bless with --dir");
        assert!(status.success());

        let ls = std::process::Command::new(env!("CARGO_BIN_EXE_bless"))
            .current_dir(&work_dir)
            .args(["--dir", log_dir.to_str().unwrap(), "ls"])
            .output()
            .expect("spawn bless ls");
        assert!(ls.status.success());
        let ls_out = String::from_utf8_lossy(&ls.stdout);
        let row = ls_out.lines().nth(1).expect("expected one run row");
        let uuid = row.split('\t').next().expect("uuid column");
        assert!(row.contains("\thpcstep\t"), "{ls_out}");

        let fetch = std::process::Command::new(env!("CARGO_BIN_EXE_bless"))
            .current_dir(&work_dir)
            .args(["fetch", uuid, "--dir", log_dir.to_str().unwrap()])
            .output()
            .expect("spawn bless fetch");
        assert!(fetch.status.success(), "{fetch:?}");
        assert!(work_dir.join(format!("{uuid}.log.gz")).exists());
    }

    #[test]
    fn binary_receipt_capnp_roundtrip_slurm_sha256_and_no_json_fallback() {
        use sha2::{Digest, Sha256};

        let dir = tempfile::tempdir().unwrap();
        let log_path = dir.path().join("step.log.gz");
        let receipt_path = dir.path().join("step.capnp.bin");

        let status = std::process::Command::new(env!("CARGO_BIN_EXE_bless"))
            .env("SLURM_JOB_ID", "2009359")
            .env("SLURM_JOB_PARTITION", "128cpu_256mem")
            .env("SLURM_JOB_NODELIST", "amd-compute-2")
            .args([
                "--label",
                "s5core",
                "-o",
                log_path.to_str().unwrap(),
                "--receipt",
                receipt_path.to_str().unwrap(),
                "--",
                "bash",
                "-c",
                "echo capnp-receipt-ok",
            ])
            .status()
            .expect("spawn bless with --receipt");
        assert!(status.success());

        // On-disk receipt must be binary Cap'n Proto, never JSON.
        let raw_receipt = std::fs::read(&receipt_path).unwrap();
        assert!(!raw_receipt.is_empty());
        assert!(
            serde_json::from_slice::<serde_json::Value>(&raw_receipt).is_err(),
            "receipt on disk must be binary Cap'n Proto, not JSON"
        );

        // Compute independent SHA-256 of finalized gzip file.
        let gz_bytes = std::fs::read(&log_path).unwrap();
        let expected_sha = format!("{:x}", Sha256::digest(&gz_bytes));

        // Default TSV inspection
        let tsv = std::process::Command::new(env!("CARGO_BIN_EXE_bless"))
            .args(["receipt", receipt_path.to_str().unwrap()])
            .output()
            .expect("bless receipt");
        assert!(tsv.status.success(), "{tsv:?}");
        let tsv_text = String::from_utf8_lossy(&tsv.stdout);
        assert!(tsv_text.contains("schema_version\t1\n"), "{tsv_text}");
        assert!(tsv_text.contains("label\ts5core\n"), "{tsv_text}");
        assert!(tsv_text.contains("exit_code\t0\n"), "{tsv_text}");
        assert!(tsv_text.contains("slurm.job_id\t2009359\n"), "{tsv_text}");
        assert!(tsv_text.contains(&expected_sha), "{tsv_text}");

        // Opt-in JSON inspection view
        let json_out = std::process::Command::new(env!("CARGO_BIN_EXE_bless"))
            .args(["receipt", receipt_path.to_str().unwrap(), "--json"])
            .output()
            .expect("bless receipt --json");
        assert!(json_out.status.success(), "{json_out:?}");
        let parsed: serde_json::Value = serde_json::from_slice(&json_out.stdout).unwrap();
        assert_eq!(parsed["schema_version"], 1);
        assert_eq!(parsed["label"], "s5core");
        assert_eq!(parsed["exit_code"], 0);
        assert_eq!(parsed["signaled_by_bless"], false);
        assert_eq!(parsed["slurm"]["job_id"], "2009359");
        assert_eq!(parsed["slurm"]["partition"], "128cpu_256mem");
        assert_eq!(parsed["slurm"]["nodelist"], "amd-compute-2");
        assert_eq!(parsed["logs"][0]["stream"], "combined");
        assert_eq!(parsed["logs"][0]["size_bytes"], gz_bytes.len() as u64);
        assert_eq!(parsed["logs"][0]["sha256"], expected_sha);
        #[cfg(unix)]
        assert!(parsed["max_rss_kib"].as_u64().is_some());

        // Malformed JSON file must be rejected without binary-to-JSON fallback.
        let fake_json = dir.path().join("fake.json");
        std::fs::write(&fake_json, br#"{"schema_version":1}"#).unwrap();
        let bad = std::process::Command::new(env!("CARGO_BIN_EXE_bless"))
            .args(["receipt", fake_json.to_str().unwrap()])
            .output()
            .expect("bless receipt on json");
        assert_eq!(bad.status.code(), Some(1));
    }

    #[test]
    fn binary_scrub_env_and_redact_env_protect_secrets() {
        use flate2::read::GzDecoder;
        use std::io::Read;

        let dir = tempfile::tempdir().unwrap();
        let log_path = dir.path().join("secrets.log.gz");
        let receipt_path = dir.path().join("secrets.capnp.bin");
        let scrubbed_val = "SCRUB_ME_99999";
        let redacted_val = "TOP_SECRET_B2_TOKEN_4242";

        let out = std::process::Command::new(env!("CARGO_BIN_EXE_bless"))
            .env("MY_SCRUBBED_TOKEN", scrubbed_val)
            .env("MY_B2_SECRET", redacted_val)
            .args([
                "--label",
                "secrun",
                "-o",
                log_path.to_str().unwrap(),
                "--receipt",
                receipt_path.to_str().unwrap(),
                "--scrub-env",
                "MY_SCRUBBED_TOKEN",
                "--redact-env",
                "MY_B2_SECRET",
                "--",
                "bash",
                "-c",
                r#"printf 'scrub=[%s] len=%d leak=%s\n' "${MY_SCRUBBED_TOKEN:-}" "${#MY_B2_SECRET}" "$MY_B2_SECRET"; printf 'err=%s\n' "$MY_B2_SECRET" >&2"#,
            ])
            .output()
            .expect("spawn bless with scrub/redact");
        assert!(out.status.success(), "{out:?}");

        let stdout_text = String::from_utf8_lossy(&out.stdout);
        assert!(stdout_text.contains("scrub=[]"), "{stdout_text}");
        assert!(
            stdout_text.contains(&format!("len={}", redacted_val.len())),
            "child must still see redacted var in its env: {stdout_text}"
        );
        assert!(stdout_text.contains("leak=[REDACTED]"), "{stdout_text}");
        assert!(stdout_text.contains("err=[REDACTED]"), "{stdout_text}");
        assert!(!stdout_text.contains(scrubbed_val), "{stdout_text}");
        assert!(!stdout_text.contains(redacted_val), "{stdout_text}");

        let mut gz_text = String::new();
        GzDecoder::new(std::fs::File::open(&log_path).unwrap())
            .read_to_string(&mut gz_text)
            .unwrap();
        assert!(gz_text.contains("leak=[REDACTED]"), "{gz_text}");
        assert!(gz_text.contains("err=[REDACTED]"), "{gz_text}");
        assert!(!gz_text.contains(redacted_val), "{gz_text}");
        assert!(!gz_text.contains(scrubbed_val), "{gz_text}");

        let raw_receipt = std::fs::read(&receipt_path).unwrap();
        assert!(
            !raw_receipt
                .windows(redacted_val.len())
                .any(|w| w == redacted_val.as_bytes()),
            "receipt bytes must never contain secret values"
        );
        let json_out = std::process::Command::new(env!("CARGO_BIN_EXE_bless"))
            .args(["receipt", receipt_path.to_str().unwrap(), "--json"])
            .output()
            .expect("bless receipt --json");
        let parsed: serde_json::Value = serde_json::from_slice(&json_out.stdout).unwrap();
        assert!(parsed["scrubbed_env"]
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v == "MY_SCRUBBED_TOKEN"));
        assert!(parsed["redacted_env"]
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v == "MY_B2_SECRET"));
    }

    #[cfg(unix)]
    #[test]
    fn binary_sigterm_forwards_to_child_finalizes_gzip_and_writes_receipt() {
        use flate2::read::GzDecoder;
        use std::io::{BufRead, BufReader, Read};
        use std::process::{Command, Stdio};
        use std::time::{Duration, Instant};

        let dir = tempfile::tempdir().unwrap();
        let log_path = dir.path().join("term.log.gz");
        let receipt_path = dir.path().join("term.capnp.bin");

        let mut child = Command::new(env!("CARGO_BIN_EXE_bless"))
            .args([
                "--label",
                "slurm-term",
                "--term-grace-secs",
                "3",
                "-o",
                log_path.to_str().unwrap(),
                "--receipt",
                receipt_path.to_str().unwrap(),
                "--",
                "bash",
                "-c",
                r#"trap 'echo child-caught-sigterm; exit 143' TERM; echo child-ready; while true; do sleep 0.1; done"#,
            ])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn bless for SIGTERM test");

        let stdout = child.stdout.take().expect("stdout piped");
        let (tx, rx) = std::sync::mpsc::channel::<String>();
        std::thread::spawn(move || {
            let reader = BufReader::new(stdout);
            for line in reader.lines().map_while(Result::ok) {
                let _ = tx.send(line);
            }
        });

        let deadline = Instant::now() + Duration::from_secs(5);
        let mut ready = false;
        while Instant::now() < deadline {
            if let Ok(line) = rx.recv_timeout(Duration::from_millis(50)) {
                if line.contains("child-ready") {
                    ready = true;
                    break;
                }
            }
        }
        assert!(ready, "child never printed child-ready before timeout");

        // SAFETY: sending SIGTERM to our spawned bless test subprocess.
        unsafe {
            libc::kill(child.id() as libc::pid_t, libc::SIGTERM);
        }

        let status = child.wait().expect("wait bless after SIGTERM");
        assert_eq!(status.code(), Some(143));

        // Gzip trailer must be intact and contain the child's trap line.
        let mut gz_text = String::new();
        GzDecoder::new(std::fs::File::open(&log_path).unwrap())
            .read_to_string(&mut gz_text)
            .expect("gzip must be cleanly finalized on SIGTERM");
        assert!(gz_text.contains("child-caught-sigterm"), "{gz_text}");

        // Cap'n Proto receipt must be written and record signaled_by_bless = true.
        let json_out = Command::new(env!("CARGO_BIN_EXE_bless"))
            .args(["receipt", receipt_path.to_str().unwrap(), "--json"])
            .output()
            .expect("inspect SIGTERM receipt");
        assert!(json_out.status.success(), "{json_out:?}");
        let parsed: serde_json::Value = serde_json::from_slice(&json_out.stdout).unwrap();
        assert_eq!(parsed["exit_code"], 143);
        assert_eq!(parsed["signaled_by_bless"], true);
        assert_eq!(parsed["logs"].as_array().unwrap().len(), 1);
    }
}
