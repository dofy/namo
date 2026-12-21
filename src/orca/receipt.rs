//! One Feishu receipt per direct handoff, driven by the bridge's live state poll.
use super::{AgentBundle, FeishuApi, HandoffBinding, ModeOrigin, OrcaLarkAppStatus, mode_poll};
use std::path::{Path, PathBuf};
use tokio::sync::watch;
use tokio::task::JoinSet;
use tokio::time::{Duration, Instant, timeout_at};

const BUDGET: Duration = Duration::from_secs(180);
// A two-second poll plus one probe timeout and a scheduling margin.
const FRESH: Duration = Duration::from_secs(6);

#[derive(Clone, Copy)]
enum Live {
    Unknown,
    Connecting(Instant),
    Connected(Instant),
    Replaced,
}

impl Live {
    fn sample(apps: Option<&[OrcaLarkAppStatus]>, target: &HandoffBinding) -> Self {
        let Some(app) = apps.and_then(|apps| mode_poll::bound_app(apps, target)) else {
            return Self::Unknown;
        };
        match app.ws_state.as_str() {
            "connected" if app.pairing_code.is_none() => Self::Connected(Instant::now()),
            "connecting" => Self::Connecting(Instant::now()),
            _ => Self::Unknown,
        }
    }
}

/// The sender belongs to one handoff. Retire it before changing bindings,
/// even if a subsequent handoff happens to reuse the same app and bot IDs.
#[derive(Default)]
pub(super) struct Receipt {
    live: Option<(watch::Sender<Live>, HandoffBinding)>,
    task: JoinSet<()>,
}

impl Receipt {
    pub(super) fn start(
        origin: &ModeOrigin,
        bundle: &AgentBundle,
        api: &FeishuApi,
        target: &HandoffBinding,
        creds_override: Option<&Path>,
    ) -> Self {
        let deadline = Instant::now() + BUDGET;
        let (live, updates) = watch::channel(Live::Unknown);
        let mut task = JoinSet::new();
        task.spawn(send(
            updates,
            deadline,
            origin.clone(),
            bundle.clone(),
            api.clone(),
            target.clone(),
            creds_override.map(Path::to_owned),
        ));
        // Only the short-lived private notification needs pairing material.
        let mut expected = target.clone();
        expected.pairing_code = None;
        Self {
            live: Some((live, expected)),
            task,
        }
    }

    pub(super) fn pending(&self) -> bool {
        self.live.as_ref().is_some_and(|(tx, _)| !tx.is_closed())
    }

    pub(super) fn observe(&self, apps: Option<&[OrcaLarkAppStatus]>) {
        if let Some((tx, target)) = &self.live
            && !tx.is_closed()
        {
            let _ = tx.send(Live::sample(apps, target));
        }
    }

    pub(super) fn replace(&mut self) {
        if let Some((tx, _)) = self.live.take() {
            let _ = tx.send(Live::Replaced);
        }
    }

    pub(super) async fn finish(&mut self, shutdown: bool) {
        if !shutdown {
            self.replace();
            let _ = tokio::time::timeout(super::PROBE_TIMEOUT, self.task.join_next()).await;
        }
        self.task.shutdown().await;
    }
}

async fn send(
    mut updates: watch::Receiver<Live>,
    deadline: Instant,
    origin: ModeOrigin,
    bundle: AgentBundle,
    api: FeishuApi,
    target: HandoffBinding,
    creds_override: Option<PathBuf>,
) {
    if target.pairing_code.is_none() {
        let _ = timeout_at(
            deadline,
            updates.wait_for(|s| matches!(s, Live::Connected(_) | Live::Replaced)),
        )
        .await;
    }
    // Warm the token before the final checks. A reload or a different socket
    // state while authentication was in flight must invalidate an old success.
    if api.tenant_token().await.is_err() {
        tracing::warn!("Orca receipt authentication unavailable");
        return;
    }
    let live = *updates.borrow_and_update();
    let notice = if matches!(live, Live::Replaced)
        || origin.verify(&bundle, creds_override.as_deref()).is_err()
    {
        "Orca 交接已变更，请在本机用 `namo doctor` 查看当前连接。".to_owned()
    } else if let Some(code) = &target.pairing_code {
        if origin.private {
            format!("Orca 直连尚需确认归属，请在私聊发送 `pair {code}` 完成配对。")
        } else {
            "Orca 直连尚需确认归属。请在本机 Orca 查看配对码，在私聊中完成配对。".to_owned()
        }
    } else {
        match live {
            Live::Connected(at) if at < deadline && at.elapsed() <= FRESH => format!(
                "✅ 已切换至 `orca` 模式（Bot：`{}`，WS：`connected`），当前由 Orca 接管飞书会话。\n\
                 （直连接管整个飞书应用，原聊天可尝试 `/mode native` 或 `/mode orca-hub`，消息也可能送达模型）",
                target.bot_name
            ),
            Live::Connecting(at) if at.elapsed() <= FRESH =>
                "Orca 直连仍在连接中，尚未确认就绪。请在本机用 `namo doctor` 查看连接状态，连上后可在原聊天发送 `/mode`。".into(),
            _ => "尚无法确认 Orca 直连状态。请在本机用 `namo doctor` 检查目标 Bot 和连接。".into(),
        }
    };
    mode_poll::send_notice(
        &api,
        &bundle,
        &origin.chat_id,
        &notice,
        target.pairing_code.is_some(),
    )
    .await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::orca::{fetch_orca_lark_apps, fixture::Fixture};
    use serde_json::json;
    use tokio::time::{advance, pause, resume, timeout};

    async fn staged() -> (Fixture, Receipt, Vec<OrcaLarkAppStatus>) {
        let f = Fixture::new().await;
        let origin = ModeOrigin::new("origin".into(), true).staged(
            &f.api,
            &f.bundle,
            String::new(),
            f.config(),
            None,
        );
        let target = HandoffBinding {
            configured: super::super::BindingConfig::Matched,
            bot_id: "master".into(),
            bot_name: "Master".into(),
            app_id: f.api.app_id().into(),
            feishu_app_name: None,
            region: "feishu".into(),
            ws_state: "connected".into(),
            pairing_code: None,
            status: "connected".into(),
        };
        *f.apps.lock().unwrap() = json!([{
            "appId":target.app_id, "botId":"master", "region":"feishu", "wsState":"connected"
        }]);
        let apps = fetch_orca_lark_apps(&f.client).await.unwrap();
        let receipt = Receipt::start(&origin, &f.bundle, &f.api, &target, None);
        (f, receipt, apps)
    }

    async fn only_notice(f: &Fixture, receipt: &mut Receipt) -> String {
        timeout(Duration::from_secs(3), receipt.task.join_next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert!(!receipt.pending());
        let h = f.history.lock().unwrap();
        assert_eq!(h.sent.len(), 1);
        assert_eq!(h.sent[0]["receive_id"], "origin");
        h.sent[0]["content"].as_str().unwrap().to_owned()
    }

    #[tokio::test]
    async fn immediate_and_delayed_live_confirmation_send_once() {
        for delay in [0, 144] {
            let (f, mut receipt, mut apps) = staged().await;
            if delay > 0 {
                apps[0].ws_state = "connecting".into();
                receipt.observe(Some(&apps));
                pause();
                advance(Duration::from_secs(delay)).await;
                resume();
                assert!(f.history.lock().unwrap().sent.is_empty());
                apps[0].ws_state = "connected".into();
            }
            receipt.observe(Some(&apps));
            receipt.observe(Some(&apps));
            let notice = only_notice(&f, &mut receipt).await;
            assert!(notice.contains("Master") && notice.contains("connected"));
            receipt.finish(false).await;
        }
    }

    #[tokio::test]
    async fn deadline_needs_a_fresh_matching_sample_and_never_sends_again() {
        for case in [
            "connecting",
            "stale",
            "bot",
            "region",
            "app",
            "duplicate",
            "rpc",
            "pairing",
        ] {
            let (f, mut receipt, mut apps) = staged().await;
            pause();
            apps[0].ws_state = "connecting".into();
            receipt.observe(Some(&apps));
            advance(BUDGET - Duration::from_secs(1)).await;
            apps[0].ws_state = "connected".into();
            match case {
                "connecting" => apps[0].ws_state = "connecting".into(),
                "bot" => apps[0].bot_id = "old".into(),
                "region" => apps[0].region = "lark".into(),
                "app" => apps[0].app_id = "other".into(),
                "duplicate" => apps.push(apps[0].clone()),
                "pairing" => apps[0].pairing_code = Some("test".into()),
                _ => {}
            }
            if case != "stale" {
                receipt.observe((case != "rpc").then_some(&apps));
            }
            advance(Duration::from_secs(2)).await;
            resume();
            let notice = only_notice(&f, &mut receipt).await;
            assert_eq!(notice.contains("仍在连接中"), case == "connecting");
            assert!(notice.contains("namo doctor") && !notice.contains("✅"));
            apps[0].ws_state = "connected".into();
            receipt.observe(Some(&apps));
            receipt.finish(false).await;
            assert_eq!(f.history.lock().unwrap().sent.len(), 1);
        }
    }

    #[tokio::test]
    async fn replaced_or_stopped_handoffs_cannot_report_the_old_target_ready() {
        for action in ["reload", "edit", "stop"] {
            let (f, mut receipt, apps) = staged().await;
            match action {
                "stop" => receipt.finish(true).await,
                "edit" => std::fs::write(f.bundle.dir.join("agent.toml"), "changed").unwrap(),
                _ => receipt.replace(),
            }
            receipt.observe(Some(&apps));
            if action == "stop" {
                assert!(f.history.lock().unwrap().sent.is_empty());
            } else {
                assert!(only_notice(&f, &mut receipt).await.contains("交接已变更"));
            }
        }
    }
}
