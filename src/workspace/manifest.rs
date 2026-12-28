//! `workspace.toml` schema.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Manifest {
    pub workspace: WorkspaceMeta,
    #[serde(default)]
    pub helpers: Vec<HelperRef>,
    #[serde(default)]
    pub apps: Vec<AppConfig>,
    #[serde(default)]
    pub memory: Vec<MemoryRef>,
    #[serde(default)]
    pub settings: Settings,
    /// Present for repo / shared cartridges: where it came from, preview, sync state.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cartridge: Option<crate::cartridge::CartridgeMeta>,
    /// Opt-in temporary sandbox sessions (see `crate::sandbox`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sandbox: Option<crate::sandbox::SandboxSpec>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct WorkspaceMeta {
    pub name: String,
    pub slug: String,
    #[serde(default)]
    pub description: String,
    #[serde(default = "default_icon")]
    pub icon: String,
    #[serde(default)]
    pub boot_prompt: Option<String>,
}

fn default_icon() -> String {
    "box".into()
}

/// A helper is a small tool definition living in `helpers/<file>.toml`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct HelperRef {
    pub name: String,
    pub file: String,
    #[serde(default = "default_icon")]
    pub icon: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct HelperDef {
    pub name: String,
    #[serde(default)]
    pub description: String,
    /// Which MCP app (by name) this helper calls, if any.
    #[serde(default)]
    pub app: Option<String>,
    #[serde(default)]
    pub tool: Option<String>,
    #[serde(default)]
    pub params: toml::Table,
}

/// An MCP server the workspace connects over stdio.
///
/// `command = "builtin"` runs the bundled simulated MCP server (the app
/// binary itself in `--mcp-sim <profile>` mode), so seed cartridges work on a
/// fresh machine with nothing else installed.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct AppConfig {
    pub name: String,
    pub command: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub env: std::collections::BTreeMap<String, String>,
    #[serde(default = "default_icon")]
    pub icon: String,
    /// Word shown next to the app when it is up ("Active", "Ready", "Connected").
    #[serde(default = "default_ready_label")]
    pub ready_label: String,
    #[serde(default = "yes")]
    pub autostart: bool,
}

fn default_ready_label() -> String {
    "Connected".into()
}
fn yes() -> bool {
    true
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct MemoryRef {
    pub name: String,
    /// Path relative to the workspace's `state/` directory.
    pub path: String,
    #[serde(default = "default_icon")]
    pub icon: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Settings {
    #[serde(default = "default_model")]
    pub default_model: String,
    #[serde(default = "default_limit")]
    pub token_limit: u64,
    /// Playbook ids listed first in the explorer, in this order.
    #[serde(default)]
    pub pinned_playbooks: Vec<String>,
}

impl Default for Settings {
    fn default() -> Self {
        Self { default_model: default_model(), token_limit: default_limit(), pinned_playbooks: vec![] }
    }
}

fn default_model() -> String {
    "claude".into()
}
fn default_limit() -> u64 {
    200_000
}
