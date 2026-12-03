//! FR-71: hook system — user-registered callbacks at agent lifecycle points.
//!
//! Four hooks: before_plan, after_step, before_verify, on_complete.
//! Each hook receives a `HookContext` with the current session/step/task info
//! and returns a `HookResult` that can optionally modify the flow.
//!
//! Hooks are registered via `HookRegistry::register(kind, callback)`.
//! The agent loop calls `registry.fire(kind, ctx).await` at each point.

use std::collections::HashMap;
use std::sync::Arc;

use async_trait::async_trait;
use loom_core::ids::SessionId;
use loom_core::plan::PlanStep;
use loom_core::{LoomError, LoomResult};
use serde::{Deserialize, Serialize};

/// The four lifecycle hook points.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HookKind {
    /// Fires after the plan is generated, before step execution begins.
    BeforePlan,
    /// Fires after a step completes (success or failure).
    AfterStep,
    /// Fires before the verification phase of a step.
    BeforeVerify,
    /// Fires when the entire task/session completes.
    OnComplete,
}

/// Context passed to each hook invocation.
#[derive(Debug, Clone, Default)]
pub struct HookContext {
    pub session: Option<SessionId>,
    pub task: String,
    pub step: Option<PlanStep>,
    pub step_index: Option<usize>,
    pub step_total: Option<usize>,
    /// Accumulated usage so far (prompt + completion tokens).
    pub tokens_used: u64,
    /// Wall-clock seconds elapsed.
    pub elapsed_s: f64,
}

/// The result a hook returns.
#[derive(Debug, Clone, Default)]
pub struct HookResult {
    /// If set, the agent should stop with this message.
    pub abort: Option<String>,
    /// If set, the plan/task should be modified.
    pub modified_plan: Option<String>,
    /// Human-readable note appended to the event log.
    pub note: Option<String>,
}

/// A hook callback. Must be `Send + Sync` for use across async tasks.
#[async_trait]
pub trait Hook: Send + Sync + std::fmt::Debug {
    fn kind(&self) -> HookKind;
    async fn run(&self, ctx: &HookContext) -> LoomResult<HookResult>;
}

/// Registry of user-registered hooks.
#[derive(Default, Clone, Debug)]
pub struct HookRegistry {
    hooks: Arc<std::sync::Mutex<HashMap<HookKind, Vec<Arc<dyn Hook>>>>>,
}

impl HookRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    /// Register a hook for a lifecycle point. Multiple hooks per kind are
    /// allowed; they fire in registration order.
    pub fn register(&self, hook: Arc<dyn Hook>) {
        let kind = hook.kind();
        self.hooks
            .lock()
            .unwrap()
            .entry(kind)
            .or_default()
            .push(hook);
    }

    /// Fire all hooks for a lifecycle point. Returns the last `HookResult`
    /// that carries an `abort`; any `note` strings are concatenated.
    pub async fn fire(&self, kind: HookKind, ctx: &HookContext) -> LoomResult<HookResult> {
        // Clone the hook list so the mutex is not held across `.await`.
        let hooks: Vec<Arc<dyn Hook>> = self
            .hooks
            .lock()
            .unwrap()
            .get(&kind)
            .map(|v| v.clone())
            .unwrap_or_default();
        if hooks.is_empty() {
            return Ok(HookResult::default());
        }

        let mut combined = HookResult::default();
        let mut notes = Vec::new();

        for h in &hooks {
            let result = h.run(ctx).await?;
            if let Some(msg) = result.abort {
                combined.abort = Some(msg);
                break;
            }
            if let Some(plan) = result.modified_plan {
                combined.modified_plan = Some(plan);
            }
            if let Some(note) = result.note {
                notes.push(note);
            }
        }
        if !notes.is_empty() {
            combined.note = Some(notes.join("; "));
        }
        Ok(combined)
    }

    /// True when at least one hook is registered.
    pub fn has_hooks(&self) -> bool {
        !self.hooks.lock().unwrap().is_empty()
    }
}

// ---------------------------------------------------------------- builtin hooks

/// A hook that logs a note (for observability / testing).
#[derive(Debug)]
pub struct NoteHook {
    kind: HookKind,
    text: String,
}

impl NoteHook {
    pub fn new(kind: HookKind, text: impl Into<String>) -> Self {
        Self { kind, text: text.into() }
    }
}

#[async_trait]
impl Hook for NoteHook {
    fn kind(&self) -> HookKind {
        self.kind
    }
    async fn run(&self, _ctx: &HookContext) -> LoomResult<HookResult> {
        Ok(HookResult {
            note: Some(self.text.clone()),
            ..Default::default()
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn fire_with_no_hooks_returns_default() {
        let reg = HookRegistry::new();
        let ctx = HookContext { task: "test".into(), ..Default::default() };
        let result = reg.fire(HookKind::BeforePlan, &ctx).await.unwrap();
        assert!(result.abort.is_none());
        assert!(result.note.is_none());
    }

    #[tokio::test]
    async fn note_hook_fires_and_returns_note() {
        let reg = Arc::new(HookRegistry::new());
        reg.register(Arc::new(NoteHook::new(HookKind::BeforePlan, "plan started")));
        let ctx = HookContext { task: "test".into(), ..Default::default() };
        let result = reg.fire(HookKind::BeforePlan, &ctx).await.unwrap();
        assert_eq!(result.note.as_deref(), Some("plan started"));
    }

    #[tokio::test]
    async fn abort_hook_stops_chain() {
        let reg = Arc::new(HookRegistry::new());
        reg.register(Arc::new(NoteHook::new(HookKind::AfterStep, "first")));
        // A hook that aborts
        #[derive(Debug)]
        struct AbortingHook;
        #[async_trait]
        impl Hook for AbortingHook {
            fn kind(&self) -> HookKind { HookKind::AfterStep }
            async fn run(&self, _ctx: &HookContext) -> LoomResult<HookResult> {
                Ok(HookResult { abort: Some("stopped".into()), ..Default::default() })
            }
        }
        reg.register(Arc::new(AbortingHook));
        reg.register(Arc::new(NoteHook::new(HookKind::AfterStep, "never reached")));
        let ctx = HookContext { task: "t".into(), ..Default::default() };
        let result = reg.fire(HookKind::AfterStep, &ctx).await.unwrap();
        assert_eq!(result.abort.as_deref(), Some("stopped"));
    }

    #[test]
    fn has_hooks_reflects_registration() {
        let reg = HookRegistry::new();
        assert!(!reg.has_hooks());
        let reg = reg.clone();
        reg.register(Arc::new(NoteHook::new(HookKind::OnComplete, "done")));
        assert!(reg.has_hooks());
    }
}
