//! Dummy stdio MCP server: `mcp-dummy [profile]`. Used by the supervisor tests.
fn main() -> std::io::Result<()> {
    let profile = std::env::args().nth(1).unwrap_or_else(|| "echo".into());
    skillbridge::mcp_bus::sim_server::run(&profile)
}
