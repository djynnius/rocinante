#[allow(clippy::module_inception)]
mod agent;
pub mod ask;
pub mod checks;
pub mod decide;
pub mod events;
pub mod hooks;
mod repeats;
pub mod subagent;
pub mod write_gate;

pub(crate) use agent::one_shot_call;
pub use agent::{
    Agent, AgentError, AgentSettings, Interrupter, ModeHandle, Summarizer, TurnResult,
};
