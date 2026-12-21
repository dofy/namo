use super::*;
use crate::{Cli, run_cli};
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

#[test]
fn every_mutation_requires_approval_only_in_agent_sessions() {
    let home = tempfile::tempdir().unwrap();
    for command in [
        "init --yes",
        "up --dir .",
        "mode native --dir .",
        "mode orca --bot Master --dir .",
        "mode hub --dir .",
        "service install --dir .",
        "service uninstall --dir .",
        "service restart --dir .",
        "env set A=B --instance test",
        "env unset A --instance test",
        "chat --dir .",
        "run codex -- test",
        "ask test --dir .",
        "send test --dir .",
        "card preview --send --dir .",
        "card upload-image file --dir .",
        "wait timer --in 2m --prompt test --dir .",
        "wait gh-ci --pr 1 --prompt test --dir .",
        "wait gh-run --run-id 1 --prompt test --dir .",
        "wait http --url test --prompt test --dir .",
        "wait file --path test --prompt test --dir .",
        "wait cancel id --dir .",
        "cron add @morning --prompt test --dir .",
        "cron pause id --dir .",
        "cron resume id --dir .",
        "cron rm id --dir .",
        "inbox --release id --dir .",
        "spawn --prompt test",
        "_spawn-worker id",
        "steer id test",
        "pr id",
        "rm id",
    ] {
        let args: Vec<_> = command.split_ascii_whitespace().collect();
        let matches = parse(&args);
        let path = Some(home.path().to_owned());
        assert_eq!(
            agent(home.path()).check(&matches).unwrap_err().to_string(),
            REFUSAL,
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
        agent(home.path()).check(&parse(&approved)).unwrap();
    }
}

#[test]
fn inspections_neither_require_approval_nor_write_audits() {
    let home = tempfile::tempdir().unwrap();
    for command in [
        "",
        "mode",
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
    ] {
        let args: Vec<_> = command.split_ascii_whitespace().collect();
        agent(home.path()).check(&parse(&args)).unwrap();
    }
    assert_eq!(fs::read_dir(home.path()).unwrap().count(), 0);
}

#[test]
fn prompt_text_is_not_approval_and_agent_changes_require_working_audit() {
    let tmp = tempfile::tempdir().unwrap();
    let prompt = parse(&["run", "codex", "--", "--owner-approved", "requested"]);
    assert_eq!(
        agent(tmp.path()).check(&prompt).unwrap_err().to_string(),
        REFUSAL
    );

    let approved = parse(&["spawn", "--prompt", "test", "--owner-approved", "requested"]);
    let bad_home = tmp.path().join("not-a-directory");
    fs::write(&bad_home, "").unwrap();
    assert!(agent(&bad_home).check(&approved).is_err());
}

#[tokio::test]
async fn refusal_precedes_mode_writes_and_service_dispatch() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("state");
    let dir = tmp.path().to_str().unwrap();
    let config = tmp.path().join("agent.toml");
    let before = b"[agent]\nid = 'test'\nmode = 'orca'\n[orca]\nbot_id = 'old'\n";
    fs::write(&config, before).unwrap();
    let mut calls = 0;
    let mut runner = |_| {
        calls += 1;
        Ok(())
    };
    for args in [
        vec!["mode", "orca", "--bot", "Master", "--dir", dir],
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
        let error = run_cli(parse(&args), agent(&home), &mut runner)
            .await
            .unwrap_err();
        assert_eq!(error.to_string(), REFUSAL);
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
    run_cli(parse(&args), agent(&home), |_| {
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
        agent(home).check(&parse(&approved)).unwrap();
    }
    let args = [
        "wait",
        "http",
        "--url",
        "https://user:private-value@example.org",
        "--prompt",
        "private-value",
        "--dir",
        dir,
    ];
    assert!(agent(home).check(&parse(&args)).is_err());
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
    assert_eq!(rows[1][2], "allowed");
    assert_eq!(rows[1][3], "approved rotation");
    assert_eq!(rows[1][4], r#"["CURSOR_AGENT"]"#);
    assert!(rows.iter().flatten().all(|s| !s.contains("private-value")));
    let log = fs::read_to_string(home.join("logs/namo.err.log")).unwrap();
    assert_eq!(log.lines().count(), rows.len());
    assert!(!log.contains("private-value"));
}
