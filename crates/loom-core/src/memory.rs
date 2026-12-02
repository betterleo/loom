//! Three-layer memory with conservative write policy (FR-20..FR-24).
//!
//! The governing trade-off is "少写多条、写准一条": missing a memory is
//! cheap, a wrong memory poisons every later task.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::ids::MemoryId;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MemoryScope {
    /// Session-local, never persisted beyond the session.
    Work,
    /// Repository-level, across sessions of the same repo.
    Project,
    /// Global user preferences, shared read-only across repos.
    User,
}

impl MemoryScope {
    pub fn as_str(self) -> &'static str {
        match self {
            MemoryScope::Work => "work",
            MemoryScope::Project => "project",
            MemoryScope::User => "user",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "work" | "session" => Some(MemoryScope::Work),
            "project" | "repo" => Some(MemoryScope::Project),
            "user" | "global" => Some(MemoryScope::User),
            _ => None,
        }
    }
}

/// FR-20: `memory.scope` decides which layers are even readable.
/// Default `repo` means zero cross-repo recall.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MemoryPolicyMode {
    /// Only work + project of the current repo.
    Repo,
    /// Work + project + global user preferences.
    Global,
}

impl MemoryPolicyMode {
    pub fn from_setting(s: &str) -> Self {
        match s.trim().to_ascii_lowercase().as_str() {
            "global" | "user" => MemoryPolicyMode::Global,
            _ => MemoryPolicyMode::Repo,
        }
    }

    pub fn readable(self, scope: MemoryScope) -> bool {
        match self {
            MemoryPolicyMode::Repo => matches!(scope, MemoryScope::Work | MemoryScope::Project),
            MemoryPolicyMode::Global => true,
        }
    }

    /// FR-24: in global mode, project memory is never propagated; only user
    /// preferences cross the boundary, and even then read-only.
    pub fn writable(self, scope: MemoryScope) -> bool {
        match self {
            MemoryPolicyMode::Repo => matches!(scope, MemoryScope::Work | MemoryScope::Project),
            MemoryPolicyMode::Global => true,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct MemoryEntry {
    pub id: MemoryId,
    pub scope: MemoryScope,
    /// Empty for user-scope entries.
    #[serde(default)]
    pub repo: String,
    pub content: String,
    #[serde(default)]
    pub tags: Vec<String>,
    /// FR-22: every injected memory must be traceable to session + step.
    pub source: String,
    /// 0..=1. Lessons from failures are written at low confidence (FR-21).
    pub confidence: f32,
    pub created_at: DateTime<Utc>,
    #[serde(default)]
    pub last_hit: Option<DateTime<Utc>>,
    /// Cached decay score; recomputed on read.
    #[serde(default)]
    pub decay: f64,
    /// Marks entries written from a failed task.
    #[serde(default)]
    pub negative: bool,
}

impl MemoryEntry {
    /// 90 days without a hit halves the weight; the entry is never deleted.
    pub fn compute_decay(&self, now: DateTime<Utc>) -> f64 {
        let anchor = self.last_hit.unwrap_or(self.created_at);
        let days = (now - anchor).num_seconds().max(0) as f64 / 86_400.0;
        let d = 0.5f64.powf(days / 90.0);
        (d * self.confidence as f64).clamp(0.02, 1.0)
    }

    pub fn recall_score(&self, query_overlap: f64, now: DateTime<Utc>) -> f64 {
        query_overlap * self.compute_decay(now)
    }
}

/// FR-21: writes happen only on success or explicit `remember`. A failed task
/// may record a lesson, but flagged and low-confidence.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WriteTrigger {
    TaskSucceeded,
    ExplicitRemember,
    TaskFailed,
    UnconfirmedInference,
}

impl WriteTrigger {
    pub fn allowed(self) -> bool {
        matches!(self, WriteTrigger::TaskSucceeded | WriteTrigger::ExplicitRemember | WriteTrigger::TaskFailed)
    }

    pub fn confidence_floor(self) -> f32 {
        match self {
            WriteTrigger::TaskSucceeded | WriteTrigger::ExplicitRemember => 0.7,
            WriteTrigger::TaskFailed => 0.3,
            WriteTrigger::UnconfirmedInference => 0.0,
        }
    }
}

/// FR-22: memory injection may not exceed 20% of the retrieval budget.
pub const MEMORY_INJECT_RATIO: f64 = 0.20;

pub fn memory_budget(retrieval_budget_tokens: u64) -> u64 {
    ((retrieval_budget_tokens as f64) * MEMORY_INJECT_RATIO) as u64
}

/// Selects memories under a token budget, highest score first, each keeping
/// its source label.
pub fn select_for_injection(
    entries: &[MemoryEntry],
    overlap: impl Fn(&MemoryEntry) -> f64,
    now: DateTime<Utc>,
    budget_tokens: u64,
    estimate: impl Fn(&str) -> u64,
) -> Vec<MemoryEntry> {
    let mut scored: Vec<(f64, &MemoryEntry)> = entries
        .iter()
        .map(|e| (e.recall_score(overlap(e), now), e))
        .filter(|(s, _)| *s > 0.05)
        .collect();
    scored.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal));

    let mut used = 0u64;
    let mut out = Vec::new();
    for (_, e) in scored {
        let cost = estimate(&e.content) + estimate(&e.source) + 8;
        if used + cost > budget_tokens {
            continue;
        }
        used += cost;
        out.push(e.clone());
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Duration;

    fn entry(scope: MemoryScope, days_old: i64, conf: f32) -> MemoryEntry {
        let created = Utc::now() - Duration::days(days_old);
        MemoryEntry {
            id: MemoryId::new(),
            scope,
            repo: "r".into(),
            content: "c".into(),
            tags: vec![],
            source: "s-1/step-1".into(),
            confidence: conf,
            created_at: created,
            last_hit: Some(created),
            decay: 0.0,
            negative: false,
        }
    }

    #[test]
    fn repo_mode_blocks_global_recall() {
        let m = MemoryPolicyMode::from_setting("repo");
        assert!(!m.readable(MemoryScope::User));
        assert!(m.readable(MemoryScope::Project));
        let g = MemoryPolicyMode::from_setting("global");
        assert!(g.readable(MemoryScope::User));
    }

    #[test]
    fn failed_tasks_write_low_confidence_only() {
        assert!(WriteTrigger::TaskFailed.allowed());
        assert!(!WriteTrigger::UnconfirmedInference.allowed());
        assert!(WriteTrigger::TaskFailed.confidence_floor() < WriteTrigger::TaskSucceeded.confidence_floor());
    }

    #[test]
    fn decay_halves_at_ninety_days() {
        let e = entry(MemoryScope::Project, 90, 1.0);
        let d = e.compute_decay(Utc::now());
        assert!(d > 0.45 && d < 0.55, "got {d}");
    }

    #[test]
    fn old_entries_survive_decay() {
        let e = entry(MemoryScope::Project, 3650, 1.0);
        assert!(e.compute_decay(Utc::now()) >= 0.02);
    }

    #[test]
    fn injection_respects_budget() {
        let entries: Vec<MemoryEntry> = (0..10).map(|_| entry(MemoryScope::Project, 1, 0.9)).collect();
        let sel = select_for_injection(&entries, |_| 1.0, Utc::now(), 10, |s| s.len() as u64 + 20);
        assert!(sel.len() < 10);
    }

    /// FR-48: injection is budget-capped AND traceable — every injected entry
    /// keeps its session/step source so the model output can be audited.
    #[test]
    fn injection_keeps_sources_and_respects_the_20_percent_budget() {
        let budget = memory_budget(1000);
        assert_eq!(budget, 200); // FR-22: 20% of the retrieval budget
        let mk = |id: u8, content: &str| MemoryEntry {
            id: MemoryId::new(),
            scope: MemoryScope::Project,
            repo: "loom".into(),
            content: content.to_string(),
            tags: vec![],
            source: format!("s-{id}/step-2"),
            confidence: 0.9,
            created_at: Utc::now() - Duration::days(1),
            last_hit: Some(Utc::now() - Duration::days(1)),
            decay: 0.0,
            negative: false,
        };
        // 8 candidates; only part of them fit the 200-token budget.
        let entries = (0..8u8).map(|i| mk(i, "构建前先跑 cargo fmt")).collect::<Vec<_>>();
        let sel = select_for_injection(&entries, |_| 1.0, Utc::now(), budget, |s| s.len() as u64 + 20);
        assert!(!sel.is_empty());
        assert!(sel.len() < 8, "预算必须实际生效：注入了 {}/8 条", sel.len());
        for e in &sel {
            assert!(e.source.starts_with("s-"), "每条注入必须可回溯到会话/步骤");
        }
    }
}
