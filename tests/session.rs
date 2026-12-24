use rsh::client::{self, Attached, Input, Outcome};
use rsh::crypto::Key;
use rsh::net::{self, HelloReply, HostMux};
use rsh::proto::{self, Action, ClientStream, KIND_STREAM};
use rsh::server::{Server, OUTPUT_BACKLOG};
use rsh::terminal::Terminal;
use std::net::{SocketAddr, UdpSocket};
use std::os::fd::AsRawFd;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

const HOST: &str = "box.example";
const TOKEN: &str = "tok";

fn server() -> Server {
    let server = Server::spawn();
    server.allow(HOST, TOKEN);
    server
}

/// A new server on the port of one just dropped. A child another test
/// forked holds a copy of the old socket until it execs, so the port can
/// stay taken for a moment.
fn restart(addr: SocketAddr) -> Server {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        match Server::bind(addr, &rsh::net::AuthStore::new()) {
            Ok(server) => return server,
            Err(err) if err.kind() == std::io::ErrorKind::AddrInUse && Instant::now() < deadline => {
                thread::sleep(Duration::from_millis(5));
            }
            Err(err) => panic!("bind {addr} again: {err}"),
        }
    }
}

/// The session `name` with its shell ready, before a test's own client
/// attaches: what is measured there does not include the shell's start.
fn shell(server: &Server, name: &str) {
    let mut mux = HostMux::new();
    let attached = attach(server.addr(), &mut mux, Action::Named(name.into()), &[]);
    server.wait_for_shell(attached.session);
}

fn key() -> Key {
    Key::from_token(TOKEN)
}

fn attach(peer: SocketAddr, mux: &mut HostMux, action: Action, command: &[&str]) -> Attached {
    let sock = mux.socket_for(HOST, peer).unwrap();
    let command: Vec<String> = command.iter().map(|s| s.to_string()).collect();
    let hello = net::new_hello(HOST, action, (80, 24), &command);
    match net::hello(&sock, peer, &key(), &hello).unwrap() {
        HelloReply::Ready(ready) => Attached::new(HOST, peer, &key(), *ready),
        HelloReply::Denied(reason) => panic!("denied: {reason}"),
    }
}

fn run_script(peer: SocketAddr, action: Action, script: &str) -> (Attached, Outcome, Vec<u8>) {
    let mut mux = HostMux::new();
    let attached = attach(peer, &mut mux, action, &[]);
    let mut out = Vec::new();
    let outcome = client::run(
        &mut mux,
        &attached,
        Input::Script(script.as_bytes().to_vec()),
        &mut out,
        client::Options {
            size: (80, 24),
            escape: None,
            raw: None,
            forwarder: None,
            allowed_targets: Vec::new(),
            sessions: None,
            frames: None,
            tmux: None,
            clipboard_read: false, notifications: true, inspect: false, show_stats: false, controls: None,
        },
    )
    .unwrap();
    (attached, outcome, out)
}

fn screen(bytes: &[u8]) -> String {
    let mut term = Terminal::with_size(80, 24);
    term.feed(bytes);
    (0..24).map(|row| term.screen_line(row)).collect::<Vec<_>>().join("\n")
}

/// Forwards datagrams both ways, dropping, duplicating and reordering some.
struct LossyProxy {
    addr: SocketAddr,
    stop: Arc<AtomicBool>,
}

impl LossyProxy {
    fn start(server: SocketAddr, loss_percent: u64) -> Self {
        let front = UdpSocket::bind("127.0.0.1:0").unwrap();
        let back = UdpSocket::bind("127.0.0.1:0").unwrap();
        front.set_nonblocking(true).unwrap();
        back.set_nonblocking(true).unwrap();
        let addr = front.local_addr().unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let done = Arc::clone(&stop);
        thread::spawn(move || {
            let mut client: Option<SocketAddr> = None;
            let mut seed: u64 = 0x2545_f491_4f6c_dd1d;
            let mut held: Option<(Vec<u8>, bool)> = None;
            let mut buf = vec![0u8; 65536];
            while !done.load(Ordering::Relaxed) {
                let mut fds = [
                    libc::pollfd { fd: front.as_raw_fd(), events: libc::POLLIN, revents: 0 },
                    libc::pollfd { fd: back.as_raw_fd(), events: libc::POLLIN, revents: 0 },
                ];
                unsafe { libc::poll(fds.as_mut_ptr(), 2, 20) };
                for (index, upstream) in [(0, true), (1, false)] {
                    let sock = if upstream { &front } else { &back };
                    while let Ok((n, from)) = sock.recv_from(&mut buf) {
                        let _ = index;
                        if upstream {
                            client = Some(from);
                        }
                        seed ^= seed << 13;
                        seed ^= seed >> 7;
                        seed ^= seed << 17;
                        let roll = seed % 100;
                        let data = buf[..n].to_vec();
                        let send = |bytes: &[u8], up: bool| {
                            if up {
                                let _ = back.send_to(bytes, server);
                            } else if let Some(client) = client {
                                let _ = front.send_to(bytes, client);
                            }
                        };
                        if roll < loss_percent {
                            continue;
                        }
                        if roll < loss_percent + 5 {
                            if let Some((old, up)) = held.replace((data, upstream)) {
                                send(&old, up);
                            }
                            continue;
                        }
                        send(&data, upstream);
                        if roll > 95 {
                            send(&data, upstream);
                        }
                        if let Some((old, up)) = held.take() {
                            send(&old, up);
                        }
                    }
                }
            }
        });
        Self { addr, stop }
    }
}

impl Drop for LossyProxy {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

#[test]
fn shell_output_and_resume_redraws_screen() {
    let server = server();
    shell(&server, "work");
    let (first, outcome, out) = run_script(server.addr(), Action::Named("work".into()), "echo MARK:$RSH_SESSION\n");
    assert_eq!(outcome, Outcome::Detached);
    let text = String::from_utf8_lossy(&out);
    assert!(text.contains(&format!("MARK:{}", first.session)), "{text}");
    let (second, _, out) = run_script(server.addr(), Action::Named("work".into()), "");
    assert_eq!(second.session, first.session);
    assert_ne!(second.attach, first.attach);
    let view = screen(&out);
    assert!(view.contains(&format!("MARK:{}", first.session)), "{view}");
}

/// A UDP relay that delays every datagram by `delay` each way, counting
/// the bytes that reach the client.
struct DelayProxy {
    addr: SocketAddr,
    /// Bytes that went to the client.
    down_bytes: Arc<std::sync::atomic::AtomicUsize>,
    stop: Arc<AtomicBool>,
}

impl DelayProxy {
    fn start(server: SocketAddr, delay: Duration) -> Self {
        use std::collections::VecDeque;
        use std::sync::Mutex;
        let front = Arc::new(UdpSocket::bind("127.0.0.1:0").unwrap());
        let back = Arc::new(UdpSocket::bind("127.0.0.1:0").unwrap());
        for sock in [&front, &back] {
            sock.set_read_timeout(Some(Duration::from_millis(20))).unwrap();
        }
        let addr = front.local_addr().unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let down_bytes = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        // Datagrams due at a time, going up (to the server) or not.
        type Queue = Mutex<VecDeque<(Instant, bool, Vec<u8>)>>;
        let queue: Arc<Queue> = Arc::default();
        let client: Arc<Mutex<Option<SocketAddr>>> = Arc::default();
        for upstream in [true, false] {
            let (sock, queue, client, stop) = (if upstream { Arc::clone(&front) } else { Arc::clone(&back) }, Arc::clone(&queue), Arc::clone(&client), Arc::clone(&stop));
            thread::spawn(move || {
                let mut buf = vec![0u8; 65536];
                while !stop.load(Ordering::Relaxed) {
                    if let Ok((n, from)) = sock.recv_from(&mut buf) {
                        if upstream {
                            *client.lock().unwrap() = Some(from);
                        }
                        queue.lock().unwrap().push_back((Instant::now() + delay, upstream, buf[..n].to_vec()));
                    }
                }
            });
        }
        let (done, counted) = (Arc::clone(&stop), Arc::clone(&down_bytes));
        thread::spawn(move || {
            while !done.load(Ordering::Relaxed) {
                let due: Vec<(bool, Vec<u8>)> = {
                    let mut queue = queue.lock().unwrap();
                    let now = Instant::now();
                    let mut due = Vec::new();
                    while queue.front().is_some_and(|(at, _, _)| *at <= now) {
                        let (_, up, bytes) = queue.pop_front().unwrap();
                        due.push((up, bytes));
                    }
                    due
                };
                for (up, bytes) in due {
                    if up {
                        let _ = back.send_to(&bytes, server);
                    } else if let Some(client) = *client.lock().unwrap() {
                        counted.fetch_add(bytes.len(), Ordering::Relaxed);
                        let _ = front.send_to(&bytes, client);
                    }
                }
                thread::sleep(Duration::from_millis(1));
            }
        });
        Self { addr, down_bytes, stop }
    }
}

impl Drop for DelayProxy {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

#[test]
fn output_over_a_slow_round_trip_is_compressed_and_exact() {
    let server = server();
    let proxy = DelayProxy::start(server.addr(), Duration::from_millis(25));
    shell(&server, "far");
    let (_, outcome, out) = run_script(proxy.addr, Action::Named("far".into()), "sleep 1; yes abcdefgh | head -n 2000; echo DONE-$((6*7))\n");
    assert_eq!(outcome, Outcome::Detached);
    let text = String::from_utf8_lossy(&out);
    assert!(text.contains("DONE-42"), "{}", &text[text.len().saturating_sub(300)..]);
    assert_eq!(text.matches("abcdefgh\r\n").count(), 2000, "every line, once");
    // 50 ms round trips: the output (20 KB on the terminal) went deflated,
    // in less than its own size although each datagram went twice (as at
    // the start of an attachment); plain it would be over 40 KB. Read in
    // small pieces under load, it does not compress much better.
    let wire = proxy.down_bytes.load(Ordering::Relaxed);
    assert!(wire < 20_000, "{wire} bytes reached the client");
}

#[test]
fn where_udp_is_blocked_the_session_goes_over_tcp() {
    let server = server();
    server.set_drop_udp(true);
    let started = Instant::now();
    // A listing (with less time than a handshake) goes over TCP too.
    assert!(net::list_sessions(server.addr(), &key()).unwrap().is_empty());
    shell(&server, "tcp");
    let (first, outcome, out) = run_script(server.addr(), Action::Named("tcp".into()), "seq 1 30000; echo MARK:$RSH_SESSION\n");
    assert_eq!(outcome, Outcome::Detached);
    assert!(first.wire.borrow().is_none(), "run took the connection");
    let text = String::from_utf8_lossy(&out);
    assert!(text.contains(&format!("MARK:{}", first.session)), "tail: {}", &text[text.len().saturating_sub(300)..]);
    assert!(text.contains("\r\n29999\r\n30000\r\n"), "the output, whole");
    // The second time TCP is tried at once.
    let again = Instant::now();
    let (second, _, out) = run_script(server.addr(), Action::Named("tcp".into()), "");
    assert_eq!(second.session, first.session);
    assert!(screen(&out).contains(&format!("MARK:{}", first.session)));
    assert!(again.elapsed() < Duration::from_secs(2), "{:?} then {:?}", again - started, again.elapsed());
    let listed = net::list_sessions(server.addr(), &key()).unwrap();
    assert!(listed.iter().any(|s| s.id == first.session));
}

#[test]
fn idle_tcp_connections_do_not_shut_out_clients() {
    let server = server();
    server.set_drop_udp(true);
    let idle: Vec<_> = (0..300)
        .map(|_| {
            // More at once than the listen queue holds are reset on a busy machine.
            let deadline = Instant::now() + Duration::from_secs(10);
            loop {
                match std::net::TcpStream::connect(server.addr()) {
                    Ok(stream) => return stream,
                    Err(err) => assert!(Instant::now() < deadline, "{err}"),
                }
                thread::sleep(Duration::from_millis(5));
            }
        })
        .collect();
    thread::sleep(Duration::from_millis(300));
    shell(&server, "crowd");
    let (_, outcome, out) = run_script(server.addr(), Action::Named("crowd".into()), "echo MARK-$((6*7))\n");
    assert_eq!(outcome, Outcome::Detached);
    assert!(String::from_utf8_lossy(&out).contains("MARK-42"));
    drop(idle);
}

#[test]
fn input_past_the_pty_backlog_arrives_whole_over_tcp() {
    let server = server();
    server.set_drop_udp(true);
    // 600 KB sent while the program sleeps: more than the server queues for
    // the pty, so part is dropped there and must come again.
    let mut mux = HostMux::new();
    let attached = attach(server.addr(), &mut mux, Action::Named("paste".into()), &[
        "stty raw -echo && printf 'PTY_READY\\r\\n' && sleep 2 && bytes=$(head -c 600000 | wc -c) && sleep 1 && printf 'BYTES:%s\\r\\n' \"$bytes\" && head -c 1 >/dev/null",
    ]);
    // Wait for raw mode before sending any bytes.
    let deadline = Instant::now() + Duration::from_secs(5);
    while !server
        .session_screen(attached.session)
        .is_some_and(|rows| rows.iter().any(|line| line == "PTY_READY"))
    {
        assert!(Instant::now() < deadline, "remote command did not set raw mode");
        thread::sleep(Duration::from_millis(5));
    }
    // The program ends only when typed to again: on a busy machine it may
    // still be counting when the first client's quiet spell is over.
    let outcome = client::run(
        &mut mux,
        &attached,
        Input::Script("x\n".repeat(300_000).into_bytes()),
        &mut Vec::new(),
        client::Options { size: (80, 24), escape: None, raw: None, forwarder: None, allowed_targets: Vec::new(), sessions: None, frames: None, tmux: None, clipboard_read: false, notifications: true, inspect: false, show_stats: false, controls: None },
    )
    .unwrap();
    assert_eq!(outcome, Outcome::Detached);
    let deadline = Instant::now() + Duration::from_secs(60);
    while !server.session_screen(attached.session).is_some_and(|rows| rows.iter().any(|line| line.starts_with("BYTES:"))) {
        assert!(Instant::now() < deadline, "not all input arrived: {:?}", server.session_screen(attached.session));
        thread::sleep(Duration::from_millis(5));
    }
    let attached = attach(server.addr(), &mut mux, Action::Named("paste".into()), &[]);
    let mut out = Vec::new();
    let outcome = client::run(
        &mut mux,
        &attached,
        Input::Script(b"\n".to_vec()),
        &mut out,
        client::Options { size: (80, 24), escape: None, raw: None, forwarder: None, allowed_targets: Vec::new(), sessions: None, frames: None, tmux: None, clipboard_read: false, notifications: true, inspect: false, show_stats: false, controls: None },
    )
    .unwrap();
    let screen = screen(&out);
    assert_eq!(outcome, Outcome::Exited(0), "{screen}");
    assert!(
        screen.lines().any(|line| line.strip_prefix("BYTES:").is_some_and(|count| count.trim() == "600000")),
        "{screen}"
    );
}

/// Relays TCP connections to `server`; `cut` breaks the ones open.
struct TcpProxy {
    addr: SocketAddr,
    open: Arc<std::sync::Mutex<Vec<std::net::TcpStream>>>,
    accepted: Arc<std::sync::atomic::AtomicUsize>,
}

impl TcpProxy {
    fn start(server: SocketAddr) -> Self {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let open = Arc::new(std::sync::Mutex::new(Vec::new()));
        let list = Arc::clone(&open);
        let accepted = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let count = Arc::clone(&accepted);
        thread::spawn(move || {
            for front in listener.incoming().flatten() {
                count.fetch_add(1, Ordering::Relaxed);
                let back = std::net::TcpStream::connect(server).unwrap();
                list.lock().unwrap().extend([front.try_clone().unwrap(), back.try_clone().unwrap()]);
                for (mut from, mut to) in [(front.try_clone().unwrap(), back.try_clone().unwrap()), (back, front)] {
                    thread::spawn(move || {
                        let _ = std::io::copy(&mut from, &mut to);
                        let _ = to.shutdown(std::net::Shutdown::Both);
                    });
                }
            }
        });
        Self { addr, open, accepted }
    }

    fn cut(&self) {
        for stream in self.open.lock().unwrap().drain(..) {
            let _ = stream.shutdown(std::net::Shutdown::Both);
        }
    }
}

#[test]
fn a_broken_tcp_connection_is_made_again() {
    let server = server();
    shell(&server, "cut");
    // Nothing answers UDP at the proxy's port.
    let proxy = TcpProxy::start(server.addr());
    let cutter = {
        let open = Arc::clone(&proxy.open);
        thread::spawn(move || {
            for _ in 0..2 {
                thread::sleep(Duration::from_millis(4500));
                for stream in open.lock().unwrap().drain(..) {
                    let _ = stream.shutdown(std::net::Shutdown::Both);
                }
            }
        })
    };
    // Output with no pause the script would take for its end, across the cuts.
    let script = "for i in $(seq 1 80); do echo L$i; sleep 0.1; done; echo DONE-$((6*7))\n";
    let (_, outcome, out) = run_script(proxy.addr, Action::Named("cut".into()), script);
    cutter.join().unwrap();
    proxy.cut();
    assert_eq!(outcome, Outcome::Detached);
    let text = String::from_utf8_lossy(&out);
    assert!(text.contains("DONE-42"), "tail: {}", &text[text.len().saturating_sub(300)..]);
    assert!(text.contains("\r\nL79\r\nL80\r\n"));
    assert_eq!(proxy.accepted.load(Ordering::Relaxed), 3, "connected again after each cut");
}

#[test]
fn compression_asked_for_works_on_a_fast_link_too() {
    let server = server();
    shell(&server, "asked");
    let proxy = DelayProxy::start(server.addr(), Duration::ZERO);
    let mut mux = HostMux::new();
    let sock = mux.socket_for(HOST, proxy.addr).unwrap();
    let mut hello = net::new_hello(HOST, Action::Named("asked".into()), (80, 24), &[]);
    hello.features |= proto::FEATURE_COMPRESS;
    let attached = match net::hello(&sock, proxy.addr, &key(), &hello).unwrap() {
        HelloReply::Ready(ready) => Attached::new(HOST, proxy.addr, &key(), *ready),
        HelloReply::Denied(reason) => panic!("denied: {reason}"),
    };
    let mut out = Vec::new();
    let script = b"sleep 1; yes abcdefgh | head -n 20000; echo DONE-$((6*7))\n".to_vec();
    let options = client::Options { size: (80, 24), escape: None, raw: None, forwarder: None, allowed_targets: Vec::new(), sessions: None, frames: None, tmux: None, clipboard_read: false, notifications: true, inspect: false, show_stats: false, controls: None };
    let outcome = client::run(&mut mux, &attached, Input::Script(script), &mut out, options).unwrap();
    assert_eq!(outcome, Outcome::Detached);
    let text = String::from_utf8_lossy(&out);
    assert!(text.contains("DONE-42"), "{}", &text[text.len().saturating_sub(300)..]);
    assert_eq!(text.matches("abcdefgh\r\n").count(), 20000, "every line, once");
    // 200 KB on the terminal, a quarter of it on the wire at most: one
    // deflate stream from the first byte (about 15 KB, more when the
    // output is read in small pieces under load; plain it is over 200 KB).
    let wire = proxy.down_bytes.load(Ordering::Relaxed);
    assert!(wire < 50_000, "{wire} bytes reached the client");
}

#[test]
fn output_is_exact_through_loss_duplication_and_reordering() {
    let server = server();
    let proxy = LossyProxy::start(server.addr(), 20);
    shell(&server, "lossy");
    let (_, outcome, out) = run_script(proxy.addr, Action::Named("lossy".into()), "seq 1 30000; echo DONE-$((6*7))\n");
    assert_eq!(outcome, Outcome::Detached);
    let text = String::from_utf8_lossy(&out);
    assert!(text.contains("DONE-42"), "tail: {}", &text[text.len().saturating_sub(300)..]);
    let numbers: Vec<u32> = text
        .split("\r\n")
        .filter_map(|line| {
            let line = line.rsplit('\x07').next().unwrap_or(line);
            // Bash can prefix the first number with its bracketed-paste reset.
            let line = line.strip_prefix("\x1b[?2004l").unwrap_or(line);
            line.trim().parse::<u32>().ok()
        })
        .collect();
    let start = numbers.iter().position(|n| *n == 1).unwrap();
    let run: Vec<u32> = numbers[start..start + 30000].to_vec();
    assert_eq!(run, (1..=30000).collect::<Vec<_>>());
}

#[test]
fn command_session_reports_exit_code_and_is_removed() {
    let server = server();
    let mut mux = HostMux::new();
    let attached = attach(server.addr(), &mut mux, Action::Default, &["echo hi-from-cmd; exit 7"]);
    let mut out = Vec::new();
    let outcome = client::run(
        &mut mux,
        &attached,
        Input::Script(Vec::new()),
        &mut out,
        client::Options { size: (80, 24), escape: None, raw: None, forwarder: None, allowed_targets: Vec::new(), sessions: None, frames: None, tmux: None, clipboard_read: false, notifications: true, inspect: false, show_stats: false, controls: None },
    )
    .unwrap();
    assert_eq!(outcome, Outcome::Exited(7));
    assert!(String::from_utf8_lossy(&out).contains("hi-from-cmd"));
    let deadline = Instant::now() + Duration::from_secs(3);
    while server.session_ids().contains(&attached.session) && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(20));
    }
    assert!(!server.session_ids().contains(&attached.session));
}

#[test]
fn second_client_takes_over_and_first_is_kicked() {
    let server = server();
    let mut mux_a = HostMux::new();
    let a = attach(server.addr(), &mut mux_a, Action::Named("shared".into()), &[]);
    let mut mux_b = HostMux::new();
    let b = attach(server.addr(), &mut mux_b, Action::Named("shared".into()), &[]);
    assert_eq!(a.session, b.session);
    let mut out = Vec::new();
    let outcome = client::run(
        &mut mux_a,
        &a,
        Input::Script(b"echo hi\n".to_vec()),
        &mut out,
        client::Options { size: (80, 24), escape: None, raw: None, forwarder: None, allowed_targets: Vec::new(), sessions: None, frames: None, tmux: None, clipboard_read: false, notifications: true, inspect: false, show_stats: false, controls: None },
    )
    .unwrap();
    assert!(matches!(outcome, Outcome::Kicked(ref reason) if reason.contains("another client")), "{outcome:?}");
}

#[test]
fn server_adopts_new_client_address() {
    let server = server();
    let mut mux = HostMux::new();
    let attached = attach(server.addr(), &mut mux, Action::Named("roam".into()), &[]);
    let first = mux.local_addr(HOST).unwrap();
    let send = |sock: &UdpSocket| {
        let stream = ClientStream { scroll: None,
            flags: 0,
            cols: 80,
            rows: 24,
            out_gen: 0,
            out_ack: 0,
            in_offset: 0,
            feedback: &[],
            data: b"",
        };
        let bytes = proto::seal(&attached.key, proto::Dir::ToServer, KIND_STREAM, attached.attach, &stream.encode());
        sock.send_to(&bytes, server.addr()).unwrap();
    };
    let old = mux.socket(HOST).unwrap();
    let new = mux.rebind(HOST).unwrap();
    assert_ne!(new.local_addr().unwrap(), first);
    send(&new);
    thread::sleep(Duration::from_millis(100));
    assert_eq!(server.last_addr(attached.session).map(|a| a.port()), Some(first.port()), "one packet does not move it");
    send(&new);
    let deadline = Instant::now() + Duration::from_secs(2);
    while server.last_addr(attached.session).map(|a| a.port()) != Some(new.local_addr().unwrap().port()) {
        assert!(Instant::now() < deadline, "server kept {:?}", server.last_addr(attached.session));
        thread::sleep(Duration::from_millis(10));
    }
    let replayed_old_counter = {
        let stream = ClientStream { scroll: None, flags: 0, cols: 80, rows: 24, out_gen: 0, out_ack: 0, in_offset: 0, feedback: &[], data: b"" };
        proto::seal(&attached.key, proto::Dir::ToServer, KIND_STREAM, attached.attach, &stream.encode())
    };
    send(&new);
    old.send_to(&replayed_old_counter, server.addr()).unwrap();
    thread::sleep(Duration::from_millis(100));
    assert_eq!(server.last_addr(attached.session).unwrap().port(), new.local_addr().unwrap().port());
}

#[test]
fn reattach_after_server_moves_port() {
    let server = server();
    shell(&server, "move");
    let (first, _, _) = run_script(server.addr(), Action::Named("move".into()), "export KEEP=survives; echo set\n");
    let moved = server.rebind().unwrap();
    shell(&server, "move");
    let (again, _, out) = run_script(moved, Action::Attach(first.session), "echo GOT:$KEEP\n");
    assert_eq!(again.session, first.session);
    assert!(String::from_utf8_lossy(&out).contains("GOT:survives"));
}

#[test]
fn backlog_is_bounded_for_silent_client_and_dropped_when_detached() {
    let server = server();
    let mut mux = HostMux::new();
    let attached = attach(server.addr(), &mut mux, Action::Default, &["yes 0123456789012345678901234567890123456789"]);
    let mut peak = 0;
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(2) {
        peak = peak.max(server.backlog(attached.session).unwrap_or(0));
        thread::sleep(Duration::from_millis(20));
    }
    assert!(peak > 0);
    assert!(peak <= OUTPUT_BACKLOG + 256 * 1024, "peak {peak}");
    let killed = net::kill_sessions(server.addr(), &key(), HOST, &attached.session.to_string()).unwrap();
    assert_eq!(killed, vec![attached.session]);
}

#[test]
fn kill_by_name_and_list() {
    let server = server();
    let (a, _, _) = run_script(server.addr(), Action::Named("one".into()), "");
    let (b, _, _) = run_script(server.addr(), Action::Named("two".into()), "");
    let listed = net::list_sessions(server.addr(), &key()).unwrap();
    assert_eq!(listed.len(), 2);
    assert!(listed.iter().all(|s| s.alive && !s.attached));
    assert_eq!(net::kill_sessions(server.addr(), &key(), HOST, "two").unwrap(), vec![b.session]);
    let deadline = Instant::now() + Duration::from_secs(3);
    while server.session_ids().contains(&b.session) {
        assert!(Instant::now() < deadline);
        thread::sleep(Duration::from_millis(20));
    }
    assert!(server.session_ids().contains(&a.session));
    assert!(net::kill_sessions(server.addr(), &Key::from_token("wrong"), HOST, "one").is_err());
}

#[test]
fn wrong_token_gets_no_reply_and_replayed_hello_does_nothing() {
    let server = server();
    let wrong = Key::from_token("nope");
    let err = net::list_sessions_wait(server.addr(), &wrong, Duration::from_millis(400)).unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::TimedOut);
    let sock = UdpSocket::bind("127.0.0.1:0").unwrap();
    sock.set_read_timeout(Some(Duration::from_millis(500))).unwrap();
    let mut hello = net::new_hello(HOST, Action::Named("once".into()), (80, 24), &[]);
    hello.client_pub = rsh::crypto::ephemeral().1;
    let bytes = proto::seal(&key(), proto::Dir::ToServer, proto::KIND_HELLO, key().id(), &hello.encode());
    let mut buf = vec![0u8; 65536];
    let mut readies = Vec::new();
    for _ in 0..2 {
        sock.send_to(&bytes, server.addr()).unwrap();
        let (n, _) = sock.recv_from(&mut buf).unwrap();
        let packet = proto::open(&key(), proto::Dir::ToClient, &buf[..n]).unwrap();
        assert_eq!(packet.kind, proto::KIND_READY);
        readies.push(proto::Ready::decode(&packet.payload).unwrap());
    }
    assert_eq!(readies[0], readies[1], "a retry gets the same answer");
    let elsewhere = UdpSocket::bind("127.0.0.1:0").unwrap();
    elsewhere.set_read_timeout(Some(Duration::from_millis(300))).unwrap();
    elsewhere.send_to(&bytes, server.addr()).unwrap();
    assert!(elsewhere.recv_from(&mut buf).is_err(), "a replay is not reflected to another address");
    thread::sleep(Duration::from_millis(100));
    assert!(server.session_ids().is_empty(), "nothing happens without CONFIRM");
}

#[test]
fn stale_attachment_is_told_after_server_restart() {
    let server = server();
    let mut mux = HostMux::new();
    let attached = attach(server.addr(), &mut mux, Action::Default, &[]);
    let addr = server.addr();
    drop(server);
    let fresh = restart(addr);
    fresh.allow(HOST, TOKEN);
    let started = Instant::now();
    let mut out = Vec::new();
    let outcome = client::run(
        &mut mux,
        &attached,
        Input::Script(b"x".to_vec()),
        &mut out,
        client::Options { size: (80, 24), escape: None, raw: None, forwarder: None, allowed_targets: Vec::new(), sessions: None, frames: None, tmux: None, clipboard_read: false, notifications: true, inspect: false, show_stats: false, controls: None },
    )
    .unwrap();
    assert!(matches!(outcome, Outcome::Kicked(ref reason) if reason.contains("no longer has")), "{outcome:?}");
    assert!(started.elapsed() < Duration::from_secs(15));
}

#[test]
fn tty_prompts_to_reconnect_or_quit_after_server_restart() {
    use std::io::{self, Write};
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::sync::Mutex;

    struct Screen(Arc<Mutex<Terminal>>);
    impl Write for Screen {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.0.lock().unwrap().feed(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    for (key, expected_reconnect) in [
        (b"\r".as_slice(), true),
        (b"q".as_slice(), false),
        (b"\x1b".as_slice(), false),
    ] {
        let server = server();
        let mut mux = HostMux::new();
        let attached = attach(server.addr(), &mut mux, Action::Named("deadlock".into()), &[]);
        let addr = server.addr();
        drop(server);
        let fresh = restart(addr);
        fresh.allow(HOST, TOKEN);

        let mut fds = [-1; 2];
        assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
        unsafe { libc::fcntl(fds[0], libc::F_SETFL, libc::O_NONBLOCK); }
        let read = unsafe { OwnedFd::from_raw_fd(fds[0]) };
        let mut write = unsafe { std::fs::File::from_raw_fd(fds[1]) };
        let screen = Arc::new(Mutex::new(Terminal::with_size(80, 24)));
        let mut out = Screen(screen.clone());

        let worker = thread::spawn(move || {
            client::run(
                &mut mux,
                &attached,
                Input::Tty(read.as_raw_fd()),
                &mut out,
                client::Options {
                    size: (80, 24),
                    escape: Some(b'~'),
                    raw: None,
                    forwarder: None,
                    allowed_targets: Vec::new(),
                    sessions: None,
                    frames: None,
                    tmux: None,
                    clipboard_read: false,
                    notifications: false,
                    inspect: false,
                    show_stats: false,
                    controls: None,
                },
            )
            .unwrap()
        });

        // Typing while disconnected leaves unacked bytes in `tx` before PONG(0).
        write.write_all(b"pending").unwrap();

        // Wait until the session-gone prompt is drawn on screen.
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            let shown = {
                let term = screen.lock().unwrap();
                (0..24).any(|r| term.screen_line(r).contains("Enter: reconnect 'deadlock'"))
            };
            if shown {
                break;
            }
            assert!(Instant::now() < deadline, "session-gone prompt did not appear");
            thread::sleep(Duration::from_millis(50));
        }

        // Unrelated keys must be ignored while the prompt is up.
        write.write_all(b"x\x1b[A").unwrap();
        thread::sleep(Duration::from_millis(100));
        assert!(!worker.is_finished(), "unrelated key should not dismiss the prompt");

        write.write_all(key).unwrap();
        let outcome = worker.join().unwrap();
        if expected_reconnect {
            assert_eq!(outcome, Outcome::Reconnect);
        } else {
            assert!(matches!(outcome, Outcome::Kicked(ref reason) if reason.contains("no longer has")), "{outcome:?}");
        }
    }
}

#[test]
fn disconnect_timeout_hangs_up_abandoned_sessions() {
    let mut store = rsh::net::AuthStore::new();
    store.insert(HOST, TOKEN);
    let server = Server::start("127.0.0.1:0".parse().unwrap(), &store, None, Some(Duration::from_secs(1))).unwrap();
    let (a, _, _) = run_script(server.addr(), Action::Named("idle".into()), "");
    let deadline = Instant::now() + Duration::from_secs(10);
    while server.session_ids().contains(&a.session) {
        assert!(Instant::now() < deadline, "session kept");
        thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn ctrl_c_drops_a_large_unacked_backlog() {
    let server = server();
    let mut mux = HostMux::new();
    let attached = attach(server.addr(), &mut mux, Action::Named("flood".into()), &[]);
    server.wait_for_shell(attached.session);
    let sock = UdpSocket::bind("127.0.0.1:0").unwrap();
    let mut offset = 0u64;
    let mut type_bytes = |bytes: &[u8]| {
        let stream = ClientStream { scroll: None, flags: 0, cols: 80, rows: 24, out_gen: 0, out_ack: 0, in_offset: offset, feedback: &[], data: bytes };
        sock.send_to(&proto::seal(&attached.key, proto::Dir::ToServer, KIND_STREAM, attached.attach, &stream.encode()), server.addr()).unwrap();
        offset += bytes.len() as u64;
    };
    type_bytes(b"yes 0123456789012345678901234567890123456789\r");
    let deadline = Instant::now() + Duration::from_secs(5);
    while server.backlog(attached.session).unwrap() < 256 * 1024 {
        assert!(Instant::now() < deadline, "no flood");
        thread::sleep(Duration::from_millis(20));
    }
    type_bytes(b"\x03");
    thread::sleep(Duration::from_millis(500));
    let left = server.backlog(attached.session).unwrap();
    assert!(left < 64 * 1024, "backlog after Ctrl-C: {left}");
}

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port()
}

fn echo_server() -> SocketAddr {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    thread::spawn(move || {
        for conn in listener.incoming() {
            let Ok(mut conn) = conn else { continue };
            thread::spawn(move || {
                use std::io::{Read, Write};
                let mut buf = [0u8; 4096];
                while let Ok(n) = conn.read(&mut buf) {
                    if n == 0 || conn.write_all(&buf[..n]).is_err() {
                        break;
                    }
                }
            });
        }
    });
    addr
}

fn round_trip(port: u16, text: &[u8]) -> Vec<u8> {
    use std::io::{Read, Write};
    let mut conn = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
    conn.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    conn.write_all(text).unwrap();
    let mut back = vec![0u8; text.len()];
    conn.read_exact(&mut back).unwrap();
    back
}

#[test]
fn local_and_remote_port_forwarding() {
    use rsh::forward::{Forwarder, Spec};
    let server = server();
    shell(&server, "fwd");
    let echo = echo_server();
    // Another program can take a port between `free_port` and its use.
    let in_use = "Address already in use";
    let mut mux = HostMux::new();
    let sock = mux.socket(HOST).unwrap();
    let mut tries = 0;
    let (remote_port, ready) = loop {
        tries += 1;
        assert!(tries <= 10, "every port was taken");
        let port = free_port();
        let remote = Spec { bind: "127.0.0.1".into(), port, target: echo.to_string() };
        let hello = net::new_hello_forwarding(HOST, Action::Named("fwd".into()), (80, 24), &[], &[remote.encode()]);
        let ready = match net::hello(&sock, server.addr(), &key(), &hello).unwrap() {
            HelloReply::Ready(ready) => *ready,
            HelloReply::Denied(reason) => panic!("{reason}"),
        };
        if !ready.attached.notes.iter().any(|note| note.contains(in_use)) {
            break (port, ready);
        }
    };
    assert!(ready.attached.notes.is_empty(), "{:?}", ready.attached.notes);
    let attached = Attached::new(HOST, server.addr(), &key(), ready);
    let mut forwarder = Forwarder::new(true);
    let local_port = forwarder.listen(&Spec { bind: "127.0.0.1".into(), port: 0, target: echo.to_string() }).unwrap().port();
    let runner = thread::spawn(move || {
        let mut out = Vec::new();
        client::run(
            &mut mux,
            &attached,
            Input::Script(b"for i in 1 2 3 4 5 6 7 8; do echo tick; sleep 0.5; done\n".to_vec()),
            &mut out,
            client::Options { size: (80, 24), escape: None, raw: None, forwarder: Some(forwarder), allowed_targets: vec![echo.to_string()], sessions: None, frames: None, tmux: None, clipboard_read: false, notifications: true, inspect: false, show_stats: false, controls: None },
        )
        .unwrap()
    });
    thread::sleep(Duration::from_millis(300));
    let big: Vec<u8> = (0..200_000u32).map(|i| (i % 253) as u8).collect();
    assert_eq!(round_trip(local_port, b"via-L"), b"via-L");
    assert_eq!(round_trip(local_port, &big), big);
    assert_eq!(round_trip(remote_port, b"via-R"), b"via-R");
    runner.join().unwrap();
}

#[test]
fn ipv6_peer_works() {
    let mut store = rsh::net::AuthStore::new();
    store.insert(HOST, TOKEN);
    let Ok(server) = Server::bind("[::1]:0".parse().unwrap(), &store) else {
        return;
    };
    let mut mux = HostMux::new();
    let attached = attach(server.addr(), &mut mux, Action::Named("v6".into()), &[]);
    let _ = attached;
    let sock = mux.socket_for(HOST, server.addr()).unwrap();
    assert!(sock.local_addr().unwrap().is_ipv6());
    let listed = net::list_sessions(server.addr(), &key()).unwrap();
    assert_eq!(listed.len(), 1);
    assert!(listed[0].id >= 100_000 && listed[0].id < 1_000_000);
}

#[test]
fn one_udp_socket_per_host() {
    let server = server();
    server.allow("other.example", "tok-b");
    let mut mux = HostMux::new();
    let first = attach(server.addr(), &mut mux, Action::Named("a".into()), &[]);
    let addr = mux.local_addr(HOST);
    let second = attach(server.addr(), &mut mux, Action::Named("b".into()), &[]);
    assert_ne!(first.session, second.session);
    assert_eq!(mux.local_addr(HOST), addr, "both sessions share the host socket");
    assert_eq!(mux.socket_count(), 1);
    let other = mux.socket_for("other.example", server.addr()).unwrap();
    assert_ne!(Some(other.local_addr().unwrap()), addr);
    assert_eq!(mux.socket_count(), 2);
    assert_eq!(server.last_addr(first.session), server.last_addr(second.session));
}

#[test]
fn reflected_server_packets_are_not_input() {
    let server = server();
    let mut mux = HostMux::new();
    let attached = attach(server.addr(), &mut mux, Action::Named("reflect".into()), &[]);
    let sock = mux.socket_for(HOST, server.addr()).unwrap();
    sock.set_nonblocking(false).unwrap();
    sock.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
    let mut buf = vec![0u8; 65536];
    let (n, _) = sock.recv_from(&mut buf).unwrap();
    assert_eq!(proto::peek(&buf[..n]).map(|(kind, _)| kind), Some(KIND_STREAM));
    let before = server.backlog(attached.session).unwrap();
    for _ in 0..3 {
        sock.send_to(&buf[..n], server.addr()).unwrap();
    }
    thread::sleep(Duration::from_millis(300));
    let screen = server.session_screen(attached.session).unwrap().join("\n");
    assert!(!screen.contains("2026h"), "{screen}");
    assert!(server.backlog(attached.session).unwrap() >= before, "no ack or input came from the echo");
}

#[test]
fn end_offset_follows_a_repaint_after_exit() {
    use rsh::proto::{ServerStream, FLAG_EXITED, FLAG_REDRAW};
    let server = server();
    let mut mux = HostMux::new();
    let attached = attach(server.addr(), &mut mux, Action::Default, &["printf done; exit 7"]);
    let sock = mux.socket_for(HOST, server.addr()).unwrap();
    sock.set_nonblocking(false).unwrap();
    sock.set_read_timeout(Some(Duration::from_millis(200))).unwrap();
    let mut buf = vec![0u8; 65536];
    let mut exited_gen = None;
    let deadline = Instant::now() + Duration::from_secs(5);
    while exited_gen.is_none() && Instant::now() < deadline {
        if let Ok((n, _)) = sock.recv_from(&mut buf) {
            if let Some(p) = proto::open(&attached.key, proto::Dir::ToClient, &buf[..n]) {
                if let Some(s) = ServerStream::decode(&p.payload) {
                    if s.flags & FLAG_EXITED != 0 {
                        exited_gen = Some(s.out_gen);
                    }
                }
            }
        }
    }
    let gen = exited_gen.expect("exit seen");
    let redraw = ClientStream { scroll: None, flags: FLAG_REDRAW, cols: 80, rows: 24, out_gen: gen, out_ack: 0, in_offset: 0, feedback: &[], data: b"" };
    sock.send_to(&proto::seal(&attached.key, proto::Dir::ToServer, KIND_STREAM, attached.attach, &redraw.encode()), server.addr()).unwrap();
    let mut seen_end = 0u64;
    let mut advertised = None;
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        if let Ok((n, _)) = sock.recv_from(&mut buf) {
            if let Some(p) = proto::open(&attached.key, proto::Dir::ToClient, &buf[..n]) {
                if let Some(s) = ServerStream::decode(&p.payload) {
                    if s.out_gen == gen + 1 {
                        seen_end = seen_end.max(s.out_offset + s.data.len() as u64);
                        advertised = Some(s.end_offset);
                    }
                }
            }
        }
        if advertised.is_some() && advertised == Some(seen_end) {
            break;
        }
    }
    assert_eq!(advertised, Some(seen_end), "end offset of the repaint generation");
}

#[test]
fn attach_in_the_middle_of_an_escape_sequence() {
    let server = server();
    let mut mux = HostMux::new();
    let first = attach(server.addr(), &mut mux, Action::Default, &["printf 'ok \\033[3'; sleep 1; printf '1mRED\\033[0m\\n'"]);
    thread::sleep(Duration::from_millis(500));
    let mut mux2 = HostMux::new();
    let second = attach(server.addr(), &mut mux2, Action::Attach(first.session), &[]);
    let mut out = Vec::new();
    let outcome = client::run(
        &mut mux2,
        &second,
        Input::Script(Vec::new()),
        &mut out,
        client::Options { size: (80, 24), escape: None, raw: None, forwarder: None, allowed_targets: Vec::new(), sessions: None, frames: None, tmux: None, clipboard_read: false, notifications: true, inspect: false, show_stats: false, controls: None },
    )
    .unwrap();
    assert_eq!(outcome, Outcome::Exited(0));
    let mut term = Terminal::with_size(80, 24);
    term.feed(&out);
    let row = (0..24).map(|r| term.screen_line(r)).find(|l| l.contains("RED")).unwrap_or_default();
    assert_eq!(row, "ok RED", "the split sequence must not show as text");
    let col = row.find("RED").unwrap();
    assert_eq!(term.cell(0, col).map(|c| c.attr.fg), Some(rsh::terminal::Color::Named(1)));
}

#[test]
fn revoked_token_ends_its_attachment_and_bad_permissions_fail_closed() {
    use std::os::unix::fs::PermissionsExt;
    let dir = std::env::temp_dir().join(format!("rsh-revoke-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let auth = dir.join("authorized");
    let mut store = rsh::net::AuthStore::new();
    store.insert(HOST, TOKEN);
    store.save(&auth).unwrap();
    let server = Server::start("127.0.0.1:0".parse().unwrap(), &store, Some(auth.clone()), None).unwrap();
    let mut mux = HostMux::new();
    let attached = attach(server.addr(), &mut mux, Action::Default, &[]);
    server.wait_for_shell(attached.session);
    rsh::net::AuthStore::new().save(&auth).unwrap();
    let mut out = Vec::new();
    let outcome = client::run(
        &mut mux,
        &attached,
        Input::Script(b"while :; do echo tick; sleep 0.2; done\n".to_vec()),
        &mut out,
        client::Options { size: (80, 24), escape: None, raw: None, forwarder: None, allowed_targets: Vec::new(), sessions: None, frames: None, tmux: None, clipboard_read: false, notifications: true, inspect: false, show_stats: false, controls: None },
    )
    .unwrap();
    assert!(matches!(outcome, Outcome::Kicked(ref reason) if reason.contains("revoked")), "{outcome:?}");

    // A file others could write grants nothing until it is fixed, and a
    // chmod alone is noticed.
    store.save(&auth).unwrap();
    std::fs::set_permissions(&auth, std::fs::Permissions::from_mode(0o644)).unwrap();
    thread::sleep(Duration::from_millis(2600));
    assert!(net::list_sessions_wait(server.addr(), &key(), Duration::from_millis(500)).is_err());
    std::fs::set_permissions(&auth, std::fs::Permissions::from_mode(0o600)).unwrap();
    thread::sleep(Duration::from_millis(2600));
    assert!(net::list_sessions_wait(server.addr(), &key(), Duration::from_millis(1500)).is_ok());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn rename_preserves_attachment_and_refuses_collisions() {
    let server = server();
    let mut mux = HostMux::new();
    let attached = attach(server.addr(), &mut mux, Action::Named("before".into()), &[]);
    let other = attach(server.addr(), &mut mux, Action::Named("occupied".into()), &[]);
    let rename = |name| net::rename_session(server.addr(), &key(), HOST, &attached.session.to_string(), name, false);
    assert!(rename("occupied").is_err());
    assert!(rename("").is_err());
    assert!(rename("bad\nname").is_err());
    assert_eq!(rename("이름 qjk ' $()").unwrap(), "이름 qjk ' $()");
    let listed = net::list_sessions_wait(server.addr(), &key(), Duration::from_secs(1)).unwrap();
    let session = listed.iter().find(|s| s.id == attached.session).unwrap();
    assert_eq!(session.label, "이름 qjk ' $()");
    assert!(session.attached);
    assert!(listed.iter().any(|s| s.id == other.session && s.label == "occupied"));
    // The original attachment can still type and receive its output.
    server.wait_for_shell(attached.session);
    let mut out = Vec::new();
    let outcome = client::run(&mut mux, &attached, Input::Script(b"echo RENAME_ALIVE; exit\n".to_vec()), &mut out,
        client::Options { size: (80, 24), escape: None, raw: None, forwarder: None, allowed_targets: Vec::new(), sessions: None, frames: None, tmux: None, clipboard_read: false, notifications: true, inspect: false, show_stats: false, controls: None }).unwrap();
    assert_eq!(outcome, Outcome::Exited(0));
    assert!(String::from_utf8_lossy(&out).contains("RENAME_ALIVE"));
}

#[test]
fn tty_rename_and_settings_keep_coalesced_keys_off_the_remote_shell() {
    use std::io::{self, Write};
    use std::os::fd::{FromRawFd, OwnedFd};
    use std::sync::Mutex;
    struct Capture(Arc<Mutex<Vec<u8>>>);
    impl Write for Capture {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> { self.0.lock().unwrap().extend_from_slice(bytes); Ok(bytes.len()) }
        fn flush(&mut self) -> io::Result<()> { Ok(()) }
    }
    let server = server();
    let peer = server.addr();
    let mut mux = HostMux::new();
    let socket = mux.socket_for(HOST, peer).unwrap();
    let mut hello = net::new_hello(HOST, Action::Named("before".into()), (80, 24), &[]);
    hello.features |= rsh::proto::FEATURE_SCROLL;
    let HelloReply::Ready(done) = net::hello(&socket, peer, &key(), &hello).unwrap() else { panic!("denied") };
    let attached = Attached::new(HOST, peer, &key(), *done);
    let id = attached.session;
    let dir = std::env::temp_dir().join(format!("rsh-tty-settings-{}", std::process::id()));
    let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let called = calls.clone();
    let controls = rsh::session_ui::Controls {
        rename: Arc::new(move |target, name| {
            called.fetch_add(1, Ordering::SeqCst);
            thread::sleep(Duration::from_millis(400));
            match target {
                client::Target::Rsh(host, id) => net::rename_session(peer, &key(), host, &id.to_string(), name, false).map_err(|e| e.to_string()),
                _ => unreachable!(),
            }
        }),
        config_path: dir.join("config.yaml"), label: Arc::new(Mutex::new("before".into())),
    };
    let state = controls.clone();
    let mut fds = [0; 2];
    assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
    let read = unsafe { OwnedFd::from_raw_fd(fds[0]) };
    let mut write = unsafe { std::fs::File::from_raw_fd(fds[1]) };
    let output = Arc::new(Mutex::new(Vec::new()));
    let mut capture = Capture(output.clone());
    let worker = thread::spawn(move || {
        client::run(&mut mux, &attached, Input::Tty(read.as_raw_fd()), &mut capture,
            client::Options { size: (100, 30), escape: Some(b'~'), raw: None, forwarder: None, allowed_targets: Vec::new(), sessions: None, frames: None, tmux: None, clipboard_read: true, notifications: true, inspect: false, show_stats: false, controls: Some(controls) }).unwrap()
    });
    // One read contains the open command, the whole edited name and Enter.
    write.write_all("~m\x7f\x7f\x7f\x7f\x7f\x7f새 이름 qjk\r".as_bytes()).unwrap();
    let deadline = Instant::now() + Duration::from_secs(4);
    while calls.load(Ordering::SeqCst) == 0 {
        assert!(Instant::now() < deadline);
        thread::sleep(Duration::from_millis(5));
    }
    // Closing a busy editor and submitting another must preserve the first
    // receiver; otherwise local and remote names can diverge.
    write.write_all(b"\x1b").unwrap();
    thread::sleep(Duration::from_millis(80));
    write.write_all(b"~m\x7f\x7f\x7f\x7f\x7f\x7fsecond\r").unwrap();
    while *state.label.lock().unwrap() != "새 이름 qjk" {
        assert!(Instant::now() < deadline, "rename did not finish");
        thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert!(net::list_sessions_wait(peer, &key(), Duration::from_secs(1)).unwrap().iter().any(|s| s.id == id && s.label == "새 이름 qjk" && s.attached));
    let mut local = Terminal::with_size(100, 30);
    local.feed(&output.lock().unwrap());
    assert!((0..30).any(|row| local.screen_line(row).contains("Rename session")), "an older result does not close a newly opened editor: {:?}", (0..30).map(|row| local.screen_line(row)).collect::<Vec<_>>());
    write.write_all(b"\x1b").unwrap();
    thread::sleep(Duration::from_millis(80));
    // Global scope -> clipboard row -> toggle. Encoded arrows can share a read.
    write.write_all(b"~,\x1b[C\x1b[B\x1b[C").unwrap();
    while !state.config_path.exists() {
        assert!(Instant::now() < deadline, "global settings were not saved");
        thread::sleep(Duration::from_millis(10));
    }
    assert!(!rsh::config::Config::load(&state.config_path).unwrap().clipboard_read);
    // An arrow fragmented at its first ESC stays a navigation key.
    write.write_all(b"\x1b").unwrap();
    thread::sleep(Duration::from_millis(5));
    write.write_all(b"[A\x1b[D").unwrap();
    thread::sleep(Duration::from_millis(30));
    write.write_all(b"\x1b").unwrap();
    thread::sleep(Duration::from_millis(100));
    write.write_all(b"~.").unwrap();
    drop(write);
    assert_eq!(worker.join().unwrap(), Outcome::Detached);
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn a_tmux_rename_refreshes_the_list_behind_a_new_editor() {
    use client::{ListRow, Target};
    use std::io::{self, Write};
    use std::os::fd::{FromRawFd, OwnedFd};
    use std::sync::atomic::AtomicUsize;
    use std::sync::{mpsc, Mutex};
    struct Screen(Arc<Mutex<Terminal>>);
    impl Write for Screen {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> { self.0.lock().unwrap().feed(bytes); Ok(bytes.len()) }
        fn flush(&mut self) -> io::Result<()> { Ok(()) }
    }
    for (submit_second, empty_refresh) in [(false, false), (true, false), (false, true)] {
        let server = server();
        let mut mux = HostMux::new();
        let attached = attach(server.addr(), &mut mux, Action::Named("before".into()), &[]);
        let label = Arc::new(Mutex::new("before".to_string()));
        let listed = Arc::new(AtomicUsize::new(0));
        let lister: client::Lister = {
            let (label, listed) = (label.clone(), listed.clone());
            Arc::new(move || {
                let call = listed.fetch_add(1, Ordering::SeqCst);
                if empty_refresh && call > 0 {
                    return vec![ListRow { text: "could not refresh sessions".into(), target: None }];
                }
                let name = label.lock().unwrap().clone();
                vec![ListRow { text: format!("tmux {name}").into(), target: Some(Target::Tmux(HOST.into(), name)) }]
            })
        };
        let (started_send, started_receive) = mpsc::channel();
        let (release_send, release_receive) = mpsc::channel();
        let release_receive = Mutex::new(release_receive);
        let targets = Arc::new(Mutex::new(Vec::new()));
        let rename_targets = targets.clone();
        let controls = rsh::session_ui::Controls {
            rename: Arc::new(move |target, name| {
                let first = { let mut targets = rename_targets.lock().unwrap(); targets.push(target.clone()); targets.len() == 1 };
                if first { started_send.send(()).unwrap(); release_receive.lock().unwrap().recv().unwrap(); }
                Ok(name.to_string())
            }),
            config_path: std::env::temp_dir().join("rsh-list-race-unused/config.yaml"), label: label.clone(),
        };
        let mut fds = [0; 2];
        assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
        let read = unsafe { OwnedFd::from_raw_fd(fds[0]) };
        let mut write = unsafe { std::fs::File::from_raw_fd(fds[1]) };
        let screen = Arc::new(Mutex::new(Terminal::with_size(100, 30)));
        let mut output = Screen(screen.clone());
        let worker = thread::spawn(move || client::run(&mut mux, &attached, Input::Tty(read.as_raw_fd()), &mut output,
            client::Options { size: (100, 30), escape: Some(b'~'), raw: None, forwarder: None, allowed_targets: Vec::new(), sessions: Some(lister), frames: None, tmux: Some("before".into()), clipboard_read: false, notifications: true, inspect: false, show_stats: false, controls: Some(controls) }).unwrap());
        let text = || { let screen = screen.lock().unwrap(); (0..30).map(|row| screen.screen_line(row)).collect::<Vec<_>>().join("\n") };
        let until = |ready: &dyn Fn() -> bool| {
            let deadline = Instant::now() + Duration::from_secs(4);
            while !ready() { assert!(Instant::now() < deadline, "{}", text()); thread::sleep(Duration::from_millis(5)); }
        };
        write.write_all(b"~l").unwrap(); until(&|| text().contains("tmux before"));
        write.write_all(b"m\x7f\x7f\x7f\x7f\x7f\x7fafter\r").unwrap();
        started_receive.recv_timeout(Duration::from_secs(4)).unwrap();
        write.write_all(b"\x1b").unwrap(); until(&|| !text().contains("Rename session"));
        write.write_all(b"m").unwrap(); until(&|| text().contains("Name: before_"));
        release_send.send(()).unwrap();
        until(&|| *label.lock().unwrap() == "after" && listed.load(Ordering::SeqCst) >= 2);
        assert!(text().contains("Rename session"), "the older result keeps the newer editor open");
        if submit_second {
            write.write_all(b"\x7f\x7f\x7f\x7f\x7f\x7ffinal\r").unwrap();
            until(&|| text().contains("tmux final"));
            assert_eq!(targets.lock().unwrap()[1], Target::Tmux(HOST.into(), "after".into()), "new editor follows the renamed target");
        } else {
            write.write_all(b"\x1b").unwrap(); until(&|| !text().contains("Rename session"));
            until(&|| text().contains(if empty_refresh { "could not refresh sessions" } else { "tmux after" }));
        }
        assert!(text().contains("rsh sessions"));
        write.write_all(b"\r").unwrap(); until(&|| !text().contains("rsh sessions"));
        write.write_all(b"~.").unwrap(); drop(write);
        assert_eq!(worker.join().unwrap(), Outcome::Left, "Enter on the current row cannot switch to the old tmux name");
    }
}

#[test]
fn ambiguous_kill_never_hangs_up_a_session() {
    let server = server();
    let mut mux = HostMux::new();
    let open = |mux: &mut HostMux, name| attach(server.addr(), mux, Action::Named(name), &["sleep 30"]);
    let a = open(&mut mux, "work".into());
    let b = open(&mut mux, "work".into());
    let c = open(&mut mux, a.session.to_string());
    for target in ["work".to_owned(), a.session.to_string()] {
        let err = net::kill_sessions(server.addr(), &key(), HOST, &target).unwrap_err();
        assert!(err.to_string().contains("ambiguous session"));
    }
    let live = net::list_sessions(server.addr(), &key()).unwrap();
    assert_eq!(live.iter().filter(|s| s.alive).count(), 3);
    for id in [b.session, c.session] {
        assert_eq!(net::kill_sessions(server.addr(), &key(), HOST, &id.to_string()).unwrap(), [id]);
    }
}

#[test]
fn picker_with_a_short_budget_still_falls_back_to_tcp() {
    let server = server();
    server.set_drop_udp(true);
    let list = net::list(server.addr(), &key(), Duration::from_millis(950), true).unwrap();
    assert!(list.sessions.is_empty());
}

/// Old clients do not ask for `FLAG_UNREAD` and must see the packets they
/// always did; one that asks is told, also when nothing else is sent.
#[test]
fn unread_input_is_told_only_to_a_client_that_asks() {
    let server = server();
    for ask in [false, true] {
        let mut mux = HostMux::new();
        let sock = mux.socket(HOST).unwrap();
        let mut hello = net::new_hello(HOST, Action::Named(format!("ask-{ask}")), (80, 24), &["stty -echo; printf up; sleep 2; read line; sleep 30".into()]);
        if ask {
            hello.features |= proto::FEATURE_UNREAD;
        }
        let ready = match net::hello(&sock, server.addr(), &key(), &hello).unwrap() {
            HelloReply::Ready(ready) => *ready,
            HelloReply::Denied(reason) => panic!("{reason}"),
        };
        let attached = Attached::new(HOST, server.addr(), &key(), ready);
        let deadline = Instant::now() + Duration::from_secs(30);
        while !server.session_screen(attached.session).is_some_and(|rows| rows[0].starts_with("up")) {
            assert!(Instant::now() < deadline, "program did not start");
            thread::sleep(Duration::from_millis(5));
        }
        // One packet only: what comes back later is the server's own doing.
        let input = proto::ClientStream { scroll: None, flags: 0, cols: 80, rows: 24, out_gen: 0, out_ack: 2, in_offset: 0, feedback: &[], data: b"hi\r" };
        sock.send_to(&proto::seal(&attached.key, rsh::crypto::Dir::ToServer, proto::KIND_STREAM, attached.attach, &input.encode()), server.addr()).unwrap();
        sock.set_read_timeout(Some(Duration::from_millis(100))).unwrap();
        let (end, mut told, mut buf) = (Instant::now() + Duration::from_secs(4), Vec::new(), [0u8; 2048]);
        while Instant::now() < end {
            let Ok((n, _)) = sock.recv_from(&mut buf) else { continue };
            let Some(packet) = proto::open(&attached.key, rsh::crypto::Dir::ToClient, &buf[..n]).filter(|p| p.kind == proto::KIND_STREAM) else { continue };
            let stream = proto::ServerStream::decode(&packet.payload).unwrap();
            if stream.in_ack == 3 {
                told.push(stream.flags & proto::FLAG_UNREAD != 0);
            }
        }
        assert!(!told.is_empty(), "input not acked");
        if ask {
            assert_eq!((told[0], told[told.len() - 1]), (true, false), "{told:?}");
        } else {
            assert!(!told.contains(&true), "{told:?}");
        }
    }
}
