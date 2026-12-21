# orca 模式

在 `orca` 模式下，Namo 把飞书机器人移交给某个 Orca Bot。你得到 Orca 原生的飞书体验：它自己的卡片、审批按钮和话题。Namo 把机器人接给 Orca，之后只负责监控连接。

```toml
[agent]
mode = "orca"

[orca]
# bot_id = ""              # 要绑定的 Orca Bot（`namo mode orca --bot` 也会写入）
disconnect_on_stop = true  # namo up 停止时断开 Orca 的 Lark 连接
```

也可以让运行中的守护进程直接切换：`namo mode orca --bot PM`、在飞书发送 `/mode orca PM`，或说「切换到 orca PM」。

## 绑定哪个 Orca Bot

未设置 `bot_id` 时，Namo 按以下顺序选择 Orca Bot：

1. 已关联同一个飞书 `app_id` 的 Bot。
2. 名称与 `[agent]` 的 `display_name` 或 `id` 匹配的 Bot。
3. 都没有时自动创建 Bot。如果设置了 `[orca].bot_agent`，新 Bot 使用该 Agent。

`namo mode orca --bot <名称|id>` 绑定指定 Bot，并保存 `[orca].bot_id`。

## 配对 {#pairing}

Namo 首次绑定新的 `app_id` 时，Orca 需要确认归属。在与机器人的私聊中发送 `pair <code>`。

- 在飞书中用 `/mode orca` 切换时，Namo 会把配对码发到当前会话。
- 用 CLI 切换时，配对码打印在 `namo up` 的日志里。

## 仍然可用的功能

- `/mode` 始终可用。Namo 会读取 Orca Bot 会话里的 `/mode`，因此随时可以切回 `native` 或 `orca-hub`。
- Namo 每隔 `poll_interval_secs`（默认 15 秒）检查一次 Orca 运行时和飞书连接。
- `disconnect_on_stop = true` 时，`namo up` 停止或切换模式会断开 Orca 的 Lark 连接，把机器人让给下一个模式。

本模式不使用：`agent.md`、`memory/`、`[access]`（由 Orca 配对代替）、`[feishu.card]`、`wait` / `cron`、`namo ask` 和 `namo inbox`。

## 无界面 macOS

通过 SSH 访问的 Mac 上，设置 `use_orcad = true`，用纯 Node 的 `orcad` 运行时代替 `Orca.app`。见 [Orca 选项](/zh/reference/configuration#orca)。
