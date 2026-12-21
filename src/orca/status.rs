use super::{
    AgentBundle, BotTargetResolution, FeishuCredentials, HandoffBinding, OrcaLarkAppStatus,
    OrcaRpcClient, fetch_orca_bots, select_existing_orca_bot, sync_resolved_bot,
};

#[derive(Debug, Clone)]
pub(super) enum BindingConfig {
    Auto,
    Matched,
    Mismatch { id: String, name: String },
}

impl BindingConfig {
    pub(super) fn from_bundle(bundle: &AgentBundle) -> Self {
        if bundle
            .config
            .orca
            .bot_id
            .as_deref()
            .is_none_or(|id| id.trim().is_empty())
        {
            Self::Auto
        } else {
            Self::Matched
        }
    }
}

impl HandoffBinding {
    pub(super) fn mismatched(&self) -> bool {
        matches!(self.configured, BindingConfig::Mismatch { .. })
    }

    fn configured_bot(&self) -> String {
        match &self.configured {
            BindingConfig::Auto => format!("auto → {} ({})", self.bot_name, self.bot_id),
            BindingConfig::Matched => format!("{} ({})", self.bot_name, self.bot_id),
            BindingConfig::Mismatch { id, name } => format!("{name} ({id})"),
        }
    }

    pub(super) fn cli_status(&self) -> String {
        let mut text = format!(
            "orca: ws={} configured={} linked={} ({})",
            self.ws_state,
            self.configured_bot(),
            self.bot_name,
            self.bot_id
        );
        if self.mismatched() {
            text.push_str("\nERROR: Orca binding mismatch after reload; re-run with the intended bot, or restore agent.toml.");
        }
        text
    }

    pub(super) fn chat_status(&self, app: &OrcaLarkAppStatus) -> String {
        let live = app.bot_name.as_deref().unwrap_or(&self.bot_name);
        let mut text = format!(
            "当前模式：orca（整个应用直连 {live}，WS：{}）\n配置 Bot：{}\n实际绑定：{live} ({})",
            app.ws_state,
            self.configured_bot(),
            app.bot_id
        );
        if self.mismatched() {
            text.push_str("\n⚠️ 重载同步失败，配置与绑定不一致。请在本机重新指定目标 Bot，或恢复 agent.toml。");
        }
        text
    }

    pub(super) async fn reload(
        &mut self,
        client: &OrcaRpcClient,
        bundle: &AgentBundle,
        creds: &FeishuCredentials,
        force_reconnect: bool,
    ) -> bool {
        // Resolve once and never create a replacement bot during a hot reload.
        let catalog = fetch_orca_bots(client).await.ok();
        let target = catalog
            .as_ref()
            .map(|(_, bots)| select_existing_orca_bot(bots, bundle, Some(creds.app_id.trim())));
        let (id, name, reason) = match target {
            Some(BotTargetResolution::Matched { id, name }) => {
                if matches!(catalog, Some((true, _)))
                    && let Ok(updated) = sync_resolved_bot(
                        client,
                        bundle,
                        creds,
                        force_reconnect,
                        id.clone(),
                        name.clone(),
                    )
                    .await
                {
                    *self = updated;
                    return true;
                }
                (id, name, "handoff unavailable or refused")
            }
            _ => (
                bundle
                    .config
                    .orca
                    .bot_id
                    .clone()
                    .unwrap_or_else(|| "auto".into()),
                "unknown".into(),
                "could not resolve configured bot",
            ),
        };
        // Never forward an Orca error payload: it can contain connector credentials.
        tracing::error!(
            configured_bot_id = %id, configured_bot_name = %name,
            live_bot_id = %self.bot_id, live_bot_name = %self.bot_name,
            reason,
            "failed to re-sync Feishu handoff after reload; keeping the live binding"
        );
        self.configured = BindingConfig::Mismatch { id, name };
        false
    }
}
