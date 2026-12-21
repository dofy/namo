//! The Hub chooses a bot only on an explicit handoff. Ordinary Orca startup
//! still uses its own configured selection and has no access to Hub targets.
use super::{
    HUB_SESSION_ENGINE, HubNlIntent, InboundMessage, OrcaHubRuntime, OrcaRpcClient,
    SwitchTargetHint, fetch_orca_bots, hub_session_key, list_orca_bot_chats,
    normalize_whitespace_lower, parse_nl_hub_intent, strip_orca_session_prefix,
};
use crate::config::{AgentConfig, AgentMode, set_agent_mode_in_toml, set_orca_bot_id_in_toml};
use crate::db::{SessionRecord, Store};
use crate::feishu::ModeOrigin;
use anyhow::{Result, ensure};
use std::fs;
use std::path::Path;

// A generic switch verb is insufficient evidence on its own ("switch to dark mode").
pub(crate) async fn is_direct_bot_request(client: &OrcaRpcClient, text: &str) -> bool {
    let Some(HubNlIntent::SwitchTarget {
        selector,
        hint,
        follow_up: None,
    }) = parse_nl_hub_intent(text)
    else {
        return false;
    };
    match hint {
        SwitchTargetHint::PreferSession => false,
        SwitchTargetHint::Auto | SwitchTargetHint::ExplicitAny | SwitchTargetHint::PreferBot => {
            matches!(fetch_orca_bots(client).await, Ok((true, bots)) if bots.iter().any(|b|
                b.id == selector || normalize_whitespace_lower(&b.name) == normalize_whitespace_lower(&selector)
            ))
        }
    }
}

// Only the handoff consumes this stricter gate. Keep normal conversation and
// the Hub's per-chat commands on their existing paths.
pub(super) fn is_handoff(text: &str) -> bool {
    let mut words = text.split_whitespace();
    (words
        .next()
        .is_some_and(|w| w.eq_ignore_ascii_case("/mode"))
        && words.next().is_some_and(|w| w.eq_ignore_ascii_case("orca")))
        || matches!(
            super::parse_nl_mode_command(text),
            Some(super::NlModeCommand::Switch {
                target: AgentMode::Orca,
                ..
            })
        )
}

pub(super) struct Pending {
    pub origin: ModeOrigin,
    pub change: Option<HandoffChange>,
}

// Never log these snapshots. They may include private configuration.
pub struct HandoffChange {
    before: String,
    after: String,
    app_id: String,
    pub(crate) bot_id: String,
    target: Option<Box<PendingTarget>>,
}

// Explicit selections follow the Hub's existing home-chat sync semantics.
// Stage the update until the direct connector has actually accepted the bot.
struct PendingTarget {
    store: Store,
    key: String,
    previous: Option<SessionRecord>,
    sid: String,
}

impl HandoffChange {
    fn prepare(before: String, app_id: &str, bot_id: String) -> Result<Self> {
        let config: AgentConfig = toml::from_str(&before)?;
        ensure!(
            config.agent.mode == AgentMode::OrcaHub,
            "Hub no longer active"
        );
        let mode = set_agent_mode_in_toml(&before, AgentMode::Orca)?;
        let after = set_orca_bot_id_in_toml(&mode, &bot_id)?;
        Ok(Self {
            before,
            after,
            app_id: app_id.to_owned(),
            bot_id,
            target: None,
        })
    }

    fn apply(&self, dir: &Path) -> Result<()> {
        crate::config::replace_agent_config(dir, &self.before, &self.after)
    }

    pub(crate) fn verify(&self, dir: &Path, app: &str) -> Result<()> {
        ensure!(
            self.app_id == app && fs::read_to_string(dir.join("agent.toml"))? == self.after,
            "Hub handoff configuration changed"
        );
        Ok(())
    }

    pub(crate) fn sync_hub_active_target_to_bot(&self) -> Result<()> {
        if let Some(target) = &self.target {
            target.store.update_session_if_unchanged(
                &target.key,
                HUB_SESSION_ENGINE,
                &target.sid,
                target.previous.as_ref(),
            )?;
        }
        Ok(())
    }

    pub(crate) fn rollback(self, dir: &Path) -> Result<()> {
        crate::config::replace_agent_config(dir, &self.after, &self.before)
    }
}

pub(super) const NO_TARGET: &str =
    "本聊天没有可确认的有效 Bot，已保留 Hub。请先用 /bot 选择，或明确发送 /mode orca <Bot>。";
const FAILED: &str = "无法安全完成切换，未接管飞书应用。请检查配置和 Orca 连接。";

impl OrcaHubRuntime {
    pub(super) async fn may_handoff(&self, msg: &InboundMessage) -> bool {
        let user = &msg.sender_open_id;
        !user.is_empty()
            && user != "namo-trigger"
            && !msg.message_id.starts_with("namo_syn_")
            && !msg.message_id.trim().is_empty()
            && !msg.chat_id.trim().is_empty()
            && !msg.text.trim().contains(['\n', '\r'])
            && msg.attachments.is_empty()
            && self
                .bundle
                .read()
                .await
                .config
                .access
                .allow_users
                .iter()
                .chain(&self.extra_allow_users)
                .any(|id| id == user)
    }

    pub(super) async fn begin_handoff(
        &self,
        msg: &InboundMessage,
        bot_id: String,
        explicit: bool,
    ) -> Result<(), &'static str> {
        if !self.may_handoff(msg).await {
            return Err("直连会接管整个飞书应用，仅允许明确授权的用户发起。");
        }
        let bundle = self.bundle.read().await.clone();
        let user = &msg.sender_open_id;
        let before = fs::read_to_string(bundle.dir.join("agent.toml")).map_err(|_| FAILED)?;
        let disk: AgentConfig = toml::from_str(&before).map_err(|_| FAILED)?;
        if disk.agent.id != bundle.config.agent.id
            || disk.agent.mode != AgentMode::OrcaHub
            || !disk
                .access
                .allow_users
                .iter()
                .chain(&self.extra_allow_users)
                .any(|id| id == user)
        {
            return Err(FAILED);
        }
        let client = self.orca_client().await;
        let (true, bots) = fetch_orca_bots(&client).await.map_err(|_| FAILED)? else {
            return Err(FAILED);
        };
        let app_id = self.api.app_id();
        if !bots
            .iter()
            .any(|b| b.id == bot_id && !b.paused && !b.id.trim().is_empty())
        {
            return Err(NO_TARGET);
        }
        if bots
            .iter()
            .any(|b| b.id != bot_id && b.lark_apps.iter().any(|a| a.app_id == app_id))
        {
            return Err("该飞书应用已绑定其他 Bot，未修改现有绑定。");
        }
        let mut change = HandoffChange::prepare(before, app_id, bot_id).map_err(|_| FAILED)?;
        if explicit {
            let key = hub_session_key(&msg.chat_id);
            let previous = self.store.get_session(&key).map_err(|_| FAILED)?;
            let chats = list_orca_bot_chats(&client, &change.bot_id, false)
                .await
                .map_err(|_| FAILED)?;
            let home = chats
                .iter()
                .find(|c| c.home && !c.closed)
                .or_else(|| chats.iter().find(|c| !c.closed))
                .ok_or(NO_TARGET)?;
            let sid = strip_orca_session_prefix(&home.id);
            if sid.is_empty() {
                return Err(NO_TARGET);
            }
            change.target = Some(Box::new(PendingTarget {
                store: self.store.clone(),
                key,
                previous,
                sid: sid.to_owned(),
            }));
        }
        // The file watcher and the command channel may observe the same change.
        // Publish the origin and rollback together before either can take it.
        let mut pending = self.pending_mode_origin.lock().await;
        if pending.is_some() || self.is_shutting_down() || self.mode_switch_tx.is_closed() {
            return Err(FAILED);
        }
        change.apply(&bundle.dir).map_err(|_| FAILED)?;
        if self
            .mode_switch_tx
            .send((AgentMode::Orca, Some(ModeOrigin::from(msg))))
            .is_err()
        {
            change.rollback(&bundle.dir).map_err(|_| FAILED)?;
            return Err(FAILED);
        }
        *pending = Some(Pending {
            origin: ModeOrigin::from(msg),
            change: Some(change),
        });
        Ok(())
    }
}

#[cfg(test)]
mod tests;
