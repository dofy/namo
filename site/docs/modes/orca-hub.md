# orca-hub mode

In `orca-hub` mode, one Feishu bot becomes a remote control for every [Orca](https://orca.dev) project, session, and bot on your machine. Namo keeps the Feishu connection and renders the streaming cards. Each turn runs in the Orca session or bot that you select, and the messages stay in sync with `Orca.app`.

```toml
[agent]
mode = "orca-hub"      # alias: hub

[orca]
launch = "serve"       # when no Orca is running: serve | desktop | none
# bot_agent = "codex"  # default agent for /new
```

Or switch a running daemon: `namo mode orca-hub`, `/mode orca-hub` in Feishu, or "switch to orca-hub".

<img class="shot" src="/images/orca-hub-preview.en.webp" alt="Orca Hub: zero-token routing and switch-and-ask" width="1440" height="540" />

## How routing works

1. Namo connects to the local Orca runtime over its Unix socket RPC. It attaches to `Orca.app` or `orca serve` if one is running, and otherwise follows `[orca].launch`.
2. Hub commands (`/projects`, `/use`, `/bot`, …) and short natural-language requests are handled by Namo. They cost no tokens.
3. After you select a target, ordinary messages go to that Orca session or bot. Replies stream back as Namo cards.

`[access]` still applies: only allowlisted users and chats reach Orca, and unknown senders go to quarantine.

## Chat commands

| Command | Natural language examples | Action |
|---|---|---|
| `/help`, `/?` | | Show the command list. |
| `/projects`, `/p` | "list projects", "有哪些项目" | List Orca projects and active workspaces. |
| `/sessions [filter]`, `/s` | "list sessions", "有哪些会话" | List chat sessions, most recent first. |
| `/bots`, `/b` | "list bots", "有哪些 bot" | List Orca bots. |
| `/use <n\|session_id>` | "switch to session 3", "切到第五个会话" | Select a session and preview its context. |
| `/bot <name\|n>` | "switch to PM", "找 Engineer 聊" | Talk to an Orca bot in its Home Chat. |
| `/new <project\|n> [agent]` | "在 namo 新建会话" | Create a chat session in a project and select it. |
| `/history [n]`, `/h` | "show history", "看看最近记录" | Show recent messages (default 8, max 30). |
| `/status` | "当前在哪个会话" | Show mode, Orca status, the selected session or bot, its agent and model. Missing fields show `unknown`. A bot default is labeled separately. |
| `/mode …` | "switch to native" | Switch mode. See [Switch modes](./#switch-modes). |

## Tips

- A verified `/mode orca` that inherits this chat’s bot gets a receipt here, not an extra DM. Other changes to the mode or configured bot outside a verified chat switch send a [private alert to the paired owner](./#owner-alerts). `/bot` and `/use` only change this chat’s target.
- **Numbers start at 1.** `/bot 2`, `/use 2` and `/new 2` use the numbers from `/bots`, `/sessions` and `/projects`, respectively. “Switch to 2” uses the last bot or session list shown in this chat, including any filter. For zero, an out-of-range number or an empty list, Hub replies once without switching or forwarding the message.
- **Choose a bot by name.** If “switch to Engineer” matches several bots, Hub gives a command for each match, such as `/bot Engineer Freefall` or `/bot Engineer AGY`. It uses bot IDs for duplicate names and never renumbers the matches.
- **Switch and ask in one message.** "switch to PM, how is the release going?" selects the bot and sends the question.
- Orca can send messages only to `chat` sessions. For a terminal session, use `/new <project>` to open a chat session.
- Natural-language routing accepts only short single-line messages without URLs or code, so normal conversation is not intercepted.
- `namo ask` and `namo inbox` work in this mode. `wait` and `cron` triggers, `agent.md`, and `memory/` do not.
- Card settings in `[feishu.card]` apply here as in `native` mode.
