use crate::errors::AppResult;
use chrono::{DateTime, Duration, Utc};
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::path::Path;

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct EventFilter {
    #[serde(default)]
    pub event_types: Vec<String>,
    #[serde(default)]
    pub projects: Vec<String>,
    #[serde(default)]
    pub keys: Vec<String>,
    #[serde(default)]
    pub fields: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub actor: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub not_actor: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub not_body_prefix: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub to_status: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub from_status: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mention: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Subscription {
    pub id: String,
    pub profile: String,
    #[serde(default)]
    pub projects: Vec<String>,
    #[serde(default)]
    pub keys: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub jql: Option<String>,
    #[serde(default)]
    pub extra_fields: Vec<String>,
    #[serde(default)]
    pub filter: EventFilter,
    #[serde(default = "default_interval_ms")]
    pub interval_ms: u64,
    #[serde(default = "default_sweep_interval_ms")]
    pub sweep_interval_ms: u64,
    #[serde(default)]
    pub emit_initial: bool,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default)]
    pub created_at: String,
    #[serde(default)]
    pub updated_at: String,
}

fn default_interval_ms() -> u64 {
    5_000
}
fn default_sweep_interval_ms() -> u64 {
    180_000
}
fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Sink {
    pub id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub subscription_id: Option<String>,
    pub kind: String, // "exec" | "http" | "jsonl"
    pub config: Value,
    #[serde(default)]
    pub filter: EventFilter,
    #[serde(default = "default_debounce_ms")]
    pub debounce_ms: u64,
    #[serde(default = "default_max_batch")]
    pub max_batch: usize,
    #[serde(default = "default_sink_timeout_ms")]
    pub timeout_ms: u64,
    #[serde(default = "default_max_retries")]
    pub max_retries: u32,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default)]
    pub consecutive_failures: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
    #[serde(default)]
    pub last_delivered_seq: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_delivered_at: Option<String>,
    #[serde(default)]
    pub created_at: String,
    #[serde(default)]
    pub updated_at: String,
}

fn default_debounce_ms() -> u64 {
    300
}
fn default_max_batch() -> usize {
    100
}
fn default_sink_timeout_ms() -> u64 {
    15_000
}
fn default_max_retries() -> u32 {
    3
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct JiraEvent {
    pub seq: i64,
    pub dedupe_key: String,
    pub profile: String,
    pub issue_key: String,
    pub event_type: String,
    pub occurred_at: String,
    pub detected_at: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub actor: Option<Value>,
    pub payload: Value,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IssueStateRow {
    pub profile: String,
    pub issue_key: String,
    pub updated_at: String,
    pub history_head: i64,
    pub comment_ids: Vec<String>,
    pub raw_issue: Value,
    pub comments_complete: bool,
    pub changelog_complete: bool,
    pub missing: bool,
    pub hydrated_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProfileHealthRow {
    pub profile: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timezone: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub watermark_utc: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_probe_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_sweep_at: Option<String>,
    pub health: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub health_detail: Option<String>,
    pub consecutive_errors: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_retry_at: Option<String>,
    pub updated_at: String,
}

pub struct DaemonStore {
    conn: Connection,
}

impl DaemonStore {
    pub fn open(db_path: &Path) -> AppResult<Self> {
        if let Some(parent) = db_path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let conn = Connection::open(db_path)?;
        conn.execute_batch(
            "
            PRAGMA journal_mode = WAL;
            PRAGMA synchronous = NORMAL;
            PRAGMA busy_timeout = 5000;
            PRAGMA foreign_keys = ON;

            CREATE TABLE IF NOT EXISTS subscriptions (
                id TEXT PRIMARY KEY,
                profile TEXT NOT NULL,
                projects_json TEXT NOT NULL,
                keys_json TEXT NOT NULL,
                jql TEXT,
                extra_fields_json TEXT NOT NULL,
                filter_json TEXT NOT NULL,
                interval_ms INTEGER NOT NULL,
                sweep_interval_ms INTEGER NOT NULL,
                emit_initial INTEGER NOT NULL DEFAULT 0,
                enabled INTEGER NOT NULL DEFAULT 1,
                created_at TEXT NOT NULL,
                updated_at TEXT NOT NULL
            );

            CREATE TABLE IF NOT EXISTS sinks (
                id TEXT PRIMARY KEY,
                subscription_id TEXT,
                kind TEXT NOT NULL,
                config_json TEXT NOT NULL,
                filter_json TEXT NOT NULL,
                debounce_ms INTEGER NOT NULL,
                max_batch INTEGER NOT NULL,
                timeout_ms INTEGER NOT NULL,
                max_retries INTEGER NOT NULL,
                enabled INTEGER NOT NULL DEFAULT 1,
                consecutive_failures INTEGER NOT NULL DEFAULT 0,
                last_error TEXT,
                last_delivered_seq INTEGER NOT NULL DEFAULT 0,
                last_delivered_at TEXT,
                created_at TEXT NOT NULL,
                updated_at TEXT NOT NULL
            );

            CREATE TABLE IF NOT EXISTS issue_state (
                profile TEXT NOT NULL,
                issue_key TEXT NOT NULL,
                updated_at TEXT NOT NULL,
                history_head INTEGER NOT NULL DEFAULT 0,
                comment_ids_json TEXT NOT NULL,
                raw_issue_json TEXT NOT NULL,
                comments_complete INTEGER NOT NULL DEFAULT 0,
                changelog_complete INTEGER NOT NULL DEFAULT 0,
                missing INTEGER NOT NULL DEFAULT 0,
                hydrated_at TEXT NOT NULL,
                PRIMARY KEY (profile, issue_key)
            );
            CREATE INDEX IF NOT EXISTS idx_issue_state_updated ON issue_state (profile, updated_at);

            CREATE TABLE IF NOT EXISTS events (
                seq INTEGER PRIMARY KEY AUTOINCREMENT,
                dedupe_key TEXT UNIQUE NOT NULL,
                profile TEXT NOT NULL,
                issue_key TEXT NOT NULL,
                event_type TEXT NOT NULL,
                occurred_at TEXT NOT NULL,
                detected_at TEXT NOT NULL,
                actor_json TEXT,
                payload_json TEXT NOT NULL
            );
            CREATE INDEX IF NOT EXISTS idx_events_profile_seq ON events (profile, seq);
            CREATE INDEX IF NOT EXISTS idx_events_issue_seq ON events (issue_key, seq);
            CREATE INDEX IF NOT EXISTS idx_events_detected ON events (detected_at);

            CREATE TABLE IF NOT EXISTS consumer_cursors (
                consumer_id TEXT PRIMARY KEY,
                last_seq INTEGER NOT NULL,
                updated_at TEXT NOT NULL
            );

            CREATE TABLE IF NOT EXISTS profile_state (
                profile TEXT PRIMARY KEY,
                timezone TEXT,
                watermark_utc TEXT,
                last_probe_at TEXT,
                last_sweep_at TEXT,
                health TEXT NOT NULL DEFAULT 'idle',
                health_detail TEXT,
                consecutive_errors INTEGER NOT NULL DEFAULT 0,
                next_retry_at TEXT,
                updated_at TEXT NOT NULL
            );
            ",
        )?;
        Ok(Self { conn })
    }

    pub fn upsert_subscription(&self, mut sub: Subscription) -> AppResult<Subscription> {
        let now = Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
        if sub.created_at.is_empty() {
            sub.created_at = self
                .get_subscription(&sub.id)?
                .map(|s| s.created_at)
                .unwrap_or_else(|| now.clone());
        }
        sub.updated_at = now;
        sub.interval_ms = sub.interval_ms.clamp(250, 3_600_000);
        sub.sweep_interval_ms = sub.sweep_interval_ms.clamp(5_000, 86_400_000);

        self.conn.execute(
            "INSERT INTO subscriptions (id, profile, projects_json, keys_json, jql, extra_fields_json, filter_json, interval_ms, sweep_interval_ms, emit_initial, enabled, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)
             ON CONFLICT(id) DO UPDATE SET
                profile = excluded.profile,
                projects_json = excluded.projects_json,
                keys_json = excluded.keys_json,
                jql = excluded.jql,
                extra_fields_json = excluded.extra_fields_json,
                filter_json = excluded.filter_json,
                interval_ms = excluded.interval_ms,
                sweep_interval_ms = excluded.sweep_interval_ms,
                emit_initial = excluded.emit_initial,
                enabled = excluded.enabled,
                updated_at = excluded.updated_at",
            params![
                sub.id,
                sub.profile,
                serde_json::to_string(&sub.projects)?,
                serde_json::to_string(&sub.keys)?,
                sub.jql,
                serde_json::to_string(&sub.extra_fields)?,
                serde_json::to_string(&sub.filter)?,
                sub.interval_ms as i64,
                sub.sweep_interval_ms as i64,
                if sub.emit_initial { 1 } else { 0 },
                if sub.enabled { 1 } else { 0 },
                sub.created_at,
                sub.updated_at,
            ],
        )?;
        Ok(sub)
    }

    pub fn get_subscription(&self, id: &str) -> AppResult<Option<Subscription>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, profile, projects_json, keys_json, jql, extra_fields_json, filter_json, interval_ms, sweep_interval_ms, emit_initial, enabled, created_at, updated_at
             FROM subscriptions WHERE id = ?1",
        )?;
        let row = stmt
            .query_row(params![id], |r| {
                Ok(Subscription {
                    id: r.get(0)?,
                    profile: r.get(1)?,
                    projects: serde_json::from_str(&r.get::<_, String>(2)?).unwrap_or_default(),
                    keys: serde_json::from_str(&r.get::<_, String>(3)?).unwrap_or_default(),
                    jql: r.get(4)?,
                    extra_fields: serde_json::from_str(&r.get::<_, String>(5)?).unwrap_or_default(),
                    filter: serde_json::from_str(&r.get::<_, String>(6)?).unwrap_or_default(),
                    interval_ms: r.get::<_, i64>(7)? as u64,
                    sweep_interval_ms: r.get::<_, i64>(8)? as u64,
                    emit_initial: r.get::<_, i64>(9)? != 0,
                    enabled: r.get::<_, i64>(10)? != 0,
                    created_at: r.get(11)?,
                    updated_at: r.get(12)?,
                })
            })
            .optional()?;
        Ok(row)
    }

    pub fn list_subscriptions(&self) -> AppResult<Vec<Subscription>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, profile, projects_json, keys_json, jql, extra_fields_json, filter_json, interval_ms, sweep_interval_ms, emit_initial, enabled, created_at, updated_at
             FROM subscriptions ORDER BY id ASC",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok(Subscription {
                id: r.get(0)?,
                profile: r.get(1)?,
                projects: serde_json::from_str(&r.get::<_, String>(2)?).unwrap_or_default(),
                keys: serde_json::from_str(&r.get::<_, String>(3)?).unwrap_or_default(),
                jql: r.get(4)?,
                extra_fields: serde_json::from_str(&r.get::<_, String>(5)?).unwrap_or_default(),
                filter: serde_json::from_str(&r.get::<_, String>(6)?).unwrap_or_default(),
                interval_ms: r.get::<_, i64>(7)? as u64,
                sweep_interval_ms: r.get::<_, i64>(8)? as u64,
                emit_initial: r.get::<_, i64>(9)? != 0,
                enabled: r.get::<_, i64>(10)? != 0,
                created_at: r.get(11)?,
                updated_at: r.get(12)?,
            })
        })?;
        let mut out = Vec::new();
        for item in rows {
            out.push(item?);
        }
        Ok(out)
    }

    pub fn delete_subscription(&self, id: &str) -> AppResult<bool> {
        let n = self
            .conn
            .execute("DELETE FROM subscriptions WHERE id = ?1", params![id])?;
        Ok(n > 0)
    }

    pub fn upsert_sink(&self, mut sink: Sink) -> AppResult<Sink> {
        let now = Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
        if let Some(existing) = self.get_sink(&sink.id)? {
            sink.created_at = existing.created_at;
            if sink.last_delivered_seq == 0 {
                sink.last_delivered_seq = existing.last_delivered_seq;
            }
            if sink.last_delivered_at.is_none() {
                sink.last_delivered_at = existing.last_delivered_at;
            }
        } else if sink.created_at.is_empty() {
            sink.created_at = now.clone();
        }
        sink.updated_at = now;
        sink.debounce_ms = sink.debounce_ms.min(60_000);
        sink.max_batch = sink.max_batch.clamp(1, 500);
        sink.timeout_ms = sink.timeout_ms.clamp(500, 120_000);

        self.conn.execute(
            "INSERT INTO sinks (id, subscription_id, kind, config_json, filter_json, debounce_ms, max_batch, timeout_ms, max_retries, enabled, consecutive_failures, last_error, last_delivered_seq, last_delivered_at, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16)
             ON CONFLICT(id) DO UPDATE SET
                subscription_id = excluded.subscription_id,
                kind = excluded.kind,
                config_json = excluded.config_json,
                filter_json = excluded.filter_json,
                debounce_ms = excluded.debounce_ms,
                max_batch = excluded.max_batch,
                timeout_ms = excluded.timeout_ms,
                max_retries = excluded.max_retries,
                enabled = excluded.enabled,
                updated_at = excluded.updated_at",
            params![
                sink.id,
                sink.subscription_id,
                sink.kind,
                serde_json::to_string(&sink.config)?,
                serde_json::to_string(&sink.filter)?,
                sink.debounce_ms as i64,
                sink.max_batch as i64,
                sink.timeout_ms as i64,
                sink.max_retries as i64,
                if sink.enabled { 1 } else { 0 },
                sink.consecutive_failures as i64,
                sink.last_error,
                sink.last_delivered_seq,
                sink.last_delivered_at,
                sink.created_at,
                sink.updated_at,
            ],
        )?;
        Ok(sink)
    }

    pub fn get_sink(&self, id: &str) -> AppResult<Option<Sink>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, subscription_id, kind, config_json, filter_json, debounce_ms, max_batch, timeout_ms, max_retries, enabled, consecutive_failures, last_error, last_delivered_seq, last_delivered_at, created_at, updated_at
             FROM sinks WHERE id = ?1",
        )?;
        let row = stmt
            .query_row(params![id], Self::map_sink)
            .optional()?;
        Ok(row)
    }

    pub fn list_sinks(&self) -> AppResult<Vec<Sink>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, subscription_id, kind, config_json, filter_json, debounce_ms, max_batch, timeout_ms, max_retries, enabled, consecutive_failures, last_error, last_delivered_seq, last_delivered_at, created_at, updated_at
             FROM sinks ORDER BY id ASC",
        )?;
        let rows = stmt.query_map([], Self::map_sink)?;
        let mut out = Vec::new();
        for item in rows {
            out.push(item?);
        }
        Ok(out)
    }

    fn map_sink(r: &rusqlite::Row<'_>) -> rusqlite::Result<Sink> {
        Ok(Sink {
            id: r.get(0)?,
            subscription_id: r.get(1)?,
            kind: r.get(2)?,
            config: serde_json::from_str(&r.get::<_, String>(3)?).unwrap_or(json!({})),
            filter: serde_json::from_str(&r.get::<_, String>(4)?).unwrap_or_default(),
            debounce_ms: r.get::<_, i64>(5)? as u64,
            max_batch: r.get::<_, i64>(6)? as usize,
            timeout_ms: r.get::<_, i64>(7)? as u64,
            max_retries: r.get::<_, i64>(8)? as u32,
            enabled: r.get::<_, i64>(9)? != 0,
            consecutive_failures: r.get::<_, i64>(10)? as u32,
            last_error: r.get(11)?,
            last_delivered_seq: r.get(12)?,
            last_delivered_at: r.get(13)?,
            created_at: r.get(14)?,
            updated_at: r.get(15)?,
        })
    }

    pub fn delete_sink(&self, id: &str) -> AppResult<bool> {
        let n = self
            .conn
            .execute("DELETE FROM sinks WHERE id = ?1", params![id])?;
        Ok(n > 0)
    }

    pub fn record_sink_delivery(&self, id: &str, last_seq: i64) -> AppResult<()> {
        let now = Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
        self.conn.execute(
            "UPDATE sinks SET consecutive_failures = 0, last_error = NULL, last_delivered_seq = MAX(last_delivered_seq, ?2), last_delivered_at = ?3, updated_at = ?3 WHERE id = ?1",
            params![id, last_seq, now],
        )?;
        Ok(())
    }

    pub fn record_sink_failure(&self, id: &str, err: &str) -> AppResult<()> {
        let now = Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
        let msg: String = err.chars().take(500).collect();
        self.conn.execute(
            "UPDATE sinks SET consecutive_failures = consecutive_failures + 1, last_error = ?2, updated_at = ?3 WHERE id = ?1",
            params![id, msg, now],
        )?;
        Ok(())
    }

    pub fn get_issue_state(&self, profile: &str, issue_key: &str) -> AppResult<Option<IssueStateRow>> {
        let mut stmt = self.conn.prepare(
            "SELECT profile, issue_key, updated_at, history_head, comment_ids_json, raw_issue_json, comments_complete, changelog_complete, missing, hydrated_at
             FROM issue_state WHERE profile = ?1 AND issue_key = ?2",
        )?;
        let row = stmt
            .query_row(params![profile, issue_key], |r| {
                Ok(IssueStateRow {
                    profile: r.get(0)?,
                    issue_key: r.get(1)?,
                    updated_at: r.get(2)?,
                    history_head: r.get(3)?,
                    comment_ids: serde_json::from_str(&r.get::<_, String>(4)?).unwrap_or_default(),
                    raw_issue: serde_json::from_str(&r.get::<_, String>(5)?).unwrap_or(json!({})),
                    comments_complete: r.get::<_, i64>(6)? != 0,
                    changelog_complete: r.get::<_, i64>(7)? != 0,
                    missing: r.get::<_, i64>(8)? != 0,
                    hydrated_at: r.get(9)?,
                })
            })
            .optional()?;
        Ok(row)
    }

    pub fn upsert_issue_state(&self, row: &IssueStateRow) -> AppResult<()> {
        self.conn.execute(
            "INSERT INTO issue_state (profile, issue_key, updated_at, history_head, comment_ids_json, raw_issue_json, comments_complete, changelog_complete, missing, hydrated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
             ON CONFLICT(profile, issue_key) DO UPDATE SET
                updated_at = excluded.updated_at,
                history_head = excluded.history_head,
                comment_ids_json = excluded.comment_ids_json,
                raw_issue_json = excluded.raw_issue_json,
                comments_complete = excluded.comments_complete,
                changelog_complete = excluded.changelog_complete,
                missing = excluded.missing,
                hydrated_at = excluded.hydrated_at",
            params![
                row.profile,
                row.issue_key,
                row.updated_at,
                row.history_head,
                serde_json::to_string(&row.comment_ids)?,
                serde_json::to_string(&row.raw_issue)?,
                if row.comments_complete { 1 } else { 0 },
                if row.changelog_complete { 1 } else { 0 },
                if row.missing { 1 } else { 0 },
                row.hydrated_at,
            ],
        )?;
        Ok(())
    }

    pub fn list_changed_issues(
        &self,
        profile: &str,
        since_iso: &str,
    ) -> AppResult<Vec<(String, String)>> {
        let mut stmt = self.conn.prepare(
            "SELECT issue_key, updated_at FROM issue_state
             WHERE profile = ?1 AND missing = 0 AND updated_at >= ?2
             ORDER BY updated_at ASC",
        )?;
        let rows = stmt.query_map(params![profile, since_iso], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        })?;
        let mut out = Vec::new();
        for item in rows {
            out.push(item?);
        }
        Ok(out)
    }

    pub fn count_issue_states(&self, profile: &str) -> AppResult<usize> {
        let count: i64 = self.conn.query_row(
            "SELECT COUNT(*) FROM issue_state WHERE profile = ?1",
            params![profile],
            |r| r.get(0),
        )?;
        Ok(count.max(0) as usize)
    }

    pub fn insert_event(
        &self,
        dedupe_key: &str,
        profile: &str,
        issue_key: &str,
        event_type: &str,
        occurred_at: &str,
        actor: Option<&Value>,
        payload: &Value,
    ) -> AppResult<Option<JiraEvent>> {
        let detected_at = Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
        let actor_json = match actor {
            Some(v) if !v.is_null() => Some(serde_json::to_string(v)?),
            _ => None,
        };
        let payload_json = serde_json::to_string(payload)?;
        let inserted = self.conn.execute(
            "INSERT OR IGNORE INTO events (dedupe_key, profile, issue_key, event_type, occurred_at, detected_at, actor_json, payload_json)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![
                dedupe_key,
                profile,
                issue_key,
                event_type,
                occurred_at,
                detected_at,
                actor_json,
                payload_json,
            ],
        )?;
        if inserted == 0 {
            return Ok(None);
        }
        let seq = self.conn.last_insert_rowid();
        Ok(Some(JiraEvent {
            seq,
            dedupe_key: dedupe_key.to_string(),
            profile: profile.to_string(),
            issue_key: issue_key.to_string(),
            event_type: event_type.to_string(),
            occurred_at: occurred_at.to_string(),
            detected_at,
            actor: actor.cloned().filter(|v| !v.is_null()),
            payload: payload.clone(),
        }))
    }

    pub fn latest_seq(&self) -> AppResult<i64> {
        let seq: Option<i64> = self
            .conn
            .query_row("SELECT MAX(seq) FROM events", [], |r| r.get(0))?;
        Ok(seq.unwrap_or(0))
    }

    pub fn poll_events(
        &self,
        after_seq: i64,
        profile: Option<&str>,
        issue_key: Option<&str>,
        since_iso: Option<&str>,
        limit: usize,
    ) -> AppResult<Vec<JiraEvent>> {
        let capped = limit.clamp(1, 2000) as i64;
        let mut sql = String::from(
            "SELECT seq, dedupe_key, profile, issue_key, event_type, occurred_at, detected_at, actor_json, payload_json
             FROM events WHERE seq > ?1",
        );
        let mut bind_vals: Vec<rusqlite::types::Value> = vec![after_seq.into()];
        let mut idx = 2;
        if let Some(p) = profile {
            sql.push_str(&format!(" AND profile = ?{idx}"));
            bind_vals.push(p.to_string().into());
            idx += 1;
        }
        if let Some(k) = issue_key {
            sql.push_str(&format!(" AND issue_key = ?{idx}"));
            bind_vals.push(k.to_string().into());
            idx += 1;
        }
        if let Some(s) = since_iso {
            sql.push_str(&format!(" AND detected_at >= ?{idx}"));
            bind_vals.push(s.to_string().into());
            idx += 1;
        }
        sql.push_str(&format!(" ORDER BY seq ASC LIMIT ?{idx}"));
        bind_vals.push(capped.into());

        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt.query_map(rusqlite::params_from_iter(bind_vals), |r| {
            let actor_raw: Option<String> = r.get(7)?;
            let actor = actor_raw.and_then(|s| serde_json::from_str(&s).ok());
            let payload: Value =
                serde_json::from_str(&r.get::<_, String>(8)?).unwrap_or(json!({}));
            Ok(JiraEvent {
                seq: r.get(0)?,
                dedupe_key: r.get(1)?,
                profile: r.get(2)?,
                issue_key: r.get(3)?,
                event_type: r.get(4)?,
                occurred_at: r.get(5)?,
                detected_at: r.get(6)?,
                actor,
                payload,
            })
        })?;
        let mut out = Vec::new();
        for item in rows {
            out.push(item?);
        }
        Ok(out)
    }

    pub fn get_consumer_cursor(&self, consumer_id: &str) -> AppResult<i64> {
        let val: Option<i64> = self
            .conn
            .query_row(
                "SELECT last_seq FROM consumer_cursors WHERE consumer_id = ?1",
                params![consumer_id],
                |r| r.get(0),
            )
            .optional()?;
        Ok(val.unwrap_or(0))
    }

    pub fn set_consumer_cursor(&self, consumer_id: &str, seq: i64) -> AppResult<()> {
        let now = Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
        self.conn.execute(
            "INSERT INTO consumer_cursors (consumer_id, last_seq, updated_at) VALUES (?1, ?2, ?3)
             ON CONFLICT(consumer_id) DO UPDATE SET last_seq = MAX(last_seq, excluded.last_seq), updated_at = excluded.updated_at",
            params![consumer_id, seq, now],
        )?;
        Ok(())
    }

    pub fn get_profile_health(&self, profile: &str) -> AppResult<Option<ProfileHealthRow>> {
        let mut stmt = self.conn.prepare(
            "SELECT profile, timezone, watermark_utc, last_probe_at, last_sweep_at, health, health_detail, consecutive_errors, next_retry_at, updated_at
             FROM profile_state WHERE profile = ?1",
        )?;
        let row = stmt
            .query_row(params![profile], |r| {
                Ok(ProfileHealthRow {
                    profile: r.get(0)?,
                    timezone: r.get(1)?,
                    watermark_utc: r.get(2)?,
                    last_probe_at: r.get(3)?,
                    last_sweep_at: r.get(4)?,
                    health: r.get(5)?,
                    health_detail: r.get(6)?,
                    consecutive_errors: r.get::<_, i64>(7)? as u32,
                    next_retry_at: r.get(8)?,
                    updated_at: r.get(9)?,
                })
            })
            .optional()?;
        Ok(row)
    }

    pub fn list_profile_health(&self) -> AppResult<Vec<ProfileHealthRow>> {
        let mut stmt = self.conn.prepare(
            "SELECT profile, timezone, watermark_utc, last_probe_at, last_sweep_at, health, health_detail, consecutive_errors, next_retry_at, updated_at
             FROM profile_state ORDER BY profile ASC",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok(ProfileHealthRow {
                profile: r.get(0)?,
                timezone: r.get(1)?,
                watermark_utc: r.get(2)?,
                last_probe_at: r.get(3)?,
                last_sweep_at: r.get(4)?,
                health: r.get(5)?,
                health_detail: r.get(6)?,
                consecutive_errors: r.get::<_, i64>(7)? as u32,
                next_retry_at: r.get(8)?,
                updated_at: r.get(9)?,
            })
        })?;
        let mut out = Vec::new();
        for item in rows {
            out.push(item?);
        }
        Ok(out)
    }

    pub fn upsert_profile_health(&self, row: &ProfileHealthRow) -> AppResult<()> {
        self.conn.execute(
            "INSERT INTO profile_state (profile, timezone, watermark_utc, last_probe_at, last_sweep_at, health, health_detail, consecutive_errors, next_retry_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
             ON CONFLICT(profile) DO UPDATE SET
                timezone = excluded.timezone,
                watermark_utc = excluded.watermark_utc,
                last_probe_at = excluded.last_probe_at,
                last_sweep_at = excluded.last_sweep_at,
                health = excluded.health,
                health_detail = excluded.health_detail,
                consecutive_errors = excluded.consecutive_errors,
                next_retry_at = excluded.next_retry_at,
                updated_at = excluded.updated_at",
            params![
                row.profile,
                row.timezone,
                row.watermark_utc,
                row.last_probe_at,
                row.last_sweep_at,
                row.health,
                row.health_detail,
                row.consecutive_errors as i64,
                row.next_retry_at,
                row.updated_at,
            ],
        )?;
        Ok(())
    }

    pub fn prune_old_events(&self, max_rows: usize, max_age_days: i64) -> AppResult<usize> {
        let cutoff = (Utc::now() - Duration::days(max_age_days))
            .to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
        let n1 = self
            .conn
            .execute("DELETE FROM events WHERE detected_at < ?1", params![cutoff])?;
        let n2 = self.conn.execute(
            "DELETE FROM events WHERE seq NOT IN (SELECT seq FROM events ORDER BY seq DESC LIMIT ?1)",
            params![max_rows as i64],
        )?;
        Ok(n1 + n2)
    }

    pub fn stats(&self) -> AppResult<Value> {
        let events_count: i64 =
            self.conn
                .query_row("SELECT COUNT(*) FROM events", [], |r| r.get(0))?;
        let issues_count: i64 =
            self.conn
                .query_row("SELECT COUNT(*) FROM issue_state", [], |r| r.get(0))?;
        let subs_count: i64 =
            self.conn
                .query_row("SELECT COUNT(*) FROM subscriptions WHERE enabled = 1", [], |r| {
                    r.get(0)
                })?;
        let sinks_count: i64 =
            self.conn
                .query_row("SELECT COUNT(*) FROM sinks WHERE enabled = 1", [], |r| {
                    r.get(0)
                })?;
        let latest_seq = self.latest_seq()?;
        Ok(json!({
            "eventsCount": events_count,
            "trackedIssues": issues_count,
            "activeSubscriptions": subs_count,
            "activeSinks": sinks_count,
            "latestSeq": latest_seq,
        }))
    }
}

pub fn parse_jira_timestamp(raw: &str) -> Option<DateTime<Utc>> {
    // Jira Server 7.x returns timestamps like "2026-12-22T13:05:10.000+0700" (no colon in offset)
    if let Ok(dt) = DateTime::parse_from_rfc3339(raw) {
        return Some(dt.with_timezone(&Utc));
    }
    if let Ok(dt) = DateTime::parse_from_str(raw, "%Y-%m-%dT%H:%M:%S%.f%z") {
        return Some(dt.with_timezone(&Utc));
    }
    if let Ok(dt) = DateTime::parse_from_str(raw, "%Y-%m-%dT%H:%M:%S%z") {
        return Some(dt.with_timezone(&Utc));
    }
    None
}

pub fn normalize_utc_iso(raw: Option<&str>) -> Option<String> {
    raw.and_then(parse_jira_timestamp)
        .map(|dt| dt.to_rfc3339_opts(chrono::SecondsFormat::Millis, true))
}
