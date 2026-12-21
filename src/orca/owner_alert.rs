use super::{
    AgentBundle, FeishuApi, HandoffBinding, OrcaBotSummary, OrcaRpcClient, PROBE_TIMEOUT,
    fetch_orca_bots, fetch_orca_lark_apps, find_bot_by_selector, mode_poll, try_attach_running,
};
use crate::db::{Store, binding::BindingChange};
use crate::engine::status_name;
use serde_json::json;
use std::time::Duration;
use tokio::{task::JoinHandle, time::timeout};
use tracing::error;

// Disconnect removes the pairing from Orca. Carry it only into the next
// receiver's successful startup, never into a later reload or another app.
pub(crate) struct DepartingOwner {
    instance: String,
    app: String,
    region: String,
    owner: String,
    bot_id: String,
    bot_name: String,
}

pub(super) async fn before_disconnect(
    client: &OrcaRpcClient,
    bundle: &AgentBundle,
    binding: &HandoffBinding,
) -> Option<DepartingOwner> {
    let apps = timeout(PROBE_TIMEOUT, fetch_orca_lark_apps(client))
        .await
        .ok()?
        .ok()?;
    let app = mode_poll::bound_app(&apps, binding)?;
    Some(DepartingOwner {
        instance: bundle.config.agent.id.clone(),
        app: app.app_id.clone(),
        region: app.region.clone(),
        owner: app.paired_owner()?.to_owned(),
        bot_id: binding.bot_id.clone(),
        bot_name: binding.bot_name.clone(),
    })
}

pub(crate) fn observe(
    bundle: &AgentBundle,
    api: &FeishuApi,
    client: Option<&OrcaRpcClient>,
    departing: Option<DepartingOwner>,
) -> Option<JoinHandle<()>> {
    let instance = bundle.config.agent.id.clone();
    let region = bundle.feishu_region();
    let cfg = bundle.config.orca.clone();
    let bot = cfg
        .bot_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let claimed = Store::open(&bundle.db_path).and_then(|store| {
        let change = store.claim_binding_change(&instance, bundle.config.agent.mode, bot)?;
        Ok((store, change))
    });
    let Ok((store, change)) = claimed else {
        error!(%instance, "could not record running binding for owner notification");
        return None;
    };
    let change = change?;
    let departing =
        departing.filter(|p| p.instance == instance && p.app == api.app_id() && p.region == region);
    let api = api.clone();
    let client = client.cloned();
    Some(tokio::spawn(async move {
        let client = match client {
            Some(c) => Some(c),
            None => timeout(PROBE_TIMEOUT, try_attach_running(&cfg))
                .await
                .ok()
                .flatten(),
        };
        let lookup = async {
            let apps = fetch_orca_lark_apps(client.as_ref()?).await.ok()?;
            let mut matches = apps
                .iter()
                .filter(|a| a.app_id == api.app_id() && a.region == region);
            let app = matches.next()?;
            // An ambiguous or pending pairing invalidates even an earlier owner.
            Some(if matches.next().is_none() {
                app.paired_owner().map(String::from)
            } else {
                None
            })
        };
        let owner = timeout(PROBE_TIMEOUT, lookup)
            .await
            .ok()
            .flatten()
            .unwrap_or_else(|| departing.as_ref().map(|p| p.owner.clone()));
        let Some(owner) = owner else {
            error!(%instance, "binding alert not sent: no verified paired Feishu owner");
            return;
        };
        let bots = match client {
            Some(c) => timeout(PROBE_TIMEOUT, fetch_orca_bots(&c))
                .await
                .ok()
                .and_then(Result::ok)
                .map(|(_, bots)| bots)
                .unwrap_or_default(),
            None => Vec::new(),
        };
        let text = message(&store, &instance, &change, &bots, departing.as_ref());
        let content = json!({"text":text}).to_string();
        let send = api.send_message("open_id", &owner, "text", &content);
        if !matches!(timeout(Duration::from_secs(10), send).await, Ok(Ok(id)) if !id.is_empty()) {
            error!(%instance, "binding alert DM not confirmed; not retrying");
        }
    }))
}

fn message(
    store: &Store,
    instance: &str,
    change: &BindingChange,
    bots: &[OrcaBotSummary],
    departing: Option<&DepartingOwner>,
) -> String {
    let label = |id: Option<&str>| {
        let Some(id) = id else {
            return "auto (bot_id 未设置)".to_owned();
        };
        let name = bots
            .iter()
            .find(|b| b.id == id)
            .map(|b| b.name.as_str())
            .or_else(|| {
                departing
                    .filter(|p| p.bot_id == id)
                    .map(|p| p.bot_name.as_str())
            })
            .and_then(status_name)
            .unwrap_or("unknown");
        format!("{name} ({})", status_name(id).unwrap_or("unknown"))
    };
    let audit = store.matching_binding_audit(change, |selector| {
        change.after_bot.as_deref().is_some_and(|id| {
            selector == id || find_bot_by_selector(bots, selector).is_some_and(|bot| bot.id == id)
        })
    });
    let source = match audit {
        Some((command, parent)) => format!(
            "匹配的放行记录：namo {command}，父进程：{}",
            status_name(&parent).unwrap_or("unknown")
        ),
        None => "no matching change record".into(),
    };
    format!(
        "Namo 绑定配置变更 · {}\n之前：mode={}，Bot={}\n现在：mode={}，Bot={}\n时间：{}\n{source}",
        status_name(instance).unwrap_or("unknown"),
        change.before_mode,
        label(change.before_bot.as_deref()),
        change.after_mode,
        label(change.after_bot.as_deref()),
        change.at
    )
}

#[cfg(test)]
mod tests;
