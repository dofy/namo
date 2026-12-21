use anyhow::{Context, Result, bail};
use serde_json::Value;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Instant;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::Command;
use tokio::sync::mpsc;

use crate::config::expand_tilde;

use super::stream_json::{truncate_chars, upsert_step};
use super::{
    OutboundImage, ResolvedEngine, StreamEvent, ToolStepInfo, TurnRequest, TurnSummary,
    canonical_or_self, compose_prompt, is_supported_image_extension, list_dir_images_sorted,
};

#[derive(Default)]
struct CodexParseState {
    session_id: Option<String>,
    model: Option<String>,
    final_text: String,
    commentary_text: String,
    total_tokens: Option<u64>,
    steps: Vec<ToolStepInfo>,
    event_images: Vec<PathBuf>,
}

impl CodexParseState {
    fn resolved_text(&self) -> String {
        if !self.final_text.trim().is_empty() {
            self.final_text.trim().to_string()
        } else {
            self.commentary_text.trim().to_string()
        }
    }

    fn has_any_text(&self) -> bool {
        !self.final_text.trim().is_empty() || !self.commentary_text.trim().is_empty()
    }
}

pub async fn run_codex(
    engine: &ResolvedEngine,
    req: TurnRequest,
    tx: mpsc::UnboundedSender<StreamEvent>,
) -> Result<TurnSummary> {
    let started = Instant::now();
    let prompt = compose_prompt(
        req.system_prompt.as_deref(),
        &req.prompt,
        req.session_id.is_some(),
    );

    let codex_home = resolve_codex_home(engine, &req);
    let initial_session_id = req.session_id.clone();
    let pre_existing_images: HashSet<PathBuf> = match (codex_home.as_deref(), initial_session_id.as_deref()) {
        (Some(home), Some(sid)) => list_dir_images_sorted(&home.join("generated_images").join(sid))
            .into_iter()
            .map(|p| canonical_or_self(&p))
            .collect(),
        _ => HashSet::new(),
    };

    let mut cmd = Command::new(&engine.command);
    cmd.kill_on_drop(true);
    cmd.current_dir(&req.workdir);
    cmd.arg("exec");
    if let Some(sid) = &req.session_id {
        cmd.arg("resume").arg(sid);
    }
    cmd.arg("--skip-git-repo-check")
        .arg("--dangerously-bypass-approvals-and-sandbox")
        .arg("--json");
    if let Some(model) = req.model_override.as_ref().or(engine.model.as_ref()) {
        cmd.arg("--model").arg(model);
    }
    for a in &engine.extra_args {
        cmd.arg(a);
    }
    for a in &req.extra_args {
        cmd.arg(a);
    }
    cmd.arg(&prompt);

    for (k, v) in &engine.env {
        cmd.env(k, v);
    }
    for (k, v) in &req.env {
        cmd.env(k, v);
    }
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let mut child = cmd
        .spawn()
        .with_context(|| format!("failed to spawn `{}`", engine.command))?;
    let stdout = child.stdout.take().context("missing codex stdout")?;
    let stderr = child.stderr.take().context("missing codex stderr")?;

    let stderr_task = tokio::spawn(async move {
        let mut reader = BufReader::new(stderr).lines();
        let mut buf = String::new();
        while let Ok(Some(line)) = reader.next_line().await {
            if buf.len() < 4096 {
                buf.push_str(&line);
                buf.push('\n');
            }
        }
        buf
    });

    let mut lines = BufReader::new(stdout).lines();
    let mut state = CodexParseState {
        session_id: req.session_id.clone(),
        model: req.model_override.clone().or_else(|| engine.model.clone()),
        ..Default::default()
    };

    while let Ok(Some(line)) = lines.next_line().await {
        let trimmed = line.trim();
        if trimmed.is_empty() || !trimmed.starts_with('{') {
            continue;
        }
        let Ok(v) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };
        process_codex_event(&v, &mut state, &tx);
    }

    let status = child.wait().await?;
    let err_out = stderr_task.await.unwrap_or_default();
    if !status.success() && !state.has_any_text() {
        let msg = format!("codex exited with {}: {}", status, err_out.trim());
        let _ = tx.send(StreamEvent::Error(msg.clone()));
        bail!("{msg}");
    }

    let generated_images = collect_new_generated_images(
        codex_home.as_deref(),
        initial_session_id.as_deref(),
        state.session_id.as_deref(),
        &pre_existing_images,
        &state.event_images,
    )
    .into_iter()
    .map(|path| OutboundImage::Path { path, alt: None })
    .collect();

    let summary = TurnSummary {
        text: state.resolved_text(),
        session_id: state.session_id,
        model: state.model.or_else(|| Some("codex".into())),
        tokens: state.total_tokens,
        duration_ms: started.elapsed().as_millis() as u64,
        steps: state.steps,
        generated_images,
    };
    let _ = tx.send(StreamEvent::Done(summary.clone()));
    Ok(summary)
}

fn process_codex_event(
    v: &Value,
    state: &mut CodexParseState,
    tx: &mpsc::UnboundedSender<StreamEvent>,
) {
    let ty = v.get("type").and_then(|x| x.as_str()).unwrap_or("");
    match ty {
        "thread.started" => {
            if let Some(tid) = v.get("thread_id").and_then(|x| x.as_str()) {
                state.session_id = Some(tid.to_string());
            }
            if let Some(m) = v.get("model").and_then(|x| x.as_str()) {
                state.model = Some(m.to_string());
            }
            let _ = tx.send(StreamEvent::Init {
                session_id: state.session_id.clone(),
                model: v["model"].as_str().map(String::from),
            });
        }
        "item.started" | "item.completed" => {
            if let Some(item) = v.get("item") {
                let itype = item.get("type").and_then(|x| x.as_str()).unwrap_or("");
                match itype {
                    "agent_message" => {
                        if let Some(text) = item.get("text").and_then(|x| x.as_str())
                            && ty == "item.completed"
                        {
                            let phase = item.get("phase").and_then(|x| x.as_str());
                            if phase == Some("commentary") {
                                if !state.commentary_text.is_empty() {
                                    state.commentary_text.push_str("\n\n");
                                }
                                state.commentary_text.push_str(text);
                                let _ = tx.send(StreamEvent::Thinking(text.to_string()));
                            } else {
                                let delta = if state.final_text.is_empty() {
                                    text.to_string()
                                } else {
                                    format!("\n\n{text}")
                                };
                                state.final_text.push_str(&delta);
                                let _ = tx.send(StreamEvent::TextDelta(delta));
                            }
                        }
                    }
                    "reasoning" => {
                        if let Some(text) = item.get("text").and_then(|x| x.as_str()) {
                            let _ = tx.send(StreamEvent::Thinking(text.to_string()));
                        }
                    }
                    "command_execution" => {
                        let command = item
                            .get("command")
                            .and_then(|x| x.as_str())
                            .unwrap_or("")
                            .to_string();
                        let info = ToolStepInfo {
                            name: "shell".into(),
                            summary: truncate_chars(&command, 80),
                            done: ty == "item.completed",
                            duration_ms: None,
                        };
                        upsert_step(&mut state.steps, info.clone());
                        let _ = tx.send(StreamEvent::ToolStep(info));
                    }
                    "image_generation" | "image_generation_call" | "extension" => {
                        let is_img_gen = itype != "extension"
                            || item
                                .get("kind")
                                .and_then(|x| x.as_str())
                                .is_some_and(|k| k.contains("image_gen"));
                        if is_img_gen {
                            let prompt_preview = item
                                .get("revised_prompt")
                                .or_else(|| item.get("revisedPrompt"))
                                .or_else(|| item.get("prompt"))
                                .and_then(|x| x.as_str())
                                .unwrap_or("");
                            let info = ToolStepInfo {
                                name: "image_gen".into(),
                                summary: truncate_chars(prompt_preview, 80),
                                done: ty == "item.completed",
                                duration_ms: None,
                            };
                            upsert_step(&mut state.steps, info.clone());
                            let _ = tx.send(StreamEvent::ToolStep(info));

                            if ty == "item.completed"
                                && let Some(p) = item
                                    .get("path")
                                    .or_else(|| item.get("file_path"))
                                    .and_then(|x| x.as_str())
                            {
                                state.event_images.push(PathBuf::from(p));
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
        "turn.completed" => {
            if let Some(u) = v.get("usage") {
                let inp = u.get("input_tokens").and_then(|x| x.as_u64()).unwrap_or(0);
                let out = u.get("output_tokens").and_then(|x| x.as_u64()).unwrap_or(0);
                state.total_tokens = Some(inp + out);
            }
        }
        _ => {}
    }
}

fn resolve_codex_home(engine: &ResolvedEngine, req: &TurnRequest) -> Option<PathBuf> {
    if let Some(v) = req
        .env
        .get("CODEX_HOME")
        .or_else(|| engine.env.get("CODEX_HOME"))
        .map(String::as_str)
        .filter(|s| !s.trim().is_empty())
    {
        return Some(expand_tilde(v));
    }
    if let Ok(v) = std::env::var("CODEX_HOME")
        && !v.trim().is_empty()
    {
        return Some(expand_tilde(&v));
    }
    dirs::home_dir().map(|h| h.join(".codex"))
}

fn collect_new_generated_images(
    codex_home: Option<&Path>,
    initial_session_id: Option<&str>,
    final_session_id: Option<&str>,
    pre_existing: &HashSet<PathBuf>,
    event_images: &[PathBuf],
) -> Vec<PathBuf> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();

    for p in event_images {
        if p.is_file() && is_supported_image_extension(p) {
            let canon = canonical_or_self(p);
            if seen.insert(canon) {
                out.push(p.clone());
            }
        }
    }

    if let (Some(home), Some(sid)) = (codex_home, final_session_id) {
        let same_session = initial_session_id == Some(sid);
        for path in list_dir_images_sorted(&home.join("generated_images").join(sid)) {
            let canon = canonical_or_self(&path);
            if same_session && pre_existing.contains(&canon) {
                continue;
            }
            if seen.insert(canon) {
                out.push(path);
            }
        }
    }

    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn init_reports_only_a_model_supplied_by_the_engine() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut state = CodexParseState {
            model: Some("requested".into()),
            ..Default::default()
        };
        for model in [None, Some("actual")] {
            process_codex_event(
                &json!({"type":"thread.started", "thread_id":"session", "model":model}),
                &mut state,
                &tx,
            );
            let StreamEvent::Init { model: reported, .. } = rx.try_recv().unwrap() else {
                panic!("expected Init");
            };
            assert_eq!(reported.as_deref(), model);
        }
    }

    #[test]
    fn separates_codex_commentary_from_final_answer() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut state = CodexParseState::default();

        process_codex_event(
            &json!({
                "type": "item.completed",
                "item": {
                    "type": "agent_message",
                    "phase": "commentary",
                    "text": "我先查聊天记录。"
                }
            }),
            &mut state,
            &tx,
        );
        process_codex_event(
            &json!({
                "type": "item.completed",
                "item": {
                    "type": "agent_message",
                    "phase": "final_answer",
                    "text": "画好了，结果如下。"
                }
            }),
            &mut state,
            &tx,
        );

        assert_eq!(state.resolved_text(), "画好了，结果如下。");
        assert!(matches!(rx.try_recv(), Ok(StreamEvent::Thinking(ref s)) if s == "我先查聊天记录。"));
        assert!(matches!(rx.try_recv(), Ok(StreamEvent::TextDelta(ref s)) if s == "画好了，结果如下。"));
    }

    #[test]
    fn falls_back_to_commentary_when_no_final_answer_emitted() {
        let (tx, _rx) = mpsc::unbounded_channel();
        let mut state = CodexParseState::default();

        process_codex_event(
            &json!({
                "type": "item.completed",
                "item": {
                    "type": "agent_message",
                    "phase": "commentary",
                    "text": "只有过程播报。"
                }
            }),
            &mut state,
            &tx,
        );
        assert_eq!(state.resolved_text(), "只有过程播报。");
    }

    #[test]
    fn unphased_agent_messages_still_concatenate() {
        let (tx, _rx) = mpsc::unbounded_channel();
        let mut state = CodexParseState::default();

        for part in ["第一段", "第二段"] {
            process_codex_event(
                &json!({
                    "type": "item.completed",
                    "item": { "type": "agent_message", "text": part }
                }),
                &mut state,
                &tx,
            );
        }
        assert_eq!(state.resolved_text(), "第一段\n\n第二段");
    }

    #[test]
    fn collects_only_newly_generated_images_for_resumed_session() {
        let tmp = tempfile::tempdir().unwrap();
        let img_dir = tmp.path().join("generated_images").join("thread-1");
        std::fs::create_dir_all(&img_dir).unwrap();

        let old_img = img_dir.join("old.png");
        std::fs::write(&old_img, b"\x89PNG\r\n\x1a\n").unwrap();
        let pre: HashSet<PathBuf> = list_dir_images_sorted(&img_dir)
            .into_iter()
            .map(|p| canonical_or_self(&p))
            .collect();

        let new_img = img_dir.join("new.png");
        std::fs::write(&new_img, b"\x89PNG\r\n\x1a\n").unwrap();

        let found = collect_new_generated_images(
            Some(tmp.path()),
            Some("thread-1"),
            Some("thread-1"),
            &pre,
            &[],
        );
        assert_eq!(found, vec![new_img]);

        // Brand new session captures all images in its new directory
        let fresh = collect_new_generated_images(
            Some(tmp.path()),
            None,
            Some("thread-1"),
            &HashSet::new(),
            &[],
        );
        assert_eq!(fresh.len(), 2);
    }
}
