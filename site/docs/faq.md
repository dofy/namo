# FAQ & troubleshooting

Start with `namo doctor --dir <agent-dir>`. It checks engines, CLI tools, Feishu credentials, the database, the daemon, and Orca, and it prints what is missing.

## The bot does not reply

Check these in order:

1. **The app is published.** In the Feishu Open Platform, publish a new app version after you change permissions or events.
2. **Long connection is on.** Under **Events & Callbacks**, select **Long Connection (WebSocket)** and subscribe to `im.message.receive_v1`.
3. **Permissions are granted.** Compare with the list in [Quick start](/guide/quick-start#connect-feishu).
4. **`namo up` is running.** Run it in the foreground to see errors, or check `namo service status` and `namo service logs -n 40`.
5. **You are allowed.** If your open_id is not in `allow_users`, the message goes to quarantine. Run `namo inbox`.
6. **In a group, mention the bot.** With `require_mention_in_group = true`, the bot ignores group messages that do not mention it.

## How do I find my open_id?

Open IDs are different for each Feishu app, so an ID from another app does not work. Message the bot once, then run `namo inbox`. The `sender=ou_…` value is your open_id for this app. Add it to `[access].allow_users`. Namo hot-reloads the file.

## I use Lark, not Feishu

Set `domain = "lark"` in `[feishu]`. Namo then uses open.larksuite.com. Create the app in the Lark Developer Console.

## The service cannot find my engine

`namo service install` records the `PATH` at install time. If you install an engine later, or it lives in a directory that was not on `PATH`, run `namo service install --dir <agent-dir>` again, then `namo service restart`.

Also check that the engine is signed in for the same user that runs the service. Store API keys with `namo env set` so the service sees them.

## Cards do not stream

Streaming needs CardKit 2.0 and the `cardkit:card:read` and `cardkit:card:write` permissions. Without them, set `[feishu.card].mode = "patch"` or `"plain"`. Use `namo card preview --send --open-id ou_xxx` to test the card layout.

## My HTTP gateway returns 400 or 422

Some OpenAI-compatible gateways reject `stream_options`. Namo retries once without it when the error names `stream_options` or `include_usage`. To skip the failed first request, set `stream_options = false` on the provider. See [Providers](/reference/configuration#providers).

## A switch to orca-hub or orca rolls back

Namo rolls back when it cannot reach Orca. Check that:

- Orca is running (`Orca.app` or `orca serve`), or `[orca].launch` is `serve` or `desktop`, not `none`.
- The `orca` CLI is on `PATH`, or `[orca].binary` points to it.
- On a headless Mac over SSH, `use_orcad = true` is set.

The chat shows the error from the failed switch.

## orca mode asks for a pairing code

The first time Namo links a new `app_id`, send `pair <code>` in a private chat with the bot. When you switched from Feishu, Namo posts the code in that chat. When you switched from the CLI, the `namo up` log shows it. See [orca mode](/modes/orca#pairing).

## In orca-hub, my message did not reach the session

Orca can send messages only to `chat` sessions. For a terminal session, run `/new <project>` to open a chat session. Use `/status` to see the selected target.

## Where does Namo keep its data?

| Path | Contents |
|---|---|
| Agent directory | `agent.toml`, `agent.md`, `memory/`, `assets/` |
| `~/.namo/providers.toml` | Custom engines |
| `~/.namo/feishu-creds.json` | Feishu app credentials (default path) |
| `~/.namo/master.key` | Key for the encrypted env store |
| `~/.namo/instances/<id>/` | `namo.db` (SQLite), `daemon.sock`, `attachments/`, `env.json` |

Set `NAMO_HOME` to move `~/.namo`.

## How do I upgrade?

```bash
brew upgrade namo
namo service restart --dir <agent-dir>
```

For a release binary, replace the file and restart the service. Release notes are in the [Changelog](/changelog).

## How do I uninstall?

```bash
namo service uninstall --dir <agent-dir>
brew uninstall namo
rm -rf ~/.namo        # optional: credentials, env store, and history
```

## Where is the old web UI?

The TypeScript and web UI version (`v0.10.0`) is archived at tag [`v0.10.0`](https://github.com/dofy/namo/releases/tag/v0.10.0) and branch `legacy-v0.10`. Namo 2 has no web UI.
