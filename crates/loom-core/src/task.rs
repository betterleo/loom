//! Task input and context references (FR-09, FR-12).

use serde::{Deserialize, Serialize};

use crate::ids::MemoryId;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TaskKind {
    /// Read-only Q&A.
    Ask,
    /// Produce a plan, execute nothing.
    Plan,
    /// Directed edit, no global planning.
    Edit,
    /// Autonomous closed loop.
    Agent,
    /// Non-interactive one-shot.
    Run,
}

impl TaskKind {
    pub fn as_str(self) -> &'static str {
        match self {
            TaskKind::Ask => "ask",
            TaskKind::Plan => "plan",
            TaskKind::Edit => "edit",
            TaskKind::Agent => "agent",
            TaskKind::Run => "run",
        }
    }

    /// Only these modes may write to disk.
    pub fn may_write(self) -> bool {
        matches!(self, TaskKind::Edit | TaskKind::Agent | TaskKind::Run)
    }
}

/// The six supported reference forms. Anything else is a parse error, and a
/// parse error must produce candidates rather than silence.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ContextRef {
    File(String),
    Dir(String),
    Symbol(String),
    Diff,
    Last,
    Memory(MemoryId),
}

impl ContextRef {
    pub fn parse(raw: &str) -> Result<Self, String> {
        let s = raw.trim_start_matches('@');
        if s.is_empty() {
            return Err("空的上下文引用".into());
        }
        if s == "diff" {
            return Ok(ContextRef::Diff);
        }
        if s == "last" {
            return Ok(ContextRef::Last);
        }
        if let Some(rest) = s.strip_prefix("sym:") {
            if rest.is_empty() {
                return Err("@sym: 缺少符号名".into());
            }
            return Ok(ContextRef::Symbol(rest.to_string()));
        }
        if let Some(rest) = s.strip_prefix("mem:") {
            if rest.is_empty() {
                return Err("@mem: 缺少记忆 ID".into());
            }
            return Ok(ContextRef::Memory(MemoryId::from(rest)));
        }
        if s.ends_with('/') {
            return Ok(ContextRef::Dir(s.trim_end_matches('/').to_string()));
        }
        Ok(ContextRef::File(s.to_string()))
    }

    pub fn render(&self) -> String {
        match self {
            ContextRef::File(p) => format!("@{p}"),
            ContextRef::Dir(p) => format!("@{p}/"),
            ContextRef::Symbol(s) => format!("@sym:{s}"),
            ContextRef::Diff => "@diff".into(),
            ContextRef::Last => "@last".into(),
            ContextRef::Memory(id) => format!("@mem:{id}"),
        }
    }
}

/// Extract every `@...` token from a prompt. Quoted paths with spaces are
/// accepted as `@"a b/c.rs"`.
pub fn extract_refs(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let bytes: Vec<char> = text.chars().collect();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == '@' {
            let mut j = i + 1;
            if j < bytes.len() && bytes[j] == '"' {
                j += 1;
                let start = j;
                while j < bytes.len() && bytes[j] != '"' {
                    j += 1;
                }
                let s: String = bytes[start..j].iter().collect();
                out.push(s);
                i = j + 1;
                continue;
            }
            let start = j;
            while j < bytes.len() && !bytes[j].is_whitespace() && !"，。；、）】".contains(bytes[j]) {
                j += 1;
            }
            if j > start {
                let s: String = bytes[start..j].iter().collect();
                out.push(s);
            }
            i = j;
            continue;
        }
        i += 1;
    }
    out
}

/// FR-12 acceptance: a one-character typo must surface the three nearest
/// candidates. Distance is computed against the caller-supplied inventory.
pub fn suggest(input: &str, candidates: &[String], max: usize) -> Vec<String> {
    let needle = input.trim_start_matches('@');
    let mut scored: Vec<(usize, &String)> = candidates
        .iter()
        .map(|c| {
            let hay = c.trim_start_matches('@');
            (levenshtein(needle, hay), c)
        })
        .collect();
    scored.sort_by_key(|(d, c)| (*d, (*c).clone()));
    scored.into_iter().take(max).map(|(_, c)| c.clone()).collect()
}

pub fn levenshtein(a: &str, b: &str) -> usize {
    let a: Vec<char> = a.chars().collect();
    let b: Vec<char> = b.chars().collect();
    if a.is_empty() {
        return b.len();
    }
    if b.is_empty() {
        return a.len();
    }
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    let mut cur = vec![0usize; b.len() + 1];
    for i in 1..=a.len() {
        cur[0] = i;
        for j in 1..=b.len() {
            let cost = if a[i - 1] == b[j - 1] { 0 } else { 1 };
            cur[j] = (prev[j] + 1).min(cur[j - 1] + 1).min(prev[j - 1] + cost);
        }
        std::mem::swap(&mut prev, &mut cur);
    }
    prev[b.len()]
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TaskSpec {
    pub kind: TaskKind,
    pub prompt: String,
    #[serde(default)]
    pub refs: Vec<ContextRef>,
    #[serde(default)]
    pub acceptance: Vec<String>,
}

impl TaskSpec {
    pub fn new(kind: TaskKind, prompt: impl Into<String>) -> Self {
        let prompt = prompt.into();
        let refs = extract_refs(&prompt)
            .into_iter()
            .filter_map(|r| ContextRef::parse(&r).ok())
            .collect();
        Self { kind, prompt, refs, acceptance: vec![] }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_all_six_forms() {
        assert_eq!(ContextRef::parse("@src/a.rs").unwrap(), ContextRef::File("src/a.rs".into()));
        assert_eq!(ContextRef::parse("@src/").unwrap(), ContextRef::Dir("src".into()));
        assert_eq!(ContextRef::parse("@sym:main").unwrap(), ContextRef::Symbol("main".into()));
        assert_eq!(ContextRef::parse("@diff").unwrap(), ContextRef::Diff);
        assert_eq!(ContextRef::parse("@last").unwrap(), ContextRef::Last);
        assert_eq!(ContextRef::parse("@mem:mem-1").unwrap(), ContextRef::Memory(MemoryId::from("mem-1")));
    }

    #[test]
    fn extracts_refs_from_sentence() {
        let refs = extract_refs("看下 @src/main.rs 和 @sym:run，还有 @diff");
        assert_eq!(refs, vec!["src/main.rs", "sym:run", "diff"]);
    }

    #[test]
    fn typo_yields_three_candidates() {
        let cands: Vec<String> = vec!["src/main.rs", "src/model.rs", "src/map.rs", "tests/x.rs"]
            .into_iter()
            .map(String::from)
            .collect();
        let s = suggest("src/main.rx", &cands, 3);
        assert_eq!(s.len(), 3);
        assert_eq!(s[0], "src/main.rs");
    }

    #[test]
    fn levenshtein_basics() {
        assert_eq!(levenshtein("kitten", "sitting"), 3);
        assert_eq!(levenshtein("", "abc"), 3);
    }
}
