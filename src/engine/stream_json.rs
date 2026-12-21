use anyhow::{Context, Result, bail};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Instant;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::Command;
use tokio::sync::mpsc;

use crate::config::expand_tilde;

use super::{
    OutboundImage, ResolvedEngine, StreamEvent, ToolStepInfo, TurnRequest, TurnSummary,
    canonical_or_self, compose_prompt, decode_base64_image, decode_data_uri_image,
    is_supported_image_extension, list_dir_images_sorted,
};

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

    let agy_brain_dir = resolve_agy_brain_dir(engine, &req);
    let initial_session_id = req.session_id.clone();
    let pre_existing_images: HashSet<PathBuf> =
        match (agy_brain_dir.as_deref(), initial_session_id.as_deref()) {
            (Some(dir), Some(cid)) => list_dir_images_sorted(&dir.join(cid))
                .into_iter()
                .map(|p| canonical_or_self(&p))
                .collect(),
            _ => HashSet::new(),
        };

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
    let mut event_images: Vec<OutboundImage> = Vec::new();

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
                let reported = v["model"].as_str().map(String::from);
                if reported.is_some() {
                    model.clone_from(&reported);
                }
                let _ = tx.send(StreamEvent::Init {
                    session_id: session_id.clone(),
                    model: reported,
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
                    extract_json_images(su, &mut event_images);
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
                    extract_json_images(res, &mut event_images);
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

    let generated_images = collect_agy_generated_images(
        agy_brain_dir.as_deref(),
        initial_session_id.as_deref(),
        session_id.as_deref(),
        &pre_existing_images,
        event_images,
    );

    let summary = TurnSummary {
        text,
        session_id,
        model: model.or_else(|| Some("antigravity".into())),
        tokens: total_tokens,
        duration_ms: started.elapsed().as_millis() as u64,
        steps,
        generated_images,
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
    let mut tool_use_names: HashMap<String, String> = HashMap::new();
    let mut generated_images: Vec<OutboundImage> = Vec::new();

    while let Ok(Some(line)) = lines.next_line().await {
        let trimmed = line.trim();
        if trimmed.is_empty() || !trimmed.starts_with('{') {
            continue;
        }
        let Ok(v) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };
        process_claude_event(
            &v,
            &mut session_id,
            &mut model,
            &mut full_text,
            &mut final_result,
            &mut total_tokens,
            &mut steps,
            &mut tool_use_names,
            &mut generated_images,
            &tx,
        );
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
        generated_images,
    };
    let _ = tx.send(StreamEvent::Done(summary.clone()));
    Ok(summary)
}

#[allow(clippy::too_many_arguments)]
fn process_claude_event(
    v: &Value,
    session_id: &mut Option<String>,
    model: &mut Option<String>,
    full_text: &mut String,
    final_result: &mut Option<String>,
    total_tokens: &mut Option<u64>,
    steps: &mut Vec<ToolStepInfo>,
    tool_use_names: &mut HashMap<String, String>,
    generated_images: &mut Vec<OutboundImage>,
    tx: &mpsc::UnboundedSender<StreamEvent>,
) {
    if let Some(sid) = v.get("session_id").and_then(|x| x.as_str()) {
        *session_id = Some(sid.to_string());
    }
    let ty = v.get("type").and_then(|x| x.as_str()).unwrap_or("");
    match ty {
        "system" => {
            if v.get("subtype").and_then(|x| x.as_str()) == Some("init") {
                if let Some(m) = v.get("model").and_then(|x| x.as_str()) {
                    *model = Some(m.to_string());
                }
                let _ = tx.send(StreamEvent::Init {
                    session_id: session_id.clone(),
                    model: v["model"].as_str().map(String::from),
                });
            }
        }
        "assistant" => {
            if let Some(msg) = v.get("message") {
                if let Some(m) = msg.get("model").and_then(|x| x.as_str()) {
                    *model = Some(m.to_string());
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
                                if let Some(t) = block.get("thinking").and_then(|x| x.as_str()) {
                                    let _ = tx.send(StreamEvent::Thinking(t.to_string()));
                                }
                            }
                            "tool_use" => {
                                let name = block
                                    .get("name")
                                    .and_then(|x| x.as_str())
                                    .unwrap_or("tool")
                                    .to_string();
                                if let Some(id) = block.get("id").and_then(|x| x.as_str()) {
                                    tool_use_names.insert(id.to_string(), name.clone());
                                }
                                let summary = summarize_tool_input(block.get("input"));
                                let info = ToolStepInfo {
                                    name,
                                    summary,
                                    done: false,
                                    duration_ms: None,
                                };
                                upsert_step(steps, info.clone());
                                let _ = tx.send(StreamEvent::ToolStep(info));
                            }
                            "image" => {
                                if let Some(img) = extract_claude_image_block(block) {
                                    push_unique_outbound_image(generated_images, img);
                                }
                            }
                            _ => {}
                        }
                    }
                }
            }
        }
        "user" => {
            for s in steps.iter_mut() {
                s.done = true;
            }
            if let Some(arr) = v.pointer("/message/content").and_then(|x| x.as_array()) {
                for block in arr {
                    if block.get("type").and_then(|x| x.as_str()) != Some("tool_result") {
                        continue;
                    }
                    let tool_name = block
                        .get("tool_use_id")
                        .and_then(|x| x.as_str())
                        .and_then(|id| tool_use_names.get(id))
                        .map(String::as_str);
                    if tool_name.is_some_and(is_read_only_image_inspection_tool) {
                        continue;
                    }
                    if let Some(content_arr) = block.get("content").and_then(|x| x.as_array()) {
                        for item in content_arr {
                            if item.get("type").and_then(|x| x.as_str()) == Some("image")
                                && let Some(img) = extract_claude_image_block(item)
                            {
                                push_unique_outbound_image(generated_images, img);
                            }
                        }
                    }
                }
            }
        }
        "result" => {
            if let Some(r) = v.get("result").and_then(|x| x.as_str())
                && !r.trim().is_empty()
            {
                *final_result = Some(r.to_string());
            }
            if let Some(u) = v.get("usage") {
                let inp = u.get("input_tokens").and_then(|x| x.as_u64()).unwrap_or(0);
                let out = u.get("output_tokens").and_then(|x| x.as_u64()).unwrap_or(0);
                let cr = u
                    .get("cache_read_input_tokens")
                    .and_then(|x| x.as_u64())
                    .unwrap_or(0);
                *total_tokens = Some(inp + out + cr);
            }
        }
        _ => {}
    }
}

fn is_read_only_image_inspection_tool(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "read" | "read_file" | "view_image" | "viewimage" | "view_file"
    )
}

fn extract_claude_image_block(block: &Value) -> Option<OutboundImage> {
    if let Some(src) = block.get("source")
        && src.get("type").and_then(|x| x.as_str()) == Some("base64")
        && let Some(data) = src.get("data").and_then(|x| x.as_str())
    {
        let media = src.get("media_type").and_then(|x| x.as_str());
        return decode_base64_image(data, media, None);
    }
    if let Some(data) = block.get("data").and_then(|x| x.as_str()) {
        let media = block
            .get("mimeType")
            .or_else(|| block.get("mime_type"))
            .or_else(|| block.get("media_type"))
            .and_then(|x| x.as_str());
        return decode_base64_image(data, media, None);
    }
    None
}

fn resolve_agy_brain_dir(engine: &ResolvedEngine, req: &TurnRequest) -> Option<PathBuf> {
    if let Some(v) = req
        .env
        .get("ANTIGRAVITY_BRAIN_DIR")
        .or_else(|| engine.env.get("ANTIGRAVITY_BRAIN_DIR"))
        .map(String::as_str)
        .filter(|s| !s.trim().is_empty())
    {
        return Some(expand_tilde(v));
    }
    if let Ok(v) = std::env::var("ANTIGRAVITY_BRAIN_DIR")
        && !v.trim().is_empty()
    {
        return Some(expand_tilde(&v));
    }
    dirs::home_dir().map(|h| h.join(".gemini").join("antigravity-cli").join("brain"))
}

fn extract_json_images(obj: &Value, out: &mut Vec<OutboundImage>) {
    for key in ["images", "generated_images", "image_paths"] {
        let Some(arr) = obj.get(key).and_then(|x| x.as_array()) else {
            continue;
        };
        for item in arr {
            if let Some(s) = item.as_str() {
                if let Some(img) = decode_data_uri_image(s, None) {
                    push_unique_outbound_image(out, img);
                } else {
                    let p = expand_tilde(s);
                    if p.is_file() && is_supported_image_extension(&p) {
                        push_unique_outbound_image(out, OutboundImage::Path { path: p, alt: None });
                    }
                }
            } else if let Some(p_str) = item
                .get("path")
                .or_else(|| item.get("file_path"))
                .and_then(|x| x.as_str())
            {
                let p = expand_tilde(p_str);
                if p.is_file() && is_supported_image_extension(&p) {
                    let alt = item
                        .get("alt")
                        .or_else(|| item.get("caption"))
                        .and_then(|x| x.as_str())
                        .map(String::from);
                    push_unique_outbound_image(out, OutboundImage::Path { path: p, alt });
                }
            } else if let Some(url) = item
                .pointer("/image_url/url")
                .or_else(|| item.get("url"))
                .and_then(|x| x.as_str())
                && let Some(img) = decode_data_uri_image(url, None)
            {
                push_unique_outbound_image(out, img);
            }
        }
    }
}

fn collect_agy_generated_images(
    brain_dir: Option<&Path>,
    initial_session_id: Option<&str>,
    final_session_id: Option<&str>,
    pre_existing: &HashSet<PathBuf>,
    mut event_images: Vec<OutboundImage>,
) -> Vec<OutboundImage> {
    if let (Some(dir), Some(cid)) = (brain_dir, final_session_id) {
        let same_session = initial_session_id == Some(cid);
        for path in list_dir_images_sorted(&dir.join(cid)) {
            let canon = canonical_or_self(&path);
            if same_session && pre_existing.contains(&canon) {
                continue;
            }
            push_unique_outbound_image(&mut event_images, OutboundImage::Path { path, alt: None });
        }
    }
    event_images
}

fn push_unique_outbound_image(list: &mut Vec<OutboundImage>, img: OutboundImage) {
    let dup = match &img {
        OutboundImage::Path { path, .. } => {
            let canon = canonical_or_self(path);
            list.iter().any(|existing| match existing {
                OutboundImage::Path { path: ep, .. } => canonical_or_self(ep) == canon,
                OutboundImage::Bytes { .. } => false,
            })
        }
        OutboundImage::Bytes { bytes, .. } => list.iter().any(|existing| match existing {
            OutboundImage::Bytes { bytes: eb, .. } => eb == bytes,
            OutboundImage::Path { .. } => false,
        }),
    };
    if !dup {
        list.push(img);
    }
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

#[cfg(test)]
mod tests {
    use super::*;
    use base64::Engine as _;
    use serde_json::json;

    #[test]
    fn agy_brain_dir_collects_only_new_top_level_images() {
        let tmp = tempfile::tempdir().unwrap();
        let conv = tmp.path().join("conv-1");
        std::fs::create_dir_all(conv.join(".user_uploaded")).unwrap();

        let uploaded = conv.join(".user_uploaded").join("user.png");
        let old_gen = conv.join("old.png");
        std::fs::write(&uploaded, b"\x89PNG\r\n\x1a\n").unwrap();
        std::fs::write(&old_gen, b"\x89PNG\r\n\x1a\n").unwrap();

        let pre: HashSet<PathBuf> = list_dir_images_sorted(&conv)
            .into_iter()
            .map(|p| canonical_or_self(&p))
            .collect();

        let new_gen = conv.join("nano_banana_out.jpg");
        std::fs::write(&new_gen, b"\xff\xd8\xff\xe0").unwrap();

        let found = collect_agy_generated_images(
            Some(tmp.path()),
            Some("conv-1"),
            Some("conv-1"),
            &pre,
            Vec::new(),
        );
        assert_eq!(
            found,
            vec![OutboundImage::Path {
                path: new_gen,
                alt: None,
            }]
        );
    }

    #[test]
    fn claude_captures_mcp_tool_images_but_skips_read_tool_inspection() {
        let png = b"\x89PNG\r\n\x1a\nhello".to_vec();
        let b64 = base64::engine::general_purpose::STANDARD.encode(&png);
        let (tx, _rx) = mpsc::unbounded_channel();
        let mut sid = None;
        let mut model = None;
        let mut full_text = String::new();
        let mut final_res = None;
        let mut tokens = None;
        let mut steps = Vec::new();
        let mut tool_names = HashMap::new();
        let mut images = Vec::new();

        // 1. Assistant invokes Read (should NOT be echoed) and mcp__img__generate (SHOULD be captured)
        let ev1 = json!({
            "type": "assistant",
            "message": {
                "content": [
                    { "type": "tool_use", "id": "tu_read", "name": "Read", "input": {"file_path": "/tmp/in.png"} },
                    { "type": "tool_use", "id": "tu_gen", "name": "mcp__img__generate", "input": {"prompt": "mic"} }
                ]
            }
        });
        let ev2 = json!({
            "type": "user",
            "message": {
                "content": [
                    {
                        "type": "tool_result",
                        "tool_use_id": "tu_read",
                        "content": [{
                            "type": "image",
                            "source": { "type": "base64", "media_type": "image/png", "data": b64 }
                        }]
                    },
                    {
                        "type": "tool_result",
                        "tool_use_id": "tu_gen",
                        "content": [{
                            "type": "image",
                            "source": { "type": "base64", "media_type": "image/png", "data": b64 }
                        }]
                    }
                ]
            }
        });

        for ev in [ev1, ev2] {
            process_claude_event(
                &ev,
                &mut sid,
                &mut model,
                &mut full_text,
                &mut final_res,
                &mut tokens,
                &mut steps,
                &mut tool_names,
                &mut images,
                &tx,
            );
        }

        assert_eq!(images.len(), 1);
        assert_eq!(
            images[0],
            OutboundImage::Bytes {
                filename: "image.png".into(),
                bytes: png,
                alt: None,
            }
        );
    }
}
