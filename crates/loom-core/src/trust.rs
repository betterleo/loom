//! Trust ladder L0-L4 (FR-49..FR-53).
//!
//! Asymmetry is deliberate: upgrades are explicit and require evidence,
//! downgrades are automatic and never roll back completed work (7.3).

use serde::{Deserialize, Serialize};
use std::fmt;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum TrustLevel {
    L0,
    L1,
    L2,
    L3,
    L4,
}

impl TrustLevel {
    pub fn as_i32(self) -> i32 {
        match self {
            TrustLevel::L0 => 0,
            TrustLevel::L1 => 1,
            TrustLevel::L2 => 2,
            TrustLevel::L3 => 3,
            TrustLevel::L4 => 4,
        }
    }

    pub fn from_i32(n: i32) -> Option<Self> {
        Some(match n {
            0 => TrustLevel::L0,
            1 => TrustLevel::L1,
            2 => TrustLevel::L2,
            3 => TrustLevel::L3,
            4 => TrustLevel::L4,
            _ => return None,
        })
    }

    pub fn name(self) -> &'static str {
        match self {
            TrustLevel::L0 => "建议",
            TrustLevel::L1 => "补丁",
            TrustLevel::L2 => "受控",
            TrustLevel::L3 => "受管",
            TrustLevel::L4 => "委派",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_uppercase().as_str() {
            "L0" | "0" => Some(TrustLevel::L0),
            "L1" | "1" => Some(TrustLevel::L1),
            "L2" | "2" => Some(TrustLevel::L2),
            "L3" | "3" => Some(TrustLevel::L3),
            "L4" | "4" => Some(TrustLevel::L4),
            _ => None,
        }
    }

    pub fn downgrade(self) -> Self {
        TrustLevel::from_i32((self.as_i32() - 1).max(0)).unwrap()
    }

    /// New sessions fall back to L1 (FR-50).
    pub fn session_default() -> Self {
        TrustLevel::L1
    }
}

impl fmt::Display for TrustLevel {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "L{}", self.as_i32())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActionKind {
    Read,
    Write,
    Exec,
    Commit,
    Push,
    Network,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Decision {
    Allow,
    Ask,
    Deny,
}

impl Decision {
    pub fn is_allowed(self) -> bool {
        self == Decision::Allow
    }
}

/// Three-level remote allowlist (R-07): domain, repository, branch.
/// Domain matching is exact — a suffix wildcard would let
/// `github.com.example.net` pass a `github.com` rule.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RemotePolicy {
    pub enabled: bool,
    #[serde(default)]
    pub domains: Vec<String>,
    #[serde(default)]
    pub repos: Vec<String>,
    #[serde(default)]
    pub branches: Vec<String>,
    /// Pushing to a protected branch is refused unless explicitly enabled.
    #[serde(default)]
    pub allow_protected_branch: bool,
}

impl RemotePolicy {
    pub fn check_domain(&self, host: &str) -> bool {
        self.domains.iter().any(|d| d.eq_ignore_ascii_case(host))
    }

    pub fn check_repo(&self, repo: &str) -> bool {
        self.repos.iter().any(|r| normalize_remote(r) == normalize_remote(repo))
    }

    pub fn check_branch(&self, branch: &str) -> bool {
        if is_protected_branch(branch) && !self.allow_protected_branch {
            return false;
        }
        self.branches.iter().any(|b| b == branch)
    }

    /// All three must hit. Any miss is a refusal plus an audit record.
    pub fn authorize_push(&self, host: &str, repo: &str, branch: &str) -> Result<(), String> {
        if !self.enabled {
            return Err("远端推送默认关闭；需显式开启 remote.enabled".into());
        }
        if !self.check_domain(host) {
            return Err(format!("域名 {host} 不在白名单（需精确匹配主机名）"));
        }
        if !self.check_repo(repo) {
            return Err(format!("仓库 {repo} 不在白名单"));
        }
        if !self.check_branch(branch) {
            return Err(format!("分支 {branch} 不在白名单或属于保护分支"));
        }
        Ok(())
    }
}

/// Canonical repository identity: `owner/repo`, lowercased.
///
/// Accepts `git@host:owner/repo.git`, `https://host/owner/repo.git` and bare
/// `owner/repo`. The host is deliberately dropped here because it is checked
/// separately and exactly by `check_domain`; keeping it would make
/// `github.com/acme/app` and `acme/app` incomparable.
pub fn normalize_remote(s: &str) -> String {
    let mut t = s.trim().to_string();
    if let Some(rest) = t.strip_prefix("git@") {
        t = rest.replacen(':', "/", 1);
    }
    for p in ["https://", "http://", "ssh://", "git://"] {
        if let Some(r) = t.strip_prefix(p) {
            t = r.to_string();
            break;
        }
    }
    if let Some(at) = t.find('@') {
        t = t[at + 1..].to_string();
    }
    let t = t.trim_end_matches('/').trim_end_matches(".git");
    let parts: Vec<&str> = t.split('/').filter(|x| !x.is_empty()).collect();
    if parts.len() >= 2 {
        format!("{}/{}", parts[parts.len() - 2], parts[parts.len() - 1]).to_ascii_lowercase()
    } else {
        t.to_ascii_lowercase()
    }
}

pub fn is_protected_branch(b: &str) -> bool {
    matches!(b, "main" | "master" | "develop" | "trunk")
        || b.starts_with("release/")
        || b.starts_with("hotfix/")
}

#[derive(Debug, Clone)]
pub struct TrustPolicy {
    pub level: TrustLevel,
    pub command_whitelist: Vec<String>,
    pub remote: RemotePolicy,
}

impl Default for TrustPolicy {
    fn default() -> Self {
        Self {
            level: TrustLevel::session_default(),
            command_whitelist: vec![
                "cargo test".into(),
                "cargo check".into(),
                "cargo clippy".into(),
                "cargo build".into(),
                "npm test".into(),
                "npm run lint".into(),
                "pytest".into(),
                "go test".into(),
                "git status".into(),
                "git diff".into(),
                "git log".into(),
            ],
            remote: RemotePolicy::default(),
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct ActionContext {
    pub command: Option<String>,
    pub remote_host: Option<String>,
    pub remote_repo: Option<String>,
    pub branch: Option<String>,
}

impl TrustPolicy {
    pub fn command_allowed(&self, cmd: &str) -> bool {
        let c = cmd.trim();
        self.command_whitelist.iter().any(|w| {
            c == w || c.starts_with(&format!("{w} "))
        })
    }

    /// The single decision function. Every tool call funnels through here,
    /// which is what makes FR-49's "no undefined gaps between levels" checkable.
    pub fn decide(&self, action: ActionKind, ctx: &ActionContext) -> Decision {
        use ActionKind::*;
        match (self.level, action) {
            (_, Read) => Decision::Allow,

            (TrustLevel::L0, Write) => Decision::Deny,
            (TrustLevel::L1, Write) | (TrustLevel::L2, Write) => Decision::Ask,
            (TrustLevel::L3, Write) | (TrustLevel::L4, Write) => Decision::Allow,

            (TrustLevel::L0, Exec) => Decision::Deny,
            (TrustLevel::L1, Exec) => Decision::Ask,
            (_, Exec) => {
                let cmd = ctx.command.as_deref().unwrap_or("");
                if self.command_allowed(cmd) {
                    Decision::Allow
                } else {
                    Decision::Ask
                }
            }

            (TrustLevel::L0, Commit) | (TrustLevel::L1, Commit) | (TrustLevel::L2, Commit) => {
                Decision::Deny
            }
            (_, Commit) => Decision::Allow,

            // Remote actions only ever exist at L4, behind all three allowlist levels.
            (TrustLevel::L4, Push) => {
                let host = ctx.remote_host.as_deref().unwrap_or("");
                let repo = ctx.remote_repo.as_deref().unwrap_or("");
                let branch = ctx.branch.as_deref().unwrap_or("");
                match self.remote.authorize_push(host, repo, branch) {
                    Ok(()) => Decision::Allow,
                    Err(_) => Decision::Deny,
                }
            }
            (_, Push) => Decision::Deny,

            (TrustLevel::L0, Network) => Decision::Deny,
            (_, Network) => {
                if !self.remote.enabled {
                    Decision::Deny
                } else {
                    let host = ctx.remote_host.as_deref().unwrap_or("");
                    if self.remote.check_domain(host) {
                        Decision::Allow
                    } else {
                        Decision::Deny
                    }
                }
            }
        }
    }

    /// FR-53: the permission listing must be quotable in a review.
    pub fn describe(&self) -> String {
        let l = self.level;
        let write = match l {
            TrustLevel::L0 => "否",
            TrustLevel::L1 | TrustLevel::L2 => "需确认",
            _ => "自动",
        };
        let exec = match l {
            TrustLevel::L0 => "否",
            TrustLevel::L1 => "需确认",
            _ => "白名单内自动",
        };
        let commit = match l {
            TrustLevel::L0 | TrustLevel::L1 | TrustLevel::L2 => "否",
            TrustLevel::L3 => "仅本地提交",
            TrustLevel::L4 => "本地提交",
        };
        let push = match l {
            TrustLevel::L4 if self.remote.enabled => "白名单内允许",
            TrustLevel::L4 => "已关闭",
            _ => "否",
        };
        format!(
            "当前级别: {l} ({})\n写盘: {write}\n命令: {exec}\n提交: {commit}\n推送: {push}\n远端开关: {}\n域名白名单: {}\n仓库白名单: {}\n分支白名单: {}",
            l.name(),
            if self.remote.enabled { "开启" } else { "关闭" },
            list_or_none(&self.remote.domains),
            list_or_none(&self.remote.repos),
            list_or_none(&self.remote.branches),
        )
    }
}

fn list_or_none(v: &[String]) -> String {
    if v.is_empty() {
        "（空）".to_string()
    } else {
        v.join(", ")
    }
}

/// FR-50: upgrade is gated on measurable evidence, never on self-assessment.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UpgradeEligibility {
    pub from: TrustLevel,
    pub to: TrustLevel,
    pub tasks_at_level: u32,
    pub rollbacks: u32,
    pub violations: u32,
    pub eligible: bool,
    pub missing: Vec<String>,
}

impl UpgradeEligibility {
    pub fn evaluate(from: TrustLevel, tasks: u32, rollbacks: u32, violations: u32) -> Self {
        let mut missing = Vec::new();
        if tasks < 20 {
            missing.push(format!("最近同级任务数 {tasks}/20"));
        }
        if rollbacks > 0 {
            missing.push(format!("回滚次数 {rollbacks}/0"));
        }
        if violations > 0 {
            missing.push(format!("越界次数 {violations}/0"));
        }
        let to = TrustLevel::from_i32((from.as_i32() + 1).min(4)).unwrap();
        Self {
            from,
            to,
            tasks_at_level: tasks,
            rollbacks,
            violations,
            eligible: missing.is_empty() && from != TrustLevel::L4,
            missing,
        }
    }
}

/// FR-51: four deterministic downgrade triggers. None of them trusts the model.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DowngradeTrigger {
    PathEscape,
    CommandDenied,
    UserRollback,
    VerifyFailures,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ctx(cmd: &str) -> ActionContext {
        ActionContext { command: Some(cmd.into()), ..Default::default() }
    }

    #[test]
    fn l0_denies_write_and_exec() {
        let p = TrustPolicy { level: TrustLevel::L0, ..Default::default() };
        assert_eq!(p.decide(ActionKind::Write, &ActionContext::default()), Decision::Deny);
        assert_eq!(p.decide(ActionKind::Exec, &ctx("ls")), Decision::Deny);
        assert_eq!(p.decide(ActionKind::Read, &ActionContext::default()), Decision::Allow);
    }

    #[test]
    fn l1_asks_before_write() {
        let p = TrustPolicy { level: TrustLevel::L1, ..Default::default() };
        assert_eq!(p.decide(ActionKind::Write, &ActionContext::default()), Decision::Ask);
        assert_eq!(p.decide(ActionKind::Commit, &ActionContext::default()), Decision::Deny);
    }

    #[test]
    fn l2_auto_runs_whitelisted_only() {
        let p = TrustPolicy { level: TrustLevel::L2, ..Default::default() };
        assert_eq!(p.decide(ActionKind::Exec, &ctx("cargo test")), Decision::Allow);
        assert_eq!(p.decide(ActionKind::Exec, &ctx("cargo test --all")), Decision::Allow);
        assert_eq!(p.decide(ActionKind::Exec, &ctx("rm -rf /")), Decision::Ask);
    }

    #[test]
    fn push_requires_all_three_allowlists() {
        let mut p = TrustPolicy { level: TrustLevel::L4, ..Default::default() };
        p.remote.enabled = true;
        p.remote.domains = vec!["github.com".into()];
        p.remote.repos = vec!["acme/app".into()];
        p.remote.branches = vec!["feature/x".into()];

        let ok = ActionContext {
            remote_host: Some("github.com".into()),
            remote_repo: Some("https://github.com/acme/app.git".into()),
            branch: Some("feature/x".into()),
            ..Default::default()
        };
        assert_eq!(p.decide(ActionKind::Push, &ok), Decision::Allow);

        // R-07: suffix confusion must not pass.
        let spoof = ActionContext { remote_host: Some("github.com.example.net".into()), ..ok.clone() };
        assert_eq!(p.decide(ActionKind::Push, &spoof), Decision::Deny);

        // Protected branch is refused even when allowlisted.
        let main = ActionContext { branch: Some("main".into()), ..ok.clone() };
        assert_eq!(p.decide(ActionKind::Push, &main), Decision::Deny);

        // Repo mismatch.
        let other = ActionContext { remote_repo: Some("https://github.com/acme/other".into()), ..ok };
        assert_eq!(p.decide(ActionKind::Push, &other), Decision::Deny);
    }

    #[test]
    fn upgrade_needs_twenty_clean_tasks() {
        let e = UpgradeEligibility::evaluate(TrustLevel::L1, 20, 0, 0);
        assert!(e.eligible);
        let e = UpgradeEligibility::evaluate(TrustLevel::L1, 19, 0, 0);
        assert!(!e.eligible);
        assert_eq!(e.missing.len(), 1);
    }

    #[test]
    fn downgrade_floor_is_l0() {
        assert_eq!(TrustLevel::L0.downgrade(), TrustLevel::L0);
        assert_eq!(TrustLevel::L3.downgrade(), TrustLevel::L2);
    }
}
