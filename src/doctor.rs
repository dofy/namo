use anyhow::Result;
use serde::Serialize;
use std::path::Path;

use crate::config::{AgentBundle, OrcaSection, ProvidersFile, load_providers, resolve_agent_dir};
use crate::daemon::{IpcRequest, send_ipc};
use crate::db::Store;
use crate::engine::{self, EngineProtocol};
use crate::feishu::api::FeishuApi;
use crate::orca::{OrcaDoctorProbe, probe_orca_status, resolve_orca_binary};
use crate::secrets::EnvStore;

#[derive(Debug, Serialize)]
pub struct DoctorReport {
    pub version: String,
    pub engines: Vec<EngineProbe>,
    pub tools: Vec<EngineProbe>,
    pub agent: Option<AgentProbe>,
}

#[derive(Debug, Serialize)]
pub struct EngineProbe {
    pub name: String,
    pub ok: bool,
    pub path: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct AgentProbe {
    pub id: String,
    pub dir: String,
    pub mode: String,
    pub engine: String,
    pub card_mode: String,
    pub card_theme: String,
    pub daemon_running: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub daemon_detail: Option<String>,
    pub feishu_ok: Option<bool>,
    pub feishu_bot_name: Option<String>,
    pub env_vars: usize,
    pub pending_waits: usize,
    pub crons: usize,
    pub quarantined: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub orca: Option<OrcaDoctorProbe>,
}

pub fn probe_engines() -> Vec<EngineProbe> {
    let providers = load_providers().unwrap_or_default();
    probe_engines_with_providers(&providers)
}

fn probe_engines_with_providers(providers: &ProvidersFile) -> Vec<EngineProbe> {
    let mut engine_names = vec!["agy", "claude", "codex", "opencode", "gemini"]
        .into_iter()
        .map(String::from)
        .collect::<Vec<_>>();
    for k in providers.providers.keys() {
        if !engine_names.contains(k) {
            engine_names.push(k.clone());
        }
    }

    engine_names
        .into_iter()
        .map(|name| probe_single_engine(&name, providers))
        .collect()
}

fn probe_single_engine(name: &str, providers: &ProvidersFile) -> EngineProbe {
    let mut probe = EngineProbe {
        name: name.to_string(),
        ok: false,
        path: None,
    };
    let Ok(resolved) = engine::resolve_engine(name, providers) else {
        probe.path = Some("invalid provider configuration".into());
        return probe;
    };
    if resolved.protocol == EngineProtocol::Http {
        // Check configuration only. Never print credentials, paths or query strings.
        let endpoint = resolved
            .url
            .as_deref()
            .and_then(|u| url::Url::parse(u).ok());
        if let Some(url) = endpoint.filter(|u| matches!(u.scheme(), "http" | "https")) {
            probe.ok = true;
            probe.path = Some(format!(
                "{} (configured)",
                url.origin().ascii_serialization()
            ));
        } else {
            probe.path = Some("missing or invalid HTTP URL".into());
        }
    } else if let Ok(path) = which::which(&resolved.command) {
        probe.ok = true;
        probe.path = Some(path.display().to_string());
    }
    probe
}

async fn daemon_detail(bundle: &AgentBundle) -> Option<String> {
    tokio::time::timeout(
        crate::orca::PROBE_TIMEOUT,
        send_ipc(&bundle.ipc_socket, &IpcRequest::Ping),
    )
    .await
    .ok()?
    .ok()
    .filter(|r| r.ok)
    .map(|r| r.message)
}

pub async fn daemon_status(bundle: &AgentBundle) -> String {
    let detail = daemon_detail(bundle).await;
    let state = if detail.is_some() { "running" } else { "unreachable" };
    let mut text = format!("mode: {}\ndaemon: {state}", bundle.config.agent.mode);
    if let Some(detail) = detail.filter(|s| s != "pong") {
        text.push('\n');
        text.push_str(&detail);
    }
    text
}

pub async fn run_doctor(dir: Option<&Path>, as_json: bool) -> Result<()> {
    let engines = probe_engines();

    let mut tools: Vec<EngineProbe> = ["git", "gh", "linear", "lark-cli"]
        .into_iter()
        .map(|t| match which::which(t) {
            Ok(p) => EngineProbe {
                name: t.to_string(),
                ok: true,
                path: Some(p.display().to_string()),
            },
            Err(_) => EngineProbe {
                name: t.to_string(),
                ok: false,
                path: None,
            },
        })
        .collect();
    let orca_bin = resolve_orca_binary(&OrcaSection::default());
    tools.push(EngineProbe {
        name: "orca".to_string(),
        ok: orca_bin.is_some(),
        path: orca_bin.map(|p| p.display().to_string()),
    });

    let agent = if let Ok(agent_dir) = resolve_agent_dir(dir)
        && let Ok(bundle) = AgentBundle::load(&agent_dir)
    {
        let detail = daemon_detail(&bundle).await;

        let (feishu_ok, feishu_bot_name) = if let Ok(creds) = bundle.load_feishu_creds(None) {
            let api = FeishuApi::new(bundle.feishu_api_host(), creds);
            match api.get_bot_info().await {
                Ok(info) => (
                    Some(true),
                    info.pointer("/bot/app_name")
                        .and_then(|x| x.as_str())
                        .map(String::from),
                ),
                Err(_) => (Some(false), None),
            }
        } else {
            (None, None)
        };

        let env_vars = EnvStore::open(&bundle.config.agent.id)
            .and_then(|s| s.load_file())
            .map(|f| f.entries.len())
            .unwrap_or(0);
        let (pending_waits, crons, quarantined) = Store::open(&bundle.db_path)
            .map(|st| {
                (
                    st.list_waits(true).map(|v| v.len()).unwrap_or(0),
                    st.list_crons().map(|v| v.len()).unwrap_or(0),
                    st.list_quarantine(false).map(|v| v.len()).unwrap_or(0),
                )
            })
            .unwrap_or((0, 0, 0));

        let (card_mode, card_theme) = bundle
            .config
            .feishu
            .as_ref()
            .map(|f| (f.card.mode.clone(), f.card.theme.clone()))
            .unwrap_or_else(|| ("none".into(), "auto".into()));

        let orca = if bundle.uses_orca() {
            Some(probe_orca_status(&bundle).await)
        } else {
            None
        };

        Some(AgentProbe {
            id: bundle.config.agent.id,
            dir: bundle.dir.display().to_string(),
            mode: bundle.config.agent.mode.as_str().to_string(),
            engine: bundle.config.agent.engine,
            card_mode,
            card_theme,
            daemon_running: detail.is_some(),
            daemon_detail: detail.filter(|s| s != "pong"),
            feishu_ok,
            feishu_bot_name,
            env_vars,
            pending_waits,
            crons,
            quarantined,
            orca,
        })
    } else {
        None
    };

    let report = DoctorReport {
        version: format!("namo {}", env!("CARGO_PKG_VERSION")),
        engines,
        tools,
        agent,
    };

    if as_json {
        println!("{}", serde_json::to_string_pretty(&report)?);
        return Ok(());
    }

    println!("{}", report.version);
    println!("engines:");
    for e in &report.engines {
        let tag = if e.ok { "[ok]" } else { "[--]" };
        println!(
            "  {tag} {:<10} {}",
            e.name,
            e.path.as_deref().unwrap_or("not in PATH")
        );
    }
    println!("tools:");
    for t in &report.tools {
        let tag = if t.ok { "[ok]" } else { "[--]" };
        println!(
            "  {tag} {:<10} {}",
            t.name,
            t.path.as_deref().unwrap_or("not in PATH")
        );
    }
    if let Some(a) = &report.agent {
        println!("agent:");
        println!("  id:        {} ({})", a.id, a.dir);
        println!("  mode:      {}", a.mode);
        if a.mode == "native" {
            println!("  engine:    {}", a.engine);
        }
        if a.mode != "orca" {
            println!("  card:      mode={} theme={}", a.card_mode, a.card_theme);
        }
        println!(
            "  daemon:    {}",
            if a.daemon_running { "running" } else { "stopped" }
        );
        if let Some(detail) = &a.daemon_detail {
            println!("  {detail}");
        }
        if let Some(ok) = a.feishu_ok {
            println!(
                "  feishu:    {}{}",
                if ok { "connected" } else { "auth-error" },
                a.feishu_bot_name
                    .as_deref()
                    .map(|n| format!(" ({n})"))
                    .unwrap_or_default()
            );
        }
        if let Some(o) = &a.orca {
            println!(
                "  orca:      binary={} runtime={}{}",
                if o.binary_ok { "ok" } else { "missing" },
                if o.runtime_reachable {
                    "reachable"
                } else {
                    "not-running"
                },
                o.runtime_pid
                    .map(|pid| format!(" (pid={pid})"))
                    .unwrap_or_default()
            );
            if let Some(ws) = &o.lark_ws_state {
                println!(
                    "  orca-lark: ws={} bot={} group_msg={}{}",
                    ws,
                    o.lark_bot_id.as_deref().unwrap_or("-"),
                    o.lark_group_msg_status.as_deref().unwrap_or("unknown"),
                    if o.lark_pairing_needed {
                        " [pairing-needed]"
                    } else {
                        ""
                    }
                );
            }
            if let Some(err) = &o.error {
                println!("  orca-err:  {err}");
            }
        }
        if a.mode != "orca" {
            println!(
                "  state:     env={} waits={} crons={} quarantined={}",
                a.env_vars, a.pending_waits, a.crons, a.quarantined
            );
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn probes_resolved_http_providers_without_exposing_private_url_parts() {
        let providers: ProvidersFile = toml::from_str(
            r#"
[providers.gateway]
protocol = "http"
url = "https://example.org/private/v1/chat/completions?trace=1"
model = "test-model"

[providers.alias]
extends = "gateway"

[providers.invalid]
protocol = "http"
url = "file:///tmp/invalid"
"#,
        )
        .unwrap();

        let probes = probe_engines_with_providers(&providers);
        let alias = probes.iter().find(|p| p.name == "alias").unwrap();
        assert!(alias.ok);
        assert_eq!(
            alias.path.as_deref(),
            Some("https://example.org (configured)")
        );
        assert!(!probes.iter().find(|p| p.name == "invalid").unwrap().ok);
    }
}
