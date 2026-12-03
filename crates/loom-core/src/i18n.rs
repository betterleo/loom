//! NFR-08: internationalization.
//!
//! All user-facing strings (error messages, reports, status text) are
//! localized through a key-based catalog. The default language is Chinese
//! (zh); English (en) is the fallback.
//!
//! The catalog is a flat `HashMap<String, (String, String)>` where the key
//! is a dot-separated path (e.g. "error.backend.unreachable") and the value
//! is `(zh, en)`.

use std::collections::HashMap;
use std::sync::OnceLock;

/// The language the agent currently renders in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Lang {
    #[default]
    Zh,
    En,
}

impl Lang {
    pub fn from_env() -> Self {
        match std::env::var("LOOM_LANG").as_deref() {
            Ok("en") | Ok("english") => Self::En,
            _ => Self::Zh,
        }
    }
}

/// A single localized string pair.
#[derive(Debug, Clone)]
struct Entry {
    zh: String,
    en: String,
}

/// The full i18n catalog.
struct Catalog {
    entries: HashMap<String, Entry>,
}

static CATALOG: OnceLock<Catalog> = OnceLock::new();

/// Initialize the catalog with all known strings.
fn init_catalog() -> &'static Catalog {
    CATALOG.get_or_init(|| {
        let mut e = HashMap::new();
        // Error messages
        e.insert("error.backend.unreachable".into(), Entry {
            zh: "无法连接后端: {detail}".into(),
            en: "Cannot reach backend: {detail}".into(),
        });
        e.insert("error.tool.unknown".into(), Entry {
            zh: "未知工具 {name}".into(),
            en: "Unknown tool {name}".into(),
        });
        e.insert("error.permission.denied".into(), Entry {
            zh: "权限不足: {detail}".into(),
            en: "Permission denied: {detail}".into(),
        });
        e.insert("error.budget.exceeded".into(), Entry {
            zh: "预算耗尽: {detail}".into(),
            en: "Budget exceeded: {detail}".into(),
        });
        // Status messages
        e.insert("status.step.done".into(), Entry {
            zh: "步骤完成".into(),
            en: "Step completed".into(),
        });
        e.insert("status.step.failed".into(), Entry {
            zh: "步骤失败".into(),
            en: "Step failed".into(),
        });
        e.insert("status.agent.running".into(), Entry {
            zh: "Agent 运行中...".into(),
            en: "Agent running...".into(),
        });
        // Report strings
        e.insert("report.coverage".into(), Entry {
            zh: "需求覆盖：{covered}/{total}（{pct}%）".into(),
            en: "Requirement coverage: {covered}/{total} ({pct}%)".into(),
        });
        e.insert("report.deferred".into(), Entry {
            zh: "延期（不计入分母）：{ids}".into(),
            en: "Deferred (excluded from denominator): {ids}".into(),
        });
        e.insert("report.pass".into(), Entry {
            zh: "通过 {p} / 失败 {f} / 跳过 {s}".into(),
            en: "Pass {p} / Fail {f} / Skip {s}".into(),
        });
        // Trust levels
        e.insert("trust.l0".into(), Entry { zh: "只读".into(), en: "Read-only".into() });
        e.insert("trust.l1".into(), Entry { zh: "写批准".into(), en: "Write-approve".into() });
        e.insert("trust.l2".into(), Entry { zh: "命令批准".into(), en: "Exec-approve".into() });
        e.insert("trust.l3".into(), Entry { zh: "网络批准".into(), en: "Network-approve".into() });
        e.insert("trust.l4".into(), Entry { zh: "委派".into(), en: "Delegated".into() });
        Catalog { entries: e }
    })
}

/// Look up a localized string. Returns the default language version
/// if the key is not found.
pub fn t(key: &str, lang: Lang, args: &HashMap<&str, &str>) -> String {
    let cat = init_catalog();
    let template = match lang {
        Lang::Zh => &cat.entries.get(key).map(|e| e.zh.clone()).unwrap_or_else(|| key.to_string()),
        Lang::En => &cat.entries.get(key).map(|e| e.en.clone()).unwrap_or_else(|| key.to_string()),
    };
    // Simple {placeholder} substitution.
    let mut result = template.clone();
    for (k, v) in args {
        result = result.replace(&format!("{{{k}}}"), v);
    }
    result
}

/// Convenience: look up with the default (env) language.
pub fn t_default(key: &str, args: &HashMap<&str, &str>) -> String {
    t(key, Lang::from_env(), args)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zh_returns_chinese() {
        let mut args = HashMap::new();
        args.insert("name", "foo");
        let s = t("error.tool.unknown", Lang::Zh, &args);
        assert!(s.contains("未知工具"));
        assert!(s.contains("foo"));
    }

    #[test]
    fn en_returns_english() {
        let mut args = HashMap::new();
        args.insert("name", "foo");
        let s = t("error.tool.unknown", Lang::En, &args);
        assert!(s.contains("Unknown tool"));
        assert!(s.contains("foo"));
    }

    #[test]
    fn missing_key_returns_key() {
        let s = t("nonexistent.key", Lang::Zh, &HashMap::new());
        assert_eq!(s, "nonexistent.key");
    }

    #[test]
    fn trust_levels_localized() {
        assert!(t("trust.l0", Lang::Zh, &HashMap::new()).contains("只读"));
        assert!(t("trust.l4", Lang::En, &HashMap::new()).contains("Delegated"));
    }

    #[test]
    fn report_coverage_localized() {
        let mut args = HashMap::new();
        args.insert("covered", "50");
        args.insert("total", "53");
        args.insert("pct", "94.3");
        let zh = t("report.coverage", Lang::Zh, &args);
        assert!(zh.contains("需求覆盖"));
        let en = t("report.coverage", Lang::En, &args);
        assert!(en.contains("Requirement coverage"));
    }
}
