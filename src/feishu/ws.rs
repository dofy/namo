use anyhow::{Context, Result, bail};
use futures_util::{SinkExt, StreamExt};
use prost::Message;
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::mpsc;
use tokio::time::{Instant, sleep_until, timeout_at};
use tokio_tungstenite::tungstenite::{Error as WsError, Message as WsMsg};
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};
use tracing::{debug, error, info, warn};
use url::Url;

use crate::config::FeishuCredentials;
use crate::feishu::config_review::{self, ConfigReview};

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

struct Connection {
    socket: WebSocketStream<MaybeTlsStream<tokio::net::TcpStream>>,
    cfg: ClientConfig,
    service_id: i32,
}

// Never propagate endpoint URLs, response bodies or handshake errors to diagnostics.
#[derive(Debug, PartialEq)]
enum ConnectError {
    Rejected,
    Endpoint,
    Handshake,
    Timeout,
}

fn rejected(status: reqwest::StatusCode) -> bool {
    status.is_client_error() && !matches!(status.as_u16(), 408 | 429)
}

/// The caller owns every attempt until a single socket is ready. Cancelling this
/// future drops the in-flight network operation, with no detached receiver.
pub async fn start_ws_loop(
    api_host: String,
    creds: FeishuCredentials,
    event_tx: mpsc::UnboundedSender<Value>,
    deadline: Option<Instant>,
    config_review: Option<Arc<ConfigReview>>,
) -> Result<tokio::task::JoinHandle<()>> {
    let http = reqwest::Client::builder()
        .timeout(Duration::from_secs(15))
        .build()
        .context("Feishu WS HTTP client")?;
    let first = if let Some(deadline) = deadline {
        tokio::select! {
            biased;
            _ = event_tx.closed() => bail!("Feishu WS receiver stopped"),
            result = first_connection(deadline, || connect(&http, &api_host, &creds, None)) => Some(result?),
        }
    } else {
        None
    };
    Ok(tokio::spawn(async move {
        tokio::select! {
            _ = event_tx.closed() => {}
            _ = run_ws_loop(http, api_host, creds, &event_tx, first, config_review) => {}
        }
    }))
}

async fn first_connection<T, F: Future<Output = Result<T, ConnectError>>>(
    deadline: Instant,
    mut connect: impl FnMut() -> F,
) -> Result<T> {
    let mut backoff = 1;
    while Instant::now() < deadline {
        let until = deadline.min(Instant::now() + Duration::from_secs(15));
        // Timeout may poll a ready future first even after the deadline.
        let reason = match timeout_at(until, connect()).await {
            Ok(Ok(socket)) if Instant::now() < until => return Ok(socket),
            Ok(Err(ConnectError::Rejected)) => bail!("Feishu WS transition rejected"),
            Ok(Err(err)) => err,
            _ => ConnectError::Timeout,
        };
        warn!(?reason, "staged Feishu WS connection unsuccessful");
        sleep_until(deadline.min(Instant::now() + Duration::from_secs(backoff))).await;
        backoff = (backoff * 2).min(4);
    }
    bail!("Feishu WS transition deadline reached")
}

async fn run_ws_loop(
    http: reqwest::Client,
    api_host: String,
    creds: FeishuCredentials,
    event_tx: &mpsc::UnboundedSender<Value>,
    mut first: Option<Connection>,
    config_review: Option<Arc<ConfigReview>>,
) {
    let mut backoff_secs = 2u64;
    loop {
        let result = match first.take() {
            Some(socket) => Ok(socket),
            None => connect(&http, &api_host, &creds, Some(&mut backoff_secs)).await,
        };
        match result {
            Ok(socket) => {
                backoff_secs = socket.cfg.reconnect_interval.clamp(2, 30);
                if serve_connection(socket, event_tx, &creds.app_id, config_review.clone())
                    .await
                    .is_err()
                {
                    warn!("Feishu WebSocket disconnected");
                }
            }
            Err(reason) => error!(?reason, "failed to connect Feishu WS"),
        }
        tokio::time::sleep(Duration::from_secs(backoff_secs)).await;
        backoff_secs = (backoff_secs * 2).min(60);
    }
}

async fn connect(
    http: &reqwest::Client,
    api_host: &str,
    creds: &FeishuCredentials,
    reconnect_secs: Option<&mut u64>,
) -> Result<Connection, ConnectError> {
    let (ws_url, cfg, service_id) = pull_endpoint(http, api_host, creds).await?;
    if let Some(secs) = reconnect_secs {
        *secs = cfg.reconnect_interval.clamp(2, 30);
    }
    info!("connecting to Feishu WebSocket long connection");
    let (socket, _) = tokio_tungstenite::connect_async(ws_url)
        .await
        .map_err(|err| match err {
            WsError::Url(_) | WsError::HttpFormat(_) => ConnectError::Rejected,
            WsError::Http(resp) if rejected(resp.status()) => ConnectError::Rejected,
            _ => ConnectError::Handshake,
        })?;
    Ok(Connection {
        socket,
        cfg,
        service_id,
    })
}

async fn pull_endpoint(
    http: &reqwest::Client,
    api_host: &str,
    creds: &FeishuCredentials,
) -> Result<(String, ClientConfig, i32), ConnectError> {
    let url = format!("{}/callback/ws/endpoint", api_host.trim_end_matches('/'));
    let response = http
        .post(&url)
        .header("locale", "zh")
        .json(&json!({
            "AppID": creds.app_id,
            "AppSecret": creds.app_secret,
        }))
        .send()
        .await
        .map_err(|_| ConnectError::Endpoint)?;
    if rejected(response.status()) {
        return Err(ConnectError::Rejected);
    }
    let resp: WsEndpointResp = response
        .error_for_status()
        .map_err(|_| ConnectError::Endpoint)?
        .json()
        .await
        .map_err(|_| ConnectError::Endpoint)?;
    // Lark WS endpoint: system busy and internal error are retryable.
    match resp.code {
        0 => {}
        1 | 1_000_040_343 => return Err(ConnectError::Endpoint),
        _ => return Err(ConnectError::Rejected),
    }
    let data = resp.data.ok_or(ConnectError::Endpoint)?;
    let parsed = Url::parse(&data.url).map_err(|_| ConnectError::Rejected)?;
    let service_id = parsed
        .query_pairs()
        .find(|(k, _)| k == "service_id")
        .and_then(|(_, v)| v.parse::<i32>().ok())
        .unwrap_or(0);
    Ok((data.url, data.client_config, service_id))
}

/// ACK carrying a card callback response, as the official SDKs send it:
/// `{"code":200,"data":<base64 of the response JSON>}`.
fn card_ack(frame: Frame, mut headers: Vec<Header>, start: Instant, response: &Value) -> Frame {
    use base64::Engine as _;
    headers.push(Header {
        key: "biz_rt".into(),
        value: start.elapsed().as_millis().to_string(),
    });
    let data = base64::engine::general_purpose::STANDARD.encode(response.to_string());
    Frame {
        headers,
        payload: json!({ "code": 200, "data": data }).to_string().into_bytes(),
        ..frame
    }
}

async fn serve_connection(
    Connection {
        socket: ws_stream,
        service_id,
        mut cfg,
    }: Connection,
    event_tx: &mpsc::UnboundedSender<Value>,
    app_id: &str,
    config_review: Option<Arc<ConfigReview>>,
) -> Result<()> {
    info!("Feishu WebSocket connected");
    let (mut sink, mut stream) = ws_stream.split();
    let mut ping_interval = tokio::time::interval(Duration::from_secs(cfg.ping_interval.max(15)));
    ping_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

    let mut fragments: HashMap<String, FragmentBucket> = HashMap::new();
    // Card callbacks answer in their ACK; slow ones finish off the read loop.
    let (ack_tx, mut ack_rx) = mpsc::unbounded_channel::<Frame>();

    loop {
        tokio::select! {
            Some(ack) = ack_rx.recv() => {
                sink.send(WsMsg::Binary(ack.encode_to_vec().into())).await?;
            }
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
                                let parsed = serde_json::from_slice::<Value>(&raw_json);
                                if let Ok(ev) = &parsed
                                    && ev.pointer("/header/event_type").and_then(Value::as_str)
                                        == Some("card.action.trigger")
                                {
                                    let feature = ev
                                        .pointer("/event/action/value/feature")
                                        .and_then(|v| v.as_str())
                                        .unwrap_or("");
                                    info!(
                                        frame_type = msg_type,
                                        feature,
                                        handler = config_review.is_some(),
                                        "Feishu card action received"
                                    );
                                }
                                // Card callbacks arrive as "card" or "event" frames
                                // depending on the callback version; both answer in the ACK.
                                if let (Ok(ev), Some(handler)) = (&parsed, &config_review)
                                    && config_review::is_config_review(ev)
                                {
                                    let (ev, handler, app_id, ack_tx) =
                                        (ev.clone(), handler.clone(), app_id.to_string(), ack_tx.clone());
                                    let headers = frame.headers.clone();
                                    let frame = Frame { payload: Vec::new(), ..frame };
                                    tokio::spawn(async move {
                                        let response = handler.respond(&app_id, &ev).await;
                                        let _ = ack_tx.send(card_ack(frame, headers, start, &response));
                                    });
                                    continue;
                                }
                                if let Ok(ev) = parsed {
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

    #[tokio::test(start_paused = true)]
    async fn staged_attempts_share_one_deadline_and_drop_before_retry() {
        for succeed in [true, false] {
            let start = Instant::now();
            let mut times = vec![];
            let lock = tokio::sync::Mutex::new(());
            let result = first_connection(start + Duration::from_secs(60), || {
                times.push(start.elapsed().as_secs());
                let i = times.len();
                let exclusive = lock.try_lock().expect("overlapping attempts");
                async move {
                    if i == 1 {
                        return Err(ConnectError::Endpoint);
                    }
                    if succeed && i == 3 {
                        tokio::time::sleep(Duration::from_secs(7)).await;
                    } else {
                        tokio::time::sleep(Duration::from_secs(20)).await;
                    }
                    Ok(exclusive)
                }
            })
            .await;
            if succeed {
                assert!(result.is_ok());
                assert_eq!(times, [0, 1, 18]);
                assert_eq!(start.elapsed().as_secs(), 25);
            } else {
                assert!(result.is_err());
                assert_eq!(times, [0, 1, 18, 37, 56]);
                assert_eq!(start.elapsed().as_secs(), 60);
            }
            drop(result);
            assert!(lock.try_lock().is_ok());
        }
    }

    #[tokio::test(start_paused = true)]
    async fn rejected_and_late_handshakes_cannot_start_a_receiver() {
        let start = Instant::now();
        let rejected = first_connection(start + Duration::from_secs(60), || async {
            Err::<(), _>(ConnectError::Rejected)
        })
        .await;
        assert!(rejected.is_err());
        assert_eq!(start.elapsed(), Duration::ZERO);
        let late = first_connection(start + Duration::from_secs(5), || async {
            tokio::time::sleep(Duration::from_secs(5)).await;
            Ok(())
        })
        .await;
        assert!(late.is_err());
    }

    #[tokio::test]
    async fn cancelling_staged_start_drops_the_in_flight_socket() {
        use tokio::io::AsyncReadExt;
        use tokio::net::TcpListener;
        use tokio::time::timeout;
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let (tx, rx) = mpsc::unbounded_channel();
        let start = start_ws_loop(
            format!("http://{}", listener.local_addr().unwrap()),
            FeishuCredentials {
                app_id: "local".into(),
                app_secret: "test".into(),
                verification_token: None,
            },
            tx,
            Some(Instant::now() + Duration::from_secs(60)),
            None,
        );
        tokio::pin!(start);
        timeout(Duration::from_secs(3), async {
            let mut stream = tokio::select! {
                result = listener.accept() => result.unwrap().0,
                _ = &mut start => panic!("unexpected startup"),
            };
            drop(rx);
            assert!(start.await.is_err());
            stream.read_to_end(&mut vec![]).await.unwrap();
        })
        .await
        .unwrap();
    }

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
