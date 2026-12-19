<p align="center">
  <img src="assets/namo-logo.png" alt="Namo" width="96" />
</p>

# Namo v2.0

[中文文档](README.zh-CN.md)

Ultra-lean **single-binary Rust** local AI assistant runtime, open multi-engine harness, and adaptive Feishu/Lark daemon.

> Legacy TypeScript + Web UI (`v0.10.0`) is archived at tag [`v0.10.0`](https://github.com/dofy/namo/releases/tag/v0.10.0) and branch `legacy-v0.10`.

---

## Why v2.0

- **Pure CLI + Config Files (Zero Web UI)**: One folder (`agent.toml` + `agent.md` + `memory/`) defines an agent. Save to hot-reload live without restarting WebSockets.
- **Open Multi-Engine Harness**: First-class streaming for `agy`, `claude`, and `codex`, plus generic `pty` / `oneshot` CLIs (`opencode`, `gemini`, any binary) and OpenAI-compatible `http` endpoints via `~/.namo/providers.toml`. Reuses your native local environment and skills.
- **Adaptive Light/Dark Feishu CardKit 2.0**: Default `theme = "auto"` follows Feishu Light/Dark modes seamlessly, with content-adaptive card width (`width_mode = "auto"`), automatic Markdown-to-native Feishu `table` column-width adaptation, and flexible `[feishu.card]` avatar & color customization.
- **Single-Process Daemon**: `namo up` runs pure-Rust Feishu WebSocket (`pbbp2` protobuf), CardKit streaming, attachment download, Unix IPC, hot-reload, and durable `wait` / `cron` triggers in one ~7.4 MB binary.
- **Multi-Agent Orchestration**: `namo run` for instant cross-engine calls; `namo spawn --worktree` for parallel isolated Git worktree + detached PTY coding sessions.

---

## Architecture & Message Flow

![Feishu / Lark ⇄ Namo ⇄ Agent Communication & Decision Flow](assets/architecture-flow.png)

## Feishu Card Preview

Adaptive Light/Dark CardKit 2.0 cards with per-state transparent PNG/GIF avatars (`left` or `right`, square or 16:9 proportional scaling), content-adaptive card & native table widths, live thinking & collapsible tool steps, and graceful shutdown notices:

![Namo Feishu CardKit 2.0 Typical States Preview](assets/feishu-cards-preview.en.png)

## Terminal UI Preview

Run `namo` for a live status overview, or `namo chat` for interactive terminal chat with thinking previews, tool execution steps, syntax-highlighted code blocks, and full arrow-key / history editing:

![Namo CLI Welcome & Interactive Chat Preview](assets/cli-chat-preview.en.png)

---

## Install & Quick Start

### Homebrew (Recommended, macOS & Linux)

```bash
brew install dofy/tap/namo
# Upgrade later
brew upgrade namo
```

### Pre-built Binaries

Download the tarball for your platform (`aarch64-apple-darwin`, `x86_64-apple-darwin`, `x86_64-unknown-linux-gnu`, `aarch64-unknown-linux-gnu`) from [GitHub Releases](https://github.com/dofy/namo/releases) and place `namo` on your `PATH`.

### Build from Source

Requires Rust 1.85+.

```bash
git clone git@github.com:dofy/namo.git && cd namo
cargo build --release
mkdir -p ~/.local/bin && ln -sf "$PWD/target/release/namo" ~/.local/bin/namo
```

### 1. Feishu / Lark App Setup
1. Enable **Bot** capability in Feishu Open Platform / Lark Developer Console.
2. Under **Events & Callbacks**, select **Long Connection (WebSocket)** and subscribe to `im.message.receive_v1`.
3. Enable permissions: `im:message`, `im:message:send_as_bot`, `im:message:readonly`, `im:message.p2p_msg:readonly`, `im:message.group_at_msg:readonly`, `im:chat:readonly`, `im:resource`, `cardkit:card:read`, `cardkit:card:write`, `application:application.bot:readonly`.
4. Publish an app version and save `~/.namo/feishu-creds.json` (`chmod 600`):
   ```json
   { "app_id": "cli_xxxxxxxxxxxx", "app_secret": "xxxxxxxxxxxxxxxxxxxxxxxx" }
   ```

### 2. Initialize, Check & Run

```bash
namo init                                                 # guided setup (auto-detects engines & Feishu bot)
# Or non-interactive one-liner:
# namo init ~/namo-agents/mimi --name "🍯 MiMi" --engine agy --allow-user ou_xxx --yes
namo env set ANTHROPIC_API_KEY=... --dir ~/namo-agents/mimi
namo doctor --dir ~/namo-agents/mimi
namo up --dir ~/namo-agents/mimi                          # foreground
namo service install --dir ~/namo-agents/mimi             # macOS launchd / Linux systemd
```

> **Auto-discovery for `--dir`**: When omitted, Namo checks `$NAMO_AGENT_DIR`, then `./agent.toml`, then a sole agent inside `~/namo-agents/`. Global state defaults to `~/.namo` (override with `NAMO_HOME`).

---

## Configuration

### 1. Agent Directory Layout
```text
~/namo-agents/mimi/
├── agent.toml   # Engine, access allowlist, Feishu & card settings (hot-reloaded)
├── agent.md     # Persona, rules, and instructions (hot-reloaded)
├── memory/      # Pure Markdown memory files (injected within budget)
└── assets/      # Optional GIF/PNG avatars
```

### 2. `agent.toml` & Adaptive Card Options
Full example: [examples/agent.toml](examples/agent.toml).

```toml
[agent]
id = "mimi"
display_name = "🍯 MiMi"
mode = "native"               # native (default: Namo cards/memory/engines) | orca (handoff Feishu bot to Orca)
persona = "agent.md"
engine = "agy"                # agy | claude | codex | opencode | gemini | custom provider
# model = "kaon/claude-opus-5-5"
# workdir = "~/Works/Seven"
# extra_args = []             # Extra CLI flags forwarded to the engine
concurrency = 4
turn_timeout_secs = 600
memory_dir = "memory"

[access]
allow_users = ["ou_xxxxxxxx"] # App-specific Feishu open_ids
allow_chats = []
allow_all = false
require_mention_in_group = true
quarantine_unknown = true     # Unlisted senders go to `namo inbox`

[feishu]
credentials = "~/.namo/feishu-creds.json"
domain = "feishu"             # feishu (open.feishu.cn) | lark (open.larksuite.com)
coalesce_ms = 1200
download_attachments = true

[feishu.card]
mode = "streaming"            # streaming (CardKit 2.0) | patch | plain
theme = "auto"                # auto (adapts to Feishu Light/Dark!) | light | dark
accent = "orange"             # blue|indigo|purple|violet|turquoise|green|orange|yellow|red|carmine|grey|wathet
header_style = "compact"      # banner | compact | minimal | none
width_mode = "auto"           # auto (adapts to content) | default (<=600px, code default) | compact (400px) | fill
header_template_working = "orange"
header_template_done = "green"
header_template_error = "red"
show_thinking = true
show_tool_steps = true
collapse_steps = true
max_steps_preview = 8
show_stats = true
show_engine_badge = true
streaming_interval_ms = 350
# avatar_working = "img_v3_..."  # Upload via `namo card upload-image` (supports transparent PNG/GIF)
# avatar_done = "img_v3_..."
# avatar_stopped = "img_v3_..."  # Fallback avatar when avatar_error is unset
# avatar_error = "img_v3_..."
# avatar_size = 56               # Base width in px (default 56; clamped to 24..=200)
# avatar_width = 112             # Optional explicit width for wide/16:9 images (capped at 120px on compact cards)
# avatar_height = 56             # Optional explicit height (forces fixed WxH crop_center box)
# avatar_scale = "fit"           # fit (default: proportional fit_horizontal, no cropping) | crop (fixed crop_center)
# avatar_position = "left"       # left (default) | right (stays single-row on narrow/mobile cards)
# footer_note = "Namo v2"

# Optional custom Light/Dark RGBA overrides (must stay after all `[feishu.card]` keys)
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

**Adaptive Card Width & Native Tables**

- `width_mode = "auto"` picks `compact` (400px) for short finished replies, `default` (≤600px) for medium replies and streaming start, and `fill` (full width) for Markdown tables, wide/multi-line code blocks, or long reports (widening mid-stream as soon as wide content appears).
- On finished cards, Markdown tables are automatically converted into native Feishu Card 2.0 `table` components (up to 5 per card): 2–5 column tables receive content-proportional percentage widths (`row_height: "auto"`, `lark_md` formatting, alignment preserved), and 6+ column tables use `width: "auto"` for smooth horizontal scrolling.
- `avatar_scale = "fit"` (default) uses `fit_horizontal` inside a fixed-width column so square and wide (e.g. 16:9) animated GIFs/PNGs scale proportionally without cropping; `avatar_position = "right"` keeps a single-row header (`flex_mode: "none"`) even on 400px/mobile cards.

**Orca Modes (`mode = "orca-hub"` & `mode = "orca"`)**

Namo provides two isolated Orca (`orca.dev`) modes alongside `mode = "native"`, all live-switchable via Feishu `/mode` or `namo mode`:

1. **`mode = "orca-hub"` (Recommended: single Feishu control plane for all Orca projects, sessions & bots)**
   - Namo owns the Feishu WebSocket + adaptive CardKit 2.0 streaming cards and talks directly to Orca over its local Unix socket RPC (`orca-runtime.json`) with zero-token slash commands and no pairing step:
   - `/projects` (`/p`), `/sessions [filter]` (`/s`), `/bots` (`/b`), `/use <index|session_id>`, `/bot <name|index>`, `/new <project> [agent]`, `/history [n]`
   - **Zero-token natural-language routing** (Chinese & English): e.g. `"switch to orca-hub"`, `"切回原生模式"`, `"有哪些项目"`, `"list sessions"`, `"切到 PM"`, `"切到第五个会话"`, or one-shot switch-and-ask (`"切到 PM，帮我看下进度"`).
   - Regular messages stream directly into the selected Orca `chat` session or Bot Home Chat while staying live-synced with `Orca.app`.
2. **`mode = "orca"` (1:1 native Feishu handoff)**
   - Namo bypasses its own Feishu WebSocket, CardKit renderer, memory, and engines completely, handing the Feishu bot credentials directly to Orca (`bots.lark.connectManual`) for Orca's native single-bot cards, approval buttons, and threads.

```toml
[agent]
id = "mimi"
display_name = "🍯 MiMi"
mode = "orca-hub"                           # "native" | "orca-hub" | "orca"

[feishu]
credentials = "~/.namo/feishu-creds.json"   # Reuses your existing Feishu bot credentials
domain = "feishu"                           # feishu | lark

[orca]
# Always attaches to any already-running Orca (Orca.app or `orca serve`) first.
# Fallback when neither is running: "serve" (default) | "desktop" | "none"
launch = "serve"
disconnect_on_stop = true                   # Cleanly disconnects Orca's Lark WS on stop or mode switch (mode = "orca")
# bot_id = ""                               # mode = "orca" optional: pin an Orca Bot ID (or `/mode orca <bot>`)
# bot_agent = "codex"                       # Optional: default Orca agent for `/new` or bot creation
# user_data_path = ""                       # Leave omitted to share Orca.app's default profile & settings
# use_orcad = false                         # Set true on headless SSH macOS to run pure-Node `orcad`
```

- Use `/mode native`, `/mode orca-hub`, or `/mode orca [bot]` in Feishu to switch live at any time; failed live switches automatically roll back to the previous mode.
- Only `mode = "orca"` requires one-time `pair <code>` confirmation on first manual link; `mode = "orca-hub"` uses Namo's `allow_users`/`allow_chats` directly.

### 3. Open Provider Registry (`~/.namo/providers.toml`)
Add any CLI, PTY agent, or OpenAI-compatible HTTP model without modifying code ([examples/providers.toml](examples/providers.toml)):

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
# stream_options = false       # Omit usage options while keeping streaming enabled
```

Overriding only the `model` of a built-in engine preserves its protocol. Use `extends` for an alias such as `claude-fast` above. A provider with an explicit `command` or `args` and no `protocol` or `extends` still runs as a generic `oneshot` command, even if its name matches a built-in engine.

**HTTP gateway compatibility**

- Replace the example URL and model, then use `namo run gateway -- "hello"` or `namo chat --engine gateway`. HTTP providers support streaming SSE and regular JSON responses. `namo doctor` checks the endpoint configuration without sending a model request. `namo spawn` requires a terminal command.
- By default, Namo sends `stream: true` and `stream_options.include_usage: true`. If the gateway returns HTTP 400 or 422 and its error identifies `stream_options` or `include_usage`, Namo retries once without `stream_options`, keeping streaming enabled. Other errors and failures after streaming begins do not trigger a retry.
- Set `stream_options = false` on a provider to omit the field from the first request. This avoids the failed attempt on known incompatible gateways and works with gateways that omit the parameter name from errors. Aliases inherit this setting via `extends`. Token counts are unavailable if the gateway omits usage data.

---

## CLI Usage & Flags

### Core Daemon & Chat

```bash
# Show welcome summary (detected engines, agent & daemon status)
namo

# Guided setup for a new agent bundle (auto-detects installed engines & Feishu creds)
namo init [<dir>] [--id <id>] [--name "<display_name>"] [--engine <eng>] [--allow-user <ou_xxx>]... [--yes]

# Start single-process daemon (Feishu WS + CardKit + triggers + IPC + hot-reload)
namo up [--dir <dir>] [--feishu <creds.json>] [--allow-user <ou_xxx>]...

# Local terminal chat (live thinking/tool steps, code highlighting, arrow keys & history; /help /status /reset /quit)
namo chat [--dir <dir>] [--engine <eng>] [--model <model>] ["<single-shot prompt>"]

# Single-shot cross-engine call (works anywhere, no agent bundle needed)
namo run <engine> [--model <model>] [--dir <workdir>] [--instance <env-id>] -- "<prompt>"

# Inject an async task into the running `namo up` daemon via Unix IPC
namo ask "<prompt>" [--chat <oc_xxx>] [--dir <dir>]

# Push a 0-token notification or image (or adaptive Card 2.0 with --card) directly to Feishu
namo send ["<markdown>"] [--image <path|img_key>] [--reply-to <om_xxx> | --chat <oc_xxx> | --open-id <ou_xxx>] [--card] [--dir <dir>]
```

### Feishu Cards, Secrets & Quarantine

```bash
# Print adaptive Card 2.0 JSON, or send a live preview card (working | done | error)
namo card preview [--phase working|done|error] [--dir <dir>] [--send --chat <oc_xxx> | --send --open-id <ou_xxx>]

# Upload an avatar/scene image with this bot's own credentials -> prints img_v3_...
namo card upload-image <path/to/image.gif> [--dir <dir>]

# Encrypted (ChaCha20-Poly1305) or plain per-instance env vars
namo env set KEY=VALUE [--plain] [--instance <id>] [--dir <dir>]
namo env list [--json] [--instance <id>] [--dir <dir>]
namo env unset KEY [--instance <id>] [--dir <dir>]

# View or release quarantined messages from non-allowlisted senders
namo inbox [--all] [--release <id>] [--dir <dir>]
```

### Durable Triggers (`wait` & `cron`)

Stored in SQLite and polled automatically by `namo up`.

```bash
# One-shot waits (timer | gh-ci | gh-run | http | file)
namo wait timer  --in 15m --prompt "Check deployment" [--chat <oc_xxx>]       # or --at <RFC3339>
namo wait gh-ci  --repo owner/repo --pr 42 --prompt "Summarize CI result"
namo wait gh-run --repo owner/repo --run-id 12345 --prompt "Report workflow status"
namo wait http   --url https://api.example.com/health --expect-status 200 [--contains "ok"] --prompt "Service is up"
namo wait file   --path /tmp/build.done --prompt "Build artifact ready"
namo wait list [--all]
namo wait cancel <wait-id>

# Recurring 5-field cron jobs in local timezone (aliases: @morning @weekdays @hourly @daily @weekly)
namo cron add "@morning" --prompt "Send daily standup summary" [--chat <oc_xxx>]
namo cron add "*/30 * * * *" --prompt "Check server health"
namo cron list
namo cron pause <cron-id> | resume <cron-id> | rm <cron-id>
```

### Memory & Recall

```bash
# Search Markdown memory files and SQLite conversation history
namo recall ["<keyword>"] [--sender <ou_xxx>] [--since <RFC3339>] [--limit 20] [--dir <dir>]

# Validate memory file count, byte/line budget, and broken relative links
namo memory lint [--json] [--dir <dir>]
```

### Multi-Agent Worktree & PTY Orchestration

```bash
# Launch a background coding agent (optionally in an isolated Git worktree; honors .worktreeinclude)
namo spawn --engine <codex|claude|agy|...> [--worktree] [--branch <name>] [--repo <dir>] --prompt "<task>"

# Monitor, interact with, review, and clean up spawned sessions
namo ls [--json]                                  # List all sessions (running pinned on top)
namo attach <id>                                  # Stream live PTY output (Ctrl+C detaches)
namo steer <id> "<instruction>"                   # Send live input into a running session's PTY
namo diff <id> [--file <path>]                    # View git diff in the session's worktree
namo pr <id> [--title "<title>"] [--draft]        # Push branch & open GitHub PR via `gh`
namo rm <id> [--worktree]                         # Stop session and optionally remove worktree
```

### Diagnostics & OS Service Management

```bash
# Check engines, CLI tools (git/gh/linear/lark-cli), Feishu auth, DB, and daemon status
namo doctor [--dir <dir>] [--json]

# Install/manage macOS launchd or Linux systemd --user daemon (auto-detects stable PATH)
namo service install   [--dir <dir>] [--allow-user <ou_xxx>]...
namo service status    [--dir <dir>]
namo service restart   [--dir <dir>]
namo service logs      [--dir <dir>] [-n 40]
namo service uninstall [--dir <dir>]
```

### In-Chat Feishu Slash Commands
- `/status` — Active mode, engine, session turn count, card config, and working directory
- `/mode [native|orca]` — Inspect or live-switch runtime mode (verifies local Orca availability before switching to `orca`, warns if missing, and auto-rolls back to `native` on handoff failure)
- `/engine <name>` — Switch engine for the current chat (`agy`, `claude`, `codex`, or custom provider)
- `/model <name|default>` — Override or reset the model for the current chat
- `/reset` or `/new` — Clear current session context

---

## License

MIT
