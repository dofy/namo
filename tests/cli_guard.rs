use rusqlite::Connection;
use std::fs;
use std::process::Command;

#[test]
fn agent_cannot_self_approve_env_writes_and_audit_never_contains_values() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    let instance = home.join("instances/demo");
    let run = |agent: bool, reason: &str| {
        let mut cli = Command::new(env!("CARGO_BIN_EXE_namo"));
        cli.env_clear()
            .env("HOME", home)
            .env("NAMO_HOME", home)
            .current_dir(home)
            .args([
                "env",
                "set",
                "APP_SECRET=private-env-value",
                "--instance",
                "demo",
            ]);
        if agent {
            cli.env("ORCA_AGENT_SESSION_ID", "private-marker-value")
                .args(["--owner-approved", reason]);
        }
        cli.output().unwrap()
    };

    for reason in ["  ", "Home Chat approved rotation"] {
        let refused = run(true, reason);
        assert!(!refused.status.success());
        let stderr = String::from_utf8(refused.stderr).unwrap();
        assert!(stderr.contains("not an owner command"));
        assert!(stderr.contains("owner must run this command in their own terminal"));
        assert!(!stderr.contains("--owner-approved"));
        assert!(!stderr.contains("private-env-value"));
        assert!(!stderr.contains("private-marker-value"));
        assert!(!instance.join("env.json").exists());
        assert!(!home.join("master.key").exists());
    }
    let allowed = run(false, "");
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
    assert_eq!(rows.len(), 3);
    assert_eq!(rows[0][0], "refused");
    assert_eq!(rows[1][0], "refused");
    assert_eq!(rows[1][1], "Home Chat approved rotation");
    assert_eq!(rows[1][3], r#"["ORCA_AGENT_SESSION_ID"]"#);
    assert_eq!(rows[2][0], "allowed");
    assert_eq!(rows[2][3], "[]");
    let log = fs::read_to_string(home.join("logs/demo.err.log")).unwrap();
    for private in ["private-env-value", "private-marker-value"] {
        assert!(!log.contains(private));
        assert!(rows.iter().flatten().all(|s| !s.contains(private)));
    }
}
