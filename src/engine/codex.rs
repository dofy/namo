use anyhow::{Context, Result, bail};
use serde_json::Value;
use std::process::Stdio;
use std::time::Instant;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::Command;
use tokio::sync::mpsc;

use super::stream_json::{truncate_chars, upsert_step};
use super::{ResolvedEngine, StreamEvent, ToolStepInfo, TurnRequest, TurnSummary, compose_prompt};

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
    let mut session_id = req.session_id.clone();
    let mut model = req.model_override.clone().or_else(|| engine.model.clone());
    let mut full_text = String::new();
    let mut total_tokens: Option<u64> = None;
    let mut steps: Vec<ToolStepInfo> = Vec::new();

    while let Ok(Some(line)) = lines.next_line().await {
        let trimmed = line.trim();
        if trimmed.is_empty() || !trimmed.starts_with('{') {
            continue;
        }
        let Ok(v) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };
        let ty = v.get("type").and_then(|x| x.as_str()).unwrap_or("");
        match ty {
            "thread.started" => {
                if let Some(tid) = v.get("thread_id").and_then(|x| x.as_str()) {
                    session_id = Some(tid.to_string());
                }
                if let Some(m) = v.get("model").and_then(|x| x.as_str()) {
                    model = Some(m.to_string());
                }
                let _ = tx.send(StreamEvent::Init {
                    session_id: session_id.clone(),
                    model: model.clone(),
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
                                if !full_text.is_empty() {
                                    full_text.push_str("\n\n");
                                }
                                full_text.push_str(text);
                                let _ = tx.send(StreamEvent::TextDelta(text.to_string()));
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
                            upsert_step(&mut steps, info.clone());
                            let _ = tx.send(StreamEvent::ToolStep(info));
                        }
                        _ => {}
                    }
                }
            }
            "turn.completed" => {
                if let Some(u) = v.get("usage") {
                    let inp = u.get("input_tokens").and_then(|x| x.as_u64()).unwrap_or(0);
                    let out = u.get("output_tokens").and_then(|x| x.as_u64()).unwrap_or(0);
                    total_tokens = Some(inp + out);
                }
            }
            _ => {}
        }
    }

    let status = child.wait().await?;
    let err_out = stderr_task.await.unwrap_or_default();
    if !status.success() && full_text.trim().is_empty() {
        let msg = format!("codex exited with {}: {}", status, err_out.trim());
        let _ = tx.send(StreamEvent::Error(msg.clone()));
        bail!("{msg}");
    }

    let summary = TurnSummary {
        text: full_text.trim().to_string(),
        session_id,
        model: model.or_else(|| Some("codex".into())),
        tokens: total_tokens,
        duration_ms: started.elapsed().as_millis() as u64,
        steps,
    };
    let _ = tx.send(StreamEvent::Done(summary.clone()));
    Ok(summary)
}
