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
- **自适应 Light/Dark 飞书 CardKit 2.0**：默认 `theme = "auto"` 自动跟随飞书浅色/深色模式，支持按内容特征自适应卡片宽度（`width_mode = "auto"`）、Markdown 表格自动转原生自适应列宽 `table` 组件，以及完整的 `[feishu.card]` 头像布局与双态配色自定义。
- **单进程全功能守护**：`namo up` 单个 ~7.4 MB 原生进程跑完纯 Rust 飞书长连接（`pbbp2` protobuf）、CardKit 流式渲染、附件自动下载、Unix IPC、配置热重载以及 SQLite 持久化 `wait` / `cron` 触发器。
- **多 Agent 并行编排**：`namo run` 随时单次跨引擎调用；`namo spawn --worktree` 隔离分支 + 后台 PTY 并行开发。

---

## 架构与消息通讯流程

![飞书 ⇄ Namo ⇄ Agent 通讯链路与内部业务决策全景图](assets/architecture-flow.zh-CN.png)

## 飞书卡片预览

自适应浅色/深色 CardKit 2.0 卡片：支持按状态切换透明 PNG/GIF 头像（左右位置可调、支持方图与 16:9 横图等比缩放不裁剪）、按内容自适应卡片与原生表格列宽、实时思考摘要、可折叠执行步骤面板与优雅重启中断提示：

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
mode = "native"               # native（默认：Namo 原生卡片/记忆/多引擎）| orca（接入点模式：复用飞书凭据并完全交由 Orca 接管）
persona = "agent.md"
engine = "agy"                # agy | claude | codex | opencode | gemini | 自定义 provider
# model = "kaon/claude-opus-5-5"
# workdir = "~/Works/Seven"
# extra_args = []             # 透传给底层引擎的额外 CLI 参数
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
width_mode = "auto"           # auto（按内容自适应）| default（≤600px，未配时默认）| compact（400px）| fill（撑满）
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
# avatar_stopped = "img_v3_..."  # 未配置 avatar_error 时的回退头像
# avatar_error = "img_v3_..."
# avatar_size = 56               # 基础宽度（px，默认 56，范围 24..=200）
# avatar_width = 112             # 可选：宽图/16:9 显式宽度（compact 窄卡片自动上限收敛到 120px）
# avatar_height = 56             # 可选：显式高度（设置后自动按固定 WxH 使用 crop_center 裁剪）
# avatar_scale = "fit"           # fit（默认：fit_horizontal 等比缩放不裁剪）| crop（固定尺寸居中裁剪）
# avatar_position = "left"       # left（默认）| right（窄卡片/移动端保持同行不折行）
# footer_note = "Namo v2"

# 可选：自定义浅色 / 深色双态 RGBA 配色（需放在 `[feishu.card]` 所有字段之后）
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

**卡片宽度自适应与原生表格**

- `width_mode = "auto"` 会根据内容特征自动选择宽度：简短已完成回复用 `compact`（400px），中等回复与流式初始用 `default`（≤600px），检测到 Markdown 表格、宽/多行代码块或长回复时自动切为 `fill` 全宽（流式过程中出现宽内容也会即时扩宽）。
- 回复完成后，Markdown 表格会自动转换为飞书原生 Card 2.0 `table` 组件（单卡最多 5 个）：2–5 列表格按各列实际视觉宽度动态分配百分比列宽（`row_height: "auto"` 自动换行、保留 `lark_md` 与对齐方式），6 列及以上自动切 `width: "auto"` 支持横滑。
- `avatar_scale = "fit"`（默认）通过固定列宽 + `fit_horizontal` 实现等比缩放不裁剪，无论是 1:1 头像还是 16:9 宽幅动图都清晰完整；配合 `avatar_position = "right"` 在 400px 窄卡与移动端下也能保持单行整齐排布。

**Orca 接入模式（`mode = "orca-hub"` & `mode = "orca"`）**

Namo 提供两种与 Orca（`orca.dev`）协同的独立运行模式，与原生 `native` 模式完全隔离，且随时可在飞书内通过 `/mode` 或 CLI `namo mode` 热切换：

1. **`mode = "orca-hub"`（推荐：单飞书入口管全局 Orca 控制台）**
   - Namo 保持持有飞书长连接与 CardKit 2.0 自适应流式卡片，直接通过 Orca 本地 Unix Socket RPC（`orca-runtime.json`）操控所有项目、工作区会话与多个 Orca Bot，免配对且指令零 token 消耗：
   - `/projects`（`/p`）查看项目与工作区 · `/sessions [关键词]`（`/s`）查看可对话会话 · `/bots`（`/b`）查看所有 Bot
   - `/use <编号|session_id>` 切换任意项目会话 · `/bot <名称|编号>` 直连任意 Orca Bot · `/new <项目> [agent]` 新建 chat 会话 · `/history [条数]` 查看上下文
   - **同时支持自然语言零 token 切换与浏览**：例如直接说「有哪些项目」「看看会话」「有哪些 bot」「切到 PM」「切到第五个会话」「找 Engineer 聊」「切到 PM，帮我看下进度」（一句切换并立即发问），以及「切到 orca-hub」「切回原生模式」「退出 orca」。
   - 绑定目标后直接发消息即以 Namo 流式卡片实时对话，并与桌面端 `Orca.app` 双向同步。
2. **`mode = "orca"`（1:1 原生移交）**
   - Namo 完全旁路自身飞书 WS、CardKit、记忆与引擎，直接通过 `bots.lark.connectManual` 把飞书凭据交给 Orca 原生飞书连接器接管（绑定单个 Orca Bot，完整支持 Orca 原生审批/提问按钮卡片与群聊话题）。

```toml
[agent]
id = "mimi"
display_name = "🍯 MiMi"
mode = "orca-hub"                           # "native" | "orca-hub" | "orca"

[feishu]
credentials = "~/.namo/feishu-creds.json"   # 直接复用现有飞书凭据
domain = "feishu"                           # feishu | lark

[orca]
# 始终优先 attach 到已在运行的 Orca（Orca.app 或 orca serve）；两者都没跑时的兜底策略：
# "serve"（默认：拉起无头 orca serve）| "desktop"（拉起 Orca.app）| "none"（仅 attach）
launch = "serve"
disconnect_on_stop = true                   # 退出或热切换模式时自动释放 Orca 的飞书长连接（mode = "orca"）
# bot_id = ""                               # mode = "orca" 可选：绑定指定 Orca Bot ID（或用 `/mode orca <Bot名>`）
# bot_agent = "codex"                       # 可选：`/new` 新建会话或自动建 Bot 时的默认 Orca Agent
# user_data_path = ""                       # 可选：留空则与 Orca.app 共用默认配置目录
# use_orcad = false                         # macOS 无桌面 SSH 环境下可设为 true 走纯 Node orcad
```

- 在飞书中随时发送 `/mode` 查看当前模式与本机 Orca 检测状态，发送 `/mode native`、`/mode orca-hub`、`/mode orca [Bot名]` 实时互切；若切换失败会自动回退到原模式，不会断联。
- 仅在 `mode = "orca"` 首次手动绑定新 `app_id` 时，需要在私聊发送一次 `pair <code>` 完成 Orca 归属确认；`mode = "orca-hub"` 直接沿用 Namo 的 `allow_users`/`allow_chats` 白名单，免配对。

### 3. 开放式引擎注册表（`~/.namo/providers.toml`）
无需改源码即可扩展或接入任意 CLI、PTY 或 OpenAI 兼容 HTTP 模型（示例见 [examples/providers.toml](examples/providers.toml)）：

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

# 0-token 直接推消息或图片到飞书（加 --card 用自适应 Card 2.0 发送）
namo send ["<markdown内容>"] [--image <路径|img_key>] [--reply-to <om_xxx> | --chat <oc_xxx> | --open-id <ou_xxx>] [--card] [--dir <dir>]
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
- `/status` — 查看当前模式、引擎、会话轮数、卡片主题与工作目录
- `/mode [native|orca]` — 查看或随时切换运行模式（切往 `orca` 前自动检测本机 Orca 是否可用，未安装则给出提示；失败时自动回退 `native`）
- `/engine <name>` — 切换当前会话引擎（`agy`、`claude`、`codex` 或自定义 provider）
- `/model <name|default>` — 覆盖或恢复当前会话默认模型
- `/reset` 或 `/new` — 重置当前会话上下文

---

## License

MIT
