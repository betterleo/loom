//! FR-70: skill on-demand injection.
//!
//! A skill is a markdown file in `.loom/skills/` with a frontmatter header
//! (id, description, triggers). When a task matches a skill's triggers, the
//! skill body is injected into the context's `rules` segment so the model
//! sees the specialized instructions without the user hand-writing them.

use std::path::{Path, PathBuf};

use loom_core::util::TokenEstimator;
use loom_core::LoomResult;

/// Parsed skill: frontmatter metadata + body text.
#[derive(Debug, Clone)]
pub struct Skill {
    pub id: String,
    pub description: String,
    pub triggers: Vec<String>,
    /// The instruction body (markdown, injected as-is into context).
    pub body: String,
    pub source: PathBuf,
}

impl Skill {
    /// Parse a single skill file. Format:
    /// ```markdown
    /// ---
    /// id: rust-ownership
    /// description: Rust ownership and borrowing rules
    /// triggers: rust, ownership, borrow, lifetime
    /// ---
    ///
    /// When editing Rust code, always check...
    /// ```
    pub fn parse(path: &Path) -> LoomResult<Self> {
        let text = std::fs::read_to_string(path)
            .map_err(|e| loom_core::LoomError::Config(format!("{}: {e}", path.display())))?;
        Self::parse_text(&text, path.to_path_buf())
    }

    fn parse_text(text: &str, source: PathBuf) -> LoomResult<Self> {
        let trimmed = text.trim();
        if !trimmed.starts_with("---") {
            return Err(loom_core::LoomError::Config(
                format!("{}: 技能文件必须以 --- 开头", source.display()),
            ));
        }
        // Find the closing ---.
        let rest = &trimmed[3..];
        let end = rest
            .find("\n---")
            .ok_or_else(|| {
                loom_core::LoomError::Config(format!(
                    "{}: 找不到 frontmatter 结束标记 ---",
                    source.display()
                ))
            })?;
        let fm_text = &rest[..end];
        let body = rest[end + 4..].trim().to_string();

        // Parse simple key: value frontmatter.
        let mut id = String::new();
        let mut description = String::new();
        let mut triggers = Vec::new();
        for line in fm_text.lines() {
            let line = line.trim();
            if let Some(v) = line.strip_prefix("id:") {
                id = v.trim().to_string();
            } else if let Some(v) = line.strip_prefix("description:") {
                description = v.trim().to_string();
            } else if let Some(v) = line.strip_prefix("triggers:") {
                triggers = v
                    .split(',')
                    .map(|s| s.trim().to_lowercase())
                    .filter(|s| !s.is_empty())
                    .collect();
            }
        }
        if id.is_empty() {
            // Fall back to the file stem.
            id = source
                .file_stem()
                .map(|s| s.to_string_lossy().to_string())
                .unwrap_or_else(|| "unnamed".into());
        }
        Ok(Self { id, description, triggers, body, source })
    }

    /// Match against a task description. A skill matches when any trigger
    /// is a substring of the task (case-insensitive).
    pub fn matches(&self, task: &str) -> bool {
        if self.triggers.is_empty() {
            return false;
        }
        let task_lower = task.to_lowercase();
        self.triggers
            .iter()
            .any(|t| task_lower.contains(&t.to_lowercase()))
    }
}

/// Load all skills from a directory. Non-.md files and unparseable files
/// are silently skipped (with a tracing warn).
pub fn load_skills(dir: &Path) -> Vec<Skill> {
    let mut out = Vec::new();
    let entries = match std::fs::read_dir(dir) {
        Ok(e) => e,
        Err(_) => return out, // dir doesn't exist: no skills
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("md") {
            continue;
        }
        match Skill::parse(&path) {
            Ok(s) => out.push(s),
            Err(e) => {
                tracing::warn!(path = %path.display(), error = %e, "技能文件解析失败，跳过");
            }
        }
    }
    // Deterministic order by id.
    out.sort_by(|a, b| a.id.cmp(&b.id));
    out
}

/// Match skills against a task and produce injection text.
/// Returns `(injected_text, matched_ids)`. When no skill matches, returns
/// `(String::new(), Vec::new())`.
///
/// The injection is capped at `budget` tokens to protect the rules segment.
pub fn inject(
    skills: &[Skill],
    task: &str,
    budget: u64,
    est: &TokenEstimator,
) -> (String, Vec<String>) {
    let matched: Vec<&Skill> = skills.iter().filter(|s| s.matches(task)).collect();
    if matched.is_empty() {
        return (String::new(), Vec::new());
    }
    let mut text = String::new();
    let mut ids = Vec::new();
    for s in &matched {
        ids.push(s.id.clone());
        if est.estimate(&text) + est.estimate(&s.body) > budget {
            break; // budget exhausted
        }
        if !text.is_empty() {
            text.push_str("\n\n");
        }
        text.push_str(&s.body);
    }
    (text, ids)
}

#[cfg(test)]
mod tests {
    use super::*;

fn test_dir(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("loom-skill-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}


    fn write_skill(dir: &Path, name: &str, content: &str) {
        std::fs::write(dir.join(name), content).unwrap();
    }

    #[test]
    fn parse_frontmatter_and_body() {
        let d = std::env::temp_dir().join(format!("loom-skill-test-{}-{}", std::process::id(), std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()));
        std::fs::create_dir_all(&d).unwrap();
        write_skill(
            &d,
            "rust-ownership.md",
            "---\nid: rust-ownership\ndescription: Rust ownership rules\ntriggers: rust, ownership, borrow\n---\n\nCheck ownership before moving.",
        );
        let skills = load_skills(&d);
        assert_eq!(skills.len(), 1);
        assert_eq!(skills[0].id, "rust-ownership");
        assert_eq!(skills[0].description, "Rust ownership rules");
        assert_eq!(skills[0].triggers, vec!["rust", "ownership", "borrow"]);
        assert!(skills[0].body.contains("Check ownership"));
    }

    #[test]
    fn missing_frontmatter_fails() {
        let d = std::env::temp_dir().join(format!("loom-skill-test-{}-{}", std::process::id(), std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()));
        std::fs::create_dir_all(&d).unwrap();
        write_skill(&d, "no-fm.md", "just text, no frontmatter");
        // load_skills skips unparseable files
        assert!(load_skills(&d).is_empty());
    }

    #[test]
    fn match_is_substring_and_case_insensitive() {
        let s = Skill {
            id: "rust".into(),
            description: "d".into(),
            triggers: vec!["rust".into(), "ownership".into()],
            body: "b".into(),
            source: PathBuf::from("x.md"),
        };
        assert!(s.matches("Fix the Rust ownership bug")); // "rust" in task
        assert!(s.matches("need help with ownership")); // "ownership" in task
        assert!(!s.matches("fix the python script"));
    }

    #[test]
    fn inject_matches_and_caps_budget() {
        let s = Skill {
            id: "a".into(),
            description: "d".into(),
            triggers: vec!["rust".into()],
            body: "rule a".into(),
            source: PathBuf::from("a.md"),
        };
        let s2 = Skill {
            id: "b".into(),
            description: "d".into(),
            triggers: vec!["python".into()],
            body: "rule b".into(),
            source: PathBuf::from("b.md"),
        };
        let est = TokenEstimator::default();
        let (text, ids) = inject(&[s.clone(), s2], "fix the rust code", 100, &est);
        assert!(text.contains("rule a"));
        assert!(!text.contains("rule b"));
        assert_eq!(ids, vec!["a".to_string()]);
    }

    #[test]
    fn inject_no_match_returns_empty() {
        let s = Skill {
            id: "a".into(),
            description: "d".into(),
            triggers: vec!["rust".into()],
            body: "rule a".into(),
            source: PathBuf::from("a.md"),
        };
        let est = TokenEstimator::default();
        let (text, ids) = inject(&[s], "fix the python", 100, &est);
        assert!(text.is_empty());
        assert!(ids.is_empty());
    }

    #[test]
    fn load_skips_non_md_and_sorts() {
        let d = std::env::temp_dir().join(format!("loom-skill-test-{}-{}", std::process::id(), std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()));
        std::fs::create_dir_all(&d).unwrap();
        write_skill(
            &d,
            "b.md",
            "---\nid: b\ntriggers: x\n---\nbody b",
        );
        write_skill(
            &d,
            "a.md",
            "---\nid: a\ntriggers: y\n---\nbody a",
        );
        write_skill(&d, "ignore.txt", "not markdown");
        let skills = load_skills(&d);
        assert_eq!(skills.len(), 2);
        assert_eq!(skills[0].id, "a");
        assert_eq!(skills[1].id, "b");
    }

    #[test]
    fn missing_dir_returns_empty() {
        let d = std::env::temp_dir().join(format!("loom-skill-test-{}-{}", std::process::id(), std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()));
        std::fs::create_dir_all(&d).unwrap();
        assert!(load_skills(&d.join("nonexistent")).is_empty());
    }
}
