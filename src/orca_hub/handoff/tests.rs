use super::*;
use crate::orca::{fixture::Fixture, owner_alert::observe, sync_target};
use crate::orca_hub::format_hub_help;
use crate::orca_hub::test_support::{bind, msg, setup};
use serde_json::json;
use tokio::time::{Duration, timeout};

#[tokio::test]
async fn real_hub_entry_checks_sender_and_inherits_only_this_chats_live_bot_once() {
    let (f, rt, mut rx) = setup().await;
    bind(&rt, "origin", "home-master");
    bind(&rt, "other", "home-old");
    let event = |id: &str, user: &str| {
        json!({
            "header":{"event_type":"im.message.receive_v1","app_id":f.api.app_id()},
            "event":{"sender":{"sender_id":{"open_id":user},"sender_type":"user"},
            "message":{"message_id":id,"message_type":"text","chat_id":"origin","chat_type":"p2p",
                "content":json!({"text":"/mode orca"}).to_string()}}
        })
    };
    rt.clone()
        .handle_raw_event(event("unauthorized", "guest"))
        .await;
    let mut wrong_app = event("wrong-app", "owner");
    wrong_app["header"]["app_id"] = json!("different");
    rt.clone().handle_raw_event(wrong_app).await;
    let mut reply = event("quote", "owner");
    reply["event"]["message"]["parent_id"] = json!("quoted");
    rt.clone().handle_raw_event(reply).await;
    let mut linked = event("link", "owner");
    linked["event"]["message"]["message_type"] = json!("post");
    linked["event"]["message"]["content"] =
        json!(json!({"content":[[{"tag":"a","text":"/mode orca"}]]}).to_string());
    rt.clone().handle_raw_event(linked).await;
    let mut mention = event("wrong-mention", "owner");
    mention["event"]["message"]["mentions"] =
        json!([{"key":"@_user_1","id":{"open_id":"another-bot"}}]);
    mention["event"]["message"]["content"] =
        json!(json!({"text":"@_user_1 /mode orca"}).to_string());
    rt.clone().handle_raw_event(mention).await;
    assert!(rx.try_recv().is_err());
    assert!(
        f.calls
            .lock()
            .unwrap()
            .iter()
            .all(|(name, _)| name == "bots.lark.state")
    );
    rt.clone().handle_raw_event(event("real", "owner")).await;
    rt.clone().handle_raw_event(event("real", "owner")).await;
    let received = timeout(Duration::from_secs(4), rx.recv()).await.unwrap();
    assert_eq!(
        received,
        Some((
            AgentMode::Orca,
            Some(ModeOrigin::from(&msg("origin", "/mode orca")))
        ))
    );
    assert!(rx.try_recv().is_err());
    let config: AgentConfig = toml::from_str(&f.config()).unwrap();
    assert_eq!(config.agent.mode, AgentMode::Orca);
    assert_eq!(config.orca.bot_id.as_deref(), Some("master"));
    assert_eq!(
        rt.store
            .get_session(&hub_session_key("other"))
            .unwrap()
            .unwrap()
            .session_id,
        "home-old"
    );
    assert!(f.calls.lock().unwrap().iter().all(|(m, _)| matches!(
        m.as_str(),
        "status.get" | "bots.list" | "bots.chats" | "bots.lark.state"
    )));
    assert!(
        f.history.lock().unwrap().sent.is_empty(),
        "no extra pending receipt"
    );
}

#[tokio::test]
async fn hub_switch_consumes_only_the_matching_inherited_bot_change() {
    let (mut f, rt, mut rx) = setup().await;
    bind(&rt, "origin", "home-master");
    *f.apps.lock().unwrap() = json!([{
        "appId":f.api.app_id(), "region":"feishu", "botId":"master",
        "wsState":"connected", "ownerOpenId":"owner"
    }]);
    assert!(observe(&f.bundle, &f.api, Some(&f.client), None, None).is_none());
    let before = f.config();
    rt.process_authorized_message(msg("origin", "/mode orca"))
        .await
        .unwrap();
    let origin = rx.try_recv().unwrap().1.unwrap();
    let after = f.config();
    f.bundle.config = toml::from_str(&after).unwrap();
    origin.verify(&f.bundle, None).unwrap();
    let switch = origin.commit().unwrap();
    assert!(observe(&f.bundle, &f.api, Some(&f.client), None, Some(switch)).is_none());
    assert!(origin.commit().is_none());
    assert!(f.history.lock().unwrap().sent.is_empty());
    let db = rusqlite::Connection::open(&f.bundle.db_path).unwrap();
    let matched: bool = db
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM last_chat_switch WHERE instance=?1
         AND source='feishu' AND sender_open_id='owner' AND chat_id='origin'
         AND before_mode='orca-hub' AND before_bot_id='old'
         AND after_mode='orca' AND after_bot_id='master' AND consumed_at IS NOT NULL)",
            [&f.bundle.config.agent.id],
            |row| row.get(0),
        )
        .unwrap();
    assert!(matched);

    // Repeating even the exact same transition by hand must still alert.
    for raw in [before, after] {
        fs::write(f.bundle.dir.join("agent.toml"), &raw).unwrap();
        f.bundle.config = toml::from_str(&raw).unwrap();
        observe(&f.bundle, &f.api, Some(&f.client), None, None)
            .unwrap()
            .await
            .unwrap();
    }
    let history = f.history.lock().unwrap();
    assert_eq!(history.sent.len(), 2);
    for dm in &history.sent {
        assert_eq!(dm["receive_id"], "owner");
        assert!(
            dm["content"]
                .as_str()
                .unwrap()
                .contains("no matching change record")
        );
    }
}

#[tokio::test]
async fn explicit_name_wins_and_failed_connection_restores_exact_prior_file() {
    let (f, rt, mut rx) = setup().await;
    let original = f.config();
    bind(&rt, "origin", "home-old");
    rt.process_authorized_message(msg("origin", "/MODE ORCA Master"))
        .await
        .unwrap();
    assert_eq!(rx.try_recv().unwrap().0, AgentMode::Orca);
    assert!(f.config().contains("bot_id = \"master\""));
    let change = rt
        .pending_mode_origin
        .lock()
        .await
        .take()
        .unwrap()
        .change
        .unwrap();
    let creds = f.bundle.load_feishu_creds(None).unwrap();
    let mut updated = f.bundle.clone();
    updated.config = toml::from_str(&f.config()).unwrap();
    assert!(
        sync_target(&f.client, &updated, &creds, false, Some(&change))
            .await
            .is_err()
    );
    assert!(
        f.calls
            .lock()
            .unwrap()
            .iter()
            .any(|(m, p)| m == "bots.lark.connectManual" && p["botId"] == "master")
    );
    change.rollback(&f.bundle.dir).unwrap();
    assert_eq!(f.config(), original);
    assert_eq!(
        rt.store
            .get_session(&hub_session_key("origin"))
            .unwrap()
            .unwrap()
            .session_id,
        "home-old"
    );
}

#[tokio::test]
async fn explicit_sync_is_deferred_and_scoped_and_does_not_overwrite_a_newer_selection() {
    for concurrent in [false, true] {
        let (_f, rt, mut rx) = setup().await;
        bind(&rt, "origin", "home-old");
        bind(&rt, "other", "home-old");
        rt.process_authorized_message(msg("origin", "切到 orca Master"))
            .await
            .unwrap();
        assert_eq!(rx.try_recv().unwrap().0, AgentMode::Orca);
        let change = rt
            .pending_mode_origin
            .lock()
            .await
            .take()
            .unwrap()
            .change
            .unwrap();
        let current = |chat: &str| {
            rt.store
                .get_session(&hub_session_key(chat))
                .unwrap()
                .unwrap()
                .session_id
        };
        assert_eq!(current("origin"), "home-old");
        if concurrent {
            bind(&rt, "origin", "new-selection");
        }
        assert_eq!(change.sync_hub_active_target_to_bot().is_ok(), !concurrent);
        assert_eq!(
            current("origin"),
            if concurrent {
                "new-selection"
            } else {
                "home-master"
            }
        );
        assert_eq!(current("other"), "home-old");
    }
}

#[tokio::test]
async fn natural_language_inherits_only_the_senders_chat_and_chat_grants_cannot_handoff() {
    let (f, rt, mut rx) = setup().await;
    bind(&rt, "other", "home-old");
    bind(&rt, "origin", "home-master");
    rt.bundle.write().await.config.access.allow_all = true;
    let mut guest = msg("origin", "切到 orca 模式");
    guest.sender_open_id = "guest".into();
    rt.process_authorized_message(guest).await.unwrap();
    assert!(rx.try_recv().is_err());
    assert!(
        f.calls
            .lock()
            .unwrap()
            .iter()
            .all(|(name, _)| name == "bots.lark.state")
    );
    rt.process_authorized_message(msg("origin", "切到 orca 模式"))
        .await
        .unwrap();
    assert_eq!(rx.try_recv().unwrap().0, AgentMode::Orca);
    assert!(f.config().contains("bot_id = \"master\""));
    assert_eq!(
        f.history.lock().unwrap().sent.len(),
        1,
        "only the guest denial"
    );
}

#[tokio::test]
async fn missing_closed_paused_or_unknown_targets_never_fall_back_to_another_chat_or_default() {
    let (f, rt, mut rx) = setup().await;
    let original = f.config();
    bind(&rt, "other", "home-master");
    for sid in [None, Some("closed"), Some("worktree"), Some("home-master")] {
        if let Some(sid) = sid {
            bind(&rt, "origin", sid);
        }
        if sid == Some("home-master") {
            f.catalog.lock().unwrap()["bots"][0]["paused"] = json!(true);
        }
        rt.process_authorized_message(msg("origin", "/mode orca"))
            .await
            .unwrap();
        assert_eq!(f.config(), original);
    }
    rt.process_authorized_message(msg("origin", "/mode orca Unknown"))
        .await
        .unwrap();
    rt.process_authorized_message(msg("other", "/mode orca Master"))
        .await
        .unwrap();
    let mut synthetic = msg("other", "/mode orca");
    synthetic.sender_open_id = "namo-trigger".into();
    assert!(
        rt.begin_handoff(&synthetic, "master".into(), false)
            .await
            .is_err()
    );
    assert!(rx.try_recv().is_err());
    assert_eq!(f.history.lock().unwrap().sent.len(), 6);
    assert_eq!(f.config(), original);
}

#[tokio::test]
async fn conflicts_and_disappearing_bots_do_not_rebind_or_create() {
    let (f, rt, mut rx) = setup().await;
    let old = f.config();
    bind(&rt, "origin", "home-master");
    f.catalog.lock().unwrap()["bots"][1]["larkApps"] = json!([{"appId":f.api.app_id()}]);
    assert!(
        rt.begin_handoff(&msg("origin", "/mode orca"), "master".into(), false)
            .await
            .is_err()
    );
    assert_eq!(f.config(), old);
    assert!(rx.try_recv().is_err());
    f.catalog.lock().unwrap()["bots"][1]["larkApps"] = json!([]);
    rt.begin_handoff(&msg("origin", "/mode orca"), "master".into(), false)
        .await
        .unwrap();
    let change = rt
        .pending_mode_origin
        .lock()
        .await
        .take()
        .unwrap()
        .change
        .unwrap();
    f.catalog.lock().unwrap()["bots"][0]["id"] = json!("replacement");
    let creds = f.bundle.load_feishu_creds(None).unwrap();
    assert!(
        sync_target(&f.client, &f.bundle, &creds, false, Some(&change))
            .await
            .is_err()
    );
    assert!(
        !f.calls
            .lock()
            .unwrap()
            .iter()
            .any(|(m, _)| m.contains("connect") || m == "bots.create")
    );
    change.rollback(&f.bundle.dir).unwrap();
    assert_eq!(f.config(), old);
}

#[tokio::test]
async fn failed_write_and_rollback_do_not_clobber_later_edits() {
    let (f, _rt, _rx) = setup().await;
    let dir = &f.bundle.dir;
    let path = dir.join("agent.toml");
    let file_count = fs::read_dir(dir).unwrap().count();
    let before = f.config();
    let change = HandoffChange::prepare(before.clone(), "app", "master".into()).unwrap();
    let stage = || {
        ModeOrigin::new("origin".into(), true).staged(
            &f.api,
            &f.bundle,
            change.before.clone(),
            change.after.clone(),
            None,
        )
    };
    let edited = format!("{before}# external edit\n");
    fs::write(&path, &edited).unwrap();
    let failed = stage();
    assert!(failed.apply("owner").is_err());
    assert_eq!(fs::read_to_string(&path).unwrap(), edited);
    fs::write(&path, before).unwrap();
    stage().apply("owner").unwrap();
    assert!(failed.commit().is_none());
    assert!(change.verify(dir, "other").is_err());
    let later = format!("{}# concurrent edit\n", change.after);
    fs::write(&path, &later).unwrap();
    assert!(change.rollback(dir).is_err());
    assert_eq!(fs::read_to_string(&path).unwrap(), later);
    assert_eq!(fs::read_dir(dir).unwrap().count(), file_count);
    let help = format_hub_help();
    assert!(
        help.contains("整个应用") && help.contains("模型回复") && help.contains("一次 Namo 回执")
    );
}

fn paired(f: &Fixture, region: &str, user: &str) -> serde_json::Value {
    json!({"appId":f.api.app_id(),"region":region,"ownerOpenId":user,"botId":"master","wsState":"connected"})
}

#[tokio::test]
async fn only_paired_owner_of_this_app_region_can_switch_hub_without_explicit_grant() {
    for command in [
        "/mode native",
        "切回原生模式",
        "/mode orca",
        "切到 orca 模式",
    ] {
        let (f, rt, mut rx) = setup().await;
        let raw = f.config().replace(
            "allow_users = [\"owner\"]",
            "allow_users = []\nallow_all = true\nallow_chats = [\"origin\"]",
        );
        fs::write(f.bundle.dir.join("agent.toml"), &raw).unwrap();
        rt.bundle.write().await.config = toml::from_str(&raw).unwrap();
        bind(&rt, "origin", "home-master");
        let allowed = paired(&f, "feishu", "owner");
        let mut wrong_app = allowed.clone();
        wrong_app["appId"] = json!("other");
        let mut pending = allowed.clone();
        pending["pairingCode"] = json!("pending");
        for apps in [
            json!([]),
            json!([wrong_app]),
            json!([paired(&f, "lark", "owner")]),
            json!([paired(&f, "feishu", "guest")]),
            json!([allowed, allowed]),
            json!([pending]),
        ] {
            *f.apps.lock().unwrap() = apps;
            rt.process_authorized_message(msg("origin", command))
                .await
                .unwrap();
            assert!(rx.try_recv().is_err(), "{command}");
            assert_eq!(f.config(), raw);
        }
        *f.apps.lock().unwrap() = json!([allowed]);
        rt.process_authorized_message(msg("origin", command))
            .await
            .unwrap();
        let (mode, origin) = rx.try_recv().unwrap();
        assert_eq!(
            mode,
            if command.contains("orca") {
                AgentMode::Orca
            } else {
                AgentMode::Native
            }
        );
        assert_eq!(
            f.history.lock().unwrap().sent.len(),
            6,
            "denials only, no pre-ack"
        );
        assert!(origin.unwrap().fail().await);
        assert_eq!(f.config(), raw);
    }
}

#[tokio::test]
async fn hub_native_compare_and_replace_preserves_a_concurrent_edit() {
    let (f, rt, mut rx) = setup().await;
    let message = msg("origin", "/mode native");
    let before = rt.handoff_snapshot(&f.bundle, &message).await.unwrap();
    let change = crate::feishu::mode::prepare(
        &message,
        &f.api,
        &f.bundle,
        before.clone(),
        AgentMode::Native,
        None,
    )
    .unwrap();
    let edited = format!("{before}# external update\n");
    fs::write(f.bundle.dir.join("agent.toml"), &edited).unwrap();
    assert!(change.apply(&message.sender_open_id).is_err());
    assert_eq!(f.config(), edited);
    assert!(rx.try_recv().is_err());
}

#[tokio::test]
async fn later_disconnect_after_confirmed_selection_never_rewinds_hub_or_config() {
    let (f, rt, mut rx) = setup().await;
    bind(&rt, "origin", "home-old");
    rt.process_authorized_message(msg("origin", "/mode orca Master"))
        .await
        .unwrap();
    let origin = rx.try_recv().unwrap().1.unwrap();
    let change = rt
        .pending_mode_origin
        .lock()
        .await
        .take()
        .unwrap()
        .change
        .unwrap();
    let config = f.config();
    change.sync_hub_active_target_to_bot().unwrap();
    origin.commit();
    bind(&rt, "origin", "newer-choice");
    assert!(!origin.fail().await);
    assert_eq!(f.config(), config);
    assert_eq!(
        rt.store
            .get_session(&hub_session_key("origin"))
            .unwrap()
            .unwrap()
            .session_id,
        "newer-choice"
    );
    assert!(f.history.lock().unwrap().sent.is_empty());
}
