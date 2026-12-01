//! Fixed on-disk layout (table 23).
//!
//! Everything intermediate lives under `<repo>/.loom`. Deleting that directory
//! is a complete cleanup; nothing is scattered elsewhere.

use std::path::{Path, PathBuf};

use loom_core::LoomResult;

#[derive(Debug, Clone)]
pub struct LoomLayout {
    pub root: PathBuf,
}

impl LoomLayout {
    pub fn new(repo_root: impl AsRef<Path>) -> Self {
        Self { root: repo_root.as_ref().join(".loom") }
    }

    pub fn from_loom_dir(dir: impl Into<PathBuf>) -> Self {
        Self { root: dir.into() }
    }

    pub fn ensure(&self) -> LoomResult<()> {
        for d in [self.root.clone(), self.index_dir(), self.sessions_dir(), self.txn_root(), self.cache_dir()] {
            std::fs::create_dir_all(&d)?;
        }
        Ok(())
    }

    pub fn exists(&self) -> bool {
        self.root.is_dir()
    }

    pub fn config(&self) -> PathBuf {
        self.root.join("config.toml")
    }

    pub fn index_dir(&self) -> PathBuf {
        self.root.join("index")
    }

    pub fn index_file(&self) -> PathBuf {
        self.index_dir().join("symbols.json")
    }

    pub fn sessions_dir(&self) -> PathBuf {
        self.root.join("sessions")
    }

    pub fn session_dir(&self, id: &str) -> PathBuf {
        self.sessions_dir().join(id)
    }

    pub fn session_events(&self, id: &str) -> PathBuf {
        self.session_dir(id).join("events.jsonl")
    }

    pub fn session_trace(&self, id: &str) -> PathBuf {
        self.session_dir(id).join("trace.jsonl")
    }

    pub fn session_report(&self, id: &str) -> PathBuf {
        self.session_dir(id).join("report.md")
    }

    pub fn txn_root(&self) -> PathBuf {
        self.root.join("txn")
    }

    pub fn txn_dir(&self, id: &str) -> PathBuf {
        self.txn_root().join(id)
    }

    pub fn memory_db(&self) -> PathBuf {
        self.root.join("memory.db")
    }

    pub fn audit_log(&self) -> PathBuf {
        self.root.join("audit.log")
    }

    pub fn cache_dir(&self) -> PathBuf {
        self.root.join("cache")
    }

    pub fn capability_cache(&self) -> PathBuf {
        self.cache_dir().join("capabilities.json")
    }

    pub fn accept_dir(&self) -> PathBuf {
        self.root.join("accept")
    }

    pub fn global_dir() -> PathBuf {
        dirs::home_dir().unwrap_or_else(|| PathBuf::from(".")).join(".loom")
    }

    /// Removes everything except the config file, which is user-authored.
    pub fn purge_generated(&self) -> LoomResult<()> {
        for d in [self.index_dir(), self.sessions_dir(), self.txn_root(), self.cache_dir(), self.accept_dir()] {
            if d.exists() {
                std::fs::remove_dir_all(&d)?;
            }
        }
        let db = self.memory_db();
        if db.exists() {
            std::fs::remove_file(db)?;
        }
        Ok(())
    }
}

/// Where the model cache metadata lives (global, not per-repo).
pub fn global_loom_dir() -> PathBuf {
    LoomLayout::global_dir()
}
