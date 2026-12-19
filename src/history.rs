//! Local successful attachments, isolated alongside the selected auth store.
use crate::client::Target;
use crate::proto::{Reader, Writer};
use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};

#[derive(Default)]
pub struct History(BTreeMap<String, u64>);

fn key(target: &Target) -> Option<String> {
    Some(match target {
        Target::New(_) => return None,
        Target::Rsh(host, id) => format!("{host}\nrsh\n{id}"),
        Target::Tmux(host, name) => format!("{host}\ntmux\n{name}"),
    })
}

impl History {
    pub fn path(auth: &Path) -> PathBuf {
        auth.with_extension("recent")
    }

    pub fn load(path: &Path) -> Self {
        let Ok(bytes) = std::fs::read(path) else {
            return Self::default();
        };
        let mut r = Reader::new(&bytes);
        let mut entries = BTreeMap::new();
        while let Some(key) = r.str() {
            let Some(time) = r.u64() else { break };
            entries.insert(key, time);
        }
        Self(entries)
    }

    pub fn get(&self, target: &Target) -> u64 {
        key(target).and_then(|k| self.0.get(&k).copied()).unwrap_or(0)
    }

    pub fn record(path: &Path, target: &Target) -> io::Result<()> {
        let Some(key) = key(target) else { return Ok(()) };
        if let Some(parent) = path.parent() {
            crate::net::private_dir(parent)?;
        }
        let _lock = crate::net::lock_file(&path.with_extension("recent.lock"))?;
        let mut history = Self::load(path);
        history.0.insert(key, crate::server::now_ms());
        const MAX_ENTRIES: usize = 512;
        if history.0.len() > MAX_ENTRIES {
            let mut by_time: Vec<(String, u64)> = history.0.into_iter().collect();
            by_time.sort_by_key(|(_, time)| std::cmp::Reverse(*time));
            by_time.truncate(MAX_ENTRIES);
            history.0 = by_time.into_iter().collect();
        }
        let mut w = Writer::new();
        for (key, time) in history.0 {
            w.str(&key).u64(time);
        }
        crate::net::write_atomic(path, &w.finish())
    }
}
