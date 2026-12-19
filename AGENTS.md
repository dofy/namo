# Namo v2.0 — Agent Instructions

Namo v2.0 is a **single-binary Rust** local AI assistant runtime, open multi-engine harness, and adaptive Feishu/Lark daemon. Legacy TypeScript/Web-UI v0.10 is archived on tag `v0.10.0` and branch `legacy-v0.10`.

## Build & Test

```bash
cargo test --all-targets
cargo build --release
# Binary output: target/release/namo
```

## Architecture

- `src/config.rs` — Declarative agent bundle (`agent.toml`, `agent.md`, `memory/`), `~/.namo/providers.toml`, Feishu credentials, and adaptive `[feishu.card]` schema.
- `src/secrets.rs` — ChaCha20-Poly1305 AEAD encrypted per-instance env store (`~/.namo/instances/<id>/env.json` + mode `0600` `~/.namo/master.key`).
- `src/db.rs` — Bundled SQLite (WAL mode): `messages`, `sessions`, `waits`, `crons`, `quarantine`, `spawns`.
- `src/engine/` — Open multi-engine harness:
  - `stream_json.rs`: `agy` & `claude` stream-json NDJSON drivers
  - `codex.rs`: `codex exec --json` driver
  - `pty_acp.rs`: Generic PTY / oneshot CLI drivers (`opencode`, `gemini`, custom CLIs)
  - `custom.rs`: OpenAI-compatible HTTP provider with SSE and JSON response handling
- `src/feishu/` — Pure-Rust Feishu Long Connection (`ws.rs` protobuf `pbbp2.Frame`), CardKit 2.0 / IM API (`api.rs`), adaptive Light/Dark configurable cards (`card.rs`), and channel runtime (`mod.rs`).
- `src/triggers.rs` — Durable `wait` (timer, gh-ci, gh-run, http, file) and 5-field `cron` poller.
- `src/spawn.rs` — Multi-agent orchestration (`spawn` with Git worktree + detached PTY, `ls`, `attach`, `steer`, `diff`, `pr`, `rm`).
- `src/daemon.rs` — Single-process `namo up` with `notify` hot-reload, Unix domain socket IPC, and live mode switching (`native` ↔ `orca-hub` ↔ `orca`).
- `src/orca.rs` — Isolated Orca local Unix socket RPC client (`orca-runtime.json`), attach-first runtime discovery, fallback `orca serve`/`orca open` lifecycle, and `mode = "orca"` 1:1 Feishu handoff/disconnect.
- `src/orca_hub.rs` — Isolated Orca Hub router (`mode = "orca-hub"`): Namo-owned Feishu WS + CardKit 2.0 streaming cards with zero-token `/projects`, `/sessions`, `/bots`, `/use`, `/bot`, `/new`, `/history` commands routed directly to Orca sessions/bots over local RPC.
- `src/service.rs` — macOS `launchd` and Linux `systemd --user` lifecycle management with auto-detected stable `PATH`.
- `src/doctor.rs` — Full environment, engine, credential, DB, and daemon diagnostics.

## Invariants

- Never print secrets (`app_secret`, `tenant_access_token`, encrypted env values) in logs or CLI output.
- Feishu cards must NEVER hardcode dark/black backgrounds: default `theme = "auto"` uses dual-mode `config.style.color` (`light_mode` / `dark_mode`) and Feishu's native adaptive card surface.
- Keep `agent.toml` and `agent.md` hot-reloadable without restarting WebSocket connections.
