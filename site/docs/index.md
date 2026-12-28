---
layout: home
title: Namo
titleTemplate: Your Feishu/Lark bot as a local AI assistant

hero:
  name: Namo
  text: Your Feishu/Lark bot, as a local AI assistant
  tagline: One Rust binary. Bring your own local engines, persona, Markdown memory, and adaptive CardKit 2.0 cards.
  image:
    src: /images/namo-logo.webp
    alt: Namo logo
  actions:
    - theme: brand
      text: Quick start
      link: /guide/quick-start
    - theme: alt
      text: How it works
      link: /guide/how-it-works
    - theme: alt
      text: GitHub
      link: https://github.com/dofy/namo

features:
  - title: Open multi-engine harness
    details: First-class streaming for agy, claude, and codex, plus any PTY/one-shot CLI or OpenAI-compatible HTTP provider in providers.toml.
    link: /reference/configuration#providers
    linkText: Providers
  - title: One folder is one agent
    details: agent.toml, agent.md, and memory/ define everything. Save a file and Namo hot-reloads it without dropping the Feishu connection.
    link: /guide/how-it-works
    linkText: How it works
  - title: Durable triggers & worktrees
    details: Built-in SQLite wait and cron triggers, plus background coding agents in isolated Git worktrees via namo spawn.
    link: /reference/cli#triggers
    linkText: CLI manual
---

## Adaptive Feishu cards

<p class="lead">CardKit 2.0 streaming cards follow Feishu Light/Dark mode, size themselves to the content, turn Markdown tables into native tables, and support per-state PNG/GIF avatars.</p>

<img class="shot" src="/images/feishu-cards-preview.en.webp" alt="Namo Feishu CardKit 2.0 card states: working, done, and error" width="1440" height="409" loading="lazy" />

## A CLI for everything else

<p class="lead">Guided <code>namo init</code>, terminal chat with thinking and tool steps, one-shot engine calls, and background coding agents in Git worktrees.</p>

<img class="shot narrow" src="/images/cli-preview.webp" alt="Namo CLI welcome screen and terminal chat" width="1000" height="1000" loading="lazy" />

<div class="links">
  <a href="/guide/quick-start">Install Namo →</a>
  <a href="/guide/how-it-works">How it works →</a>
  <a href="/reference/configuration">Configuration reference →</a>
  <a href="https://github.com/dofy/namo">Source on GitHub →</a>
</div>
