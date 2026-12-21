# Run modes

Namo runs one Feishu/Lark bot in one of three modes. All three use the same bot credentials. Set `[agent].mode` in `agent.toml`, or switch while `namo up` is running.

<img class="shot" src="/images/runtime-modes.en.webp" alt="Namo runtime modes: native, orca-hub, orca" width="1440" height="890" />

## Compare

| | [`native`](./native) (default) | [`orca-hub`](./orca-hub) | [`orca`](./orca) |
|---|---|---|---|
| Feishu connection and cards | Namo | Namo | Orca |
| Agent turn runs in | Namo engines (`agy`, `claude`, `codex`, providers) | Selected Orca session or bot | One Orca bot |
| `agent.md` and `memory/` | Used | Not used | Not used |
| Access control | `[access]` allowlist and quarantine | `[access]` allowlist and quarantine | Orca pairing (`pair <code>`) |
| `wait` / `cron` triggers | Yes | No | No |
| `namo ask`, `namo inbox` | Yes | Yes | No |
| `/status` | Engine, model and source | Selected agent and model, or `unknown` | Configured and linked bots; any reload mismatch |
| Other chat commands | `/engine` `/model` `/reset` | `/projects` `/sessions` `/bots` `/use` `/bot` `/new` `/history` | Orca's own, plus verified `/mode` |

## Which mode to use

- **[`native`](./native)**: you want Namo to be the assistant, using your local engines, persona, and memory.
- **[`orca-hub`](./orca-hub)**: you use [Orca](https://orca.dev) and want one Feishu bot as a remote control for all Orca projects, sessions, and bots. Namo renders the cards. Messages stay in sync with `Orca.app`.
- **[`orca`](./orca)**: you want Orca's own Feishu experience (its cards, approval buttons, and threads) for one Orca bot. Namo connects the bot to Orca and then only monitors it.

## Switch modes {#switch-modes}

From the CLI:

```bash
namo mode                       # show the current mode and Orca availability
namo mode orca-hub              # write [agent].mode; a running `namo up` switches live
namo mode orca --bot PM         # hand the bot to one Orca bot and save [orca].bot_id
namo mode native
```

From Feishu, with a command or plain language. Namo handles mode commands without tokens, but in direct mode Orca can still pass the message to the bot. [Switch to Hub before using `/bot`](./orca#direct-commands).

| Command | Natural language examples |
|---|---|
| `/mode` | "what mode is this", "现在是什么模式" |
| `/mode native` | "switch to native", "切回原生模式" |
| `/mode orca-hub` | "switch to orca-hub", "切到 orca-hub" |
| `/mode orca [bot]` | "switch to orca Engineer", "切到 orca 模式" |

`mode` also accepts the aliases `agent` (for `native`) and `hub` (for `orca-hub`) in `agent.toml`.

### Owner alerts {#owner-alerts}

On startup and reload, Namo compares `[agent].mode` and `[orca].bot_id` with the last running configuration in the instance’s `namo.db`. The first run and unchanged restarts send nothing.

A verified Feishu mode switch gets a receipt in the chat, not an extra DM. Namo records the source, sender’s `open_id`, chat and old and new values for the last confirmed switch. This covers only the matching change, including a bot inherited from Hub. A failed or rolled-back switch cannot silence later alerts.

Other changes send one Feishu DM to the app’s paired owner with the instance, time, and old and new modes and bot names and IDs.

A matching allowed CLI audit entry adds the command and parent process name, never arguments or the approval reason. Otherwise the message says `no matching change record`. If Namo cannot verify the owner or confirm delivery, it logs an error and keeps running without resending.

### Rollback {#rollback}

Before switching to an Orca mode, Namo checks that Orca is available. If the switch fails, Namo tries to restore the previous mode. If a config reload fails to sync an existing direct connection, Namo keeps the live binding. Check `namo status` or `namo doctor`.

### How Namo finds Orca {#find-orca}

Namo always attaches to a running Orca first (`Orca.app` or `orca serve`). When none is running, `[orca].launch` decides what happens: `serve` (default) starts `orca serve`, `desktop` opens `Orca.app`, and `none` fails the switch. See [Orca options](/reference/configuration#orca).
