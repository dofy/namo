# 更新日志

每个版本的完整说明、安装包和校验文件见 [GitHub Releases](https://github.com/dofy/namo/releases)。当前版本为 **v%NAMO_VERSION%**。

## v2.1.0 {#v2-1-0}

[发布说明](https://github.com/dofy/namo/releases/tag/v2.1.0)

- 移除运行模式切换（`namo mode`、`namo init --mode`、`[agent].mode`、`/mode`）以及全部 Orca / Orca Hub 接入逻辑（`[orca]`、RPC 桥接与直连移交）。
- 聚焦单进程原生运行时：本机多引擎、`agent.md`、Markdown 记忆、自适应 CardKit 2.0 卡片、`wait`/`cron` 触发器与 `namo spawn` worktree 会话。
- 同步精简 README、CLI 手册与文档站内容。

## v2.0.8 {#v2-0-8}

[发布说明](https://github.com/dofy/namo/releases/tag/v2.0.8)

- 新增 `[feishu.config_review]`，在飞书卡片上直接批准或驳回 Admin Console 配置审核。
- `/status` 显示各会话使用的模型，发现绑定漂移时提醒配对的机主。
- Agent 控制面操作需机主授权；飞书 WebSocket 分阶段握手失败会自动重试。
- 修复 Linux 上热加载死循环，以及 Orca Hub 的 Bot 编号、自然语言切换和直连 `/status` 问题。

## v2.0.7 {#v2-0-7}

[发布说明](https://github.com/dofy/namo/releases/tag/v2.0.7)

- 新增 `orca` 与 `orca-hub` 运行模式，支持 `/mode` 实时切换和失败自动回退。
- 支持用自然语言切换模式、会话和 Orca Bot，例如「切到 PM，帮我看下进度」。

## v2.0.6 {#v2-0-6}

[发布说明](https://github.com/dofy/namo/releases/tag/v2.0.6)

- 所有引擎回复中引用的图片都会自动上传到飞书。
- 补全自适应卡片、头像和 provider 的配置参考。

## v2.0.5 {#v2-0-5}

[发布说明](https://github.com/dofy/namo/releases/tag/v2.0.5)

- HTTP provider 支持流式响应，并兼容不接受 `stream_options` 的网关。

## v2.0.4 {#v2-0-4}

[发布说明](https://github.com/dofy/namo/releases/tag/v2.0.4)

- 卡片宽度自适应、飞书原生表格、灵活的头像布局。

## v2.0.3 {#v2-0-3}

[发布说明](https://github.com/dofy/namo/releases/tag/v2.0.3)

- 欢迎屏、引导式 `namo init` 和交互式终端对话界面。

## v2.0.2 {#v2-0-2}

[发布说明](https://github.com/dofy/namo/releases/tag/v2.0.2)

- 飞书头像支持透明背景，卡片投递更稳定，cron 使用本地时区。

## v2.0.1 {#v2-0-1}

[发布说明](https://github.com/dofy/namo/releases/tag/v2.0.1)

- 首个 Homebrew 版本（`brew install dofy/tap/namo`）、稳定的服务 `PATH` 和发布流程。

## 更早的版本

TypeScript + Web UI 版本线止于 [`v0.10.0`](https://github.com/dofy/namo/releases/tag/v0.10.0)。查看[全部版本](https://github.com/dofy/namo/releases)。
