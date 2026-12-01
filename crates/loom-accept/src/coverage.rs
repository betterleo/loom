//! Reverse traceability and the release gate (FR-57, FR-58).
//!
//! Coverage counts only requirements backed by a *passing, executed* case. A
//! generated test that never ran, or ran and failed, contributes nothing —
//! which is exactly the rule that makes the number worth trusting.

use std::collections::BTreeMap;

use loom_core::accept::{all_requirement_ids, AcceptReport, CaseStatus, Coverage};
use loom_core::ids::CaseId;

#[derive(Debug, Clone)]
pub struct CoverageGate {
    pub coverage: Coverage,
    pub threshold: f64,
    /// Requirements that passed but whose case also covers other ids, kept for
    /// the reverse index display.
    pub reverse: BTreeMap<String, Vec<CaseId>>,
    pub blocked: bool,
    pub reason: Option<String>,
}

impl CoverageGate {
    pub fn explain(&self) -> String {
        let mut s = format!(
            "需求覆盖 {}/{}（{:.1}%），阈值 {:.1}%\n",
            self.coverage.covered,
            self.coverage.total,
            self.coverage.ratio * 100.0,
            self.threshold * 100.0
        );
        if !self.coverage.uncovered.is_empty() {
            let shown: Vec<&String> = self.coverage.uncovered.iter().take(24).collect();
            s.push_str(&format!(
                "未覆盖：{}{}\n",
                shown.iter().map(|s| s.as_str()).collect::<Vec<_>>().join(", "),
                if self.coverage.uncovered.len() > shown.len() {
                    format!(" …共 {} 项", self.coverage.uncovered.len())
                } else {
                    String::new()
                }
            ));
        }
        if !self.coverage.deferred.is_empty() {
            s.push_str(&format!(
                "延期（不计入分母）：{}\n",
                self.coverage.deferred.join(", ")
            ));
        }
        match &self.reason {
            Some(r) if self.blocked => s.push_str(&format!("发布被阻断：{r}\n")),
            _ => s.push_str("发布闸门通过\n"),
        }
        s
    }
}

pub fn requirement_index(report: &AcceptReport) -> BTreeMap<String, Vec<CaseId>> {
    let mut map: BTreeMap<String, Vec<CaseId>> = BTreeMap::new();
    for r in &report.results {
        if r.status != CaseStatus::Pass {
            continue;
        }
        for req in &r.requirement_ids {
            let entries = map.entry(req.clone()).or_default();
            if !entries.contains(&r.case_id) {
                entries.push(r.case_id.clone());
            }
        }
    }
    map
}

/// Build the gate from a run. `threshold` is a ratio in 0..=1.
pub fn gate(report: &AcceptReport, threshold: f64) -> CoverageGate {
    let coverage = report.coverage(&all_requirement_ids());
    let blocked = coverage.ratio + f64::EPSILON < threshold;
    let reason = if blocked {
        Some(format!(
            "覆盖率 {:.1}% 低于阈值 {:.1}%，{} 项需求没有通过的用例",
            coverage.ratio * 100.0,
            threshold * 100.0,
            coverage.uncovered.len()
        ))
    } else {
        None
    };
    CoverageGate {
        coverage,
        threshold,
        reverse: requirement_index(report),
        blocked,
        reason,
    }
}

/// Which requirements only have failing/skipped cases — useful when repairing
/// the suite, since "uncovered" and "attempted but broken" are different.
pub fn attempted_but_unbacked(report: &AcceptReport) -> BTreeMap<String, Vec<String>> {
    let mut map: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for r in &report.results {
        if r.status == CaseStatus::Pass {
            continue;
        }
        for req in &r.requirement_ids {
            map.entry(req.clone())
                .or_default()
                .push(format!("{}[{}]", r.case_id, r.status.as_str()));
        }
    }
    map
}

#[cfg(test)]
mod tests {
    use super::*;
    use loom_core::accept::CaseResult;
    use loom_core::ids::RunId;

    fn report(status: CaseStatus, reqs: &[&str]) -> AcceptReport {
        let mut rep = AcceptReport::new();
        let run_id: RunId = rep.run_id.clone();
        for (i, req) in reqs.iter().enumerate() {
            rep.results.push(CaseResult {
                run_id: run_id.clone(),
                case_id: CaseId::from(format!("case-{i}")),
                requirement_ids: vec![req.to_string()],
                status,
                duration_ms: 1,
                exit_code: Some(0),
                evidence: vec![],
                commit_ref: String::new(),
                session_id: None,
                signature: String::new(),
            });
        }
        rep
    }

    #[test]
    fn gate_passes_when_the_ratio_meets_the_threshold() {
        let rep = report(CaseStatus::Pass, &["FR-01", "FR-02"]);
        // 2/78 ≈ 2.6%; a 2% gate is met.
        let g = gate(&rep, 0.02);
        assert!(!g.blocked);
        assert!(g.explain().contains("发布闸门通过"));
    }

    #[test]
    fn gate_blocks_when_ratio_is_low() {
        let rep = report(CaseStatus::Pass, &["FR-01"]);
        let g = gate(&rep, 0.5);
        assert!(g.blocked);
        assert!(g.explain().contains("发布被阻断"));
        assert!(g.explain().contains("FR-02"));
    }

    #[test]
    fn only_passing_cases_count_as_coverage() {
        let rep = report(CaseStatus::Fail, &["FR-01"]);
        let g = gate(&rep, 0.0);
        assert_eq!(g.coverage.covered, 0);
        assert!(g.coverage.uncovered.contains(&"FR-01".to_string()));

        let rep = report(CaseStatus::Unstable, &["FR-01"]);
        let g = gate(&rep, 0.0);
        assert_eq!(g.coverage.covered, 0);
    }

    #[test]
    fn attempted_but_unbacked_separates_broken_from_missing() {
        let rep = report(CaseStatus::Fail, &["FR-09"]);
        let m = attempted_but_unbacked(&rep);
        assert_eq!(m["FR-09"], vec!["case-0[fail]".to_string()]);
    }

    #[test]
    fn reverse_index_lists_cases_per_requirement() {
        let rep = report(CaseStatus::Pass, &["FR-01", "FR-01"]);
        let idx = requirement_index(&rep);
        assert_eq!(idx["FR-01"].len(), 2);
    }
}
