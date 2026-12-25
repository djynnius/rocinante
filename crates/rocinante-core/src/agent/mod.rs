#[allow(clippy::module_inception)]
mod agent;
pub mod ask;
pub mod checks;
pub mod decide;
pub mod events;
mod repeats;
pub mod subagent;

pub(crate) use agent::one_shot_call;
pub use agent::{
    Agent, AgentError, AgentSettings, Interrupter, ModeHandle, Summarizer, TurnResult,
};
