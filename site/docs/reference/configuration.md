# Configuration

Namo reads two kinds of files:

- **Per agent:** `agent.toml`, `agent.md`, and `memory/` in the agent directory. Namo hot-reloads them on save without dropping the Feishu connection.
- **Global:** `~/.namo/` (or `$NAMO_HOME`) holds `providers.toml`, the Feishu credentials, the encrypted env store, and the master key.

```text
~/namo-agents/mimi/
├── agent.toml   # mode, engine, access, Feishu, card, and Orca settings
├── agent.md     # persona and rules (native mode)
├── memory/      # Markdown memory (native mode)
└── assets/      # optional PNG/GIF avatars
```

The full annotated template is [examples/agent.toml](https://github.com/dofy/namo/blob/main/examples/agent.toml).

## agent.toml

```toml
[agent]
id = "mimi"
display_name = "🍯 MiMi"
mode = "native"               # native (default) | orca-hub | orca   (aliases: agent, hub)
persona = "agent.md"
engine = "agy"                # agy | claude | codex | opencode | gemini | any provider id
# model = "claude-sonnet-4-5"
# workdir = "~/Works"          # working directory for engine commands (default: agent dir)
warm_session = true           # keep a warm process for stream-json engines (agy, claude)
extra_args = []               # extra CLI flags passed to the engine
concurrency = 4               # max concurrent turns across chats
turn_timeout_secs = 600
memory_dir = "memory"

[access]                      # applies in native and orca-hub modes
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

[orca]                        # used by orca-hub and orca modes
launch = "serve"              # when no Orca is running: serve (default) | desktop | none
# bot_id = ""                 # orca mode: pin an Orca bot (also set by `namo mode orca --bot`)
```

### `[agent]`

| Key | Default | Description |
|---|---|---|
| `id` | required | Agent ID. Used for the database, IPC socket, and env store. |
| `display_name` | `"Namo"` | Name on Feishu cards. |
| `mode` | `"native"` | `native`, `orca-hub`, or `orca`. See [Run modes](/modes/). |
| `persona` | `"agent.md"` | Persona file, relative to the agent directory. |
| `engine` | `"agy"` | Built-in engine or a provider ID from `providers.toml`. |
| `model` | engine default | Model override. Chats can change it with `/model`. |
| `workdir` | agent directory | Working directory for engine commands. `~` is expanded. |
| `warm_session` | `true` | Keep a warm process for stream-json engines (`agy`, `claude`). |
| `extra_args` | `[]` | Extra CLI flags passed to the engine. |
| `concurrency` | `4` | Max concurrent turns across chats. |
| `turn_timeout_secs` | `600` | Max seconds per turn. |
| `memory_dir` | `"memory"` | Markdown memory directory. Namo injects up to 24 KB and 250 lines. |

### `[access]`

Used in `native` and `orca-hub` modes. In `orca` mode, Orca pairing replaces it.

| Key | Default | Description |
|---|---|---|
| `allow_users` | `[]` | Feishu open_ids (`ou_…`) allowed to talk to the bot. Open IDs are specific to each app. |
| `allow_chats` | `[]` | Chat IDs (`oc_…`) where every member is allowed. |
| `allow_all` | `false` | Allow everyone. Not recommended for an unattended bot. |
| `require_mention_in_group` | `true` | In group chats, answer only when the bot is mentioned. |
| `quarantine_unknown` | `true` | Store messages from unknown senders. Review them with `namo inbox`. |

`namo up --allow-user ou_xxx` adds users for one run without editing the file.

### `[feishu]`

| Key | Default | Description |
|---|---|---|
| `credentials` | required | Path to a JSON file with `app_id` and `app_secret`. Keep it at mode `600`. |
| `domain` | `"feishu"` | `feishu` (open.feishu.cn) or `lark` (open.larksuite.com). |
| `coalesce_ms` | `1200` | Merge rapid messages from the same sender within this window. |
| `download_attachments` | `true` | Download incoming images and files so the engine can read them. |

### `[orca]` {#orca}

Used by `orca-hub` and `orca`. Namo always attaches to a running Orca first (`Orca.app` or `orca serve`). These keys control what happens otherwise.

| Key | Default | Description |
|---|---|---|
| `launch` | `"serve"` | Fallback when no Orca is running: `serve` starts `orca serve`, `desktop` opens `Orca.app`, `none` fails. |
| `binary` | auto | Path to the `orca` CLI. |
| `user_data_path` | Orca default | Orca `userData` directory. Omit it to share `Orca.app`'s profile. |
| `bot_id` | none | `orca` mode: the Orca bot to bind. If unset, Namo matches by `app_id`, then by `display_name` or `id`, or creates a bot. |
| `bot_agent` | Orca default | Agent for bots that Namo creates, and the default for `/new` in `orca-hub`. |
| `use_orcad` | `false` | Run the pure-Node `orcad` runtime (useful on headless macOS over SSH). |
| `serve_args` | `[]` | Extra arguments when Namo starts `orca serve`. |
| `disconnect_on_stop` | `true` | `orca` mode: disconnect Orca's Lark connection when `namo up` stops or switches mode. |
| `poll_interval_secs` | `15` | Health check interval for the Orca runtime and Feishu connection. |

## Cards (`[feishu.card]`) {#cards}

Used in `native` and `orca-hub` modes.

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
# avatar_size = 56                # base width in px (24..=200)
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

| Key | Default | Description |
|---|---|---|
| `mode` | `"streaming"` | `streaming` (CardKit 2.0), `patch` (interactive message patch), or `plain` (Markdown post). |
| `theme` | `"auto"` | `auto` follows Feishu Light/Dark mode. Cards never hardcode a dark background. |
| `accent` | `"blue"` | Semantic accent color. |
| `header_style` | `"compact"` | `banner`, `compact`, `minimal`, or `none`. |
| `width_mode` | `"default"` | `auto`, `default` (up to 600 px), `compact` (400 px), or `fill`. |
| `header_template_*` | none | Banner header colors for `working`, `done`, and `error`. |
| `show_thinking`, `show_tool_steps`, `show_stats`, `show_engine_badge` | `true` | Visibility toggles. |
| `collapse_steps` | `true` | Collapse tool steps on finished cards. |
| `max_steps_preview` | `8` | Tool steps shown before collapsing. |
| `streaming_interval_ms` | `350` | Minimum interval between streaming updates. |
| `avatar_*` | none | Per-state avatar image keys and layout. |
| `footer_note` | none | Text in the card footer. |

- **Width.** `width_mode = "auto"` uses `compact` for short finished replies, `default` for medium replies and the start of a stream, and `fill` for tables, wide code blocks, and long reports. The card widens mid-stream when wide content appears.
- **Tables.** On finished cards, Markdown tables become native Feishu `table` components (up to 5 per card). Tables with 2–5 columns get widths in proportion to their content. Tables with 6 or more columns scroll horizontally.
- **Avatars.** Upload a PNG or GIF with `namo card upload-image <path>` and paste the printed `img_v3_…` key. `avatar_scale = "fit"` scales square and 16:9 images without cropping. `avatar_position = "right"` keeps the header on one row on narrow and mobile cards.
- **Preview.** `namo card preview --phase working|done|error` prints the card JSON. Add `--send --open-id ou_xxx` to send it to yourself.

## providers.toml {#providers}

`~/.namo/providers.toml` adds CLIs, PTY agents, or OpenAI-compatible HTTP models without changing code. See [examples/providers.toml](https://github.com/dofy/namo/blob/main/examples/providers.toml).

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

[providers.gemini]
protocol = "oneshot"
command = "gemini"
args = ["-p", "{prompt}"]

[providers.gateway]
protocol = "http"
url = "https://example.org/v1/chat/completions"
model = "your-model"
api_key_env = "GATEWAY_API_KEY"
# stream_options = false      # omit usage options but keep streaming
```

| Key | Description |
|---|---|
| `extends` | Inherit from a built-in engine or another provider, for example `claude`. |
| `protocol` | `stream-json`, `codex`, `pty`, `oneshot`, or `http`. |
| `command` | Executable to run. |
| `args` | Arguments. `{prompt}` is replaced with the prompt. |
| `extra_args` | Extra arguments appended to the command. |
| `model` | Model name. |
| `url` | `http` only: chat completions endpoint. |
| `api_key_env` | `http` only: name of the env var that holds the API key. |
| `stream_options` | `http` only: set `false` to omit `stream_options`. |
| `env` | Extra environment variables for the process. |

Use a provider as `engine` in `agent.toml`, with `/engine <id>` in Feishu, or with `namo run <id>` and `namo chat --engine <id>`.

- A provider that only overrides `model` on a built-in engine keeps that engine's protocol. Use `extends` to create an alias such as `claude-fast`.
- A provider with `command` or `args` but no `protocol` or `extends` runs as a generic `oneshot` command, even if its name matches a built-in engine.
- **HTTP providers** support SSE streaming and plain JSON. `namo doctor` checks the configuration without sending a model request. `namo spawn` needs a terminal command, so it does not accept HTTP providers.
- By default Namo sends `stream: true` and `stream_options.include_usage: true`. If the gateway returns HTTP 400 or 422 and the error names `stream_options` or `include_usage`, Namo retries once without `stream_options`. Set `stream_options = false` to skip the failed first attempt. Aliases inherit this setting through `extends`.

## Secrets and environment {#env}

Store API keys per agent instead of in your shell profile. Values are encrypted with ChaCha20-Poly1305 unless you pass `--plain`. The store lives in `~/.namo/instances/<id>/env.json`, and the key in `~/.namo/master.key` (mode `600`).

```bash
namo env set ANTHROPIC_API_KEY=... --dir ~/namo-agents/mimi
namo env list --dir ~/namo-agents/mimi          # encrypted values are never printed
namo env unset ANTHROPIC_API_KEY --dir ~/namo-agents/mimi
```

| Variable | Description |
|---|---|
| `NAMO_HOME` | Global state directory. Default `~/.namo`. |
| `NAMO_AGENT_DIR` | Agent directory used when `--dir` is omitted. |
