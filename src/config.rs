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
    /// Admin Console config-review card callbacks (see `feishu::config_review`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub config_review: Option<ConfigReviewConfig>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConfigReviewConfig {
    /// Env file with `CONFIG_REVIEW_FEISHU_{STAGING,PRODUCTION}_{ORIGIN,CALLBACK_SECRET}`.
    /// Read on every click; never passed to engines.
    pub env_file: String,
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
    /// Base avatar display size in px (default 56; clamped to 24–200)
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

    pub fn feishu_creds_path(&self, override_path: Option<&Path>) -> Result<PathBuf> {
        if let Some(p) = override_path {
            Ok(p.to_path_buf())
        } else {
            let feishu = self
                .config
                .feishu
                .as_ref()
                .context("missing [feishu] section in agent.toml")?;
            Ok(expand_tilde(&feishu.credentials))
        }
    }

    pub fn load_feishu_creds(&self, override_path: Option<&Path>) -> Result<FeishuCredentials> {
        let path = self.feishu_creds_path(override_path)?;
        let raw = fs::read_to_string(&path)
            .with_context(|| format!("failed to read Feishu credentials at {}", path.display()))?;
        let creds: FeishuCredentials = serde_json::from_str(&raw)
            .with_context(|| format!("invalid JSON in Feishu credentials {}", path.display()))?;
        if creds.app_id.trim().is_empty() || creds.app_secret.trim().is_empty() {
            bail!("Feishu credentials must have non-empty app_id and app_secret");
        }
        Ok(creds)
    }

    pub fn feishu_region(&self) -> &'static str {
        match self
            .config
            .feishu
            .as_ref()
            .map(|f| f.domain.as_str())
            .unwrap_or("feishu")
        {
            "lark" | "international" | "larksuite" => "lark",
            _ => "feishu",
        }
    }

    pub fn feishu_api_host(&self) -> &'static str {
        match self.feishu_region() {
            "lark" => "https://open.larksuite.com",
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

/// Linux inotify reports reads (open/access/close-nowrite) as events;
/// reloading reads agent.toml/agent.md, so counting them loops forever.
pub(crate) fn should_trigger_reload(
    ev: &notify::Event,
    watched_names: &[&std::ffi::OsStr],
) -> bool {
    if matches!(ev.kind, notify::EventKind::Access(_)) {
        return false;
    }
    ev.paths
        .iter()
        .any(|p| p.file_name().is_some_and(|name| watched_names.contains(&name)))
}

pub(crate) fn is_agent_bundle_reload_event(ev: &notify::Event) -> bool {
    should_trigger_reload(
        ev,
        &[
            std::ffi::OsStr::new("agent.toml"),
            std::ffi::OsStr::new("agent.md"),
        ],
    )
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

    fn make_event(kind: notify::EventKind, paths: Vec<PathBuf>) -> notify::Event {
        notify::Event {
            kind,
            paths,
            attrs: notify::event::EventAttributes::new(),
        }
    }

    #[test]
    fn reload_filters_reject_all_access_event_variants() {
        use notify::EventKind;
        use notify::event::{AccessKind, AccessMode};

        let access_kinds = [
            AccessKind::Any,
            AccessKind::Read,
            AccessKind::Open(AccessMode::Any),
            AccessKind::Open(AccessMode::Read),
            AccessKind::Open(AccessMode::Write),
            AccessKind::Open(AccessMode::Execute),
            AccessKind::Open(AccessMode::Other),
            AccessKind::Close(AccessMode::Any),
            AccessKind::Close(AccessMode::Read),
            AccessKind::Close(AccessMode::Write),
            AccessKind::Close(AccessMode::Execute),
            AccessKind::Close(AccessMode::Other),
            AccessKind::Other,
        ];
        let files = ["agent.toml", "agent.md"];

        for kind in access_kinds {
            for file in files {
                let ev = make_event(EventKind::Access(kind), vec![PathBuf::from(file)]);
                assert!(
                    !is_agent_bundle_reload_event(&ev),
                    "bundle filter accepted {kind:?} for {file}"
                );
            }
        }
    }

    #[test]
    fn reload_filters_accept_writes_and_renames_only_for_watched_names() {
        use notify::EventKind;
        use notify::event::{CreateKind, DataChange, ModifyKind, RenameMode};

        let write_kinds = [
            EventKind::Modify(ModifyKind::Data(DataChange::Any)),
            EventKind::Modify(ModifyKind::Data(DataChange::Content)),
            EventKind::Modify(ModifyKind::Any),
            EventKind::Create(CreateKind::File),
            EventKind::Modify(ModifyKind::Name(RenameMode::To)),
            EventKind::Modify(ModifyKind::Name(RenameMode::Both)),
            EventKind::Modify(ModifyKind::Name(RenameMode::Any)),
        ];

        for kind in write_kinds {
            // Watched files
            for file in ["agent.toml", "agent.md"] {
                let ev = make_event(kind, vec![PathBuf::from("/tmp/agent").join(file)]);
                assert!(
                    is_agent_bundle_reload_event(&ev),
                    "bundle filter rejected {kind:?} for {file}"
                );
            }

            // Unrelated files
            for file in ["notes.txt", ".agent.toml.tmp"] {
                let ev = make_event(kind, vec![PathBuf::from("/tmp/agent").join(file)]);
                assert!(
                    !is_agent_bundle_reload_event(&ev),
                    "bundle filter accepted unrelated {file} for {kind:?}"
                );
            }

            // Empty paths and paths without file_name()
            assert!(!is_agent_bundle_reload_event(&make_event(kind, vec![])));
            for nameless in [PathBuf::from("/"), PathBuf::from("..")] {
                let ev = make_event(kind, vec![nameless]);
                assert!(!is_agent_bundle_reload_event(&ev));
            }
        }

        // Multi-path atomic rename from temp file to agent.toml
        let rename_ev = make_event(
            EventKind::Modify(ModifyKind::Name(RenameMode::Both)),
            vec![
                PathBuf::from("/tmp/agent/.agent.toml.tmp"),
                PathBuf::from("/tmp/agent/agent.toml"),
            ],
        );
        assert!(is_agent_bundle_reload_event(&rename_ev));
    }

    #[test]
    fn simulated_reload_loop_does_not_retrigger_on_self_reads() {
        use notify::EventKind;
        use notify::event::{AccessKind, AccessMode, CreateKind, DataChange, ModifyKind, RenameMode};

        let read_sequence = |name: &str| {
            let path = PathBuf::from("/tmp/agent").join(name);
            vec![
                make_event(
                    EventKind::Access(AccessKind::Open(AccessMode::Read)),
                    vec![path.clone()],
                ),
                make_event(EventKind::Access(AccessKind::Read), vec![path.clone()]),
                make_event(
                    EventKind::Access(AccessKind::Close(AccessMode::Read)),
                    vec![path],
                ),
            ]
        };

        let mut reloads = 0usize;
        let run_batch = |events: Vec<notify::Event>, reloads: &mut usize| {
            if events.iter().any(is_agent_bundle_reload_event) {
                *reloads += 1;
                // Simulate the reload reading agent.toml and agent.md back.
                let mut follow_up = read_sequence("agent.toml");
                follow_up.extend(read_sequence("agent.md"));
                assert!(
                    !follow_up.iter().any(is_agent_bundle_reload_event),
                    "self-reads after reload must not re-trigger reload"
                );
            }
        };

        // 1. Repeated reads produce 0 reloads.
        for _ in 0..3 {
            run_batch(read_sequence("agent.toml"), &mut reloads);
            run_batch(read_sequence("agent.md"), &mut reloads);
        }
        assert_eq!(reloads, 0);

        // 2. In-place write triggers reload #1 with 0 follow-up reloads.
        run_batch(
            vec![make_event(
                EventKind::Modify(ModifyKind::Data(DataChange::Content)),
                vec![PathBuf::from("/tmp/agent/agent.toml")],
            )],
            &mut reloads,
        );
        assert_eq!(reloads, 1);

        // 3. Atomic temp-file replace triggers reload #2 with 0 follow-up reloads.
        let tmp = PathBuf::from("/tmp/agent/.agent.md.tmp");
        let target = PathBuf::from("/tmp/agent/agent.md");
        run_batch(
            vec![
                make_event(EventKind::Create(CreateKind::File), vec![tmp.clone()]),
                make_event(
                    EventKind::Modify(ModifyKind::Data(DataChange::Any)),
                    vec![tmp.clone()],
                ),
                make_event(
                    EventKind::Modify(ModifyKind::Name(RenameMode::Both)),
                    vec![tmp, target],
                ),
            ],
            &mut reloads,
        );
        assert_eq!(reloads, 2);
    }

    #[cfg(target_os = "linux")]
    mod linux_inotify_tests {
        use super::*;
        use notify::{RecursiveMode, Watcher};
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::time::Duration;
        use tokio::sync::mpsc;

        struct InstanceDirGuard(PathBuf);

        impl Drop for InstanceDirGuard {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }

        #[tokio::test]
        async fn hot_reload_bundle_watcher_ignores_inotify_reads_and_reloads_on_writes() {
            let dir = tempfile::tempdir().unwrap();
            let agent_id = format!("hot-reload-test-{}", uuid::Uuid::new_v4());
            let _cleanup = namo_home()
                .ok()
                .map(|home| InstanceDirGuard(home.join("instances").join(&agent_id)));

            let toml_v1 = format!(
                "[agent]\nid = \"{agent_id}\"\ndisplay_name = \"v1\"\nengine = \"agy\"\n"
            );
            let toml_v2 = format!(
                "[agent]\nid = \"{agent_id}\"\ndisplay_name = \"v2\"\nengine = \"agy\"\n"
            );
            let config_path = dir.path().join("agent.toml");
            let persona_path = dir.path().join("agent.md");
            fs::write(&config_path, toml_v1).unwrap();
            fs::write(&persona_path, "persona v1").unwrap();

            let (tx, mut rx) = mpsc::unbounded_channel::<()>();
            let (done_tx, mut done_rx) = mpsc::unbounded_channel::<(String, String)>();
            let access_seen = Arc::new(AtomicUsize::new(0));
            let access_seen_cb = Arc::clone(&access_seen);

            let mut watcher =
                notify::recommended_watcher(move |res: notify::Result<notify::Event>| {
                    if let Ok(ev) = res {
                        if matches!(ev.kind, notify::EventKind::Access(_)) {
                            access_seen_cb.fetch_add(1, Ordering::SeqCst);
                        }
                        if is_agent_bundle_reload_event(&ev) {
                            let _ = tx.send(());
                        }
                    }
                })
                .unwrap();
            watcher
                .watch(dir.path(), RecursiveMode::NonRecursive)
                .unwrap();

            let reload_count = Arc::new(AtomicUsize::new(0));
            let reload_count_task = Arc::clone(&reload_count);
            let watch_dir = dir.path().to_path_buf();
            let reload_task = tokio::spawn(async move {
                while rx.recv().await.is_some() {
                    tokio::time::sleep(Duration::from_millis(80)).await;
                    while rx.try_recv().is_ok() {}
                    let loaded = AgentBundle::load(&watch_dir).unwrap();
                    reload_count_task.fetch_add(1, Ordering::SeqCst);
                    let _ = done_tx.send((loaded.config.agent.display_name, loaded.persona_text));
                }
            });

            tokio::time::sleep(Duration::from_millis(50)).await;

            // 1. Repeated reads emit inotify Access events but trigger 0 reloads.
            for _ in 0..5 {
                let _ = fs::read_to_string(&config_path).unwrap();
                let _ = fs::read_to_string(&persona_path).unwrap();
            }
            let _ = AgentBundle::load(dir.path()).unwrap();
            tokio::time::sleep(Duration::from_millis(400)).await;
            assert_eq!(reload_count.load(Ordering::SeqCst), 0);
            assert!(
                access_seen.load(Ordering::SeqCst) > 0,
                "expected Linux inotify to emit Access events on reads"
            );

            // 2. In-place write triggers reload #1; reload's own reads emit Access without looping.
            let access_before_write = access_seen.load(Ordering::SeqCst);
            fs::write(&config_path, toml_v2).unwrap();
            let (name, persona) = tokio::time::timeout(Duration::from_secs(3), done_rx.recv())
                .await
                .expect("timed out waiting for reload #1")
                .expect("reload task exited unexpectedly");
            assert_eq!(name, "v2");
            assert_eq!(persona, "persona v1");
            tokio::time::sleep(Duration::from_millis(500)).await;
            assert!(
                access_seen.load(Ordering::SeqCst) > access_before_write,
                "expected Access events during in-place write reload"
            );
            assert_eq!(reload_count.load(Ordering::SeqCst), 1);

            // 3. Atomic temp-file replace triggers reload #2 without a follow-up loop.
            let tmp_persona = dir.path().join(".agent.md.tmp");
            fs::write(&tmp_persona, "persona v2").unwrap();
            fs::rename(tmp_persona, &persona_path).unwrap();
            let (name, persona) = tokio::time::timeout(Duration::from_secs(3), done_rx.recv())
                .await
                .expect("timed out waiting for reload #2")
                .expect("reload task exited unexpectedly");
            assert_eq!(name, "v2");
            assert_eq!(persona, "persona v2");
            tokio::time::sleep(Duration::from_millis(500)).await;
            assert_eq!(reload_count.load(Ordering::SeqCst), 2);

            // 4. Unrelated file write is ignored.
            fs::write(dir.path().join("notes.txt"), "unrelated").unwrap();
            tokio::time::sleep(Duration::from_millis(300)).await;
            assert_eq!(reload_count.load(Ordering::SeqCst), 2);

            drop(watcher);
            reload_task.abort();
        }
    }
}
