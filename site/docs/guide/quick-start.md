# Quick start

This page takes you from nothing to a Feishu/Lark bot that answers with your local AI engine. It takes about ten minutes.

You need:

- macOS or Linux.
- At least one engine CLI installed and signed in, for example `agy`, `claude`, or `codex`. You can also use any other CLI or an OpenAI-compatible HTTP endpoint. See [Providers](/reference/configuration#providers).
- Permission to create an app in the Feishu Open Platform or the Lark Developer Console.

## 1. Install Namo {#install}

### Homebrew (recommended) {#homebrew}

Works on macOS and Linux.

```bash
brew install dofy/tap/namo
brew upgrade namo        # later
```

### Release binary {#release-binary}

Each [GitHub Release](https://github.com/dofy/namo/releases) has a tarball for these targets:

| Target | Platform |
|---|---|
| `aarch64-apple-darwin` | macOS on Apple silicon |
| `x86_64-apple-darwin` | macOS on Intel |
| `x86_64-unknown-linux-gnu` | Linux x86_64 |
| `aarch64-unknown-linux-gnu` | Linux ARM64 |

Download the archive and `SHA256SUMS.txt`, check the checksum, and put `namo` on your `PATH`:

```bash
TAG=v%NAMO_VERSION%
TARGET=aarch64-apple-darwin      # pick your target from the table
BASE=https://github.com/dofy/namo/releases/download/$TAG

curl -LO "$BASE/namo-$TAG-$TARGET.tar.gz"
curl -LO "$BASE/SHA256SUMS.txt"
shasum -a 256 --check --ignore-missing SHA256SUMS.txt   # Linux: sha256sum --check --ignore-missing

tar -xzf "namo-$TAG-$TARGET.tar.gz"
mkdir -p ~/.local/bin && mv "namo-$TAG-$TARGET/namo" ~/.local/bin/namo
```

### From source {#from-source}

Needs Rust 1.85 or later.

```bash
git clone https://github.com/dofy/namo.git && cd namo
cargo build --release
mkdir -p ~/.local/bin && ln -sf "$PWD/target/release/namo" ~/.local/bin/namo
```

Check the install:

```bash
namo version
namo            # welcome summary: detected engines, agent, daemon status
```

## 2. Connect Feishu / Lark {#connect-feishu}

Namo uses the bot's long connection (WebSocket), so you do not need a public URL or a callback server.

1. In the [Feishu Open Platform](https://open.feishu.cn/app) (or the [Lark Developer Console](https://open.larksuite.com/app)), create a custom app and enable the **Bot** capability.
2. Under **Events & Callbacks**, select **Long Connection (WebSocket)** and subscribe to `im.message.receive_v1`.
3. Grant these permissions:

   ```text
   im:message
   im:message:send_as_bot
   im:message:readonly
   im:message.p2p_msg:readonly
   im:message.group_at_msg:readonly
   im:chat:readonly
   im:resource
   cardkit:card:read
   cardkit:card:write
   application:application.bot:readonly
   ```

4. Publish an app version. Permission changes take effect only after you publish.
5. Save the app credentials to `~/.namo/feishu-creds.json` and make the file private:

   ```bash
   mkdir -p ~/.namo
   cat > ~/.namo/feishu-creds.json <<'JSON'
   { "app_id": "cli_xxxxxxxxxxxx", "app_secret": "xxxxxxxxxxxxxxxxxxxxxxxx" }
   JSON
   chmod 600 ~/.namo/feishu-creds.json
   ```

::: tip Lark
For a Lark (larksuite.com) app, set `domain = "lark"` in the `[feishu]` table of `agent.toml`. The default is `feishu` (open.feishu.cn).
:::

## 3. Create your first agent {#first-agent}

One folder is one agent. `namo init` creates it, detects installed engines, and reads the Feishu bot name:

```bash
namo init
```

Or run it without prompts:

```bash
namo init ~/namo-agents/mimi --name "🍯 MiMi" --engine agy --mode native --allow-user ou_xxx --yes
```

The result:

```text
~/namo-agents/mimi/
├── agent.toml   # mode, engine, access, Feishu, card, and Orca settings (hot-reloaded)
├── agent.md     # persona and rules (hot-reloaded, native mode)
├── memory/      # Markdown memory injected within a size budget (native mode)
└── assets/      # optional PNG/GIF avatars
```

A minimal `agent.toml`:

```toml
[agent]
id = "mimi"
display_name = "🍯 MiMi"
mode = "native"
engine = "agy"

[access]
allow_users = ["ou_xxxxxxxx"]   # your app-specific Feishu open_id
require_mention_in_group = true
quarantine_unknown = true

[feishu]
credentials = "~/.namo/feishu-creds.json"
domain = "feishu"
```

::: tip Find your open_id
Open IDs are specific to each app. Leave `allow_users` empty at first, message the bot, and run `namo inbox`. The quarantined message shows your `ou_…` open_id. Add it to `allow_users`, or release the message with `namo inbox --release <id>` while `namo up` runs.
:::

Store engine API keys in the encrypted per-agent store instead of your shell profile:

```bash
namo env set ANTHROPIC_API_KEY=... --dir ~/namo-agents/mimi
```

See the [configuration reference](/reference/configuration) for every key.

## 4. Check and run {#run}

```bash
namo doctor --dir ~/namo-agents/mimi             # engines, Feishu auth, DB, Orca
namo up --dir ~/namo-agents/mimi                 # run in the foreground
```

Send the bot a private message. A streaming card appears and fills in as the engine answers.

When it works, install it as a background service:

```bash
namo service install --dir ~/namo-agents/mimi    # launchd on macOS, systemd --user on Linux
namo service logs --dir ~/namo-agents/mimi -n 40
```

Edit `agent.toml` or `agent.md` at any time. Namo hot-reloads them without dropping the Feishu connection.

## 5. Switch modes (optional) {#switch-modes}

```bash
namo mode                       # show the current mode and Orca availability
namo mode orca-hub              # write [agent].mode; a running `namo up` switches live
namo mode orca --bot PM         # hand the bot to one Orca bot and save [orca].bot_id
namo mode native
```

In Feishu, send `/mode orca-hub` or say "switch to orca-hub". Read [Run modes](/modes/) to choose.

<img class="shot narrow" src="/images/cli-preview.webp" alt="Namo CLI welcome, mode switch, and terminal chat" width="1000" height="1000" loading="lazy" />

## How Namo finds the agent directory {#agent-dir}

When you omit `--dir`, Namo uses the first match:

1. `$NAMO_AGENT_DIR`
2. `./agent.toml` in the current directory
3. The only agent in `~/namo-agents/`

Global state (credentials, providers, encrypted env, master key) lives in `~/.namo`. Set `NAMO_HOME` to move it.

## Next steps

- [Run modes](/modes/): pick `native`, `orca-hub`, or `orca`.
- [Configuration](/reference/configuration): cards, avatars, access control, providers.
- [CLI manual](/reference/cli): `chat`, `run`, `send`, `wait`, `cron`, `spawn`, and more.
- [FAQ & troubleshooting](/faq)
