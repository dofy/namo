# native 模式

`native` 是默认模式。Namo 自己当助手：它持有飞书连接，用本机引擎执行每一轮对话，并渲染流式卡片。

```toml
[agent]
mode = "native"
engine = "agy"     # agy | claude | codex | opencode | gemini | 任意 provider id
```

## 消息流程

从飞书长连接，经过访问控制、路由和上下文组装，到流式卡片：

<img class="shot" src="/images/architecture-flow.zh-CN.webp" alt="飞书 ⇄ Namo ⇄ Agent 消息流程" width="2000" height="2067" loading="lazy" />

1. 纯 Rust 实现的飞书长连接客户端（`pbbp2`）接收 `im.message.receive_v1`。
2. `[access]` 检查发送者和会话。`quarantine_unknown = true` 时，未知发送者的消息进入隔离区。`require_mention_in_group = true` 时，群聊里只有 @ 机器人才会回复。
3. 同一发送者的连续消息会被合并（`coalesce_ms`）。`download_attachments = true` 时自动下载附件。
4. Namo 用 `agent.md`、`memory/` 文件和会话上下文组装提示，然后调用引擎。
5. 回复以 CardKit 2.0 卡片流式呈现，包含思考过程、工具步骤和统计信息。

## 引擎

| 引擎 | 驱动 |
|---|---|
| `agy`、`claude` | stream-json NDJSON。`warm_session = true` 时在多轮之间保持常驻引擎进程。 |
| `codex` | `codex exec --json` |
| `opencode`、`gemini` 及其他 CLI | PTY 或单次命令 |
| HTTP provider | OpenAI 兼容的 chat completions，支持 SSE 或普通 JSON |

在 `~/.namo/providers.toml` 中添加自己的引擎，见 [Provider](/zh/reference/configuration#providers)。

回复中引用本地图片（Markdown 图片或生成的文件）时，Namo 会把图片上传到飞书并显示在会话中。所有引擎都支持。

## 人格与记忆

- `agent.md` 存放人格与规则，保存即热重载。
- `memory/` 存放 Markdown 文件。Namo 在 24 KB、250 行的预算内把它们注入上下文。运行 `namo memory lint` 查看总量和失效链接。
- `namo recall "<关键词>"` 同时搜索记忆文件和聊天记录。

## 触发器

`native` 模式运行存储在 SQLite 中的持久化触发器。`namo up` 轮询它们，并把结果发到飞书：

```bash
namo wait timer --in 15m --prompt "检查部署状态"
namo wait gh-ci --repo owner/repo --pr 42 --prompt "总结 CI 结果"
namo cron add "@morning" --prompt "发送每日站会摘要"
```

全部触发器类型见 [CLI 手册](/zh/reference/cli#triggers)。

## 聊天指令

这些指令不消耗 token，Namo 在消息到达引擎之前处理它们。

| 指令 | 作用 |
|---|---|
| `/status` | 查看模式、引擎、模型及来源、会话轮数、卡片配置和工作目录。 |
| `/engine <name>` | 为当前会话切换引擎（`agy`、`claude`、`codex` 或自定义 provider）。 |
| `/model <name\|default>` | 设置或恢复当前会话的模型。 |
| `/reset`、`/new` | 清空当前会话上下文。 |
| `/mode …` | 切换模式，见[切换模式](./#switch-modes)。 |

模型依次取当前聊天的 `/model` 设置、`[agent].model`、引擎默认值（未提供名称时显示 `unknown`）。如果引擎在会话初始化时报告了实际模型，`/status` 优先显示它；与请求值不同时，两者都会显示。

除经核验的聊天切换外，实例模式或配置的 Orca Bot 变化时会[私信提醒已配对机主](./#owner-alerts)。聊天中的 `/engine` 和 `/model` 设置不会触发提醒。

## 在终端里使用

- `namo chat` 用同一个 Agent、引擎和人格在终端里对话。
- `namo ask "<prompt>"` 通过 Unix IPC 把提示投递给运行中的守护进程，回复发到飞书。
- `namo send "<markdown>"` 发送零 token 的通知、图片或卡片。
