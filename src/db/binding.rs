use super::Store;
use crate::config::{AgentConfig, AgentMode};
use anyhow::Result;
use chrono::Utc;
use rusqlite::{OptionalExtension, TransactionBehavior, params};

#[derive(PartialEq)]
pub(crate) struct Binding {
    instance: String,
    mode: AgentMode,
    bot: Option<String>,
}

impl From<&AgentConfig> for Binding {
    fn from(config: &AgentConfig) -> Self {
        Self {
            instance: config.agent.id.clone(),
            mode: config.agent.mode,
            bot: config
                .orca
                .bot_id
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(String::from),
        }
    }
}

// Only the receiver committing a verified switch can supply this one-shot value.
pub(crate) struct ChatSwitch {
    pub sender_open_id: String,
    pub chat_id: String,
    pub before: Binding,
    pub after: Binding,
}

pub(crate) struct BindingChange {
    pub before_mode: String,
    pub before_bot: Option<String>,
    pub after_mode: AgentMode,
    pub after_bot: Option<String>,
    pub at: String,
    since: String,
    first_audit: i64,
    last_audit: i64,
}

impl Store {
    pub(crate) fn claim_binding_change(
        &self,
        config: &AgentConfig,
        switch: Option<ChatSwitch>,
    ) -> Result<Option<BindingChange>> {
        let current = Binding::from(config);
        let instance = &current.instance;
        let mode = current.mode;
        let bot = current.bot.as_deref();
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let at = Utc::now().to_rfc3339();
        let previous = tx.query_row(
            "SELECT mode, bot_id, observed_at, audit_id FROM running_binding WHERE instance = ?1",
            [instance],
            |r| Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?, r.get(2)?, r.get(3)?)),
        ).optional()?;
        // Older installations may not have the CLI audit table.
        let last_audit: i64 = tx
            .query_row("SELECT COALESCE(MAX(id),0) FROM cli_audit", [], |r| {
                r.get(0)
            })
            .unwrap_or(0);
        tx.execute(
            "INSERT INTO running_binding(instance, mode, bot_id, observed_at, audit_id)
             VALUES (?1,?2,?3,?4,?5) ON CONFLICT(instance) DO UPDATE SET
             mode=excluded.mode, bot_id=excluded.bot_id, observed_at=excluded.observed_at,
             audit_id=excluded.audit_id",
            params![instance, mode.as_str(), bot, at, last_audit],
        )?;
        let Some((before_mode, before_bot, since, first_audit)) = previous else {
            tx.commit()?;
            return Ok(None);
        };
        // Persist only the consumed receipt, never a pending exemption that a
        // rollback, crash or later edit could accidentally reuse.
        let explained = switch.filter(|s| {
            s.before.instance == *instance
                && s.before.mode.as_str() == before_mode
                && s.before.bot == before_bot
                && s.after == current
        });
        if let Some(s) = &explained {
            tx.execute(
                "INSERT OR REPLACE INTO last_chat_switch
                 (instance, source, sender_open_id, chat_id, before_mode, before_bot_id,
                  after_mode, after_bot_id, consumed_at)
                 VALUES (?1,'feishu',?2,?3,?4,?5,?6,?7,?8)",
                params![
                    instance,
                    s.sender_open_id,
                    s.chat_id,
                    before_mode,
                    before_bot,
                    mode.as_str(),
                    bot,
                    at
                ],
            )?;
        }
        // Claim before network I/O: never resend after an uncertain delivery.
        tx.commit()?;
        if explained.is_some() || (before_mode == mode.as_str() && before_bot.as_deref() == bot) {
            return Ok(None);
        }
        Ok(Some(BindingChange {
            before_mode,
            before_bot,
            after_mode: mode,
            after_bot: current.bot,
            at,
            since,
            first_audit,
            last_audit,
        }))
    }

    pub(crate) fn matching_binding_audit(
        &self,
        change: &BindingChange,
        matches_bot: impl Fn(&str) -> bool,
    ) -> Option<(String, String)> {
        if change.first_audit >= change.last_audit {
            return None;
        }
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn
            .prepare(
                "SELECT command, parent_process,
                    CASE command WHEN 'mode' THEN json_extract(arguments, '$.target')
                                 ELSE json_extract(arguments, '$.mode') END,
                    json_extract(arguments, '$.bot')
             FROM cli_audit WHERE id > ?1 AND id <= ?2 AND result = 'allowed'
             AND command IN ('mode','init') AND json_valid(arguments)
             AND julianday(created_at) BETWEEN julianday(?3) AND julianday(?4)
             ORDER BY id DESC",
            )
            .ok()?;
        let mut rows = stmt
            .query(params![
                change.first_audit,
                change.last_audit,
                change.since,
                change.at
            ])
            .ok()?;
        while let Some(row) = rows.next().ok()? {
            let command: String = row.get(0).ok()?;
            let Ok(target) = row.get::<_, String>(2) else {
                continue;
            };
            let Ok(mode) = serde_json::from_value::<AgentMode>(target.into()) else {
                continue;
            };
            if mode != change.after_mode {
                continue;
            }
            let matched = match row.get::<_, Option<String>>(3) {
                Ok(Some(selector)) => mode == AgentMode::Orca && matches_bot(&selector),
                Ok(None) if command == "init" => change.after_bot.is_none(),
                Ok(None) => change.before_bot == change.after_bot,
                Err(_) => false,
            };
            if matched {
                return Some((command, row.get(1).ok()?));
            }
        }
        None
    }
}
