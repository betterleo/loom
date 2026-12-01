//! Rule files (FR-18).
//!
//! Compatible with `AGENTS.md`, plus per-directory scoping and an optional
//! `globs:` front matter. The rule that decides conflicts is stated once:
//! **the more specific scope wins**. The startup listing prints which files are
//! in effect, and a conflict is never silent.

use std::path::{Path, PathBuf};

use globset::Glob;
use loom_core::util::{truncate_tokens, TokenEstimator};
use loom_core::LoomResult;
use serde::{Deserialize, Serialize};

const RULE_FILENAMES: &[&str] = &["AGENTS.md", "CLAUDE.md", ".cursorrules", "LOOM.md"];

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RuleSource {
    /// Path relative to the repo root, forward slashes.
    pub path: String,
    /// Directory the rule lives in ("" for root).
    pub scope_dir: String,
    /// Empty means "everything under scope_dir".
    pub globs: Vec<String>,
    pub content: String,
    pub specificity: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RuleConflict {
    pub key: String,
    pub winner: String,
    pub loser: String,
    pub winner_value: String,
    pub loser_value: String,
}

impl RuleConflict {
    pub fn describe(&self) -> String {
        format!(
            "{}：{} 生效（{}），{} 被覆盖（{}）",
            self.key, self.winner, self.winner_value, self.loser, self.loser_value
        )
    }
}

#[derive(Debug, Clone, Default)]
pub struct RuleSet {
    pub sources: Vec<RuleSource>,
    pub conflicts: Vec<RuleConflict>,
}

impl RuleSet {
    pub fn is_empty(&self) -> bool {
        self.sources.is_empty()
    }

    /// Walk the repository for rule files, respecting .gitignore. `.loom/rules/`
    /// is included explicitly because it is our own scoped location.
    pub fn discover(root: &Path) -> LoomResult<Self> {
        let mut sources = Vec::new();

        for entry in ignore::WalkBuilder::new(root)
            .hidden(false)
            .git_ignore(true)
            .git_global(false)
            .git_exclude(true)
            .filter_entry(|e| {
                let name = e.file_name().to_string_lossy();
                name != ".git" && name != "node_modules" && name != "target"
            })
            .build()
            .flatten()
        {
            if !entry.file_type().map(|t| t.is_file()).unwrap_or(false) {
                continue;
            }
            let path = entry.path();
            let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
            let in_loom_rules = path
                .components()
                .any(|c| c.as_os_str() == ".loom")
                && path.to_string_lossy().contains("/rules/");
            if !RULE_FILENAMES.contains(&name) && !(in_loom_rules && name.ends_with(".md")) {
                continue;
            }
            let Ok(text) = std::fs::read_to_string(path) else {
                continue;
            };
            let rel = path
                .strip_prefix(root)
                .map(|p| p.to_string_lossy().replace('\\', "/"))
                .unwrap_or_else(|_| path.to_string_lossy().to_string());
            let scope_dir = PathBuf::from(&rel)
                .parent()
                .map(|p| p.to_string_lossy().replace('\\', "/"))
                .unwrap_or_default();
            let (globs, body) = parse_frontmatter(&text);
            let specificity = specificity(&scope_dir, &globs);
            sources.push(RuleSource {
                path: rel,
                scope_dir,
                globs,
                content: body.trim().to_string(),
                specificity,
            });
        }

        // Least specific first: later entries override earlier ones.
        sources.sort_by(|a, b| a.specificity.cmp(&b.specificity).then(a.path.cmp(&b.path)));
        let mut set = RuleSet { sources, conflicts: vec![] };
        set.conflicts = detect_conflicts(&set.sources);
        Ok(set)
    }

    /// Files that apply to `active_path` (repo-relative), least specific first.
    pub fn effective(&self, active_path: &str) -> Vec<&RuleSource> {
        self.sources.iter().filter(|s| s.applies_to(active_path)).collect()
    }

    pub fn effective_paths(&self, active_path: &str) -> Vec<String> {
        self.effective(active_path).iter().map(|s| s.path.clone()).collect()
    }

    /// Rendered rules text plus the startup listing and any conflicts that were
    /// resolved for this path.
    pub fn render(
        &self,
        active_path: &str,
        max_tokens: u64,
        est: &TokenEstimator,
    ) -> (String, Vec<String>, Vec<RuleConflict>) {
        let effective = self.effective(active_path);
        let listing: Vec<String> = effective.iter().map(|s| s.path.clone()).collect();
        let conflicts: Vec<RuleConflict> = self
            .conflicts
            .iter()
            .filter(|c| listing.contains(&c.winner) && listing.contains(&c.loser))
            .cloned()
            .collect();

        if effective.is_empty() {
            return (String::new(), listing, conflicts);
        }

        let mut body = String::new();
        if !conflicts.is_empty() {
            body.push_str("# 规则冲突提示（已按更具体作用域生效）\n");
            for c in &conflicts {
                body.push_str(&format!("- {}\n", c.describe()));
            }
            body.push('\n');
        }
        for s in &effective {
            body.push_str(&format!("## 规则来源：{}\n{}\n\n", s.path, s.content));
        }
        let (mut body, truncated) = truncate_tokens(&body, max_tokens, est);
        if truncated {
            body.push_str("\n[规则超出预算，已截断；完整内容见源文件]");
        }
        (body, listing, conflicts)
    }
}

impl RuleSource {
    pub fn applies_to(&self, active_path: &str) -> bool {
        let active = active_path.trim_start_matches("./");
        if !self.globs.is_empty() {
            return self.globs.iter().any(|g| {
                Glob::new(g)
                    .map(|c| c.compile_matcher().is_match(active))
                    .unwrap_or(false)
            });
        }
        if self.scope_dir.is_empty() {
            return true;
        }
        active == self.scope_dir || active.starts_with(&format!("{}/", self.scope_dir))
    }
}

fn specificity(scope_dir: &str, globs: &[String]) -> u32 {
    let depth = if scope_dir.is_empty() {
        0
    } else {
        scope_dir.split('/').count() as u32
    };
    let glob_score = globs
        .iter()
        .map(|g| {
            // Literal prefix before the first wildcard is the strongest signal.
            let prefix = g.split(['*', '?', '[']).next().unwrap_or("").len();
            prefix as u32 + g.matches('/').count() as u32 * 2
        })
        .max()
        .unwrap_or(0);
    depth * 10 + glob_score
}

fn detect_conflicts(sources: &[RuleSource]) -> Vec<RuleConflict> {
    // key -> (specificity, path, value)
    let mut seen: std::collections::HashMap<String, (u32, String, String)> = std::collections::HashMap::new();
    let mut conflicts = Vec::new();
    for s in sources {
        for (key, value) in key_values(&s.content) {
            match seen.get(&key) {
                Some((spec, path, old)) if old != &value && *spec < s.specificity => {
                    conflicts.push(RuleConflict {
                        key: key.clone(),
                        winner: s.path.clone(),
                        loser: path.clone(),
                        winner_value: value.clone(),
                        loser_value: old.clone(),
                    });
                    seen.insert(key, (s.specificity, s.path.clone(), value));
                }
                Some((_, _, _)) => {}
                None => {
                    seen.insert(key, (s.specificity, s.path.clone(), value));
                }
            }
        }
    }
    conflicts
}

/// `key: value` lines, where key is a short ASCII identifier. Markdown bullets
/// and prose are ignored, which is what keeps false conflicts near zero.
fn key_values(content: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for line in content.lines() {
        let line = line.trim();
        let Some((k, v)) = line.split_once(':') else { continue };
        let k = k.trim();
        if k.is_empty() || k.len() > 40 || k.contains(' ') {
            continue;
        }
        if !k.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-' || c == '.') {
            continue;
        }
        let v = v.trim();
        if v.is_empty() {
            continue;
        }
        out.push((k.to_string(), v.to_string()));
    }
    out
}

/// Front matter:
/// ```text
/// ---
/// globs: ["src/**/*.rs", "tests/**"]
/// ---
/// ```
/// A YAML parser dependency is not worth it for one key; this handles both the
/// inline and list forms and leaves everything else untouched.
fn parse_frontmatter(text: &str) -> (Vec<String>, String) {
    let trimmed = text.trim_start();
    if !trimmed.starts_with("---") {
        return (vec![], text.to_string());
    }
    let after_first = &trimmed[3..];
    let after_first = after_first.strip_prefix('\n').unwrap_or(after_first);
    let Some(end) = after_first.find("\n---") else {
        return (vec![], text.to_string());
    };
    let header = &after_first[..end];
    let body = &after_first[end + 4..];
    let body = body.strip_prefix('\n').unwrap_or(body);

    let mut globs = Vec::new();
    let mut in_list = false;
    for line in header.lines() {
        let l = line.trim();
        if let Some(rest) = l.strip_prefix("globs:").or_else(|| l.strip_prefix("paths:")) {
            in_list = true;
            let rest = rest.trim();
            if rest.starts_with('[') {
                for item in rest.trim_matches(['[', ']']).split(',') {
                    let g = item.trim().trim_matches(['"', '\'']).trim();
                    if !g.is_empty() {
                        globs.push(g.to_string());
                    }
                }
                in_list = false;
            }
            continue;
        }
        if in_list {
            if let Some(item) = l.strip_prefix("- ") {
                let g = item.trim().trim_matches(['"', '\'']);
                if !g.is_empty() {
                    globs.push(g.to_string());
                }
            } else if !l.is_empty() {
                in_list = false;
            }
        }
    }
    (globs, body.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(dir: &Path, rel: &str, body: &str) {
        let p = dir.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, body).unwrap();
    }

    fn fixture() -> PathBuf {
        let dir = std::env::temp_dir().join(format!("loom-rules-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        write(&dir, "AGENTS.md", "indent: 4\n必须运行 cargo fmt。\n");
        write(&dir, "src/AGENTS.md", "indent: 2\nsrc 下必须运行 cargo test。\n");
        write(&dir, "docs/AGENTS.md", "---\nglobs: [\"docs/**/*.md\"]\n---\n文档只用中文。\n");
        dir
    }

    #[test]
    fn root_and_subdir_rules_are_found() {
        let dir = fixture();
        let rs = RuleSet::discover(&dir).unwrap();
        let paths: Vec<&str> = rs.sources.iter().map(|s| s.path.as_str()).collect();
        assert!(paths.contains(&"AGENTS.md"));
        assert!(paths.contains(&"src/AGENTS.md"));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn more_specific_rule_wins_and_is_reported() {
        let dir = fixture();
        let rs = RuleSet::discover(&dir).unwrap();
        let (text, listing, conflicts) = rs.render("src/lib.rs", 2000, &TokenEstimator::default());
        assert!(listing.contains(&"src/AGENTS.md".to_string()));
        assert_eq!(conflicts.len(), 1);
        assert_eq!(conflicts[0].key, "indent");
        assert_eq!(conflicts[0].winner, "src/AGENTS.md");
        assert!(text.contains("规则冲突提示"));
        assert!(text.contains("cargo test"));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn glob_scoped_rule_only_applies_to_matching_paths() {
        let dir = fixture();
        let rs = RuleSet::discover(&dir).unwrap();
        let docs = rs.effective_paths("docs/guide/intro.md");
        assert!(docs.contains(&"docs/AGENTS.md".to_string()));
        let src = rs.effective_paths("src/lib.rs");
        assert!(!src.contains(&"docs/AGENTS.md".to_string()));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn root_rule_applies_everywhere() {
        let dir = fixture();
        let rs = RuleSet::discover(&dir).unwrap();
        assert!(rs.effective_paths("deep/nested/file.rs").contains(&"AGENTS.md".to_string()));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn frontmatter_list_form_is_parsed() {
        let (globs, body) = parse_frontmatter("---\nglobs:\n  - \"src/**\"\n  - tests/**\n---\nbody here");
        assert_eq!(globs, vec!["src/**".to_string(), "tests/**".to_string()]);
        assert_eq!(body.trim(), "body here");
    }

    #[test]
    fn no_rules_is_an_empty_set() {
        let dir = std::env::temp_dir().join(format!("loom-rules-empty-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let rs = RuleSet::discover(&dir).unwrap();
        assert!(rs.is_empty());
        let (text, listing, _) = rs.render("a.rs", 100, &TokenEstimator::default());
        assert!(text.is_empty() && listing.is_empty());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn rules_are_truncated_with_a_notice() {
        let dir = fixture();
        let rs = RuleSet::discover(&dir).unwrap();
        let (text, _, _) = rs.render("src/lib.rs", 8, &TokenEstimator::default());
        assert!(text.contains("已截断"));
        std::fs::remove_dir_all(&dir).ok();
    }
}
