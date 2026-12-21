# orca-hub 模式

在 `orca-hub` 模式下，一个飞书机器人就是本机所有 [Orca](https://orca.dev) 项目、会话和 Bot 的遥控器。飞书连接和流式卡片仍由 Namo 负责，每一轮对话在你选中的 Orca 会话或 Bot 中执行，消息与 `Orca.app` 实时同步。

```toml
[agent]
mode = "orca-hub"      # 别名：hub

[orca]
launch = "serve"       # 没有运行中的 Orca 时：serve | desktop | none
# bot_agent = "codex"  # /new 的默认 Agent
```

也可以让运行中的守护进程直接切换：`namo mode orca-hub`、在飞书发送 `/mode orca-hub`，或直接说「切到 orca-hub」。

<img class="shot" src="/images/orca-hub-preview.zh-CN.webp" alt="Orca Hub：零 token 路由与一句切换并发问" width="1440" height="540" />

## 路由方式

1. Namo 通过 Unix socket RPC 连接本机 Orca 运行时。已有 `Orca.app` 或 `orca serve` 在运行时直接连接，否则按 `[orca].launch` 处理。
2. Hub 指令（`/projects`、`/use`、`/bot` 等）和简短的自然语言请求由 Namo 处理，不消耗 token。
3. 选定目标后，普通消息发给该 Orca 会话或 Bot，回复以 Namo 卡片流式返回。

`[access]` 仍然生效：只有白名单内的用户和会话能访问 Orca，未知发送者的消息进入隔离区。

## 聊天指令

| 指令 | 自然语言示例 | 作用 |
|---|---|---|
| `/help`、`/?` | | 查看指令列表。 |
| `/projects`、`/p` | 「有哪些项目」 | 查看 Orca 项目与活跃工作区。 |
| `/sessions [关键词]`、`/s` | 「有哪些会话」 | 查看可对话会话，按最近活跃排序。 |
| `/bots`、`/b` | 「有哪些 bot」 | 查看 Orca Bot。 |
| `/use <编号\|session_id>` | 「切到第五个会话」「进入 Inkflit」 | 切换会话并预览上下文。 |
| `/bot <名称\|编号>` | 「切到 PM」「找 Engineer 聊」 | 在 Bot 的 Home Chat 中与它对话。 |
| `/new <项目名\|编号> [agent]` | 「在 namo 新建会话」 | 在项目中新建 chat 会话并进入。 |
| `/history [条数]`、`/h` | 「看看最近记录」 | 查看最近消息（默认 8 条，最多 30 条）。 |
| `/status` | 「当前在哪个会话」 | 查看模式、Orca 状态、当前会话或 Bot 的 Agent 和模型。未提供的字段显示 `unknown`，Bot 默认模型会单独标注。 |
| `/mode …` | 「切回原生模式」 | 切换模式，见[切换模式](./#switch-modes)。 |

## 使用提示

- 经核验的 `/mode orca` 继承当前聊天的 Bot 后只发回执，不另发私信。聊天切换以外的模式或配置 Bot 变更会[私信提醒已配对机主](./#owner-alerts)。`/bot` 和 `/use` 只切换当前聊天的目标。
- **编号从 1 开始。** `/bot 2`、`/use 2` 和 `/new 2` 分别使用 `/bots`、`/sessions` 和 `/projects` 的编号。「切到 2」按本聊天最近列出的 Bot 或会话选择，保留筛选条件。编号为 0、越界或列表为空时，Hub 只回复一条提示，不切换、不转发。
- **按名称选择 Bot。** 如果「切到 Engineer」匹配到多个 Bot，Hub 会为每个候选给出可直接发送的命令，例如 `/bot Engineer Freefall`、`/bot Engineer AGY`。重名时使用 Bot ID，不给候选单独编号。
- **一句话切换并发问。** 「切到 PM，帮我看下进度」会先切到该 Bot，再把问题发过去。
- Orca 只能向 `chat` 会话发消息。遇到终端型会话时，用 `/new <项目>` 新开 chat 会话。
- 自然语言路由只识别不含链接和代码的简短单行消息，正常对话不会被误拦截。
- 本模式支持 `namo ask` 和 `namo inbox`，不支持 `wait` / `cron` 触发器、`agent.md` 和 `memory/`。
- `[feishu.card]` 卡片配置与 `native` 模式一样生效。
