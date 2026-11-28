//! The hold link: holder ↔ brain over a `socketpair(AF_UNIX, SOCK_STREAM)`.
//!
//! Every message is one frame in the public header (`g3d_wire::frame`): type [`MSG`], `flags` =
//! the number of fds that ride with it, stream 0, and one JSON object as the payload. A frame's
//! fds go in `SCM_RIGHTS` on the `sendmsg` that carries its first byte, so a reader that keeps
//! received fds in arrival order holds a frame's fds by the time the frame is whole: it takes
//! `flags` of them off the front of its queue. Stream sockets work on Linux and macOS alike
//! (macOS has no `SOCK_SEQPACKET` for `AF_UNIX`, and its datagrams are capped at 2 KiB).
//!
//! A receiver whose descriptor table is full can't be given a frame's fds: the kernel closes
//! them as it delivers the frame (Linux hands the bytes over with `MSG_CTRUNC`; macOS fails that
//! `recvmsg` with `EMSGSIZE` and gives the bytes to the next). The link survives it. The reader
//! marks where they were lost, and the frame they rode arrives as a [`Msg`] with `lost_fds`: the
//! sender still holds its own copies, and the receiver says no to that one message.

use g3d_wire::frame::{self, FrameDecoder};
use rustix::fd::{AsFd, BorrowedFd, OwnedFd};
use rustix::net::{
    RecvAncillaryBuffer, RecvAncillaryMessage, RecvFlags, SendAncillaryBuffer, SendAncillaryMessage, SendFlags,
};
use std::collections::VecDeque;
use std::io::{self, IoSlice, IoSliceMut};
use std::mem::MaybeUninit;

/// The one frame type the hold link uses.
pub const MSG: u8 = 0x01;
/// The most fds one message carries (a terminal's master plus its stored snapshots).
pub const MAX_FDS: usize = 16;

/// One message's bytes and its fds, encoded.
pub fn encode(msg: &serde_json::Value, nfds: usize) -> Vec<u8> {
    assert!(nfds <= MAX_FDS, "a hold message carries at most {MAX_FDS} fds");
    let json = serde_json::to_vec(msg).expect("hold messages serialize");
    let mut out = frame::encode(MSG, 0, &json);
    out[5] = nfds as u8; // flags
    out
}

/// One `sendmsg`: `bytes` (or the start of them), with `fds` attached when given. Returns how
/// many bytes went; the rest go in later calls, without fds.
pub fn send_some(sock: BorrowedFd<'_>, bytes: &[u8], fds: &[BorrowedFd<'_>]) -> io::Result<usize> {
    let mut space = [MaybeUninit::<u8>::uninit(); rustix::cmsg_space!(ScmRights(MAX_FDS))];
    let mut control = SendAncillaryBuffer::new(&mut space);
    if !fds.is_empty() && !control.push(SendAncillaryMessage::ScmRights(fds)) {
        return Err(io::Error::other("hold link: too many fds for one message"));
    }
    #[cfg(any(target_os = "linux", target_os = "android"))]
    let flags = SendFlags::NOSIGNAL;
    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    let flags = SendFlags::empty();
    loop {
        match rustix::net::sendmsg(sock, &[IoSlice::new(bytes)], &mut control, flags) {
            Ok(n) => return Ok(n),
            Err(rustix::io::Errno::INTR) => continue,
            Err(e) => return Err(e.into()),
        }
    }
}

/// Sends a whole message on a blocking socket.
pub fn send_blocking(sock: BorrowedFd<'_>, msg: &serde_json::Value, fds: &[BorrowedFd<'_>]) -> io::Result<()> {
    let bytes = encode(msg, fds.len());
    let mut off = send_some(sock, &bytes, fds)?;
    while off < bytes.len() {
        off += send_some(sock, &bytes[off..], &[])?;
    }
    Ok(())
}

/// Sets close-on-exec on an fd that arrived without it (macOS has no `MSG_CMSG_CLOEXEC`).
#[allow(dead_code)]
fn cloexec(fd: &OwnedFd) {
    let _ = rustix::io::fcntl_setfd(fd, rustix::io::FdFlags::CLOEXEC);
}

/// One message off the link: its JSON, and the fds it was sent with.
pub struct Msg {
    pub body: serde_json::Value,
    pub fds: Vec<OwnedFd>,
    /// It was sent with fds and they did not arrive (`fds` is empty): this process had no room
    /// for them in its descriptor table when it read the message, so the kernel closed them.
    pub lost_fds: bool,
}

/// What a `recvmsg` left in the reader's queue: an fd, or the mark of fds the kernel dropped.
enum Arrived {
    Fd(OwnedFd),
    /// The fds of one `sendmsg` (so of one frame) were lost here, all or the last of them. One
    /// `recvmsg` returns the fds of one `sendmsg` at most (Linux stops at a buffer that carried
    /// any; macOS at the record they head), so what precedes this mark since the last frame that
    /// took fds, and the mark, are one frame's.
    Lost,
}

/// The receiving side: bytes into frames, fds into a queue, messages out in order.
pub struct Reader {
    dec: FrameDecoder,
    fds: VecDeque<Arrived>,
}

impl Default for Reader {
    fn default() -> Self {
        Self { dec: FrameDecoder::new(frame::DEFAULT_MAX_FRAME), fds: VecDeque::new() }
    }
}

/// What one `fill` saw.
pub enum Fill {
    /// Bytes (and maybe fds) arrived, or word that fds were lost: read on.
    Data,
    /// Nothing ready (a non-blocking socket).
    Empty,
    /// The peer closed the link.
    Eof,
}

impl Reader {
    /// One `recvmsg`. Blocks on a blocking socket.
    pub fn fill(&mut self, sock: BorrowedFd<'_>) -> io::Result<Fill> {
        let mut buf = [0u8; 64 * 1024];
        let mut space = [MaybeUninit::<u8>::uninit(); rustix::cmsg_space!(ScmRights(253))];
        let mut control = RecvAncillaryBuffer::new(&mut space);
        #[cfg(any(target_os = "linux", target_os = "android"))]
        let flags = RecvFlags::CMSG_CLOEXEC;
        #[cfg(not(any(target_os = "linux", target_os = "android")))]
        let flags = RecvFlags::empty();
        let r = loop {
            match rustix::net::recvmsg(sock, &mut [IoSliceMut::new(&mut buf)], &mut control, flags) {
                Ok(r) => break r,
                Err(rustix::io::Errno::INTR) => continue,
                Err(rustix::io::Errno::AGAIN) => return Ok(Fill::Empty),
                // macOS: no room in this process's descriptor table for the fds that head the
                // next bytes. The kernel has closed them and kept the bytes for the next read.
                Err(rustix::io::Errno::MSGSIZE) => {
                    self.fds.push_back(Arrived::Lost);
                    return Ok(Fill::Data);
                }
                Err(e) => return Err(e.into()),
            }
        };
        for m in control.drain() {
            if let RecvAncillaryMessage::ScmRights(fds) = m {
                for fd in fds {
                    #[cfg(not(any(target_os = "linux", target_os = "android")))]
                    cloexec(&fd);
                    self.fds.push_back(Arrived::Fd(fd));
                }
            }
        }
        // Linux: the same, said with the bytes. The control buffer holds far more fds than a
        // message carries (`MAX_FDS`), so what was cut is what the table had no room for.
        if r.flags.contains(rustix::net::ReturnFlags::CTRUNC) {
            self.fds.push_back(Arrived::Lost);
        }
        if r.bytes == 0 {
            return Ok(Fill::Eof);
        }
        self.dec.feed(&buf[..r.bytes]);
        Ok(Fill::Data)
    }

    /// The next whole message and its fds, if one is complete.
    pub fn next_msg(&mut self) -> io::Result<Option<Msg>> {
        let f = match self.dec.next_frame() {
            Ok(Some(f)) => f,
            Ok(None) => return Ok(None),
            Err(e) => return Err(io::Error::other(format!("hold link: {e}"))),
        };
        if f.ty != MSG {
            return Err(io::Error::other(format!("hold link: frame type {:#04x}", f.ty)));
        }
        let fds = self.take_fds(f.flags as usize)?;
        let body: serde_json::Value =
            serde_json::from_slice(&f.payload).map_err(|e| io::Error::other(format!("hold link: {e}")))?;
        if !body.is_object() || body.get("m").and_then(|m| m.as_str()).is_none() {
            return Err(io::Error::other("hold link: a message without \"m\""));
        }
        let lost_fds = fds.is_none();
        Ok(Some(Msg { body, fds: fds.unwrap_or_default(), lost_fds }))
    }

    /// The `n` fds a frame was sent with, off the front of the queue; `None` when the kernel
    /// dropped any of them (what did arrive of them is closed, and the mark is used up).
    fn take_fds(&mut self, n: usize) -> io::Result<Option<Vec<OwnedFd>>> {
        let mut fds = Vec::with_capacity(n);
        while fds.len() < n {
            match self.fds.pop_front() {
                Some(Arrived::Fd(fd)) => fds.push(fd),
                Some(Arrived::Lost) => return Ok(None),
                None => {
                    return Err(io::Error::other(format!("hold link: a message names {n} fds, {} arrived", fds.len())));
                }
            }
        }
        Ok(Some(fds))
    }
}

/// A connected pair, both ends close-on-exec. The holder clears it on the end a brain inherits.
pub fn pair() -> io::Result<(OwnedFd, OwnedFd)> {
    use rustix::net::{AddressFamily, SocketFlags, SocketType, socketpair};
    #[cfg(any(target_os = "linux", target_os = "android"))]
    let (a, b) = socketpair(AddressFamily::UNIX, SocketType::STREAM, SocketFlags::CLOEXEC, None)?;
    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    let (a, b) = {
        let (a, b) = socketpair(AddressFamily::UNIX, SocketType::STREAM, SocketFlags::empty(), None)?;
        cloexec(&a);
        cloexec(&b);
        (a, b)
    };
    Ok((a, b))
}

/// The message name.
pub fn name(v: &serde_json::Value) -> &str {
    v.get("m").and_then(|m| m.as_str()).unwrap_or("")
}

/// Borrows a list of fds for sending.
pub fn borrow(fds: &[OwnedFd]) -> Vec<BorrowedFd<'_>> {
    fds.iter().map(|f| f.as_fd()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn null() -> io::Result<OwnedFd> {
        Ok(rustix::fs::open(
            "/dev/null",
            rustix::fs::OFlags::RDONLY | rustix::fs::OFlags::CLOEXEC,
            rustix::fs::Mode::empty(),
        )?)
    }

    /// Reads until `rd` holds a whole message.
    fn next(sock: &OwnedFd, rd: &mut Reader) -> Msg {
        loop {
            if let Some(m) = rd.next_msg().expect("a well-formed message") {
                return m;
            }
            match rd.fill(sock.as_fd()).expect("the link reads") {
                Fill::Data => {}
                Fill::Empty => panic!("a blocking link read nothing"),
                Fill::Eof => panic!("the link closed"),
            }
        }
    }

    #[test]
    fn a_messages_fds_arrive_with_it_and_in_order() {
        let (a, b) = pair().unwrap();
        let (x, y, z) = (null().unwrap(), null().unwrap(), null().unwrap());
        send_blocking(a.as_fd(), &json!({"m": "one"}), &[]).unwrap();
        send_blocking(a.as_fd(), &json!({"m": "two"}), &[x.as_fd(), y.as_fd()]).unwrap();
        send_blocking(a.as_fd(), &json!({"m": "three"}), &[z.as_fd()]).unwrap();
        let mut rd = Reader::default();
        let got: Vec<(String, usize, bool)> = (0..3)
            .map(|_| {
                let m = next(&b, &mut rd);
                (name(&m.body).to_owned(), m.fds.len(), m.lost_fds)
            })
            .collect();
        assert_eq!(got, [("one".into(), 0, false), ("two".into(), 2, false), ("three".into(), 1, false)]);
    }

    /// The reader survives any bytes. What a brain writes on the link is the holder's to read, and
    /// a brain can be wrong (a bug, a write torn by its death): garbage costs that brain its link
    /// (`next_msg` or `fill` answers an error, and the holder drops it), never a panic, which in
    /// the holder ends every shell. Streams of whole messages, messages whose header lies about
    /// their length, type or fds, payloads that are not a message, and noise, cut anywhere; the
    /// seed is fixed, so a failure repeats.
    #[test]
    fn the_reader_survives_any_bytes() {
        struct Rng(u64);
        impl Rng {
            fn next(&mut self) -> u64 {
                self.0 ^= self.0 << 13;
                self.0 ^= self.0 >> 7;
                self.0 ^= self.0 << 17;
                self.0
            }
            fn below(&mut self, n: u64) -> u64 {
                self.next() % n
            }
            fn bytes(&mut self, n: usize) -> Vec<u8> {
                (0..n).map(|_| self.next() as u8).collect()
            }
        }
        let mut rng = Rng(0x9E37_79B9_7F4A_7C15);
        let spare = null().unwrap();
        let (mut whole, mut refused) = (0u32, 0u32);
        for round in 0..3000 {
            let (a, b) = pair().unwrap();
            // What the stream should yield if nothing in it lies: (name, fds).
            let mut honest = Vec::new();
            let mut lied = false;
            let mut sent = 0usize;
            for part in 0..1 + rng.below(6) {
                let nfds = rng.below(4) as usize;
                let name = format!("m{round}-{part}");
                let mut bytes = encode(&json!({"m": name, "pad": "x".repeat(rng.below(200) as usize)}), nfds);
                match rng.below(10) {
                    // Whole and true (most of them, so the streams get somewhere).
                    0..=4 => {}
                    // The header names fds that were not sent, or not the ones that were.
                    5 => {
                        bytes[5] = rng.next() as u8;
                        lied = true;
                    }
                    // A length that is not the frame's: short, long, under the header's own, huge.
                    6 => {
                        let len = [0u32, 7, 9, bytes.len() as u32 * 2, u32::MAX][rng.below(5) as usize];
                        bytes[..4].copy_from_slice(&len.to_le_bytes());
                        lied = true;
                    }
                    // Another frame type, or a payload that is not a message.
                    7 => {
                        let payload: &[u8] = [&b"[1,2]"[..], b"{\"n\":1}", b"\"m\"", b"{", b""][rng.below(5) as usize];
                        bytes = frame::encode(if rng.below(2) == 0 { MSG } else { rng.next() as u8 }, 0, payload);
                        bytes[5] = nfds as u8;
                        lied = true;
                    }
                    // Noise.
                    _ => {
                        let n = 1 + rng.below(64) as usize;
                        bytes = rng.bytes(n);
                        lied = true;
                    }
                }
                // Cut anywhere, the last part sometimes: a writer that died mid-frame.
                if rng.below(8) == 0 {
                    bytes.truncate(rng.below(bytes.len() as u64) as usize);
                    lied = true;
                }
                if !lied {
                    honest.push((name, nfds));
                }
                if bytes.is_empty() {
                    break;
                }
                let fds = vec![spare.as_fd(); nfds];
                let mut off = send_some(a.as_fd(), &bytes, &fds).unwrap();
                while off < bytes.len() {
                    off += send_some(a.as_fd(), &bytes[off..], &[]).unwrap();
                }
                sent += bytes.len();
                if lied {
                    break; // what follows a lie is the lie's to garble: the reader is dropped there
                }
            }
            assert!(sent < 16 * 1024, "the stream fits a socket buffer unread");
            drop(a);
            let mut rd = Reader::default();
            let mut got = Vec::new();
            'stream: loop {
                loop {
                    match rd.next_msg() {
                        Ok(Some(m)) => {
                            assert!(!m.lost_fds, "round {round}: fds lost with room for them");
                            got.push((name(&m.body).to_owned(), m.fds.len()));
                        }
                        Ok(None) => break,
                        Err(_) => {
                            refused += 1;
                            break 'stream;
                        }
                    }
                }
                match rd.fill(b.as_fd()) {
                    Ok(Fill::Data) | Ok(Fill::Empty) => {}
                    Ok(Fill::Eof) | Err(_) => break,
                }
            }
            // Every true message before the first lie arrived, in order, with its own fds.
            assert!(got.len() >= honest.len(), "round {round}: {got:?} of {honest:?}");
            assert_eq!(&got[..honest.len()], &honest[..], "round {round}");
            whole += honest.len() as u32;
        }
        // The streams did both: carried messages, and made the reader refuse.
        assert!(whole > 1000 && refused > 500, "{whole} whole messages, {refused} streams refused");
    }

    /// The name of the variable that turns `full_table_child` from a no-op into the child's work.
    const CHILD: &str = "G3D_HOLD_TEST_FULL_TABLE_CHILD";

    /// A reader whose process has no free descriptor gets a message that was sent with fds as the
    /// message without them, marked `lost_fds`, and the link goes on: the messages around it
    /// arrive, and so do the next one's fds once there is room. (The reader used to fail there:
    /// `EMSGSIZE` on macOS, "fds were truncated" on Linux. A brain exited on it, taking every
    /// connection; a holder dropped its brain's link.) A full descriptor table is a whole
    /// process's state, so the work runs in a child: this test binary again, on one test.
    #[test]
    fn a_reader_with_no_room_for_fds_gets_the_message_without_them() {
        let out = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "link::tests::full_table_child", "--nocapture", "--test-threads=1"])
            .env(CHILD, "1")
            .output()
            .unwrap();
        let (stdout, stderr) = (String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
        assert!(out.status.success(), "the child failed:\n{stdout}\n{stderr}");
        assert!(stdout.contains("FULL-TABLE-CHILD-RAN"), "the child ran nothing:\n{stdout}\n{stderr}");
    }

    /// The child of the test above (alone, it does nothing).
    #[test]
    fn full_table_child() {
        if std::env::var_os(CHILD).is_none() {
            return;
        }
        // A small table, so filling it is quick: the soft limit only.
        crate::set_soft_nofile(64);
        let (a, b) = pair().unwrap();
        let carried = null().unwrap();
        send_blocking(a.as_fd(), &json!({"m": "before"}), &[]).unwrap();
        send_blocking(a.as_fd(), &json!({"m": "with-fds"}), &[carried.as_fd(), carried.as_fd()]).unwrap();
        send_blocking(a.as_fd(), &json!({"m": "after"}), &[]).unwrap();
        // Every descriptor this process may have, taken.
        let mut filler = Vec::new();
        while let Ok(fd) = null() {
            filler.push(fd);
        }
        assert!(!filler.is_empty() && filler.len() < 64, "{} descriptors under a limit of 64", filler.len());

        let mut rd = Reader::default();
        let m = next(&b, &mut rd);
        assert_eq!((name(&m.body), m.fds.len(), m.lost_fds), ("before", 0, false));
        let m = next(&b, &mut rd);
        assert_eq!((name(&m.body), m.fds.len(), m.lost_fds), ("with-fds", 0, true), "its fds had nowhere to land");
        let m = next(&b, &mut rd);
        assert_eq!((name(&m.body), m.fds.len(), m.lost_fds), ("after", 0, false));

        // Room for one of two is room for neither: a message's fds arrive whole or not at all.
        filler.pop();
        send_blocking(a.as_fd(), &json!({"m": "half"}), &[carried.as_fd(), carried.as_fd()]).unwrap();
        let m = next(&b, &mut rd);
        assert_eq!((name(&m.body), m.fds.len(), m.lost_fds), ("half", 0, true));
        // And with room for both, both: the loss left nothing behind in the reader's queue.
        filler.pop();
        send_blocking(a.as_fd(), &json!({"m": "whole"}), &[carried.as_fd(), carried.as_fd()]).unwrap();
        let m = next(&b, &mut rd);
        assert_eq!((name(&m.body), m.fds.len(), m.lost_fds), ("whole", 2, false));
        println!("FULL-TABLE-CHILD-RAN");
    }
}
