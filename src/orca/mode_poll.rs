//! Orca owns the WebSocket. Its activity timestamp is a wake-up hint only.
//! Never infer a sender, a command, or delivery status from a bot transcript.
use super::{
    AgentBundle, BridgeExit, FeishuApi, FeishuModeCommand, HandoffBinding, OrcaLarkAppStatus,
    OrcaRpcClient, parse_feishu_mode_command,
};
use crate::config::{AgentConfig, AgentMode, set_agent_mode_in_toml};
use crate::db::Store;
use crate::feishu::ModeOrigin;
use serde_json::Value;
use std::collections::HashSet;

mod recovery;
pub(super) use recovery::Recovery;
use tracing::{info, warn};

const MAX_AGE_MS: u64 = 30_000;
const SKEW_MS: u64 = 5_000;
const HISTORY_ATTEMPTS: u8 = 3;
const HUB_HINT: &str = "请先发送 /mode orca-hub，再切换 Bot";

pub(super) fn bound_app<'a>(
    apps: &'a [OrcaLarkAppStatus],
    binding: &HandoffBinding,
) -> Option<&'a OrcaLarkAppStatus> {
    let mut matches = apps.iter().filter(|a| a.app_id == binding.app_id);
    let app = matches.next()?;
    (matches.next().is_none() && app.bot_id == binding.bot_id && app.region == binding.region)
        .then_some(app)
}

fn now_ms() -> u64 {
    chrono::Utc::now().timestamp_millis().max(0) as u64
}

pub(super) struct ModePoll {
    store: Store,
    origin: ModeOrigin,
    bot: String,
    app_id: String,
    region: String,
    // Only Feishu create_time advances this watermark. Ties need message IDs.
    since_feishu_ms: Option<u64>,
    boundary_ids: HashSet<String>,
    // Bound delayed pre-handoff history even if the last observed message is years old.
    opened_ms: u64,
    // No observation yet, or the last confirmed owner (possibly unpaired).
    observed_owner: Option<Option<String>>,
    // Orca's local timestamp is only a wake-up hint.
    signal: u64,
    remaining: u8,
}

impl ModePoll {
    pub(super) fn open(
        bundle: &AgentBundle,
        binding: &HandoffBinding,
        origin: Option<&ModeOrigin>,
    ) -> Option<Self> {
        let store = Store::open(&bundle.db_path).ok()?;
        let (chat, private) = store
            .orca_mode_origin(
                &binding.region,
                &binding.app_id,
                &binding.bot_id,
                origin.map(|o| (o.chat_id.as_str(), o.private)),
            )
            .ok()??;
        if chat.trim().is_empty() {
            return None;
        }
        let start = now_ms();
        Some(Self {
            store,
            origin: ModeOrigin::new(chat, private),
            bot: binding.bot_id.clone(),
            app_id: binding.app_id.clone(),
            region: binding.region.clone(),
            since_feishu_ms: None,
            boundary_ids: HashSet::new(),
            opened_ms: start,
            observed_owner: binding.pairing_code.is_some().then_some(None),
            signal: start,
            remaining: 0,
        })
    }

    pub(super) fn clear(self) {
        if self
            .store
            .clear_orca_mode_origin(&self.region, &self.app_id, &self.bot, &self.origin.chat_id)
            .is_err()
        {
            warn!("could not clear Orca mode origin");
        }
    }

    // Snapshot the handoff before acknowledging it. If history is unavailable
    // the first successful read establishes a baseline, never executes backlog.
    pub(super) async fn prime(&mut self, api: &FeishuApi) -> Option<()> {
        if self.since_feishu_ms.is_some() {
            return Some(());
        }
        let items = api
            .list_recent_messages(&self.origin.chat_id, 20)
            .await
            .ok()?;
        let now = now_ms();
        let mut watermark = 0;
        for item in items {
            if item["chat_id"] != self.origin.chat_id
                || item.get("app_id").is_some_and(|a| a != &self.app_id)
            {
                return None;
            }
            let at = created_at(&item)?;
            let id = item["message_id"].as_str()?;
            if at > now + SKEW_MS || id.is_empty() {
                return None;
            }
            if at > watermark {
                self.boundary_ids.clear();
                watermark = at;
            }
            if at == watermark {
                self.boundary_ids.insert(id.to_owned());
            }
        }
        self.since_feishu_ms = Some(watermark);
        Some(())
    }

    fn due(&mut self, signal: Option<u64>, now: u64) -> bool {
        let Some(at) = signal else { return false };
        if at > now + SKEW_MS || now.saturating_sub(at) > MAX_AGE_MS || at < self.signal {
            return false;
        }
        if at > self.signal {
            self.signal = at;
            self.remaining = HISTORY_ATTEMPTS;
        }
        if self.remaining == 0 {
            return false;
        }
        self.remaining -= 1;
        true
    }

    pub(super) async fn check(
        &mut self,
        client: &OrcaRpcClient,
        api: &FeishuApi,
        bundle: &AgentBundle,
        binding: &HandoffBinding,
        app: &OrcaLarkAppStatus,
        extra_users: &[String],
    ) -> Option<BridgeExit> {
        if bound_app(std::slice::from_ref(app), binding).is_none()
            || api.app_id() != binding.app_id
            || self.bot != binding.bot_id
            || self.app_id != binding.app_id
            || self.region != binding.region
            || bundle.feishu_region() != binding.region
        {
            return None;
        }
        let owner = app.paired_owner();
        if self
            .observed_owner
            .as_ref()
            .is_some_and(|prior| prior.as_deref() != owner)
        {
            // Never turn a request made before pairing into a privileged command
            // on the next retry or after an owner change.
            self.boundary_ids.clear();
            self.since_feishu_ms = None;
            self.opened_ms = now_ms();
            self.remaining = 0;
            if let Some(at) = app.last_inbound_message_at
                && at <= self.opened_ms + SKEW_MS
            {
                self.signal = self.signal.max(at);
            }
        }
        self.observed_owner = Some(owner.map(str::to_owned));
        if app.ws_state != "connected" {
            return None;
        }
        if self.since_feishu_ms.is_none() {
            self.prime(api).await?;
            return None;
        }
        if !self.due(app.last_inbound_message_at, now_ms()) {
            return None;
        }

        // An unavailable or not-yet-visible history is retried on the next local tick.
        // bots.chats.lastAsked has no trustworthy Feishu origin or message identity.
        let mut items = api
            .list_recent_messages(&self.origin.chat_id, 20)
            .await
            .ok()?;
        items.sort_by_key(|v| std::cmp::Reverse(created_at(v)));
        let floor = self.since_feishu_ms?;
        let now = now_ms();
        let mut newest = true;
        for item in items {
            let Some((id, sender, created)) =
                source(&item, &self.origin.chat_id, app, bundle, extra_users)
            else {
                continue;
            };
            if created < floor
                || self.opened_ms.saturating_sub(created) > SKEW_MS
                || created > now + SKEW_MS
                || now.saturating_sub(created) > MAX_AGE_MS
            {
                continue;
            }
            // Advance even on ordinary messages. Delayed history must not revive
            // a superseded switch. Equal timestamps still admit new IDs.
            if created > self.since_feishu_ms? {
                self.boundary_ids.clear();
                self.since_feishu_ms = Some(created);
            }
            if Some(created) == self.since_feishu_ms && !self.boundary_ids.insert(id.to_owned()) {
                continue;
            }
            let Some(text) = control_text(&item, app.bot_open_id.as_deref()) else {
                // A newer eligible message still supersedes an older switch.
                newest = false;
                continue;
            };
            if !self.origin.private
                && bundle.config.access.require_mention_in_group
                && !text.starts_with("@_user_")
            {
                return None;
            }
            let cmd = if let Some(cmd) = parse_feishu_mode_command(&text) {
                cmd
            } else if crate::orca_hub::is_direct_bot_request(client, &text).await {
                FeishuModeCommand::HubOnly
            } else {
                return None;
            };
            // Distinct requests can arrive between two ticks. Answer consecutive
            // read-only commands, but never execute a superseded mode change.
            if (!newest && matches!(cmd, FeishuModeCommand::SwitchMode(_)))
                || now_ms().saturating_sub(created) > MAX_AGE_MS
            {
                return None;
            }
            newest = false;
            // A hot reload may be pending while the history or bot RPC was in
            // flight. Do not exercise a revoked permission or overwrite an edit.
            let snapshot = std::fs::read_to_string(bundle.dir.join("agent.toml"));
            if let Ok(raw) = &snapshot {
                let disk: AgentConfig = toml::from_str(raw).ok()?;
                if disk.agent.mode != AgentMode::Orca
                    || disk.agent.id != bundle.config.agent.id
                    || !crate::feishu::mode::same_app_settings(&bundle.config, &disk)
                    || disk.orca.bot_id != bundle.config.orca.bot_id
                    || !authorized(app.paired_owner(), &disk, extra_users, sender)
                    || (!self.origin.private
                        && disk.access.require_mention_in_group
                        && !text.starts_with("@_user_"))
                {
                    return None;
                }
            } else if !matches!(cmd, FeishuModeCommand::SwitchMode(_)) {
                return None;
            }
            // Shared with native/Hub inbound dedup, including after a restart or
            // WS redelivery. Claim before any side effect, also on unknown send outcome.
            match self.store.claim_direct_command(
                (&self.region, &self.app_id, &self.bot),
                (&self.origin.chat_id, self.origin.private),
                id,
                sender,
                &text,
            ) {
                Ok(true) => {}
                Ok(false) => continue,
                Err(_) => return None,
            }
            let reply = match cmd {
                FeishuModeCommand::SwitchMode(target) => {
                    let persisted = snapshot.map_err(anyhow::Error::from).and_then(|raw| {
                        let updated = set_agent_mode_in_toml(&raw, target)?;
                        let origin = self.origin.clone().staged(
                            api,
                            bundle,
                            raw,
                            updated,
                            Some(binding.bot_id.clone()),
                        );
                        origin.apply()?;
                        Ok(origin)
                    });
                    if let Ok(origin) = persisted {
                        info!(%target, "accepted verified Feishu mode switch");
                        // The destination retires the direct origin only once ready.
                        return Some(BridgeExit::SwitchMode {
                            target,
                            origin: Some(origin),
                        });
                    }
                    warn!("Orca mode switch was not persisted; keeping the current connection");
                    "切换失败，无法保存模式，仍由 Orca 直连。".to_owned()
                }
                FeishuModeCommand::Status => format!(
                    "当前模式：orca（整个应用直连 {}，WS：{}）",
                    app.bot_name.as_deref().unwrap_or(&binding.bot_name),
                    app.ws_state
                ),
                FeishuModeCommand::AlreadyOrca => "当前已是 Orca 直连模式。".to_owned(),
                FeishuModeCommand::HubOnly => HUB_HINT.to_owned(),
            };
            send_notice(api, bundle, &self.origin.chat_id, &reply, false).await;
        }
        None
    }
}

/// Never start another receiver while the previous WebSocket may still own the app.
pub(super) async fn finish(
    client: &OrcaRpcClient,
    binding: &HandoffBinding,
    poll: Option<ModePoll>,
    exit: BridgeExit,
    disconnect_on_stop: bool,
) -> anyhow::Result<BridgeExit> {
    if matches!(exit, BridgeExit::Shutdown) && !disconnect_on_stop {
        return Ok(exit);
    }
    if super::disconnect_feishu_handoff(client, &binding.bot_id, &binding.app_id)
        .await
        .is_err()
    {
        warn!("Orca disconnect was not confirmed");
        if let BridgeExit::SwitchMode { origin, .. } = &exit {
            if let Some(origin) = origin
                && origin.fail().await
            {
                // Re-enter the restored direct runtime, keeping its original pin.
                return Ok(BridgeExit::SwitchMode {
                    target: crate::config::AgentMode::Orca,
                    origin: None,
                });
            }
            anyhow::bail!("cannot start another Feishu receiver without a confirmed disconnect");
        }
    } else if matches!(exit, BridgeExit::SwitchMode { origin: None, .. })
        && let Some(poll) = poll
    {
        poll.clear();
    }
    Ok(exit)
}

pub(crate) async fn send_notice(
    api: &FeishuApi,
    bundle: &AgentBundle,
    chat: &str,
    text: &str,
    sensitive: bool,
) {
    let Ok(id) = api.send_markdown_post(chat, text).await else {
        warn!("Orca notice not confirmed; not retrying");
        return;
    };
    let content = if sensitive {
        "Orca 直连需要配对（配对码已隐藏）"
    } else {
        text
    };
    if id.trim().is_empty()
        || Store::open(&bundle.db_path)
            .and_then(|store| {
                store.record_message(
                    &format!("out_{id}"),
                    chat,
                    &bundle.config.agent.id,
                    "out",
                    content,
                )
            })
            .is_err()
    {
        warn!("Orca notice audit not confirmed; not resending");
    }
}

fn created_at(item: &Value) -> Option<u64> {
    crate::feishu::message_time_ms(&item["create_time"])
}

fn control_text(item: &Value, bot: Option<&str>) -> Option<String> {
    crate::feishu::standalone_control_text(
        item,
        bot,
        item["msg_type"].as_str()?,
        item["body"]["content"].as_str()?,
    )
}

fn source<'a>(
    item: &'a Value,
    chat: &str,
    app: &OrcaLarkAppStatus,
    bundle: &AgentBundle,
    extra: &[String],
) -> Option<(&'a str, &'a str, u64)> {
    let id = item["message_id"].as_str()?;
    let sender = item["sender"]["id"].as_str()?;
    let created = created_at(item)?;
    if id.trim().is_empty()
        || sender.trim().is_empty()
        || item["chat_id"] != chat
        || item["sender"]["sender_type"] != "user"
        || item["sender"]["id_type"] != "open_id"
        || item
            .get("app_id")
            .is_some_and(|a| a.as_str() != Some(app.app_id.as_str()))
    {
        return None;
    }
    authorized(app.paired_owner(), &bundle.config, extra, sender).then_some((id, sender, created))
}

pub(crate) fn authorized(
    owner: Option<&str>,
    config: &AgentConfig,
    extra: &[String],
    sender: &str,
) -> bool {
    // A public chat/allow_all grants conversation access, not daemon control.
    !sender.trim().is_empty()
        && (owner == Some(sender)
            || config
                .access
                .allow_users
                .iter()
                .chain(extra)
                .any(|u| u == sender))
}

#[cfg(test)]
mod tests;
