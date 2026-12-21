# 常见问题与排错

先运行 `namo doctor --dir <agent-dir>`。它会检查引擎、CLI 工具、飞书凭据、数据库、守护进程和 Orca，并列出缺失项。

## 机器人不回复

按顺序检查：

1. **应用已发布。** 在飞书开放平台修改权限或事件后，需要发布新版本。
2. **已开启长连接。** 在 **事件与回调** 中选择 **使用长连接接收事件（WebSocket）**，并订阅 `im.message.receive_v1`。
3. **权限已开通。** 对照[快速开始](/zh/guide/quick-start#connect-feishu)中的权限列表。
4. **`namo up` 正在运行。** 前台运行可以直接看到错误；或用 `namo service status` 和 `namo service logs -n 40` 查看服务。
5. **你在白名单内。** open_id 不在 `allow_users` 中时，消息会进入隔离区。运行 `namo inbox` 查看。
6. **群聊里要 @ 机器人。** `require_mention_in_group = true` 时，机器人忽略没有 @ 它的群消息。

## 如何找到自己的 open_id？

open_id 按飞书应用区分，其他应用的 ID 不能用。先给机器人发一条消息，再运行 `namo inbox`，其中 `sender=ou_…` 就是你在该应用下的 open_id。把它加入 `[access].allow_users`，Namo 会热重载。

## 我用的是 Lark，不是飞书

在 `[feishu]` 中设置 `domain = "lark"`，Namo 会改用 open.larksuite.com。应用需要在 Lark 开发者后台创建。

## 服务找不到引擎

`namo service install` 会记录安装时的 `PATH`。如果之后才安装引擎，或引擎所在目录当时不在 `PATH` 中，重新运行 `namo service install --dir <agent-dir>`，再执行 `namo service restart`。

另外确认引擎已经以运行服务的同一用户登录。API Key 用 `namo env set` 存储，服务才能读到。

## 卡片没有流式更新

流式卡片需要 CardKit 2.0 以及 `cardkit:card:read`、`cardkit:card:write` 权限。没有这些权限时，把 `[feishu.card].mode` 设为 `"patch"` 或 `"plain"`。可以用 `namo card preview --send --open-id ou_xxx` 测试卡片样式。

## HTTP 网关返回 400 或 422

部分 OpenAI 兼容网关不接受 `stream_options`。错误信息指向 `stream_options` 或 `include_usage` 时，Namo 会去掉它重试一次。想跳过这次失败的首次请求，在 provider 中设置 `stream_options = false`。见 [Provider](/zh/reference/configuration#providers)。

## 切换到 orca-hub 或 orca 后自动回退

Namo 连不上 Orca 时会回退。请检查：

- Orca 正在运行（`Orca.app` 或 `orca serve`），或 `[orca].launch` 为 `serve` 或 `desktop`，而不是 `none`。
- `orca` CLI 在 `PATH` 中，或 `[orca].binary` 指向它。
- 通过 SSH 访问的无界面 Mac 上设置了 `use_orcad = true`。

失败原因会显示在聊天中。

## orca 模式要求输入配对码

Namo 首次绑定新的 `app_id` 时，需要在与机器人的私聊中发送 `pair <code>`。在飞书中切换时，Namo 会把配对码发到当前会话；用 CLI 切换时，配对码打印在 `namo up` 日志里。见 [orca 模式](/zh/modes/orca#pairing)。

## orca-hub 中消息没有到达会话

Orca 只能向 `chat` 会话发消息。遇到终端型会话时，用 `/new <项目>` 新开 chat 会话。用 `/status` 查看当前目标。

## Namo 的数据存在哪里？

| 路径 | 内容 |
|---|---|
| Agent 目录 | `agent.toml`、`agent.md`、`memory/`、`assets/` |
| `~/.namo/providers.toml` | 自定义引擎 |
| `~/.namo/feishu-creds.json` | 飞书应用凭据（默认路径） |
| `~/.namo/master.key` | 加密环境变量的密钥 |
| `~/.namo/instances/<id>/` | `namo.db`（SQLite）、`daemon.sock`、`attachments/`、`env.json` |

设置 `NAMO_HOME` 可以改变 `~/.namo` 的位置。

## 如何升级？

```bash
brew upgrade namo
namo service restart --dir <agent-dir>
```

使用预编译二进制时，替换文件后重启服务。版本说明见[更新日志](/zh/changelog)。

## 如何卸载？

```bash
namo service uninstall --dir <agent-dir>
brew uninstall namo
rm -rf ~/.namo        # 可选：删除凭据、环境变量存储和历史记录
```

## 旧版 Web UI 在哪里？

TypeScript + Web UI 版本（`v0.10.0`）已归档在 tag [`v0.10.0`](https://github.com/dofy/namo/releases/tag/v0.10.0) 与 `legacy-v0.10` 分支。Namo 2 没有 Web UI。
