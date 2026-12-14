# Namo v2.0

极简 **Rust 单二进制** 本地 AI 助手运行时、开放式多引擎编排底座与自适应飞书/Lark 守护进程。

> 原 TypeScript + Web UI 版本（`v0.10.0`）已完整归档在 `legacy-v0.10` 分支。

## 核心特性

- **零 Web UI，纯配置文件 + CLI**：一个目录（`agent.toml` + `agent.md` + `memory/`）就是一个 Agent，改配置自动热重载。
- **开放式多引擎接入**：内置 `agy`、`claude`、`codex` 流式驱动，同时支持通过 `~/.namo/providers.toml` 声明式接入任意 `pty` / `oneshot` CLI 或 OpenAI 兼容 HTTP 模型，直接复用本机原生工具与 Skills。
- **自适应 Light/Dark 飞书 CardKit 2.0 卡片**：彻底告别硬编码黑底！基于飞书 2.0 原生自适应卡片表面与 `{ light_mode, dark_mode }` 双色语义 Token，支持丰富 `[feishu.card]` 配置项（`mode`、`theme`、`accent`、`header_style`、`width_mode`、思考/步骤折叠、自定义配色、可选动态头像）。
- **单进程全功能守护**：`namo up` 单进程跑完纯 Rust 飞书长连接（protobuf）、CardKit 流式渲染、附件自动下载、配置热重载、Unix IPC 与持久化 `wait`/`cron` 触发器。
- **多 Agent 并行调度**：支持 `namo run <engine>` 单次调用，以及 `namo spawn --worktree` + `ls` / `attach` / `steer` / `diff` / `pr` / `rm` 隔离分支并行开发。

## 快速开始

```bash
# 1. 编译单二进制
cargo build --release
cp target/release/namo ~/.local/bin/namo

# 2. 初始化 Agent 目录
namo init ~/namo-agents/mimi --name "🍯 MiMi" --engine agy

# 3. 加密写入环境变量（ChaCha20-Poly1305）
namo env set ANTHROPIC_API_KEY=... --dir ~/namo-agents/mimi

# 4. 一键体检
namo doctor --dir ~/namo-agents/mimi

# 5. 预览自适应卡片 JSON（或加 --send 发到飞书预览）
namo card preview --dir ~/namo-agents/mimi

# 6. 前台启动或一键安装为 macOS launchd / Linux systemd 后台服务
namo up --dir ~/namo-agents/mimi
namo service install --dir ~/namo-agents/mimi --allow-user ou_xxx
```

完整配置说明见 [examples/agent.toml](examples/agent.toml) 与 [examples/providers.toml](examples/providers.toml)。
