//! Loom agent (chapter 3.5-3.7).
//!
//! * [`worker`] — the model/tool loop for one step; implements
//!   `loom_exec::StepWorker`.
//! * [`session`] — assembles context, answers questions, drafts plans and runs
//!   a confirmed plan through the execution kernel.
//! * [`subagent`] — the envelope-only boundary (FR-32..FR-37). A child's
//!   messages, tool output and reasoning never cross it.
//! * [`cancel`] — the token tree that makes cancellation reach every child and
//!   subprocess (FR-36).
//! * [`recovery`] — torn-event repair, transaction rollback and resume progress
//!   (FR-43, FR-44, FR-46).

pub mod comm;
pub mod hooks;
pub mod mock;

pub mod cancel;
pub mod recovery;
pub mod session;
pub mod subagent;
pub mod worker;

pub use cancel::CancelTree;
pub use recovery::{recover_session, RecoveryReport};
pub use session::{Agent, AgentConfig, AskReply};
pub use subagent::{
    ChildAgent, SubagentHost, SubagentLimits, SubagentRequest, SubagentResult,
};
pub use comm::{AgentEndpoint, AgentMessage, MessageBus, MsgKind};
pub use hooks::{Hook, HookContext, HookKind, HookRegistry, HookResult};
pub use worker::{AgentWorker, EventSink};
