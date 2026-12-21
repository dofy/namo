---
layout: home
title: Namo
titleTemplate: 把飞书/Lark 机器人变成本地 AI 助手

hero:
  name: Namo
  text: 把飞书/Lark 机器人变成你的本地 AI 助手
  tagline: 一个 Rust 二进制文件。跑你自己的引擎，或把同一个机器人路由到任意 Orca 项目、会话或 Bot。
  image:
    src: /images/namo-logo.webp
    alt: Namo 标志
  actions:
    - theme: brand
      text: 快速开始
      link: /zh/guide/quick-start
    - theme: alt
      text: 运行模式
      link: /zh/modes/
    - theme: alt
      text: GitHub
      link: https://github.com/dofy/namo

features:
  - title: native
    details: Namo 自己当助手。使用本机引擎（agy、claude、codex、任意 CLI 或 HTTP provider）、agent.md 里的人格设定和 Markdown 记忆，支持 wait 与 cron 触发器。
    link: /zh/modes/native
    linkText: 默认模式
  - title: orca-hub
    details: 用一个飞书机器人远程操控所有 Orca 项目、会话和 Bot。指令零 token，一句话切换并发问，卡片由 Namo 流式渲染。
    link: /zh/modes/orca-hub
    linkText: 路由到 Orca
  - title: orca
    details: 把机器人交给某个 Orca Bot，使用 Orca 原生的飞书体验（它自己的卡片、审批按钮和话题）。Namo 接好之后只负责监控。
    link: /zh/modes/orca
    linkText: 移交给 Orca
---

## 自适应飞书卡片

<p class="lead">CardKit 2.0 流式卡片跟随飞书浅色/深色模式，按内容自动调整宽度，把 Markdown 表格转成原生表格，支持按状态切换 PNG/GIF 头像。</p>

<img class="shot" src="/images/feishu-cards-preview.zh-CN.webp" alt="Namo 飞书 CardKit 2.0 卡片状态：处理中、完成、出错" width="1440" height="416" loading="lazy" />

## 其余的事交给 CLI

<p class="lead">引导式 <code>namo init</code>、实时切换模式、带思考过程和工具步骤的终端对话、单次调用任意引擎，以及在 Git worktree 里运行的后台编码 Agent。</p>

<img class="shot narrow" src="/images/cli-preview.webp" alt="Namo CLI 欢迎屏、模式切换与终端对话" width="1000" height="1000" loading="lazy" />

## 一个机器人，三种模式

<p class="lead">三种模式共用同一套飞书机器人凭据。在飞书里发 <code>/mode …</code>、直接说，或用 <code>namo mode …</code> 切换。切换失败自动回退。</p>

<img class="shot" src="/images/runtime-modes.zh-CN.webp" alt="Namo 运行模式：native、orca-hub、orca" width="1440" height="890" loading="lazy" />

<div class="links">
  <a href="/zh/guide/quick-start">安装 Namo →</a>
  <a href="/zh/modes/">对比运行模式 →</a>
  <a href="/zh/reference/configuration">配置参考 →</a>
  <a href="https://github.com/dofy/namo">GitHub 源码 →</a>
</div>
