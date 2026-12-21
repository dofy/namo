//! Local-only transport fixture for both sides of the handoff.
use super::*;
use std::sync::Mutex;
use tempfile::TempDir;
use tokio::io::AsyncReadExt;
use tokio::net::TcpListener;

#[derive(Default)]
pub(crate) struct History {
    pub metadata: std::collections::HashMap<String, Value>,
    pub lookups: Vec<String>,
    pub no_receipt: bool,
    pub items: Vec<Value>,
    pub reads: usize,
    pub fail_read: bool,
    pub fail_send: bool,
    pub sent: Vec<Value>,
    pub send_paths: Vec<String>,
}

pub(crate) struct Fixture {
    _tmp: TempDir,
    pub bundle: AgentBundle,
    pub api: FeishuApi,
    pub client: OrcaRpcClient,
    pub history: Arc<Mutex<History>>,
    pub calls: Arc<Mutex<Vec<(String, Value)>>>,
    pub catalog: Arc<Mutex<Value>>,
    pub apps: Arc<Mutex<Value>>,
    tasks: [tokio::task::JoinHandle<()>; 2],
}

impl Drop for Fixture {
    fn drop(&mut self) {
        for task in &self.tasks {
            task.abort();
        }
    }
}

impl Fixture {
    pub async fn new() -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let bundle = tests::make_test_bundle(tmp.path(), tmp.path(), "");
        let calls = Arc::new(Mutex::new(Vec::new()));
        let catalog = Arc::new(Mutex::new(json!({
            "botsEnabled": true,
            "bots": [
                {"id":"master","name":"Master"},
                {"id":"old","name":"Engineer Codex"}
            ]
        })));
        let bots = catalog.clone();
        let apps = Arc::new(Mutex::new(json!([])));
        let state_apps = apps.clone();
        let rpc = tests::spawn_mock_orca_server(
            tmp.path(),
            "test",
            "local",
            calls.clone(),
            move |method, args| match method {
                "bots.list" | "agent.list" => bots.lock().unwrap().clone(),
                "agent.read" => bots.lock().unwrap()["read"].clone(),
                "bots.chats" => json!({"chats":[
                    {"id":format!("orca_session_id:home-{}",args["botId"].as_str().unwrap()),
                     "home":true,"closed":false,"lastAsked":"/mode native",
                     "lastActivityAt":chrono::Utc::now().timestamp_millis()},
                    {"id":"closed","closed":true}
                ]}),
                "bots.lark.state" => {
                    json!({"ok":true,"value":{"apps":state_apps.lock().unwrap().clone()}})
                }
                "bots.lark.connectManual" => json!({"ok":false,"error":"refused"}),
                _ => json!({}),
            },
        )
        .await;
        let client = OrcaRpcClient::from_user_data_dir(tmp.path()).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let api = FeishuApi::new(
            format!("http://{}", listener.local_addr().unwrap()),
            bundle.load_feishu_creds(None).unwrap(),
        );
        let history = Arc::new(Mutex::new(History::default()));
        let state = history.clone();
        let http = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let mut reader = BufReader::new(stream);
                let mut path = String::new();
                reader.read_line(&mut path).await.unwrap();
                let mut size = 0;
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).await.unwrap() == 0 || line.trim().is_empty() {
                        break;
                    }
                    if let Some(len) = line.to_lowercase().strip_prefix("content-length:") {
                        size = len.trim().parse().unwrap();
                    }
                }
                let mut body = vec![0; size];
                reader.read_exact(&mut body).await.unwrap();
                let reply = {
                    let mut state = state.lock().unwrap();
                    if path.contains("tenant_access_token") {
                        json!({"code":0,"tenant_access_token":"local"})
                    } else if path.starts_with("GET ") {
                        if path.contains("/messages?") {
                            assert!(path.contains("container_id=origin") || path.contains("container_id=oc_origin"));
                            state.reads += 1;
                            if state.fail_read {
                                json!({"code":1})
                            } else {
                                json!({"code":0,"data":{"items":state.items}})
                            }
                        } else {
                            let key = path.split_whitespace().nth(1).unwrap().strip_prefix("/open-apis/im/v1/").unwrap();
                            state.lookups.push(key.into());
                            match state.metadata.get(key) {
                                Some(value) => json!({"code":0,"data":value}),
                                None => json!({"code":99991672}),
                            }
                        }
                    } else {
                        state.send_paths.push(path.clone());
                        state.sent.push(serde_json::from_slice(&body).unwrap());
                        if state.fail_send {
                            json!({"code":1})
                        } else if state.no_receipt { json!({"code":0,"data":{}}) }
                        else { json!({"code":0,"data":{"message_id":format!("reply-{}",state.sent.len())}})
                        }
                    }
                }
                .to_string();
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    reply.len(),
                    reply
                );
                reader
                    .get_mut()
                    .write_all(response.as_bytes())
                    .await
                    .unwrap();
            }
        });
        Self {
            _tmp: tmp,
            bundle,
            api,
            client,
            history,
            catalog,
            apps,
            calls,
            tasks: [rpc, http],
        }
    }

    pub fn config(&self) -> String {
        fs::read_to_string(self.bundle.dir.join("agent.toml")).unwrap()
    }
}
