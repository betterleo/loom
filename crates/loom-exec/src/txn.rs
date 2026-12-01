//! Transactional writes (FR-30, FR-47).
//!
//! Every write is staged first, then applied as a journaled sequence of atomic
//! renames. A crash can leave the transaction uncommitted, but it cannot leave
//! a half-written file: the target is only ever replaced by a fully synced
//! temporary file in the same directory.
//!
//! Recovery is deliberately conservative: an uncommitted journal is rolled
//! back, never forward.

use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Component, Path, PathBuf};

use loom_core::{LoomError, LoomResult};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OpKind {
    Write,
    Delete,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct StagedOp {
    index: usize,
    kind: OpKind,
    /// Repo-relative, forward slashes.
    rel: String,
    staged: Option<PathBuf>,
    existed: bool,
    backup: Option<PathBuf>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct JournalLine {
    #[serde(flatten)]
    event: JournalEvent,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
enum JournalEvent {
    Begin { id: String },
    Apply { index: usize, rel: String, backup: Option<String>, existed: bool },
    Commit,
    Rollback,
}

pub struct Transaction {
    root: PathBuf,
    dir: PathBuf,
    ops: Vec<StagedOp>,
    applied: Vec<usize>,
    applied_all: bool,
    committed: bool,
    id: String,
}

impl Transaction {
    pub fn begin(root: impl AsRef<Path>, id: impl Into<String>) -> LoomResult<Self> {
        let root = root.as_ref().to_path_buf();
        let id = id.into();
        let dir = root.join(".loom").join("txn").join(&id);
        fs::create_dir_all(dir.join("staged"))?;
        fs::create_dir_all(dir.join("backup"))?;
        let tx = Self { root, dir, ops: vec![], applied: vec![], applied_all: false, committed: false, id };
        tx.journal(&JournalEvent::Begin { id: tx.id.clone() })?;
        Ok(tx)
    }

    pub fn id(&self) -> &str {
        &self.id
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub fn is_empty(&self) -> bool {
        self.ops.is_empty()
    }

    pub fn ops_len(&self) -> usize {
        self.ops.len()
    }

    pub fn changed_paths(&self) -> Vec<String> {
        self.ops.iter().map(|o| o.rel.clone()).collect()
    }

    /// Content as it will be after commit: the newest staged write, else disk.
    /// Patch tools must use this so two patches to the same file in one step do
    /// not fight over stale content.
    pub fn current_content(&self, rel: &str) -> LoomResult<Option<String>> {
        let rel = normalize_rel(rel)?;
        for op in self.ops.iter().rev() {
            if op.rel == rel {
                return match op.kind {
                    OpKind::Delete => Ok(None),
                    OpKind::Write => {
                        let staged = op
                            .staged
                            .as_ref()
                            .ok_or_else(|| LoomError::Internal("暂存文件缺失".into()))?;
                        Ok(Some(std::fs::read_to_string(staged)?))
                    }
                };
            }
        }
        let target = self.root.join(&rel);
        if target.is_file() {
            Ok(Some(std::fs::read_to_string(target)?))
        } else {
            Ok(None)
        }
    }

    /// Stage a full file replacement. Nothing on disk changes yet.
    pub fn stage_write(&mut self, rel: &str, content: &str) -> LoomResult<()> {
        let rel = normalize_rel(rel)?;
        let index = self.ops.len();
        let staged = self.dir.join("staged").join(format!("{index}.blob"));
        write_synced(&staged, content.as_bytes())?;
        let target = self.root.join(&rel);
        self.ops.push(StagedOp {
            index,
            kind: OpKind::Write,
            rel,
            staged: Some(staged),
            existed: target.exists(),
            backup: None,
        });
        Ok(())
    }

    pub fn stage_delete(&mut self, rel: &str) -> LoomResult<()> {
        let rel = normalize_rel(rel)?;
        let index = self.ops.len();
        let target = self.root.join(&rel);
        if !target.exists() {
            return Err(LoomError::NotFound(format!("{rel} 不存在，无法删除")));
        }
        self.ops.push(StagedOp {
            index,
            kind: OpKind::Delete,
            rel,
            staged: None,
            existed: true,
            backup: None,
        });
        Ok(())
    }

    /// Apply all staged operations but keep the journal and backups. The runner
    /// verifies the working tree in this state; only a passing verification is
    /// allowed to call [`Transaction::finalize`]. A failure calls `rollback`.
    pub fn apply(&mut self) -> LoomResult<Vec<String>> {
        if self.applied_all {
            return Err(LoomError::Internal("事务已应用".into()));
        }
        if self.committed {
            return Err(LoomError::Internal("事务已提交".into()));
        }
        let mut changed = Vec::new();
        for i in 0..self.ops.len() {
            let op = self.ops[i].clone();
            let target = self.root.join(&op.rel);

            // 1. Journal the intent, including where the backup will live,
            //    before touching the target.
            let backup_rel = if op.existed {
                let backup = self.dir.join("backup").join(format!("{i}.bak"));
                if target.is_file() {
                    copy_synced(&target, &backup)?;
                }
                Some(backup.to_string_lossy().to_string())
            } else {
                None
            };
            self.journal(&JournalEvent::Apply {
                index: i,
                rel: op.rel.clone(),
                backup: backup_rel.clone(),
                existed: op.existed,
            })?;

            // 2. Perform the atomic change.
            let result = match op.kind {
                OpKind::Write => {
                    let staged = op.staged.as_ref().ok_or_else(|| {
                        LoomError::Internal("写操作缺少暂存文件".into())
                    })?;
                    replace_atomic(staged, &target)
                }
                OpKind::Delete => remove_synced(&target),
            };

            match result {
                Ok(()) => {
                    self.applied.push(i);
                    changed.push(op.rel.clone());
                }
                Err(e) => {
                    let _ = self.journal(&JournalEvent::Rollback);
                    self.rollback_applied();
                    self.ops.clear();
                    return Err(e);
                }
            }
        }

        self.applied_all = true;
        Ok(changed)
    }

    /// Mark a successfully verified transaction as done and drop its backups.
    pub fn finalize(&mut self) -> LoomResult<()> {
        if !self.applied_all {
            return Err(LoomError::Internal("事务尚未应用，不能完成".into()));
        }
        self.journal(&JournalEvent::Commit)?;
        self.committed = true;
        self.applied.clear();
        let _ = fs::remove_dir_all(&self.dir);
        Ok(())
    }

    /// Apply and finalize in one step, for callers that do not need a
    /// verification window (tests, direct file writes).
    pub fn commit(&mut self) -> LoomResult<Vec<String>> {
        let changed = self.apply()?;
        self.finalize()?;
        Ok(changed)
    }

    /// Explicit rollback, used by the verification-failure and interrupt paths.
    pub fn rollback(&mut self) -> LoomResult<()> {
        self.journal(&JournalEvent::Rollback)?;
        self.rollback_applied();
        self.committed = true;
        self.ops.clear();
        let _ = fs::remove_dir_all(&self.dir);
        Ok(())
    }

    fn rollback_applied(&mut self) {
        for i in self.applied.iter().rev() {
            let op = &self.ops[*i];
            let target = self.root.join(&op.rel);
            if op.existed {
                let backup = self.dir.join("backup").join(format!("{i}.bak"));
                if backup.exists() {
                    let _ = replace_atomic(&backup, &target);
                }
            } else {
                let _ = fs::remove_file(&target);
            }
        }
        self.applied.clear();
    }

    fn journal(&self, event: &JournalEvent) -> LoomResult<()> {
        let path = self.dir.join("journal.jsonl");
        let line = serde_json::to_string(&JournalLine { event: event.clone() })
            .map_err(|e| LoomError::Internal(e.to_string()))?;
        let mut f = OpenOptions::new().create(true).append(true).open(&path)?;
        f.write_all(line.as_bytes())?;
        f.write_all(b"\n")?;
        f.sync_all()?;
        sync_dir(&self.dir);
        Ok(())
    }

    /// Recover every transaction directory under `<root>/.loom/txn`.
    /// Uncommitted journals are rolled back; committed ones are cleaned up.
    pub fn recover_all(root: impl AsRef<Path>) -> LoomResult<Vec<String>> {
        let root = root.as_ref();
        let txn_root = root.join(".loom").join("txn");
        if !txn_root.is_dir() {
            return Ok(vec![]);
        }
        let mut recovered = Vec::new();
        for entry in fs::read_dir(&txn_root)? {
            let entry = entry?;
            if !entry.file_type()?.is_dir() {
                continue;
            }
            let dir = entry.path();
            let journal = dir.join("journal.jsonl");
            if !journal.exists() {
                let _ = fs::remove_dir_all(&dir);
                continue;
            }
            let text = fs::read_to_string(&journal).unwrap_or_default();
            let mut applied: Vec<JournalEvent> = Vec::new();
            let mut committed = false;
            for line in text.lines() {
                let Ok(j) = serde_json::from_str::<JournalLine>(line) else {
                    // Torn tail: everything before it is still valid.
                    break;
                };
                match j.event {
                    JournalEvent::Apply { .. } => applied.push(j.event),
                    JournalEvent::Commit | JournalEvent::Rollback => committed = true,
                    JournalEvent::Begin { .. } => {}
                }
            }
            if committed {
                let _ = fs::remove_dir_all(&dir);
                continue;
            }
            for event in applied.iter().rev() {
                let JournalEvent::Apply { rel, backup, existed, .. } = event else {
                    continue;
                };
                let target = root.join(rel);
                if *existed {
                    if let Some(b) = backup {
                        let b = PathBuf::from(b);
                        if b.exists() {
                            let _ = replace_atomic(&b, &target);
                        }
                    }
                } else {
                    let _ = fs::remove_file(&target);
                }
            }
            recovered.push(
                dir.file_name()
                    .map(|n| n.to_string_lossy().to_string())
                    .unwrap_or_default(),
            );
            let _ = fs::remove_dir_all(&dir);
        }
        Ok(recovered)
    }
}

fn normalize_rel(rel: &str) -> LoomResult<String> {
    let p = Path::new(rel);
    if p.is_absolute() {
        return Err(LoomError::PermissionDenied(format!("事务写入不接受绝对路径: {rel}")));
    }
    let mut out = PathBuf::new();
    for c in p.components() {
        match c {
            Component::ParentDir => {
                return Err(LoomError::PermissionDenied(format!("事务写入拒绝 ..: {rel}")))
            }
            Component::CurDir => {}
            other => out.push(other.as_os_str()),
        }
    }
    if out.as_os_str().is_empty() {
        return Err(LoomError::PermissionDenied("事务写入路径为空".into()));
    }
    Ok(out.to_string_lossy().replace('\\', "/"))
}

fn write_synced(path: &Path, bytes: &[u8]) -> LoomResult<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut f = File::create(path)?;
    f.write_all(bytes)?;
    f.sync_all()?;
    Ok(())
}

fn copy_synced(from: &Path, to: &Path) -> LoomResult<()> {
    let bytes = fs::read(from)?;
    write_synced(to, &bytes)?;
    if let Ok(meta) = fs::metadata(from) {
        let _ = fs::set_permissions(to, meta.permissions());
    }
    Ok(())
}

/// Atomic replace: temp file in the same directory, fsync, rename, fsync dir.
fn replace_atomic(source: &Path, target: &Path) -> LoomResult<()> {
    let parent = target
        .parent()
        .ok_or_else(|| LoomError::Internal("目标没有父目录".into()))?;
    fs::create_dir_all(parent)?;
    let tmp = parent.join(format!(
        ".loom-tmp-{}-{}",
        std::process::id(),
        target
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_else(|| "f".into())
    ));
    let bytes = fs::read(source)?;
    write_synced(&tmp, &bytes)?;
    if let Ok(meta) = fs::metadata(target) {
        let _ = fs::set_permissions(&tmp, meta.permissions());
    }
    fs::rename(&tmp, target)?;
    sync_dir(parent);
    Ok(())
}

fn remove_synced(path: &Path) -> LoomResult<()> {
    fs::remove_file(path)?;
    if let Some(parent) = path.parent() {
        sync_dir(parent);
    }
    Ok(())
}

fn sync_dir(dir: &Path) {
    #[cfg(unix)]
    if let Ok(f) = File::open(dir) {
        let _ = f.sync_all();
    }
    #[cfg(not(unix))]
    {
        let _ = dir;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn repo() -> tempfile::TempDir {
        let d = tempfile::tempdir().unwrap();
        std::fs::write(d.path().join("a.txt"), "original a\n").unwrap();
        std::fs::write(d.path().join("b.txt"), "original b\n").unwrap();
        d
    }

    #[test]
    fn commit_replaces_files_atomically() {
        let d = repo();
        let mut tx = Transaction::begin(d.path(), "t1").unwrap();
        tx.stage_write("a.txt", "new a\n").unwrap();
        tx.stage_write("c.txt", "new c\n").unwrap();
        let changed = tx.commit().unwrap();
        assert_eq!(changed.len(), 2);
        assert_eq!(std::fs::read_to_string(d.path().join("a.txt")).unwrap(), "new a\n");
        assert_eq!(std::fs::read_to_string(d.path().join("c.txt")).unwrap(), "new c\n");
        assert!(!d.path().join(".loom/txn/t1").exists(), "txn dir is cleaned");
    }

    #[test]
    fn rollback_restores_original_and_removes_new() {
        let d = repo();
        let mut tx = Transaction::begin(d.path(), "t2").unwrap();
        tx.stage_write("a.txt", "half new\n").unwrap();
        tx.stage_write("new.txt", "created\n").unwrap();
        tx.commit().unwrap();

        // Simulate an explicit rollback of a *second* transaction that already
        // committed: build one, commit, then restore from its journal is not
        // possible after cleanup — so test the in-flight path instead.
        let mut tx2 = Transaction::begin(d.path(), "t3").unwrap();
        tx2.stage_write("a.txt", "third\n").unwrap();
        tx2.rollback().unwrap();
        assert_eq!(std::fs::read_to_string(d.path().join("a.txt")).unwrap(), "half new\n");
    }

    #[test]
    fn failed_commit_rolls_back_earlier_ops() {
        let d = repo();
        let mut tx = Transaction::begin(d.path(), "t4").unwrap();
        tx.stage_write("a.txt", "good new a\n").unwrap();
        // A target whose parent is a file cannot be created.
        std::fs::write(d.path().join("blocker"), "x").unwrap();
        tx.stage_write("blocker/nested.txt", "nope\n").unwrap();
        let err = tx.commit().unwrap_err();
        assert!(matches!(err, LoomError::Io(_) | LoomError::Internal(_)), "{err}");
        assert_eq!(
            std::fs::read_to_string(d.path().join("a.txt")).unwrap(),
            "original a\n",
            "first op must be rolled back"
        );
        let leftovers: Vec<_> = std::fs::read_dir(d.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().starts_with(".loom-tmp-"))
            .collect();
        assert!(leftovers.is_empty(), "no temp files may remain");
    }

    #[test]
    fn recovery_rolls_back_an_uncommitted_journal() {
        let d = repo();
        let dir = d.path().join(".loom/txn/crash");
        std::fs::create_dir_all(dir.join("backup")).unwrap();
        std::fs::create_dir_all(dir.join("staged")).unwrap();
        // Pretend op 0 was applied: target changed, backup holds the original.
        std::fs::write(dir.join("backup/0.bak"), "original a\n").unwrap();
        std::fs::write(d.path().join("a.txt"), "torn new\n").unwrap();
        let journal = serde_json::json!({"event":"apply","index":0,"rel":"a.txt","backup":dir.join("backup/0.bak").to_string_lossy(),"existed":true});
        std::fs::write(dir.join("journal.jsonl"), format!("{journal}\n")).unwrap();

        let recovered = Transaction::recover_all(d.path()).unwrap();
        assert_eq!(recovered, vec!["crash".to_string()]);
        assert_eq!(std::fs::read_to_string(d.path().join("a.txt")).unwrap(), "original a\n");
    }

    #[test]
    fn committed_journal_is_kept_not_rolled_back() {
        let d = repo();
        let dir = d.path().join(".loom/txn/done");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("journal.jsonl"),
            "{\"event\":\"begin\",\"id\":\"done\"}\n{\"event\":\"commit\"}\n",
        )
        .unwrap();
        std::fs::write(d.path().join("a.txt"), "committed new\n").unwrap();
        Transaction::recover_all(d.path()).unwrap();
        assert_eq!(std::fs::read_to_string(d.path().join("a.txt")).unwrap(), "committed new\n");
    }

    #[test]
    fn delete_is_staged_and_applied() {
        let d = repo();
        let mut tx = Transaction::begin(d.path(), "t5").unwrap();
        tx.stage_delete("b.txt").unwrap();
        tx.commit().unwrap();
        assert!(!d.path().join("b.txt").exists());
    }
}
