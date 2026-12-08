//! Loom Desktop — native shell around the Loom CLI.
//!
//! The desktop app is deliberately a thin, honest wrapper: every fact it shows
//! comes from running `loom` with its machine-readable contract. There is no
//! second source of truth, and no HTTP layer to keep in sync.
//!
//! Two bridges:
//!   * `run_loom`   — one-shot command, returns stdout/stderr/exit code.
//!   * `start_run`  — long-running command; stdout/stderr lines are emitted as
//!                    Tauri events so the UI can render the stream live.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Mutex;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Emitter, Manager, State};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::Command;

/// Live runs, keyed by the correlation id the UI supplies.
#[derive(Default)]
struct Runs(Mutex<HashMap<String, u32>>);

#[derive(Debug, Deserialize)]
struct CommandRequest {
    repo: String,
    bin: Option<String>,
    args: Vec<String>,
    env: Option<HashMap<String, String>>,
    timeout_ms: Option<u64>,
}

#[derive(Debug, Serialize)]
struct CommandResult {
    code: i32,
    stdout: String,
    stderr: String,
    bin: String,
}

#[derive(Debug, Deserialize)]
struct RunRequest {
    repo: String,
    bin: Option<String>,
    args: Vec<String>,
    env: Option<HashMap<String, String>>,
    run_id: String,
}

#[derive(Debug, Clone, Serialize)]
struct LineEvent {
    run_id: String,
    stream: &'static str,
    line: String,
}

#[derive(Debug, Clone, Serialize)]
struct ExitEvent {
    run_id: String,
    code: Option<i32>,
}

fn find_on_path(name: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path) {
        let candidate = dir.join(name);
        if candidate.is_file() {
            return Some(candidate);
        }
        #[cfg(windows)]
        {
            let candidate = dir.join(format!("{name}.exe"));
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    None
}

/// Pick the binary: explicit override → release build in the repo → debug build
/// in the repo → `loom` on PATH. The UI shows the resolved path.
fn resolve_bin(repo: &str, explicit: Option<&str>) -> Result<PathBuf, String> {
    if let Some(bin) = explicit.map(str::trim).filter(|b| !b.is_empty()) {
        let candidate = PathBuf::from(bin);
        if candidate.is_file() {
            return Ok(candidate);
        }
        return Err(format!("指定的二进制不存在：{}", candidate.display()));
    }
    let base = Path::new(repo);
    for rel in ["target/release/loom", "target/debug/loom"] {
        let candidate = base.join(rel);
        if candidate.is_file() {
            return Ok(candidate);
        }
    }
    find_on_path("loom").ok_or_else(|| {
        format!(
            "未找到 loom：{} 下没有 target/release/loom 或 target/debug/loom，PATH 里也没有",
            base.display()
        )
    })
}

fn build_command(request: &CommandRequest, bin: &Path) -> Command {
    let mut cmd = Command::new(bin);
    cmd.args(&request.args)
        .current_dir(&request.repo)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    if let Some(env) = &request.env {
        cmd.envs(env);
    }
    cmd
}

#[tauri::command]
fn app_version() -> String {
    env!("CARGO_PKG_VERSION").to_string()
}

/// Resolve (and report) the binary that would run for a repository.
#[tauri::command]
fn detect_loom(repo: String, bin: Option<String>) -> Result<String, String> {
    resolve_bin(&repo, bin.as_deref()).map(|path| path.display().to_string())
}

#[tauri::command]
async fn run_loom(request: CommandRequest) -> Result<CommandResult, String> {
    if request.repo.trim().is_empty() {
        return Err("仓库路径为空：先在设置里选择仓库".into());
    }
    let bin = resolve_bin(&request.repo, request.bin.as_deref())?;
    let mut cmd = build_command(&request, &bin);
    let child = cmd
        .spawn()
        .map_err(|e| format!("无法启动 {}：{e}", bin.display()))?;

    let timeout = Duration::from_millis(request.timeout_ms.unwrap_or(180_000));
    let output = match tokio::time::timeout(timeout, child.wait_with_output()).await {
        Ok(Ok(output)) => output,
        Ok(Err(e)) => return Err(format!("执行失败：{e}")),
        Err(_) => {
            return Err(format!(
                "命令超时（{} 秒）：{}",
                timeout.as_secs(),
                request.args.join(" ")
            ))
        }
    };

    Ok(CommandResult {
        code: output.status.code().unwrap_or(-1),
        stdout: String::from_utf8_lossy(&output.stdout).to_string(),
        stderr: String::from_utf8_lossy(&output.stderr).to_string(),
        bin: bin.display().to_string(),
    })
}

#[tauri::command]
async fn start_run(
    app: AppHandle,
    runs: State<'_, Runs>,
    request: RunRequest,
) -> Result<String, String> {
    if request.repo.trim().is_empty() {
        return Err("仓库路径为空：先在设置里选择仓库".into());
    }
    let bin = resolve_bin(&request.repo, request.bin.as_deref())?;
    let mut cmd = Command::new(&bin);
    cmd.args(&request.args)
        .current_dir(&request.repo)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    if let Some(env) = &request.env {
        cmd.envs(env);
    }

    let mut child = cmd
        .spawn()
        .map_err(|e| format!("无法启动 {}：{e}", bin.display()))?;
    let run_id = request.run_id.clone();

    if let Some(pid) = child.id() {
        runs.0.lock().unwrap().insert(run_id.clone(), pid);
    }

    let stdout = child.stdout.take().ok_or("无法读取子进程 stdout")?;
    let stderr = child.stderr.take().ok_or("无法读取子进程 stderr")?;

    // stdout: the JSONL protocol — emit line by line, already flushed by loom.
    let app_out = app.clone();
    let id_out = run_id.clone();
    let out_task = tokio::spawn(async move {
        let mut lines = BufReader::new(stdout).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            let _ = app_out.emit(
                "loom://line",
                LineEvent { run_id: id_out.clone(), stream: "stdout", line },
            );
        }
    });

    // stderr: human notes/prompts. The UI keeps them separate so JSON stays clean.
    let app_err = app.clone();
    let id_err = run_id.clone();
    let err_task = tokio::spawn(async move {
        let mut lines = BufReader::new(stderr).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            let _ = app_err.emit(
                "loom://line",
                LineEvent { run_id: id_err.clone(), stream: "stderr", line },
            );
        }
    });

    let app_done = app.clone();
    let id_done = run_id.clone();
    tokio::spawn(async move {
        let status = child.wait().await;
        // Drain both pipes first: the UI may treat `exit` as "final line has
        // arrived", and the `result` payload is the last thing loom prints.
        let _ = out_task.await;
        let _ = err_task.await;
        let code = status.ok().and_then(|s| s.code());
        if let Some(state) = app_done.try_state::<Runs>() {
            state.0.lock().unwrap().remove(&id_done);
        }
        let _ = app_done.emit("loom://exit", ExitEvent { run_id: id_done, code });
    });

    Ok(run_id)
}

/// Graceful interrupt: SIGINT lets loom cancel, roll back and print a result.
#[tauri::command]
fn cancel_run(runs: State<'_, Runs>, run_id: String) -> Result<(), String> {
    let pid = runs.0.lock().unwrap().get(&run_id).copied();
    let Some(pid) = pid else { return Ok(()) };

    #[cfg(unix)]
    {
        std::process::Command::new("kill")
            .args(["-INT", &pid.to_string()])
            .status()
            .map_err(|e| format!("发送中断失败：{e}"))?;
    }
    #[cfg(windows)]
    {
        std::process::Command::new("taskkill")
            .args(["/PID", &pid.to_string(), "/T"])
            .status()
            .map_err(|e| format!("结束进程失败：{e}"))?;
    }
    Ok(())
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .manage(Runs::default())
        .invoke_handler(tauri::generate_handler![
            app_version,
            detect_loom,
            run_loom,
            start_run,
            cancel_run
        ])
        .run(tauri::generate_context!())
        .expect("error while running loom desktop");
}
