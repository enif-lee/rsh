use crate::crypto::{Dir, Key};
use crate::forward::{self, Forwarder};
use crate::net::HostMux;
use crate::proto::{
    self, ClientStream, Receiver, ReplayWindow, Sender, ServerStream, FLAG_DETACH, FLAG_EXITED, FLAG_REDRAW, KIND_CHANNEL, KIND_KICKED,
    KIND_PING, KIND_PONG, KIND_STREAM,
};
use crate::predict::{Mode, Predictor};
use crate::pty::RawTerm;
use crate::terminal::Terminal;
use crate::wire::Wire;
use ratatui::text::{Line, Span};
use std::io::{self, Write};
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

mod viewport;
use viewport::Viewport;

/// Keepalive interval while nothing else is sent.
pub const HEARTBEAT: Duration = Duration::from_secs(1);
/// With no key typed and no output for `IDLE_AFTER`, the keepalive goes
/// this often (as mosh's 3 s, a little longer): an idle session costs a
/// datagram each way a second otherwise (20 idle sessions, 20 a second).
/// The silences that show the notice, ping and move port are as many
/// times longer then; a key typed wakes the session and they count from
/// it (`Wakeful`).
pub const IDLE_HEARTBEAT: Duration = Duration::from_secs(5);
const IDLE_AFTER: Duration = Duration::from_secs(10);
/// Silence after which the screen dims and the disconnected notice shows.
pub const SHOW_SILENCE: Duration = Duration::from_secs(3);
/// Silence after which the client moves to a new local port, as mosh does.
pub const PORT_HOP: Duration = Duration::from_secs(10);
/// Over TCP, detect a blackholed/roamed connection sooner and open a fresh socket.
const TCP_HOP: Duration = Duration::from_secs(7);
/// Silence after which the client asks whether its attachment still exists.
pub const PING_SILENCE: Duration = Duration::from_secs(5);
/// Typed input kept while the server is unreachable.
const INPUT_BACKLOG: usize = 4 << 20;
/// Without a tty: detach this long after stdin closed and output went quiet.
const SCRIPT_IDLE: Duration = Duration::from_millis(1500);
const SCRIPT_LIMIT: Duration = Duration::from_secs(15);
/// An unfinished escape sequence longer than this is passed on anyway.
const HOLD_LIMIT: usize = 64 * 1024;
/// Output arriving in order is acked once this much is owed or this long
/// after the first unacked byte, whichever comes first.
const ACK_BYTES: usize = 16 * 1024;
const ACK_DELAY: Duration = Duration::from_millis(2);
/// Arrivals a packet reports at most (less than a datagram); as many
/// waiting, and one goes at once.
const ARRIVALS_MAX: usize = 48;
/// Duplicate acks sent per gap: the server retransmits after three, and
/// a few spare ones keep a lost ack from leaving it to the timeout.
const DUP_ACKS: u8 = 8;
/// Resends of output already here are acked at most this often, so a lost
/// ack is repaired without each copy reading as a duplicate ack.
const STALE_ACK_GAP: Duration = Duration::from_millis(50);

pub const DEFAULT_ESCAPE: u8 = b'~';

/// Lines for the `~l` window; it runs on its own thread.
pub type Lister = Arc<dyn Fn() -> Vec<ListRow> + Send + Sync>;

fn request_listing(lister: Lister) -> std::sync::mpsc::Receiver<Vec<ListRow>> {
    let (send, receive) = std::sync::mpsc::channel();
    std::thread::spawn(move || { let _ = send.send(lister()); });
    receive
}

fn session_list_lines(rows: &[ListRow]) -> Vec<Line<'static>> {
    use ratatui::style::Stylize;
    let mut lines = vec![Line::from("rsh sessions (m rename)").cyan().bold(), Line::default()];
    lines.extend(rows.iter().map(|row| row.text.clone()));
    lines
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
    /// Host and session id.
    Rsh(String, u64),
    /// Host and tmux session name.
    Tmux(String, String),
}

pub struct Attached {
    pub host: String,
    pub peer: SocketAddr,
    /// The attachment's own keys, from the handshake.
    pub key: Key,
    /// The token key, for asking the server whether the attachment still
    /// exists when it has gone quiet.
    pub token_key: Key,
    pub session: u64,
    pub attach: u64,
    pub label: String,
    /// The handshake's TCP connection, for `run` to go on with.
    pub wire: std::cell::RefCell<Option<Wire>>,
}

impl Attached {
    pub fn new(host: &str, peer: SocketAddr, token_key: &Key, done: crate::net::Handshake) -> Self {
        Self {
            host: host.to_string(),
            peer,
            key: done.key,
            token_key: token_key.clone(),
            session: done.attached.session,
            attach: done.attach,
            label: done.attached.label,
            wire: std::cell::RefCell::new(done.wire),
        }
    }
}

pub enum Input {
    /// Raw keystrokes from this fd (a tty in raw mode).
    Tty(i32),
    /// Bytes streamed from a pipe or file; after its end the session
    /// detaches once output goes quiet.
    Pipe(i32),
    /// A fixed script, sent at once; the session detaches when it is done.
    Script(Vec<u8>),
    /// No input: the client stays until the session ends or a signal.
    Nothing,
}

/// Reason reported when the server answers `KIND_PING` with `0`.
const SESSION_GONE_REASON: &str =
    "the server no longer has this session (it ended, another client took it, or the server restarted)";

fn session_gone_notice(label: &str, tmux: bool) -> Vec<String> {
    let name = crate::cli::printable(label);
    let action = if tmux {
        format!("Enter: reconnect tmux '{name}'")
    } else {
        format!("Enter: reconnect '{name}'")
    };
    vec![
        "[ Session ended on server ]".to_string(),
        String::new(),
        "Server no longer has this session".to_string(),
        "(ended, taken by another client, or restarted).".to_string(),
        String::new(),
        action,
        "Esc / q: quit".to_string(),
    ]
}

#[derive(Debug, PartialEq, Eq)]
enum GoneKey {
    Reconnect,
    Quit,
    Ignore,
}

fn gone_action(key: &WindowKey) -> GoneKey {
    match key {
        WindowKey::Enter => GoneKey::Reconnect,
        WindowKey::Close | WindowKey::Char('q' | 'Q' | '\x04') => GoneKey::Quit,
        _ => GoneKey::Ignore,
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum Outcome {
    Detached,
    /// `~.` in a tmux session: detached, and its rsh session is to end.
    Left,
    /// Detached to attach this instead, picked in `~l`.
    Switch(Target),
    /// Session is gone on the server; user chose to start or reattach it.
    Reconnect,
    Exited(i32),
    Kicked(String),
}

pub struct Options<'a> {
    pub size: (u16, u16),
    pub escape: Option<u8>,
    pub raw: Option<&'a RawTerm>,
    /// Local listeners (`-L`) and the channels of this session.
    pub forwarder: Option<Forwarder>,
    /// Targets the server may ask this client to connect to (`-R`).
    pub allowed_targets: Vec<String>,
    pub sessions: Option<Lister>,
    /// Counts `rsh test render` frames as they arrive for the terminal.
    pub frames: Option<Arc<std::sync::Mutex<crate::bench::FrameCount>>>,
    /// The session joins this tmux session: `~.` leaves it (`Outcome::Left`).
    pub tmux: Option<String>,
    /// OSC 52 clipboard reads reach the terminal (`clipboard_read` in
    /// `~/.rsh/config.yaml`).
    pub clipboard_read: bool,
    /// Desktop notification OSCs (`9;<msg>`, `777;notify`, `99`,
    /// `1337;RequestAttention`) reach the terminal (`notifications` in
    /// `~/.rsh/config.yaml`). Progress bar (`OSC 9;4`) and CWD (`OSC 9;9`)
    /// always pass through.
    pub notifications: bool,
    pub show_stats: bool,
    pub inspect: bool,
    pub controls: Option<crate::session_ui::Controls>,
}

static WINCH: AtomicBool = AtomicBool::new(false);
static CONT: AtomicBool = AtomicBool::new(false);
static QUIT: AtomicBool = AtomicBool::new(false);

// A signal can arrive while rendering, before poll starts. The byte remains
// readable then, unlike EINTR, so an idle heartbeat cannot delay a resize.
static SIGNAL_WRITE: AtomicI32 = AtomicI32::new(-1);
static SIGNAL_READ: AtomicI32 = AtomicI32::new(-1);

struct SignalPipe { read: std::os::fd::OwnedFd, write: std::os::fd::OwnedFd }

impl SignalPipe {
    fn new() -> io::Result<Self> {
        use std::os::fd::FromRawFd;
        let mut fds = [-1; 2];
        if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 { return Err(io::Error::last_os_error()); }
        let pipe = Self { read: unsafe { std::os::fd::OwnedFd::from_raw_fd(fds[0]) }, write: unsafe { std::os::fd::OwnedFd::from_raw_fd(fds[1]) } };
        for fd in fds {
            if unsafe { libc::fcntl(fd, libc::F_SETFL, libc::O_NONBLOCK) } < 0 || unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) } < 0 {
                return Err(io::Error::last_os_error());
            }
        }
        Ok(pipe)
    }
}

fn drain_signal_pipe(fd: i32) {
    let mut bytes = [0u8; 256];
    while fd >= 0 && unsafe { libc::read(fd, bytes.as_mut_ptr().cast(), bytes.len()) } > 0 {}
}

extern "C" fn on_signal(signal: libc::c_int) {
    match signal {
        libc::SIGWINCH => WINCH.store(true, Ordering::Relaxed),
        libc::SIGCONT => CONT.store(true, Ordering::Relaxed),
        _ => QUIT.store(true, Ordering::Relaxed),
    }
    let fd = SIGNAL_WRITE.load(Ordering::Relaxed);
    if fd >= 0 {
        unsafe {
            // write is async-signal-safe; preserve the interrupted syscall's
            // errno even when a full nonblocking pipe returns EAGAIN.
            #[cfg(target_os = "macos")]
            let errno = libc::__error();
            #[cfg(not(target_os = "macos"))]
            let errno = libc::__errno_location();
            let saved = *errno;
            libc::write(fd, [1u8].as_ptr().cast(), 1);
            *errno = saved;
        }
    }
}

/// Signal handlers without SA_RESTART, so poll() wakes on them.
pub fn install_signal_handlers() {
    use std::os::fd::AsRawFd;
    static PIPE: std::sync::OnceLock<Option<SignalPipe>> = std::sync::OnceLock::new();
    if let Some(pipe) = PIPE.get_or_init(|| SignalPipe::new().ok()) {
        SIGNAL_READ.store(pipe.read.as_raw_fd(), Ordering::Relaxed);
        SIGNAL_WRITE.store(pipe.write.as_raw_fd(), Ordering::Relaxed);
    }
    unsafe {
        let mut action: libc::sigaction = std::mem::zeroed();
        action.sa_sigaction = on_signal as *const () as usize;
        libc::sigemptyset(&mut action.sa_mask);
        action.sa_flags = 0;
        for signal in [libc::SIGWINCH, libc::SIGCONT, libc::SIGTERM, libc::SIGHUP, libc::SIGINT, libc::SIGQUIT] {
            libc::sigaction(signal, &action, std::ptr::null_mut());
        }
    }
}

struct Escape {
    key: Option<u8>,
    /// The escape key just typed, as it came in, held until the next key
    /// says whether it starts a command.
    held: Option<Vec<u8>>,
    /// Characters typed on the current line, as far as keys tell: Enter,
    /// Ctrl-C, Ctrl-U and Ctrl-W start over, Backspace takes one back. A
    /// printable escape key counts when this is 0, so `~~` and a Backspace
    /// leave `~` usable again.
    typed: usize,
    /// Inside a bracketed paste: pasted text is never a command.
    pasting: bool,
    /// The start of a sequence cut off at the end of a read, kept for the
    /// next one; sent as it is if nothing follows soon (`expire`).
    partial: Vec<u8>,
    partial_since: Option<Instant>,
    deferred: Vec<u8>,
}

/// How long a cut-off sequence waits for the rest.
const PARTIAL_WAIT: Duration = Duration::from_millis(50);

enum Upload {
    Path(String),
    Sending(std::sync::mpsc::Receiver<Result<String, String>>),
}

impl Upload {
    fn start(ssh: String, host: String, source: Option<String>) -> Self {
        let (send, receive) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let result = crate::transfer::paste(&ssh, &host, source.as_deref(), true);
            let _ = send.send(result.map_err(|e| e.to_string()));
        });
        Self::Sending(receive)
    }
}

enum Command {
    Paste,
    Upload,
    Detach,
    Help,
    Redraw,
    List,
    Rename,
    Settings,
    Inspect,
}

/// One piece of input, as far as the escape key cares.
#[derive(Debug, PartialEq, Eq)]
enum Unit {
    /// Something the terminal sends on its own (mouse, focus, answers to
    /// queries, key releases, a lone modifier key): it is passed on and
    /// changes nothing here.
    Report,
    /// A key, with the character it types when it types one plainly (no
    /// modifier but Shift, or Ctrl for a control character).
    Key(Option<char>),
    /// A sequence that has not ended within the bytes at hand.
    Partial,
}

impl Escape {
    fn new(key: Option<u8>) -> Self {
        Escape {
            key,
            held: None,
            typed: 0,
            pasting: false,
            partial: Vec::new(),
            partial_since: None,
            deferred: Vec::new(),
        }
    }

    /// Splits keystrokes into bytes for the session and local commands.
    /// Like ssh: a printable escape character counts only at the start of
    /// a line, and it followed by anything else is sent as typed. Keys may
    /// come encoded (kitty keyboard protocol, modifyOtherKeys) when the
    /// program asked the terminal for that, and reports from the terminal
    /// (focus, mouse) may come between them.
    #[cfg(test)]
    fn filter(&mut self, bytes: &[u8], out: &mut Vec<u8>) -> Vec<Command> {
        self.filter_input(bytes, out, false)
    }

    fn filter_input(&mut self, bytes: &[u8], out: &mut Vec<u8>, stop_at_window: bool) -> Vec<Command> {
        let mut commands = Vec::new();
        let Some(key) = self.key else {
            out.extend_from_slice(bytes);
            return commands;
        };
        let key = char::from(key);
        let mut input = std::mem::take(&mut self.partial);
        // The wait counts from the first cut, not from each new read.
        let since = self.partial_since.take();
        input.extend_from_slice(bytes);
        let mut rest = &input[..];
        while !rest.is_empty() {
            let (len, unit) = next_unit(rest, true);
            let raw = &rest[..len];
            rest = &rest[len..];
            if unit == Unit::Partial {
                self.partial = raw.to_vec();
                self.partial_since = Some(since.unwrap_or_else(Instant::now));
                break;
            }
            if raw == b"\x1b[200~" {
                // A held escape key belongs before the paste.
                if let Some(held) = self.held.take() {
                    out.extend_from_slice(&held);
                }
                self.pasting = true;
                out.extend_from_slice(raw);
                continue;
            }
            if raw == b"\x1b[201~" {
                // The line state is the pasted text's last character's.
                self.pasting = false;
                out.extend_from_slice(raw);
                continue;
            }
            let ch = match unit {
                Unit::Key(ch) if self.pasting => {
                    out.extend_from_slice(raw);
                    self.count(ch);
                    continue;
                }
                Unit::Key(ch) => ch,
                _ => {
                    out.extend_from_slice(raw);
                    continue;
                }
            };
            if let Some(held) = self.held.take() {
                let command = match ch {
                    Some('.') => Some(Command::Detach),
                    Some('h' | '?') => Some(Command::Help),
                    Some('r') => Some(Command::Redraw),
                    Some('i') => Some(Command::Inspect),
                    Some('u') => Some(Command::Upload),
                    Some('v') => Some(Command::Paste),
                    Some('l') => Some(Command::List),
                    Some('m') => Some(Command::Rename),
                    Some(',') => Some(Command::Settings),
                    _ if command_comma(raw) => Some(Command::Settings),
                    _ => None,
                };
                if let Some(command) = command {
                    let opens_window = matches!(command, Command::Paste | Command::Upload | Command::Help | Command::List | Command::Rename | Command::Settings);
                    commands.push(command);
                    if stop_at_window && opens_window { self.deferred.extend_from_slice(rest); break; }
                    continue;
                }
                // Not a command: the escape key itself was typed, and then
                // this key unless it was the escape key again (`~~`).
                out.extend_from_slice(&held);
                self.count(Some(key));
                if ch != Some(key) {
                    out.extend_from_slice(raw);
                    self.count(ch);
                }
            } else if ch == Some(key) && (key < ' ' || self.typed == 0) {
                self.held = Some(raw.to_vec());
            } else {
                out.extend_from_slice(raw);
                self.count(ch);
            }
        }
        commands
    }

    fn count(&mut self, ch: Option<char>) {
        match ch {
            Some('\r' | '\n' | '\x03' | '\x15' | '\x17') => self.typed = 0,
            Some('\x7f' | '\x08') => self.typed = self.typed.saturating_sub(1),
            // One per character: UTF-8 continuation bytes come one by one.
            Some(c) if !c.is_control() && !('\u{80}'..='\u{bf}').contains(&c) => self.typed += 1,
            _ => {}
        }
    }

    /// A cut-off sequence nothing completed in time was typed as it is
    /// (Alt+[ for one): it goes to the session.
    fn expire(&mut self, now: Instant, out: &mut Vec<u8>) {
        if self.partial_since.is_some_and(|since| now.duration_since(since) >= PARTIAL_WAIT) {
            // A held escape key came first.
            if let Some(held) = self.held.take() {
                out.extend_from_slice(&held);
                self.count(self.key.map(char::from));
            }
            self.partial_since = None;
            let partial = std::mem::take(&mut self.partial);
            for &byte in &partial {
                if byte != 0x1b {
                    self.count(Some(char::from(byte)));
                }
            }
            out.extend_from_slice(&partial);
        }
    }

    /// The keys for an open window, joined with a cut-off sequence from
    /// the last read; a sequence cut again is kept for the next.
    /// Keys for an open window, and the reports among them (mouse, focus,
    /// a clipboard answer), which still go to the session. A unit cut
    /// between reads waits for the rest.
    fn window_keys(&mut self, bytes: &[u8]) -> (Vec<WindowKey>, Vec<u8>) {
        let mut input = std::mem::take(&mut self.partial);
        let since = self.partial_since.take();
        input.extend_from_slice(bytes);
        let mut keys = Vec::new();
        let mut reports = Vec::new();
        let mut rest = &input[..];
        while !rest.is_empty() {
            let (len, unit) = next_unit(rest, false);
            if unit == Unit::Partial {
                self.partial = rest.to_vec();
                self.partial_since = Some(since.unwrap_or_else(Instant::now));
                break;
            }
            if &rest[..len] == b"\x1b[200~" {
                self.pasting = true;
            } else if &rest[..len] == b"\x1b[201~" {
                self.pasting = false;
            } else if self.pasting {
                if let Unit::Key(Some(ch)) = unit {
                    if !ch.is_control() { keys.push(WindowKey::Char(ch)); }
                }
            } else if unit == Unit::Report {
                reports.extend_from_slice(&rest[..len]);
            } else {
                keys.push(window_key(&rest[..len], &unit));
            }
            rest = &rest[len..];
        }
        (keys, reports)
    }
}

/// The first unit of `bytes` and its length.
fn next_unit(bytes: &[u8], alt_meta: bool) -> (usize, Unit) {
    if bytes[0] >= 0xc2 {
        let len = match bytes[0] { 0xc2..=0xdf => 2, 0xe0..=0xef => 3, 0xf0..=0xf4 => 4, _ => 1 };
        if bytes.len() < len { return (bytes.len(), Unit::Partial); }
        if let Ok(text) = std::str::from_utf8(&bytes[..len]) { return (len, Unit::Key(text.chars().next())); }
    }
    if bytes[0] == 0x1b && bytes.len() == 1 { return (1, Unit::Partial); }
    if bytes[0] != 0x1b { return (1, Unit::Key(Some(char::from(bytes[0])))); }
    match bytes[1] {
        // X10 mouse: CSI M and three raw bytes.
        b'[' if bytes.get(2) == Some(&b'M') => {
            if bytes.len() >= 6 {
                (6, Unit::Report)
            } else {
                (bytes.len(), Unit::Partial)
            }
        }
        b'[' => {
            let mut end = 2;
            while end < bytes.len() && (0x30..=0x3f).contains(&bytes[end]) {
                end += 1;
            }
            let params_end = end;
            while end < bytes.len() && (0x20..=0x2f).contains(&bytes[end]) {
                end += 1;
            }
            match bytes.get(end) {
                Some(&last) if (0x40..=0x7e).contains(&last) => (end + 1, csi_unit(&bytes[2..params_end], last)),
                None => (bytes.len(), Unit::Partial),
                _ => (1, Unit::Key(None)),
            }
        }
        b'O' if bytes.len() >= 3 => (3, Unit::Key(None)),
        b'O' => (2, Unit::Partial),
        // Answers to OSC, DCS, and APC (e.g. Kitty Graphics) queries, up to BEL or ST.
        b']' | b'P' | b'_' => {
            let allow_bel = bytes[1] != b'_';
            (2..bytes.len())
                .find_map(|i| match bytes[i] {
                    0x07 if allow_bel => Some(i + 1),
                    0x1b if bytes.get(i + 1) == Some(&b'\\') => Some(i + 2),
                    _ => None,
                })
                .map_or((bytes.len(), Unit::Partial), |end| (end, Unit::Report))
        }
        // Alt+<key>: ESC followed by a printable ASCII byte or Backspace/Enter.
        // Only coalesced for session input (not modal windows where Esc+key is close-then-key).
        b if alt_meta && ((0x20..=0x7f).contains(&b) || matches!(b, 0x08 | b'\r' | b'\n')) => (2, Unit::Key(None)),
        _ => (1, Unit::Key(Some('\x1b'))),
    }
}

fn command_comma(raw: &[u8]) -> bool {
    // Kitty keyboard protocol: Super/Command is modifier bit 8 (+1).
    // Mask out CapsLock (64) and NumLock (128) lock bits.
    let Some(params) = raw.strip_prefix(b"\x1b[").and_then(|v| v.strip_suffix(b"u")) else { return false };
    let Ok(text) = std::str::from_utf8(params) else { return false };
    let mut fields = text.split(';');
    let key_ok = fields.next().is_some_and(|key| key.split(':').next() == Some("44"));
    let mods_ok = fields.next().is_some_and(|mods| {
        let mut parts = mods.split(':');
        let Some(bits) = parts.next().and_then(|m| m.parse::<u32>().ok()).and_then(|m| m.checked_sub(1)) else {
            return false;
        };
        let event_ok = matches!(parts.next(), None | Some("1") | Some("2"));
        event_ok && (bits & !(64 | 128)) == 8
    });
    key_ok && mods_ok
}

fn csi_unit(params: &[u8], last: u8) -> Unit {
    let text = String::from_utf8_lossy(params);
    let first = params.first().copied();
    let mut fields = text.split(';');
    let mut keys = fields.next().unwrap_or("").split(':');
    let mut modifiers = fields.next().unwrap_or("1").split(':');
    let mods = modifiers.next().and_then(|m| m.parse::<u32>().ok()).unwrap_or(1);
    // kitty reports releases (event 3) of every key when asked to.
    if modifiers.next() == Some("3") {
        return Unit::Report;
    }
    match last {
        b'M' | b'm' if first == Some(b'<') => Unit::Report,
        b'I' | b'O' if params.is_empty() => Unit::Report,
        b'R' | b'c' | b'n' | b't' | b'y' => Unit::Report,
        _ if matches!(first, Some(b'?' | b'>' | b'=')) => Unit::Report,
        // kitty: CSI code[:shifted[:base]] ; modifiers[:event] ; text u
        b'u' => {
            let code = keys.next().and_then(|c| c.parse::<u32>().ok());
            let shifted = keys.next().and_then(|c| c.parse::<u32>().ok());
            match code {
                // Shift, Ctrl, Alt and the like pressed alone, Caps Lock, Num Lock.
                Some(57358..=57360 | 57441..=57454) => Unit::Report,
                Some(code) => Unit::Key(plain_key(code, shifted, mods)),
                None => Unit::Key(None),
            }
        }
        // xterm modifyOtherKeys: CSI 27 ; modifiers ; code ~
        b'~' if text.starts_with("27;") => {
            let mut fields = text.split(';').skip(1);
            let mods = fields.next().and_then(|m| m.parse().ok()).unwrap_or(1);
            let code = fields.next().and_then(|c| c.parse().ok());
            Unit::Key(code.and_then(|code| plain_key(code, None, mods)))
        }
        _ => Unit::Key(None),
    }
}

/// The character a key types when it types one plainly: unmodified or
/// with Shift, or a control character with Ctrl (and Shift). `mods` is
/// the protocols' 1 + bits (Shift 1, Alt 2, Ctrl 4, …); Caps and Num Lock
/// are ignored.
fn plain_key(code: u32, shifted: Option<u32>, mods: u32) -> Option<char> {
    const SHIFT: u32 = 1;
    const CTRL: u32 = 4;
    let bits = mods.saturating_sub(1) & !(64 | 128);
    match (code, bits) {
        (13 | 57414, 0 | SHIFT) => Some('\r'),
        // kitty's functional keys (keypad, F13 and up, media): no text.
        (57344..=63743, _) => None,
        // Shift+key without the shifted key reported (kitty flag 8 alone):
        // the US layout's, which is where `~` is.
        (_, SHIFT) if shifted.is_none() => {
            let base = char::from_u32(code)?;
            let us = "`1234567890-=[]\\;',./";
            let up = "~!@#$%^&*()_+{}|:\"<>?";
            Some(us.find(base).and_then(|at| up[at..].chars().next()).unwrap_or(base.to_ascii_uppercase()))
        }
        (_, 0) => char::from_u32(code),
        (_, SHIFT) => char::from_u32(shifted.unwrap_or(code)),
        (_, CTRL) | (_, 5) => {
            let base = if bits & SHIFT != 0 { shifted.unwrap_or(code) } else { code };
            let control = match char::from_u32(base)? {
                c @ '@'..='\x7f' => (c as u8) & 0x1f,
                '2' | ' ' => 0,
                '3' => 0x1b,
                '4' => 0x1c,
                '5' => 0x1d,
                '6' => 0x1e,
                '7' | '-' | '/' => 0x1f,
                _ => return None,
            };
            Some(char::from(control))
        }
        _ => None,
    }
}

pub fn escape_name(key: u8) -> String {
    if key < 0x20 {
        format!("Ctrl-{}", (key + 0x40) as char)
    } else {
        (key as char).to_string()
    }
}

struct Link {
    scroll: Option<proto::ScrollRequest>,
    scroll_ack: u64,
    scroll_status_counter: Option<u64>,
    scroll_sent: u64,
    scroll_sent_at: Instant,
    window: ReplayWindow,
    wire: Wire,
    key: Key,
    attach: u64,
    last_sent: Instant,
    /// Since when and how many output bytes arrived that no packet acked yet.
    owed: Option<(Instant, usize)>,
    /// The output ack (generation, offset) the last packet carried.
    acked: (u32, u64),
    /// Numbered datagrams that arrived since the last packet, and when
    /// (microseconds since `clock`), for the server's path model.
    arrivals: Vec<(u32, u32)>,
    clock: Instant,
    traffic: u64,
}

impl Link {
    fn scroll_status(&mut self, counter: u64, status: proto::ScrollStatus) -> Option<proto::ScrollStatus> {
        if self.scroll_status_counter.is_some_and(|previous| counter <= previous) { return None; }
        self.scroll_status_counter = Some(counter);
        self.scroll_ack = self.scroll_ack.max(status.serial);
        Some(status)
    }

    fn scroll_at(&self) -> Option<Instant> {
        let request = self.scroll?;
        (request.serial > self.scroll_ack).then(|| self.scroll_sent_at +
            if request.serial != self.scroll_sent { Duration::from_millis(8) } else { proto::MIN_RTO })
    }

    fn send(&mut self, stream: &ClientStream, now: Instant) {
        // A datagram's worth at most: few beside a chunk of input, the rest
        // with the next packet.
        let base = ClientStream { feedback: &[], scroll: self.scroll, ..stream.clone() }.encoded_len();
        let budget = 1280usize - 48 - proto::SEAL_OVERHEAD; // IPv6 + UDP.
        let most = budget.saturating_sub(base + 8) / 8; // feedback length + clock.
        let most = most.min(ARRIVALS_MAX);
        let report = if self.arrivals.is_empty() || most == 0 {
            Vec::new()
        } else {
            let sent_us = self.micros(Instant::now());
            let arrivals = self.arrivals.drain(..self.arrivals.len().min(most)).collect();
            proto::Feedback { sent_us, arrivals }.encode()
        };
        let stream = ClientStream { feedback: &report, scroll: self.scroll, ..stream.clone() };
        if let Some(scroll) = self.scroll {
            self.scroll_sent = scroll.serial;
            self.scroll_sent_at = now;
        }
        let bytes = proto::seal(&self.key, Dir::ToServer, KIND_STREAM, self.attach, &stream.encode());
        self.send_packet(&bytes);
        self.last_sent = now;
        self.owed = None;
        self.acked = (stream.out_gen, stream.out_ack);
    }

    fn send_packet(&mut self, bytes: &[u8]) {
        // TCP deliberately drops packets while reconnecting and still returns
        // Ok; do not report those (or a queue rejected by a broken connection).
        if !self.wire.down() && self.wire.send(bytes).is_ok() && !self.wire.down() {
            self.traffic += bytes.len() as u64;
        }
    }

    fn micros(&self, at: Instant) -> u32 {
        at.saturating_duration_since(self.clock).as_micros() as u32
    }

    fn arrived(&mut self, pn: u32, at: Instant) {
        let at = self.micros(at);
        self.arrivals.push((pn, at));
    }
}

pub fn run(mux: &mut HostMux, attached: &Attached, input: Input, screen: &mut dyn Write, mut opts: Options) -> io::Result<Outcome> {
    let mut out = Paced::new(screen, matches!(input, Input::Tty(_)));
    let mut forwarder = opts.forwarder.take().unwrap_or_else(|| Forwarder::new(true));
    let allowed = std::mem::take(&mut opts.allowed_targets);
    let wire = match attached.wire.borrow_mut().take() {
        Some(wire) => wire,
        None => Wire::udp(mux.socket_for(&attached.host, attached.peer)?, attached.peer)?,
    };
    let start = Instant::now();
    let mut link = Link {
        scroll: None, scroll_ack: 0, scroll_status_counter: None, scroll_sent: 0, scroll_sent_at: start.checked_sub(proto::MIN_RTO).unwrap_or(start),
        window: ReplayWindow::new(),
        wire,
        key: attached.key.clone(),
        attach: attached.attach,
        last_sent: start.checked_sub(HEARTBEAT).unwrap_or(start),
        owed: None,
        acked: (0, 0),
        arrivals: Vec::new(),
        clock: start,
        traffic: 0,
    };
    let mut ping: Option<([u8; 24], Instant)> = None;
    let mut last_ping = start.checked_sub(HEARTBEAT).unwrap_or(start);
    let mut stats = HeaderStats::new(start, 0, 0);
    let tty = matches!(input, Input::Tty(_));
    let managed = tty && opts.tmux.is_none();
    let mut size = opts.size;
    if managed {
        link.scroll = Some(proto::ScrollRequest::default());
        let mut viewport = Viewport::new(size);
        viewport.set_inspecting(opts.inspect);
        out.viewport = Some(viewport);
    } else if tty && opts.inspect {
        let mut viewport = Viewport::new_passthrough(size);
        viewport.set_inspecting(true);
        out.viewport = Some(viewport);
    }
    let mut mirror = Terminal::with_history(size.0, size.1, 0);
    // Input stays resent on its timeout over TCP too: the server takes only
    // what the pty has room for and drops the rest of a datagram.
    let mut tx = Sender::new(0);
    let mut rx = Receiver::new(0);
    let mut escape = Escape::new(if tty { opts.escape } else { None });
    let host = attached.host.rsplit('@').next().unwrap_or(&attached.host);
    let mut decor = Decor {
        badge: (tty && out.viewport.is_none()).then(|| format!(" {}:{host} ", crate::cli::printable(&attached.label))),
        armed: false,
        selected: None,
        window: None,
        alert: None,
        drawn: Vec::new(),
    };
    let mut upload = None;
    let mut listing: Option<std::sync::mpsc::Receiver<Vec<ListRow>>> = None;
    // What this client is on, as `~l` rows name it.
    let mut here = match &opts.tmux {
        Some(name) => Target::Tmux(attached.host.clone(), name.clone()),
        None => Target::Rsh(attached.host.clone(), attached.session),
    };
    let mut list_rows: Vec<ListRow> = Vec::new();
    let mut label = attached.label.clone();
    let mut modal: Option<crate::session_ui::Modal> = None;
    let mut list_return: Option<usize> = None;
    let mut list_focus: Option<Target> = None;
    let mut modal_serial = 0u64;
    let mut rename_serial = 0u64;
    let mut renaming: Option<std::sync::mpsc::Receiver<(Target, Result<String, String>)>> = None;
    let mut prediction_mode = if tty { Mode::from_env() } else { Mode::Never };
    let mut last_heard = start;
    let mut last_hop = start;
    let mut stale_acked = start.checked_sub(STALE_ACK_GAP).unwrap_or(start);
    // Duplicate acks sent for the gap at (generation, offset): three start
    // a fast retransmit; a few more cover lost ones.
    let mut dup_acked = (0u32, 0u64, 0u8);
    let mut script_activity = start;
    let mut wake = Wakeful::new(start);
    let mut alert_drawn = start;
    let mut sync_since: Option<Instant> = None;
    let mut flags = 0u8;
    let mut redraw_wanted: Option<u32> = None;
    let mut force_send = false;
    let mut exit: Option<(i32, u32, u64)> = None;
    let mut stdin_eof: Option<Instant> = None;
    let mut behind = true;
    let mut updates = false;
    let mut predictor = Predictor::new(prediction_mode);
    let mut repaint = false;
    let mut held: Vec<u8> = Vec::new();
    // The generation under way when it is one deflate stream, and its inflater.
    let mut zgen: Option<(u32, proto::Inflater)> = None;
    let mut local_ground = true;
    let mut session_gone = false;
    let mut buf = vec![0u8; 65536];
    if let Input::Script(script) = &input {
        tx.push(script);
        stdin_eof = Some(start);
    }
    let stdin_fd = match input {
        Input::Tty(fd) | Input::Pipe(fd) => Some(fd),
        Input::Script(_) | Input::Nothing => None,
    };
    loop {
        let now = Instant::now();
        let mut wait = if session_gone {
            Duration::from_secs(1)
        } else {
            wake.heartbeat(now).saturating_sub(now.duration_since(link.last_sent))
        };
        if let Some(due) = out.due() {
            wait = wait.min(due.saturating_duration_since(now));
        }
        if escape.partial_since.is_some() {
            wait = wait.min(PARTIAL_WAIT);
        }
        if !session_gone {
            if let Some(viewport) = &mut out.viewport {
                if viewport.server_scroll() {
                    link.scroll = Some(viewport.request);
                }
                if !viewport.replies.is_empty() {
                    let replies = std::mem::take(&mut viewport.replies);
                    if tx.pending() + replies.len() <= INPUT_BACKLOG { tx.push(&replies); }
                    wait = Duration::ZERO;
                }
                if let Some(deadline) = viewport.input_deadline() {
                    wait = wait.min(deadline.saturating_duration_since(now));
                }
            }
            if tty && opts.show_stats {
                wait = wait.min((stats.since + HEARTBEAT).saturating_duration_since(now));
            }
            if let Some(since) = sync_since.filter(|_| out.hold) {
                wait = wait.min((since + SYNC_HOLD).saturating_duration_since(now));
            }
            if let Some(at) = link.scroll_at() {
                wait = wait.min(at.saturating_duration_since(now));
            }
            if let Some(deadline) = tx.deadline() {
                wait = wait.min(deadline.saturating_duration_since(now));
            }
            if let Some((since, _)) = link.owed {
                wait = wait.min((since + ACK_DELAY).saturating_duration_since(now));
            }
            if let Some(deadline) = predictor.next_deadline(now) {
                wait = wait.min(deadline.saturating_duration_since(now));
            }
            if decor.alert.is_some() || wake.silence(last_heard, now) >= wake.scaled(SHOW_SILENCE, now) / 2 {
                wait = wait.min(Duration::from_millis(250));
            }
            if stdin_eof.is_some() {
                wait = wait.min(Duration::from_millis(50));
            }
            if listing.is_some() || renaming.is_some() || upload.is_some() {
                wait = wait.min(Duration::from_millis(100));
            }
            if let Some(deadline) = forwarder.deadline() {
                wait = wait.min(deadline.saturating_duration_since(now));
            }
            if forwarder.needs_timer() {
                wait = wait.min(Duration::from_millis(100));
            }
            if let Some(at) = link.wire.next_service(now) {
                wait = wait.min(at.saturating_duration_since(now));
            }
        }
        let mut fds = vec![
            if session_gone {
                libc::pollfd { fd: -1, events: 0, revents: 0 }
            } else {
                link.wire.pollfd()
            },
            libc::pollfd {
                fd: stdin_fd
                    .filter(|_| stdin_eof.is_none() && (session_gone || tx.pending() < INPUT_BACKLOG))
                    .unwrap_or(-1),
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        let signal_fd = SIGNAL_READ.load(Ordering::Relaxed);
        fds.push(libc::pollfd { fd: signal_fd, events: libc::POLLIN, revents: 0 });
        if !session_gone {
            forwarder.pollfds(&mut fds);
        }
        unsafe {
            libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, wait.as_millis().max(1) as i32);
        }
        if fds[2].revents != 0 { drain_signal_pipe(signal_fd); }
        let now = Instant::now();
        if QUIT.swap(false, Ordering::Relaxed) {
            if session_gone {
                finish(&mut out, &mirror, &mut predictor, &mut decor)?;
                return Ok(Outcome::Kicked(SESSION_GONE_REASON.to_string()));
            }
            detach(&mut link, &rx, size, now);
            finish(&mut out, &mirror, &mut predictor, &mut decor)?;
            return Ok(Outcome::Detached);
        }
        if tty && WINCH.swap(false, Ordering::Relaxed) {
            let next = crate::pty::window_size(stdin_fd.unwrap_or(0));
            if next != size {
                if out.viewport.is_some() { out.prepare_viewport(); }
                size = next;
                // The terminal moved what rsh drew; a repaint clears it.
                if !decor.drawn.is_empty() {
                    decor.drawn.clear();
                    redraw_wanted = Some(rx.gen);
                }
                mirror.resize(size.0, size.1);
                if predictor.drawn() {
                    redraw_wanted = Some(rx.gen);
                }
                predictor.reset();
                if let Some(viewport) = &mut out.viewport {
                    viewport.resize(size);
                    redraw_wanted = Some(rx.gen);
                }
                force_send = true;
            } else if let Some(viewport) = &mut out.viewport {
                // A font/pixel-size change can leave the row/column count
                // unchanged while changing the pixel dimensions.
                viewport.refresh_cell_size();
            }
        }
        if CONT.swap(false, Ordering::Relaxed) {
            if let Some(raw) = opts.raw {
                let _ = raw.reenter();
            }
            if session_gone {
                decor.drawn.clear();
            }
            redraw_wanted = Some(rx.gen);
            if let Some(viewport) = &mut out.viewport { viewport.invalidate(); }
        }

        let mut wrote = false;
        if !session_gone && link.wire.service(now) {
            // The server takes the new connection at the first packet; what
            // went into the old one goes again.
            force_send = true;
            tx.rewind();
            forwarder.rewind();
        }
        while !session_gone {
            let Some((n, arrived)) = link.wire.recv(&mut buf) else {
                break;
            };
            link.traffic += n as u64;
            if proto::peek(&buf[..n]).is_some_and(|(kind, _)| kind == KIND_PONG) {
                // The server's answer to a PING, sealed with the token key.
                let Some(packet) = proto::open(&attached.token_key, Dir::ToClient, &buf[..n]) else {
                    continue;
                };
                let mut reader = proto::Reader::new(&packet.payload);
                let echo = reader.bytes_fixed(24);
                if let Some((_, at)) = ping.filter(|(nonce, _)| echo == Some(&nonce[..])) {
                    match reader.u8() {
                        Some(0) => {
                            if !tty {
                                finish(&mut out, &mirror, &mut predictor, &mut decor)?;
                                return Ok(Outcome::Kicked(SESSION_GONE_REASON.to_string()));
                            }
                            session_gone = true;
                            ping = None;
                            local_ground = true;
                            behind = false;
                            out.hold = false;
                            sync_since = None;
                            decor.window = None;
                            decor.selected = None;
                            modal = None;
                            listing = None;
                            renaming = None;
                            list_return = None;
                            list_rows.clear();
                            list_focus = None;
                            escape.partial.clear();
                            escape.partial_since = None;
                            out.write_all(&predictor.undo(&mirror))?;
                            out.write_all(&decor.undo(&mirror))?;
                            decor.alert = Some(session_gone_notice(&label, opts.tmux.is_some()));
                            wrote = true;
                            break;
                        }
                        Some(1) => {
                            stats.latency = Some(now.saturating_duration_since(at));
                            ping = None;
                        }
                        _ => {}
                    }
                }
                continue;
            }
            let Some(packet) = proto::open(&link.key, Dir::ToClient, &buf[..n]) else {
                continue;
            };
            if packet.session != link.attach {
                continue;
            }
            if packet.kind == KIND_KICKED {
                finish(&mut out, &mirror, &mut predictor, &mut decor)?;
                return Ok(Outcome::Kicked(proto::Reader::new(&packet.payload).str().unwrap_or_default()));
            }
            if packet.kind == KIND_CHANNEL {
                if let Some(msg) = forward::Message::decode(&packet.payload) {
                    if link.window.check(&packet.nonce) {
                        last_heard = now;
                        forwarder.receive(&msg, now, &|target| allowed.iter().any(|t| t == target));
                    }
                }
                continue;
            }
            if packet.kind != KIND_STREAM {
                continue;
            }
            let Some(stream) = ServerStream::decode(&packet.payload) else {
                continue;
            };
            if !link.window.check(&packet.nonce) {
                continue;
            }
            last_heard = now;
            let data: &[u8] = stream.data;
            if let Some(status) = stream.scroll.and_then(|status| link.scroll_status(packet.counter, status)) {
                out.queue_view_status(stream.out_gen, stream.end_offset, status);
            }
            if tx.on_ack(0, stream.in_ack, now, !data.is_empty()) {
                // Accepted input can still be queued for the remote PTY.
                // Give the command time to respond after the last progress.
                script_activity = now;
            }
            let gen = rx.gen;
            if !data.is_empty() {
                if let Some(count) = &opts.frames {
                    if let Ok(mut count) = count.lock() {
                        count.packet(stream.out_gen, stream.out_offset, data.len(), rx.gen, rx.next, now);
                    }
                }
                let (same, before, ahead) = (stream.out_gen == rx.gen, rx.next, rx.held());
                let new = rx.accept(stream.out_gen, stream.out_offset, data, usize::MAX);
                // Record arrival for SACK/RACK before any immediate dup-ACK
                // sends, skipping packets dropped due to MAX_AHEAD.
                if !rx.last_dropped() {
                    if let Some(pn) = stream.pn {
                        link.arrived(pn, arrived);
                    }
                }
                // A generation sent as one deflate stream is inflated in order.
                let new = if stream.flags & proto::FLAG_ZSTREAM != 0 && stream.out_gen == rx.gen && !new.is_empty() {
                    if zgen.as_ref().map(|(gen, _)| *gen) != Some(rx.gen) {
                        zgen = Some((rx.gen, proto::Inflater::default()));
                    }
                    match zgen.as_mut().and_then(|(_, z)| z.push(&new)) {
                        Some(bytes) => bytes,
                        None => {
                            // Broken: a repaint starts a new generation.
                            redraw_wanted = Some(rx.gen);
                            Vec::new()
                        }
                    }
                } else {
                    new
                };
                if same && stream.out_offset > before {
                    // Past a gap: acked at once, so the duplicate acks start
                    // a fast retransmit of the hole. An ack the server has
                    // not had yet (a delayed one) moves it on, not counted.
                    if (dup_acked.0, dup_acked.1) != (rx.gen, rx.next) {
                        dup_acked = (rx.gen, rx.next, 0);
                    }
                    // A second copy of what is held already says nothing new.
                    if dup_acked.2 < DUP_ACKS && rx.held() != ahead {
                        if link.acked == (rx.gen, rx.next) {
                            dup_acked.2 += 1;
                        }
                        link.send(&client_stream(&rx, size, 0, tx.end(), &[]), now);
                    }
                } else if rx.gen == gen && rx.next == before {
                    // A resend of what is here already: acked (seldom) only
                    // when the server may not know, as an ack can be lost.
                    if link.acked != (rx.gen, rx.next) && now.duration_since(stale_acked) >= STALE_ACK_GAP {
                        stale_acked = now;
                        force_send = true;
                    }
                } else if rx.gen == gen && rx.next - before > data.len() as u64 {
                    // A hole filled: the sender is waiting to hear it.
                    force_send = true;
                } else {
                    let (since, bytes) = link.owed.unwrap_or((now, 0));
                    link.owed = Some((since, bytes + data.len()));
                }
                if !new.is_empty() {
                    out.write_all(&decor.undo(&mirror))?;
                    out.write_all(&predictor.undo(&mirror))?;
                    // Only whole sequences reach the tty; a split tail waits
                    // for the next datagram, so the notice, badge and guesses
                    // are never written into the middle of one.
                    let cut = mirror.feed_to_ground(&new);
                    // `mirror` is a local state mirror and never drains incremental
                    // graphics queues; clear them so memory stays strictly bounded.
                    mirror.graphics_mut().clear_pending();
                    if cut > 0 {
                        let mut chunk = std::mem::take(&mut held);
                        chunk.extend_from_slice(&new[..cut]);
                        if let Some(count) = &opts.frames {
                            chunk = count.lock().map(|mut count| count.take(&chunk, now)).unwrap_or(chunk);
                        }
                        out.write_all(&filter_output(&chunk, opts.clipboard_read, opts.notifications))?;
                        out.remote_pending = true;
                        held.clear();
                        held.extend_from_slice(&new[cut..]);
                        local_ground = true;
                    } else {
                        held.extend_from_slice(&new);
                    }
                    if held.len() > HOLD_LIMIT {
                        out.write_all(&filter_output_clamped(&held, opts.clipboard_read, opts.notifications))?;
                        out.remote_pending = true;
                        held.clear();
                        local_ground = mirror.at_ground();
                    }
                    wrote = true;
                    repaint = true;
                    script_activity = now;
                    wake.active(now);
                }
            } else if let Some(pn) = stream.pn {
                link.arrived(pn, arrived);
            }
            if link.arrivals.len() >= ARRIVALS_MAX {
                force_send = true;
            }
            if rx.gen != gen {
                force_send = true;
            }
            if stream.out_gen == rx.gen {
                behind = rx.next < stream.end_offset;
                updates = stream.flags & proto::FLAG_UPDATES != 0;
            }
            if stream.flags & FLAG_EXITED != 0 && stream.out_gen == rx.gen {
                exit = Some((stream.exit_code, stream.out_gen, stream.end_offset));
            }
            out.receive_view(rx.gen, rx.next, &stream);
        }

        // An ACK or a reordered packet can announce a view before its
        // screen arrives. Apply its visual position only with those bytes.
        out.prepare_viewport();

        let local_input_due = !session_gone && out.viewport.as_ref().and_then(Viewport::input_deadline).is_some_and(|at| now >= at);
        if fds[1].revents != 0 || local_input_due {
            if let Some(fd) = stdin_fd {
                let room = if session_gone { 16384 } else { INPUT_BACKLOG.saturating_sub(tx.pending()).min(16384) };
                let n = if room == 0 || fds[1].revents == 0 { -2 } else { unsafe { libc::read(fd, buf.as_mut_ptr().cast(), room) } };
                let gone = n == 0 || (n == -1 && fds[1].revents & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL) != 0);
                if gone && session_gone {
                    finish(&mut out, &mirror, &mut predictor, &mut decor)?;
                    return Ok(Outcome::Kicked(SESSION_GONE_REASON.to_string()));
                } else if gone && !tty {
                    stdin_eof = Some(now);
                } else if gone {
                    detach(&mut link, &rx, size, now);
                    finish(&mut out, &mirror, &mut predictor, &mut decor)?;
                    return Ok(Outcome::Detached);
                }
                let mut incoming = if n > 0 { buf[..n as usize].to_vec() } else { Vec::new() };
                if session_gone {
                    let (keys, _) = escape.window_keys(&incoming);
                    for key in keys {
                        match gone_action(&key) {
                            GoneKey::Reconnect => {
                                finish(&mut out, &mirror, &mut predictor, &mut decor)?;
                                return Ok(Outcome::Reconnect);
                            }
                            GoneKey::Quit => {
                                finish(&mut out, &mirror, &mut predictor, &mut decor)?;
                                return Ok(Outcome::Kicked(SESSION_GONE_REASON.to_string()));
                            }
                            GoneKey::Ignore => {}
                        }
                    }
                    incoming.clear();
                } else if out.viewport.is_some() {
                    out.prepare_viewport();
                    incoming = out.viewport.as_mut().unwrap().input(&incoming, decor.window.is_some(), now);
                    if out.viewport.as_ref().unwrap().partial_expired {
                        // The viewport already waited for this incomplete
                        // unit. Escape must not start a second 50 ms wait.
                        escape.partial_since = Some(now.checked_sub(PARTIAL_WAIT).unwrap_or(now));
                    }
                }
                while !incoming.is_empty() {
                if decor.window.is_some() {
                    // Keys go to the window, not the session; reports the
                    // terminal sends (mouse, focus, answers) still go on.
                    let (mut keys, reports) = escape.window_keys(&incoming);
                    if !reports.is_empty() && tx.pending() + reports.len() <= INPUT_BACKLOG {
                        tx.push(&reports);
                    }
                    if upload.is_none() && modal.is_none() && decor.selected.is_none() && !keys.is_empty() {
                        // A window one only reads: any key closes it.
                        keys = vec![WindowKey::Close];
                    }
                    for key in keys {
                    if decor.window.is_none() {
                        break;
                    }
                    if let Some(job) = &mut upload {
                        out.write_all(&decor.undo(&mirror))?;
                        wrote = true;
                        if key == WindowKey::Close {
                            upload = None;
                            decor.window = None;
                        } else if let Upload::Path(path) = job {
                            match key {
                                WindowKey::Char(c) if !c.is_control() && path.len() < 4096 => path.push(c),
                                WindowKey::Backspace => { path.pop(); }
                                WindowKey::Enter if !path.is_empty() => {
                                    let source = std::mem::take(path);
                                    upload = Some(Upload::start(opts.controls.as_ref().unwrap().ssh.clone(), attached.host.clone(), Some(source)));
                                    decor.window = Some(vec![Line::from("File transfer"), Line::from("Uploading… Esc dismisses")]);
                                    break;
                                }
                                _ => {}
                            }
                            decor.window = Some(vec![Line::from("File transfer"), Line::from("Enter uploads · Esc cancels"), Line::from(path.clone())]);
                        }
                        continue;
                    }
                    if let (Some(window), Some(controls)) = (modal.as_mut(), opts.controls.as_ref()) {
                        use crate::session_ui::Effect;
                        out.write_all(&decor.undo(&mirror))?;
                        match window.handle(key, controls, &here, &label) {
                            Effect::Close => {
                                modal = None;
                                if let Some(line) = list_return.take() {
                                    decor.window = Some(session_list_lines(&list_rows));
                                    decor.selected = Some(line);
                                } else { decor.window = None; decor.selected = None; }
                            }
                            Effect::ShowStats(value) => {
                                opts.show_stats = value;
                                stats = HeaderStats::new(now, out.frames, link.traffic);
                            }
                            Effect::Inspect(value) => {
                                opts.inspect = value;
                                out.prepare_viewport();
                                if let Some(viewport) = &mut out.viewport {
                                    viewport.set_inspecting(value);
                                } else if value && tty {
                                    out.flush()?;
                                    let mut viewport = Viewport::new_passthrough(size);
                                    viewport.feed(&mirror.render(0));
                                    viewport.set_inspecting(true);
                                    out.viewport = Some(viewport);
                                    decor.badge = None;
                                }
                            }
                            Effect::Clipboard(value) => opts.clipboard_read = value,
                            Effect::Notifications(value) => opts.notifications = value,
                            Effect::EscapeKey(key) => {
                                escape.key = Some(key);
                                opts.escape = Some(key);
                            }
                            Effect::Prediction(mode) => {
                                out.write_all(&predictor.undo(&mirror))?;
                                prediction_mode = mode;
                                predictor = Predictor::new(mode);
                            }
                            Effect::Rename(_, _) if renaming.is_some() => {
                                window.busy = false;
                                window.status = "Another rename is still in progress".into();
                            }
                            Effect::Rename(target, name) => {
                                let rename = controls.rename.clone();
                                let (send, receive) = std::sync::mpsc::channel();
                                std::thread::spawn(move || { let result = rename(&target, &name); let _ = send.send((target, result)); });
                                renaming = Some(receive);
                                rename_serial = modal_serial;
                            }
                            Effect::None => {}
                        }
                        if let Some(window) = &modal {
                            decor.window = Some(window.lines(controls, &attached.host, &attached.peer.to_string(), &label, opts.tmux.is_some()).into_iter().map(Line::from).collect());
                            decor.selected = Some(window.selected);
                        }
                        wrote = true;
                        continue;
                    }
                    let picked = decor.selected.and_then(|line| list_rows.get(line.wrapping_sub(2))).and_then(|row| row.target.clone());
                    let key = match key { WindowKey::Char('k') => WindowKey::Up, WindowKey::Char('j') => WindowKey::Down, WindowKey::Char('q') => WindowKey::Close, other => other };
                    match key {
                        WindowKey::Char('m') if picked.is_some() && opts.controls.is_some() => {
                            let target = picked.expect("picked");
                            let name = match &target {
                                Target::Tmux(_, name) => name.clone(),
                                Target::Rsh(_, id) if *id == attached.session => label.clone(),
                                Target::Rsh(_, _) => String::new(),
                            };
                            let window = crate::session_ui::Modal::rename(target, name);
                            list_return = decor.selected;
                            modal_serial += 1;
                            out.write_all(&decor.undo(&mirror))?;
                            decor.window = Some(window.lines(opts.controls.as_ref().unwrap(), &attached.host, &attached.peer.to_string(), &label, opts.tmux.is_some()).into_iter().map(Line::from).collect());
                            decor.selected = Some(window.selected);
                            modal = Some(window);
                            listing = None;
                            wrote = true;
                        }
                        WindowKey::Up | WindowKey::Down => {
                            let count = list_rows.len();
                            let mut index = decor.selected.unwrap_or(2).saturating_sub(2);
                            // At most one circuit, skipping host/error headings.
                            for _ in 0..count {
                                index = if key == WindowKey::Up { (index + count - 1) % count } else { (index + 1) % count };
                                if list_rows[index].target.is_some() {
                                    out.write_all(&decor.undo(&mirror))?;
                                    decor.selected = Some(index + 2);
                                    if listing.is_some() { list_focus = list_rows[index].target.clone(); }
                                    wrote = true;
                                    break;
                                }
                            }
                        }
                        WindowKey::Enter if picked.as_ref().is_some_and(|target| *target != here) => {
                            detach(&mut link, &rx, size, now);
                            finish(&mut out, &mirror, &mut predictor, &mut decor)?;
                            return Ok(Outcome::Switch(picked.expect("picked")));
                        }
                        WindowKey::Enter | WindowKey::Close => {
                            out.write_all(&decor.undo(&mirror))?;
                            decor.window = None;
                            decor.selected = None;
                            list_rows.clear();
                            listing = None;
                            list_focus = None;
                            wrote = true;
                        }
                        _ => {}
                    }
                    }
                } else {
                    let mut keys = Vec::with_capacity(incoming.len());
                    let commands = escape.filter_input(&incoming, &mut keys, true);
                    if decor.armed != escape.held.is_some() {
                        out.write_all(&decor.undo(&mirror))?;
                        decor.armed = escape.held.is_some();
                        wrote = true;
                    }
                    if tx.pending() + keys.len() <= INPUT_BACKLOG {
                        let start = tx.end();
                        tx.push(&keys);
                        predictor.typed(&keys, start, &mirror, now);
                        repaint = true;
                    }
                    if !keys.is_empty() {
                        wake.active(now);
                    }
                    for command in commands {
                    match command {
                        Command::Paste | Command::Upload => {
                            if let Some(controls) = &opts.controls {
                                out.write_all(&decor.undo(&mirror))?;
                                let message = if matches!(command, Command::Paste) {
                                    upload = Some(Upload::start(controls.ssh.clone(), attached.host.clone(), None));
                                    "Uploading clipboard image… Esc dismisses"
                                } else {
                                    upload = Some(Upload::Path(String::new()));
                                    "Drag or type a local file · Enter uploads · Esc cancels"
                                };
                                decor.window = Some(vec![Line::from("File transfer"), Line::from(message)]);
                                decor.selected = None;
                                wrote = true;
                            }
                        }
                        Command::Rename | Command::Settings => {
                            if let Some(controls) = &opts.controls {
                                list_return = None;
                                modal_serial += 1;
                                let window = if matches!(command, Command::Rename) {
                                    crate::session_ui::Modal::rename(here.clone(), label.clone())
                                } else {
                                    let inspect = out.viewport.as_ref().is_some_and(|v| v.inspecting());
                                    crate::session_ui::Modal::settings(controls, opts.clipboard_read, opts.notifications, prediction_mode, opts.show_stats, inspect, escape.key)
                                };
                                out.write_all(&decor.undo(&mirror))?;
                                decor.window = Some(window.lines(controls, &attached.host, &attached.peer.to_string(), &label, opts.tmux.is_some()).into_iter().map(Line::from).collect());
                                decor.selected = Some(window.selected);
                                modal = Some(window);
                                listing = None;
                                list_rows.clear();
                                wrote = true;
                            }
                        }
                        Command::Detach => {
                            detach(&mut link, &rx, size, now);
                            finish(&mut out, &mirror, &mut predictor, &mut decor)?;
                            return Ok(if opts.tmux.is_some() { Outcome::Left } else { Outcome::Detached });
                        }
                        Command::Redraw => redraw_wanted = Some(rx.gen),
                        Command::Inspect => {
                            out.prepare_viewport();
                            if let Some(viewport) = &mut out.viewport {
                                let next = !viewport.inspecting();
                                opts.inspect = next;
                                viewport.set_inspecting(next);
                            } else if tty {
                                opts.inspect = true;
                                out.write_all(&decor.undo(&mirror))?;
                                out.flush()?;
                                let mut viewport = Viewport::new_passthrough(size);
                                viewport.feed(&mirror.render(0));
                                viewport.set_inspecting(true);
                                out.viewport = Some(viewport);
                                decor.badge = None;
                            } else {
                                out.write_all(&decor.undo(&mirror))?;
                                decor.window = Some(vec![Line::from("Frame diff inspect"), Line::from("Inspect mode requires a tty.")]);
                                decor.selected = None;
                            }
                            wrote = true;
                        }
                        Command::Help => {
                            list_return = None;
                            out.write_all(&decor.undo(&mirror))?;
                            decor.window = Some(help_lines(escape.key.unwrap_or(DEFAULT_ESCAPE), &attached.host, &label, opts.tmux.is_some()));
                            decor.selected = None;
                            list_rows.clear();
                            wrote = true;
                        }
                        Command::List => {
                            modal = None; list_return = None; list_focus = None; list_rows.clear();
                            out.write_all(&decor.undo(&mirror))?;
                            let mut lines = session_list_lines(&[]);
                            if let Some(lister) = opts.sessions.clone() {
                                listing = Some(request_listing(lister));
                                lines.push("asking every host...".into());
                            } else {
                                lines.push("not available here".into());
                            }
                            decor.window = Some(lines);
                            wrote = true;
                        }
                    }
                    }
                }
                incoming = std::mem::take(&mut escape.deferred);
                }
            }
        }
        if decor.window.is_none() { upload = None; }
        if let Some(Upload::Sending(receive)) = &upload {
            if let Ok(result) = receive.try_recv() {
                upload = None;
                out.write_all(&decor.undo(&mirror))?;
                decor.window = match result {
                    Ok(path) if tx.pending() + path.len() <= INPUT_BACKLOG => {
                        tx.push(path.as_bytes());
                        wake.active(now);
                        escape.typed += path.len();
                        None
                    }
                    Ok(path) => Some(vec![Line::from("Upload complete"), Line::from(format!("Input queue full · {path}"))]),
                    Err(message) => Some(vec![Line::from("Upload failed"), Line::from(crate::cli::printable(&message))]),
                };
                wrote = true;
            }
        }
        if let Some(answer) = renaming.as_ref().and_then(|receive| receive.try_recv().ok()) {
            renaming = None;
            let (target, result) = answer;
            out.write_all(&decor.undo(&mirror))?;
            match result {
                Ok(name) => {
                    let updated_target = match &target {
                        Target::Tmux(host, _) => Target::Tmux(host.clone(), name.clone()),
                        other => other.clone(),
                    };
                    if target == here {
                        label = name.clone();
                        if let Target::Tmux(host, _) = &here { here = Target::Tmux(host.clone(), name.clone()); opts.tmux = Some(name.clone()); }
                        if let Some(controls) = &opts.controls { *controls.label.lock().unwrap() = name; }
                    }
                    for row in &mut list_rows {
                        if row.target.as_ref() == Some(&target) { row.target = Some(updated_target.clone()); }
                    }
                    if let Some(window) = &mut modal { window.retarget(&target, &updated_target); }
                    let origin_open = modal.is_some() && modal_serial == rename_serial;
                    if origin_open && list_return.is_some() {
                        decor.selected = list_return.take();
                        modal = None;
                        decor.window = Some(session_list_lines(&list_rows));
                    } else if origin_open {
                        modal = None; decor.window = None; decor.selected = None; list_rows.clear();
                    }
                    // Refresh the backing list even behind a newer editor.
                    // Serial checks control the visible dialog, not its data.
                    if !list_rows.is_empty() || listing.is_some() || list_return.is_some() {
                        let focus = list_return.or(decor.selected)
                            .and_then(|line| list_rows.get(line.wrapping_sub(2)))
                            .and_then(|row| row.target.clone()).unwrap_or(updated_target);
                        if let Some(lister) = opts.sessions.clone() {
                            listing = Some(request_listing(lister));
                            list_focus = Some(focus);
                        }
                    }
                }
                Err(err) => if let Some(window) = modal.as_mut().filter(|_| modal_serial == rename_serial) {
                    window.busy = false; window.status = err;
                    if let Some(controls) = &opts.controls { decor.window = Some(window.lines(controls, &attached.host, &attached.peer.to_string(), &label, opts.tmux.is_some()).into_iter().map(Line::from).collect()); }
                }
            }
            wrote = true;
        }
        if let Some(receive) = &listing {
            let answer = match receive.try_recv() {
                Ok(found) => Some(found),
                Err(std::sync::mpsc::TryRecvError::Empty) => None,
                Err(std::sync::mpsc::TryRecvError::Disconnected) => Some(vec![ListRow {
                    text: Line::styled("could not list sessions", ratatui::style::Style::new().fg(ratatui::style::Color::Red)),
                    target: None,
                }]),
            };
            if let Some(found) = answer {
                listing = None;
                out.write_all(&decor.undo(&mirror))?;
                let lines = session_list_lines(&found);
                // A rename keeps focus on that row, even when sorting moved it.
                let focus = list_focus.take().unwrap_or_else(|| here.clone());
                let start = found
                    .iter()
                    .position(|row| row.target.as_ref() == Some(&focus))
                    .or_else(|| found.iter().position(|row| row.target.is_some()));
                let selected = start.map(|index| index + 2);
                list_rows = found;
                if modal.is_none() {
                    decor.selected = selected;
                    decor.window = Some(lines);
                } else if list_return.is_some() {
                    list_return = Some(selected.unwrap_or(2));
                }
                wrote = true;
            }
        }
        // The start of a sequence nothing completed is typed text after all.
        let mut late = Vec::new();
        let was_armed = escape.held.is_some();
        escape.expire(Instant::now(), &mut late);
        if was_armed && escape.held.is_none() && decor.armed {
            decor.armed = false;
            repaint = true;
        }
        if let (Some(window), Some(controls)) = (modal.as_mut().filter(|window| window.capturing() && late == b"\x1b"), opts.controls.as_ref()) {
            // Esc while a key is being captured cancels the capture only.
            out.write_all(&decor.undo(&mirror))?;
            window.handle(WindowKey::Close, controls, &here, &label);
            decor.window = Some(window.lines(controls, &attached.host, &attached.peer.to_string(), &label, opts.tmux.is_some()).into_iter().map(Line::from).collect());
            wrote = true;
            late.clear();
        } else if decor.window.is_some() && late == b"\x1b" {
            upload = None;
            out.write_all(&decor.undo(&mirror))?;
            modal = None;
            if let Some(line) = list_return.take() {
                decor.window = Some(session_list_lines(&list_rows));
                decor.selected = Some(line);
            } else {
                decor.window = None; decor.selected = None; listing = None; list_rows.clear(); list_focus = None;
            }
            wrote = true;
            late.clear();
        }
        if session_gone && late == b"\x1b" {
            finish(&mut out, &mirror, &mut predictor, &mut decor)?;
            return Ok(Outcome::Kicked(SESSION_GONE_REASON.to_string()));
        }
        if decor.window.is_some() || session_gone { late.clear(); }
        if !late.is_empty() && tx.pending() + late.len() <= INPUT_BACKLOG {
            let start = tx.end();
            tx.push(&late);
            predictor.typed(&late, start, &mirror, Instant::now());
            repaint = true;
        }

        let now = Instant::now();
        if !session_gone {
        if link.owed.is_some_and(|(since, bytes)| bytes >= ACK_BYTES || now.duration_since(since) >= ACK_DELAY) {
            force_send = true;
        }
        // Any packet heard, stream or forwarding, ends the notice.
        if decor.alert.is_some() && local_ground && now.duration_since(last_heard) < wake.scaled(SHOW_SILENCE, now) {
            out.write_all(&decor.undo(&mirror))?;
            decor.alert = None;
            wrote = true;
            repaint = true;
        }
        // A repaint request rides on every packet until the new generation
        // it asks for arrives, so a lost datagram does not lose it.
        if redraw_wanted.is_some_and(|gen| gen != rx.gen) {
            redraw_wanted = None;
        }
        if redraw_wanted.is_some() {
            flags |= FLAG_REDRAW;
        }
        if let Some(viewport) = &out.viewport {
            if viewport.server_scroll() {
                link.scroll = Some(viewport.request);
                if link.scroll_at().is_some_and(|at| now >= at) { force_send = true; }
            }
        }
        let mut sent = false;
        while let Some((offset, data)) = tx.next_chunk(now) {
            let stream = client_stream(&rx, size, flags, offset, &data);
            link.send(&stream, now);
            flags = 0;
            sent = true;
        }
        if !sent && (force_send || flags != 0 || now.duration_since(link.last_sent) >= wake.heartbeat(now)) {
            // Repeating an ack the server has is no loss signal: say so.
            let repeat = if link.acked == (rx.gen, rx.next) { proto::FLAG_REPEAT } else { 0 };
            let stream = client_stream(&rx, size, flags | repeat, tx.end(), &[]);
            link.send(&stream, now);
            flags = 0;
        }
        force_send = false;
        if !forwarder.is_empty() {
            forwarder.mark_ready(&fds);
            forwarder.service(now);
            for payload in forwarder.outgoing(now) {
                let bytes = proto::seal(&link.key, Dir::ToServer, KIND_CHANNEL, link.attach, &payload);
                link.send_packet(&bytes);
            }
        }

        if let Some((code, gen, end)) = exit {
            if rx.gen == gen && rx.next >= end {
                detach(&mut link, &rx, size, now);
                finish(&mut out, &mirror, &mut predictor, &mut decor)?;
                return Ok(Outcome::Exited(code));
            }
        }

        // While the notice is up the session is not idle: its silences
        // keep their active lengths (the notice is not taken down by the
        // longer idle ones).
        if decor.alert.is_some() {
            wake.active(now);
        }
        let silence = wake.silence(last_heard, now);
        // Nothing heard for a while: the screen dims and a notice in the
        // middle says so, updated every second, until the server answers.
        if tty && silence >= wake.scaled(SHOW_SILENCE, now) && local_ground
            && (decor.alert.is_none() || now.duration_since(alert_drawn) >= Duration::from_secs(1)) {
                let mut lines = vec![
                    "[ Session disconnected ]".to_string(),
                    String::new(),
                    format!("Last contact {} ago; reconnecting.", human(now.duration_since(last_heard))),
                ];
                lines.push("Keys typed now are sent once it is back.".to_string());
                if let Some(key) = opts.escape {
                    let at = if key < 0x20 { "" } else { " at the start of a line" };
                    lines.push(format!("{}.{at} detaches.", escape_name(key)));
                }
                if decor.alert.is_some() && !decor.drawn.is_empty() {
                    out.write_all(&decor.update_notice(&mirror, lines))?;
                } else {
                    // Guesses are not shown over the dimmed screen.
                    out.write_all(&predictor.undo(&mirror))?;
                    out.write_all(&decor.undo(&mirror))?;
                    decor.alert = Some(lines);
                }
                alert_drawn = now;
                wrote = true;
            }
        let stats_ping = tty && opts.show_stats && now.duration_since(last_ping) >= HEARTBEAT;
        let stale_ping = silence >= wake.scaled(PING_SILENCE, now) && now.duration_since(last_ping) >= PING_SILENCE;
        if (stats_ping || stale_ping) && ping.is_none_or(|(_, at)| now.duration_since(at) >= PING_SILENCE) {
            // Only the token key is sure to work with a restarted server.
            let payload = proto::Writer::new().u64(crate::server::now_ms()).u64(link.attach).finish();
            let bytes = proto::seal(&attached.token_key, Dir::ToServer, KIND_PING, attached.token_key.id(), &payload);
            ping = bytes[13..proto::HEADER_LEN].try_into().ok().map(|nonce| (nonce, now));
            link.send_packet(&bytes);
            last_ping = now;
        }
        let hop = if link.wire.is_tcp() { TCP_HOP } else { PORT_HOP };
        if silence >= wake.scaled(hop, now) && now.duration_since(last_hop) >= hop {
            if link.wire.is_tcp() {
                link.wire.reset(now);
            } else if let Ok(wire) = mux.rebind_for(&attached.host, attached.peer).and_then(|sock| Wire::udp(sock, attached.peer)) {
                link.wire = wire;
            }
            last_hop = now;
            tx.rewind();
            forwarder.rewind();
        }
        }
        if tty {
            if opts.show_stats { stats.sample(now, out.frames, link.traffic); }
            let badge = stats.badge(&label, host, opts.show_stats);
            if let Some(viewport) = &mut out.viewport {
                let alert = decor.alert.is_some();
                if alert { viewport.live(); }
                if viewport.badge != badge || viewport.armed != decor.armed || viewport.alert_active != alert {
                    if viewport.badge != badge {
                        viewport.badge = badge.to_string();
                    }
                    viewport.armed = decor.armed;
                    viewport.alert_active = alert;
                    viewport.dirty = true;
                }
            } else if decor.badge.as_deref() != Some(badge) && local_ground {
                out.write_all(&decor.undo(&mirror))?;
                decor.badge = Some(badge.to_string());
            }
        }
        predictor.reconcile(&mirror, tx.acked(), tx.srtt(), now);
        // What rsh draws over the screen is put back only when a token is
        // there: in between, the program's output would only cover it again.
        // (While the rest of a frame is awaited it joins that write.)
        let frame = out.ready(now);
        if frame && local_ground && decor.drawn.is_empty() {
            let bytes = decor.draw(&mirror);
            if !bytes.is_empty() {
                out.write_all(&bytes)?;
                // Drawing ends at the program's cursor; guesses go back on top.
                repaint = true;
                wrote = true;
            }
        }
        if frame && local_ground && decor.alert.is_none() && (repaint || predictor.needs_redraw(tx.srtt(), now)) {
            out.write_all(&predictor.undo(&mirror))?;
            out.write_all(&predictor.draw(&mirror, tx.srtt(), now))?;
            repaint = false;
            wrote = true;
        }
        let _ = wrote;
        // A frame the program left open is kept open for a while, as a
        // terminal would; past that rsh ends it (a program killed mid-frame
        // must not hold every later update back).
        if !session_gone && mirror.synchronized() {
            let since = *sync_since.get_or_insert(now);
            out.hold = now.duration_since(since) < SYNC_HOLD;
        } else {
            sync_since = None;
            out.hold = false;
        }
        out.ground = local_ground;
        out.behind = behind;
        out.updates = updates;
        out.flush_paced(now)?;
        if let Some(eof) = stdin_eof {
            let quiet = now.duration_since(script_activity.max(eof)) >= SCRIPT_IDLE;
            if (tx.pending() == 0 && !behind && quiet) || now.duration_since(eof) >= SCRIPT_LIMIT {
                detach(&mut link, &rx, size, now);
                return Ok(Outcome::Detached);
            }
        }
    }
}

fn client_stream<'a>(rx: &Receiver, size: (u16, u16), flags: u8, offset: u64, data: &'a [u8]) -> ClientStream<'a> {
    ClientStream { scroll: None,
        flags,
        cols: size.0,
        rows: size.1,
        out_gen: rx.gen,
        out_ack: rx.next,
        in_offset: offset,
        feedback: &[],
        data,
    }
}

fn detach(link: &mut Link, rx: &Receiver, size: (u16, u16), now: Instant) {
    let stream = client_stream(rx, size, FLAG_DETACH, 0, &[]);
    for _ in 0..3 {
        link.send(&stream, now);
    }
}

/// Whether the session is idle (no key typed, no output for `IDLE_AFTER`):
/// then the keepalive is `IDLE_HEARTBEAT`, and silences count as many times
/// longer. Waking (a key, output) counts silence from then: the last reply
/// heard while idle may be seconds old, which is no silence yet.
struct Wakeful {
    active: Instant,
    woke: Instant,
}

impl Wakeful {
    fn new(now: Instant) -> Self {
        Wakeful { active: now, woke: now }
    }

    fn idle(&self, now: Instant) -> bool {
        now.duration_since(self.active) >= IDLE_AFTER
    }

    fn active(&mut self, now: Instant) {
        if self.idle(now) {
            self.woke = now;
        }
        self.active = now;
    }

    fn heartbeat(&self, now: Instant) -> Duration {
        if self.idle(now) { IDLE_HEARTBEAT } else { HEARTBEAT }
    }

    /// `limit` as long as it is while active, or idle.
    fn scaled(&self, limit: Duration, now: Instant) -> Duration {
        if self.idle(now) { limit * (IDLE_HEARTBEAT.as_millis() / HEARTBEAT.as_millis()) as u32 } else { limit }
    }

    fn silence(&self, heard: Instant, now: Instant) -> Duration {
        now.duration_since(heard.max(self.woke))
    }
}

/// Gathered output written without waiting for the frame.
const PACED_MAX: usize = 64 * 1024;

/// Output to the terminal. Writes are paced by a token bucket with a burst
/// of 2, refilled a little faster than the output's frames come (from
/// about 120 a second down to 33), so frames go out as they come (jitter
/// does not make them wait); output that comes without steps (a flood)
/// keeps the rate it had, 33 a second after a pause. Output the server has sent
/// more of waits for the rest (at most `CATCH_UP`), so a frame split over
/// datagrams is one write. Each write is one synchronized
/// update (`?2026h` … `?2026l`): what rsh takes off the screen and puts
/// back (header, guesses) around the program's output shows as one
/// picture. The program's own synchronized updates are folded into these;
/// one it has not ended yet stays open past the write.
struct Paced<'a> {
    inner: &'a mut dyn Write,
    viewport: Option<Viewport>,
    /// Pending bytes already parsed for a local input event, without an
    /// intermediate physical repaint of the live screen before scrolling.
    viewport_fed: usize,
    view_status: Option<(u32, u64, proto::ScrollStatus)>,
    view_received: (u32, u64),
    /// The advertised end when the first bytes of this pending view arrived.
    /// Following newer advertisements can hold an already complete frame
    /// back for the whole repaint timeout during continuous output.
    frame_end: Option<u64>,
    painted: Instant,
    pending: Vec<u8>,
    tokens: f64,
    filled: Instant,
    /// The program is inside a synchronized update of its own.
    pub hold: bool,
    /// A synchronized update has reached the tty without its closing mark.
    sync_open: Option<Instant>,
    /// Ground state of bytes actually written, which may trail `pending`.
    written_ground: bool,
    /// The bytes end where no sequence is half done; a write that does not
    /// (a long image or clipboard string cut by `HOLD_LIMIT`) goes out as
    /// it is, for marks inside it would end the string.
    pub ground: bool,
    /// A terminal, not a pipe or file: only then are writes wrapped.
    terminal: bool,
    /// The last write's buffer, kept for the next.
    update: Vec<u8>,
    /// The server has sent more than has arrived (`end_offset`): the rest of
    /// what is gathered, e.g. a frame split over datagrams, is on its way.
    pub behind: bool,
    /// When the gathered output started.
    since: Option<Instant>,
    /// How often a token comes (see `MIN_REFILL`).
    every: Duration,
    /// When output last came after a step (not within a frame).
    arrived: Option<Instant>,
    /// What is gathered clears the screen (a repaint).
    clears: bool,
    /// The server sends screen updates (`FLAG_UPDATES`): each goes out whole.
    pub updates: bool,
    /// Only flushes carrying remote program output count toward header FPS.
    remote_pending: bool,
    frames: u64,
}

const BURST: f64 = 2.0;
/// Tokens come a little faster than 30 a second: with 30 fps output, a token
/// spent on anything else (the header, guesses) would otherwise never be
/// made up, and every frame would wait for the next token from then on.
/// Output that comes in steps faster than that (a program drawing at 60
/// fps) brings them down to 0.9 of its step, to `MIN_REFILL` at most.
const REFILL: Duration = Duration::from_millis(30);
const MIN_REFILL: Duration = Duration::from_millis(8);
/// Output this far apart is a new step (a frame), not more of one.
const STEP: Duration = Duration::from_millis(4);
/// How long gathered output waits for the rest the server has sent, so a
/// frame goes out whole and costs one write, not two.
const CATCH_UP: Duration = Duration::from_millis(10);
/// The longest a repaint waits for its rest (see `Paced::catch_up`).
const REPAINT_WAIT: Duration = Duration::from_millis(300);
/// The longest rsh keeps a program's synchronized update open.
const SYNC_HOLD: Duration = Duration::from_millis(150);

impl<'a> Paced<'a> {
    fn new(inner: &'a mut dyn Write, terminal: bool) -> Self {
        let now = Instant::now();
        Paced { inner, viewport: None, viewport_fed: 0, view_status: None, view_received: (0, 0), frame_end: None, painted: now.checked_sub(MIN_REFILL).unwrap_or(now), pending: Vec::new(), tokens: BURST, filled: now, hold: false, sync_open: None, written_ground: true, ground: true, terminal, update: Vec::new(), behind: false, since: None, every: REFILL, arrived: None, clears: false, updates: false, remote_pending: false, frames: 0 }
    }

    fn receive_view(&mut self, generation: u32, next: u64, stream: &ServerStream<'_>) {
        if self.view_received.0 != generation {
            self.frame_end = None;
        }
        self.view_received = (generation, next);
        if self.viewport.is_some() && self.remote_pending && stream.out_gen == generation {
            let end = self.frame_end.get_or_insert(stream.end_offset);
            if next > *end {
                // Bytes from the next view have already entered the model.
                // Give that view time to finish before painting it.
                *end = stream.end_offset.max(next);
            }
        }
    }

    fn queue_view_status(&mut self, generation: u32, end: u64, status: proto::ScrollStatus) {
        if let Some((gen, first, previous)) = &mut self.view_status {
            if *gen == generation && *previous == status {
                *first = (*first).min(end);
                return;
            }
        }
        self.view_status = Some((generation, end, status));
    }

    fn prepare_viewport(&mut self) {
        if let Some(viewport) = &mut self.viewport {
            if self.viewport_fed < self.pending.len() {
                viewport.feed(&self.pending[self.viewport_fed..]);
            }
            self.viewport_fed = self.pending.len();
            if let Some((generation, end, status)) = self.view_status {
                if self.view_received.0 == generation && self.view_received.1 >= end {
                    viewport.status(status);
                    self.view_status = None;
                }
            }
        }
    }

    fn refill(&mut self, now: Instant) {
        let rate = 1.0 / self.every.as_secs_f64();
        self.tokens = (self.tokens + now.duration_since(self.filled).as_secs_f64() * rate).min(BURST);
        self.filled = now;
    }

    /// Waiting a moment for the rest of what the server sent.
    fn catching_up(&self, now: Instant) -> bool {
        self.waiting_for_frame() && (self.pending.len() < PACED_MAX || self.clears || self.updates) && self.since.is_some_and(|since| now.duration_since(since) < self.catch_up())
    }

    fn waiting_for_frame(&self) -> bool {
        self.frame_end.map_or(self.behind, |end| self.view_received.1 < end)
    }

    /// How long gathered output waits for the rest the server sent: a
    /// repaint (it clears the screen) or a screen update longer, as shown
    /// in part it flashes or tears (a frame waits for a resend instead).
    fn catch_up(&self) -> Duration {
        if self.clears || self.updates {
            REPAINT_WAIT
        } else {
            CATCH_UP
        }
    }

    fn scrolling(&self, now: Instant) -> bool {
        self.viewport.as_ref().is_some_and(|v| v.interactive || v.scroll_until.is_some_and(|until| now < until))
    }

    /// Writes what is gathered when a write is allowed.
    fn flush_paced(&mut self, now: Instant) -> io::Result<()> {
        self.refill(now);
        // Scroll responses use the fast frame cadence in either direction.
        // Bound physical writes even under a continuous wheel flood, and
        // wait for the whole server frame before showing its difference.
        if self.scrolling(now) {
            if now >= self.painted + MIN_REFILL && !self.catching_up(now) {
                return self.write_out(now);
            }
            return Ok(());
        }
        if self.sync_open.is_some_and(|at| now.duration_since(at) >= SYNC_HOLD) {
            self.end_sync()?;
        }
        // A timeout must release a held frame even if no more bytes arrived.
        if self.pending.is_empty() {
            return self.write_out(now);
        }
        // A large heap goes out anyway: one big write would keep the loop
        // from reading datagrams while the terminal takes it.
        if !self.pending.is_empty() && !self.catching_up(now) && (self.tokens >= 1.0 || self.pending.len() >= PACED_MAX) {
            self.tokens = (self.tokens - 1.0).max(0.0);
            self.write_out(now)?;
        }
        Ok(())
    }

    /// A write would go out now, or nothing is waiting.
    fn ready(&mut self, now: Instant) -> bool {
        self.refill(now);
        self.pending.is_empty() || self.tokens >= 1.0 || self.pending.len() >= PACED_MAX
    }

    /// When gathered output may go.
    fn due(&self) -> Option<Instant> {
        if self.scrolling(self.filled) && (!self.pending.is_empty() || self.viewport.as_ref().is_some_and(|v| v.dirty)) {
            let whole = self.since.filter(|_| self.waiting_for_frame()).map(|at| at + self.catch_up());
            let frame = self.painted + MIN_REFILL;
            return Some(whole.map_or(frame, |at| frame.max(at)));
        }
        let token = self.filled + self.every.mul_f64((1.0 - self.tokens).max(0.0));
        let rest = self.since.filter(|_| self.waiting_for_frame()).map(|since| since + self.catch_up());
        let output = (!self.pending.is_empty()).then(|| rest.map_or(token, |rest| rest.max(token)));
        let release = self.sync_open.filter(|_| self.written_ground).map(|at| at + SYNC_HOLD);
        output.into_iter().chain(release).min()
    }

    /// The output's steps set how often a write may go; a frame split over
    /// datagrams (`behind`) is one step, a pause starts over.
    fn arrive(&mut self, now: Instant) {
        if self.behind {
            return;
        }
        if let Some(gap) = self.arrived.map(|at| now.duration_since(at)) {
            if gap >= Duration::from_secs(1) {
                self.every = REFILL;
            } else if gap >= STEP {
                self.every = ((self.every * 3 + gap.mul_f64(0.9)) / 4).clamp(MIN_REFILL, REFILL);
            }
        }
        self.arrived = Some(now);
    }

    fn end_sync(&mut self) -> io::Result<()> {
        if self.sync_open.is_some() && self.written_ground {
            self.inner.write_all(SYNC_END)?;
            self.sync_open = None;
            self.inner.flush()?;
        }
        Ok(())
    }

    fn write_out(&mut self, now: Instant) -> io::Result<()> {
        self.prepare_viewport();
        if self.pending.is_empty() && !self.viewport.as_ref().is_some_and(|viewport| viewport.dirty) {
            if !self.hold { self.end_sync()?; }
            return Ok(());
        }
        if let Some(viewport) = &mut self.viewport {
            let hold = self.hold && !viewport.interactive;
            let mut update = std::mem::take(&mut self.update);
            update.clear();
            update.extend_from_slice(SYNC_BEGIN);
            viewport.draw_into(&mut update);
            if !hold { update.extend_from_slice(SYNC_END); }
            self.inner.write_all(&update)?;
            self.sync_open = if hold { Some(self.sync_open.unwrap_or(now)) } else { None };
            self.update = update;
        } else if self.terminal && self.ground && self.written_ground {
            let mut update = std::mem::take(&mut self.update);
            update.clear();
            // A resize can end the terminal's hold without notifying rsh.
            update.extend_from_slice(SYNC_BEGIN);
            without_sync(&self.pending, &mut update);
            if !self.hold {
                update.extend_from_slice(SYNC_END);
            }
            self.inner.write_all(&update)?;
            self.sync_open = if self.hold { Some(self.sync_open.unwrap_or(now)) } else { None };
            self.update = update;
        } else {
            self.inner.write_all(&self.pending)?;
        }
        self.painted = now;
        self.written_ground = self.viewport.is_some() || self.ground;
        if !self.hold || self.sync_open.is_some_and(|at| now.duration_since(at) >= SYNC_HOLD) {
            self.end_sync()?;
        }
        if self.remote_pending {
            self.frames += 1;
            self.remote_pending = false;
        }
        self.pending.clear();
        self.viewport_fed = 0;
        self.frame_end = None;
        self.since = None;
        self.clears = false;
        self.inner.flush()
    }
}

const SYNC_BEGIN: &[u8] = b"\x1b[?2026h";
const SYNC_END: &[u8] = b"\x1b[?2026l";

/// Appends `bytes` without the program's own synchronized update marks,
/// copying the runs between ESC bytes whole.
fn without_sync(bytes: &[u8], out: &mut Vec<u8>) {
    let mut rest = bytes;
    while let Some(at) = rest.iter().position(|byte| *byte == 0x1b) {
        out.extend_from_slice(&rest[..at]);
        rest = &rest[at..];
        if rest.starts_with(SYNC_BEGIN) || rest.starts_with(SYNC_END) {
            rest = &rest[SYNC_BEGIN.len()..];
        } else {
            out.push(0x1b);
            rest = &rest[1..];
        }
    }
    out.extend_from_slice(rest);
}

impl Write for Paced<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if self.since.is_none() && !buf.is_empty() {
            self.since = Some(Instant::now());
        }
        if !buf.is_empty() {
            self.arrive(Instant::now());
        }
        if buf.windows(4).any(|w| w == b"\x1b[2J") {
            self.clears = true;
        }
        self.pending.extend_from_slice(buf);
        Ok(buf.len())
    }

    /// Writes everything now.
    fn flush(&mut self) -> io::Result<()> {
        self.write_out(Instant::now())?;
        self.inner.flush()
    }
}

impl Drop for Paced<'_> {
    fn drop(&mut self) {
        self.hold = false;
        let _ = self.flush();
        if let Some(viewport) = &mut self.viewport {
            let _ = self.inner.write_all(&viewport.finish());
            let _ = self.inner.flush();
        }
    }
}

/// Hands the tty back: takes off what rsh drew and turns off every mode the
/// remote program left on, so the local shell gets a sane terminal.
fn finish(out: &mut Paced, mirror: &Terminal, predictor: &mut Predictor, decor: &mut Decor) -> io::Result<()> {
    // Nothing stays held when the terminal is handed back.
    out.hold = false;
    // CAN ends any sequence the tty might still be inside; it is ignored otherwise.
    out.write_all(b"\x18")?;
    out.write_all(&decor.undo(mirror))?;
    out.write_all(&predictor.undo(mirror))?;
    out.write_all(&mirror.reset_sequence())?;
    out.flush()
}

/// Drops requests that make the local terminal type its own data back to
/// the remote program: window/icon title reports (CSI 20 t, 21 t) and,
/// unless `clipboard_read`, OSC 52 clipboard reads (which hand the local
/// clipboard to the host). Handles 7-bit ESC, 8-bit C1 (raw and UTF-8),
/// leading zeros (`052`, `020`), and CAN/SUB/nested-ESC aborts without
/// corrupting valid multibyte UTF-8. Everything else passes unchanged.
pub fn strip_queries(bytes: &[u8], clipboard_read: bool) -> std::borrow::Cow<'_, [u8]> {
    strip_queries_inner(bytes, clipboard_read, true, false)
}

/// Like [`strip_queries`], plus drops desktop notification OSCs when
/// `notifications` is `false` (preserving `OSC 9;4` progress bar and `OSC 9;9` CWD).
pub fn filter_output(bytes: &[u8], clipboard_read: bool, notifications: bool) -> std::borrow::Cow<'_, [u8]> {
    strip_queries_inner(bytes, clipboard_read, notifications, false)
}

fn filter_output_clamped(bytes: &[u8], clipboard_read: bool, notifications: bool) -> std::borrow::Cow<'_, [u8]> {
    strip_queries_inner(bytes, clipboard_read, notifications, true)
}

#[cfg(test)]
fn strip_queries_clamped(bytes: &[u8], clipboard_read: bool) -> std::borrow::Cow<'_, [u8]> {
    filter_output_clamped(bytes, clipboard_read, true)
}

fn is_osc52_read(body: &[u8]) -> bool {
    let Some(first_semi) = body.iter().position(|&b| b == b';') else {
        return false;
    };
    let cmd = &body[..first_semi];
    if cmd.is_empty() || !cmd.iter().all(|b| b.is_ascii_digit()) {
        return false;
    }
    let trimmed = cmd.iter().position(|&b| b != b'0').map_or(&b"0"[..], |p| &cmd[p..]);
    if trimmed != b"52" {
        return false;
    }
    let rest = &body[first_semi + 1..];
    let Some(second_semi) = rest.iter().position(|&b| b == b';') else {
        return false;
    };
    let data = &rest[second_semi + 1..];
    data.split(|&b| b == b';').next() == Some(b"?")
}

fn is_osc52_prefix_dangerous(body: &[u8]) -> bool {
    let cmd = match body.iter().position(|&b| b == b';') {
        Some(p) => &body[..p],
        None => body,
    };
    if cmd.is_empty() || !cmd.iter().all(|b| b.is_ascii_digit()) {
        return false;
    }
    let trimmed = cmd.iter().position(|&b| b != b'0').map_or(&b"0"[..], |p| &cmd[p..]);
    let Some(first_semi) = body.iter().position(|&b| b == b';') else {
        // Without a semicolon yet, leading zeros ("000...") or "0005" can still
        // continue into "52;c;?" in the next chunk once HOLD_LIMIT flushes.
        return trimmed == b"0" || trimmed == b"5" || trimmed == b"52";
    };
    if trimmed != b"52" {
        return false;
    }
    // If the data payload has already started with non-'?' base64, it is a write, not a read.
    let rest = &body[first_semi + 1..];
    match rest.iter().position(|&b| b == b';') {
        None => true,
        Some(second_semi) => {
            let data = &rest[second_semi + 1..];
            data.is_empty() || data.split(|&b| b == b';').next() == Some(b"?")
        }
    }
}

fn valid_utf8_len(bytes: &[u8]) -> Option<usize> {
    let b0 = *bytes.first()?;
    let len = match b0 {
        0xC2..=0xDF => 2,
        0xE0..=0xEF => 3,
        0xF0..=0xF4 => 4,
        _ => return None,
    };
    let slice = bytes.get(..len)?;
    std::str::from_utf8(slice).ok().map(|_| len)
}

fn strip_queries_inner(
    bytes: &[u8],
    clipboard_read: bool,
    notifications: bool,
    cancel_unterminated: bool,
) -> std::borrow::Cow<'_, [u8]> {
    let mut out: Option<Vec<u8>> = None;
    let mut copied = 0;
    let mut i = 0;
    while i < bytes.len() {
        // Identify 7-bit ESC, UTF-8 C1 (U+009B/U+009D), or raw 8-bit C1 (0x9B/0x9D)
        // while stepping atomically over valid multibyte UTF-8 characters.
        let (is_osc, body_start) = match bytes[i] {
            0x1b => match bytes.get(i + 1) {
                Some(&b']') => (true, i + 2),
                Some(&b'[') => (false, i + 2),
                Some(_) => {
                    // Step by 1 so nested ESC (`\x1b\x1b]52...`) or ESC + C1 (`\x1b\x9d...`)
                    // is still parsed as a fresh introducer.
                    i += 1;
                    continue;
                }
                None => break,
            },
            0xC2 if matches!(bytes.get(i + 1), Some(0x9b | 0x9d)) => (bytes[i + 1] == 0x9d, i + 2),
            0xC2..=0xF4 => {
                i += valid_utf8_len(&bytes[i..]).unwrap_or(1);
                continue;
            }
            0x9d => (true, i + 1),
            0x9b => (false, i + 1),
            _ => {
                i += 1;
                continue;
            }
        };

        if is_osc {
            let mut j = body_start;
            let mut term = None;
            let mut aborted_at = None;
            while j < bytes.len() {
                match bytes[j] {
                    0x07 => {
                        term = Some((j, j + 1));
                        break;
                    }
                    0x1b if bytes.get(j + 1) == Some(&b'\\') => {
                        term = Some((j, j + 2));
                        break;
                    }
                    0x1b => {
                        // Nested ESC aborts this OSC and starts a new sequence at j.
                        aborted_at = Some(j);
                        break;
                    }
                    0x18 | 0x1a => {
                        // CAN/SUB aborts this OSC cleanly.
                        aborted_at = Some(j + 1);
                        break;
                    }
                    0xC2 if bytes.get(j + 1) == Some(&0x9c) => {
                        term = Some((j, j + 2));
                        break;
                    }
                    0xC2 if matches!(bytes.get(j + 1), Some(0x9b | 0x9d)) => {
                        // UTF-8 C1 CSI/OSC aborts this OSC and starts a new sequence at j.
                        aborted_at = Some(j);
                        break;
                    }
                    0xC2..=0xF4 => {
                        j += valid_utf8_len(&bytes[j..]).unwrap_or(1);
                    }
                    0x9c => {
                        term = Some((j, j + 1));
                        break;
                    }
                    0x9b | 0x9d => {
                        // 8-bit C1 CSI/OSC aborts this OSC and starts a new sequence at j.
                        aborted_at = Some(j);
                        break;
                    }
                    _ => j += 1,
                }
            }
            if let Some(next_i) = aborted_at {
                i = next_i;
                continue;
            }
            let Some((body_end, end)) = term else {
                let prefix = &bytes[body_start..];
                if cancel_unterminated
                    && ((!clipboard_read && is_osc52_prefix_dangerous(prefix))
                        || (!notifications
                            && crate::terminal_ext::is_notification_osc_prefix_dangerous(prefix)))
                {
                    let buf = out.get_or_insert_with(Vec::new);
                    buf.extend_from_slice(&bytes[copied..i]);
                    buf.push(0x18);
                    copied = bytes.len();
                }
                break;
            };
            let body = &bytes[body_start..body_end];
            if (!clipboard_read && is_osc52_read(body))
                || (!notifications && crate::terminal_ext::is_notification_osc(body))
            {
                let buf = out.get_or_insert_with(Vec::new);
                buf.extend_from_slice(&bytes[copied..i]);
                copied = end;
            }
            i = end;
        } else {
            // CSI: parameter bytes 0x30..=0x3f, intermediate bytes 0x20..=0x2f, final 0x40..=0x7e.
            // VT500/VTE terminals execute C0 controls (except CAN/SUB/ESC) inside CSI without leaving CSI state.
            // Parse the first parameter incrementally in O(1) memory so arbitrarily many leading zeros
            // (e.g. `\x1b[000...20t`) cannot bypass the title-report filter.
            let mut j = body_start;
            let mut has_private = false;
            let mut in_first = true;
            let mut saw_digit = false;
            let mut first_invalid = false;
            let mut first_val: u16 = 0;
            let mut in_inter = false;
            let mut aborted_at = None;
            let mut final_at = None;
            while j < bytes.len() {
                let b = bytes[j];
                if (0x30..=0x3f).contains(&b) {
                    if in_inter {
                        aborted_at = Some(j + 1);
                        break;
                    }
                    if (0x3c..=0x3f).contains(&b) {
                        has_private = true;
                    } else if in_first {
                        if b == b';' {
                            in_first = false;
                        } else if b.is_ascii_digit() {
                            saw_digit = true;
                            first_val = first_val.saturating_mul(10).saturating_add(u16::from(b - b'0')).min(255);
                        } else {
                            first_invalid = true;
                        }
                    }
                    j += 1;
                } else if (0x20..=0x2f).contains(&b) {
                    in_inter = true;
                    j += 1;
                } else if (0x40..=0x7e).contains(&b) {
                    final_at = Some((b, j + 1));
                    break;
                } else if b == 0x1b || b == 0x9b || b == 0x9d
                    || (b == 0xC2 && matches!(bytes.get(j + 1), Some(0x9b | 0x9d)))
                {
                    aborted_at = Some(j);
                    break;
                } else if b == 0x18 || b == 0x1a {
                    aborted_at = Some(j + 1);
                    break;
                } else if b < 0x20 || b == 0x7f {
                    // C0 / DEL executed in-place without leaving CSI state.
                    j += 1;
                } else {
                    aborted_at = Some(j + 1);
                    break;
                }
            }
            if let Some(next_i) = aborted_at {
                i = next_i;
                continue;
            }
            let Some((final_byte, end)) = final_at else {
                if cancel_unterminated {
                    let buf = out.get_or_insert_with(Vec::new);
                    buf.extend_from_slice(&bytes[copied..i]);
                    buf.push(0x18);
                    copied = bytes.len();
                }
                break;
            };
            let is_title_report = final_byte == b't'
                && !in_inter
                && !has_private
                && saw_digit
                && !first_invalid
                && matches!(first_val, 20 | 21);
            if is_title_report {
                let buf = out.get_or_insert_with(Vec::new);
                buf.extend_from_slice(&bytes[copied..i]);
                copied = end;
            }
            i = end;
        }
    }
    match out {
        None => std::borrow::Cow::Borrowed(bytes),
        Some(mut buf) => {
            buf.extend_from_slice(&bytes[copied..]);
            std::borrow::Cow::Owned(buf)
        }
    }
}

/// One-second samples of actual terminal output and encrypted packet bytes
/// (RX + TX, excluding transport headers). Header-only draws do not count.
struct HeaderStats {
    since: Instant,
    frames: u64,
    traffic: u64,
    fps: u64,
    kbps: f64,
    latency: Option<Duration>,
    cached_key: Option<(bool, u64, i64, Option<u128>, String, String)>,
    cached_badge: String,
}

impl HeaderStats {
    fn new(now: Instant, frames: u64, traffic: u64) -> Self {
        Self {
            since: now,
            frames,
            traffic,
            fps: 0,
            kbps: 0.0,
            latency: None,
            cached_key: None,
            cached_badge: String::new(),
        }
    }

    fn sample(&mut self, now: Instant, frames: u64, traffic: u64) {
        let elapsed = now.duration_since(self.since).as_secs_f64();
        if elapsed < 1.0 { return; }
        self.fps = ((frames - self.frames) as f64 / elapsed).round() as u64;
        self.kbps = (traffic - self.traffic) as f64 / elapsed / 1000.0;
        self.frames = frames;
        self.traffic = traffic;
        self.since = now;
    }

    fn badge(&mut self, label: &str, host: &str, enabled: bool) -> &str {
        let kbps_i = self.kbps.round() as i64;
        let lat_ms = self.latency.map(|rtt| rtt.as_millis());
        let hit = self.cached_key.as_ref().is_some_and(|k| {
            k.0 == enabled
                && (!enabled || (k.1 == self.fps && k.2 == kbps_i && k.3 == lat_ms))
                && k.4 == label
                && k.5 == host
        });
        if !hit {
            let prefix = if enabled {
                let latency = lat_ms.map_or_else(|| "--".into(), |ms| ms.to_string());
                format!("[{}fps, {latency}ms, {:.0}KB/s] ", self.fps, self.kbps)
            } else {
                String::new()
            };
            self.cached_badge = format!(" {prefix}{}:{} ", crate::cli::printable(label), crate::cli::printable(host));
            self.cached_key = Some((enabled, self.fps, kbps_i, lat_ms, label.to_string(), host.to_string()));
        }
        &self.cached_badge
    }
}

/// What rsh draws over the program's screen: the host badge at the top
/// right and the `~h`/`~l` window. Like the predictor's guesses it is taken
/// off before output is written and put back after, so the screen under it
/// stays the program's.
struct Decor {
    badge: Option<String>,
    /// The escape key is held: the badge turns orange until the next key.
    armed: bool,
    /// The highlighted line of a window one picks from (index into
    /// `window`, whose line 0 is the title).
    selected: Option<usize>,
    /// First line is the title.
    window: Option<Vec<Line<'static>>>,
    /// The connection notice, drawn over the dimmed screen; first line is
    /// the title.
    alert: Option<Vec<String>>,
    /// Covered spans of the tty: (row, from, to).
    drawn: Vec<(usize, usize, usize)>,
}

impl Decor {
    fn undo(&mut self, mirror: &Terminal) -> Vec<u8> {
        if self.drawn.is_empty() {
            return Vec::new();
        }
        let mut out = Vec::new();
        for (row, from, to) in self.drawn.drain(..) {
            out.extend(mirror.render_span(row, from, to));
        }
        overdraw(mirror, out)
    }

    /// Draws what is due over a screen that has nothing of it. The badge
    /// stays off while the cursor on the top row reaches it and while the
    /// screen is dimmed.
    fn draw(&mut self, mirror: &Terminal) -> Vec<u8> {
        use ratatui::layout::Rect;
        use ratatui::style::{Color, Style};
        use ratatui::widgets::Paragraph;
        let (cols, rows) = mirror.size();
        let mut body = Vec::new();
        if self.alert.is_some() {
            for row in 0..usize::from(rows) {
                body.extend(mirror.render_span_dimmed(row, 0, usize::from(cols)));
                self.drawn.push((row, 0, usize::from(cols)));
            }
            body.extend(self.notice(mirror));
        }
        if let Some(badge) = &self.badge {
            // White on dark blue (256-color 18); dark orange (130) while the
            // escape key waits. Dark, so white reads well on any palette.
            let width = text_width(badge) as u16;
            let from = cols.saturating_sub(width);
            // Off only while the cursor on the top row reaches it, where it
            // would cover what is being typed.
            let (row, col) = mirror.cursor();
            let in_the_way = row == 0 && col + 2 >= usize::from(from);
            if self.alert.is_none() && !in_the_way && cols >= width + 20 {
                let mut from = from;
                let mut label = badge.clone();
                if mirror.cell(0, usize::from(from)).is_some_and(|cell| cell.is_spacer()) {
                    from -= 1;
                    label.insert(0, ' ');
                }
                let area = Rect::new(from, 0, cols - from, 1);
                let background = if self.armed { Color::Indexed(130) } else { Color::Indexed(18) };
                body.extend(widget_bytes(area, Paragraph::new(label).style(Style::new().fg(Color::White).bg(background).bold())));
                self.drawn.push((0, usize::from(from), usize::from(cols)));
            }
        }
        body.extend(self.window_bytes(mirror));
        if body.is_empty() {
            return Vec::new();
        }
        let mut out = b"\x1b(B\x0f".to_vec();
        out.extend(body);
        overdraw(mirror, out)
    }

    /// The `~h`/`~l` window, if open. Over the dimmed screen its rows are
    /// already among the covered ones.
    fn window_bytes(&mut self, mirror: &Terminal) -> Vec<u8> {
        use ratatui::layout::Rect;
        use ratatui::style::{Color, Style, Stylize};
        use ratatui::text::Line;
        use ratatui::widgets::{Block, BorderType, Padding, Paragraph};
        let (cols, rows) = mirror.size();
        let mut body = Vec::new();
        if let Some(lines) = self.window.as_ref().filter(|lines| !lines.is_empty()) {
            let (title, text) = (&lines[0], &lines[1..]);
            let widest = text.iter().chain([title]).map(Line::width).max().unwrap_or(0) as u16;
            let width = (widest.clamp(24, 76) + 4).min(cols);
            let room = usize::from(rows.saturating_sub(4));
            // Scrolled so the highlighted line is shown.
            let selected = self.selected.map(|line| line.saturating_sub(1));
            let first = selected.map_or(0, |line| (line + 1).saturating_sub(room));
            let mut shown: Vec<Line> = text
                .iter()
                .enumerate()
                .skip(first)
                .take(room)
                .map(|(index, line)| {
                    let pad = usize::from(width.saturating_sub(4)).saturating_sub(line.width());
                    let mut line = line.clone();
                    line.spans.push(Span::raw(" ".repeat(pad)));
                    if Some(index) == selected {
                        line.fg(Color::White).bg(Color::Indexed(236)).bold()
                    } else {
                        line
                    }
                })
                .collect();
            if text.len() > first + room && room > 0 && selected.is_none() {
                shown.pop();
                shown.push(Line::from(format!("... {} more", text.len() - room + 1)));
            }
            let hint = if self.selected.is_some() { "  arrows / Enter; Esc closes" } else { "  Esc closes" };
            let height = shown.len() as u16 + 2;
            if width >= 12 && height <= rows && !shown.is_empty() {
                let area = Rect::new((cols - width) / 2, (rows - height) / 2, width, height);
                // A colored outline on the default background.
                let mut title = title.clone();
                title.spans.insert(0, Span::raw(" "));
                title.spans.push(Span::raw(" "));
                let block = Block::bordered()
                    .border_type(BorderType::Rounded)
                    .border_style(Style::new().fg(Color::Blue))
                    .padding(Padding::horizontal(1))
                    .title(title.bold())
                    .title_bottom(Line::from(format!("{hint} ")).dim());
                body.extend(widget_bytes(area, Paragraph::new(shown).block(block)));
                if self.alert.is_none() {
                    for row in area.top()..area.bottom() {
                        self.drawn.push((usize::from(row), usize::from(area.left()), usize::from(area.right())));
                    }
                }
            } else {
                // Too small a terminal: drop the window, so the next key is
                // not swallowed by a window nobody sees.
                self.window = None;
                self.selected = None;
            }
        }
        body
    }

    /// The connection notice alone, at a fixed size in the middle, so a new
    /// text can replace the old without touching the dimmed screen.
    fn notice(&self, mirror: &Terminal) -> Vec<u8> {
        use ratatui::layout::Rect;
        use ratatui::style::{Color, Style, Stylize};
        use ratatui::text::Line;
        use ratatui::widgets::{Block, BorderType, Paragraph};
        let Some(lines) = &self.alert else {
            return Vec::new();
        };
        let (cols, rows) = mirror.size();
        let (width, height) = (cols.min(60), (lines.len() as u16 + 2).min(rows));
        let area = Rect::new((cols - width) / 2, (rows - height) / 2, width, height);
        let shown: Vec<Line> = lines
            .iter()
            .enumerate()
            .map(|(index, line)| {
                let line = Line::from(line.as_str()).centered();
                if index == 0 {
                    line.bold()
                } else {
                    line
                }
            })
            .collect();
        let block = Block::bordered().border_type(BorderType::Rounded).border_style(Style::new().fg(Color::Red));
        widget_bytes(area, Paragraph::new(shown).block(block))
    }

    /// A new text for a notice already on screen.
    fn update_notice(&mut self, mirror: &Terminal, lines: Vec<String>) -> Vec<u8> {
        self.alert = Some(lines);
        let mut out = b"\x1b(B\x0f".to_vec();
        out.extend(self.notice(mirror));
        // A window open over the notice stays on top.
        out.extend(self.window_bytes(mirror));
        overdraw(mirror, out)
    }

}

/// The bytes that draw one widget in `area`, from ratatui's own crossterm
/// backend. Every cell is drawn, blank ones too, so nothing of the screen
/// shows through: the diff is against a buffer no cell can equal.
fn widget_bytes(area: ratatui::layout::Rect, widget: impl ratatui::widgets::Widget) -> Vec<u8> {
    use ratatui::backend::{Backend, CrosstermBackend};
    use ratatui::buffer::Buffer;
    static COLORS: std::sync::Once = std::sync::Once::new();
    COLORS.call_once(|| ratatui::crossterm::style::force_color_output(true));
    let mut next = Buffer::empty(area);
    widget.render(area, &mut next);
    let mut unlike = Buffer::empty(area);
    for cell in &mut unlike.content {
        cell.set_symbol("\u{e000}");
    }
    let mut out = Vec::new();
    let _ = CrosstermBackend::new(&mut out).draw(unlike.diff(&next).into_iter());
    out
}

/// Bytes that draw over the program's screen without disturbing it:
/// absolute positions and overwriting whatever origin and insert modes the
/// program set, then its modes, cursor and pen back.
fn overdraw(mirror: &Terminal, body: Vec<u8>) -> Vec<u8> {
    let mut out = Vec::new();
    if mirror.origin_mode() {
        out.extend_from_slice(b"\x1b[?6l");
    }
    if mirror.insert_mode() {
        out.extend_from_slice(b"\x1b[4l");
    }
    out.extend(body);
    if mirror.insert_mode() {
        out.extend_from_slice(b"\x1b[4h");
    }
    if mirror.origin_mode() {
        out.extend_from_slice(b"\x1b[?6h");
    }
    out.extend(mirror.cursor_sequence());
    out
}

fn text_width(text: &str) -> usize {
    unicode_width::UnicodeWidthStr::width(text)
}

fn help_lines(key: u8, host: &str, label: &str, tmux: bool) -> Vec<Line<'static>> {
    let k = escape_name(key);
    let at = if key < 0x20 { "" } else { " at the start of a line" };
    vec![
        format!("rsh {host}:{label}{}", if tmux { " (tmux)" } else { "" }),
        String::new(),
        if tmux { format!("{k}.  leave tmux; its session keeps running") } else { format!("{k}.  detach; the session keeps running") },
        format!("{k}l  sessions of every known host; Enter switches"),
        format!("{k}v  paste a clipboard image as a remote path"),
        format!("{k}u  upload a local file as a remote path"),
        format!("{k}m  rename the current session"),
        format!("{k},  settings (or {k} then Cmd+, if forwarded)"),
        format!("{k}r  repaint the screen from the server"),
        format!("{k}i  toggle frame diff inspect (green: moved; amber: cells; red: row; gray: unchanged)"),
        format!("{k}h  this help"),
        format!("{k}{k}  send {k}"),
        String::new(),
        format!("Type these{at}."),
    ].into_iter().map(Line::from).collect()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum WindowKey {
    Up,
    Down,
    Left,
    Right,
    Enter,
    Close,
    Backspace,
    Char(char),
    Other,
}

/// What a key does in a window one picks from: arrows or k/j move, Enter
/// picks, q or Esc closes.
fn window_key(raw: &[u8], unit: &Unit) -> WindowKey {
    match unit {
        _ if raw.len() > 2 && raw[0] == 0x1b && raw.ends_with(b"A") => WindowKey::Up,
        _ if raw.len() > 2 && raw[0] == 0x1b && raw.ends_with(b"B") => WindowKey::Down,
        _ if raw.len() > 2 && raw[0] == 0x1b && raw.ends_with(b"C") => WindowKey::Right,
        _ if raw.len() > 2 && raw[0] == 0x1b && raw.ends_with(b"D") => WindowKey::Left,
        Unit::Key(Some('\r' | '\n')) => WindowKey::Enter,
        Unit::Key(Some('\x1b' | '\x03')) => WindowKey::Close,
        Unit::Key(Some('\x7f' | '\x08')) => WindowKey::Backspace,
        Unit::Key(Some(ch)) => WindowKey::Char(*ch),
        _ => WindowKey::Other,
    }
}

/// Input the terminal itself sends rather than a key: mouse and focus
/// reports, answers to queries, key releases.
pub fn human(duration: Duration) -> String {
    let secs = duration.as_secs();
    if secs < 60 {
        format!("{secs} seconds")
    } else if secs < 3600 {
        format!("{}:{:02}", secs / 60, secs % 60)
    } else {
        format!("{}:{:02}:{:02}", secs / 3600, secs / 60 % 60, secs % 60)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_signal_queued_before_poll_wakes_it_and_can_be_drained() {
        use std::os::fd::AsRawFd;
        let pipe = SignalPipe::new().unwrap();
        let mut fd = libc::pollfd { fd: pipe.read.as_raw_fd(), events: libc::POLLIN, revents: 0 };
        assert_eq!(unsafe { libc::write(pipe.write.as_raw_fd(), [1u8].as_ptr().cast(), 1) }, 1);
        let start = Instant::now();
        assert_eq!(unsafe { libc::poll(&mut fd, 1, 500) }, 1);
        assert!(start.elapsed() < Duration::from_millis(100), "a pre-poll resize cannot wait for a heartbeat");
        drain_signal_pipe(fd.fd);
        assert_eq!(unsafe { libc::poll(&mut fd, 1, 0) }, 0);
        for raw in [pipe.read.as_raw_fd(), pipe.write.as_raw_fd()] {
            assert_ne!(unsafe { libc::fcntl(raw, libc::F_GETFL) } & libc::O_NONBLOCK, 0);
            assert_ne!(unsafe { libc::fcntl(raw, libc::F_GETFD) } & libc::FD_CLOEXEC, 0);
        }
    }

    #[test]
    fn modal_commands_keep_coalesced_input_local_and_decode_command_comma() {
        for command in [b"~m".as_slice(), b"~,", b"~\x1b[44;9u"] {
            let mut escape = Escape::new(Some(b'~'));
            let mut out = Vec::new();
            let mut bytes = command.to_vec();
            bytes.extend_from_slice("한글 qjk\r".as_bytes());
            assert_eq!(escape.filter_input(&bytes, &mut out, true).len(), 1);
            assert!(out.is_empty());
            let deferred = std::mem::take(&mut escape.deferred);
            assert_eq!(escape.window_keys(&deferred).0, vec![WindowKey::Char('한'), WindowKey::Char('글'), WindowKey::Char(' '), WindowKey::Char('q'), WindowKey::Char('j'), WindowKey::Char('k'), WindowKey::Enter]);
        }
        let mut escape = Escape::new(Some(b'~'));
        assert!(escape.window_keys(&[0xed, 0x95]).0.is_empty());
        assert_eq!(escape.window_keys(&[0x9c]).0, vec![WindowKey::Char('한')]);
        let mut out = Vec::new();
        assert!(escape.filter_input(b"\x1b[200~~m~,\x1b[201~", &mut out, true).is_empty(), "pastes do not open windows");
    }

    #[test]
    fn queries_are_stripped() {
        let text = b"a\x1b]52;c;?\x07b\x1b]52;c;aGk=\x07c\x1b[21td\x1b[8;1;1te\x1b]52;p;?\x1b\\f";
        assert_eq!(&*strip_queries(text, false), b"ab\x1b]52;c;aGk=\x07cd\x1b[8;1;1tef");
        assert_eq!(&*strip_queries(text, true), b"a\x1b]52;c;?\x07b\x1b]52;c;aGk=\x07cd\x1b[8;1;1te\x1b]52;p;?\x1b\\f");
        assert!(matches!(strip_queries(b"plain \x1b[31mred", false), std::borrow::Cow::Borrowed(_)));
        // Bypass cases: leading zeros, nested ESC/CAN aborts, 8-bit/UTF-8 C1, and valid UTF-8 preservation.
        assert_eq!(&*strip_queries(b"x\x1b]052;c;?\x07y\x1b[020tz\x1b[021;0t!", false), b"xyz!");
        assert_eq!(&*strip_queries(b"a\x1b]0;foo\x1b]52;c;?\x07b", false), b"a\x1b]0;foob");
        assert_eq!(&*strip_queries(b"a\x1b]0;foo\x18\x1b]52;c;?\x07b", false), b"a\x1b]0;foo\x18b");
        assert_eq!(&*strip_queries(b"a\x9b20tb\x9d52;c;?\x9cc", false), b"abc");
        assert_eq!(&*strip_queries(b"a\xc2\x9b21tb\xc2\x9d52;c;?\xc2\x9cc", false), b"abc");
        // Valid UTF-8 containing 0x9b/0x9d continuation bytes (e.g. U+D55C '한', U+1F69B) must pass untouched.
        let utf8 = "한글🚛\x1b[20t끝".as_bytes();
        assert_eq!(&*strip_queries(utf8, false), "한글🚛끝".as_bytes());
        // Clamped flush cancels an unterminated OSC 52 read prefix without touching normal writes.
        assert_eq!(&*strip_queries_clamped(b"hi\x1b]52;c;", false), b"hi\x18");
        assert_eq!(&*strip_queries_clamped(b"hi\x1b]52;c;aGk=", false), b"hi\x1b]52;c;aGk=");
        // Additional bypass cases: nested ESC+ESC/C1, leading-zero clamped OSC, C0 in CSI, C1 in OSC, trailing OSC 52 fields.
        assert_eq!(&*strip_queries(b"a\x1b\x1b]52;c;?\x07b\x1b\x1b[20tc\x1b\x9d52;c;?\x9cd", false), b"a\x1bb\x1bc\x1bd");
        assert_eq!(&*strip_queries_clamped(b"hi\x1b]00000", false), b"hi\x18");
        assert_eq!(&*strip_queries_clamped(b"hi\x1b]0005", false), b"hi\x18");
        assert_eq!(&*strip_queries(b"a\x1b[2\x000tb\x1b[2\x071tc", false), b"abc");
        assert_eq!(&*strip_queries(b"a\x1b]0;t\x9d52;c;?\x9cb\x1b]0;t\xc2\x9b20tc", false), b"a\x1b]0;tb\x1b]0;tc");
        assert_eq!(&*strip_queries(b"a\x1b]52;c;?;extra\x07b", false), b"ab");
    }

    fn names(commands: Vec<Command>) -> String {
        commands
            .into_iter()
            .map(|c| match c {
                Command::Detach => '.',
                Command::Help => 'h',
                Command::Upload => 'u',
                Command::Paste => 'v',
                Command::Redraw => 'r',
                Command::List => 'l',
                Command::Rename => 'm',
                Command::Settings => ',',
                Command::Inspect => 'i',
            })
            .collect()
    }

    #[test]
    fn pasted_file_names_cannot_confirm_an_upload() {
        let mut esc = Escape::new(Some(b'~'));
        assert_eq!(names(esc.filter(b"~u", &mut vec![])), "u");
        assert_eq!(esc.window_keys(b"\x1b[200~a\r").0, vec![WindowKey::Char('a')]);
        assert!(esc.window_keys(b"\n\x1b[201~").0.is_empty());
        assert_eq!(esc.window_keys(b"\r").0, vec![WindowKey::Enter]);
    }

    #[test]
    fn escape_filter_commands_and_literals() {
        let mut esc = Escape::new(Some(DEFAULT_ESCAPE));
        let mut out = Vec::new();
        assert_eq!(names(esc.filter(b"~", &mut out)), "");
        assert!(esc.held.is_some() && out.is_empty(), "held until the next key");
        assert_eq!(names(esc.filter(b".", &mut out)), ".");
        assert_eq!(names(esc.filter(b"~rls", &mut out)), "r");
        assert_eq!(out, b"ls", "keys after a command go on");
        out.clear();
        assert_eq!(names(esc.filter(b"cd ~/x\r~~\r~/y a~b", &mut out)), "");
        assert_eq!(out, b"cd ~/x\r~\r~/y a~b", "~ is plain text inside a line, ~~ and ~/ send it");
        out.clear();
        assert_eq!(names(esc.filter(b"\r~h~?~l~.", &mut out)), "hhl.", "every command in one read");
        assert_eq!(out, b"\r");
        let mut ctrl = Escape::new(Some(0x1e));
        ctrl.typed = 1;
        out.clear();
        assert_eq!(names(ctrl.filter(b"ab\x1e.", &mut out)), ".", "a control key works anywhere");
        assert_eq!(out, b"ab");
        let mut off = Escape::new(None);
        out.clear();
        assert_eq!(names(off.filter(b"~.", &mut out)), "");
        assert_eq!(out, b"~.");
        assert_eq!(escape_name(0x1e), "Ctrl-^");
        assert_eq!(escape_name(b'~'), "~");
        assert_eq!(human(Duration::from_secs(75)), "1:15");
        for report in [&b"\x1b[<35;10;5M"[..], b"\x1b[I", b"\x1b[O", b"\x1b[12;40R", b"\x1b[?62c", b"\x1b]11;rgb:0/0/0\x07", b"\x1b[97;1:3u"] {
            let (keys, reports) = Escape::new(None).window_keys(report);
            assert!(keys.is_empty() && reports == report, "{report:?}");
        }
        for key in [&b"q"[..], b"\x1b[A", b"\x1b[15~", b"\x1bOP", b"\x1b[126u"] {
            let (keys, reports) = Escape::new(None).window_keys(key);
            assert!(keys.len() == 1 && reports.is_empty(), "{key:?}");
        }
    }

    #[test]
    fn escape_survives_reports_and_encoded_keys() {
        let mut out = Vec::new();
        // Focus and mouse reports between Enter and ~. do not end the line start.
        let mut esc = Escape::new(Some(DEFAULT_ESCAPE));
        esc.filter(b"ls\r", &mut out);
        esc.filter(b"\x1b[O\x1b[I", &mut out);
        esc.filter(b"\x1b[<35;10;5M", &mut out);
        assert_eq!(names(esc.filter(b"~.", &mut out)), ".");
        assert_eq!(out, b"ls\r\x1b[O\x1b[I\x1b[<35;10;5M");
        // kitty keyboard protocol: Enter, ~ (shifted) and . as CSI u, with
        // key releases in between.
        let mut kitty = Escape::new(Some(DEFAULT_ESCAPE));
        kitty.typed = 1;
        out.clear();
        kitty.filter(b"\x1b[13u\x1b[13;1:3u", &mut out);
        assert_eq!(names(kitty.filter(b"\x1b[126;2u\x1b[126;2:3u\x1b[46u", &mut out)), ".");
        assert_eq!(out, b"\x1b[13u\x1b[13;1:3u\x1b[126;2:3u", "the held ~ and the . are not sent");
        // modifyOtherKeys: ~ then x is sent as it came.
        let mut xterm = Escape::new(Some(DEFAULT_ESCAPE));
        out.clear();
        assert_eq!(names(xterm.filter(b"\x1b[27;2;126~x", &mut out)), "");
        assert_eq!(out, b"\x1b[27;2;126~x");
        // A pasted line starting with ~. is text.
        let mut paste = Escape::new(Some(DEFAULT_ESCAPE));
        out.clear();
        assert_eq!(names(paste.filter(b"\x1b[200~a\r~.\x1b[201~", &mut out)), "");
        assert_eq!(out, b"\x1b[200~a\r~.\x1b[201~");
    }

    #[test]
    fn escape_review_cases() {
        let mut out = Vec::new();
        // `~~` types a ~; once it is erased the line is empty again.
        let mut erased = Escape::new(Some(DEFAULT_ESCAPE));
        erased.filter(b"~~", &mut out);
        assert_eq!(out, b"~");
        assert_eq!(names(erased.filter(b"~h", &mut out)), "", "mid-line");
        out.clear();
        erased.filter(b"\x7f\x7f\x7f", &mut out);
        assert_eq!(names(erased.filter(b"~h", &mut out)), "h");
        erased.filter(b"abc\x15", &mut out);
        assert_eq!(names(erased.filter(b"~.", &mut out)), ".", "Ctrl-U empties the line");
        out.clear();
        // Ctrl-^ as the escape key, sent encoded (kitty, modifyOtherKeys),
        // with Num Lock on.
        for encoded in [&b"\x1b[54;5u"[..], b"\x1b[54;6u", b"\x1b[54:94;6u", b"\x1b[27;6;94~", b"\x1b[54;133u"] {
            let mut ctrl = Escape::new(Some(0x1e));
            let mut keys = encoded.to_vec();
            keys.push(b'.');
            assert_eq!(names(ctrl.filter(&keys, &mut out)), ".", "{encoded:?}");
        }
        // Enter with Caps Lock, a lone Shift press, Shift+` with the shifted
        // key reported (kitty flag 8 with alternates), and releases of
        // non-text keys do not get in the way.
        let mut esc = Escape::new(Some(DEFAULT_ESCAPE));
        esc.typed = 1;
        out.clear();
        esc.filter(b"\x1b[13;65u\x1b[13;65:3u\x1b[1;1:3A\x1b[57441;2u\x1b[96:126;2u", &mut out);
        assert_eq!(names(esc.filter(b"\x1b[46u", &mut out)), ".");
        // A ~ held before a paste goes out before it; a paste ending in
        // Enter leaves the line start.
        let mut paste = Escape::new(Some(DEFAULT_ESCAPE));
        out.clear();
        paste.filter(b"~\x1b[200~abc\r\x1b[201~", &mut out);
        assert_eq!(out, b"~\x1b[200~abc\r\x1b[201~");
        assert_eq!(names(paste.filter(b"~.", &mut out)), ".");
        // Sequences cut between reads are joined; a lone Alt+] that nothing
        // completes is sent as it is.
        let mut split = Escape::new(Some(DEFAULT_ESCAPE));
        out.clear();
        split.filter(b"ls\r\x1b[", &mut out);
        split.filter(b"I~", &mut out);
        assert_eq!(names(split.filter(b".", &mut out)), ".");
        assert_eq!(out, b"ls\r\x1b[I");
        out.clear();
        split.filter(b"\x1b[200", &mut out);
        split.filter(b"~\r~.\x1b[2", &mut out);
        assert_eq!(names(split.filter(b"01~", &mut out)), "", "a split paste start still marks the paste");
        out.clear();
        split.filter(b"\x1b]", &mut out);
        assert!(out.is_empty());
        split.expire(Instant::now() + PARTIAL_WAIT, &mut out);
        assert_eq!(out, b"\x1b]");
        // A held ~ goes out before a cut-off sequence that timed out.
        let mut order = Escape::new(Some(DEFAULT_ESCAPE));
        out.clear();
        order.filter(b"~\x1b[", &mut out);
        order.expire(Instant::now() + PARTIAL_WAIT, &mut out);
        assert_eq!(out, b"~\x1b[");
        // Shift+` with no shifted key reported is ~; a lone AltGr changes nothing.
        let mut shift = Escape::new(Some(DEFAULT_ESCAPE));
        shift.typed = 0;
        out.clear();
        assert_eq!(names(shift.filter(b"\x1b[57453;1u\x1b[96;2u\x1b[46u", &mut out)), ".");
        // Window keys: several in one read, and one cut between reads.
        let mut keys = Escape::new(Some(DEFAULT_ESCAPE));
        assert_eq!(keys.window_keys(b"\x1b[B\x1b[Bjk").0, [WindowKey::Down, WindowKey::Down, WindowKey::Char('j'), WindowKey::Char('k')]);
        assert!(keys.window_keys(b"\x1b").0.is_empty() || keys.window_keys(b"").0.is_empty());
        let mut cut = Escape::new(Some(DEFAULT_ESCAPE));
        assert!(cut.window_keys(b"\x1b[").0.is_empty());
        assert_eq!(cut.window_keys(b"B").0, [WindowKey::Down]);
        assert_eq!(cut.window_keys(b"q\x1b[113;1:3u"), (vec![WindowKey::Char('q')], b"\x1b[113;1:3u".to_vec()), "the release is a report");
        // A clipboard answer cut between reads goes on whole, keys or not.
        let mut answer = Escape::new(Some(DEFAULT_ESCAPE));
        assert_eq!(answer.window_keys(b"\x1b]52;c;aGVs"), (vec![], vec![]));
        assert_eq!(answer.window_keys(b"bG8=\x1b\\j"), (vec![WindowKey::Char('j')], b"\x1b]52;c;aGVsbG8=\x1b\\".to_vec()));
    }

    #[test]
    fn traffic_excludes_packets_dropped_during_tcp_reconnect() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let wire = Wire::tcp(listener.local_addr().unwrap()).unwrap();
        let (_server, _) = listener.accept().unwrap();
        let now = Instant::now();
        let mut link = Link {
        scroll: None, scroll_ack: 0, scroll_status_counter: None, scroll_sent: 0, scroll_sent_at: Instant::now() - proto::MIN_RTO,
            window: ReplayWindow::new(), wire, key: Key::from_token("test"), attach: 1,
            last_sent: now, owed: None, acked: (0, 0), arrivals: Vec::new(), clock: now, traffic: 0,
        };
        let current = proto::ScrollStatus { serial: 7, offset: 0 };
        assert_eq!(link.scroll_status(100, current), Some(current));
        assert_eq!(link.scroll_status(99, proto::ScrollStatus { serial: 7, offset: 30 }), None,
            "reordered history status must not resurrect a view cleared by newer output");
        assert_eq!(link.scroll_ack, 7);
        link.send_packet(b"sent");
        assert_eq!(link.traffic, 4);
        link.scroll = Some(proto::ScrollRequest { serial: 1, reset: 0, position: 3 });
        link.arrivals = (0..ARRIVALS_MAX as u32).map(|n| (n, n * 100)).collect();
        let data = vec![b'x'; proto::CHUNK];
        let stream = client_stream(&Receiver::new(0), (80, 24), 0, 0, &data);
        let before = link.traffic;
        link.send(&stream, now);
        assert!(link.traffic - before + 48 <= 1280, "scroll + input + feedback must fit the IPv6 minimum MTU");
        let sent = link.traffic;
        link.wire.reset(now);
        assert!(link.wire.down());
        link.send_packet(b"dropped while disconnected");
        assert_eq!(link.traffic, sent);
    }

    #[test]
    fn header_stats_sample_output_frames_and_packet_bytes() {
        let start = Instant::now();
        let mut stats = HeaderStats::new(start, 10, 500);
        assert_eq!(stats.badge("work", "host", false), " work:host ");
        assert_eq!(stats.badge("work", "host", true), " [0fps, --ms, 0KB/s] work:host ");
        stats.sample(start + Duration::from_millis(500), 40, 7500);
        assert_eq!(stats.fps, 0, "samples wait a full second");
        stats.latency = Some(Duration::from_millis(30));
        stats.sample(start + Duration::from_secs(1), 70, 14500);
        assert_eq!(stats.badge("work", "host", true), " [60fps, 30ms, 14KB/s] work:host ");
        stats.sample(start + Duration::from_secs(3), 70, 14500);
        assert_eq!(stats.fps, 0, "idle screens do not invent FPS");
        assert_eq!(stats.kbps, 0.0);

        let mut output = Vec::new();
        let mut paced = Paced::new(&mut output, true);
        paced.write_all(b"header only").unwrap();
        paced.flush().unwrap();
        assert_eq!(paced.frames, 0);
        paced.write_all(b"remote output").unwrap();
        paced.remote_pending = true;
        paced.write_all(b"more remote output").unwrap();
        paced.flush().unwrap();
        assert_eq!(paced.frames, 1, "one terminal flush, not one frame per packet");
        paced.write_all(b"another header").unwrap();
        paced.flush().unwrap();
        assert_eq!(paced.frames, 1);
    }

    #[test]
    fn scroll_status_waits_for_matching_generation_and_complete_screen_bytes() {
        use std::{cell::RefCell, rc::Rc};
        struct Sink(Rc<RefCell<Vec<u8>>>);
        impl Write for Sink {
            fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                self.0.borrow_mut().extend_from_slice(bytes);
                Ok(bytes.len())
            }
            fn flush(&mut self) -> io::Result<()> { Ok(()) }
        }
        let bytes = Rc::new(RefCell::new(Vec::new()));
        let mut sink = Sink(Rc::clone(&bytes));
        let mut out = Paced::new(&mut sink, true);
        let mut view = Viewport::new((100, 12));
        view.badge = " work:host ".into();
        out.viewport = Some(view);
        out.write_all(b"\x1b[2;1HOLD").unwrap();
        out.flush().unwrap();
        let mut screen = Terminal::with_size(100, 12);
        screen.feed(&bytes.borrow());
        bytes.borrow_mut().clear();
        out.viewport.as_mut().unwrap().request = proto::ScrollRequest { serial: 1, reset: 0, position: 3 };
        out.queue_view_status(7, 100, proto::ScrollStatus { serial: 1, offset: 3 });
        out.view_received = (6, u64::MAX);
        out.behind = true;
        out.flush().unwrap();
        assert!(bytes.borrow().is_empty(), "a new generation's empty ACK must not paint a new position over old rows");
        out.view_received = (7, 99);
        out.flush().unwrap();
        assert!(bytes.borrow().is_empty(), "a frame with a missing final byte is not the announced view");
        out.write_all(b"\x1b[2;1HNEW").unwrap();
        out.view_received = (7, 100);
        out.flush().unwrap();
        screen.feed(&bytes.borrow());
        assert!(screen.screen_line(0).contains("[scroll +3]"));
        assert_eq!(screen.screen_line(1).trim_end(), "NEW");
    }

    #[test]
    fn writes_follow_the_frames_the_program_draws() {
        let start = Instant::now();
        let mut screen = Vec::new();
        let mut out = Paced::new(&mut screen, true);
        // 60 frames a second: a write a little more often than that.
        for k in 0..30u32 {
            out.arrive(start + Duration::from_micros(16_667) * k);
        }
        assert!((Duration::from_millis(14)..=Duration::from_millis(16)).contains(&out.every), "{:?}", out.every);
        // Reads closer than a step (a flood, a frame in pieces) change nothing.
        let every = out.every;
        let at = start + Duration::from_micros(16_667) * 30;
        for k in 0..30u32 {
            out.arrive(at + Duration::from_millis(1) * k);
        }
        assert!(out.every.abs_diff(every) < Duration::from_millis(1), "{:?}", out.every);
        // A pause starts over; slower output never goes past `REFILL`.
        out.arrive(at + Duration::from_secs(3));
        assert_eq!(out.every, REFILL);
        for k in 1..20u32 {
            out.arrive(at + Duration::from_secs(3) + Duration::from_millis(100) * k);
        }
        assert_eq!(out.every, REFILL);
        // Faster than `MIN_REFILL` only goes that far.
        for k in 1..40u32 {
            out.arrive(at + Duration::from_secs(5) + Duration::from_millis(5) * k);
        }
        assert_eq!(out.every, MIN_REFILL);
    }

    #[test]
    fn completed_view_is_painted_while_newer_output_is_in_flight() {
        let mut screen = Vec::new();
        let mut out = Paced::new(&mut screen, true);
        out.viewport = Some(Viewport::new((80, 24)));
        out.behind = true;
        out.updates = true;
        let packet = |end_offset| ServerStream {
            scroll: None, flags: proto::FLAG_UPDATES, in_ack: 0, out_gen: 1,
            out_offset: 0, exit_code: 0, end_offset, pn: None, data: &[],
        };

        out.write_all(b"first ").unwrap();
        out.remote_pending = true;
        out.receive_view(1, 6, &packet(11));
        out.flush_paced(Instant::now()).unwrap();
        assert_eq!(out.frames, 0);

        out.receive_view(1, 6, &packet(20));
        out.write_all(b"frame").unwrap();
        out.receive_view(1, 11, &packet(20));
        out.flush_paced(Instant::now()).unwrap();
        assert_eq!(out.frames, 1);
        assert!(out.pending.is_empty());
        drop(out);
        let mut terminal = Terminal::with_size(80, 24);
        let first_write = screen.windows(SYNC_END.len()).position(|bytes| bytes == SYNC_END).unwrap();
        terminal.feed(&screen[..first_write + SYNC_END.len()]);
        assert_eq!(terminal.screen_line(0), "first frame");
    }

    #[test]
    fn an_idle_session_keeps_alive_slower_and_wakes_on_a_key() {
        let start = Instant::now();
        let mut wake = Wakeful::new(start);
        assert_eq!(wake.heartbeat(start), HEARTBEAT);
        let idle = start + IDLE_AFTER;
        assert_eq!(wake.heartbeat(idle), IDLE_HEARTBEAT);
        assert_eq!(wake.scaled(SHOW_SILENCE, idle), SHOW_SILENCE * 5);
        // The last reply came 4 s before the key: no silence yet.
        let key = idle + Duration::from_secs(4);
        wake.active(key);
        assert_eq!(wake.heartbeat(key), HEARTBEAT);
        assert_eq!(wake.silence(idle, key), Duration::ZERO);
        assert_eq!(wake.silence(idle, key + SHOW_SILENCE), SHOW_SILENCE);
    }

    #[test]
    fn a_held_frame_closes_without_new_output_and_does_not_count_as_fps() {
        let mut screen = Vec::new();
        let start = Instant::now();
        let mut out = Paced::new(&mut screen, true);
        out.write_all(b"bottom row").unwrap();
        out.remote_pending = true;
        out.hold = true;
        out.flush_paced(start).unwrap();
        assert!(out.sync_open.is_some());
        assert!(out.pending.is_empty());
        assert_eq!(out.frames, 1);
        // Additional pieces must not restart rsh's release deadline.
        out.write_all(b" and more").unwrap();
        out.flush_paced(start + Duration::from_millis(30)).unwrap();
        out.hold = false;
        out.flush_paced(start + SYNC_HOLD).unwrap();
        assert!(out.sync_open.is_none());
        assert_eq!(out.frames, 1);
        drop(out);
        assert_eq!(screen, b"\x1b[?2026hbottom row\x1b[?2026h and more\x1b[?2026l");
    }

    #[test]
    fn a_held_frame_deadline_precedes_a_pending_repaint() {
        let mut screen = Vec::new();
        let start = Instant::now();
        let mut out = Paced::new(&mut screen, true);
        out.hold = true;
        out.write_all(b"first").unwrap();
        out.flush_paced(start).unwrap();
        assert_eq!(out.due(), Some(start + SYNC_HOLD));
        out.write_all(b"\x1b[2Jpartial repaint").unwrap();
        out.since = Some(start + Duration::from_millis(100));
        out.behind = true;
        out.hold = false;
        assert_eq!(out.due(), Some(start + SYNC_HOLD));
        out.flush_paced(start + SYNC_HOLD).unwrap();
        assert!(out.sync_open.is_none(), "the old frame closes while the repaint waits for its rest");
        assert!(!out.pending.is_empty(), "the incomplete repaint is still paced");
        assert_eq!(out.due(), Some(start + Duration::from_millis(100) + REPAINT_WAIT));
        out.flush_paced(start + Duration::from_millis(100) + REPAINT_WAIT).unwrap();
        drop(out);
        assert_eq!(screen, b"\x1b[?2026hfirst\x1b[?2026l\x1b[?2026h\x1b[2Jpartial repaint\x1b[?2026l");
    }

    #[test]
    fn sync_timeout_does_not_write_into_an_unfinished_tty_string() {
        let mut screen = Vec::new();
        let start = Instant::now();
        let mut out = Paced::new(&mut screen, true);
        out.hold = true;
        out.write_all(b"first").unwrap();
        out.flush_paced(start).unwrap();
        // HOLD_LIMIT can pass part of a long OSC/DCS to the tty as raw bytes.
        out.ground = false;
        out.write_all(b"\x1b]52;c;partial").unwrap();
        out.flush_paced(start + Duration::from_millis(30)).unwrap();
        // The queued tail ends at ground, but the tty has not received it.
        out.ground = true;
        out.hold = false;
        out.write_all(b"tail\x07").unwrap();
        out.since = Some(start + Duration::from_millis(100));
        out.behind = true;
        out.updates = true;
        assert_eq!(out.due(), Some(start + Duration::from_millis(100) + REPAINT_WAIT));
        out.flush_paced(start + SYNC_HOLD).unwrap();
        assert!(out.sync_open.is_some(), "no marker may be inserted inside an OSC payload");
        out.behind = false;
        out.flush_paced(start + Duration::from_millis(200)).unwrap();
        assert!(out.sync_open.is_none());
        drop(out);
        assert_eq!(screen, b"\x1b[?2026hfirst\x1b]52;c;partialtail\x07\x1b[?2026l");
    }

    #[test]
    fn writes_are_synchronized_and_paced() {
        let mut screen = Vec::new();
        let start = Instant::now();
        {
            let mut out = Paced::new(&mut screen, true);
            out.filled = start;
            // The program's own frame marks fold into one update per write.
            out.write_all(b"\x1b[?2026hframe\x1b[?2026l").unwrap();
            out.flush_paced(start).unwrap();
            // A frame left open stays open past the write.
            out.write_all(b"\x1b[?2026hhalf").unwrap();
            out.hold = true;
            out.flush_paced(start + Duration::from_millis(30)).unwrap();
        }
        assert_eq!(screen, b"\x1b[?2026hframe\x1b[?2026l\x1b[?2026hhalf\x1b[?2026l", "drop closes the held frame even with an empty buffer");
        // Frames at about 30 a second with jitter go out as they come; a
        // flood is held to about 33 writes a second.
        let mut screen = Vec::new();
        let mut out = Paced::new(&mut screen, true);
        out.filled = start;
        let mut writes = 0;
        for at in [0, 28, 70, 95, 140, 160, 205] {
            out.write_all(b"f").unwrap();
            let before = out.pending.len();
            out.flush_paced(start + Duration::from_millis(at)).unwrap();
            writes += usize::from(out.pending.len() < before);
        }
        assert_eq!(writes, 7, "jittered 30 fps frames are not held");
        let mut flood = 0;
        for at in 0..100 {
            out.write_all(b"x").unwrap();
            let before = out.pending.len();
            out.flush_paced(start + Duration::from_millis(300 + at)).unwrap();
            flood += usize::from(out.pending.len() < before);
        }
        assert!((3..=6).contains(&flood), "{flood} writes in 100 ms of flood");
        drop(out);
        // A frame split over datagrams goes out whole: while the server has
        // sent more, the first part waits (at most CATCH_UP) for the rest.
        let mut screen = Vec::new();
        let mut out = Paced::new(&mut screen, false);
        out.filled = start;
        out.write_all(b"first half ").unwrap();
        out.since = Some(start);
        out.behind = true;
        out.flush_paced(start + Duration::from_millis(1)).unwrap();
        assert_eq!(out.due(), Some(start + CATCH_UP));
        out.write_all(b"second half").unwrap();
        out.behind = false;
        out.flush_paced(start + Duration::from_millis(2)).unwrap();
        out.write_all(b"; late").unwrap();
        out.since = Some(start + Duration::from_millis(3));
        out.behind = true;
        out.flush_paced(start + Duration::from_millis(3) + CATCH_UP).unwrap();
        drop(out);
        assert_eq!(screen, b"first half second half; late", "one write for the frame, and the wait is bounded");
        // A pipe gets the bytes as they came.
        let mut piped = Vec::new();
        Paced::new(&mut piped, false).write_all(b"\x1b[?2026hx").unwrap();
        assert_eq!(piped, b"\x1b[?2026hx");
    }

    #[test]
    fn inspect_escape_is_consumed_locally_including_encoded_keys() {
        let mut escape = Escape::new(Some(b'~'));
        let mut remote = Vec::new();
        assert!(matches!(escape.filter(b"~i", &mut remote).as_slice(), [Command::Inspect]));
        assert!(remote.is_empty());
        assert!(matches!(escape.filter(b"~\x1b[105u", &mut remote).as_slice(), [Command::Inspect]));
        assert!(remote.is_empty());
    }

    #[test]
    fn completed_local_wheel_does_not_expire_an_armed_escape() {
        let mut view = Viewport::new((80, 5));
        let mut escape = Escape::new(Some(b'~'));
        let mut remote = Vec::new();
        let now = Instant::now();
        assert!(escape.filter(b"~", &mut remote).is_empty());
        assert!(view.input(b"\x1b[<64;", false, now).is_empty());
        let keys = view.input(b"3;4M", false, now + PARTIAL_WAIT);
        if view.partial_expired { escape.partial_since = Some(now); }
        assert!(escape.filter(&keys, &mut remote).is_empty());
        escape.expire(now + PARTIAL_WAIT, &mut remote);
        assert!(remote.is_empty(), "a complete consumed mouse report must not send the held tilde");
        assert!(matches!(escape.filter(b".", &mut remote).as_slice(), [Command::Detach]));
        assert!(remote.is_empty());
    }

    #[test]
    fn server_scroll_frames_are_whole_and_fast_but_bounded() {
        let mut screen = Vec::new();
        let mut out = Paced::new(&mut screen, true);
        out.viewport = Some(Viewport::new((80, 5)));
        let start = Instant::now();
        out.painted = start - MIN_REFILL;
        out.filled = start;
        out.tokens = 0.0;
        out.viewport.as_mut().unwrap().scroll_until = Some(start + Duration::from_secs(2));
        let mut frames = 0;
        for ms in 0..1000 {
            out.write_all(format!("\x1b[1;1Hframe {ms:04}").as_bytes()).unwrap();
            out.updates = true;
            out.behind = ms % 8 == 0;
            out.flush_paced(start + Duration::from_millis(ms)).unwrap();
            if out.pending.is_empty() { frames += 1; }
        }
        assert!((120..=125).contains(&frames), "{frames} writes for 1000 wheel-rate updates");
        eprintln!("1000 updates / second -> {frames} physical writes, latest frame visible after final 8ms interval");
        out.behind = false;
        out.flush_paced(start + Duration::from_millis(1008)).unwrap();
        out.viewport = None; // Inspect before the normal detach restores the main screen.
        drop(out);
        let mut tty = Terminal::with_size(80, 5);
        tty.feed(&screen);
        assert_eq!(tty.screen_line(0), "frame 0999");
        assert!(!tty.synchronized());
    }

    #[test]
    fn badge_and_window_come_off_cleanly() {
        let start = "한글 top line that is long enough to reach the right edge\r\n$ ".as_bytes();
        // The user's terminal: the same output as the mirror got.
        let copy = |fed: &[&[u8]]| {
            let mut tty = Terminal::with_size(40, 10);
            for bytes in fed {
                tty.feed(bytes);
            }
            tty
        };
        let mut screen = copy(&[start]);
        let mut tty = copy(&[start]);
        let mut decor = Decor {
            badge: Some(" box ".into()),
            armed: false,
            selected: None,
            window: Some(vec!["title".into(), "a line".into()]),
            alert: None,
            drawn: Vec::new(),
        };
        tty.feed(&decor.draw(&screen));
        assert!(tty.screen_line(0).ends_with(" box"), "{}", tty.screen_line(0));
        assert_ne!(tty.cell(0, 37).unwrap().attr.bg, crate::terminal::Color::Default, "the badge has a background");
        assert!((0..10).any(|row| tty.screen_line(row).contains("a line")));
        assert_eq!(tty.cursor(), screen.cursor(), "the cursor is put back");
        tty.feed(&decor.undo(&screen));
        for row in 0..10 {
            assert_eq!(tty.screen_line(row), screen.screen_line(row));
        }
        assert!(decor.undo(&screen).is_empty());
        screen.feed(b"\x1b[H");
        decor.window = None;
        assert!(!decor.draw(&screen).is_empty(), "a prompt on the top row leaves room for the badge");
        decor.undo(&screen);
        screen.feed(b"\x1b[1;34H");
        assert!(decor.draw(&screen).is_empty(), "no badge where the cursor is about to type");
        screen.feed(b"\x1b[H");

        // Insert mode on: drawing and undoing must overwrite, not insert.
        screen.feed(b"\x1b[2;3H\x1b[4h");
        let mut tty = copy(&[start, b"\x1b[H", b"\x1b[2;3H\x1b[4h"]);
        tty.feed(&decor.draw(&screen));
        tty.feed(&decor.undo(&screen));
        assert_eq!(tty.screen_line(0), screen.screen_line(0));
        assert!(tty.insert_mode(), "insert mode is put back");

        // Disconnected: every row dimmed, the notice in the middle, no badge.
        decor.alert = Some(vec!["[ Session disconnected ]".into(), "Last contact 5 seconds ago".into()]);
        let mut tty = copy(&[start, b"\x1b[H", b"\x1b[2;3H\x1b[4h"]);
        tty.feed(&decor.draw(&screen));
        assert!((0..10).any(|row| tty.screen_line(row).contains("[ Session disconnected ]")));
        assert_ne!(tty.cell(1, 0).unwrap().attr.flags & crate::terminal::DIM, 0, "the screen is dimmed");
        assert!(!tty.screen_line(0).contains(" box"));
        tty.feed(&decor.undo(&screen));
        for row in 0..10 {
            assert_eq!(tty.screen_line(row), screen.screen_line(row));
            assert_eq!(tty.cell(row, 0), screen.cell(row, 0));
        }
        decor.alert = None;

        let tiny = Terminal::with_size(10, 3);
        decor.window = Some(vec!["t".into(), "x".into()]);
        assert!(decor.draw(&tiny).is_empty());
        assert!(decor.window.is_none(), "a window too big to show is dropped");
    }
}

#[cfg(test)]
mod diff_cancel_interop_tests {
    use super::*;

    fn cells(term: &Terminal) -> String {
        (94..97).map(|col| term.cell(24, col).unwrap().ch).collect()
    }

    fn fixture() -> (Vec<u8>, Vec<u8>, Terminal) {
        let base = b"\x1b[?7l\x1b[1;1Hbefore\x1b[25;1Hrow-body\x1b[25;95H";
        let tail = b"\x1b[";
        let rest = b"0m\x1b[1;1Hafter \x1b[25;95H";
        let mut before = Terminal::with_size(100, 30);
        before.feed(base);
        before.feed(tail);
        assert!(!before.at_ground());
        let mut snapshot = before.render(0);
        snapshot.extend_from_slice(tail);
        let mut shadow = Terminal::with_size(100, 30);
        shadow.feed(&snapshot);
        assert!(!shadow.at_ground(), "snapshot includes the unfinished program tail");
        let mut next = Terminal::with_size(100, 30);
        next.feed(base);
        next.feed(tail);
        next.feed(rest);
        assert!(next.at_ground());
        let delta = next.diff_from(&shadow).expect("same geometry/modes can use a screen delta");
        (snapshot, delta, next)
    }

    #[test]
    fn diff_cancel_rust_parser_controls_whole_and_split() {
        let cases: &[(&str, &[u8], &str)] = &[
            ("literal-negative", b"[0m", "[0m"),
            ("ordinary-sgr", b"\x1b[0m", "   "),
            ("nested-escape", b"\x1b[\x1b[0m", "   "),
            ("explicit-can", b"\x1b[\x18\x1b[0m", "   "),
        ];
        for (name, bytes, expected) in cases {
            for split in [false, true] {
                let mut term = Terminal::with_size(100, 30);
                let mut input = b"\x1b[25;95H".to_vec();
                input.extend_from_slice(bytes);
                if split {
                    for byte in input { term.feed(&[byte]); }
                } else {
                    term.feed(&input);
                }
                assert_eq!(cells(&term), *expected, "{name}, split={split}");
                assert!(term.at_ground(), "{name}, split={split}");
                assert_eq!(term.cursor(), (24, if *expected == "[0m" { 97 } else { 94 }));
            }
        }
    }

    #[test]
    fn step4_input_alt_and_kitty_lock_modifiers() {
        assert_eq!(next_unit(b"\x1bd", true).0, 2, "Alt+d stays one unit");
        assert_eq!(next_unit(b"\x1bm", false).0, 1, "Esc+m splits in modal windows");
        assert_eq!(next_unit(b"\x1b\x1b[A", true).0, 1, "ESC before CSI splits cleanly");
        assert!(command_comma(b"\x1b[44;9u"));
        assert!(command_comma(b"\x1b[44;73u"), "Cmd+, with CapsLock active");
        assert!(command_comma(b"\x1b[44;137:1u"), "Cmd+, with NumLock active");
        assert!(!command_comma(b"\x1b[44;13u"), "Cmd+Shift+, is not plain Cmd+,");
    }

    #[test]
    fn diff_cancel_prefix_explicitly_cancels_unfinished_sequence() {
        let (_, delta, _) = fixture();
        assert!(delta.starts_with(b"\x18\x1b[?2026h"), "screen delta has an explicit CAN before its first escape");
    }

    #[test]
    fn diff_cancel_snapshot_to_client_delta_emits_interop_bytes() {
        let (snapshot, delta, expected) = fixture();
        let mut client_snapshot = Vec::new();
        let mut client_delta = Vec::new();
        without_sync(&snapshot, &mut client_snapshot);
        without_sync(&delta, &mut client_delta);
        for split in [false, true] {
            let mut tty = Terminal::with_size(100, 30);
            for bytes in [&client_snapshot, &client_delta] {
                if split {
                    for byte in bytes { tty.feed(&[*byte]); }
                } else {
                    tty.feed(bytes);
                }
            }
            assert!(expected.same_screen(&tty), "actual client sync filtering preserves the final screen, split={split}");
            assert!(tty.at_ground());
            assert_eq!(cells(&tty), "   ");
        }
        let hex = |bytes: &[u8]| bytes.iter().map(|b| format!("{b:02x}")).collect::<Vec<_>>().join("");
        eprintln!("DIFF_CANCEL_INTEROP snapshot={}", hex(&snapshot));
        eprintln!("DIFF_CANCEL_INTEROP delta={}", hex(&delta));
        eprintln!("DIFF_CANCEL_INTEROP client_snapshot={}", hex(&client_snapshot));
        eprintln!("DIFF_CANCEL_INTEROP client_delta={}", hex(&client_delta));
        eprintln!("DIFF_CANCEL_INTEROP expected_render={}", hex(&expected.render(0)));
    }

    /// Bug #23 (3bbb1be): Exhaustive property for `command_comma` across all
    /// Kitty modifier bitmasks (1..=255, CapsLock=64 / NumLock=128 invariant) and events.
    #[test]
    fn prop_23_command_comma_lock_modifiers_exhaustive() {
        for m in 1u16..=255 {
            let super_only = ((m - 1) & !(64 | 128)) == 8;
            let seq = format!("\x1b[44;{m}u");
            assert_eq!(command_comma(seq.as_bytes()), super_only, "m={m}");
            for ev in 1u8..=3 {
                let seq = format!("\x1b[44;{m}:{ev}u");
                assert_eq!(command_comma(seq.as_bytes()), super_only && ev != 3, "m={m} ev={ev}");
            }
        }
    }

    #[test]
    fn apc_and_osc99_replies_are_classified_as_reports_and_do_not_break_escape() {
        assert_eq!(next_unit(b"\x1b_Gi=1;OK\x1b\\", true), (11, Unit::Report));
        assert_eq!(next_unit(b"\x1b_Gi=1;OK", true), (9, Unit::Partial));
        // BEL does NOT terminate APC (only ST does).
        assert_eq!(next_unit(b"\x1b_Gi=1\x07rest\x1b\\", true), (13, Unit::Report));
        assert_eq!(next_unit(b"\x1b]99;i=42;OK\x1b\\", true), (14, Unit::Report));
        assert_eq!(next_unit(b"\x1bP>|Ghostty 1.1\x1b\\", true), (17, Unit::Report));
        assert_eq!(next_unit(b"\x1b[?997;1n", true), (9, Unit::Report));
        assert_eq!(next_unit(b"\x1b[48;24;80;384;640t", true), (19, Unit::Report));
        assert_eq!(next_unit(b"\x1b[?69;2$y", true), (9, Unit::Report));

        // Escape state machine passes APC reply straight through without disarming ~.
        let mut esc = Escape::new(Some(b'~'));
        let mut out = Vec::new();
        let cmds = esc.filter_input(b"\r~\x1b_Gi=1;OK\x1b\\.", &mut out, true);
        assert_eq!(out, b"\r\x1b_Gi=1;OK\x1b\\");
        assert!(matches!(cmds.as_slice(), [Command::Detach]));
    }

    #[test]
    fn gone_prompt_keys_handle_kitty_reports_and_ignore_other_keys() {
        let classify = |bytes: &[u8]| {
            let mut esc = Escape::new(Some(b'~'));
            let (keys, _) = esc.window_keys(bytes);
            keys.iter().map(gone_action).collect::<Vec<_>>()
        };
        assert_eq!(classify(b"\r"), vec![GoneKey::Reconnect]);
        assert_eq!(classify(b"\n"), vec![GoneKey::Reconnect]);
        assert_eq!(classify(b"\x1b[13u"), vec![GoneKey::Reconnect]);
        assert_eq!(classify(b"\x1b[I\r"), vec![GoneKey::Reconnect]);
        assert_eq!(classify(b"\x1b[27u"), vec![GoneKey::Quit]);
        assert_eq!(classify(b"q"), vec![GoneKey::Quit]);
        assert_eq!(classify(b"Q"), vec![GoneKey::Quit]);
        assert_eq!(classify(b"\x03"), vec![GoneKey::Quit]);
        assert_eq!(classify(b"\x1b[99;5u"), vec![GoneKey::Quit]);
        assert_eq!(classify(b"\x04"), vec![GoneKey::Quit]);
        assert_eq!(classify(b"\x1b[A"), vec![GoneKey::Ignore]);
        assert_eq!(classify(b"\x1b[?997;1n"), Vec::<GoneKey>::new());
        assert_eq!(classify(b"a\x1b[1;1q"), vec![GoneKey::Ignore, GoneKey::Ignore]);
        assert_eq!(classify(b" "), vec![GoneKey::Ignore]);
    }

    #[test]
    fn session_gone_notice_names_session_or_tmux_target() {
        let shell = session_gone_notice("deadlock", false);
        assert!(shell.iter().any(|l| l.contains("Enter: reconnect 'deadlock'")));
        assert!(shell.iter().any(|l| l.contains("Esc / q: quit")));

        let tmux = session_gone_notice("main", true);
        assert!(tmux.iter().any(|l| l.contains("Enter: reconnect tmux 'main'")));
    }
}
