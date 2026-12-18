use anyhow::{Context, Result, bail};
use portable_pty::{CommandBuilder, PtySize, native_pty_system};
use std::io::Read;
use std::process::Stdio;
use std::time::Instant;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::Command;
use tokio::sync::mpsc;

use super::{ResolvedEngine, StreamEvent, TurnRequest, TurnSummary, compose_prompt};

pub async fn run_oneshot(
    engine: &ResolvedEngine,
    req: TurnRequest,
    tx: mpsc::UnboundedSender<StreamEvent>,
) -> Result<TurnSummary> {
    let started = Instant::now();
    let prompt = compose_prompt(
        req.system_prompt.as_deref(),
        &req.prompt,
        req.session_id.is_some(),
    );

    let mut cmd = Command::new(&engine.command);
    cmd.kill_on_drop(true);
    cmd.current_dir(&req.workdir);

    let mut injected = false;
    for arg in &engine.args {
        if arg.contains("{prompt}") {
            cmd.arg(arg.replace("{prompt}", &prompt));
            injected = true;
        } else {
            cmd.arg(arg);
        }
    }
    for a in &engine.extra_args {
        cmd.arg(a);
    }
    for a in &req.extra_args {
        cmd.arg(a);
    }
    if !injected {
        cmd.arg(&prompt);
    }

    for (k, v) in &engine.env {
        cmd.env(k, v);
    }
    for (k, v) in &req.env {
        cmd.env(k, v);
    }
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let _ = tx.send(StreamEvent::Init {
        session_id: req.session_id.clone(),
        model: req.model_override.clone().or_else(|| engine.model.clone()),
    });

    let mut child = cmd
        .spawn()
        .with_context(|| format!("failed to spawn `{}`", engine.command))?;
    let stdout = child.stdout.take().context("missing stdout")?;
    let stderr = child.stderr.take().context("missing stderr")?;

    let stderr_task = tokio::spawn(async move {
        let mut r = BufReader::new(stderr).lines();
        let mut buf = String::new();
        while let Ok(Some(line)) = r.next_line().await {
            if buf.len() < 4096 {
                buf.push_str(&line);
                buf.push('\n');
            }
        }
        buf
    });

    let mut lines = BufReader::new(stdout).lines();
    let mut full_text = String::new();
    while let Ok(Some(line)) = lines.next_line().await {
        full_text.push_str(&line);
        full_text.push('\n');
        let _ = tx.send(StreamEvent::TextDelta(format!("{line}\n")));
    }

    let status = child.wait().await?;
    let err_out = stderr_task.await.unwrap_or_default();
    if !status.success() && full_text.trim().is_empty() {
        let msg = format!("`{}` exited with {}: {}", engine.command, status, err_out.trim());
        let _ = tx.send(StreamEvent::Error(msg.clone()));
        bail!("{msg}");
    }

    let summary = TurnSummary {
        text: full_text.trim().to_string(),
        session_id: req.session_id,
        model: req
            .model_override
            .or_else(|| engine.model.clone())
            .or_else(|| Some(engine.name.clone())),
        tokens: None,
        duration_ms: started.elapsed().as_millis() as u64,
        steps: Vec::new(),
        generated_images: Vec::new(),
    };
    let _ = tx.send(StreamEvent::Done(summary.clone()));
    Ok(summary)
}

pub async fn run_pty(
    engine: &ResolvedEngine,
    req: TurnRequest,
    tx: mpsc::UnboundedSender<StreamEvent>,
) -> Result<TurnSummary> {
    let started = Instant::now();
    let engine = engine.clone();
    let prompt = compose_prompt(
        req.system_prompt.as_deref(),
        &req.prompt,
        req.session_id.is_some(),
    );

    let _ = tx.send(StreamEvent::Init {
        session_id: req.session_id.clone(),
        model: req.model_override.clone().or_else(|| engine.model.clone()),
    });

    let tx_clone = tx.clone();
    let output = tokio::task::spawn_blocking(move || -> Result<String> {
        let pty_system = native_pty_system();
        let pair = pty_system.openpty(PtySize {
            rows: 40,
            cols: 120,
            pixel_width: 0,
            pixel_height: 0,
        })?;
        let mut cmd = CommandBuilder::new(&engine.command);
        cmd.cwd(&req.workdir);

        let mut injected = false;
        for arg in &engine.args {
            if arg.contains("{prompt}") {
                cmd.arg(arg.replace("{prompt}", &prompt));
                injected = true;
            } else {
                cmd.arg(arg);
            }
        }
        for a in &engine.extra_args {
            cmd.arg(a);
        }
        for a in &req.extra_args {
            cmd.arg(a);
        }
        if !injected {
            cmd.arg(&prompt);
        }
        for (k, v) in &engine.env {
            cmd.env(k, v);
        }
        for (k, v) in &req.env {
            cmd.env(k, v);
        }

        let mut child = pair.slave.spawn_command(cmd)?;
        drop(pair.slave);

        let mut reader = pair.master.try_clone_reader()?;
        let mut buf = [0u8; 2048];
        let mut acc = String::new();
        loop {
            match reader.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    let chunk = strip_ansi(&String::from_utf8_lossy(&buf[..n]));
                    if !chunk.is_empty() {
                        acc.push_str(&chunk);
                        let _ = tx_clone.send(StreamEvent::TextDelta(chunk));
                    }
                }
                Err(_) => break,
            }
        }
        let status = child.wait()?;
        if !status.success() && acc.trim().is_empty() {
            bail!("PTY command `{}` failed with {:?}", engine.command, status);
        }
        Ok(acc)
    })
    .await??;

    let summary = TurnSummary {
        text: output.trim().to_string(),
        session_id: req.session_id,
        model: req
            .model_override
            .or(engine.model)
            .or(Some(engine.name)),
        tokens: None,
        duration_ms: started.elapsed().as_millis() as u64,
        steps: Vec::new(),
        generated_images: Vec::new(),
    };
    let _ = tx.send(StreamEvent::Done(summary.clone()));
    Ok(summary)
}

fn strip_ansi(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\x1b' {
            if chars.peek() == Some(&'[') {
                chars.next();
                for ch in chars.by_ref() {
                    if ch.is_ascii_alphabetic() {
                        break;
                    }
                }
            }
            continue;
        }
        if c != '\r' {
            out.push(c);
        }
    }
    out
}
