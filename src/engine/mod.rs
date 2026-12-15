pub mod codex;
pub mod custom;
pub mod pty_acp;
pub mod stream_json;

use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::PathBuf;
use tokio::sync::mpsc;

use crate::config::{ProviderSpec, ProvidersFile};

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
        #[allow(dead_code)]
        session_id: Option<String>,
        model: Option<String>,
    },
    Thinking(String),
    TextDelta(String),
    ToolStep(ToolStepInfo),
    Done(TurnSummary),
    Error(String),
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
        && is_named_builtin(name)
    {
        // A custom command or argument template may reuse a built-in name.
        // Never inject a built-in CLI's permission flags into that command.
        builtin_engine(name)?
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

fn is_named_builtin(name: &str) -> bool {
    matches!(
        name,
        "agy" | "antigravity" | "claude" | "claude-code" | "codex" | "opencode" | "gemini"
    )
}

pub fn builtin_engine(name: &str) -> Result<ResolvedEngine> {
    match name {
        "agy" | "antigravity" => Ok(ResolvedEngine {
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
        "claude" | "claude-code" => Ok(ResolvedEngine {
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
        "codex" => Ok(ResolvedEngine {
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
        "opencode" => Ok(ResolvedEngine {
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
        "gemini" => Ok(ResolvedEngine {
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
        other => {
            // Open fallback: allow running ANY locally installed binary directly as oneshot CLI
            if which::which(other).is_ok() {
                Ok(ResolvedEngine {
                    name: other.to_string(),
                    protocol: EngineProtocol::Oneshot,
                    command: other.to_string(),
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
                    "unknown engine `{other}` (not built-in, not in ~/.namo/providers.toml, and not in PATH)"
                )
            }
        }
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
