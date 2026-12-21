use anyhow::{Context, Result, bail};
use futures_util::{SinkExt, StreamExt};
use prost::Message;
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::time::{Duration, Instant};
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::Message as WsMsg;
use tracing::{debug, error, info, warn};
use url::Url;

use crate::config::FeishuCredentials;

const FRAME_CONTROL: i32 = 0;
const FRAME_DATA: i32 = 1;

#[derive(Clone, PartialEq, Message)]
pub struct Header {
    #[prost(string, tag = "1")]
    pub key: String,
    #[prost(string, tag = "2")]
    pub value: String,
}

#[derive(Clone, PartialEq, Message)]
pub struct Frame {
    #[prost(uint64, tag = "1")]
    pub seq_id: u64,
    #[prost(uint64, tag = "2")]
    pub log_id: u64,
    #[prost(int32, tag = "3")]
    pub service: i32,
    #[prost(int32, tag = "4")]
    pub method: i32,
    #[prost(message, repeated, tag = "5")]
    pub headers: Vec<Header>,
    #[prost(string, tag = "6")]
    pub payload_encoding: String,
    #[prost(string, tag = "7")]
    pub payload_type: String,
    #[prost(bytes = "vec", tag = "8")]
    pub payload: Vec<u8>,
    #[prost(string, tag = "9")]
    pub log_id_new: String,
}

#[derive(Debug, Deserialize)]
struct WsEndpointResp {
    code: i64,
    #[serde(default)]
    msg: String,
    data: Option<WsEndpointData>,
}

#[derive(Debug, Deserialize)]
struct WsEndpointData {
    #[serde(rename = "URL")]
    url: String,
    #[serde(rename = "ClientConfig", default)]
    client_config: ClientConfig,
}

#[derive(Debug, Deserialize, Clone)]
struct ClientConfig {
    #[serde(rename = "PingInterval", default = "default_ping")]
    ping_interval: u64,
    #[serde(rename = "ReconnectInterval", default = "default_reconnect")]
    reconnect_interval: u64,
}

impl Default for ClientConfig {
    fn default() -> Self {
        Self {
            ping_interval: default_ping(),
            reconnect_interval: default_reconnect(),
        }
    }
}

fn default_ping() -> u64 {
    120
}
fn default_reconnect() -> u64 {
    5
}

struct FragmentBucket {
    parts: Vec<Option<Vec<u8>>>,
    created: Instant,
}

/// Only staged handoffs wait for a successful first handshake. Ordinary
/// startup and subsequent reconnects retain the normal backoff loop.
pub async fn start_ws_loop(
    api_host: String,
    creds: FeishuCredentials,
    event_tx: mpsc::UnboundedSender<Value>,
    staged: bool,
) -> Result<tokio::task::JoinHandle<()>> {
    let (ready, received) = tokio::sync::oneshot::channel();
    let task = tokio::spawn(run_ws_loop(
        api_host,
        creds,
        event_tx,
        staged.then_some(ready),
    ));
    if staged
        && !matches!(
            tokio::time::timeout(Duration::from_secs(20), received).await,
            Ok(Ok(()))
        )
    {
        task.abort();
        let _ = task.await;
        bail!("Feishu WebSocket did not connect during mode transition");
    }
    Ok(task)
}

async fn run_ws_loop(
    api_host: String,
    creds: FeishuCredentials,
    event_tx: mpsc::UnboundedSender<Value>,
    mut ready: Option<tokio::sync::oneshot::Sender<()>>,
) {
    let http = reqwest::Client::builder()
        .timeout(Duration::from_secs(15))
        .build()
        .expect("reqwest client");
    let mut backoff_secs = 2u64;

    loop {
        match pull_endpoint(&http, &api_host, &creds).await {
            Ok((ws_url, cfg, service_id)) => {
                backoff_secs = cfg.reconnect_interval.clamp(2, 30);
                info!(service_id, "connecting to Feishu WebSocket long connection");
                if let Err(e) =
                    serve_connection(&ws_url, service_id, cfg, &event_tx, &mut ready).await
                {
                    warn!("Feishu WebSocket disconnected: {e}");
                }
            }
            Err(e) => {
                error!("failed to fetch Feishu WS endpoint: {e}");
            }
        }
        if ready.is_some() {
            return;
        }
        tokio::time::sleep(Duration::from_secs(backoff_secs)).await;
        backoff_secs = (backoff_secs * 2).min(60);
    }
}

async fn pull_endpoint(
    http: &reqwest::Client,
    api_host: &str,
    creds: &FeishuCredentials,
) -> Result<(String, ClientConfig, i32)> {
    let url = format!("{}/callback/ws/endpoint", api_host.trim_end_matches('/'));
    let resp: WsEndpointResp = http
        .post(&url)
        .header("locale", "zh")
        .json(&json!({
            "AppID": creds.app_id,
            "AppSecret": creds.app_secret,
        }))
        .send()
        .await?
        .json()
        .await?;
    if resp.code != 0 {
        bail!("ws/endpoint returned code={}: {}", resp.code, resp.msg);
    }
    let data = resp.data.context("missing data in ws/endpoint response")?;
    let parsed = Url::parse(&data.url)?;
    let service_id = parsed
        .query_pairs()
        .find(|(k, _)| k == "service_id")
        .and_then(|(_, v)| v.parse::<i32>().ok())
        .unwrap_or(0);
    Ok((data.url, data.client_config, service_id))
}

async fn serve_connection(
    ws_url: &str,
    service_id: i32,
    mut cfg: ClientConfig,
    event_tx: &mpsc::UnboundedSender<Value>,
    ready: &mut Option<tokio::sync::oneshot::Sender<()>>,
) -> Result<()> {
    let (ws_stream, _) = tokio_tungstenite::connect_async(ws_url)
        .await
        .context("WS handshake failed")?;
    info!(service_id, "Feishu WebSocket connected");
    if let Some(ready) = ready.take() {
        let _ = ready.send(());
    }

    let (mut sink, mut stream) = ws_stream.split();
    let mut ping_interval = tokio::time::interval(Duration::from_secs(cfg.ping_interval.max(15)));
    ping_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

    let mut fragments: HashMap<String, FragmentBucket> = HashMap::new();

    loop {
        tokio::select! {
            _ = ping_interval.tick() => {
                let frame = Frame {
                    seq_id: 0,
                    log_id: 0,
                    service: service_id,
                    method: FRAME_CONTROL,
                    headers: vec![Header { key: "type".into(), value: "ping".into() }],
                    payload_encoding: String::new(),
                    payload_type: String::new(),
                    payload: Vec::new(),
                    log_id_new: String::new(),
                };
                sink.send(WsMsg::Binary(frame.encode_to_vec().into())).await?;
                debug!("sent Feishu WS ping");
                // GC stale fragments older than 60s
                fragments.retain(|_, b| b.created.elapsed() < Duration::from_secs(60));
            }
            msg = stream.next() => {
                let Some(msg) = msg else {
                    bail!("stream ended");
                };
                match msg? {
                    WsMsg::Binary(bytes) => {
                        let frame = match Frame::decode(bytes.as_ref()) {
                            Ok(f) => f,
                            Err(e) => {
                                warn!("failed to decode pbbp2.Frame: {e}");
                                continue;
                            }
                        };
                        let hmap: HashMap<&str, &str> = frame
                            .headers
                            .iter()
                            .map(|h| (h.key.as_str(), h.value.as_str()))
                            .collect();
                        let msg_type = hmap.get("type").copied().unwrap_or("");

                        if frame.method == FRAME_CONTROL {
                            if msg_type == "pong" && !frame.payload.is_empty()
                                && let Ok(pong_cfg) = serde_json::from_slice::<ClientConfig>(&frame.payload)
                                && pong_cfg.ping_interval >= 15
                                && pong_cfg.ping_interval != cfg.ping_interval
                            {
                                cfg.ping_interval = pong_cfg.ping_interval;
                                ping_interval = tokio::time::interval(Duration::from_secs(cfg.ping_interval));
                                ping_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
                                debug!(ping_interval = cfg.ping_interval, "updated WS ping interval from pong");
                            }
                            continue;
                        }

                        if frame.method == FRAME_DATA && (msg_type == "event" || msg_type == "card") {
                            let start = Instant::now();
                            let message_id = hmap.get("message_id").copied().unwrap_or("");
                            let sum = hmap.get("sum").and_then(|s| s.parse::<usize>().ok()).unwrap_or(1).max(1);
                            let seq = hmap.get("seq").and_then(|s| s.parse::<usize>().ok()).unwrap_or(0);

                            let merged_bytes = if sum == 1 {
                                Some(frame.payload.clone())
                            } else if seq < sum {
                                let bucket = fragments.entry(message_id.to_string()).or_insert_with(|| FragmentBucket {
                                    parts: vec![None; sum],
                                    created: Instant::now(),
                                });
                                if bucket.parts.len() == sum {
                                    bucket.parts[seq] = Some(frame.payload.clone());
                                    if bucket.parts.iter().all(|p| p.is_some()) {
                                        let done = fragments.remove(message_id).unwrap();
                                        let mut buf = Vec::new();
                                        for p in done.parts.into_iter().flatten() {
                                            buf.extend_from_slice(&p);
                                        }
                                        Some(buf)
                                    } else {
                                        None
                                    }
                                } else {
                                    None
                                }
                            } else {
                                None
                            };

                            if let Some(raw_json) = merged_bytes {
                                if let Ok(ev) = serde_json::from_slice::<Value>(&raw_json) {
                                    let _ = event_tx.send(ev);
                                } else {
                                    warn!("failed to parse merged Feishu event JSON");
                                }
                                // Send ACK immediately so Feishu doesn't redeliver
                                let elapsed_ms = start.elapsed().as_millis();
                                let mut ack_headers = frame.headers.clone();
                                ack_headers.push(Header {
                                    key: "biz_rt".into(),
                                    value: elapsed_ms.to_string(),
                                });
                                let ack = Frame {
                                    headers: ack_headers,
                                    payload: br#"{"code":200}"#.to_vec(),
                                    ..frame
                                };
                                sink.send(WsMsg::Binary(ack.encode_to_vec().into())).await?;
                            }
                        }
                    }
                    WsMsg::Ping(p) => {
                        sink.send(WsMsg::Pong(p)).await?;
                    }
                    WsMsg::Close(_) => bail!("server closed WS"),
                    _ => {}
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrips_pbbp2_frame() {
        let frame = Frame {
            seq_id: 42,
            log_id: 100,
            service: 33554678,
            method: FRAME_CONTROL,
            headers: vec![Header {
                key: "type".into(),
                value: "ping".into(),
            }],
            payload_encoding: String::new(),
            payload_type: String::new(),
            payload: b"{}".to_vec(),
            log_id_new: "log-1".into(),
        };
        let bytes = frame.encode_to_vec();
        let decoded = Frame::decode(bytes.as_slice()).unwrap();
        assert_eq!(decoded, frame);
    }
}
