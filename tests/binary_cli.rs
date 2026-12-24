use std::io::Write;
use std::process::Command;
use std::time::{Duration, Instant};

use rsh::net::{AuthStore, Server};

mod serving;

fn bin() -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_rsh"));
    cmd.env_remove("RSH_CATALOG");
    cmd
}

fn marker(text: &str) -> u64 {
    let bytes = text.as_bytes();
    let mut index = 0;
    while let Some(found) = text[index..].find("MARK:") {
        let start = index + found + 5;
        if start < bytes.len() && bytes[start].is_ascii_digit() {
            let mut cursor = start;
            while cursor < bytes.len() && bytes[cursor].is_ascii_digit() {
                cursor += 1;
            }
            if let Ok(id) = text[start..cursor].parse::<u64>() {
                return id;
            }
        }
        index += found + 5;
    }
    panic!("no marker in {text}");
}


/// `Server::wait_for_shell` for a server in another process: `type_line`
/// types a command into the shell, which makes a file in `dir`.
fn wait_for_shell(dir: &std::path::Path, type_line: impl FnOnce(&str)) {
    let made = dir.join("ready");
    type_line(&format!("touch {}", rsh::remote::shell_quote(&made.to_string_lossy())));
    let deadline = Instant::now() + Duration::from_secs(60);
    while !made.exists() {
        assert!(Instant::now() < deadline, "no shell: {} was not made", made.display());
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// Waits until `server` has a session whose shell is ready: a login shell
/// still starting can outlast the quiet spell after which a client
/// without a terminal detaches.
fn wait_for_session(server: &Server) {
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        if let Some(id) = server.session_ids().first() {
            return server.wait_for_shell(*id);
        }
        assert!(Instant::now() < deadline, "no session");
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn spawn_with(server: &Server, args: &[&str], auth: &std::path::Path, script: &[u8]) -> String {
    let mut child = bin()
        .args(args)
        .env("RSH_AUTH", auth)
        .env("RSH_PEER", server.addr().to_string())
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    wait_for_session(server);
    child.stdin.as_mut().unwrap().write_all(script).unwrap();
    drop(child.stdin.take());
    let out = child.wait_with_output().unwrap();
    let stdout = String::from_utf8(out.stdout.clone()).unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "stderr={stderr} stdout={stdout}");
    assert!(!stdout.contains("authentication required"), "{stdout}");
    assert!(!stderr.contains("authentication required"), "{stderr}");
    console::strip_ansi_codes(&stdout).into_owned()
}

/// A client without a terminal that types `hi` into a new session running
/// `command`: its exit code, stdout and stderr.
fn type_into(tag: &str, command: &str) -> (Option<i32>, String, String) {
    type_into_then(tag, command, |_| {})
}

/// `then` gets a client for the same server once the script has ended.
fn type_into_then(tag: &str, command: &str, then: impl FnOnce(&mut std::process::Command)) -> (Option<i32>, String, String) {
    let peer = Server::spawn();
    peer.allow("fixture.example", "secret-token");
    let dir = std::env::temp_dir().join(format!("rsh-{tag}-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let auth = dir.join("auth");
    let mut store = AuthStore::new();
    store.insert("fixture.example", "secret-token");
    store.save(&auth).unwrap();
    let mut child = bin()
        .args(["fixture.example", "--", command])
        .env("RSH_AUTH", &auth)
        .env("RSH_PEER", peer.addr().to_string())
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(b"hi\n").unwrap();
    let out = child.wait_with_output().unwrap();
    then(bin().env("RSH_AUTH", &auth).env("RSH_PEER", peer.addr().to_string()));
    let _ = std::fs::remove_dir_all(&dir);
    (out.status.code(), String::from_utf8_lossy(&out.stdout).into_owned(), String::from_utf8_lossy(&out.stderr).into_owned())
}

/// As a login shell that takes long to start: the client must not take the
/// quiet before the program reads its input for the end of its output.
#[test]
fn a_script_waits_until_its_input_is_read() {
    let (code, out, err) = type_into("late", "sleep 4; read line; echo OUT-$line");
    assert!(out.contains("OUT-hi"), "{code:?} {out} {err}");
    assert_eq!(code, Some(0), "{err}");
}

/// The program goes on: the client leaves by itself, and not at the limit.
#[test]
fn a_script_leaves_once_its_input_is_read() {
    let (code, out, err) = type_into("read", "sleep 3; read line; echo OUT-$line; exec sleep 40");
    assert!(out.contains("OUT-hi"), "{code:?} {out} {err}");
    assert_eq!(code, Some(0), "{err}");
}

#[test]
fn a_script_whose_input_is_never_read_fails() {
    let (code, out, err) = type_into_then("never", "exec sleep 40", |rsh| {
        // One that only looks does not wait for what others typed.
        let start = Instant::now();
        let look = rsh.arg("fixture.example").stdin(std::process::Stdio::null()).output().unwrap();
        assert_eq!(look.status.code(), Some(0), "{}", String::from_utf8_lossy(&look.stderr));
        assert!(start.elapsed() < Duration::from_secs(12), "{:?}", start.elapsed());
    });
    assert_eq!(code, Some(1), "{out} {err}");
    assert!(err.contains("has not read all of its input"), "{err}");
}

#[test]
fn binary_host_and_ls_repeat_same_session() {
    let peer = Server::spawn();
    peer.allow("fixture.example", "secret-token");
    let dir = std::env::temp_dir().join(format!("rsh-bin-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let auth = dir.join("auth");
    let mut store = AuthStore::new();
    store.insert("fixture.example", "secret-token");
    store.save(&auth).unwrap();

    let script = b"echo MARK:$RSH_SESSION\n";
    let first = spawn_with(&peer, &["fixture.example"], &auth, script);
    let second = spawn_with(&peer, &["fixture.example"], &auth, script);
    assert!(!first.to_lowercase().contains("password"), "{first}");
    assert_eq!(marker(&first), marker(&second), "{first}\n{second}");

    let pick = b"1\necho MARK:$RSH_SESSION\n";
    let listed = spawn_with(&peer, &["ls"], &auth, pick);
    let only = marker(&first);
    assert!(listed.lines().any(|line| line.starts_with("[1] rsh ")), "{listed}");
    assert_eq!(listed.lines().filter(|line| line.starts_with('[') && line.contains("] rsh ")).count(), 1, "{listed}");
    assert_eq!(marker(&listed), only, "{listed}");
    let again = spawn_with(&peer, &["ls"], &auth, pick);
    assert_eq!(marker(&again), only, "{again}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn piped_stdin_streams_into_the_session() {
    let peer = Server::spawn();
    peer.allow("fixture.example", "secret-token");
    let dir = std::env::temp_dir().join(format!("rsh-pipe-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let auth = dir.join("auth");
    let mut store = AuthStore::new();
    store.insert("fixture.example", "secret-token");
    store.save(&auth).unwrap();
    let mut child = bin()
        .args(["fixture.example", "--name", "piped"])
        .env("RSH_AUTH", &auth)
        .env("RSH_PEER", peer.addr().to_string())
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    wait_for_session(&peer);
    stdin.write_all(b"echo first-$((1+1))\n").unwrap();
    std::thread::sleep(Duration::from_secs(3));
    wait_for_session(&peer);
    stdin.write_all(b"echo second-$((2+2))\n").unwrap();
    drop(stdin);
    let out = child.wait_with_output().unwrap();
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success());
    assert!(text.contains("first-2"), "{text}");
    assert!(text.contains("second-4"), "{text}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_port_taken_before_the_server_binds_it_is_replaced() {
    let dir = std::env::temp_dir().join(format!("rsh-port-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let auth = dir.join("auth");
    let mut store = AuthStore::new();
    store.insert("port.example", "tok");
    store.save(&auth).unwrap();
    let taken = std::cell::RefCell::new(Vec::new());
    let server = serving::serve(&dir.join("serve.log"), &rsh::crypto::Key::from_token("tok"), |addr| {
        if taken.borrow().is_empty() {
            taken.borrow_mut().push(std::net::UdpSocket::bind(addr).unwrap());
        }
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_rsh"));
        cmd.args(["serve", "--bind", &addr.to_string(), "--authorized"]).arg(&auth);
        cmd
    });
    assert_ne!(server.peer, taken.borrow()[0].local_addr().unwrap());
    drop(server);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn live_upgrade_keeps_sessions_and_attached_clients() {
    use rsh::client::{self, Attached, Input, Outcome};
    use rsh::crypto::{Dir, Key};
    use rsh::net::{self, HelloReply, HostMux};
    use rsh::proto::{self, Action};

    rsh::pty::plain_test_shell();
    let dir = std::env::temp_dir().join(format!("rsh-upgrade-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let exe = dir.join("rsh");
    std::fs::copy(env!("CARGO_BIN_EXE_rsh"), &exe).unwrap();
    let auth = dir.join("auth --backup");
    let mut store = AuthStore::new();
    store.insert("up.example", "tok");
    store.save(&auth).unwrap();
    let key = Key::from_token("tok");
    let mut serving = serving::serve(&dir.join("serve.log"), &key, |addr| {
        let mut cmd = Command::new(&exe);
        cmd.args(["--bind", &addr.to_string(), "serve", "--authorized"]).arg(&auth);
        cmd
    });
    let (peer, port) = (serving.peer, serving.peer.port());
    let server = &mut serving.child;
    let pidfile = dir.join(format!("serve-{port}.pid"));
    let args = rsh::upgrade::process_args(server.id() as i32).unwrap();
    assert!(rsh::upgrade::is_rsh_serve(&args));
    assert_eq!(rsh::upgrade::serve_authorized(&args).as_ref(), Some(&auth));
    // The server answers before it writes its pidfile.
    let deadline = Instant::now() + Duration::from_secs(5);
    while std::fs::read_to_string(&pidfile).map_or(true, |text| !text.ends_with('\n')) {
        assert!(Instant::now() < deadline, "no pidfile");
        std::thread::sleep(Duration::from_millis(5));
    }
    let before = std::fs::read_to_string(&pidfile).unwrap();

    let attach = |action: Action| {
        let mut mux = HostMux::new();
        let sock = mux.socket_for("up.example", peer).unwrap();
        let hello = net::new_hello("up.example", action, (80, 24), &[]);
        let HelloReply::Ready(ready) = net::hello(&sock, peer, &key, &hello).unwrap() else { panic!("denied") };
        (mux, Attached::new("up.example", peer, &key, *ready))
    };
    let (_, attached) = attach(Action::Named("keep".into()));
    let session = attached.session;
    // The script's client detaches after a quiet spell: the shell must be up.
    let sock = net::bind_for(peer).unwrap();
    wait_for_shell(&dir, |line| {
        let line = format!("{line}\r");
        let stream = proto::ClientStream { scroll: None, flags: 0, cols: 80, rows: 24, out_gen: 0, out_ack: 0, in_offset: 0, feedback: &[], data: line.as_bytes() };
        sock.send_to(&proto::seal(&attached.key, Dir::ToServer, proto::KIND_STREAM, attached.attach, &stream.encode()), peer).unwrap();
    });
    let (mut mux, attached) = attach(Action::Named("keep".into()));
    assert_eq!(attached.session, session);
    let script = b"export KEEP=yes; for i in $(seq 1 14); do echo tick-$i; sleep 0.5; done\n".to_vec();
    let client = std::thread::spawn(move || {
        let mut out = Vec::new();
        let outcome = client::run(
            &mut mux,
            &attached,
            Input::Script(script),
            &mut out,
            client::Options { size: (80, 24), escape: None, raw: None, forwarder: None, allowed_targets: Vec::new(), sessions: None, frames: None, tmux: None, clipboard_read: false, notifications: true, inspect: false, show_stats: false, controls: None },
        )
        .unwrap();
        (outcome, String::from_utf8_lossy(&out).into_owned())
    });
    std::thread::sleep(Duration::from_millis(1500));

    // A command whose shell ends before the upgrade, with its client not yet
    // told: the exit status must survive the upgrade.
    let (mut ended_mux, ended) = {
        let mut mux = HostMux::new();
        let sock = mux.socket_for("up.example", peer).unwrap();
        let hello = net::new_hello("up.example", Action::Default, (80, 24), &["printf bye; exit 5".to_string()]);
        let HelloReply::Ready(ready) = net::hello(&sock, peer, &key, &hello).unwrap() else { panic!("denied") };
        (mux, Attached::new("up.example", peer, &key, *ready))
    };

    // A binary that is not an rsh, or reads another state format, is refused
    // and the old server keeps going.
    use std::os::unix::fs::PermissionsExt;
    for fake in [&b"not a program"[..], &b"#!/bin/sh\necho rsh-handoff 999\n"[..]] {
        std::fs::write(dir.join("fake"), fake).unwrap();
        std::fs::set_permissions(dir.join("fake"), std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::rename(dir.join("fake"), &exe).unwrap();
        unsafe { libc::kill(server.id() as i32, libc::SIGUSR2) };
        std::thread::sleep(Duration::from_millis(500));
        assert_eq!(std::fs::read_to_string(&pidfile).unwrap(), before, "refused");
    }

    // The real update: a new file at the same path, then SIGUSR2.
    std::fs::copy(env!("CARGO_BIN_EXE_rsh"), dir.join("next")).unwrap();
    std::fs::rename(dir.join("next"), &exe).unwrap();
    unsafe { libc::kill(server.id() as i32, libc::SIGUSR2) };
    let deadline = Instant::now() + Duration::from_secs(10);
    while std::fs::read_to_string(&pidfile).unwrap_or_default() == before {
        assert!(Instant::now() < deadline, "server did not upgrade");
        std::thread::sleep(Duration::from_millis(50));
    }
    let after = std::fs::read_to_string(&pidfile).unwrap();
    assert_eq!(after.split_whitespace().next(), Some(server.id().to_string().as_str()), "same pid");
    // Requests arriving while it execs again must not kill it.
    for _ in 0..20 {
        unsafe { libc::kill(server.id() as i32, libc::SIGUSR2) };
        std::thread::sleep(Duration::from_millis(5));
    }
    std::thread::sleep(Duration::from_millis(1500));
    assert!(server.try_wait().unwrap().is_none(), "server survived repeated upgrade requests");

    let (outcome, text) = client.join().unwrap();
    assert_eq!(outcome, Outcome::Detached, "{text}");
    assert!(text.contains("tick-14"), "the attached client kept receiving: {}", &text[text.len().saturating_sub(400)..]);

    let (mut mux, again) = attach(Action::Named("keep".into()));
    assert_eq!(again.session, session);
    let mut out = Vec::new();
    client::run(
        &mut mux,
        &again,
        Input::Script(b"echo GOT:$KEEP\n".to_vec()),
        &mut out,
        client::Options { size: (80, 24), escape: None, raw: None, forwarder: None, allowed_targets: Vec::new(), sessions: None, frames: None, tmux: None, clipboard_read: false, notifications: true, inspect: false, show_stats: false, controls: None },
    )
    .unwrap();
    let text = String::from_utf8_lossy(&out);
    assert!(text.contains("GOT:yes"), "same shell after the upgrade: {text}");
    assert!(text.contains("tick-14"), "screen carried over");
    let mut out = Vec::new();
    let outcome = client::run(
        &mut ended_mux,
        &ended,
        Input::Script(Vec::new()),
        &mut out,
        client::Options { size: (80, 24), escape: None, raw: None, forwarder: None, allowed_targets: Vec::new(), sessions: None, frames: None, tmux: None, clipboard_read: false, notifications: true, inspect: false, show_stats: false, controls: None },
    )
    .unwrap();
    assert_eq!(outcome, Outcome::Exited(5), "{}", String::from_utf8_lossy(&out));
    assert!(String::from_utf8_lossy(&out).contains("bye"));

    let log = std::fs::read_to_string(dir.join("serve.log")).unwrap();
    assert!(log.contains("upgrade failed, still serving"), "{log}");
    assert!(log.contains("cannot take over"), "{log}");
    assert!(log.contains("kept 2 sessions"), "{log}");

    drop(serving);
    let _ = std::fs::remove_dir_all(&dir);
}

/// tmux sessions through `rsh serve`: on a tmux server of the test's own
/// (TMUX_TMPDIR), never the user's. Skipped without tmux.
#[test]
fn tmux_sessions_are_joined_listed_and_left() {
    use rsh::client::{self, Attached, Input, Outcome};
    use rsh::crypto::Key;
    use rsh::net::{self, HelloReply, HostMux};
    use rsh::proto::Action;

    if Command::new("tmux").arg("-V").output().map_or(true, |out| !out.status.success()) {
        eprintln!("no tmux; skipped");
        return;
    }
    rsh::pty::plain_test_shell();
    let dir = std::env::temp_dir().join(format!("rsh-tmux-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let tmux = |args: &[&str]| {
        let out = Command::new("tmux").args(args).env("TMUX_TMPDIR", &dir).env_remove("TMUX").output().unwrap();
        String::from_utf8_lossy(&out.stdout).into_owned()
    };
    struct Cleanup(Box<dyn Fn()>);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            (self.0)();
        }
    }
    let kill_tmux = {
        let dir = dir.clone();
        move || {
            let _ = Command::new("tmux").arg("kill-server").env("TMUX_TMPDIR", &dir).env_remove("TMUX").output();
        }
    };
    let tmux_server = Cleanup(Box::new(kill_tmux));
    tmux(&["new-session", "-d", "-s", "outside", "-x", "90", "-y", "20"]);

    let auth = dir.join("auth");
    let mut store = AuthStore::new();
    store.insert("t.example", "tok");
    store.save(&auth).unwrap();
    let key = Key::from_token("tok");
    let server = serving::serve(&dir.join("serve.log"), &key, |addr| {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_rsh"));
        cmd.args(["serve", "--bind", &addr.to_string(), "--authorized"]).arg(&auth);
        cmd.env("TMUX_TMPDIR", &dir).env_remove("TMUX");
        cmd
    });
    let peer = server.peer;
    let listed = serving::list_tmux(peer, &key);
    let outside = listed.tmux.iter().find(|t| t.name == "outside").expect("the tmux session made outside rsh is listed");
    assert_eq!((outside.cols, outside.rows, outside.session), (90, 20, 0));
    assert!(net::list(peer, &key, Duration::from_secs(5), false).unwrap().tmux.is_empty(), "only when asked");

    let attach = |action: Action, command: Vec<String>| {
        let mut mux = HostMux::new();
        let sock = mux.socket_for("t.example", peer).unwrap();
        let hello = net::new_hello("t.example", action, (80, 24), &command);
        let HelloReply::Ready(ready) = net::hello(&sock, peer, &key, &hello).unwrap() else { panic!("denied") };
        let created = ready.attached.created;
        (mux, Attached::new("t.example", peer, &key, *ready), created)
    };
    let run = |mux: &mut HostMux, attached: &Attached, script: &[u8]| {
        let mut out = Vec::new();
        let outcome = client::run(
            mux,
            attached,
            Input::Script(script.to_vec()),
            &mut out,
            client::Options { size: (80, 24), escape: None, raw: None, forwarder: None, allowed_targets: Vec::new(), sessions: None, frames: None, tmux: Some("work".into()), clipboard_read: false, notifications: true, inspect: false, show_stats: false, controls: None },
        )
        .unwrap();
        (outcome, String::from_utf8_lossy(&out).into_owned())
    };
    let join = || attach(Action::Named("work".into()), vec![rsh::tmux::command("work")]);

    // Joining makes the tmux session; the rsh session is listed on its row.
    let (mut mux, first, created) = join();
    assert!(created);
    assert_eq!(first.label, "work");
    let deadline = Instant::now() + Duration::from_secs(10);
    while !tmux(&["list-sessions", "-F", "#{session_name}"]).lines().any(|name| name == "work") {
        assert!(Instant::now() < deadline, "tmux session not made");
        std::thread::sleep(Duration::from_millis(20));
    }
    wait_for_shell(&dir, |line| {
        tmux(&["send-keys", "-t", "work", line, "Enter"]);
    });
    let (outcome, text) = run(&mut mux, &first, b"echo from-tmux-$((6*7))\n");
    assert_eq!(outcome, Outcome::Detached, "{text}");
    assert!(text.contains("from-tmux-42"), "{text}");
    assert!(tmux(&["list-sessions", "-F", "#{session_name}"]).lines().any(|name| name == "work"));
    std::thread::sleep(Duration::from_millis(2100));
    let listed = serving::list_tmux(peer, &key);
    let work = listed.tmux.iter().find(|t| t.name == "work").expect("work listed");
    assert_eq!((work.session, work.clients), (first.session, 1));

    // Rename both an outside session and the live wrapper, then join under
    // its new name without creating another PTY or losing the tmux shell.
    assert!(net::rename_session(peer, &key, "t.example", "outside", "name;", true).is_err(), "tmux treats a trailing semicolon as a command separator");
    net::rename_session(peer, &key, "t.example", "outside", "outside renamed", true).unwrap();
    assert!(net::rename_session(peer, &key, "t.example", "work", "outside renamed", true).is_err());
    net::rename_session(peer, &key, "t.example", "work", "renamed", true).unwrap();
    let (_, renamed, created) = attach(Action::Named("renamed".into()), vec![rsh::tmux::command("renamed")]);
    assert_eq!(renamed.session, first.session);
    assert_eq!(renamed.label, "renamed");
    assert!(!created);
    let listed = net::list(peer, &key, Duration::from_secs(5), true).unwrap();
    assert!(listed.tmux.iter().any(|s| s.name == "renamed" && s.session == first.session));
    assert!(!listed.tmux.iter().any(|s| s.name == "work"));
    net::rename_session(peer, &key, "t.example", "renamed", "work", true).unwrap();

    // Joining again reaches the same rsh session; a plain session never does.
    let (_, again, created) = join();
    assert_eq!(again.session, first.session);
    assert!(!created);
    let (_, plain, _) = attach(Action::Default, Vec::new());
    assert_ne!(plain.session, first.session);
    let (_, named, _) = attach(Action::Named("work".into()), Vec::new());
    assert_ne!(named.session, first.session, "the plain session called work is another one");

    // Ending the rsh session (what ~. does) detaches tmux; the tmux session stays.
    let killed = net::kill_sessions(peer, &key, "t.example", &first.session.to_string()).unwrap();
    assert!(killed.contains(&first.session));
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        std::thread::sleep(Duration::from_millis(300));
        let clients = tmux(&["list-sessions", "-F", "#{session_name} #{session_attached}"]);
        if clients.lines().any(|line| line == "work 0") {
            break;
        }
        assert!(Instant::now() < deadline, "tmux client still attached: {clients}");
    }

    // Detaching inside tmux (C-b d) ends the new rsh session with status 0.
    let (mut mux, second, created) = join();
    assert!(created, "a new rsh session for the tmux session left");
    let (outcome, text) = run(&mut mux, &second, b"\x02d");
    assert_eq!(outcome, Outcome::Exited(0), "{text}");
    assert!(tmux(&["list-sessions", "-F", "#{session_name}"]).lines().any(|name| name == "work"), "tmux session kept");

    // The tmux server goes while its socket is still there to reach it.
    drop(server);
    drop(tmux_server);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn server_history_and_partial_clipboard_effect_survive_live_upgrade() {
    use rsh::{crypto::{Dir, Key}, net::{self, HelloReply}, proto::{self, Action, Receiver, ScrollRequest, ScrollStatus}};
    use std::net::UdpSocket;

    struct Client {
        socket: UdpSocket, peer: std::net::SocketAddr, key: Key, attach: u64,
        rx: Receiver, request: ScrollRequest, status: ScrollStatus, offset: u64, seen: Vec<u8>,
    }
    impl Client {
        fn send(&mut self, data: &[u8]) {
            let stream = proto::ClientStream { scroll: Some(self.request), flags: proto::FLAG_REPEAT,
                cols: 80, rows: 12, out_gen: self.rx.gen, out_ack: self.rx.next,
                in_offset: self.offset, feedback: &[], data };
            let bytes = proto::seal(&self.key, Dir::ToServer, proto::KIND_STREAM, self.attach, &stream.encode());
            self.socket.send_to(&bytes, self.peer).unwrap();
            self.offset += data.len() as u64;
        }
        fn wait(&mut self, label: &str, predicate: impl Fn(&Self) -> bool) {
            let deadline = Instant::now() + Duration::from_secs(5);
            let mut buf = [0; 4096];
            while !predicate(self) {
                assert!(Instant::now() < deadline, "{label}: {:?}, {}", self.status, String::from_utf8_lossy(&self.seen));
                self.send(&[]);
                let Ok((n, _)) = self.socket.recv_from(&mut buf) else { continue };
                let Some(packet) = proto::open(&self.key, Dir::ToClient, &buf[..n]) else { continue };
                if packet.kind != proto::KIND_STREAM { continue; }
                let stream = proto::ServerStream::decode(&packet.payload).unwrap();
                assert_eq!(stream.flags & proto::FLAG_ZSTREAM, 0);
                if let Some(status) = stream.scroll { self.status = status; }
                self.seen.extend(self.rx.accept(stream.out_gen, stream.out_offset, stream.data, usize::MAX));
            }
        }
    }
    rsh::pty::plain_test_shell();
    let dir = std::env::temp_dir().join(format!("rsh-native-upgrade-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let exe = dir.join("rsh");
    std::fs::copy(env!("CARGO_BIN_EXE_rsh"), &exe).unwrap();
    let auth = dir.join("auth");
    let mut store = AuthStore::new(); store.insert("up.example", "tok"); store.save(&auth).unwrap();
    let key = Key::from_token("tok");
    let server = serving::serve(&dir.join("serve.log"), &key, |addr| {
        let mut cmd = Command::new(&exe);
        cmd.args(["serve", "--bind", &addr.to_string(), "--authorized"]).arg(&auth);
        cmd
    });
    let (peer, port) = (server.peer, server.peer.port());
    let socket = net::bind_for(peer).unwrap();
    let marker = dir.join("partial-ready");
    let command = format!("stty -echo; n=0; while [ $n -lt 100 ]; do printf 'line-%03d\\n' $n; n=$((n+1)); done; printf 'READY\\n'; read a; printf '\\033]52;c;'; : > {}; read b; printf 'aGVsbG8=\\007'; read c",
        rsh::remote::shell_quote(&marker.to_string_lossy()));
    let mut hello = net::new_hello("up.example", Action::Default, (80, 12), &[command]);
    hello.features = proto::FEATURE_SCROLL | proto::FEATURE_SCREENS;
    let HelloReply::Ready(done) = net::hello(&socket, peer, &key, &hello).unwrap() else { panic!("denied") };
    socket.set_read_timeout(Some(Duration::from_millis(20))).unwrap();
    let mut client = Client { socket, peer, key: done.key, attach: done.attach, rx: Receiver::new(0),
        request: Default::default(), status: Default::default(), offset: 0, seen: vec![] };
    client.wait("ready", |c| String::from_utf8_lossy(&c.seen).contains("READY"));
    client.send(b"one\n");
    // An unfinished OSC stays in the server parser, never on the wire.
    let deadline = Instant::now() + Duration::from_secs(5);
    while !marker.exists() {
        client.send(&[]);
        assert!(Instant::now() < deadline, "program did not write its partial OSC");
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(!client.seen.ends_with(b"\x1b]52;c;"));
    client.request = ScrollRequest { serial: 1, reset: 0, position: 3 };
    client.wait("history selected", |c| c.status.serial == 1 && c.status.offset == 3);
    let pidfile = dir.join(format!("serve-{port}.pid"));
    let before = std::fs::read_to_string(&pidfile).unwrap();
    let generation = client.rx.gen;
    std::fs::copy(env!("CARGO_BIN_EXE_rsh"), dir.join("next")).unwrap();
    std::fs::rename(dir.join("next"), &exe).unwrap();
    unsafe { libc::kill(server.child.id() as i32, libc::SIGUSR2); }
    let deadline = Instant::now() + Duration::from_secs(5);
    while std::fs::read_to_string(&pidfile).unwrap_or_default() == before {
        assert!(Instant::now() < deadline, "server upgrade: {}", std::fs::read_to_string(dir.join("serve.log")).unwrap());
        std::thread::sleep(Duration::from_millis(20));
    }
    client.wait("restored history", |c| c.rx.gen != generation && c.status.offset == 3);
    client.seen.clear();
    client.send(b"two\n");
    client.wait("completed clipboard effect", |c| String::from_utf8_lossy(&c.seen).contains("\x1b]52;c;aGVsbG8=\x07"));
    client.request = ScrollRequest { serial: 2, reset: 0, position: 6 };
    client.wait("scroll after upgrade", |c| c.status.serial == 2 && c.status.offset == 6);
    drop(server);
    std::fs::remove_dir_all(dir).unwrap();
}
