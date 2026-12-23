use super::*;

impl State {
    /// Resolve the entire selection before sending any hangup. A numeric
    /// label may also be another session's ID.
    pub(super) fn kill_one(&mut self, host: &str, target: &str, now: Instant) -> Result<Vec<u64>, String> {
        let mut matches = self.sessions.values_mut().filter(|s| {
            s.host == host && s.ended_at.is_none() && (s.label == target || s.id.to_string() == target)
        });
        let Some(session) = matches.next() else { return Ok(Vec::new()) };
        if let Some(other) = matches.next() {
            return Err(format!(
                "ambiguous session (matches IDs {} and {}), no session ended. Select a unique ID or rename a session",
                session.id, other.id
            ));
        }
        if let Some(pty) = &session.pty {
            pty.hangup();
            session.hung_up_at.get_or_insert(now);
        }
        Ok(vec![session.id])
    }

    pub(super) fn create(&mut self, hello: &Hello, label: &str, cols: u16, rows: u16, now: Instant) -> io::Result<u64> {
        const MAX_SESSIONS: usize = 4096;
        if self.sessions.len() >= MAX_SESSIONS {
            return Err(io::Error::other("too many sessions"));
        }
        // Short enough to type after `rsh kill`; packets are authenticated
        // by their keys, so the id need not be secret.
        let mut id = 100_000 + random_u64() % 900_000;
        while self.sessions.contains_key(&id) {
            id = 100_000 + random_u64() % 900_000;
        }
        let pty = Pty::spawn(&SpawnOptions {
            session_id: id,
            cols,
            rows,
            env: &hello.env,
            command: &hello.command,
        })?;
        let pid = pty.pid();
        self.sessions.insert(
            id,
            Session {
                id,
                host: hello.host.clone(),
                label: label.to_string(),
                command: hello.command.join(" "),
                created: SystemTime::now(),
                pty: Some(pty),
                pid,
                closed_at: None,
                hung_up_at: None,
                exit_code: None,
                ended_at: None,
                term: Terminal::with_history(cols, rows, self.history_limit),
                tail: Vec::new(),
                pty_in: VecDeque::new(),
                attach: None,
                last_active: now,
                last_client: now,
                output_seen: now,
                trimmed: false,
            },
        );
        Ok(id)
    }
}
