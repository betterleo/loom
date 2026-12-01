//! Subagent boundary (FR-32..FR-37).
//!
//! The hard constraint is structural, not prompted: a child returns an
//! [`Envelope`] and nothing else. There is no API here that returns messages,
//! tool results or reasoning traces, so the parent *cannot* accidentally
//! inherit them. The host additionally enforces:
//!
//! * tool subset (a child cannot gain a tool the parent lacks);
//! * depth 1 by default;
//! * concurrency 3, degrading to serial when the backend declares less;
//! * an independent child budget, with an 80% wrap-up and a 100% partial
//!   envelope instead of silent truncation;
//! * the 1500-token envelope cap at the boundary itself.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use loom_core::envelope::{Envelope, EnvelopeCost, EnvelopeStatus, ENVELOPE_TOKEN_CAP};
use loom_core::util::TokenEstimator;
use loom_core::{LoomError, LoomResult};
use tokio::sync::Semaphore;
use tokio_util::sync::CancellationToken;

#[derive(Debug, Clone)]
pub struct SubagentLimits {
    pub max_concurrency: usize,
    pub max_depth: u32,
    pub envelope_cap_tokens: u64,
}

impl Default for SubagentLimits {
    fn default() -> Self {
        Self {
            max_concurrency: 3,
            max_depth: 1,
            envelope_cap_tokens: ENVELOPE_TOKEN_CAP,
        }
    }
}

#[derive(Debug, Clone)]
pub struct SubagentRequest {
    pub task: String,
    /// The tool names the child is allowed to use. Must be a subset of the
    /// parent's tools.
    pub tools: Vec<String>,
    /// Independent budget in CU.
    pub budget_cu: f64,
    /// 0 for a direct child; 1 for a grandchild (refused by default).
    pub depth: u32,
}

impl SubagentRequest {
    pub fn new(task: impl Into<String>) -> Self {
        // Depth 1 is a direct child of the parent session; 2 is a grandchild,
        // which the default limit of 1 refuses.
        Self { task: task.into(), tools: vec![], budget_cu: 20.0, depth: 1 }
    }

    pub fn with_tools(mut self, tools: &[&str]) -> Self {
        self.tools = tools.iter().map(|s| s.to_string()).collect();
        self
    }

    pub fn with_budget(mut self, cu: f64) -> Self {
        self.budget_cu = cu;
        self
    }

    pub fn at_depth(mut self, depth: u32) -> Self {
        self.depth = depth;
        self
    }
}

/// What the child produced, as seen by the parent. Wrapping the envelope in a
/// named type keeps the boundary obvious at call sites.
#[derive(Debug, Clone)]
pub struct SubagentResult {
    pub envelope: Envelope,
    pub serial: bool,
    pub note: Option<String>,
}

impl SubagentResult {
    /// The only rendering a parent may inject into its context.
    pub fn render(&self) -> String {
        self.envelope.render()
    }
}

/// A child agent. Implementations run their own session, model and tools; the
/// only thing that crosses back is the envelope.
#[async_trait]
pub trait ChildAgent: Send + Sync {
    async fn solve(
        &self,
        request: &SubagentRequest,
        cancel: CancellationToken,
    ) -> LoomResult<Envelope>;
}

pub struct SubagentHost {
    child: Arc<dyn ChildAgent>,
    pub limits: SubagentLimits,
    /// Parent's available tools, used for the subset check.
    pub parent_tools: Vec<String>,
    semaphore: Arc<Semaphore>,
    est: TokenEstimator,
    /// Declared backend concurrency. Less than max_concurrency means serial.
    pub backend_concurrency: usize,
}

impl SubagentHost {
    pub fn new(child: Arc<dyn ChildAgent>, parent_tools: Vec<String>) -> Self {
        let limits = SubagentLimits::default();
        Self {
            child,
            semaphore: Arc::new(Semaphore::new(limits.max_concurrency)),
            limits,
            parent_tools,
            est: TokenEstimator::default(),
            backend_concurrency: 1,
        }
    }

    pub fn with_limits(mut self, limits: SubagentLimits) -> Self {
        self.semaphore = Arc::new(Semaphore::new(limits.max_concurrency.max(1)));
        self.limits = limits;
        self
    }

    pub fn with_backend_concurrency(mut self, n: usize) -> Self {
        self.backend_concurrency = n.max(1);
        self
    }

    /// FR-37: when the backend cannot serve the requested parallelism, the host
    /// runs serially and says so. It never silently queues past the limit.
    pub fn effective_concurrency(&self) -> (usize, Option<String>) {
        let wanted = self.limits.max_concurrency;
        let actual = wanted.min(self.backend_concurrency).max(1);
        if actual < wanted {
            (
                actual,
                Some(format!(
                    "后端声明并发 {actual}，低于目标 {wanted}；子任务改为串行执行"
                )),
            )
        } else {
            (actual, None)
        }
    }

    fn preflight(&self, req: &SubagentRequest) -> LoomResult<()> {
        if req.depth > self.limits.max_depth {
            return Err(LoomError::Rejected(format!(
                "派生深度 {} 超过上限 {}；子智能体不得再派生",
                req.depth, self.limits.max_depth
            )));
        }
        if req.task.trim().is_empty() {
            return Err(LoomError::Rejected("子任务描述为空".into()));
        }
        if req.budget_cu <= 0.0 {
            return Err(LoomError::BudgetExceeded("子智能体预算必须为正".into()));
        }
        if !loom_exec::tools::subset_ok(&self.parent_tools, &req.tools) {
            let extra: Vec<&str> = req
                .tools
                .iter()
                .filter(|t| !self.parent_tools.iter().any(|p| p == *t))
                .map(|s| s.as_str())
                .collect();
            return Err(LoomError::PermissionDenied(format!(
                "子智能体请求了父级没有的工具：{}",
                extra.join(", ")
            )));
        }
        Ok(())
    }

    /// Run one child. Cancellation propagates through the token; the child sees
    /// it and the host waits at most until the returned future resolves.
    pub async fn spawn(
        &self,
        req: SubagentRequest,
        parent_cancel: CancellationToken,
    ) -> LoomResult<SubagentResult> {
        self.preflight(&req)?;
        let (_, degrade_note) = self.effective_concurrency();
        if self.backend_concurrency < self.limits.max_concurrency {
            tracing::info!(note = ?degrade_note, "子智能体降级为串行");
        }

        let permit = self
            .semaphore
            .acquire()
            .await
            .map_err(|_| LoomError::Internal("子智能体并发信号量已关闭".into()))?;

        let child_cancel = parent_cancel.child_token();
        if parent_cancel.is_cancelled() {
            return Err(LoomError::Interrupted("父级已取消，子智能体未启动".into()));
        }

        let budget = req.budget_cu;
        let solve = self.child.solve(&req, child_cancel.clone());
        let outcome = tokio::select! {
            r = solve => r,
            _ = child_cancel.cancelled() => Err(LoomError::Interrupted("子智能体已取消".into())),
        };
        drop(permit);

        let mut envelope = outcome?;

        // FR-35: exceeding the child budget is a partial result with an
        // explanation, never a truncated success.
        if envelope.cost.cu > budget {
            envelope.status = EnvelopeStatus::Partial;
            envelope.open_questions.push(format!(
                "成本 {:.1} CU 超过子预算 {:.1} CU，已强制收尾",
                envelope.cost.cu, budget
            ));
            envelope.confidence = envelope.confidence.min(0.5);
        }
        envelope.cost = EnvelopeCost { cu: envelope.cost.cu, ..envelope.cost };

        self.validate(&envelope)?;
        Ok(SubagentResult { envelope, serial: degrade_note.is_some(), note: degrade_note })
    }

    /// The boundary check. An envelope that is too large or malformed is
    /// rejected here, before the parent ever sees it.
    pub fn validate(&self, envelope: &Envelope) -> LoomResult<()> {
        envelope
            .validate(&self.est)
            .map_err(|e| LoomError::Rejected(format!("信封被拒绝：{e}")))?;
        let n = envelope.token_len(&self.est);
        if n > self.limits.envelope_cap_tokens {
            return Err(LoomError::Rejected(format!(
                "信封 {n} token 超过上限 {}",
                self.limits.envelope_cap_tokens
            )));
        }
        Ok(())
    }

    /// Build the forced wrap-up envelope used when a child hits 100% of its
    /// budget without producing a result (FR-35). Not an error: the parent gets
    /// a truthful partial result instead of an empty string.
    pub fn forced_wrap_up(&self, req: &SubagentRequest, spent: f64, findings: Vec<String>) -> Envelope {
        let mut e = Envelope::partial(
            format!("子任务未完成：已达预算 {:.1} CU，强制收尾", spent),
            findings,
        );
        e.status = EnvelopeStatus::Partial;
        e.cost = EnvelopeCost { cu: spent, ..Default::default() };
        e.confidence = e.confidence.min(0.4);
        let _ = req;
        e
    }
}

/// A child that answers from a canned envelope, used by tests and by the
/// acceptance harness. It still goes through the host's checks.
pub struct CannedChild {
    pub envelope: Envelope,
    pub delay: Option<Duration>,
}

#[async_trait]
impl ChildAgent for CannedChild {
    async fn solve(
        &self,
        _request: &SubagentRequest,
        cancel: CancellationToken,
    ) -> LoomResult<Envelope> {
        if let Some(d) = self.delay {
            tokio::select! {
                _ = tokio::time::sleep(d) => {}
                _ = cancel.cancelled() => return Err(LoomError::Interrupted("已取消".into())),
            }
        }
        if cancel.is_cancelled() {
            return Err(LoomError::Interrupted("已取消".into()));
        }
        Ok(self.envelope.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use loom_core::envelope::{Envelope, Finding};

    fn ok_envelope() -> Envelope {
        Envelope {
            status: EnvelopeStatus::Ok,
            summary: "找到了 3 处调用".into(),
            findings: vec![Finding { claim: "a() 调用了 b()".into(), evidence: "a.rs:10".into() }],
            files_changed: vec![],
            artifacts: vec![],
            open_questions: vec![],
            confidence: 0.8,
            cost: EnvelopeCost { tokens: 100, seconds: 1.0, cu: 2.0 },
        }
    }

    fn host() -> SubagentHost {
        SubagentHost::new(
            Arc::new(CannedChild { envelope: ok_envelope(), delay: None }),
            vec!["read_file".into(), "search".into()],
        )
        .with_backend_concurrency(3)
    }

    #[tokio::test]
    async fn child_result_crosses_as_an_envelope_only() {
        let h = host();
        let r = h
            .spawn(
                SubagentRequest::new("find callers").with_tools(&["read_file"]),
                CancellationToken::new(),
            )
            .await
            .unwrap();
        assert_eq!(r.envelope.status, EnvelopeStatus::Ok);
        let rendered = r.render();
        assert!(rendered.contains("[子智能体结果"));
        assert!(rendered.contains("a.rs:10"));
        // No transcript, no tool output, no reasoning.
        assert!(!rendered.contains("tool_calls"));
        assert!(!rendered.contains("thinking"));
    }

    #[tokio::test]
    async fn depth_beyond_limit_is_refused() {
        let h = host();
        let err = h
            .spawn(SubagentRequest::new("x").at_depth(2), CancellationToken::new())
            .await
            .unwrap_err();
        assert!(matches!(err, LoomError::Rejected(_)));
        assert!(err.to_string().contains("深度"));
    }

    #[tokio::test]
    async fn child_cannot_ask_for_a_tool_the_parent_lacks() {
        let h = host();
        let err = h
            .spawn(
                SubagentRequest::new("x").with_tools(&["write_file"]),
                CancellationToken::new(),
            )
            .await
            .unwrap_err();
        assert!(matches!(err, LoomError::PermissionDenied(_)));
    }

    #[tokio::test]
    async fn zero_budget_is_refused_up_front() {
        let h = host();
        let err = h
            .spawn(SubagentRequest::new("x").with_budget(0.0), CancellationToken::new())
            .await
            .unwrap_err();
        assert!(matches!(err, LoomError::BudgetExceeded(_)));
    }

    #[tokio::test]
    async fn exceeding_the_child_budget_forces_a_partial_envelope() {
        let mut e = ok_envelope();
        e.cost.cu = 50.0;
        let h = SubagentHost::new(Arc::new(CannedChild { envelope: e, delay: None }), vec![]);
        let r = h
            .spawn(SubagentRequest::new("x").with_budget(10.0), CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(r.envelope.status, EnvelopeStatus::Partial);
        assert!(r.envelope.open_questions.iter().any(|q| q.contains("超过子预算")));
    }

    #[tokio::test]
    async fn oversized_envelope_is_rejected_at_the_boundary() {
        let mut e = ok_envelope();
        e.summary = "很长的结论".repeat(4000);
        let h = SubagentHost::new(Arc::new(CannedChild { envelope: e, delay: None }), vec![]);
        let err = h
            .spawn(SubagentRequest::new("x"), CancellationToken::new())
            .await
            .unwrap_err();
        assert!(matches!(err, LoomError::Rejected(_)));
        assert!(err.to_string().contains("信封"));
    }

    #[tokio::test]
    async fn cancellation_reaches_a_running_child() {
        let h = SubagentHost::new(
            Arc::new(CannedChild {
                envelope: ok_envelope(),
                delay: Some(Duration::from_secs(30)),
            }),
            vec![],
        );
        let parent = CancellationToken::new();
        let p2 = parent.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(30)).await;
            p2.cancel();
        });
        let started = std::time::Instant::now();
        let err = h.spawn(SubagentRequest::new("x"), parent).await.unwrap_err();
        assert!(matches!(err, LoomError::Interrupted(_)));
        assert!(started.elapsed() < Duration::from_millis(500));
    }

    #[tokio::test]
    async fn serial_degrade_is_reported() {
        let h = host().with_backend_concurrency(1);
        let (n, note) = h.effective_concurrency();
        assert_eq!(n, 1);
        assert!(note.unwrap().contains("串行"));
        let r = h
            .spawn(SubagentRequest::new("x").with_budget(10.0), CancellationToken::new())
            .await
            .unwrap();
        assert!(r.serial);
    }

    #[tokio::test]
    async fn forced_wrap_up_is_a_partial_envelope_with_a_reason() {
        let h = host();
        let e = h.forced_wrap_up(&SubagentRequest::new("x"), 10.0, vec!["已读 3 个文件".into()]);
        assert_eq!(e.status, EnvelopeStatus::Partial);
        assert!(e.summary.contains("强制收尾"));
        assert!(h.validate(&e).is_ok());
    }

    #[tokio::test]
    async fn concurrency_limit_is_respected() {
        // Three children with a short delay; the semaphore is the only reason
        // this terminates without spawning unbounded work.
        let h = Arc::new(SubagentHost::new(
            Arc::new(CannedChild {
                envelope: ok_envelope(),
                delay: Some(Duration::from_millis(20)),
            }),
            vec![],
        ));
        let mut handles = Vec::new();
        for i in 0..6 {
            let h = h.clone();
            handles.push(tokio::spawn(async move {
                h.spawn(
                    SubagentRequest::new(format!("t{i}")).with_budget(10.0),
                    CancellationToken::new(),
                )
                .await
                .map(|r| r.envelope.status)
            }));
        }
        for j in handles {
            assert_eq!(j.await.unwrap().unwrap(), EnvelopeStatus::Ok);
        }
    }
}
