//! samsara settings (`~/.config/samsara/config.json`).

use crate::fsx;
use crate::paths;
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

fn default_cooldown_secs() -> u64 {
    12 * 3600
}

/// How the next key is chosen when the active one burns out.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "kebab-case")]
pub enum Policy {
    /// Cycle to the next key after the active one.
    #[default]
    RoundRobin,
    /// Prefer pinned, then highest priority, then least-recently-active.
    Priority,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Settings {
    /// Fallback cooldown (seconds) when the server sends no retry-after.
    #[serde(default = "default_cooldown_secs")]
    pub default_cooldown_secs: u64,
    /// Rotation policy.
    #[serde(default)]
    pub policy: Policy,
    /// Show a native desktop banner on rotation / exhaustion (macOS).
    #[serde(default)]
    pub notify_banner: bool,
    /// POST a JSON payload to this URL on rotation / exhaustion.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notify_webhook: Option<String>,
    /// Store key secrets in the OS keychain instead of plaintext keys.json.
    #[serde(default)]
    pub keychain: bool,
    /// Base URL of a user-run `opencode serve` (e.g. http://127.0.0.1:4096). When set,
    /// samsara connects to it and reloads keys by disposing its instances (no SIGTERM).
    /// Its password lives in `opencode-password` next to this file. When unset, samsara
    /// uses the registration file opencode writes for `lildax` daemons.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub opencode_url: Option<String>,
    /// Absolute path of the opencode binary that `samsara setup` found. The daemon runs
    /// under launchd, which has a minimal PATH, so it needs the full path.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub opencode_bin: Option<String>,
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            default_cooldown_secs: default_cooldown_secs(),
            policy: Policy::default(),
            notify_banner: false,
            notify_webhook: None,
            keychain: false,
            opencode_url: None,
            opencode_bin: None,
        }
    }
}

fn opencode_password_path() -> Result<std::path::PathBuf> {
    Ok(paths::samsara_config_dir()?.join("opencode-password"))
}

/// The stored password for the configured `opencode serve`, if any.
pub fn opencode_password() -> Result<Option<String>> {
    let path = opencode_password_path()?;
    if !path.exists() {
        return Ok(None);
    }
    let text =
        std::fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?;
    let pw = text.trim().to_string();
    Ok((!pw.is_empty()).then_some(pw))
}

/// Store (0600) the password for the configured `opencode serve`.
pub fn set_opencode_password(password: &str) -> Result<()> {
    fsx::write_secure(&opencode_password_path()?, password.as_bytes())
}

/// Remove the stored `opencode serve` password, if any.
pub fn clear_opencode_password() -> Result<()> {
    let path = opencode_password_path()?;
    if path.exists() {
        std::fs::remove_file(&path).with_context(|| format!("removing {}", path.display()))?;
    }
    Ok(())
}

impl Settings {
    /// Load settings, falling back to defaults if the file is absent.
    pub fn load() -> Result<Self> {
        let path = paths::samsara_config_json()?;
        if !path.exists() {
            return Ok(Settings::default());
        }
        let text = std::fs::read_to_string(&path)
            .with_context(|| format!("reading {}", path.display()))?;
        if text.trim().is_empty() {
            return Ok(Settings::default());
        }
        serde_json::from_str(&text).with_context(|| format!("parsing {}", path.display()))
    }

    pub fn save(&self) -> Result<()> {
        let path = paths::samsara_config_json()?;
        fsx::write_secure(&path, &serde_json::to_vec_pretty(self)?)?;
        Ok(())
    }
}
