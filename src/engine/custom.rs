use anyhow::{Context, Result, bail};
use reqwest::{StatusCode, header::CONTENT_TYPE};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::time::Instant;
use tokio::sync::mpsc;

use super::{
    OutboundImage, ResolvedEngine, StreamEvent, TurnRequest, TurnSummary, decode_base64_image,
    decode_data_uri_image,
};

fn build_http_client(endpoint: &str) -> reqwest::Client {
    let is_loopback = url::Url::parse(endpoint).ok().is_some_and(|u| {
        u.host().is_some_and(|host| match host {
            url::Host::Domain(d) => d.trim_end_matches('.').eq_ignore_ascii_case("localhost"),
            url::Host::Ipv4(ip) => ip.is_loopback(),
            url::Host::Ipv6(ip) => ip.is_loopback(),
        })
    });
    if is_loopback {
        reqwest::Client::builder()
            .no_proxy()
            .build()
            .unwrap_or_else(|_| reqwest::Client::new())
    } else {
        reqwest::Client::new()
    }
}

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

    let client = build_http_client(url);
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
        let body = response.text().await.ok();
        if stream_options
            && matches!(
                status,
                StatusCode::BAD_REQUEST | StatusCode::UNPROCESSABLE_ENTITY
            )
            && body.as_deref().is_some_and(rejects_stream_options)
        {
            stream_options = false;
            continue;
        }
        // Gateway errors can echo the request, including sensitive fields; only surface short safe error codes.
        if let Some(tag) = body
            .as_deref()
            .and_then(|b| serde_json::from_str::<Value>(b).ok())
            .and_then(|v| safe_error_tag(&v))
        {
            bail!("HTTP provider returned {status} ({tag})");
        }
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
        let mut fallback_buf = String::new();
        const MAX_FALLBACK_BYTES: usize = 64 * 1024;
        while let Some(chunk) = resp.chunk().await.map_err(reqwest::Error::without_url)? {
            for &b in chunk.iter() {
                if b == b'\n' {
                    let line = String::from_utf8_lossy(&line_buf);
                    let saw_before = state.saw_sse_data;
                    process_sse_line(&line, &mut state, tx)?;
                    if state.saw_sse_data {
                        if !saw_before {
                            fallback_buf.clear();
                        }
                    } else if fallback_buf.len() < MAX_FALLBACK_BYTES {
                        fallback_buf.push_str(&line);
                        fallback_buf.push('\n');
                    }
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
            if !state.saw_sse_data && fallback_buf.len() < MAX_FALLBACK_BYTES {
                fallback_buf.push_str(&line);
            }
        }
        if !state.saw_sse_data {
            let trimmed = fallback_buf.trim();
            if trimmed.starts_with('{')
                && let Ok(body) = serde_json::from_str::<Value>(trimmed)
            {
                process_json_body(&body, &mut state, tx)?;
            }
        }
    } else {
        let body_text = resp.text().await.map_err(reqwest::Error::without_url)?;
        if looks_like_sse(&body_text) {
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
        generated_images: state.images,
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

fn looks_like_sse(body: &str) -> bool {
    let trimmed = body.trim_start();
    if trimmed.starts_with('{') || trimmed.starts_with('[') {
        return false;
    }
    body.lines()
        .any(|line| line.trim_end_matches('\r').trim_start().starts_with("data:"))
}

fn safe_error_tag(body: &Value) -> Option<String> {
    fn is_safe_code(s: &str) -> bool {
        !s.is_empty()
            && s.len() <= 64
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
    }

    let err = body.get("error").unwrap_or(body);
    let err_type = err
        .get("type")
        .and_then(Value::as_str)
        .filter(|s| is_safe_code(s));
    let err_code = err.get("code").and_then(|v| match v {
        Value::String(s) if is_safe_code(s) => Some(s.to_string()),
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    });
    match (err_type, err_code) {
        (Some(t), Some(c)) if t != c => Some(format!("{t}/{c}")),
        (Some(t), _) => Some(t.to_string()),
        (None, Some(c)) => Some(c),
        (None, None) => None,
    }
}

fn extract_reasoning(obj: &Value, require_non_whitespace: bool) -> Option<&str> {
    let keep = |s: &&str| {
        if require_non_whitespace {
            !s.trim().is_empty()
        } else {
            !s.is_empty()
        }
    };
    obj.get("reasoning")
        .and_then(Value::as_str)
        .filter(keep)
        .or_else(|| {
            obj.get("reasoning_content")
                .and_then(Value::as_str)
                .filter(keep)
        })
}

#[derive(Default)]
struct HttpStreamState {
    text: String,
    thinking_buf: String,
    model: Option<String>,
    tokens: Option<u64>,
    images: Vec<OutboundImage>,
    saw_sse_data: bool,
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
    Some(prompt.unwrap_or(0).saturating_add(completion.unwrap_or(0)))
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
    state.saw_sse_data = true;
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
        if let Some(tag) = safe_error_tag(&v) {
            bail!("HTTP provider reported a streaming error ({tag})");
        }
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
        if let Some(reasoning) = extract_reasoning(delta, false) {
            state.thinking_buf.push_str(reasoning);
            flush_thinking(&mut state.thinking_buf, false, tx);
        }
        extract_http_content_and_images(delta, state, tx, true);
    }
    Ok(())
}

fn process_json_body(
    body: &Value,
    state: &mut HttpStreamState,
    tx: &mpsc::UnboundedSender<StreamEvent>,
) -> Result<()> {
    if body.get("error").is_some_and(|e| !e.is_null()) {
        if let Some(tag) = safe_error_tag(body) {
            bail!("HTTP provider reported an error in the JSON response ({tag})");
        }
        bail!("HTTP provider reported an error in the JSON response");
    }
    if let Some(m) = body.get("model").and_then(|x| x.as_str())
        && !m.is_empty()
    {
        state.model = Some(m.to_string());
    }
    if let Some(message) = body.pointer("/choices/0/message") {
        if let Some(reasoning) = extract_reasoning(message, true) {
            let _ = tx.send(StreamEvent::Thinking(reasoning.to_string()));
        }
        extract_http_content_and_images(message, state, tx, false);
    } else if let Some(data_arr) = body.get("data").and_then(|x| x.as_array()) {
        // OpenAI Images API style `{ "data": [{ "b64_json": "..." }] }`
        for item in data_arr {
            if let Some(b64) = item.get("b64_json").and_then(|x| x.as_str())
                && let Some(img) = decode_base64_image(b64, Some("image/png"), None)
            {
                push_unique_http_image(&mut state.images, img);
            }
        }
    }
    if let Some(u) = body.get("usage")
        && let Some(tok) = extract_usage_tokens(u)
    {
        state.tokens = Some(tok);
    }
    Ok(())
}

fn extract_http_content_and_images(
    obj: &Value,
    state: &mut HttpStreamState,
    tx: &mpsc::UnboundedSender<StreamEvent>,
    is_delta: bool,
) {
    match obj.get("content") {
        Some(Value::String(content)) => {
            if is_delta {
                if !content.is_empty() {
                    flush_thinking(&mut state.thinking_buf, true, tx);
                    state.text.push_str(content);
                    let _ = tx.send(StreamEvent::TextDelta(content.clone()));
                }
            } else {
                let trimmed = content.trim();
                if !trimmed.is_empty() {
                    state.text = trimmed.to_string();
                    let _ = tx.send(StreamEvent::TextDelta(trimmed.to_string()));
                }
            }
        }
        Some(Value::Array(parts)) => {
            let mut joined = String::new();
            for part in parts {
                match part.get("type").and_then(|x| x.as_str()).unwrap_or("") {
                    "text" | "output_text" => {
                        if let Some(t) = part.get("text").and_then(|x| x.as_str())
                            && !t.is_empty()
                        {
                            if is_delta {
                                flush_thinking(&mut state.thinking_buf, true, tx);
                                state.text.push_str(t);
                                let _ = tx.send(StreamEvent::TextDelta(t.to_string()));
                            } else {
                                joined.push_str(t);
                            }
                        }
                    }
                    "image_url" | "image" | "output_image" => {
                        if let Some(img) = extract_http_image_item(part) {
                            push_unique_http_image(&mut state.images, img);
                        }
                    }
                    _ => {}
                }
            }
            if !is_delta {
                let trimmed = joined.trim();
                if !trimmed.is_empty() {
                    state.text = trimmed.to_string();
                    let _ = tx.send(StreamEvent::TextDelta(trimmed.to_string()));
                }
            }
        }
        _ => {}
    }

    if let Some(images) = obj.get("images").and_then(|x| x.as_array()) {
        for item in images {
            if let Some(img) = extract_http_image_item(item) {
                push_unique_http_image(&mut state.images, img);
            }
        }
    }
}

fn extract_http_image_item(item: &Value) -> Option<OutboundImage> {
    if let Some(url) = item
        .pointer("/image_url/url")
        .or_else(|| item.get("image_url"))
        .or_else(|| item.get("url"))
        .and_then(|x| x.as_str())
        && let Some(img) = decode_data_uri_image(url, None)
    {
        return Some(img);
    }
    if let Some(b64) = item
        .get("b64_json")
        .or_else(|| item.get("data"))
        .and_then(|x| x.as_str())
    {
        let media = item
            .get("mime_type")
            .or_else(|| item.get("media_type"))
            .and_then(|x| x.as_str())
            .or(Some("image/png"));
        return decode_base64_image(b64, media, None);
    }
    None
}

fn push_unique_http_image(list: &mut Vec<OutboundImage>, img: OutboundImage) {
    if !list.contains(&img) {
        list.push(img);
    }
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
        let with_mimes: Vec<(u16, &str, &str)> = replies
            .iter()
            .map(|&(status, body)| {
                let mime = if body.starts_with("data:") {
                    "text/event-stream"
                } else {
                    "application/json"
                };
                (status, mime, body)
            })
            .collect();
        mock_turn_with_mime(config, &with_mimes).await
    }

    async fn mock_turn_with_mime(
        config: &str,
        replies: &[(u16, &str, &str)],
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
                    let (status, mime, body) = replies[requests.len()];
                    requests.push(serde_json::from_slice(&buf).unwrap());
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

    #[test]
    fn falls_back_to_reasoning_content_when_reasoning_is_null_or_empty() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut state = HttpStreamState::default();
        for line in [
            r#"data: {"choices":[{"delta":{"reasoning":null,"reasoning_content":"Step 1\n"}}]}"#,
            r#"data: {"choices":[{"delta":{"reasoning":"","reasoning_content":"Step 2"}}]}"#,
            r#"data: {"choices":[{"delta":{"content":"Done"}}]}"#,
            "data: [DONE]",
        ] {
            process_sse_line(line, &mut state, &tx).unwrap();
        }
        let mut thinking = Vec::new();
        while let Ok(ev) = rx.try_recv() {
            if let StreamEvent::Thinking(t) = ev {
                thinking.push(t);
            }
        }
        assert_eq!(thinking, vec!["Step 1", "Step 2"]);
        assert_eq!(state.text, "Done");

        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut json_state = HttpStreamState::default();
        let body = json!({
            "choices": [{
                "message": {
                    "reasoning": null,
                    "reasoning_content": "JSON thought",
                    "content": "OK"
                }
            }]
        });
        process_json_body(&body, &mut json_state, &tx).unwrap();
        assert!(matches!(rx.try_recv().unwrap(), StreamEvent::Thinking(ref s) if s == "JSON thought"));

        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut ws_state = HttpStreamState::default();
        let ws_body = json!({
            "choices": [{
                "message": {
                    "reasoning": "   ",
                    "reasoning_content": "Trimmed fallback",
                    "content": "OK"
                }
            }]
        });
        process_json_body(&ws_body, &mut ws_state, &tx).unwrap();
        assert!(matches!(rx.try_recv().unwrap(), StreamEvent::Thinking(ref s) if s == "Trimmed fallback"));
    }

    #[tokio::test]
    async fn handles_mislabeled_sse_comments_and_event_stream_json_errors() {
        let sse_with_comment =
            ": OPENROUTER PROCESSING\n\nevent: message\ndata: {\"choices\":[{\"delta\":{\"content\":\"OK\"}}]}\n\ndata: [DONE]\n\n";
        let (result, _, _) =
            mock_turn_with_mime("", &[(200, "text/plain", sse_with_comment)]).await;
        assert_eq!(result.unwrap().text, "OK");

        let bare_json_error =
            r#"{"error":{"type":"server_error","code":"upstream_failed","message":"secret body"}}"#;
        let (result, _, events) =
            mock_turn_with_mime("", &[(200, "text/event-stream", bare_json_error)]).await;
        let err = result.unwrap_err().to_string();
        assert!(err.contains("server_error/upstream_failed"));
        assert!(!err.contains("secret body"));
        assert!(matches!(
            events.as_slice(),
            [StreamEvent::Init { .. }, StreamEvent::Error(_)]
        ));
    }

    #[test]
    fn safe_error_tag_and_usage_overflow_are_bounded() {
        assert_eq!(
            safe_error_tag(&json!({"error":{"type":"invalid_request_error","code":"model_not_found","message":"secret"}})).as_deref(),
            Some("invalid_request_error/model_not_found")
        );
        assert_eq!(
            safe_error_tag(&json!({"error":{"type":"contains spaces","code":"https://secret/path"}})),
            None
        );
        assert_eq!(
            extract_usage_tokens(&json!({"prompt_tokens": u64::MAX, "completion_tokens": 5})),
            Some(u64::MAX)
        );
    }

    #[test]
    fn extracts_multimodal_images_from_sse_json_and_images_api() {
        use base64::Engine as _;
        let png = b"\x89PNG\r\n\x1a\nhttp-img".to_vec();
        let b64 = base64::engine::general_purpose::STANDARD.encode(&png);
        let data_uri = format!("data:image/png;base64,{b64}");

        // 1. SSE delta.images (OpenRouter / Gemini-via-OpenAI format)
        let (tx, _rx) = mpsc::unbounded_channel();
        let mut sse_state = HttpStreamState::default();
        let sse_line = format!(
            "data: {}",
            json!({
                "choices": [{
                    "delta": {
                        "content": "画好了",
                        "images": [{ "type": "image_url", "image_url": { "url": data_uri } }]
                    }
                }]
            })
        );
        process_sse_line(&sse_line, &mut sse_state, &tx).unwrap();
        assert_eq!(sse_state.text, "画好了");
        assert_eq!(sse_state.images.len(), 1);
        assert_eq!(
            sse_state.images[0],
            OutboundImage::Bytes {
                filename: "image.png".into(),
                bytes: png.clone(),
                alt: None,
            }
        );

        // 2. Non-streaming JSON array content parts
        let mut json_state = HttpStreamState::default();
        let body = json!({
            "choices": [{
                "message": {
                    "content": [
                        { "type": "text", "text": "多模态输出" },
                        { "type": "image_url", "image_url": { "url": data_uri } }
                    ]
                }
            }]
        });
        process_json_body(&body, &mut json_state, &tx).unwrap();
        assert_eq!(json_state.text, "多模态输出");
        assert_eq!(json_state.images.len(), 1);

        // 3. OpenAI Images API `{ "data": [{ "b64_json": "..." }] }`
        let mut img_api_state = HttpStreamState::default();
        let img_api_body = json!({ "data": [{ "b64_json": b64 }] });
        process_json_body(&img_api_body, &mut img_api_state, &tx).unwrap();
        assert_eq!(img_api_state.images.len(), 1);
    }
}
