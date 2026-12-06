//! Event sourcing (FR-44, table 25).
//!
//! Append-only. Events are never updated; any state change is a new event.
//! `seq` is monotonic *per session* and is the sole recovery anchor — a global
//! autoincrement would misplace recovery across concurrent sessions.

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::ids::SessionId;
use crate::util::now_rfc3339;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum EventKind {
    #[serde(rename = "session.start")]
    SessionStart,
    #[serde(rename = "context.assembled")]
    ContextAssembled,
    #[serde(rename = "plan.created")]
    PlanCreated,
    #[serde(rename = "step.start")]
    StepStart,
    #[serde(rename = "step.end")]
    StepEnd,
    #[serde(rename = "tool.call")]
    ToolCall,
    #[serde(rename = "tool.result")]
    ToolResult,
    #[serde(rename = "verify.run")]
    VerifyRun,
    #[serde(rename = "checkpoint")]
    Checkpoint,
    #[serde(rename = "interrupt")]
    Interrupt,
    #[serde(rename = "resume")]
    Resume,
    #[serde(rename = "cost.update")]
    CostUpdate,
    #[serde(rename = "accept.run")]
    AcceptRun,
    #[serde(rename = "accept.result")]
    AcceptResult,
    #[serde(rename = "session.end")]
    SessionEnd,
    #[serde(rename = "trust.changed")]
    TrustChanged,
    #[serde(rename = "permission.denied")]
    PermissionDenied,
    #[serde(rename = "dangerous.command")]
    DangerousCommand,
    #[serde(rename = "rollback")]
    Rollback,
    #[serde(rename = "agent.spawn")]
    AgentSpawn,
    #[serde(rename = "agent.result")]
    AgentResult,
    #[serde(rename = "memory.write")]
    MemoryWrite,
    #[serde(rename = "index.update")]
    IndexUpdate,
}

impl EventKind {
    pub fn as_str(self) -> &'static str {
        match self {
            EventKind::SessionStart => "session.start",
            EventKind::ContextAssembled => "context.assembled",
            EventKind::PlanCreated => "plan.created",
            EventKind::StepStart => "step.start",
            EventKind::StepEnd => "step.end",
            EventKind::ToolCall => "tool.call",
            EventKind::ToolResult => "tool.result",
            EventKind::VerifyRun => "verify.run",
            EventKind::Checkpoint => "checkpoint",
            EventKind::Interrupt => "interrupt",
            EventKind::Resume => "resume",
            EventKind::CostUpdate => "cost.update",
            EventKind::AcceptRun => "accept.run",
            EventKind::AcceptResult => "accept.result",
            EventKind::SessionEnd => "session.end",
            EventKind::TrustChanged => "trust.changed",
            EventKind::PermissionDenied => "permission.denied",
            EventKind::DangerousCommand => "dangerous.command",
            EventKind::Rollback => "rollback",
            EventKind::AgentSpawn => "agent.spawn",
            EventKind::AgentResult => "agent.result",
            EventKind::MemoryWrite => "memory.write",
            EventKind::IndexUpdate => "index.update",
        }
    }

    /// Audit-visible kinds (FR-62). These are always recorded and cannot be
    /// switched off.
    pub fn is_audit_critical(self) -> bool {
        matches!(
            self,
            EventKind::TrustChanged
                | EventKind::PermissionDenied
                | EventKind::DangerousCommand
                | EventKind::Rollback
        )
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Event {
    pub seq: u64,
    pub session_id: SessionId,
    pub kind: EventKind,
    pub at: String,
    #[serde(default)]
    pub payload: Value,
}

impl Event {
    pub fn new(seq: u64, session_id: SessionId, kind: EventKind, payload: Value) -> Self {
        Self { seq, session_id, kind, at: now_rfc3339(), payload }
    }

    pub fn to_jsonl(&self) -> String {
        serde_json::to_string(self).unwrap_or_else(|_| "{}".into())
    }

    pub fn parse(line: &str) -> Option<Self> {
        serde_json::from_str::<Event>(line).ok()
    }
}

/// A live tap on the event stream.
///
/// Every layer that writes an event (runner, worker) calls the tap *after* the
/// event is durable. The CLI uses this to stream JSONL progress to a frontend
/// without polling the session file. Taps must be cheap and non-blocking;
/// stdout printing is fine, blocking I/O is not.
pub type EventTap = std::sync::Arc<dyn Fn(&Event) + Send + Sync>;

/// Helper: wrap a closure as a tap.
pub fn tap<F>(f: F) -> EventTap
where
    F: Fn(&Event) + Send + Sync + 'static,
{
    std::sync::Arc::new(f)
}

/// Convenience payload builders keep event schemas consistent across layers.
pub mod payload {
    use super::*;

    pub fn session_start(repo: &str, model: &str, trust: &str, budget: f64) -> Value {
        json!({ "repo": repo, "model": model, "trust": trust, "budget": budget })
    }

    pub fn context_assembled(segments: &[(String, f64)], sources: usize, compressions: u32) -> Value {
        json!({
            "segments": segments.iter().map(|(k, v)| json!({"name": k, "ratio": v})).collect::<Vec<_>>(),
            "sources": sources,
            "compressions": compressions,
        })
    }

    pub fn step_start(step_id: &str, goal: &str) -> Value {
        json!({ "step_id": step_id, "goal": goal })
    }

    pub fn step_end(step_id: &str, status: &str, seconds: f64, result_hash: &str) -> Value {
        json!({ "step_id": step_id, "status": status, "seconds": seconds, "result_hash": result_hash })
    }

    pub fn tool_call(name: &str, args: &Value, idempotent: bool) -> Value {
        json!({ "name": name, "args": args, "idempotent": idempotent })
    }

    pub fn tool_result(name: &str, status: &str, summary: &str, truncated: bool) -> Value {
        json!({ "name": name, "status": status, "summary": summary, "truncated": truncated })
    }

    pub fn verify_run(cmd: &str, exit: i32, key_lines: &[String]) -> Value {
        json!({ "command": cmd, "exit": exit, "key_lines": key_lines })
    }

    pub fn checkpoint(seq: u64, git_ref: &str, txn_dir: &str) -> Value {
        json!({ "event_seq": seq, "git_ref": git_ref, "txn_dir": txn_dir })
    }

    pub fn interrupt(kind: &str, restored_from: Option<u64>) -> Value {
        json!({ "kind": kind, "restored_from": restored_from })
    }

    pub fn cost_update(delta: f64, total: f64, remaining: f64) -> Value {
        json!({ "delta": delta, "total": total, "remaining": remaining })
    }

    pub fn permission_denied(action: &str, reason: &str, path: Option<&str>) -> Value {
        json!({ "action": action, "reason": reason, "path": path })
    }

    pub fn trust_changed(from: &str, to: &str, reason: &str) -> Value {
        json!({ "from": from, "to": to, "reason": reason })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn event_kind_serializes_dotted() {
        let v = serde_json::to_value(EventKind::ToolCall).unwrap();
        assert_eq!(v, json!("tool.call"));
    }

    #[test]
    fn roundtrip() {
        let e = Event::new(1, SessionId::from("s-1"), EventKind::SessionStart, payload::session_start("r", "m", "L1", 10.0));
        let line = e.to_jsonl();
        let back = Event::parse(&line).unwrap();
        assert_eq!(back.seq, 1);
        assert_eq!(back.kind, EventKind::SessionStart);
    }
}
