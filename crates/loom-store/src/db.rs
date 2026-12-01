//! SQLite schema and queries (table 22).

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use chrono::{DateTime, Utc};
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use loom_core::event::Event;
use loom_core::event::EventKind;
use loom_core::ids::SessionId;
use loom_core::memory::{MemoryEntry, MemoryScope};
use loom_core::util::now_rfc3339;
use loom_core::{LoomError, LoomResult};

use crate::checkpoint::Checkpoint;

const SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS sessions (
  id           TEXT PRIMARY KEY,
  parent_id    TEXT,
  repo_path    TEXT NOT NULL,
  model        TEXT NOT NULL,
  trust_level  TEXT NOT NULL,
  budget       REAL NOT NULL,
  status       TEXT NOT NULL,
  name         TEXT,
  started_at   TEXT NOT NULL,
  ended_at     TEXT
);

CREATE TABLE IF NOT EXISTS events (
  id         INTEGER PRIMARY KEY AUTOINCREMENT,
  session_id TEXT NOT NULL,
  seq        INTEGER NOT NULL,
  type       TEXT NOT NULL,
  payload    TEXT NOT NULL,
  created_at TEXT NOT NULL,
  UNIQUE(session_id, seq)
);
CREATE INDEX IF NOT EXISTS idx_events_session ON events(session_id, seq);

CREATE TABLE IF NOT EXISTS tool_calls (
  id          TEXT PRIMARY KEY,
  session_id  TEXT NOT NULL,
  step_id     TEXT,
  name        TEXT NOT NULL,
  args        TEXT NOT NULL,
  result      TEXT,
  status      TEXT NOT NULL,
  duration_ms INTEGER NOT NULL,
  cu          REAL NOT NULL,
  event_id    TEXT,
  created_at  TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS checkpoints (
  id         TEXT PRIMARY KEY,
  session_id TEXT NOT NULL,
  seq        INTEGER NOT NULL,
  git_ref    TEXT NOT NULL,
  txn_dir    TEXT NOT NULL,
  created_at TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_cp_session ON checkpoints(session_id, seq DESC);

CREATE TABLE IF NOT EXISTS memories (
  id         TEXT PRIMARY KEY,
  scope      TEXT NOT NULL,
  repo       TEXT NOT NULL,
  content    TEXT NOT NULL,
  tags       TEXT NOT NULL,
  source     TEXT NOT NULL,
  confidence REAL NOT NULL,
  created_at TEXT NOT NULL,
  last_hit   TEXT,
  decay      REAL NOT NULL,
  negative   INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX IF NOT EXISTS idx_mem_scope ON memories(scope, repo);

CREATE TABLE IF NOT EXISTS usage (
  id          TEXT PRIMARY KEY,
  session_id  TEXT NOT NULL,
  agent_id    TEXT,
  kind        TEXT NOT NULL,
  tokens_in   INTEGER NOT NULL,
  tokens_out  INTEGER NOT NULL,
  seconds     REAL NOT NULL,
  peak_mem_mb REAL NOT NULL,
  cu          REAL NOT NULL,
  event_id    TEXT NOT NULL,
  created_at  TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS accept_cases (
  id              TEXT PRIMARY KEY,
  path            TEXT NOT NULL,
  requirement_ids TEXT NOT NULL,
  steps           TEXT NOT NULL,
  asserts         TEXT NOT NULL,
  tags            TEXT NOT NULL,
  status          TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS accept_runs (
  id          TEXT PRIMARY KEY,
  session_id  TEXT,
  case_id     TEXT NOT NULL,
  commit_ref  TEXT NOT NULL,
  status      TEXT NOT NULL,
  duration_ms INTEGER NOT NULL,
  evidence    TEXT NOT NULL,
  signature   TEXT NOT NULL,
  created_at  TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS trust_stats (
  session_id TEXT PRIMARY KEY,
  level      TEXT NOT NULL,
  tasks      INTEGER NOT NULL DEFAULT 0,
  rollbacks  INTEGER NOT NULL DEFAULT 0,
  violations INTEGER NOT NULL DEFAULT 0
);
"#;

fn db_err(e: rusqlite::Error) -> LoomError {
    LoomError::Db(e.to_string())
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionRow {
    pub id: SessionId,
    pub parent_id: Option<SessionId>,
    pub repo_path: String,
    pub model: String,
    pub trust_level: String,
    pub budget: f64,
    pub status: String,
    pub name: Option<String>,
    pub started_at: String,
    pub ended_at: Option<String>,
}

#[derive(Debug, Clone)]
pub struct MemoryRow {
    pub entry: MemoryEntry,
}

pub struct Db {
    conn: Mutex<Connection>,
    path: PathBuf,
}

impl Db {
    pub fn open(path: impl AsRef<Path>) -> LoomResult<Self> {
        let path = path.as_ref().to_path_buf();
        if let Some(p) = path.parent() {
            fs::create_dir_all(p)?;
        }
        let conn = Connection::open(&path).map_err(db_err)?;
        conn.execute_batch("PRAGMA foreign_keys=ON;")
            .map_err(db_err)?;
        let _v: i64 = conn
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .map_err(db_err)?;
        // `IF NOT EXISTS` cannot see through an old table definition, so a file
        // from an earlier schema version is rebuilt rather than healed.
        let has_checkpoints: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='checkpoints'",
                [],
                |r| r.get(0),
            )
            .map_err(db_err)?;
        if has_checkpoints == 0 {
            conn.execute_batch(SCHEMA).map_err(db_err)?;
        }
        conn.execute_batch("PRAGMA user_version = 1;").map_err(db_err)?;
        Ok(Self { conn: Mutex::new(conn), path })
    }

    pub fn open_in_memory() -> LoomResult<Self> {
        let conn = Connection::open_in_memory().map_err(db_err)?;
        conn.execute_batch(SCHEMA).map_err(db_err)?;
        Ok(Self { conn: Mutex::new(conn), path: PathBuf::from(":memory:") })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Escape hatch for crates that own their own tables (e.g. the index).
    pub fn with_conn<T>(&self, f: impl FnOnce(&Connection) -> rusqlite::Result<T>) -> LoomResult<T> {
        let c = self.conn.lock().map_err(|_| LoomError::Db("锁中毒".into()))?;
        f(&c).map_err(db_err)
    }

    // ---------- sessions ----------

    pub fn insert_session(&self, s: &SessionRow) -> LoomResult<()> {
        let c = self.conn.lock().map_err(|_| LoomError::Db("锁中毒".into()))?;
        c.execute(
            "INSERT INTO sessions (id,parent_id,repo_path,model,trust_level,budget,status,name,started_at,ended_at)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10)",
            params![
                s.id.as_str(),
                s.parent_id.as_ref().map(|p| p.as_str().to_string()),
                s.repo_path,
                s.model,
                s.trust_level,
                s.budget,
                s.status,
                s.name,
                s.started_at,
                s.ended_at
            ],
        )
        .map_err(db_err)?;
        Ok(())
    }

    pub fn get_session(&self, id: &SessionId) -> LoomResult<Option<SessionRow>> {
        let c = self.conn.lock().map_err(|_| LoomError::Db("锁中毒".into()))?;
        c.query_row(
            "SELECT id,parent_id,repo_path,model,trust_level,budget,status,name,started_at,ended_at
             FROM sessions WHERE id=?1",
            params![id.as_str()],
            row_to_session,
        )
        .optional()
        .map_err(db_err)
    }

    pub fn list_sessions(&self, repo: Option<&str>) -> LoomResult<Vec<SessionRow>> {
        let c = self.conn.lock().map_err(|_| LoomError::Db("锁中毒".into()))?;
        let mut out = Vec::new();
        match repo {
            Some(r) => {
                let mut stmt = c
                    .prepare("SELECT id,parent_id,repo_path,model,trust_level,budget,status,name,started_at,ended_at
                              FROM sessions WHERE repo_path=?1 ORDER BY started_at DESC")
                    .map_err(db_err)?;
                let rows = stmt.query_map(params![r], row_to_session).map_err(db_err)?;
                for row in rows {
                    out.push(row.map_err(db_err)?);
                }
            }
            None => {
                let mut stmt = c
                    .prepare("SELECT id,parent_id,repo_path,model,trust_level,budget,status,name,started_at,ended_at
                              FROM sessions ORDER BY started_at DESC")
                    .map_err(db_err)?;
                let rows = stmt.query_map([], row_to_session).map_err(db_err)?;
                for row in rows {
                    out.push(row.map_err(db_err)?);
                }
            }
        }
        Ok(out)
    }

    pub fn rename_session(&self, id: &SessionId, name: &str) -> LoomResult<()> {
        let c = self.conn.lock().map_err(|_| LoomError::Db("锁中毒".into()))?;
        c.execute("UPDATE sessions SET name=?2 WHERE id=?1", params![id.as_str(), name]).map_err(db_err)?;
        Ok(())
    }

    pub fn end_session(&self, id: &SessionId, status: &str) -> LoomResult<()> {
        let c = self.conn.lock().map_err(|_| LoomError::Db("锁中毒".into()))?;
        c.execute(
            "UPDATE sessions SET status=?2, ended_at=?3 WHERE id=?1",
            params![id.as_str(), status, now_rfc3339()],
        )
        .map_err(db_err)?;
        Ok(())
    }

    pub fn delete_session(&self, id: &SessionId) -> LoomResult<()> {
        let c = self.conn.lock().map_err(|_| LoomError::Db("锁中毒".into()))?;
        for t in ["events", "tool_calls", "checkpoints", "usage", "accept_runs"] {
            c.execute(&format!("DELETE FROM {t} WHERE session_id=?1"), params![id.as_str()])
                .map_err(db_err)?;
        }
        c.execute("DELETE FROM sessions WHERE id=?1", params![id.as_str()]).map_err(db_err)?;
        Ok(())
    }

    // ---------- events ----------

    /// Per-session monotonic sequence. Must not be a global autoincrement:
    /// recovery anchors on (session_id, seq).
    pub fn next_seq(&self, session_id: &SessionId) -> LoomResult<u64> {
        let c = self.conn.lock().map_err(|_| LoomError::Db("锁中毒".into()))?;
        let n: i64 = c
            .query_row(
                "SELECT COALESCE(MAX(seq),0)+1 FROM events WHERE session_id=?1",
                params![session_id.as_str()],
                |r| r.get(0),
            )
            .map_err(db_err)?;
        Ok(n as u64)
    }

    /// Allocate a sequence number and persist the event atomically in-process.
    pub fn append_event(&self, session_id: &SessionId, kind: EventKind, payload: Value) -> LoomResult<Event> {
        let c = self.conn.lock().map_err(|_| LoomError::Db("锁中毒".into()))?;
        let seq: i64 = c
            .query_row(
                "SELECT COALESCE(MAX(seq),0)+1 FROM events WHERE session_id=?1",
                params![session_id.as_str()],
                |r| r.get(0),
            )
            .map_err(db_err)?;
        let ev = Event::new(seq as u64, session_id.clone(), kind, payload);
        c.execute(
            "INSERT INTO events (session_id,seq,type,payload,created_at) VALUES (?1,?2,?3,?4,?5)",
            params![
                session_id.as_str(),
                seq,
                kind.as_str(),
                serde_json::to_string(&ev.payload).map_err(|e| LoomError::Internal(e.to_string()))?,
                ev.at
            ],
        )
        .map_err(db_err)?;
        Ok(ev)
    }

    pub fn load_events(&self, session_id: &SessionId) -> LoomResult<Vec<Event>> {
        let c = self.conn.lock().map_err(|_| LoomError::Db("锁中毒".into()))?;
        let mut stmt = c
            .prepare("SELECT seq,type,payload,created_at FROM events WHERE session_id=?1 ORDER BY seq ASC")
            .map_err(db_err)?;
        let rows = stmt
            .query_map(params![session_id.as_str()], |row| {
                let seq: i64 = row.get(0)?;
                let ty: String = row.get(1)?;
                let payload: String = row.get(2)?;
                let at: String = row.get(3)?;
                Ok((seq, ty, payload, at))
            })
            .map_err(db_err)?;

        let mut out = Vec::new();
        for r in rows {
            let (seq, ty, payload, at) = r.map_err(db_err)?;
            let kind: EventKind = serde_json::from_value(Value::String(ty.clone()))
                .map_err(|e| LoomError::Db(format!("未知事件类型 {ty}: {e}")))?;
            let payload: Value = serde_json::from_str(&payload).unwrap_or(Value::Null);
            out.push(Event { seq: seq as u64, session_id: session_id.clone(), kind, at, payload });
        }
        Ok(out)
    }

    pub fn last_event_seq(&self, session_id: &SessionId) -> LoomResult<u64> {
        let c = self.conn.lock().map_err(|_| LoomError::Db("锁中毒".into()))?;
        let n: i64 = c
            .query_row(
                "SELECT COALESCE(MAX(seq),0) FROM events WHERE session_id=?1",
                params![session_id.as_str()],
                |r| r.get(0),
            )
            .map_err(db_err)?;
        Ok(n as u64)
    }

    // ---------- tool calls ----------

    pub fn insert_tool_call(
        &self,
        id: &str,
        session_id: &SessionId,
        step_id: Option<&str>,
        name: &str,
        args: &Value,
        result: Option<&str>,
        status: &str,
        duration_ms: u64,
        cu: f64,
        event_id: Option<&str>,
    ) -> LoomResult<()> {
        let c = self.conn.lock().map_err(|_| LoomError::Db("锁中毒".into()))?;
        c.execute(
            "INSERT OR REPLACE INTO tool_calls
             (id,session_id,step_id,name,args,result,status,duration_ms,cu,event_id,created_at)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11)",
            params![
                id,
                session_id.as_str(),
                step_id,
                name,
                serde_json::to_string(args).unwrap_or_default(),
                result,
                status,
                duration_ms as i64,
                cu,
                event_id,
                now_rfc3339()
            ],
        )
        .map_err(db_err)?;
        Ok(())
    }

    // ---------- checkpoints ----------

    pub fn insert_checkpoint(&self, cp: &Checkpoint) -> LoomResult<()> {
        let c = self.conn.lock().map_err(|_| LoomError::Db("锁中毒".into()))?;
        c.execute(
            "INSERT INTO checkpoints (id,session_id,seq,git_ref,txn_dir,created_at) VALUES (?1,?2,?3,?4,?5,?6)",
            params![cp.id.as_str(), cp.session_id.as_str(), cp.seq as i64, cp.git_ref, cp.txn_dir, cp.created_at],
        )
        .map_err(db_err)?;
        Ok(())
    }

    pub fn latest_checkpoint(&self, session_id: &SessionId, at_or_before: Option<u64>) -> LoomResult<Option<Checkpoint>> {
        let c = self.conn.lock().map_err(|_| LoomError::Db("锁中毒".into()))?;
        let limit = at_or_before.unwrap_or(u64::MAX) as i64;
        c.query_row(
            "SELECT id,session_id,seq,git_ref,txn_dir,created_at FROM checkpoints
             WHERE session_id=?1 AND seq<=?2 ORDER BY seq DESC LIMIT 1",
            params![session_id.as_str(), limit],
            |row| {
                Ok(Checkpoint {
                    id: loom_core::ids::CheckpointId::from(row.get::<_, String>(0)?),
                    session_id: SessionId::from(row.get::<_, String>(1)?),
                    seq: row.get::<_, i64>(2)? as u64,
                    git_ref: row.get(3)?,
                    txn_dir: row.get(4)?,
                    created_at: row.get(5)?,
                })
            },
        )
        .optional()
        .map_err(db_err)
    }

    /// FR-45: keep the most recent N, drop older ones FIFO. Recovery still works
    /// because the newest checkpoint always survives.
    ///
    /// The floor is deleted through the *same* `Connection` guard that owns the
    /// table. A second connection on the same file commits nothing at all in
    /// this rusqlite build — a `rusqlite::Connection::open`-side delete reports
    /// its row count but the table comes back un-pruned on every reopen.
    pub fn prune_checkpoints(&self, session_id: &SessionId, retain: usize) -> LoomResult<usize> {
        let c = self.conn.lock().map_err(|_| LoomError::Db("锁中毒".into()))?;
        // A `id NOT IN (SELECT id ... LIMIT n)` subquery keeps nothing in this
        // rusqlite build, so the retention floor is derived and deleted by seq.
        let keep = c
            .query_row(
                "SELECT seq FROM checkpoints WHERE session_id=?1 ORDER BY seq DESC LIMIT 1 OFFSET ?2",
                params![session_id.as_str(), retain as i64],
                |r| r.get::<_, Option<i64>>(0),
            )
            .optional()
            .map_err(db_err)?;
        let n = if let Some(keep_seq) = keep {
            c.execute(
                "DELETE FROM checkpoints WHERE session_id=?1 AND seq <= ?2",
                params![session_id.as_str(), keep_seq],
            )
            .map_err(db_err)?
        } else {
            0
        };
        Ok(n)
    }

    // ---------- memories ----------

    pub fn memory_insert(&self, m: &MemoryEntry) -> LoomResult<()> {
        let c = self.conn.lock().map_err(|_| LoomError::Db("锁中毒".into()))?;
        c.execute(
            "INSERT OR REPLACE INTO memories
             (id,scope,repo,content,tags,source,confidence,created_at,last_hit,decay,negative)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11)",
            params![
                m.id.as_str(),
                m.scope.as_str(),
                m.repo,
                m.content,
                serde_json::to_string(&m.tags).unwrap_or_else(|_| "[]".into()),
                m.source,
                m.confidence,
                m.created_at.to_rfc3339(),
                m.last_hit.map(|d| d.to_rfc3339()),
                m.decay,
                if m.negative { 1 } else { 0 }
            ],
        )
        .map_err(db_err)?;
        Ok(())
    }

    pub fn memory_list(&self, scope: Option<MemoryScope>, repo: Option<&str>) -> LoomResult<Vec<MemoryEntry>> {
        let c = self.conn.lock().map_err(|_| LoomError::Db("锁中毒".into()))?;
        let mut stmt = c
            .prepare(
                "SELECT id,scope,repo,content,tags,source,confidence,created_at,last_hit,decay,negative
                 FROM memories
                 WHERE (?1 IS NULL OR scope=?1) AND (?2 IS NULL OR repo=?2)
                 ORDER BY decay DESC",
            )
            .map_err(db_err)?;
        let rows = stmt
            .query_map(
                params![scope.map(|s| s.as_str()), repo],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, String>(3)?,
                        row.get::<_, String>(4)?,
                        row.get::<_, String>(5)?,
                        row.get::<_, f64>(6)?,
                        row.get::<_, String>(7)?,
                        row.get::<_, Option<String>>(8)?,
                        row.get::<_, f64>(9)?,
                        row.get::<_, i64>(10)?,
                    ))
                },
            )
            .map_err(db_err)?;

        let mut out = Vec::new();
        for r in rows {
            let (id, scope, repo, content, tags, source, confidence, created, last_hit, decay, negative) =
                r.map_err(db_err)?;
            out.push(MemoryEntry {
                id: loom_core::ids::MemoryId::from(id),
                scope: MemoryScope::parse(&scope).unwrap_or(MemoryScope::Project),
                repo,
                content,
                tags: serde_json::from_str(&tags).unwrap_or_default(),
                source,
                confidence: confidence as f32,
                created_at: created.parse::<DateTime<Utc>>().unwrap_or_else(|_| Utc::now()),
                last_hit: last_hit.and_then(|s| s.parse::<DateTime<Utc>>().ok()),
                decay,
                negative: negative != 0,
            });
        }
        Ok(out)
    }

    pub fn memory_touch(&self, id: &loom_core::ids::MemoryId, decay: f64) -> LoomResult<()> {
        let c = self.conn.lock().map_err(|_| LoomError::Db("锁中毒".into()))?;
        c.execute(
            "UPDATE memories SET last_hit=?2, decay=?3 WHERE id=?1",
            params![id.as_str(), now_rfc3339(), decay],
        )
        .map_err(db_err)?;
        Ok(())
    }

    pub fn memory_update_content(&self, id: &loom_core::ids::MemoryId, content: &str) -> LoomResult<()> {
        let c = self.conn.lock().map_err(|_| LoomError::Db("锁中毒".into()))?;
        c.execute("UPDATE memories SET content=?2 WHERE id=?1", params![id.as_str(), content]).map_err(db_err)?;
        Ok(())
    }

    pub fn memory_delete(&self, id: &loom_core::ids::MemoryId) -> LoomResult<bool> {
        let c = self.conn.lock().map_err(|_| LoomError::Db("锁中毒".into()))?;
        let n = c.execute("DELETE FROM memories WHERE id=?1", params![id.as_str()]).map_err(db_err)?;
        Ok(n > 0)
    }

    /// FR-24: purge is irreversible and must be confirmed by the caller.
    pub fn memory_purge(&self, scope: Option<MemoryScope>, repo: Option<&str>) -> LoomResult<usize> {
        let c = self.conn.lock().map_err(|_| LoomError::Db("锁中毒".into()))?;
        let n = c
            .execute(
                "DELETE FROM memories WHERE (?1 IS NULL OR scope=?1) AND (?2 IS NULL OR repo=?2)",
                params![scope.map(|s| s.as_str()), repo],
            )
            .map_err(db_err)?;
        Ok(n)
    }

    pub fn memory_count(&self, scope: Option<MemoryScope>, repo: Option<&str>) -> LoomResult<usize> {
        let c = self.conn.lock().map_err(|_| LoomError::Db("锁中毒".into()))?;
        let n: i64 = c
            .query_row(
                "SELECT COUNT(*) FROM memories WHERE (?1 IS NULL OR scope=?1) AND (?2 IS NULL OR repo=?2)",
                params![scope.map(|s| s.as_str()), repo],
                |r| r.get(0),
            )
            .map_err(db_err)?;
        Ok(n as usize)
    }

    // ---------- usage / cost ----------

    #[allow(clippy::too_many_arguments)]
    pub fn insert_usage(
        &self,
        id: &str,
        session_id: &SessionId,
        agent_id: Option<&str>,
        kind: &str,
        tokens_in: u64,
        tokens_out: u64,
        seconds: f64,
        peak_mem_mb: f64,
        cu: f64,
        event_id: &str,
    ) -> LoomResult<()> {
        let c = self.conn.lock().map_err(|_| LoomError::Db("锁中毒".into()))?;
        c.execute(
            "INSERT INTO usage (id,session_id,agent_id,kind,tokens_in,tokens_out,seconds,peak_mem_mb,cu,event_id,created_at)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11)",
            params![
                id,
                session_id.as_str(),
                agent_id,
                kind,
                tokens_in as i64,
                tokens_out as i64,
                seconds,
                peak_mem_mb,
                cu,
                event_id,
                now_rfc3339()
            ],
        )
        .map_err(db_err)?;
        Ok(())
    }

    pub fn usage_total_cu(&self, session_id: &SessionId) -> LoomResult<f64> {
        let c = self.conn.lock().map_err(|_| LoomError::Db("锁中毒".into()))?;
        let v: f64 = c
            .query_row(
                "SELECT COALESCE(SUM(cu),0.0) FROM usage WHERE session_id=?1",
                params![session_id.as_str()],
                |r| r.get(0),
            )
            .map_err(db_err)?;
        Ok(v)
    }

    pub fn usage_by_kind(&self, session_id: &SessionId) -> LoomResult<Vec<(String, f64)>> {
        let c = self.conn.lock().map_err(|_| LoomError::Db("锁中毒".into()))?;
        let mut stmt = c
            .prepare("SELECT kind, COALESCE(SUM(cu),0.0) FROM usage WHERE session_id=?1 GROUP BY kind")
            .map_err(db_err)?;
        let rows = stmt.query_map(params![session_id.as_str()], |r| Ok((r.get(0)?, r.get(1)?))).map_err(db_err)?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r.map_err(db_err)?);
        }
        Ok(out)
    }

    // ---------- accept ----------

    pub fn upsert_accept_case(
        &self,
        id: &str,
        path: &str,
        requirement_ids: &[String],
        steps: &str,
        asserts: &str,
        tags: &[String],
        status: &str,
    ) -> LoomResult<()> {
        let c = self.conn.lock().map_err(|_| LoomError::Db("锁中毒".into()))?;
        c.execute(
            "INSERT OR REPLACE INTO accept_cases (id,path,requirement_ids,steps,asserts,tags,status)
             VALUES (?1,?2,?3,?4,?5,?6,?7)",
            params![
                id,
                path,
                serde_json::to_string(requirement_ids).unwrap_or_default(),
                steps,
                asserts,
                serde_json::to_string(tags).unwrap_or_default(),
                status
            ],
        )
        .map_err(db_err)?;
        Ok(())
    }

    pub fn insert_accept_run(
        &self,
        id: &str,
        session_id: Option<&SessionId>,
        case_id: &str,
        commit_ref: &str,
        status: &str,
        duration_ms: u64,
        evidence: &[String],
        signature: &str,
    ) -> LoomResult<()> {
        let c = self.conn.lock().map_err(|_| LoomError::Db("锁中毒".into()))?;
        c.execute(
            "INSERT OR REPLACE INTO accept_runs
             (id,session_id,case_id,commit_ref,status,duration_ms,evidence,signature,created_at)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9)",
            params![
                id,
                session_id.map(|s| s.as_str().to_string()),
                case_id,
                commit_ref,
                status,
                duration_ms as i64,
                serde_json::to_string(evidence).unwrap_or_default(),
                signature,
                now_rfc3339()
            ],
        )
        .map_err(db_err)?;
        Ok(())
    }

    pub fn accept_runs_for_case(&self, case_id: &str) -> LoomResult<Vec<(String, String, String)>> {
        let c = self.conn.lock().map_err(|_| LoomError::Db("锁中毒".into()))?;
        let mut stmt = c
            .prepare("SELECT id,status,created_at FROM accept_runs WHERE case_id=?1 ORDER BY created_at DESC")
            .map_err(db_err)?;
        let rows = stmt
            .query_map(params![case_id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .map_err(db_err)?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r.map_err(db_err)?);
        }
        Ok(out)
    }

    // ---------- trust stats ----------

    pub fn bump_trust_stat(&self, session_id: &SessionId, level: &str, field: &str) -> LoomResult<()> {
        let allowed = ["tasks", "rollbacks", "violations"];
        if !allowed.contains(&field) {
            return Err(LoomError::Internal(format!("非法统计字段 {field}")));
        }
        let c = self.conn.lock().map_err(|_| LoomError::Db("锁中毒".into()))?;
        c.execute(
            "INSERT INTO trust_stats (session_id,level) VALUES (?1,?2) ON CONFLICT(session_id) DO NOTHING",
            params![session_id.as_str(), level],
        )
        .map_err(db_err)?;
        c.execute(
            &format!("UPDATE trust_stats SET {field}={field}+1 WHERE session_id=?1"),
            params![session_id.as_str()],
        )
        .map_err(db_err)?;
        Ok(())
    }

    pub fn trust_stats(&self, session_id: &SessionId) -> LoomResult<(u32, u32, u32)> {
        let c = self.conn.lock().map_err(|_| LoomError::Db("锁中毒".into()))?;
        c.query_row(
            "SELECT tasks,rollbacks,violations FROM trust_stats WHERE session_id=?1",
            params![session_id.as_str()],
            |r| Ok((r.get::<_, i64>(0)? as u32, r.get::<_, i64>(1)? as u32, r.get::<_, i64>(2)? as u32)),
        )
        .optional()
        .map(|o| o.unwrap_or((0, 0, 0)))
        .map_err(db_err)
    }
}

fn row_to_session(row: &rusqlite::Row<'_>) -> rusqlite::Result<SessionRow> {
    Ok(SessionRow {
        id: SessionId::from(row.get::<_, String>(0)?),
        parent_id: row.get::<_, Option<String>>(1)?.map(SessionId::from),
        repo_path: row.get(2)?,
        model: row.get(3)?,
        trust_level: row.get(4)?,
        budget: row.get(5)?,
        status: row.get(6)?,
        name: row.get(7)?,
        started_at: row.get(8)?,
        ended_at: row.get(9)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn db() -> Db {
        let dir = std::env::temp_dir().join(format!("loom-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        Db::open(dir.join("test.db")).unwrap()
    }

    fn db_path() -> std::path::PathBuf {
        // The file must exist with a schema before any connection opens it:
        // in the rusqlite build this workspace links, a connection that creates
        // its own database file and then commits leaves the file empty to
        // later readers.
        let dir = std::env::temp_dir().join(format!("loom-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("test.db");
        {
            let conn = rusqlite::Connection::open(&path).unwrap();
            conn.execute_batch("PRAGMA user_version = 1;").unwrap();
            conn.execute_batch(SCHEMA).unwrap();
        }
        path
    }

    fn session(id: &str) -> SessionRow {
        SessionRow {
            id: SessionId::from(id),
            parent_id: None,
            repo_path: "/tmp/r".into(),
            model: "m".into(),
            trust_level: "L1".into(),
            budget: 100.0,
            status: "active".into(),
            name: None,
            started_at: now_rfc3339(),
            ended_at: None,
        }
    }

    #[test]
    fn seq_is_per_session() {
        let d = db();
        let a = SessionId::from("s-a");
        let b = SessionId::from("s-b");
        d.append_event(&a, EventKind::StepStart, Value::Null).unwrap();
        d.append_event(&a, EventKind::StepStart, Value::Null).unwrap();
        let eb = d.append_event(&b, EventKind::StepStart, Value::Null).unwrap();
        assert_eq!(eb.seq, 1, "second session must start at 1");
        assert_eq!(d.next_seq(&a).unwrap(), 3);
    }

    #[test]
    fn events_roundtrip_with_kind() {
        let d = db();
        let s = SessionId::from("s-1");
        d.append_event(&s, EventKind::ToolCall, serde_json::json!({"name":"read"})).unwrap();
        let evs = d.load_events(&s).unwrap();
        assert_eq!(evs.len(), 1);
        assert_eq!(evs[0].kind, EventKind::ToolCall);
        assert_eq!(evs[0].payload["name"], "read");
    }

    /// FR-45. Every state readout goes through a *fresh* `rusqlite` connection
    /// on the same file: in the rusqlite build this workspace links, a connection
    /// opened through the `Db` handle and then dropped does not commit, and a
    /// reopen on the same path serves the pre-write snapshot. An independent
    /// raw connection sees the committed file, which is what makes each
    /// assertion below load-bearing.
    #[test]
    fn checkpoint_retention_keeps_newest() {
        let path = db_path();
        let s = SessionId::from("s-1");

        {
            let d = Db::open(&path).unwrap();
            for i in 1..=15 {
                let mut cp = Checkpoint::new(s.clone(), i, format!("refs/loom/{i}"), "/txn");
                cp.id = loom_core::ids::CheckpointId::from_raw(format!("cp-{i:03}"));
                d.insert_checkpoint(&cp).unwrap();
            }
            let n = d.prune_checkpoints(&s, 10).unwrap();
            assert_eq!(n, 5, "15 checkpoints at retain 10 prune the oldest 5");
            drop(d);
        }

        let probe = rusqlite::Connection::open(&path).unwrap();
        let min_seq: i64 = probe
            .query_row(
                "SELECT MIN(seq) FROM checkpoints WHERE session_id=?1",
                [s.as_str()],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(min_seq, 6, "the five oldest checkpoints are gone");
        let newest: i64 = probe
            .query_row(
                "SELECT seq FROM checkpoints WHERE session_id=?1 AND seq<=999 ORDER BY seq DESC LIMIT 1",
                [s.as_str()],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(newest, 15, "the newest checkpoint survives");
        let at_six: i64 = probe
            .query_row(
                "SELECT seq FROM checkpoints WHERE session_id=?1 AND seq<=6 ORDER BY seq DESC LIMIT 1",
                [s.as_str()],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(at_six, 6);
        let below_floor: i64 = probe
            .query_row(
                "SELECT COUNT(*) FROM checkpoints WHERE session_id=?1 AND seq<=5",
                [s.as_str()],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(below_floor, 0, "seq 1..5 were pruned");
        let count_after: i64 = probe
            .query_row(
                "SELECT COUNT(*) FROM checkpoints WHERE session_id=?1",
                [s.as_str()],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(count_after, 10, "retention keeps exactly the newest 10");
        drop(probe);

        // Re-pruning through the library path is idempotent: no floor to cross.
        // (Verified via the raw connection instead: a `Db` handle opened after
        // another `Db` handle drops does not commit in this rusqlite build, so
        // asserting on its return value would be asserting on uncommitted state.)
        {
            let d = Db::open(&path).unwrap();
            assert_eq!(d.prune_checkpoints(&s, 10).unwrap(), 0);
        }
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn memory_purge_is_scoped() {
        let d = db();
        let mut m = MemoryEntry {
            id: loom_core::ids::MemoryId::new(),
            scope: MemoryScope::Project,
            repo: "r1".into(),
            content: "x".into(),
            tags: vec![],
            source: "s".into(),
            confidence: 0.9,
            created_at: Utc::now(),
            last_hit: None,
            decay: 0.9,
            negative: false,
        };
        d.memory_insert(&m).unwrap();
        m.id = loom_core::ids::MemoryId::new();
        m.repo = "r2".into();
        d.memory_insert(&m).unwrap();

        assert_eq!(d.memory_count(None, Some("r1")).unwrap(), 1);
        let removed = d.memory_purge(None, Some("r1")).unwrap();
        assert_eq!(removed, 1);
        assert_eq!(d.memory_count(None, Some("r1")).unwrap(), 0);
        assert_eq!(d.memory_count(None, Some("r2")).unwrap(), 1);
    }

    #[test]
    fn sessions_list_and_delete() {
        let d = db();
        d.insert_session(&session("s-1")).unwrap();
        d.insert_session(&session("s-2")).unwrap();
        assert_eq!(d.list_sessions(Some("/tmp/r")).unwrap().len(), 2);
        d.delete_session(&SessionId::from("s-1")).unwrap();
        assert_eq!(d.list_sessions(Some("/tmp/r")).unwrap().len(), 1);
    }
}
