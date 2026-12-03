//! Four-level configuration with provenance (FR-64).
//!
//! Precedence: global < repo < env < CLI. The resolved value and the layer
//! that produced it are both retained, so "为什么是这个值" is answerable.

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use crate::cost::{Budget, CuWeights};
use crate::trust::TrustLevel;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ConfigSource {
    Default,
    Global,
    Repo,
    Env,
    Cli,
}

impl ConfigSource {
    pub fn as_str(self) -> &'static str {
        match self {
            ConfigSource::Default => "default",
            ConfigSource::Global => "global",
            ConfigSource::Repo => "repo",
            ConfigSource::Env => "env",
            ConfigSource::Cli => "cli",
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct MemoryConfig {
    #[serde(default)]
    pub scope: Option<String>,
    #[serde(default)]
    pub enabled: Option<bool>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RemoteConfig {
    #[serde(default)]
    pub enabled: Option<bool>,
    #[serde(default)]
    pub domains: Vec<String>,
    #[serde(default)]
    pub repos: Vec<String>,
    #[serde(default)]
    pub branches: Vec<String>,
    #[serde(default)]
    pub allow_protected_branch: Option<bool>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ContextConfig {
    #[serde(default)]
    pub system_ratio: Option<f64>,
    #[serde(default)]
    pub rules_ratio: Option<f64>,
    #[serde(default)]
    pub retrieval_ratio: Option<f64>,
    #[serde(default)]
    pub history_ratio: Option<f64>,
    #[serde(default)]
    pub output_ratio: Option<f64>,
    #[serde(default)]
    pub max_window_ratio: Option<f64>,
    #[serde(default)]
    pub memory_inject_ratio: Option<f64>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CostConfig {
    #[serde(default)]
    pub budget: Option<f64>,
    #[serde(default)]
    pub cu_input: Option<f64>,
    #[serde(default)]
    pub cu_output: Option<f64>,
    #[serde(default)]
    pub cu_seconds: Option<f64>,
    #[serde(default)]
    pub cu_mem_gb_min: Option<f64>,
    /// Shadow price only; never presented as a real charge.
    #[serde(default)]
    pub shadow_price: Option<f64>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct VerifyConfig {
    #[serde(default)]
    pub commands: Vec<String>,
    #[serde(default)]
    pub max_rounds: Option<u32>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct IndexConfig {
    #[serde(default)]
    pub languages: Vec<String>,
    #[serde(default)]
    pub exclude: Vec<String>,
    #[serde(default)]
    pub max_file_kb: Option<u64>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct EmbedConfig {
    #[serde(default)]
    pub provider: Option<String>,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub builtin_path: Option<String>,
    #[serde(default)]
    pub concurrency: Option<u32>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct LimitsConfig {
    #[serde(default)]
    pub command_timeout_s: Option<u64>,
    #[serde(default)]
    pub output_token_cap: Option<u64>,
    #[serde(default)]
    pub max_parallel_agents: Option<u32>,
    #[serde(default)]
    pub max_depth: Option<u32>,
    #[serde(default)]
    pub checkpoint_retain: Option<usize>,
    #[serde(default)]
    pub context_load_ratio: Option<f64>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ModelsConfig {
    #[serde(default)]
    pub plan: Option<String>,
    #[serde(default)]
    pub code: Option<String>,
    #[serde(default)]
    pub summarize: Option<String>,
    #[serde(default)]
    pub embed: Option<String>,
}

/// FR-65: external tool registration. Each entry names a tool and its
/// transport; the runner builds a [`ToolRegistry`] from builtins + these.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ToolConfig {
    /// Tool names to expose to the agent (default: all builtins).
    /// An empty list means "all builtins"; a non-empty list is a whitelist.
    #[serde(default)]
    pub enabled: Vec<String>,
    /// External tool definitions. Each is a JSON object with `name`,
    /// `description`, `command` (argv), `timeout_s`.
    #[serde(default)]
    pub external: Vec<Value>,
    /// MCP server definitions. Each is a JSON object with `name` and
    /// `command` (argv to spawn the server process).
    #[serde(default)]
    pub mcp: Vec<Value>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Config {
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub backend: Option<String>,
    #[serde(default)]
    pub backend_url: Option<String>,
    #[serde(default)]
    pub api_key_env: Option<String>,
    #[serde(default)]
    pub trust: Option<String>,
    #[serde(default)]
    pub memory: MemoryConfig,
    #[serde(default)]
    pub remote: RemoteConfig,
    #[serde(default)]
    pub context: ContextConfig,
    #[serde(default)]
    pub cost: CostConfig,
    #[serde(default)]
    pub verify: VerifyConfig,
    #[serde(default)]
    pub index: IndexConfig,
    #[serde(default)]
    pub embed: EmbedConfig,
    #[serde(default)]
    pub limits: LimitsConfig,
    #[serde(default)]
    pub models: ModelsConfig,
    #[serde(default)]
    pub tools: ToolConfig,
}

/// Concrete, fully-resolved settings. Every consumer reads this, never `Config`.
#[derive(Debug, Clone)]
pub struct Settings {
    pub model: String,
    pub backend: String,
    pub backend_url: Option<String>,
    pub api_key_env: String,
    pub trust: TrustLevel,
    pub memory_scope: String,
    pub memory_enabled: bool,
    pub remote_enabled: bool,
    pub remote_domains: Vec<String>,
    pub remote_repos: Vec<String>,
    pub remote_branches: Vec<String>,
    pub allow_protected_branch: bool,
    pub ratios: ContextRatios,
    pub budget: Budget,
    pub cu: CuWeights,
    pub shadow_price: f64,
    pub verify_commands: Vec<String>,
    pub verify_max_rounds: u32,
    pub index_languages: Vec<String>,
    pub index_exclude: Vec<String>,
    pub index_max_file_kb: u64,
    pub embed_provider: String,
    pub embed_model: String,
    pub embed_builtin_path: Option<String>,
    pub embed_concurrency: u32,
    pub command_timeout_s: u64,
    pub output_token_cap: u64,
    pub max_parallel_agents: u32,
    pub max_depth: u32,
    pub checkpoint_retain: usize,
    pub context_load_ratio: f64,
    pub models: ModelsConfig,
    pub tools_enabled: Vec<String>,
    pub tools_external: Vec<Value>,
    /// FR-69: MCP server definitions.
    pub tools_mcp: Vec<Value>,
    pub provenance: BTreeMap<String, ConfigSource>,
}

/// FR-16: the five segments must sum to 100% (±1 point).
#[derive(Debug, Clone, Copy)]
pub struct ContextRatios {
    pub system: f64,
    pub rules: f64,
    pub retrieval: f64,
    pub history: f64,
    pub output: f64,
}

impl Default for ContextRatios {
    fn default() -> Self {
        Self { system: 0.08, rules: 0.04, retrieval: 0.48, history: 0.25, output: 0.15 }
    }
}

impl ContextRatios {
    pub fn sum(&self) -> f64 {
        self.system + self.rules + self.retrieval + self.history + self.output
    }

    pub fn valid(&self) -> bool {
        (self.sum() - 1.0).abs() <= 0.01
    }

    pub fn as_pairs(&self) -> Vec<(String, f64)> {
        vec![
            ("system".into(), self.system),
            ("rules".into(), self.rules),
            ("retrieval".into(), self.retrieval),
            ("history".into(), self.history),
            ("output".into(), self.output),
        ]
    }
}

pub struct ConfigLoader {
    pub repo_root: PathBuf,
    pub global_dir: PathBuf,
    layers: Vec<(ConfigSource, String, Value)>,
}

impl ConfigLoader {
    pub fn new(repo_root: impl Into<PathBuf>) -> Self {
        let repo_root = repo_root.into();
        let global_dir = dirs::home_dir().unwrap_or_else(|| PathBuf::from(".")).join(".loom");
        Self { repo_root, global_dir, layers: Vec::new() }
    }

    pub fn with_global_dir(mut self, dir: impl Into<PathBuf>) -> Self {
        self.global_dir = dir.into();
        self
    }

    /// Loads global + repo + env. CLI overrides are added by the caller via
    /// `push_cli` so argument parsing stays in `loom-cli`.
    pub fn load(mut self) -> Result<Settings, crate::LoomError> {
        let global_path = self.global_dir.join("config.toml");
        if let Some(v) = read_toml(&global_path)? {
            self.layers.push((ConfigSource::Global, global_path.display().to_string(), v));
        }
        let repo_path = self.repo_root.join(".loom").join("config.toml");
        if let Some(v) = read_toml(&repo_path)? {
            self.layers.push((ConfigSource::Repo, repo_path.display().to_string(), v));
        }
        if let Some(v) = env_layer() {
            self.layers.push((ConfigSource::Env, "environment".into(), v));
        }
        self.resolve()
    }

    pub fn push_cli(mut self, v: Value) -> Self {
        self.layers.push((ConfigSource::Cli, "command line".into(), v));
        self
    }

    pub fn resolve(self) -> Result<Settings, crate::LoomError> {
        let mut merged: BTreeMap<String, Value> = BTreeMap::new();
        let mut provenance: BTreeMap<String, ConfigSource> = BTreeMap::new();

        for (source, _origin, value) in &self.layers {
            let mut flat = BTreeMap::new();
            flatten("", value, &mut flat);
            for (k, v) in flat {
                merged.insert(k.clone(), v);
                provenance.insert(k, *source);
            }
        }

        let nested = unflatten(&merged);
        let cfg: Config = serde_json::from_value(nested)
            .map_err(|e| crate::LoomError::Config(format!("配置项类型错误: {e}")))?;
        Ok(Settings::from_config(cfg, provenance))
    }

    /// FR-64 acceptance: explain the effective value of one key.
    pub fn explain(&self, key: &str) -> Option<(Value, ConfigSource)> {
        let mut result = None;
        for (source, _o, value) in &self.layers {
            let mut flat = BTreeMap::new();
            flatten("", value, &mut flat);
            if let Some(v) = flat.get(key) {
                result = Some((v.clone(), *source));
            }
        }
        result
    }
}

fn read_toml(path: &Path) -> Result<Option<Value>, crate::LoomError> {
    if !path.exists() {
        return Ok(None);
    }
    let text = std::fs::read_to_string(path)?;
    let tv: toml::Value = toml::from_str(&text)
        .map_err(|e| crate::LoomError::Config(format!("{}: {e}", path.display())))?;
    let jv = serde_json::to_value(tv)?;
    Ok(Some(jv))
}

fn flatten(prefix: &str, v: &Value, out: &mut BTreeMap<String, Value>) {
    match v {
        Value::Object(m) => {
            for (k, val) in m {
                let p = if prefix.is_empty() { k.clone() } else { format!("{prefix}.{k}") };
                flatten(&p, val, out);
            }
        }
        _ => {
            out.insert(prefix.to_string(), v.clone());
        }
    }
}

fn unflatten(map: &BTreeMap<String, Value>) -> Value {
    let mut root = Map::new();
    for (k, v) in map {
        let parts: Vec<&str> = k.split('.').collect();
        insert_path(&mut root, &parts, v.clone());
    }
    Value::Object(root)
}

fn insert_path(obj: &mut Map<String, Value>, parts: &[&str], v: Value) {
    if parts.is_empty() {
        return;
    }
    if parts.len() == 1 {
        obj.insert(parts[0].to_string(), v);
        return;
    }
    let entry = obj
        .entry(parts[0].to_string())
        .or_insert_with(|| Value::Object(Map::new()));
    if !entry.is_object() {
        *entry = Value::Object(Map::new());
    }
    if let Value::Object(m) = entry {
        insert_path(m, &parts[1..], v);
    }
}

fn env_layer() -> Option<Value> {
    let mut m = Map::new();
    let mut put = |key: &str, v: Value| {
        let parts: Vec<&str> = key.split('.').collect();
        insert_path(&mut m, &parts, v);
    };

    if let Ok(v) = std::env::var("LOOM_MODEL") {
        put("model", Value::String(v));
    }
    if let Ok(v) = std::env::var("LOOM_BACKEND") {
        put("backend", Value::String(v));
    }
    if let Ok(v) = std::env::var("LOOM_BACKEND_URL") {
        put("backend_url", Value::String(v));
    }
    if let Ok(v) = std::env::var("LOOM_API_KEY_ENV") {
        put("api_key_env", Value::String(v));
    }
    if let Ok(v) = std::env::var("LOOM_TRUST") {
        put("trust", Value::String(v));
    }
    if let Ok(v) = std::env::var("LOOM_MEMORY_SCOPE") {
        put("memory.scope", Value::String(v));
    }
    if let Ok(v) = std::env::var("LOOM_MEMORY_ENABLED") {
        put("memory.enabled", Value::Bool(v == "1" || v.eq_ignore_ascii_case("true")));
    }
    if let Ok(v) = std::env::var("LOOM_REMOTE_ENABLED") {
        put("remote.enabled", Value::Bool(v == "1" || v.eq_ignore_ascii_case("true")));
    }
    if let Ok(v) = std::env::var("LOOM_REMOTE_DOMAINS") {
        put("remote.domains", Value::Array(split_csv(&v)));
    }
    if let Ok(v) = std::env::var("LOOM_REMOTE_REPOS") {
        put("remote.repos", Value::Array(split_csv(&v)));
    }
    if let Ok(v) = std::env::var("LOOM_REMOTE_BRANCHES") {
        put("remote.branches", Value::Array(split_csv(&v)));
    }
    if let Ok(v) = std::env::var("LOOM_BUDGET") {
        if let Ok(f) = v.parse::<f64>() {
            put("cost.budget", Value::from(f));
        }
    }
    if let Ok(v) = std::env::var("LOOM_EMBED_PROVIDER") {
        put("embed.provider", Value::String(v));
    }
    if let Ok(v) = std::env::var("LOOM_EMBED_MODEL") {
        put("embed.model", Value::String(v));
    }
    if let Ok(v) = std::env::var("LOOM_TOOLS") {
        put("tools.enabled", Value::Array(split_csv(&v)));
    }
    if let Ok(v) = std::env::var("LOOM_TOOLS_EXTERNAL") {
        // JSON array of external tool definitions
        if let Ok(arr) = serde_json::from_str::<Vec<Value>>(&v) {
            put("tools.external", Value::Array(arr));
        }
    }
    if let Ok(v) = std::env::var("LOOM_TOOLS_MCP") {
        // JSON array of MCP server definitions
        if let Ok(arr) = serde_json::from_str::<Vec<Value>>(&v) {
            put("tools.mcp", Value::Array(arr));
        }
    }
    if m.is_empty() {
        None
    } else {
        Some(Value::Object(m))
    }
}

fn split_csv(s: &str) -> Vec<Value> {
    s.split(',').map(|x| Value::String(x.trim().to_string())).filter(|v| !v.as_str().unwrap_or("").is_empty()).collect()
}

impl Settings {
    pub fn from_config(c: Config, provenance: BTreeMap<String, ConfigSource>) -> Self {
        let ratios = ContextRatios {
            system: c.context.system_ratio.unwrap_or(0.08),
            rules: c.context.rules_ratio.unwrap_or(0.04),
            retrieval: c.context.retrieval_ratio.unwrap_or(0.48),
            history: c.context.history_ratio.unwrap_or(0.25),
            output: c.context.output_ratio.unwrap_or(0.15),
        };
        let budget_limit = c.cost.budget.unwrap_or(1000.0);
        Self {
            model: c.model.unwrap_or_else(|| "gpt-oss:20b".into()),
            backend: c.backend.unwrap_or_else(|| "ollama".into()),
            backend_url: c.backend_url,
            api_key_env: c.api_key_env.unwrap_or_else(|| "LOOM_API_KEY".into()),
            trust: c.trust.as_deref().and_then(TrustLevel::parse).unwrap_or_else(TrustLevel::session_default),
            memory_scope: c.memory.scope.unwrap_or_else(|| "repo".into()),
            memory_enabled: c.memory.enabled.unwrap_or(true),
            remote_enabled: c.remote.enabled.unwrap_or(false),
            remote_domains: c.remote.domains,
            remote_repos: c.remote.repos,
            remote_branches: c.remote.branches,
            allow_protected_branch: c.remote.allow_protected_branch.unwrap_or(false),
            ratios,
            budget: Budget { limit: budget_limit, hard_cap: budget_limit, ..Budget::default() },
            cu: CuWeights {
                input: c.cost.cu_input.unwrap_or(0.02),
                output: c.cost.cu_output.unwrap_or(0.05),
                seconds: c.cost.cu_seconds.unwrap_or(0.60),
                mem_gb_min: c.cost.cu_mem_gb_min.unwrap_or(0.10),
            },
            shadow_price: c.cost.shadow_price.unwrap_or(0.0),
            verify_commands: c.verify.commands,
            verify_max_rounds: c.verify.max_rounds.unwrap_or(3),
            index_languages: if c.index.languages.is_empty() {
                vec!["rust".into(), "python".into(), "javascript".into(), "typescript".into(), "go".into(), "java".into(), "c".into(), "cpp".into()]
            } else {
                c.index.languages
            },
            index_exclude: if c.index.exclude.is_empty() {
                vec!["**/node_modules/**".into(), "**/target/**".into(), "**/.git/**".into(), "**/dist/**".into(), "**/build/**".into()]
            } else {
                c.index.exclude
            },
            index_max_file_kb: c.index.max_file_kb.unwrap_or(1024),
            embed_provider: c.embed.provider.unwrap_or_else(|| "backend".into()),
            embed_model: c.embed.model.unwrap_or_else(|| "nomic-embed-text".into()),
            embed_builtin_path: c.embed.builtin_path,
            embed_concurrency: c.embed.concurrency.unwrap_or(1),
            command_timeout_s: c.limits.command_timeout_s.unwrap_or(120),
            output_token_cap: c.limits.output_token_cap.unwrap_or(8000),
            max_parallel_agents: c.limits.max_parallel_agents.unwrap_or(3),
            max_depth: c.limits.max_depth.unwrap_or(1),
            checkpoint_retain: c.limits.checkpoint_retain.unwrap_or(10),
            context_load_ratio: c.limits.context_load_ratio.unwrap_or(0.6),
            models: c.models,
            tools_enabled: c.tools.enabled,
            tools_external: c.tools.external,
            tools_mcp: c.tools.mcp,
            provenance,
        }
    }

    pub fn source_of(&self, key: &str) -> ConfigSource {
        self.provenance.get(key).copied().unwrap_or(ConfigSource::Default)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn loader_with(global: &str, repo: &str) -> ConfigLoader {
        let gdir = std::env::temp_dir().join(format!("loom-cfg-g-{}", uuid::Uuid::new_v4()));
        let rdir = std::env::temp_dir().join(format!("loom-cfg-r-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(gdir.join(".loom")).unwrap();
        std::fs::create_dir_all(rdir.join(".loom")).unwrap();
        std::fs::write(gdir.join(".loom/config.toml"), global).unwrap();
        std::fs::write(rdir.join(".loom/config.toml"), repo).unwrap();
        ConfigLoader::new(&rdir).with_global_dir(gdir.join(".loom"))
    }

    #[test]
    fn repo_overrides_global_and_provenance_is_kept() {
        let l = loader_with("model = \"a\"\n[memory]\nscope = \"repo\"\n", "model = \"b\"\n");
        let s = l.load().unwrap();
        assert_eq!(s.model, "b");
        assert_eq!(s.source_of("model"), ConfigSource::Repo);
        assert_eq!(s.source_of("memory.scope"), ConfigSource::Global);
        assert_eq!(s.memory_scope, "repo");
    }

    #[test]
    fn privacy_keys_default_off() {
        let l = loader_with("", "");
        let s = l.load().unwrap();
        assert!(!s.remote_enabled);
        assert!(s.remote_domains.is_empty());
        assert_eq!(s.memory_scope, "repo");
    }

    #[test]
    fn ratios_sum_to_one() {
        assert!(ContextRatios::default().valid());
    }

    #[test]
    fn nested_arrays_are_leaves() {
        let l = loader_with("", "[remote]\ndomains = [\"github.com\"]\n");
        let s = l.load().unwrap();
        assert_eq!(s.remote_domains, vec!["github.com"]);
    }
}
