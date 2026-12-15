use anyhow::{Context, Result, bail};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::config::{AgentBundle, namo_home};

pub fn detect_stable_path() -> String {
    let home = dirs::home_dir()
        .map(|h| h.display().to_string())
        .unwrap_or_default();
    let candidates = vec![
        format!("{home}/.local/bin"),
        format!("{home}/.local/share/fnm/aliases/default/bin"),
        format!("{home}/.fnm/aliases/default/bin"),
        format!("{home}/.cargo/bin"),
        format!("{home}/Library/pnpm"),
        format!("{home}/.npm-global/bin"),
        format!("{home}/go/bin"),
        format!("{home}/.orbstack/bin"),
        "/opt/homebrew/bin".to_string(),
        "/opt/homebrew/sbin".to_string(),
        "/home/linuxbrew/.linuxbrew/bin".to_string(),
        "/usr/local/bin".to_string(),
        "/usr/bin".to_string(),
        "/bin".to_string(),
        "/usr/sbin".to_string(),
        "/sbin".to_string(),
    ];
    let mut parts = Vec::new();
    for c in candidates {
        if !c.is_empty() && Path::new(&c).exists() && !parts.contains(&c) {
            parts.push(c);
        }
    }
    parts.join(":")
}

pub fn install_service(agent_dir: &Path, allow_users: &[String]) -> Result<()> {
    let bundle = AgentBundle::load(agent_dir)?;
    let exe = resolve_service_exe(&std::env::current_exe()?)?;
    let logs_dir = namo_home()?.join("logs");
    fs::create_dir_all(&logs_dir)?;

    if cfg!(target_os = "macos") {
        install_launchd(&bundle, &exe, &logs_dir, allow_users)
    } else if cfg!(target_os = "linux") {
        install_systemd(&bundle, &exe, allow_users)
    } else {
        bail!("background service management is supported on macOS (launchd) and Linux (systemd)")
    }
}

pub fn uninstall_service(agent_dir: &Path) -> Result<()> {
    let bundle = AgentBundle::load(agent_dir)?;
    if cfg!(target_os = "macos") {
        let label = format!("io.namo.{}", bundle.config.agent.id);
        let uid = current_uid();
        let _ = Command::new("launchctl")
            .args(["bootout", &format!("gui/{uid}/{label}")])
            .status();
        let plist = launchd_plist_path(&label)?;
        if plist.exists() {
            fs::remove_file(&plist)?;
        }
        println!("Uninstalled launchd service `{label}`");
        Ok(())
    } else if cfg!(target_os = "linux") {
        let unit = format!("namo-{}.service", bundle.config.agent.id);
        let _ = Command::new("systemctl")
            .args(["--user", "disable", "--now", &unit])
            .status();
        let path = systemd_unit_path(&unit)?;
        if path.exists() {
            fs::remove_file(&path)?;
        }
        let _ = Command::new("systemctl")
            .args(["--user", "daemon-reload"])
            .status();
        println!("Uninstalled systemd unit `{unit}`");
        Ok(())
    } else {
        bail!("unsupported OS")
    }
}

pub fn restart_service(agent_dir: &Path) -> Result<()> {
    let bundle = AgentBundle::load(agent_dir)?;
    if cfg!(target_os = "macos") {
        let label = format!("io.namo.{}", bundle.config.agent.id);
        let uid = current_uid();
        let st = Command::new("launchctl")
            .args(["kickstart", "-k", &format!("gui/{uid}/{label}")])
            .status()?;
        if !st.success() {
            bail!("launchctl kickstart failed for `{label}`");
        }
        println!("Restarted `{label}`");
        Ok(())
    } else if cfg!(target_os = "linux") {
        let unit = format!("namo-{}.service", bundle.config.agent.id);
        let st = Command::new("systemctl")
            .args(["--user", "restart", &unit])
            .status()?;
        if !st.success() {
            bail!("systemctl restart failed for `{unit}`");
        }
        println!("Restarted `{unit}`");
        Ok(())
    } else {
        bail!("unsupported OS")
    }
}

pub fn status_service(agent_dir: &Path) -> Result<()> {
    let bundle = AgentBundle::load(agent_dir)?;
    if cfg!(target_os = "macos") {
        let label = format!("io.namo.{}", bundle.config.agent.id);
        let uid = current_uid();
        let out = Command::new("launchctl")
            .args(["print", &format!("gui/{uid}/{label}")])
            .output()?;
        if !out.status.success() {
            println!("Service `{label}` is not loaded.");
            return Ok(());
        }
        let txt = String::from_utf8_lossy(&out.stdout);
        for line in txt.lines() {
            if line.contains("state =") || line.contains("pid =") || line.contains("path =") {
                println!("{}", line.trim());
            }
        }
        Ok(())
    } else if cfg!(target_os = "linux") {
        let unit = format!("namo-{}.service", bundle.config.agent.id);
        let _ = Command::new("systemctl")
            .args(["--user", "status", "--no-pager", &unit])
            .status();
        Ok(())
    } else {
        bail!("unsupported OS")
    }
}

pub fn tail_logs(agent_dir: &Path, lines: usize) -> Result<()> {
    let bundle = AgentBundle::load(agent_dir)?;
    let err_log = namo_home()?
        .join("logs")
        .join(format!("{}.err.log", bundle.config.agent.id));
    if !err_log.exists() {
        println!("No log file yet at {}", err_log.display());
        return Ok(());
    }
    let content = fs::read_to_string(&err_log)?;
    let all: Vec<&str> = content.lines().collect();
    let start = all.len().saturating_sub(lines);
    for l in &all[start..] {
        println!("{l}");
    }
    Ok(())
}

fn install_launchd(
    bundle: &AgentBundle,
    exe: &Path,
    logs_dir: &Path,
    allow_users: &[String],
) -> Result<()> {
    let label = format!("io.namo.{}", bundle.config.agent.id);
    let plist_path = launchd_plist_path(&label)?;
    if let Some(p) = plist_path.parent() {
        fs::create_dir_all(p)?;
    }

    let mut args = vec![
        exe.display().to_string(),
        "up".into(),
        "--dir".into(),
        bundle.dir.display().to_string(),
    ];
    for u in allow_users {
        args.push("--allow-user".into());
        args.push(u.clone());
    }
    let args_xml: String = args
        .iter()
        .map(|a| format!("    <string>{}</string>", xml_escape(a)))
        .collect::<Vec<_>>()
        .join("\n");

    let home = dirs::home_dir().context("no home")?.display().to_string();
    let stable_path = detect_stable_path();
    let out_log = logs_dir.join(format!("{}.out.log", bundle.config.agent.id));
    let err_log = logs_dir.join(format!("{}.err.log", bundle.config.agent.id));

    let plist = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key>
  <string>{label}</string>
  <key>ProgramArguments</key>
  <array>
{args_xml}
  </array>
  <key>WorkingDirectory</key>
  <string>{workdir}</string>
  <key>EnvironmentVariables</key>
  <dict>
    <key>HOME</key>
    <string>{home}</string>
    <key>LANG</key>
    <string>en_US.UTF-8</string>
    <key>PATH</key>
    <string>{stable_path}</string>
  </dict>
  <key>RunAtLoad</key>
  <true/>
  <key>KeepAlive</key>
  <true/>
  <key>ThrottleInterval</key>
  <integer>5</integer>
  <key>StandardOutPath</key>
  <string>{out_log}</string>
  <key>StandardErrorPath</key>
  <string>{err_log}</string>
</dict>
</plist>
"#,
        workdir = xml_escape(&bundle.dir.display().to_string()),
        home = xml_escape(&home),
        stable_path = xml_escape(&stable_path),
        out_log = xml_escape(&out_log.display().to_string()),
        err_log = xml_escape(&err_log.display().to_string()),
    );

    fs::write(&plist_path, plist)?;
    let lint = Command::new("plutil").args(["-lint"]).arg(&plist_path).status()?;
    if !lint.success() {
        bail!("plutil -lint failed on {}", plist_path.display());
    }

    let uid = current_uid();
    let bootout = Command::new("launchctl")
        .args(["bootout", &format!("gui/{uid}/{label}")])
        .status();
    if bootout.map(|s| s.success()).unwrap_or(false) {
        std::thread::sleep(std::time::Duration::from_millis(500));
    }
    let mut booted = false;
    for attempt in 0..3 {
        let boot = Command::new("launchctl")
            .args(["bootstrap", &format!("gui/{uid}")])
            .arg(&plist_path)
            .status()?;
        if boot.success() {
            booted = true;
            break;
        }
        if attempt < 2 {
            std::thread::sleep(std::time::Duration::from_millis(700));
        }
    }
    if !booted {
        bail!("launchctl bootstrap failed for `{label}`");
    }
    println!("Installed and started launchd service `{label}` -> {}", plist_path.display());
    Ok(())
}

fn install_systemd(bundle: &AgentBundle, exe: &Path, allow_users: &[String]) -> Result<()> {
    let unit_name = format!("namo-{}.service", bundle.config.agent.id);
    let unit_path = systemd_unit_path(&unit_name)?;
    if let Some(p) = unit_path.parent() {
        fs::create_dir_all(p)?;
    }
    let mut exec = format!("{} up --dir {}", exe.display(), bundle.dir.display());
    for u in allow_users {
        exec.push_str(&format!(" --allow-user {u}"));
    }
    let stable_path = detect_stable_path();
    let content = format!(
        "[Unit]\nDescription=Namo AI Agent ({})\nAfter=network-online.target\n\n\
         [Service]\nType=simple\nWorkingDirectory={}\nEnvironment=PATH={}\nExecStart={}\n\
         Restart=always\nRestartSec=5\n\n[Install]\nWantedBy=default.target\n",
        bundle.config.agent.id,
        bundle.dir.display(),
        stable_path,
        exec
    );
    fs::write(&unit_path, content)?;
    let _ = Command::new("systemctl").args(["--user", "daemon-reload"]).status();
    let st = Command::new("systemctl")
        .args(["--user", "enable", "--now", &unit_name])
        .status()?;
    if !st.success() {
        bail!("systemctl enable --now failed");
    }
    println!("Installed and started systemd unit `{unit_name}` -> {}", unit_path.display());
    Ok(())
}

fn launchd_plist_path(label: &str) -> Result<PathBuf> {
    let home = dirs::home_dir().context("cannot determine home dir")?;
    Ok(home.join("Library/LaunchAgents").join(format!("{label}.plist")))
}

fn systemd_unit_path(unit: &str) -> Result<PathBuf> {
    let home = dirs::home_dir().context("cannot determine home dir")?;
    Ok(home.join(".config/systemd/user").join(unit))
}

fn current_uid() -> u32 {
    #[cfg(unix)]
    unsafe {
        libc::getuid()
    }
    #[cfg(not(unix))]
    {
        0
    }
}

fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

/// Resolve the executable path written into launchd/systemd units.
///
/// For Homebrew installs (`<prefix>/Cellar/<formula>/<ver>/bin/<bin>`), prefer the
/// version-independent `<prefix>/opt/<formula>/bin/<bin>` (or `<prefix>/bin/<bin>`)
/// symlink so `brew upgrade && brew cleanup` never breaks the registered service.
fn resolve_service_exe(exe: &Path) -> Result<PathBuf> {
    let canonical = exe.canonicalize()?;
    for candidate in homebrew_stable_candidates(&canonical) {
        if candidate.exists() {
            return Ok(candidate);
        }
    }
    Ok(canonical)
}

fn homebrew_stable_candidates(canonical: &Path) -> Vec<PathBuf> {
    let comps: Vec<_> = canonical.components().collect();
    for (idx, comp) in comps.iter().enumerate() {
        if comp.as_os_str() == "Cellar" && idx + 4 < comps.len() {
            let formula = comps[idx + 1].as_os_str();
            let bin_dir = comps[idx + 3].as_os_str();
            let bin_name = comps[idx + 4].as_os_str();
            if bin_dir == "bin" && idx + 5 == comps.len() {
                let mut prefix = PathBuf::new();
                for c in &comps[..idx] {
                    prefix.push(c.as_os_str());
                }
                return vec![
                    prefix.join("opt").join(formula).join("bin").join(bin_name),
                    prefix.join("bin").join(bin_name),
                ];
            }
        }
    }
    Vec::new()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn homebrew_candidates_apple_silicon() {
        let p = Path::new("/opt/homebrew/Cellar/namo/2.0.0/bin/namo");
        let c = homebrew_stable_candidates(p);
        assert_eq!(
            c,
            vec![
                PathBuf::from("/opt/homebrew/opt/namo/bin/namo"),
                PathBuf::from("/opt/homebrew/bin/namo"),
            ]
        );
    }

    #[test]
    fn homebrew_candidates_intel_and_linuxbrew() {
        let intel = Path::new("/usr/local/Cellar/namo/2.0.1/bin/namo");
        assert_eq!(
            homebrew_stable_candidates(intel),
            vec![
                PathBuf::from("/usr/local/opt/namo/bin/namo"),
                PathBuf::from("/usr/local/bin/namo"),
            ]
        );

        let linux = Path::new("/home/linuxbrew/.linuxbrew/Cellar/namo/2.0.1/bin/namo");
        assert_eq!(
            homebrew_stable_candidates(linux),
            vec![
                PathBuf::from("/home/linuxbrew/.linuxbrew/opt/namo/bin/namo"),
                PathBuf::from("/home/linuxbrew/.linuxbrew/bin/namo"),
            ]
        );
    }

    #[test]
    fn homebrew_candidates_non_cellar_returns_empty() {
        let local = Path::new("/Users/seven/.local/bin/namo");
        assert!(homebrew_stable_candidates(local).is_empty());
    }
}
