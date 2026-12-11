# Release notes

## 0.10.0 — 2026-12-11

- Claude Code tasks can create and manage scheduled tasks. Codex and Claude Code
  can use the same scoped host tools for GitHub, verified Git pushes and other
  configured capabilities.
- A follow-up message can join an active task without requiring a separate stop
  message. Newly bound amendments receive their own acceptance reaction, and
  the reaction varies between messages.
- Scheduled Claude tasks can edit authorized repositories and request a host
  push. Push requests require a full expected remote commit SHA so a stale or
  uncertain remote state cannot be mistaken for a successful update.
- Feishu replies render HTML break tags as line breaks outside code spans and
  fenced code blocks.
- Existing background services need a receiver restart for this upgrade.
  Follow the [offline upgrade procedure](operations.md#installation-upgrades-and-rollback).

## 0.9.0 — 2026-12-04

- Claude and Codex tasks can send generated images as Feishu image messages
  and other files as attachments automatically.
- Namo reads quoted messages as context. When someone sends material on its
  own in a direct chat or mentions Namo with it in a group, Namo waits briefly
  for instructions before responding. Unmentioned group uploads stay silent.
- Task results arrive as separate replies. Expand the original card to see
  recorded steps and their completion times. Send “停止” to stop a running task.
- When Claude rejects a session because its context is too long, the next task
  starts a fresh session with bounded historical excerpts.
- Existing background services require a receiver restart for this upgrade.
  Follow the [offline upgrade procedure](operations.md#installation-upgrades-and-rollback).

## 0.8.1 — 2026-12-01

- When a Feishu task completes, Namo updates the original progress card with
  the result. Namo measures the serialized request body and adds continuation
  cards when the result exceeds Feishu's limits.
- When you mention Namo in a group topic, it reads the visible root message and
  up to 20 earlier replies as context and answers in the same topic.
- Updating an existing background service requires a receiver restart. Follow
  the [offline upgrade procedure](operations.md#installation-upgrades-and-rollback).

## 0.8.0 — 2026-11-27

- The workbench can be accessed remotely through an explicitly configured
  HTTPS reverse proxy. Run `namo ui --remote-guide` for setup instructions.
- Set a model for each executor and configure Claude Code from `namo config`.
  Both the terminal and workbench show update controls for supported CLI
  installations. The receiver waits for an idle task queue before applying
  automatic updates to Codex or native Claude Code.
- Claude Code can review private GitHub pull requests at fixed revisions and
  search JavaScript and TypeScript syntax trees during review.
- Reply to a paused schedule's notification to resume it.
- Upgrading an existing 0.7.1 background service requires an idle queue.
  Follow the [offline upgrade procedure](operations.md#installation-upgrades-and-rollback)
  to stop the receiver, switch its runtime and start it again.

## 0.7.1 — 2026-11-24

- The local workbench stays available when a configured working directory is
  missing, so the directory can be repaired from Settings.
- Foreground tasks and background model calls share daily turn accounting.
  Completed runs clear their reservations while retaining the recorded usage.
- GitHub check polling skips waits that are already settled.
- CI builds and tests on Node.js 26. The CLI supports Node.js 24.15 and newer.
  Installing this update for an existing background service requires a receiver
  restart.

## 0.7.0 — 2026-11-18

- Ordinary tasks can read local files unless explicitly blocked and can write
  to authorized directories and the system temporary directory. Namo's own
  configuration, data and isolated login remain protected.
- Local toolchains can access their installed binaries and runtime libraries.
  Admitted users may read other applications' credentials unless those paths
  are explicitly denied; admit only trusted users.

## 0.4.1 — 2026-10-30

- Clarify the MCP connection editor with separate connection, authorization and
  access sections, and a clearer OAuth permission selection.
- Present localized authorization success and failure pages while retaining
  the existing callback and content security protections.

## 0.4.0 — 2026-10-30

- Create and manage one-time reminders and daily or weekly tasks in a Feishu
  private chat. The local workbench lists schedules and their states, frequency,
  owners and next trigger times; changes are made through Feishu commands.
- Triggers use the existing durable task and delivery queues, recheck access,
  coalesce missed occurrences and avoid replaying uncertain deliveries.
- Stopped upgrades migrate the existing database from schema 13 to 14 after a
  verified backup. Cross-schema rollback is not supported.

## 0.3.2 — 2026-10-28

- Service and personal model settings share an accessible dropdown with explicit
  inheritance and manual model ID entry. Service settings are labelled as defaults
  for the whole service; personal overrides take priority for new tasks.
- Personal settings show the effective model and its source separately from unsaved
  changes. Unapplied or unavailable service configuration is not reported as active.
  Codex defaults are resolved when a task starts, not inferred from recommendations.

## 0.3.1 — 2026-10-28

- Fix MCP requests on Node 24 by using the same Undici implementation for fetch
  and its DNS-filtering connection agent. Regressions verify the actual rejection
  reason for mixed public/private DNS answers, including native Request inputs.
- Includes all 0.3.0 improvements below.

## 0.3.0 — 2026-10-28

- Code review reads paginated patches and surrounding source at fixed revisions.
  Reports separate reading coverage from reviewed evidence and explain validation limits.
- Feishu task replies use readable Markdown and compact completion statistics.
  Session lists show the first request, latest task, recent activity, current session,
  and a copyable command to continue the right conversation.
- All workbench pages share consistent headings, panels, explanations, and actions.
  Mobile option cards place their icon, title, and switch on one compact row.
- Assistant preferences explain their effect and activation state in plain language.
  Unsaved drafts, conflict checks, and confirmation dialogs are preserved.
- Compatible runtime upgrades retain the receiver and durably queue incoming messages
  while replacing execution code. Releases are verified and backed up before activation.
  The first upgrade from a receiver without this capability requires a controlled restart.
  Receiver, dependency, and database changes can also require a restart; they are not
  silently treated as hot upgrades.
- Includes the previously local model selection, Codex CLI update controls, version
  reporting, generated changelog, and scoped MCP connection and authorization improvements.

This version does not change the database schema. Local configuration, authentication,
and conversation history are preserved. It does not claim that Feishu will replay
messages sent during an offline receiver interval.
