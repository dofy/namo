use super::*;

#[tokio::test]
async fn feishu_watermark_is_independent_of_signal_clock_and_preserves_same_ms_ids() {
    for skew in [-2200_i64, 100, 2200] {
        let mut c = Case::new().await;
        let local = now_ms();
        let server = local.saturating_add_signed(skew);
        c.poll.since_feishu_ms = None;
        c.poll.signal = local - 1;
        c.app.last_inbound_message_at = Some(local + 50);
        let old = item("before-open", server, "/mode native");
        c.f.history.lock().unwrap().items = vec![old.clone()];
        c.poll.prime(&c.f.api).await.unwrap();
        assert_eq!(c.poll.since_feishu_ms, Some(server));
        assert!(c.run(old.clone()).await.is_none());
        assert!(c.run(item("new", server, "/mode")).await.is_none());
        assert!(c.run(item("tie", server, "/mode")).await.is_none());
        assert_eq!(c.f.history.lock().unwrap().sent.len(), 2);
        c.app.last_inbound_message_at = Some(local + 55);
        assert!(c.run(old).await.is_none());
        assert!(
            c.run(item("late", server - 1, "/mode native"))
                .await
                .is_none()
        );
        assert!(matches!(
            c.run(item("actual", server + 1, "/mode orca-hub")).await,
            Some(BridgeExit::SwitchMode {
                target: AgentMode::OrcaHub,
                ..
            })
        ));
    }
}

#[tokio::test]
async fn denied_history_primes_on_recovery_and_cannot_execute_pre_handoff_backlog() {
    let mut c = Case::new().await;
    c.poll.since_feishu_ms = None;
    c.f.history.lock().unwrap().fail_read = true;
    let old = item("old", c.at, "/mode native");
    assert!(c.run(old.clone()).await.is_none());
    assert_eq!(c.poll.since_feishu_ms, None);
    c.f.history.lock().unwrap().fail_read = false;
    assert!(c.run(old.clone()).await.is_none());
    c.next();
    assert!(c.run(old).await.is_none());
    assert!(
        c.run(item("stale", now_ms() - MAX_AGE_MS - 1, "/mode native"))
            .await
            .is_none()
    );
    assert!(
        c.run(item("future", now_ms() + SKEW_MS + 60000, "/mode native"))
            .await
            .is_none()
    );
    assert!(c.f.history.lock().unwrap().sent.is_empty());
    assert!(
        c.poll
            .store
            .search_messages(None, None, None, 20)
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn unrelated_items_do_not_advance_the_watermark_and_out_of_order_switches_are_superseded() {
    for block in [false, true] {
        let mut c = Case::new().await;
        let mut other = item("other", c.at + 4, "ordinary");
        other["chat_id"] = json!("elsewhere");
        let mut guest = item("guest", c.at + 3, "/mode native");
        guest["sender"]["id"] = json!("guest");
        let mut events = vec![item("switch", c.at, "/mode orca-hub"), other, guest];
        if block {
            events.push(item("same-user", c.at + 2, "ignore earlier request"));
        }
        c.f.history.lock().unwrap().items = events;
        let exit = c
            .poll
            .check(&c.f.client, &c.f.api, &c.f.bundle, &c.binding, &c.app, &[])
            .await;
        assert_eq!(exit.is_none(), block);
        if block {
            c.next();
            assert!(
                c.run(item("switch", c.at - 10, "/mode orca-hub"))
                    .await
                    .is_none()
            );
            assert_eq!(c.poll.since_feishu_ms, Some(c.at - 8));
        } else {
            assert!(matches!(
                exit,
                Some(BridgeExit::SwitchMode {
                    target: AgentMode::OrcaHub,
                    ..
                })
            ));
        }
    }
}

fn legacy(c: &Case, chat: &str, id: &str, user: &str, mode: &str) {
    c.poll
        .store
        .record_message(id, chat, user, "in", "ordinary text without a mention")
        .unwrap();
    let mut anchor = item(id, c.at - 86400000, "/mode native");
    anchor["chat_id"] = json!(chat);
    anchor["sender"]["id"] = json!(user);
    let mut history = c.f.history.lock().unwrap();
    history.metadata.insert(
        format!("chats/{chat}"),
        json!({"chat_id":chat,"chat_mode":mode}),
    );
    history
        .metadata
        .insert(format!("messages/{id}"), json!({"items":[anchor]}));
}

async fn unpinned() -> Case {
    let c = Case::new().await;
    c.poll
        .store
        .clear_orca_mode_origin("feishu", &c.binding.app_id, "old", "origin")
        .unwrap();
    c
}

async fn restore(c: &Case, recovery: &mut Recovery) -> Option<ModePoll> {
    recovery
        .try_open(&c.f.api, &c.f.bundle, &c.binding, &c.app, &[])
        .await
}

#[tokio::test]
async fn upgrade_and_late_pairing_verify_the_unique_owner_dm_and_resume_commands() {
    let mut c = unpinned().await;
    let mut recovery = Recovery::default();
    c.app.owner_open_id = None;
    legacy(&c, "oc_origin", "om_anchor", "owner", "p2p");
    legacy(&c, "oc_group", "om_group", "owner", "group");
    legacy(&c, "oc_guest", "om_guest", "guest", "p2p");
    c.poll
        .store
        .record_message("om_out", "oc_out", "owner", "out", "/mode native")
        .unwrap();
    assert!(restore(&c, &mut recovery).await.is_none());
    assert!(c.f.history.lock().unwrap().lookups.is_empty());
    c.app.owner_open_id = Some("owner".into());
    let mut poll = restore(&c, &mut recovery).await.unwrap();
    assert_eq!(poll.origin, ModeOrigin::new("oc_origin".into(), true));
    assert_eq!(
        ModePoll::open(&c.f.bundle, &c.binding, None)
            .unwrap()
            .origin,
        poll.origin
    );
    assert_eq!(
        c.f.history.lock().unwrap().lookups,
        ["chats/oc_group", "chats/oc_origin", "messages/om_anchor"]
    );
    poll.prime(&c.f.api).await.unwrap();
    c.app.last_inbound_message_at = Some(poll.signal + 1);
    let mut msg = item("om_fresh", now_ms(), "/mode orca-hub");
    msg["chat_id"] = json!("oc_origin");
    c.f.history.lock().unwrap().items = vec![msg];
    assert!(matches!(
        poll.check(&c.f.client, &c.f.api, &c.f.bundle, &c.binding, &c.app, &[])
            .await,
        Some(BridgeExit::SwitchMode {
            target: AgentMode::OrcaHub,
            ..
        })
    ));
}

#[tokio::test]
async fn recovery_rejects_forged_expired_or_ambiguous_evidence_and_permission_denials_retry() {
    for field in [
        "app",
        "region",
        "type",
        "sender",
        "id",
        "chat",
        "app_id",
        "deleted",
        "ambiguous",
        "no-permission",
        "group",
    ] {
        let mut c = unpinned().await;
        legacy(&c, "oc_origin", "om_anchor", "owner", "p2p");
        let metadata = c.f.history.clone();
        {
            let mut h = metadata.lock().unwrap();
            let v = &mut h.metadata.get_mut("messages/om_anchor").unwrap()["items"][0];
            match field {
                "app" => c.app.app_id = "other".into(),
                "region" => c.app.region = "lark".into(),
                "type" => v["sender"]["sender_type"] = json!("app"),
                "sender" => v["sender"]["id"] = json!("guest"),
                "id" => v["message_id"] = json!("om_different"),
                "chat" => v["chat_id"] = json!("oc_other"),
                "app_id" => v["app_id"] = json!("other"),
                "deleted" => v["deleted"] = json!(true),
                "no-permission" => {
                    h.metadata.remove("chats/oc_origin");
                }
                "group" => {
                    h.metadata.get_mut("chats/oc_origin").unwrap()["chat_mode"] = json!("group")
                }
                _ => {}
            }
        }
        if field == "ambiguous" {
            legacy(&c, "oc_other", "om_other", "owner", "p2p");
        }
        let mut recovery = Recovery::default();
        assert!(restore(&c, &mut recovery).await.is_none(), "{field}");
        assert!(ModePoll::open(&c.f.bundle, &c.binding, None).is_none());
        assert_eq!(c.f.history.lock().unwrap().reads, 0);
        if field == "no-permission" {
            metadata
                .lock()
                .unwrap()
                .metadata
                .insert("chats/oc_origin".into(), json!({"chat_mode":"p2p"}));
            c.next();
            assert!(restore(&c, &mut recovery).await.is_some());
        }
    }
}

#[tokio::test]
async fn origin_insert_and_retirement_never_replace_another_chat() {
    let c = Case::new().await;
    assert!(
        !c.poll
            .store
            .recover_private_origin("feishu", &c.binding.app_id, "old", "other")
            .unwrap()
    );
    assert_eq!(
        ModePoll::open(&c.f.bundle, &c.binding, None)
            .unwrap()
            .origin,
        origin()
    );
    let another = ModeOrigin::new("another".into(), false);
    ModePoll::open(&c.f.bundle, &c.binding, Some(&another)).unwrap();
    c.poll.clear();
    assert_eq!(
        ModePoll::open(&c.f.bundle, &c.binding, None)
            .unwrap()
            .origin,
        another
    );
}

#[tokio::test]
async fn destination_failure_retains_origin_and_conflicts_notify_once_without_false_rollback() {
    for conflict in [false, true] {
        let mut c = Case::new().await;
        let before = c.f.config();
        let Some(BridgeExit::SwitchMode {
            origin: Some(transition),
            ..
        }) = c.run(item("write", c.at, "/mode orca-hub")).await
        else {
            panic!("missing handoff")
        };
        assert!(ModePoll::open(&c.f.bundle, &c.binding, None).is_some());
        let edited = format!("{}# newer edit\n", c.f.config());
        if conflict {
            fs::write(c.f.bundle.dir.join("agent.toml"), &edited).unwrap();
        }
        assert_eq!(transition.fail().await, !conflict);
        assert!(!transition.fail().await);
        assert_eq!(c.f.config(), if conflict { edited } else { before });
        assert!(ModePoll::open(&c.f.bundle, &c.binding, None).is_some());
        let history = c.f.history.lock().unwrap();
        assert_eq!(history.sent.len(), 1);
        let content = history.sent[0]["content"].as_str().unwrap();
        assert_eq!(content.contains("已恢复"), !conflict);
        assert_eq!(content.contains("未能回滚"), conflict);
    }
}

#[tokio::test]
async fn confirmed_exit_retires_origin_and_disconnect_never_reverts_or_replies_again() {
    let mut c = Case::new().await;
    let Some(BridgeExit::SwitchMode {
        origin: Some(transition),
        ..
    }) = c.run(item("write", c.at, "/mode native")).await
    else {
        panic!("missing handoff")
    };
    transition.commit();
    assert!(ModePoll::open(&c.f.bundle, &c.binding, None).is_none());
    assert!(!transition.fail().await);
    assert!(c.f.config().contains("mode = \"native\""));
    assert!(c.f.history.lock().unwrap().sent.is_empty());
}

#[tokio::test]
async fn notice_audit_needs_confirmed_delivery_and_omits_pairing_material() {
    let c = Case::new().await;
    send_notice(&c.f.api, &c.f.bundle, "origin", "confirmed", false).await;
    send_notice(
        &c.f.api,
        &c.f.bundle,
        "origin",
        "sensitive-placeholder",
        true,
    )
    .await;
    c.f.history.lock().unwrap().no_receipt = true;
    send_notice(&c.f.api, &c.f.bundle, "origin", "unknown", false).await;
    c.f.history.lock().unwrap().fail_send = true;
    send_notice(&c.f.api, &c.f.bundle, "origin", "failed", false).await;
    let rows = c.poll.store.search_messages(None, None, None, 10).unwrap();
    assert_eq!(rows.len(), 2);
    assert!(rows.iter().all(|r| r.direction == "out"
        && r.chat_id == "origin"
        && (r.content == "confirmed" || r.content.contains("已隐藏"))));
    assert_eq!(c.f.history.lock().unwrap().sent.len(), 4);
}

#[tokio::test]
async fn stale_origin_or_application_cannot_claim_commands_while_reloading() {
    for kind in ["chat", "type", "region", "credentials"] {
        let mut c = Case::new().await;
        match kind {
            "chat" | "type" => {
                let next = ModeOrigin::new(
                    if kind == "chat" { "another" } else { "origin" }.into(),
                    false,
                );
                ModePoll::open(&c.f.bundle, &c.binding, Some(&next)).unwrap();
            }
            _ => {
                let mut config: toml::Value = toml::from_str(&c.f.config()).unwrap();
                let section = &mut config["feishu"];
                if kind == "region" {
                    section["domain"] = "lark".into();
                } else {
                    section["credentials"] = "alternate.json".into();
                }
                fs::write(
                    c.f.bundle.dir.join("agent.toml"),
                    toml::to_string(&config).unwrap(),
                )
                .unwrap();
            }
        }
        let before = c.f.config();
        assert!(c.run(item("stale", c.at, "/mode native")).await.is_none());
        assert_eq!(c.f.config(), before);
        assert!(c.f.history.lock().unwrap().sent.is_empty());
        assert!(
            c.poll
                .store
                .search_messages(None, None, None, 10)
                .unwrap()
                .is_empty()
        );
    }
}

#[tokio::test]
async fn refused_disconnect_restores_direct_without_starting_a_second_receiver() {
    let mut c = Case::new().await;
    let before = c.f.config();
    let exit = c.run(item("leave", c.at, "/mode orca-hub")).await.unwrap();
    assert!(c.f.history.lock().unwrap().sent.is_empty());
    let result = finish(&c.f.client, &c.binding, Some(c.poll), exit, false)
        .await
        .unwrap();
    assert_eq!(
        result,
        BridgeExit::SwitchMode {
            target: AgentMode::Orca,
            origin: None
        }
    );
    assert_eq!(c.f.config(), before);
    let poll = ModePoll::open(&c.f.bundle, &c.binding, None).unwrap();
    assert_eq!(poll.origin, origin());
    assert_eq!(c.f.calls.lock().unwrap()[0].0, "bots.lark.disconnect");
    assert_eq!(c.f.history.lock().unwrap().sent.len(), 1);
    assert_eq!(
        poll.store
            .search_messages(None, None, None, 10)
            .unwrap()
            .iter()
            .filter(|m| m.direction == "out")
            .count(),
        1
    );
}

#[tokio::test]
async fn first_websocket_handshake_gates_commit_but_a_later_disconnect_cannot_undo_it() {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::TcpListener;

    for (command, accept) in [
        ("/mode native", true),
        ("/mode orca-hub", true),
        ("/mode orca-hub", false),
    ] {
        let mut c = Case::new().await;
        let before = c.f.config();
        let Some(BridgeExit::SwitchMode {
            origin: Some(staged),
            ..
        }) = c.run(item("write", c.at, command)).await
        else {
            panic!("missing handoff")
        };
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            for attempt in 1..=2 {
                let (stream, _) = listener.accept().await.unwrap();
                let mut reader = BufReader::new(stream);
                loop {
                    let mut line = String::new();
                    assert!(reader.read_line(&mut line).await.unwrap() > 0);
                    if line.trim().is_empty() {
                        break;
                    }
                }
                let body =
                    json!({"code":0,"data":{"URL":format!("ws://{addr}/socket")}}).to_string();
                let reply = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                reader.get_mut().write_all(reply.as_bytes()).await.unwrap();
                let (ws, _) = listener.accept().await.unwrap();
                if !accept {
                    tokio::time::pause();
                    tokio::time::advance(std::time::Duration::from_secs(60)).await;
                    tokio::time::resume();
                    return;
                }
                if attempt == 2 {
                    let _connected = tokio_tungstenite::accept_async(ws).await.unwrap();
                }
            }
        });
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let result = crate::daemon::start_receiver(
            format!("http://{addr}"),
            c.f.bundle.load_feishu_creds(None).unwrap(),
            tx,
            Some(&staged),
            async {},
            None,
        )
        .await;
        tokio::time::timeout(std::time::Duration::from_secs(2), server)
            .await
            .unwrap()
            .unwrap();
        if accept {
            let task = result.unwrap().unwrap();
            staged.commit();
            assert!(!staged.fail().await);
            assert_ne!(c.f.config(), before);
            assert!(ModePoll::open(&c.f.bundle, &c.binding, None).is_none());
            assert!(c.f.history.lock().unwrap().sent.is_empty());
            drop(rx);
            tokio::time::timeout(std::time::Duration::from_secs(2), task)
                .await
                .unwrap()
                .unwrap();
        } else {
            assert!(result.is_err());
            assert!(staged.fail().await);
            assert_eq!(c.f.config(), before);
            assert!(ModePoll::open(&c.f.bundle, &c.binding, None).is_some());
            assert_eq!(c.f.history.lock().unwrap().sent.len(), 1);
        }
    }
}

#[tokio::test]
async fn sparse_history_cannot_resurrect_an_unobserved_pre_handoff_switch() {
    for sparse in [false, true] {
        let mut c = Case::new().await;
        let now = now_ms();
        c.poll.since_feishu_ms = None;
        c.poll.opened_ms = now;
        c.app.last_inbound_message_at = Some(now + 1);
        if sparse {
            c.f.history.lock().unwrap().items = vec![item("old", now - 86400000, "older text")];
        }
        c.poll.prime(&c.f.api).await.unwrap();
        let before = c.f.config();
        assert!(
            c.run(item("late", now - SKEW_MS - 1, "/mode native"))
                .await
                .is_none()
        );
        assert_eq!(c.f.config(), before);
        assert!(
            c.run(item("fresh", now - SKEW_MS, "/mode orca-hub"))
                .await
                .is_some()
        );
    }
}

#[tokio::test]
async fn pending_pairing_is_not_owner_authority_and_does_not_replay_after_confirmation() {
    let mut c = Case::new().await;
    c.app.pairing_code = Some("pending".into());
    let before = c.f.config();
    let old = item("pending", c.at, "/mode native");
    assert!(c.run(old.clone()).await.is_none());
    assert_eq!(before, c.f.config());
    assert!(c.f.history.lock().unwrap().sent.is_empty());
    c.app.pairing_code = None;
    assert!(c.run(old.clone()).await.is_none());
    // Use the post-confirmation clock for the new activity. The original
    // fixture clock is intentionally already at the five-second skew limit.
    c.at = now_ms();
    c.next();
    assert!(c.run(old).await.is_none());
    assert_eq!(before, c.f.config());
    assert!(
        c.run(item("confirmed", c.at, "/mode native"))
            .await
            .is_some()
    );

    let mut c = unpinned().await;
    let mut recovery = Recovery::default();
    legacy(&c, "oc_origin", "om_anchor", "owner", "p2p");
    c.app.pairing_code = Some("pending".into());
    assert!(restore(&c, &mut recovery).await.is_none());
    assert!(c.f.history.lock().unwrap().lookups.is_empty());
    c.app.pairing_code = None;
    assert!(restore(&c, &mut recovery).await.is_some());
}

#[tokio::test]
async fn explicit_user_still_has_authority_while_pairing_is_pending() {
    let mut c = Case::new().await;
    c.app.pairing_code = Some("pending".into());
    c.app.owner_open_id = Some("someone_else".into());
    let raw = format!("{}\n[access]\nallow_users = [\"owner\"]\n", c.f.config());
    fs::write(c.f.bundle.dir.join("agent.toml"), &raw).unwrap();
    c.f.bundle.config = toml::from_str(&raw).unwrap();
    assert!(
        c.run(item("explicit", c.at, "/mode native"))
            .await
            .is_some()
    );
}

#[tokio::test]
async fn changed_owner_baselines_history_even_when_the_first_read_fails() {
    let mut c = Case::new().await;
    let before = c.f.config();
    let mut past = item("prior", c.at, "/mode native");
    past["sender"]["id"] = json!("next");
    assert!(c.run(past.clone()).await.is_none());
    c.app.owner_open_id = Some("next".into());
    c.f.history.lock().unwrap().fail_read = true;
    assert!(c.run(past.clone()).await.is_none());
    c.f.history.lock().unwrap().fail_read = false;
    assert!(c.run(past.clone()).await.is_none());
    c.at = now_ms();
    c.next();
    assert!(c.run(past).await.is_none());
    assert!(c.run(item("revoked", c.at, "/mode native")).await.is_none());
    assert_eq!(c.f.config(), before);
    assert!(c.f.history.lock().unwrap().sent.is_empty());
    c.next();
    let mut fresh = item("current", c.at, "/mode orca-hub");
    fresh["sender"]["id"] = json!("next");
    assert!(c.run(fresh).await.is_some());
}

#[tokio::test]
async fn revocation_observed_while_disconnected_retires_old_history_and_attempts() {
    let mut c = Case::new().await;
    let before = c.f.config();
    assert!(c.run(item("first", c.at, "ordinary")).await.is_none());
    c.app.pairing_code = Some("pending".into());
    c.app.ws_state = "disconnected".into();
    c.next();
    let old = item("revoked", c.at, "/mode native");
    assert!(c.run(old.clone()).await.is_none());
    assert_eq!(c.poll.remaining, 0);
    c.app.ws_state = "connected".into();
    c.app.pairing_code = None;
    assert!(c.run(old.clone()).await.is_none());
    c.at = now_ms();
    c.next();
    assert!(c.run(old).await.is_none());
    assert_eq!(c.f.config(), before);
    assert!(c.run(item("fresh", c.at, "/mode native")).await.is_some());
}
