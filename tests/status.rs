use serde_json::{Value, json};
use std::fs;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixListener;
use tokio::process::Command;

#[tokio::test]
async fn status_and_doctor_show_the_same_daemon_detail() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    fs::write(
        dir.join("agent.toml"),
        "[agent]\nid = 'test'\ndisplay_name = 'Test'\nengine = 'agy'\n",
    )
    .unwrap();
    let state = dir.join("instances/test");
    fs::create_dir_all(&state).unwrap();
    let listener = UnixListener::bind(state.join("daemon.sock")).unwrap();
    let detail = "ws=connected engine=agy";
    for args in [&["status"][..], &["doctor"], &["doctor", "--json"]] {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_namo"));
        cmd.args(args)
            .env("HOME", dir)
            .env("NAMO_HOME", dir)
            .env("NAMO_AGENT_DIR", dir);
        let reply = async {
            let (stream, _) = listener.accept().await.unwrap();
            let mut reader = BufReader::new(stream);
            let mut line = String::new();
            reader.read_line(&mut line).await.unwrap();
            assert_eq!(
                serde_json::from_str::<Value>(&line).unwrap(),
                json!({"op":"ping"})
            );
            let response = json!({"ok":true,"message":detail});
            reader
                .get_mut()
                .write_all(format!("{response}\n").as_bytes())
                .await
                .unwrap();
        };
        let (output, ()) = tokio::time::timeout(Duration::from_secs(10), async {
            tokio::join!(cmd.output(), reply)
        })
        .await
        .unwrap();
        let output = output.unwrap();
        assert!(output.status.success());
        let text = String::from_utf8(output.stdout).unwrap();
        if args.contains(&"--json") {
            let report: Value = serde_json::from_str(&text).unwrap();
            assert_eq!(report["agent"]["daemon_detail"], detail);
            assert!(report["agent"].get("mode").is_none());
            assert!(report["agent"].get("orca").is_none());
        } else {
            assert!(text.contains(detail));
        }
    }
}
