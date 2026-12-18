//! User-initiated, single-file copies over the same SSH command as bootstrap.
use crate::remote::{shell_quote, split_ssh_command, Ssh};
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

fn ssh(command: &str, host: &str, script: &str, batch: bool) -> io::Result<Command> {
    let (prog, args) = split_ssh_command(command)?;
    let mut cmd = Command::new(prog);
    cmd.arg("-T");
    if batch {
        cmd.args(["-o", "BatchMode=yes"]).stderr(Stdio::null());
    }
    cmd.args(args)
        .args(Ssh::new(command, host, None).args(script));
    Ok(cmd)
}

fn base(path: &str) -> io::Result<&str> {
    Path::new(path)
        .file_name()
        .and_then(|s| s.to_str())
        .ok_or_else(|| io::Error::other("expected a file name"))
}

fn remote_path(path: &str) -> String {
    if path.starts_with('-') {
        format!("./{path}")
    } else {
        path.to_owned()
    }
}

fn upload(command: &str, host: &str, file: File, path: &str, batch: bool) -> io::Result<()> {
    let meta = file.metadata()?;
    if !meta.is_file() {
        return Err(io::Error::other("only regular files can be uploaded"));
    }
    // Publish only complete files. A hard link never replaces an existing name.
    let script = format!(
        r#"set -eu
umask 077
dst={}
[ ! -d "$dst" ] || exit 1
tmp=$(mktemp "$dst.rsh.XXXXXXXX")
trap 'rm -f "$tmp"' EXIT
cat >"$tmp"
[ "$(wc -c <"$tmp")" -eq {} ]
ln "$tmp" "$dst""#,
        shell_quote(&remote_path(path)),
        meta.len()
    );
    let status = ssh(command, host, &script, batch)?
        .stdin(file)
        .stdout(Stdio::null())
        .status()?;
    if !status.success() {
        return Err(io::Error::other(
            "upload failed; check SSH access and choose an unused destination",
        ));
    }
    Ok(())
}

fn download(command: &str, host: &str, source: &str, dest: &Path) -> io::Result<()> {
    let script = format!(
        r#"set -eu
src={}
[ -f "$src" ]
printf 'rsh-file %s\n' "$(wc -c <"$src")"
cat <"$src""#,
        shell_quote(&remote_path(source))
    );
    let tmp = dest.with_file_name(format!(".rsh-{}", crate::crypto::new_token()));
    let mut file = OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(&tmp)?;
    let result = (|| {
        let mut child = ssh(command, host, &script, false)?
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .spawn()?;
        let mut input = BufReader::new(child.stdout.take().unwrap());
        let copy = (|| {
            let mut header = String::new();
            input.by_ref().take(80).read_line(&mut header)?;
            let expected = header
                .strip_prefix("rsh-file ")
                .and_then(|n| n.trim().parse::<u64>().ok())
                .ok_or_else(|| io::Error::other("missing remote file or invalid SSH output"))?;
            if io::copy(&mut input, &mut file)? != expected {
                return Err(io::Error::other("remote file size changed"));
            }
            file.flush()
        })();
        drop(input);
        let status = child.wait()?;
        copy?;
        if !status.success() {
            return Err(io::Error::other("download failed"));
        }
        fs::hard_link(&tmp, dest)
    })();
    let _ = fs::remove_file(tmp);
    result
}

pub fn push(command: &str, host: &str, source: &str, dest: Option<&str>) -> io::Result<String> {
    let path = dest.unwrap_or(base(source)?);
    upload(command, host, File::open(source)?, path, false)?;
    Ok(format!("{host}:{path}"))
}

pub fn pull(
    command: &str,
    host: &str,
    source: &str,
    dest: Option<&str>,
    open: bool,
) -> io::Result<String> {
    let name = base(source)?;
    let path = if open {
        let ext = Path::new(name)
            .extension()
            .and_then(|s| s.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        if !matches!(
            ext.as_str(),
            "html" | "htm" | "png" | "jpg" | "jpeg" | "gif" | "webp"
        ) {
            return Err(io::Error::other(
                "open supports HTML and images; use pull for other files",
            ));
        }
        std::env::temp_dir().join(format!("rsh-{}.{ext}", crate::crypto::new_token()))
    } else {
        PathBuf::from(dest.unwrap_or(name))
    };
    download(command, host, source, &path)?;
    if open {
        let app = if cfg!(target_os = "macos") {
            "open"
        } else {
            "xdg-open"
        };
        if !Command::new(app).arg(&path).status()?.success() {
            return Err(io::Error::other("could not open downloaded file"));
        }
    }
    Ok(path.display().to_string())
}

#[cfg(target_os = "macos")]
fn clipboard(path: &Path) -> io::Result<()> {
    let script = r#"on run argv
set imageData to the clipboard as «class PNGf»
set f to open for access POSIX file (item 1 of argv) with write permission
write imageData to f
close access f
end run"#;
    let out = Command::new("osascript")
        .args(["-e", script, "--"])
        .arg(path)
        .output()?;
    if !out.status.success() {
        return Err(io::Error::other("copy an image to the clipboard first"));
    }
    Ok(())
}

#[cfg(not(target_os = "macos"))]
fn clipboard(path: &Path) -> io::Result<()> {
    for args in [
        &["wl-paste", "--type", "image/png", "--no-newline"][..],
        &["xclip", "-selection", "clipboard", "-t", "image/png", "-o"],
    ] {
        if Command::new(args[0])
            .args(&args[1..])
            .stdout(File::create(path)?)
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
        {
            return Ok(());
        }
    }
    Err(io::Error::other(
        "copy an image first; requires wl-paste or xclip",
    ))
}

pub fn paste(command: &str, host: &str, source: Option<&str>, batch: bool) -> io::Result<String> {
    let token = crate::crypto::new_token();
    let (file, ext) = if let Some(source) = source {
        let path = source.trim().trim_matches(['\'', '"']).replace("\\ ", " ");
        let ext = Path::new(&path)
            .extension()
            .and_then(|s| s.to_str())
            .filter(|s| s.len() <= 16 && s.chars().all(|c| c.is_ascii_alphanumeric()))
            .unwrap_or("bin")
            .to_owned();
        (File::open(path)?, ext)
    } else {
        let path = std::env::temp_dir().join(format!("rsh-{token}.png"));
        OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .open(&path)?;
        let file = clipboard(&path).and_then(|_| File::open(&path));
        let _ = fs::remove_file(&path);
        let mut file = file?;
        let mut header = [0; 8];
        file.read_exact(&mut header)?;
        if &header != b"\x89PNG\r\n\x1a\n" {
            return Err(io::Error::other("clipboard did not contain a PNG"));
        }
        std::io::Seek::rewind(&mut file)?;
        (file, "png".into())
    };
    // Only locally generated, shell-safe characters may reach the remote PTY.
    let path = format!("/tmp/rsh-{token}.{ext}");
    upload(command, host, file, &path, batch)?;
    Ok(path)
}
