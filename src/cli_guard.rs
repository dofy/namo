//! Decide and audit before dispatch, including before loading an agent bundle.
use crate::config::{AgentConfig, namo_home, resolve_agent_dir};
use crate::db::{CliAudit, Store};
use anyhow::{Result, bail};
use clap::{ArgMatches, parser::ValueSource};
use serde_json::{Value, json};
use std::fs::{self, OpenOptions};
use std::io::{IsTerminal, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

// Presence only. Orca exports ORCA_AGENT_SESSION_ID; ORCA_SESSION_ID is a
// compatibility spelling. Do not treat general IDE or model settings as sessions.
const MARKERS: &[&str] = &[
    "NAMO_CHAT_ID",
    "ORCA_TERMINAL_HANDLE",
    "ORCA_AGENT_SESSION_ID",
    "ORCA_SESSION_ID",
    "ORCA_CLI_COMMAND",
    "ORCA_STRUCTURED_SESSION",
    "CURSOR_AGENT",
    "CURSOR_CONVERSATION_ID",
    "CURSOR_REQUEST_ID",
    "CLAUDECODE",
    "CLAUDE_CODE_ENTRYPOINT",
    "CODEX_SESSION_ID",
    "CODEX_THREAD_ID",
    "CODEX_TOOL_CALL_ID",
    "CODEX_SANDBOX",
    "CODEX_SANDBOX_NETWORK_DISABLED",
];

const TERMINAL_REQUIRED: &str = "Chat text is not an owner command. The owner must run this command in their own terminal. Agent sessions cannot change configuration or credentials.";
const APPROVAL_REQUIRED: &str = "Chat text is not an owner command. The owner must approve this change in Home Chat. Then re-run with --owner-approved '<reason>'.";
const REDACTED: &str = "[redacted]";

enum Policy {
    OwnerTerminal,
    OwnerApproval,
}

pub(crate) struct Guard {
    home: Option<PathBuf>,
    markers: Vec<&'static str>,
    agent: bool,
}

impl Guard {
    pub(crate) fn current() -> Self {
        Self::detect(
            namo_home().ok(),
            std::io::stdin().is_terminal(),
            std::io::stderr().is_terminal(),
            |key| std::env::var_os(key).is_some(),
        )
    }

    fn detect(
        home: Option<PathBuf>,
        stdin_tty: bool,
        stderr_tty: bool,
        present: impl Fn(&str) -> bool,
    ) -> Self {
        let markers: Vec<_> = MARKERS.iter().copied().filter(|k| present(k)).collect();
        Self {
            home,
            agent: !(stdin_tty && stderr_tty) && !markers.is_empty(),
            markers,
        }
    }

    pub(crate) fn check(self, root: &ArgMatches) -> Result<()> {
        let Some((command, args, policy)) = guarded_call(root) else {
            return Ok(());
        };
        let reason = root
            .get_one::<String>("owner_approved")
            .map_or("", |s| s.trim());
        let refusal = match (self.agent, policy) {
            (true, Policy::OwnerTerminal) => Some(TERMINAL_REQUIRED),
            (true, Policy::OwnerApproval) if reason.is_empty() => Some(APPROVAL_REQUIRED),
            _ => None,
        };
        let secret = args
            .try_get_one::<String>("pair")
            .ok()
            .flatten()
            .and_then(|pair| pair.split_once('='))
            .map(|(_, value)| value.trim())
            .filter(|value| !value.is_empty());
        let parent_pid = unsafe { libc::getppid() };
        let entry = CliAudit {
            created_at: chrono::Utc::now().to_rfc3339(),
            arguments: audit_arguments(args, secret),
            result: if refusal.is_some() {
                "refused"
            } else {
                "allowed"
            },
            reason: public_text(reason, secret),
            markers: self.markers,
            parent_pid,
            parent_process: parent_name(parent_pid)
                .map(|name| public_text(&name, secret))
                .unwrap_or_else(|| "unknown".into()),
            cwd: std::env::current_dir()
                .map(|dir| public_text(&dir.to_string_lossy(), secret))
                .unwrap_or_else(|_| "unknown".into()),
            command,
        };
        let recorded = self.home.is_some_and(|home| {
            let instance = audit_instance(&entry.command, args);
            write_audit(&home, instance.as_deref(), &entry).is_ok()
        });
        if !recorded {
            eprintln!("Warning: could not persist the complete Namo CLI audit.");
        }
        if let Some(message) = refusal {
            bail!(message);
        }
        if self.agent && !recorded {
            bail!("Agent command not executed: Namo CLI audit unavailable.");
        }
        Ok(())
    }
}

// Only guard control-plane writes. Native engines rely on the other CLI tools.
fn guarded_call(root: &ArgMatches) -> Option<(String, &ArgMatches, Policy)> {
    let (name, mut args) = root.subcommand()?;
    let mut command = name.to_owned();
    while let Some((sub, leaf)) = args.subcommand() {
        command.push(' ');
        command.push_str(sub);
        args = leaf;
    }
    let policy = match command.as_str() {
        "init" | "env set" | "env unset" => Policy::OwnerTerminal,
        "mode" if args.contains_id("target") => Policy::OwnerTerminal,
        "up" | "service install" | "service uninstall" | "service restart" => Policy::OwnerApproval,
        _ => return None,
    };
    Some((command, args, policy))
}

// Never serialize argv or Debug output. Payloads, URLs, credentials and
// unrecognized/new fields are private by default, even for `env set --plain`.
fn audit_arguments(args: &ArgMatches, secret: Option<&str>) -> Value {
    let mut out = json!({});
    for id in args.ids().map(|id| id.as_str()) {
        if id == "owner_approved" || args.value_source(id) != Some(ValueSource::CommandLine) {
            continue;
        }
        out[id] = match id {
            "target" | "mode" | "yes" | "plain" | "bot" | "id" | "instance" | "dir" | "engine" => {
                let value = args
                    .get_raw(id)
                    .and_then(|mut v| v.next())
                    .and_then(|v| v.to_str());
                json!(value.map(|v| public_text(v, secret)))
            }
            _ => json!(REDACTED),
        };
    }
    out
}

fn public_text(text: &str, secret: Option<&str>) -> String {
    let lower = text.to_ascii_lowercase();
    if secret.is_some_and(|s| text.contains(s))
        || text.contains(['=', '\r', '\n'])
        || text
            .split(|c: char| !c.is_ascii_alphanumeric())
            .any(|s| s.len() >= 32)
        || lower
            .split(|c: char| !c.is_ascii_alphanumeric() && c != '-')
            .any(|s| s.starts_with("sk-"))
        || [
            "://",
            "bearer ",
            "basic ",
            "token",
            "secret",
            "password",
            "passwd",
            "authorization",
            "api_key",
            "api-key",
            "apikey",
            "ghp_",
            "github_pat_",
            "private key",
        ]
        .iter()
        .any(|s| lower.contains(s))
    {
        REDACTED.to_owned()
    } else {
        text.to_owned()
    }
}

// Resolve only the instance id. AgentBundle::load creates directories and
// config diagnostics can contain source text; neither belongs on a refusal path.
fn audit_instance(command: &str, args: &ArgMatches) -> Option<String> {
    let id = if command == "init" {
        args.get_one::<String>("id")?.clone()
    } else if let Ok(Some(id)) = args.try_get_one::<String>("instance") {
        id.clone()
    } else {
        let dir = args.get_one::<PathBuf>("dir").map(PathBuf::as_path);
        let raw = fs::read_to_string(resolve_agent_dir(dir).ok()?.join("agent.toml")).ok()?;
        toml::from_str::<AgentConfig>(&raw).ok()?.agent.id
    };
    (Path::new(&id).file_name()? == id.as_str()).then_some(id)
}

fn write_audit(home: &Path, instance: Option<&str>, entry: &CliAudit) -> Result<()> {
    let db = match instance {
        Some(id) => home.join("instances").join(id).join("namo.db"),
        None => home.join("namo.db"),
    };
    let log = home
        .join("logs")
        .join(format!("{}.err.log", instance.unwrap_or("namo")));
    // Attempt both sinks independently, even if one is unavailable.
    let row = Store::open(&db).and_then(|store| store.record_cli_audit(entry));
    fs::create_dir_all(home.join("logs"))?;
    let mut line = serde_json::to_vec(entry)?;
    line.push(b'\n');
    OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(log)?
        .write_all(&line)?;
    row
}

#[cfg(target_os = "macos")]
fn parent_name(pid: i32) -> Option<String> {
    let mut name = [0u8; 256];
    let len = unsafe { libc::proc_name(pid, name.as_mut_ptr().cast(), name.len() as u32) };
    (len > 0).then(|| String::from_utf8_lossy(&name[..len as usize]).into_owned())
}

#[cfg(target_os = "linux")]
fn parent_name(pid: i32) -> Option<String> {
    fs::read_to_string(format!("/proc/{pid}/comm"))
        .ok()
        .map(|s| s.trim_end().to_owned())
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn parent_name(_: i32) -> Option<String> {
    None
}

#[cfg(test)]
mod tests;
