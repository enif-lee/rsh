use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::process::Command;

#[test]
fn ssh_file_roundtrip_preserves_bytes_and_never_overwrites() {
    let dir = std::env::temp_dir().join(format!("rsh-copy-{}", rsh::crypto::new_token()));
    fs::create_dir(&dir).unwrap();
    let ssh = dir.join("ssh");
    fs::write(
        &ssh,
        "#!/bin/sh\nfor arg do last=$arg; done\nexec sh -c \"$last\"\n",
    )
    .unwrap();
    fs::set_permissions(&ssh, fs::Permissions::from_mode(0o700)).unwrap();
    let run = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_rsh"))
            .current_dir(&dir)
            .args(["--ssh", ssh.to_str().unwrap()])
            .args(args)
            .output()
            .unwrap()
    };
    let data: Vec<u8> = (0..=255).cycle().take(256 * 1024).collect();
    fs::write(dir.join("original"), &data).unwrap();
    let remote = "-don't $(touch bad).png";
    let upload = run(&["push", "box", "original", "--", remote]);
    assert!(upload.status.success(), "{upload:?}");
    fs::write(dir.join("original"), "replacement").unwrap();
    assert!(!run(&["push", "box", "original", "--", remote])
        .status
        .success());
    let pull = run(&["pull", "box", "--", remote, "copy"]);
    assert!(pull.status.success(), "{pull:?}");
    assert_eq!(fs::read(dir.join("copy")).unwrap(), data);
    assert!(!dir.join("bad").exists());
    assert!(!run(&["pull", "box", "missing", "out"]).status.success());
    assert!(!dir.join("out").exists());
    assert!(!run(&["pull", "box", "original", "copy"]).status.success());
    assert_eq!(fs::read(dir.join("copy")).unwrap(), data);
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn paste_and_open_use_private_files_and_keep_remote_output_out_of_paths() {
    let dir = std::env::temp_dir().join(format!("rsh-image-{}", rsh::crypto::new_token()));
    fs::create_dir(&dir).unwrap();
    let fake = |name: &str, script: &str| {
        let path = dir.join(name);
        fs::write(&path, format!("#!/bin/sh\n{script}\n")).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
    };
    fake(
        "ssh",
        r#"for arg do last=$arg; done
exec sh -c "$last"
"#,
    );
    fake(
        "osascript",
        r#"for arg do last=$arg; done
cat fixture.png > "$last""#,
    );
    fake("wl-paste", "cat fixture.png");
    fake("open", r#"cat "$1" > opened"#);
    fake("xdg-open", r#"cat "$1" > opened"#);
    let png = b"\x89PNG\r\n\x1a\nfixture";
    fs::write(dir.join("fixture.png"), png).unwrap();
    let run = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_rsh"))
            .current_dir(&dir)
            .env("PATH", format!("{}:/bin:/usr/bin", dir.display()))
            .env("TMPDIR", &dir)
            .args(args)
            .output()
            .unwrap()
    };
    let upload = run(&["paste", "box"]);
    assert!(upload.status.success(), "{upload:?}");
    let path = String::from_utf8(upload.stdout).unwrap();
    let path = path.trim();
    assert!(path.starts_with("/tmp/rsh-") && path.ends_with(".png"));
    assert_eq!(fs::read(path).unwrap(), png);
    assert_eq!(fs::metadata(path).unwrap().permissions().mode() & 0o077, 0);
    let open = run(&["open", "box", path]);
    fs::remove_file(path).unwrap();
    assert!(open.status.success(), "{open:?}");
    assert_eq!(fs::read(dir.join("opened")).unwrap(), png);
    assert!(!run(&["open", "box", "ssh"]).status.success());
    fs::remove_dir_all(dir).unwrap();
}
