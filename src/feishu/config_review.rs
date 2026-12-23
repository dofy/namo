//! Forwards Admin Console config-review card decisions to the Admin Console
//! backend.
//!
//! Admin Console sends review cards through this agent's Feishu app. Their
//! "approve" and "reject" buttons carry `feature = "admin-config-review-v1"`.
//! Feishu delivers the click (`card.action.trigger`) over the WebSocket long
//! connection; this module seals the decision as a compact JWE (`dir` +
//! `A256GCM`, `iss = "octo"`), posts it to
//! `<origin>/internal/config-review/feishu/decision`, opens the sealed receipt
//! and turns it into the Feishu callback response (toast plus optional card).
//!
//! Origins and keys come from an env file named in `agent.toml`
//! (`[feishu.config_review].env_file`). The file is read on every click, so
//! edits take effect without a restart, and the keys never enter the engine
//! environment:
//!
//! ```text
//! CONFIG_REVIEW_FEISHU_STAGING_ORIGIN=...
//! CONFIG_REVIEW_FEISHU_STAGING_CALLBACK_SECRET=<43-char base64url key>
//! CONFIG_REVIEW_FEISHU_PRODUCTION_ORIGIN=...
//! CONFIG_REVIEW_FEISHU_PRODUCTION_CALLBACK_SECRET=<43-char base64url key>
//! ```

use aes_gcm::aead::{Aead, KeyInit, Payload};
use aes_gcm::{Aes256Gcm, Nonce};
use anyhow::{Context, Result, bail};
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD as B64URL;
use rand::RngCore;
use serde_json::{Map, Value, json};
use std::collections::{HashMap, HashSet};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tracing::{info, warn};
use url::Url;

pub const FEATURE: &str = "admin-config-review-v1";
const ROUTE: &str = "/internal/config-review/feishu/decision";
const PRODUCTION_PRIVATE_ORIGIN: &str =
    "http://private-094fc6edb6898510.elb.us-east-2.amazonaws.com:10008";
/// Feishu waits 3 s for a card callback answer; leave room for the reply.
const REQUEST_TIMEOUT: Duration = Duration::from_millis(2300);
const TOKEN_TTL_SECS: u64 = 60;
const JWE_HEADER: &str = r#"{"alg":"dir","enc":"A256GCM"}"#;

pub struct ConfigReview {
    env_file: PathBuf,
    pending: Mutex<HashSet<String>>,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Target {
    Staging,
    Production,
}

impl Target {
    fn env_prefix(self) -> &'static str {
        match self {
            Target::Staging => "CONFIG_REVIEW_FEISHU_STAGING",
            Target::Production => "CONFIG_REVIEW_FEISHU_PRODUCTION",
        }
    }
}

fn toast(kind: &str, content: &str) -> Value {
    json!({ "toast": { "type": kind, "content": content } })
}

fn status_text(state: &str) -> Option<&'static str> {
    Some(match state {
        "approved" => "已批准，等待发布",
        "publishing" => "已批准，正在发布",
        "published" => "配置已发布",
        "rejected" => "申请已驳回",
        "conflict" => "发布遇到版本冲突，请基于最新版重新提审",
        "publish_failed" => "发布失败，请查看申请详情",
        _ => return None,
    })
}

fn str_at<'a>(v: &'a Value, ptr: &str) -> Option<&'a str> {
    v.pointer(ptr)
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
}

/// True when the card event is a config-review button click.
pub fn is_config_review(ev: &Value) -> bool {
    str_at(ev, "/header/event_type") == Some("card.action.trigger")
        && str_at(ev, "/event/action/value/feature") == Some(FEATURE)
}

struct Decision {
    target: Target,
    body: Value,
    pending_key: String,
}

/// Validates the click. `Err` carries the toast to show the clicker.
fn parse_decision(ev: &Value, app_id: &str) -> std::result::Result<Decision, Value> {
    let unverified = || toast("error", "无法核实审核操作或点击人");
    let value = ev.pointer("/event/action/value").ok_or_else(unverified)?;
    let environment = value.get("environment").and_then(Value::as_str);
    let target = match environment {
        Some("staging") => Target::Staging,
        Some("production") => Target::Production,
        _ => return Err(unverified()),
    };
    let action = value.get("action").and_then(Value::as_str);
    let tenant = str_at(ev, "/header/tenant_key");
    let open_id = str_at(ev, "/event/operator/open_id");
    let event_id = str_at(ev, "/header/event_id");
    let message_id = str_at(ev, "/event/context/open_message_id");
    let (Some(action), Some(tenant), Some(open_id), Some(event_id), Some(message_id)) =
        (action, tenant, open_id, event_id, message_id)
    else {
        return Err(unverified());
    };
    if app_id.is_empty()
        || str_at(ev, "/header/app_id") != Some(app_id)
        || str_at(ev, "/event/operator/tenant_key").is_some_and(|t| t != tenant)
        || !matches!(action, "approve" | "reject")
    {
        return Err(unverified());
    }
    let reason = if action == "reject" {
        str_at(ev, "/event/action/form_value/reason")
            .map(str::trim)
            .unwrap_or("")
    } else {
        ""
    };
    if action == "reject" && (reason.is_empty() || reason.chars().count() > 512) {
        return Err(toast("error", "请填写驳回原因（1–512 字）"));
    }
    let body = json!({
        "environment": environment,
        "module": value.get("module").cloned().unwrap_or(Value::Null),
        "id": value.get("id").cloned().unwrap_or(Value::Null),
        "deliveryId": value.get("deliveryId").cloned().unwrap_or(Value::Null),
        "action": action,
        "reason": reason,
        "app": app_id,
        "tenant": tenant,
        "openId": open_id,
        "eventId": event_id,
        "messageId": message_id,
    });
    let pending_key =
        serde_json::to_string(&[app_id, tenant, open_id, message_id]).unwrap_or_default();
    Ok(Decision {
        target,
        body,
        pending_key,
    })
}

fn read_env_file(path: &PathBuf) -> HashMap<String, String> {
    let Ok(raw) = std::fs::read_to_string(path) else {
        return HashMap::new();
    };
    raw.lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .filter_map(|l| l.strip_prefix("export ").unwrap_or(l).split_once('='))
        .map(|(k, v)| {
            (
                k.trim().to_string(),
                v.trim().trim_matches('"').trim_matches('\'').to_string(),
            )
        })
        .collect()
}

fn valid_key(secret: &str) -> Option<[u8; 32]> {
    if secret.len() != 43
        || !secret
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return None;
    }
    let raw = B64URL.decode(secret).ok()?;
    // Reject non-canonical encodings, as Admin Console does.
    if B64URL.encode(&raw) != secret {
        return None;
    }
    raw.try_into().ok()
}

fn is_private_v4(ip: &Ipv4Addr) -> bool {
    let [a, b, ..] = ip.octets();
    a == 10 || (a == 172 && (16..=31).contains(&b)) || (a == 192 && b == 168)
}

fn private_elb_host(host: &str) -> bool {
    host.strip_prefix("private-")
        .and_then(|h| h.strip_suffix(".elb.us-east-2.amazonaws.com"))
        .is_some_and(|mid| {
            !mid.is_empty()
                && mid
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        })
}

/// Plain HTTP is allowed only for the private load balancer of each environment
/// (resolved and pinned to private IPv4) and, for staging, local or private
/// addresses. Returns the pinned addresses when DNS pinning applies.
enum Route {
    Direct,
    Pinned(String, Vec<SocketAddr>),
}

async fn route_for(url: &Url, target: Target) -> Option<Route> {
    match url.scheme() {
        "https" => return Some(Route::Direct),
        "http" => {}
        _ => return None,
    }
    let host = url.host_str()?.to_string();
    let elb = match target {
        Target::Production => url.origin().ascii_serialization() == PRODUCTION_PRIVATE_ORIGIN,
        Target::Staging => url.port() == Some(10007) && private_elb_host(&host),
    };
    if elb {
        let port = url.port_or_known_default()?;
        let addrs: Vec<SocketAddr> = tokio::net::lookup_host((host.as_str(), port))
            .await
            .ok()?
            .collect();
        let all_private = !addrs.is_empty()
            && addrs
                .iter()
                .all(|a| matches!(a.ip(), IpAddr::V4(v4) if is_private_v4(&v4)));
        return all_private.then_some(Route::Pinned(host, addrs));
    }
    if target != Target::Staging {
        return None;
    }
    let local = match url.host()? {
        url::Host::Ipv4(ip) => is_private_v4(&ip) || ip.is_loopback(),
        url::Host::Ipv6(ip) => ip.is_loopback(),
        url::Host::Domain(d) => d == "localhost",
    };
    local.then_some(Route::Direct)
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Compact JWE with `alg = dir`, `enc = A256GCM` (RFC 7516).
pub(crate) fn seal(key: &[u8; 32], claims: &Value) -> Result<String> {
    let header = B64URL.encode(JWE_HEADER);
    let mut iv = [0u8; 12];
    rand::thread_rng().fill_bytes(&mut iv);
    let plaintext = serde_json::to_vec(claims)?;
    let cipher = Aes256Gcm::new_from_slice(key).context("AES key")?;
    let sealed = cipher
        .encrypt(
            Nonce::from_slice(&iv),
            Payload {
                msg: &plaintext,
                aad: header.as_bytes(),
            },
        )
        .map_err(|_| anyhow::anyhow!("JWE encrypt failed"))?;
    let (ct, tag) = sealed.split_at(sealed.len() - 16);
    Ok(format!(
        "{header}..{}.{}.{}",
        B64URL.encode(iv),
        B64URL.encode(ct),
        B64URL.encode(tag)
    ))
}

pub(crate) fn open(key: &[u8; 32], token: &str) -> Result<Map<String, Value>> {
    let parts: Vec<&str> = token.trim().split('.').collect();
    let [header_b64, enc_key, iv, ct, tag] = parts.as_slice() else {
        bail!("not a compact JWE");
    };
    let header: Value = serde_json::from_slice(&B64URL.decode(header_b64)?)?;
    if !enc_key.is_empty()
        || header.get("alg").and_then(Value::as_str) != Some("dir")
        || header.get("enc").and_then(Value::as_str) != Some("A256GCM")
        || header.get("crit").is_some()
        || header.get("zip").is_some()
    {
        bail!("unexpected JWE header");
    }
    let iv = B64URL.decode(iv)?;
    if iv.len() != 12 {
        bail!("bad IV");
    }
    let mut sealed = B64URL.decode(ct)?;
    let tag = B64URL.decode(tag)?;
    if tag.len() != 16 {
        bail!("bad tag");
    }
    sealed.extend_from_slice(&tag);
    let cipher = Aes256Gcm::new_from_slice(key).context("AES key")?;
    let plain = cipher
        .decrypt(
            Nonce::from_slice(&iv),
            Payload {
                msg: &sealed,
                aad: header_b64.as_bytes(),
            },
        )
        .map_err(|_| anyhow::anyhow!("JWE decrypt failed"))?;
    match serde_json::from_slice(&plain)? {
        Value::Object(map) => Ok(map),
        _ => bail!("JWE claims are not an object"),
    }
}

fn audience_matches(claims: &Map<String, Value>, expected: &str) -> bool {
    match claims.get("aud") {
        Some(Value::String(s)) => s == expected,
        Some(Value::Array(a)) => a.iter().any(|v| v.as_str() == Some(expected)),
        _ => false,
    }
}

/// Checks a receipt like `jose.jwtDecrypt` with `maxTokenAge: 60s`.
fn receipt_valid(claims: &Map<String, Value>, issuer: &str, nonce: &str) -> bool {
    let now = now_secs();
    let num = |k: &str| claims.get(k).and_then(Value::as_u64);
    claims.get("iss").and_then(Value::as_str) == Some(issuer)
        && audience_matches(claims, "octo")
        && claims.get("jti").and_then(Value::as_str) == Some(nonce)
        && num("exp").is_some_and(|exp| exp > now)
        && num("iat").is_some_and(|iat| iat <= now + 5 && now.saturating_sub(iat) <= TOKEN_TTL_SECS)
}

/// Handler for the agent's `[feishu.config_review]` section, if configured.
pub fn from_bundle(bundle: &crate::config::AgentBundle) -> Option<std::sync::Arc<ConfigReview>> {
    let section = bundle.config.feishu.as_ref()?.config_review.as_ref()?;
    let env_file = crate::config::expand_tilde(&section.env_file);
    info!(env_file = %env_file.display(), "config-review card callbacks enabled");
    Some(std::sync::Arc::new(ConfigReview::new(env_file)))
}

impl ConfigReview {
    pub fn new(env_file: PathBuf) -> Self {
        Self {
            env_file,
            pending: Mutex::new(HashSet::new()),
        }
    }

    /// Answers a config-review click with a Feishu callback response.
    pub async fn respond(&self, app_id: &str, ev: &Value) -> Value {
        let decision = match parse_decision(ev, app_id) {
            Ok(d) => d,
            Err(t) => return t,
        };
        let env = read_env_file(&self.env_file);
        let prefix = decision.target.env_prefix();
        let key = env
            .get(&format!("{prefix}_CALLBACK_SECRET"))
            .and_then(|s| valid_key(s));
        let origin = env
            .get(&format!("{prefix}_ORIGIN"))
            .filter(|s| !s.is_empty());
        let (Some(key), Some(origin)) = (key, origin) else {
            return toast("error", "此环境尚未开通飞书审核，请进入 Console");
        };
        if !self
            .pending
            .lock()
            .unwrap()
            .insert(decision.pending_key.clone())
        {
            return toast("info", "正在提交审核决定，请稍候");
        }
        let result =
            tokio::time::timeout(REQUEST_TIMEOUT, self.forward(&key, origin, &decision)).await;
        self.pending.lock().unwrap().remove(&decision.pending_key);
        match result {
            Ok(Ok(response)) => response,
            Ok(Err(e)) => {
                warn!(target = ?decision.target, "config-review forward failed: {e:#}");
                toast("error", "暂时无法确认审核结果，请重试或查看申请详情")
            }
            // A timeout may follow a committed decision; retrying is idempotent.
            Err(_) => {
                warn!(target = ?decision.target, "config-review forward timed out");
                toast("error", "暂时无法确认审核结果，请重试或查看申请详情")
            }
        }
    }

    async fn forward(&self, key: &[u8; 32], origin: &str, d: &Decision) -> Result<Value> {
        let url = Url::parse(origin)
            .context("origin")?
            .join(ROUTE)
            .context("route")?;
        let Some(route) = route_for(&url, d.target).await else {
            return Ok(toast(
                "error",
                "审核服务地址需要 HTTPS 或此环境指定的私网地址",
            ));
        };
        let mut builder = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(REQUEST_TIMEOUT)
            .no_proxy();
        if let Route::Pinned(host, addrs) = &route {
            builder = builder.resolve_to_addrs(host, addrs);
        }
        let http = builder.build()?;
        let environment = d.body["environment"].as_str().unwrap_or_default();
        let audience = format!("admin-config-review/{environment}");
        let nonce = uuid::Uuid::new_v4().to_string();
        let now = now_secs();
        let token = seal(
            key,
            &json!({
                "decision": d.body,
                "iss": "octo",
                "aud": audience,
                "jti": nonce,
                "iat": now,
                "exp": now + TOKEN_TTL_SECS,
            }),
        )?;
        let resp = http
            .post(url)
            .header("content-type", "application/jose")
            .body(token)
            .send()
            .await?;
        let status = resp.status();
        let receipt =
            open(key, &resp.text().await?).with_context(|| format!("receipt (HTTP {status})"))?;
        if !receipt_valid(&receipt, &audience, &nonce) {
            bail!("receipt claims rejected (HTTP {status})");
        }
        if !status.is_success() {
            return match receipt.get("error").and_then(Value::as_str) {
                Some(err) => Ok(toast("error", err)),
                None => bail!("HTTP {status} without error"),
            };
        }
        let state = receipt
            .get("state")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let Some(text) = status_text(state) else {
            bail!("unknown review state {state:?}");
        };
        info!(target = ?d.target, state, "config-review decision forwarded");
        let kind = if matches!(state, "publish_failed" | "conflict") {
            "error"
        } else {
            "success"
        };
        let mut out = toast(kind, text);
        if let Some(card) = receipt
            .get("card")
            .filter(|c| c.get("schema").and_then(Value::as_str) == Some("2.0"))
        {
            out["card"] = json!({ "type": "raw", "data": card });
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEY: [u8; 32] = [7u8; 32];

    fn click(action: &str, reason: Option<&str>) -> Value {
        let mut ev = json!({
            "schema": "2.0",
            "header": {
                "event_id": "ev-1", "event_type": "card.action.trigger",
                "app_id": "cli_test", "tenant_key": "tenant-1"
            },
            "event": {
                "operator": { "open_id": "ou_1", "tenant_key": "tenant-1" },
                "action": { "value": {
                    "feature": FEATURE, "environment": "staging",
                    "module": "00000000-0000-4000-8000-000000000001",
                    "id": "00000000-0000-4000-8000-000000000002",
                    "deliveryId": "00000000-0000-4000-8000-000000000003",
                    "action": action
                }},
                "context": { "open_message_id": "om_1", "open_chat_id": "oc_1" }
            }
        });
        if let Some(r) = reason {
            ev["event"]["action"]["form_value"] = json!({ "reason": r });
        }
        ev
    }

    #[test]
    fn jwe_roundtrip_and_tamper_detection() {
        let claims = json!({ "jti": "n", "hello": "世界" });
        let token = seal(&KEY, &claims).unwrap();
        assert_eq!(token.split('.').count(), 5);
        assert_eq!(token.split('.').nth(1), Some(""));
        let opened = open(&KEY, &token).unwrap();
        assert_eq!(opened.get("hello").and_then(Value::as_str), Some("世界"));
        let mut parts: Vec<String> = token.split('.').map(String::from).collect();
        parts[3] = B64URL.encode(b"tampered-ciphertext");
        assert!(open(&KEY, &parts.join(".")).is_err());
        assert!(open(&[8u8; 32], &token).is_err());
    }

    #[test]
    fn decision_mirrors_admin_console_payload() {
        let d = parse_decision(&click("approve", None), "cli_test").unwrap();
        assert_eq!(d.target, Target::Staging);
        let keys: Vec<&str> = d
            .body
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        for k in [
            "environment",
            "app",
            "tenant",
            "openId",
            "messageId",
            "eventId",
            "deliveryId",
            "module",
            "id",
            "action",
            "reason",
        ] {
            assert!(keys.contains(&k), "missing {k}");
        }
        assert_eq!(keys.len(), 11, "Admin Console payload is strict");
        assert_eq!(d.body["reason"], "");
        assert_eq!(d.body["openId"], "ou_1");
    }

    #[test]
    fn reject_needs_reason_and_app_must_match() {
        let err = parse_decision(&click("reject", Some("  ")), "cli_test")
            .err()
            .unwrap();
        assert_eq!(err["toast"]["content"], "请填写驳回原因（1–512 字）");
        let ok = parse_decision(&click("reject", Some(" 不对 ")), "cli_test").unwrap();
        assert_eq!(ok.body["reason"], "不对");
        let err = parse_decision(&click("approve", None), "cli_other")
            .err()
            .unwrap();
        assert_eq!(err["toast"]["content"], "无法核实审核操作或点击人");
    }

    #[test]
    fn key_must_be_canonical_43_char_base64url() {
        let good = B64URL.encode([1u8; 32]);
        assert!(valid_key(&good).is_some());
        assert!(valid_key(&good[..42]).is_none());
        assert!(valid_key(&format!("{}=", &good[..42])).is_none());
    }

    #[test]
    fn receipt_claims_checked() {
        let now = now_secs();
        let ok = json!({ "iss": "admin-config-review/staging", "aud": "octo", "jti": "n", "iat": now, "exp": now + 60 });
        let ok = ok.as_object().unwrap();
        assert!(receipt_valid(ok, "admin-config-review/staging", "n"));
        assert!(!receipt_valid(ok, "admin-config-review/production", "n"));
        assert!(!receipt_valid(ok, "admin-config-review/staging", "other"));
        let stale =
            json!({ "iss": "i", "aud": "octo", "jti": "n", "iat": now - 120, "exp": now + 60 });
        assert!(!receipt_valid(stale.as_object().unwrap(), "i", "n"));
    }

    #[tokio::test]
    async fn only_allowed_plain_http_origins() {
        let u = |s: &str| Url::parse(s).unwrap();
        assert!(
            route_for(&u("https://example.com/x"), Target::Production)
                .await
                .is_some()
        );
        assert!(
            route_for(&u("http://example.com/x"), Target::Production)
                .await
                .is_none()
        );
        assert!(
            route_for(&u("http://10.0.0.5:3002/x"), Target::Production)
                .await
                .is_none()
        );
        assert!(
            route_for(&u("http://10.0.0.5:3002/x"), Target::Staging)
                .await
                .is_some()
        );
        assert!(
            route_for(&u("http://127.0.0.1:3002/x"), Target::Staging)
                .await
                .is_some()
        );
        assert!(
            route_for(&u("http://8.8.8.8/x"), Target::Staging)
                .await
                .is_none()
        );
        assert!(private_elb_host(
            "private-094fc6edb6898510.elb.us-east-2.amazonaws.com"
        ));
        assert!(!private_elb_host(
            "private-x.elb.us-east-2.amazonaws.com.evil.com"
        ));
    }

    #[test]
    fn env_file_parsing() {
        let dir = std::env::temp_dir().join(format!("namo-cr-{}", uuid::Uuid::new_v4()));
        std::fs::write(&dir, "# c\nexport A=1\nB=\"two\"\n\nC='3'\n").unwrap();
        let env = read_env_file(&dir);
        std::fs::remove_file(&dir).ok();
        assert_eq!(env.get("A").map(String::as_str), Some("1"));
        assert_eq!(env.get("B").map(String::as_str), Some("two"));
        assert_eq!(env.get("C").map(String::as_str), Some("3"));
    }

    /// End-to-end against a fake Admin Console that mirrors cardCallback.ts.
    #[tokio::test]
    async fn forwards_and_maps_receipt_to_toast_and_card() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = vec![0u8; 16 * 1024];
            let mut n = 0;
            let body = loop {
                n += sock.read(&mut buf[n..]).await.unwrap();
                let text = String::from_utf8_lossy(&buf[..n]).to_string();
                if let Some((head, body)) = text.split_once("\r\n\r\n") {
                    assert!(head.starts_with("POST /internal/config-review/feishu/decision "));
                    assert!(
                        head.to_ascii_lowercase()
                            .contains("content-type: application/jose")
                    );
                    let len: usize = head
                        .lines()
                        .find_map(|l| {
                            l.to_ascii_lowercase()
                                .strip_prefix("content-length: ")
                                .map(|v| v.trim().parse().unwrap())
                        })
                        .unwrap();
                    if body.len() >= len {
                        break body[..len].to_string();
                    }
                }
            };
            let claims = open(&KEY, &body).unwrap();
            assert_eq!(claims["iss"], "octo");
            assert_eq!(claims["aud"], "admin-config-review/staging");
            assert_eq!(claims["decision"]["action"], "approve");
            let now = now_secs();
            let receipt = seal(
                &KEY,
                &json!({
                    "state": "published",
                    "card": { "schema": "2.0", "body": {} },
                    "iss": "admin-config-review/staging", "aud": "octo",
                    "jti": claims["jti"], "iat": now, "exp": now + 60
                }),
            )
            .unwrap();
            let resp = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: application/jose\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{receipt}",
                receipt.len()
            );
            sock.write_all(resp.as_bytes()).await.unwrap();
        });
        let env_file = std::env::temp_dir().join(format!("namo-cr-{}", uuid::Uuid::new_v4()));
        std::fs::write(
            &env_file,
            format!(
                "CONFIG_REVIEW_FEISHU_STAGING_ORIGIN=http://{addr}\nCONFIG_REVIEW_FEISHU_STAGING_CALLBACK_SECRET={}\n",
                B64URL.encode(KEY)
            ),
        )
        .unwrap();
        let cr = ConfigReview::new(env_file.clone());
        let out = cr.respond("cli_test", &click("approve", None)).await;
        std::fs::remove_file(&env_file).ok();
        server.await.unwrap();
        assert_eq!(out["toast"]["type"], "success");
        assert_eq!(out["toast"]["content"], "配置已发布");
        assert_eq!(out["card"]["type"], "raw");
        assert_eq!(out["card"]["data"]["schema"], "2.0");
    }

    #[tokio::test]
    async fn missing_env_file_tells_user_to_use_console() {
        let cr = ConfigReview::new(PathBuf::from("/nonexistent/namo-config-review.env"));
        let out = cr.respond("cli_test", &click("approve", None)).await;
        assert_eq!(
            out["toast"]["content"],
            "此环境尚未开通飞书审核，请进入 Console"
        );
    }
}
