//! Cold-start recovery. A legacy row can only nominate an ID for server
//! verification. It is never itself a command or evidence of chat type.
use super::*;
use std::time::{Duration, Instant};

#[derive(Default)]
pub(in crate::orca) struct Recovery {
    attempt: Option<(Instant, Option<String>, Option<u64>)>,
}

impl Recovery {
    pub(in crate::orca) async fn try_open(
        &mut self,
        api: &FeishuApi,
        bundle: &AgentBundle,
        binding: &HandoffBinding,
        app: &OrcaLarkAppStatus,
        extra: &[String],
    ) -> Option<ModePoll> {
        if app.ws_state != "connected"
            || bound_app(std::slice::from_ref(app), binding).is_none()
            || api.app_id() != binding.app_id
            || bundle.feishu_region() != binding.region
        {
            return None;
        }
        // Retry on pairing, on new activity, or after a quiet interval. Don't
        // hold up the local polling loop indefinitely if metadata is unavailable.
        if let Some((last, owner, at)) = &self.attempt
            && owner == &app.owner_open_id
            && at == &app.last_inbound_message_at
            && last.elapsed() < Duration::from_secs(30)
        {
            return None;
        }
        self.attempt = Some((
            Instant::now(),
            app.owner_open_id.clone(),
            app.last_inbound_message_at,
        ));
        if let Some(poll) = ModePoll::open(bundle, binding, None) {
            return Some(poll);
        }
        let store = Store::open(&bundle.db_path).ok()?;
        let chat = tokio::time::timeout(
            Duration::from_secs(6),
            verified_private_chat(&store, api, bundle, app, extra),
        )
        .await
        .ok()??;
        let disk: AgentConfig =
            toml::from_str(&std::fs::read_to_string(bundle.dir.join("agent.toml")).ok()?).ok()?;
        if disk.agent.mode != AgentMode::Orca
            || disk.agent.id != bundle.config.agent.id
            || !crate::feishu::mode::same_app_settings(&bundle.config, &disk)
            || disk.orca.bot_id != bundle.config.orca.bot_id
            || disk.access.allow_users != bundle.config.access.allow_users
        {
            return None;
        }
        // A handoff may have won while the network calls were outstanding.
        // Never replace it, or use uncommitted recovery data in memory.
        store
            .recover_private_origin(&binding.region, &binding.app_id, &binding.bot_id, &chat)
            .ok()?;
        ModePoll::open(bundle, binding, None)
    }
}

async fn verified_private_chat(
    store: &Store,
    api: &FeishuApi,
    bundle: &AgentBundle,
    app: &OrcaLarkAppStatus,
    extra: &[String],
) -> Option<String> {
    // Prefer the paired owner's unique private chat. Before pairing, require
    // exactly one verifiable chat across all explicitly allowed users.
    let mut users: Vec<&str> = if let Some(owner) = app
        .owner_open_id
        .as_deref()
        .filter(|o| !o.trim().is_empty())
    {
        vec![owner]
    } else {
        bundle
            .config
            .access
            .allow_users
            .iter()
            .chain(extra)
            .map(String::as_str)
            .collect()
    };
    users.sort_unstable();
    users.dedup();
    if users.len() > 8 {
        return None;
    }
    let mut candidate = None;
    let mut remaining = 8usize;
    for user in users {
        if !authorized(app.owner_open_id.as_deref(), &bundle.config, extra, user) {
            continue;
        }
        let rows = store.inbound_anchors(user).ok()?;
        remaining = remaining.checked_sub(rows.len())?;
        for (chat, id) in rows {
            if !api.is_private_chat(&chat).await.ok()? {
                continue;
            }
            let item = api.message_by_id(&id).await.ok()?;
            let (_, sender, at) = source(&item, &chat, app, bundle, extra)?;
            if sender != user
                || at == 0
                || at > now_ms() + SKEW_MS
                || item["deleted"] == true
                || candidate.is_some()
            {
                return None;
            }
            candidate = Some(chat);
        }
    }
    candidate
}
