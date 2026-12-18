use crate::client::{self, Attached, Input, Outcome, Target};
use clap::{Parser, Subcommand};
use crate::crypto::{new_token, Key};
use crate::forward::{Forwarder, Spec};
use crate::net::{self, kill_sessions, list_sessions_wait, AuthStore, HelloReply, HostMux};
use crate::proto::{Action, SessionInfo, TmuxInfo};
use crate::pty::RawTerm;
use crate::server::Server;
use std::env;
use std::fs;
use std::io::{self, BufRead, ErrorKind, Read, Write};
use std::net::{SocketAddr, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};


fn paint(text: impl std::fmt::Display, style: console::Style) -> String {
    style.apply_to(text).force_styling(true).to_string()
}

fn help_styles() -> clap::builder::Styles {
    use clap::builder::styling::AnsiColor;
    clap::builder::Styles::styled()
        .header(AnsiColor::Cyan.on_default().bold())
        .usage(AnsiColor::Cyan.on_default().bold())
        .literal(AnsiColor::Green.on_default().bold())
        .placeholder(AnsiColor::Yellow.on_default())
}

/// The escape key this rsh uses: `RSH_ESCAPE_KEY`, else `escape_key` in
/// the config (the default when it cannot be read).
fn current_escape_key() -> Option<u8> {
    crate::config::escape_key_from_env().unwrap_or_else(|| {
        crate::config::Config::load(&home().join(".rsh/config.yaml")).unwrap_or_default().escape_key
    })
}

/// The help with `{k}` as the escape key (`~` when there is none) and the
/// command keys' descriptions kept in one column.
fn with_escape_key(text: &str, key: Option<u8>) -> String {
    let place = match key {
        None => "(off: escape_key is none or RSH_ESCAPE_KEY empty; shown with ~)",
        Some(key) if key < 0x20 => "(typed anywhere)",
        Some(_) => "(typed at the start of a line, as in ssh)",
    };
    let name = client::escape_name(key.unwrap_or(client::DEFAULT_ESCAPE));
    text.split_inclusive('\n').map(|line| {
        let line = line.replace("{where}", place);
        let Some(rest) = line.strip_prefix("  {k}") else { return line.replace("{k}", &name) };
        // A key and its description: "  {k}l             sessions ...".
        let (command, description) = rest.split_once("  ").map(|(c, d)| (c, d.trim_start())).unwrap_or((rest, ""));
        let command = format!("{name}{}", command.replace("{k}", &name));
        if description.is_empty() || command.contains(' ') {
            return format!("  {name}{}", rest.replace("{k}", &name));
        }
        format!("  {command:<14} {}", description.replace("{k}", &name))
    }).collect()
}

fn help_text(error: &clap::Error, key: Option<u8>) -> String {
    let rendered = with_escape_key(&error.render().ansi().to_string(), key);
    let name = client::escape_name(key.unwrap_or(client::DEFAULT_ESCAPE));
    // A key row: the escape key and a command (or itself), then a space;
    // not prose that happens to start with the key (`~/.rsh/...`).
    let key_row = |line: &str| {
        line.strip_prefix("  ").and_then(|rest| rest.strip_prefix(name.as_str())).is_some_and(|rest| {
            let rest = rest.strip_prefix(name.as_str()).or_else(|| rest.strip_prefix(['.', 'l', 'm', ',', 'i', 'r', 'h', 'u', 'v']));
            rest.is_some_and(|rest| rest.starts_with(' '))
        })
    };
    rendered.split_inclusive('\n').map(|line| {
        match line.trim_end() {
            "rsh <host>" | "menus" | "auth file" => {
                format!("{}{}", paint(line.trim_end(), console::Style::new().cyan().bold()), if line.ends_with('\n') { "\n" } else { "" })
            }
            heading if heading.starts_with("keys in a session (") => {
                format!("{}{}", paint(heading, console::Style::new().cyan().bold()), if line.ends_with('\n') { "\n" } else { "" })
            }
            _ if key_row(line) => {
                let key = line.split_whitespace().next().unwrap_or("");
                line.replacen(key, &paint(key, console::Style::new().yellow().bold()), 1)
            }
            _ => line.to_string(),
        }
    }).collect()
}

pub const DEFAULT_PORT: u16 = 2222;

pub fn main() -> i32 {
    let args: Vec<String> = env::args().skip(1).collect();
    let tty = crate::pty::is_tty(0) && crate::pty::is_tty(1);
    let mut input = Keys::Fd;
    match session(&args, &mut input, &mut io::stdout(), tty) {
        Ok(code) => code,
        Err(err) => {
            let _ = writeln!(io::stderr(), "{} {err}", paint("rsh:", console::Style::new().red().bold()));
            2
        }
    }
}

/// Runs the CLI without a tty: menus read numbered lines, and whatever
/// stdin remains is typed into the session.
pub fn run(args: &[String], stdin: &mut impl BufRead, stdout: &mut impl Write) -> Result<i32, String> {
    let mut input = Keys::Lines(Box::new(stdin));
    session(args, &mut input, stdout, false)
}

enum Keys<'a> {
    /// Unbuffered reads of fd 0, so nothing meant for the session is
    /// swallowed by a menu.
    Fd,
    Lines(Box<dyn BufRead + 'a>),
}

impl Keys<'_> {
    fn byte(&mut self) -> Result<Option<u8>, String> {
        let mut byte = [0u8; 1];
        let n = match self {
            Keys::Fd => {
                let n = unsafe { libc::read(0, byte.as_mut_ptr().cast(), 1) };
                if n < 0 {
                    return Err(io::Error::last_os_error().to_string());
                }
                n as usize
            }
            Keys::Lines(reader) => reader.read(&mut byte).map_err(|err| err.to_string())?,
        };
        Ok(if n == 0 { None } else { Some(byte[0]) })
    }

    fn rest(&mut self) -> Vec<u8> {
        let mut rest = Vec::new();
        if let Keys::Lines(reader) = self {
            let _ = reader.read_to_end(&mut rest);
        }
        rest
    }
}

const AFTER_HELP: &str = "\
rsh <host>
  The host is set up over ssh when there is no token for it, when its
  server does not answer, or when it runs another build than this rsh:
  this build is copied there (a binary for its platform comes from
  ~/.rsh/dist, see scripts/dist.sh), its server is upgraded in place, or
  replaced if it cannot hand over, and the token is saved locally.
  With --peer the server is used as it is.
  When the host has live sessions, a menu offers them and a new session.
  rsh <host> <name> opens or resumes the session called <name>; a new
  session without a name gets the first free remote-<n>. The name and
  host show at the top right (orange while {k} waits for a command).
  rsh <host> <name> --tmux joins the host's tmux session <name> (made if
  missing, first free remote-<n> without a name); detaching in tmux or {k}.
  leaves it running in tmux and ends the rsh session.
  rsh ls and {k}l list rsh sessions and tmux sessions together.

keys in a session {where}
  {k}.             detach; the session keeps running (in a tmux session:
                 leave tmux; the tmux session keeps running)
  {k}l             sessions of every known host; Up/Down and Enter switch
                 to one, q closes
  {k}v             paste a local clipboard image as a remote path
  {k}u             upload a local file and insert its remote path
  {k}m             rename the current rsh or tmux session
  {k},             settings; arrows move/change, Enter activates, Esc closes
                 also {k} then Cmd+, when the terminal forwards CSI 44;9u
  {k}i             toggle frame diff inspect (green moved, amber cells, red row, gray idle)
  {k}r             repaint the screen from the server
  {k}h             these keys
  {k}{k}             send {k}
  {k}, sets another escape key, used at once and saved as escape_key in
  ~/.rsh/config.yaml (escape_key: none there disables it). RSH_ESCAPE_KEY
  sets this rsh's key over it; empty disables it.
  A control key (e.g. Ctrl-^, RSH_ESCAPE_KEY=$'\\x1e') works anywhere,
  not only at the start of a line.

menus
  Up/Down move and wrap at either end, typing filters, Enter selects,
  Space previews a session, Tab refreshes rsh ls, m renames, Esc cancels.
  Sessions with the shortest idle time come first.
  rsh ls groups rows under each host, numbered from 1 per host; picking
  a host line goes on as rsh <host> does. Without a tty a line with the
  number selects (<host> <number> when several hosts answer, <host>
  alone for the host line); an empty line takes the first session, q
  cancels.

auth file
  one \"host token [port]\" line per host
";

#[derive(Clone)]
struct Options {
    command: Sub,
    name: Option<String>,
    host: Option<String>,
    target: Option<String>,
    run: Vec<String>,
    /// Tokens this client holds for hosts (`host token [port]`).
    auth: PathBuf,
    /// Tokens this machine's server accepts; never the client's file, so a
    /// token handed out by one host cannot open a shell on another.
    authorized: PathBuf,
    client_name: Option<String>,
    peer: Option<String>,
    bind: Option<SocketAddr>,
    ssh: String,
    /// rsh on the remote host; default `~/.rsh/bin/rsh`.
    server: Option<String>,
    disconnect_timeout: Option<Duration>,
    history_limit: Option<usize>,
    local_forwards: Vec<Spec>,
    remote_forwards: Vec<Spec>,
    bench: Bench,
    /// Attach this session id (picked in `rsh ls`).
    attach_id: Option<u64>,
    /// Join the tmux session `name` instead of an rsh session.
    tmux: bool,
    /// `--compress`, over `compress` in the config.
    compress: Option<crate::config::Compress>,
    inspect: bool,
}

/// `rsh test` settings.
#[derive(Clone)]
struct Bench {
    size: (u16, u16),
    mb: usize,
    file: Option<PathBuf>,
    seconds: f64,
    /// `rsh test render` frames a second at most, 0 for no limit.
    fps: u16,
    /// Count the frames that reach this terminal (`rsh test render <host>`).
    count_frames: bool,
}

#[derive(Clone, PartialEq, Eq)]
enum Sub {
    HandoffFormat,
    Upgrade,
    Version,
    Connect,
    List,
    Notify,
    Event(String),
    Transfer(Transfer),
    Kill,
    Serve,
    Install,
    Bootstrap,
    TestRender,
    TestEmulator,
    TestSession,
}

#[derive(Clone, PartialEq, Eq, Subcommand)]
enum Transfer {
    /// Upload a file via SSH. Omit HOST with one known host
    #[command(override_usage = "rsh push [HOST] FILE [REMOTE]")]
    Push {
        #[arg(required = true, num_args = 1..=3, value_name = "[HOST] FILE [REMOTE]")]
        paths: Vec<String>,
    },
    /// Download a file via SSH. Omit HOST with one known host
    #[command(override_usage = "rsh pull [HOST] REMOTE [LOCAL]")]
    Pull {
        #[arg(required = true, num_args = 1..=3, value_name = "[HOST] REMOTE [LOCAL]")]
        paths: Vec<String>,
    },
    /// Download a trusted remote image or HTML file and open it locally
    #[command(override_usage = "rsh open [HOST] REMOTE")]
    Open {
        #[arg(required = true, num_args = 1..=2, value_name = "[HOST] REMOTE")]
        paths: Vec<String>,
    },
    /// Upload the local clipboard image and print its remote path
    Paste { host: Option<String> },
}

/// UDP remote shell: sessions stay on the server across disconnects.
#[derive(Parser)]
#[command(name = "rsh", disable_version_flag = true, after_help = AFTER_HELP, override_usage = USAGE, styles = help_styles())]
struct Cli {
    #[command(subcommand)]
    command: Option<CliCommand>,
    /// Open or resume a shell on this host
    host: Option<String>,
    /// Session to open or resume [default: the only one, a menu, or a new
    /// remote-<n>]
    #[arg(value_name = "NAME", conflicts_with = "name")]
    session: Option<String>,
    /// Run this in a new session; rsh exits with its status
    #[arg(last = true, value_name = "COMMAND")]
    run: Vec<String>,
    /// Session name to create or resume
    #[arg(long)]
    name: Option<String>,
    /// Join the host's tmux session NAME (tmux new-session -A); {k}. leaves it
    #[arg(long, conflicts_with = "run")]
    tmux: bool,
    /// Compress the session's output: always (any link), adaptive (slow or
    /// far links), none; over `compress` in ~/.rsh/config.yaml (always)
    #[arg(long, value_name = "MODE", value_parser = parse_compress)]
    compress: Option<crate::config::Compress>,
    /// Show header stats (fps, RTT, KB/s) and frame diff tint ({k}i toggles diff)
    #[arg(long)]
    inspect: bool,
    /// Forward a local port to host:port as seen from the server
    #[arg(short = 'L', value_name = "[bind:]port:host:port", value_parser = Spec::parse)]
    local: Vec<Spec>,
    /// Forward a server port to host:port as seen from here
    #[arg(short = 'R', value_name = "[bind:]port:host:port", value_parser = Spec::parse)]
    remote: Vec<Spec>,
    /// Tokens this client holds [env: RSH_AUTH] [default: ~/.rsh/known]
    #[arg(long, global = true, value_name = "FILE")]
    auth: Option<PathBuf>,
    /// serve/bootstrap: tokens the server accepts [default: ~/.rsh/authorized]
    #[arg(long, global = true, value_name = "FILE")]
    authorized: Option<PathBuf>,
    /// Server address [default: <host>:2222]
    #[arg(long, global = true, env = "RSH_PEER", value_name = "HOST:PORT")]
    peer: Option<String>,
    /// ssh used for host setup and file transfers
    #[arg(long, global = true, default_value = "ssh", value_name = "COMMAND")]
    ssh: String,
    /// rsh on the remote host [default: ~/.rsh/bin/rsh]
    #[arg(long, global = true, value_name = "PATH")]
    server: Option<String>,
    /// serve/bootstrap: listen address [default: 0.0.0.0:2222]
    #[arg(long, global = true, value_name = "IP:PORT")]
    bind: Option<SocketAddr>,
    /// serve: end sessions without a client for this many seconds; by
    /// default detached sessions are kept until they exit
    #[arg(long, global = true, value_name = "SECONDS")]
    disconnect_timeout: Option<u64>,
    /// bootstrap: the client the token is for
    #[arg(long, global = true, hide = true)]
    client: Option<String>,
    /// Print the version
    #[arg(short = 'V', long)]
    version: bool,
    #[arg(long, hide = true)]
    handoff_format: bool,
}

#[derive(Subcommand)]
enum CliCommand {
    /// List sessions on known hosts, then pick one
    Ls { host: Option<String> },
    #[command(flatten)]
    Transfer(Transfer),
    /// Watch task events across known hosts and press Enter to resume
    Notify { host: Option<String> },
    /// Report a task event from inside a remote session or agent hook
    Event {
        #[arg(value_parser = ["running", "waiting", "completed", "failed"])]
        state: String,
    },
    /// End a session
    Kill {
        host: String,
        /// Session id or name
        target: String,
    },
    /// Run the UDP server in the foreground
    Serve {
        /// Scrollback lines kept per session (0..=500000; over `history_limit` in ~/.rsh/config.yaml)
        #[arg(long, value_name = "LINES")]
        history_limit: Option<usize>,
        #[command(subcommand)]
        action: Option<ServeAction>,
    },
    /// Start a server if needed and print its token
    Bootstrap,
    /// Measure how fast sessions run
    Test {
        #[command(subcommand)]
        what: TestCommand,
    },
}

#[derive(Subcommand)]
enum TestCommand {
    /// Draw an ASCII-art animation on this terminal as fast as it takes it
    /// and report frames per second and bytes per second; run inside an rsh
    /// session to test the whole way to the terminal
    Render {
        /// Draw on that host, in a session shown here: the frames take the
        /// whole way, and this terminal's count of them is reported too
        host: Option<String>,
        /// How long to draw
        #[arg(long, default_value_t = 5.0, value_parser = parse_seconds)]
        seconds: f64,
        /// Frames a second at most; 0 draws as fast as everything on the
        /// way takes them
        #[arg(long, default_value_t = 30, value_parser = clap::value_parser!(u16).range(0..=1000))]
        fps: u16,
    },
    /// Time this build's terminal emulator on typical output: input
    /// throughput and the repaint an attaching client gets
    Emulator {
        /// Terminal size
        #[arg(long, default_value = "120x40", value_parser = parse_size)]
        size: (u16, u16),
        /// MiB of each generated workload
        #[arg(long, default_value_t = 8, value_parser = clap::value_parser!(u16).range(1..=1024))]
        mb: u16,
        /// Time this recorded output instead (e.g. from `script`)
        #[arg(long, value_name = "FILE")]
        file: Option<PathBuf>,
    },
    /// Time a session on a host already set up: request round trips and
    /// bulk output from a new session
    Session {
        host: String,
        /// MiB of output
        #[arg(long, default_value_t = 16, value_parser = clap::value_parser!(u16).range(1..=4096))]
        mb: u16,
    },
}

fn parse_compress(text: &str) -> Result<crate::config::Compress, String> {
    crate::config::Compress::from_name(text).ok_or(format!("compress must be adaptive, always or none, not `{text}`"))
}

fn parse_seconds(text: &str) -> Result<f64, String> {
    text.parse::<f64>().ok().filter(|s| (0.1..=3600.0).contains(s)).ok_or(format!("seconds must be 0.1 to 3600, not {text}"))
}

fn parse_size(text: &str) -> Result<(u16, u16), String> {
    let (cols, rows) = text.split_once('x').ok_or("size is COLSxROWS")?;
    let parse = |n: &str| n.parse::<u16>().ok().filter(|n| (2..=1000).contains(n)).ok_or(format!("bad size {text}"));
    Ok((parse(cols)?, parse(rows)?))
}

#[derive(Subcommand)]
enum ServeAction {
    /// Start the server when this user logs in (macOS); if one is running,
    /// upgrade it in place instead
    Install,
    /// Make the running server exec the binary at its path again; sessions
    /// and clients carry on
    Upgrade,
}

const USAGE: &str = "rsh
       rsh [OPTIONS] <HOST> [NAME] [-- <COMMAND>...]
       rsh <ls|notify|event|push|pull|paste|open|kill|serve|bootstrap|test> ...";

pub(crate) fn is_serve_command(args: &[String]) -> bool {
    Options::parse(args).is_ok_and(|opts| opts.command == Sub::Serve)
}

impl Options {
    fn parse(args: &[String]) -> Result<Self, clap::Error> {
        Self::parse_inner(args, true)
    }

    fn parse_inner(args: &[String], allow_rewrite: bool) -> Result<Self, clap::Error> {
        // `rsh <host> <subcmd>` (e.g. `rsh box serve`, `rsh box --tmux ls`,
        // `rsh box kill`, `rsh box test`) names a session after a subcommand;
        // clap would parse the second positional word as a subcommand (and
        // fail on `kill`/`test` before returning). Rewrite the second positional
        // word to `--name=<word>` once before parsing when the first positional
        // word is not itself a subcommand.
        if allow_rewrite {
            const SUBCOMMANDS: &[&str] = &["ls", "kill", "serve", "bootstrap", "test", "notify", "event", "push", "pull", "open", "paste"];
            let mut pos = 0usize;
            let mut first_is_subcmd = false;
            let mut i = 0;
            while i < args.len() {
                let a = args[i].as_str();
                if a == "--" {
                    break;
                }
                if a.starts_with('-') {
                    if matches!(
                        a,
                        "-n" | "--name"
                            | "-L"
                            | "-R"
                            | "--auth"
                            | "--authorized"
                            | "--client"
                            | "--peer"
                            | "--bind"
                            | "--ssh"
                            | "--server"
                            | "--disconnect-timeout"
                            | "--compress"
                    ) {
                        i += 2;
                    } else {
                        i += 1;
                    }
                    continue;
                }
                if pos == 0 {
                    first_is_subcmd = SUBCOMMANDS.contains(&a);
                    pos = 1;
                    i += 1;
                    continue;
                }
                if !first_is_subcmd && SUBCOMMANDS.contains(&a) {
                    let mut named = args.to_vec();
                    named[i] = format!("--name={a}");
                    return Self::parse_inner(&named, false);
                }
                break;
            }
        }
        let cli = Cli::try_parse_from(std::iter::once("rsh".to_string()).chain(args.iter().cloned()))?;
        // RSH_AUTH as RSH_PEER: an empty value means unset.
        let auth = cli.auth.or_else(|| env::var_os("RSH_AUTH").filter(|v| !v.is_empty()).map(PathBuf::from));
        let bench = match &cli.command {
            Some(CliCommand::Test { what: TestCommand::Emulator { size, mb, file } }) => {
                Bench { size: *size, mb: usize::from(*mb), file: file.clone(), seconds: 0.0, fps: 0, count_frames: false }
            }
            Some(CliCommand::Test { what: TestCommand::Render { seconds, fps, .. } }) => {
                Bench { size: (0, 0), mb: 0, file: None, seconds: *seconds, fps: *fps, count_frames: false }
            }
            Some(CliCommand::Test { what: TestCommand::Session { mb, .. } }) => {
                Bench { size: (120, 40), mb: usize::from(*mb), file: None, seconds: 0.0, fps: 0, count_frames: false }
            }
            _ => Bench { size: (120, 40), mb: 0, file: None, seconds: 0.0, fps: 0, count_frames: false },
        };
        let history_limit = match &cli.command {
            Some(CliCommand::Serve { history_limit, .. }) => *history_limit,
            _ => None,
        };
        if let Some(limit) = history_limit {
            if limit > crate::terminal::MAX_SCROLLBACK_LIMIT {
                return Err(clap::Error::raw(
                    clap::error::ErrorKind::ValueValidation,
                    format!(
                        "--history-limit must be at most {}",
                        crate::terminal::MAX_SCROLLBACK_LIMIT
                    ),
                ));
            }
        }
        let (command, host, target) = match cli.command {
            _ if cli.version => (Sub::Version, None, None),
            _ if cli.handoff_format => (Sub::HandoffFormat, None, None),
            None if args.is_empty() => (Sub::List, None, None),
            None => (Sub::Connect, cli.host, None),
            Some(CliCommand::Transfer(action)) => (Sub::Transfer(action), None, None),
            Some(CliCommand::Notify { host }) => (Sub::Notify, host, None),
            Some(CliCommand::Event { state }) => (Sub::Event(state), None, None),
            Some(CliCommand::Ls { host }) => (Sub::List, host, None),
            Some(CliCommand::Kill { host, target }) => (Sub::Kill, Some(host), Some(target)),
            Some(CliCommand::Serve { action: None, .. }) => (Sub::Serve, None, None),
            Some(CliCommand::Serve { action: Some(ServeAction::Install), .. }) => (Sub::Install, None, None),
            Some(CliCommand::Serve { action: Some(ServeAction::Upgrade), .. }) => (Sub::Upgrade, None, None),
            Some(CliCommand::Bootstrap) => (Sub::Bootstrap, None, None),
            Some(CliCommand::Test { what: TestCommand::Render { ref host, .. } }) => (Sub::TestRender, host.clone(), None),
            Some(CliCommand::Test { what: TestCommand::Emulator { .. } }) => (Sub::TestEmulator, None, None),
            Some(CliCommand::Test { what: TestCommand::Session { ref host, .. } }) => (Sub::TestSession, Some(host.clone()), None),
        };

        Ok(Options {
            command,
            name: cli.name.or(cli.session),
            host,
            target,
            run: cli.run,
            auth: auth.unwrap_or_else(|| home().join(".rsh").join("known")),
            authorized: cli.authorized.unwrap_or_else(|| home().join(".rsh").join("authorized")),
            client_name: cli.client,
            peer: cli.peer.filter(|p| !p.is_empty()),
            bind: cli.bind,
            ssh: cli.ssh,
            server: cli.server,
            disconnect_timeout: cli.disconnect_timeout.map(Duration::from_secs),
            history_limit,
            local_forwards: cli.local,
            remote_forwards: cli.remote,
            bench,
            attach_id: None,
            tmux: cli.tmux,
            compress: cli.compress,
            inspect: cli.inspect,
        })
    }
}

fn home() -> PathBuf {
    env::var_os("HOME").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("."))
}

fn session(args: &[String], keys: &mut Keys, stdout: &mut dyn Write, tty: bool) -> Result<i32, String> {
    let opts = match Options::parse(args) {
        Ok(opts) => opts,
        Err(err) if matches!(err.kind(), clap::error::ErrorKind::DisplayHelp | clap::error::ErrorKind::DisplayHelpOnMissingArgumentOrSubcommand) => {
            write!(stdout, "{}", help_text(&err, current_escape_key())).map_err(|err| err.to_string())?;
            return Ok(0);
        }
        Err(err) => return Err(err.render().to_string().trim_start_matches("error: ").trim_end().to_string()),
    };
    match opts.command {
        Sub::Serve => run_serve(&opts, stdout),
        Sub::Upgrade => upgrade_server(&opts, stdout).map(|_| 0),
        Sub::HandoffFormat => {
            writeln!(stdout, "rsh-handoff {}", crate::server::HANDOFF_FORMAT).map_err(|err| err.to_string())?;
            Ok(0)
        }
        Sub::Version => {
            writeln!(stdout, "{}", crate::version::describe()).map_err(|err| err.to_string())?;
            Ok(0)
        }
        Sub::Install => install_launch_agent(&opts, stdout).map(|_| 0),
        Sub::Bootstrap => bootstrap(&opts, stdout).map(|_| 0),
        Sub::List => {
            crate::release::upgrade_and_rerun(&home(), args);
            list_and_attach(&opts, keys, stdout, tty)
        }
        Sub::Transfer(ref action) => {
            let one_host = || -> Result<String, String> {
                let hosts = load_store(&opts.auth)?.hosts();
                if let [host] = hosts.as_slice() { Ok(host.clone()) } else { Err("specify an SSH host before the file name".into()) }
            };
            let result = match action {
                Transfer::Paste { host } => {
                    let host = host.clone().map_or_else(one_host, Ok)?;
                    crate::transfer::paste(&opts.ssh, &host, None, false)
                }
                Transfer::Push { paths } | Transfer::Pull { paths } | Transfer::Open { paths } => {
                    let (host, src, dst) = match paths.as_slice() {
                        [src] => (one_host()?, src, None),
                        [host, src, rest @ ..] => (host.clone(), src, rest.first().map(String::as_str)),
                        _ => return Err("file name required".into()),
                    };
                    if matches!(action, Transfer::Push { .. }) {
                        crate::transfer::push(&opts.ssh, &host, src, dst)
                    } else {
                        crate::transfer::pull(&opts.ssh, &host, src, dst, matches!(action, Transfer::Open { .. }))
                    }
                }
            }.map_err(|e| e.to_string())?;
            writeln!(stdout, "{}", printable(&result)).map_err(|e| e.to_string())?;
            Ok(0)
        }
        Sub::Notify => notify(&opts, keys, stdout, tty),
        Sub::Event(ref state) => {
            write!(stdout, "\x1b]9;rsh:{state}\x07").map_err(|e| e.to_string())?;
            Ok(0)
        }
        Sub::Kill => kill(&opts, stdout),
        Sub::TestRender => match opts.host.clone() {
            None => crate::bench::live(opts.bench.seconds, f64::from(opts.bench.fps), stdout).map(|_| 0).map_err(|err| err.to_string()),
            // A command session on the host, set up and kept at this build
            // like any connect, whose frames this client counts.
            Some(host) => {
                let mut test = opts.clone();
                let bin = crate::remote::remote_bin(opts.server.as_deref());
                test.run = vec![format!("exec {bin} test render --seconds {} --fps {}", opts.bench.seconds, opts.bench.fps)];
                test.name = None;
                test.bench.count_frames = true;
                connect_host(&host, &test, keys, stdout, tty)
            }
        },
        Sub::TestEmulator => crate::bench::emulator(opts.bench.size, opts.bench.mb, opts.bench.file.as_deref(), stdout)
            .map(|_| 0)
            .map_err(|err| err.to_string()),
        Sub::TestSession => {
            let host = opts.host.clone().unwrap_or_default();
            let store = load_store(&opts.auth)?;
            let token = store.token(&host).ok_or("no token for this host; connect once with rsh <host>")?;
            let peer = peer_for(&host, &store, &opts)?;
            crate::bench::session(&host, peer, &Key::from_token(token), opts.bench.mb, stdout).map(|_| 0)
        }
        Sub::Connect => {
            let host = opts.host.clone().ok_or("host required; see rsh --help")?;
            crate::release::upgrade_and_rerun(&home(), args);
            connect_host(&host, &opts, keys, stdout, tty)
        }
    }
}

fn resolve_peer(text: &str) -> Result<SocketAddr, String> {
    let addrs: Vec<SocketAddr> = text
        .to_socket_addrs()
        .map_err(|err| format!("cannot resolve {text}: {err}"))?
        .collect();
    addrs
        .iter()
        .copied()
        .find(SocketAddr::is_ipv4)
        .or_else(|| addrs.first().copied())
        .ok_or_else(|| format!("cannot resolve {text}"))
}

fn ssh_host(host: &str) -> &str {
    host.rsplit('@').next().unwrap_or(host)
}

fn peer_for(host: &str, store: &AuthStore, opts: &Options) -> Result<SocketAddr, String> {
    peer_of(host, store, &opts.ssh, opts.peer.as_deref())
}

fn peer_of(host: &str, store: &AuthStore, ssh: &str, peer: Option<&str>) -> Result<SocketAddr, String> {
    if let Some(peer) = peer {
        return resolve_peer(peer);
    }
    let port = store.port(host).unwrap_or(DEFAULT_PORT);
    // The same address ssh reaches, so a `Host` alias with a `HostName`
    // in ~/.ssh/config works for the UDP session too.
    let name = crate::remote::Ssh::new(ssh, host, None)
        .hostname()
        .unwrap_or_else(|| ssh_host(host).to_string());
    let addr = if name.contains(':') && !name.starts_with('[') {
        format!("[{name}]:{port}")
    } else {
        format!("{name}:{port}")
    };
    resolve_peer(&addr)
}

fn loopback_for(bind: SocketAddr) -> SocketAddr {
    if bind.ip().is_unspecified() {
        if bind.is_ipv6() {
            SocketAddr::from(([0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1], bind.port()))
        } else {
            SocketAddr::from(([127, 0, 0, 1], bind.port()))
        }
    } else {
        bind
    }
}

fn load_store(path: &Path) -> Result<AuthStore, String> {
    match AuthStore::load(path) {
        Ok(store) => Ok(store),
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(AuthStore::new()),
        Err(err) => Err(format!("{}: {err}", path.display())),
    }
}

fn run_serve(opts: &Options, stdout: &mut dyn Write) -> Result<i32, String> {
    let store = load_store(&opts.authorized)?;
    let bind = opts.bind.unwrap_or_else(|| SocketAddr::from(([0, 0, 0, 0], DEFAULT_PORT)));
    let exe = env::current_exe().map_err(|err| err.to_string())?;
    crate::upgrade::install_handler();
    crate::upgrade::unblock_request();
    let history_limit = opts.history_limit.unwrap_or_else(|| {
        crate::config::Config::load(&home().join(".rsh/config.yaml"))
            .unwrap_or_default()
            .history_limit
    });
    let (server, resumed) = Server::serve_process(
        bind,
        &store,
        opts.authorized.clone(),
        opts.disconnect_timeout,
        history_limit,
        exe.clone(),
    )
        .map_err(|err| format!("bind {bind}: {err}"))?;
    let pidfile = crate::upgrade::pidfile(&opts.authorized, server.addr().port());
    if let Err(err) = crate::upgrade::write_pidfile(&pidfile, &exe) {
        let _ = writeln!(io::stderr(), "rsh: {}: {err}", pidfile.display());
    }
    let version = env!("CARGO_PKG_VERSION");
    if resumed > 0 {
        writeln!(stdout, "rsh {version} serving {} (upgraded, kept {resumed} sessions)", server.addr())
    } else {
        writeln!(stdout, "rsh {version} serving {}", server.addr())
    }
    .map_err(|err| err.to_string())?;
    stdout.flush().map_err(|err| err.to_string())?;
    loop {
        thread::sleep(Duration::from_secs(24 * 60 * 60));
    }
}

/// Run over ssh by a client during onboarding: makes sure a token exists
/// and that a server of this very build answers on the port, upgrading a
/// running server in place when it can hand over its sessions and replacing
/// it otherwise, then prints `RSH CONNECT <port> <token>`. Diagnostics go
/// to stderr; stdout carries only that line.
fn bootstrap(opts: &Options, stdout: &mut dyn Write) -> Result<(), String> {
    let _lock = BootstrapLock::take(&opts.authorized)?;
    let mut store = load_store(&opts.authorized)?;
    // One token per client, so one can be revoked by deleting its line.
    let client: String = opts
        .client_name
        .as_deref()
        .unwrap_or("manual")
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || "@._-".contains(*c))
        .take(64)
        .collect();
    let name = format!("client:{client}");
    let name = name.as_str();
    let (token, fresh) = match store.token(name) {
        Some(token) => (token.to_string(), false),
        None => {
            let token = new_token();
            store.insert(name, token.clone());
            store.save(&opts.authorized).map_err(|err| err.to_string())?;
            (token, true)
        }
    };
    // A client sets the host up without `--bind`: keep the address the
    // user's server already has instead of widening it to every network.
    let bind = opts.bind.unwrap_or_else(|| kept_bind(&home(), &opts.authorized, DEFAULT_PORT));
    let local = loopback_for(bind);
    let key = Key::from_token(&token);
    let mut log = io::stderr();
    // A running server re-reads the auth file every two seconds, so a token
    // written just now needs a little longer before it is known.
    let wait = if fresh { Duration::from_millis(4500) } else { Duration::from_millis(1500) };
    let server = net::list_with_server(local, &key, wait).ok().map(|(_, line)| line);
    match server.as_deref().map(crate::version::parse) {
        Some(Some(remote)) if crate::version::need(Some(&remote)) == crate::version::Need::Nothing => {}
        Some(found) => {
            // Another build answers. The upgrade that keeps sessions works
            // when it reads our handoff format and runs from this binary's
            // path; it is checked again afterwards.
            // Only the server just checked to be ours (port, auth file and
            // this address) is signalled, not whatever the pidfile names later.
            let every = SocketAddr::new(std::net::Ipv4Addr::UNSPECIFIED.into(), bind.port());
            let running = pidfile_server(&home(), &opts.authorized, bind.port())
                .filter(|(_, args)| crate::upgrade::serve_bind(args).unwrap_or(every) == bind)
                .map(|(server, _)| server)
                .filter(|server| {
                    env::current_exe().ok().and_then(|me| fs::canonicalize(me).ok()) == fs::canonicalize(&server.exe).ok()
                });
            let handoff = found.as_ref().and_then(|r| r.handoff);
            let mut upgraded = false;
            if let Some(server) = running.filter(|_| handoff == Some(crate::server::HANDOFF_FORMAT)) {
                let mut quiet = Vec::new();
                let pidfile = crate::upgrade::pidfile(&opts.authorized, bind.port());
                upgraded = upgrade_running(server, &pidfile, &mut quiet).is_ok()
                    && net::list_with_server(local, &key, Duration::from_secs(2))
                        .ok()
                        .and_then(|(_, line)| crate::version::parse(&line))
                        .is_some_and(|r| crate::version::need(Some(&r)) == crate::version::Need::Nothing);
            }
            if upgraded {
                let _ = writeln!(log, "rsh: server upgraded in place; sessions kept");
            } else {
                check_bindable(bind)?;
                let _ = writeln!(log, "rsh: replacing the rsh server on port {} (its sessions end)", bind.port());
                stop_servers(opts, bind, true)?;
                start_server(opts, bind, &key)?;
            }
        }
        None => {
            // Nothing answers with our token: another build, or none, may hold
            // the port. A server of this protocol is left alone.
            check_bindable(bind)?;
            stop_servers(opts, bind, false)?;
            start_server(opts, bind, &key)?;
        }
    }
    if let Ok(exe) = env::current_exe() {
        let shell = env::var("SHELL").unwrap_or_else(|_| "/bin/sh".to_string());
        if let Some(note) = link_on_path(&home(), &exe, &shell) {
            writeln!(stdout, "RSH NOTE {note}").map_err(|err| err.to_string())?;
        }
    }
    writeln!(stdout, "RSH CONNECT {} {token}", bind.port()).map_err(|err| err.to_string())?;
    Ok(())
}

/// Where `bootstrap` serves `port` when not given an address: where this
/// user's server for that port and auth file listens now, else where
/// `rsh serve install` set it to listen, else every address. A server bound
/// to one network (a VPN, loopback) stays there across setups and updates.
fn kept_bind(home: &Path, auth: &Path, port: u16) -> SocketAddr {
    let running = serve_args(home, auth, port);
    choose_bind(running.as_deref(), launch_agent_bind(home, auth), port)
}

/// The command line of this user's `rsh serve` for `port` and `auth`: the
/// one its pidfile names, else one found among this user's processes (a
/// server whose pidfile is gone, or from a build that wrote none).
fn serve_args(home: &Path, auth: &Path, port: u16) -> Option<Vec<String>> {
    if let Some((_, args)) = pidfile_server(home, auth, port) {
        return Some(args);
    }
    let me = std::process::id() as i32;
    crate::upgrade::own_pids()
        .into_iter()
        .filter(|&pid| pid != me)
        .find_map(|pid| crate::upgrade::process_args(pid).filter(|args| serves(pid, args, home, auth, port)))
}

/// The server the pidfile for `port` and `auth` names, if that process is
/// an `rsh serve` of that port and auth file: a stale pidfile may name a
/// pid another server has since taken, which must not be read or signalled.
fn pidfile_server(home: &Path, auth: &Path, port: u16) -> Option<(crate::upgrade::Running, Vec<String>)> {
    let server = crate::upgrade::running(&crate::upgrade::pidfile(auth, port))?;
    let args = crate::upgrade::process_args(server.pid)?;
    serves(server.pid, &args, home, auth, port).then_some((server, args))
}

/// The working directory of a process: `/proc` on Linux, the kernel's
/// process info on macOS (no tool on `PATH` needed).
pub(crate) fn process_cwd(pid: i32) -> Option<PathBuf> {
    if let Ok(path) = fs::read_link(format!("/proc/{pid}/cwd")) {
        return Some(path);
    }
    #[cfg(target_os = "macos")]
    {
        use std::os::unix::ffi::OsStrExt;
        let mut info: libc::proc_vnodepathinfo = unsafe { std::mem::zeroed() };
        let size = std::mem::size_of::<libc::proc_vnodepathinfo>() as i32;
        let got = unsafe {
            libc::proc_pidinfo(pid, libc::PROC_PIDVNODEPATHINFO, 0, std::ptr::addr_of_mut!(info).cast(), size)
        };
        if got != size {
            return None;
        }
        // `vip_path` is a NUL-terminated path in a [[c_char; 32]; 32] buffer.
        let raw: &[u8] = unsafe {
            std::slice::from_raw_parts(info.pvi_cdir.vip_path.as_ptr().cast(), 32 * 32)
        };
        let path = &raw[..raw.iter().position(|&b| b == 0)?];
        (!path.is_empty()).then(|| PathBuf::from(std::ffi::OsStr::from_bytes(path)))
    }
    #[cfg(not(target_os = "macos"))]
    None
}

/// Whether process `pid`, with command line `args`, is an `rsh serve` for
/// `port` and `auth`. A relative auth argument is resolved against that
/// process's working directory; if that cannot be read, it does not count.
fn serves(pid: i32, args: &[String], home: &Path, auth: &Path, port: u16) -> bool {
    use crate::upgrade::{is_rsh_serve, serve_authorized, serve_port};
    if !is_rsh_serve(args) || serve_port(args, DEFAULT_PORT) != port {
        return false;
    }
    let canonical = fs::canonicalize(auth).ok();
    let same = |path: &Path| {
        let path = if path.is_relative() {
            match process_cwd(pid) {
                Some(cwd) => cwd.join(path),
                None => return false,
            }
        } else {
            path.to_path_buf()
        };
        path == auth || canonical.is_some() && fs::canonicalize(&path).ok() == canonical
    };
    let default = home.join(".rsh").join("authorized");
    if args.len() > 1 {
        // Separate arguments (`/proc`): the auth argument, exactly.
        return same(&serve_authorized(args).unwrap_or(default));
    }
    // Legacy single-line process titles have no argument boundaries.
    // Only strip the timeout appended by start_server.
    let line = args.join(" ");
    let Some(at) = line.find(" --authorized") else {
        return same(&default);
    };
    let rest = &line[at + " --authorized".len()..];
    let Some(value) = rest.strip_prefix('=').or_else(|| rest.strip_prefix(' ')) else {
        return false;
    };
    let path = value.rsplit_once(" --disconnect-timeout ")
        .filter(|(_, seconds)| seconds.parse::<u64>().is_ok())
        .map_or(value, |(path, _)| path);
    same(Path::new(path))
}

/// Fails when `bind` names an address this host cannot serve on now (a VPN
/// that is down, an interface that is gone), before anything is stopped:
/// rsh neither widens to every address nor leaves the user with no server.
/// The probe uses another port, so the running server does not get in the way.
fn check_bindable(bind: SocketAddr) -> Result<(), String> {
    let mut probe = bind; // keeps an IPv6 scope
    probe.set_port(0);
    match std::net::UdpSocket::bind(probe) {
        // No free ephemeral port: says nothing about the address itself.
        Ok(_) => Ok(()),
        Err(err) if err.kind() == ErrorKind::AddrInUse => Ok(()),
        Err(err) => Err(format!("cannot serve on {bind}: {err}; bring that address up, or run bootstrap with --bind")),
    }
}

/// `running`: the command line of the server serving `port` now.
fn choose_bind(running: Option<&[String]>, launch_agent: Option<SocketAddr>, port: u16) -> SocketAddr {
    let every = SocketAddr::from(([0, 0, 0, 0], port));
    match running {
        Some(args) => crate::upgrade::serve_bind(args).unwrap_or(every),
        None => launch_agent.filter(|bind| bind.port() == port).unwrap_or(every),
    }
}

/// The `--bind` of the LaunchAgent `rsh serve install` writes, when it
/// serves `auth`.
fn launch_agent_bind(home: &Path, auth: &Path) -> Option<SocketAddr> {
    let text = fs::read_to_string(home.join("Library/LaunchAgents/com.rsh.serve.plist")).ok()?;
    let strings: Vec<String> = text
        .split("<string>")
        .skip(1)
        .filter_map(|part| part.split_once("</string>"))
        .map(|(value, _)| value.replace("&lt;", "<").replace("&gt;", ">").replace("&amp;", "&"))
        .collect();
    let after = |flag: &str| strings.iter().position(|s| s == flag).and_then(|i| strings.get(i + 1));
    let same_auth = after("--authorized").is_some_and(|path| {
        let path = Path::new(path);
        path == auth || fs::canonicalize(path).ok().is_some_and(|p| fs::canonicalize(auth).ok() == Some(p))
    });
    same_auth.then(|| after("--bind")?.parse().ok()).flatten()
}

/// Makes `rsh` a command in the user's shells here: a link in
/// `~/.local/bin`, which most login profiles put on PATH. Another program
/// already there is left alone. Returns a note when the user's login shell
/// still would not find this rsh.
fn link_on_path(home: &Path, exe: &Path, shell: &str) -> Option<String> {
    let dir = home.join(".local").join("bin");
    let link = dir.join("rsh");
    let real = fs::canonicalize(exe).ok()?;
    // Only the copy rsh manages (`~/.rsh/bin`), not a build run from elsewhere.
    if !real.starts_with(fs::canonicalize(home.join(".rsh")).ok()?) {
        return None;
    }
    let current = fs::canonicalize(&link).ok();
    if current.as_ref() != Some(&real) {
        match fs::symlink_metadata(&link) {
            // A link to nothing, e.g. a removed install, is replaced.
            Ok(meta) if meta.file_type().is_symlink() && current.is_none() => {
                let _ = fs::remove_file(&link);
            }
            Ok(_) => return Some(format!("{} is another program; this rsh is {}", link.display(), exe.display())),
            Err(_) => {}
        }
        if fs::create_dir_all(&dir).and_then(|_| std::os::unix::fs::symlink(exe, &link)).is_err() {
            return Some(format!("could not link {}; this rsh is {}", link.display(), exe.display()));
        }
    }
    // What a fresh login shell has on PATH, with a few seconds for its rc
    // files: started clean (only the login variables), in a session of its
    // own so it cannot take a terminal, and killed with all it started.
    let mut command = Command::new(shell);
    command
        .args(["-lic", "printf '\\nRSH-PATH:%s\\n' \"$PATH\""])
        .env_clear()
        .env("HOME", home)
        .env("SHELL", shell)
        .env("TERM", "dumb")
        .env("PATH", "/usr/local/bin:/usr/bin:/bin")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    for name in ["USER", "LOGNAME"] {
        if let Some(value) = env::var_os(name) {
            command.env(name, value);
        }
    }
    unsafe {
        use std::os::unix::process::CommandExt;
        command.pre_exec(|| {
            libc::setsid();
            Ok(())
        });
    }
    let mut child = command.spawn().ok()?;
    let stdout = child.stdout.take()?;
    let (send, receive) = std::sync::mpsc::channel();
    // Read on a thread up to the marker line: a background job of the rc
    // files may keep the pipe open after the shell has answered.
    thread::spawn(move || {
        for line in io::BufReader::new(stdout).lines().map_while(Result::ok) {
            if let Some(path) = line.strip_prefix("RSH-PATH:") {
                let _ = send.send(path.to_string());
                return;
            }
        }
    });
    let text = receive.recv_timeout(Duration::from_secs(3)).ok();
    unsafe {
        libc::kill(-(child.id() as i32), libc::SIGKILL);
    }
    let _ = child.wait();
    let path = text?;
    let real_dir = fs::canonicalize(&dir).ok();
    if path.split(':').any(|entry| fs::canonicalize(entry).ok() == real_dir) {
        return None;
    }
    Some(format!(
        "{} is not on PATH for {shell}; to run rsh there, add: export PATH=\"$HOME/.local/bin:$PATH\"",
        dir.display()
    ))
}

/// Serialises `rsh bootstrap` runs of one user, so two clients onboarding
/// at once do not replace each other's server or token.
struct BootstrapLock(PathBuf);

impl BootstrapLock {
    fn take(auth: &Path) -> Result<Self, String> {
        let dir = auth.parent().unwrap_or(Path::new(".")).join(".bootstrap.lock");
        if let Some(parent) = dir.parent() {
            let _ = net::private_dir(parent);
        }
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            match fs::create_dir(&dir) {
                Ok(()) => return Ok(Self(dir)),
                Err(err) if err.kind() == ErrorKind::AlreadyExists => {
                    let stale = fs::metadata(&dir)
                        .and_then(|m| m.modified())
                        .ok()
                        .and_then(|t| t.elapsed().ok())
                        .is_some_and(|age| age > Duration::from_secs(60));
                    if stale {
                        let _ = fs::remove_dir(&dir);
                    } else if Instant::now() > deadline {
                        return Err(format!("another rsh bootstrap holds {}", dir.display()));
                    } else {
                        thread::sleep(Duration::from_millis(100));
                    }
                }
                Err(err) => return Err(format!("{}: {err}", dir.display())),
            }
        }
    }
}

impl Drop for BootstrapLock {
    fn drop(&mut self) {
        let _ = fs::remove_dir(&self.0);
    }
}

fn serves_at(pid: i32, args: &[String], home: &Path, auth: &Path, bind: SocketAddr) -> bool {
    serves(pid, args, home, auth, bind.port()) && choose_bind(Some(args), None, bind.port()) == bind
}

/// Only stop the selected listener. Other addresses on the same port can
/// belong to independent servers, even when they share an auth file.
fn stop_servers(opts: &Options, bind: SocketAddr, same_protocol_too: bool) -> Result<(), String> {
    let me = std::process::id() as i32;
    let home = home();
    let port = bind.port();
    let mut pids = Vec::new();
    for pid in crate::upgrade::own_pids() {
        let Some(args) = crate::upgrade::process_args(pid) else {
            continue;
        };
        if pid == me || !serves_at(pid, &args, &home, &opts.authorized, bind) {
            continue;
        }
        let same_exe = crate::upgrade::process_exe(&args)
            .and_then(|p| fs::canonicalize(p).ok())
            .zip(env::current_exe().ok().and_then(|p| fs::canonicalize(p).ok()))
            .is_some_and(|(a, b)| a == b);
        let disk_replaced = !Path::new(&format!("/proc/{pid}/exe")).exists()
            && same_exe;
        let compatible = !disk_replaced
            && crate::upgrade::process_version(pid, &args)
                .and_then(|line| crate::version::parse(&line))
                .is_some_and(|r| r.protocol == Some(crate::version::PROTOCOL));
        if compatible && !same_protocol_too {
            return Err(format!(
                "port {port} is served by an rsh of this protocol (pid {pid}) that does not know this token; \
                 it may use another auth file than {}",
                opts.authorized.display()
            ));
        }
        pids.push(pid);
    }
    for &pid in &pids {
        unsafe {
            libc::kill(pid, libc::SIGTERM);
        }
    }
    let gone = |pid: &i32| unsafe { libc::kill(*pid, 0) } != 0;
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline && !pids.iter().all(gone) {
        thread::sleep(Duration::from_millis(50));
    }
    for pid in pids.iter().filter(|pid| !gone(pid)) {
        unsafe {
            libc::kill(*pid, libc::SIGKILL);
        }
    }
    Ok(())
}

/// Starts this binary as `rsh serve` in its own session and waits until it
/// answers, so the ssh that ran `bootstrap` can end.
fn start_server(opts: &Options, bind: SocketAddr, key: &Key) -> Result<(), String> {
    let local = loopback_for(bind);
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        match std::net::UdpSocket::bind(bind) {
            Ok(_) => break,
            // The address left this host (a VPN that is down): say so rather
            // than serve elsewhere, or wait for a server that cannot start.
            Err(err) if err.kind() == ErrorKind::AddrNotAvailable => {
                return Err(format!(
                    "cannot serve on {bind}: {err}; bring that address up, or run bootstrap with --bind"
                ));
            }
            Err(_) if Instant::now() < deadline => thread::sleep(Duration::from_millis(50)),
            Err(_) => break,
        }
    }
    let exe = env::current_exe().map_err(|err| err.to_string())?;
    let log_path = home().join(".rsh").join("serve.log");
    let _ = net::private_dir(&home().join(".rsh"));
    let log = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log_path)
        .map_err(|err| err.to_string())?;
    let mut command = Command::new(exe);
    command
        .args(["serve", "--bind", &bind.to_string(), "--authorized"])
        .arg(&opts.authorized)
        .stdin(Stdio::null())
        .stdout(log.try_clone().map_err(|err| err.to_string())?)
        .stderr(log);
    if let Some(limit) = opts.disconnect_timeout {
        command.args(["--disconnect-timeout", &limit.as_secs().to_string()]);
    }
    unsafe {
        use std::os::unix::process::CommandExt;
        command.pre_exec(|| {
            libc::setsid();
            Ok(())
        });
    }
    command.spawn().map_err(|err| format!("start server: {err}"))?;
    let deadline = Instant::now() + Duration::from_secs(5);
    while list_sessions_wait(local, key, Duration::from_millis(300)).is_err() {
        if Instant::now() > deadline {
            return Err(format!("server did not start; see {}", log_path.display()));
        }
    }
    Ok(())
}

/// Brings the host to this client's build over ssh and saves the token its
/// server prints: installs or replaces rsh there when it is missing or
/// another build, and starts or upgrades the server.
fn onboard(host: &str, opts: &Options, store: &mut AuthStore, why: &str) -> Result<(), String> {
    let mut err = io::stderr();
    let ssh = crate::remote::Ssh::new(&opts.ssh, host, crate::remote::control_dir());
    let bin = crate::remote::remote_bin(opts.server.as_deref());
    let _ = writeln!(err, "rsh: {why}; setting up {host} over ssh");
    let probe = crate::remote::probe(&ssh, &bin).map_err(|e| format!("{host}: {e}"))?;
    let binary = crate::remote::plan(&probe, &home()).map_err(|e| format!("{host}: {e}"))?;
    if let Some(binary) = &binary {
        let what = match &probe.installed {
            None => "installing".to_string(),
            Some(old) => format!("replacing rsh {} {}", old.version, old.build.as_deref().unwrap_or("(old build)")),
        };
        let _ = writeln!(
            err,
            "rsh: {what} with rsh {} {} on {host} ({}, {} KiB)",
            crate::version::VERSION,
            crate::version::build(),
            probe.platform,
            binary.bytes.len() / 1024
        );
    }
    let (port, token) =
        crate::remote::install_and_bootstrap(&ssh, &bin, binary.as_ref()).map_err(|e| format!("{host}: {e}"))?;
    store.insert_with_port(host, token, (port != DEFAULT_PORT).then_some(port));
    store.save(&opts.auth).map_err(|err| err.to_string())
}

/// Whether onboarding could bring a server reporting `server` to this
/// build without ssh telling us more: false when it names a platform for
/// which no binary of this build is at hand, so connecting does not run
/// ssh every time only to find that out again.
fn can_update(server: &crate::version::Remote) -> bool {
    match &server.platform {
        Some(platform) => crate::remote::binary_for(platform, &home()).is_ok_and(|binary| binary.this_build),
        None => true,
    }
}

fn connect_host(host: &str, opts: &Options, keys: &mut Keys, stdout: &mut dyn Write, tty: bool) -> Result<i32, String> {
    // Before anything is done on the host: a setting meant to be off is not
    // found wrong only after onboarding.
    if opts.inspect && !tty { return Err("--inspect requires an interactive terminal".into()); }
    let config = crate::config::Config::load(&home().join(".rsh").join("config.yaml"))?;
    let mut store = load_store(&opts.auth)?;
    // With an explicit --peer the user manages the server; without one the
    // host is set up and kept at this client's build over ssh, at most once
    // per connect.
    let managed = opts.peer.is_none();
    let mut onboarded = false;
    let tmux_name = opts.name.as_deref().map(crate::tmux::clean_name).filter(|name| !name.is_empty());
    if store.token(host).is_none() {
        if !managed {
            return Err("authentication required: no token for this host".to_string());
        }
        onboard(host, opts, &mut store, "no token for this host")?;
        onboarded = true;
    }
    let (key, peer, listing) = loop {
        let token = store.token(host).ok_or("authentication required")?.to_string();
        let key = Key::from_token(&token);
        let peer = peer_for(host, &store, opts)?;
        // tmux sessions only to name a new one.
        let tmux = opts.tmux && tmux_name.is_none();
        match net::list(peer, &key, Duration::from_secs(3), tmux) {
            Ok(listing) => {
                let server = listing.server.clone();
                let remote = crate::version::parse(&server);
                let need = crate::version::need(remote.as_ref());
                if managed && !onboarded && need != crate::version::Need::Nothing {
                    if need == crate::version::Need::Update && remote.as_ref().is_some_and(|r| !can_update(r)) {
                        let _ = writeln!(
                            io::stderr(),
                            "rsh: {host} runs {server}; no {} binary of this build to update it with (scripts/dist.sh)",
                            remote.and_then(|r| r.platform).unwrap_or_default()
                        );
                        break (key, peer, listing);
                    }
                    let why = format!("the server runs {server}");
                    onboarded = true;
                    match onboard(host, opts, &mut store, &why) {
                        Ok(()) => continue,
                        // A compatible server still works; say why it stays.
                        Err(e) if need == crate::version::Need::Update => {
                            let _ = writeln!(io::stderr(), "rsh: could not update {host}: {e}");
                        }
                        Err(e) => return Err(e),
                    }
                }
                break (key, peer, listing);
            }
            Err(e) if e.kind() == ErrorKind::TimedOut && managed && !onboarded => {
                onboarded = true;
                onboard(host, opts, &mut store, "the server does not answer")?;
            }
            Err(e) => return Err(format!("{host}: {e}")),
        }
    };
    // The session picked in `rsh ls` may be gone if updating the host could
    // not keep sessions; then it goes on as `rsh <host>` would.
    let sessions = listing.sessions;
    let picked = opts.attach_id.filter(|id| {
        let there = sessions.iter().any(|s| s.id == *id && s.alive);
        if !there {
            let _ = write!(io::stderr(), "rsh: session {id} is no longer on {host}{}", eol(tty));
        }
        there
    });
    if opts.command == Sub::Notify && picked.is_none() { return Ok(0); }
    let action = if let Some(id) = picked {
        Action::Attach(id)
    } else if opts.tmux {
        Action::Named(tmux_name.unwrap_or_else(|| crate::proto::free_name(|name| listing.tmux.iter().any(|t| t.name == name))))
    } else if !opts.run.is_empty() {
        opts.name.clone().map_or(Action::Default, Action::Named)
    } else if let Some(name) = &opts.name {
        Action::Named(name.clone())
    } else {
        // Sessions joined to tmux sessions are reached as tmux sessions.
        let live: Vec<SessionInfo> = sessions.into_iter().filter(|s| s.host == host && s.alive && !crate::tmux::is_wrapper(&s.command)).collect();
        if live.is_empty() {
            Action::Default
        } else if tty || live.len() > 1 {
            let mut rows: Vec<Row> = live.iter().map(|s| Row::Session(s.clone())).collect();
            rows.push(Row::New);
            write!(stdout, "{host}{}", eol(tty)).map_err(|err| err.to_string())?;
            match choose_row(&mut rows, keys, stdout, tty, Some(&renamer(opts)), opts)?.map(|index| &rows[index]) {
                Some(Row::Session(s)) => Action::Attach(s.id),
                Some(Row::New) => Action::Named(new_name(&live, tty)?),
                Some(_) => return Err("cancelled".to_string()),
                None => return Ok(0),
            }
        } else {
            Action::Attach(live[0].id)
        }
    };
    let raw = if tty { Some(RawTerm::enter(0).map_err(|err| err.to_string())?) } else { None };
    attach(host, peer, key, action, opts, &config, keys, stdout, raw)
}

fn current_session_label(peer: SocketAddr, key: &Key, id: u64, fallback: &str) -> String {
    net::list(peer, key, Duration::from_millis(350), false).ok()
        .and_then(|listing| listing.sessions.into_iter().find(|s| s.id == id))
        .map_or_else(|| fallback.to_string(), |session| session.label)
}

/// The command that attaches this session again: the name as an argument,
/// or `--name=` when it would read as a subcommand or an option.
fn resume_command(host: &str, label: &str, tmux: bool) -> String {
    let quoted = crate::remote::shell_quote(label);
    let tmux = if tmux { " --tmux" } else { "" };
    if label.starts_with('-') || ["ls", "kill", "serve", "bootstrap", "test", "notify", "event", "push", "pull", "open", "paste", "help"].contains(&label) {
        format!("rsh {host} --name={quoted}{tmux}")
    } else {
        format!("rsh {host} {quoted}{tmux}")
    }
}

fn eol(tty: bool) -> &'static str {
    if tty {
        "\r\n"
    } else {
        "\n"
    }
}

#[allow(clippy::too_many_arguments)]
fn attach(
    host: &str,
    peer: SocketAddr,
    key: Key,
    action: Action,
    opts: &Options,
    config: &crate::config::Config,
    keys: &mut Keys,
    stdout: &mut dyn Write,
    raw: Option<RawTerm>,
) -> Result<i32, String> {
    let tty = raw.is_some();
    let nl = eol(tty);
    let mut forwarder = Forwarder::new(true);
    for spec in &opts.local_forwards {
        if let Err(err) = forwarder.listen(spec) {
            let _ = write!(io::stderr(), "rsh: local forward {}:{} -> {}: {err}{nl}", spec.bind, spec.port, spec.target);
        }
    }
    if tty {
        client::install_signal_handlers();
    }
    // While a session owns the terminal no spinner draws on it (`~l`
    // lists hosts on other threads; a switch says hello over the screen).
    struct Quiet;
    impl Drop for Quiet {
        fn drop(&mut self) {
            net::quiet(false);
        }
    }
    net::quiet(tty);
    let _quiet = Quiet;
    // Picking another session in `~l` attaches it in place of this one;
    // the forwards and the command belong to the first.
    let (mut host, mut peer, mut key, mut action) = (host.to_string(), peer, key, action);
    // The tmux session joined, when the target is one.
    let mut tmux = match &action {
        Action::Named(name) if opts.tmux => Some(name.clone()),
        _ => None,
    };
    let mut forwarder = Some(forwarder);
    let mut first = true;
    // The session left for another, should attaching that one fail.
    let mut left: Option<String> = None;
    let failed = |left: &Option<String>, err: String| match left {
        Some(left) => format!("{err}; detached {left}"),
        None => err,
    };
    loop {
        let config = if first { config.clone() } else { crate::config::Config::load(&home().join(".rsh/config.yaml"))? };
        // RSH_ESCAPE_KEY over `escape_key`, read again for every attachment.
        let escape = crate::config::escape_key_from_env().unwrap_or(config.escape_key);
        let size = if tty { crate::pty::window_size(1) } else { (80, 24) };
        let mut mux = HostMux::new();
        let sock = mux.socket_for(&host, peer).map_err(|err| err.to_string())?;
        let remote: Vec<String> = if first { opts.remote_forwards.iter().map(Spec::encode).collect() } else { Vec::new() };
        let run = match &tmux {
            Some(name) => vec![crate::tmux::command(name)],
            None if first => opts.run.clone(),
            None => Vec::new(),
        };
        let mut hello = net::new_hello_forwarding(&host, action.clone(), size, &run, &remote);
        if tty && tmux.is_none() {
            hello.features |= crate::proto::FEATURE_SCROLL;
            // Programs talk to rsh's cell-based terminal, not directly to
            // the outer emulator and its graphics-specific capabilities.
            hello.env.retain(|value| !value.starts_with("TERM=") && !value.starts_with("TERM_PROGRAM="));
            hello.env.extend(["TERM=xterm-256color".into(), "TERM_PROGRAM=rsh".into()]);
        }
        if tty {
            hello.features |= crate::proto::FEATURE_SCREENS;
        }
        match opts.compress.unwrap_or(config.compress) {
            crate::config::Compress::Adaptive => {}
            crate::config::Compress::Always => hello.features |= crate::proto::FEATURE_COMPRESS,
            crate::config::Compress::Off => hello.features &= !crate::proto::FEATURE_ZSTREAM,
        }
        let done = match net::hello(&sock, peer, &key, &hello).map_err(|err| failed(&left, format!("{host}: {err}")))? {
            HelloReply::Ready(done) => *done,
            HelloReply::Denied(reason) => return Err(failed(&left, format!("{host}: {}", printable(&reason)))),
        };
        for note in &done.attached.notes {
            let _ = write!(io::stderr(), "rsh: {}{nl}", printable(note));
        }
        let attached = Attached::new(&host, peer, &key, done);
        let input = match keys {
            _ if tty => Input::Tty(0),
            Keys::Fd => Input::Pipe(0),
            Keys::Lines(_) => Input::Script(keys.rest()),
        };
        let frames = (first && opts.bench.count_frames).then(|| std::sync::Arc::new(std::sync::Mutex::new(crate::bench::FrameCount::default())));
        let history_path = crate::history::History::path(&opts.auth);
        let here = match &tmux { Some(name) => Target::Tmux(host.clone(), name.clone()), None => Target::Rsh(host.clone(), attached.session) };
        if let Err(err) = crate::history::History::record(&history_path, &here) { let _ = write!(io::stderr(), "rsh: could not save recent session: {err}{nl}"); }
        let current_label = std::sync::Arc::new(std::sync::Mutex::new(attached.label.clone()));
        let rename = renamer(opts);
        let rename_current = {
            let (host, key, label, id, is_tmux, history) = (host.clone(), key.clone(), current_label.clone(), attached.session, tmux.is_some(), crate::history::History::path(&opts.auth));
            std::sync::Arc::new(move |target: &Target, name: &str| {
                // Another client may have renamed this session since attach.
                // Its wrapper/session id stays stable across that rename.
                let is_current = match target {
                    Target::Rsh(h, session) => h == &host && *session == id,
                    Target::Tmux(h, old) => is_tmux && h == &host && old == &*label.lock().unwrap(),
                };
                if !is_current { return rename(target, name); }
                let listing = net::list(peer, &key, Duration::from_secs(1), false).map_err(|err| err.to_string())?;
                let session = listing.sessions.iter().find(|s| s.id == id && s.alive).ok_or("current session no longer exists")?;
                let arg = if is_tmux { session.label.clone() } else { id.to_string() };
                let name = net::rename_session(peer, &key, &host, &arg, name, is_tmux).map_err(|err| err.to_string())?;
                if is_tmux { let _ = crate::history::History::record(&history, &Target::Tmux(host.clone(), name.clone())); }
                Ok(name)
            })
        };
        let controls = crate::session_ui::Controls {
            ssh: opts.ssh.clone(),
            rename: rename_current,
            config_path: home().join(".rsh/config.yaml"),
            label: current_label,
        };
        let lister: client::Lister = {
            let auth_path = opts.auth.clone();
            let here = match &tmux {
                Some(name) => Target::Tmux(host.clone(), name.clone()),
                None => Target::Rsh(host.clone(), attached.session),
            };
            let (ssh, peer, host) = (opts.ssh.clone(), opts.peer.clone(), host.clone());
            let label = controls.label.clone();
            std::sync::Arc::new(move || {
                let here = match &here { Target::Tmux(host, _) => Target::Tmux(host.clone(), label.lock().unwrap().clone()), other => other.clone() };
                let store = load_store(&auth_path).unwrap_or_default();
                session_overview(&store, &ssh, peer.as_deref(), &host, &here, &history_path)
            })
        };
        let outcome = client::run(
            &mut mux,
            &attached,
            input,
            stdout,
            client::Options {
                size,
                escape,
                raw: raw.as_ref(),
                forwarder: forwarder.take(),
                allowed_targets: if first { opts.remote_forwards.iter().map(|spec| spec.target.clone()).collect() } else { Vec::new() },
                sessions: Some(lister),
                frames: frames.clone(),
                tmux: tmux.clone(),
                clipboard_read: config.clipboard_read,
                notifications: config.notifications,
                show_stats: opts.inspect || config.show_stats,
                inspect: opts.inspect || config.inspect,
                controls: Some(controls.clone()),
            },
        )
        .map_err(|err| err.to_string())?;
        first = false;
        let _ = crate::history::History::record(&crate::history::History::path(&opts.auth), &here);
        let mut current_label = controls.label.lock().unwrap().clone();
        if !matches!(outcome, Outcome::Exited(_) | Outcome::Kicked(_) | Outcome::Reconnect) {
            current_label = current_session_label(peer, &key, attached.session, &current_label);
        }
        if tmux.is_some() { tmux = Some(current_label.clone()); }
        let label = &printable(&current_label);
        let resume = resume_command(&host, label, tmux.is_some());
        let (code, message) = match outcome {
            Outcome::Reconnect => {
                left = None;
                action = Action::Named(current_label.clone());
                continue;
            }
            Outcome::Switch(target) => {
                left = Some(format!("{host}:{label}; resume: {resume}"));
                let to = match &target {
                    Target::Rsh(to, _) | Target::Tmux(to, _) => to.clone(),
                };
                let store = load_store(&opts.auth).map_err(|err| failed(&left, err))?;
                let token = store.token(&to).ok_or_else(|| failed(&left, format!("{to}: no token")))?;
                key = Key::from_token(token);
                peer = if to == host { peer } else { peer_for(&to, &store, opts).map_err(|err| failed(&left, err))? };
                host = to;
                (action, tmux) = match target {
                    Target::Rsh(_, id) => (Action::Attach(id), None),
                    Target::Tmux(_, name) => (Action::Named(name.clone()), Some(name)),
                };
                continue;
            }
            // Ending the rsh session hangs up its tmux client: tmux detaches it.
            Outcome::Left => match net::kill_sessions(peer, &key, &host, &attached.session.to_string()) {
                Ok(_) => (0, format!("[rsh: left tmux session {label} on {host}]")),
                Err(err) => (1, format!("[rsh: detached {host}:{label}, but could not end its rsh session: {err}]")),
            },
            Outcome::Detached => (0, format!("[rsh: detached {host}:{label}; resume: {resume}]")),
            // Detached in tmux, or its last shell ended.
            Outcome::Exited(0) if tmux.is_some() => (0, format!("[rsh: tmux client of {label} on {host} ended]")),
            Outcome::Exited(127) if tmux.is_some() => (127, format!("[rsh: tmux not found on {host}]")),
            Outcome::Exited(0) => (0, format!("[rsh: {host}:{label} ended]")),
            Outcome::Exited(code) => (code, format!("[rsh: {host}:{label} ended with status {code}]")),
            Outcome::Kicked(reason) => (1, format!("[rsh: {host}:{label}: {}]", printable(&reason))),
        };
        drop(raw);
        if tty {
            let _ = writeln!(io::stderr(), "\r\n{message}");
        }
        if let Some(count) = frames.and_then(|count| count.lock().ok().map(|count| count.summary())) {
            let _ = writeln!(stdout, "{count}");
        }
        return Ok(code);
    }
}

fn new_name(live: &[SessionInfo], tty: bool) -> Result<String, String> {
    let fallback = crate::proto::free_name(|name| live.iter().any(|s| s.label == name));
    if !tty {
        return Ok(fallback);
    }
    // On stdout, which is the terminal here (stderr may not be).
    client::install_signal_handlers();
    let term = console::Term::stdout();
    let _ = term.write_str(&format!("session name [{fallback}]: "));
    let _ = term.flush();
    let line = term.read_line().map_err(|_| {
        let _ = term.show_cursor();
        "cancelled".to_string()
    })?;
    let name = line.trim();
    Ok(if name.is_empty() { fallback } else { name.to_string() })
}

#[derive(Clone)]
enum Row {
    Session(SessionInfo),
    Tmux { host: String, tmux: TmuxInfo, attached: bool },
    Open { host: String },
    Down { host: String, error: String },
    New,
}

fn row_target(row: &Row) -> Option<Target> {
    match row {
        Row::Session(s) => Some(Target::Rsh(s.host.clone(), s.id)),
        Row::Tmux { host, tmux, .. } => Some(Target::Tmux(host.clone(), tmux.name.clone())),
        _ => None,
    }
}

fn row_name(row: &Row) -> Option<&str> {
    match row { Row::Session(s) => Some(&s.label), Row::Tmux { tmux, .. } => Some(&tmux.name), _ => None }
}

fn rename_row(row: &mut Row, name: String) {
    match row { Row::Session(s) => s.label = name, Row::Tmux { tmux, .. } => tmux.name = name, _ => {} }
}

fn renamer(opts: &Options) -> crate::session_ui::Renamer {
    let opts = opts.clone();
    std::sync::Arc::new(move |target, name| {
        let store = load_store(&opts.auth)?;
        let (host, arg, tmux) = match target {
            Target::Rsh(host, id) => (host, id.to_string(), false),
            Target::Tmux(host, name) => (host, name.clone(), true),
        };
        let explicit = if opts.host.as_ref().is_none_or(|current| current == host) { opts.peer.as_deref() } else { None };
        let peer = peer_of(host, &store, &opts.ssh, explicit)?;
        let token = store.token(host).ok_or_else(|| format!("{host}: no token"))?;
        let name = net::rename_session(peer, &Key::from_token(token), host, &arg, name, tmux)
            .map_err(|err| format!("{host}: {err}"))?;
        if tmux {
            let _ = crate::history::History::record(&crate::history::History::path(&opts.auth), &Target::Tmux(host.clone(), name.clone()));
        }
        Ok(name)
    })
}

/// Sessions are ordered by ascending idle time, irrespective of type or
/// attachment state. Local access time breaks ties; empty/down hosts follow.
fn row_rank(row: &Row, history: &crate::history::History) -> (u8, u64, std::cmp::Reverse<u64>) {
    let recent = row_target(row).map_or(0, |target| history.get(&target));
    let (tier, idle) = match row {
        Row::Tmux { tmux, .. } => (0, tmux.idle_secs),
        Row::Session(s) => (0, s.idle_secs),
        Row::Open { .. } => (1, 0),
        _ => (2, 0),
    };
    (tier, idle, std::cmp::Reverse(recent))
}

fn work_text(s: &SessionInfo) -> String {
    let Some(w) = &s.work else { return String::new() };
    let new = if w.updated != 0 && !s.attached { " •" } else { "" };
    printable(&format!("  {}{}  {}  {}", w.state, new, w.program, w.cwd))
}

/// A row as menus show it. A host row heads the rows after it (`rsh ls`
/// groups by host), which are numbered from 1 under it; `empty` says no
/// session rows follow.
fn row_text(number: usize, row: &Row, empty: bool) -> String {
    match row {
        Row::Session(s) => {
            let state = if s.attached { "attached" } else { "detached" };
            let (label, title) = (printable(&s.label), printable(&s.title));
            let mut text = format!("[{number}] rsh {label}  {state} idle {}", short_age(s.idle_secs));
            text.push_str(&work_text(s));
            if !title.is_empty() {
                text.push_str(&format!("  {title}"));
            }
            text
        }
        Row::Tmux { tmux, attached, .. } => format!("[{number}] tmux {}  {}", printable(&tmux.name), tmux_state(tmux, *attached, false)),
        Row::Open { host } if empty => format!("{}  no rsh sessions; open a new one", printable(host)),
        Row::Open { host } => printable(host),
        Row::Down { host, error } => format!("{}  unreachable: {}", printable(host), printable(error)),
        Row::New => format!("[{number}] new session"),
    }
}

fn colored_row(number: usize, row: &Row, empty: bool) -> String {
    let dim = |text: &str| paint(text, console::Style::new().dim());
    let name = |text: &str| paint(printable(text), console::Style::new().cyan().bold());
    let number = paint(format!("[{number}]"), console::Style::new().dim());
    match row {
        Row::Session(s) => {
            let state = if s.attached { paint("attached", console::Style::new().green()) } else { paint("detached", console::Style::new().yellow()) };
            let mut text = format!("{number} {} {}  {state} {}", paint("rsh", console::Style::new().magenta()), name(&s.label), dim(&format!("idle {}", short_age(s.idle_secs))));
            let style = match s.work.as_ref().map(|w| w.state.as_str()) {
                Some("failed") => console::Style::new().red(),
                Some("waiting" | "attention") => console::Style::new().yellow().bold(),
                Some("completed") => console::Style::new().green(),
                _ => console::Style::new().cyan(),
            };
            text.push_str(&paint(work_text(s), style));
            let title = printable(&s.title);
            if !title.is_empty() { text.push_str(&format!("  {}", dim(&title))); }
            text
        }
        Row::Tmux { tmux, attached, .. } => {
            let state = if !attached { console::Style::new().yellow() } else { console::Style::new().green() };
            format!("{number} {} {}  {} {}", paint("tmux", console::Style::new().magenta()), name(&tmux.name),
                paint(if *attached { "attached" } else { "detached" }, state), dim(&format!("idle {}", short_age(tmux.idle_secs))))
        }
        Row::Open { host } if empty => format!("{}  {}", name(host), dim("no rsh sessions; open a new one")),
        Row::Open { host } => name(host),
        Row::Down { host, error } => format!("{}  {}", name(host), paint(format!("unreachable: {}", printable(error)), console::Style::new().red())),
        Row::New => format!("{number} {}", paint("new session", console::Style::new().green())),
    }
}

/// Each row's text and its number under its host (0 for host rows).
fn numbered(rows: &[Row]) -> Vec<(usize, String)> {
    let mut number = 0;
    rows.iter()
        .enumerate()
        .map(|(index, row)| {
            if matches!(row, Row::Open { .. } | Row::Down { .. }) {
                number = 0;
                let empty = !matches!(rows.get(index + 1), Some(Row::Session(_) | Row::Tmux { .. }));
                (0, row_text(0, row, empty))
            } else {
                number += 1;
                (number, row_text(number, row, false))
            }
        })
        .collect()
}

/// Only the live rsh attachment matters, independently of native tmux
/// clients.
fn tmux_rsh_attached(tmux: &TmuxInfo, sessions: &[SessionInfo], host: &str) -> bool {
    tmux.session != 0 && sessions.iter().any(|s| s.id == tmux.session && s.host == host && s.alive && s.attached && crate::tmux::is_wrapper(&s.command))
}

/// rsh attachment state, optional size and idle time of a tmux session.
fn tmux_state(tmux: &TmuxInfo, attached: bool, size: bool) -> String {
    let size = if size { format!(" {}x{}", tmux.cols, tmux.rows) } else { String::new() };
    let state = if attached { "attached" } else { "detached" };
    format!("{state}{size} idle {}", short_age(tmux.idle_secs))
}

/// Text from the server with control characters removed, so a title a
/// program set cannot send escape sequences to this terminal.
pub(crate) fn printable(text: &str) -> String {
    text.chars().filter(|ch| !ch.is_control()).collect()
}

fn short_age(secs: u64) -> String {
    match secs {
        0..=59 => format!("{secs}s"),
        60..=3599 => format!("{}m", secs / 60),
        3600..=86399 => format!("{}h", secs / 3600),
        _ => format!("{}d", secs / 86400),
    }
}

fn rename_prompt(term: &console::Term, initial: &str) -> io::Result<Option<String>> {
    let mut value = initial.to_string();
    loop {
        let width = usize::from(term.size().1).saturating_sub(1);
        let prompt = format!("{} {}: {}_", paint("session name", console::Style::new().cyan().bold()),
            paint("(Enter saves, Esc cancels)", console::Style::new().dim()), paint(printable(&value), console::Style::new().green()));
        term.write_str(&console::truncate_str(&prompt, width, "…"))?;
        let key = term.read_key()?;
        term.clear_line()?;
        match key {
            console::Key::Escape | console::Key::CtrlC => return Ok(None),
            console::Key::Enter => return Ok(Some(value)),
            console::Key::Backspace => { value.pop(); }
            console::Key::Char('\x15') => value.clear(),
            console::Key::Char(ch) if !ch.is_control() && value.chars().count() < 64 => value.push(ch),
            _ => {}
        }
    }
}

/// Keeps stdin out of canonical/echo mode across consecutive `Term::read_key`
/// calls while leaving output post-processing (OPOST) intact.
struct CbreakGuard {
    fd: i32,
    saved: libc::termios,
}

impl CbreakGuard {
    fn enter(fd: i32) -> Option<Self> {
        unsafe {
            let mut saved: libc::termios = std::mem::zeroed();
            if libc::tcgetattr(fd, &mut saved) != 0 {
                return None;
            }
            let mut mode = saved;
            mode.c_lflag &= !(libc::ICANON | libc::ECHO);
            mode.c_cc[libc::VMIN] = 1;
            mode.c_cc[libc::VTIME] = 0;
            if libc::tcsetattr(fd, libc::TCSANOW, &mode) != 0 {
                return None;
            }
            Some(Self { fd, saved })
        }
    }
}

impl Drop for CbreakGuard {
    fn drop(&mut self) {
        unsafe {
            let _ = libc::tcsetattr(self.fd, libc::TCSANOW, &self.saved);
        }
    }
}

/// Inline menu: draws below the cursor and redraws in place, so the
/// terminal's earlier contents stay. Returns None when there is no input.
fn choose_row(rows: &mut Vec<Row>, keys: &mut Keys, stdout: &mut dyn Write, tty: bool, rename: Option<&crate::session_ui::Renamer>, opts: &Options) -> Result<Option<usize>, String> {
    // The first session, else the first host that answers.
    let selected = rows
        .iter()
        .position(|row| matches!(row, Row::Session(_) | Row::Tmux { .. } | Row::New))
        .or_else(|| rows.iter().position(|row| !matches!(row, Row::Down { .. })))
        .unwrap_or(0);
    let shown = numbered(rows);
    let io_err = |err: io::Error| err.to_string();
    if !tty {
        for (index, (number, _)) in shown.iter().enumerate() {
            let empty = !matches!(rows.get(index + 1), Some(Row::Session(_) | Row::Tmux { .. }));
            writeln!(stdout, "{}", colored_row(*number, &rows[index], empty)).map_err(io_err)?;
        }
        write!(stdout, "select> ").map_err(io_err)?;
        stdout.flush().map_err(io_err)?;
        let mut line = Vec::new();
        loop {
            match keys.byte()? {
                None if line.is_empty() => {
                    writeln!(stdout).map_err(io_err)?;
                    return Ok(None);
                }
                None | Some(b'\n') => break,
                Some(byte) => line.push(byte),
            }
        }
        writeln!(stdout).map_err(io_err)?;
        let text = String::from_utf8_lossy(&line);
        let text = text.trim();
        if text == "q" {
            return Err("cancelled".to_string());
        }
        if text.is_empty() {
            return Ok(Some(selected));
        }
        return pick_typed(rows, &shown, text).map(Some).ok_or_else(|| format!("no row {text}"));
    }
    let term = console::Term::stdout();
    let _cbreak = CbreakGuard::enter(0);
    let down_rows = |rows: &[Row]| rows.iter().filter(|row| matches!(row, Row::Down { .. }))
        .map(|row| colored_row(0, row, false)).collect::<Vec<_>>();
    let mut down = down_rows(rows);
    if rows.iter().all(|row| matches!(row, Row::Down { .. })) {
        for line in down { term.write_line(&line).map_err(io_err)?; }
        return Err("no host answers".into());
    }
    let mut query = String::new();
    let mut cursor = selected;
    let mut status = String::new();
    let mut status_error = false;
    let mut preview = Vec::<String>::new();
    loop {
        let shown = numbered(rows);
        let choices: Vec<usize> = rows.iter().enumerate().filter(|(index, row)| {
            !matches!(row, Row::Down { .. }) && (query.is_empty() || shown[*index].1.to_lowercase().contains(&query.to_lowercase()))
        }).map(|(index, _)| index).collect();
        if !choices.contains(&cursor) { cursor = choices.first().copied().unwrap_or(0); }
        let position = choices.iter().position(|index| *index == cursor).unwrap_or(0);
        let (height, width) = term.size();
        let preview_lines = preview.len().min(usize::from(height.saturating_sub(6)));
        let count = usize::from(height.saturating_sub(4 + preview_lines as u16)).clamp(1, 15);
        let first = position.saturating_sub(count - 1);
        let visible: Vec<_> = choices.iter().skip(first).take(count).collect();
        let down_lines = down.len().min(usize::from(height.saturating_sub(visible.len() as u16 + preview_lines as u16 + 3)));
        let shortcut = |key: &str| paint(key, console::Style::new().yellow().bold());
        let hint = format!("{}  {} select  {} attach  Space preview  {} rename  {} cancel  filter: {query}",
            paint("rsh", console::Style::new().cyan().bold()), shortcut("↑/↓"), shortcut("Enter"), shortcut("m"), shortcut("Esc"));
        term.write_line(&console::truncate_str(&hint, usize::from(width).saturating_sub(1), "…")).map_err(io_err)?;
        for &&index in &visible {
            let empty = !matches!(rows.get(index + 1), Some(Row::Session(_) | Row::Tmux { .. }));
            let text = colored_row(shown[index].0, &rows[index], empty);
            let line = console::truncate_str(&text, usize::from(width).saturating_sub(4), "…");
            let marker = if index == cursor { paint(">", console::Style::new().cyan().bold()) } else { " ".into() };
            term.write_line(&format!("{marker} {line}")).map_err(io_err)?;
        }
        for line in down.iter().take(down_lines) {
            term.write_line(&console::truncate_str(line, usize::from(width).saturating_sub(1), "…")).map_err(io_err)?;
        }
        for line in preview.iter().skip(preview.len() - preview_lines) {
            let text = format!("│ {}", printable(line));
            term.write_line(&console::truncate_str(&text, usize::from(width).saturating_sub(1), "…")).map_err(io_err)?;
        }
        let footer = if opts.command == Sub::List && status.is_empty() {
            let count = rows.iter().filter(|r| row_target(r).is_some()).count();
            format!("{count} sessions    • new output since last visit    Tab refresh")
        } else { status.clone() };
        let displayed_status = if down_lines < down.len() { format!("{footer}  ({} more unreachable hosts)", down.len() - down_lines) } else { footer };
        let status_style = if status_error { console::Style::new().red().bold() } else { console::Style::new().green() };
        term.write_line(&console::truncate_str(&paint(&displayed_status, status_style), usize::from(width).saturating_sub(1), "…")).map_err(io_err)?;
        let key = term.read_key().map_err(io_err)?;
        term.clear_last_lines(visible.len() + down_lines + preview_lines + 2).map_err(io_err)?;
        let was_open = !preview.is_empty();
        preview.clear();
        match key {
            console::Key::Tab if opts.command == Sub::List => {
                let target = rows.get(cursor).and_then(row_target);
                *rows = reachable_rows(&load_store(&opts.auth)?, opts).into_iter().map(|(row, _, _)| row).collect();
                if rows.is_empty() { return Err("no known hosts".into()); }
                down = down_rows(rows);
                cursor = target.and_then(|t| rows.iter().position(|row| row_target(row).as_ref() == Some(&t))).unwrap_or(0);
                status.clear();
                status_error = false;
            }
            console::Key::Char(' ') if !choices.is_empty() && matches!(rows[cursor], Row::Session(_)) => {
                if !was_open {
                    if let Row::Session(s) = &rows[cursor] {
                        let store = load_store(&opts.auth)?;
                        let peer = peer_for(&s.host, &store, opts)?;
                        let key = Key::from_token(store.token(&s.host).ok_or("missing host token")?);
                        preview = match net::preview(peer, &key, s.id) {
                            Ok(lines) if lines.is_empty() => vec!["Empty screen".into()],
                            Ok(lines) => lines,
                            Err(e) => vec![format!("Preview unavailable: {e}")],
                        };
                    }
                }
            }
            console::Key::ArrowUp if !choices.is_empty() => cursor = choices[(position + choices.len() - 1) % choices.len()],
            console::Key::ArrowDown if !choices.is_empty() => cursor = choices[(position + 1) % choices.len()],
            console::Key::Enter if !choices.is_empty() => return Ok(Some(cursor)),
            console::Key::Escape | console::Key::CtrlC => return Err("cancelled".into()),
            console::Key::Backspace => { query.pop(); }
            console::Key::Char('m') if rename.is_some() && !choices.is_empty() && row_target(&rows[cursor]).is_some() => {
                let old = row_name(&rows[cursor]).unwrap_or("").to_string();
                let name = rename_prompt(&term, &old);
                match name {
                    Ok(Some(name)) if name != old => match rename.unwrap()(&row_target(&rows[cursor]).unwrap(), &name) {
                        Ok(name) => { status = format!("Renamed: {} → {}", printable(&old), printable(&name)); rename_row(&mut rows[cursor], name); query.clear(); status_error = false; }
                        Err(err) => { status = format!("Rename failed: {}", printable(&err)); status_error = true; }
                    },
                    Ok(Some(_)) => {},
                    Ok(None) => { status = "Rename cancelled".into(); status_error = false; }
                    Err(err) => return Err(err.to_string()),
                }
            }
            console::Key::Char(ch) if !ch.is_control() => query.push(ch),
            _ => {}
        }
    }
}

/// The row a typed line names: `<n>` when one host answers, else
/// `<host> <n>`; `<host>` alone is its host row.
fn pick_typed(rows: &[Row], shown: &[(usize, String)], text: &str) -> Option<usize> {
    let (host, number) = match text.rsplit_once(' ') {
        Some((host, n)) => (Some(host.trim()), n.parse::<usize>().ok()?),
        None => match text.parse::<usize>() {
            Ok(n) => (None, n),
            Err(_) => return rows.iter().position(|row| matches!(row, Row::Open { host } if host == text)),
        },
    };
    let headers = rows.iter().filter(|row| matches!(row, Row::Open { .. })).count();
    let mut group = None;
    for (index, row) in rows.iter().enumerate() {
        match row {
            Row::Open { host: name } | Row::Down { host: name, .. } => group = Some(name.as_str()),
            _ if shown[index].0 == number && (host.is_none() && headers <= 1 || host.is_some() && host == group) => return Some(index),
            _ => {}
        }
    }
    None
}

fn reachable_rows(store: &AuthStore, opts: &Options) -> Vec<(Row, SocketAddr, Option<Key>)> {
    let hosts: Vec<String> = match &opts.host {
        Some(host) => vec![host.clone()],
        None => store.hosts(),
    };
    host_rows(store, hosts, &opts.ssh, opts.peer.as_deref(), &crate::history::History::path(&opts.auth), opts.command == Sub::Notify)
}

fn host_rows(store: &AuthStore, hosts: Vec<String>, ssh: &str, peer: Option<&str>, history_path: &Path, events: bool) -> Vec<(Row, SocketAddr, Option<Key>)> {
    let unknown = SocketAddr::from(([0, 0, 0, 0], 0));
    // Resolve peers (`ssh -G`) and query hosts concurrently so N hosts cost
    // one lookup and one timeout in total.
    let answers: Vec<_> = std::thread::scope(|scope| {
        let jobs: Vec<_> = hosts
            .into_iter()
            .filter_map(|host| store.token(&host).map(|token| (host, Key::from_token(token))))
            .map(|(host, key)| {
                scope.spawn(move || {
                    let peer = peer_of(&host, store, ssh, peer);
                    let listed = peer
                        .as_ref()
                        .map_err(Clone::clone)
                        .and_then(|peer| {
                            let wait = Duration::from_millis(1500);
                            if events { net::events(*peer, &key, wait) } else { net::list(*peer, &key, wait, true) }
                            .map_err(|err| {
                                if err.kind() == ErrorKind::TimedOut { "no reply".to_string() } else { err.to_string() }
                            })
                        });
                    (host, peer, key, listed)
                })
            })
            .collect();
        jobs.into_iter().filter_map(|job| job.join().ok()).collect()
    });
    let history = crate::history::History::load(history_path);
    let mut groups = Vec::new();
    for (host, peer, key, listed) in answers {
        let mut rows = Vec::new();
        let peer = peer.unwrap_or(unknown);
        match listed {
            Ok(listing) => {
                // An rsh session joined to a tmux session shows on its tmux row.
                let live: Vec<SessionInfo> =
                    listing.sessions.iter().filter(|s| s.host == host && (events || s.alive && !crate::tmux::is_wrapper(&s.command))).cloned().collect();
                // The host row heads them and opens a session there.
                rows.push((Row::Open { host: host.clone() }, peer, Some(key.clone())));
                for mut session in live {
                    let seen = history.get(&Target::Rsh(host.clone(), session.id));
                    if let Some(work) = &mut session.work {
                        if work.updated <= seen { work.updated = 0; }
                    }
                    rows.push((Row::Session(session), peer, Some(key.clone())));
                }
                for tmux in listing.tmux {
                    let attached = tmux_rsh_attached(&tmux, &listing.sessions, &host);
                    rows.push((Row::Tmux { host: host.clone(), tmux, attached }, peer, Some(key.clone())));
                }
            }
            Err(error) => rows.push((Row::Down { host, error }, peer, None)),
        }
        if !events && rows.len() > 1 { rows[1..].sort_by_key(|(row, _, _)| row_rank(row, &history)); }
        groups.push(rows);
    }
    groups.sort_by_key(|rows| rows.iter().map(|(row, _, _)| row_rank(row, &history)).min());
    groups.into_iter().flatten().collect()
}

/// What `~l` in a session shows: the sessions of every known host, by
/// host, with the current one marked. With --peer only that host is asked,
/// since the address says nothing about the others.
fn session_overview(store: &AuthStore, ssh: &str, peer: Option<&str>, host: &str, here: &Target, history: &Path) -> Vec<client::ListRow> {
    use ratatui::style::{Color, Style, Stylize};
    use ratatui::text::{Line, Span};
    let name_style = Style::new().fg(Color::Cyan).bold();
    let type_style = Style::new().fg(Color::Magenta);
    let detail_style = Style::new().dim();
    let state_style = |attached| Style::new().fg(if attached { Color::Green } else { Color::Yellow });
    let heading = |host: &str| Line::from(Span::styled(printable(host), name_style));
    let hosts = match peer {
        Some(_) => vec![host.to_string()],
        None => store.hosts(),
    };
    let mut lines = Vec::new();
    let mut last = None;
    let text = |text: Line<'static>| client::ListRow { text, target: None };
    let rows: Vec<Row> = host_rows(store, hosts, ssh, peer, history, false).into_iter().map(|(row, _, _)| row).collect();
    for (index, row) in rows.iter().cloned().enumerate() {
        let (name, line) = match row {
            Row::Session(s) => {
                let target = Target::Rsh(s.host.clone(), s.id);
                let mark = if target == *here { "*" } else { " " };
                let state = if s.attached { "attached" } else { "detached" };
                let mut spans = vec![
                    Span::raw(format!(" {mark} ")),
                    Span::styled(format!("{:<6}", "rsh"), type_style),
                    Span::raw(" "),
                    Span::styled(format!("{:<12}", printable(&s.label)), name_style),
                    Span::raw(" "),
                    Span::styled(state, state_style(s.attached)),
                    Span::raw(" "),
                    Span::styled(format!("{}x{} idle {}", s.cols, s.rows, short_age(s.idle_secs)), detail_style),
                ];
                spans.push(Span::raw(work_text(&s)));
                let title = printable(&s.title);
                if !title.is_empty() { spans.push(Span::styled(format!("  {title}"), detail_style)); }
                let line = Line::from(spans);
                (s.host, client::ListRow { text: line, target: Some(target) })
            }
            Row::Tmux { host: name, tmux, attached } => {
                let target = Target::Tmux(name.clone(), tmux.name.clone());
                let joined = Target::Rsh(name.clone(), tmux.session);
                let mark = if target == *here || joined == *here { "*" } else { " " };
                let line = Line::from(vec![
                    Span::raw(format!(" {mark} ")),
                    Span::styled(format!("{:<6}", "tmux"), type_style),
                    Span::raw(" "),
                    Span::styled(format!("{:<12}", printable(&tmux.name)), name_style),
                    Span::raw(" "),
                    Span::styled(if attached { "attached" } else { "detached" }, state_style(attached)),
                    Span::raw(" "),
                    Span::styled(format!("{}x{} idle {}", tmux.cols, tmux.rows, short_age(tmux.idle_secs)), detail_style),
                ]);
                (name, client::ListRow { text: line, target: Some(target) })
            }
            // The host line comes from the rows under it.
            Row::Open { host } if matches!(rows.get(index + 1), Some(Row::Session(_) | Row::Tmux { .. })) => {
                if last.as_ref() != Some(&host) {
                    lines.push(text(heading(&host)));
                    last = Some(host);
                }
                continue;
            }
            Row::Open { host } => (host, text(Line::from("   no rsh sessions").dim())),
            Row::Down { host, error } => (host, text(Line::from(format!("   unreachable: {}", printable(&error))).red())),
            Row::New => continue,
        };
        if last.as_ref() != Some(&name) {
            lines.push(text(heading(&name)));
            last = Some(name);
        }
        lines.push(line);
    }
    if lines.is_empty() {
        lines.push(text(Line::from("no known hosts").dim()));
    }
    lines
}

fn desktop_alert(message: &str) {
    #[cfg(target_os = "macos")]
    let result = Command::new("osascript")
        .args(["-e", "on run argv", "-e", "display notification (item 1 of argv) with title \"rsh\"", "-e", "end run", "--", message])
        .output();
    #[cfg(not(target_os = "macos"))]
    let result = Command::new("notify-send").args(["--", "rsh", message]).output();
    if !result.is_ok_and(|out| out.status.success()) {
        eprintln!("rsh: desktop notification unavailable");
    }
}

fn notify(opts: &Options, keys: &mut Keys, stdout: &mut dyn Write, tty: bool) -> Result<i32, String> {
    use std::collections::{HashMap, HashSet};
    let store = load_store(&opts.auth)?;
    let desktop = crate::config::Config::load(&home().join(".rsh/config.yaml"))?.notifications;
    let mut seen = HashMap::new();
    let mut offline = HashSet::new();
    let mut latest = None;
    let err = |e: io::Error| e.to_string();
    let scope = printable(opts.host.as_deref().unwrap_or("all hosts"));
    let controls = if tty { " · Enter resumes the latest alert" } else { "" };
    writeln!(stdout, "Watching {scope}{controls} · Ctrl+C stops").map_err(err)?;
    loop {
        let rows = reachable_rows(&store, opts);
        let mut initial = HashSet::new();
        if rows.is_empty() { return Err("no known hosts; connect first with rsh <host>".into()); }
        for (row, _, _) in rows {
            let s = match row {
                Row::Down { host, error } => {
                    if offline.insert(host.clone()) { writeln!(stdout, "{} unreachable: {}", printable(&host), printable(&error)).map_err(err)?; }
                    continue;
                }
                Row::Open { host } => {
                    offline.remove(&host);
                    if let std::collections::hash_map::Entry::Vacant(entry) = seen.entry(host) {
                        initial.insert(entry.key().clone());
                        entry.insert(0);
                    }
                    continue;
                }
                Row::Session(s) => s,
                _ => continue,
            };
            let Some(w) = s.work else { continue };
            if !s.alive && latest.as_ref().is_some_and(|(host, id)| host == &s.host && *id == s.id) {
                latest = None;
            }
            let previous = seen.entry(s.host.clone()).or_default();
            if *previous >= w.event { continue; }
            *previous = w.event;
            if initial.contains(&s.host) || !matches!(w.state.as_str(), "attention" | "waiting" | "completed" | "failed") { continue; }
            let message = printable(&format!("{} / {} · {}", s.host, s.label, w.state));
            let resume = if s.alive { resume_command(&crate::remote::shell_quote(&printable(&s.host)), &printable(&s.label), false) } else { "session ended".into() };
            writeln!(stdout, "{message}    {resume}").map_err(err)?;
            if desktop { desktop_alert(&message); }
            if s.alive { latest = Some((s.host, s.id)); }
        }
        stdout.flush().map_err(err)?;
        if tty {
            let mut fd = libc::pollfd { fd: 0, events: libc::POLLIN, revents: 0 };
            if unsafe { libc::poll(&mut fd, 1, 2000) } > 0 {
                match keys.byte()? {
                    None => return Ok(0),
                    Some(b'\n') if latest.is_some() => {
                        let (host, id) = latest.take().unwrap();
                        let mut picked = opts.clone();
                        picked.attach_id = Some(id);
                        if let Err(error) = connect_host(&host, &picked, keys, stdout, tty) {
                            writeln!(stdout, "{}", printable(&error)).map_err(err)?;
                        }
                        writeln!(stdout, "Watching for task events…").map_err(err)?;
                    }
                    _ => {}
                }
            }
        } else {
            thread::sleep(Duration::from_secs(2));
        }
    }
}

fn list_and_attach(opts: &Options, keys: &mut Keys, stdout: &mut dyn Write, tty: bool) -> Result<i32, String> {
    let store = load_store(&opts.auth)?;
    let found = reachable_rows(&store, opts);
    if found.is_empty() {
        return Err("no known hosts; connect once with rsh <host>".to_string());
    }
    let mut rows: Vec<Row> = found.iter().map(|(row, _, _)| row.clone()).collect();
    let rename = renamer(opts);
    let Some(index) = choose_row(&mut rows, keys, stdout, tty, Some(&rename), opts)? else {
        return Ok(0);
    };
    // Through the same way as `rsh <host>`, so the host is brought to
    // this build first when it runs another.
    match rows[index].clone() {
        Row::Session(s) => {
            let mut picked = opts.clone();
            picked.attach_id = Some(s.id);
            connect_host(&s.host, &picked, keys, stdout, tty)
        }
        Row::Tmux { host, tmux, .. } => {
            let mut picked = opts.clone();
            picked.tmux = true;
            picked.name = Some(tmux.name);
            connect_host(&host, &picked, keys, stdout, tty)
        }
        Row::Open { host } => connect_host(&host, opts, keys, stdout, tty),
        Row::Down { host, .. } => Err(format!("{host} unreachable")),
        Row::New => Err("cancelled".to_string()),
    }
}

fn kill(opts: &Options, stdout: &mut dyn Write) -> Result<i32, String> {
    let host = opts.host.clone().ok_or("usage: rsh kill <host> <id|name>")?;
    let target = opts.target.clone().ok_or("usage: rsh kill <host> <id|name>")?;
    let store = load_store(&opts.auth)?;
    let token = store.token(&host).ok_or("authentication required: no token for this host")?;
    let peer = peer_for(&host, &store, opts)?;
    let killed = kill_sessions(peer, &Key::from_token(token), &host, &target).map_err(|err| format!("{host}: {err}"))?;
    if killed.is_empty() {
        return Err(format!("{host}: no session {target}"));
    }
    for id in killed {
        writeln!(stdout, "killed {host} session {id}").map_err(|err| err.to_string())?;
    }
    Ok(0)
}

/// Asks the running `rsh serve` for this port to exec the binary at its
/// path again, keeping its sessions, and waits until the new one is up.
/// Returns the path the server ran again.
fn upgrade_server(opts: &Options, stdout: &mut dyn Write) -> Result<PathBuf, String> {
    let port = opts.bind.map_or(DEFAULT_PORT, |bind| bind.port());
    let pidfile = crate::upgrade::pidfile(&opts.authorized, port);
    let server = crate::upgrade::running(&pidfile)
        .ok_or_else(|| format!("no rsh serve running for port {port} ({})", pidfile.display()))?;
    upgrade_running(server, &pidfile, stdout)
}

/// Upgrades `server`, the one `pidfile` named when it was checked.
fn upgrade_running(server: crate::upgrade::Running, pidfile: &Path, stdout: &mut dyn Write) -> Result<PathBuf, String> {
    let pidfile = pidfile.to_path_buf();
    unsafe {
        libc::kill(server.pid, libc::SIGUSR2);
    }
    let deadline = Instant::now() + Duration::from_secs(15);
    while Instant::now() < deadline {
        thread::sleep(Duration::from_millis(100));
        if unsafe { libc::kill(server.pid, 0) } != 0 {
            return Err(format!("rsh serve (pid {}) exited instead of upgrading", server.pid));
        }
        if let Some(now) = crate::upgrade::running(&pidfile) {
            if now.pid == server.pid && now.text != server.text {
                writeln!(
                    stdout,
                    "rsh serve upgraded in place (pid {}, {}); sessions kept",
                    now.pid,
                    now.exe.display()
                )
                .map_err(|err| err.to_string())?;
                return Ok(now.exe);
            }
        }
    }
    Err(format!(
        "rsh serve (pid {}) did not restart and keeps running the old binary; see {}",
        server.pid,
        home().join(".rsh").join("serve.log").display()
    ))
}

/// Copies this binary over `dest` by rename, never by rewriting the file a
/// running server may be executing.
fn install_binary(exe: &Path, dest: &Path) -> Result<(), String> {
    if exe == dest {
        return Ok(());
    }
    let tmp = dest.with_extension("new");
    fs::copy(exe, &tmp).map_err(|err| format!("{}: {err}", tmp.display()))?;
    fs::rename(&tmp, dest).map_err(|err| format!("{}: {err}", dest.display()))
}

fn install_launch_agent(opts: &Options, stdout: &mut dyn Write) -> Result<(), String> {
    if !cfg!(target_os = "macos") {
        return Err("rsh serve install is only supported on macOS (launchd)".into());
    }
    let home = env::var_os("HOME").map(PathBuf::from).ok_or("HOME required")?;
    let exe = env::current_exe().map_err(|err| err.to_string())?;
    let dest_dir = home.join(".rsh").join("bin");
    net::private_dir(&dest_dir).map_err(|err| err.to_string())?;
    let dest = dest_dir.join("rsh");
    install_binary(&exe, &dest)?;
    let bind = opts.bind.unwrap_or_else(|| SocketAddr::from(([0, 0, 0, 0], DEFAULT_PORT)));
    let plist = write_launch_agent(&home, &dest, &bind.to_string(), &opts.authorized, opts.disconnect_timeout)
        .map_err(|err| err.to_string())?;
    let pidfile = crate::upgrade::pidfile(&opts.authorized, bind.port());
    if crate::upgrade::running(&pidfile).is_some() {
        // Restarting through launchd would end every session; upgrade instead.
        let ran = upgrade_server(opts, stdout)?;
        let same = fs::canonicalize(&ran).ok() == fs::canonicalize(&dest).ok();
        if !same {
            writeln!(
                stdout,
                "note: that server was started from {}, so it ran that file again, not {}",
                ran.display(),
                dest.display()
            )
            .map_err(|err| err.to_string())?;
        }
        writeln!(stdout, "rsh serve installed {}", plist.display()).map_err(|err| err.to_string())?;
        return Ok(());
    }
    bootstrap_launch_agent(&plist)?;
    writeln!(stdout, "rsh serve installed {}", plist.display()).map_err(|err| err.to_string())?;
    writeln!(stdout, "rsh serving {bind}").map_err(|err| err.to_string())?;
    Ok(())
}

pub(crate) fn write_launch_agent(
    home: &Path,
    bin: &Path,
    bind: &str,
    authorized: &Path,
    disconnect_timeout: Option<Duration>,
) -> io::Result<PathBuf> {
    let timeout = disconnect_timeout
        .map(|limit| format!("\n    <string>--disconnect-timeout</string>\n    <string>{}</string>", limit.as_secs()))
        .unwrap_or_default();
    let dir = home.join("Library").join("LaunchAgents");
    fs::create_dir_all(&dir)?;
    let path = dir.join("com.rsh.serve.plist");
    let log = home.join(".rsh").join("serve.log");
    crate::net::private_dir(log.parent().unwrap_or(home))?;
    let body = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key>
  <string>com.rsh.serve</string>
  <key>ProgramArguments</key>
  <array>
    <string>{bin}</string>
    <string>serve</string>
    <string>--bind</string>
    <string>{bind}</string>
    <string>--authorized</string>
    <string>{auth}</string>{timeout}
  </array>
  <key>RunAtLoad</key>
  <true/>
  <key>KeepAlive</key>
  <true/>
  <key>StandardOutPath</key>
  <string>{log}</string>
  <key>StandardErrorPath</key>
  <string>{log}</string>
  <key>EnvironmentVariables</key>
  <dict>
    <key>HOME</key>
    <string>{home}</string>
    <key>LANG</key>
    <string>en_US.UTF-8</string>
  </dict>
</dict>
</plist>
"#,
        bin = xml_escape(&bin.display().to_string()),
        bind = xml_escape(bind),
        auth = xml_escape(&authorized.display().to_string()),
        log = xml_escape(&log.display().to_string()),
        home = xml_escape(&home.display().to_string()),
    );
    fs::write(&path, body)?;
    Ok(path)
}

fn xml_escape(text: &str) -> String {
    text.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
}

fn bootstrap_launch_agent(plist: &Path) -> Result<(), String> {
    let uid = unsafe { libc::getuid() };
    let domain = format!("gui/{uid}");
    let label = format!("{domain}/com.rsh.serve");
    let _ = Command::new("launchctl").args(["bootout", &label]).status();
    let boot = Command::new("launchctl")
        .args(["bootstrap", &domain])
        .arg(plist)
        .status()
        .map_err(|err| err.to_string())?;
    if boot.success() {
        return Ok(());
    }
    let load = Command::new("launchctl")
        .args(["load", "-w"])
        .arg(plist)
        .status()
        .map_err(|err| err.to_string())?;
    if load.success() {
        Ok(())
    } else {
        Err(format!("launchctl bootstrap exited {boot}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn setup(name: &str) -> (Server, PathBuf, PathBuf) {
        let server = Server::spawn();
        server.allow("fixture.example", "secret-token");
        let dir = std::env::temp_dir().join(format!("rsh-cli-{name}-{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        let auth = dir.join("auth");
        let mut store = AuthStore::new();
        store.insert("fixture.example", "secret-token");
        store.save(&auth).unwrap();
        (server, dir, auth)
    }

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    fn marker(text: &str) -> u64 {
        let start = text.rfind("MARK:").unwrap_or_else(|| panic!("no marker in {text}")) + 5;
        text[start..].chars().take_while(char::is_ascii_digit).collect::<String>().parse().unwrap()
    }

    fn run_text(list: &[&str], stdin: &str) -> (i32, String) {
        let mut out = Vec::new();
        let code = run(&args(list), &mut Cursor::new(stdin.as_bytes().to_vec()), &mut out).unwrap();
        (code, console::strip_ansi_codes(&String::from_utf8_lossy(&out)).into_owned())
    }

    #[test]
    fn cli_host_banner_has_no_auth_prompt() {
        let (server, dir, auth) = setup("host");
        let addr = server.addr().to_string();
        let auth = auth.display().to_string();
        let host = ["--auth", &auth, "--peer", &addr, "fixture.example"];
        let (code, text) = run_text(&host, "echo MARK:$RSH_SESSION\n");
        assert_eq!(code, 0);
        assert!(!text.to_lowercase().contains("password"), "{text}");
        assert!(!text.contains("authentication required"));
        let (_, again) = run_text(&host, "echo MARK:$RSH_SESSION\n");
        assert_eq!(marker(&again), marker(&text));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn help_and_row_colors_preserve_plain_text() {
        let error = Cli::try_parse_from(["rsh", "--help"]).err().unwrap();
        let plain = error.render().to_string();
        for key in [Some(b'~'), Some(0x1e), Some(b'`'), None] {
            let colored = help_text(&error, key);
            assert!(colored.contains("\x1b["));
            assert_eq!(console::strip_ansi_codes(&colored), with_escape_key(&plain, key));
        }
        // Keys and descriptions follow the escape key, in one column.
        let tilde = with_escape_key(&plain, Some(b'~'));
        assert!(!tilde.contains("{k}") && !tilde.contains("{where}"));
        assert!(tilde.contains("keys in a session (typed at the start of a line, as in ssh)\n  ~.             detach;"));
        assert!(tilde.contains("\n  ~~             send ~\n"));
        let ctrl = with_escape_key(&plain, Some(0x1e));
        assert!(ctrl.contains("keys in a session (typed anywhere)\n  Ctrl-^.        detach;"));
        assert!(ctrl.contains("\n  Ctrl-^Ctrl-^   send Ctrl-^\n"));
        assert!(ctrl.contains("orange while Ctrl-^ waits") && ctrl.contains("rsh ls and Ctrl-^l list"));
        assert!(["  ~.", "  ~l", "  ~,", "  ~~", "or ~.", "while ~ ", "~. leaves", "~i toggles"].iter().all(|old| !ctrl.contains(old)));
        assert!(ctrl.contains("Ctrl-^. leaves it") && ctrl.contains("Ctrl-^i toggles diff"));
        // Only key rows are painted as keys, not prose that starts like one.
        let painted = |key: Option<u8>, text: &str| help_text(&error, key).contains(&paint(text, console::Style::new().yellow().bold()));
        assert!(painted(Some(b'~'), "~.") && painted(Some(b'~'), "~~") && painted(Some(0x1e), "Ctrl-^l"));
        assert!(!painted(Some(b'~'), "~/.rsh/config.yaml") && !painted(Some(b'T'), "The"));
        assert!(with_escape_key(&plain, None).contains("keys in a session (off: escape_key is none or RSH_ESCAPE_KEY empty; shown with ~)\n  ~."));
        let rows = [Row::Open { host: "host".into() }, Row::Tmux { host: "host".into(), attached: false, tmux: TmuxInfo { name: "work".into(), clients: 0, cols: 80, rows: 24, idle_secs: 1, session: 0 } }, Row::Down { host: "down".into(), error: "no reply".into() }, Row::New];
        for row in rows {
            let plain = row_text(1, &row, false);
            let colored = colored_row(1, &row, false);
            assert!(!plain.contains('\x1b'));
            assert!(colored.contains('\x1b'));
            assert_eq!(console::strip_ansi_codes(&colored), plain);
        }
    }

    #[test]
    fn detach_advice_uses_the_name_changed_by_another_client() {
        let server = Server::spawn();
        server.allow("h", "token");
        let key = Key::from_token("token");
        let sock = net::bind_for(server.addr()).unwrap();
        let hello = net::new_hello("h", Action::Named("before".into()), (80, 24), &[]);
        let HelloReply::Ready(done) = net::hello(&sock, server.addr(), &key, &hello).unwrap() else { panic!("denied") };
        let id = done.attached.session;
        net::rename_session(server.addr(), &key, "h", &id.to_string(), "after", false).unwrap();
        let label = current_session_label(server.addr(), &key, id, "before");
        assert_eq!(resume_command("h", &label, false), "rsh h after");
    }

    #[test]
    fn ls_sorts_by_idle_before_attachment_type_and_recent_access() {
        let path = std::env::temp_dir().join(format!("rsh-idle-sort-{}.recent", std::process::id()));
        let target = Target::Tmux("visited".into(), "recent-but-idle".into());
        crate::history::History::record(&path, &target).unwrap();
        let history = crate::history::History::load(&path);
        let tmux = |name: &str, attached, idle_secs| Row::Tmux {
            host: "visited".into(), attached,
            tmux: TmuxInfo { name: name.into(), clients: 3, cols: 80, rows: 24, idle_secs, session: 0 },
        };
        let session = Row::Session(SessionInfo {
            work: None,
            id: 123456, host: "visited".into(), label: "active-rsh".into(), alive: true, attached: true,
            cols: 80, rows: 24, created_unix: 0, idle_secs: 1, command: String::new(), title: String::new(),
        });
        let mut rows = [tmux("recent-but-idle", false, 600), tmux("detached", false, 120), tmux("active-tmux", true, 2), session];
        rows.sort_by_key(|row| row_rank(row, &history));
        assert_eq!(row_name(&rows[0]), Some("active-rsh"));
        assert_eq!(row_name(&rows[1]), Some("active-tmux"));
        assert_eq!(row_name(&rows[2]), Some("detached"));
        assert_eq!(row_target(&rows[3]), Some(target));
        // Recent local access only wins when idle times are equal.
        let mut tied = [tmux("unvisited", false, 600), rows[3].clone()];
        tied.sort_by_key(|row| row_rank(row, &history));
        assert_eq!(row_name(&tied[0]), Some("recent-but-idle"));
        // Host groups use their least idle session; empty and down hosts follow.
        let groups = [
            vec![Row::Down { host: "down".into(), error: "no reply".into() }],
            vec![Row::Open { host: "empty".into() }],
            vec![Row::Open { host: "idle".into() }, rows[3].clone()],
            vec![Row::Open { host: "active".into() }, rows[0].clone()],
        ];
        let mut order: Vec<usize> = (0..groups.len()).collect();
        order.sort_by_key(|&index| groups[index].iter().map(|row| row_rank(row, &history)).min());
        assert_eq!(order, [3, 2, 1, 0]);
        let _ = fs::remove_file(&path);
        let _ = fs::remove_file(path.with_extension("recent.lock"));
    }

    #[test]
    fn tmux_state_uses_only_the_matching_live_rsh_connection() {
        let mut tmux = TmuxInfo { name: "work".into(), clients: 4, cols: 80, rows: 24, idle_secs: 2, session: 123456 };
        let mut session = SessionInfo {
            work: None,
            id: 123456, host: "host".into(), label: "work".into(), alive: true, attached: false,
            cols: 80, rows: 24, created_unix: 0, idle_secs: 2, command: crate::tmux::command("work"), title: String::new(),
        };
        let state = |tmux: &TmuxInfo, session: &SessionInfo| tmux_rsh_attached(tmux, std::slice::from_ref(session), "host");
        assert!(!tmux_rsh_attached(&tmux, &[], "host"), "native clients alone do not count");
        assert!(!state(&tmux, &session), "a detached rsh wrapper does not count");
        session.attached = true;
        tmux.clients = 0;
        assert!(state(&tmux, &session), "cached native counts cannot hide a live rsh connection");
        assert_eq!(tmux_state(&tmux, true, false), "attached idle 2s");
        assert_eq!(tmux_state(&tmux, false, true), "detached 80x24 idle 2s");
        session.alive = false;
        assert!(!state(&tmux, &session));
        session.alive = true;
        session.command.clear();
        assert!(!state(&tmux, &session), "plain sessions cannot masquerade as tmux wrappers");
        session.command = crate::tmux::command("work");
        session.host = "other".into();
        assert!(!state(&tmux, &session));
        session.host = "host".into();
        tmux.session = 0;
        assert!(!state(&tmux, &session));
    }

    #[test]
    fn ls_rows_are_grouped_and_numbered_by_host() {
        let session = |id: u64, host: &str| {
            Row::Session(SessionInfo {
                work: None,
                id,
                host: host.into(),
                label: format!("s{id}"),
                alive: true,
                attached: false,
                cols: 80,
                rows: 24,
                created_unix: 0,
                idle_secs: 5,
                command: String::new(),
                title: String::new(),
            })
        };
        let rows = vec![
            Row::Open { host: "a".into() },
            session(111111, "a"),
            session(222222, "a"),
            Row::Open { host: "b".into() },
            Row::Open { host: "t".into() },
            Row::Tmux { host: "t".into(), attached: true, tmux: TmuxInfo { name: "main".into(), clients: 1, cols: 80, rows: 24, idle_secs: 2, session: 0 } },
            Row::Down { host: "c".into(), error: "no reply".into() },
        ];
        let shown: Vec<String> = numbered(&rows).into_iter().map(|(_, text)| text).collect();
        assert_eq!(
            shown,
            [
                "a",
                "[1] rsh s111111  detached idle 5s",
                "[2] rsh s222222  detached idle 5s",
                "b  no rsh sessions; open a new one",
                "t",
                "[1] tmux main  attached idle 2s",
                "c  unreachable: no reply",
            ]
        );
        let numbered = numbered(&rows);
        assert_eq!(pick_typed(&rows, &numbered, "a 2"), Some(2));
        assert_eq!(pick_typed(&rows, &numbered, "b"), Some(3));
        assert_eq!(pick_typed(&rows, &numbered, "t 1"), Some(5));
        assert_eq!(pick_typed(&rows, &numbered, "2"), None, "several hosts: the number needs its host");
        assert_eq!(pick_typed(&rows[..3], &numbered[..3], "2"), Some(2));
        // An unreachable host does not make the number ambiguous.
        let one = [rows[0].clone(), rows[1].clone(), rows[6].clone()];
        assert_eq!(pick_typed(&one, &super::numbered(&one), "1"), Some(1));
    }

    #[test]
    fn cli_ls_selects_second_session() {
        let (server, dir, auth) = setup("ls");
        let addr = server.addr().to_string();
        let auth = auth.display().to_string();
        run_text(&["--auth", &auth, "--peer", &addr, "--name", "one", "fixture.example"], "true\n");
        run_text(&["--auth", &auth, "--peer", &addr, "--name", "two", "fixture.example"], "true\n");
        let ls = ["ls", "--auth", &auth, "--peer", &addr];
        let (_, listing) = run_text(&ls, "");
        // Grouped under the host; tmux rows (the user's own tmux, if any) come after.
        assert!(listing.lines().any(|line| line == "fixture.example"), "{listing}");
        let rows: Vec<&str> = listing.lines().filter(|line| line.starts_with('[') && !line.contains("] tmux ")).collect();
        assert_eq!(rows.len(), 2, "{listing}");
        assert!(rows[0].starts_with("[1] ") && rows[1].starts_with("[2] "), "{listing}");
        let live = net::list_sessions_wait(server.addr(), &Key::from_token("secret-token"), Duration::from_secs(1)).unwrap();
        let second_name = rows[1].split_whitespace().nth(2).unwrap();
        let second = live.iter().find(|s| s.label == second_name).unwrap().id;
        assert!(rows.iter().all(|row| row.split_whitespace().nth(1) == Some("rsh")));
        let (_, picked) = run_text(&ls, "2\necho MARK:$RSH_SESSION\n");
        assert_eq!(marker(&picked), second, "{picked}");
        let (_, reordered) = run_text(&ls, "");
        let first_now = reordered.lines().find(|line| line.starts_with("[1] ")).unwrap();
        assert_eq!(first_now.split_whitespace().nth(2).unwrap(), second_name);
        let (_, again) = run_text(&ls, "1\necho MARK:$RSH_SESSION\n");
        assert_eq!(marker(&again), second);
        let (code, killed) = run_text(&["kill", "fixture.example", "two", "--auth", &auth, "--peer", &addr], "");
        assert_eq!(code, 0);
        let two = live.iter().find(|s| s.label == "two").unwrap().id;
        assert!(killed.contains(&format!("killed fixture.example session {two}")), "{killed}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn shell_survives_loss_and_server_rebind() {
        let (server, dir, auth) = setup("recover");
        let auth = auth.display().to_string();
        let with = |addr: &str| -> Vec<String> {
            args(&["--auth", &auth, "--peer", addr, "--name", "work", "fixture.example"])
        };
        let mut out = Vec::new();
        run(&with(&server.addr().to_string()), &mut Cursor::new("export RSH_MARK=kept\n"), &mut out).unwrap();
        server.set_drop_incoming(true);
        let mut lost = Vec::new();
        assert!(run(&with(&server.addr().to_string()), &mut Cursor::new("echo MARK:$RSH_MARK\n"), &mut lost).is_err());
        server.set_drop_incoming(false);
        let mut restored = Vec::new();
        run(&with(&server.addr().to_string()), &mut Cursor::new("echo MARK:$RSH_MARK\n"), &mut restored).unwrap();
        assert!(String::from_utf8_lossy(&restored).contains("MARK:kept"));
        let moved = server.rebind().unwrap();
        let mut again = Vec::new();
        run(&with(&moved.to_string()), &mut Cursor::new("echo MARK:$RSH_MARK\n"), &mut again).unwrap();
        assert!(String::from_utf8_lossy(&again).contains("MARK:kept"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn command_exit_status_is_returned() {
        let (server, dir, auth) = setup("cmd");
        let addr = server.addr().to_string();
        let auth = auth.display().to_string();
        let (code, text) = run_text(&["--auth", &auth, "--peer", &addr, "fixture.example", "--", "echo", "ran;", "exit", "5"], "");
        assert_eq!(code, 5);
        assert!(text.contains("ran"), "{text}");
        let named = ["--auth", &auth, "--peer", &addr, "--name", "job", "fixture.example", "--", "sleep", "5"];
        let mut out = Vec::new();
        let _ = run(&args(&named), &mut Cursor::new(Vec::new()), &mut out);
        let (_, listing) = run_text(&["ls", "--auth", &auth, "--peer", &addr], "");
        assert!(listing.contains(" job "), "{listing}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn help_and_parse() {
        let (_, text) = run_text(&["--help"], "");
        let detach = format!("{}.", client::escape_name(current_escape_key().unwrap_or(client::DEFAULT_ESCAPE)));
        for command in ["<HOST>", "ls", "kill", "serve", "bootstrap", "--name", "--auth", "--peer", "--bind", &detach, "kept until they exit"] {
            assert!(text.contains(command), "{command} in {text}");
        }
        assert!(Options::parse(&args(&["--inspect", "host"])).unwrap().inspect);
        let tmux_inspect = Options::parse(&args(&["--inspect", "--tmux", "host"])).unwrap();
        assert!(tmux_inspect.inspect && tmux_inspect.tmux);
        let opts = Options::parse(&args(&["host", "--name", "x", "--", "ls", "-l"])).unwrap();
        assert_eq!(opts.host.as_deref(), Some("host"));
        assert_eq!(opts.run, args(&["ls", "-l"]));
        assert_eq!(Options::parse(&args(&["host", "work"])).unwrap().name.as_deref(), Some("work"));
        assert!(Options::parse(&args(&["host", "work", "extra"])).is_err());
        assert!(Options::parse(&args(&["host", "work", "--name", "other"])).is_err());
        let named = Options::parse(&args(&["host", "serve"])).unwrap();
        assert!(named.command == Sub::Connect && named.name.as_deref() == Some("serve"), "a subcommand word after the host is a name");
        let tmux_ls = Options::parse(&args(&["host", "--tmux", "ls"])).unwrap();
        assert!(tmux_ls.command == Sub::Connect && tmux_ls.tmux && tmux_ls.name.as_deref() == Some("ls"));
        let named_kill = Options::parse(&args(&["host", "kill"])).unwrap();
        assert!(named_kill.command == Sub::Connect && named_kill.name.as_deref() == Some("kill"));
        let named_test = Options::parse(&args(&["host", "test"])).unwrap();
        assert!(named_test.command == Sub::Connect && named_test.name.as_deref() == Some("test"));
        assert_eq!(Options::parse(&args(&["host", "--name=serve"])).unwrap().name.as_deref(), Some("serve"));
        assert_eq!(resume_command("h", "work", false), "rsh h work");
        assert_eq!(resume_command("h", "serve", false), "rsh h --name=serve");
        assert_eq!(resume_command("h", "-x", false), "rsh h --name=-x");
        assert_eq!(resume_command("h", "main", true), "rsh h main --tmux");
        assert_eq!(Options::parse(&args(&["h", "--name=-x"])).unwrap().name.as_deref(), Some("-x"));
        assert!(Options::parse(&args(&["--bogus"])).is_err());
        let serve = Options::parse(&args(&["serve", "upgrade", "--bind", "127.0.0.1:1", "--authorized", "/x"])).unwrap();
        assert!(serve.command == Sub::Upgrade && serve.bind.is_some());
        assert!(Options::parse(&args(&["--bind", "127.0.0.1:1", "bootstrap", "--client", "me@box"])).unwrap().command == Sub::Bootstrap);
        let kill = Options::parse(&args(&["kill", "box", "two"])).unwrap();
        assert_eq!((kill.host.as_deref(), kill.target.as_deref()), (Some("box"), Some("two")));
        assert!(Options::parse(&args(&["--version"])).unwrap().command == Sub::Version);
        let (code, text) = run_text(&["serve", "--help"], "");
        assert!(code == 0 && text.contains("upgrade"), "{text}");
        assert_eq!(crate::remote::shell_quote("a b'c"), "'a b'\\''c'");
        assert_eq!(ssh_host("me@box"), "box");
        assert_eq!(printable("a\x1b]2;x\x07b\u{9b}c"), "a]2;xbc");
    }

    #[test]
    fn bootstrap_prints_token_and_starts_server() {
        let dir = std::env::temp_dir().join(format!("rsh-boot-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let auth = dir.join("auth");
        let sock = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let port = sock.local_addr().unwrap().port();
        drop(sock);
        let bind = format!("127.0.0.1:{port}");
        let auth_text = auth.display().to_string();
        let server = Server::start(bind.parse().unwrap(), &AuthStore::new(), Some(auth.clone()), None).unwrap();
        let (code, text) = run_text(&["bootstrap", "--authorized", &auth_text, "--bind", &bind, "--client", "me@box"], "");
        assert_eq!(code, 0);
        let line = text.lines().find(|l| l.starts_with("RSH CONNECT ")).unwrap();
        let token = line.split_whitespace().nth(3).unwrap().to_string();
        assert_eq!(line.split_whitespace().nth(2).unwrap(), port.to_string());
        assert_eq!(AuthStore::load(&auth).unwrap().token("client:me@box"), Some(token.as_str()));
        let (_, again) = run_text(&["bootstrap", "--authorized", &auth_text, "--bind", &bind, "--client", "me@box"], "");
        assert!(again.contains(&token));
        drop(server);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn bootstrap_keeps_the_address_a_server_was_given() {
        let words = |line: &str| line.split_whitespace().map(str::to_string).collect::<Vec<_>>();
        let vpn: SocketAddr = "100.109.151.75:2222".parse().unwrap();
        let every: SocketAddr = "0.0.0.0:2222".parse().unwrap();
        let running = words("/home/me/.rsh/bin/rsh serve --bind 100.109.151.75:2222 --authorized /a");
        assert_eq!(choose_bind(Some(&running), None, 2222), vpn, "a VPN-only server stays on the VPN");
        let ps = vec!["/home/me/.rsh/bin/rsh serve --bind=[::1]:2222".to_string()];
        assert_eq!(choose_bind(Some(&ps), None, 2222), "[::1]:2222".parse().unwrap(), "ps prints one line");
        let plain = words("rsh serve --authorized /a");
        assert_eq!(choose_bind(Some(&plain), Some(vpn), 2222), every, "the running server outranks the plist");
        assert_eq!(choose_bind(None, Some(vpn), 2222), vpn, "no server: the LaunchAgent's address");
        assert_eq!(choose_bind(None, Some("100.1.1.1:2300".parse().unwrap()), 2222), every, "another port's");
        assert_eq!(choose_bind(None, None, 2222), every);

        let home = std::env::temp_dir().join(format!("rsh-plist-{}", std::process::id()));
        let _ = fs::remove_dir_all(&home);
        let auth = home.join(".rsh").join("authorized");
        assert_eq!(launch_agent_bind(&home, &auth), None);
        write_launch_agent(&home, Path::new("/x/rsh"), "100.109.151.75:2222", &auth, None).unwrap();
        assert_eq!(launch_agent_bind(&home, &auth), Some(vpn));
        assert_eq!(launch_agent_bind(&home, &home.join("other")), None, "a plist for another auth file");
        assert_eq!(kept_bind(&home, &auth, 2222), vpn);
        let _ = fs::remove_dir_all(&home);

        // macOS `ps` joins arguments, so an auth path with a space is found whole.
        let spaced = home.join("my auth").join("authorized");
        fs::create_dir_all(spaced.parent().unwrap()).unwrap();
        fs::write(&spaced, "").unwrap();
        let joined = vec![format!("/x/rsh serve --bind 100.109.151.75:2222 --authorized {}", spaced.display())];
        let me = std::process::id() as i32;
        assert!(serves(me, &joined, &home, &spaced, 2222));
        assert!(!serves(me, &joined, &home, &spaced, 2223), "another port");
        assert!(!serves(me, &joined, &home, &auth, 2222), "another auth file");
        // A file whose path is a prefix of the server's is not its auth file,
        // whether the arguments come apart (`/proc`) or joined (`ps`).
        let short = home.join("my");
        fs::write(&short, "").unwrap();
        let backup = home.join("my backup");
        fs::write(&backup, "").unwrap();
        let split = vec![
            "/x/rsh".to_string(),
            "serve".to_string(),
            "--bind".to_string(),
            "0.0.0.0:2222".to_string(),
            "--authorized".to_string(),
            backup.display().to_string(),
        ];
        assert!(serves(me, &split, &home, &backup, 2222));
        assert!(!serves(me, &split, &home, &short, 2222), "argv: a prefix");
        let line = vec![split.join(" ")];
        assert!(serves(me, &line, &home, &backup, 2222));
        assert!(!serves(me, &line, &home, &short, 2222), "ps line: a prefix");
        let more = vec![format!("{} --disconnect-timeout 60", split.join(" "))];
        assert!(serves(me, &more, &home, &backup, 2222), "ps line: the path ends at the next option");
        // A relative auth argument is read from the server's working
        // directory (here this test's), and must name the same file there.
        let relative = |line: &str| line.split(' ').map(String::from).collect::<Vec<_>>();
        let cwd = env::current_dir().unwrap();
        assert_eq!(
            process_cwd(me).and_then(|dir| fs::canonicalize(dir).ok()),
            fs::canonicalize(&cwd).ok(),
            "a process's working directory, without any tool on PATH"
        );
        let plain = relative("rsh serve --authorized authorized");
        assert!(serves(me, &plain, &home, &cwd.join("authorized"), 2222));
        assert!(!serves(me, &plain, &home, &home.join(".rsh/authorized"), 2222), "same name, another directory");
        assert!(!serves(me, &relative("rsh serve --authorized other"), &home, &cwd.join("authorized"), 2222), "another name");
        assert!(!serves(i32::MAX, &plain, &home, &cwd.join("authorized"), 2222), "no such process: no directory");
        let rel_line = vec!["rsh serve --bind 10.0.0.5:2222 --authorized my backup".to_string()];
        assert!(!serves(me, &rel_line, &home, &backup, 2222), "ps line: relative, other directory");
        assert_eq!(crate::upgrade::serve_bind(&joined), Some(vpn));
        let _ = fs::remove_dir_all(&home);

        // An address the host lacks stops bootstrap before it stops a server.
        assert!(check_bindable("127.0.0.1:2222".parse().unwrap()).is_ok());
        assert!(check_bindable("[::1]:2222".parse().unwrap()).is_ok());
        let gone = check_bindable("192.0.2.1:2222".parse().unwrap()).unwrap_err();
        assert!(gone.contains("192.0.2.1:2222"), "{gone}");
        // Any failure stops it, not only a missing address: here a link-local
        // address on an interface the host does not have.
        assert!(check_bindable("[fe80::1%999]:2222".parse().unwrap()).is_err());
    }

    #[test]
    fn bootstrap_only_stops_the_selected_listener() {
        let home = Path::new("/home/test");
        let auth = Path::new("/tmp/auth --backup");
        let bind = "127.0.0.1:2222".parse().unwrap();
        let args = ["rsh", "--bind", "127.0.0.1:2222", "--authorized", "/tmp/auth --backup", "serve"]
            .map(String::from);
        assert!(serves_at(1, &args, home, auth, bind));
        assert!(!serves_at(1, &args, home, auth, "[::1]:2222".parse().unwrap()));
        assert!(!serves_at(1, &args, home, Path::new("/tmp/auth"), bind));
        let line = ["rsh serve --bind 127.0.0.1:2222 --authorized /tmp/auth --backup".to_string()];
        assert!(serves_at(1, &line, home, auth, bind));
        assert!(!serves_at(1, &line, home, Path::new("/tmp/auth"), bind));
        for cmd in [
            "rsh --bind 127.0.0.1:2222 serve upgrade",
            "rsh serve --bind 127.0.0.1:2222 upgrade",
            "rsh serve --bind 127.0.0.1:2222 install",
            "rsh --auth a host serve",
        ] {
            let args = cmd.split_whitespace().map(String::from).collect::<Vec<_>>();
            assert!(Options::parse(&args[1..]).unwrap().command != Sub::Serve);
            assert!(!crate::upgrade::is_rsh_serve(&args), "{cmd}");
        }
    }

    #[test]
    fn bootstrap_reads_the_address_of_the_running_server() {
        let dir = std::env::temp_dir().join(format!("rsh-kept-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let auth = dir.join(".rsh").join("authorized");
        fs::create_dir_all(auth.parent().unwrap()).unwrap();
        fs::write(&auth, "").unwrap();
        let port = std::net::UdpSocket::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        // A process whose command line is an `rsh serve` on 127.0.0.1. No
        // environment: macOS `ps` shows it after a rewritten `$0`.
        let line = format!("rsh serve --bind 127.0.0.1:{port} --authorized {}", auth.display());
        let script = format!("$0 = q{{{line}}}; sleep 30");
        let Ok(mut server) = Command::new("/usr/bin/perl").args(["-e", &script]).env_clear().spawn() else {
            return; // no perl to stand in for a server
        };
        let pid = server.id() as i32;
        let deadline = Instant::now() + Duration::from_secs(3);
        while !crate::upgrade::process_args(pid).is_some_and(|args| crate::upgrade::is_rsh_serve(&args)) {
            assert!(Instant::now() < deadline, "{:?}", crate::upgrade::process_args(pid));
            thread::sleep(Duration::from_millis(20));
        }
        let kept: SocketAddr = format!("127.0.0.1:{port}").parse().unwrap();
        assert_eq!(kept_bind(&dir, &auth, port), kept, "found among the user's processes, no pidfile");
        fs::write(crate::upgrade::pidfile(&auth, port), format!("{pid} 0 /x/rsh\n")).unwrap();
        assert_eq!(kept_bind(&dir, &auth, port), kept, "named by its pidfile");
        let other = port.wrapping_add(1);
        fs::write(crate::upgrade::pidfile(&auth, other), format!("{pid} 0 /x/rsh\n")).unwrap();
        assert_eq!(
            kept_bind(&dir, &auth, other),
            SocketAddr::from(([0, 0, 0, 0], other)),
            "a stale pidfile naming the server of another port"
        );
        assert!(pidfile_server(&dir, &auth, other).is_none(), "nor is it signalled for an upgrade");
        assert!(pidfile_server(&dir, &auth, port).is_some_and(|(s, _)| s.pid == pid));
        assert_eq!(kept_bind(&dir, &dir.join("other"), port), SocketAddr::from(([0, 0, 0, 0], port)), "another auth file");
        let _ = server.kill();
        let _ = server.wait();
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn bootstrap_links_rsh_into_local_bin() {
        use std::os::unix::fs::PermissionsExt;
        let home = std::env::temp_dir().join(format!("rsh-link-{}", std::process::id()));
        let _ = fs::remove_dir_all(&home);
        let exe = home.join(".rsh").join("bin").join("rsh");
        fs::create_dir_all(exe.parent().unwrap()).unwrap();
        fs::write(&exe, "").unwrap();
        // A shell whose PATH has ~/.local/bin, and one whose PATH does not.
        let shell = |name: &str, path: &str| {
            let file = home.join(name);
            fs::write(&file, format!("#!/bin/sh\necho banner\nprintf '\\nRSH-PATH:%s\\n' '{path}'\n")).unwrap();
            fs::set_permissions(&file, fs::Permissions::from_mode(0o755)).unwrap();
            file.display().to_string()
        };
        let good = shell("good", &format!("/usr/bin:{}", home.join(".local/bin").display()));
        let bad = shell("bad", "/usr/bin:/bin");
        // An rc file that leaves a job running does not hold bootstrap, and
        // the shell sees a clean environment, not this process's PATH.
        let slow = home.join("slow");
        fs::write(&slow, "#!/bin/sh\nsleep 30 &\nprintf '\\nRSH-PATH:%s\\n' \"$PATH\"\nsleep 30\n").unwrap();
        fs::set_permissions(&slow, fs::Permissions::from_mode(0o755)).unwrap();
        let started = Instant::now();
        let note = link_on_path(&home, &exe, &slow.display().to_string());
        assert!(started.elapsed() < Duration::from_secs(2), "{:?}", started.elapsed());
        assert!(note.unwrap().contains("not on PATH"), "the answer counts though the job runs on");
        let mute = home.join("mute");
        fs::write(&mute, "#!/bin/sh\nsleep 30\n").unwrap();
        fs::set_permissions(&mute, fs::Permissions::from_mode(0o755)).unwrap();
        let started = Instant::now();
        assert_eq!(link_on_path(&home, &exe, &mute.display().to_string()), None, "no answer in time: no note");
        assert!(started.elapsed() < Duration::from_secs(5));
        let env = home.join("env");
        fs::write(&env, "#!/bin/sh\nprintf '\\nRSH-PATH:%s\\n' \"$PATH\"\n").unwrap();
        fs::set_permissions(&env, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(link_on_path(&home, &exe, &env.display().to_string()).unwrap().contains("not on PATH"));
        assert_eq!(link_on_path(&home, &exe, &good), None);
        let link = home.join(".local/bin/rsh");
        assert_eq!(fs::canonicalize(&link).unwrap(), fs::canonicalize(&exe).unwrap());
        assert!(link_on_path(&home, &exe, &bad).unwrap().contains("not on PATH"));
        // A link to a removed rsh is replaced; another program is left alone.
        fs::remove_file(&link).unwrap();
        std::os::unix::fs::symlink(home.join("gone"), &link).unwrap();
        assert_eq!(link_on_path(&home, &exe, &good), None);
        assert_eq!(fs::canonicalize(&link).unwrap(), fs::canonicalize(&exe).unwrap());
        fs::remove_file(&link).unwrap();
        fs::write(&link, "mine").unwrap();
        assert!(link_on_path(&home, &exe, &good).unwrap().contains("another program"));
        assert_eq!(fs::read_to_string(&link).unwrap(), "mine");
        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn serve_launch_agent_runs_at_load() {
        let home = std::env::temp_dir().join(format!("rsh-agent-{}", std::process::id()));
        let _ = fs::remove_dir_all(&home);
        let bin = home.join("bin").join("rsh");
        let authorized = home.join("auth").join("authorized");
        let path = write_launch_agent(&home, &bin, "0.0.0.0:2222", &authorized, Some(Duration::from_secs(9))).unwrap();
        let text = fs::read_to_string(&path).unwrap();
        assert!(text.contains("<key>RunAtLoad</key>"));
        assert!(text.contains("<key>KeepAlive</key>"));
        assert!(text.contains("<string>serve</string>"));
        assert!(text.contains("<string>0.0.0.0:2222</string>"));
        assert!(text.contains(&bin.display().to_string()));
        assert!(text.contains(&format!("<string>{}</string>", authorized.display())));
        assert!(text.contains("<string>--disconnect-timeout</string>\n    <string>9</string>"));
        let _ = fs::remove_dir_all(&home);
    }

    /// Bug #33 (3bbb1be): Every subcommand keyword as second positional rewrites
    /// cleanly to session name, and `loopback_for` preserves family/port and is never unspecified.
    #[test]
    fn prop_33_subcommand_rewrite_and_loopback_for() {
        for sub in ["ls", "kill", "serve", "bootstrap", "test"] {
            let argv = ["mybox.example", sub].map(String::from);
            let opts = Options::parse(&argv).expect("parse host + subcmd name");
            assert!(matches!(opts.command, Sub::Connect), "sub={sub}");
            assert_eq!(opts.host.as_deref(), Some("mybox.example"));
            assert_eq!(opts.name.as_deref(), Some(sub));
        }
        for bind in [
            "0.0.0.0:2222".parse::<SocketAddr>().unwrap(),
            "127.0.0.1:3333".parse::<SocketAddr>().unwrap(),
            "10.0.0.5:4444".parse::<SocketAddr>().unwrap(),
            "[::]:5555".parse::<SocketAddr>().unwrap(),
            "[::1]:6666".parse::<SocketAddr>().unwrap(),
        ] {
            let lb = loopback_for(bind);
            assert_eq!(lb.is_ipv6(), bind.is_ipv6());
            assert_eq!(lb.port(), bind.port());
            assert!(!lb.ip().is_unspecified());
        }
    }
}
