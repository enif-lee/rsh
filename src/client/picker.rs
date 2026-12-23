use ratatui::text::Line;
use std::sync::Arc;

/// Lines for the `~l` window; it runs on its own thread.
pub type Lister = Arc<dyn Fn() -> Vec<ListRow> + Send + Sync>;

pub(super) fn request_listing(lister: Lister) -> std::sync::mpsc::Receiver<Vec<ListRow>> {
    let (send, receive) = std::sync::mpsc::channel();
    std::thread::spawn(move || { let _ = send.send(lister()); });
    receive
}

pub(super) fn session_list_lines(rows: &[ListRow], query: Option<&str>) -> Vec<Line<'static>> {
    use ratatui::style::Stylize;
    let filter = query.map_or_else(Line::default, |text| Line::from(format!("filter: {text}")));
    let mut lines = vec![Line::from("rsh sessions (/ filter, m rename)").cyan().bold(), filter];
    if query.is_some() && rows.is_empty() { lines.push(Line::from("No matches").dim()); }
    lines.extend(rows.iter().map(|row| row.text.clone()));
    lines
}

/// Keep the matching targets with their host headings. Headings are
/// display-only, never candidates for selection.
pub(super) fn filter_sessions(rows: &[ListRow], query: &str) -> Vec<ListRow> {
    if query.is_empty() { return rows.to_vec(); }
    let query = query.to_lowercase();
    let mut found = Vec::new();
    let mut heading = None;
    for row in rows {
        let Some(target) = &row.target else {
            heading = Some(row);
            continue;
        };
        if target.host().to_lowercase().contains(&query) || row.text.to_string().to_lowercase().contains(&query) {
            if let Some(line) = heading.take() { found.push(line.clone()); }
            found.push(row.clone());
        }
    }
    found
}

/// A row of the `~l` window; a row with a target can be picked to switch
/// to it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ListRow {
    pub text: Line<'static>,
    pub target: Option<Target>,
}

/// What a client attaches: an rsh session, or a tmux session through the
/// rsh session joined to it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Target {
    /// Start a new shell on this host.
    New(String),
    /// Host and session id.
    Rsh(String, u64),
    /// Host and tmux session name.
    Tmux(String, String),
}

impl Target {
    pub(crate) fn host(&self) -> &str {
        match self {
            Self::New(host) | Self::Rsh(host, _) | Self::Tmux(host, _) => host,
        }
    }
}
