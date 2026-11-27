//! termd's S1 unit gates (docs/termd/DESIGN.md, "S1 gates"), each against a private daemon.

mod common;

use common::*;
use g3d::Client;
use g3d_wire::frame::{self, ty};
use g3d_wire::*;
use std::time::{Duration, Instant};

fn pid_alive(pid: u32) -> bool {
    // A zombie is still listed; read its state.
    ps_field(pid, "stat").is_some_and(|s| !s.starts_with('Z'))
}

fn wait_dead(pid: u32, secs: u64) -> bool {
    let until = Instant::now() + Duration::from_secs(secs);
    while Instant::now() < until {
        if !pid_alive(pid) {
            return true;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    false
}

#[test]
fn handshake_refuses_another_major() {
    let d = Daemon::start();
    let mut s = std::os::unix::net::UnixStream::connect(&d.socket).unwrap();
    use std::io::{Read, Write};
    s.write_all(&frame::encode_json(ty::HELLO, 0, &Hello { proto: [2, 0], client: "future".into() })).unwrap();
    let mut buf = Vec::new();
    s.read_to_end(&mut buf).unwrap();
    let mut dec = FrameDecoder::default();
    dec.feed(&buf);
    let f = dec.next_frame().unwrap().unwrap();
    assert_eq!(f.ty, ty::ERROR);
    let e: WireError = serde_json::from_slice(&f.payload).unwrap();
    assert_eq!(e, WireError::new(code::VERSION, "daemon speaks 1.x; client sent 2.0"));

    let c = d.client();
    assert_eq!(c.welcome.proto, PROTO);
    assert_eq!(
        c.welcome.features,
        vec![
            "raw",
            "view",
            "capture",
            "status",
            "upgrade",
            "env",
            "key",
            "paste",
            "option_as_alt",
            "mouse",
            "paste_stream"
        ]
    );
    assert_eq!(c.welcome.proto, [1, 6]);
    // 1.1: the namespace's identity, the brain's generation, the holder.
    assert_eq!(c.welcome.instance.as_ref().map(String::len), Some(16));
    assert_eq!(c.welcome.generation, Some(1));
    let holder = c.welcome.holder.clone().unwrap();
    assert_eq!(holder.pid, d.pid());
    assert_ne!(c.welcome.pid, Some(d.pid()), "WELCOME.pid is the brain's");
    assert_eq!(c.welcome.engine, "libghostty-vt/1.0.1");
    // Started on an explicit --socket: there is no namespace to name.
    assert_eq!(c.welcome.ns, None);
}

#[test]
fn create_list_kill_and_if_exists() {
    let d = Daemon::start();
    let mut c = d.client();
    let r = create(&mut c, "t1", &["sh", "-c", "echo hi; exec sleep 100"], 80, 24);
    assert!(r.created && r.handle != 0 && r.pid != 0);
    let again =
        c.request::<CreateReply>(Op::Create(Create { id: "t1".into(), cols: 10, rows: 10, ..Default::default() }));
    assert_eq!(again.unwrap_err().code(), Some(code::EXISTS));
    let adopt: CreateReply = c
        .request(Op::Create(Create {
            id: "t1".into(),
            cols: 10,
            rows: 10,
            if_exists: Some(IfExists::Adopt),
            ..Default::default()
        }))
        .unwrap();
    assert_eq!((adopt.created, adopt.handle, adopt.pid, adopt.cols, adopt.rows), (false, r.handle, r.pid, 80, 24));

    let bad =
        c.request::<CreateReply>(Op::Create(Create { id: "bad id".into(), cols: 1, rows: 1, ..Default::default() }));
    assert_eq!(bad.unwrap_err().code(), Some(code::BAD_REQUEST));
    let nope = c.request::<CreateReply>(Op::Create(Create {
        id: "t2".into(),
        argv: Some(vec!["/nonexistent/program".into()]),
        cols: 80,
        rows: 24,
        ..Default::default()
    }));
    assert_eq!(nope.unwrap_err().code(), Some(code::SPAWN_FAILED));

    let l: ListReply = c.request(Op::List).unwrap();
    assert_eq!(l.terminals.len(), 1);
    let t = &l.terminals[0];
    assert_eq!((t.id.as_str(), t.handle, t.cols, t.rows), ("t1", r.handle, 80, 24));
    // What runs: `sh` resolved in the program's own PATH, then its arguments.
    assert!(t.argv[0].starts_with('/') && t.argv[0].ends_with("/sh"), "{:?}", t.argv);
    assert_eq!(t.argv[1..], ["-c", "echo hi; exec sleep 100"]);
    assert_eq!(t.argv, r.argv);

    // Unknown ops keep the connection.
    let raw = c.send_request(Op::Ping).unwrap();
    let _ = raw;
    c.send(&frame::encode(ty::REQUEST, 0, br#"{"req":99,"op":"teleport"}"#)).unwrap();
    loop {
        let f = c.next_frame().unwrap();
        if f.ty == ty::REPLY {
            let h: ReplyHead = serde_json::from_slice(&f.payload).unwrap();
            if h.req == 99 {
                assert_eq!(h.error.unwrap().code, code::UNKNOWN_OP);
                break;
            }
        }
    }

    let _: Empty = c.request(Op::Kill(Kill { id: "t1".into(), signal: None })).unwrap();
    assert!(wait_dead(r.pid, 3), "the program outlived kill");
    let l: ListReply = c.request(Op::List).unwrap();
    assert!(l.terminals.is_empty());
    let gone = c.request::<Empty>(Op::Kill(Kill { id: "t1".into(), signal: None }));
    assert_eq!(gone.unwrap_err().code(), Some(code::NO_TERMINAL));
}

#[test]
fn a_program_that_exits_leaves_exit_then_closed() {
    let d = Daemon::start();
    let mut c = d.client();
    create(&mut c, "t", &["sh", "-c", "sleep 0.3; printf bye; exit 3"], 40, 5);
    let s = subscribe(&mut c, "t", Role::Watch, None);
    let mut seen = Seen::default();
    read_until(&mut c, &mut seen, 10, |s| s.closed);
    assert!(contains(&seen.output, b"bye"));
    let n = seen.events.len();
    assert_eq!(seen.events[n - 1], Event::Closed);
    match &seen.events[n - 2] {
        Event::Exit { code, signal, seq } => {
            assert_eq!((*code, signal.as_deref()), (Some(3), None));
            assert_eq!(*seq, seen.next_seq.unwrap());
        }
        e => panic!("expected exit before closed, got {e:?}"),
    }
    assert!(s.handle != 0);
    let l: ListReply = c.request(Op::List).unwrap();
    assert!(l.terminals.is_empty());
}

#[test]
fn input_reaches_the_program_and_watch_is_read_only() {
    let d = Daemon::start();
    let mut c = d.client();
    create(&mut c, "t", &["cat"], 40, 5);
    let s = subscribe(&mut c, "t", Role::Attach, None);
    c.input(s.handle, b"hello\r").unwrap();
    let mut seen = Seen::default();
    read_until(&mut c, &mut seen, 10, |s| contains(&s.output, b"hello\r\nhello\r\n"));

    let mut w = d.client();
    let ws = subscribe(&mut w, "t", Role::Watch, None);
    w.input(ws.handle, b"nope\r").unwrap();
    let mut wseen = Seen::default();
    read_until(&mut w, &mut wseen, 10, |s| {
        s.events.iter().any(|e| matches!(e, Event::Error { code, .. } if code == code::READ_ONLY))
    });

    // INPUT without a subscription.
    let mut x = d.client();
    x.input(s.handle, b"x").unwrap();
    let f = x.next_frame().unwrap();
    let ev: Event = serde_json::from_slice(&f.payload).unwrap();
    assert!(matches!(ev, Event::Error { code, .. } if code == code::NOT_SUBSCRIBED));
}

/// One INPUT far bigger than the kernel's PTY input queue (1 KiB on macOS, 4 KiB on Linux)
/// reaches a raw-mode program whole and in order: termd keeps what the PTY refuses and
/// writes it as the program reads.
#[test]
fn input_bigger_than_the_pty_queue_arrives_whole() {
    let d = Daemon::start();
    let mut c = d.client();
    const N: usize = 256 << 10;
    let script = format!("stty raw -echo; printf READY; head -c {N} | cksum; sleep 5");
    create(&mut c, "t", &["sh", "-c", &script], 80, 24);
    let s = subscribe(&mut c, "t", Role::Attach, None);
    let mut seen = Seen::default();
    read_until(&mut c, &mut seen, 10, |s| contains(&s.output, b"READY"));
    // Text and newlines: nothing a raw tty still acts on (XON/XOFF, with IXON on).
    let data: Vec<u8> = (0..N).map(|i| b"abcdefghijklmnopqrstuvwxyz0123456789\n"[i % 37]).collect();
    c.input(s.handle, &data).unwrap();
    let mut ck = std::process::Command::new("cksum")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    use std::io::Write;
    ck.stdin.take().unwrap().write_all(&data).unwrap();
    let want = String::from_utf8(ck.wait_with_output().unwrap().stdout).unwrap();
    let want = want.trim();
    read_until(&mut c, &mut seen, 20, |s| contains(&s.output, want.as_bytes()));
}

/// Two subscribers: one from the start (its emulator is the truth), one late (its
/// emulator is built from a repaint). Both must show the same screen.
fn repaint_matches(script: &str, check_alt: bool) {
    let d = Daemon::start();
    let mut c = d.client();
    create(&mut c, "t", &["sh", "-c", script], 60, 12);
    let early = subscribe(&mut c, "t", Role::Attach, None);
    let mut truth = Seen::default();
    read_until(&mut c, &mut truth, 10, |s| contains(&s.bytes, b"READY"));

    let mut late_c = d.client();
    let late = subscribe(&mut late_c, "t", Role::Watch, None);
    let mut seen = Seen::default();
    read_until(&mut late_c, &mut seen, 10, |s| !s.repaints.is_empty());
    assert_eq!(early.handle, late.handle);
    let (head, _) = &seen.repaints[0];
    assert_eq!((head.cols, head.rows, head.flags), (60, 12, 0));
    assert_eq!(head.seq, truth.next_seq.unwrap());

    let a = viewer(60, 12, &truth.bytes);
    let b = viewer(60, 12, &seen.bytes);
    assert_eq!(plain(&a), plain(&b), "plain text differs");
    assert_eq!(
        format(&a, libghostty_vt::fmt::Format::Vt),
        format(&b, libghostty_vt::fmt::Format::Vt),
        "styled text differs"
    );
    assert_eq!(
        (a.cursor_x().unwrap(), a.cursor_y().unwrap()),
        (b.cursor_x().unwrap(), b.cursor_y().unwrap()),
        "cursor"
    );
    assert_eq!(a.active_screen().unwrap(), b.active_screen().unwrap(), "screen");
    if check_alt {
        assert_eq!(a.active_screen().unwrap(), libghostty_vt::screen::Screen::Alternate);
    }
    for m in [
        libghostty_vt::mode::Mode::BRACKETED_PASTE,
        libghostty_vt::mode::Mode::CURSOR_VISIBLE,
        libghostty_vt::mode::Mode::DECCKM,
        libghostty_vt::mode::Mode::NORMAL_MOUSE,
        libghostty_vt::mode::Mode::SGR_MOUSE,
        libghostty_vt::mode::Mode::WRAPAROUND,
        libghostty_vt::mode::Mode::ORIGIN,
    ] {
        assert_eq!(a.mode(m).unwrap(), b.mode(m).unwrap(), "mode {m:?}");
    }
    assert_eq!(a.title().unwrap(), b.title().unwrap(), "title");
}

#[test]
fn repaint_rebuilds_the_primary_screen() {
    repaint_matches(
        r#"stty -opost; printf '\033]2;my title\007\033[?2004h\033[?1h'; i=0; while [ $i -lt 30 ]; do printf '\033[3%dmline %d \033[1mbold\033[0m tail\r\n' $((i%8)) $i; i=$((i+1)); done; printf '\033[5;7Hcursor\033[4 qREADY'; exec sleep 100"#,
        false,
    );
}

#[test]
fn repaint_rebuilds_the_alternate_screen() {
    repaint_matches(
        r#"stty -opost; printf 'primary text\r\n\033[?1049h\033[2J\033[H\033[7mvim-like\033[0m\r\n\033[?1000h\033[?1006h\033[?25l\033[3;4r\033[10;5HREADY'; exec sleep 100"#,
        true,
    );
}

#[test]
fn subscribe_cut_mid_escape_sequence_continues_it() {
    let d = Daemon::start();
    let mut c = d.client();
    create(
        &mut c,
        "t",
        &["sh", "-c", r#"printf 'abc\033[3'; sleep 1.5; printf '1mRED\033[0m'; exec sleep 100"#],
        40,
        5,
    );
    std::thread::sleep(Duration::from_millis(600));
    subscribe(&mut c, "t", Role::Watch, None);
    let mut seen = Seen::default();
    read_until(&mut c, &mut seen, 10, |s| contains(&s.output, b"RED"));
    let v = viewer(40, 5, &seen.bytes);
    let text = plain(&v);
    assert!(text.starts_with("abcRED"), "screen is {text:?} (without the continuation it reads abc1mRED)");
}

#[test]
fn resize_event_seq_is_exact() {
    let d = Daemon::start();
    let mut c = d.client();
    create(
        &mut c,
        "t",
        &["sh", "-c", r#"trap 'printf "SIZE[%s]" "$(stty size)"' WINCH; printf READY; while :; do sleep 0.05; done"#],
        80,
        24,
    );
    let s = c
        .request::<SubscribeReply>(Op::Subscribe(Subscribe {
            id: "t".into(),
            mode: Mode::Raw,
            role: Role::Own,
            history_rows: None,
            flow: None,
            cols: None,
            rows: None,
        }))
        .unwrap();
    let mut seen = Seen::default();
    read_until(&mut c, &mut seen, 10, |s| contains(&s.bytes, b"READY"));
    let _: Empty = c.request(Op::Resize(Resize { handle: s.handle, cols: 100, rows: 30 })).unwrap();
    // A watcher can't resize.
    let mut w = d.client();
    let ws = subscribe(&mut w, "t", Role::Watch, None);
    assert_eq!(
        w.request::<Empty>(Op::Resize(Resize { handle: ws.handle, cols: 10, rows: 10 })).unwrap_err().code(),
        Some(code::NOT_OWNER)
    );

    let mut offset_of_size = None;
    let mut seq_at_size = 0;
    read_until(&mut c, &mut seen, 10, |s| {
        if offset_of_size.is_none()
            && let Some(Event::Size { seq, cols: 100, rows: 30 }) = s.events.last()
        {
            offset_of_size = Some(s.output.len());
            seq_at_size = *seq;
        }
        contains(&s.output, b"SIZE[30 100]")
    });
    let at = offset_of_size.expect("a size event");
    let pos = seen.output.windows(12).position(|w| w == b"SIZE[30 100]").unwrap();
    assert!(pos >= at, "the program's new-size output arrived before the size event");
    assert!(seq_at_size > 0);
    let l: ListReply = c.request(Op::List).unwrap();
    assert_eq!((l.terminals[0].cols, l.terminals[0].rows), (100, 30));
    assert_eq!(l.terminals[0].subscribers, SubscriberCounts { own: 1, attach: 0, watch: 1 });
}

#[test]
fn take_moves_ownership_and_demotes_the_old_owner() {
    let d = Daemon::start();
    let mut a = d.client();
    create(&mut a, "t", &["sleep", "100"], 80, 24);
    let sa = a
        .request::<SubscribeReply>(Op::Subscribe(Subscribe {
            id: "t".into(),
            mode: Mode::None,
            role: Role::Own,
            history_rows: None,
            flow: None,
            cols: Some(90),
            rows: Some(20),
        }))
        .unwrap();
    assert_eq!((sa.cols, sa.rows), (90, 20));
    let mut b = d.client();
    let sb = subscribe(&mut b, "t", Role::Attach, None);
    // The taker: its reply, then the size event.
    let req = b.send_request(Op::Take(Take { handle: sb.handle, cols: Some(70), rows: Some(10) })).unwrap();
    let mut order = Vec::new();
    while !(order.iter().any(|o| o == "size") && order.iter().any(|o| o == "reply")) {
        let f = b.next_frame().unwrap();
        match f.ty {
            ty::REPLY => {
                let h: ReplyHead = serde_json::from_slice(&f.payload).unwrap();
                assert_eq!(h.req, req);
                let r: TakeReply = serde_json::from_slice(&f.payload).unwrap();
                assert_eq!(r.role, Role::Own);
                order.push("reply".to_owned());
            }
            ty::EVENT => {
                let v: serde_json::Value = serde_json::from_slice(&f.payload).unwrap();
                order.push(v["ev"].as_str().unwrap().to_owned());
            }
            _ => {}
        }
    }
    let at =
        |o: &[String], what: &str| o.iter().position(|x| x == what).unwrap_or_else(|| panic!("no {what} in {o:?}"));
    assert!(at(&order, "reply") < at(&order, "size"), "taker saw {order:?}");
    // The old owner: `role` first, so it knows the size is no longer its own.
    let mut seen = Seen::default();
    read_until(&mut a, &mut seen, 5, |s| s.events.iter().any(|e| matches!(e, Event::Size { cols: 70, rows: 10, .. })));
    assert!(at(&seen.trace, "role") < at(&seen.trace, "size"), "old owner saw {:?}", seen.trace);
    assert!(seen.events.contains(&Event::Role { role: Role::Attach }));
    assert_eq!(
        a.request::<Empty>(Op::Resize(Resize { handle: sa.handle, cols: 10, rows: 10 })).unwrap_err().code(),
        Some(code::NOT_OWNER)
    );

    // Subscribing as `own` with a size takes it too; the demoted owner hears `role`, then `size`.
    let mut c = d.client();
    let _: SubscribeReply = c.request(sub_req("t", Mode::None, Role::Own, None, Some((60, 15)))).unwrap();
    let mut bseen = Seen::default();
    let is_new_size = |e: &Event| matches!(e, Event::Size { cols: 60, rows: 15, .. });
    read_until(&mut b, &mut bseen, 5, |s| s.events.iter().any(is_new_size));
    let role = bseen.events.iter().position(|e| *e == Event::Role { role: Role::Attach }).expect("a role event");
    assert!(role < bseen.events.iter().position(is_new_size).unwrap(), "{:?}", bseen.events);
}

#[test]
fn queries_are_answered_exactly_once() {
    let d = Daemon::start();
    let mut c = d.client();
    // Two raw subscribers see the query; neither answers. termd answers once.
    create(
        &mut c,
        "t",
        &[
            "sh",
            "-c",
            r#"stty -echo -icanon min 0 time 10; printf '\033[c\033[6n\033]11;?\033\\'; sleep 0.5; x=$(dd bs=512 count=1 2>/dev/null | od -An -c | tr -d ' \n'); printf 'GOT[%s]' "$x"; exec sleep 100"#,
        ],
        40,
        5,
    );
    let _a = subscribe(&mut c, "t", Role::Attach, None);
    let mut w = d.client();
    let _b = subscribe(&mut w, "t", Role::Attach, None);
    let mut seen = Seen::default();
    read_until(&mut c, &mut seen, 10, |s| contains(&s.output, b"]") && contains(&s.output, b"GOT["));
    let out = String::from_utf8_lossy(&seen.output).into_owned();
    let got = &out[out.find("GOT[").unwrap()..];
    assert_eq!(got.matches("?62;22c").count(), 1, "DA1 answers: {got}");
    assert_eq!(got.matches("R").count(), 1, "CPR answers: {got}");
    assert_eq!(got.matches("rgb:1010/1212/1414").count(), 1, "OSC 11 answers: {got}");
}

#[test]
fn view_scrolls_back_and_stays_anchored() {
    let d = Daemon::start();
    let mut c = d.client();
    create(
        &mut c,
        "t",
        &[
            "sh",
            "-c",
            r#"stty -opost; i=0; while [ $i -lt 100 ]; do printf 'L%03d\r\n' $i; i=$((i+1)); done; printf READY; read x; printf 'M1\r\nM2\r\nM3\r\n'; exec sleep 100"#,
        ],
        20,
        5,
    );
    let s = subscribe(&mut c, "t", Role::Attach, None);
    let mut seen = Seen::default();
    read_until(&mut c, &mut seen, 10, |s| contains(&s.bytes, b"READY"));
    let v: ViewReply = c.request(Op::View(View { handle: s.handle, delta: Some(10), live: None })).unwrap();
    assert_eq!(v.offset, 10);
    assert!(v.max >= 96);
    read_until(&mut c, &mut seen, 5, |s| s.repaints.len() >= 2);
    let (h, vt) = seen.repaints.last().unwrap().clone();
    assert_eq!(h.flags, frame::REPAINT_FLAG_VIEW);
    let vw = viewer(20, 5, &vt);
    let rows: Vec<String> = plain(&vw).lines().map(|l| l.trim_end().to_owned()).collect();
    assert_eq!(rows[0], "L086", "view top: {rows:?}");

    // New output while viewing: no OUTPUT reaches this subscriber; the view stays put.
    let mut other = d.client();
    let os = subscribe(&mut other, "t", Role::Attach, None);
    other.input(os.handle, b"\r").unwrap();
    let mut oseen = Seen::default();
    read_until(&mut other, &mut oseen, 5, |s| contains(&s.output, b"M3"));
    let before = seen.output.len();
    let v: ViewReply = c.request(Op::View(View { handle: s.handle, delta: Some(1), live: None })).unwrap();
    // Four new rows (the echoed Enter, M1, M2, M3): the view moved back with them, then one more.
    assert_eq!(v.offset, 15);
    read_until(&mut c, &mut seen, 5, |s| s.repaints.len() >= 3);
    assert_eq!(seen.output.len(), before, "OUTPUT arrived while scrolled back");
    let (_, vt) = seen.repaints.last().unwrap().clone();
    let rows: Vec<String> = plain(&viewer(20, 5, &vt)).lines().map(|l| l.trim_end().to_owned()).collect();
    assert_eq!(rows[0], "L085");

    let v: ViewReply = c.request(Op::View(View { handle: s.handle, delta: None, live: Some(true) })).unwrap();
    assert_eq!(v.offset, 0);
    read_until(&mut c, &mut seen, 5, |s| s.repaints.len() >= 4);
    let (h, _) = seen.repaints.last().unwrap();
    assert_eq!(h.flags, 0);
    let live = viewer(20, 5, &seen.repaints.last().unwrap().1);
    assert!(plain(&live).contains("M3"));
}

#[test]
fn history_rows_land_in_the_viewers_scrollback() {
    let d = Daemon::start();
    let mut c = d.client();
    create(
        &mut c,
        "t",
        &[
            "sh",
            "-c",
            r#"stty -opost; i=0; while [ $i -lt 50 ]; do printf 'H%02d\r\n' $i; i=$((i+1)); done; printf READY; exec sleep 100"#,
        ],
        20,
        5,
    );
    std::thread::sleep(Duration::from_millis(500));
    let s = c
        .request::<SubscribeReply>(Op::Subscribe(Subscribe {
            id: "t".into(),
            mode: Mode::Raw,
            role: Role::Watch,
            history_rows: Some(10),
            flow: None,
            cols: None,
            rows: None,
        }))
        .unwrap();
    let mut seen = Seen::default();
    read_until(&mut c, &mut seen, 5, |s| !s.repaints.is_empty());
    let v = viewer(20, 5, &seen.bytes);
    assert_eq!(v.scrollback_rows().unwrap(), 10, "exactly the history rows, no blank padding");
    let all = format_screen(&v);
    let lines: Vec<&str> = all.lines().map(str::trim_end).collect();
    assert_eq!(&lines[..3], ["H36", "H37", "H38"], "{lines:?}");
    assert!(plain(&v).contains("READY"));
    let cap: CaptureReply =
        c.request(Op::Capture(Capture { id: "t".into(), format: None, history_rows: Some(3), unwrap: None })).unwrap();
    assert_eq!(cap.rows, 8);
    assert!(cap.text.starts_with("H43\nH44\nH45\nH46"), "{:?}", cap.text);
    let _ = s;
}

fn format_screen(t: &libghostty_vt::Terminal) -> String {
    use libghostty_vt::fmt::{Format, Formatter};
    let mut f = Formatter::new(t).unwrap();
    f.set_format(Format::Plain).unwrap();
    String::from_utf8_lossy(&f.format_alloc(None).unwrap()).into_owned()
}

#[test]
fn lossy_subscriber_that_falls_behind_is_resynced() {
    let d = Daemon::start();
    let mut c = d.client();
    create(&mut c, "t", &["sh", "-c", "printf READY; read x; seq 1 3000000; printf DONE; exec sleep 100"], 80, 24);
    let s = subscribe(&mut c, "t", Role::Attach, None);
    let mut seen = Seen::default();
    read_until(&mut c, &mut seen, 10, |s| contains(&s.bytes, b"READY"));
    c.input(s.handle, b"\r").unwrap();
    // Don't read until the queue has passed 4 MiB and termd has dropped it: seen in the status
    // document from another connection, not assumed from a wait (a loaded machine floods slowly).
    let mut w = d.client();
    let until = Instant::now() + Duration::from_secs(60);
    loop {
        let st = w.request::<StatusReply>(Op::Status).unwrap().status;
        if st.terminals[0].subscribers.iter().any(|s| s.lagging) {
            break;
        }
        assert!(Instant::now() < until, "a subscriber that reads nothing never lagged: {:?}", st.terminals[0]);
        std::thread::sleep(Duration::from_millis(50));
    }
    drop(w);
    read_until(&mut c, &mut seen, 60, |s| {
        contains(&s.output[s.output.len().saturating_sub(16)..], b"DONE")
            || s.repaints.len() > 1
                && s.next_seq == s.repaints.last().map(|r| r.0.seq)
                && contains(&s.repaints.last().unwrap().1, b"DONE")
    });
    read_until(&mut c, &mut seen, 10, |s| s.trace.iter().skip_while(|t| *t != "lagged").any(|t| t == "modes"));
    let lagged = seen.events.iter().find_map(|e| match e {
        Event::Lagged { dropped, seq } => Some((*dropped, *seq)),
        _ => None,
    });
    let (dropped, seq) = lagged.expect("a lagged event");
    assert!(dropped > 0);
    assert!(seen.repaints.len() >= 2, "a repaint after the lag");
    // One `lagged`, then the repaint it names: never a run of them.
    let p = seen.trace.iter().position(|t| t == "lagged").unwrap();
    assert_eq!(seen.trace[p + 1], format!("repaint@{seq}"), "after lagged: {:?}", &seen.trace[p..]);
    assert_eq!(seen.trace[p + 2], "modes", "the state follows the repaint: {:?}", &seen.trace[p..]);
    assert!(seen.gaps.is_empty(), "output after the resync continues at the repaint's seq: {:?}", seen.gaps);
}

#[test]
fn blocking_owner_sees_every_byte_of_a_flood() {
    let d = Daemon::start();
    let mut c = d.client();
    create(
        &mut c,
        "t",
        &["sh", "-c", "stty -opost; printf READY; read x; seq 1 300000; printf DONE; exec sleep 100"],
        80,
        24,
    );
    let s = c
        .request::<SubscribeReply>(Op::Subscribe(Subscribe {
            id: "t".into(),
            mode: Mode::Raw,
            role: Role::Own,
            history_rows: None,
            flow: None,
            cols: None,
            rows: None,
        }))
        .unwrap();
    let mut seen = Seen::default();
    read_until(&mut c, &mut seen, 10, |s| contains(&s.bytes, b"READY"));
    c.input(s.handle, b"\r").unwrap();
    // Read slowly at first, so the daemon has to hold the program back.
    std::thread::sleep(Duration::from_secs(2));
    read_until(&mut c, &mut seen, 60, |s| contains(&s.output[s.output.len().saturating_sub(16)..], b"DONE"));
    assert!(seen.gaps.is_empty(), "seq gaps: {:?}", seen.gaps);
    assert!(!seen.events.iter().any(|e| matches!(e, Event::Lagged { .. })));
    let text = String::from_utf8_lossy(&seen.output).into_owned();
    let start = text.find("READY").map_or(0, |i| i + 5);
    let body = &text[start..text.rfind("DONE").unwrap()];
    let lines: Vec<&str> = body.split('\n').filter(|l| !l.is_empty()).collect();
    assert_eq!(lines.len(), 300000);
    for (i, l) in lines.iter().enumerate() {
        assert_eq!(l.trim_start_matches('\r').trim_end_matches('\r'), (i + 1).to_string(), "line {i}");
    }
}

#[test]
fn kill_outlasts_a_program_that_ignores_hangup() {
    let d = Daemon::start();
    let mut c = d.client();
    let r = create(&mut c, "t", &["sh", "-c", "trap '' HUP; while :; do sleep 0.1; done"], 40, 5);
    std::thread::sleep(Duration::from_millis(200));
    let t0 = Instant::now();
    let _: Empty = c.request(Op::Kill(Kill { id: "t".into(), signal: None })).unwrap();
    assert!(t0.elapsed() < Duration::from_secs(5));
    assert!(wait_dead(r.pid, 3), "the HUP-ignoring program survived kill");
}

#[cfg(feature = "test-hooks")]
#[test]
fn a_panicking_owner_thread_closes_only_its_terminal() {
    let d = Daemon::start();
    let mut c = d.client();
    create(&mut c, "a", &["cat"], 40, 5);
    create(&mut c, "b", &["cat"], 40, 5);
    let sa = subscribe(&mut c, "a", Role::Attach, None);
    let mut seen = Seen::default();
    c.input(sa.handle, b"\x00g3d-termd-test-panic\x00").unwrap();
    read_until(&mut c, &mut seen, 10, |s| s.closed);
    let l: ListReply = c.request(Op::List).unwrap();
    assert_eq!(l.terminals.iter().map(|t| t.id.as_str()).collect::<Vec<_>>(), vec!["b"]);
    let mut c2 = d.client();
    let sb = subscribe(&mut c2, "b", Role::Attach, None);
    c2.input(sb.handle, b"still here\r").unwrap();
    let mut seen = Seen::default();
    read_until(&mut c2, &mut seen, 10, |s| contains(&s.output, b"still here\r\nstill here"));
    assert!(d.log().contains("panicked"));
}

#[test]
fn a_second_daemon_on_the_namespace_is_refused() {
    let d = Daemon::start();
    let out = std::process::Command::new(bin()).arg("--socket").arg(&d.socket).output().unwrap();
    assert!(!out.status.success());
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("another g3d-termd") && err.contains(&format!("pid {}", d.pid())), "{err}");
    // The first still serves.
    let mut c = d.client();
    let _: Empty = c.request(Op::Ping).unwrap();
}

#[test]
fn idle_exit_removes_the_socket() {
    let mut d = Daemon::start_with(&["--idle-exit", "1"]);
    let until = Instant::now() + Duration::from_secs(10);
    let mut child = d.child.take().unwrap();
    loop {
        if let Some(st) = child.try_wait().unwrap() {
            assert!(st.success());
            break;
        }
        assert!(Instant::now() < until, "daemon did not idle-exit");
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(!d.socket.exists());
}

/// A log that can't be written (a full disk, a closed pipe) doesn't stop the daemon from
/// stopping: its idle exit still runs, and logs on the way out.
#[test]
fn an_unwritable_log_does_not_wedge_the_daemon() {
    use std::os::unix::fs::DirBuilderExt;
    let dir = std::path::PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!("ulog{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::DirBuilder::new().recursive(true).mode(0o700).create(&dir).unwrap();
    let socket = dir.join("t.sock");
    let mut child = std::process::Command::new(bin())
        .arg("--socket")
        .arg(&socket)
        .args(["--idle-exit", "1"])
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    drop(child.stderr.take()); // every later log write fails with EPIPE
    let until = Instant::now() + Duration::from_secs(10);
    let status = loop {
        if let Some(st) = child.try_wait().unwrap() {
            break st;
        }
        if Instant::now() >= until {
            let _ = child.kill();
            panic!("the daemon did not idle-exit with its log unwritable");
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    assert!(status.success(), "{status}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn stop_kills_every_terminal_and_exits() {
    let mut d = Daemon::start();
    let mut c = d.client();
    let a = create(&mut c, "a", &["sleep", "100"], 40, 5);
    let b = create(&mut c, "b", &["sh"], 40, 5);
    let _: Empty = c.request(Op::Stop).unwrap();
    let mut child = d.child.take().unwrap();
    let until = Instant::now() + Duration::from_secs(5);
    while child.try_wait().unwrap().is_none() {
        assert!(Instant::now() < until, "daemon did not exit after stop");
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(wait_dead(a.pid, 3) && wait_dead(b.pid, 3));
    assert!(!d.socket.exists());
}

#[test]
fn a_crashed_daemon_takes_its_shells_down() {
    let mut d = Daemon::start();
    let mut c = d.client();
    let a = create(&mut c, "a", &["sh"], 40, 5);
    let b = create(&mut c, "b", &["sleep", "100"], 40, 5);
    let mut child = d.child.take().unwrap();
    child.kill().unwrap(); // SIGKILL: no cleanup runs
    child.wait().unwrap();
    // Every PTY master closed with the process: the kernel hangs up each session.
    assert!(wait_dead(a.pid, 3), "shell survived the daemon");
    assert!(wait_dead(b.pid, 3), "sleep survived the daemon");
}

#[test]
fn flood_in_several_terminals_stays_bounded() {
    let d = Daemon::start();
    let n = 4;
    let mut clients = Vec::new();
    for i in 0..n {
        let mut c = d.client();
        let id = format!("f{i}");
        create(
            &mut c,
            &id,
            &["sh", "-c", "stty -opost; printf READY; read x; seq 1 300000; printf DONE; exec sleep 100"],
            80,
            24,
        );
        let s = c
            .request::<SubscribeReply>(Op::Subscribe(Subscribe {
                id,
                mode: Mode::Raw,
                role: Role::Own,
                history_rows: None,
                flow: None,
                cols: None,
                rows: None,
            }))
            .unwrap();
        let mut seen = Seen::default();
        read_until(&mut c, &mut seen, 10, |s| contains(&s.bytes, b"READY"));
        clients.push((c, s.handle, seen));
    }
    for (c, h, _) in &mut clients {
        c.input(*h, b"\r").unwrap();
    }
    // The brain holds the emulators; the holder holds only fds.
    let pid = d.brain_pid();
    let mut peak_rss_kb = 0u64;
    let handles: Vec<_> = clients
        .into_iter()
        .map(|(mut c, _, mut seen)| {
            std::thread::spawn(move || {
                read_until(&mut c, &mut seen, 120, |s| {
                    contains(&s.output[s.output.len().saturating_sub(16)..], b"DONE")
                });
                seen
            })
        })
        .collect();
    while handles.iter().any(|h| !h.is_finished()) {
        peak_rss_kb = peak_rss_kb.max(rss_kb(pid));
        std::thread::sleep(Duration::from_millis(50));
    }
    for h in handles {
        let seen = h.join().unwrap();
        assert!(seen.gaps.is_empty(), "gaps: {:?}", seen.gaps);
        let text = String::from_utf8_lossy(&seen.output).into_owned();
        let body = &text[text.find("READY").map_or(0, |i| i + 5)..text.rfind("DONE").unwrap()];
        assert_eq!(body.split('\n').filter(|l| !l.is_empty()).count(), 300000);
    }
    eprintln!("flood: daemon peak RSS {} MiB for {n} terminals", peak_rss_kb / 1024);
    assert!(peak_rss_kb < 200 * 1024, "daemon RSS {} KiB is over the 200 MiB ceiling", peak_rss_kb);
}

/// The program rings and retitles without pause; two clients stop reading (one raw, one
/// `mode: "none"`). Events count against a subscriber's queue like output and are dropped
/// with it, so the daemon stays small (and the client that reads keeps its pace: printed,
/// not asserted, as the suite's other floods share the CPU). Each
/// stalled client, once it reads again, gets one `lagged`, then a repaint (raw) or a
/// `size` (none), then the terminal's state.
#[test]
fn stalled_subscribers_do_not_hoard_events() {
    let d = Daemon::start();
    let mut c = d.client();
    create(
        &mut c,
        "t",
        &[
            "sh",
            "-c",
            r#"printf READY; read x; i=0; while :; do i=$((i+1)); printf '\a\a\a\a\a\a\a\a\033]2;t%d\007' $i; done"#,
        ],
        80,
        24,
    );
    let s = c.request::<SubscribeReply>(sub_req("t", Mode::Raw, Role::Own, None, None)).unwrap();
    let mut seen = Seen::default();
    read_until(&mut c, &mut seen, 10, |s| contains(&s.bytes, b"READY"));
    c.input(s.handle, b"\r").unwrap();
    let pid = d.brain_pid();
    // Reads for at least `secs` and `min_bytes` of output, sampling the daemon's memory:
    // (output bytes per second, peak RSS KiB).
    let read_for = |c: &mut Client, secs: f64, min_bytes: u64| {
        let t0 = Instant::now();
        let mut last = t0;
        let (mut bytes, mut peak) = (0u64, rss_kb(pid));
        while t0.elapsed().as_secs_f64() < secs || bytes < min_bytes {
            assert!(t0.elapsed() < Duration::from_secs(90), "the flood made {bytes} B in 90 s");
            let f = c.next_frame().unwrap();
            if f.ty == ty::OUTPUT {
                bytes += f.payload.len() as u64 - 8;
            }
            if last.elapsed() > Duration::from_millis(100) {
                peak = peak.max(rss_kb(pid));
                last = Instant::now();
            }
        }
        (bytes as f64 / t0.elapsed().as_secs_f64(), peak)
    };
    let (alone, base_rss) = read_for(&mut c, 1.5, 0);

    let mut raw = stalled_client(&d);
    let _: SubscribeReply = raw.request(sub_req("t", Mode::Raw, Role::Watch, None, None)).unwrap();
    let mut none = stalled_client(&d);
    let _: SubscribeReply = none.request(sub_req("t", Mode::None, Role::Attach, None, None)).unwrap();
    // 8 MiB of output carries well over 4 MiB of events too: both stalled queues overflow.
    let (stalled, peak) = read_for(&mut c, 6.0, 8 << 20);
    eprintln!(
        "events flood: {:.1} MB/s alone, {:.1} MB/s beside two stalled clients; RSS {} -> peak {} MiB",
        alone / 1e6,
        stalled / 1e6,
        base_rss / 1024,
        peak / 1024
    );
    assert!(peak < base_rss + 48 * 1024, "the daemon grew from {base_rss} KiB to {peak} KiB");

    // The stalled raw client reads again: one lagged, the repaint it names, the state.
    let mut rs = Seen::default();
    read_until(&mut raw, &mut rs, 20, |s| s.trace.iter().skip_while(|t| *t != "lagged").any(|t| t == "title"));
    let p = rs.trace.iter().position(|t| t == "lagged").unwrap();
    let Some(Event::Lagged { dropped, seq }) = rs.events.iter().find(|e| matches!(e, Event::Lagged { .. })).cloned()
    else {
        unreachable!()
    };
    assert!(dropped > 0);
    assert_eq!(
        &rs.trace[p + 1..p + 4],
        [format!("repaint@{seq}"), "modes".into(), "title".into()],
        "{:?}",
        &rs.trace[p..]
    );

    // The `mode: "none"` client: one lagged (no output to drop), its size, the state.
    let mut ns = Seen::default();
    read_until(&mut none, &mut ns, 20, |s| s.trace.iter().skip_while(|t| *t != "lagged").any(|t| t == "title"));
    let p = ns.trace.iter().position(|t| t == "lagged").unwrap();
    assert_eq!(&ns.trace[p + 1..p + 4], ["size", "modes", "title"], "{:?}", &ns.trace[p..]);
    let lag_seq = ns.events.iter().find_map(|e| match e {
        Event::Lagged { dropped: 0, seq } => Some(*seq),
        _ => None,
    });
    let lag_seq = lag_seq.expect("lagged with nothing dropped");
    assert!(ns.events.contains(&Event::Size { cols: 80, rows: 24, seq: lag_seq }));
    let mut k = d.client();
    let _: Empty = k.request(Op::Kill(Kill { id: "t".into(), signal: None })).unwrap();
}

/// An owner that stops reading holds the program back (flow `block`). Taking the terminal
/// demotes it to a lossy `attach`, so the program runs again for the taker.
#[test]
fn taking_from_a_wedged_owner_frees_the_terminal() {
    let d = Daemon::start();
    let mut a = stalled_client(&d);
    create(&mut a, "t", &["yes"], 80, 24);
    let _: SubscribeReply = a.request(sub_req("t", Mode::Raw, Role::Own, None, None)).unwrap();
    let mut l = d.client();
    let mut seq_now = || l.request::<ListReply>(Op::List).unwrap().terminals[0].seq;
    let until = Instant::now() + Duration::from_secs(10);
    let frozen = loop {
        let s0 = seq_now();
        std::thread::sleep(Duration::from_millis(300));
        let s1 = seq_now();
        if s1 == s0 && s1 > 0 {
            break s1;
        }
        assert!(Instant::now() < until, "the wedged owner never held the program back");
    };

    let mut b = d.client();
    let sb: SubscribeReply = b.request(sub_req("t", Mode::Raw, Role::Attach, None, None)).unwrap();
    let r: TakeReply = b.request(Op::Take(Take { handle: sb.handle, cols: Some(100), rows: Some(30) })).unwrap();
    assert_eq!(r.role, Role::Own);
    let mut seen = Seen::default();
    read_until(&mut b, &mut seen, 10, |s| s.output.len() > 4 << 20);
    assert!(seen.gaps.is_empty(), "the taker owns with flow block: no gaps {:?}", seen.gaps);
    // `list` says so too, once it has caught up: a terminal's listed seq is published a moment
    // after a chunk has gone to its subscribers, so a `list` asked just as the taker's stream
    // crossed the mark can read one chunk short of it (it did, once, on a busy machine).
    let until = Instant::now() + Duration::from_secs(5);
    loop {
        let after = seq_now();
        if after > frozen + (4 << 20) {
            break;
        }
        assert!(Instant::now() < until, "the program stayed frozen at {frozen} (now {after})");
        std::thread::sleep(Duration::from_millis(5));
    }
    let l2: ListReply = l.request(Op::List).unwrap();
    assert_eq!(l2.terminals[0].subscribers, SubscriberCounts { own: 1, attach: 1, watch: 0 });
}

/// `modes` is sent when a mode changes and, for a late subscriber, right after it joins,
/// with the title: a client that runs no emulator knows whether the program wants the
/// wheel (PROTOCOL.md, `view`).
#[test]
fn a_new_subscriber_learns_the_terminals_state() {
    let d = Daemon::start();
    let mut c = d.client();
    create(
        &mut c,
        "t",
        &[
            "sh",
            "-c",
            r#"printf '\033]2;state title\007\033[?1049h\033[?1002h\033[?1006h\033[?2004hREADY'; exec sleep 100"#,
        ],
        40,
        10,
    );
    let until = Instant::now() + Duration::from_secs(10);
    while c.request::<ListReply>(Op::List).unwrap().terminals[0].title != "state title" {
        assert!(Instant::now() < until, "the title never arrived");
        std::thread::sleep(Duration::from_millis(20));
    }
    let want =
        Modes { alt: true, mouse: true, mouse_sgr: true, bracketed_paste: true, app_cursor: false, focus: false };
    for (mode, first) in [(Mode::Raw, Some("repaint@")), (Mode::None, None)] {
        let mut s = d.client();
        let _: SubscribeReply = s.request(sub_req("t", mode, Role::Watch, None, None)).unwrap();
        let mut seen = Seen::default();
        read_until(&mut s, &mut seen, 5, |s| s.events.len() >= 2);
        let rest = match first {
            Some(p) => {
                assert!(seen.trace[0].starts_with(p), "{mode:?}: {:?}", seen.trace);
                &seen.trace[1..]
            }
            None => &seen.trace[..],
        };
        assert_eq!(&rest[..2], ["modes", "title"], "{mode:?}: {:?}", seen.trace);
        assert_eq!(seen.events[0], Event::Modes(want), "{mode:?}");
        assert_eq!(seen.events[1], Event::Title { title: "state title".into() });
    }
}

/// A daemonized namespace's log rotates at --log-max-bytes: the holder moves it to `.1`, and the
/// brain, which shares the file, follows it to the new one.
#[test]
fn a_daemonized_log_rotates_and_the_brain_follows() {
    use std::os::unix::fs::DirBuilderExt;
    let dir = std::path::PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!("rot-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::DirBuilder::new().recursive(true).mode(0o700).create(&dir).unwrap();
    let (socket, log) = (dir.join("termd-rot.sock"), dir.join("termd-rot.log"));
    // Stops the namespace however the test ends: `stop`, else SIGKILL to the holder by its lock.
    struct Guard(std::path::PathBuf, std::path::PathBuf);
    impl Drop for Guard {
        fn drop(&mut self) {
            if let Ok(mut c) = Client::connect(&self.0, "test") {
                let _ = c.request::<Empty>(Op::Stop);
            }
            let lock = std::fs::read_to_string(format!("{}.lock", self.0.display())).unwrap_or_default();
            if let Ok(pid) = lock.trim().parse::<i32>() {
                std::thread::sleep(Duration::from_millis(500));
                if ps_field(pid as u32, "command").is_some_and(|c| c.contains("g3d-termd")) {
                    unsafe { libc::kill(pid, libc::SIGKILL) };
                }
            }
            if !std::thread::panicking() {
                let _ = std::fs::remove_dir_all(&self.1);
            }
        }
    }
    let st = std::process::Command::new(bin())
        .args(["--ns", "rot", "--daemon", "--idle-exit", "0", "--env-source", "daemon", "--log-max-bytes", "4096"])
        .args(["--brain-watchdog", "1"])
        .env("G3D_TERMD_DIR", &dir)
        .status()
        .unwrap();
    assert!(st.success());
    let _g = Guard(socket.clone(), dir.clone());
    let until = Instant::now() + Duration::from_secs(5);
    while std::os::unix::net::UnixStream::connect(&socket).is_err() {
        assert!(Instant::now() < until, "the daemon did not come up");
        std::thread::sleep(Duration::from_millis(10));
    }
    let mut c = Client::connect(&socket, "test").unwrap();
    let old = dir.join("termd-rot.log.1");
    let until = Instant::now() + Duration::from_secs(20);
    let mut n = 0;
    while !old.exists() {
        assert!(Instant::now() < until, "the log never rotated: {}", std::fs::read_to_string(&log).unwrap_or_default());
        create(&mut c, &format!("t{n}"), &["true"], 20, 5);
        n += 1;
        std::thread::sleep(Duration::from_millis(20));
    }
    // The brain's next line lands in the new file, after the holder's note.
    create(&mut c, "after", &["true"], 20, 5);
    let until = Instant::now() + Duration::from_secs(10);
    loop {
        let now = std::fs::read_to_string(&log).unwrap_or_default();
        if now.contains("terminal after (handle") {
            assert!(now.contains("log rotated at 4096 bytes"), "{now}");
            assert!(std::fs::metadata(&old).unwrap().len() >= 4096);
            break;
        }
        assert!(Instant::now() < until, "the brain did not follow the rotated log: {now}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn plain_unwrapped(t: &libghostty_vt::Terminal) -> String {
    use libghostty_vt::fmt::{Extras, Format, Formatter};
    use libghostty_vt::point::{Coordinate, Point};
    use libghostty_vt::selection::Selection;
    let mut f = Formatter::new(t).unwrap();
    f.set_format(Format::Plain).unwrap().set_extras(Extras::NONE).unwrap().set_trim(true).unwrap();
    f.set_unwrap(true).unwrap();
    let (c, r) = (t.cols().unwrap(), t.rows().unwrap() as u32);
    let a = t.grid_ref(Point::Active(Coordinate { x: 0, y: 0 })).unwrap();
    let b = t.grid_ref(Point::Active(Coordinate { x: c - 1, y: r - 1 })).unwrap();
    let sel = Selection::new(a, b, false);
    unsafe { f.set_selection(Some(&sel)).unwrap() };
    String::from_utf8_lossy(&f.format_alloc(None).unwrap()).into_owned()
}

/// T1: A mid-session `REPAINT` must preserve soft-wrap metadata (`row.wrap`), not turn wrapped
/// rows into hard `\r\n` line breaks — both for unwrapped logical-line text extraction and for
/// subsequent resize reflow on the viewer.
#[test]
fn repaint_preserves_soft_wraps_and_reflows_identically() {
    let d = Daemon::start();
    let mut c = d.client();
    // 60-col terminal:
    // - 95-char styled ASCII line soft-wrapping across 2 rows;
    // - 59-char prefix + wide CJK ("漢語tail") triggering a col-59 spacer-head soft wrap;
    // - explicit hard newline + READY.
    let script = format!(
        "stty -opost; printf '\\033[32m{}\\033[0m\\r\\n{}漢語tail\\r\\nHARD\\r\\nREADY'; exec sleep 100",
        "a".repeat(55) + &"b".repeat(40),
        "x".repeat(59),
    );
    create(&mut c, "t", &["sh", "-c", &script], 60, 12);
    let _early = subscribe(&mut c, "t", Role::Attach, None);
    let mut truth = Seen::default();
    read_until(&mut c, &mut truth, 10, |s| contains(&s.bytes, b"READY"));

    let mut late_c = d.client();
    let _late = subscribe(&mut late_c, "t", Role::Watch, None);
    let mut seen = Seen::default();
    read_until(&mut late_c, &mut seen, 10, |s| !s.repaints.is_empty());

    let mut a = viewer(60, 12, &truth.bytes);
    let mut b = viewer(60, 12, &seen.bytes);
    assert_eq!(plain(&a), plain(&b), "60x12 visual rows differ");
    assert_eq!(plain_unwrapped(&a), plain_unwrapped(&b), "REPAINT turned soft-wrapped rows into hard line breaks");

    // Reflow both viewers to 110x12 without server assistance: both must unwrap onto single rows.
    a.resize(110, 12, 0, 0).unwrap();
    b.resize(110, 12, 0, 0).unwrap();
    assert_eq!(plain(&a), plain(&b), "reflow after REPAINT diverged from live viewer");
}

/// T2: When a primary-screen resize grows width or height with non-empty daemon scrollback,
/// `termd` pulls scrolled-off history rows back onto the active grid. A raw viewer with
/// `scrollback = 0` cannot synthesize those rows on its own, so `termd` must follow `EVENT size`
/// with a live `REPAINT` at that `seq`.
#[test]
fn resize_pulling_scrollback_onto_screen_repaints_zero_scrollback_viewer() {
    let d = Daemon::start();
    let mut c = d.client();
    create(
        &mut c,
        "t",
        &[
            "sh",
            "-c",
            "stty -opost; i=0; while [ $i -lt 15 ]; do printf 'R%02d\\r\\n' $i; i=$((i+1)); done; printf READY; exec sleep 100",
        ],
        40,
        6,
    );
    let s = c.request::<SubscribeReply>(sub_req("t", Mode::Raw, Role::Own, None, None)).unwrap();

    // Drive a zero-scrollback viewer (matching the wall's viewer contract) in exact wire order.
    let mut v = libghostty_vt::Terminal::new(40, 6).unwrap();
    v.set_scrollback_max_bytes(Some(0)).unwrap();

    let mut seen = Seen::default();
    let until = Instant::now() + Duration::from_secs(10);
    while !contains(&seen.bytes, b"READY") {
        assert!(Instant::now() < until, "timed out waiting for READY");
        let f = c.next_frame().unwrap();
        match f.ty {
            ty::OUTPUT => {
                let (_, bytes) = frame::parse_output(&f.payload).unwrap();
                v.vt_write(bytes);
            }
            ty::REPAINT => {
                let (_, vt) = frame::parse_repaint(&f.payload).unwrap();
                v.vt_write(vt);
            }
            _ => {}
        }
        seen.take(&f);
    }

    let repaints_before = seen.repaints.len();
    let _: Empty = c.request(Op::Resize(Resize { handle: s.handle, cols: 60, rows: 12 })).unwrap();

    // Read until the post-resize repaint arrives (or time out briefly if missing).
    let resize_deadline = Instant::now() + Duration::from_secs(2);
    while seen.repaints.len() <= repaints_before && Instant::now() < resize_deadline {
        c.set_read_timeout(Some(Duration::from_millis(200))).unwrap();
        let Ok(f) = c.next_frame() else { break };
        match f.ty {
            ty::OUTPUT => {
                let (_, bytes) = frame::parse_output(&f.payload).unwrap();
                v.vt_write(bytes);
            }
            ty::REPAINT => {
                let (head, vt) = frame::parse_repaint(&f.payload).unwrap();
                v.resize(head.cols, head.rows, 0, 0).unwrap();
                v.vt_write(vt);
            }
            ty::EVENT => {
                if let Ok(Event::Size { cols, rows, .. }) = serde_json::from_slice::<Event>(&f.payload) {
                    v.resize(cols, rows, 0, 0).unwrap();
                }
            }
            _ => {}
        }
        seen.take(&f);
    }
    c.set_read_timeout(Some(Duration::from_secs(20))).unwrap();

    let cap: CaptureReply =
        c.request(Op::Capture(Capture { id: "t".into(), format: None, history_rows: None, unwrap: None })).unwrap();
    let want_lines: Vec<&str> = cap.text.lines().map(str::trim_end).collect();
    let got_text = plain(&v);
    let got_lines: Vec<&str> = got_text.lines().map(str::trim_end).collect();
    assert!(
        seen.repaints.len() > repaints_before,
        "expected a live REPAINT after primary-screen resize with scrollback; trace={:?}",
        seen.trace
    );
    assert_eq!(got_lines, want_lines, "zero-scrollback viewer diverged after resize");
}

/// A `capture` reply fits `max_frame` as it goes on the wire, or the request is refused
/// (`too_large`) and the connection stays. The text travels as JSON, where each ESC of a styled
/// capture is six bytes: a capture under the limit as text can be over it as a frame, and a
/// client that gets such a frame must close the connection, every subscription with it.
#[test]
fn a_capture_too_large_as_json_is_refused_and_the_connection_stays() {
    const LINES: u32 = 19_000;
    let d = Daemon::start();
    let mut c = d.client();
    // Every other cell bold, so the styled text is mostly escapes: 100 columns a line.
    let script = format!(
        r#"l=$(printf '\033[1mA\033[0mB%.0s' $(seq 50)); yes "$l" | head -n {LINES}; printf DONE; exec sleep 100"#
    );
    let _: CreateReply = c
        .request(Op::Create(Create {
            id: "big".into(),
            argv: Some(vec!["sh".into(), "-c".into(), script]),
            cols: 100,
            rows: 24,
            scrollback_bytes: Some(48 << 20),
            ..Default::default()
        }))
        .unwrap();
    let capture = |c: &mut Client, format, history_rows| {
        c.request::<CaptureReply>(Op::Capture(Capture {
            id: "big".into(),
            format: Some(format),
            history_rows: Some(history_rows),
            unwrap: None,
        }))
    };
    let until = Instant::now() + Duration::from_secs(120);
    while !capture(&mut c, CaptureFormat::Plain, 0).unwrap().text.contains("DONE") {
        assert!(Instant::now() < until, "the program never finished printing");
        std::thread::sleep(Duration::from_millis(100));
    }

    // What a row costs as text and as JSON, from a capture that fits.
    let max = c.welcome.max_frame as usize;
    let sample = capture(&mut c, CaptureFormat::Vt, 1000 - 24).unwrap();
    assert_eq!(sample.rows, 1000);
    let (text_row, json_row) = (sample.text.len() / 1000, frame::json_len(&sample) / 1000);
    assert!(json_row > text_row * 3 / 2, "a styled row grows as JSON: {text_row} B of text, {json_row} B as JSON");

    // Enough rows that the reply is over max_frame while its text is well under it.
    let over = (max / json_row + 500) as u32;
    assert!(over < LINES - 24, "the terminal holds {LINES} lines; the test needs {over}");
    assert!((over as usize + 24) * (text_row + 1) < max - (1 << 20), "the text itself must be under max_frame");
    let err = capture(&mut c, CaptureFormat::Vt, over).expect_err("a reply over max_frame was sent");
    assert_eq!(err.code(), Some(code::TOO_LARGE), "{err}");
    // The connection is still the client's, and a capture that fits arrives whole.
    let _: Empty = c.request(Op::Ping).unwrap();
    let under = (max / json_row - 500) as u32;
    let fits = capture(&mut c, CaptureFormat::Vt, under).unwrap();
    assert_eq!(fits.rows, u64::from(under) + 24);
    assert!(frame::json_len(&fits) <= max - 64, "{} B", frame::json_len(&fits));
    assert!(frame::json_len(&fits) > max * 9 / 10, "the capture that fits is near the limit");
}

/// A resize the emulator can't make is an error to whoever asked, and changes nothing: not the
/// size, not the PTY's, not who owns the terminal, and no `size` event goes out. libghostty
/// refuses no size a request may ask for except by running out of memory, so a test hook's size
/// stands in for that (`TEST_RESIZE_FAILS` in owner.rs).
#[cfg(feature = "test-hooks")]
#[test]
fn a_resize_the_emulator_refuses_is_an_error_and_changes_nothing() {
    const REFUSED: (u16, u16) = (4093, 4091);
    let d = Daemon::start();
    let mut a = d.client();
    create(&mut a, "t", &["sh", "-c", "printf READY; exec sleep 100"], 80, 24);
    let sa: SubscribeReply = a.request(sub_req("t", Mode::Raw, Role::Own, None, None)).unwrap();
    let mut seen = Seen::default();
    read_until(&mut a, &mut seen, 10, |s| contains(&s.bytes, b"READY"));
    let size = |c: &mut Client| {
        let l: ListReply = c.request(Op::List).unwrap();
        let t = &l.terminals[0];
        (t.cols, t.rows, t.subscribers)
    };
    let still = (80, 24, SubscriberCounts { own: 1, attach: 1, watch: 0 });

    // `resize`, from the owner.
    let mut b = d.client();
    let sb = subscribe(&mut b, "t", Role::Attach, None);
    let err = a
        .request::<Empty>(Op::Resize(Resize { handle: sa.handle, cols: REFUSED.0, rows: REFUSED.1 }))
        .expect_err("a resize the emulator refused was answered ok");
    assert_eq!(err.code(), Some(code::TOO_LARGE), "{err}");
    assert!(err.to_string().contains("4093x4091") && err.to_string().contains("still 80x24"), "{err}");
    assert_eq!(size(&mut a), still);

    // `take` with that size: the owner stays the owner.
    let err = b
        .request::<TakeReply>(Op::Take(Take { handle: sb.handle, cols: Some(REFUSED.0), rows: Some(REFUSED.1) }))
        .expect_err("a take whose resize the emulator refused was answered ok");
    assert_eq!(err.code(), Some(code::TOO_LARGE), "{err}");
    assert_eq!(size(&mut a), still);

    // `subscribe` as `own` with that size: no subscription, and the owner stays the owner.
    let mut c = d.client();
    let err = c
        .request::<SubscribeReply>(sub_req("t", Mode::Raw, Role::Own, None, Some(REFUSED)))
        .expect_err("a subscribe whose resize the emulator refused was answered ok");
    assert_eq!(err.code(), Some(code::TOO_LARGE), "{err}");
    assert_eq!(size(&mut a), still);

    // The owner still owns: its next resize works, and it is the first `size` anyone hears.
    let _: Empty = a.request(Op::Resize(Resize { handle: sa.handle, cols: 90, rows: 20 })).unwrap();
    for (who, c) in [("the owner", &mut a), ("the attached client", &mut b)] {
        let mut seen = Seen::default();
        read_until(c, &mut seen, 10, |s| s.events.iter().any(|e| matches!(e, Event::Size { .. })));
        let sizes: Vec<&Event> = seen.events.iter().filter(|e| matches!(e, Event::Size { .. })).collect();
        assert!(matches!(sizes[0], Event::Size { cols: 90, rows: 20, .. }), "{who} heard {sizes:?}");
        assert!(!seen.events.iter().any(|e| matches!(e, Event::Role { .. })), "{who} heard a role change");
    }
    assert_eq!(size(&mut a), (90, 20, SubscriberCounts { own: 1, attach: 1, watch: 0 }));
}

/// The starter's soft open-file limit doesn't cap a namespace's terminals. Each terminal costs
/// the holder and the brain a few descriptors (the PTY master, its saved screens, the owner's
/// wake), and a shell's soft limit is small where its hard limit is not (256 on macOS, 1024 on
/// Linux): both processes raise their own soft limit at start and say so in the log, and a
/// program still starts with the limit the daemon was started with.
#[test]
fn a_low_open_file_limit_at_start_does_not_cap_the_terminals() {
    use std::os::unix::process::CommandExt;
    const SOFT: libc::rlim_t = 64;
    const TERMINALS: usize = 60;
    let d = Daemon::start_cmd(&["--idle-exit", "0", "--snapshot-interval-ms", "200"], |cmd, _| {
        // SAFETY: getrlimit and setrlimit between fork and exec.
        unsafe {
            cmd.pre_exec(|| {
                let mut rl: libc::rlimit = std::mem::zeroed();
                libc::getrlimit(libc::RLIMIT_NOFILE, &mut rl);
                rl.rlim_cur = SOFT;
                libc::setrlimit(libc::RLIMIT_NOFILE, &rl);
                Ok(())
            });
        }
    });
    let mut c = d.client();
    // Each prints (so each has a screen to save, which the holder keeps), then says its own limit.
    for i in 0..TERMINALS {
        let id = format!("t{i}");
        let r = c.request::<CreateReply>(Op::Create(Create {
            id: id.clone(),
            argv: Some(["sh", "-c", "printf 'LIMIT<%s>' \"$(ulimit -n)\"; exec sleep 100"].map(String::from).to_vec()),
            cols: 40,
            rows: 5,
            ..Default::default()
        }));
        if let Err(e) = r {
            panic!("terminal {i} of {TERMINALS} under a soft limit of {SOFT}: {e}\n{}", d.log());
        }
    }
    let mut subs = Vec::new();
    for i in 0..TERMINALS {
        subs.push(d.client());
        let _ = subscribe(subs.last_mut().unwrap(), &format!("t{i}"), Role::Attach, None);
    }
    // Every one runs, saved its screen, and got the starter's limit back.
    let until = Instant::now() + Duration::from_secs(30);
    loop {
        let st = c.request::<StatusReply>(Op::Status).unwrap().status;
        assert_eq!(st.terminals.len(), TERMINALS, "{}", d.log());
        if st.terminals.iter().all(|t| t.saved_seq.is_some_and(|s| s == t.seq && s > 0)) {
            break;
        }
        assert!(Instant::now() < until, "not every terminal saved its screen\n{}", d.log());
        std::thread::sleep(Duration::from_millis(100));
    }
    for i in [0, TERMINALS - 1] {
        let cap: CaptureReply = c
            .request(Op::Capture(Capture { id: format!("t{i}"), format: None, history_rows: None, unwrap: None }))
            .unwrap();
        assert!(cap.text.contains(&format!("LIMIT<{SOFT}>")), "t{i} printed {:?}", cap.text);
    }
    let log = d.log();
    for who in ["holder", "brain"] {
        let said = log.lines().find(|l| l.contains(who) && l.contains("open files"));
        let said = said.unwrap_or_else(|| panic!("the {who} did not log its open-file limit:\n{log}"));
        assert!(said.contains(&format!("soft limit {SOFT} raised to")), "{said}");
    }
    assert!(!log.contains("Too many open files"), "{log}");
}

/// A `create` that fails in the brain after the holder has started its program ends that
/// program. Left held with no owner thread it ran on in no list, kept its PTY, and came back as
/// a terminal nobody had created when the next brain started. A test hook's id stands in for a
/// brain that can't make the owner thread (no descriptor for its wake, no thread to be had).
#[cfg(feature = "test-hooks")]
#[test]
fn a_create_that_fails_after_its_program_started_leaves_no_program() {
    let d = Daemon::start();
    let mut c = d.client();
    // The holder's children: its brain, and every terminal's program.
    let children = |holder: u32| -> Vec<String> {
        let out = std::process::Command::new("pgrep").args(["-P", &holder.to_string()]).output().expect("run pgrep");
        String::from_utf8_lossy(&out.stdout).lines().map(str::to_owned).collect()
    };
    let kept = create(&mut c, "kept", &["sleep", "100"], 80, 24);
    assert_eq!(children(d.pid()).len(), 2, "the brain and one program");

    let req = Op::Create(Create {
        id: "g3d-termd-test-no-owner".into(),
        argv: Some(vec!["sleep".into(), "100".into()]),
        cols: 80,
        rows: 24,
        ..Default::default()
    });
    let err = c.request::<CreateReply>(req).expect_err("a terminal with no owner thread was created");
    assert_eq!(err.code(), Some(code::SPAWN_FAILED), "{err}");
    assert!(err.to_string().contains("its program was hung up"), "{err}");

    // Its program is gone, the other terminal's is not, and only that one is a terminal.
    let until = Instant::now() + Duration::from_secs(5);
    while children(d.pid()).len() != 2 {
        assert!(Instant::now() < until, "the failed create's program still runs: {:?}\n{}", children(d.pid()), d.log());
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(children(d.pid()).contains(&kept.pid.to_string()));
    let l: ListReply = c.request(Op::List).unwrap();
    assert_eq!(l.terminals.iter().map(|t| t.id.as_str()).collect::<Vec<_>>(), ["kept"]);
    // And the brain that follows this one finds only that terminal to restore.
    let instance = c.welcome.instance.clone().unwrap();
    unsafe { libc::kill(d.brain_pid() as i32, libc::SIGKILL) };
    let mut c = d.reconnect(&instance);
    let l: ListReply = c.request(Op::List).unwrap();
    assert_eq!(l.terminals.iter().map(|t| t.id.as_str()).collect::<Vec<_>>(), ["kept"]);
    assert!(d.log().contains("1 terminal(s) to restore"), "{}", d.log());
}

/// `resize`'s frames, in the order PROTOCOL.md gives them: every subscriber, the owner too, gets
/// the `size` event (and, when the resize pulled scrollback onto the screen, the repaint at its
/// `seq`) before the owner gets its `REPLY`. `take` answers first
/// (`take_moves_ownership_and_demotes_the_old_owner`).
#[test]
fn a_resize_is_in_the_owners_stream_before_its_reply() {
    let d = Daemon::start();
    let mut c = d.client();
    let script = "i=0; while [ $i -lt 15 ]; do echo line $i; i=$((i+1)); done; printf READY; exec sleep 100";
    create(&mut c, "t", &["sh", "-c", script], 40, 6);
    let s: SubscribeReply = c.request(sub_req("t", Mode::Raw, Role::Own, None, None)).unwrap();
    let mut seen = Seen::default();
    read_until(&mut c, &mut seen, 10, |s| contains(&s.bytes, b"READY"));
    let req = c.send_request(Op::Resize(Resize { handle: s.handle, cols: 60, rows: 12 })).unwrap();
    let mut order = Vec::new();
    let mut size_seq = None;
    while !order.contains(&"reply") {
        let f = c.next_frame().unwrap();
        match f.ty {
            ty::REPLY => {
                let h: ReplyHead = serde_json::from_slice(&f.payload).unwrap();
                assert!(h.req == req && h.ok, "{h:?}");
                order.push("reply");
            }
            ty::EVENT => {
                if let Event::Size { cols: 60, rows: 12, seq } = serde_json::from_slice(&f.payload).unwrap() {
                    size_seq = Some(seq);
                    order.push("size");
                }
            }
            ty::REPAINT => {
                let (head, _) = frame::parse_repaint(&f.payload).unwrap();
                assert_eq!((head.cols, head.rows), (60, 12));
                assert_eq!(Some(head.seq), size_seq, "the repaint is at the size's seq");
                order.push("repaint");
            }
            _ => {}
        }
    }
    assert_eq!(order, ["size", "repaint", "reply"]);
}

/// Events are for whoever is subscribed when they happen: a bell rung before the first
/// subscriber is heard by nobody and is not kept for it (PROTOCOL.md, "Events"), where the
/// terminal's state (`modes`) is told to every new subscriber. The one after it is heard.
#[test]
fn a_bell_before_the_first_subscriber_is_not_kept_for_it() {
    let d = Daemon::start();
    let mut c = d.client();
    create(&mut c, "t", &["sh", "-c", r"printf '\a\aRUNG'; read x; printf '\aAGAIN'; exec sleep 100"], 40, 5);
    // The first bells are rung, and parsed, before anyone subscribes.
    let until = Instant::now() + Duration::from_secs(10);
    loop {
        let cap: CaptureReply =
            c.request(Op::Capture(Capture { id: "t".into(), format: None, history_rows: None, unwrap: None })).unwrap();
        if cap.text.contains("RUNG") {
            break;
        }
        assert!(Instant::now() < until, "the program never rang: {:?}", cap.text);
        std::thread::sleep(Duration::from_millis(20));
    }
    let s = subscribe(&mut c, "t", Role::Attach, None);
    let mut seen = Seen::default();
    read_until(&mut c, &mut seen, 10, |s| s.trace.iter().any(|t| t == "modes"));
    c.input(s.handle, b"\r").unwrap();
    read_until(&mut c, &mut seen, 10, |s| contains(&s.output, b"AGAIN") && s.events.contains(&Event::Bell));
    let bells = seen.events.iter().filter(|e| **e == Event::Bell).count();
    assert_eq!(bells, 1, "only the bell rung while subscribed: {:?}", seen.trace);
    let at = |what: &str| seen.trace.iter().position(|t| t == what).unwrap();
    assert!(at("modes") < at("bell"), "the state came first, the bell when it rang: {:?}", seen.trace);
}

/// Input termd refuses (`input_full`: the program isn't reading and its input buffer is full)
/// never reaches the program, so it is no part of the terminal's input rate. An `INPUT` is
/// refused with an `error` event, a `key` in its reply.
#[test]
fn input_refused_as_input_full_is_not_counted_in_in_bps() {
    const BUFFER: u64 = 4096;
    let d = Daemon::start_with(&["--idle-exit", "0", "--input-buffer", &BUFFER.to_string()]);
    let mut c = d.client();
    // Raw mode and never reading: the tty's own queue fills, then termd's buffer.
    create(&mut c, "deaf", &["sh", "-c", "stty raw -echo; printf READY; exec sleep 100"], 80, 24);
    let s = subscribe(&mut c, "deaf", Role::Attach, None);
    let mut seen = Seen::default();
    read_until(&mut c, &mut seen, 10, |s| contains(&s.output, b"READY"));
    // The rate is bytes over a window that opens at the terminal's start. Once that is more than
    // a second ago, a rate (bytes a second) can't be more than the bytes taken.
    std::thread::sleep(Duration::from_millis(1200));

    // The `input_full` refusals since the last look. The owner thread answers a capture after
    // every INPUT sent before it, so their `error` events are in by its reply.
    let refusals = |c: &mut Client| -> usize {
        let _: CaptureReply = c
            .request(Op::Capture(Capture { id: "deaf".into(), format: None, history_rows: None, unwrap: None }))
            .unwrap();
        let full = |f: &g3d_wire::Frame| {
            f.ty == ty::EVENT
                && matches!(serde_json::from_slice::<Event>(&f.payload), Ok(Event::Error { code, .. }) if code == code::INPUT_FULL)
        };
        c.take_backlog().iter().filter(|f| full(f)).count()
    };
    let deaf = |c: &mut Client| {
        let st = c.request::<StatusReply>(Op::Status).unwrap().status;
        st.terminals.into_iter().find(|t| t.id == "deaf").expect("the terminal is in the status document")
    };

    // Fill it to the byte: a KiB at a time until one is refused, then a byte at a time.
    let kib = [b'x'; 1024];
    let mut taken = 0u64;
    for piece in [&kib[..], &kib[..1]] {
        loop {
            c.input(s.handle, piece).unwrap();
            if refusals(&mut c) == 1 {
                break;
            }
            taken += piece.len() as u64;
            assert!(taken < 1 << 20, "a program that reads nothing took 1 MiB of input");
        }
    }
    assert_eq!(deaf(&mut c).input_queued, BUFFER, "termd's input buffer is full");
    assert!(taken >= BUFFER, "{taken} B taken");

    // Refused from here on: a key in its reply, 2,000 INPUTs of a KiB each by an event.
    let key =
        Op::Key(Key { handle: s.handle, code: "KeyZ".into(), key: "z".into(), text: "z".into(), ..Default::default() });
    let err = c.request::<WrittenReply>(key).expect_err("a key into a full input buffer was taken");
    assert_eq!(err.code(), Some(code::INPUT_FULL), "{err}");
    for _ in 0..2000 {
        c.input(s.handle, &kib).unwrap();
    }
    assert_eq!(refusals(&mut c), 2000, "every INPUT into the full buffer is refused, each with its event");

    // 2 MB refused against a few KiB taken: counted, they would be hundreds of KB a second.
    let until = Instant::now() + Duration::from_secs(10);
    let mut t = deaf(&mut c);
    while t.in_bps == 0 {
        assert!(Instant::now() < until, "the input never showed in the terminal's rate: {t:?}");
        std::thread::sleep(Duration::from_millis(20));
        t = deaf(&mut c);
    }
    assert!(
        t.in_bps <= taken,
        "in_bps is {}: more than the {taken} B the terminal took (refused input counted)",
        t.in_bps
    );
    assert_eq!(t.input_queued, BUFFER);
}

/// A `take` that sets a size reads what the program wrote before it first, also when the owner it
/// takes from was holding the terminal back: bytes waiting in the PTY were written at the old
/// size, and the `size` event's `seq` is where the new size begins (PROTOCOL.md, `resize`).
#[test]
fn a_take_with_a_size_from_a_wedged_owner_reads_the_old_sizes_bytes_first() {
    // A low high mark, so a slow program is held back soon.
    let d = Daemon::start_with(&["--idle-exit", "0", "--block-high", "8192", "--block-low", "1024"]);
    let mut a = stalled_client(&d);
    // Each line says the size the shell believes, which it reads again only at SIGWINCH; about a
    // hundred bytes a line, a few hundred lines a second.
    let script = r#"pad=$(printf '%090d' 0); size=$(stty size); trap 'size=$(stty size)' WINCH
        while :; do echo "SIZE[$size]$pad"; sleep 0.003; done"#;
    create(&mut a, "t", &["sh", "-c", script], 80, 24);
    let _: SubscribeReply = a.request(sub_req("t", Mode::Raw, Role::Own, None, None)).unwrap();
    // The owner reads nothing: termd stops reading the PTY, which fills, and the program blocks.
    let mut l = d.client();
    let mut seq_now = || l.request::<ListReply>(Op::List).unwrap().terminals[0].seq;
    let until = Instant::now() + Duration::from_secs(30);
    loop {
        let s0 = seq_now();
        std::thread::sleep(Duration::from_millis(500));
        if seq_now() == s0 && s0 > 8192 {
            break;
        }
        assert!(Instant::now() < until, "the wedged owner never held the program back");
    }

    let mut b = d.client();
    let sb: SubscribeReply = b.request(sub_req("t", Mode::Raw, Role::Attach, None, None)).unwrap();
    let _: TakeReply = b.request(Op::Take(Take { handle: sb.handle, cols: Some(100), rows: Some(30) })).unwrap();
    let mut seen = Seen::default();
    for f in b.take_backlog() {
        seen.take(&f);
    }
    read_until(&mut b, &mut seen, 20, |s| contains(&s.output, b"SIZE[30 100]"));
    assert!(seen.gaps.is_empty(), "{:?}", seen.gaps);
    let size_seq = seen
        .events
        .iter()
        .find_map(|e| if let Event::Size { cols: 100, rows: 30, seq } = e { Some(*seq) } else { None })
        .expect("a size event");
    // The taker's OUTPUT began at its subscribe's seq: what it got from the size's seq on.
    let after = &seen.output[(size_seq - sb.seq) as usize..];
    let new_at = after.windows(12).position(|w| w == b"SIZE[30 100]").expect("the new size's lines");
    let old = after[..new_at].windows(11).filter(|w| *w == b"SIZE[24 80]").count();
    assert!(
        old <= 2,
        "{old} lines written at 24x80 came after the size event (seq {size_seq}); the line in flight is all there may be"
    );
    assert!(size_seq > sb.seq, "the PTY held old-size lines to read before the resize");
}

/// A namespace that leaves on purpose says so to every connection (protocol 1.6): `ERROR`
/// `exiting`, after whatever was already on its way (a subscriber's `exit` and `closed`), where a
/// bare close read like a crash. A status follower hears it in its last document instead. `stop`
/// and the holder's `SIGTERM` both, and each says which it was: `daemon.exit_reason` in the
/// follower's document, the same word in the `ERROR`'s message.
#[test]
fn a_namespace_that_leaves_tells_every_connection_it_is_exiting() {
    // How a connection ended: the frames it got on the way, then the error that closed it.
    fn end_of(c: &mut Client) -> (Seen, g3d::client::ClientError) {
        let mut seen = Seen::default();
        loop {
            match c.next_frame() {
                Ok(f) => seen.take(&f),
                Err(e) => return (seen, e),
            }
        }
    }
    for (how, reason) in [("stop", exit_reason::STOP), ("SIGTERM", exit_reason::SIGTERM)] {
        let mut d = Daemon::start();
        let mut idle = d.client();
        let mut sub = d.client();
        create(&mut sub, "t", &["sleep", "100"], 40, 5);
        subscribe(&mut sub, "t", Role::Attach, None);
        let mut follower = d.client();
        let _: StatusFollowReply = follower.request(Op::StatusFollow(StatusFollow { interval_ms: None })).unwrap();
        // Its first document, before anything leaves: no reason in it.
        let first = loop {
            let f = follower.next_frame().unwrap();
            if f.ty == ty::EVENT
                && f.stream == 0
                && let Ok(Event::Status(doc)) = serde_json::from_slice::<Event>(&f.payload)
            {
                break doc;
            }
        };
        assert!(!first.daemon.exiting && first.daemon.exit_reason.is_none(), "{how}: {:?}", first.daemon.exit_reason);
        let mut asker = d.client();
        if how == "stop" {
            let _: Empty = asker.request(Op::Stop).unwrap();
        } else {
            unsafe { libc::kill(d.pid() as i32, libc::SIGTERM) };
        }

        // A connection that did nothing, the one that asked, and a subscriber: each is told.
        for (who, c) in [("an idle connection", &mut idle), ("the asker", &mut asker), ("a subscriber", &mut sub)] {
            let (seen, err) = end_of(c);
            assert_eq!(err.code(), Some(code::EXITING), "{how}: {who} was closed with {err:?} after {:?}", seen.trace);
            assert!(err.to_string().contains(&format!("({reason})")), "{how}: the message says why: {err}");
            if who == "a subscriber" {
                let n = seen.trace.len();
                assert_eq!(
                    &seen.trace[n - 2..],
                    ["exit", "closed"],
                    "{how}: its terminal ended first: {:?}",
                    seen.trace
                );
            }
        }
        // The follower: its last document, then the close; no ERROR for it.
        let (seen, err) = end_of(&mut follower);
        let last = seen.events.iter().rev().find_map(|e| if let Event::Status(doc) = e { Some(doc) } else { None });
        let last = last.expect("a status document");
        assert!(last.daemon.exiting, "{how}: the follower's last document says exiting");
        assert_eq!(last.daemon.exit_reason.as_deref(), Some(reason), "{how}: and why");
        assert!(err.code().is_none(), "{how}: the follower was closed with {err:?}");
        d.stop();
    }
}

/// `stop` tells every connection as soon as it has answered the one that asked: an idle
/// connection's `ERROR` `exiting` and a follower's last document arrive with the reply, not a
/// fifth of a second after it (the first daemon slept 200 ms between the reply and its exit, to
/// let the reply reach its socket; leaving waits for each connection's last frame itself).
#[test]
fn stop_tells_every_connection_as_soon_as_it_has_replied() {
    // How long after the asker's reply the other two heard, in one run.
    fn gaps() -> (Duration, Duration) {
        let mut d = Daemon::start();
        let mut idle = d.client();
        let mut sub = d.client();
        create(&mut sub, "t", &["sleep", "100"], 40, 5);
        let mut follower = d.client();
        let _: StatusFollowReply = follower.request(Op::StatusFollow(StatusFollow { interval_ms: None })).unwrap();
        let status = |c: &mut Client| loop {
            let f = c.next_frame().unwrap();
            if f.ty == ty::EVENT
                && f.stream == 0
                && let Ok(Event::Status(doc)) = serde_json::from_slice::<Event>(&f.payload)
            {
                break doc;
            }
        };
        assert!(!status(&mut follower).daemon.exiting);
        let mut asker = d.client();
        let _: Empty = asker.request(Op::Stop).unwrap();
        let replied = Instant::now();
        let err = idle.next_frame().unwrap_err();
        let idle_heard = replied.elapsed();
        assert_eq!(err.code(), Some(code::EXITING), "{err:?}");
        let last = loop {
            let doc = status(&mut follower);
            if doc.daemon.exiting {
                break doc;
            }
        };
        let follower_heard = replied.elapsed();
        assert_eq!(last.daemon.exit_reason.as_deref(), Some(exit_reason::STOP));
        // The asker's own: its reply came first, then the same ERROR.
        assert_eq!(asker.next_frame().unwrap_err().code(), Some(code::EXITING));
        d.stop();
        (idle_heard, follower_heard)
    }
    // The best of three: a busy machine can hold one run's frames up, never by a sleep's 200 ms
    // three times running.
    let runs: Vec<(Duration, Duration)> = (0..3).map(|_| gaps()).collect();
    println!("after stop's reply, (an idle connection, a follower) heard: {runs:?}");
    let prompt = Duration::from_millis(100);
    assert!(
        runs.iter().any(|(idle, follower)| *idle < prompt && *follower < prompt),
        "after stop's reply, an idle connection and a follower heard (three runs): {runs:?}"
    );
}

/// The connection that asks `stop` while it follows the status document hears the end as a
/// follower does: its reply, then its last document, and no `ERROR` (PROTOCOL.md, "A namespace
/// that leaves"). It got the `ERROR` and no document.
#[test]
fn a_follower_that_asks_stop_gets_its_reply_then_its_last_document() {
    let mut d = Daemon::start();
    let mut c = d.client();
    create(&mut c, "t", &["sleep", "100"], 40, 5);
    let _: StatusFollowReply = c.request(Op::StatusFollow(StatusFollow { interval_ms: None })).unwrap();
    let _: Empty = c.request(Op::Stop).unwrap();
    let mut last = None;
    let err = loop {
        match c.next_frame() {
            Ok(f) => {
                if f.ty == ty::EVENT
                    && f.stream == 0
                    && let Ok(Event::Status(doc)) = serde_json::from_slice::<Event>(&f.payload)
                {
                    last = Some(doc);
                }
            }
            Err(e) => break e,
        }
    };
    let last = last.expect("a status document after the reply");
    assert!(last.daemon.exiting && last.terminals.is_empty(), "its last document says so");
    assert_eq!(last.daemon.exit_reason.as_deref(), Some(exit_reason::STOP));
    assert!(err.code().is_none(), "a follower gets no ERROR: {err:?}");
    d.stop();
}

/// A brain with no descriptor to spare refuses a `create` and carries on. Both processes of a
/// namespace raise their soft open-file limit to the hard one, so the hard limit is where a
/// brain runs out; here it is lowered and the brain's table filled with idle connections (one
/// descriptor each). With none free, the PTY the holder hands back for a new terminal has no
/// slot to land in: the kernel closes it as the brain reads the holder's answer (`recvmsg` fails
/// `EMSGSIZE` on macOS, reports the fds truncated on Linux). The brain used to exit on that,
/// taking every connection with it, and the next brain found a terminal nobody had been told of.
/// At each distance from the limit a `create` now either works or fails `spawn_failed`, its
/// program ended, the same brain serving the same connection.
#[cfg(feature = "test-hooks")]
#[test]
fn a_brain_at_its_open_file_limit_refuses_a_create_and_carries_on() {
    use std::os::unix::process::CommandExt;
    const HARD: libc::rlim_t = 64;
    let d = Daemon::start_cmd(&["--idle-exit", "0"], |cmd, _| {
        // SAFETY: setrlimit between fork and exec.
        unsafe {
            cmd.pre_exec(|| {
                let rl = libc::rlimit { rlim_cur: HARD, rlim_max: HARD };
                if libc::setrlimit(libc::RLIMIT_NOFILE, &rl) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
    });
    let mut c = d.client();
    let instance = c.welcome.instance.clone().unwrap();
    let brain = c.welcome.pid.unwrap();
    let kept = create(&mut c, "kept", &["sleep", "100"], 80, 24);
    // The holder's children: its brain, and every terminal's program.
    let children = |holder: u32| -> Vec<String> {
        let out = std::process::Command::new("pgrep").args(["-P", &holder.to_string()]).output().expect("run pgrep");
        String::from_utf8_lossy(&out.stdout).lines().map(str::to_owned).collect()
    };
    let sleep_100 = |id: &str| {
        Op::Create(Create {
            id: id.into(),
            argv: Some(vec!["sleep".into(), "100".into()]),
            cols: 80,
            rows: 24,
            ..Default::default()
        })
    };
    // After a create, however it went: no program left over, one terminal, the same brain
    // answering on the same connection.
    let unharmed = |c: &mut Client, when: &str| {
        let until = Instant::now() + Duration::from_secs(5);
        while children(d.pid()).len() != 2 {
            assert!(Instant::now() < until, "{when}: programs left: {:?}\n{}", children(d.pid()), d.log());
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(children(d.pid()).contains(&kept.pid.to_string()), "{when}: the terminal that was there ended");
        let l: ListReply = c.request(Op::List).unwrap();
        assert_eq!(l.terminals.iter().map(|t| t.id.as_str()).collect::<Vec<_>>(), ["kept"], "{when}");
        let st = c.request::<StatusReply>(Op::Status).unwrap().status;
        assert_eq!((st.daemon.brain.pid, st.daemon.brain.generation), (brain, 1), "{when}: the brain restarted");
    };

    // Exactly the lost PTY, on every system: a test hook's id is asked of the holder while every
    // descriptor the brain may have is taken.
    let err =
        c.request::<CreateReply>(sleep_100("g3d-termd-test-full-table")).expect_err("a PTY arrived in a full table");
    assert_eq!(err.code(), Some(code::SPAWN_FAILED), "{err}\n{}", d.log());
    assert!(
        err.to_string().contains(&format!("no descriptor left for the terminal's PTY (open files: limit {HARD})")),
        "the refusal says what ran out: {err}"
    );
    unharmed(&mut c, "the hook's full table");

    // And with no hook: the brain's table filled by what fills it in use, idle connections, until
    // one is refused (`ERROR` `no_descriptors`: the brain's spare descriptor is all that is left).
    let connect = || -> Option<Client> {
        let s = std::os::unix::net::UnixStream::connect(&d.socket).ok()?;
        let _ = s.set_read_timeout(Some(Duration::from_secs(2)));
        Client::handshake(s, "filler").ok()
    };
    let connections =
        |c: &mut Client| c.request::<StatusReply>(Op::Status).expect("the brain answers").status.daemon.connections;
    let settle = |c: &mut Client, want: usize| {
        let until = Instant::now() + Duration::from_secs(10);
        while connections(c) != want as u64 {
            assert!(Instant::now() < until, "the brain holds {} connections, not {want}", connections(c));
            std::thread::sleep(Duration::from_millis(20));
        }
    };
    let mut fill = Vec::new();
    while let Some(f) = connect() {
        fill.push(f);
        assert!(fill.len() < HARD as usize, "{} connections under a hard limit of {HARD}", fill.len());
    }
    println!("the brain was full after {} idle connections", fill.len());
    assert!(fill.len() > 8, "the brain was full after {} connections", fill.len());
    settle(&mut c, 1 + fill.len());

    let mut refused = Vec::new();
    for free in 0..=4usize {
        if free > 0 {
            drop(fill.pop());
        }
        settle(&mut c, 1 + fill.len());
        let id = format!("x{free}");
        match c.request::<CreateReply>(sleep_100(&id)) {
            Ok(_) => {
                // Descriptors enough for a whole terminal: end it, so the next round starts as this did.
                let _: Empty = c.request(Op::Kill(Kill { id: id.clone(), signal: None })).unwrap();
                println!("{free} descriptor(s) free: created");
            }
            Err(e) => {
                assert_eq!(e.code(), Some(code::SPAWN_FAILED), "{free} free: {e}\n{}", d.log());
                println!("{free} descriptor(s) free: {e}");
                refused.push(e.to_string());
            }
        }
        unharmed(&mut c, &format!("{free} descriptor(s) free"));
    }
    assert!(!refused.is_empty(), "no create was refused: the brain was never at its limit");

    // And the brain that follows this one finds only that terminal to restore.
    drop(fill);
    unsafe { libc::kill(brain as i32, libc::SIGKILL) };
    let mut c = d.reconnect(&instance);
    let l: ListReply = c.request(Op::List).unwrap();
    assert_eq!(l.terminals.iter().map(|t| t.id.as_str()).collect::<Vec<_>>(), ["kept"]);
    assert!(d.log().contains("1 terminal(s) to restore"), "{}", d.log());
}

/// What `TWO_SCREENS` runs: it prints, waits for a line, and prints again.
const TWO_SCREENS: &str = "echo one; read line; echo two; exec sleep 100";

/// Leaves the holder two saved screens of every terminal (each running `TWO_SCREENS`, subscribed
/// by `c` on `handles`): the most a starting brain is handed for one. The first is saved, a line
/// is typed, the second is saved; `saved_seq` reaching `seq` twice is the proof.
fn two_saved_screens_each(d: &Daemon, c: &mut Client, handles: &[u32]) {
    let all_saved = |c: &mut Client, past: &[u64]| -> Vec<u64> {
        let until = Instant::now() + Duration::from_secs(30);
        loop {
            let mut st = c.request::<StatusReply>(Op::Status).unwrap().status;
            assert_eq!(st.terminals.len(), handles.len(), "{}", d.log());
            st.terminals.sort_by_key(|t| t.handle);
            let saved: Vec<u64> = st.terminals.iter().map(|t| t.saved_seq.unwrap_or(0)).collect();
            if st.terminals.iter().zip(past).all(|(t, p)| t.saved_seq == Some(t.seq) && t.seq > *p) {
                return saved;
            }
            assert!(Instant::now() < until, "not every terminal saved its screen: {saved:?}\n{}", d.log());
            std::thread::sleep(Duration::from_millis(50));
        }
    };
    let first = all_saved(c, &vec![0; handles.len()]);
    for h in handles {
        c.input(*h, b"\r").unwrap();
    }
    let second = all_saved(c, &first);
    assert!(first.iter().zip(&second).all(|(a, b)| b > a), "two saves each: {first:?} then {second:?}");
}

/// A holder hands every terminal to its next brain without spending a descriptor on it. It used
/// to `dup` each one it sent (the listener, every PTY, every saved screen), so a brain's restart
/// cost it as many again as it held, and a holder past half its open-file limit died of the first
/// `dup` that failed: its panic aborts, and every shell went with it. Here the limit is lowered
/// until thirty terminals with two saved screens each are past half of it; the brain is killed,
/// and the next one has them all.
#[test]
fn a_holder_past_half_its_open_file_limit_hands_its_terminals_to_the_next_brain() {
    use std::os::unix::process::CommandExt;
    const HARD: libc::rlim_t = 176;
    const TERMINALS: usize = 30;
    let d = Daemon::start_cmd(&["--idle-exit", "0", "--snapshot-interval-ms", "200"], |cmd, _| {
        // SAFETY: setrlimit between fork and exec.
        unsafe {
            cmd.pre_exec(|| {
                let rl = libc::rlimit { rlim_cur: HARD, rlim_max: HARD };
                if libc::setrlimit(libc::RLIMIT_NOFILE, &rl) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
    });
    let mut c = d.client();
    let instance = c.welcome.instance.clone().unwrap();
    let brain = c.welcome.pid.unwrap();
    let mut handles = Vec::new();
    let mut pids = Vec::new();
    for i in 0..TERMINALS {
        let id = format!("t{i}");
        pids.push(create(&mut c, &id, &["sh", "-c", TWO_SCREENS], 40, 5).pid);
        let s: SubscribeReply = c.request(sub_req(&id, Mode::None, Role::Attach, None, None)).unwrap();
        handles.push(s.handle);
    }
    two_saved_screens_each(&d, &mut c, &handles);

    unsafe { libc::kill(brain as i32, libc::SIGKILL) };
    let mut c = d.reconnect(&instance);
    assert_eq!(c.welcome.generation, Some(2), "one restart, not a string of failed ones\n{}", d.log());
    let l: ListReply = c.request(Op::List).unwrap();
    assert_eq!(l.terminals.len(), TERMINALS, "every terminal came to the next brain\n{}", d.log());
    let alive = |p: u32| unsafe { libc::kill(p as i32, 0) } == 0;
    assert!(alive(d.pid()), "the holder died\n{}", d.log());
    assert!(pids.iter().all(|p| alive(*p)), "a shell died with the brain\n{}", d.log());
    let st = c.request::<StatusReply>(Op::Status).unwrap().status;
    assert_eq!(st.daemon.brain.last_start.restored.exact as usize, TERMINALS, "each from its newest saved screen");
    assert!(!d.log().contains("panicked"), "{}", d.log());
}

/// Nothing is created in a namespace that is leaving. `stop` ends every terminal before it
/// answers, and a program that ignores `SIGHUP` holds that for the close rule's next step; a
/// `create` from another connection in that time used to start a program the leaving then swept
/// away with no `exit` to anyone. It answers `busy` from the moment the namespace starts leaving,
/// and what was created before that ends like any terminal.
#[test]
fn a_create_while_the_namespace_is_leaving_is_refused() {
    let mut d = Daemon::start_with(&["--idle-exit", "0", "--kill-term-after-ms", "1500"]);
    let mut c = d.client();
    // It ignores the hangup, and so does what it execs: the close rule's SIGTERM ends it, 1.5 s on.
    create(&mut c, "stubborn", &["sh", "-c", "trap '' HUP; echo deaf; exec sleep 100"], 40, 5);
    let until = Instant::now() + Duration::from_secs(10);
    while c.request::<ListReply>(Op::List).unwrap().terminals[0].seq == 0 {
        assert!(Instant::now() < until, "the program never said it had set its trap");
        std::thread::sleep(Duration::from_millis(10));
    }
    let mut asker = d.client();
    asker.send_request(Op::Stop).unwrap();
    let asked = Instant::now();
    let (mut made, mut refused) = (Vec::new(), Vec::new());
    let end = loop {
        let id = format!("late{}", made.len() + refused.len());
        let req = Op::Create(Create {
            id,
            argv: Some(vec!["sleep".into(), "100".into()]),
            cols: 40,
            rows: 5,
            ..Default::default()
        });
        match c.request::<CreateReply>(req) {
            // The stop had not been read yet: a terminal like any other, ended with the rest.
            Ok(r) => made.push((r.pid, asked.elapsed())),
            Err(e) if e.code() == Some(code::BUSY) => refused.push(e.to_string()),
            // The namespace has gone. A request written into a closed socket fails as a write:
            // what the daemon said last is still there to read.
            Err(e) if e.code().is_none() => {
                break loop {
                    if let Err(e) = c.next_frame() {
                        break e;
                    }
                };
            }
            Err(e) => break e,
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    assert_eq!(end.code(), Some(code::EXITING), "the connection ended with {end:?}");
    assert!(
        asked.elapsed() >= Duration::from_millis(1000),
        "the stubborn program held the stop: {:?}",
        asked.elapsed()
    );
    assert!(
        refused.len() >= 3 && refused[0].contains("leaving"),
        "creates while the terminals were being ended: {} refused, {} made ({made:?})",
        refused.len(),
        made.len()
    );
    // What was made was made before the stop was read, not during it.
    assert!(made.iter().all(|(_, at)| *at < Duration::from_millis(500)), "{made:?}");
    let reply = asker.read_frame().expect("the asker's reply");
    assert_eq!(reply.ty, ty::REPLY, "the asker's stop was answered");
    d.stop();
    let alive = |p: u32| unsafe { libc::kill(p as i32, 0) } == 0;
    assert!(made.iter().all(|(p, _)| !alive(*p)), "a program outlived the namespace: {made:?}");
}

/// A resize reads what the program wrote before it, and no more than a bound. The bytes waiting
/// in the PTY were written at the old size, so a resize reads them first (`resize`, PROTOCOL.md);
/// it used to read until the PTY was empty, which a program that writes as fast as it is read
/// never lets happen: on a `yes`, one resize read 4 MB ahead of itself and answered 72 ms late,
/// another 0 bytes, by how the two were scheduled, and nothing ended it but the program falling
/// behind. Here a wedged owner holds a `yes` still, so where the terminal stood is known; a
/// second connection takes it with a new size, and the `size` event's `seq` says how far the
/// take read first. Several rounds: the old loop overshot in some and not in others.
#[test]
fn a_resize_reads_a_bounded_amount_ahead_of_itself() {
    // What the daemon reads ahead at most (owner.rs, PRE_RESIZE_MAX), and one read more.
    const BOUND: u64 = 256 * 1024 + 64 * 1024;
    let d = Daemon::start();
    let mut l = d.client();
    let mut ahead = Vec::new();
    for round in 0..8 {
        let id = format!("y{round}");
        let mut a = stalled_client(&d);
        create(&mut a, &id, &["yes"], 80, 24);
        let _: SubscribeReply = a.request(sub_req(&id, Mode::Raw, Role::Own, None, None)).unwrap();
        // The owner reads nothing: termd stops reading the PTY, and `yes` blocks.
        let mut seq_now = || {
            let l: ListReply = l.request(Op::List).unwrap();
            l.terminals.iter().find(|t| t.id == id).expect("the terminal").seq
        };
        let until = Instant::now() + Duration::from_secs(10);
        loop {
            let s0 = seq_now();
            std::thread::sleep(Duration::from_millis(250));
            if seq_now() == s0 && s0 > 0 {
                break;
            }
            assert!(Instant::now() < until, "the wedged owner never held the program back");
        }
        // Events only: the `size` event carries the seq the resize happened at.
        let mut b = d.client();
        let sb: SubscribeReply = b.request(sub_req(&id, Mode::None, Role::Attach, None, None)).unwrap();
        let _: TakeReply = b.request(Op::Take(Take { handle: sb.handle, cols: Some(100), rows: Some(30) })).unwrap();
        let mut seen = Seen::default();
        for f in b.take_backlog() {
            seen.take(&f);
        }
        let size_at = |s: &Seen| {
            s.events
                .iter()
                .find_map(|e| if let Event::Size { cols: 100, rows: 30, seq } = e { Some(*seq) } else { None })
        };
        read_until(&mut b, &mut seen, 10, |s| size_at(s).is_some());
        ahead.push(size_at(&seen).unwrap() - sb.seq);
        let _: Empty = l.request(Op::Kill(Kill { id: id.clone(), signal: None })).unwrap();
    }
    println!("bytes each take read before it resized: {ahead:?}");
    assert!(ahead.iter().all(|n| *n <= BOUND), "a take read more than {BOUND} B ahead of its resize: {ahead:?}");
    // And it did read ahead: the PTY held what `yes` had written when it was stopped.
    assert!(ahead.iter().any(|n| *n > 0), "no take read the bytes waiting in the PTY: {ahead:?}");
}

/// A brain with no descriptor for another connection says so: `ERROR` `no_descriptors`, then the
/// close. It used to say nothing: with its table full `accept` fails, and macOS then drops the
/// connection (its client read end of file, as from a crash) while Linux leaves it waiting in the
/// backlog (its client waited for a `WELCOME` that could not come). The brain keeps one
/// descriptor spare, and gives up its slot for as long as a refusal takes.
#[test]
fn a_brain_with_no_descriptor_for_a_connection_says_so() {
    use std::os::unix::process::CommandExt;
    const HARD: libc::rlim_t = 64;
    let d = Daemon::start_cmd(&["--idle-exit", "0"], |cmd, _| {
        // SAFETY: setrlimit between fork and exec.
        unsafe {
            cmd.pre_exec(|| {
                let rl = libc::rlimit { rlim_cur: HARD, rlim_max: HARD };
                if libc::setrlimit(libc::RLIMIT_NOFILE, &rl) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
    });
    let mut c = d.client();
    let brain = c.welcome.pid.unwrap();
    create(&mut c, "kept", &["sleep", "100"], 80, 24);
    // A connection, welcomed or not within two seconds (a daemon that says nothing is a timeout).
    let attempt = || -> Result<Client, g3d::client::ClientError> {
        let s = std::os::unix::net::UnixStream::connect(&d.socket)?;
        // macOS refuses the option (EINVAL) on a socket its peer has already closed, which a
        // refusal can have done by now; what the peer sent is still there to read, at once.
        let _ = s.set_read_timeout(Some(Duration::from_secs(2)));
        Client::handshake(s, "filler")
    };
    let mut fill = Vec::new();
    let refusal = loop {
        match attempt() {
            Ok(f) => fill.push(f),
            Err(e) => break e,
        }
        assert!(fill.len() < HARD as usize, "{} connections under a hard limit of {HARD}", fill.len());
    };
    assert_eq!(refusal.code(), Some(code::NO_DESCRIPTORS), "the first one too many: {refusal:?}\n{}", d.log());
    assert!(refusal.to_string().contains(&format!("open-file limit is {HARD}")), "{refusal}");
    assert!(fill.len() > 8, "the brain was full after {} connections", fill.len());

    // And every one after it, at once: none dropped, none left waiting, the spare back each time.
    let mut slowest = Duration::ZERO;
    for i in 0..100 {
        let t = Instant::now();
        let e = attempt().err().unwrap_or_else(|| panic!("connection {i} past the limit was welcomed"));
        assert_eq!(e.code(), Some(code::NO_DESCRIPTORS), "connection {i} past the limit: {e:?}\n{}", d.log());
        slowest = slowest.max(t.elapsed());
    }
    println!("{} connections fit; 100 more were each refused within {slowest:?}", fill.len());
    assert!(slowest < Duration::from_secs(1), "a refusal took {slowest:?}");

    // The brain is as it was, and says in its status document what it did.
    let st = c.request::<StatusReply>(Op::Status).unwrap().status;
    assert_eq!((st.daemon.brain.pid, st.daemon.connections as usize), (brain, 1 + fill.len()));
    let said = st.errors.iter().find(|e| e.code == code::NO_DESCRIPTORS).unwrap_or_else(|| panic!("{:?}", st.errors));
    assert!(said.message.contains("refused"), "{said:?}");

    // One connection closes, and the next is welcomed.
    drop(fill.pop());
    let until = Instant::now() + Duration::from_secs(5);
    while attempt().is_err() {
        assert!(Instant::now() < until, "no connection was welcomed once one had closed\n{}", d.log());
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// No refusal is lost while terminals save their screens. To refuse a connection the brain gives
/// its spare descriptor up for two system calls; an owner thread making a screen's blob in that
/// moment took it, `accept` failed, and on macOS the connection was dropped unanswered (7 to 9 of
/// 4000, with eight terminals saving every 5 ms). The brain's own allocations now wait out those
/// two calls. Every attempt here is answered: the refusal, or a `WELCOME` when a descriptor
/// happened to be free.
#[test]
fn no_refusal_is_lost_while_terminals_save_their_screens() {
    use std::os::unix::process::CommandExt;
    const HARD: libc::rlim_t = 64;
    const ATTEMPTS: u32 = 4000;
    let d = Daemon::start_cmd(&["--idle-exit", "0", "--snapshot-interval-ms", "5"], |cmd, _| {
        // SAFETY: setrlimit between fork and exec.
        unsafe {
            cmd.pre_exec(|| {
                let rl = libc::rlimit { rlim_cur: HARD, rlim_max: HARD };
                if libc::setrlimit(libc::RLIMIT_NOFILE, &rl) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
    });
    let mut c = d.client();
    // Each prints every few milliseconds, so each has a screen to save at every interval.
    for i in 0..6 {
        create(&mut c, &format!("busy{i}"), &["sh", "-c", "while :; do echo tick; sleep 0.002; done"], 40, 5);
    }
    let attempt = || -> Result<Client, g3d::client::ClientError> {
        let s = std::os::unix::net::UnixStream::connect(&d.socket)?;
        // macOS refuses the option (EINVAL) on a socket its peer has already closed, which a
        // refusal can have done by now; what the peer sent is still there to read, at once.
        let _ = s.set_read_timeout(Some(Duration::from_secs(2)));
        Client::handshake(s, "filler")
    };
    // To the limit: idle connections until one is refused.
    let mut fill = Vec::new();
    loop {
        match attempt() {
            Ok(f) => fill.push(f),
            Err(e) => {
                assert_eq!(
                    e.code(),
                    Some(code::NO_DESCRIPTORS),
                    "after {} connections: {e:?}\n{}",
                    fill.len(),
                    d.log()
                );
                break;
            }
        }
        assert!(fill.len() < HARD as usize);
    }
    let (mut told, mut welcomed, mut lost) = (0u32, 0u32, Vec::new());
    for _ in 0..ATTEMPTS {
        match attempt() {
            Ok(_) => welcomed += 1,
            Err(e) if e.code() == Some(code::NO_DESCRIPTORS) => told += 1,
            Err(e) => lost.push(e.to_string()),
        }
    }
    println!("{ATTEMPTS} connections at the limit: {told} refused, {welcomed} welcomed, {} unanswered", lost.len());
    assert!(
        lost.is_empty(),
        "{} of {ATTEMPTS} got no answer: {:?}\n{}",
        lost.len(),
        &lost[..lost.len().min(3)],
        d.log()
    );
    assert!(told > ATTEMPTS / 20, "the brain was not at its limit: {told} refused, {welcomed} welcomed");
}

/// A namespace holds no more terminals than its next brain could take back. A brain that starts
/// with a namespace's terminals holds more for each than one that has settled: the PTY, the two
/// saved screens the holder hands over with it until its owner thread has restored from one, and
/// that thread's wake (five descriptors where a settled terminal is three, on macOS; four where
/// it is two, on Linux). A namespace grown to what a settled brain could hold did not come back
/// from a crash or an upgrade: owner threads found no descriptor for their wakes and their
/// programs were hung up. `create` now answers `too_many`, with the arithmetic, where the next
/// start would stop fitting. Here the limit is lowered, terminals are made until one is refused,
/// each is given its two saved screens, and the brain is killed: the next takes all of them back.
#[test]
fn a_namespace_holds_no_more_terminals_than_its_next_brain_can_take_back() {
    use std::os::unix::process::CommandExt;
    const HARD: libc::rlim_t = 96;
    let per_terminal = if cfg!(target_os = "linux") { 4 } else { 5 };
    let d = Daemon::start_cmd(&["--idle-exit", "0", "--snapshot-interval-ms", "200"], |cmd, _| {
        // SAFETY: setrlimit between fork and exec.
        unsafe {
            cmd.pre_exec(|| {
                let rl = libc::rlimit { rlim_cur: HARD, rlim_max: HARD };
                if libc::setrlimit(libc::RLIMIT_NOFILE, &rl) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
    });
    let mut c = d.client();
    let instance = c.welcome.instance.clone().unwrap();
    let brain = c.welcome.pid.unwrap();
    let two_screens = |id: &str| {
        Op::Create(Create {
            id: id.into(),
            argv: Some(["sh", "-c", TWO_SCREENS].map(String::from).to_vec()),
            cols: 40,
            rows: 5,
            ..Default::default()
        })
    };
    let (mut pids, mut handles) = (Vec::new(), Vec::new());
    let refusal = loop {
        let id = format!("t{}", pids.len());
        match c.request::<CreateReply>(two_screens(&id)) {
            Ok(r) => {
                pids.push(r.pid);
                let s: SubscribeReply = c.request(sub_req(&id, Mode::None, Role::Attach, None, None)).unwrap();
                handles.push(s.handle);
            }
            Err(e) => break e,
        }
        assert!(pids.len() < HARD as usize, "{} terminals under a hard limit of {HARD}", pids.len());
    };
    let most = pids.len();
    println!("under a limit of {HARD}: {most} terminals, then: {refusal}");
    assert_eq!(refusal.code(), Some(code::TOO_MANY), "{refusal}\n{}", d.log());
    let said = refusal.to_string();
    for part in [
        format!("holds {most} terminal(s) and can hold {most}"),
        format!("needs {per_terminal} descriptors for each"),
        format!("open-file limit is {HARD}"),
    ] {
        assert!(said.contains(&part), "the refusal has the arithmetic ({part:?}): {said}");
    }
    // Refused by count, not by running out: the brain had descriptors to spare for more.
    assert!(most as u64 * per_terminal < HARD && most >= 8, "{most} terminals");
    let st = c.request::<StatusReply>(Op::Status).unwrap().status;
    assert!(st.errors.iter().any(|e| e.code == code::TOO_MANY), "{:?}", st.errors);

    two_saved_screens_each(&d, &mut c, &handles);

    // The next brain takes every one of them back: none hung up for want of a descriptor.
    unsafe { libc::kill(brain as i32, libc::SIGKILL) };
    let mut c = d.reconnect(&instance);
    assert_eq!(c.welcome.generation, Some(2), "one restart, not a string of failed ones\n{}", d.log());
    let l: ListReply = c.request(Op::List).unwrap();
    assert_eq!(l.terminals.len(), most, "every terminal came to the next brain\n{}", d.log());
    let alive = |p: u32| unsafe { libc::kill(p as i32, 0) } == 0;
    assert!(pids.iter().all(|p| alive(*p)), "a program was ended by the restart\n{}", d.log());
    let log = d.log();
    assert!(!log.contains("could not be restored") && !log.contains("hanging up"), "{log}");
    // And it holds the line too: one more is still one too many, and one fewer makes room for one.
    let again = c.request::<CreateReply>(two_screens("one-more")).expect_err("one more than the next start can take");
    assert_eq!(again.code(), Some(code::TOO_MANY), "{again}");
    let _: Empty = c.request(Op::Kill(Kill { id: "t0".into(), signal: None })).unwrap();
    let _: CreateReply = c.request(two_screens("in-its-place")).expect("a terminal in the place of the one that ended");
}
