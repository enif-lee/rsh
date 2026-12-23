//! Property-based regression tests generalizing every historical bug fixed in
//! `rsh` (all 69 commits on `main` + pre-0.2.0 branches + `tasks/` logs).
//!
//! Uses a deterministic seeded xorshift64* generator (zero external crates) so
//! failures are 100% reproducible and fast.

use rsh::client::strip_queries;
use rsh::config::{check_escape_key, Config};
use rsh::crypto::{self, Dir, Key};
use rsh::forward::{Forwarder, Message, Spec, OP_OPEN};
use rsh::history::History;
use rsh::net::{AuthStore, HostMux};
use rsh::path::PathModel;
use rsh::predict::{Mode as PredictMode, Predictor};
use rsh::proto::{self, Attached, Deflater, Feedback, Inflater, Receiver, ReplayWindow, Sender};
use rsh::pty::{try_wait, Pty, SpawnOptions};
use rsh::remote::Ssh;
use rsh::terminal::Terminal;
use rsh::tmux;
use rsh::upgrade::{is_rsh_serve, process_exe, serve_authorized, serve_port};
use rsh::wire::{self, Wire};
use std::collections::{HashSet, VecDeque};
use std::io::Write;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, TcpListener};
use std::path::Path;
use std::time::{Duration, Instant};

struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Self {
        Self(seed.max(1))
    }
    fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        x.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }
    fn range(&mut self, n: usize) -> usize {
        (self.next_u64() as usize) % n
    }
    fn bool(&mut self, num: usize, den: usize) -> bool {
        self.range(den) < num
    }
    fn bytes(&mut self, len: usize) -> Vec<u8> {
        (0..len).map(|_| (self.next_u64() & 0xff) as u8).collect()
    }
    fn ascii_ident(&mut self, min: usize, max: usize) -> String {
        let len = min + self.range(max - min + 1);
        const ALPH: &[u8] = b"abcdefghijklmnopqrstuvwxyz0123456789-_";
        (0..len).map(|_| ALPH[self.range(ALPH.len())] as char).collect()
    }
}

/// Bug #1 (b257a22) & Bug #A7 (U27): Lossy/duplicating/reordering transport
/// delivers the exact byte sequence with no missing, duplicated, or reordered bytes,
/// while preserving `Sender` invariants `base <= sent <= high <= end()`.
#[test]
fn prop_01_lossy_dup_reorder_stream_is_exact() {
    let mut rng = Rng::new(0x01_b257a22);
    for case in 0..40 {
        let mut tx = Sender::new(1);
        let mut rx = Receiver::new(1);
        let mut now = Instant::now();
        let total_len = 200 + rng.range(12_000);
        let payload = rng.bytes(total_len);
        let mut pushed = 0;
        let mut received = Vec::new();
        let mut in_flight: VecDeque<(Instant, u64, Vec<u8>)> = VecDeque::new();

        for step in 0..4000 {
            if pushed < payload.len() && (tx.pending() < 8192 || rng.bool(1, 4)) {
                let take = (1 + rng.range(1800)).min(payload.len() - pushed);
                tx.push(&payload[pushed..pushed + take]);
                pushed += take;
            }
            while let Some((off, chunk)) = tx.next_chunk(now) {
                // Invariant: in_flight <= pending and off + chunk.len() <= tx.end()
                assert!(tx.in_flight() <= tx.pending() as u64);
                assert!(off + chunk.len() as u64 <= tx.end());
                // Drop ~15%, duplicate ~15%, jitter/reorder delivery
                if !rng.bool(15, 100) {
                    let delay = Duration::from_millis(5 + rng.range(40) as u64);
                    in_flight.push_back((now + delay, off, chunk.clone()));
                    if rng.bool(15, 100) {
                        let dup_delay = Duration::from_millis(1 + rng.range(60) as u64);
                        in_flight.push_back((now + dup_delay, off, chunk));
                    }
                }
            }
            now += Duration::from_millis(10);
            let mut ready = Vec::new();
            let mut rest = VecDeque::new();
            while let Some(item) = in_flight.pop_front() {
                if item.0 <= now {
                    ready.push(item);
                } else {
                    rest.push_back(item);
                }
            }
            in_flight = rest;
            // Deliver in shuffled order
            for i in (1..ready.len()).rev() {
                let j = rng.range(i + 1);
                ready.swap(i, j);
            }
            for (_, off, chunk) in ready {
                let out = rx.accept(1, off, &chunk, usize::MAX);
                received.extend_from_slice(&out);
                // Drop ~10% of ACKs too
                if !rng.bool(10, 100) {
                    tx.on_ack(1, rx.next, now, false);
                }
            }
            if step % 20 == 0 {
                tx.on_ack(1, rx.next, now, false);
            }
            if pushed == payload.len() && received.len() == payload.len() && tx.pending() == 0 {
                break;
            }
        }
        assert_eq!(received, payload, "case {case}: stream mismatch");
    }
}

/// Bug #3 (8cf12f5): Truncated escape sequences before screen diffs are cleanly
/// cancelled (`0x18`) so `diff_from` always reproduces exact `same_screen`.
#[test]
fn prop_03_unfinished_escape_cancelled_before_screen_diff() {
    let mut rng = Rng::new(0x03_8cf12f5);
    let truncated_prefixes: &[&[u8]] = &[
        b"\x1b",
        b"\x1b[",
        b"\x1b[38;5;",
        b"\x1b[?2026",
        b"\x1b]0;half-title",
        b"\x1b]8;id=abc;https://example.com",
        b"\x1bP1$r",
        b"\x1b(",
    ];
    for case in 0..80 {
        let cols = 20 + rng.range(40) as u16;
        let rows = 5 + rng.range(10) as u16;
        let mut server = Terminal::with_size(cols, rows);
        let mut client = Terminal::with_size(cols, rows);

        let initial = format!("row-{case} \x1b[32mhello\x1b[0m\r\nline2");
        server.feed(initial.as_bytes());
        let snap = server.render(0);
        client.feed(&snap);

        // Append a truncated escape sequence to both client and server shadow
        let prefix = truncated_prefixes[rng.range(truncated_prefixes.len())];
        let mut shadow = Terminal::with_size(cols, rows);
        shadow.feed(&snap);
        shadow.feed(prefix);
        client.feed(prefix);
        assert!(!shadow.at_ground());

        // Server advances with new content
        let cont = format!(
            "\x1b[H\x1b[2Jafter-{case} \x1b[3{}m{}\x1b[0m",
            1 + rng.range(6),
            rng.ascii_ident(3, 15)
        );
        server.feed(&cont.into_bytes());
        assert!(server.at_ground());

        let diff = server.diff_from(&shadow).expect("same geometry diff");
        assert_eq!(diff.first(), Some(&0x18), "case {case}: diff must begin with CAN");
        client.feed(&diff);
        assert!(client.at_ground(), "case {case}: client left off ground");
        assert!(server.same_screen(&client), "case {case}: screen mismatch after CAN diff");
    }
}

/// Bug #4 (2f86305, 3bbb1be): Concurrent PTY spawns keep isolated outputs with no cross-talk.
#[test]
fn prop_04_concurrent_pty_spawns_isolated() {
    let handles: Vec<_> = (0..6)
        .map(|i| {
            std::thread::spawn(move || {
                let marker = format!("PTY_ISO_MARKER_{i}_{}", i * 7919);
                let pty = Pty::spawn(&SpawnOptions {
                    session_id: 1000 + i as u64,
                    cols: 80,
                    rows: 24,
                    env: &[],
                    command: &[format!("printf '%s\\n' {marker}")],
                })
                .expect("spawn pty");
                let mut out = Vec::new();
                let mut buf = [0u8; 4096];
                let deadline = Instant::now() + Duration::from_secs(5);
                while Instant::now() < deadline {
                    match pty.read(&mut buf) {
                        Ok(n) if n > 0 => {
                            out.extend_from_slice(&buf[..n]);
                            if String::from_utf8_lossy(&out).contains(&marker) {
                                break;
                            }
                        }
                        Ok(_) => break,
                        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                            std::thread::sleep(Duration::from_millis(5));
                        }
                        Err(_) => break,
                    }
                }
                let pid = pty.pid();
                let wait_end = Instant::now() + Duration::from_secs(2);
                while try_wait(pid).is_none() && Instant::now() < wait_end {
                    std::thread::sleep(Duration::from_millis(5));
                }
                let text = String::from_utf8_lossy(&out).into_owned();
                assert!(text.contains(&marker), "missing own marker {marker} in {text:?}");
                for other in 0..6 {
                    if other != i {
                        let other_m = format!("PTY_ISO_MARKER_{other}_{}", other * 7919);
                        assert!(!text.contains(&other_m), "cross-talk from {other} in {i}");
                    }
                }
            })
        })
        .collect();
    for h in handles {
        h.join().unwrap();
    }
}

/// Bug #6 (cf0ea8f) & Bug #32 (3bbb1be): `tmux::clean_name` properties over arbitrary UTF-8.
#[test]
fn prop_06_32_tmux_clean_name_invariants() {
    let mut rng = Rng::new(0x06_cf0ea8f);
    let specials = [':', '.', '#', ';', '\x00', '\n', '\r', '\x1b', '\t', ' ', '-', '한', '🚀'];
    for _ in 0..500 {
        let len = rng.range(120);
        let mut s = String::new();
        for _ in 0..len {
            if rng.bool(1, 3) {
                s.push(specials[rng.range(specials.len())]);
            } else {
                let cp = 0x20 + rng.range(95) as u32;
                s.push(char::from_u32(cp).unwrap());
            }
        }
        let cleaned = tmux::clean_name(&s);
        assert!(cleaned.chars().count() <= 64);
        assert!(!cleaned.chars().any(|c| c.is_control()));
        assert!(!cleaned.contains([':', '.', '#', ';']));
        assert_eq!(cleaned.trim(), cleaned);
        // Idempotent
        assert_eq!(tmux::clean_name(&cleaned), cleaned);
    }
    // Explicit ';' and leading '-' regression checks
    assert!(!tmux::clean_name("foo;kill-server").contains(';'));
    assert_eq!(tmux::clean_name("a:b.c#d;e"), "a_b_c_d_e");
}

/// Bug #10 (0c91a63), Bug #16 (3bbb1be), Bug #A4 (c228111):
/// `PathModel` clock-wrap reset & constrained-to-fast high-RTT rebase.
#[test]
fn prop_10_16_path_model_clock_wrap_and_rebase() {
    let mut rng = Rng::new(0x10_0c91a63);
    for _ in 0..30 {
        let mut now = Instant::now();
        let mut pm = PathModel::new(now);
        let mut client_us = rng.next_u64() as u32;
        let rtt_ms = 20 + rng.range(180) as u64;
        // Phase 1: steady probes
        for _ in 0..8 {
            let pn = pm.number(now, 1200, false);
            let fb_at = now + Duration::from_millis(rtt_ms);
            client_us = client_us.wrapping_add((rtt_ms * 500) as u32);
            pm.feedback(&Feedback { sent_us: client_us, arrivals: vec![(pn, client_us)] }, fb_at);
            now = fb_at + Duration::from_millis(20);
        }
        // Phase 2: random idle gap spanning > 30 min (including multiple u32::MAX wraps!)
        let idle_secs = 1801 + rng.range(9000) as u64;
        now += Duration::from_secs(idle_secs);
        client_us = client_us.wrapping_add((idle_secs.wrapping_mul(1_000_000)) as u32);
        for _ in 0..6 {
            let pn = pm.number(now, 1200, false);
            let fb_at = now + Duration::from_millis(rtt_ms);
            client_us = client_us.wrapping_add((rtt_ms * 500) as u32);
            pm.feedback(&Feedback { sent_us: client_us, arrivals: vec![(pn, client_us)] }, fb_at);
            now = fb_at + Duration::from_millis(20);
        }
        assert!(pm.queue_ms().is_finite() && pm.queue_ms() < 50.0, "clock wrap poisoned queue: {}", pm.queue_ms());
        let min_rtt = pm.min_rtt().expect("rtt learned");
        assert!((min_rtt - rtt_ms as f64).abs() <= 5.0, "min_rtt={min_rtt} vs expected {rtt_ms}");
    }
}

/// Bug #15 (3bbb1be) + Security Counterexample (>64 leading zeros in CSI 20t/21t):
/// VTE-oracle property proving `strip_queries` never leaks OSC 52 reads or CSI 20t/21t
/// while preserving valid UTF-8 (including continuation bytes 0x9b/0x9c/0x9d) and OSC 52 writes.
#[test]
fn prop_15_strip_queries_security_oracle_and_utf8_preservation() {
    struct Oracle {
        leaked_title: bool,
        leaked_osc52_read: bool,
    }
    impl alacritty_terminal::vte::Perform for Oracle {
        fn csi_dispatch(
            &mut self,
            params: &alacritty_terminal::vte::Params,
            intermediates: &[u8],
            _ignore: bool,
            action: char,
        ) {
            if action == 't' && intermediates.is_empty() {
                if let Some(first) = params.iter().next() {
                    if matches!(first, [20] | [21]) {
                        self.leaked_title = true;
                    }
                }
            }
        }
        fn osc_dispatch(&mut self, params: &[&[u8]], _bell: bool) {
            if params.len() >= 3 {
                let p0 = params[0];
                let trimmed = p0.iter().position(|&b| b != b'0').map_or(&b"0"[..], |i| &p0[i..]);
                if trimmed == b"52" && params[2] == b"?" {
                    self.leaked_osc52_read = true;
                }
            }
        }
    }

    let mut rng = Rng::new(0x15_3bbb1be);
    let attacks: Vec<Vec<u8>> = vec![
        b"\x1b]52;c;?\x07".to_vec(),
        b"\x1b]00052;c;?\x1b\\".to_vec(),
        b"\x1b]52;c;?;extra\x07".to_vec(),
        b"\x1b]0;decoy\x1b]52;c;?\x07".to_vec(),
        b"\x1b\x1b]52;c;?\x07".to_vec(),
        b"\x1b[20t".to_vec(),
        b"\x1b[21t".to_vec(),
        b"\x1b[00020;0t".to_vec(),
        b"\x1b[2\x000t".to_vec(),
        // Counterexample: >64 leading zeros previously bypassed params.len() < 64 cap!
        [&b"\x1b["[..], &[b'0'; 64], b"20t"].concat(),
        [&b"\x1b["[..], &[b'0'; 200], b"21;1t"].concat(),
        [&b"\x1b["[..], &[b'0'; 63], b"20t"].concat(),
        // 8-bit & UTF-8 C1
        b"\x9b20t".to_vec(),
        b"\xc2\x9b00000000000000000000000000000000000000000000000000000000000000000021t".to_vec(),
        b"\x9d52;c;?\x9c".to_vec(),
        b"\xc2\x9d52;c;?\xc2\x9c".to_vec(),
    ];

    for case in 0..300 {
        let mut stream = Vec::new();
        let parts = 2 + rng.range(10);
        for _ in 0..parts {
            match rng.range(4) {
                0 => stream.extend_from_slice(&attacks[rng.range(attacks.len())]),
                1 => {
                    // Valid UTF-8 containing 0x9b/0x9c/0x9d continuation bytes (e.g., U+065B, U+201B, Korean)
                    stream.extend_from_slice("한글\u{065b}\u{065d}hello ".as_bytes());
                }
                2 => {
                    // Safe OSC 52 write (must pass through!)
                    stream.extend_from_slice(b"\x1b]52;c;SGVsbG8=\x07");
                }
                _ => {
                    // Benign CSI (SGR / cursor)
                    stream.extend_from_slice(b"\x1b[38;5;196mOK\x1b[0m");
                }
            }
        }
        let filtered = strip_queries(&stream, false);
        let mut parser = alacritty_terminal::vte::Parser::new();
        let mut oracle = Oracle { leaked_title: false, leaked_osc52_read: false };
        parser.advance(&mut oracle, &filtered);
        assert!(!oracle.leaked_title, "case {case}: title report leaked through strip_queries");
        assert!(!oracle.leaked_osc52_read, "case {case}: OSC 52 read leaked through strip_queries");
    }

    // Safe UTF-8 & OSC 52 write preservation
    let safe = "가나다\u{065b}\u{065c}\u{065d}\x1b]52;c;YWJj\x07\x1b[32mhi\x1b[0m".as_bytes();
    assert_eq!(strip_queries(safe, false).as_ref(), safe);
    // Benign long CSI (not 20/21) passes through
    let benign_long = [&b"\x1b["[..], &[b'0'; 80], b"22t"].concat();
    assert_eq!(strip_queries(&benign_long, false).as_ref(), benign_long.as_slice());
}

/// Bug #17 (3bbb1be): `ReplayWindow` differential property against `HashSet<u64>`
/// reference model + `save`/`load` handoff replay safety.
#[test]
fn prop_17_replay_window_matches_reference_model_and_handoff() {
    let mut rng = Rng::new(0x17_3bbb1be);
    for case in 0..80 {
        let mut rw = ReplayWindow::new();
        let mut seen = HashSet::new();
        let mut top = 0u64;
        let prefix = [0xab; 16];
        let make_nonce = |c: u64| {
            let mut n = [0u8; 24];
            n[..16].copy_from_slice(&prefix);
            n[16..].copy_from_slice(&c.to_be_bytes());
            n
        };

        for _ in 0..400 {
            let c: u64 = match rng.range(5) {
                0 => top + 1 + rng.range(10) as u64,
                1 => top.saturating_sub(rng.range(4096) as u64).max(1),
                2 => top.saturating_sub(4096 + rng.range(500) as u64).max(1),
                3 => top + 1 + rng.range(5000) as u64,
                _ => {
                    // Pick an already-seen counter if any
                    seen.iter().next().copied().unwrap_or(1)
                }
            };
            let got = rw.check(&make_nonce(c));
            let expected = !seen.contains(&c) && !(top > 0 && c + 4096 <= top);
            assert_eq!(got, expected, "case {case}: mismatch on counter={c}, top={top}");
            if expected {
                seen.insert(c);
                top = top.max(c);
            }
        }

        // Handoff save/load: preserves the full 4096-bit window verbatim.
        let mut w = proto::Writer::new();
        rw.save(&mut w);
        let bytes = w.finish();
        let mut r = proto::Reader::new(&bytes);
        let mut restored = ReplayWindow::load(&mut r).expect("load replay window");
        for &c in &seen {
            assert!(!restored.check(&make_nonce(c)), "replayed seen counter {c} after load");
        }
        if top > 200 {
            for age in 128..200u64 {
                let old = top - age;
                let expect = !seen.contains(&old);
                assert_eq!(restored.check(&make_nonce(old)), expect, "4096-bit load mismatch at age {age}");
                if expect {
                    assert!(!restored.check(&make_nonce(old)), "replayed age {age} after first accept");
                }
            }
        }
        if top > 4096 {
            assert!(!restored.check(&make_nonce(top - 4096)), "accepted counter outside 4096-bit window");
        }
        // Future counter > top is accepted
        assert!(restored.check(&make_nonce(top + 1)));
    }
}

/// Bug #18 (3bbb1be) + Counterexample (`floor_rtt == 0.0` div-by-zero):
/// `Sender` stays deterministic and produces finite (non-NaN/Inf) rates under synthetic clocks.
#[test]
fn prop_18_sender_deterministic_and_finite_at_zero_rtt() {
    let start = Instant::now();
    let mut tx = Sender::new(0);
    tx.push(&vec![b'x'; 8192]);
    let mut sent_total = 0u64;
    for _ in 0..4 {
        if let Some((off, chunk)) = tx.next_chunk(start) {
            sent_total = off + chunk.len() as u64;
        }
    }
    // Zero-duration ACK sets floor_rtt = 0.0!
    tx.on_ack(0, sent_total, start, false);
    if let Some(rate) = tx.drain_rate(start) {
        assert!(rate.is_finite() && rate > 0.0, "non-finite drain_rate: {rate}");
    }
    if let Some(rate) = tx.slow_rate() {
        assert!(rate.is_finite() && rate > 0.0, "non-finite slow_rate: {rate}");
    }
}

/// Bug #19 (3bbb1be) + Counterexamples (TCP EOF dropping unread frames & zero-length O(N²) DoS):
#[test]
fn prop_19_tcp_eof_preserves_final_frames_and_zero_frames_linear() {
    // Part A: Server sends multiple final frames and immediately closes socket;
    // client `Wire::recv` must deliver EVERY frame before reporting EOF/down.
    for count in [1usize, 2, 5, 20] {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let mut client = Wire::tcp(listener.local_addr().unwrap()).unwrap();
        let (mut server, _) = listener.accept().unwrap();
        let mut expected = Vec::new();
        let mut raw = Vec::new();
        for i in 0..count {
            let msg = format!("final-frame-{count}-{i}").into_bytes();
            raw.extend_from_slice(&(msg.len() as u16).to_be_bytes());
            raw.extend_from_slice(&msg);
            expected.push(msg);
        }
        server.write_all(&raw).unwrap();
        drop(server); // immediate FIN/EOF right behind the final frames!

        let mut got = Vec::new();
        let mut buf = [0u8; 4096];
        let deadline = Instant::now() + Duration::from_secs(2);
        while got.len() < count && Instant::now() < deadline {
            if let Some((n, _)) = client.recv(&mut buf) {
                got.push(buf[..n].to_vec());
            } else if client.down() {
                break;
            } else {
                wire::wait_readable(&client, Duration::from_millis(20));
            }
        }
        assert_eq!(got, expected, "EOF dropped final frames for count={count}");
    }

    // Part B: 512 KiB of zero-length frames [0x00, 0x00] + 1 real frame must finish in O(N) (<500ms),
    // not O(N²) (which used to copy ~64 GiB!).
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let mut client = Wire::tcp(listener.local_addr().unwrap()).unwrap();
    let (mut server, _) = listener.accept().unwrap();
    let sender = std::thread::spawn(move || {
        let mut flood = vec![0u8; 512 * 1024]; // 262,144 zero-length frames
        let marker = b"AFTER_ZERO_FLOOD";
        flood.extend_from_slice(&(marker.len() as u16).to_be_bytes());
        flood.extend_from_slice(marker);
        server.write_all(&flood).unwrap();
        let _ = server.shutdown(std::net::Shutdown::Write);
    });
    let t0 = Instant::now();
    let mut buf = [0u8; 4096];
    let mut found = None;
    while t0.elapsed() < Duration::from_secs(2) {
        if let Some((n, _)) = client.recv(&mut buf) {
            found = Some(buf[..n].to_vec());
            break;
        }
        wire::wait_readable(&client, Duration::from_millis(10));
    }
    sender.join().unwrap();
    assert_eq!(found.as_deref(), Some(&b"AFTER_ZERO_FLOOD"[..]));
    assert!(
        t0.elapsed() < Duration::from_millis(500),
        "zero-length TCP frame processing was too slow ({:?}) — possible O(N²) regression",
        t0.elapsed()
    );
}

/// Bug #20 (3bbb1be): Switching between any pair of mouse tracking/encoding modes
/// always emits disables before enables and lands in exact target mode set.
#[test]
fn prop_20_mode_changes_exhaustive_mouse_transitions() {
    let tracking = [0u16, 1000, 1002, 1003];
    let encoding = [0u16, 1005, 1006, 1015, 1016];
    for &t1 in &tracking {
        for &e1 in &encoding {
            for &t2 in &tracking {
                for &e2 in &encoding {
                    let mut a = Terminal::with_size(20, 5);
                    let mut b = Terminal::with_size(20, 5);
                    if t1 != 0 { a.feed(format!("\x1b[?{t1}h").as_bytes()); }
                    if e1 != 0 { a.feed(format!("\x1b[?{e1}h").as_bytes()); }
                    if t2 != 0 { b.feed(format!("\x1b[?{t2}h").as_bytes()); }
                    if e2 != 0 { b.feed(format!("\x1b[?{e2}h").as_bytes()); }
                    let diff = b.diff_from(&a).expect("mode diff");
                    let text = String::from_utf8_lossy(&diff);
                    // Verify mouse tracking/encoding disable precedes enable
                    if t1 != 0 && t2 != 0 && t1 != t2 {
                        let off = text.find(&format!("\x1b[?{t1}l")).expect("disable old mouse");
                        let on = text.find(&format!("\x1b[?{t2}h")).expect("enable new mouse");
                        assert!(off < on, "enabled {t2} before disabling {t1}: {text:?}");
                    }
                    a.feed(&diff);
                    assert!(b.same_screen(&a), "mismatch transitioning ({t1},{e1})->({t2},{e2})");
                }
            }
        }
    }
}

/// Bug #21 (3bbb1be): `Terminal::render_span` restores wide CJK, combining marks,
/// and OSC 8 hyperlinks up to `cols - 1` without OOB panics or open-link leaks.
#[test]
fn prop_21_render_span_restores_wide_combining_and_hyperlinks() {
    let mut rng = Rng::new(0x21_3bbb1be);
    for case in 0..80 {
        let cols = 10 + rng.range(30) as u16;
        let rows = 4;
        let mut src = Terminal::with_size(cols, rows);
        let mut dst = Terminal::with_size(cols, rows);
        let content = "\x1b[1;1H\x1b]8;id=k1;https://a.test\x1b\\한e\u{0301}글\x1b]8;;\x1b\\ab\x1b[31m한\x1b[0m";
        src.feed(content.as_bytes());
        dst.feed(&src.render(0));

        let from = rng.range(usize::from(cols));
        let to = from + rng.range(usize::from(cols) - from + 1);
        // Corrupt [from..to) on dst
        dst.feed(format!("\x1b[1;{}H{}", from + 1, "X".repeat(to - from)).as_bytes());
        let restore = src.render_span(0, from, to);
        dst.feed(&restore);
        for c in from..to {
            assert_eq!(
                src.cell(0, c),
                dst.cell(0, c),
                "case {case}: col {c} mismatch for span [{from}..{to}) cols={cols}"
            );
        }
        // Writing text after restore must NOT inherit an unclosed OSC 8 hyperlink
        dst.feed(b"\x1b[2;1HZ");
        assert!(!dst.cell(1, 0).unwrap().link, "case {case}: render_span leaked open OSC 8 hyperlink");
    }
}

/// Bug #22 (3bbb1be), Bug #A6 (U14) + Counterexamples (space self-confirm / password leak,
/// paste stale state, stuck CSI):
#[test]
fn prop_22_predictor_undo_identity_and_no_space_password_leak() {
    let mut rng = Rng::new(0x22_3bbb1be);
    let now = Instant::now();
    let rtt = Some(Duration::from_millis(120));

    // Counterexample A: Password prompt + leading space MUST NOT confirm epoch or echo password!
    {
        let mut mirror = Terminal::with_size(40, 5);
        mirror.feed(b"Password: ");
        let mut p = Predictor::new(PredictMode::Always);
        // Enter ended previous command -> new epoch
        p.typed(b"\r", 0, &mirror, now);
        p.reconcile(&mirror, 1, rtt, now);
        // User types " secret" at password prompt (server does NOT echo)
        p.typed(b" secret", 1, &mirror, now);
        p.reconcile(&mirror, 1, rtt, now);
        let drawn = p.draw(&mirror, rtt, now + Duration::from_millis(50));
        let mut tty = Terminal::with_size(40, 5);
        tty.feed(&mirror.render(0));
        tty.feed(&drawn);
        assert!(
            !tty.screen_line(0).contains("secret"),
            "SECURITY: leading space confirmed password epoch and echoed plaintext: {:?}",
            tty.screen_line(0)
        );
    }

    // Counterexample B: Typing "ls -la" with same-tick reconcile preserves smooth prediction!
    {
        let mut mirror = Terminal::with_size(40, 5);
        mirror.feed(b"$ ");
        let mut p = Predictor::new(PredictMode::Always);
        p.typed(b"l", 0, &mirror, now);
        mirror.feed(b"l");
        p.reconcile(&mirror, 1, rtt, now); // confirms epoch
        p.typed(b"s -la", 1, &mirror, now);
        // Same-tick reconcile BEFORE server echoes "s -la"
        p.reconcile(&mirror, 1, rtt, now);
        let mut tty = Terminal::with_size(40, 5);
        tty.feed(&mirror.render(0));
        tty.feed(&p.draw(&mirror, rtt, now));
        assert_eq!(tty.screen_line(0), "$ ls -la", "same-tick reconcile broke space prediction");
        // Server echoes "s" then " " then "-la"
        mirror.feed(b"s");
        p.reconcile(&mirror, 2, rtt, now);
        mirror.feed(b" ");
        p.reconcile(&mirror, 3, rtt, now);
        mirror.feed(b"-la");
        p.reconcile(&mirror, 6, rtt, now);
        // `p.undo(&mirror)` restores every drawn prediction cell from `mirror`
        // (which now already holds the server-echoed "$ ls -la") and repositions cursor.
        tty.feed(&p.undo(&mirror));
        assert!(mirror.same_screen(&tty));
    }

    // Counterexample C: Paste clears partial UTF-8/CSI state and interrupted CSI never sticks
    {
        let mut mirror = Terminal::with_size(40, 5);
        mirror.feed(b"$ ");
        let mut p = Predictor::new(PredictMode::Always);
        p.typed(b"\x1b[97", 0, &mirror, now); // half CSI
        p.typed(&[b'a'; 100], 4, &mirror, now); // paste clears half CSI
        p.reconcile(&mirror, 104, rtt, now);
        p.typed(b"x", 104, &mirror, now); // should not be eaten by stale CSI
        mirror.feed(b"x");
        p.reconcile(&mirror, 105, rtt, now);
        // Interrupted CSI aborted by CAN (0x18)
        p.typed(b"\x1b[12\x18", 105, &mirror, now);
        p.reconcile(&mirror, 110, rtt, now);
        p.typed(b"ok", 110, &mirror, now);
        let mut tty = Terminal::with_size(40, 5);
        tty.feed(&mirror.render(0));
        tty.feed(&p.draw(&mirror, rtt, now));
        tty.feed(&p.undo(&mirror));
        assert!(mirror.same_screen(&tty));
    }

    // Property: across random initial modes (origin/insert/wide) and typed sequences,
    // draw() followed by undo() ALWAYS restores exact same_screen!
    for case in 0..80 {
        let mut mirror = Terminal::with_size(30, 6);
        let mut tty = Terminal::with_size(30, 6);
        let setup = match rng.range(4) {
            0 => "$ ",
            1 => "\x1b[2;5r\x1b[?6h$ ",
            2 => "\x1b[4h$ ",
            _ => "│ >             │\x1b[1;5H",
        };
        mirror.feed(setup.as_bytes());
        tty.feed(&mirror.render(0));

        let mut p = Predictor::new(PredictMode::Always);
        // Confirm epoch via one char echo
        p.typed(b"a", 0, &mirror, now);
        mirror.feed(b"a");
        tty.feed(b"a");
        p.reconcile(&mirror, 1, rtt, now);

        let samples: &[&[u8]] = &[
            b"hello",
            "한글".as_bytes(),
            b"a b c",
            b"\x1b[97u\x1b[98;2u\x1b[98;2:3u",
            b"\x1b[27;2;90~",
            b"\x7f",
        ];
        let mut off = 1u64;
        for _ in 0..4 {
            let s = samples[rng.range(samples.len())];
            p.typed(s, off, &mirror, now);
            off += s.len() as u64;
            let drawn = p.draw(&mirror, rtt, now);
            tty.feed(&drawn);
            let undone = p.undo(&mirror);
            tty.feed(&undone);
            assert!(mirror.same_screen(&tty), "case {case}: draw+undo left screen artifacts");
        }
    }
}

/// Bug #26 (3bbb1be) + Counterexamples (IPv6 specs, OP_OPEN parity collision, MAX_CHANNELS bypass):
#[test]
fn prop_26_forwarder_spec_roundtrip_parity_and_channel_caps() {
    let mut rng = Rng::new(0x26_3bbb1be);
    let hosts = ["127.0.0.1", "0.0.0.0", "::1", "2001:db8::1", "localhost", "api.internal"];
    for _ in 0..200 {
        let bind = hosts[rng.range(hosts.len())];
        let target = hosts[rng.range(hosts.len())];
        let lp = 1 + rng.range(65534) as u16;
        let tp = 1 + rng.range(65534) as u16;
        let bfmt = if bind.contains(':') { format!("[{bind}]") } else { bind.to_string() };
        let tfmt = if target.contains(':') { format!("[{target}]") } else { target.to_string() };
        let s = format!("{bfmt}:{lp}:{tfmt}:{tp}");
        let spec = Spec::parse(&s).unwrap_or_else(|e| panic!("failed to parse {s}: {e}"));
        let decoded = Spec::decode(&spec.encode()).expect("decode spec");
        assert_eq!(spec, decoded);
    }
    // Malformed brackets rejected
    assert!(Spec::parse("[::1:8080:127.0.0.1:80").is_err());
    assert!(Spec::parse("::1:8080:127.0.0.1:80").is_err());

    // OP_OPEN parity check & MAX_CHANNELS non-bypass
    let now = Instant::now();
    let mut client_fwd = Forwarder::new(true); // allocates odd IDs 1, 3, ...
    // Peer sends OP_OPEN with client's own odd parity (id=1) or 0 -> must be rejected with OP_RESET!
    for bad_id in [0u32, 1, 3, 5] {
        client_fwd.receive(
            &Message { op: OP_OPEN, channel: bad_id, flags: 0, offset: 0, ack: 0, fin: u64::MAX, data: b"127.0.0.1:1" },
            now,
            &|_| true,
        );
    }
    let out = client_fwd.outgoing(now);
    assert_eq!(out.len(), 4, "bad parity OP_OPENs must produce immediate resets");
    let mut fds = Vec::new();
    client_fwd.pollfds(&mut fds);
    assert!(fds.iter().all(|fd| fd.events != 0), "pollfds must never emit events==0");

    // Rejected OP_OPEN (disallowed target) must never accumulate channels or evict closed ring
    for i in 1..=2000u32 {
        client_fwd.receive(
            &Message { op: OP_OPEN, channel: i * 2, flags: 0, offset: 0, ack: 0, fin: u64::MAX, data: b"blocked:80" },
            now,
            &|_| false,
        );
    }
    assert_eq!(client_fwd.channel_count(), 0, "rejected OP_OPEN must not keep channels in map");
}

/// Bug #27 (3bbb1be): `AuthStore` concurrent save atomicity & `HostMux` IPv4/IPv6 socket matching.
#[test]
fn prop_27_auth_store_concurrent_save_and_hostmux_family() {
    let dir = std::env::temp_dir().join(format!("rsh-prop27-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let auth_path = dir.join("known");

    let handles: Vec<_> = (0..6)
        .map(|t| {
            let p = auth_path.clone();
            std::thread::spawn(move || {
                for i in 0..8 {
                    let mut store = AuthStore::new();
                    store.insert(format!("host-{t}-{i}"), format!("tok-{t}-{i}"));
                    store.save(&p).unwrap();
                }
            })
        })
        .collect();
    for h in handles {
        h.join().unwrap();
    }
    let loaded = AuthStore::load(&auth_path).expect("final AuthStore must be valid");
    assert_eq!(loaded.hosts().len(), 1);
    // No leftover .tmp files
    let leftover: Vec<_> = std::fs::read_dir(&dir)
        .unwrap()
        .filter_map(Result::ok)
        .filter(|e| e.file_name().to_string_lossy().contains(".tmp."))
        .collect();
    assert!(leftover.is_empty(), "leftover temp files: {leftover:?}");
    let _ = std::fs::remove_dir_all(&dir);

    // HostMux IPv4/IPv6 socket family match
    let mut mux = HostMux::new();
    let v4 = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 9999);
    let v6 = SocketAddr::new(IpAddr::V6(Ipv6Addr::LOCALHOST), 9999);
    for peer in [v4, v6, v4, v6] {
        if let Ok(sock) = mux.socket_for("box", peer) {
            assert_eq!(sock.local_addr().unwrap().is_ipv6(), peer.is_ipv6());
        }
    }
}

/// Bug #28 (3bbb1be): Crypto key domain separation, direction reflection rejection, tamper rejection.
#[test]
fn prop_28_crypto_domain_and_tamper_properties() {
    let mut rng = Rng::new(0x28_3bbb1be);
    for _ in 0..50 {
        let tok1 = rng.ascii_ident(8, 32);
        let tok2 = format!("{tok1}_other");
        let k1 = Key::from_token(&tok1);
        let k2 = Key::from_token(&tok2);
        assert_eq!(k1.id() & 1, 1, "token key id must be odd");
        let (nonce, c1) = crypto::next_nonce();
        let (_, c2) = crypto::next_nonce();
        assert!(c2 > c1);
        let aad = rng.bytes(12);
        let plen = rng.range(512);
        let plain = rng.bytes(plen);
        let sealed = k1.seal(Dir::ToServer, &nonce, &aad, &plain);
        assert_eq!(k1.open(Dir::ToServer, &nonce, &aad, &sealed).as_deref(), Some(plain.as_slice()));
        assert!(k1.open(Dir::ToClient, &nonce, &aad, &sealed).is_none());
        assert!(k2.open(Dir::ToServer, &nonce, &aad, &sealed).is_none());
        let mut flipped = sealed.clone();
        let pos = rng.range(flipped.len());
        flipped[pos] ^= 1 << rng.range(8);
        assert!(k1.open(Dir::ToServer, &nonce, &aad, &flipped).is_none());
    }
}

/// Bug #29 (3bbb1be): `Ssh::args` always places `--` before any host (including `-oProxyCommand=...`).
#[test]
fn prop_29_ssh_double_dash_terminator() {
    for host in ["-oProxyCommand=id", "--evil", "user@-host", "box.example"] {
        let ssh = Ssh::new("ssh", host, None);
        let args = ssh.args("echo ok");
        let dd = args.iter().position(|a| a == "--").expect("must contain --");
        assert_eq!(args.get(dd + 1).map(String::as_str), Some(host));
    }
}

/// Bug #30 (3bbb1be): `upgrade` cmdline parsing with spaces, wrappers, and `--flag=val`.
#[test]
fn prop_30_upgrade_cmdline_parsing() {
    let mut rng = Rng::new(0x30_3bbb1be);
    for _ in 0..150 {
        let dir = if rng.bool(1, 2) {
            format!("/Users/{} dir/bin", rng.ascii_ident(2, 6))
        } else {
            "/usr/local/bin".to_string()
        };
        let bin = format!("{dir}/rsh");
        let port = 1024 + rng.range(60000) as u16;
        let auth = format!("/tmp/{}/authorized", rng.ascii_ident(2, 8));
        let args: Vec<String> = if rng.bool(1, 2) {
            vec![
                bin.clone(),
                "serve".into(),
                format!("--bind=0.0.0.0:{port}"),
                format!("--authorized={auth}"),
            ]
        } else {
            vec![
                bin.clone(),
                "serve".into(),
                "--bind".into(),
                format!("[::]:{port}"),
                "--authorized".into(),
                auth.clone(),
            ]
        };
        assert!(is_rsh_serve(&args), "should recognize: {args:?}");
        assert_eq!(serve_port(&args, 2222), port, "port mismatch: {args:?}");
        assert_eq!(serve_authorized(&args).as_deref(), Some(Path::new(&auth)));
        assert_eq!(process_exe(&args).as_deref(), Some(Path::new(&bin)));

        // Wrappers must NOT be recognized as `rsh serve`
        for wrapper in [&["ssh", "box"][..], &["/usr/bin/env"][..], &["time"][..], &["sudo"][..]] {
            let mut wrapped: Vec<String> = wrapper.iter().map(|s| s.to_string()).collect();
            wrapped.extend(args.iter().cloned());
            assert!(!is_rsh_serve(&wrapped), "wrapper falsely matched: {wrapped:?}");
        }
    }
}

/// Bug #34 (3bbb1be): Exhaustive `check_escape_key` (0..=255), comment-preserving `Config::save_setting`,
/// and `History::record` 512-entry bound.
#[test]
fn prop_34_escape_key_exhaustive_config_comments_and_history_cap() {
    // Exhaustive over all 256 byte values
    for b in 0u8..=255 {
        let ok = check_escape_key(b).is_ok();
        if b >= 0x80 || matches!(b, 0 | b'\r' | b'\n' | 0x03 | 0x1b | 0x7f) {
            assert!(!ok, "byte {b:#x} must be rejected by check_escape_key");
        }
    }
    // Config save preserves both " #" and "\t#" comments across repeated saves
    let dir = std::env::temp_dir().join(format!("rsh-prop34-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let cfg = dir.join("config.yaml");
    std::fs::write(&cfg, "auto_update: true\t# tab comment\nshow_stats: false # space comment\n").unwrap();
    Config::save_setting(&cfg, "auto_update", "false").unwrap();
    Config::save_setting(&cfg, "show_stats", "true").unwrap();
    let text = std::fs::read_to_string(&cfg).unwrap();
    assert!(text.contains("\t# tab comment"), "lost tab comment: {text:?}");
    assert!(text.contains(" # space comment"), "lost space comment: {text:?}");
    let parsed = Config::parse(&text).unwrap();
    assert!(!parsed.auto_update);
    assert!(parsed.show_stats);

    // History cap <= 512
    let hist_path = dir.join("known.recent");
    for i in 0..530u64 {
        History::record(&hist_path, &rsh::client::Target::Rsh("box".into(), i)).unwrap();
    }
    let loaded = History::load(&hist_path);
    let kept = (0..530u64)
        .filter(|&i| loaded.get(&rsh::client::Target::Rsh("box".into(), i)) > 0)
        .count();
    assert!((500..=512).contains(&kept), "history cap violated: kept={kept}");
    let _ = std::fs::remove_dir_all(&dir);
}

/// Bug #39 (d01b47d) & Bug #A5 (U10): Differential renderer randomized round-trip
/// (ICH/DCH repeated runs, partial-match scrollbar/gutter scrolls, ECH, ED, hostile fuzz + 1x1 resize).
#[test]
fn prop_39_a5_diff_roundtrip_and_hostile_fuzz_bounded() {
    let mut rng = Rng::new(0x39_d01b47d);
    for case in 0..60 {
        let cols = 12 + rng.range(50) as u16;
        let rows = 6 + rng.range(16) as u16;
        let mut server = Terminal::with_size(cols, rows);
        let mut client = Terminal::with_size(cols, rows);
        let mut shadow = Terminal::with_size(cols, rows);

        // Initial screen with repeated runs, wide chars, and scrollbar gutter
        let mut init = String::new();
        for r in 0..rows {
            let _ = std::fmt::Write::write_fmt(
                &mut init,
                format_args!("\x1b[{};1H{:2}│ line {:02} {}", r + 1, r, r, "a".repeat(6 + (r as usize % 5))),
            );
        }
        server.feed(init.as_bytes());
        let snap = server.render(0);
        client.feed(&snap);
        shadow.feed(&snap);

        for _step in 0..10 {
            let mut edit = String::new();
            match rng.range(5) {
                0 => {
                    // Partial-match scroll (changing gutter + scrollbar)
                    let _ = std::fmt::Write::write_fmt(
                        &mut edit,
                        format_args!("\x1b[{rows};1H\r\nnew-scroll-row {}", rng.ascii_ident(3, 8)),
                    );
                }
                1 => {
                    // Horizontal insert/delete on repeated characters
                    let row = 1 + rng.range(usize::from(rows));
                    let _ = std::fmt::Write::write_fmt(
                        &mut edit,
                        format_args!("\x1b[{row};4H{}", "a".repeat(3 + rng.range(12))),
                    );
                }
                2 => {
                    // Long interior blank run (ECH candidate)
                    let row = 1 + rng.range(usize::from(rows));
                    let _ = std::fmt::Write::write_fmt(
                        &mut edit,
                        format_args!("\x1b[{row};1HXX{}YY", " ".repeat(8.min(usize::from(cols).saturating_sub(4)))),
                    );
                }
                3 => {
                    // Screen clear (ED candidate)
                    edit.push_str("\x1b[H\x1b[2Jprompt$ ");
                }
                _ => {
                    // Wide CJK + color + hyperlink
                    let row = 1 + rng.range(usize::from(rows));
                    let _ = std::fmt::Write::write_fmt(
                        &mut edit,
                        format_args!("\x1b[{row};1H\x1b[3{}m한글{}\x1b[0m", 1 + rng.range(6), rng.ascii_ident(1, 5)),
                    );
                }
            }
            server.feed(edit.as_bytes());
            if let Some(diff) = server.diff_from(&shadow) {
                client.feed(&diff);
                shadow.feed(&diff);
                assert!(server.same_screen(&client), "case {case}: diff_from mismatch");
            }
        }
    }

    // Bug #A5: Hostile fuzz bytes + extreme resizes (0,0), (1,1) never panic
    let mut hostile = Terminal::with_size(1, 1);
    for _ in 0..50 {
        let mut fuzz = Vec::with_capacity(256);
        for _ in 0..64 {
            match rng.range(6) {
                0 => fuzz.extend_from_slice(b"\x1b[>1u"),
                1 => fuzz.extend_from_slice("한".as_bytes()),
                2 => fuzz.extend_from_slice(b"\x1b[100;200r"),
                3 => fuzz.extend_from_slice(b"\x1b[0;1r"),
                4 => fuzz.extend_from_slice(b"\x1b]8;id=x;http://y\x07"),
                _ => fuzz.push((rng.next_u64() & 0xff) as u8),
            }
        }
        hostile.feed(&fuzz);
        let c = rng.range(4) as u16;
        let r = rng.range(4) as u16;
        hostile.resize(c, r);
        let _ = hostile.render(10);
    }
}

/// Codec roundtrip & count-clamping properties (Attached, Feedback, Deflater/Inflater).
#[test]
fn prop_codecs_and_zstream_roundtrip() {
    let mut rng = Rng::new(0xC0DEC);
    // Feedback exact framing (accepts 4 + 8k, rejects trailing 1..3 bytes)
    for k in 0..20usize {
        let fb = Feedback {
            sent_us: rng.next_u64() as u32,
            arrivals: (0..k).map(|i| (i as u32, rng.next_u64() as u32)).collect(),
        };
        let mut enc = fb.encode();
        assert_eq!(Feedback::decode(&enc), Some(fb));
        for extra in 1..=3 {
            enc.push(0xaa);
            assert!(Feedback::decode(&enc).is_none(), "accepted {extra} trailing bytes");
        }
    }
    // Attached roundtrip
    let att = Attached {
        session: 42,
        label: "work".into(),
        created: true,
        notes: vec!["n1".into(), "n2".into()],
        killed: vec![1, 2, 3],
        denied: String::new(),
    };
    assert_eq!(Attached::decode(&att.encode()), Some(att));

    // Deflater / Inflater arbitrary chunk cuts
    let mut def = Deflater::new(proto::FAST_LEVEL);
    let mut inf = Inflater::default();
    let mut expected = Vec::new();
    let mut wire = Vec::new();
    for _ in 0..30 {
        let mlen = 1 + rng.range(500);
        let msg = rng.bytes(mlen);
        wire.extend_from_slice(&def.push(&msg));
        expected.extend_from_slice(&msg);
    }
    let mut out = Vec::new();
    let mut pos = 0;
    while pos < wire.len() {
        let step = (1 + rng.range(23)).min(wire.len() - pos);
        out.extend_from_slice(&inf.push(&wire[pos..pos + step]).unwrap());
        pos += step;
    }
    assert_eq!(out, expected);
}

#[test]
fn parallel_onboarding_and_custom_history_keep_every_host_and_parent_permissions() {
    use rsh::client::Target;
    use rsh::history::History;
    use std::os::unix::fs::PermissionsExt;
    let dir = std::env::temp_dir().join(format!("rsh-custom-auth-{}", std::process::id()));
    std::fs::create_dir(&dir).unwrap();
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
    let path = dir.join("known.recent");
    std::thread::scope(|scope| {
        for i in 0..12 {
            let path = &path;
            scope.spawn(move || {
                AuthStore::save_host(path, &format!("host-{i}"), format!("test-{i}"), Some(2200 + i)).unwrap();
            });
        }
    });
    let history = History::path(&path);
    assert_eq!(history, dir.join("known.recent.recent"));
    History::record(&history, &Target::Rsh("host-0".into(), 1)).unwrap();
    let store = AuthStore::load(&path).unwrap();
    assert_eq!(store.hosts().len(), 12);
    for i in 0..12 {
        assert_eq!(store.port(&format!("host-{i}")), Some(2200 + i));
    }
    assert_eq!(std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777, 0o755);
    assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn recent_history_migrates_without_overwriting_other_files() {
    use rsh::{client::Target, history::History};
    let dir = std::env::temp_dir().join(format!("rsh-recent-{}", std::process::id()));
    let old = dir.join("known.recent");
    let new = History::path(&dir.join("known.prod"));
    let target = Target::Rsh("example".into(), 77);
    History::record(&old, &target).unwrap();
    let before = std::fs::read(&old).unwrap();
    History::record(&new, &Target::Rsh("example".into(), 78)).unwrap();
    assert!(History::load(&new).get(&target) > 0);
    assert_eq!(std::fs::read(&old).unwrap(), before);
    std::fs::write(&old, b"host fixture\n").unwrap();
    assert!(History::record(&old, &target).is_err());
    assert_eq!(std::fs::read(&old).unwrap(), b"host fixture\n");
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn bare_relative_auth_and_history_paths_work() {
    // Run in an isolated directory without changing cwd for concurrent tests.
    if std::env::var_os("RSH_TEST_BARE_AUTH_CHILD").is_some() {
        let auth = Path::new("known");
        AuthStore::save_host(auth, "host", "fixture".into(), None).unwrap();
        rsh::history::History::record(Path::new("known.recent"), &rsh::client::Target::Rsh("host".into(), 1)).unwrap();
        assert_eq!(AuthStore::load(auth).unwrap().hosts(), ["host"]);
        return;
    }
    let dir = std::env::temp_dir().join(format!("rsh-bare-auth-{}", std::process::id()));
    std::fs::create_dir(&dir).unwrap();
    let status = std::process::Command::new(std::env::current_exe().unwrap())
        .current_dir(&dir)
        .env("RSH_TEST_BARE_AUTH_CHILD", "1")
        .args(["--exact", "bare_relative_auth_and_history_paths_work"])
        .status().unwrap();
    assert!(status.success());
    assert!(dir.join("known.recent").is_file());
    std::fs::remove_dir_all(dir).unwrap();
}
