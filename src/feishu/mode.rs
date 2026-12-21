//! Shared authorization and rollback for Feishu-initiated application-wide transitions.
use super::{AgentBundle, AgentMode, FeishuApi, InboundMessage, Store};
use crate::config::{
    AgentConfig, replace_agent_config, set_agent_mode_in_toml, set_orca_bot_id_in_toml,
};
use crate::db::binding::ChatSwitch;
use crate::orca::{
    NlModeCommand, OrcaRpcClient, mode_authorized, paired_owner, parse_nl_mode_command,
    try_attach_running,
};
use anyhow::{Result, ensure};
use serde_json::Value;
use std::{
    fs,
    sync::{
        Arc, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
};

/// Keep type with the source. Never infer a private chat from missing mentions.
#[derive(Clone)]
pub struct ModeOrigin {
    pub chat_id: String,
    pub private: bool,
    transition: Option<Arc<Transition>>,
}

// Never derive Debug for the snapshots, the original API, or the bundle.
struct Transition {
    before: String,
    after: String,
    bundle: AgentBundle,
    api: FeishuApi,
    departing_bot: Option<String>,
    applied_by: OnceLock<String>,
    settled: AtomicBool,
}

impl std::fmt::Debug for ModeOrigin {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ModeOrigin")
            .field("private", &self.private)
            .finish_non_exhaustive()
    }
}

impl PartialEq for ModeOrigin {
    fn eq(&self, other: &Self) -> bool {
        self.chat_id == other.chat_id && self.private == other.private
    }
}
impl Eq for ModeOrigin {}

impl From<&InboundMessage> for ModeOrigin {
    fn from(msg: &InboundMessage) -> Self {
        Self::new(msg.chat_id.clone(), msg.chat_type == "p2p")
    }
}

impl ModeOrigin {
    pub(crate) fn new(chat_id: String, private: bool) -> Self {
        Self {
            chat_id,
            private,
            transition: None,
        }
    }

    pub(crate) fn staged(
        mut self,
        api: &FeishuApi,
        bundle: &AgentBundle,
        before: String,
        after: String,
        departing_bot: Option<String>,
    ) -> Self {
        self.transition = Some(Arc::new(Transition {
            before,
            after,
            bundle: bundle.clone(),
            api: api.clone(),
            departing_bot,
            applied_by: OnceLock::new(),
            settled: AtomicBool::new(false),
        }));
        self
    }

    pub(crate) fn verify(
        &self,
        current: &AgentBundle,
        creds_override: Option<&std::path::Path>,
    ) -> Result<()> {
        let Some(t) = &self.transition else {
            return Ok(());
        };
        ensure!(
            current.dir == t.bundle.dir
                && current.feishu_region() == t.bundle.feishu_region()
                && current.load_feishu_creds(creds_override)?.app_id.trim() == t.api.app_id()
                && fs::read_to_string(current.dir.join("agent.toml"))? == t.after,
            "configuration changed during mode transition"
        );
        Ok(())
    }

    /// Mark the destination ready before sending its one confirmation.
    /// A later disconnect belongs to the new runtime, not this transition.
    pub(crate) fn commit(&self) -> Option<ChatSwitch> {
        let t = self.transition.as_ref()?;
        if t.settled.swap(true, Ordering::AcqRel) {
            return None;
        }
        if let Some(bot) = &t.departing_bot
            && Store::open(&t.bundle.db_path)
                .and_then(|store| {
                    store.clear_orca_mode_origin(
                        t.bundle.feishu_region(),
                        t.api.app_id(),
                        bot,
                        &self.chat_id,
                    )
                })
                .is_err()
        {
            tracing::warn!("failed to retire previous direct origin");
        }
        let sender_open_id = t.applied_by.get()?.clone();
        if fs::read_to_string(t.bundle.dir.join("agent.toml")).ok()? != t.after {
            return None;
        }
        let before: AgentConfig = toml::from_str(&t.before).ok()?;
        let after: AgentConfig = toml::from_str(&t.after).ok()?;
        Some(ChatSwitch {
            sender_open_id,
            chat_id: self.chat_id.clone(),
            before: (&before).into(),
            after: (&after).into(),
        })
    }

    /// Report exactly once, using the original app even if configuration changed.
    /// Return true only if the daemon should resume the previous mode.
    pub(crate) async fn fail(&self) -> bool {
        let Some(t) = &self.transition else {
            return false;
        };
        if t.settled.swap(true, Ordering::AcqRel) {
            return false;
        }
        let restored = replace_agent_config(&t.bundle.dir, &t.after, &t.before).is_ok();
        let notice = if restored {
            format!(
                "切换失败，已恢复原配置（模式 {}）。",
                t.bundle.config.agent.mode
            )
        } else {
            "切换失败，配置已变更或无法写入，未能回滚。请在本机核对当前模式。".to_owned()
        };
        crate::orca::send_mode_notice(&t.api, &t.bundle, &self.chat_id, &notice, false).await;
        restored
    }

    pub(crate) fn apply(&self, sender_open_id: &str) -> Result<()> {
        let t = self
            .transition
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("missing transition"))?;
        ensure!(!sender_open_id.trim().is_empty(), "missing verified sender");
        replace_agent_config(&t.bundle.dir, &t.before, &t.after)?;
        let _ = t.applied_by.set(sender_open_id.to_owned());
        Ok(())
    }
}

pub(crate) fn switches_mode(text: &str, from: AgentMode) -> bool {
    let mut words = text.split_whitespace();
    if words
        .next()
        .is_some_and(|s| s.eq_ignore_ascii_case("/mode"))
    {
        let target = match words.next().map(str::to_ascii_lowercase).as_deref() {
            Some("native" | "agent") => AgentMode::Native,
            Some("orca-hub" | "hub") => AgentMode::OrcaHub,
            Some("orca") => AgentMode::Orca,
            _ => return false,
        };
        return target != from;
    }
    matches!(parse_nl_mode_command(text), Some(NlModeCommand::Switch {target, ..}) if target != from)
}

pub(crate) fn is_control_event(ev: &Value, api: &FeishuApi, bot: Option<&str>) -> bool {
    let raw = &ev["event"]["message"];
    ev["header"]["app_id"] == api.app_id()
        && ev["event"]["sender"]["sender_type"] == "user"
        && matches!(raw["chat_type"].as_str(), Some("p2p" | "group"))
        && super::standalone_control_text(
            raw,
            bot,
            raw["message_type"].as_str().unwrap_or_default(),
            raw["content"].as_str().unwrap_or_default(),
        )
        .is_some()
}

pub(crate) fn same_app_settings(live: &AgentConfig, disk: &AgentConfig) -> bool {
    live.feishu.as_ref().map(|f| (&f.domain, &f.credentials))
        == disk.feishu.as_ref().map(|f| (&f.domain, &f.credentials))
}

/// Check live and on-disk policy. Only an exact app and region pairing or an
/// explicit user grant allows control. Chat access alone never grants it.
pub(crate) async fn authorized_snapshot(
    msg: &InboundMessage,
    bundle: &AgentBundle,
    api: &FeishuApi,
    extra: &[String],
    client: Option<&OrcaRpcClient>,
) -> Option<String> {
    let user = &msg.sender_open_id;
    if user.trim().is_empty()
        || user == "namo-trigger"
        || msg.message_id.starts_with("namo_syn_")
        || msg.message_id.trim().is_empty()
        || msg.chat_id.trim().is_empty()
        || msg.text.trim().contains(['\n', '\r'])
        || !msg.attachments.is_empty()
        || (msg.chat_type == "group"
            && bundle.config.access.require_mention_in_group
            && !msg.mentions_bot)
    {
        return None;
    }
    let before = fs::read_to_string(bundle.dir.join("agent.toml")).ok()?;
    let disk: AgentConfig = toml::from_str(&before).ok()?;
    if disk.agent.id != bundle.config.agent.id
        || disk.agent.mode != bundle.config.agent.mode
        || !same_app_settings(&bundle.config, &disk)
        || (msg.chat_type == "group" && disk.access.require_mention_in_group && !msg.mentions_bot)
    {
        return None;
    }
    let allowed = |owner| {
        mode_authorized(owner, &bundle.config, extra, user)
            && mode_authorized(owner, &disk, extra, user)
    };
    if !allowed(None) {
        let attached;
        let client = match client {
            Some(client) => client,
            None => {
                attached = try_attach_running(&bundle.config.orca).await?;
                &attached
            }
        };
        let owner = paired_owner(client, api.app_id(), bundle.feishu_region()).await?;
        if !allowed(Some(owner.as_str())) {
            return None;
        }
    }
    Some(before)
}

pub(crate) fn prepare(
    msg: &InboundMessage,
    api: &FeishuApi,
    bundle: &AgentBundle,
    before: String,
    target: AgentMode,
    bot: Option<&str>,
) -> Result<ModeOrigin> {
    let mut after = set_agent_mode_in_toml(&before, target)?;
    if let Some(id) = bot {
        after = set_orca_bot_id_in_toml(&after, id)?;
    }
    Ok(ModeOrigin::from(msg).staged(api, bundle, before, after, None))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::feishu::FeishuRuntime;
    use crate::orca::fixture::Fixture;
    use serde_json::json;
    use tokio::sync::{Mutex, RwLock, mpsc};

    #[tokio::test]
    async fn verified_native_switch_is_explained_only_when_the_receiver_commits() {
        use crate::orca::owner_alert::observe;
        let mut f = Fixture::new().await;
        let raw = f.config().replace("mode = \"orca\"", "mode = \"native\"");
        fs::write(f.bundle.dir.join("agent.toml"), &raw).unwrap();
        f.bundle.config = toml::from_str(&raw).unwrap();
        *f.apps.lock().unwrap() = json!([{
            "appId":f.api.app_id(), "region":"feishu", "ownerOpenId":"owner", "botId":"master"
        }]);
        assert!(observe(&f.bundle, &f.api, Some(&f.client), None, None).is_none());
        let msg = InboundMessage {
            message_id: "om_switch".into(),
            chat_id: "origin".into(),
            chat_type: "p2p".into(),
            sender_open_id: "owner".into(),
            text: "/mode orca-hub".into(),
            attachments: vec![],
            mentions_bot: false,
        };
        let before = authorized_snapshot(&msg, &f.bundle, &f.api, &[], Some(&f.client))
            .await
            .unwrap();
        let origin = prepare(&msg, &f.api, &f.bundle, before, AgentMode::OrcaHub, None).unwrap();
        origin.apply(&msg.sender_open_id).unwrap();
        f.bundle.config = toml::from_str(&f.config()).unwrap();
        origin.verify(&f.bundle, None).unwrap();
        let switch = origin.commit().unwrap();
        assert!(observe(&f.bundle, &f.api, Some(&f.client), None, Some(switch)).is_none());
        assert!(f.history.lock().unwrap().sent.is_empty());
    }

    #[tokio::test]
    async fn native_exit_requires_app_owner_or_explicit_user_and_no_pre_ack() {
        for explicit in [false, true] {
            let mut f = Fixture::new().await;
            let mut raw = f.config().replace("mode = \"orca\"", "mode = \"native\"")
                + "[access]\nallow_all = true\nallow_chats = [\"origin\"]\n";
            if explicit {
                raw.push_str("allow_users = [\"owner\"]\n");
            }
            fs::write(f.bundle.dir.join("agent.toml"), &raw).unwrap();
            f.bundle.config = toml::from_str(&raw).unwrap();
            let (tx, mut rx) = mpsc::unbounded_channel();
            let rt = FeishuRuntime::new(
                Arc::new(RwLock::new(f.bundle.clone())),
                Store::open(&f.bundle.db_path).unwrap(),
                f.api.clone(),
                vec![],
                1,
            )
            .with_mode_switch(tx, Arc::new(Mutex::new(None)));
            let mut msg = InboundMessage {
                message_id: "om_request".into(),
                chat_id: "origin".into(),
                chat_type: "p2p".into(),
                sender_open_id: "guest".into(),
                text: "/mode orca-hub".into(),
                attachments: vec![],
                mentions_bot: false,
            };
            rt.process_authorized_message(msg.clone()).await.unwrap();
            assert_eq!(raw, f.config());
            assert!(rx.try_recv().is_err());
            if !explicit {
                *f.apps.lock().unwrap() = json!([{"appId":f.api.app_id(),"region":"feishu","ownerOpenId":"owner","botId":"master"}]);
            }
            msg.sender_open_id = "owner".into();
            rt.process_authorized_message(msg).await.unwrap();
            let (target, origin) = rx.try_recv().unwrap();
            assert_eq!(target, AgentMode::OrcaHub);
            assert_eq!(
                f.history.lock().unwrap().sent.len(),
                1,
                "only the guest denial"
            );
            let origin = origin.unwrap();
            origin.verify(&f.bundle, None).unwrap();
            assert!(origin.fail().await);
            assert_eq!(f.config(), raw);
            assert_eq!(f.history.lock().unwrap().sent.len(), 2);
        }
    }
}
