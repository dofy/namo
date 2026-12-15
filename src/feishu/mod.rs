pub mod api;
pub mod card;
pub mod ws;

use anyhow::Result;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::{Mutex, RwLock, Semaphore, mpsc};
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
}

impl FeishuRuntime {
    pub fn new(
        bundle: Arc<RwLock<AgentBundle>>,
        store: Store,
        api: FeishuApi,
        extra_allow_users: Vec<String>,
        concurrency: usize,
    ) -> Self {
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
        }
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

        while let Some(ev) = ev_rx.recv().await {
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
                handle
                    .update(&self.api, &card_cfg, &render_state, dirty_struct)
                    .await;
                last_flush = Instant::now();
                dirty_text = false;
                dirty_struct = false;
            }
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

        handle.finish(&self.api, &msg, &card_cfg, &render_state).await;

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
    ) {
        match self {
            Self::CardKit { card_id, seq } => {
                let final_card = build_card_json(cfg, st, false);
                *seq += 1;
                if let Err(e) = api.update_cardkit_card(card_id, &final_card, *seq).await {
                    warn!(card_id = %card_id, "final CardKit update failed ({e}), retrying once");
                    tokio::time::sleep(Duration::from_millis(250)).await;
                    *seq += 1;
                    if let Err(e2) = api.update_cardkit_card(card_id, &final_card, *seq).await {
                        warn!(card_id = %card_id, "final CardKit update retry failed: {e2}");
                    }
                }
                *seq += 1;
                if let Err(e) = api.set_cardkit_streaming(card_id, false, *seq).await {
                    warn!(card_id = %card_id, "failed to disable CardKit streaming mode: {e}");
                }
            }
            Self::Patch { message_id } => {
                let final_card = build_card_json(cfg, st, false);
                if let Ok(c) = serde_json::to_string(&final_card)
                    && let Err(e) = api.patch_message(message_id, &c).await
                {
                    warn!(message_id = %message_id, "final interactive card patch failed: {e}");
                }
            }
            Self::Plain => {
                let content = serde_json::to_string(&json!({
                    "zh_cn": { "content": [[{ "tag": "md", "text": st.body_markdown }]] }
                }))
                .unwrap();
                if msg.message_id.starts_with("namo_syn_") {
                    let _ = api
                        .send_message("chat_id", &msg.chat_id, "post", &content)
                        .await;
                } else {
                    let _ = api
                        .reply_message(&msg.message_id, "post", &content)
                        .await;
                }
            }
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
