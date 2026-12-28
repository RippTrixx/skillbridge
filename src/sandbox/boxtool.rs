//! Agent tools (SKILLBRIDGE_P2_TOOLS): the `box_exec` MCP server one Claude
//! Code session per mining batch talks to, at `POST /mcp-box/<token>` on
//! SkillBridge's own server (loopback only).
//!
//! A batch opens a random 256-bit token tied to ONE box; the box id comes
//! from this registry, never from tool arguments. The token closes when the
//! batch ends (a drop guard, so every exit path closes it); a closed or
//! unknown token is a 404. Two tools, exactly:
//! - `box_exec {command}`: runs in that box through `SandboxManager::exec`,
//!   the same call, cap (120 s, 64 KB) and network policy as a v1 step.
//! - `verify_check {skill}`: SkillBridge's own pre-checks and the skill's
//!   verify.sh, run from the host in that box. Advisory: it never writes
//!   SKILL.md, verify.log or any status (only the verify run after the
//!   batch does).
//!
//! Nothing here touches the host filesystem beyond reading the batch's own
//! /out skill folder for verify_check.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock};

use serde_json::{json, Value};

use super::coop::Turn;
use super::SandboxManager;

/// After this many "box stopped answering" errors the token closes.
const MAX_BOX_ERRORS: usize = 2;

/// What one batch's token may reach.
pub struct BoxCtx {
    pub sandbox: Arc<SandboxManager>,
    pub box_id: String,
    pub slug: String,
    /// The batch box's /out/skills on the host (verify_check reads it).
    pub out_skills: PathBuf,
    /// Most tool calls this batch may make (the lens step budget).
    pub max_calls: usize,
}

struct Entry {
    ctx: BoxCtx,
    turns: Arc<std::sync::Mutex<Vec<Turn>>>,
    box_errors: AtomicUsize,
    dead: Arc<AtomicBool>,
    /// Skills whose latest verify_check passed, with the fingerprint of
    /// their files at that check (fail loud keeps only these).
    proved: Arc<std::sync::Mutex<HashMap<String, u64>>>,
    /// One call at a time per box (a verify's fence must not kill a
    /// parallel command).
    lock: tokio::sync::Mutex<()>,
}

static REG: LazyLock<std::sync::Mutex<HashMap<String, Arc<Entry>>>> = LazyLock::new(|| std::sync::Mutex::new(HashMap::new()));
/// The base URL Claude Code reaches this server on (`http://127.0.0.1:<port>`).
/// Set only by the headless server at startup; None (desktop, tests, a
/// public-only bind) means tools mode can't run and batches use v1.
static SERVED: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);

pub fn set_served(base: Option<String>) {
    if let Ok(mut s) = SERVED.lock() {
        *s = base;
    }
}

pub fn served_base() -> Option<String> {
    SERVED.lock().ok().and_then(|s| s.clone())
}

/// The loopback URL for a bind address: 127.0.0.1 / ::1 / 0.0.0.0 / :: are
/// reachable on loopback; a specific other address is not (None).
pub fn base_for_bind(bind: std::net::SocketAddr) -> Option<String> {
    let ip = bind.ip();
    if ip.is_loopback() || ip.is_unspecified() {
        Some(format!("http://127.0.0.1:{}", bind.port()))
    } else {
        None
    }
}

fn random_token() -> String {
    let mut b = [0u8; 32];
    let ok = std::fs::File::open("/dev/urandom").and_then(|mut f| std::io::Read::read_exact(&mut f, &mut b)).is_ok();
    if !ok {
        use std::hash::{BuildHasher, Hasher};
        for (i, chunk) in b.chunks_mut(8).enumerate() {
            let mut h = std::collections::hash_map::RandomState::new().build_hasher();
            h.write_usize(i);
            h.write_u128(std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0));
            chunk.copy_from_slice(&h.finish().to_le_bytes());
        }
    }
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// The batch's handle on its token. Dropping it closes the token.
pub struct BoxToken {
    token: String,
    turns: Arc<std::sync::Mutex<Vec<Turn>>>,
    dead: Arc<AtomicBool>,
    proved: Arc<std::sync::Mutex<HashMap<String, u64>>>,
}

impl BoxToken {
    pub fn token(&self) -> &str {
        &self.token
    }
    pub fn url(&self, base: &str) -> String {
        format!("{}/mcp-box/{}", base.trim_end_matches('/'), self.token)
    }
    /// Every tool call so far, as v1 history turns.
    pub fn turns(&self) -> Vec<Turn> {
        self.turns.lock().map(|t| t.clone()).unwrap_or_default()
    }
    pub fn calls(&self) -> usize {
        self.turns.lock().map(|t| t.len()).unwrap_or(0)
    }
    /// The box stopped answering (the token closed itself).
    pub fn dead(&self) -> bool {
        self.dead.load(Ordering::SeqCst)
    }
    /// Skills whose latest verify_check in this session passed, each with
    /// the fingerprint of its files at that check (`skill_fingerprint`).
    pub fn proved(&self) -> HashMap<String, u64> {
        self.proved.lock().map(|p| p.clone()).unwrap_or_default()
    }
}

/// A fingerprint of the files that decide a skill's proof (SKILL.md,
/// scripts/verify.sh, scripts/run.sh), so a skill changed after its passing
/// verify_check no longer counts as proved.
pub fn skill_fingerprint(dir: &std::path::Path) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    for f in ["SKILL.md", "scripts/verify.sh", "scripts/run.sh"] {
        f.hash(&mut h);
        std::fs::read(dir.join(f)).ok().hash(&mut h);
    }
    h.finish()
}

impl Drop for BoxToken {
    fn drop(&mut self) {
        close(&self.token);
    }
}

pub fn open(ctx: BoxCtx) -> BoxToken {
    let token = random_token();
    let turns = Arc::new(std::sync::Mutex::new(vec![]));
    let dead = Arc::new(AtomicBool::new(false));
    let proved = Arc::new(std::sync::Mutex::new(HashMap::new()));
    let e = Arc::new(Entry { ctx, turns: turns.clone(), box_errors: AtomicUsize::new(0), dead: dead.clone(), proved: proved.clone(), lock: tokio::sync::Mutex::new(()) });
    if let Ok(mut r) = REG.lock() {
        r.insert(token.clone(), e);
    }
    BoxToken { token, turns, dead, proved }
}

pub fn close(token: &str) {
    if let Ok(mut r) = REG.lock() {
        r.remove(token);
    }
}

pub fn is_open(token: &str) -> bool {
    REG.lock().map(|r| r.contains_key(token)).unwrap_or(false)
}

fn entry(token: &str) -> Option<Arc<Entry>> {
    REG.lock().ok().and_then(|r| r.get(token).cloned())
}

/// What the HTTP route answers.
#[derive(Debug, PartialEq)]
pub enum Reply {
    /// 404: unknown or closed token.
    NotFound,
    /// 403: not a loopback peer.
    Forbidden,
    /// 202: only notifications.
    Accepted,
    /// 400: not JSON.
    BadRequest(Value),
    /// 200 with this body.
    Json(Value),
}

fn rpc_ok(id: &Value, result: Value) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "result": result })
}

fn rpc_err(id: &Value, code: i64, msg: impl Into<String>) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": msg.into() } })
}

fn text_result(id: &Value, text: String, is_error: bool) -> Value {
    rpc_ok(id, json!({ "content": [{ "type": "text", "text": text }], "isError": is_error }))
}

/// The two tools, exactly.
pub fn tool_list() -> Value {
    json!([
        {
            "name": "box_exec",
            "title": "Run a command in the mining box",
            "description": "Runs one shell command with `sh -c` inside this batch's mining box (working dir /cartridge, write skills to /out/skills). Max 120 s; non-interactive. Returns `exit <code>` and the output, clipped head and tail. The helpers mine-cmd and find-fixture are on PATH.",
            "inputSchema": { "type": "object", "properties": { "command": { "type": "string", "description": "the shell command" } }, "required": ["command"], "additionalProperties": false }
        },
        {
            "name": "verify_check",
            "title": "Check a skill the way SkillBridge proves it",
            "description": "Runs SkillBridge's own pre-checks on /out/skills/<skill> and then its scripts/verify.sh in this box, and returns pass/fail, the exit code, the last lines and the exact reason prove would give. Advisory: it never writes SKILL.md or a status; SkillBridge's verify run after the batch is what counts.",
            "inputSchema": { "type": "object", "properties": { "skill": { "type": "string", "description": "the skill folder name under /out/skills" } }, "required": ["skill"], "additionalProperties": false }
        }
    ])
}

/// A skill folder name verify_check accepts (one plain path segment).
pub fn skill_arg_ok(n: &str) -> bool {
    !n.is_empty() && n.len() <= 128 && !n.starts_with('.') && n.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.')
}

/// The command box_exec runs: helpers on PATH, then the model's command.
pub fn wrap_command(slug: &str, command: &str) -> String {
    let slug: String = slug.chars().filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_').collect();
    format!("export PATH={}:$PATH SB_SLUG={slug}; {command}", super::helpers::BOX_HELPERS)
}

/// One HTTP POST to /mcp-box/<token>. `loopback`: the peer's address is a
/// loopback one.
pub async fn handle(token: &str, loopback: bool, body: &[u8]) -> Reply {
    if !loopback {
        return Reply::Forbidden;
    }
    let Some(e) = entry(token) else { return Reply::NotFound };
    let msg: Value = match serde_json::from_slice(body) {
        Ok(v) => v,
        Err(err) => return Reply::BadRequest(json!({ "jsonrpc": "2.0", "id": null, "error": { "code": -32700, "message": format!("parse error: {err}") } })),
    };
    let msgs: Vec<Value> = match &msg {
        Value::Array(a) => a.clone(),
        m => vec![m.clone()],
    };
    let mut out = vec![];
    for m in &msgs {
        if let Some(r) = handle_one(&e, token, m).await {
            out.push(r);
        }
    }
    if out.is_empty() {
        return Reply::Accepted;
    }
    Reply::Json(if msg.is_array() { Value::Array(out) } else { out.remove(0) })
}

async fn handle_one(e: &Arc<Entry>, token: &str, msg: &Value) -> Option<Value> {
    let id = msg.get("id").cloned().filter(|v| !v.is_null())?;
    let method = msg.get("method").and_then(Value::as_str).unwrap_or("");
    if msg.get("jsonrpc").and_then(Value::as_str) != Some("2.0") || method.is_empty() {
        return Some(rpc_err(&id, -32600, "not a JSON-RPC 2.0 request"));
    }
    let params = msg.get("params").cloned().unwrap_or(Value::Null);
    match method {
        "initialize" => {
            let asked = params.get("protocolVersion").and_then(Value::as_str).unwrap_or(super::gateway::PROTOCOL);
            let v = if super::gateway::PROTOCOLS.contains(&asked) { asked } else { super::gateway::PROTOCOL };
            Some(rpc_ok(
                &id,
                json!({
                    "protocolVersion": v,
                    "capabilities": { "tools": { "listChanged": false } },
                    "serverInfo": { "name": "skillbridge", "title": "SkillBridge mining box", "version": env!("CARGO_PKG_VERSION") },
                    "instructions": "SkillBridge mining box. box_exec runs commands in this batch's mining box; verify_check checks a skill the way SkillBridge proves it.",
                }),
            ))
        }
        "ping" => Some(rpc_ok(&id, json!({}))),
        "tools/list" => Some(rpc_ok(&id, json!({ "tools": tool_list() }))),
        "tools/call" => {
            let name = params.get("name").and_then(Value::as_str).unwrap_or("");
            let args = params.get("arguments").cloned().unwrap_or_else(|| json!({}));
            match name {
                "box_exec" => {
                    let Some(command) = args.get("command").and_then(Value::as_str).map(str::to_string).filter(|c| !c.trim().is_empty()) else {
                        return Some(rpc_err(&id, -32602, "box_exec needs `command`"));
                    };
                    Some(box_exec(e, token, &id, command).await)
                }
                "verify_check" => {
                    let skill = args.get("skill").and_then(Value::as_str).unwrap_or("").trim().to_string();
                    if !skill_arg_ok(&skill) {
                        return Some(rpc_err(&id, -32602, "verify_check needs `skill`: one folder name under /out/skills"));
                    }
                    Some(verify_check(e, token, &id, skill).await)
                }
                _ => Some(rpc_err(&id, -32602, format!("unknown tool `{name}`"))),
            }
        }
        _ => Some(rpc_err(&id, -32601, format!("method `{method}` not supported"))),
    }
}

fn budget_left(e: &Entry) -> bool {
    e.turns.lock().map(|t| t.len()).unwrap_or(usize::MAX) < e.ctx.max_calls
}

const BUDGET_SPENT: &str = "SkillBridge's step budget for this batch is used up. Stop calling tools and reply now with the final JSON ({\"say\": \"<tally>\", \"done\": true}).";

async fn box_exec(e: &Arc<Entry>, token: &str, id: &Value, command: String) -> Value {
    let _one = e.lock.lock().await;
    if !is_open(token) {
        return text_result(id, "this batch has ended".into(), true);
    }
    if !budget_left(e) {
        return text_result(id, BUDGET_SPENT.into(), true);
    }
    let full = wrap_command(&e.ctx.slug, &command);
    let r = crate::agent_events::scope(crate::agent_events::Actor::P2, e.ctx.sandbox.exec(&e.ctx.box_id, &full)).await;
    match r {
        Ok(x) => {
            let text = super::coop::exec_for_model(x.code, &x.output, x.timed_out);
            if let Ok(mut t) = e.turns.lock() {
                t.push(Turn { command, output: x.output, code: x.code, note: None });
            }
            text_result(id, text, false)
        }
        Err(err) => {
            let n = e.box_errors.fetch_add(1, Ordering::SeqCst) + 1;
            if let Ok(mut t) = e.turns.lock() {
                t.push(Turn { command, output: format!("box stopped answering: {err}"), code: None, note: None });
            }
            if n >= MAX_BOX_ERRORS {
                e.dead.store(true, Ordering::SeqCst);
                close(token);
            }
            text_result(id, format!("box stopped answering: {err}"), true)
        }
    }
}

async fn verify_check(e: &Arc<Entry>, token: &str, id: &Value, skill: String) -> Value {
    let _one = e.lock.lock().await;
    if !is_open(token) {
        return text_result(id, "this batch has ended".into(), true);
    }
    if !budget_left(e) {
        return text_result(id, BUDGET_SPENT.into(), true);
    }
    let dir = e.ctx.out_skills.join(&skill);
    let text = if !dir.join("SKILL.md").is_file() {
        format!("no skill folder /out/skills/{skill} with a SKILL.md")
    } else {
        let c = crate::agent_events::scope(crate::agent_events::Actor::P2, super::miner::verify_check_for(&e.ctx.sandbox, &e.ctx.box_id, &dir)).await;
        if let Ok(mut p) = e.proved.lock() {
            if c.status == "pass" {
                p.insert(skill.clone(), skill_fingerprint(&dir));
            } else {
                p.remove(&skill);
            }
        }
        c.text()
    };
    if let Ok(mut t) = e.turns.lock() {
        t.push(Turn { command: format!("verify_check {skill}"), output: text.clone(), code: None, note: None });
    }
    text_result(id, text, false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bind_addresses_map_to_loopback_or_none() {
        assert_eq!(base_for_bind("127.0.0.1:8790".parse().unwrap()).as_deref(), Some("http://127.0.0.1:8790"));
        assert_eq!(base_for_bind("0.0.0.0:9000".parse().unwrap()).as_deref(), Some("http://127.0.0.1:9000"));
        assert_eq!(base_for_bind("[::1]:8790".parse().unwrap()).as_deref(), Some("http://127.0.0.1:8790"));
        assert_eq!(base_for_bind("10.1.2.3:8790".parse().unwrap()), None);
    }

    #[test]
    fn tokens_are_256_bit_and_distinct() {
        let a = random_token();
        let b = random_token();
        assert_eq!(a.len(), 64);
        assert!(a.chars().all(|c| c.is_ascii_hexdigit()));
        assert_ne!(a, b);
    }

    #[test]
    fn exactly_two_tools() {
        let t = tool_list();
        let names: Vec<&str> = t.as_array().unwrap().iter().map(|x| x["name"].as_str().unwrap()).collect();
        assert_eq!(names, vec!["box_exec", "verify_check"]);
    }

    #[test]
    fn skill_args_are_one_plain_segment() {
        assert!(skill_arg_ok("rea-inspect-pe"));
        for bad in ["", "../x", "a/b", ".hidden", "a b", "/etc"] {
            assert!(!skill_arg_ok(bad), "{bad}");
        }
    }

    #[test]
    fn helpers_go_on_path_and_the_slug_is_clean() {
        assert_eq!(wrap_command("rea", "ls"), "export PATH=/opt/sb-helpers:$PATH SB_SLUG=rea; ls");
        assert_eq!(wrap_command("re a;rm", "ls"), "export PATH=/opt/sb-helpers:$PATH SB_SLUG=rearm; ls");
    }

    #[tokio::test]
    async fn unknown_closed_and_remote_are_refused() {
        assert_eq!(handle("nope", true, b"{}").await, Reply::NotFound);
        let d = std::env::temp_dir().join(format!("dos-boxtool-refuse-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        let wm = crate::workspace::WorkspaceManager::new(&d).unwrap();
        let sb = SandboxManager::new(&wm, Arc::new(|_| {}));
        let tok = open(BoxCtx { sandbox: sb, box_id: "b1".into(), slug: "rea".into(), out_skills: std::env::temp_dir(), max_calls: 5 });
        let t = tok.token().to_string();
        assert_eq!(handle(&t, false, br#"{"jsonrpc":"2.0","id":1,"method":"tools/list"}"#).await, Reply::Forbidden);
        match handle(&t, true, br#"{"jsonrpc":"2.0","id":1,"method":"tools/list"}"#).await {
            Reply::Json(v) => assert_eq!(v["result"]["tools"].as_array().unwrap().len(), 2),
            r => panic!("{r:?}"),
        }
        match handle(&t, true, br#"{"jsonrpc":"2.0","id":2,"method":"initialize","params":{"protocolVersion":"2025-06-18","clientInfo":{"name":"claude-code"}}}"#).await {
            Reply::Json(v) => assert_eq!(v["result"]["protocolVersion"], "2025-06-18"),
            r => panic!("{r:?}"),
        }
        assert_eq!(handle(&t, true, br#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#).await, Reply::Accepted);
        assert!(matches!(handle(&t, true, b"not json").await, Reply::BadRequest(_)));
        assert!(tok.url("http://127.0.0.1:8790/").ends_with(&format!("/mcp-box/{t}")));
        drop(tok);
        assert_eq!(handle(&t, true, br#"{"jsonrpc":"2.0","id":1,"method":"tools/list"}"#).await, Reply::NotFound);
    }
}
