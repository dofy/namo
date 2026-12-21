use anyhow::{Context, Result, bail};
use chrono::Utc;
use portable_pty::{CommandBuilder, PtySize, native_pty_system};
use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::net::{UnixListener as StdUnixListener, UnixStream as StdUnixStream};
use std::path::{Path, PathBuf};
use std::process::{Command as StdCommand, Stdio};
use std::thread;

use crate::config::{ProvidersFile, load_providers, namo_home};
use crate::db::{SpawnRecord, Store};
use crate::engine::{self, EngineProtocol};

pub fn open_global_spawn_store() -> Result<Store> {
    let db = namo_home()?.join("spawns.db");
    Store::open(&db)
}

fn resolve_spawn_engine(
    engine_name: &str,
    providers: &ProvidersFile,
) -> Result<engine::ResolvedEngine> {
    let resolved = engine::resolve_engine(engine_name, providers)?;
    if resolved.protocol == EngineProtocol::Http {
        bail!(
            "engine `{}` uses HTTP inference and does not support PTY `namo spawn` (use `namo run {} -- \"...\"` or `namo chat --engine {}` instead)",
            resolved.name,
            resolved.name,
            resolved.name
        );
    }
    Ok(resolved)
}

pub fn create_spawn(
    engine_name: &str,
    repo_dir: &Path,
    use_worktree: bool,
    branch: Option<&str>,
    prompt: &str,
) -> Result<SpawnRecord> {
    let providers = load_providers().unwrap_or_default();
    let home = namo_home()?;
    create_spawn_in_home(engine_name, repo_dir, use_worktree, branch, prompt, &providers, &home)
}

fn create_spawn_in_home(
    engine_name: &str,
    repo_dir: &Path,
    use_worktree: bool,
    branch: Option<&str>,
    prompt: &str,
    providers: &ProvidersFile,
    home: &Path,
) -> Result<SpawnRecord> {
    let resolved = resolve_spawn_engine(engine_name, providers)?;
    let store = Store::open(&home.join("spawns.db"))?;
    let repo_abs = repo_dir
        .canonicalize()
        .with_context(|| format!("repo path does not exist: {}", repo_dir.display()))?;
    let id = format!("s_{}", &uuid::Uuid::new_v4().to_string()[..8]);
    let spawn_dir = home.join("spawns").join(&id);
    fs::create_dir_all(&spawn_dir)?;

    let (worktree_dir, effective_branch) = if use_worktree {
        let wt_root = home.join("worktrees");
        fs::create_dir_all(&wt_root)?;
        let wt_path = wt_root.join(&id);
        let br = branch
            .map(|b| b.to_string())
            .unwrap_or_else(|| format!("namo/{id}"));
        create_git_worktree(&repo_abs, &wt_path, &br)?;
        copy_worktree_includes(&repo_abs, &wt_path);
        (Some(wt_path.display().to_string()), Some(br))
    } else {
        (None, branch.map(|s| s.to_string()))
    };

    let log_path = spawn_dir.join("output.log");
    let ctrl_path = spawn_dir.join("ctrl.sock");
    let now = Utc::now().to_rfc3339();
    let rec = SpawnRecord {
        id: id.clone(),
        engine: resolved.name.clone(),
        repo_dir: repo_abs.display().to_string(),
        worktree_dir,
        branch: effective_branch,
        prompt: prompt.to_string(),
        pid: None,
        status: "running".to_string(),
        log_path: log_path.display().to_string(),
        input_path: ctrl_path.display().to_string(),
        created_at: now.clone(),
        updated_at: now,
    };
    store.insert_spawn(&rec)?;

    // Spawn detached worker process (re-exec current binary with hidden `_spawn-worker`)
    let exe = std::env::current_exe()?;
    let child = StdCommand::new(exe)
        .arg("_spawn-worker")
        .arg(&id)
        // Detaching drops both TTYs. Carry the parent's decision, not its private reason.
        .args(["--owner-approved", "Continuation of guarded namo spawn"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .context("failed to launch detached spawn worker")?;

    let pid = child.id() as i64;
    store.update_spawn_status(&id, "running", Some(pid))?;
    Ok(SpawnRecord {
        pid: Some(pid),
        ..rec
    })
}

pub fn run_spawn_worker(id: &str) -> Result<()> {
    let store = open_global_spawn_store()?;
    let rec = store
        .get_spawn(id)?
        .with_context(|| format!("spawn session `{id}` not found"))?;
    let providers = load_providers().unwrap_or_default();
    let resolved = resolve_spawn_engine(&rec.engine, &providers)?;
    let workdir = rec
        .worktree_dir
        .as_deref()
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(&rec.repo_dir));

    let pty_system = native_pty_system();
    let pair = pty_system.openpty(PtySize {
        rows: 40,
        cols: 120,
        pixel_width: 0,
        pixel_height: 0,
    })?;

    let mut cmd = build_spawn_command(&resolved, &rec.prompt, &workdir);
    for (k, v) in &resolved.env {
        cmd.env(k, v);
    }

    let mut child = pair.slave.spawn_command(cmd)?;
    drop(pair.slave);

    let mut reader = pair.master.try_clone_reader()?;
    let writer = pair.master.take_writer()?;

    // Control socket for `namo steer <id> "..."`
    let ctrl_path = PathBuf::from(&rec.input_path);
    let _ = fs::remove_file(&ctrl_path);
    if let Ok(listener) = StdUnixListener::bind(&ctrl_path) {
        let writer_mutex = std::sync::Arc::new(std::sync::Mutex::new(writer));
        thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let mut r = stream;
                let mut data = String::new();
                if r.read_to_string(&mut data).is_ok()
                    && !data.is_empty()
                    && let Ok(mut w) = writer_mutex.lock()
                {
                    let _ = w.write_all(data.as_bytes());
                    if !data.ends_with('\n') {
                        let _ = w.write_all(b"\n");
                    }
                    let _ = w.flush();
                }
            }
        });
    }

    let mut log_file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&rec.log_path)?;

    let mut buf = [0u8; 4096];
    loop {
        match reader.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                let _ = log_file.write_all(&buf[..n]);
                let _ = log_file.flush();
            }
            Err(_) => break,
        }
    }

    let status = child.wait()?;
    let final_state = if status.success() { "done" } else { "failed" };
    let _ = store.update_spawn_status(id, final_state, None);
    let _ = fs::remove_file(&ctrl_path);
    Ok(())
}

fn build_spawn_command(resolved: &engine::ResolvedEngine, prompt: &str, workdir: &Path) -> CommandBuilder {
    let mut cmd = CommandBuilder::new(&resolved.command);
    cmd.cwd(workdir);
    match resolved.protocol {
        EngineProtocol::AgyStreamJson => {
            cmd.arg("--dangerously-skip-permissions");
            if let Some(m) = &resolved.model {
                cmd.arg("--model");
                cmd.arg(m);
            }
            for a in &resolved.extra_args {
                cmd.arg(a);
            }
            cmd.arg("-p");
            cmd.arg(prompt);
        }
        EngineProtocol::ClaudeStreamJson => {
            cmd.arg("-p");
            cmd.arg(prompt);
            cmd.arg("--dangerously-skip-permissions");
            if let Some(m) = &resolved.model {
                cmd.arg("--model");
                cmd.arg(m);
            }
            for a in &resolved.extra_args {
                cmd.arg(a);
            }
        }
        EngineProtocol::CodexJson => {
            cmd.arg("exec");
            cmd.arg("--skip-git-repo-check");
            cmd.arg("--dangerously-bypass-approvals-and-sandbox");
            if let Some(m) = &resolved.model {
                cmd.arg("--model");
                cmd.arg(m);
            }
            for a in &resolved.extra_args {
                cmd.arg(a);
            }
            cmd.arg(prompt);
        }
        _ => {
            let mut injected = false;
            for a in &resolved.args {
                if a.contains("{prompt}") {
                    cmd.arg(a.replace("{prompt}", prompt));
                    injected = true;
                } else {
                    cmd.arg(a);
                }
            }
            for a in &resolved.extra_args {
                cmd.arg(a);
            }
            if !injected {
                cmd.arg(prompt);
            }
        }
    }
    cmd
}

pub fn list_spawns_refreshed() -> Result<Vec<SpawnRecord>> {
    let store = open_global_spawn_store()?;
    let mut list = store.list_spawns()?;
    for item in &mut list {
        if item.status == "running"
            && let Some(pid) = item.pid
            && !pid_is_alive(pid)
        {
            item.status = "done".to_string();
            let _ = store.update_spawn_status(&item.id, "done", None);
        }
    }
    Ok(list)
}

pub fn steer_spawn(id: &str, text: &str) -> Result<()> {
    let store = open_global_spawn_store()?;
    let rec = store
        .get_spawn(id)?
        .with_context(|| format!("spawn session `{id}` not found"))?;
    let mut stream = StdUnixStream::connect(&rec.input_path)
        .with_context(|| format!("session `{}` is not accepting input (not running?)", rec.id))?;
    stream.write_all(text.as_bytes())?;
    if !text.ends_with('\n') {
        stream.write_all(b"\n")?;
    }
    Ok(())
}

pub fn attach_spawn(id: &str) -> Result<()> {
    let store = open_global_spawn_store()?;
    let rec = store
        .get_spawn(id)?
        .with_context(|| format!("spawn session `{id}` not found"))?;
    println!("--- attached to {} (engine={}, status={}) — Ctrl+C detaches ---", rec.id, rec.engine, rec.status);

    let log_path = PathBuf::from(&rec.log_path);
    let mut offset = 0u64;
    loop {
        if let Ok(mut f) = fs::File::open(&log_path) {
            use std::io::Seek;
            if f.seek(std::io::SeekFrom::Start(offset)).is_ok() {
                let mut buf = Vec::new();
                if let Ok(n) = f.read_to_end(&mut buf)
                    && n > 0
                {
                    offset += n as u64;
                    let _ = std::io::stdout().write_all(&buf);
                    let _ = std::io::stdout().flush();
                }
            }
        }
        let alive = rec.pid.map(pid_is_alive).unwrap_or(false);
        if !alive {
            break;
        }
        thread::sleep(std::time::Duration::from_millis(200));
    }
    println!("\n--- session {} ended ---", rec.id);
    Ok(())
}

pub fn diff_spawn(id: &str, file: Option<&str>) -> Result<String> {
    let store = open_global_spawn_store()?;
    let rec = store
        .get_spawn(id)?
        .with_context(|| format!("spawn session `{id}` not found"))?;
    let dir = rec.worktree_dir.as_deref().unwrap_or(&rec.repo_dir);
    let mut cmd = StdCommand::new("git");
    cmd.current_dir(dir).arg("diff");
    if let Some(f) = file {
        cmd.arg("--").arg(f);
    }
    let out = cmd.output()?;
    Ok(String::from_utf8_lossy(&out.stdout).to_string())
}

pub fn pr_spawn(id: &str, title: Option<&str>, draft: bool) -> Result<String> {
    let store = open_global_spawn_store()?;
    let rec = store
        .get_spawn(id)?
        .with_context(|| format!("spawn session `{id}` not found"))?;
    let dir = rec.worktree_dir.as_deref().unwrap_or(&rec.repo_dir);
    let branch = rec
        .branch
        .as_deref()
        .context("session has no dedicated branch; cannot open PR")?;

    let push = StdCommand::new("git")
        .current_dir(dir)
        .args(["push", "-u", "origin", branch])
        .output()?;
    if !push.status.success() {
        bail!(
            "git push failed: {}",
            String::from_utf8_lossy(&push.stderr).trim()
        );
    }

    let mut gh = StdCommand::new("gh");
    gh.current_dir(dir).args(["pr", "create", "--fill"]);
    if let Some(t) = title {
        gh.args(["--title", t]);
    }
    if draft {
        gh.arg("--draft");
    }
    let out = gh.output()?;
    if !out.status.success() {
        bail!(
            "gh pr create failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

pub fn remove_spawn(id: &str, remove_worktree: bool) -> Result<()> {
    let store = open_global_spawn_store()?;
    let rec = store
        .get_spawn(id)?
        .with_context(|| format!("spawn session `{id}` not found"))?;
    if let Some(pid) = rec.pid
        && pid_is_alive(pid)
    {
        #[cfg(unix)]
        unsafe {
            libc::kill(pid as libc::pid_t, libc::SIGTERM);
        }
    }
    if remove_worktree
        && let Some(wt) = &rec.worktree_dir
    {
        let _ = StdCommand::new("git")
            .current_dir(&rec.repo_dir)
            .args(["worktree", "remove", "--force", wt])
            .status();
    }
    let _ = fs::remove_dir_all(namo_home()?.join("spawns").join(&rec.id));
    store.delete_spawn(&rec.id)?;
    Ok(())
}

fn create_git_worktree(repo: &Path, wt_path: &Path, branch: &str) -> Result<()> {
    let exists = StdCommand::new("git")
        .current_dir(repo)
        .args(["rev-parse", "--verify", branch])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false);

    let mut cmd = StdCommand::new("git");
    cmd.current_dir(repo).arg("worktree").arg("add");
    if exists {
        cmd.arg(wt_path).arg(branch);
    } else {
        cmd.arg("-b").arg(branch).arg(wt_path);
    }
    let out = cmd.output()?;
    if !out.status.success() {
        bail!(
            "git worktree add failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(())
}

fn copy_worktree_includes(repo: &Path, wt_path: &Path) {
    let inc = repo.join(".worktreeinclude");
    let Ok(raw) = fs::read_to_string(&inc) else {
        return;
    };
    for line in raw.lines() {
        let rel = line.trim();
        if rel.is_empty() || rel.starts_with('#') {
            continue;
        }
        let src = repo.join(rel);
        let dst = wt_path.join(rel);
        if src.is_file() {
            if let Some(p) = dst.parent() {
                let _ = fs::create_dir_all(p);
            }
            let _ = fs::copy(&src, &dst);
        }
    }
}

fn pid_is_alive(pid: i64) -> bool {
    #[cfg(unix)]
    unsafe {
        libc::kill(pid as libc::pid_t, 0) == 0
    }
    #[cfg(not(unix))]
    {
        let _ = pid;
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_http_providers_before_creating_local_state() {
        let providers: ProvidersFile = toml::from_str(
            r#"
[providers.gateway]
protocol = "http"
url = "https://example.org/v1/chat/completions"
model = "test-model"

[providers.alias]
extends = "gateway"
"#,
        )
        .unwrap();
        let tmp_home = tempfile::tempdir().unwrap();
        let tmp_repo = tempfile::tempdir().unwrap();

        for name in ["gateway", "alias"] {
            let err = create_spawn_in_home(
                name,
                tmp_repo.path(),
                true,
                None,
                "hello",
                &providers,
                tmp_home.path(),
            )
            .unwrap_err();
            let msg = err.to_string();
            assert!(msg.contains("does not support PTY `namo spawn`"));
            assert!(msg.contains(&format!("namo run {name}")));
        }

        assert!(!tmp_home.path().join("spawns.db").exists());
        assert!(!tmp_home.path().join("spawns").exists());
        assert!(!tmp_home.path().join("worktrees").exists());
    }
}
