pub mod api;
pub mod card;
pub mod config_review;
pub mod ws;

use anyhow::Result;
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};
use tokio::sync::{Mutex, Notify, RwLock, Semaphore, mpsc, watch};
use tracing::{error, info, warn};

use crate::config::{AgentBundle, AgentMode, CardConfig, load_providers};
use crate::db::Store;
use crate::engine::{
    self, MAX_OUTBOUND_IMAGE_BYTES, OutboundImage, StreamEvent, ToolStepInfo, TurnRequest,
    canonical_or_self, decode_data_uri_image, image_ext_from_magic, is_supported_image_extension,
    list_dir_images_sorted,
};
use crate::feishu::api::FeishuApi;
use crate::feishu::card::{BODY_ELEMENT_ID, CardPhase, CardRenderState, build_card_json};
use crate::memory::load_memory_context;
use crate::orca::{
    BotTargetResolution, NlModeCommand, check_orca_readiness, format_bot_selection_help,
    parse_nl_mode_command, preview_orca_bot_target,
};
use crate::secrets::EnvStore;

#[derive(Debug, Clone)]
pub struct InboundMessage {
    pub message_id: String,
    pub chat_id: String,
    pub chat_type: String,
    pub sender_open_id: String,
    pub text: String,
    pub attachments: Vec<PathBuf>,
    pub mentions_bot: bool,
}

pub(crate) mod mode;
pub(crate) use mode::ModeOrigin;

pub(crate) fn message_time_ms(value: &Value) -> Option<u64> {
    value.as_u64().or_else(|| value.as_str()?.parse().ok())
}

fn is_edited(item: &Value) -> bool {
    // Feishu can flag delivery metadata as an edit (+93 ms observed). Allow
    // two seconds of delivery jitter, but require a coherent pair of times.
    const GRACE_MS: u64 = 2_000;
    match item.get("updated") {
        None | Some(Value::Bool(false)) => false,
        Some(Value::Bool(true)) => message_time_ms(&item["update_time"])
            .zip(message_time_ms(&item["create_time"]))
            .and_then(|(updated, created)| updated.checked_sub(created))
            .is_none_or(|elapsed| elapsed > GRACE_MS),
        _ => true,
    }
}

/// Strict extraction for app-wide transitions. Do not flatten a rich quote or
/// remove an arbitrary @mention as the ordinary conversation parser can do.
pub(crate) fn standalone_control_text(
    item: &Value,
    bot: Option<&str>,
    kind: &str,
    raw: &str,
) -> Option<String> {
    if item.get("deleted").is_some_and(|v| v != false)
        || is_edited(item)
        || ["parent_id", "root_id", "thread_id"]
            .iter()
            .any(|key| item.get(*key).is_some_and(|v| !v.is_null() && v != ""))
    {
        return None;
    }
    let body: Value = serde_json::from_str(raw).ok()?;
    let text = match kind {
        "text" => body["text"].as_str()?,
        "post" => {
            let body = body
                .get("zh_cn")
                .or_else(|| body.get("en_us"))
                .unwrap_or(&body);
            // Only a single plain paragraph, never a flattened quote, link or code block.
            let [line] = body["content"].as_array()?.as_slice() else {
                return None;
            };
            let [span] = line.as_array()?.as_slice() else {
                return None;
            };
            if body["title"].as_str().is_some_and(|t| !t.is_empty())
                || span["tag"] != "text"
                || span["style"].as_array().is_some_and(|s| !s.is_empty())
            {
                return None;
            }
            span["text"].as_str()?
        }
        _ => return None,
    }
    .trim();
    if text.is_empty() || text.contains(['\n', '\r', '`', '“', '”', '"', '「', '」', '?', '？'])
    {
        return None;
    }
    if text.starts_with("@_user_") || item["mentions"].as_array().is_some_and(|m| !m.is_empty()) {
        let [mention] = item["mentions"].as_array()?.as_slice() else {
            return None;
        };
        let key = mention["key"].as_str()?;
        if !key.starts_with("@_user_")
            || mention["id"]
                .as_str()
                .or_else(|| mention["id"]["open_id"].as_str())?
                != bot?
            || crate::orca::strip_leading_feishu_mentions(text) != text.strip_prefix(key)?.trim()
        {
            return None;
        }
    }
    Some(text.to_owned())
}

enum SlashAction {
    ReplyOnly(String),
    SwitchMode {
        target: AgentMode,
        bot_id_to_save: Option<String>,
    },
}

#[derive(Clone)]
pub struct FeishuRuntime {
    pub bundle: Arc<RwLock<AgentBundle>>,
    pub store: Store,
    pub api: FeishuApi,
    pub extra_allow_users: Vec<String>,
    pub bot_open_id: Arc<RwLock<Option<String>>>,
    pub chat_locks: Arc<Mutex<HashMap<String, Arc<Mutex<()>>>>>,
    pub concurrency_sem: Arc<Semaphore>,
    pub engine_overrides: Arc<Mutex<HashMap<String, String>>>,
    pub model_overrides: Arc<Mutex<HashMap<String, String>>>,
    pub mode_switch_tx: Option<mpsc::UnboundedSender<(AgentMode, Option<ModeOrigin>)>>,
    pub pending_mode_origin: Arc<Mutex<Option<ModeOrigin>>>,
    pub shutdown_tx: watch::Sender<bool>,
    pub in_flight: Arc<AtomicUsize>,
    pub in_flight_notify: Arc<Notify>,
}

impl FeishuRuntime {
    pub fn new(
        bundle: Arc<RwLock<AgentBundle>>,
        store: Store,
        api: FeishuApi,
        extra_allow_users: Vec<String>,
        concurrency: usize,
    ) -> Self {
        let (shutdown_tx, _) = watch::channel(false);
        Self {
            bundle,
            store,
            api,
            extra_allow_users,
            bot_open_id: Arc::new(RwLock::new(None)),
            chat_locks: Arc::new(Mutex::new(HashMap::new())),
            concurrency_sem: Arc::new(Semaphore::new(concurrency.max(1))),
            engine_overrides: Arc::new(Mutex::new(HashMap::new())),
            model_overrides: Arc::new(Mutex::new(HashMap::new())),
            mode_switch_tx: None,
            pending_mode_origin: Arc::new(Mutex::new(None)),
            shutdown_tx,
            in_flight: Arc::new(AtomicUsize::new(0)),
            in_flight_notify: Arc::new(Notify::new()),
        }
    }

    pub fn with_mode_switch(
        mut self,
        tx: mpsc::UnboundedSender<(AgentMode, Option<ModeOrigin>)>,
        pending_origin: Arc<Mutex<Option<ModeOrigin>>>,
    ) -> Self {
        self.mode_switch_tx = Some(tx);
        self.pending_mode_origin = pending_origin;
        self
    }

    pub fn begin_shutdown(&self) {
        let _ = self.shutdown_tx.send(true);
    }

    pub fn is_shutting_down(&self) -> bool {
        *self.shutdown_tx.borrow()
    }

    pub async fn wait_in_flight(&self, max_wait: Duration) {
        let active = self.in_flight.load(Ordering::SeqCst);
        if active == 0 {
            return;
        }
        info!(active, "waiting for in-flight Feishu turns to flush shutdown notice");
        let _ = tokio::time::timeout(max_wait, async {
            while self.in_flight.load(Ordering::SeqCst) > 0 {
                self.in_flight_notify.notified().await;
            }
        })
        .await;
    }

    pub async fn init_bot_identity(&self) {
        if let Ok(info) = self.api.get_bot_info().await
            && let Some(oid) = info.pointer("/bot/open_id").and_then(|x| x.as_str())
        {
            *self.bot_open_id.write().await = Some(oid.to_string());
            info!(bot_open_id = oid, "resolved Feishu bot open_id");
        }
    }

    pub async fn handle_raw_event(self: Arc<Self>, ev: Value) {
        let ev_type = ev
            .pointer("/header/event_type")
            .and_then(|x| x.as_str())
            .unwrap_or("");
        if ev_type != "im.message.receive_v1" {
            return;
        }
        let Some(mut msg) = self.parse_message_event(&ev).await else {
            return;
        };

        // Ignore bot's own messages
        if let Some(bot_id) = self.bot_open_id.read().await.as_deref()
            && msg.sender_open_id == bot_id
        {
            return;
        }

        let switch = mode::switches_mode(&msg.text, AgentMode::Native);
        if switch
            && !mode::is_control_event(&ev, &self.api, self.bot_open_id.read().await.as_deref())
        {
            return;
        }
        // Dedup by message_id immediately
        match self.store.record_message(
            &msg.message_id,
            &msg.chat_id,
            &msg.sender_open_id,
            "in",
            &msg.text,
        ) {
            Ok(false) => return, // duplicate redelivery
            Ok(true) => {}
            Err(_) if switch => return,
            Err(e) => warn!("failed to persist inbound message: {e}"),
        }

        // Access control check
        let bundle = self.bundle.read().await.clone();
        let access = &bundle.config.access;
        if msg.chat_type == "group" && access.require_mention_in_group && !msg.mentions_bot {
            return;
        }
        let allowed = access.allow_all
            || access.allow_users.iter().any(|u| u == &msg.sender_open_id)
            || self.extra_allow_users.iter().any(|u| u == &msg.sender_open_id)
            || access.allow_chats.iter().any(|c| c == &msg.chat_id)
            || (switch
                && mode::authorized_snapshot(
                    &msg,
                    &bundle,
                    &self.api,
                    &self.extra_allow_users,
                    None,
                )
                .await
                .is_some());

        if !allowed {
            warn!(
                sender = %msg.sender_open_id,
                chat = %msg.chat_id,
                chat_type = %msg.chat_type,
                "denied sender (not in allow_users/allow_chats)"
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

        // Download attachments if enabled
        if bundle
            .config
            .feishu
            .as_ref()
            .map(|f| f.download_attachments)
            .unwrap_or(true)
        {
            let downloaded = self.download_event_attachments(&ev, &msg.message_id, &bundle).await;
            msg.attachments = downloaded;
        }

        let rt = self.clone();
        tokio::spawn(async move {
            if let Err(e) = rt.process_authorized_message(msg).await {
                error!("failed to process Feishu message: {e}");
            }
        });
    }

    pub async fn dispatch_synthetic_prompt(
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

    async fn process_authorized_message(&self, msg: InboundMessage) -> Result<()> {
        // Per-chat lock preserves turn ordering in each conversation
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
        let _in_flight_guard = InFlightGuard::new(self.in_flight.clone(), self.in_flight_notify.clone());
        let mut shutdown_rx = self.shutdown_tx.subscribe();

        let trimmed = msg.text.trim();
        if mode::switches_mode(trimmed, AgentMode::Native)
            && self.authorized_mode_snapshot(&msg).await.is_none()
        {
            self.send_plain_reply(
                &msg,
                "切换模式影响整个应用，仅允许已配对机主或明确授权的用户发起。",
            )
            .await?;
            return Ok(());
        }
        if let Some(action) = self.maybe_handle_slash_command(&msg.chat_id, trimmed).await {
            match action {
                SlashAction::ReplyOnly(reply) => {
                    self.send_plain_reply(&msg, &reply).await?;
                }
                SlashAction::SwitchMode {
                    target,
                    bot_id_to_save,
                } => {
                    let Some((bundle, before)) = self.authorized_mode_snapshot(&msg).await else {
                        self.send_plain_reply(&msg, "权限或配置已变更，未切换模式。")
                            .await?;
                        return Ok(());
                    };
                    let origin = mode::prepare(
                        &msg,
                        &self.api,
                        &bundle,
                        before,
                        target,
                        bot_id_to_save.as_deref(),
                    )?;
                    let mut pending = self.pending_mode_origin.lock().await;
                    let Some(tx) = self.mode_switch_tx.as_ref() else {
                        return Ok(());
                    };
                    if pending.is_some() || self.is_shutting_down() {
                        return Ok(());
                    }
                    if tx.is_closed() || origin.apply(&msg.sender_open_id).is_err() {
                        drop(pending);
                        self.send_plain_reply(&msg, "切换失败，无法保存模式。")
                            .await?;
                        return Ok(());
                    }
                    if tx.send((target, Some(origin.clone()))).is_err() {
                        drop(pending);
                        origin.fail().await;
                        return Ok(());
                    }
                    *pending = Some(origin);
                }
            }
            return Ok(());
        }

        let bundle = self.bundle.read().await.clone();
        let card_cfg = bundle
            .config
            .feishu
            .as_ref()
            .map(|f| f.card.clone())
            .unwrap_or_default();

        let engine_name = {
            let map = self.engine_overrides.lock().await;
            map.get(&msg.chat_id)
                .cloned()
                .unwrap_or_else(|| bundle.config.agent.engine.clone())
        };
        let model_override = {
            let map = self.model_overrides.lock().await;
            map.get(&msg.chat_id)
                .cloned()
                .or_else(|| bundle.config.agent.model.clone())
        };

        let providers = load_providers().unwrap_or_default();
        let resolved_engine = engine::resolve_engine(&engine_name, &providers)?;

        let existing_session = self
            .store
            .get_session(&msg.chat_id)?
            .filter(|s| s.engine == resolved_engine.name)
            .map(|s| s.session_id);

        let is_real_msg = !msg.message_id.starts_with("namo_syn_");
        let outbox_dir = bundle
            .attachments_dir
            .join("outbox")
            .join(uuid::Uuid::new_v4().to_string());
        let _outbox_guard = OutboxGuard::create(outbox_dir.clone());

        let mut env_vars = EnvStore::open(&bundle.config.agent.id)
            .and_then(|s| s.resolve_all())
            .unwrap_or_default();
        env_vars.insert("NAMO_CHAT_ID".into(), msg.chat_id.clone());
        env_vars.insert("NAMO_CHAT_TYPE".into(), msg.chat_type.clone());
        if is_real_msg {
            env_vars.insert("NAMO_MESSAGE_ID".into(), msg.message_id.clone());
        }
        env_vars.insert("NAMO_SENDER_OPEN_ID".into(), msg.sender_open_id.clone());
        env_vars.insert("NAMO_AGENT_ID".into(), bundle.config.agent.id.clone());
        env_vars.insert(
            "NAMO_OUTBOX_DIR".into(),
            outbox_dir.to_string_lossy().to_string(),
        );

        let mut system_prompt = bundle.persona_text.clone();
        let mem = load_memory_context(&bundle.memory_dir);
        if !mem.is_empty() {
            system_prompt.push_str("\n\n# Local Memory\n");
            system_prompt.push_str(&mem);
        }
        system_prompt.push_str(&build_feishu_runtime_context(&msg, is_real_msg));

        let mut prompt = msg.text.clone();
        if !msg.attachments.is_empty() {
            prompt.push_str("\n\n[Attached local files downloaded from Feishu]\n");
            for p in &msg.attachments {
                prompt.push_str(&format!("- {}\n", p.display()));
            }
        }

        let reaction_id = if is_real_msg {
            self.api.add_reaction(&msg.message_id, "THINKING").await.ok().flatten()
        } else {
            None
        };

        let mut render_state = CardRenderState {
            display_name: bundle.config.agent.display_name.clone(),
            engine_name: resolved_engine.name.clone(),
            model_name: model_override.clone().or_else(|| resolved_engine.model.clone()),
            phase: CardPhase::Working,
            body_markdown: String::new(),
            thinking_preview: None,
            steps: Vec::new(),
            elapsed_ms: 0,
            tokens: None,
        };

        let mut handle = CardDelivery::start(&self.api, &msg, &card_cfg, &render_state).await;

        let req = TurnRequest {
            prompt,
            system_prompt: Some(system_prompt),
            session_id: existing_session,
            workdir: bundle.effective_workdir(),
            env: env_vars,
            extra_args: bundle.config.agent.extra_args.clone(),
            model_override,
            timeout_secs: bundle.config.agent.turn_timeout_secs,
        };

        let (ev_tx, mut ev_rx) = mpsc::unbounded_channel::<StreamEvent>();
        let started = Instant::now();
        let turn_handle = tokio::spawn({
            let eng = resolved_engine.clone();
            async move { engine::run_turn(&eng, req, ev_tx).await }
        });

        let throttle = Duration::from_millis(card_cfg.streaming_interval_ms.max(150));
        let mut last_flush = Instant::now();
        let mut dirty_text = false;
        let mut dirty_struct = false;
        let mut last_width_mode = card::resolve_width_mode(&card_cfg, &render_state);
        let mut interrupted_by_shutdown = false;
        let mut reported = None;

        loop {
            if *shutdown_rx.borrow() {
                interrupted_by_shutdown = true;
                break;
            }
            let maybe_ev = tokio::select! {
                biased;
                changed = shutdown_rx.changed() => {
                    if changed.is_ok() && *shutdown_rx.borrow() {
                        interrupted_by_shutdown = true;
                        break;
                    }
                    continue;
                }
                ev = ev_rx.recv() => ev,
            };
            let Some(ev) = maybe_ev else {
                break;
            };
            render_state.elapsed_ms = started.elapsed().as_millis() as u64;
            match ev {
                StreamEvent::Init { session_id, model } => {
                    if let Some(model) = model.filter(|m| !m.trim().is_empty()) {
                        render_state.model_name = Some(model.clone());
                        reported = Some((session_id, model));
                        dirty_struct = true;
                    }
                }
                StreamEvent::Thinking(t) => {
                    render_state.thinking_preview = Some(t);
                    dirty_struct = true;
                }
                StreamEvent::TextDelta(delta) => {
                    render_state.body_markdown.push_str(&delta);
                    dirty_text = true;
                }
                StreamEvent::ToolStep(step) => {
                    upsert_card_step(&mut render_state.steps, step);
                    dirty_struct = true;
                }
                StreamEvent::Done(summary) => {
                    render_state.phase = CardPhase::Done;
                    render_state.body_markdown = summary.text;
                    render_state.model_name = summary.model.or(render_state.model_name);
                    render_state.tokens = summary.tokens;
                    render_state.elapsed_ms = summary.duration_ms;
                    if !summary.steps.is_empty() {
                        render_state.steps = summary.steps;
                    }
                    break;
                }
                StreamEvent::Error(err) => {
                    render_state.phase = CardPhase::Error;
                    render_state.body_markdown = format!("**执行出错**\n\n```\n{err}\n```");
                    break;
                }
            }
            if last_flush.elapsed() >= throttle && (dirty_text || dirty_struct) {
                let next_width_mode = card::resolve_width_mode(&card_cfg, &render_state);
                if next_width_mode != last_width_mode {
                    dirty_struct = true;
                    last_width_mode = next_width_mode;
                }
                handle
                    .update(&self.api, &card_cfg, &render_state, dirty_struct)
                    .await;
                last_flush = Instant::now();
                dirty_text = false;
                dirty_struct = false;
            }
        }

        if interrupted_by_shutdown {
            turn_handle.abort();
            render_state.phase = CardPhase::Error;
            render_state.elapsed_ms = started.elapsed().as_millis() as u64;
            render_state.body_markdown =
                format_shutdown_interrupted_body(&render_state.body_markdown);
            info!(chat = %msg.chat_id, "daemon shutting down mid-turn, updating Feishu card to error notice");
            let _ = tokio::time::timeout(
                Duration::from_secs(4),
                handle.finish(&self.api, &msg, &card_cfg, &render_state),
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

        match turn_handle.await {
            Ok(Ok(summary)) => {
                let mut all_images = summary.generated_images.clone();
                for path in list_dir_images_sorted(&outbox_dir) {
                    all_images.push(OutboundImage::Path { path, alt: None });
                }
                let prepared_body = prepare_outbound_reply(
                    &self.api,
                    &summary.text,
                    &all_images,
                    &bundle.effective_workdir(),
                )
                .await;
                render_state.phase = CardPhase::Done;
                render_state.body_markdown = prepared_body;
                render_state.elapsed_ms = summary.duration_ms;
                render_state.tokens = summary.tokens;
                if let Some(sid) = &summary.session_id {
                    let model = reported
                        .as_ref()
                        .filter(|(init_sid, _)| init_sid.as_ref().is_none_or(|s| s == sid))
                        .map(|(_, model)| model.as_str());
                    let _ = self.store.upsert_session_model(
                        &msg.chat_id, &resolved_engine.name, sid, model,
                    );
                }
                let _ = self.store.record_message(
                    &format!("out_{}", uuid::Uuid::new_v4()),
                    &msg.chat_id,
                    &bundle.config.agent.id,
                    "out",
                    &render_state.body_markdown,
                );
            }
            Ok(Err(e)) => {
                render_state.phase = CardPhase::Error;
                if render_state.body_markdown.trim().is_empty() {
                    render_state.body_markdown = format!("**执行出错**\n\n```\n{e}\n```");
                }
            }
            Err(e) => {
                render_state.phase = CardPhase::Error;
                render_state.body_markdown = format!("**内部任务中断**\n\n```\n{e}\n```");
            }
        }

        if let Err(e) = handle.finish(&self.api, &msg, &card_cfg, &render_state).await {
            error!(chat = %msg.chat_id, "failed to deliver final Feishu reply: {e}");
        }

        if let Some(rid) = reaction_id {
            let _ = self.api.delete_reaction(&msg.message_id, &rid).await;
        }
        Ok(())
    }

    async fn maybe_handle_slash_command(&self, chat_id: &str, text: &str) -> Option<SlashAction> {
        let mut parts = text.split_whitespace();
        let cmd = parts.next()?;
        let ok = |reply: String| Some(SlashAction::ReplyOnly(reply));
        match cmd {
            "/reset" | "/new" => {
                let _ = self.store.clear_session(chat_id);
                ok("已重置当前会话上下文，下一条消息将开启全新对话。".into())
            }
            "/engine" => {
                if let Some(eng) = parts.next() {
                    let providers = load_providers().unwrap_or_default();
                    match engine::resolve_engine(eng, &providers) {
                        Ok(r) => {
                            self.engine_overrides
                                .lock()
                                .await
                                .insert(chat_id.to_string(), r.name.clone());
                            let _ = self.store.clear_session(chat_id);
                            ok(format!(
                                "已将当前会话引擎切换为 `{}`（协议：{:?}）。",
                                r.name, r.protocol
                            ))
                        }
                        Err(e) => ok(format!("切换失败：{e}")),
                    }
                } else {
                    let cur = self
                        .engine_overrides
                        .lock()
                        .await
                        .get(chat_id)
                        .cloned()
                        .unwrap_or_else(|| "默认".into());
                    ok(format!(
                        "当前会话引擎：`{cur}`。用法：`/engine agy|claude|codex|<custom>`"
                    ))
                }
            }
            "/model" => {
                if let Some(m) = parts.next() {
                    if m == "default" || m == "reset" {
                        self.model_overrides.lock().await.remove(chat_id);
                        ok("已恢复默认模型。".into())
                    } else {
                        self.model_overrides
                            .lock()
                            .await
                            .insert(chat_id.to_string(), m.to_string());
                        ok(format!("已设置当前会话模型为 `{m}`。"))
                    }
                } else {
                    ok("用法：`/model <model-name>` 或 `/model default`".into())
                }
            }
            "/mode" => {
                let arg = parts.next().map(|s| s.to_ascii_lowercase());
                match arg.as_deref() {
                    None | Some("status") => {
                        self.execute_native_mode_command(NlModeCommand::Status).await
                    }
                    Some("native") | Some("agent") => {
                        self.execute_native_mode_command(NlModeCommand::Switch {
                            target: AgentMode::Native,
                            bot_selector: None,
                        })
                        .await
                    }
                    Some("orca-hub") | Some("hub") => {
                        self.execute_native_mode_command(NlModeCommand::Switch {
                            target: AgentMode::OrcaHub,
                            bot_selector: None,
                        })
                        .await
                    }
                    Some("orca") => {
                        let bot_selector = parts.collect::<Vec<_>>().join(" ");
                        let bot_selector = (!bot_selector.trim().is_empty())
                            .then_some(bot_selector.trim().to_string());
                        self.execute_native_mode_command(NlModeCommand::Switch {
                            target: AgentMode::Orca,
                            bot_selector,
                        })
                        .await
                    }
                    Some(other) => ok(format!(
                        "未知模式 `{other}`。用法：`/mode native` | `/mode orca-hub` | `/mode orca [Bot名]`"
                    )),
                }
            }
            "/status" => {
                let bundle = self.bundle.read().await.clone();
                let eng = self
                    .engine_overrides
                    .lock()
                    .await
                    .get(chat_id)
                    .cloned()
                    .unwrap_or_else(|| bundle.config.agent.engine.clone());
                let providers = load_providers().unwrap_or_default();
                let resolved = engine::resolve_engine(&eng, &providers).ok();
                let eng = resolved.as_ref().map_or(eng.as_str(), |r| &r.name);
                let sess = self.store.get_session(chat_id).ok().flatten().filter(|s| s.engine == eng);
                let model = engine::model_status(
                    self.model_overrides.lock().await.get(chat_id).map(String::as_str),
                    bundle.config.agent.model.as_deref(),
                    resolved.as_ref().and_then(|r| r.model.as_deref()),
                    sess.as_ref().and_then(|s| s.reported_model.as_deref()),
                );
                let card = bundle
                    .config
                    .feishu
                    .as_ref()
                    .map(|f| {
                        format!(
                            "mode={}, theme={}, header={}, accent={}",
                            f.card.mode, f.card.theme, f.card.header_style, f.card.accent
                        )
                    })
                    .unwrap_or_else(|| "plain".into());
                let turns = sess.as_ref().map(|s| s.turns).unwrap_or(0);
                ok(format!(
                    "**{} 运行状态**\n- 模式：`native`（`/mode orca-hub` 或说「切到 orca-hub」进控制台，`/mode orca` 切 Orca 原生）\n- 引擎：`{}`\n- 模型：{model}\n- 当前会话轮数：`{}`\n- 卡片配置：`{}`\n- 工作目录：`{}`",
                    bundle.config.agent.display_name,
                    eng,
                    turns,
                    card,
                    bundle.effective_workdir().display()
                ))
            }
            _ => {
                if let Some(nl_cmd) = parse_nl_mode_command(text) {
                    return self.execute_native_mode_command(nl_cmd).await;
                }
                None
            }
        }
    }

    async fn authorized_mode_snapshot(
        &self,
        msg: &InboundMessage,
    ) -> Option<(AgentBundle, String)> {
        let bundle = self.bundle.read().await.clone();
        let raw = mode::authorized_snapshot(msg, &bundle, &self.api, &self.extra_allow_users, None)
            .await?;
        Some((bundle, raw))
    }

    async fn execute_native_mode_command(&self, cmd: NlModeCommand) -> Option<SlashAction> {
        let bundle = self.bundle.read().await.clone();
        let ok = |reply: String| Some(SlashAction::ReplyOnly(reply));
        match cmd {
            NlModeCommand::Status => {
                let readiness = check_orca_readiness(&bundle.config.orca).await;
                ok(format!(
                    "**当前模式：`native`**（Namo 原生卡片 / 记忆 / 多引擎）\n\
                     - 本机 Orca：{}\n\
                     - 用法：`/mode native` | `/mode orca-hub`（Orca 路由控制台）| `/mode orca [Bot名]`（也支持自然语言如「切到 orca-hub」）",
                    readiness.summary_line()
                ))
            }
            NlModeCommand::Switch {
                target: AgentMode::Native,
                ..
            } => ok("当前已是 `native` 模式。".into()),
            NlModeCommand::Switch {
                target: AgentMode::OrcaHub,
                ..
            } => {
                let readiness = check_orca_readiness(&bundle.config.orca).await;
                if !readiness.can_start() {
                    return ok(readiness.unavailable_message());
                }
                Some(SlashAction::SwitchMode {
                    target: AgentMode::OrcaHub,
                    bot_id_to_save: None,
                })
            }
            NlModeCommand::Switch {
                target: AgentMode::Orca,
                bot_selector,
            } => {
                let readiness = check_orca_readiness(&bundle.config.orca).await;
                if !readiness.can_start() {
                    return ok(readiness.unavailable_message());
                }
                let app_id = self.api.app_id();
                let mut bot_id_to_save: Option<String> = None;
                if let Ok(resolution) =
                    preview_orca_bot_target(&bundle, Some(app_id), bot_selector.as_deref()).await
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
                Some(SlashAction::SwitchMode {
                    target: AgentMode::Orca,
                    bot_id_to_save,
                })
            }
        }
    }

    async fn send_plain_reply(&self, msg: &InboundMessage, markdown: &str) -> Result<()> {
        send_plain_reply_to(&self.api, msg, markdown).await
    }

    async fn parse_message_event(&self, ev: &Value) -> Option<InboundMessage> {
        let bot_oid = self.bot_open_id.read().await.clone();
        parse_inbound_event(ev, bot_oid.as_deref())
    }

    async fn download_event_attachments(
        &self,
        ev: &Value,
        message_id: &str,
        bundle: &AgentBundle,
    ) -> Vec<PathBuf> {
        let mut out = Vec::new();
        let Some(msg) = ev.pointer("/event/message") else {
            return out;
        };
        let msg_type = msg.get("message_type").and_then(|x| x.as_str()).unwrap_or("");
        let raw_content = msg.get("content").and_then(|x| x.as_str()).unwrap_or("{}");
        let parsed: Value = serde_json::from_str(raw_content).unwrap_or_else(|_| json!({}));

        match msg_type {
            "image" => {
                if let Some(key) = parsed.get("image_key").and_then(|x| x.as_str()) {
                    let dest = bundle.attachments_dir.join(format!("{message_id}_{key}.png"));
                    if self.api.download_resource(message_id, key, "image", &dest).await.is_ok() {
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
                    if self.api.download_resource(message_id, key, "file", &dest).await.is_ok() {
                        out.push(dest);
                    }
                }
            }
            _ => {}
        }
        out
    }
}

pub(crate) async fn send_plain_reply_to(
    api: &FeishuApi,
    msg: &InboundMessage,
    markdown: &str,
) -> Result<()> {
    let content = serde_json::to_string(&json!({
        "zh_cn": { "content": [[{ "tag": "md", "text": markdown }]] }
    }))?;
    if msg.message_id.starts_with("namo_syn_") {
        api.send_message("chat_id", &msg.chat_id, "post", &content)
            .await?;
    } else {
        api.reply_message(&msg.message_id, "post", &content).await?;
    }
    Ok(())
}

pub(crate) fn parse_inbound_event(ev: &Value, bot_open_id: Option<&str>) -> Option<InboundMessage> {
    let msg = ev.pointer("/event/message")?;
    let message_id = msg.get("message_id")?.as_str()?.to_string();
    let chat_id = msg.get("chat_id")?.as_str()?.to_string();
    let chat_type = msg
        .get("chat_type")
        .and_then(|x| x.as_str())
        .unwrap_or("p2p")
        .to_string();
    let sender_open_id = ev
        .pointer("/event/sender/sender_id/open_id")
        .and_then(|x| x.as_str())
        .unwrap_or("")
        .to_string();
    let msg_type = msg
        .get("message_type")
        .and_then(|x| x.as_str())
        .unwrap_or("text");
    let raw_content = msg.get("content").and_then(|x| x.as_str()).unwrap_or("{}");
    let parsed: Value = serde_json::from_str(raw_content).unwrap_or_else(|_| json!({}));

    let mut text = match msg_type {
        "text" => parsed
            .get("text")
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .to_string(),
        "post" => extract_post_text(&parsed),
        "image" => "[用户发送了一张图片]".to_string(),
        "file" => {
            let name = parsed
                .get("file_name")
                .and_then(|x| x.as_str())
                .unwrap_or("file");
            format!("[用户发送了文件: {name}]")
        }
        "audio" => "[用户发送了一段语音]".to_string(),
        "media" => "[用户发送了一段视频]".to_string(),
        other => format!("[收到 {other} 类型消息]"),
    };

    let mut mentions_bot = false;
    if let Some(mentions) = msg.get("mentions").and_then(|x| x.as_array()) {
        for m in mentions {
            let m_oid = m.pointer("/id/open_id").and_then(|x| x.as_str());
            if bot_open_id.is_some() && m_oid == bot_open_id {
                mentions_bot = true;
            }
            if let Some(key) = m.get("key").and_then(|x| x.as_str()) {
                text = text.replace(key, "").trim().to_string();
            }
        }
        if bot_open_id.is_none() && !mentions.is_empty() {
            mentions_bot = true;
        }
    }

    Some(InboundMessage {
        message_id,
        chat_id,
        chat_type,
        sender_open_id,
        text,
        attachments: Vec::new(),
        mentions_bot,
    })
}

pub(crate) enum CardDelivery {
    CardKit { card_id: String, seq: i64 },
    Patch { message_id: String },
    Plain,
}

impl CardDelivery {
    pub(crate) async fn start(
        api: &FeishuApi,
        msg: &InboundMessage,
        cfg: &CardConfig,
        st: &CardRenderState,
    ) -> Self {
        if cfg.mode == "plain" {
            return Self::Plain;
        }
        if cfg.mode == "streaming" {
            let initial = build_card_json(cfg, st, true);
            match api.create_cardkit_card(&initial).await {
                Ok(card_id) => {
                    let card_ref = serde_json::to_string(&json!({
                        "type": "card",
                        "data": { "card_id": card_id }
                    }))
                    .unwrap();
                    let send_res = if msg.message_id.starts_with("namo_syn_") {
                        api.send_message("chat_id", &msg.chat_id, "interactive", &card_ref)
                            .await
                    } else {
                        api.reply_message(&msg.message_id, "interactive", &card_ref)
                            .await
                    };
                    if send_res.is_ok() {
                        return Self::CardKit { card_id, seq: 1 };
                    }
                }
                Err(e) => {
                    warn!("CardKit unavailable ({e}), falling back to interactive patch mode");
                }
            }
        }
        // Fallback to standard interactive message + PATCH
        let initial = build_card_json(cfg, st, false);
        let content = serde_json::to_string(&initial).unwrap();
        let res = if msg.message_id.starts_with("namo_syn_") {
            api.send_message("chat_id", &msg.chat_id, "interactive", &content)
                .await
        } else {
            api.reply_message(&msg.message_id, "interactive", &content)
                .await
        };
        match res {
            Ok(mid) if !mid.is_empty() => Self::Patch { message_id: mid },
            _ => Self::Plain,
        }
    }

    pub(crate) async fn update(
        &mut self,
        api: &FeishuApi,
        cfg: &CardConfig,
        st: &CardRenderState,
        structural_change: bool,
    ) {
        match self {
            Self::CardKit { card_id, seq } => {
                *seq += 1;
                if structural_change {
                    let card = build_card_json(cfg, st, true);
                    let _ = api.update_cardkit_card(card_id, &card, *seq).await;
                } else {
                    let safe_body = card::sanitize_card_markdown_for_feishu(&st.body_markdown);
                    let _ = api
                        .stream_cardkit_element(card_id, BODY_ELEMENT_ID, &safe_body, *seq)
                        .await;
                }
            }
            Self::Patch { message_id } => {
                let card = build_card_json(cfg, st, false);
                if let Ok(c) = serde_json::to_string(&card) {
                    let _ = api.patch_message(message_id, &c).await;
                }
            }
            Self::Plain => {}
        }
    }

    pub(crate) async fn finish(
        &mut self,
        api: &FeishuApi,
        msg: &InboundMessage,
        cfg: &CardConfig,
        st: &CardRenderState,
    ) -> Result<()> {
        const MAX_CARD_JSON_BYTES: usize = 26_000;
        const CARD_PREVIEW_BODY_BYTES: usize = 12_000;

        match self {
            Self::CardKit { card_id, seq } => {
                let final_card = build_card_json(cfg, st, false);
                let card_size = serde_json::to_vec(&final_card)
                    .map(|v| v.len())
                    .unwrap_or(0);

                let (delivered_full_in_card, remainder_to_send) = if card_size > MAX_CARD_JSON_BYTES {
                    warn!(
                        card_id = %card_id,
                        card_size,
                        "final CardKit payload exceeds safe limit, sending truncated card + chunked continuation"
                    );
                    let (head, tail) = split_markdown_head_tail(&st.body_markdown, CARD_PREVIEW_BODY_BYTES);
                    let mut compact_st = st.clone();
                    compact_st.steps.clear();
                    compact_st.body_markdown = if tail.is_empty() {
                        head.to_string()
                    } else {
                        format!("{head}\n\n---\n*（内容较长，后续内容已分段发送）*")
                    };
                    let compact_card = build_card_json(cfg, &compact_st, false);
                    *seq += 1;
                    match api.update_cardkit_card(card_id, &compact_card, *seq).await {
                        Ok(()) => (tail.is_empty(), tail.to_string()),
                        Err(e) => {
                            warn!(card_id = %card_id, "truncated CardKit update failed ({e}), degrading card and falling back to plain post");
                            degrade_cardkit_to_notice(api, card_id, seq, cfg, st).await;
                            (false, st.body_markdown.clone())
                        }
                    }
                } else {
                    *seq += 1;
                    let first = api.update_cardkit_card(card_id, &final_card, *seq).await;
                    let updated = match first {
                        Ok(()) => Ok(()),
                        Err(e) => {
                            warn!(card_id = %card_id, "final CardKit update failed ({e}), retrying once");
                            tokio::time::sleep(Duration::from_millis(250)).await;
                            *seq += 1;
                            api.update_cardkit_card(card_id, &final_card, *seq).await
                        }
                    };
                    match updated {
                        Ok(()) => (true, String::new()),
                        Err(e2) => {
                            warn!(
                                card_id = %card_id,
                                "final CardKit update failed after retry ({e2}), degrading card and delivering full reply as post"
                            );
                            degrade_cardkit_to_notice(api, card_id, seq, cfg, st).await;
                            (false, st.body_markdown.clone())
                        }
                    }
                };

                *seq += 1;
                if let Err(e) = api.set_cardkit_streaming(card_id, false, *seq).await {
                    warn!(card_id = %card_id, "failed to disable CardKit streaming mode: {e}");
                }

                if !delivered_full_in_card && !remainder_to_send.trim().is_empty() {
                    send_chunked_post_reply(api, msg, &remainder_to_send).await?;
                }
                Ok(())
            }
            Self::Patch { message_id } => {
                let final_card = build_card_json(cfg, st, false);
                let serialized = serde_json::to_string(&final_card)?;
                if serialized.len() <= MAX_CARD_JSON_BYTES {
                    if let Err(e) = api.patch_message(message_id, &serialized).await {
                        warn!(
                            message_id = %message_id,
                            "final interactive card patch failed ({e}), falling back to chunked post"
                        );
                        send_chunked_post_reply(api, msg, &st.body_markdown).await?;
                    }
                } else {
                    let (head, tail) = split_markdown_head_tail(&st.body_markdown, CARD_PREVIEW_BODY_BYTES);
                    let mut compact_st = st.clone();
                    compact_st.steps.clear();
                    compact_st.body_markdown = format!("{head}\n\n---\n*（内容较长，后续内容已分段发送）*");
                    if let Ok(c) = serde_json::to_string(&build_card_json(cfg, &compact_st, false)) {
                        let _ = api.patch_message(message_id, &c).await;
                    }
                    let fallback = if tail.is_empty() { &st.body_markdown } else { tail };
                    send_chunked_post_reply(api, msg, fallback).await?;
                }
                Ok(())
            }
            Self::Plain => send_chunked_post_reply(api, msg, &st.body_markdown).await,
        }
    }
}

async fn degrade_cardkit_to_notice(
    api: &FeishuApi,
    card_id: &str,
    seq: &mut i64,
    cfg: &CardConfig,
    st: &CardRenderState,
) {
    let mut notice_st = st.clone();
    notice_st.steps.clear();
    notice_st.thinking_preview = None;
    notice_st.body_markdown = "*（卡片内容受限，完整回复已作为后续消息发送）*".to_string();
    let notice_card = build_card_json(cfg, &notice_st, false);
    *seq += 1;
    if let Err(e) = api.update_cardkit_card(card_id, &notice_card, *seq).await {
        warn!(card_id = %card_id, "degraded notice CardKit update failed: {e}");
    }
}

fn build_feishu_runtime_context(msg: &InboundMessage, is_real_msg: bool) -> String {
    let send_hint = if is_real_msg {
        "`namo send --image <PATH> --reply-to \"$NAMO_MESSAGE_ID\"` (or `--chat \"$NAMO_CHAT_ID\"`)"
    } else {
        "`namo send --image <PATH> --chat \"$NAMO_CHAT_ID\"`"
    };
    format!(
        "\n\n# Feishu Runtime Context\n\
         - Current Feishu conversation: chat_type=`{}` (env: `$NAMO_CHAT_TYPE`, `$NAMO_CHAT_ID`, `$NAMO_SENDER_OPEN_ID`, `$NAMO_OUTBOX_DIR`{}).\n\
         - Your final reply is automatically delivered back to THIS SAME conversation (replying to the triggering message in groups or DMs). Never redirect a group reply to a private chat unless explicitly asked.\n\
         - Outbound images (all engines): include local image Markdown (`![alt](/abs/path.png)` or `[alt](file:///abs/path.png)`), base64 data URIs, save images to `$NAMO_OUTBOX_DIR`, or use built-in image generation — Namo automatically uploads them to Feishu and renders them inline in this conversation.\n\
         - If you explicitly need to push an extra image or notification via CLI, use {send_hint}. Never read Feishu credential files directly or hand-craft Feishu HTTP API calls.",
        msg.chat_type,
        if is_real_msg { ", `$NAMO_MESSAGE_ID`" } else { "" }
    )
}

/// Uploads local images (Markdown `![alt](path)`, `file://` image links, `$NAMO_OUTBOX_DIR`, and
/// engine-captured files) plus in-memory images (Markdown `data:image/...;base64,...` and multimodal
/// `OutboundImage::Bytes`), replacing them with Feishu `img_key`s. Invalid/missing/remote image
/// targets degrade to safe non-failing Feishu Markdown so CardKit never fails with `code=200570`.
pub async fn prepare_outbound_reply(
    api: &FeishuApi,
    markdown: &str,
    generated_images: &[OutboundImage],
    workdir: &Path,
) -> String {
    // 1. Collect candidate local file paths & inline data-URI images from markdown + generated_images
    let mut path_candidates: Vec<PathBuf> = Vec::new();
    let mut seen_paths: HashSet<PathBuf> = HashSet::new();
    let mut data_uri_candidates: Vec<(String, Vec<u8>, String)> = Vec::new();
    let mut seen_data_uris: HashSet<String> = HashSet::new();

    let _ = card::rewrite_markdown_images(markdown, |alt, dest| {
        if card::is_feishu_image_key(dest) || is_remote_url(dest) {
            return String::new();
        }
        if let Some(OutboundImage::Bytes {
            filename, bytes, ..
        }) = decode_data_uri_image(dest, Some(alt.to_string()))
        {
            if seen_data_uris.insert(dest.to_string()) {
                data_uri_candidates.push((dest.to_string(), bytes, filename));
            }
            return String::new();
        }
        if let Some(path) = resolve_local_image_path(dest, workdir)
            && is_supported_feishu_image(&path)
        {
            let canon = canonical_or_self(&path);
            if seen_paths.insert(canon) {
                path_candidates.push(path);
            }
        }
        String::new()
    });

    // Also inspect `[label](file:///.../image.png)` links commonly emitted by AGY / Claude Code
    let _ = card::rewrite_markdown_links(markdown, |_, dest, _| {
        if dest.trim().starts_with("file://")
            && let Some(path) = resolve_local_image_path(dest, workdir)
            && is_supported_feishu_image(&path)
        {
            let canon = canonical_or_self(&path);
            if seen_paths.insert(canon) {
                path_candidates.push(path);
            }
        }
        None
    });

    for img in generated_images {
        if let OutboundImage::Path { path, .. } = img
            && is_supported_feishu_image(path)
        {
            let canon = canonical_or_self(path);
            if seen_paths.insert(canon) {
                path_candidates.push(path.clone());
            }
        }
    }

    // 2. Upload unique local image files once
    let mut uploaded_paths: HashMap<PathBuf, String> = HashMap::new();
    for path in path_candidates {
        let canon = canonical_or_self(&path);
        match api.upload_image(&path).await {
            Ok(img_key) => {
                uploaded_paths.insert(canon, img_key);
            }
            Err(e) => {
                warn!(
                    path = %path.display(),
                    "failed to upload outbound image to Feishu: {e}"
                );
            }
        }
    }

    // 3. Upload inline data-URI images and in-memory OutboundImage::Bytes once (deduped by bytes)
    let mut uploaded_bytes: Vec<(Vec<u8>, String)> = Vec::new();
    let mut uploaded_data_uris: HashMap<String, String> = HashMap::new();
    for (uri, bytes, filename) in data_uri_candidates {
        if let Some((_, existing_key)) = uploaded_bytes.iter().find(|(b, _)| b == &bytes) {
            uploaded_data_uris.insert(uri, existing_key.clone());
            continue;
        }
        match api.upload_image_bytes(bytes.clone(), &filename).await {
            Ok(img_key) => {
                uploaded_bytes.push((bytes, img_key.clone()));
                uploaded_data_uris.insert(uri, img_key);
            }
            Err(e) => {
                warn!("failed to upload inline data-URI image to Feishu: {e}");
            }
        }
    }

    let mut embedded_bytes: Vec<Vec<u8>> = Vec::new();

    // 4. Rewrite Markdown `![alt](dest)` tokens with uploaded img_keys or safe fallbacks
    let mut embedded_canon: HashSet<PathBuf> = HashSet::new();
    let rewritten_imgs = card::rewrite_markdown_images(markdown, |alt, dest| {
        if card::is_feishu_image_key(dest) {
            return format!("![{alt}]({dest})");
        }
        if let Some(img_key) = uploaded_data_uris.get(dest) {
            if let Some(OutboundImage::Bytes { bytes, .. }) = decode_data_uri_image(dest, None)
                && !embedded_bytes.contains(&bytes)
            {
                embedded_bytes.push(bytes);
            }
            return format!("![{alt}]({img_key})");
        }
        if !is_remote_url(dest)
            && let Some(path) = resolve_local_image_path(dest, workdir)
        {
            let canon = canonical_or_self(&path);
            if let Some(img_key) = uploaded_paths.get(&canon) {
                embedded_canon.insert(canon);
                return format!("![{alt}]({img_key})");
            }
        }
        card::format_non_feishu_image_fallback(alt, dest)
    });

    // 5. Rewrite `[label](file:///.../image.png)` links into real Feishu images
    let mut trailing_linked: Vec<(PathBuf, String, String)> = Vec::new();
    let mut out = card::rewrite_markdown_links(&rewritten_imgs, |label, dest, standalone| {
        if !dest.trim().starts_with("file://") {
            return None;
        }
        let path = resolve_local_image_path(dest, workdir)?;
        let canon = canonical_or_self(&path);
        let img_key = uploaded_paths.get(&canon)?;
        let clean_label = label.trim();
        let alt = if clean_label.is_empty() {
            "生成图片".to_string()
        } else {
            clean_label.to_string()
        };
        if standalone {
            embedded_canon.insert(canon);
            Some(format!("![{alt}]({img_key})"))
        } else {
            trailing_linked.push((canon, alt, img_key.clone()));
            Some(clean_label.to_string())
        }
    });

    // 6. Append inline-linked local images & engine-generated images not yet embedded
    for (canon, alt, img_key) in trailing_linked {
        if embedded_canon.insert(canon) {
            append_feishu_image_markdown(&mut out, &alt, &img_key);
        }
    }

    for img in generated_images {
        match img {
            OutboundImage::Path { path, alt } => {
                let canon = canonical_or_self(path);
                if embedded_canon.contains(&canon) {
                    continue;
                }
                if let Some(img_key) = uploaded_paths.get(&canon) {
                    embedded_canon.insert(canon);
                    let label = alt.as_deref().filter(|s| !s.trim().is_empty()).unwrap_or("生成图片");
                    append_feishu_image_markdown(&mut out, label, img_key);
                }
            }
            OutboundImage::Bytes {
                filename,
                bytes,
                alt,
            } => {
                if bytes.is_empty() || bytes.len() > MAX_OUTBOUND_IMAGE_BYTES {
                    continue;
                }
                if embedded_bytes.contains(bytes) {
                    continue;
                }
                let img_key = if let Some((_, existing_key)) =
                    uploaded_bytes.iter().find(|(b, _)| b == bytes)
                {
                    Some(existing_key.clone())
                } else {
                    match api.upload_image_bytes(bytes.clone(), filename).await {
                        Ok(k) => {
                            uploaded_bytes.push((bytes.clone(), k.clone()));
                            Some(k)
                        }
                        Err(e) => {
                            warn!("failed to upload in-memory generated image to Feishu: {e}");
                            None
                        }
                    }
                };
                if let Some(key) = img_key {
                    embedded_bytes.push(bytes.clone());
                    let label = alt.as_deref().filter(|s| !s.trim().is_empty()).unwrap_or("生成图片");
                    append_feishu_image_markdown(&mut out, label, &key);
                }
            }
        }
    }

    out
}

fn append_feishu_image_markdown(out: &mut String, alt: &str, img_key: &str) {
    if !out.trim().is_empty() {
        out.push_str("\n\n");
    }
    out.push_str(&format!("![{alt}]({img_key})"));
}

fn is_remote_url(dest: &str) -> bool {
    let d = dest.trim();
    d.starts_with("http://") || d.starts_with("https://")
}

fn resolve_local_image_path(dest: &str, workdir: &Path) -> Option<PathBuf> {
    let trimmed = dest.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.starts_with("file://") {
        return url::Url::parse(trimmed).ok()?.to_file_path().ok();
    }
    if trimmed.starts_with("~/") {
        return Some(crate::config::expand_tilde(trimmed));
    }
    let p = Path::new(trimmed);
    if p.is_absolute() {
        Some(p.to_path_buf())
    } else {
        Some(workdir.join(p))
    }
}

fn is_supported_feishu_image(path: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() || meta.len() == 0 || meta.len() > MAX_OUTBOUND_IMAGE_BYTES as u64 {
        return false;
    }
    if is_supported_image_extension(path) {
        return true;
    }
    // Fallback to magic-byte sniffing for extensionless image files
    let Ok(mut f) = std::fs::File::open(path) else {
        return false;
    };
    let mut header = [0u8; 12];
    let Ok(n) = std::io::Read::read(&mut f, &mut header) else {
        return false;
    };
    image_ext_from_magic(&header[..n]).is_some()
}

struct OutboxGuard {
    dir: PathBuf,
}

impl OutboxGuard {
    fn create(dir: PathBuf) -> Self {
        let _ = std::fs::create_dir_all(&dir);
        Self { dir }
    }
}

impl Drop for OutboxGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

async fn send_chunked_post_reply(api: &FeishuApi, msg: &InboundMessage, text: &str) -> Result<()> {
    const MAX_POST_CHUNK_BYTES: usize = 10_000;
    let safe_text = card::sanitize_card_markdown_for_feishu(text);
    let chunks = split_utf8_chunks(&safe_text, MAX_POST_CHUNK_BYTES);
    for (idx, chunk) in chunks.iter().enumerate() {
        let content = serde_json::to_string(&json!({
            "zh_cn": { "content": [[{ "tag": "md", "text": chunk }]] }
        }))?;
        if idx == 0 && !msg.message_id.starts_with("namo_syn_") {
            api.reply_message(&msg.message_id, "post", &content).await?;
        } else {
            api.send_message("chat_id", &msg.chat_id, "post", &content)
                .await?;
        }
    }
    Ok(())
}

fn split_markdown_head_tail(s: &str, max_bytes: usize) -> (&str, &str) {
    if s.len() <= max_bytes {
        return (s, "");
    }
    let mut cut = max_bytes.min(s.len());
    while cut > 0 && !s.is_char_boundary(cut) {
        cut -= 1;
    }
    if let Some(nl) = s[..cut].rfind('\n')
        && nl > cut / 2
    {
        cut = nl;
    }
    (&s[..cut], s[cut..].trim_start_matches('\n'))
}

fn split_utf8_chunks(s: &str, max_bytes: usize) -> Vec<String> {
    if s.is_empty() {
        return vec!["（无输出）".to_string()];
    }
    let mut chunks = Vec::new();
    let mut rest = s;
    while !rest.is_empty() {
        if rest.len() <= max_bytes {
            chunks.push(rest.to_string());
            break;
        }
        let (head, tail) = split_markdown_head_tail(rest, max_bytes);
        if head.is_empty() {
            // Single char larger than max_bytes (defensive)
            let ch = rest.chars().next().unwrap();
            chunks.push(ch.to_string());
            rest = &rest[ch.len_utf8()..];
        } else {
            chunks.push(head.to_string());
            rest = tail;
        }
    }
    chunks
}

pub(crate) fn format_shutdown_interrupted_body(existing: &str) -> String {
    const NOTICE: &str = "⚠️ **服务正在重启或停止，本次回复已中断**，请稍后重试。";
    if existing.trim().is_empty() {
        NOTICE.to_string()
    } else {
        format!("{}\n\n---\n{NOTICE}", existing.trim_end())
    }
}

pub(crate) struct InFlightGuard {
    counter: Arc<AtomicUsize>,
    notify: Arc<Notify>,
}

impl InFlightGuard {
    pub(crate) fn new(counter: Arc<AtomicUsize>, notify: Arc<Notify>) -> Self {
        counter.fetch_add(1, Ordering::SeqCst);
        Self { counter, notify }
    }
}

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        if self.counter.fetch_sub(1, Ordering::SeqCst) == 1 {
            self.notify.notify_waiters();
        }
    }
}

fn upsert_card_step(steps: &mut Vec<ToolStepInfo>, step: ToolStepInfo) {
    if let Some(last) = steps.last_mut()
        && last.name == step.name
        && !last.done
    {
        last.done = step.done;
        if !step.summary.is_empty() {
            last.summary = step.summary;
        }
        if step.duration_ms.is_some() {
            last.duration_ms = step.duration_ms;
        }
        return;
    }
    steps.push(step);
}

fn extract_post_text(v: &Value) -> String {
    let mut parts = Vec::new();
    let root = v.get("zh_cn").or_else(|| v.get("en_us")).unwrap_or(v);
    if let Some(title) = root.get("title").and_then(|x| x.as_str())
        && !title.is_empty()
    {
        parts.push(title.to_string());
    }
    if let Some(lines) = root.get("content").and_then(|x| x.as_array()) {
        for line in lines {
            if let Some(items) = line.as_array() {
                let mut l = String::new();
                for item in items {
                    if let Some(t) = item.get("text").and_then(|x| x.as_str()) {
                        l.push_str(t);
                    }
                }
                if !l.trim().is_empty() {
                    parts.push(l);
                }
            }
        }
    }
    parts.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::FeishuCredentials;
    use base64::Engine as _;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    #[tokio::test]
    async fn native_status_respects_chat_overrides_reports_and_reset() {
        let mut f = crate::orca::fixture::Fixture::new().await;
        f.bundle.config.agent.mode = AgentMode::Native;
        f.bundle.config.agent.engine = "claude-code".into();
        f.bundle.config.agent.model = Some("configured".into());
        let rt = FeishuRuntime::new(
            Arc::new(RwLock::new(f.bundle.clone())),
            Store::open(&f.bundle.db_path).unwrap(),
            f.api.clone(),
            vec![],
            1,
        );
        let status = async |chat| {
            let Some(SlashAction::ReplyOnly(text)) = rt.maybe_handle_slash_command(chat, "/status").await else {
                panic!("missing /status reply");
            };
            assert!(!text.contains("sec_super_secret_value"));
            text
        };
        assert!(status("a").await.contains("configured (config)"));
        rt.maybe_handle_slash_command("a", "/engine codex").await;
        rt.maybe_handle_slash_command("a", "/model requested").await;
        assert!(status("a").await.contains("requested (override)"));
        rt.store.upsert_session_model("a", "codex", "sid", Some("actual")).unwrap();
        let text = status("a").await;
        assert!(text.contains("引擎：`codex`"));
        assert!(text.contains("actual (reported by engine) · requested (override)"));
        assert!(!status("b").await.contains("actual"));
        rt.maybe_handle_slash_command("a", "/model default").await;
        assert!(status("a").await.contains("actual (reported by engine) · configured (config)"));
        rt.maybe_handle_slash_command("a", "/reset").await;
        assert!(!status("a").await.contains("actual"));
        rt.bundle.write().await.config.agent.model = None;
        assert!(status("a").await.contains("unknown (engine default)"));
        assert_eq!(engine::model_status(None, None, Some("base"), None), "base (engine default)");
        assert_eq!(
            engine::model_status(None, None, Some("base"), Some("base")),
            "base (reported by engine, engine default)"
        );
    }

    #[test]
    fn control_text_allows_delivery_updates_but_not_late_or_unverifiable_edits() {
        let mut item = json!({"updated": true, "create_time": "10000"});
        let parse = |item: &Value| {
            standalone_control_text(item, None, "text", r#"{"text":"/bot Master"}"#)
        };
        assert_eq!(parse(&item), None);
        for at in [json!("10093"), json!(12000)] {
            item["update_time"] = at;
            assert_eq!(parse(&item).as_deref(), Some("/bot Master"));
        }
        for at in [json!("12001"), json!(9999), json!("bad"), Value::Null] {
            item["update_time"] = at;
            assert_eq!(parse(&item), None);
        }
        item["update_time"] = json!(10093);
        item["deleted"] = json!(true);
        assert_eq!(parse(&item), None);
    }

    #[test]
    fn splits_utf8_chunks_without_breaking_multibyte_chars() {
        let text = "第一行测试内容\n第二行测试内容\n第三行测试内容";
        let chunks = split_utf8_chunks(text, 24);
        assert!(chunks.len() >= 2);
        for c in &chunks {
            assert!(c.len() <= 24);
        }
        assert_eq!(chunks.join("\n"), text);
    }

    #[tokio::test]
    async fn cardkit_finish_falls_back_to_post_when_feishu_rejects_update() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let recorded = Arc::new(Mutex::new(Vec::<String>::new()));
        let rec_srv = recorded.clone();

        let srv = tokio::spawn(async move {
            for _ in 0..8 {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let mut buf = vec![0u8; 65536];
                let n = sock.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]).to_string();
                let first_line = req.lines().next().unwrap_or("").to_string();
                rec_srv.lock().await.push(first_line.clone());

                let body = if first_line.contains("/tenant_access_token/") {
                    r#"{"code":0,"tenant_access_token":"tok_test","expire":7200}"#
                } else if first_line.starts_with("PUT /open-apis/cardkit/v1/cards/") {
                    // Simulate Feishu rejecting CardKit full update with 200860
                    r#"{"code":200860,"msg":"card content too large"}"#
                } else if first_line.starts_with("PATCH /open-apis/cardkit/v1/cards/") {
                    r#"{"code":0}"#
                } else if first_line.contains("/open-apis/im/v1/messages/") {
                    r#"{"code":0,"data":{"message_id":"om_fallback"}}"#
                } else {
                    r#"{"code":0}"#
                };
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            }
        });

        let api = FeishuApi::new(
            format!("http://{addr}"),
            FeishuCredentials {
                app_id: "cli_test".into(),
                app_secret: "sec_test".into(),
                verification_token: None,
            },
        );
        let msg = InboundMessage {
            message_id: "om_in_1".into(),
            chat_id: "oc_test".into(),
            chat_type: "p2p".into(),
            sender_open_id: "ou_test".into(),
            text: "hi".into(),
            attachments: vec![],
            mentions_bot: true,
        };
        let cfg = CardConfig::default();
        let st = CardRenderState {
            display_name: "Namo".into(),
            engine_name: "codex".into(),
            model_name: None,
            phase: CardPhase::Done,
            body_markdown: "这是重要最终回复内容".into(),
            thinking_preview: None,
            steps: vec![],
            elapsed_ms: 1000,
            tokens: None,
        };
        let mut delivery = CardDelivery::CardKit {
            card_id: "card_123".into(),
            seq: 1,
        };
        delivery.finish(&api, &msg, &cfg, &st).await.unwrap();
        srv.abort();

        let calls = recorded.lock().await;
        assert!(calls.iter().any(|c| c.starts_with("PATCH /open-apis/cardkit/v1/cards/card_123/settings")));
        assert!(calls.iter().any(|c| c.starts_with("POST /open-apis/im/v1/messages/om_in_1/reply")));
    }

    #[test]
    fn shutdown_interrupted_body_preserves_partial_text_when_present() {
        let empty = format_shutdown_interrupted_body("");
        assert!(empty.contains("服务正在重启或停止"));
        let partial = format_shutdown_interrupted_body("已经输出了一半");
        assert!(partial.starts_with("已经输出了一半\n\n---\n"));
        assert!(partial.contains("服务正在重启或停止"));
    }

    #[tokio::test]
    async fn prepare_outbound_reply_uploads_local_markdown_and_generated_images_once() {
        let tmp = tempfile::tempdir().unwrap();
        let img_a = tmp.path().join("mic_a.png");
        let img_b = tmp.path().join("mic_b.png");
        let img_c = tmp.path().join("mic_c.png");
        let img_d = tmp.path().join("mic_d.png");
        let code_file = tmp.path().join("code.rs");
        std::fs::write(&img_a, b"\x89PNG\r\n\x1a\nfake-a").unwrap();
        std::fs::write(&img_b, b"\x89PNG\r\n\x1a\nfake-b").unwrap();
        std::fs::write(&img_c, b"\x89PNG\r\n\x1a\nfake-c").unwrap();
        std::fs::write(&img_d, b"\x89PNG\r\n\x1a\nfake-d").unwrap();
        std::fs::write(&code_file, b"fn main() {}").unwrap();

        let inline_png_bytes = b"\x89PNG\r\n\x1a\nfake-inline".to_vec();
        let inline_b64 = base64::engine::general_purpose::STANDARD.encode(&inline_png_bytes);
        let mem_only_bytes = b"\x89PNG\r\n\x1a\nfake-mem".to_vec();

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let upload_count = Arc::new(AtomicUsize::new(0));
        let upload_count_srv = upload_count.clone();

        let srv = tokio::spawn(async move {
            for _ in 0..16 {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let mut buf = vec![0u8; 65536];
                let n = sock.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]).to_string();
                let first_line = req.lines().next().unwrap_or("");
                let body = if first_line.contains("/tenant_access_token/") {
                    r#"{"code":0,"tenant_access_token":"tok_test","expire":7200}"#.to_string()
                } else if first_line.starts_with("POST /open-apis/im/v1/images") {
                    let idx = upload_count_srv.fetch_add(1, Ordering::SeqCst) + 1;
                    format!(r#"{{"code":0,"data":{{"image_key":"img_v3_mock_{idx}"}}}}"#)
                } else {
                    r#"{"code":0}"#.to_string()
                };
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            }
        });

        let api = FeishuApi::new(
            format!("http://{addr}"),
            FeishuCredentials {
                app_id: "cli_test".into(),
                app_secret: "sec_test".into(),
                verification_token: None,
            },
        );

        let url_c = url::Url::from_file_path(&img_c).unwrap();
        let url_d = url::Url::from_file_path(&img_d).unwrap();
        let url_code = url::Url::from_file_path(&code_file).unwrap();

        let md = format!(
            "说明\n\n\
             ![麦A]({})\n\n\
             已生成 [麦C]({url_c})，源码见 [code.rs]({url_code})。\n\n\
             [独立图D]({url_d})\n\n\
             ![内联图](data:image/png;base64,{inline_b64})\n\n\
             ![缺失](/nonexistent/no_such_image.png)\n\n\
             ![远端](https://example.com/a.png)\n\n\
             `![代码内]({})`",
            img_a.display(),
            img_a.display()
        );
        let prepared = prepare_outbound_reply(
            &api,
            &md,
            &[
                OutboundImage::Path {
                    path: img_a.clone(),
                    alt: None,
                },
                OutboundImage::Path {
                    path: img_b.clone(),
                    alt: Some("外部生成B".into()),
                },
                // Same bytes as inline data URI -> must NOT upload or append twice
                OutboundImage::Bytes {
                    filename: "dup.png".into(),
                    bytes: inline_png_bytes,
                    alt: None,
                },
                OutboundImage::Bytes {
                    filename: "mem.png".into(),
                    bytes: mem_only_bytes,
                    alt: Some("内存图".into()),
                },
            ],
            tmp.path(),
        )
        .await;
        srv.abort();

        // 6 distinct uploads: img_a, img_c, img_d, img_b, inline_png_bytes, mem_only_bytes
        assert_eq!(upload_count.load(Ordering::SeqCst), 6);
        assert!(prepared.contains("![麦A](img_v3_mock_1)"));
        assert_eq!(prepared.matches("img_v3_mock_1").count(), 1);
        // Inline file:// image link replaced with clean label + appended as standalone image
        assert!(prepared.contains("已生成 麦C，源码见 [code.rs](file://"));
        assert!(prepared.contains("![麦C](img_v3_mock_2)"));
        // Standalone file:// image link replaced in-place with markdown image
        assert!(prepared.contains("![独立图D](img_v3_mock_3)"));
        assert!(prepared.contains("![外部生成B](img_v3_mock_4)"));
        assert!(prepared.contains("![内联图](img_v3_mock_5)"));
        assert_eq!(prepared.matches("img_v3_mock_5").count(), 1);
        assert!(prepared.contains("![内存图](img_v3_mock_6)"));
        assert!(!prepared.contains("no_such_image.png"));
        assert!(prepared.contains("🖼 缺失"));
        assert!(prepared.contains("[🖼 远端](https://example.com/a.png)"));
        assert!(prepared.contains(&format!("`![代码内]({})`", img_a.display())));
    }

    #[tokio::test]
    async fn cardkit_degraded_notice_avoids_replaying_rejected_body_markdown() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let put_bodies = Arc::new(Mutex::new(Vec::<String>::new()));
        let put_bodies_srv = put_bodies.clone();

        let srv = tokio::spawn(async move {
            for _ in 0..8 {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let mut buf = vec![0u8; 65536];
                let n = sock.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]).to_string();
                let first_line = req.lines().next().unwrap_or("");
                let body = if first_line.contains("/tenant_access_token/") {
                    r#"{"code":0,"tenant_access_token":"tok_test","expire":7200}"#
                } else if first_line.starts_with("PUT /open-apis/cardkit/v1/cards/") {
                    put_bodies_srv.lock().await.push(req.clone());
                    if req.contains("REJECT_ME_PAYLOAD") {
                        r#"{"code":200570,"msg":"card contains invalid content"}"#
                    } else {
                        r#"{"code":0}"#
                    }
                } else {
                    r#"{"code":0,"data":{"message_id":"om_ok"}}"#
                };
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            }
        });

        let api = FeishuApi::new(
            format!("http://{addr}"),
            FeishuCredentials {
                app_id: "cli_test".into(),
                app_secret: "sec_test".into(),
                verification_token: None,
            },
        );
        let msg = InboundMessage {
            message_id: "om_in_2".into(),
            chat_id: "oc_group".into(),
            chat_type: "group".into(),
            sender_open_id: "ou_test".into(),
            text: "图呢？".into(),
            attachments: vec![],
            mentions_bot: true,
        };
        let cfg = CardConfig::default();
        let st = CardRenderState {
            display_name: "Namo".into(),
            engine_name: "codex".into(),
            model_name: None,
            phase: CardPhase::Done,
            body_markdown: "REJECT_ME_PAYLOAD 正文".into(),
            thinking_preview: None,
            steps: vec![],
            elapsed_ms: 1200,
            tokens: None,
        };
        let mut delivery = CardDelivery::CardKit {
            card_id: "card_456".into(),
            seq: 1,
        };
        delivery.finish(&api, &msg, &cfg, &st).await.unwrap();
        srv.abort();

        let puts = put_bodies.lock().await;
        // 1st attempt + 1 retry rejected, 3rd degraded notice card does NOT contain rejected body
        assert_eq!(puts.len(), 3);
        assert!(puts[0].contains("REJECT_ME_PAYLOAD"));
        assert!(puts[1].contains("REJECT_ME_PAYLOAD"));
        assert!(!puts[2].contains("REJECT_ME_PAYLOAD"));
        assert!(puts[2].contains("完整回复已作为后续消息发送"));
    }
}
