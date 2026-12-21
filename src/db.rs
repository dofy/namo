use anyhow::{Context, Result};
use chrono::Utc;
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use std::path::Path;
use std::sync::{Arc, Mutex};

pub(crate) mod binding;

#[derive(Clone)]
pub struct Store {
    conn: Arc<Mutex<Connection>>,
}

#[derive(Serialize)]
pub(crate) struct CliAudit {
    pub created_at: String,
    pub command: String,
    pub arguments: serde_json::Value,
    pub result: &'static str,
    pub reason: String,
    pub markers: Vec<&'static str>,
    pub parent_pid: i32,
    pub parent_process: String,
    pub cwd: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionRecord {
    pub chat_id: String,
    pub engine: String,
    pub session_id: String,
    pub reported_model: Option<String>,
    pub turns: i64,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WaitRecord {
    pub id: String,
    pub kind: String,
    pub spec_json: String,
    pub prompt: String,
    pub chat_id: Option<String>,
    pub status: String,
    pub next_check_at: String,
    pub created_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CronRecord {
    pub id: String,
    pub expr: String,
    pub prompt: String,
    pub chat_id: Option<String>,
    pub paused: bool,
    pub last_run_at: Option<String>,
    pub next_run_at: String,
    pub created_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QuarantineRecord {
    pub id: String,
    pub message_id: String,
    pub chat_id: String,
    pub sender_id: String,
    pub text: String,
    pub released: bool,
    pub created_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SpawnRecord {
    pub id: String,
    pub engine: String,
    pub repo_dir: String,
    pub worktree_dir: Option<String>,
    pub branch: Option<String>,
    pub prompt: String,
    pub pid: Option<i64>,
    pub status: String,
    pub log_path: String,
    pub input_path: String,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MessageRow {
    pub message_id: String,
    pub chat_id: String,
    pub sender_id: String,
    pub direction: String,
    pub content: String,
    pub created_at: String,
}

impl Store {
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let mut conn = Connection::open(path)
            .with_context(|| format!("failed to open SQLite db at {}", path.display()))?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "busy_timeout", 5000)?;
        conn.pragma_update(None, "foreign_keys", "ON")?;
        conn.execute_batch(SCHEMA_SQL)?;
        let has_model = |db: &Connection| {
            db.query_row(
                "SELECT EXISTS(SELECT 1 FROM pragma_table_info('sessions') WHERE name='reported_model')",
                [],
                |row| row.get::<_, bool>(0),
            )
        };
        if !has_model(&conn)? {
            // A CLI and the daemon can open the same pre-upgrade database.
            let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
            if !has_model(&tx)? {
                tx.execute("ALTER TABLE sessions ADD COLUMN reported_model TEXT", [])?;
            }
            tx.commit()?;
        }
        Ok(Self {
            conn: Arc::new(Mutex::new(conn)),
        })
    }

    pub(crate) fn record_cli_audit(&self, entry: &CliAudit) -> Result<()> {
        self.conn.lock().unwrap().execute(
            "INSERT INTO cli_audit
             (created_at, command, arguments, result, reason, markers, parent_pid, parent_process, cwd)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            params![
                entry.created_at,
                entry.command,
                entry.arguments.to_string(),
                entry.result,
                entry.reason,
                serde_json::to_string(&entry.markers)?,
                entry.parent_pid,
                entry.parent_process,
                entry.cwd,
            ],
        )?;
        Ok(())
    }

    /// Returns true if newly inserted, false if already seen (idempotent dedup).
    pub fn record_message(
        &self,
        message_id: &str,
        chat_id: &str,
        sender_id: &str,
        direction: &str,
        content: &str,
    ) -> Result<bool> {
        let conn = self.conn.lock().unwrap();
        let now = Utc::now().to_rfc3339();
        let changed = conn.execute(
            "INSERT OR IGNORE INTO messages (message_id, chat_id, sender_id, direction, content, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![message_id, chat_id, sender_id, direction, content, now],
        )?;
        Ok(changed > 0)
    }

    pub fn search_messages(
        &self,
        keyword: Option<&str>,
        sender: Option<&str>,
        since: Option<&str>,
        limit: usize,
    ) -> Result<Vec<MessageRow>> {
        let conn = self.conn.lock().unwrap();
        let mut sql = String::from(
            "SELECT message_id, chat_id, sender_id, direction, content, created_at
             FROM messages WHERE 1=1",
        );
        let mut vals: Vec<rusqlite::types::Value> = Vec::new();
        if let Some(kw) = keyword
            && !kw.is_empty()
        {
            sql.push_str(" AND content LIKE ?");
            vals.push(format!("%{kw}%").into());
        }
        if let Some(s) = sender
            && !s.is_empty()
        {
            sql.push_str(" AND sender_id = ?");
            vals.push(s.to_string().into());
        }
        if let Some(ts) = since
            && !ts.is_empty()
        {
            sql.push_str(" AND created_at >= ?");
            vals.push(ts.to_string().into());
        }
        sql.push_str(" ORDER BY created_at DESC LIMIT ?");
        vals.push((limit as i64).into());

        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(rusqlite::params_from_iter(vals), |r| {
            Ok(MessageRow {
                message_id: r.get(0)?,
                chat_id: r.get(1)?,
                sender_id: r.get(2)?,
                direction: r.get(3)?,
                content: r.get(4)?,
                created_at: r.get(5)?,
            })
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    pub fn get_session(&self, chat_id: &str) -> Result<Option<SessionRecord>> {
        let conn = self.conn.lock().unwrap();
        let row = conn
            .query_row(
                "SELECT chat_id, engine, session_id, turns, updated_at, reported_model FROM sessions WHERE chat_id = ?1",
                params![chat_id],
                |r| {
                    Ok(SessionRecord {
                        chat_id: r.get(0)?,
                        engine: r.get(1)?,
                        session_id: r.get(2)?,
                        turns: r.get(3)?,
                        updated_at: r.get(4)?,
                        reported_model: r.get(5)?,
                    })
                },
            )
            .optional()?;
        Ok(row)
    }

    pub fn upsert_session(&self, chat_id: &str, engine: &str, session_id: &str) -> Result<()> {
        self.upsert_session_model(chat_id, engine, session_id, None)
    }

    pub fn upsert_session_model(
        &self,
        chat_id: &str,
        engine: &str,
        session_id: &str,
        reported_model: Option<&str>,
    ) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        let now = Utc::now().to_rfc3339();
        conn.execute(
            "INSERT INTO sessions (chat_id, engine, session_id, turns, updated_at, reported_model)
             VALUES (?1, ?2, ?3, 1, ?4, ?5)
             ON CONFLICT(chat_id) DO UPDATE SET
               engine = excluded.engine,
               session_id = excluded.session_id,
               reported_model = COALESCE(excluded.reported_model, CASE
                 WHEN sessions.engine = excluded.engine AND sessions.session_id = excluded.session_id
                 THEN sessions.reported_model END),
               turns = sessions.turns + 1,
               updated_at = excluded.updated_at",
            params![chat_id, engine, session_id, now, reported_model],
        )?;
        Ok(())
    }

    /// A delayed handoff confirmation cannot replace a newer Hub selection.
    pub(crate) fn update_session_if_unchanged(
        &self,
        chat_id: &str,
        engine: &str,
        session_id: &str,
        previous: Option<&SessionRecord>,
    ) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        let now = Utc::now().to_rfc3339();
        let changed = match previous {
            Some(row) => conn.execute(
                "UPDATE sessions SET session_id = ?1, updated_at = ?2, turns = turns + 1, reported_model = NULL
                 WHERE chat_id = ?3 AND engine = ?4 AND session_id = ?5 AND updated_at = ?6 AND turns = ?7",
                params![session_id, now, chat_id, engine, row.session_id, row.updated_at, row.turns],
            )?,
            None => conn.execute(
                "INSERT OR IGNORE INTO sessions (chat_id, engine, session_id, turns, updated_at)
                 VALUES (?1, ?2, ?3, 1, ?4)",
                params![chat_id, engine, session_id, now],
            )?,
        };
        anyhow::ensure!(changed == 1, "Hub session changed during handoff");
        Ok(())
    }

    pub fn clear_session(&self, chat_id: &str) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute("DELETE FROM sessions WHERE chat_id = ?1", params![chat_id])?;
        Ok(())
    }

    pub fn last_active_chat_id(&self) -> Result<Option<String>> {
        let conn = self.conn.lock().unwrap();
        let res = conn
            .query_row(
                "SELECT chat_id FROM messages WHERE direction = 'in' ORDER BY created_at DESC LIMIT 1",
                [],
                |r| r.get(0),
            )
            .optional()?;
        Ok(res)
    }

    // Only an explicit handoff may replace an origin. Recovery must use the
    // insert-only path below, never an arbitrary last active conversation.
    pub fn orca_mode_origin(
        &self,
        region: &str,
        app_id: &str,
        bot_id: &str,
        origin: Option<(&str, bool)>,
    ) -> Result<Option<(String, bool)>> {
        let conn = self.conn.lock().unwrap();
        if let Some((chat, private)) = origin {
            conn.execute(
                "INSERT OR REPLACE INTO orca_mode_origin (singleton, region, app_id, bot_id, chat_id, private)
                 VALUES (1, ?1, ?2, ?3, ?4, ?5)",
                params![region, app_id, bot_id, chat, private],
            )?;
        }
        Ok(conn
            .query_row(
                "SELECT chat_id, private FROM orca_mode_origin
                 WHERE singleton = 1 AND region = ?1 AND app_id = ?2 AND bot_id = ?3",
                params![region, app_id, bot_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?)
    }

    // Check the currently pinned scope and claim the message in one statement.
    // A network lookup started before another handoff cannot revive its old chat.
    pub(crate) fn claim_direct_command(
        &self,
        scope: (&str, &str, &str),
        origin: (&str, bool),
        id: &str,
        sender: &str,
        text: &str,
    ) -> Result<bool> {
        let changed = self.conn.lock().unwrap().execute(
            "INSERT OR IGNORE INTO messages (message_id, chat_id, sender_id, direction, content, created_at)
             SELECT ?6, chat_id, ?7, 'in', ?8, ?9 FROM orca_mode_origin
             WHERE singleton = 1 AND region = ?1 AND app_id = ?2 AND bot_id = ?3 AND chat_id = ?4 AND private = ?5",
            params![scope.0, scope.1, scope.2, origin.0, origin.1, id, sender, text, Utc::now().to_rfc3339()],
        )?;
        Ok(changed == 1)
    }

    // Historical IDs are lookup hints only. Do not read message text or
    // quarantine, and take at most one message per chat for this sender.
    pub(crate) fn inbound_anchors(&self, sender: &str) -> Result<Vec<(String, String)>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT chat_id, message_id FROM messages
             WHERE rowid IN (
                 SELECT MAX(rowid) FROM messages
                 WHERE direction = 'in' AND sender_id = ?1
                   AND chat_id GLOB 'oc_?*' AND message_id GLOB 'om_?*'
                 GROUP BY chat_id
             ) ORDER BY rowid DESC LIMIT 9",
        )?;
        let rows = stmt.query_map([sender], |r| Ok((r.get(0)?, r.get(1)?)))?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    pub(crate) fn recover_private_origin(
        &self,
        region: &str,
        app_id: &str,
        bot_id: &str,
        chat: &str,
    ) -> Result<bool> {
        let changed = self.conn.lock().unwrap().execute(
            "INSERT OR IGNORE INTO orca_mode_origin (singleton, region, app_id, bot_id, chat_id, private)
             VALUES (1, ?1, ?2, ?3, ?4, 1)",
            params![region, app_id, bot_id, chat],
        )?;
        Ok(changed == 1)
    }

    pub fn clear_orca_mode_origin(
        &self,
        region: &str,
        app_id: &str,
        bot_id: &str,
        chat: &str,
    ) -> Result<()> {
        self.conn
            .lock()
            .unwrap()
            .execute("DELETE FROM orca_mode_origin WHERE region=?1 AND app_id=?2 AND bot_id=?3 AND chat_id=?4",
                params![region, app_id, bot_id, chat])?;
        Ok(())
    }

    // ---- Quarantine ----
    pub fn add_quarantine(
        &self,
        id: &str,
        message_id: &str,
        chat_id: &str,
        sender_id: &str,
        text: &str,
    ) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        let now = Utc::now().to_rfc3339();
        conn.execute(
            "INSERT OR IGNORE INTO quarantine (id, message_id, chat_id, sender_id, text, released, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, 0, ?6)",
            params![id, message_id, chat_id, sender_id, text, now],
        )?;
        Ok(())
    }

    pub fn list_quarantine(&self, include_released: bool) -> Result<Vec<QuarantineRecord>> {
        let conn = self.conn.lock().unwrap();
        let sql = if include_released {
            "SELECT id, message_id, chat_id, sender_id, text, released, created_at FROM quarantine ORDER BY created_at DESC LIMIT 100"
        } else {
            "SELECT id, message_id, chat_id, sender_id, text, released, created_at FROM quarantine WHERE released = 0 ORDER BY created_at DESC LIMIT 100"
        };
        let mut stmt = conn.prepare(sql)?;
        let rows = stmt.query_map([], |r| {
            Ok(QuarantineRecord {
                id: r.get(0)?,
                message_id: r.get(1)?,
                chat_id: r.get(2)?,
                sender_id: r.get(3)?,
                text: r.get(4)?,
                released: r.get::<_, i64>(5)? != 0,
                created_at: r.get(6)?,
            })
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    pub fn release_quarantine(&self, id: &str) -> Result<Option<QuarantineRecord>> {
        let conn = self.conn.lock().unwrap();
        let rec = conn
            .query_row(
                "SELECT id, message_id, chat_id, sender_id, text, released, created_at FROM quarantine WHERE id = ?1",
                params![id],
                |r| {
                    Ok(QuarantineRecord {
                        id: r.get(0)?,
                        message_id: r.get(1)?,
                        chat_id: r.get(2)?,
                        sender_id: r.get(3)?,
                        text: r.get(4)?,
                        released: r.get::<_, i64>(5)? != 0,
                        created_at: r.get(6)?,
                    })
                },
            )
            .optional()?;
        if rec.is_some() {
            conn.execute("UPDATE quarantine SET released = 1 WHERE id = ?1", params![id])?;
        }
        Ok(rec)
    }

    // ---- Durable Waits ----
    pub fn insert_wait(&self, w: &WaitRecord) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO waits (id, kind, spec_json, prompt, chat_id, status, next_check_at, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![
                w.id,
                w.kind,
                w.spec_json,
                w.prompt,
                w.chat_id,
                w.status,
                w.next_check_at,
                w.created_at
            ],
        )?;
        Ok(())
    }

    pub fn list_waits(&self, only_pending: bool) -> Result<Vec<WaitRecord>> {
        let conn = self.conn.lock().unwrap();
        let sql = if only_pending {
            "SELECT id, kind, spec_json, prompt, chat_id, status, next_check_at, created_at FROM waits WHERE status = 'pending' ORDER BY created_at DESC"
        } else {
            "SELECT id, kind, spec_json, prompt, chat_id, status, next_check_at, created_at FROM waits ORDER BY created_at DESC LIMIT 100"
        };
        let mut stmt = conn.prepare(sql)?;
        let rows = stmt.query_map([], |r| {
            Ok(WaitRecord {
                id: r.get(0)?,
                kind: r.get(1)?,
                spec_json: r.get(2)?,
                prompt: r.get(3)?,
                chat_id: r.get(4)?,
                status: r.get(5)?,
                next_check_at: r.get(6)?,
                created_at: r.get(7)?,
            })
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    pub fn update_wait_status(&self, id: &str, status: &str) -> Result<bool> {
        let conn = self.conn.lock().unwrap();
        let n = conn.execute(
            "UPDATE waits SET status = ?1 WHERE id = ?2",
            params![status, id],
        )?;
        Ok(n > 0)
    }

    pub fn update_wait_next_check(&self, id: &str, next_check_at: &str) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "UPDATE waits SET next_check_at = ?1 WHERE id = ?2",
            params![next_check_at, id],
        )?;
        Ok(())
    }

    // ---- Crons ----
    pub fn insert_cron(&self, c: &CronRecord) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO crons (id, expr, prompt, chat_id, paused, last_run_at, next_run_at, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![
                c.id,
                c.expr,
                c.prompt,
                c.chat_id,
                if c.paused { 1 } else { 0 },
                c.last_run_at,
                c.next_run_at,
                c.created_at
            ],
        )?;
        Ok(())
    }

    pub fn list_crons(&self) -> Result<Vec<CronRecord>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT id, expr, prompt, chat_id, paused, last_run_at, next_run_at, created_at FROM crons ORDER BY created_at DESC",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok(CronRecord {
                id: r.get(0)?,
                expr: r.get(1)?,
                prompt: r.get(2)?,
                chat_id: r.get(3)?,
                paused: r.get::<_, i64>(4)? != 0,
                last_run_at: r.get(5)?,
                next_run_at: r.get(6)?,
                created_at: r.get(7)?,
            })
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    pub fn set_cron_paused(&self, id: &str, paused: bool) -> Result<bool> {
        let conn = self.conn.lock().unwrap();
        let n = conn.execute(
            "UPDATE crons SET paused = ?1 WHERE id = ?2",
            params![if paused { 1 } else { 0 }, id],
        )?;
        Ok(n > 0)
    }

    pub fn update_cron_run(&self, id: &str, last_run_at: &str, next_run_at: &str) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "UPDATE crons SET last_run_at = ?1, next_run_at = ?2 WHERE id = ?3",
            params![last_run_at, next_run_at, id],
        )?;
        Ok(())
    }

    pub fn delete_cron(&self, id: &str) -> Result<bool> {
        let conn = self.conn.lock().unwrap();
        let n = conn.execute("DELETE FROM crons WHERE id = ?1", params![id])?;
        Ok(n > 0)
    }

    // ---- Spawns (ADE Multi-Agent Worktree / PTY Sessions) ----
    pub fn insert_spawn(&self, s: &SpawnRecord) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO spawns (id, engine, repo_dir, worktree_dir, branch, prompt, pid, status, log_path, input_path, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
            params![
                s.id,
                s.engine,
                s.repo_dir,
                s.worktree_dir,
                s.branch,
                s.prompt,
                s.pid,
                s.status,
                s.log_path,
                s.input_path,
                s.created_at,
                s.updated_at
            ],
        )?;
        Ok(())
    }

    pub fn list_spawns(&self) -> Result<Vec<SpawnRecord>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT id, engine, repo_dir, worktree_dir, branch, prompt, pid, status, log_path, input_path, created_at, updated_at
             FROM spawns
             ORDER BY CASE status WHEN 'needs_you' THEN 0 WHEN 'running' THEN 1 ELSE 2 END, updated_at DESC",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok(SpawnRecord {
                id: r.get(0)?,
                engine: r.get(1)?,
                repo_dir: r.get(2)?,
                worktree_dir: r.get(3)?,
                branch: r.get(4)?,
                prompt: r.get(5)?,
                pid: r.get(6)?,
                status: r.get(7)?,
                log_path: r.get(8)?,
                input_path: r.get(9)?,
                created_at: r.get(10)?,
                updated_at: r.get(11)?,
            })
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    pub fn get_spawn(&self, id: &str) -> Result<Option<SpawnRecord>> {
        let conn = self.conn.lock().unwrap();
        let row = conn
            .query_row(
                "SELECT id, engine, repo_dir, worktree_dir, branch, prompt, pid, status, log_path, input_path, created_at, updated_at
                 FROM spawns WHERE id = ?1 OR id LIKE ?2 LIMIT 1",
                params![id, format!("{id}%")],
                |r| {
                    Ok(SpawnRecord {
                        id: r.get(0)?,
                        engine: r.get(1)?,
                        repo_dir: r.get(2)?,
                        worktree_dir: r.get(3)?,
                        branch: r.get(4)?,
                        prompt: r.get(5)?,
                        pid: r.get(6)?,
                        status: r.get(7)?,
                        log_path: r.get(8)?,
                        input_path: r.get(9)?,
                        created_at: r.get(10)?,
                        updated_at: r.get(11)?,
                    })
                },
            )
            .optional()?;
        Ok(row)
    }

    pub fn update_spawn_status(&self, id: &str, status: &str, pid: Option<i64>) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        let now = Utc::now().to_rfc3339();
        conn.execute(
            "UPDATE spawns SET status = ?1, pid = COALESCE(?2, pid), updated_at = ?3 WHERE id = ?4",
            params![status, pid, now, id],
        )?;
        Ok(())
    }

    pub fn delete_spawn(&self, id: &str) -> Result<bool> {
        let conn = self.conn.lock().unwrap();
        let n = conn.execute("DELETE FROM spawns WHERE id = ?1", params![id])?;
        Ok(n > 0)
    }
}

const SCHEMA_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS cli_audit (
    id INTEGER PRIMARY KEY,
    created_at TEXT NOT NULL,
    command TEXT NOT NULL,
    arguments TEXT NOT NULL,
    result TEXT NOT NULL CHECK (result IN ('allowed', 'refused')),
    reason TEXT NOT NULL,
    markers TEXT NOT NULL,
    parent_pid INTEGER NOT NULL,
    parent_process TEXT NOT NULL,
    cwd TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS messages (
    message_id TEXT PRIMARY KEY,
    chat_id TEXT NOT NULL,
    sender_id TEXT NOT NULL,
    direction TEXT NOT NULL,
    content TEXT NOT NULL,
    created_at TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_messages_chat_time ON messages(chat_id, created_at DESC);

CREATE TABLE IF NOT EXISTS orca_mode_origin (
    singleton INTEGER PRIMARY KEY CHECK (singleton = 1),
    region TEXT NOT NULL,
    app_id TEXT NOT NULL,
    bot_id TEXT NOT NULL,
    chat_id TEXT NOT NULL,
    private INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS running_binding (
    instance TEXT PRIMARY KEY,
    mode TEXT NOT NULL,
    bot_id TEXT,
    observed_at TEXT NOT NULL,
    audit_id INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS last_chat_switch (
    instance TEXT PRIMARY KEY,
    source TEXT NOT NULL,
    sender_open_id TEXT NOT NULL,
    chat_id TEXT NOT NULL,
    before_mode TEXT NOT NULL,
    before_bot_id TEXT,
    after_mode TEXT NOT NULL,
    after_bot_id TEXT,
    consumed_at TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS sessions (
    chat_id TEXT PRIMARY KEY,
    engine TEXT NOT NULL,
    session_id TEXT NOT NULL,
    reported_model TEXT,
    turns INTEGER NOT NULL DEFAULT 1,
    updated_at TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS waits (
    id TEXT PRIMARY KEY,
    kind TEXT NOT NULL,
    spec_json TEXT NOT NULL,
    prompt TEXT NOT NULL,
    chat_id TEXT,
    status TEXT NOT NULL DEFAULT 'pending',
    next_check_at TEXT NOT NULL,
    created_at TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_waits_pending ON waits(status, next_check_at);

CREATE TABLE IF NOT EXISTS crons (
    id TEXT PRIMARY KEY,
    expr TEXT NOT NULL,
    prompt TEXT NOT NULL,
    chat_id TEXT,
    paused INTEGER NOT NULL DEFAULT 0,
    last_run_at TEXT,
    next_run_at TEXT NOT NULL,
    created_at TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS quarantine (
    id TEXT PRIMARY KEY,
    message_id TEXT UNIQUE NOT NULL,
    chat_id TEXT NOT NULL,
    sender_id TEXT NOT NULL,
    text TEXT NOT NULL,
    released INTEGER NOT NULL DEFAULT 0,
    created_at TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS spawns (
    id TEXT PRIMARY KEY,
    engine TEXT NOT NULL,
    repo_dir TEXT NOT NULL,
    worktree_dir TEXT,
    branch TEXT,
    prompt TEXT NOT NULL,
    pid INTEGER,
    status TEXT NOT NULL,
    log_path TEXT NOT NULL,
    input_path TEXT NOT NULL,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL
);
"#;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn migrates_sessions_and_keeps_reports_only_for_the_same_engine_and_session() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("namo.db");
        Connection::open(&path).unwrap().execute_batch(
            "CREATE TABLE sessions (chat_id TEXT PRIMARY KEY, engine TEXT, session_id TEXT, turns INTEGER, updated_at TEXT);
             INSERT INTO sessions VALUES ('chat','codex','one',1,'then');",
        ).unwrap();
        let store = Store::open(&path).unwrap();
        let report = || store.get_session("chat").unwrap().unwrap().reported_model;
        assert_eq!(report(), None);
        store.upsert_session_model("chat", "codex", "one", Some("actual")).unwrap();
        store.upsert_session("chat", "codex", "one").unwrap();
        assert_eq!(report().as_deref(), Some("actual"));
        store.upsert_session("chat", "codex", "two").unwrap();
        assert_eq!(report(), None);
        store.upsert_session_model("chat", "codex", "two", Some("new")).unwrap();
        store.upsert_session("chat", "claude", "two").unwrap();
        assert_eq!(report(), None);
    }

    #[test]
    fn dedups_messages_and_tracks_sessions() {
        let tmp = tempfile::tempdir().unwrap();
        let store = Store::open(&tmp.path().join("namo.db")).unwrap();
        assert!(store.record_message("m1", "c1", "u1", "in", "hello").unwrap());
        assert!(!store.record_message("m1", "c1", "u1", "in", "hello").unwrap());

        store.upsert_session("c1", "agy", "sess-1").unwrap();
        store.upsert_session("c1", "agy", "sess-1").unwrap();
        let s = store.get_session("c1").unwrap().unwrap();
        assert_eq!(s.turns, 2);
        assert_eq!(s.engine, "agy");
    }
}
