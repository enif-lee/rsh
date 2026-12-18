// Live upgrade of `rsh serve`: on SIGUSR2 the server writes its state to an
// unlinked file, keeps the UDP socket, every pty master and that file open
// across execve(2), and becomes the binary now at its path. The pid stays
// the same, so the shells remain its children; clients see one repaint.

use std::ffi::CString;
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::net::SocketAddr;
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

/// Environment variable naming the fd that holds the handed-over state.
pub const ENV_FD: &str = "RSH_HANDOFF_FD";

static REQUESTED: AtomicBool = AtomicBool::new(false);

extern "C" fn on_usr2(_: libc::c_int) {
    REQUESTED.store(true, Ordering::Relaxed);
}

/// SIGUSR2 asks the server to upgrade; no SA_RESTART so poll() wakes.
pub fn install_handler() {
    unsafe {
        let mut action: libc::sigaction = std::mem::zeroed();
        action.sa_sigaction = on_usr2 as *const () as usize;
        libc::sigemptyset(&mut action.sa_mask);
        libc::sigaction(libc::SIGUSR2, &action, std::ptr::null_mut());
    }
}

pub fn take_request() -> bool {
    REQUESTED.swap(false, Ordering::Relaxed)
}

fn mask_usr2(how: libc::c_int) {
    unsafe {
        let mut set: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut set);
        libc::sigaddset(&mut set, libc::SIGUSR2);
        libc::pthread_sigmask(how, &set, std::ptr::null_mut());
    }
}

/// Lets SIGUSR2 in again once the handler is installed. An upgrade blocks
/// it across execve, where its default action would kill the server.
pub fn unblock_request() {
    mask_usr2(libc::SIG_UNBLOCK);
}

/// `serve-<port>.pid` next to the auth file: one server per port.
pub fn pidfile(auth: &Path, port: u16) -> PathBuf {
    auth.parent().unwrap_or(Path::new(".")).join(format!("serve-{port}.pid"))
}

/// Records this process, when it (re)started and the binary an upgrade
/// will exec; an upgrade rewrites it.
pub fn write_pidfile(path: &Path, exe: &Path) -> io::Result<()> {
    let started = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis()).unwrap_or(0);
    let content = format!("{} {started} {}\n", std::process::id(), exe.display());
    crate::net::write_atomic(path, content.as_bytes())
}

pub struct Running {
    pub pid: i32,
    pub text: String,
    pub exe: PathBuf,
}

/// The server a pidfile names, if that pid is still an rsh process; a stale
/// file whose pid now belongs to something else is ignored.
pub fn running(path: &Path) -> Option<Running> {
    let text = std::fs::read_to_string(path).ok()?;
    let mut words = text.trim_end().splitn(3, ' ');
    let pid: i32 = words.next()?.parse().ok()?;
    let _started = words.next()?;
    let exe = PathBuf::from(words.next().unwrap_or(""));
    if unsafe { libc::kill(pid, 0) } != 0 {
        return None;
    }
    is_rsh_serve(&process_args(pid)?).then_some(Running { pid, text, exe })
}

/// The command line of a process: `/proc` where there is one (no procps
/// needed), `ps` elsewhere.
#[cfg(not(target_os = "macos"))]
pub fn process_args(pid: i32) -> Option<Vec<String>> {
    if let Ok(raw) = std::fs::read(format!("/proc/{pid}/cmdline")) {
        let args: Vec<String> = raw
            .split(|b| *b == 0)
            .filter(|part| !part.is_empty())
            .map(|part| String::from_utf8_lossy(part).into_owned())
            .collect();
        return (!args.is_empty()).then_some(args);
    }
    let out = Command::new("ps").args(["-o", "args=", "-p", &pid.to_string()]).output().ok()?;
    let text = String::from_utf8_lossy(&out.stdout).trim().to_string();
    (!text.is_empty()).then(|| vec![text])
}

/// Keep argument boundaries even when an auth path contains option-like text.
/// KERN_PROCARGS2 returns argc, the executable path, padding, argv, then env.
#[cfg(target_os = "macos")]
pub fn process_args(pid: i32) -> Option<Vec<String>> {
    let mut mib = [libc::CTL_KERN, libc::KERN_PROCARGS2, pid];
    let mut len = 0;
    let mut read = |buf, size: &mut usize| unsafe {
        libc::sysctl(mib.as_mut_ptr(), 3, buf, size, std::ptr::null_mut(), 0) == 0
    };
    read(std::ptr::null_mut(), &mut len).then_some(())?;
    let mut raw = vec![0u8; len];
    read(raw.as_mut_ptr().cast(), &mut len).then_some(())?;
    raw.truncate(len);
    let argc = i32::from_ne_bytes(raw.get(..4)?.try_into().ok()?);
    let data = &raw[4..];
    let rest = &data[data.iter().position(|&b| b == 0)?..];
    let argv = &rest[rest.iter().position(|&b| b != 0)?..];
    let args: Vec<_> = argv
        .split(|&b| b == 0)
        .take(usize::try_from(argc).ok()?)
        .filter(|arg| !arg.is_empty())
        .map(|arg| String::from_utf8_lossy(arg).into_owned())
        .collect();
    (!args.is_empty()).then_some(args)
}

/// Pids of this user's processes.
pub fn own_pids() -> Vec<i32> {
    use std::os::unix::fs::MetadataExt;
    let uid = unsafe { libc::getuid() };
    if let Ok(entries) = std::fs::read_dir("/proc") {
        return entries
            .flatten()
            .filter_map(|entry| {
                let pid = entry.file_name().to_str()?.parse::<i32>().ok()?;
                (entry.metadata().ok()?.uid() == uid).then_some(pid)
            })
            .collect();
    }
    Command::new("ps")
        .args(["-U", &uid.to_string(), "-o", "pid="])
        .output()
        .map(|out| {
            String::from_utf8_lossy(&out.stdout)
                .split_whitespace()
                .filter_map(|pid| pid.parse().ok())
                .collect()
        })
        .unwrap_or_default()
}

fn is_system_bin_wrapper(token: &str) -> bool {
    if Path::new(token).is_file() {
        return true;
    }
    matches!(
        Path::new(token).parent().and_then(|p| p.to_str()),
        Some("/bin" | "/usr/bin" | "/sbin" | "/usr/sbin" | "/usr/local/bin")
    )
}

fn split_single_serve_line(line: &str) -> Option<Vec<String>> {
    // `ps -o args=` joins argv with spaces, so a binary path containing spaces
    // like `/Users/foo bar/rsh serve --bind ...` would split wrong on plain
    // whitespace. Scan every `" serve"` boundary so paths like
    // `/Users/my server/rsh serve ...` still match at the real subcommand.
    for (idx, _) in line.match_indices(" serve") {
        let prefix = &line[..idx];
        let rest = &line[idx + " serve".len()..];
        if !rest.is_empty() && !rest.starts_with(' ') {
            continue;
        }
        if rest.split_whitespace().next().is_some_and(|tok| !tok.starts_with('-')) {
            continue;
        }
        let basename = Path::new(prefix).file_name().and_then(|s| s.to_str()).unwrap_or("");
        if !basename.starts_with("rsh") || basename.contains(' ') {
            continue;
        }
        let valid_path = if !prefix.contains(' ') || Path::new(prefix).is_file() {
            true
        } else {
            let first = prefix.split_whitespace().next().unwrap_or("");
            (prefix.starts_with('/') || prefix.starts_with("./"))
                && !prefix.contains(" -")
                && !prefix.contains(" /")
                && !prefix.contains(" ./")
                && !prefix.contains(" ~")
                && !prefix.contains(" .")
                && !prefix.contains('=')
                && !is_system_bin_wrapper(first)
        };
        if valid_path {
            let mut out = vec![prefix.to_string(), "serve".to_string()];
            out.extend(rest.split_whitespace().map(str::to_string));
            return Some(out);
        }
    }
    None
}

fn split_cmdline(args: &[String]) -> Vec<String> {
    if args.is_empty() {
        return Vec::new();
    }
    if args.len() > 1 {
        // On Linux `/proc/<pid>/cmdline`, argv is NUL-separated, so paths with
        // spaces stay intact in `args[0]`. However, `exec -a "rsh serve ..."`
        // packs the command and subcommand into `args[0]` itself.
        if args[1] != "serve" {
            if let Some(mut out) = split_single_serve_line(args[0].trim()) {
                out.extend_from_slice(&args[1..]);
                return out;
            }
        }
        return args.to_vec();
    }
    let line = args[0].trim();
    if line.is_empty() {
        return Vec::new();
    }
    if let Some(out) = split_single_serve_line(line) {
        return out;
    }
    line.split_whitespace().map(str::to_string).collect()
}

pub fn process_exe(args: &[String]) -> Option<PathBuf> {
    split_cmdline(args).into_iter().next().map(PathBuf::from)
}

pub fn serve_authorized(args: &[String]) -> Option<PathBuf> {
    let words = split_cmdline(args);
    for (i, w) in words.iter().enumerate() {
        if let Some(val) = w.strip_prefix("--authorized=") {
            return Some(PathBuf::from(val));
        }
        if w == "--authorized" {
            if let Some(val) = words.get(i + 1) {
                return Some(PathBuf::from(val));
            }
        }
    }
    None
}

/// True for the command line of an `rsh serve` process itself (not of a
/// shell or ssh that merely mentions it).
pub fn is_rsh_serve(args: &[String]) -> bool {
    let words = split_cmdline(args);
    let program = words
        .first()
        .and_then(|w| Path::new(w).file_name())
        .map(|name| name.to_string_lossy().into_owned());
    if !program.is_some_and(|name| name.starts_with("rsh")) {
        return false;
    }
    if words.get(1).is_some_and(|w| w == "serve")
        && !words[2..].iter().any(|w| matches!(w.as_str(), "install" | "upgrade"))
    {
        return words.get(2).is_none_or(|w| w.starts_with('-'));
    }
    // Global options may precede serve, install or upgrade. A session named
    // "serve" must not turn an ordinary client into a signal target.
    words.iter().any(|w| w == "serve") && crate::cli::is_serve_command(&words[1..])
}

/// The address an `rsh serve` command line listens on, if it names one.
pub fn serve_bind(args: &[String]) -> Option<SocketAddr> {
    let words = split_cmdline(args);
    words.iter().enumerate().find_map(|(i, w)| match w.strip_prefix("--bind=") {
        Some(val) => Some(val),
        None if w == "--bind" => words.get(i + 1).map(String::as_str),
        None => None,
    })?
    .parse()
    .ok()
}

/// The port an `rsh serve` command line listens on.
pub fn serve_port(args: &[String], default: u16) -> u16 {
    serve_bind(args).map_or(default, |bind| bind.port())
}

/// `--version` of the binary a process runs (on Linux the very file it was
/// started from, even if replaced since), or None if it does not answer
/// like an rsh within three seconds.
pub fn process_version(pid: i32, args: &[String]) -> Option<String> {
    let proc_exe = PathBuf::from(format!("/proc/{pid}/exe"));
    let exe = if proc_exe.exists() {
        proc_exe
    } else {
        process_exe(args)?
    };
    let (ok, text) = run_with_timeout(Command::new(exe).arg("--version"), 3)?;
    let line = text.lines().next()?.trim().to_string();
    (ok && line.starts_with("rsh ")).then_some(line)
}

/// Runs a command with no stdin and returns its success and stdout, or
/// None if it could not start or did not finish within `secs`.
pub fn run_with_timeout(command: &mut Command, secs: u64) -> Option<(bool, String)> {
    let mut child = command
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .ok()?;
    // Drain stdout concurrently so a child that prints more than the OS pipe
    // buffer cannot deadlock waiting for the parent to call wait().
    let reader = child.stdout.take().map(|out| {
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = out.take(64 * 1024).read_to_end(&mut buf);
            String::from_utf8_lossy(&buf).into_owned()
        })
    });
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(secs);
    let status = loop {
        if let Some(status) = child.try_wait().ok()? {
            break status;
        }
        if std::time::Instant::now() > deadline {
            let _ = child.kill();
            let _ = child.wait();
            return None;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    };
    let text = reader.and_then(|h| h.join().ok()).unwrap_or_default();
    Some((status.success(), text))
}

fn set_cloexec(fd: i32, on: bool) {
    unsafe {
        let flags = libc::fcntl(fd, libc::F_GETFD);
        if flags >= 0 {
            let flags = if on { flags | libc::FD_CLOEXEC } else { flags & !libc::FD_CLOEXEC };
            libc::fcntl(fd, libc::F_SETFD, flags);
        }
    }
}

/// Checks that `exe` starts, within a few seconds, and reads the state
/// format this process writes; otherwise the upgrade is refused, because
/// once exec'd a binary that cannot take over would end every session.
pub fn preflight(exe: &Path, format: u32) -> io::Result<()> {
    let (ok, text) = run_with_timeout(Command::new(exe).arg("--handoff-format"), 3)
        .ok_or_else(|| io::Error::other(format!("{} --handoff-format did not run or finish", exe.display())))?;
    let want = format!("rsh-handoff {format}");
    if !ok || text.trim() != want {
        return Err(io::Error::other(format!(
            "{} cannot take over (says {:?}, need {want:?})",
            exe.display(),
            text.trim()
        )));
    }
    Ok(())
}

/// Replaces this process with `exe`, keeping `fds` open and passing `state`
/// in an unlinked file under `dir`. Returns only if that failed, with every
/// fd as it was, so the caller keeps serving.
pub fn exec(exe: &Path, format: u32, state: &[u8], fds: &[i32], dir: &Path) -> io::Error {
    match prepare(exe, format, state, dir) {
        Err(err) => err,
        Ok((file, argv, envp)) => {
            for &fd in fds {
                set_cloexec(fd, false);
            }
            mask_usr2(libc::SIG_BLOCK);
            let path = CString::new(exe.as_os_str().as_bytes()).unwrap_or_default();
            let mut argv_ptrs: Vec<*const libc::c_char> = argv.iter().map(|a| a.as_ptr()).collect();
            argv_ptrs.push(std::ptr::null());
            let mut envp_ptrs: Vec<*const libc::c_char> = envp.iter().map(|e| e.as_ptr()).collect();
            envp_ptrs.push(std::ptr::null());
            unsafe {
                libc::execve(path.as_ptr(), argv_ptrs.as_ptr(), envp_ptrs.as_ptr());
            }
            let err = io::Error::last_os_error();
            mask_usr2(libc::SIG_UNBLOCK);
            for &fd in fds {
                set_cloexec(fd, true);
            }
            drop(file);
            err
        }
    }
}

type Prepared = (File, Vec<CString>, Vec<CString>);

fn prepare(exe: &Path, format: u32, state: &[u8], dir: &Path) -> io::Result<Prepared> {
    preflight(exe, format)?;
    use std::os::unix::fs::OpenOptionsExt;
    let path = dir.join(format!(".handoff-{}", std::process::id()));
    let _ = std::fs::remove_file(&path);
    let mut file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&path)?;
    std::fs::remove_file(&path)?;
    file.write_all(state)?;
    file.seek(SeekFrom::Start(0))?;
    set_cloexec(file.as_raw_fd(), false);
    let argv: Vec<CString> = std::env::args_os()
        .map(|arg| CString::new(arg.as_bytes()).unwrap_or_default())
        .collect();
    let mut envp: Vec<CString> = std::env::vars_os()
        .filter(|(key, _)| key != ENV_FD)
        .filter_map(|(key, value)| {
            let mut item = key;
            item.push("=");
            item.push(value);
            CString::new(item.as_bytes()).ok()
        })
        .collect();
    envp.push(CString::new(format!("{ENV_FD}={}", file.as_raw_fd())).expect("env"));
    Ok((file, argv, envp))
}

/// The state a previous process handed over, if this process is the
/// result of an upgrade. Clears the variable so shells never see it.
pub fn take_handoff() -> Option<io::Result<Vec<u8>>> {
    let fd: i32 = std::env::var(ENV_FD).ok()?.parse().ok()?;
    std::env::remove_var(ENV_FD);
    let mut file = unsafe { File::from_raw_fd(fd) };
    let mut state = Vec::new();
    Some(file.read_to_end(&mut state).map(|_| state))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn serve_bind_reads_the_listen_address() {
        let addr = |line: &str| serve_bind(&[line.to_string()]);
        assert_eq!(addr("/home/dev/.rsh/bin/rsh serve --bind 100.64.0.7:2222"), Some("100.64.0.7:2222".parse().unwrap()));
        assert_eq!(addr("/home/dev/.rsh/bin/rsh serve --bind=[::1]:2300 --authorized /x"), Some("[::1]:2300".parse().unwrap()));
        assert_eq!(addr("/home/dev/.rsh/bin/rsh serve --authorized /x"), None);
        assert_eq!(serve_port(&["/home/dev/.rsh/bin/rsh serve --bind 100.64.0.7:2300".to_string()], 2222), 2300);
    }

    fn words(text: &str) -> Vec<String> {
        vec![text.to_string()]
    }

    #[test]
    fn serve_command_lines() {
        assert!(is_rsh_serve(&words("/home/dev/.rsh/bin/rsh serve --bind 0.0.0.0:2222")));
        assert!(is_rsh_serve(&words("/Users/foo bar/rsh serve --bind=[::1]:47500 --authorized=/tmp/a")));
        assert_eq!(
            process_exe(&words("/Users/foo bar/rsh serve --bind 0.0.0.0:2222")).as_deref(),
            Some(Path::new("/Users/foo bar/rsh"))
        );
        assert!(is_rsh_serve(&words("/Users/my server/rsh serve --bind 0.0.0.0:2222")));
        assert_eq!(
            process_exe(&words("/Users/my server/rsh serve --bind 0.0.0.0:2222")).as_deref(),
            Some(Path::new("/Users/my server/rsh"))
        );
        assert!(is_rsh_serve(&["/opt/my server/rsh".into(), "serve".into(), "--bind".into(), "0.0.0.0:2222".into()]));
        assert_eq!(
            process_exe(&["/opt/my server/rsh".into(), "serve".into()]).as_deref(),
            Some(Path::new("/opt/my server/rsh"))
        );
        assert!(is_rsh_serve(&["./rsh".into(), "serve".into()]));
        assert!(is_rsh_serve(&["./rsh serve --bind 0.0.0.0:2222".into(), "-u".into(), "UDP-RECV:2222".into()]));
        assert_eq!(serve_port(&["./rsh serve --bind 0.0.0.0:47502".into(), "-u".into()], 2222), 47502);
        assert!(!is_rsh_serve(&words("sh -c ssh box rsh serve")), "a shell that mentions it");
        assert!(!is_rsh_serve(&words("ssh prodbox /home/dev/.rsh/bin/rsh serve --bind 0.0.0.0:2222")), "ssh wrapper must not match");
        assert!(!is_rsh_serve(&words("/usr/bin/ssh prodbox ~/.rsh/bin/rsh serve --bind 0.0.0.0:2222")), "ssh wrapper with ~/ must not match");
        assert!(!is_rsh_serve(&words("/usr/bin/ssh prodbox .rsh/bin/rsh serve")), "ssh wrapper with dot-path must not match");
        assert!(!is_rsh_serve(&words("/usr/bin/env PATH=/bin target/release/rsh serve")), "env wrapper with assignment must not match");
        assert!(!is_rsh_serve(&words("/usr/bin/caffeinate bin/rsh serve")), "system bin wrapper must not match");
        assert!(!is_rsh_serve(&words("time /usr/local/bin/rsh serve")), "wrapper command must not match");
        assert!(!is_rsh_serve(&words("/usr/bin/env /home/dev/.rsh/bin/rsh serve")), "env wrapper must not match");
        assert!(!is_rsh_serve(&["/opt/rsh serve tools/helper".into(), "--flag".into()]), "unrelated binary under 'rsh serve' dir");
        assert!(!is_rsh_serve(&words("/opt/rsh serve tools/helper --flag")), "single-line unrelated binary under 'rsh serve' dir");
        assert!(!is_rsh_serve(&words("/usr/bin/rsh serve upgrade --bind 0.0.0.0:2222")), "serve subcommand is not a daemon");
        assert!(!is_rsh_serve(&words("/usr/bin/rsh ls")));
        assert_eq!(serve_port(&words("rsh serve --bind 127.0.0.1:47500 --auth x"), 2222), 47500);
        assert_eq!(serve_port(&words("/Users/foo bar/rsh serve --bind=[::1]:47501"), 2222), 47501);
        assert_eq!(serve_authorized(&words("rsh serve --authorized=/tmp/a")).as_deref(), Some(Path::new("/tmp/a")));
        assert_eq!(serve_authorized(&words("rsh serve --authorized /tmp/b")).as_deref(), Some(Path::new("/tmp/b")));
        assert_eq!(serve_port(&words("rsh serve"), 2222), 2222);
        let me = process_version(std::process::id() as i32, &[]);
        assert!(me.is_none(), "a test binary is not an rsh: {me:?}");
        assert!(own_pids().contains(&(std::process::id() as i32)));
    }
}
