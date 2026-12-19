use anyhow::{Context, Result};
use notify::{Event, RecommendedWatcher, RecursiveMode, Watcher};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{Mutex, Notify, RwLock, Semaphore, mpsc, watch};
use tracing::{error, info, warn};

use crate::config::{
    AgentBundle, AgentMode, set_agent_mode_in_dir, set_orca_bot_id_in_dir,
};
use crate::daemon::{IpcRequest, IpcResponse};
use crate::db::Store;
use crate::engine::ToolStepInfo;
use crate::feishu::api::FeishuApi;
use crate::feishu::card::{self, CardPhase, CardRenderState};
use crate::feishu::ws::run_ws_loop;
use crate::feishu::{
    CardDelivery, InFlightGuard, InboundMessage, format_shutdown_interrupted_body,
    parse_inbound_event, prepare_outbound_reply, send_plain_reply_to,
};
use crate::orca::{
    BotTargetResolution, OrcaAgentRow, OrcaProject, OrcaReadEntry, OrcaRpcClient, OrcaWorktree,
    check_orca_readiness, ensure_orca_runtime, fetch_orca_bots, format_bot_selection_help,
    launch_orca_chat_in_worktree, list_orca_agents, list_orca_bot_chats, list_orca_projects,
    list_orca_worktrees, preview_orca_bot_target, read_orca_agent_session,
    send_orca_agent_message, strip_orca_session_prefix, try_attach_running,
    wait_orca_agent_request,
};

const HUB_SESSION_ENGINE: &str = "orca-hub";
const HUB_READ_LIMIT: usize = 40;
const HUB_POLL_INTERVAL: Duration = Duration::from_millis(700);
const DEFAULT_SESSIONS_LIMIT: usize = 15;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HubExit {
    Shutdown,
    SwitchMode {
        target: AgentMode,
        origin_chat_id: Option<String>,
    },
}

#[derive(Debug, Clone)]
struct HubTarget {
    orca_session_id: String,
    label: String,
    agent: String,
}

#[derive(Debug, Clone)]
struct CachedWorktreeItem {
    id: String,
    project_name: String,
    display_name: String,
    branch: String,
    path: String,
    chat_count: usize,
}

#[derive(Debug, Clone)]
struct CachedSessionItem {
    orca_session_id: String,
    label: String,
    agent: String,
    state: String,
    is_bot: bool,
    snippet: Option<String>,
}

#[derive(Debug, Clone)]
struct CachedBotItem {
    id: String,
    name: String,
    agent: Option<String>,
    paused: bool,
    home_session_id: Option<String>,
    all_chat_ids: Vec<(String, bool)>, // (orca_session_id, is_home)
}

#[derive(Default, Clone)]
struct ChatBrowseCache {
    worktrees: Vec<CachedWorktreeItem>,
    sessions: Vec<CachedSessionItem>,
    bots: Vec<CachedBotItem>,
}

enum HubSlashAction {
    ReplyOnly(String),
    SwitchMode {
        target: AgentMode,
        reply: String,
        bot_id_to_save: Option<String>,
    },
}

#[derive(Clone)]
struct OrcaHubRuntime {
    bundle: Arc<RwLock<AgentBundle>>,
    store: Store,
    api: FeishuApi,
    orca: Arc<RwLock<OrcaRpcClient>>,
    extra_allow_users: Vec<String>,
    bot_open_id: Arc<RwLock<Option<String>>>,
    chat_locks: Arc<Mutex<HashMap<String, Arc<Mutex<()>>>>>,
    concurrency_sem: Arc<Semaphore>,
    targets: Arc<Mutex<HashMap<String, HubTarget>>>,
    browse_cache: Arc<Mutex<HashMap<String, ChatBrowseCache>>>,
    mode_switch_tx: mpsc::UnboundedSender<(AgentMode, Option<String>)>,
    pending_mode_origin: Arc<Mutex<Option<String>>>,
    shutdown_tx: watch::Sender<bool>,
    in_flight: Arc<AtomicUsize>,
    in_flight_notify: Arc<Notify>,
}

/// Runs `namo up` in `mode = "orca-hub"`:
/// - Namo retains ownership of Feishu WebSocket + CardKit 2.0 streaming cards + allowlists.
/// - Slash commands (`/projects`, `/sessions`, `/bots`, `/use`, `/bot`, `/history`, `/new`, `/status`, `/mode`)
///   query Orca locally over its Unix socket with zero LLM tokens.
/// - Normal messages stream directly into the selected Orca `chat` session or Bot Home Chat,
///   staying live-synced with `Orca.app`.
pub async fn run_orca_hub(
    agent_dir: &Path,
    creds_override: Option<&Path>,
    extra_allow_users: Vec<String>,
    switched_notify_chat: Option<String>,
) -> Result<HubExit> {
    let initial = AgentBundle::load(agent_dir)?;
    let creds = initial.load_feishu_creds(creds_override)?;
    let api_host = initial.feishu_api_host().to_string();
    let store = Store::open(&initial.db_path)?;
    let concurrency = initial.config.agent.concurrency;
    let ipc_socket = initial.ipc_socket.clone();
    let watch_dir = initial.dir.clone();

    let access = &initial.config.access;
    let user_count = access.allow_users.len() + extra_allow_users.len();
    info!(
        agent = %initial.config.agent.id,
        mode = "orca-hub",
        launch = %initial.config.orca.launch.as_str(),
        allow_all = access.allow_all,
        allow_users = user_count,
        allow_chats = access.allow_chats.len(),
        card_mode = %initial.config.feishu.as_ref().map(|f| f.card.mode.as_str()).unwrap_or("plain"),
        "namo up starting in Orca Hub router mode"
    );

    let mut managed = ensure_orca_runtime(&initial.config.orca).await?;
    let initial_orca_pid = managed.client.metadata.pid;
    info!(
        pid = initial_orca_pid,
        user_data = %managed.client.user_data_path.display(),
        attached_existing = managed.attached_existing,
        "connected to Orca runtime for orca-hub mode"
    );

    let (mode_switch_tx, mut mode_switch_rx) =
        mpsc::unbounded_channel::<(AgentMode, Option<String>)>();
    let pending_mode_origin: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
    let (shutdown_tx, _) = watch::channel(false);

    let bundle_lock = Arc::new(RwLock::new(initial));
    let orca_lock = Arc::new(RwLock::new(managed.client.clone()));
    let api = FeishuApi::new(api_host.clone(), creds.clone());

    let runtime = Arc::new(OrcaHubRuntime {
        bundle: bundle_lock.clone(),
        store: store.clone(),
        api: api.clone(),
        orca: orca_lock.clone(),
        extra_allow_users,
        bot_open_id: Arc::new(RwLock::new(None)),
        chat_locks: Arc::new(Mutex::new(HashMap::new())),
        concurrency_sem: Arc::new(Semaphore::new(concurrency.max(1))),
        targets: Arc::new(Mutex::new(HashMap::new())),
        browse_cache: Arc::new(Mutex::new(HashMap::new())),
        mode_switch_tx: mode_switch_tx.clone(),
        pending_mode_origin: pending_mode_origin.clone(),
        shutdown_tx,
        in_flight: Arc::new(AtomicUsize::new(0)),
        in_flight_notify: Arc::new(Notify::new()),
    });
    runtime.init_bot_identity().await;

    // 1. Hot-reload watcher for agent.toml & agent.md (also detects live switch to native / orca)
    let _watcher = start_hub_watcher(watch_dir, bundle_lock.clone(), mode_switch_tx);

    // 2. Unix domain socket IPC server (`namo status`, `namo doctor`, `namo ask`, `namo inbox --release`)
    let rt_ipc = runtime.clone();
    let store_ipc = store.clone();
    let sock_path = ipc_socket.clone();
    let ipc_task = tokio::spawn(async move {
        if let Err(e) = serve_hub_ipc(&sock_path, rt_ipc, store_ipc).await {
            error!("orca-hub IPC server error: {e}");
        }
    });

    // 3. Feishu WebSocket long-connection loop
    let (ev_tx, mut ev_rx) = mpsc::unbounded_channel();
    let ws_task = tokio::spawn(run_ws_loop(api_host, creds, ev_tx));

    if let Some(cid) = switched_notify_chat.as_deref() {
        let active_hint = match runtime.resolve_active_target(cid).await {
            Some(t) => format!(
                "\n- 当前绑定目标：**{}**（`{}` · `{}`）",
                t.label,
                t.agent,
                short_id(&t.orca_session_id)
            ),
            None => "\n- 当前未绑定会话：发送 `/bots` 或 `/sessions` 选择对话目标".to_string(),
        };
        let notice = format!(
            "✅ 已进入 `orca-hub` 模式（已连接本机 Orca pid=`{initial_orca_pid}`）。{active_hint}\n\
             - 常用指令：`/projects` · `/sessions` · `/bots` · `/use <编号>` · `/bot <名称>` · `/new <项目>` · `/history` · `/help`\n\
             - 切换模式：`/mode native` | `/mode orca [Bot名]`"
        );
        if let Err(e) = api.send_markdown_post(cid, &notice).await {
            warn!("failed to send orca-hub confirmation to Feishu: {e}");
        }
    }

    let rt_ev = runtime.clone();
    let mut dispatch_task = tokio::spawn(async move {
        while let Some(ev) = ev_rx.recv().await {
            rt_ev.clone().handle_raw_event(ev).await;
        }
    });

    let poll_secs = bundle_lock
        .read()
        .await
        .config
        .orca
        .poll_interval_secs
        .max(5);
    let mut health_tick = tokio::time::interval(Duration::from_secs(poll_secs));
    health_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    health_tick.tick().await;

    let exit_reason = loop {
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {
                info!("received SIGINT, shutting down orca-hub");
                break HubExit::Shutdown;
            }
            _ = sigterm_wait() => {
                info!("received SIGTERM, shutting down orca-hub");
                break HubExit::Shutdown;
            }
            Some((target, origin_chat_id)) = mode_switch_rx.recv() => {
                let resolved_origin = origin_chat_id.or(pending_mode_origin.lock().await.take());
                info!(target = %target, "agent.toml switched mode away from `orca-hub`; closing Feishu WS");
                break HubExit::SwitchMode {
                    target,
                    origin_chat_id: resolved_origin,
                };
            }
            _ = health_tick.tick() => {
                let cfg = bundle_lock.read().await.config.orca.clone();
                if let Some(child) = managed.managed_child.as_mut()
                    && let Ok(Some(status)) = child.try_wait()
                {
                    warn!("Namo-managed `orca serve` exited ({status}) in orca-hub; recovering");
                    managed.managed_child = None;
                    if let Ok(next) = ensure_orca_runtime(&cfg).await {
                        *orca_lock.write().await = next.client.clone();
                        managed = next;
                    }
                    continue;
                }
                let current_client = orca_lock.read().await.clone();
                if current_client.ping().await.is_err()
                    && let Some(reattached) = try_attach_running(&cfg).await
                {
                    info!(
                        pid = reattached.metadata.pid,
                        "re-attached to restarted Orca runtime in orca-hub mode"
                    );
                    *orca_lock.write().await = reattached;
                }
            }
            _ = &mut dispatch_task => {
                break HubExit::Shutdown;
            }
        }
    };

    ws_task.abort();
    ipc_task.abort();

    runtime.begin_shutdown();
    runtime.wait_in_flight(Duration::from_secs(5)).await;

    // Stop Namo-managed `orca serve` on full shutdown or switch to `native`;
    // when switching to `orca`, let Orca stay alive if we attached externally (managed_child is None).
    if matches!(
        exit_reason,
        HubExit::Shutdown
            | HubExit::SwitchMode {
                target: AgentMode::Native,
                ..
            }
    ) {
        managed.stop_managed_child().await;
    }

    let _ = std::fs::remove_file(&ipc_socket);
    Ok(exit_reason)
}

impl OrcaHubRuntime {
    fn begin_shutdown(&self) {
        let _ = self.shutdown_tx.send(true);
    }

    fn is_shutting_down(&self) -> bool {
        *self.shutdown_tx.borrow()
    }

    async fn wait_in_flight(&self, max_wait: Duration) {
        let active = self.in_flight.load(Ordering::SeqCst);
        if active == 0 {
            return;
        }
        info!(active, "waiting for in-flight orca-hub turns to flush");
        let _ = tokio::time::timeout(max_wait, async {
            while self.in_flight.load(Ordering::SeqCst) > 0 {
                self.in_flight_notify.notified().await;
            }
        })
        .await;
    }

    async fn init_bot_identity(&self) {
        if let Ok(info) = self.api.get_bot_info().await
            && let Some(oid) = info.pointer("/bot/open_id").and_then(|x| x.as_str())
        {
            *self.bot_open_id.write().await = Some(oid.to_string());
            info!(bot_open_id = oid, "resolved Feishu bot open_id (orca-hub)");
        }
    }

    async fn orca_client(&self) -> OrcaRpcClient {
        self.orca.read().await.clone()
    }

    async fn reconnect_orca_if_possible(&self) -> Option<OrcaRpcClient> {
        let cfg = self.bundle.read().await.config.orca.clone();
        if let Some(fresh) = try_attach_running(&cfg).await {
            info!(
                pid = fresh.metadata.pid,
                "re-attached to Orca runtime on demand"
            );
            *self.orca.write().await = fresh.clone();
            return Some(fresh);
        }
        None
    }

    async fn handle_raw_event(self: Arc<Self>, ev: Value) {
        let ev_type = ev
            .pointer("/header/event_type")
            .and_then(|x| x.as_str())
            .unwrap_or("");
        if ev_type != "im.message.receive_v1" {
            return;
        }
        let bot_oid = self.bot_open_id.read().await.clone();
        let Some(mut msg) = parse_inbound_event(&ev, bot_oid.as_deref()) else {
            return;
        };

        if let Some(bot_id) = bot_oid.as_deref()
            && msg.sender_open_id == bot_id
        {
            return;
        }

        match self.store.record_message(
            &msg.message_id,
            &msg.chat_id,
            &msg.sender_open_id,
            "in",
            &msg.text,
        ) {
            Ok(false) => return,
            Ok(true) => {}
            Err(e) => warn!("failed to persist inbound message (orca-hub): {e}"),
        }

        let bundle = self.bundle.read().await.clone();
        let access = &bundle.config.access;
        if msg.chat_type == "group" && access.require_mention_in_group && !msg.mentions_bot {
            return;
        }
        let allowed = access.allow_all
            || access.allow_users.iter().any(|u| u == &msg.sender_open_id)
            || self
                .extra_allow_users
                .iter()
                .any(|u| u == &msg.sender_open_id)
            || access.allow_chats.iter().any(|c| c == &msg.chat_id);

        if !allowed {
            warn!(
                sender = %msg.sender_open_id,
                chat = %msg.chat_id,
                chat_type = %msg.chat_type,
                "denied sender in orca-hub mode"
            );
            if access.quarantine_unknown {
                let qid = uuid::Uuid::new_v4().to_string()[..8].to_string();
                let _ = self.store.add_quarantine(
                    &qid,
                    &msg.message_id,
                    &msg.chat_id,
                    &msg.sender_open_id,
                    &msg.text,
                );
            }
            return;
        }

        if bundle
            .config
            .feishu
            .as_ref()
            .map(|f| f.download_attachments)
            .unwrap_or(true)
        {
            msg.attachments = self.download_attachments(&ev, &msg.message_id, &bundle).await;
        }

        let rt = self.clone();
        tokio::spawn(async move {
            if let Err(e) = rt.process_authorized_message(msg).await {
                error!("failed to process Feishu message in orca-hub: {e}");
            }
        });
    }

    async fn dispatch_synthetic_prompt(
        self: Arc<Self>,
        chat_id: String,
        prompt: String,
    ) -> Result<()> {
        let msg = InboundMessage {
            message_id: format!("namo_syn_{}", uuid::Uuid::new_v4()),
            chat_id,
            chat_type: "p2p".into(),
            sender_open_id: "namo-trigger".into(),
            text: prompt,
            attachments: Vec::new(),
            mentions_bot: true,
        };
        self.process_authorized_message(msg).await
    }

    async fn download_attachments(
        &self,
        ev: &Value,
        message_id: &str,
        bundle: &AgentBundle,
    ) -> Vec<PathBuf> {
        let mut out = Vec::new();
        let Some(msg) = ev.pointer("/event/message") else {
            return out;
        };
        let msg_type = msg
            .get("message_type")
            .and_then(|x| x.as_str())
            .unwrap_or("");
        let raw_content = msg.get("content").and_then(|x| x.as_str()).unwrap_or("{}");
        let parsed: Value = serde_json::from_str(raw_content).unwrap_or_else(|_| json!({}));

        match msg_type {
            "image" => {
                if let Some(key) = parsed.get("image_key").and_then(|x| x.as_str()) {
                    let dest = bundle.attachments_dir.join(format!("{message_id}_{key}.png"));
                    if self
                        .api
                        .download_resource(message_id, key, "image", &dest)
                        .await
                        .is_ok()
                    {
                        out.push(dest);
                    }
                }
            }
            "file" | "audio" | "media" => {
                if let Some(key) = parsed.get("file_key").and_then(|x| x.as_str()) {
                    let fname = parsed
                        .get("file_name")
                        .and_then(|x| x.as_str())
                        .unwrap_or("attachment.bin");
                    let safe = fname.replace(['/', '\\'], "_");
                    let dest = bundle.attachments_dir.join(format!("{message_id}_{safe}"));
                    if self
                        .api
                        .download_resource(message_id, key, "file", &dest)
                        .await
                        .is_ok()
                    {
                        out.push(dest);
                    }
                }
            }
            _ => {}
        }
        out
    }

    async fn process_authorized_message(&self, msg: InboundMessage) -> Result<()> {
        let lock = {
            let mut map = self.chat_locks.lock().await;
            map.entry(msg.chat_id.clone())
                .or_insert_with(|| Arc::new(Mutex::new(())))
                .clone()
        };
        let _chat_guard = lock.lock().await;
        let _conc_permit = self.concurrency_sem.acquire().await?;
        if self.is_shutting_down() {
            return Ok(());
        }
        let _in_flight_guard =
            InFlightGuard::new(self.in_flight.clone(), self.in_flight_notify.clone());

        let trimmed = msg.text.trim();
        if let Some(action) = self.maybe_handle_slash_command(&msg.chat_id, trimmed).await {
            match action {
                HubSlashAction::ReplyOnly(reply) => {
                    send_plain_reply_to(&self.api, &msg, &reply).await?;
                }
                HubSlashAction::SwitchMode {
                    target,
                    reply,
                    bot_id_to_save,
                } => {
                    let bundle_dir = self.bundle.read().await.dir.clone();
                    send_plain_reply_to(&self.api, &msg, &reply).await?;
                    *self.pending_mode_origin.lock().await = Some(msg.chat_id.clone());
                    if let Some(bid) = bot_id_to_save.as_deref()
                        && let Err(e) = set_orca_bot_id_in_dir(&bundle_dir, bid)
                    {
                        *self.pending_mode_origin.lock().await = None;
                        send_plain_reply_to(
                            &self.api,
                            &msg,
                            &format!("切换模式失败（写入 `[orca].bot_id` 出错）：`{e}`"),
                        )
                        .await?;
                        return Ok(());
                    }
                    if let Err(e) = set_agent_mode_in_dir(&bundle_dir, target) {
                        *self.pending_mode_origin.lock().await = None;
                        send_plain_reply_to(
                            &self.api,
                            &msg,
                            &format!("切换模式失败（写入 `agent.toml` 出错）：`{e}`"),
                        )
                        .await?;
                        return Ok(());
                    }
                    let _ = self.mode_switch_tx.send((target, Some(msg.chat_id.clone())));
                }
            }
            return Ok(());
        }

        // Route ordinary chat message to the active Orca session / Bot Home Chat.
        self.route_chat_turn(&msg).await
    }

    async fn maybe_handle_slash_command(
        &self,
        chat_id: &str,
        text: &str,
    ) -> Option<HubSlashAction> {
        let mut parts = text.split_whitespace();
        let cmd = parts.next()?.to_ascii_lowercase();
        let rest: Vec<&str> = parts.collect();
        let ok = |s: String| Some(HubSlashAction::ReplyOnly(s));

        match cmd.as_str() {
            "/help" | "/?" => ok(format_hub_help()),
            "/projects" | "/p" => ok(self.cmd_projects(chat_id).await),
            "/sessions" | "/s" => {
                let filter = (!rest.is_empty()).then(|| rest.join(" "));
                ok(self.cmd_sessions(chat_id, filter.as_deref()).await)
            }
            "/bots" | "/b" => ok(self.cmd_bots(chat_id).await),
            "/bot" => {
                if rest.is_empty() {
                    ok(self.cmd_bots(chat_id).await)
                } else {
                    let selector = rest.join(" ");
                    ok(self.cmd_select_bot(chat_id, &selector).await)
                }
            }
            "/use" | "/session" => {
                if rest.is_empty() {
                    ok(self.cmd_show_current_or_sessions(chat_id).await)
                } else {
                    let selector = rest.join(" ");
                    ok(self.cmd_use_session(chat_id, &selector).await)
                }
            }
            "/history" | "/h" => {
                let limit = rest
                    .first()
                    .and_then(|s| s.parse::<usize>().ok())
                    .unwrap_or(8)
                    .clamp(1, 30);
                ok(self.cmd_history(chat_id, limit).await)
            }
            "/new" => {
                if rest.is_empty() {
                    let projects = self.cmd_projects(chat_id).await;
                    ok(format!(
                        "用法：`/new <项目编号|项目名> [codex|claude|gemini|opencode]`\n\n{projects}"
                    ))
                } else {
                    let selector = rest[0];
                    let agent_arg = rest.get(1).copied();
                    ok(self.cmd_new_session(chat_id, selector, agent_arg).await)
                }
            }
            "/status" => ok(self.cmd_status(chat_id).await),
            "/mode" => self.cmd_mode(&rest).await,
            _ => None,
        }
    }

    async fn cmd_mode(&self, rest: &[&str]) -> Option<HubSlashAction> {
        let bundle = self.bundle.read().await.clone();
        let ok = |s: String| Some(HubSlashAction::ReplyOnly(s));
        let sub = rest.first().map(|s| s.to_ascii_lowercase());
        match sub.as_deref() {
            None | Some("status") => {
                let readiness = check_orca_readiness(&bundle.config.orca).await;
                ok(format!(
                    "**当前模式：`orca-hub`**（Namo 路由控制台 · 零 token 指令 + CardKit 流式卡片）\n\
                     - 本机 Orca：{}\n\
                     - 用法：`/mode native` | `/mode orca [Bot名]` | `/mode orca-hub`",
                    readiness.summary_line()
                ))
            }
            Some("orca-hub") | Some("hub") => ok("当前已是 `orca-hub` 模式。".into()),
            Some("native") | Some("agent") => Some(HubSlashAction::SwitchMode {
                target: AgentMode::Native,
                reply: "🔄 正在切回 `native` 模式，Namo 原生引擎与记忆即将接管…".into(),
                bot_id_to_save: None,
            }),
            Some("orca") => {
                let bot_selector = if rest.len() > 1 {
                    Some(rest[1..].join(" "))
                } else {
                    None
                };
                let readiness = check_orca_readiness(&bundle.config.orca).await;
                if !readiness.can_start() {
                    return ok(readiness.unavailable_message());
                }
                let app_id = bundle
                    .load_feishu_creds(None)
                    .ok()
                    .map(|c| c.app_id.trim().to_string());
                let mut bot_id_to_save: Option<String> = None;
                if let Ok(resolution) =
                    preview_orca_bot_target(&bundle, app_id.as_deref(), bot_selector.as_deref())
                        .await
                {
                    match resolution {
                        BotTargetResolution::Matched { id, .. } => {
                            if bot_selector.is_some() {
                                bot_id_to_save = Some(id);
                            }
                        }
                        BotTargetResolution::Ambiguous { available } => {
                            return ok(format_bot_selection_help(
                                &bundle.config.agent.display_name,
                                &available,
                                true,
                            ));
                        }
                        BotTargetResolution::NoBots => {
                            return ok(format_bot_selection_help(
                                &bundle.config.agent.display_name,
                                &[],
                                true,
                            ));
                        }
                        BotTargetResolution::RuntimeUnavailable => {
                            if let Some(sel) = bot_selector {
                                bot_id_to_save = Some(sel);
                            }
                        }
                    }
                }
                Some(HubSlashAction::SwitchMode {
                    target: AgentMode::Orca,
                    reply: "🔄 正在切换到 `orca` 原生 1:1 接管模式…\n\
                            （随时发送 `/mode orca-hub` 或 `/mode native` 可切换回来）"
                        .into(),
                    bot_id_to_save,
                })
            }
            Some(other) => ok(format!(
                "未知模式 `{other}`。用法：`/mode native` | `/mode orca [Bot名]` | `/mode orca-hub`"
            )),
        }
    }

    async fn fetch_projects_and_worktrees(
        &self,
    ) -> Result<(Vec<OrcaProject>, Vec<CachedWorktreeItem>)> {
        let mut client = self.orca_client().await;
        let res = fetch_projects_bundle(&client).await;
        let (projects, worktrees, agents) = match res {
            Ok(v) => v,
            Err(first_err) => {
                if let Some(fresh) = self.reconnect_orca_if_possible().await {
                    client = fresh;
                    fetch_projects_bundle(&client).await?
                } else {
                    return Err(first_err);
                }
            }
        };

        let project_map: HashMap<&str, &str> = projects
            .iter()
            .map(|p| (p.id.as_str(), p.display_name.as_str()))
            .collect();
        let mut chat_counts: HashMap<&str, usize> = HashMap::new();
        for a in &agents {
            if a.kind == "chat" && !a.worktree_id.is_empty() {
                *chat_counts.entry(a.worktree_id.as_str()).or_insert(0) += 1;
            }
        }

        let mut items: Vec<CachedWorktreeItem> = worktrees
            .into_iter()
            .map(|w| {
                let project_name = w
                    .project_id
                    .as_deref()
                    .and_then(|pid| project_map.get(pid).copied())
                    .or_else(|| {
                        w.repo_id
                            .as_deref()
                            .and_then(|rid| project_map.get(rid).copied())
                    })
                    .or_else(|| {
                        w.id.split("::")
                            .next()
                            .and_then(|rid| project_map.get(rid).copied())
                    })
                    .map(String::from)
                    .unwrap_or_else(|| {
                        let base = path_basename(&w.path);
                        if !base.is_empty() {
                            base
                        } else if !w.display_name.is_empty() {
                            w.display_name.clone()
                        } else {
                            w.id.clone()
                        }
                    });
                let chat_count = chat_counts.get(w.id.as_str()).copied().unwrap_or(0);
                let display_name = if w.display_name.is_empty() {
                    path_basename(&w.path)
                } else {
                    w.display_name
                };
                let branch = w
                    .branch
                    .trim()
                    .strip_prefix("refs/heads/")
                    .unwrap_or(w.branch.trim())
                    .to_string();
                CachedWorktreeItem {
                    id: w.id,
                    project_name,
                    display_name,
                    branch,
                    path: w.path,
                    chat_count,
                }
            })
            .collect();

        // Keep most active / non-empty worktrees nicely ordered
        items.sort_by(|a, b| {
            b.chat_count
                .cmp(&a.chat_count)
                .then_with(|| a.project_name.to_lowercase().cmp(&b.project_name.to_lowercase()))
        });

        Ok((projects, items))
    }

    async fn cmd_projects(&self, chat_id: &str) -> String {
        let (projects, worktrees) = match self.fetch_projects_and_worktrees().await {
            Ok(v) => v,
            Err(e) => return format!("❌ 读取 Orca 项目失败：`{e}`"),
        };

        {
            let mut cache = self.browse_cache.lock().await;
            cache.entry(chat_id.to_string()).or_default().worktrees = worktrees.clone();
        }

        if worktrees.is_empty() && projects.is_empty() {
            return "当前 Orca 中还没有打开任何项目或工作区。".to_string();
        }

        let mut lines = Vec::new();
        lines.push(format!(
            "**Orca 项目与工作区**（{} 个项目 / {} 个活跃工作区）",
            projects.len(),
            worktrees.len()
        ));

        for (idx, w) in worktrees.iter().take(20).enumerate() {
            let branch = w.branch.trim();
            let title = if !branch.is_empty() && branch != w.project_name {
                format!("**{}** (`{branch}`)", w.project_name)
            } else if w.display_name != w.project_name && !w.display_name.is_empty() {
                format!("**{}** / {}", w.project_name, w.display_name)
            } else {
                format!("**{}**", w.project_name)
            };
            let sessions_tag = if w.chat_count > 0 {
                format!(" · {} 个 chat 会话", w.chat_count)
            } else {
                String::new()
            };
            lines.push(format!("{}. {}{}", idx + 1, title, sessions_tag));
        }

        if worktrees.len() > 20 {
            lines.push(format!("*… 另有 {} 个工作区未展开*", worktrees.len() - 20));
        }

        let wt_projects: HashSet<String> = worktrees
            .iter()
            .map(|w| w.project_name.to_lowercase())
            .collect();
        let idle_projects: Vec<&str> = projects
            .iter()
            .filter(|p| !wt_projects.contains(&p.display_name.to_lowercase()))
            .map(|p| p.display_name.as_str())
            .collect();
        if !idle_projects.is_empty() {
            lines.push(format!("其他项目：{}", idle_projects.join("、")));
        }

        lines.push(String::new());
        lines.push(
            "用法：`/new <编号|项目名> [codex|claude]` 新建并进入对话 · `/sessions <关键词>` 查看对应会话"
                .to_string(),
        );
        lines.join("\n")
    }

    async fn fetch_bots_catalog(&self) -> Result<Vec<CachedBotItem>> {
        let mut client = self.orca_client().await;
        let bots = match fetch_orca_bots(&client).await {
            Ok((_enabled, b)) => b,
            Err(first_err) => {
                if let Some(fresh) = self.reconnect_orca_if_possible().await {
                    client = fresh;
                    fetch_orca_bots(&client).await?.1
                } else {
                    return Err(first_err);
                }
            }
        };

        let mut out = Vec::with_capacity(bots.len());
        for b in bots {
            let chats = list_orca_bot_chats(&client, &b.id, false)
                .await
                .unwrap_or_default();
            let home_session_id = chats
                .iter()
                .find(|c| c.home && !c.closed)
                .or_else(|| chats.iter().find(|c| !c.closed))
                .or_else(|| chats.first())
                .map(|c| strip_orca_session_prefix(&c.id).to_string());
            let all_chat_ids = chats
                .iter()
                .filter(|c| !c.closed)
                .map(|c| (strip_orca_session_prefix(&c.id).to_string(), c.home))
                .collect();
            out.push(CachedBotItem {
                id: b.id,
                name: b.name,
                agent: b.agent,
                paused: b.paused,
                home_session_id,
                all_chat_ids,
            });
        }
        Ok(out)
    }

    async fn cmd_bots(&self, chat_id: &str) -> String {
        let bots = match self.fetch_bots_catalog().await {
            Ok(v) => v,
            Err(e) => return format!("❌ 读取 Orca Bots 失败：`{e}`"),
        };

        {
            let mut cache = self.browse_cache.lock().await;
            cache.entry(chat_id.to_string()).or_default().bots = bots.clone();
        }

        if bots.is_empty() {
            return "当前 Orca 中还没有配置任何 Bot，可先在 Orca 桌面端创建，或用 `/sessions` 切换项目会话。".to_string();
        }

        let active_sid = self
            .resolve_active_target(chat_id)
            .await
            .map(|t| t.orca_session_id);

        let mut lines = Vec::new();
        lines.push(format!("**Orca Bots（共 {} 个）**", bots.len()));
        for (idx, b) in bots.iter().enumerate() {
            let is_active = active_sid
                .as_deref()
                .zip(b.home_session_id.as_deref())
                .map(|(a, h)| a == h)
                .unwrap_or(false);
            let marker = if is_active { "👉 " } else { "" };
            let agent = b.agent.as_deref().unwrap_or("default");
            let status = if b.paused { " · 已暂停" } else { "" };
            let home_tag = match b.home_session_id.as_deref() {
                Some(sid) => format!(" · `{}`", short_id(sid)),
                None => " · *(尚未初始化对话)*".to_string(),
            };
            lines.push(format!(
                "{}. {marker}**{}** · `{agent}`{status}{home_tag}",
                idx + 1,
                b.name
            ));
        }
        lines.push(String::new());
        lines.push("用法：`/bot <名称|编号>` 直接进入该 Bot 对话".to_string());
        lines.join("\n")
    }

    async fn fetch_sessions_catalog(
        &self,
        filter: Option<&str>,
    ) -> Result<(Vec<CachedSessionItem>, Vec<OrcaAgentRow>)> {
        let mut client = self.orca_client().await;
        let agents = match list_orca_agents(&client).await {
            Ok(a) => a,
            Err(first_err) => {
                if let Some(fresh) = self.reconnect_orca_if_possible().await {
                    client = fresh;
                    list_orca_agents(&client).await?
                } else {
                    return Err(first_err);
                }
            }
        };

        // Best-effort map of all Bot chats (home & secondary) -> (Bot summary, is_home)
        let mut bot_by_session: HashMap<String, (CachedBotItem, bool)> = HashMap::new();
        if let Ok(bots) = self.fetch_bots_catalog().await {
            for b in bots {
                for (sid, is_home) in &b.all_chat_ids {
                    bot_by_session.insert(sid.clone(), (b.clone(), *is_home));
                }
                if let Some(sid) = b.home_session_id.clone() {
                    bot_by_session.entry(sid).or_insert((b, true));
                }
            }
        }

        let needle = filter
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_lowercase);

        let mut switchable = Vec::new();
        let mut terminals = Vec::new();

        for row in agents {
            let sid = row
                .orca_session_id
                .as_deref()
                .map(strip_orca_session_prefix)
                .unwrap_or("")
                .to_string();

            if row.kind != "chat" || sid.is_empty() {
                if matches_filter(&needle, &row, None) {
                    terminals.push(row);
                }
                continue;
            }

            let bot_entry = bot_by_session.get(&sid);
            if !matches_filter(&needle, &row, bot_entry.map(|(b, _)| b.name.as_str())) {
                continue;
            }

            let (label, is_bot) = if let Some((b, is_home)) = bot_entry {
                if *is_home {
                    (b.name.clone(), true)
                } else {
                    (format!("{} (子会话)", b.name), true)
                }
            } else {
                let ws = row.workspace.trim();
                let repo = row.repo.as_deref().unwrap_or("").trim();
                let title = row.title.as_deref().unwrap_or("").trim();
                let base = if !repo.is_empty() && !ws.is_empty() && repo != ws {
                    format!("{repo} / {ws}")
                } else if !ws.is_empty() {
                    ws.to_string()
                } else if !title.is_empty() {
                    truncate_inline(title, 36)
                } else {
                    short_id(&sid).to_string()
                };
                (base, false)
            };

            let raw_snippet = row
                .title
                .as_deref()
                .map(str::trim)
                .filter(|s| {
                    !s.is_empty()
                        && !s.eq_ignore_ascii_case(&label)
                        && bot_entry
                            .map(|(b, _)| !s.eq_ignore_ascii_case(&b.name))
                            .unwrap_or(true)
                })
                .or_else(|| {
                    row.last_assistant_message
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                });
            let snippet = raw_snippet.map(|s| truncate_inline(s, 48));

            switchable.push(CachedSessionItem {
                orca_session_id: sid,
                label,
                agent: row.agent.unwrap_or_else(|| "agent".to_string()),
                state: if row.state.is_empty() {
                    "idle".to_string()
                } else {
                    row.state
                },
                is_bot,
                snippet,
            });
        }

        // Also include Bot Home Chats that might not have been returned by `agent.list` yet.
        let existing_sids: HashSet<String> = switchable
            .iter()
            .map(|s| s.orca_session_id.clone())
            .collect();
        for (sid, (b, is_home)) in bot_by_session {
            if !is_home || existing_sids.contains(&sid) {
                continue;
            }
            if let Some(ref q) = needle
                && !b.name.to_lowercase().contains(q)
                && !"bot".contains(q.as_str())
                && !sid.to_lowercase().contains(q)
            {
                continue;
            }
            switchable.push(CachedSessionItem {
                orca_session_id: sid,
                label: b.name,
                agent: b.agent.unwrap_or_else(|| "agent".to_string()),
                state: if b.paused { "paused" } else { "idle" }.to_string(),
                is_bot: true,
                snippet: None,
            });
        }

        Ok((switchable, terminals))
    }

    async fn cmd_sessions(&self, chat_id: &str, filter: Option<&str>) -> String {
        let (sessions, terminals) = match self.fetch_sessions_catalog(filter).await {
            Ok(v) => v,
            Err(e) => return format!("❌ 读取 Orca Sessions 失败：`{e}`"),
        };

        let shown_limit = if filter.is_some() {
            30
        } else {
            DEFAULT_SESSIONS_LIMIT
        };
        let shown: Vec<CachedSessionItem> = sessions.iter().take(shown_limit).cloned().collect();

        {
            let mut cache = self.browse_cache.lock().await;
            cache.entry(chat_id.to_string()).or_default().sessions = shown.clone();
        }

        if shown.is_empty() && terminals.is_empty() {
            return match filter {
                Some(f) => format!("未找到匹配 `{f}` 的 Orca 会话。"),
                None => "当前 Orca 中没有活跃会话，可用 `/new <项目>` 新建对话，或 `/bots` 查看 Bot。"
                    .to_string(),
            };
        }

        let active_sid = self
            .resolve_active_target(chat_id)
            .await
            .map(|t| t.orca_session_id);

        let mut lines = Vec::new();
        let header = match filter {
            Some(f) => format!("**Orca 会话列表**（筛选：`{f}`，可对话 {} 个）", sessions.len()),
            None => format!("**Orca 可对话会话**（共 {} 个，按最近活跃排序）", sessions.len()),
        };
        lines.push(header);

        for (idx, s) in shown.iter().enumerate() {
            let marker = if active_sid.as_deref() == Some(s.orca_session_id.as_str()) {
                "👉 "
            } else {
                ""
            };
            let badge = if s.is_bot { "[Bot]" } else { "[项目]" };
            let snippet = s
                .snippet
                .as_deref()
                .map(|t| format!(" — *{t}*"))
                .unwrap_or_default();
            lines.push(format!(
                "{}. {marker}{badge} **{}** · `{}` · {} · `{}`{}",
                idx + 1,
                s.label,
                s.agent,
                s.state,
                short_id(&s.orca_session_id),
                snippet
            ));
        }

        if sessions.len() > shown.len() {
            lines.push(format!(
                "*… 另有 {} 个会话，可用 `/sessions <关键词>` 筛选*",
                sessions.len() - shown.len()
            ));
        }

        if !terminals.is_empty() {
            let names: Vec<String> = terminals
                .iter()
                .take(4)
                .map(|t| {
                    let ws = if !t.workspace.is_empty() {
                        t.workspace.as_str()
                    } else {
                        "terminal"
                    };
                    format!("`{ws}`({})", t.agent.as_deref().unwrap_or("pty"))
                })
                .collect();
            let extra = if terminals.len() > 4 {
                format!(" 等 {} 个", terminals.len())
            } else {
                String::new()
            };
            lines.push(format!(
                "\n*注：另有终端型会话 {}{extra}（Orca 仅支持向 chat 会话发消息，可用 `/new <项目>` 开 chat 会话）*",
                names.join("、")
            ));
        }

        lines.push(String::new());
        lines.push("用法：`/use <编号|session_id>` 切换会话 · `/bot <名>` 直连 Bot · `/history` 看记录".to_string());
        lines.join("\n")
    }

    async fn cmd_show_current_or_sessions(&self, chat_id: &str) -> String {
        if let Some(target) = self.resolve_active_target(chat_id).await {
            format!(
                "当前对话目标：**{}**（`{}` · `{}`）\n直接发消息即可与该会话对话；发送 `/history` 查看最近记录，`/sessions` 或 `/bots` 切换目标。",
                target.label,
                target.agent,
                short_id(&target.orca_session_id)
            )
        } else {
            self.cmd_sessions(chat_id, None).await
        }
    }

    async fn cmd_select_bot(&self, chat_id: &str, selector: &str) -> String {
        let trimmed = selector.trim();
        let cached_bots = {
            self.browse_cache
                .lock()
                .await
                .get(chat_id)
                .map(|c| c.bots.clone())
                .unwrap_or_default()
        };

        let bots = if !cached_bots.is_empty() && trimmed.parse::<usize>().is_ok() {
            cached_bots
        } else {
            match self.fetch_bots_catalog().await {
                Ok(b) => {
                    self.browse_cache
                        .lock()
                        .await
                        .entry(chat_id.to_string())
                        .or_default()
                        .bots = b.clone();
                    b
                }
                Err(e) => return format!("❌ 读取 Orca Bots 失败：`{e}`"),
            }
        };

        let matched = match resolve_bot_choice(&bots, trimmed) {
            Ok(b) => b,
            Err(msg) => return msg,
        };

        let Some(home_sid) = matched.home_session_id.clone() else {
            return format!(
                "⚠️ Bot **{}** 尚未初始化 Home Chat，请先在 Orca.app 打开一次该 Bot，或使用 `/sessions` 切换已有会话。",
                matched.name
            );
        };

        let target = HubTarget {
            orca_session_id: home_sid.clone(),
            label: matched.name.clone(),
            agent: matched.agent.unwrap_or_else(|| "agent".to_string()),
        };
        self.set_active_target(chat_id, target.clone()).await;

        let preview = self.recent_preview_block(&home_sid, 4).await;
        format!(
            "✅ 已切换到 **{}**（`{}` · `{}`），现在直接发消息即可对话。{preview}",
            target.label,
            target.agent,
            short_id(&target.orca_session_id)
        )
    }

    async fn cmd_use_session(&self, chat_id: &str, selector: &str) -> String {
        let trimmed = selector.trim();
        let cached_sessions = {
            self.browse_cache
                .lock()
                .await
                .get(chat_id)
                .map(|c| c.sessions.clone())
                .unwrap_or_default()
        };

        let sessions = if !cached_sessions.is_empty() && trimmed.parse::<usize>().is_ok() {
            cached_sessions
        } else {
            match self.fetch_sessions_catalog(None).await {
                Ok((s, _)) => {
                    self.browse_cache
                        .lock()
                        .await
                        .entry(chat_id.to_string())
                        .or_default()
                        .sessions = s.clone();
                    s
                }
                Err(e) => return format!("❌ 读取 Orca Sessions 失败：`{e}`"),
            }
        };

        let matched = match resolve_session_choice(&sessions, trimmed) {
            Ok(s) => s,
            Err(msg) => {
                // Allow direct binding by full orca_session_id even if not in current listing
                let bare = strip_orca_session_prefix(trimmed);
                if looks_like_uuid(bare) {
                    let client = self.orca_client().await;
                    if let Ok(read) = read_orca_agent_session(&client, bare, 4).await {
                        if read.kind == "terminal" {
                            return "⚠️ 该会话是终端型 PTY 会话，Orca 仅支持向 `chat` 型会话发送消息；可用 `/new <项目>` 新建 chat 会话。".to_string();
                        }
                        let target = HubTarget {
                            orca_session_id: bare.to_string(),
                            label: format!("Session · {}", short_id(bare)),
                            agent: read.agent.unwrap_or_else(|| "agent".to_string()),
                        };
                        self.set_active_target(chat_id, target.clone()).await;
                        let preview = format_history_entries(&read.entries);
                        let block = if preview.is_empty() {
                            String::new()
                        } else {
                            format!("\n\n**最近上下文：**\n{preview}")
                        };
                        return format!(
                            "✅ 已切换到 **{}**（`{}` · `{}`），现在直接发消息即可对话。{block}",
                            target.label,
                            target.agent,
                            short_id(&target.orca_session_id)
                        );
                    }
                }
                return msg;
            }
        };

        let target = HubTarget {
            orca_session_id: matched.orca_session_id.clone(),
            label: matched.label.clone(),
            agent: matched.agent.clone(),
        };
        self.set_active_target(chat_id, target.clone()).await;

        let preview = self.recent_preview_block(&target.orca_session_id, 4).await;
        format!(
            "✅ 已切换到 **{}**（`{}` · `{}`），现在直接发消息即可对话。{preview}",
            target.label,
            target.agent,
            short_id(&target.orca_session_id)
        )
    }

    async fn cmd_history(&self, chat_id: &str, limit: usize) -> String {
        let Some(target) = self.resolve_active_target(chat_id).await else {
            return "尚未选择会话，请先使用 `/sessions` → `/use <编号>` 或 `/bot <名称>`。".to_string();
        };
        let mut client = self.orca_client().await;
        let read = match read_orca_agent_session(&client, &target.orca_session_id, limit).await {
            Ok(r) => r,
            Err(first_err) => {
                if let Some(fresh) = self.reconnect_orca_if_possible().await {
                    client = fresh;
                    match read_orca_agent_session(&client, &target.orca_session_id, limit).await {
                        Ok(r) => r,
                        Err(e) => return format!("❌ 读取会话历史失败：`{e}`"),
                    }
                } else {
                    return format!("❌ 读取会话历史失败：`{first_err}`");
                }
            }
        };

        let state = read.state.as_deref().unwrap_or("idle");
        let body = format_history_entries(&read.entries);
        if body.is_empty() {
            return format!(
                "**{}**（`{}` · {state} · `{}`）暂无历史消息。",
                target.label,
                target.agent,
                short_id(&target.orca_session_id)
            );
        }
        format!(
            "**{} 最近记录**（`{}` · {state} · `{}`）\n\n{body}",
            target.label,
            target.agent,
            short_id(&target.orca_session_id)
        )
    }

    async fn cmd_new_session(
        &self,
        chat_id: &str,
        selector: &str,
        agent_override: Option<&str>,
    ) -> String {
        let trimmed = selector.trim();
        let cached_wt = {
            self.browse_cache
                .lock()
                .await
                .get(chat_id)
                .map(|c| c.worktrees.clone())
                .unwrap_or_default()
        };
        let worktrees = if !cached_wt.is_empty() && trimmed.parse::<usize>().is_ok() {
            cached_wt
        } else {
            match self.fetch_projects_and_worktrees().await {
                Ok((_, wts)) => {
                    self.browse_cache
                        .lock()
                        .await
                        .entry(chat_id.to_string())
                        .or_default()
                        .worktrees = wts.clone();
                    wts
                }
                Err(e) => return format!("❌ 读取 Orca 项目失败：`{e}`"),
            }
        };

        let matched = match resolve_worktree_choice(&worktrees, trimmed) {
            Ok(w) => w,
            Err(msg) => return msg,
        };

        let bundle = self.bundle.read().await.clone();
        let agent = agent_override
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(String::from)
            .or_else(|| {
                bundle
                    .config
                    .orca
                    .bot_agent
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(String::from)
            })
            .or_else(|| {
                let eng = bundle.config.agent.engine.trim().to_ascii_lowercase();
                if matches!(eng.as_str(), "codex" | "claude" | "opencode" | "gemini") {
                    Some(eng)
                } else {
                    None
                }
            })
            .unwrap_or_else(|| "codex".to_string());

        let wt_selector = if !matched.path.is_empty() {
            matched.path.as_str()
        } else {
            matched.id.as_str()
        };

        match launch_orca_chat_in_worktree(&bundle.config.orca, wt_selector, &agent).await {
            Ok(new_sid) => {
                let label = if !matched.branch.is_empty() && matched.branch != matched.project_name
                {
                    format!("{} / {}", matched.project_name, matched.branch)
                } else {
                    matched.project_name.clone()
                };
                let target = HubTarget {
                    orca_session_id: new_sid.clone(),
                    label: label.clone(),
                    agent: agent.clone(),
                };
                self.set_active_target(chat_id, target).await;
                format!(
                    "✅ 已在 **{}** 新建 `{agent}` 对话会话（`{}`）并切换进入，现在直接发消息即可开始。",
                    label,
                    short_id(&new_sid)
                )
            }
            Err(e) => format!("❌ 在 **{}** 新建 `{agent}` 会话失败：`{e}`", matched.project_name),
        }
    }

    async fn cmd_status(&self, chat_id: &str) -> String {
        let bundle = self.bundle.read().await.clone();
        let client = self.orca_client().await;
        let orca_ok = client.ping().await.is_ok();
        let orca_line = if orca_ok {
            format!("在线（pid=`{}`）", client.metadata.pid)
        } else {
            "暂不可达（将在下次请求时自动重连）".to_string()
        };

        let target_line = match self.resolve_active_target(chat_id).await {
            Some(t) => {
                let live_state = read_orca_agent_session(&client, &t.orca_session_id, 1)
                    .await
                    .ok()
                    .and_then(|r| r.state)
                    .unwrap_or_else(|| "unknown".to_string());
                format!(
                    "**{}**（`{}` · {live_state} · `{}`）",
                    t.label,
                    t.agent,
                    short_id(&t.orca_session_id)
                )
            }
            None => "未绑定（发 `/bots` 或 `/sessions` 选择）".to_string(),
        };

        let card = bundle
            .config
            .feishu
            .as_ref()
            .map(|f| format!("mode={}, theme={}", f.card.mode, f.card.theme))
            .unwrap_or_else(|| "plain".into());

        format!(
            "**{} 运行状态**\n\
             - 模式：`orca-hub`（Orca 路由控制台）\n\
             - 本机 Orca：{orca_line}\n\
             - 当前目标：{target_line}\n\
             - 卡片配置：`{card}`\n\
             - 常用指令：`/projects` · `/sessions` · `/bots` · `/use` · `/bot` · `/new` · `/history`\n\
             - 模式切换：`/mode native` | `/mode orca [Bot名]`",
            bundle.config.agent.display_name
        )
    }

    async fn set_active_target(&self, chat_id: &str, target: HubTarget) {
        let _ = self.store.upsert_session(
            &hub_session_key(chat_id),
            HUB_SESSION_ENGINE,
            &target.orca_session_id,
        );
        self.targets
            .lock()
            .await
            .insert(chat_id.to_string(), target);
    }

    async fn resolve_active_target(&self, chat_id: &str) -> Option<HubTarget> {
        if let Some(cached) = self.targets.lock().await.get(chat_id).cloned() {
            return Some(cached);
        }
        let persisted = self
            .store
            .get_session(&hub_session_key(chat_id))
            .ok()
            .flatten()
            .filter(|s| s.engine == HUB_SESSION_ENGINE)?;
        let sid = strip_orca_session_prefix(&persisted.session_id).to_string();
        if sid.is_empty() {
            return None;
        }
        // Enrich metadata from Orca if reachable
        let target = if let Ok((sessions, _)) = self.fetch_sessions_catalog(None).await
            && let Some(found) = sessions.into_iter().find(|s| s.orca_session_id == sid)
        {
            HubTarget {
                orca_session_id: found.orca_session_id,
                label: found.label,
                agent: found.agent,
            }
        } else {
            HubTarget {
                orca_session_id: sid.clone(),
                label: format!("Session · {}", short_id(&sid)),
                agent: "agent".to_string(),
            }
        };
        self.targets
            .lock()
            .await
            .insert(chat_id.to_string(), target.clone());
        Some(target)
    }

    async fn recent_preview_block(&self, orca_session_id: &str, limit: usize) -> String {
        let client = self.orca_client().await;
        let Ok(read) = read_orca_agent_session(&client, orca_session_id, limit).await else {
            return String::new();
        };
        let formatted = format_history_entries(&read.entries);
        if formatted.is_empty() {
            String::new()
        } else {
            format!("\n\n**最近上下文：**\n{formatted}")
        }
    }

    async fn route_chat_turn(&self, msg: &InboundMessage) -> Result<()> {
        let Some(target) = self.resolve_active_target(&msg.chat_id).await else {
            let bots_text = self.cmd_bots(&msg.chat_id).await;
            let reply = format!(
                "当前尚未绑定 Orca 对话目标，请先选择一个 Bot 或项目会话：\n\n\
                 {bots_text}\n\n\
                 或发送 `/sessions` 查看所有项目会话，`/projects` 查看项目列表。"
            );
            send_plain_reply_to(&self.api, msg, &reply).await?;
            return Ok(());
        };

        let bundle = self.bundle.read().await.clone();
        let card_cfg = bundle
            .config
            .feishu
            .as_ref()
            .map(|f| f.card.clone())
            .unwrap_or_default();
        let is_real_msg = !msg.message_id.starts_with("namo_syn_");

        let mut prompt = msg.text.clone();
        if !msg.attachments.is_empty() {
            prompt.push_str("\n\n[Attached local files downloaded from Feishu]\n");
            for p in &msg.attachments {
                prompt.push_str(&format!("- {}\n", p.display()));
            }
        }

        let reaction_id = if is_real_msg {
            self.api
                .add_reaction(&msg.message_id, "THINKING")
                .await
                .ok()
                .flatten()
        } else {
            None
        };

        let mut render_state = CardRenderState {
            display_name: format!("{} · {}", bundle.config.agent.display_name, target.label),
            engine_name: format!("orca/{}", target.agent),
            model_name: None,
            phase: CardPhase::Working,
            body_markdown: String::new(),
            thinking_preview: None,
            steps: Vec::new(),
            elapsed_ms: 0,
            tokens: None,
        };
        let mut handle = CardDelivery::start(&self.api, msg, &card_cfg, &render_state).await;

        let started = Instant::now();
        let mut client = self.orca_client().await;

        // Snapshot existing entries BEFORE sending so we only render the current turn's output.
        let baseline_entries = match read_orca_agent_session(
            &client,
            &target.orca_session_id,
            HUB_READ_LIMIT,
        )
        .await
        {
            Ok(r) => r.entries,
            Err(_) => {
                if let Some(fresh) = self.reconnect_orca_if_possible().await {
                    client = fresh;
                    read_orca_agent_session(&client, &target.orca_session_id, HUB_READ_LIMIT)
                        .await
                        .map(|r| r.entries)
                        .unwrap_or_default()
                } else {
                    Vec::new()
                }
            }
        };

        let send_res =
            match send_orca_agent_message(&client, &target.orca_session_id, &prompt, false).await {
                Ok(receipt) => Ok(receipt),
                Err(first_err) => {
                    if is_transport_error(&first_err)
                        && let Some(fresh) = self.reconnect_orca_if_possible().await
                    {
                        client = fresh;
                        send_orca_agent_message(&client, &target.orca_session_id, &prompt, false)
                            .await
                    } else {
                        Err(first_err)
                    }
                }
            };

        let receipt = match send_res {
            Ok(r) => r,
            Err(e) => {
                render_state.phase = CardPhase::Error;
                render_state.elapsed_ms = started.elapsed().as_millis() as u64;
                render_state.body_markdown = format!(
                    "**发送到 Orca 失败**\n\n```\n{e}\n```\n\n提示：可使用 `/sessions` 或 `/bots` 重新选择有效会话。"
                );
                let _ = handle.finish(&self.api, msg, &card_cfg, &render_state).await;
                if let Some(rid) = reaction_id {
                    let _ = self.api.delete_reaction(&msg.message_id, &rid).await;
                }
                return Ok(());
            }
        };

        let timeout_secs = bundle.config.agent.turn_timeout_secs.clamp(30, 600);
        let wait_client = client.clone();
        let wait_req_id = receipt.request_id.clone();
        let mut wait_handle = tokio::spawn(async move {
            wait_orca_agent_request(&wait_client, &wait_req_id, timeout_secs).await
        });

        let mut shutdown_rx = self.shutdown_tx.subscribe();
        let mut poll_tick = tokio::time::interval(HUB_POLL_INTERVAL);
        poll_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        poll_tick.tick().await;

        let mut last_body = String::new();
        let mut last_steps_sig = String::new();
        let mut last_width_mode = card::resolve_width_mode(&card_cfg, &render_state);
        let mut interrupted_by_shutdown = false;

        let wait_result = loop {
            if *shutdown_rx.borrow() {
                interrupted_by_shutdown = true;
                break None;
            }
            tokio::select! {
                biased;
                changed = shutdown_rx.changed() => {
                    if changed.is_ok() && *shutdown_rx.borrow() {
                        interrupted_by_shutdown = true;
                        break None;
                    }
                }
                res = &mut wait_handle => {
                    break Some(res);
                }
                _ = poll_tick.tick() => {
                    if let Ok(read) = read_orca_agent_session(&client, &target.orca_session_id, HUB_READ_LIMIT).await {
                        let turn_entries = extract_turn_entries(&baseline_entries, &read.entries, &prompt);
                        let snap = summarize_turn_entries(turn_entries);
                        render_state.elapsed_ms = started.elapsed().as_millis() as u64;
                        let steps_sig = steps_signature(&snap.steps);
                        let body_changed = snap.body_markdown != last_body;
                        let struct_changed = steps_sig != last_steps_sig
                            || card::resolve_width_mode(&card_cfg, &render_state) != last_width_mode;
                        if body_changed || struct_changed {
                            render_state.body_markdown = snap.body_markdown.clone();
                            render_state.steps = snap.steps;
                            let next_width = card::resolve_width_mode(&card_cfg, &render_state);
                            let full_update = struct_changed || next_width != last_width_mode;
                            last_width_mode = next_width;
                            last_body = snap.body_markdown;
                            last_steps_sig = steps_sig;
                            handle.update(&self.api, &card_cfg, &render_state, full_update).await;
                        }
                    }
                }
            }
        };

        if interrupted_by_shutdown {
            wait_handle.abort();
            render_state.phase = CardPhase::Error;
            render_state.elapsed_ms = started.elapsed().as_millis() as u64;
            render_state.body_markdown =
                format_shutdown_interrupted_body(&render_state.body_markdown);
            let _ = tokio::time::timeout(
                Duration::from_secs(4),
                handle.finish(&self.api, msg, &card_cfg, &render_state),
            )
            .await;
            if let Some(rid) = reaction_id {
                let _ = tokio::time::timeout(
                    Duration::from_secs(2),
                    self.api.delete_reaction(&msg.message_id, &rid),
                )
                .await;
            }
            return Ok(());
        }

        // Perform one final read after wait settles (retry briefly if journal flush is still catching up).
        let mut final_snap = read_orca_agent_session(&client, &target.orca_session_id, HUB_READ_LIMIT)
            .await
            .ok()
            .map(|r| summarize_turn_entries(extract_turn_entries(&baseline_entries, &r.entries, &prompt)))
            .unwrap_or_default();

        if final_snap.body_markdown.trim().is_empty() {
            tokio::time::sleep(Duration::from_millis(350)).await;
            if let Ok(r) =
                read_orca_agent_session(&client, &target.orca_session_id, HUB_READ_LIMIT).await
            {
                final_snap = summarize_turn_entries(extract_turn_entries(
                    &baseline_entries,
                    &r.entries,
                    &prompt,
                ));
            }
        }

        render_state.elapsed_ms = started.elapsed().as_millis() as u64;
        if !final_snap.steps.is_empty() {
            render_state.steps = final_snap.steps;
        }
        let mut final_body = if !final_snap.body_markdown.trim().is_empty() {
            final_snap.body_markdown
        } else {
            render_state.body_markdown.clone()
        };

        match wait_result {
            Some(Ok(Ok(outcome))) => match outcome.status.as_str() {
                "done" => {
                    if let Some(blocked) = outcome.blocked_on.as_deref() {
                        append_callout(
                            &mut final_body,
                            &format!(
                                "⏸️ **Orca 正在等待确认（`{blocked}`）**：请在 Orca.app 桌面端点击处理；完成后发送 `/history` 查看最新结果。"
                            ),
                        );
                        render_state.phase = CardPhase::Done;
                    } else if matches!(
                        outcome.outcome.as_deref(),
                        Some("failure") | Some("cancellation")
                    ) {
                        let tag = outcome.outcome.as_deref().unwrap_or("failure");
                        if final_body.trim().is_empty() {
                            final_body = format!("**Orca 执行未完成（`{tag}`）**");
                        } else {
                            append_callout(&mut final_body, &format!("⚠️ Orca 本轮状态：`{tag}`"));
                        }
                        render_state.phase = CardPhase::Error;
                    } else {
                        if final_body.trim().is_empty() {
                            final_body = "（本轮已完成，但未产生文本回复；可发送 `/history` 查看详情）"
                                .to_string();
                        }
                        render_state.phase = CardPhase::Done;
                    }
                }
                "timed_out" => {
                    append_callout(
                        &mut final_body,
                        "⏳ **等待超时，Orca 仍在后台继续执行**：可稍后发送 `/history` 查看完整结果。",
                    );
                    render_state.phase = CardPhase::Done;
                }
                other => {
                    let detail = outcome
                        .reason
                        .as_deref()
                        .map(|r| format!("：{r}"))
                        .unwrap_or_default();
                    append_callout(
                        &mut final_body,
                        &format!("⚠️ Orca 返回状态 `{other}`{detail}，可发送 `/history` 检查会话状态。"),
                    );
                    render_state.phase = CardPhase::Error;
                }
            },
            Some(Ok(Err(e))) => {
                append_callout(
                    &mut final_body,
                    &format!("⚠️ 等待 Orca 响应出错：`{e}`（可发送 `/history` 查看会话是否已完成）"),
                );
                render_state.phase = CardPhase::Error;
            }
            Some(Err(e)) => {
                append_callout(&mut final_body, &format!("⚠️ 内部等待任务异常：`{e}`"));
                render_state.phase = CardPhase::Error;
            }
            None => {}
        }

        let prepared_body = prepare_outbound_reply(
            &self.api,
            &final_body,
            &[],
            &bundle.effective_workdir(),
        )
        .await;
        render_state.body_markdown = prepared_body;

        let _ = self.store.record_message(
            &format!("out_{}", uuid::Uuid::new_v4()),
            &msg.chat_id,
            &bundle.config.agent.id,
            "out",
            &render_state.body_markdown,
        );

        if let Err(e) = handle.finish(&self.api, msg, &card_cfg, &render_state).await {
            error!(chat = %msg.chat_id, "failed to deliver final orca-hub Feishu reply: {e}");
        }
        if let Some(rid) = reaction_id {
            let _ = self.api.delete_reaction(&msg.message_id, &rid).await;
        }
        Ok(())
    }
}

async fn fetch_projects_bundle(
    client: &OrcaRpcClient,
) -> Result<(Vec<OrcaProject>, Vec<OrcaWorktree>, Vec<OrcaAgentRow>)> {
    let projects = list_orca_projects(client).await.unwrap_or_default();
    let worktrees = list_orca_worktrees(client).await?;
    let agents = list_orca_agents(client).await.unwrap_or_default();
    Ok((projects, worktrees, agents))
}

fn hub_session_key(chat_id: &str) -> String {
    format!("orca-hub:{chat_id}")
}

fn short_id(id: &str) -> &str {
    let bare = strip_orca_session_prefix(id);
    bare.get(..8).unwrap_or(bare)
}

fn looks_like_uuid(s: &str) -> bool {
    s.len() >= 8 && s.chars().all(|c| c.is_ascii_hexdigit() || c == '-')
}

fn path_basename(p: &str) -> String {
    Path::new(p)
        .file_name()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or(p)
        .to_string()
}

fn truncate_inline(s: &str, max_chars: usize) -> String {
    let single: String = s.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut chars = single.chars();
    let collected: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{collected}…")
    } else {
        collected
    }
}

fn matches_filter(needle: &Option<String>, row: &OrcaAgentRow, bot_name: Option<&str>) -> bool {
    let Some(q) = needle else {
        return true;
    };
    let in_str = |opt: Option<&str>| {
        opt.map(|s| s.to_lowercase().contains(q.as_str()))
            .unwrap_or(false)
    };
    row.workspace.to_lowercase().contains(q.as_str())
        || in_str(row.repo.as_deref())
        || in_str(row.title.as_deref())
        || in_str(row.agent.as_deref())
        || in_str(row.orca_session_id.as_deref())
        || in_str(bot_name)
        || (bot_name.is_some() && q == "bot")
        || row.kind.to_lowercase().contains(q.as_str())
}

fn resolve_bot_choice(bots: &[CachedBotItem], selector: &str) -> Result<CachedBotItem, String> {
    if bots.is_empty() {
        return Err("当前 Orca 中没有任何 Bot。".to_string());
    }
    if let Ok(idx) = selector.parse::<usize>()
        && idx >= 1
        && idx <= bots.len()
    {
        return Ok(bots[idx - 1].clone());
    }
    let lower = selector.to_lowercase();
    if let Some(exact) = bots
        .iter()
        .find(|b| b.id == selector || b.name.to_lowercase() == lower)
    {
        return Ok(exact.clone());
    }
    let partial: Vec<&CachedBotItem> = bots
        .iter()
        .filter(|b| b.name.to_lowercase().contains(&lower) || b.id.starts_with(selector))
        .collect();
    match partial.len() {
        1 => Ok(partial[0].clone()),
        0 => {
            let names: Vec<&str> = bots.iter().map(|b| b.name.as_str()).collect();
            Err(format!(
                "未找到匹配 `{selector}` 的 Bot。可选：{}",
                names.join("、")
            ))
        }
        _ => {
            let names: Vec<&str> = partial.iter().map(|b| b.name.as_str()).collect();
            Err(format!(
                "匹配到多个 Bot（{}），请输入更精确的名称或先 `/bots` 再用编号。",
                names.join("、")
            ))
        }
    }
}

fn resolve_session_choice(
    sessions: &[CachedSessionItem],
    selector: &str,
) -> Result<CachedSessionItem, String> {
    if sessions.is_empty() {
        return Err("当前没有可切换的 chat 会话，请先 `/sessions` 刷新或 `/new <项目>` 新建。".to_string());
    }
    if let Ok(idx) = selector.parse::<usize>()
        && idx >= 1
        && idx <= sessions.len()
    {
        return Ok(sessions[idx - 1].clone());
    }
    let bare = strip_orca_session_prefix(selector);
    let lower = bare.to_lowercase();
    if let Some(exact) = sessions
        .iter()
        .find(|s| s.orca_session_id.eq_ignore_ascii_case(bare) || s.label.to_lowercase() == lower)
    {
        return Ok(exact.clone());
    }
    let partial: Vec<&CachedSessionItem> = sessions
        .iter()
        .filter(|s| {
            s.orca_session_id.to_lowercase().starts_with(&lower)
                || s.label.to_lowercase().contains(&lower)
        })
        .collect();
    match partial.len() {
        1 => Ok(partial[0].clone()),
        0 => Err(format!(
            "未找到匹配 `{selector}` 的可对话会话；请先发送 `/sessions` 查看编号。"
        )),
        _ => {
            let labels: Vec<String> = partial
                .iter()
                .take(5)
                .map(|s| format!("{} (`{}`)", s.label, short_id(&s.orca_session_id)))
                .collect();
            Err(format!(
                "匹配到多个会话：{}。请发送 `/sessions` 后用编号，或输入更长的 session ID 前缀。",
                labels.join("、")
            ))
        }
    }
}

fn resolve_worktree_choice(
    worktrees: &[CachedWorktreeItem],
    selector: &str,
) -> Result<CachedWorktreeItem, String> {
    if worktrees.is_empty() {
        return Err("当前 Orca 中没有活跃工作区，请先在 Orca 中打开一个项目。".to_string());
    }
    if let Ok(idx) = selector.parse::<usize>()
        && idx >= 1
        && idx <= worktrees.len()
    {
        return Ok(worktrees[idx - 1].clone());
    }
    let lower = selector.to_lowercase();
    if let Some(exact) = worktrees.iter().find(|w| {
        w.id == selector
            || w.project_name.to_lowercase() == lower
            || w.display_name.to_lowercase() == lower
            || w.branch.to_lowercase() == lower
            || path_basename(&w.path).to_lowercase() == lower
    }) {
        return Ok(exact.clone());
    }
    let partial: Vec<&CachedWorktreeItem> = worktrees
        .iter()
        .filter(|w| {
            w.project_name.to_lowercase().contains(&lower)
                || w.display_name.to_lowercase().contains(&lower)
                || w.branch.to_lowercase().contains(&lower)
                || w.path.to_lowercase().contains(&lower)
        })
        .collect();
    match partial.len() {
        1 => Ok(partial[0].clone()),
        0 => Err(format!(
            "未找到匹配 `{selector}` 的项目或工作区；请先发送 `/projects` 查看编号。"
        )),
        _ => {
            let list: Vec<String> = partial
                .iter()
                .take(5)
                .map(|w| format!("{} (`{}`)", w.project_name, w.branch))
                .collect();
            Err(format!(
                "匹配到多个工作区：{}。请发送 `/projects` 后用编号指定。",
                list.join("、")
            ))
        }
    }
}

fn entry_anchor_key(e: &OrcaReadEntry) -> (&str, Option<&str>, Option<&str>) {
    (
        e.kind.as_str(),
        e.role.as_deref(),
        e.text.as_deref().map(str::trim),
    )
}

/// Extracts only the entries produced by the current turn (after `baseline` and the newly echoed
/// user message), safely handling sliding-window eviction when `agent.read(limit=N)` shifts.
fn extract_turn_entries<'a>(
    baseline: &[OrcaReadEntry],
    current: &'a [OrcaReadEntry],
    sent_text: &str,
) -> &'a [OrcaReadEntry] {
    if current.is_empty() {
        return &[];
    }

    // 1. Sliding-window overlap: find the largest `k` such that `baseline[len-k..]` matches `current[..k]`.
    let max_k = baseline.len().min(current.len());
    let mut overlap = 0usize;
    for k in (1..=max_k).rev() {
        let base_slice = &baseline[baseline.len() - k..];
        let curr_slice = &current[..k];
        if base_slice
            .iter()
            .zip(curr_slice.iter())
            .all(|(a, b)| entry_anchor_key(a) == entry_anchor_key(b))
        {
            overlap = k;
            break;
        }
    }

    if overlap > 0 || baseline.is_empty() {
        let mut tail = &current[overlap..];
        let trimmed_sent = sent_text.trim();
        // Skip the echoed user message that opened this turn (if present at the head of new entries).
        if let Some(first) = tail.first()
            && first.kind == "message"
            && first.role.as_deref() == Some("user")
            && (trimmed_sent.is_empty()
                || first
                    .text
                    .as_deref()
                    .map(str::trim)
                    .map(|t| t == trimmed_sent || t.contains(trimmed_sent))
                    .unwrap_or(true))
        {
            tail = &tail[1..];
        }
        return tail;
    }

    // 2. Fallback (e.g. an earlier in-flight entry mutated in place or entire window rotated):
    // anchor on the last matching user message.
    let trimmed_sent = sent_text.trim();
    if !trimmed_sent.is_empty()
        && let Some(pos) = current.iter().rposition(|e| {
            e.kind == "message"
                && e.role.as_deref() == Some("user")
                && e.text
                    .as_deref()
                    .map(str::trim)
                    .map(|t| t == trimmed_sent || t.contains(trimmed_sent))
                    .unwrap_or(false)
        })
    {
        return &current[pos + 1..];
    }

    &[]
}

#[derive(Default)]
struct TurnSnapshot {
    body_markdown: String,
    steps: Vec<ToolStepInfo>,
}

fn summarize_turn_entries(entries: &[OrcaReadEntry]) -> TurnSnapshot {
    let mut assistant_parts: Vec<String> = Vec::new();
    let mut notices: Vec<String> = Vec::new();
    let mut steps: Vec<ToolStepInfo> = Vec::new();

    for e in entries {
        match e.kind.as_str() {
            "message" => {
                if e.role.as_deref() == Some("assistant")
                    && let Some(t) = e.text.as_deref().map(str::trim).filter(|s| !s.is_empty())
                {
                    assistant_parts.push(t.to_string());
                }
            }
            "tool" => {
                if !e.tools.is_empty() {
                    for tool in &e.tools {
                        let done = !matches!(
                            tool.state.as_deref(),
                            Some("running" | "pending" | "in_progress")
                        );
                        steps.push(ToolStepInfo {
                            name: tool.name.clone(),
                            summary: tool.state.clone().unwrap_or_default(),
                            done,
                            duration_ms: None,
                        });
                    }
                } else {
                    let name = e
                        .name
                        .as_deref()
                        .filter(|s| !s.is_empty())
                        .unwrap_or("tool")
                        .to_string();
                    let done = !matches!(
                        e.state.as_deref(),
                        Some("running" | "pending" | "in_progress")
                    );
                    let summary = e
                        .text
                        .as_deref()
                        .map(|t| truncate_inline(t, 60))
                        .unwrap_or_default();
                    steps.push(ToolStepInfo {
                        name,
                        summary,
                        done,
                        duration_ms: None,
                    });
                }
            }
            "approval" | "question" => {
                if e.pending != Some(false) {
                    let detail = e
                        .text
                        .as_deref()
                        .map(|t| truncate_inline(t, 120))
                        .unwrap_or_default();
                    let label = if e.kind == "approval" {
                        "等待审批"
                    } else {
                        "等待回答"
                    };
                    if detail.is_empty() {
                        notices.push(format!("⏸️ Orca {label}（请在 Orca.app 中处理）"));
                    } else {
                        notices.push(format!("⏸️ Orca {label}：{detail}"));
                    }
                }
            }
            "error" => {
                if let Some(t) = e.text.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                    notices.push(format!("⚠️ {t}"));
                }
            }
            _ => {}
        }
    }

    let mut body = assistant_parts.join("\n\n");
    for n in notices {
        append_callout(&mut body, &n);
    }

    TurnSnapshot {
        body_markdown: body,
        steps,
    }
}

fn steps_signature(steps: &[ToolStepInfo]) -> String {
    steps
        .iter()
        .map(|s| format!("{}:{}:{}", s.name, s.done, s.summary))
        .collect::<Vec<_>>()
        .join("|")
}

fn append_callout(body: &mut String, notice: &str) {
    if body.trim().is_empty() {
        *body = notice.to_string();
    } else {
        body.push_str("\n\n---\n");
        body.push_str(notice);
    }
}

fn is_transport_error(err: &anyhow::Error) -> bool {
    let s = err.to_string().to_lowercase();
    s.contains("could not connect to orca socket")
        || s.contains("closed the connection")
        || s.contains("orca runtime restarted")
}

fn format_history_entries(entries: &[OrcaReadEntry]) -> String {
    let mut lines = Vec::new();
    for e in entries {
        match e.kind.as_str() {
            "message" => {
                let Some(text) = e.text.as_deref().map(str::trim).filter(|s| !s.is_empty()) else {
                    continue;
                };
                let prefix = match e.role.as_deref() {
                    Some("user") => "👤 **你**",
                    Some("assistant") => "🤖 **Orca**",
                    Some(other) => other,
                    None => "💬",
                };
                lines.push(format!("{prefix}：{}", truncate_inline(text, 220)));
            }
            "tool" => {
                if !e.tools.is_empty() {
                    let names: Vec<&str> = e.tools.iter().map(|t| t.name.as_str()).collect();
                    lines.push(format!("🔧 工具：{}", names.join("、")));
                } else if let Some(name) = e.name.as_deref() {
                    lines.push(format!("🔧 工具：`{name}`"));
                }
            }
            "approval" | "question" => {
                let pending = if e.pending == Some(true) {
                    "（待处理）"
                } else {
                    ""
                };
                let detail = e
                    .text
                    .as_deref()
                    .map(|t| truncate_inline(t, 120))
                    .unwrap_or_default();
                lines.push(format!("⏸️ {} {pending}：{detail}", e.kind));
            }
            "error" => {
                if let Some(t) = e.text.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                    lines.push(format!("⚠️ 错误：{}", truncate_inline(t, 160)));
                }
            }
            _ => {}
        }
    }
    lines.join("\n")
}

fn format_hub_help() -> String {
    "**Orca Hub 指令速查（零 token）**\n\
     - `/projects`（`/p`）：查看 Orca 项目与活跃工作区\n\
     - `/sessions [关键词]`（`/s`）：查看可对话的 Orca 会话列表\n\
     - `/bots`（`/b`）：查看所有 Orca Bot\n\
     - `/use <编号|session_id>`（`/session`）：切换到指定会话并预览最近上下文\n\
     - `/bot <名称|编号>`：直接进入某个 Orca Bot 的对话\n\
     - `/new <项目编号|名> [codex|claude]`：在指定工作区新建 chat 会话并进入\n\
     - `/history [条数]`（`/h`）：查看当前会话最近记录\n\
     - `/status`：查看当前模式、Orca 状态与绑定目标\n\
     - `/mode [native|orca [Bot名]|orca-hub]`：实时切换运行模式\n\n\
     绑定目标后，**直接发送普通消息**即以 Namo CardKit 流式卡片与该 Orca 会话/Bot 实时对话（与 `Orca.app` 双向同步）。"
        .to_string()
}

fn start_hub_watcher(
    dir: PathBuf,
    bundle_lock: Arc<RwLock<AgentBundle>>,
    mode_switch_tx: mpsc::UnboundedSender<(AgentMode, Option<String>)>,
) -> Option<RecommendedWatcher> {
    let (tx, mut rx) = mpsc::unbounded_channel::<()>();
    let mut watcher = notify::recommended_watcher(move |res: notify::Result<Event>| {
        if let Ok(ev) = res {
            let relevant = ev.paths.iter().any(|p| {
                matches!(
                    p.file_name().and_then(|s| s.to_str()),
                    Some("agent.toml") | Some("agent.md")
                )
            });
            if relevant {
                let _ = tx.send(());
            }
        }
    })
    .ok()?;
    if watcher.watch(&dir, RecursiveMode::NonRecursive).is_err() {
        return None;
    }
    tokio::spawn(async move {
        while rx.recv().await.is_some() {
            tokio::time::sleep(Duration::from_millis(250)).await;
            while rx.try_recv().is_ok() {}
            match AgentBundle::load(&dir) {
                Ok(reloaded) => {
                    if reloaded.config.agent.mode != AgentMode::OrcaHub {
                        let _ = mode_switch_tx.send((reloaded.config.agent.mode, None));
                        break;
                    }
                    *bundle_lock.write().await = reloaded;
                    info!(dir = %dir.display(), "hot-reloaded agent.toml in orca-hub mode");
                }
                Err(e) => warn!("hot-reload skipped in orca-hub (invalid config): {e}"),
            }
        }
    });
    Some(watcher)
}

async fn serve_hub_ipc(socket_path: &Path, rt: Arc<OrcaHubRuntime>, store: Store) -> Result<()> {
    let _ = std::fs::remove_file(socket_path);
    let listener = UnixListener::bind(socket_path)
        .with_context(|| format!("failed to bind IPC socket {}", socket_path.display()))?;
    loop {
        let (stream, _) = listener.accept().await?;
        let rt_c = rt.clone();
        let store_c = store.clone();
        tokio::spawn(async move {
            let _ = handle_hub_ipc_conn(stream, rt_c, store_c).await;
        });
    }
}

async fn handle_hub_ipc_conn(
    stream: UnixStream,
    rt: Arc<OrcaHubRuntime>,
    store: Store,
) -> Result<()> {
    let (read_half, mut write_half) = stream.into_split();
    let mut reader = BufReader::new(read_half);
    let mut line = String::new();
    reader.read_line(&mut line).await?;
    let req: IpcRequest = serde_json::from_str(line.trim())?;

    let resp = match req {
        IpcRequest::Ping => {
            let pid = rt.orca_client().await.metadata.pid;
            IpcResponse {
                ok: true,
                message: format!("pong (orca-hub mode, orca_pid={pid})"),
            }
        }
        IpcRequest::Ask { prompt, chat_id } => {
            let target = chat_id.or_else(|| store.last_active_chat_id().ok().flatten());
            if let Some(cid) = target {
                tokio::spawn(async move {
                    let _ = rt.dispatch_synthetic_prompt(cid, prompt).await;
                });
                IpcResponse {
                    ok: true,
                    message: "dispatched async prompt to running orca-hub daemon".into(),
                }
            } else {
                IpcResponse {
                    ok: false,
                    message: "no chat_id specified and no prior Feishu conversation recorded".into(),
                }
            }
        }
        IpcRequest::ReleaseQuarantine { id } => match store.release_quarantine(&id)? {
            Some(rec) => {
                tokio::spawn(async move {
                    let _ = rt.dispatch_synthetic_prompt(rec.chat_id, rec.text).await;
                });
                IpcResponse {
                    ok: true,
                    message: format!("released quarantined message `{id}`"),
                }
            }
            None => IpcResponse {
                ok: false,
                message: format!("quarantined message `{id}` not found"),
            },
        },
    };
    write_half
        .write_all(format!("{}\n", serde_json::to_string(&resp)?).as_bytes())
        .await?;
    Ok(())
}

#[cfg(unix)]
async fn sigterm_wait() {
    use tokio::signal::unix::{SignalKind, signal};
    if let Ok(mut sig) = signal(SignalKind::terminate()) {
        sig.recv().await;
    } else {
        std::future::pending::<()>().await;
    }
}

#[cfg(not(unix))]
async fn sigterm_wait() {
    std::future::pending::<()>().await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::orca::OrcaReadTool;

    fn msg(role: &str, text: &str) -> OrcaReadEntry {
        OrcaReadEntry {
            kind: "message".into(),
            role: Some(role.into()),
            text: Some(text.into()),
            name: None,
            state: None,
            pending: None,
            tools: vec![],
        }
    }

    fn tool(name: &str, state: &str) -> OrcaReadEntry {
        OrcaReadEntry {
            kind: "tool".into(),
            role: None,
            text: None,
            name: Some(name.into()),
            state: Some(state.into()),
            pending: None,
            tools: vec![OrcaReadTool {
                name: name.into(),
                state: Some(state.into()),
            }],
        }
    }

    #[test]
    fn extract_turn_entries_handles_empty_growing_and_sliding_windows() {
        // 1. Empty baseline
        let cur = vec![msg("user", "hello"), msg("assistant", "world")];
        let out = extract_turn_entries(&[], &cur, "hello");
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].text.as_deref(), Some("world"));

        // 2. Repeated identical prompt after prior turn
        let base = vec![msg("user", "ping"), msg("assistant", "pong 1")];
        let cur2 = vec![
            msg("user", "ping"),
            msg("assistant", "pong 1"),
            msg("user", "ping"),
            tool("Bash", "completed"),
            msg("assistant", "pong 2"),
        ];
        let out2 = extract_turn_entries(&base, &cur2, "ping");
        assert_eq!(out2.len(), 2);
        assert_eq!(out2[0].kind, "tool");
        assert_eq!(out2[1].text.as_deref(), Some("pong 2"));

        // 3. Sliding window eviction (front entries dropped when hitting limit)
        let base3 = vec![
            msg("user", "old 1"),
            msg("assistant", "old 1 reply"),
            msg("user", "old 2"),
            msg("assistant", "old 2 reply"),
        ];
        let cur3 = vec![
            msg("user", "old 2"),
            msg("assistant", "old 2 reply"),
            msg("user", "new prompt"),
            msg("assistant", "new answer"),
        ];
        let out3 = extract_turn_entries(&base3, &cur3, "new prompt");
        assert_eq!(out3.len(), 1);
        assert_eq!(out3[0].text.as_deref(), Some("new answer"));
    }

    #[test]
    fn summarize_turn_entries_extracts_text_tools_and_pending_approval() {
        let entries = vec![
            tool("Read", "completed"),
            msg("assistant", "Checking config..."),
            OrcaReadEntry {
                kind: "approval".into(),
                role: None,
                text: Some("Run rm -rf?".into()),
                name: None,
                state: None,
                pending: Some(true),
                tools: vec![],
            },
        ];
        let snap = summarize_turn_entries(&entries);
        assert_eq!(snap.steps.len(), 1);
        assert_eq!(snap.steps[0].name, "Read");
        assert!(snap.steps[0].done);
        assert!(snap.body_markdown.contains("Checking config..."));
        assert!(snap.body_markdown.contains("等待审批"));
    }

    #[test]
    fn resolves_bot_session_and_worktree_selectors_by_index_and_name() {
        let bots = vec![
            CachedBotItem {
                id: "b1".into(),
                name: "PM".into(),
                agent: Some("claude".into()),
                paused: false,
                home_session_id: Some("s1".into()),
                all_chat_ids: vec![("s1".into(), true)],
            },
            CachedBotItem {
                id: "b2".into(),
                name: "Engineer".into(),
                agent: Some("codex".into()),
                paused: false,
                home_session_id: Some("s2".into()),
                all_chat_ids: vec![("s2".into(), true)],
            },
        ];
        assert_eq!(resolve_bot_choice(&bots, "2").unwrap().name, "Engineer");
        assert_eq!(resolve_bot_choice(&bots, "pm").unwrap().id, "b1");
        assert_eq!(resolve_bot_choice(&bots, "eng").unwrap().id, "b2");
        assert!(resolve_bot_choice(&bots, "unknown").is_err());

        let sessions = vec![CachedSessionItem {
            orca_session_id: "0e4b1879-aa02-47e3-8240-ca453c78cf2a".into(),
            label: "namo / main".into(),
            agent: "codex".into(),
            state: "idle".into(),
            is_bot: false,
            snippet: None,
        }];
        assert_eq!(
            resolve_session_choice(&sessions, "1").unwrap().orca_session_id,
            "0e4b1879-aa02-47e3-8240-ca453c78cf2a"
        );
        assert_eq!(
            resolve_session_choice(&sessions, "orca_session_id:0e4b1879")
                .unwrap()
                .label,
            "namo / main"
        );

        let wts = vec![CachedWorktreeItem {
            id: "r1::/tmp/namo".into(),
            project_name: "namo".into(),
            display_name: "namo".into(),
            branch: "main".into(),
            path: "/tmp/namo".into(),
            chat_count: 1,
        }];
        assert_eq!(resolve_worktree_choice(&wts, "1").unwrap().project_name, "namo");
        assert_eq!(resolve_worktree_choice(&wts, "namo").unwrap().id, "r1::/tmp/namo");
    }

    #[tokio::test]
    async fn mock_orca_rpc_hub_methods_roundtrip() {
        let tmp = tempfile::tempdir().unwrap();
        let sock_path = tmp.path().join("orca-hub-test.sock");
        let listener = UnixListener::bind(&sock_path).unwrap();
        let meta = json!({
            "version": 1,
            "pid": 12345,
            "runtimeId": "rt-hub-1",
            "authToken": "tok-secret",
            "transports": [
                { "kind": "unix", "endpoint": sock_path.to_string_lossy() }
            ]
        });
        std::fs::write(tmp.path().join("orca-runtime.json"), meta.to_string()).unwrap();

        let srv = tokio::spawn(async move {
            for _ in 0..6 {
                let Ok((stream, _)) = listener.accept().await else {
                    break;
                };
                let (r, mut w) = stream.into_split();
                let mut reader = BufReader::new(r);
                let mut line = String::new();
                if reader.read_line(&mut line).await.unwrap_or(0) == 0 {
                    continue;
                }
                let req: Value = serde_json::from_str(line.trim()).unwrap();
                let id = req["id"].as_str().unwrap().to_string();
                let method = req["method"].as_str().unwrap();
                let result = match method {
                    "project.list" => json!({ "projects": [{ "id": "p1", "displayName": "namo", "kind": "git" }] }),
                    "worktree.list" => json!({ "worktrees": [{ "id": "p1::/tmp/namo", "displayName": "namo", "branch": "main", "path": "/tmp/namo", "isArchived": false }] }),
                    "agent.list" => json!({ "agents": [{ "orcaSessionId": "sess-1", "kind": "chat", "agent": "codex", "state": "idle", "worktreeId": "p1::/tmp/namo", "workspace": "namo", "updatedAt": 100 }] }),
                    "agent.send" => {
                        assert!(
                            req.get("orchestrationRequestId")
                                .and_then(Value::as_str)
                                .map(|s| !s.is_empty())
                                .unwrap_or(false),
                            "agent.send must carry top-level orchestrationRequestId"
                        );
                        json!({ "status": "accepted", "receipt": { "requestId": "req-1", "orcaSessionId": "sess-1", "delivery": "admitted_submitted" } })
                    }
                    "agent.wait" => json!({ "status": "done", "outcome": "success" }),
                    "agent.read" => json!({ "orcaSessionId": "sess-1", "kind": "chat", "agent": "codex", "state": "idle", "entries": [{ "kind": "message", "role": "user", "text": "hi" }, { "kind": "message", "role": "assistant", "text": "hello from orca" }] }),
                    _ => json!({}),
                };
                let resp = json!({
                    "id": id,
                    "ok": true,
                    "result": result,
                    "_meta": { "runtimeId": "rt-hub-1" }
                });
                let _ = w.write_all(format!("{resp}\n").as_bytes()).await;
            }
        });

        let client = OrcaRpcClient::from_user_data_dir(tmp.path()).unwrap();
        let projects = list_orca_projects(&client).await.unwrap();
        assert_eq!(projects.len(), 1);
        assert_eq!(projects[0].display_name, "namo");

        let wts = list_orca_worktrees(&client).await.unwrap();
        assert_eq!(wts.len(), 1);

        let agents = list_orca_agents(&client).await.unwrap();
        assert_eq!(agents.len(), 1);
        assert_eq!(agents[0].orca_session_id.as_deref(), Some("sess-1"));

        let receipt = send_orca_agent_message(&client, "sess-1", "hi", false)
            .await
            .unwrap();
        assert_eq!(receipt.request_id, "req-1");

        let wait = wait_orca_agent_request(&client, "req-1", 10).await.unwrap();
        assert_eq!(wait.status, "done");
        assert_eq!(wait.outcome.as_deref(), Some("success"));

        let read = read_orca_agent_session(&client, "sess-1", 20).await.unwrap();
        let turn = extract_turn_entries(&[], &read.entries, "hi");
        let snap = summarize_turn_entries(turn);
        assert_eq!(snap.body_markdown, "hello from orca");

        srv.abort();
    }
}
