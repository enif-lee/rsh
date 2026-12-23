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
        crate::net::sibling(auth, ".recent")
    }

    pub fn load(path: &Path) -> Self {
        Self::read(path).unwrap_or_default()
    }

    fn read(path: &Path) -> io::Result<Self> {
        match std::fs::read(path) {
            Ok(bytes) => Self::decode(&bytes),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                // Older clients replaced the extension. Read the legacy file
                // only when it isn't the auth file, and never write to it.
                if path.extension().is_some_and(|ext| ext == "recent") {
                    let auth = path.with_extension("");
                    let old = auth.with_extension("recent");
                    if old != auth && old != path {
                        if let Ok(bytes) = std::fs::read(old) {
                            return Ok(Self::decode(&bytes).unwrap_or_default());
                        }
                    }
                }
                Ok(Self::default())
            }
            Err(e) => Err(e),
        }
    }

    fn decode(bytes: &[u8]) -> io::Result<Self> {
        let mut r = Reader::new(bytes);
        let mut entries = BTreeMap::new();
        let invalid = || io::Error::new(io::ErrorKind::InvalidData, "not a recent session file");
        while !r.is_empty() {
            let key = r.str().ok_or_else(invalid)?;
            if !matches!(key.split('\n').nth(1), Some("rsh" | "tmux")) { return Err(invalid()); }
            entries.insert(key, r.u64().ok_or_else(invalid)?);
        }
        Ok(Self(entries))
    }

    pub fn get(&self, target: &Target) -> u64 {
        key(target).and_then(|k| self.0.get(&k).copied()).unwrap_or(0)
    }

    pub fn record(path: &Path, target: &Target) -> io::Result<()> {
        let Some(key) = key(target) else { return Ok(()) };
        crate::net::prepare_parent(path)?;
        let _lock = crate::net::lock_file(&crate::net::sibling(path, ".lock"))?;
        let mut history = Self::read(path)?;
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
