use std::ffi::{CStr, CString};
use std::io::{self};

#[repr(C)]
struct Winsize {
    row: u16,
    col: u16,
    xpixel: u16,
    ypixel: u16,
}

use libc::{TIOCGWINSZ, TIOCSCTTY, TIOCSWINSZ};

/// Environment names a client may set in the remote shell.
pub const FORWARDED_ENV: &[&str] = &["TERM", "COLORTERM", "LANG", "LC_ALL", "LC_CTYPE", "LC_MESSAGES", "TERM_PROGRAM"];

pub struct SpawnOptions<'a> {
    pub session_id: u64,
    pub cols: u16,
    pub rows: u16,
    /// `NAME=value` pairs from the client, limited to [`FORWARDED_ENV`].
    pub env: &'a [String],
    /// Run `$SHELL -c` with these words joined by spaces instead of a login shell.
    pub command: &'a [String],
}

/// A child process on a pseudo terminal. The master fd is non-blocking and
/// read by the server's poll loop; nothing is buffered here.
pub struct Pty {
    fd: i32,
    pid: i32,
    /// The program changed how the terminal reads, so asking for unread
    /// input is no longer free of effects (macOS, [`Pty::unread`]).
    #[cfg(target_os = "macos")]
    modes_changed: std::cell::Cell<bool>,
}

impl Pty {
    pub fn spawn(opts: &SpawnOptions) -> io::Result<Self> {
        unsafe { spawn_pty(opts) }
    }

    pub fn fd(&self) -> i32 {
        self.fd
    }

    /// Takes over a master fd and child handed over by a previous process.
    pub fn adopt(fd: i32, pid: i32) -> Self {
        unsafe {
            libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC);
            let flags = libc::fcntl(fd, libc::F_GETFL);
            if flags >= 0 {
                libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK);
            }
        }
        Self::new(fd, pid)
    }

    fn new(fd: i32, pid: i32) -> Self {
        Self {
            fd,
            pid,
            #[cfg(target_os = "macos")]
            modes_changed: std::cell::Cell::new(false),
        }
    }

    pub fn pid(&self) -> i32 {
        self.pid
    }

    /// Ok(0) means the slave side is gone (EIO on Linux, 0 on macOS).
    pub fn read(&self, buf: &mut [u8]) -> io::Result<usize> {
        let n = unsafe { libc::read(self.fd, buf.as_mut_ptr().cast(), buf.len()) };
        if n >= 0 {
            return Ok(n as usize);
        }
        let err = io::Error::last_os_error();
        if err.raw_os_error() == Some(libc::EIO) {
            return Ok(0);
        }
        Err(err)
    }

    pub fn write(&self, bytes: &[u8]) -> io::Result<usize> {
        let n = unsafe { libc::write(self.fd, bytes.as_ptr().cast(), bytes.len()) };
        if n >= 0 {
            Ok(n as usize)
        } else {
            Err(io::Error::last_os_error())
        }
    }

    /// Whether the terminal holds input its program has not read. An
    /// unfinished line does not count while the terminal reads by lines.
    pub fn unread(&self) -> bool {
        self.unread_bytes().is_some_and(|n| n > 0)
    }

    /// Here the master shares the terminal's input queue. Once a line editor
    /// has turned line mode off and on again, `PENDIN` is set and FIONREAD
    /// would echo what waits: type-ahead twice, a password for `read -s` in
    /// clear. So this only covers a program that is still starting.
    #[cfg(target_os = "macos")]
    fn unread_bytes(&self) -> Option<i32> {
        let mut modes: libc::termios = unsafe { std::mem::zeroed() };
        // This fails until the child has opened the terminal.
        if self.modes_changed.get() || unsafe { libc::tcgetattr(self.fd, &mut modes) } != 0 {
            return None;
        }
        if modes.c_lflag & libc::ICANON == 0 || modes.c_lflag & libc::PENDIN != 0 {
            self.modes_changed.set(true);
            return None;
        }
        fionread(self.fd)
    }

    /// Here only the slave knows. It is opened just while the child has it
    /// open: closing the only slave would look like the end of the session.
    /// A starting shell may read something else meanwhile and keep it under
    /// another number, as zsh does with Powerlevel10k's instant prompt.
    #[cfg(target_os = "linux")]
    fn unread_bytes(&self) -> Option<i32> {
        use std::os::fd::AsRawFd;
        use std::os::unix::fs::OpenOptionsExt;
        let mut name = [0 as libc::c_char; libc::PATH_MAX as usize];
        if unsafe { libc::ptsname_r(self.fd, name.as_mut_ptr(), name.len()) } != 0 {
            return None;
        }
        let slave = std::path::Path::new(unsafe { CStr::from_ptr(name.as_ptr()) }.to_str().ok()?);
        let files = std::path::PathBuf::from(format!("/proc/{}/fd", self.pid));
        let is_slave = |file: std::path::PathBuf| std::fs::read_link(file).is_ok_and(|to| to == slave);
        if !is_slave(files.join("0")) && !std::fs::read_dir(&files).ok()?.flatten().any(|file| is_slave(file.path())) {
            return None;
        }
        let slave = std::fs::OpenOptions::new().read(true).custom_flags(libc::O_NOCTTY | libc::O_NONBLOCK).open(slave).ok()?;
        fionread(slave.as_raw_fd())
    }

    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    fn unread_bytes(&self) -> Option<i32> {
        None
    }

    pub fn resize(&self, cols: u16, rows: u16) {
        let size = Winsize {
            row: rows.max(1),
            col: cols.max(1),
            xpixel: 0,
            ypixel: 0,
        };
        unsafe {
            libc::ioctl(self.fd, TIOCSWINSZ as _, &size);
        }
    }

    /// Sends SIGHUP to the session's process group, as a closing terminal would.
    pub fn hangup(&self) {
        unsafe {
            libc::kill(-self.pid, libc::SIGHUP);
            libc::kill(self.pid, libc::SIGHUP);
        }
    }

    pub fn kill(&self) {
        kill_group(self.pid);
    }
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn fionread(fd: i32) -> Option<i32> {
    let mut n: libc::c_int = 0;
    (unsafe { libc::ioctl(fd, libc::FIONREAD as _, &mut n) } == 0).then_some(n)
}

pub fn kill_group(pid: i32) {
    unsafe {
        libc::kill(-pid, libc::SIGKILL);
        libc::kill(pid, libc::SIGKILL);
    }
}

/// Exit status of a finished child without blocking: the exit code, or
/// 128 + signal number like a shell reports it.
pub fn try_wait(pid: i32) -> Option<i32> {
    let mut status = 0;
    loop {
        let waited = unsafe { libc::waitpid(pid, &mut status, libc::WNOHANG) };
        if waited == pid {
            if libc::WIFEXITED(status) {
                return Some(libc::WEXITSTATUS(status));
            }
            if libc::WIFSIGNALED(status) {
                return Some(128 + libc::WTERMSIG(status));
            }
            return Some(-1);
        }
        if waited < 0 {
            if io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) {
                continue;
            }
            return Some(-1);
        }
        return None;
    }
}

impl Drop for Pty {
    fn drop(&mut self) {
        unsafe {
            libc::close(self.fd);
        }
    }
}

unsafe fn spawn_pty(opts: &SpawnOptions) -> io::Result<Pty> {
    let mut master = libc::posix_openpt(libc::O_RDWR | libc::O_NOCTTY | libc::O_CLOEXEC);
    if master < 0 {
        master = libc::posix_openpt(libc::O_RDWR | libc::O_NOCTTY);
    }
    if master < 0 || libc::grantpt(master) != 0 || libc::unlockpt(master) != 0 {
        if master >= 0 {
            libc::close(master);
        }
        return Err(io::Error::other("open pty"));
    }
    #[cfg(target_os = "linux")]
    let slave_name = {
        let mut name = [0 as libc::c_char; libc::PATH_MAX as usize];
        let error = libc::ptsname_r(master, name.as_mut_ptr(), name.len());
        if error != 0 {
            libc::close(master);
            return Err(io::Error::from_raw_os_error(error));
        }
        CStr::from_ptr(name.as_ptr()).to_owned()
    };
    #[cfg(not(target_os = "linux"))]
    let slave_name = {
        static PTSNAME_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let _guard = PTSNAME_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        let name_ptr = libc::ptsname(master);
        if name_ptr.is_null() {
            libc::close(master);
            return Err(io::Error::other("ptsname"));
        }
        CString::new(CStr::from_ptr(name_ptr).to_bytes()).map_err(|_| {
            libc::close(master);
            io::Error::other("slave name")
        })?
    };
    let account = user_account();
    let shell_c = CString::new(account.shell.clone()).unwrap_or_else(|_| CString::new("/bin/sh").expect("sh"));
    let home_c = CString::new(account.home.clone()).unwrap_or_else(|_| CString::new("/").expect("root"));
    let shell_name = std::path::Path::new(&account.shell)
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("sh")
        .to_string();
    let args: Vec<CString> = if opts.command.is_empty() {
        vec![CString::new(format!("-{shell_name}")).expect("login argv")]
    } else {
        let joined = opts.command.join(" ").replace('\0', "");
        vec![
            CString::new(shell_name).expect("argv0"),
            CString::new("-c").expect("-c"),
            CString::new(joined).expect("command"),
        ]
    };
    let mut argv: Vec<*const libc::c_char> = args.iter().map(|arg| arg.as_ptr()).collect();
    argv.push(std::ptr::null());
    let env_owned = child_env(&account, opts);
    let mut envp: Vec<*const libc::c_char> = env_owned.iter().map(|item| item.as_ptr()).collect();
    envp.push(std::ptr::null());
    let flags = libc::fcntl(master, libc::F_GETFL);
    if flags >= 0 {
        libc::fcntl(master, libc::F_SETFL, flags | libc::O_NONBLOCK);
    }
    libc::fcntl(master, libc::F_SETFD, libc::FD_CLOEXEC);
    let (cols, rows) = (opts.cols.max(1), opts.rows.max(1));
    let pid = libc::fork();
    if pid < 0 {
        libc::close(master);
        return Err(io::Error::other("fork"));
    }
    if pid == 0 {
        libc::setsid();
        let slave = libc::open(slave_name.as_ptr(), libc::O_RDWR);
        if slave < 0 {
            libc::_exit(127);
        }
        prepare_slave(slave, cols, rows);
        libc::ioctl(slave, TIOCSCTTY as _, 0);
        libc::dup2(slave, 0);
        libc::dup2(slave, 1);
        libc::dup2(slave, 2);
        if slave > 2 {
            libc::close(slave);
        }
        libc::close(master);
        for signal in [libc::SIGPIPE, libc::SIGHUP, libc::SIGINT, libc::SIGQUIT, libc::SIGTERM, libc::SIGCHLD, libc::SIGWINCH, libc::SIGTSTP, libc::SIGTTIN, libc::SIGTTOU] {
            libc::signal(signal, libc::SIG_DFL);
        }
        let mut empty: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut empty);
        libc::sigprocmask(libc::SIG_SETMASK, &empty, std::ptr::null_mut());
        libc::chdir(home_c.as_ptr());
        libc::execve(shell_c.as_ptr(), argv.as_ptr(), envp.as_ptr());
        libc::_exit(127);
    }
    Ok(Pty::new(master, pid))
}

fn child_env(account: &Account, opts: &SpawnOptions) -> Vec<CString> {
    let mut vars: Vec<(String, String)> = std::env::vars()
        .filter(|(key, _)| {
            !matches!(key.as_str(), "HOME" | "USER" | "LOGNAME" | "SHELL" | "PWD" | "OLDPWD" | "RSH_SESSION" | "TMUX" | "TMUX_PANE" | "STY")
                && !FORWARDED_ENV.contains(&key.as_str())
        })
        .collect();
    if !vars.iter().any(|(key, _)| key == "PATH") {
        vars.push(("PATH".into(), "/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin".into()));
    }
    for (key, value) in [
        ("HOME", account.home.as_str()),
        ("PWD", account.home.as_str()),
        ("USER", account.name.as_str()),
        ("LOGNAME", account.name.as_str()),
        ("SHELL", account.shell.as_str()),
    ] {
        vars.push((key.into(), value.into()));
    }
    let mut term = None;
    for item in opts.env {
        if let Some((key, value)) = item.split_once('=') {
            if FORWARDED_ENV.contains(&key) && !value.contains('\0') {
                if key == "TERM" {
                    term = Some(value.to_string());
                } else {
                    vars.push((key.into(), value.into()));
                }
            }
        }
    }
    let term = term.filter(|t| !t.is_empty() && t != "dumb").unwrap_or_else(|| "xterm-256color".into());
    vars.push(("TERM".into(), term));
    vars.push(("RSH_SESSION".into(), opts.session_id.to_string()));
    vars.into_iter()
        .filter_map(|(key, value)| CString::new(format!("{key}={value}")).ok())
        .collect()
}

struct Account {
    name: String,
    home: String,
    shell: String,
}

unsafe fn prepare_slave(slave: i32, cols: u16, rows: u16) {
    let mut tio: libc::termios = std::mem::zeroed();
    if libc::tcgetattr(slave, &mut tio) == 0 {
        tio.c_iflag |= libc::ICRNL | libc::IXON | libc::IUTF8;
        tio.c_oflag |= libc::OPOST | libc::ONLCR;
        tio.c_lflag |= libc::ISIG | libc::ICANON | libc::ECHO | libc::ECHOE | libc::ECHOK | libc::ECHOCTL | libc::ECHOKE | libc::IEXTEN;
        tio.c_cc[libc::VMIN] = 1;
        tio.c_cc[libc::VTIME] = 0;
        libc::tcsetattr(slave, libc::TCSANOW, &tio);
    }
    let size = Winsize {
        row: rows,
        col: cols,
        xpixel: 0,
        ypixel: 0,
    };
    libc::ioctl(slave, TIOCSWINSZ as _, &size);
}

/// The user's login shell, as sessions run it.
pub fn login_shell() -> String {
    user_account().shell
}

/// For tests: zsh sessions of this process and its children start with
/// `tests/shell/.zshrc` instead of the developer's own startup files. Those
/// can take seconds, load plugins after the first prompt, and record what
/// a test types in the history.
#[doc(hidden)]
pub fn plain_test_shell() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| std::env::set_var("ZDOTDIR", concat!(env!("CARGO_MANIFEST_DIR"), "/tests/shell")));
}

fn user_account() -> Account {
    let mut name = std::env::var("USER").unwrap_or_else(|_| "user".to_string());
    let mut home = std::env::var("HOME").unwrap_or_else(|_| "/".to_string());
    let mut shell = std::env::var("SHELL").unwrap_or_else(|_| "/bin/sh".to_string());
    unsafe {
        let suggested = libc::sysconf(libc::_SC_GETPW_R_SIZE_MAX);
        let mut size = if suggested > 0 { suggested as usize } else { 16_384 };
        let mut buf = Vec::<libc::c_char>::new();
        let uid = libc::geteuid();
        loop {
            if buf.try_reserve(size - buf.len()).is_err() {
                break;
            }
            buf.resize(size, 0);
            let mut pw: libc::passwd = std::mem::zeroed();
            let mut result = std::ptr::null_mut();
            let error = libc::getpwuid_r(uid, &mut pw, buf.as_mut_ptr(), buf.len(), &mut result);
            if error == libc::ERANGE {
                let Some(next) = size.checked_mul(2) else { break };
                size = next;
                continue;
            }
            if error == 0 && !result.is_null() {
                if let Some(value) = c_string(pw.pw_name) {
                    name = value;
                }
                if let Some(value) = c_string(pw.pw_dir) {
                    home = value;
                }
                if let Some(value) = c_string(pw.pw_shell) {
                    if !value.is_empty() {
                        shell = value;
                    }
                }
            }
            break;
        }
    }
    if shell.is_empty() || !std::path::Path::new(&shell).exists() {
        shell = "/bin/sh".to_string();
    }
    if home.is_empty() {
        home = "/".to_string();
    }
    Account { name, home, shell }
}

fn c_string(ptr: *const libc::c_char) -> Option<String> {
    if ptr.is_null() {
        return None;
    }
    unsafe { CStr::from_ptr(ptr).to_str().ok().map(str::to_string) }
}

pub fn is_tty(fd: i32) -> bool {
    unsafe { libc::isatty(fd) == 1 }
}

pub fn window_size(fd: i32) -> (u16, u16) {
    let mut size = Winsize {
        row: 24,
        col: 80,
        xpixel: 0,
        ypixel: 0,
    };
    unsafe {
        if libc::ioctl(fd, TIOCGWINSZ as _, &mut size) == 0 && size.col > 0 && size.row > 0 {
            return (size.col, size.row);
        }
    }
    (80, 24)
}

pub struct RawTerm {
    saved: libc::termios,
    fd: i32,
}

impl RawTerm {
    pub fn enter(fd: i32) -> io::Result<Self> {
        unsafe {
            let mut saved: libc::termios = std::mem::zeroed();
            if libc::tcgetattr(fd, &mut saved) != 0 {
                return Err(io::Error::last_os_error());
            }
            let raw = Self { saved, fd };
            raw.reenter()?;
            Ok(raw)
        }
    }

    /// Puts the tty back into raw mode, e.g. after the process was resumed.
    pub fn reenter(&self) -> io::Result<()> {
        unsafe {
            let mut raw = self.saved;
            libc::cfmakeraw(&mut raw);
            raw.c_iflag |= libc::IUTF8;
            raw.c_cc[libc::VMIN] = 1;
            raw.c_cc[libc::VTIME] = 0;
            if libc::tcsetattr(self.fd, libc::TCSADRAIN, &raw) != 0 {
                return Err(io::Error::last_os_error());
            }
        }
        Ok(())
    }

    pub fn restore(&self) {
        unsafe {
            libc::tcsetattr(self.fd, libc::TCSADRAIN, &self.saved);
        }
    }
}

impl Drop for RawTerm {
    fn drop(&mut self) {
        self.restore();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    fn collect(pty: &Pty, until: impl Fn(&str) -> bool) -> String {
        let start = Instant::now();
        let mut all = Vec::new();
        let mut buf = [0u8; 4096];
        // Only ends a hang: a busy machine can take many seconds.
        while start.elapsed() < Duration::from_secs(60) {
            match pty.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => all.extend_from_slice(&buf[..n]),
                Err(_) => std::thread::sleep(Duration::from_millis(10)),
            }
            if until(&String::from_utf8_lossy(&all)) {
                break;
            }
        }
        String::from_utf8_lossy(&all).into_owned()
    }

    #[test]
    fn pty_runs_login_shell_in_home() {
        let env = vec!["TERM=screen".to_string(), "LANG=C.UTF-8".to_string(), "EVIL=1".to_string()];
        plain_test_shell();
        let pty = Pty::spawn(&SpawnOptions {
            session_id: 7,
            cols: 100,
            rows: 40,
            env: &env,
            command: &[],
        })
        .expect("spawn");
        let home = user_account().home;
        std::thread::sleep(Duration::from_millis(200));
        pty.write(b"echo MARK:$RSH_SESSION SIZE:$(stty size) PWD:$PWD T:$TERM E:${EVIL:-none} L:$LANG\n").unwrap();
        let text = collect(&pty, |t| t.contains("L:C.UTF-8"));
        assert!(text.contains("MARK:7"), "{text}");
        assert!(text.contains("SIZE:40 100"), "{text}");
        assert!(text.contains(&format!("PWD:{home}")), "{text}");
        assert!(text.contains("T:screen"), "{text}");
        assert!(text.contains("E:none"), "{text}");
        pty.hangup();
        let start = Instant::now();
        let mut code = None;
        let mut buf = [0u8; 4096];
        while code.is_none() && start.elapsed() < Duration::from_secs(3) {
            while matches!(pty.read(&mut buf), Ok(n) if n > 0) {}
            code = try_wait(pty.pid());
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(code.is_some());
    }

    /// Waits for the killed child. On macOS it cannot finish exiting while
    /// the terminal still holds output nobody has read.
    fn reap(pty: &Pty) {
        let start = Instant::now();
        while try_wait(pty.pid()).is_none() {
            let _ = pty.read(&mut [0u8; 256]);
            assert!(start.elapsed() < Duration::from_secs(30), "the child did not exit");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn unread_input_is_seen_until_the_program_reads_it() {
        let go = std::env::temp_dir().join(format!("rsh-unread-{}", std::process::id()));
        let _ = std::fs::remove_file(&go);
        let command = vec![format!("printf up; until [ -e '{}' ]; do sleep 0.1; done; read line; printf \"got-$line\"; sleep 1", go.display())];
        let pty = Pty::spawn(&SpawnOptions { session_id: 1, cols: 80, rows: 24, env: &[], command: &command }).unwrap();
        let until = |what: &str| {
            let (start, mut seen, mut buf) = (Instant::now(), Vec::new(), [0u8; 256]);
            while !String::from_utf8_lossy(&seen).contains(what) {
                pty.unread(); // also before the child opened the terminal
                assert!(start.elapsed() < Duration::from_secs(30), "no {what}: {}", String::from_utf8_lossy(&seen));
                match pty.read(&mut buf) {
                    Ok(n) if n > 0 => seen.extend_from_slice(&buf[..n]),
                    _ => std::thread::sleep(Duration::from_millis(5)),
                }
            }
        };
        until("up");
        assert!(!pty.unread());
        assert_eq!(pty.write(b"hi\n").unwrap(), 3);
        until("hi"); // the echo comes whether or not the program reads
        assert!(pty.unread());
        std::fs::write(&go, "").unwrap();
        until("got-hi");
        assert!(!pty.unread());
        pty.kill();
        reap(&pty);
        let _ = std::fs::remove_file(&go);
    }

    #[test]
    fn unread_input_is_seen_while_the_program_reads_something_else() {
        let command = vec!["exec 3<&0 </dev/null; printf up; exec sleep 60".to_string()];
        let pty = Pty::spawn(&SpawnOptions { session_id: 1, cols: 80, rows: 24, env: &[], command: &command }).unwrap();
        collect(&pty, |text| text.contains("up"));
        assert!(!pty.unread());
        assert_eq!(pty.write(b"hi\n").unwrap(), 3);
        collect(&pty, |text| text.contains("hi"));
        assert!(pty.unread());
        pty.kill();
        reap(&pty);
    }

    /// Asking must not make the terminal echo input meant for `read -s`.
    #[test]
    fn asking_for_unread_input_does_not_echo_a_password() {
        password_stays_hidden("");
        // Asked for the first time when the password already waits.
        password_stays_hidden("now");
    }

    fn password_stays_hidden(ask_from: &str) {
        let command = vec!["PS1='ready> ' exec bash --norc --noprofile -i".to_string()];
        let pty = Pty::spawn(&SpawnOptions { session_id: 1, cols: 80, rows: 24, env: &[], command: &command }).unwrap();
        let (mut seen, mut buf) = (Vec::new(), [0u8; 256]);
        let mut until = |what: &str| {
            let start = Instant::now();
            loop {
                if String::from_utf8_lossy(&seen).contains(ask_from) {
                    pty.unread();
                }
                match pty.read(&mut buf) {
                    Ok(n) if n > 0 => seen.extend_from_slice(&buf[..n]),
                    _ => std::thread::sleep(Duration::from_millis(5)),
                }
                let text = String::from_utf8_lossy(&seen).into_owned();
                if text.contains(what) {
                    return text;
                }
                assert!(start.elapsed() < Duration::from_secs(30), "no {what}: {text}");
            }
        };
        until("ready> ");
        let input = b"printf n%s ow; sleep 1; read -s p; echo len-${#p}\nhunter2\n";
        assert_eq!(pty.write(input).unwrap(), input.len());
        let text = until("len-7");
        assert!(!text.contains("hunter2"), "{text}");
        pty.kill();
        reap(&pty);
    }

    #[test]
    fn command_exit_code_and_sigpipe_default() {
        let command = vec!["yes | head -n 2; exit 3".to_string()];
        plain_test_shell();
        let pty = Pty::spawn(&SpawnOptions {
            session_id: 1,
            cols: 80,
            rows: 24,
            env: &[],
            command: &command,
        })
        .unwrap();
        let text = collect(&pty, |_| false);
        assert_eq!(text.matches('y').count(), 2, "{text}");
        let start = Instant::now();
        let mut code = None;
        while code.is_none() && start.elapsed() < Duration::from_secs(3) {
            code = try_wait(pty.pid());
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(code, Some(3));
    }
}
