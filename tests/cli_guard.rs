use rusqlite::Connection;
use std::fs;
use std::process::Command;

#[test]
fn agent_env_write_exits_nonzero_until_approved_and_never_audits_values() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    let instance = home.join("instances/demo");
    let run = |reason: &str| {
        Command::new(env!("CARGO_BIN_EXE_namo"))
            .env_clear()
            .env("HOME", home)
            .env("NAMO_HOME", home)
            .env("ORCA_AGENT_SESSION_ID", "private-marker-value")
            .current_dir(home)
            .args([
                "env",
                "set",
                "APP_SECRET=private-env-value",
                "--instance",
                "demo",
            ])
            .args(["--owner-approved", reason])
            .output()
            .unwrap()
    };

    let refused = run("  ");
    assert!(!refused.status.success());
    let stderr = String::from_utf8(refused.stderr).unwrap();
    for text in [
        "not an owner command",
        "Home Chat",
        "--owner-approved '<reason>'",
    ] {
        assert!(stderr.contains(text));
    }
    assert!(!instance.join("env.json").exists());
    assert!(!home.join("master.key").exists());
    let allowed = run("Home Chat approved rotation");
    assert!(allowed.status.success());
    assert!(instance.join("env.json").exists());

    let db = Connection::open(instance.join("namo.db")).unwrap();
    let mut stmt = db
        .prepare("SELECT result, reason, arguments, markers FROM cli_audit ORDER BY id")
        .unwrap();
    let rows: Vec<_> = stmt
        .query_map([], |r| {
            Ok([r.get::<_, String>(0)?, r.get(1)?, r.get(2)?, r.get(3)?])
        })
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0][0], "refused");
    assert_eq!(rows[1][0], "allowed");
    assert_eq!(rows[1][1], "Home Chat approved rotation");
    assert_eq!(rows[1][3], r#"["ORCA_AGENT_SESSION_ID"]"#);
    let log = fs::read_to_string(home.join("logs/demo.err.log")).unwrap();
    for private in ["private-env-value", "private-marker-value"] {
        assert!(!stderr.contains(private));
        assert!(!log.contains(private));
        assert!(rows.iter().flatten().all(|s| !s.contains(private)));
    }
}
