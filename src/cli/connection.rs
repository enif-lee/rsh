use super::*;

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
    *store = AuthStore::save_host(&opts.auth, host, token, (port != DEFAULT_PORT).then_some(port))
        .map_err(|err| err.to_string())?;
    Ok(())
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

pub(super) fn prepare(host: &str, opts: &Options, tmux: bool) -> Result<(Key, SocketAddr, crate::proto::Listing), String> {
    let mut store = load_store(&opts.auth)?;
    // With an explicit --peer the user manages the server; without one the
    // host is set up and kept at this client's build over ssh, at most once
    // per connect.
    let managed = opts.peer.is_none();
    let mut onboarded = false;
    if store.token(host).is_none() {
        if !managed {
            return Err("authentication required: no token for this host".to_string());
        }
        onboard(host, opts, &mut store, "no token for this host")?;
        onboarded = true;
    }
    loop {
        let token = store.token(host).ok_or("authentication required")?.to_string();
        let key = Key::from_token(&token);
        let peer = peer_for(host, &store, opts)?;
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
                        return Ok((key, peer, listing));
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
                return Ok((key, peer, listing));
            }
            Err(e) if e.kind() == ErrorKind::TimedOut && managed && !onboarded => {
                onboarded = true;
                onboard(host, opts, &mut store, "the server does not answer")?;
            }
            Err(e) => return Err(format!("{host}: {e}")),
        }
    }
}
