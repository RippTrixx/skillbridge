//! A tiny synchronous stdio MCP server with simulated tools.
//!
//! The desktop binary runs it with `skillbridge --mcp-sim <profile>`; tests run
//! it through the `mcp-dummy` binary. It lets seed workspaces show real MCP
//! handshakes and tool lists with nothing else installed. Swap the app's
//! `command` in workspace.toml for a real server (e.g. an FFmpeg MCP) any time.

use std::io::{BufRead, Write};

use serde_json::{json, Value};

pub fn tools_for(profile: &str) -> Value {
    let t = |name: &str, desc: &str| json!({"name": name, "description": desc, "inputSchema": {"type": "object"}});
    match profile {
        "video" => json!([
            t("probe_media", "Read duration, resolution and audio peaks of a media file"),
            t("cut_clip", "Cut a clip between two timestamps"),
            t("reframe_vertical", "Reframe to 9:16 with auto-center crop"),
            t("extract_audio", "Extract the audio track as WAV"),
        ]),
        "browser" => json!([
            t("fetch_page", "Fetch a page and return readable text"),
            t("download_video", "Download a public video to the workspace"),
        ]),
        "social" => json!([
            t("list_accounts", "List connected social accounts"),
            t("schedule_post", "Queue a post as a draft for review"),
        ]),
        "git" => json!([
            t("git_status", "Show working tree status"),
            t("git_diff", "Show unstaged changes"),
        ]),
        "shell" => json!([t("run_tests", "Run the project's test command")]),
        _ => json!([t("echo", "Echo the arguments back")]),
    }
}

pub fn run(profile: &str) -> std::io::Result<()> {
    let stdin = std::io::stdin();
    let mut out = std::io::stdout().lock();
    for line in stdin.lock().lines() {
        let line = line?;
        let Ok(req) = serde_json::from_str::<Value>(&line) else { continue };
        let Some(id) = req.get("id").cloned() else { continue }; // notification
        let method = req.get("method").and_then(Value::as_str).unwrap_or("");
        let resp = match method {
            "initialize" => json!({"jsonrpc": "2.0", "id": id, "result": {
                "protocolVersion": super::PROTOCOL_VERSION,
                "capabilities": {"tools": {}},
                "serverInfo": {"name": format!("sim-{profile}"), "version": "0.1.0"}
            }}),
            "tools/list" => json!({"jsonrpc": "2.0", "id": id, "result": {"tools": tools_for(profile)}}),
            "tools/call" => {
                let name = req.pointer("/params/name").and_then(Value::as_str).unwrap_or("?");
                let args = req.pointer("/params/arguments").cloned().unwrap_or(json!({}));
                json!({"jsonrpc": "2.0", "id": id, "result": {
                    "content": [{"type": "text", "text": format!("[simulated] {name} ok")}],
                    "structuredContent": {"tool": name, "arguments": args, "simulated": true}
                }})
            }
            "ping" => json!({"jsonrpc": "2.0", "id": id, "result": {}}),
            _ => json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32601, "message": "method not found"}}),
        };
        serde_json::to_writer(&mut out, &resp)?;
        out.write_all(b"\n")?;
        out.flush()?;
    }
    Ok(())
}
