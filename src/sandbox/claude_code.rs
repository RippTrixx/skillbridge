//! Player 2 on the player's own Claude plan, through the official Claude Code.
//!
//! Anthropic lets a person sign in to the unmodified Claude Code binary with
//! their own subscription, but not let other apps offer Claude sign-in or keep
//! Claude credentials. So SkillBridge never sees a token: it runs
//! `claude auth login` (Anthropic's own flow; Claude Code stores the login in
//! its own config dir) and asks P2's next step with `claude -p`, tools off, so
//! every command still runs in the box, not on the host.

use std::path::PathBuf;
use std::process::Stdio;
use std::sync::LazyLock;
use std::time::Duration;

use serde::Serialize;
use serde_json::Value;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::{Child, ChildStdin, Command};
use tokio::sync::Mutex;

use crate::error::Error;
use crate::Result;

const STEP_TIMEOUT_SECS: u64 = 180;

/// The `claude` binary: `SKILLBRIDGE_CLAUDE_BIN`, then `~/.local/bin/claude`
/// (the official installer's spot), then whatever `claude` is on PATH.
pub fn bin() -> Option<PathBuf> {
    if let Ok(p) = std::env::var("SKILLBRIDGE_CLAUDE_BIN") {
        let p = PathBuf::from(p);
        return p.exists().then_some(p);
    }
    if let Some(home) = std::env::var_os("HOME") {
        let p = PathBuf::from(home).join(".local/bin/claude");
        if p.exists() {
            return Some(p);
        }
    }
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path).map(|d| d.join("claude")).find(|p| p.exists())
}

#[derive(Debug, Clone, Serialize, Default, PartialEq)]
pub struct ClaudeStatus {
    pub installed: bool,
    pub version: String,
    pub signed_in: bool,
    /// claude.ai, oauth_token, api_key… as `claude auth status` reports it.
    pub method: String,
    /// True while a sign-in is waiting for the code from Anthropic's page.
    pub login_pending: bool,
}

/// Reads `claude auth status` (JSON).
pub fn parse_status(json: &str) -> (bool, String) {
    let v: Value = serde_json::from_str(json.trim()).unwrap_or(Value::Null);
    (
        v.get("loggedIn").and_then(Value::as_bool).unwrap_or(false),
        v.get("authMethod").and_then(Value::as_str).unwrap_or("none").to_string(),
    )
}

pub async fn status() -> ClaudeStatus {
    let pending = LOGIN.lock().await.is_some();
    let Some(b) = bin() else { return ClaudeStatus { login_pending: pending, ..Default::default() } };
    let ver = Command::new(&b).arg("--version").stdin(Stdio::null()).output().await.ok();
    let version = ver
        .map(|o| String::from_utf8_lossy(&o.stdout).split_whitespace().next().unwrap_or("").to_string())
        .unwrap_or_default();
    let st = Command::new(&b).args(["auth", "status"]).stdin(Stdio::null()).output().await.ok();
    let (signed_in, method) = st.map(|o| parse_status(&String::from_utf8_lossy(&o.stdout))).unwrap_or((false, "none".into()));
    ClaudeStatus { installed: true, version, signed_in, method, login_pending: pending }
}

pub async fn signed_in() -> bool {
    status().await.signed_in
}

/// Can the Strong tier answer right now? The run's OpenRouter backend when
/// one is on (per run, off by default), else Claude Code signed in.
/// A run pinned to OpenRouter whose backend went missing also counts as
/// ready, so the stage reaches `claude_refusal` and fails loud instead of
/// taking the router's model.
pub async fn model_ready() -> bool {
    super::openrouter::active().is_some() || super::openrouter::pinned() || signed_in().await
}

/// The model name the call log records for a Strong-tier call made through
/// this module: "claude-code", or the run's OpenRouter model when one is on
/// (the call went there, so the log says so).
pub fn strong_label() -> String {
    super::openrouter::active().map(|r| format!("openrouter {}", r.cfg.model)).unwrap_or_else(|| "claude-code".into())
}

/// A run on the OpenRouter backend: the same one-shot reply from OpenRouter.
async fn openrouter_ask(system: &str, prompt: &str, secs: u64) -> Option<Result<(String, String, Usage)>> {
    let r = super::openrouter::active()?;
    Some(r.ask(system, prompt, None, secs).await.map_err(|e| Error::Other(e.text())))
}

// ------------------------------------------------------------------ sign-in

struct Login {
    child: Child,
    stdin: ChildStdin,
    out: std::sync::Arc<std::sync::Mutex<String>>,
}

static LOGIN: LazyLock<Mutex<Option<Login>>> = LazyLock::new(|| Mutex::new(None));

/// Strips terminal escapes so the sign-in link can be read off the output.
pub fn strip_ansi(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut it = s.chars().peekable();
    while let Some(c) = it.next() {
        if c != '\u{1b}' {
            if c != '\r' {
                out.push(c);
            }
            continue;
        }
        match it.peek() {
            Some('[') => {
                it.next();
                for d in it.by_ref() {
                    if ('@'..='~').contains(&d) {
                        break;
                    }
                }
            }
            Some(']') => {
                // OSC (hyperlinks): ends at BEL or ESC \
                it.next();
                out.push(' ');
                while let Some(d) = it.next() {
                    if d == '\u{7}' {
                        break;
                    }
                    if d == '\u{1b}' {
                        it.next();
                        break;
                    }
                    out.push(d);
                }
                out.push(' ');
            }
            _ => {
                it.next();
            }
        }
    }
    out
}

/// The longest https://claude.ai/... or console.anthropic.com link printed.
pub fn find_login_url(raw: &str) -> Option<String> {
    let text = strip_ansi(raw);
    text.split(|c: char| c.is_whitespace() || c == '\u{7}')
        .filter_map(|w| w.find("https://").map(|i| &w[i..]))
        .map(|w| w.split("8;;").next().unwrap_or(w).trim_end_matches(['"', '\'', ')', ']', '>']))
        .filter(|w| w.contains("claude.ai/") || w.contains("anthropic.com/") || w.contains("claude.com/"))
        .max_by_key(|w| w.len())
        .map(str::to_string)
}

/// Starts `claude auth login` and returns the link to open. The page shows a
/// code that goes to [`login_code`].
pub async fn login_start() -> Result<String> {
    let b = bin().ok_or_else(|| Error::Other("Claude Code isn't installed on this machine yet.".into()))?;
    let mut slot = LOGIN.lock().await;
    if let Some(mut old) = slot.take() {
        let _ = old.child.kill().await;
    }
    // Claude Code wants a terminal for its prompt; `script` gives it one.
    let script = ["/usr/bin/script", "/bin/script"].into_iter().find(|p| std::path::Path::new(p).exists());
    let mut cmd = match script {
        Some(s) => {
            let mut c = Command::new(s);
            c.args(["-qfc", &format!("'{}' auth login --claudeai", b.display()), "/dev/null"]);
            c
        }
        None => {
            let mut c = Command::new(&b);
            c.args(["auth", "login", "--claudeai"]);
            c
        }
    };
    cmd.env("SHELL", "/bin/sh")
        .env("BROWSER", "none")
        .env("TERM", "dumb")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let mut child = cmd.spawn()?;
    let stdin = child.stdin.take().ok_or_else(|| Error::Other("no stdin".into()))?;
    let out = std::sync::Arc::new(std::sync::Mutex::new(String::new()));
    for pipe in [child.stdout.take().map(|p| Box::new(p) as Box<dyn tokio::io::AsyncRead + Unpin + Send>), child.stderr.take().map(|p| Box::new(p) as Box<dyn tokio::io::AsyncRead + Unpin + Send>)]
        .into_iter()
        .flatten()
    {
        let out = out.clone();
        tokio::spawn(async move {
            let mut pipe = pipe;
            let mut buf = [0u8; 4096];
            while let Ok(n) = pipe.read(&mut buf).await {
                if n == 0 {
                    break;
                }
                if let Ok(mut o) = out.lock() {
                    o.push_str(&String::from_utf8_lossy(&buf[..n]));
                }
            }
        });
    }
    for _ in 0..100 {
        tokio::time::sleep(Duration::from_millis(200)).await;
        let text = out.lock().map(|o| o.clone()).unwrap_or_default();
        if let Some(url) = find_login_url(&text) {
            *slot = Some(Login { child, stdin, out });
            return Ok(url);
        }
        if let Ok(Some(_)) = child.try_wait() {
            let clean = strip_ansi(&text);
            return Err(Error::Other(format!("Claude Code ended the sign-in early: {}", clean.trim().chars().take(300).collect::<String>())));
        }
    }
    let _ = child.kill().await;
    Err(Error::Other("Claude Code didn't show a sign-in link within 20 seconds.".into()))
}

/// Hands the code from Anthropic's page to Claude Code and waits for it to
/// finish. Claude Code stores the login itself; nothing is kept here.
pub async fn login_code(code: &str) -> Result<ClaudeStatus> {
    let code = code.trim();
    if code.is_empty() {
        return Err(Error::Other("Paste the code Anthropic's page showed you.".into()));
    }
    let mut login = LOGIN.lock().await.take().ok_or_else(|| Error::Other("No sign-in is waiting. Press CONNECT CLAUDE again.".into()))?;
    login.stdin.write_all(code.as_bytes()).await?;
    login.stdin.write_all(b"\r").await?;
    login.stdin.flush().await?;
    let done = tokio::time::timeout(Duration::from_secs(45), login.child.wait()).await;
    if done.is_err() {
        let _ = login.child.kill().await;
    }
    let st = status().await;
    if !st.signed_in {
        let text = login.out.lock().map(|o| o.clone()).unwrap_or_default();
        let clean = strip_ansi(&text);
        let tail: String = clean.lines().rev().find(|l| !l.trim().is_empty() && !l.contains("https://")).unwrap_or("").trim().chars().take(240).collect();
        return Err(Error::Other(if tail.is_empty() { "That code didn't work. Start again and paste the newest code.".into() } else { format!("Sign-in didn't finish: {tail}") }));
    }
    Ok(st)
}

pub async fn logout() -> Result<ClaudeStatus> {
    if let Some(mut l) = LOGIN.lock().await.take() {
        let _ = l.child.kill().await;
    }
    if let Some(b) = bin() {
        let _ = Command::new(b).args(["auth", "logout"]).stdin(Stdio::null()).output().await;
    }
    Ok(status().await)
}

// ------------------------------------------------------------------ one step

/// Pulls the reply and the model out of `claude -p --output-format json`.
pub fn parse_print(json: &str) -> Result<(String, String)> {
    let v: Value = serde_json::from_str(json.trim()).map_err(|_| Error::Other(format!("Claude Code said: {}", json.trim().chars().take(300).collect::<String>())))?;
    if v.get("is_error").and_then(Value::as_bool) == Some(true) {
        let msg = v.get("result").and_then(Value::as_str).unwrap_or("unknown error");
        return Err(Error::Other(format!("Claude Code: {msg}")));
    }
    let text = v.get("result").and_then(Value::as_str).unwrap_or("").to_string();
    let model = v
        .get("modelUsage")
        .and_then(Value::as_object)
        .and_then(|m| m.keys().next().cloned())
        .unwrap_or_else(|| "claude".into());
    Ok((text, model))
}

/// Asks Claude Code for one reply with every tool off. The prompt goes in on
/// stdin; it runs in an empty folder so no project settings are picked up.
pub async fn ask(system: &str, prompt: &str) -> Result<(String, String)> {
    ask_within(system, prompt, STEP_TIMEOUT_SECS).await
}

/// `ask`, with its own time limit (a dry batch writes several skills in one reply).
pub async fn ask_within(system: &str, prompt: &str, secs: u64) -> Result<(String, String)> {
    if let Some(r) = openrouter_ask(system, prompt, secs).await {
        return r.map(|(t, m, _)| (t, m));
    }
    if let Some(e) = super::openrouter::claude_refusal("Claude Code one-shot") {
        return Err(Error::Other(e));
    }
    let b = bin().ok_or_else(|| Error::Other("Claude Code isn't installed.".into()))?;
    let cwd = std::env::temp_dir().join("skillbridge-p2");
    std::fs::create_dir_all(&cwd)?;
    let mut cmd = Command::new(b);
    cmd.args(["-p", "--output-format", "json", "--tools", "", "--disallowedTools", "mcp__*", "--max-turns", "1", "--no-session-persistence", "--system-prompt", system]);
    if let Ok(m) = std::env::var("SKILLBRIDGE_CLAUDE_MODEL") {
        cmd.args(["--model", &m]);
    }
    cmd.current_dir(&cwd).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).kill_on_drop(true);
    let mut child = cmd.spawn()?;
    if let Some(mut si) = child.stdin.take() {
        si.write_all(prompt.as_bytes()).await?;
        drop(si);
    }
    let out = tokio::time::timeout(Duration::from_secs(secs), child.wait_with_output())
        .await
        .map_err(|_| Error::Other(format!("Claude Code took longer than {} minutes on one step.", secs / 60)))??;
    let stdout = String::from_utf8_lossy(&out.stdout);
    if stdout.trim().is_empty() {
        return Err(Error::Other(format!("Claude Code: {}", String::from_utf8_lossy(&out.stderr).trim().chars().take(300).collect::<String>())));
    }
    parse_print(&stdout)
}

// ------------------------------------------------------------------ usage (A/B measurement)

/// Claude Code's token counts for one call or one session.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize)]
pub struct Usage {
    pub input: u64,
    pub cache_read: u64,
    pub cache_create: u64,
    pub output: u64,
}

impl Usage {
    pub fn from_json(v: &Value) -> Usage {
        let n = |k: &str| v.get(k).and_then(Value::as_u64).unwrap_or(0);
        Usage { input: n("input_tokens"), cache_read: n("cache_read_input_tokens"), cache_create: n("cache_creation_input_tokens"), output: n("output_tokens") }
    }
    pub fn add(&mut self, o: &Usage) {
        self.input += o.input;
        self.cache_read += o.cache_read;
        self.cache_create += o.cache_create;
        self.output += o.output;
    }
    /// Every input token the model read (fresh + cache writes + cache reads).
    pub fn all_input(&self) -> u64 {
        self.input + self.cache_create + self.cache_read
    }
}

/// `parse_print` plus the usage block (`usage`) of the same JSON.
pub fn parse_print_usage(json: &str) -> Result<(String, String, Usage)> {
    let (text, model) = parse_print(json)?;
    let usage = serde_json::from_str::<Value>(json.trim()).ok().and_then(|v| v.get("usage").map(Usage::from_json)).unwrap_or_default();
    Ok((text, model, usage))
}

/// `ask_within` that also returns the usage block. Same argv, same prompt:
/// `--output-format json` already carries usage; v1 just didn't read it.
pub async fn ask_within_usage(system: &str, prompt: &str, secs: u64) -> Result<(String, String, Usage)> {
    if let Some(r) = openrouter_ask(system, prompt, secs).await {
        return r;
    }
    if let Some(e) = super::openrouter::claude_refusal("Claude Code one-shot") {
        return Err(Error::Other(e));
    }
    let b = bin().ok_or_else(|| Error::Other("Claude Code isn't installed.".into()))?;
    let cwd = std::env::temp_dir().join("skillbridge-p2");
    std::fs::create_dir_all(&cwd)?;
    let mut cmd = Command::new(b);
    cmd.args(["-p", "--output-format", "json", "--tools", "", "--disallowedTools", "mcp__*", "--max-turns", "1", "--no-session-persistence", "--system-prompt", system]);
    if let Ok(m) = std::env::var("SKILLBRIDGE_CLAUDE_MODEL") {
        cmd.args(["--model", &m]);
    }
    cmd.current_dir(&cwd).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).kill_on_drop(true);
    let mut child = cmd.spawn()?;
    if let Some(mut si) = child.stdin.take() {
        si.write_all(prompt.as_bytes()).await?;
        drop(si);
    }
    let out = tokio::time::timeout(Duration::from_secs(secs), child.wait_with_output())
        .await
        .map_err(|_| Error::Other(format!("Claude Code took longer than {} minutes on one step.", secs / 60)))??;
    let stdout = String::from_utf8_lossy(&out.stdout);
    if stdout.trim().is_empty() {
        return Err(Error::Other(format!("Claude Code: {}", String::from_utf8_lossy(&out.stderr).trim().chars().take(300).collect::<String>())));
    }
    parse_print_usage(&stdout)
}

// ------------------------------------------------------------------ agent-tools session (SKILLBRIDGE_P2_TOOLS)

/// Oldest Claude Code that tools mode runs on.
pub const TOOLS_MIN_VERSION: &str = "2.1.221";
/// First Claude Code with `--permission-prompts none`.
pub const PERMISSION_PROMPTS_VERSION: &str = "2.1.259";
/// Per-tool timeout handed to Claude Code (the box's own cap is 120 s; the
/// default MCP tool timeout, 60 s, would fire first).
pub const MCP_TOOL_TIMEOUT_MS: u64 = 150_000;
/// The longest a system prompt may be on argv (Linux caps one argument at 128 KiB).
const ARGV_PROMPT_MAX: usize = 120_000;

/// "2.1.345 (Claude Code)" -> [2, 1, 345].
fn version_parts(v: &str) -> Vec<u64> {
    v.split_whitespace().next().unwrap_or("").split('.').map(|p| p.chars().take_while(char::is_ascii_digit).collect::<String>().parse().unwrap_or(0)).collect()
}

/// Is version `have` at least `want`? An unreadable version is not.
pub fn version_at_least(have: &str, want: &str) -> bool {
    let (h, w) = (version_parts(have), version_parts(want));
    if h.iter().all(|x| *x == 0) {
        return false;
    }
    for i in 0..w.len().max(h.len()) {
        let (a, b) = (h.get(i).copied().unwrap_or(0), w.get(i).copied().unwrap_or(0));
        if a != b {
            return a > b;
        }
    }
    true
}

/// The `--mcp-config` JSON: one http server `skillbridge` on the batch's token URL.
pub fn mcp_config_json(url: &str) -> String {
    let mut servers = serde_json::Map::new();
    servers.insert(MCP_SERVER.to_string(), serde_json::json!({ "type": "http", "url": url, "timeout": MCP_TOOL_TIMEOUT_MS }));
    serde_json::json!({ "mcpServers": servers }).to_string()
}

/// The MCP server name Claude Code sees (its tools are `mcp__skillbridge__<tool>`).
pub const MCP_SERVER: &str = "skillbridge";

/// The names Claude Code gives the two box tools.
pub const TOOL_NAMES: &str = "mcp__skillbridge__box_exec,mcp__skillbridge__verify_check";

/// argv for one tools session (after the binary). No `--bare` (it drops the
/// subscription login) and no `--disallowedTools mcp__*` (it would remove
/// box_exec): `--tools ""` turns every built-in tool off and
/// `--strict-mcp-config` loads only the `skillbridge` server.
pub fn session_args(system: &str, url: &str, max_turns: usize, version: &str, model: Option<&str>) -> Vec<String> {
    let mut a: Vec<String> = ["-p", "--output-format", "stream-json", "--verbose", "--tools", "", "--strict-mcp-config", "--mcp-config"].iter().map(|s| s.to_string()).collect();
    a.push(mcp_config_json(url));
    a.extend(["--allowedTools", TOOL_NAMES, "--permission-mode", "dontAsk"].iter().map(|s| s.to_string()));
    if version_at_least(version, PERMISSION_PROMPTS_VERSION) {
        a.extend(["--permission-prompts", "none"].iter().map(|s| s.to_string()));
    }
    a.extend(["--disable-slash-commands", "--max-turns"].iter().map(|s| s.to_string()));
    a.push(max_turns.to_string());
    a.push("--no-session-persistence".into());
    a.push("--system-prompt".into());
    a.push(system.chars().take(ARGV_PROMPT_MAX).collect());
    if let Some(m) = model {
        a.push("--model".into());
        a.push(m.into());
    }
    a
}

/// What one stream-json line means to the miner.
#[derive(Debug, Clone, PartialEq)]
pub enum StreamEvent {
    /// system/init: is the `skillbridge` server connected?
    Init { sb_connected: bool, errors: Vec<String> },
    /// Text the model said (assistant text block).
    Text(String),
    /// The model called a tool (name).
    ToolUse(String),
    /// Claude Code is waiting out a rate limit or overload itself.
    Retry { attempt: u64, max: u64, error: String },
    /// The session ended.
    Result(SessionEnd),
    Other,
}

/// How a session ended (the `result` line), or why it was cut.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct SessionEnd {
    /// success | error_max_turns | error_during_execution | timeout | stopped | tools_unavailable | no_result
    pub subtype: String,
    pub is_error: bool,
    pub text: String,
    pub turns: u64,
    pub usage: Usage,
    pub cost_usd: f64,
    pub model: String,
}

impl SessionEnd {
    pub fn cut(subtype: &str, text: impl Into<String>) -> SessionEnd {
        SessionEnd { subtype: subtype.into(), is_error: subtype != "success", text: text.into(), ..Default::default() }
    }
}

/// Reads one `--output-format stream-json` line.
pub fn parse_stream_line(line: &str) -> StreamEvent {
    let Ok(v) = serde_json::from_str::<Value>(line.trim()) else { return StreamEvent::Other };
    let ty = v.get("type").and_then(Value::as_str).unwrap_or("");
    let sub = v.get("subtype").and_then(Value::as_str).unwrap_or("");
    match (ty, sub) {
        ("system", "init") => {
            let servers = v.get("mcp_servers").and_then(Value::as_array).cloned().unwrap_or_default();
            let sb_connected = servers.iter().any(|s| s.get("name").and_then(Value::as_str) == Some(MCP_SERVER) && s.get("status").and_then(Value::as_str) == Some("connected"));
            let mut errors: Vec<String> = servers
                .iter()
                .filter(|s| s.get("status").and_then(Value::as_str).is_some_and(|st| st != "connected"))
                .map(|s| format!("{}: {}", s.get("name").and_then(Value::as_str).unwrap_or("?"), s.get("status").and_then(Value::as_str).unwrap_or("?")))
                .collect();
            if let Some(e) = v.get("mcp_server_errors") {
                match e {
                    Value::Array(a) if !a.is_empty() => errors.extend(a.iter().map(|x| x.as_str().map(String::from).unwrap_or_else(|| x.to_string()))),
                    Value::Object(o) if !o.is_empty() => errors.extend(o.iter().map(|(k, x)| format!("{k}: {x}"))),
                    _ => {}
                }
            }
            StreamEvent::Init { sb_connected, errors }
        }
        ("system", "api_retry") => StreamEvent::Retry {
            attempt: v.get("attempt").and_then(Value::as_u64).unwrap_or(0),
            max: v.get("max_retries").and_then(Value::as_u64).unwrap_or(0),
            error: v.get("error").and_then(Value::as_str).unwrap_or("").to_string(),
        },
        ("assistant", _) => {
            let content = v.pointer("/message/content").and_then(Value::as_array).cloned().unwrap_or_default();
            if let Some(t) = content.iter().find(|c| c.get("type").and_then(Value::as_str) == Some("tool_use")) {
                return StreamEvent::ToolUse(t.get("name").and_then(Value::as_str).unwrap_or("").to_string());
            }
            let text: Vec<&str> = content.iter().filter(|c| c.get("type").and_then(Value::as_str) == Some("text")).filter_map(|c| c.get("text").and_then(Value::as_str)).collect();
            if text.is_empty() {
                StreamEvent::Other
            } else {
                StreamEvent::Text(text.join("\n"))
            }
        }
        ("result", _) => StreamEvent::Result(SessionEnd {
            subtype: sub.to_string(),
            is_error: v.get("is_error").and_then(Value::as_bool).unwrap_or(sub != "success"),
            text: v.get("result").and_then(Value::as_str).unwrap_or("").to_string(),
            turns: v.get("num_turns").and_then(Value::as_u64).unwrap_or(0),
            usage: v.get("usage").map(Usage::from_json).unwrap_or_default(),
            cost_usd: v.get("total_cost_usd").and_then(Value::as_f64).unwrap_or(0.0),
            model: v.get("modelUsage").and_then(Value::as_object).and_then(|m| m.keys().next().cloned()).unwrap_or_default(),
        }),
        _ => StreamEvent::Other,
    }
}

/// `claude --version`, read once per mine by the caller.
pub async fn version() -> String {
    let Some(b) = bin() else { return String::new() };
    Command::new(&b).arg("--version").stdin(Stdio::null()).output().await.ok().map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string()).unwrap_or_default()
}

/// Runs one session: `bin args...`, the goal on stdin, a fresh empty cwd.
/// Every stream event goes to `tx` as it arrives. Ends on the result line,
/// after `secs`, or when `stop` turns true (the child is killed either way).
pub async fn run_session(bin: &std::path::Path, args: &[String], cwd: &std::path::Path, prompt: &str, secs: u64, stop: &std::sync::atomic::AtomicBool, tx: &tokio::sync::mpsc::UnboundedSender<StreamEvent>) -> SessionEnd {
    use std::sync::atomic::Ordering;
    use tokio::io::AsyncBufReadExt;
    if let Some(e) = super::openrouter::claude_refusal("Claude Code agent session") {
        return SessionEnd::cut("error_during_execution", e);
    }
    if std::fs::create_dir_all(cwd).is_err() {
        return SessionEnd::cut("error_during_execution", "could not make the session folder");
    }
    let mut cmd = Command::new(bin);
    cmd.args(args)
        .current_dir(cwd)
        .env("MCP_TIMEOUT", "15000")
        .env("BROWSER", "none")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => return SessionEnd::cut("error_during_execution", format!("Claude Code didn't start: {e}")),
    };
    if let Some(mut si) = child.stdin.take() {
        let _ = si.write_all(prompt.as_bytes()).await;
        drop(si);
    }
    let err_buf = std::sync::Arc::new(std::sync::Mutex::new(String::new()));
    let mut err_task = None;
    if let Some(mut se) = child.stderr.take() {
        let eb = err_buf.clone();
        err_task = Some(tokio::spawn(async move {
            let mut buf = [0u8; 4096];
            while let Ok(n) = se.read(&mut buf).await {
                if n == 0 {
                    break;
                }
                if let Ok(mut e) = eb.lock() {
                    if e.len() < 16_000 {
                        e.push_str(&String::from_utf8_lossy(&buf[..n]));
                    }
                }
            }
        }));
    }
    let Some(so) = child.stdout.take() else { return SessionEnd::cut("error_during_execution", "no stdout") };
    let mut lines = tokio::io::BufReader::new(so).lines();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(secs);
    let mut end: Option<SessionEnd> = None;
    loop {
        if stop.load(Ordering::SeqCst) {
            end = Some(SessionEnd::cut("stopped", "stopped by the player"));
            break;
        }
        let now = tokio::time::Instant::now();
        if now >= deadline {
            end = Some(SessionEnd::cut("timeout", format!("the batch session passed its {} min cap", secs / 60)));
            break;
        }
        let tick = (deadline - now).min(Duration::from_secs(1));
        match tokio::time::timeout(tick, lines.next_line()).await {
            Err(_) => continue,
            Ok(Ok(Some(l))) => {
                let ev = parse_stream_line(&l);
                if let StreamEvent::Init { sb_connected, errors } = &ev {
                    if !sb_connected || !errors.is_empty() {
                        let why = if errors.is_empty() { "the SkillBridge tool server isn't connected".to_string() } else { errors.join("; ") };
                        let _ = tx.send(ev.clone());
                        end = Some(SessionEnd::cut("tools_unavailable", why));
                        break;
                    }
                }
                if let StreamEvent::Result(r) = &ev {
                    end = Some(r.clone());
                    let _ = tx.send(ev);
                    break;
                }
                let _ = tx.send(ev);
            }
            Ok(_) => break,
        }
    }
    let _ = child.kill().await;
    let _ = child.wait().await;
    if let Some(t) = err_task {
        let _ = tokio::time::timeout(Duration::from_secs(2), t).await;
    }
    let stderr = err_buf.lock().map(|e| e.clone()).unwrap_or_default();
    match end {
        Some(e) => e,
        None => {
            let low = stderr.to_lowercase();
            let sub = if low.contains("unknown option") || low.contains("unknown argument") || low.contains("error: option") { "tools_unavailable" } else { "no_result" };
            SessionEnd::cut(sub, format!("Claude Code ended without a result: {}", stderr.trim().chars().take(300).collect::<String>()))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_link_in_hyperlinked_terminal_output() {
        let raw = "Opening browser to sign in…\r\nIf the browser didn't open, visit:\r\n\u{1b}]8;;https://claude.ai/oauth/authorize?code=true&client_id=abc&state=xyz\u{7}https://claude.ai/oauth/authorize?code=true&client_id=abc&state=xyz\u{1b}]8;;\u{7}\r\nPaste code here if prompted > ";
        assert_eq!(find_login_url(raw).as_deref(), Some("https://claude.ai/oauth/authorize?code=true&client_id=abc&state=xyz"));
        assert_eq!(find_login_url("nothing here"), None);
    }

    #[test]
    fn versions_compare() {
        assert!(version_at_least("2.1.345 (Claude Code)", TOOLS_MIN_VERSION));
        assert!(version_at_least("2.1.345 (Claude Code)", PERMISSION_PROMPTS_VERSION));
        assert!(!version_at_least("2.1.258", PERMISSION_PROMPTS_VERSION));
        assert!(version_at_least("2.1.259", PERMISSION_PROMPTS_VERSION));
        assert!(version_at_least("3.0.0", "2.9.999"));
        assert!(!version_at_least("2.0.99", "2.1.221"));
        assert!(!version_at_least("", "2.1.221"));
        assert!(!version_at_least("garbage", "2.1.221"));
    }

    #[test]
    fn session_argv_is_tools_off_strict_mcp_and_no_bare() {
        let cfg = mcp_config_json("http://127.0.0.1:8790/mcp-box/abc");
        let v: Value = serde_json::from_str(&cfg).unwrap();
        assert_eq!(v["mcpServers"]["skillbridge"]["type"], "http");
        assert_eq!(v["mcpServers"]["skillbridge"]["url"], "http://127.0.0.1:8790/mcp-box/abc");
        assert_eq!(v["mcpServers"]["skillbridge"]["timeout"], 150_000);
        let a = session_args("SYS", "http://127.0.0.1:8790/mcp-box/abc", 60, "2.1.345 (Claude Code)", None);
        let j = a.join(" ");
        let at = |k: &str| a.iter().position(|x| x == k).unwrap_or_else(|| panic!("{k} missing"));
        assert_eq!(a[at("--tools") + 1], "");
        assert!(a.contains(&"--strict-mcp-config".to_string()));
        assert_eq!(a[at("--permission-mode") + 1], "dontAsk");
        assert_eq!(a[at("--permission-prompts") + 1], "none");
        assert_eq!(a[at("--max-turns") + 1], "60");
        assert_eq!(a[at("--allowedTools") + 1], "mcp__skillbridge__box_exec,mcp__skillbridge__verify_check");
        assert_eq!(a[at("--output-format") + 1], "stream-json");
        assert_eq!(a[at("--system-prompt") + 1], "SYS");
        assert!(a.contains(&"--no-session-persistence".to_string()));
        assert!(!a.contains(&"--disallowedTools".to_string()), "mcp__* would remove box_exec");
        assert!(!a.contains(&"--bare".to_string()), "--bare drops the subscription login");
        for t in ["Bash", "Read", "Edit", "Write", "WebFetch"] {
            assert!(!j.split([' ', ',']).any(|w| w == t), "{t} must stay off");
        }
        // Older Claude Code: no --permission-prompts.
        let old = session_args("S", "u", 60, "2.1.230", Some("sonnet"));
        assert!(!old.contains(&"--permission-prompts".to_string()));
        assert_eq!(old[old.len() - 2..], ["--model".to_string(), "sonnet".to_string()]);
    }

    #[test]
    fn stream_lines_parse() {
        let init_bad = r#"{"type":"system","subtype":"init","mcp_servers":[{"name":"skillbridge","status":"failed"}],"tools":[]}"#;
        assert_eq!(parse_stream_line(init_bad), StreamEvent::Init { sb_connected: false, errors: vec!["skillbridge: failed".into()] });
        let init_ok = r#"{"type":"system","subtype":"init","mcp_servers":[{"name":"skillbridge","status":"connected"}]}"#;
        assert_eq!(parse_stream_line(init_ok), StreamEvent::Init { sb_connected: true, errors: vec![] });
        assert_eq!(
            parse_stream_line(r#"{"type":"system","subtype":"api_retry","attempt":2,"max_retries":10,"error":"rate_limit"}"#),
            StreamEvent::Retry { attempt: 2, max: 10, error: "rate_limit".into() }
        );
        assert_eq!(
            parse_stream_line(r#"{"type":"assistant","message":{"content":[{"type":"tool_use","name":"mcp__skillbridge__box_exec","input":{"command":"ls"}}]}}"#),
            StreamEvent::ToolUse("mcp__skillbridge__box_exec".into())
        );
        assert_eq!(parse_stream_line(r#"{"type":"assistant","message":{"content":[{"type":"text","text":"Reading the help."}]}}"#), StreamEvent::Text("Reading the help.".into()));
        let ok = parse_stream_line(r#"{"type":"result","subtype":"success","is_error":false,"result":"{\"say\":\"6 veins, 9 skills\",\"done\":true}","num_turns":23,"usage":{"input_tokens":40,"cache_creation_input_tokens":9000,"cache_read_input_tokens":200000,"output_tokens":7000},"total_cost_usd":1.5,"modelUsage":{"claude-opus-4":{}}}"#);
        let StreamEvent::Result(r) = ok else { panic!() };
        assert_eq!((r.subtype.as_str(), r.is_error, r.turns), ("success", false, 23));
        assert_eq!(r.usage, Usage { input: 40, cache_read: 200_000, cache_create: 9000, output: 7000 });
        assert_eq!(r.usage.all_input(), 209_040);
        assert_eq!(r.model, "claude-opus-4");
        let StreamEvent::Result(m) = parse_stream_line(r#"{"type":"result","subtype":"error_max_turns","is_error":true,"num_turns":60}"#) else { panic!() };
        assert_eq!((m.subtype.as_str(), m.is_error, m.text.as_str()), ("error_max_turns", true, ""));
        let StreamEvent::Result(w) = parse_stream_line(r#"{"type":"result","subtype":"success","is_error":true,"result":"Claude AI usage limit reached|1797100000"}"#) else { panic!() };
        assert!(w.is_error);
        assert_eq!(super::super::taskroute::classify(&w.text), super::super::taskroute::ErrClass::Wall(Some(1_797_100_000)));
        assert_eq!(parse_stream_line("not json"), StreamEvent::Other);
    }

    #[test]
    fn print_json_usage_is_read() {
        let (t, m, u) = parse_print_usage(r#"{"type":"result","is_error":false,"result":"{}","modelUsage":{"claude-x":{}},"usage":{"input_tokens":5,"cache_read_input_tokens":7,"cache_creation_input_tokens":11,"output_tokens":3}}"#).unwrap();
        assert_eq!((t.as_str(), m.as_str()), ("{}", "claude-x"));
        assert_eq!(u, Usage { input: 5, cache_read: 7, cache_create: 11, output: 3 });
        let (_, _, none) = parse_print_usage(r#"{"result":"x"}"#).unwrap();
        assert_eq!(none, Usage::default());
    }

    /// A fake `claude` that prints recorded stream-json: init, a tool call,
    /// text, then the result. Checks events arrive and the end is read.
    #[cfg(unix)]
    #[tokio::test]
    async fn run_session_reads_a_fake_claude_stream() {
        use std::os::unix::fs::PermissionsExt;
        let d = std::env::temp_dir().join(format!("dos-fake-claude-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let bin = d.join("claude");
        std::fs::write(
            &bin,
            "#!/bin/sh\ncat > /dev/null\n\
             echo '{\"type\":\"system\",\"subtype\":\"init\",\"mcp_servers\":[{\"name\":\"skillbridge\",\"status\":\"connected\"}]}'\n\
             echo '{\"type\":\"assistant\",\"message\":{\"content\":[{\"type\":\"tool_use\",\"name\":\"mcp__skillbridge__box_exec\"}]}}'\n\
             echo '{\"type\":\"assistant\",\"message\":{\"content\":[{\"type\":\"text\",\"text\":\"done reading\"}]}}'\n\
             echo '{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":false,\"result\":\"{\\\"say\\\":\\\"1 vein\\\",\\\"done\\\":true}\",\"num_turns\":3,\"usage\":{\"input_tokens\":10}}'\n\
             sleep 30\n",
        )
        .unwrap();
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        let stop = std::sync::atomic::AtomicBool::new(false);
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let t0 = std::time::Instant::now();
        let end = run_session(&bin, &[], &d.join("cwd"), "GOAL", 20, &stop, &tx).await;
        assert!(t0.elapsed() < Duration::from_secs(10), "returns at the result line, kills the child");
        assert_eq!(end.subtype, "success");
        assert_eq!(end.turns, 3);
        assert_eq!(end.usage.input, 10);
        drop(tx);
        let mut evs = vec![];
        while let Some(e) = rx.recv().await {
            evs.push(e);
        }
        assert!(evs.contains(&StreamEvent::ToolUse("mcp__skillbridge__box_exec".into())));
        assert!(evs.contains(&StreamEvent::Text("done reading".into())));
        // A server that didn't connect ends the session as tools_unavailable.
        std::fs::write(&bin, "#!/bin/sh\ncat >/dev/null\necho '{\"type\":\"system\",\"subtype\":\"init\",\"mcp_servers\":[{\"name\":\"skillbridge\",\"status\":\"failed\"}]}'\nsleep 30\n").unwrap();
        let (tx2, _rx2) = tokio::sync::mpsc::unbounded_channel();
        let e2 = run_session(&bin, &[], &d.join("cwd"), "G", 20, &stop, &tx2).await;
        assert_eq!(e2.subtype, "tools_unavailable");
        // An unknown option (old Claude Code) is tools_unavailable too.
        std::fs::write(&bin, "#!/bin/sh\necho \"error: unknown option '--permission-prompts'\" >&2\nexit 1\n").unwrap();
        let e3 = run_session(&bin, &[], &d.join("cwd"), "G", 20, &stop, &tx2).await;
        assert_eq!(e3.subtype, "tools_unavailable");
        // The time cap ends it.
        std::fs::write(&bin, "#!/bin/sh\ncat >/dev/null\nsleep 30\n").unwrap();
        let e4 = run_session(&bin, &[], &d.join("cwd"), "G", 2, &stop, &tx2).await;
        assert_eq!(e4.subtype, "timeout");
        // Stop ends it.
        stop.store(true, std::sync::atomic::Ordering::SeqCst);
        let e5 = run_session(&bin, &[], &d.join("cwd"), "G", 20, &stop, &tx2).await;
        assert_eq!(e5.subtype, "stopped");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn reads_status_and_print_json() {
        assert_eq!(parse_status(r#"{"loggedIn":true,"authMethod":"claude.ai"}"#), (true, "claude.ai".into()));
        assert_eq!(parse_status("garbage"), (false, "none".into()));
        let (t, m) = parse_print(r#"{"type":"result","is_error":false,"result":"{\"say\":\"hi\"}","modelUsage":{"claude-sonnet-5":{}}}"#).unwrap();
        assert_eq!(t, "{\"say\":\"hi\"}");
        assert_eq!(m, "claude-sonnet-5");
        assert!(parse_print(r#"{"is_error":true,"result":"Not logged in"}"#).is_err());
    }
}
