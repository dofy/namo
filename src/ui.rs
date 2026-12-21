use anyhow::{Context, Result, bail};
use std::fs;
use std::io::{self, BufRead, IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::config::{
    AgentBundle, AgentMode, FeishuCredentials, expand_tilde, namo_home, resolve_agent_dir,
};
use crate::daemon::{IpcRequest, send_ipc};
use crate::db::Store;
use crate::doctor::{EngineProbe, probe_engines};
use crate::engine::{StreamEvent, ToolStepInfo, TurnSummary};
use crate::feishu::api::FeishuApi;
use std::time::Instant;
use tokio::sync::mpsc;

#[derive(Debug, Clone)]
pub struct InitOptions {
    pub dir: Option<PathBuf>,
    pub id: Option<String>,
    pub mode: Option<AgentMode>,
    pub name: Option<String>,
    pub engine: Option<String>,
    pub allow_users: Vec<String>,
    pub yes: bool,
}

#[derive(Clone, Copy)]
struct Style {
    color: bool,
}

impl Style {
    fn detect() -> Self {
        let color = io::stdout().is_terminal() && std::env::var_os("NO_COLOR").is_none();
        Self { color }
    }

    fn wrap(&self, code: &str, text: &str) -> String {
        if self.color {
            format!("\x1b[{code}m{text}\x1b[0m")
        } else {
            text.to_string()
        }
    }

    fn accent(&self, text: &str) -> String {
        self.wrap("1;38;5;208", text)
    }
    fn bold(&self, text: &str) -> String {
        self.wrap("1", text)
    }
    fn dim(&self, text: &str) -> String {
        self.wrap("2", text)
    }
    fn ok(&self, text: &str) -> String {
        self.wrap("32", text)
    }
    fn warn(&self, text: &str) -> String {
        self.wrap("33", text)
    }
    fn cyan(&self, text: &str) -> String {
        self.wrap("36", text)
    }
    fn magenta(&self, text: &str) -> String {
        self.wrap("35", text)
    }
    fn err(&self, text: &str) -> String {
        self.wrap("31", text)
    }
}

fn stderr_style() -> Style {
    let color = io::stderr().is_terminal() && std::env::var_os("NO_COLOR").is_none();
    Style { color }
}

pub fn print_chat_header(display_name: &str, engine_name: &str, model: Option<&str>) {
    let st = Style::detect();
    let model_part = model
        .map(|m| format!(" · {m}"))
        .unwrap_or_default();
    println!();
    println!(
        "  {}  {}",
        st.accent(display_name),
        st.dim(&format!("engine={engine_name}{model_part}  ·  /help /status /reset /quit"))
    );
}

pub enum ChatInput {
    Line(String),
    Interrupted,
    Eof,
}

/// Interactive line editor for `namo chat` with full arrow-key navigation,
/// CJK wide-char editing, and Up/Down command history (falls back to plain
/// `stdin.read_line` when stdin is not a TTY).
pub struct ChatEditor {
    rl: Option<rustyline::DefaultEditor>,
    prompt: String,
}

impl ChatEditor {
    pub fn new() -> Self {
        let st = Style::detect();
        let prompt = format!("{} ", st.cyan("you ›"));
        let rl = if io::stdin().is_terminal() && io::stdout().is_terminal() {
            rustyline::DefaultEditor::new().ok()
        } else {
            None
        };
        Self { rl, prompt }
    }

    pub fn read_line(&mut self) -> Result<ChatInput> {
        if let Some(rl) = &mut self.rl {
            println!();
            match rl.readline(&self.prompt) {
                Ok(line) => {
                    let trimmed = line.trim();
                    if !trimmed.is_empty() {
                        let _ = rl.add_history_entry(trimmed);
                    }
                    Ok(ChatInput::Line(line))
                }
                Err(rustyline::error::ReadlineError::Interrupted) => Ok(ChatInput::Interrupted),
                Err(rustyline::error::ReadlineError::Eof) => Ok(ChatInput::Eof),
                Err(e) => Err(e.into()),
            }
        } else {
            print!("\n{}", self.prompt);
            io::stdout().flush()?;
            let mut line = String::new();
            if io::stdin().lock().read_line(&mut line)? == 0 {
                println!();
                return Ok(ChatInput::Eof);
            }
            Ok(ChatInput::Line(line))
        }
    }
}

pub fn print_chat_info(msg: &str) {
    let st = Style::detect();
    println!("  {}", st.dim(msg));
}

pub fn print_chat_error(msg: &str) {
    let st = stderr_style();
    eprintln!("  {} {}", st.err("✗"), st.err(msg));
}

/// Streams engine `StreamEvent`s to the terminal with live animated status, thinking previews,
/// tool execution steps, and clean separation of answer text on `stdout`.
///
/// Status/spinner/steps go to `stderr` (only animated when `stderr` is a TTY) so piping
/// `stdout` (e.g. `namo chat "..." > out.md`) always produces pure answer text.
pub async fn render_terminal_turn(
    mut rx: mpsc::UnboundedReceiver<StreamEvent>,
    display_name: Option<String>,
    fallback_engine: String,
) -> (bool, Option<String>) {
    const SPINNER: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];

    let stderr_tty = io::stderr().is_terminal();
    let stdout_tty = io::stdout().is_terminal();
    let st_err = stderr_style();
    let st_out = Style::detect();

    let started = Instant::now();
    let mut tick = tokio::time::interval(Duration::from_millis(100));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    let mut frame: usize = 0;
    let mut spinner_visible = false;
    let mut status_text = "Thinking…".to_string();
    let mut active_step: Option<(String, String, Instant)> = None;
    let mut last_printed_thought = String::new();
    let mut printed_any_text = false;
    let mut saw_step_since_text = false;
    let mut model_name: Option<String> = None;
    let mut final_summary: Option<TurnSummary> = None;
    let mut completed_steps: usize = 0;
    let mut md_writer = StreamCodeWriter::new(st_out);

    let clear_spinner = |visible: &mut bool| {
        if *visible && stderr_tty {
            eprint!("\r\x1b[2K");
            let _ = io::stderr().flush();
            *visible = false;
        }
    };

    let draw_spinner = |visible: &mut bool, frame_idx: usize, label: &str, elapsed: Duration| {
        if !stderr_tty {
            return;
        }
        let spin = SPINNER[frame_idx % SPINNER.len()];
        let dur = format_terminal_duration(elapsed.as_millis() as u64);
        let short_label = truncate_single_line(label, 72);
        eprint!(
            "\r\x1b[2K  {} {} {}",
            st_err.cyan(spin),
            st_err.dim(&short_label),
            st_err.dim(&format!("({dur})"))
        );
        let _ = io::stderr().flush();
        *visible = true;
    };

    draw_spinner(&mut spinner_visible, frame, &status_text, started.elapsed());

    loop {
        tokio::select! {
            _ = tick.tick(), if stderr_tty && !printed_any_text || active_step.is_some() => {
                frame = frame.wrapping_add(1);
                if !printed_any_text || active_step.is_some() {
                    draw_spinner(&mut spinner_visible, frame, &status_text, started.elapsed());
                }
            }
            maybe_ev = rx.recv() => {
                let Some(ev) = maybe_ev else {
                    break;
                };
                match ev {
                    StreamEvent::Init { model, .. } => {
                        if let Some(m) = model {
                            model_name = Some(m.clone());
                            if active_step.is_none() && !printed_any_text {
                                status_text = format!("Thinking ({m})…");
                                draw_spinner(&mut spinner_visible, frame, &status_text, started.elapsed());
                            }
                        }
                    }
                    StreamEvent::Thinking(thought) => {
                        let clean = truncate_single_line(thought.trim(), 96);
                        if !clean.is_empty() && clean != last_printed_thought {
                            clear_spinner(&mut spinner_visible);
                            if stderr_tty {
                                eprintln!("  {} {}", st_err.dim("💭"), st_err.dim(&clean));
                            }
                            last_printed_thought = clean.clone();
                            status_text = format!("Thinking: {clean}");
                            draw_spinner(&mut spinner_visible, frame, &status_text, started.elapsed());
                        }
                    }
                    StreamEvent::ToolStep(step) => {
                        md_writer.flush();
                        handle_terminal_step(
                            step,
                            stderr_tty,
                            st_err,
                            &mut spinner_visible,
                            &mut active_step,
                            &mut status_text,
                            &mut completed_steps,
                            &mut saw_step_since_text,
                            printed_any_text,
                        );
                        if active_step.is_some() {
                            draw_spinner(&mut spinner_visible, frame, &status_text, started.elapsed());
                        }
                    }
                    StreamEvent::TextDelta(delta) => {
                        if delta.is_empty() {
                            continue;
                        }
                        clear_spinner(&mut spinner_visible);
                        if let Some((name, summary, _)) = active_step.take() {
                            if stderr_tty {
                                print_step_line(st_err, "✓", &name, &summary, None);
                            }
                            completed_steps += 1;
                        }
                        if !printed_any_text {
                            if stdout_tty
                                && let Some(name) = &display_name
                            {
                                println!("\n{}", st_out.accent(name));
                            }
                            printed_any_text = true;
                        } else if saw_step_since_text {
                            println!();
                        }
                        saw_step_since_text = false;
                        md_writer.push(&delta);
                        let _ = io::stdout().flush();
                    }
                    StreamEvent::Done(summary) => {
                        final_summary = Some(summary);
                        break;
                    }
                    StreamEvent::Error(err) => {
                        clear_spinner(&mut spinner_visible);
                        if stderr_tty {
                            eprintln!("  {} {}", st_err.err("✗"), st_err.err(&err));
                        }
                        break;
                    }
                }
            }
        }
    }

    clear_spinner(&mut spinner_visible);
    if let Some((name, summary, step_start)) = active_step.take() {
        if stderr_tty {
            print_step_line(
                st_err,
                "✓",
                &name,
                &summary,
                Some(step_start.elapsed().as_millis() as u64),
            );
        }
        completed_steps += 1;
    }

    if let Some(summary) = final_summary {
        if !printed_any_text && !summary.text.is_empty() {
            if stdout_tty
                && let Some(name) = &display_name
            {
                println!("\n{}", st_out.accent(name));
            }
            md_writer.push(&summary.text);
            printed_any_text = true;
        }
        md_writer.finish();
        if printed_any_text {
            let _ = io::stdout().flush();
        }
        if stderr_tty {
            let label = summary
                .model
                .or_else(|| model_name.clone())
                .unwrap_or(fallback_engine);
            let step_count = summary.steps.len().max(completed_steps);
            let mut meta = vec![
                label,
                format_terminal_duration(summary.duration_ms.max(started.elapsed().as_millis() as u64)),
            ];
            if let Some(tok) = summary.tokens
                && tok > 0
            {
                meta.push(format_terminal_tokens(tok));
            }
            if step_count > 0 {
                meta.push(format!(
                    "{step_count} {}",
                    if step_count == 1 { "step" } else { "steps" }
                ));
            }
            eprintln!("  {} {}", st_err.ok("✓"), st_err.dim(&meta.join(" · ")));
        }
    } else if printed_any_text {
        md_writer.finish();
        let _ = io::stdout().flush();
    }

    (printed_any_text, model_name)
}

/// Zero-dependency streaming Markdown code-block highlighter for TTY stdout.
/// Passes raw text untouched when color is disabled (e.g., piped stdout or `NO_COLOR`).
struct StreamCodeWriter {
    st: Style,
    in_code: bool,
    code_lang: String,
    buf: String,
    ended_with_newline: bool,
    wrote_anything: bool,
}

impl StreamCodeWriter {
    fn new(st: Style) -> Self {
        Self {
            st,
            in_code: false,
            code_lang: String::new(),
            buf: String::new(),
            ended_with_newline: true,
            wrote_anything: false,
        }
    }

    fn push(&mut self, chunk: &str) {
        if chunk.is_empty() {
            return;
        }
        self.wrote_anything = true;
        if !self.st.color {
            print!("{chunk}");
            self.ended_with_newline = chunk.ends_with('\n');
            return;
        }
        self.buf.push_str(chunk);
        while let Some(nl) = self.buf.find('\n') {
            let line = self.buf[..nl].trim_end_matches('\r').to_string();
            self.buf.drain(..=nl);
            self.emit_line(&line, true);
        }
    }

    fn flush(&mut self) {
        if !self.st.color || self.buf.is_empty() {
            return;
        }
        let rem = std::mem::take(&mut self.buf);
        self.emit_line(rem.trim_end_matches('\r'), false);
    }

    fn finish(&mut self) {
        self.flush();
        if self.in_code && self.st.color {
            println!("  {}", self.st.dim("────"));
            self.in_code = false;
            self.ended_with_newline = true;
        }
        if self.wrote_anything && !self.ended_with_newline {
            println!();
            self.ended_with_newline = true;
        }
    }

    fn emit_line(&mut self, line: &str, with_newline: bool) {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("```") {
            if !self.in_code {
                self.in_code = true;
                self.code_lang = rest.trim().to_ascii_lowercase();
                let header = if self.code_lang.is_empty() {
                    "────".to_string()
                } else {
                    format!("── {} ──", self.code_lang)
                };
                println!("  {}", self.st.dim(&header));
            } else {
                self.in_code = false;
                self.code_lang.clear();
                println!("  {}", self.st.dim("────"));
            }
            self.ended_with_newline = true;
            return;
        }
        let rendered = if self.in_code {
            format!(
                "  {} {}",
                self.st.dim("│"),
                highlight_code_line(line, &self.code_lang, self.st)
            )
        } else {
            line.to_string()
        };
        if with_newline {
            println!("{rendered}");
            self.ended_with_newline = true;
        } else {
            print!("{rendered}");
            self.ended_with_newline = false;
        }
    }
}

fn highlight_code_line(line: &str, lang: &str, st: Style) -> String {
    const KEYWORDS: &[&str] = &[
        "const", "let", "var", "function", "return", "if", "else", "for", "while", "loop",
        "match", "switch", "case", "break", "continue", "async", "await", "fn", "pub", "struct",
        "enum", "impl", "trait", "type", "use", "mod", "mut", "ref", "where", "move", "def",
        "class", "import", "from", "export", "default", "new", "try", "catch", "throw", "finally",
        "true", "false", "null", "None", "Some", "Ok", "Err", "nil", "self", "Self", "this", "in",
        "of", "as", "package", "func", "go", "defer", "chan", "select", "echo", "local", "then",
        "fi", "do", "done", "and", "or", "not", "is", "lambda", "with", "yield", "raise", "pass",
    ];
    const BUILTINS: &[&str] = &[
        "String", "Vec", "Option", "Result", "Set", "Map", "Promise", "Array", "Object",
        "console", "JSON", "Math", "Error", "usize", "isize", "u8", "u16", "u32", "u64", "i32",
        "i64", "f64", "bool", "str", "int", "float", "dict", "list", "tuple", "print", "println",
    ];

    let hash_comments = matches!(
        lang,
        "py" | "python" | "sh" | "bash" | "zsh" | "shell" | "yaml" | "yml" | "toml" | "rb" | "ruby" | ""
    );
    let chars: Vec<char> = line.chars().collect();
    let n = chars.len();
    let mut out = String::with_capacity(line.len() + 32);
    let mut i = 0;

    while i < n {
        let ch = chars[i];
        // Line comments: `// ...` or `# ...` (for hash-comment languages at line start / after space)
        if ch == '/' && i + 1 < n && chars[i + 1] == '/' {
            let rest: String = chars[i..].iter().collect();
            out.push_str(&st.dim(&rest));
            break;
        }
        if hash_comments && ch == '#' && (i == 0 || chars[i - 1].is_whitespace()) {
            let rest: String = chars[i..].iter().collect();
            out.push_str(&st.dim(&rest));
            break;
        }
        // Quoted strings: "...", '...', `...`
        if ch == '"' || ch == '\'' || ch == '`' {
            let quote = ch;
            let start = i;
            i += 1;
            while i < n {
                if chars[i] == '\\' && i + 1 < n {
                    i += 2;
                    continue;
                }
                if chars[i] == quote {
                    i += 1;
                    break;
                }
                i += 1;
            }
            let lit: String = chars[start..i].iter().collect();
            out.push_str(&st.ok(&lit));
            continue;
        }
        // Numbers (standalone literals)
        if ch.is_ascii_digit() && (i == 0 || !(chars[i - 1].is_ascii_alphanumeric() || chars[i - 1] == '_')) {
            let start = i;
            i += 1;
            while i < n && (chars[i].is_ascii_hexdigit() || matches!(chars[i], '.' | '_' | 'x' | 'X')) {
                i += 1;
            }
            let num: String = chars[start..i].iter().collect();
            out.push_str(&st.warn(&num));
            continue;
        }
        // Identifiers / keywords / builtins
        if ch.is_ascii_alphabetic() || ch == '_' {
            let start = i;
            i += 1;
            while i < n && (chars[i].is_ascii_alphanumeric() || chars[i] == '_') {
                i += 1;
            }
            let word: String = chars[start..i].iter().collect();
            if KEYWORDS.contains(&word.as_str()) {
                out.push_str(&st.magenta(&word));
            } else if BUILTINS.contains(&word.as_str()) {
                out.push_str(&st.cyan(&word));
            } else {
                out.push_str(&word);
            }
            continue;
        }
        out.push(ch);
        i += 1;
    }
    out
}

#[allow(clippy::too_many_arguments)]
fn handle_terminal_step(
    step: ToolStepInfo,
    stderr_tty: bool,
    st_err: Style,
    spinner_visible: &mut bool,
    active_step: &mut Option<(String, String, Instant)>,
    status_text: &mut String,
    completed_steps: &mut usize,
    saw_step_since_text: &mut bool,
    printed_any_text: bool,
) {
    let summary = truncate_single_line(step.summary.trim(), 72);
    if !step.done {
        // Flush any previously active step that didn't send an explicit done event
        if let Some((prev_name, prev_sum, prev_start)) = active_step.take() {
            if *spinner_visible && stderr_tty {
                eprint!("\r\x1b[2K");
                *spinner_visible = false;
            }
            if stderr_tty {
                print_step_line(
                    st_err,
                    "✓",
                    &prev_name,
                    &prev_sum,
                    Some(prev_start.elapsed().as_millis() as u64),
                );
            }
            *completed_steps += 1;
        }
        if printed_any_text && !*saw_step_since_text {
            println!();
        }
        *saw_step_since_text = true;
        *status_text = if summary.is_empty() {
            format!("Running {}…", step.name)
        } else {
            format!("{}  {}", step.name, summary)
        };
        *active_step = Some((step.name, summary, Instant::now()));
    } else {
        let dur_ms = step.duration_ms.or_else(|| {
            active_step
                .as_ref()
                .filter(|(n, _, _)| n == &step.name)
                .map(|(_, _, t)| t.elapsed().as_millis() as u64)
        });
        if active_step
            .as_ref()
            .is_some_and(|(n, _, _)| n == &step.name)
        {
            *active_step = None;
        }
        if *spinner_visible && stderr_tty {
            eprint!("\r\x1b[2K");
            let _ = io::stderr().flush();
            *spinner_visible = false;
        }
        if printed_any_text && !*saw_step_since_text {
            println!();
        }
        *saw_step_since_text = true;
        if stderr_tty {
            print_step_line(st_err, "✓", &step.name, &summary, dur_ms);
        }
        *completed_steps += 1;
        *status_text = "Thinking…".to_string();
    }
}

fn print_step_line(st: Style, icon: &str, name: &str, summary: &str, duration_ms: Option<u64>) {
    let dur = duration_ms
        .filter(|&d| d > 0)
        .map(|d| format!(" ({})", format_terminal_duration(d)))
        .unwrap_or_default();
    if summary.is_empty() {
        eprintln!("  {} {}{}", st.ok(icon), st.bold(name), st.dim(&dur));
    } else {
        eprintln!(
            "  {} {}  {}{}",
            st.ok(icon),
            st.bold(name),
            st.dim(summary),
            st.dim(&dur)
        );
    }
}

fn truncate_single_line(s: &str, max_chars: usize) -> String {
    let collapsed: String = s
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    if collapsed.chars().count() <= max_chars {
        collapsed
    } else {
        let head: String = collapsed.chars().take(max_chars.saturating_sub(1)).collect();
        format!("{head}…")
    }
}

fn format_terminal_duration(ms: u64) -> String {
    if ms < 1000 {
        format!("{ms}ms")
    } else if ms < 60_000 {
        format!("{:.1}s", ms as f64 / 1000.0)
    } else {
        let secs = ms / 1000;
        format!("{}m{}s", secs / 60, secs % 60)
    }
}

fn format_terminal_tokens(t: u64) -> String {
    if t >= 1000 {
        format!("{:.1}k tok", t as f64 / 1000.0)
    } else {
        format!("{t} tok")
    }
}

const BANNER_LINES: [&str; 4] = [
    "  █▄  █  ▄▀▀▄  █▄ ▄█  ▄▀▀▄",
    "  █ ▀▄█  █▄▄█  █ ▀ █  █  █",
    "  █   █  █  █  █   █  ▀▄▄▀",
    "",
];

fn print_banner(st: Style) {
    println!();
    for line in &BANNER_LINES[..3] {
        println!("{}", st.accent(line));
    }
    println!(
        "  {}  {}",
        st.bold(&format!("Namo v{}", env!("CARGO_PKG_VERSION"))),
        st.dim("Rust local AI assistant & adaptive Feishu/Lark daemon")
    );
    println!();
}

/// Prints a concise, zero-latency summary welcome screen when `namo` is invoked without subcommands.
pub async fn print_welcome() -> Result<()> {
    let st = Style::detect();
    print_banner(st);

    let engines = probe_engines();
    let eng_summary = format_engines_inline(&engines, st);
    println!("  {}  {}", st.dim("Engines "), eng_summary);

    let resolved = resolve_agent_dir(None)
        .ok()
        .and_then(|d| AgentBundle::load(&d).ok());

    if let Some(bundle) = resolved {
        let daemon_running = tokio::time::timeout(
            Duration::from_millis(200),
            send_ipc(&bundle.ipc_socket, &IpcRequest::Ping),
        )
        .await
        .ok()
        .and_then(|r| r.ok())
        .map(|r| r.ok)
        .unwrap_or(false);

        let (waits, crons, quarantined) = Store::open(&bundle.db_path)
            .map(|db| {
                (
                    db.list_waits(true).map(|v| v.len()).unwrap_or(0),
                    db.list_crons().map(|v| v.len()).unwrap_or(0),
                    db.list_quarantine(false).map(|v| v.len()).unwrap_or(0),
                )
            })
            .unwrap_or((0, 0, 0));

        let summary_meta = if bundle.is_orca_mode() {
            format!(
                "(id={}, mode=orca, launch={})",
                bundle.config.agent.id,
                bundle.config.orca.launch.as_str()
            )
        } else if bundle.is_orca_hub_mode() {
            let card_desc = bundle
                .config
                .feishu
                .as_ref()
                .map(|f| format!("{}/{}", f.card.mode, f.card.theme))
                .unwrap_or_else(|| "none".into());
            format!(
                "(id={}, mode=orca-hub, launch={}, card={})",
                bundle.config.agent.id,
                bundle.config.orca.launch.as_str(),
                card_desc
            )
        } else {
            let card_desc = bundle
                .config
                .feishu
                .as_ref()
                .map(|f| format!("{}/{}", f.card.mode, f.card.theme))
                .unwrap_or_else(|| "none".into());
            format!(
                "(id={}, engine={}, card={})",
                bundle.config.agent.id, bundle.config.agent.engine, card_desc
            )
        };

        println!(
            "  {}  {} {}",
            st.dim("Agent   "),
            st.bold(&bundle.config.agent.display_name),
            st.dim(&summary_meta)
        );
        let status_badge = if daemon_running {
            st.ok("● running")
        } else {
            st.warn("○ stopped")
        };
        let daemon_detail = if bundle.is_orca_mode() {
            "· Feishu handed off to Orca".to_string()
        } else if bundle.is_orca_hub_mode() {
            format!("· Orca Hub router · {quarantined} inbox")
        } else {
            format!("· {crons} cron · {waits} pending wait · {quarantined} inbox")
        };
        println!(
            "  {}  {}  {}",
            st.dim("Daemon  "),
            status_badge,
            st.dim(&daemon_detail)
        );
        println!(
            "  {}  {}",
            st.dim("Path    "),
            st.dim(&bundle.dir.display().to_string())
        );

        println!();
        println!("  {}", st.bold("Next steps"));
        if daemon_running {
            println!("    {}  {}", st.cyan("namo chat             "), st.dim("Start local terminal chat"));
            println!("    {}  {}", st.cyan("namo cron list        "), st.dim("Inspect scheduled routines"));
            println!("    {}  {}", st.cyan("namo doctor           "), st.dim("Check engines, Feishu auth & DB"));
            println!("    {}  {}", st.cyan("namo service logs     "), st.dim("Tail background daemon logs"));
        } else {
            println!("    {}  {}", st.cyan("namo up               "), st.dim("Start daemon in foreground"));
            println!("    {}  {}", st.cyan("namo service install  "), st.dim("Run as background OS service"));
            println!("    {}  {}", st.cyan("namo chat             "), st.dim("Start local terminal chat"));
            println!("    {}  {}", st.cyan("namo doctor           "), st.dim("Self-check engines & Feishu auth"));
        }
    } else {
        let multi = discover_multiple_agents();
        if !multi.is_empty() {
            println!(
                "  {}  {} {}",
                st.dim("Agents  "),
                multi.join(", "),
                st.dim("(pass --dir <path> to select)")
            );
        } else {
            println!(
                "  {}  {}",
                st.dim("Agent   "),
                st.warn("not configured yet")
            );
        }

        let quick_eng = preferred_default_engine(&engines);
        let quick_run = format!("namo run {quick_eng} -- \"hi\"");
        println!();
        println!("  {}", st.bold("Quick start"));
        println!(
            "    {}  {}",
            st.cyan(&format!("{:<28}", "namo init")),
            st.dim("Guided setup (detects engines & Feishu bot)")
        );
        println!(
            "    {}  {}",
            st.cyan(&format!("{quick_run:<28}")),
            st.dim("Instant one-shot run without setup")
        );
        println!(
            "    {}  {}",
            st.cyan(&format!("{:<28}", "namo doctor")),
            st.dim("Check local engines and CLI tools")
        );
    }

    println!();
    println!("  {}", st.dim("Run `namo --help` for full command reference."));
    println!();
    Ok(())
}

fn format_engines_inline(engines: &[EngineProbe], st: Style) -> String {
    engines
        .iter()
        .map(|e| {
            if e.ok {
                format!("{} {}", e.name, st.ok("✓"))
            } else {
                st.dim(&format!("{} ✗", e.name))
            }
        })
        .collect::<Vec<_>>()
        .join(&st.dim("  ·  "))
}

fn discover_multiple_agents() -> Vec<String> {
    let Some(home) = dirs::home_dir() else {
        return Vec::new();
    };
    let root = home.join("namo-agents");
    let Ok(entries) = fs::read_dir(&root) else {
        return Vec::new();
    };
    let mut names: Vec<String> = entries
        .flatten()
        .filter(|e| e.path().join("agent.toml").exists())
        .filter_map(|e| e.file_name().to_str().map(String::from))
        .collect();
    names.sort();
    names
}

pub fn preferred_default_engine(engines: &[EngineProbe]) -> String {
    // Prefer commonly used installed engines in deterministic order
    for pref in ["codex", "claude", "agy", "opencode", "gemini"] {
        if engines.iter().any(|e| e.name == pref && e.ok) {
            return pref.to_string();
        }
    }
    if let Some(first_ok) = engines.iter().find(|e| e.ok) {
        return first_ok.name.clone();
    }
    "agy".to_string()
}

fn suggest_default_agent_dir() -> PathBuf {
    let base = dirs::home_dir()
        .map(|h| h.join("namo-agents"))
        .unwrap_or_else(|| PathBuf::from("namo-agents"));
    let first = base.join("namo");
    if !first.join("agent.toml").exists() {
        return first;
    }
    for n in 2..=99 {
        let cand = base.join(format!("agent-{n}"));
        if !cand.join("agent.toml").exists() {
            return cand;
        }
    }
    first
}

fn display_with_tilde(path: &Path) -> String {
    if let Some(home) = dirs::home_dir()
        && let Ok(rel) = path.strip_prefix(&home)
    {
        return format!("~/{}", rel.display());
    }
    path.display().to_string()
}

struct VerifiedBot {
    domain: &'static str,
    app_name: Option<String>,
}

async fn verify_feishu_creds(creds: &FeishuCredentials) -> Option<VerifiedBot> {
    for (domain, host) in [
        ("feishu", "https://open.feishu.cn"),
        ("lark", "https://open.larksuite.com"),
    ] {
        let api = FeishuApi::new(host, creds.clone());
        if let Ok(Ok(info)) = tokio::time::timeout(Duration::from_secs(5), api.get_bot_info()).await
        {
            let app_name = info
                .pointer("/bot/app_name")
                .and_then(|x| x.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(String::from);
            return Some(VerifiedBot { domain, app_name });
        }
    }
    None
}

fn load_existing_feishu_creds() -> Option<(PathBuf, FeishuCredentials)> {
    let path = namo_home().ok()?.join("feishu-creds.json");
    let raw = fs::read_to_string(&path).ok()?;
    let creds: FeishuCredentials = serde_json::from_str(&raw).ok()?;
    if creds.app_id.trim().is_empty() || creds.app_secret.trim().is_empty() {
        return None;
    }
    Some((path, creds))
}

fn save_feishu_creds(creds: &FeishuCredentials) -> Result<PathBuf> {
    let home = namo_home()?;
    fs::create_dir_all(&home)?;
    let path = home.join("feishu-creds.json");
    let payload = serde_json::to_string_pretty(&serde_json::json!({
        "app_id": creds.app_id.trim(),
        "app_secret": creds.app_secret.trim(),
    }))?;
    fs::write(&path, format!("{payload}\n"))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&path, fs::Permissions::from_mode(0o600));
    }
    Ok(path)
}

fn prompt_line(label: &str, default_val: Option<&str>) -> Result<String> {
    let st = Style::detect();
    match default_val {
        Some(def) if !def.is_empty() => {
            print!("  {} {}: ", st.bold(label), st.dim(&format!("[{def}]")));
        }
        _ => {
            print!("  {}: ", st.bold(label));
        }
    }
    io::stdout().flush()?;
    let mut buf = String::new();
    let n = io::stdin().lock().read_line(&mut buf)?;
    if n == 0 {
        return Ok(default_val.unwrap_or("").to_string());
    }
    let trimmed = buf.trim();
    if trimmed.is_empty() {
        Ok(default_val.unwrap_or("").to_string())
    } else {
        Ok(trimmed.to_string())
    }
}

fn prompt_secret(label: &str) -> Result<String> {
    let st = Style::detect();
    print!("  {}: ", st.bold(label));
    io::stdout().flush()?;
    let val = read_line_no_echo()?;
    println!();
    Ok(val.trim().to_string())
}

#[cfg(unix)]
fn read_line_no_echo() -> Result<String> {
    use std::os::unix::io::AsRawFd;
    let fd = io::stdin().as_raw_fd();
    let mut termios: libc::termios = unsafe { std::mem::zeroed() };
    let restored = if unsafe { libc::tcgetattr(fd, &mut termios) } == 0 {
        let orig = termios;
        termios.c_lflag &= !libc::ECHO;
        let _ = unsafe { libc::tcsetattr(fd, libc::TCSANOW, &termios) };
        Some(orig)
    } else {
        None
    };

    struct RestoreGuard {
        fd: libc::c_int,
        orig: Option<libc::termios>,
    }
    impl Drop for RestoreGuard {
        fn drop(&mut self) {
            if let Some(orig) = self.orig {
                unsafe {
                    libc::tcsetattr(self.fd, libc::TCSANOW, &orig);
                }
            }
        }
    }
    let _guard = RestoreGuard { fd, orig: restored };

    let mut buf = String::new();
    io::stdin().lock().read_line(&mut buf)?;
    Ok(buf)
}

#[cfg(not(unix))]
fn read_line_no_echo() -> Result<String> {
    let mut buf = String::new();
    io::stdin().lock().read_line(&mut buf)?;
    Ok(buf)
}

fn parse_engine_choice(input: &str, installed: &[&EngineProbe]) -> String {
    let trimmed = input.trim();
    if let Ok(idx) = trimmed.parse::<usize>()
        && idx >= 1
        && idx <= installed.len()
    {
        return installed[idx - 1].name.clone();
    }
    trimmed.to_string()
}

fn parse_allow_users_csv(raw: &str) -> Vec<String> {
    raw.split([',', ' ', '\t'])
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from)
        .collect()
}

fn escape_toml_string(s: &str) -> String {
    s.replace('\\', "\\\\").replace('"', "\\\"")
}

/// Interactive (when attached to TTY without `--yes`) or automated agent bundle initializer.
pub async fn run_init(opts: InitOptions) -> Result<()> {
    let st = Style::detect();
    let interactive = !opts.yes && io::stdin().is_terminal() && io::stdout().is_terminal();

    let engines = probe_engines();
    let installed: Vec<&EngineProbe> = engines.iter().filter(|e| e.ok).collect();
    let auto_engine = preferred_default_engine(&engines);

    if interactive {
        print_banner(st);
        println!(
            "  {}  {}",
            st.dim("Detected"),
            format_engines_inline(&engines, st)
        );
        println!();
    }

    // 1. Target directory
    let target = if let Some(d) = opts.dir {
        expand_tilde(&d.to_string_lossy())
    } else {
        let suggested = suggest_default_agent_dir();
        if interactive {
            let def = display_with_tilde(&suggested);
            let chosen = prompt_line("Agent directory", Some(&def))?;
            expand_tilde(&chosen)
        } else {
            suggested
        }
    };

    let toml_path = target.join("agent.toml");
    if toml_path.exists() {
        bail!("{} already exists", toml_path.display());
    }

    let mode = opts.mode.unwrap_or(AgentMode::Native);

    // 2. Engine selection (skipped when Orca owns agent execution)
    let engine = if mode.uses_orca() {
        opts.engine.unwrap_or(auto_engine)
    } else if let Some(e) = opts.engine {
        e
    } else if interactive {
        if !installed.is_empty() {
            let choices = installed
                .iter()
                .enumerate()
                .map(|(i, e)| format!("[{}] {}", i + 1, e.name))
                .collect::<Vec<_>>()
                .join("  ");
            println!("  {}  {}", st.dim("Engines "), choices);
        }
        let ans = prompt_line("Default engine (number or name)", Some(&auto_engine))?;
        parse_engine_choice(&ans, &installed)
    } else {
        auto_engine
    };

    // 3. Feishu credentials auto-detection & optional one-time setup
    let mut feishu_domain = "feishu";
    let mut detected_bot_name: Option<String> = None;

    if let Some((cred_path, creds)) = load_existing_feishu_creds() {
        if let Some(bot) = verify_feishu_creds(&creds).await {
            feishu_domain = bot.domain;
            detected_bot_name = bot.app_name.clone();
            if interactive {
                let bot_desc = bot
                    .app_name
                    .as_deref()
                    .map(|n| format!("Bot: {n}, domain: {}", bot.domain))
                    .unwrap_or_else(|| format!("domain: {}", bot.domain));
                println!(
                    "  {}  {} {}",
                    st.ok("✓ Feishu"),
                    display_with_tilde(&cred_path),
                    st.dim(&format!("({bot_desc})"))
                );
            }
        } else if interactive {
            println!(
                "  {}  {} {}",
                st.warn("! Feishu"),
                display_with_tilde(&cred_path),
                st.dim("(found, could not verify right now — will reuse)")
            );
        }
    } else if interactive {
        println!(
            "  {}",
            st.dim("Feishu credentials (~/.namo/feishu-creds.json) not found yet.")
        );
        let app_id = prompt_line("Feishu App ID (cli_..., Enter to skip)", None)?;
        if !app_id.is_empty() {
            let app_secret = prompt_secret("Feishu App Secret (hidden)")?;
            if !app_secret.is_empty() {
                let creds = FeishuCredentials {
                    app_id,
                    app_secret,
                    verification_token: None,
                };
                let saved = save_feishu_creds(&creds)?;
                if let Some(bot) = verify_feishu_creds(&creds).await {
                    feishu_domain = bot.domain;
                    detected_bot_name = bot.app_name.clone();
                    let label = bot.app_name.as_deref().unwrap_or("connected");
                    println!(
                        "  {}  saved {} {}",
                        st.ok("✓ Feishu"),
                        display_with_tilde(&saved),
                        st.dim(&format!("({label}, {})", bot.domain))
                    );
                } else {
                    println!(
                        "  {}  saved {} {}",
                        st.warn("! Feishu"),
                        display_with_tilde(&saved),
                        st.dim("(verification failed — check app_id/app_secret or permissions)")
                    );
                }
            }
        }
    }

    // 4. Display name (defaults to verified Feishu bot name or "Namo")
    let default_name = detected_bot_name.as_deref().unwrap_or("Namo");
    let display_name = if let Some(n) = opts.name {
        n
    } else if interactive {
        prompt_line("Display name on Feishu cards", Some(default_name))?
    } else {
        default_name.to_string()
    };

    // 5. Optional allow_users (native / orca-hub modes; Orca manages its own Who-can-ask list)
    let allow_users = if mode == AgentMode::Orca || !opts.allow_users.is_empty() {
        opts.allow_users
    } else if interactive {
        let raw = prompt_line(
            "Allowed Feishu open_id (ou_..., Enter to skip & use `namo inbox`)",
            None,
        )?;
        parse_allow_users_csv(&raw)
    } else {
        Vec::new()
    };

    let agent_id = opts
        .id
        .or_else(|| target.file_name().map(|s| s.to_string_lossy().to_string()))
        .unwrap_or_else(|| "namo-agent".into());

    write_agent_bundle(
        &target,
        &agent_id,
        mode,
        &display_name,
        &engine,
        feishu_domain,
        &allow_users,
    )?;

    let shown_dir = display_with_tilde(&target);
    println!();
    println!(
        "  {} Initialized Namo v{} agent bundle at {}",
        st.ok("✓"),
        env!("CARGO_PKG_VERSION"),
        st.bold(&shown_dir)
    );
    if mode == AgentMode::Orca {
        println!(
            "    {}  id={} · mode=orca · launch=serve (attach-first)",
            st.dim("config"),
            agent_id,
        );
    } else if mode == AgentMode::OrcaHub {
        println!(
            "    {}  id={} · mode=orca-hub · launch=serve (attach-first) · allow_users={}",
            st.dim("config"),
            agent_id,
            if allow_users.is_empty() {
                "none (quarantine_unknown=true)".to_string()
            } else {
                allow_users.join(", ")
            }
        );
    } else {
        println!(
            "    {}  id={} · mode=native · engine={} · allow_users={}",
            st.dim("config"),
            agent_id,
            engine,
            if allow_users.is_empty() {
                "none (quarantine_unknown=true)".to_string()
            } else {
                allow_users.join(", ")
            }
        );
    }
    let cmd_doctor = format!("namo doctor --dir {shown_dir}");
    let cmd_up = format!("namo up --dir {shown_dir}");
    let cmd_svc = format!("namo service install --dir {shown_dir}");
    let col_w = cmd_doctor.len().max(cmd_up.len()).max(cmd_svc.len());
    println!();
    println!("  {}", st.bold("Next steps"));
    println!("    {}  {}", st.cyan(&format!("{cmd_doctor:<col_w$}")), st.dim("Verify engines & Feishu connection"));
    println!("    {}  {}", st.cyan(&format!("{cmd_up:<col_w$}")), st.dim("Start foreground daemon"));
    println!("    {}  {}", st.cyan(&format!("{cmd_svc:<col_w$}")), st.dim("Run in background on login"));
    if mode != AgentMode::Orca && allow_users.is_empty() {
        println!(
            "    {}",
            st.dim("Tip: send a DM to your bot and run `namo inbox` to inspect/release your open_id.")
        );
    }
    println!();
    Ok(())
}

fn write_agent_bundle(
    target: &Path,
    agent_id: &str,
    mode: AgentMode,
    display_name: &str,
    engine: &str,
    feishu_domain: &str,
    allow_users: &[String],
) -> Result<()> {
    fs::create_dir_all(target.join("memory"))
        .with_context(|| format!("failed to create {}", target.join("memory").display()))?;
    fs::create_dir_all(target.join("assets"))
        .with_context(|| format!("failed to create {}", target.join("assets").display()))?;

    let toml_path = target.join("agent.toml");
    let allow_list = allow_users
        .iter()
        .map(|u| format!("\"{}\"", escape_toml_string(u)))
        .collect::<Vec<_>>()
        .join(", ");

    let toml = if mode == AgentMode::Orca {
        format!(
            r#"[agent]
id = "{agent_id}"
display_name = "{display_name}"
# "native" (Namo engines/memory) | "orca-hub" (Namo Feishu hub -> Orca sessions/bots) | "orca" (1:1 handoff to Orca)
mode = "orca"

[feishu]
credentials = "~/.namo/feishu-creds.json"
domain = "{feishu_domain}"

[orca]
# Always attaches to any running Orca (Orca.app or `orca serve`) first.
# If neither is running: "serve" (default) | "desktop" | "none"
launch = "serve"
# Disconnect Orca's Feishu WS when `namo up` stops or switches back to mode = "native"
disconnect_on_stop = true
# Optional: bind to an existing Orca Bot ID (leave omitted to match by app_id/name or auto-create)
# bot_id = ""
# Optional: Orca agent when auto-creating a bot ("codex" | "claude" | "antigravity" | ...)
# bot_agent = "codex"
# Optional: isolate Orca userData directory (leave omitted to share Orca.app's default profile)
# user_data_path = ""
"#,
            agent_id = escape_toml_string(agent_id),
            display_name = escape_toml_string(display_name),
            feishu_domain = escape_toml_string(feishu_domain),
        )
    } else if mode == AgentMode::OrcaHub {
        format!(
            r#"[agent]
id = "{agent_id}"
display_name = "{display_name}"
# "native" (Namo engines/memory) | "orca-hub" (Namo Feishu hub -> Orca sessions/bots) | "orca" (1:1 handoff to Orca)
mode = "orca-hub"
concurrency = 4

[access]
allow_users = [{allow_list}]
allow_chats = []
allow_all = false
require_mention_in_group = true
quarantine_unknown = true

[feishu]
credentials = "~/.namo/feishu-creds.json"
domain = "{feishu_domain}"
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
avatar_size = 56

[orca]
# Always attaches to any running Orca (Orca.app or `orca serve`) first.
# If neither is running: "serve" (default) | "desktop" | "none"
launch = "serve"
# Optional: default agent when running `/new <project>` in Feishu ("codex" | "claude" | "gemini" | "opencode")
# bot_agent = "codex"
"#,
            agent_id = escape_toml_string(agent_id),
            display_name = escape_toml_string(display_name),
            feishu_domain = escape_toml_string(feishu_domain),
        )
    } else {
        format!(
            r#"[agent]
id = "{agent_id}"
display_name = "{display_name}"
mode = "native"
persona = "agent.md"
engine = "{engine}"
warm_session = true
concurrency = 4
memory_dir = "memory"

[access]
allow_users = [{allow_list}]
allow_chats = []
allow_all = false
require_mention_in_group = true
quarantine_unknown = true

[feishu]
credentials = "~/.namo/feishu-creds.json"
domain = "{feishu_domain}"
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
avatar_size = 56
# Optional per-state avatars (upload via `namo card upload-image <file>`)
# avatar_working = "img_v3_..."
# avatar_done = "img_v3_..."
# avatar_error = "img_v3_..."
"#,
            agent_id = escape_toml_string(agent_id),
            display_name = escape_toml_string(display_name),
            engine = escape_toml_string(engine),
            feishu_domain = escape_toml_string(feishu_domain),
        )
    };
    fs::write(&toml_path, toml)?;

    let md_path = target.join("agent.md");
    if !md_path.exists() {
        fs::write(
            &md_path,
            format!(
                "# {display_name}\n\nYou are {display_name}, a local AI assistant powered by Namo v2.\n\n\
                 ## Guidelines\n- Reply concisely, conclusion first.\n\
                 - Confirm before destructive operations.\n"
            ),
        )?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::AgentConfig;

    #[test]
    fn preferred_default_engine_picks_installed_engine() {
        let probes = vec![
            EngineProbe { name: "agy".into(), ok: false, path: None },
            EngineProbe { name: "claude".into(), ok: true, path: Some("/bin/claude".into()) },
            EngineProbe { name: "codex".into(), ok: false, path: None },
        ];
        assert_eq!(preferred_default_engine(&probes), "claude");

        let none_ok = vec![EngineProbe { name: "codex".into(), ok: false, path: None }];
        assert_eq!(preferred_default_engine(&none_ok), "agy");
    }

    #[test]
    fn parse_engine_choice_accepts_index_or_name() {
        let p1 = EngineProbe { name: "codex".into(), ok: true, path: Some("/bin/codex".into()) };
        let p2 = EngineProbe { name: "claude".into(), ok: true, path: Some("/bin/claude".into()) };
        let installed = vec![&p1, &p2];
        assert_eq!(parse_engine_choice("1", &installed), "codex");
        assert_eq!(parse_engine_choice("2", &installed), "claude");
        assert_eq!(parse_engine_choice("gemini", &installed), "gemini");
    }

    #[test]
    fn write_agent_bundle_produces_valid_toml_and_persona() {
        let tmp = tempfile::tempdir().unwrap();
        let target = tmp.path().join("demo");
        write_agent_bundle(
            &target,
            "demo",
            AgentMode::Native,
            "🦊 Demo",
            "codex",
            "feishu",
            &["ou_123".into(), "ou_456".into()],
        )
        .unwrap();

        assert!(target.join("memory").is_dir());
        assert!(target.join("assets").is_dir());
        assert!(target.join("agent.md").is_file());

        let raw = fs::read_to_string(target.join("agent.toml")).unwrap();
        let cfg: AgentConfig = toml::from_str(&raw).unwrap();
        assert_eq!(cfg.agent.id, "demo");
        assert_eq!(cfg.agent.mode, AgentMode::Native);
        assert_eq!(cfg.agent.display_name, "🦊 Demo");
        assert_eq!(cfg.agent.engine, "codex");
        assert_eq!(cfg.access.allow_users, vec!["ou_123", "ou_456"]);
        assert_eq!(cfg.feishu.unwrap().card.avatar_size, 56);
    }

    #[test]
    fn write_agent_bundle_supports_orca_mode() {
        let tmp = tempfile::tempdir().unwrap();
        let target = tmp.path().join("orca-entry");
        write_agent_bundle(
            &target,
            "mimi",
            AgentMode::Orca,
            "🍯 MiMi",
            "codex",
            "feishu",
            &[],
        )
        .unwrap();

        let raw = fs::read_to_string(target.join("agent.toml")).unwrap();
        let cfg: AgentConfig = toml::from_str(&raw).unwrap();
        assert_eq!(cfg.agent.mode, AgentMode::Orca);
        assert_eq!(cfg.orca.launch, crate::config::OrcaLaunchPolicy::Serve);
        assert!(cfg.orca.disconnect_on_stop);

        let hub_target = tmp.path().join("orca-hub-entry");
        write_agent_bundle(
            &hub_target,
            "namo-hub",
            AgentMode::OrcaHub,
            "🦊 Namo",
            "codex",
            "feishu",
            &["ou_123".into()],
        )
        .unwrap();
        let hub_raw = fs::read_to_string(hub_target.join("agent.toml")).unwrap();
        let hub_cfg: AgentConfig = toml::from_str(&hub_raw).unwrap();
        assert_eq!(hub_cfg.agent.mode, AgentMode::OrcaHub);
        assert_eq!(hub_cfg.access.allow_users, vec!["ou_123"]);
        assert_eq!(hub_cfg.feishu.unwrap().card.theme, "auto");
        assert_eq!(hub_cfg.orca.launch, crate::config::OrcaLaunchPolicy::Serve);
    }

    #[test]
    fn terminal_format_helpers_stay_compact_and_utf8_safe() {
        assert_eq!(truncate_single_line("第一行\n  第二行\t第三行", 20), "第一行 第二行 第三行");
        assert_eq!(truncate_single_line("一二三四五六", 5), "一二三四…");
        assert_eq!(format_terminal_duration(450), "450ms");
        assert_eq!(format_terminal_duration(2350), "2.4s");
        assert_eq!(format_terminal_duration(125_000), "2m5s");
        assert_eq!(format_terminal_tokens(640), "640 tok");
        assert_eq!(format_terminal_tokens(1520), "1.5k tok");
    }

    #[test]
    fn code_highlighter_styles_keywords_strings_numbers_and_comments_utf8_safely() {
        let st = Style { color: true };
        let line = "const arr = [1, 2, '你好']; // 去重注释";
        let hi = highlight_code_line(line, "js", st);
        assert!(hi.contains("\x1b[35mconst\x1b[0m"));
        assert!(hi.contains("\x1b[33m1\x1b[0m"));
        assert!(hi.contains("\x1b[32m'你好'\x1b[0m"));
        assert!(hi.contains("\x1b[2m// 去重注释\x1b[0m"));

        // Plain mode emits unmodified source
        let plain = highlight_code_line(line, "js", Style { color: false });
        assert_eq!(plain, line);
    }
}
