//! Talking to (and controlling) the local opencode daemon.
//!
//! Two ways samsara finds opencode:
//! - the configured `opencode serve` (`opencode_url` in config.json) — preferred, verified
//!   against opencode 1.18.32; see `opencode_api.rs`.
//! - a registration file `server.json` written by `lildax` (`packages/cli`), which the shipped
//!   `opencode` binary does not write. Kept for compatibility; `reload()` SIGTERMs that daemon.

use crate::config::Settings;
use crate::paths;
use anyhow::{Context, Result};
use serde::Deserialize;

#[derive(Debug, Clone, Deserialize)]
pub struct Registration {
    pub url: String,
    pub pid: i32,
    #[allow(dead_code)]
    #[serde(default)]
    pub version: Option<String>,
}

/// Read the daemon registration, if a server has registered itself.
pub fn registration() -> Result<Option<Registration>> {
    let path = paths::opencode_server_json()?;
    if !path.exists() {
        return Ok(None);
    }
    let text =
        std::fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?;
    if text.trim().is_empty() {
        return Ok(None);
    }
    let reg: Registration =
        serde_json::from_str(&text).with_context(|| format!("parsing {}", path.display()))?;
    Ok(Some(reg))
}

/// Read the daemon password, if present.
pub fn password() -> Result<Option<String>> {
    let path = paths::opencode_password_file()?;
    if !path.exists() {
        return Ok(None);
    }
    Ok(Some(
        std::fs::read_to_string(&path)
            .with_context(|| format!("reading {}", path.display()))?
            .trim()
            .to_string(),
    ))
}

/// Is a pid currently alive? (signal 0 probe)
#[cfg(unix)]
pub fn pid_alive(pid: i32) -> bool {
    use nix::sys::signal::kill;
    use nix::unistd::Pid;
    kill(Pid::from_raw(pid), None).is_ok()
}

#[cfg(not(unix))]
pub fn pid_alive(_pid: i32) -> bool {
    false
}

/// True if a registered daemon appears to be running.
#[allow(dead_code)]
pub fn is_running() -> Result<bool> {
    Ok(match registration()? {
        Some(reg) => pid_alive(reg.pid),
        None => false,
    })
}

/// Stop the running daemon so it reloads config (auth.json) on its next respawn.
/// Returns true if a running server was signalled.
#[cfg(unix)]
pub fn reload() -> Result<bool> {
    use nix::sys::signal::{Signal, kill};
    use nix::unistd::Pid;
    let Some(reg) = registration()? else {
        return Ok(false);
    };
    if !pid_alive(reg.pid) {
        return Ok(false);
    }
    kill(Pid::from_raw(reg.pid), Signal::SIGTERM)
        .with_context(|| format!("sending SIGTERM to opencode server pid {}", reg.pid))?;
    Ok(true)
}

#[cfg(not(unix))]
pub fn reload() -> Result<bool> {
    anyhow::bail!("daemon reload is only supported on unix")
}

/// Detect credential overrides that would make an auth.json swap ineffective.
/// Returns a human-readable warning if `OPENCODE_API_KEY` is set (config-file
/// `provider.opencode.options.apiKey` is a separate, file-based override we note in docs).
pub fn credential_override_warning() -> Option<String> {
    match std::env::var("OPENCODE_API_KEY") {
        Ok(v) if !v.is_empty() => Some(
            "OPENCODE_API_KEY is set in the environment; it OVERRIDES the auth.json Zen key, \
             so samsara's key swaps will be ignored. Unset it for rotation to take effect."
                .to_string(),
        ),
        _ => None,
    }
}

/// Whether the configured `opencode serve` (`opencode_url`) accepts TCP connections.
/// `None` if no URL is configured. A plain socket probe, so it is safe in sync code.
pub fn configured_server_reachable() -> Option<bool> {
    use std::net::{TcpStream, ToSocketAddrs};
    use std::time::Duration;
    let url = Settings::load().ok()?.opencode_url?;
    let (scheme, rest) = url.split_once("://")?;
    let hostport = rest.split('/').next()?;
    let addr = if hostport.contains(':') {
        hostport.to_string()
    } else if scheme == "https" {
        format!("{hostport}:443")
    } else {
        format!("{hostport}:80")
    };
    let reachable = addr
        .to_socket_addrs()
        .ok()
        .and_then(|mut it| it.next())
        .is_some_and(|sock| TcpStream::connect_timeout(&sock, Duration::from_millis(500)).is_ok());
    Some(reachable)
}
