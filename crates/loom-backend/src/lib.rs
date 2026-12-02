//! L6: backend adapters.
//!
//! The rule that keeps this layer honest (FR-01, NFR-07): nothing above this
//! crate may mention a backend name. Adapters differ, the trait does not.

pub mod capability;
pub mod embed;
pub mod health;
pub mod normalize;
pub mod ollama;
pub mod openai;
pub mod router;

#[cfg(feature = "builtin-embed")]
pub mod builtin;

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use futures_util::stream::BoxStream;
use loom_core::message::{ChatRequest, ChatResponse, StreamEvent, TaskClass};
use loom_core::{LoomError, LoomResult};
use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;

pub use capability::{CapabilityCache, CapabilityProfile};
pub use health::HealthTracker;
pub use router::ModelRouter;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BackendKind {
    Ollama,
    OpenAiCompat,
    /// A scripted OpenAI-compatible endpoint (see `examples/loom-mock-backend`).
    /// The wire contract is identical to oMLX; only the *content* of each reply
    /// is driven by a replies file. Exposed so a `mock` backend can be selected
    /// from config/env while the real chat path stays 100% honest (every byte
    /// comes back over HTTP from the endpoint).
    Mock,
}

impl BackendKind {
    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "ollama" => Some(BackendKind::Ollama),
            "omlx" | "openai" | "openai-compat" | "compat" | "remote" => Some(BackendKind::OpenAiCompat),
            "mock" | "scripted" => Some(BackendKind::Mock),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            BackendKind::Ollama => "ollama",
            BackendKind::OpenAiCompat => "openai-compat",
            BackendKind::Mock => "mock",
        }
    }
}

#[derive(Debug, Clone)]
pub struct BackendConfig {
    pub kind: BackendKind,
    pub base_url: String,
    pub api_key: Option<String>,
    pub timeout: Duration,
    /// Declared concurrency; oMLX single-instance is 1 (FR-03).
    pub concurrency: usize,
}

impl BackendConfig {
    pub fn ollama() -> Self {
        Self {
            kind: BackendKind::Ollama,
            base_url: "http://127.0.0.1:11434".into(),
            api_key: None,
            timeout: Duration::from_secs(600),
            concurrency: 2,
        }
    }

    pub fn omlx() -> Self {
        Self {
            kind: BackendKind::OpenAiCompat,
            base_url: "http://127.0.0.1:8100/v1".into(),
            api_key: std::env::var("LOOM_API_KEY").ok(),
            timeout: Duration::from_secs(600),
            concurrency: 1,
        }
    }

    /// Scripted endpoint. Replies come from the endpoint's `MOCK_REPLIES` file;
    /// the base_url is where that endpoint is listening.
    pub fn mock() -> Self {
        Self {
            kind: BackendKind::Mock,
            base_url: "http://127.0.0.1:11435/v1".into(),
            api_key: None,
            timeout: Duration::from_secs(60),
            concurrency: 2,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct ModelInfo {
    pub name: String,
    #[serde(default)]
    pub size: Option<u64>,
    #[serde(default)]
    pub digest: Option<String>,
    #[serde(default)]
    pub family: Option<String>,
    #[serde(default)]
    pub parameter_size: Option<String>,
    #[serde(default)]
    pub quantization: Option<String>,
    #[serde(default)]
    pub context_limit: Option<u32>,
    #[serde(default)]
    pub capabilities: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct LoadedModel {
    pub name: String,
    #[serde(default)]
    pub size_vram: Option<u64>,
}

/// The one abstraction the whole product depends on.
#[async_trait]
pub trait ChatBackend: Send + Sync {
    fn kind(&self) -> BackendKind;
    fn base_url(&self) -> &str;
    /// Effective concurrency after platform/instance constraints.
    fn concurrency(&self) -> usize;

    async fn chat(&self, req: &ChatRequest) -> LoomResult<ChatResponse>;

    async fn chat_stream(
        &self,
        req: ChatRequest,
        cancel: CancellationToken,
    ) -> LoomResult<BoxStream<'static, LoomResult<StreamEvent>>>;

    async fn list_models(&self) -> LoomResult<Vec<ModelInfo>>;
    async fn loaded_models(&self) -> LoomResult<Vec<LoadedModel>>;
    async fn probe(&self, model: &str) -> LoomResult<CapabilityProfile>;
    async fn embed(&self, model: &str, input: &[String]) -> LoomResult<Vec<Vec<f32>>>;
}

pub fn build(cfg: &BackendConfig) -> LoomResult<Arc<dyn ChatBackend>> {
    let client = reqwest::Client::builder()
        .timeout(cfg.timeout)
        .connect_timeout(Duration::from_secs(5))
        .build()
        .map_err(|e| LoomError::Backend { backend: cfg.kind.as_str().into(), message: e.to_string() })?;

    // The mock backend speaks the same OpenAI-compatible wire protocol; the
    // endpoint it points at is scripted. Reusing the adapter keeps one
    // normalizer for all non-Ollama backends.
    Ok(match cfg.kind {
        BackendKind::Ollama => Arc::new(ollama::OllamaBackend::new(cfg.clone(), client)),
        BackendKind::OpenAiCompat | BackendKind::Mock => {
            Arc::new(openai::OpenAiBackend::new(cfg.clone(), client))
        }
    })
}

/// Primary + optional fallback. Failover is a policy decision, so it lives here
/// and not inside either adapter (FR-08).
pub struct Backends {
    pub primary: Arc<dyn ChatBackend>,
    pub fallback: Option<Arc<dyn ChatBackend>>,
    pub health: HealthTracker,
}

impl Backends {
    pub fn new(primary: Arc<dyn ChatBackend>, fallback: Option<Arc<dyn ChatBackend>>) -> Self {
        Self { primary, fallback, health: HealthTracker::new() }
    }

    pub async fn chat(&self, req: &ChatRequest) -> LoomResult<ChatResponse> {
        match self.primary.chat(req).await {
            Ok(r) => {
                self.health.record_success();
                Ok(r)
            }
            Err(e) => {
                self.health.record_failure(&e);
                match (&self.fallback, self.health.is_unhealthy()) {
                    (Some(fb), true) => {
                        tracing::warn!(error = %e, "主后端不健康，切换备用后端");
                        fb.chat(req).await
                    }
                    _ => Err(e),
                }
            }
        }
    }

    pub async fn embed(&self, model: &str, input: &[String]) -> LoomResult<Vec<Vec<f32>>> {
        match self.primary.embed(model, input).await {
            Ok(v) => Ok(v),
            Err(e) => match &self.fallback {
                Some(fb) if self.health.is_unhealthy() => fb.embed(model, input).await,
                _ => Err(e),
            },
        }
    }

    /// FR-07: routing decision + reason is written into the trace.
    pub fn model_for(&self, router: &ModelRouter, class: TaskClass, default_model: &str) -> (String, String) {
        router.select(class, default_model)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backend_kind_parsing_never_leaks_to_upper_layers() {
        assert_eq!(BackendKind::parse("ollama"), Some(BackendKind::Ollama));
        assert_eq!(BackendKind::parse("oMLX"), Some(BackendKind::OpenAiCompat));
        assert_eq!(BackendKind::parse("nope"), None);
    }
}
