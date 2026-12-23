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

use crate::config::{AgentBundle, AgentMode};
use crate::daemon::{IpcRequest, IpcResponse};
use crate::db::Store;
use crate::engine::ToolStepInfo;
use crate::feishu::api::FeishuApi;
use crate::feishu::card::{self, CardPhase, CardRenderState};
use crate::feishu::{
    CardDelivery, InFlightGuard, InboundMessage, format_shutdown_interrupted_body,
    parse_inbound_event, prepare_outbound_reply, send_plain_reply_to,
};
use crate::orca::{
    BotTargetResolution, NlModeCommand, OrcaAgentRow, OrcaProject, OrcaReadEntry, OrcaRpcClient,
    OrcaWorktree, check_orca_readiness, ensure_orca_runtime, fetch_orca_bots,
    format_bot_selection_help, launch_orca_chat_in_worktree, list_orca_agents, list_orca_bot_chats,
    list_orca_projects, list_orca_worktrees, owner_alert, parse_nl_mode_command, preview_orca_bot_target,
    read_orca_agent_session, send_orca_agent_message, strip_leading_feishu_mentions,
    strip_nl_wrappers, strip_orca_session_prefix, strip_prefix_ci, strip_suffix_ci,
    try_attach_running, wait_orca_agent_request,
};

use crate::feishu::ModeOrigin;
mod handoff;
#[cfg(test)]
mod numbering_tests;
#[cfg(test)]
mod test_support;
pub(crate) use handoff::{HandoffChange, is_direct_bot_request};

const HUB_SESSION_ENGINE: &str = "orca-hub";
const HUB_READ_LIMIT: usize = 40;
const HUB_POLL_INTERVAL: Duration = Duration::from_millis(700);
const DEFAULT_SESSIONS_LIMIT: usize = 15;
const PROJECTS_LIMIT: usize = 20;

pub enum HubExit {
    Shutdown,
    SwitchMode {
        target: AgentMode,
        origin: Option<ModeOrigin>,
        handoff: Option<HandoffChange>,
    },
}

#[derive(Debug, Clone)]
struct HubTarget {
    orca_session_id: String,
    bot_id: Option<String>,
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
    bot_id: Option<String>,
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

// Only displayed lists define numbering. An empty result is still a snapshot.
#[derive(Default)]
struct ChatBrowseCache {
    worktrees: Option<Vec<CachedWorktreeItem>>,
    sessions: Option<Vec<CachedSessionItem>>,
    bots: Option<Vec<CachedBotItem>>,
    last_listed: Option<SwitchTargetHint>,
}

enum HubSlashAction {
    ReplyOnly(String),
    SwitchTargetAndRoute {
        notice: String,
        follow_up_text: String,
    },
    SwitchMode {
        target: AgentMode,
        bot_id_to_save: Option<String>,
        explicit: bool,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ResolveOutcome<T> {
    Matched(T),
    Ambiguous(String),
    NotFound(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SwitchTargetHint {
    PreferBot,
    PreferSession,
    /// Explicit Hub topic (e.g. "绑定目标换成 X") without bot/session preference:
    /// checks bot then session by name, or only the last listed kind by number.
    ExplicitAny,
    /// Bare switch verb (e.g. "切到 X", "换成 X", "use X"):
    /// uses strict partial matching and passes through to the active agent on miss.
    Auto,
    /// Bare "找 [一下] <X>" without explicit bot/session noun:
    /// only matches Bots (never project session substrings) with strict matching and passes through on miss.
    AutoBotOnly,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum HubNlIntent {
    Mode(NlModeCommand),
    ListProjects,
    ListBots,
    ListSessions { filter: Option<String> },
    History { limit: usize },
    CurrentTarget,
    Status,
    NewSession {
        selector: String,
        agent: Option<String>,
    },
    SwitchTarget {
        selector: String,
        hint: SwitchTargetHint,
        follow_up: Option<String>,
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
    mode_switch_tx: mpsc::UnboundedSender<(AgentMode, Option<ModeOrigin>)>,
    pending_mode_origin: Arc<Mutex<Option<handoff::Pending>>>,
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
    switched_notify_chat: Option<&ModeOrigin>,
    owner: Option<owner_alert::DepartingOwner>,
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
        mpsc::unbounded_channel::<(AgentMode, Option<ModeOrigin>)>();
    let pending_mode_origin: Arc<Mutex<Option<handoff::Pending>>> = Arc::new(Mutex::new(None));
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
    let (ev_tx, mut ev_rx) = mpsc::unbounded_channel();
    let ws_task = match crate::daemon::start_receiver(
        api_host,
        creds,
        ev_tx,
        switched_notify_chat,
        runtime.init_bot_identity(),
    )
    .await
    {
        Ok(Some(task)) => task,
        Ok(None) => {
            managed.stop_managed_child().await;
            return Ok(HubExit::Shutdown);
        }
        Err(err) => {
            managed.stop_managed_child().await;
            return Err(err);
        }
    };

    if let Some(origin) = switched_notify_chat
        && let Err(err) = origin.verify(&*bundle_lock.read().await, creds_override)
    {
        ws_task.abort();
        let _ = ws_task.await;
        managed.stop_managed_child().await;
        return Err(err);
    }

    let switch = switched_notify_chat.and_then(ModeOrigin::commit);
    owner_alert::observe(&*bundle_lock.read().await, &api, Some(&managed.client), owner, switch);

    // 1. Hot-reload watcher for agent.toml & agent.md (also detects live switch to native / orca)
    let _watcher = start_hub_watcher(watch_dir, runtime.clone());

    // 2. Unix domain socket IPC server (`namo status`, `namo doctor`, `namo ask`, `namo inbox --release`)
    let rt_ipc = runtime.clone();
    let store_ipc = store.clone();
    let sock_path = ipc_socket.clone();
    let ipc_task = tokio::spawn(async move {
        if let Err(e) = serve_hub_ipc(&sock_path, rt_ipc, store_ipc).await {
            error!("orca-hub IPC server error: {e}");
        }
    });

    if let Some(origin) = switched_notify_chat {
        let cid = &origin.chat_id;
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
        let bundle = bundle_lock.read().await.clone();
        crate::orca::send_mode_notice(&api, &bundle, cid, &notice, false).await;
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
                let pending = pending_mode_origin.lock().await.take()
                    .filter(|p| p.change.is_some() == (target == AgentMode::Orca));
                let resolved_origin = origin_chat_id.or_else(|| pending.as_ref().map(|p| p.origin.clone()));
                info!(target = %target, "agent.toml switched mode away from `orca-hub`; closing Feishu WS");
                break HubExit::SwitchMode {
                    target,
                    origin: resolved_origin,
                    handoff: pending.and_then(|p| p.change),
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
    let _ = ws_task.await;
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

        let handoff = crate::feishu::mode::switches_mode(&msg.text, AgentMode::OrcaHub);
        if handoff && !crate::feishu::mode::is_control_event(&ev, &self.api, bot_oid.as_deref()) {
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
            Err(e) => {
                warn!("failed to persist inbound message (orca-hub): {e}");
                if handoff {
                    return;
                }
            }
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
            || access.allow_chats.iter().any(|c| c == &msg.chat_id)
            || (handoff && self.may_handoff(&msg).await);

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

    async fn send_and_record_plain_reply(&self, msg: &InboundMessage, reply: &str) -> Result<()> {
        send_plain_reply_to(&self.api, msg, reply).await?;
        let agent_id = self.bundle.read().await.config.agent.id.clone();
        if let Err(e) = self.store.record_message(
            &format!("out_{}", uuid::Uuid::new_v4()),
            &msg.chat_id,
            &agent_id,
            "out",
            reply,
        ) {
            warn!("failed to persist outbound hub reply (orca-hub): {e}");
        }
        Ok(())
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
        if crate::feishu::mode::switches_mode(trimmed, AgentMode::OrcaHub)
            && !self.may_handoff(&msg).await
        {
            self.send_and_record_plain_reply(
                &msg,
                "切换模式影响整个应用，仅允许已配对机主或明确授权的用户发起。",
            )
            .await?;
            return Ok(());
        }
        let action = if trimmed.starts_with('/') {
            self.maybe_handle_slash_command(&msg.chat_id, trimmed).await
        } else {
            self.maybe_handle_nl_command(&msg.chat_id, trimmed).await
        };
        if let Some(action) = action {
            match action {
                HubSlashAction::ReplyOnly(reply) => {
                    self.send_and_record_plain_reply(&msg, &reply).await?;
                }
                HubSlashAction::SwitchTargetAndRoute {
                    notice,
                    follow_up_text,
                } => {
                    self.send_and_record_plain_reply(&msg, &notice).await?;
                    let mut routed = msg.clone();
                    routed.text = follow_up_text;
                    return self.route_chat_turn(&routed).await;
                }
                HubSlashAction::SwitchMode {
                    target: AgentMode::Orca,
                    bot_id_to_save: Some(bot_id),
                    explicit,
                } => {
                    if let Err(reason) = self.begin_handoff(&msg, bot_id, explicit).await {
                        self.send_and_record_plain_reply(&msg, reason).await?;
                    }
                }
                HubSlashAction::SwitchMode {
                    target: AgentMode::Native,
                    ..
                } => {
                    let bundle = self.bundle.read().await.clone();
                    let Some(before) = self.handoff_snapshot(&bundle, &msg).await else {
                        self.send_and_record_plain_reply(&msg, "权限或配置已变更，未切换模式。")
                            .await?;
                        return Ok(());
                    };
                    let origin = crate::feishu::mode::prepare(
                        &msg,
                        &self.api,
                        &bundle,
                        before,
                        AgentMode::Native,
                        None,
                    )?;
                    let mut pending = self.pending_mode_origin.lock().await;
                    if pending.is_some() || self.is_shutting_down() {
                        return Ok(());
                    }
                    if self.mode_switch_tx.is_closed() || origin.apply(&msg.sender_open_id).is_err() {
                        drop(pending);
                        self.send_and_record_plain_reply(&msg, "切换失败，无法保存模式。")
                            .await?;
                        return Ok(());
                    }
                    if self
                        .mode_switch_tx
                        .send((AgentMode::Native, Some(origin.clone())))
                        .is_err()
                    {
                        drop(pending);
                        origin.fail().await;
                        return Ok(());
                    }
                    *pending = Some(handoff::Pending {
                        origin,
                        change: None,
                    });
                }
                HubSlashAction::SwitchMode { .. } => return Ok(()),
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
            "/mode" => self.cmd_mode(chat_id, &rest).await,
            _ => None,
        }
    }

    async fn cmd_mode(&self, chat_id: &str, rest: &[&str]) -> Option<HubSlashAction> {
        let ok = |s: String| Some(HubSlashAction::ReplyOnly(s));
        let sub = rest.first().map(|s| s.to_ascii_lowercase());
        match sub.as_deref() {
            None | Some("status") => {
                self.execute_mode_command(chat_id, NlModeCommand::Status)
                    .await
            }
            Some("orca-hub") | Some("hub") => {
                self.execute_mode_command(
                    chat_id,
                    NlModeCommand::Switch {
                        target: AgentMode::OrcaHub,
                        bot_selector: None,
                    },
                )
                .await
            }
            Some("native") | Some("agent") => {
                self.execute_mode_command(
                    chat_id,
                    NlModeCommand::Switch {
                        target: AgentMode::Native,
                        bot_selector: None,
                    },
                )
                .await
            }
            Some("orca") => {
                let bot_selector = if rest.len() > 1 {
                    Some(rest[1..].join(" "))
                } else {
                    None
                };
                self.execute_mode_command(
                    chat_id,
                    NlModeCommand::Switch {
                        target: AgentMode::Orca,
                        bot_selector,
                    },
                )
                .await
            }
            Some(other) => ok(format!(
                "未知模式 `{other}`。用法：`/mode native` | `/mode orca [Bot名]` | `/mode orca-hub`"
            )),
        }
    }

    async fn resolve_active_hub_bot_id(&self, chat_id: &str) -> Option<String> {
        // An app-wide transition must never use a cached, closed or ambiguous
        // chat, even if it is still suitable for rendering a Hub status label.
        let persisted = self.store.get_session(&hub_session_key(chat_id)).ok()??;
        let sid = strip_orca_session_prefix(&persisted.session_id);
        if persisted.engine != HUB_SESSION_ENGINE
            || sid.is_empty()
            || self
                .targets
                .lock()
                .await
                .get(chat_id)
                .is_some_and(|t| strip_orca_session_prefix(&t.orca_session_id) != sid)
        {
            return None;
        }
        let bots = self.fetch_bots_catalog().await.ok()?;
        let mut matches = bots
            .iter()
            .filter(|b| b.all_chat_ids.iter().any(|(id, _)| id == sid));
        let bot = matches.next()?;
        (matches.next().is_none() && !bot.paused).then(|| bot.id.clone())
    }

    async fn execute_mode_command(
        &self,
        chat_id: &str,
        cmd: NlModeCommand,
    ) -> Option<HubSlashAction> {
        let bundle = self.bundle.read().await.clone();
        let ok = |s: String| Some(HubSlashAction::ReplyOnly(s));
        match cmd {
            NlModeCommand::Status => {
                let readiness = check_orca_readiness(&bundle.config.orca).await;
                ok(format!(
                    "**当前模式：`orca-hub`**（Namo 路由控制台 · 零 token 指令 + CardKit 流式卡片）\n\
                     - 本机 Orca：{}\n\
                     - 用法：`/mode native` | `/mode orca [Bot名]` | `/mode orca-hub`（也支持自然语言如「切回原生模式」）",
                    readiness.summary_line()
                ))
            }
            NlModeCommand::Switch {
                target: AgentMode::OrcaHub,
                ..
            } => ok("当前已是 `orca-hub` 模式。".into()),
            NlModeCommand::Switch {
                target: AgentMode::Native,
                ..
            } => Some(HubSlashAction::SwitchMode {
                target: AgentMode::Native,
                bot_id_to_save: None,
                explicit: false,
            }),
            NlModeCommand::Switch {
                target: AgentMode::Orca,
                bot_selector,
            } => {
                let readiness = check_orca_readiness(&bundle.config.orca).await;
                if !readiness.can_start() {
                    return ok(readiness.unavailable_message());
                }
                // Owner Option A: bare `/mode orca` (or NL "切到 orca") inherits the current
                // chat's active Hub Bot when bound to one.
                let inherited_bot_id = if bot_selector.is_none() {
                    self.resolve_active_hub_bot_id(chat_id).await
                } else {
                    None
                };
                let Some(selector) = bot_selector.as_deref().or(inherited_bot_id.as_deref()) else {
                    return ok(handoff::NO_TARGET.into());
                };
                let bot_id_to_save =
                    match preview_orca_bot_target(&bundle, Some(self.api.app_id()), Some(selector))
                        .await
                    {
                        Ok(BotTargetResolution::Matched { id, .. }) => {
                            if inherited_bot_id.as_ref().is_some_and(|saved| saved != &id) {
                                return ok(handoff::NO_TARGET.into());
                            }
                            Some(id)
                        }
                        Ok(BotTargetResolution::Ambiguous { available }) => {
                            return ok(format_bot_selection_help(
                                &bundle.config.agent.display_name,
                                &available,
                                true,
                            ));
                        }
                        Ok(BotTargetResolution::NoBots) => {
                            return ok(format_bot_selection_help(
                                &bundle.config.agent.display_name,
                                &[],
                                true,
                            ));
                        }
                        Ok(BotTargetResolution::RuntimeUnavailable) => {
                            return ok(readiness.unavailable_message());
                        }
                        Err(_) => return ok("⚠️ 校验 Orca 目标 Bot 失败，已取消切换。".into()),
                    };
                Some(HubSlashAction::SwitchMode {
                    target: AgentMode::Orca,
                    bot_id_to_save,
                    explicit: bot_selector.is_some(),
                })
            }
        }
    }

    async fn maybe_handle_nl_command(&self, chat_id: &str, text: &str) -> Option<HubSlashAction> {
        let intent = parse_nl_hub_intent(text)?;
        match intent {
            HubNlIntent::Mode(cmd) => self.execute_mode_command(chat_id, cmd).await,
            HubNlIntent::ListProjects => Some(HubSlashAction::ReplyOnly(
                self.cmd_projects(chat_id).await,
            )),
            HubNlIntent::ListBots => Some(HubSlashAction::ReplyOnly(self.cmd_bots(chat_id).await)),
            HubNlIntent::ListSessions { filter } => Some(HubSlashAction::ReplyOnly(
                self.cmd_sessions(chat_id, filter.as_deref()).await,
            )),
            HubNlIntent::History { limit } => Some(HubSlashAction::ReplyOnly(
                self.cmd_history(chat_id, limit).await,
            )),
            HubNlIntent::CurrentTarget => Some(HubSlashAction::ReplyOnly(
                self.cmd_current_target(chat_id).await,
            )),
            HubNlIntent::Status => {
                Some(HubSlashAction::ReplyOnly(self.cmd_status(chat_id).await))
            }
            HubNlIntent::NewSession { selector, agent } => Some(HubSlashAction::ReplyOnly(
                self.cmd_new_session(chat_id, &selector, agent.as_deref())
                    .await,
            )),
            HubNlIntent::SwitchTarget {
                selector,
                hint,
                follow_up,
            } => {
                self.handle_nl_switch_target(chat_id, &selector, hint, follow_up)
                    .await
            }
        }
    }

    async fn handle_nl_switch_target(
        &self,
        chat_id: &str,
        selector: &str,
        hint: SwitchTargetHint,
        follow_up: Option<String>,
    ) -> Option<HubSlashAction> {
        let is_index_selector = parse_explicit_index(selector).is_some();
        let strict_auto = matches!(hint, SwitchTargetHint::Auto | SwitchTargetHint::AutoBotOnly);

        let resolve_bot = |bots: &[CachedBotItem]| -> ResolveOutcome<HubTarget> {
            match resolve_bot_choice_detailed(bots, selector, strict_auto) {
                ResolveOutcome::Matched(matched) => match matched.home_session_id {
                    Some(sid) => ResolveOutcome::Matched(HubTarget {
                        orca_session_id: sid,
                        bot_id: Some(matched.id),
                        label: matched.name,
                        agent: matched.agent.unwrap_or_else(|| "agent".to_string()),
                    }),
                    None => ResolveOutcome::NotFound(format!(
                        "⚠️ Bot **{}** 尚未初始化 Home Chat，请先在 Orca.app 打开一次该 Bot。",
                        matched.name
                    )),
                },
                ResolveOutcome::Ambiguous(msg) => ResolveOutcome::Ambiguous(msg),
                ResolveOutcome::NotFound(msg) => ResolveOutcome::NotFound(msg),
            }
        };

        let resolve_session = |sessions: &[CachedSessionItem]| -> ResolveOutcome<HubTarget> {
            match resolve_session_choice_detailed(sessions, selector, strict_auto) {
                ResolveOutcome::Matched(matched) => ResolveOutcome::Matched(HubTarget {
                    orca_session_id: matched.orca_session_id,
                    bot_id: matched.bot_id,
                    label: matched.label,
                    agent: matched.agent,
                }),
                ResolveOutcome::Ambiguous(msg) => ResolveOutcome::Ambiguous(msg),
                ResolveOutcome::NotFound(msg) => ResolveOutcome::NotFound(msg),
            }
        };

        let pick_pair = |primary: ResolveOutcome<HubTarget>,
                         secondary: ResolveOutcome<HubTarget>|
         -> ResolveOutcome<HubTarget> {
            match primary {
                ResolveOutcome::Matched(t) => ResolveOutcome::Matched(t),
                ResolveOutcome::Ambiguous(msg) => ResolveOutcome::Ambiguous(msg),
                ResolveOutcome::NotFound(first_err) => match secondary {
                    ResolveOutcome::Matched(t) => ResolveOutcome::Matched(t),
                    ResolveOutcome::Ambiguous(msg) => ResolveOutcome::Ambiguous(msg),
                    ResolveOutcome::NotFound(_) => ResolveOutcome::NotFound(first_err),
                },
            }
        };

        let outcome = if is_index_selector {
            let use_bots = match hint {
                SwitchTargetHint::PreferBot | SwitchTargetHint::AutoBotOnly => true,
                SwitchTargetHint::PreferSession => false,
                SwitchTargetHint::ExplicitAny | SwitchTargetHint::Auto => {
                    let cache = self.browse_cache.lock().await;
                    cache.get(chat_id).and_then(|c| c.last_listed)
                        == Some(SwitchTargetHint::PreferBot)
                }
            };
            if use_bots {
                match self.bot_choices(chat_id, selector).await {
                    Ok(bots) => resolve_bot(&bots),
                    Err(msg) => return Some(HubSlashAction::ReplyOnly(msg)),
                }
            } else {
                match self.session_choices(chat_id, selector).await {
                    Ok(sessions) => resolve_session(&sessions),
                    Err(msg) => return Some(HubSlashAction::ReplyOnly(msg)),
                }
            }
        } else {
            let bots = self.fetch_bots_catalog().await.unwrap_or_default();
            let (sessions, _) = self.fetch_sessions_catalog(None).await.unwrap_or_default();
            match hint {
                SwitchTargetHint::AutoBotOnly => resolve_bot(&bots),
                SwitchTargetHint::PreferSession => {
                    pick_pair(resolve_session(&sessions), resolve_bot(&bots))
                }
                _ => pick_pair(resolve_bot(&bots), resolve_session(&sessions)),
            }
        };

        let target = match outcome {
            ResolveOutcome::Matched(t) => t,
            ResolveOutcome::Ambiguous(msg) => {
                // NEVER silently swallow ambiguity (e.g. "切到 Engineer" matching multiple bots).
                return Some(HubSlashAction::ReplyOnly(msg));
            }
            ResolveOutcome::NotFound(reason) if is_index_selector => {
                return Some(HubSlashAction::ReplyOnly(reason));
            }
            ResolveOutcome::NotFound(_) => {
                // Bare risky verbs / AutoBotOnly silently pass through when the chat already has
                // an active target.
                let has_active = self.resolve_active_target(chat_id).await.is_some();
                if matches!(hint, SwitchTargetHint::Auto | SwitchTargetHint::AutoBotOnly)
                    && has_active
                {
                    return None;
                }
                let kind = match hint {
                    SwitchTargetHint::PreferBot | SwitchTargetHint::AutoBotOnly => "Bot",
                    _ => "会话或 Bot",
                };
                let bots = self.cmd_bots(chat_id).await;
                return Some(HubSlashAction::ReplyOnly(format!(
                    "未找到匹配 `{selector}` 的 Orca {kind}。\n\n{bots}"
                )));
            }
        };

        self.set_active_target(chat_id, target.clone()).await;

        if let Some(prompt) = follow_up.filter(|s| !s.trim().is_empty()) {
            let notice = format!(
                "↪️ 已切换到 **{}**（`{}` · `{}`），正在转达消息…",
                target.label,
                target.agent,
                short_id(&target.orca_session_id)
            );
            return Some(HubSlashAction::SwitchTargetAndRoute {
                notice,
                follow_up_text: prompt,
            });
        }

        let preview = self.recent_preview_block(&target.orca_session_id, 4).await;
        Some(HubSlashAction::ReplyOnly(format!(
            "✅ 已切换到 **{}**（`{}` · `{}`），现在直接发消息即可对话。{preview}",
            target.label,
            target.agent,
            short_id(&target.orca_session_id)
        )))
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

        let shown = &worktrees[..worktrees.len().min(PROJECTS_LIMIT)];
        {
            let mut cache = self.browse_cache.lock().await;
            cache.entry(chat_id.to_string()).or_default().worktrees = Some(shown.to_vec());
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

        for (idx, w) in shown.iter().enumerate() {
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

        if worktrees.len() > shown.len() {
            lines.push(format!(
                "*… 另有 {} 个工作区未展开*",
                worktrees.len() - shown.len()
            ));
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
            let entry = cache.entry(chat_id.to_string()).or_default();
            entry.bots = Some(bots.clone());
            entry.last_listed = Some(SwitchTargetHint::PreferBot);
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

            let label = if let Some((b, is_home)) = bot_entry {
                if *is_home {
                    b.name.clone()
                } else {
                    format!("{} (子会话)", b.name)
                }
            } else {
                let ws = row.workspace.trim();
                let repo = row.repo.as_deref().unwrap_or("").trim();
                let title = row.title.as_deref().unwrap_or("").trim();
                if !repo.is_empty() && !ws.is_empty() && repo != ws {
                    format!("{repo} / {ws}")
                } else if !ws.is_empty() {
                    ws.to_string()
                } else if !title.is_empty() {
                    truncate_inline(title, 36)
                } else {
                    short_id(&sid).to_string()
                }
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
                bot_id: bot_entry.map(|(bot, _)| bot.id.clone()),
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
                bot_id: Some(b.id),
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
            let entry = cache.entry(chat_id.to_string()).or_default();
            entry.sessions = Some(shown.clone());
            entry.last_listed = Some(SwitchTargetHint::PreferSession);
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
            let badge = if s.bot_id.is_some() { "[Bot]" } else { "[项目]" };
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

    async fn cmd_current_target(&self, chat_id: &str) -> String {
        let Some(target) = self.resolve_active_target(chat_id).await else {
            return "当前尚未绑定任何 Orca 会话。\n可直接说「有哪些会话」或「有哪些 bot」查看并切换目标。"
                .to_string();
        };
        let client = self.orca_client().await;
        let state = read_orca_agent_session(&client, &target.orca_session_id, 1)
            .await
            .ok()
            .and_then(|r| r.state)
            .unwrap_or_else(|| "idle".to_string());
        format!(
            "当前会话：**{}**（`{}` · {state} · `{}`）\n直接发消息即可继续对话；说「看看最近记录」可查上下文，或说「有哪些会话 / 切到 <名称>」切换目标。",
            target.label,
            target.agent,
            short_id(&target.orca_session_id)
        )
    }

    async fn cmd_show_current_or_sessions(&self, chat_id: &str) -> String {
        if self.resolve_active_target(chat_id).await.is_some() {
            self.cmd_current_target(chat_id).await
        } else {
            self.cmd_sessions(chat_id, None).await
        }
    }

    async fn bot_choices(
        &self,
        chat_id: &str,
        selector: &str,
    ) -> Result<Vec<CachedBotItem>, String> {
        if parse_explicit_index(selector).is_some() {
            let cache = self.browse_cache.lock().await;
            if let Some(bots) = cache.get(chat_id).and_then(|c| c.bots.as_ref()) {
                return Ok(bots.clone());
            }
        }
        self.fetch_bots_catalog()
            .await
            .map_err(|e| format!("❌ 读取 Orca Bots 失败：`{e}`"))
    }

    async fn cmd_select_bot(&self, chat_id: &str, selector: &str) -> String {
        let trimmed = selector.trim();
        let bots = match self.bot_choices(chat_id, trimmed).await {
            Ok(bots) => bots,
            Err(msg) => return msg,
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
            bot_id: Some(matched.id),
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

    async fn session_choices(
        &self,
        chat_id: &str,
        selector: &str,
    ) -> Result<Vec<CachedSessionItem>, String> {
        let numbered = parse_explicit_index(selector).is_some();
        if numbered {
            let cache = self.browse_cache.lock().await;
            if let Some(sessions) = cache.get(chat_id).and_then(|c| c.sessions.as_ref()) {
                return Ok(sessions.clone());
            }
        }
        let (mut sessions, _) = self
            .fetch_sessions_catalog(None)
            .await
            .map_err(|e| format!("❌ 读取 Orca Sessions 失败：`{e}`"))?;
        if numbered {
            sessions.truncate(DEFAULT_SESSIONS_LIMIT);
        }
        Ok(sessions)
    }

    async fn cmd_use_session(&self, chat_id: &str, selector: &str) -> String {
        let trimmed = selector.trim();
        let sessions = match self.session_choices(chat_id, trimmed).await {
            Ok(sessions) => sessions,
            Err(msg) => return msg,
        };

        let matched = match resolve_session_choice(&sessions, trimmed) {
            Ok(s) => s,
            Err(msg) => {
                // Allow direct binding by full orca_session_id even if not in current listing
                let bare = strip_orca_session_prefix(trimmed);
                if parse_explicit_index(trimmed).is_none() && looks_like_uuid(bare) {
                    let client = self.orca_client().await;
                    if let Ok(read) = read_orca_agent_session(&client, bare, 4).await {
                        if read.kind == "terminal" {
                            return "⚠️ 该会话是终端型 PTY 会话，Orca 仅支持向 `chat` 型会话发送消息；可用 `/new <项目>` 新建 chat 会话。".to_string();
                        }
                        let target = HubTarget {
                            orca_session_id: bare.to_string(),
                            bot_id: None,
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
            bot_id: matched.bot_id,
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
        let numbered = parse_list_number(trimmed).is_some();
        let cached_wt = if numbered {
            self.browse_cache
                .lock()
                .await
                .get(chat_id)
                .and_then(|c| c.worktrees.clone())
        } else {
            None
        };
        let worktrees = if let Some(cached_wt) = cached_wt {
            cached_wt
        } else {
            match self.fetch_projects_and_worktrees().await {
                Ok((_, mut wts)) => {
                    if numbered {
                        wts.truncate(PROJECTS_LIMIT);
                    }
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
                    bot_id: None,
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
                let sid = &t.orca_session_id;
                let (read, list, bot) = tokio::join!(
                    read_orca_agent_session(&client, sid, 1),
                    list_orca_agents(&client),
                    async {
                        let id = t.bot_id.as_ref()?;
                        fetch_orca_bots(&client).await.ok()?.1.into_iter().find(|b| &b.id == id)
                    }
                );
                let read = read.ok().filter(|r| strip_orca_session_prefix(&r.orca_session_id) == sid);
                let row = list.unwrap_or_default().into_iter().find(|r| {
                    r.orca_session_id.as_deref().map(strip_orca_session_prefix) == Some(sid)
                });
                let live_state = read.as_ref().and_then(|r| r.state.as_deref())
                    .or_else(|| row.as_ref().map(|r| r.state.as_str()).filter(|s| !s.is_empty()))
                    .unwrap_or("unknown");
                let agent = read.as_ref().and_then(|r| r.agent.as_deref())
                    .or_else(|| row.as_ref().and_then(|r| r.agent.as_deref()))
                    .or_else(|| bot.as_ref().and_then(|b| b.agent.as_deref()))
                    .and_then(crate::engine::status_name)
                    .unwrap_or("unknown");
                let model = read.as_ref().and_then(|r| r.model.as_deref())
                    .or_else(|| row.as_ref().and_then(|r| r.model.as_deref()))
                    .map(|m| format!("`{m}`"))
                    .or_else(|| bot.as_ref()?.model.as_deref().map(|m| format!("`{m}`（Bot 默认）")))
                    .unwrap_or_else(|| "`unknown`".into());
                format!(
                    "**{}**（{live_state} · `{}`）\n- Agent：`{agent}`\n- 模型：{model}",
                    t.label,
                    short_id(sid)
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
                bot_id: found.bot_id,
                label: found.label,
                agent: found.agent,
            }
        } else {
            HubTarget {
                orca_session_id: sid.clone(),
                bot_id: None,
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
            self.send_and_record_plain_reply(msg, &reply).await?;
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
                let _ = self.store.record_message(
                    &format!("out_{}", uuid::Uuid::new_v4()),
                    &msg.chat_id,
                    &bundle.config.agent.id,
                    "out",
                    &render_state.body_markdown,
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
            let _ = self.store.record_message(
                &format!("out_{}", uuid::Uuid::new_v4()),
                &msg.chat_id,
                &bundle.config.agent.id,
                "out",
                &render_state.body_markdown,
            );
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

fn normalize_whitespace_lower(s: &str) -> String {
    s.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

fn strip_spaces_lower(s: &str) -> String {
    s.chars()
        .filter(|c| !c.is_whitespace())
        .collect::<String>()
        .to_lowercase()
}

enum ListIndex {
    Number(usize),
    Last,
}

impl ListIndex {
    fn select<T: Clone>(self, items: &[T], kind: &str, selector: &str) -> Result<T, String> {
        let item = match self {
            Self::Last => items.last(),
            Self::Number(n) => n.checked_sub(1).and_then(|i| items.get(i)),
        };
        item.cloned().ok_or_else(|| match items.len() {
            0 => format!("当前没有可用的{kind}。"),
            1 => format!("编号 `{selector}` 超出范围（当前只有 1 个{kind}，请使用编号 1）。"),
            n => format!("编号 `{selector}` 超出范围（当前共 {n} 个{kind}，有效范围 1 到 {n}）。"),
        })
    }
}

fn parse_list_number(selector: &str) -> Option<ListIndex> {
    let t = selector.trim();
    let digits = t.strip_prefix('#').unwrap_or(t).trim();
    // Even an overflowing number must never fall through to name or ID matching.
    (!digits.is_empty() && digits.bytes().all(|c| c.is_ascii_digit()))
        .then(|| ListIndex::Number(digits.parse().unwrap_or(usize::MAX)))
}

fn parse_explicit_index(selector: &str) -> Option<ListIndex> {
    match selector.trim() {
        "最后一个" | "最末一个" | "last" => Some(ListIndex::Last),
        _ => parse_list_number(selector),
    }
}

fn map_zh_role_alias(selector: &str, strict_auto: bool) -> Option<&'static str> {
    match selector.trim() {
        "项目经理" | "产品经理" => Some("PM"),
        "设计师" | "视觉设计师" | "视觉设计" => Some("Designer"),
        "首席技术官" | "技术总监" | "架构师" => Some("CTO"),
        "测试工程师" | "质量验收" => Some("QA"),
        "决策顾问" => Some("Master"),
        "工程师" => Some("Engineer"),
        // Generic words only alias when user explicitly signaled a Bot/target switch (!strict_auto)
        // so bare coding phrases like "换成 测试" / "改成 开发" pass through cleanly.
        "测试" => (!strict_auto).then_some("QA"),
        "研发" | "开发" => (!strict_auto).then_some("Engineer"),
        "顾问" => (!strict_auto).then_some("Master"),
        _ => None,
    }
}

fn matches_partial_name(candidate: &str, needle: &str, strict_auto: bool) -> bool {
    let cand_lower = normalize_whitespace_lower(candidate);
    let needle_lower = normalize_whitespace_lower(needle);
    if needle_lower.is_empty() {
        return false;
    }
    if !strict_auto {
        let cand_compact = strip_spaces_lower(candidate);
        let needle_compact = strip_spaces_lower(needle);
        return cand_lower.contains(&needle_lower) || cand_compact.contains(&needle_compact);
    }
    // In bare Auto mode, guard against accidental substring matches from short/common words
    // like "ui" matching "fix-ui-layout" or "a" matching "Master".
    if needle_lower.is_ascii() {
        if needle_lower.len() < 3 {
            return false;
        }
        if needle_lower.contains(' ') {
            return cand_lower.contains(&needle_lower);
        }
        if cand_lower.starts_with(&needle_lower) {
            return true;
        }
        return cand_lower
            .split(|c: char| !c.is_alphanumeric())
            .filter(|t| !t.is_empty())
            .any(|tok| tok.starts_with(&needle_lower));
    }
    if needle_lower.chars().count() < 2 {
        return false;
    }
    cand_lower.contains(&needle_lower)
}

fn resolve_bot_choice(bots: &[CachedBotItem], selector: &str) -> Result<CachedBotItem, String> {
    resolve_bot_choice_with_mode(bots, selector, false)
}

fn resolve_bot_choice_with_mode(
    bots: &[CachedBotItem],
    selector: &str,
    strict_auto: bool,
) -> Result<CachedBotItem, String> {
    match resolve_bot_choice_detailed(bots, selector, strict_auto) {
        ResolveOutcome::Matched(b) => Ok(b),
        ResolveOutcome::Ambiguous(msg) | ResolveOutcome::NotFound(msg) => Err(msg),
    }
}

fn resolve_bot_choice_detailed(
    bots: &[CachedBotItem],
    selector: &str,
    strict_auto: bool,
) -> ResolveOutcome<CachedBotItem> {
    if let Some(index) = parse_explicit_index(selector) {
        return index
            .select(bots, " Bot", selector)
            .map_or_else(ResolveOutcome::NotFound, ResolveOutcome::Matched);
    }
    if bots.is_empty() {
        return ResolveOutcome::NotFound("当前没有可用的 Bot。".to_string());
    }
    if let Some(id) = selector.strip_prefix("bot_id:") {
        return match bots.iter().find(|b| b.id == id) {
            Some(bot) => ResolveOutcome::Matched(bot.clone()),
            None => ResolveOutcome::NotFound("未找到对应的 Bot，请发送 `/bots` 刷新。".into()),
        };
    }
    if let Some(bot) = bots.iter().find(|b| b.id == selector) {
        return ResolveOutcome::Matched(bot.clone());
    }
    let compact_lower = strip_spaces_lower(selector);
    let mut candidates: Vec<_> = bots
        .iter()
        .filter(|b| strip_spaces_lower(&b.name) == compact_lower)
        .collect();
    if candidates.is_empty() {
        let allow_id_prefix = !strict_auto || (selector.len() >= 6 && looks_like_uuid(selector));
        candidates.extend(bots.iter().filter(|b| {
            matches_partial_name(&b.name, selector, strict_auto)
                || (allow_id_prefix && b.id.starts_with(selector))
        }));
    }
    match candidates.len() {
        1 => ResolveOutcome::Matched(candidates[0].clone()),
        0 => {
            if let Some(alias) = map_zh_role_alias(selector, strict_auto) {
                return resolve_bot_choice_detailed(bots, alias, false);
            }
            let names: Vec<&str> = bots.iter().map(|b| b.name.as_str()).collect();
            ResolveOutcome::NotFound(format!(
                "未找到匹配 `{selector}` 的 Bot。可选：{}",
                names.join("、")
            ))
        }
        _ => bot_ambiguity(bots, &candidates),
    }
}

fn bot_ambiguity(
    bots: &[CachedBotItem],
    candidates: &[&CachedBotItem],
) -> ResolveOutcome<CachedBotItem> {
    let mut name_counts = HashMap::new();
    let mut ids = HashSet::new();
    for bot in bots {
        *name_counts.entry(strip_spaces_lower(&bot.name)).or_insert(0) += 1;
        ids.insert(bot.id.as_str());
    }
    let mut reply = String::from("匹配到多个 Bot，请发送以下任一指令：");
    for bot in candidates {
        let name = bot.name.split_whitespace().collect::<Vec<_>>().join(" ");
        if name.is_empty()
            || name.contains('`')
            || name.starts_with("bot_id:")
            || parse_explicit_index(&name).is_some()
            || name_counts.get(&strip_spaces_lower(&name)) != Some(&1)
            || (name != bot.id && ids.contains(name.as_str()))
        {
            reply.push_str(&format!("\n- {name}：`/bot bot_id:{}`", bot.id));
        } else {
            reply.push_str(&format!("\n- `/bot {name}`"));
        }
    }
    ResolveOutcome::Ambiguous(reply)
}

fn resolve_session_choice(
    sessions: &[CachedSessionItem],
    selector: &str,
) -> Result<CachedSessionItem, String> {
    resolve_session_choice_with_mode(sessions, selector, false)
}

fn resolve_session_choice_with_mode(
    sessions: &[CachedSessionItem],
    selector: &str,
    strict_auto: bool,
) -> Result<CachedSessionItem, String> {
    match resolve_session_choice_detailed(sessions, selector, strict_auto) {
        ResolveOutcome::Matched(s) => Ok(s),
        ResolveOutcome::Ambiguous(msg) | ResolveOutcome::NotFound(msg) => Err(msg),
    }
}

fn resolve_session_choice_detailed(
    sessions: &[CachedSessionItem],
    selector: &str,
    strict_auto: bool,
) -> ResolveOutcome<CachedSessionItem> {
    if let Some(index) = parse_explicit_index(selector) {
        return index
            .select(sessions, "会话", selector)
            .map_or_else(ResolveOutcome::NotFound, ResolveOutcome::Matched);
    }
    if sessions.is_empty() {
        return ResolveOutcome::NotFound(
            "当前没有可切换的 chat 会话，请先 `/sessions` 刷新或 `/new <项目>` 新建。".to_string(),
        );
    }
    let bare = strip_orca_session_prefix(selector);
    if let Some(exact) = sessions
        .iter()
        .find(|s| s.orca_session_id.eq_ignore_ascii_case(bare))
    {
        return ResolveOutcome::Matched(exact.clone());
    }
    let compact_lower = strip_spaces_lower(bare);
    let mut candidates: Vec<_> = sessions
        .iter()
        .filter(|s| strip_spaces_lower(&s.label) == compact_lower)
        .collect();
    if candidates.is_empty() {
        let lower = normalize_whitespace_lower(bare);
        let allow_id_prefix = !strict_auto || (bare.len() >= 6 && looks_like_uuid(bare));
        candidates.extend(sessions.iter().filter(|s| {
            (allow_id_prefix && s.orca_session_id.to_lowercase().starts_with(&lower))
                || matches_partial_name(&s.label, bare, strict_auto)
        }));
    }
    match candidates.len() {
        1 => ResolveOutcome::Matched(candidates[0].clone()),
        0 => ResolveOutcome::NotFound(format!(
            "未找到匹配 `{selector}` 的可对话会话；请先发送 `/sessions` 查看编号。"
        )),
        _ => {
            let commands: Vec<String> = candidates
                .iter()
                .map(|s| format!("- {}：`/use orca_session_id:{}`", s.label, s.orca_session_id))
                .collect();
            ResolveOutcome::Ambiguous(format!(
                "匹配到多个会话，请发送以下任一指令：\n{}",
                commands.join("\n")
            ))
        }
    }
}

fn resolve_worktree_choice(
    worktrees: &[CachedWorktreeItem],
    selector: &str,
) -> Result<CachedWorktreeItem, String> {
    if let Some(index) = parse_list_number(selector) {
        return index.select(worktrees, "工作区", selector);
    }
    if worktrees.is_empty() {
        return Err("当前 Orca 中没有活跃工作区，请先在 Orca 中打开一个项目。".to_string());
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
    "**Orca Hub 指令速查（零 token · 支持自然语言）**\n\
     - `/projects`（`/p`）或说「有哪些项目」：查看 Orca 项目与活跃工作区\n\
     - `/sessions [关键词]`（`/s`）或说「有哪些会话」：查看可对话的 Orca 会话列表\n\
     - `/bots`（`/b`）或说「有哪些 bot」：查看所有 Orca Bot\n\
     - `/use <编号|session_id>` 或说「切到第 5 个会话 / 进入 Inkflit」：切换会话并预览上下文\n\
     - `/bot <名称|编号>` 或说「切到 PM / 找 Engineer 聊」：直连 Orca Bot（支持「切到 PM，帮我看下进度」一句切换并发问）\n\
     - `/new <项目编号|名> [codex|claude]` 或说「在 namo 新建会话」：新建 chat 会话并进入\n\
     - `/history [条数]`（`/h`）或说「看看最近记录」：查看当前会话最近记录\n\
     - `/status` 或说「当前绑定目标是谁」：查看当前模式、Orca 状态与绑定目标\n\
     - `/mode [native|orca [Bot名]|orca-hub]` 或说「切回原生模式 / 切到 orca 模式」：实时切换模式\n\n\
     **路由与模式说明：**\n\
     - Bot 与会话切换仅在 `orca-hub` 模式下按当前聊天独立生效；绑定后直接发普通消息即通过 CardKit 卡片实时对话（与 `Orca.app` 双向同步）。\n\
     - 无参 `/mode orca`（或说「切到 orca 模式」）会自动继承当前聊天已绑定的 Hub Bot，接管整个应用。显式 Bot 名优先。切换模式仅限已配对机主或明确授权用户。\n\
     - `orca` 直连模式下不支持换绑 Bot，但聊天文本会送达已绑定的 Agent，它可能据此执行操作。请先发 `/mode orca-hub`，确认进入 Hub 后再发 `/bot`。直连时 `/mode` 可能先收到模型回复、再收到一次 Namo 回执。\n\
     - 聊天文本不代表机主授权。Agent 会话中一律拒绝 `init`、`mode <目标>`（含 `--bot`）和 `env set|unset`，请机主在自己的终端运行。\n\
     - 仅 `up` 和 `service install|uninstall|restart` 可在机主通过 Home Chat 批准后传入 `--owner-approved '<非敏感原因>'` 执行。放行和拒绝都会记入日志及 `namo.db`。"
        .to_string()
}

/// Parses natural-language Orca Hub requests (mode switching, listing projects/sessions/bots,
/// switching targets, switch-and-ask, history, new session, status).
/// Designed with strict structural bounds so normal conversational messages never false-trigger.
fn parse_nl_hub_intent(raw: &str) -> Option<HubNlIntent> {
    let trimmed = strip_leading_feishu_mentions(raw.trim());
    if trimmed.is_empty() || trimmed.starts_with('/') {
        return None;
    }

    // 1. Mode switching has highest priority (strict single-line & short).
    if let Some(mode_cmd) = parse_nl_mode_command(trimmed) {
        return Some(HubNlIntent::Mode(mode_cmd));
    }

    // 2. Check current-target queries BEFORE switch verbs so phrases starting with "绑定"/"连接"
    //    (e.g. "绑定目标是谁", "绑定目标", "连接角色是谁") are never mis-parsed as bare switch verbs.
    let is_short_single_line = !trimmed.contains('\n')
        && trimmed.chars().count() <= 42
        && !trimmed.contains("http://")
        && !trimmed.contains("https://")
        && !trimmed.contains('`');
    let single_line_cleaned = if is_short_single_line {
        let c = strip_nl_wrappers(trimmed);
        if !c.is_empty() && !c.contains(['，', ',', '。', '；', ';', '？', '?', '！', '!']) {
            Some(c)
        } else {
            None
        }
    } else {
        None
    };
    if let Some(cleaned) = single_line_cleaned.as_deref() {
        let compact = cleaned.to_ascii_lowercase().replace([' ', '\t'], "");
        if parse_nl_current_target_query(trimmed, &compact) {
            return Some(HubNlIntent::CurrentTarget);
        }
    }

    // 3. Check switch-and-ask compound form (e.g. "切到 PM，问下进度" / "绑定目标换成 master")
    if let Some(switch_intent) = parse_nl_switch_intent(trimmed) {
        return Some(switch_intent);
    }

    // 4. Remaining commands must be short single-line utterances without URLs or code ticks.
    let cleaned = single_line_cleaned?;
    let compact = cleaned.to_ascii_lowercase().replace([' ', '\t'], "");

    // 4-6. Listing Projects / Bots / Sessions
    if let Some(list_intent) = parse_nl_list_query(&compact) {
        return Some(list_intent);
    }

    // 7. History
    if let Some(limit) = parse_nl_history_query(&cleaned, &compact) {
        return Some(HubNlIntent::History { limit });
    }

    // 8. Full runtime status (CurrentTarget was already checked before switch verbs above)
    if matches!(
        compact.as_str(),
        "状态"
            | "当前状态"
            | "查看状态"
            | "查看当前状态"
            | "看下状态"
            | "看下当前状态"
            | "看看状态"
            | "看看当前状态"
            | "现在什么状态"
            | "现在是什么状态"
            | "当前什么状态"
            | "当前是什么状态"
            | "目前什么状态"
            | "目前是什么状态"
            | "什么状态"
            | "运行状态"
            | "当前运行状态"
            | "查看运行状态"
            | "看下运行状态"
            | "看看运行状态"
            | "hub状态"
            | "查看hub状态"
            | "看下hub状态"
            | "orca状态"
            | "查看orca状态"
            | "看下orca状态"
            | "orca-hub状态"
            | "orcahub状态"
            | "查看orca-hub状态"
            | "查看orcahub状态"
            | "status"
            | "hubstatus"
            | "orcastatus"
            | "orcahubstatus"
            | "showstatus"
            | "checkstatus"
    ) {
        return Some(HubNlIntent::Status);
    }

    // 9. New session in a project/worktree
    if let Some((selector, agent)) = parse_nl_new_session_query(&cleaned) {
        return Some(HubNlIntent::NewSession { selector, agent });
    }

    // 10. Filtered sessions query (e.g. "查看 Inkflit 的会话" / "Inkflit 会话")
    if let Some(filter) = parse_filtered_sessions_query(&cleaned) {
        return Some(HubNlIntent::ListSessions {
            filter: Some(filter),
        });
    }

    None
}

fn parse_nl_list_query(compact: &str) -> Option<HubNlIntent> {
    if matches!(
        compact,
        "listprojects" | "showprojects" | "whatprojects" | "项目列表" | "项目有哪些"
    ) {
        return Some(HubNlIntent::ListProjects);
    }
    if matches!(
        compact,
        "listbots"
            | "showbots"
            | "whatbots"
            | "bot列表"
            | "bots列表"
            | "bot有哪些"
            | "机器人列表"
            | "机器人有哪些"
    ) {
        return Some(HubNlIntent::ListBots);
    }
    if matches!(
        compact,
        "listsessions"
            | "showsessions"
            | "whatsessions"
            | "会话列表"
            | "会话有哪些"
            | "对话列表"
            | "对话有哪些"
            | "session列表"
            | "sessions列表"
    ) {
        return Some(HubNlIntent::ListSessions { filter: None });
    }

    // Structured Chinese list query: (查看|看看|看下|列出|显示|查一下|查下|有哪些|都有哪些|有什么|都有什么)
    // + optional (全部|所有|可用|活跃|当前)(的)? + noun + optional (列表|有哪些)
    let mut s = strip_any_prefix_ci(
        compact,
        &[
            "看看都有哪些",
            "看下都有哪些",
            "看看有哪些",
            "看下有哪些",
            "查看都有哪些",
            "查看有哪些",
            "查一下都有哪些",
            "查一下有哪些",
            "查下有哪些",
            "都有哪些",
            "有哪些",
            "都有什么",
            "有什么",
            "查一下",
            "查下",
            "查看",
            "看看",
            "看下",
            "列出",
            "显示",
        ],
    )?;

    if let Some(rest) = strip_any_prefix_ci(
        s,
        &[
            "全部的", "所有的", "可用的", "活跃的", "当前的", "全部", "所有", "可用", "活跃",
            "当前",
        ],
    ) {
        s = rest;
    }

    match s {
        "项目" | "项目列表" | "项目有哪些" | "projects" | "project" => {
            Some(HubNlIntent::ListProjects)
        }
        "bot" | "bots" | "bot列表" | "bots列表" | "bot有哪些" | "机器人" | "机器人列表"
        | "机器人有哪些" => Some(HubNlIntent::ListBots),
        "会话" | "会话列表" | "会话有哪些" | "对话" | "对话列表" | "对话有哪些" | "session"
        | "sessions" | "session列表" | "sessions列表" => {
            Some(HubNlIntent::ListSessions { filter: None })
        }
        _ => None,
    }
}

/// Strips polite prefixes and trailing punctuation/particles while preserving temporal
/// qualifiers like "现在" so "现在是谁" is distinguished from bare "是谁" / "你是谁".
fn compact_preserving_temporal(raw: &str) -> String {
    let mut s = raw.trim().to_string();
    const LEADING: &[&str] = &[
        "请帮我",
        "麻烦帮我",
        "请问一下",
        "请问下",
        "请问",
        "麻烦问一下",
        "麻烦问下",
        "想问一下",
        "想问下",
        "帮我",
        "请给我",
        "给我",
        "麻烦",
        "请",
        "我想",
        "我要",
        "please ",
        "can you ",
        "could you ",
    ];
    const TRAILING: &[&str] = &[
        "。", ".", "！", "!", "？", "?", "吧", "呢", "呀", "啊", "哦", "哈", "吗", "一下",
        " please",
    ];
    loop {
        let before = s.clone();
        for p in LEADING {
            if let Some(rest) = strip_prefix_ci(&s, p) {
                s = rest.trim_start().to_string();
                break;
            }
        }
        for suf in TRAILING {
            if let Some(rest) = strip_suffix_ci(&s, suf) {
                s = rest.trim_end().to_string();
                break;
            }
        }
        if s == before {
            break;
        }
    }
    s.to_ascii_lowercase().replace([' ', '\t'], "")
}

/// Matches unambiguous queries asking which Orca Bot / session is currently bound.
/// Never intercepts greetings or identity questions directed at the bound Bot itself
/// (such as "你是谁", "你好, 你是谁", "请问你是谁", "who are you").
fn parse_nl_current_target_query(raw_trimmed: &str, compact: &str) -> bool {
    let raw_compact = compact_preserving_temporal(raw_trimmed);

    // Explicit ban on identity questions aimed at the bound Bot itself.
    if matches!(
        raw_compact.as_str(),
        "你是谁" | "问你是谁" | "请问你是谁" | "whoareyou" | "whatisyourname" | "whatsyourname"
    ) {
        return false;
    }

    // 1. Direct whitelist (English & short idiomatic Chinese where temporal word matters).
    if matches!(
        raw_compact.as_str(),
        "现在是谁"
            | "当前是谁"
            | "目前是谁"
            | "当前绑定"
            | "orca现在是谁"
            | "orca当前是谁"
            | "whoamitalkingto"
            | "whoamichattingwith"
            | "whoamiconnectedto"
            | "whoamiboundto"
            | "whoisthis"
            | "whoisbound"
            | "whoisconnected"
            | "whoisactive"
            | "whoisreplying"
            | "currenttarget"
            | "currentbot"
            | "currentsession"
            | "currentrole"
            | "activetarget"
            | "activebot"
            | "activesession"
            | "boundtarget"
            | "boundbot"
            | "boundsession"
            | "whatisthecurrenttarget"
            | "whatisthecurrentbot"
            | "whatisthecurrentsession"
            | "whichbot"
            | "whichsession"
            | "whichtarget"
            | "whichbotamitalkingto"
            | "whichsessionamiin"
    ) || matches!(
        compact,
        "whoamitalkingto"
            | "whoamichattingwith"
            | "whoamiconnectedto"
            | "whoamiboundto"
            | "whoisthis"
            | "currentsession"
            | "currenttarget"
            | "currentbot"
    ) {
        return true;
    }

    // 2. Structured Chinese query matching on `raw_compact` (keeps "现在"/"当前"/"目前").
    let mut s = raw_compact.as_str();
    let mut has_qualifier = false;
    let mut has_hub_prefix = false;

    if let Some(rest) = strip_any_prefix_ci(s, &["查看", "看看", "看下", "查一下", "查下", "问下", "问一下"]) {
        s = rest;
        has_qualifier = true;
    }
    if let Some(rest) = strip_any_prefix_ci(s, &["orca-hub的", "orca-hub", "orcahub的", "orcahub", "orca的", "orca", "hub的", "hub"]) {
        s = rest;
        has_qualifier = true;
        has_hub_prefix = true;
    }
    if let Some(rest) = strip_any_prefix_ci(s, &["现在的", "当前的", "目前的", "现在", "当前", "目前"]) {
        s = rest;
        has_qualifier = true;
    }
    if s.is_empty() {
        return false;
    }
    if (has_qualifier && matches!(s, "绑定" | "绑定状态"))
        || (has_hub_prefix && matches!(s, "连接" | "连接状态"))
    {
        return true;
    }

    // Pattern A: "(我)?(正)?(在)?(和|跟)谁(在)?(聊|聊天|对话|说话)"
    {
        let mut chat_s = s;
        if let Some(r) = chat_s.strip_prefix('我') {
            chat_s = r;
        }
        if let Some(r) = strip_any_prefix_ci(chat_s, &["正在", "正", "在"]) {
            chat_s = r;
        }
        if matches!(
            chat_s,
            "和谁聊"
                | "跟谁聊"
                | "和谁在聊"
                | "跟谁在聊"
                | "和谁聊天"
                | "跟谁聊天"
                | "和谁在聊天"
                | "跟谁在聊天"
                | "和谁对话"
                | "跟谁对话"
                | "和谁说话"
                | "跟谁说话"
        ) {
            return true;
        }
    }

    // Pattern B: "(是)?谁在(回复|回答|对话|聊天|接管)"
    if matches!(
        s,
        "是谁在回复"
            | "谁在回复"
            | "是谁在回答"
            | "谁在回答"
            | "是谁在对话"
            | "谁在对话"
            | "是谁在聊天"
            | "谁在聊天"
            | "是谁在接管"
            | "谁在接管"
    ) {
        return true;
    }

    // Pattern C: "(绑定|连接|连着|连|用的|用)(的)?(是谁|谁|是哪个|哪个|是哪一个|哪个bot|哪个机器人|哪个会话|哪个session)"
    if let Some(rest) = strip_any_prefix_ci(
        s,
        &[
            "绑定的", "连接的", "连着的", "连的", "绑定", "连接", "连着", "连",
        ],
    ) && matches!(
        rest,
        "是谁"
            | "谁"
            | "是哪个"
            | "哪个"
            | "是哪一个"
            | "哪一个"
            | "是哪个bot"
            | "哪个bot"
            | "是哪个机器人"
            | "哪个机器人"
            | "是哪个会话"
            | "哪个会话"
            | "是哪个session"
            | "哪个session"
            | "是哪个角色"
            | "哪个角色"
    ) {
        return true;
    }
    if let Some(rest) = strip_any_prefix_ci(s, &["用的", "使用", "用"])
        && matches!(
            rest,
            "是哪个bot"
                | "哪个bot"
                | "是哪个机器人"
                | "哪个机器人"
                | "是哪个会话"
                | "哪个会话"
                | "是哪个session"
                | "哪个session"
                | "是哪个角色"
                | "哪个角色"
        )
    {
        return true;
    }

    // Pattern D: "(在|是)?哪个(会话|session|bot|机器人|角色|目标)"
    if let Some(rest) = strip_any_prefix_ci(s, &["在哪个", "是哪个", "哪个", "在什么", "是什么"])
        && matches!(rest, "会话" | "session" | "bot" | "机器人" | "角色" | "目标")
    {
        return true;
    }

    // Pattern E: "(绑定|连接|对话|聊天|默认)?(的)?(目标|角色|bot|机器人|会话|session|对话)(是谁|是哪个|哪个|是什么)?"
    let mut body = s;
    let mut has_binding_prefix = false;
    if let Some(rest) = strip_any_prefix_ci(body, &["绑定的", "连接的", "绑定", "连接"]) {
        body = rest;
        has_qualifier = true;
        has_binding_prefix = true;
    } else if let Some(rest) =
        strip_any_prefix_ci(body, &["对话的", "聊天的", "默认的", "对话", "聊天", "默认"])
    {
        body = rest;
        has_qualifier = true;
    }
    let mut has_question_suffix = false;
    let mut is_what_question = false;
    for q_suf in ["是谁", "是哪个", "是哪一个", "哪个", "是什么"] {
        if let Some(before) = body.strip_suffix(q_suf) {
            body = before;
            has_question_suffix = true;
            is_what_question = q_suf == "是什么";
            break;
        }
    }
    if is_what_question && !has_binding_prefix && !has_hub_prefix {
        return false;
    }
    if matches!(
        body,
        "目标" | "角色" | "bot" | "机器人" | "会话" | "session"
    ) && (has_qualifier || has_question_suffix)
    {
        return true;
    }
    // Special case: "当前对话是谁" / "现在对话是谁" (body became "" after stripping "对话" + "是谁")
    if body.is_empty() && has_qualifier && has_question_suffix && s.starts_with("对话") {
        return true;
    }

    false
}

fn parse_filtered_sessions_query(cleaned: &str) -> Option<String> {
    let stripped_verb = strip_any_prefix_ci(
        cleaned,
        &["查看", "看看", "看下", "查一下", "查下", "列出", "搜一下", "搜索"],
    );
    let body = stripped_verb.unwrap_or(cleaned).trim();
    let suffixes: &[&str] = &[
        "有哪些会话",
        "的会话",
        "会话",
        "有哪些session",
        "的session",
        "sessions",
        "session",
    ];
    for suffix in suffixes {
        if let Some(before) = strip_suffix_ci(body, suffix) {
            let kw = before.trim().trim_end_matches('的').trim();
            let kw_lower = kw.to_ascii_lowercase();
            let starts_with_verb = [
                "新建", "创建", "关闭", "关掉", "删除", "删掉", "移除", "清理", "清空", "结束",
                "退出", "重置", "恢复", "保存", "导出", "开", "切", "换", "改", "查", "看", "列",
                "有",
            ]
            .iter()
            .any(|v| kw.starts_with(v));
            if !kw.is_empty()
                && !starts_with_verb
                && kw.chars().count() <= 24
                && !kw.contains(char::is_whitespace)
                && !matches!(
                    kw_lower.as_str(),
                    "所有"
                        | "全部"
                        | "当前"
                        | "最近"
                        | "活跃"
                        | "可对话"
                        | "可用"
                        | "一下"
                        | "一下所有"
                        | "哪个"
                        | "在哪个"
                        | "是哪个"
                        | "什么"
                        | "这个"
                        | "那个"
                        | "历史"
                        | "我的"
                        | "默认"
                        | "绑定"
                        | "连接"
                )
            {
                return Some(kw.to_string());
            }
        }
    }
    None
}

fn parse_nl_history_query(cleaned: &str, compact: &str) -> Option<usize> {
    if matches!(
        compact,
        "历史"
            | "history"
            | "查看历史"
            | "看看历史"
            | "看下历史"
            | "历史记录"
            | "查看历史记录"
            | "看看历史记录"
            | "看下历史记录"
            | "查看聊天记录"
            | "看看聊天记录"
            | "看下聊天记录"
            | "查看最近记录"
            | "看看最近记录"
            | "看下最近记录"
            | "最近记录"
            | "最近聊了什么"
            | "最近聊了啥"
            | "之前聊了什么"
            | "之前聊了啥"
            | "上次聊了什么"
            | "上次聊了啥"
            | "刚刚聊了什么"
            | "刚刚聊了啥"
            | "刚才聊了什么"
            | "刚才聊了啥"
            | "showhistory"
            | "recenthistory"
    ) {
        return Some(8);
    }
    // e.g. "看最近 5 条记录" / "查看最近十条" / "查看最近 10 条对话记录"
    let rest = strip_any_prefix_ci(
        cleaned,
        &["查看最近", "看看最近", "看下最近", "看最近", "最近"],
    )?;
    let rest = rest.trim();
    for unit in [
        "条对话记录",
        "条聊天记录",
        "条历史记录",
        "条记录",
        "条历史",
        "条消息",
        "条对话",
        "条",
    ] {
        if let Some(num_part) = rest.strip_suffix(unit)
            && let Some(n) = parse_zh_or_ascii_index(num_part.trim())
        {
            return Some(n.clamp(1, 30));
        }
    }
    None
}

fn parse_nl_new_session_query(cleaned: &str) -> Option<(String, Option<String>)> {
    const NEW_VERBS_TAIL: &[&str] = &[
        "新建一个会话",
        "新建个会话",
        "新建会话",
        "新建一个对话",
        "新建个对话",
        "新建对话",
        "新建chat",
        "开一个新会话",
        "开个新会话",
        "开新会话",
        "开一个会话",
        "开个会话",
        "开会话",
        "开一个新对话",
        "开个新对话",
        "开新对话",
        "开一个对话",
        "开个对话",
        "创建一个会话",
        "创建会话",
        "创建对话",
    ];
    const KNOWN_AGENTS: &[&str] = &["codex", "claude", "gemini", "opencode"];

    // Pattern A: "(在|给) <project> [用 <agent>] (新建|开|创建)..."
    // Also supports "(在|给) <project> (新建|创建|开个) <agent> (会话|对话|chat)"
    if let Some(after_in) = strip_any_prefix_ci(cleaned, &["在", "给"]) {
        let body = after_in.trim();
        for verb in NEW_VERBS_TAIL {
            if let Some(before) = strip_suffix_ci(body, verb) {
                return extract_project_and_agent(before.trim());
            }
        }
        for mid_verb in ["新建一个", "新建个", "新建", "创建一个", "创建", "开个新", "开新", "开个"] {
            if let Some((proj_part, right)) = body.split_once(mid_verb) {
                let right_trimmed = right.trim();
                for suffix in ["的会话", "会话", "的对话", "对话", "chat"] {
                    if let Some(ag_raw) = strip_suffix_ci(right_trimmed, suffix) {
                        let ag = ag_raw.trim().trim_end_matches('的').trim().to_ascii_lowercase();
                        if KNOWN_AGENTS.contains(&ag.as_str())
                            && let Some((proj, None)) = extract_project_and_agent(proj_part.trim())
                        {
                            return Some((proj, Some(ag)));
                        }
                    }
                }
            }
        }
    }

    // Pattern B: "(新建|创建|开个) <project> (的)?(会话|对话)"
    if let Some(after_new) =
        strip_any_prefix_ci(cleaned, &["新建一个", "新建个", "新建", "创建", "开个新", "开新", "开个"])
    {
        for suffix in ["的会话", "会话", "的对话", "对话"] {
            if let Some(before) = strip_suffix_ci(after_new.trim(), suffix) {
                return extract_project_and_agent(before.trim());
            }
        }
    }

    // Pattern C: "<project> 新建会话" / "<project> 开新会话"
    let starts_with_question = ["如何", "怎么", "为什么", "能不能", "可以", "是否"]
        .iter()
        .any(|q| cleaned.starts_with(q));
    if !starts_with_question {
        for verb in NEW_VERBS_TAIL {
            if let Some(before) = strip_suffix_ci(cleaned, verb) {
                let b = before.trim();
                if !b.is_empty() {
                    return extract_project_and_agent(b);
                }
            }
        }
    }

    None
}

fn extract_project_and_agent(raw: &str) -> Option<(String, Option<String>)> {
    let trimmed = raw
        .trim()
        .trim_end_matches("里")
        .trim_end_matches("中")
        .trim_end_matches("项目")
        .trim();
    if trimmed.is_empty() {
        return None;
    }
    let known_agents = ["codex", "claude", "gemini", "opencode"];
    // Check "<project> 用 <agent>"
    if let Some((proj, ag)) = trimmed.rsplit_once('用') {
        let ag_clean = ag.trim().to_ascii_lowercase();
        let proj_clean = proj.trim().trim_end_matches("项目").trim();
        if known_agents.contains(&ag_clean.as_str()) && !proj_clean.is_empty() {
            return Some((proj_clean.to_string(), Some(ag_clean)));
        }
    }
    // Check "<project> <agent>"
    let mut words = trimmed.split_whitespace().collect::<Vec<_>>();
    if words.len() == 2 {
        let maybe_agent = words[1].to_ascii_lowercase();
        if known_agents.contains(&maybe_agent.as_str()) {
            let proj = words.remove(0).trim_end_matches("项目");
            if !proj.is_empty() {
                return Some((proj.to_string(), Some(maybe_agent)));
            }
        }
    }
    if !trimmed.contains(char::is_whitespace) && trimmed.chars().count() <= 32 {
        return Some((trimmed.to_string(), None));
    }
    None
}

fn parse_nl_switch_intent(raw: &str) -> Option<HubNlIntent> {
    // Strip leading polite wrappers BEFORE checking separator so "帮我切到 PM，问下进度" works cleanly.
    let mut leading = raw.trim();
    let mut was_polite_en_question = false;
    const LEADING_WRAPPERS: &[&str] = &[
        "请帮我",
        "麻烦帮我",
        "请问一下",
        "请问下",
        "请问",
        "麻烦问一下",
        "麻烦问下",
        "想问一下",
        "想问下",
        "帮我",
        "请给我",
        "给我",
        "麻烦",
        "请",
        "我想",
        "我要",
        "现在",
        "直接",
        "马上",
        "立刻",
        "please ",
        "can you ",
        "could you ",
    ];
    loop {
        let before = leading;
        for p in LEADING_WRAPPERS {
            if let Some(rest) = strip_prefix_ci(leading, p) {
                if matches!(*p, "can you " | "could you ") {
                    was_polite_en_question = true;
                }
                leading = rest.trim_start();
                break;
            }
        }
        if leading == before {
            break;
        }
    }

    // Optionally split into (switch_head, follow_up_prompt) at the first punctuation/newline/conjunction
    // separator when the head is short (<= 44 chars).
    let (head_raw, follow_up) = split_switch_head_and_followup(leading);

    let head_raw_trimmed = head_raw.trim();
    let head_is_question = !was_polite_en_question
        && (head_raw_trimmed.ends_with('?')
            || head_raw_trimmed.ends_with('？')
            || head_raw_trimmed.ends_with('吗'));

    // Clean trailing polite fillers/punctuation off the switch head ONLY — never strip
    // leading "把模式"/"将模式" prefixes so "把模式切到 dark" stays rejected by the "把"/"将" guard.
    let head = strip_switch_head_tail(head_raw_trimmed);
    if head.is_empty()
        || head.chars().count() > 44
        || head.contains('\n')
        || head.contains('`')
        || head.contains("http://")
        || head.contains("https://")
    {
        return None;
    }

    // 1. Conversational Bot-chat phrases:
    //    "找 PM 聊" / "和 Engineer Codex 对话" / "跟 Designer 说话" / "和 PM 说：进度如何"
    //    Plus inline follow-up for "找"/"去找"/"跟" (NOT "和", so "和 PM 聊一下这个方案的优缺点" -> None!):
    //    "找 PM 聊一下进度" / "找 PM 聊聊进度" / "找 PM 说一下进度" / "跟 PM 说下进度"
    //    Note: bare single-char "说" is intentionally excluded from INLINE_CHAT_SEPS so words like
    //    "说明"/"说的"/"说法" are never split mid-word. Only use PreferBot when an explicit Bot
    //    noun ("bot"/"机器人"/"角色"/"身份") was present; otherwise keep Auto.
    for lead in ["去找", "找", "和", "跟"] {
        if let Some(rest) = head.strip_prefix(lead) {
            let rest = rest
                .trim()
                .strip_prefix("一下")
                .or_else(|| rest.trim().strip_prefix('下'))
                .unwrap_or(rest.trim())
                .trim();
            let tails: &[&str] = if follow_up.is_some() {
                &[
                    "聊一下", "聊聊", "聊", "对话", "说话", "沟通", "说一下", "说下", "说",
                ]
            } else {
                &["聊一下", "聊聊", "聊", "对话", "说话", "沟通"]
            };
            for tail in tails {
                if let Some(who_raw) = rest.strip_suffix(tail) {
                    let explicit_bot = has_explicit_bot_noun(who_raw);
                    let who = normalize_target_token(who_raw, &["bot", "机器人", "角色", "身份"]);
                    if is_valid_conversational_target(&who) {
                        return Some(HubNlIntent::SwitchTarget {
                            selector: who,
                            hint: if explicit_bot {
                                SwitchTargetHint::PreferBot
                            } else {
                                SwitchTargetHint::Auto
                            },
                            follow_up,
                        });
                    }
                }
            }
            if follow_up.is_none() && lead != "和" {
                const INLINE_CHAT_SEPS: &[&str] = &["聊一下", "聊聊", "说一下", "说下"];
                for sep in INLINE_CHAT_SEPS {
                    if let Some((who_raw, topic_raw)) = rest.split_once(sep) {
                        let topic = topic_raw.trim();
                        if !topic.is_empty() {
                            let explicit_bot = has_explicit_bot_noun(who_raw);
                            let who =
                                normalize_target_token(who_raw, &["bot", "机器人", "角色", "身份"]);
                            if is_valid_conversational_target(&who)
                                && is_valid_causative_selector(&who)
                            {
                                return Some(HubNlIntent::SwitchTarget {
                                    selector: who,
                                    hint: if explicit_bot {
                                        SwitchTargetHint::PreferBot
                                    } else {
                                        SwitchTargetHint::Auto
                                    },
                                    follow_up: Some(topic.to_string()),
                                });
                            }
                        }
                    }
                }
            }
        }
    }

    // English conversational bot phrases: "talk to PM" / "chat with Engineer Codex"
    if let Some(rest) = strip_any_prefix_ci(&head, &["talk to ", "chat with "]) {
        let who = normalize_target_token(rest, &["bot", "机器人", "角色", "身份"]);
        if is_valid_bare_english_selector(&who) {
            return Some(HubNlIntent::SwitchTarget {
                selector: who,
                hint: SwitchTargetHint::PreferBot,
                follow_up,
            });
        }
    }

    // 2. Chinese topic-prefixed switching:
    //    "(把|将)?(orca)?(当前|目前|现在)?(连接角色|绑定目标|bot|会话|...)(换成|切到|设为|...) <target>"
    //    Crucial anti-FP guard: if the head starts with "把"/"将", the noun before the verb MUST be
    //    a recognized Hub topic noun — e.g. "把数据库换成 postgres" / "把按钮改成蓝色" -> None!
    if head.starts_with(['把', '将']) {
        return parse_zh_topic_prefixed_switch(&head, head_is_question, follow_up);
    }
    if let Some(intent) = parse_zh_topic_prefixed_switch(&head, head_is_question, follow_up.clone())
    {
        return Some(intent);
    }

    // 3. English topic-prefixed switching:
    //    "switch/change/set/bind/connect/route/use/select [the] [current] [orca] (bot|role|session|target) [to] <target>"
    if let Some(intent) = parse_en_topic_prefixed_switch(&head, follow_up.clone()) {
        return Some(intent);
    }

    // 4. Causative / summoning phrases:
    //    "让 <X> 来(回答|处理|接管|聊)?", "让 <X> 处理/回答", "叫 <X> 来...", "换 <X> 来...",
    //    "找 [一下] <X>", "ask <X>", "let <X> answer/handle/take over"
    if !head_is_question
        && let Some(intent) = parse_causative_switch(&head, follow_up.clone())
    {
        return Some(intent);
    }

    // 5. Bare switch verbs: "切到 / 切换到 / 换成 / 改成 / 设为 / 绑定到 / 交给 / switch to / use ..."
    if head_is_question {
        return None;
    }

    let (verb_head, explicit_orca_prefix) =
        if let Some(rest) = strip_any_prefix_ci(&head, &["orca-hub ", "orcahub ", "orca ", "hub "])
        {
            (rest.trim(), true)
        } else {
            (head.as_str(), false)
        };

    const ZH_SWITCH_VERBS: &[&str] = &[
        "切换目标到",
        "切换绑定到",
        "切换到",
        "切换为",
        "切换成",
        "切换至",
        "切换回",
        "切换",
        "切到",
        "切为",
        "切成",
        "切至",
        "切回",
        "切去",
        "换到",
        "换成",
        "换为",
        "换回",
        "换去",
        "改成",
        "改为",
        "改到",
        "改回",
        "设置为",
        "设置成",
        "设为",
        "设成",
        "绑定到",
        "绑定为",
        "绑定成",
        "绑定至",
        "绑到",
        "绑定",
        "转到",
        "转为",
        "进入",
        "进到",
        "连接到",
        "连接至",
        "连接",
        "连到",
        "连至",
        "交给",
        "打开",
        "去",
    ];
    const EN_SWITCH_VERBS: &[&str] = &[
        "switch back to ",
        "switch to ",
        "change to ",
        "bind to ",
        "connect to ",
        "route to ",
        "select ",
        "use ",
    ];

    let (matched_verb, after_raw, is_english_verb) =
        if let Some((v, rest)) = strip_any_prefix_ci_with_match(verb_head, ZH_SWITCH_VERBS) {
            (v, rest.trim(), false)
        } else {
            let (v, rest) = strip_any_prefix_ci_with_match(verb_head, EN_SWITCH_VERBS)?;
            (v, rest.trim(), true)
        };

    let after_verb = if !is_english_verb {
        after_raw
            .strip_prefix("一下")
            .unwrap_or(after_raw)
            .trim()
    } else {
        after_raw
    };
    if after_verb.is_empty()
        || has_forbidden_target_suffix(after_verb)
        || is_non_target_mode_phrase(after_verb)
    {
        return None;
    }

    // Allow "切到 master 模式" / "切到 PM 模式" once real UI/runtime mode names have been excluded.
    let after_verb = strip_suffix_ci(after_verb, "模式")
        .unwrap_or(after_verb)
        .trim();
    if after_verb.is_empty() {
        return None;
    }

    // Check explicit typed hints: "bot PM" / "机器人 PM" / "PM 角色" / "编号 2 的 bot" / "session 5"
    if let Some((sel, hint)) = parse_typed_target_selector(after_verb) {
        if !is_english_verb || is_valid_bare_english_selector(&sel) {
            return Some(HubNlIntent::SwitchTarget {
                selector: sel,
                hint,
                follow_up,
            });
        }
        return None;
    }

    // "打开 <X>" is ONLY allowed with explicit "会话/session/bot/机器人" (handled above).
    if matched_verb == "打开" {
        return None;
    }

    // Guard bare "去 <X>" tightly so "去掉注释"/"去看看日志"/"去重" never trigger:
    // require ASCII/alphanumeric target (e.g. "去 Master" / "去 Engineer Codex").
    if matched_verb == "去" {
        let first_is_ascii_alnum = after_verb
            .chars()
            .next()
            .map(|c| c.is_ascii_alphanumeric())
            .unwrap_or(false);
        if !first_is_ascii_alnum {
            return None;
        }
    }

    let sel = normalize_numeric_or_name(after_verb);
    if is_mode_keyword(&sel) {
        return None;
    }
    let valid = if is_english_verb {
        is_valid_bare_english_selector(&sel)
    } else {
        is_valid_bare_switch_selector(&sel)
    };
    if valid {
        let is_dedicated_switch_verb = matches!(
            matched_verb,
            "切换目标到" | "切换绑定到" | "切换到" | "切到"
        );
        let hint = if explicit_orca_prefix || (is_dedicated_switch_verb && follow_up.is_none()) {
            SwitchTargetHint::ExplicitAny
        } else {
            SwitchTargetHint::Auto
        };
        return Some(HubNlIntent::SwitchTarget {
            selector: sel,
            hint,
            follow_up,
        });
    }

    None
}

fn parse_zh_topic_prefixed_switch(
    head: &str,
    head_is_question: bool,
    follow_up: Option<String>,
) -> Option<HubNlIntent> {
    let mut s = head.trim();
    if let Some(rest) = s.strip_prefix('把').or_else(|| s.strip_prefix('将')) {
        s = rest.trim_start();
    }

    let mut has_orca_prefix = false;
    if let Some(rest) = strip_any_prefix_ci(s, &["orca-hub", "orcahub", "orca", "hub"]) {
        let trimmed = rest.trim_start();
        let trimmed = trimmed.strip_prefix('的').unwrap_or(trimmed).trim_start();
        if !trimmed.is_empty() {
            s = trimmed;
            has_orca_prefix = true;
        }
    }

    if let Some(rest) = strip_any_prefix_ci(
        s,
        &["现在的", "当前的", "目前的", "现在", "当前", "目前"],
    ) {
        s = rest.trim_start();
    }
    if let Some(rest) = s.strip_prefix('的') {
        s = rest.trim_start();
    }

    const TOPIC_NOUNS: &[(&str, SwitchTargetHint)] = &[
        // Bot-preferring nouns (longest first)
        ("连接的机器人", SwitchTargetHint::PreferBot),
        ("绑定的机器人", SwitchTargetHint::PreferBot),
        ("对话的机器人", SwitchTargetHint::PreferBot),
        ("聊天的机器人", SwitchTargetHint::PreferBot),
        ("默认的机器人", SwitchTargetHint::PreferBot),
        ("连接机器人", SwitchTargetHint::PreferBot),
        ("绑定机器人", SwitchTargetHint::PreferBot),
        ("当前机器人", SwitchTargetHint::PreferBot),
        ("对话机器人", SwitchTargetHint::PreferBot),
        ("默认机器人", SwitchTargetHint::PreferBot),
        ("机器人", SwitchTargetHint::PreferBot),
        ("连接的角色", SwitchTargetHint::PreferBot),
        ("绑定的角色", SwitchTargetHint::PreferBot),
        ("对话的角色", SwitchTargetHint::PreferBot),
        ("聊天的角色", SwitchTargetHint::PreferBot),
        ("默认的角色", SwitchTargetHint::PreferBot),
        ("连接角色", SwitchTargetHint::PreferBot),
        ("绑定角色", SwitchTargetHint::PreferBot),
        ("当前角色", SwitchTargetHint::PreferBot),
        ("对话角色", SwitchTargetHint::PreferBot),
        ("聊天角色", SwitchTargetHint::PreferBot),
        ("默认角色", SwitchTargetHint::PreferBot),
        ("角色", SwitchTargetHint::PreferBot),
        ("连接的bot", SwitchTargetHint::PreferBot),
        ("绑定的bot", SwitchTargetHint::PreferBot),
        ("对话的bot", SwitchTargetHint::PreferBot),
        ("聊天的bot", SwitchTargetHint::PreferBot),
        ("默认的bot", SwitchTargetHint::PreferBot),
        ("连接bot", SwitchTargetHint::PreferBot),
        ("绑定bot", SwitchTargetHint::PreferBot),
        ("当前bot", SwitchTargetHint::PreferBot),
        ("对话bot", SwitchTargetHint::PreferBot),
        ("默认bot", SwitchTargetHint::PreferBot),
        ("bot", SwitchTargetHint::PreferBot),
        // Session-preferring nouns
        ("绑定的会话", SwitchTargetHint::PreferSession),
        ("连接的会话", SwitchTargetHint::PreferSession),
        ("对话的会话", SwitchTargetHint::PreferSession),
        ("绑定会话", SwitchTargetHint::PreferSession),
        ("连接会话", SwitchTargetHint::PreferSession),
        ("当前会话", SwitchTargetHint::PreferSession),
        ("对话会话", SwitchTargetHint::PreferSession),
        ("会话", SwitchTargetHint::PreferSession),
        ("绑定的session", SwitchTargetHint::PreferSession),
        ("连接的session", SwitchTargetHint::PreferSession),
        ("绑定session", SwitchTargetHint::PreferSession),
        ("连接session", SwitchTargetHint::PreferSession),
        ("当前session", SwitchTargetHint::PreferSession),
        ("session", SwitchTargetHint::PreferSession),
        // Explicit Hub target nouns (no bot/session preference)
        ("绑定的目标", SwitchTargetHint::ExplicitAny),
        ("连接的目标", SwitchTargetHint::ExplicitAny),
        ("对话的目标", SwitchTargetHint::ExplicitAny),
        ("聊天的目标", SwitchTargetHint::ExplicitAny),
        ("路由的目标", SwitchTargetHint::ExplicitAny),
        ("绑定目标", SwitchTargetHint::ExplicitAny),
        ("连接目标", SwitchTargetHint::ExplicitAny),
        ("对话目标", SwitchTargetHint::ExplicitAny),
        ("聊天目标", SwitchTargetHint::ExplicitAny),
        ("当前目标", SwitchTargetHint::ExplicitAny),
        ("路由目标", SwitchTargetHint::ExplicitAny),
        // Generic nouns ("目标"/"对话" alone stay soft Auto unless prefixed with orca/hub)
        ("目标", SwitchTargetHint::Auto),
        ("对话", SwitchTargetHint::Auto),
    ];

    let mut matched_topic: Option<(&str, SwitchTargetHint)> = None;
    for (noun, hint) in TOPIC_NOUNS {
        if let Some(rest) = strip_prefix_ci(s, noun) {
            // For ASCII nouns like "bot"/"session", ensure next char isn't ASCII alphanumeric
            if noun.is_ascii()
                && rest
                    .chars()
                    .next()
                    .map(|c| c.is_ascii_alphanumeric())
                    .unwrap_or(false)
            {
                continue;
            }
            let effective_hint = if has_orca_prefix && *hint == SwitchTargetHint::Auto {
                SwitchTargetHint::ExplicitAny
            } else {
                *hint
            };
            matched_topic = Some((rest.trim_start(), effective_hint));
            break;
        }
    }

    let (after_topic, mut hint) = matched_topic?;
    if head_is_question && hint == SwitchTargetHint::Auto {
        return None;
    }

    const TOPIC_VERBS: &[&str] = &[
        "切换目标到",
        "切换绑定到",
        "切换到",
        "切换为",
        "切换成",
        "切换至",
        "切换回",
        "切换",
        "切到",
        "切为",
        "切成",
        "切至",
        "切回",
        "切去",
        "换成",
        "换到",
        "换为",
        "换回",
        "换去",
        "换",
        "改成",
        "改为",
        "改到",
        "改回",
        "设置为",
        "设置成",
        "设为",
        "设成",
        "设定为",
        "设定成",
        "绑定到",
        "绑定为",
        "绑定成",
        "绑定至",
        "绑到",
        "绑定",
        "连接到",
        "连接为",
        "连接至",
        "连接",
        "连到",
        "连至",
        "指向",
        "转到",
        "转为",
        "交给",
        "指定为",
        "指定成",
    ];

    let after_verb_raw = strip_any_prefix_ci(after_topic, TOPIC_VERBS)?.trim();
    let after_verb = after_verb_raw
        .strip_prefix("一下")
        .unwrap_or(after_verb_raw)
        .trim();
    if after_verb.is_empty()
        || has_forbidden_target_suffix(after_verb)
        || is_non_target_mode_phrase(after_verb)
    {
        return None;
    }
    let after_verb = strip_suffix_ci(after_verb, "模式")
        .unwrap_or(after_verb)
        .trim();
    if after_verb.is_empty() {
        return None;
    }

    if let Some((sel, typed_hint)) = parse_typed_target_selector(after_verb) {
        if matches!(hint, SwitchTargetHint::Auto | SwitchTargetHint::ExplicitAny) {
            hint = typed_hint;
        }
        return Some(HubNlIntent::SwitchTarget {
            selector: sel,
            hint,
            follow_up,
        });
    }

    let sel = normalize_numeric_or_name(after_verb);
    if is_mode_keyword(&sel) {
        return None;
    }
    let valid = if hint == SwitchTargetHint::Auto {
        is_valid_bare_switch_selector(&sel)
    } else {
        is_valid_switch_selector(&sel)
    };
    if valid {
        return Some(HubNlIntent::SwitchTarget {
            selector: sel,
            hint,
            follow_up,
        });
    }
    None
}

fn parse_en_topic_prefixed_switch(head: &str, follow_up: Option<String>) -> Option<HubNlIntent> {
    const EN_TOPIC_VERBS: &[&str] = &[
        "switch ",
        "change ",
        "set ",
        "bind ",
        "connect ",
        "route ",
        "use ",
        "select ",
    ];
    let rest = strip_any_prefix_ci(head, EN_TOPIC_VERBS)?.trim_start();
    let mut s = rest;
    for modifier in ["the ", "current ", "active ", "orca-hub ", "orcahub ", "orca ", "hub "] {
        if let Some(after) = strip_prefix_ci(s, modifier) {
            s = after.trim_start();
        }
    }

    let (after_noun, hint) = if let Some(r) = strip_any_prefix_ci(s, &["bot ", "role "]) {
        (r.trim_start(), SwitchTargetHint::PreferBot)
    } else if let Some(r) = strip_prefix_ci(s, "session ") {
        (r.trim_start(), SwitchTargetHint::PreferSession)
    } else {
        let r = strip_any_prefix_ci(s, &["target ", "binding "])?;
        (r.trim_start(), SwitchTargetHint::ExplicitAny)
    };

    let target_raw = strip_prefix_ci(after_noun, "to ")
        .unwrap_or(after_noun)
        .trim();
    if target_raw.is_empty() {
        return None;
    }
    let sel = normalize_numeric_or_name(target_raw);
    if is_mode_keyword(&sel) {
        return None;
    }
    if is_valid_bare_english_selector(&sel) {
        return Some(HubNlIntent::SwitchTarget {
            selector: sel,
            hint,
            follow_up,
        });
    }
    None
}

fn parse_causative_switch(head: &str, follow_up: Option<String>) -> Option<HubNlIntent> {
    // 1. Chinese "让/叫/换 <X> 来(回答|处理|接管|接|聊|说话)?" and "让 <X> (回答|回复|处理|接管|接手)"
    for (lead, allow_no_lai) in [("让", true), ("叫", false), ("换", false)] {
        if let Some(rest) = head.strip_prefix(lead) {
            let rest = rest.trim();
            const LAI_TAILS: &[&str] = &[
                "来聊一下",
                "来聊聊",
                "来聊",
                "来回答",
                "来回复",
                "来处理",
                "来接管",
                "来接手",
                "来接",
                "来说话",
                "来沟通",
                "来跟进",
                "来看看",
                "来看下",
                "来看",
                "来",
            ];
            let mut who_opt = None;
            for tail in LAI_TAILS {
                if let Some(before) = rest.strip_suffix(tail) {
                    who_opt = Some(before.trim());
                    break;
                }
            }
            if who_opt.is_none() && allow_no_lai {
                for tail in ["回答", "回复", "处理", "接管", "接手"] {
                    if let Some(before) = rest.strip_suffix(tail) {
                        who_opt = Some(before.trim());
                        break;
                    }
                }
            }
            if let Some(who_raw) = who_opt
                && !who_raw.is_empty()
            {
                if let Some((sel, hint)) = parse_typed_target_selector(who_raw) {
                    return Some(HubNlIntent::SwitchTarget {
                        selector: sel,
                        hint,
                        follow_up,
                    });
                }
                let sel = normalize_numeric_or_name(who_raw);
                if is_valid_causative_selector(&sel) {
                    return Some(HubNlIntent::SwitchTarget {
                        selector: sel,
                        hint: SwitchTargetHint::Auto,
                        follow_up,
                    });
                }
            }
        }
    }

    // 2. Chinese bare "找 [一下] <X>" / "去找 [一下] <X>" (without trailing "聊"):
    //    Use AutoBotOnly so it only matches Bots (never project session substrings) and passes
    //    through cleanly on miss when an active target is bound.
    for lead in ["去找", "找"] {
        if let Some(rest) = head.strip_prefix(lead) {
            let rest = rest.trim();
            let rest = rest
                .strip_prefix("一下")
                .or_else(|| rest.strip_prefix('下'))
                .unwrap_or(rest)
                .trim();
            if !rest.is_empty() {
                if let Some((sel, hint)) = parse_typed_target_selector(rest) {
                    return Some(HubNlIntent::SwitchTarget {
                        selector: sel,
                        hint,
                        follow_up,
                    });
                }
                let sel = normalize_numeric_or_name(rest);
                if is_valid_find_selector(&sel) {
                    return Some(HubNlIntent::SwitchTarget {
                        selector: sel,
                        hint: SwitchTargetHint::AutoBotOnly,
                        follow_up,
                    });
                }
            }
        }
    }

    // 3. English "ask <X>"
    if let Some(rest) = strip_prefix_ci(head, "ask ") {
        let rest = rest.trim();
        if !rest.is_empty() {
            if let Some((sel, hint)) = parse_typed_target_selector(rest)
                && is_valid_bare_english_selector(&sel)
            {
                return Some(HubNlIntent::SwitchTarget {
                    selector: sel,
                    hint,
                    follow_up,
                });
            }
            let sel = normalize_numeric_or_name(rest);
            if is_valid_bare_english_selector(&sel) {
                return Some(HubNlIntent::SwitchTarget {
                    selector: sel,
                    hint: SwitchTargetHint::Auto,
                    follow_up,
                });
            }
        }
    }

    // 4. English "let <X> answer/reply/handle/take over/talk/chat"
    if let Some(rest) = strip_prefix_ci(head, "let ") {
        let rest = rest.trim();
        const LET_TAILS: &[&str] = &[
            " take over",
            " handle this",
            " handle it",
            " answer",
            " reply",
            " respond",
            " handle",
            " talk",
            " chat",
        ];
        for tail in LET_TAILS {
            if let Some(before) = strip_suffix_ci(rest, tail) {
                let who_raw = before.trim();
                if let Some((sel, hint)) = parse_typed_target_selector(who_raw)
                    && is_valid_bare_english_selector(&sel)
                {
                    return Some(HubNlIntent::SwitchTarget {
                        selector: sel,
                        hint,
                        follow_up,
                    });
                }
                let sel = normalize_numeric_or_name(who_raw);
                if is_valid_bare_english_selector(&sel) {
                    return Some(HubNlIntent::SwitchTarget {
                        selector: sel,
                        hint: SwitchTargetHint::Auto,
                        follow_up,
                    });
                }
            }
        }
    }

    None
}

fn split_switch_head_and_followup(text: &str) -> (&str, Option<String>) {
    let mut best_split: Option<(usize, usize)> = None;
    for sep in [
        "，", "：", "；", "。", ",", ":", ";", "\n", " - ", " — ", "然后", "顺便", "并且",
    ] {
        for (pos, _) in text.match_indices(sep) {
            if sep == ":" {
                // Never split URL schemes (http://, https://), host:port (localhost:5432),
                // or Orca session prefixes (orca_session_id:xxx, chat:xxx).
                let after = &text[pos + 1..];
                if after.starts_with("//")
                    || after.chars().next().is_some_and(|c| c.is_ascii_digit())
                {
                    continue;
                }
                let before = &text[..pos];
                if before.ends_with("orca_session_id") || before.ends_with("chat") {
                    continue;
                }
            }
            if sep == "。" && text[pos + sep.len()..].trim().is_empty() {
                continue;
            }
            let head_chars = text[..pos].chars().count();
            if (2..=44).contains(&head_chars)
                && best_split.map(|(p, _)| pos < p).unwrap_or(true)
            {
                best_split = Some((pos, sep.len()));
            }
        }
    }
    if let Some((pos, sep_len)) = best_split {
        let head = text[..pos].trim();
        let tail = text[pos + sep_len..].trim();
        if !tail.is_empty() {
            return (head, Some(tail.to_string()));
        }
        return (head, None);
    }

    // Inline Chinese switch-and-ask without punctuation, strictly gated on explicit switch prefix:
    // e.g. "切到 PM 问下进度" / "切到 PM 并问下进度" / "切到 PM 再看下 PR"
    const EXPLICIT_ZH_SWITCH_HEADS: &[&str] = &[
        "切换目标到",
        "切换绑定到",
        "切换到",
        "切到",
        "切换至",
        "切至",
        "切换回",
        "切回",
        "换到",
        "换回",
        "转到",
        "进入",
        "绑定到",
        "绑到",
        "连接到",
        "连到",
    ];
    if strip_any_prefix_ci(text, EXPLICIT_ZH_SWITCH_HEADS).is_some() {
        const INLINE_ZH_CONJUNCTIONS: &[(&str, &str)] = &[
            (" 并问一下", "问一下"),
            (" 并问下", "问下"),
            (" 并问", "问"),
            ("并问一下", "问一下"),
            ("并问下", "问下"),
            ("并问", "问"),
            (" 再问一下", "问一下"),
            (" 再问下", "问下"),
            (" 再问", "问"),
            ("再问一下", "问一下"),
            ("再问下", "问下"),
            ("再问", "问"),
            (" 再看下", "看下"),
            (" 再看看", "看看"),
            (" 再看", "看"),
            ("再看下", "看下"),
            ("再看看", "看看"),
            ("再看", "看"),
            (" 再帮", "帮"),
            ("再帮", "帮"),
            (" 问一下", "问一下"),
            (" 问下", "问下"),
            (" 帮我看", "帮我看"),
            (" 帮我查", "帮我查"),
            (" 问", "问"),
        ];
        let mut best_inline: Option<(usize, usize, &str)> = None;
        for (marker, keep_prefix) in INLINE_ZH_CONJUNCTIONS {
            if let Some(pos) = text.find(marker) {
                let head_chars = text[..pos].chars().count();
                let after = text[pos + marker.len()..].trim();
                if (3..=44).contains(&head_chars)
                    && !after.is_empty()
                    && best_inline.map(|(p, _, _)| pos < p).unwrap_or(true)
                {
                    best_inline = Some((pos, marker.len(), keep_prefix));
                }
            }
        }
        if let Some((pos, mlen, keep_prefix)) = best_inline {
            let head = text[..pos].trim();
            let rest = text[pos + mlen..].trim();
            return (head, Some(format!("{keep_prefix}{rest}")));
        }
    }

    // Inline English switch-and-ask ("switch to PM and ..." / "talk to PM and ask ..." /
    // "chat with Designer and ..."): strictly excluded for "use ..." so "use A and B" never splits!
    const EXPLICIT_EN_SWITCH_HEADS: &[&str] = &[
        "switch back to ",
        "switch to ",
        "talk to ",
        "chat with ",
    ];
    if strip_any_prefix_ci(text, EXPLICIT_EN_SWITCH_HEADS).is_some() {
        let lower = text.to_ascii_lowercase();
        if let Some(pos) = lower.find(" and ") {
            let head = text[..pos].trim();
            let tail = text[pos + 5..].trim();
            let head_chars = head.chars().count();
            if (6..=44).contains(&head_chars) && !tail.is_empty() {
                return (head, Some(tail.to_string()));
            }
        }
    }

    (text, None)
}

fn parse_typed_target_selector(raw: &str) -> Option<(String, SwitchTargetHint)> {
    let s = raw.trim();

    // Prefix forms: "bot PM", "bot #2", "机器人 Engineer", "会话 5", "session 3", "会话 Inkflit"
    for p in ["bot ", "bot", "机器人"] {
        if let Some(rest) = strip_prefix_ci(s, p) {
            let sel = normalize_numeric_or_name(rest.trim());
            if is_valid_switch_selector(&sel) {
                return Some((sel, SwitchTargetHint::PreferBot));
            }
        }
    }
    for p in ["session ", "session", "会话", "对话"] {
        if let Some(rest) = strip_prefix_ci(s, p) {
            let sel = normalize_numeric_or_name(rest.trim());
            if is_valid_switch_selector(&sel) {
                return Some((sel, SwitchTargetHint::PreferSession));
            }
        }
    }

    // Suffix forms: "PM bot", "编号 2 的 bot", "Engineer 机器人", "master 角色", "PM 身份",
    // "第 5 个会话", "Inkflit 会话", "最后一个 bot"
    for suf in [
        "的bot",
        "bot",
        "的机器人",
        "机器人",
        "的角色",
        "角色",
        "的身份",
        "身份",
    ] {
        if let Some(before) = strip_suffix_ci(s, suf) {
            let sel = normalize_numeric_or_name(before.trim());
            if is_valid_switch_selector(&sel) {
                return Some((sel, SwitchTargetHint::PreferBot));
            }
        }
    }
    for suf in ["的session", "session", "的会话", "会话", "的对话", "对话"] {
        if let Some(before) = strip_suffix_ci(s, suf) {
            let sel = normalize_numeric_or_name(before.trim());
            if is_valid_switch_selector(&sel) {
                return Some((sel, SwitchTargetHint::PreferSession));
            }
        }
    }

    // Untyped ordinal / index markers: "第 5 个", "第五个", "第 2 号", "#2", "编号 2", "最后一个"
    // Use ExplicitAny so handle_nl_switch_target honors ChatBrowseCache::last_listed.
    if matches!(s, "最后一个" | "最末一个") {
        return Some(("最后一个".to_string(), SwitchTargetHint::ExplicitAny));
    }
    if let Some(rest) = s
        .strip_prefix('#')
        .or_else(|| s.strip_prefix("编号"))
    {
        let inner = rest.trim().trim_end_matches('号').trim();
        if !inner.is_empty() && inner.chars().all(|c| c.is_ascii_digit()) {
            return Some((inner.to_string(), SwitchTargetHint::ExplicitAny));
        }
        if let Some(n) = parse_zh_or_ascii_index(inner) {
            return Some((n.to_string(), SwitchTargetHint::ExplicitAny));
        }
    }
    if let Some(rest) = s.strip_prefix('第') {
        let inner = rest
            .trim()
            .trim_end_matches('个')
            .trim_end_matches('号')
            .trim();
        if !inner.is_empty() && inner.chars().all(|c| c.is_ascii_digit()) {
            return Some((inner.to_string(), SwitchTargetHint::ExplicitAny));
        }
        if let Some(n) = parse_zh_or_ascii_index(inner) {
            return Some((n.to_string(), SwitchTargetHint::ExplicitAny));
        }
    }

    None
}

fn normalize_numeric_or_name(raw: &str) -> String {
    let pre = raw.trim();
    if matches!(pre, "最后一个" | "最末一个") {
        return "最后一个".to_string();
    }
    let pre = pre
        .strip_prefix("编号")
        .unwrap_or(pre)
        .trim()
        .strip_prefix('#')
        .unwrap_or(pre.strip_prefix("编号").unwrap_or(pre).trim())
        .trim();
    if matches!(pre, "最后一个" | "最末一个") {
        return "最后一个".to_string();
    }
    let trimmed = pre
        .trim_start_matches('第')
        .trim_end_matches('个')
        .trim_end_matches('号')
        .trim_end_matches('的')
        .trim();
    let collapsed: String = trimmed.split_whitespace().collect::<Vec<_>>().join(" ");
    if !collapsed.is_empty() && collapsed.chars().all(|c| c.is_ascii_digit()) {
        return collapsed;
    }
    if let Some(n) = parse_zh_or_ascii_index(&collapsed) {
        return n.to_string();
    }
    collapsed
}

fn normalize_target_token(raw: &str, strip_nouns: &[&str]) -> String {
    let mut s = raw.trim().to_string();
    for noun in strip_nouns {
        if let Some(r) = strip_prefix_ci(&s, noun) {
            s = r.trim().to_string();
        }
        if let Some(r) = strip_suffix_ci(&s, noun) {
            s = r.trim().to_string();
        }
    }
    normalize_numeric_or_name(&s)
}

fn strip_switch_head_tail(raw: &str) -> String {
    let mut s = raw.trim().to_string();
    const TRAILING: &[&str] = &[
        "。", ".", "！", "!", "？", "?", "吧", "呢", "呀", "啊", "哦", "喔", "哈", "呗", "吗",
        "谢谢", "一下", " thanks", " please",
    ];
    loop {
        let before = s.clone();
        for suf in TRAILING {
            if let Some(rest) = strip_suffix_ci(&s, suf) {
                s = rest.trim_end().to_string();
                break;
            }
        }
        if s == before {
            break;
        }
    }
    s.trim().to_string()
}

fn has_explicit_bot_noun(raw: &str) -> bool {
    let t = raw.trim();
    for noun in ["bot", "机器人", "角色", "身份"] {
        if strip_prefix_ci(t, noun).is_some() || strip_suffix_ci(t, noun).is_some() {
            return true;
        }
    }
    false
}

fn is_valid_conversational_target(s: &str) -> bool {
    if !is_valid_switch_selector(s) || s.contains('的') {
        return false;
    }
    let lower = s.to_ascii_lowercase();
    if matches!(
        lower.as_str(),
        "刚才"
            | "之前"
            | "上面"
            | "前面"
            | "下面"
            | "这里"
            | "那里"
            | "大家"
            | "我们"
            | "你们"
            | "文档"
            | "日志"
            | "代码"
            | "接口"
            | "文件"
            | "报错"
            | "问题"
            | "api"
    ) {
        return false;
    }
    const FORBIDDEN_SUBSTRINGS: &[&str] = &[
        "刚才", "之前", "上面", "前面", "下面", "文档", "日志", "代码", "接口", "文件", "报错",
        "问题",
    ];
    !FORBIDDEN_SUBSTRINGS.iter().any(|w| lower.contains(w))
}

fn is_non_target_mode_phrase(s: &str) -> bool {
    let trimmed = s.trim();
    if trimmed.eq_ignore_ascii_case("mode") {
        return true;
    }
    let before = strip_suffix_ci(trimmed, "模式").or_else(|| strip_suffix_ci(trimmed, " mode"));
    let Some(before) = before else {
        return false;
    };
    let stem = before.trim().to_ascii_lowercase().replace([' ', '\t'], "");
    stem.is_empty()
        || matches!(
            stem.as_str(),
            "深色"
                | "浅色"
                | "暗色"
                | "亮色"
                | "夜间"
                | "日间"
                | "护眼"
                | "极简"
                | "黑暗"
                | "白天"
                | "黑夜"
                | "无痕"
                | "隐私"
                | "静音"
                | "省电"
                | "飞行"
                | "dark"
                | "light"
                | "night"
                | "day"
                | "auto"
                | "system"
                | "dev"
                | "debug"
                | "test"
                | "prod"
                | "production"
                | "strict"
                | "safe"
                | "offline"
                | "readonly"
                | "read-only"
                | "原生"
                | "本地"
                | "普通"
                | "默认"
                | "控制台"
                | "中控"
                | "路由"
                | "直连"
                | "接管"
                | "native"
                | "orca"
                | "orca-hub"
                | "orcahub"
                | "hub"
                | "agent"
                | "namo"
                | "namo原生"
        )
}

fn has_forbidden_target_suffix(s: &str) -> bool {
    const SUFFIXES: &[&str] = &[
        "主题",
        "分支",
        "颜色",
        "字体",
        "样式",
        "语言",
        "版本",
        "环境",
        "端口",
        "目录",
        "路径",
        "文件",
        "数据库",
        "进程",
        "线程",
        "容器",
        "镜像",
        "服务",
        "节点",
        "集群",
        "蓝色",
        "红色",
        "绿色",
        "黑色",
        "白色",
        "暗色",
        "亮色",
        "深色",
        "浅色",
        " branch",
        " theme",
        " color",
        " style",
        " font",
        " lang",
        " language",
        " version",
        " env",
        " environment",
        " port",
        " dir",
        " directory",
        " path",
        " file",
        " db",
        " database",
        " table",
        " tab",
        " view",
        " page",
        " panel",
        " config",
    ];
    SUFFIXES.iter().any(|suf| strip_suffix_ci(s, suf).is_some())
}

fn is_mode_keyword(s: &str) -> bool {
    matches!(
        s.to_ascii_lowercase().as_str(),
        "native" | "orca" | "orca-hub" | "orcahub" | "hub"
    )
}

fn is_valid_switch_selector(s: &str) -> bool {
    if s.is_empty() || s.chars().count() > 32 {
        return false;
    }
    if s.contains([
        '，', ',', '。', '？', '?', '！', '!', ';', '；', '\n', '`', '"', '\'', '(', ')', '[',
        ']', '{', '}',
    ]) {
        return false;
    }
    if s.split_whitespace().count() > 3 {
        return false;
    }
    !matches!(
        s.to_ascii_lowercase().as_str(),
        "这个" | "那个" | "下一个" | "上一个" | "别的" | "其他" | "一下" | "这里" | "那里"
    )
}

fn is_valid_bare_switch_selector(s: &str) -> bool {
    if !is_valid_switch_selector(s) {
        return false;
    }
    let has_valid_colon = s.starts_with("orca_session_id:") || s.starts_with("chat:");
    if s.contains(':') && !has_valid_colon {
        return false;
    }
    if s.contains(['/', '\\', '.', '=', '<', '>', '*', '$', '@', '#', '+', '|']) {
        return false;
    }
    if s.starts_with('的')
        || s.contains("是谁")
        || s.contains("哪个")
        || s.contains("什么")
    {
        return false;
    }
    // Reject common bare git/theme/infra tokens (NEVER blacklist "master" — Master is a real Bot!).
    !matches!(
        s.to_ascii_lowercase().as_str(),
        "它" | "他"
            | "她"
            | "我"
            | "你"
            | "谁"
            | "自己"
            | "默认"
            | "自动"
            | "手动"
            | "本地"
            | "远程"
            | "中文"
            | "英文"
            | "暗色"
            | "深色"
            | "浅色"
            | "亮色"
            | "目标"
            | "角色"
            | "会话"
            | "对话"
            | "bot"
            | "机器人"
            | "session"
            | "dark"
            | "light"
            | "main"
            | "dev"
            | "develop"
            | "staging"
            | "prod"
            | "production"
            | "release"
            | "hotfix"
            | "head"
            | "trunk"
            | "localhost"
            | "127.0.0.1"
            | "postgres"
            | "postgresql"
            | "mysql"
            | "sqlite"
            | "redis"
            | "mongo"
            | "mongodb"
            | "nginx"
            | "docker"
            | "k8s"
            | "worker"
    )
}

fn is_valid_bare_english_selector(s: &str) -> bool {
    if !is_valid_bare_switch_selector(s) {
        return false;
    }
    const STOPWORDS: &[&str] = &[
        "for", "instead", "to", "in", "with", "from", "by", "as", "on", "at", "of", "and", "or",
        "but", "if", "whether", "when", "where", "how", "why", "what", "who", "about", "that",
        "this", "these", "those", "the", "a", "an", "my", "our", "your", "me", "us", "him", "her",
        "them", "it", "you", "question", "fn", "async", "await", "const", "let", "mut", "struct",
        "impl", "trait", "class", "function", "var", "import", "return", "select", "into",
    ];
    for word in s.split_whitespace() {
        let lw = word.to_ascii_lowercase();
        if STOPWORDS.contains(&lw.as_str()) {
            return false;
        }
    }
    true
}

fn is_valid_causative_selector(s: &str) -> bool {
    if !is_valid_bare_switch_selector(s) || s.chars().count() > 24 || s.contains('的') {
        return false;
    }
    !matches!(
        s.to_ascii_lowercase().as_str(),
        "我们"
            | "你们"
            | "大家"
            | "用户"
            | "系统"
            | "后端"
            | "前端"
            | "服务端"
            | "客户端"
            | "数据库"
            | "代码"
            | "程序"
            | "服务"
            | "接口"
            | "页面"
            | "组件"
            | "按钮"
            | "测试"
            | "脚本"
            | "定时任务"
            | "server"
            | "client"
    )
}

fn is_valid_find_selector(s: &str) -> bool {
    if !is_valid_causative_selector(s) || !is_valid_conversational_target(s) {
        return false;
    }
    let lower = s.to_ascii_lowercase();
    const FORBIDDEN_SUBSTRINGS: &[&str] = &[
        "报错", "错误", "原因", "问题", "文件", "代码", "日志", "资料", "文档", "配置", "依赖",
        "方法", "函数", "路径", "位置", "答案", "方案", "办法", "不到", "进程", "端口", "服务",
        "容器", "镜像", "脚本", "说明", "说法", "一下",
    ];
    if FORBIDDEN_SUBSTRINGS.iter().any(|w| lower.contains(w)) {
        return false;
    }
    // Reject mixed lowercase+digit CLI/tool tokens like "pm2", "http2", "s3", "ec2".
    if s.split_whitespace().any(|w| {
        w.is_ascii()
            && w.chars().any(|c| c.is_ascii_lowercase())
            && w.chars().any(|c| c.is_ascii_digit())
    }) {
        return false;
    }
    !matches!(
        lower.as_str(),
        "bug"
            | "bugs"
            | "log"
            | "logs"
            | "error"
            | "errors"
            | "file"
            | "files"
            | "code"
            | "issue"
            | "pr"
            | "doc"
            | "docs"
            | "test"
            | "tests"
            | "todo"
            | "config"
            | "人"
            | "找"
            | "出来"
    )
}

fn strip_any_prefix_ci<'a>(s: &'a str, prefixes: &[&str]) -> Option<&'a str> {
    for p in prefixes {
        if let Some(rest) = strip_prefix_ci(s, p) {
            return Some(rest);
        }
    }
    None
}

fn strip_any_prefix_ci_with_match<'a, 'b>(
    s: &'a str,
    prefixes: &'b [&'b str],
) -> Option<(&'b str, &'a str)> {
    for p in prefixes {
        if let Some(rest) = strip_prefix_ci(s, p) {
            return Some((p, rest));
        }
    }
    None
}

fn parse_zh_or_ascii_index(s: &str) -> Option<usize> {
    let t = s.trim();
    if t.is_empty() {
        return None;
    }
    if let Ok(n) = t.parse::<usize>() {
        return (n >= 1).then_some(n);
    }
    match t {
        "一" => Some(1),
        "二" | "两" => Some(2),
        "三" => Some(3),
        "四" => Some(4),
        "五" => Some(5),
        "六" => Some(6),
        "七" => Some(7),
        "八" => Some(8),
        "九" => Some(9),
        "十" => Some(10),
        "十一" => Some(11),
        "十二" => Some(12),
        "十三" => Some(13),
        "十四" => Some(14),
        "十五" => Some(15),
        "十六" => Some(16),
        "十七" => Some(17),
        "十八" => Some(18),
        "十九" => Some(19),
        "二十" => Some(20),
        _ => None,
    }
}

fn start_hub_watcher(
    dir: PathBuf,
    runtime: Arc<OrcaHubRuntime>,
) -> Option<RecommendedWatcher> {
    let (tx, mut rx) = mpsc::unbounded_channel::<()>();
    let mut watcher = notify::recommended_watcher(move |res: notify::Result<Event>| {
        if let Ok(ev) = res {
            // Linux inotify reports reads (open/access/close-nowrite) as events;
            // reloading reads agent.toml/agent.md, so counting them loops forever.
            if matches!(ev.kind, notify::EventKind::Access(_)) {
                return;
            }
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
                        let _ = runtime.mode_switch_tx.send((reloaded.config.agent.mode, None));
                        break;
                    }
                    owner_alert::observe(&reloaded, &runtime.api, Some(&runtime.orca_client().await), None, None);
                    *runtime.bundle.write().await = reloaded;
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

    #[tokio::test]
    async fn status_uses_only_selected_session_or_bot_fields_and_refreshes_them() {
        let (f, rt, _rx) = test_support::setup().await;
        test_support::bind(&rt, "origin", "home-master");
        f.catalog.lock().unwrap()["bots"] = json!([
            {"id":"old","name":"Other","model":"unrelated"},
            {"id":"master","name":"Master","agent":"cursor","model":"bot-model"}
        ]);
        let status = rt.cmd_status("origin").await;
        assert!(status.contains("Agent：`cursor`"));
        assert!(status.contains("模型：`bot-model`（Bot 默认）"));
        assert!(!status.contains("unrelated"));

        f.catalog.lock().unwrap()["agents"] = json!([
            {"orcaSessionId":"other","kind":"chat","agent":"other","model":"unrelated"},
            {"orcaSessionId":"orca_session_id:home-master","kind":"chat","agent":"codex",
             "model":"session-model","state":"working","lastAssistantMessage":"private"}
        ]);
        let status = rt.cmd_status("origin").await;
        assert!(status.contains("Agent：`codex`"));
        assert!(status.contains("模型：`session-model`"));
        assert!(!status.contains("private"));
        assert!(!status.contains("bot-model"));
        f.catalog.lock().unwrap()["bots"][1] = json!({"id":"master","name":"Master"});
        f.catalog.lock().unwrap()["agents"][1] = json!({
            "orcaSessionId":"home-master", "kind":"chat","agent":"cursor"
        });
        let status = rt.cmd_status("origin").await;
        assert!(status.contains("Agent：`cursor`"));
        assert!(status.contains("模型：`unknown`"));
        f.catalog.lock().unwrap()["agents"][1]["agent"] = Value::Null;
        f.catalog.lock().unwrap()["agents"][1]["model"] = json!("https://host/?token=hidden");
        assert!(!rt.cmd_status("origin").await.contains("hidden"));
        assert!(rt.cmd_status("origin").await.contains("Agent：`unknown`"));
        test_support::bind(&rt, "project", "other");
        f.catalog.lock().unwrap()["read"] = json!({
            "orcaSessionId":"orca_session_id:other", "kind":"chat",
            "agent":"claude", "model":"live-model", "state":"done"
        });
        let status = rt.cmd_status("project").await;
        assert!(status.contains("Agent：`claude`"));
        assert!(status.contains("模型：`live-model`"));
        assert!(!rt.cmd_status("origin").await.contains("live-model"));
        assert!(!f.calls.lock().unwrap().iter().any(|(m, _)| m == "agent.send"));
    }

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
            bot_id: None,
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

    #[test]
    fn parses_natural_language_hub_intents_and_blocks_false_positives() {
        // Listing
        assert_eq!(
            parse_nl_hub_intent("帮我看看有哪些项目？"),
            Some(HubNlIntent::ListProjects)
        );
        assert_eq!(
            parse_nl_hub_intent("有哪些 bot"),
            Some(HubNlIntent::ListBots)
        );
        assert_eq!(
            parse_nl_hub_intent("看看所有会话"),
            Some(HubNlIntent::ListSessions { filter: None })
        );
        assert_eq!(
            parse_nl_hub_intent("查看 Inkflit 的会话"),
            Some(HubNlIntent::ListSessions {
                filter: Some("Inkflit".into())
            })
        );

        // Target switching (bot / session / Chinese numerals / switch-and-ask)
        assert_eq!(
            parse_nl_hub_intent("切到 PM"),
            Some(HubNlIntent::SwitchTarget {
                selector: "PM".into(),
                hint: SwitchTargetHint::ExplicitAny,
                follow_up: None,
            })
        );
        assert_eq!(
            parse_nl_hub_intent("找 Engineer 聊一下"),
            Some(HubNlIntent::SwitchTarget {
                selector: "Engineer".into(),
                hint: SwitchTargetHint::Auto,
                follow_up: None,
            })
        );
        assert_eq!(
            parse_nl_hub_intent("找 bot PM 聊一下"),
            Some(HubNlIntent::SwitchTarget {
                selector: "PM".into(),
                hint: SwitchTargetHint::PreferBot,
                follow_up: None,
            })
        );
        assert_eq!(
            parse_nl_hub_intent("帮我切到第五个会话"),
            Some(HubNlIntent::SwitchTarget {
                selector: "5".into(),
                hint: SwitchTargetHint::PreferSession,
                follow_up: None,
            })
        );
        assert_eq!(
            parse_nl_hub_intent("切到 PM，问下 PR 合并了吗"),
            Some(HubNlIntent::SwitchTarget {
                selector: "PM".into(),
                hint: SwitchTargetHint::Auto,
                follow_up: Some("问下 PR 合并了吗".into()),
            })
        );
        assert_eq!(
            parse_nl_hub_intent("找 Designer 聊：把按钮放大一点"),
            Some(HubNlIntent::SwitchTarget {
                selector: "Designer".into(),
                hint: SwitchTargetHint::Auto,
                follow_up: Some("把按钮放大一点".into()),
            })
        );

        // History, status, new session, mode
        assert_eq!(
            parse_nl_hub_intent("看看最近五条记录"),
            Some(HubNlIntent::History { limit: 5 })
        );
        assert_eq!(
            parse_nl_hub_intent("现在在哪个会话？"),
            Some(HubNlIntent::CurrentTarget)
        );
        assert_eq!(
            parse_nl_hub_intent("查看状态"),
            Some(HubNlIntent::Status)
        );
        assert_eq!(
            parse_nl_hub_intent("在 namo 用 claude 新建一个会话"),
            Some(HubNlIntent::NewSession {
                selector: "namo".into(),
                agent: Some("claude".into()),
            })
        );
        assert_eq!(
            parse_nl_hub_intent("切回原生模式"),
            Some(HubNlIntent::Mode(NlModeCommand::Switch {
                target: AgentMode::Native,
                bot_selector: None,
            }))
        );

        // False-positive guards
        assert_eq!(parse_nl_hub_intent("帮我问下 PM 这个 PR 什么时候合"), None);
        assert_eq!(parse_nl_hub_intent("把分支切到 main，然后跑一下测试"), None);
        assert_eq!(parse_nl_hub_intent("切到 dark 主题，改一下配色"), None);
        assert_eq!(parse_nl_hub_intent("打开 README.md 看看"), None);
        assert_eq!(
            parse_nl_hub_intent("我们上次讨论 Inkflit 项目的时候，你提到过会话切换方案，请展开讲讲"),
            None
        );
    }

    #[test]
    fn parses_production_failure_sentences_and_topic_prefixed_switches() {
        // Historical production Feishu failure sentences
        assert_eq!(
            parse_nl_hub_intent("orca 连接角色换成 master"),
            Some(HubNlIntent::SwitchTarget {
                selector: "master".into(),
                hint: SwitchTargetHint::PreferBot,
                follow_up: None,
            })
        );
        assert_eq!(
            parse_nl_hub_intent("当前绑定目标是谁"),
            Some(HubNlIntent::CurrentTarget)
        );
        assert_eq!(
            parse_nl_hub_intent("绑定目标换成 master"),
            Some(HubNlIntent::SwitchTarget {
                selector: "master".into(),
                hint: SwitchTargetHint::ExplicitAny,
                follow_up: None,
            })
        );
        assert_eq!(
            parse_nl_hub_intent("@_user_1 绑定目标换成 master"),
            Some(HubNlIntent::SwitchTarget {
                selector: "master".into(),
                hint: SwitchTargetHint::ExplicitAny,
                follow_up: None,
            })
        );

        // Topic-prefixed Chinese & English variants + multi-word Bot names
        assert_eq!(
            parse_nl_hub_intent("把 orca 连接角色换成 Engineer Codex"),
            Some(HubNlIntent::SwitchTarget {
                selector: "Engineer Codex".into(),
                hint: SwitchTargetHint::PreferBot,
                follow_up: None,
            })
        );
        assert_eq!(
            parse_nl_hub_intent("把绑定目标换成 Engineer AGY"),
            Some(HubNlIntent::SwitchTarget {
                selector: "Engineer AGY".into(),
                hint: SwitchTargetHint::ExplicitAny,
                follow_up: None,
            })
        );
        assert_eq!(
            parse_nl_hub_intent("把当前机器人改为 Master"),
            Some(HubNlIntent::SwitchTarget {
                selector: "Master".into(),
                hint: SwitchTargetHint::PreferBot,
                follow_up: None,
            })
        );
        assert_eq!(
            parse_nl_hub_intent("将会话切换到第 3 个"),
            Some(HubNlIntent::SwitchTarget {
                selector: "3".into(),
                hint: SwitchTargetHint::PreferSession,
                follow_up: None,
            })
        );
        assert_eq!(
            parse_nl_hub_intent("把 bot 换成 Master"),
            Some(HubNlIntent::SwitchTarget {
                selector: "Master".into(),
                hint: SwitchTargetHint::PreferBot,
                follow_up: None,
            })
        );
        assert_eq!(
            parse_nl_hub_intent("会话切到 namo"),
            Some(HubNlIntent::SwitchTarget {
                selector: "namo".into(),
                hint: SwitchTargetHint::PreferSession,
                follow_up: None,
            })
        );
        assert_eq!(
            parse_nl_hub_intent("把连接角色绑定到 PM，帮我看下需求"),
            Some(HubNlIntent::SwitchTarget {
                selector: "PM".into(),
                hint: SwitchTargetHint::PreferBot,
                follow_up: Some("帮我看下需求".into()),
            })
        );
        assert_eq!(
            parse_nl_hub_intent("switch bot to Engineer Codex"),
            Some(HubNlIntent::SwitchTarget {
                selector: "Engineer Codex".into(),
                hint: SwitchTargetHint::PreferBot,
                follow_up: None,
            })
        );
        assert_eq!(
            parse_nl_hub_intent("use bot Engineer AGY"),
            Some(HubNlIntent::SwitchTarget {
                selector: "Engineer AGY".into(),
                hint: SwitchTargetHint::PreferBot,
                follow_up: None,
            })
        );
        assert_eq!(
            parse_nl_hub_intent("use session namo"),
            Some(HubNlIntent::SwitchTarget {
                selector: "namo".into(),
                hint: SwitchTargetHint::PreferSession,
                follow_up: None,
            })
        );
        assert_eq!(
            parse_nl_hub_intent("change target to Master"),
            Some(HubNlIntent::SwitchTarget {
                selector: "Master".into(),
                hint: SwitchTargetHint::ExplicitAny,
                follow_up: None,
            })
        );

        // Multi-word Bot names across bare verbs, conversational & causative phrases
        assert_eq!(
            parse_nl_hub_intent("找 Engineer Codex 聊"),
            Some(HubNlIntent::SwitchTarget {
                selector: "Engineer Codex".into(),
                hint: SwitchTargetHint::Auto,
                follow_up: None,
            })
        );
        assert_eq!(
            parse_nl_hub_intent("切到 Engineer Codex，看下测试"),
            Some(HubNlIntent::SwitchTarget {
                selector: "Engineer Codex".into(),
                hint: SwitchTargetHint::Auto,
                follow_up: Some("看下测试".into()),
            })
        );
        assert_eq!(
            parse_nl_hub_intent("talk to Engineer Codex"),
            Some(HubNlIntent::SwitchTarget {
                selector: "Engineer Codex".into(),
                hint: SwitchTargetHint::PreferBot,
                follow_up: None,
            })
        );
        assert_eq!(
            parse_nl_hub_intent("use Engineer AGY"),
            Some(HubNlIntent::SwitchTarget {
                selector: "Engineer AGY".into(),
                hint: SwitchTargetHint::Auto,
                follow_up: None,
            })
        );
        assert_eq!(
            parse_nl_hub_intent("换成 master"),
            Some(HubNlIntent::SwitchTarget {
                selector: "master".into(),
                hint: SwitchTargetHint::Auto,
                follow_up: None,
            })
        );
        assert_eq!(
            parse_nl_hub_intent("交给 Engineer AGY"),
            Some(HubNlIntent::SwitchTarget {
                selector: "Engineer AGY".into(),
                hint: SwitchTargetHint::Auto,
                follow_up: None,
            })
        );
        assert_eq!(
            parse_nl_hub_intent("去 Master"),
            Some(HubNlIntent::SwitchTarget {
                selector: "Master".into(),
                hint: SwitchTargetHint::Auto,
                follow_up: None,
            })
        );
        assert_eq!(
            parse_nl_hub_intent("让 Master 来回答"),
            Some(HubNlIntent::SwitchTarget {
                selector: "Master".into(),
                hint: SwitchTargetHint::Auto,
                follow_up: None,
            })
        );
        assert_eq!(
            parse_nl_hub_intent("让 PM 来，看下进度"),
            Some(HubNlIntent::SwitchTarget {
                selector: "PM".into(),
                hint: SwitchTargetHint::Auto,
                follow_up: Some("看下进度".into()),
            })
        );
        assert_eq!(
            parse_nl_hub_intent("叫 Engineer Codex 来聊"),
            Some(HubNlIntent::SwitchTarget {
                selector: "Engineer Codex".into(),
                hint: SwitchTargetHint::Auto,
                follow_up: None,
            })
        );
        assert_eq!(
            parse_nl_hub_intent("换 Master 来"),
            Some(HubNlIntent::SwitchTarget {
                selector: "Master".into(),
                hint: SwitchTargetHint::Auto,
                follow_up: None,
            })
        );
        assert_eq!(
            parse_nl_hub_intent("找一下 PM"),
            Some(HubNlIntent::SwitchTarget {
                selector: "PM".into(),
                hint: SwitchTargetHint::AutoBotOnly,
                follow_up: None,
            })
        );
        assert_eq!(
            parse_nl_hub_intent("ask PM: how is release"),
            Some(HubNlIntent::SwitchTarget {
                selector: "PM".into(),
                hint: SwitchTargetHint::Auto,
                follow_up: Some("how is release".into()),
            })
        );
        assert_eq!(
            parse_nl_hub_intent("let Master answer"),
            Some(HubNlIntent::SwitchTarget {
                selector: "Master".into(),
                hint: SwitchTargetHint::Auto,
                follow_up: None,
            })
        );
        assert_eq!(
            parse_nl_hub_intent("切到 orca_session_id:0e4b1879"),
            Some(HubNlIntent::SwitchTarget {
                selector: "orca_session_id:0e4b1879".into(),
                hint: SwitchTargetHint::ExplicitAny,
                follow_up: None,
            })
        );
        assert_eq!(
            parse_nl_hub_intent("切到 Engineer Codex\n帮我查下这三行代码：\nfn main() {}"),
            Some(HubNlIntent::SwitchTarget {
                selector: "Engineer Codex".into(),
                hint: SwitchTargetHint::Auto,
                follow_up: Some("帮我查下这三行代码：\nfn main() {}".into()),
            })
        );
    }

    #[test]
    fn parses_current_target_and_status_queries_without_hijacking_bot_identity_greetings() {
        for q in [
            "当前绑定目标是谁",
            "当前绑定的是谁",
            "绑定目标是谁",
            "绑定的是谁",
            "现在绑定的是谁？",
            "目前绑定的是谁",
            "当前绑定目标",
            "绑定目标",
            "当前连接角色",
            "当前连接角色是谁",
            "连接角色是谁",
            "现在连接的是谁",
            "当前连的是哪个",
            "现在连的哪个",
            "当前是哪个bot",
            "现在是哪个bot",
            "当前哪个bot",
            "现在是谁在回复",
            "现在是谁",
            "当前是谁",
            "当前对话是谁",
            "和谁在聊",
            "跟谁在聊",
            "当前绑定的bot",
            "当前绑定的会话",
            "当前连接目标",
            "orca 当前绑定目标是谁",
            "who am i talking to?",
            "who is this?",
            "current target",
            "current bot",
            "current session",
            "bound target",
        ] {
            assert_eq!(
                parse_nl_hub_intent(q),
                Some(HubNlIntent::CurrentTarget),
                "expected CurrentTarget for `{q}`"
            );
        }

        for s in [
            "运行状态",
            "hub状态",
            "orca状态",
            "orca-hub状态",
            "status",
            "hub status",
        ] {
            assert_eq!(
                parse_nl_hub_intent(s),
                Some(HubNlIntent::Status),
                "expected Status for `{s}`"
            );
        }

        // CRITICAL: Greetings & identity questions directed at the bound Bot must pass through!
        for passthrough in [
            "你好, 你是谁",
            "你好，你是谁？",
            "你是谁",
            "你是谁？",
            "请问你是谁",
            "who are you",
            "who are you?",
            "是谁",
            "git status",
            "目标",
            "角色",
            "会话",
            "bot",
        ] {
            assert_eq!(
                parse_nl_hub_intent(passthrough),
                None,
                "must NOT intercept `{passthrough}` as Hub command"
            );
        }
    }

    #[test]
    fn blocks_false_positive_dev_conversations_at_parse_time() {
        for msg in [
            "把数据库换成 postgres",
            "把数据库换成 sqlite",
            "把按钮改成蓝色",
            "把按钮颜色改成蓝色",
            "把颜色改成红色",
            "把主题换成暗色",
            "把分支切到 main，然后跑一下测试",
            "use Redis for cache",
            "use rustls instead",
            "use async fn",
            "select * from users",
            "connect to localhost:5432",
            "切到深色主题",
            "切到 `main` 分支",
            "换成 `postgres`",
            "连接到 https://example.com",
            "切到 http://127.0.0.1:8080",
            "去掉这个注释",
            "去重一下",
            "去看看日志",
            "去跑测试",
            "找 bug",
            "找一下报错原因",
            "找昨天改的文件",
            "ask a question",
            "ask why CI failed",
            "ask about the PR",
            "let me answer",
            "let it handle",
            "let the user decide",
            "换成 postgres 吗？",
            "use Redis?",
        ] {
            assert_eq!(
                parse_nl_hub_intent(msg),
                None,
                "false positive detected for `{msg}`"
            );
        }
    }

    #[test]
    fn strict_auto_matching_supports_multi_word_bots_and_blocks_short_substring_false_hits() {
        let bots = vec![
            CachedBotItem {
                id: "b_master".into(),
                name: "Master".into(),
                agent: Some("claude".into()),
                paused: false,
                home_session_id: Some("s_master".into()),
                all_chat_ids: vec![("s_master".into(), true)],
            },
            CachedBotItem {
                id: "b_codex".into(),
                name: "Engineer Codex".into(),
                agent: Some("codex".into()),
                paused: false,
                home_session_id: Some("s_codex".into()),
                all_chat_ids: vec![("s_codex".into(), true)],
            },
            CachedBotItem {
                id: "b_agy".into(),
                name: "Engineer AGY".into(),
                agent: Some("agy".into()),
                paused: false,
                home_session_id: Some("s_agy".into()),
                all_chat_ids: vec![("s_agy".into(), true)],
            },
            CachedBotItem {
                id: "b_pm".into(),
                name: "PM".into(),
                agent: Some("claude".into()),
                paused: false,
                home_session_id: Some("s_pm".into()),
                all_chat_ids: vec![("s_pm".into(), true)],
            },
        ];

        // Case-insensitive exact & unique word-boundary partial matches work in Auto mode
        assert_eq!(
            resolve_bot_choice_with_mode(&bots, "master", true)
                .unwrap()
                .name,
            "Master"
        );
        assert_eq!(
            resolve_bot_choice_with_mode(&bots, "engineer codex", true)
                .unwrap()
                .name,
            "Engineer Codex"
        );
        assert_eq!(
            resolve_bot_choice_with_mode(&bots, "agy", true)
                .unwrap()
                .name,
            "Engineer AGY"
        );
        assert_eq!(
            resolve_bot_choice_with_mode(&bots, "pm", true)
                .unwrap()
                .name,
            "PM"
        );

        // Short/mid-word substrings must NOT falsely hit in Auto mode
        assert!(resolve_bot_choice_with_mode(&bots, "er", true).is_err());
        assert!(resolve_bot_choice_with_mode(&bots, "ter", true).is_err());
        assert!(resolve_bot_choice_with_mode(&bots, "a", true).is_err());

        let sessions = vec![
            CachedSessionItem {
                orca_session_id: "0e4b1879-aa02-47e3-8240-ca453c78cf2a".into(),
                label: "namo / fix-ui-layout".into(),
                agent: "codex".into(),
                state: "idle".into(),
                bot_id: None,
                snippet: None,
            },
            CachedSessionItem {
                orca_session_id: "bad12345-aa02-47e3-8240-ca453c78cf2a".into(),
                label: "backend / db-migration".into(),
                agent: "codex".into(),
                state: "idle".into(),
                bot_id: None,
                snippet: None,
            },
        ];

        // "ui" / "db" / 3-char hex word "bad" must NOT hijack sessions in Auto mode
        assert!(resolve_session_choice_with_mode(&sessions, "ui", true).is_err());
        assert!(resolve_session_choice_with_mode(&sessions, "db", true).is_err());
        assert!(resolve_session_choice_with_mode(&sessions, "bad", true).is_err());
        // Legitimate token & >=6 hex prefix matches still succeed
        assert_eq!(
            resolve_session_choice_with_mode(&sessions, "namo", true)
                .unwrap()
                .label,
            "namo / fix-ui-layout"
        );
        assert_eq!(
            resolve_session_choice_with_mode(&sessions, "bad12345", true)
                .unwrap()
                .label,
            "backend / db-migration"
        );
    }

    #[tokio::test]
    async fn hub_slash_and_nl_replies_are_recorded_as_outbound_messages_in_db() {
        use crate::config::{AgentConfig, FeishuCredentials};
        use tokio::io::AsyncReadExt;
        use tokio::net::TcpListener;

        let tmp = tempfile::tempdir().unwrap();
        let sock_path = tmp.path().join("orca-hub-audit.sock");
        let orca_listener = UnixListener::bind(&sock_path).unwrap();
        let meta = json!({
            "version": 1,
            "pid": 22334,
            "runtimeId": "rt-audit-1",
            "authToken": "tok-audit",
            "transports": [
                { "kind": "unix", "endpoint": sock_path.to_string_lossy() }
            ]
        });
        std::fs::write(tmp.path().join("orca-runtime.json"), meta.to_string()).unwrap();

        let orca_srv = tokio::spawn(async move {
            while let Ok((stream, _)) = orca_listener.accept().await {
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
                    "bots.list" => json!({
                        "botsEnabled": true,
                        "bots": [
                            { "id": "bot_master", "name": "Master", "agent": "claude", "paused": false }
                        ]
                    }),
                    "bots.chats" => json!({
                        "chats": [
                            { "id": "orca_session_id:sess-master-1", "home": true, "closed": false }
                        ]
                    }),
                    "agent.read" => json!({
                        "orcaSessionId": "sess-master-1",
                        "kind": "chat",
                        "agent": "claude",
                        "state": "idle",
                        "entries": []
                    }),
                    _ => json!({}),
                };
                let resp = json!({
                    "id": id,
                    "ok": true,
                    "result": result,
                    "_meta": { "runtimeId": "rt-audit-1" }
                });
                let _ = w.write_all(format!("{resp}\n").as_bytes()).await;
            }
        });

        let feishu_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let feishu_addr = feishu_listener.local_addr().unwrap();
        let feishu_srv = tokio::spawn(async move {
            while let Ok((mut sock, _)) = feishu_listener.accept().await {
                let mut buf = vec![0u8; 16384];
                let n = sock.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                let first_line = req.lines().next().unwrap_or("");
                let body = if first_line.contains("/tenant_access_token/") {
                    r#"{"code":0,"tenant_access_token":"tok_test","expire":7200}"#
                } else {
                    r#"{"code":0,"data":{"message_id":"om_reply_1"}}"#
                };
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            }
        });

        let config: AgentConfig = toml::from_str(
            r#"
[agent]
id = "mimi"
display_name = "MiMi"
mode = "orca-hub"
"#,
        )
        .unwrap();
        let db_path = tmp.path().join("namo.db");
        let store = Store::open(&db_path).unwrap();
        let bundle = AgentBundle {
            dir: tmp.path().to_path_buf(),
            config,
            persona_text: String::new(),
            db_path,
            ipc_socket: tmp.path().join("daemon.sock"),
            attachments_dir: tmp.path().join("attachments"),
            memory_dir: tmp.path().join("memory"),
        };
        let api = FeishuApi::new(
            format!("http://{feishu_addr}"),
            FeishuCredentials {
                app_id: "cli_test".into(),
                app_secret: "sec_test".into(),
                verification_token: None,
            },
        );
        let client = OrcaRpcClient::from_user_data_dir(tmp.path()).unwrap();
        let (mode_tx, _mode_rx) = mpsc::unbounded_channel();
        let (shutdown_tx, _) = watch::channel(false);
        let runtime = OrcaHubRuntime {
            bundle: Arc::new(RwLock::new(bundle)),
            store: store.clone(),
            api,
            orca: Arc::new(RwLock::new(client)),
            extra_allow_users: vec![],
            bot_open_id: Arc::new(RwLock::new(None)),
            chat_locks: Arc::new(Mutex::new(HashMap::new())),
            concurrency_sem: Arc::new(Semaphore::new(2)),
            targets: Arc::new(Mutex::new(HashMap::new())),
            browse_cache: Arc::new(Mutex::new(HashMap::new())),
            mode_switch_tx: mode_tx,
            pending_mode_origin: Arc::new(Mutex::new(None)),
            shutdown_tx,
            in_flight: Arc::new(AtomicUsize::new(0)),
            in_flight_notify: Arc::new(Notify::new()),
        };

        let make_msg = |id: &str, text: &str| InboundMessage {
            message_id: id.into(),
            chat_id: "oc_audit_1".into(),
            chat_type: "p2p".into(),
            sender_open_id: "ou_user_1".into(),
            text: text.into(),
            attachments: vec![],
            mentions_bot: true,
        };

        // 1. Slash command `/bot master`
        runtime
            .process_authorized_message(make_msg("om_in_1", "/bot master"))
            .await
            .unwrap();
        // 2. NL query `当前绑定目标是谁`
        runtime
            .process_authorized_message(make_msg("om_in_2", "当前绑定目标是谁"))
            .await
            .unwrap();

        let out_rows: Vec<_> = store
            .search_messages(None, Some("mimi"), None, 20)
            .unwrap()
            .into_iter()
            .filter(|r| r.direction == "out")
            .collect();
        assert_eq!(out_rows.len(), 2, "expected 2 outbound audit rows, got {out_rows:?}");
        assert!(out_rows.iter().any(|r| r.content.contains("已切换到 **Master**")));
        assert!(out_rows.iter().any(|r| r.content.contains("当前会话：**Master**")));

        orca_srv.abort();
        feishu_srv.abort();
    }

    #[test]
    fn qa_audit_a_b_d_f_comprehensive_nl_routing_and_anti_fp() {
        // QA A: expanded verbs, "切到 master 模式", 角色/身份 suffixes, inline chat follow-ups
        assert_eq!(
            parse_nl_hub_intent("切到 master 模式"),
            Some(HubNlIntent::SwitchTarget {
                selector: "master".into(),
                hint: SwitchTargetHint::ExplicitAny,
                follow_up: None,
            })
        );
        assert_eq!(
            parse_nl_hub_intent("切到 PM 模式"),
            Some(HubNlIntent::SwitchTarget {
                selector: "PM".into(),
                hint: SwitchTargetHint::ExplicitAny,
                follow_up: None,
            })
        );
        assert_eq!(parse_nl_hub_intent("切到深色模式"), None);
        assert_eq!(
            parse_nl_hub_intent("切到 master 角色"),
            Some(HubNlIntent::SwitchTarget {
                selector: "master".into(),
                hint: SwitchTargetHint::PreferBot,
                follow_up: None,
            })
        );
        assert_eq!(
            parse_nl_hub_intent("切到 PM 身份"),
            Some(HubNlIntent::SwitchTarget {
                selector: "PM".into(),
                hint: SwitchTargetHint::PreferBot,
                follow_up: None,
            })
        );
        assert_eq!(
            parse_nl_hub_intent("切换目标到 master"),
            Some(HubNlIntent::SwitchTarget {
                selector: "master".into(),
                hint: SwitchTargetHint::ExplicitAny,
                follow_up: None,
            })
        );
        assert_eq!(
            parse_nl_hub_intent("切换绑定到 master"),
            Some(HubNlIntent::SwitchTarget {
                selector: "master".into(),
                hint: SwitchTargetHint::ExplicitAny,
                follow_up: None,
            })
        );
        assert_eq!(
            parse_nl_hub_intent("绑到 master"),
            Some(HubNlIntent::SwitchTarget {
                selector: "master".into(),
                hint: SwitchTargetHint::Auto,
                follow_up: None,
            })
        );
        assert_eq!(
            parse_nl_hub_intent("让 Master 处理"),
            Some(HubNlIntent::SwitchTarget {
                selector: "Master".into(),
                hint: SwitchTargetHint::Auto,
                follow_up: None,
            })
        );
        assert_eq!(
            parse_nl_hub_intent("orca 切到 master"),
            Some(HubNlIntent::SwitchTarget {
                selector: "master".into(),
                hint: SwitchTargetHint::ExplicitAny,
                follow_up: None,
            })
        );
        assert_eq!(
            parse_nl_hub_intent("orca 连接目标换成 master"),
            Some(HubNlIntent::SwitchTarget {
                selector: "master".into(),
                hint: SwitchTargetHint::ExplicitAny,
                follow_up: None,
            })
        );
        assert_eq!(
            parse_nl_hub_intent("将绑定目标改为 master"),
            Some(HubNlIntent::SwitchTarget {
                selector: "master".into(),
                hint: SwitchTargetHint::ExplicitAny,
                follow_up: None,
            })
        );
        assert_eq!(
            parse_nl_hub_intent("找 PM 聊一下进度"),
            Some(HubNlIntent::SwitchTarget {
                selector: "PM".into(),
                hint: SwitchTargetHint::Auto,
                follow_up: Some("进度".into()),
            })
        );
        assert_eq!(
            parse_nl_hub_intent("找 PM 聊聊进度"),
            Some(HubNlIntent::SwitchTarget {
                selector: "PM".into(),
                hint: SwitchTargetHint::Auto,
                follow_up: Some("进度".into()),
            })
        );
        assert_eq!(
            parse_nl_hub_intent("找 PM 说一下进度"),
            Some(HubNlIntent::SwitchTarget {
                selector: "PM".into(),
                hint: SwitchTargetHint::Auto,
                follow_up: Some("进度".into()),
            })
        );
        assert_eq!(
            parse_nl_hub_intent("跟 PM 说下进度"),
            Some(HubNlIntent::SwitchTarget {
                selector: "PM".into(),
                hint: SwitchTargetHint::Auto,
                follow_up: Some("进度".into()),
            })
        );
        assert_eq!(
            parse_nl_hub_intent("和 PM 说：进度如何"),
            Some(HubNlIntent::SwitchTarget {
                selector: "PM".into(),
                hint: SwitchTargetHint::Auto,
                follow_up: Some("进度如何".into()),
            })
        );
        // P1-6 mixed ASCII+UTF-8 case-insensitive topic & filtered session matching
        assert_eq!(
            parse_nl_hub_intent("绑定Bot换成Master"),
            Some(HubNlIntent::SwitchTarget {
                selector: "Master".into(),
                hint: SwitchTargetHint::PreferBot,
                follow_up: None,
            })
        );
        assert_eq!(
            parse_nl_hub_intent("把绑定Bot换成Master"),
            Some(HubNlIntent::SwitchTarget {
                selector: "Master".into(),
                hint: SwitchTargetHint::PreferBot,
                follow_up: None,
            })
        );
        assert_eq!(
            parse_nl_hub_intent("把连接Bot换成Master"),
            Some(HubNlIntent::SwitchTarget {
                selector: "Master".into(),
                hint: SwitchTargetHint::PreferBot,
                follow_up: None,
            })
        );
        assert_eq!(
            parse_nl_hub_intent("把绑定Session换成2"),
            Some(HubNlIntent::SwitchTarget {
                selector: "2".into(),
                hint: SwitchTargetHint::PreferSession,
                follow_up: None,
            })
        );
        assert_eq!(
            parse_nl_hub_intent("查看 Inkflit 有哪些Session"),
            Some(HubNlIntent::ListSessions {
                filter: Some("Inkflit".into()),
            })
        );
        // P1-3: "切到 namo" / "use namo" stay Hub target switches (never hijacked to Native mode!)
        assert_eq!(
            parse_nl_hub_intent("切到 namo"),
            Some(HubNlIntent::SwitchTarget {
                selector: "namo".into(),
                hint: SwitchTargetHint::ExplicitAny,
                follow_up: None,
            })
        );
        assert_eq!(
            parse_nl_hub_intent("use namo"),
            Some(HubNlIntent::SwitchTarget {
                selector: "namo".into(),
                hint: SwitchTargetHint::Auto,
                follow_up: None,
            })
        );

        // QA B: separators, conjunctions, English and-split, head length up to 44 chars
        assert_eq!(
            parse_nl_hub_intent("切到 PM；问下进度"),
            Some(HubNlIntent::SwitchTarget {
                selector: "PM".into(),
                hint: SwitchTargetHint::Auto,
                follow_up: Some("问下进度".into()),
            })
        );
        assert_eq!(
            parse_nl_hub_intent("切到 PM。问下进度"),
            Some(HubNlIntent::SwitchTarget {
                selector: "PM".into(),
                hint: SwitchTargetHint::Auto,
                follow_up: Some("问下进度".into()),
            })
        );
        assert_eq!(
            parse_nl_hub_intent("切到 PM - 看下 PR"),
            Some(HubNlIntent::SwitchTarget {
                selector: "PM".into(),
                hint: SwitchTargetHint::Auto,
                follow_up: Some("看下 PR".into()),
            })
        );
        assert_eq!(
            parse_nl_hub_intent("切到 PM 顺便问下进度"),
            Some(HubNlIntent::SwitchTarget {
                selector: "PM".into(),
                hint: SwitchTargetHint::Auto,
                follow_up: Some("问下进度".into()),
            })
        );
        assert_eq!(
            parse_nl_hub_intent("切到 PM 问下进度"),
            Some(HubNlIntent::SwitchTarget {
                selector: "PM".into(),
                hint: SwitchTargetHint::Auto,
                follow_up: Some("问下进度".into()),
            })
        );
        assert_eq!(
            parse_nl_hub_intent("切到 PM 问一下发布状态"),
            Some(HubNlIntent::SwitchTarget {
                selector: "PM".into(),
                hint: SwitchTargetHint::Auto,
                follow_up: Some("问一下发布状态".into()),
            })
        );
        assert_eq!(
            parse_nl_hub_intent("切到 PM 并问下进度"),
            Some(HubNlIntent::SwitchTarget {
                selector: "PM".into(),
                hint: SwitchTargetHint::Auto,
                follow_up: Some("问下进度".into()),
            })
        );
        assert_eq!(
            parse_nl_hub_intent("切到 PM 再帮我看下 PR"),
            Some(HubNlIntent::SwitchTarget {
                selector: "PM".into(),
                hint: SwitchTargetHint::Auto,
                follow_up: Some("帮我看下 PR".into()),
            })
        );
        assert_eq!(
            parse_nl_hub_intent("talk to PM and ask how is release"),
            Some(HubNlIntent::SwitchTarget {
                selector: "PM".into(),
                hint: SwitchTargetHint::PreferBot,
                follow_up: Some("ask how is release".into()),
            })
        );
        assert_eq!(
            parse_nl_hub_intent("switch to Engineer Codex and run tests"),
            Some(HubNlIntent::SwitchTarget {
                selector: "Engineer Codex".into(),
                hint: SwitchTargetHint::Auto,
                follow_up: Some("run tests".into()),
            })
        );
        assert_eq!(
            parse_nl_hub_intent("chat with Designer and review UI"),
            Some(HubNlIntent::SwitchTarget {
                selector: "Designer".into(),
                hint: SwitchTargetHint::PreferBot,
                follow_up: Some("review UI".into()),
            })
        );
        // Must NEVER split "use A and B"!
        assert_eq!(parse_nl_hub_intent("use A and B"), None);

        // Long head <= 44 chars
        assert_eq!(
            parse_nl_hub_intent("please switch current bot to Engineer Codex"),
            Some(HubNlIntent::SwitchTarget {
                selector: "Engineer Codex".into(),
                hint: SwitchTargetHint::PreferBot,
                follow_up: None,
            })
        );

        // QA C: index & special ordinal parsing
        assert_eq!(
            parse_nl_hub_intent("切到编号 2 的 bot"),
            Some(HubNlIntent::SwitchTarget {
                selector: "2".into(),
                hint: SwitchTargetHint::PreferBot,
                follow_up: None,
            })
        );
        assert_eq!(
            parse_nl_hub_intent("切到 bot #2"),
            Some(HubNlIntent::SwitchTarget {
                selector: "2".into(),
                hint: SwitchTargetHint::PreferBot,
                follow_up: None,
            })
        );
        assert_eq!(
            parse_nl_hub_intent("切到 #2"),
            Some(HubNlIntent::SwitchTarget {
                selector: "2".into(),
                hint: SwitchTargetHint::ExplicitAny,
                follow_up: None,
            })
        );
        assert_eq!(
            parse_nl_hub_intent("切到第 2 号"),
            Some(HubNlIntent::SwitchTarget {
                selector: "2".into(),
                hint: SwitchTargetHint::ExplicitAny,
                follow_up: None,
            })
        );
        assert_eq!(
            parse_nl_hub_intent("切到最后一个"),
            Some(HubNlIntent::SwitchTarget {
                selector: "最后一个".into(),
                hint: SwitchTargetHint::ExplicitAny,
                follow_up: None,
            })
        );
        assert_eq!(
            parse_nl_hub_intent("切到最后一个 bot"),
            Some(HubNlIntent::SwitchTarget {
                selector: "最后一个".into(),
                hint: SwitchTargetHint::PreferBot,
                follow_up: None,
            })
        );

        // QA D: 请问 wrapper fix, CurrentTarget, Status, Lists, History, Filtered sessions, New session
        for q in [
            "请问当前绑定目标是谁",
            "现在绑定谁",
            "当前绑定哪个 bot",
            "当前目标是谁",
            "目标是谁",
            "现在连着谁",
            "我在跟谁说话",
            "我在和谁聊天",
            "现在和谁聊",
            "当前角色是谁",
            "当前 bot 是谁",
            "现在用的哪个 bot",
            "看看当前目标",
            "查一下当前绑定",
        ] {
            assert_eq!(
                parse_nl_hub_intent(q),
                Some(HubNlIntent::CurrentTarget),
                "expected CurrentTarget for `{q}`"
            );
        }
        assert_eq!(
            parse_nl_hub_intent("请问有哪些项目"),
            Some(HubNlIntent::ListProjects)
        );
        for s in ["状态", "看看当前状态", "现在什么状态", "orca 状态", "hub 状态"] {
            assert_eq!(
                parse_nl_hub_intent(s),
                Some(HubNlIntent::Status),
                "expected Status for `{s}`"
            );
        }
        assert_eq!(
            parse_nl_hub_intent("查看全部 bot"),
            Some(HubNlIntent::ListBots)
        );
        assert_eq!(
            parse_nl_hub_intent("看看机器人列表"),
            Some(HubNlIntent::ListBots)
        );
        assert_eq!(
            parse_nl_hub_intent("有哪些 bots"),
            Some(HubNlIntent::ListBots)
        );
        assert_eq!(
            parse_nl_hub_intent("列出全部会话"),
            Some(HubNlIntent::ListSessions { filter: None })
        );
        assert_eq!(
            parse_nl_hub_intent("列出对话"),
            Some(HubNlIntent::ListSessions { filter: None })
        );
        assert_eq!(
            parse_nl_hub_intent("查看全部项目"),
            Some(HubNlIntent::ListProjects)
        );
        assert_eq!(
            parse_nl_hub_intent("历史"),
            Some(HubNlIntent::History { limit: 8 })
        );
        assert_eq!(
            parse_nl_hub_intent("最近聊了啥"),
            Some(HubNlIntent::History { limit: 8 })
        );
        assert_eq!(
            parse_nl_hub_intent("刚才聊了什么"),
            Some(HubNlIntent::History { limit: 8 })
        );
        assert_eq!(
            parse_nl_hub_intent("查看最近 10 条对话记录"),
            Some(HubNlIntent::History { limit: 10 })
        );
        assert_eq!(
            parse_nl_hub_intent("Inkflit 会话"),
            Some(HubNlIntent::ListSessions {
                filter: Some("Inkflit".into())
            })
        );
        assert_eq!(
            parse_nl_hub_intent("查一下 Inkflit 的会话"),
            Some(HubNlIntent::ListSessions {
                filter: Some("Inkflit".into())
            })
        );
        assert_eq!(parse_nl_hub_intent("新建会话"), None);
        assert_eq!(parse_nl_hub_intent("历史会话"), None);
        assert_eq!(
            parse_nl_hub_intent("在 namo 开个会话"),
            Some(HubNlIntent::NewSession {
                selector: "namo".into(),
                agent: None,
            })
        );
        assert_eq!(
            parse_nl_hub_intent("在 namo 新建 claude 会话"),
            Some(HubNlIntent::NewSession {
                selector: "namo".into(),
                agent: Some("claude".into()),
            })
        );
        assert_eq!(
            parse_nl_hub_intent("namo 新建会话"),
            Some(HubNlIntent::NewSession {
                selector: "namo".into(),
                agent: None,
            })
        );

        // QA F & cross-review P1/P2 anti-false-positive regression suite (ALL must return None!)
        for fp in [
            "你好, 你是谁",
            "你是谁",
            "who are you",
            "PM 刚才说这个方案可行",
            "我觉得找 Master 聊聊比较好，你觉得呢",
            "帮我把这个问题发给 Master 看一下",
            "和 PM 聊一下这个方案的优缺点",
            "我们上次讨论 Inkflit 项目的时候，你提到过会话切换方案，请展开讲讲",
            "把分支切到 main，然后跑一下测试",
            "切到 dark 主题，改一下配色",
            "打开 README.md 看看",
            "用 orca 帮我跑一下测试",
            "把数据库换成 postgres",
            "use Redis for caching",
            // P1-1: conversational bare "说" & demonstratives/tech nouns
            "找一下 API 说明文档",
            "找文档说明",
            "找一下刚才说的那个文件",
            "找之前说的报错",
            "跟上面说的一样",
            "找 PM 说明一下",
            // P1-2: "把模式...", causative infra nouns, bare git/theme/infra tokens
            "把模式切到 dark",
            "让 postgres 处理",
            "让 nginx 来处理",
            "让 worker 来接管",
            "switch to postgres",
            "切到 dark",
            "切到 main",
            "切到 dev",
            "switch to dark mode",
            "switch to dev branch",
            "绑定到 localhost",
            // P1-3: bare "默认" with non-return verbs
            "改成默认",
            "换成默认",
            "恢复默认",
            "用默认",
            "使用默认",
            // P2-2: generic connection/target "是什么" queries
            "查看连接状态",
            "当前连接状态",
            "目标是什么？",
            "当前目标是什么？",
            "默认角色是什么？",
            "session 是什么？",
            // P2-3: ops/CLI tool targets with bare "找"
            "找一下 PM2 进程",
            "找一下 nginx",
            // P2-4: session lifecycle verbs not misread as filtered sessions
            "关闭会话",
            "删除会话",
            "清空会话",
            "退出会话",
        ] {
            assert_eq!(
                parse_nl_hub_intent(fp),
                None,
                "false positive regression for `{fp}`"
            );
        }

        // P2-2 positive checks: explicit binding/hub-prefixed queries still work
        for q in [
            "当前绑定",
            "当前绑定状态",
            "orca 当前连接状态",
            "当前绑定目标是什么？",
        ] {
            assert_eq!(
                parse_nl_hub_intent(q),
                Some(HubNlIntent::CurrentTarget),
                "expected CurrentTarget for `{q}`"
            );
        }

        // Option A #3: help text aligns with Option A
        let help = format_hub_help();
        assert!(help.contains("自动继承当前聊天已绑定的 Hub Bot"));
        assert!(help.contains("orca` 直连模式下不支持换绑 Bot"));
        assert!(help.contains("确认进入 Hub 后再发 `/bot`"));
        assert!(help.contains("请机主在自己的终端运行"));
        assert!(help.contains("--owner-approved"));
    }

    #[test]
    fn qa_c_resolution_handles_space_stripped_aliases_last_item_and_oob_index_guard() {
        let bots = vec![
            CachedBotItem {
                id: "b_master".into(),
                name: "Master".into(),
                agent: Some("claude".into()),
                paused: false,
                home_session_id: Some("s_master".into()),
                all_chat_ids: vec![("s_master".into(), true)],
            },
            CachedBotItem {
                id: "b_codex".into(),
                name: "Engineer Codex".into(),
                agent: Some("codex".into()),
                paused: false,
                home_session_id: Some("s_codex".into()),
                all_chat_ids: vec![("s_codex".into(), true)],
            },
            CachedBotItem {
                id: "b_agy".into(),
                name: "Engineer AGY".into(),
                agent: Some("agy".into()),
                paused: false,
                home_session_id: Some("s_agy".into()),
                all_chat_ids: vec![("s_agy".into(), true)],
            },
            CachedBotItem {
                id: "b_pm".into(),
                name: "PM".into(),
                agent: Some("claude".into()),
                paused: false,
                home_session_id: Some("s_pm".into()),
                all_chat_ids: vec![("s_pm".into(), true)],
            },
            CachedBotItem {
                id: "b_des".into(),
                name: "Designer".into(),
                agent: Some("claude".into()),
                paused: false,
                home_session_id: Some("s_des".into()),
                all_chat_ids: vec![("s_des".into(), true)],
            },
            CachedBotItem {
                id: "b_cto".into(),
                name: "CTO".into(),
                agent: Some("claude".into()),
                paused: false,
                home_session_id: Some("s_cto".into()),
                all_chat_ids: vec![("s_cto".into(), true)],
            },
            CachedBotItem {
                id: "b_qa".into(),
                name: "QA".into(),
                agent: Some("codex".into()),
                paused: false,
                home_session_id: Some("s_qa".into()),
                all_chat_ids: vec![("s_qa".into(), true)],
            },
        ];

        // Space-stripped & multi-space matching
        assert_eq!(
            resolve_bot_choice(&bots, "EngineerCodex").unwrap().id,
            "b_codex"
        );
        assert_eq!(
            resolve_bot_choice(&bots, "engineercodex").unwrap().id,
            "b_codex"
        );
        assert_eq!(
            resolve_bot_choice(&bots, "Engineer   AGY").unwrap().id,
            "b_agy"
        );

        // Special ordinal "最后一个" and "#2"
        assert_eq!(resolve_bot_choice(&bots, "最后一个").unwrap().id, "b_qa");
        assert_eq!(resolve_bot_choice(&bots, "#2").unwrap().id, "b_codex");

        // Chinese role aliases
        assert_eq!(resolve_bot_choice(&bots, "项目经理").unwrap().id, "b_pm");
        assert_eq!(resolve_bot_choice(&bots, "产品经理").unwrap().id, "b_pm");
        assert_eq!(resolve_bot_choice(&bots, "设计师").unwrap().id, "b_des");
        assert_eq!(resolve_bot_choice(&bots, "视觉设计").unwrap().id, "b_des");
        assert_eq!(resolve_bot_choice(&bots, "首席技术官").unwrap().id, "b_cto");
        assert_eq!(resolve_bot_choice(&bots, "架构师").unwrap().id, "b_cto");
        assert_eq!(resolve_bot_choice(&bots, "测试").unwrap().id, "b_qa");
        assert_eq!(resolve_bot_choice(&bots, "质量验收").unwrap().id, "b_qa");
        assert_eq!(resolve_bot_choice(&bots, "顾问").unwrap().id, "b_master");
        assert_eq!(resolve_bot_choice(&bots, "决策顾问").unwrap().id, "b_master");

        // "工程师" / "研发" / "开发" -> "Engineer" triggers Ambiguous across Engineer Codex & Engineer AGY!
        for alias in ["工程师", "研发", "开发"] {
            match resolve_bot_choice_detailed(&bots, alias, false) {
                ResolveOutcome::Ambiguous(msg) => {
                    assert!(msg.contains("Engineer Codex") && msg.contains("Engineer AGY"));
                }
                other => panic!("expected Ambiguous for alias `{alias}`, got {other:?}"),
            }
        }

        // P2-1: Generic Chinese words ("测试"/"开发"/"研发"/"顾问") MUST NOT alias in strict_auto,
        // while unambiguous job titles ("项目经理"/"测试工程师"/"工程师") still alias in strict_auto.
        assert!(matches!(
            resolve_bot_choice_detailed(&bots, "测试", true),
            ResolveOutcome::NotFound(_)
        ));
        assert!(matches!(
            resolve_bot_choice_detailed(&bots, "开发", true),
            ResolveOutcome::NotFound(_)
        ));
        assert!(matches!(
            resolve_bot_choice_detailed(&bots, "研发", true),
            ResolveOutcome::NotFound(_)
        ));
        assert!(matches!(
            resolve_bot_choice_detailed(&bots, "顾问", true),
            ResolveOutcome::NotFound(_)
        ));
        assert!(matches!(
            resolve_bot_choice_detailed(&bots, "项目经理", true),
            ResolveOutcome::Matched(ref b) if b.id == "b_pm"
        ));
        assert!(matches!(
            resolve_bot_choice_detailed(&bots, "测试工程师", true),
            ResolveOutcome::Matched(ref b) if b.id == "b_qa"
        ));

        // OOB & 0 index must NEVER fall through to UUID prefix "0e4b1879-..."!
        let sessions = vec![CachedSessionItem {
            orca_session_id: "0e4b1879-aa02-47e3-8240-ca453c78cf2a".into(),
            label: "namo / main".into(),
            agent: "codex".into(),
            state: "idle".into(),
            bot_id: None,
            snippet: None,
        }];
        match resolve_session_choice_detailed(&sessions, "0", false) {
            ResolveOutcome::NotFound(msg) => assert!(msg.contains("超出范围")),
            other => panic!("expected NotFound out-of-range for `0`, got {other:?}"),
        }
        match resolve_session_choice_detailed(&sessions, "99", false) {
            ResolveOutcome::NotFound(msg) => assert!(msg.contains("超出范围")),
            other => panic!("expected NotFound out-of-range for `99`, got {other:?}"),
        }
        assert_eq!(
            resolve_session_choice(&sessions, "最后一个")
                .unwrap()
                .orca_session_id,
            "0e4b1879-aa02-47e3-8240-ca453c78cf2a"
        );
    }

    #[tokio::test]
    async fn option_a_and_qa_c_runtime_inheritance_ambiguity_last_listed_and_single_receipt() {
        use crate::config::{AgentConfig, FeishuCredentials};
        use tokio::io::AsyncReadExt;
        use tokio::net::TcpListener;

        let tmp = tempfile::tempdir().unwrap();
        let sock_path = tmp.path().join("orca-hub-opt-a.sock");
        let orca_listener = UnixListener::bind(&sock_path).unwrap();
        let meta = json!({
            "version": 1,
            "pid": 33445,
            "runtimeId": "rt-opta-1",
            "authToken": "tok-opta",
            "transports": [
                { "kind": "unix", "endpoint": sock_path.to_string_lossy() }
            ]
        });
        std::fs::write(tmp.path().join("orca-runtime.json"), meta.to_string()).unwrap();

        let orca_srv = tokio::spawn(async move {
            while let Ok((stream, _)) = orca_listener.accept().await {
                let (r, mut w) = stream.into_split();
                let mut reader = BufReader::new(r);
                let mut line = String::new();
                if reader.read_line(&mut line).await.unwrap_or(0) == 0 {
                    continue;
                }
                let req: Value = serde_json::from_str(line.trim()).unwrap();
                let id = req["id"].as_str().unwrap().to_string();
                let method = req["method"].as_str().unwrap();
                let params = &req["params"];
                let result = match method {
                    "status.get" => json!({ "ready": true }),
                    "bots.list" => json!({
                        "botsEnabled": true,
                        "bots": [
                            { "id": "bot_master_uuid", "name": "Master", "agent": "claude", "paused": false },
                            { "id": "bot_codex_uuid", "name": "Engineer Codex", "agent": "codex", "paused": false },
                            { "id": "bot_agy_uuid", "name": "Engineer AGY", "agent": "agy", "paused": false }
                        ]
                    }),
                    "bots.chats" => {
                        let bid = params.get("botId").and_then(Value::as_str).unwrap_or("");
                        let sid = match bid {
                            "bot_master_uuid" => "orca_session_id:sess-master",
                            "bot_codex_uuid" => "orca_session_id:sess-codex",
                            _ => "orca_session_id:sess-agy",
                        };
                        json!({ "chats": [{ "id": sid, "home": true, "closed": false }] })
                    }
                    "agent.list" => json!({
                        "agents": [
                            { "orcaSessionId": "sess-proj-1", "kind": "chat", "agent": "codex", "state": "idle", "workspace": "namo", "updatedAt": 200 },
                            { "orcaSessionId": "sess-proj-2", "kind": "chat", "agent": "claude", "state": "idle", "workspace": "inkflit", "updatedAt": 100 }
                        ]
                    }),
                    "agent.read" => json!({
                        "orcaSessionId": "sess-master",
                        "kind": "chat",
                        "agent": "claude",
                        "state": "idle",
                        "entries": []
                    }),
                    _ => json!({}),
                };
                let resp = json!({
                    "id": id,
                    "ok": true,
                    "result": result,
                    "_meta": { "runtimeId": "rt-opta-1" }
                });
                let _ = w.write_all(format!("{resp}\n").as_bytes()).await;
            }
        });

        let feishu_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let feishu_addr = feishu_listener.local_addr().unwrap();
        let sent_count = Arc::new(AtomicUsize::new(0));
        let sent_count_srv = sent_count.clone();
        let feishu_srv = tokio::spawn(async move {
            while let Ok((mut sock, _)) = feishu_listener.accept().await {
                let mut buf = vec![0u8; 16384];
                let n = sock.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                let first_line = req.lines().next().unwrap_or("");
                let body = if first_line.contains("/tenant_access_token/") {
                    r#"{"code":0,"tenant_access_token":"tok_test","expire":7200}"#
                } else {
                    sent_count_srv.fetch_add(1, Ordering::SeqCst);
                    r#"{"code":0,"data":{"message_id":"om_reply_opta"}}"#
                };
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            }
        });

        let creds_path = tmp.path().join("creds.json");
        std::fs::write(&creds_path, r#"{"app_id":"cli_opta","app_secret":"sec_opta"}"#).unwrap();
        let toml_str = format!(
            r#"
[agent]
id = "mimi"
display_name = "MiMi"
mode = "orca-hub"

[feishu]
credentials = "{}"

[orca]
user_data_path = "{}"
launch = "none"
"#,
            creds_path.display(),
            tmp.path().display()
        );
        std::fs::write(tmp.path().join("agent.toml"), &toml_str).unwrap();
        let config: AgentConfig = toml::from_str(&toml_str).unwrap();
        let db_path = tmp.path().join("namo.db");
        let store = Store::open(&db_path).unwrap();
        let bundle = AgentBundle {
            dir: tmp.path().to_path_buf(),
            config,
            persona_text: String::new(),
            db_path,
            ipc_socket: tmp.path().join("daemon.sock"),
            attachments_dir: tmp.path().join("attachments"),
            memory_dir: tmp.path().join("memory"),
        };
        let api = FeishuApi::new(
            format!("http://{feishu_addr}"),
            FeishuCredentials {
                app_id: "cli_opta".into(),
                app_secret: "sec_opta".into(),
                verification_token: None,
            },
        );
        let client = OrcaRpcClient::from_user_data_dir(tmp.path()).unwrap();
        let (mode_tx, mut mode_rx) = mpsc::unbounded_channel();
        let (shutdown_tx, _) = watch::channel(false);
        let runtime = OrcaHubRuntime {
            bundle: Arc::new(RwLock::new(bundle)),
            store: store.clone(),
            api,
            orca: Arc::new(RwLock::new(client)),
            extra_allow_users: vec!["ou_u1".into()],
            bot_open_id: Arc::new(RwLock::new(None)),
            chat_locks: Arc::new(Mutex::new(HashMap::new())),
            concurrency_sem: Arc::new(Semaphore::new(2)),
            targets: Arc::new(Mutex::new(HashMap::new())),
            browse_cache: Arc::new(Mutex::new(HashMap::new())),
            mode_switch_tx: mode_tx,
            pending_mode_origin: Arc::new(Mutex::new(None)),
            shutdown_tx,
            in_flight: Arc::new(AtomicUsize::new(0)),
            in_flight_notify: Arc::new(Notify::new()),
        };

        let chat = "oc_opta";

        // 1. After `/bots`, `last_listed` is PreferBot -> "切到 2" picks Bot #2 (Engineer Codex)
        let _ = runtime.cmd_bots(chat).await;
        let act_bot2 = runtime.maybe_handle_nl_command(chat, "切到 2").await;
        match act_bot2 {
            Some(HubSlashAction::ReplyOnly(r)) => assert!(r.contains("Engineer Codex"), "got: {r}"),
            _ => panic!("expected ReplyOnly switching to Engineer Codex"),
        }

        // 2. Ambiguous switch ("切到 Engineer" & "切到 工程师") MUST reply with candidates even when active target is set!
        for ambig in ["切到 Engineer", "切到 工程师"] {
            match runtime.maybe_handle_nl_command(chat, ambig).await {
                Some(HubSlashAction::ReplyOnly(r)) => {
                    assert!(
                        r.contains("Engineer Codex") && r.contains("Engineer AGY"),
                        "expected ambiguity candidates for `{ambig}`, got: {r}"
                    );
                }
                _ => panic!("expected ReplyOnly ambiguity notice for `{ambig}`"),
            }
        }

        // 3. Dedicated switch to unknown name ("切到 不存在的名字") MUST report NotFound (not silently forwarded!)
        match runtime.maybe_handle_nl_command(chat, "切到 不存在的名字").await {
            Some(HubSlashAction::ReplyOnly(r)) => assert!(r.contains("未找到匹配"), "got: {r}"),
            _ => panic!("expected NotFound ReplyOnly for `切到 不存在的名字`"),
        }

        // 4. Risky bare coding verbs & P2-1 generic aliases MUST pass through (return None) when active target is set!
        for passthrough in [
            "换成 postgres",
            "use Redis",
            "换成 测试",
            "改成 开发",
            "换成 foo_unknown_lib",
            "找一下 namo", // P2-3: AutoBotOnly must NOT match project session "namo"
        ] {
            assert!(
                runtime.maybe_handle_nl_command(chat, passthrough).await.is_none(),
                "expected passthrough (None) for `{passthrough}` when active target is bound"
            );
        }

        // P3-1: `/bot #2` and `/bot 最后一个` work with cached list
        let bot_hash2 = runtime.cmd_select_bot(chat, "#2").await;
        assert!(bot_hash2.contains("Engineer Codex"), "got: {bot_hash2}");
        let bot_last = runtime.cmd_select_bot(chat, "最后一个").await;
        assert!(bot_last.contains("Engineer AGY"), "got: {bot_last}");

        // 5. After `/sessions`, `last_listed` is PreferSession -> "切到 2" picks Session #2 (inkflit)
        let _ = runtime.cmd_sessions(chat, None).await;
        match runtime.maybe_handle_nl_command(chat, "切到 2").await {
            Some(HubSlashAction::ReplyOnly(r)) => assert!(r.contains("inkflit"), "got: {r}"),
            _ => panic!("expected ReplyOnly switching to inkflit session"),
        }
        // P3-1: `/use #2` and `/use 最后一个` reuse cached sessions list
        let use_hash2 = runtime.cmd_use_session(chat, "#2").await;
        assert!(use_hash2.contains("inkflit"), "got: {use_hash2}");
        let use_last = runtime.cmd_use_session(chat, "最后一个").await;
        assert!(use_last.contains("inkflit") || use_last.contains("已切换到"), "got: {use_last}");

        // 6. Bind to Master, then bare `/mode orca` MUST inherit `bot_master_uuid` AND send 0 pre-transition Feishu replies!
        let _ = runtime.cmd_select_bot(chat, "master").await;
        let before_sends = sent_count.load(Ordering::SeqCst);
        let switch_msg = InboundMessage {
            message_id: "om_mode_1".into(),
            chat_id: chat.into(),
            chat_type: "p2p".into(),
            sender_open_id: "ou_u1".into(),
            text: "/mode orca".into(),
            attachments: vec![],
            mentions_bot: true,
        };
        runtime.process_authorized_message(switch_msg).await.unwrap();
        assert_eq!(
            sent_count.load(Ordering::SeqCst),
            before_sends,
            "SwitchMode must NOT send a duplicate pre-transition Feishu reply"
        );
        let (target_mode, origin_chat) = mode_rx.try_recv().unwrap();
        assert_eq!(target_mode, AgentMode::Orca);
        assert_eq!(origin_chat.as_ref().map(|o| o.chat_id.as_str()), Some(chat));
        let updated_toml = std::fs::read_to_string(tmp.path().join("agent.toml")).unwrap();
        assert!(
            updated_toml.contains("bot_id = \"bot_master_uuid\""),
            "expected inherited bot_id UUID in agent.toml, got:\n{updated_toml}"
        );

        // 7. QA E fix: when Orca runtime is unavailable, `/mode orca Master` MUST NOT pollute agent.toml with raw "Master"!
        orca_srv.abort();
        let _ = std::fs::remove_file(tmp.path().join("orca-runtime.json"));
        let _ = std::fs::remove_file(&sock_path);
        match runtime.maybe_handle_slash_command(chat, "/mode orca Master").await {
            Some(HubSlashAction::ReplyOnly(msg)) => {
                assert!(msg.contains("Orca"), "expected unavailable message, got: {msg}");
            }
            _ => panic!("expected ReplyOnly error when Orca runtime is unavailable"),
        }
        let after_unavail_toml = std::fs::read_to_string(tmp.path().join("agent.toml")).unwrap();
        assert!(
            !after_unavail_toml.contains("bot_id = \"Master\""),
            "raw bot name must NEVER be saved to agent.toml"
        );

        feishu_srv.abort();
    }
}
