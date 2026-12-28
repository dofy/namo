<p align="center">
  <img src="assets/namo-logo.png" alt="Namo" width="96" />
</p>

<h1 align="center">Namo</h1>

<p align="center">
  A single-binary Rust runtime that turns a Feishu/Lark bot into your local AI assistant.<br/>
  Bring your own local engines, persona, Markdown memory, and adaptive CardKit 2.0 cards.
</p>

<p align="center">
  <a href="https://github.com/dofy/namo/releases/latest"><img src="https://img.shields.io/github/v/release/dofy/namo?color=f5832a" alt="Release" /></a>
  <a href="LICENSE"><img src="https://img.shields.io/github/license/dofy/namo?color=blue" alt="License: MIT" /></a>
  <img src="https://img.shields.io/badge/platform-macOS%20%7C%20Linux-lightgrey" alt="Platform: macOS | Linux" />
  <img src="https://img.shields.io/badge/rust-1.85%2B-orange" alt="Rust 1.85+" />
</p>

<p align="center">
  <a href="https://namo.phpz.org">Website</a> · English · <a href="README.zh-CN.md">中文</a>
</p>

![Namo Feishu CardKit 2.0 card states](assets/feishu-cards-preview.en.png)

## Contents

- [Highlights](#highlights)
- [Install](#install)
- [Quick Start](#quick-start)
- [Configuration](#configuration)
- [Feishu Chat Commands](#feishu-chat-commands)
- [CLI Reference](#cli-reference)
- [Architecture](#architecture)
- [Development](#development)

## Highlights

- **One folder is one agent.** `agent.toml`, `agent.md`, and `memory/` define everything. Save a file and Namo hot-reloads it without dropping the Feishu connection. There is no web UI.
- **Bring your own engines.** First-class streaming for `agy`, `claude`, and `codex`. Add any PTY or one-shot CLI (`opencode`, `gemini`, …) or OpenAI-compatible HTTP endpoint in `~/.namo/providers.toml`.
- **Adaptive Feishu cards.** CardKit 2.0 streaming cards follow Feishu Light/Dark mode, size themselves to the content, turn Markdown tables into native tables, and support per-state PNG/GIF avatars.
- **One process.** `namo up` runs the pure-Rust Feishu WebSocket (`pbbp2`), card streaming, attachment download, Unix IPC, hot-reload, and durable `wait` / `cron` triggers in one ~7.4 MB binary.
- **Parallel coding agents.** `namo run` calls any engine once. `namo spawn --worktree` starts background coding sessions in isolated Git worktrees.

## Install

**Homebrew (macOS and Linux, recommended)**

```bash
brew install dofy/tap/namo
brew upgrade namo        # later
```

**Pre-built binaries**: download the archive for your platform from [GitHub Releases](https://github.com/dofy/namo/releases) (`aarch64-apple-darwin`, `x86_64-apple-darwin`, `x86_64-unknown-linux-gnu`, `aarch64-unknown-linux-gnu`), check it against `SHA256SUMS.txt`, and put `namo` on your `PATH`.

**From source** (Rust 1.85+):

```bash
git clone git@github.com:dofy/namo.git && cd namo
cargo build --release
mkdir -p ~/.local/bin && ln -sf "$PWD/target/release/namo" ~/.local/bin/namo
```

## Quick Start

### 1. Create the Feishu / Lark app

1. In the Feishu Open Platform (or Lark Developer Console), enable the **Bot** capability.
2. Under **Events & Callbacks**, select **Long Connection (WebSocket)** and subscribe to `im.message.receive_v1`.
3. Grant these permissions: `im:message`, `im:message:send_as_bot`, `im:message:readonly`, `im:message.p2p_msg:readonly`, `im:message.group_at_msg:readonly`, `im:chat:readonly`, `im:resource`, `cardkit:card:read`, `cardkit:card:write`, `application:application.bot:readonly`.
4. Publish an app version. Save the credentials to `~/.namo/feishu-creds.json` and run `chmod 600` on the file:

   ```json
   { "app_id": "cli_xxxxxxxxxxxx", "app_secret": "xxxxxxxxxxxxxxxxxxxxxxxx" }
   ```

### 2. Create an agent and run it

```bash
namo init                                        # guided setup: detects engines and the Feishu bot
# Non-interactive:
# namo init ~/namo-agents/mimi --name "🍯 MiMi" --engine agy --allow-user ou_xxx --yes

namo env set ANTHROPIC_API_KEY=... --dir ~/namo-agents/mimi
namo doctor --dir ~/namo-agents/mimi             # check engines, Feishu auth, DB
namo up --dir ~/namo-agents/mimi                 # run in the foreground
namo service install --dir ~/namo-agents/mimi    # or install as a launchd / systemd --user service
```

![Namo CLI welcome and terminal chat](assets/cli-preview.png)

> **Finding the agent directory.** When you omit `--dir`, Namo uses `$NAMO_AGENT_DIR`, then `./agent.toml`, then the only agent in `~/namo-agents/`. Global state lives in `~/.namo` (set `NAMO_HOME` to change it).

## Configuration

### Agent directory

```text
~/namo-agents/mimi/
├── agent.toml   # engine, access, Feishu, and card settings (hot-reloaded)
├── agent.md     # persona and rules (hot-reloaded)
├── memory/      # Markdown memory injected within a size budget
└── assets/      # optional PNG/GIF avatars
```

### `agent.toml`

The full annotated template is [examples/agent.toml](examples/agent.toml).

```toml
[agent]
id = "mimi"
display_name = "🍯 MiMi"
persona = "agent.md"
engine = "agy"                # agy | claude | codex | opencode | gemini | any provider id
# model = "claude-sonnet-4-5"
# workdir = "~/Works"          # working directory for engine commands (default: agent dir)
warm_session = true           # keep a warm process for stream-json engines (agy, claude)
extra_args = []               # extra CLI flags passed to the engine
concurrency = 4               # max concurrent turns across chats
turn_timeout_secs = 600
memory_dir = "memory"

[access]
allow_users = ["ou_xxxxxxxx"] # app-specific Feishu open_ids
allow_chats = []
allow_all = false
require_mention_in_group = true
quarantine_unknown = true     # store messages from unknown senders for `namo inbox`

[feishu]
credentials = "~/.namo/feishu-creds.json"
domain = "feishu"             # feishu (open.feishu.cn) | lark (open.larksuite.com)
coalesce_ms = 1200            # merge rapid messages from the same sender
download_attachments = true
```

### Card options (`[feishu.card]`)

```toml
[feishu.card]
mode = "streaming"            # streaming (CardKit 2.0) | patch | plain
theme = "auto"                # auto (follows Feishu Light/Dark) | light | dark
accent = "orange"             # blue | indigo | purple | violet | turquoise | green | orange | yellow | red | carmine | grey | wathet
header_style = "compact"      # banner | compact | minimal | none
width_mode = "auto"           # auto | default (<=600px) | compact (400px) | fill
header_template_working = "orange"   # banner header colors per state
header_template_done = "green"
header_template_error = "red"
show_thinking = true
show_tool_steps = true
collapse_steps = true
max_steps_preview = 8
show_stats = true
show_engine_badge = true
streaming_interval_ms = 350
# avatar_working = "img_v3_..."   # upload with `namo card upload-image` (PNG/GIF, transparency supported)
# avatar_done = "img_v3_..."
# avatar_stopped = "img_v3_..."   # used when avatar_error is unset
# avatar_error = "img_v3_..."
# avatar_size = 56                # base width (24 to 200 px)
# avatar_width = 112              # explicit width for wide images (max 120px on compact cards)
# avatar_height = 56              # explicit height (forces a fixed crop box)
# avatar_scale = "fit"            # fit (no cropping) | crop
# avatar_position = "left"        # left | right
# footer_note = "Namo v2"

# Optional Light/Dark color overrides. Keep this table after all [feishu.card] keys.
# [feishu.card.colors]
# accent_light    = "rgba(234, 118, 12, 1)"
# accent_dark     = "rgba(255, 168, 52, 1)"
# accent_bg_light = "rgba(234, 118, 12, 0.10)"
# accent_bg_dark  = "rgba(255, 168, 52, 0.16)"
# surface_light   = "rgba(31, 35, 41, 0.04)"
# surface_dark    = "rgba(255, 255, 255, 0.06)"
# muted_light     = "rgba(100, 110, 125, 1)"
# muted_dark      = "rgba(158, 168, 182, 1)"
```

- **Width.** `width_mode = "auto"` uses `compact` for short finished replies, `default` for medium replies and the start of a stream, and `fill` for tables, wide code blocks, and long reports. The card widens mid-stream when wide content appears.
- **Tables.** On finished cards, Markdown tables become native Feishu `table` components (up to 5 per card). Tables with 2–5 columns get widths in proportion to their content. Tables with 6 or more columns scroll horizontally.
- **Avatars.** `avatar_scale = "fit"` scales square and 16:9 images without cropping. `avatar_position = "right"` keeps the header on one row on narrow and mobile cards.

### Providers (`~/.namo/providers.toml`)

Add CLIs, PTY agents, or OpenAI-compatible HTTP models without changing code. See [examples/providers.toml](examples/providers.toml).

```toml
[providers.claude-fast]
extends = "claude"
model = "claude-sonnet-4-5"
# extra_args = ["--permission-mode", "bypassPermissions"]
# env = { ANTHROPIC_BASE_URL = "https://..." }

[providers.opencode]
protocol = "pty"              # stream-json | codex | pty | oneshot | http
command = "opencode"
args = ["run", "{prompt}"]

[providers.gateway]
protocol = "http"
url = "https://example.org/v1/chat/completions"
model = "your-model"
api_key_env = "GATEWAY_API_KEY"
# stream_options = false      # omit usage options but keep streaming
```

- A provider that only overrides `model` on a built-in engine keeps that engine's protocol. Use `extends` to create an alias such as `claude-fast`.
- A provider with `command` or `args` but no `protocol` or `extends` runs as a generic `oneshot` command, even if its name matches a built-in engine.
- **HTTP providers** support SSE streaming and plain JSON. Use them with `namo run gateway -- "hello"` or `namo chat --engine gateway`. `namo doctor` checks the configuration without sending a model request. `namo spawn` needs a terminal command, so it does not accept HTTP providers.
- By default Namo sends `stream: true` and `stream_options.include_usage: true`. If the gateway returns HTTP 400 or 422 and the error names `stream_options` or `include_usage`, Namo retries once without `stream_options`. Set `stream_options = false` to skip the failed first attempt. Aliases inherit this setting through `extends`.

## Feishu Chat Commands

Namo processes supported slash commands before sending anything to an engine (0 tokens).

| Command | Action |
|---|---|
| `/status` | Show engine, model and source, turn count, card settings, and working directory. |
| `/engine <name>` | Use another engine for this chat (`agy`, `claude`, `codex`, or a provider). |
| `/model <name\|default>` | Set or reset the model for this chat. |
| `/reset`, `/new` | Clear the session for this chat. |

The model comes from this chat's `/model` override, then `[agent].model`, then the engine default (`unknown` if unnamed). If the engine reports a model at session start, `/status` shows it first and keeps the requested model alongside it if they differ.

## CLI Reference

### Owner approval for agent sessions

Chat text is not an owner command. In a recognized agent session:

- **Owner terminal only:** `init` and `env set|unset` are always refused, even with `--owner-approved`. The owner must run these commands in their own terminal.
- **Service operations:** `up` and `service install|uninstall|restart` require owner approval and a non-empty, non-secret reason, e.g. `namo service restart --owner-approved 'Owner approved restart after rebuild'`. The flag is a guardrail with an audit trail, not a security control. It records the caller's assertion without verifying the chat.

An agent session has non-terminal stdin **or** stderr and at least one [session marker](src/cli_guard.rs) from Namo (`NAMO_CHAT_ID`), Cursor, Claude Code, or Codex. Interactive terminals and unmarked scripts need no flag. All other commands and routine agent tools bypass this guard and its audit.

Each guarded call, including a human's, records the decision (`allowed` or `refused`, not command success), time, command, redacted arguments, reason, marker names, parent PID/process and working directory in `$NAMO_HOME/logs/<id>.err.log` and `cli_audit` in `$NAMO_HOME/instances/<id>/namo.db`. Global or unresolved calls use `logs/namo.err.log` and `namo.db` under the same home (default `~/.namo`). Never put credentials in the reason.

### Agent and daemon

```bash
namo                                    # welcome summary: engines, agent, daemon status
namo init [<dir>] [--id <id>] [--name "<display_name>"] [--engine <eng>] \
          [--allow-user <ou_xxx>]... [--yes]
namo up [--dir <dir>] [--feishu <creds.json>] [--allow-user <ou_xxx>]...
namo status [--dir <dir>]               # local daemon status
namo doctor [--dir <dir>] [--json]      # engines, CLI tools, Feishu auth, DB, daemon
namo version
```

### Chat and messaging

```bash
# Terminal chat with live thinking, tool steps, code highlighting, and history (/help /status /reset /quit)
namo chat [--dir <dir>] [--engine <eng>] [--model <model>] ["<single-shot prompt>"]

# One-shot call to any engine; no agent directory needed
namo run <engine> [--model <model>] [--dir <workdir>] [--instance <env-id>] -- "<prompt>"

# Send a prompt to the running daemon over Unix IPC
namo ask "<prompt>" [--chat <oc_xxx>] [--dir <dir>]

# Send a zero-token notification, image, or card to Feishu
namo send ["<markdown>"] [--image <path|img_key>] [--reply-to <om_xxx> | --chat <oc_xxx> | --open-id <ou_xxx>] [--card] [--dir <dir>]
```

### Cards, secrets, and quarantine

```bash
namo card preview [--phase working|done|error] [--dir <dir>] [--send --chat <oc_xxx> | --send --open-id <ou_xxx>]
namo card upload-image <path/to/image.gif> [--dir <dir>]       # prints img_v3_...

namo env set KEY=VALUE [--plain] [--instance <id>] [--dir <dir>]   # ChaCha20-Poly1305 encrypted unless --plain
namo env list [--json] [--instance <id>] [--dir <dir>]
namo env unset KEY [--instance <id>] [--dir <dir>]

namo inbox [--all] [--release <id>] [--dir <dir>]              # messages from unknown senders
```

### Triggers (`wait` and `cron`)

Triggers are stored in SQLite and polled by `namo up`.

```bash
namo wait timer  --in 15m --prompt "Check deployment" [--chat <oc_xxx>]      # or --at <RFC3339>
namo wait gh-ci  --repo owner/repo --pr 42 --prompt "Summarize CI result"
namo wait gh-run --repo owner/repo --run-id 12345 --prompt "Report workflow status"
namo wait http   --url https://api.example.com/health --expect-status 200 [--contains "ok"] --prompt "Service is up"
namo wait file   --path /tmp/build.done --prompt "Build artifact ready"
namo wait list [--all]
namo wait cancel <wait-id>

# 5-field cron in local time; aliases: @morning @weekdays @hourly @daily @weekly
namo cron add "@morning" --prompt "Send daily standup summary" [--chat <oc_xxx>]
namo cron add "*/30 * * * *" --prompt "Check server health"
namo cron list
namo cron pause <cron-id> | resume <cron-id> | rm <cron-id>
```

### Memory

```bash
namo recall ["<keyword>"] [--sender <ou_xxx>] [--since <RFC3339>] [--limit 20] [--dir <dir>]
namo memory lint [--json] [--dir <dir>]       # file count, size budget, broken links
```

### Worktree and PTY sessions

```bash
namo spawn --engine <codex|claude|agy|...> [--worktree] [--branch <name>] [--repo <dir>] --prompt "<task>"
namo ls [--json]                              # running sessions first
namo attach <id>                              # stream live output (Ctrl+C detaches)
namo steer <id> "<instruction>"               # type into the session's PTY
namo diff <id> [--file <path>]
namo pr <id> [--title "<title>"] [--draft]    # push the branch and open a PR with `gh`
namo rm <id> [--worktree]
```

`--worktree` honors `.worktreeinclude`.

### OS service

```bash
namo service install   [--dir <dir>] [--allow-user <ou_xxx>]...   # macOS launchd / Linux systemd --user
namo service status    [--dir <dir>]
namo service restart   [--dir <dir>]
namo service logs      [--dir <dir>] [-n 40]
namo service uninstall [--dir <dir>]
```

## Architecture

Message flow from the Feishu WebSocket through access control, routing, and context assembly to the streaming card:

![Feishu / Lark ⇄ Namo ⇄ Agent message flow](assets/architecture-flow.en.png)

| Module | Role |
|---|---|
| `src/feishu/` | Feishu WebSocket (`pbbp2`), IM and CardKit API, adaptive cards, channel runtime |
| `src/engine/` | Engine drivers: stream-json (`agy`, `claude`), `codex`, PTY / one-shot, HTTP |
| `src/daemon.rs` | `namo up`: single-process daemon, hot-reload, IPC |
| `src/triggers.rs` | `wait` and `cron` poller |
| `src/spawn.rs` | Worktree and PTY sessions |

## Development

```bash
cargo test --all-targets
cargo clippy --all-targets
cargo build --release        # target/release/namo
```

The TypeScript + web UI version (`v0.10.0`) is archived at tag [`v0.10.0`](https://github.com/dofy/namo/releases/tag/v0.10.0) and branch `legacy-v0.10`.

## License

[MIT](LICENSE)
