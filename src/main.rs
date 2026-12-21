mod cli_guard;
mod config;
mod daemon;
mod db;
mod doctor;
mod engine;
mod feishu;
mod memory;
mod orca;
mod orca_hub;
mod secrets;
mod service;
mod spawn;
mod triggers;
mod ui;

use anyhow::{Context, Result, bail};
use chrono::{DateTime, Utc};
use clap::{CommandFactory, FromArgMatches, Parser, Subcommand, ValueEnum};
use serde_json::json;
use std::path::PathBuf;
use tokio::sync::mpsc;

use crate::config::{
    AgentBundle, AgentMode, expand_tilde, load_providers, resolve_agent_dir, set_agent_mode_in_dir,
    set_orca_bot_id_in_dir,
};
use crate::daemon::{IpcRequest, send_ipc};
use crate::db::Store;
use crate::engine::TurnRequest;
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
    /// Non-secret Home Chat approval reason for agent-run up or service install/uninstall/restart. Does not permit configuration changes.
    #[arg(
        long, global = true, value_name = "REASON",
        num_args = 0..=1, default_missing_value = ""
    )]
    owner_approved: Option<String>,
    #[command(subcommand)]
    command: Option<Commands>,
}

#[derive(Subcommand)]
enum Commands {
    /// Guided setup for a new agent bundle (auto-detects engines & Feishu credentials)
    Init {
        /// Target directory (defaults to ~/namo-agents/namo)
        dir: Option<PathBuf>,
        /// Agent ID
        #[arg(long)]
        id: Option<String>,
        /// Runtime mode: native (Namo engines), orca (Orca native Feishu handoff), or orca-hub (Namo Feishu router to Orca sessions/bots)
        #[arg(long, value_enum)]
        mode: Option<CliAgentMode>,
        /// Display name on Feishu cards (defaults to Feishu bot name or "Namo")
        #[arg(long)]
        name: Option<String>,
        /// Default engine (auto-detects installed engine if omitted)
        #[arg(long)]
        engine: Option<String>,
        /// Allowed Feishu open_id(s) (repeatable)
        #[arg(long = "allow-user")]
        allow_users: Vec<String>,
        /// Skip interactive prompts and accept auto-detected defaults
        #[arg(short = 'y', long)]
        yes: bool,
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

    /// Show the local daemon's status and direct Orca binding
    Status {
        #[arg(long)]
        dir: Option<PathBuf>,
    },

    /// Show or switch the agent's runtime mode (native | orca | orca-hub)
    Mode {
        /// Target mode (omit to inspect current mode and Orca availability)
        #[arg(value_enum)]
        target: Option<CliAgentMode>,
        /// Optional Orca bot name or ID to bind when switching to `orca` mode
        #[arg(long)]
        bot: Option<String>,
        #[arg(long)]
        dir: Option<PathBuf>,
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

    /// Push a lightweight 0-token notification or image straight to Feishu
    Send {
        /// Markdown text to send (optional when --image is provided)
        text: Option<String>,
        #[arg(long)]
        chat: Option<String>,
        #[arg(long)]
        open_id: Option<String>,
        /// Reply directly to an existing Feishu message_id (om_xxx)
        #[arg(long)]
        reply_to: Option<String>,
        /// Local image file path (or existing Feishu img_xxx key) to upload and send
        #[arg(long)]
        image: Option<String>,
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
enum CliAgentMode {
    #[value(alias = "agent")]
    Native,
    Orca,
    #[value(name = "orca-hub", alias = "hub")]
    OrcaHub,
}

impl From<CliAgentMode> for AgentMode {
    fn from(value: CliAgentMode) -> Self {
        match value {
            CliAgentMode::Native => AgentMode::Native,
            CliAgentMode::Orca => AgentMode::Orca,
            CliAgentMode::OrcaHub => AgentMode::OrcaHub,
        }
    }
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

    run_cli(
        Cli::command().get_matches(),
        cli_guard::Guard::current(),
        dispatch,
    )
    .await
}

async fn run_cli(
    mut matches: clap::ArgMatches,
    guard: cli_guard::Guard,
    runner: impl AsyncFnOnce(Commands) -> Result<()>,
) -> Result<()> {
    guard.check(&matches)?;
    let cli = Cli::from_arg_matches_mut(&mut matches)?;
    let Some(command) = cli.command else {
        return ui::print_welcome().await;
    };
    runner(command).await
}

async fn dispatch(command: Commands) -> Result<()> {
    match command {
        Commands::Version => {
            println!("namo {} (rust single-binary)", env!("CARGO_PKG_VERSION"));
            Ok(())
        }
        Commands::Init {
            dir,
            id,
            mode,
            name,
            engine,
            allow_users,
            yes,
        } => {
            ui::run_init(ui::InitOptions {
                dir,
                id,
                mode: mode.map(Into::into),
                name,
                engine,
                allow_users,
                yes,
            })
            .await
        }
        Commands::Up {
            dir,
            feishu,
            allow_users,
        } => {
            let d = resolve_agent_dir(dir.as_deref())?;
            daemon::run_up(&d, feishu.as_deref(), allow_users).await
        }
        Commands::Status { dir } => {
            let bundle = AgentBundle::load(&resolve_agent_dir(dir.as_deref())?)?;
            println!("{}", doctor::daemon_status(&bundle).await);
            Ok(())
        }
        Commands::Mode { target, bot, dir } => {
            let d = resolve_agent_dir(dir.as_deref())?;
            let bundle = AgentBundle::load(&d)?;
            let readiness = orca::check_orca_readiness(&bundle.config.orca).await;
            match target.map(Into::<AgentMode>::into) {
                None => {
                    println!("mode: {}", bundle.config.agent.mode);
                    println!("orca: {}", readiness.summary_line());
                    Ok(())
                }
                Some(mode) => {
                    if mode.uses_orca() && !readiness.can_start() {
                        bail!("{}", readiness.unavailable_message());
                    }
                    if mode == AgentMode::Orca {
                        let app_id = bundle
                            .load_feishu_creds(None)
                            .ok()
                            .map(|c| c.app_id.trim().to_string());
                        match orca::preview_orca_bot_target(
                            &bundle,
                            app_id.as_deref(),
                            bot.as_deref(),
                        )
                        .await?
                        {
                            orca::BotTargetResolution::Matched { id, name } => {
                                if bot.is_some() {
                                    set_orca_bot_id_in_dir(&bundle.dir, &id)?;
                                    println!("bound [orca].bot_id to `{name}` ({id})");
                                }
                            }
                            orca::BotTargetResolution::Ambiguous { available } => {
                                bail!(
                                    "{}",
                                    orca::format_bot_selection_help(
                                        &bundle.config.agent.display_name,
                                        &available,
                                        false
                                    )
                                );
                            }
                            orca::BotTargetResolution::NoBots => {
                                bail!(
                                    "{}",
                                    orca::format_bot_selection_help(
                                        &bundle.config.agent.display_name,
                                        &[],
                                        false
                                    )
                                );
                            }
                            orca::BotTargetResolution::RuntimeUnavailable => {
                                if let Some(sel) = bot.as_deref() {
                                    set_orca_bot_id_in_dir(&bundle.dir, sel)?;
                                }
                            }
                        }
                    }
                    if bundle.config.agent.mode == mode && bot.is_none() {
                        println!("already in `{}` mode", mode.as_str());
                        return Ok(());
                    }
                    set_agent_mode_in_dir(&bundle.dir, mode)?;
                    println!(
                        "switched `{}` to `{}` mode (running `namo up` will hot-switch automatically)",
                        bundle.config.agent.id,
                        mode.as_str()
                    );
                    Ok(())
                }
            }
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
            reply_to,
            image,
            card,
            dir,
        } => cmd_send(dir.as_deref(), chat, open_id, reply_to, image, card, text).await,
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
        Commands::Service { action } => cmd_service(action),
        Commands::SpawnWorker { id } => spawn::run_spawn_worker(&id),
    }
}

fn cmd_service(action: ServiceCmd) -> Result<()> {
    match action {
        ServiceCmd::Install { dir, allow_users } => {
            service::install_service(&resolve_agent_dir(dir.as_deref())?, &allow_users)
        }
        ServiceCmd::Uninstall { dir } => {
            service::uninstall_service(&resolve_agent_dir(dir.as_deref())?)
        }
        ServiceCmd::Restart { dir } => service::restart_service(&resolve_agent_dir(dir.as_deref())?),
        ServiceCmd::Status { dir } => service::status_service(&resolve_agent_dir(dir.as_deref())?),
        ServiceCmd::Logs { dir, lines } => {
            service::tail_logs(&resolve_agent_dir(dir.as_deref())?, lines)
        }
    }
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
        let (tx, rx) = mpsc::unbounded_channel();
        let display_name = Some(bundle.config.agent.display_name.clone());
        let eng_label = resolved.name.clone();
        let h = tokio::spawn(async move { ui::render_terminal_turn(rx, display_name, eng_label).await });
        let summary = engine::run_turn(&resolved, req, tx).await?;
        let (printed, _) = h.await.unwrap_or_default();
        if !printed && !summary.text.is_empty() {
            println!("{}", summary.text);
        }
        return Ok(());
    }

    // Interactive REPL
    let effective_model = model_override
        .map(String::from)
        .or_else(|| bundle.config.agent.model.clone())
        .or_else(|| resolved.model.clone());
    ui::print_chat_header(
        &bundle.config.agent.display_name,
        &resolved.name,
        effective_model.as_deref(),
    );
    let mut session_id: Option<String> = None;
    let mut reported_model = None;
    let mut turns: usize = 0;
    let mut editor = ui::ChatEditor::new();
    loop {
        let line = match editor.read_line()? {
            ui::ChatInput::Line(l) => l,
            ui::ChatInput::Interrupted => {
                ui::print_chat_info("(press Ctrl+D or type /quit to exit)");
                continue;
            }
            ui::ChatInput::Eof => break,
        };
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if trimmed == "/quit" || trimmed == "/exit" {
            break;
        }
        if trimmed == "/help" {
            ui::print_chat_info("Commands: /status · /reset · /quit");
            ui::print_chat_info(
                "Feishu direct mode forwards text to the bound agent, which may act on it. \
                 Send /mode orca-hub and wait for Hub before /bot. \
                 In agent sessions, init, mode <target> (including --bot) and env set/unset are \
                 blocked even with a reason. The owner must run them in their own terminal. \
                 Only up and service install/uninstall/restart can use --owner-approved '<reason>' \
                 after Home Chat approval. Namo records both decisions in its log and namo.db.",
            );
            continue;
        }
        if trimmed == "/status" {
            let model = engine::model_status(
                model_override,
                bundle.config.agent.model.as_deref(),
                resolved.model.as_deref(),
                reported_model.as_deref(),
            );
            ui::print_chat_info(&format!(
                "engine={} · model={model} · turns={} · workdir={}",
                resolved.name,
                turns,
                bundle.effective_workdir().display()
            ));
            continue;
        }
        if trimmed == "/reset" || trimmed == "/new" {
            session_id = None;
            reported_model = None;
            turns = 0;
            ui::print_chat_info("Session cleared — next message starts a fresh conversation.");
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
        let (tx, rx) = mpsc::unbounded_channel();
        let display_name = Some(bundle.config.agent.display_name.clone());
        let eng_label = resolved.name.clone();
        let h = tokio::spawn(async move { ui::render_terminal_turn(rx, display_name, eng_label).await });
        match engine::run_turn(&resolved, req, tx).await {
            Ok(summary) => {
                let (printed, report) = h.await.unwrap_or_default();
                if report.is_some() || summary.session_id != session_id {
                    reported_model = report;
                }
                if !printed && !summary.text.is_empty() {
                    println!("{}", summary.text);
                }
                session_id = summary.session_id;
                turns += 1;
            }
            Err(e) => {
                let _ = h.await;
                ui::print_chat_error(&format!("{e}"));
            }
        }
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
    let (tx, rx) = mpsc::unbounded_channel();
    let eng_label = resolved.name.clone();
    let h = tokio::spawn(async move { ui::render_terminal_turn(rx, None, eng_label).await });
    let summary = engine::run_turn(&resolved, req, tx).await?;
    let (printed, _) = h.await.unwrap_or_default();
    if !printed && !summary.text.is_empty() {
        println!("{}", summary.text);
    }
    Ok(())
}

async fn cmd_send(
    dir: Option<&std::path::Path>,
    chat: Option<String>,
    open_id: Option<String>,
    reply_to: Option<String>,
    image: Option<String>,
    as_card: bool,
    text: Option<String>,
) -> Result<()> {
    let text = text.filter(|t| !t.trim().is_empty());
    let image = image.filter(|s| !s.trim().is_empty());
    if text.is_none() && image.is_none() {
        bail!("specify <TEXT> and/or --image <PATH_OR_IMG_KEY>");
    }

    let bundle = AgentBundle::load(&resolve_agent_dir(dir)?)?;
    let creds = bundle.load_feishu_creds(None)?;
    let api = FeishuApi::new(bundle.feishu_api_host(), creds);

    let uploaded_img_key = if let Some(raw_img) = image {
        let trimmed = raw_img.trim();
        if crate::feishu::card::is_feishu_image_key(trimmed) {
            Some(trimmed.to_string())
        } else {
            let path = expand_tilde(trimmed);
            let key = api
                .upload_image(&path)
                .await
                .with_context(|| format!("failed to upload image {}", path.display()))?;
            Some(key)
        }
    } else {
        None
    };

    enum SendTarget {
        Reply(String),
        Direct(&'static str, String),
    }

    let target = if let Some(mid) = reply_to.filter(|s| !s.trim().is_empty()) {
        SendTarget::Reply(mid)
    } else if let Some(c) = chat.filter(|s| !s.trim().is_empty()) {
        SendTarget::Direct("chat_id", c)
    } else if let Some(u) = open_id.filter(|s| !s.trim().is_empty()) {
        SendTarget::Direct("open_id", u)
    } else if let Ok(env_chat) = std::env::var("NAMO_CHAT_ID")
        && !env_chat.trim().is_empty()
    {
        SendTarget::Direct("chat_id", env_chat)
    } else {
        let store = Store::open(&bundle.db_path)?;
        let last = store
            .last_active_chat_id()?
            .context("specify --reply-to <om_id>, --chat <oc_id>, or --open-id <ou_id>")?;
        SendTarget::Direct("chat_id", last)
    };

    let send_payload = |msg_type: &'static str, content: String| {
        let api = api.clone();
        let target_ref = match &target {
            SendTarget::Reply(mid) => (true, "", mid.clone()),
            SendTarget::Direct(id_type, id) => (false, *id_type, id.clone()),
        };
        async move {
            if target_ref.0 {
                api.reply_message(&target_ref.2, msg_type, &content).await
            } else {
                api.send_message(target_ref.1, &target_ref.2, msg_type, &content)
                    .await
            }
        }
    };

    if let Some(raw_text) = text {
        let base_dir = std::env::current_dir().unwrap_or_else(|_| bundle.effective_workdir());
        let mut prepared =
            crate::feishu::prepare_outbound_reply(&api, &raw_text, &[], &base_dir).await;

        if as_card {
            if let Some(key) = &uploaded_img_key {
                if !prepared.trim().is_empty() {
                    prepared.push_str("\n\n");
                }
                prepared.push_str(&format!("![图片]({key})"));
            }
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
                body_markdown: prepared,
                thinking_preview: None,
                steps: Vec::new(),
                elapsed_ms: 0,
                tokens: None,
            };
            let card_json = build_card_json(&cfg, &st, false);
            let mid = send_payload("interactive", serde_json::to_string(&card_json)?).await?;
            println!("sent message_id={mid}");
        } else {
            let post = json!({ "zh_cn": { "content": [[{ "tag": "md", "text": prepared }]] } });
            let mid = send_payload("post", serde_json::to_string(&post)?).await?;
            println!("sent message_id={mid}");
            if let Some(key) = &uploaded_img_key {
                let img_mid = match &target {
                    SendTarget::Reply(rmid) => api.reply_image(rmid, key).await?,
                    SendTarget::Direct(id_type, id) => api.send_image(id_type, id, key).await?,
                };
                println!("sent image message_id={img_mid}");
            }
        }
    } else if let Some(key) = &uploaded_img_key {
        let img_mid = match &target {
            SendTarget::Reply(rmid) => api.reply_image(rmid, key).await?,
            SendTarget::Direct(id_type, id) => api.send_image(id_type, id, key).await?,
        };
        println!("sent message_id={img_mid}");
    }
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
