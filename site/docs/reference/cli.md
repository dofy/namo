# CLI manual

Run `namo <command> --help` for the full flag list of any command. Commands that take `--dir` find the agent directory as described in [Quick start](/guide/quick-start#agent-dir).

## Agent and daemon

```bash
namo                                    # welcome summary: engines, agent, daemon status
namo init [<dir>] [--id <id>] [--name "<display_name>"] [--engine <eng>] \
          [--mode native|orca-hub|orca] [--allow-user <ou_xxx>]... [--yes]
namo up [--dir <dir>] [--feishu <creds.json>] [--allow-user <ou_xxx>]...
namo mode [native|orca-hub|orca] [--bot <name|id>] [--dir <dir>]
namo status [--dir <dir>]               # local daemon and direct binding
namo doctor [--dir <dir>] [--json]      # engines, CLI tools, Feishu auth, DB, daemon, Orca
namo version
```

| Command | Description |
|---|---|
| `namo` | Welcome summary: detected engines, the current agent, and daemon status. |
| `namo init` | Guided setup for a new agent directory (default `~/namo-agents/namo`). Detects installed engines and the Feishu credentials. `--yes` accepts the detected defaults without prompts. |
| `namo up` | Run the single-process daemon: Feishu WebSocket, CardKit 2.0 cards, hot-reload, IPC, and the `wait` / `cron` poller. |
| `namo mode` | Show the mode and Orca availability, or switch mode. A running `namo up` switches live. |
| `namo status` | Ask the local daemon for its status. In direct mode, compare the configured and linked bots and check for a failed reload. |
| `namo doctor` | Check engines, CLI tools, Feishu credentials, the database, the daemon, and Orca. |
| `namo version` | Print the version. |

## Chat and messaging

```bash
# Terminal chat with live thinking, tool steps, code highlighting, and history (/help /status /reset /quit)
namo chat [--dir <dir>] [--engine <eng>] [--model <model>] ["<single-shot prompt>"]

# One-shot call to any engine; no agent directory needed
namo run <engine> [--model <model>] [--dir <workdir>] [--instance <env-id>] -- "<prompt>"

# Send a prompt to the running daemon over Unix IPC (native and orca-hub)
namo ask "<prompt>" [--chat <oc_xxx>] [--dir <dir>]

# Send a zero-token notification, image, or card to Feishu
namo send ["<markdown>"] [--image <path|img_key>] [--reply-to <om_xxx> | --chat <oc_xxx> | --open-id <ou_xxx>] [--card] [--dir <dir>]
```

- `namo chat` without a prompt opens the interactive terminal chat. With a prompt, it answers once and exits.
- `namo run` uses the env store of `--instance` so engine API keys are available, for example `namo run codex -- "review the diff"`.
- `namo send --image` accepts a local file (Namo uploads it) or an existing `img_…` key. `--card` uses the agent's card layout instead of a Markdown post.

## Cards, secrets, and quarantine

```bash
namo card preview [--phase working|done|error] [--dir <dir>] [--send --chat <oc_xxx> | --send --open-id <ou_xxx>]
namo card upload-image <path/to/image.gif> [--dir <dir>]       # prints img_v3_...

namo env set KEY=VALUE [--plain] [--instance <id>] [--dir <dir>]   # ChaCha20-Poly1305 encrypted unless --plain
namo env list [--json] [--instance <id>] [--dir <dir>]
namo env unset KEY [--instance <id>] [--dir <dir>]

namo inbox [--all] [--release <id>] [--dir <dir>]              # messages from unknown senders
```

- `namo card preview` prints the card JSON for a phase. Add `--send` to post it to a chat or user.
- `namo card upload-image` uploads an avatar and prints the key for `avatar_*` in [`[feishu.card]`](/reference/configuration#cards).
- `namo inbox` lists held messages with the sender's open_id. `--all` includes released ones. `--release <id>` asks the running daemon to answer the message.

## Triggers {#triggers}

`wait` and `cron` work in `native` mode. Triggers are stored in SQLite, and `namo up` polls them.

```bash
namo wait timer  --in 15m --prompt "Check deployment" [--chat <oc_xxx>]      # or --at <RFC3339>
namo wait gh-ci  --repo owner/repo --pr 42 --prompt "Summarize CI result"
namo wait gh-run --repo owner/repo --run-id 12345 --prompt "Report workflow status"
namo wait http   --url https://api.example.com/health --expect-status 200 [--contains "ok"] --prompt "Service is up"
namo wait file   --path /tmp/build.done --prompt "Build artifact ready"
namo wait list [--all]
namo wait cancel <wait-id>

# 5-field cron in local time; aliases: @morning @weekdays @hourly @daily @weekly
namo cron add "@morning" --prompt "Send daily standup summary" [--chat <oc_xxx>]
namo cron add "*/30 * * * *" --prompt "Check server health"
namo cron list
namo cron pause <cron-id> | resume <cron-id> | rm <cron-id>
```

| Trigger | Fires when |
|---|---|
| `wait timer` | The time passes (`--in 15m` or `--at <RFC3339>`). |
| `wait gh-ci` | The checks on a pull request finish. Needs `gh`. |
| `wait gh-run` | A GitHub Actions run finishes. Needs `gh`. |
| `wait http` | The URL returns the expected status and, with `--contains`, the text. |
| `wait file` | The file exists. |
| `cron add` | Each time the 5-field schedule matches, in local time. |

When a trigger fires, Namo runs the prompt on the agent's engine and posts the reply to `--chat`, or to the most recently active chat when `--chat` is omitted.

## Memory

```bash
namo recall ["<keyword>"] [--sender <ou_xxx>] [--since <RFC3339>] [--limit 20] [--dir <dir>]
namo memory lint [--json] [--dir <dir>]       # file count, size budget, broken links
```

## Worktree and PTY sessions

Run coding agents in the background, optionally each in its own Git worktree.

```bash
namo spawn --engine <codex|claude|agy|...> [--worktree] [--branch <name>] [--repo <dir>] --prompt "<task>"
namo ls [--json]                              # running sessions first
namo attach <id>                              # stream live output (Ctrl+C detaches)
namo steer <id> "<instruction>"               # type into the session's PTY
namo diff <id> [--file <path>]
namo pr <id> [--title "<title>"] [--draft]    # push the branch and open a PR with `gh`
namo rm <id> [--worktree]
```

- `--engine` defaults to `codex`. HTTP providers are not supported, because `spawn` needs a terminal command.
- `--worktree` honors `.worktreeinclude`.
- `namo rm --worktree` also removes the Git worktree.

## OS service

```bash
namo service install   [--dir <dir>] [--allow-user <ou_xxx>]...   # macOS launchd / Linux systemd --user
namo service status    [--dir <dir>]
namo service restart   [--dir <dir>]
namo service logs      [--dir <dir>] [-n 40]
namo service uninstall [--dir <dir>]
```

`service install` records a stable `PATH` so the service finds your engine CLIs.
