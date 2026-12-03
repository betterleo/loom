//! Declarative acceptance cases and traceability (FR-54..FR-60).
//!
//! A case is a file. Adding a file adds a case; no code changes. Every "pass"
//! must be backed by a real execution record with a signature.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::ids::{CaseId, RunId, SessionId};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum StepKind {
    /// Execute a command.
    Run,
    /// Write a file inside the isolated workdir.
    Write,
    /// Assert on a previous step's captured output.
    Expect,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct AcceptStep {
    pub kind: StepKind,
    #[serde(default)]
    pub command: Option<String>,
    #[serde(default)]
    pub path: Option<String>,
    #[serde(default)]
    pub content: Option<String>,
    #[serde(default)]
    pub timeout_s: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssertKind {
    ExitCode,
    Contains,
    NotContains,
    FileExists,
    FileAbsent,
    Equals,
    /// Passes when the haystack contains at least one of the listed needles
    /// (`value` is a JSON array of strings). For behavioural alternates whose
    /// exact output depends on how the case was invoked (nested vs direct).
    AnyContains,
    /// Passes when the haystack contains NONE of the listed needles
    /// (`value` is a JSON array of strings). Complement of `AnyContains`,
    /// for assertions that must hold under both direct and nested invocation.
    RejectContains,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Assertion {
    pub kind: AssertKind,
    #[serde(default)]
    pub target: Option<String>,
    pub value: Value,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct AcceptCase {
    pub id: CaseId,
    #[serde(default)]
    pub name: String,
    /// FR-57: the case declares what it covers; the reverse index is derived.
    #[serde(default)]
    pub requirement_ids: Vec<String>,
    #[serde(default)]
    pub tags: Vec<String>,
    pub steps: Vec<AcceptStep>,
    #[serde(default)]
    pub asserts: Vec<Assertion>,
    /// Declared flaky candidates are kept out of the main set until proven
    /// stable (FR-60).
    #[serde(default)]
    pub unstable: bool,
}

impl AcceptCase {
    pub fn validate(&self) -> Result<(), String> {
        if self.steps.is_empty() {
            return Err(format!("用例 {} 没有步骤", self.id));
        }
        if self.requirement_ids.is_empty() {
            return Err(format!("用例 {} 未声明覆盖的需求编号", self.id));
        }
        for (i, s) in self.steps.iter().enumerate() {
            match s.kind {
                StepKind::Run if s.command.is_none() => {
                    return Err(format!("用例 {} 第 {} 步 run 缺少 command", self.id, i + 1))
                }
                StepKind::Write if s.path.is_none() => {
                    return Err(format!("用例 {} 第 {} 步 write 缺少 path", self.id, i + 1))
                }
                _ => {}
            }
        }
        if self.asserts.is_empty() {
            return Err(format!("用例 {} 没有任何断言", self.id));
        }
        Ok(())
    }

    pub fn parse_toml(text: &str) -> Result<Self, String> {
        let c: AcceptCase = toml::from_str(text).map_err(|e| format!("用例 TOML 解析失败: {e}"))?;
        c.validate()?;
        Ok(c)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CaseStatus {
    Pass,
    Fail,
    Skipped,
    Error,
    /// Repeated executions disagreed; isolated out of the main set.
    Unstable,
}

impl CaseStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            CaseStatus::Pass => "pass",
            CaseStatus::Fail => "fail",
            CaseStatus::Skipped => "skipped",
            CaseStatus::Error => "error",
            CaseStatus::Unstable => "unstable",
        }
    }
}

/// One execution record. `signature` covers the canonical body so a hand-edited
/// result file fails verification (FR-60).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CaseResult {
    pub run_id: RunId,
    pub case_id: CaseId,
    pub requirement_ids: Vec<String>,
    pub status: CaseStatus,
    pub duration_ms: u64,
    #[serde(default)]
    pub exit_code: Option<i32>,
    #[serde(default)]
    pub evidence: Vec<String>,
    #[serde(default)]
    pub commit_ref: String,
    #[serde(default)]
    pub session_id: Option<SessionId>,
    pub signature: String,
}

impl CaseResult {
    /// Fields covered by the signature. Excludes `signature` itself.
    pub fn signing_body(&self) -> String {
        format!(
            "{}|{}|{}|{}|{}|{}|{}|{}",
            self.run_id,
            self.case_id,
            self.requirement_ids.join(","),
            self.status.as_str(),
            self.duration_ms,
            self.exit_code.map(|c| c.to_string()).unwrap_or_default(),
            self.commit_ref,
            self.evidence.join("\u{1f}")
        )
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AcceptReport {
    pub run_id: RunId,
    pub started_at: DateTime<Utc>,
    #[serde(default)]
    pub finished_at: Option<DateTime<Utc>>,
    pub results: Vec<CaseResult>,
    /// FR-60: results whose repeated executions disagreed.
    #[serde(default)]
    pub unstable: Vec<CaseId>,
}

impl AcceptReport {
    pub fn new() -> Self {
        Self {
            run_id: RunId::new(),
            started_at: Utc::now(),
            finished_at: None,
            results: vec![],
            unstable: vec![],
        }
    }

    pub fn counts(&self) -> (usize, usize, usize) {
        let pass = self.results.iter().filter(|r| r.status == CaseStatus::Pass).count();
        let fail = self.results.iter().filter(|r| matches!(r.status, CaseStatus::Fail | CaseStatus::Error)).count();
        let skip = self.results.iter().filter(|r| r.status == CaseStatus::Skipped).count();
        (pass, fail, skip)
    }

    /// FR-57: reverse traceability. Any requirement with no case is listed.
    pub fn coverage(&self, all_requirements: &[String]) -> Coverage {
        let mut covered = std::collections::BTreeSet::new();
        for r in &self.results {
            if r.status == CaseStatus::Pass {
                for req in &r.requirement_ids {
                    // Only count requirements in the gate's denominator
                    // (non-deferred). A passing case for a deferred FR still
                    // shows in the report, but doesn't inflate the ratio.
                    if all_requirements.iter().any(|a| a == req) {
                        covered.insert(req.clone());
                    }
                }
            }
        }
        let uncovered: Vec<String> = all_requirements
            .iter()
            .filter(|r| !covered.contains(*r))
            .cloned()
            .collect();
        let ratio = if all_requirements.is_empty() {
            1.0
        } else {
            (all_requirements.len() - uncovered.len()) as f64 / all_requirements.len() as f64
        };
        let deferred: Vec<String> = full_requirement_ids()
            .iter()
            .filter(|id| deferred(id) && !all_requirements.iter().any(|a| a.as_str() == id.as_str()))
            .cloned()
            .collect();
        Coverage { total: all_requirements.len(), covered: covered.len(), uncovered, ratio, deferred }
    }

    /// FR-56: human report + structured data, every line locatable.
    pub fn render_text(&self) -> String {
        let (p, f, s) = self.counts();
        let mut out = format!("验收报告 {}  通过 {p} / 失败 {f} / 跳过 {s}\n", self.run_id);
        for r in &self.results {
            out.push_str(&format!(
                "  [{}] {}  ({} ms)  需求: {}\n",
                r.status.as_str(),
                r.case_id,
                r.duration_ms,
                r.requirement_ids.join(",")
            ));
        }
        if !self.unstable.is_empty() {
            out.push_str(&format!(
                "不稳定用例（已移出主集）: {}\n",
                self.unstable.iter().map(|c| c.to_string()).collect::<Vec<_>>().join(", ")
            ));
        }
        out
    }
}

impl Default for AcceptReport {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Coverage {
    pub total: usize,
    pub covered: usize,
    pub uncovered: Vec<String>,
    pub ratio: f64,
    /// Deferred requirements (out of scope for the gate denominator). Listed
    /// so the report shows *why* the denominator is smaller than the SRS.
    #[serde(default)]
    pub deferred: Vec<String>,
}

/// The full v1.1 requirement inventory, minus [`deferred_requirement_ids`].
/// This is the gate's denominator: the 70% threshold applies to what was
/// actually promised for delivery, not to deferred items.
pub fn all_requirement_ids() -> Vec<String> {
    full_requirement_ids()
        .iter()
        .filter(|id| !deferred(id))
        .cloned()
        .collect()
}

/// The complete v1.2 inventory (73 FR + 10 NFR), including deferred items.
/// FR-69..73 are v1.2 additions (MCP, Skill, hooks, comm, browser).
pub fn full_requirement_ids() -> Vec<String> {
    let mut v: Vec<String> = (1..=73).map(|i| format!("FR-{i:02}")).collect();
    v.extend((1..=10).map(|i| format!("NFR-{i:02}")));
    v
}

/// True when `id` is deferred from v1 delivery (see `loom-accept`'s
/// `tracked`). Deferred ids stay out of the gate denominator but
/// are still listed in reports so the omission is visible.
pub fn deferred(id: &str) -> bool {
    EXCEPTIONS
        .get()
        .map(|e| e.iter().any(|x| x == id))
        .unwrap_or(false)
}

/// `loom-accept` registers the deferred list at startup. `loom-core` owns the
/// gate math, so the registry lives here to avoid a circular dependency.
static EXCEPTIONS: std::sync::OnceLock<Vec<String>> = std::sync::OnceLock::new();

/// Register the deferred requirement ids. Idempotent in the expected
/// single-caller usage; a second `set` is a no-op (OnceLock keeps the first).
pub fn set_deferred(ids: &[&str]) {
    let _ = EXCEPTIONS.set(ids.iter().map(|s| s.to_string()).collect());
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = r#"
id = "case-1"
name = "示例"
requirement_ids = ["FR-27"]

[[steps]]
kind = "run"
command = "true"

[[asserts]]
kind = "exit_code"
value = 0
"#;

    #[test]
    fn parses_declarative_case() {
        let c = AcceptCase::parse_toml(SAMPLE).unwrap();
        assert_eq!(c.steps.len(), 1);
        assert_eq!(c.requirement_ids, vec!["FR-27"]);
    }

    #[test]
    fn rejects_case_without_requirements() {
        let bad = SAMPLE.replace("requirement_ids = [\"FR-27\"]", "");
        assert!(AcceptCase::parse_toml(&bad).is_err());
    }

    #[test]
    fn coverage_lists_uncovered() {
        let mut rep = AcceptReport::new();
        rep.results.push(CaseResult {
            run_id: RunId::new(),
            case_id: CaseId::from("c1"),
            requirement_ids: vec!["FR-01".into()],
            status: CaseStatus::Pass,
            duration_ms: 1,
            exit_code: Some(0),
            evidence: vec![],
            commit_ref: "abc".into(),
            session_id: None,
            signature: String::new(),
        });
        let cov = rep.coverage(&["FR-01".into(), "FR-02".into()]);
        assert_eq!(cov.uncovered, vec!["FR-02"]);
        assert!((cov.ratio - 0.5).abs() < 1e-9);
    }

    #[test]
    fn requirement_inventory_is_83_items() {
        assert_eq!(full_requirement_ids().len(), 83);
        // No exceptions registered in this crate: the gate denominator is
        // the full inventory until loom-accept narrows it.
        assert_eq!(all_requirement_ids().len(), 83);
    }
}
