use super::test_support::{bind, msg, setup};
use super::*;
use crate::orca::fixture::Fixture;

async fn command(f: &Fixture, rt: &OrcaHubRuntime, chat: &str, text: &str) -> String {
    let before = f.history.lock().unwrap().sent.len();
    rt.process_authorized_message(msg(chat, text))
        .await
        .unwrap();
    let history = f.history.lock().unwrap();
    assert_eq!(history.sent.len(), before + 1, "{text}");
    assert!(
        f.calls
            .lock()
            .unwrap()
            .iter()
            .all(|(m, _)| m != "agent.send"),
        "forwarded a command: {text}"
    );
    let post: Value =
        serde_json::from_str(history.sent[before]["content"].as_str().unwrap()).unwrap();
    post["zh_cn"]["content"][0][0]["text"]
        .as_str()
        .unwrap()
        .into()
}

fn bound(rt: &OrcaHubRuntime, chat: &str) -> String {
    rt.store
        .get_session(&hub_session_key(chat))
        .unwrap()
        .unwrap()
        .session_id
}

#[tokio::test]
async fn bot_bounds_distinguish_one_from_seven_and_reject_numeric_id_prefixes() {
    let (f, rt, _rx) = setup().await;
    f.catalog.lock().unwrap()["bots"] = json!([{"id":"12345678-abcd","name":"Master"}]);
    for input in ["/bot 0", "/bot 2", "/bot 12345678"] {
        let reply = command(&f, &rt, "origin", input).await;
        assert!(reply.contains("只有 1 个 Bot，请使用编号 1"), "{reply}");
    }
    f.catalog.lock().unwrap()["bots"] = json!(
        (1..8)
            .map(|i| json!({"id":format!("id-{i}"),"name":format!("Bot {i}")}))
            .collect::<Vec<_>>()
    );
    command(&f, &rt, "origin", "/bots").await;
    for input in ["/bot 0", "/bot 8", "切到 #0"] {
        let reply = command(&f, &rt, "origin", input).await;
        assert!(reply.contains("7 个 Bot，有效范围 1 到 7"), "{reply}");
    }
    command(&f, &rt, "origin", "/bot 7").await;
    assert_eq!(bound(&rt, "origin"), "home-id-7");
}

#[tokio::test]
async fn invalid_numbers_reply_once_in_the_right_list_without_forwarding() {
    let (f, rt, _rx) = setup().await;
    bind(&rt, "origin", "home-master");
    command(&f, &rt, "origin", "/sessions Engineer").await;
    command(&f, &rt, "other", "/bots").await;
    for (chat, input, expected) in [
        ("origin", "/use 0", "只有 1 个会话"),
        ("origin", "/use 12345678", "只有 1 个会话"),
        ("origin", "切到 0", "只有 1 个会话"),
        ("origin", "切到 2，帮我看下进度", "只有 1 个会话"),
        ("origin", "/bot 0", "2 个 Bot，有效范围 1 到 2"),
        ("other", "切到 0", "2 个 Bot，有效范围 1 到 2"),
        ("other", "/bot 3", "2 个 Bot，有效范围 1 到 2"),
        ("other", "切到会话 0", "2 个会话，有效范围 1 到 2"),
    ] {
        let reply = command(&f, &rt, chat, input).await;
        assert!(reply.contains(expected), "{input}: {reply}");
        assert_eq!(reply.lines().count(), 1);
        assert_eq!(bound(&rt, "origin"), "home-master");
        assert!(
            rt.store
                .get_session(&hub_session_key("other"))
                .unwrap()
                .is_none()
        );
    }
    command(&f, &rt, "origin", "/bots").await;
    let reply = command(&f, &rt, "origin", "/use 0").await;
    assert!(reply.contains("只有 1 个会话"), "{reply}");
    let reply = command(&f, &rt, "origin", "切到 0").await;
    assert!(reply.contains("2 个 Bot，有效范围 1 到 2"), "{reply}");
    assert_eq!(bound(&rt, "origin"), "home-master");
}

#[tokio::test]
async fn empty_lists_never_fall_back_to_another_kind_or_an_unfiltered_catalog() {
    let (f, rt, _rx) = setup().await;
    bind(&rt, "origin", "home-master");
    command(&f, &rt, "origin", "/bots").await;
    command(&f, &rt, "origin", "/sessions no-match").await;
    for input in ["/use 0", "/use 2", "切到 2", "切到最后一个"] {
        assert_eq!(
            command(&f, &rt, "origin", input).await,
            "当前没有可用的会话。"
        );
    }
    command(&f, &rt, "origin", "/sessions").await;
    f.catalog.lock().unwrap()["bots"] = json!([]);
    command(&f, &rt, "origin", "/bots").await;
    for input in ["/bot 0", "/bot 1", "切到 1", "切到 0，问下进度"] {
        assert_eq!(
            command(&f, &rt, "origin", input).await,
            "当前没有可用的 Bot。"
        );
    }
    assert_eq!(
        command(&f, &rt, "origin", "/new 0").await,
        "当前没有可用的工作区。"
    );
    assert_eq!(bound(&rt, "origin"), "home-master");
}

#[tokio::test]
async fn ambiguous_bot_commands_round_trip_after_reordering_without_renumbering_lists() {
    let (f, rt, _rx) = setup().await;
    f.catalog.lock().unwrap()["bots"] = json!([
        {"id":"master","name":"Master"},
        {"id":"free","name":"Engineer Freefall"},
        {"id":"pm","name":"PM"},
        {"id":"agy","name":"Engineer AGY"}
    ]);
    bind(&rt, "origin", "home-master");
    command(&f, &rt, "origin", "/bots").await;
    command(&f, &rt, "origin", "/sessions AGY").await;
    let expected =
        "匹配到多个 Bot，请发送以下任一指令：\n- `/bot Engineer Freefall`\n- `/bot Engineer AGY`";
    for input in ["切到 Engineer", "切到 工程师", "/bot Engineer"] {
        assert_eq!(command(&f, &rt, "origin", input).await, expected);
        assert_eq!(bound(&rt, "origin"), "home-master");
    }
    f.catalog.lock().unwrap()["bots"]
        .as_array_mut()
        .unwrap()
        .reverse();
    for (line, sid) in expected.lines().skip(1).zip(["home-free", "home-agy"]) {
        let input = line.split('`').nth(1).unwrap();
        command(&f, &rt, "origin", input).await;
        assert_eq!(bound(&rt, "origin"), sid);
    }
    command(&f, &rt, "origin", "/bot 2").await;
    assert_eq!(bound(&rt, "origin"), "home-free");
    command(&f, &rt, "origin", "切到 1").await;
    assert_eq!(bound(&rt, "origin"), "home-agy");
}

#[tokio::test]
async fn non_unique_bot_names_and_session_labels_offer_direct_id_commands() {
    let (f, rt, _rx) = setup().await;
    f.catalog.lock().unwrap()["bots"] = json!([
        {"id":"0","name":"Engineer A"},
        {"id":"second","name":"EngineerA"}
    ]);
    for (input, prefix) in [
        ("/bot Engineer A", "/bot bot_id:"),
        ("/use Engineer", "/use orca_session_id:home-"),
        ("/use Engineer A", "/use orca_session_id:home-"),
    ] {
        let reply = command(&f, &rt, "origin", input).await;
        for id in ["0", "second"] {
            let choice = format!("{prefix}{id}");
            assert!(reply.contains(&format!("`{choice}`")), "{reply}");
            command(&f, &rt, "origin", &choice).await;
            assert_eq!(bound(&rt, "origin"), format!("home-{id}"));
        }
    }
}

#[test]
fn worktree_numbers_never_match_digits_in_paths() {
    let item = CachedWorktreeItem {
        id: "repo::/tmp/release-0-8".into(),
        project_name: "release".into(),
        display_name: "release".into(),
        branch: "main".into(),
        path: "/tmp/release-0-8".into(),
        chat_count: 0,
    };
    let worktrees = vec![item; 7];
    for selector in [
        "0",
        "#0",
        "8",
        "18446744073709551615",
        "99999999999999999999",
    ] {
        let error = resolve_worktree_choice(&worktrees, selector).unwrap_err();
        assert!(error.contains("有效范围 1 到 7"), "{error}");
    }
    let error = resolve_worktree_choice(&worktrees[..1], "0").unwrap_err();
    assert!(error.contains("只有 1 个工作区"), "{error}");
    assert!(resolve_worktree_choice(&worktrees, "7").is_ok());
}
