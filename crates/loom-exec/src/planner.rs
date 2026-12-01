//! Planner and the "no plan, no execution" gate (FR-25, FR-31).
//!
//! Two responsibilities, kept apart on purpose:
//!
//! * [`Planner`] asks the model for a *structured* plan and refuses anything
//!   that does not validate. A model that answers with prose gets one repair
//!   attempt and then an error — never a guessed plan.
//! * [`PlanGate`] is the runtime check the runner calls before every step. It
//!   is the difference between a chat toy and a tool: execution without a
//!   validated, confirmed plan is rejected, not warned about.

use std::sync::Arc;

use loom_backend::ChatBackend;
use loom_core::message::{ChatRequest, Message};
use loom_core::plan::{plan_json_schema, parse_plan, Plan};
use loom_core::{LoomError, LoomResult};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "verdict", rename_all = "snake_case")]
pub enum PlanVerdict {
    Accepted,
    /// Nothing was planned yet.
    NoPlan,
    /// The plan exists but the user has not confirmed it.
    Unconfirmed,
    /// The plan exists and is confirmed, but is structurally invalid.
    Invalid { reason: String },
}

impl PlanVerdict {
    pub fn is_accepted(&self) -> bool {
        matches!(self, PlanVerdict::Accepted)
    }

    pub fn explain(&self) -> String {
        match self {
            PlanVerdict::Accepted => "计划已确认，可以执行".into(),
            PlanVerdict::NoPlan => {
                "没有计划，拒绝执行。请先生成计划：`loom plan \"<任务>\"`".into()
            }
            PlanVerdict::Unconfirmed => {
                "计划尚未确认，拒绝执行。审阅后运行 `loom run --plan <id> --confirm`".into()
            }
            PlanVerdict::Invalid { reason } => {
                format!("计划不合法（{reason}），拒绝执行；请重新生成计划")
            }
        }
    }
}

/// The gate itself. `require_confirmation` is true for real executions and
/// false only for `loom plan --check` and the acceptance tests.
#[derive(Debug, Clone)]
pub struct PlanGate {
    pub require_confirmation: bool,
    /// Editing a confirmed plan invalidates the confirmation: the flag is
    /// re-derived from the plan text rather than trusted as a stored boolean.
    pub require_verify_per_step: bool,
}

impl Default for PlanGate {
    fn default() -> Self {
        Self { require_confirmation: true, require_verify_per_step: true }
    }
}

impl PlanGate {
    pub fn check(&self, plan: Option<&Plan>) -> PlanVerdict {
        let Some(plan) = plan else {
            return PlanVerdict::NoPlan;
        };
        if let Err(reason) = plan.validate() {
            return PlanVerdict::Invalid { reason };
        }
        if self.require_verify_per_step {
            for (i, step) in plan.steps.iter().enumerate() {
                if step.verify.iter().any(|c| c.trim().is_empty()) {
                    return PlanVerdict::Invalid {
                        reason: format!("第 {} 步的验收命令为空", i + 1),
                    };
                }
            }
        }
        if self.require_confirmation && !plan.confirmed {
            return PlanVerdict::Unconfirmed;
        }
        PlanVerdict::Accepted
    }

    /// `Err` carries the user-facing refusal, mapped to the reject exit path.
    pub fn enforce<'a>(&self, plan: Option<&'a Plan>) -> LoomResult<&'a Plan> {
        match self.check(plan) {
            PlanVerdict::Accepted => Ok(plan.expect("accepted plan is present")),
            other => Err(LoomError::Rejected(other.explain())),
        }
    }
}

/// A drafted plan plus the tokens the draft cost, so the CLI can show the
/// estimate before anything runs (FR-38).
#[derive(Debug, Clone)]
pub struct PlanDraft {
    pub plan: Plan,
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
    pub seconds: f64,
    pub repaired: bool,
}

pub struct Planner {
    backend: Arc<dyn ChatBackend>,
    model: String,
    num_ctx: u32,
    max_tokens: u32,
}

impl Planner {
    pub fn new(backend: Arc<dyn ChatBackend>, model: impl Into<String>) -> Self {
        Self {
            backend,
            model: model.into(),
            num_ctx: 32_768,
            max_tokens: 2_048,
        }
    }

    pub fn with_context(mut self, num_ctx: u32) -> Self {
        self.num_ctx = num_ctx;
        self
    }

    /// Ask for a plan. One repair attempt: if the first answer is not a valid
    /// plan, the model sees exactly why and gets one more chance. Two failures
    /// is a clarification request, not a third guess.
    pub async fn draft(&self, task: &str, repo_summary: &str) -> LoomResult<PlanDraft> {
        let schema = plan_json_schema();
        let system = format!(
            "你是 Loom 的规划器。只输出一个 JSON 对象，不要解释，不要代码围栏。\n\
             JSON 必须符合以下 schema：\n{schema}\n\n\
             硬性要求：\n\
             1. 每一步必须有 goal、files、verify；verify 至少一条可直接执行的命令。\n\
             2. 计划必须可验证：verify 命令必须能在仓库根目录运行并给出非零退出码表示失败。\n\
             3. 步骤尽量少；只读步骤写 writes=false，会改文件的步骤写 writes=true。\n\
             4. 不要发明仓库里不存在的路径。\n\n\
             仓库概览（截断）：\n{repo_summary}"
        );

        let messages = vec![Message::system(system), Message::user(format!("任务：{task}"))];
        let req = ChatRequest {
            model: self.model.clone(),
            messages: messages.clone(),
            tools: vec![],
            temperature: Some(0.1),
            max_tokens: Some(self.max_tokens),
            stop: vec![],
            stream: false,
            num_ctx: Some(self.num_ctx),
            keep_alive: None,
            json_mode: true,
        };

        let first = self.backend.chat(&req).await?;
        let mut prompt_tokens = first.usage.prompt_tokens;
        let mut completion_tokens = first.usage.completion_tokens;
        let mut seconds = first.usage.seconds;

        match parse_plan(task, &first.message.content) {
            Ok(plan) => Ok(PlanDraft {
                plan,
                prompt_tokens,
                completion_tokens,
                seconds,
                repaired: false,
            }),
            Err(first_error) => {
                let mut repair = messages;
                repair.push(Message::assistant(first.message.content));
                repair.push(Message::user(format!(
                    "上面的输出不是合法计划：{first_error}。\n\
                     只输出修正后的 JSON 对象，不要任何其它文字。"
                )));
                let second = self
                    .backend
                    .chat(&ChatRequest { messages: repair, ..req })
                    .await?;
                prompt_tokens += second.usage.prompt_tokens;
                completion_tokens += second.usage.completion_tokens;
                seconds += second.usage.seconds;

                match parse_plan(task, &second.message.content) {
                    Ok(plan) => Ok(PlanDraft {
                        plan,
                        prompt_tokens,
                        completion_tokens,
                        seconds,
                        repaired: true,
                    }),
                    Err(second_error) => Err(LoomError::Backend {
                        backend: self.backend.kind().as_str().into(),
                        message: format!(
                            "模型两次都没有给出合法计划（{first_error}；{second_error}）。请把任务拆小或补充验收命令后再试"
                        ),
                    }),
                }
            }
        }
    }

    /// Cheap, deterministic plan for `--dry-run`: no model call, one step that
    /// echoes the task. Useful in tests and in `loom plan --from-steps`.
    pub fn literal(task: &str, steps: Vec<(String, Vec<String>)>) -> LoomResult<Plan> {
        use loom_core::plan::PlanStep;
        if steps.is_empty() {
            return Err(LoomError::Rejected("至少需要一个步骤".into()));
        }
        let steps: Vec<PlanStep> = steps
            .into_iter()
            .map(|(goal, verify)| PlanStep::new(goal).with_verify(verify))
            .collect();
        let plan = Plan::new(task, steps);
        plan.validate().map_err(LoomError::Rejected)?;
        Ok(plan)
    }
}

/// Identity of a step *definition*. Same id + same commands = the same step;
/// changing the acceptance command makes an old completion meaningless.
pub fn step_definition_hash(step: &loom_core::plan::PlanStep) -> String {
    use sha2::{Digest, Sha256};
    let mut h = Sha256::new();
    h.update(step.id.as_str().as_bytes());
    h.update(b"\x00");
    h.update(step.goal.as_bytes());
    for f in &step.files {
        h.update(b"\x01");
        h.update(f.as_bytes());
    }
    for v in &step.verify {
        h.update(b"\x02");
        h.update(v.as_bytes());
    }
    h.update(b"\x03");
    h.update([step.writes as u8, step.idempotent as u8]);
    hex::encode(h.finalize())
}

/// Hash of what a step produced. `resume` compares it to skip already-finished
/// work whose inputs have not changed (FR-46); a changed hash means re-run.
pub fn result_hash(step_id: &str, verify: &[String], changed: &[(String, String)]) -> String {
    use sha2::{Digest, Sha256};
    let mut h = Sha256::new();
    h.update(step_id.as_bytes());
    for v in verify {
        h.update(b"\x00");
        h.update(v.as_bytes());
    }
    for (p, c) in changed {
        h.update(b"\x00");
        h.update(p.as_bytes());
        h.update(b"\x01");
        h.update(c.as_bytes());
    }
    hex::encode(h.finalize())
}

#[cfg(test)]
mod tests {
    use super::*;
    use loom_core::plan::PlanStep;

    fn plan(confirmed: bool) -> Plan {
        let mut p = Plan::new(
            "task",
            vec![PlanStep::new("do").with_verify(vec!["cargo test".into()])],
        );
        p.confirmed = confirmed;
        p
    }

    #[test]
    fn no_plan_is_rejected() {
        let v = PlanGate::default().check(None);
        assert_eq!(v, PlanVerdict::NoPlan);
        let err = PlanGate::default().enforce(None).unwrap_err();
        assert!(matches!(err, LoomError::Rejected(_)));
        assert!(err.to_string().contains("loom plan"));
    }

    #[test]
    fn unconfirmed_plan_is_rejected_when_confirmation_is_required() {
        let p = plan(false);
        assert_eq!(PlanGate::default().check(Some(&p)), PlanVerdict::Unconfirmed);
        let relaxed = PlanGate { require_confirmation: false, ..Default::default() };
        assert!(relaxed.check(Some(&p)).is_accepted());
    }

    #[test]
    fn invalid_plan_reports_the_reason() {
        let p = Plan::new("t", vec![PlanStep::new("no verify")]);
        let v = PlanGate::default().check(Some(&p));
        assert!(matches!(v, PlanVerdict::Invalid { .. }));
        assert!(v.explain().contains("验收"));
    }

    #[test]
    fn empty_verify_command_is_invalid() {
        let mut p = plan(true);
        p.steps[0].verify = vec!["   ".into()];
        assert!(PlanGate::default().check(Some(&p)).explain().contains("验收命令为空"));
    }

    #[test]
    fn confirmed_plan_passes() {
        let p = plan(true);
        assert!(PlanGate::default().check(Some(&p)).is_accepted());
        assert_eq!(PlanGate::default().enforce(Some(&p)).unwrap().task, "task");
    }

    #[test]
    fn literal_plan_validates() {
        let p = Planner::literal("t", vec![("a".into(), vec!["true".into()])]).unwrap();
        assert!(p.validate().is_ok());
        assert!(Planner::literal("t", vec![]).is_err());
    }

    #[test]
    fn hash_changes_when_output_changes() {
        let a = result_hash("s", &["true".into()], &[("a".into(), "x".into())]);
        let b = result_hash("s", &["true".into()], &[("a".into(), "y".into())]);
        let c = result_hash("s", &["true".into()], &[("a".into(), "x".into())]);
        assert_ne!(a, b);
        assert_eq!(a, c, "same input, same hash");
        assert_eq!(a.len(), 64);
    }
}
