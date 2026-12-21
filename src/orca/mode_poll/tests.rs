use super::*;
use crate::config::AgentMode;
use crate::orca::fixture::Fixture;
use serde_json::json;
use std::fs;

fn item(id: &str, at: u64, text: &str) -> Value {
    json!({
        "chat_id":"origin", "message_id":id, "msg_type":"text", "create_time":at.to_string(),
        "sender":{"sender_type":"user","id_type":"open_id","id":"owner"},
        "deleted":false, "updated":false, "body":{"content":json!({"text":text}).to_string()}
    })
}

fn origin() -> ModeOrigin {
    ModeOrigin::new("origin".into(), true)
}

struct Case {
    f: Fixture,
    poll: ModePoll,
    app: OrcaLarkAppStatus,
    binding: HandoffBinding,
    at: u64,
}

impl Case {
    async fn new() -> Self {
        let f = Fixture::new().await;
        let at = now_ms() - 5000;
        let binding = HandoffBinding {
            configured: crate::orca::BindingConfig::Auto,
            bot_id: "old".into(),
            bot_name: "Engineer Codex".into(),
            app_id: f.api.app_id().into(),
            feishu_app_name: None,
            region: "feishu".into(),
            ws_state: "connected".into(),
            pairing_code: None,
            status: "connected".into(),
        };
        let app = serde_json::from_value(json!({
            "appId":binding.app_id,"botId":binding.bot_id,"region":"feishu","ownerOpenId":"owner",
            "wsState":"connected","botOpenId":"my-bot","lastInboundMessageAt":at
        }))
        .unwrap();
        let mut poll = ModePoll::open(&f.bundle, &binding, Some(&origin())).unwrap();
        poll.since_feishu_ms = Some(at - 100);
        poll.opened_ms = at - 100;
        poll.signal = at - 100;
        Self {
            f,
            poll,
            app,
            binding,
            at,
        }
    }

    async fn run(&mut self, message: Value) -> Option<BridgeExit> {
        self.f.history.lock().unwrap().items = vec![message];
        let app = bound_app(std::slice::from_ref(&self.app), &self.binding)?;
        self.poll
            .check(
                &self.f.client,
                &self.f.api,
                &self.f.bundle,
                &self.binding,
                app,
                &[],
            )
            .await
    }

    fn next(&mut self) {
        self.at += 10;
        self.app.last_inbound_message_at = Some(self.at);
    }
}

#[tokio::test]
async fn reload_mismatch_is_visible_in_verified_chat_and_local_status_until_resynced() {
    use crate::orca::handle_orca_ipc_conn;
    use std::sync::Arc;
    use tokio::net::UnixListener;
    use tokio::sync::RwLock;

    let mut c = Case::new().await;
    let original = c.f.config();
    let creds = c.f.bundle.load_feishu_creds(None).unwrap();
    *c.f.apps.lock().unwrap() = json!([{
        "appId":creds.app_id, "botId":"old", "botName":"Engineer Codex",
        "region":"feishu", "wsState":"connected", "ownerOpenId":"owner"
    }]);
    let listener = UnixListener::bind(&c.f.bundle.ipc_socket).unwrap();
    for (selector, mismatch) in [("master", true), ("old", false)] {
        let raw = format!("{original}\nbot_id = \"{selector}\"\n");
        fs::write(c.f.bundle.dir.join("agent.toml"), &raw).unwrap();
        c.f.bundle.config = toml::from_str(&raw).unwrap();
        let ok = c.binding.reload(&c.f.client, &c.f.bundle, &creds, false).await;
        assert_eq!(ok, !mismatch);
        assert_eq!(c.binding.mismatched(), mismatch);
        assert_eq!(c.binding.bot_id, "old");
        assert_eq!(c.f.config(), raw);

        let (cli, ()) = tokio::join!(crate::doctor::daemon_status(&c.f.bundle), async {
            let (stream, _) = listener.accept().await.unwrap();
            let ipc_state =
                crate::orca::OrcaIpcState::new(c.binding.clone(), Some(c.f.client.clone()));
            handle_orca_ipc_conn(stream, Arc::new(RwLock::new(ipc_state)))
                .await
                .unwrap();
        });
        assert!(cli.contains("linked=Engineer Codex (old)"));
        assert_eq!(cli.contains("binding mismatch"), mismatch);
        assert_eq!(cli.contains("re-run with the intended bot, or restore agent.toml"), mismatch);
        assert_eq!(cli.contains("configured=Master (master)"), mismatch);
        assert!(!cli.contains(&creds.app_secret));

        c.run(item(selector, c.at, "/status")).await;
        c.next();
        let history = c.f.history.lock().unwrap();
        let text = history.sent.last().unwrap()["content"].as_str().unwrap();
        assert!(text.contains("实际绑定：Engineer Codex (old)"));
        assert_eq!(text.contains("配置 Bot：Master (master)"), mismatch);
        assert_eq!(text.contains("恢复 agent.toml"), mismatch);
        assert!(!text.contains(&creds.app_secret));
    }
    assert_eq!(c.f.history.lock().unwrap().sent.len(), 2);
    assert!(c.f.calls.lock().unwrap().iter().all(|(m, _)| {
        matches!(m.as_str(), "bots.list" | "bots.lark.state")
    }));
}

#[tokio::test]
async fn trusted_switch_is_persisted_once_before_the_receiving_runtime_confirms() {
    for (cmd, target) in [
        ("/mode native", AgentMode::Native),
        ("/MODE OrCa-HuB", AgentMode::OrcaHub),
        ("切回原生模式", AgentMode::Native),
    ] {
        let mut c = Case::new().await;
        let msg = item("first", c.at, cmd);
        assert_eq!(
            c.run(msg.clone()).await,
            Some(BridgeExit::SwitchMode {
                target,
                origin: Some(origin()),
            })
        );
        assert_eq!(
            toml::from_str::<crate::config::AgentConfig>(&c.f.config())
                .unwrap()
                .agent
                .mode,
            target
        );
        assert!(c.f.history.lock().unwrap().sent.is_empty());
        assert!(
            !c.poll
                .store
                .record_message("first", "origin", "owner", "in", cmd)
                .unwrap()
        );
        c.next();
        assert!(c.run(msg).await.is_none());
        assert!(c.f.calls.lock().unwrap().is_empty());
    }
}

#[tokio::test]
async fn only_committed_direct_exits_suppress_the_matching_owner_dm() {
    use crate::orca::owner_alert::observe;
    for case in [
        "committed",
        "rolled-back",
        "different-bot",
        "different-baseline",
    ] {
        let mut c = Case::new().await;
        *c.f.apps.lock().unwrap() = json!([{
            "appId":c.f.api.app_id(), "botId":"old", "region":"feishu",
            "wsState":"connected", "ownerOpenId":"owner"
        }]);
        let mut baseline = c.f.bundle.clone();
        if case == "different-baseline" {
            baseline.config.orca.bot_id = Some("unobserved".into());
        }
        assert!(observe(&baseline, &c.f.api, Some(&c.f.client), None, None).is_none());
        let Some(BridgeExit::SwitchMode {
            origin: Some(origin),
            ..
        }) = c.run(item("switch", c.at, "/mode native")).await
        else {
            panic!("verified direct exit missing");
        };
        let raw = c.f.config();
        if case == "rolled-back" {
            assert!(origin.fail().await);
            fs::write(c.f.bundle.dir.join("agent.toml"), &raw).unwrap();
        }
        let switch = origin.commit();
        assert_eq!(switch.is_none(), case == "rolled-back");
        if let Some(s) = &switch {
            assert_eq!(s.sender_open_id, "owner");
            assert_eq!(s.chat_id, "origin");
        }
        if case == "different-bot" {
            fs::write(
                c.f.bundle.dir.join("agent.toml"),
                format!("{raw}\nbot_id = \"master\"\n"),
            )
            .unwrap();
        }
        c.f.bundle.config = toml::from_str(&c.f.config()).unwrap();
        let dm = observe(&c.f.bundle, &c.f.api, Some(&c.f.client), None, switch);
        if case == "committed" {
            assert!(dm.is_none());
            assert!(c.f.history.lock().unwrap().sent.is_empty());
        } else {
            dm.unwrap().await.unwrap();
            let history = c.f.history.lock().unwrap();
            let message = history.sent.last().unwrap();
            assert_eq!(message["receive_id"], "owner");
            assert!(
                message["content"]
                    .as_str()
                    .unwrap()
                    .contains("no matching change record")
            );
        }
    }
}

#[tokio::test]
async fn direct_bot_requests_only_guide_once_per_id_even_on_unknown_send_outcome() {
    let mut c = Case::new().await;
    let before = c.f.config();
    c.f.catalog.lock().unwrap()["bots"]
        .as_array_mut()
        .unwrap()
        .extend([
            json!({"id":"other","name":"Engineer AGY"}),
            json!({"id":"product","name":"PM"}),
        ]);
    for (n, text) in [
        "/bot master",
        "/bot master",
        "/bot",
        "/BOT Engineer Codex",
        "/mode orca Master",
        "切到 orca Engineer Codex",
        "切到 Master",
        "找 Master",
        "绑定目标换成 Master",
        "切到 Master，你好",
        "切到第 2 个 bot",
        "切到 Engineer",
        "切到 Engineercodex",
        "切到 产品经理",
        "/bot Unknown",
        "/bot Engineer With A Very Long Multi Word Name 123456789",
        "/mode orca Unknown Engineering Product Service Team",
        "/bot Engineer",
    ]
    .iter()
    .enumerate()
    {
        c.f.history.lock().unwrap().fail_send = n == 0;
        c.f.history.lock().unwrap().no_receipt = n == 1;
        let msg = item(&format!("m{n}"), c.at, text);
        assert_eq!(c.run(msg.clone()).await, None);
        assert_eq!(c.run(msg.clone()).await, None);
        c.next();
        let mut repeated = msg;
        repeated["create_time"] = json!(c.at);
        assert_eq!(c.run(repeated).await, None);
        let state = c.f.history.lock().unwrap();
        assert_eq!(state.sent.len(), n + 1, "{text}");
        assert_eq!(state.sent[n]["receive_id"], "origin");
        assert!(
            state.sent[n]["content"]
                .as_str()
                .unwrap()
                .contains(HUB_HINT)
        );
        drop(state);
        c.next();
    }
    let sent = c.f.history.lock().unwrap().sent.len();
    let audited = c
        .poll
        .store
        .search_messages(None, None, None, 100)
        .unwrap()
        .into_iter()
        .filter(|r| r.direction == "out" && r.content == HUB_HINT)
        .count();
    assert_eq!(
        audited,
        sent - 2,
        "failed and unconfirmed sends have no positive audit"
    );
    assert_eq!(before, c.f.config());
    assert!(
        c.f.calls
            .lock()
            .unwrap()
            .iter()
            .all(|(name, _)| name == "bots.list")
    );
}

#[tokio::test]
async fn ignores_unproven_senders_chats_edits_replies_and_non_commands() {
    let mut c = Case::new().await;
    c.f.bundle.config.access.allow_all = true;
    c.f.bundle.config.access.allow_chats.push("origin".into());
    let before = c.f.config();
    for (key, value) in [
        ("/sender/id", json!("guest")),
        ("/sender/id", json!("")),
        ("/sender/id_type", json!("union_id")),
        ("/sender/sender_type", json!("app")),
        ("/message_id", Value::Null),
        ("/chat_id", json!("another")),
        ("/chat_id", Value::Null),
        ("/msg_type", json!("image")),
        ("/deleted", json!(true)),
        ("/updated", json!(true)),
        ("/create_time", json!(now_ms() - MAX_AGE_MS - 1)),
        ("/create_time", json!(now_ms() + 60000)),
        ("/body/content", json!("/mode native")),
    ] {
        let mut msg = item(key, c.at, "/mode native");
        *msg.pointer_mut(key).unwrap() = value;
        assert!(c.run(msg).await.is_none(), "{key}");
        c.next();
    }
    for field in ["app_id", "parent_id", "root_id", "thread_id"] {
        let mut msg = item(field, c.at, "/mode native");
        msg[field] = json!("other");
        assert!(c.run(msg).await.is_none());
        c.next();
    }
    for text in [
        "/status extra",
        "/help",
        "/bots",
        "/mode native please",
        "/model native",
        "ordinary text",
        "找一下 namo",
        "找 bug",
        "找一下最近的报错",
        "找 Unknown",
        "找 Master 分支的提交",
        "切到深色模式",
        "把数据库换成 postgres",
        "切到 Master 分支",
        "讨论 /bot master",
        "header\n/mode native",
        "引用\n/bot master",
        "“切到 Master”",
        "@_user_1 /mode native",
        "> /mode native",
        "/bot master?",
        "/bot Master 这个命令失效了",
        "/bot Master /mode native",
        "切到 Master？",
    ] {
        assert!(c.run(item(text, c.at, text)).await.is_none(), "{text}");
        c.next();
    }
    c.app.owner_open_id = None;
    assert_eq!(c.run(item("no-owner", c.at, "/mode native")).await, None);
    assert_eq!(before, c.f.config());
    assert!(c.f.history.lock().unwrap().sent.is_empty());
    assert!(
        c.poll
            .store
            .search_messages(None, None, None, 10)
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn only_current_app_activity_can_wake_history_and_failed_reads_retry_boundedly() {
    let mut c = Case::new().await;
    let msg = item("switch", c.at, "/mode native");
    assert!(bound_app(&[c.app.clone(), c.app.clone()], &c.binding).is_none());
    for change in ["appId", "region", "botId"] {
        let mut other = json!({"appId":c.binding.app_id,"botId":"old","region":"feishu"});
        other[change] = json!("other");
        assert!(bound_app(&[serde_json::from_value(other).unwrap()], &c.binding).is_none());
    }
    for t in [
        None,
        Some(c.poll.signal),
        Some(c.poll.signal - 1),
        Some(now_ms() + 60000),
    ] {
        c.app.last_inbound_message_at = t;
        assert_eq!(c.run(msg.clone()).await, None);
    }
    assert_eq!(c.f.history.lock().unwrap().reads, 0);
    c.app.last_inbound_message_at = Some(c.at);
    c.f.history.lock().unwrap().fail_read = true;
    for _ in 0..5 {
        assert_eq!(c.run(msg.clone()).await, None);
    }
    assert_eq!(
        c.f.history.lock().unwrap().reads,
        usize::from(HISTORY_ATTEMPTS)
    );
    c.f.history.lock().unwrap().fail_read = false;
    assert_eq!(c.run(msg).await, None);
    c.next();
    c.f.history.lock().unwrap().fail_read = true;
    let fresh = item("fresh", c.at, "/mode native");
    assert_eq!(c.run(fresh.clone()).await, None);
    c.f.history.lock().unwrap().fail_read = false;
    assert!(matches!(
        c.run(fresh).await,
        Some(BridgeExit::SwitchMode {
            target: AgentMode::Native,
            ..
        })
    ));
    // The mock also offers a recent unscoped lastAsked. It must never be consulted.
    assert!(c.f.calls.lock().unwrap().is_empty());
}

#[tokio::test]
async fn restart_restores_only_the_handoff_chat_and_never_replays_messages() {
    let mut c = Case::new().await;
    let msg = item("same", c.at, "/mode");
    assert_eq!(c.run(msg.clone()).await, None);
    c.poll
        .store
        .record_message("other", "other", "guest", "in", "/mode native")
        .unwrap();
    c.poll = ModePoll::open(&c.f.bundle, &c.binding, None).unwrap();
    c.poll.opened_ms = c.at;
    assert_eq!(c.poll.origin, origin());
    assert_eq!(c.run(msg).await, None);
    c.poll.signal = c.at;
    c.next();
    assert_eq!(c.run(item("same", c.at, "/mode")).await, None);
    c.next();
    assert_eq!(c.run(item("new", c.at, "/mode")).await, None);
    let state = c.f.history.lock().unwrap();
    assert_eq!(state.sent.len(), 2);
    assert!(
        state.sent[0]["content"]
            .as_str()
            .unwrap()
            .contains("Engineer Codex")
    );
    drop(state);
    let mut other = c.binding.clone();
    other.app_id = "other".into();
    assert!(ModePoll::open(&c.f.bundle, &other, None).is_none());
    c.poll.clear();
    assert!(ModePoll::open(&c.f.bundle, &c.binding, None).is_none());
}

#[tokio::test]
async fn explicit_user_and_verified_mention_work_but_a_write_error_keeps_orca() {
    let mut c = Case::new().await;
    c.app.owner_open_id = None;
    c.f.bundle.config.access.allow_users.push("owner".into());
    let mut msg = item("mention", c.at, "@_user_1 /mode native");
    msg["mentions"] = json!([{"key":"@_user_1","id":"wrong"}]);
    assert_eq!(c.run(msg.clone()).await, None);
    c.next();
    msg["create_time"] = json!(c.at);
    msg["mentions"][0]["id"] = json!("my-bot");
    fs::remove_file(c.f.bundle.dir.join("agent.toml")).unwrap();
    assert_eq!(c.run(msg).await, None);
    assert_eq!(c.f.history.lock().unwrap().sent.len(), 1);
}

#[tokio::test]
async fn pending_reload_cannot_grant_stale_permission_or_overwrite_a_mode_change() {
    let mut c = Case::new().await;
    let path = c.f.bundle.dir.join("agent.toml");
    let original = c.f.config();
    c.app.owner_open_id = None;
    c.f.bundle.config.access.allow_users.push("owner".into());
    assert!(c.run(item("revoked", c.at, "/mode native")).await.is_none());
    assert_eq!(c.f.config(), original);
    c.app.owner_open_id = Some("owner".into());
    let edited = original.replace("mode = \"orca\"", "mode = \"orca-hub\"");
    fs::write(path, &edited).unwrap();
    c.next();
    assert!(c.run(item("race", c.at, "/mode native")).await.is_none());
    assert_eq!(c.f.config(), edited);
    assert!(c.f.history.lock().unwrap().sent.is_empty());
}

#[tokio::test]
async fn delayed_history_and_ordinary_newer_text_do_not_resurrect_older_switches() {
    let mut c = Case::new().await;
    assert!(c.run(Value::Null).await.is_none());
    let delayed = item("delayed", c.at, "/mode");
    assert!(c.run(delayed).await.is_none());
    assert_eq!(c.f.history.lock().unwrap().sent.len(), 1);
    c.next();
    c.f.history.lock().unwrap().items = vec![
        item("newest", c.at, "ordinary text"),
        item("older", c.at - 1, "/mode native"),
    ];
    assert!(
        c.poll
            .check(&c.f.client, &c.f.api, &c.f.bundle, &c.binding, &c.app, &[])
            .await
            .is_none()
    );
    c.next();
    assert!(
        c.run(item("older", c.at - 11, "/mode native"))
            .await
            .is_none()
    );
    assert_eq!(c.f.history.lock().unwrap().sent.len(), 1);
}

#[tokio::test]
async fn malformed_newest_skips_to_a_hint_but_still_supersedes_a_switch() {
    for (path, value) in [
        ("/msg_type", Value::Null),
        ("/body/content", Value::Null),
        ("/body/content", json!("not JSON")),
    ] {
        for older in ["/bot Master", "/mode native"] {
            let mut c = Case::new().await;
            let before = c.f.config();
            let mut malformed = item("newest", c.at, "/mode native");
            *malformed.pointer_mut(path).unwrap() = value.clone();
            let mut valid = item("older", c.at - 1, older);
            valid["updated"] = json!(true);
            valid["update_time"] = json!(c.at - 1 + 93);
            c.f.history.lock().unwrap().items = vec![valid, malformed];
            for _ in 0..2 {
                assert!(
                    c.poll
                        .check(&c.f.client, &c.f.api, &c.f.bundle, &c.binding, &c.app, &[])
                        .await
                        .is_none()
                );
            }
            assert_eq!(before, c.f.config());
            let expected = usize::from(older == "/bot Master");
            assert_eq!(c.f.history.lock().unwrap().sent.len(), expected);
            let claims = c.poll.store.search_messages(None, None, None, 10).unwrap();
            assert_eq!(claims.iter().filter(|r| r.direction == "in").count(), expected);
        }
    }
}

#[tokio::test]
async fn one_tick_distinguishes_new_ids_and_duplicates_without_reviving_a_switch() {
    let mut c = Case::new().await;
    let before = c.f.config();
    c.f.history.lock().unwrap().items = vec![
        item("second", c.at, "/bot Master"),
        item("second", c.at, "/bot Master"),
        item("first", c.at - 1, "/bot Master"),
        item("obsolete", c.at - 2, "/mode native"),
    ];
    assert!(
        c.poll
            .check(&c.f.client, &c.f.api, &c.f.bundle, &c.binding, &c.app, &[])
            .await
            .is_none()
    );
    assert_eq!(c.f.history.lock().unwrap().sent.len(), 2);
    assert_eq!(before, c.f.config());
}

#[tokio::test]
async fn group_origin_still_requires_a_verified_bot_mention_after_restart() {
    let mut c = Case::new().await;
    let group = ModeOrigin::new("origin".into(), false);
    ModePoll::open(&c.f.bundle, &c.binding, Some(&group)).unwrap();
    c.poll = ModePoll::open(&c.f.bundle, &c.binding, None).unwrap();
    c.poll.opened_ms = c.at;
    assert_eq!(c.poll.origin, group);
    c.poll.signal = c.at - 1;
    c.f.bundle.config.access.require_mention_in_group = true;
    assert!(c.run(item("plain", c.at, "/mode native")).await.is_none());
    c.next();
    let mut mentioned = item("mention", c.at, "@_user_1 /mode orca-hub");
    mentioned["mentions"] = json!([{"key":"@_user_1","id":"my-bot"}]);
    assert_eq!(
        c.run(mentioned).await,
        Some(BridgeExit::SwitchMode {
            target: AgentMode::OrcaHub,
            origin: Some(group)
        })
    );
}

#[tokio::test]
async fn post_must_be_plain_and_the_only_standalone_text() {
    let mut c = Case::new().await;
    let mut msg = item("post", c.at, "unused");
    msg["msg_type"] = json!("post");
    let line = json!([{"tag":"text","text":"/mode native"}]);
    msg["body"]["content"] = json!(json!({"content":[line,line]}).to_string());
    assert!(c.run(msg.clone()).await.is_none());
    c.next();
    msg["create_time"] = json!(c.at);
    msg["body"]["content"] = json!(json!({"content":[line]}).to_string());
    assert!(matches!(
        c.run(msg).await,
        Some(BridgeExit::SwitchMode {
            target: AgentMode::Native,
            ..
        })
    ));
}

#[tokio::test]
async fn direct_status_command_uses_catalog_bot_name_and_lists_feishu_app_name() {
    let mut c = Case::new().await;
    c.app.bot_name = Some("Feishu App Display".into());
    c.run(item("status-1", c.at, "/status")).await;
    let history = c.f.history.lock().unwrap();
    let text = history.sent.last().unwrap()["content"].as_str().unwrap();
    assert!(text.contains("直连 Engineer Codex"));
    assert!(text.contains("配置 Bot：auto → Engineer Codex (old)"));
    assert!(text.contains("实际绑定：Engineer Codex (old)"));
    assert!(text.contains("飞书应用：Feishu App Display"));
    assert!(!text.contains("直连 Feishu App Display"));
    assert!(!text.contains("实际绑定：Feishu App Display"));
    assert_eq!(c.f.calls.lock().unwrap().len(), 1);
    assert_eq!(c.f.calls.lock().unwrap()[0].0, "bots.list");
}

mod review;
