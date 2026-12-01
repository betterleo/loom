//! The result envelope: the only data channel from child to parent (FR-34).
//!
//! Fixed fields, no free-form extension, hard token ceiling. `deny_unknown_fields`
//! is what makes "不得自由扩展" enforceable at deserialization time.

use serde::{Deserialize, Serialize};

use crate::util::{sha256_hex, TokenEstimator};

pub const ENVELOPE_TOKEN_CAP: u64 = 1500;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum EnvelopeStatus {
    Ok,
    Partial,
    Blocked,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Finding {
    pub claim: String,
    pub evidence: String,
}

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct EnvelopeCost {
    #[serde(default)]
    pub tokens: u64,
    #[serde(default)]
    pub seconds: f64,
    #[serde(default)]
    pub cu: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Envelope {
    pub status: EnvelopeStatus,
    pub summary: String,
    #[serde(default)]
    pub findings: Vec<Finding>,
    #[serde(default)]
    pub files_changed: Vec<String>,
    #[serde(default)]
    pub artifacts: Vec<String>,
    #[serde(default)]
    pub open_questions: Vec<String>,
    #[serde(default)]
    pub confidence: f32,
    #[serde(default)]
    pub cost: EnvelopeCost,
}

impl Envelope {
    pub fn blocked(reason: impl Into<String>) -> Self {
        Self {
            status: EnvelopeStatus::Blocked,
            summary: reason.into(),
            findings: vec![],
            files_changed: vec![],
            artifacts: vec![],
            open_questions: vec![],
            confidence: 0.0,
            cost: EnvelopeCost::default(),
        }
    }

    /// 80%-of-budget wrap-up produces a partial envelope, never a silent
    /// truncation (FR-35).
    pub fn partial(summary: impl Into<String>, open_questions: Vec<String>) -> Self {
        Self {
            status: EnvelopeStatus::Partial,
            summary: summary.into(),
            findings: vec![],
            files_changed: vec![],
            artifacts: vec![],
            open_questions,
            confidence: 0.5,
            cost: EnvelopeCost::default(),
        }
    }

    pub fn token_len(&self, est: &TokenEstimator) -> u64 {
        let mut n = est.estimate(&self.summary);
        for f in &self.findings {
            n += est.estimate(&f.claim) + est.estimate(&f.evidence);
        }
        for s in self.files_changed.iter().chain(self.artifacts.iter()).chain(self.open_questions.iter()) {
            n += est.estimate(s);
        }
        n
    }

    /// Rejects an oversized or self-contradictory envelope. The parent must
    /// never receive a payload it cannot budget for.
    pub fn validate(&self, est: &TokenEstimator) -> Result<(), String> {
        let n = self.token_len(est);
        if n > ENVELOPE_TOKEN_CAP {
            return Err(format!("信封 {n} token 超过上限 {ENVELOPE_TOKEN_CAP}"));
        }
        if !(0.0..=1.0).contains(&self.confidence) {
            return Err("confidence 必须在 0..=1".into());
        }
        if self.status == EnvelopeStatus::Ok && self.summary.trim().is_empty() {
            return Err("status=ok 但摘要为空".into());
        }
        Ok(())
    }

    pub fn digest(&self) -> String {
        sha256_hex(self.summary.as_bytes())
    }

    /// Compact rendering for the parent context. Deliberately lossy: only the
    /// envelope ever crosses the boundary (FR-33).
    pub fn render(&self) -> String {
        let mut s = format!("[子智能体结果 {}]\n{}\n", status_str(self.status), self.summary);
        if !self.findings.is_empty() {
            s.push_str("发现:\n");
            for f in &self.findings {
                s.push_str(&format!("- {} ({})\n", f.claim, f.evidence));
            }
        }
        if !self.files_changed.is_empty() {
            s.push_str(&format!("变更文件: {}\n", self.files_changed.join(", ")));
        }
        if !self.open_questions.is_empty() {
            s.push_str(&format!("未决问题: {}\n", self.open_questions.join("; ")));
        }
        s.push_str(&format!("置信度: {:.2}\n", self.confidence));
        s
    }
}

fn status_str(s: EnvelopeStatus) -> &'static str {
    match s {
        EnvelopeStatus::Ok => "ok",
        EnvelopeStatus::Partial => "partial",
        EnvelopeStatus::Blocked => "blocked",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_unknown_fields() {
        let json = r#"{"status":"ok","summary":"x","extra":"nope"}"#;
        assert!(serde_json::from_str::<Envelope>(json).is_err());
    }

    #[test]
    fn fills_missing_fields_with_empty() {
        let json = r#"{"status":"ok","summary":"done"}"#;
        let e: Envelope = serde_json::from_str(json).unwrap();
        assert!(e.findings.is_empty());
        assert_eq!(e.confidence, 0.0);
    }

    #[test]
    fn enforces_token_cap() {
        let est = TokenEstimator::default();
        let e = Envelope {
            status: EnvelopeStatus::Ok,
            summary: "中文".repeat(4000),
            findings: vec![],
            files_changed: vec![],
            artifacts: vec![],
            open_questions: vec![],
            confidence: 0.9,
            cost: EnvelopeCost::default(),
        };
        assert!(e.validate(&est).is_err());
    }

    #[test]
    fn rejects_out_of_range_confidence() {
        let est = TokenEstimator::default();
        let mut e = Envelope::blocked("x");
        e.confidence = 1.5;
        assert!(e.validate(&est).is_err());
    }
}
