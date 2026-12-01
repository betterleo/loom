//! Index persistence and query surface.
//!
//! Symbols, references and full text all live in SQLite so cold start does not
//! depend on loading a multi-megabyte JSON blob (NFR-01).

use loom_core::util::now_rfc3339;
use loom_core::{LoomError, LoomResult};
use loom_store::Db;
use serde::{Deserialize, Serialize};

use crate::parse::{Reference, Symbol};

const SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS index_files (
  path        TEXT PRIMARY KEY,
  lang        TEXT NOT NULL,
  hash        TEXT NOT NULL,
  size        INTEGER NOT NULL,
  lines       INTEGER NOT NULL,
  summary     TEXT NOT NULL,
  has_symbols INTEGER NOT NULL,
  updated_at  TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS index_symbols (
  id   INTEGER PRIMARY KEY AUTOINCREMENT,
  path TEXT NOT NULL,
  name TEXT NOT NULL,
  kind TEXT NOT NULL,
  line INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_sym_name ON index_symbols(name);
CREATE INDEX IF NOT EXISTS idx_sym_path ON index_symbols(path);

CREATE TABLE IF NOT EXISTS index_refs (
  id          INTEGER PRIMARY KEY AUTOINCREMENT,
  path        TEXT NOT NULL,
  name        TEXT NOT NULL,
  line        INTEGER NOT NULL,
  from_symbol TEXT
);
CREATE INDEX IF NOT EXISTS idx_ref_name ON index_refs(name);
CREATE INDEX IF NOT EXISTS idx_ref_path ON index_refs(path);

CREATE TABLE IF NOT EXISTS index_meta (
  key   TEXT PRIMARY KEY,
  value TEXT NOT NULL
);

CREATE VIRTUAL TABLE IF NOT EXISTS index_fts USING fts5(
  path UNINDEXED,
  body,
  tokenize='trigram'
);
"#;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TextHit {
    pub path: String,
    pub snippet: String,
    pub score: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SymbolHit {
    pub path: String,
    pub name: String,
    pub kind: String,
    pub line: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RefHit {
    pub path: String,
    pub line: u32,
    pub from_symbol: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct IndexStats {
    pub files: usize,
    pub symbols: usize,
    pub refs: usize,
    pub bytes: u64,
    pub languages: Vec<(String, usize)>,
}

#[derive(Debug, Clone)]
pub struct FileRecord {
    pub path: String,
    pub lang: String,
    pub hash: String,
    pub size: u64,
    pub lines: usize,
    pub summary: String,
    pub has_symbols: bool,
}

pub struct IndexStore {
    db: Db,
}

impl IndexStore {
    pub fn open(db_path: impl AsRef<std::path::Path>) -> LoomResult<Self> {
        let db = Db::open(db_path)?;
        db.with_conn(|c| c.execute_batch(SCHEMA))?;
        Ok(Self { db })
    }

    pub fn in_memory() -> LoomResult<Self> {
        let db = Db::open_in_memory()?;
        db.with_conn(|c| c.execute_batch(SCHEMA))?;
        Ok(Self { db })
    }

    pub fn db(&self) -> &Db {
        &self.db
    }

    pub fn file_hash(&self, path: &str) -> LoomResult<Option<String>> {
        self.db.with_conn(|c| {
            use rusqlite::OptionalExtension;
            c.query_row("SELECT hash FROM index_files WHERE path=?1", [path], |r| r.get(0))
                .optional()
        })
    }

    pub fn file_record(&self, path: &str) -> LoomResult<Option<FileRecord>> {
        self.db.with_conn(|c| {
            use rusqlite::OptionalExtension;
            c.query_row(
                "SELECT path,lang,hash,size,lines,summary,has_symbols FROM index_files WHERE path=?1",
                [path],
                |r| {
                    Ok(FileRecord {
                        path: r.get(0)?,
                        lang: r.get(1)?,
                        hash: r.get(2)?,
                        size: r.get::<_, i64>(3)? as u64,
                        lines: r.get::<_, i64>(4)? as usize,
                        summary: r.get(5)?,
                        has_symbols: r.get::<_, i64>(6)? != 0,
                    })
                },
            )
            .optional()
        })
    }

    /// Replace a file's index entries atomically.
    #[allow(clippy::too_many_arguments)]
    pub fn upsert(
        &self,
        rec: &FileRecord,
        symbols: &[Symbol],
        refs: &[Reference],
        body: &str,
    ) -> LoomResult<()> {
        self.db.with_conn(|c| {
            let tx = c.unchecked_transaction()?;
            tx.execute("DELETE FROM index_symbols WHERE path=?1", [&rec.path])?;
            tx.execute("DELETE FROM index_refs WHERE path=?1", [&rec.path])?;
            tx.execute("DELETE FROM index_fts WHERE path=?1", [&rec.path])?;

            tx.execute(
                "INSERT OR REPLACE INTO index_files
                 (path,lang,hash,size,lines,summary,has_symbols,updated_at)
                 VALUES (?1,?2,?3,?4,?5,?6,?7,?8)",
                rusqlite::params![
                    rec.path,
                    rec.lang,
                    rec.hash,
                    rec.size as i64,
                    rec.lines as i64,
                    rec.summary,
                    if rec.has_symbols { 1 } else { 0 },
                    now_rfc3339()
                ],
            )?;

            {
                let mut st = tx.prepare("INSERT INTO index_symbols (path,name,kind,line) VALUES (?1,?2,?3,?4)")?;
                for s in symbols {
                    st.execute(rusqlite::params![rec.path, s.name, s.kind, s.line as i64])?;
                }
            }
            {
                let mut st = tx.prepare("INSERT INTO index_refs (path,name,line,from_symbol) VALUES (?1,?2,?3,?4)")?;
                for r in refs {
                    st.execute(rusqlite::params![rec.path, r.name, r.line as i64, r.from_symbol])?;
                }
            }

            tx.execute(
                "INSERT INTO index_fts (path, body) VALUES (?1, ?2)",
                rusqlite::params![rec.path, body],
            )?;
            tx.commit()?;
            Ok(())
        })
    }

    pub fn remove(&self, path: &str) -> LoomResult<()> {
        self.db.with_conn(|c| {
            let tx = c.unchecked_transaction()?;
            tx.execute("DELETE FROM index_files WHERE path=?1", [path])?;
            tx.execute("DELETE FROM index_symbols WHERE path=?1", [path])?;
            tx.execute("DELETE FROM index_refs WHERE path=?1", [path])?;
            tx.execute("DELETE FROM index_fts WHERE path=?1", [path])?;
            tx.commit()?;
            Ok(())
        })
    }

    pub fn clear(&self) -> LoomResult<()> {
        self.db.with_conn(|c| {
            c.execute_batch(
                "DELETE FROM index_files; DELETE FROM index_symbols; DELETE FROM index_refs; DELETE FROM index_fts;",
            )
        })
    }

    pub fn stats(&self) -> LoomResult<IndexStats> {
        self.db.with_conn(|c| {
            let files: i64 = c.query_row("SELECT COUNT(*) FROM index_files", [], |r| r.get(0))?;
            let symbols: i64 = c.query_row("SELECT COUNT(*) FROM index_symbols", [], |r| r.get(0))?;
            let refs: i64 = c.query_row("SELECT COUNT(*) FROM index_refs", [], |r| r.get(0))?;
            let bytes: i64 = c.query_row("SELECT COALESCE(SUM(size),0) FROM index_files", [], |r| r.get(0))?;
            let mut st = c.prepare("SELECT lang, COUNT(*) FROM index_files GROUP BY lang ORDER BY COUNT(*) DESC")?;
            let langs = st
                .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)? as usize)))?
                .collect::<Result<Vec<_>, _>>()?;
            Ok(IndexStats {
                files: files as usize,
                symbols: symbols as usize,
                refs: refs as usize,
                bytes: bytes as u64,
                languages: langs,
            })
        })
    }

    /// Full-text search. Trigram tokenization handles CJK; queries shorter than
    /// three characters fall back to LIKE rather than returning nothing.
    pub fn search_text(&self, query: &str, limit: usize) -> LoomResult<Vec<TextHit>> {
        let q = query.trim();
        if q.is_empty() {
            return Ok(vec![]);
        }
        let short = q.chars().count() < 3;
        self.db.with_conn(|c| {
            if short {
                let mut st = c.prepare(
                    "SELECT path, substr(body,1,400) FROM index_fts WHERE body LIKE ?1 LIMIT ?2",
                )?;
                let rows = st
                    .query_map(rusqlite::params![format!("%{q}%"), limit as i64], |r| {
                        Ok(TextHit { path: r.get(0)?, snippet: r.get(1)?, score: 0.5 })
                    })?
                    .collect::<Result<Vec<_>, _>>()?;
                return Ok(rows);
            }
            let mut st = c.prepare(
                "SELECT path, snippet(index_fts, 1, '<<', '>>', '…', 14), bm25(index_fts)
                 FROM index_fts WHERE body MATCH ?1 ORDER BY bm25(index_fts) LIMIT ?2",
            )?;
            let rows = st
                .query_map(rusqlite::params![fts_escape(q), limit as i64], |r| {
                    let rank: f64 = r.get(2)?;
                    Ok(TextHit { path: r.get(0)?, snippet: r.get(1)?, score: -rank })
                })?
                .collect::<Result<Vec<_>, _>>()?;
            Ok(rows)
        })
    }

    /// Exact symbol match first, then prefix match. This is the "精确匹配" leg
    /// of hybrid retrieval and the reason a renamed signature is found again.
    pub fn search_symbols(&self, query: &str, limit: usize) -> LoomResult<Vec<SymbolHit>> {
        let q = query.trim();
        if q.is_empty() {
            return Ok(vec![]);
        }
        self.db.with_conn(|c| {
            let mut st = c.prepare(
                "SELECT path,name,kind,line FROM index_symbols
                 WHERE name=?1 OR name LIKE ?2
                 ORDER BY CASE WHEN name=?1 THEN 0 ELSE 1 END, length(name)
                 LIMIT ?3",
            )?;
            let rows = st
                .query_map(rusqlite::params![q, format!("%{q}%"), limit as i64], |r| {
                    Ok(SymbolHit {
                        path: r.get(0)?,
                        name: r.get(1)?,
                        kind: r.get(2)?,
                        line: r.get::<_, i64>(3)? as u32,
                    })
                })?
                .collect::<Result<Vec<_>, _>>()?;
            Ok(rows)
        })
    }

    /// One-hop call-graph expansion (FR-15).
    pub fn callers(&self, name: &str, limit: usize) -> LoomResult<Vec<RefHit>> {
        self.db.with_conn(|c| {
            let mut st = c.prepare(
                "SELECT path,line,from_symbol FROM index_refs WHERE name=?1 ORDER BY path LIMIT ?2",
            )?;
            let rows = st
                .query_map(rusqlite::params![name, limit as i64], |r| {
                    Ok(RefHit {
                        path: r.get(0)?,
                        line: r.get::<_, i64>(1)? as u32,
                        from_symbol: r.get(2)?,
                    })
                })?
                .collect::<Result<Vec<_>, _>>()?;
            Ok(rows)
        })
    }

    pub fn all_symbol_names(&self) -> LoomResult<Vec<String>> {
        self.db.with_conn(|c| {
            let mut st = c.prepare("SELECT DISTINCT name FROM index_symbols")?;
            let rows = st.query_map([], |r| r.get::<_, String>(0))?;
            let out: Vec<String> = rows.collect::<Result<Vec<_>, _>>()?;
            Ok(out)
        })
    }

    pub fn indexed_paths(&self) -> LoomResult<Vec<String>> {
        self.db.with_conn(|c| {
            let mut st = c.prepare("SELECT path FROM index_files")?;
            let rows = st.query_map([], |r| r.get::<_, String>(0))?;
            let out: Vec<String> = rows.collect::<Result<Vec<_>, _>>()?;
            Ok(out)
        })
    }

    pub fn set_meta(&self, key: &str, value: &str) -> LoomResult<()> {
        self.db.with_conn(|c| {
            c.execute(
                "INSERT OR REPLACE INTO index_meta (key,value) VALUES (?1,?2)",
                rusqlite::params![key, value],
            )
            .map(|_| ())
        })
    }

    pub fn get_meta(&self, key: &str) -> LoomResult<Option<String>> {
        self.db.with_conn(|c| {
            use rusqlite::OptionalExtension;
            c.query_row("SELECT value FROM index_meta WHERE key=?1", [key], |r| r.get(0)).optional()
        })
    }
}

/// FTS5 query escaping. A bare phrase with punctuation is a syntax error, and
/// a multi-word query should be OR'd rather than required as an exact phrase.
fn fts_escape(q: &str) -> String {
    let tokens: Vec<String> = q
        .split_whitespace()
        .filter(|t| !t.is_empty())
        .map(|t| format!("\"{}\"", t.replace('"', "\"\"")))
        .collect();
    if tokens.is_empty() {
        format!("\"{}\"", q.replace('"', "\"\""))
    } else {
        tokens.join(" OR ")
    }
}

pub fn ensure_index_dir(layout: &loom_store::LoomLayout) -> LoomResult<std::path::PathBuf> {
    let dir = layout.index_dir();
    std::fs::create_dir_all(&dir)?;
    Ok(dir.join("index.db"))
}

pub fn index_error(msg: impl Into<String>) -> LoomError {
    LoomError::Internal(format!("索引错误: {}", msg.into()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store() -> IndexStore {
        IndexStore::in_memory().unwrap()
    }

    fn rec(path: &str, hash: &str) -> FileRecord {
        FileRecord {
            path: path.into(),
            lang: "rust".into(),
            hash: hash.into(),
            size: 10,
            lines: 1,
            summary: "s".into(),
            has_symbols: true,
        }
    }

    #[test]
    fn upsert_and_search_symbol() {
        let s = store();
        let syms = vec![Symbol { name: "alpha".into(), kind: "fn".into(), line: 1 }];
        s.upsert(&rec("a.rs", "h1"), &syms, &[], "fn alpha() {}").unwrap();
        let hits = s.search_symbols("alpha", 10).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].path, "a.rs");
    }

    #[test]
    fn replacing_a_file_drops_old_symbols() {
        let s = store();
        s.upsert(&rec("a.rs", "h1"), &[Symbol { name: "old".into(), kind: "fn".into(), line: 1 }], &[], "x")
            .unwrap();
        s.upsert(&rec("a.rs", "h2"), &[Symbol { name: "new".into(), kind: "fn".into(), line: 1 }], &[], "y")
            .unwrap();
        assert!(s.search_symbols("old", 10).unwrap().is_empty());
        assert_eq!(s.search_symbols("new", 10).unwrap().len(), 1);
    }

    #[test]
    fn callers_are_found() {
        let s = store();
        s.upsert(
            &rec("a.rs", "h"),
            &[Symbol { name: "target".into(), kind: "fn".into(), line: 5 }],
            &[Reference { name: "target".into(), line: 9, from_symbol: Some("caller".into()) }],
            "x",
        )
        .unwrap();
        let c = s.callers("target", 10).unwrap();
        assert_eq!(c.len(), 1);
        assert_eq!(c[0].from_symbol.as_deref(), Some("caller"));
    }

    #[test]
    fn fts_finds_cjk() {
        let s = store();
        s.upsert(&rec("a.rs", "h"), &[], &[], "这是一个中文注释，用于检索测试").unwrap();
        let hits = s.search_text("中文注释", 10).unwrap();
        assert!(!hits.is_empty(), "trigram FTS should match CJK substrings");
    }

    #[test]
    fn short_query_falls_back_to_like() {
        let s = store();
        s.upsert(&rec("a.rs", "h"), &[], &[], "fn ab() {}").unwrap();
        let hits = s.search_text("ab", 10).unwrap();
        assert!(!hits.is_empty());
    }

    #[test]
    fn stats_aggregate() {
        let s = store();
        s.upsert(&rec("a.rs", "h"), &[], &[], "x").unwrap();
        let st = s.stats().unwrap();
        assert_eq!(st.files, 1);
        assert_eq!(st.languages[0].0, "rust");
    }
}
