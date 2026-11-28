//! The brain's descriptors: what each thing it holds costs, where its limit is, and the one it
//! keeps so that it can say no (DESIGN.md, "Open files").

use rustix::fd::OwnedFd;
use rustix::io::Errno;
use std::io::{self, Read, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::sync::{RwLock, RwLockReadGuard};

/// An owner thread's wake: an eventfd on Linux, a pipe elsewhere.
pub const WAKE: u64 = if cfg!(any(target_os = "linux", target_os = "android")) { 1 } else { 2 };
/// A terminal, settled: its PTY and its owner thread's wake.
pub const TERMINAL: u64 = 1 + WAKE;
/// A terminal while a brain starts: also the two saved screens the holder hands over with it,
/// which its owner thread holds until it has restored from one.
pub const TERMINAL_AT_START: u64 = TERMINAL + 2;

/// The most descriptors this process can have open (the soft limit, which a brain raises to the
/// hard one at its start, and no more than the system's own per-process ceiling).
pub fn limit() -> u64 {
    g3d_hold::open_file_limit()
}

/// How many descriptors this process has open, by listing them; `None` where they can't be
/// listed.
pub fn open_now() -> Option<u64> {
    let listed = std::fs::read_dir("/dev/fd").ok()?.flatten().count() as u64;
    Some(listed.saturating_sub(1)) // the listing's own
}

/// What a brain starting with this namespace's terminals keeps free beside them: its own
/// comings and goings while it restores (the log reopened, a file read).
pub const START_RESERVE: u64 = 8;
/// How near its limit a brain treats as "at it" when it accepts a connection (`Spare::accept`).
pub const NEAR: u64 = 64;

/// Held (shared) by this brain's own code for the moment it allocates a descriptor it could do
/// without (a saved screen, an owner thread's wake), and (alone) by `Spare::accept` for the two
/// system calls in which it gives a descriptor up and `accept` takes it: so no thread of ours
/// takes that descriptor in between. With eight terminals saving a screen every 5 ms at the
/// limit, 7 to 9 of 4000 refusals were lost that way (macOS: the failed `accept` dropped the
/// connection) before this.
static GATE: RwLock<()> = RwLock::new(());

/// For the length of one allocation by this brain's own code.
pub fn allocating() -> RwLockReadGuard<'static, ()> {
    GATE.read().unwrap_or_else(|e| e.into_inner())
}

fn null() -> io::Result<OwnedFd> {
    use rustix::fs::{Mode, OFlags, open};
    Ok(open("/dev/null", OFlags::RDONLY | OFlags::CLOEXEC, Mode::empty())?)
}

/// One descriptor the brain keeps for nothing but this: when its table is full, the spare's
/// slot is where a new connection lands for as long as it takes to tell it so. Without it the
/// connection got no word: `accept` fails with nothing free, and macOS then drops the connection
/// (its client reads end of file), while Linux leaves it waiting in the backlog for a descriptor
/// that may never come.
pub struct Spare(Option<OwnedFd>);

/// What became of the connection at the head of the backlog.
pub enum Accepted {
    /// It has a descriptor of its own: serve it.
    Conn(UnixStream),
    /// There was none for it: it was sent `refusal` and closed.
    Refused,
}

impl Spare {
    pub fn new() -> Self {
        Spare(null().ok())
    }

    /// Takes the next connection off `listener` (nonblocking: `WouldBlock` when none waits), or
    /// tells it no with `refusal`, an encoded `ERROR` frame.
    ///
    /// `accept` is never called without a free descriptor in hand, because on macOS a failed one
    /// loses the connection: a probe (a second copy of the spare) says whether one is free
    /// beside the spare; if not, the spare itself is given up for the length of the refusal.
    /// Between giving a descriptor up and `accept` taking it, nothing of this brain's own takes
    /// it (`GATE`; the caller holds off `create` when the limit is near). What is left is code
    /// that is not ours (a library opening a file): `accept` then fails as it would have.
    pub fn accept(&mut self, listener: &UnixListener, refusal: impl FnOnce() -> Vec<u8>) -> io::Result<Accepted> {
        let _alone = GATE.write().unwrap_or_else(|e| e.into_inner());
        if self.0.is_none() {
            self.0 = null().ok();
        }
        // Not even the spare: nothing can be accepted, so nothing is tried. The connection waits
        // in the backlog, and the caller comes back.
        let Some(kept) = &self.0 else { return Err(Errno::MFILE.into()) };
        match rustix::io::fcntl_dupfd_cloexec(kept, 3) {
            Ok(probe) => {
                drop(probe);
                let (stream, _) = listener.accept()?;
                Ok(Accepted::Conn(stream))
            }
            Err(Errno::MFILE | Errno::NFILE) => {
                self.0 = None;
                let accepted = listener.accept();
                let told = accepted.map(|(stream, _)| {
                    refuse(stream, &refusal());
                    Accepted::Refused
                });
                self.0 = null().ok();
                told
            }
            Err(e) => Err(e.into()),
        }
    }
}

/// Sends a connection its refusal and closes it. The frame fits a new socket's buffer, so the
/// write doesn't wait; what the client already sent (its `HELLO`) is read off first, so the
/// close is an end of file behind the frame and not a reset.
fn refuse(mut stream: UnixStream, frame: &[u8]) {
    let _ = stream.set_nonblocking(true);
    let mut hello = [0u8; 4096];
    let _ = stream.read(&mut hello);
    let _ = stream.write_all(frame);
}
