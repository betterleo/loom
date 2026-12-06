//! `loom` — entry point.
//!
//! Exit codes are a contract (FR-11): 0 success, 1 failure, 2 interrupted,
//! 3 budget exceeded, 4 permission denied. Nothing here invents a fifth.

mod cli;
mod cmds;
mod ctx;
mod render;

use clap::Parser;
use loom_core::LoomError;

use cli::Cli;

#[tokio::main]
async fn main() {
    // NFR-06: clap prints the usage, then exits(2) and bypasses our error
    // path. Re-print the actionable next step before it does.
    let cli = match Cli::try_parse() {
        Ok(c) => c,
        Err(e) => {
            match e.kind() {
                clap::error::ErrorKind::MissingRequiredArgument
                | clap::error::ErrorKind::InvalidValue
                | clap::error::ErrorKind::ValueValidation
                | clap::error::ErrorKind::UnknownArgument => {
                    eprintln!("下一步：补齐缺少的参数（见上方用法），或运行 `loom doctor` 检查环境。");
                }
                _ => {}
            }
            e.exit();
        }
    };
    init_tracing(&cli);
    // FR-57: narrow the gate denominator to the promised set before any
    // coverage math runs. Idempotent; cheap (one OnceLock write).
    loom_accept::init();

    let code = match cmds::dispatch(cli).await {
        Ok(code) => code,
        Err(e) => {
            report_error(&e);
            e.exit_code()
        }
    };
    // clap exits itself (code 2) for argument errors before we get here, but
    // *any* non-zero exit leaves a concrete next step behind (FR-11 / NFR-06).
    if code != 0 {
        eprintln!("下一步：阅读上方错误信息；命令失败不代表仓库被改动（写盘前有检查点）。");
    }
    std::process::exit(code);
}

fn init_tracing(cli: &Cli) {
    use tracing_subscriber::EnvFilter;
    let default = if cli.quiet { "warn" } else { "error" };
    let filter = EnvFilter::try_from_env("LOOM_LOG")
        .unwrap_or_else(|_| EnvFilter::new(default));
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .without_time()
        .try_init();
}

/// NFR-06: every failure ends with an action the user can take.
fn report_error(e: &LoomError) {
    eprintln!("错误：{e}");
    let next = e.next_action();
    if !next.trim().is_empty() {
        eprintln!("下一步：{next}");
    }
}
