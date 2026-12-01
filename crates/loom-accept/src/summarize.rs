//! Machine-readable run summaries (FR-56 companion, self-gating for ac13).
//!
//! The human report deliberately hides passing-case evidence to stay
//! readable; these helpers expose the same data (status, exit codes,
//! per-requirement coverage, gate verdict) in a stable tokenised form that
//! acceptance cases can assert on with plain `contains`. This is what lets
//! the suite gate *itself* without parsing prose.

use std::path::{Path, PathBuf};

use loom_core::{LoomError, LoomResult};

/// Locate a stored report: accept either `run-<uuid>` / a run directory, or a
/// `report.json` path.
fn resolve_run(path: &Path) -> LoomResult<loom_core::ids::RunId> {
    let p = path.to_path_buf();
    if let Some(name) = p.file_name().and_then(|n| n.to_str()) {
        if name == "report.json" {
            if let Some(dir) = p.parent().filter(|d| d.file_name().and_then(|n| n.to_str()).map(|s| s.starts_with("run-")).unwrap_or(false)) {
                let dir_name = dir.file_name().unwrap().to_string_lossy().to_string();
                return Ok(loom_core::ids::RunId::from_raw(dir_name));
            }
        } else if name.starts_with("run-") {
            return Ok(loom_core::ids::RunId::from_raw(name.to_string()));
        }
    }
    Err(LoomError::Config(format!(
        "无法定位验收运行：{}（期望 run-<uuid> 目录或 report.json 路径）",
        p.display()
    )))
}

fn load_run(path: &Path) -> LoomResult<(loom_core::ids::RunId, loom_core::accept::AcceptReport)> {
    let run = resolve_run(path)?;
    let dir = crate::report::runs_dir(&path_for(path)).join(run.as_str());
    let json = dir.join(crate::report::REPORT_JSON);
    let text = std::fs::read_to_string(&json)
        .map_err(|e| LoomError::Internal(format!("读取 {} 失败：{e}", json.display())))?;
    let signed: crate::report::SignedReport = serde_json::from_str(&text)
        .map_err(|e| LoomError::Internal(format!("报告 {} 不是合法 JSON：{e}", json.display())))?;
    Ok((run, signed.report))
}

/// The `--repo` root for a report path: walk up to the nearest `.loom` marker.
fn path_for(report_path: &Path) -> PathBuf {
    let mut cur = report_path.to_path_buf();
    loop {
        if cur.join(".loom").exists() {
            return cur;
        }
        match cur.parent() {
            Some(p) => cur = p.to_path_buf(),
            None => return report_path.to_path_buf(),
        }
    }
}

/// One line per case: `case=<id> status=<pass|fail|error|skipped|unstable>
/// exit=<code or -> duration_ms=<n>`.
pub fn run_summary(path: &Path) -> LoomResult<String> {
    let (_run, rep) = load_run(path)?;
    let mut out = String::new();
    out.push_str(&format!(
        "run={} cases={} pass={} fail={}\n",
        _run,
        rep.results.len(),
        rep.results.iter().filter(|r| r.status == loom_core::accept::CaseStatus::Pass).count(),
        rep.results.iter().filter(|r| !matches!(r.status, loom_core::accept::CaseStatus::Pass | loom_core::accept::CaseStatus::Skipped)).count()
    ));
    for r in &rep.results {
        out.push_str(&format!(
            "case={} status={} exit={} duration_ms={}\n",
            r.case_id,
            r.status.as_str(),
            r.exit_code.map(|c| c.to_string()).unwrap_or_else(|| "-".into()),
            r.duration_ms
        ));
    }
    Ok(out)
}

/// Per-requirement coverage: one line per backed requirement
/// (`covered=<FR-xx>`), plus a coverage line `coverage=NN/69 pct=XX.X`.
pub fn coverage_lines(path: &Path) -> LoomResult<String> {
    let (_run, rep) = load_run(path)?;
    let cov = rep.coverage(&loom_core::accept::all_requirement_ids());
    let mut out = String::new();
    for req in &cov.uncovered {
        out.push_str(&format!("uncovered={req}\n"));
    }
    let all = loom_core::accept::all_requirement_ids();
    let mut backed: Vec<&String> = all
        .iter()
        .filter(|id| !cov.uncovered.iter().any(|u| u.as_str() == id.as_str()))
        .collect();
    backed.sort();
    for req in &backed {
        out.push_str(&format!("covered={req}\n"));
    }
    out.push_str(&format!(
        "coverage={}/{} pct={:.1}\n",
        cov.covered,
        cov.total,
        cov.ratio * 100.0
    ));
    Ok(out)
}

/// The release gate as a single token: `blocked=true|false` plus reason.
pub fn gate_line(path: &Path, threshold: f64) -> LoomResult<String> {
    let (_run, rep) = load_run(path)?;
    let gate = crate::coverage::gate(&rep, threshold);
    let line = if gate.blocked {
        "blocked=true"
    } else {
        "blocked=false"
    };
    Ok(format!("{line} reason={}", gate.reason.as_deref().unwrap_or("none")))
}

/// `run` / `verify` / `coverage` combined into one stable block, so a case can
/// check the whole evidence chain with a single assertion set.
pub fn run_report_block(path: &Path, threshold: f64) -> LoomResult<String> {
    let (_run, rep) = load_run(path)?;
    let mut out = run_summary(path)?;
    out.push('\n');
    out.push_str(&coverage_lines(path)?);
    out.push('\n');
    let gate = crate::coverage::gate(&rep, threshold);
    out.push_str(&format!(
        "gate threshold={:.2} blocked={} reason={}\n",
        gate.threshold,
        if gate.blocked { "true" } else { "false" },
        gate.reason.as_deref().unwrap_or("none")
    ));
    out.push_str(&format!("verified_at={}\n", loom_core::util::now_rfc3339()));
    Ok(out)
}

