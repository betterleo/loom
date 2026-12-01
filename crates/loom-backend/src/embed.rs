//! Embedding channel (FR-68).
//!
//! Two channels behind one trait. The embedding channel owns its own semaphore
//! and never shares the generation queue: on a single-concurrency backend,
//! sharing would put every retrieval behind a generation and make the 300ms
//! P95 target impossible — this is a precondition, not an optimization.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;

use async_trait::async_trait;
use loom_core::{LoomError, LoomResult};
use tokio::sync::Semaphore;

use crate::ChatBackend;

#[async_trait]
pub trait EmbeddingProvider: Send + Sync {
    fn name(&self) -> &str;
    fn dim(&self) -> Option<usize>;
    async fn embed(&self, texts: &[String]) -> LoomResult<Vec<Vec<f32>>>;
}

/// Channel A: the backend's own embedding endpoint.
pub struct BackendEmbedder {
    backend: Arc<dyn ChatBackend>,
    model: String,
    /// Independent quota (FR-68). Defaults to 1 for single-instance backends,
    /// configurable upward without touching generation.
    sem: Arc<Semaphore>,
    calls: AtomicUsize,
}

impl BackendEmbedder {
    pub fn new(backend: Arc<dyn ChatBackend>, model: impl Into<String>, concurrency: usize) -> Self {
        Self {
            backend,
            model: model.into(),
            sem: Arc::new(Semaphore::new(concurrency.max(1))),
            calls: AtomicUsize::new(0),
        }
    }

    pub fn calls(&self) -> usize {
        self.calls.load(Ordering::Relaxed)
    }
}

#[async_trait]
impl EmbeddingProvider for BackendEmbedder {
    fn name(&self) -> &str {
        "backend"
    }

    fn dim(&self) -> Option<usize> {
        None
    }

    async fn embed(&self, texts: &[String]) -> LoomResult<Vec<Vec<f32>>> {
        if texts.is_empty() {
            return Ok(vec![]);
        }
        let _permit = self
            .sem
            .acquire()
            .await
            .map_err(|_| LoomError::Internal("嵌入闸门已关闭".into()))?;
        self.calls.fetch_add(1, Ordering::Relaxed);
        self.backend.embed(&self.model, texts).await
    }
}

/// Channel B: a locally hosted lightweight model.
pub struct LocalEmbedder {
    #[cfg(feature = "builtin-embed")]
    inner: crate::builtin::BuiltinEmbedder,
    #[cfg(not(feature = "builtin-embed"))]
    _private: (),
}

impl LocalEmbedder {
    /// Returns `None` when the model directory or the feature is missing, which
    /// is the signal to fall back rather than fail (FR-68).
    pub fn try_load(dir: &std::path::Path) -> Option<Self> {
        #[cfg(feature = "builtin-embed")]
        {
            crate::builtin::BuiltinEmbedder::load(dir).ok().map(|inner| Self { inner })
        }
        #[cfg(not(feature = "builtin-embed"))]
        {
            let _ = dir;
            None
        }
    }
}

#[async_trait]
impl EmbeddingProvider for LocalEmbedder {
    fn name(&self) -> &str {
        "builtin"
    }

    fn dim(&self) -> Option<usize> {
        #[cfg(feature = "builtin-embed")]
        {
            Some(self.inner.dim())
        }
        #[cfg(not(feature = "builtin-embed"))]
        {
            None
        }
    }

    async fn embed(&self, texts: &[String]) -> LoomResult<Vec<Vec<f32>>> {
        #[cfg(feature = "builtin-embed")]
        {
            let inner = &self.inner;
            let owned: Vec<String> = texts.to_vec();
            // Candle inference is CPU-bound; keep it off the async reactor.
            tokio::task::spawn_blocking(move || inner.embed(&owned))
                .await
                .map_err(|e| LoomError::Internal(format!("嵌入任务失败: {e}")))?
        }
        #[cfg(not(feature = "builtin-embed"))]
        {
            let _ = texts;
            Err(LoomError::Config(
                "内置嵌入模型未编译进本版本（需 --features builtin-embed）".into(),
            ))
        }
    }
}

/// Primary + fallback with an explicit, traceable channel switch.
pub struct EmbeddingChannel {
    primary: Arc<dyn EmbeddingProvider>,
    fallback: Option<Arc<dyn EmbeddingProvider>>,
    switched: AtomicBool,
    switch_count: AtomicUsize,
}

impl EmbeddingChannel {
    pub fn new(primary: Arc<dyn EmbeddingProvider>, fallback: Option<Arc<dyn EmbeddingProvider>>) -> Self {
        Self { primary, fallback, switched: AtomicBool::new(false), switch_count: AtomicUsize::new(0) }
    }

    pub fn active_name(&self) -> &str {
        if self.switched.load(Ordering::Relaxed) {
            self.fallback.as_ref().map(|f| f.name()).unwrap_or(self.primary.name())
        } else {
            self.primary.name()
        }
    }

    /// Non-zero means a channel switch happened and must be surfaced.
    pub fn switch_count(&self) -> usize {
        self.switch_count.load(Ordering::Relaxed)
    }

    pub async fn embed(&self, texts: &[String]) -> LoomResult<Vec<Vec<f32>>> {
        if !self.switched.load(Ordering::Relaxed) {
            match self.primary.embed(texts).await {
                Ok(v) => return Ok(v),
                Err(e) => match &self.fallback {
                    Some(_) => {
                        tracing::warn!(error = %e, from = self.primary.name(), "嵌入通道回落");
                        self.switched.store(true, Ordering::Relaxed);
                        self.switch_count.fetch_add(1, Ordering::Relaxed);
                    }
                    None => return Err(e),
                },
            }
        }
        match &self.fallback {
            Some(f) => f.embed(texts).await,
            None => Err(LoomError::Internal("嵌入通道不可用".into())),
        }
    }
}

/// Cosine similarity, used by retrieval reranking.
pub fn cosine(a: &[f32], b: &[f32]) -> f32 {
    if a.len() != b.len() || a.is_empty() {
        return 0.0;
    }
    let mut dot = 0.0f32;
    let mut na = 0.0f32;
    let mut nb = 0.0f32;
    for i in 0..a.len() {
        dot += a[i] * b[i];
        na += a[i] * a[i];
        nb += b[i] * b[i];
    }
    if na == 0.0 || nb == 0.0 {
        return 0.0;
    }
    dot / (na.sqrt() * nb.sqrt())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cosine_is_bounded() {
        assert!((cosine(&[1.0, 0.0], &[1.0, 0.0]) - 1.0).abs() < 1e-6);
        assert!(cosine(&[1.0, 0.0], &[0.0, 1.0]).abs() < 1e-6);
        assert_eq!(cosine(&[], &[]), 0.0);
    }

    struct AlwaysFails;
    #[async_trait]
    impl EmbeddingProvider for AlwaysFails {
        fn name(&self) -> &str { "fails" }
        fn dim(&self) -> Option<usize> { None }
        async fn embed(&self, _: &[String]) -> LoomResult<Vec<Vec<f32>>> {
            Err(LoomError::Network("down".into()))
        }
    }

    struct AlwaysWorks;
    #[async_trait]
    impl EmbeddingProvider for AlwaysWorks {
        fn name(&self) -> &str { "works" }
        fn dim(&self) -> Option<usize> { Some(2) }
        async fn embed(&self, t: &[String]) -> LoomResult<Vec<Vec<f32>>> {
            Ok(t.iter().map(|_| vec![1.0, 0.0]).collect())
        }
    }

    #[tokio::test]
    async fn falls_back_and_reports_switch() {
        let ch = EmbeddingChannel::new(Arc::new(AlwaysFails), Some(Arc::new(AlwaysWorks)));
        let out = ch.embed(&["a".into()]).await.unwrap();
        assert_eq!(out.len(), 1);
        assert_eq!(ch.active_name(), "works");
        assert_eq!(ch.switch_count(), 1);
    }
}
