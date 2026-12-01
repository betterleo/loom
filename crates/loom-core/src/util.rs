use sha2::{Digest, Sha256};
use std::fs;
use std::io::Write;
use std::path::Path;

/// Model-agnostic token estimate.
///
/// No universal tokenizer exists across local backends, so this is a
/// deliberately *conservative* heuristic (FR-05): over-estimating triggers
/// compression slightly early, under-estimating would silently truncate.
#[derive(Debug, Clone, Copy)]
pub struct TokenEstimator {
    /// Tokens per CJK character. Modern BPE vocabularies sit near 0.6-0.75.
    pub cjk_per_char: f64,
    /// Tokens per ASCII character (~4 chars per token).
    pub ascii_per_char: f64,
}

impl Default for TokenEstimator {
    fn default() -> Self {
        Self { cjk_per_char: 0.72, ascii_per_char: 0.28 }
    }
}

impl TokenEstimator {
    pub fn estimate(&self, text: &str) -> u64 {
        let mut cjk = 0u64;
        let mut other = 0u64;
        for ch in text.chars() {
            if is_cjk(ch) {
                cjk += 1;
            } else {
                other += 1;
            }
        }
        (cjk as f64 * self.cjk_per_char + other as f64 * self.ascii_per_char).ceil() as u64
    }

    pub fn estimate_messages(&self, msgs: &[crate::message::Message]) -> u64 {
        msgs.iter()
            .map(|m| {
                let mut n = self.estimate(&m.content) + 4; // role + delimiters
                if let Some(t) = &m.thinking {
                    n += self.estimate(t);
                }
                for c in &m.tool_calls {
                    n += self.estimate(&c.name) + self.estimate(&c.arguments.to_string()) + 6;
                }
                n
            })
            .sum()
    }
}

pub fn is_cjk(ch: char) -> bool {
    matches!(ch as u32,
        0x3040..=0x30FF
        | 0x3400..=0x4DBF
        | 0x4E00..=0x9FFF
        | 0xF900..=0xFAFF
        | 0xAC00..=0xD7AF
        | 0x20000..=0x2FA1F
    )
}

/// Truncation is never silent (FR-05): the caller receives an explicit flag
/// and must record it in the trace.
pub fn truncate_tokens(text: &str, max_tokens: u64, est: &TokenEstimator) -> (String, bool) {
    if est.estimate(text) <= max_tokens {
        return (text.to_string(), false);
    }
    let mut out = String::new();
    let mut acc = 0.0f64;
    for ch in text.chars() {
        let cost = if is_cjk(ch) { est.cjk_per_char } else { est.ascii_per_char };
        if acc + cost > max_tokens as f64 {
            return (out, true);
        }
        acc += cost;
        out.push(ch);
    }
    (out, false)
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    let mut h = Sha256::new();
    h.update(bytes);
    hex::encode(h.finalize())
}

pub fn sha256_file(path: &Path) -> std::io::Result<String> {
    let bytes = fs::read(path)?;
    Ok(sha256_hex(&bytes))
}

/// Crash-safe file replacement (FR-30 / NFR-03).
///
/// Write to a sibling temp file, fsync it, rename over the target, then fsync
/// the directory so the rename itself is durable. On Windows `rename` over an
/// existing file fails, so we remove first — this is the one place where
/// platform semantics differ, and it lives here on purpose (NFR-04).
pub fn atomic_write(path: &Path, contents: &[u8]) -> std::io::Result<()> {
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)?;
    let tmp = parent.join(format!(
        ".{}.loom-tmp-{}",
        path.file_name().and_then(|s| s.to_str()).unwrap_or("file"),
        uuid::Uuid::new_v4().simple()
    ));
    {
        let mut f = fs::File::create(&tmp)?;
        f.write_all(contents)?;
        f.sync_all()?;
    }
    #[cfg(windows)]
    {
        if path.exists() {
            let _ = fs::remove_file(path);
        }
    }
    match fs::rename(&tmp, path) {
        Ok(()) => {}
        Err(e) => {
            let _ = fs::remove_file(&tmp);
            return Err(e);
        }
    }
    #[cfg(unix)]
    {
        if let Ok(d) = fs::File::open(parent) {
            let _ = d.sync_all();
        }
    }
    Ok(())
}

pub fn now_rfc3339() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

/// Short, stable, human-readable digest used for step result hashing (FR-46).
pub fn result_hash(status: &str, output: &str) -> String {
    let mut h = Sha256::new();
    h.update(status.as_bytes());
    h.update(b"\0");
    h.update(output.as_bytes());
    hex::encode(&h.finalize()[..8])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cjk_costs_more_than_ascii() {
        let e = TokenEstimator::default();
        assert!(e.estimate("中文中文") > e.estimate("abcd"));
    }

    #[test]
    fn truncate_reports_flag() {
        let e = TokenEstimator::default();
        let (s, cut) = truncate_tokens("abcdefghij", 2, &e);
        assert!(cut);
        assert!(e.estimate(&s) <= 2);
    }

    #[test]
    fn no_truncate_when_short() {
        let e = TokenEstimator::default();
        let (s, cut) = truncate_tokens("hi", 100, &e);
        assert!(!cut);
        assert_eq!(s, "hi");
    }
}
