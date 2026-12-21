use anyhow::{Context, Result, bail};
use reqwest::multipart::{Form, Part};
use serde_json::{Value, json};
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::Mutex;

use crate::config::FeishuCredentials;

#[derive(Clone)]
pub struct FeishuApi {
    http: reqwest::Client,
    api_host: String,
    creds: FeishuCredentials,
    token_cache: Arc<Mutex<Option<(String, Instant)>>>,
}

impl FeishuApi {
    pub fn new(api_host: impl Into<String>, creds: FeishuCredentials) -> Self {
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(30))
            .build()
            .expect("failed to build reqwest client");
        Self {
            http,
            api_host: api_host.into().trim_end_matches('/').to_string(),
            creds,
            token_cache: Arc::new(Mutex::new(None)),
        }
    }

    pub(crate) fn app_id(&self) -> &str {
        self.creds.app_id.trim()
    }

    pub async fn tenant_token(&self) -> Result<String> {
        {
            let guard = self.token_cache.lock().await;
            if let Some((tok, exp)) = guard.as_ref()
                && Instant::now() < *exp
            {
                return Ok(tok.clone());
            }
        }
        let url = format!("{}/open-apis/auth/v3/tenant_access_token/internal", self.api_host);
        let resp: Value = self
            .http
            .post(&url)
            .json(&json!({
                "app_id": self.creds.app_id,
                "app_secret": self.creds.app_secret,
            }))
            .send()
            .await?
            .json()
            .await?;
        let code = resp.get("code").and_then(|x| x.as_i64()).unwrap_or(-1);
        if code != 0 {
            let msg = resp.get("msg").and_then(|x| x.as_str()).unwrap_or("unknown");
            bail!("Feishu tenant_access_token failed (code={code}): {msg}");
        }
        let tok = resp
            .get("tenant_access_token")
            .and_then(|x| x.as_str())
            .context("missing tenant_access_token in response")?
            .to_string();
        let expire_secs = resp.get("expire").and_then(|x| x.as_u64()).unwrap_or(7200);
        let safe_ttl = expire_secs.saturating_sub(180).max(60);
        let mut guard = self.token_cache.lock().await;
        *guard = Some((tok.clone(), Instant::now() + Duration::from_secs(safe_ttl)));
        Ok(tok)
    }

    pub async fn get_bot_info(&self) -> Result<Value> {
        let tok = self.tenant_token().await?;
        let url = format!("{}/open-apis/bot/v3/info", self.api_host);
        let resp: Value = self.http.get(&url).bearer_auth(&tok).send().await?.json().await?;
        check_code(&resp, "bot/v3/info")?;
        Ok(resp)
    }

    pub async fn create_cardkit_card(&self, card_json: &Value) -> Result<String> {
        let tok = self.tenant_token().await?;
        let url = format!("{}/open-apis/cardkit/v1/cards", self.api_host);
        let data_str = serde_json::to_string(card_json)?;
        let resp: Value = self
            .http
            .post(&url)
            .bearer_auth(&tok)
            .json(&json!({
                "type": "card_json",
                "data": data_str
            }))
            .send()
            .await?
            .json()
            .await?;
        check_code(&resp, "cardkit/v1/cards create")?;
        resp.pointer("/data/card_id")
            .and_then(|x| x.as_str())
            .map(|s| s.to_string())
            .context("missing data.card_id in CardKit response")
    }

    pub async fn stream_cardkit_element(
        &self,
        card_id: &str,
        element_id: &str,
        content: &str,
        sequence: i64,
    ) -> Result<()> {
        let tok = self.tenant_token().await?;
        let url = format!(
            "{}/open-apis/cardkit/v1/cards/{card_id}/elements/{element_id}/content",
            self.api_host
        );
        let resp: Value = self
            .http
            .put(&url)
            .bearer_auth(&tok)
            .json(&json!({
                "content": content,
                "sequence": sequence,
                "uuid": uuid::Uuid::new_v4().to_string(),
            }))
            .send()
            .await?
            .json()
            .await?;
        check_code(&resp, "cardkit element content stream")
    }

    pub async fn update_cardkit_card(
        &self,
        card_id: &str,
        card_json: &Value,
        sequence: i64,
    ) -> Result<()> {
        let tok = self.tenant_token().await?;
        let url = format!("{}/open-apis/cardkit/v1/cards/{card_id}", self.api_host);
        let data_str = serde_json::to_string(card_json)?;
        let resp: Value = self
            .http
            .put(&url)
            .bearer_auth(&tok)
            .json(&json!({
                "card": {
                    "type": "card_json",
                    "data": data_str
                },
                "sequence": sequence,
                "uuid": uuid::Uuid::new_v4().to_string(),
            }))
            .send()
            .await?
            .json()
            .await?;
        check_code(&resp, "cardkit card update")
    }

    pub async fn set_cardkit_streaming(
        &self,
        card_id: &str,
        streaming_mode: bool,
        sequence: i64,
    ) -> Result<()> {
        let tok = self.tenant_token().await?;
        let url = format!("{}/open-apis/cardkit/v1/cards/{card_id}/settings", self.api_host);
        let settings = serde_json::to_string(&json!({
            "config": { "streaming_mode": streaming_mode }
        }))?;
        let resp: Value = self
            .http
            .patch(&url)
            .bearer_auth(&tok)
            .json(&json!({
                "settings": settings,
                "sequence": sequence,
                "uuid": uuid::Uuid::new_v4().to_string(),
            }))
            .send()
            .await?
            .json()
            .await?;
        check_code(&resp, "cardkit settings")
    }

    pub async fn send_message(
        &self,
        receive_id_type: &str,
        receive_id: &str,
        msg_type: &str,
        content_json: &str,
    ) -> Result<String> {
        let tok = self.tenant_token().await?;
        let url = format!(
            "{}/open-apis/im/v1/messages?receive_id_type={receive_id_type}",
            self.api_host
        );
        let resp: Value = self
            .http
            .post(&url)
            .bearer_auth(&tok)
            .json(&json!({
                "receive_id": receive_id,
                "msg_type": msg_type,
                "content": content_json,
                "uuid": uuid::Uuid::new_v4().to_string(),
            }))
            .send()
            .await?
            .json()
            .await?;
        check_code(&resp, "im/v1/messages send")?;
        Ok(resp
            .pointer("/data/message_id")
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .to_string())
    }

    pub async fn reply_message(
        &self,
        reply_to_message_id: &str,
        msg_type: &str,
        content_json: &str,
    ) -> Result<String> {
        let tok = self.tenant_token().await?;
        let url = format!(
            "{}/open-apis/im/v1/messages/{reply_to_message_id}/reply",
            self.api_host
        );
        let resp: Value = self
            .http
            .post(&url)
            .bearer_auth(&tok)
            .json(&json!({
                "msg_type": msg_type,
                "content": content_json,
                "uuid": uuid::Uuid::new_v4().to_string(),
            }))
            .send()
            .await?
            .json()
            .await?;
        check_code(&resp, "im/v1/messages reply")?;
        Ok(resp
            .pointer("/data/message_id")
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .to_string())
    }

    pub async fn send_image(
        &self,
        receive_id_type: &str,
        receive_id: &str,
        image_key: &str,
    ) -> Result<String> {
        let content = serde_json::to_string(&json!({ "image_key": image_key }))?;
        self.send_message(receive_id_type, receive_id, "image", &content)
            .await
    }

    pub async fn reply_image(&self, reply_to_message_id: &str, image_key: &str) -> Result<String> {
        let content = serde_json::to_string(&json!({ "image_key": image_key }))?;
        self.reply_message(reply_to_message_id, "image", &content)
            .await
    }

    pub async fn patch_message(&self, message_id: &str, content_json: &str) -> Result<()> {
        let tok = self.tenant_token().await?;
        let url = format!("{}/open-apis/im/v1/messages/{message_id}", self.api_host);
        let resp: Value = self
            .http
            .patch(&url)
            .bearer_auth(&tok)
            .json(&json!({ "content": content_json }))
            .send()
            .await?
            .json()
            .await?;
        check_code(&resp, "im/v1/messages patch")
    }

    pub async fn add_reaction(&self, message_id: &str, emoji_type: &str) -> Result<Option<String>> {
        let tok = self.tenant_token().await?;
        let url = format!(
            "{}/open-apis/im/v1/messages/{message_id}/reactions",
            self.api_host
        );
        let resp: Value = self
            .http
            .post(&url)
            .bearer_auth(&tok)
            .json(&json!({ "reaction_type": { "emoji_type": emoji_type } }))
            .send()
            .await?
            .json()
            .await?;
        if resp.get("code").and_then(|x| x.as_i64()) != Some(0) {
            return Ok(None);
        }
        Ok(resp
            .pointer("/data/reaction_id")
            .and_then(|x| x.as_str())
            .map(|s| s.to_string()))
    }

    pub async fn delete_reaction(&self, message_id: &str, reaction_id: &str) -> Result<()> {
        let tok = self.tenant_token().await?;
        let url = format!(
            "{}/open-apis/im/v1/messages/{message_id}/reactions/{reaction_id}",
            self.api_host
        );
        let _ = self.http.delete(&url).bearer_auth(&tok).send().await;
        Ok(())
    }

    pub async fn download_resource(
        &self,
        message_id: &str,
        file_key: &str,
        resource_type: &str,
        dest: &Path,
    ) -> Result<()> {
        let tok = self.tenant_token().await?;
        let url = format!(
            "{}/open-apis/im/v1/messages/{message_id}/resources/{file_key}?type={resource_type}",
            self.api_host
        );
        let resp = self.http.get(&url).bearer_auth(&tok).send().await?;
        if !resp.status().is_success() {
            bail!("download resource failed: HTTP {}", resp.status());
        }
        let bytes = resp.bytes().await?;
        if let Some(p) = dest.parent() {
            tokio::fs::create_dir_all(p).await?;
        }
        tokio::fs::write(dest, &bytes).await?;
        Ok(())
    }

    /// Fetch only the metadata used to revalidate a legacy handoff candidate.
    /// IDs come from local storage and must remain a single URL segment.
    async fn origin_metadata(&self, kind: &str, id: &str) -> Result<Value> {
        anyhow::ensure!(
            !id.is_empty()
                && id
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-')),
            "invalid Feishu resource ID"
        );
        let tok = self.tenant_token().await?;
        let url = format!("{}/open-apis/im/v1/{kind}/{id}", self.api_host);
        let response: Value = self
            .http
            .get(url)
            .bearer_auth(&tok)
            .timeout(Duration::from_secs(4))
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        check_code(&response, "Feishu origin lookup")?;
        Ok(response["data"].clone())
    }

    pub(crate) async fn is_private_chat(&self, chat: &str) -> Result<bool> {
        let data = self.origin_metadata("chats", chat).await?;
        anyhow::ensure!(
            data.get("chat_id").is_none_or(|id| id == chat)
                && data.get("app_id").is_none_or(|id| id == self.app_id()),
            "chat identity mismatch"
        );
        match data["chat_mode"].as_str() {
            Some("p2p") => Ok(true),
            Some("group" | "topic") => Ok(false),
            _ => bail!("unknown chat type"),
        }
    }

    pub(crate) async fn message_by_id(&self, id: &str) -> Result<Value> {
        let data = self.origin_metadata("messages", id).await?;
        let items = data["items"].as_array().context("missing message")?;
        let [item] = items.as_slice() else {
            bail!("ambiguous message")
        };
        anyhow::ensure!(item["message_id"] == id, "message identity mismatch");
        Ok(item.clone())
    }

    pub async fn list_recent_messages(&self, chat_id: &str, page_size: usize) -> Result<Vec<Value>> {
        let tok = self.tenant_token().await?;
        let url = format!("{}/open-apis/im/v1/messages", self.api_host);
        let resp: Value = self
            .http
            .get(&url)
            .bearer_auth(&tok)
            .query(&[
                ("container_id_type", "chat"),
                ("container_id", chat_id),
                ("sort_type", "ByCreateTimeDesc"),
                ("page_size", &page_size.clamp(1, 20).to_string()),
            ])
            .send()
            .await?
            .json()
            .await?;
        check_code(&resp, "im/v1/messages list")?;
        Ok(resp
            .pointer("/data/items")
            .and_then(|x| x.as_array())
            .cloned()
            .unwrap_or_default())
    }

    pub async fn send_markdown_post(&self, chat_id: &str, markdown: &str) -> Result<String> {
        let content = serde_json::to_string(&json!({
            "zh_cn": { "content": [[{ "tag": "md", "text": markdown }]] }
        }))?;
        self.send_message("chat_id", chat_id, "post", &content).await
    }

    pub async fn upload_image(&self, path: &Path) -> Result<String> {
        let bytes = tokio::fs::read(path).await?;
        let filename = path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("image.png");
        self.upload_image_bytes(bytes, filename).await
    }

    pub async fn upload_image_bytes(&self, bytes: Vec<u8>, filename: &str) -> Result<String> {
        let tok = self.tenant_token().await?;
        let url = format!("{}/open-apis/im/v1/images", self.api_host);
        let safe_name = if filename.trim().is_empty() {
            "image.png".to_string()
        } else {
            filename.to_string()
        };
        let form = Form::new()
            .text("image_type", "message")
            .part("image", Part::bytes(bytes).file_name(safe_name));
        let resp: Value = self
            .http
            .post(&url)
            .bearer_auth(&tok)
            .multipart(form)
            .send()
            .await?
            .json()
            .await?;
        check_code(&resp, "im/v1/images upload")?;
        resp.pointer("/data/image_key")
            .and_then(|x| x.as_str())
            .map(|s| s.to_string())
            .context("missing data.image_key")
    }
}

fn check_code(resp: &Value, op: &str) -> Result<()> {
    let code = resp.get("code").and_then(|x| x.as_i64()).unwrap_or(-1);
    if code != 0 {
        let msg = resp.get("msg").and_then(|x| x.as_str()).unwrap_or("unknown");
        bail!("Feishu API {op} failed (code={code}): {msg}");
    }
    Ok(())
}
