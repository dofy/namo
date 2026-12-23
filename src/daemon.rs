use anyhow::{Context, Result};
use notify::{Event, RecommendedWatcher, RecursiveMode, Watcher};
use serde::{Deserialize, Serialize};
use std::path::Path;
use std::sync::Arc;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{Mutex, RwLock, mpsc};
use tracing::{error, info, warn};

use crate::config::{AgentBundle, AgentMode, FeishuCredentials};
use crate::db::Store;
use crate::feishu::FeishuRuntime;
use crate::feishu::ModeOrigin;
use crate::feishu::api::FeishuApi;
use crate::feishu::ws::start_ws_loop;
use crate::orca::{BridgeExit, owner_alert, run_orca_bridge};
use crate::orca_hub::{HubExit, run_orca_hub};
use crate::triggers::run_trigger_poller;

#[derive(Debug, Clone, PartialEq, Eq)]
enum NativeExit {
    Shutdown,
    SwitchMode {
        target: AgentMode,
        origin: Option<ModeOrigin>,
    },
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum IpcRequest {
    Ping,
    Ask { prompt: String, chat_id: Option<String> },
    ReleaseQuarantine { id: String },
}

#[derive(Debug, Serialize, Deserialize)]
pub struct IpcResponse {
    pub ok: bool,
    pub message: String,
}

pub async fn run_up(
    agent_dir: &Path,
    creds_override: Option<&Path>,
    extra_allow_users: Vec<String>,
) -> Result<()> {
    let mut pending: Option<ModeOrigin> = None;
    let mut hub_change = None;
    let mut departing_owner = None;
    loop {
        let origin = pending.take();
        let change = hub_change.take();
        let owner = departing_owner.take();
        // Configuration load is part of startup too. On any failure use the
        // originating API and snapshots, never credentials from a later edit.
        let run: Result<_> = async {
            let initial = AgentBundle::load(agent_dir)?;
            if let Some(origin) = &origin {
                origin.verify(&initial, creds_override)?;
            }
            let next = match initial.config.agent.mode {
                AgentMode::Orca => match run_orca_bridge(
                    agent_dir,
                    creds_override,
                    origin.as_ref(),
                    &extra_allow_users,
                    change.as_ref(),
                )
                .await?
                {
                    (BridgeExit::Shutdown, _) => None,
                    (BridgeExit::SwitchMode { origin, .. }, paired) => {
                        departing_owner = paired;
                        Some((origin, None))
                    }
                },
                AgentMode::OrcaHub => match run_orca_hub(
                    agent_dir,
                    creds_override,
                    extra_allow_users.clone(),
                    origin.as_ref(),
                    owner,
                )
                .await?
                {
                    HubExit::Shutdown => None,
                    HubExit::SwitchMode {
                        origin, handoff, ..
                    } => Some((origin, handoff)),
                },
                AgentMode::Native => match run_native_up(
                    agent_dir,
                    creds_override,
                    extra_allow_users.clone(),
                    origin.as_ref(),
                    owner,
                )
                .await?
                {
                    NativeExit::Shutdown => None,
                    NativeExit::SwitchMode { origin, .. } => Some((origin, None)),
                },
            };
            Ok(next)
        }
        .await;
        match run {
            Ok(None) => return Ok(()),
            Ok(Some((next, change))) => {
                pending = next;
                hub_change = change;
            }
            Err(e) => {
                if let Some(origin) = origin
                    && origin.fail().await
                {
                    continue;
                }
                return Err(e);
            }
        }
    }
}

/// Share one monotonic startup deadline across identity lookup, endpoint fetch,
/// handshake attempts and sleeps. On shutdown restore the staged config without
/// re-entering the previous runtime.
pub(crate) async fn start_receiver(
    api_host: String,
    creds: FeishuCredentials,
    events: mpsc::UnboundedSender<serde_json::Value>,
    origin: Option<&ModeOrigin>,
    identity: impl Future<Output = ()>,
) -> Result<Option<tokio::task::JoinHandle<()>>> {
    let Some(origin) = origin else {
        identity.await;
        return start_ws_loop(api_host, creds, events, None).await.map(Some);
    };
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(60);
    tokio::select! {
        biased;
        _ = tokio::signal::ctrl_c() => {}
        _ = sigterm_wait() => {}
        result = async {
            tokio::time::timeout_at(deadline, identity)
                .await
                .context("Feishu identity lookup exceeded transition deadline")?;
            start_ws_loop(api_host, creds, events, Some(deadline)).await
        } => return result.map(Some),
    }
    let _ = tokio::time::timeout(std::time::Duration::from_secs(3), origin.fail()).await;
    Ok(None)
}

async fn run_native_up(
    agent_dir: &Path,
    creds_override: Option<&Path>,
    extra_allow_users: Vec<String>,
    switched_notify_chat: Option<&ModeOrigin>,
    owner: Option<owner_alert::DepartingOwner>,
) -> Result<NativeExit> {
    let initial = AgentBundle::load(agent_dir)?;
    let creds = initial.load_feishu_creds(creds_override)?;
    let api_host = initial.feishu_api_host().to_string();
    let store = Store::open(&initial.db_path)?;
    let concurrency = initial.config.agent.concurrency;
    let ipc_socket = initial.ipc_socket.clone();
    let watch_dir = initial.dir.clone();
    let initial_engine = initial.config.agent.engine.clone();

    let access = &initial.config.access;
    let user_count = access.allow_users.len() + extra_allow_users.len();
    info!(
        agent = %initial.config.agent.id,
        mode = "native",
        engine = %initial.config.agent.engine,
        allow_all = access.allow_all,
        allow_users = user_count,
        allow_chats = access.allow_chats.len(),
        card_mode = %initial.config.feishu.as_ref().map(|f| f.card.mode.as_str()).unwrap_or("plain"),
        card_theme = %initial.config.feishu.as_ref().map(|f| f.card.theme.as_str()).unwrap_or("auto"),
        "namo up starting (single-process Rust runtime)"
    );

    let (mode_switch_tx, mut mode_switch_rx) =
        mpsc::unbounded_channel::<(AgentMode, Option<ModeOrigin>)>();
    let pending_mode_origin: Arc<Mutex<Option<ModeOrigin>>> = Arc::new(Mutex::new(None));

    let bundle_lock = Arc::new(RwLock::new(initial));
    let api = FeishuApi::new(api_host.clone(), creds.clone());
    let runtime = Arc::new(
        FeishuRuntime::new(
            bundle_lock.clone(),
            store.clone(),
            api.clone(),
            extra_allow_users,
            concurrency,
        )
        .with_mode_switch(mode_switch_tx.clone(), pending_mode_origin.clone()),
    );
    let (ev_tx, mut ev_rx) = mpsc::unbounded_channel();
    let Some(ws_task) = start_receiver(
        api_host,
        creds,
        ev_tx,
        switched_notify_chat,
        runtime.init_bot_identity(),
    )
    .await?
    else {
        return Ok(NativeExit::Shutdown);
    };

    if let Some(origin) = switched_notify_chat
        && let Err(err) = origin.verify(&*bundle_lock.read().await, creds_override)
    {
        ws_task.abort();
        let _ = ws_task.await;
        return Err(err);
    }

    let switch = switched_notify_chat.and_then(ModeOrigin::commit);
    owner_alert::observe(&*bundle_lock.read().await, &api, None, owner, switch);

    // 1. Hot-reload watcher for agent.toml & agent.md (also detects live switch to mode=orca)
    let _watcher = start_hot_reload_watcher(watch_dir, bundle_lock.clone(), mode_switch_tx, api.clone());

    // 2. Unix domain socket IPC server (`namo ask`, `namo inbox --release`)
    let rt_ipc = runtime.clone();
    let store_ipc = store.clone();
    let sock_path = ipc_socket.clone();
    let ipc_task = tokio::spawn(async move {
        if let Err(e) = serve_ipc(&sock_path, rt_ipc, store_ipc).await {
            error!("IPC server error: {e}");
        }
    });

    // 3. Durable wait + cron poller
    let trigger_task = tokio::spawn(run_trigger_poller(store.clone(), runtime.clone()));

    if let Some(origin) = switched_notify_chat {
        let cid = &origin.chat_id;
        let notice = format!(
            "✅ 已切回 `native` 模式（当前引擎：`{initial_engine}`），Namo 原生卡片与记忆已接管。"
        );
        let bundle = bundle_lock.read().await.clone();
        crate::orca::send_mode_notice(&api, &bundle, cid, &notice, false).await;
    }

    let rt_ev = runtime.clone();
    let dispatch_task = tokio::spawn(async move {
        while let Some(ev) = ev_rx.recv().await {
            rt_ev.clone().handle_raw_event(ev).await;
        }
    });

    // Wait for SIGINT / SIGTERM or live mode switch to Orca
    let exit_reason = tokio::select! {
        _ = tokio::signal::ctrl_c() => {
            info!("received SIGINT, shutting down namo");
            NativeExit::Shutdown
        }
        _ = sigterm_wait() => {
            info!("received SIGTERM, shutting down namo");
            NativeExit::Shutdown
        }
        Some((target, origin_chat_id)) = mode_switch_rx.recv() => {
            let resolved_origin = origin_chat_id.or(pending_mode_origin.lock().await.take());
            info!(target = %target, "agent.toml switched mode; closing native Feishu WS before mode transition");
            NativeExit::SwitchMode { target, origin: resolved_origin }
        }
        _ = dispatch_task => {
            NativeExit::Shutdown
        }
    };

    ws_task.abort();
    let _ = ws_task.await;
    ipc_task.abort();
    trigger_task.abort();

    runtime.begin_shutdown();
    runtime.wait_in_flight(std::time::Duration::from_secs(5)).await;

    let _ = std::fs::remove_file(&ipc_socket);
    Ok(exit_reason)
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

fn start_hot_reload_watcher(
    dir: std::path::PathBuf,
    bundle_lock: Arc<RwLock<AgentBundle>>,
    mode_switch_tx: mpsc::UnboundedSender<(AgentMode, Option<ModeOrigin>)>,
    api: FeishuApi,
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
            // Brief debounce for atomic editor saves
            tokio::time::sleep(std::time::Duration::from_millis(250)).await;
            while rx.try_recv().is_ok() {}
            match AgentBundle::load(&dir) {
                Ok(reloaded) => {
                    if reloaded.config.agent.mode != AgentMode::Native {
                        let _ = mode_switch_tx.send((reloaded.config.agent.mode, None));
                        break;
                    }
                    owner_alert::observe(&reloaded, &api, None, None, None);
                    *bundle_lock.write().await = reloaded;
                    info!(dir = %dir.display(), "hot-reloaded agent.toml / agent.md");
                }
                Err(e) => warn!("hot-reload skipped (invalid config): {e}"),
            }
        }
    });
    Some(watcher)
}

async fn serve_ipc(socket_path: &Path, rt: Arc<FeishuRuntime>, store: Store) -> Result<()> {
    let _ = std::fs::remove_file(socket_path);
    let listener = UnixListener::bind(socket_path)
        .with_context(|| format!("failed to bind IPC socket {}", socket_path.display()))?;
    loop {
        let (stream, _) = listener.accept().await?;
        let rt_c = rt.clone();
        let store_c = store.clone();
        tokio::spawn(async move {
            let _ = handle_ipc_conn(stream, rt_c, store_c).await;
        });
    }
}

async fn handle_ipc_conn(
    stream: UnixStream,
    rt: Arc<FeishuRuntime>,
    store: Store,
) -> Result<()> {
    let (read_half, mut write_half) = stream.into_split();
    let mut reader = BufReader::new(read_half);
    let mut line = String::new();
    reader.read_line(&mut line).await?;
    let req: IpcRequest = serde_json::from_str(line.trim())?;

    let resp = match req {
        IpcRequest::Ping => IpcResponse {
            ok: true,
            message: "pong".into(),
        },
        IpcRequest::Ask { prompt, chat_id } => {
            let target = chat_id.or_else(|| store.last_active_chat_id().ok().flatten());
            if let Some(cid) = target {
                tokio::spawn(async move {
                    let _ = rt.dispatch_synthetic_prompt(cid, prompt).await;
                });
                IpcResponse {
                    ok: true,
                    message: "dispatched async prompt to running daemon".into(),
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

pub async fn send_ipc(socket_path: &Path, req: &IpcRequest) -> Result<IpcResponse> {
    let mut stream = UnixStream::connect(socket_path)
        .await
        .with_context(|| format!("daemon is not running (socket {})", socket_path.display()))?;
    stream
        .write_all(format!("{}\n", serde_json::to_string(req)?).as_bytes())
        .await?;
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    reader.read_line(&mut line).await?;
    Ok(serde_json::from_str(line.trim())?)
}
