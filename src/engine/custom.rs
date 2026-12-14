use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use std::time::Instant;
use tokio::sync::mpsc;

use super::{ResolvedEngine, StreamEvent, TurnRequest, TurnSummary};

/// OpenAI-compatible HTTP provider for local Ollama, vLLM, OpenRouter, or custom gateways.
pub async fn run_http(
    engine: &ResolvedEngine,
    req: TurnRequest,
    tx: mpsc::UnboundedSender<StreamEvent>,
) -> Result<TurnSummary> {
    let started = Instant::now();
    let url = engine
        .url
        .as_deref()
        .context("HTTP provider requires `url` in providers.toml")?;
    let model = req
        .model_override
        .clone()
        .or_else(|| engine.model.clone())
        .context("HTTP provider requires `model`")?;

    let mut messages = Vec::new();
    if let Some(sys) = &req.system_prompt
        && !sys.trim().is_empty()
    {
        messages.push(json!({ "role": "system", "content": sys }));
    }
    messages.push(json!({ "role": "user", "content": req.prompt }));

    let client = reqwest::Client::new();
    let mut builder = client
        .post(url)
        .json(&json!({ "model": model, "messages": messages }));

    if let Some(key_env) = &engine.api_key_env {
        let key = req
            .env
            .get(key_env)
            .cloned()
            .or_else(|| engine.env.get(key_env).cloned())
            .or_else(|| std::env::var(key_env).ok());
        if let Some(k) = key
            && !k.is_empty()
        {
            builder = builder.bearer_auth(k);
        }
    }

    let _ = tx.send(StreamEvent::Init {
        session_id: req.session_id.clone(),
        model: Some(model.clone()),
    });

    let resp = builder.send().await?;
    let status = resp.status();
    let body: Value = resp.json().await?;
    if !status.is_success() {
        let msg = format!("HTTP provider returned {status}: {body}");
        let _ = tx.send(StreamEvent::Error(msg.clone()));
        bail!("{msg}");
    }

    let text = body
        .pointer("/choices/0/message/content")
        .and_then(|x| x.as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    let tokens = body
        .pointer("/usage/total_tokens")
        .and_then(|x| x.as_u64());

    let _ = tx.send(StreamEvent::TextDelta(text.clone()));
    let summary = TurnSummary {
        text,
        session_id: req.session_id,
        model: Some(model),
        tokens,
        duration_ms: started.elapsed().as_millis() as u64,
        steps: Vec::new(),
    };
    let _ = tx.send(StreamEvent::Done(summary.clone()));
    Ok(summary)
}
