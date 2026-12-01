//! Crash recovery and resume (FR-43, FR-44, FR-46).
//!
//! Recovery is conservative by design: an uncommitted transaction is rolled
//! back, never forward. A torn JSONL tail is truncated to the last complete
//! record and the number of dropped bytes is reported, so a loss is locatable.
//! Resume reads the repaired event stream, rebuilds which steps finished, and
//! hands that to the runner, which skips them by id + definition hash.

use std::path::Path;

use loom_core::event::{Event, EventKind};
use loom_core::ids::SessionId;
use loom_core::LoomResult;
use loom_exec::txn::Transaction;
use loom_exec::SessionProgress;
use loom_store::layout::LoomLayout;
use loom_store::{Db, SessionLog};

#[derive(Debug, Clone, Default)]
pub struct RecoveryReport {
    pub session_dir: String,
    pub events: usize,
    pub last_seq: u64,
    /// Bytes discarded from a torn tail.
    pub truncated_bytes: u64,
    pub repaired: bool,
    /// Transaction ids that were rolled back.
    pub rolled_back: Vec<String>,
    pub progress: SessionProgress,
    /// Whether the session ended cleanly before the crash.
    pub clean_end: bool,
    pub last_event_kind: Option<String>,
}

impl RecoveryReport {
    pub fn explain(&self) -> String {
        let mut s = String::new();
        s.push_str(&format!(
            "恢复会话：{} 条事件，最后 seq={}，已完成 {} 步\n",
            self.events,
            self.last_seq,
            self.progress.completed_count()
        ));
        if self.truncated_bytes > 0 {
            s.push_str(&format!(
                "  事件日志尾部损坏：丢弃 {} 字节（已截断到最后一个完整记录）\n",
                self.truncated_bytes
            ));
        }
        if !self.rolled_back.is_empty() {
            s.push_str(&format!(
                "  回滚未提交事务 {} 个：{}\n",
                self.rolled_back.len(),
                self.rolled_back.join(", ")
            ));
        }
        if self.clean_end {
            s.push_str("  上次会话正常结束；resume 只会补齐未完成的步骤\n");
        } else {
            s.push_str("  上次会话未正常结束；活动事务已回滚，可从最近检查点继续\n");
        }
        s
    }
}

/// Recover one session: repair the log, roll back half-applied transactions,
/// and rebuild completed-step progress.
pub fn recover_session(
    layout: &LoomLayout,
    repo_root: &Path,
    session: &SessionId,
) -> LoomResult<RecoveryReport> {
    let log = SessionLog::new(layout.session_events(session.as_str()));
    let recovery = log.recover()?;

    let rolled_back = Transaction::recover_all(repo_root)?;

    let progress = SessionProgress::from_events(&recovery.events);
    let clean_end = recovery
        .events
        .iter()
        .rev()
        .find(|e| matches!(e.kind, EventKind::SessionEnd | EventKind::Interrupt))
        .map(|e| e.kind == EventKind::SessionEnd)
        .unwrap_or(false);
    let last_event_kind = recovery.events.last().map(|e| e.kind.as_str().to_string());

    // A session whose database row still says `running` after a crash is
    // repaired to `interrupted`, not left as a lie.
    if let Ok(db) = Db::open(layout.memory_db()) {
        if let Ok(Some(row)) = db.get_session(session) {
            if row.status == "running" && !clean_end {
                let _ = db.end_session(session, "interrupted");
            }
        }
    }

    Ok(RecoveryReport {
        session_dir: layout.session_dir(session.as_str()).display().to_string(),
        events: recovery.events.len(),
        last_seq: recovery.last_seq,
        truncated_bytes: recovery.truncated_bytes,
        repaired: recovery.repaired,
        rolled_back,
        progress,
        clean_end,
        last_event_kind,
    })
}

/// The event slice a resume UI shows: everything after the last checkpoint.
pub fn events_since_checkpoint<'a>(events: &'a [Event], last_seq: u64) -> Vec<&'a Event> {
    events.iter().filter(|e| e.seq > last_seq).collect()
}

/// Detect a half-written event log without repairing it, for `loom doctor`.
pub fn inspect_log(layout: &LoomLayout, session: &SessionId) -> LoomResult<bool> {
    let path = layout.session_events(session.as_str());
    if !path.exists() {
        return Ok(false);
    }
    let log = SessionLog::new(path);
    Ok(log.recover()?.repaired)
}

#[cfg(test)]
mod tests {
    use super::*;
    use loom_core::event::payload;
    use loom_core::util::now_rfc3339;
    use loom_store::SessionRow;

    fn repo() -> tempfile::TempDir {
        tempfile::tempdir().unwrap()
    }

    fn layout(root: &Path) -> LoomLayout {
        let l = LoomLayout::new(root);
        l.ensure().unwrap();
        l
    }

    fn session_row(id: &str, root: &Path) -> SessionRow {
        SessionRow {
            id: SessionId::from(id),
            parent_id: None,
            repo_path: root.display().to_string(),
            model: "m".into(),
            trust_level: "L1".into(),
            budget: 10.0,
            status: "running".into(),
            name: None,
            started_at: now_rfc3339(),
            ended_at: None,
        }
    }

    #[test]
    fn torn_tail_is_truncated_and_reported() {
        let d = repo();
        let l = layout(d.path());
        let s = SessionId::from("s1");
        let log = SessionLog::new(l.session_events(s.as_str()));
        let ev = Event::new(1, s.clone(), EventKind::SessionStart, payload::session_start("r", "m", "L1", 10.0));
        log.append(&ev).unwrap();
        // Simulate a power cut mid-write.
        std::fs::OpenOptions::new()
            .append(true)
            .open(log.path())
            .unwrap()
            .write_all(b"{\"seq\":2,\"session_id\":")
            .unwrap();

        let r = recover_session(&l, d.path(), &s).unwrap();
        assert!(r.repaired);
        assert!(r.truncated_bytes > 0);
        assert_eq!(r.events, 1);
        assert_eq!(r.last_seq, 1);
        assert!(r.explain().contains("尾部损坏"));
    }

    #[test]
    fn uncommitted_transaction_is_rolled_back_on_recover() {
        let d = repo();
        let l = layout(d.path());
        let s = SessionId::from("s2");
        std::fs::write(d.path().join("a.txt"), "original\n").unwrap();
        // Journal an applied write whose target was left modified.
        let dir = d.path().join(".loom/txn/crashed");
        std::fs::create_dir_all(dir.join("backup")).unwrap();
        std::fs::write(dir.join("backup/0.bak"), "original\n").unwrap();
        std::fs::write(d.path().join("a.txt"), "half written\n").unwrap();
        let j = serde_json::json!({
            "event": "apply", "index": 0, "rel": "a.txt",
            "backup": dir.join("backup/0.bak").to_string_lossy(), "existed": true
        });
        std::fs::write(dir.join("journal.jsonl"), format!("{j}\n")).unwrap();

        let r = recover_session(&l, d.path(), &s).unwrap();
        assert_eq!(r.rolled_back, vec!["crashed".to_string()]);
        assert_eq!(
            std::fs::read_to_string(d.path().join("a.txt")).unwrap(),
            "original\n"
        );
    }

    #[test]
    fn progress_is_rebuilt_from_completed_steps_only() {
        let d = repo();
        let l = layout(d.path());
        let s = SessionId::from("s3");
        let log = SessionLog::new(l.session_events(s.as_str()));
        log.append(&Event::new(1, s.clone(), EventKind::StepEnd, payload::step_end("step-a", "completed", 1.0, "h1")))
            .unwrap();
        log.append(&Event::new(2, s.clone(), EventKind::StepEnd, payload::step_end("step-b", "verify_failed", 1.0, "")))
            .unwrap();
        log.append(&Event::new(3, s.clone(), EventKind::StepEnd, payload::step_end("step-c", "completed", 1.0, "h3")))
            .unwrap();

        let r = recover_session(&l, d.path(), &s).unwrap();
        assert_eq!(r.progress.completed_count(), 2);
        assert!(r.progress.completed.contains_key("step-a"));
        assert!(!r.progress.completed.contains_key("step-b"));
        assert!(r.progress.completed.contains_key("step-c"));
    }

    #[test]
    fn running_session_is_marked_interrupted_after_a_crash() {
        let d = repo();
        let l = layout(d.path());
        let s = SessionId::from("s4");
        let db = Db::open(l.memory_db()).unwrap();
        db.insert_session(&session_row("s4", d.path())).unwrap();
        drop(db);

        let r = recover_session(&l, d.path(), &s).unwrap();
        assert!(!r.clean_end);
        let db = Db::open(l.memory_db()).unwrap();
        assert_eq!(db.get_session(&s).unwrap().unwrap().status, "interrupted");
    }

    #[test]
    fn clean_end_is_detected_and_status_is_left_alone() {
        let d = repo();
        let l = layout(d.path());
        let s = SessionId::from("s5");
        let db = Db::open(l.memory_db()).unwrap();
        let mut row = session_row("s5", d.path());
        row.status = "completed".into();
        db.insert_session(&row).unwrap();
        drop(db);
        let log = SessionLog::new(l.session_events(s.as_str()));
        log.append(&Event::new(1, s.clone(), EventKind::SessionEnd, serde_json::json!({})))
            .unwrap();

        let r = recover_session(&l, d.path(), &s).unwrap();
        assert!(r.clean_end);
        let db = Db::open(l.memory_db()).unwrap();
        assert_eq!(db.get_session(&s).unwrap().unwrap().status, "completed");
    }

    #[test]
    fn events_since_checkpoint_filters_by_seq() {
        let s = SessionId::from("s");
        let events = vec![
            Event::new(1, s.clone(), EventKind::SessionStart, serde_json::json!({})),
            Event::new(2, s.clone(), EventKind::StepStart, serde_json::json!({})),
            Event::new(3, s.clone(), EventKind::StepEnd, serde_json::json!({})),
        ];
        let after = events_since_checkpoint(&events, 1);
        assert_eq!(after.len(), 2);
        assert_eq!(after[0].seq, 2);
    }

    use std::io::Write as _;
}
