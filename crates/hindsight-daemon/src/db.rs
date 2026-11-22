//! Local SQLite storage: events, hash-chained batches and a tiny key/value table, plus
//! local-only tables that never leave this computer: where each project's repo lives,
//! keyed hashes of lines the agent wrote (to measure how much of it you kept), cached
//! per-day rollups and the day summaries your own AI wrote.
//!
//! One shared connection behind a mutex. Operations are sub-millisecond, so they are
//! called directly from async code (the daemon runs on a single-threaded runtime).
//! WAL mode + `busy_timeout` let `emit` processes write while the daemon is running.

use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use anyhow::{Context, Result};
use chrono::{DateTime, TimeZone, Utc};
use hindsight_core::api::ChainHead;
use hindsight_core::chain::{self, Batch, Hash, GENESIS};
use hindsight_core::privacy::Hasher;
use hindsight_core::Event;
use rusqlite::{params, Connection, OptionalExtension};

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS events (
    id        TEXT PRIMARY KEY,
    ts        INTEGER NOT NULL,
    kind      TEXT NOT NULL,
    project   TEXT,
    json      TEXT NOT NULL,
    batch_seq INTEGER
);
CREATE INDEX IF NOT EXISTS events_ts ON events(ts);
CREATE INDEX IF NOT EXISTS events_pending ON events(batch_seq) WHERE batch_seq IS NULL;

CREATE TABLE IF NOT EXISTS batches (
    seq         INTEGER PRIMARY KEY,
    prev_hash   BLOB NOT NULL,
    hash        BLOB NOT NULL,
    event_count INTEGER NOT NULL,
    first_ts    INTEGER NOT NULL,
    last_ts     INTEGER NOT NULL,
    created_at  INTEGER NOT NULL,
    synced_at   INTEGER
);

CREATE TABLE IF NOT EXISTS kv (
    key   TEXT PRIMARY KEY,
    value TEXT NOT NULL
);

-- Local only. The repo root of each project, to run git and measure kept AI code.
CREATE TABLE IF NOT EXISTS repos (
    project   TEXT PRIMARY KEY,
    root      TEXT NOT NULL,
    seen_ts   INTEGER NOT NULL
);

-- Local only. Keyed hashes of lines the agent added. `kept` is set once the line is a week
-- old: 1 if it is still somewhere in the repo, 0 if not.
CREATE TABLE IF NOT EXISTS ai_lines (
    project   TEXT NOT NULL,
    line_hash TEXT NOT NULL,
    added_ts  INTEGER NOT NULL,
    kept      INTEGER,
    PRIMARY KEY (project, line_hash)
);
CREATE INDEX IF NOT EXISTS ai_lines_unchecked ON ai_lines(added_ts) WHERE kept IS NULL;

-- Local only. Rollups of finished days, so history isn't recomputed on every request.
CREATE TABLE IF NOT EXISTS day_cache (
    date      TEXT PRIMARY KEY,
    version   INTEGER NOT NULL,
    json      TEXT NOT NULL
);

-- Local only. One-paragraph day summaries written by your own Claude.
CREATE TABLE IF NOT EXISTS day_summaries (
    date       TEXT PRIMARY KEY,
    text       TEXT NOT NULL,
    created_at INTEGER NOT NULL
);
";

/// Checked agent-written lines: (project, hour they were written, lines, lines kept).
pub type KeptRow = (String, DateTime<Utc>, u64, u64);

#[derive(Clone)]
pub struct Db {
    conn: Arc<Mutex<Connection>>,
}

fn ms_to_dt(ms: i64) -> DateTime<Utc> {
    Utc.timestamp_millis_opt(ms).single().unwrap_or_default()
}

impl Db {
    pub fn open(path: &Path) -> Result<Self> {
        let conn = Connection::open(path)
            .with_context(|| format!("opening database {}", path.display()))?;
        conn.busy_timeout(Duration::from_secs(5))?;
        conn.pragma_update_and_check(None, "journal_mode", "WAL", |r| r.get::<_, String>(0))?;
        conn.pragma_update(None, "synchronous", "NORMAL")?;
        // Keep the page cache small: the daemon targets < 20 MB idle RSS.
        conn.pragma_update(None, "cache_size", -1024)?;
        Self::init(conn)
    }

    #[cfg(test)]
    pub fn open_in_memory() -> Result<Self> {
        Self::init(Connection::open_in_memory()?)
    }

    fn init(conn: Connection) -> Result<Self> {
        conn.execute_batch(SCHEMA)?;
        // A pre-release build stored OpenCode's events as `"source":"opencode"`, which no
        // build reads, so sealing failed on every sync. Pending events aren't hashed yet,
        // so they can be rewritten to the `Other` form OpenCode uses now.
        conn.execute(
            r#"UPDATE events SET json = replace(json, '"source":"opencode"', '"source":{"other":"opencode"}')
               WHERE batch_seq IS NULL AND json LIKE '%"source":"opencode"%'"#,
            [],
        )?;
        Ok(Db {
            conn: Arc::new(Mutex::new(conn)),
        })
    }

    fn conn(&self) -> MutexGuard<'_, Connection> {
        self.conn.lock().unwrap_or_else(|e| e.into_inner())
    }

    // ---- key/value ------------------------------------------------------------

    pub fn kv_get(&self, key: &str) -> Result<Option<String>> {
        Ok(self
            .conn()
            .query_row("SELECT value FROM kv WHERE key = ?1", [key], |r| r.get(0))
            .optional()?)
    }

    pub fn kv_set(&self, key: &str, value: &str) -> Result<()> {
        self.conn().execute(
            "INSERT INTO kv(key, value) VALUES(?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![key, value],
        )?;
        Ok(())
    }

    pub fn kv_get_ms(&self, key: &str) -> Result<Option<DateTime<Utc>>> {
        Ok(self
            .kv_get(key)?
            .and_then(|v| v.parse::<i64>().ok())
            .map(ms_to_dt))
    }

    pub fn kv_set_ms(&self, key: &str, ts: DateTime<Utc>) -> Result<()> {
        self.kv_set(key, &ts.timestamp_millis().to_string())
    }

    /// Per-device keyed hasher, with its random key created on first use.
    pub fn hasher(&self) -> Result<Hasher> {
        if let Some(h) = self.kv_get("hash_key")? {
            if let Ok(bytes) = hex::decode(h) {
                if let Ok(key) = <[u8; 32]>::try_from(bytes) {
                    return Ok(Hasher::new(key));
                }
            }
        }
        let mut key = [0u8; 32];
        rand::fill(&mut key);
        self.kv_set("hash_key", &hex::encode(key))?;
        Ok(Hasher::new(key))
    }

    // ---- events ---------------------------------------------------------------

    pub fn insert_event(&self, e: &Event) -> Result<()> {
        let json = serde_json::to_string(e)?;
        let kind = serde_json::to_value(e.kind)?;
        self.conn().execute(
            "INSERT OR IGNORE INTO events(id, ts, kind, project, json) VALUES(?1, ?2, ?3, ?4, ?5)",
            params![
                e.id.to_string(),
                e.ts.timestamp_millis(),
                kind.as_str().unwrap_or_default(),
                e.project,
                json
            ],
        )?;
        Ok(())
    }

    pub fn events_since(&self, since: DateTime<Utc>) -> Result<Vec<Event>> {
        let conn = self.conn();
        let mut stmt = conn.prepare("SELECT json FROM events WHERE ts >= ?1 ORDER BY ts, id")?;
        let rows = stmt.query_map([since.timestamp_millis()], |r| r.get::<_, String>(0))?;
        let mut out = Vec::new();
        for row in rows {
            // Skip rows written by a future schema we cannot read rather than failing.
            if let Ok(ev) = serde_json::from_str::<Event>(&row?) {
                out.push(ev);
            }
        }
        Ok(out)
    }

    /// Events with `start <= ts < end`, oldest first.
    pub fn events_between(&self, start: DateTime<Utc>, end: DateTime<Utc>) -> Result<Vec<Event>> {
        let conn = self.conn();
        let mut stmt =
            conn.prepare("SELECT json FROM events WHERE ts >= ?1 AND ts < ?2 ORDER BY ts, id")?;
        let rows = stmt.query_map(
            params![start.timestamp_millis(), end.timestamp_millis()],
            |r| r.get::<_, String>(0),
        )?;
        let mut out = Vec::new();
        for row in rows {
            if let Ok(ev) = serde_json::from_str::<Event>(&row?) {
                out.push(ev);
            }
        }
        Ok(out)
    }

    /// Time of the oldest stored event.
    pub fn first_event_ts(&self) -> Result<Option<DateTime<Utc>>> {
        let ms: Option<i64> = self
            .conn()
            .query_row("SELECT MIN(ts) FROM events", [], |r| r.get(0))?;
        Ok(ms.map(ms_to_dt))
    }

    /// Time of the newest event with one of the given kinds and (optionally) source,
    /// e.g. to tell whether the editor plugin is still sending anything.
    pub fn last_event_ts(
        &self,
        kinds: &[&str],
        source: Option<&str>,
    ) -> Result<Option<DateTime<Utc>>> {
        let conn = self.conn();
        let mut best: Option<i64> = None;
        for kind in kinds {
            let ms: Option<i64> = match source {
                // The source is matched in the stored JSON; it is a fixed lowercase word,
                // either a plain value or the name inside `{"other": ...}`.
                Some(src) => conn.query_row(
                    "SELECT MAX(ts) FROM events WHERE kind = ?1 AND (json LIKE ?2 OR json LIKE ?3)",
                    params![
                        kind,
                        format!("%\"source\":\"{src}\"%"),
                        format!("%\"source\":{{\"other\":\"{src}\"}}%")
                    ],
                    |r| r.get(0),
                )?,
                None => {
                    conn.query_row("SELECT MAX(ts) FROM events WHERE kind = ?1", [kind], |r| {
                        r.get(0)
                    })?
                }
            };
            best = best.max(ms);
        }
        Ok(best.map(ms_to_dt))
    }

    // ---- local-only tables --------------------------------------------------------

    pub fn upsert_repo(&self, project: &str, root: &str) -> Result<()> {
        self.conn().execute(
            "INSERT INTO repos(project, root, seen_ts) VALUES(?1, ?2, ?3)
             ON CONFLICT(project) DO UPDATE SET root = excluded.root, seen_ts = excluded.seen_ts",
            params![project, root, Utc::now().timestamp_millis()],
        )?;
        Ok(())
    }

    pub fn repo_root(&self, project: &str) -> Result<Option<String>> {
        Ok(self
            .conn()
            .query_row(
                "SELECT root FROM repos WHERE project = ?1",
                [project],
                |r| r.get(0),
            )
            .optional()?)
    }

    /// Every known (project, repo root), most recently seen first.
    pub fn repos(&self) -> Result<Vec<(String, String)>> {
        let conn = self.conn();
        let mut stmt = conn.prepare("SELECT project, root FROM repos ORDER BY seen_ts DESC")?;
        let rows = stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<std::result::Result<_, _>>()?;
        Ok(rows)
    }

    /// Remember lines the agent added. A line it adds again keeps its first date.
    pub fn insert_ai_lines(
        &self,
        project: &str,
        hashes: &[String],
        at: DateTime<Utc>,
    ) -> Result<()> {
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        {
            let mut stmt = tx.prepare(
                "INSERT OR IGNORE INTO ai_lines(project, line_hash, added_ts) VALUES(?1, ?2, ?3)",
            )?;
            for h in hashes {
                stmt.execute(params![project, h, at.timestamp_millis()])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// When the first event of Claude Code session `session_hash` was recorded, looking back
    /// no further than `after`.
    pub fn first_session_event(
        &self,
        session_hash: &str,
        after: DateTime<Utc>,
    ) -> Result<Option<DateTime<Utc>>> {
        let ms: Option<i64> = self.conn().query_row(
            "SELECT min(ts) FROM events
             WHERE ts >= ?1 AND json_extract(json, '$.meta.session_hash') = ?2",
            params![after.timestamp_millis(), session_hash],
            |r| r.get(0),
        )?;
        Ok(ms.and_then(DateTime::from_timestamp_millis))
    }

    /// Which of `hashes` are lines the agent added to `project`.
    pub fn agent_written(
        &self,
        project: &str,
        hashes: &[String],
    ) -> Result<std::collections::HashSet<String>> {
        let conn = self.conn();
        let mut stmt =
            conn.prepare("SELECT 1 FROM ai_lines WHERE project = ?1 AND line_hash = ?2")?;
        let mut out = std::collections::HashSet::new();
        for h in hashes {
            if !out.contains(h) && stmt.exists(params![project, h])? {
                out.insert(h.clone());
            }
        }
        Ok(out)
    }

    /// Projects that have AI lines added before `before` and not yet checked.
    pub fn projects_with_unchecked_lines(&self, before: DateTime<Utc>) -> Result<Vec<String>> {
        let conn = self.conn();
        let mut stmt = conn.prepare(
            "SELECT DISTINCT project FROM ai_lines WHERE kept IS NULL AND added_ts < ?1",
        )?;
        let rows = stmt
            .query_map([before.timestamp_millis()], |r| r.get(0))?
            .collect::<std::result::Result<_, _>>()?;
        Ok(rows)
    }

    /// Unchecked line hashes of `project` added before `before`.
    pub fn unchecked_lines(&self, project: &str, before: DateTime<Utc>) -> Result<Vec<String>> {
        let conn = self.conn();
        let mut stmt = conn.prepare(
            "SELECT line_hash FROM ai_lines WHERE project = ?1 AND kept IS NULL AND added_ts < ?2",
        )?;
        let rows = stmt
            .query_map(params![project, before.timestamp_millis()], |r| r.get(0))?
            .collect::<std::result::Result<_, _>>()?;
        Ok(rows)
    }

    pub fn set_kept(&self, project: &str, results: &[(String, bool)]) -> Result<()> {
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        {
            let mut stmt =
                tx.prepare("UPDATE ai_lines SET kept = ?3 WHERE project = ?1 AND line_hash = ?2")?;
            for (h, kept) in results {
                stmt.execute(params![project, h, i64::from(*kept)])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// Checked AI lines per project and the hour they were written:
    /// (project, hour start, lines, lines kept).
    pub fn kept_by_hour(&self) -> Result<Vec<KeptRow>> {
        let conn = self.conn();
        let mut stmt = conn.prepare(
            "SELECT project, added_ts / 3600000, COUNT(*), SUM(kept)
             FROM ai_lines WHERE kept IS NOT NULL GROUP BY 1, 2",
        )?;
        let rows = stmt
            .query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    ms_to_dt(r.get::<_, i64>(1)? * 3_600_000),
                    r.get::<_, i64>(2)?.max(0) as u64,
                    r.get::<_, i64>(3)?.max(0) as u64,
                ))
            })?
            .collect::<std::result::Result<_, _>>()?;
        Ok(rows)
    }

    pub fn day_cache_get(&self, date: &str, version: i64) -> Result<Option<String>> {
        Ok(self
            .conn()
            .query_row(
                "SELECT json FROM day_cache WHERE date = ?1 AND version = ?2",
                params![date, version],
                |r| r.get(0),
            )
            .optional()?)
    }

    pub fn day_cache_set(&self, date: &str, version: i64, json: &str) -> Result<()> {
        self.conn().execute(
            "INSERT INTO day_cache(date, version, json) VALUES(?1, ?2, ?3)
             ON CONFLICT(date) DO UPDATE SET version = excluded.version, json = excluded.json",
            params![date, version, json],
        )?;
        Ok(())
    }

    /// Every stored day summary as (date, text).
    pub fn summaries(&self) -> Result<Vec<(String, String)>> {
        let conn = self.conn();
        let mut stmt = conn.prepare("SELECT date, text FROM day_summaries")?;
        let rows = stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<std::result::Result<_, _>>()?;
        Ok(rows)
    }

    pub fn set_summary(&self, date: &str, text: &str) -> Result<()> {
        self.conn().execute(
            "INSERT INTO day_summaries(date, text, created_at) VALUES(?1, ?2, ?3)
             ON CONFLICT(date) DO UPDATE SET text = excluded.text, created_at = excluded.created_at",
            params![date, text, Utc::now().timestamp_millis()],
        )?;
        Ok(())
    }

    /// Project of the most recent event that has one, if it happened at or after `since`.
    /// Used to attribute check-ins, notes and presence to what the user was just working on.
    /// Presence events are skipped, otherwise they would keep an old project alive forever.
    pub fn recent_project(&self, since: DateTime<Utc>) -> Result<Option<String>> {
        Ok(self
            .conn()
            .query_row(
                "SELECT project FROM events
                 WHERE project IS NOT NULL AND kind NOT IN ('user_active', 'focus_lost') AND ts >= ?1
                 ORDER BY ts DESC LIMIT 1",
                [since.timestamp_millis()],
                |r| r.get(0),
            )
            .optional()?)
    }

    pub fn event_count(&self) -> Result<u64> {
        Ok(self
            .conn()
            .query_row("SELECT COUNT(*) FROM events", [], |r| r.get::<_, i64>(0))?
            as u64)
    }

    pub fn pending_count(&self) -> Result<u64> {
        Ok(self.conn().query_row(
            "SELECT COUNT(*) FROM events WHERE batch_seq IS NULL",
            [],
            |r| r.get::<_, i64>(0),
        )? as u64)
    }

    // ---- hash chain -------------------------------------------------------------

    /// Seal all pending events into a new batch linked to the previous one.
    /// Returns the new batch sequence number, or `None` if nothing was pending.
    pub fn seal_pending(&self) -> Result<Option<u64>> {
        let mut conn = self.conn();
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;

        let events: Vec<Event> = {
            let mut stmt =
                tx.prepare("SELECT json FROM events WHERE batch_seq IS NULL ORDER BY ts, id")?;
            let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
            let mut v = Vec::new();
            for row in rows {
                v.push(serde_json::from_str::<Event>(&row?)?);
            }
            v
        };
        if events.is_empty() {
            return Ok(None);
        }

        let last: Option<(i64, Vec<u8>)> = tx
            .query_row(
                "SELECT seq, hash FROM batches ORDER BY seq DESC LIMIT 1",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        let (seq, prev): (u64, Hash) = match last {
            Some((seq, hash)) => (
                seq as u64 + 1,
                Hash::try_from(hash).map_err(|_| anyhow::anyhow!("corrupt batch hash"))?,
            ),
            None => (1, GENESIS),
        };

        let hash = chain::batch_hash(&prev, &events);
        let first_ts = events
            .first()
            .map(|e| e.ts.timestamp_millis())
            .unwrap_or_default();
        let last_ts = events
            .last()
            .map(|e| e.ts.timestamp_millis())
            .unwrap_or_default();
        tx.execute(
            "INSERT INTO batches(seq, prev_hash, hash, event_count, first_ts, last_ts, created_at)
             VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                seq as i64,
                prev.to_vec(),
                hash.to_vec(),
                events.len() as i64,
                first_ts,
                last_ts,
                Utc::now().timestamp_millis()
            ],
        )?;
        tx.execute(
            "UPDATE events SET batch_seq = ?1 WHERE batch_seq IS NULL",
            [seq as i64],
        )?;
        tx.commit()?;
        Ok(Some(seq))
    }

    pub fn chain_head(&self) -> Result<Option<ChainHead>> {
        let conn = self.conn();
        let head: Option<(i64, Vec<u8>, i64)> = conn
            .query_row(
                "SELECT seq, hash, last_ts FROM batches ORDER BY seq DESC LIMIT 1",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?;
        let Some((seq, hash, last_ts)) = head else {
            return Ok(None);
        };
        let event_count: i64 = conn.query_row(
            "SELECT COALESCE(SUM(event_count), 0) FROM batches",
            [],
            |r| r.get(0),
        )?;
        let hash: Hash = hash
            .try_into()
            .map_err(|_| anyhow::anyhow!("corrupt batch hash"))?;
        Ok(Some(ChainHead {
            seq: seq as u64,
            hash: chain::to_hex(&hash),
            event_count: event_count as u64,
            last_event_ts: Some(ms_to_dt(last_ts)),
        }))
    }

    /// Hash of batch `seq`, if it exists.
    pub fn batch_hash(&self, seq: u64) -> Result<Option<Hash>> {
        let hash: Option<Vec<u8>> = self
            .conn()
            .query_row(
                "SELECT hash FROM batches WHERE seq = ?1",
                [seq as i64],
                |r| r.get(0),
            )
            .optional()?;
        hash.map(|h| Hash::try_from(h).map_err(|_| anyhow::anyhow!("corrupt batch hash")))
            .transpose()
    }

    /// The batches after `seq`, oldest first, with their events: as many as fit in
    /// `max_events` (always at least one, however large) and at most `max_batches`.
    pub fn batches_after(
        &self,
        seq: u64,
        max_events: usize,
        max_batches: usize,
    ) -> Result<Vec<Batch>> {
        let conn = self.conn();
        let heads: Vec<(i64, Vec<u8>, Vec<u8>, i64)> = conn
            .prepare(
                "SELECT seq, prev_hash, hash, event_count FROM batches
                 WHERE seq > ?1 ORDER BY seq LIMIT ?2",
            )?
            .query_map(params![seq as i64, max_batches as i64], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
            })?
            .collect::<std::result::Result<_, _>>()?;

        let mut out = Vec::new();
        let mut events_so_far = 0usize;
        for (seq, prev, hash, count) in heads {
            let count = count.max(0) as usize;
            if !out.is_empty() && events_so_far + count > max_events {
                break;
            }
            events_so_far += count;
            out.push(Batch {
                seq: seq as u64,
                prev_hash: prev
                    .try_into()
                    .map_err(|_| anyhow::anyhow!("corrupt hash"))?,
                hash: hash
                    .try_into()
                    .map_err(|_| anyhow::anyhow!("corrupt hash"))?,
                events: batch_events(&conn, seq)?,
            });
        }
        Ok(out)
    }

    pub fn mark_synced(&self, up_to_seq: u64) -> Result<()> {
        self.conn().execute(
            "UPDATE batches SET synced_at = ?1 WHERE seq <= ?2 AND synced_at IS NULL",
            params![Utc::now().timestamp_millis(), up_to_seq as i64],
        )?;
        Ok(())
    }

    /// Re-read every batch from disk and verify the whole chain.
    pub fn verify_chain(&self) -> Result<std::result::Result<u64, chain::ChainError>> {
        let conn = self.conn();
        let mut batches_stmt =
            conn.prepare("SELECT seq, prev_hash, hash FROM batches ORDER BY seq")?;
        let heads: Vec<(i64, Vec<u8>, Vec<u8>)> = batches_stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
            .collect::<std::result::Result<_, _>>()?;

        let mut batches = Vec::with_capacity(heads.len());
        for (seq, prev, hash) in heads {
            let events = batch_events(&conn, seq)?;
            batches.push(Batch {
                seq: seq as u64,
                prev_hash: prev
                    .try_into()
                    .map_err(|_| anyhow::anyhow!("corrupt hash"))?,
                hash: hash
                    .try_into()
                    .map_err(|_| anyhow::anyhow!("corrupt hash"))?,
                events,
            });
        }
        Ok(chain::verify_chain(&batches).map(|()| batches.len() as u64))
    }

    pub fn last_sync_at(&self) -> Result<Option<DateTime<Utc>>> {
        self.kv_get_ms("last_sync_at")
    }
}

/// The events of batch `seq`, in the order they were hashed.
fn batch_events(conn: &Connection, seq: i64) -> Result<Vec<Event>> {
    let mut stmt = conn.prepare("SELECT json FROM events WHERE batch_seq = ?1 ORDER BY ts, id")?;
    let events = stmt
        .query_map([seq], |r| r.get::<_, String>(0))?
        .map(|row| Ok(serde_json::from_str::<Event>(&row?)?))
        .collect::<Result<Vec<_>>>()?;
    Ok(events)
}

#[cfg(test)]
mod tests {
    use super::*;
    use hindsight_core::{EventKind, Source};

    fn ev(secs: i64, kind: EventKind) -> Event {
        Event::new(
            Utc.timestamp_opt(secs, 0).unwrap(),
            Source::ClaudeCode,
            kind,
        )
    }

    #[test]
    fn kv_roundtrip() {
        let db = Db::open_in_memory().unwrap();
        assert_eq!(db.kv_get("a").unwrap(), None);
        db.kv_set("a", "1").unwrap();
        db.kv_set("a", "2").unwrap();
        assert_eq!(db.kv_get("a").unwrap().as_deref(), Some("2"));
    }

    #[test]
    fn hasher_key_is_stable() {
        let db = Db::open_in_memory().unwrap();
        let a = db.hasher().unwrap().hash("x");
        let b = db.hasher().unwrap().hash("x");
        assert_eq!(a, b);
    }

    #[test]
    fn insert_is_idempotent_and_queryable() {
        let db = Db::open_in_memory().unwrap();
        let e = ev(100, EventKind::PromptSubmitted);
        db.insert_event(&e).unwrap();
        db.insert_event(&e).unwrap();
        assert_eq!(db.event_count().unwrap(), 1);
        assert_eq!(
            db.events_since(Utc.timestamp_opt(50, 0).unwrap())
                .unwrap()
                .len(),
            1
        );
        assert_eq!(
            db.events_since(Utc.timestamp_opt(150, 0).unwrap())
                .unwrap()
                .len(),
            0
        );
    }

    #[test]
    fn sealing_builds_a_verifiable_chain() {
        let db = Db::open_in_memory().unwrap();
        assert_eq!(db.seal_pending().unwrap(), None);
        assert!(db.chain_head().unwrap().is_none());

        db.insert_event(&ev(1, EventKind::PromptSubmitted)).unwrap();
        db.insert_event(&ev(2, EventKind::ToolUsed)).unwrap();
        assert_eq!(db.seal_pending().unwrap(), Some(1));
        assert_eq!(db.pending_count().unwrap(), 0);

        db.insert_event(&ev(3, EventKind::AgentRunFinished))
            .unwrap();
        assert_eq!(db.seal_pending().unwrap(), Some(2));

        let head = db.chain_head().unwrap().unwrap();
        assert_eq!(head.seq, 2);
        assert_eq!(head.event_count, 3);
        assert_eq!(head.hash.len(), 64);
        assert_eq!(db.verify_chain().unwrap(), Ok(2));
    }

    #[test]
    fn pending_events_from_the_pre_release_opencode_source_still_seal() {
        let path = std::env::temp_dir().join(format!("hindsight-db-{}.db", uuid::Uuid::now_v7()));
        let db = Db::open(&path).unwrap();
        let mut e = ev(1, EventKind::Commit);
        e.source = Source::opencode();
        db.insert_event(&e).unwrap();
        db.conn()
            .execute(
                r#"UPDATE events SET json = replace(json, '{"other":"opencode"}', '"opencode"')"#,
                [],
            )
            .unwrap();
        assert!(db.seal_pending().is_err(), "the old form can't be read");
        drop(db);

        let db = Db::open(&path).unwrap();
        assert_eq!(db.seal_pending().unwrap(), Some(1));
        assert_eq!(db.verify_chain().unwrap(), Ok(1));
        let stored = db.events_since(Utc.timestamp_opt(0, 0).unwrap()).unwrap();
        assert_eq!(stored[0].source, Source::opencode());
        assert!(!stored[0].is_human_signal(), "still the agent's commit");
        drop(db);
        for suffix in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
        }
    }

    #[test]
    fn tampering_with_a_stored_event_breaks_verification() {
        let db = Db::open_in_memory().unwrap();
        db.insert_event(&ev(1, EventKind::PromptSubmitted)).unwrap();
        db.seal_pending().unwrap();
        db.conn()
            .execute(
                "UPDATE events SET json = replace(json, 'prompt_submitted', 'commit')",
                [],
            )
            .unwrap();
        assert!(db.verify_chain().unwrap().is_err());
    }

    #[test]
    fn batches_after_returns_verifiable_chunks() {
        let db = Db::open_in_memory().unwrap();
        for (i, n) in [2, 3, 1].into_iter().enumerate() {
            for k in 0..n {
                db.insert_event(&ev((i * 10 + k) as i64, EventKind::UserActive))
                    .unwrap();
            }
            db.seal_pending().unwrap();
        }
        // All three batches (6 events) fit.
        let all = db.batches_after(0, 100, 100).unwrap();
        assert_eq!(all.iter().map(|b| b.seq).collect::<Vec<_>>(), [1, 2, 3]);
        assert_eq!(chain::verify_chain(&all), Ok(()));
        assert_eq!(db.batch_hash(2).unwrap(), Some(all[1].hash));
        assert_eq!(db.batch_hash(9).unwrap(), None);

        // An event budget of 4 fits batch 1 (2) but not batch 2 (3 more).
        let chunk = db.batches_after(0, 4, 100).unwrap();
        assert_eq!(chunk.iter().map(|b| b.seq).collect::<Vec<_>>(), [1]);
        // A batch larger than the budget still goes out on its own.
        let big = db.batches_after(1, 1, 100).unwrap();
        assert_eq!(
            big.iter()
                .map(|b| (b.seq, b.events.len()))
                .collect::<Vec<_>>(),
            [(2, 3)]
        );
        // The batch limit applies too, and nothing comes after the head.
        assert_eq!(db.batches_after(0, 100, 2).unwrap().len(), 2);
        assert!(db.batches_after(3, 100, 100).unwrap().is_empty());
    }

    #[test]
    fn ai_lines_are_checked_once() {
        let db = Db::open_in_memory().unwrap();
        let t = |s| Utc.timestamp_opt(s, 0).unwrap();
        db.insert_ai_lines("p", &["a".into(), "b".into()], t(100))
            .unwrap();
        db.insert_ai_lines("p", &["a".into()], t(5000)).unwrap(); // keeps its first date
        assert_eq!(db.projects_with_unchecked_lines(t(200)).unwrap(), ["p"]);
        let mut lines = db.unchecked_lines("p", t(200)).unwrap();
        lines.sort();
        assert_eq!(lines, ["a", "b"]);
        db.set_kept("p", &[("a".into(), true), ("b".into(), false)])
            .unwrap();
        assert!(db.unchecked_lines("p", t(200)).unwrap().is_empty());
        let by_hour = db.kept_by_hour().unwrap();
        assert_eq!(by_hour.len(), 1);
        assert_eq!((by_hour[0].2, by_hour[0].3), (2, 1));
    }

    #[test]
    fn last_event_ts_filters_by_kind_and_source() {
        let db = Db::open_in_memory().unwrap();
        db.insert_event(&ev(10, EventKind::PromptSubmitted))
            .unwrap();
        let mut e = ev(20, EventKind::EditorActivity);
        e.source = Source::Editor;
        db.insert_event(&e).unwrap();
        let ts = |s| Some(Utc.timestamp_opt(s, 0).unwrap());
        assert_eq!(
            db.last_event_ts(&["editor_activity"], Some("editor"))
                .unwrap(),
            ts(20)
        );
        assert_eq!(
            db.last_event_ts(&["editor_activity"], Some("browser"))
                .unwrap(),
            None
        );
        let mut oc = ev(30, EventKind::ToolUsed);
        oc.source = Source::opencode();
        db.insert_event(&oc).unwrap();
        assert_eq!(
            db.last_event_ts(&["tool_used"], Some("opencode")).unwrap(),
            ts(30)
        );
        assert_eq!(
            db.last_event_ts(&["tool_used"], Some("claude_code"))
                .unwrap(),
            None
        );
        assert_eq!(
            db.last_event_ts(&["prompt_submitted", "editor_activity"], None)
                .unwrap(),
            ts(20)
        );
    }

    #[test]
    fn mark_synced_sets_timestamp() {
        let db = Db::open_in_memory().unwrap();
        db.insert_event(&ev(1, EventKind::Commit)).unwrap();
        let seq = db.seal_pending().unwrap().unwrap();
        db.mark_synced(seq).unwrap();
        let n: i64 = db
            .conn()
            .query_row(
                "SELECT COUNT(*) FROM batches WHERE synced_at IS NOT NULL",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(n, 1);
    }
}
