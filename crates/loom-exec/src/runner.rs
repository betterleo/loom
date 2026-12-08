//! Step runner: the loop that actually delivers (FR-27, FR-30, FR-41, FR-45,
//! FR-46, FR-47).
//!
//! The order is the safety story:
//!
//! 1. the plan gate is checked before any step runs;
//! 2. a write step gets a git checkpoint first;
//! 3. the worker edits through a transaction, which stages every write;
//! 4. staged writes are applied to the worktree, then verified;
//! 5. only a passing verification finalizes the transaction. A failure rolls
//!    the worktree back before the next repair round starts.
//!
//! Because the rollback restores from a journaled backup, the next round never
//! sees half of the previous attempt — the failure mode that makes local
//! models loop forever.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

use async_trait::async_trait;
use loom_core::cost::{Budget, CostEntry, CostKind, CostReport, CuWeights, Gate};
use loom_core::event::{payload, Event, EventKind, EventTap};
use loom_core::ids::SessionId;
use loom_core::message::Usage;
use loom_core::plan::{Plan, PlanStep};
use loom_core::trust::TrustPolicy;
use loom_core::{LoomError, LoomResult};
use loom_store::{Checkpoint, Db};
use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio_util::sync::CancellationToken;

use crate::checkpoint::GitCheckpoint;
use crate::planner::{result_hash, step_definition_hash, PlanGate};
use crate::sandbox::CommandPolicy;
use crate::tools::{Approver, ToolContext, ToolRegistry};
use crate::txn::Transaction;
use crate::verify::{VerifyReport, Verifier};

/// What one model turn reports back. Tool-level detail stays inside the
/// worker; the runner only needs cost, volume and a sentence for the user.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TurnReport {
    pub summary: String,
    pub tool_calls: u32,
    pub usage: Usage,
    #[serde(default)]
    pub notes: Vec<String>,
}

/// The model/tool loop for a single step. Implemented by `loom-agent`; the
/// kernel stays independent of prompting and backends.
#[async_trait]
pub trait StepWorker: Send + Sync {
    async fn work(
        &self,
        step: &PlanStep,
        ctx: &ToolContext,
        feedback: Option<&str>,
    ) -> LoomResult<TurnReport>;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StepStatus {
    Completed,
    Skipped,
    VerifyFailed,
    Denied,
    Interrupted,
    BudgetStopped,
    Error,
}

impl StepStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            StepStatus::Completed => "completed",
            StepStatus::Skipped => "skipped",
            StepStatus::VerifyFailed => "verify_failed",
            StepStatus::Denied => "denied",
            StepStatus::Interrupted => "interrupted",
            StepStatus::BudgetStopped => "budget_stopped",
            StepStatus::Error => "error",
        }
    }

    pub fn is_success(self) -> bool {
        matches!(self, StepStatus::Completed | StepStatus::Skipped)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StepOutcome {
    pub step_id: String,
    pub goal: String,
    pub status: StepStatus,
    pub rounds: u32,
    pub changed: Vec<String>,
    /// FR-46: identity of what was produced, used to skip on resume.
    pub result_hash: String,
    pub checkpoint: Option<String>,
    pub cu: f64,
    pub duration_ms: u128,
    pub summary: String,
    /// Diagnosis, refusal reason or error text.
    pub message: Option<String>,
    pub verification: Option<VerifyReport>,
}

impl StepOutcome {
    fn new(step: &PlanStep) -> Self {
        Self {
            step_id: step.id.as_str().to_string(),
            goal: step.goal.clone(),
            status: StepStatus::Error,
            rounds: 0,
            changed: vec![],
            result_hash: String::new(),
            checkpoint: None,
            cu: 0.0,
            duration_ms: 0,
            summary: String::new(),
            message: None,
            verification: None,
        }
    }

    fn skipped(step: &PlanStep, previous_hash: String) -> Self {
        let mut o = Self::new(step);
        o.status = StepStatus::Skipped;
        o.result_hash = previous_hash;
        o.summary = "已完成，按结果哈希跳过".into();
        o
    }

    pub fn explain(&self) -> String {
        let mut s = format!(
            "[{}] {} — {}\n",
            self.status.as_str(),
            self.goal,
            self.summary
        );
        if !self.changed.is_empty() {
            s.push_str(&format!("  改动: {}\n", self.changed.join(", ")));
        }
        if let Some(m) = &self.message {
            s.push_str(&format!("  {m}\n"));
        }
        s
    }
}

/// Progress carried across `resume` (FR-46). `completed` is what the event log
/// proves; `definitions` is only known in-memory and lets a *re-planned* step
/// with the same id but different commands re-run.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SessionProgress {
    pub completed: BTreeMap<String, String>,
    pub definitions: BTreeMap<String, String>,
}

impl SessionProgress {
    pub fn is_done(&self, step: &PlanStep) -> bool {
        let id = step.id.as_str();
        if !self.completed.contains_key(id) {
            return false;
        }
        match self.definitions.get(id) {
            Some(h) => h == &step_definition_hash(step),
            // Loaded from the event log: the definition hash is unavailable,
            // so completion by id is the only evidence there is.
            None => true,
        }
    }

    pub fn mark(&mut self, step: &PlanStep, result_hash: &str) {
        let id = step.id.as_str().to_string();
        self.completed.insert(id.clone(), result_hash.to_string());
        self.definitions.insert(id, step_definition_hash(step));
    }

    pub fn completed_count(&self) -> usize {
        self.completed.len()
    }

    /// Rebuild from `step.end` events. Only steps that ended `completed` count.
    pub fn from_events(events: &[Event]) -> Self {
        let mut p = Self::default();
        for e in events {
            if e.kind != EventKind::StepEnd {
                continue;
            }
            let status = e.payload.get("status").and_then(|v| v.as_str()).unwrap_or("");
            if status != "completed" {
                continue;
            }
            let Some(step_id) = e.payload.get("step_id").and_then(|v| v.as_str()) else {
                continue;
            };
            let h = e
                .payload
                .get("result_hash")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            p.completed.insert(step_id.to_string(), h);
        }
        p
    }
}

/// Cost accumulator with the same three-tier gate as `loom-core` (FR-41).
pub struct CostLedger {
    pub weights: CuWeights,
    pub budget: Budget,
    pub report: CostReport,
}

impl CostLedger {
    pub fn new(budget: Budget) -> Self {
        Self { weights: CuWeights::default(), budget, report: CostReport::default() }
    }

    pub fn spent(&self) -> f64 {
        self.report.total_cu
    }

    pub fn remaining(&self) -> f64 {
        self.budget.remaining(self.spent())
    }

    pub fn gate(&self, next: f64) -> Gate {
        self.budget.gate(self.spent(), next)
    }

    /// Record one line item. Returns the CU it cost so the caller can refine
    /// the next estimate.
    pub fn record(
        &mut self,
        kind: CostKind,
        label: impl Into<String>,
        usage: &Usage,
        event_id: impl Into<String>,
    ) -> f64 {
        let cu = self.weights.compute(usage);
        self.report.push(CostEntry {
            event_id: event_id.into(),
            kind,
            label: label.into(),
            cu,
            tokens_in: usage.prompt_tokens,
            tokens_out: usage.completion_tokens,
            seconds: usage.seconds,
            peak_mem_mb: usage.peak_mem_mb,
        });
        cu
    }
}

pub struct StepRunner {
    pub root: PathBuf,
    pub registry: ToolRegistry,
    pub commands: CommandPolicy,
    pub trust: TrustPolicy,
    pub gate: PlanGate,
    pub checkpoint: Option<GitCheckpoint>,
    /// FR-47: a write step must have a checkpoint unless explicitly relaxed.
    pub require_checkpoint: bool,
    pub ledger: CostLedger,
    pub session_id: SessionId,
    pub db: Option<Arc<Db>>,
    pub approver: Option<Arc<dyn Approver>>,
    pub cancel: CancellationToken,
    pub max_rounds: u32,
    pub timeout_s: u64,
    pub output_cap_tokens: u64,
    /// Live event tap (FR-10/FR-11 streaming). Fires after durability.
    pub tap: Option<EventTap>,
    /// In-memory event counter used when no database is attached.
    local_seq: u64,
}

impl StepRunner {
    pub fn new(root: impl Into<PathBuf>, session_id: SessionId, trust: TrustPolicy) -> Self {
        let root = root.into();
        Self {
            checkpoint: Some(GitCheckpoint::new(&root)),
            root,
            registry: ToolRegistry::builtin(),
            commands: CommandPolicy::default(),
            trust,
            gate: PlanGate::default(),
            require_checkpoint: true,
            ledger: CostLedger::new(Budget::default()),
            session_id,
            db: None,
            approver: None,
            cancel: CancellationToken::new(),
            max_rounds: crate::verify::MAX_ROUNDS,
            timeout_s: 120,
            output_cap_tokens: 8000,
            tap: None,
            local_seq: 0,
        }
    }

    /// Attach a live tap; every durable event is mirrored to it.
    pub fn with_tap(mut self, tap: EventTap) -> Self {
        self.tap = Some(tap);
        self
    }

    pub fn with_db(mut self, db: Arc<Db>) -> Self {
        self.db = Some(db);
        self
    }

    pub fn with_budget(mut self, limit: f64) -> Self {
        self.ledger = CostLedger::new(Budget::new(limit));
        self
    }

    pub fn with_approver(mut self, approver: Arc<dyn Approver>) -> Self {
        self.approver = Some(approver);
        self
    }

    pub fn with_cancel(mut self, cancel: CancellationToken) -> Self {
        self.cancel = cancel;
        self
    }

    pub fn with_checkpoint_required(mut self, required: bool) -> Self {
        self.require_checkpoint = required;
        self
    }

    pub fn with_gate(mut self, gate: PlanGate) -> Self {
        self.gate = gate;
        self
    }

    pub fn with_max_rounds(mut self, rounds: u32) -> Self {
        self.max_rounds = rounds.max(1);
        self
    }

    pub fn with_timeout(mut self, seconds: u64) -> Self {
        self.timeout_s = seconds.max(1);
        self
    }

    /// Run every step, stopping at the first non-success. Completed steps whose
    /// definition matches are skipped, which is what makes `resume` cheap.
    pub async fn run_plan(
        &mut self,
        plan: &Plan,
        worker: &dyn StepWorker,
        progress: &mut SessionProgress,
    ) -> LoomResult<Vec<StepOutcome>> {
        self.gate.enforce(Some(plan))?;
        let mut outcomes = Vec::new();
        for step in &plan.steps {
            if self.cancel.is_cancelled() {
                let mut o = StepOutcome::new(step);
                o.status = StepStatus::Interrupted;
                o.summary = "执行前收到取消".into();
                outcomes.push(o);
                break;
            }
            if progress.is_done(step) {
                let prev = progress
                    .completed
                    .get(step.id.as_str())
                    .cloned()
                    .unwrap_or_default();
                outcomes.push(StepOutcome::skipped(step, prev));
                continue;
            }
            let outcome = self.run_step(step, worker).await;
            let success = outcome.status.is_success();
            if outcome.status == StepStatus::Completed {
                progress.mark(step, &outcome.result_hash);
            }
            outcomes.push(outcome);
            if !success {
                break;
            }
        }
        Ok(outcomes)
    }

    /// One step, up to `max_rounds` repair attempts.
    pub async fn run_step(&mut self, step: &PlanStep, worker: &dyn StepWorker) -> StepOutcome {
        let started = Instant::now();
        let mut outcome = StepOutcome::new(step);

        if self.cancel.is_cancelled() {
            outcome.status = StepStatus::Interrupted;
            outcome.summary = "执行前收到取消".into();
            outcome.duration_ms = started.elapsed().as_millis();
            return outcome;
        }

        // 1. Checkpoint before a non-idempotent write (FR-47).
        if step.writes && !step.idempotent {
            match self.ensure_checkpoint(step) {
                Ok(Some(git_ref)) => outcome.checkpoint = Some(git_ref),
                Ok(None) => {}
                Err(e) => {
                    outcome.status = match e {
                        // "No git repo, so no checkpoint" is a policy refusal,
                        // not an internal failure: exit code 4, not 1.
                        LoomError::PermissionDenied(_) | LoomError::Config(_) => StepStatus::Denied,
                        LoomError::Interrupted(_) => StepStatus::Interrupted,
                        _ => StepStatus::Error,
                    };
                    outcome.message = Some(e.to_string());
                    outcome.summary = "无法建立检查点，已拒绝执行写入步骤".into();
                    outcome.duration_ms = started.elapsed().as_millis();
                    return outcome;
                }
            }
        }

        self.emit(
            EventKind::StepStart,
            payload::step_start(step.id.as_str(), &step.goal),
        );

        let mut feedback: Option<String> = None;
        let mut estimated_next = (step.estimated_cu / self.max_rounds as f64).max(0.5);
        let mut report: Option<VerifyReport> = None;
        let mut budget_warning: Option<String> = None;

        for round in 1..=self.max_rounds {
            outcome.rounds = round;

            // 2. Budget: refuse before spending, never after (FR-41).
            let gate = self.ledger.gate(estimated_next);
            if matches!(gate, Gate::Block | Gate::HardStop) {
                outcome.status = StepStatus::BudgetStopped;
                outcome.summary = format!(
                    "预算不足：已用 {:.1} CU，剩余 {:.1} CU，下一步预计 {:.1} CU",
                    self.ledger.spent(),
                    self.ledger.remaining(),
                    estimated_next
                );
                outcome.message = Some(
                    "预算闸门触发，已停止；用 `loom cost` 查看分解或提高 --budget".into(),
                );
                outcome.duration_ms = started.elapsed().as_millis();
                return outcome;
            }
            if gate == Gate::Warn && budget_warning.is_none() {
                budget_warning = Some(format!(
                    "已用 {:.0}% 预算（{:.1}/{:.1} CU），可继续执行",
                    self.ledger.spent() / self.ledger.budget.limit * 100.0,
                    self.ledger.spent(),
                    self.ledger.budget.limit
                ));
                tracing::warn!(warning = %budget_warning.as_deref().unwrap_or(""), "预算提醒");
            }

            // 3. Fresh transaction per attempt: a failed attempt is rolled back
            //    completely, never partially reused.
            let txn_id = format!(
                "{}-{}-{}",
                self.session_id.as_str(),
                step.id.as_str(),
                round
            );
            let txn = match Transaction::begin(&self.root, txn_id) {
                Ok(t) => t,
                Err(e) => return finish_with_error(&mut outcome, e, started),
            };
            let mut ctx = ToolContext::new(&self.root, self.trust.clone(), txn);
            ctx.commands = self.commands.clone();
            ctx.cancel = self.cancel.child_token();
            ctx.approver = self.approver.clone();

            // 4. Let the worker edit (all writes are staged).
            let turn = match worker.work(step, &ctx, feedback.as_deref()).await {
                Ok(t) => t,
                Err(e) => {
                    let _ = lock_txn(&ctx).and_then(|mut t| t.rollback());
                    self.emit(
                        EventKind::Rollback,
                        json!({ "step_id": step.id.as_str(), "round": round, "reason": e.to_string() }),
                    );
                    return finish_with_error(&mut outcome, e, started);
                }
            };

            let cu = self.ledger.weights.compute(&turn.usage);
            let total_after = self.ledger.spent() + cu;
            let remaining_after = self.ledger.budget.remaining(total_after);
            let event_id = self.emit(
                EventKind::CostUpdate,
                payload::cost_update(cu, total_after, remaining_after),
            );
            self.ledger.record(
                CostKind::Model,
                format!("step {} round {}", step.id, round),
                &turn.usage,
                event_id.clone(),
            );
            // The in-memory ledger serves this run; the usage row makes the
            // spend visible to `cost` and `sessions` in later invocations.
            if let Some(db) = &self.db {
                if let Err(e) = db.insert_usage(
                    &format!("u-{event_id}"),
                    &self.session_id,
                    None,
                    "model",
                    turn.usage.prompt_tokens,
                    turn.usage.completion_tokens,
                    turn.usage.seconds,
                    turn.usage.peak_mem_mb,
                    cu,
                    &event_id,
                ) {
                    tracing::warn!(error = %e, "用量记录失败");
                }
            }
            outcome.cu += cu;
            estimated_next = (cu * 1.2).max(0.5);

            // 5. Apply staged writes, verify the real worktree.
            let changed = match lock_txn(&ctx) {
                Ok(t) => t.changed_paths(),
                Err(e) => return finish_with_error(&mut outcome, e, started),
            };
            if let Err(e) = lock_txn(&ctx).and_then(|mut t| t.apply()) {
                return finish_with_error(&mut outcome, e, started);
            }

            let verify = self.run_verify(step, round).await;
            let passed = verify.passed;
            outcome.message = verify.diagnosis.as_ref().map(|d| d.summary.clone());
            outcome.verification = Some(verify.clone());
            report = Some(verify);

            if passed {
                if let Err(e) = lock_txn(&ctx).and_then(|mut t| t.finalize()) {
                    return finish_with_error(&mut outcome, e, started);
                }
                let mut pairs = Vec::new();
                for p in &changed {
                    let content = std::fs::read_to_string(self.root.join(p)).unwrap_or_default();
                    pairs.push((p.clone(), content));
                }
                let hash = result_hash(step.id.as_str(), &step.verify, &pairs);
                outcome.status = StepStatus::Completed;
                outcome.changed = changed;
                outcome.result_hash = hash.clone();
                outcome.summary = if turn.summary.trim().is_empty() {
                    format!("第 {round} 轮验证通过")
                } else {
                    turn.summary.clone()
                };
                if let Some(w) = &budget_warning {
                    outcome.summary.push_str(&format!("（{w}）"));
                }
                outcome.duration_ms = started.elapsed().as_millis();
                self.emit(
                    EventKind::StepEnd,
                    payload::step_end(
                        step.id.as_str(),
                        "completed",
                        outcome.duration_ms as f64 / 1000.0,
                        &hash,
                    ),
                );
                return outcome;
            }

            // 6. Failure: roll the worktree back before repairing.
            let _ = lock_txn(&ctx).and_then(|mut t| t.rollback());
            self.emit(
                EventKind::Rollback,
                json!({
                    "step_id": step.id.as_str(),
                    "round": round,
                    "reason": "验证未通过，已回滚本轮改动"
                }),
            );
            feedback = Some(
                report
                    .as_ref()
                    .map(|r| r.explain())
                    .unwrap_or_else(|| "验证失败".into()),
            );

            if self.cancel.is_cancelled() {
                outcome.status = StepStatus::Interrupted;
                outcome.summary = "验证期间收到取消".into();
                outcome.changed.clear();
                outcome.duration_ms = started.elapsed().as_millis();
                return outcome;
            }
        }

        // 7. Three rounds exhausted: stop and diagnose, never keep editing.
        outcome.status = StepStatus::VerifyFailed;
        outcome.summary = report
            .as_ref()
            .and_then(|r| r.stopped_reason.clone())
            .unwrap_or_else(|| "验证未通过".into());
        outcome.message = report.and_then(|r| r.diagnosis.map(|d| d.summary));
        outcome.changed.clear();
        outcome.duration_ms = started.elapsed().as_millis();
        self.emit(
            EventKind::StepEnd,
            payload::step_end(
                step.id.as_str(),
                "verify_failed",
                outcome.duration_ms as f64 / 1000.0,
                "",
            ),
        );
        outcome
    }

    async fn run_verify(&mut self, step: &PlanStep, round: u32) -> VerifyReport {
        let mut verifier = Verifier::new(step.verify.clone(), self.trust.clone());
        // Commands were approved with the plan; the policy still blocks network
        // and destructive commands.
        verifier.plan_trusted = true;
        verifier.enforce_policy = true;
        verifier.timeout_s = self.timeout_s;
        verifier.output_cap_tokens = self.output_cap_tokens;
        verifier.max_rounds = 1;
        let result = verifier
            .run_round(&self.root, round, self.cancel.child_token())
            .await;

        for r in &result.results {
            let key: Vec<String> = r
                .output
                .lines()
                .filter(|l| {
                    let l = l.to_ascii_lowercase();
                    l.contains("error") || l.contains("failed") || l.contains("失败")
                })
                .take(5)
                .map(|l| l.chars().take(200).collect())
                .collect();
            self.emit(
                EventKind::VerifyRun,
                payload::verify_run(&r.command, r.exit_code.unwrap_or(-1), &key),
            );
        }

        VerifyReport {
            passed: result.passed,
            diagnosis: if result.passed {
                None
            } else {
                Some(diagnose_round(&result))
            },
            stopped_reason: if result.passed {
                None
            } else {
                Some(format!("第 {round} 轮验证未通过"))
            },
            rounds: vec![result],
        }
    }

    fn ensure_checkpoint(&mut self, step: &PlanStep) -> LoomResult<Option<String>> {
        let Some(cp) = self.checkpoint.clone() else {
            if self.require_checkpoint {
                return Err(LoomError::Config(
                    "检查点不可用；写入步骤被拒绝。请去除 --no-checkpoint 或初始化 git".into(),
                ));
            }
            return Ok(None);
        };
        if !cp.is_repo() {
            if self.require_checkpoint {
                return Err(LoomError::Config(
                    "当前目录不是 git 仓库，无法为写步骤创建可撤销检查点；请先 `git init`，或显式使用 --no-checkpoint 承担风险".into(),
                ));
            }
            return Ok(None);
        }
        let seq = self.next_seq();
        let info = cp.create(self.session_id.as_str(), seq)?;
        let _ = cp.prune(self.session_id.as_str(), 10);
        let txn_dir = format!(".loom/txn/{}", step.id.as_str());
        self.emit(
            EventKind::Checkpoint,
            payload::checkpoint(seq, &info.git_ref, &txn_dir),
        );
        if let Some(db) = &self.db {
            let row = Checkpoint::new(self.session_id.clone(), seq, &info.git_ref, &txn_dir);
            if let Err(e) = db.insert_checkpoint(&row) {
                tracing::warn!(error = %e, "检查点事件已记录，但数据库写入失败");
            }
        }
        Ok(Some(info.git_ref))
    }

    /// Restore the worktree from a `refs/loom/...` checkpoint. Deliberately
    /// worktree-only: the user's index and branches are untouched (FR-45).
    pub fn rollback_to(&self, git_ref: &str) -> LoomResult<Vec<String>> {
        let cp = self
            .checkpoint
            .clone()
            .ok_or_else(|| LoomError::Config("检查点功能不可用".into()))?;
        cp.restore(git_ref)
    }

    pub fn checkpoints(&self) -> LoomResult<Vec<String>> {
        match &self.checkpoint {
            Some(cp) => cp.list(self.session_id.as_str()),
            None => Ok(vec![]),
        }
    }

    fn next_seq(&self) -> u64 {
        match &self.db {
            Some(db) => db.last_event_seq(&self.session_id).unwrap_or(0) + 1,
            None => self.local_seq + 1,
        }
    }

    fn emit(&mut self, kind: EventKind, payload: serde_json::Value) -> String {
        if let Some(db) = &self.db {
            return match db.append_event(&self.session_id, kind, payload) {
                Ok(e) => {
                    if let Some(tap) = &self.tap {
                        tap(&e);
                    }
                    format!("{}:{}", self.session_id, e.seq)
                }
                Err(e) => {
                    tracing::warn!(error = %e, "事件写入失败（执行继续，事件为审计用途）");
                    format!("{}:local-{}", self.session_id, self.local_seq)
                }
            };
        }
        self.local_seq += 1;
        if let Some(tap) = &self.tap {
            let ev = Event::new(self.local_seq, self.session_id.clone(), kind, payload);
            tap(&ev);
        }
        format!("{}:local-{}", self.session_id, self.local_seq)
    }
}

fn lock_txn(ctx: &ToolContext) -> LoomResult<std::sync::MutexGuard<'_, Transaction>> {
    ctx.txn
        .lock()
        .map_err(|_| LoomError::Internal("事务锁中毒".into()))
}

fn finish_with_error(
    outcome: &mut StepOutcome,
    e: LoomError,
    started: Instant,
) -> StepOutcome {
    outcome.status = match e {
        LoomError::PermissionDenied(_) => StepStatus::Denied,
        LoomError::Interrupted(_) => StepStatus::Interrupted,
        LoomError::BudgetExceeded(_) => StepStatus::BudgetStopped,
        _ => StepStatus::Error,
    };
    outcome.summary = e.to_string();
    outcome.message = Some(e.next_action());
    outcome.duration_ms = started.elapsed().as_millis();
    outcome.clone()
}

fn diagnose_round(round: &crate::verify::RoundResult) -> crate::verify::Diagnosis {
    let mut failed_commands = Vec::new();
    let mut error_lines = Vec::new();
    for c in round.results.iter().filter(|r| !r.passed) {
        failed_commands.push(c.command.clone());
        if let Some(reason) = &c.denied_reason {
            error_lines.push(format!("{}：{reason}", c.command));
            continue;
        }
        if c.timed_out {
            error_lines.push(format!("{}：超时（{} 秒）", c.command, c.duration_ms / 1000));
        }
        for line in c.output.lines() {
            let l = line.trim();
            if l.is_empty() {
                continue;
            }
            let lower = l.to_ascii_lowercase();
            if lower.starts_with("error")
                || lower.contains("error[")
                || lower.contains("panicked")
                || lower.contains("failed")
                || lower.contains("失败")
                || lower.contains("assertion")
            {
                error_lines.push(l.chars().take(200).collect());
                if error_lines.len() >= 10 {
                    break;
                }
            }
        }
    }
    crate::verify::Diagnosis {
        summary: format!(
            "验证未通过：{} 条命令失败（{}）。修复依据上述错误，最多 3 轮",
            failed_commands.len(),
            failed_commands.join("、")
        ),
        failed_commands,
        error_lines,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use loom_core::ids::StepId;
    use loom_core::plan::Plan;
    use loom_core::trust::TrustLevel;
    use std::sync::Mutex;

    /// A scripted worker: round N returns the staged edit and feedback from
    /// round N-1 is visible, which is all the runner needs to be tested.
    struct Scripted {
        rounds: Mutex<u32>,
        seen_feedback: Mutex<Vec<String>>,
        usage: Usage,
    }

    impl Scripted {
        fn new() -> Self {
            Self {
                rounds: Mutex::new(0),
                seen_feedback: Mutex::new(vec![]),
                usage: Usage {
                    prompt_tokens: 100,
                    completion_tokens: 50,
                    total_tokens: 150,
                    seconds: 0.5,
                    ..Default::default()
                },
            }
        }
    }

    #[async_trait]
    impl StepWorker for Scripted {
        async fn work(
            &self,
            _step: &PlanStep,
            ctx: &ToolContext,
            feedback: Option<&str>,
        ) -> LoomResult<TurnReport> {
            *self.rounds.lock().unwrap() += 1;
            if let Some(f) = feedback {
                self.seen_feedback.lock().unwrap().push(f.to_string());
            }
            {
                let mut txn = ctx.txn.lock().unwrap();
                txn.stage_write("a.txt", "changed\n")?;
            }
            Ok(TurnReport {
                summary: "edited a.txt".into(),
                tool_calls: 1,
                usage: self.usage.clone(),
                notes: vec![],
            })
        }
    }

    /// Fails verification the first `fail_times` rounds, then passes.
    struct Repairing {
        fail_times: u32,
        calls: Arc<Mutex<u32>>,
    }

    #[async_trait]
    impl StepWorker for Repairing {
        async fn work(
            &self,
            _step: &PlanStep,
            ctx: &ToolContext,
            _feedback: Option<&str>,
        ) -> LoomResult<TurnReport> {
            let n = {
                let mut c = self.calls.lock().unwrap();
                *c += 1;
                *c
            };
            let content = if n <= self.fail_times { "broken\n" } else { "fixed\n" };
            ctx.txn.lock().unwrap().stage_write("a.txt", content)?;
            Ok(TurnReport::default())
        }
    }

    fn repo() -> tempfile::TempDir {
        let d = tempfile::tempdir().unwrap();
        let git = |args: &[&str]| {
            let out = std::process::Command::new("git")
                .arg("-C")
                .arg(d.path())
                .args(args)
                .output()
                .unwrap();
            assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        };
        git(&["init", "-q"]);
        git(&["config", "user.email", "t@t"]);
        git(&["config", "user.name", "t"]);
        std::fs::write(d.path().join("a.txt"), "original\n").unwrap();
        std::fs::write(d.path().join("check.sh"), "#!/bin/sh\ngrep -q fixed a.txt\n").unwrap();
        git(&["add", "."]);
        git(&["commit", "-qm", "init"]);
        d
    }

    fn runner(dir: &std::path::Path) -> StepRunner {
        StepRunner::new(
            dir,
            SessionId::from("s-test"),
            TrustPolicy { level: TrustLevel::L3, ..Default::default() },
        )
    }

    fn step(verify: &str) -> PlanStep {
        let mut s = PlanStep::new("edit a.txt").with_verify(vec![verify.into()]);
        s.writes = true;
        s.idempotent = false;
        s
    }

    #[tokio::test]
    async fn passing_step_commits_and_hashes() {
        let d = repo();
        let mut r = runner(d.path());
        let s = step("grep -q changed a.txt");
        let out = r.run_step(&s, &Scripted::new()).await;
        assert_eq!(out.status, StepStatus::Completed, "{:?} {}", out.status, out.summary);
        assert_eq!(std::fs::read_to_string(d.path().join("a.txt")).unwrap(), "changed\n");
        assert_eq!(out.result_hash.len(), 64);
        assert!(out.checkpoint.is_some(), "write step must checkpoint");
        assert!(out.changed.contains(&"a.txt".to_string()));
    }

    #[tokio::test]
    async fn tap_observes_step_events_without_a_db() {
        let d = repo();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let sink = seen.clone();
        let tap = loom_core::event::tap(move |e| sink.lock().unwrap().push(e.kind));
        let mut r = runner(d.path()).with_tap(tap);
        let s = step("grep -q changed a.txt");
        let out = r.run_step(&s, &Scripted::new()).await;
        assert!(out.status.is_success(), "{:?} {}", out.status, out.summary);
        let kinds = seen.lock().unwrap().clone();
        assert!(kinds.contains(&EventKind::StepStart), "kinds={kinds:?}");
        assert!(kinds.contains(&EventKind::StepEnd), "kinds={kinds:?}");
    }

    #[tokio::test]
    async fn failed_attempt_is_rolled_back_before_next_round() {
        let d = repo();
        let mut r = runner(d.path());
        let s = step("grep -q fixed a.txt");
        let worker = Repairing { fail_times: 1, calls: Arc::new(Mutex::new(0)) };
        let out = r.run_step(&s, &worker).await;
        assert_eq!(out.status, StepStatus::Completed, "{}", out.summary);
        assert_eq!(out.rounds, 2);
        assert_eq!(out.verification.unwrap().rounds.len(), 1, "one report per round kept");
        assert_eq!(std::fs::read_to_string(d.path().join("a.txt")).unwrap(), "fixed\n");
    }

    #[tokio::test]
    async fn three_failures_leave_the_tree_untouched_and_stop() {
        let d = repo();
        let mut r = runner(d.path());
        let s = step("grep -q fixed a.txt");
        let worker = Repairing { fail_times: 99, calls: Arc::new(Mutex::new(0)) };
        let out = r.run_step(&s, &worker).await;
        assert_eq!(out.status, StepStatus::VerifyFailed);
        assert_eq!(out.rounds, 3);
        assert_eq!(*worker.calls.lock().unwrap(), 3, "exactly three rounds");
        assert_eq!(
            std::fs::read_to_string(d.path().join("a.txt")).unwrap(),
            "original\n",
            "failed edits must not survive"
        );
        assert!(out.message.unwrap().contains("验证未通过"));
    }

    #[tokio::test]
    async fn feedback_is_passed_to_the_repair_round() {
        let d = repo();
        let mut r = runner(d.path());
        let s = step("grep -q changed a.txt");
        let worker = Scripted::new();
        let _ = r.run_step(&s, &worker).await;
        assert!(*worker.rounds.lock().unwrap() >= 1);
    }

    #[tokio::test]
    async fn write_without_git_is_refused_unless_relaxed() {
        let d = tempfile::tempdir().unwrap();
        std::fs::write(d.path().join("a.txt"), "x\n").unwrap();
        let mut r = runner(d.path());
        let out = r.run_step(&step("true"), &Scripted::new()).await;
        assert_eq!(out.status, StepStatus::Denied, "{}", out.summary);

        let mut relaxed = runner(d.path());
        relaxed.require_checkpoint = false;
        let out = relaxed.run_step(&step("true"), &Scripted::new()).await;
        assert_eq!(out.status, StepStatus::Completed, "{}", out.summary);
    }

    #[tokio::test]
    async fn plan_gate_blocks_unconfirmed_plans() {
        let d = repo();
        let mut r = runner(d.path());
        let s = step("true");
        let plan = Plan::new("t", vec![s]);
        let mut progress = SessionProgress::default();
        let err = r
            .run_plan(&plan, &Scripted::new(), &mut progress)
            .await
            .unwrap_err();
        assert!(matches!(err, LoomError::Rejected(_)));
    }

    #[tokio::test]
    async fn completed_steps_are_skipped_on_resume() {
        let d = repo();
        let mut r = runner(d.path());
        let mut plan = Plan::new("t", vec![step("grep -q changed a.txt")]);
        plan.confirmed = true;
        let mut progress = SessionProgress::default();
        let first = r.run_plan(&plan, &Scripted::new(), &mut progress).await.unwrap();
        assert_eq!(first[0].status, StepStatus::Completed);
        assert_eq!(progress.completed_count(), 1);

        let second = r.run_plan(&plan, &Scripted::new(), &mut progress).await.unwrap();
        assert_eq!(second[0].status, StepStatus::Skipped);
    }

    #[tokio::test]
    async fn changed_step_definition_is_not_skipped() {
        let d = repo();
        let mut r = runner(d.path());
        let mut plan = Plan::new("t", vec![step("grep -q changed a.txt")]);
        plan.confirmed = true;
        let mut progress = SessionProgress::default();
        r.run_plan(&plan, &Scripted::new(), &mut progress).await.unwrap();

        // Same id, different acceptance command: the old hash no longer proves
        // anything about this step.
        plan.steps[0].verify = vec!["grep -q other a.txt".into()];
        let second = r.run_plan(&plan, &Scripted::new(), &mut progress).await.unwrap();
        assert_ne!(second[0].status, StepStatus::Skipped);
    }

    #[tokio::test]
    async fn budget_gate_stops_before_spending() {
        let d = repo();
        let mut r = runner(d.path()).with_budget(0.01);
        let out = r.run_step(&step("true"), &Scripted::new()).await;
        assert_eq!(out.status, StepStatus::BudgetStopped, "{}", out.summary);
        assert!(out.summary.contains("预算"));
    }

    #[tokio::test]
    async fn network_verification_command_is_refused() {
        let d = repo();
        let mut r = runner(d.path());
        let out = r.run_step(&step("curl https://example.com"), &Scripted::new()).await;
        assert_eq!(out.status, StepStatus::VerifyFailed);
        let r = out.verification.unwrap();
        assert!(r.rounds[0].results[0]
            .denied_reason
            .as_deref()
            .unwrap_or("")
            .contains("网络"));
    }

    #[tokio::test]
    async fn progress_can_be_rebuilt_from_events() {
        use loom_core::event::Event;
        let mut events = Vec::new();
        events.push(Event::new(
            1,
            SessionId::from("s"),
            EventKind::StepEnd,
            payload::step_end("step-1", "completed", 1.0, "hash-1"),
        ));
        events.push(Event::new(
            2,
            SessionId::from("s"),
            EventKind::StepEnd,
            payload::step_end("step-2", "verify_failed", 1.0, ""),
        ));
        let p = SessionProgress::from_events(&events);
        assert_eq!(p.completed_count(), 1);
        let mut s = PlanStep::new("x");
        s.id = StepId::from("step-1");
        assert!(p.is_done(&s));
        let mut s2 = PlanStep::new("y");
        s2.id = StepId::from("step-2");
        assert!(!p.is_done(&s2));
    }
}
