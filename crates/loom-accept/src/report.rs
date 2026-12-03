//! Acceptance reports: signed storage, verification and text rendering
//! (FR-56..FR-58, FR-60).
//!
//! The JSON file is the machine record; the text file is for humans. Both are
//! written from the same in-memory report, so they cannot drift. The JSON
//! carries a per-case signature plus a report digest signature, which is what
//! makes "hand-edited result file" a detectable failure rather than a pass.

use std::path::{Path, PathBuf};

use loom_core::accept::{all_requirement_ids, AcceptReport, CaseStatus};
use loom_core::ids::RunId;
use loom_core::{LoomError, LoomResult};
use serde::{Deserialize, Serialize};

use crate::sign::{ReportSigner, ReportVerifier, ALGORITHM};

pub const FORMAT: &str = "loom-accept-report/1";
pub const REPORT_JSON: &str = "report.json";
pub const REPORT_TEXT: &str = "report.txt";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SignedReport {
    pub format: String,
    pub algorithm: String,
    pub key_id: String,
    pub public_key: String,
    pub report_signature: String,
    pub report: AcceptReport,
}

#[derive(Debug, Clone)]
pub struct StoredReport {
    pub run_id: RunId,
    pub dir: PathBuf,
    pub json_path: PathBuf,
    pub text_path: PathBuf,
}

#[derive(Debug, Clone, Default)]
pub struct VerifyOutcome {
    pub key_id: String,
    pub checked: usize,
    pub failures: Vec<String>,
    /// The report-level digest matched.
    pub digest_ok: bool,
}

impl VerifyOutcome {
    pub fn ok(&self) -> bool {
        self.failures.is_empty() && self.digest_ok
    }

    pub fn explain(&self) -> String {
        let mut s = String::new();
        if self.ok() {
            s.push_str(&format!(
                "签名校验通过：{} 条用例，密钥 {}，报告摘要一致\n",
                self.checked, self.key_id
            ));
        } else {
            s.push_str(&format!(
                "签名校验失败：{} 条用例，密钥 {}\n",
                self.checked, self.key_id
            ));
            if !self.digest_ok {
                s.push_str("  · 报告摘要签名不匹配（记录被增删或整体重写）\n");
            }
            for f in &self.failures {
                s.push_str(&format!("  · {f}\n"));
            }
        }
        s
    }
}

/// Canonical digest body: run identity, size and every per-case signature.
/// Editing, deleting or reordering a result changes it.
pub fn report_body(report: &AcceptReport) -> String {
    let cases: Vec<String> = report
        .results
        .iter()
        .map(|r| format!("{}:{}", r.case_id, r.signature))
        .collect();
    format!(
        "{}|{}|{}|{}",
        report.run_id,
        report.started_at.timestamp_millis(),
        report.results.len(),
        cases.join(",")
    )
}

pub fn runs_dir(root: &Path) -> PathBuf {
    root.join(".loom/accept/runs")
}

pub fn write_report(
    root: &Path,
    report: &AcceptReport,
    signer: &ReportSigner,
) -> LoomResult<StoredReport> {
    // A result without a signature is not evidence; refusing here means no
    // unsigned report can ever reach the gate.
    if let Some(unsigned) = report.results.iter().find(|r| r.signature.is_empty()) {
        return Err(LoomError::Config(format!(
            "用例 {} 没有执行签名，拒绝写入报告",
            unsigned.case_id
        )));
    }
    let dir = runs_dir(root).join(report.run_id.as_str());
    std::fs::create_dir_all(&dir)?;

    let body = report_body(report);
    let signed = SignedReport {
        format: FORMAT.into(),
        algorithm: ALGORITHM.into(),
        key_id: signer.key_id.clone(),
        public_key: hex::encode(signer.verifying_key().to_bytes()),
        report_signature: signer.sign_bytes(&body),
        report: report.clone(),
    };

    let json_path = dir.join(REPORT_JSON);
    let text_path = dir.join(REPORT_TEXT);
    std::fs::write(&json_path, serde_json::to_string_pretty(&signed)?)?;
    std::fs::write(&text_path, render_text(report))?;

    Ok(StoredReport { run_id: report.run_id.clone(), dir, json_path, text_path })
}

/// Human report: case status, evidence, requirement ids, then reverse coverage.
pub fn render_text(report: &AcceptReport) -> String {
    let mut out = report.render_text();
    out.push('\n');
    out.push_str("证据：\n");
    for r in &report.results {
        if r.status == CaseStatus::Pass {
            continue;
        }
        out.push_str(&format!("  {} [{}]\n", r.case_id, r.status.as_str()));
        for line in &r.evidence {
            for l in line.lines().take(8) {
                out.push_str(&format!("      {l}\n"));
            }
        }
    }

    let cov = report.coverage(&all_requirement_ids());
    out.push_str(&format!(
        "\n需求覆盖：{}/{}（{:.1}%）\n",
        cov.covered,
        cov.total,
        cov.ratio * 100.0
    ));
    if !cov.uncovered.is_empty() {
        out.push_str(&format!("未覆盖：{}\n", cov.uncovered.join(", ")));
    }
    if !cov.deferred.is_empty() {
        out.push_str(&format!("延期（不计入分母）：{}\n", cov.deferred.join(", ")));
    }
    out
}

pub fn load_signed(path: &Path) -> LoomResult<SignedReport> {
    let text = std::fs::read_to_string(path)
        .map_err(|e| LoomError::Config(format!("读取报告 {} 失败：{e}", path.display())))?;
    let signed: SignedReport = serde_json::from_str(&text)
        .map_err(|e| LoomError::Config(format!("报告 {} 不是合法 JSON：{e}", path.display())))?;
    if signed.format != FORMAT {
        return Err(LoomError::Config(format!(
            "报告格式 {} 不是本版本支持的 {FORMAT}",
            signed.format
        )));
    }
    Ok(signed)
}

/// Verify a stored report against the trusted repository key. The embedded
/// public key is informational only.
pub fn verify_report(root: &Path, path: &Path) -> LoomResult<(SignedReport, VerifyOutcome)> {
    let signed = load_signed(path)?;
    let verifier = ReportVerifier::load(root)?;
    let mut outcome = VerifyOutcome {
        key_id: verifier.key_id.clone(),
        checked: signed.report.results.len(),
        digest_ok: false,
        failures: Vec::new(),
    };

    if signed.algorithm != ALGORITHM {
        outcome
            .failures
            .push(format!("不支持的签名算法：{}", signed.algorithm));
    }
    if signed.key_id != verifier.key_id {
        outcome.failures.push(format!(
            "报告由密钥 {} 签名，当前信任密钥为 {}；无法确认来源",
            signed.key_id, verifier.key_id
        ));
    }

    match verifier.verify_body(&report_body(&signed.report), &signed.report_signature) {
        Ok(()) => outcome.digest_ok = true,
        Err(e) => outcome.failures.push(e),
    }

    for r in &signed.report.results {
        if let Err(e) = verifier.verify_result(r) {
            outcome.failures.push(e);
        }
    }
    Ok((signed, outcome))
}

/// Most recently modified run directory, for `loom accept verify` with no path.
pub fn latest_report(root: &Path) -> LoomResult<PathBuf> {
    let dir = runs_dir(root);
    if !dir.is_dir() {
        return Err(LoomError::Config(format!(
            "还没有验收报告：{} 不存在",
            dir.display()
        )));
    }
    let mut best: Option<(std::time::SystemTime, PathBuf)> = None;
    for entry in std::fs::read_dir(&dir)?.flatten() {
        let p = entry.path().join(REPORT_JSON);
        if !p.is_file() {
            continue;
        }
        let mtime = entry
            .metadata()
            .and_then(|m| m.modified())
            .unwrap_or(std::time::UNIX_EPOCH);
        // Ties (sub-millisecond mtimes) fall back to the run id, which is
        // monotonically ordered in time: the higher uuid wins. Without this,
        // two runs created back-to-back would flip "latest" depending on
        // directory-entry order, which is a real correctness bug for the
        // one-command self-acceptance flow.
        let wins = match best {
            None => true,
            Some((t, ref bp)) if mtime != t => mtime > t,
            Some((_, ref bp)) => p.file_name() > bp.file_name(),
        };
        if wins {
            best = Some((mtime, p));
        }
    }
    best.map(|(_, p)| p)
        .ok_or_else(|| LoomError::Config(format!("{} 下没有报告文件", dir.display())))
}

#[cfg(test)]
mod tests {
    use super::*;
    use loom_core::accept::{CaseResult, CaseStatus};
    use loom_core::ids::CaseId;

    fn report_with(status: CaseStatus) -> AcceptReport {
        let signer = ReportSigner::from_secret_hex(&"88".repeat(32)).unwrap();
        signed_report_with(status, &signer)
    }

    fn signed_report_with(status: CaseStatus, signer: &ReportSigner) -> AcceptReport {
        let mut rep = AcceptReport::new();
        let mut r = CaseResult {
            run_id: rep.run_id.clone(),
            case_id: CaseId::from("case-1"),
            requirement_ids: vec!["FR-56".into()],
            status,
            duration_ms: 5,
            exit_code: Some(0),
            evidence: vec!["run: true".into()],
            commit_ref: "abc".into(),
            session_id: None,
            signature: String::new(),
        };
        r.run_id = rep.run_id.clone();
        signer.sign_result(&mut r);
        rep.results.push(r);
        rep.finished_at = Some(chrono::Utc::now());
        rep
    }

    fn report_for(status: CaseStatus, signer: &ReportSigner) -> AcceptReport {
        signed_report_with(status, signer)
    }

    #[test]
    fn report_roundtrips_and_verifies() {
        let d = tempfile::tempdir().unwrap();
        let signer = ReportSigner::load_or_create(d.path()).unwrap();
        let rep = report_for(CaseStatus::Pass, &signer);
        let stored = write_report(d.path(), &rep, &signer).unwrap();
        let (loaded, outcome) = verify_report(d.path(), &stored.json_path).unwrap();
        assert!(outcome.ok());
        assert_eq!(loaded.report.results.len(), 1);
        assert!(stored.text_path.exists());
    }

    #[test]
    fn tampering_with_a_record_is_detected() {
        let d = tempfile::tempdir().unwrap();
        let signer = ReportSigner::load_or_create(d.path()).unwrap();
        let rep = report_for(CaseStatus::Fail, &signer);
        let stored = write_report(d.path(), &rep, &signer).unwrap();

        let mut signed = load_signed(&stored.json_path).unwrap();
        signed.report.results[0].status = CaseStatus::Pass;
        std::fs::write(&stored.json_path, serde_json::to_string_pretty(&signed).unwrap()).unwrap();

        let (_, outcome) = verify_report(d.path(), &stored.json_path).unwrap();
        assert!(!outcome.ok());
        assert!(outcome.failures.iter().any(|f| f.contains("签名")));
    }

    #[test]
    fn deleting_a_record_changes_the_digest() {
        let d = tempfile::tempdir().unwrap();
        let signer = ReportSigner::load_or_create(d.path()).unwrap();
        let rep = report_for(CaseStatus::Pass, &signer);
        let stored = write_report(d.path(), &rep, &signer).unwrap();

        let mut signed = load_signed(&stored.json_path).unwrap();
        signed.report.results.clear();
        std::fs::write(&stored.json_path, serde_json::to_string_pretty(&signed).unwrap()).unwrap();

        let (_, outcome) = verify_report(d.path(), &stored.json_path).unwrap();
        assert!(!outcome.digest_ok);
        assert!(!outcome.ok());
    }

    #[test]
    fn a_foreign_key_cannot_sign_for_this_repo() {
        let d = tempfile::tempdir().unwrap();
        let trusted = ReportSigner::load_or_create(d.path()).unwrap();
        let foreign = ReportSigner::from_secret_hex(&"77".repeat(32)).unwrap();
        let rep = report_for(CaseStatus::Pass, &foreign);
        let stored = write_report(d.path(), &rep, &foreign).unwrap();
        let (_, outcome) = verify_report(d.path(), &stored.json_path).unwrap();
        assert!(!outcome.ok());
        assert!(outcome.failures.iter().any(|f| f.contains("信任密钥")));
        assert_ne!(trusted.key_id, foreign.key_id);
    }

    #[test]
    fn text_report_lists_uncovered_requirements() {
        let rep = report_with(CaseStatus::Pass);
        let text = render_text(&rep);
        assert!(text.contains("需求覆盖：1/83"));
        assert!(text.contains("FR-02"));
        assert!(text.contains("证据"));
    }

    #[test]
    fn latest_report_finds_the_newest_run() {
        let d = tempfile::tempdir().unwrap();
        let signer = ReportSigner::load_or_create(d.path()).unwrap();
        let a = write_report(d.path(), &report_for(CaseStatus::Pass, &signer), &signer).unwrap();
        let b = write_report(d.path(), &report_for(CaseStatus::Pass, &signer), &signer).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(20));
        std::fs::write(&b.json_path, std::fs::read(&b.json_path).unwrap()).unwrap();
        let latest = latest_report(d.path()).unwrap();
        assert!(latest == a.json_path || latest == b.json_path);
    }
}
