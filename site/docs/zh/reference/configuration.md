# 配置

Namo 读取两类文件：

- **按 Agent：** Agent 目录中的 `agent.toml`、`agent.md` 和 `memory/`。保存即热重载，飞书连接不断开。
- **全局：** `~/.namo/`（或 `$NAMO_HOME`）存放 `providers.toml`、飞书凭据、加密环境变量和主密钥。

```text
~/namo-agents/mimi/
├── agent.toml   # 模式、引擎、访问控制、飞书、卡片与 Orca 设置
├── agent.md     # 人格与规则（native 模式）
├── memory/      # Markdown 记忆（native 模式）
└── assets/      # 可选 PNG/GIF 头像
```

带完整注释的模板见 [examples/agent.toml](https://github.com/dofy/namo/blob/main/examples/agent.toml)。

## agent.toml

```toml
[agent]
id = "mimi"
display_name = "🍯 MiMi"
mode = "native"               # native（默认）| orca-hub | orca（别名：agent、hub）
persona = "agent.md"
engine = "agy"                # agy | claude | codex | opencode | gemini | 任意 provider id
# model = "claude-sonnet-4-5"
# workdir = "~/Works"          # 引擎命令的工作目录（默认为 Agent 目录）
warm_session = true           # stream-json 引擎（agy、claude）保持常驻进程
extra_args = []               # 传给引擎的额外 CLI 参数
concurrency = 4               # 跨会话最大并发轮数
turn_timeout_secs = 600
memory_dir = "memory"

[access]                      # native 与 orca-hub 模式生效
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

[orca]                        # orca-hub 与 orca 模式使用
launch = "serve"              # 没有运行中的 Orca 时：serve（默认）| desktop | none
# bot_id = ""                 # orca 模式：固定绑定的 Orca Bot（`namo mode orca --bot` 也会写入）
```

### `[agent]`

| 配置项 | 默认值 | 说明 |
|---|---|---|
| `id` | 必填 | Agent ID，用于数据库、IPC socket 和环境变量存储。 |
| `display_name` | `"Namo"` | 飞书卡片上显示的名称。 |
| `mode` | `"native"` | `native`、`orca-hub` 或 `orca`，见[运行模式](/zh/modes/)。 |
| `persona` | `"agent.md"` | 人格文件，相对 Agent 目录。 |
| `engine` | `"agy"` | 内置引擎或 `providers.toml` 中的 provider ID。 |
| `model` | 引擎默认 | 模型覆盖。会话中可用 `/model` 修改。 |
| `workdir` | Agent 目录 | 引擎命令的工作目录，支持 `~`。 |
| `warm_session` | `true` | stream-json 引擎（`agy`、`claude`）保持常驻进程。 |
| `extra_args` | `[]` | 传给引擎的额外 CLI 参数。 |
| `concurrency` | `4` | 跨会话最大并发轮数。 |
| `turn_timeout_secs` | `600` | 单轮最长秒数。 |
| `memory_dir` | `"memory"` | Markdown 记忆目录。Namo 最多注入 24 KB、250 行。 |

### `[access]`

用于 `native` 与 `orca-hub` 模式。`orca` 模式由 Orca 配对代替。

| 配置项 | 默认值 | 说明 |
|---|---|---|
| `allow_users` | `[]` | 允许与机器人对话的飞书 open_id（`ou_…`）。open_id 按应用区分。 |
| `allow_chats` | `[]` | 允许所有成员使用的会话 ID（`oc_…`）。 |
| `allow_all` | `false` | 允许所有人。无人值守的机器人不建议开启。 |
| `require_mention_in_group` | `true` | 群聊中只有 @ 机器人才回复。 |
| `quarantine_unknown` | `true` | 保存未知发送者的消息，用 `namo inbox` 查看。 |

`namo up --allow-user ou_xxx` 可以只为本次运行追加用户，不改文件。

### `[feishu]`

| 配置项 | 默认值 | 说明 |
|---|---|---|
| `credentials` | 必填 | 包含 `app_id` 和 `app_secret` 的 JSON 文件路径，文件权限保持 `600`。 |
| `domain` | `"feishu"` | `feishu`（open.feishu.cn）或 `lark`（open.larksuite.com）。 |
| `coalesce_ms` | `1200` | 在该时间窗口内合并同一发送者的连续消息。 |
| `download_attachments` | `true` | 下载收到的图片和文件，供引擎读取。 |

### `[orca]` {#orca}

`orca-hub` 与 `orca` 模式使用。Namo 总是优先连接已运行的 Orca（`Orca.app` 或 `orca serve`），以下配置决定其他情况下的行为。

| 配置项 | 默认值 | 说明 |
|---|---|---|
| `launch` | `"serve"` | 没有运行中的 Orca 时：`serve` 启动 `orca serve`，`desktop` 打开 `Orca.app`，`none` 直接报错。 |
| `binary` | 自动查找 | `orca` CLI 路径。 |
| `user_data_path` | Orca 默认 | Orca `userData` 目录。省略即与 `Orca.app` 共用配置。 |
| `bot_id` | 无 | `orca` 模式：要绑定的 Orca Bot。未设置时按 `app_id` 匹配，再按 `display_name` 或 `id` 匹配，都没有则自动创建。 |
| `bot_agent` | Orca 默认 | Namo 自动创建 Bot 时使用的 Agent，也是 `orca-hub` 中 `/new` 的默认 Agent。 |
| `use_orcad` | `false` | 使用纯 Node 的 `orcad` 运行时（适合通过 SSH 访问的无界面 macOS）。 |
| `serve_args` | `[]` | Namo 启动 `orca serve` 时追加的参数。 |
| `disconnect_on_stop` | `true` | `orca` 模式：`namo up` 停止或切换模式时断开 Orca 的 Lark 连接。 |
| `poll_interval_secs` | `15` | Orca 运行时与飞书连接的健康检查间隔（秒）。 |

## 卡片（`[feishu.card]`） {#cards}

用于 `native` 与 `orca-hub` 模式。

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
# avatar_size = 56                # 基础宽度 px（24..=200）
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

| 配置项 | 默认值 | 说明 |
|---|---|---|
| `mode` | `"streaming"` | `streaming`（CardKit 2.0）、`patch`（交互消息更新）或 `plain`（Markdown 富文本）。 |
| `theme` | `"auto"` | `auto` 跟随飞书浅色/深色模式。卡片不会写死深色背景。 |
| `accent` | `"blue"` | 语义强调色。 |
| `header_style` | `"compact"` | `banner`、`compact`、`minimal` 或 `none`。 |
| `width_mode` | `"default"` | `auto`、`default`（最宽 600 px）、`compact`（400 px）或 `fill`。 |
| `header_template_*` | 无 | `working`、`done`、`error` 三种状态的 banner 标题栏颜色。 |
| `show_thinking`、`show_tool_steps`、`show_stats`、`show_engine_badge` | `true` | 显示开关。 |
| `collapse_steps` | `true` | 完成后折叠工具步骤。 |
| `max_steps_preview` | `8` | 折叠前显示的工具步骤数。 |
| `streaming_interval_ms` | `350` | 流式更新的最小间隔。 |
| `avatar_*` | 无 | 各状态头像的图片 key 与布局。 |
| `footer_note` | 无 | 卡片页脚文字。 |

- **宽度。** `width_mode = "auto"` 对简短的已完成回复用 `compact`，对中等回复和流式开始阶段用 `default`，对表格、宽代码块和长报告用 `fill`。流式过程中出现宽内容时卡片会即时变宽。
- **表格。** 回复完成后，Markdown 表格转为飞书原生 `table` 组件（每张卡片最多 5 个）。2–5 列的表格按内容比例分配列宽，6 列及以上可横向滚动。
- **头像。** 用 `namo card upload-image <path>` 上传 PNG 或 GIF，把输出的 `img_v3_…` key 填入配置。`avatar_scale = "fit"` 让方图和 16:9 宽图等比缩放、不裁剪。`avatar_position = "right"` 在窄卡片和移动端也保持标题栏单行。
- **预览。** `namo card preview --phase working|done|error` 输出卡片 JSON，加上 `--send --open-id ou_xxx` 发给自己查看。

## providers.toml {#providers}

`~/.namo/providers.toml` 无需改代码即可接入 CLI、PTY Agent 或 OpenAI 兼容 HTTP 模型。示例见 [examples/providers.toml](https://github.com/dofy/namo/blob/main/examples/providers.toml)。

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
# stream_options = false      # 省略用量参数，保留流式输出
```

| 配置项 | 说明 |
|---|---|
| `extends` | 继承内置引擎或其他 provider，例如 `claude`。 |
| `protocol` | `stream-json`、`codex`、`pty`、`oneshot` 或 `http`。 |
| `command` | 要执行的命令。 |
| `args` | 参数，`{prompt}` 会替换为提示内容。 |
| `extra_args` | 追加到命令后的额外参数。 |
| `model` | 模型名。 |
| `url` | 仅 `http`：chat completions 接口地址。 |
| `api_key_env` | 仅 `http`：存放 API Key 的环境变量名。 |
| `stream_options` | 仅 `http`：设为 `false` 时不发送 `stream_options`。 |
| `env` | 传给进程的额外环境变量。 |

provider 可以用作 `agent.toml` 的 `engine`、飞书里的 `/engine <id>`，或 `namo run <id>` 与 `namo chat --engine <id>`。

- 只覆盖内置引擎 `model` 的 provider 沿用内置协议。另起名字时用 `extends` 继承，例如 `claude-fast`。
- 设置了 `command` 或 `args`、但没有 `protocol` 和 `extends` 的 provider 按普通 `oneshot` 命令执行，即使名字与内置引擎相同。
- **HTTP provider** 支持 SSE 流式输出和普通 JSON 响应。`namo doctor` 只检查配置，不发起模型请求。`namo spawn` 需要终端命令，不支持 HTTP provider。
- Namo 默认发送 `stream: true` 和 `stream_options.include_usage: true`。如果网关返回 HTTP 400 或 422，且错误信息指向 `stream_options` 或 `include_usage`，Namo 会去掉 `stream_options` 重试一次。设置 `stream_options = false` 可跳过这次失败的首次请求。别名通过 `extends` 继承此设置。

## 密钥与环境变量 {#env}

API Key 建议按 Agent 存储，而不是写进 shell 配置。除非加 `--plain`，值会用 ChaCha20-Poly1305 加密。存储文件位于 `~/.namo/instances/<id>/env.json`，密钥位于 `~/.namo/master.key`（权限 `600`）。

```bash
namo env set ANTHROPIC_API_KEY=... --dir ~/namo-agents/mimi
namo env list --dir ~/namo-agents/mimi          # 加密的值永远不会被打印
namo env unset ANTHROPIC_API_KEY --dir ~/namo-agents/mimi
```

| 环境变量 | 说明 |
|---|---|
| `NAMO_HOME` | 全局状态目录，默认 `~/.namo`。 |
| `NAMO_AGENT_DIR` | 省略 `--dir` 时使用的 Agent 目录。 |
