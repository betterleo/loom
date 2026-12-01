//! Capability profile and 24h cache (FR-04).
//!
//! A profile records what a backend+model can actually do, so upper layers
//! degrade explicitly instead of discovering limits at runtime. The cache is
//! keyed by model digest: a model update invalidates it automatically.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use chrono::{DateTime, Duration, Utc};
use loom_core::{LoomError, LoomResult};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct CapabilityProfile {
    pub backend: String,
    pub model: String,
    /// Model digest/version. Any change forces a re-probe.
    #[serde(default)]
    pub digest: String,
    pub context_limit: u32,
    pub native_tools: bool,
    pub streaming: bool,
    /// How many requests this instance can truly run in parallel.
    pub parallelism: u32,
    pub embedding: bool,
    pub thinking: bool,
    pub probed_at: DateTime<Utc>,
    #[serde(default = "default_ttl")]
    pub ttl_hours: i64,
    /// True when a feature was probed as missing and a fallback is in use.
    #[serde(default)]
    pub degraded: bool,
    #[serde(default)]
    pub notes: Vec<String>,
}

fn default_ttl() -> i64 {
    24
}

impl CapabilityProfile {
    pub fn new(backend: impl Into<String>, model: impl Into<String>) -> Self {
        Self {
            backend: backend.into(),
            model: model.into(),
            digest: String::new(),
            context_limit: 8192,
            native_tools: false,
            streaming: true,
            parallelism: 1,
            embedding: false,
            thinking: false,
            probed_at: Utc::now(),
            ttl_hours: default_ttl(),
            degraded: false,
            notes: vec![],
        }
    }

    pub fn cache_key(&self) -> String {
        format!("{}:{}", self.backend, self.model)
    }

    pub fn is_valid(&self, now: DateTime<Utc>, current_digest: Option<&str>) -> bool {
        if now > self.probed_at + Duration::hours(self.ttl_hours) {
            return false;
        }
        if let Some(d) = current_digest {
            if !self.digest.is_empty() && self.digest != d {
                return false;
            }
        }
        true
    }

    /// FR-02: Ollama's context length is not the model maximum; the effective
    /// value is what we actually send, clamped by the load-memory policy.
    pub fn effective_context(&self, load_ratio: f64) -> u32 {
        let ratio = load_ratio.clamp(0.1, 0.9);
        ((self.context_limit as f64) * ratio).max(1024.0) as u32
    }

    pub fn describe(&self) -> String {
        format!(
            "{} / {}  上下文 {}  原生工具 {}  流式 {}  并发 {}  嵌入 {}{}",
            self.backend,
            self.model,
            self.context_limit,
            yes(self.native_tools),
            yes(self.streaming),
            self.parallelism,
            yes(self.embedding),
            if self.degraded { "  [已降级]" } else { "" }
        )
    }
}

fn yes(b: bool) -> &'static str {
    if b {
        "是"
    } else {
        "否"
    }
}

#[derive(Debug, Clone)]
pub struct CapabilityCache {
    path: PathBuf,
    entries: HashMap<String, CapabilityProfile>,
}

impl CapabilityCache {
    pub fn load(path: impl Into<PathBuf>) -> Self {
        let path = path.into();
        let entries = std::fs::read_to_string(&path)
            .ok()
            .and_then(|t| serde_json::from_str::<HashMap<String, CapabilityProfile>>(&t).ok())
            .unwrap_or_default();
        Self { path, entries }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn get(&self, backend: &str, model: &str, digest: Option<&str>) -> Option<&CapabilityProfile> {
        let key = format!("{backend}:{model}");
        self.entries
            .get(&key)
            .filter(|p| p.is_valid(Utc::now(), digest))
    }

    pub fn put(&mut self, profile: CapabilityProfile) -> LoomResult<()> {
        self.entries.insert(profile.cache_key(), profile);
        self.flush()
    }

    pub fn invalidate(&mut self, backend: &str, model: &str) {
        self.entries.remove(&format!("{backend}:{model}"));
    }

    pub fn clear(&mut self) -> LoomResult<()> {
        self.entries.clear();
        self.flush()
    }

    fn flush(&self) -> LoomResult<()> {
        if let Some(parent) = self.path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let body = serde_json::to_vec_pretty(&self.entries)
            .map_err(|e| LoomError::Internal(format!("能力画像序列化失败: {e}")))?;
        loom_core::util::atomic_write(&self.path, &body)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp_cache() -> CapabilityCache {
        let dir = std::env::temp_dir().join(format!("loom-cap-{}", uuid::Uuid::new_v4()));
        CapabilityCache::load(dir.join("cap.json"))
    }

    #[test]
    fn expired_profile_is_invalid() {
        let mut p = CapabilityProfile::new("ollama", "m");
        p.probed_at = Utc::now() - Duration::hours(25);
        assert!(!p.is_valid(Utc::now(), None));
    }

    #[test]
    fn digest_change_invalidates() {
        let mut p = CapabilityProfile::new("ollama", "m");
        p.digest = "abc".into();
        assert!(p.is_valid(Utc::now(), Some("abc")));
        assert!(!p.is_valid(Utc::now(), Some("def")));
    }

    #[test]
    fn cache_roundtrips() {
        let mut c = tmp_cache();
        let p = CapabilityProfile::new("ollama", "m");
        c.put(p.clone()).unwrap();
        let c2 = CapabilityCache::load(c.path());
        assert_eq!(c2.get("ollama", "m", None).unwrap().model, "m");
    }

    #[test]
    fn effective_context_respects_load_ratio() {
        let mut p = CapabilityProfile::new("x", "y");
        p.context_limit = 10000;
        assert_eq!(p.effective_context(0.6), 6000);
        assert_eq!(p.effective_context(2.0), 9000);
    }
}
