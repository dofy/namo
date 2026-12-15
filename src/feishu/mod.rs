pub mod api;
pub mod card;
pub mod ws;

use anyhow::Result;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};
use tokio::sync::{Mutex, Notify, RwLock, Semaphore, mpsc, watch};
use tracing::{error, info, warn};

use crate::config::{AgentBundle, CardConfig, load_providers};
use crate::db::Store;
use crate::engine::{self, StreamEvent, ToolStepInfo, TurnRequest};
use crate::feishu::api::FeishuApi;
use crate::feishu::card::{BODY_ELEMENT_ID, CardPhase, CardRenderState, build_card_json};
use crate::memory::load_memory_context;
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
            shutdown_tx,
            in_flight: Arc::new(AtomicUsize::new(0)),
            in_flight_notify: Arc::new(Notify::new()),
        }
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
            || access.allow_chats.iter().any(|c| c == &msg.chat_id);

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
        if let Some(reply) = self.maybe_handle_slash_command(&msg.chat_id, trimmed).await {
            self.send_plain_reply(&msg, &reply).await?;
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

        let mut env_vars = EnvStore::open(&bundle.config.agent.id)
            .and_then(|s| s.resolve_all())
            .unwrap_or_default();
        env_vars.insert("NAMO_CHAT_ID".into(), msg.chat_id.clone());
        env_vars.insert("NAMO_AGENT_ID".into(), bundle.config.agent.id.clone());

        let mut system_prompt = bundle.persona_text.clone();
        let mem = load_memory_context(&bundle.memory_dir);
        if !mem.is_empty() {
            system_prompt.push_str("\n\n# Local Memory\n");
            system_prompt.push_str(&mem);
        }

        let mut prompt = msg.text.clone();
        if !msg.attachments.is_empty() {
            prompt.push_str("\n\n[Attached local files downloaded from Feishu]\n");
            for p in &msg.attachments {
                prompt.push_str(&format!("- {}\n", p.display()));
            }
        }

        let is_real_msg = !msg.message_id.starts_with("namo_syn_");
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
                StreamEvent::Init { model, .. } => {
                    if model.is_some() {
                        render_state.model_name = model;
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
                render_state.phase = CardPhase::Done;
                render_state.body_markdown = summary.text.clone();
                render_state.elapsed_ms = summary.duration_ms;
                render_state.tokens = summary.tokens;
                if let Some(sid) = &summary.session_id {
                    let _ = self
                        .store
                        .upsert_session(&msg.chat_id, &resolved_engine.name, sid);
                }
                let _ = self.store.record_message(
                    &format!("out_{}", uuid::Uuid::new_v4()),
                    &msg.chat_id,
                    &bundle.config.agent.id,
                    "out",
                    &summary.text,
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

    async fn maybe_handle_slash_command(&self, chat_id: &str, text: &str) -> Option<String> {
        let mut parts = text.split_whitespace();
        let cmd = parts.next()?;
        match cmd {
            "/reset" | "/new" => {
                let _ = self.store.clear_session(chat_id);
                Some("已重置当前会话上下文，下一条消息将开启全新对话。".into())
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
                            Some(format!("已将当前会话引擎切换为 `{}`（协议：{:?}）。", r.name, r.protocol))
                        }
                        Err(e) => Some(format!("切换失败：{e}")),
                    }
                } else {
                    let cur = self
                        .engine_overrides
                        .lock()
                        .await
                        .get(chat_id)
                        .cloned()
                        .unwrap_or_else(|| "默认".into());
                    Some(format!("当前会话引擎：`{cur}`。用法：`/engine agy|claude|codex|<custom>`"))
                }
            }
            "/model" => {
                if let Some(m) = parts.next() {
                    if m == "default" || m == "reset" {
                        self.model_overrides.lock().await.remove(chat_id);
                        Some("已恢复默认模型。".into())
                    } else {
                        self.model_overrides
                            .lock()
                            .await
                            .insert(chat_id.to_string(), m.to_string());
                        Some(format!("已设置当前会话模型为 `{m}`。"))
                    }
                } else {
                    Some("用法：`/model <model-name>` 或 `/model default`".into())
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
                let sess = self.store.get_session(chat_id).ok().flatten();
                let card = bundle
                    .config
                    .feishu
                    .as_ref()
                    .map(|f| format!("mode={}, theme={}, header={}, accent={}", f.card.mode, f.card.theme, f.card.header_style, f.card.accent))
                    .unwrap_or_else(|| "plain".into());
                let turns = sess.as_ref().map(|s| s.turns).unwrap_or(0);
                Some(format!(
                    "**{} 运行状态**\n- 引擎：`{}`\n- 当前会话轮数：`{}`\n- 卡片配置：`{}`\n- 工作目录：`{}`",
                    bundle.config.agent.display_name,
                    eng,
                    turns,
                    card,
                    bundle.effective_workdir().display()
                ))
            }
            _ => None,
        }
    }

    async fn send_plain_reply(&self, msg: &InboundMessage, markdown: &str) -> Result<()> {
        let content = serde_json::to_string(&json!({
            "zh_cn": { "content": [[{ "tag": "md", "text": markdown }]] }
        }))?;
        if msg.message_id.starts_with("namo_syn_") {
            self.api
                .send_message("chat_id", &msg.chat_id, "post", &content)
                .await?;
        } else {
            self.api
                .reply_message(&msg.message_id, "post", &content)
                .await?;
        }
        Ok(())
    }

    async fn parse_message_event(&self, ev: &Value) -> Option<InboundMessage> {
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
        let msg_type = msg.get("message_type").and_then(|x| x.as_str()).unwrap_or("text");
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
                let name = parsed.get("file_name").and_then(|x| x.as_str()).unwrap_or("file");
                format!("[用户发送了文件: {name}]")
            }
            "audio" => "[用户发送了一段语音]".to_string(),
            "media" => "[用户发送了一段视频]".to_string(),
            other => format!("[收到 {other} 类型消息]"),
        };

        let bot_oid = self.bot_open_id.read().await.clone();
        let mut mentions_bot = false;
        if let Some(mentions) = msg.get("mentions").and_then(|x| x.as_array()) {
            for m in mentions {
                let m_oid = m.pointer("/id/open_id").and_then(|x| x.as_str());
                if bot_oid.is_some() && m_oid == bot_oid.as_deref() {
                    mentions_bot = true;
                }
                if let Some(key) = m.get("key").and_then(|x| x.as_str()) {
                    text = text.replace(key, "").trim().to_string();
                }
            }
            if bot_oid.is_none() && !mentions.is_empty() {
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

enum CardDelivery {
    CardKit { card_id: String, seq: i64 },
    Patch { message_id: String },
    Plain,
}

impl CardDelivery {
    async fn start(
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

    async fn update(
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
                    let _ = api
                        .stream_cardkit_element(card_id, BODY_ELEMENT_ID, &st.body_markdown, *seq)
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

    async fn finish(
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
                            warn!(card_id = %card_id, "truncated CardKit update failed ({e}), falling back to plain post");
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
                            let mut notice_st = st.clone();
                            notice_st.steps.clear();
                            let (head, _) = split_markdown_head_tail(&st.body_markdown, 2_000);
                            notice_st.body_markdown = format!(
                                "{head}\n\n---\n*（卡片更新受限，完整回复已作为后续消息发送）*"
                            );
                            let notice_card = build_card_json(cfg, &notice_st, false);
                            *seq += 1;
                            let _ = api.update_cardkit_card(card_id, &notice_card, *seq).await;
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

async fn send_chunked_post_reply(api: &FeishuApi, msg: &InboundMessage, text: &str) -> Result<()> {
    const MAX_POST_CHUNK_BYTES: usize = 10_000;
    let chunks = split_utf8_chunks(text, MAX_POST_CHUNK_BYTES);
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

fn format_shutdown_interrupted_body(existing: &str) -> String {
    const NOTICE: &str = "⚠️ **服务正在重启或停止，本次回复已中断**，请稍后重试。";
    if existing.trim().is_empty() {
        NOTICE.to_string()
    } else {
        format!("{}\n\n---\n{NOTICE}", existing.trim_end())
    }
}

struct InFlightGuard {
    counter: Arc<AtomicUsize>,
    notify: Arc<Notify>,
}

impl InFlightGuard {
    fn new(counter: Arc<AtomicUsize>, notify: Arc<Notify>) -> Self {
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
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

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
}
