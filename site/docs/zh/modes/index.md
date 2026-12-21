# 运行模式

Namo 以三种模式之一运行同一个飞书/Lark 机器人，三种模式共用同一套机器人凭据。在 `agent.toml` 中设置 `[agent].mode`，或在 `namo up` 运行时切换。

<img class="shot" src="/images/runtime-modes.zh-CN.webp" alt="Namo 运行模式：native、orca-hub、orca" width="1440" height="890" />

## 对比

| | [`native`](./native)（默认） | [`orca-hub`](./orca-hub) | [`orca`](./orca) |
|---|---|---|---|
| 飞书连接与卡片 | Namo | Namo | Orca |
| Agent 对话执行方 | Namo 引擎（`agy`、`claude`、`codex`、自定义 provider） | 选中的 Orca 会话或 Bot | 单个 Orca Bot |
| `agent.md` 与 `memory/` | 使用 | 不使用 | 不使用 |
| 访问控制 | `[access]` 白名单与隔离区 | `[access]` 白名单与隔离区 | Orca 配对（`pair <code>`） |
| `wait` / `cron` 触发器 | 支持 | 不支持 | 不支持 |
| `namo ask`、`namo inbox` | 支持 | 支持 | 不支持 |
| `/status` | 引擎、模型及来源 | 当前 Agent 和模型，缺失时显示 `unknown` | 配置与实际绑定的 Bot，重载同步失败时提示不一致 |
| 其他聊天指令 | `/engine` `/model` `/reset` | `/projects` `/sessions` `/bots` `/use` `/bot` `/new` `/history` | Orca 自带，另支持经授权的 `/mode` |

## 如何选择

- **[`native`](./native)**：让 Namo 自己当助手，使用本机引擎、人格设定和记忆。
- **[`orca-hub`](./orca-hub)**：你在用 [Orca](https://orca.dev)，想用一个飞书机器人远程操控所有 Orca 项目、会话和 Bot。卡片由 Namo 渲染，消息与 `Orca.app` 实时同步。
- **[`orca`](./orca)**：你想让某个 Orca Bot 使用 Orca 原生的飞书体验（它自己的卡片、审批按钮和话题）。Namo 把机器人接给 Orca 后只负责监控。

## 切换模式 {#switch-modes}

在 CLI 中：

```bash
namo mode                       # 查看当前模式与本机 Orca 状态
namo mode orca-hub              # 写入 [agent].mode，运行中的 `namo up` 会实时切换
namo mode orca --bot PM         # 移交给某个 Orca Bot，并保存 [orca].bot_id
namo mode native
```

在飞书中，用指令或自然语言。Namo 处理模式指令不消耗 token，但在直连模式中，Orca 仍可能把消息交给 Bot。[先切回 Hub，再发 `/bot`](./orca#direct-commands)。

| 指令 | 自然语言示例 |
|---|---|
| `/mode` | 「现在是什么模式」 |
| `/mode native` | 「切回原生模式」 |
| `/mode orca-hub` | 「切到 orca-hub」 |
| `/mode orca [Bot名]` | 「切到 orca 模式」「切换到 orca Engineer」 |

在 `agent.toml` 中，`mode` 也接受别名 `agent`（即 `native`）和 `hub`（即 `orca-hub`）。

### 机主提醒 {#owner-alerts}

启动或重载时，Namo 对比实例 `namo.db` 保存的上次运行配置和当前的 `[agent].mode`、`[orca].bot_id`。首次运行和配置不变的重启不发消息。

经核验的飞书模式切换只在原聊天发回执，不另发私信。Namo 保存最近一次已确认切换的来源、发送人 `open_id`、聊天和变更前后的值。记录只对这一次匹配的变更有效，包括从 Hub 继承当前 Bot 的切换。失败或回滚的切换不会影响后续提醒。

其他变更会触发一条发给已配对机主的飞书私信，列出实例、时间、变更前后的模式和 Bot 名称及 ID。

匹配到已放行的 CLI 审计记录时，只附命令名和父进程名，不附参数或授权理由；否则显示 `no matching change record`。无法确认机主或发送失败时，Namo 记录错误，继续运行，不重发。

### 自动回退 {#rollback}

切换到 Orca 模式前，Namo 会检查本机 Orca 是否可用。切换失败时尝试恢复原模式。如果已经直连，重载配置后同步失败，Namo 会保留现有绑定。请用 `namo status` 或 `namo doctor` 查看。

### Namo 如何找到 Orca {#find-orca}

Namo 总是优先连接已运行的 Orca（`Orca.app` 或 `orca serve`）。没有运行中的 Orca 时，由 `[orca].launch` 决定：`serve`（默认）启动 `orca serve`，`desktop` 打开 `Orca.app`，`none` 让切换失败。见 [Orca 选项](/zh/reference/configuration#orca)。
