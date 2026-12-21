---
layout: home
title: Namo
titleTemplate: Your Feishu/Lark bot as a local AI assistant

hero:
  name: Namo
  text: Your Feishu/Lark bot, as a local AI assistant
  tagline: One Rust binary. Run your own engines, or route the same bot to any Orca project, session, or bot.
  image:
    src: /images/namo-logo.webp
    alt: Namo logo
  actions:
    - theme: brand
      text: Quick start
      link: /guide/quick-start
    - theme: alt
      text: Run modes
      link: /modes/
    - theme: alt
      text: GitHub
      link: https://github.com/dofy/namo

features:
  - title: native
    details: Namo is the assistant. Your local engines (agy, claude, codex, any CLI or HTTP provider), your persona in agent.md, and your Markdown memory. wait and cron triggers included.
    link: /modes/native
    linkText: Default mode
  - title: orca-hub
    details: One Feishu bot as a remote control for every Orca project, session, and bot. Zero-token commands, switch-and-ask in one message, Namo streaming cards.
    link: /modes/orca-hub
    linkText: Route to Orca
  - title: orca
    details: Hand the bot to one Orca bot and get Orca's own Feishu experience, with its cards, approval buttons, and threads. Namo connects it and then only monitors.
    link: /modes/orca
    linkText: Hand off to Orca
---

## Adaptive Feishu cards

<p class="lead">CardKit 2.0 streaming cards follow Feishu Light/Dark mode, size themselves to the content, turn Markdown tables into native tables, and support per-state PNG/GIF avatars.</p>

<img class="shot" src="/images/feishu-cards-preview.en.webp" alt="Namo Feishu CardKit 2.0 card states: working, done, and error" width="1440" height="409" loading="lazy" />

## A CLI for everything else

<p class="lead">Guided <code>namo init</code>, live mode switching, terminal chat with thinking and tool steps, one-shot engine calls, and background coding agents in Git worktrees.</p>

<img class="shot narrow" src="/images/cli-preview.webp" alt="Namo CLI welcome screen, mode switch, and terminal chat" width="1000" height="1000" loading="lazy" />

## Three modes, one bot

<p class="lead">All three modes use the same Feishu bot credentials. Switch with <code>/mode …</code> in Feishu, in plain language, or with <code>namo mode …</code>. A failed switch rolls back automatically.</p>

<img class="shot" src="/images/runtime-modes.en.webp" alt="Namo runtime modes: native, orca-hub, orca" width="1440" height="890" loading="lazy" />

<div class="links">
  <a href="/guide/quick-start">Install Namo →</a>
  <a href="/modes/">Compare the run modes →</a>
  <a href="/reference/configuration">Configuration reference →</a>
  <a href="https://github.com/dofy/namo">Source on GitHub →</a>
</div>
