//! Cost model (chapter 8, FR-38..FR-42).
//!
//! Local inference has no invoice, so cost is redefined as time, memory and
//! context window. CU is the unit; money is only an optional shadow price.

use serde::{Deserialize, Serialize};

use crate::message::Usage;

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct CuWeights {
    pub input: f64,
    pub output: f64,
    pub seconds: f64,
    pub mem_gb_min: f64,
}

impl Default for CuWeights {
    fn default() -> Self {
        Self { input: 0.02, output: 0.05, seconds: 0.60, mem_gb_min: 0.10 }
    }
}

impl CuWeights {
    /// CU = 0.02·in + 0.05·out + 0.60·seconds + 0.10·peakGB·minutes
    pub fn compute(&self, u: &Usage) -> f64 {
        let minutes = u.seconds / 60.0;
        let mem_gb = u.peak_mem_mb / 1024.0;
        self.input * u.prompt_tokens as f64
            + self.output * u.completion_tokens as f64
            + self.seconds * u.seconds
            + self.mem_gb_min * mem_gb * minutes
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Gate {
    /// Under the warning tier.
    Ok,
    /// 80%: remind only, user may ignore.
    Warn,
    /// 100%: pause and wait for confirmation.
    Block,
    /// Absolute cap: no automated flow may cross it.
    HardStop,
}

impl Gate {
    pub fn is_blocking(self) -> bool {
        matches!(self, Gate::Block | Gate::HardStop)
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct Budget {
    pub limit: f64,
    pub warn_ratio: f64,
    pub block_ratio: f64,
    /// Absolute ceiling; defaults to `limit` so a runaway loop cannot exceed it.
    pub hard_cap: f64,
}

impl Default for Budget {
    fn default() -> Self {
        Self { limit: 1000.0, warn_ratio: 0.8, block_ratio: 1.0, hard_cap: 1000.0 }
    }
}

impl Budget {
    pub fn new(limit: f64) -> Self {
        Self { limit, hard_cap: limit, ..Default::default() }
    }

    pub fn remaining(&self, spent: f64) -> f64 {
        (self.hard_cap - spent).max(0.0)
    }

    /// Evaluate *before* spending `next` CU, so the process pauses at the
    /// threshold instead of discovering it afterwards (FR-41).
    pub fn gate(&self, spent: f64, next: f64) -> Gate {
        let projected = spent + next;
        if projected > self.hard_cap {
            Gate::HardStop
        } else if projected >= self.limit * self.block_ratio {
            Gate::Block
        } else if projected >= self.limit * self.warn_ratio {
            Gate::Warn
        } else {
            Gate::Ok
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CostKind {
    Model,
    Tool,
    Subagent,
    Retry,
}

impl CostKind {
    pub fn as_str(self) -> &'static str {
        match self {
            CostKind::Model => "model",
            CostKind::Tool => "tool",
            CostKind::Subagent => "subagent",
            CostKind::Retry => "retry",
        }
    }
}

/// One reconcilable line item. `event_id` is what makes FR-42 checkable:
/// every line must point at exactly one event.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CostEntry {
    pub event_id: String,
    pub kind: CostKind,
    pub label: String,
    pub cu: f64,
    pub tokens_in: u64,
    pub tokens_out: u64,
    pub seconds: f64,
    pub peak_mem_mb: f64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CostReport {
    pub entries: Vec<CostEntry>,
    pub total_cu: f64,
}

impl CostReport {
    pub fn push(&mut self, e: CostEntry) {
        self.total_cu += e.cu;
        self.entries.push(e);
    }

    pub fn by_kind(&self) -> Vec<(CostKind, f64)> {
        let mut out = Vec::new();
        for k in [CostKind::Model, CostKind::Tool, CostKind::Subagent, CostKind::Retry] {
            let sum: f64 = self.entries.iter().filter(|e| e.kind == k).map(|e| e.cu).sum();
            out.push((k, sum));
        }
        out
    }

    /// FR-40 acceptance: the four dimensions sum to the total within 1%.
    pub fn dimensions_reconcile(&self) -> bool {
        let sum: f64 = self.by_kind().iter().map(|(_, v)| *v).sum();
        if self.total_cu == 0.0 {
            return true;
        }
        (sum - self.total_cu).abs() / self.total_cu <= 0.01
    }

    /// FR-42 acceptance: every line is traceable to a unique event id.
    pub fn events_reconcile(&self) -> bool {
        use std::collections::HashSet;
        let ids: HashSet<&str> = self.entries.iter().map(|e| e.event_id.as_str()).collect();
        ids.len() == self.entries.len() && !self.entries.iter().any(|e| e.event_id.is_empty())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EstimateTier {
    /// Heuristic only; error may exceed 40%.
    Rough,
    /// History-backed interval; P50 shown, P90 on demand.
    Reference,
    /// Post-hoc calibrated; deviation should settle under 15%.
    Calibrated,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Estimate {
    pub p50: f64,
    pub p90: f64,
    pub tier: EstimateTier,
    pub note: String,
}

impl Estimate {
    /// FR-39: the interval must cover the actual value at least 80% of the time.
    pub fn covers(&self, actual: f64) -> bool {
        actual >= self.p50 * 0.5 && actual <= self.p90
    }

    pub fn rough(files: u64, avg_lines: u64, rounds: f64) -> Self {
        // Context grows with files·lines; each round costs output + wall time.
        let ctx_tokens = files as f64 * avg_lines as f64 * 8.0;
        let p50 = 0.02 * ctx_tokens * rounds + 0.05 * 900.0 * rounds + 0.60 * 45.0 * rounds;
        Self {
            p50,
            p90: p50 * 2.4,
            tier: EstimateTier::Rough,
            note: "粗估：基于文件数与平均行数的启发式，误差可能超过 40%".into(),
        }
    }

    pub fn from_history(p50: f64, p90: f64) -> Self {
        Self { p50, p90, tier: EstimateTier::Reference, note: "参考：同仓库同类任务历史区间".into() }
    }

    pub fn calibrated(p50: f64, p90: f64) -> Self {
        Self { p50, p90, tier: EstimateTier::Calibrated, note: "校准：已回写实际值".into() }
    }
}

/// Budget split across a session (8.3): parent keeps ≥25% for wrap-up,
/// children together may take at most 70% of what is left.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct BudgetSplit {
    pub parent_reserve_ratio: f64,
    pub child_total_ratio: f64,
}

impl Default for BudgetSplit {
    fn default() -> Self {
        Self { parent_reserve_ratio: 0.25, child_total_ratio: 0.70 }
    }
}

impl BudgetSplit {
    pub fn child_quota(&self, parent_remaining: f64) -> f64 {
        parent_remaining * self.child_total_ratio
    }

    /// Refuse a derivation that would starve the parent (FR-35 vs 8.3).
    pub fn validate_children(&self, parent_remaining: f64, children: &[f64]) -> Result<(), String> {
        let sum: f64 = children.iter().sum();
        let cap = self.child_quota(parent_remaining);
        if sum > cap {
            return Err(format!(
                "子预算合计 {sum:.1} 超过父级剩余 {parent_remaining:.1} 的 {:.0}% ({cap:.1})",
                self.child_total_ratio * 100.0
            ));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cu_formula_matches_spec() {
        let w = CuWeights::default();
        let u = Usage {
            prompt_tokens: 1000,
            completion_tokens: 500,
            total_tokens: 1500,
            thinking_tokens: 0,
            seconds: 60.0,
            peak_mem_mb: 8192.0,
            time_to_first_token_ms: None,
            queue_position: None,
        };
        // 20 + 25 + 36 + 0.10*8*1 = 81.8
        let cu = w.compute(&u);
        assert!((cu - 81.8).abs() < 1e-6, "got {cu}");
    }

    #[test]
    fn gate_pauses_at_threshold_not_after() {
        // Block tier sits at 100% of limit; the absolute cap is separate and
        // deliberately higher here so the two semantics stay distinguishable.
        let b = Budget { limit: 100.0, warn_ratio: 0.8, block_ratio: 1.0, hard_cap: 130.0 };
        assert_eq!(b.gate(50.0, 10.0), Gate::Ok);
        assert_eq!(b.gate(79.0, 2.0), Gate::Warn);
        assert_eq!(b.gate(95.0, 10.0), Gate::Block);
        assert_eq!(b.gate(125.0, 10.0), Gate::HardStop);
    }

    #[test]
    fn hard_cap_wins_when_equal_to_limit() {
        let b = Budget::new(100.0);
        assert_eq!(b.gate(95.0, 10.0), Gate::HardStop);
    }

    #[test]
    fn breakdown_reconciles() {
        let mut r = CostReport::default();
        for (i, k) in [CostKind::Model, CostKind::Tool, CostKind::Subagent, CostKind::Retry].iter().enumerate() {
            r.push(CostEntry {
                event_id: format!("e{i}"),
                kind: *k,
                label: "x".into(),
                cu: 10.0,
                tokens_in: 0,
                tokens_out: 0,
                seconds: 0.0,
                peak_mem_mb: 0.0,
            });
        }
        assert!(r.dimensions_reconcile());
        assert!(r.events_reconcile());
        assert_eq!(r.total_cu, 40.0);
    }

    #[test]
    fn child_quota_respects_parent_reserve() {
        let s = BudgetSplit::default();
        assert!(s.validate_children(100.0, &[30.0, 30.0]).is_ok());
        assert!(s.validate_children(100.0, &[40.0, 40.0]).is_err());
    }

    /// FR-38: the child's spend must appear in the parent's report as a
    /// subagent line item, and the total must equal the sum of the lines.
    #[test]
    fn subagent_lines_reconcile_into_the_total() {
        let mut r = CostReport::default();
        for i in 0..3u64 {
            r.push(CostEntry {
                event_id: format!("spawn-{i}"),
                kind: CostKind::Subagent,
                label: format!("子任务 {i}"),
                cu: 12.0 + i as f64,
                tokens_in: 500,
                tokens_out: 200,
                seconds: 2.0,
                peak_mem_mb: 0.0,
            });
        }
        assert!(r.events_reconcile());
        assert!(r.dimensions_reconcile());
        // 12 + 13 + 14
        assert!((r.total_cu - 39.0).abs() < 1e-6);
    }
}
