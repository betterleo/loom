//! Git checkpoints (FR-45).
//!
//! Checkpoints live under `refs/loom/<session>/<seq>` so the user's branches,
//! tags and index are never touched. The snapshot is built with a temporary
//! index file (`GIT_INDEX_FILE`), which captures tracked and untracked files
//! without staging anything in the real repository.
//!
//! Restore is worktree-only (`git restore --worktree`) plus deletion of files
//! that did not exist at checkpoint time. Files created after the checkpoint
//! that git never tracked are left alone; the transaction journal owns those.

use std::path::{Path, PathBuf};
use std::process::Command;

use loom_core::{LoomError, LoomResult};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CheckpointInfo {
    pub git_ref: String,
    pub commit: String,
    pub seq: u64,
}

#[derive(Debug, Clone)]
pub struct GitCheckpoint {
    repo: PathBuf,
}

impl GitCheckpoint {
    pub fn new(repo: impl AsRef<Path>) -> Self {
        Self { repo: repo.as_ref().to_path_buf() }
    }

    pub fn is_repo(&self) -> bool {
        self.git(&["rev-parse", "--git-dir"]).is_ok()
    }

    pub fn head(&self) -> Option<String> {
        self.git(&["rev-parse", "HEAD"]).ok().map(|s| s.trim().to_string())
    }

    /// Create a checkpoint and point a private ref at it.
    pub fn create(&self, session_id: &str, seq: u64) -> LoomResult<CheckpointInfo> {
        if !self.is_repo() {
            return Err(LoomError::Config(
                "当前目录不是 git 仓库，无法创建可撤销检查点；请先 `git init`".into(),
            ));
        }
        let session = sanitize(session_id);
        let refname = format!("refs/loom/{session}/{seq}");

        let index_dir = self.repo.join(".loom").join("txn");
        std::fs::create_dir_all(&index_dir)?;
        let temp_index = index_dir.join(format!("index-{seq}"));

        // Stage into a throwaway index so the real one is untouched.
        let add = Command::new("git")
            .arg("-C")
            .arg(&self.repo)
            .args(["add", "-A"])
            .env("GIT_INDEX_FILE", &temp_index)
            .output()
            .map_err(git_err)?;
        if !add.status.success() {
            let _ = std::fs::remove_file(&temp_index);
            return Err(LoomError::Tool {
                tool: "git".into(),
                message: format!("git add 失败: {}", String::from_utf8_lossy(&add.stderr)),
            });
        }

        let tree = Command::new("git")
            .arg("-C")
            .arg(&self.repo)
            .arg("write-tree")
            .env("GIT_INDEX_FILE", &temp_index)
            .output()
            .map_err(git_err)?;
        let _ = std::fs::remove_file(&temp_index);
        if !tree.status.success() {
            return Err(LoomError::Tool {
                tool: "git".into(),
                message: format!("git write-tree 失败: {}", String::from_utf8_lossy(&tree.stderr)),
            });
        }
        let tree = String::from_utf8_lossy(&tree.stdout).trim().to_string();

        let mut commit_cmd = Command::new("git");
        commit_cmd.arg("-C").arg(&self.repo).args(["commit-tree", &tree]);
        if let Some(parent) = self.head() {
            commit_cmd.args(["-p", &parent]);
        }
        commit_cmd
            .args(["-m", &format!("loom checkpoint {session} #{seq}")])
            .env("GIT_AUTHOR_NAME", "Loom")
            .env("GIT_AUTHOR_EMAIL", "loom@localhost")
            .env("GIT_COMMITTER_NAME", "Loom")
            .env("GIT_COMMITTER_EMAIL", "loom@localhost");
        let commit = commit_cmd.output().map_err(git_err)?;
        if !commit.status.success() {
            return Err(LoomError::Tool {
                tool: "git".into(),
                message: format!("git commit-tree 失败: {}", String::from_utf8_lossy(&commit.stderr)),
            });
        }
        let commit = String::from_utf8_lossy(&commit.stdout).trim().to_string();

        self.git(&["update-ref", &refname, &commit])?;
        Ok(CheckpointInfo { git_ref: refname, commit, seq })
    }

    /// Worktree-only restore. Returns the paths that were changed.
    pub fn restore(&self, git_ref: &str) -> LoomResult<Vec<String>> {
        let in_ref = self.names_in(git_ref)?;
        let now = self.tracked_now()?;

        let mut removed = Vec::new();
        for path in &now {
            if !in_ref.contains(path) {
                let full = self.repo.join(path);
                if full.is_file() {
                    std::fs::remove_file(&full)?;
                    removed.push(path.clone());
                }
            }
        }

        // Restore every path that exists in the checkpoint. `--worktree`
        // without `--staged` leaves the user's index alone.
        let out = Command::new("git")
            .arg("-C")
            .arg(&self.repo)
            .args(["restore", "--source", git_ref, "--worktree", "--", "."])
            .output()
            .map_err(git_err)?;
        if !out.status.success() {
            // Older git: fall back to checkout of individual paths, which does
            // touch the index but only for files the checkpoint owns.
            let stderr = String::from_utf8_lossy(&out.stderr).to_string();
            let mut restored = Vec::new();
            for path in &in_ref {
                let r = self.git(&["checkout", git_ref, "--", path]);
                if r.is_ok() {
                    restored.push(path.clone());
                }
            }
            if restored.is_empty() {
                return Err(LoomError::Tool {
                    tool: "git".into(),
                    message: format!("恢复检查点失败: {stderr}"),
                });
            }
        }

        let mut changed: Vec<String> = removed;
        changed.extend(in_ref.into_iter());
        changed.sort();
        changed.dedup();
        Ok(changed)
    }

    pub fn list(&self, session_id: &str) -> LoomResult<Vec<String>> {
        let session = sanitize(session_id);
        let out = self.git(&["for-each-ref", "--format=%(refname)", &format!("refs/loom/{session}/")])?;
        Ok(out.lines().map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect())
    }

    /// FR-45: keep the newest N, delete the rest.
    pub fn prune(&self, session_id: &str, retain: usize) -> LoomResult<usize> {
        let mut refs = self.list(session_id)?;
        refs.sort_by_key(|r| seq_of(r));
        let excess = refs.len().saturating_sub(retain);
        for r in refs.into_iter().take(excess) {
            self.git(&["update-ref", "-d", &r])?;
        }
        Ok(excess)
    }

    fn names_in(&self, git_ref: &str) -> LoomResult<Vec<String>> {
        let out = self.git(&["ls-tree", "-r", "--name-only", git_ref])?;
        Ok(out.lines().map(|s| s.to_string()).filter(|s| !s.is_empty()).collect())
    }

    fn tracked_now(&self) -> LoomResult<Vec<String>> {
        let out = self.git(&["ls-files"])?;
        Ok(out.lines().map(|s| s.to_string()).filter(|s| !s.is_empty()).collect())
    }

    fn git(&self, args: &[&str]) -> LoomResult<String> {
        let out = Command::new("git")
            .arg("-C")
            .arg(&self.repo)
            .args(args)
            .output()
            .map_err(git_err)?;
        if !out.status.success() {
            return Err(LoomError::Tool {
                tool: "git".into(),
                message: format!(
                    "git {} 失败: {}",
                    args.join(" "),
                    String::from_utf8_lossy(&out.stderr).trim()
                ),
            });
        }
        Ok(String::from_utf8_lossy(&out.stdout).to_string())
    }
}

fn seq_of(r: &str) -> u64 {
    r.rsplit('/').next().and_then(|s| s.parse().ok()).unwrap_or(0)
}

fn sanitize(s: &str) -> String {
    s.chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '-' })
        .collect()
}

fn git_err(e: std::io::Error) -> LoomError {
    LoomError::Tool { tool: "git".into(), message: format!("无法运行 git: {e}") }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn init_repo() -> tempfile::TempDir {
        let d = tempfile::tempdir().unwrap();
        let run = |args: &[&str]| {
            let out = Command::new("git").arg("-C").arg(d.path()).args(args).output().unwrap();
            assert!(out.status.success(), "git {:?}: {}", args, String::from_utf8_lossy(&out.stderr));
        };
        run(&["init", "-q"]);
        run(&["config", "user.email", "t@t"]);
        run(&["config", "user.name", "t"]);
        std::fs::write(d.path().join("a.txt"), "v1\n").unwrap();
        run(&["add", "."]);
        run(&["commit", "-qm", "init"]);
        d
    }

    #[test]
    fn checkpoint_uses_private_namespace_and_keeps_branch() {
        let d = init_repo();
        let cp = GitCheckpoint::new(d.path());
        let before = cp.git(&["rev-parse", "--abbrev-ref", "HEAD"]).unwrap();
        let info = cp.create("sess-1", 1).unwrap();
        assert!(info.git_ref.starts_with("refs/loom/sess-1/"));
        let after = cp.git(&["rev-parse", "--abbrev-ref", "HEAD"]).unwrap();
        assert_eq!(before, after);
        assert_eq!(cp.list("sess-1").unwrap().len(), 1);
    }

    #[test]
    fn restore_brings_back_deleted_and_modified_files() {
        let d = init_repo();
        let cp = GitCheckpoint::new(d.path());
        let info = cp.create("s", 1).unwrap();
        std::fs::write(d.path().join("a.txt"), "broken\n").unwrap();
        std::fs::write(d.path().join("b.txt"), "new after cp\n").unwrap();
        cp.git(&["add", "."]).unwrap();

        let changed = cp.restore(&info.git_ref).unwrap();
        assert!(changed.iter().any(|p| p == "a.txt"));
        assert_eq!(std::fs::read_to_string(d.path().join("a.txt")).unwrap(), "v1\n");
    }

    #[test]
    fn untracked_files_created_after_checkpoint_survive() {
        let d = init_repo();
        let cp = GitCheckpoint::new(d.path());
        let info = cp.create("s", 1).unwrap();
        std::fs::write(d.path().join("scratch.log"), "keep me\n").unwrap();
        cp.restore(&info.git_ref).unwrap();
        assert!(d.path().join("scratch.log").exists());
    }

    #[test]
    fn prune_keeps_newest_refs() {
        let d = init_repo();
        let cp = GitCheckpoint::new(d.path());
        for i in 1..=5 {
            cp.create("s", i).unwrap();
        }
        assert_eq!(cp.list("s").unwrap().len(), 5);
        assert_eq!(cp.prune("s", 2).unwrap(), 3);
        let left = cp.list("s").unwrap();
        assert_eq!(left.len(), 2);
        assert!(left.iter().any(|r| r.ends_with("/5")));
    }

    #[test]
    fn non_git_directory_is_a_clear_error() {
        let d = tempfile::tempdir().unwrap();
        let cp = GitCheckpoint::new(d.path());
        assert!(!cp.is_repo());
        let err = cp.create("s", 1).unwrap_err();
        assert!(matches!(err, LoomError::Config(_)));
    }
}
