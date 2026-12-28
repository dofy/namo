---
layout: home
title: Namo
titleTemplate: 把飞书/Lark 机器人变成本地 AI 助手

hero:
  name: Namo
  text: 把飞书/Lark 机器人变成你的本地 AI 助手
  tagline: 一个 Rust 二进制文件。自带本地引擎、人格设定、Markdown 记忆与自适应 CardKit 2.0 卡片。
  image:
    src: /images/namo-logo.webp
    alt: Namo 标志
  actions:
    - theme: brand
      text: 快速开始
      link: /zh/guide/quick-start
    - theme: alt
      text: 工作原理
      link: /zh/guide/how-it-works
    - theme: alt
      text: GitHub
      link: https://github.com/dofy/namo

features:
  - title: 开放多引擎框架
    details: 内置 agy、claude、codex 流式驱动，并在 providers.toml 支持任意 PTY/单次 CLI 或 OpenAI 兼容 HTTP 接口。
    link: /zh/reference/configuration#providers
    linkText: Provider 配置
  - title: 一个目录即一个 Agent
    details: agent.toml、agent.md 与 memory/ 定义全部行为，保存即热重载，飞书长连接不断开。
    link: /zh/guide/how-it-works
    linkText: 工作原理
  - title: 持久化触发器与 Worktree
    details: 内置 SQLite wait 与 cron 触发器，以及通过 namo spawn 在隔离 Git worktree 中运行的后台编码 Agent。
    link: /zh/reference/cli#triggers
    linkText: CLI 手册
---

## 自适应飞书卡片

<p class="lead">CardKit 2.0 流式卡片跟随飞书浅色/深色模式，按内容自动调整宽度，把 Markdown 表格转成原生表格，支持按状态切换 PNG/GIF 头像。</p>

<img class="shot" src="/images/feishu-cards-preview.zh-CN.webp" alt="Namo 飞书 CardKit 2.0 卡片状态：处理中、完成、出错" width="1440" height="416" loading="lazy" />

## 其余的事交给 CLI

<p class="lead">引导式 <code>namo init</code>、带思考过程和工具步骤的终端对话、单次调用任意引擎，以及在 Git worktree 里运行的后台编码 Agent。</p>

<img class="shot narrow" src="/images/cli-preview.webp" alt="Namo CLI 欢迎屏与终端对话" width="1000" height="1000" loading="lazy" />

<div class="links">
  <a href="/zh/guide/quick-start">安装 Namo →</a>
  <a href="/zh/guide/how-it-works">工作原理 →</a>
  <a href="/zh/reference/configuration">配置参考 →</a>
  <a href="https://github.com/dofy/namo">GitHub 源码 →</a>
</div>
