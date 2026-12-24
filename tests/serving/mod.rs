//! `rsh serve` in another process, for tests.
use std::net::SocketAddr;
use std::path::Path;
use std::process::{Child, Command};
use std::time::{Duration, Instant};

use rsh::crypto::Key;
use rsh::net;

/// Killed when dropped, so that a failing test leaves no server behind.
pub struct Serving {
    pub child: Child,
    pub peer: SocketAddr,
}

impl Drop for Serving {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// The sessions with tmux's. The server lists none when tmux takes over a
/// second to answer, and for a minute when a login shell took over three
/// to find it: asked again until there is one, as the caller knows there is.
pub fn list_tmux(peer: SocketAddr, key: &Key) -> rsh::proto::Listing {
    let deadline = Instant::now() + Duration::from_secs(90);
    loop {
        let listed = net::list(peer, key, Duration::from_secs(5), true).unwrap();
        if !listed.tmux.is_empty() {
            return listed;
        }
        assert!(Instant::now() < deadline, "no tmux session listed");
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Starts what `command` makes for an address, its output going to `log`,
/// and waits until it answers. A free port can only be found by binding and
/// releasing it, so another program may take it before the server does: only
/// then is another port tried.
pub fn serve(log: &Path, key: &Key, command: impl Fn(SocketAddr) -> Command) -> Serving {
    for _ in 0..10 {
        let peer = std::net::UdpSocket::bind("127.0.0.1:0").unwrap().local_addr().unwrap();
        let out = std::fs::File::create(log).unwrap();
        let child = command(peer).stdout(out.try_clone().unwrap()).stderr(out).spawn().unwrap();
        let mut serving = Serving { child, peer };
        let text = || std::fs::read_to_string(log).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        // An answer alone could come from the program that took the port.
        while !text().contains(&format!("serving {peer}")) || net::list_sessions_wait(peer, key, Duration::from_millis(200)).is_err() {
            if let Some(status) = serving.child.try_wait().unwrap() {
                let taken = text().lines().any(|line| line.contains(&format!("bind {peer}: ")) && line.contains("Address already in use"));
                assert!(taken, "server ended with {status}: {}", text());
                break;
            }
            assert!(Instant::now() < deadline, "server did not start: {}", text());
            std::thread::sleep(Duration::from_millis(5));
        }
        if serving.child.try_wait().unwrap().is_none() {
            return serving;
        }
    }
    panic!("every port was taken");
}
