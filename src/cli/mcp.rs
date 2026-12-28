//! `skillbridge serve`: the library over MCP on stdio (newline-delimited
//! JSON-RPC 2.0), for the user's own agent:
//!
//!   claude mcp add skillbridge -- skillbridge serve
//!
//! Three tools, proven skills only:
//! * `search` — ranked search by what the user asks, in their own words.
//! * `load`   — a skill's SKILL.md (its instructions), status, run usage and
//!   file list, or one of its files.
//! * `run`    — run a proven skill's `scripts/run.sh` in a fresh, throwaway
//!   box of its program (Podman or Docker) and return the output and files.
//!
//! Nothing here writes a skill: the editing rule (`guard`) is applied before
//! each call, so an edited skill stops being served until it is proved again.

use std::sync::Arc;

use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

use super::{guard, Paths};
use crate::sandbox::{gateway, miner, skillindex};
use crate::studio::Studio;

const PROTOCOLS: &[&str] = &["2025-06-18", "2025-03-26", "2024-11-05"];

fn ok(id: &Value, result: Value) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "result": result })
}

fn err(id: &Value, code: i64, msg: impl Into<String>) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": msg.into() } })
}

fn text(t: impl Into<String>, is_error: bool) -> Value {
    json!({ "content": [{ "type": "text", "text": t.into() }], "isError": is_error })
}

pub fn tool_list() -> Value {
    json!([
        {
            "name": "search",
            "title": "Search proven skills",
            "description": "Search the user's SkillBridge library of proven skills (each one verified by SkillBridge in a sandbox) by what the user wants to do, in their own words. Best match first. Returns skill, slug (the program), kind (dry: how to use the program; wet: a runnable job), description, the ask that matched and a 0-100 score. Then `load` a skill to read its instructions, or `run` it when it has a run command.",
            "inputSchema": { "type": "object", "properties": { "query": { "type": "string", "description": "what the user wants to do; empty lists the best-ranked skills" }, "limit": { "type": "integer", "description": "most results (default 10)" } } }
        },
        {
            "name": "load",
            "title": "Load a skill",
            "description": "A proven skill's SKILL.md (its instructions, in the open Agent Skills format), its status, its run usage when it has a runnable scripts/run.sh, and its file list. Pass `file` (a path from the list, e.g. scripts/run.sh) to read one file instead.",
            "inputSchema": { "type": "object", "properties": { "skill": { "type": "string" }, "file": { "type": "string", "description": "optional file inside the skill folder" } }, "required": ["skill"] }
        },
        {
            "name": "run",
            "title": "Run a proven skill",
            "description": "Run a proven skill's scripts/run.sh in a fresh, throwaway sandbox box of its program (the user's local Podman or Docker) and return its output and the files it wrote. `args` holds the run usage's inputs by name (see `load`); input files go in `files` as {\"name.ext\": \"<base64>\"} and an argument equal to a file name is replaced by its in-box path.",
            "inputSchema": { "type": "object", "properties": { "skill": { "type": "string" }, "args": { "type": "object", "description": "inputs of the skill's run usage, by name" }, "files": { "type": "object", "additionalProperties": { "type": "string" }, "description": "optional input files: {file name: base64 content}" } }, "required": ["skill"] }
        }
    ])
}

/// One JSON-RPC message in, at most one out (None for notifications).
pub async fn handle(paths: &Paths, studio: &tokio::sync::OnceCell<Arc<Studio>>, client: &mut String, msg: &Value) -> Option<Value> {
    let id = msg.get("id").cloned().filter(|v| !v.is_null())?;
    let method = msg.get("method").and_then(Value::as_str).unwrap_or("");
    if msg.get("jsonrpc").and_then(Value::as_str) != Some("2.0") || method.is_empty() {
        return Some(err(&id, -32600, "not a JSON-RPC 2.0 request"));
    }
    let params = msg.get("params").cloned().unwrap_or(Value::Null);
    let root = paths.cartridges.clone();
    match method {
        "initialize" => {
            if let Some(c) = params.pointer("/clientInfo/name").and_then(Value::as_str) {
                *client = c.chars().filter(|c| !c.is_control()).take(60).collect();
            }
            let asked = params.get("protocolVersion").and_then(Value::as_str).unwrap_or(PROTOCOLS[0]);
            let v = if PROTOCOLS.contains(&asked) { asked } else { PROTOCOLS[0] };
            guard::enforce(&root);
            let lib = miner::library(&root);
            let proven = lib.iter().filter(|k| k.status == "pass").count();
            Some(ok(
                &id,
                json!({
                    "protocolVersion": v,
                    "capabilities": { "tools": { "listChanged": false } },
                    "serverInfo": { "name": "skillbridge", "title": "SkillBridge", "version": env!("CARGO_PKG_VERSION") },
                    "instructions": format!("SkillBridge library with {proven} proven skill(s) ({} in all). Use `search` with the user's ask, `load` a skill to read how to do it, and `run` a skill with a run command to do it in a throwaway sandbox box.", lib.len()),
                }),
            ))
        }
        "ping" => Some(ok(&id, json!({}))),
        "tools/list" => Some(ok(&id, json!({ "tools": tool_list() }))),
        "tools/call" => {
            let name = params.get("name").and_then(Value::as_str).unwrap_or("");
            let a = params.get("arguments").cloned().unwrap_or(json!({}));
            guard::enforce(&root);
            let r = match name {
                "search" => {
                    let q = a.get("query").and_then(Value::as_str).unwrap_or("");
                    let limit = a.get("limit").and_then(Value::as_u64).unwrap_or(10).clamp(1, 50) as usize;
                    let hits = skillindex::search(&root, None, q, limit);
                    text(serde_json::to_string_pretty(&hits).unwrap_or_default(), false)
                }
                "load" => load(&root, &a),
                "run" => run(paths, studio, client, &a).await,
                other => return Some(err(&id, -32602, format!("unknown tool `{other}`"))),
            };
            Some(ok(&id, r))
        }
        other => Some(err(&id, -32601, format!("method `{other}` not found"))),
    }
}

fn proven(root: &std::path::Path, name: &str) -> Result<miner::MinedSkill, String> {
    let k = miner::library(root).into_iter().find(|k| k.name == name).ok_or(format!("no skill `{name}` in the library (use `search`)"))?;
    if k.status != "pass" {
        return Err(format!("`{name}` isn't proven here (status {}), so it isn't served; `skillbridge prove {name}` verifies it", k.status));
    }
    Ok(k)
}

fn load(root: &std::path::Path, a: &Value) -> Value {
    let name = a.get("skill").and_then(Value::as_str).unwrap_or("");
    let k = match proven(root, name) {
        Ok(k) => k,
        Err(e) => return text(e, true),
    };
    if let Some(rel) = a.get("file").and_then(Value::as_str).filter(|s| !s.is_empty()) {
        return match miner::skill_file(root, &k.name, rel) {
            Ok(f) => text(serde_json::to_string_pretty(&f).unwrap_or_default(), false),
            Err(e) => text(e.to_string(), true),
        };
    }
    let md = miner::read_skill(root, &k.slug, &k.name).unwrap_or_default();
    let files: Vec<String> = miner::skill_files(root, &k.name).unwrap_or_default().into_iter().map(|f| f.rel).collect();
    let head = json!({ "skill": k.name, "program": k.slug, "kind": k.kind, "status": "proven", "run": k.run, "wet": k.wet, "files": files });
    text(format!("{}\n\n{md}", serde_json::to_string_pretty(&head).unwrap_or_default()), false)
}

async fn run(paths: &Paths, studio: &tokio::sync::OnceCell<Arc<Studio>>, client: &str, a: &Value) -> Value {
    let root = &paths.cartridges;
    let name = a.get("skill").and_then(Value::as_str).unwrap_or("");
    let k = match proven(root, name) {
        Ok(k) => k,
        Err(e) => return text(e, true),
    };
    let Some(t) = gateway::tools(root, &k.slug).into_iter().find(|t| t.skill == k.name) else {
        return text(format!("`{}` has no proven run command: `load` it and follow its instructions instead", k.name), true);
    };
    let st = match studio.get_or_try_init(|| async { super::studio(paths) }).await {
        Ok(s) => s.clone(),
        Err(e) => return text(e.to_string(), true),
    };
    if st.manager.load(&k.slug).is_err() {
        return text(format!("the program `{}` isn't installed here, so its skills can't run; `skillbridge install <its package> --with-cartridge` or `skillbridge mine <its repo>` adds it", k.slug), true);
    }
    if let Err(e) = super::require_isolation(&st).await {
        return text(e, true);
    }
    let mut args = a.get("args").cloned().filter(Value::is_object).unwrap_or(json!({}));
    if let (Some(m), Some(f)) = (args.as_object_mut(), a.get("files")) {
        m.insert("files".into(), f.clone());
    }
    let out = gateway::run_tool(&st.sandbox, &st.manager, &k.slug, &t, &args, client).await;
    let body = json!({ "exit": out.exit, "files": out.files, "output": out.text });
    text(serde_json::to_string_pretty(&body).unwrap_or_default(), out.is_error)
}

/// Serve until stdin closes.
pub async fn serve(paths: &Paths) -> Result<(), String> {
    if !paths.library.join("skills").is_dir() {
        return Err(format!("no library at {}: run `skillbridge init` first", paths.library.display()));
    }
    let studio: tokio::sync::OnceCell<Arc<Studio>> = tokio::sync::OnceCell::new();
    let mut client = String::from("mcp-client");
    let mut lines = BufReader::new(tokio::io::stdin()).lines();
    let mut stdout = tokio::io::stdout();
    while let Some(line) = lines.next_line().await.map_err(|e| e.to_string())? {
        if line.trim().is_empty() {
            continue;
        }
        let reply = match serde_json::from_str::<Value>(&line) {
            Ok(Value::Array(batch)) => {
                let mut v = vec![];
                for m in &batch {
                    if let Some(r) = handle(paths, &studio, &mut client, m).await {
                        v.push(r);
                    }
                }
                (!v.is_empty()).then_some(Value::Array(v))
            }
            Ok(m) => handle(paths, &studio, &mut client, &m).await,
            Err(_) => Some(err(&Value::Null, -32700, "parse error")),
        };
        if let Some(r) = reply {
            let mut s = r.to_string();
            s.push('\n');
            stdout.write_all(s.as_bytes()).await.map_err(|e| e.to_string())?;
            stdout.flush().await.map_err(|e| e.to_string())?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn three_tools_with_schemas() {
        let t = tool_list();
        let names: Vec<&str> = t.as_array().unwrap().iter().map(|x| x["name"].as_str().unwrap()).collect();
        assert_eq!(names, vec!["search", "load", "run"]);
        assert!(t.as_array().unwrap().iter().all(|x| x["inputSchema"]["type"] == "object"));
    }
}
