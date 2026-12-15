<p align="center">
  <img src="assets/namo-logo.png" alt="Namo" width="96" />
</p>

# Namo v2.0

[English](README.md)

极简 **Rust 单二进制** 本地 AI 助手运行时、开放式多引擎编排底座与自适应飞书/Lark 守护进程。

> 原 TypeScript + Web UI 版本（`v0.10.0`）已完整归档在 Tag [`v0.10.0`](https://github.com/dofy/namo/releases/tag/v0.10.0) 与 `legacy-v0.10` 分支。

---

## 核心特性

- **纯 CLI + 配置文件（零 Web UI）**：一个目录（`agent.toml` + `agent.md` + `memory/`）就是一个 Agent，改完保存自动热重载，不断线、不重启。
- **开放式多引擎底座**：内置 `agy`、`claude`、`codex` 流式驱动，同时通过 `~/.namo/providers.toml` 支持任意 `pty` / `oneshot` CLI（`opencode`、`gemini` 或任何命令）以及 OpenAI 兼容 `http` 模型。直接复用你本机原生环境与 Skills。
- **自适应 Light/Dark 飞书 CardKit 2.0**：默认 `theme = "auto"`，采用飞书 Card 2.0 原生表面与 `{ light_mode, dark_mode }` 双态语义 Token，自动跟随飞书浅色/深色模式，提供完整 `[feishu.card]` 自定义项。
- **单进程全功能守护**：`namo up` 单个 ~7.4 MB 原生进程跑完纯 Rust 飞书长连接（`pbbp2` protobuf）、CardKit 流式渲染、附件自动下载、Unix IPC、配置热重载以及 SQLite 持久化 `wait` / `cron` 触发器。
- **多 Agent 并行编排**：`namo run` 随时单次跨引擎调用；`namo spawn --worktree` 隔离分支 + 后台 PTY 并行开发。

---

## 架构与消息通讯流程

![飞书 ⇄ Namo ⇄ Agent 通讯链路与内部业务决策全景图](assets/architecture-flow.zh-CN.png)

## 飞书卡片预览

自适应浅色/深色 CardKit 2.0 卡片：支持按状态切换透明 PNG/GIF 头像（处理中 / 已完成 / 出错）、实时思考摘要、可折叠执行步骤面板与优雅重启中断提示：

![Namo 飞书卡片典型状态预览](assets/feishu-cards-preview.png)

## 终端交互预览

无参数执行 `namo` 查看本机引擎与守护进程摘要；执行 `namo chat` 进入终端对话，实时展示思考过程、工具执行步骤、代码块语法高亮，并支持方向键光标编辑与历史记录翻查：

![Namo CLI 欢迎屏与终端对话预览](assets/cli-chat-preview.png)

---

## 安装与快速开始

### Homebrew（推荐，macOS / Linux）

```bash
brew install dofy/tap/namo
# 后续升级
brew upgrade namo
```

### 预编译二进制

前往 [GitHub Releases](https://github.com/dofy/namo/releases) 下载对应平台压缩包（`aarch64-apple-darwin`、`x86_64-apple-darwin`、`x86_64-unknown-linux-gnu`、`aarch64-unknown-linux-gnu`），解压后将 `namo` 放入 `PATH`。

### 从源码编译

需 Rust 1.85+。

```bash
git clone git@github.com:dofy/namo.git && cd namo
cargo build --release
mkdir -p ~/.local/bin && ln -sf "$PWD/target/release/namo" ~/.local/bin/namo
```

### 1. 飞书 / Lark 应用配置
1. 飞书开放平台（或 Lark 开发者后台）开启 **机器人** 能力。
2. **事件与回调**：订阅方式选 **使用长连接接收事件（WebSocket）**，订阅 `im.message.receive_v1`。
3. **权限管理**：开通 `im:message`、`im:message:send_as_bot`、`im:message:readonly`、`im:message.p2p_msg:readonly`、`im:message.group_at_msg:readonly`、`im:chat:readonly`、`im:resource`、`cardkit:card:read`、`cardkit:card:write`、`application:application.bot:readonly`。
4. 发布版本并将凭据保存到 `~/.namo/feishu-creds.json`（`chmod 600`）：
   ```json
   { "app_id": "cli_xxxxxxxxxxxx", "app_secret": "xxxxxxxxxxxxxxxxxxxxxxxx" }
   ```

### 2. 初始化、体检与启动

```bash
namo init                                                 # 交互引导（自动探测引擎与飞书凭据）
# 也支持非交互一键初始化：
# namo init ~/namo-agents/mimi --name "🍯 MiMi" --engine agy --allow-user ou_xxx --yes
namo env set ANTHROPIC_API_KEY=... --dir ~/namo-agents/mimi
namo doctor --dir ~/namo-agents/mimi
namo up --dir ~/namo-agents/mimi                          # 前台运行
namo service install --dir ~/namo-agents/mimi             # 注册 macOS launchd / Linux systemd
```

> **`--dir` 自动发现规则**：省略 `--dir` 时依次查找 `$NAMO_AGENT_DIR` → 当前目录 `./agent.toml` → `~/namo-agents/` 下唯一的 Agent 目录。全局状态默认存放在 `~/.namo`（可用 `NAMO_HOME` 覆盖）。

---

## 配置文件说明

### 1. Agent 目录结构
```text
~/namo-agents/mimi/
├── agent.toml   # 引擎、白名单、飞书与卡片样式（支持热重载）
├── agent.md     # 人格、职责与操作红线（支持热重载）
├── memory/      # 纯 Markdown 记忆文件（按体积预算自动注入）
└── assets/      # 可选头像/动图资源
```

### 2. `agent.toml` 与自适应卡片配置
完整模板见 [examples/agent.toml](examples/agent.toml)。

```toml
[agent]
id = "mimi"
display_name = "🍯 MiMi"
persona = "agent.md"
engine = "agy"                # agy | claude | codex | opencode | gemini | 自定义 provider
# model = "kaon/claude-opus-5-5"
# workdir = "~/Works/Seven"
concurrency = 4
turn_timeout_secs = 600
memory_dir = "memory"

[access]
allow_users = ["ou_xxxxxxxx"] # 该飞书应用下本人的 open_id
allow_chats = []
allow_all = false
require_mention_in_group = true
quarantine_unknown = true     # 非白名单消息存入隔离箱（namo inbox）

[feishu]
credentials = "~/.namo/feishu-creds.json"
domain = "feishu"             # feishu（国内）| lark（国际版）
coalesce_ms = 1200
download_attachments = true

[feishu.card]
mode = "streaming"            # streaming（CardKit 2.0 流式）| patch | plain
theme = "auto"                # auto（自动适配飞书浅色/深色）| light | dark
accent = "orange"             # blue|indigo|purple|violet|turquoise|green|orange|yellow|red|carmine|grey|wathet
header_style = "compact"      # banner | compact | minimal | none
width_mode = "default"        # default（≤600px）| compact（400px）| fill（撑满）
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
# avatar_working = "img_v3_..."  # 用 `namo card upload-image` 上传获取（支持透明 PNG/GIF）
# avatar_done = "img_v3_..."
# avatar_error = "img_v3_..."
# avatar_size = 56               # 头像显示尺寸（px，默认 56，范围 24..=128）
# footer_note = "Namo v2"

# 可选：自定义浅色 / 深色双态 RGBA 配色
# [feishu.card.colors]
# accent_light  = "rgba(234, 118, 12, 1)"
# accent_dark   = "rgba(255, 168, 52, 1)"
# surface_light = "rgba(31, 35, 41, 0.04)"
# surface_dark  = "rgba(255, 255, 255, 0.06)"
```

### 3. 开放式引擎注册表（`~/.namo/providers.toml`）
无需改源码即可扩展或接入任意 CLI、PTY 或 OpenAI 兼容 HTTP 模型（示例见 [examples/providers.toml](examples/providers.toml)）：

```toml
[providers.claude-fast]
extends = "claude"
model = "claude-sonnet-4-5"

[providers.opencode]
protocol = "pty"              # stream-json | codex | pty | oneshot | http
command = "opencode"
args = ["run", "{prompt}"]

[providers.gateway]
protocol = "http"
url = "https://example.org/v1/chat/completions"
model = "your-model"
api_key_env = "GATEWAY_API_KEY"
# stream_options = false       # 网关不支持用量参数时可取消注释，仍然保留流式输出
```

同名内置引擎只覆盖 `model` 时会沿用内置协议。另起名称时用 `extends` 继承，例如上面的 `claude-fast`。如果直接指定 `command` 或 `args`，且省略 `protocol` 和 `extends`，即使名称与内置引擎相同，也会按普通 `oneshot` 命令执行。

**HTTP 网关兼容性**

- 替换示例中的地址和模型名后，用 `namo run gateway -- "你好"` 或 `namo chat --engine gateway` 调用。HTTP 引擎支持 SSE 流式输出和普通 JSON 响应。`namo doctor` 只检查地址配置，不发起模型请求。`namo spawn` 需要可在终端中运行的命令。
- 默认请求携带 `stream: true` 和 `stream_options.include_usage: true`。如果网关返回 HTTP 400 或 422，且错误信息指向 `stream_options` 或 `include_usage`，Namo 会去掉 `stream_options`，保留流式输出，重试一次。其他错误及已开始的响应不会触发重试。
- 已知网关不支持该参数，或拒绝请求时未说明参数名，可在对应的 Provider 下设置 `stream_options = false`，从第一次请求起就省略该字段。`extends` 会继承此设置。网关未返回用量时，Namo 不显示 Token 统计。

---

## 命令行全量用法与参数说明

### 守护进程与对话

```bash
# 查看无参数欢迎摘要（探测引擎、Agent 与守护进程状态）
namo

# 交互式初始化 Agent 配置目录（自动探测已装引擎与飞书凭据，加 --yes 跳过交互）
namo init [<dir>] [--id <id>] [--name "<展示名>"] [--engine <引擎>] [--allow-user <ou_xxx>]... [--yes]

# 启动单进程守护（飞书 WS + CardKit 流式卡片 + 触发器 + IPC + 热重载）
namo up [--dir <dir>] [--feishu <creds.json>] [--allow-user <ou_xxx>]...

# 本地终端对话（实时思考/步骤展示、代码高亮、方向键编辑与历史；支持 /help /status /reset /quit）
namo chat [--dir <dir>] [--engine <引擎>] [--model <模型>] ["<单次提问>"]

# 单次跨引擎调用（任意目录直接运行，不依赖 agent.toml）
namo run <引擎> [--model <模型>] [--dir <工作目录>] [--instance <env实例>] -- "<任务>"

# 通过 Unix IPC 向运行中的 `namo up` 注入异步任务
namo ask "<任务>" [--chat <oc_xxx>] [--dir <dir>]

# 0-token 直接推消息到飞书（加 --card 用自适应 Card 2.0 发送）
namo send "<markdown内容>" [--chat <oc_xxx> | --open-id <ou_xxx>] [--card] [--dir <dir>]
```

### 飞书卡片、加密环境变量与隔离箱

```bash
# 打印自适应 Card 2.0 JSON，或加 --send 直接发送指定状态预览卡片到飞书
namo card preview [--phase working|done|error] [--dir <dir>] [--send --chat <oc_xxx> | --send --open-id <ou_xxx>]

# 使用当前 Bot 自身凭据上传头像/动图并输出 img_v3_...
namo card upload-image <图片路径> [--dir <dir>]

# 实例级环境变量（默认 ChaCha20-Poly1305 加密，--plain 明文存储）
namo env set KEY=VALUE [--plain] [--instance <id>] [--dir <dir>]
namo env list [--json] [--instance <id>] [--dir <dir>]
namo env unset KEY [--instance <id>] [--dir <dir>]

# 查看或放行非白名单发送者的隔离消息
namo inbox [--all] [--release <id>] [--dir <dir>]
```

### 持久化触发器（`wait` & `cron`）

写入 SQLite，由运行中的 `namo up` 自动轮询并在条件满足时唤醒 Agent。

```bash
# 一次性异步等待（timer | gh-ci | gh-run | http | file）
namo wait timer  --in 15m --prompt "检查发布状态" [--chat <oc_xxx>]           # 也支持 --at <RFC3339>
namo wait gh-ci  --repo owner/repo --pr 42 --prompt "汇总 CI 检查结果"
namo wait gh-run --repo owner/repo --run-id 12345 --prompt "汇报构建结果"
namo wait http   --url https://api.example.com/health --expect-status 200 [--contains "ok"] --prompt "服务已恢复"
namo wait file   --path /tmp/build.done --prompt "产物已生成"
namo wait list [--all]
namo wait cancel <wait-id>

# 周期 5 字段定时任务（按本机时区触发，内置别名：@morning @weekdays @hourly @daily @weekly）
namo cron add "@morning" --prompt "生成今日日程与任务摘要" [--chat <oc_xxx>]
namo cron add "*/30 * * * *" --prompt "巡检服务状态"
namo cron list
namo cron pause <cron-id> | resume <cron-id> | rm <cron-id>
```

### 记忆检索与体检

```bash
# 检索 Markdown 记忆文件与 SQLite 历史对话
namo recall ["<关键词>"] [--sender <ou_xxx>] [--since <RFC3339>] [--limit 20] [--dir <dir>]

# 体检记忆文件数量、体积预算与相对链接断链
namo memory lint [--json] [--dir <dir>]
```

### 多 Agent 并行编排（Git Worktree + 后台 PTY）

```bash
# 启动后台编程 Agent（加 --worktree 自动隔离分支，支持读取仓库 .worktreeinclude）
namo spawn --engine <codex|claude|agy|...> [--worktree] [--branch <分支名>] [--repo <仓库目录>] --prompt "<任务>"

# 查看、挂载、实时干预、评审与清理后台会话
namo ls [--json]                                  # 列出所有会话（running 置顶）
namo attach <id>                                  # 实时查看 PTY 输出（Ctrl+C 脱离，不杀进程）
namo steer <id> "<补充指令>"                       # 向运行中会话的 PTY 实时注入指令
namo diff <id> [--file <路径>]                    # 查看对应 worktree 的 git diff
namo pr <id> [--title "<标题>"] [--draft]         # 推送分支并通过 gh 创建 PR
namo rm <id> [--worktree]                         # 停止会话并可选清理 worktree
```

### 诊断与系统服务管理

```bash
# 一键体检本机引擎、工具（git/gh/linear/lark-cli）、飞书凭据、DB 与守护状态
namo doctor [--dir <dir>] [--json]

# 管理 macOS launchd / Linux systemd --user 后台服务（自动生成稳定 PATH）
namo service install   [--dir <dir>] [--allow-user <ou_xxx>]...
namo service status    [--dir <dir>]
namo service restart   [--dir <dir>]
namo service logs      [--dir <dir>] [-n 40]
namo service uninstall [--dir <dir>]
```

### 飞书会话内斜杠指令
- `/status` — 查看当前引擎、会话轮数、卡片主题与工作目录
- `/engine <name>` — 切换当前会话引擎（`agy`、`claude`、`codex` 或自定义 provider）
- `/model <name|default>` — 覆盖或恢复当前会话默认模型
- `/reset` 或 `/new` — 重置当前会话上下文

---

## License

MIT
