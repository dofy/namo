pub mod codex;
pub mod custom;
pub mod pty_acp;
pub mod stream_json;

use anyhow::{Result, bail};
use base64::Engine as _;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use tokio::sync::mpsc;

use crate::config::{ProviderSpec, ProvidersFile};

/// Feishu's maximum uploadable image size (10 MiB).
pub const MAX_OUTBOUND_IMAGE_BYTES: usize = 10 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OutboundImage {
    /// Local image file produced on disk during a turn.
    Path {
        path: PathBuf,
        alt: Option<String>,
    },
    /// In-memory encoded image bytes (e.g. HTTP multimodal response or MCP base64 image block).
    Bytes {
        filename: String,
        bytes: Vec<u8>,
        alt: Option<String>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum EngineProtocol {
    AgyStreamJson,
    ClaudeStreamJson,
    CodexJson,
    Pty,
    Oneshot,
    Http,
}

#[derive(Debug, Clone)]
pub struct ResolvedEngine {
    pub name: String,
    pub protocol: EngineProtocol,
    pub command: String,
    pub args: Vec<String>,
    pub extra_args: Vec<String>,
    pub model: Option<String>,
    pub url: Option<String>,
    pub api_key_env: Option<String>,
    pub stream_options: bool,
    pub env: HashMap<String, String>,
}

#[derive(Debug, Clone)]
pub struct TurnRequest {
    pub prompt: String,
    pub system_prompt: Option<String>,
    pub session_id: Option<String>,
    pub workdir: PathBuf,
    pub env: HashMap<String, String>,
    pub extra_args: Vec<String>,
    pub model_override: Option<String>,
    pub timeout_secs: u64,
}

#[derive(Debug, Clone)]
pub struct TurnSummary {
    pub text: String,
    pub session_id: Option<String>,
    pub model: Option<String>,
    pub tokens: Option<u64>,
    pub duration_ms: u64,
    pub steps: Vec<ToolStepInfo>,
    /// Local files or in-memory images produced during this turn across any engine.
    pub generated_images: Vec<OutboundImage>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolStepInfo {
    pub name: String,
    pub summary: String,
    pub done: bool,
    pub duration_ms: Option<u64>,
}

#[derive(Debug, Clone)]
pub enum StreamEvent {
    Init {
        session_id: Option<String>,
        /// Only the engine's own response, never the requested model.
        model: Option<String>,
    },
    Thinking(String),
    TextDelta(String),
    ToolStep(ToolStepInfo),
    Done(TurnSummary),
    Error(String),
}

pub(crate) fn status_name(value: &str) -> Option<&str> {
    let value = value.trim();
    (!value.is_empty()
        && value.len() <= 256
        && !value.contains(char::is_control)
        && !value.contains(['?', '=', '`'])
        && !value.contains("://")
        && !value.starts_with("sk-")
        && !value.to_ascii_lowercase().starts_with("bearer "))
    .then_some(value)
}

pub fn model_status(
    override_model: Option<&str>,
    configured: Option<&str>,
    default: Option<&str>,
    reported: Option<&str>,
) -> String {
    let (requested, source) = if let Some(name) = override_model {
        (name, "override")
    } else if let Some(name) = configured {
        (name, "config")
    } else {
        (default.unwrap_or("unknown"), "engine default")
    };
    let requested = status_name(requested).unwrap_or("unknown");
    match reported.and_then(status_name) {
        Some(actual) if actual != requested => {
            format!("{actual} (reported by engine) · {requested} ({source})")
        }
        Some(actual) => format!("{actual} (reported by engine, {source})"),
        None => format!("{requested} ({source})"),
    }
}

pub fn resolve_engine(name: &str, providers: &ProvidersFile) -> Result<ResolvedEngine> {
    if let Some(spec) = providers.providers.get(name) {
        return resolve_provider_spec(name, spec, providers, 0);
    }
    builtin_engine(name)
}

fn resolve_provider_spec(
    name: &str,
    spec: &ProviderSpec,
    providers: &ProvidersFile,
    depth: usize,
) -> Result<ResolvedEngine> {
    if depth > 6 {
        bail!("cyclic `extends` detected in providers.toml for `{name}`");
    }
    let mut base = if let Some(parent) = &spec.extends {
        if let Some(parent_spec) = providers.providers.get(parent) {
            resolve_provider_spec(parent, parent_spec, providers, depth + 1)?
        } else {
            builtin_engine(parent)?
        }
    } else if spec.protocol.is_none()
        && spec.command.is_none()
        && spec.args.is_empty()
        && let Some(builtin) = named_builtin_engine(name)
    {
        // A custom command or argument template may reuse a built-in name.
        // Never inject a built-in CLI's permission flags into that command.
        builtin
    } else {
        let protocol = parse_protocol(spec.protocol.as_deref().unwrap_or("oneshot"))?;
        ResolvedEngine {
            name: name.to_string(),
            protocol,
            command: spec.command.clone().unwrap_or_else(|| name.to_string()),
            args: Vec::new(),
            extra_args: Vec::new(),
            model: None,
            url: None,
            api_key_env: None,
            stream_options: true,
            env: HashMap::new(),
        }
    };

    base.name = name.to_string();
    if let Some(proto) = &spec.protocol {
        base.protocol = parse_protocol(proto)?;
    }
    if let Some(cmd) = &spec.command {
        base.command = cmd.clone();
    }
    if !spec.args.is_empty() {
        base.args = spec.args.clone();
    }
    base.extra_args.extend(spec.extra_args.clone());
    if let Some(m) = &spec.model {
        base.model = Some(m.clone());
    }
    if let Some(u) = &spec.url {
        base.url = Some(u.clone());
    }
    if let Some(k) = &spec.api_key_env {
        base.api_key_env = Some(k.clone());
    }
    if let Some(enabled) = spec.stream_options {
        base.stream_options = enabled;
    }
    base.env.extend(spec.env.clone());
    Ok(base)
}

fn parse_protocol(s: &str) -> Result<EngineProtocol> {
    match s.to_lowercase().as_str() {
        "agy" | "agy-stream-json" => Ok(EngineProtocol::AgyStreamJson),
        "claude" | "claude-stream-json" | "stream-json" => Ok(EngineProtocol::ClaudeStreamJson),
        "codex" | "codex-json" => Ok(EngineProtocol::CodexJson),
        "pty" | "acp" => Ok(EngineProtocol::Pty),
        "oneshot" | "cli" => Ok(EngineProtocol::Oneshot),
        "http" | "openai" => Ok(EngineProtocol::Http),
        other => bail!("unknown engine protocol `{other}` in providers.toml"),
    }
}

fn named_builtin_engine(name: &str) -> Option<ResolvedEngine> {
    match name {
        "agy" | "antigravity" => Some(ResolvedEngine {
            name: "agy".into(),
            protocol: EngineProtocol::AgyStreamJson,
            command: "agy".into(),
            args: Vec::new(),
            extra_args: Vec::new(),
            model: None,
            url: None,
            api_key_env: None,
            stream_options: true,
            env: HashMap::new(),
        }),
        "claude" | "claude-code" => Some(ResolvedEngine {
            name: "claude".into(),
            protocol: EngineProtocol::ClaudeStreamJson,
            command: "claude".into(),
            args: Vec::new(),
            extra_args: Vec::new(),
            model: None,
            url: None,
            api_key_env: None,
            stream_options: true,
            env: HashMap::new(),
        }),
        "codex" => Some(ResolvedEngine {
            name: "codex".into(),
            protocol: EngineProtocol::CodexJson,
            command: "codex".into(),
            args: Vec::new(),
            extra_args: Vec::new(),
            model: None,
            url: None,
            api_key_env: None,
            stream_options: true,
            env: HashMap::new(),
        }),
        "opencode" => Some(ResolvedEngine {
            name: "opencode".into(),
            protocol: EngineProtocol::Oneshot,
            command: "opencode".into(),
            args: vec!["run".into(), "{prompt}".into()],
            extra_args: Vec::new(),
            model: None,
            url: None,
            api_key_env: None,
            stream_options: true,
            env: HashMap::new(),
        }),
        "gemini" => Some(ResolvedEngine {
            name: "gemini".into(),
            protocol: EngineProtocol::Oneshot,
            command: "gemini".into(),
            args: vec!["-p".into(), "{prompt}".into()],
            extra_args: Vec::new(),
            model: None,
            url: None,
            api_key_env: None,
            stream_options: true,
            env: HashMap::new(),
        }),
        _ => None,
    }
}

pub fn builtin_engine(name: &str) -> Result<ResolvedEngine> {
    if let Some(engine) = named_builtin_engine(name) {
        return Ok(engine);
    }
    // Open fallback: allow running ANY locally installed binary directly as oneshot CLI
    if which::which(name).is_ok() {
        Ok(ResolvedEngine {
            name: name.to_string(),
            protocol: EngineProtocol::Oneshot,
            command: name.to_string(),
            args: vec!["{prompt}".into()],
            extra_args: Vec::new(),
            model: None,
            url: None,
            api_key_env: None,
            stream_options: true,
            env: HashMap::new(),
        })
    } else {
        bail!(
            "unknown engine `{name}` (not built-in, not in ~/.namo/providers.toml, and not in PATH)"
        )
    }
}

pub async fn run_turn(
    engine: &ResolvedEngine,
    req: TurnRequest,
    tx: mpsc::UnboundedSender<StreamEvent>,
) -> Result<TurnSummary> {
    let dur = std::time::Duration::from_secs(req.timeout_secs.max(10));
    let fut = async {
        match engine.protocol {
            EngineProtocol::AgyStreamJson => stream_json::run_agy(engine, req, tx.clone()).await,
            EngineProtocol::ClaudeStreamJson => {
                stream_json::run_claude(engine, req, tx.clone()).await
            }
            EngineProtocol::CodexJson => codex::run_codex(engine, req, tx.clone()).await,
            EngineProtocol::Pty => pty_acp::run_pty(engine, req, tx.clone()).await,
            EngineProtocol::Oneshot => pty_acp::run_oneshot(engine, req, tx.clone()).await,
            EngineProtocol::Http => custom::run_http(engine, req, tx.clone()).await,
        }
    };
    match tokio::time::timeout(dur, fut).await {
        Ok(res) => res,
        Err(_) => {
            let msg = format!("engine `{}` timed out after {}s", engine.name, dur.as_secs());
            let _ = tx.send(StreamEvent::Error(msg.clone()));
            bail!("{msg}");
        }
    }
}

pub fn compose_prompt(system_prompt: Option<&str>, user_prompt: &str, has_session: bool) -> String {
    if has_session {
        return user_prompt.to_string();
    }
    match system_prompt {
        Some(sys) if !sys.trim().is_empty() => {
            format!("<system_instructions>\n{}\n</system_instructions>\n\n{}", sys.trim(), user_prompt)
        }
        _ => user_prompt.to_string(),
    }
}

pub fn is_supported_image_extension(path: &Path) -> bool {
    let Some(ext) = path.extension().and_then(|e| e.to_str()) else {
        return false;
    };
    matches!(
        ext.to_ascii_lowercase().as_str(),
        "png" | "jpg" | "jpeg" | "webp" | "gif" | "bmp" | "ico" | "tif" | "tiff"
    )
}

pub fn image_ext_from_media_type(media_type: &str) -> Option<&'static str> {
    let clean = media_type
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    match clean.as_str() {
        "image/png" => Some("png"),
        "image/jpeg" | "image/jpg" => Some("jpg"),
        "image/webp" => Some("webp"),
        "image/gif" => Some("gif"),
        "image/bmp" | "image/x-ms-bmp" => Some("bmp"),
        "image/tiff" => Some("tiff"),
        "image/x-icon" | "image/vnd.microsoft.icon" => Some("ico"),
        _ => None,
    }
}

pub fn image_ext_from_magic(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some("png")
    } else if bytes.starts_with(b"\xff\xd8\xff") {
        Some("jpg")
    } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        Some("gif")
    } else if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        Some("webp")
    } else if bytes.starts_with(b"BM") {
        Some("bmp")
    } else if bytes.starts_with(b"II*\0") || bytes.starts_with(b"MM\0*") {
        Some("tiff")
    } else if bytes.starts_with(b"\0\0\x01\0") {
        Some("ico")
    } else {
        None
    }
}

pub fn decode_base64_image(
    b64: &str,
    media_type_hint: Option<&str>,
    alt: Option<String>,
) -> Option<OutboundImage> {
    let trimmed = b64.trim();
    if trimmed.is_empty() || trimmed.len() > MAX_OUTBOUND_IMAGE_BYTES * 2 {
        return None;
    }
    let decoded = if trimmed.bytes().any(|b| b.is_ascii_whitespace()) {
        let compact: String = trimmed.chars().filter(|c| !c.is_ascii_whitespace()).collect();
        base64::engine::general_purpose::STANDARD.decode(&compact).ok()?
    } else {
        base64::engine::general_purpose::STANDARD.decode(trimmed).ok()?
    };
    if decoded.is_empty() || decoded.len() > MAX_OUTBOUND_IMAGE_BYTES {
        return None;
    }
    let ext = image_ext_from_magic(&decoded)
        .or_else(|| media_type_hint.and_then(image_ext_from_media_type))?;
    Some(OutboundImage::Bytes {
        filename: format!("image.{ext}"),
        bytes: decoded,
        alt,
    })
}

pub fn decode_data_uri_image(uri: &str, alt: Option<String>) -> Option<OutboundImage> {
    let trimmed = uri.trim();
    if trimmed.len() < 16 || !trimmed[..5].eq_ignore_ascii_case("data:") {
        return None;
    }
    let rest = &trimmed[5..];
    let (meta, data) = rest.split_once(',')?;
    let mut parts = meta.split(';');
    let media_type = parts.next()?.trim();
    image_ext_from_media_type(media_type)?;
    if !parts.any(|p| p.trim().eq_ignore_ascii_case("base64")) {
        return None;
    }
    decode_base64_image(data, Some(media_type), alt)
}

pub fn canonical_or_self(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

/// Lists direct-child image files in `dir`, sorted by `(mtime, filename)`.
pub fn list_dir_images_sorted(dir: &Path) -> Vec<PathBuf> {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut items = Vec::new();
    for entry in rd.flatten() {
        let path = entry.path();
        if path.is_file() && is_supported_image_extension(&path) {
            let modified = entry.metadata().ok().and_then(|m| m.modified().ok());
            items.push((path, modified));
        }
    }
    items.sort_by(|(pa, ma), (pb, mb)| ma.cmp(mb).then_with(|| pa.file_name().cmp(&pb.file_name())));
    items.into_iter().map(|(p, _)| p).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn provider_override_inherits_builtin_protocol_when_omitted() {
        let providers: ProvidersFile = toml::from_str(
            r#"
[providers.claude]
model = "test-model"

[providers.fast]
extends = "claude"

[providers.opencode]
protocol = "pty"
command = "opencode"
args = ["run", "{prompt}"]

[providers.custom]
command = "custom-cli"
"#,
        )
        .unwrap();

        let fast = resolve_engine("fast", &providers).unwrap();
        assert_eq!(fast.protocol, EngineProtocol::ClaudeStreamJson);
        assert_eq!(fast.command, "claude");
        assert_eq!(fast.model.as_deref(), Some("test-model"));

        let opencode = resolve_engine("opencode", &providers).unwrap();
        assert_eq!(opencode.protocol, EngineProtocol::Pty);
        let custom = resolve_engine("custom", &providers).unwrap();
        assert_eq!(custom.protocol, EngineProtocol::Oneshot);
    }

    #[test]
    fn custom_invocations_named_like_builtins_stay_oneshot() {
        let providers: ProvidersFile = toml::from_str(
            r#"
[providers.codex]
command = "custom-agent"

[providers.agy]
args = ["custom", "{prompt}"]
"#,
        )
        .unwrap();
        let custom = resolve_engine("codex", &providers).unwrap();
        assert_eq!(custom.protocol, EngineProtocol::Oneshot);
        assert_eq!(custom.command, "custom-agent");
        let templated = resolve_engine("agy", &providers).unwrap();
        assert_eq!(templated.protocol, EngineProtocol::Oneshot);
        assert_eq!(templated.args, ["custom", "{prompt}"]);
    }
}
