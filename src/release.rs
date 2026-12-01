// Releases on GitHub: binaries of a version for every platform, with their
// SHA-256 sums. A client fetches from there what it needs and has no copy
// of (a host's platform), and moves its own install to a newer release.

use crate::version;
use sha2::{Digest, Sha256};
use std::fs;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, SystemTime};

const REPO: &str = "https://github.com/enif-lee/rsh";
/// How often a client looks for a newer release.
const CHECK_EVERY: Duration = Duration::from_secs(24 * 60 * 60);

/// The release this client was built as.
pub fn this_tag() -> String {
    format!("v{}", version::VERSION)
}

/// `url` into `dest` with curl; false if it could not be had.
fn fetch(url: &str, dest: &Path, timeout: Duration) -> bool {
    Command::new("curl")
        .args([
            "-fsSL",
            "--proto",
            "=https",
            "--tlsv1.2",
            "--connect-timeout",
            "5",
            "--max-time",
            &timeout.as_secs().to_string(),
            "-o",
        ])
        .arg(dest)
        .arg(url)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

/// `rsh-<platform>` of release `tag`, checked against the release's
/// SHA256SUMS. Downloaded into a directory of this user's own under
/// `~/.rsh`, made new (0700, never one already there): in a shared /tmp
/// another user could swap the files between download and check.
pub fn download(tag: &str, platform: &str, home: &Path) -> Result<Vec<u8>, String> {
    use std::os::unix::fs::DirBuilderExt;
    let rsh = home.join(".rsh");
    crate::net::private_dir(&rsh).map_err(|err| format!("{}: {err}", rsh.display()))?;
    let nanos = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).map_or(0, |d| d.as_nanos());
    let dir = rsh.join(format!("download-{}-{nanos}", std::process::id()));
    fs::DirBuilder::new().mode(0o700).create(&dir).map_err(|err| format!("{}: {err}", dir.display()))?;
    let name = format!("rsh-{platform}");
    let (file, sums) = (dir.join(&name), dir.join("SHA256SUMS"));
    let base = format!("{REPO}/releases/download/{tag}");
    let got = fetch(&format!("{base}/{name}"), &file, Duration::from_secs(120)) && fetch(&format!("{base}/SHA256SUMS"), &sums, Duration::from_secs(30));
    let read = (fs::read(&file), fs::read_to_string(&sums));
    let _ = fs::remove_dir_all(&dir);
    let (Ok(bytes), Ok(sums)) = read else {
        return Err(format!("could not download {name} of release {tag} from {REPO}"));
    };
    if !got {
        return Err(format!("could not download {name} of release {tag} from {REPO}"));
    }
    let sum: String = Sha256::digest(&bytes).iter().map(|b| format!("{b:02x}")).collect();
    let listed = sums.lines().any(|line| line.split_whitespace().collect::<Vec<_>>() == [sum.as_str(), name.as_str()]);
    if !listed {
        return Err(format!("{name} of release {tag} does not match its SHA256SUMS"));
    }
    if let Ok(signers) = std::env::var("RSH_RELEASE_ALLOWED_SIGNERS") {
        let signers = PathBuf::from(signers);
        let sig_dir = rsh.join(format!("sig-{}-{nanos}", std::process::id()));
        fs::DirBuilder::new().mode(0o700).create(&sig_dir).map_err(|err| format!("{}: {err}", sig_dir.display()))?;
        let sig_file = sig_dir.join("SHA256SUMS.sig");
        let got_sig = fetch(&format!("{base}/SHA256SUMS.sig"), &sig_file, Duration::from_secs(30));
        let sig_bytes = fs::read(&sig_file);
        let _ = fs::remove_dir_all(&sig_dir);
        let sig_bytes = match (got_sig, sig_bytes) {
            (true, Ok(b)) => b,
            _ => return Err(format!("could not download SHA256SUMS.sig for release {tag}")),
        };
        verify_ssh_signature(&signers, sums.as_bytes(), &sig_bytes)?;
    }
    Ok(bytes)
}

/// Verifies an OpenSSH `ssh-keygen -Y sign` detached Ed25519 signature over `payload`.
pub fn verify_ssh_signature(allowed_signers: &Path, payload: &[u8], signature: &[u8]) -> Result<(), String> {
    use std::io::Write as _;
    use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
    use std::process::Stdio;
    let nanos = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).map_or(0, |d| d.as_nanos());
    let base_dir = allowed_signers.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or_else(|| Path::new("/tmp"));
    let tmp_dir = if base_dir.is_dir() {
        base_dir.join(format!(".rsh-verify-{}-{nanos}", std::process::id()))
    } else {
        std::env::temp_dir().join(format!("rsh-verify-{}-{nanos}", std::process::id()))
    };
    let tmp_dir = if fs::DirBuilder::new().mode(0o700).create(&tmp_dir).is_ok() {
        tmp_dir
    } else {
        let fallback = std::env::temp_dir().join(format!("rsh-verify-{}-{nanos}", std::process::id()));
        fs::DirBuilder::new().mode(0o700).create(&fallback).map_err(|e| format!("create verify dir: {e}"))?;
        fallback
    };
    let tmp_sig = tmp_dir.join("SHA256SUMS.sig");
    let res = (|| -> Result<(), String> {
        let mut f = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&tmp_sig)
            .map_err(|e| format!("create sig: {e}"))?;
        f.write_all(signature).map_err(|e| format!("write sig: {e}"))?;
        drop(f);
        let mut child = Command::new("ssh-keygen")
            .args(["-Y", "verify", "-f"])
            .arg(allowed_signers)
            .args(["-I", "rsh-release", "-n", "rsh-release", "-s"])
            .arg(&tmp_sig)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| format!("ssh-keygen verify failed to start: {e}"))?;
        let write_err = if let Some(mut stdin) = child.stdin.take() {
            stdin.write_all(payload).err()
        } else {
            None
        };
        let out = child.wait_with_output().map_err(|e| format!("ssh-keygen wait: {e}"))?;
        if out.status.success() && write_err.is_none() {
            Ok(())
        } else {
            let err = String::from_utf8_lossy(&out.stderr);
            let detail = err.trim();
            if !detail.is_empty() {
                Err(format!("release signature verification failed: {detail}"))
            } else if let Some(e) = write_err {
                Err(format!("release signature verification failed: write payload: {e}"))
            } else {
                Err("release signature verification failed".into())
            }
        }
    })();
    let _ = fs::remove_dir_all(&tmp_dir);
    res
}

/// How long a failed download of a host's binary (no network, or a release
/// still spreading: its files can answer 404 for minutes) keeps a connect
/// from trying again. A release of another build (a build of one's own)
/// is not tried again for `CHECK_EVERY`.
const RETRY_AFTER: Duration = Duration::from_secs(10 * 60);

/// Marks that this build's `rsh-<platform>` could not be had from its
/// release: `other_build` when the release has another build, else the
/// download failed.
pub fn note_unavailable(home: &Path, platform: &str, other_build: bool) {
    let why = if other_build { "other" } else { "failed" };
    let _ = fs::write(unavailable_stamp(home, platform), format!("{why} {}", version::build()));
}

/// Whether `note_unavailable` was said of this build lately.
pub fn unavailable(home: &Path, platform: &str) -> bool {
    let stamp = unavailable_stamp(home, platform);
    let Ok(text) = fs::read_to_string(&stamp) else {
        return false;
    };
    let wait = match text.split_once(' ') {
        Some(("other", build)) if build == version::build() => CHECK_EVERY,
        Some(("failed", build)) if build == version::build() => RETRY_AFTER,
        _ => return false,
    };
    fs::metadata(&stamp)
        .and_then(|meta| meta.modified())
        .is_ok_and(|at| SystemTime::now().duration_since(at).is_ok_and(|age| age < wait))
}

fn unavailable_stamp(home: &Path, platform: &str) -> PathBuf {
    home.join(".rsh").join(format!("unavailable-{platform}"))
}

/// Writes `bytes` as an executable at `path`, by rename: a running copy is
/// never rewritten in place.
pub fn install(bytes: &[u8], path: &Path) -> Result<(), String> {
    use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
    let dir = path.parent().ok_or("no directory")?;
    // 0755 whatever the umask: a group-writable directory is not trusted
    // for what is installed from it (`remote::trusted`).
    fs::DirBuilder::new().recursive(true).mode(0o755).create(dir).map_err(|err| format!("{}: {err}", dir.display()))?;
    if let Ok(meta) = fs::metadata(dir) {
        if meta.uid() == unsafe { libc::getuid() } && meta.permissions().mode() & 0o022 != 0 {
            let _ = fs::set_permissions(dir, fs::Permissions::from_mode(0o755));
        }
    }
    let nanos = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).map_or(0, |d| d.as_nanos());
    let name = path.file_name().and_then(|s| s.to_str()).unwrap_or("rsh");
    let tmp = dir.join(format!(".{name}.new.{}-{nanos}", std::process::id()));
    let res = (|| -> Result<(), String> {
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o755)
            .open(&tmp)
            .map_err(|err| format!("{}: {err}", tmp.display()))?;
        file.write_all(bytes).map_err(|err| err.to_string())?;
        file.sync_all().map_err(|err| err.to_string())?;
        file.set_permissions(fs::Permissions::from_mode(0o755)).map_err(|err| err.to_string())?;
        drop(file);
        fs::rename(&tmp, path).map_err(|err| format!("{}: {err}", path.display()))
    })();
    if res.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    res
}

/// The newest release's tag (`v1.2.3`), from where GitHub sends
/// `releases/latest`.
fn latest_tag() -> Option<String> {
    let out = Command::new("curl")
        .args([
            "-fsSIL",
            "--proto",
            "=https",
            "--tlsv1.2",
            "--max-time",
            "3",
            "-o",
            "/dev/null",
            "-w",
            "%{url_effective}",
        ])
        .arg(format!("{REPO}/releases/latest"))
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    let url = String::from_utf8(out.stdout).ok()?;
    let tag = url.rsplit_once("/tag/")?.1.trim().to_string();
    numbers(&tag).map(|_| tag)
}

/// `v1.2.3` or `1.2.3` as numbers.
fn numbers(version: &str) -> Option<Vec<u64>> {
    version.trim_start_matches('v').split('.').map(|part| part.parse().ok()).collect()
}

/// Whether `tag` is a newer version than this client.
fn is_newer(tag: &str) -> bool {
    matches!((numbers(tag), numbers(version::VERSION)), (Some(new), Some(me)) if new > me)
}

/// The install this client manages: `~/.rsh/bin/rsh`, a file of its own
/// (not a link to a build elsewhere, which an upgrade would overwrite),
/// when it is what runs.
fn managed_exe(home: &Path) -> Option<PathBuf> {
    let managed = home.join(".rsh").join("bin").join("rsh");
    if !fs::symlink_metadata(&managed).ok()?.file_type().is_file() {
        return None;
    }
    let exe = fs::canonicalize(std::env::current_exe().ok()?).ok()?;
    (exe == fs::canonicalize(&managed).ok()?).then_some(managed)
}

/// Once a day at most, and only for the install it manages (not a build
/// run from elsewhere, not with RSH_NO_UPDATE set, not with `auto_update`
/// other than `true` or an unreadable `~/.rsh/config.yaml`): when a newer release
/// is out, puts it in place and runs it with the same arguments. Anything
/// that does not work out leaves this client to carry on as it is.
pub fn upgrade_and_rerun(home: &Path, args: &[String]) {
    if std::env::var_os("RSH_NO_UPDATE").is_some() {
        return;
    }
    if !auto_update(home) {
        return;
    }
    let Some(exe) = managed_exe(home) else {
        return;
    };
    let stamp = home.join(".rsh").join("update-check");
    let recent = fs::metadata(&stamp)
        .and_then(|meta| meta.modified())
        .is_ok_and(|at| SystemTime::now().duration_since(at).is_ok_and(|age| age < CHECK_EVERY));
    if recent {
        return;
    }
    let _ = fs::write(&stamp, b"");
    let Some(latest) = latest_tag() else {
        return;
    };
    if !is_newer(&latest) {
        return;
    }
    let tag = latest;
    let mut err = std::io::stderr();
    let _ = writeln!(err, "rsh: upgrading to {tag}");
    match download(&tag, &version::local_platform(), home).and_then(|bytes| install(&bytes, &exe)) {
        Ok(()) => {
            let failed = Command::new(&exe).args(args).env("RSH_NO_UPDATE", "1").exec();
            let _ = writeln!(err, "rsh: could not run {}: {failed}", exe.display());
        }
        Err(why) => {
            let _ = writeln!(err, "rsh: not upgraded: {why}");
        }
    }
}

/// `auto_update` in `~/.rsh/config.yaml`. A config this build cannot parse
/// (maybe a newer release's, which the update would fix) still updates
/// unless a line of it turns updates off; one that cannot be read does not.
fn auto_update(home: &Path) -> bool {
    let path = home.join(".rsh").join("config.yaml");
    match crate::config::Config::load(&path) {
        Ok(config) => config.auto_update,
        Err(_) => fs::read_to_string(&path).is_ok_and(|text| crate::config::Config::auto_update_in(&text)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions_compare_as_numbers() {
        assert_eq!(numbers("v1.10.2"), Some(vec![1, 10, 2]));
        assert_eq!(numbers("v1.x"), None);
        assert!(is_newer("v999.0.0"));
        assert!(!is_newer(&this_tag()));
        assert!(!is_newer("v0.0.1"));
    }

    #[test]
    fn a_failed_download_is_tried_again_sooner_than_another_build() {
        let home = std::env::temp_dir().join(format!("rsh-unavailable-{}", std::process::id()));
        fs::create_dir_all(home.join(".rsh")).unwrap();
        let aged = |minutes: u64| {
            let file = fs::File::options().write(true).open(unavailable_stamp(&home, "linux-x86_64")).unwrap();
            file.set_modified(SystemTime::now() - Duration::from_secs(minutes * 60)).unwrap();
        };
        assert!(!unavailable(&home, "linux-x86_64"));
        note_unavailable(&home, "linux-x86_64", false);
        assert!(unavailable(&home, "linux-x86_64"));
        aged(11);
        assert!(!unavailable(&home, "linux-x86_64"), "a failure is tried again after 10 minutes");
        note_unavailable(&home, "linux-x86_64", true);
        aged(11);
        assert!(unavailable(&home, "linux-x86_64"), "another build waits a day");
        fs::write(unavailable_stamp(&home, "linux-x86_64"), "other 000000000000").unwrap();
        assert!(!unavailable(&home, "linux-x86_64"), "said of another build of this client");
        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn verify_ssh_signature_accepts_valid_and_rejects_tampered() {
        let dir = std::env::temp_dir().join(format!("rsh-sig-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let key = dir.join("key");
        let status = Command::new("ssh-keygen")
            .args(["-q", "-t", "ed25519", "-N", "", "-f"])
            .arg(&key)
            .status();
        if !status.is_ok_and(|s| s.success()) {
            let _ = fs::remove_dir_all(&dir);
            return;
        }
        let pubkey = fs::read_to_string(dir.join("key.pub")).unwrap();
        let signers = dir.join("allowed_signers");
        fs::write(&signers, format!("rsh-release {}\n", pubkey.trim())).unwrap();
        let payload = b"deadbeef  rsh-linux-aarch64\n";
        let payload_path = dir.join("SHA256SUMS");
        fs::write(&payload_path, payload).unwrap();
        let signed = Command::new("ssh-keygen")
            .args(["-q", "-Y", "sign", "-f"])
            .arg(&key)
            .args(["-n", "rsh-release"])
            .arg(&payload_path)
            .status()
            .unwrap();
        assert!(signed.success());
        let sig = fs::read(dir.join("SHA256SUMS.sig")).unwrap();
        assert!(verify_ssh_signature(&signers, payload, &sig).is_ok());
        assert!(verify_ssh_signature(&signers, b"tampered\n", &sig).is_err());
        let _ = fs::remove_dir_all(&dir);
    }

    /// Needs the network and this version's release: `cargo test -- --ignored`.
    #[test]
    #[ignore]
    fn this_release_carries_this_build() {
        for platform in ["linux-x86_64", "linux-aarch64", "darwin-aarch64", "darwin-x86_64"] {
            let home = std::env::temp_dir().join(format!("rsh-release-test-{}", std::process::id()));
            let bytes = download(&this_tag(), platform, &home).unwrap();
            let _ = fs::remove_dir_all(&home);
            assert!(version::is_this_build(&bytes), "{platform}");
        }
    }
}
