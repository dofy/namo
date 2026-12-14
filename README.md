<p align="center">
  <img src="assets/namo-logo.png" alt="Namo" width="96" />
</p>

# Namo v2.0

[中文文档](README.zh-CN.md)

Ultra-lean **single-binary Rust** local AI assistant runtime, open multi-engine harness, and adaptive Feishu/Lark daemon.

> The legacy TypeScript + Web UI edition (`v0.10.0`) is preserved on tag [`v0.10.0`](https://github.com/dofy/namo/releases/tag/v0.10.0) and branch `legacy-v0.10`.

---

## Highlights

- **Pure CLI + Config Files (Zero Web UI)**: One directory (`agent.toml` + `agent.md` + `memory/`) defines an agent. Edit and save to hot-reload live without dropping connections.
- **Open Multi-Engine Harness**:
  - Built-in streaming drivers for **`agy`** (Antigravity), **`claude`** (Claude Code `stream-json`), and **`codex`** (`codex exec --json`).
  - Generic **`pty`** / **`oneshot`** CLI runners (`opencode`, `gemini`, or any local CLI) plus OpenAI-compatible **`http`** providers via `~/.namo/providers.toml`.
  - Respects your native local environment, credentials, and skills without rigid wrapper sandboxes.
- **Adaptive Light/Dark Feishu CardKit 2.0**:
  - **No hardcoded dark backgrounds**: default `theme = "auto"` uses Feishu Card 2.0's native adaptive surface and dual-mode `{ light_mode, dark_mode }` color tokens so cards seamlessly follow Feishu's Light & Dark system appearance.
  - Rich `[feishu.card]` customization: `mode` (`streaming` / `patch` / `plain`), `theme` (`auto` / `light` / `dark`), `accent`, `header_style` (`banner` / `compact` / `minimal` / `none`), `width_mode`, `show_thinking`, `show_tool_steps`, `collapse_steps`, `show_stats`, custom `[feishu.card.colors]`, and animated avatar keys.
- **Single-Process Daemon**: `namo up` runs pure-Rust Feishu WebSocket (`pbbp2` protobuf), CardKit streaming, attachment auto-download, hot-reload, Unix IPC, and durable `wait` / `cron` triggers in one ~7.4 MB native binary.
- **Multi-Agent Orchestration**: `namo run <engine>` for single-shot cross-engine calls, and `namo spawn --worktree` (`ls`, `attach`, `steer`, `diff`, `pr`, `rm`) for parallel isolated Git worktree + detached PTY development.

---

## Installation

Requires Rust 1.85+ (`cargo`).

```bash
git clone git@github.com:dofy/namo.git && cd namo
cargo build --release
mkdir -p ~/.local/bin
ln -sf "$PWD/target/release/namo" ~/.local/bin/namo
namo version
```

---

## Quick Start

### 1. Prepare Feishu / Lark App

In the Feishu Open Platform (or Lark Developer Console):
1. Enable **Bot** capability.
2. Under **Events & Callbacks**, choose **Long Connection (WebSocket)** and subscribe to `im.message.receive_v1`.
3. Grant scopes: `im:message`, `im:message:send_as_bot`, `im:message:readonly`, `im:message.p2p_msg:readonly`, `im:message.group_at_msg:readonly`, `im:chat:readonly`, `im:resource`, `cardkit:card:read`, `cardkit:card:write`, `application:application.bot:readonly`.
4. Publish an app version and save credentials to `~/.namo/feishu-creds.json` (`chmod 600`):

```json
{
  "app_id": "cli_xxxxxxxxxxxx",
  "app_secret": "xxxxxxxxxxxxxxxxxxxxxxxx"
}
```

### 2. Initialize & Configure an Agent Bundle

```bash
namo init ~/namo-agents/mimi --name "🍯 MiMi" --engine agy
```

Edit `~/namo-agents/mimi/agent.toml` (see [examples/agent.toml](examples/agent.toml)) to add your `allow_users` open_id and customize `[feishu.card]`, and edit `agent.md` (see [examples/agent.md](examples/agent.md)) for persona/rules.

### 3. Store Secrets & Run Diagnostics

```bash
# Encrypted with ChaCha20-Poly1305 (~/.namo/master.key mode 0600)
namo env set ANTHROPIC_API_KEY=... --dir ~/namo-agents/mimi
namo env set ANTHROPIC_BASE_URL=https://... --plain --dir ~/namo-agents/mimi

# Self-check engines, tools, credentials, and DB
namo doctor --dir ~/namo-agents/mimi

# Preview adaptive Light/Dark Card 2.0 JSON (or add --send --chat oc_xxx)
namo card preview --dir ~/namo-agents/mimi
```

### 4. Run Foreground or Install as OS Service

```bash
# Foreground
namo up --dir ~/namo-agents/mimi

# Background daemon (macOS launchd or Linux systemd --user, auto-detects stable PATH)
namo service install --dir ~/namo-agents/mimi --allow-user ou_xxxxxxxx
namo service status --dir ~/namo-agents/mimi
namo service logs --dir ~/namo-agents/mimi
```

---

## Adaptive Feishu Card Configuration (`[feishu.card]`)

```toml
[feishu.card]
mode = "streaming"              # streaming (CardKit 2.0) | patch | plain
theme = "auto"                  # auto (follows Feishu Light/Dark) | light | dark
accent = "orange"               # blue | indigo | purple | violet | turquoise | green | orange | yellow | red | carmine | grey | wathet
header_style = "compact"        # banner | compact | minimal | none
width_mode = "default"          # default (<=600px) | compact (400px) | fill
show_thinking = true
show_tool_steps = true
collapse_steps = true
max_steps_preview = 8
show_stats = true
show_engine_badge = true
streaming_interval_ms = 350

# Optional custom Light/Dark RGBA overrides
# [feishu.card.colors]
# accent_light  = "rgba(234, 118, 12, 1)"
# accent_dark   = "rgba(255, 168, 52, 1)"
# surface_light = "rgba(31, 35, 41, 0.04)"
# surface_dark  = "rgba(255, 255, 255, 0.06)"
```

Upload custom avatar/scene GIFs using the bot's own credentials:
```bash
namo card upload-image ./assets/avatar_working.gif --dir ~/namo-agents/mimi
```

---

## Open Provider Registry (`~/.namo/providers.toml`)

Extend or register any CLI, PTY, or OpenAI-compatible HTTP model without touching Namo's source (see [examples/providers.toml](examples/providers.toml)):

```toml
[providers.claude-fast]
extends = "claude"
model = "claude-sonnet-4-5"

[providers.local-ollama]
protocol = "http"
url = "http://127.0.0.1:11434/v1/chat/completions"
model = "qwen2.5-coder:32b"
```

---

## CLI Reference

| Command | Description |
| :--- | :--- |
| `namo init <dir>` | Scaffold `agent.toml`, `agent.md`, `memory/`, `assets/` |
| `namo up [--dir] [--allow-user]` | Run single-process Feishu WS + CardKit + triggers + hot-reload daemon |
| `namo chat [--dir] [--engine] [prompt]` | Interactive REPL or single-shot chat using the agent bundle |
| `namo run <engine> -- <prompt>` | Single-shot dispatch to any built-in or custom engine |
| `namo ask "<prompt>" [--chat]` | Inject an async prompt into the running `namo up` daemon via IPC |
| `namo send "<text>" [--chat\|--open-id] [--card]` | Push a 0-token notification or adaptive card directly to Feishu |
| `namo card preview [--send] \| upload-image <file>` | Inspect/send adaptive Card 2.0 JSON or upload image assets |
| `namo env set\|list\|unset` | Manage encrypted/plain per-instance environment variables |
| `namo wait timer\|gh-ci\|gh-run\|http\|file\|list\|cancel` | Durable one-shot async triggers stored in SQLite |
| `namo cron add\|list\|pause\|resume\|rm` | Recurring 5-field cron jobs (supports `@morning`, `@weekdays`, `@hourly`, `@daily`) |
| `namo inbox [--release <id>]` | Inspect or release quarantined messages from unlisted senders |
| `namo recall [query]` / `namo memory lint` | Search Markdown memory & history; validate memory links and budget |
| `namo spawn` / `ls` / `attach` / `steer` / `diff` / `pr` / `rm` | Parallel multi-agent coding sessions in isolated Git worktrees + PTY |
| `namo doctor [--json]` | Check installed engines, CLI tools, Feishu auth, DB, and daemon health |
| `namo service install\|status\|restart\|uninstall\|logs` | Manage macOS `launchd` / Linux `systemd --user` background service |

### In-Chat Feishu Slash Commands
- `/status` — Show active engine, turns, card theme config, and working directory
- `/engine <name>` — Switch engine for the current chat (`agy`, `claude`, `codex`, or custom provider)
- `/model <name|default>` — Override model for the current chat
- `/reset` (or `/new`) — Reset the conversation session

---

## License

MIT
