use super::*;
use crate::{config::AgentMode, orca::fixture::Fixture};
use rusqlite::Connection;
use serde_json::Value;

async fn setup() -> Fixture {
    let mut f = Fixture::new().await;
    f.bundle.config.orca.bot_id = Some("old".into());
    *f.apps.lock().unwrap() = json!([{
        "appId":f.api.app_id(), "region":"feishu", "botId":"old",
        "wsState":"connected", "ownerOpenId":"owner"
    }]);
    assert!(observe(&f.bundle, &f.api, Some(&f.client), None).is_none());
    f
}

fn text(f: &Fixture, index: usize) -> String {
    let history = f.history.lock().unwrap();
    assert!(history.send_paths[index].contains("im/v1/messages?receive_id_type=open_id"));
    let dm = &history.sent[index];
    assert_eq!(dm["receive_id"], "owner");
    assert_eq!(dm["msg_type"], "text");
    let content: Value = serde_json::from_str(dm["content"].as_str().unwrap()).unwrap();
    content["text"].as_str().unwrap().to_string()
}

fn audit(f: &Fixture, result: &str, target: &str, bot: Option<&str>, parent: &str) {
    let db = Connection::open(&f.bundle.db_path).unwrap();
    db.execute_batch(
        "CREATE TABLE IF NOT EXISTS cli_audit (
            id INTEGER PRIMARY KEY, created_at TEXT, command TEXT, arguments TEXT,
            result TEXT, reason TEXT, markers TEXT, parent_pid INTEGER, parent_process TEXT, cwd TEXT
        );",
    ).unwrap();
    let args = json!({"target":target,"bot":bot,"dir":"private-argument"}).to_string();
    db.execute(
        "INSERT INTO cli_audit(created_at,command,arguments,result,reason,markers,parent_pid,parent_process,cwd)
         VALUES (?1,'mode',?2,?3,'private-reason','[]',123,?4,'private-cwd')",
        rusqlite::params![chrono::Utc::now().to_rfc3339(), args, result, parent],
    ).unwrap();
}

#[tokio::test]
async fn first_start_and_unchanged_restarts_are_silent_and_duplicate_reload_claims_once() {
    let mut f = setup().await;
    assert!(observe(&f.bundle, &f.api, Some(&f.client), None).is_none());
    assert!(f.calls.lock().unwrap().is_empty());
    f.bundle.config.orca.bot_id = Some("master".into());
    let first = observe(&f.bundle, &f.api, Some(&f.client), None).unwrap();
    assert!(observe(&f.bundle, &f.api, Some(&f.client), None).is_none());
    first.await.unwrap();
    assert!(observe(&f.bundle, &f.api, Some(&f.client), None).is_none());
    assert_eq!(f.history.lock().unwrap().sent.len(), 1);
    let msg = text(&f, 0);
    for field in [
        "mimi",
        "之前：mode=orca，Bot=Engineer Codex (old)",
        "现在：mode=orca，Bot=Master (master)",
        "时间：",
        "no matching change record",
    ] {
        assert!(msg.contains(field), "{msg}");
    }
    assert!(!msg.contains("external"));
    assert!(!msg.contains("sec_super_secret_value"));
}

#[tokio::test]
async fn audit_matches_allowed_target_only_and_never_discloses_arguments_or_reason() {
    let mut f = setup().await;
    audit(&f, "allowed", "orca", Some("Master"), "zsh");
    audit(&f, "refused", "orca", Some("master"), "refused-process");
    audit(&f, "allowed", "native", None, "wrong-mode");
    audit(&f, "allowed", "orca", Some("old"), "wrong-bot");
    f.bundle.config.orca.bot_id = Some("master".into());
    observe(&f.bundle, &f.api, Some(&f.client), None)
        .unwrap()
        .await
        .unwrap();
    let msg = text(&f, 0);
    assert!(msg.contains("namo mode，父进程：zsh"));
    for private in [
        "private-",
        "refused-process",
        "wrong-",
        "target",
        "--bot",
        "123,",
    ] {
        assert!(!msg.contains(private), "{msg}");
    }

    f.bundle.config.agent.mode = AgentMode::Native;
    observe(&f.bundle, &f.api, None, None)
        .unwrap()
        .await
        .unwrap();
    let msg = text(&f, 1);
    assert!(msg.contains("现在：mode=native"));
    assert!(
        msg.contains("no matching change record"),
        "stale record: {msg}"
    );
    f.bundle.config.agent.mode = AgentMode::OrcaHub;
    audit(&f, "allowed", "hub", None, "shell");
    observe(&f.bundle, &f.api, Some(&f.client), None)
        .unwrap()
        .await
        .unwrap();
    assert!(text(&f, 2).contains("namo mode，父进程：shell"));
}

#[tokio::test]
async fn mode_handoff_uses_the_verified_owner_even_after_orca_releases_the_app() {
    let mut f = setup().await;
    let creds = f.bundle.load_feishu_creds(None).unwrap();
    let binding = crate::orca::sync_feishu_handoff(&f.client, &f.bundle, &creds, false)
        .await
        .unwrap();
    let departing = before_disconnect(&f.client, &f.bundle, &binding)
        .await
        .unwrap();
    *f.apps.lock().unwrap() = json!([]);
    f.bundle.config.agent.mode = AgentMode::OrcaHub;
    observe(&f.bundle, &f.api, Some(&f.client), Some(departing))
        .unwrap()
        .await
        .unwrap();
    assert!(text(&f, 0).contains("现在：mode=orca-hub"));
    f.bundle.config.agent.mode = AgentMode::Native;
    observe(&f.bundle, &f.api, Some(&f.client), None)
        .unwrap()
        .await
        .unwrap();
    assert_eq!(f.history.lock().unwrap().sent.len(), 1);
}

#[tokio::test]
async fn never_route_to_unpaired_or_ambiguous_users_or_retry_failed_sends() {
    let mut f = setup().await;
    let app = f.apps.lock().unwrap()[0].clone();
    f.bundle.config.access.allow_users = vec!["not-owner".into()];
    for (n, apps) in [
        json!([{"appId":f.api.app_id(),"region":"feishu","botId":"old","ownerOpenId":"guest","pairingCode":"pending"}]),
        json!([{"appId":f.api.app_id(),"region":"lark","botId":"old","ownerOpenId":"guest"}]),
        json!([app,app]),
    ].into_iter().enumerate() {
        *f.apps.lock().unwrap() = apps;
        f.bundle.config.orca.bot_id = Some(format!("new-{n}"));
        observe(&f.bundle, &f.api, Some(&f.client), None).unwrap().await.unwrap();
    }
    assert!(f.history.lock().unwrap().sent.is_empty());
    *f.apps.lock().unwrap() = json!([app]);
    f.history.lock().unwrap().fail_send = true;
    f.bundle.config.orca.bot_id = Some("master".into());
    observe(&f.bundle, &f.api, Some(&f.client), None)
        .unwrap()
        .await
        .unwrap();
    assert!(observe(&f.bundle, &f.api, Some(&f.client), None).is_none());
    assert_eq!(f.history.lock().unwrap().sent.len(), 1);
}
