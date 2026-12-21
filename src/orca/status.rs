use super::{
    AgentBundle, BotTargetResolution, FeishuCredentials, HandoffBinding, OrcaBotSummary,
    OrcaLarkAppStatus, OrcaRpcClient, PROBE_TIMEOUT, fetch_orca_bots, select_existing_orca_bot,
    sync_resolved_bot,
};
use crate::engine::status_name;
use std::time::Duration;

// Must stay below ui::print_welcome's 200ms Ping budget (and doctor::daemon_detail's PROBE_TIMEOUT).
const IPC_CATALOG_TIMEOUT: Duration = Duration::from_millis(100);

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

async fn lookup_bots(client: &OrcaRpcClient, timeout: Duration) -> Option<Vec<OrcaBotSummary>> {
    tokio::time::timeout(timeout, fetch_orca_bots(client))
        .await
        .ok()?
        .ok()
        .map(|(_, bots)| bots)
}

fn resolve_bot_name(
    bots: Option<&[OrcaBotSummary]>,
    target_id: &str,
    fallback: Option<&str>,
) -> Option<String> {
    let target_id = target_id.trim();
    if target_id.is_empty() {
        return None;
    }
    if let Some(catalog) = bots {
        return catalog
            .iter()
            .find(|b| b.id == target_id)
            .and_then(|b| status_name(&b.name))
            .map(str::to_owned);
    }
    fallback.and_then(status_name).map(str::to_owned)
}

fn format_bot_label(name: Option<&str>, id: &str) -> String {
    let safe_id = status_name(id).unwrap_or("unknown");
    match name.and_then(status_name) {
        Some(name) if name != safe_id => format!("{name} ({safe_id})"),
        _ => safe_id.to_string(),
    }
}

impl HandoffBinding {
    pub(super) fn mismatched(&self) -> bool {
        matches!(self.configured, BindingConfig::Mismatch { .. })
    }

    fn configured_bot(&self, bots: Option<&[OrcaBotSummary]>) -> String {
        let own_fallback = status_name(&self.bot_name);
        match &self.configured {
            BindingConfig::Auto => {
                let name = resolve_bot_name(bots, &self.bot_id, own_fallback);
                format!("auto → {}", format_bot_label(name.as_deref(), &self.bot_id))
            }
            BindingConfig::Matched => {
                let name = resolve_bot_name(bots, &self.bot_id, own_fallback);
                format_bot_label(name.as_deref(), &self.bot_id)
            }
            BindingConfig::Mismatch { id, name } => {
                let fallback = status_name(name).filter(|n| *n != "unknown");
                let resolved = resolve_bot_name(bots, id, fallback);
                format_bot_label(resolved.as_deref(), id)
            }
        }
    }

    pub(super) async fn resolve_cli_status(&self, client: Option<&OrcaRpcClient>) -> String {
        let bots = match client {
            Some(c) => lookup_bots(c, IPC_CATALOG_TIMEOUT).await,
            None => None,
        };
        self.format_cli_status(bots.as_deref())
    }

    pub(super) fn format_cli_status(&self, bots: Option<&[OrcaBotSummary]>) -> String {
        let linked_name = resolve_bot_name(bots, &self.bot_id, status_name(&self.bot_name));
        let mut text = format!(
            "orca: ws={} configured={} linked={}",
            self.ws_state,
            self.configured_bot(bots),
            format_bot_label(linked_name.as_deref(), &self.bot_id),
        );
        if let Some(app_name) = self.feishu_app_name.as_deref().and_then(status_name) {
            text.push_str(&format!(" feishu_app={app_name}"));
        }
        if self.mismatched() {
            text.push_str("\nERROR: Orca binding mismatch after reload; re-run with the intended bot, or restore agent.toml.");
        }
        text
    }

    pub(super) async fn resolve_chat_status(
        &self,
        client: &OrcaRpcClient,
        app: &OrcaLarkAppStatus,
    ) -> String {
        let bots = lookup_bots(client, PROBE_TIMEOUT).await;
        self.format_chat_status(app, bots.as_deref())
    }

    pub(super) fn format_chat_status(
        &self,
        app: &OrcaLarkAppStatus,
        bots: Option<&[OrcaBotSummary]>,
    ) -> String {
        // Never reuse `self.bot_name` if the live app points to a different bot ID.
        let live_fallback = (app.bot_id == self.bot_id)
            .then(|| status_name(&self.bot_name))
            .flatten();
        let live_name = resolve_bot_name(bots, &app.bot_id, live_fallback);
        let live_headline = live_name
            .as_deref()
            .or_else(|| status_name(&app.bot_id))
            .unwrap_or("unknown");
        let mut text = format!(
            "当前模式：orca（整个应用直连 {live_headline}，WS：{}）\n配置 Bot：{}\n实际绑定：{}",
            app.ws_state,
            self.configured_bot(bots),
            format_bot_label(live_name.as_deref(), &app.bot_id),
        );
        let app_name = app
            .feishu_app_name()
            .or_else(|| {
                (app.app_id == self.app_id)
                    .then_some(self.feishu_app_name.as_deref())
                    .flatten()
            })
            .and_then(status_name);
        if let Some(app_name) = app_name {
            text.push_str(&format!("\n飞书应用：{app_name}"));
        }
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::orca::{OrcaIpcState, fixture::Fixture, handle_orca_ipc_conn, sync_feishu_handoff};
    use serde_json::json;
    use std::sync::Arc;
    use tokio::io::{AsyncBufReadExt, BufReader};
    use tokio::net::UnixListener;
    use tokio::sync::RwLock;

    fn lark_app(app_id: &str, bot_id: &str, app_name: Option<&str>) -> OrcaLarkAppStatus {
        serde_json::from_value(json!({
            "appId": app_id,
            "region": "feishu",
            "botId": bot_id,
            "botName": app_name,
            "wsState": "connected",
            "ownerOpenId": "owner"
        }))
        .unwrap()
    }

    #[tokio::test]
    async fn status_and_ipc_separate_catalog_bot_name_from_feishu_app_name() {
        let f = Fixture::new().await;
        let creds = f.bundle.load_feishu_creds(None).unwrap();
        *f.catalog.lock().unwrap() = json!({
            "botsEnabled": true,
            "bots": [
                {
                    "id": "bot_alpha",
                    "name": "Alpha Worker",
                    "larkApps": [{ "appId": creds.app_id }]
                },
                {"id": "bot_beta", "name": "Beta Helper"}
            ]
        });
        *f.apps.lock().unwrap() = json!([{
            "appId": creds.app_id,
            "region": "feishu",
            "botId": "bot_alpha",
            "botName": "Feishu App Display",
            "wsState": "connected",
            "ownerOpenId": "owner"
        }]);

        let binding = sync_feishu_handoff(&f.client, &f.bundle, &creds, false)
            .await
            .unwrap();
        assert_eq!(binding.bot_id, "bot_alpha");
        assert_eq!(binding.bot_name, "Alpha Worker");
        assert_eq!(
            binding.feishu_app_name.as_deref(),
            Some("Feishu App Display")
        );

        f.calls.lock().unwrap().clear();
        let app = lark_app(&creds.app_id, "bot_alpha", Some("Feishu App Display"));
        let chat = binding.resolve_chat_status(&f.client, &app).await;
        assert!(chat.contains("当前模式：orca（整个应用直连 Alpha Worker，WS：connected）"));
        assert!(chat.contains("配置 Bot：auto → Alpha Worker (bot_alpha)"));
        assert!(chat.contains("实际绑定：Alpha Worker (bot_alpha)"));
        assert!(chat.contains("飞书应用：Feishu App Display"));
        assert!(!chat.contains("直连 Feishu App Display"));
        assert!(!chat.contains("配置 Bot：Feishu App Display"));
        assert!(!chat.contains("实际绑定：Feishu App Display"));

        let listener = UnixListener::bind(&f.bundle.ipc_socket).unwrap();
        let ipc_state = Arc::new(RwLock::new(OrcaIpcState::new(
            binding,
            Some(f.client.clone()),
        )));
        let (cli, ()) = tokio::join!(crate::doctor::daemon_status(&f.bundle), async {
            let (stream, _) = listener.accept().await.unwrap();
            handle_orca_ipc_conn(stream, ipc_state).await.unwrap();
        });
        assert!(cli.contains("orca: ws=connected"));
        assert!(cli.contains("configured=auto → Alpha Worker (bot_alpha)"));
        assert!(cli.contains("linked=Alpha Worker (bot_alpha)"));
        assert!(cli.contains("feishu_app=Feishu App Display"));
        assert!(!cli.contains("configured=Feishu App Display"));
        assert!(!cli.contains("linked=Feishu App Display"));

        // One `bots.list` call for `/status` and one for IPC `Ping`.
        let bots_list_calls = f
            .calls
            .lock()
            .unwrap()
            .iter()
            .filter(|(m, _)| m == "bots.list")
            .count();
        assert_eq!(bots_list_calls, 2);
    }

    #[test]
    fn different_configured_and_live_bot_ids_never_cross_reuse_names() {
        let mut binding = HandoffBinding {
            configured: BindingConfig::Mismatch {
                id: "bot_cfg".into(),
                name: "Cached Configured".into(),
            },
            bot_id: "bot_live".into(),
            bot_name: "Cached Live".into(),
            app_id: "cli_test_app".into(),
            feishu_app_name: Some("Feishu App Display".into()),
            region: "feishu".into(),
            ws_state: "connected".into(),
            pairing_code: None,
            status: "connected".into(),
        };
        let app = lark_app("cli_test_app", "bot_live", Some("Feishu App Display"));
        let bots = vec![
            OrcaBotSummary {
                id: "bot_cfg".into(),
                name: "Catalog Configured".into(),
                agent: None,
                model: None,
                paused: false,
                lark_apps: vec![],
            },
            OrcaBotSummary {
                id: "bot_live".into(),
                name: "Catalog Live".into(),
                agent: None,
                model: None,
                paused: false,
                lark_apps: vec![],
            },
        ];

        let chat = binding.format_chat_status(&app, Some(&bots));
        assert!(chat.contains("直连 Catalog Live"));
        assert!(chat.contains("配置 Bot：Catalog Configured (bot_cfg)"));
        assert!(chat.contains("实际绑定：Catalog Live (bot_live)"));
        assert!(chat.contains("飞书应用：Feishu App Display"));
        assert!(chat.contains("重载同步失败"));

        let cli = binding.format_cli_status(Some(&bots));
        assert!(cli.contains("configured=Catalog Configured (bot_cfg)"));
        assert!(cli.contains("linked=Catalog Live (bot_live)"));
        assert!(cli.contains("feishu_app=Feishu App Display"));
        assert!(cli.contains("ERROR: Orca binding mismatch"));

        // Live app points to a third bot ID missing from the catalog: never borrow `binding.bot_name` or app name.
        let different_live = lark_app("cli_test_app", "bot_other", Some("Feishu App Display"));
        let chat_other = binding.format_chat_status(&different_live, Some(&bots));
        assert!(chat_other.contains("直连 bot_other"));
        assert!(chat_other.contains("配置 Bot：Catalog Configured (bot_cfg)"));
        assert!(chat_other.contains("实际绑定：bot_other"));
        assert!(!chat_other.contains("实际绑定：Cached Live"));
        assert!(!chat_other.contains("实际绑定：Catalog Live"));
        assert!(!chat_other.contains("实际绑定：Feishu App Display"));

        // Configured ID missing/unknown while live ID is in catalog: never cross-use live name.
        binding.configured = BindingConfig::Mismatch {
            id: "bot_missing".into(),
            name: "unknown".into(),
        };
        let chat_missing_cfg = binding.format_chat_status(&app, Some(&bots[1..]));
        assert!(chat_missing_cfg.contains("配置 Bot：bot_missing\n"));
        assert!(chat_missing_cfg.contains("实际绑定：Catalog Live (bot_live)"));
        let cli_missing_cfg = binding.format_cli_status(Some(&bots[1..]));
        assert!(cli_missing_cfg.contains("configured=bot_missing "));
        assert!(cli_missing_cfg.contains("linked=Catalog Live (bot_live)"));

        // Mismatch target ID with surrounding whitespace still resolves in catalog lookup.
        binding.configured = BindingConfig::Mismatch {
            id: "  bot_cfg  ".into(),
            name: "unknown".into(),
        };
        let chat_trimmed = binding.format_chat_status(&app, Some(&bots));
        assert!(chat_trimmed.contains("配置 Bot：Catalog Configured (bot_cfg)"));
        assert!(chat_trimmed.contains("实际绑定：Catalog Live (bot_live)"));
        let cli_trimmed = binding.format_cli_status(Some(&bots));
        assert!(cli_trimmed.contains("configured=Catalog Configured (bot_cfg)"));
        assert!(cli_trimmed.contains("linked=Catalog Live (bot_live)"));
    }

    #[tokio::test]
    async fn ping_falls_back_within_200ms_caller_budget_when_catalog_stalls_and_updates_on_rename()
    {
        use crate::daemon::{IpcRequest, send_ipc};
        use tokio::sync::oneshot;

        let f = Fixture::new().await;
        let creds = f.bundle.load_feishu_creds(None).unwrap();
        *f.catalog.lock().unwrap() = json!({
            "botsEnabled": true,
            "bots": [{
                "id": "bot_alpha",
                "name": "Alpha Worker",
                "larkApps": [{ "appId": creds.app_id }]
            }]
        });

        let binding = HandoffBinding {
            configured: BindingConfig::Matched,
            bot_id: "bot_alpha".into(),
            bot_name: "Alpha Worker".into(),
            app_id: creds.app_id.clone(),
            feishu_app_name: Some("Feishu App Display".into()),
            region: "feishu".into(),
            ws_state: "connected".into(),
            pairing_code: None,
            status: "connected".into(),
        };

        // 1. Healthy catalog succeeds within the 200ms `print_welcome` budget and separates names.
        let listener = UnixListener::bind(&f.bundle.ipc_socket).unwrap();
        let ipc_state = Arc::new(RwLock::new(OrcaIpcState::new(
            binding.clone(),
            Some(f.client.clone()),
        )));
        let (resp, ()) = tokio::join!(
            tokio::time::timeout(
                Duration::from_millis(200),
                send_ipc(&f.bundle.ipc_socket, &IpcRequest::Ping),
            ),
            async {
                let (stream, _) = listener.accept().await.unwrap();
                handle_orca_ipc_conn(stream, ipc_state.clone())
                    .await
                    .unwrap();
            }
        );
        let resp = resp.expect("healthy Ping exceeded 200ms budget").unwrap();
        assert!(resp.ok);
        assert!(resp.message.contains("configured=Alpha Worker (bot_alpha)"));
        assert!(resp.message.contains("linked=Alpha Worker (bot_alpha)"));
        assert!(resp.message.contains("feishu_app=Feishu App Display"));

        // 2. Catalog rename is reflected in both `/status` and `Ping` without mutating `binding`.
        *f.catalog.lock().unwrap() = json!({
            "botsEnabled": true,
            "bots": [{
                "id": "bot_alpha",
                "name": "Alpha Renamed",
                "larkApps": [{ "appId": creds.app_id }]
            }]
        });
        let app = lark_app(&creds.app_id, "bot_alpha", Some("Feishu App Display"));
        let chat_renamed = binding.resolve_chat_status(&f.client, &app).await;
        assert!(chat_renamed.contains("直连 Alpha Renamed"));
        assert!(chat_renamed.contains("配置 Bot：Alpha Renamed (bot_alpha)"));
        assert!(chat_renamed.contains("实际绑定：Alpha Renamed (bot_alpha)"));
        assert!(chat_renamed.contains("飞书应用：Feishu App Display"));

        let (resp_renamed, ()) = tokio::join!(
            tokio::time::timeout(
                Duration::from_millis(200),
                send_ipc(&f.bundle.ipc_socket, &IpcRequest::Ping),
            ),
            async {
                let (stream, _) = listener.accept().await.unwrap();
                handle_orca_ipc_conn(stream, ipc_state.clone())
                    .await
                    .unwrap();
            }
        );
        let resp_renamed = resp_renamed
            .expect("renamed Ping exceeded 200ms budget")
            .unwrap();
        assert!(resp_renamed.ok);
        assert!(
            resp_renamed
                .message
                .contains("configured=Alpha Renamed (bot_alpha)")
        );
        assert!(
            resp_renamed
                .message
                .contains("linked=Alpha Renamed (bot_alpha)")
        );
        assert!(
            resp_renamed
                .message
                .contains("feishu_app=Feishu App Display")
        );

        // 3. Controllable unfinished `bots.list` still lets `Ping` reply within 200ms.
        let stalled_dir = tempfile::tempdir().unwrap();
        let stalled_sock = stalled_dir.path().join("stalled-ping.sock");
        let stalled_listener = UnixListener::bind(&stalled_sock).unwrap();
        std::fs::write(
            stalled_dir.path().join("orca-runtime.json"),
            serde_json::to_string(&json!({
                "runtimeId": "stalled-ping-rt",
                "pid": std::process::id(),
                "transports": [{ "kind": "unix", "endpoint": stalled_sock.display().to_string() }],
                "authToken": "tok-stalled-ping"
            }))
            .unwrap(),
        )
        .unwrap();
        let (release_tx, release_rx) = oneshot::channel::<()>();
        let stalled_server = tokio::spawn(async move {
            let mut held = Vec::new();
            let mut release_rx = Some(release_rx);
            loop {
                tokio::select! {
                    Ok((stream, _)) = stalled_listener.accept() => {
                        let mut reader = BufReader::new(stream);
                        let mut line = String::new();
                        let _ = reader.read_line(&mut line).await;
                        held.push(reader);
                    }
                    _ = async {
                        if let Some(rx) = release_rx.take() {
                            let _ = rx.await;
                        } else {
                            std::future::pending::<()>().await;
                        }
                    } => break,
                }
            }
        });
        let stalled_client = OrcaRpcClient::from_user_data_dir(stalled_dir.path()).unwrap();

        let mismatch_binding = HandoffBinding {
            configured: BindingConfig::Mismatch {
                id: "bot_cfg".into(),
                name: "unknown".into(),
            },
            bot_id: "bot_alpha".into(),
            bot_name: "Alpha Worker".into(),
            app_id: creds.app_id,
            feishu_app_name: Some("Feishu App Display".into()),
            region: "feishu".into(),
            ws_state: "connected".into(),
            pairing_code: None,
            status: "connected".into(),
        };
        ipc_state.write().await.binding = mismatch_binding;
        ipc_state.write().await.client = Some(stalled_client);

        let (resp_stalled, server_res) = tokio::join!(
            tokio::time::timeout(
                Duration::from_millis(200),
                send_ipc(&f.bundle.ipc_socket, &IpcRequest::Ping),
            ),
            async {
                let (stream, _) = listener.accept().await.unwrap();
                handle_orca_ipc_conn(stream, ipc_state).await
            }
        );
        let _ = release_tx.send(());
        stalled_server.abort();

        let resp_stalled = resp_stalled
            .expect("stalled catalog caused Ping to miss 200ms caller budget")
            .unwrap();
        server_res.unwrap();
        assert!(resp_stalled.ok);
        assert!(resp_stalled.message.contains("configured=bot_cfg "));
        assert!(
            resp_stalled
                .message
                .contains("linked=Alpha Worker (bot_alpha)")
        );
        assert!(
            resp_stalled
                .message
                .contains("feishu_app=Feishu App Display")
        );
        assert!(!resp_stalled.message.contains("configured=Alpha Worker"));
        assert!(
            !resp_stalled
                .message
                .contains("configured=Feishu App Display")
        );
        assert!(!resp_stalled.message.contains("linked=Feishu App Display"));
    }

    #[tokio::test]
    async fn missing_empty_and_failed_catalog_queries_fall_back_safely() {
        let f = Fixture::new().await;
        let creds = f.bundle.load_feishu_creds(None).unwrap();
        let app = lark_app(&creds.app_id, "bot_alpha", Some("Feishu App Display"));
        let binding_with_empty_cache = HandoffBinding {
            configured: BindingConfig::Matched,
            bot_id: "bot_alpha".into(),
            bot_name: String::new(),
            app_id: creds.app_id.clone(),
            feishu_app_name: Some("Feishu App Display".into()),
            region: "feishu".into(),
            ws_state: "connected".into(),
            pairing_code: None,
            status: "connected".into(),
        };

        // 1. Missing record + empty/whitespace name in catalog both fall back to ID.
        for catalog_json in [
            json!({"botsEnabled": true, "bots": []}),
            json!({"botsEnabled": true, "bots": [{"id": "bot_alpha", "name": "   "}]}),
            json!({"botsEnabled": true, "bots": "invalid_payload"}),
        ] {
            *f.catalog.lock().unwrap() = catalog_json;
            let chat = binding_with_empty_cache
                .resolve_chat_status(&f.client, &app)
                .await;
            assert!(chat.contains("直连 bot_alpha"));
            assert!(chat.contains("配置 Bot：bot_alpha\n"));
            assert!(chat.contains("实际绑定：bot_alpha\n"));
            assert!(chat.contains("飞书应用：Feishu App Display"));
            assert!(!chat.contains("配置 Bot：Feishu App Display"));
            assert!(!chat.contains("实际绑定：Feishu App Display"));

            let cli = binding_with_empty_cache
                .resolve_cli_status(Some(&f.client))
                .await;
            assert!(cli.contains("configured=bot_alpha "));
            assert!(cli.contains("linked=bot_alpha "));
            assert!(cli.contains("feishu_app=Feishu App Display"));
            assert!(!cli.contains("configured=Feishu App Display"));
            assert!(!cli.contains("linked=Feishu App Display"));
        }

        // 2. When catalog RPC fails, a valid cached Orca bot name for the same ID is still used.
        let binding_with_cached = HandoffBinding {
            bot_name: "Alpha Worker".into(),
            ..binding_with_empty_cache.clone()
        };
        let chat_cached = binding_with_cached
            .resolve_chat_status(&f.client, &app)
            .await;
        assert!(chat_cached.contains("配置 Bot：Alpha Worker (bot_alpha)"));
        assert!(chat_cached.contains("实际绑定：Alpha Worker (bot_alpha)"));
        assert!(chat_cached.contains("飞书应用：Feishu App Display"));

        // 3. A stalled `bots.list` RPC still completes boundedly inside IPC (`daemon_status`).
        let stalled_dir = tempfile::tempdir().unwrap();
        let stalled_sock = stalled_dir.path().join("stalled.sock");
        let stalled_listener = UnixListener::bind(&stalled_sock).unwrap();
        std::fs::write(
            stalled_dir.path().join("orca-runtime.json"),
            serde_json::to_string(&json!({
                "runtimeId": "stalled-rt",
                "pid": std::process::id(),
                "transports": [{ "kind": "unix", "endpoint": stalled_sock.display().to_string() }],
                "authToken": "tok-stalled"
            }))
            .unwrap(),
        )
        .unwrap();
        let _stalled_server = tokio::spawn(async move {
            let mut held = Vec::new();
            while let Ok((stream, _)) = stalled_listener.accept().await {
                let mut reader = BufReader::new(stream);
                let mut line = String::new();
                let _ = reader.read_line(&mut line).await;
                held.push(reader);
            }
        });
        let stalled_client = OrcaRpcClient::from_user_data_dir(stalled_dir.path()).unwrap();
        let ipc_listener = UnixListener::bind(&f.bundle.ipc_socket).unwrap();
        let ipc_state = Arc::new(RwLock::new(OrcaIpcState::new(
            binding_with_empty_cache,
            Some(stalled_client),
        )));
        let (cli, ()) = tokio::join!(crate::doctor::daemon_status(&f.bundle), async {
            let (stream, _) = ipc_listener.accept().await.unwrap();
            handle_orca_ipc_conn(stream, ipc_state).await.unwrap();
        });
        assert!(cli.contains("daemon: running"));
        assert!(
            cli.contains("configured=bot_alpha linked=bot_alpha feishu_app=Feishu App Display")
        );
    }
}
