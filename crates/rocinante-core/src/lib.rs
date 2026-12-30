//! Rocinante core: agent loop, tools, permissions, sessions, context, skills.
//!
//! This crate is a pure library with an event-stream API. Frontends (REPL,
//! TUI, future HTTP server) talk to it over channels only — no terminal or
//! HTTP code lives here.

pub mod agent;
pub mod brainbox;
pub mod browser;
pub mod config;
pub mod context;
pub mod crew;
pub mod first_run;
pub mod interval;
pub mod lessons;
pub mod local_models;
pub mod loops;
pub mod lsp;
pub mod mcp;
pub mod outside;
pub mod permissions;
pub mod prompt;
pub mod provider_factory;
pub mod ram;
pub mod scheduler;
pub mod scrutiny;
pub mod selfupdate;
pub mod session;
pub mod skills;
pub mod state;
pub mod systemone;
pub mod toolbox;
pub mod tools;
pub mod wake;
