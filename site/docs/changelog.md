# Changelog

Full notes, assets, and checksums for each version are on [GitHub Releases](https://github.com/dofy/namo/releases). The current version is **v%NAMO_VERSION%**.

## v2.1.0 {#v2-1-0}

[Release notes](https://github.com/dofy/namo/releases/tag/v2.1.0)

- Remove runtime `mode` switching (`namo mode`, `namo init --mode`, `[agent].mode`, `/mode`) and all Orca / Orca Hub integration (`[orca]`, RPC bridge, direct handoff).
- Focus Namo on its single-process native runtime: local engines, `agent.md`, Markdown memory, adaptive CardKit 2.0 cards, `wait`/`cron` triggers, and `namo spawn` worktrees.
- Update READMEs, CLI docs, and the website to reflect the simplified architecture.

## v2.0.8 {#v2-0-8}

[Release notes](https://github.com/dofy/namo/releases/tag/v2.0.8)

- Forward Admin Console config-review card decisions (approve / reject) from Feishu with `[feishu.config_review]`.
- Show each session's model in `/status`, flag binding drift and alert the paired owner.
- Guard agent control-plane commands behind owner approval, and retry staged Feishu WebSocket handshakes.
- Fix a hot-reload loop on Linux, plus Orca Hub fixes for bot numbering, natural-language switching and direct `/status`.

## v2.0.7 {#v2-0-7}

[Release notes](https://github.com/dofy/namo/releases/tag/v2.0.7)

- Add the `orca` and `orca-hub` run modes with live `/mode` switching and automatic rollback.
- Switch modes, sessions, and Orca bots in plain language, for example "switch to PM, how is the release going?".

## v2.0.6 {#v2-0-6}

[Release notes](https://github.com/dofy/namo/releases/tag/v2.0.6)

- Upload images that a reply references to Feishu, for every engine.
- Complete the reference for adaptive cards, avatars, and providers.

## v2.0.5 {#v2-0-5}

[Release notes](https://github.com/dofy/namo/releases/tag/v2.0.5)

- Stream HTTP provider responses, and support gateways that reject `stream_options`.

## v2.0.4 {#v2-0-4}

[Release notes](https://github.com/dofy/namo/releases/tag/v2.0.4)

- Adaptive card width, native Feishu tables, and flexible avatar layout.

## v2.0.3 {#v2-0-3}

[Release notes](https://github.com/dofy/namo/releases/tag/v2.0.3)

- Welcome screen, guided `namo init`, and the interactive terminal chat UI.

## v2.0.2 {#v2-0-2}

[Release notes](https://github.com/dofy/namo/releases/tag/v2.0.2)

- Transparent Feishu avatars, more robust card delivery, and cron in local time.

## v2.0.1 {#v2-0-1}

[Release notes](https://github.com/dofy/namo/releases/tag/v2.0.1)

- First Homebrew release (`brew install dofy/tap/namo`), stable service `PATH`, and the release workflow.

## Older versions

The TypeScript and web UI line ended at [`v0.10.0`](https://github.com/dofy/namo/releases/tag/v0.10.0). See [all releases](https://github.com/dofy/namo/releases).
