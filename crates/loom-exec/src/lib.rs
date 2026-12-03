//! Execution kernel (FR-25..FR-31, FR-43..FR-48).
//!
//! The layering inside this crate mirrors the safety story:
//!   plan      — nothing runs without a validated plan
//!   sandbox   — path allowlist + three-state command policy
//!   patch     — unified diff with drift detection, never fuzzy
//!   txn       — staged writes, atomic replace, journaled rollback
//!   checkpoint— git refs under refs/loom/*, never the user's branch
//!   verify    — at most three repair rounds, then diagnose and stop
//!   tools     — registry; a new tool is one descriptor + one registration
//!   runner    — the loop that ties the above together

pub mod browser;
pub mod mcp;
pub mod checkpoint;
pub mod patch;
pub mod planner;
pub mod runner;
pub mod sandbox;
pub mod tools;
pub mod txn;
pub mod verify;

pub use checkpoint::GitCheckpoint;
pub use patch::{apply_patch, PatchError, PatchSet};
pub use planner::{PlanDraft, PlanGate, PlanVerdict, Planner};
pub use runner::{
    CostLedger, SessionProgress, StepOutcome, StepRunner, StepStatus, StepWorker, TurnReport,
};
pub use sandbox::{
    execute_env, run_command, run_for_plan, CommandPolicy, ExecOutcome, PathPolicy,
};
pub use tools::{
    ApprovalRequest, Approver, SideEffect, Tool, ToolContext, ToolMeta, ToolOutput, ToolRegistry,
};
pub use txn::Transaction;
pub use verify::{Diagnosis, VerifyReport, Verifier};
