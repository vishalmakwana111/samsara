//! Minimal client for a user-run `opencode serve` (opencode 1.18.x, verified against the
//! shipped binary): HTTP Basic auth as `opencode:<password>`, `GET /global/event` (SSE),
//! `POST /global/dispose`, and `POST /session/{id}/abort`.
//!
//! Why these calls: opencode caches each directory's provider state (including the API key
//! copied from auth.json) until its instance is disposed. `POST /global/dispose` disposes
//! every instance, so the next request re-reads auth.json. The server and the TUI attached
//! to it keep running; only the cached provider state is rebuilt.

use anyhow::{Context, Result, bail};
use reqwest::{Method, RequestBuilder};
use serde_json::{Value, json};
use std::time::Duration;

/// One console org opencode can switch to (`GET /experimental/console/orgs`).
#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConsoleOrg {
    #[serde(rename = "accountID")]
    pub account_id: String,
    pub account_email: String,
    #[serde(rename = "orgID")]
    pub org_id: String,
    pub org_name: String,
    pub active: bool,
}

impl ConsoleOrg {
    /// Stable id samsara uses to track this org's cooldown.
    pub fn id(&self) -> String {
        format!("{}/{}", self.account_id, self.org_id)
    }
    /// Human label, e.g. `you@example.com · Default`.
    pub fn label(&self) -> String {
        format!("{} · {}", self.account_email, self.org_name)
    }
}

/// A user prompt that never got an answer, replayable on the new key.
#[derive(Debug, PartialEq, Eq)]
pub struct Prompt {
    pub text: String,
    pub provider: String,
    pub model: String,
    pub agent: Option<String>,
}

/// The user's last message, if it never got a real answer. Returns None when the last
/// prompt was answered, or when it contains non-text parts (files etc.), which are not
/// replayed automatically. `messages` is the JSON array from `GET /session/{id}/message`.
pub fn pending_prompt(messages: &Value) -> Option<Prompt> {
    let arr = messages.as_array()?;
    let last_user = arr.iter().rposition(|m| m["info"]["role"] == "user")?;
    let answered = arr[last_user + 1..].iter().any(|m| {
        m["info"]["role"] == "assistant"
            && m["info"]["error"].is_null()
            && m["parts"].as_array().is_some_and(|ps| {
                ps.iter().any(|p| {
                    p["type"] == "text" && p["text"].as_str().is_some_and(|t| !t.trim().is_empty())
                })
            })
    });
    if answered {
        return None;
    }
    let user = &arr[last_user];
    let parts = user["parts"].as_array()?;
    if parts.iter().any(|p| p["type"] != "text") {
        return None;
    }
    let text = parts
        .iter()
        .filter_map(|p| p["text"].as_str())
        .collect::<Vec<_>>()
        .join("\n");
    if text.trim().is_empty() {
        return None;
    }
    let model = &user["info"]["model"];
    Some(Prompt {
        text,
        provider: model["providerID"].as_str()?.to_string(),
        model: model["modelID"].as_str()?.to_string(),
        agent: user["info"]["agent"].as_str().map(str::to_string),
    })
}

/// The header opencode uses to pick a directory's instance.
const DIRECTORY_HEADER: &str = "x-opencode-directory";

/// Session ids go into URL paths, so only accept the characters opencode uses for them.
fn check_session_id(session: &str) -> Result<()> {
    if session.is_empty()
        || !session
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_')
    {
        bail!("refusing unexpected session id '{session}'");
    }
    Ok(())
}

/// Timeout for short JSON calls. Deliberately not set on the client: the SSE stream on
/// `/global/event` is long-lived and a client-wide timeout would cut it off.
const CALL_TIMEOUT: Duration = Duration::from_secs(20);

pub struct Api {
    base: String,
    password: Option<String>,
    client: reqwest::Client,
}

impl Api {
    pub fn new(base: &str, password: Option<String>) -> Result<Self> {
        let client = reqwest::Client::builder()
            .user_agent(concat!("samsara/", env!("CARGO_PKG_VERSION")))
            .connect_timeout(Duration::from_secs(10))
            .build()
            .context("building HTTP client")?;
        Ok(Api {
            base: base.trim_end_matches('/').to_string(),
            password,
            client,
        })
    }

    pub fn base(&self) -> &str {
        &self.base
    }

    /// A request to `path` with Basic auth applied when a password is known.
    pub fn request(&self, method: Method, path: &str) -> RequestBuilder {
        let req = self.client.request(method, format!("{}{path}", self.base));
        match &self.password {
            Some(pw) => req.basic_auth("opencode", Some(pw)),
            None => req,
        }
    }

    /// A short JSON call (bounded by `CALL_TIMEOUT`).
    fn call(&self, method: Method, path: &str) -> RequestBuilder {
        self.request(method, path).timeout(CALL_TIMEOUT)
    }

    /// True when a logged-in console account manages the `opencode` provider. In that case
    /// opencode authenticates with the account's token and ignores the auth.json key.
    pub async fn console_manages_opencode(&self) -> Result<bool> {
        let v: Value = self
            .call(Method::GET, "/experimental/console")
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        Ok(v["consoleManagedProviders"]
            .as_array()
            .is_some_and(|a| a.iter().any(|p| p == "opencode")))
    }

    /// Every console org across all accounts logged in to opencode.
    pub async fn console_orgs(&self) -> Result<Vec<ConsoleOrg>> {
        let v: Value = self
            .call(Method::GET, "/experimental/console/orgs")
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        serde_json::from_value(v["orgs"].clone()).context("decoding console orgs")
    }

    /// Make `org` the active console account/org (persisted by opencode).
    pub async fn console_switch(&self, org: &ConsoleOrg) -> Result<()> {
        let ok: bool = self
            .call(Method::POST, "/experimental/console/switch")
            .json(&json!({ "accountID": org.account_id, "orgID": org.org_id }))
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        if !ok {
            bail!("opencode refused to switch to {}", org.label());
        }
        Ok(())
    }

    /// Dispose every opencode instance so each reloads auth.json on its next request.
    pub async fn reload_providers(&self) -> Result<()> {
        let ok: bool = self
            .call(Method::POST, "/global/dispose")
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        if !ok {
            bail!("opencode refused to dispose its instances");
        }
        Ok(())
    }

    /// After a reload, continue a session whose turn died on the exhausted key: re-send its
    /// last unanswered text prompt with the same model and agent. Returns the prompt sent,
    /// or None if there was nothing to resend.
    pub async fn resume(&self, session: &str, directory: Option<&str>) -> Result<Option<Prompt>> {
        check_session_id(session)?;
        let mut messages = self.call(Method::GET, &format!("/session/{session}/message"));
        if let Some(d) = directory {
            messages = messages.header(DIRECTORY_HEADER, d);
        }
        let messages: Value = messages.send().await?.error_for_status()?.json().await?;
        let Some(prompt) = pending_prompt(&messages) else {
            return Ok(None);
        };

        // Clear any leftover busy state, then replay the prompt on the reloaded provider.
        let _ = self.abort(session).await;
        let mut body = json!({
            "model": { "providerID": prompt.provider, "modelID": prompt.model },
            "parts": [{ "type": "text", "text": prompt.text }],
        });
        if let Some(agent) = &prompt.agent {
            body["agent"] = json!(agent);
        }
        let mut send = self
            .call(Method::POST, &format!("/session/{session}/prompt_async"))
            .json(&body);
        if let Some(d) = directory {
            send = send.header(DIRECTORY_HEADER, d);
        }
        send.send().await?.error_for_status()?;
        Ok(Some(prompt))
    }

    /// Abort a session's in-flight turn (used to stop a retry stalled on an exhausted key).
    pub async fn abort(&self, session: &str) -> Result<()> {
        check_session_id(session)?;
        let ok: bool = self
            .call(Method::POST, &format!("/session/{session}/abort"))
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        if !ok {
            bail!("opencode did not abort session {session}");
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    // Shapes copied from a live opencode 1.18.32 `GET /session/{id}/message`.
    fn user(text: &str) -> Value {
        json!({"info": {"role": "user", "agent": "build",
                        "model": {"providerID": "opencode", "modelID": "test-model"}},
               "parts": [{"type": "text", "text": text}]})
    }
    fn empty_assistant_error() -> Value {
        json!({"info": {"role": "assistant", "error": {"name": "APIError"}}, "parts": []})
    }
    fn answered() -> Value {
        json!({"info": {"role": "assistant", "error": null},
               "parts": [{"type": "step-start"}, {"type": "text", "text": "ok"}, {"type": "step-finish"}]})
    }

    #[test]
    fn resends_unanswered_prompt_with_its_model() {
        let msgs = json!([user("hello"), empty_assistant_error()]);
        let p = pending_prompt(&msgs).expect("unanswered");
        assert_eq!(p.text, "hello");
        assert_eq!(p.provider, "opencode");
        assert_eq!(p.model, "test-model");
        assert_eq!(p.agent.as_deref(), Some("build"));
    }

    #[test]
    fn does_not_resend_when_answered() {
        let msgs = json!([user("hello"), answered()]);
        assert_eq!(pending_prompt(&msgs), None);
    }

    #[test]
    fn only_last_prompt_counts() {
        // "hello" was answered; "continue" was not → resend "continue" only.
        let msgs = json!([
            user("hello"),
            answered(),
            user("continue"),
            empty_assistant_error()
        ]);
        assert_eq!(pending_prompt(&msgs).unwrap().text, "continue");
    }

    #[test]
    fn skips_prompts_with_non_text_parts() {
        let mut u = user("look at this");
        u["parts"]
            .as_array_mut()
            .unwrap()
            .push(json!({"type": "file", "url": "x"}));
        assert_eq!(pending_prompt(&json!([u])), None);
    }

    #[test]
    fn no_user_message_means_nothing_to_resend() {
        assert_eq!(pending_prompt(&json!([])), None);
    }
}
