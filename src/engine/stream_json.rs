use anyhow::{Context, Result, bail};
use serde_json::Value;
use std::process::Stdio;
use std::time::Instant;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::Command;
use tokio::sync::mpsc;

use super::{ResolvedEngine, StreamEvent, ToolStepInfo, TurnRequest, TurnSummary, compose_prompt};

pub async fn run_agy(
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
    cmd.arg("--dangerously-skip-permissions");
    cmd.arg("--output-format").arg("stream-json");
    if let Some(sid) = &req.session_id {
        cmd.arg("--conversation").arg(sid);
    }
    if let Some(model) = req.model_override.as_ref().or(engine.model.as_ref()) {
        cmd.arg("--model").arg(model);
    }
    for a in &engine.extra_args {
        cmd.arg(a);
    }
    for a in &req.extra_args {
        cmd.arg(a);
    }
    // Note: agy requires `-p=<prompt>` or `-p <prompt>` AFTER other flags!
    cmd.arg("-p").arg(&prompt);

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
    let stdout = child.stdout.take().context("missing agy stdout")?;
    let stderr = child.stderr.take().context("missing agy stderr")?;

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
    let mut final_response: Option<String> = None;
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
        let ev = v.get("event").and_then(|x| x.as_str()).unwrap_or("");
        match ev {
            "init" => {
                if let Some(cid) = v.get("conversation_id").and_then(|x| x.as_str()) {
                    session_id = Some(cid.to_string());
                }
                let _ = tx.send(StreamEvent::Init {
                    session_id: session_id.clone(),
                    model: model.clone(),
                });
            }
            "step_update" => {
                if let Some(su) = v.get("step_update") {
                    if let Some(cid) = su.get("conversation_id").and_then(|x| x.as_str()) {
                        session_id = Some(cid.to_string());
                    }
                    let stype = su.get("step_type").and_then(|x| x.as_str()).unwrap_or("");
                    let state = su.get("state").and_then(|x| x.as_str()).unwrap_or("");
                    if let Some(td) = su.get("thinking_delta").and_then(|x| x.as_str())
                        && !td.is_empty()
                    {
                        let _ = tx.send(StreamEvent::Thinking(td.to_string()));
                    }
                    if let Some(delta) = su.get("text_delta").and_then(|x| x.as_str())
                        && !delta.is_empty()
                    {
                        full_text.push_str(delta);
                        let _ = tx.send(StreamEvent::TextDelta(delta.to_string()));
                    }
                    if stype != "user_input" && stype != "agent_response" && !stype.is_empty() {
                        let name = su
                            .get("tool_name")
                            .or_else(|| su.get("name"))
                            .and_then(|x| x.as_str())
                            .unwrap_or(stype)
                            .to_string();
                        let summary = su
                            .get("summary")
                            .or_else(|| su.get("command"))
                            .or_else(|| su.get("title"))
                            .and_then(|x| x.as_str())
                            .unwrap_or("")
                            .to_string();
                        let duration_ms = su
                            .get("duration_seconds")
                            .and_then(|x| x.as_f64())
                            .map(|s| (s * 1000.0) as u64);
                        let info = ToolStepInfo {
                            name,
                            summary,
                            done: state == "DONE",
                            duration_ms,
                        };
                        upsert_step(&mut steps, info.clone());
                        let _ = tx.send(StreamEvent::ToolStep(info));
                    }
                    if let Some(tok) = su
                        .get("usage")
                        .and_then(|u| u.get("total_tokens"))
                        .and_then(|x| x.as_u64())
                    {
                        total_tokens = Some(tok);
                    }
                }
            }
            "result" => {
                if let Some(res) = v.get("result") {
                    if let Some(cid) = res.get("conversation_id").and_then(|x| x.as_str()) {
                        session_id = Some(cid.to_string());
                    }
                    if let Some(r) = res.get("response").and_then(|x| x.as_str())
                        && !r.trim().is_empty()
                    {
                        final_response = Some(r.to_string());
                    }
                    if let Some(m) = res.get("model").and_then(|x| x.as_str()) {
                        model = Some(m.to_string());
                    }
                    if let Some(tok) = res
                        .get("usage")
                        .and_then(|u| u.get("total_tokens"))
                        .and_then(|x| x.as_u64())
                    {
                        total_tokens = Some(tok);
                    }
                }
            }
            _ => {}
        }
    }

    let status = child.wait().await?;
    let err_out = stderr_task.await.unwrap_or_default();
    if !status.success() && full_text.trim().is_empty() && final_response.is_none() {
        let msg = format!(
            "agy exited with {}: {}",
            status,
            err_out.trim()
        );
        let _ = tx.send(StreamEvent::Error(msg.clone()));
        bail!("{msg}");
    }

    let text = final_response
        .filter(|s| !s.trim().is_empty())
        .unwrap_or(full_text)
        .trim()
        .to_string();

    let summary = TurnSummary {
        text,
        session_id,
        model: model.or_else(|| Some("antigravity".into())),
        tokens: total_tokens,
        duration_ms: started.elapsed().as_millis() as u64,
        steps,
    };
    let _ = tx.send(StreamEvent::Done(summary.clone()));
    Ok(summary)
}

pub async fn run_claude(
    engine: &ResolvedEngine,
    req: TurnRequest,
    tx: mpsc::UnboundedSender<StreamEvent>,
) -> Result<TurnSummary> {
    let started = Instant::now();
    let mut cmd = Command::new(&engine.command);
    cmd.kill_on_drop(true);
    cmd.current_dir(&req.workdir);
    cmd.arg("-p")
        .arg(&req.prompt)
        .arg("--output-format")
        .arg("stream-json")
        .arg("--verbose")
        .arg("--dangerously-skip-permissions");

    if let Some(sys) = &req.system_prompt
        && !sys.trim().is_empty()
        && req.session_id.is_none()
    {
        cmd.arg("--append-system-prompt").arg(sys);
    }
    if let Some(sid) = &req.session_id {
        cmd.arg("--resume").arg(sid);
    }
    if let Some(model) = req.model_override.as_ref().or(engine.model.as_ref()) {
        cmd.arg("--model").arg(model);
    }
    for a in &engine.extra_args {
        cmd.arg(a);
    }
    for a in &req.extra_args {
        cmd.arg(a);
    }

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
    let stdout = child.stdout.take().context("missing claude stdout")?;
    let stderr = child.stderr.take().context("missing claude stderr")?;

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
    let mut final_result: Option<String> = None;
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
        if let Some(sid) = v.get("session_id").and_then(|x| x.as_str()) {
            session_id = Some(sid.to_string());
        }
        let ty = v.get("type").and_then(|x| x.as_str()).unwrap_or("");
        match ty {
            "system" => {
                if v.get("subtype").and_then(|x| x.as_str()) == Some("init") {
                    if let Some(m) = v.get("model").and_then(|x| x.as_str()) {
                        model = Some(m.to_string());
                    }
                    let _ = tx.send(StreamEvent::Init {
                        session_id: session_id.clone(),
                        model: model.clone(),
                    });
                }
            }
            "assistant" => {
                if let Some(msg) = v.get("message") {
                    if let Some(m) = msg.get("model").and_then(|x| x.as_str()) {
                        model = Some(m.to_string());
                    }
                    if let Some(arr) = msg.get("content").and_then(|x| x.as_array()) {
                        for block in arr {
                            match block.get("type").and_then(|x| x.as_str()).unwrap_or("") {
                                "text" => {
                                    if let Some(t) = block.get("text").and_then(|x| x.as_str()) {
                                        full_text.push_str(t);
                                        let _ = tx.send(StreamEvent::TextDelta(t.to_string()));
                                    }
                                }
                                "thinking" => {
                                    if let Some(t) = block.get("thinking").and_then(|x| x.as_str())
                                    {
                                        let _ = tx.send(StreamEvent::Thinking(t.to_string()));
                                    }
                                }
                                "tool_use" => {
                                    let name = block
                                        .get("name")
                                        .and_then(|x| x.as_str())
                                        .unwrap_or("tool")
                                        .to_string();
                                    let summary = summarize_tool_input(block.get("input"));
                                    let info = ToolStepInfo {
                                        name,
                                        summary,
                                        done: false,
                                        duration_ms: None,
                                    };
                                    upsert_step(&mut steps, info.clone());
                                    let _ = tx.send(StreamEvent::ToolStep(info));
                                }
                                _ => {}
                            }
                        }
                    }
                }
            }
            "user" => {
                // Tool results mark previous tool steps done
                for s in &mut steps {
                    s.done = true;
                }
            }
            "result" => {
                if let Some(r) = v.get("result").and_then(|x| x.as_str())
                    && !r.trim().is_empty()
                {
                    final_result = Some(r.to_string());
                }
                if let Some(u) = v.get("usage") {
                    let inp = u.get("input_tokens").and_then(|x| x.as_u64()).unwrap_or(0);
                    let out = u.get("output_tokens").and_then(|x| x.as_u64()).unwrap_or(0);
                    let cr = u
                        .get("cache_read_input_tokens")
                        .and_then(|x| x.as_u64())
                        .unwrap_or(0);
                    total_tokens = Some(inp + out + cr);
                }
            }
            _ => {}
        }
    }

    let status = child.wait().await?;
    let err_out = stderr_task.await.unwrap_or_default();
    if !status.success() && full_text.trim().is_empty() && final_result.is_none() {
        let msg = format!("claude exited with {}: {}", status, err_out.trim());
        let _ = tx.send(StreamEvent::Error(msg.clone()));
        bail!("{msg}");
    }

    for s in &mut steps {
        s.done = true;
    }

    let text = final_result
        .filter(|s| !s.trim().is_empty())
        .unwrap_or(full_text)
        .trim()
        .to_string();

    let summary = TurnSummary {
        text,
        session_id,
        model: model.or_else(|| Some("claude".into())),
        tokens: total_tokens,
        duration_ms: started.elapsed().as_millis() as u64,
        steps,
    };
    let _ = tx.send(StreamEvent::Done(summary.clone()));
    Ok(summary)
}

fn summarize_tool_input(input: Option<&Value>) -> String {
    let Some(v) = input else {
        return String::new();
    };
    for key in ["command", "description", "file_path", "path", "pattern", "query"] {
        if let Some(s) = v.get(key).and_then(|x| x.as_str()) {
            return truncate_chars(s, 80);
        }
    }
    truncate_chars(&v.to_string(), 80)
}

pub fn upsert_step(steps: &mut Vec<ToolStepInfo>, info: ToolStepInfo) {
    if let Some(last) = steps.last_mut()
        && last.name == info.name
        && !last.done
    {
        last.done = info.done;
        if !info.summary.is_empty() {
            last.summary = info.summary;
        }
        if info.duration_ms.is_some() {
            last.duration_ms = info.duration_ms;
        }
        return;
    }
    steps.push(info);
}

pub fn truncate_chars(s: &str, max: usize) -> String {
    let single: String = s.chars().map(|c| if c == '\n' { ' ' } else { c }).collect();
    if single.chars().count() <= max {
        single
    } else {
        let head: String = single.chars().take(max.saturating_sub(1)).collect();
        format!("{head}…")
    }
}
