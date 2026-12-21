//! Orca owns the WebSocket. Its activity timestamp is a wake-up hint only.
//! Never infer a sender, a command, or delivery status from a bot transcript.
use super::{
    AgentBundle, BridgeExit, FeishuApi, FeishuModeCommand, HandoffBinding, OrcaLarkAppStatus,
    OrcaRpcClient, parse_feishu_mode_command,
};
use crate::config::{AgentConfig, AgentMode, replace_agent_config, set_agent_mode_in_toml};
use crate::db::Store;
use crate::feishu::ModeOrigin;
use serde_json::Value;
use tracing::{info, warn};

const MAX_AGE_MS: u64 = 30_000;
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
    // The lower bound is exclusive. Retrying a history read keeps the same window.
    since: u64,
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
            origin: ModeOrigin {
                chat_id: chat,
                private,
            },
            bot: binding.bot_id.clone(),
            since: start,
            signal: start,
            remaining: 0,
        })
    }

    pub(super) fn clear(self) {
        if self.store.clear_orca_mode_origin().is_err() {
            warn!("could not clear Orca mode origin");
        }
    }

    fn due(&mut self, signal: Option<u64>, now: u64) -> bool {
        let Some(at) = signal else { return false };
        if at > now || now - at > MAX_AGE_MS || at < self.signal {
            return false;
        }
        if at > self.signal {
            if self.remaining == 0 {
                self.since = self.signal;
            }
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
            || bundle.feishu_region() != binding.region
            || app.ws_state != "connected"
            || !self.due(app.last_inbound_message_at, now_ms())
        {
            return None;
        }

        // An unavailable or not-yet-visible history is retried on the next local tick.
        // bots.chats.lastAsked has no trustworthy Feishu origin or message identity.
        let items = api
            .list_recent_messages(&self.origin.chat_id, 20)
            .await
            .ok()?;
        let now = now_ms();
        let mut newest = true;
        for item in items {
            let Some((id, sender, created)) =
                source(&item, &self.origin.chat_id, app, bundle, extra_users)
            else {
                continue;
            };
            if created <= self.since
                || created > self.signal
                || now.saturating_sub(created) > MAX_AGE_MS
            {
                continue;
            }
            // Feishu returns newest first. An ordinary, edited or quoted newer
            // message must not uncover an older command on a later wake-up.
            self.remaining = 0;
            let text = crate::feishu::standalone_control_text(
                &item,
                app.bot_open_id.as_deref(),
                item["msg_type"].as_str()?,
                item["body"]["content"].as_str()?,
            )?;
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
                    || disk.orca.bot_id != bundle.config.orca.bot_id
                    || !authorized(app, &disk, extra_users, sender)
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
            match self
                .store
                .record_message(id, &self.origin.chat_id, sender, "in", &text)
            {
                Ok(true) => {}
                Ok(false) => continue,
                Err(_) => return None,
            }
            let reply = match cmd {
                FeishuModeCommand::SwitchMode(target) => {
                    let persisted = snapshot.map_err(anyhow::Error::from).and_then(|raw| {
                        let updated = set_agent_mode_in_toml(&raw, target)?;
                        replace_agent_config(&bundle.dir, &raw, &updated)
                    });
                    if persisted.is_err() {
                        warn!("Orca mode switch was not persisted; keeping the current connection");
                        "切换失败，无法保存模式，仍由 Orca 直连。".to_owned()
                    } else {
                        info!(%target, "accepted verified Feishu mode switch");
                        // Only the destination runtime sends a confirmation.
                        return Some(BridgeExit::SwitchMode {
                            target,
                            origin: Some(self.origin.clone()),
                        });
                    }
                }
                FeishuModeCommand::Status => format!(
                    "当前模式：orca（整个应用直连 {}，WS：{}）",
                    app.bot_name.as_deref().unwrap_or(&binding.bot_name),
                    app.ws_state
                ),
                FeishuModeCommand::AlreadyOrca => "当前已是 Orca 直连模式。".to_owned(),
                FeishuModeCommand::HubOnly => HUB_HINT.to_owned(),
            };
            if api
                .send_markdown_post(&self.origin.chat_id, &reply)
                .await
                .is_err()
            {
                warn!("Orca control reply not confirmed; not retrying");
            }
        }
        None
    }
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
    let at = &item["create_time"];
    let created = at.as_u64().or_else(|| at.as_str()?.parse().ok())?;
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
    authorized(app, &bundle.config, extra, sender).then_some((id, sender, created))
}

fn authorized(
    app: &OrcaLarkAppStatus,
    config: &AgentConfig,
    extra: &[String],
    sender: &str,
) -> bool {
    // A public chat/allow_all grants conversation access, not daemon control.
    app.owner_open_id.as_deref() == Some(sender)
        || config
            .access
            .allow_users
            .iter()
            .chain(extra)
            .any(|u| u == sender)
}

#[cfg(test)]
mod tests;
