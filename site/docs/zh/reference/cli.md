# CLI 手册

任意命令都可以用 `namo <command> --help` 查看完整参数。带 `--dir` 的命令按[快速开始](/zh/guide/quick-start#agent-dir)中的规则查找 Agent 目录。

## Agent 与守护进程

```bash
namo                                    # 欢迎摘要：引擎、Agent、守护进程状态
namo init [<dir>] [--id <id>] [--name "<display_name>"] [--engine <eng>] \
          [--mode native|orca-hub|orca] [--allow-user <ou_xxx>]... [--yes]
namo up [--dir <dir>] [--feishu <creds.json>] [--allow-user <ou_xxx>]...
namo mode [native|orca-hub|orca] [--bot <name|id>] [--dir <dir>]
namo status [--dir <dir>]               # 本机守护进程与直连绑定
namo doctor [--dir <dir>] [--json]      # 引擎、CLI 工具、飞书授权、数据库、守护进程、Orca
namo version
```

| 命令 | 说明 |
|---|---|
| `namo` | 欢迎摘要：检测到的引擎、当前 Agent 和守护进程状态。 |
| `namo init` | 引导式创建新的 Agent 目录（默认 `~/namo-agents/namo`），自动检测已安装的引擎和飞书凭据。`--yes` 跳过交互，直接采用检测结果。 |
| `namo up` | 运行单进程守护进程：飞书长连接、CardKit 2.0 卡片、热重载、IPC 和 `wait` / `cron` 轮询。 |
| `namo mode` | 查看模式与 Orca 状态，或切换模式。运行中的 `namo up` 会实时切换。 |
| `namo status` | 查询本机守护进程状态，直连时显示配置与实际绑定的 Bot，以及重载同步失败提示。 |
| `namo doctor` | 检查引擎、CLI 工具、飞书凭据、数据库、守护进程和 Orca。 |
| `namo version` | 输出版本号。 |

## 对话与消息

```bash
# 终端对话：实时思考、工具步骤、代码高亮、历史记录（/help /status /reset /quit）
namo chat [--dir <dir>] [--engine <eng>] [--model <model>] ["<单次提问>"]

# 单次调用任意引擎，无需 Agent 目录
namo run <engine> [--model <model>] [--dir <workdir>] [--instance <env-id>] -- "<prompt>"

# 通过 Unix IPC 向运行中的守护进程投递任务（native 与 orca-hub）
namo ask "<prompt>" [--chat <oc_xxx>] [--dir <dir>]

# 直接向飞书发送零 token 通知、图片或卡片
namo send ["<markdown>"] [--image <path|img_key>] [--reply-to <om_xxx> | --chat <oc_xxx> | --open-id <ou_xxx>] [--card] [--dir <dir>]
```

- `namo chat` 不带提问时进入交互式终端对话；带提问时回答一次后退出。
- `namo run` 使用 `--instance` 对应的环境变量存储，引擎可以读到 API Key，例如 `namo run codex -- "review the diff"`。
- `namo send --image` 接受本地文件（由 Namo 上传）或已有的 `img_…` key。`--card` 使用 Agent 的卡片样式，而不是 Markdown 富文本。

## 卡片、密钥与隔离区

```bash
namo card preview [--phase working|done|error] [--dir <dir>] [--send --chat <oc_xxx> | --send --open-id <ou_xxx>]
namo card upload-image <path/to/image.gif> [--dir <dir>]       # 输出 img_v3_...

namo env set KEY=VALUE [--plain] [--instance <id>] [--dir <dir>]   # 默认 ChaCha20-Poly1305 加密，--plain 明文
namo env list [--json] [--instance <id>] [--dir <dir>]
namo env unset KEY [--instance <id>] [--dir <dir>]

namo inbox [--all] [--release <id>] [--dir <dir>]              # 未知发送者的消息
```

- `namo card preview` 输出指定状态的卡片 JSON，加 `--send` 发到会话或用户。
- `namo card upload-image` 上传头像并输出 key，填入 [`[feishu.card]`](/zh/reference/configuration#cards) 的 `avatar_*`。
- `namo inbox` 列出被拦截的消息及发送者 open_id。`--all` 包含已放行的消息。`--release <id>` 让运行中的守护进程回复该消息。

## 触发器 {#triggers}

`wait` 与 `cron` 在 `native` 模式下可用。触发器存储在 SQLite 中，由 `namo up` 轮询执行。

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

| 触发器 | 触发条件 |
|---|---|
| `wait timer` | 到达指定时间（`--in 15m` 或 `--at <RFC3339>`）。 |
| `wait gh-ci` | Pull Request 的检查全部结束。需要 `gh`。 |
| `wait gh-run` | GitHub Actions 运行结束。需要 `gh`。 |
| `wait http` | URL 返回预期状态码；设置了 `--contains` 时还需包含该文本。 |
| `wait file` | 文件出现。 |
| `cron add` | 每次匹配 5 段 cron 表达式（本地时区）。 |

触发时，Namo 用 Agent 的引擎执行提示，并把回复发到 `--chat` 指定的会话；未指定时发到最近活跃的会话。

## 记忆

```bash
namo recall ["<关键词>"] [--sender <ou_xxx>] [--since <RFC3339>] [--limit 20] [--dir <dir>]
namo memory lint [--json] [--dir <dir>]       # 文件数、体积预算、失效链接
```

## Worktree 与 PTY 会话

在后台运行编码 Agent，每个会话可以使用独立的 Git worktree。

```bash
namo spawn --engine <codex|claude|agy|...> [--worktree] [--branch <name>] [--repo <dir>] --prompt "<任务>"
namo ls [--json]                              # 运行中的会话排在前面
namo attach <id>                              # 实时查看输出（Ctrl+C 退出）
namo steer <id> "<指令>"                       # 向会话 PTY 输入
namo diff <id> [--file <path>]
namo pr <id> [--title "<标题>"] [--draft]      # 推送分支并用 `gh` 创建 PR
namo rm <id> [--worktree]
```

- `--engine` 默认为 `codex`。`spawn` 需要终端命令，因此不支持 HTTP provider。
- `--worktree` 会遵循 `.worktreeinclude`。
- `namo rm --worktree` 同时删除对应的 Git worktree。

## 系统服务

```bash
namo service install   [--dir <dir>] [--allow-user <ou_xxx>]...   # macOS launchd / Linux systemd --user
namo service status    [--dir <dir>]
namo service restart   [--dir <dir>]
namo service logs      [--dir <dir>] [-n 40]
namo service uninstall [--dir <dir>]
```

`service install` 会记录稳定的 `PATH`，让服务能找到引擎 CLI。
