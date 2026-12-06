//! Rotating opencode console accounts (logins made with `/connect` or `opencode account
//! login`). When a console account manages the `opencode` provider, opencode authenticates
//! with that account's token and ignores auth.json, so key rotation has no effect. Instead,
//! samsara switches the active account/org through opencode's own API
//! (`POST /experimental/console/switch`) and reloads the server.
//!
//! Only paid-plan limits (`account_rate_limit`) trigger a switch. Free-tier limits never do:
//! cycling free accounts to get around the free cap is against opencode's terms.
//!
//! Cooldowns are tracked per `accountID/orgID` in `<state>/accounts.json`.

use crate::fsx;
use crate::model::now_secs;
use crate::opencode_api::{Api, ConsoleOrg};
use crate::paths;
use crate::rotor::LimitHit;
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::time::Duration;

#[derive(Debug, Default, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct OrgState {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cooling_until: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
    #[serde(default)]
    pub limit_hits: u32,
}

impl OrgState {
    pub fn is_cooling(&self, now: u64) -> bool {
        self.cooling_until.is_some_and(|u| u > now)
    }
}

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct AccountState {
    #[serde(default)]
    pub orgs: BTreeMap<String, OrgState>,
}

impl AccountState {
    fn path() -> Result<std::path::PathBuf> {
        Ok(paths::samsara_state_dir()?.join("accounts.json"))
    }

    pub fn load() -> Result<Self> {
        let path = Self::path()?;
        if !path.exists() {
            return Ok(Self::default());
        }
        let text = std::fs::read_to_string(&path)
            .with_context(|| format!("reading {}", path.display()))?;
        if text.trim().is_empty() {
            return Ok(Self::default());
        }
        serde_json::from_str(&text).with_context(|| format!("parsing {}", path.display()))
    }

    pub fn save(&self) -> Result<()> {
        fsx::write_secure(&Self::path()?, &serde_json::to_vec_pretty(self)?)
    }

    pub fn get(&self, id: &str) -> OrgState {
        self.orgs.get(id).cloned().unwrap_or_default()
    }

    fn cool(&mut self, id: &str, until: u64, error: String) {
        let e = self.orgs.entry(id.to_string()).or_default();
        e.cooling_until = Some(until);
        e.last_error = Some(error);
        e.limit_hits = e.limit_hits.saturating_add(1);
    }
}

/// The next org after the active one (in opencode's list order) that is not cooling.
/// Never returns the active org itself.
pub fn pick_next<'a>(
    orgs: &'a [ConsoleOrg],
    state: &AccountState,
    now: u64,
) -> Option<&'a ConsoleOrg> {
    let n = orgs.len();
    let start = orgs
        .iter()
        .position(|o| o.active)
        .unwrap_or(n.saturating_sub(1));
    (1..n)
        .map(|off| &orgs[(start + off) % n])
        .find(|o| !o.active && !state.get(&o.id()).is_cooling(now))
}

/// The soonest time any listed org stops cooling.
pub fn soonest_reset(orgs: &[ConsoleOrg], state: &AccountState, now: u64) -> Option<u64> {
    orgs.iter()
        .filter_map(|o| state.get(&o.id()).cooling_until.filter(|&u| u > now))
        .min()
}

#[derive(Debug, PartialEq, Eq)]
pub enum Outcome {
    Switched { from: Option<String>, to: String },
    AllCooling { resume_at: u64 },
    FreeTierSkipped { account: Option<String> },
    NoOtherAccount,
}

/// React to a limit hit on a console-managed `opencode` provider.
pub async fn rotate(api: &Api, hit: &LimitHit, default_cooldown: Duration) -> Result<Outcome> {
    let orgs = api.console_orgs().await?;
    let active = orgs.iter().find(|o| o.active).cloned();
    let from = active.as_ref().map(ConsoleOrg::label);

    if hit.free_tier {
        crate::history::append(
            &crate::history::Event::new("free-limit")
                .note(format!("{} (not rotated)", hit.message)),
        );
        return Ok(Outcome::FreeTierSkipped { account: from });
    }

    let now = now_secs();
    let mut state = AccountState::load()?;
    if let Some(a) = &active {
        let secs = hit.retry_after_secs.unwrap_or(default_cooldown.as_secs());
        state.cool(&a.id(), now.saturating_add(secs), hit.message.clone());
    }
    let next = pick_next(&orgs, &state, now).cloned();
    state.save()?;

    let Some(next) = next else {
        if orgs.len() <= 1 {
            return Ok(Outcome::NoOtherAccount);
        }
        crate::history::append(&crate::history::Event::new("exhausted").note(hit.message.clone()));
        return Ok(Outcome::AllCooling {
            resume_at: soonest_reset(&orgs, &state, now).unwrap_or(now),
        });
    };

    api.console_switch(&next).await?;
    api.reload_providers().await?;
    crate::history::append(
        &crate::history::Event::new("account")
            .from(from.clone())
            .to(next.label())
            .note(hit.message.clone()),
    );
    Ok(Outcome::Switched {
        from,
        to: next.label(),
    })
}

/// `samsara accounts`: list the console accounts opencode is logged in to, with cooldowns.
pub async fn list() -> Result<()> {
    let api = crate::watcher::configured_api()?
        .context("not set up yet — run `samsara setup` and `samsara service install`")?;
    let orgs = api
        .console_orgs()
        .await
        .context("could not reach samsara's opencode server — is the daemon running?")?;
    let state = AccountState::load()?;
    let now = now_secs();
    if orgs.is_empty() {
        println!("  · no opencode accounts logged in");
    }
    for o in &orgs {
        let s = state.get(&o.id());
        let status = if o.active {
            crate::ui::paint(crate::ui::GOLD, "active")
        } else if s.is_cooling(now) {
            crate::ui::paint(
                crate::ui::CYAN,
                &format!(
                    "cooling {}",
                    crate::ui::fmt_dur(s.cooling_until.unwrap_or(now) - now)
                ),
            )
        } else {
            crate::ui::paint(crate::ui::GREEN, "ready")
        };
        println!(
            "  ✦ {:<44} {status}  (limits hit: {})",
            o.label(),
            s.limit_hits
        );
    }
    println!();
    println!("  Add an account: run `/connect` in opencode (or `opencode account login`).");
    println!("  Only paid-plan limits switch accounts; free-tier limits never do.");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn org(acc: &str, active: bool) -> ConsoleOrg {
        ConsoleOrg {
            account_id: acc.into(),
            account_email: format!("{acc}@x"),
            org_id: "wrk".into(),
            org_name: "Default".into(),
            active,
        }
    }

    #[test]
    fn picks_next_after_active_and_wraps() {
        let orgs = vec![org("a", false), org("b", true), org("c", false)];
        let s = AccountState::default();
        assert_eq!(pick_next(&orgs, &s, 0).unwrap().account_id, "c");
        let orgs = vec![org("a", false), org("b", false), org("c", true)];
        assert_eq!(pick_next(&orgs, &s, 0).unwrap().account_id, "a");
    }

    #[test]
    fn skips_cooling_and_never_returns_active() {
        let orgs = vec![org("a", true), org("b", false), org("c", false)];
        let mut s = AccountState::default();
        s.cool(&orgs[1].id(), 100, "x".into());
        assert_eq!(pick_next(&orgs, &s, 50).unwrap().account_id, "c");
        s.cool(&orgs[2].id(), 100, "x".into());
        assert_eq!(pick_next(&orgs, &s, 50), None);
        assert_eq!(soonest_reset(&orgs, &s, 50), Some(100));
        // cooldown over → b is selectable again
        assert_eq!(pick_next(&orgs, &s, 150).unwrap().account_id, "b");
    }

    #[test]
    fn single_account_has_no_next() {
        let orgs = vec![org("a", true)];
        assert_eq!(pick_next(&orgs, &AccountState::default(), 0), None);
    }
}
