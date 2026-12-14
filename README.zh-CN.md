<p align="center">
  <img src="assets/namo-logo.png" alt="Namo" width="96" />
</p>

# Namo v2.0

[English](README.md)

极简 **Rust 单二进制** 本地 AI 助手运行时、开放式多引擎编排底座与自适应飞书/Lark 守护进程。

> 原 TypeScript + Web UI 版本（`v0.10.0`）已完整归档在 Tag [`v0.10.0`](https://github.com/dofy/namo/releases/tag/v0.10.0) 与 `legacy-v0.10` 分支。

---

## 核心特性

- **纯 CLI + 配置文件（彻底去除 Web UI）**：一个目录（`agent.toml` + `agent.md` + `memory/`）就是一个 Agent，修改配置与人格自动热重载，不断线、不重启。
- **开放式多引擎接入**：
  - 内置 **`agy`**（Antigravity）、**`claude`**（Claude Code `stream-json`）、**`codex`**（`codex exec --json`）一等流式驱动。
  - 支持通用 **`pty`** / **`oneshot`** 终端 Agent（`opencode`、`gemini` 或任意本机 CLI），以及通过 `~/.namo/providers.toml` 声明式扩展的 OpenAI 兼容 **`http`** 模型。
  - 默认直接复用你本机原生环境、账号与 Skills，不再强加死板的隔离沙盒。
- **自适应 Light/Dark 飞书 CardKit 2.0 卡片**：
  - **绝不写死黑色背景**：默认 `theme = "auto"`，基于飞书 Card 2.0 原生自适应卡片表面与双色 `{ light_mode, dark_mode }` 语义 Token，自动跟随飞书浅色 / 深色模式切换。
  - 丰富 `[feishu.card]` 可配置项：`mode`（`streaming` / `patch` / `plain`）、`theme`（`auto` / `light` / `dark`）、`accent`、`header_style`（`banner` / `compact` / `minimal` / `none`）、`width_mode`、思考/步骤折叠、统计耗时与自定义双色 `[feishu.card.colors]`、动态头像等。
- **单进程全功能守护**：`namo up` 单个 ~7.4 MB 原生进程跑完纯 Rust 飞书长连接（`pbbp2` protobuf）、CardKit 流式渲染、附件自动下载、配置热重载、Unix IPC 以及 SQLite 持久化 `wait` / `cron` 触发器。
- **多 Agent 并行编排**：支持 `namo run <engine>` 单次跨引擎调度，以及 `namo spawn --worktree` 配合 `ls` / `attach` / `steer` / `diff` / `pr` / `rm` 在独立 Git worktree + 后台 PTY 中并行开发。

---

## 安装编译

需 Rust 1.85+（`cargo`）。

```bash
git clone git@github.com:dofy/namo.git && cd namo
cargo build --release
mkdir -p ~/.local/bin
ln -sf "$PWD/target/release/namo" ~/.local/bin/namo
namo version
```

---

## 快速开始

### 1. 准备飞书 / Lark 自建应用

在飞书开放平台（或 Lark 开发者后台）：
1. 应用能力：开启 **机器人**。
2. 事件与回调：订阅方式选 **使用长连接接收事件（WebSocket）**，并订阅 `im.message.receive_v1`。
3. 权限管理：开通 `im:message`、`im:message:send_as_bot`、`im:message:readonly`、`im:message.p2p_msg:readonly`、`im:message.group_at_msg:readonly`、`im:chat:readonly`、`im:resource`、`cardkit:card:read`、`cardkit:card:write`、`application:application.bot:readonly`。
4. 发布应用版本，并将凭据写入 `~/.namo/feishu-creds.json`（`chmod 600`）：

```json
{
  "app_id": "cli_xxxxxxxxxxxx",
  "app_secret": "xxxxxxxxxxxxxxxxxxxxxxxx"
}
```

### 2. 初始化并配置 Agent 目录

```bash
namo init ~/namo-agents/mimi --name "🍯 MiMi" --engine agy
```

编辑 `~/namo-agents/mimi/agent.toml`（完整示例见 [examples/agent.toml](examples/agent.toml)）填入你的 `allow_users` 白名单和 `[feishu.card]` 样式，编辑 `agent.md`（参考 [examples/agent.md](examples/agent.md)）定义人格与规范。

### 3. 加密环境变量与一键体检

```bash
# 使用 ChaCha20-Poly1305 加密存储密钥（主密钥 ~/.namo/master.key 权限 0600）
namo env set ANTHROPIC_API_KEY=... --dir ~/namo-agents/mimi
namo env set ANTHROPIC_BASE_URL=https://... --plain --dir ~/namo-agents/mimi

# 自检引擎、本机 CLI 工具、飞书凭据与数据库
namo doctor --dir ~/namo-agents/mimi

# 预览自适应 Light/Dark Card 2.0 JSON（加 --send --chat oc_xxx 可直发飞书测试）
namo card preview --dir ~/namo-agents/mimi
```

### 4. 前台运行或一键注册系统后台服务

```bash
# 前台运行
namo up --dir ~/namo-agents/mimi

# 注册为 macOS launchd 或 Linux systemd --user 后台服务（自动探测稳定 PATH）
namo service install --dir ~/namo-agents/mimi --allow-user ou_xxxxxxxx
namo service status --dir ~/namo-agents/mimi
namo service logs --dir ~/namo-agents/mimi
```

---

## 自适应飞书卡片配置（`[feishu.card]`）

```toml
[feishu.card]
mode = "streaming"              # streaming（CardKit 2.0 流式）| patch | plain
theme = "auto"                  # auto（跟随飞书浅色/深色自适应）| light | dark
accent = "orange"               # blue | indigo | purple | violet | turquoise | green | orange | yellow | red | carmine | grey | wathet
header_style = "compact"        # banner | compact | minimal | none
width_mode = "default"          # default（≤600px）| compact（400px）| fill（撑满）
show_thinking = true
show_tool_steps = true
collapse_steps = true
max_steps_preview = 8
show_stats = true
show_engine_badge = true
streaming_interval_ms = 350

# 可选：自定义浅色/深色双态 RGBA 配色
# [feishu.card.colors]
# accent_light  = "rgba(234, 118, 12, 1)"
# accent_dark   = "rgba(255, 168, 52, 1)"
# surface_light = "rgba(31, 35, 41, 0.04)"
# surface_dark  = "rgba(255, 255, 255, 0.06)"
```

用当前 Bot 自身凭据一键上传头像/动图并获取 `img_key`：
```bash
namo card upload-image ./assets/avatar_working.gif --dir ~/namo-agents/mimi
```

---

## 开放式引擎扩展（`~/.namo/providers.toml`）

无需改源码即可扩展或接入任意 CLI、PTY 或 OpenAI 兼容 HTTP 模型（完整示例见 [examples/providers.toml](examples/providers.toml)）：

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

## CLI 命令速查

| 命令 | 用途 |
| :--- | :--- |
| `namo init <dir>` | 初始化 Agent 目录（`agent.toml`、`agent.md`、`memory/`、`assets/`） |
| `namo up [--dir] [--allow-user]` | 启动单进程守护（飞书 WS + CardKit 流式卡片 + 触发器 + 热重载） |
| `namo chat [--dir] [--engine] [prompt]` | 终端交互对话或单次提问（复用 Agent 配置与记忆） |
| `namo run <engine> -- <prompt>` | 单次调用任意内置或自定义引擎 |
| `namo ask "<prompt>" [--chat]` | 通过 Unix IPC 向运行中的 `namo up` 注入异步任务 |
| `namo send "<text>" [--chat\|--open-id] [--card]` | 0-token 推送通知或自适应卡片到飞书 |
| `namo card preview [--send] \| upload-image <file>` | 预览/发送自适应卡片 JSON 或上传动图资源 |
| `namo env set\|list\|unset` | 管理实例级加密 / 明文环境变量 |
| `namo wait timer\|gh-ci\|gh-run\|http\|file\|list\|cancel` | 持久化一次性异步触发器（SQLite） |
| `namo cron add\|list\|pause\|resume\|rm` | 5 字段周期定时任务（支持 `@morning`、`@weekdays`、`@hourly`、`@daily`） |
| `namo inbox [--release <id>]` | 查看或放行非白名单发送者的隔离消息 |
| `namo recall [query]` / `namo memory lint` | 检索 Markdown 记忆与历史消息；体检记忆断链与体积 |
| `namo spawn` / `ls` / `attach` / `steer` / `diff` / `pr` / `rm` | Git worktree + 后台 PTY 多 Agent 并行开发编排 |
| `namo doctor [--json]` | 一键体检本机引擎、工具、飞书连通性、数据库与守护状态 |
| `namo service install\|status\|restart\|uninstall\|logs` | 管理 macOS `launchd` / Linux `systemd --user` 常驻服务 |

### 飞书会话内斜杠指令
- `/status` — 查看当前引擎、轮数、卡片主题与工作目录
- `/engine <name>` — 切换当前会话引擎（`agy`、`claude`、`codex` 或自定义 provider）
- `/model <name|default>` — 覆盖当前会话模型
- `/reset`（或 `/new`）— 重置当前会话上下文

---

## License

MIT
