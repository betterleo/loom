//! Case discovery and authoring (FR-54).
//!
//! A case is a file. Adding a file adds a case; no code changes. Discovery is
//! recursive so cases can be grouped in subdirectories, and duplicate ids are a
//! hard error — otherwise a passing duplicate could mask a failing one.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use loom_core::accept::{AcceptCase, AcceptStep, AssertKind, Assertion, StepKind};
use loom_core::{LoomError, LoomResult};

#[derive(Debug, Clone)]
pub struct CaseFile {
    pub path: PathBuf,
    /// Repository-relative path, used in reports.
    pub rel_path: String,
    pub case: AcceptCase,
}

impl CaseFile {
    pub fn load(path: &Path, root: &Path) -> LoomResult<Self> {
        let text = std::fs::read_to_string(path)
            .map_err(|e| LoomError::Config(format!("读取用例 {} 失败：{e}", path.display())))?;
        let case = AcceptCase::parse_toml(&text)
            .map_err(|e| LoomError::Config(format!("{}: {e}", path.display())))?;
        let rel_path = path
            .strip_prefix(root)
            .unwrap_or(path)
            .to_string_lossy()
            .replace('\\', "/");
        Ok(Self { path: path.to_path_buf(), rel_path, case })
    }
}

/// Walk `dir` for `*.toml` case files, sorted by case id for deterministic
/// reporting. `dir` is resolved against `root` when relative.
pub fn discover_cases(root: &Path, dir: &Path) -> LoomResult<Vec<CaseFile>> {
    // Resolve the cases path relative to `root` (the repo), but fall back to
    // the current working directory when `root` does not contain it. A nested
    // `accept self` runs with repo = the *outer* workdir, whose `accept/` tree
    // was seeded in place (not inside the nested repo); the nested process's
    // CWD is that outer workdir, so the directory is found there. Without this
    // fallback the nested self-acceptance could never discover its suite.
    let base = if dir.is_absolute() {
        dir.to_path_buf()
    } else {
        let repo_base = root.join(dir);
        if repo_base.exists() {
            repo_base
        } else if let Ok(cwd) = std::env::current_dir() {
            let cwd_base = cwd.join(dir);
            if cwd_base.exists() {
                cwd_base
            } else {
                repo_base
            }
        } else {
            repo_base
        }
    };
    if !base.exists() {
        return Err(LoomError::Config(format!(
            "用例目录或文件不存在：{}",
            base.display()
        )));
    }

    let mut files = Vec::new();
    collect_toml(&base, &mut files)?;
    files.sort();

    let mut by_id: BTreeMap<String, CaseFile> = BTreeMap::new();
    for path in files {
        let cf = CaseFile::load(&path, root)?;
        if let Some(prev) = by_id.get(cf.case.id.as_str()) {
            return Err(LoomError::Config(format!(
                "用例 id 重复：{} 同时出现在 {} 和 {}",
                cf.case.id, prev.rel_path, cf.rel_path
            )));
        }
        by_id.insert(cf.case.id.as_str().to_string(), cf);
    }
    Ok(by_id.into_values().collect())
}

fn collect_toml(dir: &Path, out: &mut Vec<PathBuf>) -> LoomResult<()> {
    // `--cases` accepts a single file as well as a directory.
    if dir.is_file() {
        if dir.extension().and_then(|e| e.to_str()) == Some("toml") {
            out.push(dir.to_path_buf());
        }
        return Ok(());
    }
    let mut entries: Vec<PathBuf> = std::fs::read_dir(dir)?
        .flatten()
        .map(|e| e.path())
        .collect();
    entries.sort();
    for p in entries {
        let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
        // Dot-prefixed and comment-prefixed files are inactive (deactivated
        // cases, frozen regressions copied into the suite by hand).
        if name.starts_with('.') || name.starts_with('#')
            || name == "target"
            || name == "node_modules"
        {
            continue;
        }
        if p.is_dir() {
            collect_toml(&p, out)?;
        } else if p.extension().and_then(|e| e.to_str()) == Some("toml") {
            out.push(p);
        }
    }
    Ok(())
}

/// Serialize a case back to the declarative format. Used when a failing case is
/// frozen as a regression (FR-59) and by `loom accept new`.
pub fn render_case_toml(case: &AcceptCase) -> String {
    let mut out = String::new();
    out.push_str(&format!("id = {}\n", toml_string(case.id.as_str())));
    if !case.name.is_empty() {
        out.push_str(&format!("name = {}\n", toml_string(&case.name)));
    }
    out.push_str(&format!("requirement_ids = {}\n", toml_array(&case.requirement_ids)));
    if !case.tags.is_empty() {
        out.push_str(&format!("tags = {}\n", toml_array(&case.tags)));
    }
    if case.unstable {
        out.push_str("unstable = true\n");
    }
    for step in &case.steps {
        out.push_str("\n[[steps]]\n");
        out.push_str(&format!("kind = {}\n", toml_string(step_kind(step.kind))));
        if let Some(c) = &step.command {
            out.push_str(&format!("command = {}\n", toml_string(c)));
        }
        if let Some(p) = &step.path {
            out.push_str(&format!("path = {}\n", toml_string(p)));
        }
        if let Some(c) = &step.content {
            out.push_str(&format!("content = {}\n", toml_string(c)));
        }
        if let Some(t) = step.timeout_s {
            out.push_str(&format!("timeout_s = {t}\n"));
        }
    }
    for a in &case.asserts {
        out.push_str("\n[[asserts]]\n");
        out.push_str(&format!("kind = {}\n", toml_string(assert_kind(a.kind))));
        if let Some(t) = &a.target {
            out.push_str(&format!("target = {}\n", toml_string(t)));
        }
        out.push_str(&format!("value = {}\n", toml_value(&a.value)));
    }
    out
}

/// The copy used when freezing a regression: same steps and assertions, a
/// stable derived id, and provenance tags.
pub fn regression_variant(case: &AcceptCase, run_id: &str) -> AcceptCase {
    let mut c = case.clone();
    c.id = loom_core::ids::CaseId::from(format!(
        "reg-{}",
        case.id.as_str().trim_start_matches("case-")
    ));
    c.name = format!(
        "回归：{}",
        if case.name.is_empty() { case.id.as_str() } else { case.name.as_str() }
    );
    if !c.tags.iter().any(|t| t == "regression") {
        c.tags.push("regression".into());
    }
    c.tags.push(format!("from-run:{run_id}"));
    c
}

fn step_kind(k: StepKind) -> &'static str {
    match k {
        StepKind::Run => "run",
        StepKind::Write => "write",
        StepKind::Expect => "expect",
    }
}

fn assert_kind(k: AssertKind) -> &'static str {
    match k {
        AssertKind::ExitCode => "exit_code",
        AssertKind::Contains => "contains",
        AssertKind::NotContains => "not_contains",
        AssertKind::FileExists => "file_exists",
        AssertKind::FileAbsent => "file_absent",
        AssertKind::Equals => "equals",
        AssertKind::AnyContains => "any_contains",
        AssertKind::RejectContains => "reject_contains",
    }
}

fn toml_string(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c.is_control() => out.push_str(&format!("\\u{:04X}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

fn toml_array(items: &[String]) -> String {
    let parts: Vec<String> = items.iter().map(|s| toml_string(s)).collect();
    if parts.len() > 3 {
        format!("[{}]", parts.join(",\n    "))
    } else {
        format!("[{}]", parts.join(", "))
    }
}

fn toml_value(v: &serde_json::Value) -> String {
    match v {
        serde_json::Value::String(s) => toml_string(s),
        // JSON arrays of strings are not valid TOML the way serde prints them,
        // so render one per line.
        serde_json::Value::Array(items) => {
            let parts: Vec<String> = items
                .iter()
                .map(|i| match i.as_str() {
                    Some(s) => toml_string(s),
                    None => i.to_string(),
                })
                .collect();
            format!("[{}]", parts.join(",\n    "))
        }
        other => other.to_string(),
    }
}

/// `AcceptStep` constructors used by tests and `loom accept new`.
pub fn run_step(command: &str) -> AcceptStep {
    AcceptStep {
        kind: StepKind::Run,
        command: Some(command.to_string()),
        path: None,
        content: None,
        timeout_s: None,
    }
}

pub fn write_step(path: &str, content: &str) -> AcceptStep {
    AcceptStep {
        kind: StepKind::Write,
        command: None,
        path: Some(path.to_string()),
        content: Some(content.to_string()),
        timeout_s: None,
    }
}

pub fn assert_contains(target: Option<&str>, value: &str) -> Assertion {
    Assertion {
        kind: AssertKind::Contains,
        target: target.map(|s| s.to_string()),
        value: serde_json::Value::String(value.to_string()),
    }
}

pub fn assert_not_contains(target: Option<&str>, value: &str) -> Assertion {
    Assertion {
        kind: AssertKind::NotContains,
        target: target.map(|s| s.to_string()),
        value: serde_json::Value::String(value.to_string()),
    }
}

pub fn assert_equals(target: Option<&str>, value: &str) -> Assertion {
    Assertion {
        kind: AssertKind::Equals,
        target: target.map(|s| s.to_string()),
        value: serde_json::Value::String(value.to_string()),
    }
}

pub fn assert_exit_code(value: i64) -> Assertion {
    Assertion {
        kind: AssertKind::ExitCode,
        target: None,
        value: serde_json::json!(value),
    }
}

/// Passes when the haystack contains NONE of the listed needles (`value` is a
/// JSON array of strings) — the complement of `AnyContains`, for assertions
/// that must hold under both direct and nested invocation (e.g. coverage
/// percentages that legitimately change between the two).
pub fn assert_reject_contains(target: Option<&str>, values: &[&str]) -> Assertion {
    let arr = values
        .iter()
        .map(|s| serde_json::Value::String(s.to_string()))
        .collect::<Vec<_>>();
    Assertion {
        kind: AssertKind::RejectContains,
        target: target.map(|s| s.to_string()),
        value: serde_json::Value::Array(arr),
    }
}

/// `AcceptCase` constructor used by tests.
pub fn case(
    id: &str,
    name: &str,
    requirement_ids: &[&str],
    tags: &[&str],
    steps: Vec<AcceptStep>,
    asserts: Vec<Assertion>,
) -> AcceptCase {
    AcceptCase {
        id: loom_core::ids::CaseId::from(id.to_string()),
        name: name.to_string(),
        requirement_ids: requirement_ids.iter().map(|s| s.to_string()).collect(),
        tags: tags.iter().map(|s| s.to_string()).collect(),
        unstable: false,
        steps,
        asserts,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use loom_core::accept::{AcceptCase, AssertKind, Assertion};

    const CASE: &str = r#"
id = "case-demo"
name = "示例"
requirement_ids = ["FR-54"]
tags = ["smoke"]

[[steps]]
kind = "run"
command = "echo hi"

[[asserts]]
kind = "contains"
value = "hi"
"#;

    fn write_case(dir: &Path, name: &str, text: &str) {
        std::fs::write(dir.join(name), text).unwrap();
    }

    #[test]
    fn discovers_cases_recursively_and_sorts_by_id() {
        let d = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(d.path().join("accept/sub")).unwrap();
        write_case(&d.path().join("accept/sub"), "b.toml", &CASE.replace("case-demo", "case-b"));
        write_case(&d.path().join("accept"), "a.toml", &CASE.replace("case-demo", "case-a"));
        std::fs::write(d.path().join("accept/README.md"), "not a case").unwrap();

        let cases = discover_cases(d.path(), Path::new("accept")).unwrap();
        let ids: Vec<&str> = cases.iter().map(|c| c.case.id.as_str()).collect();
        assert_eq!(ids, vec!["case-a", "case-b"]);
        assert!(cases[0].rel_path.ends_with("accept/a.toml"));
    }

    #[test]
    fn duplicate_ids_are_refused() {
        let d = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(d.path().join("accept")).unwrap();
        write_case(&d.path().join("accept"), "one.toml", CASE);
        write_case(&d.path().join("accept"), "two.toml", CASE);
        let err = discover_cases(d.path(), Path::new("accept")).unwrap_err();
        assert!(err.to_string().contains("重复"));
    }

    #[test]
    fn roundtrip_renders_arrays_across_lines() {
        let mut c = AcceptCase::parse_toml(CASE).unwrap();
        c.requirement_ids = (1..8).map(|i| format!("FR-{i:02}")).collect();
        let text = render_case_toml(&c);
        assert!(text.contains("FR-01") && text.contains("FR-07"));
        // The multi-line form must reparse byte-equivalently.
        let back = AcceptCase::parse_toml(&text).unwrap();
        assert_eq!(back, c);
    }

    #[test]
    fn any_contains_assert_roundtrips() {
        let mut c = AcceptCase::parse_toml(CASE).unwrap();
        c.asserts.push(Assertion {
            kind: AssertKind::AnyContains,
            target: None,
            value: serde_json::json!(["稳定性", "嵌套用例"]),
        });
        let back = AcceptCase::parse_toml(&render_case_toml(&c)).unwrap();
        assert_eq!(back, c);
    }

    #[test]
    fn roundtrip_render_parses_back() {
        let c = AcceptCase::parse_toml(CASE).unwrap();
        let text = render_case_toml(&c);
        let back = AcceptCase::parse_toml(&text).unwrap();
        assert_eq!(back, c);
    }

    #[test]
    fn renderer_escapes_strings() {
        let mut c = AcceptCase::parse_toml(CASE).unwrap();
        c.steps[0].command = Some("printf 'a\"b\\nc'".into());
        let back = AcceptCase::parse_toml(&render_case_toml(&c)).unwrap();
        assert_eq!(back.steps[0].command, c.steps[0].command);
    }

    #[test]
    fn regression_variant_keeps_steps_and_marks_origin() {
        let c = AcceptCase::parse_toml(CASE).unwrap();
        let r = regression_variant(&c, "run-9");
        assert_eq!(r.id.as_str(), "reg-demo");
        assert_eq!(r.steps, c.steps);
        assert_eq!(r.asserts, c.asserts);
        assert!(r.tags.iter().any(|t| t == "regression"));
        assert!(r.tags.iter().any(|t| t == "from-run:run-9"));
    }

    #[test]
    fn case_helper_and_render_roundtrip() {
        let c = case(
            "case-h",
            "辅助构造器",
            &["FR-09", "FR-11"],
            &["shell"],
            vec![run_step("\"$LOOM_REPO/target/debug/loom\" --version 2>&1")],
            vec![
                assert_equals(None, "loom 0.1.0"),
                assert_exit_code(0),
            ],
        );
        let text = render_case_toml(&c);
        let back = AcceptCase::parse_toml(&text).unwrap();
        assert_eq!(back, c);
    }

    #[test]
    fn reject_contains_roundtrips_array() {
        let mut c = AcceptCase::parse_toml(CASE).unwrap();
        c.asserts.push(assert_reject_contains(None, &["不同输出", "另一次"]));
        let back = AcceptCase::parse_toml(&render_case_toml(&c)).unwrap();
        assert_eq!(back, c);
    }

    #[test]
    fn helpers_build_expected_kinds() {
        assert!(matches!(
            assert_not_contains(None, "x").kind,
            AssertKind::NotContains
        ));
        assert!(matches!(
            assert_reject_contains(Some("stdout"), &["a"]).kind,
            AssertKind::RejectContains
        ));
        assert!(matches!(
            assert_exit_code(2).kind,
            AssertKind::ExitCode
        ));
        assert!(matches!(
            assert_equals(None, "loom 0.1.0").kind,
            AssertKind::Equals
        ));
    }

    #[test]
    fn run_step_helper_builds_a_run_step() {
        let s = run_step("true");
        assert!(matches!(s.kind, StepKind::Run));
        assert_eq!(s.command.as_deref(), Some("true"));
        assert!(s.path.is_none());
    }

    #[test]
    fn missing_directory_is_an_explicit_error() {
        let d = tempfile::tempdir().unwrap();
        let err = discover_cases(d.path(), Path::new("accept")).unwrap_err();
        // "目录" or "文件": --cases accepts either; the message must name the path.
        assert!(err.to_string().contains("不存在"));
    }
}
