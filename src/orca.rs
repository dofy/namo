use anyhow::{Context, Result, bail};
use notify::{Event, RecommendedWatcher, RecursiveMode, Watcher};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::fs;
use std::io::IsTerminal;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};
use tokio::process::{Child, Command};
use tokio::sync::{RwLock, mpsc};
use tracing::{info, warn};
use uuid::Uuid;

use crate::config::{
    AgentBundle, AgentMode, FeishuCredentials, OrcaLaunchPolicy, OrcaSection, expand_tilde,
};
use crate::daemon::{IpcRequest, IpcResponse};
use crate::feishu::ModeOrigin;
use crate::feishu::api::FeishuApi;

#[cfg(test)]
pub(crate) mod fixture;
mod mode_poll;
pub(crate) mod owner_alert;
mod receipt;
mod status;
use status::BindingConfig;
pub(crate) use mode_poll::{authorized as mode_authorized, send_notice as send_mode_notice};

const RUNTIME_METADATA_FILE: &str = "orca-runtime.json";
const MAX_LOCAL_RPC_BYTES: usize = 16 * 1024 * 1024;
pub(crate) const PROBE_TIMEOUT: Duration = Duration::from_secs(3);
pub(crate) const RPC_TIMEOUT: Duration = Duration::from_secs(20);
const LAUNCH_READY_TIMEOUT: Duration = Duration::from_secs(40);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BridgeExit {
    Shutdown,
    SwitchMode {
        target: AgentMode,
        origin: Option<ModeOrigin>,
    },
}

#[derive(Debug, Clone)]
pub struct OrcaReadiness {
    pub binary: Option<PathBuf>,
    pub runtime_running: bool,
    pub runtime_pid: Option<u32>,
    pub launch: OrcaLaunchPolicy,
}

impl OrcaReadiness {
    /// True if Orca is already running locally OR can be launched under the configured policy.
    pub fn can_start(&self) -> bool {
        if self.runtime_running {
            return true;
        }
        self.launch != OrcaLaunchPolicy::None && self.binary.is_some()
    }

    pub fn unavailable_message(&self) -> String {
        if !self.runtime_running && self.binary.is_none() {
            "⚠️ 本机未检测到 Orca（未找到 `orca` 命令，也没有正在运行的 Orca Runtime），无法切换到 `orca` 模式。\n\n\
             安装方式（macOS）：\n`brew install --cask stablyai/orca/orca`\n\
             （若安装在自定义路径，可在 `agent.toml` 的 `[orca].binary` 指定）"
                .to_string()
        } else {
            "⚠️ 本机未发现正在运行的 Orca Runtime（当前 `[orca].launch = \"none\"` 仅允许 attach）。\n\
             请先启动 `Orca.app` 或 `orca serve`，或将 `[orca].launch` 改为 `\"serve\"` / `\"desktop\"` 后再试。"
                .to_string()
        }
    }

    pub fn summary_line(&self) -> String {
        match (self.runtime_running, self.runtime_pid, &self.binary) {
            (true, Some(pid), Some(bin)) => {
                format!("可用（运行中 pid={pid}，CLI: `{}`）", bin.display())
            }
            (true, Some(pid), None) => format!("可用（运行中 pid={pid}）"),
            (true, None, _) => "可用（运行中）".to_string(),
            (false, _, Some(bin)) => {
                format!(
                    "已安装（`{}`，Runtime 未运行，切换时将按 `launch = \"{}\"` 处理）",
                    bin.display(),
                    self.launch.as_str()
                )
            }
            (false, _, None) => "未安装（本机未找到 `orca`）".to_string(),
        }
    }
}

pub async fn check_orca_readiness(cfg: &OrcaSection) -> OrcaReadiness {
    let binary = resolve_orca_binary(cfg);
    let running = try_attach_running(cfg).await;
    OrcaReadiness {
        binary,
        runtime_running: running.is_some(),
        runtime_pid: running.map(|c| c.metadata.pid),
        launch: cfg.launch,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FeishuModeCommand {
    Status,
    SwitchMode(AgentMode),
    AlreadyOrca,
    HubOnly,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NlModeCommand {
    Status,
    Switch {
        target: AgentMode,
        bot_selector: Option<String>,
    },
}

// An explicit slash request only gives guidance. An unfamiliar, ambiguous or
// long name is still a request, but a discussion or a second command isn't.
fn direct_selector(s: &str) -> bool {
    !s.contains([
        '?', '？', '。', '，', ',', ';', '；', '`', '/', '\\', ':', '：', '"', '“', '”',
    ]) && ![
        "为什么",
        "怎么办",
        "怎么用",
        "是什么意思",
        "这个命令",
        "指令失效",
        "命令失效",
        "有什么用",
    ]
    .iter()
    .any(|phrase| s.contains(phrase))
}

/// Accept a standalone Feishu command, never the last line of a prompt or quote.
pub fn parse_feishu_mode_command(raw: &str) -> Option<FeishuModeCommand> {
    let candidate = raw.trim();
    if candidate.contains(['\n', '\r']) {
        return None;
    }
    let cleaned = strip_leading_feishu_mentions(candidate);
    let mut parts = cleaned.split_whitespace();
    let verb = parts.next()?;
    if verb.eq_ignore_ascii_case("/status") && parts.next().is_none() {
        return Some(FeishuModeCommand::Status);
    }
    if verb.eq_ignore_ascii_case("/bot") {
        let selector = parts.collect::<Vec<_>>().join(" ");
        return direct_selector(&selector).then_some(FeishuModeCommand::HubOnly);
    }
    if verb.eq_ignore_ascii_case("/mode") {
        let target = parts.next().map(str::to_ascii_lowercase);
        let selector = parts.collect::<Vec<_>>().join(" ");
        if !selector.is_empty() {
            return (target.as_deref() == Some("orca") && direct_selector(&selector))
                .then_some(FeishuModeCommand::HubOnly);
        }
        return match target.as_deref() {
            None | Some("status") => Some(FeishuModeCommand::Status),
            Some("native" | "agent") => Some(FeishuModeCommand::SwitchMode(AgentMode::Native)),
            Some("orca-hub" | "hub") => Some(FeishuModeCommand::SwitchMode(AgentMode::OrcaHub)),
            Some("orca") => Some(FeishuModeCommand::AlreadyOrca),
            _ => None,
        };
    }
    match parse_nl_mode_command(cleaned)? {
        NlModeCommand::Status => Some(FeishuModeCommand::Status),
        NlModeCommand::Switch {
            target: AgentMode::Orca,
            bot_selector,
        } => Some(if bot_selector.is_some() {
            FeishuModeCommand::HubOnly
        } else {
            FeishuModeCommand::AlreadyOrca
        }),
        NlModeCommand::Switch { target, .. } => Some(FeishuModeCommand::SwitchMode(target)),
    }
}

/// Parses short, unambiguous natural-language mode-switch phrases (Chinese & English),
/// such as "切到 orca-hub", "切回原生模式", "退出 orca", "切换到 orca Engineer", "现在是什么模式".
/// Strictly bounded to prevent false positives inside normal conversations.
pub fn parse_nl_mode_command(raw: &str) -> Option<NlModeCommand> {
    let trimmed = strip_leading_feishu_mentions(raw.trim());
    if trimmed.is_empty() || trimmed.starts_with('/') || trimmed.contains('\n') {
        return None;
    }
    if trimmed.chars().count() > 42 {
        return None;
    }
    if trimmed.contains("http://") || trimmed.contains("https://") || trimmed.contains('`') {
        return None;
    }

    let cleaned = strip_nl_wrappers(trimmed);
    if cleaned.is_empty() {
        return None;
    }
    // Reject multi-clause sentences (commas / periods / semicolons inside the phrase)
    if cleaned.contains(['，', ',', '。', '；', ';', '？', '?', '！', '!']) {
        return None;
    }

    let lower = cleaned.to_ascii_lowercase();
    let compact = lower.replace([' ', '\t'], "");

    // 1. Mode status queries
    if matches!(
        compact.as_str(),
        "当前模式"
            | "当前模式是什么"
            | "现在是什么模式"
            | "现在什么模式"
            | "当前是什么模式"
            | "目前是什么模式"
            | "目前什么模式"
            | "我在什么模式"
            | "是什么模式"
            | "什么模式"
            | "查看模式"
            | "查看当前模式"
            | "看下模式"
            | "看下当前模式"
            | "看看模式"
            | "看看当前模式"
            | "模式状态"
            | "whichmode"
            | "currentmode"
            | "whatmode"
            | "whatmodeamiin"
            | "modestatus"
            | "mode"
    ) {
        return Some(NlModeCommand::Status);
    }

    // 2. Explicit exit-Orca phrases -> Native
    for exit_verb in ["退出", "关闭", "关掉", "离开", "exit ", "leave "] {
        if let Some(rest) = strip_prefix_ci(&cleaned, exit_verb) {
            let rest_compact = rest.trim().to_ascii_lowercase().replace([' ', '\t'], "");
            if matches!(
                rest_compact.as_str(),
                "orca"
                    | "orca模式"
                    | "orca-hub"
                    | "orcahub"
                    | "orca-hub模式"
                    | "orcahub模式"
                    | "orca控制台"
                    | "orca控制台模式"
                    | "hub"
                    | "hub模式"
            ) {
                return Some(NlModeCommand::Switch {
                    target: AgentMode::Native,
                    bot_selector: None,
                });
            }
        }
    }

    // 3. Switch-verb + mode target
    const STRICT_SWITCH_VERBS: &[&str] = &[
        "切换回",
        "切回到",
        "切回",
        "回到",
        "返回到",
        "返回",
        "恢复到",
        "恢复",
        "切换到",
        "切到",
        "切换为",
        "切换成",
        "切换",
        "换回",
        "换到",
        "换成",
        "转到",
        "转为",
        "进入",
        "开启",
        "打开",
        "改回",
        "改到",
        "改为",
        "改成",
        "回",
        "switch back to ",
        "go back to ",
        "switch to ",
        "change mode to ",
        "set mode to ",
        "use mode ",
        "back to ",
        "enter ",
    ];
    const SOFT_USE_VERBS: &[&str] = &["使用", "用", "交给", "use "];

    let mut matched_rest: Option<(&str, &str, bool)> = None;
    for verb in STRICT_SWITCH_VERBS {
        if let Some(rest) = strip_prefix_ci(&cleaned, verb) {
            matched_rest = Some((*verb, rest, *verb != "回"));
            break;
        }
    }
    if matched_rest.is_none() {
        for verb in SOFT_USE_VERBS {
            if let Some(rest) = strip_prefix_ci(&cleaned, verb) {
                matched_rest = Some((*verb, rest, false));
                break;
            }
        }
    }

    let (matched_verb, raw_target, allow_bot_selector) = matched_rest?;
    let target_trimmed = raw_target
        .trim()
        .trim_start_matches("一下")
        .trim_start_matches("the ")
        .trim();
    if target_trimmed.is_empty() {
        return None;
    }

    let target_no_en_mode = strip_suffix_ci(target_trimmed, " mode")
        .unwrap_or(target_trimmed)
        .trim();
    let target_compact = target_no_en_mode
        .to_ascii_lowercase()
        .replace([' ', '\t'], "");

    // Native targets (bare "默认" is restricted to explicit mode-return verbs so "改成默认"/
    // "换成默认"/"恢复默认"/"用默认" are never misread as switching out of orca-hub; bare "namo"
    // is excluded because "namo" is a real project repo name in Orca).
    let allow_bare_default = matches!(
        matched_verb,
        "切回" | "切换回" | "切到" | "切换到" | "回到" | "回"
    );
    if matches!(
        target_compact.as_str(),
        "native"
            | "native模式"
            | "原生"
            | "原生模式"
            | "本地模式"
            | "普通模式"
            | "默认模式"
            | "namo模式"
            | "namo原生"
            | "namo原生模式"
            | "agent"
            | "agent模式"
    ) || (allow_bare_default && target_compact == "默认")
    {
        return Some(NlModeCommand::Switch {
            target: AgentMode::Native,
            bot_selector: None,
        });
    }

    // OrcaHub targets
    if matches!(
        target_compact.as_str(),
        "orca-hub"
            | "orca-hub模式"
            | "orcahub"
            | "orcahub模式"
            | "orca控制台"
            | "orca控制台模式"
            | "orca中控"
            | "orca中控模式"
            | "orca路由"
            | "orca路由模式"
            | "hub"
            | "hub模式"
            | "控制台模式"
    ) {
        return Some(NlModeCommand::Switch {
            target: AgentMode::OrcaHub,
            bot_selector: None,
        });
    }

    // Orca 1:1 targets (exact)
    if matches!(
        target_compact.as_str(),
        "orca"
            | "orca模式"
            | "orca原生"
            | "orca原生模式"
            | "orca直连"
            | "orca直连模式"
            | "orca接管"
            | "orca原生接管"
    ) {
        return Some(NlModeCommand::Switch {
            target: AgentMode::Orca,
            bot_selector: None,
        });
    }

    // Orca 1:1 with explicit bot selector: e.g. "切到 orca Engineer" / "切到 orca 机器人 Master"
    if allow_bot_selector {
        for prefix in [
            "orca原生模式",
            "orca 原生模式",
            "orca原生",
            "orca 原生",
            "orca模式",
            "orca 模式",
            "orca ",
        ] {
            if let Some(after) = strip_prefix_ci(target_trimmed, prefix) {
                let mut raw_bot = after
                    .trim()
                    .trim_start_matches('的')
                    .trim_end_matches("模式")
                    .trim();
                for noun_prefix in ["机器人", "角色", "bot ", "bot"] {
                    if let Some(stripped) = strip_prefix_ci(raw_bot, noun_prefix) {
                        raw_bot = stripped.trim();
                        break;
                    }
                }
                let bot: String = raw_bot.split_whitespace().collect::<Vec<_>>().join(" ");
                if is_valid_nl_mode_bot_selector(&bot) {
                    return Some(NlModeCommand::Switch {
                        target: AgentMode::Orca,
                        bot_selector: Some(bot),
                    });
                }
            }
        }
    }

    None
}

fn is_valid_nl_mode_bot_selector(bot: &str) -> bool {
    if bot.is_empty() || bot.chars().count() > 24 {
        return false;
    }
    if bot.contains([
        '，', ',', '。', '；', ';', '？', '?', '！', '!', ':', '：', '`', '/', '\\', '"', '\'',
        '(', ')', '[', ']', '{', '}',
    ]) {
        return false;
    }
    let words: Vec<&str> = bot.split_whitespace().collect();
    if words.is_empty() || words.len() > 3 {
        return false;
    }
    let lower = bot.to_ascii_lowercase();
    if matches!(
        lower.as_str(),
        "hub" | "控制台" | "中控" | "路由" | "项目" | "会话" | "session" | "bot" | "模式"
    ) {
        return false;
    }
    // Reject obvious clause verbs or English prepositions/conjunctions inside multi-word tails.
    const FORBIDDEN_SUBSTRINGS: &[&str] = &[
        "帮我", "跑一下", "看看", "测试", "一下", "什么", "怎么", "为什么",
    ];
    if FORBIDDEN_SUBSTRINGS.iter().any(|w| bot.contains(w)) {
        return false;
    }
    if words.iter().any(|w| {
        matches!(
            w.to_ascii_lowercase().as_str(),
            "for" | "to" | "with" | "in" | "on" | "at" | "from" | "and" | "or" | "instead" | "the"
        )
    }) {
        return false;
    }
    true
}

pub(crate) fn strip_nl_wrappers(raw: &str) -> String {
    let mut s = raw.trim().to_string();
    const LEADING: &[&str] = &[
        "请帮我",
        "麻烦帮我",
        "请问一下",
        "请问下",
        "请问",
        "麻烦问一下",
        "麻烦问下",
        "想问一下",
        "想问下",
        "帮我",
        "请给我",
        "给我",
        "麻烦",
        "请",
        "我想",
        "我要",
        "把模式",
        "将模式",
        "把当前模式",
        "现在",
        "直接",
        "马上",
        "立刻",
        "please ",
        "can you ",
        "could you ",
    ];
    const TRAILING: &[&str] = &[
        "。", ".", "！", "!", "？", "?", "吧", "呢", "呀", "啊", "哦", "哈", "吗", "一下",
        " please",
    ];
    loop {
        let before = s.clone();
        for p in LEADING {
            if let Some(rest) = strip_prefix_ci(&s, p) {
                s = rest.trim_start().to_string();
                break;
            }
        }
        for suf in TRAILING {
            if let Some(rest) = strip_suffix_ci(&s, suf) {
                s = rest.trim_end().to_string();
                break;
            }
        }
        if s == before {
            break;
        }
    }
    s.trim().to_string()
}

pub(crate) fn strip_prefix_ci<'a>(s: &'a str, prefix: &str) -> Option<&'a str> {
    let bytes = prefix.len();
    if s.len() >= bytes
        && s.is_char_boundary(bytes)
        && s[..bytes].eq_ignore_ascii_case(prefix)
    {
        return Some(&s[bytes..]);
    }
    None
}

pub(crate) fn strip_suffix_ci<'a>(s: &'a str, suffix: &str) -> Option<&'a str> {
    let start = s.len().checked_sub(suffix.len())?;
    if s.is_char_boundary(start) && s[start..].eq_ignore_ascii_case(suffix) {
        return Some(&s[..start]);
    }
    None
}

pub(crate) fn strip_leading_feishu_mentions(mut s: &str) -> &str {
    loop {
        s = s.trim_start();
        if let Some(rest) = s.strip_prefix("@_user_") {
            let after_digits = rest.trim_start_matches(|c: char| c.is_ascii_digit());
            if after_digits.len() < rest.len() {
                s = after_digits;
                continue;
            }
        }
        break;
    }
    s.trim()
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OrcaRuntimeMetadata {
    pub runtime_id: String,
    pub pid: u32,
    #[serde(default)]
    pub transports: Vec<OrcaTransport>,
    #[serde(default)]
    pub transport: Option<OrcaTransport>,
    pub auth_token: Option<String>,
    #[serde(default)]
    #[allow(dead_code)]
    pub started_at: Option<u64>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct OrcaTransport {
    pub kind: String,
    pub endpoint: String,
}

impl OrcaRuntimeMetadata {
    pub fn unix_endpoint(&self) -> Option<&str> {
        self.transports
            .iter()
            .find(|t| t.kind == "unix")
            .or_else(|| self.transport.as_ref().filter(|t| t.kind == "unix"))
            .map(|t| t.endpoint.as_str())
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct OrcaDoctorProbe {
    pub binary_ok: bool,
    pub binary_path: Option<String>,
    pub user_data_path: String,
    pub runtime_reachable: bool,
    pub runtime_pid: Option<u32>,
    pub lark_ws_state: Option<String>,
    pub lark_bot_id: Option<String>,
    pub lark_bot_name: Option<String>,
    pub lark_group_msg_status: Option<String>,
    pub lark_pairing_needed: bool,
    pub error: Option<String>,
}

#[derive(Debug, Clone)]
pub struct OrcaRpcClient {
    pub user_data_path: PathBuf,
    pub metadata: OrcaRuntimeMetadata,
    socket_path: PathBuf,
    auth_token: String,
}

impl OrcaRpcClient {
    pub fn from_user_data_dir(user_data_path: &Path) -> Result<Self> {
        let meta_path = user_data_path.join(RUNTIME_METADATA_FILE);
        let raw = fs::read_to_string(&meta_path).with_context(|| {
            format!("Orca runtime metadata not found at {}", meta_path.display())
        })?;
        let metadata: OrcaRuntimeMetadata = serde_json::from_str(&raw).with_context(|| {
            format!("invalid JSON in Orca runtime metadata {}", meta_path.display())
        })?;
        let endpoint = metadata
            .unix_endpoint()
            .context("Orca runtime metadata has no unix socket transport")?;
        let auth_token = metadata
            .auth_token
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .context("Orca runtime metadata is missing authToken")?
            .to_string();
        let socket_path = PathBuf::from(endpoint);
        ensure_socket_dir_trusted(&socket_path)?;
        Ok(Self {
            user_data_path: user_data_path.to_path_buf(),
            metadata,
            socket_path,
            auth_token,
        })
    }

    pub async fn call(
        &self,
        method: &str,
        params: Option<Value>,
        timeout: Duration,
    ) -> Result<Value> {
        self.call_inner(method, params, None, timeout).await
    }

    pub(crate) async fn call_with_orchestration_id(
        &self,
        method: &str,
        params: Option<Value>,
        orchestration_request_id: &str,
        timeout: Duration,
    ) -> Result<Value> {
        self.call_inner(method, params, Some(orchestration_request_id), timeout)
            .await
    }

    async fn call_inner(
        &self,
        method: &str,
        params: Option<Value>,
        orchestration_request_id: Option<&str>,
        timeout: Duration,
    ) -> Result<Value> {
        let request_id = Uuid::new_v4().to_string();
        let mut payload = serde_json::Map::new();
        payload.insert("id".into(), Value::String(request_id.clone()));
        payload.insert("authToken".into(), Value::String(self.auth_token.clone()));
        payload.insert("method".into(), Value::String(method.to_string()));
        if let Some(p) = params {
            payload.insert("params".into(), p);
        }
        if let Some(orch_id) = orchestration_request_id {
            payload.insert(
                "orchestrationRequestId".into(),
                Value::String(orch_id.to_string()),
            );
        }
        let mut serialized = serde_json::to_string(&Value::Object(payload))?;
        serialized.push('\n');
        if serialized.len() > MAX_LOCAL_RPC_BYTES {
            bail!("Orca RPC request exceeds local transport limit ({MAX_LOCAL_RPC_BYTES} bytes)");
        }

        let stream = tokio::time::timeout(timeout, UnixStream::connect(&self.socket_path))
            .await
            .with_context(|| {
                format!(
                    "timed out connecting to Orca socket {}",
                    self.socket_path.display()
                )
            })?
            .with_context(|| {
                format!(
                    "could not connect to Orca socket {}",
                    self.socket_path.display()
                )
            })?;

        let (read_half, mut write_half) = stream.into_split();
        tokio::time::timeout(timeout, write_half.write_all(serialized.as_bytes()))
            .await
            .context("timed out writing Orca RPC request")?
            .context("failed to write Orca RPC request")?;

        let mut reader = BufReader::new(read_half);
        let mut deadline = Instant::now() + timeout;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                bail!("timed out waiting for Orca RPC response to `{method}`");
            }
            let mut line = String::new();
            let n = tokio::time::timeout(remaining, reader.read_line(&mut line))
                .await
                .with_context(|| format!("timed out waiting for Orca RPC response to `{method}`"))?
                .with_context(|| format!("failed reading Orca RPC response to `{method}`"))?;
            if n == 0 {
                bail!("Orca closed the connection before responding to `{method}`");
            }
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let frame: Value = serde_json::from_str(trimmed)
                .context("Orca runtime returned an invalid JSON frame")?;
            if frame.get("_keepalive").and_then(Value::as_bool) == Some(true) {
                deadline = Instant::now() + timeout;
                continue;
            }
            let resp_id = frame.get("id").and_then(Value::as_str).unwrap_or("");
            if resp_id != request_id {
                bail!("Orca runtime returned mismatched response id for `{method}`");
            }
            if let Some(rt_id) = frame
                .pointer("/_meta/runtimeId")
                .and_then(Value::as_str)
                && rt_id != self.metadata.runtime_id
            {
                bail!("Orca runtime restarted while `{method}` was in flight");
            }
            if frame.get("ok").and_then(Value::as_bool) == Some(true) {
                return Ok(frame.get("result").cloned().unwrap_or(Value::Null));
            }
            let code = frame
                .pointer("/error/code")
                .and_then(Value::as_str)
                .unwrap_or("rpc_error");
            let message = frame
                .pointer("/error/message")
                .and_then(Value::as_str)
                .unwrap_or("unknown Orca RPC error");
            bail!("Orca RPC `{method}` failed ({code}): {message}");
        }
    }

    pub async fn ping(&self) -> Result<Value> {
        self.call("status.get", None, PROBE_TIMEOUT).await
    }
}

#[cfg(unix)]
fn ensure_socket_dir_trusted(socket_path: &Path) -> Result<()> {
    use std::os::unix::fs::MetadataExt;
    let Some(parent) = socket_path.parent() else {
        bail!("Orca socket path has no parent directory");
    };
    let meta = fs::metadata(parent)
        .with_context(|| format!("Orca socket directory unavailable: {}", parent.display()))?;
    let uid = unsafe { libc::geteuid() };
    let mode = meta.mode();
    if meta.uid() != uid || (mode & 0o022) != 0 {
        bail!(
            "refusing to send Orca authToken to untrusted socket directory {}",
            parent.display()
        );
    }
    Ok(())
}

#[cfg(not(unix))]
fn ensure_socket_dir_trusted(_socket_path: &Path) -> Result<()> {
    Ok(())
}

pub fn resolve_orca_binary(cfg: &OrcaSection) -> Option<PathBuf> {
    if let Some(explicit) = cfg
        .binary
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let p = expand_tilde(explicit);
        if p.exists() {
            return Some(p);
        }
        return which::which(explicit).ok();
    }
    if let Ok(p) = which::which("orca") {
        return Some(p);
    }
    #[cfg(target_os = "macos")]
    {
        let system_app = PathBuf::from("/Applications/Orca.app/Contents/Resources/bin/orca");
        if system_app.exists() {
            return Some(system_app);
        }
        if let Some(home) = dirs::home_dir() {
            let user_app = home.join("Applications/Orca.app/Contents/Resources/bin/orca");
            if user_app.exists() {
                return Some(user_app);
            }
        }
    }
    None
}

pub fn default_platform_user_data_path() -> Result<PathBuf> {
    if let Ok(env_path) = std::env::var("ORCA_USER_DATA_PATH")
        && !env_path.trim().is_empty()
    {
        return Ok(expand_tilde(&env_path));
    }
    let home = dirs::home_dir().context("cannot determine home directory")?;
    #[cfg(target_os = "macos")]
    {
        Ok(home.join("Library/Application Support/orca"))
    }
    #[cfg(target_os = "windows")]
    {
        let appdata = std::env::var("APPDATA")
            .context("APPDATA is not set; cannot locate Orca userData directory")?;
        Ok(PathBuf::from(appdata).join("orca"))
    }
    #[cfg(all(not(target_os = "macos"), not(target_os = "windows")))]
    {
        if let Ok(xdg) = std::env::var("XDG_CONFIG_HOME")
            && !xdg.trim().is_empty()
        {
            return Ok(PathBuf::from(xdg).join("orca"));
        }
        Ok(home.join(".config/orca"))
    }
}

pub fn resolve_orca_user_data_path(cfg: &OrcaSection) -> Result<PathBuf> {
    if let Some(explicit) = cfg
        .user_data_path
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return Ok(expand_tilde(explicit));
    }
    default_platform_user_data_path()
}

/// Candidate directories to probe when attaching to an already-running Orca runtime.
/// Primary is always the configured or platform-default `userDataPath`; when no explicit
/// override is configured, also checks `~/.orca` in case standalone `orcad` was started directly.
fn attach_probe_dirs(cfg: &OrcaSection) -> Result<Vec<PathBuf>> {
    let primary = resolve_orca_user_data_path(cfg)?;
    let mut dirs_out = vec![primary.clone()];
    if cfg.user_data_path.is_none()
        && std::env::var("ORCA_USER_DATA_PATH").is_err()
        && let Some(home) = dirs::home_dir()
    {
        let fallback = home.join(".orca");
        if fallback != primary {
            dirs_out.push(fallback);
        }
    }
    Ok(dirs_out)
}

pub async fn try_attach_running(cfg: &OrcaSection) -> Option<OrcaRpcClient> {
    let candidates = attach_probe_dirs(cfg).ok()?;
    for dir in candidates {
        if let Ok(client) = OrcaRpcClient::from_user_data_dir(&dir)
            && client.ping().await.is_ok()
        {
            return Some(client);
        }
    }
    None
}

pub(crate) struct ManagedOrcaRuntime {
    pub(crate) client: OrcaRpcClient,
    pub(crate) managed_child: Option<Child>,
    pub(crate) attached_existing: bool,
}

impl ManagedOrcaRuntime {
    pub(crate) async fn stop_managed_child(&mut self) {
        let Some(mut child) = self.managed_child.take() else {
            return;
        };
        #[cfg(unix)]
        if let Some(pid) = child.id() {
            unsafe {
                libc::kill(pid as libc::pid_t, libc::SIGTERM);
            }
        }
        match tokio::time::timeout(Duration::from_secs(5), child.wait()).await {
            Ok(_) => {
                info!("stopped Namo-managed `orca serve` process");
            }
            Err(_) => {
                warn!("`orca serve` did not exit within 5s after SIGTERM; sending SIGKILL");
                let _ = child.kill().await;
                let _ = child.wait().await;
            }
        }
    }
}

/// Always tries to attach to any already-running Orca runtime (Desktop App or `orca serve`) first.
/// Only launches according to `[orca].launch` when no live runtime is reachable.
pub(crate) async fn ensure_orca_runtime(cfg: &OrcaSection) -> Result<ManagedOrcaRuntime> {
    if let Some(client) = try_attach_running(cfg).await {
        return Ok(ManagedOrcaRuntime {
            client,
            managed_child: None,
            attached_existing: true,
        });
    }

    let user_data_path = resolve_orca_user_data_path(cfg)?;
    match cfg.launch {
        OrcaLaunchPolicy::None => {
            bail!(
                "no running Orca runtime found at {} (launch = \"none\"); start Orca.app or `orca serve`, or set [orca].launch = \"serve\" | \"desktop\"",
                user_data_path.display()
            );
        }
        OrcaLaunchPolicy::Desktop => {
            let bin = resolve_orca_binary(cfg).context(
                "Orca CLI binary not found in PATH or /Applications/Orca.app; install Orca or set [orca].binary",
            )?;
            info!(binary = %bin.display(), "no running Orca detected; starting Orca desktop via `orca open`");
            let mut cmd = Command::new(&bin);
            cmd.arg("open");
            apply_orca_env(&mut cmd, cfg, &user_data_path, false);
            cmd.stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());
            let out = cmd
                .output()
                .await
                .with_context(|| format!("failed to run `{} open`", bin.display()))?;
            if !out.status.success() {
                let stderr = sanitize_orca_log(&String::from_utf8_lossy(&out.stderr));
                bail!("`orca open` failed ({}): {}", out.status, stderr.trim());
            }
            let client = wait_for_runtime_ready(cfg, None, LAUNCH_READY_TIMEOUT).await?;
            Ok(ManagedOrcaRuntime {
                client,
                managed_child: None,
                attached_existing: false,
            })
        }
        OrcaLaunchPolicy::Serve => {
            let bin = resolve_orca_binary(cfg).context(
                "Orca CLI binary not found in PATH or /Applications/Orca.app; install Orca or set [orca].binary",
            )?;
            let mut cmd = Command::new(&bin);
            cmd.arg("serve");
            let user_wants_pairing = cfg.serve_args.iter().any(|a| {
                a == "--mobile-pairing"
                    || a == "--pairing-address"
                    || a.starts_with("--pairing-address=")
            });
            if !user_wants_pairing && !cfg.serve_args.iter().any(|a| a == "--no-pairing") {
                cmd.arg("--no-pairing");
            }
            for arg in &cfg.serve_args {
                cmd.arg(arg);
            }
            apply_orca_env(&mut cmd, cfg, &user_data_path, true);
            cmd.stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());

            info!(
                binary = %bin.display(),
                user_data = %user_data_path.display(),
                use_orcad = cfg.use_orcad,
                "no running Orca detected; starting managed `orca serve`"
            );
            let mut child = cmd
                .spawn()
                .with_context(|| format!("failed to spawn `{} serve`", bin.display()))?;

            if let Some(stdout) = child.stdout.take() {
                tokio::spawn(pipe_redacted_logs(stdout, "orca-serve"));
            }
            if let Some(stderr) = child.stderr.take() {
                tokio::spawn(pipe_redacted_logs(stderr, "orca-serve"));
            }

            match wait_for_runtime_ready(cfg, Some(&mut child), LAUNCH_READY_TIMEOUT).await {
                Ok(client) => Ok(ManagedOrcaRuntime {
                    client,
                    managed_child: Some(child),
                    attached_existing: false,
                }),
                Err(err) => {
                    // Race: Orca.app or another `orca serve` may have claimed the profile (exit 3)
                    // while we were starting. If a live runtime is now reachable, attach cleanly!
                    if let Some(client) = try_attach_running(cfg).await {
                        info!(
                            pid = client.metadata.pid,
                            "another Orca runtime became available during startup; attached cleanly"
                        );
                        return Ok(ManagedOrcaRuntime {
                            client,
                            managed_child: None,
                            attached_existing: true,
                        });
                    }
                    let _ = child.kill().await;
                    let _ = child.wait().await;
                    Err(err)
                }
            }
        }
    }
}

fn apply_orca_env(cmd: &mut Command, cfg: &OrcaSection, user_data_path: &Path, is_serve: bool) {
    if cfg.user_data_path.is_some() {
        cmd.env("ORCA_USER_DATA_PATH", user_data_path);
        cmd.env("ORCA_USER_DATA", user_data_path);
    }
    if is_serve && cfg.use_orcad {
        cmd.env("ORCA_SERVE_RUNTIME", "orcad");
    }
}

async fn pipe_redacted_logs<R: tokio::io::AsyncRead + Unpin>(reader: R, tag: &'static str) {
    let mut lines = BufReader::new(reader).lines();
    while let Ok(Some(line)) = lines.next_line().await {
        let safe = sanitize_orca_log(&line);
        if !safe.trim().is_empty() {
            info!(target: "orca_serve", source = tag, "{safe}");
        }
    }
}

/// Never leak pairing tokens/codes or secret-looking URLs from `orca serve` logs.
fn sanitize_orca_log(line: &str) -> String {
    if line.contains("orca://pair") || line.contains("authToken") || line.contains("appSecret") {
        "[redacted sensitive Orca pairing/credential line]".to_string()
    } else {
        line.to_string()
    }
}

async fn wait_for_runtime_ready(
    cfg: &OrcaSection,
    mut child: Option<&mut Child>,
    timeout: Duration,
) -> Result<OrcaRpcClient> {
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(client) = try_attach_running(cfg).await {
            return Ok(client);
        }
        if let Some(c) = child.as_deref_mut()
            && let Some(status) = c.try_wait()?
        {
            bail!("managed `orca serve` exited early with status {status}");
        }
        if Instant::now() >= deadline {
            bail!(
                "timed out after {}s waiting for Orca runtime to become reachable",
                timeout.as_secs()
            );
        }
        tokio::time::sleep(Duration::from_millis(300)).await;
    }
}

#[derive(Debug, Clone)]
pub struct HandoffBinding {
    pub bot_id: String,
    pub bot_name: String,
    pub app_id: String,
    pub feishu_app_name: Option<String>,
    pub region: String,
    pub ws_state: String,
    pub pairing_code: Option<String>,
    pub status: String,
    configured: BindingConfig,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OrcaBotSummary {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub agent: Option<String>,
    #[serde(default, deserialize_with = "model_name")]
    pub model: Option<String>,
    #[serde(default)]
    pub paused: bool,
    #[serde(default)]
    pub lark_apps: Vec<OrcaBotLarkLink>,
}

fn model_name<'de, D: serde::Deserializer<'de>>(de: D) -> Result<Option<String>, D::Error> {
    let value = Value::deserialize(de)?;
    Ok(value.as_str().and_then(crate::engine::status_name).map(String::from))
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OrcaBotLarkLink {
    pub app_id: String,
}

#[derive(Debug, Clone)]
pub enum BotTargetResolution {
    Matched { id: String, name: String },
    Ambiguous { available: Vec<OrcaBotSummary> },
    NoBots,
    RuntimeUnavailable,
}

/// Inspects a running Orca runtime to resolve which Orca Bot a Namo agent should bind to
/// (optionally given an explicit bot name or ID selector from `/mode orca <bot>` or `--bot`).
pub async fn preview_orca_bot_target(
    bundle: &AgentBundle,
    app_id: Option<&str>,
    selector: Option<&str>,
) -> Result<BotTargetResolution> {
    let Some(client) = try_attach_running(&bundle.config.orca).await else {
        return Ok(BotTargetResolution::RuntimeUnavailable);
    };
    let (bots_enabled, bots) = fetch_orca_bots(&client).await?;
    if !bots_enabled {
        bail!("Orca Bots feature is disabled on this Orca host; enable Bots in Orca first");
    }
    if let Some(sel) = selector.map(str::trim).filter(|s| !s.is_empty()) {
        if let Some(found) = find_bot_by_selector(&bots, sel) {
            return Ok(BotTargetResolution::Matched {
                id: found.id.clone(),
                name: found.name.clone(),
            });
        }
        return Ok(BotTargetResolution::Ambiguous { available: bots });
    }
    Ok(select_existing_orca_bot(&bots, bundle, app_id))
}

fn find_bot_by_selector<'a>(
    bots: &'a [OrcaBotSummary],
    selector: &str,
) -> Option<&'a OrcaBotSummary> {
    let normalized: String = selector
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    let sel_lower = normalized.to_lowercase();
    if let Some(exact) = bots
        .iter()
        .find(|b| b.id == selector)
        .or_else(|| {
            bots.iter().find(|b| {
                b.name
                    .split_whitespace()
                    .collect::<Vec<_>>()
                    .join(" ")
                    .to_lowercase()
                    == sel_lower
            })
        })
    {
        return Some(exact);
    }
    let partial: Vec<&OrcaBotSummary> = bots
        .iter()
        .filter(|b| b.name.to_lowercase().contains(&sel_lower) || b.id.starts_with(selector))
        .collect();
    if partial.len() == 1 {
        Some(partial[0])
    } else {
        None
    }
}

fn select_existing_orca_bot(
    bots: &[OrcaBotSummary],
    bundle: &AgentBundle,
    app_id: Option<&str>,
) -> BotTargetResolution {
    if let Some(explicit_id) = bundle
        .config
        .orca
        .bot_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        if let Some(found) = find_bot_by_selector(bots, explicit_id) {
            return BotTargetResolution::Matched {
                id: found.id.clone(),
                name: found.name.clone(),
            };
        }
        return BotTargetResolution::Ambiguous {
            available: bots.to_vec(),
        };
    }

    if let Some(aid) = app_id
        && let Some(found) = bots
            .iter()
            .find(|b| b.lark_apps.iter().any(|l| l.app_id == aid))
    {
        return BotTargetResolution::Matched {
            id: found.id.clone(),
            name: found.name.clone(),
        };
    }

    let wanted_name = sanitize_orca_bot_name(
        &bundle.config.agent.display_name,
        &bundle.config.agent.id,
    );
    let wanted_lower = wanted_name.to_lowercase();
    let id_lower = bundle.config.agent.id.to_lowercase();
    if let Some(found) = bots.iter().find(|b| {
        let n = b.name.to_lowercase();
        n == wanted_lower || n == id_lower
    }) {
        return BotTargetResolution::Matched {
            id: found.id.clone(),
            name: found.name.clone(),
        };
    }

    if bots.len() == 1 {
        return BotTargetResolution::Matched {
            id: bots[0].id.clone(),
            name: bots[0].name.clone(),
        };
    }

    if bots.is_empty() {
        BotTargetResolution::NoBots
    } else {
        BotTargetResolution::Ambiguous {
            available: bots.to_vec(),
        }
    }
}

pub fn format_bot_selection_help(
    wanted_name: &str,
    available: &[OrcaBotSummary],
    for_feishu: bool,
) -> String {
    if available.is_empty() {
        return format!(
            "⚠️ 当前 Orca 中还没有可用的 Bot，且 Orca 不允许通过本地 Socket 自动创建新 Bot。\n\
             请先在 Orca 桌面端创建一个 Bot（例如命名为 `{wanted_name}`）后再切换到 `orca` 模式。"
        );
    }
    let list = available
        .iter()
        .map(|b| {
            if for_feishu {
                format!("- `/mode orca {}`（ID: `{}`）", b.name, b.id)
            } else {
                format!("  - {} (bot_id = \"{}\")", b.name, b.id)
            }
        })
        .collect::<Vec<_>>()
        .join("\n");
    if for_feishu {
        format!(
            "⚠️ Orca 中未找到与 `{wanted_name}` 同名的 Bot（且 Orca 限制本地 CLI 自动建 Bot）。\n\
             请直接回复以下命令指定要接管的已有 Orca Bot：\n{list}\n\n\
             或在 Orca 桌面端新建名为 `{wanted_name}` 的 Bot 后再发 `/mode orca`。"
        )
    } else {
        format!(
            "no Orca bot matched `{wanted_name}` and Orca disallows creating bots over the local CLI socket.\n\
             Available Orca bots:\n{list}\n\
             Set `[orca].bot_id = \"<id>\"` in agent.toml, run `namo mode orca --bot <name|id>`, or create a bot named `{wanted_name}` in Orca.app."
        )
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct OrcaLarkAppStatus {
    app_id: String,
    region: String,
    bot_id: String,
    #[serde(default)]
    bot_name: Option<String>,
    #[serde(default)]
    owner_open_id: Option<String>,
    #[serde(default)]
    bot_open_id: Option<String>,
    #[serde(default)]
    group_msg_status: Option<String>,
    #[serde(default)]
    ws_state: String,
    #[serde(default)]
    pairing_code: Option<String>,
    #[serde(default)]
    last_inbound_message_at: Option<u64>,
}

impl OrcaLarkAppStatus {
    fn paired_owner(&self) -> Option<&str> {
        if self.pairing_code.is_some() {
            return None;
        }
        self.owner_open_id
            .as_deref()
            .filter(|s| !s.trim().is_empty())
    }

    fn feishu_app_name(&self) -> Option<&str> {
        self.bot_name
            .as_deref()
            .and_then(crate::engine::status_name)
    }
}

fn sanitize_orca_bot_name(display_name: &str, fallback_id: &str) -> String {
    let cleaned: String = display_name
        .chars()
        .filter(|c| !c.is_control())
        .collect::<String>()
        .trim()
        .chars()
        .take(64)
        .collect();
    if !cleaned.is_empty() {
        return cleaned;
    }
    let fallback: String = fallback_id
        .chars()
        .filter(|c| !c.is_control())
        .collect::<String>()
        .trim()
        .chars()
        .take(64)
        .collect();
    if !fallback.is_empty() {
        fallback
    } else {
        "Namo".to_string()
    }
}

pub(crate) async fn fetch_orca_bots(client: &OrcaRpcClient) -> Result<(bool, Vec<OrcaBotSummary>)> {
    let val = client.call("bots.list", None, RPC_TIMEOUT).await?;
    let enabled = val
        .get("botsEnabled")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let bots = val
        .get("bots")
        .cloned()
        .map(serde_json::from_value::<Vec<OrcaBotSummary>>)
        .transpose()
        .context("unexpected `bots.list` payload from Orca")?
        .unwrap_or_default();
    Ok((enabled, bots))
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
#[allow(dead_code)]
pub struct OrcaProject {
    pub id: String,
    pub display_name: String,
    #[serde(default)]
    pub kind: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
#[allow(dead_code)]
pub struct OrcaWorktree {
    pub id: String,
    #[serde(default)]
    pub project_id: Option<String>,
    #[serde(default)]
    pub repo_id: Option<String>,
    #[serde(default)]
    pub display_name: String,
    #[serde(default)]
    pub branch: String,
    #[serde(default)]
    pub path: String,
    #[serde(default)]
    pub is_archived: bool,
    #[serde(default)]
    pub last_activity_at: u64,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OrcaAgentRow {
    #[serde(default)]
    pub orca_session_id: Option<String>,
    #[serde(default)]
    pub kind: String,
    #[serde(default)]
    pub agent: Option<String>,
    #[serde(default, deserialize_with = "model_name")]
    pub model: Option<String>,
    #[serde(default)]
    pub state: String,
    #[serde(default)]
    pub worktree_id: String,
    #[serde(default)]
    pub workspace: String,
    #[serde(default)]
    pub repo: Option<String>,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub last_assistant_message: Option<String>,
    #[serde(default)]
    pub updated_at: u64,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
#[allow(dead_code)]
pub struct OrcaBotChatRow {
    pub id: String,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub last_activity_at: u64,
    #[serde(default)]
    pub last_asked: Option<String>,
    #[serde(default)]
    pub last_said: Option<String>,
    #[serde(default)]
    pub home: bool,
    #[serde(default)]
    pub closed: bool,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OrcaReadTool {
    pub name: String,
    #[serde(default)]
    pub state: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OrcaReadEntry {
    pub kind: String,
    #[serde(default)]
    pub role: Option<String>,
    #[serde(default)]
    pub text: Option<String>,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub state: Option<String>,
    #[serde(default)]
    pub pending: Option<bool>,
    #[serde(default)]
    pub tools: Vec<OrcaReadTool>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
#[allow(dead_code)]
pub struct OrcaAgentReadResult {
    pub orca_session_id: String,
    #[serde(default)]
    pub kind: String,
    #[serde(default)]
    pub agent: Option<String>,
    #[serde(default, deserialize_with = "model_name")]
    pub model: Option<String>,
    #[serde(default)]
    pub state: Option<String>,
    #[serde(default)]
    pub entries: Vec<OrcaReadEntry>,
}

#[derive(Debug, Clone)]
#[allow(dead_code)]
pub struct OrcaAgentSendReceipt {
    pub request_id: String,
    pub orca_session_id: String,
    pub delivery: String,
}

#[derive(Debug, Clone)]
pub struct OrcaAgentWaitOutcome {
    pub status: String,
    pub outcome: Option<String>,
    pub blocked_on: Option<String>,
    pub reason: Option<String>,
}

pub(crate) async fn list_orca_projects(client: &OrcaRpcClient) -> Result<Vec<OrcaProject>> {
    if let Ok(val) = client.call("project.list", None, RPC_TIMEOUT).await
        && let Some(arr) = val.get("projects").cloned()
        && let Ok(list) = serde_json::from_value::<Vec<OrcaProject>>(arr)
    {
        return Ok(list);
    }
    let val = client.call("repo.list", None, RPC_TIMEOUT).await?;
    let mut out = Vec::new();
    if let Some(repos) = val.get("repos").and_then(Value::as_array) {
        for r in repos {
            let id = r.get("id").and_then(Value::as_str).unwrap_or("").to_string();
            let name = r
                .get("displayName")
                .or_else(|| r.get("name"))
                .and_then(Value::as_str)
                .unwrap_or(&id)
                .to_string();
            let kind = r
                .get("kind")
                .and_then(Value::as_str)
                .unwrap_or("git")
                .to_string();
            if !id.is_empty() {
                out.push(OrcaProject {
                    id,
                    display_name: name,
                    kind,
                });
            }
        }
    }
    Ok(out)
}

pub(crate) async fn list_orca_worktrees(client: &OrcaRpcClient) -> Result<Vec<OrcaWorktree>> {
    let val = client
        .call("worktree.list", Some(json!({ "limit": 100 })), RPC_TIMEOUT)
        .await?;
    let list = val
        .get("worktrees")
        .cloned()
        .map(serde_json::from_value::<Vec<OrcaWorktree>>)
        .transpose()
        .context("unexpected `worktree.list` payload from Orca")?
        .unwrap_or_default();
    Ok(list.into_iter().filter(|w| !w.is_archived).collect())
}

pub(crate) async fn list_orca_agents(client: &OrcaRpcClient) -> Result<Vec<OrcaAgentRow>> {
    let val = client
        .call("agent.list", Some(json!({})), RPC_TIMEOUT)
        .await?;
    let mut agents = val
        .get("agents")
        .cloned()
        .map(serde_json::from_value::<Vec<OrcaAgentRow>>)
        .transpose()
        .context("unexpected `agent.list` payload from Orca")?
        .unwrap_or_default();
    agents.sort_by_key(|a| std::cmp::Reverse(a.updated_at));
    Ok(agents)
}

pub(crate) async fn list_orca_bot_chats(
    client: &OrcaRpcClient,
    bot_id: &str,
    all: bool,
) -> Result<Vec<OrcaBotChatRow>> {
    let val = client
        .call(
            "bots.chats",
            Some(json!({ "botId": bot_id, "all": all })),
            RPC_TIMEOUT,
        )
        .await?;
    let chats = val
        .get("chats")
        .cloned()
        .map(serde_json::from_value::<Vec<OrcaBotChatRow>>)
        .transpose()
        .context("unexpected `bots.chats` payload from Orca")?
        .unwrap_or_default();
    Ok(chats)
}

pub(crate) async fn read_orca_agent_session(
    client: &OrcaRpcClient,
    orca_session_id: &str,
    limit: usize,
) -> Result<OrcaAgentReadResult> {
    let addr = normalize_orca_session_addr(orca_session_id);
    let val = client
        .call(
            "agent.read",
            Some(json!({ "id": addr, "limit": limit.clamp(1, 100) })),
            RPC_TIMEOUT,
        )
        .await?;
    serde_json::from_value::<OrcaAgentReadResult>(val)
        .context("unexpected `agent.read` payload from Orca")
}

pub(crate) async fn send_orca_agent_message(
    client: &OrcaRpcClient,
    orca_session_id: &str,
    text: &str,
    now: bool,
) -> Result<OrcaAgentSendReceipt> {
    let addr = normalize_orca_session_addr(orca_session_id);
    let mut params = serde_json::Map::new();
    params.insert("id".into(), Value::String(addr));
    params.insert("text".into(), Value::String(text.to_string()));
    if now {
        params.insert("now".into(), Value::Bool(true));
    }
    let orch_req_id = Uuid::new_v4().to_string();
    let val = client
        .call_with_orchestration_id(
            "agent.send",
            Some(Value::Object(params)),
            &orch_req_id,
            RPC_TIMEOUT,
        )
        .await?;
    let status = val.get("status").and_then(Value::as_str).unwrap_or("");
    if status == "refused" {
        let code = val.get("code").and_then(Value::as_str).unwrap_or("refused");
        let msg = val
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("Orca refused the message");
        bail!("Orca refused message ({code}): {msg}");
    }
    let request_id = val
        .pointer("/receipt/requestId")
        .and_then(Value::as_str)
        .context("Orca `agent.send` response missing receipt.requestId")?
        .to_string();
    let sid = val
        .pointer("/receipt/orcaSessionId")
        .and_then(Value::as_str)
        .unwrap_or(orca_session_id)
        .to_string();
    let delivery = val
        .pointer("/receipt/delivery")
        .and_then(Value::as_str)
        .unwrap_or("admitted_submitted")
        .to_string();
    Ok(OrcaAgentSendReceipt {
        request_id,
        orca_session_id: sid,
        delivery,
    })
}

pub(crate) async fn wait_orca_agent_request(
    client: &OrcaRpcClient,
    request_id: &str,
    timeout_secs: u64,
) -> Result<OrcaAgentWaitOutcome> {
    let clamped = timeout_secs.clamp(5, 600);
    let timeout_ms = clamped * 1000;
    let val = client
        .call(
            "agent.wait",
            Some(json!({ "requestId": request_id, "timeoutMs": timeout_ms })),
            Duration::from_secs(clamped + 15),
        )
        .await?;
    Ok(OrcaAgentWaitOutcome {
        status: val
            .get("status")
            .and_then(Value::as_str)
            .unwrap_or("unknown")
            .to_string(),
        outcome: val.get("outcome").and_then(Value::as_str).map(String::from),
        blocked_on: val
            .get("blockedOn")
            .and_then(Value::as_str)
            .map(String::from),
        reason: val.get("reason").and_then(Value::as_str).map(String::from),
    })
}

/// Launches a new Orca chat session in an existing worktree via the bundled `orca` CLI
/// (reuses Orca's own capability negotiation and worktree selector resolution).
pub(crate) async fn launch_orca_chat_in_worktree(
    cfg: &OrcaSection,
    worktree_selector: &str,
    agent: &str,
) -> Result<String> {
    let bin = resolve_orca_binary(cfg)
        .context("Orca CLI binary not found; cannot launch new chat session")?;
    let user_data_path = resolve_orca_user_data_path(cfg)?;
    let mut cmd = Command::new(&bin);
    cmd.args([
        "agent",
        "launch",
        "--agent",
        agent,
        "--surface",
        "chat",
        "--worktree",
        worktree_selector,
        "--json",
    ]);
    apply_orca_env(&mut cmd, cfg, &user_data_path, false);
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let out = tokio::time::timeout(Duration::from_secs(30), cmd.output())
        .await
        .context("timed out running `orca agent launch`")?
        .with_context(|| format!("failed to run `{} agent launch`", bin.display()))?;
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    if !out.status.success() {
        let msg = if !stdout.trim().is_empty() {
            stdout.trim()
        } else {
            stderr.trim()
        };
        bail!("`orca agent launch` failed: {}", sanitize_orca_log(msg));
    }
    let val: Value = serde_json::from_str(stdout.trim())
        .with_context(|| format!("unexpected JSON from `orca agent launch`: {}", stdout.trim()))?;
    let sid = val
        .pointer("/result/orcaSessionId")
        .or_else(|| val.pointer("/result/outcome/orcaSessionId"))
        .or_else(|| val.pointer("/result/session/orcaSessionId"))
        .or_else(|| val.pointer("/result/receipt/orcaSessionId"))
        .or_else(|| val.get("orcaSessionId"))
        .and_then(Value::as_str)
        .map(strip_orca_session_prefix)
        .filter(|s| !s.is_empty())
        .context("Orca launched the session, but response did not contain orcaSessionId")?;
    Ok(sid.to_string())
}

pub(crate) fn strip_orca_session_prefix(raw: &str) -> &str {
    raw.trim()
        .strip_prefix("chat:")
        .unwrap_or(raw.trim())
        .strip_prefix("orca_session_id:")
        .unwrap_or(raw.trim().strip_prefix("chat:").unwrap_or(raw.trim()))
}

pub(crate) fn normalize_orca_session_addr(raw: &str) -> String {
    let bare = strip_orca_session_prefix(raw);
    format!("orca_session_id:{bare}")
}

pub(crate) async fn paired_owner(
    client: &OrcaRpcClient,
    app_id: &str,
    region: &str,
) -> Option<String> {
    let apps = fetch_orca_lark_apps(client).await.ok()?;
    let mut matches = apps
        .into_iter()
        .filter(|a| a.app_id == app_id && a.region == region);
    let app = matches.next()?;
    if matches.next().is_some() {
        return None;
    }
    app.paired_owner().map(str::to_owned)
}

async fn fetch_orca_lark_apps(client: &OrcaRpcClient) -> Result<Vec<OrcaLarkAppStatus>> {
    let val = client.call("bots.lark.state", None, RPC_TIMEOUT).await?;
    let ok = val.get("ok").and_then(Value::as_bool).unwrap_or(false);
    if !ok {
        let err = val
            .get("error")
            .and_then(Value::as_str)
            .unwrap_or("unknown_error");
        let detail = val.get("detail").and_then(Value::as_str).unwrap_or("");
        if detail.is_empty() {
            bail!("Orca `bots.lark.state` returned error: {err}");
        }
        bail!("Orca `bots.lark.state` returned error: {err} ({detail})");
    }
    let apps = val
        .pointer("/value/apps")
        .cloned()
        .map(serde_json::from_value::<Vec<OrcaLarkAppStatus>>)
        .transpose()
        .context("unexpected `bots.lark.state` payload from Orca")?
        .unwrap_or_default();
    Ok(apps)
}

async fn resolve_or_create_orca_bot(
    client: &OrcaRpcClient,
    bundle: &AgentBundle,
    app_id: &str,
) -> Result<(String, String)> {
    let (bots_enabled, bots) = fetch_orca_bots(client).await?;
    if !bots_enabled {
        bail!("Orca Bots feature is disabled on this Orca host; enable Bots in Orca first");
    }

    let wanted_name = sanitize_orca_bot_name(
        &bundle.config.agent.display_name,
        &bundle.config.agent.id,
    );

    match select_existing_orca_bot(&bots, bundle, Some(app_id)) {
        BotTargetResolution::Matched { id, name } => {
            if bundle.config.orca.bot_id.is_none()
                && bots.len() == 1
                && !bots[0].lark_apps.iter().any(|l| l.app_id == app_id)
                && bots[0].name.to_lowercase() != wanted_name.to_lowercase()
                && bots[0].name.to_lowercase() != bundle.config.agent.id.to_lowercase()
            {
                info!(
                    bot_id = %id,
                    bot_name = %name,
                    "auto-selected the single existing Orca bot for Feishu handoff"
                );
            }
            return Ok((id, name));
        }
        BotTargetResolution::Ambiguous { available } if bundle.config.orca.bot_id.is_some() => {
            let explicit = bundle.config.orca.bot_id.as_deref().unwrap_or("");
            bail!(
                "configured [orca].bot_id `{explicit}` was not found in Orca.\n{}",
                format_bot_selection_help(&wanted_name, &available, false)
            );
        }
        BotTargetResolution::Ambiguous { available } => {
            // Multiple existing bots with no name/app_id match; avoid failing opaquely on
            // Orca's `ownerOnly` bots.create gate and give an actionable bot list instead.
            bail!("{}", format_bot_selection_help(&wanted_name, &available, false));
        }
        BotTargetResolution::NoBots | BotTargetResolution::RuntimeUnavailable => {}
    }

    // No bots exist yet: try `bots.create` (works on runtimes that allow local creation;
    // on Orca >=1.4.313 where local-cli is refused by `ownerOnly`, surface a clear guide).
    let mut create_params = serde_json::Map::new();
    create_params.insert("name".into(), Value::String(wanted_name.clone()));
    if let Some(agent) = bundle
        .config
        .orca
        .bot_agent
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        create_params.insert("agent".into(), Value::String(agent.to_string()));
    }
    let created = match client
        .call("bots.create", Some(Value::Object(create_params)), RPC_TIMEOUT)
        .await
    {
        Ok(val) => val,
        Err(e) => {
            let msg = e.to_string();
            if msg.contains("can’t create a bot")
                || msg.contains("can't create a bot")
                || msg.contains("invalid_argument")
            {
                bail!("{}", format_bot_selection_help(&wanted_name, &bots, false));
            }
            return Err(e);
        }
    };
    let bot_id = created
        .pointer("/bot/id")
        .and_then(Value::as_str)
        .context("Orca `bots.create` response missing bot.id")?
        .to_string();
    let bot_name = created
        .pointer("/bot/name")
        .and_then(Value::as_str)
        .unwrap_or(&wanted_name)
        .to_string();
    info!(bot_id = %bot_id, bot_name = %bot_name, "created new Orca bot for Feishu handoff");
    Ok((bot_id, bot_name))
}

pub async fn sync_feishu_handoff(
    client: &OrcaRpcClient,
    bundle: &AgentBundle,
    creds: &FeishuCredentials,
    force_reconnect: bool,
) -> Result<HandoffBinding> {
    sync_target(client, bundle, creds, force_reconnect, None).await
}

pub(crate) async fn sync_target(
    client: &OrcaRpcClient,
    bundle: &AgentBundle,
    creds: &FeishuCredentials,
    force_reconnect: bool,
    change: Option<&crate::orca_hub::HandoffChange>,
) -> Result<HandoffBinding> {
    let app_id = creds.app_id.trim();
    let (bot_id, bot_name) = if let Some(change) = change {
        // A deleted or paused target must not fall through to fuzzy matching or creation.
        let (enabled, bots) = fetch_orca_bots(client).await?;
        let bot = bots
            .iter()
            .find(|bot| enabled && !bot.paused && bot.id == change.bot_id)
            .context("Hub handoff target no longer available")?;
        change.verify(&bundle.dir, app_id)?;
        (bot.id.clone(), bot.name.clone())
    } else {
        resolve_or_create_orca_bot(client, bundle, app_id).await?
    };
    sync_resolved_bot(client, bundle, creds, force_reconnect, bot_id, bot_name).await
}

async fn sync_resolved_bot(
    client: &OrcaRpcClient,
    bundle: &AgentBundle,
    creds: &FeishuCredentials,
    force_reconnect: bool,
    bot_id: String,
    bot_name: String,
) -> Result<HandoffBinding> {
    let app_id = creds.app_id.trim();
    let app_secret = creds.app_secret.trim();
    let region = bundle.feishu_region();
    let configured = BindingConfig::from_bundle(bundle);
    let apps = fetch_orca_lark_apps(client).await?;

    if let Some(existing) = apps.iter().find(|a| a.app_id == app_id) {
        if existing.bot_id != bot_id {
            bail!(
                "Feishu app `{app_id}` is already linked to another Orca bot (`{}`); set [orca].bot_id = \"{}\" or disconnect it in Orca first",
                existing.bot_id,
                existing.bot_id
            );
        }
        if !force_reconnect
            && existing.region == region
            && existing.ws_state == "connected"
            && existing.pairing_code.is_none()
        {
            return Ok(HandoffBinding {
                configured,
                bot_id,
                bot_name,
                app_id: app_id.to_string(),
                feishu_app_name: existing.feishu_app_name().map(str::to_owned),
                region: region.to_string(),
                ws_state: existing.ws_state.clone(),
                pairing_code: None,
                status: "connected".to_string(),
            });
        }
    }

    let already_linked_same_bot = apps
        .iter()
        .any(|a| a.app_id == app_id && a.bot_id == bot_id && a.region == region);

    let mut params = serde_json::Map::new();
    params.insert("botId".into(), Value::String(bot_id.clone()));
    params.insert("region".into(), Value::String(region.to_string()));
    params.insert("appId".into(), Value::String(app_id.to_string()));
    params.insert("appSecret".into(), Value::String(app_secret.to_string()));
    if already_linked_same_bot {
        params.insert("replaceAppId".into(), Value::String(app_id.to_string()));
    }

    let res = client
        .call(
            "bots.lark.connectManual",
            Some(Value::Object(params)),
            RPC_TIMEOUT,
        )
        .await?;

    if res.get("ok").and_then(Value::as_bool) != Some(true) {
        let err = res
            .get("error")
            .and_then(Value::as_str)
            .unwrap_or("connect_failed");
        let detail = res.get("detail").and_then(Value::as_str).unwrap_or("");
        if detail.is_empty() {
            bail!("Orca `bots.lark.connectManual` refused ({err})");
        }
        bail!("Orca `bots.lark.connectManual` refused ({err}): {detail}");
    }

    let value = res.get("value").cloned().unwrap_or(Value::Null);
    let status = value
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or("connected")
        .to_string();
    if status == "auth_error" {
        let err = value
            .get("error")
            .and_then(Value::as_str)
            .unwrap_or("invalid_credentials");
        bail!("Feishu credentials rejected by Orca (`{err}`); verify app_id/app_secret and region");
    }

    let ws_state = value
        .pointer("/app/wsState")
        .and_then(Value::as_str)
        .unwrap_or("connecting")
        .to_string();
    let pairing_code = value
        .get("pairingCode")
        .and_then(Value::as_str)
        .or_else(|| value.pointer("/app/pairingCode").and_then(Value::as_str))
        .map(String::from);
    let feishu_app_name = value
        .pointer("/app/botName")
        .and_then(Value::as_str)
        .and_then(crate::engine::status_name)
        .map(str::to_owned)
        .or_else(|| {
            apps.iter()
                .find(|a| a.app_id == app_id && a.region == region)
                .and_then(OrcaLarkAppStatus::feishu_app_name)
                .map(str::to_owned)
        });

    Ok(HandoffBinding {
        configured,
        bot_id,
        bot_name,
        app_id: app_id.to_string(),
        feishu_app_name,
        region: region.to_string(),
        ws_state,
        pairing_code,
        status,
    })
}

pub async fn disconnect_feishu_handoff(
    client: &OrcaRpcClient,
    bot_id: &str,
    app_id: &str,
) -> Result<()> {
    let res = client
        .call(
            "bots.lark.disconnect",
            Some(json!({ "botId": bot_id, "appId": app_id })),
            Duration::from_secs(5),
        )
        .await?;
    if res.get("ok").and_then(Value::as_bool) == Some(true) {
        Ok(())
    } else {
        let err = res
            .get("error")
            .and_then(Value::as_str)
            .unwrap_or("disconnect_failed");
        bail!("Orca `bots.lark.disconnect` failed: {err}");
    }
}

pub async fn probe_orca_status(bundle: &AgentBundle) -> OrcaDoctorProbe {
    let bin = resolve_orca_binary(&bundle.config.orca);
    let user_data_path = resolve_orca_user_data_path(&bundle.config.orca)
        .map(|p| p.display().to_string())
        .unwrap_or_else(|_| "<unknown>".to_string());

    let mut probe = OrcaDoctorProbe {
        binary_ok: bin.is_some(),
        binary_path: bin.map(|p| p.display().to_string()),
        user_data_path,
        runtime_reachable: false,
        runtime_pid: None,
        lark_ws_state: None,
        lark_bot_id: None,
        lark_bot_name: None,
        lark_group_msg_status: None,
        lark_pairing_needed: false,
        error: None,
    };

    let Some(client) = try_attach_running(&bundle.config.orca).await else {
        return probe;
    };
    probe.runtime_reachable = true;
    probe.runtime_pid = Some(client.metadata.pid);
    probe.user_data_path = client.user_data_path.display().to_string();

    if let Ok(creds) = bundle.load_feishu_creds(None) {
        match fetch_orca_lark_apps(&client).await {
            Ok(apps) => {
                if let Some(app) = apps.iter().find(|a| a.app_id == creds.app_id.trim()) {
                    probe.lark_ws_state = Some(app.ws_state.clone());
                    probe.lark_bot_id = Some(app.bot_id.clone());
                    probe.lark_bot_name = app.bot_name.clone();
                    probe.lark_group_msg_status = app.group_msg_status.clone();
                    probe.lark_pairing_needed =
                        app.pairing_code.is_some() || app.owner_open_id.is_none();
                }
            }
            Err(e) => {
                probe.error = Some(e.to_string());
            }
        }
    }

    probe
}

/// Runs `namo up` in `mode = "orca"`:
/// - Never starts Namo's own Feishu WebSocket, CardKit renderer, engines, memory, or triggers.
/// - Attaches to any running Orca (Desktop App or `orca serve`), or launches according to `[orca].launch`.
/// - Hands the Feishu bot credentials over to Orca via local Unix Socket JSON-RPC.
/// - Watches `agent.toml` for live mode switch (`orca` -> `native`) or config reload.
pub async fn run_orca_bridge(
    agent_dir: &Path,
    creds_override: Option<&Path>,
    origin: Option<&ModeOrigin>,
    extra_allow_users: &[String],
    change: Option<&crate::orca_hub::HandoffChange>,
) -> Result<(BridgeExit, Option<owner_alert::DepartingOwner>)> {
    let initial = AgentBundle::load(agent_dir)?;
    let creds = initial.load_feishu_creds(creds_override)?;
    let creds_path = initial.feishu_creds_path(creds_override)?;
    let ipc_socket = initial.ipc_socket.clone();
    let watch_dir = initial.dir.clone();
    let feishu_api = FeishuApi::new(initial.feishu_api_host(), creds.clone());

    info!(
        agent = %initial.config.agent.id,
        mode = "orca",
        launch = %initial.config.orca.launch.as_str(),
        region = %initial.feishu_region(),
        "namo up starting in Orca handoff mode (Namo native Feishu/engine pipeline bypassed)"
    );

    let mut managed = ensure_orca_runtime(&initial.config.orca).await?;
    info!(
        pid = managed.client.metadata.pid,
        user_data = %managed.client.user_data_path.display(),
        attached_existing = managed.attached_existing,
        "connected to Orca runtime"
    );

    let mut binding = sync_target(&managed.client, &initial, &creds, false, change).await?;
    // connectManual accepts the handoff. Only a subsequent state sample can
    // confirm its live socket, including when the RPC claimed immediate success.
    if origin.is_some() && binding.ws_state == "connected" {
        binding.ws_state = "connecting".into();
    }
    // Some connectors finish asynchronously. Commit a staged explicit Hub
    // selection once, after the verified app reports a successful connection.
    let mut pending_sync = change;
    log_handoff_binding(&binding);
    let mut mode_poll = mode_poll::ModePoll::open(&initial, &binding, origin);
    let mut recovery = mode_poll::Recovery::default();
    let switch = origin.and_then(ModeOrigin::commit);
    owner_alert::observe(&initial, &feishu_api, Some(&managed.client), None, switch);
    let mut receipt = if let Some(origin) = origin {
        receipt::Receipt::start(origin, &initial, &feishu_api, &binding, creds_override)
    } else {
        receipt::Receipt::default()
    };
    let state = Arc::new(RwLock::new(OrcaIpcState::new(
        binding.clone(),
        Some(managed.client.clone()),
    )));
    let ipc_sock_c = ipc_socket.clone();
    let ipc_state = state.clone();
    let ipc_task = tokio::spawn(async move {
        if let Err(e) = serve_orca_ipc(&ipc_sock_c, ipc_state).await {
            warn!("Orca-mode IPC server error: {e}");
        }
    });

    let (reload_tx, mut reload_rx) = mpsc::unbounded_channel::<()>();
    let _watcher = start_orca_watcher(&watch_dir, &creds_path, reload_tx);

    let mut current_bundle = initial;
    let mut current_creds = creds;
    let mut current_api = feishu_api;
    let mut last_ws_state = binding.ws_state.clone();
    let mut health_secs = current_bundle.config.orca.poll_interval_secs.max(3);
    let mut last_health_check = Instant::now();
    // Orca alone owns the WebSocket. A local activity signal gates bounded REST checks.
    let mut fast_tick = tokio::time::interval(Duration::from_secs(2));
    fast_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    // Prime history before processing commands. A failed baseline is retried by
    // ModePoll, never interpreted as an empty history.
    if let Some(poll) = mode_poll.as_mut() {
        if receipt.pending() {
            let _ = tokio::time::timeout(PROBE_TIMEOUT, poll.prime(&current_api)).await;
        } else {
            poll.prime(&current_api).await;
        }
    }

    let exit_reason = loop {
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {
                info!("received SIGINT, stopping Orca handoff bridge");
                break BridgeExit::Shutdown;
            }
            _ = sigterm_wait() => {
                info!("received SIGTERM, stopping Orca handoff bridge");
                break BridgeExit::Shutdown;
            }
            Some(()) = reload_rx.recv() => {
                tokio::time::sleep(Duration::from_millis(250)).await;
                while reload_rx.try_recv().is_ok() {}
                match AgentBundle::load(&watch_dir) {
                    Ok(reloaded) => {
                        if reloaded.config.agent.mode != AgentMode::Orca {
                            let target = reloaded.config.agent.mode;
                            info!(target = %target, "agent.toml switched mode; handing off from Orca");
                            break BridgeExit::SwitchMode {
                                target,
                                origin: None,
                            };
                        }
                        match reloaded.load_feishu_creds(creds_override) {
                            Ok(new_creds) => {
                                let creds_changed = new_creds.app_id != current_creds.app_id
                                    || new_creds.app_secret != current_creds.app_secret
                                    || reloaded.feishu_region() != current_bundle.feishu_region();
                                // A duplicate file notification must not start a second
                                // connectManual while this exact handoff is still pending.
                                if receipt.pending() && !creds_changed
                                    && origin.is_some_and(|o| o.verify(&reloaded, creds_override).is_ok())
                                {
                                    continue;
                                }
                                receipt.replace();
                                pending_sync = None;
                                let previous = binding.clone();
                                let synced = binding.reload(
                                    &managed.client, &reloaded, &new_creds, creds_changed,
                                ).await;
                                state.write().await.binding = binding.clone();
                                if !synced {
                                    // Keep the old connector, credentials and poll origin. Still
                                    // honor access revocations and the new on-disk bot selector.
                                    current_bundle.config.access = reloaded.config.access;
                                    current_bundle.config.orca.bot_id = reloaded.config.orca.bot_id;
                                    owner_alert::observe(&current_bundle, &current_api, Some(&managed.client), None, None);
                                    continue;
                                }
                                if binding.app_id != previous.app_id
                                    && current_bundle.config.orca.disconnect_on_stop
                                {
                                    let _ = disconnect_feishu_handoff(
                                        &managed.client,
                                        &previous.bot_id,
                                        &previous.app_id,
                                    )
                                    .await;
                                }
                                if (binding.app_id != previous.app_id
                                    || binding.bot_id != previous.bot_id
                                    || binding.region != previous.region
                                    || reloaded.db_path != current_bundle.db_path)
                                    && let Some(poll) = mode_poll.take()
                                {
                                    poll.clear();
                                }
                                current_api = FeishuApi::new(reloaded.feishu_api_host(), new_creds.clone());
                                current_bundle = reloaded;
                                current_creds = new_creds;
                                health_secs = current_bundle.config.orca.poll_interval_secs.max(3);
                                last_ws_state = binding.ws_state.clone();
                                log_handoff_binding(&binding);
                                owner_alert::observe(&current_bundle, &current_api, Some(&managed.client), None, None);
                            }
                            Err(e) => warn!("hot-reload skipped (invalid Feishu credentials): {e}"),
                        }
                    }
                    Err(e) => warn!("hot-reload skipped (invalid agent.toml): {e}"),
                }
            }
            _ = fast_tick.tick() => {
                // 1. Lightweight local socket poll for inbound Feishu `/mode` commands & WS state.
                let probe = fetch_orca_lark_apps(&managed.client);
                let lark_apps_res = if receipt.pending() {
                    tokio::time::timeout(PROBE_TIMEOUT, probe).await
                        .context("Orca state probe timed out").and_then(|r| r)
                } else {
                    probe.await
                };
                if let Ok(apps) = &lark_apps_res
                    && let Some(app) = mode_poll::bound_app(apps, &binding)
                {
                    if app.ws_state != last_ws_state {
                        info!(
                            app_id = %app.app_id,
                            prev = %last_ws_state,
                            curr = %app.ws_state,
                            "Orca Feishu WebSocket state changed"
                        );
                        last_ws_state = app.ws_state.clone();
                        binding.ws_state = app.ws_state.clone();
                        state.write().await.binding = binding.clone();
                    }
                    // `bots.lark.state` reports the Feishu app display name in `botName`, not the Orca bot name.
                    let app_name = app.feishu_app_name().map(str::to_owned);
                    if app_name != binding.feishu_app_name {
                        binding.feishu_app_name = app_name;
                        state.write().await.binding = binding.clone();
                    }
                    if app.ws_state == "connected" && app.pairing_code.is_none()
                        && let Some(change) = pending_sync.take()
                        && (change.bot_id != binding.bot_id
                            || change.verify(agent_dir, &binding.app_id).is_err()
                            || change.sync_hub_active_target_to_bot().is_err())
                    {
                        warn!("could not confirm Hub target after handoff; keeping existing selection");
                    }
                    receipt.observe(Some(apps));
                    if binding.pairing_code.is_some() && app.owner_open_id.is_some() {
                        let _ = managed
                            .client
                            .call(
                                "bots.lark.completePairing",
                                Some(json!({ "appId": binding.app_id })),
                                RPC_TIMEOUT,
                            )
                            .await;
                        info!(
                            app_id = %binding.app_id,
                            "Orca Feishu owner pairing completed"
                        );
                        binding.pairing_code = None;
                        binding.status = "connected".to_string();
                        state.write().await.binding = binding.clone();
                    }

                    if mode_poll.is_none() {
                        mode_poll = recovery.try_open(&current_api, &current_bundle, &binding, app, extra_allow_users).await;
                    }
                    if let Some(poll) = mode_poll.as_mut()
                        && let Some(exit) = poll.check(
                            &managed.client,
                            &current_api,
                            &current_bundle,
                            &binding,
                            app,
                            extra_allow_users,
                        ).await
                    {
                        break exit;
                    }
                } else {
                    receipt.observe(None);
                }

                if last_health_check.elapsed() < Duration::from_secs(health_secs) {
                    continue;
                }
                last_health_check = Instant::now();

                // 2. Periodic child/runtime recovery check.
                if let Some(child) = managed.managed_child.as_mut()
                    && let Ok(Some(status)) = child.try_wait()
                {
                    warn!("Namo-managed `orca serve` exited ({status}); attempting to re-attach or restart");
                    receipt.replace();
                    pending_sync = None;
                    managed.managed_child = None;
                    match ensure_orca_runtime(&current_bundle.config.orca).await {
                        Ok(next) => {
                            managed = next;
                            state.write().await.client = Some(managed.client.clone());
                            if !binding.mismatched() && let Ok(updated) = sync_feishu_handoff(
                                &managed.client,
                                &current_bundle,
                                &current_creds,
                                false,
                            )
                            .await
                            {
                                last_ws_state = updated.ws_state.clone();
                                binding = updated.clone();
                                state.write().await.binding = updated;
                                log_handoff_binding(&binding);
                            }
                        }
                        Err(e) => {
                            warn!("unable to recover Orca runtime: {e}");
                        }
                    }
                    continue;
                }

                if lark_apps_res.is_err()
                    && let Some(reattached) = try_attach_running(&current_bundle.config.orca).await
                {
                    if receipt.pending()
                        && reattached.metadata.runtime_id == managed.client.metadata.runtime_id
                    {
                        // A missed state probe alone must not restart the same handoff.
                        continue;
                    }
                    info!(
                        pid = reattached.metadata.pid,
                        "re-attached to restarted Orca runtime"
                    );
                    receipt.replace();
                    pending_sync = None;
                    managed.client = reattached;
                    state.write().await.client = Some(managed.client.clone());
                    if !binding.mismatched() && let Ok(updated) = sync_feishu_handoff(
                        &managed.client,
                        &current_bundle,
                        &current_creds,
                        false,
                    )
                    .await
                    {
                        last_ws_state = updated.ws_state.clone();
                        binding = updated.clone();
                        state.write().await.binding = updated;
                    }
                }
            }
        }
    };

    receipt
        .finish(matches!(exit_reason, BridgeExit::Shutdown))
        .await;
    ipc_task.abort();
    let owner = if matches!(exit_reason, BridgeExit::SwitchMode { .. }) {
        owner_alert::before_disconnect(&managed.client, &current_bundle, &binding).await
    } else {
        None
    };
    let result = mode_poll::finish(
        &managed.client,
        &binding,
        mode_poll,
        exit_reason,
        current_bundle.config.orca.disconnect_on_stop,
    )
    .await;
    managed.stop_managed_child().await;
    let _ = fs::remove_file(&ipc_socket);
    result.map(|exit| (exit, owner))
}

fn log_handoff_binding(b: &HandoffBinding) {
    info!(
        bot_id = %b.bot_id,
        bot_name = %b.bot_name,
        app_id = %b.app_id,
        region = %b.region,
        status = %b.status,
        ws_state = %b.ws_state,
        "Feishu bot handed off to Orca"
    );
    if let Some(code) = &b.pairing_code {
        // Never persist plaintext pairing codes into daemon log files; only print on interactive TTY.
        if std::io::stderr().is_terminal() {
            eprintln!(
                "[namo] Orca requires one-time Feishu ownership confirmation: DM your Feishu bot with `pair {code}`"
            );
        } else {
            warn!(
                app_id = %b.app_id,
                pairing_required = true,
                "Orca requires one-time Feishu ownership confirmation (code withheld from log file; check Orca UI or Feishu switch notice)"
            );
        }
    }
    if b.status == "pending_admin" {
        warn!(
            app_id = %b.app_id,
            "Feishu app permissions are pending org admin approval; approve in Feishu Admin Console"
        );
    } else if b.status == "pending_enable" {
        warn!(
            app_id = %b.app_id,
            "Feishu app Bot feature is not enabled or unpublished; publish a version in Feishu Developer Console"
        );
    }
}

fn start_orca_watcher(
    agent_dir: &Path,
    creds_path: &Path,
    tx: mpsc::UnboundedSender<()>,
) -> Option<RecommendedWatcher> {
    let creds_name = creds_path.file_name().map(|s| s.to_os_string());
    let mut watcher = notify::recommended_watcher(move |res: notify::Result<Event>| {
        if let Ok(ev) = res
            && crate::config::is_orca_reload_event(&ev, creds_name.as_deref())
        {
            let _ = tx.send(());
        }
    })
    .ok()?;
    let _ = watcher.watch(agent_dir, RecursiveMode::NonRecursive);
    if let Some(parent) = creds_path.parent()
        && parent != agent_dir
        && parent.exists()
    {
        let _ = watcher.watch(parent, RecursiveMode::NonRecursive);
    }
    Some(watcher)
}

pub(crate) struct OrcaIpcState {
    pub(crate) binding: HandoffBinding,
    pub(crate) client: Option<OrcaRpcClient>,
}

impl OrcaIpcState {
    pub(crate) fn new(binding: HandoffBinding, client: Option<OrcaRpcClient>) -> Self {
        Self { binding, client }
    }
}

async fn serve_orca_ipc(socket_path: &Path, state: Arc<RwLock<OrcaIpcState>>) -> Result<()> {
    let _ = fs::remove_file(socket_path);
    let listener = UnixListener::bind(socket_path)
        .with_context(|| format!("failed to bind IPC socket {}", socket_path.display()))?;
    loop {
        let (stream, _) = listener.accept().await?;
        let state_c = state.clone();
        tokio::spawn(async move {
            let _ = handle_orca_ipc_conn(stream, state_c).await;
        });
    }
}

async fn handle_orca_ipc_conn(
    stream: UnixStream,
    state: Arc<RwLock<OrcaIpcState>>,
) -> Result<()> {
    let (read_half, mut write_half) = stream.into_split();
    let mut reader = BufReader::new(read_half);
    let mut line = String::new();
    reader.read_line(&mut line).await?;
    let req: IpcRequest = serde_json::from_str(line.trim())?;

    let resp = match req {
        IpcRequest::Ping => {
            let (b, client) = {
                let guard = state.read().await;
                (guard.binding.clone(), guard.client.clone())
            };
            IpcResponse {
                ok: true,
                message: b.resolve_cli_status(client.as_ref()).await,
            }
        }
        IpcRequest::Ask { .. } | IpcRequest::ReleaseQuarantine { .. } => IpcResponse {
            ok: false,
            message: "this agent is running in mode=orca (Feishu is managed directly by Orca)"
                .into(),
        },
    };
    write_half
        .write_all(format!("{}\n", serde_json::to_string(&resp)?).as_bytes())
        .await?;
    Ok(())
}

#[cfg(unix)]
async fn sigterm_wait() {
    use tokio::signal::unix::{SignalKind, signal};
    if let Ok(mut sig) = signal(SignalKind::terminate()) {
        sig.recv().await;
    } else {
        std::future::pending::<()>().await;
    }
}

#[cfg(not(unix))]
async fn sigterm_wait() {
    std::future::pending::<()>().await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;
    use tempfile::TempDir;

    pub(super) async fn spawn_mock_orca_server(
        dir: &Path,
        runtime_id: &str,
        token: &str,
        calls: Arc<Mutex<Vec<(String, Value)>>>,
        handler: impl Fn(&str, &Value) -> Value + Send + Sync + 'static,
    ) -> tokio::task::JoinHandle<()> {
        let sock = dir.join("orca.sock");
        let _ = fs::remove_file(&sock);
        let meta = json!({
            "runtimeId": runtime_id,
            "pid": std::process::id(),
            "transports": [{ "kind": "unix", "endpoint": sock.display().to_string() }],
            "authToken": token,
            "startedAt": 1700000000u64,
        });
        fs::write(
            dir.join(RUNTIME_METADATA_FILE),
            serde_json::to_string(&meta).unwrap(),
        )
        .unwrap();

        let listener = UnixListener::bind(&sock).unwrap();
        let rt_id = runtime_id.to_string();
        let expected_token = token.to_string();
        let handler = Arc::new(handler);

        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let rt_id = rt_id.clone();
                let expected_token = expected_token.clone();
                let calls = calls.clone();
                let handler = handler.clone();
                tokio::spawn(async move {
                    let (r, mut w) = stream.into_split();
                    let mut reader = BufReader::new(r);
                    let mut line = String::new();
                    if reader.read_line(&mut line).await.unwrap_or(0) == 0 {
                        return;
                    }
                    let req: Value = serde_json::from_str(line.trim()).unwrap();
                    let id = req.get("id").and_then(Value::as_str).unwrap().to_string();
                    let auth = req
                        .get("authToken")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    let method = req
                        .get("method")
                        .and_then(Value::as_str)
                        .unwrap()
                        .to_string();
                    let params = req.get("params").cloned().unwrap_or(Value::Null);
                    calls.lock().unwrap().push((method.clone(), params.clone()));

                    // Send a keepalive frame first to verify the client skips keepalives.
                    let _ = w.write_all(b"{\"_keepalive\":true}\n").await;

                    let resp = if auth != expected_token {
                        json!({
                            "id": id,
                            "ok": false,
                            "error": { "code": "unauthorized", "message": "bad token" },
                            "_meta": { "runtimeId": rt_id }
                        })
                    } else {
                        let result = handler(&method, &params);
                        json!({
                            "id": id,
                            "ok": true,
                            "result": result,
                            "_meta": { "runtimeId": rt_id }
                        })
                    };
                    let _ = w
                        .write_all(format!("{}\n", serde_json::to_string(&resp).unwrap()).as_bytes())
                        .await;
                });
            }
        })
    }

    pub(super) fn make_test_bundle(
        dir: &Path,
        user_data: &Path,
        extra_orca_toml: &str,
    ) -> AgentBundle {
        let creds_path = dir.join("creds.json");
        fs::write(
            &creds_path,
            r#"{"app_id":"cli_0123456789abcdef","app_secret":"sec_super_secret_value"}"#,
        )
        .unwrap();
        let toml = format!(
            r#"
[agent]
id = "mimi"
display_name = "🍯 MiMi"
mode = "orca"

[feishu]
credentials = "{}"
domain = "feishu"

[orca]
user_data_path = "{}"
{}
"#,
            creds_path.display(),
            user_data.display(),
            extra_orca_toml
        );
        fs::write(dir.join("agent.toml"), &toml).unwrap();
        let config: crate::config::AgentConfig = toml::from_str(&toml).unwrap();
        let state_dir = dir.join(".state");
        let attachments_dir = state_dir.join("attachments");
        let memory_dir = dir.join("memory");
        fs::create_dir_all(&attachments_dir).unwrap();
        fs::create_dir_all(&memory_dir).unwrap();
        AgentBundle {
            dir: dir.to_path_buf(),
            config,
            persona_text: String::new(),
            db_path: state_dir.join("namo.db"),
            ipc_socket: state_dir.join("daemon.sock"),
            attachments_dir,
            memory_dir,
        }
    }

    #[tokio::test]
    async fn attaches_to_running_mock_orca_and_creates_bot_then_connects_feishu() {
        let tmp = TempDir::new().unwrap();
        let orca_dir = tmp.path().join("orca-data");
        let agent_dir = tmp.path().join("agent");
        fs::create_dir_all(&orca_dir).unwrap();
        fs::create_dir_all(&agent_dir).unwrap();

        let calls = Arc::new(Mutex::new(Vec::<(String, Value)>::new()));
        let server = spawn_mock_orca_server(
            &orca_dir,
            "rt_test_1",
            "tok_secret_123",
            calls.clone(),
            |method, params| match method {
                "status.get" => json!({ "ready": true }),
                "bots.list" => json!({ "botsEnabled": true, "bots": [] }),
                "bots.create" => json!({
                    "bot": {
                        "id": "bot_created_1",
                        "name": params.get("name").and_then(Value::as_str).unwrap_or("Namo")
                    }
                }),
                "bots.lark.state" => json!({ "ok": true, "value": { "apps": [] } }),
                "bots.lark.connectManual" => json!({
                    "ok": true,
                    "value": {
                        "status": "pairing_needed",
                        "pairingCode": "ABCD-1234",
                        "app": {
                            "appId": params["appId"],
                            "region": params["region"],
                            "botId": params["botId"],
                            "wsState": "connected",
                            "pairingCode": "ABCD-1234"
                        }
                    }
                }),
                "bots.lark.disconnect" => json!({ "ok": true, "value": null }),
                other => panic!("unexpected RPC method: {other}"),
            },
        )
        .await;

        let bundle = make_test_bundle(&agent_dir, &orca_dir, "bot_agent = \"codex\"");
        let creds = bundle.load_feishu_creds(None).unwrap();

        // ensure_orca_runtime MUST attach directly without spawning any subprocess even though
        // launch defaults to `serve` and no `orca` binary was invoked!
        let managed = ensure_orca_runtime(&bundle.config.orca).await.unwrap();
        assert!(managed.attached_existing);
        assert!(managed.managed_child.is_none());

        let binding = sync_feishu_handoff(&managed.client, &bundle, &creds, false)
            .await
            .unwrap();
        assert_eq!(binding.bot_id, "bot_created_1");
        assert_eq!(binding.bot_name, "🍯 MiMi");
        assert_eq!(binding.status, "pairing_needed");
        assert_eq!(binding.pairing_code.as_deref(), Some("ABCD-1234"));
        assert_eq!(binding.ws_state, "connected");

        disconnect_feishu_handoff(&managed.client, &binding.bot_id, &binding.app_id)
            .await
            .unwrap();

        let recorded = calls.lock().unwrap();
        let methods: Vec<&str> = recorded.iter().map(|(m, _)| m.as_str()).collect();
        assert_eq!(
            methods,
            vec![
                "status.get",
                "bots.list",
                "bots.create",
                "bots.lark.state",
                "bots.lark.connectManual",
                "bots.lark.disconnect",
            ]
        );
        // Verify bots.create received our display_name and optional bot_agent.
        assert_eq!(recorded[2].1["name"], "🍯 MiMi");
        assert_eq!(recorded[2].1["agent"], "codex");
        // Verify connectManual received appId/region/botId without replaceAppId.
        assert_eq!(recorded[4].1["appId"], "cli_0123456789abcdef");
        assert_eq!(recorded[4].1["region"], "feishu");
        assert!(recorded[4].1.get("replaceAppId").is_none());

        server.abort();
    }

    #[tokio::test]
    async fn reuses_existing_connected_lark_app_without_redundant_reconnect() {
        let tmp = TempDir::new().unwrap();
        let orca_dir = tmp.path().join("orca-data");
        let agent_dir = tmp.path().join("agent");
        fs::create_dir_all(&orca_dir).unwrap();
        fs::create_dir_all(&agent_dir).unwrap();

        let calls = Arc::new(Mutex::new(Vec::<(String, Value)>::new()));
        let server = spawn_mock_orca_server(
            &orca_dir,
            "rt_test_2",
            "tok_secret_456",
            calls.clone(),
            |method, _params| match method {
                "status.get" => json!({ "ready": true }),
                "bots.list" => json!({
                    "botsEnabled": true,
                    "bots": [{
                        "id": "bot_existing",
                        "name": "Existing Bot",
                        "larkApps": [{ "appId": "cli_0123456789abcdef" }]
                    }]
                }),
                "bots.lark.state" => json!({
                    "ok": true,
                    "value": {
                        "apps": [{
                            "appId": "cli_0123456789abcdef",
                            "region": "feishu",
                            "botId": "bot_existing",
                            "ownerOpenId": "ou_owner_1",
                            "wsState": "connected"
                        }]
                    }
                }),
                other => panic!("should not call `{other}` when already connected"),
            },
        )
        .await;

        let bundle = make_test_bundle(&agent_dir, &orca_dir, "");
        let creds = bundle.load_feishu_creds(None).unwrap();
        let client = try_attach_running(&bundle.config.orca).await.unwrap();
        let binding = sync_feishu_handoff(&client, &bundle, &creds, false)
            .await
            .unwrap();
        assert_eq!(binding.bot_id, "bot_existing");
        assert_eq!(binding.ws_state, "connected");
        assert!(binding.pairing_code.is_none());

        server.abort();
    }

    #[test]
    fn sanitize_orca_log_redacts_pairing_links() {
        assert!(
            sanitize_orca_log("Pairing: orca://pair?token=secret123")
                .contains("redacted")
        );
        assert_eq!(
            sanitize_orca_log("Orca server listening on 127.0.0.1:6768"),
            "Orca server listening on 127.0.0.1:6768"
        );
    }

    #[test]
    fn parses_feishu_mode_commands_with_or_without_mentions() {
        assert_eq!(parse_feishu_mode_command("/mode"), Some(FeishuModeCommand::Status));
        assert_eq!(
            parse_feishu_mode_command("/mode status"),
            Some(FeishuModeCommand::Status)
        );
        assert_eq!(
            parse_feishu_mode_command("/mode native"),
            Some(FeishuModeCommand::SwitchMode(AgentMode::Native))
        );
        assert_eq!(
            parse_feishu_mode_command("@_user_1 /mode agent"),
            Some(FeishuModeCommand::SwitchMode(AgentMode::Native))
        );
        assert_eq!(
            parse_feishu_mode_command("/mode orca-hub"),
            Some(FeishuModeCommand::SwitchMode(AgentMode::OrcaHub))
        );
        assert_eq!(
            parse_feishu_mode_command("/mode hub"),
            Some(FeishuModeCommand::SwitchMode(AgentMode::OrcaHub))
        );
        assert_eq!(
            parse_feishu_mode_command("header context\n/mode native"),
            None
        );
        assert_eq!(
            parse_feishu_mode_command("/mode orca"),
            Some(FeishuModeCommand::AlreadyOrca)
        );
        assert_eq!(parse_feishu_mode_command("hello world"), None);
    }

    #[test]
    fn orca_readiness_detects_missing_orca_and_gives_hint() {
        let missing = OrcaReadiness {
            binary: None,
            runtime_running: false,
            runtime_pid: None,
            launch: OrcaLaunchPolicy::Serve,
        };
        assert!(!missing.can_start());
        assert!(missing.unavailable_message().contains("未检测到 Orca"));

        let attach_only = OrcaReadiness {
            binary: Some(PathBuf::from("/opt/homebrew/bin/orca")),
            runtime_running: false,
            runtime_pid: None,
            launch: OrcaLaunchPolicy::None,
        };
        assert!(!attach_only.can_start());
        assert!(attach_only.unavailable_message().contains("launch = \"none\""));

        let install_ok = OrcaReadiness {
            binary: Some(PathBuf::from("/opt/homebrew/bin/orca")),
            runtime_running: false,
            runtime_pid: None,
            launch: OrcaLaunchPolicy::Serve,
        };
        assert!(install_ok.can_start());
    }

    #[test]
    fn select_existing_orca_bot_handles_single_and_ambiguous_bots() {
        let tmp = TempDir::new().unwrap();
        let orca_dir = tmp.path().join("orca-data");
        let agent_dir = tmp.path().join("agent");
        fs::create_dir_all(&orca_dir).unwrap();
        fs::create_dir_all(&agent_dir).unwrap();
        let bundle = make_test_bundle(&agent_dir, &orca_dir, "");

        let one = vec![OrcaBotSummary {
            id: "bot_only".into(),
            name: "Engineer".into(),
            agent: Some("codex".into()),
            model: None,
            paused: false,
            lark_apps: vec![],
        }];
        match select_existing_orca_bot(&one, &bundle, Some("cli_0123456789abcdef")) {
            BotTargetResolution::Matched { id, name } => {
                assert_eq!(id, "bot_only");
                assert_eq!(name, "Engineer");
            }
            other => panic!("expected single-bot auto-match, got {other:?}"),
        }

        let many = vec![
            OrcaBotSummary {
                id: "bot_pm".into(),
                name: "PM".into(),
                agent: Some("claude".into()),
                model: None,
                paused: false,
                lark_apps: vec![],
            },
            OrcaBotSummary {
                id: "bot_eng".into(),
                name: "Engineer".into(),
                agent: Some("codex".into()),
                model: None,
                paused: false,
                lark_apps: vec![],
            },
        ];
        match select_existing_orca_bot(&many, &bundle, Some("cli_0123456789abcdef")) {
            BotTargetResolution::Ambiguous { available } => {
                assert_eq!(available.len(), 2);
                let help = format_bot_selection_help("🍯 MiMi", &available, true);
                assert!(help.contains("/mode orca PM"));
                assert!(help.contains("/mode orca Engineer"));
            }
            other => panic!("expected Ambiguous for multiple unmatched bots, got {other:?}"),
        }
    }

    #[test]
    fn parses_natural_language_mode_commands_without_false_positives() {
        assert_eq!(
            parse_nl_mode_command("帮我切到 orca-hub 模式吧"),
            Some(NlModeCommand::Switch {
                target: AgentMode::OrcaHub,
                bot_selector: None,
            })
        );
        assert_eq!(
            parse_nl_mode_command("进入 orca 控制台"),
            Some(NlModeCommand::Switch {
                target: AgentMode::OrcaHub,
                bot_selector: None,
            })
        );
        assert_eq!(
            parse_nl_mode_command("切回原生模式"),
            Some(NlModeCommand::Switch {
                target: AgentMode::Native,
                bot_selector: None,
            })
        );
        assert_eq!(
            parse_nl_mode_command("退出 orca 模式"),
            Some(NlModeCommand::Switch {
                target: AgentMode::Native,
                bot_selector: None,
            })
        );
        assert_eq!(
            parse_nl_mode_command("请切换到 orca Engineer"),
            Some(NlModeCommand::Switch {
                target: AgentMode::Orca,
                bot_selector: Some("Engineer".into()),
            })
        );
        assert_eq!(
            parse_nl_mode_command("切到 orca Engineer Codex"),
            Some(NlModeCommand::Switch {
                target: AgentMode::Orca,
                bot_selector: Some("Engineer Codex".into()),
            })
        );
        assert_eq!(
            parse_nl_mode_command("切换到 orca 原生 Engineer AGY"),
            Some(NlModeCommand::Switch {
                target: AgentMode::Orca,
                bot_selector: Some("Engineer AGY".into()),
            })
        );
        assert_eq!(
            parse_nl_mode_command("切到 orca   Engineer   Codex"),
            Some(NlModeCommand::Switch {
                target: AgentMode::Orca,
                bot_selector: Some("Engineer Codex".into()),
            })
        );
        assert_eq!(
            parse_nl_mode_command("switch to orca Engineer AGY"),
            Some(NlModeCommand::Switch {
                target: AgentMode::Orca,
                bot_selector: Some("Engineer AGY".into()),
            })
        );
        assert_eq!(
            parse_nl_mode_command("切到 orca 机器人 Master"),
            Some(NlModeCommand::Switch {
                target: AgentMode::Orca,
                bot_selector: Some("Master".into()),
            })
        );
        assert_eq!(
            parse_nl_mode_command("切到 orca bot Master"),
            Some(NlModeCommand::Switch {
                target: AgentMode::Orca,
                bot_selector: Some("Master".into()),
            })
        );
        assert_eq!(
            parse_nl_mode_command("切到 Orca 原生 Master"),
            Some(NlModeCommand::Switch {
                target: AgentMode::Orca,
                bot_selector: Some("Master".into()),
            })
        );
        assert_eq!(
            parse_nl_mode_command("切到 Orca 模式 Master"),
            Some(NlModeCommand::Switch {
                target: AgentMode::Orca,
                bot_selector: Some("Master".into()),
            })
        );
        assert_eq!(
            parse_nl_mode_command("switch to orca-hub"),
            Some(NlModeCommand::Switch {
                target: AgentMode::OrcaHub,
                bot_selector: None,
            })
        );
        for (phrase, expected) in [
            ("switch to native mode", NlModeCommand::Switch { target: AgentMode::Native, bot_selector: None }),
            ("switch to orca-hub mode", NlModeCommand::Switch { target: AgentMode::OrcaHub, bot_selector: None }),
            ("switch to orca mode", NlModeCommand::Switch { target: AgentMode::Orca, bot_selector: None }),
            ("switch to hub mode", NlModeCommand::Switch { target: AgentMode::OrcaHub, bot_selector: None }),
            ("use native", NlModeCommand::Switch { target: AgentMode::Native, bot_selector: None }),
            ("use orca-hub", NlModeCommand::Switch { target: AgentMode::OrcaHub, bot_selector: None }),
            ("use orca", NlModeCommand::Switch { target: AgentMode::Orca, bot_selector: None }),
            ("go back to native", NlModeCommand::Switch { target: AgentMode::Native, bot_selector: None }),
            ("回原生模式", NlModeCommand::Switch { target: AgentMode::Native, bot_selector: None }),
            ("回原生", NlModeCommand::Switch { target: AgentMode::Native, bot_selector: None }),
            ("切回默认", NlModeCommand::Switch { target: AgentMode::Native, bot_selector: None }),
            ("切到默认", NlModeCommand::Switch { target: AgentMode::Native, bot_selector: None }),
            ("关掉 orca 模式", NlModeCommand::Switch { target: AgentMode::Native, bot_selector: None }),
            ("what mode am i in", NlModeCommand::Status),
            ("mode", NlModeCommand::Status),
            ("当前模式是什么", NlModeCommand::Status),
            ("目前什么模式", NlModeCommand::Status),
            ("我在什么模式", NlModeCommand::Status),
            ("看看当前模式", NlModeCommand::Status),
            ("请问现在是什么模式？", NlModeCommand::Status),
        ] {
            assert_eq!(
                parse_nl_mode_command(phrase),
                Some(expected),
                "mode command failed for `{phrase}`"
            );
        }
        assert_eq!(
            parse_nl_mode_command("现在是什么模式？"),
            Some(NlModeCommand::Status)
        );
        assert_eq!(
            parse_feishu_mode_command("@_user_1 切回 native"),
            Some(FeishuModeCommand::SwitchMode(AgentMode::Native))
        );
        assert_eq!(
            parse_feishu_mode_command("切到 orca-hub"),
            Some(FeishuModeCommand::SwitchMode(AgentMode::OrcaHub))
        );

        // False-positive guards
        assert_eq!(parse_nl_mode_command("用 orca 帮我跑一下测试"), None);
        assert_eq!(parse_nl_mode_command("切到 orca 帮我跑一下测试"), None);
        assert_eq!(parse_nl_mode_command("切到 orca foo for bar"), None);
        assert_eq!(parse_nl_mode_command("切到 orca one two three four"), None);
        assert_eq!(parse_nl_mode_command("帮我把主题切换到 dark 模式"), None);
        assert_eq!(parse_nl_mode_command("改成默认"), None);
        assert_eq!(parse_nl_mode_command("换成默认"), None);
        assert_eq!(parse_nl_mode_command("恢复默认"), None);
        assert_eq!(parse_nl_mode_command("用默认"), None);
        assert_eq!(parse_nl_mode_command("使用默认"), None);
        assert_eq!(parse_nl_mode_command("切到 namo"), None);
        assert_eq!(parse_nl_mode_command("use namo"), None);
        assert_eq!(
            parse_nl_mode_command("恢复默认模式"),
            Some(NlModeCommand::Switch {
                target: AgentMode::Native,
                bot_selector: None,
            })
        );
        assert_eq!(
            parse_nl_mode_command("切回 namo 模式"),
            Some(NlModeCommand::Switch {
                target: AgentMode::Native,
                bot_selector: None,
            })
        );
        assert_eq!(
            parse_nl_mode_command("我觉得切换到 orca-hub 模式会更好，你怎么看？"),
            None
        );
        assert_eq!(
            parse_feishu_mode_command("第一行讨论一下\n切回原生模式"),
            None
        );
    }

    #[test]
    fn find_bot_by_selector_supports_multi_word_case_insensitive_and_unique_partial() {
        let bots = vec![
            OrcaBotSummary {
                id: "bot_master".into(),
                name: "Master".into(),
                agent: Some("claude".into()),
                model: None,
                paused: false,
                lark_apps: vec![],
            },
            OrcaBotSummary {
                id: "bot_codex".into(),
                name: "Engineer Codex".into(),
                agent: Some("codex".into()),
                model: None,
                paused: false,
                lark_apps: vec![],
            },
            OrcaBotSummary {
                id: "bot_agy".into(),
                name: "Engineer AGY".into(),
                agent: Some("agy".into()),
                model: None,
                paused: false,
                lark_apps: vec![],
            },
        ];
        assert_eq!(find_bot_by_selector(&bots, "master").unwrap().id, "bot_master");
        assert_eq!(
            find_bot_by_selector(&bots, "engineer codex").unwrap().id,
            "bot_codex"
        );
        assert_eq!(
            find_bot_by_selector(&bots, "Engineer  Codex").unwrap().id,
            "bot_codex"
        );
        assert_eq!(find_bot_by_selector(&bots, "agy").unwrap().id, "bot_agy");
        // Ambiguous partial match ("engineer" matches both Engineer Codex & Engineer AGY)
        assert!(find_bot_by_selector(&bots, "engineer").is_none());
    }

    #[cfg(target_os = "linux")]
    mod linux_inotify_tests {
        use super::*;

        #[tokio::test]
        async fn start_orca_watcher_ignores_inotify_reads_and_watches_only_toml_and_creds() {
            let dir = TempDir::new().unwrap();
            let config_path = dir.path().join("agent.toml");
            let persona_path = dir.path().join("agent.md");
            let creds_path = dir.path().join("creds.json");

            fs::write(&config_path, "[agent]\nid = \"orca-test\"\n").unwrap();
            fs::write(&persona_path, "persona v1").unwrap();
            fs::write(&creds_path, "{\"app_id\":\"a\",\"app_secret\":\"s\"}").unwrap();

            let (tx, mut rx) = mpsc::unbounded_channel::<()>();
            let watcher = start_orca_watcher(dir.path(), &creds_path, tx)
                .expect("start_orca_watcher failed");

            tokio::time::sleep(Duration::from_millis(50)).await;

            // 1. Repeated reads of agent.toml and creds.json produce no signal.
            for _ in 0..5 {
                let _ = fs::read_to_string(&config_path).unwrap();
                let _ = fs::read_to_string(&creds_path).unwrap();
            }
            assert!(
                tokio::time::timeout(Duration::from_millis(400), rx.recv())
                    .await
                    .is_err(),
                "expected reads not to trigger start_orca_watcher"
            );

            // 2. In-place write to creds.json triggers a signal; draining and reading triggers no loop.
            fs::write(&creds_path, "{\"app_id\":\"b\",\"app_secret\":\"s\"}").unwrap();
            assert!(
                tokio::time::timeout(Duration::from_secs(3), rx.recv())
                    .await
                    .expect("timed out waiting for creds.json write")
                    .is_some()
            );
            tokio::time::sleep(Duration::from_millis(80)).await;
            while rx.try_recv().is_ok() {}
            let _ = fs::read_to_string(&creds_path).unwrap();
            let _ = fs::read_to_string(&config_path).unwrap();
            assert!(
                tokio::time::timeout(Duration::from_millis(400), rx.recv())
                    .await
                    .is_err(),
                "expected post-reload reads not to re-trigger start_orca_watcher"
            );

            // 3. Atomic temp-file rename over agent.toml triggers a signal; draining and reading triggers no loop.
            let tmp_config = dir.path().join(".agent.toml.tmp");
            fs::write(&tmp_config, "[agent]\nid = \"orca-test-v2\"\n").unwrap();
            fs::rename(tmp_config, &config_path).unwrap();
            assert!(
                tokio::time::timeout(Duration::from_secs(3), rx.recv())
                    .await
                    .expect("timed out waiting for agent.toml atomic rename")
                    .is_some()
            );
            tokio::time::sleep(Duration::from_millis(80)).await;
            while rx.try_recv().is_ok() {}
            let _ = fs::read_to_string(&config_path).unwrap();
            assert!(
                tokio::time::timeout(Duration::from_millis(400), rx.recv())
                    .await
                    .is_err(),
                "expected post-rename read not to re-trigger start_orca_watcher"
            );

            // 4. Write to agent.md (not watched by start_orca_watcher) produces no signal.
            fs::write(&persona_path, "persona v2").unwrap();
            assert!(
                tokio::time::timeout(Duration::from_millis(300), rx.recv())
                    .await
                    .is_err(),
                "expected agent.md write not to trigger start_orca_watcher"
            );

            drop(watcher);
        }
    }
}
