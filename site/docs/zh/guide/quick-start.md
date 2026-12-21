# 快速开始

本页带你从零开始，得到一个用本机 AI 引擎回复消息的飞书/Lark 机器人，大约需要十分钟。

准备：

- macOS 或 Linux。
- 至少一个已安装并登录的引擎 CLI，例如 `agy`、`claude` 或 `codex`。也可以接入其他 CLI 或 OpenAI 兼容的 HTTP 接口，见 [Provider](/zh/reference/configuration#providers)。
- 在飞书开放平台或 Lark 开发者后台创建应用的权限。

## 1. 安装 Namo {#install}

### Homebrew（推荐） {#homebrew}

支持 macOS 和 Linux。

```bash
brew install dofy/tap/namo
brew upgrade namo        # 后续升级
```

### 预编译二进制 {#release-binary}

每个 [GitHub Release](https://github.com/dofy/namo/releases) 都提供以下平台的压缩包：

| Target | 平台 |
|---|---|
| `aarch64-apple-darwin` | Apple 芯片 macOS |
| `x86_64-apple-darwin` | Intel macOS |
| `x86_64-unknown-linux-gnu` | Linux x86_64 |
| `aarch64-unknown-linux-gnu` | Linux ARM64 |

下载压缩包和 `SHA256SUMS.txt`，校验后把 `namo` 放进 `PATH`：

```bash
TAG=v%NAMO_VERSION%
TARGET=aarch64-apple-darwin      # 按上表选择平台
BASE=https://github.com/dofy/namo/releases/download/$TAG

curl -LO "$BASE/namo-$TAG-$TARGET.tar.gz"
curl -LO "$BASE/SHA256SUMS.txt"
shasum -a 256 --check --ignore-missing SHA256SUMS.txt   # Linux：sha256sum --check --ignore-missing

tar -xzf "namo-$TAG-$TARGET.tar.gz"
mkdir -p ~/.local/bin && mv "namo-$TAG-$TARGET/namo" ~/.local/bin/namo
```

### 从源码编译 {#from-source}

需要 Rust 1.85 或更高版本。

```bash
git clone https://github.com/dofy/namo.git && cd namo
cargo build --release
mkdir -p ~/.local/bin && ln -sf "$PWD/target/release/namo" ~/.local/bin/namo
```

检查安装：

```bash
namo version
namo            # 欢迎摘要：检测到的引擎、Agent、守护进程状态
```

## 2. 接入飞书 / Lark {#connect-feishu}

Namo 使用机器人长连接（WebSocket），不需要公网地址，也不需要回调服务器。

1. 在[飞书开放平台](https://open.feishu.cn/app)（或 [Lark 开发者后台](https://open.larksuite.com/app)）创建企业自建应用，开启 **机器人** 能力。
2. 在 **事件与回调** 中选择 **使用长连接接收事件（WebSocket）**，订阅 `im.message.receive_v1`。
3. 开通以下权限：

   ```text
   im:message
   im:message:send_as_bot
   im:message:readonly
   im:message.p2p_msg:readonly
   im:message.group_at_msg:readonly
   im:chat:readonly
   im:resource
   cardkit:card:read
   cardkit:card:write
   application:application.bot:readonly
   ```

4. 发布应用版本。权限变更只有在发布后才生效。
5. 把应用凭据保存到 `~/.namo/feishu-creds.json`，并限制文件权限：

   ```bash
   mkdir -p ~/.namo
   cat > ~/.namo/feishu-creds.json <<'JSON'
   { "app_id": "cli_xxxxxxxxxxxx", "app_secret": "xxxxxxxxxxxxxxxxxxxxxxxx" }
   JSON
   chmod 600 ~/.namo/feishu-creds.json
   ```

::: tip Lark
Lark（larksuite.com）应用需要在 `agent.toml` 的 `[feishu]` 表里设置 `domain = "lark"`。默认值是 `feishu`（open.feishu.cn）。
:::

## 3. 创建第一个 Agent {#first-agent}

一个目录就是一个 Agent。`namo init` 会创建目录、检测已安装的引擎并读取飞书机器人名称：

```bash
namo init
```

也可以非交互运行：

```bash
namo init ~/namo-agents/mimi --name "🍯 MiMi" --engine agy --mode native --allow-user ou_xxx --yes
```

生成的目录：

```text
~/namo-agents/mimi/
├── agent.toml   # 模式、引擎、访问控制、飞书、卡片与 Orca 设置（热重载）
├── agent.md     # 人格与规则（热重载，native 模式）
├── memory/      # Markdown 记忆，按体积预算注入（native 模式）
└── assets/      # 可选 PNG/GIF 头像
```

最小的 `agent.toml`：

```toml
[agent]
id = "mimi"
display_name = "🍯 MiMi"
mode = "native"
engine = "agy"

[access]
allow_users = ["ou_xxxxxxxx"]   # 你在该应用下的飞书 open_id
require_mention_in_group = true
quarantine_unknown = true

[feishu]
credentials = "~/.namo/feishu-creds.json"
domain = "feishu"
```

::: tip 查找自己的 open_id
open_id 按应用区分。先把 `allow_users` 留空，给机器人发一条消息，再运行 `namo inbox`。隔离区里的消息会显示你的 `ou_…` open_id。把它加入 `allow_users`，或在 `namo up` 运行时用 `namo inbox --release <id>` 放行该消息。
:::

引擎的 API Key 建议存进按 Agent 加密的存储，而不是 shell 配置文件：

```bash
namo env set ANTHROPIC_API_KEY=... --dir ~/namo-agents/mimi
```

全部配置项见[配置参考](/zh/reference/configuration)。

## 4. 检查并运行 {#run}

```bash
namo doctor --dir ~/namo-agents/mimi             # 检查引擎、飞书授权、数据库、Orca
namo up --dir ~/namo-agents/mimi                 # 前台运行
```

私聊机器人发一条消息，会出现一张流式卡片，随引擎回复逐步填充。

确认可用后，安装为后台服务：

```bash
namo service install --dir ~/namo-agents/mimi    # macOS 用 launchd，Linux 用 systemd --user
namo service logs --dir ~/namo-agents/mimi -n 40
```

`agent.toml` 和 `agent.md` 随时可以修改，Namo 会热重载，飞书连接不断开。

## 5. 切换模式（可选） {#switch-modes}

```bash
namo mode                       # 查看当前模式与本机 Orca 状态
namo mode orca-hub              # 写入 [agent].mode，运行中的 `namo up` 会实时切换
namo mode orca --bot PM         # 移交给某个 Orca Bot，并保存 [orca].bot_id
namo mode native
```

在飞书里发送 `/mode orca-hub`，或直接说「切到 orca-hub」。如何选择见[运行模式](/zh/modes/)。

<img class="shot narrow" src="/images/cli-preview.webp" alt="Namo CLI 欢迎屏、模式切换与终端对话" width="1000" height="1000" loading="lazy" />

## Agent 目录查找规则 {#agent-dir}

省略 `--dir` 时，Namo 按以下顺序查找，使用第一个匹配项：

1. `$NAMO_AGENT_DIR`
2. 当前目录的 `./agent.toml`
3. `~/namo-agents/` 下唯一的 Agent

全局状态（凭据、provider、加密环境变量、主密钥）存放在 `~/.namo`，可用 `NAMO_HOME` 修改。

## 下一步

- [运行模式](/zh/modes/)：选择 `native`、`orca-hub` 或 `orca`。
- [配置](/zh/reference/configuration)：卡片、头像、访问控制、provider。
- [CLI 手册](/zh/reference/cli)：`chat`、`run`、`send`、`wait`、`cron`、`spawn` 等。
- [常见问题与排错](/zh/faq)
