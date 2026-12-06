//! One-command setup: samsara runs `opencode serve` for you, and `samsara opencode`
//! opens the TUI attached to it. Everything needed lives in samsara's own config dir.

use crate::config::{self, Settings};
use crate::local;
use crate::paths;
use anyhow::{Context, Result, bail};
use std::io::Read;
use std::net::{SocketAddr, TcpListener};
use std::os::unix::process::CommandExt;
use std::process::Command as StdCommand;
use std::time::Duration;

const DEFAULT_PORT: u16 = 4096;

/// A random 32-byte password, hex-encoded (from the OS random device).
fn new_password() -> Result<String> {
    let mut bytes = [0u8; 32];
    std::fs::File::open("/dev/urandom")?.read_exact(&mut bytes)?;
    Ok(bytes.iter().map(|b| format!("{b:02x}")).collect())
}

/// The first free localhost port at or above `start`.
fn free_port(start: u16) -> Result<u16> {
    (start..start.saturating_add(100))
        .find(|p| TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], *p))).is_ok())
        .context("no free localhost port found")
}

/// Absolute path of the `opencode` binary on this machine's PATH.
fn find_opencode() -> Result<String> {
    let out = StdCommand::new("sh")
        .args(["-c", "command -v opencode"])
        .output()
        .context("looking for opencode")?;
    let path = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if !out.status.success() || path.is_empty() {
        bail!("opencode is not installed or not on PATH");
    }
    Ok(path)
}

/// Port from a `http://127.0.0.1:PORT` URL.
fn port_of(url: &str) -> Option<u16> {
    url.rsplit(':').next()?.trim_end_matches('/').parse().ok()
}

/// `samsara setup`: pick a port, generate the password, and save everything.
pub fn setup() -> Result<()> {
    let bin = find_opencode()?;
    let port = free_port(DEFAULT_PORT)?;
    let password = new_password()?;
    config::set_opencode_password(&password)?;

    let mut s = Settings::load()?;
    s.opencode_url = Some(format!("http://127.0.0.1:{port}"));
    s.opencode_bin = Some(bin.clone());
    s.save()?;

    println!("✦ opencode     {bin}");
    println!("✦ server       http://127.0.0.1:{port}  (password saved, 0600)");
    println!();
    println!("Next:");
    println!("  samsara service install   # starts the daemon and opencode server");
    println!("  samsara opencode          # opens opencode attached to it");
    Ok(())
}

/// Keep an `opencode serve` running for the configured URL. Runs for the daemon's lifetime.
/// If something already answers on the port (for example a server you started yourself),
/// it is used as-is.
pub async fn supervise() {
    loop {
        let Ok(settings) = Settings::load() else {
            tokio::time::sleep(Duration::from_secs(10)).await;
            continue;
        };
        let (Some(url), Ok(Some(password))) =
            (settings.opencode_url.clone(), config::opencode_password())
        else {
            tokio::time::sleep(Duration::from_secs(10)).await;
            continue;
        };
        if local::configured_server_reachable() == Some(true) {
            tokio::time::sleep(Duration::from_secs(10)).await;
            continue;
        }
        match spawn_server(&settings, &url, &password) {
            Ok(mut child) => {
                tracing::info!("started opencode serve on {url}");
                let status = child.wait().await;
                tracing::warn!("opencode serve exited ({status:?}); restarting in 5s");
            }
            Err(e) => tracing::warn!("could not start opencode serve: {e:#}"),
        }
        tokio::time::sleep(Duration::from_secs(5)).await;
    }
}

fn spawn_server(settings: &Settings, url: &str, password: &str) -> Result<tokio::process::Child> {
    let bin = settings
        .opencode_bin
        .clone()
        .unwrap_or_else(|| "opencode".into());
    let port = port_of(url).context("opencode_url has no port")?;
    let log_path = paths::samsara_state_dir()?.join("opencode-serve.log");
    if let Some(dir) = log_path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let log = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log_path)
        .with_context(|| format!("opening {}", log_path.display()))?;
    let log_err = log.try_clone()?;
    let mut cmd = tokio::process::Command::new(bin);
    cmd.args([
        "serve",
        "--hostname",
        "127.0.0.1",
        "--port",
        &port.to_string(),
    ])
    .env("OPENCODE_SERVER_PASSWORD", password)
    .stdin(std::process::Stdio::null())
    .stdout(log)
    .stderr(log_err)
    .kill_on_drop(true);
    if let Some(home) = std::env::var_os("HOME") {
        cmd.current_dir(home);
    }
    Ok(cmd.spawn()?)
}

/// `samsara opencode [args]`: open the opencode TUI attached to samsara's server.
pub fn attach(args: Vec<String>) -> Result<()> {
    let settings = Settings::load()?;
    let url = settings
        .opencode_url
        .clone()
        .context("not set up yet — run `samsara setup`")?;
    let password =
        config::opencode_password()?.context("no password stored — run `samsara setup`")?;
    if local::configured_server_reachable() != Some(true) {
        bail!("opencode server is not running — start the daemon: `samsara service install`");
    }
    let bin = settings.opencode_bin.unwrap_or_else(|| "opencode".into());
    let err = StdCommand::new(bin)
        .arg("attach")
        .arg(&url)
        .args(&args)
        .env("OPENCODE_SERVER_PASSWORD", password)
        .exec();
    Err(anyhow::Error::from(err).context("starting opencode"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn password_is_64_hex_chars_and_unique() {
        let a = new_password().unwrap();
        let b = new_password().unwrap();
        assert_eq!(a.len(), 64);
        assert!(a.chars().all(|c| c.is_ascii_hexdigit()));
        assert_ne!(a, b);
    }

    #[test]
    fn parses_port_from_url() {
        assert_eq!(port_of("http://127.0.0.1:4096"), Some(4096));
        assert_eq!(port_of("http://127.0.0.1:4096/"), Some(4096));
        assert_eq!(port_of("http://127.0.0.1"), None);
    }
}
