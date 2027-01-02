//! How bless and its command share a terminal.
//!
//! A terminal gives typed input, Ctrl-C and Ctrl-Z to the process group in its
//! foreground. A shell puts bless there, so at a terminal the command stays in
//! the group of bless. In a group of its own it would stop at its first read.
//! A batch job has no terminal. Its command leads a group, so that one signal
//! reaches everything it started.

use std::fs::File;
use std::io;
use std::sync::atomic::{AtomicI32, Ordering};
use std::sync::OnceLock;

use tokio::process::Command;

/// A bit for each signal that another process sent to bless, until bless acts
/// on it.
static FROM_PROCESS: AtomicI32 = AtomicI32::new(0);

/// The process group a command runs in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Group {
    /// A group that the command leads.
    Own,
    /// The group of bless, at a terminal.
    Shared,
}

impl Group {
    /// Choose the group for `cmd` and prepare `cmd` for it.
    pub(crate) fn prepare(cmd: &mut Command) -> Self {
        // Only a process with a controlling terminal can open this.
        if File::open("/dev/tty").is_err() {
            cmd.process_group(0);
            return Self::Own;
        }
        // Like nohup(1), so that the run outlasts the terminal.
        // SAFETY: signal(2) is async-signal-safe and uses no shared memory.
        unsafe {
            cmd.pre_exec(|| match libc::signal(libc::SIGHUP, libc::SIG_IGN) {
                libc::SIG_ERR => Err(io::Error::last_os_error()),
                _ => Ok(()),
            });
        }
        Self::Shared
    }

    /// Whether the command still needs the `sig` that bless received. A
    /// process sends it to bless alone. The terminal sends Ctrl-C to the whole
    /// group, and so does [`Self::signal`] where bless leads the group.
    pub(crate) fn must_pass_on(self, sig: i32) -> bool {
        let bit = 1 << sig;
        FROM_PROCESS.fetch_and(!bit, Ordering::SeqCst) & bit != 0 || self == Self::Own
    }

    /// Send `sig` to the command `pid` and to what it started.
    ///
    /// In a shared group that is possible when bless leads the group, as at a
    /// shell prompt. In a script the group holds the script too, so the signal
    /// goes to the command alone. So does SIGKILL, which bless has to outlive.
    pub(crate) fn signal(self, pid: i32, sig: i32) {
        // SAFETY: these calls take and return plain numbers. A target that has
        // ended gives ESRCH, which needs no action.
        unsafe {
            let target = match self {
                Self::Own => -pid,
                Self::Shared if sig != libc::SIGKILL && libc::getpgrp() == libc::getpid() => 0,
                Self::Shared => pid,
            };
            libc::kill(target, sig);
        }
    }
}

/// Note who sends SIGINT and SIGTERM. Call this before anything else listens
/// for them, because actions run in the order of their registration.
pub(crate) fn watch_senders() -> io::Result<()> {
    static WATCHED: OnceLock<()> = OnceLock::new();
    if WATCHED.get().is_none() {
        for sig in [libc::SIGINT, libc::SIGTERM] {
            // SAFETY: the action makes only calls that are async-signal-safe and
            // changes an atomic.
            unsafe {
                signal_hook_registry::register_sigaction(sig, move |info| {
                    if !typed(sig, info) && info.si_pid() != libc::getpid() {
                        FROM_PROCESS.fetch_or(1 << sig, Ordering::SeqCst);
                    }
                })?;
            }
        }
        let _ = WATCHED.set(());
    }
    Ok(())
}

/// Whether the terminal sent the signal. The sender does not tell: Linux also
/// gives 0 for a process in another PID namespace.
#[cfg(any(target_os = "linux", target_os = "android"))]
fn typed(_sig: i32, info: &libc::siginfo_t) -> bool {
    info.si_code == libc::SI_KERNEL
}

/// Whether the terminal sent the signal. macOS gives the program that shows the
/// terminal as the sender of a Ctrl-C, and that program can call kill(2) too.
/// A SIGINT counts as typed here while bless is in the foreground.
#[cfg(not(any(target_os = "linux", target_os = "android")))]
fn typed(sig: i32, _info: &libc::siginfo_t) -> bool {
    // SAFETY: these calls take numbers and a constant string, and a signal
    // handler may make them. Without a terminal `tty` is -1, which they refuse.
    sig == libc::SIGINT
        && unsafe {
            let tty = libc::open(c"/dev/tty".as_ptr(), libc::O_RDONLY | libc::O_CLOEXEC);
            let foreground = libc::tcgetpgrp(tty) == libc::getpgrp();
            libc::close(tty);
            foreground
        }
}

/// End this process by SIGINT. A shell stops its script when the interrupt ended
/// the command it waits for, and an exit status of 130 does not tell it that.
/// Returns only when SIGINT is blocked.
pub(crate) fn end_by_interrupt() {
    // SAFETY: both calls take plain numbers.
    unsafe {
        libc::signal(libc::SIGINT, libc::SIG_DFL);
        libc::raise(libc::SIGINT);
    }
}
