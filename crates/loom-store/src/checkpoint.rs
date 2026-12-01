use serde::{Deserialize, Serialize};

use loom_core::ids::{CheckpointId, SessionId};
use loom_core::util::now_rfc3339;

/// Recovery snapshot (FR-45): git reference + transaction directory + the
/// event sequence it corresponds to.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Checkpoint {
    pub id: CheckpointId,
    pub session_id: SessionId,
    pub seq: u64,
    pub git_ref: String,
    pub txn_dir: String,
    pub created_at: String,
}

impl Checkpoint {
    pub fn new(session_id: SessionId, seq: u64, git_ref: impl Into<String>, txn_dir: impl Into<String>) -> Self {
        Self {
            id: CheckpointId::new(),
            session_id,
            seq,
            git_ref: git_ref.into(),
            txn_dir: txn_dir.into(),
            created_at: now_rfc3339(),
        }
    }
}
