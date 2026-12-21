use super::*;
use crate::{Cli, Commands, ServiceCmd, run_cli};
use clap::CommandFactory;
use rusqlite::Connection;

fn parse(args: &[&str]) -> ArgMatches {
    Cli::command()
        .try_get_matches_from(std::iter::once("namo").chain(args.iter().copied()))
        .unwrap()
}

fn agent(home: &Path) -> Guard {
    Guard::detect(Some(home.into()), false, true, |key| key == "CURSOR_AGENT")
}

#[test]
fn markers_require_either_stream_to_be_non_interactive() {
    for &marker in MARKERS {
        for (stdin, stderr) in [(true, true), (true, false), (false, true), (false, false)] {
            let guard = Guard::detect(None, stdin, stderr, |k| k == marker);
            assert_eq!(guard.agent, !stdin || !stderr, "{marker}");
            assert_eq!(guard.markers, [marker]);
        }
    }
    assert!(!Guard::detect(None, false, false, |k| k == "TERM_PROGRAM").agent);
}

const OWNER_ONLY: &[&str] = &[
    "init --yes",
    "mode native --dir .",
    "mode orca --bot Master --dir .",
    "mode hub --dir .",
    "env set A=B --instance test",
    "env set A=B --plain --instance test",
    "env unset A --instance test",
];

const APPROVABLE: &[&str] = &[
    "up --dir .",
    "service install --dir .",
    "service uninstall --dir .",
    "service restart --dir .",
];

const UNGUARDED: &[&str] = &[
    "",
    "mode",
    "status",
    "doctor",
    "version",
    "service status",
    "service logs",
    "ls",
    "attach id",
    "diff id",
    "env list",
    "wait list",
    "cron list",
    "inbox --all",
    "memory lint",
    "recall",
    "card preview",
    "chat",
    "run codex -- test",
    "ask test",
    "send --image image.png --reply-to om_test",
    "card preview --send",
    "card upload-image file",
    "wait timer --in 2m --prompt test",
    "wait gh-ci --pr 1 --prompt test",
    "wait gh-run --run-id 1 --prompt test",
    "wait http --url test --prompt test",
    "wait file --path test --prompt test",
    "wait cancel id",
    "cron add @morning --prompt test",
    "cron pause id",
    "cron resume id",
    "cron rm id",
    "inbox --release id",
    "spawn --worktree --prompt test",
    "_spawn-worker id",
    "steer id test",
    "pr id",
    "rm id",
];

#[tokio::test]
async fn owner_terminal_mode_audit_matches_the_resolved_bot_binding() {
    use crate::orca::{fixture::Fixture, owner_alert::observe};
    let mut f = Fixture::new().await;
    let home = f.bundle.dir.clone();
    f.bundle.db_path = home
        .join("instances")
        .join(&f.bundle.config.agent.id)
        .join("namo.db");
    *f.apps.lock().unwrap() = json!([{
        "appId":f.api.app_id(), "region":"feishu", "botId":"master-id",
        "wsState":"connected", "ownerOpenId":"owner"
    }]);
    *f.catalog.lock().unwrap() = json!({
        "botsEnabled":true, "bots":[{"id":"master-id","name":"Master"}]
    });
    assert!(observe(&f.bundle, &f.api, Some(&f.client), None, None).is_none());

    let args = parse(&[
        "mode",
        "orca",
        "--bot",
        "Master",
        "--dir",
        home.to_str().unwrap(),
    ]);
    Guard::detect(Some(home.to_owned()), true, true, |_| false)
        .check(&args)
        .unwrap();
    let parent: String = Connection::open(&f.bundle.db_path).unwrap().query_row(
        "SELECT parent_process FROM cli_audit WHERE command='mode' AND result='allowed'
         AND json_extract(arguments, '$.target')='orca' AND json_extract(arguments, '$.bot')='Master'",
        [], |row| row.get(0),
    ).unwrap();

    f.bundle.config.orca.bot_id = Some("master-id".into());
    observe(&f.bundle, &f.api, Some(&f.client), None, None)
        .unwrap()
        .await
        .unwrap();
    let history = f.history.lock().unwrap();
    assert_eq!(history.sent.len(), 1);
    let content: Value =
        serde_json::from_str(history.sent[0]["content"].as_str().unwrap()).unwrap();
    let dm = content["text"].as_str().unwrap();
    assert!(dm.contains(&format!("namo mode，父进程：{parent}")));
    assert!(!dm.contains("--bot") && !dm.contains("--dir") && !dm.contains(home.to_str().unwrap()));
}

#[test]
fn new_subcommands_require_an_explicit_policy_review() {
    fn visit(cmd: &clap::Command, prefix: &str) {
        for child in cmd.get_subcommands() {
            let path = format!("{prefix}{}", child.get_name());
            if child.has_subcommands() {
                visit(child, &format!("{path} "));
                continue;
            }
            assert!(
                OWNER_ONLY
                    .iter()
                    .chain(APPROVABLE)
                    .chain(UNGUARDED)
                    .any(|case| {
                        case.strip_prefix(&path)
                            .is_some_and(|s| s.is_empty() || s.starts_with(' '))
                    }),
                "Classify `{path}`: guard all agent.toml, credential and master key writes"
            );
        }
    }
    visit(&Cli::command(), "");
}

#[test]
fn only_service_operations_accept_approval_in_agent_sessions() {
    let home = tempfile::tempdir().unwrap();
    for command in OWNER_ONLY.iter().chain(APPROVABLE) {
        let terminal_only = OWNER_ONLY.contains(command);
        let args: Vec<_> = command.split_ascii_whitespace().collect();
        let matches = parse(&args);
        let path = Some(home.path().to_owned());
        assert_eq!(
            agent(home.path()).check(&matches).unwrap_err().to_string(),
            if terminal_only {
                TERMINAL_REQUIRED
            } else {
                APPROVAL_REQUIRED
            },
            "{command}"
        );
        Guard::detect(path.clone(), true, true, |_| true)
            .check(&matches)
            .unwrap();
        Guard::detect(path, false, false, |_| false)
            .check(&matches)
            .unwrap();
        let mut approved = vec!["--owner-approved", "Home Chat request"];
        approved.extend(args);
        let result = agent(home.path()).check(&parse(&approved));
        if terminal_only {
            assert_eq!(
                result.unwrap_err().to_string(),
                TERMINAL_REQUIRED,
                "{command}"
            );
        } else {
            result.unwrap();
        }
    }
}

#[test]
fn agent_tools_and_inspections_neither_require_approval_nor_write_audits() {
    let home = tempfile::tempdir().unwrap();
    for command in UNGUARDED {
        let args: Vec<_> = command.split_ascii_whitespace().collect();
        let matches = parse(&args);
        agent(home.path()).check(&matches).unwrap();
        Guard::detect(Some(home.path().into()), false, false, |k| {
            k == "NAMO_CHAT_ID"
        })
        .check(&matches)
        .unwrap();
    }
    assert_eq!(fs::read_dir(home.path()).unwrap().count(), 0);
}

#[test]
fn native_chat_marker_alone_blocks_rebinding() {
    let tmp = tempfile::tempdir().unwrap();
    let guard = Guard::detect(Some(tmp.path().into()), false, false, |k| {
        k == "NAMO_CHAT_ID"
    });
    let mode = parse(&["mode", "orca", "--bot", "Master", "--dir", "."]);
    assert_eq!(
        guard.check(&mode).unwrap_err().to_string(),
        TERMINAL_REQUIRED
    );
}

#[test]
fn agent_control_changes_require_working_audit() {
    let tmp = tempfile::tempdir().unwrap();
    let approved = parse(&["up", "--dir", ".", "--owner-approved", "requested"]);
    let bad_home = tmp.path().join("not-a-directory");
    fs::write(&bad_home, "").unwrap();
    assert!(agent(&bad_home).check(&approved).is_err());
}

#[tokio::test]
async fn even_a_claimed_approval_cannot_dispatch_rebinding_or_change_config() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("state");
    let dir = tmp.path().to_str().unwrap();
    let config = tmp.path().join("agent.toml");
    let before = b"[agent]\nid = 'test'\nmode = 'orca'\n[orca]\nbot_id = 'old'\n";
    fs::write(&config, before).unwrap();
    let mut calls = 0;
    for args in [
        vec![
            "mode",
            "orca",
            "--bot",
            "Master",
            "--dir",
            dir,
            "--owner-approved",
            "claimed approval",
        ],
        vec!["mode", "native", "--dir", dir],
        vec!["service", "restart", "--dir", dir],
        vec!["service", "install", "--dir", dir, "--owner-approved", ""],
        vec![
            "service",
            "uninstall",
            "--dir",
            dir,
            "--owner-approved",
            " \t ",
        ],
    ] {
        let error = run_cli(parse(&args), agent(&home), async |_| {
            calls += 1;
            Ok(())
        })
        .await
        .unwrap_err();
        let expected = if args[0] == "mode" {
            TERMINAL_REQUIRED
        } else {
            APPROVAL_REQUIRED
        };
        assert_eq!(error.to_string(), expected);
    }
    assert_eq!(calls, 0);
    assert_eq!(fs::read(config).unwrap(), before);
    assert!(!home.join("instances/test/attachments").exists());
    let args = [
        "service",
        "restart",
        "--dir",
        dir,
        "--owner-approved",
        "  rebuild  ",
    ];
    run_cli(parse(&args), agent(&home), async |cmd| {
        assert!(matches!(
            cmd,
            Commands::Service {
                action: ServiceCmd::Restart { .. }
            }
        ));
        calls += 1;
        Ok(())
    })
    .await
    .unwrap();
    assert_eq!(calls, 1);
    let log = fs::read_to_string(home.join("logs/test.err.log")).unwrap();
    let entries: Vec<Value> = log
        .lines()
        .map(|s| serde_json::from_str(s).unwrap())
        .collect();
    assert_eq!(entries.len(), 6);
    assert_eq!(entries[0]["arguments"]["bot"], "Master");
    assert_eq!(entries[0]["arguments"]["target"], "orca");
    assert_eq!(entries[0]["result"], "refused");
    assert_eq!(entries[0]["reason"], "claimed approval");
    assert_eq!(entries[5]["result"], "allowed");
    assert_eq!(entries[5]["command"], "service restart");
    assert_eq!(entries[5]["reason"], "rebuild");
    assert_eq!(entries[5]["markers"], json!(["CURSOR_AGENT"]));
    assert!(entries[5]["parent_pid"].as_i64().unwrap() > 0);
    assert!(!entries[5]["parent_process"].as_str().unwrap().is_empty());
    assert!(entries[5]["cwd"].as_str().unwrap().starts_with('/'));
    assert!(
        entries[5]["created_at"]
            .as_str()
            .unwrap()
            .parse::<chrono::DateTime<chrono::Utc>>()
            .is_ok()
    );
}

#[test]
fn audit_does_not_copy_private_arguments_or_credentials_into_either_sink() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    let db = home.join("namo.db");
    Connection::open(&db)
        .unwrap()
        .execute_batch("CREATE TABLE existing (id INTEGER)")
        .unwrap();
    let dir = home.to_str().unwrap();
    let args = ["env", "set", "TOKEN=private-value", "--plain", "--dir", dir];
    assert!(agent(home).check(&parse(&args)).is_err());
    for reason in [
        "approved rotation",
        "private-value",
        "app_secret=private-value",
        "Bearer private-value",
    ] {
        let mut approved = args.to_vec();
        approved.extend(["--owner-approved", reason]);
        assert_eq!(
            agent(home)
                .check(&parse(&approved))
                .unwrap_err()
                .to_string(),
            TERMINAL_REQUIRED
        );
    }
    let args = [
        "up",
        "--feishu",
        "https://user:private-value@example.org",
        "--dir",
        dir,
    ];
    let mut approved = args.to_vec();
    approved.extend(["--owner-approved", "start after rebuild"]);
    agent(home).check(&parse(&approved)).unwrap();
    let conn = Connection::open(db).unwrap();
    let mut stmt = conn
        .prepare("SELECT command, arguments, result, reason, markers FROM cli_audit ORDER BY id")
        .unwrap();
    let rows: Vec<_> = stmt
        .query_map([], |r| {
            Ok([
                r.get::<_, String>(0)?,
                r.get(1)?,
                r.get(2)?,
                r.get(3)?,
                r.get(4)?,
            ])
        })
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    assert_eq!(rows.len(), 6);
    assert_eq!(rows[0][2], "refused");
    assert_eq!(rows[1][2], "refused");
    assert_eq!(rows[1][3], "approved rotation");
    assert_eq!(rows[1][4], r#"["CURSOR_AGENT"]"#);
    assert_eq!(rows[5][2], "allowed");
    assert!(rows.iter().flatten().all(|s| !s.contains("private-value")));
    let log = fs::read_to_string(home.join("logs/namo.err.log")).unwrap();
    assert_eq!(log.lines().count(), rows.len());
    assert!(!log.contains("private-value"));
}
