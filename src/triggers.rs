use anyhow::{Context, Result, bail};
use chrono::{DateTime, Duration as ChronoDur, Local, Utc};
use cron::Schedule;
use serde_json::{Value, json};
use std::path::Path;
use std::str::FromStr;
use std::sync::Arc;
use std::time::Duration;
use tokio::process::Command;
use tracing::{info, warn};

use crate::config::expand_tilde;
use crate::db::{CronRecord, Store, WaitRecord};
use crate::feishu::FeishuRuntime;

pub fn parse_human_duration(s: &str) -> Result<ChronoDur> {
    let s = s.trim();
    if let Some(v) = s.strip_suffix("ms") {
        return Ok(ChronoDur::milliseconds(v.parse()?));
    }
    if let Some(v) = s.strip_suffix('s') {
        return Ok(ChronoDur::seconds(v.parse()?));
    }
    if let Some(v) = s.strip_suffix('m') {
        return Ok(ChronoDur::minutes(v.parse()?));
    }
    if let Some(v) = s.strip_suffix('h') {
        return Ok(ChronoDur::hours(v.parse()?));
    }
    if let Some(v) = s.strip_suffix('d') {
        return Ok(ChronoDur::days(v.parse()?));
    }
    let secs: i64 = s.parse().context("duration must end with s/m/h/d or be seconds")?;
    Ok(ChronoDur::seconds(secs))
}

pub fn normalize_cron_expr(expr: &str) -> Result<String> {
    let trimmed = expr.trim();
    let five_field = match trimmed {
        "@morning" => "0 9 * * *",
        "@weekdays" => "0 9 * * 1-5",
        "@hourly" => "0 * * * *",
        "@daily" => "0 0 * * *",
        "@weekly" => "0 9 * * 1",
        other => other,
    };
    let parts: Vec<&str> = five_field.split_whitespace().collect();
    let six_or_seven = match parts.len() {
        5 => format!("0 {five_field}"),
        6 | 7 => five_field.to_string(),
        _ => bail!("invalid cron expression `{expr}` (expected 5 fields or @morning/@weekdays/@hourly/@daily)"),
    };
    // Validate with `cron` crate
    Schedule::from_str(&six_or_seven)
        .with_context(|| format!("invalid cron expression `{expr}`"))?;
    Ok(six_or_seven)
}

pub fn next_cron_local(normalized_expr: &str, after: DateTime<Local>) -> Result<DateTime<Local>> {
    let sched = Schedule::from_str(normalized_expr)?;
    sched
        .after(&after)
        .next()
        .context("cron expression has no future trigger time")
}

pub fn create_wait(
    store: &Store,
    kind: &str,
    spec: Value,
    prompt: &str,
    chat_id: Option<String>,
    first_check: DateTime<Utc>,
) -> Result<WaitRecord> {
    let rec = WaitRecord {
        id: format!("w_{}", &uuid::Uuid::new_v4().to_string()[..8]),
        kind: kind.to_string(),
        spec_json: serde_json::to_string(&spec)?,
        prompt: prompt.to_string(),
        chat_id,
        status: "pending".to_string(),
        next_check_at: first_check.to_rfc3339(),
        created_at: Utc::now().to_rfc3339(),
    };
    store.insert_wait(&rec)?;
    Ok(rec)
}

pub fn create_cron(
    store: &Store,
    expr: &str,
    prompt: &str,
    chat_id: Option<String>,
) -> Result<CronRecord> {
    let norm = normalize_cron_expr(expr)?;
    let now_local = Local::now();
    let next = next_cron_local(&norm, now_local)?;
    let rec = CronRecord {
        id: format!("c_{}", &uuid::Uuid::new_v4().to_string()[..8]),
        expr: norm,
        prompt: prompt.to_string(),
        chat_id,
        paused: false,
        last_run_at: None,
        next_run_at: next.to_rfc3339(),
        created_at: now_local.to_rfc3339(),
    };
    store.insert_cron(&rec)?;
    Ok(rec)
}

pub async fn run_trigger_poller(store: Store, rt: Arc<FeishuRuntime>) {
    let http = reqwest::Client::builder()
        .timeout(Duration::from_secs(10))
        .build()
        .expect("reqwest client");
    let mut tick = tokio::time::interval(Duration::from_secs(5));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

    loop {
        tick.tick().await;
        let now = Utc::now();

        // 1. Evaluate durable waits
        if let Ok(waits) = store.list_waits(true) {
            for w in waits {
                let due = DateTime::parse_from_rfc3339(&w.next_check_at)
                    .map(|dt| dt.with_timezone(&Utc) <= now)
                    .unwrap_or(true);
                if !due {
                    continue;
                }
                match check_wait_condition(&http, &w).await {
                    Ok(Some(detail)) => {
                        let _ = store.update_wait_status(&w.id, "fired");
                        info!(wait_id = %w.id, kind = %w.kind, "durable wait fired");
                        let chat = w
                            .chat_id
                            .clone()
                            .or_else(|| store.last_active_chat_id().ok().flatten());
                        if let Some(chat_id) = chat {
                            let full_prompt = format!(
                                "[触发器 {} ({}) 已满足: {}]\n{}",
                                w.id, w.kind, detail, w.prompt
                            );
                            let rt_c = rt.clone();
                            tokio::spawn(async move {
                                let _ = rt_c.dispatch_synthetic_prompt(chat_id, full_prompt).await;
                            });
                        }
                    }
                    Ok(None) => {
                        let next = (now + ChronoDur::seconds(15)).to_rfc3339();
                        let _ = store.update_wait_next_check(&w.id, &next);
                    }
                    Err(e) => {
                        warn!(wait_id = %w.id, "wait check error (will retry): {e}");
                        let next = (now + ChronoDur::seconds(30)).to_rfc3339();
                        let _ = store.update_wait_next_check(&w.id, &next);
                    }
                }
            }
        }

        // 2. Evaluate recurring crons
        if let Ok(crons) = store.list_crons() {
            for c in crons {
                if c.paused {
                    continue;
                }
                let due = DateTime::parse_from_rfc3339(&c.next_run_at)
                    .map(|dt| dt.with_timezone(&Utc) <= now)
                    .unwrap_or(false);
                if !due {
                    continue;
                }
                let now_local = Local::now();
                let next = next_cron_local(&c.expr, now_local)
                    .unwrap_or_else(|_| now_local + ChronoDur::hours(1));
                let _ = store.update_cron_run(&c.id, &now_local.to_rfc3339(), &next.to_rfc3339());
                info!(cron_id = %c.id, expr = %c.expr, "cron job triggered");

                let chat = c
                    .chat_id
                    .clone()
                    .or_else(|| store.last_active_chat_id().ok().flatten());
                if let Some(chat_id) = chat {
                    let full_prompt = format!("[定时任务 {} 触发]\n{}", c.id, c.prompt);
                    let rt_c = rt.clone();
                    tokio::spawn(async move {
                        let _ = rt_c.dispatch_synthetic_prompt(chat_id, full_prompt).await;
                    });
                }
            }
        }
    }
}

async fn check_wait_condition(http: &reqwest::Client, w: &WaitRecord) -> Result<Option<String>> {
    let spec: Value = serde_json::from_str(&w.spec_json).unwrap_or_else(|_| json!({}));
    match w.kind.as_str() {
        "timer" => Ok(Some("定时器到期".into())),
        "file" => {
            let p_str = spec.get("path").and_then(|x| x.as_str()).unwrap_or("");
            let p = expand_tilde(p_str);
            if Path::new(&p).exists() {
                Ok(Some(format!("文件已出现: {}", p.display())))
            } else {
                Ok(None)
            }
        }
        "http" => {
            let url = spec.get("url").and_then(|x| x.as_str()).unwrap_or("");
            let expect = spec
                .get("expect_status")
                .and_then(|x| x.as_u64())
                .unwrap_or(200) as u16;
            let contains = spec.get("contains").and_then(|x| x.as_str());
            let resp = http.get(url).send().await?;
            let status = resp.status().as_u16();
            if status != expect {
                return Ok(None);
            }
            if let Some(needle) = contains {
                let body = resp.text().await.unwrap_or_default();
                if !body.contains(needle) {
                    return Ok(None);
                }
            }
            Ok(Some(format!("HTTP {url} 返回 {status}")))
        }
        "gh-ci" => {
            let repo = spec.get("repo").and_then(|x| x.as_str()).unwrap_or("");
            let pr = spec.get("pr").and_then(|x| x.as_str()).unwrap_or("");
            let mut cmd = Command::new("gh");
            cmd.args(["pr", "checks", pr, "--json", "state,name"]);
            if !repo.is_empty() {
                cmd.args(["--repo", repo]);
            }
            let out = cmd.output().await?;
            if !out.status.success() {
                return Ok(None);
            }
            let checks: Vec<Value> = serde_json::from_slice(&out.stdout).unwrap_or_default();
            if checks.is_empty() {
                return Ok(None);
            }
            let still_running = checks.iter().any(|c| {
                let s = c.get("state").and_then(|x| x.as_str()).unwrap_or("");
                matches!(s, "PENDING" | "IN_PROGRESS" | "QUEUED")
            });
            if still_running {
                Ok(None)
            } else {
                Ok(Some(format!("PR #{pr} CI 检查已全部结束（共 {} 项）", checks.len())))
            }
        }
        "gh-run" => {
            let repo = spec.get("repo").and_then(|x| x.as_str()).unwrap_or("");
            let run_id = spec.get("run_id").and_then(|x| x.as_str()).unwrap_or("");
            let mut cmd = Command::new("gh");
            cmd.args(["run", "view", run_id, "--json", "status,conclusion"]);
            if !repo.is_empty() {
                cmd.args(["--repo", repo]);
            }
            let out = cmd.output().await?;
            if !out.status.success() {
                return Ok(None);
            }
            let v: Value = serde_json::from_slice(&out.stdout).unwrap_or_else(|_| json!({}));
            if v.get("status").and_then(|x| x.as_str()) == Some("completed") {
                let conc = v
                    .get("conclusion")
                    .and_then(|x| x.as_str())
                    .unwrap_or("done");
                Ok(Some(format!("GitHub Run {run_id} 已完成 ({conc})")))
            } else {
                Ok(None)
            }
        }
        _ => Ok(None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_5_field_and_alias_crons() {
        use chrono::Timelike;
        let m = normalize_cron_expr("@morning").unwrap();
        assert_eq!(m, "0 0 9 * * *");
        let next_m = next_cron_local(&m, Local::now()).unwrap();
        assert_eq!(next_m.hour(), 9);
        assert_eq!(next_m.minute(), 0);
        let w = normalize_cron_expr("*/5 * * * *").unwrap();
        assert_eq!(w, "0 */5 * * * *");
        assert!(next_cron_local(&w, Local::now()).is_ok());
    }

    #[test]
    fn parses_human_durations() {
        assert_eq!(parse_human_duration("30s").unwrap().num_seconds(), 30);
        assert_eq!(parse_human_duration("5m").unwrap().num_seconds(), 300);
        assert_eq!(parse_human_duration("2h").unwrap().num_seconds(), 7200);
    }
}
