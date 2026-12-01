//! Acceptance and testing layer (FR-54..FR-60).
//!
//! The suite is data, not code: [`case`] discovers declarative TOML files,
//! [`run`] executes each one in an isolated directory, [`report`] stores a
//! signed record, [`coverage`] turns it into a release gate, and
//! [`regression`] freezes failures so a fixed bug cannot come back unnoticed.
//!
//! The one rule that shapes everything here: a "pass" is only ever produced by
//! an execution this process actually performed and then signed.

pub mod case;
pub mod coverage;
pub mod regression;
pub mod report;
pub mod run;
pub mod sign;
pub mod tracked;
#[doc(hidden)]
pub mod tracked_exceptions;

pub use case::{
    assert_contains, assert_equals, assert_exit_code, assert_not_contains, assert_reject_contains,
    case, discover_cases, render_case_toml, run_step, write_step, CaseFile,
};
pub use coverage::{attempted_but_unbacked, gate, requirement_index, CoverageGate};
pub use regression::{self_check, freeze_failures, CleanRoom, SelfCheckConfig, SelfCheckResult};
pub use report::{
    latest_report, load_signed, render_text, report_body, verify_report, SignedReport,
    StoredReport, VerifyOutcome,
};
pub use run::{git_commit, CaseRunner, RunnerConfig, Strategy};
pub use sign::{key_id_of, KeyFile, ReportSigner, ReportVerifier, KEY_ENV};
pub mod summarize;
pub use tracked::{tracked, DEFERRED, TRACKED};
pub use summarize::{coverage_lines, gate_line, run_report_block, run_summary};

/// Register the deferred-requirement list with the core gate. Idempotent:
/// the registry is a `OnceLock`, so calling this more than once is safe
/// (the first call wins). Call from `main` / the CLI entry point.
pub fn init() {
    let ids: Vec<&'static str> = DEFERRED.iter().map(|(id, _)| *id).collect();
    loom_core::accept::set_deferred(&ids);
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The README's trade-off table is a *human* document; this test only
    /// checks the stable ids land somewhere in it (not the prose, which is
    /// free to reword). A deferred id missing from the README is a real
    /// drift: the reader can't see the gap.
    #[test]
    fn readme_mentions_every_deferred_id() {
        let readme = std::fs::read_to_string(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../README.md"),
        )
        .expect("README.md 存在");
        for (id, _) in DEFERRED {
            assert!(
                readme.contains(id),
                "延期项 {id} 未出现在 README（drift）：读者看不到这个缺口"
            );
        }
    }
}
