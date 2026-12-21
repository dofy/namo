use super::*;
use crate::orca::fixture::Fixture;
use std::fs;

type Switch = mpsc::UnboundedReceiver<(AgentMode, Option<ModeOrigin>)>;

pub(super) async fn setup() -> (Fixture, Arc<OrcaHubRuntime>, Switch) {
    let mut f = Fixture::new().await;
    let raw = f.config().replace("mode = \"orca\"", "mode = \"orca-hub\"")
        + "bot_id = \"old\" # saved default\n[access]\nallow_users = [\"owner\"]\n";
    fs::write(f.bundle.dir.join("agent.toml"), &raw).unwrap();
    f.bundle.config = toml::from_str(&raw).unwrap();
    let (mode_switch_tx, rx) = mpsc::unbounded_channel();
    let (shutdown_tx, _) = watch::channel(false);
    let rt = Arc::new(OrcaHubRuntime {
        store: Store::open(&f.bundle.db_path).unwrap(),
        bundle: Arc::new(RwLock::new(f.bundle.clone())),
        api: f.api.clone(),
        orca: Arc::new(RwLock::new(f.client.clone())),
        extra_allow_users: vec![],
        bot_open_id: Arc::new(RwLock::new(None)),
        chat_locks: Arc::new(Mutex::new(HashMap::new())),
        concurrency_sem: Arc::new(Semaphore::new(2)),
        targets: Arc::new(Mutex::new(HashMap::new())),
        browse_cache: Arc::new(Mutex::new(HashMap::new())),
        mode_switch_tx,
        pending_mode_origin: Arc::new(Mutex::new(None)),
        shutdown_tx,
        in_flight: Arc::new(AtomicUsize::new(0)),
        in_flight_notify: Arc::new(Notify::new()),
    });
    (f, rt, rx)
}

pub(super) fn msg(chat: &str, text: &str) -> InboundMessage {
    InboundMessage {
        chat_id: chat.to_owned(),
        message_id: "message".into(),
        sender_open_id: "owner".into(),
        chat_type: "p2p".into(),
        text: text.to_owned(),
        attachments: vec![],
        mentions_bot: false,
    }
}

pub(super) fn bind(rt: &OrcaHubRuntime, chat: &str, sid: &str) {
    rt.store
        .upsert_session(&hub_session_key(chat), HUB_SESSION_ENGINE, sid)
        .unwrap();
}
