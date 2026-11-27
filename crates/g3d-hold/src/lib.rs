//! g3d-hold: the holder half of g3d-termd (docs/termd/DESIGN.md, "Holder and brain").
//!
//! The holder is the shells' parent. It keeps, for a namespace's whole life: the lock, the
//! listening socket, every terminal's PTY master fd, pid and exit status, the snapshot store,
//! and the `seq_marks` page. It runs and supervises the brain (`g3d-termd --brain`), which does
//! everything else and can crash, be killed or be upgraded while every shell keeps running.
//!
//! One thread around a `poll` loop; no libghostty, no tokio; it never reads a PTY and parses no
//! client input. Its panics abort (the binary sets `panic = "abort"` for the holder's code path
//! by aborting in the panic hook): unwinding can't help a process whose death ends every shell.

pub mod holder;
pub mod link;
pub mod log;
pub mod record;
pub mod shm;
pub mod spawn;
pub mod tree;

pub use holder::{Config, resume, run};

/// A pipe, both ends close-on-exec, both nonblocking when asked. Linux sets the flags with the
/// pipe (`pipe2`); macOS has no `pipe2`, so they are set right after, which is exact in the
/// holder (one thread: no fork can come between) and leaves a brain's thread a window that
/// `spawn` doesn't reach (the holder starts every program).
pub fn pipe(nonblock: bool) -> std::io::Result<(rustix::fd::OwnedFd, rustix::fd::OwnedFd)> {
    #[cfg(any(target_os = "linux", target_os = "android"))]
    {
        use rustix::pipe::{PipeFlags, pipe_with};
        let flags = if nonblock { PipeFlags::CLOEXEC | PipeFlags::NONBLOCK } else { PipeFlags::CLOEXEC };
        Ok(pipe_with(flags)?)
    }
    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    {
        let (rd, wr) = rustix::pipe::pipe()?;
        for fd in [&rd, &wr] {
            rustix::io::fcntl_setfd(fd, rustix::io::FdFlags::CLOEXEC)?;
            if nonblock {
                rustix::fs::fcntl_setfl(fd, rustix::fs::OFlags::NONBLOCK)?;
            }
        }
        Ok((rd, wr))
    }
}

/// A process's soft open-file limit (`RLIMIT_NOFILE`) before and after [`raise_nofile`], with
/// its hard limit.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Nofile {
    pub was: libc::rlim_t,
    pub now: libc::rlim_t,
    pub hard: libc::rlim_t,
    /// Why the system refused the raise, when it did.
    pub error: Option<String>,
}

impl Nofile {
    /// One log line: what the limit was and is.
    pub fn said(&self) -> String {
        let n = |v: libc::rlim_t| if v == libc::RLIM_INFINITY { "unlimited".to_owned() } else { v.to_string() };
        let (was, now, hard) = (n(self.was), n(self.now), n(self.hard));
        let said = match &self.error {
            _ if self.now > self.was => format!("open files: soft limit {was} raised to {now} (hard limit {hard})"),
            Some(e) => format!(
                "open files: soft limit {was} could not be raised (hard limit {hard}): {e}; terminals stop where it runs out"
            ),
            None => format!("open files: soft limit {was} is all the system allows (hard limit {hard})"),
        };
        // Where the kernel stops a process short of its limit (macOS), that is the number.
        match open_file_limit() {
            most if most < self.now => format!("{said}; the system stops a process at {most}"),
            _ => said,
        }
    }
}

/// Raises this process's soft open-file limit to its hard limit, or as near it as the system
/// allows, and says what it was and is. The holder and the brain each hold a few descriptors per
/// terminal (the PTY master, its saved screens, the owner thread's wake), and the soft limit a
/// shell hands down is small where the hard limit is not (256 on macOS, 1024 on Linux): about a
/// hundred terminals. A process a daemon starts gets the first value back ([`set_soft_nofile`]):
/// a program that uses `select()` breaks past 1024.
pub fn raise_nofile() -> std::io::Result<Nofile> {
    // SAFETY: getrlimit and setrlimit on a struct we own.
    unsafe {
        let mut rl: libc::rlimit = std::mem::zeroed();
        if libc::getrlimit(libc::RLIMIT_NOFILE, &mut rl) != 0 {
            return Err(std::io::Error::last_os_error());
        }
        let (was, hard) = (rl.rlim_cur, rl.rlim_max);
        let mut error = None;
        for want in nofile_targets(hard) {
            if want <= was {
                break;
            }
            let ask = libc::rlimit { rlim_cur: want, rlim_max: hard };
            if libc::setrlimit(libc::RLIMIT_NOFILE, &ask) == 0 {
                error = None;
                break;
            }
            error = Some(format!("setrlimit {want}: {}", std::io::Error::last_os_error()));
        }
        // What the kernel says now is the answer, whatever the calls returned.
        if libc::getrlimit(libc::RLIMIT_NOFILE, &mut rl) != 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(Nofile { was, now: rl.rlim_cur, hard, error })
    }
}

/// The soft limits worth asking for, the best first.
fn nofile_targets(hard: libc::rlim_t) -> Vec<libc::rlim_t> {
    #[cfg(target_os = "macos")]
    {
        // macOS's hard limit is usually "unlimited", which its kernel doesn't mean: a process opens
        // at most `kern.maxfilesperproc` files, and setrlimit(2) says a soft limit of
        // RLIM_INFINITY is refused ("use min(OPEN_MAX, rlim_max)"). So the real ceiling, then
        // OPEN_MAX (10240, <sys/syslimits.h>) for a kernel that refuses that too.
        const OPEN_MAX: libc::rlim_t = 10240;
        let mut v = Vec::new();
        if let Some(per_proc) = max_files_per_proc() {
            v.push(hard.min(per_proc));
        }
        v.push(hard.min(OPEN_MAX));
        v
    }
    #[cfg(not(target_os = "macos"))]
    {
        vec![hard]
    }
}

/// macOS's ceiling on one process's open files (`kern.maxfilesperproc`), which its kernel
/// enforces whatever `RLIMIT_NOFILE` says.
#[cfg(target_os = "macos")]
fn max_files_per_proc() -> Option<libc::rlim_t> {
    let mut per_proc: libc::c_int = 0;
    let mut len = std::mem::size_of::<libc::c_int>();
    // SAFETY: sysctlbyname into an int we own, with its size.
    let ok = unsafe {
        libc::sysctlbyname(
            c"kern.maxfilesperproc".as_ptr(),
            (&raw mut per_proc).cast(),
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    } == 0;
    (ok && per_proc > 0).then_some(per_proc as libc::rlim_t)
}

/// The most descriptors this process can have open: its soft `RLIMIT_NOFILE`, and on macOS no
/// more than the kernel's own per-process ceiling. A shell there can hand down a soft limit of
/// a million under a hard one of "unlimited", and a process still stops at
/// `kern.maxfilesperproc` (61,440 on the M2): arithmetic against the limit uses this.
pub fn open_file_limit() -> u64 {
    // SAFETY: getrlimit into a struct on this stack.
    let soft = unsafe {
        let mut rl: libc::rlimit = std::mem::zeroed();
        if libc::getrlimit(libc::RLIMIT_NOFILE, &mut rl) == 0 { rl.rlim_cur } else { libc::RLIM_INFINITY }
    };
    #[cfg(target_os = "macos")]
    let soft = max_files_per_proc().map_or(soft, |per_proc| soft.min(per_proc));
    soft as u64
}

/// Sets this process's soft open-file limit, leaving the hard one. For a child between `fork`
/// and `exec`, which starts with the limit the daemon was started with, not the daemon's raised
/// one: only async-signal-safe calls.
pub fn set_soft_nofile(soft: libc::rlim_t) {
    // SAFETY: getrlimit and setrlimit on a struct on this stack.
    unsafe {
        let mut rl: libc::rlimit = std::mem::zeroed();
        if libc::getrlimit(libc::RLIMIT_NOFILE, &mut rl) == 0 {
            rl.rlim_cur = soft.min(rl.rlim_max);
            libc::setrlimit(libc::RLIMIT_NOFILE, &rl);
        }
    }
}

/// The hold protocol's `[major, minor]` (holder ↔ brain). A brain speaks exactly one major; a
/// minor only adds messages and fields. 2: `spawn` names the program's `path` apart from its
/// `argv` (a login shell execs `/bin/bash` as `-bash`), and the holder no longer searches `PATH`.
/// 2.1: `welcome` carries `restarts` (brains replaced, by cause) and `last_start` (why this brain
/// starts, and how the last one ended), for the status document. 2.2: process trees (tree.rs):
/// `welcome` carries `trees` (cgroup or session) and `leftovers`; the holder tells the brain
/// `killed` (a close's report), `leftover` and `leftover_gone`; and the holder's re-exec (`upgrade`
/// with `holder`, `candidate` with `holder`; `welcome` carries `upgrades` and `upgrade_failed`).
/// 2.3: the holder answers each `snapshot` with `snapshot_kept` or `snapshot_lost` (it had no
/// descriptor for it), to a brain whose `hello` says 2.3 or later; a brain of 2.3 under an
/// older holder hears neither and takes a screen it sent as saved, as every brain did before.
pub const HOLD: [u64; 2] = [2, 3];

/// Bytes per terminal in the `seq_marks` page: one little-endian `u64`, the terminal's `seq`
/// after the brain's latest read.
pub const MARK_BYTES: usize = 8;

/// Unit tests that fork and ones that seal a memfd take turns: a child forked on another test's
/// thread holds a copy of a writable mapping until it execs, and sealing then fails `EBUSY`. The
/// holder is one thread, so it never meets this.
#[cfg(test)]
pub(crate) static FORKS: std::sync::Mutex<()> = std::sync::Mutex::new(());
