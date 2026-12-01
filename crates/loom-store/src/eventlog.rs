//! Append-only JSONL event log with crash recovery (FR-44, NFR-03).
//!
//! Every append is `write` + `sync_all`, so a power cut can only ever lose a
//! suffix of the last record. Recovery truncates to the last complete record
//! and reports how many bytes were dropped, so the loss is locatable rather
//! than silent.

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

use loom_core::event::Event;
use loom_core::{LoomError, LoomResult};

#[derive(Debug, Clone, Default)]
pub struct RecoveryOutcome {
    pub events: Vec<Event>,
    pub last_seq: u64,
    /// Bytes discarded because they did not form a complete record.
    pub truncated_bytes: u64,
    pub repaired: bool,
}

#[derive(Debug, Clone)]
pub struct SessionLog {
    path: PathBuf,
}

impl SessionLog {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Append one event and make it durable before returning.
    pub fn append(&self, ev: &Event) -> LoomResult<()> {
        if let Some(parent) = self.path.parent() {
            fs::create_dir_all(parent)?;
        }
        let mut f = OpenOptions::new().create(true).append(true).open(&self.path)?;
        let mut line = ev.to_jsonl();
        line.push('\n');
        f.write_all(line.as_bytes())?;
        f.sync_all()?;
        Ok(())
    }

    /// Append a pre-rendered line (used by the audit log, which is not a
    /// session event stream but shares the durability contract).
    pub fn append_raw(&self, line: &str) -> LoomResult<()> {
        if let Some(parent) = self.path.parent() {
            fs::create_dir_all(parent)?;
        }
        let mut f = OpenOptions::new().create(true).append(true).open(&self.path)?;
        f.write_all(line.as_bytes())?;
        f.write_all(b"\n")?;
        f.sync_all()?;
        Ok(())
    }

    /// Load the stream, repairing a torn tail in place.
    pub fn recover(&self) -> LoomResult<RecoveryOutcome> {
        if !self.path.exists() {
            return Ok(RecoveryOutcome::default());
        }
        let data = fs::read(&self.path)?;
        let mut events = Vec::new();
        let mut good_end = 0usize;
        let mut start = 0usize;

        for (i, b) in data.iter().enumerate() {
            if *b != b'\n' {
                continue;
            }
            let line = &data[start..i];
            if line.is_empty() {
                start = i + 1;
                good_end = start;
                continue;
            }
            let parsed = std::str::from_utf8(line).ok().and_then(Event::parse);
            match parsed {
                Some(ev) => {
                    events.push(ev);
                    start = i + 1;
                    good_end = start;
                }
                None => break,
            }
        }

        // A trailing partial line (no newline) is also incomplete.
        let truncated_bytes = (data.len() - good_end) as u64;
        let repaired = truncated_bytes > 0;
        if repaired {
            let f = OpenOptions::new().write(true).open(&self.path)?;
            f.set_len(good_end as u64)?;
            f.sync_all()?;
            #[cfg(unix)]
            if let Some(parent) = self.path.parent() {
                if let Ok(d) = fs::File::open(parent) {
                    let _ = d.sync_all();
                }
            }
        }

        let last_seq = events.last().map(|e: &Event| e.seq).unwrap_or(0);
        Ok(RecoveryOutcome { events, last_seq, truncated_bytes, repaired })
    }

    pub fn read_all(&self) -> LoomResult<Vec<Event>> {
        Ok(self.recover()?.events)
    }

    pub fn last_seq(&self) -> LoomResult<u64> {
        Ok(self.recover()?.last_seq)
    }

    pub fn is_empty(&self) -> bool {
        !self.path.exists() || fs::metadata(&self.path).map(|m| m.len() == 0).unwrap_or(true)
    }
}

/// Audit log (FR-62): append-only, never deleted automatically, and separate
/// from the session event stream so it survives session pruning.
#[derive(Debug, Clone)]
pub struct AuditLog {
    path: PathBuf,
}

impl AuditLog {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }

    pub fn append(&self, entry: &serde_json::Value) -> LoomResult<()> {
        let line = serde_json::to_string(entry)
            .map_err(|e| LoomError::Internal(format!("审计序列化失败: {e}")))?;
        SessionLog::new(self.path.clone()).append_raw(&line)
    }

    pub fn read(&self) -> LoomResult<Vec<serde_json::Value>> {
        if !self.path.exists() {
            return Ok(vec![]);
        }
        let text = fs::read_to_string(&self.path)?;
        Ok(text
            .lines()
            .filter(|l| !l.trim().is_empty())
            .filter_map(|l| serde_json::from_str(l).ok())
            .collect())
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use loom_core::event::{payload, EventKind};
    use loom_core::ids::SessionId;

    fn tmp_log() -> SessionLog {
        let dir = std::env::temp_dir().join(format!("loom-log-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        SessionLog::new(dir.join("events.jsonl"))
    }

    #[test]
    fn append_and_read_back() {
        let log = tmp_log();
        let sid = SessionId::from("s-1");
        for i in 1..=3 {
            log.append(&Event::new(i, sid.clone(), EventKind::StepStart, payload::step_start("x", "g"))).unwrap();
        }
        let out = log.recover().unwrap();
        assert_eq!(out.events.len(), 3);
        assert_eq!(out.last_seq, 3);
        assert!(!out.repaired);
    }

    #[test]
    fn repairs_torn_tail() {
        let log = tmp_log();
        let sid = SessionId::from("s-1");
        log.append(&Event::new(1, sid.clone(), EventKind::StepStart, payload::step_start("a", "g"))).unwrap();
        log.append(&Event::new(2, sid, EventKind::StepStart, payload::step_start("b", "g"))).unwrap();

        // Simulate a power cut in the middle of record 3.
        let mut f = OpenOptions::new().append(true).open(log.path()).unwrap();
        f.write_all(b"{\"seq\":3,\"session_id\":\"s-1\",\"kind\":\"step.st").unwrap();
        drop(f);

        let out = log.recover().unwrap();
        assert_eq!(out.events.len(), 2);
        assert_eq!(out.last_seq, 2);
        assert!(out.repaired);
        assert!(out.truncated_bytes > 0);

        // After repair, appending continues cleanly.
        log.append(&Event::new(3, SessionId::from("s-1"), EventKind::StepEnd, serde_json::json!({}))).unwrap();
        assert_eq!(log.recover().unwrap().events.len(), 3);
    }

    #[test]
    fn empty_log_is_not_an_error() {
        let log = tmp_log();
        let out = log.recover().unwrap();
        assert!(out.events.is_empty());
        assert_eq!(out.last_seq, 0);
    }
}
