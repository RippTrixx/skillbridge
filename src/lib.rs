//! SkillBridge: mine a program into proven, sandboxed agent skills and serve
//! them to an agent over MCP. This crate is the engine behind the
//! `skillbridge` command-line tool.
//!
//! * [`cartridge`] — import a git repo or local folder as a cartridge.
//! * [`sandbox`]   — throwaway Docker/Podman boxes, the Miner (mine, verify,
//!   prove), the skill index and search, packages and the MCP skill gateway.
//! * [`kernel`]    — async loop, LLM router + providers, playbooks, budgets.
//! * [`mcp_bus`]   — supervisor for stdio JSON-RPC MCP servers.
//! * [`workspace`] — the cartridge manager (`<home>/cartridges/<slug>/`).
//! * [`state`]     — SQLite asset graph plus JSON checkpoints.
//! * [`cli`]       — the `skillbridge` commands (init, mine, prove, search,
//!   list, show, package, install, serve, doctor).

pub mod agent_events;
pub mod cartridge;
pub mod cli;
pub mod dispatch;
pub mod error;
pub mod kernel;
pub mod mcp_bus;
pub mod sandbox;
pub mod secrets;
pub mod state;
pub mod studio;
pub mod telemetry;
pub mod workspace;

pub use error::{Error, Result};
