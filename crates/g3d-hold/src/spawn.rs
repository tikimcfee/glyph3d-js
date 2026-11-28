//! Starting a program on a new PTY (DESIGN.md, "Spawning a terminal"). The holder is one thread,
//! so `fork` is safe here; the child makes only async-signal-safe calls before `execve`.

use rustix::fd::{AsRawFd, OwnedFd};
use std::ffi::CString;
use std::io;

/// What the brain asked to run: the path to exec, argv, the full environment, the directory.
pub struct Plan {
    pub path: CString,
    pub argv: Vec<CString>,
    pub env: Vec<CString>,
    pub cwd: Option<CString>,
    pub cols: u16,
    pub rows: u16,
}

fn cstr(s: &str, what: &str) -> io::Result<CString> {
    CString::new(s).map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, format!("{what} contains NUL")))
}

impl Plan {
    /// What the brain resolved (DESIGN.md, "Environment"): `path` is exec'd as given, with
    /// `argv` (its `argv[0]` may differ, as a login shell's `-bash` does).
    pub fn new(
        path: &str,
        argv: &[String],
        env: &[(String, String)],
        cwd: Option<&str>,
        cols: u16,
        rows: u16,
    ) -> io::Result<Self> {
        if argv.is_empty() {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "argv is empty"));
        }
        Ok(Plan {
            path: cstr(path, "program path")?,
            argv: argv.iter().map(|a| cstr(a, "argv")).collect::<io::Result<_>>()?,
            env: env.iter().map(|(k, v)| cstr(&format!("{k}={v}"), "env")).collect::<io::Result<_>>()?,
            cwd: cwd.map(|c| cstr(c, "cwd")).transpose()?,
            cols,
            rows,
        })
    }
}

pub fn winsize(cols: u16, rows: u16) -> rustix::termios::Winsize {
    rustix::termios::Winsize { ws_row: rows, ws_col: cols, ws_xpixel: 0, ws_ypixel: 0 }
}

/// Opens a PTY: the master close-on-exec, the slave opened before the size is set (macOS answers
/// `TIOCSWINSZ` on a master whose slave was never opened with `ENOTTY`), `IUTF8` on.
fn open_pty(cols: u16, rows: u16) -> io::Result<(OwnedFd, OwnedFd)> {
    use rustix::fs::{Mode, OFlags};
    use rustix::pty::{OpenptFlags, grantpt, openpt, ptsname, unlockpt};
    #[cfg(any(target_os = "linux", target_os = "android"))]
    let master = openpt(OpenptFlags::RDWR | OpenptFlags::NOCTTY | OpenptFlags::CLOEXEC)?;
    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    let master = {
        let m = openpt(OpenptFlags::RDWR | OpenptFlags::NOCTTY)?;
        rustix::io::fcntl_setfd(&m, rustix::io::FdFlags::CLOEXEC)?;
        m
    };
    grantpt(&master)?;
    unlockpt(&master)?;
    let name = ptsname(&master, Vec::new())?;
    let slave = rustix::fs::open(name.as_c_str(), OFlags::RDWR | OFlags::NOCTTY | OFlags::CLOEXEC, Mode::empty())?;
    // SAFETY: tcgetattr/tcsetattr on an fd we own, into a termios we own.
    unsafe {
        let mut t: libc::termios = std::mem::zeroed();
        if libc::tcgetattr(slave.as_raw_fd(), &mut t) == 0 {
            t.c_iflag |= libc::IUTF8;
            libc::tcsetattr(slave.as_raw_fd(), libc::TCSANOW, &t);
        }
    }
    rustix::termios::tcsetwinsize(&master, winsize(cols, rows))?;
    Ok((master, slave))
}

/// The holder's open fds, listed before a fork (macOS has no `close_range`). Exact, because the
/// holder is one thread: nothing opens an fd between this and the fork.
#[cfg(not(any(target_os = "linux", target_os = "android")))]
fn open_fds() -> Vec<i32> {
    let mut v: Vec<i32> = std::fs::read_dir("/dev/fd")
        .map(|d| d.flatten().filter_map(|e| e.file_name().to_str().and_then(|s| s.parse().ok())).collect())
        .unwrap_or_default();
    v.retain(|&fd| fd > 2);
    v
}

/// Moves the calling process into the cgroup whose `cgroup.procs` is `procs` (writing `0` names
/// the writer). Async-signal-safe: a forked child calls it before `exec`, so nothing the program
/// forks can start outside its tree. Answers the errno on failure.
///
/// # Safety
/// Only `open`, `write` and `close` on a path prepared before the fork.
pub unsafe fn enter_cgroup(procs: &std::ffi::CStr) -> Result<(), i32> {
    unsafe {
        let fd = libc::open(procs.as_ptr(), libc::O_WRONLY | libc::O_CLOEXEC);
        if fd < 0 {
            return Err(*errno_ptr());
        }
        let ok = libc::write(fd, b"0".as_ptr().cast(), 1) == 1;
        let e = *errno_ptr();
        libc::close(fd);
        if ok { Ok(()) } else { Err(e) }
    }
}

/// Starts `plan` on a new PTY as a session leader with the PTY as its controlling terminal, in the
/// cgroup whose `cgroup.procs` is `cgroup` when given (its process tree: tree.rs). `nofile` is the
/// soft `RLIMIT_NOFILE` the holder started with. Returns the master and the pid; an exec failure
/// comes back as the child's errno.
pub fn spawn(plan: &Plan, nofile: libc::rlim_t, cgroup: Option<&std::ffi::CStr>) -> io::Result<(OwnedFd, i32)> {
    let (master, slave) = open_pty(plan.cols, plan.rows)?;
    let (err_r, err_w) = crate::pipe(false)?;
    let mut argv: Vec<*const libc::c_char> = plan.argv.iter().map(|a| a.as_ptr()).collect();
    argv.push(std::ptr::null());
    let mut envp: Vec<*const libc::c_char> = plan.env.iter().map(|a| a.as_ptr()).collect();
    envp.push(std::ptr::null());
    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    let fds = open_fds();
    let (slave_fd, err_fd) = (slave.as_raw_fd(), err_w.as_raw_fd());

    // SAFETY: the holder is single-threaded, so the child is a faithful copy with no lock held
    // by another thread. Between fork and execve the child calls only async-signal-safe
    // functions on memory prepared above, and leaves by `_exit`.
    let pid = unsafe { libc::fork() };
    if pid < 0 {
        return Err(io::Error::last_os_error());
    }
    if pid == 0 {
        unsafe {
            let fail = |step: i32| -> ! {
                let e = *errno_ptr();
                let msg = [step, e];
                libc::write(err_fd, msg.as_ptr().cast(), 8);
                libc::_exit(127);
            };
            if let Some(procs) = cgroup
                && let Err(e) = enter_cgroup(procs)
            {
                *errno_ptr() = e;
                fail(6);
            }
            // Every disposition (including Linux real-time signals 32..64) back to default with
            // zeroed `sa_flags` via `sigaction`, and the signal mask cleared: `libc::signal`
            // leaves `SA_RESTART` set and `1..32` misses real-time signals on Linux.
            reset_signals_and_mask();
            // The holder raised its own fd limit; programs using select() break above 1024.
            crate::set_soft_nofile(nofile);
            if libc::setsid() < 0 {
                fail(1);
            }
            if libc::ioctl(slave_fd, libc::TIOCSCTTY as _, 0) < 0 {
                fail(2);
            }
            for fd in 0..3 {
                if libc::dup2(slave_fd, fd) < 0 {
                    fail(3);
                }
            }
            if let Some(dir) = &plan.cwd
                && libc::chdir(dir.as_ptr()) < 0
            {
                fail(4);
            }
            // Close everything above stderr but the error pipe (close-on-exec: it closes at exec).
            #[cfg(any(target_os = "linux", target_os = "android"))]
            {
                if err_fd > 3 {
                    libc::syscall(libc::SYS_close_range, 3u32, (err_fd - 1) as u32, 0u32);
                }
                libc::syscall(libc::SYS_close_range, (err_fd + 1) as u32, u32::MAX, 0u32);
            }
            #[cfg(not(any(target_os = "linux", target_os = "android")))]
            for &fd in &fds {
                if fd != err_fd {
                    libc::close(fd);
                }
            }
            libc::execve(plan.path.as_ptr(), argv.as_ptr(), envp.as_ptr());
            fail(5);
        }
    }
    drop(slave);
    drop(err_w);
    let mut msg = [0i32; 2];
    let n = loop {
        // SAFETY: reading into a buffer we own.
        let n = unsafe { libc::read(err_r.as_raw_fd(), msg.as_mut_ptr().cast(), 8) };
        if n < 0 && io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
            continue;
        }
        break n;
    };
    if n == 8 {
        let mut status = 0;
        // SAFETY: reaping our own child, which has already called _exit.
        unsafe { libc::waitpid(pid, &mut status, 0) };
        let step = ["", "setsid", "TIOCSCTTY", "dup2", "chdir", "exec", "joining its cgroup"]
            .get(msg[0] as usize)
            .copied()
            .unwrap_or("?");
        let e = io::Error::from_raw_os_error(msg[1]);
        return Err(io::Error::new(e.kind(), format!("{step} {}: {e}", plan.path.to_string_lossy())));
    }
    Ok((master, pid))
}

#[cfg(any(target_os = "linux", target_os = "android"))]
pub(crate) unsafe fn errno_ptr() -> *mut i32 {
    unsafe { libc::__errno_location() }
}

#[cfg(not(any(target_os = "linux", target_os = "android")))]
pub(crate) unsafe fn errno_ptr() -> *mut i32 {
    unsafe { libc::__error() }
}

/// Exclusive upper bound of valid signal numbers (`_NSIG`: 65 on Linux/Android covering standard
/// 1..=31 and real-time 32..=64; 32 on macOS/BSD covering 1..=31).
#[cfg(any(target_os = "linux", target_os = "android"))]
pub const NSIG_LIMIT: i32 = 65;
#[cfg(not(any(target_os = "linux", target_os = "android")))]
pub const NSIG_LIMIT: i32 = 32;

/// Resets every catchable/ignorable signal disposition (`1..NSIG_LIMIT`, including `SIGPIPE`,
/// `SIGINT`, `SIGQUIT`, `SIGTSTP`, `SIGTTIN`, `SIGTTOU`, `SIGCHLD`, `SIGHUP`, `SIGTERM`, and
/// Linux real-time signals) to `SIG_DFL` with `sa_flags = 0` and an empty `sa_mask` via
/// async-signal-safe `sigaction(2)`, then clears the process signal mask (`SIG_SETMASK`).
///
/// # Safety
/// Async-signal-safe; intended for forked children prior to `execve`.
pub unsafe fn reset_signals_and_mask() {
    unsafe {
        let mut sa: libc::sigaction = std::mem::zeroed();
        sa.sa_sigaction = libc::SIG_DFL;
        sa.sa_flags = 0;
        libc::sigemptyset(&mut sa.sa_mask);
        for sig in 1..NSIG_LIMIT {
            if sig != libc::SIGKILL && sig != libc::SIGSTOP {
                // Unusable internal signals (e.g. NPTL 32/33 on glibc) return EINVAL and are skipped.
                libc::sigaction(sig, &sa, std::ptr::null_mut());
            }
        }
        let mut set: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut set);
        libc::sigprocmask(libc::SIG_SETMASK, &set, std::ptr::null_mut());
    }
}

#[cfg(test)]
unsafe fn reset_signals_for_test() {
    unsafe { reset_signals_and_mask() }
}

#[cfg(test)]
const fn max_sig_for_test() -> i32 {
    NSIG_LIMIT
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    /// Runs `script` under `/bin/sh` on a PTY and returns what it printed.
    fn run(script: &str) -> String {
        let _turn = crate::FORKS.lock().unwrap_or_else(|e| e.into_inner());
        let argv = ["sh".to_owned(), "-c".to_owned(), script.to_owned()];
        let plan = Plan::new("/bin/sh", &argv, &[("PATH".into(), "/usr/bin:/bin".into())], None, 80, 24).unwrap();
        let mut rl: libc::rlimit = unsafe { std::mem::zeroed() };
        // SAFETY: getrlimit into a struct we own.
        unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut rl) };
        let (master, pid) = spawn(&plan, rl.rlim_cur, None).unwrap();
        let mut out = Vec::new();
        let mut buf = [0u8; 4096];
        let until = Instant::now() + Duration::from_secs(10);
        while Instant::now() < until {
            match rustix::io::read(&master, &mut buf) {
                Ok(0) | Err(_) => break, // EIO: the program is gone
                Ok(n) => out.extend_from_slice(&buf[..n]),
            }
        }
        let mut status = 0;
        // SAFETY: reaping the child we started.
        unsafe { libc::waitpid(pid, &mut status, 0) };
        String::from_utf8_lossy(&out).into_owned()
    }

    /// No fd of the holder's reaches a program: one without close-on-exec (another terminal's
    /// handed-over master, a client's socket) is closed in the child, one with it by exec.
    #[test]
    fn no_fd_of_the_holder_reaches_the_program() {
        let (leak, _w) = rustix::pipe::pipe().unwrap();
        let (kept, _w2) = rustix::pipe::pipe().unwrap();
        rustix::io::fcntl_setfd(&kept, rustix::io::FdFlags::CLOEXEC).unwrap();
        let (l, k) = (leak.as_raw_fd(), kept.as_raw_fd());
        let out = run(&format!(
            "for fd in {l} {k}; do if [ -e /dev/fd/$fd ]; then echo \"fd $fd LEAKED\"; else echo \"fd $fd closed\"; fi; done"
        ));
        assert!(out.contains(&format!("fd {l} closed")), "{out:?}");
        assert!(out.contains(&format!("fd {k} closed")), "{out:?}");
    }

    #[test]
    fn pty_child_gets_clean_default_signals_flags_and_empty_mask() {
        let _turn = crate::FORKS.lock().unwrap_or_else(|e| e.into_inner());
        unsafe {
            // Simulate holder + odd starter state in a forked subtest parent so libtest's own
            // signal handlers are never mutated.
            let sub = libc::fork();
            assert!(sub >= 0);
            if sub == 0 {
                for sig in [libc::SIGPIPE, libc::SIGINT, libc::SIGQUIT, libc::SIGTSTP, libc::SIGHUP] {
                    libc::signal(sig, libc::SIG_IGN);
                }
                let mut sa_chld: libc::sigaction = std::mem::zeroed();
                sa_chld.sa_sigaction = libc::SIG_DFL;
                sa_chld.sa_flags = libc::SA_NOCLDSTOP | libc::SA_RESTART;
                libc::sigemptyset(&mut sa_chld.sa_mask);
                libc::sigaction(libc::SIGCHLD, &sa_chld, std::ptr::null_mut());

                let mut block: libc::sigset_t = std::mem::zeroed();
                libc::sigemptyset(&mut block);
                for sig in [libc::SIGINT, libc::SIGQUIT, libc::SIGTERM, libc::SIGHUP, libc::SIGPIPE, libc::SIGALRM] {
                    libc::sigaddset(&mut block, sig);
                }
                libc::sigprocmask(libc::SIG_BLOCK, &block, std::ptr::null_mut());

                super::reset_signals_for_test();
                // glibc adds SA_RESTORER (its own return trampoline) to whatever it installs on
                // x86, so a disposition just set to "default, no flags" reads back with that one
                // flag there (measured: 0x4000000 on Linux x86_64, glibc 2.44; 0 before the
                // call). It is none of the caller's, and `execve` clears every signal's flags.
                #[cfg(any(target_os = "linux", target_os = "android"))]
                const LIBC_OWN: libc::c_int = 0x0400_0000;
                #[cfg(not(any(target_os = "linux", target_os = "android")))]
                const LIBC_OWN: libc::c_int = 0;
                for sig in 1..super::max_sig_for_test() {
                    if sig == libc::SIGKILL || sig == libc::SIGSTOP {
                        continue;
                    }
                    let mut sa: libc::sigaction = std::mem::zeroed();
                    if libc::sigaction(sig, std::ptr::null(), &mut sa) == 0
                        && (sa.sa_sigaction != libc::SIG_DFL || sa.sa_flags & !LIBC_OWN != 0)
                    {
                        libc::_exit(sig);
                    }
                }
                let mut cur: libc::sigset_t = std::mem::zeroed();
                libc::sigprocmask(libc::SIG_SETMASK, std::ptr::null(), &mut cur);
                for sig in 1..super::max_sig_for_test() {
                    if libc::sigismember(&cur, sig) == 1 {
                        libc::_exit(100 + sig);
                    }
                }
                libc::_exit(0);
            }
            let mut st = 0;
            let w = libc::waitpid(sub, &mut st, 0);
            assert_eq!(w, sub);
            assert!(
                libc::WIFEXITED(st) && libc::WEXITSTATUS(st) == 0,
                "child signal check failed on sig/code={}",
                libc::WEXITSTATUS(st)
            );
        }

        // Check across actual PTY spawn + execve with bounded wait:
        let argv = [
            "sh".to_owned(),
            "-c".to_owned(),
            "yes | head -c 64 >/dev/null; echo PIPE_OK:$?; (exit 7) & p=$!; wait $p; echo WAIT_OK:$?".to_owned(),
        ];
        let plan = Plan::new("/bin/sh", &argv, &[("PATH".into(), "/usr/bin:/bin".into())], None, 80, 24).unwrap();
        let (master, pid) = spawn(&plan, 1024, None).unwrap();
        rustix::fs::fcntl_setfl(&master, rustix::fs::OFlags::NONBLOCK).unwrap();
        let mut out = Vec::new();
        let mut buf = [0u8; 4096];
        let until = Instant::now() + Duration::from_secs(3);
        let mut reaped = false;
        while Instant::now() < until {
            match rustix::io::read(&master, &mut buf) {
                Ok(0) => break,
                Ok(n) => out.extend_from_slice(&buf[..n]),
                Err(rustix::io::Errno::AGAIN) => {
                    let mut st = 0;
                    if unsafe { libc::waitpid(pid, &mut st, libc::WNOHANG) } == pid {
                        reaped = true;
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(_) => break,
            }
        }
        if !reaped {
            let mut st = 0;
            if unsafe { libc::waitpid(pid, &mut st, libc::WNOHANG) } != pid {
                unsafe { libc::kill(-pid, libc::SIGKILL) };
                unsafe { libc::waitpid(pid, &mut st, 0) };
                panic!("PTY pipeline hung (SIGPIPE likely ignored); output={:?}", String::from_utf8_lossy(&out));
            }
        }
        let text = String::from_utf8_lossy(&out);
        assert!(text.contains("PIPE_OK:0"), "{text:?}");
        assert!(text.contains("WAIT_OK:7"), "{text:?}");
    }
}
