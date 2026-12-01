//! Patch engine (FR-29).
//!
//! Unified diff only. The important promise is negative: when a hunk does not
//! apply exactly, the patch is **rejected**. There is no fuzzy matching, no
//! "apply at the closest line" fallback. A patch that lands in the wrong place
//! is worse than a failed patch, because it silently changes code the user
//! never asked about.

use std::fmt;

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum PatchError {
    Parse(String),
    /// The hunk applies, but at a different line than declared. We report the
    /// drift and refuse rather than guessing which location is intended.
    Drift { path: String, declared: u32, found: u32 },
    /// Neither the declared position nor a nearby one matches.
    Conflict { path: String, line: u32, detail: String },
    Path(String),
}

impl fmt::Display for PatchError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            PatchError::Parse(m) => write!(f, "补丁格式错误: {m}"),
            PatchError::Drift { path, declared, found } => write!(
                f,
                "{path} 行号漂移：补丁声明第 {declared} 行，实际内容在第 {found} 行；已拒绝，请重新规划"
            ),
            PatchError::Conflict { path, line, detail } => {
                write!(f, "{path} 第 {line} 行冲突：{detail}；未做模糊匹配")
            }
            PatchError::Path(m) => write!(f, "补丁路径非法: {m}"),
        }
    }
}

impl std::error::Error for PatchError {}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum HunkLine {
    Context(String),
    Remove(String),
    Add(String),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Hunk {
    pub old_start: u32,
    pub old_len: u32,
    pub new_start: u32,
    pub new_len: u32,
    pub lines: Vec<HunkLine>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FilePatch {
    pub path: String,
    pub hunks: Vec<Hunk>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct PatchSet {
    pub files: Vec<FilePatch>,
}

impl PatchSet {
    pub fn is_empty(&self) -> bool {
        self.files.is_empty()
    }

    pub fn paths(&self) -> Vec<&str> {
        self.files.iter().map(|f| f.path.as_str()).collect()
    }
}

pub fn parse(patch: &str) -> Result<PatchSet, PatchError> {
    let mut files: Vec<FilePatch> = Vec::new();
    let mut current: Option<FilePatch> = None;
    let mut hunk: Option<Hunk> = None;
    let mut saw_minus = false;

    let flush_hunk = |current: &mut Option<FilePatch>, hunk: &mut Option<Hunk>| {
        if let (Some(f), Some(h)) = (current.as_mut(), hunk.take()) {
            f.hunks.push(h);
        }
    };

    for raw in patch.lines() {
        let line = raw;

        if line.starts_with("diff --git ") {
            flush_hunk(&mut current, &mut hunk);
            if let Some(f) = current.take() {
                files.push(f);
            }
            saw_minus = false;
            continue;
        }

        if line.starts_with("--- ") {
            flush_hunk(&mut current, &mut hunk);
            if let Some(f) = current.take() {
                files.push(f);
            }
            saw_minus = true;
            continue;
        }

        if line.starts_with("+++ ") {
            let raw_path = line[4..].trim();
            let path = strip_prefix_path(raw_path)?;
            if !saw_minus {
                return Err(PatchError::Parse("+++ 之前缺少 ---".into()));
            }
            current = Some(FilePatch { path, hunks: vec![] });
            saw_minus = false;
            continue;
        }

        if line.starts_with("@@") {
            flush_hunk(&mut current, &mut hunk);
            let h = parse_hunk_header(line)?;
            if current.is_none() {
                return Err(PatchError::Parse("hunk 出现在文件头之前".into()));
            }
            hunk = Some(h);
            continue;
        }

        if let Some(h) = hunk.as_mut() {
            if line.starts_with('+') {
                h.lines.push(HunkLine::Add(line[1..].to_string()));
            } else if line.starts_with('-') {
                h.lines.push(HunkLine::Remove(line[1..].to_string()));
            } else if line.starts_with(' ') || line.is_empty() {
                h.lines.push(HunkLine::Context(line.get(1..).unwrap_or("").to_string()));
            } else if line.starts_with('\\') {
                // "\ No newline at end of file" — handled implicitly.
            } else {
                return Err(PatchError::Parse(format!("无法识别的补丁行: {line}")));
            }
        } else if !line.trim().is_empty() && !line.starts_with("index ") {
            return Err(PatchError::Parse(format!("hunk 之外出现内容: {line}")));
        }
    }

    flush_hunk(&mut current, &mut hunk);
    if let Some(f) = current.take() {
        files.push(f);
    }

    if files.is_empty() {
        return Err(PatchError::Parse("补丁不包含任何文件".into()));
    }
    for f in &files {
        if f.hunks.is_empty() {
            return Err(PatchError::Parse(format!("{} 没有 hunk", f.path)));
        }
    }
    Ok(PatchSet { files })
}

fn strip_prefix_path(raw: &str) -> Result<String, PatchError> {
    let p = raw.split('\t').next().unwrap_or(raw).trim();
    let p = p.trim_matches('"');
    let p = p.strip_prefix("a/").or_else(|| p.strip_prefix("b/")).unwrap_or(p);
    if p.is_empty() || p == "/dev/null" {
        return Err(PatchError::Path(format!("无效路径 {raw}")));
    }
    if p.starts_with('/') || p.contains("..") {
        return Err(PatchError::Path(format!("拒绝越界路径 {p}")));
    }
    Ok(p.to_string())
}

fn parse_hunk_header(line: &str) -> Result<Hunk, PatchError> {
    // @@ -1,3 +1,4 @@ optional trailing context
    let rest = line
        .strip_prefix("@@")
        .ok_or_else(|| PatchError::Parse("缺少 @@".into()))?;
    let rest = rest.split("@@").next().unwrap_or("").trim();
    let mut parts = rest.split_whitespace();
    let old = parts.next().ok_or_else(|| PatchError::Parse("缺少旧范围".into()))?;
    let new = parts.next().ok_or_else(|| PatchError::Parse("缺少新范围".into()))?;
    let (old_start, old_len) = parse_range(old.trim_start_matches('-'))?;
    let (new_start, new_len) = parse_range(new.trim_start_matches('+'))?;
    Ok(Hunk { old_start, old_len, new_start, new_len, lines: vec![] })
}

fn parse_range(s: &str) -> Result<(u32, u32), PatchError> {
    let mut it = s.split(',');
    let start: u32 = it
        .next()
        .unwrap_or("")
        .parse()
        .map_err(|_| PatchError::Parse(format!("非法行号 {s}")))?;
    let len: u32 = match it.next() {
        Some(v) => v.parse().map_err(|_| PatchError::Parse(format!("非法行数 {s}")))?,
        None => 1,
    };
    Ok((start, len))
}

/// Apply one file's hunks to `original`. Returns the new content.
pub fn apply_to_content(path: &str, original: &str, file: &FilePatch) -> Result<String, PatchError> {
    let had_trailing_newline = original.ends_with('\n');
    let mut lines: Vec<String> = original.lines().map(|s| s.to_string()).collect();

    let mut offset: i64 = 0;

    for hunk in &file.hunks {
        let expected = hunk.old_start.saturating_sub(1) as i64 + offset;
        let (start, drift) = locate(&lines, hunk, expected)?;
        if let Some(found) = drift {
            return Err(PatchError::Drift {
                path: path.to_string(),
                declared: hunk.old_start,
                found: found + 1,
            });
        }

        let mut replacement: Vec<String> = Vec::new();
        let mut consumed = 0usize;
        for hl in &hunk.lines {
            match hl {
                HunkLine::Context(s) => {
                    if lines.get(start + consumed).map(|l| l == s) != Some(true) {
                        return Err(PatchError::Conflict {
                            path: path.to_string(),
                            line: (start + consumed + 1) as u32,
                            detail: format!("上下文不匹配，期望「{s}」"),
                        });
                    }
                    replacement.push(s.clone());
                    consumed += 1;
                }
                HunkLine::Remove(s) => {
                    if lines.get(start + consumed).map(|l| l == s) != Some(true) {
                        return Err(PatchError::Conflict {
                            path: path.to_string(),
                            line: (start + consumed + 1) as u32,
                            detail: format!("待删除行不匹配，期望「{s}」"),
                        });
                    }
                    consumed += 1;
                }
                HunkLine::Add(s) => replacement.push(s.clone()),
            }
        }

        lines.splice(start..start + consumed, replacement.clone());
        offset += replacement.len() as i64 - consumed as i64;
    }

    let mut out = lines.join("\n");
    if had_trailing_newline || !out.is_empty() {
        out.push('\n');
    }
    Ok(out)
}

/// Exact-only location. Returns `(index, Some(found_line))` when the hunk
/// matches somewhere else, which is a drift rejection rather than an apply.
fn locate(lines: &[String], hunk: &Hunk, expected: i64) -> Result<(usize, Option<u32>), PatchError> {
    if expected >= 0 && matches_at(lines, hunk, expected as usize) {
        return Ok((expected as usize, None));
    }
    // Detect (but do not accept) drift within a small window.
    for delta in 1..=5i64 {
        for cand in [expected - delta, expected + delta] {
            if cand >= 0 && matches_at(lines, hunk, cand as usize) {
                return Ok((expected as usize, Some(cand as u32)));
            }
        }
    }
    Err(PatchError::Conflict {
        path: String::new(),
        line: hunk.old_start,
        detail: "声明的上下文在文件中找不到".into(),
    })
}

fn matches_at(lines: &[String], hunk: &Hunk, start: usize) -> bool {
    let mut i = start;
    for hl in &hunk.lines {
        match hl {
            HunkLine::Context(s) | HunkLine::Remove(s) => {
                if lines.get(i).map(|l| l == s) != Some(true) {
                    return false;
                }
                i += 1;
            }
            HunkLine::Add(_) => {}
        }
    }
    true
}

/// Parse and apply in one step. The caller stages each resulting file.
pub fn apply_patch(original: &str, patch: &str) -> Result<(PatchSet, Vec<(String, String)>), PatchError> {
    let set = parse(patch)?;
    let mut out = Vec::new();
    for f in &set.files {
        if set.files.len() == 1 {
            let content = apply_to_content(&f.path, original, f)?;
            out.push((f.path.clone(), content));
        } else {
            return Err(PatchError::Parse(
                "多文件补丁需要逐个文件提供原文；请使用 apply_to_content".into(),
            ));
        }
    }
    Ok((set, out))
}

#[cfg(test)]
mod tests {
    use super::*;

    const ORIG: &str = "fn main() {\n    let a = 1;\n    let b = 2;\n    println!(\"{a}{b}\");\n}\n";

    #[test]
    fn applies_a_simple_hunk() {
        let p = "\
--- a/a.rs
+++ b/a.rs
@@ -2,2 +2,2 @@
     let a = 1;
-    let b = 2;
+    let b = 3;
";
        let set = parse(p).unwrap();
        let out = apply_to_content("a.rs", ORIG, &set.files[0]).unwrap();
        assert!(out.contains("let b = 3"));
        assert!(out.ends_with('\n'));
    }

    #[test]
    fn rejects_line_drift_instead_of_landing_elsewhere() {
        // The same context exists, but three lines lower than declared.
        let orig = "// one\n// two\n// three\n// four\nlet x = 1;\nlet y = 2;\n";
        let p = "\
--- a/a.rs
+++ b/a.rs
@@ -1,1 +1,1 @@
-let x = 1;
+let x = 9;
";
        let set = parse(p).unwrap();
        let err = apply_to_content("a.rs", orig, &set.files[0]).unwrap_err();
        assert!(matches!(err, PatchError::Drift { .. }), "{err}");
    }

    #[test]
    fn rejects_conflicting_context() {
        let p = "\
--- a/a.rs
+++ b/a.rs
@@ -1,2 +1,2 @@
 fn main() {
-    let z = 1;
+    let z = 2;
";
        let set = parse(p).unwrap();
        let err = apply_to_content("a.rs", ORIG, &set.files[0]).unwrap_err();
        assert!(matches!(err, PatchError::Conflict { .. }), "{err}");
    }

    #[test]
    fn multiple_hunks_keep_offsets() {
        let orig = "a\nb\nc\nd\ne\nf\n";
        let p = "\
--- a/x
+++ b/x
@@ -1,1 +1,2 @@
 a
+new
@@ -5,1 +6,1 @@
 e
";
        let set = parse(p).unwrap();
        let out = apply_to_content("x", orig, &set.files[0]).unwrap();
        assert_eq!(out, "a\nnew\nb\nc\nd\ne\nf\n");
    }

    #[test]
    fn rejects_path_escape() {
        let p = "--- a/../etc/passwd\n+++ b/../etc/passwd\n@@ -1 +1 @@\n-a\n+b\n";
        assert!(matches!(parse(p), Err(PatchError::Path(_))));
    }

    #[test]
    fn no_newline_marker_is_tolerated() {
        let p = "\
--- a/x
+++ b/x
@@ -1,1 +1,1 @@
-a
+b
\\ No newline at end of file
";
        let set = parse(p).unwrap();
        assert_eq!(apply_to_content("x", "a\n", &set.files[0]).unwrap(), "b\n");
    }
}
