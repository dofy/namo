use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentConfig {
    pub agent: AgentSection,
    #[serde(default)]
    pub access: AccessSection,
    #[serde(default)]
    pub feishu: Option<FeishuSection>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentSection {
    pub id: String,
    #[serde(default = "default_display_name")]
    pub display_name: String,
    #[serde(default = "default_persona")]
    pub persona: String,
    #[serde(default = "default_engine")]
    pub engine: String,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub workdir: Option<String>,
    #[serde(default = "default_true")]
    pub warm_session: bool,
    #[serde(default)]
    pub extra_args: Vec<String>,
    #[serde(default = "default_concurrency")]
    pub concurrency: usize,
    #[serde(default = "default_memory_dir")]
    pub memory_dir: String,
    #[serde(default = "default_turn_timeout_secs")]
    pub turn_timeout_secs: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AccessSection {
    #[serde(default)]
    pub allow_users: Vec<String>,
    #[serde(default)]
    pub allow_chats: Vec<String>,
    #[serde(default)]
    pub allow_all: bool,
    #[serde(default = "default_true")]
    pub require_mention_in_group: bool,
    #[serde(default = "default_true")]
    pub quarantine_unknown: bool,
}

impl Default for AccessSection {
    fn default() -> Self {
        Self {
            allow_users: Vec::new(),
            allow_chats: Vec::new(),
            allow_all: false,
            require_mention_in_group: true,
            quarantine_unknown: true,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FeishuSection {
    pub credentials: String,
    #[serde(default = "default_feishu_domain")]
    pub domain: String,
    #[serde(default = "default_coalesce_ms")]
    pub coalesce_ms: u64,
    #[serde(default = "default_true")]
    pub download_attachments: bool,
    #[serde(default)]
    pub card: CardConfig,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CardConfig {
    /// "streaming" (CardKit 2.0) | "patch" (IM interactive patch) | "plain" (markdown post)
    #[serde(default = "default_card_mode")]
    pub mode: String,
    /// "auto" (adaptive Light/Dark) | "light" | "dark"
    #[serde(default = "default_card_theme")]
    pub theme: String,
    /// Semantic accent: blue, indigo, purple, violet, turquoise, green, orange, yellow, red, carmine, grey, wathet
    #[serde(default = "default_card_accent")]
    pub accent: String,
    /// "banner" | "compact" | "minimal" | "none"
    #[serde(default = "default_header_style")]
    pub header_style: String,
    /// "auto" (adapts to content) | "default" (<=600px) | "compact" (400px) | "fill"
    #[serde(default = "default_width_mode")]
    pub width_mode: String,
    #[serde(default)]
    pub header_template_working: Option<String>,
    #[serde(default)]
    pub header_template_done: Option<String>,
    #[serde(default)]
    pub header_template_error: Option<String>,
    #[serde(default = "default_true")]
    pub show_thinking: bool,
    #[serde(default = "default_true")]
    pub show_tool_steps: bool,
    #[serde(default = "default_true")]
    pub collapse_steps: bool,
    #[serde(default = "default_max_steps_preview")]
    pub max_steps_preview: usize,
    #[serde(default = "default_true")]
    pub show_stats: bool,
    #[serde(default = "default_true")]
    pub show_engine_badge: bool,
    #[serde(default = "default_streaming_interval_ms")]
    pub streaming_interval_ms: u64,
    #[serde(default)]
    pub colors: Option<CardColorsConfig>,
    #[serde(default)]
    pub avatar_working: Option<String>,
    #[serde(default)]
    pub avatar_done: Option<String>,
    #[serde(default)]
    pub avatar_stopped: Option<String>,
    #[serde(default)]
    pub avatar_error: Option<String>,
    /// Base avatar display size in px (default 56; clamped to 24..=200)
    #[serde(default = "default_avatar_size")]
    pub avatar_size: u32,
    /// Optional explicit avatar width in px (overrides `avatar_size` width for wide images)
    #[serde(default)]
    pub avatar_width: Option<u32>,
    /// Optional explicit avatar height in px (forces fixed `WxH` `crop_center` box when set)
    #[serde(default)]
    pub avatar_height: Option<u32>,
    /// Avatar scaling mode in compact header: "fit" (default: proportional `fit_horizontal`, no cropping) | "crop" (fixed `crop_center`)
    #[serde(default = "default_avatar_scale")]
    pub avatar_scale: String,
    /// Avatar placement in compact header: "left" (default) | "right"
    #[serde(default = "default_avatar_position")]
    pub avatar_position: String,
    #[serde(default)]
    pub scene_working: Option<String>,
    #[serde(default)]
    pub scene_done: Option<String>,
    #[serde(default)]
    pub scene_idle: Option<String>,
    #[serde(default)]
    pub footer_note: Option<String>,
}

impl Default for CardConfig {
    fn default() -> Self {
        Self {
            mode: default_card_mode(),
            theme: default_card_theme(),
            accent: default_card_accent(),
            header_style: default_header_style(),
            width_mode: default_width_mode(),
            header_template_working: None,
            header_template_done: None,
            header_template_error: None,
            show_thinking: true,
            show_tool_steps: true,
            collapse_steps: true,
            max_steps_preview: default_max_steps_preview(),
            show_stats: true,
            show_engine_badge: true,
            streaming_interval_ms: default_streaming_interval_ms(),
            colors: None,
            avatar_working: None,
            avatar_done: None,
            avatar_stopped: None,
            avatar_error: None,
            avatar_size: default_avatar_size(),
            avatar_width: None,
            avatar_height: None,
            avatar_scale: default_avatar_scale(),
            avatar_position: default_avatar_position(),
            scene_working: None,
            scene_done: None,
            scene_idle: None,
            footer_note: None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct CardColorsConfig {
    pub accent_light: Option<String>,
    pub accent_dark: Option<String>,
    pub accent_bg_light: Option<String>,
    pub accent_bg_dark: Option<String>,
    pub surface_light: Option<String>,
    pub surface_dark: Option<String>,
    pub muted_light: Option<String>,
    pub muted_dark: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FeishuCredentials {
    pub app_id: String,
    pub app_secret: String,
    #[serde(default)]
    pub verification_token: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct ProvidersFile {
    #[serde(default)]
    pub providers: HashMap<String, ProviderSpec>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct ProviderSpec {
    #[serde(default)]
    pub extends: Option<String>,
    /// "stream-json" | "codex" | "pty" | "acp" | "oneshot" | "http"
    #[serde(default)]
    pub protocol: Option<String>,
    #[serde(default)]
    pub command: Option<String>,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub extra_args: Vec<String>,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub url: Option<String>,
    #[serde(default)]
    pub api_key_env: Option<String>,
    /// HTTP only. Set to false to omit stream_options while keeping streaming enabled.
    #[serde(default)]
    pub stream_options: Option<bool>,
    #[serde(default)]
    pub env: HashMap<String, String>,
}

#[derive(Debug, Clone)]
pub struct AgentBundle {
    pub dir: PathBuf,
    pub config: AgentConfig,
    pub persona_text: String,
    pub db_path: PathBuf,
    pub ipc_socket: PathBuf,
    pub attachments_dir: PathBuf,
    pub memory_dir: PathBuf,
}

impl AgentBundle {
    pub fn load(dir: &Path) -> Result<Self> {
        let dir = dir
            .canonicalize()
            .with_context(|| format!("agent directory does not exist: {}", dir.display()))?;
        let config_path = dir.join("agent.toml");
        let raw = fs::read_to_string(&config_path)
            .with_context(|| format!("failed to read {}", config_path.display()))?;
        let config: AgentConfig = toml::from_str(&raw)
            .with_context(|| format!("invalid TOML in {}", config_path.display()))?;

        let persona_path = dir.join(&config.agent.persona);
        let persona_text = if persona_path.exists() {
            fs::read_to_string(&persona_path)
                .with_context(|| format!("failed to read persona {}", persona_path.display()))?
        } else {
            String::new()
        };

        let state_dir = namo_home()?.join("instances").join(&config.agent.id);
        let db_path = state_dir.join("namo.db");
        let ipc_socket = state_dir.join("daemon.sock");
        let attachments_dir = state_dir.join("attachments");
        let memory_dir = dir.join(&config.agent.memory_dir);

        fs::create_dir_all(&state_dir)?;
        fs::create_dir_all(&attachments_dir)?;

        Ok(Self {
            dir,
            config,
            persona_text,
            db_path,
            ipc_socket,
            attachments_dir,
            memory_dir,
        })
    }

    pub fn effective_workdir(&self) -> PathBuf {
        self.config
            .agent
            .workdir
            .as_deref()
            .map(expand_tilde)
            .unwrap_or_else(|| self.dir.clone())
    }

    pub fn load_feishu_creds(&self, override_path: Option<&Path>) -> Result<FeishuCredentials> {
        let path = if let Some(p) = override_path {
            p.to_path_buf()
        } else {
            let feishu = self
                .config
                .feishu
                .as_ref()
                .context("missing [feishu] section in agent.toml")?;
            expand_tilde(&feishu.credentials)
        };
        let raw = fs::read_to_string(&path)
            .with_context(|| format!("failed to read Feishu credentials at {}", path.display()))?;
        let creds: FeishuCredentials = serde_json::from_str(&raw)
            .with_context(|| format!("invalid JSON in Feishu credentials {}", path.display()))?;
        if creds.app_id.trim().is_empty() || creds.app_secret.trim().is_empty() {
            bail!("Feishu credentials must have non-empty app_id and app_secret");
        }
        Ok(creds)
    }

    pub fn feishu_api_host(&self) -> &'static str {
        match self
            .config
            .feishu
            .as_ref()
            .map(|f| f.domain.as_str())
            .unwrap_or("feishu")
        {
            "lark" | "international" | "larksuite" => "https://open.larksuite.com",
            _ => "https://open.feishu.cn",
        }
    }
}

pub fn namo_home() -> Result<PathBuf> {
    if let Ok(custom) = std::env::var("NAMO_HOME")
        && !custom.trim().is_empty()
    {
        return Ok(expand_tilde(&custom));
    }
    let home = dirs::home_dir().context("cannot determine home directory")?;
    Ok(home.join(".namo"))
}

pub fn load_providers() -> Result<ProvidersFile> {
    let path = namo_home()?.join("providers.toml");
    if !path.exists() {
        return Ok(ProvidersFile::default());
    }
    let raw = fs::read_to_string(&path)
        .with_context(|| format!("failed to read {}", path.display()))?;
    let parsed: ProvidersFile = toml::from_str(&raw)
        .with_context(|| format!("invalid TOML in {}", path.display()))?;
    Ok(parsed)
}

pub fn resolve_agent_dir(explicit: Option<&Path>) -> Result<PathBuf> {
    if let Some(p) = explicit {
        return Ok(expand_tilde(&p.to_string_lossy()));
    }
    if let Ok(env_dir) = std::env::var("NAMO_AGENT_DIR")
        && !env_dir.trim().is_empty()
    {
        return Ok(expand_tilde(&env_dir));
    }
    let cwd = std::env::current_dir()?;
    if cwd.join("agent.toml").exists() {
        return Ok(cwd);
    }
    let home = dirs::home_dir().context("cannot determine home directory")?;
    let agents_root = home.join("namo-agents");
    if agents_root.is_dir() {
        let mut found = Vec::new();
        for entry in fs::read_dir(&agents_root)? {
            let entry = entry?;
            if entry.path().join("agent.toml").exists() {
                found.push(entry.path());
            }
        }
        if found.len() == 1 {
            return Ok(found.remove(0));
        }
        if found.len() > 1 {
            bail!(
                "multiple agents found in {}; specify --dir <path>",
                agents_root.display()
            );
        }
    }
    bail!(
        "no agent.toml found in current directory or ~/namo-agents/; run `namo init <dir>` or pass --dir <path>"
    )
}

pub fn expand_tilde(input: &str) -> PathBuf {
    if let Some(rest) = input.strip_prefix("~/")
        && let Some(home) = dirs::home_dir()
    {
        return home.join(rest);
    }
    if input == "~"
        && let Some(home) = dirs::home_dir()
    {
        return home;
    }
    PathBuf::from(input)
}

fn default_display_name() -> String {
    "Namo".to_string()
}
fn default_persona() -> String {
    "agent.md".to_string()
}
fn default_engine() -> String {
    "agy".to_string()
}
fn default_true() -> bool {
    true
}
fn default_concurrency() -> usize {
    4
}
fn default_memory_dir() -> String {
    "memory".to_string()
}
fn default_turn_timeout_secs() -> u64 {
    600
}
fn default_feishu_domain() -> String {
    "feishu".to_string()
}
fn default_coalesce_ms() -> u64 {
    1200
}
fn default_card_mode() -> String {
    "streaming".to_string()
}
fn default_card_theme() -> String {
    "auto".to_string()
}
fn default_card_accent() -> String {
    "blue".to_string()
}
fn default_header_style() -> String {
    "compact".to_string()
}
fn default_width_mode() -> String {
    "default".to_string()
}
fn default_max_steps_preview() -> usize {
    8
}
fn default_streaming_interval_ms() -> u64 {
    350
}
fn default_avatar_size() -> u32 {
    56
}
fn default_avatar_scale() -> String {
    "fit".to_string()
}
fn default_avatar_position() -> String {
    "left".to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_adaptive_card_config_defaults() {
        let toml_str = r#"
[agent]
id = "demo"
engine = "agy"

[feishu]
credentials = "~/.namo/creds.json"
"#;
        let cfg: AgentConfig = toml::from_str(toml_str).unwrap();
        let card = cfg.feishu.unwrap().card;
        assert_eq!(card.mode, "streaming");
        assert_eq!(card.theme, "auto");
        assert_eq!(card.header_style, "compact");
        assert_eq!(card.width_mode, "default");
        assert!(card.show_tool_steps);
        assert!(card.collapse_steps);
    }

    #[test]
    fn parses_custom_card_colors() {
        let toml_str = r#"
[agent]
id = "mimi"
display_name = "🍯 MiMi"
engine = "claude"

[feishu]
credentials = "~/.namo/creds.json"

[feishu.card]
theme = "auto"
accent = "orange"
header_style = "banner"

[feishu.card.colors]
accent_light = "rgba(234,118,12,1)"
accent_dark = "rgba(255,168,52,1)"
"#;
        let cfg: AgentConfig = toml::from_str(toml_str).unwrap();
        let card = cfg.feishu.unwrap().card;
        assert_eq!(card.accent, "orange");
        assert_eq!(card.header_style, "banner");
        let colors = card.colors.unwrap();
        assert_eq!(colors.accent_light.as_deref(), Some("rgba(234,118,12,1)"));
        assert_eq!(colors.accent_dark.as_deref(), Some("rgba(255,168,52,1)"));
    }
}
