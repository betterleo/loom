//! Runtime context shared by every subcommand.
//!
//! Configuration resolution happens exactly once: global < repo < env < CLI,
//! with the winning layer retained (FR-64). Everything below this module reads
//! the resolved [`Settings`], never the environment.

use std::io::IsTerminal;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use loom_agent::{Agent, AgentConfig};
use loom_backend::{BackendConfig, BackendKind, CapabilityCache, ChatBackend};
use loom_context::store::ensure_index_dir;
use loom_context::{IndexStore, QueryEmbedder};
use loom_core::config::{ConfigLoader, Settings};
use loom_core::event::Event;
use loom_core::ids::SessionId;
use loom_core::trust::{RemotePolicy, TrustPolicy};
use loom_core::{LoomError, LoomResult};
use loom_exec::tools::{ApprovalRequest, Approver};
use loom_store::{Db, LoomLayout, SessionRow};
use serde_json::{json, Value};

use crate::render;

#[derive(Debug, Clone, Default)]
pub struct Options {
    pub repo: Option<PathBuf>,
    pub model: Option<String>,
    pub backend: Option<String>,
    pub backend_url: Option<String>,
    pub api_key: Option<String>,
    pub trust: Option<String>,
    pub budget: Option<f64>,
    pub num_ctx: Option<u32>,
    pub json: bool,
    pub quiet: bool,
    pub yes: bool,
}

impl Options {
    pub fn cli_layer(&self) -> Value {
        let mut m = serde_json::Map::new();
        if let Some(v) = &self.model {
            m.insert("model".into(), json!(v));
        }
        if let Some(v) = &self.backend {
            m.insert("backend".into(), json!(v));
        }
        if let Some(v) = &self.backend_url {
            m.insert("backend_url".into(), json!(v));
        }
        if let Some(v) = &self.trust {
            m.insert("trust".into(), json!(v));
        }
        if let Some(v) = self.budget {
            m.insert("cost".into(), json!({ "budget": v }));
        }
        Value::Object(m)
    }
}

pub struct Ctx {
    pub repo: PathBuf,
    pub layout: LoomLayout,
    pub settings: Settings,
    pub db: Arc<Db>,
    pub backend: Arc<dyn ChatBackend>,
    pub trust: TrustPolicy,
    pub num_ctx: u32,
    pub opts: Options,
}

impl Ctx {
    pub fn build(opts: Options) -> LoomResult<Self> {
        let repo = match &opts.repo {
            Some(p) => absolute(p)?,
            None => find_repo_root()?,
        };
        if !repo.is_dir() {
            return Err(LoomError::Config(format!("仓库目录不存在：{}", repo.display())));
        }
        let layout = LoomLayout::new(&repo);
        layout.ensure()?;

        let mut loader = ConfigLoader::new(&repo);
        if let Ok(home) = std::env::var("LOOM_HOME") {
            loader = loader.with_global_dir(PathBuf::from(home));
        }
        let settings = loader.push_cli(opts.cli_layer()).load()?;

        if let Some(level) = &opts.trust {
            if loom_core::trust::TrustLevel::parse(level).is_none() {
                return Err(LoomError::Config(format!(
                    "未知信任级别 {level}；可用 L0..L4"
                )));
            }
        }

        let backend = build_backend(&settings, &opts)?;
        // `LOOM_DB` overrides the database location (default: the repo's
        // `.loom/memory.db`). It exists so an isolated acceptance workdir can
        // point the store at itself instead of a shared repo database, which
        // is what makes per-case state (memory, sessions) hermetic.
        let db_path = std::env::var("LOOM_DB")
            .map(PathBuf::from)
            .unwrap_or_else(|_| layout.memory_db());
        let db = Arc::new(Db::open(db_path)?);
        let trust = TrustPolicy {
            level: loom_core::trust::TrustLevel::parse(
                opts.trust.as_deref().unwrap_or(&settings.trust.to_string()),
            )
            .unwrap_or(settings.trust),
            command_whitelist: TrustPolicy::default().command_whitelist,
            remote: RemotePolicy {
                enabled: settings.remote_enabled,
                domains: settings.remote_domains.clone(),
                repos: settings.remote_repos.clone(),
                branches: settings.remote_branches.clone(),
                allow_protected_branch: settings.allow_protected_branch,
            },
        };

        let configured = opts.num_ctx.unwrap_or_else(|| {
            let backend_name = BackendKind::parse(&settings.backend)
                .map(|k| k.as_str().to_string())
                .unwrap_or_else(|| settings.backend.clone());
            CapabilityCache::load(layout.capability_cache())
                .get(&backend_name, &settings.model, None)
                .map(|p| p.context_limit)
                .unwrap_or(32_768)
        });
        let num_ctx = ((configured as f64 * settings.context_load_ratio).max(1024.0)) as u32;

        Ok(Self { repo, layout, settings, db, backend, trust, num_ctx, opts })
    }

    pub fn agent(&self) -> Agent {
        let output = self.settings.output_token_cap.min(8_192) as u32;
        let cfg = AgentConfig {
            model: self.settings.model.clone(),
            num_ctx: self.num_ctx,
            max_output_tokens: output,
            context_limit: (self.num_ctx as u64).saturating_sub(output as u64),
            max_tool_iterations: 12,
            temperature: 0.15,
            ratios: self.settings.ratios,
            budget_cu: self.settings.budget.limit,
            system_prompt: loom_agent::worker::default_system_prompt(),
            tools_enabled: self.settings.tools_enabled.clone(),
            tools_external: self.settings.tools_external.clone(),
            skills: loom_context::skill::load_skills(
                &self.repo.join(".loom/skills"),
            ),
            hooks: loom_agent::HookRegistry::new(),
            tools_mcp: self.settings.tools_mcp.clone(),
        };
        let mut agent = Agent::new(
            self.backend.clone(),
            self.db.clone(),
            self.repo.clone(),
            cfg,
        )
        .with_trust(self.trust.clone());
        if let Some(idx) = self.open_index().ok() {
            agent = agent.with_index(idx);
        }
        if !self.settings.embed_model.trim().is_empty() {
            agent = agent.with_embedding(self.settings.embed_model.clone());
        }
        agent
    }

    pub fn open_index(&self) -> LoomResult<Arc<IndexStore>> {
        let path = ensure_index_dir(&self.layout)?;
        Ok(Arc::new(IndexStore::open(path)?))
    }

    /// New session row + `session.start` event. The event log and the row are
    /// written before any model call, so an early crash is still explainable.
    pub fn new_session(&self, name: &str) -> LoomResult<SessionId> {
        let id = SessionId::new();
        self.db.insert_session(&SessionRow {
            id: id.clone(),
            parent_id: None,
            repo_path: self.repo.display().to_string(),
            model: self.settings.model.clone(),
            trust_level: self.trust.level.to_string(),
            budget: self.settings.budget.limit,
            status: "running".into(),
            name: Some(name.chars().take(80).collect()),
            started_at: loom_core::util::now_rfc3339(),
            ended_at: None,
        })?;
        self.db.append_event(
            &id,
            loom_core::event::EventKind::SessionStart,
            loom_core::event::payload::session_start(
                &self.repo.display().to_string(),
                &self.settings.model,
                &self.trust.level.to_string(),
                self.settings.budget.limit,
            ),
        )?;
        std::fs::create_dir_all(self.layout.session_dir(id.as_str()))?;
        Ok(id)
    }

    pub fn append(&self, session: &SessionId, kind: loom_core::event::EventKind, payload: Value) {
        if let Err(e) = self.db.append_event(session, kind, payload) {
            tracing::warn!(error = %e, "事件写入失败");
        }
    }

    pub fn end_session(&self, session: &SessionId, status: &str) {
        self.append(session, loom_core::event::EventKind::SessionEnd, json!({ "status": status }));
        if let Err(e) = self.db.end_session(session, status) {
            tracing::warn!(error = %e, "会话状态更新失败");
        }
        if let Ok(events) = self.db.load_events(session) {
            let _ = self.mirror_events(session, &events);
        }
    }

    /// Human- and tool-readable mirror of the authoritative DB event stream.
    /// Rewritten atomically so a reader never sees a half file.
    pub fn mirror_events(&self, session: &SessionId, events: &[Event]) -> LoomResult<PathBuf> {
        let path = self.layout.session_events(session.as_str());
        let mut body = String::new();
        for e in events {
            body.push_str(&e.to_jsonl());
            body.push('\n');
        }
        loom_core::util::atomic_write(&path, body.as_bytes())?;
        Ok(path)
    }

    pub fn session_dir(&self, session: &SessionId) -> PathBuf {
        self.layout.session_dir(session.as_str())
    }

    pub fn write_session_report(&self, session: &SessionId, body: &str) -> LoomResult<PathBuf> {
        let path = self.layout.session_report(session.as_str());
        loom_core::util::atomic_write(&path, body.as_bytes())?;
        Ok(path)
    }

    pub fn save_plan(&self, session: &SessionId, plan: &loom_core::plan::Plan) -> LoomResult<PathBuf> {
        let dir = self.session_dir(session);
        std::fs::create_dir_all(&dir)?;
        let path = dir.join("plan.json");
        loom_core::util::atomic_write(&path, serde_json::to_vec_pretty(plan)?.as_slice())?;
        Ok(path)
    }

    pub fn load_session_plan(&self, session: &SessionId) -> LoomResult<loom_core::plan::Plan> {
        let path = self.session_dir(session).join("plan.json");
        if !path.exists() {
            return Err(LoomError::NotFound(format!(
                "会话 {} 没有保存的计划（{} 不存在）；用 loom run 重新生成",
                session,
                path.display()
            )));
        }
        let text = std::fs::read_to_string(&path)?;
        serde_json::from_str(&text)
            .map_err(|e| LoomError::Config(format!("计划文件 {} 损坏：{e}", path.display())))
    }

    pub fn spent_cu(&self, session: &SessionId) -> f64 {
        self.db.usage_total_cu(session).unwrap_or(0.0)
    }

    pub fn budget_remaining(&self, session: &SessionId) -> f64 {
        (self.settings.budget.limit - self.spent_cu(session)).max(0.0)
    }

    pub fn approver(&self) -> Arc<dyn Approver> {
        Arc::new(TerminalApprover { yes: self.opts.yes })
    }
}

pub struct TerminalApprover {
    yes: bool,
}

#[async_trait::async_trait]
impl Approver for TerminalApprover {
    async fn approve(&self, request: &ApprovalRequest) -> bool {
        if self.yes {
            return true;
        }
        if !std::io::stdin().is_terminal() {
            eprintln!(
                "非交互环境，默认拒绝：{}（{}）。使用 --yes 显式批准。",
                request.action, request.detail
            );
            return false;
        }
        render::confirm(&format!(
            "批准 {}？\n  对象：{}\n  风险：{}",
            request.action, request.subject, request.risk
        ))
    }
}

fn absolute(p: &Path) -> LoomResult<PathBuf> {
    let p = if p.is_absolute() { p.to_path_buf() } else { std::env::current_dir()?.join(p) };
    Ok(std::fs::canonicalize(&p).unwrap_or(p))
}

/// Walk up from the working directory to the nearest repo marker (`.git` or
/// `.loom`), so commands work from a subdirectory.
pub fn find_repo_root() -> LoomResult<PathBuf> {
    let cwd = std::env::current_dir()?;
    let mut cur = Some(cwd.as_path());
    while let Some(dir) = cur {
        if dir.join(".git").exists() || dir.join(".loom").exists() {
            return Ok(dir.to_path_buf());
        }
        cur = dir.parent();
    }
    Ok(std::fs::canonicalize(&cwd).unwrap_or(cwd))
}

fn build_backend(settings: &Settings, opts: &Options) -> LoomResult<Arc<dyn ChatBackend>> {
    let kind = BackendKind::parse(&settings.backend).ok_or_else(|| {
        LoomError::Config(format!(
            "未知后端 {}；可用 ollama、openai-compat（oMLX）",
            settings.backend
        ))
    })?;
    let base_url = opts
        .backend_url
        .clone()
        .or_else(|| settings.backend_url.clone())
        .unwrap_or_else(|| match kind {
            BackendKind::Ollama => "http://127.0.0.1:11434".into(),
            BackendKind::OpenAiCompat => "http://127.0.0.1:8100/v1".into(),
            BackendKind::Mock => "http://127.0.0.1:11435/v1".into(),
        });
    let api_key = opts
        .api_key
        .clone()
        .or_else(|| std::env::var(&settings.api_key_env).ok())
        .or_else(|| std::env::var("LOOM_API_KEY").ok());

    let mut cfg = match kind {
        BackendKind::Ollama => BackendConfig::ollama(),
        BackendKind::OpenAiCompat => BackendConfig::omlx(),
        BackendKind::Mock => BackendConfig::mock(),
    };
    cfg.base_url = base_url.trim_end_matches('/').to_string();
    cfg.api_key = api_key;
    loom_backend::build(&cfg)
}

/// Bridges the backend embedding channel into the context layer's trait.
pub struct ChannelEmbedder {
    backend: Arc<dyn ChatBackend>,
    model: String,
}

impl ChannelEmbedder {
    pub fn new(backend: Arc<dyn ChatBackend>, model: impl Into<String>) -> Self {
        Self { backend, model: model.into() }
    }
}

#[async_trait::async_trait]
impl QueryEmbedder for ChannelEmbedder {
    async fn embed(&self, texts: &[String]) -> LoomResult<Vec<Vec<f32>>> {
        self.backend.embed(&self.model, texts).await
    }
}
