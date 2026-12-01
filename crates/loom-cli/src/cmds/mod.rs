//! Command implementations.
//!
//! Each module owns one surface area. They all receive a built [`Ctx`] except
//! the acceptance verifier, which deliberately reads only the repository — a
//! report must be verifiable without a working backend.

pub mod accept;
pub mod admin;
pub mod index;
pub mod memory;
pub mod session;

use loom_core::{exit, LoomResult};

use crate::cli::{Cli, Cmd, ConfigCmd, SessionsCmd};
use crate::ctx::Ctx;

pub async fn dispatch(cli: Cli) -> LoomResult<i32> {
    let opts = cli.options();

    match cli.cmd {
        Cmd::Ask(a) => session::ask(Ctx::build(opts)?, a).await,
        Cmd::Plan(a) => session::plan(Ctx::build(opts)?, a).await,
        Cmd::Run(a) => session::run(Ctx::build(opts)?, a).await,
        Cmd::Resume(a) => session::resume(Ctx::build(opts)?, a).await,
        Cmd::Sessions(a) => match a.cmd {
            Some(SessionsCmd::Show { id, events }) => {
                session::sessions_show(Ctx::build(opts)?, &id, events)
            }
            Some(SessionsCmd::Delete { id }) => session::sessions_delete(Ctx::build(opts)?, &id),
            Some(SessionsCmd::Rename { id, name }) => {
                session::sessions_rename(Ctx::build(opts)?, &id, &name)
            }
            Some(SessionsCmd::List { all }) => session::sessions_list(Ctx::build(opts)?, all),
            None => session::sessions_list(Ctx::build(opts)?, false),
        },
        Cmd::Index(a) => index::index(Ctx::build(opts)?, a).await,
        Cmd::Search(a) => index::search(Ctx::build(opts)?, a).await,
        Cmd::Memory(a) => memory::run(Ctx::build(opts)?, a),
        Cmd::Trust(a) => admin::trust(Ctx::build(opts)?, a),
        Cmd::Cost(a) => admin::cost(Ctx::build(opts)?, a),
        Cmd::Doctor(a) => admin::doctor(Ctx::build(opts)?, a).await,
        Cmd::Config(a) => match a.cmd {
            ConfigCmd::Show => admin::config_show(Ctx::build(opts)?),
            ConfigCmd::Explain { key } => admin::config_explain(Ctx::build(opts)?, &key),
        },
        Cmd::Accept(a) => accept::run(opts, a).await,
    }
    .map(|code| {
        debug_assert!(matches!(code, 0 | 1 | 2 | 3 | 4));
        code
    })
}

/// Map a step outcome to the exit code contract (FR-11).
pub fn exit_code_for(failed: Option<&loom_exec::StepOutcome>) -> i32 {
    use loom_exec::StepStatus::*;
    match failed.map(|o| o.status) {
        None => exit::OK,
        Some(Denied) => exit::PERMISSION,
        Some(BudgetStopped) => exit::BUDGET,
        Some(Interrupted) => exit::INTERRUPTED,
        Some(_) => exit::FAIL,
    }
}
