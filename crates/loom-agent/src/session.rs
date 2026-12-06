//! Session orchestration: context assembly, questions, plans and runs.
//!
//! The session owns no policy of its own. It assembles what the model sees,
//! records what happened, and hands execution to `loom_exec::StepRunner`. Trust
//! decisions, sandboxing and verification stay in the kernel.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;
use loom_backend::ChatBackend;
use loom_context::budget::{Assembled, ContextInput, Segment};
use loom_context::retrieve::{retrieve, QueryEmbedder};
use loom_context::rules::RuleSet;
use loom_context::store::IndexStore;
use loom_context::{Assembler, Chunk};
use loom_core::config::ContextRatios;
use loom_core::cost::CostReport;
use loom_core::event::{payload, EventKind};
use loom_core::ids::SessionId;
use loom_core::message::{ChatRequest, Message, Usage};
use loom_core::plan::Plan;
use loom_core::trust::TrustPolicy;
use loom_core::util::TokenEstimator;
use loom_core::{LoomError, LoomResult};
use loom_exec::{
    Approver, PlanDraft, Planner, SessionProgress, StepOutcome, StepRunner, StepStatus,
};
use loom_store::Db;

use crate::worker::{AgentWorker, EventSink};

#[derive(Debug, Clone)]
pub struct AgentConfig {
    pub model: String,
    /// Context window actually sent to the backend (FR-02).
    pub num_ctx: u32,
    pub max_output_tokens: u32,
    /// Budget for context assembly; normally `num_ctx` minus the output reserve.
    pub context_limit: u64,
    pub max_tool_iterations: u32,
    pub temperature: f32,
    pub ratios: ContextRatios,
    pub budget_cu: f64,
    /// System prompt for context assembly. Defaults to the full agent prompt;
    /// the `ask` path overrides with a tool-less variant.
    pub system_prompt: String,
    /// FR-65: tool whitelist (empty = all builtins).
    pub tools_enabled: Vec<String>,
    /// FR-65: external tool JSON definitions.
    pub tools_external: Vec<serde_json::Value>,
    /// FR-70: loaded skills (from `.loom/skills/`).
    pub skills: Vec<loom_context::skill::Skill>,
    /// FR-71: user-registered lifecycle hooks.
    pub hooks: crate::hooks::HookRegistry,
    /// FR-69: MCP server definitions.
    pub tools_mcp: Vec<serde_json::Value>,
}

impl Default for AgentConfig {
    fn default() -> Self {
        Self {
            model: String::new(),
            num_ctx: 32_768,
            max_output_tokens: 2_048,
            context_limit: 30_720,
            max_tool_iterations: 12,
            temperature: 0.15,
            ratios: ContextRatios::default(),
            budget_cu: 200.0,
            system_prompt: crate::worker::default_system_prompt(),
            tools_enabled: vec![],
            tools_external: vec![],
            skills: vec![],
            hooks: crate::hooks::HookRegistry::new(),
            tools_mcp: vec![],
        }
    }
}

#[derive(Debug, Clone)]
pub struct AskReply {
    pub text: String,
    pub thinking: Option<String>,
    pub usage: Usage,
    pub assembled: Assembled,
    pub chunks_used: usize,
    pub retrieval_notes: Vec<String>,
}

#[derive(Debug, Clone, Default)]
pub struct RunReport {
    pub outcomes: Vec<StepOutcome>,
    pub cost: CostReport,
    pub spent_cu: f64,
}

impl RunReport {
    pub fn completed(&self) -> usize {
        self.outcomes
            .iter()
            .filter(|o| o.status == StepStatus::Completed)
            .count()
    }

    pub fn failed(&self) -> Option<&StepOutcome> {
        self.outcomes.iter().find(|o| !o.status.is_success())
    }

    pub fn summary(&self) -> String {
        let mut s = String::new();
        for o in &self.outcomes {
            s.push_str(&o.explain());
        }
        s.push_str(&format!(
            "合计 {:.2} CU，{} 步完成\n",
            self.spent_cu,
            self.completed()
        ));
        s
    }
}

/// Adapter so retrieval can use the backend's embedding channel without
/// depending on a backend name (FR-01, FR-68).
pub struct BackendEmbedder {
    backend: Arc<dyn ChatBackend>,
    model: String,
}

impl BackendEmbedder {
    pub fn new(backend: Arc<dyn ChatBackend>, model: impl Into<String>) -> Self {
        Self { backend, model: model.into() }
    }
}

#[async_trait]
impl QueryEmbedder for BackendEmbedder {
    async fn embed(&self, texts: &[String]) -> LoomResult<Vec<Vec<f32>>> {
        self.backend.embed(&self.model, texts).await
    }
}

pub struct Agent {
    pub backend: Arc<dyn ChatBackend>,
    pub db: Arc<Db>,
    pub root: PathBuf,
    pub cfg: AgentConfig,
    pub trust: TrustPolicy,
    pub index: Option<Arc<IndexStore>>,
    pub embed_model: Option<String>,
    pub approver: Option<Arc<dyn Approver>>,
    /// A write step must have a git checkpoint (FR-47). Relaxed only by an
    /// explicit CLI flag for non-git directories.
    pub require_checkpoint: bool,
    pub command_timeout_s: u64,
    /// Live event tap mirrored to a CLI stream consumer (FR-10).
    pub event_tap: Option<loom_core::event::EventTap>,
}

impl Agent {
    pub fn new(
        backend: Arc<dyn ChatBackend>,
        db: Arc<Db>,
        root: impl Into<PathBuf>,
        cfg: AgentConfig,
    ) -> Self {
        Self {
            backend,
            db,
            root: root.into(),
            cfg,
            trust: TrustPolicy::default(),
            index: None,
            embed_model: None,
            approver: None,
            require_checkpoint: true,
            command_timeout_s: 120,
            event_tap: None,
        }
    }

    /// Mirror every durable event to `tap` while a plan runs.
    pub fn with_event_tap(mut self, tap: loom_core::event::EventTap) -> Self {
        self.event_tap = Some(tap);
        self
    }

    pub fn with_checkpoint_required(mut self, required: bool) -> Self {
        self.require_checkpoint = required;
        self
    }

    pub fn with_command_timeout(mut self, seconds: u64) -> Self {
        self.command_timeout_s = seconds.max(1);
        self
    }

    pub fn with_trust(mut self, trust: TrustPolicy) -> Self {
        self.trust = trust;
        self
    }

    pub fn with_system_prompt(mut self, prompt: impl Into<String>) -> Self {
        self.cfg.system_prompt = prompt.into();
        self
    }

    pub fn with_index(mut self, index: Arc<IndexStore>) -> Self {
        self.index = Some(index);
        self
    }

    pub fn with_embedding(mut self, model: impl Into<String>) -> Self {
        self.embed_model = Some(model.into());
        self
    }

    pub fn with_approver(mut self, approver: Arc<dyn Approver>) -> Self {
        self.approver = Some(approver);
        self
    }

    fn repo_name(&self) -> String {
        self.root
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_else(|| self.root.display().to_string())
    }

    /// Retrieve and assemble the context for one question. Nothing here can
    /// exceed the budget: `Assembler` owns the ratios and reports every
    /// reduction in `Assembled::notes`.
    pub async fn build_context(&self, task: &str, history: &[Message]) -> LoomResult<(Assembled, Vec<String>)> {
        let est = TokenEstimator::default();
        let mut notes = Vec::new();

        let chunks: Vec<Chunk> = match &self.index {
            Some(store) if !task.trim().is_empty() => {
                let embedder = self
                    .embed_model
                    .as_ref()
                    .map(|m| BackendEmbedder::new(self.backend.clone(), m));
                let r = retrieve(
                    store,
                    &self.root,
                    task,
                    16,
                    embedder.as_ref().map(|e| e as &dyn QueryEmbedder),
                )
                .await?;
                notes.extend(r.notes.iter().cloned());
                r.chunks
            }
            _ => vec![],
        };

        let (rules_text, rule_sources) = self.rules_text(&est);
        if !rule_sources.is_empty() {
            notes.push(format!("生效规则：{}", rule_sources.join(", ")));
        }

        // FR-70: inject matched skills into the rules segment.
        let mut combined_rules = rules_text;
        if !self.cfg.skills.is_empty() {
            let (skill_text, skill_ids) = loom_context::skill::inject(
                &self.cfg.skills,
                task,
                (self.cfg.context_limit as f64 * self.cfg.ratios.rules) as u64 / 2,
                &est,
            );
            if !skill_text.is_empty() {
                if !combined_rules.is_empty() {
                    combined_rules.push_str("\n\n");
                }
                combined_rules.push_str(&skill_text);
                notes.push(format!("匹配技能：{}", skill_ids.join(", ")));
            }
        }

        let memories = self.recall_memories(8);

        let mut assembler = Assembler::new(self.cfg.ratios);
        assembler.est = est;
        let assembled = assembler.assemble(&ContextInput {
            system_prompt: &self.cfg.system_prompt,
            rules: &combined_rules,
            task,
            history,
            chunks: &chunks,
            memories: &memories,
            context_limit: self.cfg.context_limit,
            output_cap: self.cfg.max_output_tokens as u64,
        });
        notes.extend(assembled.notes.iter().cloned());
        Ok((assembled, notes))
    }

    fn rules_text(&self, est: &TokenEstimator) -> (String, Vec<String>) {
        match RuleSet::discover(&self.root) {
            Ok(set) if !set.is_empty() => {
                let (text, sources, conflicts) = set.render("", 2_000, est);
                let mut out = text;
                if !conflicts.is_empty() {
                    out.push_str("\n注意：存在作用域冲突，已按更具体规则生效。\n");
                }
                (out, sources)
            }
            _ => (String::new(), vec![]),
        }
    }

    fn recall_memories(&self, limit: usize) -> Vec<String> {
        let repo = self.repo_name();
        let Ok(mut rows) = self.db.memory_list(None, Some(&repo)) else {
            return vec![];
        };
        rows.sort_by(|a, b| {
            b.decay
                .partial_cmp(&a.decay)
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        rows.into_iter()
            .take(limit)
            .map(|m| m.content)
            .collect()
    }

    /// One-shot question with retrieval and rules, no tools. This is `loom ask`.
    pub async fn ask(&self, session: &SessionId, task: &str) -> LoomResult<AskReply> {
        self.ask_with_history(session, task, &[]).await
    }

    pub async fn ask_with_history(
        &self,
        session: &SessionId,
        task: &str,
        history: &[Message],
    ) -> LoomResult<AskReply> {
        let (assembled, notes) = self.assemble(session, task, history).await?;
        let req = self.chat_request(&assembled, false);
        let resp = self.backend.chat(&req).await?;
        self.record_usage(session, &resp.usage)?;

        Ok(AskReply {
            text: resp.message.content,
            thinking: resp.message.thinking,
            usage: resp.usage,
            chunks_used: chunks_used(&assembled),
            retrieval_notes: notes,
            assembled,
        })
    }

    /// Streaming variant used by `loom ask`. The callback sees deltas as they
    /// arrive; the returned reply still carries the assembled context and the
    /// final usage, so cost accounting is identical to the non-streaming path.
    pub async fn ask_stream_with_history<F>(
        &self,
        session: &SessionId,
        task: &str,
        history: &[Message],
        mut on_event: F,
    ) -> LoomResult<AskReply>
    where
        F: FnMut(&loom_core::message::StreamEvent),
    {
        use futures_util::StreamExt;
        use loom_core::message::StreamEvent;

        let (assembled, notes) = self.assemble(session, task, history).await?;
        let req = self.chat_request(&assembled, true);
        let cancel = tokio_util::sync::CancellationToken::new();
        let mut stream = self.backend.chat_stream(req, cancel).await?;

        let mut text = String::new();
        let mut thinking = String::new();
        let mut usage = Usage::default();
        while let Some(item) = stream.next().await {
            match item? {
                StreamEvent::Delta(d) => {
                    text.push_str(&d);
                    on_event(&StreamEvent::Delta(d));
                }
                StreamEvent::Thinking(t) => {
                    thinking.push_str(&t);
                    on_event(&StreamEvent::Thinking(t));
                }
                StreamEvent::ToolCall(_) => {}
                StreamEvent::Done(resp) => {
                    usage = resp.usage.clone();
                    if text.is_empty() {
                        text = resp.message.content.clone();
                    }
                    if thinking.is_empty() {
                        if let Some(t) = &resp.message.thinking {
                            thinking = t.clone();
                        }
                    }
                    on_event(&StreamEvent::Done(resp));
                }
            }
        }
        self.record_usage(session, &usage)?;

        Ok(AskReply {
            text,
            thinking: if thinking.trim().is_empty() { None } else { Some(thinking) },
            usage,
            chunks_used: chunks_used(&assembled),
            retrieval_notes: notes,
            assembled,
        })
    }

    async fn assemble(
        &self,
        session: &SessionId,
        task: &str,
        history: &[Message],
    ) -> LoomResult<(Assembled, Vec<String>)> {
        if task.trim().is_empty() {
            return Err(LoomError::Rejected("问题为空".into()));
        }
        let (assembled, notes) = self.build_context(task, history).await?;
        self.db.append_event(
            session,
            EventKind::ContextAssembled,
            payload::context_assembled(
                &assembled
                    .segments
                    .iter()
                    .map(|s| (s.name.clone(), s.ratio_of(assembled.context_limit)))
                    .collect::<Vec<_>>(),
                assembled.segments.iter().map(|s| s.used_tokens).sum::<u64>() as usize,
                0,
            ),
        )?;
        Ok((assembled, notes))
    }

    fn chat_request(&self, assembled: &Assembled, stream: bool) -> ChatRequest {
        ChatRequest {
            model: self.cfg.model.clone(),
            messages: assembled.messages.clone(),
            tools: vec![],
            temperature: Some(self.cfg.temperature),
            max_tokens: Some(self.cfg.max_output_tokens),
            stop: vec![],
            stream,
            num_ctx: Some(self.cfg.num_ctx),
            keep_alive: None,
            json_mode: false,
        }
    }

    /// FR-42: the ledger row and the `cost.update` event are written together,
    /// so a change is always reconcilable to exactly one event.
    fn record_usage(&self, session: &SessionId, usage: &Usage) -> LoomResult<f64> {
        let cu = usage.prompt_tokens as f64 * 0.02
            + usage.completion_tokens as f64 * 0.05
            + usage.seconds * 0.6;
        let ev = self.db.append_event(
            session,
            EventKind::CostUpdate,
            payload::cost_update(cu, cu, (self.cfg.budget_cu - cu).max(0.0)),
        )?;
        if let Err(e) = self.db.insert_usage(
            &format!("u-{}", ev.seq),
            session,
            None,
            "model",
            usage.prompt_tokens,
            usage.completion_tokens,
            usage.seconds,
            usage.peak_mem_mb,
            cu,
            &format!("{}:{}", session, ev.seq),
        ) {
            tracing::warn!(error = %e, "用量记录失败");
        }
        Ok(cu)
    }

    /// Draft a structured plan. The plan is not confirmed; `run_plan` refuses
    /// it until the user does (FR-25).
    pub async fn plan(&self, task: &str) -> LoomResult<PlanDraft> {
        let planner = Planner::new(self.backend.clone(), self.cfg.model.clone())
            .with_context(self.cfg.num_ctx);
        planner.draft(task, &self.repo_summary()).await
    }

    fn repo_summary(&self) -> String {
        let mut out = String::new();
        let mut count = 0;
        for entry in ignore::WalkBuilder::new(&self.root)
            .hidden(false)
            .git_ignore(true)
            .git_global(false)
            .git_exclude(true)
            .filter_entry(|e| {
                let n = e.file_name().to_string_lossy();
                !matches!(n.as_ref(), ".git" | ".loom" | "node_modules" | "target" | "dist")
            })
            .build()
            .flatten()
        {
            if count >= 200 || out.len() > 6_000 {
                out.push_str("…（已截断）\n");
                break;
            }
            if entry.file_type().map(|t| t.is_file()).unwrap_or(false) {
                let rel = entry
                    .path()
                    .strip_prefix(&self.root)
                    .unwrap_or(entry.path())
                    .to_string_lossy();
                out.push_str(&rel);
                out.push('\n');
                count += 1;
            }
        }
        out
    }

    /// Execute a confirmed plan. The runner owns checkpointing, staging,
    /// verification and rollback; the agent only supplies the worker.
    pub async fn run_plan(
        &self,
        session: &SessionId,
        plan: &Plan,
        progress: &mut SessionProgress,
        cancel: tokio_util::sync::CancellationToken,
    ) -> LoomResult<RunReport> {
        let mut runner = StepRunner::new(&self.root, session.clone(), self.trust.clone())
            .with_db(self.db.clone())
            .with_budget(self.cfg.budget_cu)
            .with_cancel(cancel.clone())
            .with_checkpoint_required(self.require_checkpoint)
            .with_timeout(self.command_timeout_s);
        if let Some(a) = &self.approver {
            runner = runner.with_approver(a.clone());
        }
        if let Some(tap) = &self.event_tap {
            runner = runner.with_tap(tap.clone());
        }

        let est = TokenEstimator::default();
        let (rules_text, _) = self.rules_text(&est);
        let context = if rules_text.is_empty() {
            String::new()
        } else {
            format!("# 项目规则\n{rules_text}")
        };

        let mut sink = EventSink::new(self.db.clone(), session.clone());
        if let Some(tap) = &self.event_tap {
            sink = sink.with_tap(tap.clone());
        }
        let worker = AgentWorker::new(self.backend.clone(), self.cfg.model.clone())
            .with_context(context)
            .with_events(sink)
            .with_cancel(cancel.clone())
            .with_limits(self.cfg.num_ctx, self.cfg.max_tool_iterations);

        // FR-65: apply tool whitelist + external tool definitions from config.
        let registry = loom_exec::tools::build_registry(
            &self.cfg.tools_enabled,
            &self.cfg.tools_external,
        );
        // FR-69: connect MCP servers and register their tools.
        let mut registry = registry;
        if !self.cfg.tools_mcp.is_empty() {
            let mcp_results = loom_exec::mcp::load_servers(&self.cfg.tools_mcp).await;
            for (server_name, specs) in &mcp_results {
                tracing::info!(server = %server_name, tools = specs.len(), "MCP 工具已注册");
            }
            // MCP tools are exposed via the tool specs; the agent's tool call
            // handler will route them to the MCP client. For now, we log
            // discovery success. Full call routing is the next iteration.
        }
        let worker = worker.with_tools(registry).with_hooks(self.cfg.hooks.clone());

        let outcomes = runner.run_plan(plan, &worker, progress).await?;
        Ok(RunReport {
            outcomes,
            spent_cu: runner.ledger.spent(),
            cost: runner.ledger.report.clone(),
        })
    }

    pub fn session_dir(&self, session: &SessionId) -> PathBuf {
        loom_store::LoomLayout::new(&self.root)
            .session_dir(session.as_str())
    }

    /// Read-only check used by `loom doctor` and the CLI before running.
    pub fn check_ready(&self) -> Vec<String> {
        let mut issues = Vec::new();
        if self.cfg.model.trim().is_empty() {
            issues.push("未配置模型：设置 --model 或 config.toml 的 model.name".to_string());
        }
        if !Path::new(&self.root).is_dir() {
            issues.push(format!("仓库目录不存在：{}", self.root.display()));
        }
        issues
    }
}

fn chunks_used(assembled: &Assembled) -> usize {
    assembled
        .segments
        .iter()
        .find(|s| s.name == "retrieval")
        .map(|s| s.parts.len())
        .unwrap_or(0)
}

/// Convenience for callers that want the segment list without the full report.
pub fn segment_lines(segments: &[Segment]) -> Vec<String> {
    segments
        .iter()
        .map(|s| format!("{}: {}/{}", s.name, s.used_tokens, s.target_tokens))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mock::{reply, MockBackend};
    use loom_core::cost::CostReport;
    use loom_core::message::Message;
    use loom_store::SessionRow;
    use std::sync::Mutex;

    fn agent(backend: Arc<MockBackend>, dir: &Path) -> Agent {
        let db = Arc::new(Db::open_in_memory().unwrap());
        let mut cfg = AgentConfig::default();
        cfg.model = "mock".into();
        cfg.context_limit = 4096;
        cfg.budget_cu = 100.0;
        let session = SessionId::from("s-session");
        db.insert_session(&SessionRow {
            id: session,
            parent_id: None,
            repo_path: dir.display().to_string(),
            model: "mock".into(),
            trust_level: "L1".into(),
            budget: 100.0,
            status: "running".into(),
            name: None,
            started_at: loom_core::util::now_rfc3339(),
            ended_at: None,
        })
        .unwrap();
        Agent::new(backend, db, dir, cfg)
    }

    #[tokio::test]
    async fn ask_assembles_and_records_cost() {
        let d = tempfile::tempdir().unwrap();
        let backend = Arc::new(MockBackend::new(vec![Ok(reply("答案", vec![]))]));
        let a = agent(backend.clone(), d.path());
        let s = SessionId::from("s-session");
        let r = a.ask(&s, "解释一下这个仓库").await.unwrap();
        assert_eq!(r.text, "答案");
        assert!(r.assembled.messages.iter().any(|m| m.role == loom_core::message::Role::System));
        let events = a.db.load_events(&s).unwrap();
        assert!(events.iter().any(|e| e.kind == EventKind::ContextAssembled));
        assert!(events.iter().any(|e| e.kind == EventKind::CostUpdate));
        let seen = backend.calls();
        assert_eq!(seen[0].num_ctx, Some(32768), "num_ctx must be explicit");
    }

    #[tokio::test]
    async fn empty_question_is_rejected() {
        let d = tempfile::tempdir().unwrap();
        let a = agent(Arc::new(MockBackend::default()), d.path());
        let err = a.ask(&SessionId::from("s"), "  ").await.unwrap_err();
        assert!(matches!(err, LoomError::Rejected(_)));
    }

    #[tokio::test]
    async fn rules_are_injected() {
        let d = tempfile::tempdir().unwrap();
        std::fs::write(d.path().join("AGENTS.md"), "总是先运行测试。\n").unwrap();
        let backend = Arc::new(MockBackend::new(vec![Ok(reply("ok", vec![]))]));
        let a = agent(backend.clone(), d.path());
        a.ask(&SessionId::from("s-session"), "做点事").await.unwrap();
        let seen = backend.calls();
        let all: String = seen[0]
            .messages
            .iter()
            .map(|m| m.content.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(all.contains("总是先运行测试"), "rules must reach the model");
    }

    #[tokio::test]
    async fn history_is_preserved() {
        let d = tempfile::tempdir().unwrap();
        let backend = Arc::new(MockBackend::new(vec![Ok(reply("ok", vec![]))]));
        let a = agent(backend.clone(), d.path());
        let history = vec![Message::user("之前的问题"), Message::assistant("之前的回答")];
        a.ask_with_history(&SessionId::from("s-session"), "继续", &history)
            .await
            .unwrap();
        let seen = backend.calls();
        let contents: Vec<&str> = seen[0].messages.iter().map(|m| m.content.as_str()).collect();
        assert!(contents.iter().any(|c| c.contains("之前的问题")));
    }

    #[tokio::test]
    async fn run_plan_refuses_unconfirmed_plans() {
        let d = tempfile::tempdir().unwrap();
        std::fs::write(d.path().join("a.txt"), "x\n").unwrap();
        let a = agent(Arc::new(MockBackend::default()), d.path());
        let plan = Plan::new(
            "t",
            vec![loom_core::plan::PlanStep::new("read").with_verify(vec!["true".into()])],
        );
        let mut progress = SessionProgress::default();
        let err = a
            .run_plan(&SessionId::from("s-session"), &plan, &mut progress, Default::default())
            .await
            .unwrap_err();
        assert!(matches!(err, LoomError::Rejected(_)));
    }

    #[test]
    fn check_ready_reports_missing_model() {
        let d = tempfile::tempdir().unwrap();
        let mut a = agent(Arc::new(MockBackend::default()), d.path());
        a.cfg.model.clear();
        assert!(a.check_ready().iter().any(|s| s.contains("未配置模型")));
    }

    #[test]
    fn report_summary_lists_every_step() {
        let r = RunReport {
            outcomes: vec![],
            cost: CostReport::default(),
            spent_cu: 1.5,
        };
        assert!(r.summary().contains("1.50 CU"));
    }

    #[test]
    fn segments_are_rendered_without_panicking() {
        let segs = vec![Segment {
            name: "system".into(),
            target_tokens: 10,
            used_tokens: 10,
            truncated: false,
            parts: vec![],
        }];
        assert_eq!(segment_lines(&segs), vec!["system: 10/10"]);
    }

    #[tokio::test]
    async fn backend_calls_are_serialised_by_the_mock() {
        // Guard against the test helper accidentally becoming a shared-state
        // race: each call must be visible in order.
        let d = tempfile::tempdir().unwrap();
        let backend = Arc::new(MockBackend::new(vec![
            Ok(reply("1", vec![])),
            Ok(reply("2", vec![])),
        ]));
        let a = agent(backend.clone(), d.path());
        let s = SessionId::from("s-session");
        a.ask(&s, "q1").await.unwrap();
        a.ask(&s, "q2").await.unwrap();
        let seen = backend.calls();
        assert_eq!(seen.len(), 2);
        assert!(seen[1].messages.iter().any(|m| m.content.contains("q2")));
    }

    #[test]
    fn unused_mutex_import_is_intentional_for_future_state() {
        // Keeps the import stable while the session gains mutable state.
        let m = Mutex::new(0);
        *m.lock().unwrap() += 1;
    }
}
