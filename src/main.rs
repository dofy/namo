mod config;
mod daemon;
mod db;
mod doctor;
mod engine;
mod feishu;
mod memory;
mod secrets;
mod service;
mod spawn;
mod triggers;

use anyhow::{Context, Result, bail};
use chrono::{DateTime, Utc};
use clap::{Parser, Subcommand, ValueEnum};
use serde_json::json;
use std::io::{self, BufRead, Write};
use std::path::PathBuf;
use tokio::sync::mpsc;

use crate::config::{AgentBundle, expand_tilde, load_providers, resolve_agent_dir};
use crate::daemon::{IpcRequest, send_ipc};
use crate::db::Store;
use crate::engine::{StreamEvent, TurnRequest};
use crate::feishu::api::FeishuApi;
use crate::feishu::card::{CardPhase, CardRenderState, build_card_json};
use crate::memory::{lint_memory, load_memory_context, search_memory_files};
use crate::secrets::EnvStore;
use crate::triggers::{create_cron, create_wait, parse_human_duration};

#[derive(Parser)]
#[command(
    name = "namo",
    version,
    about = "Ultra-lean Rust local AI assistant runtime, open multi-engine harness & adaptive Feishu daemon"
)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Initialize a new declarative agent bundle (agent.toml + agent.md + memory/)
    Init {
        /// Target directory (e.g. ~/namo-agents/mimi)
        dir: PathBuf,
        /// Agent ID
        #[arg(long)]
        id: Option<String>,
        /// Display name on Feishu cards
        #[arg(long, default_value = "Namo")]
        name: String,
        /// Default engine (agy | claude | codex | opencode | gemini | custom)
        #[arg(long, default_value = "agy")]
        engine: String,
    },

    /// Run single-process daemon: Feishu WS + adaptive CardKit 2.0 + hot-reload + wait/cron poller
    Up {
        #[arg(long)]
        dir: Option<PathBuf>,
        #[arg(long)]
        feishu: Option<PathBuf>,
        #[arg(long = "allow-user")]
        allow_users: Vec<String>,
    },

    /// Interactive terminal chat or single-shot prompt using the configured agent bundle
    Chat {
        #[arg(long)]
        dir: Option<PathBuf>,
        #[arg(long)]
        engine: Option<String>,
        #[arg(long)]
        model: Option<String>,
        /// Optional single-shot prompt (omit for interactive REPL)
        prompt: Option<String>,
    },

    /// Open multi-engine single-shot runner (e.g. `namo run codex -- "review diff"`)
    Run {
        engine: String,
        #[arg(long)]
        model: Option<String>,
        #[arg(long)]
        dir: Option<PathBuf>,
        #[arg(long)]
        instance: Option<String>,
        #[arg(trailing_var_arg = true, required = true)]
        prompt: Vec<String>,
    },

    /// Inject an async prompt into the running `namo up` daemon
    Ask {
        prompt: String,
        #[arg(long)]
        chat: Option<String>,
        #[arg(long)]
        dir: Option<PathBuf>,
    },

    /// Push a lightweight 0-token notification straight to Feishu
    Send {
        text: String,
        #[arg(long)]
        chat: Option<String>,
        #[arg(long)]
        open_id: Option<String>,
        /// Send using the agent's adaptive CardKit 2.0 card layout instead of markdown post
        #[arg(long)]
        card: bool,
        #[arg(long)]
        dir: Option<PathBuf>,
    },

    /// Preview or test the agent's adaptive Light/Dark Feishu Card 2.0 JSON
    Card {
        #[command(subcommand)]
        action: CardCmd,
    },

    /// Manage encrypted/plain environment variables for an agent instance
    Env {
        #[command(subcommand)]
        action: EnvCmd,
    },

    /// Durable one-shot async triggers stored in SQLite
    Wait {
        #[command(subcommand)]
        action: WaitCmd,
    },

    /// Recurring 5-field cron routines stored in SQLite
    Cron {
        #[command(subcommand)]
        action: CronCmd,
    },

    /// Inspect or release quarantined Feishu messages from non-allowlisted senders
    Inbox {
        #[arg(long)]
        dir: Option<PathBuf>,
        #[arg(long)]
        release: Option<String>,
        #[arg(long)]
        all: bool,
    },

    /// Search local Markdown memory and recorded chat history
    Recall {
        query: Option<String>,
        #[arg(long)]
        dir: Option<PathBuf>,
        #[arg(long)]
        sender: Option<String>,
        #[arg(long)]
        since: Option<String>,
        #[arg(long, default_value_t = 20)]
        limit: usize,
    },

    /// Inspect and validate local Markdown memory files
    Memory {
        #[command(subcommand)]
        action: MemoryCmd,
    },

    /// Spawn a background coding agent session (optionally in an isolated Git worktree + PTY)
    Spawn {
        #[arg(long, default_value = "codex")]
        engine: String,
        #[arg(long)]
        worktree: bool,
        #[arg(long)]
        branch: Option<String>,
        #[arg(long)]
        repo: Option<PathBuf>,
        #[arg(long)]
        prompt: String,
    },

    /// List all spawned multi-agent sessions
    Ls {
        #[arg(long)]
        json: bool,
    },

    /// Attach to a spawned session's live output stream (Ctrl+C detaches)
    Attach { id: String },

    /// Inject an instruction into a running spawned session's PTY
    Steer { id: String, instruction: String },

    /// Show live Git diff of a spawned session's worktree
    Diff {
        id: String,
        #[arg(long)]
        file: Option<String>,
    },

    /// Push branch and open a GitHub PR from a spawned session's worktree
    Pr {
        id: String,
        #[arg(long)]
        title: Option<String>,
        #[arg(long)]
        draft: bool,
    },

    /// Stop and remove a spawned session (and optionally its Git worktree)
    Rm {
        id: String,
        #[arg(long)]
        worktree: bool,
    },

    /// Self-check engines, tools, credentials, DB, and daemon health
    Doctor {
        #[arg(long)]
        dir: Option<PathBuf>,
        #[arg(long)]
        json: bool,
    },

    /// Manage background OS service (macOS launchd / Linux systemd --user)
    Service {
        #[command(subcommand)]
        action: ServiceCmd,
    },

    /// Show version info
    Version,

    #[command(hide = true, name = "_spawn-worker")]
    SpawnWorker { id: String },
}

#[derive(Clone, Copy, Debug, ValueEnum)]
enum PreviewPhase {
    Working,
    Done,
    Error,
}

impl From<PreviewPhase> for CardPhase {
    fn from(value: PreviewPhase) -> Self {
        match value {
            PreviewPhase::Working => CardPhase::Working,
            PreviewPhase::Done => CardPhase::Done,
            PreviewPhase::Error => CardPhase::Error,
        }
    }
}

#[derive(Subcommand)]
enum CardCmd {
    /// Print adaptive Card 2.0 JSON (or send a live test card with --send)
    Preview {
        #[arg(long)]
        dir: Option<PathBuf>,
        /// Card state to preview
        #[arg(long, value_enum, default_value_t = PreviewPhase::Done)]
        phase: PreviewPhase,
        #[arg(long)]
        send: bool,
        #[arg(long)]
        chat: Option<String>,
        #[arg(long)]
        open_id: Option<String>,
    },
    /// Upload an avatar/scene image using the agent's own Feishu credentials and print img_key
    UploadImage {
        path: PathBuf,
        #[arg(long)]
        dir: Option<PathBuf>,
    },
}

#[derive(Subcommand)]
enum EnvCmd {
    List {
        #[arg(long)]
        instance: Option<String>,
        #[arg(long)]
        dir: Option<PathBuf>,
        #[arg(long)]
        json: bool,
    },
    Set {
        /// KEY=VALUE
        pair: String,
        #[arg(long)]
        plain: bool,
        #[arg(long)]
        instance: Option<String>,
        #[arg(long)]
        dir: Option<PathBuf>,
    },
    Unset {
        key: String,
        #[arg(long)]
        instance: Option<String>,
        #[arg(long)]
        dir: Option<PathBuf>,
    },
}

#[derive(Subcommand)]
enum WaitCmd {
    Timer {
        #[arg(long = "in")]
        in_dur: Option<String>,
        #[arg(long)]
        at: Option<String>,
        #[arg(long)]
        prompt: String,
        #[arg(long)]
        chat: Option<String>,
        #[arg(long)]
        dir: Option<PathBuf>,
    },
    GhCi {
        #[arg(long)]
        repo: Option<String>,
        #[arg(long)]
        pr: String,
        #[arg(long)]
        prompt: String,
        #[arg(long)]
        chat: Option<String>,
        #[arg(long)]
        dir: Option<PathBuf>,
    },
    GhRun {
        #[arg(long)]
        repo: Option<String>,
        #[arg(long)]
        run_id: String,
        #[arg(long)]
        prompt: String,
        #[arg(long)]
        chat: Option<String>,
        #[arg(long)]
        dir: Option<PathBuf>,
    },
    Http {
        #[arg(long)]
        url: String,
        #[arg(long, default_value_t = 200)]
        expect_status: u16,
        #[arg(long)]
        contains: Option<String>,
        #[arg(long)]
        prompt: String,
        #[arg(long)]
        chat: Option<String>,
        #[arg(long)]
        dir: Option<PathBuf>,
    },
    File {
        #[arg(long)]
        path: String,
        #[arg(long)]
        prompt: String,
        #[arg(long)]
        chat: Option<String>,
        #[arg(long)]
        dir: Option<PathBuf>,
    },
    List {
        #[arg(long)]
        all: bool,
        #[arg(long)]
        dir: Option<PathBuf>,
    },
    Cancel {
        id: String,
        #[arg(long)]
        dir: Option<PathBuf>,
    },
}

#[derive(Subcommand)]
enum CronCmd {
    Add {
        expr: String,
        #[arg(long)]
        prompt: String,
        #[arg(long)]
        chat: Option<String>,
        #[arg(long)]
        dir: Option<PathBuf>,
    },
    List {
        #[arg(long)]
        dir: Option<PathBuf>,
    },
    Pause {
        id: String,
        #[arg(long)]
        dir: Option<PathBuf>,
    },
    Resume {
        id: String,
        #[arg(long)]
        dir: Option<PathBuf>,
    },
    Rm {
        id: String,
        #[arg(long)]
        dir: Option<PathBuf>,
    },
}

#[derive(Subcommand)]
enum MemoryCmd {
    Lint {
        #[arg(long)]
        dir: Option<PathBuf>,
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand)]
enum ServiceCmd {
    Install {
        #[arg(long)]
        dir: Option<PathBuf>,
        #[arg(long = "allow-user")]
        allow_users: Vec<String>,
    },
    Uninstall {
        #[arg(long)]
        dir: Option<PathBuf>,
    },
    Restart {
        #[arg(long)]
        dir: Option<PathBuf>,
    },
    Status {
        #[arg(long)]
        dir: Option<PathBuf>,
    },
    Logs {
        #[arg(long)]
        dir: Option<PathBuf>,
        #[arg(short = 'n', long, default_value_t = 40)]
        lines: usize,
    },
}

#[tokio::main]
async fn main() -> Result<()> {
    #[cfg(unix)]
    unsafe {
        // Restore standard Unix SIGPIPE behavior so piping into `head` / `grep -q` never panics.
        libc::signal(libc::SIGPIPE, libc::SIG_DFL);
    }

    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .with_writer(std::io::stderr)
        .init();

    let cli = Cli::parse();
    match cli.command {
        Commands::Version => {
            println!("namo {} (rust single-binary)", env!("CARGO_PKG_VERSION"));
            Ok(())
        }
        Commands::Init {
            dir,
            id,
            name,
            engine,
        } => cmd_init(&dir, id.as_deref(), &name, &engine),
        Commands::Up {
            dir,
            feishu,
            allow_users,
        } => {
            let d = resolve_agent_dir(dir.as_deref())?;
            daemon::run_up(&d, feishu.as_deref(), allow_users).await
        }
        Commands::Chat {
            dir,
            engine,
            model,
            prompt,
        } => cmd_chat(dir.as_deref(), engine.as_deref(), model.as_deref(), prompt).await,
        Commands::Run {
            engine,
            model,
            dir,
            instance,
            prompt,
        } => cmd_run(&engine, model.as_deref(), dir.as_deref(), instance.as_deref(), &prompt.join(" ")).await,
        Commands::Ask { prompt, chat, dir } => {
            let bundle = AgentBundle::load(&resolve_agent_dir(dir.as_deref())?)?;
            let resp = send_ipc(
                &bundle.ipc_socket,
                &IpcRequest::Ask {
                    prompt,
                    chat_id: chat,
                },
            )
            .await?;
            if resp.ok {
                println!("{}", resp.message);
                Ok(())
            } else {
                bail!("{}", resp.message);
            }
        }
        Commands::Send {
            text,
            chat,
            open_id,
            card,
            dir,
        } => cmd_send(dir.as_deref(), chat, open_id, card, &text).await,
        Commands::Card { action } => match action {
            CardCmd::Preview {
                dir,
                phase,
                send,
                chat,
                open_id,
            } => cmd_card_preview(dir.as_deref(), phase.into(), send, chat, open_id).await,
            CardCmd::UploadImage { path, dir } => {
                let bundle = AgentBundle::load(&resolve_agent_dir(dir.as_deref())?)?;
                let creds = bundle.load_feishu_creds(None)?;
                let api = FeishuApi::new(bundle.feishu_api_host(), creds);
                let img_key = api.upload_image(&path).await?;
                println!("{img_key}");
                Ok(())
            }
        },
        Commands::Env { action } => cmd_env(action),
        Commands::Wait { action } => cmd_wait(action),
        Commands::Cron { action } => cmd_cron(action),
        Commands::Inbox { dir, release, all } => cmd_inbox(dir.as_deref(), release, all).await,
        Commands::Recall {
            query,
            dir,
            sender,
            since,
            limit,
        } => cmd_recall(dir.as_deref(), query.as_deref(), sender.as_deref(), since.as_deref(), limit),
        Commands::Memory { action } => match action {
            MemoryCmd::Lint { dir, json: as_json } => {
                let bundle = AgentBundle::load(&resolve_agent_dir(dir.as_deref())?)?;
                let report = lint_memory(&bundle.memory_dir)?;
                if as_json {
                    println!("{}", serde_json::to_string_pretty(&report)?);
                } else {
                    println!(
                        "memory: {} files, {} lines, {} bytes, over_budget={}, broken_links={}",
                        report.total_files,
                        report.total_lines,
                        report.total_bytes,
                        report.over_budget,
                        report.broken_links.len()
                    );
                    for bl in &report.broken_links {
                        println!("  broken: {bl}");
                    }
                }
                Ok(())
            }
        },
        Commands::Spawn {
            engine,
            worktree,
            branch,
            repo,
            prompt,
        } => {
            let repo_dir = repo.unwrap_or(std::env::current_dir()?);
            let rec = spawn::create_spawn(&engine, &repo_dir, worktree, branch.as_deref(), &prompt)?;
            println!(
                "spawned {} (engine={}, pid={:?}, branch={}, worktree={})",
                rec.id,
                rec.engine,
                rec.pid,
                rec.branch.as_deref().unwrap_or("-"),
                rec.worktree_dir.as_deref().unwrap_or(&rec.repo_dir)
            );
            Ok(())
        }
        Commands::Ls { json: as_json } => {
            let list = spawn::list_spawns_refreshed()?;
            if as_json {
                println!("{}", serde_json::to_string_pretty(&list)?);
            } else if list.is_empty() {
                println!("No spawned sessions.");
            } else {
                println!("{:<12} {:<10} {:<10} {:<18} PROMPT", "ID", "STATUS", "ENGINE", "BRANCH");
                for s in list {
                    let p: String = s.prompt.chars().take(48).collect();
                    println!(
                        "{:<12} {:<10} {:<10} {:<18} {}",
                        s.id,
                        s.status,
                        s.engine,
                        s.branch.as_deref().unwrap_or("-"),
                        p
                    );
                }
            }
            Ok(())
        }
        Commands::Attach { id } => spawn::attach_spawn(&id),
        Commands::Steer { id, instruction } => {
            spawn::steer_spawn(&id, &instruction)?;
            println!("sent steer instruction to `{id}`");
            Ok(())
        }
        Commands::Diff { id, file } => {
            let d = spawn::diff_spawn(&id, file.as_deref())?;
            print!("{d}");
            Ok(())
        }
        Commands::Pr { id, title, draft } => {
            let url = spawn::pr_spawn(&id, title.as_deref(), draft)?;
            println!("{url}");
            Ok(())
        }
        Commands::Rm { id, worktree } => {
            spawn::remove_spawn(&id, worktree)?;
            println!("removed session `{id}`");
            Ok(())
        }
        Commands::Doctor { dir, json: as_json } => doctor::run_doctor(dir.as_deref(), as_json).await,
        Commands::Service { action } => match action {
            ServiceCmd::Install { dir, allow_users } => {
                let d = resolve_agent_dir(dir.as_deref())?;
                service::install_service(&d, &allow_users)
            }
            ServiceCmd::Uninstall { dir } => {
                let d = resolve_agent_dir(dir.as_deref())?;
                service::uninstall_service(&d)
            }
            ServiceCmd::Restart { dir } => {
                let d = resolve_agent_dir(dir.as_deref())?;
                service::restart_service(&d)
            }
            ServiceCmd::Status { dir } => {
                let d = resolve_agent_dir(dir.as_deref())?;
                service::status_service(&d)
            }
            ServiceCmd::Logs { dir, lines } => {
                let d = resolve_agent_dir(dir.as_deref())?;
                service::tail_logs(&d, lines)
            }
        },
        Commands::SpawnWorker { id } => spawn::run_spawn_worker(&id),
    }
}

fn cmd_init(dir: &std::path::Path, id: Option<&str>, name: &str, engine: &str) -> Result<()> {
    let target = expand_tilde(&dir.to_string_lossy());
    std::fs::create_dir_all(target.join("memory"))?;
    std::fs::create_dir_all(target.join("assets"))?;
    let agent_id = id
        .map(String::from)
        .or_else(|| target.file_name().map(|s| s.to_string_lossy().to_string()))
        .unwrap_or_else(|| "namo-agent".into());

    let toml_path = target.join("agent.toml");
    if toml_path.exists() {
        bail!("{} already exists", toml_path.display());
    }
    let toml = format!(
        r#"[agent]
id = "{agent_id}"
display_name = "{name}"
persona = "agent.md"
engine = "{engine}"
warm_session = true
concurrency = 4
memory_dir = "memory"

[access]
allow_users = []
allow_chats = []
allow_all = false
require_mention_in_group = true
quarantine_unknown = true

[feishu]
credentials = "~/.namo/feishu-creds.json"
domain = "feishu"
coalesce_ms = 1200
download_attachments = true

[feishu.card]
mode = "streaming"
# Adaptive Light/Dark theme — follows Feishu system appearance automatically!
theme = "auto"
accent = "blue"
header_style = "compact"
width_mode = "default"
show_thinking = true
show_tool_steps = true
collapse_steps = true
show_stats = true
show_engine_badge = true
streaming_interval_ms = 350
"#
    );
    std::fs::write(&toml_path, toml)?;
    let md_path = target.join("agent.md");
    if !md_path.exists() {
        std::fs::write(
            &md_path,
            format!(
                "# {name}\n\nYou are {name}, a local AI assistant powered by Namo v2.\n\n\
                 ## Guidelines\n- Reply concisely, conclusion first.\n\
                 - Confirm before destructive operations.\n"
            ),
        )?;
    }
    println!("Initialized Namo v2 agent bundle at {}", target.display());
    println!("  edit: {}", toml_path.display());
    println!("  run:  namo up --dir {}", target.display());
    Ok(())
}

async fn cmd_chat(
    dir: Option<&std::path::Path>,
    engine_override: Option<&str>,
    model_override: Option<&str>,
    single_prompt: Option<String>,
) -> Result<()> {
    let bundle = AgentBundle::load(&resolve_agent_dir(dir)?)?;
    let providers = load_providers().unwrap_or_default();
    let eng_name = engine_override.unwrap_or(&bundle.config.agent.engine);
    let resolved = engine::resolve_engine(eng_name, &providers)?;
    let env_vars = EnvStore::open(&bundle.config.agent.id)
        .and_then(|s| s.resolve_all())
        .unwrap_or_default();

    let mut sys = bundle.persona_text.clone();
    let mem = load_memory_context(&bundle.memory_dir);
    if !mem.is_empty() {
        sys.push_str("\n\n# Local Memory\n");
        sys.push_str(&mem);
    }

    if let Some(prompt) = single_prompt {
        let req = TurnRequest {
            prompt,
            system_prompt: Some(sys),
            session_id: None,
            workdir: bundle.effective_workdir(),
            env: env_vars,
            extra_args: bundle.config.agent.extra_args.clone(),
            model_override: model_override
                .map(String::from)
                .or_else(|| bundle.config.agent.model.clone()),
            timeout_secs: bundle.config.agent.turn_timeout_secs,
        };
        let (tx, mut rx) = mpsc::unbounded_channel();
        let h = tokio::spawn(async move {
            let mut printed = false;
            while let Some(ev) = rx.recv().await {
                if let StreamEvent::TextDelta(t) = ev {
                    print!("{t}");
                    let _ = io::stdout().flush();
                    printed = true;
                }
            }
            printed
        });
        let summary = engine::run_turn(&resolved, req, tx).await?;
        let printed = h.await.unwrap_or(false);
        if !printed && !summary.text.is_empty() {
            println!("{}", summary.text);
        } else {
            println!();
        }
        return Ok(());
    }

    // Interactive REPL
    println!(
        "Namo chat ({} · engine={}) — type /quit to exit, /reset to clear session",
        bundle.config.agent.display_name, resolved.name
    );
    let mut session_id: Option<String> = None;
    let stdin = io::stdin();
    loop {
        print!("\n> ");
        io::stdout().flush()?;
        let mut line = String::new();
        if stdin.lock().read_line(&mut line)? == 0 {
            break;
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if trimmed == "/quit" || trimmed == "/exit" {
            break;
        }
        if trimmed == "/reset" {
            session_id = None;
            println!("(session reset)");
            continue;
        }
        let req = TurnRequest {
            prompt: trimmed.to_string(),
            system_prompt: Some(sys.clone()),
            session_id: session_id.clone(),
            workdir: bundle.effective_workdir(),
            env: env_vars.clone(),
            extra_args: bundle.config.agent.extra_args.clone(),
            model_override: model_override
                .map(String::from)
                .or_else(|| bundle.config.agent.model.clone()),
            timeout_secs: bundle.config.agent.turn_timeout_secs,
        };
        let (tx, mut rx) = mpsc::unbounded_channel();
        let h = tokio::spawn(async move {
            let mut printed = false;
            while let Some(ev) = rx.recv().await {
                if let StreamEvent::TextDelta(t) = ev {
                    print!("{t}");
                    let _ = io::stdout().flush();
                    printed = true;
                }
            }
            printed
        });
        let summary = engine::run_turn(&resolved, req, tx).await?;
        let printed = h.await.unwrap_or(false);
        if !printed && !summary.text.is_empty() {
            println!("{}", summary.text);
        } else {
            println!();
        }
        session_id = summary.session_id;
    }
    Ok(())
}

async fn cmd_run(
    eng_name: &str,
    model_override: Option<&str>,
    dir: Option<&std::path::Path>,
    instance: Option<&str>,
    prompt: &str,
) -> Result<()> {
    let providers = load_providers().unwrap_or_default();
    let resolved = engine::resolve_engine(eng_name, &providers)?;
    let workdir = dir
        .map(|p| expand_tilde(&p.to_string_lossy()))
        .unwrap_or(std::env::current_dir()?);
    let env_vars = instance
        .and_then(|id| EnvStore::open(id).ok())
        .and_then(|s| s.resolve_all().ok())
        .unwrap_or_default();

    let req = TurnRequest {
        prompt: prompt.to_string(),
        system_prompt: None,
        session_id: None,
        workdir,
        env: env_vars,
        extra_args: Vec::new(),
        model_override: model_override.map(String::from),
        timeout_secs: 600,
    };
    let (tx, mut rx) = mpsc::unbounded_channel();
    let h = tokio::spawn(async move {
        let mut printed = false;
        while let Some(ev) = rx.recv().await {
            if let StreamEvent::TextDelta(t) = ev {
                print!("{t}");
                let _ = io::stdout().flush();
                printed = true;
            }
        }
        printed
    });
    let summary = engine::run_turn(&resolved, req, tx).await?;
    let printed = h.await.unwrap_or(false);
    if !printed && !summary.text.is_empty() {
        println!("{}", summary.text);
    } else {
        println!();
    }
    Ok(())
}

async fn cmd_send(
    dir: Option<&std::path::Path>,
    chat: Option<String>,
    open_id: Option<String>,
    as_card: bool,
    text: &str,
) -> Result<()> {
    let bundle = AgentBundle::load(&resolve_agent_dir(dir)?)?;
    let creds = bundle.load_feishu_creds(None)?;
    let api = FeishuApi::new(bundle.feishu_api_host(), creds);
    let (id_type, target) = if let Some(c) = chat {
        ("chat_id", c)
    } else if let Some(u) = open_id {
        ("open_id", u)
    } else {
        let store = Store::open(&bundle.db_path)?;
        let last = store
            .last_active_chat_id()?
            .context("specify --chat <oc_id> or --open-id <ou_id>")?;
        ("chat_id", last)
    };

    let mid = if as_card {
        let cfg = bundle
            .config
            .feishu
            .as_ref()
            .map(|f| f.card.clone())
            .unwrap_or_default();
        let st = CardRenderState {
            display_name: bundle.config.agent.display_name.clone(),
            engine_name: bundle.config.agent.engine.clone(),
            model_name: bundle.config.agent.model.clone(),
            phase: CardPhase::Done,
            body_markdown: text.to_string(),
            thinking_preview: None,
            steps: Vec::new(),
            elapsed_ms: 0,
            tokens: None,
        };
        let card_json = build_card_json(&cfg, &st, false);
        api.send_message(id_type, &target, "interactive", &serde_json::to_string(&card_json)?)
            .await?
    } else {
        let post = json!({ "zh_cn": { "content": [[{ "tag": "md", "text": text }]] } });
        api.send_message(id_type, &target, "post", &serde_json::to_string(&post)?)
            .await?
    };
    println!("sent message_id={mid}");
    Ok(())
}

async fn cmd_card_preview(
    dir: Option<&std::path::Path>,
    phase: CardPhase,
    send: bool,
    chat: Option<String>,
    open_id: Option<String>,
) -> Result<()> {
    let bundle = AgentBundle::load(&resolve_agent_dir(dir)?)?;
    let cfg = bundle
        .config
        .feishu
        .as_ref()
        .map(|f| f.card.clone())
        .unwrap_or_default();
    let (body_markdown, thinking_preview, step_done) = match phase {
        CardPhase::Working => (
            "正在分析请求并执行工具调用…".into(),
            Some("正在检查飞书卡片主题与头像资源配置".into()),
            false,
        ),
        CardPhase::Error => (
            "**执行出错**\n\n```\n模拟错误预览：用于检查错误态头像与配色\n```".into(),
            None,
            false,
        ),
        CardPhase::Done => (
            "这是 **Namo v2.0 自适应飞书卡片** 预览：\n- 自动跟随飞书 Light / Dark 系统主题\n- 支持 `header_style`（banner / compact / minimal / none）、透明头像、自定义语义色与步骤折叠".into(),
            None,
            true,
        ),
    };
    let st = CardRenderState {
        display_name: bundle.config.agent.display_name.clone(),
        engine_name: bundle.config.agent.engine.clone(),
        model_name: bundle.config.agent.model.clone(),
        phase,
        body_markdown,
        thinking_preview,
        steps: vec![engine::ToolStepInfo {
            name: "namo".into(),
            summary: "adaptive light/dark card check".into(),
            done: step_done,
            duration_ms: step_done.then_some(120),
        }],
        elapsed_ms: 1400,
        tokens: (phase == CardPhase::Done).then_some(640),
    };
    let card_json = build_card_json(&cfg, &st, false);
    if send {
        let creds = bundle.load_feishu_creds(None)?;
        let api = FeishuApi::new(bundle.feishu_api_host(), creds);
        let (id_type, target) = if let Some(c) = chat {
            ("chat_id", c)
        } else if let Some(u) = open_id {
            ("open_id", u)
        } else {
            bail!("--send requires --chat <oc_id> or --open-id <ou_id>");
        };
        let mid = api
            .send_message(id_type, &target, "interactive", &serde_json::to_string(&card_json)?)
            .await?;
        println!("sent preview card message_id={mid}");
    } else {
        println!("{}", serde_json::to_string_pretty(&card_json)?);
    }
    Ok(())
}

fn resolve_instance_id(instance: Option<&str>, dir: Option<&std::path::Path>) -> Result<String> {
    if let Some(i) = instance {
        return Ok(i.to_string());
    }
    let bundle = AgentBundle::load(&resolve_agent_dir(dir)?)?;
    Ok(bundle.config.agent.id)
}

fn cmd_env(action: EnvCmd) -> Result<()> {
    match action {
        EnvCmd::List {
            instance,
            dir,
            json: as_json,
        } => {
            let id = resolve_instance_id(instance.as_deref(), dir.as_deref())?;
            let store = EnvStore::open(&id)?;
            let file = store.load_file()?;
            if as_json {
                // Redact secret values in JSON too!
                let safe: serde_json::Map<String, serde_json::Value> = file
                    .entries
                    .iter()
                    .map(|(k, v)| {
                        let val = if v.secret {
                            json!({ "secret": true, "updated_at": v.updated_at })
                        } else {
                            json!({ "secret": false, "value": v.value, "updated_at": v.updated_at })
                        };
                        (k.clone(), val)
                    })
                    .collect();
                println!(
                    "{}",
                    serde_json::to_string_pretty(&json!({
                        "instance": store.instance(),
                        "revision": file.revision,
                        "entries": safe
                    }))?
                );
            } else {
                println!("instance: {} (revision {})", store.instance(), file.revision);
                for (k, v) in file.entries {
                    if v.secret {
                        println!("  [secret] {k}  (updated {})", v.updated_at);
                    } else {
                        println!("  [plain]  {k}={}", v.value);
                    }
                }
            }
            Ok(())
        }
        EnvCmd::Set {
            pair,
            plain,
            instance,
            dir,
        } => {
            let (k, v) = pair
                .split_once('=')
                .context("expected KEY=VALUE format")?;
            let id = resolve_instance_id(instance.as_deref(), dir.as_deref())?;
            let store = EnvStore::open(&id)?;
            let rev = store.set(k, v, plain)?;
            println!(
                "set {} `{k}` on instance `{id}` (revision {rev})",
                if plain { "plain" } else { "secret" }
            );
            Ok(())
        }
        EnvCmd::Unset { key, instance, dir } => {
            let id = resolve_instance_id(instance.as_deref(), dir.as_deref())?;
            let store = EnvStore::open(&id)?;
            if store.unset(&key)? {
                println!("removed `{key}` from instance `{id}`");
            } else {
                println!("`{key}` was not set on instance `{id}`");
            }
            Ok(())
        }
    }
}

fn cmd_wait(action: WaitCmd) -> Result<()> {
    match action {
        WaitCmd::Timer {
            in_dur,
            at,
            prompt,
            chat,
            dir,
        } => {
            let bundle = AgentBundle::load(&resolve_agent_dir(dir.as_deref())?)?;
            let store = Store::open(&bundle.db_path)?;
            let fire_at = if let Some(d) = in_dur {
                Utc::now() + parse_human_duration(&d)?
            } else if let Some(ts) = at {
                DateTime::parse_from_rfc3339(&ts)?.with_timezone(&Utc)
            } else {
                bail!("specify --in <duration> or --at <RFC3339>");
            };
            let w = create_wait(&store, "timer", json!({}), &prompt, chat, fire_at)?;
            println!("scheduled wait {} (timer -> {})", w.id, w.next_check_at);
            Ok(())
        }
        WaitCmd::GhCi {
            repo,
            pr,
            prompt,
            chat,
            dir,
        } => {
            let bundle = AgentBundle::load(&resolve_agent_dir(dir.as_deref())?)?;
            let store = Store::open(&bundle.db_path)?;
            let w = create_wait(
                &store,
                "gh-ci",
                json!({ "repo": repo.unwrap_or_default(), "pr": pr }),
                &prompt,
                chat,
                Utc::now(),
            )?;
            println!("scheduled wait {} (gh-ci PR #{pr})", w.id);
            Ok(())
        }
        WaitCmd::GhRun {
            repo,
            run_id,
            prompt,
            chat,
            dir,
        } => {
            let bundle = AgentBundle::load(&resolve_agent_dir(dir.as_deref())?)?;
            let store = Store::open(&bundle.db_path)?;
            let w = create_wait(
                &store,
                "gh-run",
                json!({ "repo": repo.unwrap_or_default(), "run_id": run_id }),
                &prompt,
                chat,
                Utc::now(),
            )?;
            println!("scheduled wait {} (gh-run {run_id})", w.id);
            Ok(())
        }
        WaitCmd::Http {
            url,
            expect_status,
            contains,
            prompt,
            chat,
            dir,
        } => {
            let bundle = AgentBundle::load(&resolve_agent_dir(dir.as_deref())?)?;
            let store = Store::open(&bundle.db_path)?;
            let w = create_wait(
                &store,
                "http",
                json!({ "url": url, "expect_status": expect_status, "contains": contains }),
                &prompt,
                chat,
                Utc::now(),
            )?;
            println!("scheduled wait {} (http)", w.id);
            Ok(())
        }
        WaitCmd::File {
            path,
            prompt,
            chat,
            dir,
        } => {
            let bundle = AgentBundle::load(&resolve_agent_dir(dir.as_deref())?)?;
            let store = Store::open(&bundle.db_path)?;
            let w = create_wait(&store, "file", json!({ "path": path }), &prompt, chat, Utc::now())?;
            println!("scheduled wait {} (file)", w.id);
            Ok(())
        }
        WaitCmd::List { all, dir } => {
            let bundle = AgentBundle::load(&resolve_agent_dir(dir.as_deref())?)?;
            let store = Store::open(&bundle.db_path)?;
            let list = store.list_waits(!all)?;
            if list.is_empty() {
                println!("No waits.");
            } else {
                for w in list {
                    println!("{}  [{:<9}] {:<7} next={}  {}", w.id, w.status, w.kind, w.next_check_at, w.prompt);
                }
            }
            Ok(())
        }
        WaitCmd::Cancel { id, dir } => {
            let bundle = AgentBundle::load(&resolve_agent_dir(dir.as_deref())?)?;
            let store = Store::open(&bundle.db_path)?;
            if store.update_wait_status(&id, "cancelled")? {
                println!("cancelled wait `{id}`");
            } else {
                println!("wait `{id}` not found");
            }
            Ok(())
        }
    }
}

fn cmd_cron(action: CronCmd) -> Result<()> {
    match action {
        CronCmd::Add {
            expr,
            prompt,
            chat,
            dir,
        } => {
            let bundle = AgentBundle::load(&resolve_agent_dir(dir.as_deref())?)?;
            let store = Store::open(&bundle.db_path)?;
            let c = create_cron(&store, &expr, &prompt, chat)?;
            println!("added cron {} ({}) next={}", c.id, c.expr, c.next_run_at);
            Ok(())
        }
        CronCmd::List { dir } => {
            let bundle = AgentBundle::load(&resolve_agent_dir(dir.as_deref())?)?;
            let store = Store::open(&bundle.db_path)?;
            let list = store.list_crons()?;
            if list.is_empty() {
                println!("No crons.");
            } else {
                for c in list {
                    let state = if c.paused { "paused" } else { "active" };
                    println!("{}  [{state:<6}] {:<18} next={}  {}", c.id, c.expr, c.next_run_at, c.prompt);
                }
            }
            Ok(())
        }
        CronCmd::Pause { id, dir } => {
            let bundle = AgentBundle::load(&resolve_agent_dir(dir.as_deref())?)?;
            let store = Store::open(&bundle.db_path)?;
            store.set_cron_paused(&id, true)?;
            println!("paused cron `{id}`");
            Ok(())
        }
        CronCmd::Resume { id, dir } => {
            let bundle = AgentBundle::load(&resolve_agent_dir(dir.as_deref())?)?;
            let store = Store::open(&bundle.db_path)?;
            store.set_cron_paused(&id, false)?;
            println!("resumed cron `{id}`");
            Ok(())
        }
        CronCmd::Rm { id, dir } => {
            let bundle = AgentBundle::load(&resolve_agent_dir(dir.as_deref())?)?;
            let store = Store::open(&bundle.db_path)?;
            store.delete_cron(&id)?;
            println!("removed cron `{id}`");
            Ok(())
        }
    }
}

async fn cmd_inbox(dir: Option<&std::path::Path>, release: Option<String>, all: bool) -> Result<()> {
    let bundle = AgentBundle::load(&resolve_agent_dir(dir)?)?;
    if let Some(id) = release {
        let resp = send_ipc(&bundle.ipc_socket, &IpcRequest::ReleaseQuarantine { id }).await?;
        println!("{}", resp.message);
        return Ok(());
    }
    let store = Store::open(&bundle.db_path)?;
    let items = store.list_quarantine(all)?;
    if items.is_empty() {
        println!("Quarantine inbox is empty.");
    } else {
        for q in items {
            println!(
                "{}  [{}] sender={} chat={}  {}",
                q.id,
                if q.released { "released" } else { "held" },
                q.sender_id,
                q.chat_id,
                q.text
            );
        }
    }
    Ok(())
}

fn cmd_recall(
    dir: Option<&std::path::Path>,
    query: Option<&str>,
    sender: Option<&str>,
    since: Option<&str>,
    limit: usize,
) -> Result<()> {
    let bundle = AgentBundle::load(&resolve_agent_dir(dir)?)?;
    if let Some(q) = query {
        let mem_hits = search_memory_files(&bundle.memory_dir, q, limit);
        if !mem_hits.is_empty() {
            println!("=== memory files ===");
            for (loc, line) in mem_hits {
                println!("  {loc}: {line}");
            }
        }
    }
    let store = Store::open(&bundle.db_path)?;
    let rows = store.search_messages(query, sender, since, limit)?;
    println!("=== conversation history ({}) ===", rows.len());
    for r in rows {
        let snippet: String = r.content.chars().take(120).collect();
        println!("  [{} {}] {}: {}", r.created_at, r.direction, r.sender_id, snippet.replace('\n', " "));
    }
    Ok(())
}
