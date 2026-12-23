//! Bounded, ordered fan-out shared by the two session pickers.
use super::*;
use std::sync::{Arc, atomic::{AtomicUsize, Ordering}, mpsc};

const PARALLEL: usize = 32;
const LIST_BUDGET: Duration = Duration::from_secs(3);
type Answer = (String, Result<SocketAddr, String>, Key, Result<crate::proto::Listing, String>);

pub(super) fn query(store: &AuthStore, hosts: Vec<String>, ssh: &str, peer: Option<&str>) -> Vec<Answer> {
    let deadline = Instant::now() + LIST_BUDGET;
    let mut answers: Vec<Answer> = hosts.into_iter().filter_map(|host| {
        let key = Key::from_token(store.token(&host)?);
        Some((host, Err("lookup timed out".into()), key, Err("lookup timed out".into())))
    }).collect();
    let jobs = Arc::new(answers.iter().map(|(host, _, key, _)| {
        (host.clone(), store.port(host).unwrap_or(DEFAULT_PORT), key.clone())
    }).collect::<Vec<_>>());
    let next = Arc::new(AtomicUsize::new(0));
    let (send, receive) = mpsc::channel();
    for _ in 0..jobs.len().min(PARALLEL) {
        let (jobs, next, send) = (jobs.clone(), next.clone(), send.clone());
        let (ssh, peer) = (ssh.to_owned(), peer.map(str::to_owned));
        // DNS may block beyond our deadline. Never wait for it on the UI thread.
        let worker = thread::Builder::new().spawn(move || {
            while Instant::now() < deadline {
                let index = next.fetch_add(1, Ordering::Relaxed);
                let Some((host, port, key)) = jobs.get(index) else { break };
                // Reserve a share of the remaining budget for later batches,
                // even if every lookup in this batch stalls.
                let batches = jobs.len().div_ceil(PARALLEL) - index / PARALLEL;
                let now = Instant::now();
                let until = now + deadline.saturating_duration_since(now) / batches as u32;
                let address = resolve_host(host, *port, &ssh, peer.as_deref(), Some(until));
                let listed = address.as_ref().map_err(Clone::clone).and_then(|addr| {
                    let wait = until.saturating_duration_since(Instant::now()).min(Duration::from_millis(1500));
                    if wait.is_zero() { return Err("lookup timed out".into()); }
                    net::list(*addr, key, wait, true).map_err(|err| {
                        if err.kind() == ErrorKind::TimedOut { "no reply".to_string() } else { err.to_string() }
                    })
                });
                if send.send((index, address, listed)).is_err() { break; }
            }
        });
        if worker.is_err() { break; }
    }
    drop(send);
    while let Ok((index, address, listed)) = receive.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
        answers[index].1 = address;
        answers[index].3 = listed;
    }
    answers
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slow_ssh_does_not_hide_fast_hosts_or_hold_the_list_open() {
        let server = Server::spawn();
        let mut store = AuthStore::new();
        let fast = "127.0.0.1";
        server.allow(fast, "fixture");
        store.insert_with_port(fast, "fixture", Some(server.addr().port()));
        store.insert("slow", "fixture");
        let started = Instant::now();
        let mut hosts = vec!["slow".to_owned(); PARALLEL];
        hosts.push(fast.to_owned());
        let answers = query(&store, hosts,
            "sh -c 'case $2 in slow) sleep 20;; esac'", None);
        assert!(started.elapsed() < LIST_BUDGET + Duration::from_secs(2));
        assert!(answers[0].3.is_err());
        assert!(answers[PARALLEL].3.is_ok());
    }
}
