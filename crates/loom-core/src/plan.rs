//! Structured plan (FR-25, FR-31).
//!
//! No plan, no execution. The plan is a first-class artifact: it can be shown,
//! edited, confirmed, and hashed into a checkpoint.

use serde::{Deserialize, Serialize};

use crate::ids::{PlanId, StepId};
use crate::util::now_rfc3339;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct PlanStep {
    pub id: StepId,
    pub goal: String,
    #[serde(default)]
    pub files: Vec<String>,
    /// Acceptance commands for this step. Non-empty is enforced by `validate`.
    #[serde(default)]
    pub verify: Vec<String>,
    #[serde(default)]
    pub estimated_cu: f64,
    /// Non-idempotent steps must run after a checkpoint (FR-47).
    #[serde(default)]
    pub idempotent: bool,
    #[serde(default)]
    pub writes: bool,
}

impl PlanStep {
    pub fn new(goal: impl Into<String>) -> Self {
        Self {
            id: StepId::new(),
            goal: goal.into(),
            files: vec![],
            verify: vec![],
            estimated_cu: 0.0,
            idempotent: true,
            writes: false,
        }
    }

    pub fn with_files(mut self, files: Vec<String>) -> Self {
        self.files = files;
        self
    }

    pub fn with_verify(mut self, cmds: Vec<String>) -> Self {
        self.verify = cmds;
        self
    }

    pub fn writing(mut self) -> Self {
        self.writes = true;
        self.idempotent = false;
        self
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Plan {
    pub id: PlanId,
    pub task: String,
    pub steps: Vec<PlanStep>,
    #[serde(default)]
    pub estimated_cu: f64,
    pub created_at: String,
    #[serde(default)]
    pub confirmed: bool,
    #[serde(default)]
    pub confirmed_by: Option<String>,
}

impl Plan {
    pub fn new(task: impl Into<String>, steps: Vec<PlanStep>) -> Self {
        let estimated_cu = steps.iter().map(|s| s.estimated_cu).sum();
        Self {
            id: PlanId::new(),
            task: task.into(),
            steps,
            estimated_cu,
            created_at: now_rfc3339(),
            confirmed: false,
            confirmed_by: None,
        }
    }

    /// FR-25: every step needs a goal and an acceptance command; the plan needs
    /// at least one step. Refusing here is what makes "无计划不得执行" real.
    pub fn validate(&self) -> Result<(), String> {
        if self.steps.is_empty() {
            return Err("计划没有任何步骤".into());
        }
        for (i, s) in self.steps.iter().enumerate() {
            if s.goal.trim().is_empty() {
                return Err(format!("第 {} 步缺少目标", i + 1));
            }
            if s.verify.is_empty() {
                return Err(format!("第 {} 步缺少验收命令", i + 1));
            }
        }
        Ok(())
    }

    /// Step ids are stable across re-plans of the same task shape, which is
    /// what lets `resume` skip completed work by id + result hash (FR-46).
    pub fn step_by_id(&self, id: &StepId) -> Option<&PlanStep> {
        self.steps.iter().find(|s| &s.id == id)
    }

    pub fn total_verify_commands(&self) -> usize {
        self.steps.iter().map(|s| s.verify.len()).sum()
    }

    pub fn render(&self) -> String {
        let mut out = format!("计划 {}（{} 步，预估 {:.1} CU）\n", self.id, self.steps.len(), self.estimated_cu);
        for (i, s) in self.steps.iter().enumerate() {
            out.push_str(&format!("{}. {}  [{}]\n", i + 1, s.goal, s.id));
            if !s.files.is_empty() {
                out.push_str(&format!("   文件: {}\n", s.files.join(", ")));
            }
            out.push_str(&format!("   验收: {}\n", s.verify.join(" && ")));
        }
        out
    }
}

/// Strict JSON schema used when asking the model for a plan. Keeping this in
/// core means every backend is constrained to the same shape (FR-06).
pub fn plan_json_schema() -> serde_json::Value {
    serde_json::json!({
        "type": "object",
        "additionalProperties": false,
        "required": ["steps"],
        "properties": {
            "steps": {
                "type": "array",
                "minItems": 1,
                "items": {
                    "type": "object",
                    "additionalProperties": false,
                    "required": ["goal", "files", "verify"],
                    "properties": {
                        "goal": {"type": "string"},
                        "files": {"type": "array", "items": {"type": "string"}},
                        "verify": {"type": "array", "items": {"type": "string"}, "minItems": 1},
                        "writes": {"type": "boolean"}
                    }
                }
            }
        }
    })
}

/// Parse a model-produced plan, tolerating a fenced code block but not
/// tolerating a malformed structure. Failure means "clarify", never "guess".
pub fn parse_plan(task: &str, raw: &str) -> Result<Plan, String> {
    let json = strip_fence(raw);
    let v: serde_json::Value =
        serde_json::from_str(&json).map_err(|e| format!("计划不是合法 JSON: {e}"))?;
    let arr = v
        .get("steps")
        .and_then(|s| s.as_array())
        .ok_or_else(|| "计划缺少 steps 数组".to_string())?;
    if arr.is_empty() {
        return Err("计划 steps 为空".into());
    }
    let mut steps = Vec::new();
    for (i, s) in arr.iter().enumerate() {
        let goal = s
            .get("goal")
            .and_then(|g| g.as_str())
            .ok_or_else(|| format!("第 {} 步缺少 goal", i + 1))?;
        let files: Vec<String> = s
            .get("files")
            .and_then(|f| f.as_array())
            .map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect())
            .unwrap_or_default();
        let verify: Vec<String> = s
            .get("verify")
            .and_then(|f| f.as_array())
            .map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect())
            .unwrap_or_default();
        if verify.is_empty() {
            return Err(format!("第 {} 步缺少验收命令", i + 1));
        }
        let writes = s.get("writes").and_then(|w| w.as_bool()).unwrap_or(false);
        let mut st = PlanStep::new(goal).with_files(files).with_verify(verify);
        if writes {
            st = st.writing();
        }
        steps.push(st);
    }
    let plan = Plan::new(task, steps);
    plan.validate()?;
    Ok(plan)
}

fn strip_fence(s: &str) -> String {
    let t = s.trim();
    if let Some(rest) = t.strip_prefix("```") {
        let rest = rest.splitn(2, '\n').nth(1).unwrap_or(rest);
        let end = rest.rfind("```").unwrap_or(rest.len());
        return rest[..end].trim().to_string();
    }
    t.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_plan_without_verify() {
        let p = Plan::new("t", vec![PlanStep::new("do it")]);
        assert!(p.validate().is_err());
    }

    #[test]
    fn parses_fenced_plan() {
        let raw = "```json\n{\"steps\":[{\"goal\":\"add fn\",\"files\":[\"a.rs\"],\"verify\":[\"cargo test\"]}]}\n```";
        let p = parse_plan("add", raw).unwrap();
        assert_eq!(p.steps.len(), 1);
        assert_eq!(p.steps[0].verify, vec!["cargo test"]);
    }

    #[test]
    fn refuses_empty_steps() {
        assert!(parse_plan("t", "{\"steps\":[]}").is_err());
    }

    #[test]
    fn writing_step_is_not_idempotent() {
        let s = PlanStep::new("x").with_verify(vec!["true".into()]).writing();
        assert!(!s.idempotent);
    }
}
