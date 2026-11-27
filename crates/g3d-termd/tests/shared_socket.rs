//! A measurement, not a gate: how long a quiet terminal's frame waits when the connection it is
//! on also owns flooding terminals (PROTOCOL.md, "Flow control": the queues are per subscription,
//! the socket per connection, and a connection's frames go out in the order they were queued).
//!
//! One connection subscribes as `own` (flow `block`) to N terminals running `yes` and reads at a
//! set pace, as a client that parses what it reads does. A marker typed into a quiet terminal
//! (`cat`: the tty echoes it at once) is timed from the `INPUT` to the `OUTPUT` that carries it
//! back, with the quiet terminal on that same connection and, for comparison, on one of its own.
//!
//! ```text
//! cargo test --features g3d-termd/test-hooks -p g3d-termd --test shared_socket -- --ignored --nocapture
//! ```
//!
//! It prints a table and asserts only that every marker came back. Its numbers are one machine's
//! at one moment: eight `yes` and their reader take every core, so run it on a quiet machine.

mod common;

use common::*;
use g3d::Client;
use g3d_wire::frame::{self, ty};
use g3d_wire::*;
use std::io::Write;
use std::sync::atomic::{AtomicU64, Ordering::SeqCst};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

/// Reads `c`'s frames for as long as it is open, at up to `rate` bytes a second (`None`: as fast
/// as they come), counting them in `read`, and tells `found` when each marker (`<0007>`) first
/// shows in `quiet`'s output.
fn reader(
    mut c: Client,
    quiet: Option<u32>,
    rate: Option<f64>,
    read: Arc<AtomicU64>,
    found: mpsc::Sender<(u32, Instant)>,
) {
    // A sleep runs long by a fraction of a millisecond: the pace is held on average by letting
    // the reader make up that much, and no more, without a wait.
    const SLACK: Duration = Duration::from_millis(20);
    std::thread::spawn(move || {
        c.set_read_timeout(Some(Duration::from_secs(120))).unwrap();
        let mut allowed = Instant::now();
        let mut tail: Vec<u8> = Vec::new();
        let mut next = 0u32;
        while let Ok(f) = c.next_frame() {
            let at = Instant::now();
            let len = frame::HEADER_LEN + f.payload.len();
            read.fetch_add(len as u64, SeqCst);
            if f.ty == ty::OUTPUT && Some(f.stream) == quiet {
                let (_, bytes) = frame::parse_output(&f.payload).expect("an OUTPUT frame");
                tail.extend_from_slice(bytes);
                let markers: Vec<u32> = tail
                    .windows(6)
                    .filter(|w| w[0] == b'<' && w[5] == b'>')
                    .filter_map(|w| std::str::from_utf8(&w[1..5]).ok()?.parse().ok())
                    .collect();
                for id in markers {
                    // Each comes twice (the tty's echo, then `cat`'s copy): the first counts.
                    if id >= next {
                        next = id + 1;
                        let _ = found.send((id, at));
                    }
                }
                let keep = tail.len().saturating_sub(5);
                tail.drain(..keep);
            }
            if let Some(rate) = rate {
                // No credit for time spent waiting on an empty socket, past the slack.
                allowed = allowed.max(at.checked_sub(SLACK).unwrap_or(at)) + Duration::from_secs_f64(len as f64 / rate);
                let ahead = allowed.saturating_duration_since(Instant::now());
                if ahead > Duration::from_millis(1) {
                    std::thread::sleep(ahead);
                }
            }
        }
    });
}

struct Run {
    floods: usize,
    rate: Option<f64>,
    shared: bool,
    waits: Vec<Duration>,
    /// At each marker: how many floods termd had stopped reading, and the bytes queued for the
    /// flooding connection.
    blocked: Vec<usize>,
    queued: Vec<u64>,
    /// What the flooding connection actually read, bytes a second, while the markers went.
    pace: f64,
}

fn run(floods: usize, rate: Option<f64>, shared: bool, markers: u32) -> Run {
    let d = Daemon::start();
    let mut a = d.client();
    create(&mut a, "quiet", &["cat"], 80, 24);
    for i in 0..floods {
        create(&mut a, &format!("f{i}"), &["yes"], 80, 24);
    }
    let own = |c: &mut Client, id: &str| -> SubscribeReply {
        c.request(sub_req(id, Mode::Raw, Role::Own, None, None)).unwrap()
    };
    let (found, echoed) = mpsc::channel();
    let (read, other) = (Arc::new(AtomicU64::new(0)), Arc::new(AtomicU64::new(0)));
    // The quiet terminal first, then the floods: all on `a`, or the quiet one on `b`.
    let (mut typing, quiet) = if shared {
        let q = own(&mut a, "quiet");
        for i in 0..floods {
            own(&mut a, &format!("f{i}"));
        }
        let typing = a.try_clone_stream().unwrap();
        reader(a, Some(q.handle), rate, read.clone(), found);
        (typing, q.handle)
    } else {
        let mut b = d.client();
        let q = own(&mut b, "quiet");
        for i in 0..floods {
            own(&mut a, &format!("f{i}"));
        }
        let typing = b.try_clone_stream().unwrap();
        reader(b, Some(q.handle), None, other, found.clone());
        reader(a, None, rate, read.clone(), found);
        (typing, q.handle)
    };

    // The floods reach their marks, then a marker at a time.
    let mut s = d.client();
    std::thread::sleep(Duration::from_millis(1500));
    let mut out = Run { floods, rate, shared, waits: Vec::new(), blocked: Vec::new(), queued: Vec::new(), pace: 0.0 };
    let (began, read_then) = (Instant::now(), read.load(SeqCst));
    for k in 0..markers {
        let st = s.request::<StatusReply>(Op::Status).unwrap().status;
        let flooding: Vec<&StatusTerminal> = st.terminals.iter().filter(|t| t.id != "quiet").collect();
        out.blocked.push(flooding.iter().filter(|t| t.flow == "blocked").count());
        out.queued.push(flooding.iter().flat_map(|t| &t.subscribers).map(|s| s.queued).sum());
        let typed = Instant::now();
        typing.write_all(&frame::encode(ty::INPUT, quiet, format!("<{k:04}>\r").as_bytes())).unwrap();
        let (id, at) = echoed.recv_timeout(Duration::from_secs(120)).expect("the marker came back");
        assert_eq!(id, k);
        out.waits.push(at - typed);
        // Out of step with the flow control's own rhythm.
        std::thread::sleep(Duration::from_millis(120 + u64::from(k % 5) * 37));
    }
    out.pace = (read.load(SeqCst) - read_then) as f64 / began.elapsed().as_secs_f64();
    out
}

fn median<T: Copy + Ord>(v: &[T]) -> T {
    let mut v = v.to_vec();
    v.sort();
    v[v.len() / 2]
}

#[test]
#[ignore = "a measurement: run it by name with --ignored --nocapture"]
fn measure_a_quiet_terminals_wait_behind_floods_on_its_connection() {
    const MARKERS: u32 = 12;
    let rates: [(Option<f64>, &str); 3] = [(None, "as fast as it can"), (Some(32e6), "32 MB/s"), (Some(8e6), "8 MB/s")];
    let mut runs = Vec::new();
    for (rate, _) in rates {
        for floods in [0, 1, 2, 4, 8] {
            runs.push(run(floods, rate, true, MARKERS));
        }
        runs.push(run(8, rate, false, MARKERS));
    }
    let ms = |d: Duration| format!("{:.1} ms", d.as_secs_f64() * 1e3);
    println!(
        "\nA marker typed into a quiet terminal, from its INPUT to the OUTPUT that echoes it ({MARKERS} markers a row)."
    );
    println!("The flooding connection owns every `yes` terminal with flow block and reads at the pace given.\n");
    println!(
        "{:>6}  {:<18} {:>11}  {:<20} {:>8} {:>12} {:>11} {:>11} {:>11}",
        "floods",
        "connection reads",
        "(measured)",
        "quiet terminal on",
        "blocked",
        "queued",
        "wait: min",
        "median",
        "max"
    );
    for r in &runs {
        let pace = rates.iter().find(|(x, _)| *x == r.rate).unwrap().1;
        println!(
            "{:>6}  {:<18} {:>6.1} MB/s  {:<20} {:>8} {:>9} KiB {:>11} {:>11} {:>11}",
            r.floods,
            pace,
            r.pace / 1e6,
            if r.shared { "the same connection" } else { "its own connection" },
            median(&r.blocked),
            median(&r.queued) >> 10,
            ms(*r.waits.iter().min().unwrap()),
            ms(median(&r.waits)),
            ms(*r.waits.iter().max().unwrap()),
        );
    }
    assert!(runs.iter().all(|r| r.waits.len() == MARKERS as usize));
}
