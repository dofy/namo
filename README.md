# Namo v2.0

Ultra-lean **single-binary Rust** local AI personal assistant runtime, open multi-engine harness, and adaptive Feishu/Lark daemon.

> Legacy TypeScript + Web UI (`v0.10.0`) is preserved on branch `legacy-v0.10`.

## Why v2.0

- **Zero UI bloat, 100% config + CLI**: A directory (`agent.toml` + `agent.md` + `memory/`) is an agent. Edit and save to hot-reload live.
- **Open multi-engine harness**: First-class streaming support for `agy`, `claude`, and `codex`, plus generic `pty` / `oneshot` / `http` providers declaratively extended via `~/.namo/providers.toml`. Respects your native local environment and skills.
- **Adaptive Light/Dark Feishu CardKit 2.0**: Never hardcodes black card backgrounds. Uses Feishu Card 2.0's native adaptive surface and dual-mode `{ light_mode, dark_mode }` color tokens, with rich `[feishu.card]` options (`mode`, `theme`, `accent`, `header_style`, `width_mode`, `show_thinking`, `show_tool_steps`, `collapse_steps`, custom `colors`, and optional animated avatars).
- **Single-process daemon**: `namo up` runs Feishu WebSocket (pure Rust protobuf), CardKit streaming, hot-reload, Unix IPC, and durable `wait`/`cron` triggers in one lightweight native process.
- **Multi-agent orchestration**: `namo run <engine>` for quick cross-engine calls, and `namo spawn --engine <e> --worktree --branch <b> --prompt "..."` (`ls`, `attach`, `steer`, `diff`, `pr`, `rm`) for parallel isolated Git worktree + detached PTY development.

## Quick Start

```bash
# 1. Build release binary
cargo build --release
cp target/release/namo ~/.local/bin/namo

# 2. Initialize an agent bundle
namo init ~/namo-agents/mimi --name "🍯 MiMi" --engine agy

# 3. Store secrets securely (ChaCha20-Poly1305 encrypted)
namo env set ANTHROPIC_API_KEY=... --dir ~/namo-agents/mimi

# 4. Self-check engines, credentials, and config
namo doctor --dir ~/namo-agents/mimi

# 5. Preview adaptive Card 2.0 JSON (or send a live test card)
namo card preview --dir ~/namo-agents/mimi

# 6. Run foreground or install as macOS launchd / Linux systemd service
namo up --dir ~/namo-agents/mimi
namo service install --dir ~/namo-agents/mimi --allow-user ou_xxx
```

See [examples/agent.toml](examples/agent.toml) and [examples/providers.toml](examples/providers.toml) for full configuration options.
