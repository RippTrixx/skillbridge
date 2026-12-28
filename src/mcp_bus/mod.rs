//! MCP bus: a supervisor that spawns the stdio MCP servers a workspace
//! declares, performs the `initialize` handshake and `tools/list`, routes
//! `tools/call`, and shuts everything down cleanly when the workspace is
//! unmounted.
//!
//! Transport is newline-delimited JSON-RPC 2.0 over the child's stdin/stdout,
//! per the MCP stdio spec. stderr is captured into the activity log.

pub mod sim_server;
mod supervisor;

pub use supervisor::{AppStatus, McpTool, Supervisor, SupervisorEvent};

pub const PROTOCOL_VERSION: &str = "2025-06-18";
