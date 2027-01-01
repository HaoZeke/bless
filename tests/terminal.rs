//! At a terminal a command behaves under bless as it does without it. Without a
//! terminal one signal reaches everything the command started.
#![cfg(unix)]

use serde_json::Value;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};
use std::{ptr, thread};

const BLESS: &str = env!("CARGO_BIN_EXE_bless");

/// A bash script in a session of its own. Its output goes to the file `out`.
struct Session {
    dir: tempfile::TempDir,
    child: Child,
    keyboard: Option<File>,
}

impl Session {
    fn at_terminal(script: &str) -> Self {
        let (mut near, mut far) = (-1, -1);
        // SAFETY: openpty sets both descriptors, and each one gets a single owner.
        let (keyboard, terminal) = unsafe {
            let none = ptr::null_mut();
            let rc = libc::openpty(&mut near, &mut far, none, ptr::null_mut(), ptr::null_mut());
            assert_eq!(rc, 0, "{}", io::Error::last_os_error());
            libc::fcntl(near, libc::F_SETFL, libc::O_NONBLOCK);
            (File::from_raw_fd(near), OwnedFd::from_raw_fd(far))
        };
        Self::start(script, Some((keyboard, terminal)))
    }

    fn without_terminal(script: &str) -> Self {
        Self::start(script, None)
    }

    fn start(script: &str, pty: Option<(File, OwnedFd)>) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let out = File::create(dir.path().join("out")).unwrap();
        let (keyboard, terminal) = pty.unzip();
        let fd = terminal.as_ref().map(AsRawFd::as_raw_fd);
        let mut cmd = Command::new("bash");
        // SAFETY: these calls are async-signal-safe and use no shared memory.
        unsafe {
            cmd.pre_exec(move || {
                libc::signal(libc::SIGINT, libc::SIG_DFL);
                let attached = libc::setsid() != -1
                    && fd.is_none_or(|fd| libc::ioctl(fd, libc::TIOCSCTTY as _, 0) != -1);
                attached.then_some(()).ok_or_else(io::Error::last_os_error)
            });
        }
        let child = cmd
            .args(["-c", script])
            .env("BLESS", BLESS)
            .current_dir(dir.path())
            .stdin(terminal.map_or_else(Stdio::null, Stdio::from))
            .stdout(out.try_clone().unwrap())
            .stderr(out)
            .spawn()
            .unwrap();
        Self {
            dir,
            child,
            keyboard,
        }
    }

    fn has(&self, name: &str) -> bool {
        self.dir.path().join(name).exists()
    }

    fn text(&self, name: &str) -> String {
        fs::read_to_string(self.dir.path().join(name)).unwrap()
    }

    fn type_in(&mut self, keys: &str) {
        let keyboard = self.keyboard.as_mut().unwrap();
        keyboard.write_all(keys.as_bytes()).unwrap();
    }

    fn close_terminal(&mut self) {
        self.keyboard = None;
    }

    /// Take what the terminal shows, as a terminal program does. macOS ends the
    /// first process of a session only after that.
    fn read_screen(&mut self) {
        if let Some(screen) = &mut self.keyboard {
            while matches!(screen.read(&mut [0; 1024]), Ok(1..)) {}
        }
    }

    fn poll<T>(&mut self, mut ready: impl FnMut(&mut Self) -> Option<T>) -> T {
        let end = Instant::now() + Duration::from_secs(20);
        loop {
            self.read_screen();
            if let Some(value) = ready(self) {
                return value;
            }
            assert!(Instant::now() < end, "timed out: {}", self.text("out"));
            thread::sleep(Duration::from_millis(10));
        }
    }

    /// Wait for the command to write the file `ready`.
    fn until_ready(&mut self) {
        self.poll(|s| s.has("ready").then_some(()));
    }

    fn wait(&mut self) -> ExitStatus {
        self.poll(|s| s.child.try_wait().unwrap())
    }

    fn receipt(&self, name: &str) -> Value {
        let out = Command::new(BLESS)
            .current_dir(self.dir.path())
            .args(["receipt", name, "--json"])
            .output()
            .unwrap();
        assert!(out.status.success(), "{}", self.text("out"));
        serde_json::from_slice(&out.stdout).unwrap()
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        self.keyboard = None;
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn send(pid: u32, sig: i32) {
    // SAFETY: kill takes plain numbers.
    assert_eq!(unsafe { libc::kill(pid as i32, sig) }, 0);
}

#[test]
fn a_command_and_the_one_after_it_read_what_is_typed() {
    let mut s = Session::at_terminal(r#""$BLESS" -- head -n1 && head -n1 >next"#);
    s.type_in("first\nsecond\n");
    assert!(s.wait().success(), "{}", s.text("out"));
    assert!(s.text("out").contains("first"));
    assert_eq!(s.text("next"), "second\n");
}

#[test]
fn a_command_in_the_background_reads_after_fg() {
    // The bash of macOS notices a stopped job only when it is interactive, and
    // hands the terminal over through its standard error. A read that was
    // stopped fails there, and the one of a shell tries again.
    let mut s = Session::at_terminal(
        r#"exec bash --norc -i -c '
             "$BLESS" -- sh -c "read -r line; echo got \$line" &
             sleep 0.5
             fg' 2>/dev/tty"#,
    );
    s.type_in("typed\n");
    assert!(s.wait().success(), "{}", s.text("out"));
    assert!(s.text("out").contains("got typed"), "{}", s.text("out"));
}

#[test]
fn ctrl_c_stops_the_command_and_the_script_around_it() {
    let mut s = Session::at_terminal(
        r#"for i in 1 2; do
             "$BLESS" --receipt "$i.bin" -- sh -c '>ready; exec sleep 60'
             >"over-$i"
           done"#,
    );
    s.until_ready();
    s.type_in("\x03");
    assert_eq!(s.wait().signal(), Some(libc::SIGINT));
    assert!(!s.has("over-1"));
    let receipt = s.receipt("1.bin");
    assert_eq!(receipt["exit_code"], 130);
    assert_eq!(receipt["signal"], libc::SIGINT);
    assert_eq!(receipt["signaled_by_bless"], false);
}

#[test]
fn ctrl_c_ends_a_run_in_the_background_of_a_script() {
    let mut s = Session::at_terminal(
        r#""$BLESS" --receipt run.bin -- sh -c '>ready; exec sleep 60' & wait"#,
    );
    s.until_ready();
    s.type_in("\x03");
    s.poll(|s| s.has("run.bin").then_some(()));
    assert_eq!(s.receipt("run.bin")["signal"], libc::SIGINT);
}

#[test]
fn a_command_that_handles_ctrl_c_ends_in_its_own_time() {
    let mut s = Session::at_terminal(
        r#"exec "$BLESS" --receipt run.bin -- bash -c '
             trap "sleep 1; >cleaned; exit 7" INT
             >ready
             while :; do sleep 0.05; done'"#,
    );
    s.until_ready();
    s.type_in("\x03");
    assert_eq!(s.wait().code(), Some(7), "{}", s.text("out"));
    assert!(s.has("cleaned"));
    assert_eq!(s.receipt("run.bin")["exit_code"], 7);
}

#[test]
fn a_run_outlasts_its_terminal() {
    let mut s = Session::at_terminal(
        r#"exec "$BLESS" --receipt run.bin -- sh -c '>ready; sleep 0.5; >finished'"#,
    );
    s.until_ready();
    s.close_terminal();
    assert!(s.wait().success(), "{}", s.text("out"));
    assert!(s.has("finished"));
    assert_eq!(s.receipt("run.bin")["exit_code"], 0);
}

/// How to start a script.
type Start = fn(&str) -> Session;

/// Where a run is, and a signal with which a process stops it there. macOS does
/// not tell a SIGINT to a run in the foreground from a Ctrl-C.
fn stops() -> impl Iterator<Item = (Start, i32)> {
    let stops: [(Start, i32); 4] = [
        (Session::without_terminal, libc::SIGINT),
        (Session::without_terminal, libc::SIGTERM),
        (Session::at_terminal, libc::SIGTERM),
        (Session::at_terminal, libc::SIGINT),
    ];
    let known = if cfg!(target_os = "linux") { 4 } else { 3 };
    stops.into_iter().take(known)
}

#[test]
fn a_command_has_time_to_end_after_a_signal_from_a_process() {
    for (start, sig) in stops() {
        let mut s = start(
            r#"exec "$BLESS" --receipt run.bin -- bash -c '
                 trap "trap : INT TERM; sleep 0.6; sleep 0.6; >cleaned; exit 7" INT TERM
                 >ready
                 while :; do sleep 0.05; done'"#,
        );
        s.until_ready();
        send(s.child.id(), sig);
        assert_eq!(s.wait().code(), Some(7), "{}", s.text("out"));
        assert!(s.has("cleaned"));
        let receipt = s.receipt("run.bin");
        assert_eq!(receipt["exit_code"], 7);
        assert_eq!(receipt["signaled_by_bless"], true);
        // Where bless leads the group it gets its own signal as well.
        let shown = s.text("out");
        assert_eq!(shown.matches("Received").count(), 1, "{shown}");
    }
}

#[test]
fn an_interrupt_from_a_process_reaches_a_run_in_the_background() {
    let mut s = Session::at_terminal(
        r#"set -m
           "$BLESS" --receipt run.bin -- sh -c '
             while [ ! -s pid ]; do sleep 0.01; done
             >ready; exec sleep 60' &
           echo $! >pid
           wait"#,
    );
    s.until_ready();
    send(s.text("pid").trim().parse().unwrap(), libc::SIGINT);
    assert!(s.wait().success(), "{}", s.text("out"));
    let receipt = s.receipt("run.bin");
    assert_eq!(receipt["signal"], libc::SIGINT);
    assert_eq!(receipt["signaled_by_bless"], true);
}

#[test]
fn an_interrupt_from_a_process_reaches_a_run_in_the_foreground_on_linux() {
    let mut s = Session::at_terminal(
        r#"exec "$BLESS" -- bash -c '
             trap ">interrupted" INT
             trap "exit 9" TERM
             >ready
             while :; do sleep 0.05; done'"#,
    );
    s.until_ready();
    send(s.child.id(), libc::SIGINT);
    s.poll(|s| s.text("out").contains("Received SIGINT").then_some(()));
    send(s.child.id(), libc::SIGTERM);
    assert_eq!(s.wait().code(), Some(9), "{}", s.text("out"));
    assert_eq!(s.has("interrupted"), cfg!(target_os = "linux"));
}

#[test]
fn a_signal_during_the_grace_period_reaches_the_command_too() {
    let mut s = Session::without_terminal(
        r#"exec "$BLESS" --term-grace-secs 600 --receipt run.bin -- bash -c '
             trap ">interrupted" INT
             trap "exit 9" TERM
             >ready
             while :; do sleep 0.05; done'"#,
    );
    s.until_ready();
    send(s.child.id(), libc::SIGINT);
    s.poll(|s| s.has("interrupted").then_some(()));
    send(s.child.id(), libc::SIGTERM);
    assert_eq!(s.wait().code(), Some(9), "{}", s.text("out"));
    assert_eq!(s.receipt("run.bin")["signaled_by_bless"], true);
}

#[test]
fn a_command_that_ignores_signals_is_killed_after_the_grace_period() {
    let mut s = Session::without_terminal(
        r#"exec "$BLESS" --term-grace-secs 1 --receipt run.bin -- sh -c '
             trap "" INT
             >ready
             while :; do sleep 0.05; done'"#,
    );
    s.until_ready();
    let sent = Instant::now();
    send(s.child.id(), libc::SIGINT);
    assert_eq!(s.wait().code(), Some(137), "{}", s.text("out"));
    assert!(sent.elapsed() >= Duration::from_secs(1));
    assert!(
        s.text("out").contains("did not end in 1 s"),
        "{}",
        s.text("out")
    );
    assert_eq!(s.receipt("run.bin")["signal"], libc::SIGKILL);
}

/// The `sleep` holds the output open. If it outlived the command, the capture
/// would be incomplete and there would be no receipt.
const TREE: &str = r#"exec "$BLESS" --receipt run.bin -- sh -c '>ready; sleep 60; :'"#;

#[test]
fn a_signal_to_bless_reaches_what_the_command_started() {
    for (start, sig) in stops() {
        let mut s = start(TREE);
        s.until_ready();
        send(s.child.id(), sig);
        let ended = s.wait();
        if sig == libc::SIGINT {
            assert_eq!(ended.signal(), Some(sig), "{}", s.text("out"));
        } else {
            assert_eq!(ended.code(), Some(128 + sig), "{}", s.text("out"));
        }
        let receipt = s.receipt("run.bin");
        assert_eq!(receipt["signal"], sig);
        assert_eq!(receipt["signaled_by_bless"], true);
    }
}

#[test]
fn a_signal_to_bless_in_a_script_spares_the_script() {
    let mut s = Session::at_terminal(
        r#""$BLESS" --receipt run.bin -- sh -c '
             while [ ! -s pid ]; do sleep 0.01; done
             >ready; exec sleep 60' &
           echo $! >pid
           wait $!
           echo $? >status"#,
    );
    s.until_ready();
    let pid = s.text("pid").trim().parse().unwrap();
    send(pid, libc::SIGTERM);
    assert!(s.wait().success(), "{}", s.text("out"));
    assert_eq!(s.text("status"), "143\n");
    assert_eq!(s.receipt("run.bin")["signal"], libc::SIGTERM);
}
