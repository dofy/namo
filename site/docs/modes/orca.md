# orca mode

In `orca` mode, Namo hands your Feishu bot to one Orca bot. You get Orca's own Feishu experience: its cards, approval buttons, and threads. Namo connects the bot to Orca, then only monitors the connection.

```toml
[agent]
mode = "orca"

[orca]
# bot_id = ""              # the Orca bot to bind (also set by `namo mode orca --bot`)
disconnect_on_stop = true  # disconnect Orca's Lark connection when namo up stops
```

Or switch a running daemon: `namo mode orca --bot PM`, `/mode orca PM` in Feishu, or "switch to orca PM".

## Which Orca bot

When `bot_id` is unset, Namo picks the Orca bot in this order:

1. A bot already linked to the same Feishu `app_id`.
2. A bot whose name matches `display_name` or `id` in `[agent]`.
3. Otherwise Namo creates a bot. It uses `[orca].bot_agent` if set.

`namo mode orca --bot <name|id>` binds a specific bot and saves `[orca].bot_id`.

## Pairing {#pairing}

The first time Namo links a new `app_id`, Orca asks for an ownership check. Send `pair <code>` in a private chat with the bot.

- When you switch with `/mode orca` in Feishu, Namo posts the code in that chat.
- When you switch from the CLI, the `namo up` log prints the code.

## What still works

- `/mode` stays available. Namo reads it from the Orca bot chat, so you can switch back to `native` or `orca-hub` at any time.
- Namo checks the Orca runtime and the Feishu connection every `poll_interval_secs` (default 15).
- With `disconnect_on_stop = true`, stopping `namo up` or switching mode disconnects Orca's Lark connection and frees the bot for the next mode.

Not available in this mode: `agent.md`, `memory/`, `[access]` (Orca pairing replaces it), `[feishu.card]`, `wait` / `cron`, `namo ask`, and `namo inbox`.

## Headless macOS

On a Mac you reach over SSH, set `use_orcad = true` to run the pure-Node `orcad` runtime instead of `Orca.app`. See [Orca options](/reference/configuration#orca).
