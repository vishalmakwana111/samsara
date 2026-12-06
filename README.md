<div align="center">

# ✦ samsara

**Auto-rotating [opencode Zen](https://opencode.ai/docs/zen/) API-key supervisor**

*The endless cycle of death & rebirth — your Zen keys cycle use → limit → cooldown → reborn into rotation.*

[![CI](https://github.com/vishalmakwana111/samsara/actions/workflows/ci.yml/badge.svg)](https://github.com/vishalmakwana111/samsara/actions/workflows/ci.yml)
[![Release](https://github.com/vishalmakwana111/samsara/actions/workflows/release.yml/badge.svg)](https://github.com/vishalmakwana111/samsara/actions/workflows/release.yml)
[![License: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](LICENSE)

</div>

When your active opencode Zen key hits its rolling usage limit (the "12h limit"), opencode
just *waits* — for hours. `samsara` watches for that moment, swaps opencode to your next key,
and keeps you working. Your keys are rendered as a **constellation** of stars: the active one
burns bright, cooling ones dim and brighten again as they near rebirth.

---

## Install

**One click** (macOS & Linux, arm64/x64):

```sh
curl -fsSL https://raw.githubusercontent.com/vishalmakwana111/samsara/master/install.sh | sh
```

Installs the latest release binary to `~/.local/bin`. Override with `SAMSARA_INSTALL_DIR` or
pin a tag with `SAMSARA_VERSION=v0.1.0`.

<details>
<summary>Other ways</summary>

**Prebuilt binaries:** grab a `.tar.gz` from the [latest release](https://github.com/vishalmakwana111/samsara/releases/latest).

**From source** (needs Rust):

```sh
git clone https://github.com/vishalmakwana111/samsara
cd samsara && cargo build --release   # -> target/release/samsara
```

</details>

Make sure `~/.local/bin` is on your `PATH`:

```sh
echo 'export PATH="$HOME/.local/bin:$PATH"' >> ~/.zshrc && source ~/.zshrc
```

## Quick start

```sh
samsara add sk-zen-XXXX --label work       # add a key (first becomes active)
samsara add sk-zen-YYYY --label personal
samsara list                               # see the constellation
samsara daemon                             # run the supervisor; auto-rotates on limit
```

Leave `samsara daemon` running in the background (tmux / `&` / a launchd service) alongside
your normal `opencode` usage.

## Commands

| Command | What it does |
|---|---|
| `samsara add <key> [--label N] [--provider P] [--stdin] [--no-verify]` | Add a key (validated against the provider; first becomes active) |
| `samsara remove <label>` | Remove a key |
| `samsara list` | Render the constellation of keys |
| `samsara status` | Active key, live server, daemon, cooldowns + warnings |
| `samsara switch <label>` | Manually activate a key (swap + reload opencode) |
| `samsara pin/unpin <label>` | Prefer/unprefer a key under the `priority` policy |
| `samsara disable/enable <label>` | Exclude/include a key from rotation |
| `samsara priority <label> <n>` | Set rotation priority (higher chosen first) |
| `samsara stats` | Per-key usage: limit-hits, priority, last-active |
| `samsara history [-l N]` | Recent rotation history |
| `samsara doctor` | Preflight self-check (validates keys, flags footguns) |
| `samsara config [--cooldown …] [--policy …] [--banner …] [--webhook …]` | View/change settings |
| `samsara secure enable/disable/status` | Store secrets in the macOS Keychain |
| `samsara service install/uninstall/status` | Run as a launchd/systemd background service |
| `samsara watch` | Live full-screen dashboard |
| `samsara update [--force]` | Self-update to the latest release |
| `samsara daemon [--default-cooldown 12h] [--dir P] [--debug-events]` | Run the supervisor |

### Highlights

- **Trust:** `samsara doctor` validates each key against Zen and flags the silent-failure
  modes (`OPENCODE_API_KEY` override, duplicate keys, auth.json out of sync, opencode down).
  `add` verifies a key before accepting it; `--stdin` keeps keys out of shell history.
- **Set-and-forget:** `samsara service install` runs the daemon under launchd (macOS) or
  systemd (Linux) — auto-start on login, restart on failure.
- **Rotation policy:** `round-robin` (default) or `priority` (pinned → priority → least-recently-used).
- **Notifications:** desktop banner and/or webhook on rotation & exhaustion (`samsara config`).
- **Security:** opt-in macOS Keychain storage (`samsara secure enable`); plaintext `0600` otherwise.
- **Multi-provider:** `--provider opencode|openrouter|anthropic` — swaps the matching auth.json entry.
- **Insight:** `samsara stats` shows per-key usage — active time, activity/**burn rate**,
  activations, limit-hits, and a **learned cooldown** (samsara learns each account's real reset
  window from observed `retry-after`, and uses it as the fallback). `samsara history` is a JSONL
  rotation log.

## Updating

Once installed, upgrading is one command:

```sh
samsara update
```

It checks the latest release, downloads the binary for your platform, verifies its SHA-256,
and atomically replaces itself. (If samsara is installed somewhere that needs root, re-run the
`install.sh` one-liner with `sudo` instead.)

## How it works

opencode reads its Zen credential from `~/.local/share/opencode/auth.json` under the
`opencode` provider. samsara keeps its own key pool and:

1. **Watches** opencode's event stream (`GET /global/event`, SSE, HTTP Basic auth) for the
   usage-limit signal — a `session.status` event with `type: retry` and
   `action.reason: account_rate_limit` (Go limit, reset time known from `retry-after`) or
   `free_tier_limit` (free model, no reset time → the default cooldown applies).
2. **Rotates** on a hit: cools the exhausted key, then rewrites `auth.json` to the next
   available key — **preserving your other providers** (e.g. OpenRouter) and keeping mode `0600`.
3. **Reloads** opencode: opencode caches each instance's provider config (including the key)
   until the instance is disposed. With a configured server, samsara calls
   `POST /global/dispose`, so the next request reads the new key. The server and your TUI keep
   running.
4. **Continues** the session: the reload ends the turn that hit the limit, so samsara re-sends
   that session's last unanswered text prompt (same model and agent) on the new key. Prompts
   with files or other non-text parts are not re-sent; samsara logs a message to send them again.

### Setup (one time)

opencode's TUI can't be reached by samsara on its own. samsara runs `opencode serve` for you,
and you open opencode through samsara:

```sh
samsara setup              # finds opencode, creates a server password, saves config
samsara service install    # starts the daemon, which keeps opencode serve running
samsara opencode           # use this instead of plain `opencode`
```

`samsara opencode` passes any extra arguments to opencode. The daemon restarts the server if it
stops. Rotation was tested end to end against opencode 1.18.32. The interactive `samsara opencode`
TUI was only checked to start and attach without errors.

If you already run your own `opencode serve`, skip `samsara setup` and set it up manually with
`samsara config --opencode-url <url> --opencode-password-stdin`. The daemon then uses that server
and does not start one.

### Multiple opencode accounts (`/connect` logins)

If you're logged in to opencode with `/connect` (or `opencode account login`), opencode uses that
account's login and **ignores the keys in `auth.json`**. samsara detects this and rotates
**accounts** instead of keys:

```sh
# in opencode: /connect → OpenCode → approve in the browser (repeat for each account)
samsara accounts           # list logged-in accounts, which is active, cooldowns
```

On a paid-plan limit (Go or credits), samsara cools the active account until its reset, switches
opencode to the next logged-in account (`POST /experimental/console/switch`), reloads, and re-sends
your last message. **Free-tier limits never switch accounts:** cycling free accounts to get around
the free cap is against opencode's terms. Add credits or Go instead.

## The look — a constellation

Your keys are stars. Active = bright **gold**, ready = **green**, cooling = dim **cyan** that
brightens as it nears rebirth. On a burnout the daemon streaks a **comet** to the reborn key.

```sh
bash demo-sky.sh    # live preview: twinkling stars + a comet on rebirth (Ctrl-C to stop)
```

Colors are ANSI truecolor and auto-disable when piped or `NO_COLOR` is set; force with
`SAMSARA_COLOR=always|never`.

## Notes & caveats

- **Credential precedence:** if `OPENCODE_API_KEY` is set, or
  `provider.opencode.options.apiKey` is set in `opencode.json`, those OVERRIDE `auth.json` and
  samsara's swaps are ignored. `samsara status` warns about the env var — unset it.
- **Storage:** keys live in `~/.config/samsara/keys.json` (mode `0600`); the active key is
  mirrored into opencode's `auth.json`. Paths honor `XDG_DATA_HOME` / `XDG_STATE_HOME` /
  `XDG_CONFIG_HOME`.
- **Platforms:** macOS & Linux (the daemon reload uses Unix signals).

### Verified vs. pending

Verified against a live opencode v1.17.13 server: server discovery, HTTP Basic auth,
`/api/event` SSE subscription + parsing, `auth.json` read-modify-write (0600, other providers
preserved), key-pool CRUD, cooldown selection, daemon reconnect/backoff.

Pending live confirmation (needs a genuinely exhausted key to trigger a real 429):

1. The exact `account_rate_limit` payload — detection matches it robustly and is unit-tested;
   run `samsara daemon --debug-events` to capture the real event and confirm.
2. **Auto-resume** — after swap+restart, whether the interrupted session continues on its own
   or needs one nudge. A future enhancement can re-drive the session for fully seamless resume.

## Development

```sh
cargo test           # unit tests
cargo clippy --all-targets -- -D warnings
cargo fmt --all
```

See [CONTRIBUTING.md](CONTRIBUTING.md). Licensed under [MIT](LICENSE).
