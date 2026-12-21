# native mode

`native` is the default mode. Namo itself is the assistant: it owns the Feishu connection, runs each turn on a local engine, and renders the streaming cards.

```toml
[agent]
mode = "native"
engine = "agy"     # agy | claude | codex | opencode | gemini | any provider id
```

## Message flow

From the Feishu WebSocket through access control, routing, and context assembly to the streaming card:

<img class="shot" src="/images/architecture-flow.en.webp" alt="Feishu / Lark ⇄ Namo ⇄ Agent message flow" width="2000" height="2049" loading="lazy" />

1. The pure-Rust Feishu WebSocket client (`pbbp2`) receives `im.message.receive_v1`.
2. `[access]` checks the sender and chat. Unknown senders go to quarantine when `quarantine_unknown = true`. In groups, the bot answers only when mentioned if `require_mention_in_group = true`.
3. Rapid messages from the same sender are merged (`coalesce_ms`). Attachments are downloaded when `download_attachments = true`.
4. Namo builds the context from `agent.md`, the `memory/` files, and the chat session, then runs the engine.
5. The reply streams into a CardKit 2.0 card with thinking, tool steps, and stats.

## Engines

| Engine | Driver |
|---|---|
| `agy`, `claude` | stream-json NDJSON. `warm_session = true` keeps a warm engine process between turns. |
| `codex` | `codex exec --json` |
| `opencode`, `gemini`, other CLIs | PTY or one-shot command |
| HTTP providers | OpenAI-compatible chat completions with SSE or plain JSON |

Add your own engines in `~/.namo/providers.toml`. See [Providers](/reference/configuration#providers).

When a reply references a local image, as a Markdown image or a generated file, Namo uploads it to Feishu so it shows in the chat. This works with every engine.

## Persona and memory

- `agent.md` holds the persona and rules. Namo hot-reloads it on save.
- `memory/` holds Markdown files. Namo injects them into the context within a size budget of 24 KB and 250 lines. Run `namo memory lint` to see the totals and any broken links.
- `namo recall "<keyword>"` searches both the memory files and the recorded chat history.

## Triggers

`native` mode runs durable triggers stored in SQLite. `namo up` polls them and posts the result to Feishu:

```bash
namo wait timer --in 15m --prompt "Check deployment"
namo wait gh-ci --repo owner/repo --pr 42 --prompt "Summarize CI result"
namo cron add "@morning" --prompt "Send daily standup summary"
```

See the [CLI manual](/reference/cli#triggers) for all trigger types.

## Chat commands

These cost no tokens. Namo handles them before the engine sees the message.

| Command | Action |
|---|---|
| `/status` | Show mode, engine, model and source, turn count, card settings, and working directory. |
| `/engine <name>` | Use another engine for this chat (`agy`, `claude`, `codex`, or a provider). |
| `/model <name\|default>` | Set or reset the model for this chat. |
| `/reset`, `/new` | Clear the session for this chat. |
| `/mode …` | Switch mode. See [Switch modes](./#switch-modes). |

Namo uses this chat’s `/model` override first, then `[agent].model`, then the engine default (`unknown` if unnamed). If the engine reports a model when the session starts, `/status` shows it first. A different requested model stays visible alongside it.

Changing the mode or configured Orca bot outside a verified chat switch triggers a [private alert to the paired owner](./#owner-alerts). A chat’s `/engine` or `/model` override does not.

## From the terminal

- `namo chat` opens a terminal chat with the same agent, engine, and persona.
- `namo ask "<prompt>"` sends a prompt to the running daemon over Unix IPC, and the reply goes to Feishu.
- `namo send "<markdown>"` posts a zero-token notification, image, or card.
