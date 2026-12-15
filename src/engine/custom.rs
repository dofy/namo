use anyhow::{Context, Result, bail};
use reqwest::{StatusCode, header::CONTENT_TYPE};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::time::Instant;
use tokio::sync::mpsc;

use super::{ResolvedEngine, StreamEvent, TurnRequest, TurnSummary};

fn resolve_env_value(
    key: &str,
    engine: &ResolvedEngine,
    req_env: &HashMap<String, String>,
) -> Option<String> {
    req_env
        .get(key)
        .cloned()
        .or_else(|| engine.env.get(key).cloned())
        .or_else(|| std::env::var(key).ok())
        .filter(|v| !v.is_empty())
}

/// OpenAI-compatible HTTP provider with streaming and non-streaming response handling.
pub async fn run_http(
    engine: &ResolvedEngine,
    req: TurnRequest,
    tx: mpsc::UnboundedSender<StreamEvent>,
) -> Result<TurnSummary> {
    let result = run_http_request(engine, req, &tx).await;
    if let Err(err) = &result {
        let _ = tx.send(StreamEvent::Error(err.to_string()));
    }
    result
}

async fn run_http_request(
    engine: &ResolvedEngine,
    req: TurnRequest,
    tx: &mpsc::UnboundedSender<StreamEvent>,
) -> Result<TurnSummary> {
    let url = engine
        .url
        .as_deref()
        .context("HTTP provider requires `url` in providers.toml")?;
    let model = req
        .model_override
        .clone()
        .or_else(|| engine.model.clone())
        .context("HTTP provider requires `model`")?;

    let api_key = engine
        .api_key_env
        .as_deref()
        .and_then(|key_env| resolve_env_value(key_env, engine, &req.env));

    let started = Instant::now();

    let mut messages = Vec::new();
    if let Some(sys) = &req.system_prompt
        && !sys.trim().is_empty()
    {
        messages.push(json!({ "role": "system", "content": sys }));
    }
    messages.push(json!({ "role": "user", "content": req.prompt }));

    let _ = tx.send(StreamEvent::Init {
        session_id: req.session_id.clone(),
        model: Some(model.clone()),
    });

    let client = reqwest::Client::new();
    let mut stream_options = engine.stream_options;
    let mut resp = loop {
        let mut payload = json!({ "model": model, "messages": messages, "stream": true });
        if stream_options {
            payload["stream_options"] = json!({ "include_usage": true });
        }
        let mut builder = client.post(url).json(&payload);
        if let Some(key) = &api_key {
            builder = builder.bearer_auth(key);
        }
        let response = builder
            .send()
            .await
            .map_err(reqwest::Error::without_url)
            .context("failed to send HTTP provider request")?;
        let status = response.status();
        if status.is_success() {
            break response;
        }

        // Retry a rejected optional field once, before consuming any completion.
        // A timeout or a failed stream may already have incurred a charge.
        if stream_options
            && matches!(
                status,
                StatusCode::BAD_REQUEST | StatusCode::UNPROCESSABLE_ENTITY
            )
            && let Ok(body) = response.text().await
            && rejects_stream_options(&body)
        {
            stream_options = false;
            continue;
        }
        // Gateway errors can echo the request, including sensitive fields.
        bail!("HTTP provider returned {status}");
    };

    let content_type = resp
        .headers()
        .get(CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_lowercase();

    let mut state = HttpStreamState {
        model: Some(model),
        ..Default::default()
    };

    if content_type.contains("text/event-stream") {
        let mut line_buf: Vec<u8> = Vec::new();
        while let Some(chunk) = resp.chunk().await.map_err(reqwest::Error::without_url)? {
            for &b in chunk.iter() {
                if b == b'\n' {
                    let line = String::from_utf8_lossy(&line_buf);
                    process_sse_line(&line, &mut state, tx)?;
                    line_buf.clear();
                    if state.done {
                        break;
                    }
                } else {
                    line_buf.push(b);
                }
            }
            if state.done {
                break;
            }
        }
        if !line_buf.is_empty() && !state.done {
            let line = String::from_utf8_lossy(&line_buf);
            process_sse_line(&line, &mut state, tx)?;
        }
    } else {
        let body_text = resp.text().await.map_err(reqwest::Error::without_url)?;
        let trimmed = body_text.trim_start();
        if trimmed.starts_with("data:") {
            for line in body_text.lines() {
                process_sse_line(line, &mut state, tx)?;
                if state.done {
                    break;
                }
            }
        } else {
            let body: Value = serde_json::from_str(&body_text)
                .context("invalid JSON response from HTTP provider")?;
            process_json_body(&body, &mut state, tx)?;
        }
    }

    flush_thinking(&mut state.thinking_buf, true, tx);

    let summary = TurnSummary {
        text: state.text.trim().to_string(),
        session_id: req.session_id,
        model: state.model,
        tokens: state.tokens,
        duration_ms: started.elapsed().as_millis() as u64,
        steps: Vec::new(),
    };
    let _ = tx.send(StreamEvent::Done(summary.clone()));
    Ok(summary)
}

fn rejects_stream_options(body: &str) -> bool {
    fn names_option(text: &str) -> bool {
        text.split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
            .any(|word| {
                word.eq_ignore_ascii_case("stream_options")
                    || word.eq_ignore_ascii_case("include_usage")
            })
    }

    // Only inspect error descriptions and parameter locations, not echoed input.
    fn in_error(value: &Value) -> bool {
        match value {
            Value::String(text) => names_option(text),
            Value::Array(items) => items.iter().any(in_error),
            Value::Object(fields) => [
                "error", "errors", "message", "msg", "detail", "param", "field", "loc",
            ]
            .iter()
            .any(|key| fields.get(*key).is_some_and(in_error)),
            _ => false,
        }
    }

    match serde_json::from_str::<Value>(body) {
        Ok(error) => in_error(&error),
        Err(_) => names_option(body),
    }
}

#[derive(Default)]
struct HttpStreamState {
    text: String,
    thinking_buf: String,
    model: Option<String>,
    tokens: Option<u64>,
    done: bool,
}

fn flush_thinking(buf: &mut String, force: bool, tx: &mpsc::UnboundedSender<StreamEvent>) {
    while let Some(pos) = buf.find('\n') {
        let line = buf[..pos].trim().to_string();
        buf.drain(..=pos);
        if !line.is_empty() {
            let _ = tx.send(StreamEvent::Thinking(line));
        }
    }
    if force {
        let rem = buf.trim().to_string();
        buf.clear();
        if !rem.is_empty() {
            let _ = tx.send(StreamEvent::Thinking(rem));
        }
    }
}

fn extract_usage_tokens(usage: &Value) -> Option<u64> {
    if let Some(total) = usage.get("total_tokens").and_then(|x| x.as_u64()) {
        return Some(total);
    }
    let prompt = usage.get("prompt_tokens").and_then(|x| x.as_u64());
    let completion = usage.get("completion_tokens").and_then(|x| x.as_u64());
    if prompt.is_none() && completion.is_none() {
        return None;
    }
    Some(prompt.unwrap_or(0) + completion.unwrap_or(0))
}

fn process_sse_line(
    raw_line: &str,
    state: &mut HttpStreamState,
    tx: &mpsc::UnboundedSender<StreamEvent>,
) -> Result<()> {
    let line = raw_line.trim_end_matches('\r').trim();
    let Some(data) = line.strip_prefix("data:") else {
        return Ok(());
    };
    let payload = data.trim();
    if payload.is_empty() {
        return Ok(());
    }
    if payload == "[DONE]" {
        flush_thinking(&mut state.thinking_buf, true, tx);
        state.done = true;
        return Ok(());
    }
    let v: Value = serde_json::from_str(payload).context("invalid HTTP stream data")?;
    if v.get("error").is_some_and(|e| !e.is_null()) {
        bail!("HTTP provider reported a streaming error");
    }

    if let Some(m) = v.get("model").and_then(|x| x.as_str())
        && !m.is_empty()
    {
        state.model = Some(m.to_string());
    }

    if let Some(u) = v.get("usage")
        && let Some(tok) = extract_usage_tokens(u)
    {
        state.tokens = Some(tok);
    }

    if let Some(delta) = v.pointer("/choices/0/delta") {
        if let Some(reasoning) = delta
            .get("reasoning")
            .or_else(|| delta.get("reasoning_content"))
            .and_then(|x| x.as_str())
            && !reasoning.is_empty()
        {
            state.thinking_buf.push_str(reasoning);
            flush_thinking(&mut state.thinking_buf, false, tx);
        }
        if let Some(content) = delta.get("content").and_then(|x| x.as_str())
            && !content.is_empty()
        {
            flush_thinking(&mut state.thinking_buf, true, tx);
            state.text.push_str(content);
            let _ = tx.send(StreamEvent::TextDelta(content.to_string()));
        }
    }
    Ok(())
}

fn process_json_body(
    body: &Value,
    state: &mut HttpStreamState,
    tx: &mpsc::UnboundedSender<StreamEvent>,
) -> Result<()> {
    if body.get("error").is_some_and(|e| !e.is_null()) {
        bail!("HTTP provider reported an error in the JSON response");
    }
    if let Some(m) = body.get("model").and_then(|x| x.as_str())
        && !m.is_empty()
    {
        state.model = Some(m.to_string());
    }
    if let Some(reasoning) = body
        .pointer("/choices/0/message/reasoning")
        .or_else(|| body.pointer("/choices/0/message/reasoning_content"))
        .and_then(|x| x.as_str())
        && !reasoning.trim().is_empty()
    {
        let _ = tx.send(StreamEvent::Thinking(reasoning.to_string()));
    }
    if let Some(content) = body
        .pointer("/choices/0/message/content")
        .and_then(|x| x.as_str())
    {
        let trimmed = content.trim();
        if !trimmed.is_empty() {
            state.text = trimmed.to_string();
            let _ = tx.send(StreamEvent::TextDelta(trimmed.to_string()));
        }
    }
    if let Some(u) = body.get("usage")
        && let Some(tok) = extract_usage_tokens(u)
    {
        state.tokens = Some(tok);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::ProvidersFile;
    use crate::engine::{resolve_engine, run_turn};
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
    use tokio::net::TcpListener;

    const REJECTED: (u16, &str) = (
        400,
        r#"{"error":{"param":"stream_options","message":"Unknown parameter"}}"#,
    );
    const STREAM: (u16, &str) = (
        200,
        "data: {\"choices\":[{\"delta\":{\"content\":\"OK\"}}]}\r\n\r\ndata: [DONE]\r\n\r\n",
    );

    // Exercise the real HTTP client and provider inheritance against a loopback gateway.
    async fn mock_turn(
        config: &str,
        replies: &[(u16, &str)],
    ) -> (Result<TurnSummary>, Vec<Value>, Vec<StreamEvent>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let providers: ProvidersFile = toml::from_str(&format!(
            r#"
[providers.gateway]
protocol = "http"
url = "http://{addr}/v1/chat/completions"
model = "base"
{config}
[providers.alias]
extends = "gateway"
"#
        ))
        .unwrap();
        let engine = resolve_engine("alias", &providers).unwrap();
        let req = TurnRequest {
            prompt: "hello".into(),
            system_prompt: Some("test".into()),
            session_id: None,
            workdir: ".".into(),
            env: HashMap::new(),
            extra_args: vec![],
            model_override: Some("override".into()),
            timeout_secs: 10,
        };
        let mut requests = Vec::new();
        let (tx, mut rx) = mpsc::unbounded_channel();
        let result = tokio::select! {
            result = run_turn(&engine, req, tx) => result,
            _ = async {
                loop {
                    let (socket, _) = listener.accept().await.unwrap();
                    let mut reader = BufReader::new(socket);
                    let mut len = None;
                    let mut line = String::new();
                    loop {
                        line.clear();
                        assert_ne!(reader.read_line(&mut line).await.unwrap(), 0);
                        if line.trim().is_empty() {
                            break;
                        }
                        if let Some((k, v)) = line.split_once(':')
                            && k.eq_ignore_ascii_case("content-length")
                        {
                            len = Some(v.trim().parse::<usize>().unwrap());
                        }
                    }
                    let mut buf = vec![0; len.unwrap()];
                    reader.read_exact(&mut buf).await.unwrap();
                    let (status, body) = replies[requests.len()];
                    requests.push(serde_json::from_slice(&buf).unwrap());
                    let mime = if body.starts_with("data:") { "text/event-stream" } else { "application/json" };
                    let response = format!(
                        "HTTP/1.1 {status} Test\r\nContent-Type: {mime}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    reader.get_mut().write_all(response.as_bytes()).await.unwrap();
                }
            } => unreachable!(),
        };
        let mut events = vec![];
        while let Ok(event) = rx.try_recv() {
            events.push(event);
        }
        assert_eq!(requests.len(), replies.len());
        (result, requests, events)
    }

    #[tokio::test]
    async fn compatible_gateways_keep_usage_in_one_request() {
        let sse = "data: {\"choices\":[{\"delta\":{\"content\":\"OK\"}}]}\n\ndata: {\"usage\":{\"total_tokens\":5}}\n\ndata: [DONE]\n\n";
        let json = r#"{"choices":[{"message":{"content":"OK"}}],"usage":{"prompt_tokens":3,"completion_tokens":2}}"#;
        for body in [sse, json] {
            let (result, requests, _) = mock_turn("", &[(200, body)]).await;
            assert_eq!(requests[0]["stream_options"]["include_usage"], true);
            let summary = result.unwrap();
            assert_eq!(summary.text, "OK");
            assert_eq!(summary.tokens, Some(5));
        }
    }

    #[tokio::test]
    async fn retries_only_the_rejected_option_and_emits_one_turn() {
        for rejection in [
            REJECTED,
            (
                422,
                r#"{"detail":[{"loc":["body","stream_options","include_usage"],"type":"extra_forbidden"}]}"#,
            ),
            (400, "Unsupported field: STREAM_OPTIONS"),
        ] {
            let (result, mut requests, events) = mock_turn("", &[rejection, STREAM]).await;
            let summary = result.unwrap();
            assert_eq!(summary.text, "OK");
            assert_eq!(summary.tokens, None);
            assert_eq!(requests[0]["stream_options"]["include_usage"], true);
            assert_eq!(requests[0]["model"], "override");
            assert_eq!(requests[0]["stream"], true);
            requests[0]
                .as_object_mut()
                .unwrap()
                .remove("stream_options");
            assert_eq!(requests[0], requests[1]);
            assert!(matches!(
                events.as_slice(),
                [
                    StreamEvent::Init { .. },
                    StreamEvent::TextDelta(_),
                    StreamEvent::Done(_)
                ]
            ));
        }
    }

    #[tokio::test]
    async fn explicit_opt_out_is_inherited_and_keeps_streaming() {
        let (result, requests, _) = mock_turn("stream_options = false", &[STREAM]).await;
        assert_eq!(result.unwrap().text, "OK");
        assert_eq!(requests[0]["stream"], true);
        assert!(requests[0].get("stream_options").is_none());
    }

    #[tokio::test]
    async fn never_retries_an_unrelated_error_or_retries_twice() {
        let unrelated =
            r#"{"error":{"param":"model"},"input":{"stream_options":{"include_usage":true}}}"#;
        for failure in [
            (400, unrelated),
            (422, "invalid model"),
            (401, REJECTED.1),
            (403, REJECTED.1),
            (429, REJECTED.1),
            (500, REJECTED.1),
        ] {
            let (result, _, events) = mock_turn("", &[failure]).await;
            assert!(
                result
                    .unwrap_err()
                    .to_string()
                    .contains(&failure.0.to_string())
            );
            assert!(matches!(
                events.as_slice(),
                [StreamEvent::Init { .. }, StreamEvent::Error(_)]
            ));
        }
        let (result, _, events) = mock_turn("", &[REJECTED, (422, REJECTED.1)]).await;
        assert!(result.unwrap_err().to_string().contains("422"));
        assert!(matches!(
            events.as_slice(),
            [StreamEvent::Init { .. }, StreamEvent::Error(_)]
        ));
        let (result, _, _) = mock_turn("stream_options = false", &[REJECTED]).await;
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn never_replays_a_partially_received_stream() {
        let body = "data: {\"choices\":[{\"delta\":{\"content\":\"partial\"}}]}\n\ndata: {\"error\":{\"param\":\"stream_options\"}}\n\n";
        let (result, _, events) = mock_turn("", &[(200, body)]).await;
        assert!(result.is_err());
        assert!(matches!(
            events.as_slice(),
            [
                StreamEvent::Init { .. },
                StreamEvent::TextDelta(_),
                StreamEvent::Error(_)
            ]
        ));
    }

    #[test]
    fn parses_sse_reasoning_content_and_usage() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut state = HttpStreamState::default();

        let sse_lines = [
            r#"data: {"model":"test-model","choices":[{"index":0,"delta":{"role":"assistant","content":"","reasoning":"Plan: "},"finish_reason":null}]}"#,
            r#"data: {"model":"test-model","choices":[{"index":0,"delta":{"content":"","reasoning":"say OK"},"finish_reason":null}]}"#,
            r#"data: {"model":"test-model","choices":[{"index":0,"delta":{"content":"OK"},"finish_reason":null}]}"#,
            r#"data: {"model":"test-model","choices":[],"usage":{"prompt_tokens":13,"completion_tokens":148,"total_tokens":161}}"#,
            "data: [DONE]",
        ];

        for line in sse_lines {
            process_sse_line(line, &mut state, &tx).unwrap();
        }

        assert!(state.done);
        assert_eq!(state.text, "OK");
        assert_eq!(state.model.as_deref(), Some("test-model"));
        assert_eq!(state.tokens, Some(161));

        let mut thinking_events = Vec::new();
        let mut text = String::new();
        while let Ok(ev) = rx.try_recv() {
            match ev {
                StreamEvent::Thinking(t) => thinking_events.push(t),
                StreamEvent::TextDelta(t) => text.push_str(&t),
                _ => {}
            }
        }
        assert_eq!(thinking_events, vec!["Plan: say OK".to_string()]);
        assert_eq!(text, "OK");
    }

    #[test]
    fn parses_non_streaming_json_with_reasoning_content() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut state = HttpStreamState::default();
        let body = json!({
            "model": "test-model",
            "choices": [{
                "message": {
                    "role": "assistant",
                    "reasoning_content": "Thinking step",
                    "content": "  OK  "
                }
            }],
            "usage": { "prompt_tokens": 10, "completion_tokens": 5 }
        });

        process_json_body(&body, &mut state, &tx).unwrap();
        assert_eq!(state.text, "OK");
        assert_eq!(state.model.as_deref(), Some("test-model"));
        assert_eq!(state.tokens, Some(15));

        let ev1 = rx.try_recv().unwrap();
        let ev2 = rx.try_recv().unwrap();
        assert!(matches!(ev1, StreamEvent::Thinking(ref s) if s == "Thinking step"));
        assert!(matches!(ev2, StreamEvent::TextDelta(ref s) if s == "OK"));
    }
}
