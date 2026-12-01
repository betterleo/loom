//! Sandbox and permission boundary (FR-28).
//!
//! This is a path allowlist plus a three-state command policy, not OS-level
//! isolation. That is a deliberate, documented trade-off: it stops the common
//! accidents (writing outside the repo, `rm -rf`, network calls) without
//! requiring a container runtime on a developer laptop. Commands run in their
//! own process group so a timeout or cancel kills the whole tree.

use std::path::{Component, Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use loom_core::trust::{ActionContext, ActionKind, Decision, TrustPolicy};
use loom_core::util::truncate_tokens;
use loom_core::util::TokenEstimator;
use loom_core::{LoomError, LoomResult};
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::sync::Semaphore;
use tokio_util::sync::CancellationToken;

/// Process-growth bound (NFR-10): at most this many sandboxed command
/// processes run at once. Each `sh -c` sits in its own process group, so the
/// group counts as one; 10 keeps a runaway case well inside the per-user
/// process limit (the fork-storm failure mode) while letting independent
/// steps interleave.
pub const MAX_CONCURRENT_COMMANDS: usize = 10;
static ACTIVE_COMMANDS: AtomicUsize = AtomicUsize::new(0);
static COMMAND_SEM: std::sync::OnceLock<std::sync::Arc<Semaphore>> = std::sync::OnceLock::new();

fn command_sem() -> std::sync::Arc<Semaphore> {
    COMMAND_SEM
        .get_or_init(|| std::sync::Arc::new(Semaphore::new(MAX_CONCURRENT_COMMANDS)))
        .clone()
}

#[derive(Debug, Clone)]
pub struct PathPolicy {
    root: PathBuf,
    allowed: Vec<PathBuf>,
    /// Writes under these prefixes are always refused, even inside the repo.
    protected: Vec<String>,
}

impl PathPolicy {
    pub fn repo(root: impl AsRef<Path>) -> Self {
        let root = std::fs::canonicalize(root.as_ref()).unwrap_or_else(|_| root.as_ref().to_path_buf());
        Self {
            root,
            allowed: vec![],
            protected: vec![".git/".into(), ".loom/".into()],
        }
    }

    pub fn allow_dir(&mut self, dir: impl AsRef<Path>) -> LoomResult<()> {
        let d = std::fs::canonicalize(dir.as_ref())
            .map_err(|e| LoomError::Config(format!("允许目录不存在: {}: {e}", dir.as_ref().display())))?;
        self.allowed.push(d);
        Ok(())
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Resolve a user/model supplied path to a real absolute path, refusing
    /// anything outside the allowlist. `..` is resolved lexically *and* the
    /// nearest existing ancestor is canonicalized, which catches symlink
    /// escapes.
    pub fn check(&self, path: &str, write: bool) -> LoomResult<PathBuf> {
        let p = Path::new(path);
        let joined = if p.is_absolute() { p.to_path_buf() } else { self.root.join(p) };
        let normalized = normalize_lexically(&joined)?;

        let parent = nearest_existing(&normalized);
        let canonical_parent = std::fs::canonicalize(&parent).unwrap_or(parent.clone());

        let mut inside = canonical_parent.starts_with(&self.root);
        if !inside {
            inside = self.allowed.iter().any(|a| canonical_parent.starts_with(a));
        }
        if !inside {
            return Err(LoomError::PermissionDenied(format!(
                "路径 {} 不在允许范围内（仓库 {}）",
                normalized.display(),
                self.root.display()
            )));
        }

        if write {
            let rel = normalized.strip_prefix(&self.root).unwrap_or(&normalized);
            let rel = rel.to_string_lossy().replace('\\', "/");
            if self.protected.iter().any(|p| rel == p.trim_end_matches('/') || rel.starts_with(p)) {
                return Err(LoomError::PermissionDenied(format!(
                    "{rel} 属于受保护目录，工具不得直接写入"
                )));
            }
            // Refuse to follow a symlink that points outside the sandbox.
            if let Ok(meta) = std::fs::symlink_metadata(&normalized) {
                if meta.file_type().is_symlink() {
                    let target = std::fs::canonicalize(&normalized)
                        .map_err(|e| LoomError::PermissionDenied(format!("符号链接无法解析: {e}")))?;
                    if !target.starts_with(&self.root)
                        && !self.allowed.iter().any(|a| target.starts_with(a))
                    {
                        return Err(LoomError::PermissionDenied(
                            "符号链接指向允许范围之外".into(),
                        ));
                    }
                }
            }
        }

        Ok(normalized)
    }
}

fn normalize_lexically(p: &Path) -> LoomResult<PathBuf> {
    let mut out = PathBuf::new();
    for c in p.components() {
        match c {
            Component::ParentDir => {
                if !out.pop() {
                    return Err(LoomError::PermissionDenied("路径试图越出根目录".into()));
                }
            }
            Component::CurDir => {}
            other => out.push(other.as_os_str()),
        }
    }
    Ok(out)
}

fn nearest_existing(p: &Path) -> PathBuf {
    let mut cur = p.to_path_buf();
    loop {
        if cur.exists() {
            return cur;
        }
        if !cur.pop() {
            return p.to_path_buf();
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommandClass {
    ReadOnly,
    Build,
    Mutating,
    Network,
    Destructive,
}

#[derive(Debug, Clone)]
pub struct CommandPolicy {
    /// Prefixes that may run without asking, at L2 and above.
    pub allow_prefixes: Vec<String>,
    /// Prefixes that are always refused in a local session.
    pub deny_prefixes: Vec<String>,
    pub network_enabled: bool,
}

impl Default for CommandPolicy {
    fn default() -> Self {
        Self {
            allow_prefixes: vec![
                "cargo test".into(),
                "cargo check".into(),
                "cargo build".into(),
                "cargo clippy".into(),
                "cargo fmt --check".into(),
                "cargo run".into(),
                "npm test".into(),
                "npm run lint".into(),
                "npm run build".into(),
                "pnpm test".into(),
                "yarn test".into(),
                "pytest".into(),
                "python -m pytest".into(),
                "go test".into(),
                "go build".into(),
                "go vet".into(),
                "make test".into(),
                "make check".into(),
                "git status".into(),
                "git diff".into(),
                "git log".into(),
                "git show".into(),
                "git branch".into(),
                "ls".into(),
                "cat".into(),
                "rg".into(),
                "grep".into(),
                "find".into(),
                "wc".into(),
                "head".into(),
                "tail".into(),
            ],
            deny_prefixes: vec![
                "sudo".into(),
                "su ".into(),
                "shutdown".into(),
                "reboot".into(),
                "mkfs".into(),
                "dd ".into(),
                "chmod 777".into(),
                "curl".into(),
                "wget".into(),
                "ssh".into(),
                "scp".into(),
                "nc ".into(),
                "telnet".into(),
                "git push".into(),
                "git fetch".into(),
                "git pull".into(),
                "npm install".into(),
                "npm i ".into(),
                "pip install".into(),
                "cargo install".into(),
                "brew install".into(),
                "rm -rf /".into(),
                "rm -rf ~".into(),
                "> /dev/".into(),
            ],
            network_enabled: false,
        }
    }
}

impl CommandPolicy {
    pub fn classify(&self, cmd: &str) -> CommandClass {
        let c = cmd.trim();
        if self.deny_prefixes.iter().any(|p| c.starts_with(p.as_str())) {
            if c.starts_with("curl") || c.starts_with("wget") || c.starts_with("ssh") || c.starts_with("git push") || c.starts_with("git fetch") || c.starts_with("git pull") {
                return CommandClass::Network;
            }
            return CommandClass::Destructive;
        }
        if c.starts_with("git commit") || c.starts_with("git checkout") || c.starts_with("git reset") || c.starts_with("git rebase") || c.starts_with("mv ") || c.starts_with("cp ") || c.starts_with("rm ") || c.starts_with("mkdir") || c.starts_with("touch") || c.starts_with("tee ") {
            return CommandClass::Mutating;
        }
        if self.allow_prefixes.iter().any(|p| c == p.as_str() || c.starts_with(&format!("{p} "))) {
            return CommandClass::Build;
        }
        CommandClass::ReadOnly
    }

    /// Command-level decision, composed with the trust ladder. `Ask` is never
    /// silently promoted to allow: the caller must have an approval channel.
    pub fn decide(&self, trust: &TrustPolicy, cmd: &str) -> Decision {
        let class = self.classify(cmd);
        if class == CommandClass::Network && !self.network_enabled {
            return Decision::Deny;
        }
        if class == CommandClass::Destructive {
            return Decision::Deny;
        }
        if class == CommandClass::Mutating {
            return match trust.level {
                loom_core::trust::TrustLevel::L0 | loom_core::trust::TrustLevel::L1 => Decision::Ask,
                _ => Decision::Ask,
            };
        }
        let ctx = ActionContext { command: Some(cmd.to_string()), ..Default::default() };
        trust.decide(ActionKind::Exec, &ctx)
    }

    pub fn explain(&self, trust: &TrustPolicy, cmd: &str) -> String {
        let class = self.classify(cmd);
        let decision = self.decide(trust, cmd);
        format!("命令分类 {:?}，判定 {:?}", class, decision)
    }
}

#[derive(Debug, Clone, Default)]
pub struct ExecOutcome {
    pub exit_code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
    pub truncated: bool,
    pub timed_out: bool,
    pub cancelled: bool,
    pub duration_ms: u128,
    pub output_tokens: u64,
}

impl ExecOutcome {
    pub fn success(&self) -> bool {
        self.exit_code == Some(0) && !self.timed_out && !self.cancelled
    }

    pub fn combined(&self) -> String {
        let mut s = String::new();
        if !self.stdout.is_empty() {
            s.push_str(&self.stdout);
        }
        if !self.stderr.is_empty() {
            if !s.is_empty() {
                s.push('\n');
            }
            s.push_str(&self.stderr);
        }
        s
    }
}

/// Check the policy, then execute. `Ask` returns `PermissionDenied`; the
/// interactive layer must obtain confirmation and call `execute` directly.
pub async fn run_command(
    policy: &CommandPolicy,
    trust: &TrustPolicy,
    cwd: &Path,
    cmd: &str,
    timeout_s: u64,
    output_cap_tokens: u64,
    cancel: CancellationToken,
) -> LoomResult<ExecOutcome> {
    match policy.decide(trust, cmd) {
        Decision::Allow => execute(cwd, cmd, timeout_s, output_cap_tokens, cancel).await,
        Decision::Ask => Err(LoomError::PermissionDenied(format!(
            "命令需要确认：{cmd}（{}）",
            policy.explain(trust, cmd)
        ))),
        Decision::Deny => Err(LoomError::PermissionDenied(format!(
            "命令被拒绝：{cmd}（{}）",
            policy.explain(trust, cmd)
        ))),
    }
}

/// Verification commands come from a *confirmed plan*, so the Ask state does
/// not apply: the user already approved the plan. Network and destructive
/// commands are still refused, because plan confirmation is not consent to
/// exfiltrate the repository.
pub async fn run_for_plan(
    policy: &CommandPolicy,
    cwd: &Path,
    cmd: &str,
    timeout_s: u64,
    output_cap_tokens: u64,
    cancel: CancellationToken,
) -> LoomResult<ExecOutcome> {
    match policy.classify(cmd) {
        CommandClass::Network if !policy.network_enabled => Err(LoomError::PermissionDenied(
            format!("验证命令涉及网络，已拒绝：{cmd}"),
        )),
        CommandClass::Network => Err(LoomError::PermissionDenied(format!(
            "验证命令不得访问网络：{cmd}"
        ))),
        CommandClass::Destructive => Err(LoomError::PermissionDenied(format!(
            "验证命令被判定为破坏性操作，已拒绝：{cmd}"
        ))),
        CommandClass::ReadOnly | CommandClass::Build | CommandClass::Mutating => {
            execute(cwd, cmd, timeout_s, output_cap_tokens, cancel).await
        }
    }
}

/// Execute without a policy check. Only call this after an explicit approval
/// or from a tool whose own metadata already encodes the permission.
pub async fn execute(
    cwd: &Path,
    cmd: &str,
    timeout_s: u64,
    output_cap_tokens: u64,
    cancel: CancellationToken,
) -> LoomResult<ExecOutcome> {
    execute_env(cwd, cmd, timeout_s, output_cap_tokens, cancel, &[]).await
}

/// Same execution contract as [`execute`], with explicit extra environment
/// variables. The acceptance sandbox uses it to give each case a fresh HOME and
/// a stable `LOOM_REPO` pointer (FR-59) without ever mutating the real process
/// environment.
pub async fn execute_env(
    cwd: &Path,
    cmd: &str,
    timeout_s: u64,
    output_cap_tokens: u64,
    cancel: CancellationToken,
    env: &[(String, String)],
) -> LoomResult<ExecOutcome> {
    // Bounded process growth (NFR-10): wait for a slot if 10 commands are
    // already running. The permit is held for the whole call, so the count
    // covers the shell and its grandchildren until the group is reaped.
    let _permit = command_sem().acquire_owned().await;
    ACTIVE_COMMANDS.fetch_add(1, Ordering::SeqCst);
    let started = Instant::now();
    let mut command = tokio::process::Command::new("sh");
    command
        .arg("-c")
        .arg(cmd)
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    for (k, v) in env {
        command.env(k, v);
    }

    #[cfg(unix)]
    {
        // New process group: a kill reaches the shell and every child.
        unsafe {
            command.pre_exec(|| {
                if libc::setpgid(0, 0) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
    }

    let mut child = command
        .spawn()
        .map_err(|e| LoomError::Tool { tool: "run_command".into(), message: format!("启动失败: {e}") })?;

    let pid = child.id();
    let cap_bytes = (output_cap_tokens.saturating_mul(4)).max(4096) as usize;

    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let out_task = tokio::spawn(read_capped(stdout, cap_bytes));
    let err_task = tokio::spawn(read_capped(stderr, cap_bytes));

    let deadline = Duration::from_secs(timeout_s.max(1));
    let mut timed_out = false;
    let mut cancelled = false;

    let status = tokio::select! {
        s = child.wait() => Some(s),
        _ = tokio::time::sleep(deadline) => {
            timed_out = true;
            kill_group(pid);
            let _ = child.wait().await;
            None
        }
        _ = cancel.cancelled() => {
            cancelled = true;
            kill_group(pid);
            let _ = child.wait().await;
            None
        }
    };
    ACTIVE_COMMANDS.fetch_sub(1, Ordering::SeqCst);

    let (stdout_raw, out_trunc) = out_task.await.unwrap_or((String::new(), false));
    let (stderr_raw, err_trunc) = err_task.await.unwrap_or((String::new(), false));

    let est = TokenEstimator::default();
    let (stdout, cut_out) = truncate_tokens(&stdout_raw, output_cap_tokens, &est);
    let (stderr, cut_err) = truncate_tokens(&stderr_raw, output_cap_tokens, &est);

    let outcome = ExecOutcome {
        exit_code: status.and_then(|s| s.ok()).and_then(|s| s.code()),
        stdout,
        stderr,
        truncated: out_trunc || err_trunc || cut_out || cut_err,
        timed_out,
        cancelled,
        duration_ms: started.elapsed().as_millis(),
        output_tokens: est.estimate(&stdout_raw) + est.estimate(&stderr_raw),
    };

    if cancelled {
        return Err(LoomError::Interrupted(format!(
            "命令被取消（{} ms）",
            outcome.duration_ms
        )));
    }
    Ok(outcome)
}

async fn read_capped<R: AsyncRead + Unpin>(reader: Option<R>, cap: usize) -> (String, bool) {
    let Some(mut reader) = reader else {
        return (String::new(), false);
    };
    let mut buf = Vec::with_capacity(8192);
    let mut chunk = [0u8; 8192];
    let mut truncated = false;
    loop {
        match reader.read(&mut chunk).await {
            Ok(0) => break,
            Ok(n) => {
                if buf.len() < cap {
                    let take = n.min(cap - buf.len());
                    buf.extend_from_slice(&chunk[..take]);
                    if take < n {
                        truncated = true;
                    }
                } else {
                    // Keep draining so the child never blocks on a full pipe.
                    truncated = true;
                }
            }
            Err(_) => break,
        }
    }
    (String::from_utf8_lossy(&buf).to_string(), truncated)
}

/// How many sandboxed commands are in flight right now (test/ops visibility).
pub fn active_command_count() -> usize {
    ACTIVE_COMMANDS.load(Ordering::SeqCst)
}

pub fn max_concurrent_commands() -> usize {
    MAX_CONCURRENT_COMMANDS
}

fn kill_group(pid: Option<u32>) {
    #[cfg(unix)]
    if let Some(pid) = pid {
        unsafe {
            // Negative pid targets the whole process group.
            libc::kill(-(pid as i32), libc::SIGKILL);
        }
    }
    #[cfg(not(unix))]
    {
        let _ = pid;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn repo() -> (tempfile::TempDir, PathPolicy) {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("src")).unwrap();
        std::fs::write(dir.path().join("src/a.rs"), "fn a() {}").unwrap();
        let p = PathPolicy::repo(dir.path());
        (dir, p)
    }

    #[test]
    fn relative_path_inside_repo_is_allowed() {
        let (_d, p) = repo();
        let got = p.check("src/a.rs", false).unwrap();
        assert!(got.ends_with("src/a.rs"));
    }

    #[test]
    fn escape_with_dotdot_is_refused() {
        let (_d, p) = repo();
        let err = p.check("../outside.txt", true).unwrap_err();
        assert!(matches!(err, LoomError::PermissionDenied(_)));
    }

    #[test]
    fn absolute_path_outside_is_refused() {
        let (_d, p) = repo();
        assert!(p.check("/etc/passwd", false).is_err());
    }

    #[test]
    fn git_and_loom_writes_are_protected() {
        let (_d, p) = repo();
        assert!(p.check(".git/config", true).is_err());
        assert!(p.check(".loom/config.toml", true).is_err());
        assert!(p.check(".git/config", false).is_ok(), "reads are fine");
    }

    #[cfg(unix)]
    #[test]
    fn symlink_escape_is_refused() {
        let (d, p) = repo();
        let outside = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(outside.path(), d.path().join("link")).unwrap();
        let err = p.check("link/secret.txt", true).unwrap_err();
        assert!(matches!(err, LoomError::PermissionDenied(_)));
    }

    #[test]
    fn network_is_denied_by_default() {
        let p = CommandPolicy::default();
        let t = TrustPolicy { level: loom_core::trust::TrustLevel::L4, ..Default::default() };
        assert_eq!(p.decide(&t, "curl https://example.com"), Decision::Deny);
        assert_eq!(p.decide(&t, "git push origin main"), Decision::Deny);
    }

    #[test]
    fn destructive_is_always_denied() {
        let p = CommandPolicy::default();
        let t = TrustPolicy { level: loom_core::trust::TrustLevel::L4, ..Default::default() };
        assert_eq!(p.decide(&t, "sudo rm -rf /"), Decision::Deny);
    }

    #[test]
    fn whitelisted_test_command_is_allowed_at_l2() {
        let p = CommandPolicy::default();
        let t = TrustPolicy { level: loom_core::trust::TrustLevel::L2, ..Default::default() };
        assert_eq!(p.decide(&t, "cargo test"), Decision::Allow);
        assert_eq!(p.decide(&t, "cargo test --all"), Decision::Allow);
    }

    #[tokio::test]
    async fn timeout_kills_the_command() {
        let dir = tempfile::tempdir().unwrap();
        let out = execute(dir.path(), "sleep 5", 1, 100, CancellationToken::new())
            .await
            .unwrap();
        assert!(out.timed_out);
        assert!(out.duration_ms < 4000);
    }

    #[tokio::test]
    async fn output_is_truncated_but_command_finishes() {
        let dir = tempfile::tempdir().unwrap();
        let out = execute(dir.path(), "yes hello | head -2000", 10, 20, CancellationToken::new())
            .await
            .unwrap();
        assert!(out.truncated);
        assert!(out.output_tokens > 20);
    }

    #[tokio::test]
    async fn cancel_stops_the_process() {
        let dir = tempfile::tempdir().unwrap();
        let token = CancellationToken::new();
        let t2 = token.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(150)).await;
            t2.cancel();
        });
        let err = execute(dir.path(), "sleep 5", 30, 100, token).await.unwrap_err();
        assert!(matches!(err, LoomError::Interrupted(_)));
    }
}
