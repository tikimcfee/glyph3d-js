//! The status document (PROTOCOL.md "`status`", "`status_follow`"; DESIGN.md "Status"): its shape
//! against a golden file of keys and types, its throttling (on change, no sooner than the interval,
//! a keepalive when quiet, every interval while output flows, a rate crossing zero), the last
//! document before an empty namespace leaves, and what a brain restart and an upgrade leave in it.
//! Each test runs its own daemon on a private socket.

mod common;
use common::*;
use g3d::Client;
use g3d_wire::frame::ty;
use g3d_wire::*;
use serde_json::{Value, json};
use std::time::{Duration, Instant};

/// A JSON value's shape: objects keep their keys, arrays their first element's shape, scalars
/// become their type's name.
fn shape(v: &Value) -> Value {
    match v {
        Value::Object(m) => Value::Object(m.iter().map(|(k, v)| (k.clone(), shape(v))).collect()),
        Value::Array(a) => Value::Array(a.first().map(shape).into_iter().collect()),
        Value::String(_) => json!("string"),
        Value::Bool(_) => json!("bool"),
        Value::Number(n) if n.is_u64() || n.is_i64() => json!("int"),
        Value::Number(_) => json!("float"),
        Value::Null => json!("null"),
    }
}

/// The next status event on `c`, with the time it arrived (within 20 s: its own read timeout, not
/// the sliver a previous [`statuses_for`] left on the socket).
fn next_status(c: &mut Client) -> (Instant, Status) {
    c.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
    loop {
        let f = c.next_frame().unwrap();
        if f.ty == ty::EVENT
            && f.stream == 0
            && let Event::Status(doc) = serde_json::from_slice::<Event>(&f.payload).unwrap()
        {
            return (Instant::now(), *doc);
        }
    }
}

/// Status events on `c` for `secs` (the read timeout bounds the wait).
fn statuses_for(c: &mut Client, secs: f64) -> Vec<(Instant, Status)> {
    let until = Instant::now() + Duration::from_secs_f64(secs);
    let mut out = Vec::new();
    loop {
        let left = until.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return out;
        }
        c.set_read_timeout(Some(left)).unwrap();
        match c.next_frame() {
            Ok(f) if f.ty == ty::EVENT && f.stream == 0 => {
                if let Ok(Event::Status(doc)) = serde_json::from_slice::<Event>(&f.payload) {
                    out.push((Instant::now(), *doc));
                }
            }
            Ok(_) => {}
            Err(_) => return out,
        }
    }
}

fn follow(c: &mut Client, interval_ms: Option<u64>) -> u64 {
    let r: StatusFollowReply = c.request(Op::StatusFollow(StatusFollow { interval_ms })).unwrap();
    r.interval_ms
}

fn wait_for(secs: u64, what: &str, mut f: impl FnMut() -> bool) {
    let until = Instant::now() + Duration::from_secs(secs);
    while !f() {
        assert!(Instant::now() < until, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn the_status_document_has_its_documented_shape() {
    let d = Daemon::start();
    let mut c = Client::connect(&d.socket, "status-test/1").unwrap();
    c.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
    assert!(c.welcome.features.iter().any(|f| f == "status"), "{:?}", c.welcome.features);
    assert_eq!(c.welcome.proto, PROTO);
    create(&mut c, "t1", &["sh", "-c", "echo ready; exec sleep 100"], 100, 30);
    create(&mut c, "t2", &["sh", "-c", "echo also; exec sleep 100"], 80, 24);
    let s = subscribe(&mut c, "t1", Role::Own, None);
    // A spawn failure is a recent error, with its terminal's id.
    let bad = c.request::<CreateReply>(Op::Create(Create {
        id: "nope".into(),
        argv: Some(vec!["/no/such/program".into()]),
        cols: 80,
        rows: 24,
        ..Default::default()
    }));
    assert_eq!(bad.unwrap_err().code(), Some(code::SPAWN_FAILED));
    std::thread::sleep(Duration::from_millis(300));

    let raw = c.request_raw(Op::Status).unwrap();
    let v: Value = serde_json::from_slice(&raw).unwrap();
    let doc: StatusReply = serde_json::from_slice(&raw).unwrap();
    let doc = doc.status;
    let golden: Value = serde_json::from_str(include_str!("fixtures/status-shape.json")).unwrap();
    assert_eq!(
        shape(&v["status"]),
        golden,
        "the document's keys and types moved; PROTOCOL.md and the golden file say what they are"
    );

    let dm = &doc.daemon;
    assert_eq!((dm.proto, dm.exiting, dm.connections), (PROTO, false, 1));
    // `exit_reason` comes only with `exiting: true`: an ordinary document has no such key.
    assert!(v["status"]["daemon"].get("exit_reason").is_none(), "{}", v["status"]["daemon"]);
    assert_eq!(dm.holder.pid, d.pid());
    assert_eq!(dm.brain.pid, c.welcome.pid.unwrap());
    assert_eq!(dm.brain.generation, 1);
    assert_eq!(dm.brain.last_start.reason, "first");
    assert_eq!(dm.brain.restarts, BrainRestarts::default());
    assert!(dm.holder.rss.unwrap() > 0 && dm.brain.rss.unwrap() > 0);
    assert_eq!(dm.socket, d.socket.display().to_string());
    assert_eq!(dm.env.source, "daemon");
    assert!(dm.started_at <= doc.at && dm.brain.started_at <= doc.at);
    let ids: Vec<_> = doc.terminals.iter().map(|t| t.id.as_str()).collect();
    assert_eq!(ids, ["t1", "t2"]);
    let t1 = &doc.terminals[0];
    assert_eq!((t1.cols, t1.rows, t1.handle, t1.flow.as_str()), (100, 30, s.handle, "live"));
    assert_eq!(t1.restored, None, "started under this brain");
    assert!(t1.last_output_at.is_some() && t1.seq > 0);
    assert_eq!(t1.subscribers.len(), 1);
    let sub = &t1.subscribers[0];
    assert_eq!(
        (sub.client.as_str(), sub.role, sub.mode, sub.flow),
        ("status-test/1", Role::Own, Mode::Raw, Flow::Block)
    );
    assert_eq!(sub.pid, Some(std::process::id()), "the subscriber's pid, from its credentials");
    assert!(doc.terminals[1].subscribers.is_empty());
    let e = &doc.errors[0];
    assert_eq!((e.code.as_str(), e.id.as_deref(), e.count), ("spawn_failed", Some("nope"), 1));
}

#[test]
fn status_follow_pushes_on_change_no_sooner_than_its_interval_and_keeps_alive() {
    // A save is a change too (`saved_seq`), and the flood's last one comes up to a snapshot
    // interval after its output ends. At 200 ms that is well before its rate crosses zero (a
    // second later): at the default 2 s it could land after, in the quiet this test then expects.
    let d = Daemon::start_with(&[
        "--idle-exit",
        "0",
        "--status-keepalive-ms",
        "1500",
        "--status-rate-window-ms",
        "1000",
        "--snapshot-interval-ms",
        "200",
    ]);
    let mut c = d.client();
    create(&mut c, "quiet", &["sh", "-c", "exec sleep 100"], 80, 24);
    let mut f = d.client();
    let asked = Instant::now();
    assert_eq!(follow(&mut f, Some(10)), 250, "an interval below the floor is clamped");
    let (at, first) = next_status(&mut f);
    assert!(at - asked < Duration::from_millis(400), "the first document goes out at once ({:?})", at - asked);
    assert_eq!(first.terminals.len(), 1);

    // Quiet: nothing until the keepalive.
    let quiet = statuses_for(&mut f, 1.2);
    assert!(quiet.is_empty(), "a quiet daemon sends nothing between keepalives: {}", quiet.len());
    let (ka, _) = next_status(&mut f);
    let gap = ka - at;
    assert!(gap >= Duration::from_millis(1500) && gap < Duration::from_millis(2300), "keepalive after {gap:?}");

    // A change (a terminal starting) is pushed within an interval.
    let made = Instant::now();
    create(
        &mut c,
        "flood",
        &["sh", "-c", "sleep 0.3; i=0; while [ $i -lt 2500 ]; do seq 1 200; i=$((i+1)); done; exec sleep 100"],
        80,
        24,
    );
    let (seen, doc) = next_status(&mut f);
    assert!(seen - made < Duration::from_millis(600), "a change arrives within the interval ({:?})", seen - made);
    assert_eq!(doc.terminals.len(), 2);

    // While output flows, every interval is pushed (its rate stays current), never sooner.
    let during = statuses_for(&mut f, 2.0);
    assert!(during.len() >= 5, "only {} documents in 2 s of output", during.len());
    let mut prev = seen;
    for (t, _) in &during {
        assert!(*t - prev >= Duration::from_millis(240), "two documents {:?} apart, under the interval", *t - prev);
        prev = *t;
    }
    assert!(during.iter().any(|(_, d)| d.terminals.iter().any(|t| t.id == "flood" && t.out_bps > 0)));

    // The output ends; its rate crosses zero (a push), and then it's quiet again.
    let mut s = d.client();
    wait_for(60, "the flood to end", || {
        let r: ListReply = s.request(Op::List).unwrap();
        let t = r.terminals.iter().find(|t| t.id == "flood").unwrap();
        t.seq > 2500 * 200 * 4
    });
    let mut zero = None;
    for _ in 0..200 {
        let (t, doc) = next_status(&mut f);
        if doc.terminals.iter().any(|t| t.id == "flood" && t.out_bps == 0) {
            zero = Some((t, doc));
            break;
        }
    }
    let (zero_at, zero) = zero.expect("a document where the rate crossed zero");
    let after = statuses_for(&mut f, 1.2);
    // A stray one says what it was sent for: the fields that differ from the one before it.
    let stray: Vec<String> = after
        .iter()
        .map(|(t, doc)| format!("{:?} after zero, differing in {:?}", *t - zero_at, differing(&zero, doc)))
        .collect();
    assert!(after.is_empty(), "documents after the rate reached zero, before the keepalive: {stray:?}");
}

/// The paths at which two status documents differ (leaves only), for a failure's message.
fn differing(a: &Status, b: &Status) -> Vec<String> {
    fn walk(path: &str, a: &Value, b: &Value, out: &mut Vec<String>) {
        match (a, b) {
            (Value::Object(x), Value::Object(y)) => {
                for k in x.keys().chain(y.keys().filter(|k| !x.contains_key(*k))) {
                    walk(
                        &format!("{path}.{k}"),
                        x.get(k).unwrap_or(&Value::Null),
                        y.get(k).unwrap_or(&Value::Null),
                        out,
                    );
                }
            }
            (Value::Array(x), Value::Array(y)) if x.len() == y.len() => {
                for (i, (p, q)) in x.iter().zip(y).enumerate() {
                    walk(&format!("{path}[{i}]"), p, q, out);
                }
            }
            _ if a != b => out.push(format!("{path}: {a} -> {b}")),
            _ => {}
        }
    }
    let mut out = Vec::new();
    walk("", &json!(a), &json!(b), &mut out);
    out
}

/// One burst of output counts as a change for the interval it lands in, not for the whole rate
/// window after it (PROTOCOL.md: "while any terminal produces output or takes input").
#[test]
fn a_burst_of_output_is_one_change_not_a_window_of_them() {
    let d =
        Daemon::start_with(&["--idle-exit", "0", "--status-keepalive-ms", "60000", "--status-rate-window-ms", "5000"]);
    let mut c = d.client();
    let mut f = d.client();
    assert_eq!(follow(&mut f, Some(250)), 250);
    let _ = next_status(&mut f);
    assert!(statuses_for(&mut f, 1.0).is_empty(), "an empty, quiet daemon pushed");
    create(&mut c, "hi", &["sh", "-c", "echo hi; exec sleep 100"], 80, 24);
    // The terminal appearing, and its one burst: a few documents, then quiet while the 5 s rate
    // decays (the old rule pushed every 250 ms until it reached zero: about 20).
    let docs = statuses_for(&mut f, 4.0);
    assert!(!docs.is_empty() && docs.len() <= 4, "{} documents for one burst of output", docs.len());
}

#[test]
fn status_followers_dont_keep_an_empty_daemon_and_hear_it_leave() {
    let d = Daemon::start_with(&["--idle-exit", "1"]);
    let mut f = d.client();
    follow(&mut f, None);
    let (_, first) = next_status(&mut f);
    assert!(!first.daemon.exiting);
    // Only a status follower is connected: the namespace leaves, and tells it.
    let until = Instant::now() + Duration::from_secs(10);
    let last = loop {
        assert!(Instant::now() < until, "the daemon stayed for a status follower\n{}", d.log());
        let (_, doc) = next_status(&mut f);
        if doc.daemon.exiting {
            break doc;
        }
    };
    assert!(last.terminals.is_empty());
    assert_eq!(last.daemon.exit_reason.as_deref(), Some(exit_reason::IDLE), "the idle rule, and it says so");
    assert!(first.daemon.exit_reason.is_none(), "a reason in a document before the last");
    // The name goes with the last document: a connect finds nothing (never a socket that accepts,
    // hangs and resets), and a new daemon can take the name at once.
    let left = Instant::now();
    loop {
        match std::os::unix::net::UnixStream::connect(&d.socket) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => break,
            r => assert!(
                left.elapsed() < Duration::from_millis(300),
                "the socket outlived the last document: {r:?}\n{}",
                d.log()
            ),
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    let mut next = std::process::Command::new(bin())
        .arg("--socket")
        .arg(&d.socket)
        .args(["--idle-exit", "0", "--env-source", "daemon"])
        .stderr(std::fs::File::create(d.dir.join("next.log")).unwrap())
        .spawn()
        .unwrap();
    let up = (|| {
        let until = Instant::now() + Duration::from_secs(5);
        while Instant::now() < until {
            if let Some(st) = next.try_wait().unwrap() {
                return Err(format!("{st}: {}", std::fs::read_to_string(d.dir.join("next.log")).unwrap_or_default()));
            }
            if let Ok(c) = Client::connect(&d.socket, "test") {
                return Ok(c.welcome.instance);
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        Err("no answer".into())
    })();
    unsafe { libc::kill(next.id() as i32, libc::SIGTERM) };
    let _ = next.wait();
    let instance = up.expect("a new daemon could not take the name right after the namespace left");
    assert_ne!(instance.as_deref(), Some(first.daemon.instance.as_str()), "the old namespace answered");
    assert!(f.next_frame().is_err(), "the connection closes after the last document");
}

#[test]
fn stop_sends_followers_a_last_document_with_no_terminals() {
    let d = Daemon::start();
    let mut c = d.client();
    create(&mut c, "t", &["sh", "-c", "exec sleep 100"], 80, 24);
    let mut f = d.client();
    follow(&mut f, None);
    let (_, first) = next_status(&mut f);
    assert_eq!(first.terminals.len(), 1);
    let _: Empty = c.request(Op::Stop).unwrap();
    let last = loop {
        let (_, doc) = next_status(&mut f);
        if doc.daemon.exiting {
            break doc;
        }
    };
    assert!(last.terminals.is_empty(), "every terminal ended before the last document");
    assert_eq!(last.daemon.exit_reason.as_deref(), Some(exit_reason::STOP));
}

/// `saved_seq` says where a crash now would bring a terminal back to: once its output is saved
/// (the snapshot interval) it reaches the terminal's `seq` — a change, so a follower hears it —
/// and a crash then restores it exactly there.
#[test]
fn saved_seq_says_where_a_crash_restores_to() {
    let d = Daemon::start_with(&["--idle-exit", "0", "--snapshot-interval-ms", "300"]);
    let mut c = d.client();
    let instance = c.welcome.instance.clone().unwrap();
    create(&mut c, "t", &["sh", "-c", "echo saved-marker; exec sleep 100"], 80, 24);
    let mut f = d.client();
    follow(&mut f, Some(250));
    let saved = loop {
        let (_, doc) = next_status(&mut f);
        if let Some(t) = doc.terminals.iter().find(|t| t.id == "t")
            && t.seq > 0
            && t.saved_seq == Some(t.seq)
        {
            break t.seq;
        }
    };
    let brain = c.welcome.pid.unwrap();
    unsafe { libc::kill(brain as i32, libc::SIGKILL) };
    let mut c = d.reconnect(&instance);
    let doc = c.request::<StatusReply>(Op::Status).unwrap().status;
    let t = doc.terminals.iter().find(|t| t.id == "t").unwrap();
    assert_eq!(
        (t.restored.as_deref(), t.unseen, t.seq, t.saved_seq),
        (Some("exact"), Some(0), saved, Some(saved)),
        "{}",
        d.log()
    );
}

#[test]
fn a_brain_crash_and_an_upgrade_are_in_the_next_brains_status() {
    let d = Daemon::start();
    let mut c = d.client();
    let instance = c.welcome.instance.clone().unwrap();
    create(&mut c, "t", &["sh", "-c", "echo before; exec sleep 100"], 80, 24);
    std::thread::sleep(Duration::from_millis(2500)); // a snapshot is taken
    let brain = c.welcome.pid.unwrap();
    unsafe { libc::kill(brain as i32, libc::SIGKILL) };
    let mut c = d.reconnect(&instance);
    let doc = c.request::<StatusReply>(Op::Status).unwrap().status;
    let b = &doc.daemon.brain;
    assert_eq!((b.generation, b.restarts.crash, b.last_start.reason.as_str()), (2, 1, "crash"));
    assert_eq!(b.last_start.exit.as_ref().and_then(|e| e.signal.as_deref()), Some("KILL"));
    assert_eq!(b.last_start.restored.exact + b.last_start.restored.snapshot + b.last_start.restored.blank, 1);
    assert!(doc.terminals[0].restored.is_some(), "a restored terminal says how it came back");
    assert!(doc.daemon.snapshots.bytes > 0, "the store holds the terminal's snapshot");
    let e = doc.errors.iter().find(|e| e.code == "brain_crash").expect("the crash is a recent error");
    assert!(e.message.contains("SIGKILL"), "{}", e.message);

    let r: UpgradeReply = c.request(Op::Upgrade(Upgrade::default())).unwrap();
    assert_eq!(r.generation, 2);
    assert_eq!(c.next_frame().unwrap_err().code(), Some(code::RESTART));
    let mut c = d.reconnect(&instance);
    let doc = c.request::<StatusReply>(Op::Status).unwrap().status;
    let b = &doc.daemon.brain;
    assert_eq!((b.generation, b.restarts.crash, b.restarts.upgrade), (3, 1, 1));
    assert_eq!((b.last_start.reason.as_str(), b.last_start.exit.is_none()), ("upgrade", true));
    assert_eq!((b.last_start.restored.exact, b.last_start.unseen), (1, 0));
    assert_eq!(doc.terminals[0].restored.as_deref(), Some("exact"));
}

/// `saved_seq` is the holder's word, not the brain's hope. A holder with no descriptor to spare
/// can't take a screen the brain sends it to save: the kernel closes it on the way, and the
/// holder keeps the one it had. It tells the brain so (hold 2.3: `snapshot_kept`,
/// `snapshot_lost`), and the status document goes on saying where a crash would really bring the
/// terminal back to. It used to say the newer `seq` from the moment the brain sent the screen. A
/// test hook fills the holder's table for each read of the link while a file exists.
#[cfg(feature = "test-hooks")]
#[test]
fn saved_seq_is_the_holders_word_when_it_cannot_keep_a_screen() {
    use std::os::unix::process::CommandExt;
    let d = Daemon::start_cmd(&["--idle-exit", "0", "--snapshot-interval-ms", "200"], |cmd, dir| {
        cmd.env("G3D_TERMD_TEST_HOLDER_FULL_FILE", dir.join("holder-full"));
        // A small table, so filling it for a read is quick.
        // SAFETY: setrlimit between fork and exec.
        unsafe {
            cmd.pre_exec(|| {
                let rl = libc::rlimit { rlim_cur: 256, rlim_max: 256 };
                if libc::setrlimit(libc::RLIMIT_NOFILE, &rl) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
    });
    let full = d.dir.join("holder-full");
    let mut c = d.client();
    let instance = c.welcome.instance.clone().unwrap();
    create(&mut c, "t", &["sh", "-c", "echo one; read x; echo two; exec sleep 100"], 80, 24);
    let s: SubscribeReply = c.request(sub_req("t", Mode::None, Role::Attach, None, None)).unwrap();
    let term = |c: &mut Client| c.request::<StatusReply>(Op::Status).unwrap().status.terminals.remove(0);
    let until = Instant::now() + Duration::from_secs(20);
    let first = loop {
        let t = term(&mut c);
        if t.seq > 0 && t.saved_seq == Some(t.seq) {
            break t.seq;
        }
        assert!(Instant::now() < until, "the first screen was never saved\n{}", d.log());
        std::thread::sleep(Duration::from_millis(20));
    };

    // The holder has no descriptor for the next one.
    std::fs::write(&full, b"").unwrap();
    c.input(s.handle, b"\r").unwrap();
    let until = Instant::now() + Duration::from_secs(20);
    while term(&mut c).seq == first {
        assert!(Instant::now() < until, "the program never printed again");
        std::thread::sleep(Duration::from_millis(5));
    }
    // Several intervals of trying: `saved_seq` never moves past the screen the holder keeps.
    let watch = Instant::now() + Duration::from_millis(1500);
    let mut now = term(&mut c);
    while Instant::now() < watch {
        now = term(&mut c);
        assert_eq!(now.saved_seq, Some(first), "saved_seq ran ahead of the holder (seq {})\n{}", now.seq, d.log());
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(now.seq > first);
    let st = c.request::<StatusReply>(Op::Status).unwrap().status;
    let unsaved = st.errors.iter().find(|e| e.code == "unsaved").unwrap_or_else(|| panic!("{:?}", st.errors));
    assert_eq!(unsaved.id.as_deref(), Some("t"));
    assert!(unsaved.count >= 2, "it tried again each interval: {unsaved:?}");
    let log = d.log();
    assert_eq!(log.matches("no descriptor left to keep its saved screen").count(), 1, "the holder says it once\n{log}");

    // And that is where a crash brings it back to: what the document said was unsaved is the loss.
    unsafe { libc::kill(c.welcome.pid.unwrap() as i32, libc::SIGKILL) };
    let mut c = d.reconnect(&instance);
    let t = term(&mut c);
    assert_eq!(
        (t.restored.as_deref(), t.unseen, t.seq),
        (Some("snapshot"), Some(now.seq - first), now.seq),
        "{}",
        d.log()
    );

    // With room again, the next interval's screen is kept, and the document says so.
    std::fs::remove_file(&full).unwrap();
    let until = Instant::now() + Duration::from_secs(20);
    loop {
        let t = term(&mut c);
        if t.saved_seq == Some(t.seq) {
            break;
        }
        assert!(Instant::now() < until, "the screen was not saved once the holder had room: {t:?}\n{}", d.log());
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(d.log().contains("its screen is saved again"), "{}", d.log());
}

/// No document is sent for gauges alone. A terminal's history rows and memory are sampled
/// together about once a second, and memory was a gauge while `scrollback_rows` counted as a
/// change: the sample that came after a burst of output pushed a document of its own, up to a
/// second and a half after the output, whenever the count had moved. (It is what made the
/// throttling gate above fail on a busy machine: `.terminals[1].scrollback_rows: 13977 ->
/// 13945`, 268 ms after the rate had reached zero.) Here a terminal prints fifty lines at a
/// keystroke, six times; every document a follower gets differs from the one before it in
/// something that is not a gauge.
#[test]
fn no_document_is_sent_for_gauges_alone() {
    let d =
        Daemon::start_with(&["--idle-exit", "0", "--status-rate-window-ms", "300", "--snapshot-interval-ms", "100"]);
    let mut c = d.client();
    create(&mut c, "t", &["sh", "-c", "while read line; do seq 1 50; done"], 40, 5);
    let s: SubscribeReply = c.request(sub_req("t", Mode::None, Role::Attach, None, None)).unwrap();
    let mut f = d.client();
    assert_eq!(follow(&mut f, Some(250)), 250);
    let (_, mut prev) = next_status(&mut f);
    // What a document may differ in without that being a reason to send it.
    let gauge = |path: &str| {
        let field = path.split(": ").next().unwrap_or(path);
        [".at", ".rss", ".bytes", ".resident", ".compressed", ".queued", ".processes", ".scrollback_rows"]
            .iter()
            .any(|g| field.ends_with(g))
            // A rate is a reason only as it leaves or reaches zero.
            || ((field.ends_with("_bps")) && !path.contains(": 0 ->") && !path.ends_with("-> 0"))
    };
    let mut sent = 0;
    for burst in 0..6 {
        c.input(s.handle, b"\r").unwrap();
        for (_, doc) in statuses_for(&mut f, 2.2) {
            let diff = differing(&prev, &doc);
            assert!(
                diff.iter().any(|p| !gauge(p)),
                "burst {burst}: a document that differs from the one before it only in gauges: {diff:?}"
            );
            prev = doc;
            sent += 1;
        }
    }
    assert!(sent >= 12, "only {sent} documents for six bursts: the follower was not following");
    assert!(prev.terminals[0].scrollback_rows > 200, "the bursts left history: {}", prev.terminals[0].scrollback_rows);
}
