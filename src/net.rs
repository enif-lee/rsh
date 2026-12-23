use crate::crypto::{Dir, Key};
use crate::proto::{
    self, Attached, Hello, Packet, Ready, SessionInfo, KIND_ATTACHED, KIND_CONFIRM, KIND_DENIED, KIND_HELLO,
    KIND_LIST, KIND_LIST_REPLY, KIND_READY,
};
use crate::server::now_ms;
use crate::wire::{self, Wire};
use std::collections::BTreeMap;
use std::io::{self, ErrorKind};
use std::net::{SocketAddr, UdpSocket};
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

pub use crate::server::Server;

/// `host token [port]` lines. The client keeps one per host it can reach;
/// the server accepts any token in its file.
#[derive(Clone, Debug, Default)]
pub struct AuthStore {
    tokens: BTreeMap<String, (String, Option<u16>)>,
}

impl AuthStore {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn insert(&mut self, host: impl Into<String>, token: impl Into<String>) {
        self.tokens.insert(host.into(), (token.into(), None));
    }

    pub fn insert_with_port(&mut self, host: impl Into<String>, token: impl Into<String>, port: Option<u16>) {
        self.tokens.insert(host.into(), (token.into(), port));
    }

    pub fn token(&self, host: &str) -> Option<&str> {
        self.tokens.get(host).map(|(token, _)| token.as_str())
    }

    pub fn port(&self, host: &str) -> Option<u16> {
        self.tokens.get(host).and_then(|(_, port)| *port)
    }

    pub fn hosts(&self) -> Vec<String> {
        self.tokens.keys().cloned().collect()
    }

    pub fn entries(&self) -> Vec<(String, String)> {
        self.tokens
            .iter()
            .map(|(host, (token, _))| (host.clone(), token.clone()))
            .collect()
    }

    /// Reads a token file, refusing one that others may read or write: its
    /// tokens are shell access, as an ssh key is.
    pub fn load(path: &Path) -> io::Result<Self> {
        use std::io::Read;
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let mut file = std::fs::File::open(path)?;
        let meta = file.metadata()?;
        let uid = unsafe { libc::getuid() };
        if meta.uid() != uid {
            return Err(io::Error::new(
                ErrorKind::PermissionDenied,
                format!("{} is not owned by this user", path.display()),
            ));
        }
        let mode = meta.permissions().mode();
        if mode & 0o077 != 0 {
            return Err(io::Error::new(
                ErrorKind::PermissionDenied,
                format!("{} is accessible by others (mode {:o}); run chmod 600 on it", path.display(), mode & 0o777),
            ));
        }
        let mut text = String::new();
        file.read_to_string(&mut text)?;
        Ok(Self::parse_text(&text))
    }

    fn parse_text(text: &str) -> Self {
        let mut store = Self::new();
        for line in text.lines() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let mut parts = line.split_whitespace();
            let host = parts.next().unwrap_or("");
            let token = parts.next().unwrap_or("");
            let port = parts.next().and_then(|p| p.parse().ok());
            if !host.is_empty() && !token.is_empty() {
                store.insert_with_port(host, token, port);
            }
        }
        store
    }

    pub fn save(&self, path: &Path) -> io::Result<()> {
        let _lock = store_lock(path)?;
        self.write(path)
    }

    /// SSH setup can finish after another client has already saved its host.
    /// Lock only the read/modify/write step, never the SSH connection.
    pub fn save_host(path: &Path, host: &str, token: String, port: Option<u16>) -> io::Result<Self> {
        let _lock = store_lock(path)?;
        let mut current = match Self::load(path) {
            Ok(store) => store,
            Err(err) if err.kind() == ErrorKind::NotFound => Self::new(),
            Err(err) => return Err(err),
        };
        current.insert_with_port(host, token, port);
        current.write(path)?;
        Ok(current)
    }

    fn write(&self, path: &Path) -> io::Result<()> {
        let mut text = String::new();
        for (host, (token, port)) in &self.tokens {
            text.push_str(host);
            text.push(' ');
            text.push_str(token);
            if let Some(port) = port {
                text.push_str(&format!(" {port}"));
            }
            text.push('\n');
        }
        write_atomic(path, text.as_bytes())
    }
}

/// Only the managed directory belongs to rsh. A custom file may live
/// in a shared project directory, or directly in the working directory.
pub(crate) fn prepare_parent(path: &Path) -> io::Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    let Some(dir) = path.parent().filter(|dir| !dir.as_os_str().is_empty()) else { return Ok(()) };
    if std::env::var_os("HOME").is_some_and(|home| dir == Path::new(&home).join(".rsh")) {
        return private_dir(dir);
    }
    std::fs::DirBuilder::new().recursive(true).mode(0o700).create(dir)
}

pub(crate) fn sibling(path: &Path, suffix: &str) -> std::path::PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(suffix);
    name.into()
}

fn store_lock(path: &Path) -> io::Result<std::fs::File> {
    prepare_parent(path)?;
    lock_file(&sibling(path, ".lock"))
}

/// Acquires an exclusive advisory `flock` on `lock_path` (mode 0600), retrying
/// on `EINTR`. The lock is released when the returned `File` is dropped.
pub(crate) fn lock_file(lock_path: &Path) -> io::Result<std::fs::File> {
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::OpenOptionsExt;
    let lock = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(lock_path)?;
    loop {
        if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX) } == 0 {
            return Ok(lock);
        }
        let err = io::Error::last_os_error();
        if err.kind() != io::ErrorKind::Interrupted {
            return Err(err);
        }
    }
}

/// Atomically writes `bytes` to `path` with mode 0600 via a unique sibling
/// temporary file, `sync_all`, and `rename`, removing the temp file on error.
pub(crate) fn write_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = path.with_extension(format!("tmp.{}-{nanos}-{seq}", std::process::id()));
    let res = (|| -> io::Result<()> {
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&tmp)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        std::fs::rename(&tmp, path)
    })();
    if res.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    res
}

/// Creates `dir` as 0700, or narrows it to 0700 if this user owns it: it
/// holds tokens, logs and the server's pidfile.
pub fn private_dir(dir: &Path) -> io::Result<()> {
    use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
    std::fs::DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
    let meta = std::fs::metadata(dir)?;
    if meta.uid() == unsafe { libc::getuid() } && meta.permissions().mode() & 0o077 != 0 {
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

/// One UDP socket per host, shared by every session to that host in a process.
#[derive(Debug, Default)]
pub struct HostMux {
    sockets: BTreeMap<String, Arc<UdpSocket>>,
}

impl HostMux {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn socket(&mut self, host: &str) -> io::Result<Arc<UdpSocket>> {
        self.socket_for(host, SocketAddr::from(([127, 0, 0, 1], 0)))
    }

    /// The host's socket, bound for the address family of `peer`.
    pub fn socket_for(&mut self, host: &str, peer: SocketAddr) -> io::Result<Arc<UdpSocket>> {
        if let Some(sock) = self.sockets.get(host) {
            if sock.local_addr().is_ok_and(|a| a.is_ipv6() == peer.is_ipv6()) {
                return Ok(Arc::clone(sock));
            }
        }
        self.rebind_for(host, peer)
    }

    /// Replaces the host's socket with one on a fresh local port.
    pub fn rebind(&mut self, host: &str) -> io::Result<Arc<UdpSocket>> {
        self.rebind_for(host, SocketAddr::from(([127, 0, 0, 1], 0)))
    }

    pub fn rebind_for(&mut self, host: &str, peer: SocketAddr) -> io::Result<Arc<UdpSocket>> {
        let sock = Arc::new(bind_for(peer)?);
        self.sockets.insert(host.to_string(), Arc::clone(&sock));
        Ok(sock)
    }

    pub fn local_addr(&self, host: &str) -> Option<SocketAddr> {
        self.sockets.get(host).and_then(|s| s.local_addr().ok())
    }

    pub fn socket_count(&self) -> usize {
        self.sockets.len()
    }
}

/// An unbound-port UDP socket that can reach `peer`.
pub fn bind_for(peer: SocketAddr) -> io::Result<UdpSocket> {
    let local = if peer.is_ipv6() { "[::]:0" } else { "0.0.0.0:0" };
    let sock = UdpSocket::bind(local)?;
    crate::server::set_buffers(&sock);
    Ok(sock)
}

/// Sends datagrams to one address, as few system calls as the platform
/// allows (`sendmmsg` on Linux). A full send buffer is waited out for a
/// moment; past that, like `send_to`, the rest is dropped and the
/// stream's retransmission covers it.
pub fn send_all(sock: &UdpSocket, peer: SocketAddr, datagrams: &[Vec<u8>]) {
    let mut waited = Duration::ZERO;
    #[cfg(target_os = "linux")]
    {
        use std::os::fd::AsRawFd;
        // SAFETY: zeroed sockaddr storage is valid; the address written
        // below fits it and the declared length matches what was written.
        let mut addr: libc::sockaddr_storage = unsafe { std::mem::zeroed() };
        let len = match peer {
            SocketAddr::V4(v4) => {
                let sin = libc::sockaddr_in {
                    sin_family: libc::AF_INET as libc::sa_family_t,
                    sin_port: v4.port().to_be(),
                    sin_addr: libc::in_addr { s_addr: u32::from_ne_bytes(v4.ip().octets()) },
                    sin_zero: [0; 8],
                };
                unsafe { std::ptr::write(std::ptr::addr_of_mut!(addr).cast(), sin) };
                std::mem::size_of::<libc::sockaddr_in>()
            }
            SocketAddr::V6(v6) => {
                let sin6 = libc::sockaddr_in6 {
                    sin6_family: libc::AF_INET6 as libc::sa_family_t,
                    sin6_port: v6.port().to_be(),
                    sin6_flowinfo: v6.flowinfo(),
                    sin6_addr: libc::in6_addr { s6_addr: v6.ip().octets() },
                    sin6_scope_id: v6.scope_id(),
                };
                unsafe { std::ptr::write(std::ptr::addr_of_mut!(addr).cast(), sin6) };
                std::mem::size_of::<libc::sockaddr_in6>()
            }
        };
        let mut iovs: Vec<libc::iovec> = datagrams
            .iter()
            .map(|d| libc::iovec { iov_base: d.as_ptr() as *mut libc::c_void, iov_len: d.len() })
            .collect();
        let mut msgs: Vec<libc::mmsghdr> = iovs
            .iter_mut()
            .map(|iov| {
                // SAFETY: an all-zero mmsghdr is valid; the pointers set
                // here outlive the sendmmsg calls below.
                let mut msg: libc::mmsghdr = unsafe { std::mem::zeroed() };
                msg.msg_hdr.msg_name = std::ptr::addr_of_mut!(addr).cast();
                msg.msg_hdr.msg_namelen = len as libc::socklen_t;
                msg.msg_hdr.msg_iov = iov;
                msg.msg_hdr.msg_iovlen = 1;
                msg
            })
            .collect();
        let mut done = 0;
        while done < msgs.len() {
            let rest = &mut msgs[done..];
            let n = unsafe { libc::sendmmsg(sock.as_raw_fd(), rest.as_mut_ptr(), rest.len() as _, 0) };
            if n > 0 {
                done += n as usize;
                continue;
            }
            match io::Error::last_os_error().kind() {
                ErrorKind::Interrupted => {}
                ErrorKind::WouldBlock if wait_writable(sock, &mut waited) => {}
                _ => break,
            }
        }
    }
    #[cfg(not(target_os = "linux"))]
    for datagram in datagrams {
        while let Err(err) = sock.send_to(datagram, peer) {
            if err.kind() != ErrorKind::Interrupted && !(err.kind() == ErrorKind::WouldBlock && wait_writable(sock, &mut waited)) {
                return;
            }
        }
    }
}

/// Waits until the socket can take more, within 10 ms in all per batch.
fn wait_writable(sock: &UdpSocket, waited: &mut Duration) -> bool {
    use std::os::fd::AsRawFd;
    const LIMIT: Duration = Duration::from_millis(10);
    if *waited >= LIMIT {
        return false;
    }
    let start = Instant::now();
    let mut fd = libc::pollfd { fd: sock.as_raw_fd(), events: libc::POLLOUT, revents: 0 };
    let ms = (LIMIT - *waited).as_millis().max(1) as i32;
    let ready = unsafe { libc::poll(&mut fd, 1, ms) } > 0;
    *waited += start.elapsed();
    ready
}

/// Head start given to UDP before racing TCP in parallel (Happy Eyeballs).
const HAPPY_EYEBALLS_DELAY: Duration = Duration::from_millis(200);

/// Over TCP for a server that answered only that way before (while it
/// still takes TCP connections), else UDP.
fn wire_for(sock: Arc<UdpSocket>, peer: SocketAddr) -> io::Result<Wire> {
    if wire::prefers_tcp(peer) {
        if let Ok(tcp) = Wire::tcp(peer) {
            return Ok(tcp);
        }
    }
    Wire::udp(sock, peer)
}

/// Validates that a received packet matches the expected request kind and nonce/session.
fn reply_matches(packet: &Packet, accept: &[u8], nonce: &[u8; 24], id: u64) -> bool {
    if !accept.contains(&packet.kind) {
        return false;
    }
    // Replies carrying the request nonce must match this request so
    // late replies to an earlier request on a shared socket are skipped.
    match packet.kind {
        KIND_READY | KIND_DENIED | KIND_LIST_REPLY => packet.payload.get(..24) == Some(&nonce[..]),
        KIND_ATTACHED => packet.session == id,
        _ => true,
    }
}

/// Sends one sealed request and waits for a reply of an accepted kind,
/// resending the same bytes over UDP so the server can recognise the
/// retry. The request is sealed with `key` and carries `id` in its header;
/// replies are opened with the same key. Returns the reply and the
/// request's nonce.
#[allow(clippy::too_many_arguments)]
fn request(
    wire: &mut Wire,
    key: &Key,
    kind: u8,
    id: u64,
    payload: &[u8],
    accept: &[u8],
    wait: Duration,
) -> io::Result<(Packet, [u8; 24])> {
    let bytes = proto::seal(key, Dir::ToServer, kind, id, payload);
    let nonce: [u8; 24] = bytes[13..proto::HEADER_LEN].try_into().expect("nonce");
    let peer = wire.peer();
    let over = if wire.is_tcp() { " over TCP" } else { "" };
    let started = Instant::now();
    let deadline = started + wait;
    let mut buf = vec![0u8; 65536];
    let mut interval = Duration::from_millis(200);
    // A spinner once a reply takes over a second; gone when this returns.
    let mut waiting: Option<Spinner> = None;
    let mut sent = false;
    while Instant::now() < deadline {
        if waiting.is_none() && started.elapsed() >= Duration::from_secs(1) && crate::pty::is_tty(2) {
            waiting = Spinner::new(format!("waiting for a reply from {peer}{over}"));
        }
        // TCP delivers the first.
        if !sent || !wire.is_tcp() {
            wire.send(&bytes)?;
            sent = true;
        }
        let resend = Instant::now() + interval;
        interval = (interval * 2).min(Duration::from_secs(1));
        loop {
            let left = resend.min(deadline).saturating_duration_since(Instant::now());
            if left.is_zero() {
                break;
            }
            wire.service(Instant::now());
            if wire.down() {
                return Err(io::Error::new(ErrorKind::ConnectionReset, format!("{peer} closed the TCP connection")));
            }
            let Some((n, _)) = wire.recv(&mut buf) else {
                wire::wait_readable(wire, left);
                continue;
            };
            if let Some(packet) = proto::open(key, Dir::ToClient, &buf[..n]) {
                if reply_matches(&packet, accept, &nonce, id) {
                    return Ok((packet, nonce));
                }
            }
        }
    }
    Err(io::Error::new(
        ErrorKind::TimedOut,
        format!("no reply from {peer} (server not running, port blocked, or wrong token)"),
    ))
}

/// `request` over UDP, and if no answer arrives within `HAPPY_EYEBALLS_DELAY`,
/// races a TCP connection to the same port concurrently while still listening
/// for UDP so high-RTT UDP paths remain on UDP and UDP-blocked links fall back
/// in ~200 ms instead of waiting sequentially.
#[allow(clippy::too_many_arguments)]
fn request_or_tcp(
    wire: &mut Wire,
    key: &Key,
    kind: u8,
    id: u64,
    payload: &[u8],
    accept: &[u8],
    wait: Duration,
) -> io::Result<(Packet, [u8; 24])> {
    if wire.is_tcp() {
        return request(wire, key, kind, id, payload, accept, wait);
    }
    let bytes = proto::seal(key, Dir::ToServer, kind, id, payload);
    let nonce: [u8; 24] = bytes[13..proto::HEADER_LEN].try_into().expect("nonce");
    let peer = wire.peer();
    let started = Instant::now();
    let deadline = started + wait;
    let tcp_at = started + (wait / 4).min(HAPPY_EYEBALLS_DELAY);
    let mut buf = vec![0u8; 65536];
    let mut udp_interval = Duration::from_millis(200);
    let mut next_udp = started;
    let mut udp_ever_sent = false;
    let mut udp_failed = false;
    let mut waiting: Option<Spinner> = None;
    let mut tcp_connecting: Option<std::sync::mpsc::Receiver<io::Result<Wire>>> = None;
    let mut tcp_started = false;
    let mut tcp_wire: Option<Wire> = None;
    let mut tcp_sent = false;
    let mut tcp_dead = false;
    let mut tcp_err: Option<io::Error> = None;

    loop {
        let now = Instant::now();
        if now >= deadline {
            break;
        }
        if waiting.is_none() && now.duration_since(started) >= Duration::from_secs(1) && crate::pty::is_tty(2) {
            waiting = Spinner::new(format!("waiting for a reply from {peer}"));
        }
        if !udp_failed && now >= next_udp {
            match wire.send(&bytes) {
                Ok(()) => {
                    udp_ever_sent = true;
                    next_udp = now + udp_interval;
                    udp_interval = (udp_interval * 2).min(Duration::from_secs(1));
                }
                Err(err) if matches!(err.kind(), ErrorKind::Interrupted | ErrorKind::WouldBlock) || udp_ever_sent => {
                    // Transient send error or an earlier datagram is already in flight:
                    // retry later without disabling UDP reception.
                    next_udp = now + udp_interval;
                }
                Err(_) => {
                    // Initial UDP send failed locally (e.g. EPERM): start TCP immediately.
                    udp_failed = true;
                }
            }
        }
        if !tcp_started && (udp_failed || now >= tcp_at) {
            tcp_started = true;
            let (tx, rx) = std::sync::mpsc::channel();
            std::thread::spawn(move || {
                let _ = tx.send(Wire::tcp(peer));
            });
            tcp_connecting = Some(rx);
        }
        if let Some(rx) = &tcp_connecting {
            match rx.try_recv() {
                Ok(Ok(tcp)) => {
                    tcp_wire = Some(tcp);
                    tcp_connecting = None;
                }
                Ok(Err(err)) => {
                    tcp_connecting = None;
                    tcp_dead = true;
                    tcp_err = Some(err);
                }
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    tcp_connecting = None;
                    tcp_dead = true;
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => {}
            }
        }
        if let Some(tcp) = &mut tcp_wire {
            if !tcp_sent {
                match tcp.send(&bytes) {
                    Ok(()) => tcp_sent = true,
                    Err(err) => {
                        tcp.abort();
                        tcp_wire = None;
                        tcp_dead = true;
                        tcp_err = Some(err);
                    }
                }
            }
        }
        if let Some(tcp) = &mut tcp_wire {
            tcp.service(now);
            if tcp.down() {
                tcp_wire = None;
                tcp_dead = true;
            }
        }
        if !udp_failed {
            while let Some((n, _)) = wire.recv(&mut buf) {
                if let Some(packet) = proto::open(key, Dir::ToClient, &buf[..n]) {
                    if reply_matches(&packet, accept, &nonce, id) {
                        if let Some(mut tcp) = tcp_wire.take() {
                            tcp.abort();
                        }
                        return Ok((packet, nonce));
                    }
                }
            }
        }
        if let Some(tcp) = &mut tcp_wire {
            while let Some((n, _)) = tcp.recv(&mut buf) {
                if let Some(packet) = proto::open(key, Dir::ToClient, &buf[..n]) {
                    if reply_matches(&packet, accept, &nonce, id) {
                        *wire = tcp_wire.take().expect("tcp wire");
                        wire::remember_tcp(peer);
                        return Ok((packet, nonce));
                    }
                }
            }
            if tcp.down() {
                tcp_wire = None;
                tcp_dead = true;
            }
        }
        if udp_failed && tcp_dead {
            return Err(tcp_err.unwrap_or_else(|| {
                io::Error::new(ErrorKind::ConnectionReset, format!("{peer} closed the TCP connection"))
            }));
        }
        let mut wake = deadline;
        if !udp_failed {
            wake = wake.min(next_udp);
        }
        if !tcp_started {
            wake = wake.min(tcp_at);
        }
        if tcp_connecting.is_some() {
            wake = wake.min(now + Duration::from_millis(20));
        }
        let wait_for = wake.saturating_duration_since(Instant::now());
        if wait_for.is_zero() {
            continue;
        }
        let mut fds = [
            if udp_failed {
                libc::pollfd { fd: -1, events: 0, revents: 0 }
            } else {
                wire.pollfd()
            },
            tcp_wire
                .as_ref()
                .map_or(libc::pollfd { fd: -1, events: 0, revents: 0 }, Wire::pollfd),
        ];
        let ms = wait_for.as_millis().clamp(1, i32::MAX as u128) as i32;
        unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, ms) };
    }
    Err(io::Error::new(
        ErrorKind::TimedOut,
        format!("no reply from {peer} (server not running, port blocked, or wrong token)"),
    ))
}

/// An indicatif spinner on stderr, cleared when dropped. None while a
/// session owns the terminal or another spinner is up.
struct Spinner(indicatif::ProgressBar);

impl Spinner {
    fn new(message: String) -> Option<Self> {
        use std::sync::atomic::Ordering;
        if QUIET.load(Ordering::Relaxed) || SPINNING.swap(true, Ordering::Relaxed) {
            return None;
        }
        let bar = indicatif::ProgressBar::new_spinner().with_message(message);
        if let Ok(style) = indicatif::ProgressStyle::with_template("{spinner} rsh: {msg} {elapsed}") {
            bar.set_style(style);
        }
        bar.enable_steady_tick(Duration::from_millis(100));
        Some(Spinner(bar))
    }
}

impl Drop for Spinner {
    fn drop(&mut self) {
        self.0.finish_and_clear();
        SPINNING.store(false, std::sync::atomic::Ordering::Relaxed);
    }
}

/// An attachment set up by the handshake: its id, its own keys, and what
/// the server did.
pub struct Handshake {
    pub attach: u64,
    pub key: Key,
    pub attached: Attached,
    /// The server's `rsh --version` line.
    pub server: String,
    /// The TCP connection the handshake went over, when UDP did not get
    /// through; the session goes on over it.
    pub wire: Option<Wire>,
}

pub enum HelloReply {
    Ready(Box<Handshake>),
    Denied(String),
}

fn bad(what: &str) -> io::Error {
    io::Error::new(ErrorKind::InvalidData, what.to_string())
}

/// HELLO/READY with the token key, then CONFIRM/ATTACHED with the keys of
/// an X25519 exchange: only after CONFIRM does the server act.
pub fn hello(sock: &UdpSocket, peer: SocketAddr, key: &Key, hello: &Hello) -> io::Result<HelloReply> {
    let mut wire = wire_for(Arc::new(sock.try_clone()?), peer)?;
    let (secret, client_pub) = crate::crypto::ephemeral();
    let mut hello = hello.clone();
    hello.client_pub = client_pub;
    let payload = hello.encode();
    if payload.len() + proto::HEADER_LEN + crate::crypto::TAG_LEN > proto::MAX_REQUEST {
        return Err(io::Error::new(ErrorKind::InvalidInput, "command or environment too long"));
    }
    let (packet, nonce) = request_or_tcp(&mut wire, key, KIND_HELLO, key.id(), &payload, &[KIND_READY, KIND_DENIED], Duration::from_secs(8))?;
    if packet.kind == KIND_DENIED {
        let (echo, reason) = proto::decode_denied(&packet.payload).ok_or_else(|| bad("bad denial"))?;
        if echo != nonce {
            return Err(bad("denial for another request"));
        }
        return Ok(HelloReply::Denied(reason));
    }
    let ready = Ready::decode(&packet.payload).ok_or_else(|| bad("bad ready"))?;
    if ready.echo != nonce {
        return Err(bad("ready for another request"));
    }
    let shared = crate::crypto::shared(&secret, &ready.server_pub).ok_or_else(|| bad("bad key exchange"))?;
    let attach_key = key.attach(&shared, &client_pub, &ready.server_pub);
    let (packet, _) = request(&mut wire, &attach_key, KIND_CONFIRM, ready.attach, &[], &[KIND_ATTACHED], Duration::from_secs(8))?;
    let attached = Attached::decode(&packet.payload).ok_or_else(|| bad("bad attach"))?;
    if !attached.denied.is_empty() {
        return Ok(HelloReply::Denied(attached.denied));
    }
    Ok(HelloReply::Ready(Box::new(Handshake {
        attach: ready.attach,
        key: attach_key,
        attached,
        server: ready.server,
        wire: wire.is_tcp().then_some(wire),
    })))
}

pub fn list_sessions(peer: SocketAddr, key: &Key) -> io::Result<Vec<SessionInfo>> {
    list_sessions_wait(peer, key, Duration::from_secs(3))
}

/// A session owns the terminal: no spinner may draw on it.
static QUIET: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
/// A spinner is on screen: one at a time.
static SPINNING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// No "waiting for a reply" spinner from any thread while `on`.
pub fn quiet(on: bool) {
    QUIET.store(on, std::sync::atomic::Ordering::Relaxed);
}

pub fn list_sessions_wait(peer: SocketAddr, key: &Key, wait: Duration) -> io::Result<Vec<SessionInfo>> {
    list_with_server(peer, key, wait).map(|(sessions, _)| sessions)
}

/// The sessions and the server's `rsh --version` line.
pub fn list_with_server(peer: SocketAddr, key: &Key, wait: Duration) -> io::Result<(Vec<SessionInfo>, String)> {
    list(peer, key, wait, false).map(|listing| (listing.sessions, listing.server))
}

/// The server's answer to LIST; with `tmux`, the host's tmux sessions too.
pub fn list(peer: SocketAddr, key: &Key, wait: Duration, tmux: bool) -> io::Result<proto::Listing> {
    let mut wire = wire_for(Arc::new(bind_for(peer)?), peer)?;
    let mut payload = proto::Writer::new();
    payload.u64(now_ms());
    if tmux {
        payload.u8(proto::LIST_TMUX);
    }
    let payload = payload.finish();
    // Short plain polls during startup must not pin the host to TCP.
    // Picker requests include tmux and still need fallback when sharing
    // the list deadline with other hosts.
    let send = if !tmux && wait < Duration::from_secs(1) { request } else { request_or_tcp };
    let (packet, nonce) = send(&mut wire, key, KIND_LIST, key.id(), &payload, &[KIND_LIST_REPLY, KIND_DENIED], wait)?;
    if packet.kind == KIND_DENIED {
        let (echo, reason) = proto::decode_denied(&packet.payload).ok_or_else(|| bad("bad denial"))?;
        if echo != nonce {
            return Err(bad("denial for another request"));
        }
        return Err(io::Error::new(ErrorKind::PermissionDenied, reason));
    }
    let (echo, listing) = proto::decode_list(&packet.payload).ok_or_else(|| bad("bad list"))?;
    if echo != nonce {
        return Err(bad("list for another request"));
    }
    Ok(listing)
}

/// Hangs up a unique session by ID or name on updated servers.
/// Goes through the full handshake, so a recorded request cannot be
/// replayed to end sessions.
pub fn kill_sessions(peer: SocketAddr, key: &Key, host: &str, target: &str) -> io::Result<Vec<u64>> {
    let sock = bind_for(peer)?;
    let request = new_hello(host, proto::Action::Kill(target.to_string()), (80, 24), &[]);
    match hello(&sock, peer, key, &request)? {
        HelloReply::Ready(done) => Ok(done.attached.killed),
        HelloReply::Denied(reason) => Err(io::Error::new(ErrorKind::PermissionDenied, reason)),
    }
}

/// Rename through the replay-protected control handshake without taking over
/// the running attachment.
pub fn rename_session(peer: SocketAddr, key: &Key, host: &str, target: &str, name: &str, tmux: bool) -> io::Result<String> {
    let sock = bind_for(peer)?;
    let action = proto::Action::Rename { target: target.into(), name: name.into(), tmux };
    match hello(&sock, peer, key, &new_hello(host, action, (80, 24), &[]))? {
        HelloReply::Ready(done) => Ok(done.attached.label),
        HelloReply::Denied(reason) => Err(io::Error::new(ErrorKind::PermissionDenied, reason)),
    }
}

pub fn new_hello(host: &str, action: proto::Action, size: (u16, u16), command: &[String]) -> Hello {
    new_hello_forwarding(host, action, size, command, &[])
}

pub fn new_hello_forwarding(
    host: &str,
    action: proto::Action,
    size: (u16, u16),
    command: &[String],
    forwards: &[String],
) -> Hello {
    let env = crate::pty::FORWARDED_ENV
        .iter()
        .filter_map(|name| std::env::var(name).ok().map(|value| format!("{name}={value}")))
        .collect();
    Hello {
        time_ms: now_ms(),
        host: host.to_string(),
        action,
        cols: size.0,
        rows: size.1,
        env,
        command: command.to_vec(),
        forwards: forwards.to_vec(),
        client_pub: [0; 32],
        features: proto::FEATURE_ZSTREAM,
    }
}
