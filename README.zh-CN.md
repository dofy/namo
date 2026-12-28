<p align="center">
  <img src="assets/namo-logo.png" alt="Namo" width="96" />
</p>

<h1 align="center">Namo</h1>

<p align="center">
  Rust 单二进制运行时，把飞书/Lark 机器人变成你的本地 AI 助手。<br/>
  自带本地引擎、人格设定、Markdown 记忆与自适应 CardKit 2.0 卡片。
</p>

<p align="center">
  <a href="https://github.com/dofy/namo/releases/latest"><img src="https://img.shields.io/github/v/release/dofy/namo?color=f5832a" alt="Release" /></a>
  <a href="LICENSE"><img src="https://img.shields.io/github/license/dofy/namo?color=blue" alt="License: MIT" /></a>
  <img src="https://img.shields.io/badge/platform-macOS%20%7C%20Linux-lightgrey" alt="Platform: macOS | Linux" />
  <img src="https://img.shields.io/badge/rust-1.85%2B-orange" alt="Rust 1.85+" />
</p>

<p align="center">
  <a href="https://namo.phpz.org/zh/">官网</a> · <a href="README.md">English</a> · 中文
</p>

![Namo 飞书 CardKit 2.0 卡片状态](assets/feishu-cards-preview.zh-CN.png)

## 目录

- [核心特性](#核心特性)
- [安装](#安装)
- [快速开始](#快速开始)
- [配置](#配置)
- [飞书聊天指令](#飞书聊天指令)
- [CLI 参考](#cli-参考)
- [架构](#架构)
- [开发](#开发)

## 核心特性

- **一个目录就是一个 Agent。** `agent.toml`、`agent.md` 和 `memory/` 定义全部行为。保存文件即热重载，飞书连接不断开。没有 Web UI。
- **自带引擎。** 内置 `agy`、`claude`、`codex` 流式驱动。在 `~/.namo/providers.toml` 里可以接入任意 PTY 或单次 CLI（`opencode`、`gemini` 等）以及 OpenAI 兼容 HTTP 接口。
- **自适应飞书卡片。** CardKit 2.0 流式卡片跟随飞书浅色/深色模式，按内容自动调整宽度，把 Markdown 表格转成原生表格，支持按状态切换 PNG/GIF 头像。
- **单进程。** `namo up` 在一个约 7.4 MB 的二进制里跑完纯 Rust 飞书长连接（`pbbp2`）、卡片流式渲染、附件下载、Unix IPC、热重载和持久化 `wait` / `cron` 触发器。
- **并行编码 Agent。** `namo run` 单次调用任意引擎；`namo spawn --worktree` 在隔离的 Git worktree 里启动后台编码会话。

## 安装

**Homebrew（macOS / Linux，推荐）**

```bash
brew install dofy/tap/namo
brew upgrade namo        # 后续升级
```

**预编译二进制**：从 [GitHub Releases](https://github.com/dofy/namo/releases) 下载对应平台的压缩包（`aarch64-apple-darwin`、`x86_64-apple-darwin`、`x86_64-unknown-linux-gnu`、`aarch64-unknown-linux-gnu`），用 `SHA256SUMS.txt` 校验后把 `namo` 放进 `PATH`。

**从源码编译**（Rust 1.85+）：

```bash
git clone git@github.com:dofy/namo.git && cd namo
cargo build --release
mkdir -p ~/.local/bin && ln -sf "$PWD/target/release/namo" ~/.local/bin/namo
```

## 快速开始

### 1. 创建飞书 / Lark 应用

1. 在飞书开放平台（或 Lark 开发者后台）开启 **机器人** 能力。
2. 在 **事件与回调** 中选择 **使用长连接接收事件（WebSocket）**，订阅 `im.message.receive_v1`。
3. 开通权限：`im:message`、`im:message:send_as_bot`、`im:message:readonly`、`im:message.p2p_msg:readonly`、`im:message.group_at_msg:readonly`、`im:chat:readonly`、`im:resource`、`cardkit:card:read`、`cardkit:card:write`、`application:application.bot:readonly`。
4. 发布应用版本。把凭据保存到 `~/.namo/feishu-creds.json`，并执行 `chmod 600`：

   ```json
   { "app_id": "cli_xxxxxxxxxxxx", "app_secret": "xxxxxxxxxxxxxxxxxxxxxxxx" }
   ```

### 2. 创建并运行 Agent

```bash
namo init                                        # 引导式初始化：自动检测引擎与飞书机器人
# 非交互方式：
# namo init ~/namo-agents/mimi --name "🍯 MiMi" --engine agy --allow-user ou_xxx --yes

namo env set ANTHROPIC_API_KEY=... --dir ~/namo-agents/mimi
namo doctor --dir ~/namo-agents/mimi             # 检查引擎、飞书授权、数据库
namo up --dir ~/namo-agents/mimi                 # 前台运行
namo service install --dir ~/namo-agents/mimi    # 或安装为 launchd / systemd --user 服务
```

![Namo CLI 欢迎屏与终端对话](assets/cli-preview.png)

> **Agent 目录查找规则。** 省略 `--dir` 时，Namo 依次使用 `$NAMO_AGENT_DIR`、当前目录的 `./agent.toml`、`~/namo-agents/` 下唯一的 Agent。全局状态存放在 `~/.namo`（可用 `NAMO_HOME` 修改）。

## 配置

### Agent 目录

```text
~/namo-agents/mimi/
├── agent.toml   # 引擎、访问控制、飞书与卡片设置（热重载）
├── agent.md     # 人格与规则（热重载）
├── memory/      # Markdown 记忆，按体积预算注入
└── assets/      # 可选 PNG/GIF 头像
```

### `agent.toml`

带完整注释的模板见 [examples/agent.toml](examples/agent.toml)。

```toml
[agent]
id = "mimi"
display_name = "🍯 MiMi"
persona = "agent.md"
engine = "agy"                # agy | claude | codex | opencode | gemini | 任意 provider id
# model = "claude-sonnet-4-5"
# workdir = "~/Works"          # 引擎命令的工作目录（默认为 Agent 目录）
warm_session = true           # stream-json 引擎（agy、claude）保持常驻进程
extra_args = []               # 传给引擎的额外 CLI 参数
concurrency = 4               # 跨会话最大并发轮数
turn_timeout_secs = 600
memory_dir = "memory"

[access]
allow_users = ["ou_xxxxxxxx"] # 应用维度的飞书 open_id
allow_chats = []
allow_all = false
require_mention_in_group = true
quarantine_unknown = true     # 未知发送者的消息存入隔离区，用 `namo inbox` 查看

[feishu]
credentials = "~/.namo/feishu-creds.json"
domain = "feishu"             # feishu（open.feishu.cn）| lark（open.larksuite.com）
coalesce_ms = 1200            # 合并同一发送者的连续消息
download_attachments = true
```

### 卡片选项（`[feishu.card]`）

```toml
[feishu.card]
mode = "streaming"            # streaming（CardKit 2.0）| patch | plain
theme = "auto"                # auto（跟随飞书浅色/深色）| light | dark
accent = "orange"             # blue | indigo | purple | violet | turquoise | green | orange | yellow | red | carmine | grey | wathet
header_style = "compact"      # banner | compact | minimal | none
width_mode = "auto"           # auto | default（<=600px）| compact（400px）| fill
header_template_working = "orange"   # banner 标题栏各状态颜色
header_template_done = "green"
header_template_error = "red"
show_thinking = true
show_tool_steps = true
collapse_steps = true
max_steps_preview = 8
show_stats = true
show_engine_badge = true
streaming_interval_ms = 350
# avatar_working = "img_v3_..."   # 用 `namo card upload-image` 上传（支持透明 PNG/GIF）
# avatar_done = "img_v3_..."
# avatar_stopped = "img_v3_..."   # 未设置 avatar_error 时使用
# avatar_error = "img_v3_..."
# avatar_size = 56                # 基础宽度（24 到 200 像素）
# avatar_width = 112              # 宽图的显式宽度（compact 卡片上限 120px）
# avatar_height = 56              # 显式高度（强制固定裁剪框）
# avatar_scale = "fit"            # fit（不裁剪）| crop
# avatar_position = "left"        # left | right
# footer_note = "Namo v2"

# 可选：浅色/深色配色覆盖。此表须放在所有 [feishu.card] 配置项之后。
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

- **宽度。** `width_mode = "auto"` 对简短的已完成回复用 `compact`，对中等回复和流式开始阶段用 `default`，对表格、宽代码块和长报告用 `fill`。流式过程中出现宽内容时卡片会即时变宽。
- **表格。** 回复完成后，Markdown 表格转为飞书原生 `table` 组件（每张卡片最多 5 个）。2–5 列的表格按内容比例分配列宽，6 列及以上可横向滚动。
- **头像。** `avatar_scale = "fit"` 让方图和 16:9 宽图等比缩放、不裁剪。`avatar_position = "right"` 在窄卡片和移动端也保持标题栏单行。

### Provider（`~/.namo/providers.toml`）

无需改代码即可接入 CLI、PTY Agent 或 OpenAI 兼容 HTTP 模型。示例见 [examples/providers.toml](examples/providers.toml)。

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
# stream_options = false      # 省略用量参数，保留流式输出
```

- 只覆盖内置引擎 `model` 的 provider 沿用内置协议。另起名字时用 `extends` 继承，例如 `claude-fast`。
- 设置了 `command` 或 `args`、但没有 `protocol` 和 `extends` 的 provider 按普通 `oneshot` 命令执行，即使名字与内置引擎相同。
- **HTTP provider** 支持 SSE 流式输出和普通 JSON 响应。用法：`namo run gateway -- "你好"` 或 `namo chat --engine gateway`。`namo doctor` 只检查配置，不发起模型请求。`namo spawn` 需要终端命令，不支持 HTTP provider。
- Namo 默认发送 `stream: true` 和 `stream_options.include_usage: true`。如果网关返回 HTTP 400 或 422，且错误信息指向 `stream_options` 或 `include_usage`，Namo 会去掉 `stream_options` 重试一次。设置 `stream_options = false` 可跳过这次失败的首次请求。别名通过 `extends` 继承此设置。

## 飞书聊天指令

Namo 在消息投递给引擎前处理支持的斜杠指令（零 token）。

| 指令 | 作用 |
|---|---|
| `/status` | 查看引擎、模型及来源、会话轮数、卡片配置和工作目录。 |
| `/engine <name>` | 为当前会话切换引擎（`agy`、`claude`、`codex` 或自定义 provider）。 |
| `/model <name\|default>` | 设置或恢复当前会话的模型。 |
| `/reset`、`/new` | 清空当前会话上下文。 |

模型依次取当前聊天的 `/model` 设置、`[agent].model`、引擎默认值（未提供名称时显示 `unknown`）。如果引擎在会话初始化时报告了实际模型，`/status` 优先显示它；与请求值不同时，两者都会显示。

## CLI 参考

### Agent 会话的机主授权

聊天文本不代表机主指令。识别为 Agent 会话后：

- **仅限机主亲自执行**：`init` 和 `env set|unset` 一律拒绝，即使传入 `--owner-approved` 也不放行。请机主在自己的终端运行。
- **服务操作**：`up` 和 `service install|uninstall|restart` 须先获得机主批准，再传入非空、不含敏感信息的理由，例如 `namo service restart --owner-approved '机主已批准重新构建后重启'`。该参数用于防误操作并留下审计记录，不是安全控制措施。它只记录调用者的授权声明，不核验聊天记录。

当标准输入或标准错误任一不是终端，且存在 Namo（`NAMO_CHAT_ID`）、Cursor、Claude Code 或 Codex 的任一[会话标记](src/cli_guard.rs)时，才视为 Agent 会话。交互终端和无标记的脚本用法不变。其他命令和 Agent 日常工具无需授权，也不写入这项审计。

每次受保护的调用（包括人工调用）都会在 `$NAMO_HOME/logs/<id>.err.log` 和 `$NAMO_HOME/instances/<id>/namo.db` 的 `cli_audit` 表记录放行或拒绝（不是执行结果）、时间、命令、脱敏参数、理由、标记名称、父进程 PID 和名称以及工作目录。全局或无法定位实例的调用写入同一主目录（默认 `~/.namo`）下的 `logs/namo.err.log` 和 `namo.db`。理由中请勿填写凭据。

### Agent 与守护进程

```bash
namo                                    # 欢迎摘要：引擎、Agent、守护进程状态
namo init [<dir>] [--id <id>] [--name "<display_name>"] [--engine <eng>] \
          [--allow-user <ou_xxx>]... [--yes]
namo up [--dir <dir>] [--feishu <creds.json>] [--allow-user <ou_xxx>]...
namo status [--dir <dir>]               # 本机守护进程状态
namo doctor [--dir <dir>] [--json]      # 引擎、CLI 工具、飞书授权、数据库、守护进程
namo version
```

### 对话与消息

```bash
# 终端对话：实时思考、工具步骤、代码高亮、历史记录（/help /status /reset /quit）
namo chat [--dir <dir>] [--engine <eng>] [--model <model>] ["<单次提问>"]

# 单次调用任意引擎，无需 Agent 目录
namo run <engine> [--model <model>] [--dir <workdir>] [--instance <env-id>] -- "<prompt>"

# 通过 Unix IPC 向运行中的守护进程投递任务
namo ask "<prompt>" [--chat <oc_xxx>] [--dir <dir>]

# 直接向飞书发送零 token 通知、图片或卡片
namo send ["<markdown>"] [--image <path|img_key>] [--reply-to <om_xxx> | --chat <oc_xxx> | --open-id <ou_xxx>] [--card] [--dir <dir>]
```

### 卡片、密钥与隔离区

```bash
namo card preview [--phase working|done|error] [--dir <dir>] [--send --chat <oc_xxx> | --send --open-id <ou_xxx>]
namo card upload-image <path/to/image.gif> [--dir <dir>]       # 输出 img_v3_...

namo env set KEY=VALUE [--plain] [--instance <id>] [--dir <dir>]   # 默认 ChaCha20-Poly1305 加密，--plain 明文
namo env list [--json] [--instance <id>] [--dir <dir>]
namo env unset KEY [--instance <id>] [--dir <dir>]

namo inbox [--all] [--release <id>] [--dir <dir>]              # 未知发送者的消息
```

### 触发器（`wait` 与 `cron`）

触发器存储在 SQLite 中，由 `namo up` 轮询执行。

```bash
namo wait timer  --in 15m --prompt "检查部署状态" [--chat <oc_xxx>]          # 或 --at <RFC3339>
namo wait gh-ci  --repo owner/repo --pr 42 --prompt "总结 CI 结果"
namo wait gh-run --repo owner/repo --run-id 12345 --prompt "汇报 workflow 状态"
namo wait http   --url https://api.example.com/health --expect-status 200 [--contains "ok"] --prompt "服务已恢复"
namo wait file   --path /tmp/build.done --prompt "构建产物已就绪"
namo wait list [--all]
namo wait cancel <wait-id>

# 本地时区 5 段 cron；别名：@morning @weekdays @hourly @daily @weekly
namo cron add "@morning" --prompt "发送每日站会摘要" [--chat <oc_xxx>]
namo cron add "*/30 * * * *" --prompt "检查服务器健康"
namo cron list
namo cron pause <cron-id> | resume <cron-id> | rm <cron-id>
```

### 记忆

```bash
namo recall ["<关键词>"] [--sender <ou_xxx>] [--since <RFC3339>] [--limit 20] [--dir <dir>]
namo memory lint [--json] [--dir <dir>]       # 文件数、体积预算、失效链接
```

### Worktree 与 PTY 会话

```bash
namo spawn --engine <codex|claude|agy|...> [--worktree] [--branch <name>] [--repo <dir>] --prompt "<任务>"
namo ls [--json]                              # 运行中的会话排在前面
namo attach <id>                              # 实时查看输出（Ctrl+C 退出）
namo steer <id> "<指令>"                       # 向会话 PTY 输入
namo diff <id> [--file <path>]
namo pr <id> [--title "<标题>"] [--draft]      # 推送分支并用 `gh` 创建 PR
namo rm <id> [--worktree]
```

`--worktree` 会遵循 `.worktreeinclude`。

### 系统服务

```bash
namo service install   [--dir <dir>] [--allow-user <ou_xxx>]...   # macOS launchd / Linux systemd --user
namo service status    [--dir <dir>]
namo service restart   [--dir <dir>]
namo service logs      [--dir <dir>] [-n 40]
namo service uninstall [--dir <dir>]
```

## 架构

消息流程：从飞书长连接，经过访问控制、路由和上下文组装，到流式卡片：

![飞书 ⇄ Namo ⇄ Agent 消息流程](assets/architecture-flow.zh-CN.png)

| 模块 | 职责 |
|---|---|
| `src/feishu/` | 飞书长连接（`pbbp2`）、IM 与 CardKit API、自适应卡片、渠道运行时 |
| `src/engine/` | 引擎驱动：stream-json（`agy`、`claude`）、`codex`、PTY / 单次命令、HTTP |
| `src/daemon.rs` | `namo up`：单进程守护进程、热重载、IPC |
| `src/triggers.rs` | `wait` 与 `cron` 轮询 |
| `src/spawn.rs` | Worktree 与 PTY 会话 |

## 开发

```bash
cargo test --all-targets
cargo clippy --all-targets
cargo build --release        # target/release/namo
```

TypeScript + Web UI 版本（`v0.10.0`）已归档在 tag [`v0.10.0`](https://github.com/dofy/namo/releases/tag/v0.10.0) 与 `legacy-v0.10` 分支。

## License

[MIT](LICENSE)
