//! tmux replaces tabs and every non-ASCII character it prints with `_` for a
//! client without a UTF-8 locale, which a server started by an SSH command or
//! at login may not have. The host's tmux sessions are listed all the same.

use std::path::Path;
use std::process::Command;

use rsh::crypto::Key;
use rsh::net::{self, AuthStore};

mod serving;

const LOCALE: [&str; 4] = ["LC_ALL", "LC_CTYPE", "LC_MESSAGES", "LANG"];

/// Stops the tmux server, also when the test fails.
struct Tmux<'a>(&'a Path);

impl Tmux<'_> {
    fn run(&self, args: &[&str]) -> bool {
        Command::new("tmux").args(["-u", "-f", "/dev/null"]).args(args).env("TMUX_TMPDIR", self.0).env_remove("TMUX").status().is_ok_and(|status| status.success())
    }
}

impl Drop for Tmux<'_> {
    fn drop(&mut self) {
        self.run(&["kill-server"]);
        let _ = std::fs::remove_dir_all(self.0);
    }
}

#[test]
fn tmux_sessions_are_listed_whatever_the_server_locale() {
    if Command::new("tmux").arg("-V").output().map_or(true, |out| !out.status.success()) {
        eprintln!("no tmux; skipped");
        return;
    }
    let dir = std::env::temp_dir().join(format!("rsh-locale-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let tmux = Tmux(&dir);
    let auth = dir.join("auth");
    let mut store = AuthStore::new();
    store.insert("t.example", "tok");
    store.save(&auth).unwrap();
    let key = Key::from_token("tok");

    let mut names = ["plain", "한글 작업", "👩‍💻 배포🚀"].map(String::from);
    for name in &names {
        assert!(tmux.run(&["new-session", "-d", "-s", name, "-x", "90", "-y", "20", "exec sleep 600"]));
    }
    let locales = [None, Some(("LANG", "")), Some(("LANG", "C")), Some(("LC_ALL", "POSIX")), Some(("LANG", "ko_KR.UTF-8"))];
    for (round, locale) in locales.into_iter().enumerate() {
        let server = serving::serve(&dir.join("serve.log"), &key, |addr| {
            let mut command = Command::new(env!("CARGO_BIN_EXE_rsh"));
            command.args(["serve", "--bind", &addr.to_string(), "--authorized"]).arg(&auth).env("TMUX_TMPDIR", &dir).env_remove("TMUX");
            for name in LOCALE {
                command.env_remove(name);
            }
            command.envs(locale);
            command
        });
        let peer = server.peer;
        let listed = || {
            let mut found: Vec<_> = serving::list_tmux(peer, &key).tmux.into_iter().map(|t| (t.name, t.cols, t.rows)).collect();
            found.sort();
            found
        };
        let want = |names: &[String]| {
            let mut want: Vec<_> = names.iter().map(|name| (name.clone(), 90, 20)).collect();
            want.sort();
            want
        };
        assert_eq!(listed(), want(&names), "{locale:?}");
        let renamed = format!("이름 🚀 {round}");
        net::rename_session(peer, &key, "t.example", &names[1], &renamed, true).unwrap();
        names[1] = renamed;
        assert_eq!(listed(), want(&names), "{locale:?}, renamed");
    }
}
