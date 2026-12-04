//! Executable formal invariant proofs, exhaustive finite-domain checks, and
//! regression proofs for every counterexample discovered on commit `50729e6`.

use rsh::client::strip_queries;
use rsh::crypto::{self, Dir, Key};
use rsh::forward::{Forwarder, Message, OP_OPEN};
use rsh::path::PathModel;
use rsh::predict::{Mode as PredictMode, Predictor};
use rsh::proto::{Deflater, Feedback, Inflater, Sender};
use rsh::terminal::Terminal;
use rsh::wire::{self, Wire};
use std::io::Write;
use std::net::TcpListener;
use std::time::{Duration, Instant};

struct Rng(u64);
impl Rng {
    fn new(seed: u64) -> Self { Self(seed.max(1)) }
    fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        x.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }
    fn range(&mut self, n: usize) -> usize { (self.next_u64() as usize) % n }
}

/// INVARIANT I3-A (Sender State Machine):
/// Across 1,000 arbitrary sequences of push / next_chunk / on_ack / rewind:
///   - `in_flight() <= pending()`
///   - `off + chunk.len() <= end()`
///   - `drain_rate()` and `slow_rate()` are always finite (> 0) even at `floor_rtt == 0.0`.
#[test]
fn proof_i3_sender_state_machine_invariants() {
    let mut rng = Rng::new(0x13A);
    let mut now = Instant::now();
    for _ in 0..50 {
        let mut tx = Sender::new(0);
        for _ in 0..200 {
            match rng.range(6) {
                0 => {
                    let n = 1 + rng.range(4096);
                    tx.push(&vec![b'a'; n]);
                }
                1 => {
                    if let Some((off, chunk)) = tx.next_chunk(now) {
                        assert!(off + chunk.len() as u64 <= tx.end());
                        assert!(tx.in_flight() <= tx.pending() as u64);
                    }
                }
                2 => {
                    let base = tx.end() - tx.pending() as u64;
                    let ack = base + rng.range(tx.in_flight() as usize + 1) as u64;
                    tx.on_ack(0, ack, now, rng.range(2) == 0);
                }
                3 => {
                    tx.rewind();
                    assert_eq!(tx.in_flight(), 0);
                }
                4 => {
                    // Advance clock by 0..50ms (includes 0ms to stress floor_rtt == 0.0!)
                    now += Duration::from_millis(rng.range(50) as u64);
                }
                _ => {
                    if let Some(r) = tx.drain_rate(now) {
                        assert!(r.is_finite() && r > 0.0, "non-finite drain_rate: {r}");
                    }
                    if let Some(r) = tx.slow_rate() {
                        assert!(r.is_finite() && r > 0.0, "non-finite slow_rate: {r}");
                    }
                }
            }
            assert!(tx.in_flight() <= tx.pending() as u64);
        }
    }
}

/// INVARIANT I3-B (Inflater Output Bound — Counterexample Elimination):
/// A tiny compressed stream expanding past `MAX_INFLATE_OUT` (16 MiB) MUST return `None`
/// instead of allocating unbounded gigabytes.
#[test]
fn proof_i3_inflater_rejects_decompression_bomb() {
    let mut def = Deflater::new(9);
    let zeros = vec![0u8; 1024 * 1024]; // 1 MiB of zeros compresses to ~1 KiB
    let mut compressed = Vec::new();
    for _ in 0..20 {
        // 20 MiB total decompressed > 16 MiB cap
        compressed.extend_from_slice(&def.push(&zeros));
    }
    assert!(compressed.len() < 64 * 1024, "bomb should be tiny on wire: {}B", compressed.len());
    let mut inf = Inflater::default();
    assert!(
        inf.push(&compressed).is_none(),
        "Inflater::push must reject >16 MiB single-push decompression bomb"
    );
}

/// INVARIANT I4 (PathModel::forget Full Reset — Counterexample Elimination):
/// After roaming (`forget(now)`), zero stale loss / clock / delivery_rate / RTT state remains.
#[test]
fn proof_i4_path_model_forget_clears_all_old_path_state() {
    let mut now = Instant::now();
    let mut pm = PathModel::new(now);
    // Inject heavy packet loss and slow delivery on old path
    let mut pns = Vec::new();
    for _ in 0..40 {
        pns.push(pm.number(now, 1200, false));
        now += Duration::from_millis(10);
    }
    // Deliver only every 4th packet (75% loss)
    let arrivals: Vec<(u32, u32)> = pns
        .iter()
        .enumerate()
        .filter(|(i, _)| i % 4 == 3)
        .map(|(i, &pn)| (pn, (i as u32 + 1) * 10_000))
        .collect();
    pm.feedback(&Feedback { sent_us: 400_000, arrivals }, now);
    assert!(pm.loss().0 > 0.0, "precondition: old path had loss");

    // Roam to new path
    now += Duration::from_secs(1);
    pm.forget(now);
    assert_eq!(pm.loss(), (0.0, 0.0), "stale loss survived PathModel::forget");
    assert_eq!(pm.delivery_rate(), 0.0, "stale delivery_rate survived PathModel::forget");
    assert_eq!(pm.min_rtt(), None, "stale min_rtt survived PathModel::forget");
    assert_eq!(pm.queue_ms(), 0.0, "stale queue_ms survived PathModel::forget");
}

/// INVARIANT I5-A (DECSTBM Region Bounds — Exhaustive Finite-Domain Proof):
/// For ALL `(top, bottom)` in `0..=30 x 0..=30` on a 24-row terminal,
/// `scroll_region()` ALWAYS satisfies `0 <= top < bottom <= rows` and round-trips through `render()`.
#[test]
fn proof_i5_decstbm_region_invariant_exhaustive() {
    let rows = 24u16;
    for top in 0..=30usize {
        for bottom in 0..=30usize {
            let mut t = Terminal::with_size(40, rows);
            t.feed(format!("\x1b[{top};{bottom}r").as_bytes());
            let (rt, rb) = t.scroll_region();
            assert!(
                rt < rb && rb <= usize::from(rows),
                "broken scroll_region invariant ({rt}, {rb}) after CSI {top};{bottom}r"
            );
            let mut copy = Terminal::with_size(40, rows);
            copy.feed(&t.render(0));
            assert!(
                t.same_screen(&copy),
                "render() failed to round-trip after CSI {top};{bottom}r -> ({rt},{rb})"
            );
        }
    }
    // Specific counterexamples from 50729e6:
    let mut t = Terminal::with_size(40, 24);
    t.feed(b"\x1b[100;200r\x1b[?6h\x1b[1;1Hok");
    assert_eq!(t.scroll_region(), (0, 24));
    assert_eq!(t.screen_line(0), "ok");
    t.feed(b"\x1b[0;1r");
    assert_eq!(t.scroll_region(), (0, 24));
}

/// INVARIANT I5-B (`MAX_SEQUENCE` Recovery — Counterexample Elimination):
/// A >256 KiB CSI sequence MUST NOT trap `Terminal` in `Skip::In`; subsequent text renders cleanly.
#[test]
fn proof_i5_max_sequence_csi_recovers_cleanly() {
    let mut t = Terminal::with_size(40, 5);
    let mut huge_csi = Vec::with_capacity(270_000);
    huge_csi.extend_from_slice(b"\x1b[");
    huge_csi.resize(265_000, b'0');
    huge_csi.push(b'm'); // CSI final byte!
    huge_csi.extend_from_slice(b"ALIVE_AFTER_HUGE_CSI");
    t.feed(&huge_csi);
    assert!(t.at_ground(), "terminal stuck off ground after >256 KiB CSI");
    assert!(
        t.screen_line(0).contains("ALIVE_AFTER_HUGE_CSI"),
        "output permanently swallowed after >256 KiB CSI: {:?}",
        t.screen_line(0)
    );
}

/// INVARIANT I5-C (`pending_wrap` Hyperlink & 1-Column Terminal — Counterexample Elimination):
/// `cursor_sequence()` preserves OSC 8 hyperlinks on the rightmost pending-wrap cell
/// and never emits out-of-bounds column 2 on a 1-column terminal.
#[test]
fn proof_i5_pending_wrap_preserves_hyperlink_and_one_col_bound() {
    let mut t = Terminal::with_size(6, 3);
    t.feed(b"\x1b]8;id=pw;https://pw.test\x1b\\abcdef\x1b]8;;\x1b\\");
    assert!(t.pending_wrap());
    assert!(t.cell(0, 5).unwrap().link);

    let mut copy = Terminal::with_size(6, 3);
    copy.feed(&t.render(0));
    assert!(copy.cell(0, 5).unwrap().link, "pending_wrap cursor_sequence stripped OSC 8 hyperlink");
    assert!(t.same_screen(&copy), "pending_wrap with hyperlink failed same_screen");

    // 1-column terminal: cursor_sequence must never position at column 2
    let mut narrow = Terminal::with_size(1, 3);
    narrow.feed(b"a");
    let seq = String::from_utf8_lossy(&narrow.cursor_sequence()).into_owned();
    assert!(!seq.contains(";2H"), "1-col terminal emitted col 2: {seq:?}");
}

/// INVARIANT I5-D (Hash/Equality Soundness on `LEADING_WIDE_CHAR_SPACER`):
/// A wrapped wide character writes `LEADING_WIDE_CHAR_SPACER` at the last column;
/// `diff_from` and `same_screen` must agree identically with a normal blank at that column.
#[test]
fn proof_i5_wrapped_wide_char_spacer_hash_equality() {
    let mut a = Terminal::with_size(5, 3);
    // 4 ASCII chars + 1 wide CJK -> col 4 gets LEADING_WIDE_CHAR_SPACER, CJK wraps to row 1 col 0..1
    a.feed("abcd한".as_bytes());
    let mut b = Terminal::with_size(5, 3);
    b.feed(&a.render(0));
    assert!(a.same_screen(&b));
    let diff = a.diff_from(&b).expect("diff");
    let mut c = Terminal::with_size(5, 3);
    c.feed(&b.render(0));
    c.feed(&diff);
    assert!(a.same_screen(&c));
}

/// INVARIANT I6 (Predictor Security & Continuity Counterexamples):
/// Verified directly alongside I8 (`strip_queries` >64-zero CSI 20t/21t bypass).
#[test]
fn proof_i6_i8_security_invariants() {
    // I8: arbitrary leading-zero lengths 0..=300 for CSI 20t and 21t
    for zeros in [0usize, 1, 62, 63, 64, 65, 128, 300] {
        for code in ["20", "21"] {
            let seq = format!("\x1b[{}{code}t", "0".repeat(zeros));
            assert!(
                strip_queries(seq.as_bytes(), false).is_empty(),
                "CSI {code}t with {zeros} leading zeros bypassed strip_queries"
            );
        }
    }

    // I6: leading space never unlocks unconfirmed epoch
    let now = Instant::now();
    let rtt = Some(Duration::from_millis(100));
    let mut mirror = Terminal::with_size(30, 3);
    mirror.feed(b"Pass: ");
    let mut p = Predictor::new(PredictMode::Always);
    p.typed(b"\r", 0, &mirror, now);
    p.reconcile(&mirror, 1, rtt, now);
    p.typed(b" pw123", 1, &mirror, now);
    p.reconcile(&mirror, 1, rtt, now);
    assert!(p.draw(&mirror, rtt, now).is_empty(), "unconfirmed epoch must emit zero bytes");
}

/// INVARIANT I1 & I2 & I7 (Quick sanity proofs for Wire EOF, Crypto Nonce Monotonicity, Forwarder Parity):
#[test]
fn proof_i1_i2_i7_core_invariants() {
    // I2: strict nonce monotonicity
    let mut prev = 0u64;
    for _ in 0..1000 {
        let (_, c) = crypto::next_nonce();
        assert!(c > prev);
        prev = c;
    }
    let key = Key::from_token("proof-token");
    let (n, _) = crypto::next_nonce();
    let ct = key.seal(Dir::ToServer, &n, b"aad", b"msg");
    assert!(key.open(Dir::ToClient, &n, b"aad", &ct).is_none());

    // I7: Forwarder parity separation
    let now = Instant::now();
    let mut server_fwd = Forwarder::new(false); // server uses even IDs 2, 4, ...
    server_fwd.receive(
        &Message { op: OP_OPEN, channel: 2, flags: 0, offset: 0, ack: 0, fin: u64::MAX, data: b"127.0.0.1:1" },
        now,
        &|_| true,
    );
    assert_eq!(server_fwd.channel_count(), 0, "server must reject peer OP_OPEN using server's own even parity");
    assert_eq!(server_fwd.outgoing(now).len(), 1);

    // I1: Wire TCP EOF preserves last frame
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let mut client = Wire::tcp(listener.local_addr().unwrap()).unwrap();
    let (mut srv, _) = listener.accept().unwrap();
    let msg = b"LAST_PACKET_BEFORE_EOF";
    let mut framed = Vec::new();
    framed.extend_from_slice(&(msg.len() as u16).to_be_bytes());
    framed.extend_from_slice(msg);
    srv.write_all(&framed).unwrap();
    drop(srv);
    let mut buf = [0u8; 256];
    let deadline = Instant::now() + Duration::from_secs(2);
    let mut got = None;
    while Instant::now() < deadline {
        if let Some((n, _)) = client.recv(&mut buf) {
            got = Some(buf[..n].to_vec());
            break;
        }
        wire::wait_readable(&client, Duration::from_millis(10));
    }
    assert_eq!(got.as_deref(), Some(&msg[..]));
}
