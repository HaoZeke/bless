//! How bless and its command share a terminal.
//!
//! A terminal gives typed input, Ctrl-C and Ctrl-Z to the process group in its
//! foreground. A shell puts bless there, so at a terminal the command stays in
//! the group of bless. In a group of its own it would stop at its first read.
//! A batch job has no terminal. Its command leads a group, so that one signal
//! reaches everything it started.

use std::fs::File;
use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::OnceLock;

use tokio::process::Command;

/// Set by an interrupt that a process sent to bless.
static INTERRUPT_FROM_PROCESS: AtomicBool = AtomicBool::new(false);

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

    /// Whether the command still needs the interrupt that bless received. The
    /// terminal sends Ctrl-C to the whole group, a process only to bless.
    pub(crate) fn must_pass_on_interrupt(self) -> bool {
        INTERRUPT_FROM_PROCESS.swap(false, Ordering::SeqCst) || self == Self::Own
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

/// Note the interrupts that come from a process. Call this before anything else
/// listens for SIGINT, because actions run in the order of their registration.
pub(crate) fn watch_interrupts() -> io::Result<()> {
    static WATCHED: OnceLock<()> = OnceLock::new();
    if WATCHED.get().is_none() {
        // SAFETY: the action only stores to an atomic, which is async-signal-safe.
        unsafe {
            signal_hook_registry::register_sigaction(libc::SIGINT, |info| {
                if sent_by_process(info) {
                    INTERRUPT_FROM_PROCESS.store(true, Ordering::SeqCst);
                }
            })?;
        }
        let _ = WATCHED.set(());
    }
    Ok(())
}

#[cfg(any(target_os = "linux", target_os = "android"))]
fn sent_by_process(info: &libc::siginfo_t) -> bool {
    info.si_code != libc::SI_KERNEL
}

#[cfg(not(any(target_os = "linux", target_os = "android")))]
fn sent_by_process(info: &libc::siginfo_t) -> bool {
    // SAFETY: a signal from kill(2) carries the sender, one from the terminal 0.
    unsafe { info.si_pid() != 0 }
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
