//! The supervisor daemon: subscribe to opencode's event stream, detect usage-limit
//! hits, and rotate the active Zen key.
//!
//! Event stream: `GET {server}/api/event` (SSE). Verified against opencode v1.18.32:
//! the envelope is `{id, type, data}`, and a limit shows up as `session.status` with
//! `status.type == "retry"`, `status.action.reason ∈ {account_rate_limit, free_tier_limit}`
//! and `status.next` (ms epoch). Source: `packages/opencode/src/session/retry.ts`,
//! `packages/schema/src/session-status-event.ts`. Detection searches recursively, so it does
//! not depend on the exact envelope.

use crate::config::Settings;
use crate::keystore::KeyStore;
use crate::local;
use crate::model::now_secs;
use crate::opencode_api::Api;
use crate::rotor::{self, LimitHit};
use anyhow::{Context, Result};
use eventsource_stream::Eventsource;
use futures_util::StreamExt;
use serde_json::Value;
use std::time::Duration;

const RETRY_REASONS: [&str; 2] = ["account_rate_limit", "free_tier_limit"];

pub async fn run(
    default_cooldown: Duration,
    dir: Option<String>,
    debug_events: bool,
) -> Result<()> {
    if !debug_events {
        let store = KeyStore::load()?;
        // With a configured server, a logged-in console account works without any keys.
        if store.keys.is_empty() && Settings::load()?.opencode_url.is_none() {
            anyhow::bail!("no keys in the pool — add some with `samsara add <key>` first");
        }
        // single-instance guard
        if let Some(pid) = crate::service::daemon_pid() {
            anyhow::bail!("a samsara daemon is already running (pid {pid})");
        }
        crate::service::write_pidfile()?;
        // Keep `opencode serve` running for the configured URL (no-op if not set up).
        tokio::spawn(crate::server::supervise());
        println!(
            "{}",
            crate::ui::constellation(&store.keys, store.active.as_deref(), 1.0)
        );
        println!(
            "{}",
            crate::ui::mark(
                crate::ui::VIOLET,
                "✦",
                &format!(
                    "watching the sky — {} stars, default cooldown {}",
                    store.keys.len(),
                    humantime::format_duration(default_cooldown)
                )
            )
        );
        if let Some(warn) = local::credential_override_warning() {
            tracing::warn!("{warn}");
        }
    }

    let mut backoff = Duration::from_secs(1);
    let mut usage = Usage::new(KeyStore::load().ok().and_then(|s| s.active));
    let mut guard = HitGuard::default();

    loop {
        let result = connect_and_watch(
            dir.as_deref(),
            default_cooldown,
            debug_events,
            &mut usage,
            &mut guard,
        )
        .await;
        // Persist accumulated usage before we (possibly) idle in reconnect backoff, so
        // downtime isn't counted as active time.
        usage.flush();
        match result {
            Ok(()) => {
                backoff = Duration::from_secs(1);
                tracing::info!("event stream ended; reconnecting…");
            }
            Err(e) => {
                tracing::warn!(
                    "event stream error: {e:#}; retrying in {}s",
                    backoff.as_secs()
                );
                tokio::time::sleep(backoff).await;
                backoff = (backoff * 2).min(Duration::from_secs(30));
            }
        }
    }
}

/// In-memory accumulator for per-key usage; flushed into the keystore periodically and on
/// rotation so `active_secs` / `events_seen` reflect real usage.
struct Usage {
    label: Option<String>,
    since: u64,
    events: u64,
    last_flush: u64,
}

impl Usage {
    fn new(label: Option<String>) -> Self {
        let n = now_secs();
        Usage {
            label,
            since: n,
            events: 0,
            last_flush: n,
        }
    }
    fn note_event(&mut self) {
        self.events += 1;
        if now_secs().saturating_sub(self.last_flush) >= 30 {
            self.flush();
        }
    }
    fn flush(&mut self) {
        let now = now_secs();
        let secs = now.saturating_sub(self.since);
        if let Some(l) = self.label.clone()
            && (secs > 0 || self.events > 0)
            && let Ok(mut s) = KeyStore::load()
        {
            s.add_usage(&l, secs, self.events);
            let _ = s.save();
        }
        self.since = now;
        self.events = 0;
        self.last_flush = now;
    }
    fn relabel(&mut self, label: Option<String>) {
        let now = now_secs();
        self.label = label;
        self.since = now;
        self.events = 0;
        self.last_flush = now;
    }
}

/// Seconds after a rotation during which further limit events are ignored. opencode can
/// still deliver buffered retry events from the session that just hit the limit; without
/// this guard each one would burn another key in a row.
const SETTLE_SECS: u64 = 60;

/// Suppresses limit events for `SETTLE_SECS` after one has been handled.
#[derive(Debug, Default)]
struct HitGuard {
    until: u64,
}

impl HitGuard {
    fn arm(&mut self, now: u64) {
        self.until = now.saturating_add(SETTLE_SECS);
    }
    fn suppressed(&self, now: u64) -> bool {
        now < self.until
    }
}

/// The opencode server samsara talks to: the configured `opencode serve` if `opencode_url`
/// is set (reloaded by dispose), otherwise a registered lildax daemon (reloaded by SIGTERM).
async fn connect_and_watch(
    dir: Option<&str>,
    default_cooldown: Duration,
    debug_events: bool,
    usage: &mut Usage,
    guard: &mut HitGuard,
) -> Result<()> {
    let (api, is_configured) = match configured_api()? {
        Some(api) => (api, true),
        None => (registered_api()?, false),
    };
    // Only a configured server is reloaded by dispose; a registered daemon by SIGTERM.
    let reload_api = is_configured.then_some(&api);

    // `/global/event` carries every directory's events. `/api/event` is bound to a single
    // directory's instance (and ends when that instance is disposed), so it misses sessions
    // in other projects. Use it only when the user pins a directory with `--dir`.
    let path = match dir {
        Some(d) => format!("/api/event?directory={}", urlencode(d)),
        None => "/global/event".to_string(),
    };
    let url = format!("{}{path}", api.base());
    let resp = api
        .request(reqwest::Method::GET, &path)
        .send()
        .await?
        .error_for_status()?;
    tracing::info!("subscribed to {url}");

    let mut stream = resp.bytes_stream().eventsource();
    while let Some(event) = stream.next().await {
        let event = event.context("reading SSE event")?;
        if event.data.is_empty() {
            continue;
        }
        if debug_events {
            println!("event[{}]: {}", event.event, event.data);
            continue;
        }
        usage.note_event();
        let Ok(json) = serde_json::from_str::<Value>(&event.data) else {
            continue;
        };
        if let Some(mut hit) = detect_limit(&json).or_else(|| detect_hard_limit(&json)) {
            if guard.suppressed(now_secs()) {
                tracing::debug!("ignoring limit event inside post-rotation settle window");
                continue;
            }
            hit.session = find_session_id(&json);
            let directory = json
                .get("directory")
                .and_then(Value::as_str)
                .map(str::to_string);
            usage.flush(); // count the burned key's active time up to the limit
            handle_hit(hit, directory, default_cooldown, reload_api).await?;
            guard.arm(now_secs());
            usage.relabel(KeyStore::load().ok().and_then(|s| s.active));
            // After rotating we SIGTERM the server; the stream will drop and we reconnect.
        }
    }
    Ok(())
}

/// Build the client for the configured `opencode serve`, if `opencode_url` is set.
pub fn configured_api() -> Result<Option<Api>> {
    let settings = Settings::load()?;
    let Some(url) = settings.opencode_url else {
        return Ok(None);
    };
    let password = crate::config::opencode_password()?.context(
        "opencode_url is set but no password is stored — run `samsara config --opencode-password-stdin`",
    )?;
    Ok(Some(Api::new(&url, Some(password))?))
}

/// Client for a registered lildax daemon (its registration file + password).
fn registered_api() -> Result<Api> {
    let reg = local::registration()?
        .filter(|r| local::pid_alive(r.pid))
        .context("opencode is not running or not registered (set `samsara config --opencode-url`, or start `opencode serve`)")?;
    Api::new(&reg.url, local::password()?)
}

/// The reload ends the turn that hit the limit (opencode tears down the instance's
/// fibers), so continue it on the new credential. Give the server a moment to finish
/// tearing down first.
async fn resume_session(api: &Api, sid: &str, directory: Option<&str>, to: &str) {
    tokio::time::sleep(Duration::from_millis(750)).await;
    match api.resume(sid, directory).await {
        Ok(Some(p)) => tracing::warn!(
            "session {sid}: re-sent your last prompt ({} chars) on '{to}'",
            p.text.chars().count()
        ),
        Ok(None) => tracing::info!("session {sid}: no unanswered prompt to re-send"),
        Err(e) => tracing::warn!("could not resume session {sid}: {e:#}"),
    }
}

/// Limit on a console-managed provider: rotate opencode accounts, not keys.
async fn handle_account_hit(
    api: &Api,
    hit: LimitHit,
    directory: Option<String>,
    default_cooldown: Duration,
) -> Result<()> {
    tracing::warn!(
        "usage limit hit on the active opencode account: {} (retry_after={:?}s)",
        hit.message,
        hit.retry_after_secs
    );
    match crate::accounts::rotate(api, &hit, default_cooldown).await? {
        crate::accounts::Outcome::Switched { from, to } => {
            println!("{}", crate::ui::comet(from.as_deref().unwrap_or("?"), &to));
            crate::notify::rotation(from.as_deref(), &to).await;
            if let Some(sid) = hit.session.as_deref() {
                resume_session(api, sid, directory.as_deref(), &to).await;
            }
        }
        crate::accounts::Outcome::AllCooling { resume_at } => {
            let wait = resume_at.saturating_sub(now_secs());
            tracing::warn!(
                "every opencode account is cooling; soonest reset in {}",
                crate::ui::fmt_dur(wait)
            );
            crate::notify::exhausted(wait).await;
        }
        crate::accounts::Outcome::FreeTierSkipped { account } => tracing::warn!(
            "free-tier limit on {}; samsara does not switch accounts on free-tier limits — add credits or Go to keep going",
            account.as_deref().unwrap_or("the active account")
        ),
        crate::accounts::Outcome::NoOtherAccount => tracing::warn!(
            "limit hit, but only one opencode account is logged in — add another with `/connect`"
        ),
    }
    Ok(())
}

async fn handle_hit(
    hit: LimitHit,
    directory: Option<String>,
    default_cooldown: Duration,
    reload_api: Option<&Api>,
) -> Result<()> {
    // A logged-in console account overrides auth.json, so rotate accounts instead of keys.
    if let Some(api) = reload_api {
        match api.console_manages_opencode().await {
            Ok(true) => return handle_account_hit(api, hit, directory, default_cooldown).await,
            Ok(false) => {}
            Err(e) => tracing::warn!("could not read opencode console state: {e:#}"),
        }
    }
    let mut store = KeyStore::load()?;
    let active = store.active.clone().unwrap_or_else(|| "(none)".into());
    tracing::warn!(
        "usage limit hit on active key '{active}': {} (retry_after={:?}s)",
        hit.message,
        hit.retry_after_secs
    );
    let session = hit.session.clone();
    match rotor::rotate(&mut store, &hit, default_cooldown, reload_api).await? {
        rotor::Outcome::Switched { from, to } => {
            println!("{}", crate::ui::comet(from.as_deref().unwrap_or("?"), &to));
            crate::notify::rotation(from.as_deref(), &to).await;
            match (session.as_deref(), reload_api) {
                (Some(sid), Some(api)) => resume_session(api, sid, directory.as_deref(), &to).await,
                (Some(sid), None) => {
                    tracing::info!("session {sid} hit the limit; send your message again")
                }
                (None, _) => {}
            }
        }
        rotor::Outcome::AllCooling { resume_at } => {
            let wait = resume_at.saturating_sub(now_secs());
            println!(
                "{}",
                crate::ui::mark(
                    crate::ui::CYAN,
                    "·",
                    &format!(
                        "every star is dark — soonest rebirth in {}",
                        crate::ui::fmt_dur(wait)
                    )
                )
            );
            crate::notify::exhausted(wait).await;
        }
        rotor::Outcome::Empty => tracing::error!("no keys in pool"),
    }
    Ok(())
}

/// Live full-screen dashboard: a twinkling constellation + recent history, refreshed
/// in place. Uses the alternate screen buffer; Ctrl-C restores the terminal.
pub async fn watch() -> Result<()> {
    use std::io::Write;
    print!("\x1b[?1049h\x1b[?25l"); // alt screen + hide cursor
    let _ = std::io::stdout().flush();

    let res = tokio::select! {
        _ = tokio::signal::ctrl_c() => Ok(()),
        r = watch_loop() => r,
    };

    print!("\x1b[?25h\x1b[?1049l"); // restore
    let _ = std::io::stdout().flush();
    res
}

async fn watch_loop() -> Result<()> {
    use std::io::Write;
    let mut frame: u64 = 0;
    loop {
        let store = KeyStore::load()?;
        let now = now_secs();
        let pulse = if (frame / 2).is_multiple_of(2) {
            1.0
        } else {
            0.45
        };

        let mut out = String::from("\x1b[2J\x1b[H");
        out.push_str(&crate::ui::constellation(
            &store.keys,
            store.active.as_deref(),
            pulse,
        ));
        out.push('\n');

        // footer: daemon + soonest reset
        let daemon = match crate::service::daemon_pid() {
            Some(pid) => {
                crate::ui::paint(crate::ui::GREEN, &format!("daemon watching (pid {pid})"))
            }
            None => crate::ui::paint(crate::ui::ASH, "daemon not running"),
        };
        out.push_str(&format!("  {daemon}\n"));
        if let Some(reset) = store.soonest_reset(now) {
            out.push_str(&format!(
                "  {}\n",
                crate::ui::paint(
                    crate::ui::CYAN,
                    &format!(
                        "next rebirth in {}",
                        crate::ui::fmt_dur(reset.saturating_sub(now))
                    )
                )
            ));
        }

        // recent history tail
        let events = crate::history::recent(5);
        if !events.is_empty() {
            out.push_str(&format!(
                "\n  {}\n",
                crate::ui::paint_bold(crate::ui::GOLD, "recent")
            ));
            for e in events {
                let detail = match (e.from.as_deref(), e.to.as_deref()) {
                    (Some(f), Some(t)) => format!("{f} → {t}"),
                    (_, Some(t)) => t.to_string(),
                    _ => e.note.clone().unwrap_or_default(),
                };
                out.push_str(&format!(
                    "  {} {} {}\n",
                    crate::ui::paint(
                        crate::ui::ASH,
                        &format!("{:>7}s ago", now.saturating_sub(e.ts))
                    ),
                    e.kind,
                    detail
                ));
            }
        }
        out.push_str(&crate::ui::paint(crate::ui::ASH, "\n  Ctrl-C to exit\n"));

        print!("{out}");
        let _ = std::io::stdout().flush();
        tokio::time::sleep(Duration::from_millis(500)).await;
        frame += 1;
    }
}

/// Hard-limit markers Zen uses for credit/monthly exhaustion (often surfaced as 401),
/// caught as a fallback when there's no retryable `account_rate_limit` action.
const HARD_MARKERS: [&str; 5] = [
    "GoUsageLimitError",
    "BlackUsageLimitError",
    "MonthlyLimitError",
    "insufficient_quota",
    "quota_exceeded",
];

/// Fallback detector: if the event mentions a hard usage/credit limit anywhere, treat it as
/// a limit hit (no retry-after → default cooldown applies).
fn detect_hard_limit(value: &Value) -> Option<LimitHit> {
    let blob = value.to_string();
    let marker = HARD_MARKERS.iter().find(|m| blob.contains(**m))?;
    Some(LimitHit {
        retry_after_secs: None,
        message: format!("{marker} (hard limit)"),
        session: None,
        free_tier: false,
    })
}

/// Recursively find a session id under a `sessionID` / `session_id` / `session` string field.
fn find_session_id(value: &Value) -> Option<String> {
    match value {
        Value::Object(obj) => {
            for key in ["sessionID", "session_id", "sessionId"] {
                if let Some(s) = obj.get(key).and_then(|v| v.as_str()) {
                    return Some(s.to_string());
                }
            }
            obj.values().find_map(find_session_id)
        }
        Value::Array(arr) => arr.iter().find_map(find_session_id),
        _ => None,
    }
}

/// Recursively search an event payload for the retry/limit marker and extract a `LimitHit`.
/// Matches an object carrying `action.reason ∈ RETRY_REASONS` (optionally under `type:"retry"`),
/// reading a human message and deriving `retry_after` from an absolute `next` (ms) when present.
fn detect_limit(value: &Value) -> Option<LimitHit> {
    fn action_reason_matches(obj: &serde_json::Map<String, Value>) -> bool {
        obj.get("action")
            .and_then(|a| a.get("reason"))
            .and_then(|r| r.as_str())
            .map(|r| RETRY_REASONS.contains(&r))
            .unwrap_or(false)
    }

    match value {
        Value::Object(obj) => {
            if action_reason_matches(obj) {
                let message = obj
                    .get("message")
                    .and_then(|m| m.as_str())
                    .or_else(|| {
                        obj.get("action")
                            .and_then(|a| a.get("message"))
                            .and_then(|m| m.as_str())
                    })
                    .unwrap_or("usage limit reached")
                    .to_string();
                // opencode's `next` is only a real reset time for account (Go) limits that sent
                // a retry-after header. Otherwise it's a seconds-long backoff (free tier), and
                // opencode writes "reset in ." when it has no reset time at all.
                let reason = obj
                    .get("action")
                    .and_then(|a| a.get("reason"))
                    .and_then(|r| r.as_str())
                    .unwrap_or_default();
                let reset_known = reason == "account_rate_limit" && !message.contains("reset in .");
                let retry_after_secs = obj
                    .get("next")
                    .and_then(|n| n.as_f64())
                    .map(|next_ms| {
                        let next_secs = (next_ms / 1000.0).round() as i64;
                        (next_secs - now_secs() as i64).max(0) as u64
                    })
                    .filter(|&s| s > 0)
                    .filter(|_| reset_known);
                return Some(LimitHit {
                    retry_after_secs,
                    message,
                    session: None,
                    free_tier: reason == "free_tier_limit",
                });
            }
            obj.values().find_map(detect_limit)
        }
        Value::Array(arr) => arr.iter().find_map(detect_limit),
        _ => None,
    }
}

/// Minimal percent-encoding for a directory path used as a query value.
fn urlencode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn detects_nested_retry_action() {
        // Shape modelled on status.set({type:"retry", message, action:{reason}, next})
        let ev = json!({
            "type": "session.status",
            "properties": {
                "status": {
                    "type": "retry",
                    "attempt": 2,
                    "message": "5 hour usage limit reached. It will reset in 3 hours",
                    "action": { "reason": "account_rate_limit", "provider": "opencode" },
                    "next": (now_secs() as f64 + 3600.0) * 1000.0
                }
            }
        });
        let hit = detect_limit(&ev).expect("should detect");
        assert!(hit.message.contains("usage limit"));
        let ra = hit.retry_after_secs.expect("retry_after from next");
        assert!((3595..=3605).contains(&ra), "got {ra}");
    }

    #[test]
    fn free_tier_limit_uses_default_cooldown_not_seconds_backoff() {
        // retry.ts: FreeUsageLimitError → free_tier_limit; `next` is only a seconds backoff.
        let ev = json!({"type":"session.status","data":{"sessionID":"ses_1","status":{
            "type":"retry","attempt":1,"message":"Free usage exceeded, subscribe to Go - https://opencode.ai/go",
            "action":{"reason":"free_tier_limit","provider":"opencode"},
            "next": (now_secs() as f64 + 5.0) * 1000.0}}});
        let hit = detect_limit(&ev).expect("should detect");
        assert_eq!(hit.retry_after_secs, None);
    }

    #[test]
    fn go_limit_without_retry_after_uses_default_cooldown() {
        // retry.ts: no retry-after header → resetIn is empty → "reset in ." in the message.
        let ev = json!({"type":"session.status","data":{"sessionID":"ses_1","status":{
            "type":"retry","attempt":1,
            "message":"Go usage limit reached. It will reset in . To continue - https://x",
            "action":{"reason":"account_rate_limit","provider":"opencode"},
            "next": (now_secs() as f64 + 3.0) * 1000.0}}});
        let hit = detect_limit(&ev).expect("should detect");
        assert_eq!(hit.retry_after_secs, None);
    }

    #[test]
    fn go_limit_with_retry_after_uses_reset_window() {
        let ev = json!({"type":"session.status","data":{"sessionID":"ses_1","status":{
            "type":"retry","attempt":1,
            "message":"Go usage limit reached. It will reset in 5 hours",
            "action":{"reason":"account_rate_limit","provider":"opencode"},
            "next": (now_secs() as f64 + 18000.0) * 1000.0}}});
        let hit = detect_limit(&ev).expect("should detect");
        let ra = hit.retry_after_secs.expect("reset window known");
        assert!((17995..=18005).contains(&ra), "got {ra}");
        assert_eq!(find_session_id(&ev).as_deref(), Some("ses_1"));
    }

    #[test]
    fn guard_suppresses_only_within_settle_window() {
        let mut g = HitGuard::default();
        assert!(!g.suppressed(100), "fresh guard must not suppress");
        g.arm(100);
        assert!(g.suppressed(100));
        assert!(g.suppressed(100 + SETTLE_SECS - 1));
        assert!(!g.suppressed(100 + SETTLE_SECS));
    }

    #[test]
    fn ignores_unrelated_events() {
        let ev = json!({"type":"message.updated","properties":{"part":{"type":"text"}}});
        assert!(detect_limit(&ev).is_none());
    }

    #[test]
    fn ignores_other_retry_reasons() {
        let ev = json!({"status":{"type":"retry","action":{"reason":"provider_overloaded"}}});
        assert!(detect_limit(&ev).is_none());
    }
}
