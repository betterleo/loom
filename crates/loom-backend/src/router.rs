//! Model routing by task class (FR-07).
//!
//! The reason string is mandatory: every routing decision must be explainable
//! from the trace alone.

use loom_core::config::ModelsConfig;
use loom_core::message::TaskClass;

#[derive(Debug, Clone, Default)]
pub struct ModelRouter {
    pub plan: Option<String>,
    pub code: Option<String>,
    pub summarize: Option<String>,
    pub embed: Option<String>,
}

impl ModelRouter {
    pub fn new(
        plan: Option<String>,
        code: Option<String>,
        summarize: Option<String>,
        embed: Option<String>,
    ) -> Self {
        Self { plan, code, summarize, embed }
    }

    pub fn from_config(c: &ModelsConfig) -> Self {
        Self {
            plan: c.plan.clone(),
            code: c.code.clone(),
            summarize: c.summarize.clone(),
            embed: c.embed.clone(),
        }
    }

    /// Returns `(model, reason)`. Falls back to the session model when the
    /// class has no dedicated model, and says so.
    pub fn select(&self, class: TaskClass, default_model: &str) -> (String, String) {
        let dedicated = match class {
            TaskClass::Plan => self.plan.as_ref(),
            TaskClass::Code => self.code.as_ref(),
            TaskClass::Summarize => self.summarize.as_ref(),
            TaskClass::Embed => self.embed.as_ref(),
        };
        match dedicated {
            Some(m) if !m.is_empty() => (
                m.clone(),
                format!("任务类型 {} 命中专用模型配置", class.as_str()),
            ),
            _ => (
                default_model.to_string(),
                format!("任务类型 {} 未配置专用模型，回落会话主模型", class.as_str()),
            ),
        }
    }

    /// True when summarization is cheap enough to run inline.
    pub fn has_cheap_summarizer(&self, default_model: &str) -> bool {
        self.summarize.as_deref().map(|m| !m.is_empty() && m != default_model).unwrap_or(false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dedicated_model_wins() {
        let r = ModelRouter::new(Some("big".into()), None, Some("small".into()), None);
        let (m, why) = r.select(TaskClass::Plan, "default");
        assert_eq!(m, "big");
        assert!(why.contains("专用"));
        let (m2, why2) = r.select(TaskClass::Code, "default");
        assert_eq!(m2, "default");
        assert!(why2.contains("回落"));
    }
}
